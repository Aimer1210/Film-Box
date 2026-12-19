use serde::Serialize;
use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_NOREPEAT: u32 = 0x4000;

const WM_HOTKEY: u32 = 0x0312;
const WM_APP_CMD: u32 = 0x8001;
const HOTKEY_ID: i32 = 1;
const CF_UNICODETEXT: u32 = 13;
const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
    fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
    fn PeekMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32, remove: u32) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetLastError() -> u32;
    fn GlobalLock(hmem: *mut c_void) -> *const u16;
    fn GlobalUnlock(hmem: *mut c_void) -> i32;
}

#[derive(Debug, Clone, Serialize)]
pub struct HotkeyStatus {
    pub hotkey: String,
    pub active: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// 解析快捷键字符串（如 "Alt+D"、"Ctrl+Shift+V"、"F9"），返回 (Win32 modifiers, vk, 规范化展示名)
pub fn parse_hotkey(input: &str) -> Result<(u32, u32, String), String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("快捷键不能为空".to_string());
    }
    let mut mods: u32 = 0;
    let mut key_part: Option<(u32, String)> = None;

    for part in raw.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let up = part.to_ascii_uppercase();
        match up.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" | "OPTION" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" | "SUPER" | "META" | "CMD" | "COMMAND" => mods |= MOD_WIN,
            _ => {
                if key_part.is_some() {
                    return Err(format!("只能包含一个主键，无法识别：{}", raw));
                }
                let (vk, canon) = parse_key_token(&up)?;
                key_part = Some((vk, canon));
            }
        }
    }

    let Some((vk, key_name)) = key_part else {
        return Err("请按下带主键的组合（例如 Alt+D 或 Ctrl+Shift+V）".to_string());
    };

    let is_fn_key = (0x70..=0x7B).contains(&vk); // F1..F12
    if mods == 0 && !is_fn_key {
        return Err("普通按键必须搭配 Ctrl / Alt / Shift / Win 使用（F1–F12 可单独使用）".to_string());
    }

    let mut labels = Vec::new();
    if mods & MOD_CONTROL != 0 {
        labels.push("Ctrl");
    }
    if mods & MOD_ALT != 0 {
        labels.push("Alt");
    }
    if mods & MOD_SHIFT != 0 {
        labels.push("Shift");
    }
    if mods & MOD_WIN != 0 {
        labels.push("Win");
    }
    labels.push(&key_name);
    Ok((mods | MOD_NOREPEAT, vk, labels.join("+")))
}

fn parse_key_token(up: &str) -> Result<(u32, String), String> {
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Ok((b as u32, up.to_string()));
        }
    }
    let res = match up {
        "F1" => (0x70, "F1"),
        "F2" => (0x71, "F2"),
        "F3" => (0x72, "F3"),
        "F4" => (0x73, "F4"),
        "F5" => (0x74, "F5"),
        "F6" => (0x75, "F6"),
        "F7" => (0x76, "F7"),
        "F8" => (0x77, "F8"),
        "F9" => (0x78, "F9"),
        "F10" => (0x79, "F10"),
        "F11" => (0x7A, "F11"),
        "F12" => (0x7B, "F12"),
        "SPACE" => (0x20, "Space"),
        "TAB" => (0x09, "Tab"),
        "ENTER" | "RETURN" => (0x0D, "Enter"),
        "BACKSPACE" => (0x08, "Backspace"),
        "DELETE" | "DEL" => (0x2E, "Delete"),
        "INSERT" | "INS" => (0x2D, "Insert"),
        "HOME" => (0x24, "Home"),
        "END" => (0x23, "End"),
        "PAGEUP" | "PGUP" => (0x21, "PageUp"),
        "PAGEDOWN" | "PGDN" => (0x22, "PageDown"),
        "UP" | "ARROWUP" => (0x26, "Up"),
        "DOWN" | "ARROWDOWN" => (0x28, "Down"),
        "LEFT" | "ARROWLEFT" => (0x25, "Left"),
        "RIGHT" | "ARROWRIGHT" => (0x27, "Right"),
        "`" | "BACKQUOTE" => (0xC0, "`"),
        "-" | "MINUS" => (0xBD, "-"),
        "=" | "EQUAL" => (0xBB, "="),
        "[" | "BRACKETLEFT" => (0xDB, "["),
        "]" | "BRACKETRIGHT" => (0xDD, "]"),
        "\\" | "BACKSLASH" => (0xDC, "\\"),
        ";" | "SEMICOLON" => (0xBA, ";"),
        "'" | "QUOTE" => (0xDE, "'"),
        "," | "COMMA" => (0xBC, ","),
        "." | "PERIOD" => (0xBE, "."),
        "/" | "SLASH" => (0xBF, "/"),
        _ => return Err(format!("不支持的按键：{}", up)),
    };
    Ok((res.0, res.1.to_string()))
}

