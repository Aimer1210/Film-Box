use crate::classify::classifier::VIDEO_EXTS;
use crate::parse::{valid_ed2k, valid_magnet};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::sync::{LazyLock, OnceLock};

static RE_SPLIT_ARGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]*)"|(\S+)"#).unwrap());
static RE_HANDLER_EXE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^.*?\.exe(?:\s|$)").unwrap());
static RE_THUNDER_EXE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)thunder.*\.exe$").unwrap());
static RE_BAD_FILENAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\\/:*?"<>|\r\n]+"#).unwrap());
static RE_LINK_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9+.-]*):").unwrap());
use std::time::Duration;
use tokio::process::Command as TokioCommand;
use winreg::enums::{HKEY_CLASSES_ROOT, HKEY_LOCAL_MACHINE};
use winreg::RegKey;

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: *mut std::ffi::c_void,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const SYNCHRONIZE: u32 = 0x0010_0000;
pub const HANDLER_SCHEMES: &[&str] = &["magnet", "ed2k", "thunder"];

static THUNDER_SEND_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn thunder_send_lock() -> &'static tokio::sync::Mutex<()> {
    THUNDER_SEND_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Debug, Clone)]
pub struct ParsedHandler {
    pub exe: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SendResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub via: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BatchSendItem {
    pub link: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchSendResult {
    pub ok: bool,
    pub sent: usize,
    pub failed: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub via: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

fn split_args(s: &str) -> Vec<String> {
    RE_SPLIT_ARGS
        .captures_iter(s)
        .map(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        })
        .collect()
}

pub fn parse_handler_command(cmd_line: &str) -> Option<ParsedHandler> {
    let s = cmd_line.trim();
    if s.is_empty() {
        return None;
    }
    let (exe, rest) = if let Some(after_q) = s.strip_prefix('"') {
        let end = after_q.find('"')?;
        (after_q[..end].to_string(), &after_q[end + 1..])
    } else {
        let m = RE_HANDLER_EXE.find(s)?;
        (m.as_str().trim().to_string(), &s[m.end()..])
    };
    Some(ParsedHandler {
        exe,
        args: split_args(rest),
    })
}

pub fn handler_is_thunder(h: Option<&ParsedHandler>) -> bool {
    let Some(h) = h else { return false };
    let base = Path::new(&h.exe)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    RE_THUNDER_EXE.is_match(base)
}

pub fn send_routes(h: Option<&ParsedHandler>) -> Vec<&'static str> {
    if handler_is_thunder(h) {
        vec!["protocol", "com", "open"]
    } else {
        vec!["com"]
    }
}

fn query_protocol_handler(scheme: &str) -> Option<String> {
    let hkcr = RegKey::predef(HKEY_CLASSES_ROOT);
    let sub = format!("{}\\shell\\open\\command", scheme);
    let key = hkcr.open_subkey(&sub).ok()?;
    key.get_value::<String, _>("").ok()
}

pub fn thunder_com_registered() -> bool {
    let hkcr = RegKey::predef(HKEY_CLASSES_ROOT);
    hkcr.open_subkey("ThunderAgent.Agent64").is_ok()
}

pub fn inspect_handlers() -> (HashMap<String, String>, HashMap<String, String>, bool) {
    let mut handlers = HashMap::new();
    let mut routes = HashMap::new();
    for &scheme in HANDLER_SCHEMES {
        let parsed = query_protocol_handler(scheme).and_then(|c| parse_handler_command(&c));
        let exe_name = parsed
            .as_ref()
            .and_then(|h| Path::new(&h.exe).file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let first_route = send_routes(parsed.as_ref())[0].to_string();
        handlers.insert(scheme.to_string(), exe_name);
        routes.insert(scheme.to_string(), first_route);
    }
    (handlers, routes, thunder_com_registered())
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// 允许交给系统打开的链接协议（下载协议由系统注册的下载器接管）
const OPEN_SCHEMES: &[&str] = &["http", "https", "magnet", "ed2k", "thunder"];

/// 校验要交给系统打开的目标。只放行三类：文件夹、视频文件、上面列出的链接协议；
/// 其它本地文件（可执行文件、脚本、快捷方式等）一律拒绝，
/// 避免页面内容被注入后借「打开」功能运行任意程序
fn check_open_target(target: &str) -> Result<(), String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("没有指定要打开的内容".into());
    }
    if let Ok(u) = url::Url::parse(t) {
        if OPEN_SCHEMES.contains(&u.scheme()) {
            return Ok(());
        }
    }
    let p = Path::new(t);
    if !p.exists() {
        return Err("文件或文件夹不存在".into());
    }
    if p.is_dir() {
        return Ok(());
    }
    let is_video = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    if is_video {
        Ok(())
    } else {
        Err(format!(
            "出于安全考虑不直接打开此类型的文件（只支持文件夹、视频文件和下载链接）：{}",
            t
        ))
    }
}

pub fn shell_open(target: &str) -> OpResult {
    if let Err(reason) = check_open_target(target) {
        return OpResult { ok: false, reason };
    }
    let verb = to_wide("open");
    let file = to_wide(target);
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    if res > 32 {
        OpResult {
            ok: true,
            reason: String::new(),
        }
    } else {
        OpResult {
            ok: false,
            reason: format!("系统打开失败（错误码 {}）", res),
        }
    }
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(
        hwnd: *mut core::ffi::c_void,
        lp_text: *const u16,
        lp_caption: *const u16,
        u_type: u32,
    ) -> i32;
    fn FindWindowW(
        lp_class_name: *const u16,
        lp_window_name: *const u16,
    ) -> *mut core::ffi::c_void;
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenMutexW(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        lp_name: *const u16,
    ) -> *mut core::ffi::c_void;
    fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
}

/// 系统确认框：默认焦点在「否」防误触，置顶以兼容从托盘菜单触发。返回是否点了「是」
pub fn confirm_dialog(title: &str, body: &str) -> bool {
    let caption = to_wide(title);
    let text = to_wide(body);
    // MB_YESNO(0x04) | MB_ICONWARNING(0x30) | MB_DEFBUTTON2(0x100) | MB_SETFOREGROUND(0x10000) | MB_TOPMOST(0x40000)
    let flags = 0x0000_0004 | 0x0000_0030 | 0x0000_0100 | 0x0001_0000 | 0x0004_0000;
    let ret = unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), flags) };
    ret == 6 // IDYES
}

