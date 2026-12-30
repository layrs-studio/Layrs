//! Where a Store keeps one object, for tests that damage or remove it.
use layrs_store::scm::StoreObjectId;
use layrs_store_local::scm_v1::{open, CasLocation, NativeCas};
use std::path::Path;

pub fn stored_object(store_root: &Path, object: &StoreObjectId) -> CasLocation {
    let store = open(store_root).unwrap();
    let location = NativeCas::open(&store).unwrap().locate(object).unwrap();
    location.unwrap()
}
