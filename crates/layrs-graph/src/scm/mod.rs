//! Deterministic graph algorithms for the native Layrs SCM model.

mod ancestry;
mod dag;
mod error;
mod heads;
mod operation_dag;
mod selectors;
mod step_dag;

pub use ancestry::{Ancestry, READS_PER_STEP, steps_beyond};
pub use error::{GraphObjectKind, ScmGraphError};
pub use heads::{NormalizedHeads, normalize_heads, validate_heads, validate_repository_view};
pub use operation_dag::OperationDag;
pub use selectors::{
    ReferenceKind, ReferenceSelector, SelectorError, SelectorSnapshot, StepSelector,
};
pub use step_dag::StepDag;
