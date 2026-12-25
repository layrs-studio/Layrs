//! A step closure sends what the client lacks, and reads no more for it.
use super::{built_project::Project, *};

const CHUNKS: u8 = 9;
const CHUNK_BYTES: usize = 128 * 1024;

async fn answer(project: &Project<'_>, wanted: &Step, held: &Step) -> Vec<(ObjectKind, Vec<u8>)> {
    let request = StepClosureRequest {
        protocol: SyncV3Protocol::V3,
        message_type: StepClosureRequestType::Request,
        space_id: project.space.clone(),
        authorization_epoch: project.bootstrap().await.authorization_epoch,
        wanted_step_ids: vec![wanted.id().clone()],
        held_step_ids: vec![held.id().clone()],
        received_objects: 0,
    };
    let answer = project
        .facade
        .step_closure(project.principal, request)
        .await;
    let mut answer = answer.unwrap();
    let mut bytes = vec![];
    while let Some(piece) = answer.next().await {
        bytes.extend(piece.unwrap());
    }
    let records = zstd::stream::decode_all(&*bytes).unwrap();
    let mut records = ClosureReader::new(&*records, 0);
    let mut objects = vec![];
    while let Some(object) = records.object(u64::MAX).unwrap() {
        objects.push(object);
    }
    objects
}

pub async fn run(
    pool: &sqlx::PgPool,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
) {
    let mut project = Project::new(facade, principal, "step-closure").await;
    let start = project.bootstrap().await;
    let file = project.file(b"text", CHUNK_BYTES).await;
    let folder = project.tree(vec![("file".into(), file)]).await;
    let docs = project.tree(vec![("folder".into(), folder)]).await;
    let high = project.step(&[], &[("docs", &docs)]).await;
    let mut deep = docs;
    for name in ["c", "b", "a"] {
        deep = project.tree(vec![(name.into(), deep)]).await;
    }
    let low = project.step(&[&high], &[("moved", &deep)]).await;
    let bytes = (0..CHUNKS).map(|n| vec![n; CHUNK_BYTES]);
    let bytes = bytes.collect::<Vec<_>>().concat();
    assert!(bytes.len() as u64 > MAX_CLOSURE_FILE_BYTES);
    let large = project.file(&bytes, CHUNK_BYTES).await;
    let last = project.step(&[&low], &[("large", &large)]).await;
    let steps = vec![high.clone(), low.clone(), last.clone()];
    project
        .publish(&start, steps, vec![], "closure", LayerMutationMode::Advance)
        .await;

    // The Step, its root and the three folders above the one that moved.
    let kinds = |objects: Vec<(ObjectKind, Vec<u8>)>| -> Vec<ObjectKind> {
        objects.into_iter().map(|(kind, _)| kind).collect()
    };
    let moved = kinds(answer(&project, &low, &high).await);
    assert_eq!(moved[0], ObjectKind::Step);
    assert_eq!(moved[1..], [ObjectKind::Tree; 4]);

    // A large File is claimed by itself: its Chunks are not even looked up.
    let read = rows_read(pool, &["file_manifest_chunks"]).await;
    let large = kinds(answer(&project, &last, &low).await);
    assert_eq!(large, [ObjectKind::Step, ObjectKind::Tree]);
    let read = rows_read(pool, &["file_manifest_chunks"]).await - read;
    assert_eq!(read, 0);
}
