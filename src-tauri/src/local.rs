use crate::parse::{code_regex_pcre, code_regex_rust};
use encoding_rs::GBK;
use serde::Serialize;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ES_MAX: usize = 1000;
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "wmv", "mov", "m4v", "ts", "rmvb", "flv", "webm", "mpg", "mpeg", "iso",
    "m2ts",
];

#[derive(Debug, Clone, Serialize)]
pub struct LocalFile {
    pub path: String,
    pub name: String,
    pub dir: String,
    pub size: u64,
    #[serde(rename = "sizeText")]
    pub size_text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindExistingResult {
    pub ok: bool,
    pub files: Vec<LocalFile>,
    pub query: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EsStatus {
    pub present: bool,
    pub running: bool,
    pub version: String,
    pub videos: u64,
    pub reason: String,
}

pub fn resolve_es_path(resource_dir: Option<&Path>) -> PathBuf {
    let mut candidates = Vec::new();
    if let Some(rd) = resource_dir {
        candidates.push(rd.join("bin").join("es.exe"));
        candidates.push(rd.join("es.exe"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("bin").join("es.exe"));
            candidates.push(dir.join("es.exe"));
            // cargo run / dev 模式：target/debug/ -> src-tauri/bin/es.exe
            if let Some(p2) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(p2.join("bin").join("es.exe"));
            }
        }
    }
    candidates.push(PathBuf::from("bin").join("es.exe"));
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("bin\\es.exe"))
}

pub fn decode_es_output(buf: &[u8]) -> String {
    if buf.len() >= 2 && buf[0] == 0xff && buf[1] == 0xfe {
        let u16s: Vec<u16> = buf[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if buf.len() >= 3 && buf[0] == 0xef && buf[1] == 0xbb && buf[2] == 0xbf {
        return String::from_utf8_lossy(&buf[3..]).into_owned();
    }
    if let Ok(s) = std::str::from_utf8(buf) {
        return s.to_string();
    }
    let (cow, _, _) = GBK.decode(buf);
    cow.into_owned()
}

async fn run_es(exe: &Path, args: &[&str], timeout_ms: u64) -> Result<Vec<u8>, (String, String)> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 超时后 future 被丢弃时顺带结束进程，避免留下孤儿 es.exe
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| (format!("无法启动 es.exe：{}", e), String::new()))?;

    let output = match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err((format!("执行 es.exe 失败：{}", e), String::new())),
        Err(_) => return Err(("es.exe 没有响应".to_string(), String::new())),
    };

    let code = output.status.code().unwrap_or(-1);
    if code == 8 {
        return Err(("Everything 没有在运行".to_string(), "notrunning".to_string()));
    }
    if code != 0 {
        let detail = decode_es_output(&output.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let short: String = detail.chars().take(200).collect();
        let msg = if short.is_empty() {
            format!("es.exe 退出码 {}", code)
        } else {
            format!("es.exe 退出码 {}：{}", code, short)
        };
        return Err((msg, String::new()));
    }
    Ok(output.stdout)
}

pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

/// 排除伪装成 .mp4/.mkv 等扩展名的纯文本/JSON/XML 元数据文件（例如编辑器备份元数据）
fn looks_like_text_meta(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 32];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    let slice = &buf[..n];
    // 跳过 UTF-8 BOM 和前导空白
    let s = if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &slice[3..]
    } else {
        slice
    };
    let trimmed = s
        .iter()
        .copied()
        .skip_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect::<Vec<u8>>();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with(b"{\"") || trimmed.starts_with(b"[{") || trimmed.starts_with(b"<?xml") {
        return true;
    }
    false
}

/// 校验本地候选路径是否为真实视频文件且满足最小体积要求，返回文件字节数
pub fn check_local_video_file(path: &Path, min_bytes: u64) -> Option<u64> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !VIDEO_EXTS.contains(&ext.as_str()) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if size == 0 || size < min_bytes {
        return None;
    }
    if looks_like_text_meta(path) {
        return None;
    }
    Some(size)
}

