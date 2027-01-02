use crate::classify::classifier::is_video_ext;
use crate::classify::config::app_data_dir;
use crate::classify::mosaic::{exe_dir, resolve_tool};
use crate::concat::{
    fmt_dur, fmt_size, natural_cmp, norm_accel, norm_codec, parse_ffmpeg_probe_stderr,
    parse_out_time_hms, parse_out_time_us, query_free_disk_space, same_path, shell_recycle_paths,
    ProbeItem,
};
use crate::storage::write_json_atomic;
use crate::subprocess::{output_with_timeout, status_with_timeout};
use chrono::Local;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FFMPEG_PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const CODE_CANCELLED: i32 = -999;
const MAX_HISTORY: usize = 50;
const MIN_FREE_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GB（对齐 HandBrake）
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
const LOCK_STALE_SECS: u64 = 300;
const LOCK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 缓存 FFmpeg 支持的编码器集合与版本信息（按规范化路径缓存 120s）
static CAPS_CACHE: OnceLock<Mutex<HashMap<String, (Instant, FfmpegCaps)>>> = OnceLock::new();
/// 缓存硬件编码器实测探活结果（按 `<ffmpeg>|<accel>|<codec>` 缓存 120s）
static HW_PROBE_CACHE: OnceLock<Mutex<HashMap<String, (Instant, bool)>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct FfmpegCaps {
    version: String,
    encoders: HashSet<String>,
}

fn compress_temp_root() -> PathBuf {
    std::env::temp_dir().join("filmbox_compress")
}

fn compress_config_path() -> PathBuf {
    app_data_dir().join("compress_config.json")
}

fn compress_presets_path() -> PathBuf {
    app_data_dir().join("compress_presets.json")
}

fn compress_history_path() -> PathBuf {
    app_data_dir().join("compress_history.json")
}

fn compress_logs_dir() -> PathBuf {
    app_data_dir().join("compress_logs")
}

#[link(name = "kernel32")]
extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

/// 压缩任务进行中阻止 Windows 自动休眠，任务结束后自动恢复
struct SleepInhibitGuard;

impl SleepInhibitGuard {
    fn acquire() -> Self {
        // ES_CONTINUOUS(0x80000000) | ES_SYSTEM_REQUIRED(0x00000001)
        unsafe {
            SetThreadExecutionState(0x8000_0001);
        }
        Self
    }
}

impl Drop for SleepInhibitGuard {
    fn drop(&mut self) {
        unsafe {
            SetThreadExecutionState(0x8000_0000);
        }
    }
}

// ============================================================================
// 数据模型与默认配置
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressSettings {
    #[serde(default = "default_output_mode")]
    pub output_mode: String,
    #[serde(default)]
    pub out_dir: String,
    #[serde(default = "default_true")]
    pub preserve_subdirs: bool,
    #[serde(default = "default_conflict_policy")]
    pub conflict_policy: String,
    #[serde(default)]
    pub trash_source_after: bool,
    #[serde(default = "default_source_mode")]
    pub source_mode: String,
    #[serde(default = "default_suffix")]
    pub suffix: String,
    #[serde(default = "default_subfolder_name")]
    pub subfolder_name: String,
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_hw_accel")]
    pub hw_accel: String,
    #[serde(default = "default_quality")]
    pub quality: u32,
    #[serde(default = "default_speed_preset")]
    pub speed_preset: String,
    #[serde(default = "default_bit_depth")]
    pub bit_depth: u8,
    #[serde(default = "default_max_resolution")]
    pub max_resolution: String,
    #[serde(default)]
    pub max_fps: u32,
    #[serde(default = "default_audio_mode")]
    pub audio_mode: String,
    #[serde(default = "default_container")]
    pub container: String,
    #[serde(default = "default_true")]
    pub faststart: bool,
    #[serde(default = "default_true")]
    pub low_power: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_true")]
    pub recursive_scan: bool,
    #[serde(default = "default_ffmpeg_source")]
    pub ffmpeg_source: String,
    #[serde(default)]
    pub custom_ffmpeg_path: String,
    #[serde(default)]
    pub extra_args: String,
    #[serde(default = "default_preset_id")]
    pub active_preset_id: String,
    #[serde(default)]
    pub last_scan_dir: String,
    #[serde(default = "default_true")]
    pub shared_lock: bool,
    #[serde(default)]
    pub hw_fallback_cpu: bool,
}

fn default_output_mode() -> String {
    "source".into()
}
fn default_conflict_policy() -> String {
    "rename".into()
}
fn default_source_mode() -> String {
    "suffix".into()
}
fn default_suffix() -> String {
    "_av1".into()
}
fn default_subfolder_name() -> String {
    "Compressed".into()
}
fn default_codec() -> String {
    "av1".into()
}
fn default_hw_accel() -> String {
    "auto".into()
}
fn default_quality() -> u32 {
    26
}
fn default_speed_preset() -> String {
    "quality".into()
}
fn default_bit_depth() -> u8 {
    8
}
fn default_max_resolution() -> String {
    "source".into()
}
fn default_audio_mode() -> String {
    "aac_copy_or_160".into()
}
fn default_container() -> String {
    "mp4".into()
}
fn default_concurrency() -> usize {
    5
}
fn default_ffmpeg_source() -> String {
    "bundled".into()
}
fn default_preset_id() -> String {
    "builtin-qsv-av1".into()
}
fn default_true() -> bool {
    true
}

