mod bitcomet;
mod classify;
mod compress;
mod concat;
mod config;
mod cookie;
mod hotkey;
mod http;
mod local;
mod ltxlib_crypto;
mod parse;
mod rename;
mod single_instance;
mod sources;
mod storage;
mod subprocess;
mod system;
mod updater;

use bitcomet::{
    BitCometBatchItem, BitCometBatchResult, BitCometManager, BitCometSendResult,
    BitCometTestResult,
};
use config::{
    clear_marks, clear_recent, data_dir, get_secret, load_config, load_marks, save_config,
    save_marks, secrets_file, set_secret, AppConfig, MarkEntry, MarkUpdate,
};
use cookie::{extract_for, CookieExtractResult};
use hotkey::{read_clipboard_text, HotkeyManager, HotkeyStatus};
use http::{detect_system_proxy, ProxyInfo, UA};
use local::{es_status, find_existing, EsStatus, FindExistingResult};
use serde::Serialize;
use sources::{test_source, SearchManager, SourceTestResult};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use system::{
    inspect_handlers, reveal_in_folder, send_batch_to_handler, send_to_handler, shell_open,
    BatchSendItem, BatchSendResult, OpResult, SendResult,
};
use updater::{check_update, cleanup_old_exe, current_version, download_and_replace_exe, UpdateCheckResult};

struct SingleInstanceState(Mutex<Option<single_instance::SingleInstanceGuard>>);

/// 更新任务进行中标志：同一时刻只允许一个安装任务
struct UpdateInstallState(AtomicBool);
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

const TRAY_ID: &str = "main-tray";

#[derive(Clone, Serialize)]
struct WakeupPayload {
    source: String,
    clipboard: String,
}

#[derive(Clone, Serialize)]
struct CookieCapturedPayload {
    #[serde(rename = "sourceId")]
    source_id: String,
    preview: String,
    dropped: usize,
    auto: bool,
}

#[derive(Clone, Serialize)]
struct AuthWindowClosedPayload {
    #[serde(rename = "sourceId")]
    source_id: String,
}

#[derive(Serialize)]
struct SetHotkeyResp {
    ok: bool,
    status: HotkeyStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<AppConfig>,
}

fn tray_tooltip(hotkey: &str) -> String {
    let hk = hotkey.trim();
    if hk.is_empty() {
        "FilmBox 影音工具箱（点击显示主窗口）".to_string()
    } else {
        format!("FilmBox 影音工具箱（{} 唤醒）", hk)
    }
}

fn wake_window(app: &AppHandle, source: &str) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
    let cfg = load_config();
    let clipboard = if cfg.auto_clipboard {
        read_clipboard_text().unwrap_or_default()
    } else {
        String::new()
    };
    let _ = app.emit(
        "app-wakeup",
        WakeupPayload {
            source: source.to_string(),
            clipboard,
        },
    );
}

fn toggle_window_from_hotkey(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        let minimized = win.is_minimized().unwrap_or(false);
        let focused = win.is_focused().unwrap_or(false);
        if visible && !minimized && focused {
            let _ = win.hide();
            return;
        }
    }
    wake_window(app, "shortcut");
}

#[derive(Serialize)]
struct SaveConfigResp {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<AppConfig>,
    #[serde(skip_serializing_if = "String::is_empty")]
    reason: String,
}

#[derive(Serialize)]
struct CookieInfoResp {
    path: String,
    set: bool,
    #[serde(rename = "savedAt")]
    saved_at: String,
    preview: String,
}

#[derive(Serialize)]
struct CookieEnvEntry {
    #[serde(rename = "savedAt")]
    saved_at: String,
}

#[derive(Serialize)]
struct EnvStatusResp {
    version: String,
    runtime: String,
    proxy: ProxyInfo,
    everything: EsStatus,
    handlers: HashMap<String, String>,
    routes: HashMap<String, String>,
    #[serde(rename = "thunderCom")]
    thunder_com: bool,
    #[serde(rename = "dataDir")]
    data_dir: String,
    #[serde(rename = "secretsPath")]
    secrets_path: String,
    cookies: HashMap<String, Option<CookieEnvEntry>>,
}

