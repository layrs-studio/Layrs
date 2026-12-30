//! The history records: each one by itself, their sequences and the rows that
//! repeat them, then what their graphs must hold.
use super::ancestry::Ancestry;
use super::records::{Copies, Number};
use super::scan::RecordCheck;
use super::*;
use crate::scm_v1::cas::{
    Identity, OBSERVATION_KIND, OPERATION_KIND, decode_history_record, digest_text, kind_code,
};
use crate::scm_v1::references::entity_references;
use FsckFindingCode::{
    CasCorruption, CurrentReferenceInvalid, OperationCycle, OperationHistoryInvalid,
    ViewHeadsNotAntichain,
};
use layrs_core::scm::{ActorId, DeviceId, Operation, OperationKind, RepositoryView};
use layrs_store::scm::{EntityRecord, StoreObjectKind};

const WALKS_TOO_LONG: &str = "the history graphs take too many visits to be walked";

/// What the history records say that is judged once all are read.
#[derive(Default)]
pub(super) struct History {
    sequences: Vec<u64>,
    /// Whether some record could not be read: what no record says is then
    /// unknown.
    damaged: bool,
    /// Initialize Operations: (Space, Operation).
    initializers: BTreeSet<(String, String)>,
    /// Actors and devices: (kind, id).
    identities: BTreeSet<(String, String)>,
    /// The head Steps of each View.
    heads: HashMap<Number, Vec<Number>>,
    /// Each set of several heads that a View gives one Layer, with the first
    /// View and Layer that hold it: the Views after them repeat it.
    divergent: BTreeMap<Vec<Number>, (Number, String)>,
}

impl RecordCheck<'_, '_> {
    pub(super) fn visit_history(
        &mut self,
        identity: Identity,
        sequence: u64,
        space: Option<&str>,
        body: Option<&[u8]>,
    ) -> Checked {
        let (code, key) = identity;
        let number = self.records.number(identity);
        let problem = |message: String| FsckFinding::new(CasCorruption, message);
        if self.records.copies(number) != Copies::None {
            let message = format!("history record of kind {code} is registered in two packs");
            self.finding(problem(message).entity(digest_text(&key)));
            return Ok(());
        }
        self.history.sequences.push(sequence);
        let decoded = body.map(|body| decode_history_record(code, &key, body, space));
        let record = match decoded {
            Some(Ok(record)) => record,
            damaged => {
                self.records.mark_damaged(number);
                self.history.damaged = true;
                // The audit reported a body that cannot be read.
                if let Some(Err(message)) = damaged {
                    self.finding(problem(message).entity(digest_text(&key)));
                }
                return Ok(());
            }
        };
        self.records.mark_sound(number);
        self.records.history_number(code, record.id_str());
        if let Some(space) = space {
            self.records.set_owner(number, space);
        }
        for reference in entity_references(&record) {
            self.add_reference(number, reference)?;
        }
        match &record {
            EntityRecord::Operation(operation) => {
                self.note_identities(operation.actor_id(), operation.device_id());
                self.check_operation(operation);
            }
            EntityRecord::StepObservation(observation) => {
                self.note_identities(observation.actor_id(), observation.device_id());
            }
            _ => {}
        }
        Ok(())
    }

    fn note_identities(&mut self, actor: Option<&ActorId>, device: Option<&DeviceId>) {
        let actor = actor.map(|id| ("actor".to_owned(), id.to_string()));
        let device = device.map(|id| ("device".to_owned(), id.to_string()));
        self.history.identities.extend(actor);
        self.history.identities.extend(device);
    }

    fn check_operation(&mut self, operation: &Operation) {
        let (id, kind) = (operation.id().as_str(), operation.kind());
        let parents = operation.parent_operation_ids().len();
        let initializes = kind == OperationKind::Initialize;
        if initializes {
            let space = operation.space_id().to_string();
            self.history.initializers.insert((space, id.to_owned()));
        }
        if initializes != (parents == 0)
            || (kind == OperationKind::IntegrateOperations && parents < 2)
        {
            let message = format!("{kind:?} has {parents} parents");
            self.finding(FsckFinding::new(OperationHistoryInvalid, message).entity(id));
        }
    }

    pub(super) fn note_heads(&mut self, view: Number, value: &RepositoryView) {
        for layer in value.layer_heads() {
            let steps = layer.step_ids().iter();
            let mut steps: Vec<Number> = steps
                .map(|step| (kind_code(StoreObjectKind::Step), step.digest_bytes()))
                .map(|step| self.records.number(step))
                .collect();
            let heads = self.history.heads.entry(view).or_default();
            heads.extend(&steps);
            if steps.len() > 1 {
                steps.sort_unstable();
                let layer = layer.layer_id().to_string();
                self.history.divergent.entry(steps).or_insert((view, layer));
            }
        }
    }

    /// The history clock, `space_initializers` and `history_identities` repeat
    /// what the records say.
    pub(super) fn check_history_rows(&mut self) -> Checked {
        let complete = self.catalog.damage().is_none() && !self.history.damaged;
        self.check_clock(complete)?;
        let initializers = pairs(
            self.context.connection,
            "SELECT space_id, operation_id FROM space_initializers",
        )?;
        let identities = pairs(
            self.context.connection,
            "SELECT identity_kind, identity_id FROM history_identities",
        )?;
        let (history, context) = (&self.history, &mut *self.context);
        let mut invalid = |entity: &str, message: String| {
            context.finding(FsckFinding::new(OperationHistoryInvalid, message).entity(entity));
        };
        for (space, operation) in history.initializers.difference(&initializers) {
            let message =
                format!("Initialize Operation {operation} is not its Space's initializer");
            invalid(space, message);
        }
        for (kind, id) in history.identities.difference(&identities) {
            invalid(id, format!("history {kind} has no identity row"));
        }
        if complete {
            for (space, operation) in initializers.difference(&history.initializers) {
                let message = format!(
                    "initializer row names {operation}, not an Initialize Operation of the Space"
                );
                invalid(space, message);
            }
            for (kind, id) in identities.difference(&history.identities) {
                invalid(
                    id,
                    format!("identity row {kind} is named by no history record"),
                );
            }
        }
        Ok(())
    }