pub fn reveal_in_folder(path_str: &str) -> OpResult {
    let trimmed = path_str.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('-')
        || trimmed.contains("::{")
        || trimmed.contains('\r')
        || trimmed.contains('\n')
    {
        return OpResult {
            ok: false,
            reason: "路径格式无效".to_string(),
        };
    }
    let native = trimmed.replace('/', "\\");
    if !Path::new(&native).exists() {
        return OpResult {
            ok: false,
            reason: "目标文件或文件夹不存在".to_string(),
        };
    }
    match StdCommand::new("explorer.exe")
        .arg(format!("/select,{}", native))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(_) => OpResult {
            ok: true,
            reason: String::new(),
        },
        Err(e) => OpResult {
            ok: false,
            reason: format!("定位失败：{}", e),
        },
    }
}

fn window_exists(class: Option<&str>, title: Option<&str>) -> bool {
    let class_w = class.map(to_wide);
    let title_w = title.map(to_wide);
    let class_ptr = class_w
        .as_ref()
        .map_or(std::ptr::null(), |v| v.as_ptr());
    let title_ptr = title_w
        .as_ref()
        .map_or(std::ptr::null(), |v| v.as_ptr());
    !unsafe { FindWindowW(class_ptr, title_ptr) }.is_null()
}

fn mutex_exists(name: &str) -> bool {
    let name_w = to_wide(name);
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, name_w.as_ptr()) };
    if handle.is_null() {
        false
    } else {
        unsafe { CloseHandle(handle) };
        true
    }
}

fn thunder_quitting() -> bool {
    mutex_exists("thunder7_mutex_quit")
}

fn thunder_starting_or_running() -> bool {
    mutex_exists(r"Global\thunder5_app_mutex")
        || mutex_exists("thunder11_{BB2440CE-7F94-4C79-A173-26D3E6F35A6F}")
        || mutex_exists("thunderstart_app_mutex")
        || mutex_exists("thunder6_app_mutex")
}

fn thunder_ipc_ready(is_xllite: bool) -> bool {
    let bho_ready = window_exists(Some("thunder_backwnd"), None)
        || window_exists(None, Some("thunder_backwnd"))
        || window_exists(Some("TfrmCmdCenter"), None)
        || window_exists(Some("MiniXL_Thunder_backwnd"), None);
    if !bho_ready {
        return false;
    }
    if is_xllite {
        window_exists(
            Some("thundernode_backwnd{D8C27659-F475-42CB-AA7D-13C6D3E05E98}"),
            None,
        ) || window_exists(None, Some("ThunderNodeBKWindow"))
    } else {
        true
    }
}

