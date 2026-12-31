use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const DATA_DIR_NAME: &str = "videodl-tauri";
const CONFIG_FILE: &str = "config.json";
const SECRETS_FILE: &str = "secrets.json";
const MARKS_FILE: &str = "marks.json";
const RECENT_MAX: usize = 20;
const MARKS_MAX: usize = 500;
const CUSTOM_FILTERS_MAX: usize = 20;
const DPAPI_PREFIX: &str = "dpapi:";
const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

static CONFIG_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_data_descr: *const u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut core::ffi::c_void,
        p_prompt_struct: *mut core::ffi::c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        ppsz_data_descr: *mut *mut u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut core::ffi::c_void,
        p_prompt_struct: *mut core::ffi::c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    if hex.len() % 2 != 0 {
        return Err("密文长度无效".to_string());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let val = |c: u8| -> Result<u8, String> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err("密文包含非法十六进制字符".to_string()),
        }
    };
    for pair in bytes.chunks_exact(2) {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Ok(out)
}

fn dpapi_encrypt(plain: &str) -> Result<String, String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let mut input = plain.as_bytes().to_vec();
    let in_blob = DataBlob {
        cb_data: u32::try_from(input.len()).map_err(|_| "Cookie 过长".to_string())?,
        pb_data: input.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return Err("DPAPI 加密失败".to_string());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
    let encoded = format!("{}{}", DPAPI_PREFIX, hex_encode(slice));
    unsafe {
        LocalFree(out_blob.pb_data.cast());
    }
    Ok(encoded)
}

