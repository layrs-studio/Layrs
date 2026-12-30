//! A view as bytes: its binding, then each folder's section.
use super::*;
use crate::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use crate::scm_v1::varint::{Reader, put_signed, put_varint};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;

pub(super) const MAGIC: &[u8; 8] = b"LYRSSV01";
/// A view ends with the blake3 of every byte before it: the derived database is
/// not synced, and a damaged view must be a miss, never a wrong proof.
pub(super) const CHECKSUM_LEN: usize = 32;
const TAG_FILE: u8 = 0;
const TAG_FILE_EQUAL: u8 = 1;
const TAG_FILE_OTHER: u8 = 2;
const TAG_SYMLINK: u8 = 3;
const TAG_FOLDER: u8 = 4;

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// The sections of a view (without its header): for each folder of
/// `projection`, its entries. `proof` answers for each file path. Each
/// folder's section stands alone (its deltas start again), so large views
/// encode their folders on a few threads, then join them in folder order.
pub(in crate::scm_v1) fn encode_sections(
    projection: &[CheckoutProjectionEntry],
    margin_nanos: i64,
    proof: &(dyn Fn(usize, u64) -> Proof + Sync),
) -> Vec<u8> {
    let _span = crate::perf::span("status_view.encode");
    let folders = children_by_folder(projection);
    let mut out = Vec::with_capacity(projection.len() * 24 + 64);
    put_varint(&mut out, folders.len() as u64);
    let groups = folder_groups(folders);
    let Ok(parts) = crate::in_parallel(&groups, 1, |group| -> Result<_, Infallible> {
        let mut part = Vec::new();
        for (folder, entries) in group {
            encode_folder(&mut part, folder, entries, margin_nanos, proof);
        }
        Ok(part)
    });
    for part in parts {
        out.extend_from_slice(&part);
    }
    out
}