impl Default for CompressSettings {
    fn default() -> Self {
        Self {
            output_mode: default_output_mode(),
            out_dir: String::new(),
            preserve_subdirs: true,
            conflict_policy: default_conflict_policy(),
            trash_source_after: false,
            source_mode: default_source_mode(),
            suffix: default_suffix(),
            subfolder_name: default_subfolder_name(),
            codec: default_codec(),
            hw_accel: default_hw_accel(),
            quality: default_quality(),
            speed_preset: default_speed_preset(),
            bit_depth: default_bit_depth(),
            max_resolution: default_max_resolution(),
            max_fps: 0,
            audio_mode: default_audio_mode(),
            container: default_container(),
            faststart: true,
            low_power: true,
            concurrency: default_concurrency(),
            recursive_scan: true,
            ffmpeg_source: default_ffmpeg_source(),
            custom_ffmpeg_path: String::new(),
            extra_args: String::new(),
            active_preset_id: default_preset_id(),
            last_scan_dir: String::new(),
            shared_lock: true,
            hw_fallback_cpu: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressPreset {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub builtin: bool,
    pub codec: String,
    pub hw_accel: String,
    pub quality: u32,
    pub speed_preset: String,
    pub bit_depth: u8,
    pub max_resolution: String,
    pub max_fps: u32,
    pub audio_mode: String,
    pub container: String,
    pub faststart: bool,
    pub low_power: bool,
    #[serde(default)]
    pub extra_args: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressEnvStatus {
    pub available: bool,
    pub ffmpeg_source: String,
    pub ffmpeg_path: String,
    pub version: String,
    pub hw_encoders: Vec<String>,
    pub resolved_accel: String,
    pub has_svtav1: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressProbeItem {
    pub id: String,
    pub file: String,
    pub base: String,
    #[serde(default)]
    pub root_dir: Option<String>,
    pub size: u64,
    pub codec: String,
    pub profile: String,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub fps: f64,
    pub duration: f64,
    pub bitrate_kbps: u32,
    pub has_audio: bool,
    pub audio_codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub codec_label: String,
    pub suitability: String,
    pub suitability_label: String,
    pub suitability_tip: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedPathItem {
    pub file: String,
    pub out_path: String,
    pub will_skip: bool,
    pub will_replace: bool,
    pub conflict_note: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanPathsResult {
    pub ok: bool,
    pub items: Vec<CompressProbeItem>,
    pub skipped_non_video: usize,
    pub error: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressStartRequest {
    pub items: Vec<CompressProbeItem>,
    pub settings: CompressSettings,
    #[serde(default)]
    pub preset_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressProgressPayload {
    pub file: String,
    pub percent: u32,
    pub out_time: f64,
    pub duration: f64,
    pub speed: String,
    pub eta_secs: Option<u64>,
    pub stage: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressItemPayload {
    pub file: String,
    pub status: String,
    pub out_path: String,
    pub src_size: u64,
    pub out_size: u64,
    pub saved_bytes: i64,
    pub saved_percent: f64,
    pub elapsed_secs: f64,
    pub used_encoder: String,
    pub trashed_source: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressDonePayload {
    pub ok: bool,
    pub cancelled: bool,
    pub total: usize,
    pub done_count: usize,
    pub failed_count: usize,
    pub skipped_count: usize,
    pub cancelled_count: usize,
    pub total_src_bytes: u64,
    pub total_out_bytes: u64,
    pub total_saved_bytes: i64,
    pub elapsed_secs: f64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressHistoryEntry {
    pub id: String,
    pub ts: i64,
    pub time_str: String,
    pub src_name: String,
    pub out_name: String,
    pub out_path: String,
    pub src_size: u64,
    pub out_size: u64,
    pub saved_bytes: i64,
    pub saved_percent: f64,
    pub duration: f64,
    pub elapsed_secs: f64,
    pub used_encoder: String,
    #[serde(default)]
    pub preset_name: String,
    #[serde(default)]
    pub exists: bool,
}

// ============================================================================
// 运行状态与生命周期管理
// ============================================================================

#[derive(Default)]
pub struct CompressState {
    pub active: Mutex<Option<ActiveCompressBatch>>,
}

pub struct ActiveCompressBatch {
    pub cancel_all: Arc<AtomicBool>,
    pub item_cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    pub active_tmp_files: Arc<Mutex<HashSet<PathBuf>>>,
    pub active_lock_files: Arc<Mutex<HashSet<PathBuf>>>,
}

struct CompressBatchGuard {
    app: AppHandle,
}

impl Drop for CompressBatchGuard {
    fn drop(&mut self) {
        if let Some(state) = self.app.try_state::<CompressState>() {
            let (tmp_files, lock_files) = {
                let mut guard = state.active.lock().unwrap_or_else(|e| e.into_inner());
                let tmps = guard
                    .as_ref()
                    .and_then(|b| b.active_tmp_files.lock().ok().map(|s| s.iter().cloned().collect()))
                    .unwrap_or_else(Vec::new);
                let locks = guard
                    .as_ref()
                    .and_then(|b| b.active_lock_files.lock().ok().map(|s| s.iter().cloned().collect()))
                    .unwrap_or_else(Vec::new);
                *guard = None;
                (tmps, locks)
            };
            for tmp in tmp_files {
                let _ = fs::remove_file(tmp);
            }
            for lk in lock_files {
                let _ = fs::remove_file(lk);
            }
        }
    }
}

pub fn is_active(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<CompressState>() else {
        return false;
    };
    state.active.lock().map(|g| g.is_some()).unwrap_or(false)
}

pub fn confirm_exit_while_running() -> bool {
    crate::system::confirm_dialog(
        "视频压缩正在进行中",
        "当前正在执行视频压缩任务，现在退出将中断压缩并清理未完成的临时文件。\n\n确定要退出 FilmBox 吗？",
    )
}

pub fn shutdown_active(app: &AppHandle) {
    let Some(state) = app.try_state::<CompressState>() else {
        return;
    };
    let (cancel_all, tmp_set, lock_set) = {
        let Ok(guard) = state.active.lock() else {
            return;
        };
        match guard.as_ref() {
            Some(batch) => (
                batch.cancel_all.clone(),
                batch.active_tmp_files.clone(),
                batch.active_lock_files.clone(),
            ),
            None => return,
        }
    };
    cancel_all.store(true, Ordering::Relaxed);

    let deadline = Instant::now() + SHUTDOWN_WAIT;
    while Instant::now() < deadline {
        let still_running = state
            .active
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if !still_running {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if let Ok(mut tmps) = tmp_set.lock() {
        for p in tmps.drain() {
            let _ = fs::remove_file(p);
        }
    };
    if let Ok(mut locks) = lock_set.lock() {
        for p in locks.drain() {
            let _ = fs::remove_file(p);
        }
    };
}

pub fn cleanup_stale_temp_files() {
    let root = compress_temp_root();
    let Ok(rd) = fs::read_dir(&root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let _ = fs::remove_dir_all(p);
        } else {
            let _ = fs::remove_file(p);
        }
    }
}

// ============================================================================
// FFmpeg 路径解析与编码器探活
// ============================================================================

fn resolve_system_ffmpeg() -> Option<PathBuf> {
    let fixed = PathBuf::from(r"C:\Program Files\ffmpeg\bin\ffmpeg.exe");
    if fixed.is_file() {
        return Some(fixed);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn resolve_ffmpeg(source: &str, custom_path: &str) -> Result<PathBuf, String> {
    match source.trim().to_ascii_lowercase().as_str() {
        "system" => resolve_system_ffmpeg()
            .ok_or_else(|| "未在系统 PATH 或 C:\\Program Files\\ffmpeg\\bin 找到 ffmpeg.exe".into()),
        "custom" => {
            let trimmed = custom_path.trim();
            if trimmed.is_empty() {
                return Err("请先指定自定义 ffmpeg.exe 路径".into());
            }
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!("自定义 FFmpeg 路径不存在：{}", trimmed))
            }
        }
        _ => {
            let base = exe_dir();
            for cand in [base.join("bin").join("ffmpeg.exe"), base.join("ffmpeg.exe")] {
                if cand.is_file() {
                    return Ok(cand);
                }
            }
            resolve_tool("ffmpeg").ok_or_else(|| "找不到内置 bin/ffmpeg.exe".into())
        }
    }
}

fn query_ffmpeg_caps(ffmpeg: &Path) -> FfmpegCaps {
    let key = ffmpeg.to_string_lossy().to_lowercase();
    let cache = CAPS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((at, caps)) = guard.get(&key) {
            if at.elapsed() < Duration::from_secs(120) {
                return caps.clone();
            }
        }
    }

    let mut version = String::new();
    if let Ok(out) = output_with_timeout(
        Command::new(ffmpeg)
            .args(["-version"])
            .creation_flags(CREATE_NO_WINDOW),
        FFMPEG_PROBE_TIMEOUT,
    ) {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(first) = text.lines().next() {
            version = first.trim().to_string();
        }
    }

    let mut encoders = HashSet::new();
    if let Ok(out) = output_with_timeout(
        Command::new(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .creation_flags(CREATE_NO_WINDOW),
        FFMPEG_PROBE_TIMEOUT,
    ) {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim_start();
            // 格式如: V....D av1_qsv ...
            if !trimmed.starts_with('V') {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let _flags = parts.next();
            if let Some(name) = parts.next() {
                encoders.insert(name.to_ascii_lowercase());
            }
        }
    }

    let caps = FfmpegCaps { version, encoders };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (Instant::now(), caps.clone()));
    }
    caps
}

fn encoder_name_for(accel: &str, codec: &str, has_svtav1: bool) -> &'static str {
    match (accel, codec) {
        ("nvenc", "av1") => "av1_nvenc",
        ("nvenc", "hevc") => "hevc_nvenc",
        ("nvenc", _) => "h264_nvenc",
        ("qsv", "av1") => "av1_qsv",
        ("qsv", "hevc") => "hevc_qsv",
        ("qsv", _) => "h264_qsv",
        ("amf", "av1") => "av1_amf",
        ("amf", "hevc") => "hevc_amf",
        ("amf", _) => "h264_amf",
        (_, "av1") => {
            if has_svtav1 {
                "libsvtav1"
            } else {
                "libaom-av1"
            }
        }
        (_, "hevc") => "libx265",
        _ => "libx264",
    }
}

/// 实测硬件编码器是否真正在当前硬件与驱动上可用（无 hwupload，直接 nv12 送入，兼容 Arc B580）
fn probe_hw_encoder(ffmpeg: &Path, accel: &str, codec: &str, caps: &FfmpegCaps) -> bool {
    if accel == "cpu" {
        return true;
    }
    let enc = encoder_name_for(accel, codec, caps.encoders.contains("libsvtav1"));
    if !caps.encoders.is_empty() && !caps.encoders.contains(enc) {
        return false;
    }

    let key = format!("{}|{}|{}", ffmpeg.to_string_lossy().to_lowercase(), accel, codec);
    let cache = HW_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&(at, ok)) = guard.get(&key) {
            if at.elapsed() < Duration::from_secs(120) {
                return ok;
            }
        }
    }

    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=30:duration=1",
    ]);
    match accel {
        "qsv" => {
            cmd.args(["-pix_fmt", "nv12", "-c:v", enc, "-global_quality", "26"]);
        }
        "nvenc" => {
            cmd.args(["-pix_fmt", "yuv420p", "-c:v", enc, "-preset", "p4", "-cq", "26"]);
        }
        "amf" => {
            cmd.args(["-pix_fmt", "yuv420p", "-c:v", enc]);
        }
        _ => {}
    }
    cmd.args(["-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let ok = status_with_timeout(&mut cmd, FFMPEG_PROBE_TIMEOUT)
        .map(|s| s.success())
        .unwrap_or(false);

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (Instant::now(), ok));
    }
    ok
}

fn resolve_hw_accel(ffmpeg: &Path, requested: &str, codec: &str, caps: &FfmpegCaps) -> &'static str {
    match norm_accel(requested) {
        "cpu" => "cpu",
        "qsv" => {
            if probe_hw_encoder(ffmpeg, "qsv", codec, caps) {
                "qsv"
            } else {
                "cpu"
            }
        }
        "nvenc" => {
            if probe_hw_encoder(ffmpeg, "nvenc", codec, caps) {
                "nvenc"
            } else {
                "cpu"
            }
        }
        "amf" => {
            if probe_hw_encoder(ffmpeg, "amf", codec, caps) {
                "amf"
            } else {
                "cpu"
            }
        }
        _ => {
            for cand in ["nvenc", "qsv", "amf"] {
                if probe_hw_encoder(ffmpeg, cand, codec, caps) {
                    return cand;
                }
            }
            "cpu"
        }
    }
}

// ============================================================================
// 视频扫描、码率提取与压缩适宜度评估
// ============================================================================

fn parse_bitrate_kbps(stderr: &str, size: u64, duration: f64) -> u32 {
    static RE_BR: OnceLock<Regex> = OnceLock::new();
    let re = RE_BR.get_or_init(|| {
        Regex::new(r"Duration:\s*\d+:\d+:\d+(?:\.\d+)?.*?bitrate:\s*(\d+)\s*kb/s").expect("RE_BR")
    });
    if let Some(cap) = re.captures(stderr) {
        if let Ok(kb) = cap[1].parse::<u32>() {
            if kb > 0 {
                return kb;
            }
        }
    }
    if duration > 0.5 && size > 0 {
        let kbps = ((size as f64) * 8.0 / duration / 1000.0).round();
        if kbps.is_finite() && kbps > 0.0 {
            return kbps as u32;
        }
    }
    0
}

pub fn evaluate_suitability(codec: &str, height: u32, width: u32, bitrate_kbps: u32) -> (&'static str, &'static str, &'static str) {
    let low_codec = codec.trim().to_ascii_lowercase();
    if low_codec == "av1" {
        return (
            "already_av1",
            "已是 AV1",
            "源视频已是 AV1 编码，再次压缩收益有限，仍可按需压缩",
        );
    }

    let short_side = if width > 0 && height > 0 {
        width.min(height)
    } else {
        height.max(width)
    };

    if bitrate_kbps > 0 {
        let is_low = if short_side >= 1800 {
            bitrate_kbps < 5000
        } else if short_side >= 900 {
            bitrate_kbps < 2000
        } else if short_side > 0 {
            bitrate_kbps < 1000
        } else {
            false
        };
        if is_low {
            return (
                "low_bitrate",
                "压缩空间小",
                "当前码率已较低，继续压缩体积降幅有限",
            );
        }
    }

    let legacy_codec = matches!(
        low_codec.as_str(),
        "mpeg4" | "mpeg2video" | "wmv3" | "vc1" | "flv1" | "mjpeg"
    );
    let is_high_bitrate = if bitrate_kbps == 0 {
        false
    } else if short_side >= 1800 {
        bitrate_kbps >= 12000
    } else if short_side >= 900 {
        bitrate_kbps >= 4500
    } else {
        bitrate_kbps >= 2500
    };

    if legacy_codec || is_high_bitrate {
        return (
            "recommended",
            "推荐压缩",
            "源视频码率较高或为旧编码，压缩收益明显",
        );
    }

    ("normal", "", "")
}

pub fn parse_compress_probe(
    file: &Path,
    root_dir: Option<&Path>,
    size: u64,
    stderr: &str,
) -> CompressProbeItem {
    let base_item: ProbeItem = parse_ffmpeg_probe_stderr(file, size, stderr);
    let bitrate_kbps = parse_bitrate_kbps(stderr, size, base_item.duration);
    let (suitability, s_label, s_tip) =
        evaluate_suitability(&base_item.codec, base_item.height, base_item.width, bitrate_kbps);
    let file_str = file.to_string_lossy().to_string();

    CompressProbeItem {
        id: file_str.to_lowercase(),
        file: file_str,
        base: base_item.base,
        root_dir: root_dir.map(|r| r.to_string_lossy().to_string()),
        size: base_item.size,
        codec: base_item.codec,
        profile: base_item.profile,
        width: base_item.width,
        height: base_item.height,
        pix_fmt: base_item.pix_fmt,
        fps: base_item.fps,
        duration: base_item.duration,
        bitrate_kbps,
        has_audio: base_item.has_audio,
        audio_codec: base_item.audio_codec,
        sample_rate: base_item.sample_rate,
        channels: base_item.channels,
        codec_label: base_item.codec_label,
        suitability: suitability.into(),
        suitability_label: s_label.into(),
        suitability_tip: s_tip.into(),
    }
}

fn probe_compress_item(ffmpeg: &Path, file: &Path, root_dir: Option<&Path>) -> Option<CompressProbeItem> {
    let out = output_with_timeout(
        Command::new(ffmpeg)
            .args(["-hide_banner", "-i"])
            .arg(file)
            .creation_flags(CREATE_NO_WINDOW),
        FFMPEG_PROBE_TIMEOUT,
    )
    .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    Some(parse_compress_probe(file, root_dir, size, &stderr))
}

fn is_tmp_compress_file(p: &Path) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.contains(".filmbox_tmp_") || s.ends_with(".filmbox.lock"))
        .unwrap_or(false)
}

struct ScannedFile {
    path: PathBuf,
    root_dir: Option<PathBuf>,
}

fn collect_videos_from_paths(paths: &[String], recursive: bool) -> (Vec<ScannedFile>, usize) {
    let mut seen = HashSet::new();
    let mut collected = Vec::new();
    let mut skipped_non_video = 0usize;

    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = PathBuf::from(trimmed);
        if p.is_file() {
            if is_tmp_compress_file(&p) {
                continue;
            }
            if !is_video_ext(&p) {
                skipped_non_video += 1;
                continue;
            }
            let key = p.to_string_lossy().to_lowercase();
            if seen.insert(key) {
                collected.push(ScannedFile {
                    path: p,
                    root_dir: None,
                });
            }
        } else if p.is_dir() {
            let root = p.clone();
            let mut queue = VecDeque::new();
            queue.push_back(p);
            while let Some(dir) = queue.pop_front() {
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                entries.sort_by(|a, b| {
                    let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    natural_cmp(na, nb)
                });
                for entry in entries {
                    if entry.is_dir() {
                        if recursive {
                            queue.push_back(entry);
                        }
                    } else if entry.is_file() {
                        if is_tmp_compress_file(&entry) {
                            continue;
                        }
                        if !is_video_ext(&entry) {
                            skipped_non_video += 1;
                            continue;
                        }
                        let key = entry.to_string_lossy().to_lowercase();
                        if seen.insert(key) {
                            collected.push(ScannedFile {
                                path: entry,
                                root_dir: Some(root.clone()),
                            });
                        }
                    }
                }
            }
        }
    }

    (collected, skipped_non_video)
}

fn probe_compress_parallel(ffmpeg: &Path, files: &[ScannedFile]) -> Vec<CompressProbeItem> {
    if files.is_empty() {
        return vec![];
    }
    if files.len() == 1 {
        return probe_compress_item(ffmpeg, &files[0].path, files[0].root_dir.as_deref())
            .into_iter()
            .collect();
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4)
        .min(files.len());
    let slots: Vec<Mutex<Option<CompressProbeItem>>> =
        (0..files.len()).map(|_| Mutex::new(None)).collect();
    let next_idx = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= files.len() {
                    break;
                }
                let item = probe_compress_item(
                    ffmpeg,
                    &files[idx].path,
                    files[idx].root_dir.as_deref(),
                );
                if let Ok(mut slot) = slots[idx].lock() {
                    *slot = item;
                }
            });
        }
    });
    slots
        .into_iter()
        .filter_map(|m| m.into_inner().ok().flatten())
        .collect()
}

// ============================================================================
// 输出路径规划引擎（指定文件夹 / 源文件夹）
// ============================================================================

fn norm_ext(container: &str) -> &'static str {
    if container.trim().eq_ignore_ascii_case("mkv") {
        "mkv"
    } else {
        "mp4"
    }
}

fn sanitize_path_segment(raw: &str, fallback: &str) -> String {
    let bad = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !bad.contains(c) && !c.is_control())
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_suffix(raw: &str) -> String {
    let bad = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !bad.contains(c) && !c.is_control())
        .collect();
    if cleaned.is_empty() {
        "_compressed".to_string()
    } else {
        cleaned
    }
}

