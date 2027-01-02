use encoding_rs::GBK;
use rand::Rng;
use regex::Regex;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, USER_AGENT,
};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";
const MAX_REDIRECTS: usize = 2;
const MAX_POOLED_CLIENTS: usize = 8;
const MAX_HTTP_BODY_BYTES: usize = 10 * 1024 * 1024;

static RE_CHARSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)charset=([\w-]+)").unwrap());
static RE_META_CHARSET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)<meta[^>]+charset\s*=\s*["']?([\w-]+)"#).unwrap());
static RE_PROXY_KV: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z0-9]+)\s*=\s*(.+)$").unwrap());
static RE_PROXY_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z0-9]+)://(.+)$").unwrap());
static RE_PROXY_HP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\[[^\]]+\]|[^:\s]+)(?::(\d+))?$").unwrap());

static CLIENT_POOL: LazyLock<Mutex<HashMap<Option<(String, u16)>, reqwest::Client>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn rand_jitter_ms(max_ms: u64) -> u64 {
    if max_ms == 0 {
        return 0;
    }
    rand::thread_rng().gen_range(0..=max_ms)
}

pub fn parse_retry_after_ms(header_val: &str) -> Option<u64> {
    let trimmed = header_val.trim();
    if trimmed.is_empty() {
        return None;
    }
    let secs = trimmed.parse::<u64>().ok()?;
    Some(secs.clamp(1, 10) * 1000)
}

pub fn safe_redirect_target(current_url: &str, status: u16, location: &str) -> Option<String> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let loc = location.trim();
    if loc.is_empty() {
        return None;
    }
    let loc_low = loc.to_ascii_lowercase();
    if loc_low.contains("/login")
        || loc_low.contains("/sign_in")
        || loc_low.contains("driver-verify")
        || loc_low.contains("verify")
    {
        return None;
    }
    let base = url::Url::parse(current_url).ok()?;
    let target = base.join(loc).ok()?;
    if !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    let base_host = base.host_str()?.to_ascii_lowercase();
    let target_host = target.host_str()?.to_ascii_lowercase();
    if base_host != target_host {
        return None;
    }
    Some(target.to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct ProxyInfo {
    pub ok: bool,
    pub mode: String, // "proxy" | "direct" | "unsupported"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pac: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn text(&self) -> String {
        let ct = self
            .headers
            .get("content-type")
            .map(|s| s.as_str())
            .unwrap_or("");
        let mut charset = RE_CHARSET
            .captures(ct)
            .map(|cap| cap[1].to_ascii_lowercase());
        if charset.is_none() {
            let head_len = self.body.len().min(2048);
            let head = String::from_utf8_lossy(&self.body[..head_len]);
            charset = RE_META_CHARSET
                .captures(&head)
                .map(|cap| cap[1].to_ascii_lowercase());
        }
        if let Some(cs) = charset {
            if matches!(cs.as_str(), "gb2312" | "gbk" | "gb18030") {
                let (cow, _, _) = GBK.decode(&self.body);
                return cow.into_owned();
            }
        }
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone)]
pub struct HttpError {
    pub code: String,
    pub reason: String,
}

impl HttpError {
    pub fn new(code: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            reason: reason.into(),
        }
    }
}

pub fn parse_proxy_server(raw: &str) -> Result<(String, u16), String> {
    if raw.trim().is_empty() {
        return Err("系统代理已开启，但没有代理地址".to_string());
    }
    let mut mapped: HashMap<String, String> = HashMap::new();
    let mut singles: Vec<String> = Vec::new();
    for part in raw.split(';').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(cap) = RE_PROXY_KV.captures(part) {
            mapped.insert(cap[1].to_ascii_lowercase(), cap[2].trim().to_string());
        } else {
            singles.push(part.to_string());
        }
    }
    let mut chosen = if let Some(v) = mapped.get("https") {
        v.clone()
    } else if let Some(v) = mapped.get("http") {
        v.clone()
    } else if singles.len() == 1 {
        singles[0].clone()
    } else if mapped.contains_key("socks") || mapped.contains_key("socks5") {
        return Err("系统代理只配置了 SOCKS，软件不支持".to_string());
    } else {
        return Err(format!("系统代理地址无法识别：{}", raw));
    };

    if let Some(cap) = RE_PROXY_SCHEME.captures(&chosen.clone()) {
        let scheme = cap[1].to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!("系统代理是 {} 类型，软件不支持", scheme));
        }
        chosen = cap[2].to_string();
    }
    let cap = RE_PROXY_HP
        .captures(&chosen)
        .ok_or_else(|| format!("系统代理地址无法识别：{}", raw))?;
    let host = cap[1].trim_matches(|c| c == '[' || c == ']').to_string();
    let port = cap
        .get(2)
        .and_then(|m| m.as_str().parse::<u16>().ok())
        .unwrap_or(80);
    Ok((host, port))
}

