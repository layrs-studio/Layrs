//! What records and rows name exists, in the Space of what names it, and is
//! admitted wherever that is.
use super::records::{Number, Records};
use super::scan::{RecordCheck, native};
use super::*;
use crate::scm_v1::cas::{
    FILE_KIND, OPERATION_KIND, identity_of, is_history_code, kind_of_code, valid_object_id,
};
use FsckFindingCode::{
    AdmissionClosureBroken, CrossSpaceReference, CurrentReferenceInvalid, ForeignKeyViolation,
    GcRootInvalid, OperationParentMissing, StepParentMissing, TreeClosureBroken,
};
use layrs_store::scm::StoreObjectKind;

/// The records each Space admits: a bit for each number, by Space.
#[derive(Default)]
pub(super) struct Admissions(Vec<Vec<u64>>);

impl Admissions {
    pub(super) fn insert(&mut self, space: usize, number: Number) {
        if self.0.len() <= space {
            self.0.resize_with(space + 1, Vec::new);
        }
        let (word, bit) = (number as usize / 64, number % 64);
        let words = &mut self.0[space];
        if words.len() <= word {
            words.resize(word + 1, 0);
        }
        words[word] |= 1 << bit;
    }

    fn holds(&self, space: usize, number: Number) -> bool {
        let (word, bit) = (number as usize / 64, number % 64);
        self.0
            .get(space)
            .and_then(|words| words.get(word))
            .is_some_and(|word| word & (1 << bit) != 0)
    }

    /// The Spaces that admit the record.
    pub(super) fn spaces_of(&self, number: Number) -> Vec<usize> {
        let spaces = 0..self.0.len();
        spaces.filter(|space| self.holds(*space, number)).collect()
    }

    /// A Space that admits a manifest admits its File.
    pub(super) fn admit_files(&mut self, records: &Records) {
        for (file, manifest) in records.all_names() {
            if records.code(*file) != FILE_KIND {
                continue;
            }
            for space in 0..self.0.len() {
                if self.holds(space, *manifest) {
                    self.insert(space, *file);
                }
            }
        }
    }
}

/// Rows that each name one record.
struct NamingRows {
    /// Selects the row's id, its Space if it has one, and the record's id.
    sql: &'static str,
    /// The record's kind; none for an Operation.
    kind: Option<StoreObjectKind>,
    /// What a missing record is, and one of another Space.
    codes: (FsckFindingCode, FsckFindingCode),
}

const NAMING_ROWS: &[NamingRows] = &[
    NamingRows {
        sql: "SELECT worktree_id, space_id, active_operation_id FROM worktrees",
        kind: None,
        codes: (ForeignKeyViolation, CrossSpaceReference),
    },
    NamingRows {
        sql: "SELECT release_publication_id, space_id, json_extract(payload_json,'$.operationId')
              FROM release_publications",
        kind: None,
        codes: (ForeignKeyViolation, CrossSpaceReference),
    },
    NamingRows {
        sql: "SELECT marker_id, space_id, target_step_id FROM markers",
        kind: Some(StoreObjectKind::Step),
        codes: (GcRootInvalid, CrossSpaceReference),
    },
    NamingRows {
        sql: "SELECT release_id, space_id, target_step_id FROM releases",
        kind: Some(StoreObjectKind::Step),
        codes: (GcRootInvalid, CrossSpaceReference),
    },
    NamingRows {
        sql: "SELECT product_object_id, NULL, product_object_id FROM products",
        kind: Some(StoreObjectKind::Product),
        codes: (GcRootInvalid, CrossSpaceReference),
    },
    NamingRows {
        sql: "SELECT space_id, space_id, repository_view_id FROM current_repository_views",
        kind: Some(StoreObjectKind::RepositoryView),
        codes: (CurrentReferenceInvalid, CurrentReferenceInvalid),
    },
    NamingRows {
        sql: "SELECT space_id, space_id, operation_id FROM operation_heads",
        kind: None,
        codes: (CurrentReferenceInvalid, CurrentReferenceInvalid),
    },
];

