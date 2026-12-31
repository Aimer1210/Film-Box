use crate::classify::classifier::is_video_ext;
use crate::classify::config::app_data_dir;
use crate::classify::mosaic::resolve_tool;
use crate::subprocess::{output_with_timeout, status_with_timeout};
use chrono::Local;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, State};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MP4_COPY_VCODECS: &[&str] = &["h264", "hevc", "mpeg4", "av1", "vp9"];
const MP4_COPY_ACODECS: &[&str] = &["aac", "mp3", "ac3", "eac3", "alac"];
const CIRCLED_DIGITS: &str = "①②③④⑤⑥⑦⑧⑨⑩⑪⑫⑬⑭⑮⑯⑰⑱⑲⑳";
const FOUR_GB: u64 = 4 * 1024 * 1024 * 1024;
const MAX_HISTORY: usize = 20;
/// ffmpeg 参数探测 / 硬件编码器探测的最长等待时间（坏文件、网络盘、卡死的驱动不该拖住整个任务）
const FFMPEG_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// 运行循环在用户取消时返回的哨兵退出码（ffmpeg 的真实退出码不会是负数）
const CODE_CANCELLED: i32 = -999;
/// 拼接任务的临时文件目录（%TEMP%\filmbox_concat\<时间戳>）
fn concat_temp_root() -> PathBuf {
    std::env::temp_dir().join("filmbox_concat")
}

static HW_CACHE: OnceLock<Mutex<HashMap<String, (Instant, bool)>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatHistoryEntry {
    pub id: String,
    pub ts: i64,
    pub time_str: String,
    pub out_name: String,
    pub out_path: String,
    pub size: u64,
    pub duration: f64,
    pub segment_count: usize,
    pub used_mode: String,
    #[serde(default)]
    pub cleaned_count: usize,
    #[serde(default)]
    pub exists: bool,
}

fn concat_history_path() -> PathBuf {
    app_data_dir().join("concat_history.json")
}

fn load_history_raw() -> Vec<ConcatHistoryEntry> {
    let p = concat_history_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(list) = serde_json::from_str::<Vec<ConcatHistoryEntry>>(&raw) {
            return list;
        }
    }
    vec![]
}

fn save_history_raw(list: &[ConcatHistoryEntry]) -> Result<(), String> {
    crate::storage::write_json_atomic(&concat_history_path(), list)
}

fn append_history_entry(entry: ConcatHistoryEntry) {
    let mut list = load_history_raw();
    list.insert(0, entry);
    list.truncate(MAX_HISTORY);
    let _ = save_history_raw(&list);
}

#[derive(Default)]
pub struct ConcatState {
    pub active: Mutex<Option<ActiveJob>>,
}

pub struct ActiveJob {
    pub cancel_flag: Arc<AtomicBool>,
    pub out_path: PathBuf,
    /// 本任务的临时目录名（时间戳），退出时据此清理
    pub stamp: String,
}

/// 退出等待运行循环响应取消的最长时间（循环每 250ms 检查一次标志）
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// 启动时清理上次异常退出（崩溃 / 断电 / 被强杀）残留的拼接临时目录。
/// 清理发生在任何任务开始之前，不会影响运行中的任务
pub fn cleanup_stale_temp_dirs() {
    let root = concat_temp_root();
    let Ok(rd) = fs::read_dir(&root) else {
        return;
    };
    for entry in rd.flatten() {
        let _ = fs::remove_dir_all(entry.path());
    }
}

/// 程序退出时调用：通知运行循环结束 ffmpeg，等它收尾后删除未完成的输出文件。
/// 不按 PID 强杀：运行循环持有进程句柄，由它自己结束进程最准确
pub fn shutdown_active(app: &AppHandle) {
    use tauri::Manager;
    let Some(state) = app.try_state::<ConcatState>() else {
        return;
    };
    let job = {
        let Ok(guard) = state.active.lock() else {
            return;
        };
        match guard.as_ref() {
            Some(job) => (
                job.cancel_flag.clone(),
                job.out_path.clone(),
                job.stamp.clone(),
            ),
            None => return,
        }
    };
    let (cancel_flag, out_path, stamp) = job;
    cancel_flag.store(true, Ordering::Relaxed);

    // 等运行循环响应取消、结束进程并清空任务槽（循环每 250ms 检查一次标志）
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    loop {
        let still_running = state
            .active
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if !still_running || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_dir_all(concat_temp_root().join(stamp));
}

#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceExW(
        lp_directory_name: *const u16,
        lp_free_bytes_available_to_caller: *mut u64,
        lp_total_number_of_bytes: *mut u64,
        lp_total_number_of_free_bytes: *mut u64,
    ) -> i32;
}

#[cfg(target_pointer_width = "64")]
#[repr(C)]
struct ShFileOpStructW {
    hwnd: *mut core::ffi::c_void,
    w_func: u32,
    p_from: *const u16,
    p_to: *const u16,
    f_flags: u16,
    f_any_operations_aborted: i32,
    h_name_mappings: *mut core::ffi::c_void,
    lpsz_progress_title: *const u16,
}

#[cfg(target_pointer_width = "32")]
#[repr(C, packed(1))]
struct ShFileOpStructW {
    hwnd: *mut core::ffi::c_void,
    w_func: u32,
    p_from: *const u16,
    p_to: *const u16,
    f_flags: u16,
    f_any_operations_aborted: i32,
    h_name_mappings: *mut core::ffi::c_void,
    lpsz_progress_title: *const u16,
}

#[link(name = "shell32")]
extern "system" {
    fn SHFileOperationW(lp_file_op: *mut ShFileOpStructW) -> i32;
}

pub fn is_active(app: &AppHandle) -> bool {
    use tauri::Manager;
    let Some(state) = app.try_state::<ConcatState>() else {
        return false;
    };
    state.active.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// 拼接进行中退出前的系统级确认弹窗（默认焦点在“否”防止误触，置顶以兼容托盘右键退出）
pub fn confirm_exit_while_running() -> bool {
    crate::system::confirm_dialog(
        "视频拼接正在进行中",
        "当前正在执行视频拼接任务，现在退出将中断拼接并清理未完成的文件。\n\n确定要退出 FilmBox 吗？",
    )
}

pub(crate) fn query_free_disk_space(target_path: &Path) -> Option<u64> {
    let mut cur = Some(target_path);
    let mut dir_to_check: Option<&Path> = None;
    while let Some(p) = cur {
        if p.exists() {
            dir_to_check = if p.is_dir() { Some(p) } else { p.parent() };
            break;
        }
        cur = p.parent();
    }
    let dir = dir_to_check?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(free_avail)
    } else {
        None
    }
}

/// 无损直拷 + faststart 时的磁盘峰值系数：faststart 需要把写好的文件再整理一遍
/// （movenc 先输出完整文件，再把 moov 挪到开头另存），峰值占用约为输出大小的两倍
const FASTSTART_PEAK_FACTOR: u64 = 2;

fn estimate_required_space_with(
    use_copy: bool,
    use_faststart: bool,
    total_bytes: u64,
    total_dur: f64,
) -> u64 {
    let base = if use_copy {
        total_bytes.saturating_add(16 * 1024 * 1024)
    } else if total_dur > 0.0 {
        let dur_floor = (total_dur * 350_000.0) as u64;
        let min_cap = total_bytes.min(32 * 1024 * 1024);
        dur_floor.min(total_bytes).max(min_cap)
    } else {
        let min_cap = total_bytes.min(32 * 1024 * 1024);
        (total_bytes / 4).max(min_cap)
    };
    // 仅「无损直拷 + faststart」才有翻倍的峰值占用；重编码路径不做 faststart 整理
    if use_copy && use_faststart {
        base.saturating_mul(FASTSTART_PEAK_FACTOR)
    } else {
        base
    }
}

