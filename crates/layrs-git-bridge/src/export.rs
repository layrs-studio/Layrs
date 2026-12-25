use super::*;
use crate::Result;
use layrs_client_core::native_scm::{NativeWorkspace, WorkspaceState};
use layrs_graph::scm::StepDag;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::NativeScmReader;
use std::collections::{BTreeSet, HashMap, HashSet};

#[path = "export_references.rs"]
mod references;
#[path = "export_selection.rs"]
mod selection;
use references::Reference;

/// Beside an export until it is complete: what it is an export of.
const CHECKPOINT: &str = "layrs-export.incomplete";
/// Beside a complete one: its `ExportReport`.
const REPORT: &str = "layrs-export-report.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ExportMode {
    /// All visible Layers (every head) and Markers, preserving parent closure.
    History,
    /// Exact exported branch/tag names, preserving every selected head's parents.
    /// Multi-head Layers use their explicit generated /head-<Step hash> names.
    SelectedHistory { references: Vec<String> },
    /// One admitted same-Space Step by exact ID, explicitly without its parent
    /// history. This explicit choice overrides the reviewed View's references;
    /// an independent Worktree's Step is allowed, a foreign Space's Step is not.
    Snapshot { step_id: StepId, reference: String },
}
impl ExportMode {
    /// Validate and bound an explicit selection before retaining a native review.
    /// Git's own ref parser remains the authority for reference syntax.
    pub fn validated(self, limits: GitBridgeLimits) -> Result<Self> {
        selection::normalize(self, limits)
    }
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub commits: BTreeMap<StepId, String>,
    pub references: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}
/// Exports the current native state to `destination`, both observed now.
/// See `export_workspace_reviewed` for `resume`.
pub fn export_workspace(
    workspace: &NativeWorkspace,
    destination: impl AsRef<Path>,
    mode: ExportMode,
    limits: GitBridgeLimits,
    resume: bool,
    callback: &mut ProgressCallback<'_>,
) -> Result<ExportReport> {
    let expected = ExpectedBridgeState::capture(workspace)?;
    let destination = review_export_destination(destination, limits)?;
    export_workspace_reviewed(
        workspace,
        &expected,
        &destination,
        mode,
        limits,
        resume,
        callback,
    )
}
pub fn review_export_destination(
    destination: impl AsRef<Path>,
    limits: GitBridgeLimits,
) -> Result<ExportDestination> {
    ExportDestination::capture(
        destination,
        limits.max_objects.saturating_mul(2).saturating_add(1024),
        limits.max_total_bytes,
    )
    .map_err(invalid)
}

