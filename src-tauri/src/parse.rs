use crate::http::HttpResponse;
use chrono::{TimeZone, Utc};
use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

pub const NON_QUALITY_TAGS: &[&str] = &["相近", "ed2k", "在线"];

// 每条搜索结果都会经过的正则：放到模块级只编译一次，不在每次调用时重新编译
static RE_LINK_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)btih:([0-9a-z]+)").unwrap());
static RE_MAGNET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^magnet:\?xt=urn:btih:[0-9a-z]{32,40}(&|$)").unwrap());
static RE_ED2K: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^ed2k://\|file\|[^|]+\|\d+\|[0-9a-f]{32}\|/?$").unwrap()
});
static RE_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([\d.]+)\s*(b|kb|kib|mb|mib|gb|gib|tb|tib)?").unwrap());
static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static RE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());
static RE_WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static RE_4K: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)4k|2160p|uhd").unwrap());
static RE_1080: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)1080p|fhd").unwrap());
static RE_SUB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)中文字幕|中字|字幕|chinese[ ._-]?sub").unwrap());
static RE_UNC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)无码|uncensored|破解|流出|leak").unwrap());
static RE_FC2_DIGITS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^fc2?(?:[\s._-]*ppv)?[\s._-]*(\d{5,8})$").unwrap());
static RE_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z][a-zA-Z0-9]*);").unwrap());
static RE_CF_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a([^>]*class="[^"]*__cf_email__[^"]*"[^>]*)>.*?</a>"#).unwrap()
});
static RE_CILI_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<li class="item".*?</li>"#).unwrap());
static RE_CILI_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a[^>]*class="link"[^>]*>"#).unwrap());
static RE_CILI_B: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<b[\s>]").unwrap());
static RE_CILI_MAG_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<input[^>]*\bid="input-magnet"[^>]*>"#).unwrap());
static RE_CILI_MAG_CLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<input[^>]*class="[^"]*input-magnet[^"]*"[^>]*>"#).unwrap());
static RE_CILI_META: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<dt[^>]*>(.*?)</dt>\s*<dd[^>]*>(.*?)</dd>").unwrap());
static RE_JB_GID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bvar\s+gid\s*=\s*(\d+)").unwrap());
static RE_JB_IMG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bvar\s+img\s*=\s*'([^']*)'").unwrap());
static RE_JB_UC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bvar\s+uc\s*=\s*(\d+)").unwrap());
static RE_JB_LANG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bvar\s+lang\s*=\s*'([^']*)'").unwrap());
static RE_JB_BOX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a([^>]*\bclass\s*=\s*"[^"]*\bmovie-box\b[^"]*"[^>]*)>"#).unwrap());
static RE_JB_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/([^/?#]+)/?(?:[?#].*)?$").unwrap());
static RE_TR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<tr[^>]*>").unwrap());
static RE_TD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<td[^>]*>").unwrap());
static RE_A_HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a([^>]*\bhref\s*=\s*"[^"]*"[^>]*)>"#).unwrap());
static RE_A_CUT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<a\b|</a>").unwrap());
static RE_AGE_GATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<title>\s*Age Verification").unwrap());
static RE_CF_CHALLENGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)challenge-platform|just a moment|cf_chl").unwrap());
static RE_JDB_LOGIN_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<title[^>]*>[^<]*(?:登入|登录|Sign\s*in|Login)[^<]*</title>").unwrap()
});
static RE_JDB_CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b([^>]*href=["'](/v/[^"'#?]+)["'][^>]*)>(.*?)</a>"#).unwrap()
});
static RE_JDB_STRONG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<strong[^>]*>(.*?)</strong>").unwrap());
static RE_JDB_ITEM_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<div\s+class="item\b[^"]*""#).unwrap());
static RE_JDB_MAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)href=["'](magnet:\?[^"']+)["']"#).unwrap());
static RE_JDB_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<span\s+class="name"[^>]*>(.*?)</span>"#).unwrap());
static RE_JDB_META: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<span\s+class="meta"[^>]*>(.*?)</span>"#).unwrap());
static RE_JDB_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<span\s+class="time"[^>]*>(.*?)</span>"#).unwrap());
static RE_JDB_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<span\s+class="tag[^"]*"[^>]*>(.*?)</span>"#).unwrap());
static RE_JDB_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(\d+(?:[.,]\d+)?\s*(?:TB|GB|MB|KB|B))").unwrap());
static RE_DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2}").unwrap());
static RE_HTML_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
static RE_LTX_INIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<script\b[^>]*\bid=["']?__LTX_INIT__["']?[^>]*>(.*?)</script>"#).unwrap()
});
static RE_ED2K_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^ed2k://\|file\|([^|]*)\|").unwrap());
static RE_DN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[?&]dn=([^&]*)").unwrap());
static RE_PCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)%[0-9a-f]{2}").unwrap());

