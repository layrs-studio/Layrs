//! One answer with all that some Steps and their history name, without what the
//! Steps the client holds already include.
use super::{
    AuthorizationCheck, PgRootedFetchResolver, PgV3Repository, PrincipalContext, SpaceAuthority,
    V3Action, V3StoreError, V3StoreResult, load_space_descriptors, read_canonical_object,
    space_access::full_access,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use layrs_core::scm::{SpaceId, Tree, TreeEntryTarget};
use layrs_graph::scm::READS_PER_STEP;
use layrs_sync::v3::{
    ClosureWriter, MAX_CLOSURE_FILE_BYTES, ObjectDescriptor, ObjectKind, PrincipalId,
    StepClosureRequest,
};
use sqlx::Row;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, Weak},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

/// Steps an answer may carry.
const MAX_STEPS: usize = 100_000;
/// Objects, or Files, looked up together. Access is checked again for each lot.
const LOT: usize = 1_024;
/// Objects read from the CAS side by side.
const READS: usize = 16;
const MAX_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
/// Compressed bytes that leave together.
const PIECE_BYTES: usize = 64 * 1024;
/// Pieces that wait for the client before the server stops reading.
const WAITING_PIECES: usize = 4;
/// A client that takes nothing for so long is gone.
const CLIENT_SILENCE: Duration = Duration::from_secs(120);
/// Answers a principal gets side by side. Its other requests wait.
const ANSWERS: usize = 8;

/// The answers in progress of each principal.
#[derive(Clone, Default)]
pub(super) struct AnswerTurns(Arc<Mutex<BTreeMap<PrincipalId, Weak<Semaphore>>>>);
impl AnswerTurns {
    async fn take(&self, principal: &PrincipalId) -> OwnedSemaphorePermit {
        let turns = {
            let mut principals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            principals.retain(|_, turns| turns.strong_count() > 0);
            let current = principals.get(principal).and_then(Weak::upgrade);
            current.unwrap_or_else(|| {
                let turns = Arc::new(Semaphore::new(ANSWERS));
                principals.insert(principal.clone(), Arc::downgrade(&turns));
                turns
            })
        };
        turns.acquire_owned().await.expect("never closed")
    }
}

struct MissingStep {
    root_tree: String,
    parents: Vec<String>,
}

/// The held Steps that the missing ones stand on.
fn below(steps: &BTreeMap<String, MissingStep>) -> BTreeSet<&str> {
    let parents = steps.values().flat_map(|step| &step.parents);
    let held = parents.filter(|id| !steps.contains_key(*id));
    held.map(String::as_str).collect()
}

impl PgV3Repository {
    /// The Steps are chosen before this returns; the stream then ends with an
    /// error, never quietly, when access is withdrawn or an object is damaged.
    pub async fn step_closure(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        request: StepClosureRequest,
    ) -> V3StoreResult<impl Stream<Item = V3StoreResult<Bytes>> + Send + 'static> {
        if request.authorization_epoch != authority.authorization_epoch {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        let (pieces, mut answer) = mpsc::channel(WAITING_PIECES);
        let closure = Closure {
            repository: self.clone(),
            space: authority.space_id.clone(),
            checks: [V3Action::PlanFetch, V3Action::FetchObject]
                .map(|action| authority.check(principal, action)),
            named: BTreeSet::new(),
            received: request.received_objects,
            objects: 0,
            records: ClosureWriter::new(
                zstd::stream::write::Encoder::new(Vec::new(), 0)?,
                request.received_objects,
            ),
            pieces,
            _turn: self.answer_turns().take(&principal.principal_id).await,
        };
        closure.require_access().await?;
        let wanted: Vec<_> = request
            .wanted_step_ids
            .iter()
            .map(|id| id.as_str())
            .collect();
        let held: Vec<_> = request.held_step_ids.iter().map(|id| id.as_str()).collect();
        let steps = closure.missing_steps(&wanted, &held).await?;
        tokio::spawn(async move {
            let pieces = closure.pieces.clone();
            if let Err(error) = closure.send(&wanted_first(&request, &steps), &steps).await {
                // Nobody listens any more when the client is gone.
                let _ = pieces.send_timeout(Err(error), CLIENT_SILENCE).await;
            }
        });
        Ok(stream::poll_fn(move |context| answer.poll_recv(context)))
    }
}