/// History follows the reviewed View; Snapshot uses its explicitly selected,
/// admitted same-Space Step. Both bind the reviewed native state and content.
/// `resume` explicitly continues only an incomplete export for the exact same
/// native Operation/View/mode. Existing unexpected refs or reparse entries refuse.
pub fn export_workspace_reviewed(
    workspace: &NativeWorkspace,
    expected: &ExpectedBridgeState,
    reviewed_destination: &ExportDestination,
    mode: ExportMode,
    limits: GitBridgeLimits,
    resume: bool,
    callback: &mut ProgressCallback<'_>,
) -> Result<ExportReport> {
    expected.validate(workspace)?;
    reviewed_destination.verify_review().map_err(invalid)?;
    let mut progress = Progress::start(callback);
    progress.tell(BridgePhase::ExportPlan, 0, None, 0, 0)?;
    let mode = selection::normalize(mode, limits)?;
    if reviewed_destination.path().try_exists()? && !resume {
        return Err(invalid("Git export destination must not exist"));
    }
    let state = expected.state();
    let checkpoint = checkpoint(state, &mode)?;
    let initialize = if resume {
        verify_resumed(reviewed_destination, &checkpoint, limits)?
    } else {
        true
    };
    let store = workspace.open_store().map_err(invalid)?;
    let reader = NativeScmReader::new(&store).map_err(invalid)?;
    let snapshot = matches!(mode, ExportMode::Snapshot { .. });
    let selected = matches!(mode, ExportMode::SelectedHistory { .. });
    let (references, imports) = references::plan(&reader, state, mode, limits)?;
    let mut loader = Loader::new(&reader, state.space.id(), limits);
    let order = loader.history(&references, snapshot, &mut progress)?;
    // No source repository is mutated. A failed new export keeps its explicit
    // incomplete marker so it cannot be mistaken for a validated destination.
    // A callback or another process may have changed references during planning.
    // Refuse before any destination write; all loaded content is still pinned to
    // the reviewed graph even if a later concurrent source mutation occurs.
    expected.validate(workspace)?;
    let lease = reviewed_destination.begin(resume).map_err(invalid)?;
    if !resume {
        lease
            .write_file(CHECKPOINT, &checkpoint, false)
            .map_err(invalid)?;
    }
    let git = process::Git::for_export(std::sync::Arc::clone(&lease), expected, limits)?;
    open_repository(&git, initialize)?;
    let published = published_references(&git, &references, limits)?;
    progress.git_processes = git.processes();
    let mut writer = Writer::new(&loader, limits)?;
    if selected {
        writer.report.warnings.push("Explicit reference selection; every selected head includes its complete ancestor closure, other references are omitted".into());
    }
    writer.commits(&order, &Origins::of(&imports), snapshot, &mut progress)?;
    writer.references(references, &published, &mut progress)?;
    let Writer { pack, report, .. } = writer;
    let packed = pack.finish()?;
    expected.validate(workspace)?;
    install(&git, packed, &report, &published, limits)?;
    expected.accept_guard().map_err(invalid)?;
    let encoded = canonical_json(&report).map_err(invalid)?;
    lease.write_file(REPORT, &encoded, true).map_err(invalid)?;
    lease.remove_file(CHECKPOINT).map_err(invalid)?;
    progress.git_processes = git.processes();
    // Completion is a notification, not a cancellable pre-commit boundary.
    let _ = loader.tell(
        &mut progress,
        BridgePhase::ExportComplete,
        report.commits.len(),
        Some(report.commits.len()),
    );
    Ok(report)
}

/// What an export is of: only the same one may be resumed.
fn checkpoint(state: &WorkspaceState, mode: &ExportMode) -> Result<Vec<u8>> {
    let checkpoint = serde_json::json!({"schemaVersion":"layrs.git-export-checkpoint.v1","spaceId":state.space.id(),"operationId":state.operation.id(),"viewId":state.view.id(),"mode":mode});
    let bytes = canonical_json(&checkpoint).map_err(invalid)?;
    if bytes.len() > 16_384 {
        return Err(BridgeError::Limit("export checkpoint bytes".into()));
    }
    Ok(bytes)
}

/// Checks that `destination` holds an incomplete export of `checkpoint`; whether
/// it stopped before Git made its repository.
fn verify_resumed(
    destination: &ExportDestination,
    checkpoint: &[u8],
    limits: GitBridgeLimits,
) -> Result<bool> {
    let checkpoint_only = validate_resume_directory(destination.path(), limits)?;
    let found = destination.read_incomplete_checkpoint().map_err(invalid)?;
    if found != checkpoint {
        return Err(invalid(
            "export checkpoint does not match exact native snapshot/mode",
        ));
    }
    Ok(checkpoint_only)
}

fn open_repository(git: &process::Git, initialize: bool) -> Result<()> {
    // A crash before init leaves only the exact checkpoint. Once Git files
    // exist, never reinitialize them: a damaged HEAD must fail closed.
    if initialize {
        git.run(
            &["init", "--bare", "--template=", "--object-format=sha1", "."],
            None,
            4096,
        )?;
    }
    if utf8(&git.run(&["rev-parse", "--is-bare-repository"], None, 16)?)?.trim() != "true"
        || utf8(&git.run(&["rev-parse", "--show-object-format"], None, 16)?)?.trim() != "sha1"
    {
        return Err(invalid(
            "export destination must be the exact bare SHA1 repository",
        ));
    }
    Ok(())
}

/// What an interrupted export already published of the `references`, by name.
fn published_references(
    git: &process::Git,
    references: &[Reference],
    limits: GitBridgeLimits,
) -> Result<BTreeMap<String, String>> {
    let output = git.run(
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        None,
        limits.max_total_bytes,
    )?;
    let mut published = BTreeMap::new();
    for line in utf8(&output)?.lines() {
        let (name, id) = line
            .split_once(' ')
            .ok_or_else(|| invalid("export ref framing"))?;
        if !references.iter().any(|r| r.name == name) {
            return Err(invalid(
                "incomplete export contains an unexpected reference",
            ));
        }
        published.insert(name.to_owned(), hex_id(id)?.to_owned());
    }
    for reference in references {
        if !is_branch_or_tag(&reference.name) {
            return Err(invalid("export reference must be a branch or tag"));
        }
        git.run(&["check-ref-format", &reference.name], None, 256)?;
    }
    Ok(published)
}

