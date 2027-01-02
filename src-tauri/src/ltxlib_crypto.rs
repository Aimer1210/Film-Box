use crate::http::{HttpClient, HttpResponse};
use crate::parse::cf_challenge;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use flate2::read::GzDecoder;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, ECDH_P256};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{LazyLock, Mutex};

const LTX_AAD_TAG: &str = "ltx-api-response-v1";
const SESSION_BUFFER_MS: i64 = 15_000;
const MAX_DECOMPRESSED_BYTES: u64 = 10 * 1024 * 1024;
const MAX_LINK_CACHE_ENTRIES: usize = 512;
const MAX_SESSION_CACHE_ENTRIES: usize = 16;

static LTX_SESSIONS: LazyLock<Mutex<HashMap<String, LtxCryptoSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static LTX_LINK_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Aes256KeyLen;

impl KeyType for Aes256KeyLen {
    fn len(&self) -> usize {
        32
    }
}

#[derive(Debug, Clone)]
struct LtxCryptoSession {
    sid: String,
    key_bytes: [u8; 32],
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct LtxClaimReq {
    pub code: String,
    pub resource_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LtxClaimError {
    AuthRequired,
    QuotaExceeded(String),
    Other(String),
}

#[derive(Debug, Deserialize)]
struct SessionResp {
    v: u64,
    sid: String,
    #[serde(rename = "publicKey")]
    public_key: String,
    salt: String,
    #[serde(rename = "expiresAt")]
    expires_at: i64,
}

#[derive(Debug, Deserialize)]
struct EncryptedJsonEnvelope {
    v: u64,
    sid: String,
    rid: String,
    encoding: String,
    iv: String,
    body: String,
}

#[derive(Debug, Serialize)]
struct ClaimItemBody<'a> {
    code: &'a str,
    #[serde(rename = "resourceId", skip_serializing_if = "Option::is_none")]
    resource_id: Option<&'a str>,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn content_type_mime(res: &HttpResponse) -> String {
    res.header("content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn session_cache_key(origin: &str, cookie: Option<&str>) -> String {
    let digest = Sha256::digest(cookie.unwrap_or("").as_bytes());
    format!("{}\0{}", origin, encode_b64url(digest.as_slice()))
}

pub fn link_cache_key(code: &str, resource_id: Option<&str>) -> String {
    format!(
        "{}\0{}",
        code.trim().to_ascii_uppercase(),
        resource_id.unwrap_or("").trim()
    )
}

fn global_link_cache_key(origin: &str, code: &str, resource_id: Option<&str>) -> String {
    format!("{}\0{}", origin, link_cache_key(code, resource_id))
}

fn encode_b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_b64url(s: &str) -> Result<Vec<u8>, LtxClaimError> {
    if s.is_empty() || s.len() % 4 == 1 {
        return Err(LtxClaimError::Other("站点返回的加密数据格式无效".to_string()));
    }
    URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| LtxClaimError::Other("站点返回的加密数据解码失败".to_string()))
}

/// 根据 ECDH P-256 共享密钥与 HKDF-SHA256 派生 AES-256-GCM 会话密钥
fn derive_session_key(
    priv_key: EphemeralPrivateKey,
    server_pub_bytes: &[u8],
    salt_bytes: &[u8],
    sid: &str,
) -> Result<[u8; 32], LtxClaimError> {
    if server_pub_bytes.len() != 65 {
        return Err(LtxClaimError::Other(
            "建立加密会话失败：服务端公钥长度异常".to_string(),
        ));
    }
    if salt_bytes.len() != 32 {
        return Err(LtxClaimError::Other(
            "建立加密会话失败：服务端盐值长度异常".to_string(),
        ));
    }

    let peer_pub = UnparsedPublicKey::new(&ECDH_P256, server_pub_bytes);
    let info_str = format!("{}:{}", LTX_AAD_TAG, sid);
    let inner = agree_ephemeral(priv_key, &peer_pub, |shared| {
        let salt = Salt::new(HKDF_SHA256, salt_bytes);
        let prk = salt.extract(shared);
        let info = [info_str.as_bytes()];
        let okm = prk
            .expand(&info, Aes256KeyLen)
            .map_err(|_| LtxClaimError::Other("建立加密会话失败：密钥派生失败".to_string()))?;
        let mut out = [0u8; 32];
        okm.fill(&mut out)
            .map_err(|_| LtxClaimError::Other("建立加密会话失败：密钥填充失败".to_string()))?;
        Ok(out)
    })
    .map_err(|_| LtxClaimError::Other("建立加密会话失败：ECDH 密钥协商失败".to_string()))?;
    inner
}

fn build_aad(
    sid: &str,
    rid: &str,
    method: &str,
    path_and_query: &str,
    status: u16,
    encoding: &str,
) -> Result<Vec<u8>, LtxClaimError> {
    serde_json::to_vec(&serde_json::json!([
        LTX_AAD_TAG,
        sid,
        rid,
        method.to_ascii_uppercase(),
        path_and_query,
        status,
        encoding
    ]))
    .map_err(|e| LtxClaimError::Other(format!("构造解密校验数据失败：{}", e)))
}

fn decrypt_aes_gcm(
    key_bytes: &[u8; 32],
    iv: &[u8],
    aad_bytes: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>, LtxClaimError> {
    if iv.len() != 12 {
        return Err(LtxClaimError::Other("加密响应 IV 长度无效".to_string()));
    }
    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| LtxClaimError::Other("初始化解密密钥失败".to_string()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(iv)
        .map_err(|_| LtxClaimError::Other("加密响应 IV 无效".to_string()))?;
    let mut buf = ciphertext_and_tag.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::from(aad_bytes), &mut buf)
        .map_err(|_| LtxClaimError::Other("站点加密响应解密失败".to_string()))?;
    Ok(plain.to_vec())
}

fn gunzip_capped(compressed: &[u8]) -> Result<Vec<u8>, LtxClaimError> {
    let decoder = GzDecoder::new(compressed);
    let mut limited = decoder.take(MAX_DECOMPRESSED_BYTES + 1);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| LtxClaimError::Other(format!("解压加密响应失败：{}", e)))?;
    if out.len() as u64 > MAX_DECOMPRESSED_BYTES {
        return Err(LtxClaimError::Other(
            "解压后响应内容超过 10 MB 上限，已中止读取".to_string(),
        ));
    }
    Ok(out)
}

/// 解密 `application/vnd.ltx.encrypted+json` 或 `application/vnd.ltx.encrypted+bin` 响应体
fn decrypt_ltx_response(
    res: &HttpResponse,
    key_bytes: &[u8; 32],
    sid: &str,
    rid: &str,
    method: &str,
    path_and_query: &str,
) -> Result<serde_json::Value, LtxClaimError> {
    let mime = content_type_mime(res);
    let (encoding, iv, ciphertext): (String, Vec<u8>, Vec<u8>) =
        if mime == "application/vnd.ltx.encrypted+json" {
            let env: EncryptedJsonEnvelope = serde_json::from_slice(&res.body)
                .map_err(|_| LtxClaimError::Other("加密响应 JSON 格式无效".to_string()))?;
            if env.v != 1
                || env.sid != sid
                || env.rid != rid
                || (env.encoding != "identity" && env.encoding != "gzip")
            {
                return Err(LtxClaimError::Other("加密响应元信息校验失败".to_string()));
            }
            let iv = decode_b64url(&env.iv)?;
            let ct = decode_b64url(&env.body)?;
            (env.encoding, iv, ct)
        } else if mime == "application/vnd.ltx.encrypted+bin" {
            let b = &res.body;
            if b.len() < 18 || b[0] != 2 {
                return Err(LtxClaimError::Other("二进制加密响应格式无效".to_string()));
            }
            let encoding = match b[1] {
                0 => "identity".to_string(),
                1 => "gzip".to_string(),
                _ => return Err(LtxClaimError::Other("二进制加密响应压缩标识无效".to_string())),
            };
            let iv = b[2..14].to_vec();
            let sid_len = u16::from_be_bytes([b[14], b[15]]) as usize;
            let rid_len = u16::from_be_bytes([b[16], b[17]]) as usize;
            if sid_len == 0 || sid_len > 128 || rid_len < 16 || rid_len > 128 {
                return Err(LtxClaimError::Other("二进制加密响应头部长度无效".to_string()));
            }
            let header_end = 18 + sid_len + rid_len;
            if header_end + 16 > b.len() {
                return Err(LtxClaimError::Other("二进制加密响应长度不完整".to_string()));
            }
            let got_sid = std::str::from_utf8(&b[18..18 + sid_len])
                .map_err(|_| LtxClaimError::Other("二进制加密响应 SID 无效".to_string()))?;
            let got_rid = std::str::from_utf8(&b[18 + sid_len..header_end])
                .map_err(|_| LtxClaimError::Other("二进制加密响应 RID 无效".to_string()))?;
            if got_sid != sid || got_rid != rid {
                return Err(LtxClaimError::Other("二进制加密响应会话标识不匹配".to_string()));
            }
            (encoding, iv, b[header_end..].to_vec())
        } else {
            return Err(LtxClaimError::Other(format!(
                "站点返回了非加密响应（{}）",
                if mime.is_empty() { "未知类型" } else { &mime }
            )));
        };

    let aad = build_aad(sid, rid, method, path_and_query, res.status, &encoding)?;
    let plain = decrypt_aes_gcm(key_bytes, &iv, &aad, &ciphertext)?;
    let raw_json = if encoding == "gzip" {
        gunzip_capped(&plain)?
    } else {
        plain
    };
    serde_json::from_slice(&raw_json)
        .map_err(|_| LtxClaimError::Other("解密后的 JSON 解析失败".to_string()))
}

fn parse_claim_payload(
    res: &HttpResponse,
    key_bytes: &[u8; 32],
    sid: &str,
    rid: &str,
    path_and_query: &str,
) -> Result<serde_json::Value, LtxClaimError> {
    let mime = content_type_mime(res);
    if mime == "application/vnd.ltx.encrypted+json"
        || mime == "application/vnd.ltx.encrypted+bin"
    {
        return decrypt_ltx_response(res, key_bytes, sid, rid, "POST", path_and_query);
    }
    if mime == "application/json" {
        return serde_json::from_slice(&res.body)
            .map_err(|_| LtxClaimError::Other(format!("站点返回 HTTP {}（JSON 解析失败）", res.status)));
    }
    Err(LtxClaimError::Other(format!(
        "站点返回了未预期的响应（HTTP {}）",
        res.status
    )))
}

async fn negotiate_session(
    http: &HttpClient,
    origin: &str,
    cookie: Option<&str>,
) -> Result<LtxCryptoSession, LtxClaimError> {
    let rng = SystemRandom::new();
    let priv_key = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| LtxClaimError::Other("生成临时 ECDH 密钥失败".to_string()))?;
    let pub_key = priv_key
        .compute_public_key()
        .map_err(|_| LtxClaimError::Other("计算临时 ECDH 公钥失败".to_string()))?;

