//! 在线查演员：复用「视频下载」已保存的镜像地址与 Cookie（`http.rs` + `config.rs`）。
//!
//! - 传统 JAV 支持 JavDB / JavBus 切换与兜底（默认 JavDB 优先，失败时回退 JavBus）；FC2 编号始终走 JavDB（仅提取女性演员）
//! - 系统代理自动探测，请求支持取消
//! - Cookie 只发给与本次使用的镜像站**同主机**的地址
//! - 遇到验证页 / 登录墙立即停下该数据源并尝试回退源（如有），最终提示去
//!   「视频下载 → 来源」完成内置窗口验证（两处共享 Cookie）
//! - 解析规则：JAV 无署名演员 → 素人；FC2 无标注演员 → 保持原番号；多人合演全部列出；译名交给本地译名库

use super::{actor_db, data_dir, resolve_code, ResolveInput, ResolvedCode};
use crate::http::{detect_system_proxy, HttpClient};
use crate::parse::{
    cf_challenge, decode_entities, extract_fc2_digits, is_javdb_login_page, is_verify_response,
    no_comments, norm_code, parse_javbus_movie, parse_javbus_search, parse_javdb_search,
    strip_tags,
};
use regex::Regex;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tauri::{AppHandle, Emitter};

const NO_COOKIE_HINT: &str = "尚未设置 JavBus Cookie：请到「视频下载 → 来源 → JavBus」粘贴，或用内置窗口验证一次";
const AUTH_HINT: &str = "JavBus 要求年龄验证：请到「视频下载 → 来源 → JavBus → 内置窗口验证」登录一次，两处共享 Cookie";
const JAVDB_NO_COOKIE_HINT: &str = "尚未设置 JavDB Cookie：请到「视频下载 → 来源 → JavDB → 内置窗口验证」登录一次（两处共享 Cookie）";
const JAVDB_AUTH_HINT: &str = "JavDB 登录 Cookie 已失效：请到「视频下载 → 来源 → JavDB → 内置窗口验证」重新登录一次，两处共享 Cookie";
const BOTH_NO_COOKIE_HINT: &str = "尚未设置 JavBus 和 JavDB Cookie：请到「视频下载 → 来源」完成验证";
/// 相邻两个番号请求之间的间隔（毫秒），避免连续请求触发站点限制
const REQUEST_INTERVAL_MS: u64 = 450;

pub const DEFAULT_LOOKUP_SOURCE: &str = "javdb_first";

pub fn normalize_lookup_source(raw: &str) -> &'static str {
    match raw.trim() {
        "javdb_first" => "javdb_first",
        "javbus_first" => "javbus_first",
        "javdb_only" => "javdb_only",
        "javbus_only" => "javbus_only",
        _ => DEFAULT_LOOKUP_SOURCE,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Site {
    JavDb,
    JavBus,
}

impl Site {
    fn label(self) -> &'static str {
        match self {
            Site::JavDb => "JavDB",
            Site::JavBus => "JavBus",
        }
    }
}

fn source_plan(is_fc2: bool, lookup_source: &str) -> Vec<Site> {
    if is_fc2 {
        return vec![Site::JavDb];
    }
    match normalize_lookup_source(lookup_source) {
        "javbus_first" => vec![Site::JavBus, Site::JavDb],
        "javdb_only" => vec![Site::JavDb],
        "javbus_only" => vec![Site::JavBus],
        _ => vec![Site::JavDb, Site::JavBus],
    }
}