/// The missing Steps from the wanted ones to the oldest: neighbours resemble
/// each other, which the compression uses.
fn wanted_first(
    request: &StepClosureRequest,
    steps: &BTreeMap<String, MissingStep>,
) -> Vec<String> {
    let mut order: Vec<String> = Vec::with_capacity(steps.len());
    let mut met = BTreeSet::new();
    let mut add = |order: &mut Vec<String>, id: &str| {
        if steps.contains_key(id) && met.insert(id.to_owned()) {
            order.push(id.to_owned());
        }
    };
    for id in &request.wanted_step_ids {
        add(&mut order, id.as_str());
    }
    let mut next = 0;
    while let Some(id) = order.get(next) {
        for parent in &steps[id].parents {
            add(&mut order, parent);
        }
        next += 1;
    }
    order
}

/// What Trees and Conflicts name, in their order.
#[derive(Default)]
struct Named {
    objects: Vec<String>,
    files: Vec<String>,
}
impl Named {
    fn add_tree(&mut self, tree: &Tree) {
        for entry in tree.entries() {
            match entry.target() {
                TreeEntryTarget::File { file_id } => self.files.push(file_id.to_string()),
                TreeEntryTarget::Tree { tree_id } => self.objects.push(tree_id.to_string()),
                TreeEntryTarget::Symlink { symlink_id } => {
                    self.objects.push(symlink_id.to_string());
                }
                TreeEntryTarget::Tombstone { tombstone_id } => {
                    self.objects.push(tombstone_id.to_string());
                }
                TreeEntryTarget::Conflict { conflict_id } => {
                    self.objects.push(conflict_id.to_string());
                }
            }
        }
    }
}

struct Closure {
    repository: PgV3Repository,
    space: SpaceId,
    checks: [AuthorizationCheck; 2],
    /// Objects and Files already taken into the answer.
    named: BTreeSet<String>,
    /// Objects the client has from an answer cut short, and those met so far.
    received: u64,
    objects: u64,
    records: ClosureWriter<zstd::stream::write::Encoder<'static, Vec<u8>>>,
    pieces: mpsc::Sender<V3StoreResult<Bytes>>,
    _turn: OwnedSemaphorePermit,
}

impl Closure {
    /// The answer covers every path: it is for principals no path is closed to.
    async fn require_access(&self) -> V3StoreResult<()> {
        let authorizer = self.repository.authorizer();
        let decisions = authorizer.authorize_all(&self.checks).await?;
        match decisions.iter().all(full_access) {
            true => Ok(()),
            false => Err(V3StoreError::InvalidCapability),
        }
    }

    /// The `wanted` Steps of this Space and their ancestors, without the `held`
    /// ones and theirs.
    async fn missing_steps(
        &self,
        wanted: &[&str],
        held: &[&str],
    ) -> V3StoreResult<BTreeMap<String, MissingStep>> {
        let pool = self.repository.pool();
        let held: Vec<String> = sqlx::query_scalar(
            "SELECT step_id FROM space_steps WHERE space_id=$1 AND step_id=ANY($2)",
        )
        .bind(self.space.as_str())
        .bind(held)
        .fetch_all(pool)
        .await?;
        let rows = sqlx::query(
            r#"
            WITH RECURSIVE missing(step_id) AS (
                SELECT step_id FROM space_steps WHERE space_id=$1 AND step_id=ANY($2) AND step_id<>ALL($3)
                UNION
                SELECT parent.id FROM missing CROSS JOIN LATERAL (
                    SELECT parent_step_id FROM step_parents WHERE step_id=missing.step_id OFFSET 0
                ) parent(id) WHERE parent.id<>ALL($3)
            )
            SELECT step.*,ARRAY(SELECT parent_step_id FROM step_parents WHERE step_id=step.step_id ORDER BY ordinal) AS parents
            FROM missing CROSS JOIN LATERAL (
                SELECT step_id,root_tree_id FROM steps WHERE step_id=missing.step_id OFFSET 0
            ) step LIMIT $4
            "#,
        )
        .bind(self.space.as_str())
        .bind(wanted)
        .bind(&held)
        .bind(MAX_STEPS as i64 + 1)
        .fetch_all(pool)
        .await?;
        if rows.len() > MAX_STEPS {
            return Err(V3StoreError::LimitExceeded {
                resource: "step closure",
                limit: MAX_STEPS as u64,
            });
        }
        let mut steps: BTreeMap<_, _> = rows
            .iter()
            .map(|row| {
                let step = MissingStep {
                    root_tree: row.get("root_tree_id"),
                    parents: row.get("parents"),
                };
                (row.get::<String, _>("step_id"), step)
            })
            .collect();
        // As in `layrs_graph::scm::steps_beyond`.
        let stops = below(&steps);
        let reached_first_step = steps.values().any(|step| step.parents.is_empty());
        let below_all = |id: &str| !reached_first_step && stops.len() == 1 && stops.contains(id);
        let unread: Vec<_> = held.iter().filter(|id| !below_all(id)).collect();
        if !unread.is_empty() && !steps.is_empty() {
            let included: Vec<String> = sqlx::query_scalar(
                r#"
                WITH RECURSIVE held(step_id) AS (
                    SELECT UNNEST($1::TEXT[])
                    UNION
                    SELECT parent.id FROM held CROSS JOIN LATERAL (
                        SELECT parent_step_id FROM step_parents WHERE step_id=held.step_id OFFSET 0
                    ) parent(id)
                )
                SELECT step_id FROM held LIMIT $2
                "#,
            )
            .bind(unread)
            .bind((steps.len() * READS_PER_STEP) as i64)
            .fetch_all(pool)
            .await?;
            for id in included {
                steps.remove(&id);
            }
        }
        Ok(steps)
    }

