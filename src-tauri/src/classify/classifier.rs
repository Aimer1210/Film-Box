use super::config::MosaicDirs;
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "wmv", "mov", "m4v", "ts", "flv", "webm", "rmvb", "mpg", "mpeg", "iso",
    "m2ts",
];

pub const SKIP_KEYWORDS: &[&str] = &[
    "素人", "合演", "SODstar", "合集", "精选", "无码", "流出", "破解",
];

pub const GROUP_DIR: &str = "合演";

const TRAILING_TAGS: &[&str] = &[
    "c", "ch", "u", "uc", "hd", "fhd", "uhd", "4k", "2k", "1080p", "720p", "60fps", "h264",
    "h265", "hevc", "x264", "x265", "mp4", "mkv", "uncensored", "leaked", "sub", "subs",
    "chinese", "中字", "中文字幕", "字幕", "高清", "无码", "有码", "破解", "破解版", "无码破解",
    "流出", "无码流出", "原画", "蓝光",
];

const WIN_RESERVED_DIRS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicResult {
    pub file: String,
    pub ok: bool,
    pub label: String,
    #[serde(default)]
    pub max_conf: f64,
    #[serde(default)]
    pub hit_frames: u32,
    #[serde(default)]
    pub strong_hits: u32,
    #[serde(default)]
    pub checked_frames: u32,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub ms: u64,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedFileName {
    pub code: String,
    pub cast: String,
    #[allow(dead_code)]
    pub ext: String,
}

#[derive(Debug, Clone)]
pub struct ClassifyDecision {
    pub action: String,
    pub match_type: String,
    pub target_dir: String,
    pub is_new_dir: bool,
    pub hits: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanItem {
    pub file: String,
    pub src_path: String,
    pub src_size: u64,
    pub target_size: u64,
    pub code: String,
    pub cast: String,
    pub action: String,
    pub match_type: String,
    pub is_new_dir: bool,
    pub target_dir: String,
    pub hits: Vec<String>,
    pub reason: String,
    pub target_path: String,
    pub will_overwrite: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanSummary {
    pub total: usize,
    pub exact: usize,
    pub new_dir: usize,
    pub group: usize,
    pub mosaic_unc: usize,
    pub mosaic_cen: usize,
    pub mosaic_sus: usize,
    pub skip: usize,
    pub overwrite: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzePlan {
    pub ok: bool,
    pub src_dir: String,
    pub src_mode: String,
    pub target_root: String,
    pub has_target: bool,
    pub classify_mode: String,
    pub items: Vec<PlanItem>,
    pub summary: PlanSummary,
    pub existing_count: usize,
    pub error: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeRequest {
    pub src_dir: Option<String>,
    pub src_files: Option<Vec<String>>,
    pub target_root: Option<String>,
    pub classify_mode: Option<String>,
    pub mosaic_dirs: Option<MosaicDirs>,
    pub mosaic_map: Option<HashMap<String, MosaicResult>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteItem {
    pub file: String,
    pub src_path: String,
    pub target_path: String,
    pub action: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteRequest {
    pub src_dir: String,
    pub target_root: String,
    pub items: Vec<ExecuteItem>,
    pub overwrite: bool,
    pub write_log: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveProgressEvent {
    pub done: usize,
    pub total: usize,
    pub current_file: String,
    pub moved: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteErrorItem {
    pub file: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteResult {
    pub moved: usize,
    pub skipped: usize,
    pub overwritten: usize,
    pub failed: usize,
    /// 用户中途取消：已处理完的文件保持结果，剩余文件未动
    pub cancelled: bool,
    pub errors: Vec<ExecuteErrorItem>,
    pub log_path: String,
}

pub fn is_video_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| {
            let low = ext.to_ascii_lowercase();
            VIDEO_EXTS.iter().any(|&v| v == low)
        })
        .unwrap_or(false)
}

pub fn sanitize_dir_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\x00'..='\x1f'
            )
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(|c| c == '.' || c == ' ').trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let upper = trimmed.to_ascii_uppercase();
    if WIN_RESERVED_DIRS.iter().any(|&r| r == upper) {
        return String::new();
    }
    trimmed.to_string()
}

fn is_trailing_tag(s: &str) -> bool {
    let stripped = s
        .trim()
        .trim_start_matches(|c| matches!(c, '[' | '(' | '（' | '【'))
        .trim_end_matches(|c| matches!(c, ']' | ')' | '）' | '】'))
        .trim()
        .to_lowercase();
    TRAILING_TAGS.iter().any(|&t| t == stripped)
}

fn strip_inline_tag_suffix(s: &str) -> String {
    let mut cur = s.trim().to_string();
    loop {
        let mut cut = None;
        for (idx, ch) in cur.char_indices().rev() {
            if matches!(ch, ' ' | '_' | '.' | '-' | '(' | ')' | '（' | '）' | '【' | '】' | '[' | ']')
            {
                let tail = cur[idx + ch.len_utf8()..].trim();
                let tail_clean = tail
                    .trim_end_matches(|c| matches!(c, ')' | '）' | '】' | ']'))
                    .trim();
                if !tail_clean.is_empty() && is_trailing_tag(tail_clean) {
                    let head = cur[..idx]
                        .trim_end_matches(|c| {
                            matches!(
                                c,
                                ' ' | '_' | '.' | '-' | '(' | ')' | '（' | '）' | '【' | '】' | '[' | ']'
                            )
                        })
                        .trim();
                    if !head.is_empty() {
                        cut = Some(head.to_string());
                        break;
                    }
                }
            }
        }
        if let Some(next) = cut {
            cur = next;
        } else {
            break;
        }
    }
    cur
}

fn is_code_part(s: &str) -> bool {
    !s.is_empty() && s.len() <= 15 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 8 && s.chars().all(|c| c.is_ascii_digit())
}

pub fn parse_file_name(file_name: &str) -> ParsedFileName {
    let p = Path::new(file_name);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);

    let parts: Vec<String> = stem
        .split('-')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut cast_start = 0usize;
    while cast_start + 1 < parts.len() && cast_start < 3 && is_code_part(&parts[cast_start]) {
        if cast_start >= 2 && is_digits(&parts[cast_start - 1]) {
            break;
        }
        cast_start += 1;
    }
    if cast_start == 0 {
        cast_start = 1;
    }

    let code = if cast_start <= parts.len() {
        parts[..cast_start].join("-")
    } else {
        parts.join("-")
    };
    let mut cast_parts: Vec<String> = if cast_start < parts.len() {
        parts[cast_start..].to_vec()
    } else {
        Vec::new()
    };

    while cast_parts.len() > 1 && is_trailing_tag(cast_parts.last().unwrap()) {
        cast_parts.pop();
    }
    if let Some(last) = cast_parts.last_mut() {
        let cleaned = strip_inline_tag_suffix(last);
        if !cleaned.is_empty() {
            *last = cleaned;
        }
    }

    ParsedFileName {
        code,
        cast: cast_parts.join(""),
        ext,
    }
}

pub fn classify_actor(parsed: &ParsedFileName, existing_dirs: &[String]) -> ClassifyDecision {
    let cast = parsed.cast.trim();
    let cast_low = cast.to_lowercase();

    if cast.is_empty() {
        return ClassifyDecision {
            action: "skip".into(),
            match_type: "none".into(),
            target_dir: String::new(),
            is_new_dir: false,
            hits: vec![],
            reason: "文件名里没有演员段".into(),
        };
    }

    for &kw in SKIP_KEYWORDS {
        if cast_low.contains(&kw.to_lowercase()) {
            return ClassifyDecision {
                action: "skip".into(),
                match_type: "keyword".into(),
                target_dir: String::new(),
                is_new_dir: false,
                hits: vec![],
                reason: format!("非演员名（含「{}」）", kw),
            };
        }
    }

    let mut dir_map: HashMap<String, String> = HashMap::new();
    for d in existing_dirs {
        dir_map.entry(d.to_lowercase()).or_insert_with(|| d.clone());
    }

    if let Some(exact_dir) = dir_map.get(&cast_low) {
        return ClassifyDecision {
            action: "move".into(),
            match_type: "exact".into(),
            target_dir: exact_dir.clone(),
            is_new_dir: false,
            hits: vec![],
            reason: "已有同名演员文件夹".into(),
        };
    }

    let group_low = GROUP_DIR.to_lowercase();
    let hits: Vec<String> = existing_dirs
        .iter()
        .filter(|d| {
            let d_low = d.to_lowercase();
            d.chars().count() >= 2 && d_low != group_low && cast_low.contains(&d_low)
        })
        .cloned()
        .collect();

    if hits.len() >= 2 {
        return ClassifyDecision {
            action: "move".into(),
            match_type: "group".into(),
            target_dir: GROUP_DIR.into(),
            is_new_dir: false,
            reason: format!("合演：命中 {}", hits.join(" / ")),
            hits,
        };
    }

    if hits.len() == 1 {
        let h_low = hits[0].to_lowercase();
        let rest = cast_low.replace(&h_low, "").trim().to_string();
        if rest.chars().count() >= 3 {
            return ClassifyDecision {
                action: "move".into(),
                match_type: "group".into(),
                target_dir: GROUP_DIR.into(),
                is_new_dir: false,
                reason: format!("疑似演员连写：{}（含 {}）", cast, hits[0]),
                hits,
            };
        }
    }

    let safe_dir = sanitize_dir_name(cast);
    if safe_dir.is_empty() {
        return ClassifyDecision {
            action: "skip".into(),
            match_type: "invalid".into(),
            target_dir: String::new(),
            is_new_dir: false,
            hits: vec![],
            reason: "演员名含非法目录字符或系统保留名".into(),
        };
    }

    ClassifyDecision {
        action: "move".into(),
        match_type: "new".into(),
        target_dir: safe_dir,
        is_new_dir: true,
        hits: vec![],
        reason: "将新建文件夹".into(),
    }
}

pub fn apply_mosaic_tag_to_file_name(file_name: &str, label: &str, mode: &str) -> String {
    if label.is_empty() || mode == "none" {
        return file_name.to_string();
    }
    let tag = if label == "uncensored" {
        "无码"
    } else if label == "censored" && mode == "both" {
        "有码"
    } else {
        return file_name.to_string();
    };
    let p = Path::new(file_name);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let low = stem.to_lowercase();
    let has_tag = low.ends_with("-无码")
        || low.ends_with("_无码")
        || low.ends_with("-有码")
        || low.ends_with("_有码")
        || low.ends_with("-uncensored")
        || low.ends_with("-uc");
    if has_tag {
        return file_name.to_string();
    }
    format!("{}-{}{}", stem, tag, ext)
}

fn list_sub_dirs(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return vec![];
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn is_same_file(a: &Path, b: &Path) -> bool {
    let a_str = a.to_string_lossy().to_lowercase();
    let b_str = b.to_string_lossy().to_lowercase();
    if a_str == b_str {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca.to_string_lossy().to_lowercase() == cb.to_string_lossy().to_lowercase();
    }
    false
}

/// 同批次内目标路径重名时，按 `文件名 (1)`、`文件名 (2)`… 找一个不冲突的新路径。
/// 优先选磁盘上也不存在的名字；若都已存在，则取同批次内未占用的第一个（是否覆盖交给用户的覆盖设置）。
fn dedup_target_path(target_path: &Path, seen_targets: &HashSet<String>) -> PathBuf {
    let parent = target_path.parent().unwrap_or_else(|| Path::new(""));
    let stem = target_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let ext = target_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();

    let mut first_unclaimed = None;
    for n in 1..=999 {
        let candidate = parent.join(format!("{} ({}){}", stem, n, ext));
        let key = candidate.to_string_lossy().to_lowercase();
        if seen_targets.contains(&key) {
            continue;
        }
        if !candidate.exists() {
            return candidate;
        }
        first_unclaimed.get_or_insert(candidate);
    }
    first_unclaimed.unwrap_or_else(|| target_path.to_path_buf())
}

pub fn analyze(req: AnalyzeRequest) -> AnalyzePlan {
    let classify_mode = match req.classify_mode.as_deref() {
        Some("mosaic") => "mosaic".to_string(),
        Some("mosaic_actor") => "mosaic_actor".to_string(),
        _ => "actor".to_string(),
    };
    let mosaic_dirs = req.mosaic_dirs.unwrap_or_default();
    let mosaic_map = req.mosaic_map.unwrap_or_default();

    let is_file_list = req
        .src_files
        .as_ref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let src_dir = if is_file_list {
        req.src_files
            .as_ref()
            .and_then(|v| v.first())
            .and_then(|p| Path::new(p).parent())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        req.src_dir.unwrap_or_default().trim().to_string()
    };

    let target_root_str = req.target_root.unwrap_or_default().trim().to_string();
    let target_root_path = PathBuf::from(&target_root_str);
    let has_target = !target_root_str.is_empty() && target_root_path.is_dir();

    let mut result = AnalyzePlan {
        ok: false,
        src_dir: src_dir.clone(),
        src_mode: if is_file_list { "files" } else { "dir" }.into(),
        target_root: target_root_str.clone(),
        has_target,
        classify_mode: classify_mode.clone(),
        items: vec![],
        summary: PlanSummary::default(),
        existing_count: 0,
        error: String::new(),
    };

    let mut file_list: Vec<PathBuf> = Vec::new();
    if is_file_list {
        let mut seen = HashSet::new();
        for raw in req.src_files.unwrap_or_default() {
            let p = PathBuf::from(raw.trim());
            let low = p.to_string_lossy().to_lowercase();
            if seen.contains(&low) || !p.is_file() || !is_video_ext(&p) {
                continue;
            }
            seen.insert(low);
            file_list.push(p);
        }
        if file_list.is_empty() {
            result.error = "所选文件中没有有效的视频文件".into();
            return result;
        }
    } else {
        let dir_path = Path::new(&src_dir);
        if !dir_path.is_dir() {
            result.error = "源文件夹不存在".into();
            return result;
        }
        match fs::read_dir(dir_path) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_file() && is_video_ext(&p) {
                        file_list.push(p);
                    }
                }
            }
            Err(e) => {
                result.error = format!("读取源目录失败：{}", e);
                return result;
            }
        }
    }
    file_list.sort();

    let existing_dirs = if has_target {
        list_sub_dirs(&target_root_path)
    } else {
        vec![]
    };
    result.existing_count = existing_dirs.len();
    let mut existing_low: HashMap<String, String> = HashMap::new();
    for d in &existing_dirs {
        existing_low
            .entry(d.to_lowercase())
            .or_insert_with(|| d.clone());
    }
    let mut sub_dir_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_targets: HashSet<String> = HashSet::new();

    for src_path in file_list {
        let src_str = src_path.to_string_lossy().to_string();
        let file_name = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let parsed = parse_file_name(&file_name);
        let src_size = fs::metadata(&src_path).map(|m| m.len()).unwrap_or(0);

        let cls = if !has_target {
            ClassifyDecision {
                action: "skip".into(),
                match_type: "notarget".into(),
                target_dir: String::new(),
                is_new_dir: false,
                hits: vec![],
                reason: "未设目标目录（仅检测）".into(),
            }
        } else if classify_mode == "mosaic" || classify_mode == "mosaic_actor" {
            let m_info = mosaic_map.get(&src_str);
            let label = m_info
                .filter(|m| m.ok)
                .map(|m| m.label.as_str())
                .unwrap_or("");
            if !matches!(label, "uncensored" | "censored" | "suspect") {
                ClassifyDecision {
                    action: "skip".into(),
                    match_type: "undetected".into(),
                    target_dir: String::new(),
                    is_new_dir: false,
                    hits: vec![],
                    reason: "尚未检测（请先点「检测有码/无码」）".into(),
                }
            } else {
                let raw_dir = match label {
                    "uncensored" => mosaic_dirs.uncensored.as_str(),
                    "censored" => mosaic_dirs.censored.as_str(),
                    _ => mosaic_dirs.suspect.as_str(),
                };
                let top_dir = sanitize_dir_name(raw_dir);
                if top_dir.is_empty() {
                    ClassifyDecision {
                        action: "skip".into(),
                        match_type: "mosaic_skip".into(),
                        target_dir: String::new(),
                        is_new_dir: false,
                        hits: vec![],
                        reason: "该类别目录留空（跳过）".into(),
                    }
                } else {
                    let top_low = top_dir.to_lowercase();
                    let resolved_top = existing_low
                        .get(&top_low)
                        .cloned()
                        .unwrap_or_else(|| top_dir.clone());
                    let is_new_top = !existing_low.contains_key(&top_low);
                    let m_type = match label {
                        "uncensored" => "mosaic_unc",
                        "censored" => "mosaic_cen",
                        _ => "mosaic_sus",
                    };
                    if classify_mode == "mosaic" {
                        ClassifyDecision {
                            action: "move".into(),
                            match_type: m_type.into(),
                            target_dir: resolved_top.clone(),
                            is_new_dir: is_new_top,
                            hits: vec![],
                            reason: if is_new_top {
                                format!("将新建「{}」目录", resolved_top)
                            } else {
                                format!("移入「{}」目录", resolved_top)
                            },
                        }
                    } else {
                        let sub_dirs = sub_dir_cache
                            .entry(resolved_top.to_lowercase())
                            .or_insert_with(|| list_sub_dirs(&target_root_path.join(&resolved_top)));
                        let actor_cls = classify_actor(&parsed, sub_dirs);
                        if actor_cls.action == "move" && !actor_cls.target_dir.is_empty() {
                            ClassifyDecision {
                                action: "move".into(),
                                match_type: m_type.into(),
                                target_dir: PathBuf::from(&resolved_top)
                                    .join(&actor_cls.target_dir)
                                    .to_string_lossy()
                                    .to_string(),
                                is_new_dir: actor_cls.match_type == "new",
                                hits: actor_cls.hits,
                                reason: format!("{} → {}", resolved_top, actor_cls.reason),
                            }
                        } else {
                            ClassifyDecision {
                                action: "move".into(),
                                match_type: m_type.into(),
                                target_dir: resolved_top.clone(),
                                is_new_dir: is_new_top,
                                hits: vec![],
                                reason: format!("按有码/无码归入「{}」（无演员名）", resolved_top),
                            }
                        }
                    }
                }
            }
        } else {
            classify_actor(&parsed, &existing_dirs)
        };

        let mut item = PlanItem {
            file: file_name.clone(),
            src_path: src_str,
            src_size,
            target_size: 0,
            code: parsed.code,
            cast: parsed.cast,
            action: cls.action.clone(),
            match_type: cls.match_type.clone(),
            is_new_dir: cls.is_new_dir || cls.match_type == "new",
            target_dir: cls.target_dir.clone(),
            hits: cls.hits,
            reason: cls.reason,
            target_path: String::new(),
            will_overwrite: false,
        };

        if item.action == "move" && has_target {
            let mut target_path = target_root_path.join(&item.target_dir).join(&file_name);
            if is_same_file(&src_path, &target_path) {
                item.target_path = target_path.to_string_lossy().to_string();
                item.action = "skip".into();
                item.match_type = "same".into();
                item.reason = "已在目标文件夹中".into();
            } else {
                // 同批次多个文件落到同一目标路径时自动改名，避免开启覆盖后互相覆盖
                let key = target_path.to_string_lossy().to_lowercase();
                if seen_targets.contains(&key) {
                    target_path = dedup_target_path(&target_path, &seen_targets);
                    item.reason.push_str("（同批次目标重名，已自动改名）");
                }
                item.target_path = target_path.to_string_lossy().to_string();
                if target_path.exists() {
                    item.will_overwrite = true;
                    item.target_size = fs::metadata(&target_path).map(|m| m.len()).unwrap_or(0);
                }
                seen_targets.insert(item.target_path.to_lowercase());
            }
        }

        result.summary.total += 1;
        if item.action == "skip" {
            result.summary.skip += 1;
        } else {
            match item.match_type.as_str() {
                "exact" => result.summary.exact += 1,
                "new" => result.summary.new_dir += 1,
                "group" => result.summary.group += 1,
                "mosaic_unc" => result.summary.mosaic_unc += 1,
                "mosaic_cen" => result.summary.mosaic_cen += 1,
                "mosaic_sus" => result.summary.mosaic_sus += 1,
                _ => {}
            }
            if item.will_overwrite {
                result.summary.overwrite += 1;
            }
        }

        result.items.push(item);
    }

    result.ok = true;
    result
}

pub enum MoveOutcome {
    Moved { overwritten: bool },
    Skipped,
    /// 被用户取消：没有留下任何半成品
    Cancelled,
}

/// 跨盘复制用的块大小：取消标志在相邻两块之间检查，块越小响应越快
const COPY_CHUNK: usize = 4 * 1024 * 1024;

/// 分块复制，每块之间检查取消标志。
/// 返回 `Ok(true)` 表示复制完成；`Ok(false)` 表示被取消（目标文件已删除）；出错时同样会删除目标文件
fn copy_with_cancel(src: &Path, dst: &Path, cancel: Option<&AtomicBool>) -> Result<bool, String> {
    let mut reader = File::open(src).map_err(|e| format!("跨盘拷贝失败：{}", e))?;
    let mut writer = File::create(dst).map_err(|e| format!("跨盘拷贝失败：{}", e))?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut cancelled = false;
    let result = loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(format!("跨盘拷贝失败：{}", e)),
        };
        if let Some(flag) = cancel {
            if flag.load(Ordering::Relaxed) {
                cancelled = true;
                break Ok(());
            }
        }
        if let Err(e) = writer.write_all(&buf[..n]) {
            break Err(format!("跨盘拷贝失败：{}", e));
        }
    };
    drop(writer);

    if cancelled || result.is_err() {
        let _ = fs::remove_file(dst);
        return result.map(|_| false);
    }
    // 保留源文件的属性（只读等），与 fs::copy 的行为一致
    if let Ok(permissions) = fs::metadata(src).map(|m| m.permissions()) {
        let _ = fs::set_permissions(dst, permissions);
    }
    Ok(true)
}

/// 安全移动单个文件：支持同盘原子重命名、跨盘复制+校验+删源、覆盖前先备份旧文件。
/// `cancel` 置位后在处理下一个文件前停下；跨盘复制进行中也能在一块之内停下并清理临时文件
pub fn move_file_safe(
    src_path: &Path,
    target_path: &Path,
    overwrite: bool,
    stamp: &str,
    cancel: Option<&AtomicBool>,
) -> Result<MoveOutcome, String> {
    if let Some(flag) = cancel {
        if flag.load(Ordering::Relaxed) {
            return Ok(MoveOutcome::Cancelled);
        }
    }
    if is_same_file(src_path, target_path) {
        return Ok(MoveOutcome::Skipped);
    }
    let src_meta = fs::metadata(src_path).map_err(|e| format!("读取源文件失败：{}", e))?;
    let target_exists = target_path.exists();
    if target_exists && !overwrite {
        return Ok(MoveOutcome::Skipped);
    }

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败：{}", e))?;
    }

    let try_rename: Result<(), std::io::Error> = if target_exists && overwrite {
        // 先备份旧文件再重命名，避免覆盖中途出错丢文件
        let bak_path = PathBuf::from(format!("{}.vcbak_{}", target_path.display(), stamp));
        fs::rename(target_path, &bak_path).map_err(|e| format!("备份旧文件失败：{}", e))?;
        match fs::rename(src_path, target_path) {
            Ok(()) => {
                let _ = fs::remove_file(&bak_path);
                return Ok(MoveOutcome::Moved { overwritten: true });
            }
            Err(e) => {
                // 还原旧文件，若为跨盘错误则走跨盘安全拷贝
                let _ = fs::rename(&bak_path, target_path);
                Err(e)
            }
        }
    } else {
        match fs::rename(src_path, target_path) {
            Ok(()) => return Ok(MoveOutcome::Moved { overwritten: false }),
            Err(e) => Err(e),
        }
    };

    if let Err(err) = try_rename {
        // Windows 跨盘 rename 会返回 ERROR_NOT_SAME_DEVICE (17)
        let is_cross_device = err.raw_os_error() == Some(17)
            || err.kind() == std::io::ErrorKind::CrossesDevices
            || err.kind() == std::io::ErrorKind::PermissionDenied;
        if !is_cross_device {
            return Err(format!("移动失败：{}", err));
        }

        let tmp_path = PathBuf::from(format!("{}.vctmp_{}", target_path.display(), stamp));
        // 分块复制：取消标志在相邻两块之间生效，被取消时目标文件已被清理
        match copy_with_cancel(src_path, &tmp_path, cancel) {
            Ok(true) => {}
            Ok(false) => return Ok(MoveOutcome::Cancelled),
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        }
        let tmp_len = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
        if tmp_len != src_meta.len() {
            let _ = fs::remove_file(&tmp_path);
            return Err("跨盘拷贝校验失败（字节数不一致）".into());
        }

        let mut bak_path: Option<PathBuf> = None;
        if target_exists {
            let bp = PathBuf::from(format!("{}.vcbak_{}", target_path.display(), stamp));
            if let Err(e) = fs::rename(target_path, &bp) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("备份旧文件失败：{}", e));
            }
            bak_path = Some(bp);
        }

        if let Err(e) = fs::rename(&tmp_path, target_path) {
            if let Some(bp) = bak_path {
                let _ = fs::rename(&bp, target_path);
            }
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换目标文件失败：{}", e));
        }

        if let Some(bp) = bak_path {
            let _ = fs::remove_file(&bp);
        }
        fs::remove_file(src_path).map_err(|e| format!("删除源文件失败：{}", e))?;
        return Ok(MoveOutcome::Moved {
            overwritten: target_exists,
        });
    }

    Ok(MoveOutcome::Moved {
        overwritten: target_exists,
    })
}

