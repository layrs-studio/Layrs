use layrs_core::scm::{ActorId, DeviceId, StoreId};
use layrs_store_local::scm_v1::{self, LocalIdentity, NativeScmReader};
use std::fs;

mod common;
use common::TestRoot;

#[test]
fn registry_scope_canonical_bytes_and_limits_are_authoritative() {
    let dir = TestRoot::new("identity");
    let store = scm_v1::init(&dir.0, StoreId::parse("store:identity-tests").unwrap()).unwrap();
    assert!(scm_v1::local_identity(&store).unwrap().is_none());
    drop(store);
    let identity = LocalIdentity {
        actor_id: ActorId::parse("actor:test").unwrap(),
        device_id: Some(DeviceId::parse("device:test").unwrap()),
        display_name: Some("Test".into()),
    };
    let store = scm_v1::open_exclusive(&dir.0).unwrap();
    scm_v1::configure_local_identity(&store, identity.clone()).unwrap();
    let path = store.layout().metadata_dir().join("local-identities.json");
    let original = fs::read(&path).unwrap();
    let invalid = LocalIdentity {
        display_name: Some("\n".into()),
        ..identity.clone()
    };
    assert!(scm_v1::configure_local_identity(&store, invalid).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    drop(store);
    let store = scm_v1::open(&dir.0).unwrap();
    assert_eq!(scm_v1::local_identity(&store).unwrap(), Some(identity));
    drop(store);
    for damaged in [
        String::from_utf8(original.clone())
            .unwrap()
            .replace("store:identity-tests", "store:other"),
        format!(" {}", String::from_utf8(original.clone()).unwrap()),
        String::from_utf8(original.clone()).unwrap().replace(
            "layrs.local-identity-registry.v1",
            "layrs.local-identity-registry.v2",
        ),
        "x".repeat(65537),
    ] {
        fs::write(&path, damaged).unwrap();
        let store = scm_v1::open(&dir.0).unwrap();
        assert!(NativeScmReader::new(&store).is_err());
    }
    fs::write(&path, original).unwrap();
}
