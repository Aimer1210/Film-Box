use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

static RE_CONT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\^\r?\n").unwrap());
static RE_ESC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\^(.)").unwrap());
static RE_NL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n").unwrap());
static RE_CURL_B: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|\s)(?:-b|--cookie)(?:\s+|=)(?:"([^"]*)"|'([^']*)'|(\S+))"#).unwrap()
});
static RE_CURL_H: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|\s)-H\s+(?:"cookie:\s*([^"]*)"|'cookie:\s*([^']*)')"#).unwrap()
});
static RE_RAW_COOKIE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^;=\s]+=[^;]*(;\s*[^;=\s]+=[^;]*)*;?$").unwrap());
static RE_FORUM_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9]+_\d+_").unwrap());

#[derive(Debug, Clone, Serialize)]
pub struct CookieExtractResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cookie: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preview: String,
    pub dropped: usize,
    #[serde(rename = "hasSession")]
    pub has_session: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

impl CookieExtractResult {
    fn fail(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            cookie: String::new(),
            preview: String::new(),
            dropped: 0,
            has_session: false,
            reason: reason.into(),
        }
    }
}

pub fn read_cookie_input(text: &str) -> Result<Vec<String>, String> {
    if text.trim().is_empty() {
        return Err("内容为空".to_string());
    }
    // 处理 Windows cmd 版 Copy as cURL 的 ^ 续行与 ^x 转义
    let flat = RE_CONT.replace_all(text, " ");
    let flat = RE_ESC.replace_all(&flat, "$1");
    let flat = RE_NL.replace_all(&flat, " ");

    let mut cookie = String::new();
    if let Some(cap) = RE_CURL_B.captures(&flat) {
        cookie = cap
            .get(1)
            .or_else(|| cap.get(2))
            .or_else(|| cap.get(3))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
    } else if let Some(cap) = RE_CURL_H.captures(&flat) {
        cookie = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
    }

    if cookie.is_empty() {
        let t = text.trim();
        if RE_RAW_COOKIE.is_match(t) {
            cookie = t.to_string();
        } else {
            return Err("没认出 Cookie：请粘贴「Copy as cURL」的完整内容，或直接粘贴 cookie 字符串"
                .to_string());
        }
    }

    let list: Vec<String> = cookie
        .split(';')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    Ok(list)
}

fn mask_pair(pair: &str) -> String {
    if let Some(pos) = pair.find('=') {
        let k = &pair[..pos];
        let v = &pair[pos + 1..];
        let prefix: String = v.chars().take(4).collect();
        if v.chars().count() > 4 {
            format!("{}={}…", k, prefix)
        } else {
            format!("{}={}", k, v)
        }
    } else {
        pair.to_string()
    }
}

pub fn extract_javbus_cookie(text: &str) -> CookieExtractResult {
    let list = match read_cookie_input(text) {
        Ok(v) => v,
        Err(reason) => return CookieExtractResult::fail(reason),
    };
    let mut kept = Vec::new();
    let mut dropped = 0;
    for p in list {
        let name = p.split('=').next().unwrap_or("").trim();
        if RE_FORUM_PREFIX.is_match(name) {
            dropped += 1;
        } else {
            kept.push(p);
        }
    }
    if kept.is_empty() {
        return CookieExtractResult::fail("这串 cookie 里只有论坛登录项，没有站点会话（PHPSESSID）");
    }
    let has_session = kept
        .iter()
        .any(|p| p.to_ascii_lowercase().starts_with("phpsessid="));
    let preview = kept
        .iter()
        .map(|p| mask_pair(p))
        .collect::<Vec<_>>()
        .join("; ");
    CookieExtractResult {
        ok: true,
        cookie: kept.join("; "),
        preview,
        dropped,
        has_session,
        reason: String::new(),
    }
}

fn is_tracking_cookie(name_lower: &str) -> bool {
    name_lower == "_ga"
        || name_lower.starts_with("_ga_")
        || name_lower == "_gid"
        || name_lower.starts_with("_gat")
        || name_lower == "_fbp"
        || name_lower.starts_with("_ym_")
}