fn dpapi_decrypt(stored: &str) -> Result<String, String> {
    let Some(hex) = stored.strip_prefix(DPAPI_PREFIX) else {
        return Ok(stored.to_string());
    };
    let mut cipher = hex_decode(hex)?;
    let in_blob = DataBlob {
        cb_data: u32::try_from(cipher.len()).map_err(|_| "密文长度超限".to_string())?,
        pb_data: cipher.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return Err("DPAPI 解密失败".to_string());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
    let plain = String::from_utf8(slice.to_vec()).map_err(|_| "解密结果非有效 UTF-8".to_string());
    unsafe {
        LocalFree(out_blob.pb_data.cast());
    }
    plain
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub urls: Vec<String>,
    pub limit: usize,
    pub sort: String,
    /// "jav" | "fc2" | "both"
    #[serde(default)]
    pub scope: String,
}

impl SourceConfig {
    pub fn supports_mode(&self, mode: &str) -> bool {
        let sc = if self.scope.is_empty() {
            default_source_scope(&self.id)
        } else {
            self.scope.as_str()
        };
        sc == "both" || sc == mode
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentItem {
    pub code: String,
    pub time: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFilter {
    pub id: String,
    pub label: String,
    /// "include" | "exclude" | "size"
    pub mode: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(rename = "minGb", skip_serializing_if = "Option::is_none", default)]
    pub min_gb: Option<f64>,
    #[serde(rename = "maxGb", skip_serializing_if = "Option::is_none", default)]
    pub max_gb: Option<f64>,
}

fn default_skip_local() -> bool {
    false
}

fn default_close_to_tray() -> bool {
    true
}

fn default_auto_clipboard() -> bool {
    true
}

fn default_hotkey() -> String {
    "Alt+D".to_string()
}

fn default_local_min_mb() -> u64 {
    50
}

fn default_view_mode() -> String {
    "grouped".to_string()
}

fn default_search_mode() -> String {
    "jav".to_string()
}

fn default_bc_enabled() -> bool {
    true
}

fn default_bc_port() -> u16 {
    21151
}

fn default_bc_folder_mode() -> String {
    "auto_tag".to_string()
}

fn default_bc_jav_tag() -> String {
    "AV".to_string()
}

fn default_bc_fc2_tag() -> String {
    "FC2".to_string()
}

fn default_bc_min_video_mb() -> u64 {
    100
}

fn default_bc_keep_subtitles() -> bool {
    true
}

fn default_bc_exclude_categories() -> Vec<String> {
    vec![
        "images".to_string(),
        "archives".to_string(),
        "docs".to_string(),
        "executables".to_string(),
        "other".to_string(),
    ]
}

fn default_bc_metadata_timeout_sec() -> u64 {
    300
}

pub const BC_EXCLUDE_CATEGORIES: &[&str] = &[
    "images",
    "archives",
    "docs",
    "audio",
    "executables",
    "other",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BitCometConfig {
    #[serde(default = "default_bc_enabled")]
    pub enabled: bool,
    #[serde(default = "default_bc_port")]
    pub port: u16,
    /// "auto_tag" | "default" | "custom"
    #[serde(rename = "folderMode", default = "default_bc_folder_mode")]
    pub folder_mode: String,
    #[serde(rename = "javTag", default = "default_bc_jav_tag")]
    pub jav_tag: String,
    #[serde(rename = "fc2Tag", default = "default_bc_fc2_tag")]
    pub fc2_tag: String,
    #[serde(rename = "customDir", default)]
    pub custom_dir: String,
    #[serde(rename = "minVideoMb", default = "default_bc_min_video_mb")]
    pub min_video_mb: u64,
    #[serde(rename = "keepSubtitles", default = "default_bc_keep_subtitles")]
    pub keep_subtitles: bool,
    #[serde(rename = "excludeCategories", default = "default_bc_exclude_categories")]
    pub exclude_categories: Vec<String>,
    #[serde(rename = "excludeExts", default)]
    pub exclude_exts: Vec<String>,
    #[serde(
        rename = "metadataTimeoutSec",
        default = "default_bc_metadata_timeout_sec"
    )]
    pub metadata_timeout_sec: u64,
}

pub fn default_bitcomet_config() -> BitCometConfig {
    BitCometConfig {
        enabled: default_bc_enabled(),
        port: default_bc_port(),
        folder_mode: default_bc_folder_mode(),
        jav_tag: default_bc_jav_tag(),
        fc2_tag: default_bc_fc2_tag(),
        custom_dir: String::new(),
        min_video_mb: default_bc_min_video_mb(),
        keep_subtitles: default_bc_keep_subtitles(),
        exclude_categories: default_bc_exclude_categories(),
        exclude_exts: Vec::new(),
        metadata_timeout_sec: default_bc_metadata_timeout_sec(),
    }
}

fn normalize_bitcomet_config(bc: BitCometConfig) -> BitCometConfig {
    let port = if bc.port == 0 {
        default_bc_port()
    } else {
        bc.port
    };
    let folder_mode = match bc.folder_mode.trim() {
        "default" => "default".to_string(),
        "custom" => "custom".to_string(),
        _ => "auto_tag".to_string(),
    };
    let mut exclude_categories = Vec::new();
    for c in bc.exclude_categories {
        let low = c.trim().to_ascii_lowercase();
        if BC_EXCLUDE_CATEGORIES.contains(&low.as_str())
            && !exclude_categories.iter().any(|x| x == &low)
        {
            exclude_categories.push(low);
        }
    }
    let mut exclude_exts = Vec::new();
    for raw in bc.exclude_exts {
        for part in raw.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；')) {
            let ext = part.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty()
                && ext.len() <= 16
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && !exclude_exts.iter().any(|x| x == &ext)
            {
                exclude_exts.push(ext);
                if exclude_exts.len() >= 40 {
                    break;
                }
            }
        }
        if exclude_exts.len() >= 40 {
            break;
        }
    }
    BitCometConfig {
        enabled: bc.enabled,
        port,
        folder_mode,
        jav_tag: bc.jav_tag.trim().to_string(),
        fc2_tag: bc.fc2_tag.trim().to_string(),
        custom_dir: bc.custom_dir.trim().to_string(),
        min_video_mb: bc.min_video_mb.min(102_400),
        keep_subtitles: bc.keep_subtitles,
        exclude_categories,
        exclude_exts,
        metadata_timeout_sec: bc.metadata_timeout_sec.clamp(5, 7200),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    pub sources: Vec<SourceConfig>,
    pub recent: Vec<RecentItem>,
    #[serde(rename = "skipLocal", default = "default_skip_local")]
    pub skip_local: bool,
    #[serde(rename = "customFilters", default)]
    pub custom_filters: Vec<CustomFilter>,
    #[serde(rename = "closeToTray", default = "default_close_to_tray")]
    pub close_to_tray: bool,
    #[serde(rename = "autoClipboard", default = "default_auto_clipboard")]
    pub auto_clipboard: bool,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    #[serde(rename = "localMinMb", default = "default_local_min_mb")]
    pub local_min_mb: u64,
    #[serde(rename = "viewMode", default = "default_view_mode")]
    pub view_mode: String,
    #[serde(rename = "searchMode", default = "default_search_mode")]
    pub search_mode: String,
    #[serde(default = "default_bitcomet_config")]
    pub bitcomet: BitCometConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MarkEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copied: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MarkUpdate {
    pub key: String,
    pub sent: Option<i64>,
    pub copied: Option<i64>,
    pub code: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretEntry {
    pub value: String,
    #[serde(rename = "savedAt")]
    pub saved_at: String,
}

pub fn builtin_sources() -> Vec<(&'static str, &'static str, Vec<&'static str>)> {
    vec![
        ("cilisousuo", "cilisousuo", vec!["https://cilisousuo.cc"]),
        ("javbus", "JavBus", vec!["https://www.javbus.com"]),
        ("ltxlib", "ltxlib", vec!["https://ltxlib.dpdns.org"]),
        ("javdb", "JavDB", vec!["https://javdb.com"]),
        ("missav", "MissAV", vec!["https://missav.ai/dm597/cn/fc2"]),
    ]
}

pub fn default_source_scope(id: &str) -> &'static str {
    match id {
        "cilisousuo" => "both",
        "javdb" | "missav" => "fc2",
        _ => "jav",
    }
}

fn normalize_scope(raw: &str, dflt: &str) -> String {
    match raw.trim() {
        "jav" => "jav".to_string(),
        "fc2" => "fc2".to_string(),
        "both" => "both".to_string(),
        _ => dflt.to_string(),
    }
}

pub fn source_sorts(_id: &str) -> &'static [&'static str] {
    &["tags", "site", "size"]
}

pub fn default_config() -> AppConfig {
    AppConfig {
        version: 3,
        sources: builtin_sources()
            .into_iter()
            .map(|(id, name, urls)| SourceConfig {
                id: id.to_string(),
                name: name.to_string(),
                enabled: true,
                urls: urls.into_iter().map(|u| u.to_string()).collect(),
                limit: 5,
                sort: "tags".to_string(),
                scope: default_source_scope(id).to_string(),
            })
            .collect(),
        recent: Vec::new(),
        skip_local: false,
        custom_filters: Vec::new(),
        close_to_tray: true,
        auto_clipboard: true,
        hotkey: default_hotkey(),
        local_min_mb: default_local_min_mb(),
        view_mode: default_view_mode(),
        search_mode: default_search_mode(),
        bitcomet: default_bitcomet_config(),
    }
}

fn normalize_custom_filters(items: Vec<CustomFilter>) -> Vec<CustomFilter> {
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for (idx, f) in items.into_iter().enumerate() {
        let mode = match f.mode.as_str() {
            "exclude" => "exclude".to_string(),
            "size" => "size".to_string(),
            _ => "include".to_string(),
        };
        let keywords: Vec<String> = f
            .keywords
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .take(12)
            .collect();
        let mut min_gb = f.min_gb.filter(|v| v.is_finite() && *v >= 0.0);
        let mut max_gb = f.max_gb.filter(|v| v.is_finite() && *v >= 0.0);
        if let (Some(lo), Some(hi)) = (min_gb, max_gb) {
            if lo > hi {
                min_gb = Some(hi);
                max_gb = Some(lo);
            }
        }
        if mode == "size" {
            if min_gb.is_none() && max_gb.is_none() {
                continue;
            }
        } else if keywords.is_empty() {
            continue;
        }
        let mut id = f.id.trim().to_string();
        if id.is_empty() {
            id = format!("cf_{}", idx + 1);
        }
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        let label = f.label.trim().chars().take(24).collect::<String>();
        let label = if label.is_empty() {
            if mode == "size" {
                match (min_gb, max_gb) {
                    (Some(lo), Some(hi)) => format!("{}–{}GB", lo, hi),
                    (Some(lo), None) => format!("≥{}GB", lo),
                    (None, Some(hi)) => format!("≤{}GB", hi),
                    _ => "体积".to_string(),
                }
            } else if mode == "exclude" {
                format!("排:{}", keywords[0])
            } else {
                keywords[0].clone()
            }
        } else {
            label
        };
        let is_size = mode == "size";
        out.push(CustomFilter {
            id,
            label,
            mode,
            keywords: if is_size { Vec::new() } else { keywords },
            min_gb: if is_size { min_gb } else { None },
            max_gb: if is_size { max_gb } else { None },
        });
        if out.len() >= CUSTOM_FILTERS_MAX {
            break;
        }
    }
    out
}

fn normalize_urls(urls: &[String], dflt: &[String]) -> Vec<String> {
    let mut list: Vec<String> = urls
        .iter()
        .flat_map(|s| s.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；')))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        list = dflt.to_vec();
    }
    list.truncate(8);
    list
}

pub fn normalize_config(saved: Option<AppConfig>) -> AppConfig {
    let base = default_config();
    let Some(saved) = saved else {
        return base;
    };
    let from_v1 = saved.version == 1;
    let allow_deleted = saved.version >= 3;
    let mut out_sources = Vec::new();
    for b in &base.sources {
        let found = saved.sources.iter().find(|x| x.id == b.id);
        let sorts = source_sorts(&b.id);
        let Some(s) = (match found {
            Some(x) => {
                let raw_sort = if from_v1 && x.sort == "site" {
                    "tags"
                } else {
                    x.sort.as_str()
                };
                let sort = if sorts.contains(&raw_sort) {
                    raw_sort.to_string()
                } else {
                    "tags".to_string()
                };
                let name = x.name.trim();
                Some(SourceConfig {
                    id: b.id.clone(),
                    name: if name.is_empty() {
                        b.name.clone()
                    } else {
                        name.to_string()
                    },
                    enabled: x.enabled,
                    urls: normalize_urls(&x.urls, &b.urls),
                    limit: x.limit.clamp(1, 50),
                    sort,
                    scope: normalize_scope(&x.scope, &b.scope),
                })
            }
            // cilisousuo 永远不可删除；旧版 (v1/v2) 升级时自动补齐新增内置源
            None if b.id == "cilisousuo" || !allow_deleted => Some(b.clone()),
            None => None,
        }) else {
            continue;
        };
        out_sources.push(s);
    }
    let recent: Vec<RecentItem> = saved
        .recent
        .into_iter()
        .filter(|r| !r.code.trim().is_empty())
        .take(RECENT_MAX)
        .collect();
    AppConfig {
        version: 3,
        sources: out_sources,
        recent,
        skip_local: saved.skip_local,
        custom_filters: normalize_custom_filters(saved.custom_filters),
        close_to_tray: saved.close_to_tray,
        auto_clipboard: saved.auto_clipboard,
        hotkey: saved.hotkey.trim().to_string(),
        local_min_mb: saved.local_min_mb.min(102_400),
        view_mode: if saved.view_mode == "merged" {
            "merged".to_string()
        } else {
            "grouped".to_string()
        },
        search_mode: if saved.search_mode == "fc2" {
            "fc2".to_string()
        } else {
            "jav".to_string()
        },
        bitcomet: normalize_bitcomet_config(saved.bitcomet),
    }
}

pub fn data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join(DATA_DIR_NAME);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join(DATA_DIR_NAME);
        }
    }
    std::env::temp_dir().join(DATA_DIR_NAME)
}