pub async fn find_existing(
    code: &str,
    resource_dir: Option<&Path>,
    min_mb: u64,
) -> FindExistingResult {
    let re_pcre = code_regex_pcre(code);
    if re_pcre.is_empty() {
        return FindExistingResult {
            ok: true,
            files: vec![],
            query: String::new(),
            truncated: false,
            reason: String::new(),
            kind: String::new(),
        };
    }
    let exe = resolve_es_path(resource_dir);
    if !exe.exists() {
        return FindExistingResult {
            ok: false,
            files: vec![],
            query: re_pcre,
            truncated: false,
            reason: format!("找不到 Everything 命令行工具（{}）", exe.display()),
            kind: String::new(),
        };
    }
    let max_str = ES_MAX.to_string();
    let stdout = match run_es(&exe, &["-n", &max_str, "-match-path", "-r", &re_pcre], 15000).await {
        Ok(b) => b,
        Err((reason, kind)) => {
            return FindExistingResult {
                ok: false,
                files: vec![],
                query: re_pcre,
                truncated: false,
                reason,
                kind,
            };
        }
    };

    // 逐个候选文件读元数据 + 读文件头最多上千次，是同步 IO：放进阻塞线程池，不占住异步运行时
    let code_owned = code.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        filter_local_videos(stdout, &code_owned, min_mb, re_pcre)
    })
    .await
    .unwrap_or_else(|e| FindExistingResult {
        ok: false,
        files: vec![],
        query: String::new(),
        truncated: false,
        reason: format!("检查本地文件失败：{}", e),
        kind: String::new(),
    })
}

/// 对 es.exe 的输出做二次筛选：正则重匹配、去重、扩展名 / 体积 / 伪装文件过滤
fn filter_local_videos(
    stdout: Vec<u8>,
    code: &str,
    min_mb: u64,
    re_pcre: String,
) -> FindExistingResult {
    let text = decode_es_output(&stdout);
    let lines: Vec<&str> = text
        .lines()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let truncated = lines.len() >= ES_MAX;
    let test_re = code_regex_rust(code);
    let min_bytes = min_mb.saturating_mul(1024 * 1024);

    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for line in lines {
        let p = Path::new(line);
        if let Some(ref r) = test_re {
            if !r.is_match(line) {
                continue;
            }
        }
        let low = line.to_ascii_lowercase();
        if !seen.insert(low) {
            continue;
        }
        let Some(size) = check_local_video_file(p, min_bytes) else {
            continue;
        };
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(line)
            .to_string();
        let dir = p
            .parent()
            .and_then(|d| d.to_str())
            .unwrap_or("")
            .to_string();
        files.push(LocalFile {
            path: line.to_string(),
            name,
            dir,
            size,
            size_text: format_file_size(size),
        });
    }
    files.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
    });

    FindExistingResult {
        ok: true,
        files,
        query: re_pcre,
        truncated,
        reason: String::new(),
        kind: String::new(),
    }
}

pub async fn es_status(resource_dir: Option<&Path>) -> EsStatus {
    let exe = resolve_es_path(resource_dir);
    if !exe.exists() {
        return EsStatus {
            present: false,
            running: false,
            version: String::new(),
            videos: 0,
            reason: "缺少 bin/es.exe".to_string(),
        };
    }
    let version = match run_es(&exe, &["-version"], 5000).await {
        Ok(b) => decode_es_output(&b).trim().to_string(),
        Err((reason, _)) => {
            return EsStatus {
                present: true,
                running: false,
                version: String::new(),
                videos: 0,
                reason,
            }
        }
    };
    let ext_query = format!("ext:{}", VIDEO_EXTS.join(";"));
    match run_es(&exe, &["-get-result-count", &ext_query], 8000).await {
        Ok(b) => EsStatus {
            present: true,
            running: true,
            version,
            videos: decode_es_output(&b).trim().parse::<u64>().unwrap_or(0),
            reason: String::new(),
        },
        Err((reason, _)) => EsStatus {
            present: true,
            running: false,
            version,
            videos: 0,
            reason,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_video_filter_and_size_format() {
        assert_eq!(format_file_size(50 * 1024 * 1024), "50.0 MB");
        assert_eq!(format_file_size(4 * 1024 * 1024 * 1024), "4.00 GB");

        let dir = std::env::temp_dir().join(format!("vdl_local_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // 1. 伪装成 .mp4 的 JSON 元数据文件应被拦截
        let fake_meta = dir.join("866f48c0.START-626.mp4");
        fs::write(&fake_meta, r#"{"backup":"meta","size":123}"#).unwrap();
        assert_eq!(check_local_video_file(&fake_meta, 0), None);

        // 2. 小于最小体积阈值的视频应被拦截
        let small_vid = dir.join("START-626-preview.mp4");
        fs::write(&small_vid, b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom").unwrap();
        assert_eq!(check_local_video_file(&small_vid, 50 * 1024 * 1024), None);
        assert!(check_local_video_file(&small_vid, 16).is_some());

        // 3. 非视频扩展名应被拦截
        let txt_file = dir.join("START-626.txt");
        fs::write(&txt_file, vec![0x41u8; 64]).unwrap();
        assert_eq!(check_local_video_file(&txt_file, 16), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