pub fn extract_ltxlib_cookie(text: &str) -> CookieExtractResult {
    let list = match read_cookie_input(text) {
        Ok(v) => v,
        Err(reason) => return CookieExtractResult::fail(reason),
    };
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut dropped = 0usize;
    let mut has_pass = false;

    for raw_pair in list {
        let Some((raw_k, raw_v)) = raw_pair.split_once('=') else {
            dropped += 1;
            continue;
        };
        let k = raw_k.trim();
        let v = raw_v.trim();
        if k.is_empty() {
            dropped += 1;
            continue;
        }
        let name_lower = k.to_ascii_lowercase();
        if is_tracking_cookie(&name_lower) {
            dropped += 1;
            continue;
        }
        if name_lower == "ltx_pass" && !v.is_empty() {
            has_pass = true;
        }
        let clean_pair = format!("{}={}", k, v);
        if let Some(pos) = kept.iter().position(|(prev_k, _)| prev_k == &name_lower) {
            kept.remove(pos);
            dropped += 1;
        }
        kept.push((name_lower, clean_pair));
    }

    if !has_pass {
        return CookieExtractResult::fail(
            "这串 cookie 里没有 ltx_pass：它是通过人机验证之后才会有的。先在网页上过一次人机验证，再重新复制",
        );
    }

    let pairs: Vec<String> = kept.into_iter().map(|(_, p)| p).collect();
    let preview = pairs
        .iter()
        .map(|p| mask_pair(p))
        .collect::<Vec<_>>()
        .join("; ");
    CookieExtractResult {
        ok: true,
        cookie: pairs.join("; "),
        preview,
        dropped,
        has_session: true,
        reason: String::new(),
    }
}

pub fn extract_javdb_cookie(text: &str) -> CookieExtractResult {
    let list = match read_cookie_input(text) {
        Ok(v) => v,
        Err(reason) => return CookieExtractResult::fail(reason),
    };
    let mut kept = Vec::new();
    let mut dropped = 0;
    let mut has_session = false;
    let mut has_over18 = false;
    for p in list {
        let name = p
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "_jdb_session" | "remember_user_token" | "over18" | "cf_clearance" | "locale"
        ) {
            if name == "_jdb_session" || name == "remember_user_token" {
                has_session = true;
            }
            if name == "over18" {
                has_over18 = true;
            }
            kept.push(p);
        } else {
            dropped += 1;
        }
    }
    if !has_session {
        return CookieExtractResult::fail(
            "这串 cookie 里没有 JavDB 登录会话（_jdb_session / remember_user_token）：请先登录 JavDB 账号后再提取或粘贴",
        );
    }
    if !has_over18 {
        kept.push("over18=1".to_string());
    }
    let preview = kept
        .iter()
        .map(|p| mask_pair(p))
        .collect::<Vec<_>>()
        .join("; ");
    CookieExtractResult {
        ok: true,
        cookie: kept.join("; "),
        preview,
        dropped,
        has_session: true,
        reason: String::new(),
    }
}

pub fn extract_for(source_id: &str, text: &str) -> CookieExtractResult {
    match source_id {
        "javbus" => extract_javbus_cookie(text),
        "ltxlib" => extract_ltxlib_cookie(text),
        "javdb" => extract_javdb_cookie(text),
        _ => CookieExtractResult::fail("这个来源不需要 Cookie"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_javbus() {
        let curl = r#"curl ^"https://www.javbus.com/^" ^
  -b ^"4fJN_2132_saltkey=AAA; 4fJN_2132_auth=BBB; existmag=mag; PHPSESSID=goodVALUE123^""#;
        let r = extract_for("javbus", curl);
        assert!(r.ok);
        assert!(r.has_session);
        assert_eq!(r.dropped, 2);
        assert_eq!(r.cookie, "existmag=mag; PHPSESSID=goodVALUE123");
        assert_eq!(r.preview, "existmag=mag; PHPSESSID=good…");
    }

    #[test]
    fn test_extract_ltxlib() {
        let curl = r#"curl "https://ltxlib.dpdns.org/" -b "_ga=GA1.1.999; _gid=GID123; cf_clearance=222222; ltx_session=SessTokenABC; ltx_pass=PassVALUE999""#;
        let r = extract_for("ltxlib", curl);
        assert!(r.ok);
        assert!(r.has_session);
        assert_eq!(r.dropped, 2);
        assert_eq!(
            r.cookie,
            "cf_clearance=222222; ltx_session=SessTokenABC; ltx_pass=PassVALUE999"
        );
        assert_eq!(
            r.preview,
            "cf_clearance=2222…; ltx_session=Sess…; ltx_pass=Pass…"
        );

        let missing = r#"curl "https://ltxlib.dpdns.org/" -b "_ga=111; ltx_session=SessTokenABC""#;
        let r_missing = extract_for("ltxlib", missing);
        assert!(!r_missing.ok);
    }

    #[test]
    fn test_extract_javdb() {
        let curl = r#"curl "https://javdb.com/" -b "_ga=123; _jdb_session=SessTOKEN999; remember_user_token=RemABC123""#;
        let r = extract_for("javdb", curl);
        assert!(r.ok);
        assert!(r.has_session);
        assert_eq!(r.dropped, 1);
        assert!(r.cookie.contains("_jdb_session=SessTOKEN999"));
        assert!(r.cookie.contains("over18=1"));
    }
}