/// 自然排序比较：数字段按数值比较，(2) 排在 (10) 前面
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ac: Vec<char> = a.to_lowercase().chars().collect();
    let bc: Vec<char> = b.to_lowercase().chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < ac.len() && j < bc.len() {
        if ac[i].is_ascii_digit() && bc[j].is_ascii_digit() {
            let si = i;
            while i < ac.len() && ac[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < bc.len() && bc[j].is_ascii_digit() {
                j += 1;
            }
            let na: String = ac[si..i].iter().collect::<String>().trim_start_matches('0').to_string();
            let nb: String = bc[sj..j].iter().collect::<String>().trim_start_matches('0').to_string();
            let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(&nb));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        } else {
            if ac[i] != bc[j] {
                return ac[i].cmp(&bc[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (ac.len() - i).cmp(&(bc.len() - j))
}

/// 上次拼接生成的产物（文件名以 _merged 结尾）。扫描目录时要把它们排除，
/// 否则合并结果会出现在待选列表里，被再拼一次
fn is_merged_output(p: &Path) -> bool {
    p.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase().ends_with("_merged"))
        .unwrap_or(false)
}

/// 两个路径字面量是否指向同一个文件（忽略大小写与斜杠方向）
pub(crate) fn same_path(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

/// 失败时把 ffmpeg 日志保存到应用数据目录，便于排查
fn keep_error_log(log_file: &Path) -> Option<PathBuf> {
    let dir = app_data_dir().join("concat_logs");
    fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(format!("error_{}.log", Local::now().format("%Y%m%d_%H%M%S")));
    fs::copy(log_file, &dst).ok()?;
    // 只保留最近 10 份
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut logs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        logs.sort();
        while logs.len() > 10 {
            let _ = fs::remove_file(logs.remove(0));
        }
    }
    Some(dst)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatConfig {
    #[serde(default)]
    pub src_dir: String,
    #[serde(default)]
    pub out_dir: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_hw_accel")]
    pub hw_accel: String,
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_crf")]
    pub crf: u32,
    #[serde(default = "default_after_action")]
    pub after_action: String,
}

fn default_mode() -> String {
    "auto".into()
}
fn default_hw_accel() -> String {
    "auto".into()
}
fn default_codec() -> String {
    "h264".into()
}
fn default_crf() -> u32 {
    23
}
fn default_after_action() -> String {
    "keep".into()
}

impl Default for ConcatConfig {
    fn default() -> Self {
        Self {
            src_dir: String::new(),
            out_dir: String::new(),
            mode: default_mode(),
            hw_accel: default_hw_accel(),
            codec: default_codec(),
            crf: default_crf(),
            after_action: default_after_action(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatEnvStatus {
    pub available: bool,
    pub ffmpeg_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeItem {
    pub file: String,
    pub base: String,
    pub size: u64,
    pub codec: String,
    pub profile: String,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub fps: f64,
    pub tbr: f64,
    pub tbn: String,
    pub duration: f64,
    pub has_audio: bool,
    pub audio_codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub codec_label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatResult {
    pub can_copy: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeConcatResult {
    pub ok: bool,
    pub items: Vec<ProbeItem>,
    pub total: usize,
    pub total_duration: f64,
    pub can_copy_all: bool,
    pub compat_reason: String,
    pub all_have_audio: bool,
    pub error: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatStartRequest {
    pub files: Vec<String>,
    pub items: Option<Vec<ProbeItem>>,
    pub out_path: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_hw_accel")]
    pub hw_accel: String,
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_crf")]
    pub crf: u32,
    #[serde(default = "default_after_action")]
    pub after_action: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatProgressPayload {
    pub percent: u32,
    pub message: String,
    pub stage: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcatDoneResult {
    pub ok: bool,
    pub cancelled: bool,
    pub out_path: String,
    pub out_name: String,
    pub size: u64,
    pub used_mode: String,
    pub cleaned_count: usize,
    pub message: String,
}

fn concat_config_path() -> PathBuf {
    app_data_dir().join("concat_config.json")
}

pub fn fmt_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{} KB", (bytes as f64 / 1024.0).round() as u64)
    }
}

pub fn fmt_dur(sec: f64) -> String {
    if !sec.is_finite() || sec <= 0.0 {
        return "0:00".into();
    }
    let total = sec.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

/// 从去扩展名后的文件名中提取 (组前缀, 序号)
pub fn split_seq(name: &str) -> Option<(String, u32)> {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() >= 2 {
        let last = chars[chars.len() - 1];
        if let Some(pos) = CIRCLED_DIGITS.chars().position(|c| c == last) {
            let prefix: String = chars[..chars.len() - 1].iter().collect();
            let p = prefix.trim();
            if !p.is_empty() && !p.chars().all(|c| c.is_ascii_digit()) {
                return Some((p.to_string(), (pos + 1) as u32));
            }
        }
    }

    let mut normalized = String::with_capacity(name.len());
    for ch in &chars {
        if let Some(pos) = CIRCLED_DIGITS.chars().position(|c| c == *ch) {
            normalized.push_str(&(pos + 1).to_string());
        } else {
            normalized.push(*ch);
        }
    }

    // 形式一：带分隔符/括号 —— xxx_1 / xxx-1 / xxx(1) / xxx[1] / xxx 1 / xxx.part1
    static RE_SEP: OnceLock<Regex> = OnceLock::new();
    let re_sep = RE_SEP.get_or_init(|| {
        Regex::new(r"^(.+?)[\s_.\-]+(?:part)?[(\[]?(\d{1,4})[)\]]?$").expect("RE_SEP")
    });
    if let Some(cap) = re_sep.captures(&normalized) {
        let p = cap[1].trim();
        if let Ok(n) = cap[2].parse::<u32>() {
            if !p.is_empty() {
                return Some((p.to_string(), n));
            }
        }
    }

    // 形式二：括号紧贴 —— xxx(1) / xxx[1]
    static RE_BRACKET: OnceLock<Regex> = OnceLock::new();
    let re_bracket = RE_BRACKET
        .get_or_init(|| Regex::new(r"^(.+?)[(\[](\d{1,4})[)\]]$").expect("RE_BRACKET"));
    if let Some(cap) = re_bracket.captures(&normalized) {
        let p = cap[1].trim();
        if let Ok(n) = cap[2].parse::<u32>() {
            if !p.is_empty() {
                return Some((p.to_string(), n));
            }
        }
    }

    // 形式三：数字紧贴结尾 —— xxx1（要求 prefix ≥3 字符且非纯数字，避免 2046 或时间戳误拆）
    static RE_TIGHT: OnceLock<Regex> = OnceLock::new();
    let re_tight = RE_TIGHT.get_or_init(|| Regex::new(r"^(.+?)(\d{1,4})$").expect("RE_TIGHT"));
    if let Some(cap) = re_tight.captures(&normalized) {
        let p = cap[1].to_string();
        if p.chars().count() < 3 || p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let p_chars: Vec<char> = p.chars().collect();
        if p_chars.last().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && p_chars.len() >= 8
            && p_chars[p_chars.len() - 4..]
                .iter()
                .all(|c| c.is_ascii_digit())
        {
            return None;
        }
        if let Ok(n) = cap[2].parse::<u32>() {
            return Some((p, n));
        }
    }

    None
}

fn stem_of(file_name: &str) -> &str {
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name)
}

/// 排序稳定化：同前缀的分段（≥2 个）按序号升序聚拢到首次出现位置，散件保持原相对顺序
pub fn stable_arrange(items: Vec<ProbeItem>) -> Vec<ProbeItem> {
    let info: Vec<Option<(String, u32)>> = items
        .iter()
        .map(|it| split_seq(stem_of(&it.base)).map(|(p, n)| (p.to_lowercase(), n)))
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::new();
    for inf in info.iter().flatten() {
        *counts.entry(inf.0.clone()).or_insert(0) += 1;
    }

    let mut used = vec![false; items.len()];
    let mut out = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        if used[i] {
            continue;
        }
        if let Some((ref prefix, _)) = info[i] {
            if counts.get(prefix).copied().unwrap_or(0) >= 2 {
                let mut idxs: Vec<usize> = (0..items.len())
                    .filter(|&j| !used[j] && info[j].as_ref().map(|x| &x.0) == Some(prefix))
                    .collect();
                idxs.sort_by_key(|&j| info[j].as_ref().map(|x| x.1).unwrap_or(0));
                for j in idxs {
                    out.push(items[j].clone());
                    used[j] = true;
                }
                continue;
            }
        }
        out.push(items[i].clone());
        used[i] = true;
    }
    out
}

fn normalize_vcodec(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    let tok = s.split([' ', '(']).next().unwrap_or("");
    tok.to_string()
}

fn normalize_acodec(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    let tok = s.split([' ', '(']).next().unwrap_or("");
    tok.to_string()
}

fn parse_channels(text: &str) -> u32 {
    let low = text.to_ascii_lowercase();
    if low.contains("mono") {
        return 1;
    }
    if low.contains("stereo") {
        return 2;
    }
    if low.contains("5.1") {
        return 6;
    }
    if low.contains("7.1") {
        return 8;
    }
    if low.contains("2.1") {
        return 3;
    }
    static RE_CH: OnceLock<Regex> = OnceLock::new();
    let re = RE_CH.get_or_init(|| Regex::new(r"(\d+)\s*channels?").expect("RE_CH"));
    if let Some(cap) = re.captures(&low) {
        if let Ok(n) = cap[1].parse::<u32>() {
            return n;
        }
    }
    0
}

fn parse_duration_secs(stderr: &str) -> f64 {
    static RE_DUR: OnceLock<Regex> = OnceLock::new();
    let re = RE_DUR.get_or_init(|| Regex::new(r"Duration:\s*(\d+):(\d+):(\d+(?:\.\d+)?)").expect("RE_DUR"));
    if let Some(cap) = re.captures(stderr) {
        let h = cap[1].parse::<f64>().unwrap_or(0.0);
        let m = cap[2].parse::<f64>().unwrap_or(0.0);
        let s = cap[3].parse::<f64>().unwrap_or(0.0);
        let total = h * 3600.0 + m * 60.0 + s;
        if total.is_finite() && total > 0.0 {
            return total;
        }
    }
    0.0
}

/// 解析 `ffmpeg -hide_banner -i <file>` 的 stderr 输出，免除 ffprobe 依赖
pub fn parse_ffmpeg_probe_stderr(file: &Path, size: u64, stderr: &str) -> ProbeItem {
    let base = file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    let duration = parse_duration_secs(stderr);

    static RE_VLINE: OnceLock<Regex> = OnceLock::new();
    static RE_ALINE: OnceLock<Regex> = OnceLock::new();
    static RE_PROFILE: OnceLock<Regex> = OnceLock::new();
    static RE_DIM: OnceLock<Regex> = OnceLock::new();
    static RE_FPS: OnceLock<Regex> = OnceLock::new();
    static RE_TBR: OnceLock<Regex> = OnceLock::new();
    static RE_TBN: OnceLock<Regex> = OnceLock::new();
    static RE_SR: OnceLock<Regex> = OnceLock::new();

    let re_v = RE_VLINE.get_or_init(|| Regex::new(r"Stream #\d+:\d+.*?:\s*Video:\s*(.+)").expect("RE_V"));
    let re_a = RE_ALINE.get_or_init(|| Regex::new(r"Stream #\d+:\d+.*?:\s*Audio:\s*(.+)").expect("RE_A"));
    let re_prof = RE_PROFILE.get_or_init(|| Regex::new(r"^([a-zA-Z0-9_]+)\s*\(([^)]+)\)").expect("RE_PROF"));
    let re_dim = RE_DIM.get_or_init(|| Regex::new(r"(?:^|[\s,])(\d{2,5})x(\d{2,5})(?:[\s,\[]|$)").expect("RE_DIM"));
    let re_fps = RE_FPS.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)\s*fps").expect("RE_FPS"));
    let re_tbr = RE_TBR.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)\s*tbr").expect("RE_TBR"));
    let re_tbn = RE_TBN.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?k?)\s*tbn").expect("RE_TBN"));
    let re_sr = RE_SR.get_or_init(|| Regex::new(r"(\d+)\s*Hz").expect("RE_SR"));

    let mut codec = String::new();
    let mut profile = String::new();
    let mut pix_fmt = String::new();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = 0.0f64;
    let mut tbr = 0.0f64;
    let mut tbn = String::new();

    let mut found_video_line: Option<String> = None;
    let mut fallback_video_line: Option<String> = None;
    for line in stderr.lines() {
        if let Some(cap) = re_v.captures(line) {
            let body = cap[1].trim().to_string();
            if line.contains("attached pic") {
                if fallback_video_line.is_none() {
                    fallback_video_line = Some(body);
                }
            } else if found_video_line.is_none() {
                found_video_line = Some(body);
                break;
            }
        }
    }

    if let Some(vbody) = found_video_line.or(fallback_video_line) {
        let parts: Vec<&str> = vbody.split(',').map(|s| s.trim()).collect();
        if let Some(first) = parts.first() {
            if let Some(pc) = re_prof.captures(first) {
                codec = normalize_vcodec(&pc[1]);
                profile = pc[2].trim().to_string();
            } else {
                codec = normalize_vcodec(first);
            }
        }
        if let Some(second) = parts.get(1) {
            pix_fmt = second
                .split(['(', ' '])
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
        }
        if let Some(dc) = re_dim.captures(&vbody) {
            width = dc[1].parse::<u32>().unwrap_or(0);
            height = dc[2].parse::<u32>().unwrap_or(0);
        }
        if let Some(fc) = re_fps.captures(&vbody) {
            fps = fc[1].parse::<f64>().unwrap_or(0.0);
        }
        if let Some(tc) = re_tbr.captures(&vbody) {
            tbr = tc[1].parse::<f64>().unwrap_or(0.0);
        }
        if let Some(nc) = re_tbn.captures(&vbody) {
            tbn = nc[1].to_string();
        }
    }

    let mut has_audio = false;
    let mut audio_codec = String::new();
    let mut sample_rate = 0u32;
    let mut channels = 0u32;

    for line in stderr.lines() {
        if let Some(cap) = re_a.captures(line) {
            let abody = cap[1].trim();
            has_audio = true;
            let parts: Vec<&str> = abody.split(',').map(|s| s.trim()).collect();
            if let Some(first) = parts.first() {
                audio_codec = normalize_acodec(first);
            }
            if let Some(sc) = re_sr.captures(abody) {
                sample_rate = sc[1].parse::<u32>().unwrap_or(0);
            }
            if let Some(ch_part) = parts.get(2) {
                channels = parse_channels(ch_part);
            }
            if channels == 0 {
                channels = parse_channels(abody);
            }
            break;
        }
    }

    let codec_label = if codec.is_empty() {
        "?".into()
    } else if width > 0 && height > 0 {
        format!("{} {}x{}", codec, width, height)
    } else {
        codec.clone()
    };

    ProbeItem {
        file: file.to_string_lossy().to_string(),
        base,
        size,
        codec,
        profile,
        width,
        height,
        pix_fmt,
        fps,
        tbr,
        tbn,
        duration,
        has_audio,
        audio_codec,
        sample_rate,
        channels,
        codec_label,
    }
}

pub fn probe_with_ffmpeg(ffmpeg: &Path, file: &Path) -> Option<ProbeItem> {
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
    Some(parse_ffmpeg_probe_stderr(file, size, &stderr))
}

fn probe_files_parallel(ffmpeg: &Path, files: &[PathBuf]) -> Vec<ProbeItem> {
    if files.is_empty() {
        return vec![];
    }
    if files.len() == 1 {
        return probe_with_ffmpeg(ffmpeg, &files[0]).into_iter().collect();
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4)
        .min(files.len());
    let slots: Vec<Mutex<Option<ProbeItem>>> = (0..files.len()).map(|_| Mutex::new(None)).collect();
    let next_idx = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= files.len() {
                    break;
                }
                let item = probe_with_ffmpeg(ffmpeg, &files[idx]);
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

/// 检查一组视频参数是否支持零转码直拷进 MP4
pub fn check_compatibility(items: &[ProbeItem]) -> CompatResult {
    if items.is_empty() || items.iter().any(|x| x.codec.is_empty()) {
        return CompatResult {
            can_copy: false,
            reason: "部分视频参数未能完整探测".into(),
        };
    }
    let a = &items[0];
    if !MP4_COPY_VCODECS.contains(&a.codec.to_ascii_lowercase().as_str()) {
        return CompatResult {
            can_copy: false,
            reason: format!("视频编码（{}）不支持直拷进 MP4", a.codec),
        };
    }
    if a.has_audio
        && !a.audio_codec.is_empty()
        && !MP4_COPY_ACODECS.contains(&a.audio_codec.to_ascii_lowercase().as_str())
    {
        return CompatResult {
            can_copy: false,
            reason: format!("音频编码（{}）不支持直拷进 MP4", a.audio_codec),
        };
    }

    for b in items.iter() {
        if b.codec != a.codec {
            return CompatResult {
                can_copy: false,
                reason: format!("视频编码不一致（{} / {}）", a.codec, b.codec),
            };
        }
        if b.width != a.width || b.height != a.height {
            return CompatResult {
                can_copy: false,
                reason: "分辨率不一致".into(),
            };
        }
        if !a.pix_fmt.is_empty() && !b.pix_fmt.is_empty() && b.pix_fmt != a.pix_fmt {
            return CompatResult {
                can_copy: false,
                reason: format!("像素格式不一致（{} / {}）", a.pix_fmt, b.pix_fmt),
            };
        }
        if !a.profile.is_empty() && !b.profile.is_empty() && b.profile != a.profile {
            return CompatResult {
                can_copy: false,
                reason: format!("编码规格不一致（{} / {}）", a.profile, b.profile),
            };
        }
        if a.fps > 0.0 && b.fps > 0.0 && (b.fps - a.fps).abs() / a.fps.max(b.fps) > 0.02 {
            return CompatResult {
                can_copy: false,
                reason: format!("帧率不一致（{:.2} / {:.2} fps）", a.fps, b.fps),
            };
        }
        if !a.tbn.is_empty() && !b.tbn.is_empty() && b.tbn != a.tbn {
            return CompatResult {
                can_copy: false,
                reason: format!("时间基不一致（{} / {}），直拷易卡顿", a.tbn, b.tbn),
            };
        }
        if b.fps > 0.0 && b.tbr > 0.0 && (b.fps - b.tbr).abs() / b.tbr > 0.1 {
            return CompatResult {
                can_copy: false,
                reason: "含可变帧率(VFR)片段，直拷易卡顿".into(),
            };
        }
        if b.has_audio != a.has_audio {
            return CompatResult {
                can_copy: false,
                reason: "部分片段缺少音轨".into(),
            };
        }
        if a.has_audio {
            if !a.audio_codec.is_empty()
                && !b.audio_codec.is_empty()
                && b.audio_codec != a.audio_codec
            {
                return CompatResult {
                    can_copy: false,
                    reason: format!("音频编码不一致（{} / {}）", a.audio_codec, b.audio_codec),
                };
            }
            if a.sample_rate > 0 && b.sample_rate > 0 && b.sample_rate != a.sample_rate {
                return CompatResult {
                    can_copy: false,
                    reason: format!(
                        "音频采样率不一致（{} / {} Hz）",
                        a.sample_rate, b.sample_rate
                    ),
                };
            }
            if a.channels > 0 && b.channels > 0 && b.channels != a.channels {
                return CompatResult {
                    can_copy: false,
                    reason: format!("音频声道数不一致（{} / {}）", a.channels, b.channels),
                };
            }
        }
    }

    CompatResult {
        can_copy: true,
        reason: String::new(),
    }
}

fn verify_output(
    ffmpeg: &Path,
    out_path: &Path,
    expect_dur: f64,
    expect_min_size: u64,
    expect_audio: bool,
) -> Result<(), String> {
    let probe = probe_with_ffmpeg(ffmpeg, out_path)
        .ok_or_else(|| "无法解析输出文件".to_string())?;
    if probe.codec.is_empty() {
        return Err("输出文件缺少视频轨".into());
    }
    if expect_audio && !probe.has_audio {
        return Err("输出文件缺少音轨（无声）".into());
    }
    if probe.duration <= 0.0 {
        return Err("输出文件时长无效".into());
    }
    if expect_dur > 0.0 && probe.duration < expect_dur - (5.0_f64).max(expect_dur * 0.01) {
        return Err(format!(
            "时长异常（预期 {}s，实际 {}s，疑似截断）",
            expect_dur.round() as u64,
            probe.duration.round() as u64
        ));
    }
    if expect_min_size > 0 {
        let size = fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
        if (size as f64) < (expect_min_size as f64) * 0.93 {
            return Err(format!(
                "文件不完整（{} / 预期约 {}）",
                fmt_size(size),
                fmt_size(expect_min_size)
            ));
        }
    }
    Ok(())
}

pub(crate) fn norm_codec(raw: &str) -> &'static str {
    let low = raw.trim().to_ascii_lowercase();
    if low.contains("av1") {
        "av1"
    } else if low.contains("hevc") || low.contains("265") {
        "hevc"
    } else {
        "h264"
    }
}

pub(crate) fn norm_accel(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "nvenc" | "nvidia" => "nvenc",
        "qsv" | "intel" => "qsv",
        "amf" | "amd" => "amf",
        "cpu" | "sw" => "cpu",
        _ => "auto",
    }
}

fn encoder_name_for(accel: &str, codec: &str) -> &'static str {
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
        (_, "av1") => "libsvtav1",
        (_, "hevc") => "libx265",
        _ => "libx264",
    }
}

/// 运行一次硬件编码器探测；超时（驱动卡死等）按不可用处理
fn run_probe_with_timeout(cmd: &mut Command) -> bool {
    status_with_timeout(cmd, FFMPEG_PROBE_TIMEOUT)
        .map(|s| s.success())
        .unwrap_or(false)
}

fn probe_hw_encoder(ffmpeg: &Path, accel: &str, codec: &str, crf: u32) -> bool {
    let key = format!("{}:{}", accel, codec);
    let cache = HW_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&(at, ok)) = guard.get(&key) {
            if at.elapsed() < Duration::from_secs(60) {
                return ok;
            }
        }
    }

    let enc = encoder_name_for(accel, codec);
    let crf_s = crf.to_string();
    let ok = match accel {
        "qsv" => {
            let mut cmd = Command::new(ffmpeg);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=1",
                "-init_hw_device",
                "qsv=hw",
                "-filter_hw_device",
                "hw",
                "-vf",
                "format=nv12,hwupload=extra_hw_frames=32",
                "-c:v",
                enc,
                "-global_quality",
                &crf_s,
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
            run_probe_with_timeout(&mut cmd)
        }
        "nvenc" => {
            let mut cmd = Command::new(ffmpeg);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=1",
                "-vf",
                "format=yuv420p",
                "-c:v",
                enc,
                "-preset",
                "p4",
                "-cq",
                &crf_s,
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
            run_probe_with_timeout(&mut cmd)
        }
        "amf" => {
            let mut cmd = Command::new(ffmpeg);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=1",
                "-vf",
                "format=yuv420p",
                "-c:v",
                enc,
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
            run_probe_with_timeout(&mut cmd)
        }
        _ => true,
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (Instant::now(), ok));
    }
    ok
}

fn resolve_accel(ffmpeg: &Path, requested: &str, codec: &str, crf: u32) -> &'static str {
    match norm_accel(requested) {
        "cpu" => "cpu",
        "nvenc" => {
            if probe_hw_encoder(ffmpeg, "nvenc", codec, crf) {
                "nvenc"
            } else {
                "cpu"
            }
        }
        "qsv" => {
            if probe_hw_encoder(ffmpeg, "qsv", codec, crf) {
                "qsv"
            } else {
                "cpu"
            }
        }
        "amf" => {
            if probe_hw_encoder(ffmpeg, "amf", codec, crf) {
                "amf"
            } else {
                "cpu"
            }
        }
        _ => {
            for cand in ["nvenc", "qsv", "amf"] {
                if probe_hw_encoder(ffmpeg, cand, codec, crf) {
                    return cand;
                }
            }
            "cpu"
        }
    }
}

fn normalize_for_shell_op(p: &Path) -> Option<String> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let raw = abs.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string();
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
}