#[tauri::command]
fn get_config() -> AppConfig {
    load_config()
}

#[tauri::command]
fn save_config_cmd(app: AppHandle, cfg: AppConfig) -> SaveConfigResp {
    match save_config(cfg) {
        Ok(norm) => {
            let _ = app.emit("config-updated", &norm);
            SaveConfigResp {
                ok: true,
                config: Some(norm),
                reason: String::new(),
            }
        }
        Err(reason) => SaveConfigResp {
            ok: false,
            config: None,
            reason,
        },
    }
}

#[tauri::command]
fn clear_recent_cmd(app: AppHandle) -> OpResult {
    match clear_recent() {
        Ok(norm) => {
            let _ = app.emit("config-updated", &norm);
            OpResult {
                ok: true,
                reason: String::new(),
            }
        }
        Err(reason) => OpResult { ok: false, reason },
    }
}

#[tauri::command]
fn get_cookie_info(source_id: String) -> CookieInfoResp {
    let secret = get_secret(&source_id);
    let (set, saved_at, preview) = match secret {
        Some(s) => {
            let ex = extract_for(&source_id, &s.value);
            (true, s.saved_at, ex.preview)
        }
        None => (false, String::new(), String::new()),
    };
    CookieInfoResp {
        path: secrets_file().to_string_lossy().into_owned(),
        set,
        saved_at,
        preview,
    }
}

#[tauri::command]
fn preview_cookie(text: String, source_id: String) -> CookieExtractResult {
    let mut ex = extract_for(&source_id, &text);
    ex.cookie.clear();
    ex
}

#[tauri::command]
fn save_cookie_cmd(source_id: String, text: String) -> CookieExtractResult {
    let mut ex = extract_for(&source_id, &text);
    if !ex.ok {
        return ex;
    }
    if let Err(reason) = set_secret(&source_id, &ex.cookie) {
        ex.ok = false;
        ex.reason = reason;
    }
    ex.cookie.clear();
    ex
}

#[tauri::command]
fn clear_cookie_cmd(source_id: String) -> OpResult {
    match set_secret(&source_id, "") {
        Ok(_) => OpResult {
            ok: true,
            reason: String::new(),
        },
        Err(reason) => OpResult { ok: false, reason },
    }
}

#[tauri::command]
async fn start_search_cmd(
    app: AppHandle,
    mgr: State<'_, SearchManager>,
    search_id: String,
    codes: Vec<String>,
    mode: Option<String>,
) -> Result<Vec<String>, String> {
    let m = mode.as_deref().unwrap_or("jav");
    Ok(mgr.start_search(app, search_id, codes, m).await)
}

#[tauri::command]
async fn cancel_search_cmd(
    mgr: State<'_, SearchManager>,
    search_id: String,
) -> Result<(), String> {
    mgr.cancel_search(&search_id).await;
    Ok(())
}

#[tauri::command]
async fn load_more_cmd(
    app: AppHandle,
    mgr: State<'_, SearchManager>,
    search_id: String,
    code: String,
    source_id: String,
) -> Result<bool, String> {
    Ok(mgr.load_more(app, &search_id, &code, &source_id).await)
}

#[tauri::command]
async fn retry_source_cmd(
    app: AppHandle,
    mgr: State<'_, SearchManager>,
    search_id: String,
    code: String,
    source_id: String,
    mode: Option<String>,
) -> Result<bool, String> {
    let m = mode.as_deref().unwrap_or("jav");
    Ok(mgr.retry_source(app, search_id, code, source_id, m).await)
}

#[tauri::command]
async fn test_source_cmd(source_id: String) -> Result<SourceTestResult, String> {
    Ok(test_source(&source_id).await)
}

#[tauri::command]
async fn find_existing_cmd(app: AppHandle, code: String) -> Result<FindExistingResult, String> {
    let res_dir = app.path().resource_dir().ok();
    let min_mb = load_config().local_min_mb;
    Ok(find_existing(&code, res_dir.as_deref(), min_mb).await)
}

