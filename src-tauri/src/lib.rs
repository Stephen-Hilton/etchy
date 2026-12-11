mod catalog;
mod config;
mod content;
mod engine;
mod image;
mod model;
mod platform;
mod ptable;

use model::*;
use platform::Platform;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

struct AppState {
    platform: Arc<dyn Platform>,
    building: Arc<AtomicBool>,
    downloading: Arc<AtomicBool>,
    cancel_download: Arc<AtomicBool>,
}

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

#[tauri::command]
fn host_caps(state: State<'_, AppState>) -> Caps {
    state.platform.caps()
}

#[tauri::command]
async fn list_drives(state: State<'_, AppState>) -> Result<Vec<Drive>, String> {
    let p = state.platform.clone();
    blocking(move || p.list_drives()).await
}

#[tauri::command]
async fn inspect_boot_image(path: String, password: Option<String>) -> Result<image::ImageInfo, String> {
    blocking(move || image::inspect(Path::new(&path), password.as_deref().filter(|s| !s.is_empty()), &config::tmp_dir())).await
}

#[derive(Serialize)]
struct Described {
    path: String,
    kind: ContentKind,
    exists: bool,
    bytes: u64,
    encrypted: bool,
}

/// Size up picked files/folders for display. Never needs a password.
#[tauri::command]
async fn describe_paths(paths: Vec<String>) -> Result<Vec<Described>, String> {
    blocking(move || {
        Ok(paths
            .into_iter()
            .map(|path| {
                let p = Path::new(&path);
                let kind = content::kind_of(p);
                let item = ContentItem { path: path.clone(), kind, extract: true };
                let m = content::measure(&item, None, false).ok();
                let exists = p.exists();
                Described {
                    path,
                    kind,
                    exists,
                    bytes: m.map(|m| m.bytes).unwrap_or(0),
                    encrypted: m.map(|m| m.encrypted).unwrap_or(false),
                }
            })
            .collect())
    })
    .await
}

#[tauri::command]
fn save_config(config: Config) -> Result<String, String> {
    config::save(&config).map_err(err)
}

#[tauri::command]
fn list_configs() -> Result<Vec<config::Saved>, String> {
    config::list().map_err(err)
}

#[tauri::command]
fn load_config(file: String) -> Result<Config, String> {
    config::load(&file).map_err(err)
}

#[tauri::command]
async fn start_build(app: AppHandle, state: State<'_, AppState>, request: BuildRequest) -> Result<Report, String> {
    let building = state.building.clone();
    if building.swap(true, Ordering::SeqCst) {
        return Err("A build is already running".into());
    }
    let p = state.platform.clone();
    let res = blocking(move || {
        let emit = |e: Event| {
            let _ = app.emit("build-event", e);
        };
        engine::run(p.as_ref(), &request, &config::tmp_dir(), &emit)
    })
    .await;
    building.store(false, Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(config::tmp_dir());
    res
}

#[tauri::command]
async fn eject_drive(state: State<'_, AppState>, device: String) -> Result<(), String> {
    let p = state.platform.clone();
    blocking(move || p.eject(&device)).await
}

#[tauri::command]
fn reveal_paths(state: State<'_, AppState>, paths: Vec<String>) {
    state.platform.reveal(&paths);
}

#[tauri::command]
fn open_url(state: State<'_, AppState>, url: String) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("Only web links can be opened".into());
    }
    state.platform.open_url(&url);
    Ok(())
}

#[tauri::command]
fn about_text() -> String {
    catalog::AGENT_NOTES.to_string()
}

#[tauri::command]
fn catalog_get() -> Result<catalog::View, String> {
    catalog::view().map_err(err)
}

#[tauri::command]
async fn catalog_check(entry: catalog::ImageEntry) -> Result<catalog::Check, String> {
    blocking(move || catalog::check(&entry)).await
}

#[tauri::command]
fn catalog_add(entry: catalog::ImageEntry) -> Result<(), String> {
    catalog::add(entry).map_err(err)
}

#[tauri::command]
fn catalog_remove(id: String) -> Result<(), String> {
    catalog::remove(&id).map_err(err)
}

#[tauri::command]
fn catalog_restore(id: String) -> Result<(), String> {
    catalog::restore(&id).map_err(err)
}

#[tauri::command]
async fn download_image(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<catalog::Downloaded, String> {
    let busy = state.downloading.clone();
    if busy.swap(true, Ordering::SeqCst) {
        return Err("Another download is already running".into());
    }
    let cancel = state.cancel_download.clone();
    cancel.store(false, Ordering::SeqCst);
    let res = blocking(move || {
        let emit = |p: catalog::Progress| {
            let _ = app.emit("download-event", p);
        };
        catalog::download(&id, &cancel, &emit)
    })
    .await;
    busy.store(false, Ordering::SeqCst);
    res
}

#[tauri::command]
fn cancel_download(state: State<'_, AppState>) {
    state.cancel_download.store(true, Ordering::SeqCst);
}

pub fn run() {
    let _ = std::fs::remove_dir_all(config::tmp_dir());
    catalog::write_agent_notes();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState { platform: platform::current(), building: Arc::new(AtomicBool::new(false)),
            downloading: Arc::new(AtomicBool::new(false)),
            cancel_download: Arc::new(AtomicBool::new(false)),
        })
        .invoke_handler(tauri::generate_handler![
            host_caps,
            list_drives,
            inspect_boot_image,
            describe_paths,
            save_config,
            list_configs,
            load_config,
            start_build,
            eject_drive,
            reveal_paths,
            open_url,
            about_text,
            catalog_get,
            catalog_check,
            catalog_add,
            catalog_remove,
            catalog_restore,
            download_image,
            cancel_download
        ])
        .run(tauri::generate_context!())
        .expect("error while running Etchy");
}
