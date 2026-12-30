//! How admission says what it refuses.
use super::*;

pub(super) fn admission_rejected(object: &StoreObjectId) -> StoreError {
    StoreError::AdmissionRejected {
        kind: "SpaceObjectAdmission",
        id: object.to_string(),
    }
}

pub(super) fn mutation_rejected(kind: &'static str, id: &impl std::fmt::Display) -> StoreError {
    StoreError::AdmissionRejected {
        kind,
        id: id.to_string(),
    }
}

pub(super) fn candidate_graph_rejected(error: impl std::fmt::Display) -> StoreError {
    StoreError::AdmissionRejected {
        kind: "Operation history",
        id: error.to_string(),
    }
}

pub(super) fn invalid_operation_frontier(
    operation: &Operation,
    reason: impl Into<String>,
) -> StoreError {
    StoreError::InvalidOperationHeadsTransition {
        operation_id: operation.id().clone(),
        reason: reason.into(),
    }
}

pub(super) fn graph_corruption(error: impl std::fmt::Display) -> StoreError {
    StoreError::Corruption {
        message: format!("invalid candidate graph: {error}"),
    }
}
