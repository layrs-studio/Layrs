use std::sync::Mutex;

use layrs_core::scm::{Chunk, StepId, StoreId};
use layrs_store::scm::{CanonicalObject, ScmReader};
use layrs_store_local::scm_v1::{
    NativeCas, NativeScmReader, NativeTransactionalScmReader, PutItem, init, open, open_exclusive,
};
use rusqlite::{Connection, params};

mod common;
use common::TestRoot;

/// What a transaction registers is read through it and nowhere else, and only
/// while it is open.
#[test]
fn a_transaction_reader_sees_uncommitted_rows_and_needs_an_open_transaction() {
    let root = TestRoot::new("uncommitted");
    let store_id = StoreId::parse("store:tx-reader").unwrap();
    drop(init(root.path(), store_id).unwrap());
    let exclusive = open_exclusive(root.path()).unwrap();
    let cas = NativeCas::open_exclusive(&exclusive).unwrap();
    // Too large for a pack: one `loose_objects` row registers it.
    let chunk = Chunk::new(vec![7; 2 * 1024 * 1024]).unwrap();
    let mut source = [CanonicalObject::ChunkRaw(chunk.clone())].into_iter();
    for outcome in cas
        .put_ordered::<()>(|| source.next().map(|object| Ok(PutItem::Owned(object))))
        .unwrap()
    {
        outcome.unwrap();
    }

    let connection = Mutex::new(Connection::open(exclusive.layout().sqlite_path()).unwrap());
    let execute = |sql: &str| connection.lock().unwrap().execute_batch(sql).unwrap();
    let outside_transaction = NativeTransactionalScmReader::new(&connection, &cas)
        .err()
        .unwrap();
    assert_eq!(outside_transaction.code(), "backend_error");

    execute("BEGIN IMMEDIATE");
    connection
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO loose_objects(object_id,object_kind,byte_length) VALUES (unhex(?1),1,?2)",
            params![
                chunk.id().as_str().strip_prefix("blake3:").unwrap(),
                i64::try_from(chunk.byte_length()).unwrap()
            ],
        )
        .unwrap();
    let reader = NativeTransactionalScmReader::new(&connection, &cas).unwrap();
    assert_eq!(reader.get_chunk(chunk.id()).unwrap(), Some(chunk.clone()));
    let other = Connection::open(exclusive.layout().sqlite_path()).unwrap();
    let visible: u32 = other
        .query_row("SELECT count(*) FROM loose_objects", [], |row| row.get(0))
        .unwrap();
    assert_eq!(visible, 0);
    drop(other);

    execute("ROLLBACK");
    let step = StepId::parse(format!("blake3:{}", "a".repeat(64))).unwrap();
    for error in [
        reader.get_chunk(chunk.id()).err().unwrap(),
        reader.is_step_ancestor(&step, &step).err().unwrap(),
    ] {
        assert_eq!(error.code(), "backend_error");
    }
    drop(reader);
    drop(connection);
    drop(cas);
    drop(exclusive);
    let shared = open(root.path()).unwrap();
    let reader = NativeScmReader::new(&shared).unwrap();
    assert_eq!(reader.get_chunk(chunk.id()).unwrap(), None);
}
