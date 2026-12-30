//! Thin, fail-closed HTTP boundary for the native Sync V3 protocol.
//!
//! This module deliberately owns no SQL or repository policy. Handlers decode
//! bounded wire requests and delegate to an injected [`V3Facade`].

mod adapters;
mod auth;
mod body;
mod endpoints;
mod error;
mod production;
mod range;
mod router;
mod running;
mod state;

pub use production::ProductionV3Facade;
pub use range::{ByteRange, RequestedRange, parse_range_header, resolve_range};
pub use router::router;
pub use state::{
    AuthenticatedPrincipal, DownloadResult, DownloadStream, StoredTransactionReceipt,
    UnavailableV3Facade, UploadDisposition, UploadResult, UploadStream, V3Facade, V3HttpLimits,
    V3HttpState, V3ServiceError,
};

#[cfg(test)]
mod tests;
