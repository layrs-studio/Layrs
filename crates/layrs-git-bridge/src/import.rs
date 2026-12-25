use super::*;
use crate::objects::{ObjectReader, ObjectSource};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::{BTreeSet, HashMap, HashSet};

pub fn scan_git(source: impl AsRef<Path>, limits: GitBridgeLimits) -> Result<ImportPlan> {
    scan_git_with_progress(source, limits, &mut |_| true)
}
pub fn scan_git_with_progress(
    source: impl AsRef<Path>,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
) -> Result<ImportPlan> {
    scan_git_selected_with_progress(
        source,
        &ImportSelection::AllLocalReferences,
        limits,
        callback,
    )
}

pub fn scan_git_selected(
    source: impl AsRef<Path>,
    selection: &ImportSelection,
    limits: GitBridgeLimits,
) -> Result<ImportPlan> {
    scan_git_selected_with_progress(source, selection, limits, &mut |_| true)
}

/// Select exact branch/tag names while retaining every ancestor of their tips.
/// Neither revision expressions nor path filters can silently truncate history.
pub fn scan_git_selected_with_progress(
    source: impl AsRef<Path>,
    selection: &ImportSelection,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
) -> Result<ImportPlan> {
    let git = process::Git::for_import(source.as_ref(), limits)?;
    let mut objects = ObjectReader::open(&git, limits)?;
    let (scan, references) = acquire(&git, &mut objects, selection, limits, callback)?;
    convert(scan, &mut objects, limits, callback, || {
        references.verify(&git, limits)
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenMetadata {
    pub(crate) format: String,
    pub(crate) references: Vec<(String, String, Option<String>)>,
    pub(crate) commits: Vec<String>,
    pub(crate) tag_bytes: usize,
    pub(crate) warnings: Vec<String>,
}
/// What a scan selected; its objects are read from their source when needed.
pub(crate) struct AcquiredScan {
    pub(crate) metadata: FrozenMetadata,
    pub(crate) processes: usize,
    pub(crate) started: std::time::Instant,
}

const LIST_REFERENCES: [&str; 2] = [
    "for-each-ref",
    "--format=%(refname)%00%(objectname)%00%(objecttype)",
];

/// The references of a repository when its scan began.
pub(crate) struct SourceReferences {
    listing: Vec<u8>,
    /// The objects the selected ones name, a line each: commits and tags.
    pub(crate) tips: String,
}
impl SourceReferences {
    /// Refuses a repository that changed while its objects were read.
    pub(crate) fn verify(&self, git: &process::Git, limits: GitBridgeLimits) -> Result<()> {
        if git.run(&LIST_REFERENCES, None, limits.max_total_bytes)? != self.listing {
            return Err(invalid("Git references changed during acquisition; rescan"));
        }
        Ok(())
    }
}

/// The caller retains this exact binding until every object is read.
pub(crate) fn acquire(
    git: &process::Git,
    objects: &mut impl ObjectSource,
    selection: &ImportSelection,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
) -> Result<(AcquiredScan, SourceReferences)> {
    let requested = match selection {
        ImportSelection::AllLocalReferences => None,
        ImportSelection::References(names) => {
            if names.is_empty() {
                return Err(invalid("empty Git reference selection"));
            }
            if names.len() > limits.max_objects {
                return Err(BridgeError::Limit("Git selected references"));
            }
            let mut total = 0usize;
            let mut unique = BTreeSet::new();
            for name in names {
                total = total
                    .checked_add(name.len())
                    .ok_or(BridgeError::Limit("Git selection bytes"))?;
                if total > limits.max_total_bytes {
                    return Err(BridgeError::Limit("Git selection bytes"));
                }
                if (!name.starts_with("refs/heads/") && !name.starts_with("refs/tags/"))
                    || name.bytes().any(|b| b < 32 || b == 127)
                    || !unique.insert(name.as_str())
                {
                    return Err(invalid("select unique full local branch or tag names"));
                }
            }
            Some(unique)
        }
    };
    let started = std::time::Instant::now();
    progress(
        callback,
        started,
        BridgePhase::ScanReferences,
        0,
        None,
        0,
        0,
        0,
    )?;
    if utf8(&git.run(&["rev-parse", "--is-shallow-repository"], None, 16)?)?.trim() != "false" {
        return Err(BridgeError::Unsupported("shallow Git repository".into()));
    }
    let config = git.run(
        &["config", "--local", "--includes", "--null", "--list"],
        None,
        limits.max_object_bytes,
    )?;
    for record in config.split(|b| *b == 0) {
        let text = String::from_utf8_lossy(record).to_ascii_lowercase();
        if text.starts_with("extensions.partialclone\n")
            || (text
                .split('\n')
                .next()
                .is_some_and(|key| key.ends_with(".promisor"))
                && !text.ends_with("\nfalse"))
        {
            return Err(BridgeError::Unsupported(
                "partial/promisor Git repository; fetch it explicitly before import".into(),
            ));
        }
    }
    let format = utf8(&git.run(&["rev-parse", "--show-object-format"], None, 16)?)?
        .trim()
        .to_owned();
    if !["sha1", "sha256"].contains(&format.as_str()) {
        return Err(BridgeError::Unsupported("Git object format".into()));
    }
    let listing = git.run(&LIST_REFERENCES, None, limits.max_total_bytes)?;
    let mut references = vec![];
    let mut selected = BTreeSet::new();
    let mut tips = String::new();
    let mut warnings = vec!["Selection includes local branches and commit tags only; detached-only commits, reflogs and remote-tracking references are not imported".into()];
    let mut tag_bytes = 0usize;
    for row in listing.split(|b| *b == b'\n').filter(|row| !row.is_empty()) {
        let fields = row.split(|b| *b == 0).collect::<Vec<_>>();
        if fields.len() != 3 {
            return Err(invalid("Git ref framing"));
        }
        let name = utf8(fields[0])?.to_owned();
        if requested
            .as_ref()
            .is_some_and(|names| !names.contains(name.as_str()))
        {
            continue;
        }
        if !name.starts_with("refs/heads/") && !name.starts_with("refs/tags/") {
            warnings.push(format!("Reference not imported: {name}"));
            continue;
        }
        if references.len() >= limits.max_objects {
            return Err(BridgeError::Limit("Git references"));
        }
        let oid = hex_id(utf8(fields[1])?)?.to_owned();
        tips.push_str(&oid);
        tips.push('\n');
        let (commit, tag) = match fields[2] {
            b"commit" => (oid.clone(), None),
            b"tag" => {
                let raw = objects.object("tag", &oid)?;
                tag_bytes = tag_bytes
                    .checked_add(raw.len())
                    .ok_or(BridgeError::Limit("tag bytes"))?;
                if tag_bytes > limits.max_total_bytes {
                    return Err(BridgeError::Limit("tag bytes"));
                }
                let headers = parse_headers(&raw)?;
                if header(&headers, "type")? != b"commit" {
                    return Err(BridgeError::Unsupported(
                        "tag that does not directly target a commit".into(),
                    ));
                }
                if signature_start(&raw).is_some() {
                    warnings.push(format!("Tag signature kept only as provenance: {name}"));
                }
                (
                    hex_id(utf8(header(&headers, "object")?)?)?.to_owned(),
                    Some(STANDARD.encode(raw)),
                )
            }
            _ => {
                return Err(BridgeError::Unsupported(format!(
                    "non-commit reference: {name}"
                )));
            }
        };
        selected.insert(commit.clone());
        references.push((name, commit, tag));
    }
    if requested
        .as_ref()
        .is_some_and(|names| names.len() != references.len())
    {
        return Err(invalid(
            "selected Git reference missing; no import prepared",
        ));
    }
    if requested.is_some() {
        warnings.push("Explicit reference selection; each selected tip includes its complete ancestor closure, other references are omitted".into());
    }
    if selected.is_empty() {
        return Err(BridgeError::Unsupported(
            "no local branches or commit tags to import".into(),
        ));
    }
    let mut input = String::new();
    for id in &selected {
        input.push_str(id);
        input.push('\n');
    }
    let order = git.run(
        &["rev-list", "--topo-order", "--reverse", "--stdin"],
        Some(input.as_bytes()),
        limits.max_commits.saturating_mul(65),
    )?;
    let commits = utf8(&order)?.lines().collect::<Vec<_>>();
    if commits.len() > limits.max_commits {
        return Err(BridgeError::Limit("Git commits"));
    }
    let scan = AcquiredScan {
        metadata: FrozenMetadata {
            format,
            references,
            commits: commits.into_iter().map(str::to_owned).collect(),
            tag_bytes,
            warnings,
        },
        processes: git.processes(),
        started,
    };
    Ok((scan, SourceReferences { listing, tips }))
}

/// The bytes read from Git, by where they wait for the import to be written.
#[derive(Default)]
pub(crate) struct ReadBytes {
    /// Commits, tags and Trees: in memory.
    history: usize,
    /// Blobs: on disk.
    contents: usize,
}
impl ReadBytes {
    pub(crate) fn add(&mut self, kind: &str, size: usize, limits: GitBridgeLimits) -> Result<()> {
        let (total, limit, what) = if kind == "blob" {
            (&mut self.contents, limits.max_content_bytes, "Git contents")
        } else {
            (&mut self.history, limits.max_history_bytes, "Git history")
        };
        *total = total
            .checked_add(size)
            .filter(|total| *total <= limit)
            .ok_or(BridgeError::Limit(what))?;
        Ok(())
    }
    fn total(&self) -> usize {
        self.history + self.contents
    }
}

/// Converts what the scan selected, and asks `verify_source` once every object
/// is read.
pub(crate) fn convert(
    acquired: AcquiredScan,
    git: &mut impl ObjectSource,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
    verify_source: impl FnOnce() -> Result<()>,
) -> Result<ImportPlan> {
    let started = acquired.started;
    let processes = acquired.processes;
    let FrozenMetadata {
        format,
        references,
        commits,
        tag_bytes,
        warnings,
    } = acquired.metadata;
    let mut bytes = ReadBytes::default();
    bytes.add("tag", tag_bytes, limits)?;
    let mut reader = Converted {
        limits,
        objects: BTreeMap::new(),
        contents: SnapshotChunkSpool::new()?,
        native: 0,
        trees: BTreeMap::new(),
        blobs: HashSet::new(),
        files: HashMap::new(),
        links: HashMap::new(),
        bytes,
        paths: 0,
        warnings,
    };
    let mut mapping = BTreeMap::new();
    let mut steps = HashSet::new();
    let mut provenance = vec![];
    let count = commits.len();
    progress(
        callback,
        started,
        BridgePhase::ImportCommits,
        0,
        Some(count),
        0,
        reader.bytes.total(),
        processes,
    )?;
    let ids: Vec<_> = commits.iter().map(String::as_str).collect();
    let mut raw_commits = Vec::with_capacity(count);
    git.read_each(&ids, |_, kind, bytes| {
        if kind != "commit" {
            return Err(invalid("Git object kind mismatch"));
        }
        reader.bytes.add(kind, bytes.len(), limits)?;
        raw_commits.push(bytes);
        Ok(())
    })?;
    for (index, (oid, raw)) in commits.iter().zip(raw_commits).enumerate() {
        let headers = parse_headers(&raw)?;
        if headers
            .iter()
            .any(|(key, _)| key == "gpgsig" || key == "gpgsig-sha256")
        {
            reader
                .warnings
                .push(format!("Commit signature kept only as provenance: {oid}"));
        }
        let root = reader.tree(git, hex_id(utf8(header(&headers, "tree")?)?)?, 0)?;
        let parents = headers
            .iter()
            .filter(|(key, _)| key == "parent")
            .map(|(_, bytes)| Ok(hex_id(utf8(bytes)?)?.to_owned()))
            .collect::<Result<Vec<_>>>()?;
        let mut native_parents = parents
            .iter()
            .map(|id| {
                mapping
                    .get(id)
                    .cloned()
                    .ok_or_else(|| invalid("Git topological parent missing"))
            })
            .collect::<Result<Vec<StepId>>>()?;
        native_parents.sort();
        native_parents.dedup();
        if native_parents.len() != parents.len() {
            reader.warnings.push(format!("Canonical parent identities coalesced for Git commit {oid}; original parent list retained"));
        }
        let step = Step::new(native_parents, root).map_err(invalid)?;
        if !steps.insert(step.id().clone()) {
            reader.warnings.push(format!(
                "Git commit {oid} shares canonical Step {}; distinct provenance retained",
                step.id()
            ));
        }
        mapping.insert(oid.to_owned(), step.id().clone());
        provenance.push(GitCommitMapping {
            git_id: oid.to_owned(),
            step_id: step.id().clone(),
            parent_git_ids: parents,
            raw_commit_base64: STANDARD.encode(raw),
        });
        reader.insert(CanonicalObject::Step(step))?;
        progress(
            callback,
            started,
            BridgePhase::ImportCommits,
            index + 1,
            Some(count),
            reader.native,
            reader.bytes.total(),
            processes,
        )?;
    }
    let references = references
        .into_iter()
        .map(|(git_ref, git_id, annotated_tag_base64)| {
            let step_id = mapping
                .get(&git_id)
                .ok_or_else(|| invalid("reference commit missing"))?
                .clone();
            Ok(GitRefMapping {
                git_ref,
                git_id,
                step_id,
                annotated_tag_base64,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    verify_source()?;
    let mut report = ImportReport {
        import_id: String::new(),
        object_format: format,
        commits: provenance,
        references,
        warnings: reader.warnings,
        source_bytes: reader.bytes.total(),
    };
    let bytes = canonical_json(&report).map_err(invalid)?;
    if bytes.len() > limits.max_total_bytes {
        return Err(BridgeError::Limit("import provenance"));
    }
    report.import_id = blake3::hash(&bytes).to_hex().to_string();
    progress(
        callback,
        started,
        BridgePhase::ImportComplete,
        count,
        Some(count),
        reader.native,
        report.source_bytes,
        processes,
    )?;
    Ok(ImportPlan {
        report,
        objects: reader.objects.into_values().collect(),
        contents: reader.contents,
    })
}

pub(crate) fn parse_headers(raw: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let split = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| invalid("Git object header terminator missing"))?;
    let mut headers: Vec<(String, Vec<u8>)> = vec![];
    for line in raw[..split].split(|b| *b == b'\n') {
        if line.starts_with(b" ") {
            let (_, value) = headers
                .last_mut()
                .ok_or_else(|| invalid("Git header continuation"))?;
            value.push(b'\n');
            value.extend_from_slice(line);
            continue;
        }
        let space = line
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| invalid("Git header"))?;
        headers.push((utf8(&line[..space])?.to_owned(), line[space + 1..].to_vec()));
    }
    Ok(headers)
}

/// An entry of a raw Git Tree.
struct RawEntry<'a> {
    mode: &'a str,
    id: String,
    name: &'a [u8],
}
impl RawEntry<'_> {
    fn is_file(&self) -> bool {
        ["100644", "100755"].contains(&self.mode)
    }
}

fn raw_entries(mut raw: &[u8], hash_bytes: usize) -> Result<Vec<RawEntry<'_>>> {
    let mut entries = Vec::new();
    while !raw.is_empty() {
        let space = raw
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| invalid("Git tree mode"))?;
        let mode = utf8(&raw[..space])?;
        let tail = &raw[space + 1..];
        let nul = tail
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| invalid("Git tree name"))?;
        let hash = tail
            .get(nul + 1..nul + 1 + hash_bytes)
            .ok_or_else(|| invalid("Git tree hash framing"))?;
        entries.push(RawEntry {
            mode,
            id: pack::hex_bytes(hash),
            name: &tail[..nul],
        });
        raw = &tail[nul + 1 + hash_bytes..];
    }
    Ok(entries)
}

