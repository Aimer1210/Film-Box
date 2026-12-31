use crate::http::detect_system_proxy;
use reqwest::header::{ACCEPT, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::process::Command;

const GITHUB_REPO: &str = "Aimer1210/Film-Box";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 解压更新包的最长等待时间（只解两个小文件，正常几秒内完成；超时说明进程卡住了）
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(300);
const MIN_EXE_BYTES: u64 = 1_000_000;

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResult {
    pub ok: bool,
    #[serde(rename = "currentVersion")]
    pub current_version: String,
    #[serde(rename = "latestVersion")]
    pub latest_version: String,
    #[serde(rename = "hasUpdate")]
    pub has_update: bool,
    #[serde(rename = "releaseName")]
    pub release_name: String,
    pub notes: String,
    #[serde(rename = "downloadUrl")]
    pub download_url: String,
    #[serde(rename = "assetName")]
    pub asset_name: String,
    #[serde(rename = "assetSize")]
    pub asset_size: u64,
    pub digest: String,
    #[serde(rename = "htmlUrl")]
    pub html_url: String,
    #[serde(rename = "viaProxy")]
    pub via_proxy: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgressPayload {
    pub stage: String, // "downloading" | "verifying" | "extracting" | "replacing" | "done"
    pub downloaded: u64,
    pub total: u64,
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

pub fn is_newer_version(remote: &str, local: &str) -> bool {
    match (parse_semver(remote), parse_semver(local)) {
        (Some(r), Some(l)) => r > l,
        _ => false,
    }
}

/// GitHub Release 资产下载时会跳转到的 CDN 域名
const RELEASE_CDN_HOSTS: [&str; 2] = [
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 更新包只允许来自本项目的 GitHub Release 资产（或其跳转到的 CDN），
/// 不放行任意仓库的任意文件
fn is_allowed_download_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" || u.port().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    if RELEASE_CDN_HOSTS.contains(&h.as_str()) {
        return true;
    }
    if h != "github.com" {
        return false;
    }
    // 路径必须是 /<owner>/<repo>/releases/download/<tag>/<file>
    let mut repo_parts = GITHUB_REPO.splitn(2, '/');
    let (Some(owner), Some(repo)) = (repo_parts.next(), repo_parts.next()) else {
        return false;
    };
    let mut segs = u.path().trim_start_matches('/').split('/');
    let owner_ok = segs.next().is_some_and(|s| s.eq_ignore_ascii_case(owner));
    let repo_ok = segs.next().is_some_and(|s| s.eq_ignore_ascii_case(repo));
    let kind = segs.next();
    let action = segs.next();
    let has_tag = segs.next().is_some_and(|t| !t.is_empty());
    let has_file = segs.next().is_some_and(|f| !f.is_empty());
    owner_ok
        && repo_ok
        && kind == Some("releases")
        && action == Some("download")
        && has_tag
        && has_file
}

fn build_client(timeout_secs: u64) -> Result<(reqwest::Client, bool), String> {
    let proxy_info = detect_system_proxy();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::limited(10));

    let mut via_proxy = false;
    if proxy_info.mode == "proxy" {
        if let (Some(h), Some(p)) = (&proxy_info.host, proxy_info.port) {
            let proxy_url = format!("http://{}:{}", h, p);
            let proxy = reqwest::Proxy::all(&proxy_url)
                .map_err(|e| format!("代理配置无效：{}", e))?;
            builder = builder.proxy(proxy);
            via_proxy = true;
        }
    } else {
        builder = builder.no_proxy();
    }

    let client = builder
        .build()
        .map_err(|e| format!("初始化网络客户端失败：{}", e))?;
    Ok((client, via_proxy))
}

/// 启动时清理上次原地更新残留的 `.old` / `.new` 文件
pub fn cleanup_old_exe() {
    let Ok(cur) = std::env::current_exe() else {
        return;
    };
    for suffix in ["old", "new"] {
        let mut p = cur.as_os_str().to_os_string();
        p.push(format!(".{}", suffix));
        let path = PathBuf::from(p);
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
}

pub async fn check_update() -> UpdateCheckResult {
    let cur = current_version().to_string();
    let (client, via_proxy) = match build_client(20) {
        Ok(v) => v,
        Err(reason) => {
            return UpdateCheckResult {
                ok: false,
                current_version: cur,
                latest_version: String::new(),
                has_update: false,
                release_name: String::new(),
                notes: String::new(),
                download_url: String::new(),
                asset_name: String::new(),
                asset_size: 0,
                digest: String::new(),
                html_url: String::new(),
                via_proxy: false,
                reason,
            };
        }
    };

    let api_url = format!("https://api.github.com/repos/{}/releases/latest", GITHUB_REPO);
    let ua = format!("Film-Box/{}", cur);
    let resp = match client
        .get(&api_url)
        .header(USER_AGENT, ua)
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let hint = if !via_proxy {
                "（如直连 GitHub 较慢或失败，请开启系统代理后重试）"
            } else {
                ""
            };
            return UpdateCheckResult {
                ok: false,
                current_version: cur,
                latest_version: String::new(),
                has_update: false,
                release_name: String::new(),
                notes: String::new(),
                download_url: String::new(),
                asset_name: String::new(),
                asset_size: 0,
                digest: String::new(),
                html_url: String::new(),
                via_proxy,
                reason: format!("连接 GitHub 检查更新失败：{}{}", e, hint),
            };
        }
    };

    if !resp.status().is_success() {
        return UpdateCheckResult {
            ok: false,
            current_version: cur,
            latest_version: String::new(),
            has_update: false,
            release_name: String::new(),
            notes: String::new(),
            download_url: String::new(),
            asset_name: String::new(),
            asset_size: 0,
            digest: String::new(),
            html_url: String::new(),
            via_proxy,
            reason: format!("GitHub 接口返回 HTTP {}", resp.status().as_u16()),
        };
    }

    let body_bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return UpdateCheckResult {
                ok: false,
                current_version: cur,
                latest_version: String::new(),
                has_update: false,
                release_name: String::new(),
                notes: String::new(),
                download_url: String::new(),
                asset_name: String::new(),
                asset_size: 0,
                digest: String::new(),
                html_url: String::new(),
                via_proxy,
                reason: format!("读取版本信息失败：{}", e),
            };
        }
    };

    let rel: GhRelease = match serde_json::from_slice(&body_bytes) {
        Ok(r) => r,
        Err(e) => {
            return UpdateCheckResult {
                ok: false,
                current_version: cur,
                latest_version: String::new(),
                has_update: false,
                release_name: String::new(),
                notes: String::new(),
                download_url: String::new(),
                asset_name: String::new(),
                asset_size: 0,
                digest: String::new(),
                html_url: String::new(),
                via_proxy,
                reason: format!("解析版本信息失败：{}", e),
            };
        }
    };

    let latest = rel.tag_name.trim_start_matches(['v', 'V']).to_string();
    let has_update = is_newer_version(&rel.tag_name, &cur);
    let asset = rel
        .assets
        .iter()
        .find(|a| {
            let n = a.name.to_ascii_lowercase();
            n.ends_with(".zip") && n.contains("windows")
        })
        .or_else(|| {
            rel.assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
        });

    let (download_url, asset_name, asset_size, digest) = match asset {
        Some(a) => (
            a.browser_download_url.clone(),
            a.name.clone(),
            a.size,
            a.digest.clone().unwrap_or_default(),
        ),
        None => (String::new(), String::new(), 0, String::new()),
    };

    UpdateCheckResult {
        ok: true,
        current_version: cur,
        latest_version: latest,
        has_update,
        release_name: rel.name,
        notes: rel.body,
        download_url,
        asset_name,
        asset_size,
        digest,
        html_url: rel.html_url,
        via_proxy,
        reason: String::new(),
    }
}

