pub mod classifier;
pub mod config;
pub mod mosaic;

use classifier::{
    analyze, apply_mosaic_tag_to_file_name, execute_plan, AnalyzePlan, AnalyzeRequest,
    ExecuteRequest, ExecuteResult, MosaicResult, VIDEO_EXTS,
};
use config::{load_config, save_config, AppConfig};
use mosaic::{
    detect_batch, get_cached_map, get_status, set_override, MosaicBatchResult, MosaicStatus,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

pub struct ClassifyState {
    pub cancel_flag: Mutex<Arc<AtomicBool>>,
}

impl Default for ClassifyState {
    fn default() -> Self {
        Self {
            cancel_flag: Mutex::new(Arc::new(AtomicBool::new(false))),
        }
    }
}

#[tauri::command]
pub fn cmd_get_config() -> AppConfig {
    load_config()
}

#[tauri::command]
pub fn cmd_set_config(cfg: AppConfig) -> Result<(), String> {
    save_config(&cfg)
}

#[tauri::command]
pub fn cmd_is_dir(path: String) -> bool {
    !path.trim().is_empty() && Path::new(path.trim()).is_dir()
}

#[tauri::command]
pub fn cmd_is_file(path: String) -> bool {
    !path.trim().is_empty() && Path::new(path.trim()).is_file()
}

#[tauri::command]
pub fn cmd_pick_folder(title: Option<String>) -> Option<String> {
    let mut dlg = rfd::FileDialog::new();
    if let Some(t) = title {
        dlg = dlg.set_title(t);
    }
    dlg.pick_folder().map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
pub fn cmd_pick_files(title: Option<String>) -> Option<Vec<String>> {
    let mut dlg = rfd::FileDialog::new().add_filter("视频文件", VIDEO_EXTS);
    if let Some(t) = title {
        dlg = dlg.set_title(t);
    }
    dlg.pick_files()
        .map(|list| list.into_iter().map(|p| p.to_string_lossy().to_string()).collect())
}

#[tauri::command]
pub fn cmd_analyze(req: AnalyzeRequest) -> AnalyzePlan {
    analyze(req)
}

#[tauri::command]
pub async fn cmd_execute(app: AppHandle, req: ExecuteRequest) -> Result<ExecuteResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        execute_plan(req, |ev| {
            let _ = app.emit("move-progress", ev);
        })
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn cmd_mosaic_status() -> MosaicStatus {
    get_status()
}

#[tauri::command]
pub fn cmd_mosaic_cached_map(file_paths: Vec<String>) -> HashMap<String, MosaicResult> {
    get_cached_map(&file_paths)
}

#[tauri::command]
pub fn cmd_mosaic_override(file_path: String, label: String) -> Result<(), String> {
    set_override(&file_path, &label)
}

#[tauri::command]
pub fn cmd_mosaic_cancel(state: State<'_, ClassifyState>) {
    if let Ok(flag) = state.cancel_flag.lock() {
        flag.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
pub async fn cmd_mosaic_detect_batch(
    app: AppHandle,
    state: State<'_, ClassifyState>,
    file_paths: Vec<String>,
    samples: Option<usize>,
    force: Option<bool>,
) -> Result<MosaicBatchResult, String> {
    let new_flag = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.cancel_flag.lock().map_err(|e| e.to_string())?;
        guard.store(true, Ordering::Relaxed);
        *guard = new_flag.clone();
    }

    let sample_count = samples.unwrap_or(18).clamp(4, 40);
    let force_run = force.unwrap_or(false);

    tauri::async_runtime::spawn_blocking(move || {
        detect_batch(
            file_paths,
            sample_count,
            force_run,
            new_flag,
            |item| {
                let _ = app.emit("mosaic-item", item);
            },
            |prog| {
                let _ = app.emit("mosaic-progress", prog);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn cmd_apply_mosaic_tag(file_name: String, label: String, mode: String) -> String {
    apply_mosaic_tag_to_file_name(&file_name, &label, &mode)
}

#[tauri::command]
pub fn cmd_open_folder(path: String) -> bool {
    Command::new("explorer.exe").arg(&path).spawn().is_ok()
}
