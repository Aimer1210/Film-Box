use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static MIGRATE_ONCE: OnceLock<()> = OnceLock::new();
const LEGACY_DATA_FILES: &[&str] = &[
    "config.json",
    "mosaic_cache.json",
    "concat_config.json",
    "concat_history.json",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicDirs {
    #[serde(default = "default_uncensored_dir")]
    pub uncensored: String,
    #[serde(default = "default_censored_dir")]
    pub censored: String,
    #[serde(default = "default_suspect_dir")]
    pub suspect: String,
}

fn default_uncensored_dir() -> String {
    "无码".to_string()
}
fn default_censored_dir() -> String {
    "有码".to_string()
}
fn default_suspect_dir() -> String {
    "疑似".to_string()
}

impl Default for MosaicDirs {
    fn default() -> Self {
        Self {
            uncensored: default_uncensored_dir(),
            censored: default_censored_dir(),
            suspect: default_suspect_dir(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub src_dir: String,
    #[serde(default)]
    pub target_root: String,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub write_log: bool,
    #[serde(default = "default_classify_mode")]
    pub classify_mode: String,
    #[serde(default)]
    pub mosaic_dirs: MosaicDirs,
    #[serde(default = "default_tag_mode")]
    pub tag_mode: String,
    #[serde(default)]
    pub theme: String,
}

fn default_classify_mode() -> String {
    "actor".to_string()
}
fn default_tag_mode() -> String {
    "none".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            src_dir: String::new(),
            target_root: String::new(),
            overwrite: false,
            write_log: false,
            classify_mode: default_classify_mode(),
            mosaic_dirs: MosaicDirs::default(),
            tag_mode: default_tag_mode(),
            theme: String::new(),
        }
    }
}

fn legacy_videocat_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("videocat-tauri");
        }
    }
    std::env::temp_dir().join("videocat-tauri")
}

pub(crate) fn migrate_legacy_videocat_dir(legacy_dir: &Path, new_dir: &Path) {
    if !legacy_dir.is_dir() || legacy_dir == new_dir {
        return;
    }
    let _ = fs::create_dir_all(new_dir);
    for name in LEGACY_DATA_FILES {
        let src = legacy_dir.join(name);
        let dst = new_dir.join(name);
        if src.is_file() && !dst.exists() {
            let _ = fs::copy(&src, &dst);
        }
    }
    let legacy_logs = legacy_dir.join("concat_logs");
    let new_logs = new_dir.join("concat_logs");
    if legacy_logs.is_dir() && !new_logs.exists() {
        if fs::create_dir_all(&new_logs).is_ok() {
            if let Ok(rd) = fs::read_dir(&legacy_logs) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_file() {
                        if let Some(fname) = p.file_name() {
                            let _ = fs::copy(&p, new_logs.join(fname));
                        }
                    }
                }
            }
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    let dir = crate::config::data_dir().join("videocat");
    MIGRATE_ONCE.get_or_init(|| {
        migrate_legacy_videocat_dir(&legacy_videocat_dir(), &dir);
    });
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn config_path() -> PathBuf {
    app_data_dir().join("config.json")
}

pub fn load_config() -> AppConfig {
    let p = config_path();
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw) {
            return cfg;
        }
    }
    AppConfig::default()
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    crate::storage::write_json_atomic(&config_path(), cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_migrate_legacy_videocat_dir_preserves_existing() {
        let base = std::env::temp_dir().join(format!("filmbox_migrate_vc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let legacy = base.join("legacy");
        let target = base.join("new");
        fs::create_dir_all(legacy.join("concat_logs")).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(legacy.join("config.json"), r#"{"srcDir":"old"}"#).unwrap();
        fs::write(legacy.join("mosaic_cache.json"), r#"{"a":1}"#).unwrap();
        fs::write(legacy.join("concat_logs").join("e1.log"), "err").unwrap();
        // 新目录已存在同名 config.json，迁移不应覆盖它
        fs::write(target.join("config.json"), r#"{"srcDir":"keep"}"#).unwrap();

        migrate_legacy_videocat_dir(&legacy, &target);

        assert_eq!(
            fs::read_to_string(target.join("config.json")).unwrap(),
            r#"{"srcDir":"keep"}"#
        );
        assert_eq!(
            fs::read_to_string(target.join("mosaic_cache.json")).unwrap(),
            r#"{"a":1}"#
        );
        assert_eq!(
            fs::read_to_string(target.join("concat_logs").join("e1.log")).unwrap(),
            "err"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