fn path_key(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn make_unique_path(dir: &Path, stem: &str, ext: &str, reserved: &mut HashSet<String>) -> (PathBuf, bool) {
    let first = dir.join(format!("{}.{}", stem, ext));
    let first_key = path_key(&first);
    if !first.exists() && !reserved.contains(&first_key) {
        reserved.insert(first_key);
        return (first, false);
    }
    let mut n = 1usize;
    loop {
        let cand = dir.join(format!("{} ({}).{}", stem, n, ext));
        let key = path_key(&cand);
        if !cand.exists() && !reserved.contains(&key) {
            reserved.insert(key);
            return (cand, true);
        }
        n += 1;
    }
}

/// 为单个任务规划输出路径，同时在 `reserved` 中登记占位以防同批次多任务撞名。
pub fn plan_output_path(
    src_path: &Path,
    root_dir: Option<&Path>,
    settings: &CompressSettings,
    reserved: &mut HashSet<String>,
) -> PlannedPathItem {
    let src_str = src_path.to_string_lossy().to_string();
    let ext = norm_ext(&settings.container);
    let stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let src_parent = src_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if settings.output_mode.eq_ignore_ascii_case("dir") {
        let raw_out = settings.out_dir.trim();
        if raw_out.is_empty() {
            return PlannedPathItem {
                file: src_str,
                out_path: String::new(),
                will_skip: false,
                will_replace: false,
                conflict_note: "请先选择输出文件夹".into(),
            };
        }
        let base_out = PathBuf::from(raw_out);
        let target_dir = if settings.preserve_subdirs {
            if let Some(root) = root_dir {
                if let Ok(rel) = src_parent.strip_prefix(root) {
                    if rel.as_os_str().is_empty() {
                        base_out
                    } else {
                        base_out.join(rel)
                    }
                } else {
                    base_out
                }
            } else {
                base_out
            }
        } else {
            base_out
        };

        let cand = target_dir.join(format!("{}.{}", stem, ext));
        let cand_str = cand.to_string_lossy().to_string();
        if same_path(&src_str, &cand_str) {
            let safe_stem = format!("{}{}", stem, sanitize_suffix(&settings.suffix));
            let (final_p, renamed) = make_unique_path(&target_dir, &safe_stem, ext, reserved);
            return PlannedPathItem {
                file: src_str,
                out_path: final_p.to_string_lossy().to_string(),
                will_skip: false,
                will_replace: false,
                conflict_note: if renamed {
                    "与源文件同路径，已自动追加后缀并编号".into()
                } else {
                    "与源文件同路径，已自动追加后缀防止覆盖".into()
                },
            };
        }

        let cand_key = path_key(&cand);
        let policy = settings.conflict_policy.trim().to_ascii_lowercase();
        if policy == "skip" {
            if cand.exists() || reserved.contains(&cand_key) {
                return PlannedPathItem {
                    file: src_str,
                    out_path: cand_str,
                    will_skip: true,
                    will_replace: false,
                    conflict_note: "目标文件已存在，将跳过".into(),
                };
            }
            reserved.insert(cand_key);
            return PlannedPathItem {
                file: src_str,
                out_path: cand_str,
                will_skip: false,
                will_replace: false,
                conflict_note: String::new(),
            };
        }
        if policy == "overwrite" {
            if reserved.contains(&cand_key) {
                let (final_p, _) = make_unique_path(&target_dir, stem, ext, reserved);
                return PlannedPathItem {
                    file: src_str,
                    out_path: final_p.to_string_lossy().to_string(),
                    will_skip: false,
                    will_replace: false,
                    conflict_note: "同批次重名，已自动编号".into(),
                };
            }
            let exists = cand.exists();
            reserved.insert(cand_key);
            return PlannedPathItem {
                file: src_str,
                out_path: cand_str,
                will_skip: false,
                will_replace: false,
                conflict_note: if exists { "目标已存在，将覆盖".into() } else { String::new() },
            };
        }

        // 默认 rename：自动编号
        let (final_p, renamed) = make_unique_path(&target_dir, stem, ext, reserved);
        return PlannedPathItem {
            file: src_str,
            out_path: final_p.to_string_lossy().to_string(),
            will_skip: false,
            will_replace: false,
            conflict_note: if renamed { "目标已存在，将自动编号".into() } else { String::new() },
        };
    }

    // 输出到源文件夹
    match settings.source_mode.trim().to_ascii_lowercase().as_str() {
        "replace" => {
            let cand = src_parent.join(format!("{}.{}", stem, ext));
            let cand_str = cand.to_string_lossy().to_string();
            let cand_key = path_key(&cand);
            if same_path(&src_str, &cand_str) {
                if reserved.contains(&cand_key) {
                    let (final_p, _) = make_unique_path(src_parent, stem, ext, reserved);
                    return PlannedPathItem {
                        file: src_str,
                        out_path: final_p.to_string_lossy().to_string(),
                        will_skip: false,
                        will_replace: false,
                        conflict_note: "批次内冲突，已改为新建编号文件".into(),
                    };
                }
                reserved.insert(cand_key);
                return PlannedPathItem {
                    file: src_str,
                    out_path: cand_str,
                    will_skip: false,
                    will_replace: true,
                    conflict_note: "校验通过后原片移入回收站并替换".into(),
                };
            }
            // 不同扩展名（如 .mkv -> .mp4）：如果目标 .mp4 已经是个独立的现有文件，不覆盖无关文件
            if cand.exists() || reserved.contains(&cand_key) {
                let (final_p, _) = make_unique_path(src_parent, stem, ext, reserved);
                return PlannedPathItem {
                    file: src_str,
                    out_path: final_p.to_string_lossy().to_string(),
                    will_skip: false,
                    will_replace: true,
                    conflict_note: "同名新容器文件已存在，已自动编号并移原片进回收站".into(),
                };
            }
            reserved.insert(cand_key);
            PlannedPathItem {
                file: src_str,
                out_path: cand_str,
                will_skip: false,
                will_replace: true,
                conflict_note: "校验通过后原片移入回收站并落盘新格式".into(),
            }
        }
        "subfolder" => {
            let sub = sanitize_path_segment(&settings.subfolder_name, "Compressed");
            let target_dir = src_parent.join(sub);
            let (final_p, renamed) = make_unique_path(&target_dir, stem, ext, reserved);
            PlannedPathItem {
                file: src_str,
                out_path: final_p.to_string_lossy().to_string(),
                will_skip: false,
                will_replace: false,
                conflict_note: if renamed { "子文件夹内已存在，将自动编号".into() } else { String::new() },
            }
        }
        _ => {
            // 默认 suffix：追加后缀
            let suffix = sanitize_suffix(&settings.suffix);
            let stem_with_suffix = format!("{}{}", stem, suffix);
            let (final_p, renamed) = make_unique_path(src_parent, &stem_with_suffix, ext, reserved);
            PlannedPathItem {
                file: src_str,
                out_path: final_p.to_string_lossy().to_string(),
                will_skip: false,
                will_replace: false,
                conflict_note: if renamed { "同后缀文件已存在，将自动编号".into() } else { String::new() },
            }
        }
    }
}

pub fn preview_batch_paths(items: &[CompressProbeItem], settings: &CompressSettings) -> Vec<PlannedPathItem> {
    let mut reserved = HashSet::new();
    items
        .iter()
        .map(|it| {
            let root = it.root_dir.as_deref().map(Path::new);
            plan_output_path(Path::new(&it.file), root, settings, &mut reserved)
        })
        .collect()
}

// ============================================================================
// FFmpeg 命令行构建
// ============================================================================

fn split_extra_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && quote == Some('"') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }

    // 过滤可能干扰输出控制的参数
    let mut filtered = Vec::with_capacity(out.len());
    let mut skip_next = false;
    for tok in out {
        if skip_next {
            skip_next = false;
            continue;
        }
        let low = tok.to_ascii_lowercase();
        if low == "-y" || low == "-n" || low == "-nostats" {
            continue;
        }
        if low == "-i" || low == "-progress" {
            skip_next = true;
            continue;
        }
        filtered.push(tok);
    }
    filtered
}

fn target_resolution_bounds(max_res: &str) -> Option<(u32, u32)> {
    match max_res.trim() {
        "2160" => Some((3840, 2160)),
        "1080" => Some((1920, 1080)),
        "720" => Some((1280, 720)),
        _ => None,
    }
}

fn compute_scaled_dimensions(src_w: u32, src_h: u32, max_long: u32, max_short: u32) -> (u32, u32) {
    let (bound_w, bound_h) = if src_w >= src_h {
        (max_long, max_short)
    } else {
        (max_short, max_long)
    };
    let even_min2 = |v: u32| -> u32 { (v & !1).max(2) };
    if src_w == 0 || src_h == 0 {
        return (even_min2(bound_w), even_min2(bound_h));
    }
    if src_w <= bound_w && src_h <= bound_h {
        return (even_min2(src_w), even_min2(src_h));
    }
    let scale = (bound_w as f64 / src_w as f64).min(bound_h as f64 / src_h as f64);
    let out_w = even_min2((src_w as f64 * scale).round() as u32).min(even_min2(bound_w));
    let out_h = even_min2((src_h as f64 * scale).round() as u32).min(even_min2(bound_h));
    (out_w, out_h)
}

fn can_use_hwdec(accel: &str, item: &CompressProbeItem, settings: &CompressSettings) -> bool {
    if !matches!(norm_accel(accel), "qsv" | "nvenc") {
        return false;
    }

    if !settings.extra_args.trim().is_empty() {
        let has_conflict_arg = split_extra_args(&settings.extra_args).iter().any(|tok| {
            let low = tok.to_ascii_lowercase();
            matches!(
                low.as_str(),
                "-vf" | "-filter:v" | "-filter_complex" | "-hwaccel"
            )
        });
        if has_conflict_arg {
            return false;
        }
    }

    if target_resolution_bounds(&settings.max_resolution).is_some()
        && (item.width == 0 || item.height == 0)
    {
        return false;
    }

    let pf = item.pix_fmt.trim().to_ascii_lowercase();
    if pf.contains("444") || pf.contains("12") || pf.contains("rgb") || pf.contains("bgr") {
        return false;
    }

    let sc = item.codec.trim().to_ascii_lowercase();
    match sc.as_str() {
        "hevc" | "h265" | "av1" | "vp9" => true,
        "h264" | "avc" => !pf.contains("10") && !pf.contains("422"),
        "mpeg2video" | "vc1" => !pf.contains("10"),
        _ => false,
    }
}

#[cfg(test)]
fn can_use_qsv_hwdec(item: &CompressProbeItem, settings: &CompressSettings) -> bool {
    can_use_hwdec("qsv", item, settings)
}

pub fn build_compress_args(
    src_path: &Path,
    item: &CompressProbeItem,
    settings: &CompressSettings,
    resolved_accel: &str,
    has_svtav1: bool,
    tmp_out: &Path,
) -> Vec<String> {
    let use_hwdec = can_use_hwdec(resolved_accel, item, settings);
    build_compress_args_with_hwdec(
        src_path,
        item,
        settings,
        resolved_accel,
        has_svtav1,
        tmp_out,
        use_hwdec,
    )
}

pub fn build_compress_args_with_hwdec(
    src_path: &Path,
    item: &CompressProbeItem,
    settings: &CompressSettings,
    resolved_accel: &str,
    has_svtav1: bool,
    tmp_out: &Path,
    use_hwdec: bool,
) -> Vec<String> {
    let codec = norm_codec(&settings.codec);
    let accel = norm_accel(resolved_accel);
    let quality = settings.quality.clamp(14, 45);
    let q_str = quality.to_string();
    let speed = settings.speed_preset.trim().to_ascii_lowercase();
    let container = norm_ext(&settings.container);

    // H.264 硬件与通用 MP4 播放均强制 8bit，HEVC / AV1 支持 10bit
    let use_10bit = settings.bit_depth == 10 && codec != "h264";
    let target_pix_fmt = match (accel, use_10bit) {
        ("qsv", true) => "p010le",
        ("qsv", false) => "nv12",
        ("nvenc" | "amf", true) => "p010le",
        ("nvenc" | "amf", false) => "yuv420p",
        (_, true) => "yuv420p10le",
        (_, false) => "yuv420p",
    };

    let qsv_hwdec = accel == "qsv" && use_hwdec;
    let cuda_hwdec = accel == "nvenc" && use_hwdec;
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
    ];
    if qsv_hwdec {
        // 全 GPU 管线：硬解直接输出 QSV 显存表面，避免 CPU 软解与系统内存回传
        args.extend([
            "-hwaccel".into(),
            "qsv".into(),
            "-hwaccel_output_format".into(),
            "qsv".into(),
        ]);
    } else if cuda_hwdec {
        // 全 GPU 管线：NVDEC 硬解直接输出 CUDA 显存帧，避免回传 CPU 内存
        args.extend([
            "-hwaccel".into(),
            "cuda".into(),
            "-hwaccel_output_format".into(),
            "cuda".into(),
        ]);
    }
    args.extend([
        "-i".into(),
        src_path.to_string_lossy().to_string(),
        // 大写 V 只取真正的视频轨，跳过 MP4 内嵌封面缩略图
        "-map".into(),
        "0:V:0".into(),
    ]);

    let audio_mode = settings.audio_mode.trim().to_ascii_lowercase();
    if item.has_audio && audio_mode != "none" {
        args.extend(["-map".into(), "0:a:0".into()]);
    }

    // 分辨率与像素格式滤镜
    if qsv_hwdec {
        let mut vpp_opts = Vec::new();
        if let Some((max_long, max_short)) = target_resolution_bounds(&settings.max_resolution) {
            let needs_scale = item.width == 0
                || item.height == 0
                || item.width.max(item.height) > max_long
                || item.width.min(item.height) > max_short;
            if needs_scale && item.width > 0 && item.height > 0 {
                let (w, h) = compute_scaled_dimensions(item.width, item.height, max_long, max_short);
                vpp_opts.push(format!("w={}:h={}", w, h));
            }
        }
        vpp_opts.push(format!("format={}", target_pix_fmt));
        args.extend(["-vf".into(), format!("vpp_qsv={}", vpp_opts.join(":"))]);
    } else if cuda_hwdec {
        let cuda_pix_fmt = if use_10bit { "p010le" } else { "nv12" };
        let mut scale_opts = Vec::new();
        if let Some((max_long, max_short)) = target_resolution_bounds(&settings.max_resolution) {
            let needs_scale = item.width == 0
                || item.height == 0
                || item.width.max(item.height) > max_long
                || item.width.min(item.height) > max_short;
            if needs_scale && item.width > 0 && item.height > 0 {
                let (w, h) = compute_scaled_dimensions(item.width, item.height, max_long, max_short);
                scale_opts.push(format!("w={}:h={}", w, h));
                scale_opts.push(format!("format={}", cuda_pix_fmt));
                scale_opts.push("interp_algo=lanczos".into());
            } else {
                scale_opts.push(format!("format={}", cuda_pix_fmt));
            }
        } else {
            scale_opts.push(format!("format={}", cuda_pix_fmt));
        }
        args.extend(["-vf".into(), format!("scale_cuda={}", scale_opts.join(":"))]);
    } else {
        let mut vf_parts: Vec<String> = Vec::new();
        if let Some((max_long, max_short)) = target_resolution_bounds(&settings.max_resolution) {
            let needs_scale = item.width == 0
                || item.height == 0
                || item.width.max(item.height) > max_long
                || item.width.min(item.height) > max_short;
            if needs_scale {
                vf_parts.push(format!(
                    "scale='if(gte(iw,ih),min(iw,{max_long}),min(iw,{max_short}))':'if(gte(iw,ih),min(ih,{max_short}),min(ih,{max_long}))':force_original_aspect_ratio=decrease:force_divisible_by=2:flags=lanczos"
                ));
            }
        }
        if !vf_parts.is_empty() {
            vf_parts.push(format!("format={}", target_pix_fmt));
            args.extend(["-vf".into(), vf_parts.join(",")]);
        } else {
            args.extend(["-pix_fmt".into(), target_pix_fmt.into()]);
        }
    }

    // 视频编码器与参数
    let enc = encoder_name_for(accel, codec, has_svtav1);
    match accel {
        "qsv" => {
            let preset = match speed.as_str() {
                "speed" => "veryfast",
                "balanced" => "medium",
                _ => "slower",
            };
            args.extend([
                "-c:v".into(),
                enc.into(),
                "-preset".into(),
                preset.into(),
                "-global_quality".into(),
                q_str,
            ]);
            if settings.low_power {
                args.extend(["-low_power".into(), "1".into()]);
            }
        }
        "nvenc" => {
            let preset = match speed.as_str() {
                "speed" => "p2",
                "balanced" => "p4",
                _ => "p6",
            };
            args.extend([
                "-c:v".into(),
                enc.into(),
                "-preset".into(),
                preset.into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                q_str,
                "-b:v".into(),
                "0".into(),
            ]);
        }
        "amf" => {
            let amf_q = match speed.as_str() {
                "speed" => "speed",
                "balanced" => "balanced",
                _ => "quality",
            };
            args.extend([
                "-c:v".into(),
                enc.into(),
                "-quality".into(),
                amf_q.into(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                q_str.clone(),
                "-qp_p".into(),
                q_str,
            ]);
        }
        _ => {
            if codec == "av1" {
                let cpu_speed = match speed.as_str() {
                    "speed" => "8",
                    "balanced" => "6",
                    _ => "4",
                };
                if has_svtav1 {
                    args.extend([
                        "-c:v".into(),
                        "libsvtav1".into(),
                        "-preset".into(),
                        cpu_speed.into(),
                        "-crf".into(),
                        q_str,
                    ]);
                } else {
                    args.extend([
                        "-c:v".into(),
                        "libaom-av1".into(),
                        "-crf".into(),
                        q_str,
                        "-cpu-used".into(),
                        cpu_speed.into(),
                        "-row-mt".into(),
                        "1".into(),
                    ]);
                }
            } else {
                let preset = match speed.as_str() {
                    "speed" => "fast",
                    "balanced" => "medium",
                    _ => "slow",
                };
                args.extend([
                    "-c:v".into(),
                    enc.into(),
                    "-preset".into(),
                    preset.into(),
                    "-crf".into(),
                    q_str,
                ]);
            }
        }
    }

    if codec == "hevc" && container == "mp4" {
        args.extend(["-tag:v".into(), "hvc1".into()]);
    }

    // 帧率上限（仅当限制启用且源帧率高于上限或未知时限制）
    if settings.max_fps > 0 && (item.fps <= 0.0 || item.fps > settings.max_fps as f64 + 0.5) {
        args.extend([
            "-r".into(),
            settings.max_fps.to_string(),
            "-fps_mode".into(),
            "cfr".into(),
        ]);
    }

    // 音频策略
    if !item.has_audio || audio_mode == "none" {
        args.push("-an".into());
    } else {
        match audio_mode.as_str() {
            "copy" => {
                args.extend(["-c:a".into(), "copy".into()]);
            }
            "aac_128" => {
                args.extend([
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    "128k".into(),
                    "-ac".into(),
                    "2".into(),
                ]);
            }
            "aac_160" => {
                args.extend([
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    "160k".into(),
                    "-ac".into(),
                    "2".into(),
                ]);
            }
            _ => {
                // aac_copy_or_160：源已是 AAC 且立体声/单声道则直通，否则转 160k AAC
                if item.audio_codec.eq_ignore_ascii_case("aac")
                    && (item.channels == 0 || item.channels <= 2)
                {
                    args.extend(["-c:a".into(), "copy".into()]);
                } else {
                    args.extend([
                        "-c:a".into(),
                        "aac".into(),
                        "-b:a".into(),
                        "160k".into(),
                        "-ac".into(),
                        "2".into(),
                    ]);
                }
            }
        }
    }

    // 保留章节与元数据，跳过字幕流以防 MP4 封装失败（对齐 HandBrake 预设）
    args.extend([
        "-sn".into(),
        "-map_chapters".into(),
        "0".into(),
        "-map_metadata".into(),
        "0".into(),
    ]);

    if container == "mp4" && settings.faststart {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }

    if !settings.extra_args.trim().is_empty() {
        args.extend(split_extra_args(&settings.extra_args));
    }

    args.extend([
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-y".into(),
        tmp_out.to_string_lossy().to_string(),
    ]);
    args
}

