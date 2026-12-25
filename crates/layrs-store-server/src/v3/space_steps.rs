//! The Steps a transaction decides on: those it brings, and those of the Space
//! its decision needs, each read once.
use super::{V3StoreError, V3StoreResult};
use layrs_core::scm::{SpaceId, Step, StepId};
use layrs_graph::scm::Ancestry;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};

/// A Space holds no more: one answer still carries its whole history.
const MAX_SPACE_STEPS: usize = 100_000;
/// Steps first read above one that a walk lacks, then twice as many each time.
const NEAREST: i64 = 64;

pub(crate) struct SpaceSteps {
    pool: PgPool,
    space: SpaceId,
    steps: BTreeMap<StepId, Step>,
    new: BTreeSet<StepId>,
}

impl SpaceSteps {
    /// The `brought` Steps, and their parents that the Space has.
    pub async fn with(pool: &PgPool, space: &SpaceId, brought: &[Step]) -> V3StoreResult<Self> {
        let mut steps = Self {
            pool: pool.clone(),
            space: space.clone(),
            steps: BTreeMap::new(),
            new: BTreeSet::new(),
        };
        let parents = brought.iter().flat_map(Step::parent_step_ids);
        let named = brought.iter().map(Step::id).chain(parents);
        steps.load(named, 0).await?;
        for step in brought {
            if steps
                .steps
                .insert(step.id().clone(), step.clone())
                .is_none()
            {
                steps.new.insert(step.id().clone());
            }
        }
        steps.check_room().await?;
        Ok(steps)
    }

    async fn check_room(&self) -> V3StoreResult<()> {
        if self.new.is_empty() {
            return Ok(());
        }
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT FROM space_steps WHERE space_id=$1 LIMIT $2) held",
        )
        .bind(self.space.as_str())
        .bind(MAX_SPACE_STEPS as i64)
        .fetch_one(&self.pool)
        .await?;
        if held as usize + self.new.len() > MAX_SPACE_STEPS {
            return Err(V3StoreError::LimitExceeded {
                resource: "Steps of a Space",
                limit: MAX_SPACE_STEPS as u64,
            });
        }
        Ok(())
    }

    /// Whether the transaction brings this Step to the Space.
    pub fn is_new(&self, id: &StepId) -> bool {
        self.new.contains(id)
    }

    /// Whether the parents of the new Steps are all there.
    pub fn has_parents_of_new(&self) -> bool {
        let mut parents = self
            .new
            .iter()
            .flat_map(|id| self.steps[id].parent_step_ids());
        parents.all(|parent| self.steps.contains_key(parent))
    }

    pub async fn has(
        &mut self,
        ids: impl IntoIterator<Item = &StepId> + Clone,
    ) -> V3StoreResult<bool> {
        self.load(ids.clone(), 0).await?;
        Ok(ids.into_iter().all(|id| self.steps.contains_key(id)))
    }

    pub async fn get(&mut self, id: &StepId) -> V3StoreResult<&Step> {
        self.load([id], 0).await?;
        self.steps.get(id).ok_or(V3StoreError::NotFound)
    }

    /// How `heads` relate.
    pub async fn ancestry(&mut self, heads: &[StepId]) -> V3StoreResult<Ancestry> {
        self.walk(|steps| Ancestry::read(heads, parents_in(steps)))
            .await
    }

    /// The maximal common ancestors of `heads`, sorted.
    pub async fn merge_bases(&mut self, heads: &[StepId]) -> V3StoreResult<Vec<StepId>> {
        self.walk(|steps| Ancestry::read(heads, parents_in(steps))?.merge_bases(parents_in(steps)))
            .await
    }

    /// What was read so far.
    pub fn read(&self) -> &BTreeMap<StepId, Step> {
        &self.steps
    }

    /// Walks the Steps read, again with more of them each time one is lacking.
    async fn walk<T>(
        &mut self,
        walk: impl Fn(&BTreeMap<StepId, Step>) -> Result<T, StepId>,
    ) -> V3StoreResult<T> {
        let mut above = NEAREST;
        loop {
            let lacking = match walk(&self.steps) {
                Ok(answer) => return Ok(answer),
                Err(lacking) => lacking,
            };
            self.load([&lacking], above).await?;
            if !self.steps.contains_key(&lacking) {
                return Err(V3StoreError::NotFound);
            }
            above *= 2;
        }
    }

    /// Reads the Steps `ids` that the Space has, with the `above` nearest ones
    /// above them.
    async fn load(
        &mut self,
        ids: impl IntoIterator<Item = &StepId>,
        above: i64,
    ) -> V3StoreResult<()> {
        let ids = ids.into_iter().filter(|id| !self.steps.contains_key(*id));
        let ids: Vec<_> = ids.map(StepId::as_str).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let records: Vec<String> = sqlx::query_scalar(
            r#"
            WITH RECURSIVE named AS (
                SELECT step_id FROM space_steps WHERE space_id=$1 AND step_id=ANY($2)
            ), near(step_id) AS (
                SELECT step_id FROM named
                UNION
                SELECT parent.id FROM near CROSS JOIN LATERAL (
                    SELECT parent_step_id FROM step_parents WHERE step_id=near.step_id OFFSET 0
                ) parent(id)
            )
            SELECT step.record FROM near CROSS JOIN LATERAL (
                SELECT canonical_record_jcs FROM steps WHERE step_id=near.step_id OFFSET 0
            ) step(record) LIMIT (SELECT count(*) FROM named)+$3
            "#,
        )
        .bind(self.space.as_str())
        .bind(ids)
        .bind(above)
        .fetch_all(&self.pool)
        .await?;
        for record in records {
            let step: Step = serde_json::from_str(&record)
                .map_err(|error| V3StoreError::CorruptObject(error.to_string()))?;
            self.steps.insert(step.id().clone(), step);
        }
        Ok(())
    }
}

fn parents_in(
    steps: &BTreeMap<StepId, Step>,
) -> impl FnMut(&StepId) -> Result<Vec<StepId>, StepId> {
    |id| match steps.get(id) {
        Some(step) => Ok(step.parent_step_ids().to_vec()),
        None => Err(id.clone()),
    }
}
