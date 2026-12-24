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
    let descriptor = &cap.descriptor;
    let id = descriptor.object_id.as_str();
    let key = match descriptor.kind {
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
    };
    // The download stands in for a copy that is missing or does not pass, here
    // and in the reads below.
    let Ok(admitted) = reader.object_admitted_to_space(&key, &cap.space_id) else {
        return Ok(None);
    };
    if !admitted {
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
        let object = super::super::graph::v1_equivalent(reader, file_id, &cap.space_id, &key);
        return described(object.unwrap_or(None), descriptor);
    }
    // Typed readers verify CAS identity, durable verification and projections.
    let object = || {
        Ok::<_, layrs_store::scm::StoreError>(match key {
            StoreObjectId::ChunkRaw(id) => reader.get_chunk(&id)?.map(CanonicalObject::ChunkRaw),
            StoreObjectId::FileManifest(id) => reader
                .get_file_manifest(&id)?
                .map(CanonicalObject::FileManifest),
            StoreObjectId::Tree(id) => reader.get_tree(&id)?.map(CanonicalObject::Tree),
            StoreObjectId::Step(id) => reader.get_step(&id)?.map(CanonicalObject::Step),
            StoreObjectId::Symlink(id) => reader.get_symlink(&id)?.map(CanonicalObject::Symlink),
            StoreObjectId::Tombstone(id) => {
                reader.get_tombstone(&id)?.map(CanonicalObject::Tombstone)
            }
            StoreObjectId::Conflict(id) => reader.get_conflict(&id)?.map(CanonicalObject::Conflict),
            StoreObjectId::Product(id) => reader.get_product(&id)?.map(CanonicalObject::Product),
            _ => unreachable!(),
        })
    };
    described(object().unwrap_or(None), descriptor)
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
                "local transfer descriptor mismatch",
            ));
        }
    }
    Ok(object)
}