// ============================================================================
// 单任务运行、进度解析、校验与原子落盘
// ============================================================================

fn parse_speed_factor(speed_str: &str) -> Option<f64> {
    let trimmed = speed_str.trim().trim_end_matches(['x', 'X']);
    let v = trimmed.parse::<f64>().ok()?;
    if v.is_finite() && v > 0.01 {
        Some(v)
    } else {
        None
    }
}

fn should_fallback_to_cpu(
    settings: &CompressSettings,
    chosen_accel: &str,
    exit_code: i32,
    cancelled: bool,
) -> bool {
    settings.hw_fallback_cpu
        && !cancelled
        && exit_code != CODE_CANCELLED
        && exit_code != 0
        && chosen_accel != "cpu"
}

fn extract_log_tail_from_str(raw: &str, max_lines: usize) -> String {
    raw.lines()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(max_lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ")
}

fn extract_log_tail(log_file: &Path, max_lines: usize) -> String {
    let raw = fs::read_to_string(log_file).unwrap_or_default();
    extract_log_tail_from_str(&raw, max_lines)
}

fn compose_fallback_error_log(
    hw_enc: &str,
    hw_code: i32,
    hw_log: &str,
    cpu_enc: &str,
    cpu_code: i32,
    cpu_log: &str,
) -> String {
    format!(
        "=== 硬件编码阶段 ({hw_enc}) 失败，退出码 {hw_code} ===\n{}\n\n=== CPU 软编回退阶段 ({cpu_enc}) 失败，退出码 {cpu_code} ===\n{}\n",
        hw_log.trim(),
        cpu_log.trim()
    )
}

fn keep_error_log(log_file: &Path, item_name: &str) -> Option<PathBuf> {
    let dir = compress_logs_dir();
    fs::create_dir_all(&dir).ok()?;
    let safe_stem = sanitize_path_segment(item_name, "error");
    let short_stem: String = safe_stem.chars().take(40).collect();
    let dst = dir.join(format!(
        "{}_{}.log",
        Local::now().format("%Y%m%d_%H%M%S"),
        short_stem
    ));
    fs::copy(log_file, &dst).ok()?;
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut logs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        logs.sort();
        while logs.len() > 20 {
            let _ = fs::remove_file(logs.remove(0));
        }
    }
    Some(dst)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharedLockInfo {
    host: String,
    pid: u32,
    started_at: u64,
    heartbeat_at: u64,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn current_host_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

pub fn lock_path_for_source(src: &Path) -> PathBuf {
    let mut os = src.as_os_str().to_os_string();
    os.push(".filmbox.lock");
    PathBuf::from(os)
}

struct SharedLockGuard {
    path: PathBuf,
    active_locks: Option<Arc<Mutex<HashSet<PathBuf>>>>,
}

impl Drop for SharedLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if let Some(ref set_mtx) = self.active_locks {
            if let Ok(mut set) = set_mtx.lock() {
                set.remove(&self.path);
            }
        }
    }
}

enum AcquireLockResult {
    Acquired(SharedLockGuard),
    Busy(String),
    Error(String),
}

fn inspect_existing_lock(lock_path: &Path, now_secs: u64, stale_secs: u64) -> (bool, String) {
    let mut holder = String::new();
    let mut hb_stale = false;
    let mut parsed_ok = false;

    if let Ok(raw) = fs::read_to_string(lock_path) {
        if let Ok(info) = serde_json::from_str::<SharedLockInfo>(&raw) {
            parsed_ok = true;
            holder = info.host.trim().to_string();
            hb_stale = now_secs.saturating_sub(info.heartbeat_at) > stale_secs;
        }
    }

    let mtime_stale = fs::metadata(lock_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mt| SystemTime::now().duration_since(mt).ok())
        .map(|age| age.as_secs() > stale_secs)
        .unwrap_or(false);

    let is_stale = if parsed_ok {
        hb_stale && mtime_stale
    } else {
        mtime_stale
    };
    if holder.is_empty() {
        holder = "其他设备".into();
    }
    (is_stale, holder)
}

fn write_lock_file_exclusive(lock_path: &Path, now_secs: u64) -> Result<(), std::io::Error> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(lock_path)?;
    let info = SharedLockInfo {
        host: current_host_name(),
        pid: std::process::id(),
        started_at: now_secs,
        heartbeat_at: now_secs,
    };
    let bytes = serde_json::to_vec(&info).unwrap_or_default();
    f.write_all(&bytes)?;
    f.flush()?;
    Ok(())
}

fn try_acquire_shared_lock_with_ttl(
    src_path: &Path,
    stale_secs: u64,
    active_locks: Option<Arc<Mutex<HashSet<PathBuf>>>>,
) -> AcquireLockResult {
    let lock_path = lock_path_for_source(src_path);
    let now_secs = now_unix_secs();

    let register_guard = |lp: PathBuf, active: Option<Arc<Mutex<HashSet<PathBuf>>>>| {
        if let Some(ref set_mtx) = active {
            if let Ok(mut set) = set_mtx.lock() {
                set.insert(lp.clone());
            }
        }
        AcquireLockResult::Acquired(SharedLockGuard {
            path: lp,
            active_locks: active,
        })
    };

    match write_lock_file_exclusive(&lock_path, now_secs) {
        Ok(()) => register_guard(lock_path, active_locks),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let (is_stale, holder) = inspect_existing_lock(&lock_path, now_secs, stale_secs);
            if !is_stale {
                return AcquireLockResult::Busy(holder);
            }
            // 过期僵尸锁：尝试删除后重新原子抢锁（若同时被其他机器抢走则乖乖返回 Busy）
            let _ = fs::remove_file(&lock_path);
            match write_lock_file_exclusive(&lock_path, now_secs) {
                Ok(()) => register_guard(lock_path, active_locks),
                Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {
                    let (_, new_holder) = inspect_existing_lock(&lock_path, now_secs, stale_secs);
                    AcquireLockResult::Busy(new_holder)
                }
                Err(e2) => AcquireLockResult::Error(format!("接管过期锁文件失败：{}", e2)),
            }
        }
        Err(e) => AcquireLockResult::Error(format!("创建共享锁文件失败：{}", e)),
    }
}

fn try_acquire_shared_lock(
    src_path: &Path,
    active_locks: &Arc<Mutex<HashSet<PathBuf>>>,
) -> AcquireLockResult {
    try_acquire_shared_lock_with_ttl(src_path, LOCK_STALE_SECS, Some(active_locks.clone()))
}

fn refresh_shared_lock(lock_path: &Path) {
    let our_host = current_host_name();
    let our_pid = std::process::id();
    let mut started_at = now_unix_secs();
    if let Ok(raw) = fs::read_to_string(lock_path) {
        if let Ok(info) = serde_json::from_str::<SharedLockInfo>(&raw) {
            if info.host != our_host || info.pid != our_pid {
                return;
            }
            started_at = info.started_at;
        }
    }
    if let Ok(mut f) = OpenOptions::new().write(true).truncate(true).open(lock_path) {
        let info = SharedLockInfo {
            host: our_host,
            pid: our_pid,
            started_at,
            heartbeat_at: now_unix_secs(),
        };
        if let Ok(bytes) = serde_json::to_vec(&info) {
            let _ = f.write_all(&bytes);
            let _ = f.flush();
        }
    }
}

/// 计算不带防冲突编号的基础目标输出路径（供多机抢锁后复核是否已被其他设备产出）
pub fn canonical_base_output_path(
    src_path: &Path,
    root_dir: Option<&Path>,
    settings: &CompressSettings,
) -> Option<PathBuf> {
    let ext = norm_ext(&settings.container);
    let stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let src_parent = src_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if settings.output_mode.eq_ignore_ascii_case("dir") {
        let raw_out = settings.out_dir.trim();
        if raw_out.is_empty() {
            return None;
        }
        let base_out = PathBuf::from(raw_out);
        let target_dir = if settings.preserve_subdirs {
            if let Some(root) = root_dir {
                if let Ok(rel) = src_parent.strip_prefix(root) {
                    if rel.as_os_str().is_empty() {
                        base_out
                    } else {
                        base_out.join(rel)
                    }
                } else {
                    base_out
                }
            } else {
                base_out
            }
        } else {
            base_out
        };
        let cand = target_dir.join(format!("{}.{}", stem, ext));
        if same_path(&src_path.to_string_lossy(), &cand.to_string_lossy()) {
            let safe_stem = format!("{}{}", stem, sanitize_suffix(&settings.suffix));
            return Some(target_dir.join(format!("{}.{}", safe_stem, ext)));
        }
        return Some(cand);
    }

    match settings.source_mode.trim().to_ascii_lowercase().as_str() {
        "replace" => Some(src_parent.join(format!("{}.{}", stem, ext))),
        "subfolder" => {
            let sub = sanitize_path_segment(&settings.subfolder_name, "Compressed");
            Some(src_parent.join(sub).join(format!("{}.{}", stem, ext)))
        }
        _ => {
            let suffix = sanitize_suffix(&settings.suffix);
            Some(src_parent.join(format!("{}{}.{}", stem, suffix, ext)))
        }
    }
}

