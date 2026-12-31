use crate::classify::classifier::VIDEO_EXTS;
use crate::config::{load_config, BitCometConfig};
use crate::parse::{link_key, valid_magnet};
use rand::Rng;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

const BC_CLIENT_TYPE: &str = "BitComet WebUI";
const BC_DEVICE_NAME: &str = "FilmBox @ Windows";

fn format_timeout_label(secs: u64) -> String {
    if secs >= 120 && secs % 60 == 0 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{} 秒", secs)
    }
}

fn watch_interval(elapsed: Duration) -> Duration {
    let secs = elapsed.as_secs();
    if secs < 30 {
        Duration::from_secs(2)
    } else if secs < 5 * 60 {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(15)
    }
}

const EXTRA_VIDEO_EXTS: &[&str] = &["ts", "m2ts", "vob", "iso", "3gp", "ogm", "asf"];
const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx", "sup"];
const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "svg", "ico", "tiff", "tif", "heic", "avif", "psd",
    "raw",
];
const ARCHIVE_EXTS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "cab", "lz", "lzma", "tgz", "tbz2",
];
const DOC_EXTS: &[&str] = &[
    "txt", "url", "html", "htm", "mht", "mhtml", "nfo", "torrent", "pdf", "doc", "docx", "xls",
    "xlsx", "ppt", "pptx", "csv", "md", "rtf", "xml", "json", "ini", "lnk", "sfv", "diz", "chm",
];
const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "aac", "ogg", "wav", "wma", "m4a", "opus", "ape", "ac3", "dts",
];
const EXEC_EXTS: &[&str] = &[
    "exe", "msi", "apk", "bat", "cmd", "ps1", "vbs", "js", "scr", "com", "dll", "sys", "dmg",
    "pkg", "deb", "rpm", "appimage",
];