pub fn config_file() -> PathBuf {
    data_dir().join(CONFIG_FILE)
}

pub fn secrets_file() -> PathBuf {
    data_dir().join(SECRETS_FILE)
}

pub fn marks_file() -> PathBuf {
    data_dir().join(MARKS_FILE)
}

pub fn load_marks() -> HashMap<String, MarkEntry> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_marks_unlocked()
}

fn load_marks_unlocked() -> HashMap<String, MarkEntry> {
    fs::read_to_string(marks_file())
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, MarkEntry>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_marks(updates: Vec<MarkUpdate>) -> Result<HashMap<String, MarkEntry>, String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load_marks_unlocked();
    for u in updates {
        let k = u.key.trim().to_ascii_lowercase();
        if k.is_empty() {
            continue;
        }
        let entry = map.entry(k).or_default();
        if let Some(t) = u.sent {
            entry.sent = Some(t);
        }
        if let Some(t) = u.copied {
            entry.copied = Some(t);
        }
        if let Some(c) = u.code.filter(|s| !s.is_empty()) {
            entry.code = Some(c);
        }
        if let Some(n) = u.name.filter(|s| !s.is_empty()) {
            entry.name = Some(n);
        }
    }
    if map.len() > MARKS_MAX {
        let mut items: Vec<(String, MarkEntry)> = map.into_iter().collect();
        items.sort_by(|a, b| {
            let ta = a.1.sent.unwrap_or(0).max(a.1.copied.unwrap_or(0));
            let tb = b.1.sent.unwrap_or(0).max(b.1.copied.unwrap_or(0));
            tb.cmp(&ta)
        });
        items.truncate(MARKS_MAX);
        map = items.into_iter().collect();
    }
    crate::storage::write_json_atomic(&marks_file(), &map)?;
    Ok(map)
}