fn validate_classify_move_item(
    src: &Path,
    tgt: &Path,
    canon_target_root: &Path,
) -> Result<(), String> {
    if !src.is_file() {
        return Err("源文件不存在".into());
    }
    if !is_video_ext(src) {
        return Err("仅允许移动视频文件".into());
    }
    if !is_video_ext(tgt) {
        return Err("目标文件必须是视频扩展名".into());
    }
    if tgt
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("目标路径包含非法上级目录跳转（..）".into());
    }
    let existing_ancestor = tgt
        .ancestors()
        .skip(1)
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .ok_or_else(|| "目标路径的父目录不可用".to_string())?;
    let canon_anc = fs::canonicalize(existing_ancestor)
        .map_err(|e| format!("无法校验目标目录边界：{}", e))?;
    if !canon_anc.starts_with(canon_target_root) {
        return Err("目标路径超出选定的目标根目录".into());
    }
    if canon_anc == canon_target_root && tgt == canon_target_root {
        return Err("目标路径不能是目标根目录本身".into());
    }
    Ok(())
}

/// `cancel` 置位后停止处理剩余文件；跨盘复制进行中置位时，该文件会被清理并按已取消处理
pub fn execute_plan<F>(req: ExecuteRequest, cancel: Option<&AtomicBool>, mut on_progress: F) -> ExecuteResult
where
    F: FnMut(MoveProgressEvent),
{
    let stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    let total_movable = req.items.iter().filter(|i| i.action == "move").count();

    let mut res = ExecuteResult {
        moved: 0,
        skipped: 0,
        overwritten: 0,
        failed: 0,
        cancelled: false,
        errors: vec![],
        log_path: String::new(),
    };
    let mut log_lines: Vec<String> = Vec::new();
    let mut processed = 0usize;

    let canon_target_root = {
        let tr = req.target_root.trim();
        if tr.is_empty() {
            Err("目标根目录无效或不存在".to_string())
        } else {
            let p = Path::new(tr);
            if !p.is_dir() {
                Err("目标根目录无效或不存在".to_string())
            } else {
                fs::canonicalize(p).map_err(|e| format!("目标根目录无效或不存在：{}", e))
            }
        }
    };

    for it in &req.items {
        if it.action != "move" {
            res.skipped += 1;
            continue;
        }
        if let Some(flag) = cancel {
            if flag.load(Ordering::Relaxed) {
                res.cancelled = true;
                break;
            }
        }
        let src = Path::new(&it.src_path);
        let tgt = Path::new(&it.target_path);
        let validation = match &canon_target_root {
            Ok(root) => validate_classify_move_item(src, tgt, root),
            Err(msg) => Err(msg.clone()),
        };
        if let Err(msg) = validation {
            res.failed += 1;
            res.errors.push(ExecuteErrorItem {
                file: it.file.clone(),
                message: msg.clone(),
            });
            log_lines.push(format!("[拒绝] {} -> {}  ({})", it.src_path, it.target_path, msg));
            processed += 1;
            on_progress(MoveProgressEvent {
                done: processed,
                total: total_movable,
                current_file: it.file.clone(),
                moved: res.moved,
                skipped: res.skipped,
                failed: res.failed,
            });
            continue;
        }
        match move_file_safe(src, tgt, req.overwrite, &stamp, cancel) {
            Ok(MoveOutcome::Moved { overwritten }) => {
                res.moved += 1;
                if overwritten {
                    res.overwritten += 1;
                }
                log_lines.push(format!(
                    "[{}] {}  -->  {}",
                    if overwritten { "覆盖" } else { "移动" },
                    it.src_path,
                    it.target_path
                ));
            }
            Ok(MoveOutcome::Skipped) => {
                res.skipped += 1;
                log_lines.push(format!("[跳过同名] {}", it.src_path));
            }
            Ok(MoveOutcome::Cancelled) => {
                res.cancelled = true;
                log_lines.push(format!("[已取消] {}", it.src_path));
            }
            Err(msg) => {
                res.failed += 1;
                res.errors.push(ExecuteErrorItem {
                    file: it.file.clone(),
                    message: msg.clone(),
                });
                log_lines.push(format!("[失败] {}  ({})", it.src_path, msg));
            }
        }
        if res.cancelled {
            break;
        }
        processed += 1;
        on_progress(MoveProgressEvent {
            done: processed,
            total: total_movable,
            current_file: it.file.clone(),
            moved: res.moved,
            skipped: res.skipped,
            failed: res.failed,
        });
    }

    if req.write_log && !log_lines.is_empty() {
        let log_dir = if !req.src_dir.trim().is_empty() && Path::new(req.src_dir.trim()).is_dir() {
            Some(PathBuf::from(req.src_dir.trim()))
        } else if !req.target_root.trim().is_empty() && Path::new(req.target_root.trim()).is_dir() {
            Some(PathBuf::from(req.target_root.trim()))
        } else {
            None
        };
        if let Some(dir) = log_dir {
            let log_file = dir.join(format!("_视频分类日志_{}.txt", stamp));
            let header = format!(
                "\u{FEFF}视频分类执行记录\r\n时间：{}\r\n源目录：{}\r\n目标根：{}\r\n成功：{}，跳过：{}，覆盖：{}，失败：{}\r\n----------------------------------------\r\n",
                Local::now().format("%Y-%m-%d %H:%M:%S"),
                req.src_dir,
                req.target_root,
                res.moved,
                res.skipped,
                res.overwritten,
                res.failed
            );
            if fs::write(&log_file, format!("{}{}", header, log_lines.join("\r\n"))).is_ok() {
                res.log_path = log_file.to_string_lossy().to_string();
            }
        }
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_file_name_tags_and_english_actor() {
        let p1 = parse_file_name("ABF-017-凉森玲梦-中字-4K.mp4");
        assert_eq!(p1.code, "ABF-017");
        assert_eq!(p1.cast, "凉森玲梦");

        let p2 = parse_file_name("ABC-001-alice-4K.mp4");
        assert_eq!(p2.code, "ABC-001");
        assert_eq!(p2.cast, "alice");

        let p3 = parse_file_name("ABF-017-无码.mp4");
        assert_eq!(p3.cast, "无码");
    }

    #[test]
    fn test_classify_actor_and_sanitize() {
        let dirs = vec!["凉森玲梦".to_string(), "Alice".to_string()];
        let c1 = classify_actor(&parse_file_name("ABF-001-alice.mp4"), &dirs);
        assert_eq!(c1.match_type, "exact");
        assert_eq!(c1.target_dir, "Alice");

        let c2 = classify_actor(&parse_file_name("ABF-002-素人.mp4"), &dirs);
        assert_eq!(c2.action, "skip");

        assert_eq!(sanitize_dir_name("CON"), "");
        assert_eq!(sanitize_dir_name("a<b>c."), "abc");
    }

    #[test]
    fn test_apply_mosaic_tag() {
        assert_eq!(
            apply_mosaic_tag_to_file_name("ABF-017-凉森玲梦.mp4", "uncensored", "none"),
            "ABF-017-凉森玲梦.mp4"
        );
        assert_eq!(
            apply_mosaic_tag_to_file_name("ABF-017-凉森玲梦.mp4", "uncensored", "uncensored"),
            "ABF-017-凉森玲梦-无码.mp4"
        );
        assert_eq!(
            apply_mosaic_tag_to_file_name("ABF-017-凉森玲梦.mp4", "censored", "both"),
            "ABF-017-凉森玲梦-有码.mp4"
        );
    }

    #[test]
    fn test_analyze_and_execute_custom_mosaic() {
        let base = std::env::temp_dir().join(format!(
            "videocat_rs_test_{}",
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let src = base.join("src");
        let tgt = base.join("tgt");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tgt).unwrap();

        let f1 = src.join("ABF-017-凉森玲梦.mp4");
        let f2 = src.join("MIDV-057-石川澪.mp4");
        fs::write(&f1, b"video1").unwrap();
        fs::write(&f2, b"video2").unwrap();

        let mut map = HashMap::new();
        map.insert(
            f1.to_string_lossy().to_string(),
            MosaicResult {
                file: f1.to_string_lossy().to_string(),
                ok: true,
                label: "uncensored".into(),
                max_conf: 0.1,
                hit_frames: 0,
                strong_hits: 0,
                checked_frames: 10,
                duration: 100,
                ms: 500,
                manual: false,
                error: None,
            },
        );
        map.insert(
            f2.to_string_lossy().to_string(),
            MosaicResult {
                file: f2.to_string_lossy().to_string(),
                ok: true,
                label: "censored".into(),
                max_conf: 0.85,
                hit_frames: 3,
                strong_hits: 2,
                checked_frames: 5,
                duration: 100,
                ms: 400,
                manual: false,
                error: None,
            },
        );

        let plan = analyze(AnalyzeRequest {
            src_dir: None,
            src_files: Some(vec![
                f1.to_string_lossy().to_string(),
                f2.to_string_lossy().to_string(),
            ]),
            target_root: Some(tgt.to_string_lossy().to_string()),
            classify_mode: Some("mosaic_actor".into()),
            mosaic_dirs: Some(MosaicDirs {
                uncensored: "无码库".into(),
                censored: "有码库".into(),
                suspect: String::new(),
            }),
            mosaic_map: Some(map),
        });
        assert!(plan.ok);
        assert_eq!(plan.summary.mosaic_unc, 1);
        assert_eq!(plan.summary.mosaic_cen, 1);

        let exec_items = plan
            .items
            .iter()
            .map(|i| ExecuteItem {
                file: i.file.clone(),
                src_path: i.src_path.clone(),
                target_path: i.target_path.clone(),
                action: i.action.clone(),
            })
            .collect();
        let res = execute_plan(
            ExecuteRequest {
                src_dir: src.to_string_lossy().to_string(),
                target_root: tgt.to_string_lossy().to_string(),
                items: exec_items,
                overwrite: false,
                write_log: false,
            },
            None,
            |_| {},
        );
        assert_eq!(res.moved, 2);
        assert!(!res.cancelled);
        assert!(tgt.join("无码库").join("凉森玲梦").join("ABF-017-凉森玲梦.mp4").exists());
        assert!(tgt.join("有码库").join("石川澪").join("MIDV-057-石川澪.mp4").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_same_batch_duplicate_target_is_renamed() {
        let base = std::env::temp_dir().join(format!(
            "videocat_rs_dup_{}",
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let src_a = base.join("a");
        let src_b = base.join("b");
        let tgt = base.join("tgt");
        for d in [&src_a, &src_b, &tgt] {
            fs::create_dir_all(d).unwrap();
        }
        let name = "ABF-001-凉森玲梦.mp4";
        fs::write(src_a.join(name), b"video-a").unwrap();
        fs::write(src_b.join(name), b"video-b").unwrap();

        let plan = analyze(AnalyzeRequest {
            src_dir: None,
            src_files: Some(vec![
                src_a.join(name).to_string_lossy().to_string(),
                src_b.join(name).to_string_lossy().to_string(),
            ]),
            target_root: Some(tgt.to_string_lossy().to_string()),
            classify_mode: Some("actor".into()),
            mosaic_dirs: None,
            mosaic_map: None,
        });
        let targets: Vec<String> = plan.items.iter().map(|i| i.target_path.clone()).collect();
        assert_ne!(targets[0], targets[1]);
        assert!(targets[1].ends_with("ABF-001-凉森玲梦 (1).mp4"));
        assert!(plan.items.iter().all(|i| !i.will_overwrite));

        // 即使开了覆盖，两个文件也都完整保留，谁也不覆盖谁
        let exec_items = plan
            .items
            .iter()
            .map(|i| ExecuteItem {
                file: i.file.clone(),
                src_path: i.src_path.clone(),
                target_path: i.target_path.clone(),
                action: i.action.clone(),
            })
            .collect();
        let res = execute_plan(
            ExecuteRequest {
                src_dir: base.to_string_lossy().to_string(),
                target_root: tgt.to_string_lossy().to_string(),
                items: exec_items,
                overwrite: true,
                write_log: false,
            },
            None,
            |_| {},
        );
        assert_eq!(res.moved, 2);
        assert_eq!(res.overwritten, 0);
        assert_eq!(fs::read(&targets[0]).unwrap(), b"video-a");
        assert_eq!(fs::read(&targets[1]).unwrap(), b"video-b");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_move_stops_at_cancel_and_leaves_no_half_file() {
        let base = std::env::temp_dir().join(format!(
            "videocat_rs_cancel_{}",
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let src = base.join("src");
        let tgt = base.join("tgt");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tgt).unwrap();
        let names = ["ABF-001-凉森玲梦.mp4", "ABF-002-凉森玲梦.mp4", "ABF-003-凉森玲梦.mp4"];
        for (i, name) in names.iter().enumerate() {
            fs::write(src.join(name), format!("video-{}", i)).unwrap();
        }
        let items: Vec<ExecuteItem> = names
            .iter()
            .map(|name| ExecuteItem {
                file: name.to_string(),
                src_path: src.join(name).to_string_lossy().to_string(),
                target_path: tgt.join(name).to_string_lossy().to_string(),
                action: "move".into(),
            })
            .collect();
        let req = ExecuteRequest {
            src_dir: src.to_string_lossy().to_string(),
            target_root: tgt.to_string_lossy().to_string(),
            items,
            overwrite: false,
            write_log: false,
        };

        // 第一个文件移动完成后置位取消：后面两个不再处理
        let cancel = AtomicBool::new(false);
        let res = execute_plan(req.clone(), Some(&cancel), |ev| {
            if ev.done == 1 {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert!(res.cancelled);
        assert_eq!(res.moved, 1);
        assert_eq!(res.failed, 0);
        assert!(tgt.join(names[0]).exists());
        for name in &names[1..] {
            assert!(src.join(name).exists(), "{} 应仍留在源目录", name);
            assert!(!tgt.join(name).exists(), "{} 不该出现在目标目录", name);
        }
        // 没有留下临时文件
        for entry in fs::read_dir(&tgt).unwrap().flatten() {
            let p = entry.file_name().to_string_lossy().to_string();
            assert!(!p.contains("vctmp_") && !p.contains("vcbak_"), "残留临时文件：{}", p);
        }

        // 开始前就已置位：一个都不动
        let cancel = AtomicBool::new(true);
        let res = execute_plan(req, Some(&cancel), |_| {});
        assert!(res.cancelled);
        assert_eq!(res.moved, 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn execute_plan_rejects_escape_and_non_video_targets() {
        let base = std::env::temp_dir().join(format!("filmbox_cls_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let vid_src = src.join("ABC-001.mp4");
        let txt_src = src.join("note.txt");
        let victim = outside.join("ABC-001.mp4");
        fs::write(&vid_src, b"new-video").unwrap();
        fs::write(&txt_src, b"not-a-video").unwrap();
        fs::write(&victim, b"keep-me").unwrap();

        let req = ExecuteRequest {
            src_dir: src.to_string_lossy().to_string(),
            target_root: root.to_string_lossy().to_string(),
            items: vec![
                ExecuteItem {
                    file: "ABC-001.mp4".into(),
                    src_path: vid_src.to_string_lossy().to_string(),
                    target_path: victim.to_string_lossy().to_string(),
                    action: "move".into(),
                },
                ExecuteItem {
                    file: "ABC-001.mp4".into(),
                    src_path: vid_src.to_string_lossy().to_string(),
                    target_path: root.join("..").join("outside").join("ABC-001.mp4").to_string_lossy().to_string(),
                    action: "move".into(),
                },
                ExecuteItem {
                    file: "note.txt".into(),
                    src_path: txt_src.to_string_lossy().to_string(),
                    target_path: root.join("note.txt").to_string_lossy().to_string(),
                    action: "move".into(),
                },
            ],
            overwrite: true,
            write_log: false,
        };

        let res = execute_plan(req, None, |_| {});
        assert_eq!(res.moved, 0);
        assert_eq!(res.failed, 3);
        assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
        assert!(vid_src.exists());
        assert!(txt_src.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