fn run_single_ffmpeg(
    app: &AppHandle,
    ffmpeg: &Path,
    run_args: &[String],
    log_file: &Path,
    file_key: &str,
    duration: f64,
    cancel_all: &AtomicBool,
    item_cancel: &AtomicBool,
    lock_path: Option<&Path>,
) -> Result<i32, String> {
    let log_fd = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(log_file)
        .ok();
    let stderr_cfg = match log_fd {
        Some(f) => Stdio::from(f),
        None => Stdio::null(),
    };

    let mut child = Command::new(ffmpeg)
        .args(run_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr_cfg)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法启动 ffmpeg：{}", e))?;

    let reader_handle = child.stdout.take().map(|stdout| {
        let app_c = app.clone();
        let file_c = file_key.to_string();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            let mut cur_sec: Option<f64> = None;
            let mut cur_speed = String::new();
            let mut last_pct: i32 = -1;
            let mut last_emit = Instant::now() - Duration::from_secs(1);

            for line_res in reader.lines() {
                let Ok(line) = line_res else { break };
                let Some((k, v)) = line.split_once('=') else { continue };
                let key = k.trim();
                let val = v.trim();
                match key {
                    "out_time_us" | "out_time_ms" => {
                        if let Some(sec) = parse_out_time_us(val) {
                            cur_sec = Some(sec);
                        }
                    }
                    "out_time" => {
                        if let Some(sec) = parse_out_time_hms(val) {
                            cur_sec = Some(sec);
                        }
                    }
                    "speed" => {
                        if !val.is_empty() && !val.eq_ignore_ascii_case("N/A") {
                            cur_speed = val.to_string();
                        }
                    }
                    "progress" => {
                        let is_end = val == "end";
                        if !is_end && val != "continue" {
                            continue;
                        }
                        if duration > 0.0 {
                            if let Some(sec) = cur_sec {
                                let raw = ((sec / duration) * 100.0).round().clamp(1.0, 99.0) as i32;
                                let elapsed_ok = last_emit.elapsed() >= Duration::from_millis(320);
                                if is_end || raw > last_pct || elapsed_ok {
                                    last_pct = last_pct.max(raw);
                                    last_emit = Instant::now();
                                    let eta_secs = parse_speed_factor(&cur_speed).map(|spd| {
                                        let rem = (duration - sec).max(0.0);
                                        (rem / spd).round() as u64
                                    });
                                    let mut msg = format!("{}% · {} / {}", last_pct, fmt_dur(sec), fmt_dur(duration));
                                    if !cur_speed.is_empty() {
                                        msg.push_str(&format!(" · {}", cur_speed));
                                    }
                                    let _ = app_c.emit(
                                        "compress-progress",
                                        CompressProgressPayload {
                                            file: file_c.clone(),
                                            percent: last_pct.max(0) as u32,
                                            out_time: sec,
                                            duration,
                                            speed: cur_speed.clone(),
                                            eta_secs,
                                            stage: "encode".into(),
                                            message: msg,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
    });

    let mut last_heartbeat = Instant::now();
    let exit_code = loop {
        if cancel_all.load(Ordering::Relaxed) || item_cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = reader_handle {
                let _ = h.join();
            }
            return Ok(CODE_CANCELLED);
        }
        if let Some(lp) = lock_path {
            if last_heartbeat.elapsed() >= LOCK_HEARTBEAT_INTERVAL {
                refresh_shared_lock(lp);
                last_heartbeat = Instant::now();
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = reader_handle {
                    let _ = h.join();
                }
                return Err(format!("等待 ffmpeg 失败：{}", e));
            }
        }
    };

    if let Some(h) = reader_handle {
        let _ = h.join();
    }
    Ok(exit_code)
}

fn verify_compressed_output(ffmpeg: &Path, out_path: &Path, expect_dur: f64) -> Result<u64, String> {
    let meta = fs::metadata(out_path).map_err(|_| "输出文件不存在".to_string())?;
    if meta.len() < 1024 {
        return Err("输出文件过小（疑似空文件）".into());
    }
    let probe = crate::concat::probe_with_ffmpeg(ffmpeg, out_path)
        .ok_or_else(|| "无法解析压缩后的视频文件".to_string())?;
    if probe.codec.is_empty() {
        return Err("输出文件缺少视频轨".into());
    }
    if probe.duration <= 0.0 {
        return Err("输出文件时长无效".into());
    }
    if expect_dur > 0.0 {
        let allowed_diff = 5.0_f64.max(expect_dur * 0.05);
        if probe.duration < expect_dur - allowed_diff {
            return Err(format!(
                "时长异常（预期 {}s，实际 {}s，疑似截断）",
                expect_dur.round() as u64,
                probe.duration.round() as u64
            ));
        }
    }
    Ok(meta.len())
}

fn make_tmp_output_path(final_path: &Path, worker_seq: usize) -> PathBuf {
    let dir = final_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = final_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("video");
    let ext = final_path
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let ts = Local::now().format("%H%M%S_%3f");
    dir.join(format!("{}.filmbox_tmp_{}_{}.{}", stem, ts, worker_seq, ext))
}

fn load_history_raw() -> Vec<CompressHistoryEntry> {
    let p = compress_history_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(list) = serde_json::from_str::<Vec<CompressHistoryEntry>>(&raw) {
            return list;
        }
    }
    vec![]
}

fn append_history_entry(entry: CompressHistoryEntry) {
    static HIST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _g = HIST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list = load_history_raw();
    list.insert(0, entry);
    list.truncate(MAX_HISTORY);
    let _ = write_json_atomic(&compress_history_path(), &list);
}

fn builtin_presets() -> Vec<CompressPreset> {
    vec![
        CompressPreset {
            id: "builtin-qsv-av1".into(),
            name: "Arc QSV AV1（推荐 · 质量 26）".into(),
            description: "复刻本地 HandBrake 主力预设：QSV AV1、ICQ 26、MP4 + faststart、AAC 直通/160k".into(),
            builtin: true,
            codec: "av1".into(),
            hw_accel: "qsv".into(),
            quality: 26,
            speed_preset: "quality".into(),
            bit_depth: 8,
            max_resolution: "source".into(),
            max_fps: 0,
            audio_mode: "aac_copy_or_160".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: true,
            extra_args: String::new(),
        },
        CompressPreset {
            id: "builtin-qsv-hevc".into(),
            name: "QSV HEVC (H.265 · 质量 24)".into(),
            description: "硬件 HEVC 编码，兼顾高压缩率与通用播放器兼容性（hvc1 标签）".into(),
            builtin: true,
            codec: "hevc".into(),
            hw_accel: "qsv".into(),
            quality: 24,
            speed_preset: "quality".into(),
            bit_depth: 8,
            max_resolution: "source".into(),
            max_fps: 0,
            audio_mode: "aac_copy_or_160".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: true,
            extra_args: String::new(),
        },
        CompressPreset {
            id: "builtin-nvenc-av1".into(),
            name: "NVIDIA NVENC AV1（RTX 40/50 推荐 · CQ 28）".into(),
            description: "对标 Arc QSV AV1 主力预设：全 GPU CUDA 硬解 + av1_nvenc、p6 画质优先、CQ 28、MP4 + faststart、AAC 直通/160k".into(),
            builtin: true,
            codec: "av1".into(),
            hw_accel: "nvenc".into(),
            quality: 28,
            speed_preset: "quality".into(),
            bit_depth: 8,
            max_resolution: "source".into(),
            max_fps: 0,
            audio_mode: "aac_copy_or_160".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: false,
            extra_args: "-spatial-aq 1".into(),
        },
        CompressPreset {
            id: "builtin-nvenc-hevc".into(),
            name: "NVIDIA NVENC HEVC (RTX 20/30/40 · CQ 26)".into(),
            description: "全 GPU CUDA 硬解 + hevc_nvenc、p6 画质优先、CQ 26、hvc1 标签，不支持 AV1 硬编的 N 卡主力预设".into(),
            builtin: true,
            codec: "hevc".into(),
            hw_accel: "nvenc".into(),
            quality: 26,
            speed_preset: "quality".into(),
            bit_depth: 8,
            max_resolution: "source".into(),
            max_fps: 0,
            audio_mode: "aac_copy_or_160".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: false,
            extra_args: "-spatial-aq 1".into(),
        },
        CompressPreset {
            id: "builtin-small-av1".into(),
            name: "高压缩小体积 (AV1 Q32 · 1080p)".into(),
            description: "极限省空间档位：限制最高 1080p、AV1 质量 32、AAC 128k".into(),
            builtin: true,
            codec: "av1".into(),
            hw_accel: "auto".into(),
            quality: 32,
            speed_preset: "quality".into(),
            bit_depth: 8,
            max_resolution: "1080".into(),
            max_fps: 0,
            audio_mode: "aac_128".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: true,
            extra_args: String::new(),
        },
        CompressPreset {
            id: "builtin-cpu-x264".into(),
            name: "CPU 软编兜底 (x264 CRF 23)".into(),
            description: "不依赖硬件编码器，画质稳定可靠，适合无独显/核显环境".into(),
            builtin: true,
            codec: "h264".into(),
            hw_accel: "cpu".into(),
            quality: 23,
            speed_preset: "balanced".into(),
            bit_depth: 8,
            max_resolution: "source".into(),
            max_fps: 0,
            audio_mode: "aac_copy_or_160".into(),
            container: "mp4".into(),
            faststart: true,
            low_power: false,
            extra_args: String::new(),
        },
    ]
}

fn load_custom_presets() -> Vec<CompressPreset> {
    let p = compress_presets_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(mut list) = serde_json::from_str::<Vec<CompressPreset>>(&raw) {
            for item in &mut list {
                item.builtin = false;
            }
            return list;
        }
    }
    vec![]
}

fn process_one_item(
    app: &AppHandle,
    ffmpeg: &Path,
    caps: &FfmpegCaps,
    item: &CompressProbeItem,
    plan: &PlannedPathItem,
    settings: &CompressSettings,
    preset_name: &str,
    worker_seq: usize,
    cancel_all: &AtomicBool,
    item_cancel: &AtomicBool,
    active_tmp_files: &Mutex<HashSet<PathBuf>>,
    active_lock_files: &Arc<Mutex<HashSet<PathBuf>>>,
) -> CompressItemPayload {
    let started = Instant::now();
    let src_path = PathBuf::from(&item.file);
    let src_size = fs::metadata(&src_path).map(|m| m.len()).unwrap_or(item.size);
    let has_svtav1 = caps.encoders.contains("libsvtav1");

    let fail_res = |msg: String| CompressItemPayload {
        file: item.file.clone(),
        status: "failed".into(),
        out_path: plan.out_path.clone(),
        src_size,
        out_size: 0,
        saved_bytes: 0,
        saved_percent: 0.0,
        elapsed_secs: started.elapsed().as_secs_f64(),
        used_encoder: String::new(),
        trashed_source: false,
        message: msg,
    };

    if cancel_all.load(Ordering::Relaxed) || item_cancel.load(Ordering::Relaxed) {
        return CompressItemPayload {
            status: "cancelled".into(),
            message: "已取消".into(),
            ..fail_res(String::new())
        };
    }

    if plan.will_skip {
        return CompressItemPayload {
            status: "skipped".into(),
            message: if plan.conflict_note.is_empty() {
                "已存在，跳过".into()
            } else {
                plan.conflict_note.clone()
            },
            ..fail_res(String::new())
        };
    }

    if plan.out_path.trim().is_empty() {
        return fail_res(if plan.conflict_note.is_empty() {
            "输出路径无效".into()
        } else {
            plan.conflict_note.clone()
        });
    }

    if !src_path.is_file() {
        if settings.shared_lock {
            return CompressItemPayload {
                status: "skipped".into(),
                message: "源文件已不存在（可能已由其他设备处理）".into(),
                ..fail_res(String::new())
            };
        }
        return fail_res("源文件不存在或已被移动".into());
    }

    let _shared_lock_guard: Option<SharedLockGuard> = if settings.shared_lock {
        match try_acquire_shared_lock(&src_path, active_lock_files) {
            AcquireLockResult::Acquired(g) => Some(g),
            AcquireLockResult::Busy(holder) => {
                return CompressItemPayload {
                    status: "skipped".into(),
                    message: format!("已被其他设备占用（{} 正在压缩）", holder),
                    ..fail_res(String::new())
                };
            }
            AcquireLockResult::Error(msg) => return fail_res(msg),
        }
    } else {
        None
    };

    // 抢锁成功后再次核对源文件和基础目标路径，防止排队期间其他设备刚完成同一任务
    if settings.shared_lock {
        if !src_path.is_file() {
            return CompressItemPayload {
                status: "skipped".into(),
                message: "源文件已不存在（可能已由其他设备处理）".into(),
                ..fail_res(String::new())
            };
        }
        if !plan.will_replace && !settings.conflict_policy.eq_ignore_ascii_case("overwrite") {
            let root = item.root_dir.as_deref().map(Path::new);
            if let Some(base_out) = canonical_base_output_path(&src_path, root, settings) {
                let base_out_str = base_out.to_string_lossy().to_string();
                let existing_sz = fs::metadata(&base_out).map(|m| m.len()).unwrap_or(0);
                if existing_sz >= 1024 && !same_path(&item.file, &base_out_str) {
                    return CompressItemPayload {
                        status: "skipped".into(),
                        out_path: base_out_str,
                        message: "目标文件已生成（已由其他设备完成），跳过".into(),
                        ..fail_res(String::new())
                    };
                }
            }
        }
    }

    let lock_path_opt = _shared_lock_guard.as_ref().map(|g| g.path.as_path());

    let final_path = PathBuf::from(&plan.out_path);
    if let Some(parent) = final_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                return fail_res(format!("创建输出目录失败：{}", e));
            }
        }
    }

    if let Some(free) = query_free_disk_space(&final_path) {
        if free < MIN_FREE_DISK_BYTES {
            return fail_res(format!(
                "输出磁盘剩余空间不足 2 GB（当前可用 {}），已暂停该任务",
                fmt_size(free)
            ));
        }
    }

    let codec = norm_codec(&settings.codec);
    let _ = app.emit(
        "compress-progress",
        CompressProgressPayload {
            file: item.file.clone(),
            percent: 0,
            out_time: 0.0,
            duration: item.duration,
            speed: String::new(),
            eta_secs: None,
            stage: "prepare".into(),
            message: "准备编码器…".into(),
        },
    );

    let chosen_accel = resolve_hw_accel(ffmpeg, &settings.hw_accel, codec, caps);
    let hw_encoder = encoder_name_for(chosen_accel, codec, has_svtav1).to_string();
    let mut used_encoder = hw_encoder.clone();
    let tmp_path = make_tmp_output_path(&final_path, worker_seq);

    if let Ok(mut set) = active_tmp_files.lock() {
        set.insert(tmp_path.clone());
    }

    let log_dir = compress_temp_root();
    let _ = fs::create_dir_all(&log_dir);
    let log_stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
    let log_file = log_dir.join(format!("job_{}_{}.log", log_stamp, worker_seq));
    let hw_swdec_log_file = log_dir.join(format!("job_{}_{}_swdec.log", log_stamp, worker_seq));
    let cpu_log_file = log_dir.join(format!("job_{}_{}_cpu.log", log_stamp, worker_seq));

    let cleanup_tmp_and_log = || {
        if let Ok(mut set) = active_tmp_files.lock() {
            set.remove(&tmp_path);
        }
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_file(&log_file);
        let _ = fs::remove_file(&hw_swdec_log_file);
        let _ = fs::remove_file(&cpu_log_file);
    };

    let try_hwdec = can_use_hwdec(chosen_accel, item, settings);
    let args = build_compress_args_with_hwdec(
        &src_path,
        item,
        settings,
        chosen_accel,
        has_svtav1,
        &tmp_path,
        try_hwdec,
    );
    let mut exit_code = match run_single_ffmpeg(
        app,
        ffmpeg,
        &args,
        &log_file,
        &item.file,
        item.duration,
        cancel_all,
        item_cancel,
        lock_path_opt,
    ) {
        Ok(c) => c,
        Err(e) => {
            cleanup_tmp_and_log();
            return fail_res(e);
        }
    };

    // 若全 GPU 硬件解码失败且未被取消，先回退到「CPU 解码 + GPU 硬编」重试一次
    if try_hwdec
        && exit_code != CODE_CANCELLED
        && exit_code != 0
        && !cancel_all.load(Ordering::Relaxed)
        && !item_cancel.load(Ordering::Relaxed)
    {
        let hwdec_raw = fs::read_to_string(&log_file).unwrap_or_default();
        let _ = fs::remove_file(&tmp_path);
        let accel_label = chosen_accel.to_ascii_uppercase();
        let _ = app.emit(
            "compress-progress",
            CompressProgressPayload {
                file: item.file.clone(),
                percent: 0,
                out_time: 0.0,
                duration: item.duration,
                speed: String::new(),
                eta_secs: None,
                stage: "prepare".into(),
                message: format!(
                    "{} 硬件解码不兼容，自动切换 CPU 解码 + GPU 硬编重试…",
                    accel_label
                ),
            },
        );
        let swdec_args = build_compress_args_with_hwdec(
            &src_path,
            item,
            settings,
            chosen_accel,
            has_svtav1,
            &tmp_path,
            false,
        );
        exit_code = match run_single_ffmpeg(
            app,
            ffmpeg,
            &swdec_args,
            &hw_swdec_log_file,
            &item.file,
            item.duration,
            cancel_all,
            item_cancel,
            lock_path_opt,
        ) {
            Ok(c) => c,
            Err(e) => {
                cleanup_tmp_and_log();
                return fail_res(e);
            }
        };
        if exit_code != 0 && exit_code != CODE_CANCELLED {
            let swdec_raw = fs::read_to_string(&hw_swdec_log_file).unwrap_or_default();
            let merged_hw_log = format!(
                "=== {} 全硬件管线阶段 ({}) 失败 ===\n{}\n\n=== CPU 解码 + GPU 硬编阶段 ({}) 失败，退出码 {} ===\n{}\n",
                accel_label,
                hw_encoder,
                hwdec_raw.trim(),
                hw_encoder,
                exit_code,
                swdec_raw.trim()
            );
            let _ = fs::write(&log_file, merged_hw_log);
        }
    }

    // 仅在显式开启「硬件失败自动回退 CPU 软编」且未被取消时重试，并保留独立日志
    let cancelled_now = cancel_all.load(Ordering::Relaxed) || item_cancel.load(Ordering::Relaxed);
    let mut hw_fail_info: Option<(String, i32, String, String)> = None;
    if should_fallback_to_cpu(settings, chosen_accel, exit_code, cancelled_now) {
        let hw_raw = fs::read_to_string(&log_file).unwrap_or_default();
        let hw_tail = extract_log_tail_from_str(&hw_raw, 3);
        hw_fail_info = Some((hw_encoder.clone(), exit_code, hw_tail, hw_raw));

        let _ = fs::remove_file(&tmp_path);
        let cpu_enc = encoder_name_for("cpu", codec, has_svtav1);
        used_encoder = cpu_enc.to_string();
        let _ = app.emit(
            "compress-progress",
            CompressProgressPayload {
                file: item.file.clone(),
                percent: 0,
                out_time: 0.0,
                duration: item.duration,
                speed: String::new(),
                eta_secs: None,
                stage: "prepare".into(),
                message: format!(
                    "硬件编码 ({}) 失败（退出码 {}），自动切换 {} 重试…",
                    hw_encoder, exit_code, cpu_enc
                ),
            },
        );
        let cpu_args = build_compress_args(&src_path, item, settings, "cpu", has_svtav1, &tmp_path);
        exit_code = match run_single_ffmpeg(
            app,
            ffmpeg,
            &cpu_args,
            &cpu_log_file,
            &item.file,
            item.duration,
            cancel_all,
            item_cancel,
            lock_path_opt,
        ) {
            Ok(c) => c,
            Err(e) => {
                cleanup_tmp_and_log();
                return fail_res(e);
            }
        };
    }

    if exit_code == CODE_CANCELLED
        || cancel_all.load(Ordering::Relaxed)
        || item_cancel.load(Ordering::Relaxed)
    {
        cleanup_tmp_and_log();
        return CompressItemPayload {
            status: "cancelled".into(),
            used_encoder,
            message: "已取消".into(),
            ..fail_res(String::new())
        };
    }

    if exit_code != 0 {
        let (err_summary, saved_log) = if let Some((hw_enc, hw_code, hw_tail, hw_raw)) = hw_fail_info {
            let cpu_raw = fs::read_to_string(&cpu_log_file).unwrap_or_default();
            let cpu_tail = extract_log_tail_from_str(&cpu_raw, 3);
            let combined = compose_fallback_error_log(
                &hw_enc,
                hw_code,
                &hw_raw,
                &used_encoder,
                exit_code,
                &cpu_raw,
            );
            let _ = fs::write(&log_file, combined);
            let saved = keep_error_log(&log_file, &item.base);
            let hw_part = if hw_tail.is_empty() {
                format!("硬件编码 ({}) 失败（退出码 {}）", hw_enc, hw_code)
            } else {
                format!(
                    "硬件编码 ({}) 失败（退出码 {}）：{}",
                    hw_enc,
                    hw_code,
                    hw_tail.chars().take(120).collect::<String>()
                )
            };
            let cpu_part = if cpu_tail.is_empty() {
                format!("CPU 回退 ({}) 失败（退出码 {}）", used_encoder, exit_code)
            } else {
                format!(
                    "CPU 回退 ({}) 失败（退出码 {}）：{}",
                    used_encoder,
                    exit_code,
                    cpu_tail.chars().take(120).collect::<String>()
                )
            };
            (format!("{}；{}", hw_part, cpu_part), saved)
        } else {
            let tail = extract_log_tail(&log_file, 3);
            let saved = keep_error_log(&log_file, &item.base);
            let prefix = if chosen_accel != "cpu" {
                format!("硬件编码 ({}) 失败（退出码 {}）", used_encoder, exit_code)
            } else {
                format!("编码 ({}) 失败（退出码 {}）", used_encoder, exit_code)
            };
            let summary = if tail.is_empty() {
                prefix
            } else {
                format!("{}：{}", prefix, tail.chars().take(240).collect::<String>())
            };
            (summary, saved)
        };
        cleanup_tmp_and_log();
        return fail_res(format!(
            "{}{}",
            err_summary,
            match saved_log {
                Some(p) => format!("（日志：{}）", p.display()),
                None => String::new(),
            }
        ));
    }

    let _ = app.emit(
        "compress-progress",
        CompressProgressPayload {
            file: item.file.clone(),
            percent: 99,
            out_time: item.duration,
            duration: item.duration,
            speed: String::new(),
            eta_secs: Some(0),
            stage: "verify".into(),
            message: "校验输出文件完整性…".into(),
        },
    );

    let out_size = match verify_compressed_output(ffmpeg, &tmp_path, item.duration) {
        Ok(sz) => sz,
        Err(reason) => {
            cleanup_tmp_and_log();
            return fail_res(format!("校验失败：{}", reason));
        }
    };

    let _ = app.emit(
        "compress-progress",
        CompressProgressPayload {
            file: item.file.clone(),
            percent: 99,
            out_time: item.duration,
            duration: item.duration,
            speed: String::new(),
            eta_secs: Some(0),
            stage: "finalize".into(),
            message: "正在落盘…".into(),
        },
    );

    let mut trashed_source = false;

    if plan.will_replace {
        // 安全替换原文件：先将源文件移入回收站，再原子重命名临时文件到目标路径
        let rc = shell_recycle_paths(&[src_path.as_path()]);
        if rc != 0 || src_path.exists() {
            cleanup_tmp_and_log();
            return fail_res("无法将原文件移入回收站（可能被占用或位于不支持回收站的位置），已保留原文件".into());
        }
        trashed_source = true;
        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            cleanup_tmp_and_log();
            return fail_res(format!("原片已移入回收站，但落盘新文件失败：{}", e));
        }
    } else {
        if settings.conflict_policy.eq_ignore_ascii_case("overwrite") && final_path.exists() {
            if let Err(e) = fs::remove_file(&final_path) {
                cleanup_tmp_and_log();
                return fail_res(format!("无法覆盖已有目标文件：{}", e));
            }
        }
        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            cleanup_tmp_and_log();
            return fail_res(format!("保存输出文件失败：{}", e));
        }

        // 指定输出文件夹且勾选「完成后将源文件移入回收站」
        if settings.output_mode.eq_ignore_ascii_case("dir")
            && settings.trash_source_after
            && !same_path(&item.file, &plan.out_path)
        {
            let rc = shell_recycle_paths(&[src_path.as_path()]);
            if rc == 0 && !src_path.exists() {
                trashed_source = true;
            }
        }
    }

    if let Ok(mut set) = active_tmp_files.lock() {
        set.remove(&tmp_path);
    }
    let _ = fs::remove_file(&log_file);
    let _ = fs::remove_file(&hw_swdec_log_file);
    let _ = fs::remove_file(&cpu_log_file);

    let elapsed_secs = started.elapsed().as_secs_f64();
    let saved_bytes = src_size as i64 - out_size as i64;
    let saved_percent = if src_size > 0 {
        (saved_bytes as f64 / src_size as f64) * 100.0
    } else {
        0.0
    };

    let now = Local::now();
    let out_name = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output.mp4")
        .to_string();
    append_history_entry(CompressHistoryEntry {
        id: format!("{}_{}", now.timestamp_millis(), worker_seq),
        ts: now.timestamp_millis(),
        time_str: now.format("%Y-%m-%d %H:%M:%S").to_string(),
        src_name: item.base.clone(),
        out_name,
        out_path: final_path.to_string_lossy().to_string(),
        src_size,
        out_size,
        saved_bytes,
        saved_percent,
        duration: item.duration,
        elapsed_secs,
        used_encoder: used_encoder.clone(),
        preset_name: preset_name.to_string(),
        exists: true,
    });

    let _ = app.emit(
        "compress-progress",
        CompressProgressPayload {
            file: item.file.clone(),
            percent: 100,
            out_time: item.duration,
            duration: item.duration,
            speed: String::new(),
            eta_secs: Some(0),
            stage: "done".into(),
            message: format!(
                "{} → {} ({:+.0}%)",
                fmt_size(src_size),
                fmt_size(out_size),
                -saved_percent
            ),
        },
    );

    CompressItemPayload {
        file: item.file.clone(),
        status: "done".into(),
        out_path: final_path.to_string_lossy().to_string(),
        src_size,
        out_size,
        saved_bytes,
        saved_percent,
        elapsed_secs,
        used_encoder,
        trashed_source,
        message: if trashed_source {
            "完成（原文件已进回收站）".into()
        } else {
            "完成".into()
        },
    }
}