enum HotkeyCmd {
    Set {
        spec: String,
        reply: mpsc::SyncSender<HotkeyStatus>,
    },
    Suspend {
        reply: mpsc::SyncSender<()>,
    },
    Resume {
        reply: mpsc::SyncSender<HotkeyStatus>,
    },
}

pub struct HotkeyManager {
    tid: u32,
    queue: Arc<Mutex<Vec<HotkeyCmd>>>,
    status: Arc<Mutex<HotkeyStatus>>,
}

impl HotkeyManager {
    pub fn start<F>(on_trigger: F) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let queue: Arc<Mutex<Vec<HotkeyCmd>>> = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(Mutex::new(HotkeyStatus {
            hotkey: String::new(),
            active: false,
            error: String::new(),
        }));
        let q_thread = Arc::clone(&queue);
        let st_thread = Arc::clone(&status);
        let (tid_tx, tid_rx) = mpsc::sync_channel::<u32>(1);

        thread::spawn(move || unsafe {
            let mut msg = Msg::default();
            // 强制创建线程消息队列后再发回 tid，确保 PostThreadMessageW 立即可用
            PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, 0);
            let tid = GetCurrentThreadId();
            let _ = tid_tx.send(tid);

            let mut registered = false;
            let mut saved_spec = String::new();

            let apply = |spec: &str, registered: &mut bool| -> HotkeyStatus {
                if *registered {
                    UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
                    *registered = false;
                }
                let trimmed = spec.trim();
                if trimmed.is_empty() {
                    return HotkeyStatus {
                        hotkey: String::new(),
                        active: false,
                        error: String::new(),
                    };
                }
                match parse_hotkey(trimmed) {
                    Ok((mods, vk, canon)) => {
                        let ok = RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID, mods, vk) != 0;
                        if ok {
                            *registered = true;
                            HotkeyStatus {
                                hotkey: canon,
                                active: true,
                                error: String::new(),
                            }
                        } else {
                            let code = GetLastError();
                            let err = if code == ERROR_HOTKEY_ALREADY_REGISTERED {
                                format!("{} 已被其他程序占用，请换一个快捷键组合", canon)
                            } else {
                                format!("注册 {} 失败（系统错误码 {}）", canon, code)
                            };
                            HotkeyStatus {
                                hotkey: canon,
                                active: false,
                                error: err,
                            }
                        }
                    }
                    Err(e) => HotkeyStatus {
                        hotkey: trimmed.to_string(),
                        active: false,
                        error: e,
                    },
                }
            };

            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_HOTKEY && msg.wparam == HOTKEY_ID as usize {
                    on_trigger();
                } else if msg.message == WM_APP_CMD {
                    let cmds: Vec<HotkeyCmd> = {
                        let mut g = q_thread.lock().unwrap();
                        std::mem::take(&mut *g)
                    };
                    for cmd in cmds {
                        match cmd {
                            HotkeyCmd::Set { spec, reply } => {
                                let st = apply(&spec, &mut registered);
                                if st.active || spec.trim().is_empty() {
                                    saved_spec = st.hotkey.clone();
                                } else {
                                    // 新键注册失败时，尝试恢复旧键以免用户失去唤醒入口
                                    if !saved_spec.is_empty() {
                                        let _ = apply(&saved_spec, &mut registered);
                                    }
                                }
                                let final_stored = if st.active || spec.trim().is_empty() {
                                    st.clone()
                                } else if registered {
                                    HotkeyStatus {
                                        hotkey: saved_spec.clone(),
                                        active: true,
                                        error: String::new(),
                                    }
                                } else {
                                    st.clone()
                                };
                                *st_thread.lock().unwrap() = final_stored;
                                let _ = reply.send(st);
                            }
                            HotkeyCmd::Suspend { reply } => {
                                if registered {
                                    UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
                                    registered = false;
                                }
                                let _ = reply.send(());
                            }
                            HotkeyCmd::Resume { reply } => {
                                let st = apply(&saved_spec, &mut registered);
                                *st_thread.lock().unwrap() = st.clone();
                                let _ = reply.send(st);
                            }
                        }
                    }
                }
            }
            if registered {
                UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
            }
        });

        let tid = tid_rx.recv().unwrap_or(0);
        Self { tid, queue, status }
    }

    pub fn set_hotkey(&self, spec: &str) -> HotkeyStatus {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut g = self.queue.lock().unwrap();
            g.push(HotkeyCmd::Set {
                spec: spec.to_string(),
                reply: tx,
            });
        }
        unsafe {
            PostThreadMessageW(self.tid, WM_APP_CMD, 0, 0);
        }
        rx.recv().unwrap_or_else(|_| HotkeyStatus {
            hotkey: spec.to_string(),
            active: false,
            error: "快捷键服务无响应".to_string(),
        })
    }

    pub fn suspend(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut g = self.queue.lock().unwrap();
            g.push(HotkeyCmd::Suspend { reply: tx });
        }
        unsafe {
            PostThreadMessageW(self.tid, WM_APP_CMD, 0, 0);
        }
        let _ = rx.recv();
    }

    pub fn resume(&self) -> HotkeyStatus {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut g = self.queue.lock().unwrap();
            g.push(HotkeyCmd::Resume { reply: tx });
        }
        unsafe {
            PostThreadMessageW(self.tid, WM_APP_CMD, 0, 0);
        }
        rx.recv().unwrap_or_else(|_| self.status())
    }

    pub fn status(&self) -> HotkeyStatus {
        self.status.lock().unwrap().clone()
    }
}

