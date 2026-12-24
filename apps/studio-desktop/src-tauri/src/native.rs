use layrs_client_core::native_scm::{checkout_kind, execute_projection, ProjectionAction};
use layrs_client_core::native_scm::{
    execute_remote, execute_workspace, start_due_maintenance, NativeRemoteRequest, WorkspaceAction,
};

/// Runs `work` on a blocking thread, then starts the maintenance its batches
/// made due: the answer does not wait for it.
pub async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tauri::Result<T> {
    let result = tauri::async_runtime::spawn_blocking(work).await;
    tauri::async_runtime::spawn_blocking(start_due_maintenance);
    result
}

#[tauri::command]
pub async fn native_checkout_kind(root: String) -> Result<String, String> {
    run_blocking(move || {
        checkout_kind(root)
            .map(|kind| kind.to_string())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn native_projection(
    root: String,
    request: ProjectionAction,
) -> Result<serde_json::Value, String> {
    run_blocking(move || execute_projection(root, request).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn native_workspace(
    root: String,
    request: WorkspaceAction,
) -> Result<serde_json::Value, String> {
    run_blocking(move || execute_workspace(root, request).map_err(|e| format!("{}: {e}", e.code())))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn native_remote(
    root: String,
    request: NativeRemoteRequest,
) -> Result<serde_json::Value, String> {
    run_blocking(move || execute_remote(root, request))
        .await
        .map_err(|e| e.to_string())?
}
