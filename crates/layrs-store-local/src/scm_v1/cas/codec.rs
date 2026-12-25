//! Canonical CAS envelope and streaming content validation.
use super::*;
use serde::de::{DeserializeOwned, IgnoredAny};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvelopeRef<'a, T: Serialize> {
    schema_version: &'static str,
    kind: &'static str,
    object_id: &'a str,
    value: &'a T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnvelopeWire<V> {
    schema_version: String,
    kind: String,
    object_id: String,
    value: V,
}

/// The canonical envelope of a Tree or a FileManifest from the canonical
/// JSON its type writes directly: byte for byte what `encode_envelope` gives
/// (JCS key order: kind, objectId, schemaVersion, value). Pinned by
/// `direct_envelopes_match_the_general_encoder`.
fn direct_envelope(
    kind: StoreObjectKind,
    id: &str,
    value: layrs_core::scm::Result<Vec<u8>>,
) -> CasResult<Vec<u8>> {
    let value = value.map_err(|error| CasError::Corruption {
        kind,
        id: id.into(),
        reason: format!("canonical envelope serialization failed: {error}"),
    })?;
    Ok([envelope_head(kind, id).as_bytes(), &value, b"}"].concat())
}

/// What precedes the value in the canonical envelope of `id`.
fn envelope_head(kind: StoreObjectKind, id: &str) -> String {
    format!(
        "{{\"kind\":\"{}\",\"objectId\":\"{id}\",\"schemaVersion\":\"{ENVELOPE_VERSION}\",\"value\":",
        kind_name(kind)
    )
}

/// The exact canonical length a binary record of kind `code` decodes to
/// (`own`: a content record's id text), read without decoding it.
pub(super) fn binary_expanded_len(code: u8, own: Option<&str>, body: &[u8]) -> Option<u64> {
    if code == pack::kind_code(StoreObjectKind::Tree) {
        tree_binary_expanded_len(body)
    } else {
        value_binary_expanded_len(body, own)
    }
}

/// A history record's canonical bytes from its body in a pack.
pub(super) fn history_canonical(body: &[u8], path: &Path) -> CasResult<Vec<u8>> {
    decode_value_binary(body, None, pack::MAX_TREE_RECORD_BYTES as u64)
        .ok_or_else(|| pack::pack_corruption(path, "binary history record does not decode"))
}

/// A pack record's object, decoded from its body as its kind's codec
/// (`pack::is_binary`) gives it.
pub(super) fn validate_pack_record(
    expected: &StoreObjectId,
    body: &[u8],
) -> CasResult<CanonicalObject> {
    let code = pack::kind_code(expected.kind());
    if let StoreObjectId::Tree(_) = expected {
        return decode_tree_binary(expected, body);
    }
    if !pack::is_binary(code) {
        return validate_stored_bytes(expected, body);
    }
    let limit = pack::max_record_body(code) as u64;
    let canonical = decode_value_binary(body, Some(expected.as_str()), limit)
        .ok_or_else(|| corruption(expected, "binary record does not decode"))?;
    validate_stored_bytes(expected, &canonical)
}

pub(super) fn encode_object(object: &CanonicalObject) -> CasResult<Vec<u8>> {
    match object {
        CanonicalObject::ChunkRaw(value) => Ok(value.bytes().to_vec()),
        CanonicalObject::FileManifest(value) => direct_envelope(
            StoreObjectKind::FileManifest,
            value.id().as_str(),
            value.canonical_json(),
        ),
        CanonicalObject::Tree(value) => direct_envelope(
            StoreObjectKind::Tree,
            value.id().as_str(),
            value.canonical_json(),
        ),
        CanonicalObject::Symlink(value) => {
            encode_envelope(StoreObjectKind::Symlink, value.id().as_str(), value)
        }
        CanonicalObject::Tombstone(value) => {
            encode_envelope(StoreObjectKind::Tombstone, value.id().as_str(), value)
        }
        CanonicalObject::Step(value) => {
            encode_envelope(StoreObjectKind::Step, value.id().as_str(), value)
        }
        CanonicalObject::RepositoryView(value) => {
            encode_envelope(StoreObjectKind::RepositoryView, value.id().as_str(), value)
        }
        CanonicalObject::Conflict(value) => {
            encode_envelope(StoreObjectKind::Conflict, value.id().as_str(), value)
        }
        CanonicalObject::Product(value) => {
            encode_envelope(StoreObjectKind::Product, value.id().as_str(), value)
        }
    }
}

pub(super) fn encode_envelope<T: Serialize>(
    kind: StoreObjectKind,
    object_id: &str,
    value: &T,
) -> CasResult<Vec<u8>> {
    serde_jcs::to_vec(&EnvelopeRef {
        schema_version: ENVELOPE_VERSION,
        kind: kind_name(kind),
        object_id,
        value,
    })
    .map_err(|error| CasError::Corruption {
        kind,
        id: object_id.into(),
        reason: format!("canonical envelope serialization failed: {error}"),
    })
}

/// Decodes and checks stored bytes as `expected`. A raw chunk decoded here is
/// always in the chunk domain, never a `whole` file's.
pub(super) fn validate_stored_bytes(
    expected: &StoreObjectId,
    bytes: &[u8],
) -> CasResult<CanonicalObject> {
    if let StoreObjectId::ChunkRaw(expected_id) = expected {
        let chunk = Chunk::new(bytes.to_vec())
            .map_err(|error| corruption(expected, format!("invalid raw Chunk: {error}")))?;
        if chunk.id() != expected_id {
            return Err(CasError::IdMismatch {
                expected: expected.clone(),
                actual: chunk.id().to_string(),
            });
        }
        return Ok(CanonicalObject::ChunkRaw(chunk));
    }

    if let StoreObjectId::Tree(_) = expected {
        return validate_tree_bytes(expected, bytes);
    }
    let value = envelope_value::<serde_json::Value>(expected, bytes)?;
    require_canonical(expected, decode_value(expected, value)?, bytes)
}