pub fn detect_system_proxy() -> ProxyInfo {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
    {
        Ok(k) => k,
        Err(e) => {
            return ProxyInfo {
                ok: false,
                mode: "unsupported".to_string(),
                host: None,
                port: None,
                pac: None,
                raw: None,
                reason: Some(format!("读不到系统代理设置：{}", e)),
            }
        }
    };
    let enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    let pac_url: String = key.get_value("AutoConfigURL").unwrap_or_default();
    let pac = !pac_url.trim().is_empty();
    if enable != 1 {
        return ProxyInfo {
            ok: true,
            mode: "direct".to_string(),
            host: None,
            port: None,
            pac: Some(pac),
            raw: None,
            reason: None,
        };
    }
    let raw: String = key.get_value("ProxyServer").unwrap_or_default();
    match parse_proxy_server(&raw) {
        Ok((host, port)) => ProxyInfo {
            ok: true,
            mode: "proxy".to_string(),
            host: Some(host),
            port: Some(port),
            pac: Some(pac),
            raw: Some(raw),
            reason: None,
        },
        Err(reason) => ProxyInfo {
            ok: false,
            mode: "unsupported".to_string(),
            host: None,
            port: None,
            pac: Some(pac),
            raw: Some(raw),
            reason: Some(reason),
        },
    }
}

#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    proxy_label: Option<String>,
    cancelled: Arc<AtomicBool>,
}