    let req_body = serde_json::json!({
        "v": 1,
        "publicKey": encode_b64url(pub_key.as_ref()),
    })
    .to_string();

    let session_url = format!("{}/api/crypto/session", origin);
    let referer = format!("{}/", origin);
    let res = http
        .post_json(
            &session_url,
            &req_body,
            cookie,
            &[("Origin", origin), ("Referer", &referer)],
            20_000,
        )
        .await
        .map_err(|e| LtxClaimError::Other(e.reason))?;

    if cf_challenge(&res) {
        return Err(LtxClaimError::Other(
            "站点弹出了 Cloudflare 验证，暂时访问不了（稍后再试）".to_string(),
        ));
    }

    if res.status < 200 || res.status >= 300 {
        if content_type_mime(&res) == "application/json" {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&res.body) {
                let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("");
                if res.status == 403 && reason == "verify" {
                    return Err(LtxClaimError::AuthRequired);
                }
                if let Some(msg) = v.get("error").and_then(|x| x.as_str()) {
                    if !msg.trim().is_empty() {
                        return Err(LtxClaimError::Other(format!(
                            "建立加密会话失败（HTTP {}：{}）",
                            res.status,
                            msg.trim()
                        )));
                    }
                }
            }
        }
        return Err(LtxClaimError::Other(format!(
            "建立加密会话失败（HTTP {}）",
            res.status
        )));
    }

    let parsed: SessionResp = serde_json::from_slice(&res.body)
        .map_err(|_| LtxClaimError::Other("解析加密会话响应失败".to_string()))?;
    if parsed.v != 1 || parsed.sid.trim().is_empty() || parsed.expires_at <= now_ms() {
        return Err(LtxClaimError::Other("站点返回的加密会话参数无效".to_string()));
    }

    let server_pub = decode_b64url(&parsed.public_key)?;
    let salt = decode_b64url(&parsed.salt)?;
    let key_bytes = derive_session_key(priv_key, &server_pub, &salt, &parsed.sid)?;

    Ok(LtxCryptoSession {
        sid: parsed.sid,
        key_bytes,
        expires_at_ms: parsed.expires_at,
    })
}