#[tauri::command]
async fn send_to_handler_cmd(link: String, name: String) -> Result<SendResult, String> {
    Ok(send_to_handler(&link, &name).await)
}

#[tauri::command]
async fn send_batch_to_handler_cmd(items: Vec<BatchSendItem>) -> Result<BatchSendResult, String> {
    Ok(send_batch_to_handler(items).await)
}

#[tauri::command]
async fn bitcomet_test_cmd(
    mgr: State<'_, std::sync::Arc<BitCometManager>>,
    port: Option<u16>,
) -> Result<BitCometTestResult, String> {
    Ok(mgr.test_connection(port).await)
}

#[tauri::command]
async fn send_to_bitcomet_cmd(
    app: AppHandle,
    mgr: State<'_, std::sync::Arc<BitCometManager>>,
    link: String,
    name: String,
    code: String,
    mode: Option<String>,
) -> Result<BitCometSendResult, String> {
    let m = mode.unwrap_or_else(|| "jav".to_string());
    Ok(mgr.queue_magnet(app, link, name, code, m).await)
}

#[tauri::command]
async fn send_batch_to_bitcomet_cmd(
    app: AppHandle,
    mgr: State<'_, std::sync::Arc<BitCometManager>>,
    items: Vec<BitCometBatchItem>,
    mode: Option<String>,
) -> Result<BitCometBatchResult, String> {
    let m = mode.unwrap_or_else(|| "jav".to_string());
    let mut queued = 0usize;
    let mut skipped_ed2k = 0usize;
    let mut failed = 0usize;
    let mut jobs = Vec::new();
    let mut last_err = String::new();
    for it in items {
        let low = it.link.trim().to_ascii_lowercase();
        if low.starts_with("ed2k://") {
            skipped_ed2k += 1;
            continue;
        }
        let res = mgr
            .queue_magnet(app.clone(), it.link, it.name, it.code, m.clone())
            .await;
        if res.ok {
            queued += 1;
        } else {
            failed += 1;
            if last_err.is_empty() {
                last_err = res.reason.clone();
            }
        }
        jobs.push(res);
    }
    let ok = queued > 0 || (failed == 0 && skipped_ed2k > 0);
    let reason = if ok {
        String::new()
    } else if !last_err.is_empty() {
        last_err
    } else {
        "没有可发送给 BitComet 的磁力链接".to_string()
    };
    Ok(BitCometBatchResult {
        ok,
        queued,
        skipped_ed2k,
        failed,
        jobs,
        reason,
    })
}

#[tauri::command]
fn get_marks_cmd() -> HashMap<String, MarkEntry> {
    load_marks()
}

#[tauri::command]
fn save_marks_cmd(updates: Vec<MarkUpdate>) -> Result<HashMap<String, MarkEntry>, String> {
    save_marks(updates)
}

#[tauri::command]
fn clear_marks_cmd() -> OpResult {
    match clear_marks() {
        Ok(()) => OpResult {
            ok: true,
            reason: String::new(),
        },
        Err(reason) => OpResult { ok: false, reason },
    }
}

#[tauri::command]
fn open_path_cmd(path: String) -> OpResult {
    shell_open(&path)
}

#[tauri::command]
fn reveal_in_folder_cmd(path: String) -> OpResult {
    reveal_in_folder(&path)
}

#[tauri::command]
async fn get_env_status_cmd(app: AppHandle) -> Result<EnvStatusResp, String> {
    let proxy = detect_system_proxy();
    let res_dir = app.path().resource_dir().ok();
    let everything = es_status(res_dir.as_deref()).await;
    let (handlers, routes, thunder_com) = inspect_handlers();
    let mut cookies = HashMap::new();
    for id in ["javbus", "ltxlib", "javdb"] {
        let entry = get_secret(id).map(|s| CookieEnvEntry {
            saved_at: s.saved_at,
        });
        cookies.insert(id.to_string(), entry);
    }
    Ok(EnvStatusResp {
        version: current_version().to_string(),
        runtime: "Tauri 2 (Rust + WebView2)".to_string(),
        proxy,
        everything,
        handlers,
        routes,
        thunder_com,
        data_dir: data_dir().to_string_lossy().into_owned(),
        secrets_path: secrets_file().to_string_lossy().into_owned(),
        cookies,
    })
}

