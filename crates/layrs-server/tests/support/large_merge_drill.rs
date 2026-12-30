//! What a client accepts to merge, the server admits: a rename Conflict between
//! large projects, and a head that joins many branches.
use super::{built_project::Project, *};

/// Two folders of this many entries, one per side: more than a receipt's paths.
const ENTRIES: usize = 50_001;
/// More than the times that 64 can double.
const BRANCHES: usize = 60;
const FOLDERS: usize = 200;
const MERGES: usize = 10;

pub async fn rename_conflict(facade: &ProductionV3Facade, principal: &AuthenticatedPrincipal) {
    let mut project = Project::new(facade, principal, "large-merge").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let names = |count| (0..count).map(|n| format!("{n:05}"));
    let link = |name| (name, link.clone());
    let large = project.tree(names(ENTRIES).map(link).collect()).await;
    let larger = project.tree(names(ENTRIES + 1).map(link).collect()).await;
    let file = project.file(b"before", 4096).await;
    let before = project.tree(vec![("file".into(), file)]).await;
    let file = project.file(b"after", 4096).await;
    let after = project.tree(vec![("file".into(), file)]).await;
    let base = project
        .step(&[], &[("large", &large), ("old", &before)])
        .await;
    let renamed = project
        .step(&[&base], &[("large", &large), ("new", &before)])
        .await;
    let changed = project
        .step(&[&base], &[("large", &larger), ("old", &after)])
        .await;
    let (merged, weave) = project.merge(&base, &renamed, &changed).await;
    let ProductEnvelope::Weave { record, .. } = &weave else {
        unreachable!()
    };
    assert_eq!(record.outcome, WeaveOutcome::Conflicted);
    let steps = vec![base, renamed, changed, merged];
    let products = vec![weave];
    project
        .publish(
            &start,
            steps,
            products,
            "rename",
            LayerMutationMode::Advance,
        )
        .await;
}

pub async fn many_branches(facade: &ProductionV3Facade, principal: &AuthenticatedPrincipal) {
    let mut project = Project::new(facade, principal, "many-branches").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let base = project.step(&[], &[("base", &link)]).await;
    let mut steps = vec![base.clone()];
    for n in 0..BRANCHES {
        let entry = (&*format!("branch-{n}"), &link);
        steps.push(project.step(&[&base], &[entry]).await);
    }
    let branches: Vec<_> = steps[1..].iter().collect();
    steps.push(project.step(&branches, &[("joined", &link)]).await);
    project
        .publish(&start, steps, vec![], "join", LayerMutationMode::Advance)
        .await;
    // Written before the join was received: the server relates the two heads.
    let other = project.step(&[&base], &[("other", &link)]).await;
    project
        .publish(
            &start,
            vec![other],
            vec![],
            "other",
            LayerMutationMode::Integrate,
        )
        .await;
    assert_eq!(project.bootstrap().await.layers[0].head_step_ids.len(), 2);
}

/// A merge is checked against its result, which the transaction read already.
pub async fn many_merges(
    pool: &sqlx::PgPool,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
) {
    let mut project = Project::new(facade, principal, "many-merges").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let mut folders = vec![];
    for n in 0..FOLDERS {
        let entry = (format!("entry-{n}"), link.clone());
        folders.push((format!("{n}"), project.tree(vec![entry]).await));
    }
    let large = project.tree(folders).await;
    let mut entries = vec![(String::from("large"), &large)];
    let mut steps = vec![project.step(&[], &[("large", &large)]).await];
    let mut products = vec![];
    for n in 0..MERGES {
        let base = steps.last().unwrap().clone();
        let [left, right] = ["left", "right"].map(|side| (format!("{side}-{n}"), &link));
        let with = |more: &[&(String, &'_ TreeEntryTarget)]| -> Vec<(String, TreeEntryTarget)> {
            let entries = entries.iter().chain(more.iter().copied());
            entries
                .map(|(name, target)| (name.clone(), (*target).clone()))
                .collect()
        };
        let sides = [with(&[&left]), with(&[&right])];
        entries.extend([left, right]);
        for side in &sides {
            let side: Vec<_> = side
                .iter()
                .map(|(name, target)| (&**name, target))
                .collect();
            steps.push(project.step(&[&base], &side).await);
        }
        let [source, target] = &steps[steps.len() - 2..] else {
            unreachable!()
        };
        let (merged, weave) = project.merge(&base, source, target).await;
        steps.push(merged);
        products.push(weave);
    }
    let read = rows_read(pool, &["canonical_objects"]).await;
    project
        .publish(
            &start,
            steps,
            products,
            "merges",
            LayerMutationMode::Advance,
        )
        .await;
    let read = rows_read(pool, &["canonical_objects"]).await - read;
    assert!(read < (2 * MERGES * FOLDERS) as i64, "{read} rows read");
}