pub fn clear_marks() -> Result<(), String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = marks_file();
    if file.exists() {
        fs::remove_file(&file).map_err(|e| format!("清空失败：{}", e))?;
    }
    Ok(())
}

fn load_config_unlocked() -> AppConfig {
    let path = config_file();
    let parsed = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<AppConfig>(&s).ok());
    normalize_config(parsed)
}

fn save_config_unlocked(cfg: AppConfig) -> Result<AppConfig, String> {
    let norm = normalize_config(Some(cfg));
    crate::storage::write_json_atomic(&config_file(), &norm)?;
    Ok(norm)
}

pub fn load_config() -> AppConfig {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_config_unlocked()
}

pub fn save_config(cfg: AppConfig) -> Result<AppConfig, String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save_config_unlocked(cfg)
}

pub fn push_recent(codes: &[String]) -> Option<AppConfig> {
    let list: Vec<String> = codes
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        return None;
    }
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = load_config_unlocked();
    let now = Utc::now().timestamp_millis();
    cfg.recent.retain(|r| !list.contains(&r.code));
    for c in list.into_iter().rev() {
        cfg.recent.insert(0, RecentItem { code: c, time: now });
    }
    cfg.recent.truncate(RECENT_MAX);
    save_config_unlocked(cfg).ok()
}

