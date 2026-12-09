pub mod clone;
pub mod restore;
pub mod scan;

use clone::{CloneRequest, CloneSummary, Cloner, Progress};
use scan::{ConnInfo, ScanResult, ServerInfo};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::{Update, UpdaterExt};

#[derive(Default)]
struct AppState {
    cancel: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    pending_update: Mutex<Option<Update>>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())
}

// ---------- databases ----------

#[tauri::command]
async fn scan_servers() -> Result<ScanResult, String> {
    blocking(scan::scan).await
}

/// Connect to a server by hand (other host, or a password the scan didn't know).
#[tauri::command]
async fn connect_server(conn: ConnInfo) -> Result<ServerInfo, String> {
    blocking(move || scan::inspect(conn, None)).await
}

#[tauri::command]
async fn pick_sql_file(app: AppHandle, suggested: String) -> Option<String> {
    app.dialog()
        .file()
        .set_file_name(format!("{suggested}.sql"))
        .add_filter("SQL", &["sql"])
        .blocking_save_file()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
async fn start_clone(app: AppHandle, state: State<'_, AppState>, request: CloneRequest) -> Result<CloneSummary, String> {
    job(&state, move |cancel| {
        Cloner {
            cancel,
            on_progress: |p: Progress| {
                let _ = app.emit("clone-progress", p);
            },
        }
        .run(request)
    })
    .await
}

/// Runs a long job on a worker thread; one job at a time.
async fn job<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&AtomicBool) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    if state.busy.swap(true, Ordering::SeqCst) {
        return Err("มีงานอื่นทำอยู่ รอให้เสร็จก่อน".into());
    }
    state.cancel.store(false, Ordering::SeqCst);
    let cancel = state.cancel.clone();
    let result = blocking(move || f(&cancel)).await;
    state.busy.store(false, Ordering::SeqCst);
    result?
}

#[tauri::command]
async fn pick_open_sql_file(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .add_filter("SQL", &["sql"])
        .blocking_pick_file()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
async fn export_bundle(
    app: AppHandle,
    state: State<'_, AppState>,
    source: ConnInfo,
    databases: Vec<String>,
    path: String,
) -> Result<CloneSummary, String> {
    job(&state, move |cancel| {
        clone::export_bundle(&source, &databases, &path, cancel, |p| {
            let _ = app.emit("clone-progress", p);
        })
    })
    .await
}

#[tauri::command]
async fn inspect_sql_file(path: String) -> Result<restore::SqlFileInfo, String> {
    blocking(move || restore::inspect(&path)).await?
}

#[tauri::command]
async fn start_import(
    app: AppHandle,
    state: State<'_, AppState>,
    request: restore::ImportRequest,
) -> Result<restore::ImportSummary, String> {
    job(&state, move |cancel| {
        restore::import(request, cancel, |p| {
            let _ = app.emit("import-progress", p);
        })
    })
    .await
}

#[tauri::command]
fn cancel_clone(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::SeqCst);
}

// ---------- updates (GitHub Releases, signed, like Sparkle) ----------

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    version: String,
    notes: Option<String>,
    date: Option<String>,
}

#[derive(Clone, Serialize)]
struct DownloadProgress {
    downloaded: u64,
    total: Option<u64>,
}

#[tauri::command]
async fn check_update(app: AppHandle, state: State<'_, AppState>) -> Result<Option<UpdateInfo>, String> {
    let update = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    let info = update.as_ref().map(|u| UpdateInfo {
        current: u.current_version.clone(),
        version: u.version.clone(),
        notes: u.body.clone(),
        date: u.date.map(|d| d.date().to_string()),
    });
    *state.pending_update.lock().unwrap() = update;
    Ok(info)
}

/// Downloads, verifies the signature, installs, and restarts.
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let update = state.pending_update.lock().unwrap().take().ok_or("ไม่มีอัปเดตที่รอติดตั้ง")?;
    let mut downloaded = 0u64;
    let emitter = app.clone();
    update
        .download_and_install(
            move |chunk, total| {
                downloaded += chunk as u64;
                let _ = emitter.emit("update-progress", DownloadProgress { downloaded, total });
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;
    app.restart();
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .setup(|app| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_title(&format!("DB Clone {}", app.package_info().version));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            scan_servers,
            connect_server,
            pick_sql_file,
            start_clone,
            cancel_clone,
            pick_open_sql_file,
            export_bundle,
            inspect_sql_file,
            start_import,
            check_update,
            install_update,
            app_version,
        ])
        .run(tauri::generate_context!())
        .expect("error while running DB Clone");
}
