use super::*;

/// `import_digest` is the provenance of a conversion, which stays unready until
/// its source is copied.
pub(in crate::projection) fn create(
    root: &Path,
    family: &super::super::shared::PartialStoreFamily,
    worktree_id: WorktreeId,
    initial: ProjectionSnapshot,
    selection: &layrs_core::projection::ProjectionSelection,
    import_digest: Option<String>,
    faults: &dyn CreationFaults,
) -> Result<ProjectionStore> {
    initial.canonical_bytes()?;
    selection.validate_snapshot(&initial)?;
    validate_platform(&initial)?;
    if initial
        .entries
        .iter()
        .any(|e| e.state == layrs_core::projection::EntryState::Materialized)
    {
        return Err(invalid("shared bootstrap cannot claim materialized files"));
    }
    require_fresh_control(root)?;
    let checkout = crate::scm_v1::checkout::CheckoutReader::open(root, None)?;
    let root = checkout.root().to_owned();
    if root.starts_with(family.root()) || family.root().starts_with(&root) {
        return Err(invalid(
            "shared Store and checkout require separate nonnested roots",
        ));
    }
    let lease = family.lease(SessionMode::Shared)?;
    let member_path = family.member_metadata(&worktree_id);
    let metadata = create_member_directory(family, &member_path)?;
    fs::create_dir(root.join(".layrs"))?;
    sync_directory(&root)?;
    let local = PinnedDirectory::open(&root.join(".layrs"))?;
    let identity = ProjectionIdentity {
        store_id: family.identity().store_id.clone(),
        worktree_id,
        space_id: family.identity().space_id.clone(),
        origin: family.identity().origin.clone(),
        principal_id: family.identity().principal_id.clone(),
    };
    let binding = family.binding(
        &identity.worktree_id,
        DatabasePin::open(&member_path.join(DATABASE))?
            .identity()
            .to_owned(),
    );
    let marker = Marker {
        schema_version: "layrs.projection-store-format.v1".into(),
        magic: "LAYRS_NATIVE_STORE".into(),
        format_version: 4,
        min_reader_version: 4,
        identity,
        checkout_root: root
            .to_str()
            .ok_or_else(|| invalid("non-UTF8 checkout root"))?
            .into(),
        checkout_identity: checkout.identity(),
        store_identity: local.identity_token(),
        metadata_identity: metadata.identity_token(),
        initial_snapshot_digest: database::digest(0, None, &initial.canonical_bytes()?),
        initial_selection_digest: if matches!(
            selection,
            layrs_core::projection::ProjectionSelection::All
        ) {
            None
        } else {
            Some(selection::initial_digest(selection)?)
        },
        shared: Some(binding),
        import_digest,
    };
    let mut c = database::connect(&member_path.join(DATABASE), true)?;
    database::initialize(&mut c, &marker, &initial, selection)?;
    drop(c);
    metadata.sync()?;
    // Private bootstrap identity and registry intent precede the checkout marker.
    // Losing that marker can never make the owner impossible to classify safely.
    lease.register(&marker, false)?;
    faults.check(CreationPoint::DatabaseDurable)?;
    let mut file = local.create_file("FORMAT".as_ref())?;
    file.file_mut().write_all(&marker.bytes()?)?;
    file.file().sync_all()?;
    local.sync()?;
    faults.check(CreationPoint::MarkerDurable)?;
    let store = ProjectionStore { root, marker };
    if store.marker.import_digest.is_some() {
        return Ok(store);
    }
    lease.register(&store.marker, true)?;
    drop(lease);
    open(&store.root)
}

/// The directory of a new member, with its lock and an empty database. Creation is
/// exclusive; existing identities are never silently adopted.
fn create_member_directory(
    family: &super::super::shared::PartialStoreFamily,
    metadata: &Path,
) -> Result<PinnedDirectory> {
    let member = metadata
        .parent()
        .ok_or_else(|| invalid("invalid metadata parent"))?;
    let key = member
        .file_name()
        .ok_or_else(|| invalid("invalid member path"))?;
    let members = PinnedDirectory::open(family.root())?.open_child("worktrees".as_ref())?;
    fs::create_dir(member)?;
    members.sync()?;
    let metadata = members
        .open_child(key)?
        .ensure_private_child("metadata".as_ref())?;
    for name in ["layrs.lock", DATABASE] {
        metadata.create_file(name.as_ref())?.file().sync_all()?;
    }
    metadata.sync()?;
    Ok(metadata)
}

/// The bound recovery handle already holds the exact marker/private database,
/// an exclusive owner lock, and a validated writer. No root reopen
/// or caller-supplied snapshot may substitute a different member at acceptance.
pub(in crate::projection) fn finish_initialization(
    c: &mut rusqlite::Connection,
    held: &Held,
) -> Result<()> {
    let marker = &held.store.marker;
    if marker.shared.is_none() || marker.import_digest.is_some() {
        return Err(invalid(
            "ordinary initialization requires a non-import shared member",
        ));
    }
    if held.is_ready()? {
        return Ok(());
    }
    database::require_mutable(c)?;
    let current = database::current(c)?;
    let initial = super::super::offline::snapshot_at(c, 0, None)?.snapshot;
    let selection = super::super::selection::at(c, 0)?;
    marker.validate_initial_selection(&selection)?;
    validate_platform(&initial)?;
    if current.generation != 0 || current.snapshot != initial
        || super::super::selection::current(c)? != selection
        || initial.entries.iter().any(|e| e.state == layrs_core::projection::EntryState::Materialized)
        || c.query_row("SELECT EXISTS(SELECT 1 FROM projection_captures) OR EXISTS(SELECT 1 FROM projection_claims) OR EXISTS(SELECT 1 FROM projection_preparations) OR EXISTS(SELECT 1 FROM projection_budgets) OR EXISTS(SELECT 1 FROM projection_prejournal) OR EXISTS(SELECT 1 FROM projection_publications)", [], |r| r.get::<_, bool>(0))?
    {
        return Err(invalid("bootstrap already contains accepted work"));
    }
    held.validate(c)?;
    held.lease()?.register(marker, true)
}
