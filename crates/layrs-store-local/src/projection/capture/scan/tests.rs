use super::*;
use std::io::Cursor;

#[test]
fn ordinary_scan_hash_keeps_file_identity_and_length_checks() {
    for bytes in [Vec::new(), vec![7; 64 * 1024 + 19]] {
        assert_eq!(
            hash_file(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap(),
            FileId::from_bytes(&bytes)
        );
        assert!(hash_file(&mut Cursor::new(&bytes), bytes.len() as u64 + 1).is_err());
    }
    assert!(hash_file(&mut Cursor::new(b"larger than recorded"), 1).is_err());
}