fn emit_progress(app: &AppHandle, stage: &str, downloaded: u64, total: u64, message: &str) {
    let percent = if total > 0 {
        ((downloaded as f64 / total as f64) * 100.0).min(100.0).round() as u8
    } else if stage == "done" {
        100
    } else {
        0
    };
    let _ = app.emit(
        "update-progress",
        UpdateProgressPayload {
            stage: stage.to_string(),
            downloaded,
            total,
            percent,
            message: message.to_string(),
        },
    );
}

fn ps_single_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "''"))
}

/// 把 GitHub 资产的 digest 字段规范化为 64 位小写十六进制；格式不合法返回 None
fn normalize_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    let hex = body.trim().to_ascii_lowercase();
    let is_sha256_hex =
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    is_sha256_hex.then_some(hex)
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 计算文件的 SHA-256（小写十六进制）
fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut f = fs::File::open(path).map_err(|e| format!("读取更新包失败：{}", e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("读取更新包失败：{}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(hasher.finalize().as_slice()))
}

/// 校验更新包的 SHA256，然后只解出需要替换的文件
async fn verify_and_extract_zip(
    zip_path: &Path,
    extract_dir: &Path,
    expected_hex: &str,
) -> Result<(), String> {
    // 哈希在 Rust 内计算并比对，校验值不再进入 PowerShell 脚本
    let zip = zip_path.to_path_buf();
    let actual_hex = tauri::async_runtime::spawn_blocking(move || sha256_file(&zip))
        .await
        .map_err(|e| format!("校验更新包失败：{}", e))??;
    if actual_hex != expected_hex {
        return Err(format!(
            "SHA256 校验失败：期望 {}，实际 {}",
            expected_hex, actual_hex
        ));
    }

    extract_update_zip(zip_path, extract_dir).await
}

/// 只从更新包里取出要替换的两个文件：主程序（优先 FilmBox.exe，否则包内顶层的第一个 .exe）
/// 和 bin/es.exe。ffmpeg、模型、onnxruntime 不随主程序更新，不再解出来，几秒即可完成
///
/// 脚本里不含格式占位符：PowerShell 的花括号与 `format!` 的写法冲突，路径用占位单词替换进去
const EXTRACT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop';
Add-Type -AssemblyName System.IO.Compression.FileSystem;
$dest = __DEST__;
$zip = [IO.Compression.ZipFile]::OpenRead(__ZIP__);
try {
  $main = $null;
  foreach ($e in $zip.Entries) {
    $n = $e.FullName.Replace('\', '/');
    if ($n -ieq 'FilmBox.exe') { $main = $e; break }
  }
  if (-not $main) {
    foreach ($e in $zip.Entries) {
      $n = $e.FullName.Replace('\', '/');
      if ($n -notmatch '/' -and $n -like '*.exe') { $main = $e; break }
    }
  }
  if (-not $main) { throw 'update package has no FilmBox.exe' }
  [IO.Compression.ZipFileExtensions]::ExtractToFile($main, (Join-Path $dest 'FilmBox.exe'), $true);
  foreach ($e in $zip.Entries) {
    $n = $e.FullName.Replace('\', '/');
    if ($n -ieq 'bin/es.exe') {
      $bin = Join-Path $dest 'bin';
      [void](New-Item -ItemType Directory -Force -Path $bin);
      [IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path $bin 'es.exe'), $true);
      break
    }
  }
} finally { $zip.Dispose() }
"#;

fn build_extract_script(zip_path: &Path, extract_dir: &Path) -> String {
    // 两个路径都以单引号字面量写入脚本（内部单引号已 doubled）
    EXTRACT_SCRIPT
        .replace("__DEST__", &ps_single_quote(extract_dir))
        .replace("__ZIP__", &ps_single_quote(zip_path))
}

/// 解压更新包。超过 EXTRACT_TIMEOUT 仍未结束则终止 powershell（future 被丢弃时 kill_on_drop 生效）
async fn extract_update_zip(zip_path: &Path, extract_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(extract_dir).map_err(|e| format!("创建解压目录失败：{}", e))?;
    let script = build_extract_script(zip_path, extract_dir);
    let run = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let out = match tokio::time::timeout(EXTRACT_TIMEOUT, run).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format!("无法调用解压工具：{}", e)),
        Err(_) => return Err("解压更新包超时，已终止".to_string()),
    };

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "解压更新包失败".to_string()
        } else {
            format!("解压更新包失败：{}", err.chars().take(200).collect::<String>())
        });
    }
    Ok(())
}