/// The children of each folder of `projection`, subfolders included.
fn children_by_folder(projection: &[CheckoutProjectionEntry]) -> BTreeMap<&str, Vec<Child<'_>>> {
    let mut folders: BTreeMap<&str, Vec<Child<'_>>> = BTreeMap::new();
    folders.insert("", Vec::new());
    let mut known = HashSet::new();
    // The entries of one folder mostly follow each other: they are gathered
    // until the folder changes, then filed under it.
    let mut run: Option<(&str, Vec<Child<'_>>)> = None;
    for (position, entry) in projection.iter().enumerate() {
        let (folder, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
        match &mut run {
            Some((current, children)) if *current == folder => {
                children.push((name, Some((position, entry))));
                continue;
            }
            _ => {}
        }
        if let Some((current, children)) = run.take() {
            folders.entry(current).or_default().extend(children);
        }
        run = Some((folder, vec![(name, Some((position, entry)))]));
        // Every ancestor folder is an entry of its parent (once).
        let mut child = folder;
        while !child.is_empty() && known.insert(child) {
            let (parent, name) = child.rsplit_once('/').unwrap_or(("", child));
            folders.entry(parent).or_default().push((name, None));
            folders.entry(child).or_default();
            child = parent;
        }
    }
    if let Some((current, children)) = run.take() {
        folders.entry(current).or_default().extend(children);
    }
    folders
}

/// Consecutive folders in groups of about as many entries, one for each thread
/// a view of this size is worth.
fn folder_groups<'a>(folders: BTreeMap<&'a str, Vec<Child<'a>>>) -> Vec<Vec<FolderChildren<'a>>> {
    const LEAST: usize = 8_192;
    let entries: usize = folders.values().map(Vec::len).sum();
    let size = entries.div_ceil(crate::parallelism().min(8)).max(LEAST);
    let mut groups = vec![Vec::new()];
    let mut filled = 0;
    for folder in folders {
        if filled >= size {
            groups.push(Vec::new());
            filled = 0;
        }
        filled += folder.1.len();
        if let Some(group) = groups.last_mut() {
            group.push(folder);
        }
    }
    groups
}

/// A folder's child: its name, and its entry (with its position in the
/// projection), or `None` for a subfolder.
type Child<'a> = (&'a str, Option<(usize, &'a CheckoutProjectionEntry)>);

/// A folder's path and children.
type FolderChildren<'a> = (&'a str, Vec<Child<'a>>);

/// One folder's section of a view.
fn encode_folder(
    out: &mut Vec<u8>,
    folder: &str,
    entries: &[Child<'_>],
    margin_nanos: i64,
    proof: &(dyn Fn(usize, u64) -> Proof + Sync),
) {
    // Already in name order unless a subfolder sorts after a file whose
    // name extends it (`a/b-c` before `a/b/...`).
    let mut entries = Cow::from(entries);
    if !entries.is_sorted_by_key(|(name, _)| *name) {
        entries.to_mut().sort_by_key(|(name, _)| *name);
    }
    put_bytes(out, folder.as_bytes());
    put_varint(out, entries.len() as u64);
    let mut previous: &str = "";
    let (mut last_modified, mut last_verified) = (0_i64, 0_i64);
    for &(name, entry) in entries.iter() {
        let shared = previous
            .bytes()
            .zip(name.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        put_varint(out, shared as u64);
        put_bytes(out, &name.as_bytes()[shared..]);
        previous = name;
        match entry.map(|(position, entry)| (position, &entry.content)) {
            None => out.push(TAG_FOLDER),
            Some((_, CheckoutProjectionContent::Symlink { target })) => {
                out.push(TAG_SYMLINK);
                put_bytes(out, target.as_bytes());
            }
            Some((
                position,
                CheckoutProjectionContent::File {
                    file_id,
                    byte_length,
                    executable,
                },
            )) => {
                // A proof taken too soon after the file's last write
                // never becomes trusted: the file is unproven.
                let proof = match proof(position, *byte_length) {
                    Proof::Base(stat, verified_at) | Proof::Other(stat, verified_at)
                        if !stat.settled(margin_nanos, verified_at) =>
                    {
                        Proof::None
                    }
                    proof => proof,
                };
                out.push(match proof {
                    Proof::None => TAG_FILE,
                    Proof::Base(..) => TAG_FILE_EQUAL,
                    Proof::Other(..) => TAG_FILE_OTHER,
                });
                put_varint(out, *byte_length);
                out.push(u8::from(*executable));
                // An unproven file (a few: those changed just before
                // they were proven) keeps its FileId, to be hashed.
                if proof == Proof::None {
                    out.extend_from_slice(&file_id.digest_bytes());
                }
                if let Proof::Base(stat, verified_at) | Proof::Other(stat, verified_at) = proof {
                    put_stat(out, &stat, &mut last_modified);
                    put_signed(out, verified_at.wrapping_sub(last_verified));
                    last_verified = verified_at;
                }
            }
        }
    }
}

fn put_stat(out: &mut Vec<u8>, stat: &StatKey, last_modified: &mut i64) {
    let flags = u8::from(stat.created.is_some())
        | (u8::from(stat.inode.is_some()) << 1)
        | (u8::from(stat.changed.is_some()) << 2)
        | (u8::from(stat.mode.is_some()) << 3);
    out.push(flags);
    put_varint(out, stat.length);
    put_signed(out, stat.modified.wrapping_sub(*last_modified));
    *last_modified = stat.modified;
    if let Some(created) = stat.created {
        put_signed(out, created.wrapping_sub(stat.modified));
    }
    if let Some(inode) = stat.inode {
        put_varint(out, inode);
    }
    if let Some(changed) = stat.changed {
        put_signed(out, changed.wrapping_sub(stat.modified));
    }
    if let Some(mode) = stat.mode {
        put_varint(out, u64::from(mode));
    }
}

/// A view's full bytes: its binding (the base root Tree, the base Step when
/// known), the trust margin, then `sections`.
pub(in crate::scm_v1) fn encode(
    tree: &str,
    step: Option<&str>,
    margin_nanos: i64,
    sections: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(sections.len() + 160);
    out.extend_from_slice(MAGIC);
    put_bytes(&mut out, tree.as_bytes());
    put_bytes(&mut out, step.unwrap_or_default().as_bytes());
    put_signed(&mut out, margin_nanos);
    out.extend_from_slice(sections);
    let checksum = *blake3::hash(&out).as_bytes();
    out.extend_from_slice(&checksum);
    out
}

/// One entry of a folder, as decoded.
#[derive(Debug)]
pub(super) enum Entry<'a> {
    Folder,
    Symlink(&'a str),
    File(BaseFile),
}

/// What a view holds of a file of the base.
#[derive(Debug)]
pub(super) struct BaseFile {
    pub(super) length: u64,
    pub(super) executable: bool,
    pub(super) proof: Proof,
    /// The FileId of an unproven file.
    pub(super) digest: Option<[u8; 32]>,
}

/// The entries of one folder, decoded in order.
pub(super) struct EntryCursor<'a> {
    reader: Reader<'a>,
    left: usize,
    name: Vec<u8>,
    last_modified: i64,
    last_verified: i64,
}

impl<'a> EntryCursor<'a> {
    pub(super) fn new(bytes: &'a [u8], count: usize) -> Self {
        Self {
            reader: Reader::new(bytes),
            left: count,
            name: Vec::with_capacity(64),
            last_modified: 0,
            last_verified: 0,
        }
    }

    /// The bytes read so far.
    pub(super) fn position(&self) -> usize {
        self.reader.position()
    }

    /// The next entry: its name and data; `None` at the end, or when it is
    /// malformed (`finished` tells which).
    pub(super) fn next(&mut self) -> Option<(String, Entry<'a>)> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let shared = usize::try_from(self.reader.varint()?).ok()?;
        let suffix = self.reader.bytes()?;
        if shared > self.name.len() {
            return None;
        }
        self.name.truncate(shared);
        self.name.extend_from_slice(suffix);
        let entry = match self.reader.u8()? {
            TAG_FOLDER => Entry::Folder,
            TAG_SYMLINK => Entry::Symlink(self.reader.text()?),
            tag @ (TAG_FILE | TAG_FILE_EQUAL | TAG_FILE_OTHER) => Entry::File(self.file(tag)?),
            _ => return None,
        };
        let name = std::str::from_utf8(&self.name).ok()?.to_owned();
        Some((name, entry))
    }

    pub(super) fn finished(&self) -> bool {
        self.left == 0
    }

    fn file(&mut self, tag: u8) -> Option<BaseFile> {
        let length = self.reader.varint()?;
        let executable = match self.reader.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let mut digest = None;
        let proof = if tag == TAG_FILE {
            digest = Some(self.reader.array()?);
            Proof::None
        } else {
            let stat = self.stat()?;
            let verified_at = self.last_verified.wrapping_add(self.reader.signed()?);
            self.last_verified = verified_at;
            if tag == TAG_FILE_EQUAL {
                Proof::Base(stat, verified_at)
            } else {
                Proof::Other(stat, verified_at)
            }
        };
        Some(BaseFile {
            length,
            executable,
            proof,
            digest,
        })
    }

    fn stat(&mut self) -> Option<StatKey> {
        let flags = self.reader.u8()?;
        if flags & !0b1111 != 0 {
            return None;
        }
        let length = self.reader.varint()?;
        let modified = self.last_modified.wrapping_add(self.reader.signed()?);
        self.last_modified = modified;
        let created = if flags & 1 != 0 {
            Some(modified.wrapping_add(self.reader.signed()?))
        } else {
            None
        };
        let inode = if flags & 2 != 0 {
            Some(self.reader.varint()?)
        } else {
            None
        };
        let changed = if flags & 4 != 0 {
            Some(modified.wrapping_add(self.reader.signed()?))
        } else {
            None
        };
        let mode = if flags & 8 != 0 {
            Some(u32::try_from(self.reader.varint()?).ok()?)
        } else {
            None
        };
        Some(StatKey {
            length,
            modified,
            created,
            inode,
            changed,
            mode,
        })
    }
}
