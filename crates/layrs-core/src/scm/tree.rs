use super::canonical::{canonical_json, domain_hash, domain_separated_bytes};
use super::error::{Result, ScmError};
use super::ids::{ConflictId, FileId, ObjectId, SymlinkId, TombstoneId, TreeId};
use super::path::RepoPathComponent;
use super::serde_support::deserialize_present_nullable;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const TREE_DOMAIN: &str = "layrs-tree-v1";

/// The most entries (files, symlinks and folders together) a checkout, a
/// Tree walk or a projection holds: a bound on memory, not a format limit.
/// As a pack's entries (`MAX_PACK_ENTRIES`); git has no such bound, and
/// the largest known checkouts hold a few million files.
pub const MAX_CHECKOUT_ENTRIES: usize = 4_000_000;
const SYMLINK_DOMAIN: &str = "layrs-symlink-v1";
const TOMBSTONE_DOMAIN: &str = "layrs-tombstone-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TreeEntryTarget {
    File {
        #[serde(rename = "fileId")]
        file_id: FileId,
    },
    Tree {
        #[serde(rename = "treeId")]
        tree_id: TreeId,
    },
    Conflict {
        #[serde(rename = "conflictId")]
        conflict_id: ConflictId,
    },
    Symlink {
        #[serde(rename = "symlinkId")]
        symlink_id: SymlinkId,
    },
    Tombstone {
        #[serde(rename = "tombstoneId")]
        tombstone_id: TombstoneId,
    },
}

impl TreeEntryTarget {
    pub fn file(file_id: FileId) -> Self {
        Self::File { file_id }
    }

    pub fn tree(tree_id: TreeId) -> Self {
        Self::Tree { tree_id }
    }

    pub fn conflict(conflict_id: ConflictId) -> Self {
        Self::Conflict { conflict_id }
    }

    pub fn symlink(symlink_id: SymlinkId) -> Self {
        Self::Symlink { symlink_id }
    }

    pub fn tombstone(tombstone_id: TombstoneId) -> Self {
        Self::Tombstone { tombstone_id }
    }

    pub fn file_id(&self) -> Option<&FileId> {
        match self {
            Self::File { file_id } => Some(file_id),
            _ => None,
        }
    }

    pub fn tree_id(&self) -> Option<&TreeId> {
        match self {
            Self::Tree { tree_id } => Some(tree_id),
            _ => None,
        }
    }

    pub fn conflict_id(&self) -> Option<&ConflictId> {
        match self {
            Self::Conflict { conflict_id } => Some(conflict_id),
            _ => None,
        }
    }

    pub fn symlink_id(&self) -> Option<&SymlinkId> {
        match self {
            Self::Symlink { symlink_id } => Some(symlink_id),
            _ => None,
        }
    }

