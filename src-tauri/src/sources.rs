use crate::config::{load_config, push_recent, source_cookie, SourceConfig};
use crate::http::{detect_system_proxy, HttpClient, ProxyInfo};
use crate::ltxlib_crypto::{claim_ltx_resources, link_cache_key, LtxClaimError, LtxClaimReq};
use crate::parse::{
    cf_challenge, extract_fc2_digits, is_javdb_login_page, is_verify_response, link_key,
    ltx_resource_stubs, ltx_row, ltx_stub_to_resource, missav_urls_for_code, norm_code,
    normalize_fc2_code, parse_cilisousuo_detail, parse_cilisousuo_list, parse_html_title,
    parse_javbus_magnets, parse_javbus_movie, parse_javbus_search, parse_javdb_magnets,
    parse_javdb_search, parse_ltx_movie, sort_by_mode, CiliListItem, LtxResource, ResultRow,
};
use rand::Rng;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, Semaphore};

const AUTH_REASON: &str = "Cookie 已失效，请到「来源」页签重新粘贴";
/// 保留最近多少次搜索的会话（「加载更多」要靠会话里的翻页状态，不能搜完就删）
const MAX_SESSIONS: usize = 10;

#[derive(Debug, Clone, Serialize)]
pub struct SearchProxyPayload {
    #[serde(rename = "searchId")]
    pub search_id: String,
    pub info: ProxyInfo,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SourceStatePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loading: Option<bool>,
    #[serde(rename = "loadError", skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchStatePayload {
    #[serde(rename = "searchId")]
    pub search_id: String,
    pub code: String,
    #[serde(rename = "sourceId")]
    pub source_id: String,
    pub state: SourceStatePatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchRowsPayload {
    #[serde(rename = "searchId")]
    pub search_id: String,
    pub code: String,
    #[serde(rename = "sourceId")]
    pub source_id: String,
    pub rows: Vec<ResultRow>,
}

pub struct CiliPager {
    pub app: AppHandle,
    pub search_id: String,
    pub code: String,
    pub base: String,
    pub limit: usize,
    pub batch: bool,
    pub http: HttpClient,
    pub picked: Vec<CiliListItem>,
    pub cursor: usize,
    pub rows: Vec<ResultRow>,
    pub seen: HashSet<String>,
    /// 上一次按任务广播 search-rows 的时刻，同一批里的任务共用
    last_emit: Arc<Mutex<Instant>>,
}

/// 详情页逐条完成时广播 search-rows 的最小间隔：每条完成都广播会触发一次整表重渲染，
/// 几条并发完成时界面连续重绘；不足间隔的更新会随这一批结束时的整体广播一起发出
const ROWS_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(250);

fn rand_range_ms(low: u64, high: u64) -> u64 {
    rand::thread_rng().gen_range(low..=high)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_source(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    mode: &str,
    src: &SourceConfig,
    is_batch: bool,
    via_proxy: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let urls: Vec<String> = src
        .urls
        .iter()
        .map(|u| u.trim_end_matches('/').to_string())
        .collect();
    match src.id.as_str() {
        "cilisousuo" => {
            run_cilisousuo(
                app, search_id, code, mode, &urls, src.limit, &src.sort, is_batch, http, session,
                t0,
            )
            .await;
        }
        "javbus" => {
            run_javbus(
                app, search_id, code, &urls, src.limit, &src.sort, via_proxy, http, session, t0,
            )
            .await;
        }
        "ltxlib" => {
            run_ltxlib(
                app, search_id, code, &urls, src.limit, &src.sort, via_proxy, http, session, t0,
            )
            .await;
        }
        "javdb" => {
            run_javdb(
                app, search_id, code, &urls, src.limit, &src.sort, via_proxy, http, session, t0,
            )
            .await;
        }
        "missav" => {
            run_missav(app, search_id, code, &urls, via_proxy, http, session, t0).await;
        }
        _ => {}
    }
}

impl CiliPager {
    fn remaining(&self) -> usize {
        self.picked.len().saturating_sub(self.cursor)
    }

    fn emit_rows(&self) {
        if self.http.is_cancelled() {
            return;
        }
        let _ = self.app.emit(
            "search-rows",
            SearchRowsPayload {
                search_id: self.search_id.clone(),
                code: self.code.clone(),
                source_id: "cilisousuo".to_string(),
                rows: self.rows.clone(),
            },
        );
    }

    pub async fn load_batch(&mut self) -> (usize, bool, usize) {
        let target = self.rows.len() + self.limit;
        let conc = if self.batch { 2 } else { 3 };
        let referer = format!("{}/search?q={}", self.base, urlencoding::encode(&self.code));

        while !self.http.is_cancelled() && self.rows.len() < target && self.cursor < self.picked.len() {
            let mut batch_indices = Vec::new();
            let mut batch_items = Vec::new();
            while self.rows.len() < target && self.cursor < self.picked.len() {
                let idx_in_picked = self.cursor;
                let it = self.picked[self.cursor].clone();
                self.cursor += 1;
                let mut tags = it.tags.clone();
                if !it.exact {
                    tags.push("相近".to_string());
                }
                let row_pos = self.rows.len();
                self.rows.push(ResultRow {
                    key: format!("c{}", idx_in_picked),
                    name: it.name.clone(),
                    sub: it.sub.clone(),
                    link: String::new(),
                    state: "pending".to_string(),
                    tags,
                    size_text: it.size_text.clone(),
                    size: it.size,
                    date: String::new(),
                    reason: String::new(),
                });
                batch_indices.push(row_pos);
                batch_items.push((row_pos, it));
            }
            self.emit_rows();

            let sem = Arc::new(Semaphore::new(conc));
            let shared_rows = Arc::new(Mutex::new(self.rows.clone()));
            let last_emit = self.last_emit.clone();
            let mut handles = Vec::new();

            for (item_idx, (row_pos, it)) in batch_items.into_iter().enumerate() {
                let sem = sem.clone();
                let http = self.http.clone();
                let base = self.base.clone();
                let referer = referer.clone();
                let shared_rows = shared_rows.clone();
                let last_emit = last_emit.clone();
                let app = self.app.clone();
                let search_id = self.search_id.clone();
                let code = self.code.clone();

                handles.push(tokio::spawn(async move {
                    let _permit = sem.acquire().await;
                    if http.is_cancelled() {
                        return;
                    }
                    if item_idx > 0 {
                        let stagger_ms = ((item_idx % conc) as u64) * 150;
                        if stagger_ms > 0 && !http.sleep_cancellable(stagger_ms).await {
                            return;
                        }
                    }
                    let detail_url = abs_url(&base, &it.detail_path);
                    let res = http
                        .get_with_retry(&detail_url, None, &[("Referer", &referer)], 18000, 2)
                        .await;
                    let mut guard = shared_rows.lock().await;
                    if let Some(row) = guard.get_mut(row_pos) {
                        match res {
                            Ok(r) if cf_challenge(&r) => {
                                row.state = "failed".to_string();
                                row.reason = "详情页触发 Cloudflare 验证，请稍后再试".to_string();
                            }
                            Ok(r) if r.status == 200 => {
                                let d = parse_cilisousuo_detail(&r.text());
                                if d.magnet.is_empty() {
                                    row.state = "failed".to_string();
                                    row.reason =
                                        "详情页里没有找到磁力链接（站点结构可能变了）".to_string();
                                } else {
                                    row.link = d.magnet;
                                    row.state = "ready".to_string();
                                    if !d.date.is_empty() {
                                        row.date = d.date;
                                    }
                                    if !d.size_text.is_empty() && row.size_text.is_empty() {
                                        row.size_text = d.size_text;
                                    }
                                    if d.size > 0 && row.size == 0 {
                                        row.size = d.size;
                                    }
                                }
                            }
                            Ok(r) => {
                                row.state = "failed".to_string();
                                row.reason = format!("站点返回 HTTP {}", r.status);
                            }
                            Err(e) => {
                                row.state = "failed".to_string();
                                row.reason = if e.code == "ABORTED" {
                                    String::new()
                                } else {
                                    e.reason
                                };
                            }
                        }
                    }
                    // 节流：距上一次广播不足 ROWS_EMIT_MIN_INTERVAL 就先不发，
                    // 这一批结束时会整体广播一次，更新不会丢
                    let due = {
                        let mut last = last_emit.lock().await;
                        if last.elapsed() >= ROWS_EMIT_MIN_INTERVAL {
                            *last = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if due && !http.is_cancelled() {
                        let _ = app.emit(
                            "search-rows",
                            SearchRowsPayload {
                                search_id,
                                code,
                                source_id: "cilisousuo".to_string(),
                                rows: guard.clone(),
                            },
                        );
                    }
                }));
            }

            for h in handles {
                let _ = h.await;
            }
            self.rows = shared_rows.lock().await.clone();

            // 去重：按 btih 特征码只保留第一条
            let mut to_remove = Vec::new();
            for &pos in &batch_indices {
                if let Some(row) = self.rows.get(pos) {
                    if row.state == "ready" {
                        let k = link_key(&row.link);
                        if !self.seen.insert(k) {
                            to_remove.push(pos);
                        }
                    }
                }
            }
            for pos in to_remove.into_iter().rev() {
                self.rows.remove(pos);
            }
            self.emit_rows();
        }

        let rem = self.remaining();
        (self.rows.len(), rem > 0, rem)
    }
}

pub struct StaticPager {
    pub app: AppHandle,
    pub search_id: String,
    pub code: String,
    pub source_id: String,
    pub all: Vec<ResultRow>,
    pub shown: usize,
    pub limit: usize,
    pub cancelled: Arc<AtomicBool>,
}

impl StaticPager {
    pub fn load_more(&mut self) -> (usize, bool, usize) {
        let next = (self.shown + self.limit).min(self.all.len());
        self.shown = next;
        let slice = self.all[..self.shown].to_vec();
        if !self.cancelled.load(Ordering::Relaxed) {
            let _ = self.app.emit(
                "search-rows",
                SearchRowsPayload {
                    search_id: self.search_id.clone(),
                    code: self.code.clone(),
                    source_id: self.source_id.clone(),
                    rows: slice,
                },
            );
        }
        let rem = self.all.len().saturating_sub(self.shown);
        (self.shown, rem > 0, rem)
    }
}

pub enum SourceLoader {
    Cili(Arc<Mutex<CiliPager>>),
    Static(Arc<Mutex<StaticPager>>),
}

pub struct SearchSession {
    pub cancelled: Arc<AtomicBool>,
    pub loaders: Arc<Mutex<HashMap<String, SourceLoader>>>,
    /// 创建序号，用于淘汰最旧的会话
    seq: u64,
    /// 活跃搜索/重试任务计数；非 0 时不淘汰（取消和翻页都要靠它）
    running: AtomicUsize,
}

/// 搜索/重试任务运行期间递增会话活跃计数，结束（含提前返回 / panic）时自动递减
struct RunningGuard(Arc<SearchSession>);

impl RunningGuard {
    fn enter(session: Arc<SearchSession>) -> Self {
        session.running.fetch_add(1, Ordering::Relaxed);
        Self(session)
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct SearchManager {
    sessions: Mutex<HashMap<String, Arc<SearchSession>>>,
    next_seq: AtomicU64,
}

impl SearchManager {
    pub async fn start_search(
        &self,
        app: AppHandle,
        search_id: String,
        codes: Vec<String>,
        mode: &str,
    ) -> Vec<String> {
        let mode_str = if mode == "fc2" { "fc2" } else { "jav" }.to_string();
        let mut uniq = Vec::new();
        for c in codes {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                continue;
            }
            let t = if mode_str == "fc2" {
                normalize_fc2_code(trimmed).unwrap_or_else(|| trimmed.to_string())
            } else {
                trimmed.to_string()
            };
            if !uniq.contains(&t) {
                uniq.push(t);
            }
        }
        if uniq.is_empty() {
            return uniq;
        }
        if let Some(updated_cfg) = push_recent(&uniq) {
            let _ = app.emit("config-updated", &updated_cfg);
        }

        let session = Arc::new(SearchSession {
            cancelled: Arc::new(AtomicBool::new(false)),
            loaders: Arc::new(Mutex::new(HashMap::new())),
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            running: AtomicUsize::new(0),
        });
        {
            let mut map = self.sessions.lock().await;
            map.insert(search_id.clone(), session.clone());
            // 会话要留给「加载更多」翻页用，不能搜完就删；改为只保留最近若干次搜索
            while map.len() > MAX_SESSIONS {
                let oldest_idle = map
                    .iter()
                    .filter(|(_, s)| s.running.load(Ordering::Relaxed) == 0)
                    .min_by_key(|(_, s)| s.seq)
                    .map(|(id, _)| id.clone());
                let Some(oldest_idle) = oldest_idle else {
                    break;
                };
                map.remove(&oldest_idle);
            }
        }

        let cfg = load_config();
        let uniq_ret = uniq.clone();
        let is_batch = uniq.len() > 1;

        tokio::spawn(async move {
            let _running = RunningGuard::enter(session.clone());
            let proxy_info = detect_system_proxy();
            let _ = app.emit(
                "search-proxy",
                SearchProxyPayload {
                    search_id: search_id.clone(),
                    info: proxy_info.clone(),
                },
            );
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let proxy_pair = if proxy_info.mode == "proxy" {
                match (&proxy_info.host, proxy_info.port) {
                    (Some(h), Some(p)) => Some((h.clone(), p)),
                    _ => None,
                }
            } else {
                None
            };
            let via_proxy = proxy_pair.is_some();

            let http = match HttpClient::new(proxy_pair.as_ref(), session.cancelled.clone()) {
                Ok(c) => c,
                Err(e) => {
                    emit_state(
                        &app,
                        &search_id,
                        uniq.first().map(|s| s.as_str()).unwrap_or(""),
                        "*",
                        SourceStatePatch {
                            status: Some("failed".to_string()),
                            reason: Some(e.reason),
                            ..Default::default()
                        },
                    );
                    return;
                }
            };

            let enabled: Vec<SourceConfig> = cfg
                .sources
                .into_iter()
                .filter(|s| s.enabled && s.supports_mode(&mode_str))
                .collect();
            if enabled.is_empty() {
                emit_state(
                    &app,
                    &search_id,
                    uniq.first().map(|s| s.as_str()).unwrap_or(""),
                    "*",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some("当前模式下没有启用的来源".to_string()),
                        ..Default::default()
                    },
                );
                return;
            }

            let mut source_handles = Vec::new();
            for src in enabled {
                let conc = match src.id.as_str() {
                    "cilisousuo" => 2,
                    "javbus" => 2,
                    "ltxlib" => 3,
                    "javdb" => 2,
                    "missav" => 3,
                    _ => 2,
                };
                let sem = Arc::new(Semaphore::new(conc));
                let codes_clone = uniq.clone();
                let app = app.clone();
                let search_id = search_id.clone();
                let session = session.clone();
                let http = http.clone();
                let mode_for_src = mode_str.clone();

                source_handles.push(tokio::spawn(async move {
                    let mut code_handles = Vec::new();
                    for (code_idx, code) in codes_clone.into_iter().enumerate() {
                        let sem = sem.clone();
                        let src = src.clone();
                        let app = app.clone();
                        let search_id = search_id.clone();
                        let session = session.clone();
                        let http = http.clone();
                        let mode_for_code = mode_for_src.clone();
                        // 任务 panic 时要靠这两项把失败状态报给对应的番号 × 来源
                        let code_label = code.clone();
                        let source_label = src.id.clone();

                        let handle = tokio::spawn(async move {
                            let _permit = sem.acquire().await;
                            if session.cancelled.load(Ordering::Relaxed) {
                                return;
                            }
                            emit_state(
                                &app,
                                &search_id,
                                &code,
                                &src.id,
                                SourceStatePatch {
                                    status: Some("running".to_string()),
                                    ..Default::default()
                                },
                            );
                            if is_batch && code_idx > 0 && matches!(src.id.as_str(), "javdb" | "cilisousuo") {
                                let delay_ms = rand_range_ms(250, 550);
                                if !http.sleep_cancellable(delay_ms).await {
                                    return;
                                }
                            }
                            let t0 = Instant::now();
                            dispatch_source(
                                &app,
                                &search_id,
                                &code,
                                &mode_for_code,
                                &src,
                                is_batch,
                                via_proxy,
                                &http,
                                &session,
                                t0,
                            )
                            .await;
                        });
                        code_handles.push((code_label, source_label, handle));
                    }
                    for (code_label, source_label, h) in code_handles {
                        // 任务 panic 时显式上报失败，否则该番号 × 来源会一直停在「搜索中」
                        if let Err(e) = h.await {
                            emit_state(
                                &app,
                                &search_id,
                                &code_label,
                                &source_label,
                                SourceStatePatch {
                                    status: Some("failed".to_string()),
                                    reason: Some(join_error_reason(e)),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                }));
            }
            for h in source_handles {
                let _ = h.await;
            }
        });

        uniq_ret
    }

    pub async fn retry_source(
        &self,
        app: AppHandle,
        search_id: String,
        code: String,
        source_id: String,
        mode: &str,
    ) -> bool {
        let mode_str = if mode == "fc2" { "fc2" } else { "jav" }.to_string();
        let trimmed = code.trim();
        if trimmed.is_empty() || source_id.trim().is_empty() {
            return false;
        }
        let norm_code = if mode_str == "fc2" {
            normalize_fc2_code(trimmed).unwrap_or_else(|| trimmed.to_string())
        } else {
            trimmed.to_string()
        };

        let session = {
            let mut map = self.sessions.lock().await;
            if let Some(existing) = map.get(&search_id).cloned() {
                if existing.cancelled.load(Ordering::Relaxed) {
                    return false;
                }
                existing
            } else {
                let s = Arc::new(SearchSession {
                    cancelled: Arc::new(AtomicBool::new(false)),
                    loaders: Arc::new(Mutex::new(HashMap::new())),
                    seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
                    running: AtomicUsize::new(0),
                });
                map.insert(search_id.clone(), s.clone());
                while map.len() > MAX_SESSIONS {
                    let oldest_idle = map
                        .iter()
                        .filter(|(_, x)| x.running.load(Ordering::Relaxed) == 0)
                        .min_by_key(|(_, x)| x.seq)
                        .map(|(id, _)| id.clone());
                    let Some(oldest_idle) = oldest_idle else {
                        break;
                    };
                    map.remove(&oldest_idle);
                }
                s
            }
        };

        {
            let key = format!("{}\0{}", norm_code, source_id);
            session.loaders.lock().await.remove(&key);
        }

        let cfg = load_config();
        let Some(src) = cfg.sources.into_iter().find(|s| s.id == source_id) else {
            emit_state(
                &app,
                &search_id,
                &norm_code,
                &source_id,
                SourceStatePatch {
                    status: Some("failed".to_string()),
                    reason: Some("未找到该来源配置".to_string()),
                    ..Default::default()
                },
            );
            return false;
        };

        tokio::spawn(async move {
            let _running = RunningGuard::enter(session.clone());
            let proxy_info = detect_system_proxy();
            let _ = app.emit(
                "search-proxy",
                SearchProxyPayload {
                    search_id: search_id.clone(),
                    info: proxy_info.clone(),
                },
            );
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let proxy_pair = if proxy_info.mode == "proxy" {
                match (&proxy_info.host, proxy_info.port) {
                    (Some(h), Some(p)) => Some((h.clone(), p)),
                    _ => None,
                }
            } else {
                None
            };
            let via_proxy = proxy_pair.is_some();

            let http = match HttpClient::new(proxy_pair.as_ref(), session.cancelled.clone()) {
                Ok(c) => c,
                Err(e) => {
                    emit_state(
                        &app,
                        &search_id,
                        &norm_code,
                        &source_id,
                        SourceStatePatch {
                            status: Some("failed".to_string()),
                            reason: Some(e.reason),
                            ..Default::default()
                        },
                    );
                    return;
                }
            };

            emit_rows(&app, &search_id, &norm_code, &source_id, Vec::new());
            emit_state(
                &app,
                &search_id,
                &norm_code,
                &source_id,
                SourceStatePatch {
                    status: Some("running".to_string()),
                    reason: Some(String::new()),
                    kind: Some(String::new()),
                    note: Some(String::new()),
                    more: Some(false),
                    remaining: Some(0),
                    loading: Some(false),
                    ..Default::default()
                },
            );

            let app_task = app.clone();
            let sid_task = search_id.clone();
            let code_task = norm_code.clone();
            let sess_task = session.clone();
            let mode_task = mode_str.clone();
            let h = tokio::spawn(async move {
                let t0 = Instant::now();
                dispatch_source(
                    &app_task,
                    &sid_task,
                    &code_task,
                    &mode_task,
                    &src,
                    false,
                    via_proxy,
                    &http,
                    &sess_task,
                    t0,
                )
                .await;
            });
            if let Err(e) = h.await {
                emit_state(
                    &app,
                    &search_id,
                    &norm_code,
                    &source_id,
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some(join_error_reason(e)),
                        ..Default::default()
                    },
                );
            }
        });

        true
    }

    pub async fn cancel_search(&self, search_id: &str) {
        let mut map = self.sessions.lock().await;
        if let Some(sess) = map.remove(search_id) {
            sess.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub async fn load_more(
        &self,
        app: AppHandle,
        search_id: &str,
        code: &str,
        source_id: &str,
    ) -> bool {
        let sess = {
            let map = self.sessions.lock().await;
            map.get(search_id).cloned()
        };
        let Some(sess) = sess else {
            return false;
        };
        if sess.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let key = format!("{}\0{}", code, source_id);
        let loader = {
            let map = sess.loaders.lock().await;
            match map.get(&key) {
                Some(SourceLoader::Cili(c)) => Some(SourceLoader::Cili(c.clone())),
                Some(SourceLoader::Static(s)) => Some(SourceLoader::Static(s.clone())),
                None => None,
            }
        };
        let Some(loader) = loader else {
            return false;
        };

        emit_state(
            &app,
            search_id,
            code,
            source_id,
            SourceStatePatch {
                loading: Some(true),
                ..Default::default()
            },
        );

        let (count, more, remaining) = match loader {
            SourceLoader::Cili(c) => {
                let mut guard = c.lock().await;
                guard.load_batch().await
            }
            SourceLoader::Static(s) => {
                let mut guard = s.lock().await;
                guard.load_more()
            }
        };

        if sess.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        emit_state(
            &app,
            search_id,
            code,
            source_id,
            SourceStatePatch {
                status: Some("done".to_string()),
                loading: Some(false),
                count: Some(count),
                more: Some(more),
                remaining: Some(remaining),
                ..Default::default()
            },
        );
        more
    }
}

/// 把搜索任务的 JoinError 转成给用户看的原因（带上 panic 信息，便于定位是哪个来源的解析出了问题）
fn join_error_reason(e: tokio::task::JoinError) -> String {
    if !e.is_panic() {
        return "搜索任务被异常终止".to_string();
    }
    let payload = e.into_panic();
    let detail = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned());
    let msg = match detail {
        Some(m) if !m.is_empty() => format!("来源解析异常（{}）", m),
        _ => "来源解析异常".to_string(),
    };
    msg.chars().take(200).collect()
}

fn emit_state(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    source_id: &str,
    state: SourceStatePatch,
) {
    let _ = app.emit(
        "search-state",
        SearchStatePayload {
            search_id: search_id.to_string(),
            code: code.to_string(),
            source_id: source_id.to_string(),
            state,
        },
    );
}

fn emit_rows(app: &AppHandle, search_id: &str, code: &str, source_id: &str, rows: Vec<ResultRow>) {
    let _ = app.emit(
        "search-rows",
        SearchRowsPayload {
            search_id: search_id.to_string(),
            code: code.to_string(),
            source_id: source_id.to_string(),
            rows,
        },
    );
}

/// 取地址的主机名（小写）；解析失败返回 None
fn host_of(raw: &str) -> Option<String> {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

/// Cookie 只发给与本来源本次使用的镜像站（`base`）同主机的地址。
/// 详情页等地址由页面内容拼出，站点被劫持或页面被注入时可能指向别的主机，这时不能带上登录态
fn cookie_for<'c>(base: &str, url: &'c str, cookie: &'c str) -> Option<&'c str> {
    if cookie.is_empty() {
        return None;
    }
    match (host_of(base), host_of(url)) {
        (Some(b), Some(u)) if b == u => Some(cookie),
        _ => None,
    }
}

#[cfg(test)]
mod cookie_scope_tests {
    use super::cookie_for;

    #[test]
    fn same_host_gets_cookie_regardless_of_case() {
        assert_eq!(
            cookie_for("https://JavDB.com", "https://javdb.com/v/ABF017", "sid=1"),
            Some("sid=1")
        );
    }

    #[test]
    fn other_host_or_subdomain_gets_nothing() {
        // 镜像站之间不是子域关系，互相都不该带
        assert_eq!(cookie_for("https://javdb.com", "https://evil.example/v/1", "sid=1"), None);
        assert_eq!(cookie_for("https://javdb.com", "https://a.javdb.com/v/1", "sid=1"), None);
        assert_eq!(cookie_for("https://javdb.com", "https://javdb.com.evil.example/", "sid=1"), None);
    }

    #[test]
    fn empty_cookie_or_unparsable_url_gets_nothing() {
        assert_eq!(cookie_for("https://javdb.com", "https://javdb.com/", ""), None);
        assert_eq!(cookie_for("https://javdb.com", "/v/1", "sid=1"), None);
    }
}

fn abs_url(base: &str, href: &str) -> String {
    let base_slash = if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{}/", base)
    };
    url::Url::parse(&base_slash)
        .and_then(|u| u.join(href))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("{}{}", base, href))
}

#[allow(clippy::too_many_arguments)]
async fn run_cilisousuo(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    mode: &str,
    urls: &[String],
    limit: usize,
    sort: &str,
    is_batch: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let mut base = String::new();
    let mut list: Option<Vec<CiliListItem>> = None;
    let mut last_err = String::from("未知错误");

    // FC2 模式下，cilisousuo 标题有 FC2-PPV-xxxx / FC2-xxxx 两种常见写法；前者无结果时自动试后者
    let mut queries = vec![code.to_string()];
    if mode == "fc2" {
        if let Some(digits) = extract_fc2_digits(code) {
            let alt = format!("FC2-{}", digits);
            if !queries.iter().any(|q| q.eq_ignore_ascii_case(&alt)) {
                queries.push(alt);
            }
        }
    }

    for b in urls {
        let referer = format!("{}/", b);
        let mut domain_ok = false;
        let mut combined: Vec<CiliListItem> = Vec::new();
        for q in &queries {
            let url = format!("{}/search?q={}", b, urlencoding::encode(q));
            match http
                .get_with_retry(&url, None, &[("Referer", &referer)], 20000, 2)
                .await
            {
                Ok(res) if cf_challenge(&res) => {
                    last_err = "触发 Cloudflare 验证，请稍后再试".to_string();
                    break;
                }
                Ok(res) if res.status == 200 => {
                    domain_ok = true;
                    combined = parse_cilisousuo_list(&res.text(), code);
                    if !combined.is_empty() {
                        break;
                    }
                }
                Ok(res) => {
                    last_err = format!("站点返回 HTTP {}", res.status);
                    break;
                }
                Err(e) => {
                    last_err = e.reason;
                    break;
                }
            }
        }
        if domain_ok {
            base = b.clone();
            list = Some(combined);
            break;
        }
    }

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }
    let Some(list) = list else {
        emit_state(
            app,
            search_id,
            code,
            "cilisousuo",
            SourceStatePatch {
                status: Some("failed".to_string()),
                reason: Some(last_err),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    };
    if list.is_empty() {
        emit_state(
            app,
            search_id,
            code,
            "cilisousuo",
            SourceStatePatch {
                status: Some("done".to_string()),
                count: Some(0),
                note: Some("没有搜到结果".to_string()),
                ms: Some(t0.elapsed().as_millis() as u64),
                more: Some(false),
                remaining: Some(0),
                ..Default::default()
            },
        );
        return;
    }

    let exact: Vec<CiliListItem> = list.iter().filter(|it| it.exact).cloned().collect();
    let near: Vec<CiliListItem> = list.iter().filter(|it| !it.exact).cloned().collect();
    let note = if exact.is_empty() {
        format!("没有精确命中，下面是 {} 条相近结果", near.len())
    } else if !near.is_empty() {
        format!("另有 {} 条相近结果", near.len())
    } else {
        String::new()
    };

    let mut picked = sort_by_mode(&exact, sort, |x| &x.tags, |x| x.size);
    picked.extend(sort_by_mode(&near, sort, |x| &x.tags, |x| x.size));

    let pager = Arc::new(Mutex::new(CiliPager {
        app: app.clone(),
        search_id: search_id.to_string(),
        code: code.to_string(),
        base,
        limit,
        batch: is_batch,
        http: http.clone(),
        picked,
        cursor: 0,
        rows: Vec::new(),
        seen: HashSet::new(),
        // 第一条完成时立即广播
        last_emit: Arc::new(Mutex::new(Instant::now() - ROWS_EMIT_MIN_INTERVAL)),
    }));

    let (count, more, remaining) = {
        let mut g = pager.lock().await;
        g.load_batch().await
    };

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }
    if more {
        let key = format!("{}\0cilisousuo", code);
        session
            .loaders
            .lock()
            .await
            .insert(key, SourceLoader::Cili(pager));
    }
    emit_state(
        app,
        search_id,
        code,
        "cilisousuo",
        SourceStatePatch {
            status: Some("done".to_string()),
            count: Some(count),
            note: Some(note),
            candidates: Some(vec![]),
            ms: Some(t0.elapsed().as_millis() as u64),
            more: Some(more),
            remaining: Some(remaining),
            ..Default::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_javbus(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    urls: &[String],
    limit: usize,
    sort: &str,
    via_proxy: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let cookie = source_cookie("javbus");
    if cookie.is_empty() {
        emit_state(
            app,
            search_id,
            code,
            "javbus",
            SourceStatePatch {
                status: Some("failed".to_string()),
                kind: Some("nocookie".to_string()),
                reason: Some("还没有设置 Cookie（到「来源」页签粘贴）".to_string()),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    }

    let mut base = String::new();
    let mut movie = None;
    let mut last_err = String::from("未知错误");
    let mut matched_from_search = false;
    let mut matched_code = code.to_string();

    for b in urls {
        let url = format!("{}/{}", b, urlencoding::encode(code));
        let referer = format!("{}/", b);
        match http
            .get_with_retry(&url, cookie_for(b, &url, &cookie), &[("Referer", &referer)], 25000, 2)
            .await
        {
            Ok(res) => {
                if is_verify_response(&res) {
                    emit_state(
                        app,
                        search_id,
                        code,
                        "javbus",
                        SourceStatePatch {
                            status: Some("failed".to_string()),
                            kind: Some("auth".to_string()),
                            reason: Some(AUTH_REASON.to_string()),
                            ms: Some(t0.elapsed().as_millis() as u64),
                            ..Default::default()
                        },
                    );
                    return;
                }
                if res.status == 404 {
                    let s_url = format!("{}/search/{}", b, urlencoding::encode(code));
                    match http
                        .get_with_retry(&s_url, cookie_for(b, &s_url, &cookie), &[("Referer", &referer)], 25000, 2)
                        .await
                    {
                        Ok(sres) => {
                            if is_verify_response(&sres) {
                                emit_state(
                                    app,
                                    search_id,
                                    code,
                                    "javbus",
                                    SourceStatePatch {
                                        status: Some("failed".to_string()),
                                        kind: Some("auth".to_string()),
                                        reason: Some(AUTH_REASON.to_string()),
                                        ms: Some(t0.elapsed().as_millis() as u64),
                                        ..Default::default()
                                    },
                                );
                                return;
                            }
                            if sres.status != 200 {
                                last_err = format!("站点返回 HTTP {}", sres.status);
                                continue;
                            }
                            let codes = parse_javbus_search(&sres.text());
                            let hit = codes.iter().find(|c| norm_code(c) == norm_code(code));
                            let Some(hit) = hit else {
                                let note = if codes.is_empty() {
                                    "没有搜到结果".to_string()
                                } else {
                                    format!("没有精确匹配，有 {} 个相近结果", codes.len())
                                };
                                emit_state(
                                    app,
                                    search_id,
                                    code,
                                    "javbus",
                                    SourceStatePatch {
                                        status: Some("done".to_string()),
                                        count: Some(0),
                                        note: Some(note),
                                        candidates: Some(codes.into_iter().take(12).collect()),
                                        ms: Some(t0.elapsed().as_millis() as u64),
                                        more: Some(false),
                                        remaining: Some(0),
                                        ..Default::default()
                                    },
                                );
                                return;
                            };
                            matched_from_search = true;
                            matched_code = hit.clone();
                            let p_url = format!("{}/{}", b, urlencoding::encode(hit));
                            match http
                                .get_with_retry(
                                  &p_url,
                                  cookie_for(b, &p_url, &cookie),
                                    &[("Referer", &referer)],
                                    25000,
                                    2,
                                )
                                .await
                            {
                                Ok(pres) => {
                                    if is_verify_response(&pres) {
                                        emit_state(
                                            app,
                                            search_id,
                                            code,
                                            "javbus",
                                            SourceStatePatch {
                                                status: Some("failed".to_string()),
                                                kind: Some("auth".to_string()),
                                                reason: Some(AUTH_REASON.to_string()),
                                                ms: Some(t0.elapsed().as_millis() as u64),
                                                ..Default::default()
                                            },
                                        );
                                        return;
                                    }
                                    if pres.status != 200 {
                                        last_err = format!("站点返回 HTTP {}", pres.status);
                                        continue;
                                    }
                                    base = b.clone();
                                    movie = parse_javbus_movie(&pres.text());
                                    if movie.is_none() {
                                        last_err =
                                            "影片页里没有找到影片编号（站点结构可能变了）"
                                                .to_string();
                                    } else {
                                        break;
                                    }
                                }
                                Err(e) => last_err = e.reason,
                            }
                        }
                        Err(e) => last_err = e.reason,
                    }
                } else if res.status == 200 {
                    base = b.clone();
                    movie = parse_javbus_movie(&res.text());
                    if movie.is_none() {
                        last_err = "影片页里没有找到影片编号（站点结构可能变了）".to_string();
                    } else {
                        break;
                    }
                } else {
                    last_err = format!("站点返回 HTTP {}", res.status);
                }
            }
            Err(e) => last_err = e.reason,
        }
    }

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }
    let Some(mv) = movie else {
        let reason = if !via_proxy {
            format!("{}（这个站点需要开启代理）", last_err)
        } else {
            last_err
        };
        emit_state(
            app,
            search_id,
            code,
            "javbus",
            SourceStatePatch {
                status: Some("failed".to_string()),
                reason: Some(reason),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    };

    let floor: u32 = rand::thread_rng().gen_range(1..=1000);
    let ajax_url = format!(
        "{}/ajax/uncledatoolsbyajax.php?gid={}&lang={}&img={}&uc={}&floor={}",
        base,
        urlencoding::encode(&mv.gid),
        urlencoding::encode(&mv.lang),
        urlencoding::encode(&mv.img),
        urlencoding::encode(&mv.uc),
        floor
    );
    let referer = format!("{}/{}", base, urlencoding::encode(&matched_code));
    match http
        .get_with_retry(
            &ajax_url,
            cookie_for(&base, &ajax_url, &cookie),
            &[
                ("Referer", &referer),
                ("Accept", "*/*"),
                ("X-Requested-With", "XMLHttpRequest"),
            ],
            25000,
            2,
        )
        .await
    {
        Ok(res) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if is_verify_response(&res) {
                emit_state(
                    app,
                    search_id,
                    code,
                    "javbus",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        kind: Some("auth".to_string()),
                        reason: Some(AUTH_REASON.to_string()),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            if res.status != 200 {
                emit_state(
                    app,
                    search_id,
                    code,
                    "javbus",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some(format!("磁力接口返回 HTTP {}", res.status)),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            let parsed = parse_javbus_magnets(&res.text());
            let sorted = sort_by_mode(&parsed, sort, |r| &r.tags, |r| r.size);
            let all: Vec<ResultRow> = sorted
                .into_iter()
                .enumerate()
                .map(|(i, r)| ResultRow {
                    key: format!("j{}", i),
                    name: r.name,
                    sub: String::new(),
                    link: r.link,
                    state: "ready".to_string(),
                    tags: r.tags,
                    size_text: r.size_text,
                    size: r.size,
                    date: r.date,
                    reason: String::new(),
                })
                .collect();
            let shown = limit.min(all.len());
            let first = all[..shown].to_vec();
            let rem = all.len().saturating_sub(shown);
            emit_rows(app, search_id, code, "javbus", first);

            let mut note = String::new();
            if matched_from_search {
                note.push_str(&format!("匹配到 {}", matched_code));
            }
            if all.is_empty() {
                if !note.is_empty() {
                    note.push('；');
                }
                note.push_str("这部影片暂时没有磁力");
            }

            if rem > 0 {
                let pager = Arc::new(Mutex::new(StaticPager {
                    app: app.clone(),
                    search_id: search_id.to_string(),
                    code: code.to_string(),
                    source_id: "javbus".to_string(),
                    all,
                    shown,
                    limit,
                    cancelled: session.cancelled.clone(),
                }));
                session
                    .loaders
                    .lock()
                    .await
                    .insert(format!("{}\0javbus", code), SourceLoader::Static(pager));
            }

            emit_state(
                app,
                search_id,
                code,
                "javbus",
                SourceStatePatch {
                    status: Some("done".to_string()),
                    count: Some(shown),
                    note: Some(note),
                    candidates: Some(vec![]),
                    ms: Some(t0.elapsed().as_millis() as u64),
                    more: Some(rem > 0),
                    remaining: Some(rem),
                    ..Default::default()
                },
            );
        }
        Err(e) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let reason = if !via_proxy {
                format!("{}（这个站点需要开启代理）", e.reason)
            } else {
                e.reason
            };
            emit_state(
                app,
                search_id,
                code,
                "javbus",
                SourceStatePatch {
                    status: Some("failed".to_string()),
                    reason: Some(reason),
                    ms: Some(t0.elapsed().as_millis() as u64),
                    ..Default::default()
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ltxlib(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    urls: &[String],
    limit: usize,
    sort: &str,
    via_proxy: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let cookie = source_cookie("ltxlib");
    if cookie.is_empty() {
        emit_state(
            app,
            search_id,
            code,
            "ltxlib",
            SourceStatePatch {
                status: Some("failed".to_string()),
                kind: Some("nocookie".to_string()),
                reason: Some(
                    "还没有设置 Cookie（到「来源」页签粘贴；要先在浏览器里过人机验证）"
                        .to_string(),
                ),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    }

    let mut last_err = String::from("未知错误");
    let mut item: Option<serde_json::Value> = None;
    let mut matched_base: Option<String> = None;

    for b in urls {
        let url = format!("{}/movie/{}", b, urlencoding::encode(code));
        let referer = format!("{}/", b);
        match http
            .get_with_retry(&url, cookie_for(b, &url, &cookie), &[("Referer", &referer)], 25000, 2)
            .await
        {
            Ok(res) => {
                if cf_challenge(&res) {
                    last_err = "站点弹出了 Cloudflare 验证，暂时访问不了（稍后再试）".to_string();
                    continue;
                }
                let page = parse_ltx_movie(&res.text(), code);
                if res.status == 404 {
                    if let Some(ref p) = page {
                        if p.item.is_none() {
                            emit_state(
                                app,
                                search_id,
                                code,
                                "ltxlib",
                                SourceStatePatch {
                                    status: Some("done".to_string()),
                                    count: Some(0),
                                    note: Some(
                                        "这个站点里没有这个番号（它只认带横线的完整番号）"
                                            .to_string(),
                                    ),
                                    candidates: Some(vec![]),
                                    ms: Some(t0.elapsed().as_millis() as u64),
                                    more: Some(false),
                                    remaining: Some(0),
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    }
                }
                if res.status != 200 {
                    last_err = format!("站点返回 HTTP {}", res.status);
                    continue;
                }
                let Some(p) = page else {
                    last_err = "页面里没有内嵌数据（站点结构可能变了）".to_string();
                    continue;
                };
                if p.gated {
                    emit_state(
                        app,
                        search_id,
                        code,
                        "ltxlib",
                        SourceStatePatch {
                            status: Some("failed".to_string()),
                            kind: Some("auth".to_string()),
                            reason: Some(
                                "人机验证已失效：请在浏览器里打开站点重新验证，再到「来源」页签重新粘贴 Cookie"
                                    .to_string(),
                            ),
                            ms: Some(t0.elapsed().as_millis() as u64),
                            ..Default::default()
                        },
                    );
                    return;
                }
                if p.item.is_none() {
                    last_err = "页面里没有这部影片的数据（站点结构可能变了）".to_string();
                    continue;
                }
                matched_base = Some(b.clone());
                item = p.item;
                break;
            }
            Err(e) => last_err = e.reason,
        }
    }

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }
    let (Some(item), Some(base)) = (item, matched_base) else {
        let reason = if !via_proxy {
            format!("{}（这个站点需要开启代理）", last_err)
        } else {
            last_err
        };
        emit_state(
            app,
            search_id,
            code,
            "ltxlib",
            SourceStatePatch {
                status: Some("failed".to_string()),
                reason: Some(reason),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    };

    let movie_code = item
        .get("code")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| code.trim().to_ascii_uppercase());

    let stubs = ltx_resource_stubs(&item);
    let claim_reqs: Vec<LtxClaimReq> = stubs
        .iter()
        .filter(|s| s.link.is_empty() && !s.pending)
        .map(|s| LtxClaimReq {
            code: movie_code.clone(),
            resource_id: s.id.clone(),
        })
        .collect();

    let mut claimed: HashMap<String, String> = HashMap::new();
    if !claim_reqs.is_empty() {
        let claim_url = format!("{}/api/resources/claim", base.trim_end_matches('/'));
        let claim_cookie = cookie_for(&base, &claim_url, &cookie);
        match claim_ltx_resources(http, &base, claim_cookie, &claim_reqs).await {
            Ok(map) => claimed = map,
            Err(LtxClaimError::AuthRequired) => {
                emit_state(
                    app,
                    search_id,
                    code,
                    "ltxlib",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        kind: Some("auth".to_string()),
                        reason: Some(
                            "人机验证已失效：请在浏览器里打开站点重新验证，再到「来源」页签重新粘贴 Cookie"
                                .to_string(),
                        ),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            Err(LtxClaimError::QuotaExceeded(msg)) | Err(LtxClaimError::Other(msg)) => {
                emit_state(
                    app,
                    search_id,
                    code,
                    "ltxlib",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some(msg),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
        }
    }

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }

    let title = item
        .get("title_zh")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| item.get("title").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();

    let mut seen_links = HashSet::new();
    let resources: Vec<LtxResource> = stubs
        .iter()
        .filter_map(|s| {
            let claimed_link = if s.link.is_empty() {
                let k1 = link_cache_key(&movie_code, s.id.as_deref());
                claimed
                    .get(&k1)
                    .or_else(|| claimed.get(&link_cache_key(&movie_code, None)))
                    .map(|v| v.as_str())
            } else {
                None
            };
            ltx_stub_to_resource(s, claimed_link)
        })
        .filter(|r| seen_links.insert(link_key(&r.link)))
        .collect();

    let raw_rows: Vec<ResultRow> = resources
        .iter()
        .enumerate()
        .map(|(i, r)| ltx_row(r, &title, format!("l{}", i)))
        .collect();
    let mut all = sort_by_mode(&raw_rows, sort, |r| &r.tags, |r| r.size);
    for (i, r) in all.iter_mut().enumerate() {
        r.key = format!("l{}", i);
    }

    let shown = limit.min(all.len());
    let first = all[..shown].to_vec();
    let rem = all.len().saturating_sub(shown);
    emit_rows(app, search_id, code, "ltxlib", first);

    let note = if all.is_empty() {
        if item.get("linkPending").and_then(|v| v.as_bool()) == Some(true) {
            "站点还没解析出这部影片的链接".to_string()
        } else if item.get("missing").and_then(|v| v.as_bool()) == Some(true) {
            "站点里这部影片标记为缺失，暂时没有资源".to_string()
        } else {
            "这部影片暂时没有可用的链接".to_string()
        }
    } else {
        String::new()
    };

    if rem > 0 {
        let pager = Arc::new(Mutex::new(StaticPager {
            app: app.clone(),
            search_id: search_id.to_string(),
            code: code.to_string(),
            source_id: "ltxlib".to_string(),
            all,
            shown,
            limit,
            cancelled: session.cancelled.clone(),
        }));
        session
            .loaders
            .lock()
            .await
            .insert(format!("{}\0ltxlib", code), SourceLoader::Static(pager));
    }

    emit_state(
        app,
        search_id,
        code,
        "ltxlib",
        SourceStatePatch {
            status: Some("done".to_string()),
            count: Some(shown),
            note: Some(note),
            candidates: Some(vec![]),
            ms: Some(t0.elapsed().as_millis() as u64),
            more: Some(rem > 0),
            remaining: Some(rem),
            ..Default::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_javdb(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    urls: &[String],
    limit: usize,
    sort: &str,
    via_proxy: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let saved_cookie = source_cookie("javdb");
    let cookie = if saved_cookie.is_empty() {
        "over18=1".to_string()
    } else if saved_cookie.to_ascii_lowercase().contains("over18=") {
        saved_cookie.clone()
    } else {
        format!("{}; over18=1", saved_cookie)
    };

    let fc2_digits = extract_fc2_digits(code);
    let search_q = match &fc2_digits {
        Some(d) => format!("FC2-{}", d),
        None => code.to_string(),
    };

    let mut base = String::new();
    let mut matched: Option<crate::parse::JavDbSearchItem> = None;
    let mut candidates: Vec<String> = Vec::new();
    let mut search_succeeded = false;
    let mut last_err = String::from("未知错误");

    for b in urls {
        let s_url = format!("{}/search?q={}&f=all", b, urlencoding::encode(&search_q));
        let referer = format!("{}/", b);
        match http
            .get_with_retry(&s_url, cookie_for(b, &s_url, &cookie), &[("Referer", &referer)], 20000, 2)
            .await
        {
            Ok(res) => {
                if cf_challenge(&res) {
                    last_err = "触发 Cloudflare 验证，暂时访问不了（可尝试内置窗口验证）".to_string();
                    continue;
                }
                if is_javdb_login_page(&res) {
                    emit_state(
                        app,
                        search_id,
                        code,
                        "javdb",
                        SourceStatePatch {
                            status: Some("failed".to_string()),
                            kind: Some("auth".to_string()),
                            reason: Some(
                                "JavDB 需要登录账号：请点「来源」→ JavDB「内置窗口验证」登录后自动保存 Cookie"
                                    .to_string(),
                            ),
                            ms: Some(t0.elapsed().as_millis() as u64),
                            ..Default::default()
                        },
                    );
                    return;
                }
                if res.status != 200 {
                    last_err = format!("站点返回 HTTP {}", res.status);
                    continue;
                }
                search_succeeded = true;
                base = b.clone();
                let items = parse_javdb_search(&res.text());
                let target_norm = norm_code(code);
                let hit = items.iter().find(|it| {
                    if let Some(ref d) = fc2_digits {
                        extract_fc2_digits(&it.code).as_deref() == Some(d.as_str())
                    } else {
                        norm_code(&it.code) == target_norm
                    }
                });
                if let Some(h) = hit {
                    matched = Some(h.clone());
                } else {
                    candidates = items.into_iter().map(|it| it.code).take(12).collect();
                }
                break;
            }
            Err(e) => last_err = e.reason,
        }
    }

    if session.cancelled.load(Ordering::Relaxed) {
        return;
    }
    if !search_succeeded {
        let reason = if !via_proxy {
            format!("{}（这个站点需要开启代理）", last_err)
        } else {
            last_err
        };
        emit_state(
            app,
            search_id,
            code,
            "javdb",
            SourceStatePatch {
                status: Some("failed".to_string()),
                reason: Some(reason),
                ms: Some(t0.elapsed().as_millis() as u64),
                ..Default::default()
            },
        );
        return;
    }

    let Some(hit) = matched else {
        let note = if candidates.is_empty() {
            "没有搜到结果".to_string()
        } else {
            format!("没有精确匹配，有 {} 个相近结果", candidates.len())
        };
        emit_state(
            app,
            search_id,
            code,
            "javdb",
            SourceStatePatch {
                status: Some("done".to_string()),
                count: Some(0),
                note: Some(note),
                candidates: Some(candidates),
                ms: Some(t0.elapsed().as_millis() as u64),
                more: Some(false),
                remaining: Some(0),
                ..Default::default()
            },
        );
        return;
    };

    let pause_ms = rand_range_ms(150, 350);
    if !http.sleep_cancellable(pause_ms).await {
        return;
    }

    let detail_url = abs_url(&base, &hit.href);
    let referer = format!("{}/search?q={}&f=all", base, urlencoding::encode(&search_q));
    match http
        .get_with_retry(&detail_url, cookie_for(&base, &detail_url, &cookie), &[("Referer", &referer)], 20000, 2)
        .await
    {
        Ok(res) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if cf_challenge(&res) {
                emit_state(
                    app,
                    search_id,
                    code,
                    "javdb",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some("详情页触发 Cloudflare 验证，请稍后再试".to_string()),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            if is_javdb_login_page(&res) {
                let kind = if saved_cookie.is_empty() {
                    "nocookie"
                } else {
                    "auth"
                };
                let reason = if saved_cookie.is_empty() {
                    "JavDB 的 FC2 详情页需要登录查看：请到「来源」→ JavDB 点「内置窗口验证」登录"
                } else {
                    "JavDB 登录 Cookie 已失效：请到「来源」→ JavDB 重新内置窗口登录"
                };
                emit_state(
                    app,
                    search_id,
                    code,
                    "javdb",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        kind: Some(kind.to_string()),
                        reason: Some(reason.to_string()),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            if res.status != 200 {
                emit_state(
                    app,
                    search_id,
                    code,
                    "javdb",
                    SourceStatePatch {
                        status: Some("failed".to_string()),
                        reason: Some(format!("详情页返回 HTTP {}", res.status)),
                        ms: Some(t0.elapsed().as_millis() as u64),
                        ..Default::default()
                    },
                );
                return;
            }
            let parsed = parse_javdb_magnets(&res.text());
            let sorted = sort_by_mode(&parsed, sort, |r| &r.tags, |r| r.size);
            let all: Vec<ResultRow> = sorted
                .into_iter()
                .enumerate()
                .map(|(i, r)| ResultRow {
                    key: format!("d{}", i),
                    name: r.name,
                    sub: hit.title.clone(),
                    link: r.link,
                    state: "ready".to_string(),
                    tags: r.tags,
                    size_text: r.size_text,
                    size: r.size,
                    date: r.date,
                    reason: String::new(),
                })
                .collect();
            let shown = limit.min(all.len());
            let first = all[..shown].to_vec();
            let rem = all.len().saturating_sub(shown);
            emit_rows(app, search_id, code, "javdb", first);

            let note = if all.is_empty() {
                format!("匹配到 {}，但这部影片暂时没有磁力", hit.code)
            } else {
                format!("匹配到 {}", hit.code)
            };

            if rem > 0 {
                let pager = Arc::new(Mutex::new(StaticPager {
                    app: app.clone(),
                    search_id: search_id.to_string(),
                    code: code.to_string(),
                    source_id: "javdb".to_string(),
                    all,
                    shown,
                    limit,
                    cancelled: session.cancelled.clone(),
                }));
                session
                    .loaders
                    .lock()
                    .await
                    .insert(format!("{}\0javdb", code), SourceLoader::Static(pager));
            }

            emit_state(
                app,
                search_id,
                code,
                "javdb",
                SourceStatePatch {
                    status: Some("done".to_string()),
                    count: Some(shown),
                    note: Some(note),
                    candidates: Some(vec![]),
                    ms: Some(t0.elapsed().as_millis() as u64),
                    more: Some(rem > 0),
                    remaining: Some(rem),
                    ..Default::default()
                },
            );
        }
        Err(e) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let reason = if !via_proxy {
                format!("{}（这个站点需要开启代理）", e.reason)
            } else {
                e.reason
            };
            emit_state(
                app,
                search_id,
                code,
                "javdb",
                SourceStatePatch {
                    status: Some("failed".to_string()),
                    reason: Some(reason),
                    ms: Some(t0.elapsed().as_millis() as u64),
                    ..Default::default()
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_missav(
    app: &AppHandle,
    search_id: &str,
    code: &str,
    urls: &[String],
    via_proxy: bool,
    http: &HttpClient,
    session: &Arc<SearchSession>,
    t0: Instant,
) {
    let base_cfg = urls
        .first()
        .map(|s| s.as_str())
        .unwrap_or("https://missav.ai/dm597/cn/fc2");
    let clean_code = code.trim();
    if clean_code.is_empty() {
        return;
    }

    let display_code = extract_fc2_digits(clean_code)
        .map(|d| format!("FC2-PPV-{}", d))
        .unwrap_or_else(|| clean_code.to_uppercase());
    let (video_url, search_url) = missav_urls_for_code(base_cfg, clean_code);
    let mut verified_title = String::new();
    let mut not_found = false;

    let note = match http.get_with_retry(&video_url, None, &[], 8000, 0).await {
        Ok(res) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if res.status == 200 && !cf_challenge(&res) {
                let title = parse_html_title(&res.text());
                if !title.is_empty() {
                    verified_title = title;
                }
                "已核实直达播放页（无磁力，点「打开」浏览器观看）".to_string()
            } else if res.status == 404 {
                not_found = true;
                "未找到精确直达页，已提供站内搜索入口".to_string()
            } else if cf_challenge(&res) {
                "站点启用了 Cloudflare 防护，已生成浏览器直达链接".to_string()
            } else {
                format!("探测返回 HTTP {}，已生成浏览器直达链接", res.status)
            }
        }
        Err(_) => {
            if session.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if !via_proxy {
                "站点可能需要代理；已生成浏览器直达链接".to_string()
            } else {
                "在线探测超时，已生成浏览器直达链接".to_string()
            }
        }
    };

    let mut rows = Vec::new();
    if !not_found {
        let name = if verified_title.is_empty() {
            format!("{} · MissAV 在线播放页", display_code)
        } else {
            verified_title
        };
        rows.push(ResultRow {
            key: "m0".to_string(),
            name,
            sub: video_url.clone(),
            link: video_url,
            state: "ready".to_string(),
            tags: vec!["在线".to_string()],
            size_text: String::new(),
            size: 0,
            date: String::new(),
            reason: String::new(),
        });
    }
    rows.push(ResultRow {
        key: "m1".to_string(),
        name: format!("在 MissAV 站内搜索 {}", display_code),
        sub: search_url.clone(),
        link: search_url,
        state: "ready".to_string(),
        tags: vec!["在线".to_string()],
        size_text: String::new(),
        size: 0,
        date: String::new(),
        reason: String::new(),
    });

    let count = rows.len();
    emit_rows(app, search_id, code, "missav", rows);
    emit_state(
        app,
        search_id,
        code,
        "missav",
        SourceStatePatch {
            status: Some("done".to_string()),
            count: Some(count),
            note: Some(note),
            candidates: Some(vec![]),
            ms: Some(t0.elapsed().as_millis() as u64),
            more: Some(false),
            remaining: Some(0),
            ..Default::default()
        },
    );
}

#[derive(Debug, Clone, Serialize)]
pub struct UrlTestResult {
    pub url: String,
    pub ok: bool,
    pub ms: u64,
    pub status: u16,
    #[serde(rename = "cookieState")]
    pub cookie_state: String, // "ok" | "invalid" | "missing" | "na"
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceTestResult {
    #[serde(rename = "sourceId")]
    pub source_id: String,
    #[serde(rename = "viaProxy")]
    pub via_proxy: bool,
    pub results: Vec<UrlTestResult>,
}

/// 测试单个来源所有备用域名的连通性、延迟与 Cookie 状态
pub async fn test_source(source_id: &str) -> SourceTestResult {
    let cfg = load_config();
    let urls: Vec<String> = cfg
        .sources
        .into_iter()
        .find(|s| s.id == source_id)
        .map(|s| s.urls)
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .collect();

    let proxy_info = detect_system_proxy();
    let proxy_pair = if proxy_info.mode == "proxy" {
        match (&proxy_info.host, proxy_info.port) {
            (Some(h), Some(p)) => Some((h.clone(), p)),
            _ => None,
        }
    } else {
        None
    };
    let via_proxy = proxy_pair.is_some();
    let needs_proxy = matches!(source_id, "javbus" | "ltxlib" | "javdb" | "missav");
    let cookie = source_cookie(source_id);
    let cookie_opt = if cookie.is_empty() {
        None
    } else {
        Some(cookie.as_str())
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let http = match HttpClient::new(proxy_pair.as_ref(), cancelled) {
        Ok(c) => c,
        Err(e) => {
            return SourceTestResult {
                source_id: source_id.to_string(),
                via_proxy,
                results: vec![UrlTestResult {
                    url: urls.first().cloned().unwrap_or_default(),
                    ok: false,
                    ms: 0,
                    status: 0,
                    cookie_state: "na".to_string(),
                    note: e.reason,
                }],
            }
        }
    };

    let mut results = Vec::new();
    for base in urls {
        let probe_url = format!("{}/", base);
        let t0 = Instant::now();
        match http.get_with_retry(&probe_url, cookie_opt, &[], 12000, 0).await {
            Ok(res) => {
                let ms = t0.elapsed().as_millis() as u64;
                if cf_challenge(&res) {
                    if source_id == "missav" {
                        results.push(UrlTestResult {
                            url: base,
                            ok: true,
                            ms,
                            status: res.status,
                            cookie_state: "na".to_string(),
                            note: "域名可达 · 触发 Cloudflare 防护（搜索时自动提供浏览器直达链接）"
                                .to_string(),
                        });
                    } else {
                        results.push(UrlTestResult {
                            url: base,
                            ok: false,
                            ms,
                            status: res.status,
                            cookie_state: "invalid".to_string(),
                            note: "触发 Cloudflare 人机验证（需重新验证或稍后再试）".to_string(),
                        });
                    }
                    continue;
                }
                if source_id == "javdb" {
                    if res.status == 200 {
                        let (cs, note) = if cookie.is_empty() {
                            ("missing", "域名可达，未设置登录 Cookie（FC2 详情页需登录后看磁力）")
                        } else {
                            ("ok", "连通正常 · 已配置登录 Cookie")
                        };
                        results.push(UrlTestResult {
                            url: base,
                            ok: true,
                            ms,
                            status: res.status,
                            cookie_state: cs.to_string(),
                            note: note.to_string(),
                        });
                    } else {
                        results.push(UrlTestResult {
                            url: base,
                            ok: false,
                            ms,
                            status: res.status,
                            cookie_state: "na".to_string(),
                            note: format!("返回 HTTP {}", res.status),
                        });
                    }
                } else if source_id == "javbus" {
                    if cookie.is_empty() {
                        results.push(UrlTestResult {
                            url: base,
                            ok: true,
                            ms,
                            status: res.status,
                            cookie_state: "missing".to_string(),
                            note: "域名可达，但未设置 Cookie".to_string(),
                        });
                    } else if is_verify_response(&res) {
                        results.push(UrlTestResult {
                            url: base,
                            ok: false,
                            ms,
                            status: res.status,
                            cookie_state: "invalid".to_string(),
                            note: "域名可达，但 Cookie 已失效（需重新验证）".to_string(),
                        });
                    } else if res.status == 200 {
                        results.push(UrlTestResult {
                            url: base,
                            ok: true,
                            ms,
                            status: res.status,
                            cookie_state: "ok".to_string(),
                            note: "连通正常 · Cookie 有效".to_string(),
                        });
                    } else {
                        results.push(UrlTestResult {
                            url: base,
                            ok: false,
                            ms,
                            status: res.status,
                            cookie_state: "na".to_string(),
                            note: format!("返回 HTTP {}", res.status),
                        });
                    }
                } else if source_id == "ltxlib" {
                    if res.status == 200 {
                        let (cs, note) = if cookie.is_empty() {
                            ("missing", "域名可达，但未设置 Cookie（ltx_pass）")
                        } else {
                            ("ok", "连通正常 · 已配置 ltx_pass")
                        };
                        results.push(UrlTestResult {
                            url: base,
                            ok: true,
                            ms,
                            status: res.status,
                            cookie_state: cs.to_string(),
                            note: note.to_string(),
                        });
                    } else {
                        results.push(UrlTestResult {
                            url: base,
                            ok: false,
                            ms,
                            status: res.status,
                            cookie_state: "na".to_string(),
                            note: format!("返回 HTTP {}", res.status),
                        });
                    }
                } else {
                    let ok = res.status >= 200 && res.status < 400;
                    results.push(UrlTestResult {
                        url: base,
                        ok,
                        ms,
                        status: res.status,
                        cookie_state: "na".to_string(),
                        note: if ok {
                            "连通正常".to_string()
                        } else {
                            format!("返回 HTTP {}", res.status)
                        },
                    });
                }
            }
            Err(e) => {
                let ms = t0.elapsed().as_millis() as u64;
                let note = if needs_proxy && !via_proxy {
                    format!("{}（该站点需开启系统代理）", e.reason)
                } else {
                    e.reason
                };
                results.push(UrlTestResult {
                    url: base,
                    ok: false,
                    ms,
                    status: 0,
                    cookie_state: "na".to_string(),
                    note,
                });
            }
        }
    }

    SourceTestResult {
        source_id: source_id.to_string(),
        via_proxy,
        results,
    }
}
