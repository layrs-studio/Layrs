//! Operation-local content authority, borrowed from format::Access only.
use super::*;
use rusqlite::Connection;

pub(in crate::projection) struct ContentScope<'a> {
    marker: &'a Marker,
    root: &'a Path,
    _owner: &'a StoreLock,
    family: Option<&'a shared::Lease>,
    metadata: &'a PinnedDirectory,
    database: &'a super::super::file::DatabasePin,
    boundaries: &'a PreliminaryPins,
    recovery_binding: Option<&'a RecoveryBinding>,
}

impl<'a> ContentScope<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        marker: &'a Marker,
        root: &'a Path,
        owner: &'a StoreLock,
        family: Option<&'a shared::Lease>,
        metadata: &'a PinnedDirectory,
        database: &'a super::super::file::DatabasePin,
        boundaries: &'a PreliminaryPins,
        recovery_binding: Option<&'a RecoveryBinding>,
    ) -> Self {
        Self {
            marker,
            root,
            _owner: owner,
            family,
            metadata,
            database,
            boundaries,
            recovery_binding,
        }
    }

    pub(in crate::projection) fn validate(
        &self,
        c: &Connection,
        store: &ProjectionStore,
    ) -> Result<()> {
        if self.marker != &store.marker || self.root != store.root {
            return Err(invalid("content scope differs from owning projection"));
        }
        self.boundaries.verify(self.root, self.marker)?;
        verify_boundaries(self.root, self.marker, self.metadata, self.database)?;
        if let Some(expected) = self.recovery_binding {
            recovery::verify_binding(self.root, self.marker, self.database, self.family, expected)?;
        }
        database::require_known_schema(c)?;
        if let Some(family) = self.family {
            family.verify()?;
        }
        Ok(())
    }
}

/// The borrowed form never re-acquires owner/lifecycle gates or a generic lease.
#[allow(clippy::large_enum_variant)] // One short-lived value per operation.
pub(in crate::projection) enum ContentFamily<'a> {
    Borrowed(Option<&'a shared::Lease>),
    Owned(Option<shared::Lease>),
}
impl ContentFamily<'_> {
    pub(in crate::projection) fn as_ref(&self) -> Option<&shared::Lease> {
        match self {
            Self::Borrowed(lease) => *lease,
            Self::Owned(lease) => lease.as_ref(),
        }
    }
}

pub(in crate::projection) fn content_family<'a>(
    c: &Connection,
    store: &ProjectionStore,
    scope: Option<&'a ContentScope<'_>>,
) -> Result<ContentFamily<'a>> {
    if let Some(scope) = scope {
        scope.validate(c, store)?;
        Ok(ContentFamily::Borrowed(scope.family))
    } else {
        database::require_known_schema(c)?;
        Ok(ContentFamily::Owned(shared::for_store(store)?))
    }
}
