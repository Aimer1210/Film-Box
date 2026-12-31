//! 「视频命名」工具：合并 define-jav 与 define-fc2 的批量改名能力。
//!
//! 核心原则：先扫描预览（只读）→ 用户查演员 / 手改 / 勾选 → 确认后才执行改名。
//! 纯本地实现，不依赖 Python / MySQL；数据统一放在 `%APPDATA%\videodl-tauri\rename\`：
//! - `rename_config.json`       工具偏好
//! - `actor_map.json`           日文原名 → 中文译名
//! - `actor_conflicts.json`     冲突演员（只读提示，不自动裁决）
//! - `rename_log.txt`           执行日志（开启写日志且实际改名时追加）

pub mod actor_db;
pub mod fc2;
pub mod jav;
pub mod lookup;

use actor_db::{ActorDb, ConflictInfo, ImportCounts};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

const CONFIG_FILE: &str = "rename_config.json";
const LOG_FILE: &str = "rename_log.txt";
/// 日志超过这个大小就轮转，只保留上一份
const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// 残留清单最多返回的条数（总数另行给出）
const RESIDUE_LIST_MAX: usize = 200;
/// 「已合规」条目最多返回的数量，避免大目录把预览撑爆
const OK_ITEMS_MAX: usize = 3000;

pub fn data_dir() -> PathBuf {
    crate::config::data_dir().join("rename")
}

fn config_path() -> PathBuf {
    data_dir().join(CONFIG_FILE)
}

fn log_path() -> PathBuf {
    data_dir().join(LOG_FILE)
}

// ---------------------------------------------------------------- 配置

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RenameConfig {
    /// "auto" | "jav" | "fc2"
    pub mode: String,
    /// "javdb_first" | "javbus_first" | "javdb_only" | "javbus_only"
    pub lookup_source: String,
    pub recursive: bool,
    pub rename_dirs: bool,
    pub strip_markers: bool,
    /// 处理所有文件而不只视频（仅对 FC2 生效，慎用：种子会被误改）
    pub all_files: bool,
    pub write_log: bool,
    pub last_dir: String,
}

impl Default for RenameConfig {
    fn default() -> Self {
        Self {
            mode: "auto".to_string(),
            lookup_source: lookup::DEFAULT_LOOKUP_SOURCE.to_string(),
            recursive: true,
            rename_dirs: true,
            strip_markers: true,
            all_files: false,
            write_log: true,
            last_dir: String::new(),
        }
    }
}

impl RenameConfig {
    fn normalized(mut self) -> Self {
        if !matches!(self.mode.as_str(), "jav" | "fc2") {
            self.mode = "auto".to_string();
        }
        self.lookup_source = lookup::normalize_lookup_source(&self.lookup_source).to_string();
        self.last_dir = self.last_dir.trim().to_string();
        self
    }

    fn uses_fc2(&self) -> bool {
        self.mode != "jav"
    }

    fn uses_jav(&self) -> bool {
        self.mode != "fc2"
    }
}

pub fn load_config() -> RenameConfig {
    fs::read_to_string(config_path())
        .ok()
        .and_then(|t| {
            serde_json::from_str::<RenameConfig>(t.trim_start_matches('\u{feff}')).ok()
        })
        .map(RenameConfig::normalized)
        .unwrap_or_default()
}

pub fn save_config(cfg: RenameConfig) -> Result<RenameConfig, String> {
    let norm = cfg.normalized();
    crate::storage::write_json_atomic(&config_path(), &norm)?;
    Ok(norm)
}

// ---------------------------------------------------------------- 预览条目

/// 扫描出的一条改名建议。`new_name` 是预览结果，用户在前端可以改
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameItem {
    pub id: String,
    /// "fc2" | "jav"
    pub kind: String,
    pub is_dir: bool,
    pub parent_dir: String,
    pub old_path: String,
    pub old_name: String,
    /// 后端给出的建议名，供「还原建议名」用
    pub suggested: String,
    pub new_name: String,
    /// 扩展名（含点），文件夹为空
    pub ext: String,
    /// 如 "FC2-3964877" / "ABF-017"
    pub code: String,
    /// FC2 保留的后缀（如 "-极品" / "-1"）；查到演员后拼在演员名之后
    pub suffix: String,
    /// 目录深度，执行时深层优先
    pub depth: usize,
    pub size: u64,
    /// "ready" | "need_actor" | "conflict" | "warning" | "ok"
    pub status: String,
    /// 冲突校验之前的状态
    pub pre_status: String,
    pub disk_conflict: bool,
    pub batch_dup: bool,
    pub reason: String,
    pub checked: bool,
    pub needs_actor: bool,
    /// 纯大小写变化（Windows 走两步法）
    pub is_case_only: bool,
    /// "" | "multi_video" | "text_prefix"：结构性的注意项，查演员不会改变它
    pub warn_kind: String,
    pub release_date: String,
    pub ja_actors: Vec<String>,
    pub cn_actors: Vec<String>,
    pub conflict_actors: Vec<String>,
    pub conflict_options: Vec<ConflictInfo>,
}

impl RenameItem {
    #[allow(clippy::too_many_arguments)]
    fn new(
        kind: &str,
        is_dir: bool,
        path: &Path,
        old_name: &str,
        suggested: String,
        new_name: String,
        ext: &str,
        code: String,
        status: &str,
        reason: String,
        needs_actor: bool,
        warn_kind: &str,
    ) -> Self {
        RenameItem {
            id: format!(
                "{}:{}",
                if is_dir { 'd' } else { 'f' },
                path.to_string_lossy().to_lowercase()
            ),
            kind: kind.to_string(),
            is_dir,
            parent_dir: path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            old_path: path.to_string_lossy().into_owned(),
            old_name: old_name.to_string(),
            suggested,
            new_name,
            ext: ext.to_string(),
            code,
            suffix: String::new(),
            depth: path.components().count(),
            size: 0,
            status: status.to_string(),
            pre_status: status.to_string(),
            disk_conflict: false,
            batch_dup: false,
            reason,
            checked: status == "ready",
            needs_actor,
            is_case_only: false,
            warn_kind: warn_kind.to_string(),
            release_date: String::new(),
            ja_actors: Vec::new(),
            cn_actors: Vec::new(),
            conflict_actors: Vec::new(),
            conflict_options: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub cfg: RenameConfig,
}

/// 某个目录下现有的名字（小写）。前端手改新名后据此实时判断「目标已存在」
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiblingDir {
    pub dir: String,
    pub names: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub ok: bool,
    pub items: Vec<RenameItem>,
    /// 有效路径（执行时用于范围校验与残留复核）
    pub roots: Vec<String>,
    pub invalid: Vec<String>,
    pub unreadable: Vec<String>,
    /// 递归时散落在非番号文件夹深处的 JAV 视频：不处理，只计数提示
    pub skipped_deep: usize,
    /// 「已合规」条目总数（返回时最多带 OK_ITEMS_MAX 条）
    pub ok_total: usize,
    pub siblings: Vec<SiblingDir>,
    pub actor_count: usize,
    pub conflict_count: usize,
    pub data_dir: String,
    pub error: String,
}

impl ScanResult {
    fn error(msg: String) -> Self {
        ScanResult {
            ok: false,
            error: msg,
            data_dir: data_dir().to_string_lossy().into_owned(),
            ..Default::default()
        }
    }
}

fn dir_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn components_lower(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

fn same_path(a: &Path, b: &Path) -> bool {
    components_lower(a) == components_lower(b)
}

/// path 是否在 root 目录之内（不含 root 本身），忽略大小写
fn is_within(path: &Path, root: &Path) -> bool {
    let (a, b) = (components_lower(path), components_lower(root));
    a.len() > b.len() && a.starts_with(&b)
}

/// 用户在输入框里粘的路径可能带引号
fn clean_path_input(raw: &str) -> String {
    raw.trim().trim_matches('"').trim().to_string()
}

struct Ent {
    name: String,
    is_dir: bool,
    is_file: bool,
}

/// 读目录：跳过 `.` 开头的名字与符号链接（含目录联接，防止递归成环），按名字排序
fn list_dir(dir: &Path) -> Option<Vec<Ent>> {
    let rd = fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
            continue;
        }
        out.push(Ent {
            name,
            is_dir: ft.is_dir(),
            is_file: ft.is_file(),
        });
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Some(out)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_video(name: &str) -> bool {
    crate::classify::classifier::is_video_ext(Path::new(name))
}

struct Scanner<'a> {
    cfg: &'a RenameConfig,
    use_fc2: bool,
    use_jav: bool,
    items: Vec<RenameItem>,
    seen: HashSet<String>,
    /// dir_key → 该目录下现有名字（小写）
    siblings: BTreeMap<String, BTreeSet<String>>,
    skipped_deep: usize,
    unreadable: Vec<String>,
    /// 单选文件且联动了同番号父文件夹时，把父文件夹也登记进允许执行范围
    extra_roots: Vec<PathBuf>,
}

impl<'a> Scanner<'a> {
    fn new(cfg: &'a RenameConfig) -> Self {
        Scanner {
            cfg,
            use_fc2: cfg.uses_fc2(),
            use_jav: cfg.uses_jav(),
            items: Vec::new(),
            seen: HashSet::new(),
            siblings: BTreeMap::new(),
            skipped_deep: 0,
            unreadable: Vec::new(),
            extra_roots: Vec::new(),
        }
    }

    fn push(&mut self, item: RenameItem) {
        // 同一文件只能出现一次（嵌套的根目录、重复拖入）
        if self.seen.insert(item.old_path.to_lowercase()) {
            self.items.push(item);
        }
    }

    fn remember_siblings(&mut self, dir: &Path, entries: &[Ent]) {
        self.siblings.insert(
            dir_key(dir),
            entries.iter().map(|e| e.name.to_lowercase()).collect(),
        );
    }

    /// 文件夹名是否属于 JAV 系列-编号；FC2 系列的名字一律不当 JAV 处理
    fn jav_folder_kind<'n>(&self, name: &'n str) -> Option<jav::Parsed<'n>> {
        // 按文件夹判定：不拆扩展名。否则 `hhd800.com@FC2-PPV-…` 会被漏认，
        // 落到下一行被 JAV 解析成 `PPV-编号`
        if !self.use_jav || fc2::is_fc2_name(name, true) {
            return None;
        }
        jav::parse_series(name)
    }

    fn walk_dir(&mut self, dir: &Path, at_root: bool, jav: Option<&jav::Parsed<'_>>) {
        // 非递归：只处理目标文件夹的直接内层。根层的番号文件夹还要进去找它的视频，其余子目录不进
        if !at_root && !self.cfg.recursive && jav.is_none() {
            return;
        }
        let Some(entries) = list_dir(dir) else {
            self.unreadable.push(dir.to_string_lossy().into_owned());
            return;
        };
        self.remember_siblings(dir, &entries);

        if let Some(p) = jav {
            // 番号文件夹：内部视频归文件夹模式管，根层散落规则不适用
            self.jav_folder(dir, p, &entries);
        } else {
            for e in &entries {
                if e.is_file {
                    self.handle_file(dir, e, at_root);
                }
            }
        }

        for e in &entries {
            if !e.is_dir {
                continue;
            }
            let direct = at_root || self.cfg.recursive;
            if direct && self.use_fc2 && self.cfg.rename_dirs && fc2::is_fc2_name(&e.name, true) {
                self.fc2_entry(dir, e);
            }
            if !at_root && !self.cfg.recursive {
                continue;
            }
            let child = dir.join(&e.name);
            self.walk_dir(&child, false, self.jav_folder_kind(&e.name).as_ref());
        }
    }

