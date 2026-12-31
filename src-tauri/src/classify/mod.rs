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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

/// 退出时等待正在复制的文件收尾的最长时间（分块复制在一块之内就会响应取消）
const MOVE_SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

pub struct ClassifyState {
    pub cancel_flag: Mutex<Arc<AtomicBool>>,
    /// 归档移动任务进行中为 Some（持有它的取消标志）
    pub move_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl Default for ClassifyState {
    fn default() -> Self {
        Self {
            cancel_flag: Mutex::new(Arc::new(AtomicBool::new(false))),
            move_cancel: Mutex::new(None),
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

/// 原生对话框会阻塞到用户选择为止，放进阻塞线程池，不占住主线程
#[tauri::command]
pub async fn cmd_pick_folder(title: Option<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dlg = rfd::FileDialog::new();
        if let Some(t) = title {
            dlg = dlg.set_title(t);
        }
        dlg.pick_folder()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn cmd_pick_files(title: Option<String>) -> Option<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dlg = rfd::FileDialog::new().add_filter("视频文件", VIDEO_EXTS);
        if let Some(t) = title {
            dlg = dlg.set_title(t);
        }
        dlg.pick_files()
            .map(|list| list.into_iter().map(|p| p.to_string_lossy().to_string()).collect())
    })
    .await
    .ok()
    .flatten()
}

/// 扫描目录、逐个读元数据是同步 IO：放进阻塞线程池，大目录不会卡住界面
#[tauri::command]
pub async fn cmd_analyze(req: AnalyzeRequest) -> AnalyzePlan {
    tauri::async_runtime::spawn_blocking(move || analyze(req))
        .await
        .unwrap_or_else(|e| {
            let mut plan = AnalyzePlan {
                ok: false,
                src_dir: String::new(),
                src_mode: "dir".to_string(),
                target_root: String::new(),
                has_target: false,
                classify_mode: String::new(),
                items: Vec::new(),
                summary: Default::default(),
                existing_count: 0,
                error: String::new(),
            };
            plan.error = format!("分析失败：{}", e);
            plan
        })
}

/// 归档移动任务登记的守卫：任务结束（含 panic）时清除登记，否则之后的移动都会被拒绝
struct MoveGuard(AppHandle);

impl Drop for MoveGuard {
    fn drop(&mut self) {
        let Some(state) = self.0.try_state::<ClassifyState>() else {
            return;
        };
        if let Ok(mut guard) = state.move_cancel.lock() {
            *guard = None;
            drop(guard);
        }
        drop(state);
    }
}

/// 是否有归档移动任务正在进行
pub fn is_moving(app: &AppHandle) -> bool {
    app.try_state::<ClassifyState>()
        .map(|state| {
            state
                .move_cancel
                .lock()
                .map(|g| g.is_some())
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// 归档移动进行中退出前的确认
pub fn confirm_exit_while_moving() -> bool {
    crate::system::confirm_dialog(
        "正在移动文件",
        "当前正在执行视频归档移动，现在退出会中断移动：正在复制的文件会被清理，已移动的不受影响。\n\n确定要退出 FilmBox 吗？",
    )
}

/// 程序退出时调用：请求停止移动，等正在处理的文件收尾（最多 MOVE_SHUTDOWN_WAIT）
pub fn shutdown_move(app: &AppHandle) {
    let Some(state) = app.try_state::<ClassifyState>() else {
        return;
    };
    let flag = {
        let Ok(guard) = state.move_cancel.lock() else {
            return;
        };
        match guard.as_ref() {
            Some(flag) => flag.clone(),
            None => return,
        }
    };
    flag.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + MOVE_SHUTDOWN_WAIT;
    while Instant::now() < deadline {
        let still_running = state
            .move_cancel
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if !still_running {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tauri::command]
pub async fn cmd_execute(
    app: AppHandle,
    state: State<'_, ClassifyState>,
    req: ExecuteRequest,
) -> Result<ExecuteResult, String> {
    // 同一时刻只允许一个移动任务：两次移动并发会争用同名的目标文件
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.move_cancel.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("已有移动任务正在进行中".into());
        }
        *guard = Some(cancel_flag.clone());
    }
    let _guard = MoveGuard(app.clone());

    tauri::async_runtime::spawn_blocking(move || {
        execute_plan(req, Some(&cancel_flag), |ev| {
            let _ = app.emit("move-progress", ev);
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// 请求取消正在进行的归档移动：正在复制的文件会在一小块之内停下并清理，之后不再处理剩余文件
#[tauri::command]
pub fn cmd_move_cancel(state: State<'_, ClassifyState>) -> bool {
    let Ok(guard) = state.move_cancel.lock() else {
        return false;
    };
    match guard.as_ref() {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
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
    let trimmed = path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_dir() {
        return false;
    }
    crate::system::shell_open(trimmed).ok
}