pub(crate) fn shell_recycle_paths(paths: &[&Path]) -> i32 {
    let mut buf: Vec<u16> = Vec::new();
    for p in paths {
        if let Some(norm) = normalize_for_shell_op(p) {
            buf.extend(std::ffi::OsStr::new(&norm).encode_wide());
            buf.push(0);
        }
    }
    if buf.is_empty() {
        return 0;
    }
    buf.push(0); // PCZZWSTR 双 NUL 结尾
    // FO_DELETE = 0x0003
    // FOF_SILENT(0x04) | FOF_NOCONFIRMATION(0x10) | FOF_ALLOWUNDO(0x40) | FOF_NOERRORUI(0x0400) = 0x0454
    let mut op = ShFileOpStructW {
        hwnd: core::ptr::null_mut(),
        w_func: 0x0003,
        p_from: buf.as_ptr(),
        p_to: core::ptr::null(),
        f_flags: 0x0454,
        f_any_operations_aborted: 0,
        h_name_mappings: core::ptr::null_mut(),
        lpsz_progress_title: core::ptr::null(),
    };
    unsafe { SHFileOperationW(&mut op) }
}

fn cleanup_sources(files: &[String], out_path: &Path, action: &str) -> (usize, usize) {
    let out_low = out_path.to_string_lossy().to_lowercase();
    let targets: Vec<PathBuf> = files
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file() && p.to_string_lossy().to_lowercase() != out_low)
        .collect();
    if targets.is_empty() {
        return (0, 0);
    }

    match action {
        "trash" => {
            let refs: Vec<&Path> = targets.iter().map(|p| p.as_path()).collect();
            let ret = shell_recycle_paths(&refs);
            if ret != 0 && targets.len() > 1 {
                for p in &targets {
                    if p.exists() {
                        let _ = shell_recycle_paths(&[p.as_path()]);
                    }
                }
            }
            let cleaned = targets.iter().filter(|p| !p.exists()).count();
            let failed = targets.len().saturating_sub(cleaned);
            (cleaned, failed)
        }
        "delete" => {
            let mut cleaned = 0usize;
            for p in &targets {
                if fs::remove_file(p).is_ok() || !p.exists() {
                    cleaned += 1;
                }
            }
            let failed = targets.len().saturating_sub(cleaned);
            (cleaned, failed)
        }
        _ => (0, 0),
    }
}

