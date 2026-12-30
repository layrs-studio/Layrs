use super::*;

#[test]
fn ticket_wire_format_is_stable_and_exact() {
    let mut golden = b"LYRTICK1".to_vec();
    golden.extend([0x11; 16]);
    golden.extend_from_slice(
        b"blake3:2222222222222222222222222222222222222222222222222222222222222222",
    );
    golden.extend([0, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1]);
    golden.extend_from_slice(b"C:\\root");
    let ticket = Registration::decode(&golden).unwrap();
    assert_eq!(ticket.encode(), golden);
    assert_eq!(ticket.file_index, 0x0102030405060708);
    for ready in [false, true] {
        let mut blob = b"LYRROOT1".to_vec();
        blob.push(u8::from(ready));
        blob.extend_from_slice(&golden[8..107]);
        assert_eq!(ticket.root_blob(ready), blob);
    }
    for end in 0..107 {
        assert!(Registration::decode(&golden[..end]).is_err(), "cut {end}");
    }
    let mut newer = golden;
    newer[7] = b'2';
    assert!(Registration::decode(&newer).is_err());
}