impl RecordCheck<'_, '_> {
    pub(super) fn read_admissions(&mut self) -> Checked {
        let admissions = &mut self.admissions;
        let (records, context) = (&mut self.records, &mut *self.context);
        let connection = context.connection;
        let visited = self
            .catalog
            .visit_admissions(connection, |space, admitted| {
                let problem = match admitted {
                    Ok((code, _)) if is_history_code(code) => {
                        "admits a history record (never admitted)".to_owned()
                    }
                    Ok(identity) => {
                        let number = records.number(identity);
                        return admissions.insert(records.space(space), number);
                    }
                    Err(error) => error.to_string(),
                };
                context.finding(FsckFinding::new(AdmissionClosureBroken, problem).entity(space));
            });
        visited.map_err(native)?;
        Ok(())
    }

    pub(super) fn check_names(&mut self) {
        for index in 0..self.records.all_names().len() {
            let (source, target) = self.records.all_names()[index];
            if self.is_optional(source, target) {
                continue;
            }
            if self.is_missing(target) {
                if let Some(finding) = self.missing(source, target) {
                    self.finding(finding);
                }
            } else if self.records.is_sound(target) {
                self.check_spaces(source, target);
            }
        }
    }

    /// Whether a Space, or the Store, may hold `source` without `target`: a
    /// File with another manifest, a Conflict without a Step it comes from
    /// (`Reference::Origin`).
    fn is_optional(&self, source: Number, target: Number) -> bool {
        let kind = |number| kind_of_code(self.records.code(number));
        self.records.code(source) == FILE_KIND
            || (kind(source) == Some(StoreObjectKind::Conflict)
                && kind(target) == Some(StoreObjectKind::Step))
    }

    /// The finding for a record that `source` names and the Store lacks; none
    /// when the rebuild of a manifest told it.
    fn missing(&self, source: Number, target: Number) -> Option<FsckFinding> {
        let (from, to) = (self.records.code(source), self.records.code(target));
        let id = self.records.id(source);
        let message = format!("names {}, which is missing", self.records.describe(target));
        let finding = |code| FsckFinding::new(code, message);
        Some(match (kind_of_code(from), kind_of_code(to)) {
            (Some(StoreObjectKind::FileManifest), _) => return None,
            (Some(StoreObjectKind::Tree), _) => finding(TreeClosureBroken).object(id),
            (Some(StoreObjectKind::Step), Some(StoreObjectKind::Step)) => {
                finding(StepParentMissing).entity(id)
            }
            (Some(_), _) => finding(AdmissionClosureBroken).object(id),
            (None, Some(_)) => finding(GcRootInvalid).entity(id),
            (None, None) if from == OPERATION_KIND => finding(OperationParentMissing).entity(id),
            (None, None) => finding(ForeignKeyViolation).entity(id),
        })
    }

    /// What a record names is in its own Space, and is admitted to every Space
    /// that admits the record.
    fn check_spaces(&mut self, source: Number, target: Number) {
        let owner = self.records.owner(source);
        for space in 0..self.records.spaces().len() {
            let owned = owner == Some(space);
            if !owned && !self.admissions.holds(space, source) {
                continue;
            }
            let belongs = if owned {
                self.belongs(space, target)
            } else {
                self.admissions.holds(space, target)
            };
            // Beside an unreadable pack, its admission may be there.
            if belongs || self.may_be_unreadable(target) {
                continue;
            }
            let (source, target) = (self.records.id(source), self.records.describe(target));
            self.finding(if owned {
                let message = format!("names {target}, which is not in its Space");
                FsckFinding::new(CrossSpaceReference, message).entity(source)
            } else {
                let message = format!("transitive {target} is not admitted to the same Space");
                FsckFinding::new(AdmissionClosureBroken, message)
                    .object(source)
                    .entity(&self.records.spaces()[space])
            });
        }
    }

    /// Whether a record is in `space`: a View or history record names it, and
    /// any object is admitted there.
    fn belongs(&self, space: usize, number: Number) -> bool {
        let owner = self.records.owner(number);
        owner.is_none_or(|owner| owner == space)
            && (is_history_code(self.records.code(number)) || self.admissions.holds(space, number))
    }