async fn get_or_negotiate_session(
    http: &HttpClient,
    origin: &str,
    cookie: Option<&str>,
) -> Result<LtxCryptoSession, LtxClaimError> {
    let key = session_cache_key(origin, cookie);
    let now = now_ms();
    if let Some(cached) = LTX_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        if cached.expires_at_ms > now + SESSION_BUFFER_MS {
            return Ok(cached);
        }
    }

    let fresh = negotiate_session(http, origin, cookie).await?;
    let mut map = LTX_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= MAX_SESSION_CACHE_ENTRIES && !map.contains_key(&key) {
        map.clear();
    }
    map.insert(key, fresh.clone());
    Ok(fresh)
}

fn evict_session_if_matches(origin: &str, cookie: Option<&str>, sid: &str) {
    let key = session_cache_key(origin, cookie);
    let mut map = LTX_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(&key).map(|s| s.sid.as_str()) == Some(sid) {
        map.remove(&key);
    }
}

fn format_quota_exceeded_msg(payload: &serde_json::Value) -> String {
    let limit = payload
        .get("quota")
        .and_then(|q| q.get("limit"))
        .and_then(|v| v.as_u64());
    match limit {
        Some(n) if n <= 60 => format!(
            "ltxlib 今日领取额度已用完（当前为游客上限 {} 次/天；若浏览器已登录账号，请在「来源」重新粘贴 Cookie）",
            n
        ),
        Some(n) => format!("ltxlib 今日领取额度已用完（当前上限 {} 次/天）", n),
        None => "ltxlib 今日领取额度已用完".to_string(),
    }
}