#[tauri::command]
fn get_hotkey_status_cmd(hk: State<'_, HotkeyManager>) -> HotkeyStatus {
    hk.status()
}

#[tauri::command]
fn set_hotkey_cmd(
    app: AppHandle,
    hk: State<'_, HotkeyManager>,
    hotkey: String,
) -> SetHotkeyResp {
    let st = hk.set_hotkey(&hotkey);
    let ok = st.active || hotkey.trim().is_empty();
    if ok {
        let mut cfg = load_config();
        cfg.hotkey = st.hotkey.clone();
        match save_config(cfg) {
            Ok(norm) => {
                let _ = app.emit("config-updated", &norm);
                if let Some(tray) = app.tray_by_id(TRAY_ID) {
                    let _ = tray.set_tooltip(Some(tray_tooltip(&norm.hotkey)));
                }
                SetHotkeyResp {
                    ok: true,
                    status: st,
                    config: Some(norm),
                }
            }
            Err(e) => SetHotkeyResp {
                ok: false,
                status: HotkeyStatus {
                    hotkey: st.hotkey,
                    active: st.active,
                    error: e,
                },
                config: None,
            },
        }
    } else {
        SetHotkeyResp {
            ok: false,
            status: st,
            config: None,
        }
    }
}

#[tauri::command]
fn suspend_hotkey_cmd(hk: State<'_, HotkeyManager>) {
    hk.suspend();
}

#[tauri::command]
fn resume_hotkey_cmd(hk: State<'_, HotkeyManager>) -> HotkeyStatus {
    hk.resume()
}

#[tauri::command]
fn read_clipboard_cmd() -> String {
    read_clipboard_text().unwrap_or_default()
}

/// 有任务进行中时弹出确认；用户在任一个确认框里选了「否」就放弃退出
fn exit_blocked_by_running_task(app: &AppHandle) -> bool {
    (concat::is_active(app) && !concat::confirm_exit_while_running())
        || (compress::is_active(app) && !compress::confirm_exit_while_running())
        || (classify::is_moving(app) && !classify::confirm_exit_while_moving())
}

#[tauri::command]
fn quit_app_cmd(app: AppHandle) {
    if exit_blocked_by_running_task(&app) {
        return;
    }
    concat::shutdown_active(&app);
    compress::shutdown_active(&app);
    classify::shutdown_move(&app);
    app.exit(0);
}

fn auth_window_label(source_id: &str) -> String {
    format!("auth-{}", source_id)
}

fn source_primary_url(source_id: &str) -> Option<(String, String)> {
    let cfg = load_config();
    cfg.sources
        .into_iter()
        .find(|s| s.id == source_id)
        .and_then(|s| {
            let url = s.urls.into_iter().next()?;
            Some((s.name, url))
        })
}

/// 从内置 WebView2 验证窗口读取目标站点 Cookie（含 HttpOnly）
fn read_auth_window_cookie_str(win: &tauri::WebviewWindow, fallback_url: &str) -> Result<(String, String), String> {
    let cur_url = match win.url().ok() {
        Some(u) => u,
        None => url::Url::parse(fallback_url).map_err(|e| format!("来源网址格式无效：{}", e))?,
    };
    let mut pairs: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 同时查当前页 URL 和配置的根域名 URL，防止跳转后漏掉主域 Cookie
    let mut urls_to_query = vec![cur_url.clone()];
    if let Ok(fb) = url::Url::parse(fallback_url) {
        if fb.as_str() != cur_url.as_str() {
            urls_to_query.push(fb);
        }
    }
    for u in urls_to_query {
        if let Ok(list) = win.cookies_for_url(u) {
            for c in list {
                let key = c.name().to_ascii_lowercase();
                if seen.insert(key) {
                    pairs.push(format!("{}={}", c.name(), c.value()));
                }
            }
        }
    }
    Ok((pairs.join("; "), cur_url.to_string()))
}