    /// Every File a Tree names has a manifest, admitted to each Space that
    /// admits the Tree.
    pub(super) fn check_files(&mut self) {
        let missing: Vec<(Number, Number)> = self
            .files
            .iter()
            .filter(|(file, _)| self.is_missing(**file))
            .map(|(file, named)| (*file, named.tree))
            .collect();
        for (file, tree) in missing {
            let message = format!(
                "names {}, which has no manifest",
                self.records.describe(file)
            );
            let tree = self.records.id(tree);
            self.finding(FsckFinding::new(TreeClosureBroken, message).object(tree));
        }
        for space in 0..self.records.spaces().len() {
            let unadmitted: Vec<Number> = self
                .files
                .keys()
                .copied()
                .filter(|file| self.named_files.holds(space, *file))
                .filter(|file| !self.admissions.holds(space, *file))
                .filter(|file| self.records.is_sound(*file) && !self.may_be_unreadable(*file))
                .collect();
            for file in unadmitted {
                let message = "a Tree of the Space names this File, none of whose manifests \
                               is admitted to it";
                let finding = FsckFinding::new(AdmissionClosureBroken, message)
                    .object(self.records.id(file))
                    .entity(&self.records.spaces()[space]);
                self.finding(finding);
            }
        }
    }

    /// Checks the records that rows name, and returns the objects among them:
    /// what the rows retain.
    pub(super) fn check_naming_rows(&mut self) -> Checked<BTreeSet<Number>> {
        let connection = self.context.connection;
        let mut roots = BTreeSet::new();
        for rows in NAMING_ROWS {
            let mut statement = connection.prepare(rows.sql)?;
            let mut found = statement.query([])?;
            while let Some(row) = found.next()? {
                let (id, space): (String, Option<String>) = (row.get(0)?, row.get(1)?);
                let Some(record) = row.get::<_, Option<String>>(2)? else {
                    continue;
                };
                let space = space.map(|space| self.records.space(&space));
                let target = self.check_naming_row(rows, id, space, &record)?;
                roots.extend(target.filter(|_| rows.kind.is_some()));
            }
        }
        Ok(roots)
    }

    /// Checks one row, and returns the sound record it retains.
    fn check_naming_row(
        &mut self,
        rows: &NamingRows,
        id: String,
        space: Option<usize>,
        record: &str,
    ) -> Checked<Option<Number>> {
        let Some(number) = self.row_target(rows.kind, record)? else {
            let message = format!("{record} is not a valid id");
            self.finding(FsckFinding::new(ForeignKeyViolation, message).entity(id));
            return Ok(None);
        };
        let (missing, foreign) = rows.codes;
        if self.is_missing(number) {
            let message = format!("names {}, which is missing", self.records.describe(number));
            self.finding(FsckFinding::new(missing, message).entity(id));
            return Ok(None);
        }
        if !self.records.is_sound(number) {
            return Ok(None);
        }
        let Some(space) = space else {
            // A Product retains what it names only while a Space admits it.
            let admitted = !self.admissions.spaces_of(number).is_empty();
            return Ok(admitted.then_some(number));
        };
        if !self.belongs(space, number) && !self.may_be_unreadable(number) {
            let target = self.records.describe(number);
            let message = format!("names {target}, which is not in its Space");
            self.finding(FsckFinding::new(foreign, message).entity(id));
        }
        Ok(Some(number))
    }

    /// The number of the record a row names, unless its id is not one.
    fn row_target(&mut self, kind: Option<StoreObjectKind>, id: &str) -> Checked<Option<Number>> {
        let Some(kind) = kind else {
            return Ok(Some(self.records.history_number(OPERATION_KIND, id)));
        };
        let Some(id) = valid_object_id(kind, id) else {
            return Ok(None);
        };
        let identity = identity_of(&id).map_err(native)?;
        Ok(Some(self.records.number(identity)))
    }
}