pub fn clear_recent() -> Result<AppConfig, String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = load_config_unlocked();
    cfg.recent.clear();
    save_config_unlocked(cfg)
}

fn read_secrets_unlocked_at(path: &Path) -> HashMap<String, SecretEntry> {
    let raw_map = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, SecretEntry>>(&s).ok())
        .unwrap_or_default();
    if raw_map.is_empty() {
        return raw_map;
    }
    let mut plain_map = HashMap::with_capacity(raw_map.len());
    let mut needs_migrate = false;
    for (k, entry) in raw_map {
        if entry.value.trim().is_empty() {
            continue;
        }
        if entry.value.starts_with(DPAPI_PREFIX) {
            if let Ok(decrypted) = dpapi_decrypt(&entry.value) {
                plain_map.insert(
                    k,
                    SecretEntry {
                        value: decrypted,
                        saved_at: entry.saved_at,
                    },
                );
            }
        } else {
            needs_migrate = true;
            plain_map.insert(k, entry);
        }
    }
    if needs_migrate {
        let mut encrypted_map = HashMap::with_capacity(plain_map.len());
        let mut all_ok = true;
        for (k, entry) in &plain_map {
            match dpapi_encrypt(&entry.value) {
                Ok(enc) => {
                    encrypted_map.insert(
                        k.clone(),
                        SecretEntry {
                            value: enc,
                            saved_at: entry.saved_at.clone(),
                        },
                    );
                }
                Err(_) => {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok {
            let _ = crate::storage::write_json_atomic(path, &encrypted_map);
        }
    }
    plain_map
}

fn read_secrets_at(path: &Path) -> HashMap<String, SecretEntry> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read_secrets_unlocked_at(path)
}

fn set_secret_at(path: &Path, name: &str, value: &str) -> Result<(), String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read_secrets_unlocked_at(path);
    if value.trim().is_empty() {
        all.remove(name);
    } else {
        all.insert(
            name.to_string(),
            SecretEntry {
                value: value.to_string(),
                saved_at: Utc::now().to_rfc3339(),
            },
        );
    }
    let mut encrypted = HashMap::with_capacity(all.len());
    for (k, entry) in all {
        encrypted.insert(
            k,
            SecretEntry {
                value: dpapi_encrypt(&entry.value)?,
                saved_at: entry.saved_at,
            },
        );
    }
    crate::storage::write_json_atomic(path, &encrypted)
}