fn find_thunder_exe() -> Option<String> {
    for &scheme in HANDLER_SCHEMES {
        if let Some(h) = query_protocol_handler(scheme).and_then(|c| parse_handler_command(&c)) {
            if handler_is_thunder(Some(&h)) && Path::new(&h.exe).is_file() {
                return Some(h.exe);
            }
        }
    }
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    for sub in [
        r"SOFTWARE\Thunder Network\ThunderOem\thunder_backwnd",
        r"SOFTWARE\WOW6432Node\Thunder Network\ThunderOem\thunder_backwnd",
    ] {
        if let Ok(key) = hklm.open_subkey(sub) {
            if let Ok(p) = key.get_value::<String, _>("path") {
                let trimmed = p.trim();
                if !trimmed.is_empty() && Path::new(trimmed).is_file() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn is_xllite_thunder(exe: &str) -> bool {
    Path::new(exe)
        .parent()
        .map(|d| d.join("xllite.exe").is_file())
        .unwrap_or(false)
}

fn spawn_detached(exe: &str, args: &[String]) -> Result<(), String> {
    let mut cmd = StdCommand::new(exe);
    if let Some(dir) = Path::new(exe).parent() {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动失败：{}", e))
}

/// 等待迅雷退出收尾完成，并在需要时先以无任务参数冷启动迅雷，
/// 直到其 BHO / Electron IPC 窗口就绪后再注入任务，避免旧版 COM 强拉启动导致闪退。
async fn ensure_thunder_ready(launch_if_stopped: bool) {
    for _ in 0..15 {
        if !thunder_quitting() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let thunder_exe = find_thunder_exe();
    let is_xllite = thunder_exe
        .as_deref()
        .map(is_xllite_thunder)
        .unwrap_or(false);

    if thunder_ipc_ready(is_xllite) {
        return;
    }

    if !thunder_starting_or_running() {
        if !launch_if_stopped {
            return;
        }
        let Some(ref exe) = thunder_exe else {
            return;
        };
        let _ = spawn_detached(exe, &[]);
    }

    let mut bho_ticks = 0u32;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if thunder_ipc_ready(is_xllite) {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            return;
        }
        if thunder_ipc_ready(false) {
            bho_ticks += 1;
            // 前向兼容：若未来新版迅雷改名了 ThunderNodeBKWindow，bho 窗口持续就绪 5s 后也放行
            if is_xllite && bho_ticks >= 20 {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                return;
            }
        } else {
            bho_ticks = 0;
        }
    }
}

fn sanitize_thunder_filename(link: &str, name: &str) -> String {
    if link.trim().to_ascii_lowercase().starts_with("magnet:") {
        return String::new();
    }
    RE_BAD_FILENAME
        .replace_all(name, " ")
        .trim()
        .chars()
        .take(120)
        .collect()
}

async fn run_thunder_com(link: &str, name: &str) -> Result<(), String> {
    let script = concat!(
        "$ErrorActionPreference = 'Stop'; ",
        "$a = New-Object -ComObject ThunderAgent.Agent64; ",
        "try { ",
        "[void]$a.AddTask($env:VDL_URL, $env:VDL_NAME, '', '', '', -1, 0, -1); ",
        "$rc = 0; ",
        "try { $rc = $a.CommitTasks2(1) } catch { $rc = $a.CommitTasks() }; ",
        "if ($rc -eq 0) { throw '迅雷 COM CommitTasks 返回 0（未接受任务）' }; ",
        "Start-Sleep -Milliseconds 1500 ",
        "} catch { ",
        "try { [void]$a.CancelTasks() } catch {}; ",
        "throw ",
        "} finally { ",
        "try { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($a) } catch {} ",
        "}"
    );
    let safe_name = sanitize_thunder_filename(link, name);

    let mut cmd = TokioCommand::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .env("VDL_URL", link)
    .env("VDL_NAME", safe_name)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    // 超时后 future 被丢弃时顺带结束进程，避免留下孤儿 powershell.exe
    .kill_on_drop(true)
    .creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 powershell.exe：{}", e))?;
    let out = match tokio::time::timeout(Duration::from_secs(25), child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("调用迅雷 COM 失败：{}", e)),
        Err(_) => return Err("powershell.exe 没有响应".to_string()),
    };
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        let detail = crate::local::decode_es_output(&out.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let short: String = detail.chars().take(180).collect();
        return Err(if short.is_empty() {
            format!("powershell.exe 退出码 {}", code)
        } else {
            format!("powershell.exe 退出码 {}：{}", code, short)
        });
    }
    Ok(())
}

pub async fn send_to_handler(link: &str, name: &str) -> SendResult {
    let _guard = thunder_send_lock().lock().await;
    send_to_handler_inner(link, name, false).await
}

async fn send_to_handler_inner(link: &str, name: &str, prewarmed: bool) -> SendResult {
    let l = link.trim();
    let Some(cap) = RE_LINK_SCHEME.captures(l) else {
        return SendResult {
            ok: false,
            via: String::new(),
            reason: "不支持的链接类型（只支持 magnet / ed2k）".to_string(),
        };
    };
    let scheme = cap[1].to_ascii_lowercase();
    if !HANDLER_SCHEMES.contains(&scheme.as_str()) {
        return SendResult {
            ok: false,
            via: String::new(),
            reason: "不支持的链接类型（只支持 magnet / ed2k）".to_string(),
        };
    }
    if scheme == "magnet" && !valid_magnet(l) {
        return SendResult {
            ok: false,
            via: String::new(),
            reason: "磁力链接不完整（特征码不是有效的 40 位哈希），没有发送".to_string(),
        };
    }
    if scheme == "ed2k" && !valid_ed2k(l) {
        return SendResult {
            ok: false,
            via: String::new(),
            reason: "ed2k 链接不完整，没有发送".to_string(),
        };
    }

    let parsed = query_protocol_handler(&scheme)
        .and_then(|c| parse_handler_command(&c))
        .map(|mut h| {
            h.args = h
                .args
                .into_iter()
                .map(|a| a.replace("%1", l).replace("%L", l))
                .collect();
            h
        });
    let routes = send_routes(parsed.as_ref());
    let mut tried = Vec::new();
    for route in routes {
        match route {
            "protocol" => {
                if let Some(ref h) = parsed {
                    if handler_is_thunder(Some(h)) {
                        if !prewarmed {
                            ensure_thunder_ready(false).await;
                        }
                        match spawn_detached(&h.exe, &h.args) {
                            Ok(()) => {
                                return SendResult {
                                    ok: true,
                                    via: "protocol".to_string(),
                                    reason: String::new(),
                                }
                            }
                            Err(e) => tried.push(format!("协议处理程序启动失败：{}", e)),
                        }
                    }
                }
            }
            "com" => {
                if !prewarmed {
                    ensure_thunder_ready(true).await;
                }
                match run_thunder_com(l, name).await {
                    Ok(()) => {
                        return SendResult {
                            ok: true,
                            via: "com".to_string(),
                            reason: String::new(),
                        }
                    }
                    Err(e) => tried.push(format!("迅雷 COM 接口不可用：{}", e)),
                }
            }
            "open" => {
                let r = shell_open(l);
                if r.ok {
                    return SendResult {
                        ok: true,
                        via: "open".to_string(),
                        reason: String::new(),
                    };
                }
                tried.push(format!("打开外部链接失败：{}", r.reason));
            }
            _ => {}
        }
    }
    let other = match parsed.as_ref() {
        Some(h) if !handler_is_thunder(Some(h)) => {
            let base = Path::new(&h.exe)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?");
            format!(
                "；系统给 {}: 协议注册的处理程序是 {}（不是迅雷），没有把链接交给它",
                scheme, base
            )
        }
        _ => String::new(),
    };
    SendResult {
        ok: false,
        via: String::new(),
        reason: format!("{}。可以打开迅雷再试，或者点「复制」", tried.join("；") + &other),
    }
}

async fn run_thunder_com_batch(items: &[BatchSendItem]) -> Result<(), String> {
    let payload: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            let safe_name = sanitize_thunder_filename(&it.link, &it.name);
            serde_json::json!({ "url": it.link.trim(), "name": safe_name })
        })
        .collect();
    let json = serde_json::to_string(&payload).map_err(|e| format!("序列化失败：{}", e))?;
    let script = concat!(
        "$ErrorActionPreference = 'Stop'; ",
        "$items = $env:VDL_BATCH_JSON | ConvertFrom-Json; ",
        "$a = New-Object -ComObject ThunderAgent.Agent64; ",
        "try { ",
        "foreach ($it in $items) { [void]$a.AddTask([string]$it.url, [string]$it.name, '', '', '', -1, 0, -1) }; ",
        "$rc = 0; ",
        "try { $rc = $a.CommitTasks2(1) } catch { $rc = $a.CommitTasks() }; ",
        "if ($rc -eq 0) { throw '迅雷 COM CommitTasks 返回 0（未接受任务）' }; ",
        "Start-Sleep -Milliseconds 1500 ",
        "} catch { ",
        "try { [void]$a.CancelTasks() } catch {}; ",
        "throw ",
        "} finally { ",
        "try { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($a) } catch {} ",
        "}"
    );
    let mut cmd = TokioCommand::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .env("VDL_BATCH_JSON", json)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    // 超时后 future 被丢弃时顺带结束进程，避免留下孤儿 powershell.exe
    .kill_on_drop(true)
    .creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 powershell.exe：{}", e))?;
    let out = match tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("调用迅雷 COM 失败：{}", e)),
        Err(_) => return Err("powershell.exe 没有响应".to_string()),
    };
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        let detail = crate::local::decode_es_output(&out.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let short: String = detail.chars().take(180).collect();
        return Err(if short.is_empty() {
            format!("powershell.exe 退出码 {}", code)
        } else {
            format!("powershell.exe 退出码 {}：{}", code, short)
        });
    }
    Ok(())
}

