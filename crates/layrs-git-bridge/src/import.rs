use super::*;
use crate::objects::{ObjectReader, ObjectSource};
use std::collections::{BTreeSet, HashMap, HashSet};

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
    let mut progress = Progress::start(callback);
    let git = process::Git::for_import(source.as_ref(), limits)?;
    let mut objects = ObjectReader::open(&git)?;
    let (scan, references) = acquire(&git, &mut objects, selection, limits, &mut progress)?;
    convert(scan, &mut objects, limits, &mut progress, || {
        references.verify(&git, limits)
    })
}

/// What a scan selected; its objects are read from their source when needed.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenMetadata {
    pub(crate) format: String,
    pub(crate) references: Vec<(String, String, Option<String>)>,
    pub(crate) commits: Vec<String>,
    pub(crate) tag_bytes: usize,
    pub(crate) warnings: Vec<String>,
}
impl FrozenMetadata {
    /// What a smaller scan would leave out, when there is something: a
    /// reference comes with its whole history.
    pub(crate) fn smaller(&self) -> Option<&'static str> {
        (self.references.len() > 1).then_some("fewer references (--ref)")
    }

    /// Refuses more than one publication carries with the first Step and the
    /// first Layer of a Space.
    pub(crate) fn require_publishable(&self, limits: GitBridgeLimits) -> Result<()> {
        if self.references.len() >= limits.max_references {
            let most = limits.max_references.saturating_sub(1);
            return Err(more_than(most, "branches and tags"));
        }
        if self.commits.len() >= limits.max_commits {
            return Err(more_than(limits.max_commits.saturating_sub(1), "commits"));
        }
        Ok(())
    }

    /// Takes the branches and commit tags of `listing`, or only the `requested`
    /// ones. Returns the objects they name, a line each.
    fn select(
        &mut self,
        listing: &[u8],
        requested: Option<&BTreeSet<&str>>,
        objects: &mut impl ObjectSource,
        limits: GitBridgeLimits,
    ) -> Result<String> {
        let mut tips = String::new();
        for row in listing.split(|b| *b == b'\n').filter(|row| !row.is_empty()) {
            let [name, oid, kind] = row.split(|b| *b == 0).collect::<Vec<_>>()[..] else {
                return Err(invalid("Git ref framing"));
            };
            let name = utf8(name)?;
            if requested.is_some_and(|names| !names.contains(name)) {
                continue;
            }
            if !is_branch_or_tag(name) {
                self.warnings
                    .push(format!("Reference not imported: {name}"));
                continue;
            }
            let oid = hex_id(utf8(oid)?)?;
            tips.push_str(oid);
            tips.push('\n');
            let (commit, tag) = match kind {
                b"commit" => (oid.to_owned(), None),
                b"tag" => {
                    let raw = objects.object("tag", oid)?;
                    (
                        self.tagged_commit(name, &raw, limits)?,
                        Some(STANDARD.encode(raw)),
                    )
                }
                _ => {
                    return Err(BridgeError::Unsupported(format!(
                        "non-commit reference: {name}"
                    )));
                }
            };
            self.references.push((name.to_owned(), commit, tag));
        }
        if requested.is_some_and(|names| names.len() != self.references.len()) {
            return Err(invalid(
                "selected Git reference missing; no import prepared",
            ));
        }
        if requested.is_some() {
            self.warnings.push("Explicit reference selection; each selected tip includes its complete ancestor closure, other references are omitted".into());
        }
        if self.references.is_empty() {
            return Err(BridgeError::Unsupported(
                "no local branches or commit tags to import".into(),
            ));
        }
        Ok(tips)
    }

    /// The commit the annotated tag `name`, `raw`, stands for.
    fn tagged_commit(&mut self, name: &str, raw: &[u8], limits: GitBridgeLimits) -> Result<String> {
        self.tag_bytes = self
            .tag_bytes
            .checked_add(raw.len())
            .filter(|total| *total <= limits.max_total_bytes)
            .ok_or_else(|| more_than(limits.max_total_bytes, "bytes of annotated tags"))?;
        let headers = parse_headers(raw)?;
        if header(&headers, "type")? != b"commit" {
            return Err(BridgeError::Unsupported(
                "tag that does not directly target a commit".into(),
            ));
        }
        if signature_start(raw).is_some() {
            self.warnings
                .push(format!("Tag signature kept only as provenance: {name}"));
        }
        Ok(hex_id(utf8(header(&headers, "object")?)?)?.to_owned())
    }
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
    progress: &mut Progress<'_, '_>,
) -> Result<(FrozenMetadata, SourceReferences)> {
    let requested = requested_names(selection)?;
    progress.tell(BridgePhase::ScanReferences, 0, None, 0, 0)?;
    refuse_incomplete(git)?;
    let format = utf8(&git.run(&["rev-parse", "--show-object-format"], None, 16)?)?
        .trim()
        .to_owned();
    if !["sha1", "sha256"].contains(&format.as_str()) {
        return Err(BridgeError::Unsupported("Git object format".into()));
    }
    let listing = git.run(&LIST_REFERENCES, None, limits.max_total_bytes)?;
    let mut scan = FrozenMetadata {
        format,
        references: vec![],
        commits: vec![],
        tag_bytes: 0,
        warnings: vec!["Selection includes local branches and commit tags only; detached-only commits, reflogs and remote-tracking references are not imported".into()],
    };
    let tips = scan.select(&listing, requested.as_ref(), objects, limits);
    let tips = tips.map_err(|error| error.or_select(scan.smaller()))?;
    scan.commits = ancestry(git, &scan.references, limits)?;
    let publishable = scan.require_publishable(limits);
    publishable.map_err(|error| error.or_select(scan.smaller()))?;
    progress.git_processes = git.processes();
    Ok((scan, SourceReferences { listing, tips }))
}

