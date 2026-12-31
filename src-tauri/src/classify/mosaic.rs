use crate::subprocess::output_with_timeout;
use super::classifier::MosaicResult;
use super::config::app_data_dir;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const IMG_SIZE: usize = 640;
const FRAME_BYTES: usize = IMG_SIZE * IMG_SIZE * 3;
const MODEL_FILE_NAME: &str = "lada_mosaic_detection_model_v4_fast.onnx";
/// 模型的检测输出张量名（[1, 38, 8400]，含框坐标与各类置信度）
const MODEL_OUTPUT_NAME: &str = "output0";
/// 单次 ffmpeg 调用（读时长 / 抽一帧）的最长等待时间
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(15);
/// 检测缓存每累计多少个结果落盘一次
const CACHE_FLUSH_EVERY: usize = 20;
/// 缓存最大条目数（优先保留手动标记与最近检测的条目）
const MOSAIC_CACHE_MAX: usize = 5000;

/// 全局 ONNX Runtime 环境。用 Mutex 而不是 OnceLock：初始化失败时不缓存错误，
/// 用户补上 / 修复 onnxruntime.dll 后再点检测可以直接重试，不必重启程序
static ORT_ENV: Mutex<Option<Result<Environment, String>>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicStatus {
    pub available: bool,
    pub model_path: String,
    pub dll_path: String,
    pub ffmpeg_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheEntry {
    sig: String,
    ts: u64,
    data: MosaicResult,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicProgressEvent {
    pub done: usize,
    pub total: usize,
    pub current_file: String,
    pub cached: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicBatchResult {
    pub ok: bool,
    pub cancelled: bool,
    pub total: usize,
    pub done: usize,
    pub cached: usize,
}

pub(crate) fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 模型随发布包放在程序同级（models/ 或程序目录下）
pub fn resolve_model_path() -> Option<PathBuf> {
    let base = exe_dir();
    let candidates = [
        base.join("models").join(MODEL_FILE_NAME),
        base.join(MODEL_FILE_NAME),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

pub fn resolve_ort_dll() -> Option<PathBuf> {
    let base = exe_dir();
    let candidates = [
        base.join("onnxruntime.dll"),
        base.join("bin").join("onnxruntime.dll"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

pub fn resolve_tool(name: &str) -> Option<PathBuf> {
    let exe_name = format!("{}.exe", name);
    let base = exe_dir();
    let candidates = [
        base.join("bin").join(&exe_name),
        base.join(&exe_name),
        // 常见的系统级安装位置；再找不到则回退到 PATH
        PathBuf::from("C:\\Program Files\\ffmpeg\\bin").join(&exe_name),
    ];
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join(&exe_name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn get_status() -> MosaicStatus {
    let model = resolve_model_path();
    let dll = resolve_ort_dll();
    let ffmpeg = resolve_tool("ffmpeg");

    let mut missing = Vec::new();
    if model.is_none() {
        missing.push("缺少模型文件 models/lada_mosaic_detection_model_v4_fast.onnx");
    }
    if dll.is_none() {
        missing.push("缺少 onnxruntime.dll");
    }
    if ffmpeg.is_none() {
        missing.push("缺少 bin/ffmpeg.exe");
    }

    MosaicStatus {
        available: missing.is_empty(),
        model_path: model
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        dll_path: dll
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        ffmpeg_path: ffmpeg
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        reason: missing.join("；"),
    }
}

fn cache_file_path() -> PathBuf {
    app_data_dir().join("mosaic_cache.json")
}

fn load_cache() -> HashMap<String, CacheEntry> {
    let p = cache_file_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(map) = serde_json::from_str::<HashMap<String, CacheEntry>>(&raw) {
            return map;
        }
    }
    HashMap::new()
}

fn prune_cache(map: &mut HashMap<String, CacheEntry>) {
    prune_cache_to(map, MOSAIC_CACHE_MAX);
}

fn prune_cache_to(map: &mut HashMap<String, CacheEntry>, max_entries: usize) {
    if map.len() <= max_entries {
        return;
    }
    let mut entries: Vec<(String, CacheEntry)> = map.drain().collect();
    entries.sort_by(|a, b| {
        b.1.data
            .manual
            .cmp(&a.1.data.manual)
            .then_with(|| b.1.ts.cmp(&a.1.ts))
    });
    entries.truncate(max_entries);
    for (k, v) in entries {
        map.insert(k, v);
    }
}

fn save_cache(map: &mut HashMap<String, CacheEntry>) -> Result<(), String> {
    prune_cache(map);
    crate::storage::write_json_atomic(&cache_file_path(), map)
}

fn file_cache_sig(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some(format!("{}_{}", meta.len(), mtime_ms))
}

pub fn get_cached_map(file_paths: &[String]) -> HashMap<String, MosaicResult> {
    let cache = load_cache();
    let mut out = HashMap::new();
    for p in file_paths {
        let key = p.to_lowercase();
        if let Some(entry) = cache.get(&key) {
            if let Some(sig) = file_cache_sig(Path::new(p)) {
                if entry.sig == sig {
                    out.insert(p.clone(), entry.data.clone());
                }
            }
        }
    }
    out
}

pub fn set_override(file_path: &str, label: &str) -> Result<(), String> {
    let mut cache = load_cache();
    let key = file_path.to_lowercase();
    if label.is_empty() {
        cache.remove(&key);
    } else if let Some(sig) = file_cache_sig(Path::new(file_path)) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        cache.insert(
            key,
            CacheEntry {
                sig,
                ts: now_ms,
                data: MosaicResult {
                    file: file_path.to_string(),
                    ok: true,
                    label: label.to_string(),
                    max_conf: 1.0,
                    hit_frames: 0,
                    strong_hits: 0,
                    checked_frames: 0,
                    duration: 0,
                    ms: 0,
                    manual: true,
                    error: None,
                },
            },
        );
    }
    save_cache(&mut cache)
}

fn ensure_ort_env(dll_path: &Path) -> Result<Environment, String> {
    // 已初始化成功的环境直接复用；失败不会被记录在槽里，所以每次都会重新尝试
    if let Ok(guard) = ORT_ENV.lock() {
        if let Some(res) = guard.as_ref() {
            return res.clone();
        }
    }
    let fresh = ort::init_from(dll_path)
        .map_err(|e| format!("加载 onnxruntime.dll 失败：{}", e))?
        .with_name("videocat")
        .with_telemetry(false)
        .build()
        .map_err(|e| format!("初始化 ONNX 环境失败：{}", e));
    if let Ok(mut guard) = ORT_ENV.lock() {
        // 只缓存成功的结果；失败时槽位保持为空，下次调用会重新尝试
        if fresh.is_ok() {
            *guard = Some(fresh.clone());
        }
    }
    fresh
}

fn create_session(dll_path: &Path, model_path: &Path) -> Result<Session, String> {
    let env = ensure_ort_env(dll_path)?;
    Session::builder(&env)
        .map_err(|e| format!("创建 ONNX 会话失败：{}", e))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| format!("配置 ONNX 优化级别失败：{}", e))?
        .commit_from_file(model_path)
        .map_err(|e| format!("加载 ONNX 模型失败：{}", e))
}

fn parse_ffmpeg_duration(stderr: &str) -> Option<f64> {
    let idx = stderr.find("Duration:")?;
    let after = stderr[idx + "Duration:".len()..].trim_start();
    let token = after.split([',', '\r', '\n', ' ']).next()?.trim();
    if token.is_empty() || token.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let mut parts = token.split(':');
    let h = parts.next()?.parse::<f64>().ok()?;
    let m = parts.next()?.parse::<f64>().ok()?;
    let s = parts.next()?.parse::<f64>().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    if total.is_finite() && total > 0.0 {
        Some(total)
    } else {
        None
    }
}

fn probe_duration(ffmpeg: &Path, file_path: &Path) -> Result<f64, String> {
    let out = output_with_timeout(
        Command::new(ffmpeg)
            .args(["-hide_banner", "-i"])
            .arg(file_path)
            .creation_flags(CREATE_NO_WINDOW),
        FFMPEG_TIMEOUT,
    )
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            "读取视频时长超时，已终止 ffmpeg".to_string()
        } else {
            format!("调用 ffmpeg 失败：{}", e)
        }
    })?;
    // ffmpeg -i <file> 不带输出文件时会故意返回退出码 1，元数据在 stderr 中
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Some(sec) = parse_ffmpeg_duration(&stderr) {
        return Ok(sec);
    }
    if stderr.contains("Duration: N/A") {
        return Ok(0.0);
    }
    let last_line = stderr
        .lines()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("未找到时长信息");
    Err(last_line.to_string())
}

fn extract_frame_rgb(ffmpeg: &Path, file_path: &Path, sec: f64) -> Option<Vec<u8>> {
    let vf = format!(
        "scale={0}:{0}:force_original_aspect_ratio=decrease,pad={0}:{0}:(ow-iw)/2:(oh-ih)/2:color=0x727272",
        IMG_SIZE
    );
    let out = output_with_timeout(
        Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{:.2}", sec),
                "-i",
            ])
            .arg(file_path)
            .args([
                "-frames:v",
                "1",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &vf,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .creation_flags(CREATE_NO_WINDOW),
        FFMPEG_TIMEOUT,
    )
    .ok()?;
    if !out.status.success() || out.stdout.len() < FRAME_BYTES {
        return None;
    }
    Some(out.stdout)
}

fn build_sample_times(duration: f64, count: usize) -> Vec<f64> {
    if duration < 3.0 {
        return vec![0.5];
    }
    let start_frac = if duration >= 120.0 { 0.16 } else { 0.10 };
    let end_frac = 0.88;
    let max_by_dur = (duration / 1.5).floor() as usize;
    let n = max_by_dur.min(count).max(3);
    let mut times = Vec::with_capacity(n);
    for i in 0..n {
        let frac = if n == 1 {
            0.5
        } else {
            start_frac + ((end_frac - start_frac) * (i as f64)) / ((n - 1) as f64)
        };
        times.push(duration * frac);
    }
    // 交错排序：先抽中间段再向两侧扩散，加速有码早停
    let mut ordered = Vec::with_capacity(times.len());
    let mut l = (times.len() - 1) as isize / 2;
    let mut r = (l + 1) as usize;
    while l >= 0 || r < times.len() {
        if l >= 0 {
            ordered.push(times[l as usize]);
            l -= 1;
        }
        if r < times.len() {
            ordered.push(times[r]);
            r += 1;
        }
    }
    ordered
}

fn rgb_to_nchw_f32(buf: &[u8]) -> Vec<f32> {
    let area = IMG_SIZE * IMG_SIZE;
    let mut data = vec![0.0f32; 3 * area];
    let inv = 1.0f32 / 255.0f32;
    for i in 0..area {
        let j = i * 3;
        data[i] = (buf[j] as f32) * inv;
        data[area + i] = (buf[j + 1] as f32) * inv;
        data[2 * area + i] = (buf[j + 2] as f32) * inv;
    }
    data
}

fn parse_mosaic_score(shape: &[i64], data: &[f32]) -> f32 {
    if shape.len() != 3 || shape[1] < 5 {
        return 0.0;
    }
    let anchors = shape[2] as usize;
    let w_off = 2 * anchors;
    let h_off = 3 * anchors;
    let c0_off = 4 * anchors;
    if c0_off + anchors > data.len() {
        return 0.0;
    }

    let mut max_conf = 0.0f32;
    for a in 0..anchors {
        let conf = data[c0_off + a];
        if conf < 0.40 {
            continue;
        }
        let bw = data[w_off + a];
        let bh = data[h_off + a];
        if bw < 14.0 || bh < 14.0 {
            continue;
        }
        if conf > max_conf {
            max_conf = conf;
        }
    }
    max_conf
}

fn detect_single_video(
    session: &mut Session,
    ffmpeg: &Path,
    file_path: &Path,
    samples: usize,
    cancel_flag: &AtomicBool,
) -> MosaicResult {
    let t0 = Instant::now();
    let file_str = file_path.to_string_lossy().to_string();
    if !file_path.is_file() {
        return MosaicResult {
            file: file_str,
            ok: false,
            label: "error".into(),
            max_conf: 0.0,
            hit_frames: 0,
            strong_hits: 0,
            checked_frames: 0,
            duration: 0,
            ms: t0.elapsed().as_millis() as u64,
            manual: false,
            error: Some("文件不存在".into()),
        };
    }

    let duration = match probe_duration(ffmpeg, file_path) {
        Ok(d) => d,
        Err(e) => {
            return MosaicResult {
                file: file_str,
                ok: false,
                label: "error".into(),
                max_conf: 0.0,
                hit_frames: 0,
                strong_hits: 0,
                checked_frames: 0,
                duration: 0,
                ms: t0.elapsed().as_millis() as u64,
                manual: false,
                error: Some(format!("无法读取视频时长：{}", e)),
            };
        }
    };

    let times = build_sample_times(duration, samples);
    let mut checked = 0u32;
    let mut hit_frames = 0u32;
    let mut strong_hits = 0u32;
    let mut max_conf = 0.0f32;

    let workers = times.len().clamp(1, 2);
    let next_idx = AtomicUsize::new(0);
    let stop_prefetch = AtomicBool::new(false);
    let (tx, rx) = sync_channel::<Vec<f32>>(2);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx_w = tx.clone();
            let next_ref = &next_idx;
            let stop_ref = &stop_prefetch;
            let times_ref = &times;
            scope.spawn(move || {
                loop {
                    if stop_ref.load(Ordering::Relaxed) || cancel_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= times_ref.len() {
                        break;
                    }
                    let Some(buf) = extract_frame_rgb(ffmpeg, file_path, times_ref[idx]) else {
                        continue;
                    };
                    if stop_ref.load(Ordering::Relaxed) || cancel_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let tensor_data = rgb_to_nchw_f32(&buf);
                    if tx_w.send(tensor_data).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        for tensor_data in rx {
            if cancel_flag.load(Ordering::Relaxed) {
                stop_prefetch.store(true, Ordering::Relaxed);
                break;
            }
            checked += 1;
            let Ok(input_tensor) = Tensor::from_array(([1usize, 3, IMG_SIZE, IMG_SIZE], tensor_data))
            else {
                continue;
            };
            let Ok(outputs) = session.run(ort::inputs![input_tensor]) else {
                continue;
            };
            // 按名字取检测输出：模型另有一个掩码原型输出（output1），按位置取容易在重新导出模型后拿错
            let conf = outputs
                .get(MODEL_OUTPUT_NAME)
                .and_then(|v| {
                    v.try_extract_tensor::<f32>()
                        .ok()
                        .map(|(shape, data)| parse_mosaic_score(shape, data))
                })
                .unwrap_or(0.0);

            if conf > max_conf {
                max_conf = conf;
            }
            if conf >= 0.50 {
                hit_frames += 1;
            }
            if conf >= 0.68 {
                strong_hits += 1;
            }
            if strong_hits >= 3 || hit_frames >= 4 {
                stop_prefetch.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    if checked == 0 {
        return MosaicResult {
            file: file_str,
            ok: false,
            label: "error".into(),
            max_conf: 0.0,
            hit_frames: 0,
            strong_hits: 0,
            checked_frames: 0,
            duration: duration.round() as u64,
            ms: t0.elapsed().as_millis() as u64,
            manual: false,
            error: Some("无法抽取视频画面帧".into()),
        };
    }

    let label = if strong_hits >= 2 || hit_frames >= 3 {
        "censored"
    } else if hit_frames >= 1 {
        "suspect"
    } else {
        "uncensored"
    };

    MosaicResult {
        file: file_str,
        ok: true,
        label: label.into(),
        max_conf: ((max_conf as f64) * 1000.0).round() / 1000.0,
        hit_frames,
        strong_hits,
        checked_frames: checked,
        duration: duration.round() as u64,
        ms: t0.elapsed().as_millis() as u64,
        manual: false,
        error: None,
    }
}

pub fn detect_batch<FI, FP>(
    file_paths: Vec<String>,
    samples: usize,
    force: bool,
    cancel_flag: Arc<AtomicBool>,
    mut on_item: FI,
    mut on_progress: FP,
) -> Result<MosaicBatchResult, String>
where
    FI: FnMut(MosaicResult),
    FP: FnMut(MosaicProgressEvent),
{
    let st = get_status();
    if !st.available {
        return Err(if st.reason.is_empty() {
            "马赛克检测环境未就绪".into()
        } else {
            st.reason
        });
    }
    let total = file_paths.len();
    if total == 0 {
        return Ok(MosaicBatchResult {
            ok: true,
            cancelled: false,
            total: 0,
            done: 0,
            cached: 0,
        });
    }

    let mut cache = load_cache();
    let mut pending = Vec::new();
    let mut cached_done = 0usize;

    for p in &file_paths {
        let key = p.to_lowercase();
        let sig = file_cache_sig(Path::new(p));
        if !force {
            if let (Some(sig_s), Some(entry)) = (&sig, cache.get(&key)) {
                if &entry.sig == sig_s {
                    cached_done += 1;
                    on_item(entry.data.clone());
                    continue;
                }
            }
        }
        pending.push(p.clone());
    }

    if pending.is_empty() {
        on_progress(MosaicProgressEvent {
            done: total,
            total,
            current_file: String::new(),
            cached: cached_done,
        });
        return Ok(MosaicBatchResult {
            ok: true,
            cancelled: false,
            total,
            done: total,
            cached: cached_done,
        });
    }

    let dll_path = resolve_ort_dll().ok_or_else(|| "找不到 onnxruntime.dll".to_string())?;
    let model_path = resolve_model_path().ok_or_else(|| "找不到 ONNX 模型文件".to_string())?;
    let ffmpeg = resolve_tool("ffmpeg").ok_or_else(|| "找不到 ffmpeg.exe".to_string())?;

    let mut session = create_session(&dll_path, &model_path)?;
    let mut done = cached_done;
    let mut cancelled = false;
    // 缓存有未落盘的改动：每累计 CACHE_FLUSH_EVERY 个写一次，批次结束（含取消）再补写。
    // 中途崩溃最多重测这若干个，换来不再每测一个视频就整表写盘
    let mut cache_dirty = false;

    for p in pending {
        if cancel_flag.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let path_obj = Path::new(&p);
        let fname = path_obj
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        on_progress(MosaicProgressEvent {
            done,
            total,
            current_file: fname.clone(),
            cached: cached_done,
        });

        let res = detect_single_video(&mut session, &ffmpeg, path_obj, samples, &cancel_flag);
        if cancel_flag.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        done += 1;
        if res.ok {
            if let Some(sig) = file_cache_sig(path_obj) {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                cache.insert(
                    p.to_lowercase(),
                    CacheEntry {
                        sig,
                        ts: now_ms,
                        data: res.clone(),
                    },
                );
                cache_dirty = true;
                if done % CACHE_FLUSH_EVERY == 0 {
                    let _ = save_cache(&mut cache);
                    cache_dirty = false;
                }
            }
        }
        on_item(res);
        on_progress(MosaicProgressEvent {
            done,
            total,
            current_file: fname,
            cached: cached_done,
        });
    }

    if cache_dirty {
        let _ = save_cache(&mut cache);
    }

    Ok(MosaicBatchResult {
        ok: true,
        cancelled,
        total,
        done,
        cached: cached_done,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ffmpeg_duration() {
        let s1 = "  Duration: 01:23:45.67, start: 0.000000, bitrate: 2500 kb/s\n";
        let d1 = parse_ffmpeg_duration(s1).expect("should parse h:m:s");
        assert!((d1 - 5025.67).abs() < 1e-6, "got {}", d1);

        let s2 = "  Duration: 00:00:04.50, start: 0.000000\n";
        let d2 = parse_ffmpeg_duration(s2).expect("should parse short");
        assert!((d2 - 4.5).abs() < 1e-6, "got {}", d2);

        let s3 = "  Duration: N/A, start: 0.000000\n";
        assert!(parse_ffmpeg_duration(s3).is_none());
    }

    #[test]
    fn test_pure_rust_onnx_self_test() {
        let st = get_status();
        if !st.available {
            // 模型 / onnxruntime.dll / ffmpeg 随发布包放在 exe 同级；测试环境里没有时就跳过
            eprintln!("跳过 ONNX 自测：{}", st.reason);
            return;
        }
        let dll = resolve_ort_dll().unwrap();
        let model = resolve_model_path().unwrap();
        let mut session = create_session(&dll, &model).expect("create session");
        let blank = vec![114u8; FRAME_BYTES];
        let tensor = Tensor::from_array(([1usize, 3, IMG_SIZE, IMG_SIZE], rgb_to_nchw_f32(&blank)))
            .expect("tensor");
        let outputs = session.run(ort::inputs![tensor]).expect("run");
        let val = outputs.get(MODEL_OUTPUT_NAME).expect("output0");
        let (shape, data) = val.try_extract_tensor::<f32>().expect("extract");
        assert_eq!(shape.len(), 3);
        assert!(shape[1] >= 5);
        let score = parse_mosaic_score(shape, data);
        assert!(score < 0.50, "blank frame should not trigger mosaic: {}", score);
    }

    #[test]
    fn test_prune_cache_keeps_manual_and_newest() {
        let mk = |key: &str, ts: u64, manual: bool| CacheEntry {
            sig: "1_1".into(),
            ts,
            data: MosaicResult {
                file: key.into(),
                ok: true,
                label: "uncensored".into(),
                max_conf: 0.0,
                hit_frames: 0,
                strong_hits: 0,
                checked_frames: 0,
                duration: 0,
                ms: 0,
                manual,
                error: None,
            },
        };
        let mut map = HashMap::new();
        map.insert("old".into(), mk("old", 10, false));
        map.insert("manual_old".into(), mk("manual_old", 1, true));
        map.insert("new1".into(), mk("new1", 30, false));
        map.insert("new2".into(), mk("new2", 20, false));

        prune_cache_to(&mut map, 2);
        assert_eq!(map.len(), 2);
        assert!(map.contains_key("manual_old"));
        assert!(map.contains_key("new1"));
    }
}