pub fn read_secrets() -> HashMap<String, SecretEntry> {
    read_secrets_at(&secrets_file())
}

pub fn get_secret(name: &str) -> Option<SecretEntry> {
    let all = read_secrets();
    all.get(name)
        .filter(|e| !e.value.trim().is_empty())
        .cloned()
}

pub fn set_secret(name: &str, value: &str) -> Result<PathBuf, String> {
    let file = secrets_file();
    set_secret_at(&file, name, value)?;
    Ok(file)
}

pub fn source_cookie(source_id: &str) -> String {
    get_secret(source_id).map(|s| s.value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_and_v1_migration() {
        let d = default_config();
        assert_eq!(d.version, 3);
        assert_eq!(d.sources.len(), 5);
        assert_eq!(d.search_mode, "jav");
        assert!(d.sources.iter().all(|s| s.sort == "tags" && s.limit == 5 && s.enabled));

        let v1 = AppConfig {
            version: 1,
            sources: vec![
                SourceConfig {
                    id: "cilisousuo".into(),
                    name: "cilisousuo".into(),
                    enabled: true,
                    urls: vec![],
                    limit: 999,
                    sort: "site".into(),
                    scope: String::new(),
                },
                SourceConfig {
                    id: "javbus".into(),
                    name: "JavBus".into(),
                    enabled: false,
                    urls: vec!["https://a.test, https://b.test".into()],
                    limit: 0,
                    sort: "size".into(),
                    scope: "both".into(),
                },
            ],
            recent: vec![],
            skip_local: true,
            custom_filters: vec![
                CustomFilter {
                    id: "f1".into(),
                    label: "".into(),
                    mode: "exclude".into(),
                    keywords: vec!["合集".into(), "  ".into()],
                    min_gb: None,
                    max_gb: None,
                },
                CustomFilter {
                    id: "f2".into(),
                    label: "适中体积".into(),
                    mode: "size".into(),
                    keywords: vec![],
                    min_gb: Some(10.0),
                    max_gb: Some(2.0),
                },
                CustomFilter {
                    id: "bad".into(),
                    label: "空规则".into(),
                    mode: "include".into(),
                    keywords: vec![],
                    min_gb: None,
                    max_gb: None,
                },
            ],
            close_to_tray: false,
            auto_clipboard: true,
            hotkey: " Ctrl+Alt+V ".into(),
            local_min_mb: 120,
            view_mode: "merged".into(),
            search_mode: "fc2".into(),
            bitcomet: BitCometConfig {
                enabled: true,
                port: 0,
                folder_mode: "invalid".into(),
                jav_tag: " AV ".into(),
                fc2_tag: " FC2 ".into(),
                custom_dir: " D:\\Downloads ".into(),
                min_video_mb: 999_999,
                keep_subtitles: false,
                exclude_categories: vec!["images".into(), "bogus".into(), "IMAGES".into()],
                exclude_exts: vec![".NFO, mht; .pdf".into(), "pdf".into()],
                metadata_timeout_sec: 1,
            },
        };
        let norm = normalize_config(Some(v1));
        assert!(norm.skip_local);
        assert!(!norm.close_to_tray);
        assert!(norm.auto_clipboard);
        assert_eq!(norm.hotkey, "Ctrl+Alt+V");
        assert_eq!(norm.local_min_mb, 120);
        assert_eq!(norm.view_mode, "merged");
        assert_eq!(norm.search_mode, "fc2");
        assert_eq!(norm.bitcomet.port, 21151);
        assert_eq!(norm.bitcomet.folder_mode, "auto_tag");
        assert_eq!(norm.bitcomet.jav_tag, "AV");
        assert_eq!(norm.bitcomet.fc2_tag, "FC2");
        assert_eq!(norm.bitcomet.custom_dir, "D:\\Downloads");
        assert_eq!(norm.bitcomet.min_video_mb, 102_400);
        assert!(!norm.bitcomet.keep_subtitles);
        assert_eq!(norm.bitcomet.exclude_categories, vec!["images"]);
        assert_eq!(norm.bitcomet.exclude_exts, vec!["nfo", "mht", "pdf"]);
        assert_eq!(norm.bitcomet.metadata_timeout_sec, 5);
        assert_eq!(norm.sources.len(), 5);
        assert_eq!(norm.sources[0].scope, "both");
        assert_eq!(norm.sources[1].scope, "both");
        assert!(norm.sources[1].supports_mode("jav"));
        assert!(norm.sources[1].supports_mode("fc2"));
        assert_eq!(norm.sources[3].scope, "fc2");
        assert!(norm.sources[3].supports_mode("fc2"));
        assert!(!norm.sources[3].supports_mode("jav"));
        assert_eq!(norm.custom_filters.len(), 2);
        assert_eq!(norm.custom_filters[0].label, "排:合集");
        assert_eq!(norm.custom_filters[0].keywords, vec!["合集"]);
        assert_eq!(norm.custom_filters[1].min_gb, Some(2.0));
        assert_eq!(norm.custom_filters[1].max_gb, Some(10.0));
        assert_eq!(norm.version, 3);
        assert_eq!(norm.sources[0].sort, "tags");
        assert_eq!(norm.sources[0].limit, 50);
        assert_eq!(norm.sources[0].urls, vec!["https://cilisousuo.cc"]);
        assert_eq!(norm.sources[1].sort, "size");
        assert_eq!(norm.sources[1].limit, 1);
        assert_eq!(norm.sources[1].urls, vec!["https://a.test", "https://b.test"]);
        assert!(!norm.sources[1].enabled);

        // v3 删除非 cilisousuo 来源应持久化生效，且 cilisousuo 强制保留不可删
        let mut v3 = norm.clone();
        v3.sources.clear(); // 故意连 cilisousuo 一起删空
        let norm_v3 = normalize_config(Some(v3));
        assert_eq!(norm_v3.sources.len(), 1);
        assert_eq!(norm_v3.sources[0].id, "cilisousuo");
    }

    #[test]
    fn test_dpapi_roundtrip_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("filmbox_dpapi_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.json");

        // 模拟旧版明文 secrets.json
        let legacy = serde_json::json!({
            "javdb": {
                "value": "_jdb_session=secret123; over18=1",
                "savedAt": "2026-01-01T00:00:00Z"
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        // 首次读取应返回明文，并将磁盘文件迁移为 DPAPI 密文
        let loaded = read_secrets_at(&path);
        assert_eq!(
            loaded.get("javdb").map(|e| e.value.as_str()),
            Some("_jdb_session=secret123; over18=1")
        );
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("secret123"), "迁移后磁盘不应包含明文 Cookie");
        let parsed: HashMap<String, SecretEntry> = serde_json::from_str(&on_disk).unwrap();
        assert!(parsed["javdb"].value.starts_with(DPAPI_PREFIX));

        // 写入新条目后仍应保持加密存储并可正确解密
        set_secret_at(&path, "javbus", "PHPSESSID=bus999").unwrap();
        let on_disk2 = fs::read_to_string(&path).unwrap();
        assert!(!on_disk2.contains("bus999"));
        let loaded2 = read_secrets_at(&path);
        assert_eq!(
            loaded2.get("javdb").map(|e| e.value.as_str()),
            Some("_jdb_session=secret123; over18=1")
        );
        assert_eq!(
            loaded2.get("javbus").map(|e| e.value.as_str()),
            Some("PHPSESSID=bus999")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
