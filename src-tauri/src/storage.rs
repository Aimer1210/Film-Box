//! 配置与缓存的落盘方式：先写同目录临时文件，再改名替换目标

use serde::Serialize;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const RENAME_MAX_ATTEMPTS: usize = 5;
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(20);

/// 原子写入：加进程内互斥锁，内容先写到同目录唯一的 `<文件名>.<pid>.<seq>.tmp`，
/// flush/sync 后关闭句柄再改名覆盖目标（遇 Windows 瞬时文件锁自动短暂重试）。
/// 写到一半崩溃或断电只会留下临时文件，目标文件仍是上一次的完整内容
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{}", e))?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp = PathBuf::from(tmp);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入失败：{}", e));
    }

    let mut last_err = None;
    for attempt in 0..RENAME_MAX_ATTEMPTS {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt + 1 < RENAME_MAX_ATTEMPTS => {
                last_err = Some(e);
                std::thread::sleep(RENAME_RETRY_DELAY);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("保存失败：{}", e));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(format!(
        "保存失败：{}",
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "未知错误".into())
    ))
}

/// 以带缩进的 JSON 原子写入
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| format!("序列化失败：{}", e))?;
    write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_replaces_existing_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("filmbox_storage_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("state.json");

        // 目录不存在也能写
        write_atomic(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");

        // 覆盖已有文件
        write_atomic(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");

        let leftover = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover, "临时文件不应残留");

        let json_path = dir.join("data.json");
        write_json_atomic(&json_path, &serde_json::json!({ "a": 1 })).unwrap();
        let raw = fs::read_to_string(&json_path).unwrap();
        assert_eq!(raw, "{\n  \"a\": 1\n}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_write_json_atomic_succeeds_without_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!("filmbox_storage_mt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("concurrent.json");

        let handles: Vec<_> = (0..8)
            .map(|t| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for i in 0..10 {
                        write_json_atomic(&p, &serde_json::json!({ "t": t, "i": i })).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.get("t").is_some() && parsed.get("i").is_some());

        let leftover = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover, "并发写入后不应残留临时文件");

        let _ = fs::remove_dir_all(&dir);
    }
}
