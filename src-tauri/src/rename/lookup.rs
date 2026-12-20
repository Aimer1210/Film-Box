//! 在线查演员：复用「视频下载」已保存的 JavBus 镜像地址与 Cookie（`http.rs` + `config.rs`）。
//!
//! - 系统代理自动探测，请求支持取消
//! - Cookie 只发给与本次使用的镜像站**同主机**的地址
//! - 遇到年龄验证页（driver-verify）立即停下，提示去
//!   「视频下载 → 来源 → JavBus → 内置窗口验证」登录一次（两处共享 Cookie）
//! - 解析规则：无署名演员 → 素人；多人合演全部列出；译名交给本地译名库

use super::{actor_db, data_dir, resolve_code, ResolveInput, ResolvedCode};
use crate::http::{detect_system_proxy, HttpClient};
use crate::parse::{
    decode_entities, is_verify_response, no_comments, norm_code, parse_javbus_movie,
    parse_javbus_search, strip_tags,
};
use regex::Regex;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const NO_COOKIE_HINT: &str = "尚未设置 JavBus Cookie：请到「视频下载 → 来源 → JavBus」粘贴，或用内置窗口验证一次";
const AUTH_HINT: &str = "JavBus 要求年龄验证：请到「视频下载 → 来源 → JavBus → 内置窗口验证」登录一次，两处共享 Cookie";
/// 相邻两个番号请求之间的间隔，避免连续请求触发站点限制
const REQUEST_INTERVAL: Duration = Duration::from_millis(450);

static RE_STAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/star/[^>]+>([^<]+)</a>").unwrap());
static RE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<span class="header">([^<]*)</span>"#).unwrap());
static RE_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:19|20)\d{2}[-/.](\d{1,2})[-/.](\d{1,2})").unwrap());

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupProgress {
    pub done: usize,
    pub total: usize,
    pub code: String,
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

enum Fetched {
    Found(String),
    Auth,
    Cancelled,
    Failed(String),
}

/// 取番号的影片页：先按 `/{番号}` 直取，404 时走站内搜索取精确匹配；逐个镜像尝试
async fn fetch_movie(http: &HttpClient, urls: &[String], cookie: &str, code: &str) -> Fetched {
    let mut last_err = String::from("未知错误");
    for base in urls {
        let base = base.trim_end_matches('/');
        let referer = format!("{}/", base);
        let url = format!("{}/{}", base, urlencoding::encode(code));
        let res = match http
            .get_with_retry(&url, cookie_for(base, &url, cookie), &[("Referer", &referer)], 25000, 1)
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
            .get_with_retry(&s_url, cookie_for(base, &s_url, cookie), &[("Referer", &referer)], 25000, 1)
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
            .get_with_retry(&p_url, cookie_for(base, &p_url, cookie), &[("Referer", &referer)], 25000, 1)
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

/// 批量查演员与发行日期。逐个番号请求，每完成一个发一次 `rename-lookup` 进度事件；
/// 取消标志与执行改名共用同一个任务槽位
pub async fn run(app: &AppHandle, cancel: Arc<AtomicBool>, codes: Vec<String>) -> LookupResult {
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

    let cfg = crate::config::load_config();
    let cookie = crate::config::source_cookie("javbus");
    if cookie.is_empty() {
        out.kind = "nocookie".to_string();
        out.reason = NO_COOKIE_HINT.to_string();
        return out;
    }
    let urls = javbus_urls(&cfg);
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
    for (idx, code) in list.iter().enumerate() {
        let _ = app.emit(
            "rename-lookup",
            LookupProgress {
                done: idx,
                total,
                code: code.clone(),
            },
        );
        if cancel.load(Ordering::Relaxed) {
            out.kind = "cancelled".to_string();
            out.reason = "已取消".to_string();
            break;
        }
        if idx > 0 {
            tokio::time::sleep(REQUEST_INTERVAL).await;
        }
        match fetch_movie(&http, &urls, &cookie, code).await {
            Fetched::Found(html) => {
                let release_date = parse_release_date(&html);
                let ja_actors = parse_cast(&html);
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
            }
            Fetched::Auth => {
                out.items.push(LookupItem {
                    code: code.clone(),
                    ok: false,
                    release_date: String::new(),
                    ja_actors: Vec::new(),
                    reason: AUTH_HINT.to_string(),
                });
                // Cookie 已失效：后面的番号一定会撞同一堵墙，直接停下
                out.kind = "auth".to_string();
                out.reason = AUTH_HINT.to_string();
                break;
            }
            Fetched::Cancelled => {
                out.kind = "cancelled".to_string();
                out.reason = "已取消".to_string();
                break;
            }
            Fetched::Failed(mut reason) => {
                if !out.via_proxy {
                    reason.push_str("（JavBus 通常需要代理，请确认系统代理已开启）");
                }
                out.items.push(LookupItem {
                    code: code.clone(),
                    ok: false,
                    release_date: String::new(),
                    ja_actors: Vec::new(),
                    reason,
                });
            }
        }
    }
    let _ = app.emit(
        "rename-lookup",
        LookupProgress {
            done: total,
            total,
            code: String::new(),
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
}
