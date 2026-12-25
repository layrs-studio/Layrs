//! Bounded, undeltified Git pack v2 construction, in a private file that Git
//! reads itself. Git remains the only object database writer through
//! `index-pack --stdin --strict`.
use super::*;
use flate2::{Compression, write::ZlibEncoder};
use import::GitBytes;
use sha1::{Digest, Sha1};
use std::{
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
};

pub(crate) struct Pack {
    output: BufWriter<File>,
    limits: GitBridgeLimits,
    objects: BTreeMap<[u8; 20], [u8; 32]>,
    bytes: GitBytes,
}

/// A commit or a tag while it is written again.
pub(crate) struct ObjectBuffer(Vec<u8>);
impl ObjectBuffer {
    pub(crate) fn new(initial: &[u8]) -> Result<Self> {
        let mut buffer = Self(Vec::new());
        buffer.extend_from_slice(initial)?;
        Ok(buffer)
    }
    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_OBJECT_BYTES - self.0.len() {
            return Err(more_than(MAX_OBJECT_BYTES, "bytes in a commit or a tag"));
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }
    /// A header of a commit or a tag.
    pub(crate) fn header(&mut self, key: &str, value: &[u8]) -> Result<()> {
        self.extend_from_slice(key.as_bytes())?;
        self.extend_from_slice(b" ")?;
        self.extend_from_slice(value)?;
        self.extend_from_slice(b"\n")
    }
}
impl std::ops::Deref for ObjectBuffer {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Pack {
    pub(crate) fn new(limits: GitBridgeLimits) -> Result<Self> {
        let mut output = BufWriter::new(layrs_store_local::private_spool_file()?);
        output.write_all(b"PACK\0\0\0\x02\0\0\0\0")?;
        Ok(Self {
            output,
            limits,
            objects: BTreeMap::new(),
            bytes: GitBytes::default(),
        })
    }
    pub(crate) fn insert(&mut self, kind: &str, bytes: &[u8]) -> Result<String> {
        let tag = match kind {
            "commit" => 1,
            "tree" => 2,
            "blob" => 3,
            "tag" => 4,
            _ => return Err(invalid("unsupported pack object kind")),
        };
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(more_than(MAX_OBJECT_BYTES, "bytes in a Git object"));
        }
        let header = format!("{kind} {}\0", bytes.len());
        let mut hash = Sha1::new();
        hash.update(header.as_bytes());
        hash.update(bytes);
        let oid: [u8; 20] = hash.finalize().into();
        let mut stronger = sha2::Sha256::new();
        stronger.update(header.as_bytes());
        stronger.update(bytes);
        let fingerprint: [u8; 32] = stronger.finalize().into();
        let text = hex_bytes(&oid);
        if let Some(old) = self.objects.get(&oid) {
            if old != &fingerprint {
                return Err(invalid("distinct Git objects collide under SHA1"));
            }
            return Ok(text);
        }
        if self.objects.len() >= self.limits.max_objects {
            return Err(more_than(self.limits.max_objects, "Git objects"));
        }
        self.bytes.add(kind, bytes.len(), self.limits)?;
        let mut size = bytes.len();
        let mut byte = (tag << 4) | (size as u8 & 15);
        size >>= 4;
        while size != 0 {
            self.output.write_all(&[byte | 128])?;
            byte = (size as u8) & 127;
            size >>= 7;
        }
        self.output.write_all(&[byte])?;
        let mut compressor = ZlibEncoder::new(&mut self.output, Compression::fast());
        compressor.write_all(bytes)?;
        compressor.finish()?;
        self.objects.insert(oid, fingerprint);
        Ok(text)
    }
    /// The whole pack, to be read from its start, and its checksum.
    pub(crate) fn finish(self) -> Result<(File, String)> {
        let count = u32::try_from(self.objects.len()).map_err(invalid)?;
        let mut file = self.output.into_inner().map_err(|e| e.into_error())?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&count.to_be_bytes())?;
        file.rewind()?;
        let mut hash = Sha1::new();
        io::copy(&mut file, &mut hash)?;
        let checksum = hash.finalize();
        file.write_all(&checksum)?;
        file.rewind()?;
        Ok((file, hex_bytes(&checksum)))
    }
}

pub(crate) fn oid_bytes(text: &str) -> Result<[u8; 20]> {
    hex_id(text)?;
    if text.len() != 40 {
        return Err(invalid("pack export requires SHA1 object IDs"));
    }
    let mut bytes = [0; 20];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).map_err(invalid)?;
    }
    Ok(bytes)
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                DIGITS[(byte >> 4) as usize] as char,
                DIGITS[(byte & 15) as usize] as char,
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pack_header_checksum_deduplication_and_budgets_are_exact() {
        use std::io::Read;
        let mut pack = Pack::new(GitBridgeLimits::default()).unwrap();
        assert_eq!(
            pack.insert("blob", b"test content\n").unwrap(),
            "d670460b4b4aece5915caf5c68d12f560a9fe3e4"
        );
        pack.insert("blob", b"test content\n").unwrap();
        let (mut file, checksum) = pack.finish().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(&bytes[..12], b"PACK\0\0\0\x02\0\0\0\x01");
        let (content, trailer) = bytes.split_at(bytes.len() - 20);
        assert_eq!(trailer, Sha1::digest(content).as_slice());
        assert_eq!(checksum, hex_bytes(trailer));
        let refused = |limits: GitBridgeLimits, kind: &str, bytes: &[u8]| {
            let mut pack = Pack::new(limits).unwrap();
            pack.insert(kind, b"").unwrap();
            let error = pack.insert(kind, bytes).unwrap_err();
            assert!(matches!(error, BridgeError::Limit(_)), "{error}");
        };
        let limits = GitBridgeLimits {
            max_objects: 1,
            ..GitBridgeLimits::default()
        };
        refused(limits, "blob", b"x");
        refused(
            GitBridgeLimits::default(),
            "blob",
            &vec![0; MAX_OBJECT_BYTES + 1],
        );
        let limits = GitBridgeLimits {
            max_content_bytes: 32,
            max_history_bytes: 16,
            ..GitBridgeLimits::default()
        };
        refused(limits, "blob", &[0; 33]);
        refused(limits, "commit", &[0; 17]);
    }
}
