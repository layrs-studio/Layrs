//! The FileId section: which File each explicit manifest is of, for the
//! manifests of a File to be found from its id.
use super::metadata::{Checked, MetadataReader};
use super::*;

const MANIFEST: StoreObjectKind = StoreObjectKind::FileManifest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ManifestFile {
    pub(crate) file_id: [u8; 32],
    /// The explicit record that is the manifest.
    pub(crate) ordinal: usize,
    /// The File's length, so that it is an index answer.
    pub(crate) byte_length: u64,
}

/// One entry per explicit manifest, by (FileId, ordinal).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ManifestFiles(Vec<ManifestFile>);

impl ManifestFiles {
    /// The section of `files`, in any order: FileId, manifest id and length.
    pub(super) fn build(
        files: &[([u8; 32], [u8; 32], u64)],
        explicit: &ExplicitRecords,
    ) -> Checked<Self> {
        let mut entries = Vec::with_capacity(files.len());
        for (file_id, manifest, byte_length) in files {
            entries.push(ManifestFile {
                file_id: *file_id,
                ordinal: explicit
                    .find(kind_code(MANIFEST), manifest)
                    .ok_or("FileId entry of a manifest outside the pack")?,
                byte_length: *byte_length,
            });
        }
        entries.sort_unstable_by_key(|entry| (entry.file_id, entry.ordinal));
        Self::checked(entries, explicit)
    }

    fn checked(entries: Vec<ManifestFile>, explicit: &ExplicitRecords) -> Checked<Self> {
        let manifests = explicit.range(kind_code(MANIFEST));
        if entries.len() != manifests.len() {
            return Err("pack FileId section does not cover every manifest");
        }
        let place = |entry: &ManifestFile| (entry.file_id, entry.ordinal);
        if entries
            .windows(2)
            .any(|pair| place(&pair[0]) >= place(&pair[1]))
        {
            return Err("pack FileId section is not sorted");
        }
        let mut seen = vec![false; manifests.len()];
        for entry in &entries {
            if std::mem::replace(&mut seen[entry.ordinal - manifests.start], true) {
                return Err("pack FileId section repeats a manifest");
            }
        }
        Ok(Self(entries))
    }

    pub(super) fn read(
        reader: &mut MetadataReader<'_>,
        explicit: &ExplicitRecords,
    ) -> CasResult<Self> {
        let manifests = explicit.range(kind_code(MANIFEST));
        let count = reader.count(manifests.len() as u64)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(ManifestFile {
                file_id: reader.array()?,
                ordinal: manifests.start + reader.count(manifests.len() as u64 - 1)?,
                byte_length: reader.varint(u64::MAX)?,
            });
        }
        reader.checked(Self::checked(entries, explicit))
    }

    pub(super) fn write(&self, explicit: &ExplicitRecords, metadata: &mut Vec<u8>) {
        let first = explicit.range(kind_code(MANIFEST)).start;
        put_varint(metadata, self.0.len() as u64);
        for entry in &self.0 {
            metadata.extend_from_slice(&entry.file_id);
            put_varint(metadata, (entry.ordinal - first) as u64);
            put_varint(metadata, entry.byte_length);
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &ManifestFile> {
        self.0.iter()
    }

    /// The manifests of `file_id`, by ordinal.
    pub(crate) fn of_file(&self, file_id: &[u8; 32]) -> &[ManifestFile] {
        let start = self.0.partition_point(|entry| &entry.file_id < file_id);
        let entries = &self.0[start..];
        &entries[..entries.partition_point(|entry| &entry.file_id == file_id)]
    }
}
