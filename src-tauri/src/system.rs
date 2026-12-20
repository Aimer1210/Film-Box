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
use std::time::Duration;
use tokio::process::Command as TokioCommand;
use winreg::enums::HKEY_CLASSES_ROOT;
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
const DETACHED_PROCESS: u32 = 0x0000_0008;
pub const HANDLER_SCHEMES: &[&str] = &["magnet", "ed2k", "thunder"];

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
    let re = Regex::new(r#""([^"]*)"|(\S+)"#).unwrap();
    re.captures_iter(s)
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
        let re = Regex::new(r"(?i)^.*?\.exe(?:\s|$)").unwrap();
        let m = re.find(s)?;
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
    let re = Regex::new(r"(?i)thunder.*\.exe$").unwrap();
    re.is_match(base)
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
    let native = path_str.replace('/', "\\");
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

fn spawn_detached(exe: &str, args: &[String]) -> Result<(), String> {
    StdCommand::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动失败：{}", e))
}

async fn run_thunder_com(link: &str, name: &str) -> Result<(), String> {
    let script = concat!(
        "$ErrorActionPreference = 'Stop'; ",
        "$a = New-Object -ComObject ThunderAgent.Agent64; ",
        "[void]$a.AddTask($env:VDL_URL, $env:VDL_NAME, '', '', '', 0, 0, 8); ",
        "[void]$a.CommitTasks()"
    );
    let re_bad = Regex::new(r#"[\\/:*?"<>|\r\n]+"#).unwrap();
    let safe_name: String = re_bad
        .replace_all(name, " ")
        .trim()
        .chars()
        .take(120)
        .collect();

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
    let out = match tokio::time::timeout(Duration::from_secs(20), child.wait_with_output()).await {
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
    let l = link.trim();
    let re_scheme = Regex::new(r"(?i)^([a-z][a-z0-9+.-]*):").unwrap();
    let Some(cap) = re_scheme.captures(l) else {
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
            "com" => match run_thunder_com(l, name).await {
                Ok(()) => {
                    return SendResult {
                        ok: true,
                        via: "com".to_string(),
                        reason: String::new(),
                    }
                }
                Err(e) => tried.push(format!("迅雷 COM 接口不可用：{}", e)),
            },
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
    let re_bad = Regex::new(r#"[\\/:*?"<>|\r\n]+"#).unwrap();
    let payload: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            let safe_name: String = re_bad
                .replace_all(&it.name, " ")
                .trim()
                .chars()
                .take(120)
                .collect();
            serde_json::json!({ "url": it.link.trim(), "name": safe_name })
        })
        .collect();
    let json = serde_json::to_string(&payload).map_err(|e| format!("序列化失败：{}", e))?;
    let script = concat!(
        "$ErrorActionPreference = 'Stop'; ",
        "$items = $env:VDL_BATCH_JSON | ConvertFrom-Json; ",
        "$a = New-Object -ComObject ThunderAgent.Agent64; ",
        "foreach ($it in $items) { [void]$a.AddTask([string]$it.url, [string]$it.name, '', '', '', 0, 0, 8) }; ",
        "[void]$a.CommitTasks()"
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

/// 批量发送多条磁力 / ed2k 链接到迅雷：优先走迅雷 COM 一次性 AddTask + CommitTasks（只弹一次新建任务窗）；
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

    if let Ok(()) = run_thunder_com_batch(&valid).await {
        return BatchSendResult {
            ok: true,
            sent: valid.len(),
            failed: 0,
            via: "com".to_string(),
            reason: String::new(),
        };
    }

    // COM 失败时回退逐条发送（走 send_to_handler 的安全路线）
    let mut sent = 0;
    let mut failed = 0;
    let mut last_err = String::new();
    for (idx, it) in valid.iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(260)).await;
        }
        let r = send_to_handler(&it.link, &it.name).await;
        if r.ok {
            sent += 1;
        } else {
            failed += 1;
            last_err = r.reason;
        }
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
}
