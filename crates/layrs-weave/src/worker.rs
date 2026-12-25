//! Resource limits of the worker process, and what the Lens guest inside it
//! answers. The limits alone are no sandbox: the guest has no imports.
use crate::reconciliation::*;
use layrs_lens_sdk::LensReconcileRequest;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod linux;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

pub(crate) const PROTOCOL: &str = "layrs.native-lens-worker.v1";
const MAX_WIRE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerLimits {
    /// Windows committed memory or Linux RLIMIT_AS for the entire sole worker.
    /// This is not an RSS measurement or a bound on the parent application.
    pub memory_bytes: usize,
    pub deadline_ms: u32,
    pub input_bytes: usize,
    pub output_bytes: usize,
}
impl Default for WorkerLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 128 * 1024 * 1024,
            deadline_ms: 5000,
            input_bytes: MAX_WIRE,
            output_bytes: MAX_WIRE,
        }
    }
}
impl WorkerLimits {
    pub(crate) fn validate(self) -> Result<(), WorkerError> {
        if !(4 * 1024 * 1024..=512 * 1024 * 1024).contains(&self.memory_bytes)
            || !(1..=30000).contains(&self.deadline_ms)
            || self.input_bytes == 0
            || self.input_bytes > MAX_WIRE
            || self.output_bytes == 0
            || self.output_bytes > MAX_WIRE
        {
            return Err(WorkerError::InvalidLimits);
        }
        Ok(())
    }
}
#[derive(Debug)]
pub enum WorkerError {
    UnsupportedPlatform,
    InvalidLimits,
    InputLimit,
    OutputLimit,
    FuelLimit,
    WasmGrowthLimit,
    /// The Lens trapped, refused its input or gave an invalid output.
    LensFailure,
    Deadline,
    ProcessExit(u32),
    Io(io::Error),
    Protocol(String),
    Reconciliation(FileMergeError),
}
impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FuelLimit => return f.write_str("Lens WASM fuel budget exhausted"),
            Self::WasmGrowthLimit => {
                return f.write_str("Lens WASM memory/table growth limit exceeded");
            }
            Self::LensFailure => {
                return f.write_str("Lens trapped, refused its input or gave an invalid output");
            }
            _ => {}
        }
        write!(f, "native Lens worker: {self:?}")
    }
}
impl std::error::Error for WorkerError {}
impl From<io::Error> for WorkerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) protocol: String,
    pub(crate) request: LensReconcileRequest,
    pub(crate) policy: FileMergePolicy,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    pub(crate) protocol: String,
    pub(crate) result: Result<FileMergePlan, FileMergeError>,
}

pub(crate) fn canonical(value: &impl Serialize) -> Result<Vec<u8>, WorkerError> {
    layrs_core::scm::canonical_json(value).map_err(|e| WorkerError::Protocol(e.to_string()))
}

/// Once `cancelled` is set, the process is killed and reaped, and the call
/// fails.
pub(crate) fn run_process(
    executable: &Path,
    args: &[&str],
    input: &[u8],
    limits: WorkerLimits,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, WorkerError> {
    #[cfg(windows)]
    {
        windows::run(executable, args, input, limits, cancelled)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        linux::run(executable, args, input, limits, cancelled)
    }
    #[cfg(not(any(windows, all(target_os = "linux", target_arch = "x86_64"))))]
    {
        let _ = (executable, args, input, limits, cancelled);
        Err(WorkerError::UnsupportedPlatform)
    }
}

/// One bounded request and one canonical response, then process termination.
pub fn serve(input: impl Read, mut output: impl Write) -> Result<(), WorkerError> {
    let mut bytes = Vec::new();
    input.take((MAX_WIRE + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_WIRE {
        return Err(WorkerError::InputLimit);
    }
    let request: Request =
        serde_json::from_slice(&bytes).map_err(|e| WorkerError::Protocol(e.to_string()))?;
    if request.protocol != PROTOCOL || canonical(&request)? != bytes {
        return Err(WorkerError::Protocol(
            "noncanonical or unknown request".into(),
        ));
    }
    let reply = Reply {
        protocol: PROTOCOL.into(),
        result: reconcile_file(&request.request, request.policy),
    };
    let bytes = canonical(&reply)?;
    if bytes.len() > MAX_WIRE {
        return Err(WorkerError::OutputLimit);
    }
    output.write_all(&bytes)?;
    output.flush()?;
    Ok(())
}