/// 通过 Win32 API 读取系统剪贴板文本（即使窗口在后台/隐藏状态也可可靠读取）
pub fn read_clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let result = if !handle.is_null() {
            let ptr = GlobalLock(handle);
            if !ptr.is_null() {
                let mut len = 0usize;
                // 限制最多读取 4096 个 UTF-16 码元，避免剪贴板里放了几十 MB 文本时卡顿
                while len < 4096 && *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                GlobalUnlock(handle);
                Some(text)
            } else {
                None
            }
        } else {
            None
        };
        CloseClipboard();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey() {
        let (m, vk, name) = parse_hotkey("alt + d").unwrap();
        assert_eq!(m, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(vk, b'D' as u32);
        assert_eq!(name, "Alt+D");

        let (m2, vk2, name2) = parse_hotkey("shift+ctrl+Space").unwrap();
        assert_eq!(m2, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(vk2, 0x20);
        assert_eq!(name2, "Ctrl+Shift+Space");

        let (m3, vk3, name3) = parse_hotkey("F9").unwrap();
        assert_eq!(m3, MOD_NOREPEAT);
        assert_eq!(vk3, 0x78);
        assert_eq!(name3, "F9");

        assert!(parse_hotkey("D").is_err());
        assert!(parse_hotkey("Ctrl+Alt").is_err());
    }
}