    /// Sequences are unique and below the clock, and dense from 1 once every
    /// record is read: a lost registration or a dropped record leaves a gap.
    fn check_clock(&mut self, complete: bool) -> Checked {
        let next: i64 = self.context.connection.query_row(
            "SELECT next_sequence FROM history_clock WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let next = u64::try_from(next).unwrap_or(0);
        let sequences = &mut self.history.sequences;
        sequences.sort_unstable();
        let shared = sequences.windows(2).any(|pair| pair[0] == pair[1]);
        let late = sequences.last().is_some_and(|last| *last >= next);
        let dense = sequences.iter().copied().eq(1..next.max(1));
        let problems = [
            shared.then(|| "two history records share a sequence".to_owned()),
            late.then(|| format!("a history sequence is not below the clock ({next})")),
            (complete && !dense)
                .then(|| "history sequences are not dense below the clock".to_owned()),
        ];
        for problem in problems.into_iter().flatten() {
            self.finding(FsckFinding::new(OperationHistoryInvalid, problem));
        }
        Ok(())
    }

    pub(super) fn check_ancestries(&mut self) -> Checked {
        self.check_operation_graph()?;
        self.check_step_graph()
    }

    /// No Operation descends from itself, and the heads of a Space are apart.
    fn check_operation_graph(&mut self) -> Checked {
        let mut current: BTreeMap<String, Vec<Number>> = BTreeMap::new();
        for (space, operation) in pairs(
            self.context.connection,
            "SELECT space_id, operation_id FROM operation_heads",
        )? {
            let operation = self.records.history_number(OPERATION_KIND, &operation);
            current.entry(space).or_default().push(operation);
        }
        let mut operations = Ancestry::new(&self.records, OPERATION_KIND);
        for member in operations.cyclic() {
            self.context.finding(
                FsckFinding::new(OperationCycle, "Operation parent graph contains a cycle")
                    .entity(self.records.id(member)),
            );
        }
        for (space, heads) in current {
            let ancestors = operations
                .ancestors_among(&heads)
                .ok_or_else(|| self.context.stop(WALKS_TOO_LONG))?;
            for head in ancestors {
                let message = format!(
                    "Operation head {} is an ancestor of another",
                    self.records.id(head)
                );
                self.context
                    .finding(FsckFinding::new(CurrentReferenceInvalid, message).entity(&space));
            }
        }
        Ok(())
    }

    /// The heads a View gives a Layer are apart, and an Operation reaches every
    /// Step observed under it.
    fn check_step_graph(&mut self) -> Checked {
        let mut steps = Ancestry::new(&self.records, kind_code(StoreObjectKind::Step));
        for (heads, (view, layer)) in &self.history.divergent {
            let ancestors = steps
                .ancestors_among(heads)
                .ok_or_else(|| self.context.stop(WALKS_TOO_LONG))?;
            for head in ancestors {
                let message = format!(
                    "Layer {layer} head {} is an ancestor of another",
                    self.records.id(head)
                );
                let view = self.records.id(*view);
                self.context
                    .finding(FsckFinding::new(ViewHeadsNotAntichain, message).entity(view));
            }
        }
        for (operation, observed) in self.observed_steps() {
            let view = self.named(operation, kind_code(StoreObjectKind::RepositoryView));
            let Some(view) = view else {
                continue;
            };
            let heads = self.history.heads.get(&view).map_or(&[][..], Vec::as_slice);
            let wanted = observed.iter().map(|(step, _)| *step);
            let unreached = steps
                .unreached(heads.iter().copied(), wanted)
                .ok_or_else(|| self.context.stop(WALKS_TOO_LONG))?;
            // Past an ancestor that could not be read, what the heads reach is
            // unknown.
            if heads.iter().any(|head| steps.is_incomplete(*head)) {
                continue;
            }
            for (step, observation) in observed {
                if unreached.contains(&step) {
                    let message = format!(
                        "StepObservation Operation {} does not reach observed Step {}",
                        self.records.id(operation),
                        self.records.id(step)
                    );
                    let observation = self.records.id(observation);
                    self.context.finding(
                        FsckFinding::new(OperationHistoryInvalid, message).entity(observation),
                    );
                }
            }
        }
        Ok(())
    }

    /// The Steps observed under each Operation, with their observations.
    fn observed_steps(&self) -> BTreeMap<Number, Vec<(Number, Number)>> {
        let mut observed: BTreeMap<Number, Vec<(Number, Number)>> = BTreeMap::new();
        for observation in self.records.all() {
            if self.records.code(observation) != OBSERVATION_KIND {
                continue;
            }
            let operation = self.named(observation, OPERATION_KIND);
            let step = self.named(observation, kind_code(StoreObjectKind::Step));
            if let (Some(operation), Some(step)) = (operation, step) {
                observed
                    .entry(operation)
                    .or_default()
                    .push((step, observation));
            }
        }
        observed
    }

    /// The one record of kind `code` that `source` names, if it was read.
    fn named(&self, source: Number, code: u8) -> Option<Number> {
        self.records
            .names(source)
            .find(|number| self.records.code(*number) == code)
            .filter(|number| self.records.is_sound(*number))
    }
}

fn pairs(connection: &Connection, sql: &str) -> rusqlite::Result<BTreeSet<(String, String)>> {
    connection
        .prepare(sql)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}