pub(crate) fn header<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Result<&'a [u8]> {
    let values = headers
        .iter()
        .filter(|(key, _)| key == name)
        .collect::<Vec<_>>();
    if values.len() != 1 {
        return Err(invalid(format!("expected one Git {name} header")));
    }
    Ok(&values[0].1)
}

/// The native form of what was read so far.
struct Converted {
    limits: GitBridgeLimits,
    objects: BTreeMap<String, CanonicalObject>,
    contents: SnapshotChunkSpool,
    /// Distinct native objects, contents included.
    native: usize,
    trees: BTreeMap<String, TreeId>,
    /// Git blobs already charged to the budgets.
    blobs: HashSet<String>,
    /// Git blobs already converted, as a File and as a Symlink.
    files: HashMap<String, TreeEntryTarget>,
    links: HashMap<String, TreeEntryTarget>,
    bytes: ReadBytes,
    paths: usize,
    warnings: Vec<String>,
}
impl Converted {
    fn count_native(&mut self) -> Result<()> {
        if self.native >= self.limits.max_objects {
            return Err(BridgeError::Limit("native objects"));
        }
        self.native += 1;
        Ok(())
    }
    fn insert(&mut self, object: CanonicalObject) -> Result<()> {
        let id = object.object_id().as_str().to_owned();
        if self.objects.contains_key(&id) {
            return Ok(());
        }
        self.count_native()?;
        self.objects.insert(id, object);
        Ok(())
    }
    /// Takes a blob in, once, whatever it is converted to.
    fn blob(&mut self, id: &str, kind: &str, bytes: &[u8]) -> Result<()> {
        if kind != "blob" {
            return Err(invalid("Git object kind mismatch"));
        }
        if !self.blobs.insert(id.to_owned()) {
            return Ok(());
        }
        if self.blobs.len() > self.limits.max_objects {
            return Err(BridgeError::Limit("Git blobs"));
        }
        self.bytes.add("blob", bytes.len(), self.limits)?;
        if bytes.starts_with(b"version https://git-lfs.github.com/spec/v1") {
            return Err(BridgeError::Unsupported(
                "Git LFS pointer: materialize LFS explicitly before import".into(),
            ));
        }
        Ok(())
    }
    fn file(&mut self, id: &str, kind: &str, bytes: Vec<u8>) -> Result<()> {
        self.blob(id, kind, &bytes)?;
        let chunks = if bytes.is_empty() {
            vec![]
        } else {
            vec![Chunk::new(bytes).map_err(invalid)?]
        };
        let manifest =
            FileManifest::from_chunks(ChunkingDescriptor::single(), &chunks).map_err(invalid)?;
        let target = TreeEntryTarget::file(manifest.file_id().clone());
        for chunk in chunks {
            if !self.contents.contains(chunk.id()) {
                self.count_native()?;
                self.contents.insert(&chunk)?;
            }
        }
        self.insert(CanonicalObject::FileManifest(manifest))?;
        self.files.insert(id.to_owned(), target);
        Ok(())
    }
    fn link(&mut self, git: &mut impl ObjectSource, id: &str) -> Result<TreeEntryTarget> {
        if let Some(target) = self.links.get(id) {
            return Ok(target.clone());
        }
        let (kind, bytes) = git.read(id)?;
        self.blob(id, kind, &bytes)?;
        let link = Symlink::new(utf8(&bytes)?).map_err(invalid)?;
        let target = TreeEntryTarget::symlink(link.id().clone());
        self.insert(CanonicalObject::Symlink(link))?;
        self.links.insert(id.to_owned(), target.clone());
        Ok(target)
    }
    fn tree(&mut self, git: &mut impl ObjectSource, id: &str, depth: usize) -> Result<TreeId> {
        if depth > self.limits.max_depth {
            return Err(BridgeError::Limit("Git tree depth"));
        }
        if let Some(tree) = self.trees.get(id) {
            return Ok(tree.clone());
        }
        let raw = git.object("tree", id)?;
        self.bytes.add("tree", raw.len(), self.limits)?;
        let rows = raw_entries(&raw, id.len() / 2)?;
        self.paths += rows.len();
        if self.paths > self.limits.max_paths {
            return Err(BridgeError::Limit("Git paths"));
        }
        let mut asked = HashSet::new();
        let new_files: Vec<_> = rows
            .iter()
            .filter(|row| row.is_file() && !self.files.contains_key(&row.id))
            .map(|row| row.id.as_str())
            .filter(|id| asked.insert(*id))
            .collect();
        git.read_each(&new_files, |id, kind, bytes| self.file(id, kind, bytes))?;
        let mut entries = vec![];
        let mut folded = HashSet::new();
        for row in &rows {
            let name = component(row.name)?;
            if !folded.insert(name.as_str().to_lowercase()) {
                self.warnings.push(format!(
                    "Case collision retained in tree {id}: {} (checkout may be unsupported)",
                    name
                ));
            }
            let target = match row.mode {
                "40000" | "040000" => TreeEntryTarget::tree(self.tree(git, &row.id, depth + 1)?),
                "120000" => self.link(git, &row.id)?,
                "160000" => return Err(BridgeError::Unsupported("Git submodule/gitlink".into())),
                _ if row.is_file() => self.files[&row.id].clone(),
                mode => return Err(BridgeError::Unsupported(format!("Git tree mode {mode}"))),
            };
            entries.push(TreeEntry::new(name, target, row.mode == "100755"));
        }
        let tree = Tree::new(entries).map_err(invalid)?;
        let native = tree.id().clone();
        self.insert(CanonicalObject::Tree(tree))?;
        self.trees.insert(id.to_owned(), native.clone());
        Ok(native)
    }
}
