/// Merge planning is host-only; the WASM guest reconciles single files.
#[cfg(not(target_arch = "wasm32"))]
pub mod graph_merge;
/// Pure file reconciliation. Graph planning and atomic acceptance are separate.
pub mod reconciliation;
#[cfg(not(target_arch = "wasm32"))]
pub mod wasm_host;
/// The worker process of `wasm_host`, and the request its guest answers.
pub mod worker;
