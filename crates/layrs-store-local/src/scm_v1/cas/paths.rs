//! Typed CAS object paths and kind decoding.
use super::*;

/// The directories under `objects` that lead to the loose file of `object_id`,
/// and its name.
pub(super) fn object_shard(object_id: &StoreObjectId) -> CasResult<([&str; 3], &str)> {
    let digest = digest(object_id)?;
    let shard = [kind_name(object_id.kind()), &digest[0..2], &digest[2..4]];
    Ok((shard, digest))
}

pub(super) fn object_relative_path(object_id: &StoreObjectId) -> CasResult<PathBuf> {
    let (shard, name) = object_shard(object_id)?;
    Ok(shard.iter().collect::<PathBuf>().join(name))
}

pub(super) fn digest(object_id: &StoreObjectId) -> CasResult<&str> {
    let value = object_id.as_str();
    let Some(digest) = value.strip_prefix("blake3:") else {
        return Err(CasError::InvalidObjectId {
            kind: object_id.kind(),
            id: value.into(),
        });
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(CasError::InvalidObjectId {
            kind: object_id.kind(),
            id: value.into(),
        });
    }
    Ok(digest)
}

pub(super) fn parse_object_id(kind: StoreObjectKind, value: &str) -> CasResult<StoreObjectId> {
    valid_object_id(kind, value).ok_or_else(|| CasError::InvalidObjectId {
        kind,
        id: value.into(),
    })
}

/// The object id `value` spells for `kind`, if it is a valid one.
pub(crate) fn valid_object_id(kind: StoreObjectKind, value: &str) -> Option<StoreObjectId> {
    macro_rules! parse {
        ($type:ty, $variant:path) => {
            <$type>::parse(value.to_owned()).ok().map($variant)
        };
    }
    match kind {
        StoreObjectKind::ChunkRaw => parse!(ChunkId, StoreObjectId::ChunkRaw),
        StoreObjectKind::FileManifest => parse!(FileManifestId, StoreObjectId::FileManifest),
        StoreObjectKind::Tree => parse!(TreeId, StoreObjectId::Tree),
        StoreObjectKind::Symlink => parse!(SymlinkId, StoreObjectId::Symlink),
        StoreObjectKind::Tombstone => parse!(TombstoneId, StoreObjectId::Tombstone),
        StoreObjectKind::Step => parse!(StepId, StoreObjectId::Step),
        StoreObjectKind::RepositoryView => {
            parse!(RepositoryViewId, StoreObjectId::RepositoryView)
        }
        StoreObjectKind::Conflict => parse!(ConflictId, StoreObjectId::Conflict),
        StoreObjectKind::Product => parse!(layrs_core::scm::ObjectId, StoreObjectId::Product),
    }
}

#[inline]
pub(crate) fn kind_name(kind: StoreObjectKind) -> &'static str {
    match kind {
        StoreObjectKind::ChunkRaw => "chunk_raw",
        StoreObjectKind::FileManifest => "file_manifest",
        StoreObjectKind::Tree => "tree",
        StoreObjectKind::Symlink => "symlink",
        StoreObjectKind::Tombstone => "tombstone",
        StoreObjectKind::Step => "step",
        StoreObjectKind::RepositoryView => "repository_view",
        StoreObjectKind::Conflict => "conflict",
        StoreObjectKind::Product => "product",
    }
}

#[inline]
pub(crate) fn parse_kind(value: &str) -> Option<StoreObjectKind> {
    match value {
        "chunk_raw" => Some(StoreObjectKind::ChunkRaw),
        "file_manifest" => Some(StoreObjectKind::FileManifest),
        "tree" => Some(StoreObjectKind::Tree),
        "symlink" => Some(StoreObjectKind::Symlink),
        "tombstone" => Some(StoreObjectKind::Tombstone),
        "step" => Some(StoreObjectKind::Step),
        "repository_view" => Some(StoreObjectKind::RepositoryView),
        "conflict" => Some(StoreObjectKind::Conflict),
        "product" => Some(StoreObjectKind::Product),
        _ => None,
    }
}