impl HttpClient {
    pub fn new(proxy: Option<&(String, u16)>, cancelled: Arc<AtomicBool>) -> Result<Self, HttpError> {
        let key = proxy.cloned();
        let proxy_label = proxy.map(|(host, port)| format!("{}:{}", host, port));

        if let Some(cached) = CLIENT_POOL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(Self {
                client: cached,
                proxy_label,
                cancelled,
            });
        }

        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(12))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(30));

        if let Some((host, port)) = proxy {
            let p = reqwest::Proxy::all(format!("http://{}:{}", host, port))
                .map_err(|e| HttpError::new("PROXY", format!("代理配置无效：{}", e)))?;
            builder = builder.proxy(p);
        } else {
            builder = builder.no_proxy();
        }

        let client = builder
            .build()
            .map_err(|e| HttpError::new("CLIENT", format!("初始化网络客户端失败：{}", e)))?;

        {
            let mut pool = CLIENT_POOL.lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() >= MAX_POOLED_CLIENTS && !pool.contains_key(&key) {
                pool.clear();
            }
            pool.insert(key, client.clone());
        }

        Ok(Self {
            client,
            proxy_label,
            cancelled,
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub async fn sleep_cancellable(&self, ms: u64) -> bool {
        if self.is_cancelled() {
            return false;
        }
        if ms == 0 {
            return true;
        }
        let cancelled = self.cancelled.clone();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => !self.is_cancelled(),
            _ = async move {
                loop {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            } => false,
        }
    }

    pub async fn get_with_retry(
        &self,
        url: &str,
        cookie: Option<&str>,
        extra_headers: &[(&str, &str)],
        timeout_ms: u64,
        retries: usize,
    ) -> Result<HttpResponse, HttpError> {
        for attempt in 0..=retries {
            if self.is_cancelled() {
                return Err(HttpError::new("ABORTED", "已取消"));
            }
            match self.get_once(url, cookie, extra_headers, timeout_ms).await {
                Ok(res) => {
                    let retryable_status =
                        (res.status >= 500 || res.status == 429 || res.status == 408)
                            && res.header("cf-mitigated").is_empty();
                    if retryable_status && attempt < retries {
                        let wait_ms = parse_retry_after_ms(res.header("retry-after")).unwrap_or_else(
                            || {
                                let base_ms = match attempt {
                                    0 => 1000,
                                    1 => 2400,
                                    _ => 4000,
                                };
                                base_ms + rand_jitter_ms(400)
                            },
                        );
                        if !self.sleep_cancellable(wait_ms).await {
                            return Err(HttpError::new("ABORTED", "已取消"));
                        }
                        continue;
                    }
                    return Ok(res);
                }
                Err(e) => {
                    if e.code == "ABORTED" || e.code == "BAD_URL" || attempt >= retries {
                        return Err(e);
                    }
                    let base_ms = match attempt {
                        0 => 1000,
                        1 => 2400,
                        _ => 4000,
                    };
                    let wait_ms = base_ms + rand_jitter_ms(400);
                    if !self.sleep_cancellable(wait_ms).await {
                        return Err(HttpError::new("ABORTED", "已取消"));
                    }
                }
            }
        }
        Err(HttpError::new("ERROR", "请求失败"))
    }

    fn build_common_headers(
        accept: &'static str,
        same_origin_ref: bool,
        is_cors: bool,
        cookie: Option<&str>,
        extra_headers: &[(String, String)],
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(UA));
        headers.insert(ACCEPT, HeaderValue::from_static(accept));
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
        );
        headers.insert(
            HeaderName::from_static("sec-ch-ua"),
            HeaderValue::from_static(
                "\"Chromium\";v=\"135\", \"Not-A.Brand\";v=\"8\", \"Google Chrome\";v=\"135\"",
            ),
        );
        headers.insert(
            HeaderName::from_static("sec-ch-ua-mobile"),
            HeaderValue::from_static("?0"),
        );
        headers.insert(
            HeaderName::from_static("sec-ch-ua-platform"),
            HeaderValue::from_static("\"Windows\""),
        );
        headers.insert(
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static(if same_origin_ref {
                "same-origin"
            } else {
                "none"
            }),
        );
        headers.insert(
            HeaderName::from_static("sec-fetch-mode"),
            HeaderValue::from_static(if is_cors { "cors" } else { "navigate" }),
        );
        headers.insert(
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static(if is_cors { "empty" } else { "document" }),
        );
        if !is_cors {
            headers.insert(
                HeaderName::from_static("upgrade-insecure-requests"),
                HeaderValue::from_static("1"),
            );
        }
        if let Some(ck) = cookie {
            if !ck.is_empty() {
                if let Ok(v) = HeaderValue::from_str(ck) {
                    headers.insert(COOKIE, v);
                }
            }
        }
        for (k, v) in extra_headers {
            let lower_k = k.to_ascii_lowercase();
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(lower_k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(hn, hv);
            }
        }
        headers
    }

    async fn read_response(
        &self,
        mut resp: reqwest::Response,
        timeout_ms: u64,
    ) -> Result<HttpResponse, HttpError> {
        let status = resp.status().as_u16();
        let mut hmap = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(s) = v.to_str() {
                hmap.insert(k.as_str().to_ascii_lowercase(), s.to_string());
            }
        }

        if resp
            .content_length()
            .map(|len| len > MAX_HTTP_BODY_BYTES as u64)
            .unwrap_or(false)
        {
            return Err(HttpError::new(
                "TOO_LARGE",
                "响应内容超过 10 MB 上限，已中止读取",
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| self.map_err(e, timeout_ms))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_HTTP_BODY_BYTES {
                return Err(HttpError::new(
                    "TOO_LARGE",
                    "响应内容超过 10 MB 上限，已中止读取",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse {
            status,
            headers: hmap,
            body,
        })
    }

    pub async fn post_json(
        &self,
        url: &str,
        body: &str,
        cookie: Option<&str>,
        extra_headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, HttpError> {
        if self.is_cancelled() {
            return Err(HttpError::new("ABORTED", "已取消"));
        }

        let client = self.client.clone();
        let target_url = url.to_string();
        let body_owned = body.to_string();
        let cookie_owned = cookie.map(|s| s.to_string());
        let extra_owned: Vec<(String, String)> = extra_headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let self_clone = self.clone();

        let fut = async move {
            let mut headers = Self::build_common_headers(
                "application/json, */*",
                true,
                true,
                cookie_owned.as_deref(),
                &extra_owned,
            );
            headers
                .entry(CONTENT_TYPE)
                .or_insert_with(|| HeaderValue::from_static("application/json"));

            let resp = client
                .post(&target_url)
                .headers(headers)
                .body(body_owned)
                .timeout(Duration::from_millis(timeout_ms))
                .send()
                .await
                .map_err(|e| self_clone.map_err(e, timeout_ms))?;

            self_clone.read_response(resp, timeout_ms).await
        };

        let cancelled = self.cancelled.clone();
        tokio::select! {
            res = fut => res,
            _ = async move {
                loop {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            } => Err(HttpError::new("ABORTED", "已取消")),
        }
    }

    async fn get_once(
        &self,
        url: &str,
        cookie: Option<&str>,
        extra_headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, HttpError> {
        if self.is_cancelled() {
            return Err(HttpError::new("ABORTED", "已取消"));
        }

        let mut is_xhr = false;
        let mut referer_val: Option<&str> = None;
        for (k, v) in extra_headers {
            if k.eq_ignore_ascii_case("x-requested-with") {
                is_xhr = true;
            } else if k.eq_ignore_ascii_case("referer") {
                referer_val = Some(*v);
            }
        }

        let client = self.client.clone();
        let initial_url = url.to_string();
        let cookie_owned = cookie.map(|s| s.to_string());
        let extra_owned: Vec<(String, String)> = extra_headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let self_clone = self.clone();

        let fut = async move {
            let mut current_url = initial_url;
            for hop in 0..=MAX_REDIRECTS {
                let target_host = url::Url::parse(&current_url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
                let same_origin_ref = match (referer_val, target_host.as_deref()) {
                    (Some(r), Some(th)) => url::Url::parse(r)
                        .ok()
                        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                        .as_deref()
                        == Some(th),
                    _ => false,
                };

                let headers = Self::build_common_headers(
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    same_origin_ref,
                    is_xhr,
                    cookie_owned.as_deref(),
                    &extra_owned,
                );

                let resp = client
                    .get(&current_url)
                    .headers(headers)
                    .timeout(Duration::from_millis(timeout_ms))
                    .send()
                    .await
                    .map_err(|e| self_clone.map_err(e, timeout_ms))?;

                let status = resp.status().as_u16();
                if hop < MAX_REDIRECTS {
                    if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok())
                    {
                        if let Some(next_url) = safe_redirect_target(&current_url, status, loc) {
                            current_url = next_url;
                            continue;
                        }
                    }
                }

                return self_clone.read_response(resp, timeout_ms).await;
            }
            Err(HttpError::new("ERROR", "重定向次数过多"))
        };

        let cancelled = self.cancelled.clone();
        tokio::select! {
            res = fut => res,
            _ = async move {
                loop {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            } => Err(HttpError::new("ABORTED", "已取消")),
        }
    }

    fn map_err(&self, e: reqwest::Error, timeout_ms: u64) -> HttpError {
        let mut reason = if e.is_timeout() {
            format!("请求超时（{} 秒内没有响应完）", (timeout_ms + 500) / 1000)
        } else if e.is_connect() {
            "连接失败".to_string()
        } else if e.is_builder() {
            return HttpError::new("BAD_URL", format!("地址无效：{}", e));
        } else {
            format!("网络请求失败：{}", e)
        };
        if let Some(ref p) = self.proxy_label {
            if e.is_connect() || e.is_timeout() {
                reason.push_str(&format!("（当前走系统代理 {}，请确认代理开着）", p));
            }
        }
        HttpError::new(
            if e.is_timeout() { "ETIMEDOUT" } else { "NET" },
            reason,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proxy() {
        assert_eq!(parse_proxy_server("127.0.0.1:7897").unwrap(), ("127.0.0.1".into(), 7897));
        assert_eq!(
            parse_proxy_server("http=127.0.0.1:7897;https=127.0.0.1:7898;socks=127.0.0.1:7899").unwrap(),
            ("127.0.0.1".into(), 7898)
        );
        assert!(parse_proxy_server("socks=127.0.0.1:1080").is_err());
    }

    #[test]
    fn test_safe_redirect_target() {
        assert_eq!(
            safe_redirect_target("https://javdb.com/search?q=abc", 302, "/search?q=abc&f=all"),
            Some("https://javdb.com/search?q=abc&f=all".to_string())
        );
        assert_eq!(
            safe_redirect_target("https://javdb.com/old", 301, "https://JAVDB.com/new"),
            Some("https://javdb.com/new".to_string())
        );
        assert_eq!(safe_redirect_target("https://javdb.com/v/1", 302, "/login"), None);
        assert_eq!(safe_redirect_target("https://javdb.com/v/1", 302, "/users/sign_in"), None);
        assert_eq!(safe_redirect_target("https://www.javbus.com/ABP-123", 302, "/doc/driver-verify"), None);
        assert_eq!(safe_redirect_target("https://www.javbus.com/ABP-123", 302, "/verify"), None);
        assert_eq!(safe_redirect_target("https://javdb.com/v/1", 302, "https://evil.example/v/1"), None);
        assert_eq!(safe_redirect_target("https://javdb.com/v/1", 200, "/other"), None);
    }

    #[test]
    fn test_parse_retry_after_ms() {
        assert_eq!(parse_retry_after_ms("3"), Some(3000));
        assert_eq!(parse_retry_after_ms(" 60 "), Some(10000));
        assert_eq!(parse_retry_after_ms("0"), Some(1000));
        assert_eq!(parse_retry_after_ms("not-a-number"), None);
        assert_eq!(parse_retry_after_ms(""), None);
    }
}