fn is_mp4_family(path: &Path) -> bool {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") | Some("mov") | None => true,
        _ => false,
    }
}

fn pick_target_spec(items: &[ProbeItem]) -> (u32, u32, String) {
    let mut tw = 1920u32;
    let mut th = 1080u32;
    let mut best_area = 0u64;
    let mut best_fps = 0.0f64;

    for it in items {
        let area = (it.width as u64) * (it.height as u64);
        if area > best_area {
            best_area = area;
            tw = it.width;
            th = it.height;
        }
        let f = if it.fps > 0.0 { it.fps } else { it.tbr };
        if f > best_fps && f <= 120.0 {
            best_fps = f;
        }
    }

    if tw == 0 || th == 0 {
        tw = 1920;
        th = 1080;
    }
    if tw > 3840 || th > 2160 {
        let r = (3840.0 / tw as f64).min(2160.0 / th as f64);
        tw = (tw as f64 * r).round() as u32;
        th = (th as f64 * r).round() as u32;
    }
    tw = (tw & !1).max(2);
    th = (th & !1).max(2);

    let tfps = if best_fps > 0.0 {
        let c = best_fps.clamp(24.0, 60.0);
        if (c - 23.976).abs() < 0.05 {
            "24000/1001".to_string()
        } else if (c - 29.97).abs() < 0.05 {
            "30000/1001".to_string()
        } else if (c - 59.94).abs() < 0.05 {
            "60000/1001".to_string()
        } else {
            (c.round() as u32).to_string()
        }
    } else {
        "30".to_string()
    };

    (tw, th, tfps)
}

fn build_copy_args(
    list_file: &Path,
    has_any_audio: bool,
    use_faststart: bool,
    progress_file: &Path,
    out_path: &Path,
) -> Vec<String> {
    let mut a = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_file.to_string_lossy().to_string(),
        // 大写 V 只匹配「真正的」视频流，自动跳过 mp4 内嵌的封面图 / 缩略图流
        // （与参数探测时忽略 attached pic 的选择保持一致）
        "-map".into(),
        "0:V:0".into(),
    ];
    if has_any_audio {
        a.push("-map".into());
        a.push("0:a:0".into());
    }
    a.extend([
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
    ]);
    if use_faststart {
        a.push("-movflags".into());
        a.push("+faststart".into());
    }
    a.push("-progress".into());
    a.push(progress_file.to_string_lossy().to_string());
    a.push("-y".into());
    a.push(out_path.to_string_lossy().to_string());
    a
}