/// The value of an envelope whose version, kind and id are those of `expected`.
fn envelope_value<V: DeserializeOwned>(expected: &StoreObjectId, bytes: &[u8]) -> CasResult<V> {
    let wire: EnvelopeWire<V> = serde_json::from_slice(bytes)
        .map_err(|error| corruption(expected, format!("invalid JSON envelope: {error}")))?;
    if wire.schema_version != ENVELOPE_VERSION {
        return Err(corruption(
            expected,
            format!("unsupported envelope version {}", wire.schema_version),
        ));
    }
    if parse_kind(&wire.kind) != Some(expected.kind()) {
        return Err(CasError::KindMismatch {
            expected: expected.kind(),
            actual: wire.kind,
        });
    }
    if wire.object_id != expected.as_str() {
        return Err(CasError::IdMismatch {
            expected: expected.clone(),
            actual: wire.object_id,
        });
    }
    Ok(wire.value)
}

/// `object`, once its id is `expected` and `bytes` are its canonical envelope.
fn require_canonical(
    expected: &StoreObjectId,
    object: CanonicalObject,
    bytes: &[u8],
) -> CasResult<CanonicalObject> {
    require_id(expected, &object)?;
    if encode_object(&object)? != bytes {
        return Err(corruption(expected, "JSON envelope is not canonical JCS"));
    }
    Ok(object)
}

pub(super) fn require_id(expected: &StoreObjectId, object: &CanonicalObject) -> CasResult<()> {
    let actual = object.object_id();
    if actual != *expected {
        return Err(CasError::IdMismatch {
            expected: expected.clone(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

/// `validate_stored_bytes` for a Tree. The canonical envelope of `expected`
/// is recognized in one pass (`Tree::from_canonical_json`); any other bytes
/// take the same checks in the same order: the envelope header is read without
/// building the value, then the value is decoded straight into a Tree (which
/// recomputes its id) and the bytes must be exactly its canonical envelope.
fn validate_tree_bytes(expected: &StoreObjectId, bytes: &[u8]) -> CasResult<CanonicalObject> {
    let canonical = bytes
        .strip_prefix(envelope_head(expected.kind(), expected.as_str()).as_bytes())
        .and_then(|value| value.strip_suffix(b"}"))
        .and_then(Tree::from_canonical_json)
        .filter(|tree| tree.id().as_str() == expected.as_str());
    if let Some(tree) = canonical {
        return Ok(CanonicalObject::Tree(tree));
    }
    envelope_value::<IgnoredAny>(expected, bytes)?;
    let wire: EnvelopeWire<Tree> = serde_json::from_slice(bytes)
        .map_err(|error| corruption(expected, format!("invalid object value: {error}")))?;
    require_canonical(expected, CanonicalObject::Tree(wire.value), bytes)
}

pub(super) fn decode_value(
    expected: &StoreObjectId,
    value: serde_json::Value,
) -> CasResult<CanonicalObject> {
    macro_rules! decode {
        ($type:ty, $variant:path) => {
            serde_json::from_value::<$type>(value)
                .map($variant)
                .map_err(|error| corruption(expected, format!("invalid object value: {error}")))
        };
    }
    match expected {
        StoreObjectId::ChunkRaw(_) => {
            Err(corruption(expected, "ChunkRaw must not use an envelope"))
        }
        StoreObjectId::FileManifest(_) => decode!(FileManifest, CanonicalObject::FileManifest),
        StoreObjectId::Tree(_) => decode!(Tree, CanonicalObject::Tree),
        StoreObjectId::Symlink(_) => decode!(Symlink, CanonicalObject::Symlink),
        StoreObjectId::Tombstone(_) => decode!(Tombstone, CanonicalObject::Tombstone),
        StoreObjectId::Step(_) => decode!(Step, CanonicalObject::Step),
        StoreObjectId::RepositoryView(_) => {
            decode!(RepositoryView, CanonicalObject::RepositoryView)
        }
        StoreObjectId::Conflict(id) => {
            let bytes = canonical_json(&value).map_err(|error| {
                corruption(expected, format!("invalid opaque Conflict value: {error}"))
            })?;
            CanonicalConflict::new(id.clone(), bytes)
                .map(CanonicalObject::Conflict)
                .map_err(|error| corruption(expected, format!("invalid opaque Conflict: {error}")))
        }
        StoreObjectId::Product(id) => {
            let bytes =
                canonical_json(&value).map_err(|error| corruption(expected, error.to_string()))?;
            layrs_store::scm::CanonicalProduct::new(id.clone(), bytes)
                .map(CanonicalObject::Product)
                .map_err(|error| corruption(expected, error.to_string()))
        }
    }
}

pub(super) fn stream_and_verify_chunk(
    reader: &mut impl Read,
    expected: &StoreObjectId,
    path: &Path,
    consume: &mut impl FnMut(&[u8]),
) -> CasResult<u64> {
    let StoreObjectId::ChunkRaw(expected_id) = expected else {
        return Err(corruption(expected, "stream verifier expected ChunkRaw"));
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-chunk-v1\0");
    let mut buffer = vec![0_u8; IO_BUFFER_SIZE];
    let mut length = 0_u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| io_error("stream chunk", path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        consume(&buffer[..read]);
        length = length.saturating_add(read as u64);
    }
    let actual = format!("blake3:{}", hasher.finalize().to_hex());
    if actual != expected_id.as_str() {
        return Err(CasError::IdMismatch {
            expected: expected.clone(),
            actual,
        });
    }
    Ok(length)
}

#[cfg(test)]
mod tests;
