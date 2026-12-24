use super::*;

/// Every typed repository edge that content can be reached through. Paths only
/// accumulate through hierarchical Trees; a basename elsewhere never matches.
macro_rules! edges {
    ($step_parents:literal) => {
        concat!(
            r#"
        WITH RECURSIVE edges(source,target,component) AS (
            SELECT source_object_id,target_object_id,repo_path FROM canonical_object_edges WHERE target_object_id IS NOT NULL
            UNION ALL SELECT e.source_object_id,m.file_manifest_id,e.repo_path FROM canonical_object_edges e JOIN file_manifests m ON m.file_id=e.target_file_id
            UNION ALL SELECT step_id,root_tree_id,NULL::TEXT FROM steps
            UNION ALL SELECT repository_view_id,step_id,NULL::TEXT FROM repository_view_layer_heads WHERE space_id=$1
            UNION ALL SELECT repository_view_id,marker_product_object_id,NULL::TEXT FROM repository_view_markers WHERE space_id=$1
            UNION ALL SELECT repository_view_id,release_product_object_id,NULL::TEXT FROM repository_view_releases WHERE space_id=$1
            UNION ALL SELECT product_object_id,step_id,NULL::TEXT FROM product_step_dependencies WHERE space_id=$1
            UNION ALL SELECT product_object_id,dependency_product_object_id,NULL::TEXT FROM product_dependencies WHERE space_id=$1
            UNION ALL SELECT policy_set_id,policy_product_object_id,NULL::TEXT FROM policy_set_entries WHERE space_id=$1
"#,
            $step_parents,
            "        ), "
        )
    };
}

/// Any object below the root, through the whole Step history.
pub(super) async fn rooted_reachable(
    pool: &sqlx::PgPool,
    space: &SpaceId,
    root: &ObjectId,
    target: &str,
) -> V3StoreResult<bool> {
    sqlx::query_scalar(concat!(
        edges!("            UNION ALL SELECT step_id,parent_step_id,NULL::TEXT FROM step_parents\n"),
        r#"reachable(object_id,depth) AS (
            SELECT $2::TEXT,0
            UNION
            SELECT edge.target,parent.depth+1
            FROM reachable parent JOIN edges edge ON edge.source=parent.object_id
            JOIN space_object_availability a ON a.space_id=$1 AND a.object_id=edge.target AND a.availability_state='available'
            JOIN canonical_objects o ON o.object_id=edge.target AND o.verification_state='verified'
            WHERE parent.depth<256
        )
        SELECT EXISTS (SELECT 1 FROM reachable WHERE object_id=$3)
    "#
    ))
    .bind(space.as_str())
    .bind(root.as_str())
    .bind(target)
    .fetch_one(pool)
    .await
    .map_err(V3StoreError::from)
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
    pool: &sqlx::PgPool,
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
        edges!(""),
        r#"entered(path) AS MATERIALIZED (SELECT UNNEST($3::TEXT[])),
        claimed AS MATERIALIZED (
            SELECT * FROM UNNEST($4::TEXT[],$5::TEXT[],$6::BOOLEAN[]) WITH ORDINALITY AS c(target,path,file,ordinal)
        ), reachable(object_id,repo_path,depth) AS (
            SELECT $2::TEXT,''::TEXT,0
            UNION
            SELECT edge.target,entered.path,parent.depth+1
            FROM reachable parent JOIN edges edge ON edge.source=parent.object_id
            JOIN entered ON entered.path=CASE WHEN edge.component IS NULL THEN parent.repo_path
                     WHEN parent.repo_path='' THEN edge.component
                     ELSE parent.repo_path || '/' || edge.component END
            JOIN space_object_availability a ON a.space_id=$1 AND a.object_id=edge.target AND a.availability_state='available'
            JOIN canonical_objects o ON o.object_id=edge.target AND o.verification_state='verified'
            WHERE parent.depth<256
        )
        SELECT c.ordinal FROM claimed c JOIN reachable r ON r.object_id=c.target AND r.repo_path=c.path WHERE NOT c.file
        UNION SELECT c.ordinal FROM reachable r JOIN canonical_object_edges e ON e.source_object_id=r.object_id
            JOIN claimed c ON c.file AND c.target=e.target_file_id
             AND c.path=CASE WHEN e.repo_path IS NULL THEN r.repo_path WHEN r.repo_path='' THEN e.repo_path ELSE r.repo_path || '/' || e.repo_path END
    "#
    ))
    .bind(space.as_str())
    .bind(root.as_str())
    .bind(entered.into_iter().collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.target).collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.path).collect::<Vec<_>>())
    .bind(claims.iter().map(|c| c.file).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    Ok(found
        .into_iter()
        .map(|ordinal| ordinal as usize - 1)
        .collect())
}