fn should_auto_capture(source_id: &str, cookie_str: &str, current_url: &str, prev_cookie: &str) -> bool {
    if cookie_str.trim().is_empty() {
        return false;
    }
    let ex = extract_for(source_id, cookie_str);
    if !ex.ok {
        return false;
    }
    if ex.cookie == prev_cookie {
        return false;
    }
    match source_id {
        "ltxlib" => {
            // ltx_pass 只有过完 Cloudflare 验证后才会写入
            true
        }
        "javbus" => {
            // JavBus 只有在通过年龄验证后（出现 age=verified 或 existmag=，且不在 verify 跳转页）才自动捕获
            let low_c = cookie_str.to_ascii_lowercase();
            let low_u = current_url.to_ascii_lowercase();
            let on_verify = low_u.contains("verify") || low_u.contains("driver");
            ex.has_session
                && !on_verify
                && (low_c.contains("age=verified") || low_c.contains("existmag="))
        }
        "javdb" => {
            // JavDB 登录成功后离开 /login 页面，且拿到登录会话 Cookie
            let low_c = cookie_str.to_ascii_lowercase();
            let low_u = current_url.to_ascii_lowercase();
            let on_login = low_u.contains("/login") || low_u.contains("/sign_in");
            ex.has_session
                && !on_login
                && (low_c.contains("remember_user_token=") || low_c.contains("_jdb_session="))
        }
        _ => false,
    }
}

fn validate_auth_window_url(url_str: &str) -> Result<url::Url, String> {
    let u = url::Url::parse(url_str).map_err(|e| format!("来源网址格式无效：{}", e))?;
    if !matches!(u.scheme(), "https" | "http") {
        return Err(format!(
            "出于安全考虑，内置验证窗口仅支持 http/https 网址（当前协议：{}）",
            u.scheme()
        ));
    }
    if u.host_str().map(|h| h.trim().is_empty()).unwrap_or(true) {
        return Err("来源网址缺少有效主机名".to_string());
    }
    Ok(u)
}