// ============================================================================
// Tauri Commands
// ============================================================================

#[tauri::command]
pub fn vc_compress_get_config() -> CompressSettings {
    let p = compress_config_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(cfg) = serde_json::from_str::<CompressSettings>(&raw) {
            return cfg;
        }
    }
    CompressSettings::default()
}

#[tauri::command]
pub fn vc_compress_set_config(cfg: CompressSettings) -> Result<(), String> {
    write_json_atomic(&compress_config_path(), &cfg)
}

#[tauri::command]
pub fn vc_compress_get_presets() -> Vec<CompressPreset> {
    let mut all = builtin_presets();
    all.extend(load_custom_presets());
    all
}

#[tauri::command]
pub fn vc_compress_save_preset(mut preset: CompressPreset) -> Result<Vec<CompressPreset>, String> {
    let name = preset.name.trim().to_string();
    if name.is_empty() {
        return Err("预设名称不能为空".into());
    }
    preset.name = name;
    preset.builtin = false;
    if preset.id.trim().is_empty() || preset.id.starts_with("builtin-") {
        preset.id = format!("custom-{}", Local::now().timestamp_millis());
    }

    let mut custom = load_custom_presets();
    if let Some(pos) = custom.iter().position(|x| x.id == preset.id) {
        custom[pos] = preset;
    } else {
        custom.push(preset);
    }
    write_json_atomic(&compress_presets_path(), &custom)?;

    let mut all = builtin_presets();
    all.extend(custom);
    Ok(all)
}

#[tauri::command]
pub fn vc_compress_delete_preset(id: String) -> Result<Vec<CompressPreset>, String> {
    if id.starts_with("builtin-") {
        return Err("内置预设不能删除".into());
    }
    let mut custom = load_custom_presets();
    custom.retain(|p| p.id != id);
    write_json_atomic(&compress_presets_path(), &custom)?;

    let mut all = builtin_presets();
    all.extend(custom);
    Ok(all)
}

#[tauri::command]
pub async fn vc_compress_status(
    ffmpeg_source: Option<String>,
    custom_ffmpeg_path: Option<String>,
    hw_accel: Option<String>,
    codec: Option<String>,
) -> CompressEnvStatus {
    tauri::async_runtime::spawn_blocking(move || {
        let src = ffmpeg_source.unwrap_or_else(default_ffmpeg_source);
        let custom = custom_ffmpeg_path.unwrap_or_default();
        let req_accel = hw_accel.unwrap_or_else(default_hw_accel);
        let req_codec = codec.unwrap_or_else(default_codec);

        let ffmpeg = match resolve_ffmpeg(&src, &custom) {
            Ok(p) => p,
            Err(reason) => {
                return CompressEnvStatus {
                    available: false,
                    ffmpeg_source: src,
                    ffmpeg_path: String::new(),
                    version: String::new(),
                    hw_encoders: vec![],
                    resolved_accel: "cpu".into(),
                    has_svtav1: false,
                    reason,
                };
            }
        };

        let caps = query_ffmpeg_caps(&ffmpeg);
        let has_svtav1 = caps.encoders.contains("libsvtav1");

        let mut hw_encoders = Vec::new();
        for (accel, c) in [
            ("qsv", "av1"),
            ("qsv", "hevc"),
            ("qsv", "h264"),
            ("nvenc", "av1"),
            ("nvenc", "hevc"),
            ("nvenc", "h264"),
            ("amf", "av1"),
            ("amf", "hevc"),
            ("amf", "h264"),
        ] {
            if probe_hw_encoder(&ffmpeg, accel, c, &caps) {
                hw_encoders.push(encoder_name_for(accel, c, has_svtav1).to_string());
            }
        }

        let resolved_accel = resolve_hw_accel(&ffmpeg, &req_accel, norm_codec(&req_codec), &caps).to_string();

        CompressEnvStatus {
            available: true,
            ffmpeg_source: src,
            ffmpeg_path: ffmpeg.to_string_lossy().to_string(),
            version: caps.version,
            hw_encoders,
            resolved_accel,
            has_svtav1,
            reason: String::new(),
        }
    })
    .await
    .unwrap_or_else(|e| CompressEnvStatus {
        available: false,
        ffmpeg_source: "bundled".into(),
        ffmpeg_path: String::new(),
        version: String::new(),
        hw_encoders: vec![],
        resolved_accel: "cpu".into(),
        has_svtav1: false,
        reason: e.to_string(),
    })
}

#[tauri::command]
pub async fn vc_compress_pick_ffmpeg() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("选择 ffmpeg.exe")
            .add_filter("FFmpeg 可执行文件", &["exe"])
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn vc_compress_scan_paths(
    paths: Vec<String>,
    recursive: bool,
    ffmpeg_source: Option<String>,
    custom_ffmpeg_path: Option<String>,
) -> ScanPathsResult {
    tauri::async_runtime::spawn_blocking(move || {
        let src = ffmpeg_source.unwrap_or_else(default_ffmpeg_source);
        let custom = custom_ffmpeg_path.unwrap_or_default();
        let ffmpeg = match resolve_ffmpeg(&src, &custom) {
            Ok(p) => p,
            Err(err) => {
                return ScanPathsResult {
                    ok: false,
                    items: vec![],
                    skipped_non_video: 0,
                    error: err,
                };
            }
        };

        let (files, skipped_non_video) = collect_videos_from_paths(&paths, recursive);
        if files.is_empty() {
            return ScanPathsResult {
                ok: false,
                items: vec![],
                skipped_non_video,
                error: "未检测到可压缩的视频文件".into(),
            };
        }

        let items = probe_compress_parallel(&ffmpeg, &files);
        ScanPathsResult {
            ok: true,
            items,
            skipped_non_video,
            error: String::new(),
        }
    })
    .await
    .unwrap_or_else(|e| ScanPathsResult {
        ok: false,
        items: vec![],
        skipped_non_video: 0,
        error: e.to_string(),
    })
}

#[tauri::command]
pub fn vc_compress_preview_paths(
    items: Vec<CompressProbeItem>,
    settings: CompressSettings,
) -> Vec<PlannedPathItem> {
    preview_batch_paths(&items, &settings)
}

#[tauri::command]
pub fn vc_compress_cancel_item(state: State<'_, CompressState>, file: String) -> bool {
    let Ok(guard) = state.active.lock() else {
        return false;
    };
    let Some(batch) = guard.as_ref() else {
        return false;
    };
    let Ok(map) = batch.item_cancels.lock() else {
        return false;
    };
    if let Some(flag) = map.get(&file.to_lowercase()) {
        flag.store(true, Ordering::Relaxed);
        true
    } else {
        false
    }
}

