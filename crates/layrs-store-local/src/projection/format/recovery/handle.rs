use super::*;

/// Reviewed filesystem/metadata identity. Digests use `blake3:` followed by 64
/// lowercase hexadecimal digits; native identity strings are opaque.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecoveryBinding {
    pub identity: ProjectionIdentity,
    pub checkout_identity: String,
    pub marker_digest: String,
    pub database_identity: String,
    pub family_marker_digest: Option<String>,
}
impl RecoveryBinding {
    fn validate(&self) -> Result<()> {
        let digest = |s: &str| {
            s.strip_prefix("blake3:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        };
        if !digest(&self.marker_digest)
            || self
                .family_marker_digest
                .as_deref()
                .is_some_and(|s| !digest(s))
            || [&self.checkout_identity, &self.database_identity]
                .iter()
                .any(|s| s.is_empty() || s.len() > 512)
        {
            return Err(invalid("invalid recovery binding encoding"));
        }
        validate_identity(&self.identity)
    }
    pub(super) fn of(held: &Held) -> Result<Self> {
        let marker = &held.store.marker;
        let mut digest = blake3::Hasher::new();
        digest.update(b"layrs-projection-recovery-marker-v1\0");
        digest.update(&marker.bytes()?);
        let family = held.family.as_ref();
        Ok(Self {
            identity: marker.identity.clone(),
            checkout_identity: marker.checkout_identity.clone(),
            marker_digest: format!("blake3:{}", digest.finalize()),
            database_identity: held.database.identity().to_owned(),
            family_marker_digest: family
                .map(shared::Lease::recovery_marker_digest)
                .transpose()?,
        })
    }
    /// Checks that `held` is the checkout that was reviewed.
    pub(super) fn require(&self, held: &Held) -> Result<&Self> {
        self.validate()?;
        if Self::of(held)? != *self {
            return Err(invalid("recovery binding changed"));
        }
        Ok(self)
    }
}

/// Retains the reviewed marker and root pin. It grants only explicit recovery;
/// every method reacquires and validates the same private/family bindings.
pub struct ProjectionRecovery {
    store: ProjectionStore,
    binding: RecoveryBinding,
    caller: PinnedDirectory,
}
impl ProjectionRecovery {
    pub(super) fn open(root: &Path, expected: &RecoveryBinding) -> Result<Self> {
        inspect(root, false, Some(expected))?;
        let (caller, store) = located(root)?;
        // No SQL/effects in construction after the readonly inspection. The
        // complete binding is checked again under the operation's owner lock.
        if caller.identity_token() != expected.checkout_identity
            || store.identity() != &expected.identity
        {
            return Err(invalid("recovery binding changed"));
        }
        Ok(Self {
            store,
            binding: expected.clone(),
            caller,
        })
    }
    fn access(&self, initializing: bool) -> Result<Access> {
        self.caller.verify_path_identity()?;
        access(&self.store, &self.binding, initializing)
    }
    /// A checkout alone can roll back its private database explicitly. Shared
    /// private or family hot journals cannot prove their backend and
    /// staged content state without rollback, so this entry refuses them.
    pub fn recover_databases(&self) -> Result<ProjectionInspection> {
        self.caller.verify_path_identity()?;
        inspect(&self.store.root, true, Some(&self.binding))
    }
    pub fn resume_initialization(&self) -> Result<ProjectionInspection> {
        let access = self.access(true)?;
        access.run(|access| super::super::family::finish_initialization(&self.store, access))?;
        inspect(&self.store.root, false, Some(&self.binding))
    }
    pub fn resume_installation(&self) -> Result<VersionedProjection> {
        install::resume_with_access(&self.store, self.access(false)?)
    }
    pub fn resume_refresh(&self) -> Result<VersionedProjection> {
        refresh::resume_with_access(&self.store, self.access(false)?)
    }
    pub fn resume_namespace(&self) -> Result<CapturedPatch> {
        namespace::resume_with_access(&self.store, self.access(false)?)
    }
    pub fn resume_restore(&self) -> Result<RestoreReceipt> {
        restore::resume_with_access(&self.store, self.access(false)?)
    }
    pub fn resume_rebase(&self) -> Result<CapturedPatch> {
        rebase::resume_with_access(&self.store, self.access(false)?)
    }
    pub fn cancel_shared_reservation(&self) -> Result<()> {
        retention::cancel_with_access(&self.store, self.access(false)?)
    }
}

/// No implicit SQLite rollback or claim settlement.
fn access(
    store: &ProjectionStore,
    expected: &RecoveryBinding,
    initializing: bool,
) -> Result<Access> {
    let held = Held::open(store, SessionMode::Exclusive)?;
    expected.require(&held)?;
    if initializing && store.marker.import_digest.is_some() {
        return Err(invalid("conversion requires source-preserving recovery"));
    }
    if !held.is_ready()? && !initializing {
        return Err(invalid("Worktree registration is not ready"));
    }
    held.access(SessionMode::Exclusive)
}