#[tauri::command]
async fn open_auth_window_cmd(app: AppHandle, source_id: String) -> Result<OpResult, String> {
    if !matches!(source_id.as_str(), "javbus" | "ltxlib" | "javdb") {
        return Ok(OpResult {
            ok: false,
            reason: "这个来源不需要内置验证".to_string(),
        });
    }
    let Some((src_name, raw_url_str)) = source_primary_url(&source_id) else {
        return Ok(OpResult {
            ok: false,
            reason: "未找到该来源的网址配置".to_string(),
        });
    };
    let url_str = if source_id == "javdb" && !raw_url_str.to_ascii_lowercase().contains("/login") {
        format!("{}/login", raw_url_str.trim_end_matches('/'))
    } else {
        raw_url_str
    };
    let parsed_url = match validate_auth_window_url(&url_str) {
        Ok(u) => u,
        Err(reason) => {
            return Ok(OpResult { ok: false, reason });
        }
    };

    let label = auth_window_label(&source_id);
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(OpResult {
            ok: true,
            reason: String::new(),
        });
    }

    let prev_cookie = get_secret(&source_id).map(|s| s.value).unwrap_or_default();
    let title = format!(
        "{} 内置验证 — 完成验证后将自动抓取 Cookie（也可回主界面点提取）",
        src_name
    );
    let auth_data_dir = data_dir().join("auth-webview");

    let builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(parsed_url))
        .title(&title)
        .inner_size(1040.0, 740.0)
        .center()
        .user_agent(UA)
        .data_directory(auth_data_dir);

    let win = match builder.build() {
        Ok(w) => w,
        Err(e) => {
            return Ok(OpResult {
                ok: false,
                reason: format!("无法打开内置验证窗口：{}", e),
            })
        }
    };

    // 后台轮询：用户完成人机/年龄验证后自动抓取 Cookie 并关闭验证窗口
    let app_clone = app.clone();
    let sid_clone = source_id.clone();
    let label_clone = label.clone();
    let url_clone = url_str.clone();
    tokio::spawn(async move {
        // 先等 2 秒让首屏加载完
        tokio::time::sleep(Duration::from_secs(2)).await;
        for _ in 0..240 {
            let Some(w) = app_clone.get_webview_window(&label_clone) else {
                break;
            };
            if let Ok((cookie_str, cur_url)) = read_auth_window_cookie_str(&w, &url_clone) {
                if should_auto_capture(&sid_clone, &cookie_str, &cur_url, &prev_cookie) {
                    let ex = extract_for(&sid_clone, &cookie_str);
                    if ex.ok && set_secret(&sid_clone, &ex.cookie).is_ok() {
                        let _ = app_clone.emit(
                            "cookie-captured",
                            CookieCapturedPayload {
                                source_id: sid_clone.clone(),
                                preview: ex.preview,
                                dropped: ex.dropped,
                                auto: true,
                            },
                        );
                        let _ = w.close();
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
    });

    let _ = win.set_focus();
    Ok(OpResult {
        ok: true,
        reason: String::new(),
    })
}

#[tauri::command]
fn capture_auth_cookie_cmd(app: AppHandle, source_id: String) -> CookieExtractResult {
    let label = auth_window_label(&source_id);
    let Some(win) = app.get_webview_window(&label) else {
        return CookieExtractResult {
            ok: false,
            cookie: String::new(),
            preview: String::new(),
            dropped: 0,
            has_session: false,
            reason: "内置验证窗口未打开，请先点「内置窗口验证」".to_string(),
        };
    };
    let fallback_url = source_primary_url(&source_id)
        .map(|(_, u)| u)
        .unwrap_or_else(|| "https://www.javbus.com".to_string());
    let cookie_str = match read_auth_window_cookie_str(&win, &fallback_url) {
        Ok((s, _)) => s,
        Err(reason) => {
            return CookieExtractResult {
                ok: false,
                cookie: String::new(),
                preview: String::new(),
                dropped: 0,
                has_session: false,
                reason,
            }
        }
    };
    let mut ex = extract_for(&source_id, &cookie_str);
    if !ex.ok {
        return ex;
    }
    if let Err(reason) = set_secret(&source_id, &ex.cookie) {
        ex.ok = false;
        ex.reason = reason;
        ex.cookie.clear();
        return ex;
    }
    let _ = app.emit(
        "cookie-captured",
        CookieCapturedPayload {
            source_id: source_id.clone(),
            preview: ex.preview.clone(),
            dropped: ex.dropped,
            auto: false,
        },
    );
    let _ = win.close();
    ex.cookie.clear();
    ex
}

#[tauri::command]
fn close_auth_window_cmd(app: AppHandle, source_id: String) -> OpResult {
    let label = auth_window_label(&source_id);
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.close();
    }
    OpResult {
        ok: true,
        reason: String::new(),
    }
}

#[tauri::command]
fn get_app_version_cmd() -> String {
    current_version().to_string()
}

#[tauri::command]
async fn check_update_cmd() -> Result<UpdateCheckResult, String> {
    Ok(check_update().await)
}

#[tauri::command]
async fn install_update_cmd(
    app: AppHandle,
    guard_state: State<'_, SingleInstanceState>,
    hk: State<'_, HotkeyManager>,
    upd_state: State<'_, UpdateInstallState>,
    download_url: String,
    digest: Option<String>,
) -> Result<OpResult, String> {
    // 同一时刻只允许一个更新任务：重复点击会并发下载并互相覆盖 .new / .old
    if upd_state.0.swap(true, Ordering::SeqCst) {
        return Ok(OpResult {
            ok: false,
            reason: "已有更新任务正在进行中".to_string(),
        });
    }

    if exit_blocked_by_running_task(&app) {
        upd_state.0.store(false, Ordering::SeqCst);
        return Ok(OpResult {
            ok: false,
            reason: "已取消更新：后台仍有任务运行".to_string(),
        });
    }

    match download_and_replace_exe(&app, &download_url, digest.as_deref().unwrap_or("")).await {
        Ok(exe_path) => {
            // 重启前先优雅停止正在进行的拼接 / 压缩 / 移动任务，避免遗留孤儿 ffmpeg 进程
            concat::shutdown_active(&app);
            compress::shutdown_active(&app);
            classify::shutdown_move(&app);

            // 释放单实例互斥锁并暂停全局快捷键，确保新进程顺利接管
            if let Ok(mut guard) = guard_state.0.lock() {
                let _ = guard.take();
            }
            hk.suspend();

            let spawn_res = std::process::Command::new(&exe_path).spawn();
            if let Err(e) = spawn_res {
                // 本进程还要继续运行，放开标志以便重试
                upd_state.0.store(false, Ordering::SeqCst);
                return Ok(OpResult {
                    ok: false,
                    reason: format!("已替换程序，但自动重启失败，请手动双击启动：{}", e),
                });
            }

            let app_exit = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                app_exit.exit(0);
            });

            Ok(OpResult {
                ok: true,
                reason: String::new(),
            })
        }
        Err(reason) => {
            upd_state.0.store(false, Ordering::SeqCst);
            Ok(OpResult { ok: false, reason })
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 清理上次热更新残留的 `.old` / `.new`
    cleanup_old_exe();
    // 清理上次异常退出残留的拼接 / 压缩临时目录（须在任何任务开始之前）
    concat::cleanup_stale_temp_dirs();
    compress::cleanup_stale_temp_files();

    // 单实例防多开：已有实例在托盘/后台运行时，直接唤醒它并退出当前新进程
    let Some(instance_guard) = single_instance::try_acquire() else {
        return;
    };

    tauri::Builder::default()
        .manage(SearchManager::default())
        .manage(std::sync::Arc::new(BitCometManager::new()))
        .manage(classify::ClassifyState::default())
        .manage(compress::CompressState::default())
        .manage(concat::ConcatState::default())
        .manage(rename::RenameState::default())
        .setup(move |app| {
            let cfg = load_config();

            // 0. 监听后续重复启动发来的唤醒信号
            let wake_app = app.handle().clone();
            instance_guard.spawn_wake_listener(move || {
                wake_window(&wake_app, "single-instance");
            });
            app.manage(SingleInstanceState(Mutex::new(Some(instance_guard))));
            app.manage(UpdateInstallState(AtomicBool::new(false)));

            // 1. 注册系统托盘
            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let hide_item = MenuItem::with_id(app, "hide", "隐藏到托盘", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &hide_item, &sep, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id(TRAY_ID)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip(tray_tooltip(&cfg.hotkey))
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => wake_window(app, "tray"),
                    "hide" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.hide();
                        }
                    }
                    "quit" => {
                        if exit_blocked_by_running_task(app) {
                            return;
                        }
                        concat::shutdown_active(app);
                        compress::shutdown_active(app);
                        classify::shutdown_move(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        wake_window(tray.app_handle(), "tray");
                    }
                });

            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            tray_builder.build(app)?;

            // 2. 注册全局唤醒快捷键
            let app_handle = app.handle().clone();
            let hk_mgr = HotkeyManager::start(move || {
                toggle_window_from_hotkey(&app_handle);
            });
            if !cfg.hotkey.trim().is_empty() {
                let _ = hk_mgr.set_hotkey(&cfg.hotkey);
            }
            app.manage(hk_mgr);

            Ok(())
        })
        .on_window_event(|window, event| {
            let label = window.label().to_string();
            match event {
                WindowEvent::CloseRequested { api, .. } if label == "main" => {
                    if load_config().close_to_tray {
                        api.prevent_close();
                        let _ = window.hide();
                    } else if exit_blocked_by_running_task(window.app_handle()) {
                        api.prevent_close();
                    }
                }
                WindowEvent::Destroyed if label.starts_with("auth-") => {
                    let sid = label.trim_start_matches("auth-").to_string();
                    let _ = window
                        .app_handle()
                        .emit("auth-window-closed", AuthWindowClosedPayload { source_id: sid });
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config_cmd,
            clear_recent_cmd,
            get_cookie_info,
            preview_cookie,
            save_cookie_cmd,
            clear_cookie_cmd,
            start_search_cmd,
            cancel_search_cmd,
            load_more_cmd,
            retry_source_cmd,
            test_source_cmd,
            find_existing_cmd,
            send_to_handler_cmd,
            send_batch_to_handler_cmd,
            bitcomet_test_cmd,
            send_to_bitcomet_cmd,
            send_batch_to_bitcomet_cmd,
            get_marks_cmd,
            save_marks_cmd,
            clear_marks_cmd,
            open_path_cmd,
            reveal_in_folder_cmd,
            get_env_status_cmd,
            get_hotkey_status_cmd,
            set_hotkey_cmd,
            suspend_hotkey_cmd,
            resume_hotkey_cmd,
            read_clipboard_cmd,
            quit_app_cmd,
            open_auth_window_cmd,
            capture_auth_cookie_cmd,
            close_auth_window_cmd,
            get_app_version_cmd,
            check_update_cmd,
            install_update_cmd,
            classify::cmd_get_config,
            classify::cmd_set_config,
            classify::cmd_is_dir,
            classify::cmd_is_file,
            classify::cmd_pick_folder,
            classify::cmd_pick_files,
            classify::cmd_analyze,
            classify::cmd_execute,
            classify::cmd_move_cancel,
            classify::cmd_mosaic_status,
            classify::cmd_mosaic_cached_map,
            classify::cmd_mosaic_override,
            classify::cmd_mosaic_cancel,
            classify::cmd_mosaic_detect_batch,
            classify::cmd_apply_mosaic_tag,
            classify::cmd_open_folder,
            concat::vc_concat_get_config,
            concat::vc_concat_set_config,
            concat::vc_concat_status,
            concat::vc_concat_list_videos,
            concat::vc_concat_analyze,
            concat::vc_concat_check_compat,
            concat::vc_concat_start,
            concat::vc_concat_cancel,
            concat::vc_concat_get_history,
            concat::vc_concat_delete_history,
            concat::vc_concat_clear_history,
            concat::vc_concat_reveal_file,
            concat::vc_concat_play_file,
            compress::vc_compress_get_config,
            compress::vc_compress_set_config,
            compress::vc_compress_get_presets,
            compress::vc_compress_save_preset,
            compress::vc_compress_delete_preset,
            compress::vc_compress_status,
            compress::vc_compress_pick_ffmpeg,
            compress::vc_compress_scan_paths,
            compress::vc_compress_preview_paths,
            compress::vc_compress_start,
            compress::vc_compress_cancel_item,
            compress::vc_compress_cancel_all,
            compress::vc_compress_get_history,
            compress::vc_compress_delete_history,
            compress::vc_compress_clear_history,
            rename::rename_get_config,
            rename::rename_set_config,
            rename::rename_scan,
            rename::rename_lookup_actors,
            rename::rename_resolve_batch,
            rename::rename_execute,
            rename::rename_cancel,
            rename::rename_actor_db_get,
            rename::rename_actor_db_save_entry,
            rename::rename_actor_db_delete_entry,
            rename::rename_actor_db_import_file,
            rename::rename_actor_db_import_conflicts,
            rename::rename_pick_json_file,
            rename::rename_open_data_dir,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                concat::shutdown_active(app);
                compress::shutdown_active(app);
                classify::shutdown_move(app);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_auth_window_url() {
        assert!(validate_auth_window_url("https://javdb.com/login").is_ok());
        assert!(validate_auth_window_url("http://127.0.0.1:8080/test").is_ok());
        assert!(validate_auth_window_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_auth_window_url("javascript:alert(1)").is_err());
        assert!(validate_auth_window_url("data:text/html,hi").is_err());
        assert!(validate_auth_window_url("not-a-url").is_err());
    }
}
