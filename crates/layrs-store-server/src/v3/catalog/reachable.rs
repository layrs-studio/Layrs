use super::*;

/// Every object below a root, with the path it is reached at. Paths only
/// accumulate through hierarchical Trees; a basename elsewhere never matches.
/// Edges are looked up parent by parent (`OFFSET 0` keeps a lookup from being
/// planned as a join), so a walk costs what it enters whatever the planner
/// knows of the tables. It stops 256 edges below the root: what lies deeper
/// is claimed from a nearer Step.
macro_rules! walk {
    ($($edges:literal),+) => {
        concat!(
            r#"
        WITH RECURSIVE reachable(object_id,repo_path,depth) AS (
            SELECT $2::TEXT,''::TEXT,0
            UNION
            SELECT edge.target,edge.path,parent.depth+1
            FROM reachable parent CROSS JOIN LATERAL ("#,
            $($edges,)+
            r#"
                UNION ALL SELECT root_tree_id,parent.repo_path FROM steps WHERE step_id=parent.object_id
                UNION ALL SELECT step_id,parent.repo_path FROM repository_view_layer_heads WHERE space_id=$1 AND repository_view_id=parent.object_id
                UNION ALL SELECT marker_product_object_id,parent.repo_path FROM repository_view_markers WHERE space_id=$1 AND repository_view_id=parent.object_id
                UNION ALL SELECT release_product_object_id,parent.repo_path FROM repository_view_releases WHERE space_id=$1 AND repository_view_id=parent.object_id
                UNION ALL SELECT step_id,parent.repo_path FROM product_step_dependencies WHERE space_id=$1 AND product_object_id=parent.object_id
                UNION ALL SELECT dependency_product_object_id,parent.repo_path FROM product_dependencies WHERE space_id=$1 AND product_object_id=parent.object_id
                UNION ALL SELECT policy_product_object_id,parent.repo_path FROM policy_set_entries WHERE space_id=$1 AND policy_set_id=parent.object_id
            ) edge(target,path)
            WHERE parent.depth<256
              AND (SELECT availability_state FROM space_object_availability WHERE space_id=$1 AND object_id=edge.target)='available'
              AND (SELECT verification_state FROM canonical_objects WHERE object_id=edge.target)='verified'
        )"#
        )
    };
}

/// The targets a walk reaches. Each one is looked up in the rows walked so far
/// (`OFFSET 0`, again, keeps this from being a join): the walk goes no further
/// than the last target found.
macro_rules! found {
    () => {
        r#"SELECT target FROM UNNEST($3::TEXT[]) wanted(target)
        WHERE EXISTS (SELECT 1 FROM reachable WHERE object_id=target OFFSET 0)"#
    };
}

/// Steps, their root Trees and the products between them.
const HISTORY: &str = concat!(
    walk!(
        "SELECT parent_step_id,parent.repo_path FROM step_parents WHERE step_id=parent.object_id"
    ),
    found!()
);

/// The history and all content below it.
const CONTENT: &str = concat!(
    walk!(
        "SELECT parent_step_id,parent.repo_path FROM step_parents WHERE step_id=parent.object_id",
        r#"
                UNION ALL SELECT COALESCE(e.target_object_id,m.file_manifest_id),parent.repo_path
                FROM canonical_object_edges e LEFT JOIN LATERAL (
                    SELECT file_manifest_id FROM file_manifests WHERE file_id=e.target_file_id OFFSET 0
                ) m ON TRUE
                WHERE e.source_object_id=parent.object_id"#
    ),
    found!()
);

/// The targets found anywhere below the root, through the whole Step history.
/// Content is only searched for what the history does not name itself.
pub(super) async fn rooted_reachable(
    db: &mut sqlx::PgConnection,
    space: &SpaceId,
    root: &ObjectId,
    targets: &[&str],
) -> V3StoreResult<BTreeSet<String>> {
    // A root reaches itself: a claim that names it needs no walk.
    let mut found = BTreeSet::from([root.to_string()]);
    for walk in [HISTORY, CONTENT] {
        let wanted: Vec<_> = targets.iter().filter(|id| !found.contains(**id)).collect();
        if wanted.is_empty() {
            break;
        }
        let reached: Vec<String> = sqlx::query_scalar(walk)
            .bind(space.as_str())
            .bind(root.as_str())
            .bind(wanted)
            .fetch_all(&mut *db)
            .await?;
        found.extend(reached);
    }
    Ok(found)
}

/// An object, or the reconstruction of a file, claimed at an exact path.
pub(super) struct PathClaim<'a> {
    pub target: &'a str,
    pub path: &'a str,
    pub file: bool,
}

/// Indexes of the claims found below the root. One walk serves them all; it
/// only enters the ancestors of a claimed path.
pub(super) async fn rooted_reachable_paths(
    db: &mut sqlx::PgConnection,
    space: &SpaceId,
    root: &ObjectId,
    claims: &[PathClaim<'_>],
) -> V3StoreResult<BTreeSet<usize>> {
    let mut entered = BTreeSet::from([""]);
    for claim in claims {
        entered.extend(
            claim
                .path
                .match_indices('/')
                .map(|(end, _)| &claim.path[..end]),
        );
        entered.insert(claim.path);
    }
    let found: Vec<i64> = sqlx::query_scalar(concat!(
        walk!(
            r#"
                SELECT COALESCE(e.target_object_id,m.file_manifest_id),e.path
                FROM (
                    SELECT target_object_id,target_file_id,
                           CASE WHEN repo_path IS NULL THEN parent.repo_path WHEN parent.repo_path='' THEN repo_path
                                ELSE parent.repo_path || '/' || repo_path END AS path
                    FROM canonical_object_edges WHERE source_object_id=parent.object_id
                ) e LEFT JOIN LATERAL (
                    SELECT file_manifest_id FROM file_manifests WHERE file_id=e.target_file_id OFFSET 0
                ) m ON TRUE
                WHERE e.path=ANY($3)"#
        ),
        r#", claimed AS MATERIALIZED (
            SELECT * FROM UNNEST($4::TEXT[],$5::TEXT[],$6::BOOLEAN[]) WITH ORDINALITY AS c(target,path,file,ordinal)
        )
        SELECT c.ordinal FROM claimed c JOIN reachable r ON r.object_id=c.target AND r.repo_path=c.path WHERE NOT c.file
        UNION SELECT c.ordinal FROM reachable r CROSS JOIN LATERAL (
            SELECT target_file_id,CASE WHEN repo_path IS NULL THEN r.repo_path WHEN r.repo_path='' THEN repo_path
                                       ELSE r.repo_path || '/' || repo_path END AS path
            FROM canonical_object_edges WHERE source_object_id=r.object_id AND target_file_id IS NOT NULL OFFSET 0
        ) e JOIN claimed c ON c.file AND c.target=e.target_file_id AND c.path=e.path
    "#
    ))
    .bind(space.as_str())
    .bind(root.as_str())
    .bind(entered.into_iter().collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.target).collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.path).collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.file).collect::<Vec<_>>())
    .fetch_all(&mut *db)
    .await?;
    Ok(found
        .into_iter()
        .map(|ordinal| ordinal as usize - 1)
        .collect())
}
