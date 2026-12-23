use super::{ClientId, IdempotencyKey, SyncV3Protocol};
use layrs_core::scm::{ObjectId, SpaceId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionErrorType {
    #[serde(rename = "syncTransactionError")]
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionErrorCode {
    IdempotencyDigestMismatch,
    RequestDigestMismatch,
}

/// Closed pre-semantic error response. These failures never create a receipt,
/// AuthorizationSnapshot, idempotency success row, or Space event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncTransactionError {
    pub protocol: SyncV3Protocol,
    #[serde(rename = "type")]
    pub message_type: TransactionErrorType,
    pub code: TransactionErrorCode,
    pub http_status: u16,
    pub receipt_created: bool,
    pub space_id: SpaceId,
    pub client_id: ClientId,
    pub idempotency_key: IdempotencyKey,
    pub request_digest: ObjectId,
    pub expected_request_digest: ObjectId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_receipt_unchanged: Option<bool>,
    pub message: String,
}