fn find_new_exe(extract_dir: &Path) -> Option<PathBuf> {
    let preferred = extract_dir.join("FilmBox.exe");
    if preferred.is_file() {
        return Some(preferred);
    }
    let entries = fs::read_dir(extract_dir).ok()?;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file()
            && p.extension()
                .and_then(|x| x.to_str())
                .map(|x| x.eq_ignore_ascii_case("exe"))
                .unwrap_or(false)
        {
            return Some(p);
        }
    }
    None
}

/// 下载便携版 ZIP → SHA256 校验 → 解压 → 原子替换当前 exe（失败自动回滚）
/// 返回替换完成后的新可执行文件路径，由调用方释放单实例锁并启动新进程。
pub async fn download_and_replace_exe(
    app: &AppHandle,
    download_url: &str,
    expected_digest: &str,
) -> Result<PathBuf, String> {
    if !is_allowed_download_url(download_url) {
        return Err("更新包地址无效（仅允许从本项目的 GitHub Release 下载）".to_string());
    }
    // 校验值必须存在且为合法的 SHA-256：缺失或格式不对一律拒绝更新，不再静默跳过校验
    let Some(expected_hex) = normalize_digest(expected_digest) else {
        return Err(
            "GitHub 没有提供有效的 SHA256 校验值，已取消更新（请稍后重试或手动下载）".to_string(),
        );
    };

    let cur_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{}", e))?;
    let cur_dir = cur_exe
        .parent()
        .ok_or_else(|| "无法确定当前程序所在目录".to_string())?;

    let (client, via_proxy) = build_client(300)?;
    emit_progress(app, "downloading", 0, 0, "正在连接 GitHub 下载更新包…");

    let ua = format!("film-download/{}", current_version());
    let mut resp = client
        .get(download_url)
        .header(USER_AGENT, ua)
        .send()
        .await
        .map_err(|e| {
            let hint = if !via_proxy { "（可开启系统代理后重试）" } else { "" };
            format!("下载更新包失败：{}{}", e, hint)
        })?;

    if !resp.status().is_success() {
        return Err(format!("下载返回 HTTP {}", resp.status().as_u16()));
    }

    let total = resp.content_length().unwrap_or(0);
    let work_dir = std::env::temp_dir().join(format!("videodl-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("创建临时目录失败：{}", e))?;

    let zip_path = work_dir.join("update.zip");
    let extract_dir = work_dir.join("extracted");

    let download_res: Result<(), String> = async {
        let mut file =
            fs::File::create(&zip_path).map_err(|e| format!("创建更新文件失败：{}", e))?;
        let mut downloaded: u64 = 0;
        let mut last_emit = Instant::now();

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("下载中断：{}", e))?
        {
            file.write_all(&chunk)
                .map_err(|e| format!("写入更新包失败：{}", e))?;
            downloaded += chunk.len() as u64;
            if last_emit.elapsed() >= Duration::from_millis(120) {
                emit_progress(app, "downloading", downloaded, total, "正在下载更新包…");
                last_emit = Instant::now();
            }
        }
        file.flush().map_err(|e| format!("写入更新包失败：{}", e))?;
        emit_progress(app, "downloading", downloaded, total.max(downloaded), "下载完成");
        Ok(())
    }
    .await;

    if let Err(e) = download_res {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(e);
    }

    emit_progress(
        app,
        "verifying",
        total,
        total,
        "正在校验 SHA256 并解压更新包…",
    );
    if let Err(e) = verify_and_extract_zip(&zip_path, &extract_dir, &expected_hex).await {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(e);
    }

    let Some(extracted_exe) = find_new_exe(&extract_dir) else {
        let _ = fs::remove_dir_all(&work_dir);
        return Err("更新包中未找到主程序可执行文件".to_string());
    };
    let meta = fs::metadata(&extracted_exe).map_err(|e| format!("读取新版程序失败：{}", e))?;
    if meta.len() < MIN_EXE_BYTES {
        let _ = fs::remove_dir_all(&work_dir);
        return Err("解压出的新版程序体积异常，已中止替换".to_string());
    }

    emit_progress(app, "replacing", total, total, "正在替换程序并准备重启…");

    // 复制到同目录 `.new`，确保与 cur_exe 在同一盘符以保证 rename 原子生效
    let mut new_os = cur_exe.as_os_str().to_os_string();
    new_os.push(".new");
    let new_exe = PathBuf::from(new_os);

    let mut old_os = cur_exe.as_os_str().to_os_string();
    old_os.push(".old");
    let old_exe = PathBuf::from(old_os);

    let _ = fs::remove_file(&new_exe);
    let _ = fs::remove_file(&old_exe);

    if let Err(e) = fs::copy(&extracted_exe, &new_exe) {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(format!("无法写入程序所在目录（检查目录写权限）：{}", e));
    }

    // 顺手同步更新 bin/es.exe（如有，失败不阻断主程序升级）
    let extracted_es = extract_dir.join("bin").join("es.exe");
    let target_bin = cur_dir.join("bin");
    if extracted_es.is_file() {
        let _ = fs::create_dir_all(&target_bin);
        let _ = fs::copy(&extracted_es, target_bin.join("es.exe"));
    }

    let _ = fs::remove_dir_all(&work_dir);

    // 原子重命名：cur -> old，new -> cur；第二步失败则回滚 old -> cur
    if let Err(e) = fs::rename(&cur_exe, &old_exe) {
        let _ = fs::remove_file(&new_exe);
        return Err(format!("重命名旧程序失败：{}", e));
    }
    if let Err(e) = fs::rename(&new_exe, &cur_exe) {
        let _ = fs::rename(&old_exe, &cur_exe);
        let _ = fs::remove_file(&new_exe);
        return Err(format!("替换新程序失败（已自动回滚）：{}", e));
    }

    emit_progress(app, "done", total, total, "更新完成，正在重启…");
    Ok(cur_exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_compare() {
        assert_eq!(parse_semver("v1.2.0"), Some((1, 2, 0)));
        assert_eq!(parse_semver("1.10.3-beta.1"), Some((1, 10, 3)));
        assert!(is_newer_version("v1.2.0", "1.1.0"));
        assert!(is_newer_version("v1.10.0", "1.2.0"));
        assert!(is_newer_version("2.0.0", "1.9.9"));
        assert!(!is_newer_version("v1.2.0", "1.2.0"));
        assert!(!is_newer_version("v1.1.9", "1.2.0"));
    }

    #[test]
    fn test_allowed_download_url() {
        // 本仓库的 Release 资产及其 CDN 可以
        assert!(is_allowed_download_url(
            "https://github.com/Aimer1210/Film-Box/releases/download/v1.1.0/FilmBox-v1.1.0-windows-x64.zip"
        ));
        assert!(is_allowed_download_url(
            "https://github.com/aimer1210/film-box/releases/download/v1.1.0/a.zip"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/1/a.zip"
        ));
        assert!(is_allowed_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/1/a.zip"
        ));
        // 非 https、非本仓库、非 Release 下载路径、带端口的都不行
        assert!(!is_allowed_download_url(
            "http://github.com/Aimer1210/Film-Box/releases/download/v1.1.0/a.zip"
        ));
        assert!(!is_allowed_download_url("https://evil.com/a.zip"));
        assert!(!is_allowed_download_url(
            "https://github.com/other/repo/releases/download/v1.0.0/a.zip"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Aimer1210/other-repo/releases/download/v1.0.0/a.zip"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Aimer1210/Film-Box/archive/refs/heads/main.zip"
        ));
        assert!(!is_allowed_download_url(
            "https://raw.githubusercontent.com/attacker/repo/main/evil.zip"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com:8443/Aimer1210/Film-Box/releases/download/v1.1.0/a.zip"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Aimer1210/Film-Box/releases/download/v1.1.0/"
        ));
    }

    #[test]
    fn test_normalize_digest() {
        let good = "a".repeat(64);
        assert_eq!(
            normalize_digest(&format!("sha256:{}", good)).as_deref(),
            Some(good.as_str())
        );
        assert_eq!(
            normalize_digest(&format!("SHA256:{}", good.to_ascii_uppercase())).as_deref(),
            Some(good.as_str())
        );
        assert_eq!(normalize_digest(&good).as_deref(), Some(good.as_str()));

        // 缺失、长度不对、非十六进制、其它算法、带引号或换行的注入尝试一律无效
        assert_eq!(normalize_digest(""), None);
        assert_eq!(normalize_digest("sha256:"), None);
        assert_eq!(normalize_digest(&"a".repeat(63)), None);
        assert_eq!(normalize_digest(&"g".repeat(64)), None);
        assert_eq!(normalize_digest("sha512:abcd"), None);
        let injected = format!("sha256:{}'; calc; #", "a".repeat(60));
        assert_eq!(normalize_digest(&injected), None);
        assert_eq!(
            normalize_digest(&format!("sha256:{}\nStop-Process -Name FilmBox", good)),
            None
        );
    }

    #[test]
    fn test_sha256_file() {
        let p = std::env::temp_dir().join(format!("filmbox_sha_{}.txt", std::process::id()));
        fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_file(&p);
    }

    #[tokio::test]
    async fn test_extract_only_needed_entries() {
        let base = std::env::temp_dir().join(format!("filmbox_zip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("models")).unwrap();
        fs::write(src.join("FilmBox.exe"), b"MAIN-EXE-BYTES").unwrap();
        fs::write(src.join("bin").join("es.exe"), b"ES-EXE-BYTES").unwrap();
        fs::write(src.join("bin").join("ffmpeg.exe"), vec![0u8; 1_000_000]).unwrap();
        fs::write(src.join("models").join("m.onnx"), b"MODEL").unwrap();
        let zip = base.join("update.zip");

        // 用系统自带的压缩能力打包：条目从包的顶层开始，与 GitHub Release 的 zip 结构一致
        let pack = format!(
            "Compress-Archive -Path '{}\\*' -DestinationPath '{}' -Force",
            src.display(),
            zip.display()
        );
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &pack])
            .status()
            .await
            .expect("应能启动 powershell");
        assert!(status.success(), "打包测试更新包失败");

        let dest = base.join("extracted");
        assert!(!dest.exists());
        extract_update_zip(&zip, &dest)
            .await
            .expect("解压应成功");

        assert_eq!(fs::read(dest.join("FilmBox.exe")).unwrap(), b"MAIN-EXE-BYTES");
        assert_eq!(fs::read(dest.join("bin").join("es.exe")).unwrap(), b"ES-EXE-BYTES");
        // 不随主程序更新的文件不再解出来
        assert!(!dest.join("bin").join("ffmpeg.exe").exists());
        assert!(!dest.join("models").join("m.onnx").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
