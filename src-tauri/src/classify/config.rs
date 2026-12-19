use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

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

pub fn app_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let dir = PathBuf::from(appdata).join("videocat-tauri");
        let _ = fs::create_dir_all(&dir);
        return dir;
    }
    let dir = std::env::temp_dir().join("videocat-tauri");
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
    let p = config_path();
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    fs::write(&p, json).map_err(|e| e.to_string())
}