/// 通过 ltxlib 加密接口 `/api/resources/claim` 按需领取真实磁力/ed2k 链接。
/// 返回的 map 以 `link_cache_key(code, resource_id)` 为键，对应真实链接字符串。
pub async fn claim_ltx_resources(
    http: &HttpClient,
    base_url: &str,
    cookie: Option<&str>,
    items: &[LtxClaimReq],
) -> Result<HashMap<String, String>, LtxClaimError> {
    let mut out = HashMap::new();
    if items.is_empty() {
        return Ok(out);
    }

    let parsed_base = url::Url::parse(base_url)
        .map_err(|_| LtxClaimError::Other("ltxlib 站点地址无效".to_string()))?;
    let origin = parsed_base.origin().ascii_serialization();

    // 先查本地内存缓存，并按 (code_upper, resource_id) 去重，避免同一影片重复扣减配额
    let mut pending: Vec<(String, Option<String>)> = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    {
        let cache = LTX_LINK_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        for req in items {
            let code_up = req.code.trim().to_ascii_uppercase();
            if code_up.is_empty() {
                continue;
            }
            let rid = req
                .resource_id
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let ck = link_cache_key(&code_up, rid.as_deref());
            if !seen_keys.insert(ck.clone()) {
                continue;
            }
            let gkey = global_link_cache_key(&origin, &code_up, rid.as_deref());
            if let Some(cached_link) = cache.get(&gkey) {
                out.insert(ck, cached_link.clone());
            } else {
                pending.push((code_up, rid));
            }
        }
    }

    if pending.is_empty() {
        return Ok(out);
    }

    let req_items: Vec<ClaimItemBody<'_>> = pending
        .iter()
        .map(|(code, rid)| ClaimItemBody {
            code: code.as_str(),
            resource_id: rid.as_deref(),
        })
        .collect();
    let body = serde_json::json!({ "items": req_items }).to_string();

    let claim_url = format!("{}/api/resources/claim", origin);
    let path_and_query = url::Url::parse(&claim_url)
        .map(|u| {
            let q = u.query().map(|x| format!("?{}", x)).unwrap_or_default();
            format!("{}{}", u.path(), q)
        })
        .unwrap_or_else(|_| "/api/resources/claim".to_string());
    let referer = format!("{}/", origin);
    let rng = SystemRandom::new();

    for attempt in 0..2 {
        let session = get_or_negotiate_session(http, &origin, cookie).await?;
        let mut rid_bytes = [0u8; 16];
        rng.fill(&mut rid_bytes)
            .map_err(|_| LtxClaimError::Other("生成请求随机数失败".to_string()))?;
        let rid = encode_b64url(&rid_bytes);

        let res = http
            .post_json(
                &claim_url,
                &body,
                cookie,
                &[
                    ("Origin", &origin),
                    ("Referer", &referer),
                    ("X-LTX-Session", &session.sid),
                    ("X-LTX-Request", &rid),
                ],
                25_000,
            )
            .await
            .map_err(|e| LtxClaimError::Other(e.reason))?;

        if cf_challenge(&res) {
            return Err(LtxClaimError::Other(
                "站点弹出了 Cloudflare 验证，暂时访问不了（稍后再试）".to_string(),
            ));
        }

        let payload =
            parse_claim_payload(&res, &session.key_bytes, &session.sid, &rid, &path_and_query)?;
        let reason = payload.get("reason").and_then(|v| v.as_str()).unwrap_or("");

        if res.status == 428 && reason == "cryptoSession" && attempt == 0 {
            evict_session_if_matches(&origin, cookie, &session.sid);
            continue;
        }
        if res.status == 403 && reason == "verify" {
            return Err(LtxClaimError::AuthRequired);
        }
        if res.status == 429 && reason == "dailyQuotaExceeded" {
            return Err(LtxClaimError::QuotaExceeded(format_quota_exceeded_msg(
                &payload,
            )));
        }
        if res.status < 200 || res.status >= 300 {
            let err_msg = payload
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let msg = match err_msg {
                Some(m) => format!("领取资源链接失败（HTTP {}：{}）", res.status, m),
                None => format!("领取资源链接失败（HTTP {}）", res.status),
            };
            return Err(LtxClaimError::Other(msg));
        }

        if let Some(results) = payload.get("results").and_then(|v| v.as_array()) {
            let mut cache = LTX_LINK_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_LINK_CACHE_ENTRIES {
                cache.clear();
            }
            for entry in results {
                let Some(code_str) = entry.get("code").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(link_str) = entry.get("link").and_then(|v| v.as_str()) else {
                    continue;
                };
                let code_up = code_str.trim().to_ascii_uppercase();
                let link_clean = link_str.trim().to_string();
                if code_up.is_empty() || link_clean.is_empty() {
                    continue;
                }
                let res_id = entry
                    .get("resourceId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());

                let ck = link_cache_key(&code_up, res_id);
                let gkey = global_link_cache_key(&origin, &code_up, res_id);
                cache.insert(gkey, link_clean.clone());
                out.insert(ck, link_clean.clone());

                let base_ck = link_cache_key(&code_up, None);
                if seen_keys.contains(&base_ck) {
                    let base_gkey = global_link_cache_key(&origin, &code_up, None);
                    cache.insert(base_gkey, link_clean.clone());
                    out.insert(base_ck, link_clean);
                }
            }
        }
        return Ok(out);
    }

    Err(LtxClaimError::Other("加密会话重试次数耗尽".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use ring::aead::{SealingKey, BoundKey, NonceSequence};
    use ring::agreement::agree_ephemeral;
    use std::collections::HashMap;
    use std::io::Write;

    struct OneNonce(Option<[u8; 12]>);
    impl NonceSequence for OneNonce {
        fn advance(&mut self) -> Result<Nonce, ring::error::Unspecified> {
            let iv = self.0.take().ok_or(ring::error::Unspecified)?;
            Ok(Nonce::assume_unique_for_key(iv))
        }
    }

    fn seal_payload(
        key_bytes: &[u8; 32],
        iv: [u8; 12],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Vec<u8> {
        let unbound = UnboundKey::new(&AES_256_GCM, key_bytes).unwrap();
        let mut sealing = SealingKey::new(unbound, OneNonce(Some(iv)));
        let mut buf = plaintext.to_vec();
        sealing.seal_in_place_append_tag(Aad::from(aad), &mut buf).unwrap();
        buf
    }

    #[test]
    fn test_derive_session_key_agreement() {
        let rng = SystemRandom::new();
        let client_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let client_pub = client_priv.compute_public_key().unwrap();

        let server_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let server_pub = server_priv.compute_public_key().unwrap();

        let mut salt = [0u8; 32];
        rng.fill(&mut salt).unwrap();
        let sid = "sid-test-123";

        let client_key =
            derive_session_key(client_priv, server_pub.as_ref(), &salt, sid).unwrap();

        let info_str = format!("{}:{}", LTX_AAD_TAG, sid);
        let server_key = agree_ephemeral(
            server_priv,
            &UnparsedPublicKey::new(&ECDH_P256, client_pub.as_ref()),
            |shared| {
                let s = Salt::new(HKDF_SHA256, &salt);
                let prk = s.extract(shared);
                let info = [info_str.as_bytes()];
                let okm = prk.expand(&info, Aes256KeyLen).unwrap();
                let mut out = [0u8; 32];
                okm.fill(&mut out).unwrap();
                out
            },
        )
        .unwrap();

        assert_eq!(client_key, server_key);
    }

    #[test]
    fn test_decrypt_ltx_response_all_formats_and_aad_checks() {
        let key_bytes = [0x42u8; 32];
        let iv = [0x11u8; 12];
        let sid = "sid-abc";
        let rid = "rid-0123456789abcdef";
        let path = "/api/resources/claim";
        let plain_json = br#"{"results":[{"code":"EBWH-111","link":"ed2k://|file|a.mp4|10|0123456789abcdef0123456789abcdef|/"}]}"#;

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(plain_json).unwrap();
        let gzipped = gz.finish().unwrap();

        // 1. +json identity
        let aad_id = build_aad(sid, rid, "POST", path, 200, "identity").unwrap();
        let ct_id = seal_payload(&key_bytes, iv, &aad_id, plain_json);
        let env_id = serde_json::json!({
            "v": 1,
            "sid": sid,
            "rid": rid,
            "encoding": "identity",
            "iv": encode_b64url(&iv),
            "body": encode_b64url(&ct_id),
        })
        .to_string()
        .into_bytes();
        let mut h_json = HashMap::new();
        h_json.insert(
            "content-type".to_string(),
            "application/vnd.ltx.encrypted+json".to_string(),
        );
        let r1 = HttpResponse {
            status: 200,
            headers: h_json.clone(),
            body: env_id.clone(),
        };
        let v1 = decrypt_ltx_response(&r1, &key_bytes, sid, rid, "POST", path).unwrap();
        assert_eq!(v1["results"][0]["code"], "EBWH-111");

        // 2. +json gzip
        let aad_gz = build_aad(sid, rid, "POST", path, 200, "gzip").unwrap();
        let ct_gz = seal_payload(&key_bytes, iv, &aad_gz, &gzipped);
        let env_gz = serde_json::json!({
            "v": 1,
            "sid": sid,
            "rid": rid,
            "encoding": "gzip",
            "iv": encode_b64url(&iv),
            "body": encode_b64url(&ct_gz),
        })
        .to_string()
        .into_bytes();
        let r2 = HttpResponse {
            status: 200,
            headers: h_json,
            body: env_gz,
        };
        let v2 = decrypt_ltx_response(&r2, &key_bytes, sid, rid, "POST", path).unwrap();
        assert_eq!(v2["results"][0]["code"], "EBWH-111");

        // 3. +bin identity & +bin gzip
        let mut h_bin = HashMap::new();
        h_bin.insert(
            "content-type".to_string(),
            "application/vnd.ltx.encrypted+bin".to_string(),
        );
        for (flag, ct) in [(0u8, &ct_id), (1u8, &ct_gz)] {
            let mut bin = Vec::new();
            bin.push(2);
            bin.push(flag);
            bin.extend_from_slice(&iv);
            bin.extend_from_slice(&(sid.len() as u16).to_be_bytes());
            bin.extend_from_slice(&(rid.len() as u16).to_be_bytes());
            bin.extend_from_slice(sid.as_bytes());
            bin.extend_from_slice(rid.as_bytes());
            bin.extend_from_slice(ct);
            let rb = HttpResponse {
                status: 200,
                headers: h_bin.clone(),
                body: bin,
            };
            let vb = decrypt_ltx_response(&rb, &key_bytes, sid, rid, "POST", path).unwrap();
            assert_eq!(vb["results"][0]["code"], "EBWH-111");
        }

        // 4. Reject AAD mismatch (wrong path, wrong rid, wrong sid)
        assert!(decrypt_ltx_response(&r1, &key_bytes, sid, rid, "POST", "/other").is_err());
        assert!(decrypt_ltx_response(&r1, &key_bytes, sid, "wrong-rid-12345678", "POST", path).is_err());
        assert!(decrypt_ltx_response(&r1, &key_bytes, "wrong-sid", rid, "POST", path).is_err());
    }
}