    async fn send(
        mut self,
        order: &[String],
        steps: &BTreeMap<String, MissingStep>,
    ) -> V3StoreResult<()> {
        self.add(order.iter().cloned()).await?;
        // The Trees of the held Steps the missing ones stand on are compared
        // with theirs, one depth at a time: what both name is held.
        let mut held: BTreeSet<String> =
            sqlx::query_scalar("SELECT root_tree_id FROM steps WHERE step_id=ANY($1)")
                .bind(Vec::from_iter(below(steps)))
                .fetch_all(self.repository.pool())
                .await?
                .into_iter()
                .collect();
        let mut objects: Vec<_> = order.iter().map(|id| steps[id].root_tree.clone()).collect();
        while !objects.is_empty() {
            let new: Vec<_> = objects
                .iter()
                .filter(|id| !held.contains(*id))
                .cloned()
                .collect();
            for id in &objects {
                held.remove(id);
            }
            let below = self.named_by_held(held).await?;
            let named = self.add(new).await?;
            let files: BTreeSet<_> = below.files.into_iter().collect();
            self.add_files(named.files.into_iter().filter(|id| !files.contains(id)))
                .await?;
            held = below.objects.into_iter().collect();
            objects = named.objects;
        }
        let end = self.records.end()?.finish()?;
        let sent = self.pieces.send_timeout(Ok(end.into()), CLIENT_SILENCE);
        sent.await.map_err(|_| client_gone())
    }

    async fn named_by_held(&self, trees: BTreeSet<String>) -> V3StoreResult<Named> {
        let mut named = Named::default();
        for lot in trees.into_iter().collect::<Vec<_>>().chunks(LOT) {
            let mut objects = self.read(lot, lot.len()).await?;
            while let Some(object) = objects.next().await {
                let (descriptor, bytes) = object?;
                if descriptor.kind == ObjectKind::Tree {
                    named.add_tree(&parsed_tree(&bytes)?);
                }
            }
        }
        Ok(named)
    }

    /// Adds the objects not in the answer yet, and returns what they name.
    async fn add(&mut self, ids: impl IntoIterator<Item = String>) -> V3StoreResult<Named> {
        let new: Vec<_> = ids
            .into_iter()
            .filter(|id| self.named.insert(id.clone()))
            .collect();
        let mut named = Named::default();
        for lot in new.chunks(LOT) {
            self.require_access().await?;
            if self.pieces.is_closed() {
                return Err(client_gone());
            }
            let received = self.received.saturating_sub(self.objects) as usize;
            let mut objects = self.read(lot, received).await?;
            while let Some(object) = objects.next().await {
                let (descriptor, bytes) = object?;
                match descriptor.kind {
                    ObjectKind::Tree => named.add_tree(&parsed_tree(&bytes)?),
                    ObjectKind::Conflict => self.add_conflict(&descriptor, &mut named).await?,
                    _ => (),
                }
                self.record(descriptor.kind, &bytes).await?;
            }
        }
        Ok(named)
    }