/// Git validates and installs one complete self-contained pack, then its
/// references. No object database files are written directly by this bridge,
/// including on resume.
fn install(
    git: &process::Git,
    packed: Vec<u8>,
    report: &ExportReport,
    published: &BTreeMap<String, String>,
    limits: GitBridgeLimits,
) -> Result<()> {
    let checksum = pack::hex_bytes(&packed[packed.len() - 20..]);
    let indexed = git.run_owned(&["index-pack", "--stdin", "--strict"], Some(packed), 128)?;
    if utf8(&indexed)?.trim() != format!("pack\t{checksum}") {
        return Err(invalid(
            "Git index-pack checksum differs from prepared pack",
        ));
    }
    let mut updates = String::from("start\n");
    for (name, id) in &report.references {
        updates.push_str(&format!(
            "update {name} {id} {}\n",
            published
                .get(name)
                .map(String::as_str)
                .unwrap_or("0000000000000000000000000000000000000000")
        ));
    }
    updates.push_str("prepare\ncommit\n");
    git.run(&["update-ref", "--stdin"], Some(updates.as_bytes()), 4096)?;
    if let Some(branch) = report
        .references
        .keys()
        .find(|name| name.starts_with("refs/heads/"))
    {
        git.run(&["symbolic-ref", "HEAD", branch], None, 256)?;
    }
    let max_output = limits.max_total_bytes;
    git.run(&["fsck", "--strict", "--full"], None, max_output)?;
    Ok(())
}

/// The Git commits that imports made Steps of.
struct Origins<'a> {
    /// By Step: several when distinct commits gave the same one.
    commits: BTreeMap<&'a StepId, Vec<&'a GitCommitMapping>>,
    /// By import, the Step of each commit.
    imports: Vec<BTreeMap<&'a str, &'a StepId>>,
}
impl<'a> Origins<'a> {
    fn of(imports: &'a BTreeMap<String, ImportReport>) -> Self {
        let mut commits: BTreeMap<_, Vec<&GitCommitMapping>> = BTreeMap::new();
        for commit in imports.values().flat_map(|report| &report.commits) {
            let known = commits.entry(&commit.step_id).or_default();
            // Separate imports of overlapping refs repeat the same Git commit.
            // Only distinct commits make provenance ambiguous; equal object ids
            // imply one object format, and the exact bytes must also match.
            if !known.iter().any(|k| {
                k.git_id == commit.git_id && k.raw_commit_base64 == commit.raw_commit_base64
            }) {
                known.push(commit);
            }
        }
        let steps = |report: &'a ImportReport| {
            let commits = report.commits.iter();
            commits.map(|c| (c.git_id.as_str(), &c.step_id)).collect()
        };
        let imports = imports.values().map(steps).collect();
        Self { commits, imports }
    }

    /// The one commit `step` comes from.
    fn commit(&self, step: &StepId) -> Option<&'a GitCommitMapping> {
        match self.commits.get(step)?[..] {
            [commit] => Some(commit),
            _ => None,
        }
    }

    /// The parents of `step`, in the order its `commit` names them: a Step
    /// keeps them sorted.
    fn parents(&self, step: &Step, commit: Option<&GitCommitMapping>) -> Vec<StepId> {
        let parents = step.parent_step_ids();
        let named = commit.and_then(|commit| {
            let mut imports = self.imports.iter();
            let steps = imports.find(|steps| steps.contains_key(commit.git_id.as_str()))?;
            let ids = commit.parent_git_ids.iter();
            let named: Vec<_> = ids.filter_map(|id| steps.get(id.as_str())).collect();
            let same = named.len() == parents.len()
                && named.iter().map(|id| **id).collect::<BTreeSet<_>>() == parents.iter().collect();
            same.then(|| named.into_iter().map(|id| (*id).clone()).collect())
        });
        named.unwrap_or_else(|| parents.to_vec())
    }
}