/// 批量发送多条磁力 / ed2k 链接到迅雷：优先走迅雷 COM 一次性 AddTask + CommitTasks2（只弹一次新建任务窗）；
/// COM 不可用时再逐条走迅雷协议通道（绝不交给 115 等非迅雷处理程序）。
pub async fn send_batch_to_handler(items: Vec<BatchSendItem>) -> BatchSendResult {
    let valid: Vec<BatchSendItem> = items
        .into_iter()
        .filter(|it| {
            let l = it.link.trim();
            valid_magnet(l) || valid_ed2k(l)
        })
        .collect();
    if valid.is_empty() {
        return BatchSendResult {
            ok: false,
            sent: 0,
            failed: 0,
            via: String::new(),
            reason: "没有可发送的有效磁力或 ed2k 链接".to_string(),
        };
    }

    let _guard = thunder_send_lock().lock().await;
    ensure_thunder_ready(true).await;

    let com_err = match run_thunder_com_batch(&valid).await {
        Ok(()) => {
            return BatchSendResult {
                ok: true,
                sent: valid.len(),
                failed: 0,
                via: "com".to_string(),
                reason: String::new(),
            };
        }
        Err(e) => e,
    };

    // COM 失败时回退逐条发送（走 send_to_handler_inner 避免重复加锁死锁）
    let mut sent = 0;
    let mut failed = 0;
    let mut last_err = String::new();
    for (idx, it) in valid.iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
        let r = send_to_handler_inner(&it.link, &it.name, true).await;
        if r.ok {
            sent += 1;
        } else {
            failed += 1;
            last_err = r.reason;
        }
    }
    if sent == 0 && last_err.is_empty() {
        last_err = com_err;
    }
    BatchSendResult {
        ok: sent > 0 && failed == 0,
        sent,
        failed,
        via: if sent > 0 { "protocol".to_string() } else { String::new() },
        reason: last_err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_handler_and_routes() {
        let h = parse_handler_command(r#""D:\SoftWare\Thunder\Thunder.exe" "%1" -StartType:magnet"#).unwrap();
        assert_eq!(h.exe, r"D:\SoftWare\Thunder\Thunder.exe");
        assert_eq!(h.args, vec!["%1", "-StartType:magnet"]);
        assert!(handler_is_thunder(Some(&h)));
        assert_eq!(send_routes(Some(&h)), vec!["protocol", "com", "open"]);

        let other = parse_handler_command(r#""D:\115\Life115.exe" "%1""#).unwrap();
        assert!(!handler_is_thunder(Some(&other)));
        assert_eq!(send_routes(Some(&other)), vec!["com"]);
    }

    #[test]
    fn test_sanitize_thunder_filename() {
        assert_eq!(
            sanitize_thunder_filename(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                "foo/bar:baz.mp4"
            ),
            ""
        );
        assert_eq!(
            sanitize_thunder_filename(
                "ed2k://|file|test.mp4|123|0123456789abcdef0123456789abcdef|/",
                "  a/b\\c:d*e?f\"g<h>i|j\r\nk  "
            ),
            "a b c d e f g h i j k"
        );
        let long_name = "x".repeat(150);
        let out = sanitize_thunder_filename(
            "ed2k://|file|test.mp4|123|0123456789abcdef0123456789abcdef|/",
            &long_name,
        );
        assert_eq!(out.chars().count(), 120);
    }
}
