use layrs_core::scm::ObjectId;

pub const MAX_EVIDENCE_BYTE_LEN: u64 = 67_108_864;

pub fn evidence_object_id(bytes: &[u8]) -> ObjectId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-evidence-v1\0");
    hasher.update(bytes);
    ObjectId::parse(format!("blake3:{}", hasher.finalize())).expect("BLAKE3 is a valid ObjectId")
}