    /// 根层：FC2 先认；不是 FC2 再按 JAV 散落文件处理。
    /// 深层：只有 FC2 会递归处理（define-fc2 默认递归），JAV 散落文件只在根层规范化
    fn handle_file(&mut self, parent: &Path, e: &Ent, at_root: bool) {
        let is_video = is_video(&e.name);
        // 文件按扩展名拆开判定，且必须传完整文件名：把已切过扩展名的 stem 传进来，
        // `hhd800.com@` 里的点会被当成扩展名，只剩 `hhd800` 被判定
        if self.use_fc2 && (is_video || self.cfg.all_files) && fc2::is_fc2_name(&e.name, false) {
            self.fc2_entry(parent, e);
            return;
        }
        if !self.use_jav || !is_video || fc2::is_fc2_name(&e.name, false) {
            return;
        }
        let (stem, _) = fc2::split_ext(&e.name);
        if jav::parse_series(&jav::strip_trailing_domain(stem)).is_none() {
            return;
        }
        if at_root {
            self.jav_loose_file(parent, e);
        } else {
            self.skipped_deep += 1;
        }
    }

    fn root_file(&mut self, path: &Path) {
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let Some(name) = path.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            return;
        };
        // 父目录清单要登记，兄弟文件重名才能在预览里查出来
        let parent_entries = list_dir(&parent);
        if let Some(entries) = parent_entries.as_deref() {
            self.remember_siblings(&parent, entries);
        }
        let before = self.items.len();
        self.handle_file(&parent, &Ent { name, is_dir: false, is_file: true }, true);

        // 单选文件且勾选了「文件夹同步改名」：若直接父目录是同番号专属目录（仅含这一条视频），
        // 把父目录也加入预览并同步拟改名；非番号目录（如「有码」「迅雷下载」）绝不碰
        if !self.cfg.rename_dirs || self.items.len() <= before {
            return;
        }
        let video_idx = before;
        if self.items[video_idx].is_dir {
            return;
        }
        let Some(entries) = parent_entries.as_deref() else {
            return;
        };
        let video_count = entries.iter().filter(|e| e.is_file && is_video(&e.name)).count();
        if video_count != 1 {
            return;
        }
        let Some(parent_name) = parent.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            return;
        };
        let Some(grandparent) = parent.parent() else {
            return;
        };
        if self.seen.contains(&parent.to_string_lossy().to_lowercase()) {
            return;
        }

        let v_kind = self.items[video_idx].kind.clone();
        let v_code = self.items[video_idx].code.clone();
        if v_kind == "jav" {
            let Some(dp) = self.jav_folder_kind(&parent_name) else {
                return;
            };
            if dp.code() != v_code {
                return;
            }
            if let Some(gp_entries) = list_dir(grandparent) {
                self.remember_siblings(grandparent, &gp_entries);
            }
            let ft = jav::build_target(&dp, self.cfg.strip_markers);
            let folder_has_actor = jav::has_cjk(&ft.tail);
            let mut marker_only = jav::looks_like_marker(dp.rest) && !jav::has_cjk(dp.rest);
            let mut has_actor = folder_has_actor;
            let mut cn_actors = jav::named_actors(&ft.tail);
            let mut target = ft.core.clone();

            let v_needs_actor = self.items[video_idx].needs_actor;
            if !folder_has_actor && !v_needs_actor {
                // 视频已经带了演员名（如 SSIS-362-小宵虎南.mp4），父目录直接对齐到视频主名
                let (v_stem, _) = fc2::split_ext(&self.items[video_idx].new_name);
                target = v_stem.to_string();
                has_actor = true;
                marker_only = false;
                cn_actors = self.items[video_idx].cn_actors.clone();
            } else if folder_has_actor && v_needs_actor {
                // 父目录带了演员名而视频没带：把视频也同步对齐到父目录标准名
                let v_ext = self.items[video_idx].ext.clone();
                let v_new = format!("{}{}", ft.core, v_ext);
                let v_old = self.items[video_idx].old_name.clone();
                let v_item = &mut self.items[video_idx];
                v_item.new_name = v_new.clone();
                v_item.suggested = v_new.clone();
                v_item.needs_actor = false;
                v_item.cn_actors = cn_actors.clone();
                if v_new != v_old {
                    v_item.status = "ready".to_string();
                    v_item.checked = true;
                    v_item.reason.clear();
                } else {
                    v_item.status = "ok".to_string();
                    v_item.checked = false;
                }
            }

            let (status, reason, checked): (&str, String, bool) = if parent_name == target {
                ("ok", String::new(), false)
            } else if marker_only {
                (
                    "need_actor",
                    "文件夹名仅含番号 + 标记，缺演员名：可查询补全或手改".to_string(),
                    false,
                )
            } else if has_actor {
                ("ready", String::new(), true)
            } else {
                ("ready", "未带演员名：可查询补全".to_string(), true)
            };
            let mut dir_item = RenameItem::new(
                "jav",
                true,
                &parent,
                &parent_name,
                target.clone(),
                target,
                "",
                v_code,
                status,
                reason,
                !has_actor,
                "",
            );
            dir_item.checked = checked;
            dir_item.cn_actors = cn_actors;
            self.push(dir_item);
            self.extra_roots.push(parent);
        } else if v_kind == "fc2" && fc2::is_fc2_name(&parent_name, true) {
            let p_new = fc2::make_new(&parent_name, true);
            let p_code = fc2::code_of(p_new.as_deref().unwrap_or(&parent_name), true);
            if p_code.as_deref() != Some(v_code.as_str()) {
                return;
            }
            if let Some(gp_entries) = list_dir(grandparent) {
                self.remember_siblings(grandparent, &gp_entries);
            }
            self.fc2_entry(
                grandparent,
                &Ent {
                    name: parent_name,
                    is_dir: true,
                    is_file: false,
                },
            );
            self.extra_roots.push(parent);
        }
    }

    fn fc2_entry(&mut self, parent: &Path, e: &Ent) {
        if e.is_dir && !self.cfg.rename_dirs {
            return;
        }
        let path = parent.join(&e.name);
        let new_name = fc2::make_new(&e.name, e.is_dir);
        let (status, target) = match new_name {
            Some(n) => ("ready", n),
            None => ("ok", e.name.clone()),
        };
        let code = fc2::code_of(&target, e.is_dir)
            .or_else(|| fc2::code_of(&e.name, e.is_dir))
            .unwrap_or_default();
        let suffix = fc2::suffix_of(&target, e.is_dir);
        let existing_actors = fc2::named_actors_in_suffix(&suffix);
        let has_actor = !existing_actors.is_empty();
        let needs_actor = !code.is_empty() && !has_actor;
        let (_, ext) = fc2::split_ext(&e.name);
        let mut item = RenameItem::new(
            "fc2",
            e.is_dir,
            &path,
            &e.name,
            target.clone(),
            target,
            if e.is_dir { "" } else { ext },
            code,
            status,
            String::new(),
            needs_actor,
            "",
        );
        item.suffix = if has_actor { String::new() } else { suffix };
        item.cn_actors = existing_actors;
        if !e.is_dir {
            item.size = file_size(&path);
        }
        self.push(item);
    }

    /// 文件夹模式：子文件夹名就是标准答案
    fn jav_folder(&mut self, dir: &Path, p: &jav::Parsed<'_>, entries: &[Ent]) {
        let dir_name = dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut t = jav::build_target(p, self.cfg.strip_markers);
        let code = p.code();
        let mut has_actor = jav::has_cjk(&t.tail);
        let mut named = jav::named_actors(&t.tail);
        let mut marker_only = jav::looks_like_marker(p.rest) && !jav::has_cjk(p.rest);
        let videos: Vec<&Ent> = entries
            .iter()
            .filter(|e| e.is_file && is_video(&e.name))
            .collect();

        // 文件夹名缺演员、但里面唯一同番号视频已经带中文演员名时，沿用视频名里的演员，避免抹掉已有演员名
        if videos.len() == 1 && !has_actor {
            let (vstem, _) = fc2::split_ext(&videos[0].name);
            let vclean = jav::strip_trailing_domain(vstem);
            if let Some(vp) = jav::parse_series(&vclean) {
                if vp.code() == code {
                    let vt = jav::build_target(&vp, self.cfg.strip_markers);
                    if jav::has_cjk(&vt.tail) {
                        named = jav::named_actors(&vt.tail);
                        t = vt;
                        has_actor = true;
                        marker_only = false;
                    }
                }
            }
        }

        let (pre_status, reason, warn_kind): (&str, String, &str) = if videos.len() > 1 {
            (
                "warning",
                format!("文件夹内有 {} 个视频，对应关系不明，请人工处理", videos.len()),
                "multi_video",
            )
        } else if marker_only {
            (
                "need_actor",
                "文件夹名仅含番号 + 标记，缺演员名：可查询补全或手改".to_string(),
                "",
            )
        } else if has_actor {
            ("ready", String::new(), "")
        } else {
            ("ready", "未带演员名：可查询补全".to_string(), "")
        };

        if self.cfg.rename_dirs {
            let (status, checked) = if dir_name == t.core {
                ("ok", false)
            } else {
                (pre_status, pre_status == "ready")
            };
            let mut item = RenameItem::new(
                "jav",
                true,
                dir,
                &dir_name,
                t.core.clone(),
                t.core.clone(),
                "",
                code.clone(),
                status,
                reason.clone(),
                !has_actor,
                warn_kind,
            );
            item.checked = checked;
            item.cn_actors = named.clone();
            self.push(item);
        }

        if videos.len() == 1 {
            let v = videos[0];
            let (_, ext) = fc2::split_ext(&v.name);
            let new_name = format!("{}{}", t.core, ext);
            let (status, checked) = if new_name == v.name {
                // 名字已是不带演员的标准写法：文件夹因缺演员待定时，视频同样标缺演员，查完演员才会变
                (if marker_only { "need_actor" } else { "ok" }, false)
            } else {
                (pre_status, pre_status == "ready")
            };
            let path = dir.join(&v.name);
            let mut item = RenameItem::new(
                "jav",
                false,
                &path,
                &v.name,
                new_name.clone(),
                new_name,
                ext,
                code.clone(),
                status,
                reason.clone(),
                !has_actor,
                warn_kind,
            );
            item.checked = checked;
            item.cn_actors = named.clone();
            item.size = file_size(&path);
            self.push(item);
        } else {
            // 多个视频：不猜对应关系，保持原名交给人工
            for v in &videos {
                let (_, ext) = fc2::split_ext(&v.name);
                let path = dir.join(&v.name);
                let item = RenameItem::new(
                    "jav",
                    false,
                    &path,
                    &v.name,
                    v.name.clone(),
                    v.name.clone(),
                    ext,
                    code.clone(),
                    "warning",
                    format!("{}（{}）", reason, v.name),
                    !has_actor,
                    warn_kind,
                );
                self.push(item);
            }
        }
    }

    /// 根层散落视频：去垃圾前缀、系列大写、补横线、剥离版本标记
    fn jav_loose_file(&mut self, parent: &Path, e: &Ent) {
        let (stem, ext) = fc2::split_ext(&e.name);
        let cleaned = jav::strip_trailing_domain(stem);
        let Some(p) = jav::parse_series(&cleaned) else {
            return;
        };
        let t = jav::build_target(&p, self.cfg.strip_markers);
        let path = parent.join(&e.name);
        let new_name = format!("{}{}", t.core, ext);
        let has_actor = jav::has_cjk(&t.tail);

        let mut item = if new_name == e.name {
            // 名字已是标准写法但不带演员：与文件夹模式一致，仍标缺演员，可查询补全
            RenameItem::new(
                "jav",
                false,
                &path,
                &e.name,
                new_name.clone(),
                new_name,
                ext,
                p.code(),
                "ok",
                String::new(),
                !has_actor,
                "",
            )
        } else {
            // 番号前面的部分：不像垃圾前缀却带文字，可能是有效标题，不擅改
            let prefix = &e.name[..p.start];
            let text_prefix =
                !prefix.is_empty() && !jav::is_garbage_prefix(prefix) && jav::has_cjk(prefix);
            let (status, reason, warn_kind): (&str, String, &str) = if text_prefix {
                (
                    "warning",
                    format!(
                        "前缀「{}」含文字，可能是有效标题，未擅改；确认无误可勾选",
                        prefix.trim()
                    ),
                    "text_prefix",
                )
            } else if has_actor {
                ("ready", String::new(), "")
            } else {
                ("ready", "未带演员名：可查询补全".to_string(), "")
            };
            RenameItem::new(
                "jav",
                false,
                &path,
                &e.name,
                new_name.clone(),
                new_name,
                ext,
                p.code(),
                status,
                reason,
                !has_actor,
                warn_kind,
            )
        };
        item.cn_actors = jav::named_actors(&t.tail);
        item.size = file_size(&path);
        self.push(item);
    }

    fn target_key(item: &RenameItem) -> String {
        format!(
            "{}\\{}",
            dir_key(Path::new(&item.parent_dir)),
            item.new_name.to_lowercase()
        )
    }

    /// 冲突校验：同批次重名、目标在磁盘上已存在
    fn finish(
        mut self,
    ) -> (
        Vec<RenameItem>,
        usize,
        BTreeMap<String, BTreeSet<String>>,
        usize,
        Vec<String>,
        Vec<PathBuf>,
    ) {
        let mut target_count: HashMap<String, usize> = HashMap::new();
        for it in &self.items {
            if it.status != "ok" && it.new_name != it.old_name {
                *target_count.entry(Self::target_key(it)).or_default() += 1;
            }
        }
        for it in &mut self.items {
            it.is_case_only =
                it.new_name != it.old_name && it.new_name.to_lowercase() == it.old_name.to_lowercase();
            if it.status == "ok" || it.new_name == it.old_name {
                continue;
            }
            it.batch_dup = target_count.get(&Self::target_key(it)).copied().unwrap_or(0) > 1;
            // 纯大小写改名指向的就是自己，不算「目标已存在」
            if !it.is_case_only
                && self
                    .siblings
                    .get(&dir_key(Path::new(&it.parent_dir)))
                    .map_or(false, |names| names.contains(&it.new_name.to_lowercase()))
            {
                it.disk_conflict = true;
            }
            if it.disk_conflict {
                it.status = "conflict".to_string();
                it.reason = format!("目标「{}」已存在，未覆盖；可手改新名", it.new_name);
                it.checked = false;
            } else if it.batch_dup {
                it.status = "conflict".to_string();
                it.reason = format!("同批次另有条目也改为「{}」，请手改区分", it.new_name);
                it.checked = false;
            }
        }

        // 只带回有待改条目的目录清单；缺演员的条目查询后会变成待改，所在目录也要带上
        let mut used: HashSet<String> = HashSet::new();
        let mut items = Vec::new();
        let mut ok_items = Vec::new();
        for it in self.items {
            if it.status == "ok" {
                if it.needs_actor && it.warn_kind.is_empty() {
                    used.insert(dir_key(Path::new(&it.parent_dir)));
                }
                ok_items.push(it);
            } else {
                used.insert(dir_key(Path::new(&it.parent_dir)));
                items.push(it);
            }
        }
        self.siblings.retain(|k, _| used.contains(k));
        let ok_total = ok_items.len();
        items.extend(ok_items.into_iter().take(OK_ITEMS_MAX));
        (
            items,
            ok_total,
            self.siblings,
            self.skipped_deep,
            self.unreadable,
            self.extra_roots,
        )
    }
}