    /// A Conflict does not tell the Files it names from other objects.
    async fn add_conflict(
        &self,
        conflict: &ObjectDescriptor,
        named: &mut Named,
    ) -> V3StoreResult<()> {
        let targets: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT target_object_id,target_file_id FROM canonical_object_edges WHERE source_object_id=$1 ORDER BY ordinal",
        )
        .bind(conflict.object_id.as_str())
        .fetch_all(self.repository.pool())
        .await?;
        for (object, file) in targets {
            named.objects.extend(object);
            named.files.extend(file);
        }
        Ok(())
    }

    /// Adds the Manifest and the Chunks of the Files small enough.
    async fn add_files(&mut self, ids: impl IntoIterator<Item = String>) -> V3StoreResult<()> {
        let new: Vec<_> = ids
            .into_iter()
            .filter(|id| self.named.insert(id.clone()))
            .collect();
        for lot in new.chunks(LOT) {
            let files = PgRootedFetchResolver::file_objects(&self.repository, &self.space, lot);
            let mut objects = Vec::new();
            for (manifest, chunks) in files.await? {
                let bytes: u64 = chunks.iter().map(|chunk| chunk.canonical_byte_len).sum();
                if bytes <= MAX_CLOSURE_FILE_BYTES {
                    objects.push(manifest.to_string());
                    objects.extend(chunks.iter().map(|chunk| chunk.object_id.to_string()));
                }
            }
            self.add(objects).await?;
        }
        Ok(())
    }

    /// The objects `ids` available in this Space, in their order. The others
    /// are left out: the client asks for them by name, and is told why. The
    /// client has the `known` first ones: they come without their bytes, but
    /// for the Trees, which name the next ones.
    async fn read(
        &self,
        ids: &[String],
        known: usize,
    ) -> V3StoreResult<impl Stream<Item = V3StoreResult<(ObjectDescriptor, Vec<u8>)>> + Unpin + use<>>
    {
        let wanted: Vec<_> = ids.iter().map(String::as_str).collect();
        let mut descriptors =
            load_space_descriptors(self.repository.pool(), &self.space, &wanted).await?;
        let found: Vec<_> = ids.iter().filter_map(|id| descriptors.remove(id)).collect();
        let cas = self.repository.cas().clone();
        let reads = stream::iter(found.into_iter().enumerate()).map(move |(place, descriptor)| {
            let cas = cas.clone();
            async move {
                let bytes = match place < known && descriptor.kind != ObjectKind::Tree {
                    true => Vec::new(),
                    false => {
                        read_canonical_object(cas.as_ref(), &descriptor, MAX_OBJECT_BYTES).await?
                    }
                };
                Ok((descriptor, bytes))
            }
        });
        Ok(Box::pin(reads.buffered(READS)))
    }

    async fn record(&mut self, kind: ObjectKind, bytes: &[u8]) -> V3StoreResult<()> {
        self.objects += 1;
        if self.objects <= self.received {
            return Ok(());
        }
        self.records.object(kind, bytes)?;
        let compressed = self.records.get_mut().get_mut();
        if compressed.len() >= PIECE_BYTES {
            let piece = std::mem::take(compressed).into();
            let sent = self.pieces.send_timeout(Ok(piece), CLIENT_SILENCE).await;
            sent.map_err(|_| client_gone())?;
        }
        Ok(())
    }
}

fn client_gone() -> V3StoreError {
    V3StoreError::Backend("the client is gone".into())
}

fn parsed_tree(bytes: &[u8]) -> V3StoreResult<Tree> {
    serde_json::from_slice(bytes).map_err(|error| V3StoreError::CorruptObject(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn a_principal_waits_for_its_own_answers_only() {
        let turns = AnswerTurns::default();
        let one = PrincipalId::parse("principal:one").unwrap();
        let other = PrincipalId::parse("principal:other").unwrap();
        let mut taken = Vec::new();
        for _ in 0..ANSWERS {
            taken.push(turns.take(&one).await);
        }
        assert!(turns.take(&one).now_or_never().is_none());
        assert!(turns.take(&other).now_or_never().is_some());
        taken.pop();
        assert!(turns.take(&one).now_or_never().is_some());
    }
}