static RE_STAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/star/[^>]+>([^<]+)</a>").unwrap());
static RE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<span class="header">([^<]*)</span>"#).unwrap());
static RE_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:19|20)\d{2}[-/.](\d{1,2})[-/.](\d{1,2})").unwrap());
static RE_JAVDB_PANEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<div\s+class="panel-block[^"]*">(.*?)</div>"#).unwrap());
static RE_JAVDB_STRONG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<strong[^>]*>(.*?)</strong>").unwrap());
static RE_JAVDB_ACTOR_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a([^>]*href=["']/actors/[^"']+["'][^>]*)>(.*?)</a>"#).unwrap()
});

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupProgress {
    pub done: usize,
    pub total: usize,
    pub code: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupItem {
    pub code: String,
    pub ok: bool,
    pub release_date: String,
    pub ja_actors: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupResult {
    /// "" | "nocookie" | "auth" | "cancelled" | "error"
    pub kind: String,
    pub reason: String,
    /// 已处理到的番号；中途停下时，之后的番号不在列表里
    pub items: Vec<LookupItem>,
    /// 查成功的番号已按本地译名库解析好的结果
    pub resolved: Vec<ResolvedCode>,
    pub via_proxy: bool,
}

/// JavBus 镜像地址：取「视频下载」里保存的，没配置就用内置默认
pub fn javbus_urls(cfg: &crate::config::AppConfig) -> Vec<String> {
    let fallback = || vec!["https://www.javbus.com".to_string()];
    cfg.sources
        .iter()
        .find(|s| s.id == "javbus")
        .map(|s| {
            if s.urls.is_empty() {
                fallback()
            } else {
                s.urls.clone()
            }
        })
        .unwrap_or_else(fallback)
}

/// JavDB 镜像地址：取「视频下载」里保存的，没配置就用内置默认
pub fn javdb_urls(cfg: &crate::config::AppConfig) -> Vec<String> {
    let fallback = || vec!["https://javdb.com".to_string()];
    cfg.sources
        .iter()
        .find(|s| s.id == "javdb")
        .map(|s| {
            if s.urls.is_empty() {
                fallback()
            } else {
                s.urls.clone()
            }
        })
        .unwrap_or_else(fallback)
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

/// Cookie 只发给与本来源本次使用的镜像站（`base`）同主机的地址。
/// 详情页地址由页面内容拼出，站点被劫持或页面被注入时可能指向别的主机，这时不能带上登录态
fn cookie_for<'c>(base: &str, url: &'c str, cookie: &'c str) -> Option<&'c str> {
    if cookie.is_empty() {
        return None;
    }
    let host = |raw: &str| {
        url::Url::parse(raw)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
    };
    match (host(base), host(url)) {
        (Some(b), Some(u)) if b == u => Some(cookie),
        _ => None,
    }
}

/// 去重、转大写、去空白
pub fn normalize_codes(codes: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in codes {
        let c = raw.trim().to_ascii_uppercase();
        if !c.is_empty() && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// 影片页里的署名演员（按页面署名顺序，去重）
pub fn parse_cast(html: &str) -> Vec<String> {
    let html = no_comments(html);
    let mut out: Vec<String> = Vec::new();
    for cap in RE_STAR.captures_iter(&html) {
        let name = decode_entities(cap[1].trim());
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// 发行日期（`YYYY-MM-DD`）。信息栏的表头可能是繁中 / 简中 / 英文 / 日文，按关键词认
pub fn parse_release_date(html: &str) -> String {
    for cap in RE_HEADER.captures_iter(html) {
        let head = decode_entities(&cap[1]);
        let low = head.to_ascii_lowercase();
        if !(head.contains("日期") || head.contains("発売日") || low.contains("date")) {
            continue;
        }
        // 只看同一个 <p> 里、表头之后的一小段
        let after = &html[cap.get(0).unwrap().end()..];
        let window: String = after.chars().take(160).collect();
        let text = strip_tags(window.split("</p>").next().unwrap_or(""));
        if let Some(d) = RE_DATE.captures(&text) {
            let (m, day) = (d[1].parse::<u32>().unwrap_or(0), d[2].parse::<u32>().unwrap_or(0));
            if (1..=12).contains(&m) && (1..=31).contains(&day) {
                return format!("{}-{:02}-{:02}", &d[0][..4], m, day);
            }
        }
    }
    String::new()
}

/// JavDB 详情页里的女性演员（过滤男优，按页面顺序去重）
pub fn parse_javdb_cast(html: &str) -> Vec<String> {
    let h = no_comments(html);
    let mut out = Vec::new();
    for pcap in RE_JAVDB_PANEL.captures_iter(&h) {
        let inner = &pcap[1];
        let Some(scap) = RE_JAVDB_STRONG.captures(inner) else {
            continue;
        };
        let label = decode_entities(&strip_tags(&scap[1]));
        let label_low = label.to_ascii_lowercase();
        if !(label.contains("演員") || label.contains("演员") || label_low.contains("actor")) {
            continue;
        }
        let after = &inner[scap.get(0).unwrap().end()..];
        for acap in RE_JAVDB_ACTOR_LINK.captures_iter(after) {
            let attrs_low = acap[1].to_ascii_lowercase();
            if attrs_low.contains("actor-male") {
                continue;
            }
            let tail_start = acap.get(0).unwrap().end();
            let rest = &after[tail_start..];
            let tail = rest.split("<a").next().unwrap_or(rest);
            if tail.to_ascii_lowercase().contains("symbol male") || tail.contains('♂') {
                continue;
            }
            let name = decode_entities(&strip_tags(&acap[2])).trim().to_string();
            if name.is_empty() || name.eq_ignore_ascii_case("n/a") {
                continue;
            }
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// JavDB 详情页里的发行日期（`YYYY-MM-DD`）
pub fn parse_javdb_release_date(html: &str) -> String {
    let h = no_comments(html);
    for pcap in RE_JAVDB_PANEL.captures_iter(&h) {
        let inner = &pcap[1];
        let Some(scap) = RE_JAVDB_STRONG.captures(inner) else {
            continue;
        };
        let label = decode_entities(&strip_tags(&scap[1]));
        let label_low = label.to_ascii_lowercase();
        if !(label.contains("日期") || label.contains("発売日") || label_low.contains("date")) {
            continue;
        }
        let after = &inner[scap.get(0).unwrap().end()..];
        let text = strip_tags(after);
        if let Some(d) = RE_DATE.captures(&text) {
            let (m, day) = (
                d[1].parse::<u32>().unwrap_or(0),
                d[2].parse::<u32>().unwrap_or(0),
            );
            if (1..=12).contains(&m) && (1..=31).contains(&day) {
                return format!("{}-{:02}-{:02}", &d[0][..4], m, day);
            }
        }
    }
    String::new()
}

enum Fetched {
    Found(String),
    Auth,
    Cancelled,
    Failed(String),
}

fn find_javdb_hit<'a>(
    items: &'a [crate::parse::JavDbSearchItem],
    code: &str,
) -> Option<&'a crate::parse::JavDbSearchItem> {
    if let Some(digits) = extract_fc2_digits(code) {
        items
            .iter()
            .find(|it| extract_fc2_digits(&it.code).as_deref() == Some(digits.as_str()))
    } else {
        let target = norm_code(code);
        items.iter().find(|it| norm_code(&it.code) == target)
    }
}

/// 取番号的 JavDB 详情页：搜索（FC2 用 `FC2-数字`，JAV 用原番号）→ 精确匹配 → 抓取详情页
async fn fetch_javdb_movie(http: &HttpClient, urls: &[String], cookie: &str, code: &str) -> Fetched {
    let search_q = match extract_fc2_digits(code) {
        Some(digits) => format!("FC2-{}", digits),
        None => code.trim().to_string(),
    };
    if search_q.is_empty() {
        return Fetched::Failed("番号为空".to_string());
    }
    let cookie_hdr = if cookie.to_ascii_lowercase().contains("over18=") {
        cookie.to_string()
    } else if cookie.is_empty() {
        "over18=1".to_string()
    } else {
        format!("{}; over18=1", cookie)
    };
    let mut last_err = String::from("未知错误");

    for base in urls {
        let base = base.trim_end_matches('/');
        let referer = format!("{}/", base);
        let s_url = format!("{}/search?q={}&f=all", base, urlencoding::encode(&search_q));
        let sres = match http
            .get_with_retry(
                &s_url,
                cookie_for(base, &s_url, &cookie_hdr),
                &[("Referer", &referer)],
                20000,
                2,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.code == "ABORTED" {
                    return Fetched::Cancelled;
                }
                last_err = e.reason;
                continue;
            }
        };
        if cf_challenge(&sres) {
            last_err = "JavDB 触发 Cloudflare 验证，请稍后再试".to_string();
            continue;
        }
        if is_javdb_login_page(&sres) {
            return Fetched::Auth;
        }
        if sres.status != 200 {
            last_err = format!("JavDB 返回 HTTP {}", sres.status);
            continue;
        }
        let items = parse_javdb_search(&sres.text());
        let Some(hit) = find_javdb_hit(&items, code) else {
            return Fetched::Failed(if items.is_empty() {
                "JavDB 没有这个番号".to_string()
            } else {
                format!("JavDB 没有精确匹配（相近结果 {} 个）", items.len())
            });
        };

        if !http.sleep_cancellable(250).await {
            return Fetched::Cancelled;
        }

        let detail_url = abs_url(base, &hit.href);
        let dres = match http
            .get_with_retry(
                &detail_url,
                cookie_for(base, &detail_url, &cookie_hdr),
                &[("Referer", &s_url)],
                20000,
                2,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.code == "ABORTED" {
                    return Fetched::Cancelled;
                }
                last_err = e.reason;
                continue;
            }
        };
        if cf_challenge(&dres) {
            last_err = "JavDB 触发 Cloudflare 验证，请稍后再试".to_string();
            continue;
        }
        if is_javdb_login_page(&dres) {
            return Fetched::Auth;
        }
        if dres.status != 200 {
            last_err = format!("JavDB 详情页返回 HTTP {}", dres.status);
            continue;
        }
        return Fetched::Found(dres.text());
    }
    Fetched::Failed(last_err)
}

/// 取番号的影片页：先按 `/{番号}` 直取，404 时走站内搜索取精确匹配；逐个镜像尝试
async fn fetch_movie(http: &HttpClient, urls: &[String], cookie: &str, code: &str) -> Fetched {
    let mut last_err = String::from("未知错误");
    for base in urls {
        let base = base.trim_end_matches('/');
        let referer = format!("{}/", base);
        let url = format!("{}/{}", base, urlencoding::encode(code));
        let res = match http
            .get_with_retry(&url, cookie_for(base, &url, cookie), &[("Referer", &referer)], 25000, 2)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.code == "ABORTED" {
                    return Fetched::Cancelled;
                }
                last_err = e.reason;
                continue;
            }
        };
        if is_verify_response(&res) {
            return Fetched::Auth;
        }
        if res.status == 200 {
            let html = res.text();
            if parse_javbus_movie(&html).is_some() {
                return Fetched::Found(html);
            }
            last_err = "影片页结构可能变了（没找到影片编号）".to_string();
            continue;
        }
        if res.status != 404 {
            last_err = format!("站点返回 HTTP {}", res.status);
            continue;
        }
        let s_url = format!("{}/search/{}", base, urlencoding::encode(code));
        let sres = match http
            .get_with_retry(&s_url, cookie_for(base, &s_url, cookie), &[("Referer", &referer)], 25000, 2)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.code == "ABORTED" {
                    return Fetched::Cancelled;
                }
                last_err = e.reason;
                continue;
            }
        };
        if is_verify_response(&sres) {
            return Fetched::Auth;
        }
        if sres.status != 200 {
            last_err = format!("站点返回 HTTP {}", sres.status);
            continue;
        }
        let codes = parse_javbus_search(&sres.text());
        let Some(hit) = codes.iter().find(|c| norm_code(c) == norm_code(code)) else {
            last_err = if codes.is_empty() {
                "JavBus 没有这个番号".to_string()
            } else {
                format!("没有精确匹配（相近结果 {} 个）", codes.len())
            };
            continue;
        };
        let p_url = format!("{}/{}", base, urlencoding::encode(hit));
        match http
            .get_with_retry(&p_url, cookie_for(base, &p_url, cookie), &[("Referer", &referer)], 25000, 2)
            .await
        {
            Ok(p) => {
                if is_verify_response(&p) {
                    return Fetched::Auth;
                }
                let html = p.text();
                if p.status == 200 && parse_javbus_movie(&html).is_some() {
                    return Fetched::Found(html);
                }
                last_err = "影片页结构可能变了（没找到影片编号）".to_string();
            }
            Err(e) => {
                if e.code == "ABORTED" {
                    return Fetched::Cancelled;
                }
                last_err = e.reason;
            }
        }
    }
    Fetched::Failed(last_err)
}

fn with_site_prefix(site: Site, reason: &str) -> String {
    let label = site.label();
    if reason.contains(label) {
        reason.to_string()
    } else {
        format!("{}: {}", label, reason)
    }
}

async fn fetch_site(
    site: Site,
    http: &HttpClient,
    javdb_urls: &[String],
    javbus_urls: &[String],
    cookie: &str,
    code: &str,
) -> Fetched {
    match site {
        Site::JavDb => fetch_javdb_movie(http, javdb_urls, cookie, code).await,
        Site::JavBus => fetch_movie(http, javbus_urls, cookie, code).await,
    }
}

fn parse_site_html(site: Site, html: &str) -> (String, Vec<String>) {
    match site {
        Site::JavDb => (parse_javdb_release_date(html), parse_javdb_cast(html)),
        Site::JavBus => (parse_release_date(html), parse_cast(html)),
    }
}

/// 批量查演员与发行日期：JAV 按 `lookup_source` 决定 JavDB / JavBus 顺序与回退，FC2 始终走 JavDB。
/// 逐个番号请求，每完成一次站点尝试发一次 `rename-lookup` 进度事件；
/// 取消标志与执行改名共用同一个任务槽位
pub async fn run(
    app: &AppHandle,
    cancel: Arc<AtomicBool>,
    codes: Vec<String>,
    lookup_source: &str,
) -> LookupResult {
    let list = normalize_codes(&codes);
    let mut out = LookupResult {
        kind: String::new(),
        reason: String::new(),
        items: Vec::new(),
        resolved: Vec::new(),
        via_proxy: false,
    };
    if list.is_empty() {
        return out;
    }

    let strategy = normalize_lookup_source(lookup_source);
    let cfg = crate::config::load_config();
    let javbus_cookie = crate::config::source_cookie("javbus");
    let javdb_cookie = crate::config::source_cookie("javdb");

    let has_cookie_for = |site: Site| -> bool {
        match site {
            Site::JavDb => !javdb_cookie.is_empty(),
            Site::JavBus => !javbus_cookie.is_empty(),
        }
    };

    let mut needs_javdb = false;
    let mut needs_javbus = false;
    let mut any_code_has_cookie = false;
    for code in &list {
        let plan = source_plan(extract_fc2_digits(code).is_some(), strategy);
        for &site in &plan {
            match site {
                Site::JavDb => needs_javdb = true,
                Site::JavBus => needs_javbus = true,
            }
            if has_cookie_for(site) {
                any_code_has_cookie = true;
            }
        }
    }

    if !any_code_has_cookie {
        out.kind = "nocookie".to_string();
        out.reason = match (needs_javbus, needs_javdb) {
            (true, true) => BOTH_NO_COOKIE_HINT.to_string(),
            (false, true) => JAVDB_NO_COOKIE_HINT.to_string(),
            _ => NO_COOKIE_HINT.to_string(),
        };
        return out;
    }

    let javbus_urls = javbus_urls(&cfg);
    let javdb_urls = javdb_urls(&cfg);
    let proxy = detect_system_proxy();
    let proxy_pair = if proxy.mode == "proxy" {
        proxy.host.zip(proxy.port)
    } else {
        None
    };
    out.via_proxy = proxy_pair.is_some();
    let http = match HttpClient::new(proxy_pair.as_ref(), cancel.clone()) {
        Ok(h) => h,
        Err(e) => {
            out.kind = "error".to_string();
            out.reason = e.reason;
            return out;
        }
    };

    let db = actor_db::load(&data_dir());
    let total = list.len();
    let mut javbus_auth_failed = false;
    let mut javdb_auth_failed = false;
    let mut auth_reasons: Vec<&'static str> = Vec::new();

    for (idx, code) in list.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            out.kind = "cancelled".to_string();
            out.reason = "已取消".to_string();
            break;
        }
        if idx > 0 && !http.sleep_cancellable(REQUEST_INTERVAL_MS).await {
            out.kind = "cancelled".to_string();
            out.reason = "已取消".to_string();
            break;
        }

        let is_fc2 = extract_fc2_digits(code).is_some();
        let plan = source_plan(is_fc2, strategy);
        let single_site = plan.len() == 1;
        let mut found = false;
        let mut errs: Vec<String> = Vec::new();
        let mut failed_sites: Vec<&'static str> = Vec::new();
        let mut missing_cookie_hint: Option<&'static str> = None;

        for &site in &plan {
            if cancel.load(Ordering::Relaxed) {
                out.kind = "cancelled".to_string();
                out.reason = "已取消".to_string();
                break;
            }
            let _ = app.emit(
                "rename-lookup",
                LookupProgress {
                    done: idx,
                    total,
                    code: code.clone(),
                    source: site.label().to_string(),
                },
            );

            let (cookie, no_cookie_hint, short_no_cookie, auth_hint, short_auth, auth_failed) =
                match site {
                    Site::JavDb => (
                        javdb_cookie.as_str(),
                        JAVDB_NO_COOKIE_HINT,
                        "JavDB 未设置 Cookie",
                        JAVDB_AUTH_HINT,
                        "JavDB 登录 Cookie 已失效",
                        javdb_auth_failed,
                    ),
                    Site::JavBus => (
                        javbus_cookie.as_str(),
                        NO_COOKIE_HINT,
                        "JavBus 未设置 Cookie",
                        AUTH_HINT,
                        "JavBus 要求年龄验证",
                        javbus_auth_failed,
                    ),
                };

            if cookie.is_empty() {
                missing_cookie_hint.get_or_insert(no_cookie_hint);
                errs.push(if single_site { no_cookie_hint } else { short_no_cookie }.to_string());
                continue;
            }
            if auth_failed {
                errs.push(if single_site { auth_hint } else { short_auth }.to_string());
                continue;
            }

            match fetch_site(site, &http, &javdb_urls, &javbus_urls, cookie, code).await {
                Fetched::Found(html) => {
                    let (release_date, ja_actors) = parse_site_html(site, &html);
                    out.items.push(LookupItem {
                        code: code.clone(),
                        ok: true,
                        release_date: release_date.clone(),
                        ja_actors: ja_actors.clone(),
                        reason: String::new(),
                    });
                    out.resolved.push(resolve_code(
                        &ResolveInput {
                            code: code.clone(),
                            release_date,
                            ja_actors,
                        },
                        &db,
                    ));
                    found = true;
                    break;
                }
                Fetched::Auth => {
                    match site {
                        Site::JavDb => javdb_auth_failed = true,
                        Site::JavBus => javbus_auth_failed = true,
                    }
                    if !auth_reasons.contains(&auth_hint) {
                        auth_reasons.push(auth_hint);
                    }
                    errs.push(if single_site { auth_hint } else { short_auth }.to_string());
                }
                Fetched::Cancelled => {
                    out.kind = "cancelled".to_string();
                    out.reason = "已取消".to_string();
                    break;
                }
                Fetched::Failed(reason) => {
                    failed_sites.push(site.label());
                    errs.push(if single_site {
                        reason
                    } else {
                        with_site_prefix(site, &reason)
                    });
                }
            }
        }

        if out.kind == "cancelled" {
            break;
        }
        if !found {
            let mut reason = errs.join("；");
            if !out.via_proxy && !failed_sites.is_empty() {
                reason.push_str(&format!(
                    "（{} 通常需要代理，请确认系统代理已开启）",
                    failed_sites.join(" / ")
                ));
            }
            if plan.iter().all(|s| !has_cookie_for(*s)) {
                if let Some(hint) = missing_cookie_hint {
                    if out.kind.is_empty() {
                        out.kind = "nocookie".to_string();
                        out.reason = hint.to_string();
                    }
                }
            }
            out.items.push(LookupItem {
                code: code.clone(),
                ok: false,
                release_date: String::new(),
                ja_actors: Vec::new(),
                reason,
            });
        }

        if (javdb_auth_failed || javbus_auth_failed)
            && !list[idx + 1..].iter().any(|rem| {
                source_plan(extract_fc2_digits(rem).is_some(), strategy)
                    .into_iter()
                    .any(|site| match site {
                        Site::JavDb => !javdb_cookie.is_empty() && !javdb_auth_failed,
                        Site::JavBus => !javbus_cookie.is_empty() && !javbus_auth_failed,
                    })
            })
        {
            break;
        }
    }

    if !auth_reasons.is_empty() && out.kind != "cancelled" {
        out.kind = "auth".to_string();
        out.reason = auth_reasons.join("；");
    }

    let _ = app.emit(
        "rename-lookup",
        LookupProgress {
            done: total,
            total,
            code: String::new(),
            source: String::new(),
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<html><head><title>ABF-017 示例</title></head><body>
<script>var gid = 47401234; var img = 'https://pics.example/a.jpg'; var uc = 0; var lang = 'zh';</script>
<div class="col-md-3 info">
<p><span class="header">識別碼:</span> ABF-017</p>
<p><span class="header">發行日期:</span> 2020-01-13</p>
<p><span class="header">長度:</span> 120分鐘</p>
<p><span class="header">導演:</span> <a href="https://www.javbus.com/director/abc">某人</a></p>
</div>
<!-- 女優 -->
<div class="star-name"><a href="https://www.javbus.com/star/2Qy" title="楓カレン">楓カレン</a></div>
<a class="avatar-box" href="https://www.javbus.com/star/2Qy" title="楓カレン"><img src="https://www.javbus.com/pics/actor/2Qy.jpg" alt="楓カレン"></a>
<div class="star-name"><a href="https://www.javbus.com/star/m54">林ゆな</a></div>
</body></html>"#;

    #[test]
    fn parse_cast_and_release_date() {
        assert_eq!(parse_cast(SAMPLE), vec!["楓カレン", "林ゆな"]);
        assert_eq!(parse_release_date(SAMPLE), "2020-01-13");
        assert!(parse_javbus_movie(SAMPLE).is_some());
    }

    #[test]
    fn release_date_header_languages_and_missing_values() {
        for head in ["發行日期:", "发行日期:", "Release Date:", "発売日:"] {
            let html = format!("<p><span class=\"header\">{}</span> 2023/7/5</p>", head);
            assert_eq!(parse_release_date(&html), "2023-07-05", "case: {}", head);
        }
        // 日期不在表头之后的同一个 <p> 里：不取
        assert_eq!(parse_release_date("<p><span class=\"header\">長度:</span> 120分鐘</p><p>2020-01-13</p>"), "");
        // 无效月份不取
        assert_eq!(parse_release_date("<p><span class=\"header\">發行日期:</span> 2020-13-01</p>"), "");
        // 素人作品：没有署名演员
        let no_star = r#"<script>var gid = 1;</script><p><span class="header">發行日期:</span> 2021-03-04</p>"#;
        assert!(parse_cast(no_star).is_empty());
        assert_eq!(parse_release_date(no_star), "2021-03-04");
    }

    #[test]
    fn cast_links_only_from_star_pages_and_entities_decoded() {
        // 导演 / 厂商链接不是演员；HTML 实体要还原；同一演员只列一次
        let html = r#"<a href="https://www.javbus.com/director/1">導演</a>
<a href="https://www.javbus.com/star/a">A &amp; B</a><a href="https://www.javbus.com/star/a">A &amp; B</a>"#;
        assert_eq!(parse_cast(html), vec!["A & B"]);
    }

    #[test]
    fn cookie_only_goes_to_the_same_host() {
        assert_eq!(cookie_for("https://www.javbus.com", "https://www.javbus.com/ABF-017", "sid=1"), Some("sid=1"));
        assert_eq!(cookie_for("https://JavBus.com", "https://javbus.com/ABF017", "sid=1"), Some("sid=1"));
        // 镜像站之间不是子域关系；被注入的地址不能带上登录态
        assert_eq!(cookie_for("https://www.javbus.com", "https://evil.example/ABF-017", "sid=1"), None);
        assert_eq!(cookie_for("https://www.javbus.com", "https://a.javbus.com/x", "sid=1"), None);
        assert_eq!(cookie_for("https://www.javbus.com", "https://javbus.com.evil.example/", "sid=1"), None);
        assert_eq!(cookie_for("https://www.javbus.com", "https://www.javbus.com/", ""), None);
        assert_eq!(cookie_for("https://www.javbus.com", "/ABF-017", "sid=1"), None);
    }

    #[test]
    fn javbus_urls_fall_back_to_builtin_and_codes_are_normalized() {
        let cfg = crate::config::default_config();
        assert_eq!(javbus_urls(&cfg), vec!["https://www.javbus.com"]);
        let mut cfg2 = cfg.clone();
        cfg2.sources.retain(|s| s.id != "javbus");
        assert_eq!(javbus_urls(&cfg2), vec!["https://www.javbus.com"]);

        assert_eq!(
            normalize_codes(&[" abf-017 ".to_string(), "ABF-017".to_string(), "midv186".to_string(), "".to_string()]),
            vec!["ABF-017", "MIDV186"]
        );
    }

    #[test]
    fn javdb_cast_filters_male_and_decodes_entities() {
        let real_fc2 = r#"
<div class="panel-block">
  <strong>日期:</strong> &nbsp;<span class="value">2023-01-26</span>
</div>
<div class="panel-block">
  <strong>演員:</strong> &nbsp;<span class="value">
    <a class="actor-female" href="/actors/xxKB">らんちゃん</a>
  </span>
</div>"#;
        assert_eq!(parse_javdb_cast(real_fc2), vec!["らんちゃん"]);
        assert_eq!(parse_javdb_release_date(real_fc2), "2023-01-26");

        let mixed = r#"
<div class="panel-block">
  <strong>演員:</strong>
  <span class="value">
    <a class="actor-female" href="/actors/f1">あみちゃん</a>
    <a class="actor-male" href="/actors/m1">男優A</a>
    <a href="/actors/f2">A &amp; B</a><strong class="symbol female">♀</strong>
    <a href="/actors/m2">男優B</a><strong class="symbol male">♂</strong>
    <a class="actor-female" href="/actors/f1">あみちゃん</a>
    <a href="/actors/na">N/A</a>
  </span>
</div>"#;
        assert_eq!(parse_javdb_cast(mixed), vec!["あみちゃん", "A & B"]);

        let classic_male = r#"
<div class="panel-block">
  <strong>演员:</strong>
  <span class="value">
    <a href="/actors/m1">太郎</a> ♂
    <a href="/actors/f1">花子</a> ♀
  </span>
</div>"#;
        assert_eq!(parse_javdb_cast(classic_male), vec!["花子"]);

        let no_actor = r#"
<div class="panel-block"><strong>賣家:</strong> <span class="value"><a href="/makers/abc">匿名男</a></span></div>
<div class="panel-block"><strong>演員:</strong> <span class="value">N/A</span></div>"#;
        assert!(parse_javdb_cast(no_actor).is_empty());
        assert!(parse_javdb_cast("<div>no panel</div>").is_empty());
    }

    #[test]
    fn javdb_release_date_and_urls_fallback() {
        for head in ["日期:", "發行日期:", "発売日:", "Release Date:"] {
            let html = format!(
                r#"<div class="panel-block"><strong>{}</strong> <span class="value">2024/3/9</span></div>"#,
                head
            );
            assert_eq!(parse_javdb_release_date(&html), "2024-03-09", "head: {}", head);
        }
        assert_eq!(
            parse_javdb_release_date(
                r#"<div class="panel-block"><strong>日期:</strong> <span class="value">2024-13-01</span></div>"#
            ),
            ""
        );

        let cfg = crate::config::default_config();
        assert_eq!(javdb_urls(&cfg), vec!["https://javdb.com"]);
        let mut cfg2 = cfg.clone();
        cfg2.sources.retain(|s| s.id != "javdb");
        assert_eq!(javdb_urls(&cfg2), vec!["https://javdb.com"]);
    }

    #[test]
    fn lookup_source_normalizes_and_builds_plan() {
        assert_eq!(normalize_lookup_source("javdb_first"), "javdb_first");
        assert_eq!(normalize_lookup_source(" javbus_first "), "javbus_first");
        assert_eq!(normalize_lookup_source("javdb_only"), "javdb_only");
        assert_eq!(normalize_lookup_source("javbus_only"), "javbus_only");
        assert_eq!(normalize_lookup_source("unknown"), "javdb_first");
        assert_eq!(normalize_lookup_source(""), "javdb_first");

        // 传统 JAV 按策略规划站点与回退顺序
        assert_eq!(source_plan(false, "javdb_first"), vec![Site::JavDb, Site::JavBus]);
        assert_eq!(source_plan(false, "javbus_first"), vec![Site::JavBus, Site::JavDb]);
        assert_eq!(source_plan(false, "javdb_only"), vec![Site::JavDb]);
        assert_eq!(source_plan(false, "javbus_only"), vec![Site::JavBus]);
        assert_eq!(source_plan(false, "weird"), vec![Site::JavDb, Site::JavBus]);

        // FC2 始终只走 JavDB
        for src in ["javdb_first", "javbus_first", "javdb_only", "javbus_only"] {
            assert_eq!(source_plan(true, src), vec![Site::JavDb], "fc2 src: {}", src);
        }
    }

    #[test]
    fn find_javdb_hit_matches_jav_and_fc2_precisely() {
        use crate::parse::JavDbSearchItem;
        let items = vec![
            JavDbSearchItem {
                href: "/v/1".into(),
                code: "SSIS-0010".into(),
                title: "prefix trap".into(),
            },
            JavDbSearchItem {
                href: "/v/2".into(),
                code: "ssis001".into(),
                title: "exact jav".into(),
            },
            JavDbSearchItem {
                href: "/v/3".into(),
                code: "FC2-PPV-3174072".into(),
                title: "exact fc2".into(),
            },
        ];

        // 普通 JAV 归一化精确匹配，不被 SSIS-0010 前缀误导
        let jav_hit = find_javdb_hit(&items, "SSIS-001").unwrap();
        assert_eq!(jav_hit.href, "/v/2");
        assert!(find_javdb_hit(&items, "SSIS-002").is_none());

        // FC2 提取数字匹配
        let fc2_hit = find_javdb_hit(&items, "FC2-3174072").unwrap();
        assert_eq!(fc2_hit.href, "/v/3");
        assert!(find_javdb_hit(&items, "FC2-9999999").is_none());
    }
}
