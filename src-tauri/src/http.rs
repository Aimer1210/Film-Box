use encoding_rs::GBK;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, COOKIE, USER_AGENT};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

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
        let re = Regex::new(r"(?i)charset=([\w-]+)").unwrap();
        if let Some(cap) = re.captures(ct) {
            let cs = cap[1].to_ascii_lowercase();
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
    let re_kv = Regex::new(r"(?i)^([a-z0-9]+)\s*=\s*(.+)$").unwrap();
    for part in raw.split(';').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(cap) = re_kv.captures(part) {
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

    let re_scheme = Regex::new(r"(?i)^([a-z0-9]+)://(.+)$").unwrap();
    if let Some(cap) = re_scheme.captures(&chosen.clone()) {
        let scheme = cap[1].to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!("系统代理是 {} 类型，软件不支持", scheme));
        }
        chosen = cap[2].to_string();
    }
    let re_hp = Regex::new(r"^(\[[^\]]+\]|[^:\s]+)(?::(\d+))?$").unwrap();
    let cap = re_hp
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
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(12));

        let proxy_label = if let Some((host, port)) = proxy {
            let p = reqwest::Proxy::all(format!("http://{}:{}", host, port))
                .map_err(|e| HttpError::new("PROXY", format!("代理配置无效：{}", e)))?;
            builder = builder.proxy(p);
            Some(format!("{}:{}", host, port))
        } else {
            builder = builder.no_proxy();
            None
        };

        let client = builder
            .build()
            .map_err(|e| HttpError::new("CLIENT", format!("初始化网络客户端失败：{}", e)))?;

        Ok(Self {
            client,
            proxy_label,
            cancelled,
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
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
                    if (res.status >= 500 || res.status == 429) && attempt < retries {
                        tokio::time::sleep(Duration::from_millis(600 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    return Ok(res);
                }
                Err(e) => {
                    if e.code == "ABORTED" || e.code == "BAD_URL" || attempt >= retries {
                        return Err(e);
                    }
                    tokio::time::sleep(Duration::from_millis(600 * (attempt as u64 + 1))).await;
                }
            }
        }
        Err(HttpError::new("ERROR", "请求失败"))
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
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(UA));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        );
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
        );
        if let Some(ck) = cookie {
            if !ck.is_empty() {
                if let Ok(v) = HeaderValue::from_str(ck) {
                    headers.insert(COOKIE, v);
                }
            }
        }
        for (k, v) in extra_headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(hn, hv);
            }
        }

        let fut = async {
            let resp = self
                .client
                .get(url)
                .headers(headers)
                .timeout(Duration::from_millis(timeout_ms))
                .send()
                .await
                .map_err(|e| self.map_err(e, timeout_ms))?;

            let status = resp.status().as_u16();
            let mut hmap = HashMap::new();
            for (k, v) in resp.headers() {
                if let Ok(s) = v.to_str() {
                    hmap.insert(k.as_str().to_ascii_lowercase(), s.to_string());
                }
            }
            let body = resp
                .bytes()
                .await
                .map_err(|e| self.map_err(e, timeout_ms))?
                .to_vec();
            Ok(HttpResponse {
                status,
                headers: hmap,
                body,
            })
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
}