/// The names a selection asks for; `None` when it takes them all.
fn requested_names(selection: &ImportSelection) -> Result<Option<BTreeSet<&str>>> {
    let ImportSelection::References(names) = selection else {
        return Ok(None);
    };
    if names.is_empty() {
        return Err(invalid("empty Git reference selection"));
    }
    let mut unique = BTreeSet::new();
    for name in names {
        valid_reference(name)?;
        if !unique.insert(name.as_str()) {
            return Err(invalid(format!("{name} is selected twice")));
        }
    }
    Ok(Some(unique))
}

/// Refuses a repository that may lack a part of its history or contents.
fn refuse_incomplete(git: &process::Git) -> Result<()> {
    if utf8(&git.run(&["rev-parse", "--is-shallow-repository"], None, 16)?)?.trim() != "false" {
        return Err(BridgeError::Unsupported("shallow Git repository".into()));
    }
    let config = git.run(
        &["config", "--local", "--includes", "--null", "--list"],
        None,
        MAX_OBJECT_BYTES,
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
    Ok(())
}

/// The commits the references reach, parents first; no more than say that there
/// are too many.
fn ancestry(
    git: &process::Git,
    references: &[(String, String, Option<String>)],
    limits: GitBridgeLimits,
) -> Result<Vec<String>> {
    let selected: BTreeSet<_> = references.iter().map(|(_, commit, _)| commit).collect();
    let mut input = String::new();
    for id in selected {
        input.push_str(id);
        input.push('\n');
    }
    let enough = format!("--max-count={}", limits.max_commits);
    let order = git.run(
        &["rev-list", "--topo-order", "--reverse", &enough, "--stdin"],
        Some(input.as_bytes()),
        limits.max_commits.saturating_mul(65),
    )?;
    Ok(utf8(&order)?.lines().map(str::to_owned).collect())
}

/// The bytes of the Git objects read or written, by where they wait.
#[derive(Default)]
pub(crate) struct GitBytes {
    /// Commits, tags and Trees: in memory.
    history: usize,
    /// Blobs: on disk.
    contents: usize,
}
impl GitBytes {
    pub(crate) fn add(&mut self, kind: &str, size: usize, limits: GitBridgeLimits) -> Result<()> {
        let (total, limit, what) = if kind == "blob" {
            let what = "bytes of file contents";
            (&mut self.contents, limits.max_content_bytes, what)
        } else {
            let what = "bytes of commits, tags and folders";
            (&mut self.history, limits.max_history_bytes, what)
        };
        *total = total
            .checked_add(size)
            .filter(|total| *total <= limit)
            .ok_or_else(|| more_than(limit, what))?;
        Ok(())
    }
    pub(crate) fn total(&self) -> usize {
        self.history + self.contents
    }
}

/// Converts what the scan selected, and asks `verify_source` once every object
/// is read.
pub(crate) fn convert(
    scan: FrozenMetadata,
    git: &mut impl ObjectSource,
    limits: GitBridgeLimits,
    progress: &mut Progress<'_, '_>,
    verify_source: impl FnOnce() -> Result<()>,
) -> Result<ImportPlan> {
    let smaller = scan.smaller();
    let mut native = Converted::new(limits, scan.warnings)?;
    native.bytes.add("tag", scan.tag_bytes, limits)?;
    let count = scan.commits.len();
    let phase = BridgePhase::ImportCommits;
    progress.tell(phase, 0, Some(count), 0, native.bytes.total())?;
    let mut commits = Vec::with_capacity(count);
    let raw_commits = native.raw_commits(git, &scan.commits);
    let raw_commits = raw_commits.map_err(|error| error.or_select(smaller))?;
    for (oid, raw) in scan.commits.iter().zip(raw_commits) {
        let commit = native.commit(git, oid, &raw);
        commits.push(commit.map_err(|error| error.or_select(smaller))?);
        let (objects, bytes) = (native.count, native.bytes.total());
        progress.tell(phase, commits.len(), Some(count), objects, bytes)?;
    }
    let references = scan
        .references
        .into_iter()
        .map(|(git_ref, git_id, annotated_tag_base64)| {
            let step_id = native
                .steps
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
        object_format: scan.format,
        commits,
        references,
        warnings: native.warnings,
        source_bytes: native.bytes.total(),
    };
    let bytes = canonical_json(&report).map_err(invalid)?;
    if bytes.len() > limits.max_total_bytes {
        let error = more_than(limits.max_total_bytes, "bytes in the report of an import");
        return Err(error.or_select(smaller));
    }
    report.import_id = blake3::hash(&bytes).to_hex().to_string();
    let phase = BridgePhase::ImportComplete;
    progress.tell(phase, count, Some(count), native.count, report.source_bytes)?;
    Ok(ImportPlan {
        report,
        objects: native.objects.into_values().collect(),
        contents: native.contents,
    })
}

/// The headers of a raw commit or tag, and its message.
pub(crate) fn split_message(raw: &[u8]) -> Result<(&[u8], &[u8])> {
    let split = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| invalid("Git object header terminator missing"))?;
    Ok((&raw[..split], &raw[split + 2..]))
}

pub(crate) fn parse_headers(raw: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let (lines, _) = split_message(raw)?;
    let mut headers: Vec<(String, Vec<u8>)> = vec![];
    for line in lines.split(|b| *b == b'\n') {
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

/// What a Space holds before an import: its first Step and the Tree of it. One
/// publication carries them all.
const FIRST_OBJECTS: usize = 2;

/// The native form of what was read so far.
struct Converted {
    limits: GitBridgeLimits,
    objects: BTreeMap<String, CanonicalObject>,
    contents: SnapshotChunkSpool,
    /// Distinct native objects, contents included.
    count: usize,
    /// The Step of each Git commit.
    steps: BTreeMap<String, StepId>,
    trees: BTreeMap<String, TreeId>,
    /// Git blobs already charged to the budgets.
    blobs: HashSet<String>,
    /// Git blobs already converted, as a File and as a Symlink.
    files: HashMap<String, TreeEntryTarget>,
    links: HashMap<String, TreeEntryTarget>,
    bytes: GitBytes,
    paths: usize,
    warnings: Vec<String>,
}
impl Converted {
    fn new(limits: GitBridgeLimits, warnings: Vec<String>) -> Result<Self> {
        Ok(Self {
            limits,
            objects: BTreeMap::new(),
            contents: SnapshotChunkSpool::new()?,
            count: 0,
            steps: BTreeMap::new(),
            trees: BTreeMap::new(),
            blobs: HashSet::new(),
            files: HashMap::new(),
            links: HashMap::new(),
            bytes: GitBytes::default(),
            paths: 0,
            warnings,
        })
    }
    fn count_native(&mut self) -> Result<()> {
        let most = self.limits.max_objects.saturating_sub(FIRST_OBJECTS);
        if self.count >= most {
            return Err(more_than(most, "objects"));
        }
        self.count += 1;
        Ok(())
    }
    /// Keeps `object`; whether it is a new one.
    fn insert(&mut self, object: CanonicalObject) -> Result<bool> {
        let id = object.object_id().as_str().to_owned();
        if self.objects.contains_key(&id) {
            return Ok(false);
        }
        self.count_native()?;
        self.objects.insert(id, object);
        Ok(true)
    }
    fn raw_commits(
        &mut self,
        git: &mut impl ObjectSource,
        commits: &[String],
    ) -> Result<Vec<Vec<u8>>> {
        let ids: Vec<_> = commits.iter().map(String::as_str).collect();
        let mut raw_commits = Vec::with_capacity(ids.len());
        git.read_each(&ids, |_, kind, bytes| {
            if kind != "commit" {
                return Err(invalid("Git object kind mismatch"));
            }
            self.bytes.add(kind, bytes.len(), self.limits)?;
            raw_commits.push(bytes);
            Ok(())
        })?;
        Ok(raw_commits)
    }
    /// Takes a commit in, after its parents.
    fn commit(
        &mut self,
        git: &mut impl ObjectSource,
        oid: &str,
        raw: &[u8],
    ) -> Result<GitCommitMapping> {
        let headers = parse_headers(raw)?;
        if headers
            .iter()
            .any(|(key, _)| key == "gpgsig" || key == "gpgsig-sha256")
        {
            self.warnings
                .push(format!("Commit signature kept only as provenance: {oid}"));
        }
        let root = self.tree(git, hex_id(utf8(header(&headers, "tree")?)?)?, 0)?;
        let parent_git_ids = headers
            .iter()
            .filter(|(key, _)| key == "parent")
            .map(|(_, bytes)| Ok(hex_id(utf8(bytes)?)?.to_owned()))
            .collect::<Result<Vec<_>>>()?;
        let mut parents = parent_git_ids
            .iter()
            .map(|id| self.steps.get(id).cloned())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("Git topological parent missing"))?;
        parents.sort();
        parents.dedup();
        if parents.len() != parent_git_ids.len() {
            self.warnings.push(format!("Canonical parent identities coalesced for Git commit {oid}; original parent list retained"));
        }
        let step = Step::new(parents, root).map_err(invalid)?;
        let step_id = step.id().clone();
        if !self.insert(CanonicalObject::Step(step))? {
            self.warnings.push(format!(
                "Git commit {oid} shares canonical Step {step_id}; distinct provenance retained"
            ));
        }
        self.steps.insert(oid.to_owned(), step_id.clone());
        Ok(GitCommitMapping {
            git_id: oid.to_owned(),
            step_id,
            parent_git_ids,
            raw_commit_base64: STANDARD.encode(raw),
        })
    }
    /// Takes a blob in, once, whatever it is converted to.
    fn blob(&mut self, id: &str, kind: &str, bytes: &[u8]) -> Result<()> {
        if kind != "blob" {
            return Err(invalid("Git object kind mismatch"));
        }
        if !self.blobs.insert(id.to_owned()) {
            return Ok(());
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
            return Err(more_than(self.limits.max_depth, "levels of folders"));
        }
        if let Some(tree) = self.trees.get(id) {
            return Ok(tree.clone());
        }
        let raw = git.object("tree", id)?;
        self.bytes.add("tree", raw.len(), self.limits)?;
        let rows = raw_entries(&raw, id.len() / 2)?;
        self.paths += rows.len();
        if self.paths > self.limits.max_paths {
            return Err(more_than(self.limits.max_paths, "folder entries"));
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
