mod folder_dialog;
mod git;
mod git_bridge;
mod native;

use layrs_client_core::native_scm::{run_detached_maintenance, MAINTENANCE_COMMAND};
use tauri::{Manager, PhysicalSize, Size};

#[tauri::command]
fn select_folder(
    window: tauri::WebviewWindow,
    initial_directory: Option<String>,
) -> Result<Option<String>, String> {
    folder_dialog::select_folder(&window, initial_directory)
}

fn apply_e2e_window_settings(app: &tauri::App) -> Result<(), tauri::Error> {
    if let Some(window) = app.get_webview_window("main") {
        if let Ok(instance_id) = std::env::var("LAYRS_E2E_INSTANCE_ID") {
            window.set_title(&format!("Layrs Studio E2E {instance_id}"))?;
        }

        if std::env::var("LAYRS_E2E_WINDOW_SIZE").ok().as_deref() == Some("1920x1080") {
            window.set_size(Size::Physical(PhysicalSize::new(1920, 1080)))?;
            let _ = window.center();
        }
    }

    Ok(())
}

fn configure_bundled_lens_worker(app: &tauri::App) -> Result<(), tauri::Error> {
    if std::env::var_os("LAYRS_LENS_WORKER").is_some()
        || std::env::var_os("LAYRS_LENS_WORKER_SHA256").is_some()
    {
        return Ok(());
    }
    let bundled = app.path().resource_dir()?.join("layrs-lens-worker.exe");
    let worker = if bundled.is_file() {
        bundled
    } else if cfg!(debug_assertions) {
        std::path::PathBuf::from(env!("LAYRS_DEBUG_WORKER_PATH"))
    } else {
        return Err(tauri::Error::AssetNotFound("bundled Lens worker".into()));
    };
    std::env::set_var("LAYRS_LENS_WORKER", worker);
    std::env::set_var(
        "LAYRS_LENS_WORKER_SHA256",
        env!("LAYRS_BUNDLED_WORKER_SHA256"),
    );
    Ok(())
}

fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    // Detached maintenance pass (started after a batch found one due): no window.
    if args.first().map(String::as_str) == Some(MAINTENANCE_COMMAND) {
        std::process::exit(run_detached_maintenance(&args[1..]));
    }
    tauri::Builder::default()
        .manage(git_bridge::GitBridgeState::default())
        .setup(|app| {
            configure_bundled_lens_worker(app)?;
            apply_e2e_window_settings(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            native::native_workspace,
            native::native_remote,
            native::native_checkout_kind,
            native::native_projection,
            git_bridge::native_git_bridge,
            git::native_git,
            select_folder
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Layrs Studio Desktop");
}