fn build_reencode_args(
    files: &[String],
    items: &[ProbeItem],
    accel: &str,
    codec: &str,
    crf: u32,
    use_faststart: bool,
    progress_file: &Path,
    out_path: &Path,
) -> Vec<String> {
    let (tw, th, tfps) = pick_target_spec(items);
    let n = files.len();
    let has_any_audio = items.iter().any(|it| it.has_audio);
    let use_qsv = accel == "qsv";

    let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];
    if use_qsv {
        args.extend([
            "-init_hw_device".into(),
            "qsv=hw".into(),
            "-filter_hw_device".into(),
            "hw".into(),
        ]);
    }
    for f in files {
        args.push("-i".into());
        args.push(f.clone());
    }

    let mut filter_parts = Vec::new();
    let mut v_labels = Vec::new();
    for (i, it) in items.iter().enumerate().take(n) {
        filter_parts.push(format!(
            "[{i}:v:0]scale={tw}:{th}:force_original_aspect_ratio=decrease,pad={tw}:{th}:(ow-iw)/2:(oh-ih)/2,fps={tfps},setsar=1,format=yuv420p,setpts=PTS-STARTPTS[v{i}]"
        ));
        v_labels.push(format!("[v{i}]"));
        if has_any_audio {
            if it.has_audio {
                filter_parts.push(format!(
                    "[{i}:a:0]aresample=48000:async=1:first_pts=0,aformat=sample_rates=48000:channel_layouts=stereo,asetpts=PTS-STARTPTS[a{i}]"
                ));
            } else {
                // 「无音轨且时长未知」的文件在 vc_concat_start 里已经拦下，这里的 1 秒兜底
                // 只在绕过入口直接调用本函数时才会用到
                let d = if it.duration > 0.0 { it.duration } else { 1.0 };
                filter_parts.push(format!(
                    "anullsrc=r=48000:cl=stereo,atrim=0:{:.3},asetpts=PTS-STARTPTS[a{i}]",
                    d
                ));
            }
        }
    }

    let v_out = if use_qsv { "[vraw]" } else { "[v]" };
    let mut filter = if has_any_audio {
        let mut inter = String::new();
        for i in 0..n {
            inter.push_str(&format!("[v{i}][a{i}]"));
        }
        format!(
            "{};{}concat=n={n}:v=1:a=1{v_out}[a]",
            filter_parts.join(";"),
            inter
        )
    } else {
        format!(
            "{};{}concat=n={n}:v=1:a=0{v_out}",
            filter_parts.join(";"),
            v_labels.join("")
        )
    };
    if use_qsv {
        filter.push_str(";[vraw]format=nv12,hwupload=extra_hw_frames=64[v]");
    }

    args.push("-filter_complex".into());
    args.push(filter);
    args.extend(["-map".into(), "[v]".into()]);
    if has_any_audio {
        args.extend(["-map".into(), "[a]".into()]);
    }

    let enc = encoder_name_for(accel, codec);
    let crf_s = crf.to_string();
    match accel {
        "qsv" => args.extend([
            "-c:v".into(),
            enc.into(),
            "-global_quality".into(),
            crf_s,
        ]),
        "nvenc" => args.extend([
            "-c:v".into(),
            enc.into(),
            "-preset".into(),
            "p4".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            crf_s,
            "-pix_fmt".into(),
            "yuv420p".into(),
        ]),
        "amf" => args.extend([
            "-c:v".into(),
            enc.into(),
            "-rc".into(),
            "cqp".into(),
            "-qp_i".into(),
            crf_s.clone(),
            "-qp_p".into(),
            crf_s,
            "-pix_fmt".into(),
            "yuv420p".into(),
        ]),
        _ => {
            let preset = if codec == "av1" { "6" } else { "medium" };
            args.extend([
                "-c:v".into(),
                enc.into(),
                "-preset".into(),
                preset.into(),
                "-crf".into(),
                crf_s,
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
    }

    if codec == "hevc" && is_mp4_family(out_path) {
        args.extend(["-tag:v".into(), "hvc1".into()]);
    }

    if has_any_audio {
        args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
    } else {
        args.push("-an".into());
    }
    if use_faststart {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.extend([
        "-progress".into(),
        progress_file.to_string_lossy().to_string(),
        "-y".into(),
        out_path.to_string_lossy().to_string(),
    ]);
    args
}

pub(crate) fn parse_out_time_us(val: &str) -> Option<f64> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let us = trimmed.parse::<i64>().ok()?;
    if us < 0 {
        return None;
    }
    Some(us as f64 / 1_000_000.0)
}

pub(crate) fn parse_out_time_hms(val: &str) -> Option<f64> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") || trimmed.starts_with('-') {
        return None;
    }
    let mut parts = trimmed.split(':');
    let h = parts.next()?.parse::<f64>().ok()?;
    let m = parts.next()?.parse::<f64>().ok()?;
    let s = parts.next()?.parse::<f64>().ok()?;
    if parts.next().is_some() || h < 0.0 || m < 0.0 || s < 0.0 {
        return None;
    }
    Some(h * 3600.0 + m * 60.0 + s)
}

