//! Packs through the public API of a complete Store: their contents, their
//! admissions, how they merge, and what damage does to them.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use layrs_core::scm::{
    CaptureReason, Chunk, ChunkingDescriptor, FileId, FileManifest, Layer, LayerHeadSet, LayerId,
    LayerKind, LayerSettings, LayerStatus, Metadata, ObservationId, Operation, OperationId,
    OperationKind, RepoPathComponent, RepositoryView, RepositoryViewId, Space, SpaceId, Step,
    StepId, StepObservation, StoreId, Timestamp, Tree, TreeEntry, TreeEntryTarget, fixed_chunking,
};
use layrs_store::scm::{
    CanonicalObject, EntityRecord, FileAvailability, OperationHeadsCas, RepositoryViewCas,
    ScmReader, ScmRepository, SpaceObjectAdmission, StoreError, StoreMutation, StoreObjectId,
    TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::{
    CasFaultPoint, CasLocation, FsckFindingCode, FsckOptions, MaintenanceOutcome, MetadataRewrite,
    NativeCas, NativeScmReader, NativeScmRepository, RepositoryFaultPoint,
    blocks_read_on_this_thread, existence_proofs_on_this_thread, forget_loaded_packs,
    fsck_existing, held_pack_files, init, maintain, maintain_explicit, maintain_with_pause,
    maintenance_paused, open, open_exclusive, rewrite_metadata, set_consolidation_budget,
    set_inline_pack_limit, set_vacuum_min_pages, take_maintenance_due,
};
use rusqlite::Connection;

#[path = "scm_packs/admissions.rs"]
mod admissions;
#[path = "scm_packs/audit.rs"]
mod audit;
mod common;
#[path = "scm_packs/consolidation.rs"]
mod consolidation;
#[path = "scm_packs/contents.rs"]
mod contents;
#[path = "scm_packs/damage.rs"]
mod damage;
#[path = "scm_packs/history.rs"]
mod history;
#[path = "scm_packs/image.rs"]
mod image;
#[path = "scm_packs/inline.rs"]
mod inline;
#[path = "scm_packs/maintenance.rs"]
mod maintenance;
#[path = "scm_packs/support.rs"]
mod support;
#[path = "scm_packs/whole_files.rs"]
mod whole_files;
use common::{FailAt, TestRoot, assert_fsck_clean, fragment_metadata, remove_fragments};
use image::{PackRecord, read_pack, record_blocks};
use support::*;
