//! 配置与缓存的落盘方式：先写同目录临时文件，再改名替换目标

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// 原子写入：内容先写到同目录的 `<文件名>.tmp`，写完后改名覆盖目标。
/// 写到一半崩溃或断电只会留下临时文件，目标文件仍是上一次的完整内容
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{}", e))?;
        }
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入失败：{}", e));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存失败：{}", e));
    }
    Ok(())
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

        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        assert!(!PathBuf::from(tmp).exists(), "临时文件不应残留");

        let json_path = dir.join("data.json");
        write_json_atomic(&json_path, &serde_json::json!({ "a": 1 })).unwrap();
        let raw = fs::read_to_string(&json_path).unwrap();
        assert_eq!(raw, "{\n  \"a\": 1\n}");

        let _ = fs::remove_dir_all(&dir);
    }
}