fn validate_resume_directory(root: &Path, limits: GitBridgeLimits) -> Result<bool> {
    let mut pending = vec![root.to_owned()];
    let mut visited = 0usize;
    while let Some(path) = pending.pop() {
        visited += 1;
        if visited > limits.max_objects.saturating_mul(2).saturating_add(1024) {
            return Err(BridgeError::Limit("export resume entries".into()));
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid("export resume rejects symbolic links"));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(invalid("export resume rejects reparse entries"));
            }
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                if path == root
                    && ![
                        "HEAD",
                        "config",
                        "description",
                        "hooks",
                        "info",
                        "objects",
                        "refs",
                        "packed-refs",
                        CHECKPOINT,
                        REPORT,
                    ]
                    .contains(
                        &entry
                            .file_name()
                            .to_str()
                            .ok_or_else(|| invalid("export entry name"))?,
                    )
                {
                    return Err(invalid("unexpected file in incomplete export"));
                }
                pending.push(entry.path());
            }
        } else if !metadata.is_file() {
            return Err(invalid("export resume rejects special entries"));
        }
    }
    // The caller separately requires the exact regular checkpoint file; two
    // visited entries therefore mean the root and that checkpoint alone.
    Ok(visited == 2)
}

struct Loader<'a> {
    reader: &'a dyn ScmReader,
    space: &'a SpaceId,
    limits: GitBridgeLimits,
    steps: BTreeMap<StepId, Step>,
    trees: HashMap<TreeId, (Tree, bool)>,
    files: HashMap<FileId, Vec<u8>>,
    links: HashMap<SymlinkId, Symlink>,
    bytes: usize,
    paths: usize,
    admitted_objects: HashSet<StoreObjectId>,
    tombstones: BTreeSet<TombstoneId>,
}
impl<'a> Loader<'a> {
    fn new(reader: &'a dyn ScmReader, space: &'a SpaceId, limits: GitBridgeLimits) -> Self {
        Self {
            reader,
            space,
            limits,
            steps: BTreeMap::new(),
            trees: HashMap::new(),
            files: HashMap::new(),
            links: HashMap::new(),
            bytes: 0,
            paths: 0,
            admitted_objects: HashSet::new(),
            tombstones: BTreeSet::new(),
        }
    }
    fn tell(
        &self,
        progress: &mut Progress<'_, '_>,
        phase: BridgePhase,
        completed: usize,
        total: Option<usize>,
    ) -> Result<()> {
        let objects = self.admitted_objects.len();
        progress.tell(phase, completed, total, objects, self.bytes)
    }
    /// Loads what the references reach, a `snapshot` without its parents.
    /// Returns the Steps, parents first.
    fn history(
        &mut self,
        references: &[Reference],
        snapshot: bool,
        progress: &mut Progress<'_, '_>,
    ) -> Result<Vec<StepId>> {
        let mut conflicted = BTreeSet::new();
        let mut pending: Vec<_> = references.iter().map(|r| r.step.clone()).collect();
        while let Some(id) = pending.pop() {
            if self.steps.contains_key(&id) {
                continue;
            }
            if self.steps.len() >= self.limits.max_commits {
                return Err(BridgeError::Limit("export Steps".into()));
            }
            self.admitted(StoreObjectId::Step(id.clone()))?;
            let step = self
                .reader
                .get_step(&id)
                .map_err(invalid)?
                .ok_or_else(|| invalid("Step missing"))?;
            self.charge(step.canonical_payload().len())?;
            if !snapshot {
                pending.extend_from_slice(step.parent_step_ids());
            }
            if self.tree(step.root_tree_id(), 0)? {
                conflicted.insert(id.clone());
            }
            self.steps.insert(id, step);
            self.tell(progress, BridgePhase::ExportPlan, self.steps.len(), None)?;
        }
        if !conflicted.is_empty() {
            return Err(BridgeError::Unsupported(format!(
                "history contains conflicted Steps: {conflicted:?}; select a clean snapshot explicitly"
            )));
        }
        if snapshot {
            return Ok(self.steps.keys().cloned().collect());
        }
        let dag = StepDag::from_steps(self.steps.values()).map_err(invalid)?;
        dag.topological().map_err(invalid)
    }
    fn count(&mut self, id: &StoreObjectId) -> Result<()> {
        self.admitted_objects.insert(id.clone());
        if self.admitted_objects.len() > self.limits.max_objects {
            return Err(BridgeError::Limit("export objects".into()));
        }
        Ok(())
    }
    /// Checks the admission from metadata: every caller then reads the
    /// object itself, which verifies its bytes.
    fn admitted(&mut self, id: StoreObjectId) -> Result<()> {
        self.count(&id)?;
        if !self
            .reader
            .object_admitted_metadata(&id, self.space)
            .map_err(invalid)?
        {
            return Err(invalid("export object outside selected Space"));
        }
        Ok(())
    }
    fn charge(&mut self, n: usize) -> Result<()> {
        if n > MAX_OBJECT_BYTES {
            return Err(BridgeError::Limit("export object bytes".into()));
        }
        self.bytes = self
            .bytes
            .checked_add(n)
            .ok_or_else(|| BridgeError::Limit("export bytes".into()))?;
        if self.bytes > self.limits.max_total_bytes {
            return Err(BridgeError::Limit("export bytes".into()));
        }
        Ok(())
    }
    fn tree(&mut self, id: &TreeId, depth: usize) -> Result<bool> {
        if depth > self.limits.max_depth {
            return Err(BridgeError::Limit("export depth".into()));
        }
        if let Some((_, conflicted)) = self.trees.get(id) {
            return Ok(*conflicted);
        }
        self.admitted(StoreObjectId::Tree(id.clone()))?;
        let tree = self
            .reader
            .get_tree(id)
            .map_err(invalid)?
            .ok_or_else(|| invalid("export Tree missing"))?;
        self.charge(tree.payload_len().map_err(invalid)?)?;
        let mut conflicted = false;
        for entry in tree.entries() {
            self.paths += 1;
            if self.paths > self.limits.max_paths {
                return Err(BridgeError::Limit("export paths".into()));
            }
            match entry.target() {
                TreeEntryTarget::File { file_id } => self.file(file_id)?,
                TreeEntryTarget::Tree { tree_id } => conflicted |= self.tree(tree_id, depth + 1)?,
                TreeEntryTarget::Symlink { symlink_id } => {
                    self.admitted(StoreObjectId::Symlink(symlink_id.clone()))?;
                    let link = self
                        .reader
                        .get_symlink(symlink_id)
                        .map_err(invalid)?
                        .ok_or_else(|| invalid("export Symlink missing"))?;
                    self.charge(canonical_json(&link).map_err(invalid)?.len())?;
                    self.links.insert(symlink_id.clone(), link);
                }
                TreeEntryTarget::Conflict { .. } => conflicted = true,
                TreeEntryTarget::Tombstone { tombstone_id } => {
                    self.admitted(StoreObjectId::Tombstone(tombstone_id.clone()))?;
                    let value = self
                        .reader
                        .get_tombstone(tombstone_id)
                        .map_err(invalid)?
                        .ok_or_else(|| invalid("export Tombstone missing"))?;
                    self.charge(canonical_json(&value).map_err(invalid)?.len())?;
                    self.tombstones.insert(tombstone_id.clone());
                }
            }
        }
        self.trees.insert(id.clone(), (tree, conflicted));
        Ok(conflicted)
    }
    fn file(&mut self, id: &FileId) -> Result<()> {
        if self.files.contains_key(id) {
            return Ok(());
        }
        let manifests = self
            .reader
            .file_manifest_ids_metadata(id)
            .map_err(invalid)?;
        if manifests.is_empty() {
            return Err(invalid("export File missing"));
        }
        let mut selected = None;
        for id in manifests {
            if self
                .reader
                .object_admitted_metadata(&StoreObjectId::FileManifest(id.clone()), self.space)
                .map_err(invalid)?
            {
                selected = self.reader.get_file_manifest(&id).map_err(invalid)?;
                if selected.is_some() {
                    break;
                }
            }
        }
        let manifest = selected.ok_or_else(|| invalid("export manifest missing"))?;
        if manifest.file_id() != id {
            return Err(invalid("export manifest describes another File"));
        }
        self.count(&StoreObjectId::FileManifest(manifest.id().clone()))?;
        self.charge(manifest.canonical_payload().map_err(invalid)?.len())?;
        let size = usize::try_from(manifest.byte_length()).map_err(invalid)?;
        if size > MAX_OBJECT_BYTES {
            return Err(BridgeError::Limit("export file bytes".into()));
        }
        self.charge(size)?;
        let mut bytes = Vec::with_capacity(size);
        let mut verifier = manifest.verifier();
        for entry in manifest.chunks() {
            self.admitted(StoreObjectId::ChunkRaw(entry.chunk_id().clone()))?;
            let chunk = self
                .reader
                .get_chunk(entry.chunk_id())
                .map_err(invalid)?
                .ok_or_else(|| invalid("export Chunk missing"))?;
            verifier.push(chunk.bytes()).map_err(invalid)?;
            bytes.extend_from_slice(chunk.bytes());
        }
        verifier.finish().map_err(invalid)?;
        self.files.insert(id.clone(), bytes);
        Ok(())
    }
}
struct Writer<'a, 'b> {
    pack: pack::Pack,
    objects: &'a Loader<'b>,
    trees: HashMap<TreeId, String>,
    blobs: HashMap<String, String>,
    report: ExportReport,
}
impl<'a, 'b> Writer<'a, 'b> {
    fn new(objects: &'a Loader<'b>, limits: GitBridgeLimits) -> Result<Self> {
        Ok(Self {
            pack: pack::Pack::new(limits)?,
            objects,
            trees: HashMap::new(),
            blobs: HashMap::new(),
            report: ExportReport {
                commits: BTreeMap::new(),
                references: BTreeMap::new(),
                warnings: vec![],
            },
        })
    }
    fn commits(
        &mut self,
        order: &[StepId],
        origins: &Origins<'_>,
        snapshot: bool,
        progress: &mut Progress<'_, '_>,
    ) -> Result<()> {
        let objects = self.objects;
        if !objects.tombstones.is_empty() {
            self.report.warnings.push(format!(
                "{} native Tombstones exported as absent paths; deletion provenance remains native",
                objects.tombstones.len()
            ));
        }
        let (phase, total) = (BridgePhase::ExportCommits, Some(order.len()));
        objects.tell(progress, phase, 0, total)?;
        for (index, id) in order.iter().enumerate() {
            self.commit(id, origins, snapshot)?;
            objects.tell(progress, phase, index + 1, total)?;
        }
        Ok(())
    }
    fn commit(&mut self, id: &StepId, origins: &Origins<'_>, snapshot: bool) -> Result<()> {
        let objects = self.objects;
        let step = &objects.steps[id];
        let tree = self.tree(step.root_tree_id())?;
        let origin = origins.commit(id);
        let parents = if snapshot {
            vec![]
        } else {
            origins.parents(step, origin)
        };
        let mut raw = pack::ObjectBuffer::new(format!("tree {tree}\n").as_bytes())?;
        for parent in parents {
            let commits = &self.report.commits;
            let parent = commits
                .get(&parent)
                .ok_or_else(|| invalid("export parent missing"))?;
            raw.header("parent", parent.as_bytes())?;
        }
        if let Some(origin) = origin {
            self.original_commit(id, origin, &mut raw)?;
        } else {
            raw.extend_from_slice(b"author Layrs Export <layrs-export@localhost> 0 +0000\ncommitter Layrs Export <layrs-export@localhost> 0 +0000\n\n")?;
            raw.extend_from_slice(format!("Layrs Step {id}\n").as_bytes())?;
            self.report.warnings.push(format!(
                "Synthetic attribution for Step {id}: no unique Git provenance"
            ));
        }
        let oid = self.pack.insert("commit", &raw)?;
        self.report.commits.insert(id.clone(), oid);
        Ok(())
    }
    /// Ends the commit of Step `id` as `origin` was, but for its signatures: the
    /// commits they cover are written again.
    fn original_commit(
        &mut self,
        id: &StepId,
        origin: &GitCommitMapping,
        raw: &mut pack::ObjectBuffer,
    ) -> Result<()> {
        let original = decode_provenance(&origin.raw_commit_base64)?;
        let headers = import::parse_headers(&original)?;
        import::header(&headers, "author")?;
        import::header(&headers, "committer")?;
        for (key, value) in &headers {
            match key.as_str() {
                "tree" | "parent" => {}
                "gpgsig" | "gpgsig-sha256" | "mergetag" => self.report.warnings.push(format!("Signature header {key} removed from rebuilt Step {id}; raw provenance remains native")),
                _ => raw.header(key, value)?,
            }
        }
        raw.extend_from_slice(b"\n")?;
        raw.extend_from_slice(import::split_message(&original)?.1)
    }
    fn references(
        &mut self,
        references: Vec<Reference>,
        published: &BTreeMap<String, String>,
        progress: &mut Progress<'_, '_>,
    ) -> Result<()> {
        let total = Some(references.len());
        for (index, reference) in references.into_iter().enumerate() {
            let mut oid = self.report.commits[&reference.step].clone();
            if let Some(annotation) = &reference.annotation {
                oid = self.tag(&reference.name, annotation, &oid)?;
            }
            if published
                .get(&reference.name)
                .is_some_and(|old| old != &oid)
            {
                return Err(invalid(
                    "incomplete export reference differs from expected immutable result",
                ));
            }
            self.report.references.insert(reference.name, oid);
            self.objects
                .tell(progress, BridgePhase::ExportReferences, index + 1, total)?;
        }
        Ok(())
    }
    /// Writes the annotated tag `name` as it was, on the exported `commit` and
    /// without its signature.
    fn tag(&mut self, name: &str, annotation: &str, commit: &str) -> Result<String> {
        let original = decode_provenance(annotation)?;
        let mut raw = pack::ObjectBuffer::new(format!("object {commit}\n").as_bytes())?;
        for (key, value) in import::parse_headers(&original)? {
            if key != "object" {
                raw.header(&key, &value)?;
            }
        }
        raw.extend_from_slice(b"\n")?;
        let (_, mut message) = import::split_message(&original)?;
        if let Some(signature) = signature_start(message) {
            message = &message[..signature];
            self.report.warnings.push(format!(
                "Tag signature removed from {name}; original retained natively"
            ));
        }
        raw.extend_from_slice(message)?;
        self.pack.insert("tag", &raw)
    }
    fn tree(&mut self, id: &TreeId) -> Result<String> {
        if let Some(oid) = self.trees.get(id) {
            return Ok(oid.clone());
        }
        let tree = &self.objects.trees[id].0;
        let mut entries = tree.entries().iter().collect::<Vec<_>>();
        entries.sort_by(|a, b| {
            a.name()
                .as_str()
                .bytes()
                .chain(a.target().tree_id().map(|_| b'/'))
                .cmp(
                    b.name()
                        .as_str()
                        .bytes()
                        .chain(b.target().tree_id().map(|_| b'/')),
                )
        });
        let length = entries
            .iter()
            .filter(|e| !matches!(e.target(), TreeEntryTarget::Tombstone { .. }))
            .try_fold(0usize, |sum, e| {
                sum.checked_add(e.name().as_str().len())
                    .and_then(|n| n.checked_add(28))
            })
            .ok_or_else(|| BridgeError::Limit("Git tree bytes".into()))?;
        if length > MAX_OBJECT_BYTES {
            return Err(BridgeError::Limit("Git tree bytes".into()));
        }
        let mut input = Vec::with_capacity(length);
        for entry in entries {
            let (mode, oid) = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => ("40000", self.tree(tree_id)?),
                TreeEntryTarget::File { file_id } => (
                    if entry.executable() {
                        "100755"
                    } else {
                        "100644"
                    },
                    self.blob(file_id.as_str(), &self.objects.files[file_id])?,
                ),
                TreeEntryTarget::Symlink { symlink_id } => (
                    "120000",
                    self.blob(
                        symlink_id.as_str(),
                        self.objects.links[symlink_id].target().as_bytes(),
                    )?,
                ),
                TreeEntryTarget::Tombstone { .. } => continue,
                TreeEntryTarget::Conflict { .. } => {
                    return Err(invalid("conflict slipped through export validation"));
                }
            };
            input.extend_from_slice(mode.as_bytes());
            input.push(b' ');
            input.extend_from_slice(entry.name().as_str().as_bytes());
            input.push(0);
            input.extend_from_slice(&pack::oid_bytes(&oid)?);
        }
        let oid = self.pack.insert("tree", &input)?;
        self.trees.insert(id.clone(), oid.clone());
        Ok(oid)
    }
    fn blob(&mut self, key: &str, bytes: &[u8]) -> Result<String> {
        if let Some(id) = self.blobs.get(key) {
            return Ok(id.clone());
        }
        let id = self.pack.insert("blob", bytes)?;
        self.blobs.insert(key.to_owned(), id.clone());
        Ok(id)
    }
}