#[tauri::command]
pub fn vc_compress_cancel_all(state: State<'_, CompressState>) -> bool {
    let Ok(guard) = state.active.lock() else {
        return false;
    };
    match guard.as_ref() {
        Some(batch) => {
            batch.cancel_all.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

#[tauri::command]
pub async fn vc_compress_start(
    app: AppHandle,
    state: State<'_, CompressState>,
    req: CompressStartRequest,
) -> Result<CompressDonePayload, String> {
    if req.items.is_empty() {
        return Err("请先添加要压缩的视频文件".into());
    }
    if req.settings.output_mode.eq_ignore_ascii_case("dir")
        && req.settings.out_dir.trim().is_empty()
    {
        return Err("请先选择输出文件夹".into());
    }

    let ffmpeg = resolve_ffmpeg(&req.settings.ffmpeg_source, &req.settings.custom_ffmpeg_path)?;

    let cancel_all = Arc::new(AtomicBool::new(false));
    let item_cancels_map: HashMap<String, Arc<AtomicBool>> = req
        .items
        .iter()
        .map(|it| (it.file.to_lowercase(), Arc::new(AtomicBool::new(false))))
        .collect();
    let item_cancels = Arc::new(Mutex::new(item_cancels_map));
    let active_tmp_files = Arc::new(Mutex::new(HashSet::new()));
    let active_lock_files = Arc::new(Mutex::new(HashSet::new()));

    {
        let mut guard = state.active.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("已有视频压缩任务正在进行中".into());
        }
        *guard = Some(ActiveCompressBatch {
            cancel_all: cancel_all.clone(),
            item_cancels: item_cancels.clone(),
            active_tmp_files: active_tmp_files.clone(),
            active_lock_files: active_lock_files.clone(),
        });
    }
    let _batch_guard = CompressBatchGuard { app: app.clone() };

    let app_run = app.clone();
    let job_res = tauri::async_runtime::spawn_blocking(move || -> CompressDonePayload {
        let _sleep_guard = SleepInhibitGuard::acquire();
        let batch_start = Instant::now();
        let caps = query_ffmpeg_caps(&ffmpeg);
        let plans = preview_batch_paths(&req.items, &req.settings);
        let jobs: Vec<(usize, CompressProbeItem, PlannedPathItem)> = req
            .items
            .into_iter()
            .zip(plans)
            .enumerate()
            .map(|(idx, (it, pl))| (idx, it, pl))
            .collect();

        let total = jobs.len();
        let concurrency = req.settings.concurrency.clamp(1, 5).min(total.max(1));
        let next_idx = AtomicUsize::new(0);
        let results: Mutex<Vec<CompressItemPayload>> = Mutex::new(Vec::with_capacity(total));
        let preset_name = if req.preset_name.trim().is_empty() {
            req.settings.active_preset_id.clone()
        } else {
            req.preset_name.clone()
        };

        std::thread::scope(|s| {
            for _ in 0..concurrency {
                s.spawn(|| loop {
                    if cancel_all.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= jobs.len() {
                        break;
                    }
                    let (seq, ref item, ref plan) = jobs[idx];
                    let item_flag = item_cancels
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&item.file.to_lowercase()).cloned())
                        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

                    let res = process_one_item(
                        &app_run,
                        &ffmpeg,
                        &caps,
                        item,
                        plan,
                        &req.settings,
                        &preset_name,
                        seq,
                        &cancel_all,
                        &item_flag,
                        &active_tmp_files,
                        &active_lock_files,
                    );
                    let _ = app_run.emit("compress-item", &res);
                    if let Ok(mut guard) = results.lock() {
                        guard.push(res);
                    }
                });
            }
        });

        let collected = results.into_inner().unwrap_or_default();
        let mut done_count = 0usize;
        let mut failed_count = 0usize;
        let mut skipped_count = 0usize;
        let mut cancelled_count = 0usize;
        let mut total_src_bytes = 0u64;
        let mut total_out_bytes = 0u64;

        for r in &collected {
            match r.status.as_str() {
                "done" => {
                    done_count += 1;
                    total_src_bytes = total_src_bytes.saturating_add(r.src_size);
                    total_out_bytes = total_out_bytes.saturating_add(r.out_size);
                }
                "failed" => failed_count += 1,
                "skipped" => skipped_count += 1,
                "cancelled" => cancelled_count += 1,
                _ => {}
            }
        }
        let was_cancelled = cancel_all.load(Ordering::Relaxed);
        if was_cancelled && collected.len() < total {
            cancelled_count += total - collected.len();
        }
        let total_saved_bytes = total_src_bytes as i64 - total_out_bytes as i64;
        let elapsed_secs = batch_start.elapsed().as_secs_f64();

        let message = if was_cancelled {
            format!(
                "已停止队列：完成 {} 个，已取消 {} 个，失败 {} 个",
                done_count, cancelled_count, failed_count
            )
        } else if total_src_bytes > 0 && done_count > 0 {
            let pct = (total_saved_bytes as f64 / total_src_bytes as f64) * 100.0;
            format!(
                "压缩完成：成功 {} / {}，{} → {}（{:+.1}%）",
                done_count,
                total,
                fmt_size(total_src_bytes),
                fmt_size(total_out_bytes),
                -pct
            )
        } else {
            format!(
                "处理结束：成功 {}，跳过 {}，失败 {}，取消 {}",
                done_count, skipped_count, failed_count, cancelled_count
            )
        };

        let payload = CompressDonePayload {
            ok: !was_cancelled && failed_count == 0,
            cancelled: was_cancelled,
            total,
            done_count,
            failed_count,
            skipped_count,
            cancelled_count,
            total_src_bytes,
            total_out_bytes,
            total_saved_bytes,
            elapsed_secs,
            message,
        };
        let _ = app_run.emit("compress-done", &payload);
        payload
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(job_res)
}

#[tauri::command]
pub fn vc_compress_get_history() -> Vec<CompressHistoryEntry> {
    let mut list = load_history_raw();
    list.truncate(MAX_HISTORY);
    for e in &mut list {
        e.exists = Path::new(&e.out_path).is_file();
    }
    list
}

#[tauri::command]
pub fn vc_compress_delete_history(id: String) -> Vec<CompressHistoryEntry> {
    let mut list = load_history_raw();
    list.retain(|e| e.id != id);
    list.truncate(MAX_HISTORY);
    let _ = write_json_atomic(&compress_history_path(), &list);
    for e in &mut list {
        e.exists = Path::new(&e.out_path).is_file();
    }
    list
}

#[tauri::command]
pub fn vc_compress_clear_history() -> Result<(), String> {
    write_json_atomic(&compress_history_path(), &Vec::<CompressHistoryEntry>::new())
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(file: &str, root: Option<&str>) -> CompressProbeItem {
        CompressProbeItem {
            id: file.to_lowercase(),
            file: file.into(),
            base: Path::new(file)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("video.mp4")
                .into(),
            root_dir: root.map(str::to_string),
            size: 1_500_000_000,
            codec: "h264".into(),
            profile: "High".into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 29.97,
            duration: 1800.0,
            bitrate_kbps: 6500,
            has_audio: true,
            audio_codec: "aac".into(),
            sample_rate: 48000,
            channels: 2,
            codec_label: "h264 1920x1080".into(),
            suitability: "recommended".into(),
            suitability_label: "推荐压缩".into(),
            suitability_tip: "".into(),
        }
    }

    #[test]
    fn test_plan_output_source_suffix_replace_subfolder() {
        let dir = std::env::temp_dir().join(format!("filmbox_cmp_path_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("MIDE-974.mp4");
        fs::write(&src, b"dummy").unwrap();

        // 1) 默认源目录 + 追加后缀
        let mut s = CompressSettings::default();
        let mut reserved = HashSet::new();
        let p1 = plan_output_path(&src, None, &s, &mut reserved);
        assert_eq!(PathBuf::from(&p1.out_path), dir.join("MIDE-974_av1.mp4"));
        assert!(!p1.will_replace);
        assert!(!p1.will_skip);

        // 2) 同批次撞名自动编号
        let p2 = plan_output_path(&src, None, &s, &mut reserved);
        assert_eq!(PathBuf::from(&p2.out_path), dir.join("MIDE-974_av1 (1).mp4"));

        // 3) 源目录 + 安全替换原文件
        s.source_mode = "replace".into();
        let mut reserved_rep = HashSet::new();
        let p_rep = plan_output_path(&src, None, &s, &mut reserved_rep);
        assert_eq!(PathBuf::from(&p_rep.out_path), src);
        assert!(p_rep.will_replace);

        // 4) 源目录 + 子文件夹
        s.source_mode = "subfolder".into();
        s.subfolder_name = "Compressed".into();
        let mut reserved_sub = HashSet::new();
        let p_sub = plan_output_path(&src, None, &s, &mut reserved_sub);
        assert_eq!(
            PathBuf::from(&p_sub.out_path),
            dir.join("Compressed").join("MIDE-974.mp4")
        );
        assert!(!p_sub.will_replace);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_plan_output_dir_preserve_subdirs_and_conflicts() {
        let root = std::env::temp_dir().join(format!("filmbox_cmp_dir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src_root = root.join("src");
        let nested = src_root.join("ActorA").join("2026");
        let out_root = root.join("out");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(out_root.join("ActorA").join("2026")).unwrap();

        let src_file = nested.join("clip.mkv");
        fs::write(&src_file, b"src").unwrap();
        let existing_target = out_root.join("ActorA").join("2026").join("clip.mp4");
        fs::write(&existing_target, b"existing").unwrap();

        let mut s = CompressSettings::default();
        s.output_mode = "dir".into();
        s.out_dir = out_root.to_string_lossy().to_string();
        s.preserve_subdirs = true;
        s.conflict_policy = "rename".into();
        s.container = "mp4".into();

        let mut reserved = HashSet::new();
        let p_ren = plan_output_path(&src_file, Some(&src_root), &s, &mut reserved);
        assert_eq!(
            PathBuf::from(&p_ren.out_path),
            out_root.join("ActorA").join("2026").join("clip (1).mp4")
        );
        assert!(!p_ren.will_skip);

        // 平铺模式
        s.preserve_subdirs = false;
        let mut reserved_flat = HashSet::new();
        let p_flat = plan_output_path(&src_file, Some(&src_root), &s, &mut reserved_flat);
        assert_eq!(PathBuf::from(&p_flat.out_path), out_root.join("clip.mp4"));

        // skip 策略
        s.preserve_subdirs = true;
        s.conflict_policy = "skip".into();
        let mut reserved_skip = HashSet::new();
        let p_skip = plan_output_path(&src_file, Some(&src_root), &s, &mut reserved_skip);
        assert!(p_skip.will_skip);

        // overwrite 策略
        s.conflict_policy = "overwrite".into();
        let mut reserved_ow = HashSet::new();
        let p_ow = plan_output_path(&src_file, Some(&src_root), &s, &mut reserved_ow);
        assert_eq!(PathBuf::from(&p_ow.out_path), existing_target);
        assert!(!p_ow.will_skip);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_suitability_evaluation() {
        assert_eq!(evaluate_suitability("av1", 1080, 1920, 6000).0, "already_av1");
        assert_eq!(evaluate_suitability("h264", 1080, 1920, 1500).0, "low_bitrate");
        assert_eq!(evaluate_suitability("h264", 1080, 1920, 6500).0, "recommended");
        assert_eq!(evaluate_suitability("mpeg4", 480, 720, 1200).0, "recommended");
        assert_eq!(evaluate_suitability("hevc", 1080, 1920, 3000).0, "normal");
    }

    #[test]
    fn test_build_compress_args_qsv_and_cpu_and_extra() {
        let mut s = CompressSettings::default();
        let item = sample_item(r"H:\ToCompress\MIDE-974.mp4", None);
        let out = Path::new(r"H:\Compressed\MIDE-974.tmp.mp4");

        // QSV AV1 8bit（H.264 8bit 源默认启用 QSV 全 GPU 管线：-hwaccel qsv + vpp_qsv=format=nv12）
        let qsv_args = build_compress_args(Path::new(&item.file), &item, &s, "qsv", false, out);
        assert!(!qsv_args.iter().any(|a| a.contains("hwupload")));
        assert!(qsv_args.windows(2).any(|w| w == ["-hwaccel", "qsv"]));
        assert!(qsv_args
            .windows(2)
            .any(|w| w == ["-hwaccel_output_format", "qsv"]));
        assert!(qsv_args
            .windows(2)
            .any(|w| w == ["-vf", "vpp_qsv=format=nv12"]));
        assert!(!qsv_args.iter().any(|a| a == "-pix_fmt"));
        assert!(qsv_args.windows(2).any(|w| w == ["-c:v", "av1_qsv"]));
        assert!(qsv_args.windows(2).any(|w| w == ["-global_quality", "26"]));
        assert!(qsv_args.windows(2).any(|w| w == ["-low_power", "1"]));
        assert!(qsv_args.windows(2).any(|w| w == ["-c:a", "copy"]));
        assert!(qsv_args.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        // QSV 显式关闭 hwdec 时走 CPU 解码 + GPU 硬编回退路径
        let qsv_swdec_args = build_compress_args_with_hwdec(
            Path::new(&item.file),
            &item,
            &s,
            "qsv",
            false,
            out,
            false,
        );
        assert!(!qsv_swdec_args.iter().any(|a| a == "-hwaccel"));
        assert!(qsv_swdec_args.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(qsv_swdec_args.windows(2).any(|w| w == ["-c:v", "av1_qsv"]));

        // 10bit + 1080p 限制（4K HEVC 源触发 QSV vpp_qsv 缩放） + HEVC MP4 hvc1
        let mut item_4k = sample_item(r"H:\4k.mkv", None);
        item_4k.codec = "hevc".into();
        item_4k.pix_fmt = "yuv420p10le".into();
        item_4k.width = 3840;
        item_4k.height = 2160;
        item_4k.channels = 6;
        s.codec = "hevc".into();
        s.bit_depth = 10;
        s.max_resolution = "1080".into();
        s.max_fps = 30; // 29.97 <= 30.5 -> 不触发强制重采样；若 60fps 源则触发
        let hevc_args = build_compress_args(Path::new(&item_4k.file), &item_4k, &s, "qsv", false, out);
        assert!(hevc_args.windows(2).any(|w| w == ["-c:v", "hevc_qsv"]));
        assert!(hevc_args.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(hevc_args.windows(2).any(|w| w == ["-b:a", "160k"]));
        assert!(hevc_args
            .windows(2)
            .any(|w| w == ["-vf", "vpp_qsv=w=1920:h=1080:format=p010le"]));

        // 4K 源走 CPU 解码回退路径时使用 CPU scale= 滤镜
        let hevc_swdec_args = build_compress_args_with_hwdec(
            Path::new(&item_4k.file),
            &item_4k,
            &s,
            "qsv",
            false,
            out,
            false,
        );
        assert!(!hevc_swdec_args.iter().any(|a| a == "-hwaccel"));
        assert!(hevc_swdec_args
            .windows(2)
            .any(|w| w[0] == "-vf" && w[1].contains("scale=") && w[1].contains("format=p010le")));

        // CPU AV1 回退（无 libsvtav1 时用 libaom-av1，有则用 libsvtav1）
        s.codec = "av1".into();
        s.max_resolution = "source".into();
        s.bit_depth = 8;
        let aom_args = build_compress_args(Path::new(&item.file), &item, &s, "cpu", false, out);
        assert!(aom_args.windows(2).any(|w| w == ["-c:v", "libaom-av1"]));
        let svt_args = build_compress_args(Path::new(&item.file), &item, &s, "cpu", true, out);
        assert!(svt_args.windows(2).any(|w| w == ["-c:v", "libsvtav1"]));

        // extra_args 安全过滤 -y / -i / -progress
        s.extra_args = "-threads 4 -i evil.mp4 -y -progress pipe:2".into();
        let parsed = split_extra_args(&s.extra_args);
        assert_eq!(parsed, vec!["-threads", "4"]);
    }

    #[test]
    fn test_parse_compress_probe_bitrate_and_stderr() {
        let stderr = r#"Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'H:\ToCompress\MIDE-974.mp4':
  Duration: 03:26:52.37, start: 0.000000, bitrate: 6644 kb/s
  Stream #0:0[0x1](und): Video: h264 (High), yuv420p, 1920x1080, 29.97 fps, 29.97 tbr, 30k tbn
  Stream #0:1[0x2](und): Audio: aac (LC), 48000 Hz, stereo, fltp, 255 kb/s
"#;
        let item = parse_compress_probe(
            Path::new(r"H:\ToCompress\MIDE-974.mp4"),
            Some(Path::new(r"H:\ToCompress")),
            10_000_000_000,
            stderr,
        );
        assert_eq!(item.bitrate_kbps, 6644);
        assert_eq!(item.suitability, "recommended");
        assert_eq!(item.root_dir.as_deref(), Some(r"H:\ToCompress"));
    }

    #[test]
    fn test_shared_lock_acquire_busy_and_release() {
        let dir = std::env::temp_dir().join(format!("filmbox_lock_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("MIDE-974.mp4");
        fs::write(&src, b"video").unwrap();
        let lock_path = lock_path_for_source(&src);

        let active = Arc::new(Mutex::new(HashSet::new()));
        let g1 = match try_acquire_shared_lock(&src, &active) {
            AcquireLockResult::Acquired(g) => g,
            _ => panic!("第一次抢锁应当成功"),
        };
        assert!(lock_path.is_file());
        assert!(active.lock().unwrap().contains(&lock_path));

        // 持锁期间第二次抢锁必须返回 Busy
        match try_acquire_shared_lock(&src, &active) {
            AcquireLockResult::Busy(host) => assert!(!host.is_empty()),
            _ => panic!("持锁期间再次抢锁应当返回 Busy"),
        }

        // Drop 后锁文件与 active 登记一并清理，并可再次抢锁
        drop(g1);
        assert!(!lock_path.exists());
        assert!(active.lock().unwrap().is_empty());

        match try_acquire_shared_lock(&src, &active) {
            AcquireLockResult::Acquired(_) => {}
            _ => panic!("释放锁后应能再次抢锁"),
        }
        assert!(!lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_shared_lock_reclaims_stale_lock() {
        let dir = std::env::temp_dir().join(format!("filmbox_lock_stale_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("STARS-001.mp4");
        fs::write(&src, b"video").unwrap();
        let lock_path = lock_path_for_source(&src);

        let old_ts = now_unix_secs().saturating_sub(LOCK_STALE_SECS + 120);
        let stale_info = SharedLockInfo {
            host: "OLD-LAPTOP".into(),
            pid: 99999,
            started_at: old_ts,
            heartbeat_at: old_ts,
        };
        {
            let mut f = fs::File::create(&lock_path).unwrap();
            f.write_all(&serde_json::to_vec(&stale_info).unwrap()).unwrap();
            f.flush().unwrap();
            let old_time = SystemTime::now() - Duration::from_secs(LOCK_STALE_SECS + 120);
            f.set_modified(old_time).unwrap();
        }

        let active = Arc::new(Mutex::new(HashSet::new()));
        let g = match try_acquire_shared_lock(&src, &active) {
            AcquireLockResult::Acquired(g) => g,
            _ => panic!("过期的僵尸锁应当被自动接管"),
        };
        let raw = fs::read_to_string(&lock_path).unwrap();
        let cur_info: SharedLockInfo = serde_json::from_str(&raw).unwrap();
        assert_eq!(cur_info.pid, std::process::id());
        drop(g);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_canonical_base_output_path() {
        let mut s = CompressSettings::default();
        s.output_mode = "dir".into();
        s.out_dir = r"H:\Compressed".into();
        s.preserve_subdirs = true;
        s.container = "mp4".into();
        let p = canonical_base_output_path(
            Path::new(r"H:\ToCompress\Sub\demo.mkv"),
            Some(Path::new(r"H:\ToCompress")),
            &s,
        )
        .unwrap();
        assert_eq!(p, PathBuf::from(r"H:\Compressed\Sub\demo.mp4"));

        s.output_mode = "source".into();
        s.source_mode = "suffix".into();
        s.suffix = "_av1".into();
        let p2 = canonical_base_output_path(Path::new(r"H:\ToCompress\demo.mp4"), None, &s).unwrap();
        assert_eq!(p2, PathBuf::from(r"H:\ToCompress\demo_av1.mp4"));
    }

    #[test]
    fn test_should_fallback_to_cpu_respects_setting_and_state() {
        let mut s = CompressSettings::default();
        assert!(!s.hw_fallback_cpu);

        // 旧配置文件未包含 hwFallbackCpu 字段时，默认应反序列化为 false
        let parsed: CompressSettings = serde_json::from_str("{}").unwrap();
        assert!(!parsed.hw_fallback_cpu);

        assert!(!should_fallback_to_cpu(&s, "qsv", -12, false));

        s.hw_fallback_cpu = true;
        assert!(should_fallback_to_cpu(&s, "qsv", -12, false));
        assert!(!should_fallback_to_cpu(&s, "qsv", 0, false));
        assert!(!should_fallback_to_cpu(&s, "qsv", CODE_CANCELLED, false));
        assert!(!should_fallback_to_cpu(&s, "qsv", -12, true));
        assert!(!should_fallback_to_cpu(&s, "cpu", -12, false));
    }

    #[test]
    fn test_extract_log_tail_and_compose_fallback_error_log() {
        let dir = std::env::temp_dir().join(format!("filmbox_log_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("hw.log");
        fs::write(
            &log_path,
            "line 1\n\n  [av1_qsv] Error allocating the output packet  \nError encoding a frame: Cannot allocate memory\n   \nTerminating thread\n",
        )
        .unwrap();

        let tail = extract_log_tail(&log_path, 3);
        assert_eq!(
            tail,
            "[av1_qsv] Error allocating the output packet | Error encoding a frame: Cannot allocate memory | Terminating thread"
        );

        let combined = compose_fallback_error_log(
            "av1_qsv",
            -12,
            "hw fail line",
            "libsvtav1",
            1,
            "cpu fail line",
        );
        assert!(combined.contains("=== 硬件编码阶段 (av1_qsv) 失败，退出码 -12 ==="));
        assert!(combined.contains("hw fail line"));
        assert!(combined.contains("=== CPU 软编回退阶段 (libsvtav1) 失败，退出码 1 ==="));
        assert!(combined.contains("cpu fail line"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_can_use_qsv_hwdec_and_compute_scaled_dimensions() {
        let mut s = CompressSettings::default();
        let mut item = sample_item(r"H:\demo.mp4", None);

        // H.264 8bit / HEVC 10bit / AV1 / VP9 允许走 QSV 硬解
        assert!(can_use_qsv_hwdec(&item, &s));
        item.codec = "hevc".into();
        item.pix_fmt = "yuv420p10le".into();
        assert!(can_use_qsv_hwdec(&item, &s));
        item.codec = "av1".into();
        assert!(can_use_qsv_hwdec(&item, &s));
        item.codec = "vp9".into();
        assert!(can_use_qsv_hwdec(&item, &s));

        // H.264 10bit / mpeg4 / yuv444p / extra_args 含 -vf / 未知尺寸需缩放 时回退 CPU 解码
        item.codec = "h264".into();
        item.pix_fmt = "yuv420p10le".into();
        assert!(!can_use_qsv_hwdec(&item, &s));

        item.codec = "mpeg4".into();
        item.pix_fmt = "yuv420p".into();
        assert!(!can_use_qsv_hwdec(&item, &s));

        item.codec = "hevc".into();
        item.pix_fmt = "yuv444p".into();
        assert!(!can_use_qsv_hwdec(&item, &s));

        item.pix_fmt = "yuv420p".into();
        s.extra_args = "-vf eq=brightness=0.05".into();
        assert!(!can_use_qsv_hwdec(&item, &s));

        s.extra_args.clear();
        s.max_resolution = "1080".into();
        item.width = 0;
        item.height = 0;
        assert!(!can_use_qsv_hwdec(&item, &s));

        // 横屏/竖屏/非整除缩放尺寸与偶数对齐
        assert_eq!(compute_scaled_dimensions(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(compute_scaled_dimensions(2160, 3840, 1920, 1080), (1080, 1920));
        assert_eq!(compute_scaled_dimensions(2560, 1079, 1920, 1080), (1920, 808));
        assert_eq!(compute_scaled_dimensions(1280, 720, 1920, 1080), (1280, 720));
    }

    #[test]
    fn test_build_compress_args_nvenc_full_gpu_and_fallback() {
        let out = Path::new(r"H:\Compressed\nv_demo.tmp.mp4");
        let mut item = sample_item(r"H:\ToCompress\MIDE-974.mp4", None);
        item.codec = "hevc".into();
        item.pix_fmt = "yuv420p10le".into();

        // 1) NVENC AV1 8bit（对标 Arc QSV AV1）：CUDA 全 GPU 管线 + scale_cuda=format=nv12 + -b:v 0 + -spatial-aq 1
        let mut s = CompressSettings::default();
        s.codec = "av1".into();
        s.hw_accel = "nvenc".into();
        s.quality = 28;
        s.speed_preset = "quality".into();
        s.bit_depth = 8;
        s.low_power = false;
        s.extra_args = "-spatial-aq 1".into();

        let nv_av1_args = build_compress_args(Path::new(&item.file), &item, &s, "nvenc", false, out);
        assert!(nv_av1_args.windows(2).any(|w| w == ["-hwaccel", "cuda"]));
        assert!(nv_av1_args
            .windows(2)
            .any(|w| w == ["-hwaccel_output_format", "cuda"]));
        assert!(nv_av1_args
            .windows(2)
            .any(|w| w == ["-vf", "scale_cuda=format=nv12"]));
        assert!(!nv_av1_args.iter().any(|a| a == "-pix_fmt"));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-c:v", "av1_nvenc"]));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-preset", "p6"]));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-rc", "vbr"]));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-cq", "28"]));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-b:v", "0"]));
        assert!(nv_av1_args.windows(2).any(|w| w == ["-spatial-aq", "1"]));

        // 2) NVENC HEVC 4K 10bit 缩放至 1080p：scale_cuda 缩放 + p010le + hvc1
        let mut item_4k = sample_item(r"H:\4k_nv.mkv", None);
        item_4k.codec = "hevc".into();
        item_4k.pix_fmt = "yuv420p10le".into();
        item_4k.width = 3840;
        item_4k.height = 2160;
        s.codec = "hevc".into();
        s.bit_depth = 10;
        s.max_resolution = "1080".into();

        let nv_hevc_args =
            build_compress_args(Path::new(&item_4k.file), &item_4k, &s, "nvenc", false, out);
        assert!(nv_hevc_args.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));
        assert!(nv_hevc_args.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(nv_hevc_args.windows(2).any(|w| {
            w == ["-vf", "scale_cuda=w=1920:h=1080:format=p010le:interp_algo=lanczos"]
        }));

        // 3) 关闭 CUDA hwdec 时走 CPU 解码 + NVENC 硬编回退路径
        s.bit_depth = 8;
        s.max_resolution = "source".into();
        let nv_swdec_args = build_compress_args_with_hwdec(
            Path::new(&item.file),
            &item,
            &s,
            "nvenc",
            false,
            out,
            false,
        );
        assert!(!nv_swdec_args.iter().any(|a| a == "-hwaccel"));
        assert!(nv_swdec_args.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        assert!(nv_swdec_args.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));

        s.max_resolution = "1080".into();
        let nv_swdec_scale = build_compress_args_with_hwdec(
            Path::new(&item_4k.file),
            &item_4k,
            &s,
            "nvenc",
            false,
            out,
            false,
        );
        assert!(!nv_swdec_scale.iter().any(|a| a == "-hwaccel"));
        assert!(nv_swdec_scale
            .windows(2)
            .any(|w| w[0] == "-vf" && w[1].contains("scale=") && w[1].contains("format=yuv420p")));

        // 4) can_use_hwdec 对 NVENC / CPU / 冲突参数的判定
        s.max_resolution = "source".into();
        assert!(can_use_hwdec("nvenc", &item, &s));
        assert!(!can_use_hwdec("cpu", &item, &s));
        let mut s_conflict = s.clone();
        s_conflict.extra_args = "-vf eq=contrast=1.1".into();
        assert!(!can_use_hwdec("nvenc", &item, &s_conflict));

        let mut bad_item = item.clone();
        bad_item.codec = "h264".into();
        bad_item.pix_fmt = "yuv420p10le".into();
        assert!(!can_use_hwdec("nvenc", &bad_item, &s));

        // 5) 每个显卡平台（QSV / NVENC）均保留 AV1 + HEVC 两套主力预设
        let presets = builtin_presets();
        let ids: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"builtin-qsv-av1"));
        assert!(ids.contains(&"builtin-qsv-hevc"));
        assert!(ids.contains(&"builtin-nvenc-av1"));
        assert!(ids.contains(&"builtin-nvenc-hevc"));
        assert!(!ids.contains(&"builtin-qsv-h264"));
        assert!(!ids.contains(&"builtin-nvenc-h264"));
    }
}