#[derive(Debug, Clone, Serialize)]
pub struct BitCometDirEntry {
    pub path: String,
    pub display: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BitCometTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(rename = "defaultDir", skip_serializing_if = "String::is_empty")]
    pub default_dir: String,
    pub dirs: Vec<BitCometDirEntry>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BitCometSendResult {
    pub ok: bool,
    #[serde(rename = "jobId", skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(rename = "saveFolder", skip_serializing_if = "String::is_empty")]
    pub save_folder: String,
    #[serde(rename = "matchedTag", skip_serializing_if = "String::is_empty")]
    pub matched_tag: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BitCometBatchItem {
    pub link: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub code: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BitCometBatchResult {
    pub ok: bool,
    pub queued: usize,
    #[serde(rename = "skippedEd2k")]
    pub skipped_ed2k: usize,
    pub failed: usize,
    pub jobs: Vec<BitCometSendResult>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BitCometJobEvent {
    #[serde(rename = "jobId")]
    pub job_id: String,
    pub key: String,
    pub code: String,
    pub name: String,
    /// "resolving" | "watching" | "done" | "failed"
    pub status: String,
    #[serde(rename = "selectedCount")]
    pub selected_count: usize,
    #[serde(rename = "totalCount")]
    pub total_count: usize,
    #[serde(rename = "skippedCount")]
    pub skipped_count: usize,
    #[serde(rename = "selectedBytes")]
    pub selected_bytes: u64,
    #[serde(rename = "saveFolder")]
    pub save_folder: String,
    #[serde(rename = "matchedTag")]
    pub matched_tag: String,
    #[serde(rename = "fallbackUsed")]
    pub fallback_used: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileItem {
    pub index: usize,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterDecision {
    pub selected_indexes: Vec<usize>,
    pub excluded_indexes: Vec<usize>,
    pub selection_bitmap: String,
    pub selected_bytes: u64,
    pub fallback_used: bool,
}

struct CachedAuth {
    port: u16,
    device_id: String,
    device_token: String,
}

pub struct BitCometManager {
    client: reqwest::Client,
    auth: Mutex<Option<CachedAuth>>,
    seq: AtomicU64,
}

impl Default for BitCometManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BitCometManager {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            auth: Mutex::new(None),
            seq: AtomicU64::new(1),
        }
    }

    fn base_url(port: u16) -> String {
        format!("http://127.0.0.1:{}", port)
    }

    async fn post_raw(
        &self,
        port: u16,
        path: &str,
        body: &Value,
        bearer: Option<&str>,
    ) -> Result<(u16, Value), String> {
        let url = format!("{}{}", Self::base_url(port), path);
        let payload = serde_json::to_string(body).map_err(|e| format!("序列化请求失败：{}", e))?;
        let mut req = self
            .client
            .post(&url)
            .header("Client-Type", BC_CLIENT_TYPE)
            .header(CONTENT_TYPE, "application/json")
            .body(payload);
        if let Some(tok) = bearer {
            req = req.header(AUTHORIZATION, format!("Bearer {}", tok));
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_connect() {
                format!(
                    "连不上 BitComet WebUI（127.0.0.1:{}），请确认 BitComet 已启动且在「选项 → 远程下载」中开启了网页版远程访问",
                    port
                )
            } else if e.is_timeout() {
                format!("BitComet WebUI（127.0.0.1:{}）响应超时", port)
            } else {
                format!("请求 BitComet WebUI 失败：{}", e)
            }
        })?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("读取 BitComet 响应失败：{}", e))?;
        let json: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("解析 BitComet 响应失败（HTTP {}）：{}", status, e))?;
        Ok((status, json))
    }

    fn err_code(val: &Value) -> &str {
        val.get("error_code").and_then(|v| v.as_str()).unwrap_or("")
    }

    fn err_msg(val: &Value) -> &str {
        val.get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    fn is_ok_val(val: &Value) -> bool {
        let c = Self::err_code(val);
        c.is_empty() || c.eq_ignore_ascii_case("ok")
    }

    async fn login(&self, port: u16) -> Result<String, String> {
        let (_, verify) = self.post_raw(port, "/api/webui/ip_verify", &json!({}), None).await?;
        let bypass = verify
            .get("bypass_eligible")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !bypass {
            let code = Self::err_code(&verify);
            if code.eq_ignore_ascii_case("APP_ACCESS_DISABLED") {
                return Err(
                    "BitComet 尚未开启网页版远程访问，请在「选项 → 远程下载」中勾选启用".into(),
                );
            }
            return Err(
                "BitComet 未开启本机免密认证，请在「选项 → 远程下载」中勾选「localhost客户端免于登录认证」并点确定"
                    .into(),
            );
        }

        let device_id = make_uuid_v4();
        let (_, login_resp) = self
            .post_raw(
                port,
                "/api/webui/login",
                &json!({ "client_id": device_id, "bypass": true }),
                None,
            )
            .await?;
        if !Self::is_ok_val(&login_resp) {
            return Err(format!(
                "BitComet 免密登录失败：{} {}",
                Self::err_code(&login_resp),
                Self::err_msg(&login_resp)
            )
            .trim()
            .to_string());
        }
        let invite_token = login_resp
            .get("invite_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "BitComet 登录未返回 invite_token".to_string())?
            .to_string();

        let (_, tok_resp) = self
            .post_raw(
                port,
                "/api/device_token/get",
                &json!({
                    "invite_token": invite_token,
                    "device_id": device_id,
                    "device_name": BC_DEVICE_NAME,
                    "platform": "webui"
                }),
                Some(&invite_token),
            )
            .await?;
        if !Self::is_ok_val(&tok_resp) {
            return Err(format!(
                "获取 BitComet 访问令牌失败：{} {}",
                Self::err_code(&tok_resp),
                Self::err_msg(&tok_resp)
            )
            .trim()
            .to_string());
        }
        let device_token = tok_resp
            .get("device_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "BitComet 未返回 device_token".to_string())?
            .to_string();

        let mut guard = self.auth.lock().await;
        *guard = Some(CachedAuth {
            port,
            device_id,
            device_token: device_token.clone(),
        });
        Ok(device_token)
    }

    async fn get_token(&self, port: u16) -> Result<String, String> {
        {
            let guard = self.auth.lock().await;
            if let Some(ref c) = *guard {
                if c.port == port && !c.device_id.is_empty() && !c.device_token.is_empty() {
                    return Ok(c.device_token.clone());
                }
            }
        }
        self.login(port).await
    }

    async fn post_authed(&self, port: u16, path: &str, body: Value) -> Result<Value, String> {
        let token = self.get_token(port).await?;
        let (status, val) = self.post_raw(port, path, &body, Some(&token)).await?;
        if status == 401 || Self::err_code(&val).eq_ignore_ascii_case("INVALID_TOKEN") {
            let fresh = self.login(port).await?;
            let (_, val2) = self.post_raw(port, path, &body, Some(&fresh)).await?;
            return Ok(val2);
        }
        Ok(val)
    }

    pub async fn fetch_directories(
        &self,
        port: u16,
    ) -> Result<(String, String, Vec<BitCometDirEntry>), String> {
        let val = self
            .post_authed(port, "/api/config/directories/get", json!({}))
            .await?;
        if !Self::is_ok_val(&val) {
            return Err(format!(
                "读取 BitComet 下载目录失败：{} {}",
                Self::err_code(&val),
                Self::err_msg(&val)
            )
            .trim()
            .to_string());
        }
        let version = val
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let cfg = val.get("directories_config").unwrap_or(&Value::Null);
        let default_dir = cfg
            .get("default_dir")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let dirs = cfg
            .get("dir_list")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let path = item.get("path").and_then(|v| v.as_str())?.trim().to_string();
                        if path.is_empty() {
                            return None;
                        }
                        let display = item
                            .get("display")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| path.clone());
                        let tags = item
                            .get("tag_list")
                            .and_then(|v| v.as_array())
                            .map(|ts| {
                                ts.iter()
                                    .filter_map(|t| t.as_str())
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(BitCometDirEntry {
                            path,
                            display,
                            tags,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok((version, default_dir, dirs))
    }

    pub async fn test_connection(&self, port_override: Option<u16>) -> BitCometTestResult {
        let port = port_override
            .filter(|&p| p > 0)
            .unwrap_or_else(|| load_config().bitcomet.port);
        match self.fetch_directories(port).await {
            Ok((version, default_dir, dirs)) => BitCometTestResult {
                ok: true,
                version,
                default_dir,
                dirs,
                reason: String::new(),
            },
            Err(reason) => BitCometTestResult {
                ok: false,
                version: String::new(),
                default_dir: String::new(),
                dirs: Vec::new(),
                reason,
            },
        }
    }

    pub async fn queue_magnet(
        self: &std::sync::Arc<Self>,
        app: AppHandle,
        link: String,
        name: String,
        code: String,
        mode: String,
    ) -> BitCometSendResult {
        let trimmed = link.trim().to_string();
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("ed2k://") {
            return BitCometSendResult {
                ok: false,
                job_id: String::new(),
                key: String::new(),
                save_folder: String::new(),
                matched_tag: String::new(),
                reason: "BitComet 不支持 ed2k 链接，请点击「迅雷」下载".to_string(),
            };
        }
        if !low.starts_with("magnet:") || !valid_magnet(&trimmed) {
            return BitCometSendResult {
                ok: false,
                job_id: String::new(),
                key: String::new(),
                save_folder: String::new(),
                matched_tag: String::new(),
                reason: "不是有效的磁力链接，没有发送".to_string(),
            };
        }

        let cfg = load_config().bitcomet;
        if !cfg.enabled {
            return BitCometSendResult {
                ok: false,
                job_id: String::new(),
                key: String::new(),
                save_folder: String::new(),
                matched_tag: String::new(),
                reason: "BitComet 下载未启用（到「设置」页开启）".to_string(),
            };
        }

        let (_, default_dir, dirs) = match self.fetch_directories(cfg.port).await {
            Ok(v) => v,
            Err(reason) => {
                return BitCometSendResult {
                    ok: false,
                    job_id: String::new(),
                    key: String::new(),
                    save_folder: String::new(),
                    matched_tag: String::new(),
                    reason,
                };
            }
        };

        let (save_folder, matched_tag) = resolve_save_folder(&cfg, &mode, &default_dir, &dirs);
        let key = link_key(&trimmed).trim_start_matches("btih:").to_string();
        let job_id = format!("bc{}", self.seq.fetch_add(1, Ordering::Relaxed));

        // 立刻将磁力任务加入 BitComet（零预解析等待，马上开始找种）
        let add_res = self
            .post_authed(
                cfg.port,
                "/api/task/bt/add",
                json!({
                    "torrent_url": trimmed,
                    "torrent_file": "",
                    "save_folder": save_folder,
                    "start_later": false
                }),
            )
            .await;

        let task_id = match add_res {
            Ok(val) if Self::is_ok_val(&val) => val.get("task_id").and_then(value_to_id_string),
            Ok(val) => {
                let reason = format!(
                    "添加到 BitComet 失败：{} {}",
                    Self::err_code(&val),
                    Self::err_msg(&val)
                )
                .trim()
                .to_string();
                return BitCometSendResult {
                    ok: false,
                    job_id: String::new(),
                    key: String::new(),
                    save_folder,
                    matched_tag,
                    reason,
                };
            }
            Err(reason) => {
                return BitCometSendResult {
                    ok: false,
                    job_id: String::new(),
                    key: String::new(),
                    save_folder,
                    matched_tag,
                    reason,
                };
            }
        };

        if let Some(task_id) = task_id {
            emit_job(
                &app,
                BitCometJobEvent {
                    job_id: job_id.clone(),
                    key: key.clone(),
                    code: code.clone(),
                    name: name.clone(),
                    status: "watching".to_string(),
                    selected_count: 0,
                    total_count: 0,
                    skipped_count: 0,
                    selected_bytes: 0,
                    save_folder: save_folder.clone(),
                    matched_tag: matched_tag.clone(),
                    fallback_used: false,
                    message: "已加入 BitComet，等待文件列表后自动过滤…".to_string(),
                },
            );

            let mgr = self.clone();
            let app_bg = app.clone();
            let job_id_bg = job_id.clone();
            let key_bg = key.clone();
            let code_bg = code.clone();
            let name_bg = name.clone();
            let folder_bg = save_folder.clone();
            let tag_bg = matched_tag.clone();
            let port = cfg.port;

            tokio::spawn(async move {
                mgr.watch_and_filter(
                    app_bg, job_id_bg, key_bg, code_bg, name_bg, task_id, port, folder_bg, tag_bg,
                )
                .await;
            });
        } else {
            emit_job(
                &app,
                BitCometJobEvent {
                    job_id: job_id.clone(),
                    key: key.clone(),
                    code,
                    name,
                    status: "done".to_string(),
                    selected_count: 0,
                    total_count: 0,
                    skipped_count: 0,
                    selected_bytes: 0,
                    save_folder: save_folder.clone(),
                    matched_tag: matched_tag.clone(),
                    fallback_used: false,
                    message: "已加入 BitComet（未返回任务 ID，未能自动过滤文件）".to_string(),
                },
            );
        }

        BitCometSendResult {
            ok: true,
            job_id,
            key,
            save_folder,
            matched_tag,
            reason: String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn watch_and_filter(
        &self,
        app: AppHandle,
        job_id: String,
        key: String,
        code: String,
        name: String,
        task_id: String,
        port: u16,
        save_folder: String,
        matched_tag: String,
    ) {
        let start = Instant::now();
        let mut timeout_secs = load_config().bitcomet.metadata_timeout_sec.clamp(5, 7200);
        while start.elapsed() < Duration::from_secs(timeout_secs) {
            tokio::time::sleep(watch_interval(start.elapsed())).await;
            timeout_secs = load_config().bitcomet.metadata_timeout_sec.clamp(5, 7200);
            let Ok(val) = self
                .post_authed(port, "/api/task/files/get", json!({ "task_id": task_id }))
                .await
            else {
                continue;
            };
            let ec = Self::err_code(&val).to_ascii_uppercase();
            if ec.contains("NOT_FOUND") || ec.contains("INVALID_TASK") {
                emit_job(
                    &app,
                    BitCometJobEvent {
                        job_id,
                        key,
                        code,
                        name,
                        status: "cancelled".to_string(),
                        selected_count: 0,
                        total_count: 0,
                        skipped_count: 0,
                        selected_bytes: 0,
                        save_folder,
                        matched_tag,
                        fallback_used: false,
                        message: String::new(),
                    },
                );
                return;
            }
            if !Self::is_ok_val(&val) {
                continue;
            }
            let Some(arr) = val.get("files").and_then(|v| v.as_array()) else {
                continue;
            };
            let files = parse_file_list(arr);
            if files.is_empty() {
                continue;
            }
            // 读取最新配置，确保用户修改过阈值/排除项也能立即生效
            let latest_cfg = load_config().bitcomet;
            let decision = filter_torrent_files(&files, &latest_cfg);
            if !decision.excluded_indexes.is_empty() {
                let _ = self
                    .post_authed(
                        port,
                        "/api/task/files/set_priority",
                        json!({
                            "task_id": task_id,
                            "file_indexes": decision.excluded_indexes,
                            "priority": "disabled"
                        }),
                    )
                    .await;
            }
            let sel = decision.selected_indexes.len();
            let total = files.len();
            let skipped = decision.excluded_indexes.len();
            let fallback_note = if decision.fallback_used {
                "（无达标视频，已兜底保留最大文件）"
            } else {
                ""
            };
            emit_job(
                &app,
                BitCometJobEvent {
                    job_id,
                    key,
                    code,
                    name,
                    status: "done".to_string(),
                    selected_count: sel,
                    total_count: total,
                    skipped_count: skipped,
                    selected_bytes: decision.selected_bytes,
                    save_folder,
                    matched_tag,
                    fallback_used: decision.fallback_used,
                    message: format!(
                        "BitComet 自动过滤完成：保留 {}/{} 个文件，屏蔽 {} 个{}",
                        sel, total, skipped, fallback_note
                    ),
                },
            );
            return;
        }

        emit_job(
            &app,
            BitCometJobEvent {
                job_id,
                key,
                code,
                name,
                status: "done".to_string(),
                selected_count: 0,
                total_count: 0,
                skipped_count: 0,
                selected_bytes: 0,
                save_folder,
                matched_tag,
                fallback_used: false,
                message: format!(
                    "已加入 BitComet（{}内未获取到文件列表，请稍后在 BitComet 中查看）",
                    format_timeout_label(timeout_secs)
                ),
            },
        );
    }
}

fn emit_job(app: &AppHandle, payload: BitCometJobEvent) {
    let _ = app.emit("bitcomet-job", payload);
}

fn value_to_id_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    } else if let Some(u) = v.as_u64() {
        return Some(u.to_string());
    }
    None
}

fn parse_file_list(arr: &[Value]) -> Vec<TorrentFileItem> {
    let mut out = Vec::with_capacity(arr.len());
    for (pos, item) in arr.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(pos);
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        out.push(TorrentFileItem { index, name, size });
    }
    out.sort_by_key(|f| f.index);
    out
}

fn make_uuid_v4() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant RFC 4122
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn file_ext(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_video_ext(ext: &str) -> bool {
    VIDEO_EXTS.contains(&ext) || EXTRA_VIDEO_EXTS.contains(&ext)
}

fn is_subtitle_ext(ext: &str) -> bool {
    SUBTITLE_EXTS.contains(&ext)
}

fn file_category(ext: &str) -> &'static str {
    if is_video_ext(ext) {
        "video"
    } else if is_subtitle_ext(ext) {
        "subtitle"
    } else if IMAGE_EXTS.contains(&ext) {
        "images"
    } else if ARCHIVE_EXTS.contains(&ext) {
        "archives"
    } else if DOC_EXTS.contains(&ext) {
        "docs"
    } else if AUDIO_EXTS.contains(&ext) {
        "audio"
    } else if EXEC_EXTS.contains(&ext) {
        "executables"
    } else {
        "other"
    }
}

pub fn resolve_save_folder(
    cfg: &BitCometConfig,
    mode: &str,
    default_dir: &str,
    dirs: &[BitCometDirEntry],
) -> (String, String) {
    match cfg.folder_mode.as_str() {
        "custom" => {
            if !cfg.custom_dir.trim().is_empty() {
                (cfg.custom_dir.trim().to_string(), String::new())
            } else {
                (default_dir.to_string(), String::new())
            }
        }
        "default" => (default_dir.to_string(), String::new()),
        _ => {
            let want = if mode == "fc2" {
                cfg.fc2_tag.trim()
            } else {
                cfg.jav_tag.trim()
            };
            if !want.is_empty() {
                if let Some(hit) = dirs
                    .iter()
                    .find(|d| d.tags.iter().any(|t| t.eq_ignore_ascii_case(want)))
                {
                    let matched = hit
                        .tags
                        .iter()
                        .find(|t| t.eq_ignore_ascii_case(want))
                        .cloned()
                        .unwrap_or_else(|| want.to_string());
                    return (hit.path.clone(), matched);
                }
            }
            (default_dir.to_string(), String::new())
        }
    }
}

pub fn filter_torrent_files(files: &[TorrentFileItem], cfg: &BitCometConfig) -> FilterDecision {
    let min_video_bytes = cfg.min_video_mb.saturating_mul(1024 * 1024);
    let excl_cats: HashSet<String> = cfg
        .exclude_categories
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let excl_exts: HashSet<String> = cfg
        .exclude_exts
        .iter()
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut selected_set: HashSet<usize> = HashSet::new();

    for f in files {
        let ext = file_ext(&f.name);
        if !ext.is_empty() && excl_exts.contains(&ext) {
            continue;
        }
        let cat = file_category(&ext);
        let keep = match cat {
            "video" => f.size >= min_video_bytes,
            "subtitle" => cfg.keep_subtitles,
            other => !excl_cats.contains(other),
        };
        if keep {
            selected_set.insert(f.index);
        }
    }

    // 兜底：若过滤后一个文件都没留下，保留体积最大的视频（没有视频则保留体积最大的文件）
    let mut fallback_used = false;
    if selected_set.is_empty() && !files.is_empty() {
        let best_video = files
            .iter()
            .filter(|f| is_video_ext(&file_ext(&f.name)))
            .max_by_key(|f| f.size);
        let chosen = best_video.or_else(|| files.iter().max_by_key(|f| f.size));
        if let Some(f) = chosen {
            selected_set.insert(f.index);
            fallback_used = true;
        }
    }

    let max_idx = files.iter().map(|f| f.index).max().unwrap_or(0);
    let bitmap_len = files.len().max(if files.is_empty() { 0 } else { max_idx + 1 });
    let mut bitmap = vec![b'0'; bitmap_len];

    let mut selected_indexes = Vec::new();
    let mut excluded_indexes = Vec::new();
    let mut selected_bytes = 0u64;

    for f in files {
        if selected_set.contains(&f.index) {
            selected_indexes.push(f.index);
            selected_bytes = selected_bytes.saturating_add(f.size);
            if f.index < bitmap.len() {
                bitmap[f.index] = b'1';
            }
        } else {
            excluded_indexes.push(f.index);
        }
    }

    FilterDecision {
        selected_indexes,
        excluded_indexes,
        selection_bitmap: String::from_utf8(bitmap).unwrap_or_default(),
        selected_bytes,
        fallback_used,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_bitcomet_config;

    #[test]
    fn test_filter_torrent_files_default_rules() {
        let cfg = default_bitcomet_config();
        let files = vec![
            TorrentFileItem {
                index: 0,
                name: "dir/RLMP-007.mp4".into(),
                size: 3_900_000_000,
            },
            TorrentFileItem {
                index: 1,
                name: "dir/ad_banner.png".into(),
                size: 1_600_000,
            },
            TorrentFileItem {
                index: 2,
                name: "dir/ad_promo.mp4".into(),
                size: 15_700_000,
            },
            TorrentFileItem {
                index: 3,
                name: "dir/RLMP-007.zh.srt".into(),
                size: 48_000,
            },
            TorrentFileItem {
                index: 4,
                name: "dir/pack.zip".into(),
                size: 50_000_000,
            },
            TorrentFileItem {
                index: 5,
                name: "dir/readme.txt".into(),
                size: 256,
            },
            TorrentFileItem {
                index: 6,
                name: "dir/installer.exe".into(),
                size: 2_000_000,
            },
            TorrentFileItem {
                index: 7,
                name: "dir/unknown.xyz".into(),
                size: 500_000,
            },
        ];

        let d = filter_torrent_files(&files, &cfg);
        assert_eq!(d.selected_indexes, vec![0, 3]);
        assert_eq!(d.excluded_indexes, vec![1, 2, 4, 5, 6, 7]);
        assert_eq!(d.selection_bitmap, "10010000");
        assert_eq!(d.selected_bytes, 3_900_048_000);
        assert!(!d.fallback_used);
    }

    #[test]
    fn test_filter_torrent_files_custom_exts_and_no_sub() {
        let mut cfg = default_bitcomet_config();
        cfg.min_video_mb = 500;
        cfg.keep_subtitles = false;
        cfg.exclude_exts = vec!["mkv".into()];
        let files = vec![
            TorrentFileItem {
                index: 0,
                name: "a.mp4".into(),
                size: 300 * 1024 * 1024,
            },
            TorrentFileItem {
                index: 1,
                name: "b.mkv".into(),
                size: 2 * 1024 * 1024 * 1024,
            },
            TorrentFileItem {
                index: 2,
                name: "c.srt".into(),
                size: 20_000,
            },
            TorrentFileItem {
                index: 3,
                name: "d.mp4".into(),
                size: 600 * 1024 * 1024,
            },
        ];
        let d = filter_torrent_files(&files, &cfg);
        assert_eq!(d.selected_indexes, vec![3]);
        assert_eq!(d.selection_bitmap, "0001");
        assert!(!d.fallback_used);
    }

    #[test]
    fn test_filter_torrent_files_fallback_to_largest_video() {
        let mut cfg = default_bitcomet_config();
        cfg.min_video_mb = 1000;
        let files = vec![
            TorrentFileItem {
                index: 0,
                name: "cover.jpg".into(),
                size: 800 * 1024 * 1024,
            },
            TorrentFileItem {
                index: 1,
                name: "clip.mp4".into(),
                size: 80 * 1024 * 1024,
            },
        ];
        let d = filter_torrent_files(&files, &cfg);
        assert_eq!(d.selected_indexes, vec![1]);
        assert_eq!(d.selection_bitmap, "01");
        assert!(d.fallback_used);
    }

    #[test]
    fn test_resolve_save_folder_modes() {
        let dirs = vec![
            BitCometDirEntry {
                path: r"H:\迅雷下载".into(),
                display: r"H:\迅雷下载".into(),
                tags: vec!["AV".into()],
            },
            BitCometDirEntry {
                path: r"G:\迅雷下载".into(),
                display: r"G:\迅雷下载".into(),
                tags: vec!["FC2".into()],
            },
        ];
        let mut cfg = default_bitcomet_config();
        assert_eq!(
            resolve_save_folder(&cfg, "jav", r"D:\Default", &dirs),
            (r"H:\迅雷下载".into(), "AV".into())
        );
        assert_eq!(
            resolve_save_folder(&cfg, "fc2", r"D:\Default", &dirs),
            (r"G:\迅雷下载".into(), "FC2".into())
        );
        cfg.jav_tag = "nonexistent".into();
        assert_eq!(
            resolve_save_folder(&cfg, "jav", r"D:\Default", &dirs),
            (r"D:\Default".into(), String::new())
        );
        cfg.folder_mode = "default".into();
        assert_eq!(
            resolve_save_folder(&cfg, "fc2", r"D:\Default", &dirs),
            (r"D:\Default".into(), String::new())
        );
        cfg.folder_mode = "custom".into();
        cfg.custom_dir = r"E:\Custom".into();
        assert_eq!(
            resolve_save_folder(&cfg, "jav", r"D:\Default", &dirs),
            (r"E:\Custom".into(), String::new())
        );
    }

    #[test]
    fn test_uuid_v4_format() {
        let u = make_uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(u.chars().nth(14), Some('4'));
    }
}