/// 扫描是纯只读的：只生成预览计划，不改动磁盘上任何文件
pub fn scan(paths: &[String], cfg: &RenameConfig) -> ScanResult {
    let mut res = ScanResult {
        ok: true,
        data_dir: data_dir().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let db = actor_db::load(&data_dir());
    res.actor_count = db.map.len();
    res.conflict_count = db.conflicts.len();

    let mut roots: Vec<PathBuf> = Vec::new();
    for raw in paths {
        let p = clean_path_input(raw);
        if p.is_empty() {
            continue;
        }
        let path = PathBuf::from(&p);
        if !path.exists() {
            res.invalid.push(p);
            continue;
        }
        if roots.iter().any(|r| same_path(r, &path)) {
            continue;
        }
        roots.push(path);
    }
    // 互相嵌套的根目录只留最外层的
    let roots: Vec<PathBuf> = roots
        .iter()
        .filter(|r| !roots.iter().any(|o| !same_path(o, r) && is_within(r, o)))
        .cloned()
        .collect();
    res.roots = roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();

    let mut sc = Scanner::new(cfg);
    for root in &roots {
        if root.is_dir() {
            let mut matched_self = false;
            if cfg.rename_dirs {
                if let (Some(root_name), Some(grandparent)) = (
                    root.file_name().map(|s| s.to_string_lossy().into_owned()),
                    root.parent(),
                ) {
                    if sc.use_fc2 && fc2::is_fc2_name(&root_name, true) {
                        if let Some(gp_entries) = list_dir(grandparent) {
                            sc.remember_siblings(grandparent, &gp_entries);
                        }
                        sc.fc2_entry(
                            grandparent,
                            &Ent {
                                name: root_name,
                                is_dir: true,
                                is_file: false,
                            },
                        );
                        sc.walk_dir(root, true, None);
                        matched_self = true;
                    } else if let Some(p) = sc.jav_folder_kind(&root_name) {
                        // 直接选中单个番号目录时，仅当其内部恰有 1 个同番号视频才把目录本身视为待改对象，
                        // 防止把普通上级目录名（如含数字的临时目录）误当成 JAV 番号目录
                        if let Some(entries) = list_dir(root) {
                            let videos: Vec<&Ent> = entries
                                .iter()
                                .filter(|e| e.is_file && is_video(&e.name))
                                .collect();
                            if videos.len() == 1 {
                                let (vstem, _) = fc2::split_ext(&videos[0].name);
                                if let Some(vp) = jav::parse_series(&jav::strip_trailing_domain(vstem)) {
                                    if vp.code() == p.code() {
                                        if let Some(gp_entries) = list_dir(grandparent) {
                                            sc.remember_siblings(grandparent, &gp_entries);
                                        }
                                        sc.walk_dir(root, true, Some(&p));
                                        matched_self = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !matched_self {
                sc.walk_dir(root, true, None);
            }
        } else {
            sc.root_file(root);
        }
    }
    let (items, ok_total, siblings, skipped_deep, unreadable, extra_roots) = sc.finish();
    let mut all_roots = roots;
    for er in extra_roots {
        if !all_roots.iter().any(|r| same_path(r, &er)) {
            all_roots.push(er);
        }
    }
    res.roots = all_roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    res.items = items;
    res.ok_total = ok_total;
    res.siblings = siblings
        .into_iter()
        .map(|(dir, names)| SiblingDir {
            dir,
            names: names.into_iter().collect(),
        })
        .collect();
    res.skipped_deep = skipped_deep;
    res.unreadable = unreadable;
    res
}

// ---------------------------------------------------------------- 演员解析

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveInput {
    pub code: String,
    #[serde(default)]
    pub release_date: String,
    #[serde(default)]
    pub ja_actors: Vec<String>,
}

/// 查到演员后按译名库解析出的结果：目标名主体 + 待确认 / 冲突清单
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedCode {
    pub code: String,
    pub release_date: String,
    /// `番号-演员1-演员2`（不含扩展名）
    pub core: String,
    pub ja_actors: Vec<String>,
    pub cn_actors: Vec<String>,
    /// 译名库未收录的日文原名（目标名里暂填原名）
    pub unknown_actors: Vec<String>,
    /// 命中冲突清单的日文原名（目标名里暂填原名）
    pub conflicts: Vec<ConflictInfo>,
    /// "ready" | "warning" | "conflict"
    pub status: String,
    pub reason: String,
    pub checked: bool,
}

/// 冲突不自动裁决：任一演员命中冲突清单 → 整条 conflict；
/// 没有冲突但有未收录的 → 暂填日文原名，标 warning 待确认；全部有译名才 ready。
/// 无署名演员时：传统 JAV 按 define-jav 铁律用 `番号-素人`；FC2 保持原番号不加 `-素人`
pub fn resolve_code(input: &ResolveInput, db: &ActorDb) -> ResolvedCode {
    let code = input.code.trim().to_ascii_uppercase();
    let is_fc2 = crate::parse::extract_fc2_digits(&code).is_some();
    let mut names: Vec<String> = Vec::new();
    let mut cn = Vec::new();
    let mut unknown = Vec::new();
    let mut conflicts: Vec<ConflictInfo> = Vec::new();
    let actors: Vec<&str> = input
        .ja_actors
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    for ja in &actors {
        if let Some(candidates) = db.conflicts.get(*ja) {
            conflicts.push(ConflictInfo {
                ja: ja.to_string(),
                candidates: candidates.clone(),
            });
            names.push(ja.to_string());
        } else if let Some(zh) = db.map.get(*ja).map(|z| actor_db::simplify_zh(z)) {
            cn.push(zh.clone());
            names.push(zh);
        } else {
            unknown.push(ja.to_string());
            names.push(ja.to_string());
        }
    }
    let (core, status, reason, checked) = if actors.is_empty() {
        if is_fc2 {
            (
                code.clone(),
                "ready",
                "JavDB 未标注演员，保持原番号命名".to_string(),
                true,
            )
        } else {
            names = vec!["素人".to_string()];
            (
                format!("{}-{}", code, names.join("-")),
                "ready",
                "站点无署名演员，按「素人」命名".to_string(),
                true,
            )
        }
    } else if !conflicts.is_empty() {
        (
            format!("{}-{}", code, names.join("-")),
            "conflict",
            format!(
                "译名冲突：{}。请从候选里选定或输入译名",
                conflicts
                    .iter()
                    .map(|c| format!("{}（{}）", c.ja, c.candidates.join(" / ")))
                    .collect::<Vec<_>>()
                    .join("；")
            ),
            false,
        )
    } else if !unknown.is_empty() {
        (
            format!("{}-{}", code, names.join("-")),
            "warning",
            format!(
                "译名库未收录：{}。暂填日文原名，确认中文名后可存入译名库",
                unknown.join("、")
            ),
            false,
        )
    } else {
        (
            format!("{}-{}", code, names.join("-")),
            "ready",
            format!("已补全演员：{}", cn.join("-")),
            true,
        )
    };
    ResolvedCode {
        core,
        code,
        release_date: input.release_date.trim().to_string(),
        ja_actors: input.ja_actors.clone(),
        cn_actors: cn,
        unknown_actors: unknown,
        conflicts,
        status: status.to_string(),
        reason,
        checked,
    }
}

// ---------------------------------------------------------------- 执行

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecItem {
    pub id: String,
    pub old_path: String,
    pub new_name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecRequest {
    #[serde(default)]
    pub items: Vec<ExecItem>,
    /// 本次扫描的有效路径；只允许改这些范围之内的东西
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub cfg: RenameConfig,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecItemResult {
    pub id: String,
    /// "ok" | "skipped" | "failed" | "cancelled"
    pub status: String,
    pub reason: String,
    pub old_path: String,
    pub new_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidueItem {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResult {
    pub ok: bool,
    pub success: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cancelled: bool,
    pub items: Vec<ExecItemResult>,
    pub residue: Vec<ResidueItem>,
    pub residue_total: usize,
    /// 实际写了日志时才有值
    pub log_path: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecProgress {
    pub done: usize,
    pub total: usize,
    pub label: String,
}

fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let low = stem.to_ascii_uppercase();
    if matches!(low.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    low.len() == 4
        && (low.starts_with("COM") || low.starts_with("LPT"))
        && low.as_bytes()[3].is_ascii_digit()
}

/// 拦截 Windows 禁用字符、空文件名、尾随点或空格、保留设备名与路径穿越（`..`）。
/// 名字里不允许出现路径分隔符，所以 `parent.join(name)` 一定还落在原目录
pub fn validate_new_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("文件名不能为空".to_string());
    }
    if name != name.trim() {
        return Err("文件名首尾不能有空格".to_string());
    }
    if name == "." || name == ".." {
        return Err("文件名无效".to_string());
    }
    if name.ends_with('.') {
        return Err("文件名不能以点结尾".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("文件名不能包含控制字符".to_string());
    }
    if name.chars().any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) {
        return Err(r#"文件名不能包含 \ / : * ? " < > |"#.to_string());
    }
    if is_reserved_device_name(name) {
        return Err("不能使用 Windows 保留设备名（CON / PRN / AUX / NUL / COM1-9 / LPT1-9）".to_string());
    }
    if name.chars().count() > 255 {
        return Err("文件名过长（最多 255 个字符）".to_string());
    }
    Ok(())
}

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(lp_existing_filename: *const u16, lp_new_filename: *const u16, dw_flags: u32) -> i32;
    fn GetLastError() -> u32;
}

fn to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// 不带 MOVEFILE_REPLACE_EXISTING 的改名：目标已存在时直接失败，绝不会静默覆盖。
/// `std::fs::rename` 在 Windows 上会替换已有目标，用户文件不能走它
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let f = to_wide(from);
    let t = to_wide(to);
    // SAFETY: 两个以 0 结尾的宽字符串在调用期间一直有效
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
    }
}

fn is_already_exists(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(80) | Some(183) // ERROR_FILE_EXISTS / ERROR_ALREADY_EXISTS
    )
}

enum Outcome {
    Done(PathBuf),
    Skipped(String),
    Failed(String),
}

/// 纯大小写改名走两步：`old → old.__filmbox_tmp__ → new`。
/// 第二步失败时回滚第一步；回滚也失败就把临时名报给用户
fn two_step_rename(old: &Path, target: &Path) -> Outcome {
    let Some(parent) = target.parent() else {
        return Outcome::Failed("没有上级目录".to_string());
    };
    let base = format!(
        "{}.__filmbox_tmp__",
        old.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    );
    let mut tmp = parent.join(&base);
    let mut n = 1u32;
    while tmp.exists() {
        if n > 999 {
            return Outcome::Failed("临时名被占用，无法完成大小写改名".to_string());
        }
        tmp = parent.join(format!("{}.{}", base, n));
        n += 1;
    }
    if let Err(e) = rename_no_replace(old, &tmp) {
        return Outcome::Failed(format!("改名失败：{}", e));
    }
    match rename_no_replace(&tmp, target) {
        Ok(()) => Outcome::Done(target.to_path_buf()),
        Err(e) => {
            let tmp_name = tmp.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if rename_no_replace(&tmp, old).is_ok() {
                Outcome::Failed(format!("改名失败：{}（已回滚，原名未变）", e))
            } else {
                Outcome::Failed(format!(
                    "改名失败：{}（回滚失败，文件暂名为「{}」）",
                    e, tmp_name
                ))
            }
        }
    }
}

/// 改一条。落盘前重新检查磁盘现状，绝不静默覆盖
fn execute_one(old: &Path, new_name: &str, roots: &[PathBuf]) -> Outcome {
    let plain = old.is_absolute()
        && old.components().any(|c| matches!(c, Component::Prefix(_)))
        && !old.components().any(|c| matches!(c, Component::ParentDir));
    if !plain {
        return Outcome::Skipped("路径无效（必须是绝对路径）".to_string());
    }
    if !roots.iter().any(|r| same_path(old, r) || is_within(old, r)) {
        return Outcome::Skipped("不在本次扫描范围内".to_string());
    }
    if let Err(reason) = validate_new_name(new_name) {
        return Outcome::Failed(format!("文件名非法：{}", reason));
    }
    let Some(old_name) = old.file_name().map(|s| s.to_string_lossy().into_owned()) else {
        return Outcome::Skipped("路径无效".to_string());
    };
    if new_name == old_name {
        return Outcome::Skipped("名称未变化".to_string());
    }
    if !(old.is_dir() || old.is_file()) {
        return Outcome::Skipped("源已不存在或无法访问".to_string());
    }
    let Some(parent) = old.parent() else {
        return Outcome::Skipped("路径无效".to_string());
    };
    let target = parent.join(new_name);

    if new_name.to_lowercase() == old_name.to_lowercase() {
        return two_step_rename(old, &target);
    }
    if target.exists() {
        return Outcome::Skipped(format!("目标已存在，未覆盖：{}", new_name));
    }
    match rename_no_replace(old, &target) {
        Ok(()) => Outcome::Done(target),
        Err(e) if is_already_exists(&e) => {
            Outcome::Skipped(format!("目标已存在，未覆盖：{}", new_name))
        }
        Err(e) => Outcome::Failed(format!("改名失败：{}", e)),
    }
}

/// 执行后残留校验：范围内是否仍有 FC2 旧格式（只处理视频扩展名与文件夹，与扫描一致）
fn fc2_residue(roots: &[PathBuf], cfg: &RenameConfig) -> (Vec<ResidueItem>, usize) {
    let mut all: Vec<ResidueItem> = Vec::new();

    fn check_name(path: &Path, is_dir: bool, cfg: &RenameConfig, all: &mut Vec<ResidueItem>) {
        let allowed = is_dir || cfg.all_files || is_video(&path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        if !allowed || (is_dir && !cfg.rename_dirs) {
            return;
        }
        let Some(name) = path.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            return;
        };
        if let Some(reason) = fc2::residue_reason(&name, is_dir) {
            all.push(ResidueItem {
                path: path.to_string_lossy().into_owned(),
                reason: reason.to_string(),
            });
        }
    }

    fn walk(dir: &Path, recursive: bool, cfg: &RenameConfig, all: &mut Vec<ResidueItem>) {
        let Some(entries) = list_dir(dir) else {
            return;
        };
        for e in entries {
            let path = dir.join(&e.name);
            check_name(&path, e.is_dir, cfg, all);
            if recursive && e.is_dir {
                walk(&path, recursive, cfg, all);
            }
        }
    }

    for root in roots {
        if root.is_file() {
            check_name(root, false, cfg, &mut all);
        } else if root.is_dir() {
            walk(root, cfg.recursive, cfg, &mut all);
        }
    }
    let total = all.len();
    all.truncate(RESIDUE_LIST_MAX);
    (all, total)
}

fn append_log(path: &Path, lines: &[String]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建数据目录失败：{}", e))?;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > LOG_ROTATE_BYTES {
            let _ = fs::rename(path, path.with_extension("old.txt"));
        }
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("日志写入失败：{}", e))?;
    let mut text = String::new();
    if f.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        text.push('\n');
    }
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    f.write_all(text.as_bytes())
        .map_err(|e| format!("日志写入失败：{}", e))
}

fn push_result(
    out: &mut ExecResult,
    it: &ExecItem,
    status: &str,
    reason: &str,
    new_path: Option<PathBuf>,
) {
    out.items.push(ExecItemResult {
        id: it.id.clone(),
        status: status.to_string(),
        reason: reason.to_string(),
        old_path: it.old_path.clone(),
        new_path: new_path
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    });
}

/// 执行顺序铁律：先改所有文件，再按目录深度从深到浅改文件夹——
/// 父目录先改名会让子路径失效。落盘前逐条复核，绝不覆盖已有文件/文件夹。
/// `log` 为 None 时不写日志；有值且实际改了名（成功数 > 0）才追加
pub fn execute(
    req: &ExecRequest,
    cancel: &AtomicBool,
    log: Option<&Path>,
    mut on_progress: impl FnMut(usize, usize, &str),
) -> ExecResult {
    let mut out = ExecResult {
        ok: true,
        ..Default::default()
    };
    let roots: Vec<PathBuf> = req.roots.iter().map(PathBuf::from).collect();

    let mut plan: Vec<(&ExecItem, PathBuf, bool, usize)> = req
        .items
        .iter()
        .map(|it| {
            let path = PathBuf::from(&it.old_path);
            let depth = path.components().count();
            let is_dir = path.is_dir();
            (it, path, is_dir, depth)
        })
        .collect();
    plan.sort_by_key(|(_, _, is_dir, depth)| (*is_dir, std::cmp::Reverse(*depth)));

    let total = plan.len();
    for (idx, (it, path, _, _)) in plan.iter().enumerate() {
        on_progress(idx, total, &it.old_path);
        if cancel.load(Ordering::Relaxed) {
            // 剩下的全部不再处理；已经改完的保持结果
            for (rest, _, _, _) in plan.iter().skip(idx) {
                push_result(&mut out, rest, "cancelled", "已取消，未处理", None);
            }
            out.cancelled = true;
            break;
        }
        match execute_one(path, &it.new_name, &roots) {
            Outcome::Done(new_path) => {
                out.success += 1;
                push_result(&mut out, it, "ok", "", Some(new_path));
            }
            Outcome::Skipped(reason) => {
                out.skipped += 1;
                push_result(&mut out, it, "skipped", &reason, None);
            }
            Outcome::Failed(reason) => {
                out.failed += 1;
                push_result(&mut out, it, "failed", &reason, None);
            }
        }
    }
    on_progress(total, total, "");

    if req.cfg.uses_fc2() {
        // 若直接选中的文件、目录或其上级目录本身刚被改名，残留校验应指向新路径而不是已不存在的旧路径
        let renamed_pairs: Vec<(PathBuf, PathBuf)> = out
            .items
            .iter()
            .filter(|it| it.status == "ok" && !it.new_path.is_empty())
            .map(|it| (PathBuf::from(&it.old_path), PathBuf::from(&it.new_path)))
            .collect();
        let verify_roots: Vec<PathBuf> = roots
            .iter()
            .map(|r| {
                let mut cur = r.clone();
                if let Some((_, new_p)) = renamed_pairs.iter().find(|(old_p, _)| same_path(&cur, old_p)) {
                    cur = new_p.clone();
                }
                for (old_p, new_p) in &renamed_pairs {
                    if is_within(&cur, old_p) {
                        let mut rebuilt = new_p.clone();
                        for comp in cur.components().skip(old_p.components().count()) {
                            rebuilt.push(comp);
                        }
                        cur = rebuilt;
                    }
                }
                cur
            })
            .collect();
        let (list, total) = fc2_residue(&verify_roots, &req.cfg);
        out.residue = list;
        out.residue_total = total;
    }

    if let Some(path) = log {
        if out.success > 0 {
            let mut lines = vec![
                format!(
                    "[{}] 模式:{} ｜ 成功 {} 失败 {} 跳过 {} 残留 {}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                    req.cfg.mode,
                    out.success,
                    out.failed,
                    out.skipped,
                    out.residue_total
                ),
                format!("  范围: {}", req.roots.join(", ")),
            ];
            for r in &out.items {
                match r.status.as_str() {
                    "ok" => lines.push(format!("  {} -> {}", r.old_path, r.new_path)),
                    "skipped" => lines.push(format!("  [跳过] {}: {}", r.old_path, r.reason)),
                    "failed" => lines.push(format!("  [失败] {}: {}", r.old_path, r.reason)),
                    _ => {}
                }
            }
            match append_log(path, &lines) {
                Ok(()) => out.log_path = path.to_string_lossy().into_owned(),
                Err(e) => out.error = e,
            }
        }
    }
    out
}

// ---------------------------------------------------------------- 命令

/// 同一时刻只允许一个任务（查演员 / 执行改名共用一个槽位），取消标志也只有一个
#[derive(Default)]
pub struct RenameState {
    pub active: Mutex<Option<Arc<AtomicBool>>>,
}

/// 任务结束（含 panic）时清空登记，否则之后的任务都会被拒绝
struct JobGuard(AppHandle);

impl Drop for JobGuard {
    fn drop(&mut self) {
        let Some(state) = self.0.try_state::<RenameState>() else {
            return;
        };
        if let Ok(mut guard) = state.active.lock() {
            *guard = None;
            drop(guard);
        }
        drop(state);
    }
}

fn begin_job(app: &AppHandle) -> Result<(Arc<AtomicBool>, JobGuard), String> {
    let flag = Arc::new(AtomicBool::new(false));
    {
        let Some(state) = app.try_state::<RenameState>() else {
            return Err("状态未初始化".to_string());
        };
        let mut guard = state.active.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("已有任务正在进行中".to_string());
        }
        *guard = Some(flag.clone());
    }
    Ok((flag, JobGuard(app.clone())))
}

#[tauri::command]
pub fn rename_get_config() -> RenameConfig {
    load_config()
}

#[tauri::command]
pub fn rename_set_config(cfg: RenameConfig) -> Result<RenameConfig, String> {
    save_config(cfg)
}

/// 扫描目录 / 文件，生成只读预览计划。目录遍历是同步 IO，放进阻塞线程池
#[tauri::command]
pub async fn rename_scan(req: ScanRequest) -> ScanResult {
    tauri::async_runtime::spawn_blocking(move || scan(&req.paths, &req.cfg))
        .await
        .unwrap_or_else(|e| ScanResult::error(format!("扫描失败：{}", e)))
}

/// 按用户最终勾选与编辑后的列表执行改名
#[tauri::command]
pub async fn rename_execute(app: AppHandle, req: ExecRequest) -> Result<ExecResult, String> {
    let (flag, _guard) = begin_job(&app)?;
    let log_file: Option<PathBuf> = if req.cfg.write_log {
        Some(log_path())
    } else {
        None
    };
    let emit_app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        execute(&req, &flag, log_file.as_deref(), |done, total, label| {
            let _ = emit_app.emit(
                "rename-progress",
                ExecProgress {
                    done,
                    total,
                    label: label.to_string(),
                },
            );
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// 置位取消标志，同时覆盖查演员与执行改名。返回当前是否有任务在跑
#[tauri::command]
pub fn rename_cancel(state: State<'_, RenameState>) -> bool {
    let Ok(guard) = state.active.lock() else {
        return false;
    };
    match guard.as_ref() {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// 批量查演员与发行日期（支持 JavDB / JavBus 切换及兜底、取消与进度事件）
#[tauri::command]
pub async fn rename_lookup_actors(
    app: AppHandle,
    codes: Vec<String>,
    lookup_source: Option<String>,
) -> Result<lookup::LookupResult, String> {
    let (flag, _guard) = begin_job(&app)?;
    let src = lookup_source.unwrap_or_else(|| load_config().lookup_source);
    Ok(lookup::run(&app, flag, codes, &src).await)
}

/// 把查到的演员按本地译名库解析成目标名。查演员之后、以及译名库变动之后都会调它
#[tauri::command]
pub fn rename_resolve_batch(items: Vec<ResolveInput>) -> Vec<ResolvedCode> {
    let db = actor_db::load(&data_dir());
    items.iter().map(|i| resolve_code(i, &db)).collect()
}

#[tauri::command]
pub fn rename_actor_db_get() -> actor_db::ActorDbView {
    let root = data_dir();
    actor_db::view(&actor_db::load(&root), &root)
}

#[tauri::command]
pub fn rename_actor_db_save_entry(ja: String, zh: String) -> Result<actor_db::ActorDbView, String> {
    let root = data_dir();
    let mut db = actor_db::load(&root);
    actor_db::save_entry(&mut db, &ja, &zh)?;
    actor_db::save(&db, &root)?;
    Ok(actor_db::view(&db, &root))
}

#[tauri::command]
pub fn rename_actor_db_delete_entry(ja: String) -> Result<actor_db::ActorDbView, String> {
    let root = data_dir();
    let mut db = actor_db::load(&root);
    actor_db::delete_entry(&mut db, &ja);
    actor_db::save(&db, &root)?;
    Ok(actor_db::view(&db, &root))
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub ok: bool,
    pub counts: Option<ImportCounts>,
    pub view: Option<actor_db::ActorDbView>,
    pub reason: String,
}

/// 导入外部 JSON。导入译名表时若同目录有 `actor_conflicts.json`，一并导入（「一键导入」）。
/// 本地已有的条目优先，不被覆盖
fn import_from_file(path: &str, conflicts_only: bool) -> ImportResult {
    let root = data_dir();
    let mut db = actor_db::load(&root);
    let mut total = ImportCounts::default();
    let mut absorb = |c: ImportCounts| {
        total.added += c.added;
        total.kept += c.kept;
        total.invalid += c.invalid;
        total.conflicts_added += c.conflicts_added;
        total.conflicts_kept += c.conflicts_kept;
    };

    // 用户选的文件：读不了 / 不是 JSON 对象要报错
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return ImportResult {
                ok: false,
                reason: format!("读取失败：{}", e),
                ..Default::default()
            }
        }
    };
    match actor_db::import_text(&mut db, &text, conflicts_only) {
        Ok(c) => absorb(c),
        Err(reason) => {
            return ImportResult {
                ok: false,
                reason,
                ..Default::default()
            }
        }
    }

    // 顺带导入同目录的冲突清单；它缺失或有问题不算失败
    if !conflicts_only {
        if let Some(sibling) = Path::new(path).parent().map(|d| d.join("actor_conflicts.json")) {
            if let Ok(text) = fs::read_to_string(&sibling) {
                if let Ok(c) = actor_db::import_text(&mut db, &text, true) {
                    absorb(c);
                }
            }
        }
    }
    if let Err(reason) = actor_db::save(&db, &root) {
        return ImportResult {
            ok: false,
            reason,
            ..Default::default()
        };
    }
    ImportResult {
        ok: true,
        counts: Some(total),
        view: Some(actor_db::view(&db, &root)),
        reason: String::new(),
    }
}

#[tauri::command]
pub async fn rename_actor_db_import_file(path: String) -> ImportResult {
    tauri::async_runtime::spawn_blocking(move || import_from_file(&path, false))
        .await
        .unwrap_or_else(|e| ImportResult {
            ok: false,
            reason: format!("导入失败：{}", e),
            ..Default::default()
        })
}

#[tauri::command]
pub async fn rename_actor_db_import_conflicts(path: String) -> ImportResult {
    tauri::async_runtime::spawn_blocking(move || import_from_file(&path, true))
        .await
        .unwrap_or_else(|e| ImportResult {
            ok: false,
            reason: format!("导入失败：{}", e),
            ..Default::default()
        })
}

/// 选一个 JSON 文件（原生对话框不阻塞界面）
#[tauri::command]
pub async fn rename_pick_json_file(dir: Option<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dlg = rfd::FileDialog::new().add_filter("JSON 文件", &["json"]);
        if let Some(d) = dir {
            if !d.trim().is_empty() {
                dlg = dlg.set_directory(d);
            }
        }
        dlg.set_title("选择要导入的 JSON 文件")
            .pick_file()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten()
}

/// 打开 `%APPDATA%\videodl-tauri\rename\`
#[tauri::command]
pub fn rename_open_data_dir() -> crate::system::OpResult {
    let dir = data_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        return crate::system::OpResult {
            ok: false,
            reason: format!("创建目录失败：{}", e),
        };
    }
    crate::system::shell_open(&dir.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "filmbox_rename_{}_{}_{}",
            std::process::id(),
            tag,
            nanos
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, body: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }

    fn mkdir(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn item<'a>(items: &'a [RenameItem], old_name: &str) -> &'a RenameItem {
        items
            .iter()
            .find(|i| i.old_name == old_name)
            .unwrap_or_else(|| panic!("missing item: {}", old_name))
    }

    fn has(items: &[RenameItem], old_name: &str) -> bool {
        items.iter().any(|i| i.old_name == old_name)
    }

    fn names_of(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = list_dir(dir).unwrap().into_iter().map(|e| e.name).collect();
        v.sort();
        v
    }

    fn exec(root: &Path, items: Vec<(&RenameItem, &str)>) -> ExecResult {
        let req = ExecRequest {
            items: items
                .into_iter()
                .map(|(it, new_name)| ExecItem {
                    id: it.id.clone(),
                    old_path: it.old_path.clone(),
                    new_name: new_name.to_string(),
                })
                .collect(),
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        execute(&req, &AtomicBool::new(false), None, |_, _, _| {})
    }

    // ------------------------------------------------------------ 扫描

    #[test]
    fn scan_classifies_fc2_and_jav_items() {
        let root = tmp("scan");
        put(&root, "FC2-PPV-3964877.mp4", "a");
        put(&root, "FC2-3964877-极品.mp4", "b");
        put(&root, "hhd800.com@FC2-PPV-2681255_1.mp4", "c");
        let fc2_dir = mkdir(&root, "FC2PPV4785976-顶");
        put(&fc2_dir, "FC2PPV4785976-顶.mp4", "d");

        let miaa = mkdir(&root, "MIAA-598-日泉舞香");
        put(&miaa, "MIAA-598-C.mp4", "e");
        let hkbisi = mkdir(&root, "hkbisi.com@EBWH-365-柏木文香");
        put(&hkbisi, "anything.mp4", "f");
        let ipzz = mkdir(&root, "ipzz-964-ひなの花音");
        put(&ipzz, "4k2.me@ipzz-964.mp4", "g");
        let ure = mkdir(&root, "URE-055-C");
        put(&ure, "URE-055.mp4", "h");
        let abf = mkdir(&root, "ABF-017");
        put(&abf, "ABF-017-UC.mp4", "i");
        let multi = mkdir(&root, "SSIS-001");
        put(&multi, "SSIS-001-A.mp4", "j");
        put(&multi, "SSIS-001-B.mp4", "k");

        put(&root, "@MIDV-186-U.mp4", "l");
        put(&root, "489155.com@ABF-017-UC.mp4", "m");
        put(&root, "我的珍藏 ABC-123.mp4", "n");
        put(&root, "notes.txt", "o");
        let deep = mkdir(&root, "sub");
        put(&deep, "XYZ-789-C.mp4", "p");
        put(&deep, "FC2PPV-111.mp4", "q");

        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        assert!(res.ok, "{}", res.error);
        assert_eq!(res.invalid.len(), 0);
        let items = &res.items;

        // FC2：文件、已合规、带垃圾前缀与后缀、文件夹及其内部视频
        let it = item(items, "FC2-PPV-3964877.mp4");
        assert_eq!((it.kind.as_str(), it.status.as_str(), it.new_name.as_str()), ("fc2", "ready", "FC2-3964877.mp4"));
        assert!(it.checked);
        assert_eq!(it.code, "FC2-3964877");
        assert_eq!(item(items, "FC2-3964877-极品.mp4").status, "ok");
        // 已合规：不用改名的文件与文件夹
        let mut ok_names: Vec<&str> = items
            .iter()
            .filter(|i| i.status == "ok")
            .map(|i| i.old_name.as_str())
            .collect();
        ok_names.sort();
        assert_eq!(
            ok_names,
            vec!["ABF-017", "FC2-3964877-极品.mp4", "MIAA-598-日泉舞香", "SSIS-001"]
        );
        assert_eq!(res.ok_total, ok_names.len());
        assert_eq!(item(items, "hhd800.com@FC2-PPV-2681255_1.mp4").new_name, "FC2-2681255-1.mp4");
        assert_eq!(item(items, "FC2PPV4785976-顶.mp4").new_name, "FC2-4785976-顶.mp4");
        assert_eq!(item(items, "FC2PPV-111.mp4").new_name, "FC2-111.mp4");
        let d = item(items, "FC2PPV4785976-顶");
        assert!(d.is_dir);
        assert_eq!(d.new_name, "FC2-4785976-顶");

        // JAV 文件夹模式：唯一视频同步改成文件夹标准名
        let d = item(items, "MIAA-598-日泉舞香");
        assert_eq!(d.status, "ok");
        assert_eq!(item(items, "MIAA-598-C.mp4").new_name, "MIAA-598-日泉舞香.mp4");
        let d = item(items, "hkbisi.com@EBWH-365-柏木文香");
        assert_eq!((d.status.as_str(), d.new_name.as_str()), ("ready", "EBWH-365-柏木文香"));
        assert!(!d.needs_actor);
        assert_eq!(d.cn_actors, vec!["柏木文香"]);
        assert_eq!(item(items, "anything.mp4").new_name, "EBWH-365-柏木文香.mp4");
        let d = item(items, "ipzz-964-ひなの花音");
        assert!(d.is_case_only);
        assert_eq!(d.new_name, "IPZZ-964-ひなの花音");

        // 仅含番号 + 标记：缺演员，默认不勾选
        let d = item(items, "URE-055-C");
        assert_eq!((d.status.as_str(), d.new_name.as_str(), d.checked), ("need_actor", "URE-055", false));
        assert!(d.needs_actor);
        assert_eq!(item(items, "URE-055.mp4").status, "need_actor");

        // 文件夹名只有番号：文件夹已合规，视频照常规范化
        assert_eq!(item(items, "ABF-017").status, "ok");
        let v = item(items, "ABF-017-UC.mp4");
        assert_eq!((v.status.as_str(), v.new_name.as_str(), v.checked), ("ready", "ABF-017.mp4", true));
        assert!(v.needs_actor);

        // 多视频文件夹：视频 warning、不勾选、保持原名交人工；文件夹名本身已合规
        for name in ["SSIS-001-A.mp4", "SSIS-001-B.mp4"] {
            let it = item(items, name);
            assert_eq!(it.status, "warning", "{}", name);
            assert!(!it.checked);
            assert_eq!(it.warn_kind, "multi_video");
            assert_eq!(it.new_name, name);
        }
        assert_eq!(item(items, "SSIS-001").status, "ok");

        // 根层散落文件：去前缀、剥离标记
        assert_eq!(item(items, "@MIDV-186-U.mp4").new_name, "MIDV-186.mp4");
        assert_eq!(item(items, "489155.com@ABF-017-UC.mp4").new_name, "ABF-017.mp4");
        // 前缀含文字且不像垃圾：warning 不勾选
        let it = item(items, "我的珍藏 ABC-123.mp4");
        assert_eq!((it.status.as_str(), it.warn_kind.as_str(), it.checked), ("warning", "text_prefix", false));
        assert_eq!(it.new_name, "ABC-123.mp4");

        // 非视频、深层散落 JAV 不处理
        assert!(!has(items, "notes.txt"));
        assert!(!has(items, "XYZ-789-C.mp4"));
        assert_eq!(res.skipped_deep, 1);
        assert!(res.siblings.iter().any(|s| s.names.contains(&"fc2-3964877-极品.mp4".to_string())));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_keeps_siblings_where_actors_are_missing() {
        let root = tmp("siblings");
        // 根层两个散落视频都已合规；前者不带演员，在线查到后会拟成后者的名字
        put(&root, "MIAA-598.mp4", "v");
        put(&root, "MIAA-598-素人.mp4", "exists");
        let done = mkdir(&root, "SSIS-001-日泉舞香");
        put(&done, "SSIS-001-日泉舞香.mp4", "w");

        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        assert!(res.items.iter().all(|i| i.status == "ok"));
        assert!(item(&res.items, "MIAA-598.mp4").needs_actor);
        assert!(!item(&res.items, "MIAA-598-素人.mp4").needs_actor);
        // 缺演员的条目所在的目录要带回现有文件清单：前端查到演员后才能当场比出重名
        let root_key = dir_key(&root);
        let names = res
            .siblings
            .iter()
            .find(|s| s.dir == root_key)
            .map(|s| &s.names)
            .unwrap();
        assert!(names.contains(&"miaa-598-素人.mp4".to_string()));
        // 不缺演员、已全部合规的目录不用带
        assert!(!res.siblings.iter().any(|s| s.dir == dir_key(&done)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dotted_fc2_folders_are_recognized_and_never_parsed_as_jav() {
        let root = tmp("fc2_dotted_dir");
        // 文件夹名没有扩展名：`hhd800.com@` 里的点不是扩展名边界
        let ppv = mkdir(&root, "hhd800.com@FC2-PPV-2681255");
        put(&ppv, "hhd800.com@FC2-PPV-2681255.mp4", "v");
        let short = mkdir(&root, "hhd800.com@fc2767346");
        put(&short, "hhd800.com@fc2767346.mp4", "w");

        // 自动模式：FC2 规则优先，不能落进 JAV 解析被当成 PPV-268125 / FC-276734
        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        let items = &res.items;
        for (old, new, code) in [
            ("hhd800.com@FC2-PPV-2681255", "FC2-2681255", "FC2-2681255"),
            ("hhd800.com@FC2-PPV-2681255.mp4", "FC2-2681255.mp4", "FC2-2681255"),
            ("hhd800.com@fc2767346", "FC2-2767346", "FC2-2767346"),
            ("hhd800.com@fc2767346.mp4", "FC2-2767346.mp4", "FC2-2767346"),
        ] {
            let it = item(items, old);
            assert_eq!((it.kind.as_str(), it.status.as_str(), it.code.as_str()), ("fc2", "ready", code), "{}", old);
            assert_eq!(it.new_name, new, "{}", old);
            assert!(it.checked, "{}", old);
        }
        assert_eq!(items.len(), 4, "不应产生 JAV 条目");
        let out = exec(&root, items.iter().map(|it| (it, it.new_name.as_str())).collect());
        assert_eq!((out.success, out.failed, out.skipped), (4, 0, 0), "{}", out.error);
        assert_eq!(names_of(&root), vec!["FC2-2681255", "FC2-2767346"]);
        assert_eq!(names_of(&root.join("FC2-2681255")), vec!["FC2-2681255.mp4"]);
        assert!(out.residue.is_empty(), "{:?}", out.residue);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn jav_mode_leaves_dotted_fc2_folders_alone() {
        let root = tmp("fc2_dotted_jav");
        let dir = mkdir(&root, "hhd800.com@FC2-PPV-2681255");
        put(&dir, "hhd800.com@FC2-PPV-2681255.mp4", "v");
        // 仅 JAV 模式没有 FC2 规则兜底：更不能让 JAV 规则接管 FC2 文件夹
        let cfg = RenameConfig {
            mode: "jav".to_string(),
            ..RenameConfig::default()
        };
        let res = scan(&[root.to_string_lossy().into_owned()], &cfg);
        let leftovers: Vec<(&str, &str)> = res
            .items
            .iter()
            .map(|i| (i.old_name.as_str(), i.new_name.as_str()))
            .collect();
        assert!(leftovers.is_empty(), "{:?}", leftovers);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn residue_check_reports_unrenamed_dotted_fc2_folders() {
        let root = tmp("fc2_dotted_residue");
        let dir = mkdir(&root, "hhd800.com@FC2-PPV-2681255");
        put(&dir, "hhd800.com@FC2-PPV-2681255.mp4", "v");
        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        // 只执行视频这一项（文件夹没勾选）：文件夹保持旧格式，执行后要报残留
        let video = item(&res.items, "hhd800.com@FC2-PPV-2681255.mp4");
        let out = exec(&root, vec![(video, "FC2-2681255.mp4")]);
        assert_eq!(out.success, 1);
        assert_eq!(out.residue_total, 1);
        assert!(out.residue[0].path.ends_with("hhd800.com@FC2-PPV-2681255"));
        assert_eq!(out.residue[0].reason, "仍带 FC2-PPV 旧前缀");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_flags_disk_and_batch_conflicts() {
        let root = tmp("conflict");
        put(&root, "FC2-1451594.mp4", "ok");
        put(&root, "FC2PPV-1451594.mp4", "dup-of-existing");
        put(&root, "hhd800.com@FC2-PPV-777.mp4", "x");
        put(&root, "FC2PPV-777.mp4", "y");

        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        let items = &res.items;
        let it = item(items, "FC2PPV-1451594.mp4");
        assert!(it.disk_conflict);
        assert_eq!((it.status.as_str(), it.checked), ("conflict", false));
        assert!(it.reason.contains("已存在"));
        for name in ["hhd800.com@FC2-PPV-777.mp4", "FC2PPV-777.mp4"] {
            let it = item(items, name);
            assert!(it.batch_dup && !it.disk_conflict, "{}", name);
            assert_eq!(it.status, "conflict");
            assert!(!it.checked);
        }
        assert!(item(items, "FC2-1451594.mp4").status == "ok");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_respects_mode_and_flat_options() {
        let root = tmp("modes");
        put(&root, "FC2-PPV-1.mp4", "a");
        put(&root, "fc2ppv_2.mp4", "b");
        let dir = mkdir(&root, "ABF-017-C");
        put(&dir, "ABF-017.mp4", "c");
        let deep = mkdir(&root, "sub");
        put(&deep, "FC2-PPV-3.mp4", "d");
        let paths = vec![root.to_string_lossy().into_owned()];

        // 仅 JAV：FC2 名字不当 JAV 处理
        let res = scan(&paths, &RenameConfig { mode: "jav".into(), ..Default::default() });
        assert!(!has(&res.items, "FC2-PPV-1.mp4"));
        assert!(!has(&res.items, "fc2ppv_2.mp4"));
        assert_eq!(item(&res.items, "ABF-017-C").status, "need_actor");

        // 仅 FC2：JAV 文件夹不动
        let res = scan(&paths, &RenameConfig { mode: "fc2".into(), ..Default::default() });
        assert!(!has(&res.items, "ABF-017-C"));
        assert_eq!(item(&res.items, "FC2-PPV-3.mp4").new_name, "FC2-3.mp4");

        // 只看直接内层
        let res = scan(&paths, &RenameConfig { recursive: false, ..Default::default() });
        assert!(!has(&res.items, "FC2-PPV-3.mp4"));
        assert!(has(&res.items, "FC2-PPV-1.mp4"));

        // 不改文件夹名时，文件夹不出现在预览里，视频照常处理
        let res = scan(&paths, &RenameConfig { mode: "jav".into(), rename_dirs: false, ..Default::default() });
        assert!(!has(&res.items, "ABF-017-C"));
        assert_eq!(item(&res.items, "ABF-017.mp4").new_name, "ABF-017.mp4");

        // 保留版本标记
        put(&root, "@MIDV-186-U.mp4", "e");
        let res = scan(&paths, &RenameConfig { strip_markers: false, ..Default::default() });
        assert_eq!(item(&res.items, "@MIDV-186-U.mp4").new_name, "MIDV-186-U.mp4");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_accepts_single_files_and_reports_invalid_paths() {
        let root = tmp("single");
        let f = put(&root, "hhd800.com@FC2-PPV-5.mp4", "a");
        let res = scan(
            &[f.to_string_lossy().into_owned(), root.join("nope.mp4").to_string_lossy().into_owned()],
            &RenameConfig::default(),
        );
        assert_eq!(res.invalid.len(), 1);
        assert_eq!(res.roots.len(), 1);
        assert_eq!(item(&res.items, "hhd800.com@FC2-PPV-5.mp4").new_name, "FC2-5.mp4");
        let _ = fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 执行

    #[test]
    fn execute_renames_files_before_deepest_folders() {
        let root = tmp("order");
        let outer = mkdir(&root, "hkbisi.com@ABF-017-x");
        let inner = mkdir(&outer, "FC2-PPV-9");
        put(&inner, "FC2-PPV-9.mp4", "v");
        let paths = vec![root.to_string_lossy().into_owned()];

        // 故意把顺序打乱：文件夹在前、内层文件夹最后
        let cfg = RenameConfig::default();
        let items = scan(&paths, &cfg).items;
        let plan = vec![
            (item(&items, "hkbisi.com@ABF-017-x"), "ABF-017-x"),
            (item(&items, "FC2-PPV-9"), "FC2-9"),
            (item(&items, "FC2-PPV-9.mp4"), "FC2-9.mp4"),
        ];
        let res = exec(&root, plan);
        assert_eq!((res.success, res.failed, res.skipped), (3, 0, 0), "{:?}", res.items);
        assert!(root.join("ABF-017-x").join("FC2-9").join("FC2-9.mp4").is_file());
        assert_eq!(names_of(&root), vec!["ABF-017-x".to_string()]);
        // 再扫一遍：全部合规
        let again = scan(&paths, &cfg);
        assert_eq!(again.ok_total, 3, "{:?}", again.items);
        assert!(again.items.iter().all(|i| i.status == "ok"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_case_only_rename_uses_two_steps_and_leaves_no_temp() {
        let root = tmp("case");
        put(&root, "ipzz-964.mp4", "v");
        let dir = mkdir(&root, "abc-123");
        put(&dir, "x.mp4", "v");
        let paths = vec![root.to_string_lossy().into_owned()];

        let items = scan(&paths, &RenameConfig::default()).items;
        let it = item(&items, "ipzz-964.mp4");
        assert!(it.is_case_only);
        let res = exec(&root, vec![(it, "IPZZ-964.mp4")]);
        assert_eq!(res.success, 1, "{:?}", res.items);
        assert_eq!(names_of(&root), vec!["IPZZ-964.mp4".to_string(), "abc-123".to_string()]);

        let res = exec(&root, vec![(item(&items, "abc-123"), "ABC-123")]);
        assert_eq!(res.success, 1, "{:?}", res.items);
        assert_eq!(names_of(&root), vec!["ABC-123".to_string(), "IPZZ-964.mp4".to_string()]);
        assert!(root.join("ABC-123").join("x.mp4").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    fn mk(base: &Path, name: &str, new_name: &str) -> ExecItem {
        ExecItem {
            id: name.to_string(),
            old_path: base.join(name).to_string_lossy().into_owned(),
            new_name: new_name.to_string(),
        }
    }

    #[test]
    fn execute_never_overwrites_an_existing_target() {
        let root = tmp("nooverwrite");
        put(&root, "a.mp4", "AAA");
        put(&root, "b.mp4", "BBB");
        mkdir(&root, "d");
        let req = ExecRequest {
            items: vec![mk(&root, "a.mp4", "b.mp4"), mk(&root, "a.mp4", "d")],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        let res = execute(&req, &AtomicBool::new(false), None, |_, _, _| {});
        assert_eq!((res.success, res.failed, res.skipped), (0, 0, 2), "{:?}", res.items);
        assert!(res.items.iter().all(|r| r.reason.contains("未覆盖")));
        assert_eq!(fs::read_to_string(root.join("b.mp4")).unwrap(), "BBB");
        assert_eq!(fs::read_to_string(root.join("a.mp4")).unwrap(), "AAA");
        assert!(root.join("d").is_dir());

        // 逐条复核之外的第二道保险：底层改名本身就不替换已有目标
        let err = rename_no_replace(&root.join("a.mp4"), &root.join("b.mp4")).unwrap_err();
        assert!(is_already_exists(&err), "{:?}", err);
        assert_eq!(fs::read_to_string(root.join("b.mp4")).unwrap(), "BBB");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_rejects_invalid_names_and_out_of_scope_paths() {
        let root = tmp("guard");
        let outside = tmp("guard_outside");
        put(&root, "a.mp4", "A");
        put(&outside, "z.mp4", "Z");
        let req = ExecRequest {
            items: vec![
                mk(&root, "a.mp4", "bad:name"),
                mk(&root, "a.mp4", "trailing."),
                mk(&root, "a.mp4", "CON.mp4"),
                mk(&root, "a.mp4", ".."),
                mk(&outside, "z.mp4", "zz.mp4"),
                mk(&root, "a.mp4", "same.mp4"),
            ],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        let res = execute(&req, &AtomicBool::new(false), None, |_, _, _| {});
        assert_eq!(res.failed, 4, "{:?}", res.items);
        assert_eq!(res.skipped, 1, "{:?}", res.items);
        assert_eq!(res.success, 1, "{:?}", res.items);
        assert!(outside.join("z.mp4").is_file());
        assert!(root.join("same.mp4").is_file());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn execute_stops_on_cancel_and_keeps_finished_results() {
        let root = tmp("cancel");
        let req = ExecRequest {
            items: vec![
                mk(&root, "FC2-PPV-1.mp4", "FC2-1.mp4"),
                mk(&root, "FC2-PPV-2.mp4", "FC2-2.mp4"),
                mk(&root, "FC2-PPV-3.mp4", "FC2-3.mp4"),
            ],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        for n in 1..=3 {
            put(&root, &format!("FC2-PPV-{}.mp4", n), "v");
        }

        // 处理完第 1 条后取消：第 1 条保持结果，其余不再处理
        let flag = AtomicBool::new(false);
        let res = execute(&req, &flag, None, |done, _, _| {
            if done == 1 {
                flag.store(true, Ordering::Relaxed);
            }
        });
        assert!(res.cancelled);
        assert_eq!((res.success, res.failed, res.skipped), (1, 0, 0));
        assert_eq!(res.items.iter().filter(|r| r.status == "cancelled").count(), 2);
        assert!(root.join("FC2-1.mp4").is_file());
        assert!(root.join("FC2-PPV-2.mp4").is_file());
        assert!(root.join("FC2-PPV-3.mp4").is_file());

        // 开始前就取消：一个都不动
        let res = execute(&req, &AtomicBool::new(true), None, |_, _, _| {});
        assert!(res.cancelled);
        assert!(res.items.iter().all(|r| r.status == "cancelled"));
        assert!(!root.join("FC2-2.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_reports_leftover_fc2_names() {
        let root = tmp("residue");
        put(&root, "FC2-PPV-1.mp4", "a");
        put(&root, "keep.mp4", "b");
        let req = ExecRequest {
            items: vec![ExecItem {
                id: "x".into(),
                old_path: root.join("keep.mp4").to_string_lossy().into_owned(),
                new_name: "kept.mp4".into(),
            }],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        let res = execute(&req, &AtomicBool::new(false), None, |_, _, _| {});
        assert_eq!(res.success, 1);
        assert_eq!(res.residue_total, 1);
        assert!(res.residue[0].path.ends_with("FC2-PPV-1.mp4"));
        assert_eq!(res.residue[0].reason, "仍带 FC2-PPV 旧前缀");
        // 仅 JAV 模式不查 FC2 残留
        let req2 = ExecRequest { cfg: RenameConfig { mode: "jav".into(), ..Default::default() }, ..req };
        let res2 = execute(&req2, &AtomicBool::new(false), None, |_, _, _| {});
        assert_eq!(res2.residue_total, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn log_is_written_only_when_something_was_renamed() {
        let root = tmp("log");
        put(&root, "FC2-PPV-1.mp4", "a");
        put(&root, "ok.mp4", "b");
        let log = root.join("logs").join(LOG_FILE);
        // 没有实际改名：不写日志
        let req = ExecRequest {
            items: vec![mk(&root, "ok.mp4", "ok.mp4")],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        let res = execute(&req, &AtomicBool::new(false), Some(&log), |_, _, _| {});
        assert_eq!(res.skipped, 1);
        assert!(!log.exists());
        assert_eq!(res.log_path, "");
        // 实际改名：追加一条记录
        let req = ExecRequest {
            items: vec![mk(&root, "FC2-PPV-1.mp4", "FC2-1.mp4")],
            roots: vec![root.to_string_lossy().into_owned()],
            cfg: RenameConfig::default(),
        };
        let res = execute(&req, &AtomicBool::new(false), Some(&log), |_, _, _| {});
        assert_eq!(res.success, 1);
        assert!(!res.log_path.is_empty());
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("成功 1 失败 0 跳过 0"));
        assert!(text.contains("FC2-PPV-1.mp4 -> "));
        let _ = fs::remove_dir_all(&root);
    }

    // ------------------------------------------------------------ 名称校验 / 解析 / 配置

    #[test]
    fn validate_new_name_rules() {
        for name in ["video.mp4", "FC2-123-极品", "ABF-017-凉森玲梦.mkv", "a..b", ".hidden"] {
            assert_eq!(validate_new_name(name), Ok(()), "case: {}", name);
        }
        for name in [
            "", " ", "a.mp4 ", " a.mp4", ".", "..", "a.mp4.", "CON", "con.txt", "NUL.mp4", "COM1", "LPT9.x",
            "a/b.mp4", "a\\b.mp4", "a:b.mp4", "a*b.mp4", "a?b.mp4", "a\"b.mp4", "a<b.mp4", "a>b.mp4", "a|b.mp4",
        ] {
            assert!(validate_new_name(name).is_err(), "case: {:?}", name);
        }
        assert!(validate_new_name(&"a".repeat(256)).is_err());
        assert_eq!(validate_new_name(&"a".repeat(255)), Ok(()));
    }

    #[test]
    fn resolve_code_follows_translation_rules() {
        let mut db = ActorDb::default();
        db.map.insert("楓カレン".into(), "楓花恋".into());
        db.map.insert("藤かんな".into(), "藤环奈".into());
        db.conflicts.insert("林ゆな".into(), vec!["林由奈".into(), "林优奈".into()]);

        let input = |code: &str, ja: &[&str]| ResolveInput {
            code: code.into(),
            release_date: " 2024-01-02 ".into(),
            ja_actors: ja.iter().map(|s| s.to_string()).collect(),
        };

        // 全部有译名：一次到位，中文转简体
        let r = resolve_code(&input("abf-017", &["楓カレン", "藤かんな"]), &db);
        assert_eq!(r.code, "ABF-017");
        assert_eq!(r.core, "ABF-017-枫花恋-藤环奈");
        assert_eq!(r.cn_actors, vec!["枫花恋", "藤环奈"]);
        assert_eq!((r.status.as_str(), r.checked), ("ready", true));
        assert_eq!(r.release_date, "2024-01-02");

        // 无署名演员：素人
        let r = resolve_code(&input("MIDV-186", &[]), &db);
        assert_eq!(r.core, "MIDV-186-素人");
        assert_eq!(r.status, "ready");

        // 未收录：暂填日文原名，待确认
        let r = resolve_code(&input("SSIS-001", &["未收录さん"]), &db);
        assert_eq!(r.core, "SSIS-001-未收录さん");
        assert_eq!(r.unknown_actors, vec!["未收录さん"]);
        assert_eq!((r.status.as_str(), r.checked), ("warning", false));

        // 冲突：不自动裁决
        let r = resolve_code(&input("XYZ-1", &["林ゆな", "藤かんな"]), &db);
        assert_eq!(r.core, "XYZ-1-林ゆな-藤环奈");
        assert_eq!(r.conflicts[0].candidates, vec!["林由奈", "林优奈"]);
        assert_eq!((r.status.as_str(), r.checked), ("conflict", false));
    }

    #[test]
    fn config_normalizes_and_roundtrips() {
        assert_eq!(RenameConfig::default().mode, "auto");
        assert_eq!(RenameConfig::default().lookup_source, "javdb_first");
        let bad = RenameConfig {
            mode: "weird".into(),
            lookup_source: "invalid_source".into(),
            last_dir: "  D:\\x  ".into(),
            ..Default::default()
        };
        let norm = bad.normalized();
        assert_eq!(norm.mode, "auto");
        assert_eq!(norm.lookup_source, "javdb_first");
        assert_eq!(norm.last_dir, "D:\\x");
        let valid = RenameConfig {
            lookup_source: "javbus_first".into(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(valid.lookup_source, "javbus_first");
        let json = serde_json::to_string(&valid).unwrap();
        assert!(json.contains("\"stripMarkers\":true"));
        assert!(json.contains("\"lookupSource\":\"javbus_first\""));
        // 缺字段的旧配置按默认值补齐
        let partial: RenameConfig = serde_json::from_str(r#"{"mode":"fc2"}"#).unwrap();
        assert_eq!(partial.mode, "fc2");
        assert_eq!(partial.lookup_source, "javdb_first");
        assert!(partial.recursive && partial.write_log && !partial.all_files);
    }

    #[test]
    fn single_jav_file_syncs_same_code_parent_folder() {
        let root = tmp("single_jav_sync");
        let file = put(&root, "ssis-362ch/SSIS-362-小宵虎南.mp4", "v");
        let dir = file.parent().unwrap().to_path_buf();
        let cfg = RenameConfig {
            rename_dirs: true,
            strip_markers: true,
            ..Default::default()
        };

        let s = scan(&[file.to_string_lossy().into_owned()], &cfg);
        assert!(s.ok);
        let vi = item(&s.items, "SSIS-362-小宵虎南.mp4");
        assert_eq!(vi.status, "ok");
        let di = item(&s.items, "ssis-362ch");
        assert!(di.is_dir);
        assert_eq!(di.new_name, "SSIS-362-小宵虎南");
        assert_eq!(di.status, "ready");
        assert!(di.checked);
        assert!(s.roots.iter().any(|r| same_path(Path::new(r), &dir)));

        let exec_res = execute(
            &ExecRequest {
                items: vec![ExecItem {
                    id: di.id.clone(),
                    old_path: di.old_path.clone(),
                    new_name: di.new_name.clone(),
                }],
                roots: s.roots,
                cfg,
            },
            &AtomicBool::new(false),
            None,
            |_, _, _| {},
        );
        assert_eq!(exec_res.success, 1);
        assert!(!dir.exists());
        assert!(root.join("SSIS-362-小宵虎南").join("SSIS-362-小宵虎南.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_jav_file_never_renames_non_code_parent_folder() {
        let root = tmp("single_jav_nocode");
        let file = put(&root, "有码/SSIS-362-小宵虎南.mp4", "v");
        let cfg = RenameConfig {
            rename_dirs: true,
            strip_markers: true,
            ..Default::default()
        };

        let s = scan(&[file.to_string_lossy().into_owned()], &cfg);
        assert!(s.ok);
        assert!(!has(&s.items, "有码"));
        assert_eq!(s.items.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_jav_file_respects_rename_dirs_off() {
        let root = tmp("single_jav_off");
        let file = put(&root, "ssis-362ch/ssis-362ch.mp4", "v");
        let cfg = RenameConfig {
            rename_dirs: false,
            strip_markers: true,
            ..Default::default()
        };

        let s = scan(&[file.to_string_lossy().into_owned()], &cfg);
        assert!(s.ok);
        assert!(!has(&s.items, "ssis-362ch"));
        assert_eq!(s.items.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn selecting_single_jav_folder_syncs_folder_and_keeps_video_actor() {
        let root = tmp("root_jav_dir");
        let file = put(&root, "ssis-362ch/SSIS-362-小宵虎南.mp4", "v");
        let dir = file.parent().unwrap().to_path_buf();
        let cfg = RenameConfig {
            rename_dirs: true,
            strip_markers: true,
            ..Default::default()
        };

        let s = scan(&[dir.to_string_lossy().into_owned()], &cfg);
        assert!(s.ok);
        let di = item(&s.items, "ssis-362ch");
        assert!(di.is_dir);
        assert_eq!(di.new_name, "SSIS-362-小宵虎南");
        assert_eq!(di.status, "ready");
        assert!(di.checked);
        let vi = item(&s.items, "SSIS-362-小宵虎南.mp4");
        assert_eq!(vi.new_name, "SSIS-362-小宵虎南.mp4");
        assert_eq!(vi.status, "ok");

        let exec_res = execute(
            &ExecRequest {
                items: vec![ExecItem {
                    id: di.id.clone(),
                    old_path: di.old_path.clone(),
                    new_name: di.new_name.clone(),
                }],
                roots: s.roots,
                cfg,
            },
            &AtomicBool::new(false),
            None,
            |_, _, _| {},
        );
        assert_eq!(exec_res.success, 1);
        assert!(root.join("SSIS-362-小宵虎南").join("SSIS-362-小宵虎南.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_fc2_file_syncs_same_code_parent_folder_and_checks_residue() {
        let root = tmp("single_fc2_sync");
        let file = put(
            &root,
            "hhd800.com@FC2-PPV-2681255/hhd800.com@FC2-PPV-2681255.mp4",
            "v",
        );
        let dir = file.parent().unwrap().to_path_buf();
        let cfg = RenameConfig {
            rename_dirs: true,
            ..Default::default()
        };

        let s = scan(&[file.to_string_lossy().into_owned()], &cfg);
        assert!(s.ok);
        let fi = item(&s.items, "hhd800.com@FC2-PPV-2681255.mp4");
        let di = item(&s.items, "hhd800.com@FC2-PPV-2681255");
        assert_eq!(fi.new_name, "FC2-2681255.mp4");
        assert_eq!(di.new_name, "FC2-2681255");
        assert!(s.roots.iter().any(|r| same_path(Path::new(r), &dir)));

        let exec_res = execute(
            &ExecRequest {
                items: vec![
                    ExecItem {
                        id: fi.id.clone(),
                        old_path: fi.old_path.clone(),
                        new_name: fi.new_name.clone(),
                    },
                    ExecItem {
                        id: di.id.clone(),
                        old_path: di.old_path.clone(),
                        new_name: di.new_name.clone(),
                    },
                ],
                roots: s.roots,
                cfg,
            },
            &AtomicBool::new(false),
            None,
            |_, _, _| {},
        );
        assert_eq!(exec_res.success, 2);
        assert_eq!(exec_res.residue_total, 0);
        assert!(root.join("FC2-2681255").join("FC2-2681255.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_strips_ltx_98t_and_watermark_markers_for_loose_jav_files() {
        let root = tmp("jav_ltx_wm");
        put(&root, "SONE-492-LTX-98T.mp4", "a");
        put(&root, "SSIS-469_60fps-LTX_无水印.mp4", "b");

        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        assert!(res.ok, "{}", res.error);

        for (old, new, code) in [
            ("SONE-492-LTX-98T.mp4", "SONE-492.mp4", "SONE-492"),
            ("SSIS-469_60fps-LTX_无水印.mp4", "SSIS-469.mp4", "SSIS-469"),
        ] {
            let it = item(&res.items, old);
            assert_eq!(it.code, code, "{}", old);
            assert_eq!(it.new_name, new, "{}", old);
            assert!(it.needs_actor, "{}", old);
            assert!(it.cn_actors.is_empty(), "{}", old);
            assert_eq!(it.status, "ready", "{}", old);
            assert!(it.checked, "{}", old);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_shows_hyphenated_nyap2p_files_and_strips_v_marker() {
        let root = tmp("jav_nyap2p_hyphen");
        let f1 = put(&root, "START-560v-uncensored-nyap2p.com.mp4", "a");
        let f2 = put(&root, "TEK-099-uncensored-nyap2p.com.mp4", "b");

        let res = scan(
            &[
                f1.to_string_lossy().into_owned(),
                f2.to_string_lossy().into_owned(),
            ],
            &RenameConfig::default(),
        );
        assert!(res.ok, "{}", res.error);
        assert_eq!(res.items.len(), 2);

        for (old, new, code) in [
            ("START-560v-uncensored-nyap2p.com.mp4", "START-560.mp4", "START-560"),
            ("TEK-099-uncensored-nyap2p.com.mp4", "TEK-099.mp4", "TEK-099"),
        ] {
            let it = item(&res.items, old);
            assert_eq!(it.code, code, "{}", old);
            assert_eq!(it.new_name, new, "{}", old);
            assert!(it.needs_actor, "{}", old);
            assert_eq!(it.status, "ready", "{}", old);
            assert!(it.checked, "{}", old);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_normalizes_dmm_zero_padded_codes_and_4k60fps_suffix() {
        let root = tmp("jav_dmm_4k60fps");
        let f1 = put(&root, "mida00459_4K60fps.mp4", "a");
        let f2 = put(&root, "mimk00267_4K60fps.mp4", "b");

        let res = scan(
            &[
                f1.to_string_lossy().into_owned(),
                f2.to_string_lossy().into_owned(),
            ],
            &RenameConfig::default(),
        );
        assert!(res.ok, "{}", res.error);
        assert_eq!(res.items.len(), 2);

        for (old, new, code) in [
            ("mida00459_4K60fps.mp4", "MIDA-459.mp4", "MIDA-459"),
            ("mimk00267_4K60fps.mp4", "MIMK-267.mp4", "MIMK-267"),
        ] {
            let it = item(&res.items, old);
            assert_eq!(it.code, code, "{}", old);
            assert_eq!(it.new_name, new, "{}", old);
            assert!(it.needs_actor, "{}", old);
            assert_eq!(it.status, "ready", "{}", old);
            assert!(it.checked, "{}", old);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fc2_scan_sets_needs_actor_and_suffix() {
        let root = tmp("fc2_needs_actor");
        put(&root, "FC2-PPV-3174072.mp4", "a");
        put(&root, "FC2-3964877-极品.mp4", "b");
        put(&root, "FC2-2681255-1.mp4", "c");
        put(&root, "FC2-3174072-らんちゃん.mp4", "d");
        put(&root, "FC2-3174072-兰酱-极品.mp4", "e");

        let res = scan(&[root.to_string_lossy().into_owned()], &RenameConfig::default());
        assert!(res.ok, "{}", res.error);

        let a = item(&res.items, "FC2-PPV-3174072.mp4");
        assert!(a.needs_actor);
        assert_eq!(a.suffix, "");
        assert_eq!(a.status, "ready");

        let b = item(&res.items, "FC2-3964877-极品.mp4");
        assert!(b.needs_actor);
        assert_eq!(b.suffix, "-极品");
        assert_eq!(b.status, "ok");

        let c = item(&res.items, "FC2-2681255-1.mp4");
        assert!(c.needs_actor);
        assert_eq!(c.suffix, "-1");
        assert_eq!(c.status, "ok");

        let d = item(&res.items, "FC2-3174072-らんちゃん.mp4");
        assert!(!d.needs_actor);
        assert_eq!(d.suffix, "");
        assert_eq!(d.cn_actors, vec!["らんちゃん"]);

        let e = item(&res.items, "FC2-3174072-兰酱-极品.mp4");
        assert!(!e.needs_actor);
        assert_eq!(e.suffix, "");
        assert_eq!(e.cn_actors, vec!["兰酱"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_code_handles_fc2_without_actor_and_with_actor() {
        let mut db = ActorDb::default();

        // FC2 无演员：保持原番号，不追加 -素人
        let empty = resolve_code(
            &ResolveInput {
                code: "FC2-3174072".to_string(),
                release_date: "2023-01-26".to_string(),
                ja_actors: vec![],
            },
            &db,
        );
        assert_eq!(empty.core, "FC2-3174072");
        assert_eq!(empty.status, "ready");
        assert!(empty.checked);
        assert!(empty.reason.contains("JavDB 未标注演员"), "{}", empty.reason);

        // FC2 未收录演员：warning，暂填日文原名
        let unmapped = resolve_code(
            &ResolveInput {
                code: "FC2-3174072".to_string(),
                release_date: "2023-01-26".to_string(),
                ja_actors: vec!["らんちゃん".to_string()],
            },
            &db,
        );
        assert_eq!(unmapped.core, "FC2-3174072-らんちゃん");
        assert_eq!(unmapped.status, "warning");
        assert!(!unmapped.checked);
        assert_eq!(unmapped.unknown_actors, vec!["らんちゃん"]);

        // 收录后：ready，使用中文译名
        db.map.insert("らんちゃん".to_string(), "兰酱".to_string());
        let mapped = resolve_code(
            &ResolveInput {
                code: "FC2-3174072".to_string(),
                release_date: "2023-01-26".to_string(),
                ja_actors: vec!["らんちゃん".to_string()],
            },
            &db,
        );
        assert_eq!(mapped.core, "FC2-3174072-兰酱");
        assert_eq!(mapped.status, "ready");
        assert!(mapped.checked);
        assert_eq!(mapped.cn_actors, vec!["兰酱"]);
    }

    #[test]
    fn scan_strips_dot_separated_restored_and_marker_suffixes() {
        let root = tmp("jav_dot_markers");
        let files = [
            "avfan08.com@FNS-257.restored.mp4",
            "avfan07.com@NPJS-268_restored.mp4",
            "avfan08.com@SSIS-123.cc.mp4",
            "avfan08.com@MIDA-459.4K60fps.mp4",
        ];
        let paths: Vec<String> = files
            .iter()
            .map(|name| put(&root, name, "v").to_string_lossy().into_owned())
            .collect();

        let res = scan(&paths, &RenameConfig::default());
        assert!(res.ok, "{}", res.error);
        assert_eq!(res.items.len(), 4);

        for (old, new, code) in [
            ("avfan08.com@FNS-257.restored.mp4", "FNS-257.mp4", "FNS-257"),
            ("avfan07.com@NPJS-268_restored.mp4", "NPJS-268.mp4", "NPJS-268"),
            ("avfan08.com@SSIS-123.cc.mp4", "SSIS-123.mp4", "SSIS-123"),
            ("avfan08.com@MIDA-459.4K60fps.mp4", "MIDA-459.mp4", "MIDA-459"),
        ] {
            let it = item(&res.items, old);
            assert_eq!(it.code, code, "{}", old);
            assert_eq!(it.new_name, new, "{}", old);
            assert!(it.needs_actor, "{}", old);
            assert_eq!(it.status, "ready", "{}", old);
            assert!(it.checked, "{}", old);
        }
        let _ = fs::remove_dir_all(&root);
    }
}
