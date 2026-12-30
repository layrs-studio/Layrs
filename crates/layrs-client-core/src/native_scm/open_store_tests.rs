use super::*;

#[test]
fn a_read_enforces_the_expected_tokens() {
    let root = std::env::temp_dir().join(format!("layrs-open-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let workspace = crate::native_scm::NativeWorkspace::initialize(&root, "Read bindings").unwrap();
    let client = workspace.client();
    let store = client.open_store().unwrap();
    assert_eq!(store.store_id(), &client.store_id);
    store.verify_filesystem_identity().unwrap();
    drop(store);
    // These are wrong expected-token tests, not filesystem replacement tests.
    let wrong = |change: fn(&mut NativeClient)| {
        let mut wrong = client.clone();
        change(&mut wrong);
        wrong.open_store().unwrap_err()
    };
    for error in [
        wrong(|client| client.store_identity = "fs:v1:wrong".into()),
        wrong(|client| client.metadata_identity = "fs:v1:wrong".into()),
    ] {
        assert!(
            matches!(error, NativeClientError::Filesystem(_)),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("Store filesystem identity changed"),
            "{message}"
        );
    }
    let error = wrong(|client| {
        client.store_id = layrs_core::scm::StoreId::parse("store:other").unwrap();
    });
    assert!(
        matches!(
            error,
            NativeClientError::InvalidState("Store identity changed")
        ),
        "{error:?}"
    );
    drop(workspace);
    std::fs::remove_dir_all(root).unwrap();
}