fn run_ffmpeg_with_progress(
    app: &AppHandle,
    ffmpeg: &Path,
    run_args: &[String],
    log_file: &Path,
    out_path: &Path,
    is_copy: bool,
    total_bytes: u64,
    total_dur: f64,
    cancel_flag: &AtomicBool,
) -> Result<i32, String> {
    let log_fd = OpenOptions::new()
        .create(true)
        .append(true)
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
    // 运行循环独占子进程句柄；取消与退出都只置 cancel_flag，由循环统一结束进程。
    // 句柄精确对应这一个 ffmpeg，不会像按 PID 结束那样有 PID 被复用后误杀的风险
    let saw_pipe_progress = Arc::new(AtomicBool::new(false));
    let reader_handle = child.stdout.take().map(|stdout| {
        let app_c = app.clone();
        let saw_c = saw_pipe_progress.clone();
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
                        if total_dur > 0.0 {
                            if let Some(sec) = cur_sec {
                                saw_c.store(true, Ordering::Relaxed);
                                let raw = ((sec / total_dur) * 100.0).round().clamp(1.0, 99.0) as i32;
                                let elapsed_ok = last_emit.elapsed() >= Duration::from_millis(350);
                                if is_end || raw > last_pct || elapsed_ok {
                                    last_pct = last_pct.max(raw);
                                    last_emit = Instant::now();
                                    let prefix = if is_copy { "无损拼接中" } else { "重编码处理中" };
                                    let mut msg = format!(
                                        "{} {}% · {} / {}",
                                        prefix,
                                        last_pct,
                                        fmt_dur(sec),
                                        fmt_dur(total_dur)
                                    );
                                    if !cur_speed.is_empty() {
                                        msg.push_str(&format!(" · {}", cur_speed));
                                    }
                                    let _ = app_c.emit(
                                        "concat-progress",
                                        ConcatProgressPayload {
                                            percent: last_pct.max(0) as u32,
                                            message: msg,
                                            stage: if is_copy { "copy" } else { "reencode" }.into(),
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

    let mut last_byte_pct: i32 = -1;
    let mut last_byte_emit = Instant::now() - Duration::from_secs(1);
    let exit_code = loop {
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = reader_handle {
                let _ = h.join();
            }
            return Ok(CODE_CANCELLED);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if is_copy && total_bytes > 0 && !saw_pipe_progress.load(Ordering::Relaxed) {
                    if let Ok(meta) = fs::metadata(out_path) {
                        let raw = ((meta.len() as f64 / total_bytes as f64) * 100.0)
                            .floor()
                            .clamp(0.0, 99.0) as i32;
                        let elapsed_ok = last_byte_emit.elapsed() >= Duration::from_millis(400);
                        if raw > last_byte_pct || elapsed_ok {
                            last_byte_pct = last_byte_pct.max(raw);
                            last_byte_emit = Instant::now();
                            let _ = app.emit(
                                "concat-progress",
                                ConcatProgressPayload {
                                    percent: last_byte_pct.max(0) as u32,
                                    message: format!(
                                        "无损拼接中 {}% · {} / {}",
                                        last_byte_pct,
                                        fmt_size(meta.len()),
                                        fmt_size(total_bytes)
                                    ),
                                    stage: "copy".into(),
                                },
                            );
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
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

#[tauri::command]
pub fn vc_concat_get_config() -> ConcatConfig {
    let p = concat_config_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(cfg) = serde_json::from_str::<ConcatConfig>(&raw) {
            return cfg;
        }
    }
    ConcatConfig::default()
}

#[tauri::command]
pub fn vc_concat_set_config(cfg: ConcatConfig) -> Result<(), String> {
    crate::storage::write_json_atomic(&concat_config_path(), &cfg)
}

#[tauri::command]
pub fn vc_concat_get_history() -> Vec<ConcatHistoryEntry> {
    let mut list = load_history_raw();
    list.truncate(MAX_HISTORY);
    for e in &mut list {
        e.exists = Path::new(&e.out_path).is_file();
    }
    list
}

#[tauri::command]
pub fn vc_concat_delete_history(id: String) -> Vec<ConcatHistoryEntry> {
    let mut list = load_history_raw();
    list.retain(|e| e.id != id);
    list.truncate(MAX_HISTORY);
    let _ = save_history_raw(&list);
    for e in &mut list {
        e.exists = Path::new(&e.out_path).is_file();
    }
    list
}

#[tauri::command]
pub fn vc_concat_clear_history() -> Result<(), String> {
    save_history_raw(&[])
}

#[tauri::command]
pub fn vc_concat_reveal_file(path: String) -> bool {
    crate::system::reveal_in_folder(&path).ok
}

#[tauri::command]
pub fn vc_concat_play_file(path: String) -> bool {
    let p = path.trim();
    if p.is_empty() || !Path::new(p).is_file() {
        return false;
    }
    // 用系统默认程序打开：不经 cmd.exe，文件名里的 & 等字符不会被当成命令
    crate::system::shell_open(p).ok
}

#[tauri::command]
pub fn vc_concat_status() -> ConcatEnvStatus {
    match resolve_tool("ffmpeg") {
        Some(p) => ConcatEnvStatus {
            available: true,
            ffmpeg_path: p.to_string_lossy().to_string(),
            reason: String::new(),
        },
        None => ConcatEnvStatus {
            available: false,
            ffmpeg_path: String::new(),
            reason: "缺少 bin/ffmpeg.exe".into(),
        },
    }
}

#[tauri::command]
pub fn vc_concat_list_videos(dir: String) -> Vec<String> {
    let path = Path::new(dir.trim());
    if !path.is_dir() {
        return vec![];
    }
    let Ok(rd) = fs::read_dir(path) else {
        return vec![];
    };
    let mut files: Vec<String> = rd
        .flatten()
          .map(|e| e.path())
          .filter(|p| p.is_file() && is_video_ext(p) && !is_merged_output(p))
          .map(|p| p.to_string_lossy().to_string())
          .collect();
      files.sort_by(|a, b| {
        let na = Path::new(a).file_name().and_then(|s| s.to_str()).unwrap_or(a);
        let nb = Path::new(b).file_name().and_then(|s| s.to_str()).unwrap_or(b);
        natural_cmp(na, nb)
    });
    files
}

#[tauri::command]
pub fn vc_concat_check_compat(items: Vec<ProbeItem>) -> CompatResult {
    check_compatibility(&items)
}

#[tauri::command]
pub async fn vc_concat_analyze(files: Vec<String>) -> AnalyzeConcatResult {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(ffmpeg) = resolve_tool("ffmpeg") else {
            return AnalyzeConcatResult {
                ok: false,
                items: vec![],
                total: 0,
                total_duration: 0.0,
                can_copy_all: false,
                compat_reason: String::new(),
                all_have_audio: false,
                error: "找不到 bin/ffmpeg.exe".into(),
            };
        };

        let mut seen = HashSet::new();
        let mut uniq = Vec::new();
        for raw in files {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_lowercase();
            if seen.insert(key) {
                let p = PathBuf::from(trimmed);
                if p.is_file() {
                    uniq.push(p);
                }
            }
        }
        if uniq.is_empty() {
            return AnalyzeConcatResult {
                ok: false,
                items: vec![],
                total: 0,
                total_duration: 0.0,
                can_copy_all: false,
                compat_reason: String::new(),
                all_have_audio: false,
                error: "没有找到有效的视频文件".into(),
            };
        }

        let probed = probe_files_parallel(&ffmpeg, &uniq);

        let final_order = stable_arrange(probed);
        let compat = check_compatibility(&final_order);
        let total_dur = final_order.iter().map(|i| i.duration).sum();
        let all_audio = final_order.iter().all(|i| i.has_audio);

        AnalyzeConcatResult {
            ok: true,
            total: final_order.len(),
            items: final_order,
            total_duration: total_dur,
            can_copy_all: compat.can_copy,
            compat_reason: compat.reason,
            all_have_audio: all_audio,
            error: String::new(),
        }
    })
    .await
    .unwrap_or_else(|e| AnalyzeConcatResult {
        ok: false,
        items: vec![],
        total: 0,
        total_duration: 0.0,
        can_copy_all: false,
        compat_reason: String::new(),
        all_have_audio: false,
        error: e.to_string(),
    })
}

#[tauri::command]
pub fn vc_concat_cancel(state: State<'_, ConcatState>) -> bool {
    let Ok(guard) = state.active.lock() else {
        return false;
    };
    // 只置标志，由运行循环用它持有的进程句柄结束 ffmpeg
    match guard.as_ref() {
        Some(job) => {
            job.cancel_flag.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

struct ConcatJobGuard(AppHandle);

impl Drop for ConcatJobGuard {
    fn drop(&mut self) {
        use tauri::Manager;
        let Some(state) = self.0.try_state::<ConcatState>() else {
            return;
        };
        if let Ok(mut guard) = state.active.lock() {
            *guard = None;
            drop(guard);
        }
        drop(state);
    }
}

#[tauri::command]
pub async fn vc_concat_start(
    app: AppHandle,
    state: State<'_, ConcatState>,
    req: ConcatStartRequest,
) -> Result<ConcatDoneResult, String> {
    if req.files.len() < 2 {
        return Err("至少需要选择 2 个视频才能拼接".into());
    }
    let ffmpeg = resolve_tool("ffmpeg").ok_or_else(|| "找不到 bin/ffmpeg.exe".to_string())?;
    let out_path = PathBuf::from(req.out_path.trim());
    if out_path.exists() {
        return Err(format!("输出文件已存在：{}（请先删除或改名）", out_path.display()));
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| format!("无法创建输出目录：{}", e))?;
        }
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    // 临时目录名在登记任务时就确定，退出时据此清理
    let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    {
        let mut guard = state.active.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("已有拼接任务正在进行中".into());
        }
        *guard = Some(ActiveJob {
            cancel_flag: cancel_flag.clone(),
            out_path: out_path.clone(),
            stamp: stamp.clone(),
        });
    }
    let _job_guard = ConcatJobGuard(app.clone());

    let job_res = tauri::async_runtime::spawn_blocking(move || -> Result<ConcatDoneResult, String> {
        // 前端传入的探测结果必须与文件列表逐位对应，否则静音补齐时长 / 目标规格会用错
        let items: Vec<ProbeItem> = match req.items {
            Some(v) if v.len() == req.files.len() => {
                let aligned = v
                    .iter()
                    .zip(req.files.iter())
                    .all(|(item, file)| same_path(&item.file, file));
                if !aligned {
                    return Err("探测结果与所选文件不对应，请刷新列表后重试".into());
                }
                v
            }
            _ => {
                let paths: Vec<PathBuf> = req.files.iter().map(PathBuf::from).collect();
                probe_files_parallel(&ffmpeg, &paths)
            }
        };
        if items.len() != req.files.len() {
            return Err("无法完整探测所选视频的参数".into());
        }

        let compat = check_compatibility(&items);
        let use_copy = match req.mode.as_str() {
            "copy" => true,
            "reencode" => false,
            _ => compat.can_copy,
        };

        let check_unknown_silent = || -> Result<(), String> {
            let unknown: Vec<&str> = items
                .iter()
                .filter(|it| !it.has_audio && it.duration <= 0.0)
                .map(|it| {
                    if it.base.is_empty() {
                        it.file.as_str()
                    } else {
                        it.base.as_str()
                    }
                })
                .collect();
            if !unknown.is_empty() {
                let all_silent = items.iter().all(|it| !it.has_audio);
                let way_out = if all_silent {
                    "可以改用「直接合并」，或先把这些视频单独转码"
                } else {
                    "请先把这些视频单独转码（或补上音轨）后再拼接"
                };
                // 拼成一整行：界面底栏是单行的，完整内容靠悬停查看
                return Err(format!(
                    "以下 {} 个视频没有音轨且无法确定时长，重编码时没法给它补齐静音轨：{}。{}",
                    unknown.len(),
                    unknown.join("、"),
                    way_out
                ));
            }
            Ok(())
        };

        // 重编码时会给没有音轨的视频补一段静音，时长取视频时长；时长未知的视频（探测不到时长）
        // 没法对齐，补出来的静音会和画面错位，所以直接报错点名文件
        if !use_copy {
            check_unknown_silent()?;
        }

        let total_dur: f64 = items.iter().map(|i| i.duration).sum();
        let total_bytes: u64 = req
            .files
            .iter()
            .map(|f| fs::metadata(f).map(|m| m.len()).unwrap_or(0))
            .sum();
        let has_any_audio = items.iter().any(|i| i.has_audio);
        let use_faststart = total_bytes < FOUR_GB;

        let required_space =
            estimate_required_space_with(use_copy, use_faststart, total_bytes, total_dur);
        if let Some(free_space) = query_free_disk_space(&out_path) {
            if free_space < required_space {
                return Err(format!(
                    "输出磁盘可用空间不足：当前可用 {}，预计至少需要 {}（请清理磁盘或更换输出目录）",
                    fmt_size(free_space),
                    fmt_size(required_space)
                ));
            }
        }

        let job_dir = concat_temp_root().join(&stamp);
        fs::create_dir_all(&job_dir).map_err(|e| format!("创建临时任务目录失败：{}", e))?;
        let list_file = job_dir.join("concat.txt");
        // ffmpeg 的 -progress 输出目标：写到标准输出，由运行循环读取并换算成百分比
        let progress_file = PathBuf::from("pipe:1");
        let log_file = job_dir.join("ffmpeg.log");

        let out_name = out_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("merged.mp4")
            .to_string();

        let run_reencode = || -> Result<(i32, String), String> {
            check_unknown_silent()?;
            let codec = norm_codec(&req.codec);
            let crf = req.crf.clamp(14, 35);
            let _ = app.emit(
                "concat-progress",
                ConcatProgressPayload {
                    percent: 1,
                    message: "正在检测编码器…".into(),
                    stage: "prepare".into(),
                },
            );
            let chosen_accel = resolve_accel(&ffmpeg, &req.hw_accel, codec, crf);

            let args = build_reencode_args(
                &req.files,
                &items,
                chosen_accel,
                codec,
                crf,
                use_faststart,
                &progress_file,
                &out_path,
            );
            let _ = app.emit(
                "concat-progress",
                ConcatProgressPayload {
                    percent: 1,
                    message: format!(
                        "启动 {} ({}) 重编码…",
                        chosen_accel.to_ascii_uppercase(),
                        codec.to_ascii_uppercase()
                    ),
                    stage: "reencode".into(),
                },
            );

            let mut c = run_ffmpeg_with_progress(
                &app,
                &ffmpeg,
                &args,
                &log_file,
                &out_path,
                false,
                total_bytes,
                total_dur,
                &cancel_flag,
            )?;

            if c != CODE_CANCELLED
                && c != 0
                && chosen_accel != "cpu"
                && !cancel_flag.load(Ordering::Relaxed)
            {
                let _ = fs::remove_file(&out_path);
                let _ = app.emit(
                    "concat-progress",
                    ConcatProgressPayload {
                        percent: 1,
                        message: format!(
                            "{} 硬件编码失败，自动切换 CPU ({}) 重试…",
                            chosen_accel.to_ascii_uppercase(),
                            codec.to_ascii_uppercase()
                        ),
                        stage: "reencode".into(),
                    },
                );
                let cpu_args = build_reencode_args(
                    &req.files,
                    &items,
                    "cpu",
                    codec,
                    crf,
                    use_faststart,
                    &progress_file,
                    &out_path,
                );
                c = run_ffmpeg_with_progress(
                    &app,
                    &ffmpeg,
                    &cpu_args,
                    &log_file,
                    &out_path,
                    false,
                    total_bytes,
                    total_dur,
                    &cancel_flag,
                )?;
                Ok((c, format!("reencode-cpu-{}", codec)))
            } else {
                Ok((c, format!("reencode-{}-{}", chosen_accel, codec)))
            }
        };

        let mut actual_copy = use_copy;
        let mut already_verified = false;
        let used_mode;
        let code = if use_copy {
            let list_lines: Vec<String> = req
                .files
                .iter()
                .map(|f| format!("file '{}'", f.replace('\\', "/").replace('\'', "'\\''")))
                .collect();
            fs::write(&list_file, format!("{}\r\n", list_lines.join("\r\n")))
                .map_err(|e| format!("写入拼接列表失败：{}", e))?;
            let args = build_copy_args(&list_file, has_any_audio, use_faststart, &progress_file, &out_path);
            let _ = app.emit(
                "concat-progress",
                ConcatProgressPayload {
                    percent: 1,
                    message: "启动零转码无损拼接…".into(),
                    stage: "copy".into(),
                },
            );
            let c = run_ffmpeg_with_progress(
                &app,
                &ffmpeg,
                &args,
                &log_file,
                &out_path,
                true,
                total_bytes,
                total_dur,
                &cancel_flag,
            )?;
            let copy_verify_err = if c == 0 && !cancel_flag.load(Ordering::Relaxed) {
                let _ = app.emit(
                    "concat-progress",
                    ConcatProgressPayload {
                        percent: 99,
                        message: "正在校验输出文件完整性…".into(),
                        stage: "verify".into(),
                    },
                );
                verify_output(&ffmpeg, &out_path, total_dur, total_bytes, has_any_audio).err()
            } else {
                None
            };
            if c == 0 && copy_verify_err.is_none() {
                already_verified = true;
                used_mode = "copy".to_string();
                c
            } else if req.mode == "auto"
                && c != CODE_CANCELLED
                && !cancel_flag.load(Ordering::Relaxed)
            {
                let _ = fs::remove_file(&out_path);
                let _ = app.emit(
                    "concat-progress",
                    ConcatProgressPayload {
                        percent: 1,
                        message: "无损直拷遇到流参数不兼容，自动切换重编码合并…".into(),
                        stage: "reencode".into(),
                    },
                );
                actual_copy = false;
                let (rc, mode) = run_reencode()?;
                used_mode = mode;
                rc
            } else {
                if let Some(reason) = copy_verify_err {
                    let _ = fs::remove_file(&out_path);
                    let _ = fs::remove_dir_all(&job_dir);
                    return Err(format!("文件已生成但校验失败：{}", reason));
                }
                used_mode = "copy".to_string();
                c
            }
        } else {
            let (rc, mode) = run_reencode()?;
            used_mode = mode;
            rc
        };

        if code == CODE_CANCELLED || cancel_flag.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_dir_all(&job_dir);
            return Ok(ConcatDoneResult {
                ok: false,
                cancelled: true,
                out_path: out_path.to_string_lossy().to_string(),
                out_name,
                size: 0,
                used_mode,
                cleaned_count: 0,
                message: "已取消拼接".into(),
            });
        }

        if code != 0 {
            let tail = fs::read_to_string(&log_file)
                .unwrap_or_default()
                .lines()
                .rev()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ");
            let saved = keep_error_log(&log_file);
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_dir_all(&job_dir);
            return Err(format!(
                "ffmpeg 退出码 {}{}{}",
                code,
                if tail.is_empty() {
                    String::new()
                } else {
                    format!("：{}", tail.chars().take(260).collect::<String>())
                },
                match saved {
                    Some(p) => format!("（完整日志：{}）", p.display()),
                    None => String::new(),
                }
            ));
        }

        if !already_verified {
            let _ = app.emit(
                "concat-progress",
                ConcatProgressPayload {
                    percent: 99,
                    message: "正在校验输出文件完整性…".into(),
                    stage: "verify".into(),
                },
            );
            if let Err(reason) = verify_output(
                &ffmpeg,
                &out_path,
                total_dur,
                if actual_copy { total_bytes } else { 0 },
                has_any_audio,
            ) {
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_dir_all(&job_dir);
                return Err(format!("文件已生成但校验失败：{}", reason));
            }
        }

        let size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        let _ = fs::remove_dir_all(&job_dir);

        let (cleaned_count, clean_failed) = match req.after_action.as_str() {
            "trash" | "delete" => {
                let _ = app.emit(
                    "concat-progress",
                    ConcatProgressPayload {
                        percent: 99,
                        message: if req.after_action == "trash" {
                            "校验通过，正在将原分段移至回收站…".into()
                        } else {
                            "校验通过，正在删除原分段…".into()
                        },
                        stage: "cleanup".into(),
                    },
                );
                cleanup_sources(&req.files, &out_path, &req.after_action)
            }
            _ => (0, 0),
        };

        let _ = app.emit(
            "concat-progress",
            ConcatProgressPayload {
                percent: 100,
                message: format!("输出 {}", fmt_size(size)),
                stage: "done".into(),
            },
        );

        let action_label = if req.after_action == "trash" {
            "移至回收站"
        } else {
            "删除"
        };
        let clean_note = if cleaned_count > 0 && clean_failed == 0 {
            if req.after_action == "trash" {
                format!("，已移 {} 个原分段至回收站", cleaned_count)
            } else {
                format!("，已删除 {} 个原分段", cleaned_count)
            }
        } else if cleaned_count > 0 && clean_failed > 0 {
            format!(
                "，已{} {} 个原分段（{} 个失败，可能被其他程序占用）",
                action_label, cleaned_count, clean_failed
            )
        } else if clean_failed > 0 {
            format!(
                "，原分段{}失败（{} 个文件可能被其他程序占用）",
                action_label, clean_failed
            )
        } else {
            String::new()
        };

        let out_path_str = out_path.to_string_lossy().to_string();
        let now = Local::now();
        append_history_entry(ConcatHistoryEntry {
            id: format!("{}_{}", now.timestamp_millis(), req.files.len()),
            ts: now.timestamp_millis(),
            time_str: now.format("%Y-%m-%d %H:%M:%S").to_string(),
            out_name: out_name.clone(),
            out_path: out_path_str.clone(),
            size,
            duration: total_dur,
            segment_count: req.files.len(),
            used_mode: used_mode.clone(),
            cleaned_count,
            exists: true,
        });

        Ok(ConcatDoneResult {
            ok: true,
            cancelled: false,
            out_path: out_path_str,
            message: format!("完成：{}（{}）{}", out_name, fmt_size(size), clean_note),
            out_name,
            size,
            used_mode,
            cleaned_count,
        })
    })
    .await;

    if let Ok(mut guard) = state.active.lock() {
        *guard = None;
    }

    job_res.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_seq() {
        assert_eq!(split_seq("movie_1"), Some(("movie".into(), 1)));
        assert_eq!(split_seq("movie-02"), Some(("movie".into(), 2)));
        assert_eq!(split_seq("movie(3)"), Some(("movie".into(), 3)));
        assert_eq!(split_seq("movie[4]"), Some(("movie".into(), 4)));
        assert_eq!(split_seq("movie.part5"), Some(("movie".into(), 5)));
        assert_eq!(split_seq("movie②"), Some(("movie".into(), 2)));
        assert_eq!(split_seq("abc1"), Some(("abc".into(), 1)));
        assert_eq!(split_seq("2046"), None);
    }

    #[test]
    fn test_stable_arrange() {
        let mk = |name: &str| ProbeItem {
            file: format!("C:\\{}", name),
            base: name.into(),
            size: 100,
            codec: "h264".into(),
            profile: "High".into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            tbr: 30.0,
            tbn: "30k".into(),
            duration: 10.0,
            has_audio: true,
            audio_codec: "aac".into(),
            sample_rate: 48000,
            channels: 2,
            codec_label: "h264 1920x1080".into(),
        };
        let arranged = stable_arrange(vec![mk("clip_2.mp4"), mk("solo.mp4"), mk("clip_1.mp4")]);
        let names: Vec<&str> = arranged.iter().map(|i| i.base.as_str()).collect();
        assert_eq!(names, vec!["clip_1.mp4", "clip_2.mp4", "solo.mp4"]);
    }

    #[test]
    fn test_parse_ffmpeg_probe_output() {
        let sample = r#"Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'test.mp4':
  Duration: 00:12:34.50, start: 0.000000, bitrate: 3200 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709), 1920x1080 [SAR 1:1 DAR 16:9], 29.97 fps, 29.97 tbr, 30k tbn (default)
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 128 kb/s (default)
  Stream #0:2[0x0]: Video: mjpeg (Baseline), yuvj420p, 640x360 [SAR 1:1 DAR 16:9], 90k tbr, 90k tbn (attached pic)
"#;
        let p = parse_ffmpeg_probe_stderr(Path::new("C:\\test.mp4"), 12345, sample);
        assert_eq!(p.codec, "h264");
        assert_eq!(p.profile, "High");
        assert_eq!(p.pix_fmt, "yuv420p");
        assert_eq!(p.width, 1920);
        assert_eq!(p.height, 1080);
        assert!((p.fps - 29.97).abs() < 0.01);
        assert_eq!(p.tbn, "30k");
        assert!((p.duration - 754.5).abs() < 0.01);
        assert!(p.has_audio);
        assert_eq!(p.audio_codec, "aac");
        assert_eq!(p.sample_rate, 48000);
        assert_eq!(p.channels, 2);
    }

    #[test]
    fn test_check_compatibility() {
        let base = ProbeItem {
            file: "a.mp4".into(),
            base: "a.mp4".into(),
            size: 100,
            codec: "h264".into(),
            profile: "High".into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            tbr: 30.0,
            tbn: "30k".into(),
            duration: 10.0,
            has_audio: true,
            audio_codec: "aac".into(),
            sample_rate: 48000,
            channels: 2,
            codec_label: "h264 1920x1080".into(),
        };
        let mut same = base.clone();
        same.base = "b.mp4".into();
        assert!(check_compatibility(&[base.clone(), same]).can_copy);

        let mut diff_res = base.clone();
        diff_res.width = 1280;
        let r1 = check_compatibility(&[base.clone(), diff_res]);
        assert!(!r1.can_copy);
        assert!(r1.reason.contains("分辨率"));

        let mut no_audio = base.clone();
        no_audio.has_audio = false;
        let r2 = check_compatibility(&[base, no_audio]);
        assert!(!r2.can_copy);
        assert!(r2.reason.contains("音轨"));
    }

    #[test]
    fn test_encoder_args_matrix() {
        let mk = |name: &str| ProbeItem {
            file: name.into(),
            base: name.into(),
            size: 100,
            codec: "h264".into(),
            profile: "High".into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            fps: 30.0,
            tbr: 30.0,
            tbn: "30k".into(),
            duration: 10.0,
            has_audio: true,
            audio_codec: "aac".into(),
            sample_rate: 48000,
            channels: 2,
            codec_label: "h264 1920x1080".into(),
        };
        let files = vec!["a.mp4".into(), "b.mp4".into()];
        let items = vec![mk("a.mp4"), mk("b.mp4")];
        let prog = Path::new("p.txt");
        let out = Path::new("out.mp4");

        let nv_h264 = build_reencode_args(&files, &items, "nvenc", "h264", 23, true, prog, out);
        assert!(nv_h264.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(nv_h264.windows(2).any(|w| w == ["-cq", "23"]));

        let qsv_hevc = build_reencode_args(&files, &items, "qsv", "hevc", 22, false, prog, out);
        assert!(qsv_hevc.windows(2).any(|w| w == ["-init_hw_device", "qsv=hw"]));
        assert!(qsv_hevc.windows(2).any(|w| w == ["-c:v", "hevc_qsv"]));
        assert!(qsv_hevc.windows(2).any(|w| w == ["-global_quality", "22"]));
        assert!(qsv_hevc.windows(2).any(|w| w == ["-tag:v", "hvc1"]));

        let mkv_hevc = build_reencode_args(&files, &items, "cpu", "hevc", 23, false, prog, Path::new("out.mkv"));
        assert!(!mkv_hevc.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(!nv_h264.windows(2).any(|w| w == ["-tag:v", "hvc1"]));

        let cpu_av1 = build_reencode_args(&files, &items, "cpu", "av1", 28, false, prog, out);
        assert!(cpu_av1.windows(2).any(|w| w == ["-c:v", "libsvtav1"]));
        assert!(cpu_av1.windows(2).any(|w| w == ["-preset", "6"]));
        assert!(cpu_av1.windows(2).any(|w| w == ["-crf", "28"]));

        assert_eq!(encoder_name_for("qsv", "av1"), "av1_qsv");
        assert_eq!(encoder_name_for("nvenc", "av1"), "av1_nvenc");
        assert_eq!(encoder_name_for("amf", "hevc"), "hevc_amf");
    }

    #[test]
    fn test_copy_args_skip_attached_pic_and_map_audio_conditionally() {
        let list = Path::new("concat.txt");
        let prog = Path::new("pipe:1");
        let out = Path::new("out.mp4");

        // 大写 V：只取真正的视频流，mp4 内嵌的封面图不会被当成画面拼进去
        let with_audio = build_copy_args(list, true, false, prog, out);
        assert!(with_audio.windows(2).any(|w| w == ["-map", "0:V:0"]));
        assert!(!with_audio.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(with_audio.windows(2).any(|w| w == ["-map", "0:a:0"]));

        // 没有音轨时不映射音频，避免 ffmpeg 因找不到音频流而失败
        let no_audio = build_copy_args(list, false, false, prog, out);
        assert!(!no_audio.windows(2).any(|w| w == ["-map", "0:a:0"]));

        // faststart 只在需要时加 movflags
        assert!(!with_audio.windows(2).any(|w| w == ["-movflags", "+faststart"]));
        let fast = build_copy_args(list, true, true, prog, out);
        assert!(fast.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        // 进度输出到标准输出，由运行循环读取
        assert!(with_audio.windows(2).any(|w| w == ["-progress", "pipe:1"]));
    }

    #[test]
    fn test_same_path_ignores_case_and_slash_direction() {
        assert!(same_path(r"D:\Videos\a.mp4", r"D:\Videos\a.mp4"));
        assert!(same_path(r"D:\Videos\a.mp4", r"d:\videos\A.mp4"));
        assert!(same_path("D:/Videos/a.mp4", r"D:\Videos\a.mp4"));
        assert!(same_path(r"  D:\Videos\a.mp4  ", r"D:\Videos\a.mp4"));

        assert!(!same_path(r"D:\Videos\a.mp4", r"D:\Videos\b.mp4"));
        assert!(!same_path(r"D:\Videos\a.mp4", r"E:\Videos\a.mp4"));
    }

    #[test]
    fn test_natural_sort_and_merged_filter() {
        let mut v = vec!["(10).mp4", "(2).mp4", "(1).mp4", "a-11.mp4", "a-9.mp4"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["(1).mp4", "(2).mp4", "(10).mp4", "a-9.mp4", "a-11.mp4"]);
        assert!(is_merged_output(Path::new("D:\\x\\abc_merged.mp4")));
        assert!(is_merged_output(Path::new("ABC_MERGED.mkv")));
        assert!(!is_merged_output(Path::new("abc-1.mp4")));
    }

    #[test]
    fn test_disk_space_and_shell_norm() {
        let free = query_free_disk_space(&std::env::temp_dir().join("nonexistent_out.mp4"));
        assert!(free.is_some());
        assert!(free.unwrap() > 0);

        let copy_req = estimate_required_space_with(true, false, 100 * 1024 * 1024, 60.0);
        assert_eq!(copy_req, 116 * 1024 * 1024);

        // 无损直拷 + faststart 的峰值占用约为两倍
        let copy_faststart_req = estimate_required_space_with(true, true, 100 * 1024 * 1024, 60.0);
        assert_eq!(copy_faststart_req, 232 * 1024 * 1024);

        let reenc_req = estimate_required_space_with(false, true, 500 * 1024 * 1024, 120.0);
        assert!(reenc_req >= 32 * 1024 * 1024 && reenc_req <= 500 * 1024 * 1024);

        let norm = normalize_for_shell_op(Path::new(r"\\?\D:\Videos\a/b.mp4")).unwrap();
        assert_eq!(norm, r"D:\Videos\a\b.mp4");
    }

    #[test]
    fn test_parse_ffmpeg_progress_values() {
        assert_eq!(parse_out_time_us("12500000"), Some(12.5));
        assert_eq!(parse_out_time_us("0"), Some(0.0));
        assert_eq!(parse_out_time_us("-500"), None);
        assert_eq!(parse_out_time_us("N/A"), None);
        assert_eq!(parse_out_time_us(" "), None);

        assert_eq!(parse_out_time_hms("01:02:03.500000"), Some(3723.5));
        assert_eq!(parse_out_time_hms("00:00:15"), Some(15.0));
        assert_eq!(parse_out_time_hms("-00:00:01.000000"), None);
        assert_eq!(parse_out_time_hms("N/A"), None);
        assert_eq!(parse_out_time_hms("12:34"), None);
    }
}
