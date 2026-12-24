//! Read admitted objects, releasing all Store capabilities before HTTP.
use super::*;

/// The Store a receive adds to, and the authority it began under.
#[derive(Clone, Copy)]
pub(in crate::native_scm::remote) struct Admitted<'a> {
    pub workspace: &'a NativeWorkspace,
    pub bootstrap: &'a SpaceBootstrap,
}

impl Admitted<'_> {
    /// The objects of `caps` this Store holds. They need no request: `plan`
    /// has just named and authorized each of them. A capability that has ended,
    /// or of another authority, vouches for nothing.
    pub fn read(
        self,
        plan: &FetchPlanResponse,
        caps: &[DownloadCapability],
    ) -> RemoteResult<Vec<Option<CanonicalObject>>> {
        let current = plan.principal_id == self.bootstrap.principal_id
            && plan.authorization_epoch == self.bootstrap.authorization_epoch;
        let store = self.workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        caps.iter()
            .map(|cap| match current && !download_refresh::expired(cap) {
                true => read_one(&reader, cap),
                false => Ok(None),
            })
            .collect()
    }
}

fn read_one(
    reader: &NativeScmReader,
    cap: &DownloadCapability,
) -> RemoteResult<Option<CanonicalObject>> {
    let key = store_key(&cap.descriptor)?;
    read_held(reader, cap, key).map_err(|cause| NativeRemoteError::UnreadableObject {
        object: cap.descriptor.object_id.clone(),
        cause: Box::new(cause),
    })
}

fn store_key(descriptor: &ObjectDescriptor) -> RemoteResult<StoreObjectId> {
    let id = descriptor.object_id.as_str();
    Ok(match descriptor.kind {
        ObjectKind::Chunk => StoreObjectId::ChunkRaw(ChunkId::parse(id)?),
        ObjectKind::FileManifest => StoreObjectId::FileManifest(FileManifestId::parse(id)?),
        ObjectKind::Tree => StoreObjectId::Tree(TreeId::parse(id)?),
        ObjectKind::Step => StoreObjectId::Step(StepId::parse(id)?),
        ObjectKind::Symlink => StoreObjectId::Symlink(SymlinkId::parse(id)?),
        ObjectKind::Tombstone => StoreObjectId::Tombstone(TombstoneId::parse(id)?),
        ObjectKind::Conflict => StoreObjectId::Conflict(ConflictId::parse(id)?),
        ObjectKind::Product => StoreObjectId::Product(descriptor.object_id.clone()),
        _ => {
            return Err(NativeRemoteError::Invalid(
                "unsupported local transfer object",
            ))
        }
    })
}

fn read_held(
    reader: &NativeScmReader,
    cap: &DownloadCapability,
    key: StoreObjectId,
) -> RemoteResult<Option<CanonicalObject>> {
    let descriptor = &cap.descriptor;
    if !reader.object_admitted_to_space(&key, &cap.space_id)? {
        // A file this Store keeps `whole` is held by servers as the v1 file
        // of the same FileId (council s13 Q5): its chunk and manifest are
        // rebuilt from the admitted local bytes, and served only if they are
        // exactly the object described.
        let FetchClaim::File { file_id, .. } = &cap.claim else {
            return Ok(None);
        };
        if !matches!(
            descriptor.kind,
            ObjectKind::Chunk | ObjectKind::FileManifest
        ) {
            return Ok(None);
        }
        let object = super::super::graph::v1_equivalent(reader, file_id, &cap.space_id, &key)?;
        return described(object, descriptor);
    }
    // Typed readers verify CAS identity, durable verification and projections.
    // A missing or corrupt admitted object must fail, not silently repair the
    // Store: its rows say it is held, so a downloaded copy would not be kept.
    let object = match key {
        StoreObjectId::ChunkRaw(id) => reader.get_chunk(&id)?.map(CanonicalObject::ChunkRaw),
        StoreObjectId::FileManifest(id) => reader
            .get_file_manifest(&id)?
            .map(CanonicalObject::FileManifest),
        StoreObjectId::Tree(id) => reader.get_tree(&id)?.map(CanonicalObject::Tree),
        StoreObjectId::Step(id) => reader.get_step(&id)?.map(CanonicalObject::Step),
        StoreObjectId::Symlink(id) => reader.get_symlink(&id)?.map(CanonicalObject::Symlink),
        StoreObjectId::Tombstone(id) => reader.get_tombstone(&id)?.map(CanonicalObject::Tombstone),
        StoreObjectId::Conflict(id) => reader.get_conflict(&id)?.map(CanonicalObject::Conflict),
        StoreObjectId::Product(id) => reader.get_product(&id)?.map(CanonicalObject::Product),
        _ => unreachable!(),
    };
    let object = object.ok_or(NativeRemoteError::Invalid("it is missing"))?;
    described(Some(object), descriptor)
}

/// `object`, which must be exactly the object `descriptor` names.
fn described(
    object: Option<CanonicalObject>,
    descriptor: &ObjectDescriptor,
) -> RemoteResult<Option<CanonicalObject>> {
    if let Some(object) = &object {
        let (kind, bytes) = encode(object)?;
        if kind != descriptor.kind
            || object.object_id().as_str() != descriptor.object_id.as_str()
            || bytes.len() as u64 != descriptor.canonical_byte_len
        {
            return Err(NativeRemoteError::Invalid(
                "it differs from the object of the server",
            ));
        }
    }
    Ok(object)
}