static ATTR_RE_CACHE: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DIV_RE_CACHE: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Serialize)]
pub struct ResultRow {
    pub key: String,
    pub name: String,
    pub sub: String,
    pub link: String,
    pub state: String, // "pending" | "ready" | "failed"
    pub tags: Vec<String>,
    #[serde(rename = "sizeText")]
    pub size_text: String,
    pub size: u64,
    pub date: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CiliListItem {
    pub title: String,
    pub file: String,
    pub name: String,
    pub sub: String,
    pub exact: bool,
    pub tags: Vec<String>,
    pub size_text: String,
    pub size: u64,
    pub detail_path: String,
}

#[derive(Debug, Clone)]
pub struct CiliDetail {
    pub magnet: String,
    pub date: String,
    pub size_text: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct JavBusMovie {
    pub gid: String,
    pub img: String,
    pub uc: String,
    pub lang: String,
}

#[derive(Debug, Clone)]
pub struct JavBusMagnet {
    pub name: String,
    pub link: String,
    pub tags: Vec<String>,
    pub size_text: String,
    pub size: u64,
    pub date: String,
}

#[derive(Debug, Clone)]
pub struct JavDbSearchItem {
    pub href: String,
    pub code: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct JavDbMagnet {
    pub name: String,
    pub link: String,
    pub tags: Vec<String>,
    pub size_text: String,
    pub size: u64,
    pub date: String,
}

#[derive(Debug, Clone)]
pub struct LtxMoviePage {
    pub gated: bool,
    pub item: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct LtxResource {
    pub link: String,
    pub rtype: String,
    pub size: u64,
    pub added_at: i64,
    pub pending: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct LtxResourceStub {
    pub id: Option<String>,
    pub name: String,
    pub link: String,
    pub rtype: String,
    pub size: u64,
    pub added_at: i64,
    pub pending: bool,
}

pub fn norm_code(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// 若字符串为 FC / FC2 / FC2-PPV 番号（如 FC2-PPV-4513000、FC2-4513000、FC-4513000、FC2PPV4513000），
/// 提取其核心数字段（5~8 位）。
pub fn extract_fc2_digits(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(cap) = RE_FC2_DIGITS.captures(trimmed) {
        return Some(cap[1].to_string());
    }
    None
}

/// 将任意 FC2 变体番号（或纯 5~8 位数字）规范为 `FC2-PPV-{digits}`
pub fn normalize_fc2_code(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if let Some(digits) = extract_fc2_digits(trimmed) {
        return Some(format!("FC2-PPV-{}", digits));
    }
    if (5..=8).contains(&trimmed.len()) && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("FC2-PPV-{}", trimmed));
    }
    None
}

/// 生成给 Everything (`es.exe`) 用的正则（PCRE，支持负向前瞻）
pub fn code_regex_pcre(code: &str) -> String {
    if let Some(digits) = extract_fc2_digits(code) {
        return format!(
            r"\bfc2?[-_. ]*(?:ppv[-_. ]*)?{}(?![0-9])",
            regex::escape(&digits)
        );
    }
    #[derive(PartialEq)]
    enum Kind {
        Alnum,
        Lit,
    }
    let mut tokens: Vec<(Kind, String)> = Vec::new();
    let mut lit = String::new();
    for ch in code.chars() {
        if ch.is_ascii_alphanumeric() {
            if !lit.is_empty() {
                tokens.push((Kind::Lit, std::mem::take(&mut lit)));
            }
            tokens.push((Kind::Alnum, ch.to_string()));
        } else if !matches!(ch, '-' | '_' | '.' | ' ' | '\t' | '\r' | '\n') {
            lit.push(ch);
        }
    }
    if !lit.is_empty() {
        tokens.push((Kind::Lit, lit));
    }
    if !tokens.iter().any(|(k, _)| *k == Kind::Alnum) {
        return String::new();
    }
    let mut out = String::from(r"\b");
    for (i, (k, s)) in tokens.iter().enumerate() {
        if i > 0 && *k == Kind::Alnum && tokens[i - 1].0 == Kind::Alnum {
            out.push_str("-?");
        }
        out.push_str(&regex::escape(s));
    }
    out.push_str("(?![0-9])");
    out
}

/// 生成给 Rust `regex` 用的等价正则（无 lookahead，用 `(?:[^0-9]|$)` 代替）
pub fn code_regex_rust(code: &str) -> Option<Regex> {
    let pcre = code_regex_pcre(code);
    if pcre.is_empty() {
        return None;
    }
    let rust_pat = format!("(?i){}(?:[^0-9]|$)", pcre.trim_end_matches("(?![0-9])"));
    Regex::new(&rust_pat).ok()
}

pub fn link_key(link: &str) -> String {
    if let Some(cap) = RE_LINK_KEY.captures(link) {
        format!("btih:{}", cap[1].to_ascii_lowercase())
    } else {
        link.to_string()
    }
}

pub fn valid_magnet(link: &str) -> bool {
    RE_MAGNET.is_match(link)
}

pub fn valid_ed2k(link: &str) -> bool {
    RE_ED2K.is_match(link.trim())
}

pub fn parse_size(text: &str) -> u64 {
    let cleaned = text.replace(',', "");
    let Some(cap) = RE_SIZE.captures(&cleaned) else {
        return 0;
    };
    let n: f64 = match cap[1].parse::<f64>() {
        Ok(v) if v.is_finite() => v,
        _ => return 0,
    };
    let unit = cap
        .get(2)
        .map(|m| m.as_str().to_ascii_lowercase())
        .unwrap_or_else(|| "b".to_string());
    let mult: f64 = match unit.as_str() {
        "b" => 1.0,
        "kb" | "kib" => 1024.0,
        "mb" | "mib" => 1_048_576.0,
        "gb" | "gib" => 1_073_741_824.0,
        "tb" | "tib" => 1_099_511_627_776.0,
        _ => return 0,
    };
    (n * mult).round().max(0.0) as u64
}

pub fn bytes_text(n: u64) -> String {
    if n == 0 {
        return String::new();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut i = 0;
    let mut v = n as f64;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{:.0}{}", v, units[i])
    } else {
        format!("{:.2}{}", v, units[i])
    }
}

pub fn ms_to_date(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    // 使用本地偏移 +8 或 UTC 日期（与 JS Date 一致用本地时区）
    if let chrono::LocalResult::Single(dt) = chrono::Local.timestamp_millis_opt(ms) {
        return dt.format("%Y-%m-%d").to_string();
    }
    if let chrono::LocalResult::Single(dt) = Utc.timestamp_millis_opt(ms) {
        return dt.format("%Y-%m-%d").to_string();
    }
    String::new()
}

pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    RE_ENTITY
        .replace_all(s, |caps: &regex::Captures| {
        let ent = &caps[1];
        if let Some(rest) = ent.strip_prefix('#') {
            let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()
            } else {
                rest.parse::<u32>().ok()
            };
            if let Some(c) = code.and_then(char::from_u32) {
                return c.to_string();
            }
            return caps[0].to_string();
        }
        match ent {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => "\u{00a0}",
            "hellip" => "…",
            "mdash" => "—",
            "ndash" => "–",
            "middot" => "·",
            "copy" => "©",
            "times" => "×",
            _ => return caps[0].to_string(),
        }
        .to_string()
    })
    .into_owned()
}

pub fn no_comments(html: &str) -> String {
    RE_COMMENT.replace_all(html, "").into_owned()
}

pub fn strip_tags(html: &str) -> String {
    RE_TAG.replace_all(html, "").into_owned()
}

pub fn text_of(html: &str) -> String {
    let decoded = decode_entities(&strip_tags(html));
    RE_WS.replace_all(&decoded, " ").trim().to_string()
}

pub fn get_attr(open_tag: &str, name: &str) -> String {
    let key = name.to_ascii_lowercase();
    let re = {
        let mut cache = ATTR_RE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = cache.get(&key) {
            r.clone()
        } else {
            let pat = format!(
                r#"(?i)(?:^|\s){}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#,
                regex::escape(name)
            );
            let compiled = Regex::new(&pat).unwrap();
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(key, compiled.clone());
            compiled
        }
    };
    if let Some(cap) = re.captures(open_tag) {
        let raw = cap
            .get(1)
            .or_else(|| cap.get(2))
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        decode_entities(raw)
    } else {
        String::new()
    }
}

pub fn decode_cf_email(hex: &str) -> String {
    if hex.len() < 4 || hex.len() % 2 != 0 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return String::new();
    }
    let Ok(key) = u8::from_str_radix(&hex[0..2], 16) else {
        return String::new();
    };
    let mut bytes = Vec::with_capacity((hex.len() - 2) / 2);
    for i in (2..hex.len()).step_by(2) {
        if let Ok(b) = u8::from_str_radix(&hex[i..i + 2], 16) {
            bytes.push(b ^ key);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn restore_cf_emails(html: &str) -> String {
    RE_CF_EMAIL
        .replace_all(html, |caps: &regex::Captures| {
        let tag = format!("<a{}>", &caps[1]);
        let decoded = decode_cf_email(&get_attr(&tag, "data-cfemail"));
        if decoded.is_empty() {
            caps[0].to_string()
        } else {
            decoded
        }
    })
    .into_owned()
}

pub fn tags_from_name(name: &str) -> Vec<String> {
    let mut tags = Vec::new();

    if RE_4K.is_match(name) {
        tags.push("4K".to_string());
    } else if RE_1080.is_match(name) {
        tags.push("1080p".to_string());
    } else if name.contains("高清") {
        tags.push("高清".to_string());
    }
    if RE_SUB.is_match(name) {
        tags.push("字幕".to_string());
    }
    if RE_UNC.is_match(name) {
        tags.push("无码".to_string());
    }
    tags
}

pub fn quality_score(tags: &[String]) -> usize {
    tags.iter()
        .filter(|t| !NON_QUALITY_TAGS.contains(&t.as_str()))
        .count()
}

pub fn sort_by_mode<T, FTags, FSize>(items: &[T], sort: &str, get_tags: FTags, get_size: FSize) -> Vec<T>
where
    T: Clone,
    FTags: Fn(&T) -> &[String],
    FSize: Fn(&T) -> u64,
{
    let mut indexed: Vec<(usize, T)> = items.iter().cloned().enumerate().collect();
    match sort {
        "tags" => {
            indexed.sort_by(|(ia, a), (ib, b)| {
                let qa = quality_score(get_tags(a));
                let qb = quality_score(get_tags(b));
                qb.cmp(&qa).then_with(|| ia.cmp(ib))
            });
        }
        "size" => {
            indexed.sort_by(|(ia, a), (ib, b)| {
                get_size(b).cmp(&get_size(a)).then_with(|| ia.cmp(ib))
            });
        }
        _ => {}
    }
    indexed.into_iter().map(|(_, v)| v).collect()
}

// ---- cilisousuo ----

fn first_div(block: &str, cls: &str) -> String {
    let re = {
        let mut cache = DIV_RE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = cache.get(cls) {
            r.clone()
        } else {
            let pat = format!(r#"(?s)<div class="{}"[^>]*>(.*?)</div>"#, regex::escape(cls));
            let compiled = Regex::new(&pat).unwrap();
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(cls.to_string(), compiled.clone());
            compiled
        }
    };
    re.captures(block)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

pub fn parse_cilisousuo_list(html: &str, code: &str) -> Vec<CiliListItem> {
    let h = restore_cf_emails(&no_comments(html));
    let code_re = code_regex_rust(code);

    let mut items = Vec::new();
    for m in RE_CILI_ITEM.find_iter(&h) {
        let block = m.as_str();
        let href = RE_CILI_LINK
            .find(block)
            .map(|lm| get_attr(lm.as_str(), "href"))
            .unwrap_or_default();
        if href.is_empty() {
            continue;
        }
        let title_html = first_div(block, "result-title");
        let title = text_of(&title_html);
        let file = text_of(&first_div(block, "filename"));
        let size_text = text_of(&first_div(block, "size"));
        let (name, other) = if file.chars().count() >= title.chars().count() {
            (file.clone(), title.clone())
        } else {
            (title.clone(), file.clone())
        };
        let sub = if !other.is_empty() && !norm_code(&name).contains(&norm_code(&other)) {
            other
        } else {
            String::new()
        };
        let exact = RE_CILI_B.is_match(&title_html)
            || code_re
                .as_ref()
                .map(|r| r.is_match(&title) || r.is_match(&file))
                .unwrap_or(false);
        let tags = tags_from_name(&format!("{} {}", title, file));
        let size = parse_size(&size_text);
        items.push(CiliListItem {
            title,
            file,
            name,
            sub,
            exact,
            tags,
            size_text,
            size,
            detail_path: href,
        });
    }
    items
}

pub fn parse_cilisousuo_detail(raw_html: &str) -> CiliDetail {
    let html = no_comments(raw_html);
    let magnet_raw = RE_CILI_MAG_ID
        .find(&html)
        .or_else(|| RE_CILI_MAG_CLS.find(&html))
        .map(|m| decode_entities(&get_attr(m.as_str(), "value")))
        .unwrap_or_default();

    let mut date = String::new();
    let mut size_text = String::new();
    for cap in RE_CILI_META.captures_iter(&html) {
        let k = text_of(&cap[1])
            .trim_end_matches(|c: char| c.is_whitespace() || c == ':' || c == '：')
            .to_string();
        let v = text_of(&cap[2]);
        if k == "发布日期" {
            date = v;
        } else if k == "文件大小" {
            size_text = v;
        }
    }
    let size = parse_size(&size_text);
    CiliDetail {
        magnet: if valid_magnet(&magnet_raw) {
            magnet_raw
        } else {
            String::new()
        },
        date,
        size_text,
        size,
    }
}

// ---- JavBus ----

pub fn parse_javbus_movie(raw_html: &str) -> Option<JavBusMovie> {
    let html = no_comments(raw_html);
    let gid = RE_JB_GID.captures(&html)?[1].to_string();
    Some(JavBusMovie {
        gid,
        img: RE_JB_IMG
            .captures(&html)
            .map(|c| c[1].to_string())
            .unwrap_or_default(),
        uc: RE_JB_UC
            .captures(&html)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| "0".to_string()),
        lang: RE_JB_LANG
            .captures(&html)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| "zh".to_string()),
    })
}

pub fn parse_javbus_search(raw_html: &str) -> Vec<String> {
    let html = no_comments(raw_html);
    let mut out = Vec::new();
    for cap in RE_JB_BOX.captures_iter(&html) {
        let href = get_attr(&format!("<a{}>", &cap[1]), "href");
        if let Some(c) = RE_JB_CODE.captures(&href) {
            let code = urlencoding::decode(&c[1])
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| c[1].to_string());
            if !out.contains(&code) {
                out.push(code);
            }
        }
    }
    out
}

pub fn parse_javbus_magnets(raw_html: &str) -> Vec<JavBusMagnet> {
    let html = no_comments(raw_html);

    let mut rows = Vec::new();
    for part in RE_TR.split(&html).skip(1) {
        let row = part.split("</tr>").next().unwrap_or("");
        let tds: Vec<&str> = RE_TD
            .split(row)
            .skip(1)
            .map(|td| td.split("</td>").next().unwrap_or(""))
            .collect();
        if tds.is_empty() {
            continue;
        }
        let Some(am) = RE_A_HREF.captures(tds[0]) else {
            continue;
        };
        let open = format!("<a{}>", &am[1]);
        let link = get_attr(&open, "href");
        if !link.to_ascii_lowercase().starts_with("magnet:") {
            continue;
        }
        let full_m = am.get(0).unwrap();
        let after = &tds[0][full_m.end()..];
        let name_raw = if let Some(cm) = RE_A_CUT.find(after) {
            &after[..cm.start()]
        } else {
            after
        };
        let mut name = text_of(name_raw);
        if name.is_empty() {
            name = text_of(tds[0])
                .replace("高清", "")
                .replace("字幕", "")
                .trim()
                .to_string();
        }
        let size_text = text_of(tds.get(1).copied().unwrap_or(""));
        let date = text_of(tds.get(2).copied().unwrap_or(""));
        let mut tags = Vec::new();
        if tds[0].contains("btn-primary") || tds[0].contains("高清") {
            tags.push("高清".to_string());
        }
        if tds[0].contains("btn-warning") || tds[0].contains("字幕") {
            tags.push("字幕".to_string());
        }
        for t in tags_from_name(&name) {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        let size = parse_size(&size_text);
        rows.push(JavBusMagnet {
            name,
            link,
            tags,
            size_text,
            size,
            date,
        });
    }
    rows
}

pub fn is_verify_response(res: &HttpResponse) -> bool {
    if res.header("location").to_ascii_lowercase().contains("driver-verify") {
        return true;
    }
    if res.status == 200 {
        let head = String::from_utf8_lossy(&res.body[..res.body.len().min(4000)]);
        let cleaned = no_comments(&head);
        return RE_AGE_GATE.is_match(&cleaned);
    }
    false
}

pub fn cf_challenge(res: &HttpResponse) -> bool {
    if !res.header("cf-mitigated").is_empty() {
        return true;
    }
    if matches!(res.status, 403 | 503 | 429) {
        let head = String::from_utf8_lossy(&res.body[..res.body.len().min(20000)]);
        return RE_CF_CHALLENGE.is_match(&head);
    }
    false
}

// ---- JavDB ----

pub fn is_javdb_login_page(res: &HttpResponse) -> bool {
    let loc = res.header("location").to_ascii_lowercase();
    if loc.contains("/login") || loc.contains("/sign_in") {
        return true;
    }
    let head = String::from_utf8_lossy(&res.body[..res.body.len().min(6000)]);
    RE_JDB_LOGIN_TITLE.is_match(&head)
}

pub fn parse_javdb_search(html: &str) -> Vec<JavDbSearchItem> {
    let h = no_comments(html);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for cap in RE_JDB_CARD.captures_iter(&h) {
        let attrs = &cap[1];
        let href = cap[2].trim().to_string();
        if !seen.insert(href.clone()) {
            continue;
        }
        let inner = &cap[3];
        let code = RE_JDB_STRONG
            .captures(inner)
            .map(|c| text_of(&c[1]))
            .unwrap_or_default();
        if code.is_empty() {
            continue;
        }
        let open_tag = format!("<a{}>", attrs);
        let mut title = get_attr(&open_tag, "title").trim().to_string();
        if title.is_empty() {
            title = text_of(inner);
        }
        out.push(JavDbSearchItem { href, code, title });
    }
    out
}

pub fn parse_javdb_magnets(html: &str) -> Vec<JavDbMagnet> {
    let h = no_comments(html);
    let scope = if let Some(idx) = h.find("id=\"magnets-content\"").or_else(|| h.find("id='magnets-content'")) {
        &h[idx..]
    } else {
        h.as_str()
    };

    let starts: Vec<usize> = RE_JDB_ITEM_START.find_iter(scope).map(|m| m.start()).collect();
    if starts.is_empty() {
        return Vec::new();
    }

    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(scope.len());
        let block = &scope[start..end];
        let Some(mc) = RE_JDB_MAG.captures(block) else {
            continue;
        };
        let link = decode_entities(&mc[1]).trim().to_string();
        if !valid_magnet(&link) {
            continue;
        }
        let lk = link_key(&link);
        if !seen.insert(lk) {
            continue;
        }

        let name = RE_JDB_NAME
            .captures(block)
            .map(|c| text_of(&c[1]))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "磁力链接".to_string());

        let mut tags = Vec::new();
        for tc in RE_JDB_TAG.captures_iter(block) {
            let t = text_of(&tc[1]);
            let norm_t = match t.as_str() {
                "高清" | "HD" => Some("高清"),
                "字幕" | "中文字幕" => Some("字幕"),
                "無碼" | "无码" => Some("无码"),
                "4K" | "4k" => Some("4K"),
                _ => None,
            };
            if let Some(nt) = norm_t {
                if !tags.iter().any(|x| x == nt) {
                    tags.push(nt.to_string());
                }
            }
        }
        for t in tags_from_name(&name) {
            if !tags.iter().any(|x| x == &t) {
                tags.push(t);
            }
        }

        let meta_text = RE_JDB_META
            .captures(block)
            .map(|c| text_of(&c[1]))
            .unwrap_or_default();
        let size_text = RE_JDB_SIZE
            .captures(&meta_text)
            .map(|c| c[1].replace(' ', ""))
            .unwrap_or_default();
        let size = parse_size(&size_text);

        let time_text = RE_JDB_TIME
            .captures(block)
            .map(|c| text_of(&c[1]))
            .unwrap_or_default();
        let date = RE_DATE
            .find(&time_text)
            .map(|m| m.as_str().to_string())
            .unwrap_or(time_text);

        rows.push(JavDbMagnet {
            name,
            link,
            tags,
            size_text,
            size,
            date,
        });
    }
    rows
}

// ---- MissAV ----

/// 根据配置的 MissAV 入口 URL（如 `https://missav.ai/dm597/cn/fc2`）和任意番号（FC2 或传统 JAV），
/// 生成 `(直达影片页URL, 站内搜索页URL)`。
pub fn missav_urls_for_code(configured_url: &str, code: &str) -> (String, String) {
    let trimmed = configured_url.trim().trim_end_matches('/');
    let prefix = if let Some(stripped) = trimmed
        .strip_suffix("/fc2")
        .or_else(|| trimmed.strip_suffix("/FC2"))
    {
        stripped.trim_end_matches('/').to_string()
    } else if let Ok(u) = url::Url::parse(trimmed) {
        let path = u.path().trim_end_matches('/');
        if path.is_empty() {
            format!("{}/cn", trimmed)
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    if let Some(digits) = extract_fc2_digits(code) {
        let video_url = format!("{}/fc2-ppv-{}", prefix, digits);
        let search_url = format!("{}/search/FC2-PPV-{}", prefix, digits);
        (video_url, search_url)
    } else {
        let clean = code.trim();
        let slug = clean.to_ascii_lowercase();
        let video_url = format!("{}/{}", prefix, urlencoding::encode(&slug));
        let search_url = format!("{}/search/{}", prefix, urlencoding::encode(clean));
        (video_url, search_url)
    }
}

pub fn parse_html_title(html: &str) -> String {
    // 按字符边界截断：固定字节位置可能落在多字节字符中间，直接切片会 panic
    let mut end = html.len().min(16000);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let head = &html[..end];
    RE_HTML_TITLE
        .captures(head)
        .map(|c| text_of(&c[1]))
        .unwrap_or_default()
}

// ---- ltxlib ----

pub fn parse_ltx_movie(raw_html: &str, code: &str) -> Option<LtxMoviePage> {
    let cap = RE_LTX_INIT.captures(raw_html)?;
    let st: serde_json::Value = serde_json::from_str(&cap[1]).ok()?;
    let obj = st.as_object()?;
    if let Some(mode) = obj.get("mode") {
        if mode.as_str() != Some("movie") {
            return None;
        }
    }
    let gated = obj.get("gated").and_then(|v| v.as_bool()) != Some(false);
    let first = obj
        .get("firstPage")
        .and_then(|fp| fp.get("items"))
        .and_then(|arr| arr.as_array())
        .and_then(|arr| arr.iter().find(|x| x.is_object()))
        .cloned();
    let mismatch = match (&first, code.is_empty()) {
        (Some(f), false) => f
            .get("code")
            .and_then(|c| c.as_str())
            .map(|fc| !fc.is_empty() && norm_code(fc) != norm_code(code))
            .unwrap_or(false),
        _ => false,
    };
    Some(LtxMoviePage {
        gated,
        item: if mismatch { None } else { first },
    })
}

pub fn ltx_link_name(link: &str) -> String {
    let raw = if let Some(c) = RE_ED2K_NAME.captures(link) {
        c[1].to_string()
    } else if let Some(c) = RE_DN.captures(link) {
        c[1].to_string()
    } else {
        String::new()
    };
    if RE_PCT.is_match(&raw) {
        urlencoding::decode(&raw)
            .map(|s| s.into_owned())
            .unwrap_or(raw)
    } else {
        raw
    }
}

fn detect_ltx_rtype(link: &str, explicit: Option<&str>) -> String {
    let low = link.to_ascii_lowercase();
    if low.starts_with("magnet:") {
        "magnet".to_string()
    } else if low.starts_with("ed2k://") {
        "ed2k".to_string()
    } else {
        explicit.unwrap_or("").trim().to_string()
    }
}

fn parse_ltx_size(obj: &serde_json::Map<String, serde_json::Value>, rtype: &str, link: &str) -> u64 {
    let mut size = obj
        .get("size")
        .and_then(|v| v.as_f64())
        .map(|n| if n > 0.0 { n as u64 } else { 0 })
        .unwrap_or(0);
    if size == 0 && rtype == "ed2k" && !link.is_empty() {
        if let Some(seg) = link.split('|').nth(3) {
            if let Ok(n) = seg.parse::<u64>() {
                size = n;
            }
        }
    }
    size
}

fn parse_ltx_stub_obj(
    obj: &serde_json::Map<String, serde_json::Value>,
    is_root: bool,
) -> LtxResourceStub {
    let id_val = if is_root {
        obj.get("linkId")
    } else {
        obj.get("id").or_else(|| obj.get("resourceId"))
    };
    let id = id_val
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let name_val = if is_root {
        obj.get("linkName")
    } else {
        obj.get("name").or_else(|| obj.get("linkName"))
    };
    let name = name_val
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let link = obj
        .get("link")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let explicit_type = if is_root {
        obj.get("linkType").or_else(|| obj.get("type"))
    } else {
        obj.get("type").or_else(|| obj.get("linkType"))
    }
    .and_then(|v| v.as_str());
    let rtype = detect_ltx_rtype(&link, explicit_type);
    let size = parse_ltx_size(obj, &rtype, &link);
    let added_at = obj
        .get("added_at")
        .and_then(|v| v.as_f64())
        .map(|n| if n > 0.0 { n as i64 } else { 0 })
        .unwrap_or(0);
    let pending = obj.get("pending").and_then(|v| v.as_bool()) == Some(true)
        || obj.get("linkPending").and_then(|v| v.as_bool()) == Some(true);

    LtxResourceStub {
        id,
        name,
        link,
        rtype,
        size,
        added_at,
        pending,
    }
}

pub fn ltx_resource_stubs(item: &serde_json::Value) -> Vec<LtxResourceStub> {
    let mut out: Vec<LtxResourceStub> = Vec::new();
    let push_unique = |list: &mut Vec<LtxResourceStub>, stub: LtxResourceStub| {
        if !stub.link.is_empty() {
            let key = link_key(&stub.link);
            if list
                .iter()
                .any(|x| !x.link.is_empty() && link_key(&x.link) == key)
            {
                return;
            }
        } else if let Some(ref id) = stub.id {
            if list.iter().any(|x| x.id.as_deref() == Some(id.as_str())) {
                return;
            }
        }
        list.push(stub);
    };

    if let Some(arr) = item.get("resources").and_then(|v| v.as_array()) {
        for entry in arr {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let stub = parse_ltx_stub_obj(obj, false);
            if stub.link.is_empty()
                && stub.id.is_none()
                && stub.rtype.is_empty()
                && stub.size == 0
                && !stub.pending
            {
                continue;
            }
            push_unique(&mut out, stub);
        }
    }

    if out.is_empty() {
        if let Some(obj) = item.as_object() {
            let has_link = obj.get("hasLink").and_then(|v| v.as_bool()) == Some(true);
            let root = parse_ltx_stub_obj(obj, true);
            if !root.link.is_empty() || has_link || root.id.is_some() || !root.rtype.is_empty() {
                push_unique(&mut out, root);
            }
        }
    } else if let Some(obj) = item.as_object() {
        let root = parse_ltx_stub_obj(obj, true);
        if !root.link.is_empty() {
            push_unique(&mut out, root);
        }
    }

    out
}

pub fn ltx_stub_to_resource(
    stub: &LtxResourceStub,
    claimed_link: Option<&str>,
) -> Option<LtxResource> {
    let link = if !stub.link.is_empty() {
        stub.link.clone()
    } else {
        claimed_link.unwrap_or("").trim().to_string()
    };
    if link.is_empty() {
        return None;
    }
    let rtype = detect_ltx_rtype(&link, Some(&stub.rtype));
    let mut size = stub.size;
    if size == 0 && rtype == "ed2k" {
        if let Some(seg) = link.split('|').nth(3) {
            if let Ok(n) = seg.parse::<u64>() {
                size = n;
            }
        }
    }
    Some(LtxResource {
        link,
        rtype,
        size,
        added_at: stub.added_at,
        pending: stub.pending,
    })
}

#[allow(dead_code)]
pub fn ltx_resources(item: &serde_json::Value) -> Vec<LtxResource> {
    ltx_resource_stubs(item)
        .iter()
        .filter_map(|s| ltx_stub_to_resource(s, None))
        .collect()
}

pub fn ltx_row(r: &LtxResource, title: &str, key: String) -> ResultRow {
    let ok = match r.rtype.as_str() {
        "magnet" => valid_magnet(&r.link),
        "ed2k" => valid_ed2k(&r.link),
        _ => false,
    };
    let ln = ltx_link_name(&r.link);
    let name = if ln.is_empty() {
        title.to_string()
    } else {
        ln
    };
    let mut tags = tags_from_name(&name);
    if r.rtype == "ed2k" {
        tags.insert(0, "ed2k".to_string());
    }
    let reason = if ok {
        String::new()
    } else if r.pending {
        "站点还没解析出这个资源的链接".to_string()
    } else if r.rtype == "magnet" || r.rtype == "ed2k" {
        "链接不完整，发不了".to_string()
    } else {
        let extra = if r.rtype.is_empty() {
            String::new()
        } else {
            format!("（站点给的是 {}）", r.rtype)
        };
        format!("不是磁力 / ed2k 链接{}，发不了", extra)
    };
    ResultRow {
        key,
        sub: if !title.is_empty() && title != name {
            title.to_string()
        } else {
            String::new()
        },
        name,
        link: if ok { r.link.clone() } else { String::new() },
        state: if ok {
            "ready".to_string()
        } else {
            "failed".to_string()
        },
        tags,
        size_text: bytes_text(r.size),
        size: r.size,
        date: ms_to_date(r.added_at),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sort_by_tags() {
        let rows = vec![
            ("a", vec![]),
            ("b", vec!["ed2k".to_string()]),
            ("c", vec!["4K".to_string()]),
            ("d", vec!["高清".to_string(), "字幕".to_string()]),
            ("e", vec!["相近".to_string()]),
            ("f", vec!["无码".to_string()]),
        ];
        let sorted = sort_by_mode(&rows, "tags", |x| &x.1, |_| 0);
        let ids: Vec<&str> = sorted.into_iter().map(|x| x.0).collect();
        assert_eq!(ids, vec!["d", "c", "f", "a", "b", "e"]);
    }

    #[test]
    fn test_parse_html_title_char_boundary() {
        // 第 16000 字节恰好落在多字节字符中间（第二个「中」占 15999..16002）：
        // <title> 在截断点之前，应正常解析且不 panic
        let mut html = "y".repeat(15979);
        html.push_str("<title>ok</title>");
        html.push_str(&"中".repeat(20));
        assert_eq!(parse_html_title(&html), "ok");

        // 同样切在字符内部，但 <title> 在截断点之后：拿不到标题，返回空串而不是 panic
        let mut late = "x".repeat(15991);
        late.push_str("<title>标题</title>");
        assert_eq!(parse_html_title(&late), "");

        assert_eq!(parse_html_title("<title>abc</title>"), "abc");
        assert_eq!(parse_html_title(""), "");
    }

    #[test]
    fn test_parse_size_and_cf_email() {
        assert_eq!(parse_size("5.48GB"), 5884105196);
        assert_eq!(parse_size("1,024.5MB"), 1074266112);
        // key=0x2a, 'a'^0x2a=0x4b, '@'^0x2a=0x6a, 'b'^0x2a=0x48
        assert_eq!(decode_cf_email("2a4b6a48"), "a@b");
    }

    #[test]
    fn test_code_regex() {
        let r = code_regex_rust("IPZZ-964").unwrap();
        assert!(r.is_match("ipzz964.mp4"));
        assert!(r.is_match("IPZZ-964C.mp4"));
        assert!(!r.is_match("IPZZ-9640.mp4"));

        // FC2 变体本地查重与精确匹配
        assert_eq!(extract_fc2_digits("FC2-PPV-4513000").as_deref(), Some("4513000"));
        assert_eq!(extract_fc2_digits("FC-4513000").as_deref(), Some("4513000"));
        assert_eq!(extract_fc2_digits("fc2ppv4513000").as_deref(), Some("4513000"));
        assert_eq!(normalize_fc2_code("4513000").as_deref(), Some("FC2-PPV-4513000"));

        let fc = code_regex_rust("FC2-PPV-4513000").unwrap();
        assert!(fc.is_match("FC2-PPV-4513000.mp4"));
        assert!(fc.is_match("FC2_PPV_4513000_HD.mkv"));
        assert!(fc.is_match("fc2-4513000.mp4"));
        assert!(fc.is_match("FC-4513000-素人.mp4"));
        assert!(fc.is_match("FC2PPV 4513000.mp4"));
        assert!(!fc.is_match("FC2-PPV-45130001.mp4"));
    }

    #[test]
    fn test_javdb_and_missav_parsers() {
        let jdb_search = r#"<div class="item"><a href="/v/Wwwkbp" class="box" title="FC2测试标题"><div class="video-title"><strong>FC2-4513000</strong> FC2测试标题</div></a></div>"#;
        let items = parse_javdb_search(jdb_search);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].href, "/v/Wwwkbp");
        assert_eq!(items[0].code, "FC2-4513000");
        assert_eq!(items[0].title, "FC2测试标题");

        let jdb_detail = r#"<div id="magnets-content"><div class="item odd"><div class="magnet-name"><a href="magnet:?xt=urn:btih:fcef4eb87ac04a85c5285f8377b2856e9e40b9f1&amp;dn=fc2"><span class="name">FC2-PPV-4513000-HD.mp4</span><div class="tags"><span class="tag">高清</span><span class="tag">無碼</span></div><span class="meta">3.21GB, 1個文件</span></a></div><div class="date"><span class="time">2024-08-06</span></div></div></div>"#;
        let mags = parse_javdb_magnets(jdb_detail);
        assert_eq!(mags.len(), 1);
        assert_eq!(mags[0].name, "FC2-PPV-4513000-HD.mp4");
        assert_eq!(mags[0].size_text, "3.21GB");
        assert_eq!(mags[0].date, "2024-08-06");
        assert!(mags[0].tags.contains(&"高清".to_string()));
        assert!(mags[0].tags.contains(&"无码".to_string()));

        let (vurl, surl) = missav_urls_for_code("https://missav.ai/dm597/cn/fc2", "FC2-PPV-4513000");
        assert_eq!(vurl, "https://missav.ai/dm597/cn/fc2-ppv-4513000");
        assert_eq!(surl, "https://missav.ai/dm597/cn/search/FC2-PPV-4513000");

        let (jvurl, jsurl) = missav_urls_for_code("https://missav.ai/dm597/cn/fc2", "EBWH-084");
        assert_eq!(jvurl, "https://missav.ai/dm597/cn/ebwh-084");
        assert_eq!(jsurl, "https://missav.ai/dm597/cn/search/EBWH-084");
    }

    #[test]
    fn test_parsers_end_to_end() {
        // cilisousuo list & detail
        let cili_html = r#"<li class="item"><a class="link" href="/magnet/d001">
            <div class="result-title"><b>EBWH-111</b></div>
            <div class="filename">4k2.com@ebwh-111.mp4</div>
            <div class="size">4.96GB</div></a></li>"#;
        let items = parse_cilisousuo_list(cili_html, "EBWH-111");
        assert_eq!(items.len(), 1);
        assert!(items[0].exact);
        assert_eq!(items[0].tags, vec!["4K"]);
        assert_eq!(items[0].detail_path, "/magnet/d001");

        let detail_html = r#"<input id="input-magnet" value="magnet:?xt=urn:btih:48a1ca02f7fbcf006949540023d0f400a2501400&amp;dn=test"><dt>发布日期：</dt><dd>2026-10-08</dd>"#;
        let d = parse_cilisousuo_detail(detail_html);
        assert!(d.magnet.contains("&dn=test"));
        assert_eq!(d.date, "2026-10-08");

        // JavBus movie & magnets
        let jb_movie = "var gid = 53531156993; var uc = 0; var img = '/pics/a.jpg'; var lang = 'zh';";
        let mv = parse_javbus_movie(jb_movie).unwrap();
        assert_eq!(mv.gid, "53531156993");

        let jb_mags = r#"<tr><td><a href="magnet:?xt=urn:btih:48a1ca02f7fbcf006949540023d0f400a2501400">EBWH-111-4K<a class="btn btn-primary">高清</a><a class="btn btn-warning">字幕</a></a></td><td>5.5GB</td><td>2026-12-01</td></tr>"#;
        let mags = parse_javbus_magnets(jb_mags);
        assert_eq!(mags.len(), 1);
        assert_eq!(mags[0].name, "EBWH-111-4K");
        assert_eq!(mags[0].tags, vec!["高清", "字幕", "4K"]);

        // ltxlib movie & resources (legacy direct link)
        let ltx_html = r#"<script id="__LTX_INIT__" type="application/json">{"mode":"movie","gated":false,"firstPage":{"items":[{"code":"EBWH-111","title_zh":"测试影片","link":"ed2k://|file|EBWH-111.mp4|5888010240|0123456789abcdef0123456789abcdef|/","added_at":1795003200000}]}}</script>"#;
        let lp = parse_ltx_movie(ltx_html, "ebwh111").unwrap();
        assert!(!lp.gated);
        let item = lp.item.unwrap();
        let res = ltx_resources(&item);
        assert_eq!(res.len(), 1);
        let row = ltx_row(&res[0], "测试影片", "l0".into());
        assert_eq!(row.state, "ready");
        assert_eq!(row.tags, vec!["ed2k"]);
        assert_eq!(row.size_text, "5.48GB");

        // ltxlib on-demand single resource stub (empty link + hasLink + linkId + linkType)
        let ltx_ondemand_html = r#"<script id="__LTX_INIT__" type="application/json">{"mode":"movie","gated":false,"firstPage":{"items":[{"code":"EBWH-111","title_zh":"测试影片","link":"","hasLink":true,"linkId":"res-1","linkType":"ed2k","size":4877083816,"added_at":1798568657012}]}}</script>"#;
        let lp2 = parse_ltx_movie(ltx_ondemand_html, "EBWH-111").unwrap();
        let item2 = lp2.item.unwrap();
        assert!(ltx_resources(&item2).is_empty());
        let stubs2 = ltx_resource_stubs(&item2);
        assert_eq!(stubs2.len(), 1);
        assert_eq!(stubs2[0].id.as_deref(), Some("res-1"));
        assert_eq!(stubs2[0].rtype, "ed2k");
        assert_eq!(stubs2[0].size, 4877083816);
        let res2 = ltx_stub_to_resource(
            &stubs2[0],
            Some("ed2k://|file|EBWH-111.mp4|4877083816|0123456789abcdef0123456789abcdef|/"),
        )
        .unwrap();
        assert_eq!(res2.rtype, "ed2k");
        assert_eq!(res2.size, 4877083816);

        // ltxlib multi-resource stubs
        let ltx_multi = serde_json::json!({
            "code": "EBWH-111",
            "resources": [
                { "id": "r1", "link": "", "type": "ed2k", "size": 4877083816u64 },
                { "id": "r2", "link": "", "type": "magnet", "size": 2147483648u64 }
            ]
        });
        let stubs3 = ltx_resource_stubs(&ltx_multi);
        assert_eq!(stubs3.len(), 2);
        assert_eq!(stubs3[0].id.as_deref(), Some("r1"));
        assert_eq!(stubs3[1].id.as_deref(), Some("r2"));
        assert_eq!(stubs3[1].rtype, "magnet");
    }
}