    pub fn tombstone_id(&self) -> Option<&TombstoneId> {
        match self {
            Self::Tombstone { tombstone_id } => Some(tombstone_id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeEntry {
    name: RepoPathComponent,
    target: TreeEntryTarget,
    executable: bool,
}

impl TreeEntry {
    pub fn new(name: RepoPathComponent, target: TreeEntryTarget, executable: bool) -> Self {
        Self {
            name,
            target,
            executable,
        }
    }

    pub fn name(&self) -> &RepoPathComponent {
        &self.name
    }

    pub fn target(&self) -> &TreeEntryTarget {
        &self.target
    }

    pub fn executable(&self) -> bool {
        self.executable
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeEntryWire {
    name: RepoPathComponent,
    target: TreeEntryTarget,
    executable: bool,
}

impl<'de> Deserialize<'de> for TreeEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wire = TreeEntryWire::deserialize(deserializer)?;
        Ok(Self::new(wire.name, wire.target, wire.executable))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    id: TreeId,
    entries: Vec<TreeEntry>,
}

/// The general encoding `tree_payload` must reproduce (tests only).
#[cfg(test)]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreePayload<'a> {
    schema_version: &'static str,
    entries: &'a [TreeEntry],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeRef<'a> {
    schema_version: &'static str,
    tree_id: &'a TreeId,
    entries: &'a [TreeEntry],
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TreeWire {
    schema_version: String,
    tree_id: TreeId,
    entries: Vec<TreeEntry>,
}

/// The canonical (JCS) payload of a Tree's sorted entries, written
/// directly: byte for byte what `canonical_json(&TreePayload)` produces (keys
/// in UTF-16 order, names escaped by serde_json, ids ASCII), without building
/// a JSON value per entry. `tree_payload_matches_the_general_encoder` pins it.
fn tree_payload(entries: &[TreeEntry]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(48 + entries.len() * 140);
    write_payload(entries, &mut out)?;
    Ok(out)
}

fn write_payload(entries: &[TreeEntry], out: &mut impl PayloadSink) -> Result<()> {
    out.put(b"{\"entries\":[");
    for (index, entry) in entries.iter().enumerate() {
        if index != 0 {
            out.put(b",");
        }
        out.put(if entry.executable {
            b"{\"executable\":true,\"name\":"
        } else {
            b"{\"executable\":false,\"name\":"
        });
        out.put_name(entry.name.as_str())?;
        out.put(b",\"target\":");
        let (before, id, after): (&[u8], &str, &[u8]) = match &entry.target {
            TreeEntryTarget::File { file_id } => (
                b"{\"fileId\":\"",
                file_id.as_str(),
                b"\",\"kind\":\"file\"}",
            ),
            TreeEntryTarget::Tree { tree_id } => (
                b"{\"kind\":\"tree\",\"treeId\":\"",
                tree_id.as_str(),
                b"\"}",
            ),
            TreeEntryTarget::Conflict { conflict_id } => (
                b"{\"conflictId\":\"",
                conflict_id.as_str(),
                b"\",\"kind\":\"conflict\"}",
            ),
            TreeEntryTarget::Symlink { symlink_id } => (
                b"{\"kind\":\"symlink\",\"symlinkId\":\"",
                symlink_id.as_str(),
                b"\"}",
            ),
            TreeEntryTarget::Tombstone { tombstone_id } => (
                b"{\"kind\":\"tombstone\",\"tombstoneId\":\"",
                tombstone_id.as_str(),
                b"\"}",
            ),
        };
        out.put(before);
        out.put(id.as_bytes());
        out.put(after);
        out.put(b"}");
    }
    out.put(b"],\"schemaVersion\":\"layrs.tree.v1\"}");
    Ok(())
}

/// What a payload is written to: its bytes, or their count.
trait PayloadSink {
    fn put(&mut self, bytes: &[u8]);
    fn put_name(&mut self, name: &str) -> Result<()>;
}

impl PayloadSink for Vec<u8> {
    fn put(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
    fn put_name(&mut self, name: &str) -> Result<()> {
        Ok(serde_json::to_writer(self, name)?)
    }
}

impl PayloadSink for usize {
    fn put(&mut self, bytes: &[u8]) {
        *self += bytes.len();
    }
    fn put_name(&mut self, name: &str) -> Result<()> {
        *self += if name.bytes().any(|b| matches!(b, b'"' | b'\\' | 0..=0x1f)) {
            serde_json::to_string(name)?.len()
        } else {
            name.len() + 2
        };
        Ok(())
    }
}

/// The text of the content id `bytes` begin with, `rest` left after it.
fn take_id<'a>(bytes: &'a [u8], rest: &mut &'a [u8]) -> Option<&'a str> {
    let (id, after) = bytes.split_at_checked(71)?;
    *rest = after;
    std::str::from_utf8(id).ok()
}

impl Tree {
    pub fn new(mut entries: Vec<TreeEntry>) -> Result<Self> {
        entries.sort_by(|left, right| {
            left.name
                .as_str()
                .as_bytes()
                .cmp(right.name.as_str().as_bytes())
        });
        // Sorted: equal names are neighbours.
        if let Some(pair) = entries
            .windows(2)
            .find(|pair| pair[0].name.as_str() == pair[1].name.as_str())
        {
            return Err(ScmError::Duplicate {
                kind: "TreeEntry name",
                value: pair[1].name.to_string(),
            });
        }
        let payload = tree_payload(&entries)?;
        let id = TreeId::from_digest(domain_hash(TREE_DOMAIN, &payload));
        Ok(Self { id, entries })
    }

    pub fn id(&self) -> &TreeId {
        &self.id
    }

    pub fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    /// The entry named `name`: a binary search, the entries being sorted by
    /// name bytes (`Tree::new`).
    pub fn entry_named(&self, name: &str) -> Option<&TreeEntry> {
        self.entries
            .binary_search_by(|entry| entry.name.as_str().as_bytes().cmp(name.as_bytes()))
            .ok()
            .map(|position| &self.entries[position])
    }

    pub fn canonical_payload(&self) -> Result<Vec<u8>> {
        tree_payload(&self.entries)
    }

    /// The canonical (JCS) JSON of this Tree as it serializes (entries,
    /// schemaVersion, treeId), written directly: byte for byte
    /// `canonical_json(self)` without a JSON value per entry (pinned in
    /// `tree_payload_matches_the_general_encoder`).
    pub fn canonical_json(&self) -> Result<Vec<u8>> {
        let mut out = tree_payload(&self.entries)?;
        // `tree_payload` ends with the closing brace; `treeId` sorts last.
        out.pop();
        out.extend_from_slice(b",\"treeId\":");
        serde_json::to_writer(&mut out, self.id.as_str())?;
        out.push(b'}');
        Ok(out)
    }

    /// The Tree whose `canonical_json` is exactly `bytes`, in one pass: the
    /// strict inverse of that writer, so what it accepts is canonical without
    /// being written again. `None` for anything else, and for a name JSON
    /// escapes: a general parser then tells what the bytes are.
    pub fn from_canonical_json(bytes: &[u8]) -> Option<Self> {
        let mut rest = bytes.strip_prefix(b"{\"entries\":[")?;
        let mut entries: Vec<TreeEntry> = Vec::with_capacity(bytes.len() / 128);
        while !rest.starts_with(b"]") {
            if !entries.is_empty() {
                rest = rest.strip_prefix(b",")?;
            }
            rest = rest.strip_prefix(b"{\"executable\":")?;
            let executable = rest.starts_with(b"true");
            rest = rest.strip_prefix(if executable {
                b"true".as_slice()
            } else {
                b"false"
            })?;
            rest = rest.strip_prefix(b",\"name\":\"")?;
            let end = rest
                .iter()
                .position(|byte| matches!(byte, b'"' | b'\\' | 0..=0x1f))?;
            let name = std::str::from_utf8(&rest[..end]).ok()?;
            // Sorted by name bytes, each once.
            if entries
                .last()
                .is_some_and(|last| last.name.as_str().as_bytes() >= name.as_bytes())
            {
                return None;
            }
            let name = RepoPathComponent::parse(name).ok()?;
            rest = rest[end..].strip_prefix(b"\",\"target\":{\"")?;
            let target = if let Some(id) = rest.strip_prefix(b"fileId\":\"") {
                TreeEntryTarget::file(FileId::parse(take_id(id, &mut rest)?).ok()?)
            } else if let Some(id) = rest.strip_prefix(b"kind\":\"tree\",\"treeId\":\"") {
                TreeEntryTarget::tree(TreeId::parse(take_id(id, &mut rest)?).ok()?)
            } else if let Some(id) = rest.strip_prefix(b"kind\":\"symlink\",\"symlinkId\":\"") {
                TreeEntryTarget::symlink(SymlinkId::parse(take_id(id, &mut rest)?).ok()?)
            } else if let Some(id) = rest.strip_prefix(b"kind\":\"tombstone\",\"tombstoneId\":\"") {
                TreeEntryTarget::tombstone(TombstoneId::parse(take_id(id, &mut rest)?).ok()?)
            } else {
                let id = rest.strip_prefix(b"conflictId\":\"")?;
                TreeEntryTarget::conflict(ConflictId::parse(take_id(id, &mut rest)?).ok()?)
            };
            rest = rest.strip_prefix(match target {
                TreeEntryTarget::File { .. } => b"\",\"kind\":\"file\"}}".as_slice(),
                TreeEntryTarget::Conflict { .. } => b"\",\"kind\":\"conflict\"}}",
                _ => b"\"}}",
            })?;
            entries.push(TreeEntry::new(name, target, executable));
        }
        rest = rest.strip_prefix(b"],\"schemaVersion\":\"layrs.tree.v1\"")?;
        // The payload the id is of: the bytes so far, closed.
        let mut payload = bytes[..bytes.len() - rest.len()].to_vec();
        payload.push(b'}');
        let id = TreeId::from_digest(domain_hash(TREE_DOMAIN, &payload));
        let claimed = rest.strip_prefix(b",\"treeId\":\"")?.strip_suffix(b"\"}")?;
        (claimed == id.as_str().as_bytes()).then_some(Self { id, entries })
    }

    pub fn identity_bytes(&self) -> Result<Vec<u8>> {
        Ok(domain_separated_bytes(
            TREE_DOMAIN,
            &self.canonical_payload()?,
        ))
    }

    /// The length of `canonical_payload`, without writing it.
    pub fn payload_len(&self) -> Result<usize> {
        let mut length = 0_usize;
        write_payload(&self.entries, &mut length)?;
        Ok(length)
    }

    /// The length of `identity_bytes`, without writing them.
    pub fn identity_len(&self) -> Result<usize> {
        Ok(TREE_DOMAIN.len() + 1 + self.payload_len()?)
    }
}

impl Serialize for Tree {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        TreeRef {
            schema_version: "layrs.tree.v1",
            tree_id: &self.id,
            entries: &self.entries,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wire = TreeWire::deserialize(deserializer)?;
        if wire.schema_version != "layrs.tree.v1" {
            return Err(serde::de::Error::custom("unsupported Tree schemaVersion"));
        }
        let value = Self::new(wire.entries).map_err(serde::de::Error::custom)?;
        if value.id != wire.tree_id {
            return Err(serde::de::Error::custom(ScmError::IdentityMismatch {
                claimed: wire.tree_id.to_string(),
                computed: value.id.to_string(),
            }));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symlink {
    id: SymlinkId,
    target: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SymlinkPayload<'a> {
    schema_version: &'static str,
    target: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SymlinkRef<'a> {
    schema_version: &'static str,
    symlink_id: &'a SymlinkId,
    target: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SymlinkWire {
    schema_version: String,
    symlink_id: SymlinkId,
    target: String,
}

impl Symlink {
    pub fn new(target: impl Into<String>) -> Result<Self> {
        let target = target.into();
        if target.is_empty() || target.chars().count() > 4096 {
            return Err(ScmError::InvalidField {
                field: "target",
                reason: "symlink target must contain 1..=4096 bytes".into(),
            });
        }
        let payload = canonical_json(&SymlinkPayload {
            schema_version: "layrs.symlink.v1",
            target: &target,
        })?;
        let id = SymlinkId::from_digest(domain_hash(SYMLINK_DOMAIN, &payload));
        Ok(Self { id, target })
    }

    pub fn id(&self) -> &SymlinkId {
        &self.id
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn identity_bytes(&self) -> Result<Vec<u8>> {
        let payload = canonical_json(&SymlinkPayload {
            schema_version: "layrs.symlink.v1",
            target: &self.target,
        })?;
        Ok(domain_separated_bytes(SYMLINK_DOMAIN, &payload))
    }
}

impl Serialize for Symlink {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        SymlinkRef {
            schema_version: "layrs.symlink.v1",
            symlink_id: &self.id,
            target: &self.target,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Symlink {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wire = SymlinkWire::deserialize(deserializer)?;
        if wire.schema_version != "layrs.symlink.v1" {
            return Err(serde::de::Error::custom(
                "unsupported Symlink schemaVersion",
            ));
        }
        let value = Self::new(wire.target).map_err(serde::de::Error::custom)?;
        if value.id != wire.symlink_id {
            return Err(serde::de::Error::custom(ScmError::IdentityMismatch {
                claimed: wire.symlink_id.to_string(),
                computed: value.id.to_string(),
            }));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    id: TombstoneId,
    previous_object_id: Option<ObjectId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TombstonePayload<'a> {
    schema_version: &'static str,
    previous_object_id: &'a Option<ObjectId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TombstoneRef<'a> {
    schema_version: &'static str,
    tombstone_id: &'a TombstoneId,
    previous_object_id: &'a Option<ObjectId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TombstoneWire {
    schema_version: String,
    tombstone_id: TombstoneId,
    #[serde(default, deserialize_with = "deserialize_present_nullable")]
    previous_object_id: Option<Option<ObjectId>>,
}

impl Tombstone {
    pub fn new(previous_object_id: Option<ObjectId>) -> Result<Self> {
        let payload = canonical_json(&TombstonePayload {
            schema_version: "layrs.tombstone.v1",
            previous_object_id: &previous_object_id,
        })?;
        let id = TombstoneId::from_digest(domain_hash(TOMBSTONE_DOMAIN, &payload));
        Ok(Self {
            id,
            previous_object_id,
        })
    }

    pub fn id(&self) -> &TombstoneId {
        &self.id
    }

    pub fn previous_object_id(&self) -> Option<&ObjectId> {
        self.previous_object_id.as_ref()
    }

    pub fn identity_bytes(&self) -> Result<Vec<u8>> {
        let payload = canonical_json(&TombstonePayload {
            schema_version: "layrs.tombstone.v1",
            previous_object_id: &self.previous_object_id,
        })?;
        Ok(domain_separated_bytes(TOMBSTONE_DOMAIN, &payload))
    }
}

impl Serialize for Tombstone {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        TombstoneRef {
            schema_version: "layrs.tombstone.v1",
            tombstone_id: &self.id,
            previous_object_id: &self.previous_object_id,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Tombstone {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wire = TombstoneWire::deserialize(deserializer)?;
        if wire.schema_version != "layrs.tombstone.v1" {
            return Err(serde::de::Error::custom(
                "unsupported Tombstone schemaVersion",
            ));
        }
        let previous = wire
            .previous_object_id
            .ok_or_else(|| serde::de::Error::missing_field("previousObjectId"))?;
        let value = Self::new(previous).map_err(serde::de::Error::custom)?;
        if value.id != wire.tombstone_id {
            return Err(serde::de::Error::custom(ScmError::IdentityMismatch {
                claimed: wire.tombstone_id.to_string(),
                computed: value.id.to_string(),
            }));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod payload_tests {
    use super::*;

    fn id(seed: &str) -> String {
        format!("blake3:{}", blake3::hash(seed.as_bytes()).to_hex())
    }

    #[test]
    fn tree_payload_matches_the_general_encoder() {
        let names = [
            "a",
            "B",
            "f1.txt",
            "caf\u{e9}",
            "\u{1f600}x",
            "quo\"te",
            "back\\slash",
            "tab\tname",
            "z\u{7f}",
            "\u{2028}sep",
            "\u{fffd}",
            "\u{10ffff}end",
            "space name",
            "\u{e9}t\u{e9}",
        ];
        let mut entries = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let Ok(component) = RepoPathComponent::parse(*name) else {
                continue;
            };
            let target = match index % 5 {
                0 => TreeEntryTarget::file(FileId::parse(id(name)).unwrap()),
                1 => TreeEntryTarget::tree(TreeId::parse(id(name)).unwrap()),
                2 => TreeEntryTarget::conflict(ConflictId::parse(id(name)).unwrap()),
                3 => TreeEntryTarget::symlink(SymlinkId::parse(id(name)).unwrap()),
                _ => TreeEntryTarget::tombstone(TombstoneId::parse(id(name)).unwrap()),
            };
            entries.push(TreeEntry::new(component, target, index % 2 == 0));
        }
        assert!(entries.len() >= 8, "most sample names are valid components");
        for count in [0, 1, entries.len()] {
            let mut slice = entries[..count].to_vec();
            slice.sort_by(|a, b| a.name.as_str().as_bytes().cmp(b.name.as_str().as_bytes()));
            let general = canonical_json(&TreePayload {
                schema_version: "layrs.tree.v1",
                entries: &slice,
            })
            .unwrap();
            assert_eq!(tree_payload(&slice).unwrap(), general);
            let tree = Tree::new(slice.clone()).unwrap();
            assert_eq!(
                tree.identity_len().unwrap(),
                tree.identity_bytes().unwrap().len()
            );
            assert_eq!(
                tree.canonical_json().unwrap(),
                canonical_json(&tree).unwrap()
            );
            assert_eq!(
                tree.id(),
                &TreeId::from_digest(blake3::hash(&domain_separated_bytes(TREE_DOMAIN, &general)))
            );
        }
    }

    /// Every canonical Tree without an escaped name parses back, and whatever
    /// else the parser accepts, its id made right, is canonical too.
    #[test]
    fn only_canonical_json_parses_directly() {
        let entries: Vec<_> = ["B", "a", "caf\u{e9}", "z\u{7f}", "\u{1f600}x"]
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let target = match index {
                    0 => TreeEntryTarget::file(FileId::parse(id(name)).unwrap()),
                    1 => TreeEntryTarget::tree(TreeId::parse(id(name)).unwrap()),
                    2 => TreeEntryTarget::conflict(ConflictId::parse(id(name)).unwrap()),
                    3 => TreeEntryTarget::symlink(SymlinkId::parse(id(name)).unwrap()),
                    _ => TreeEntryTarget::tombstone(TombstoneId::parse(id(name)).unwrap()),
                };
                TreeEntry::new(
                    RepoPathComponent::parse(*name).unwrap(),
                    target,
                    index % 2 == 0,
                )
            })
            .collect();
        for count in 0..=entries.len() {
            let tree = Tree::new(entries[..count].to_vec()).unwrap();
            let json = tree.canonical_json().unwrap();
            assert_eq!(Tree::from_canonical_json(&json), Some(tree.clone()));
            // The id is checked.
            let other = Tree::new(vec![entries[count % 5].clone()]).unwrap();
            let mut claimed = json.clone();
            let at = claimed.len() - 73;
            claimed[at..at + 71].copy_from_slice(other.id().as_str().as_bytes());
            assert_eq!(
                Tree::from_canonical_json(&claimed),
                (other.id() == tree.id()).then_some(tree)
            );
        }
        let payload = tree_payload(&entries).unwrap();
        let accepted = |payload: &[u8]| {
            let id = TreeId::from_digest(domain_hash(TREE_DOMAIN, payload));
            let mut json = payload[..payload.len() - 1].to_vec();
            json.extend_from_slice(format!(",\"treeId\":\"{id}\"}}").as_bytes());
            let Some(tree) = Tree::from_canonical_json(&json) else {
                return false;
            };
            assert_eq!(tree.canonical_json().unwrap(), json);
            assert_eq!(Tree::new(tree.entries.clone()).unwrap(), tree);
            true
        };
        assert!(accepted(&payload));
        let mut others = 0;
        for at in 0..payload.len() {
            for byte in [b' ', b'"', b'\\', b',', b'0', b'a', b'Z', b'}', 0, 0xff] {
                let mut changed = payload.clone();
                changed[at] = byte;
                others += usize::from(accepted(&changed) && changed != payload);
                let mut longer = payload.clone();
                longer.insert(at, byte);
                accepted(&longer);
            }
            let mut shorter = payload.clone();
            shorter.remove(at);
            accepted(&shorter);
        }
        assert!(others > 0, "other names and ids are canonical as well");
        // Out of order, twice the same name, an escaped name.
        let write = |entries: &[TreeEntry]| tree_payload(entries).unwrap();
        assert!(!accepted(&write(&[entries[1].clone(), entries[0].clone()])));
        assert!(!accepted(&write(&[entries[0].clone(), entries[0].clone()])));
        if let Ok(name) = RepoPathComponent::parse("quo\"te") {
            let quoted = TreeEntry::new(name, entries[0].target.clone(), false);
            assert!(!accepted(&write(&[quoted])));
        }
    }

    #[test]
    fn duplicate_names_are_refused() {
        let entry = || {
            TreeEntry::new(
                RepoPathComponent::parse("same").unwrap(),
                TreeEntryTarget::file(FileId::parse(id("x")).unwrap()),
                false,
            )
        };
        assert!(matches!(
            Tree::new(vec![entry(), entry()]),
            Err(ScmError::Duplicate { .. })
        ));
    }
}
