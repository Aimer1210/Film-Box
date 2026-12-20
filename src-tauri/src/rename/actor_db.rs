//! 纯本地 JSON 译名库：日文演员名 → 中文译名，替代原先的 MySQL 依赖。
//!
//! 两个文件都在「视频命名」的数据目录下，一律经 `storage::write_json_atomic` 原子写入：
//! - `actor_map.json`        `{ "藤かんな": "藤环奈", … }`
//! - `actor_conflicts.json`  `{ "林ゆな": ["林由奈", "林优奈"] }`
//!   同一日文名有多种译名：只读提示，不自动裁决；由用户手动选定后才写入译名表并移除该冲突
//!
//! 铁律：演员名一律用简体中文。日文汉字/繁体只规范中文译名 `zh`，日文原名 `ja` 保持原样
//! （库里 `金松季歩 → 金松季步` 是正确状态，不要顺手把日文名也改成简体）

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const MAP_FILE: &str = "actor_map.json";
const CONFLICTS_FILE: &str = "actor_conflicts.json";
const JA_MAX_CHARS: usize = 60;
const ZH_MAX_CHARS: usize = 40;

/// 日文新字体 / 繁体 → 简体，只作用于中文译名。每两个字符一组：原字 + 简体，共 187 对。
/// 表里每一对都经至少一方机械证实，没有凭印象收录的映射：
/// - define-jav 铁律点名的箭头清单（`歩→步`、`沢/澤→泽` …）
/// - Windows 自带的繁简映射（`LCMapStringEx` 的 `LCMAP_SIMPLIFIED_CHINESE`）
/// - 用户现有译名库里日文原名与中文译名同位置的对应（日文新字体只能靠这一方证实）
/// 日文专有写法（咲 恵 浜 凜 栞 澪 々 …）中文圈照用，不转；三个来源都证实不了的也不收
const ZH_PAIRS_TEXT: &str = "\
優优 國国 學学 島岛 愛爱 會会 桜樱 樂乐 歩步 沢泽 澤泽 瀬濑 葉叶 體体
龍龙
亞亚 問问 夢梦 宮宫 寧宁 寶宝 將将 屬属 岡冈 嵐岚 帶带 廣广 彌弥 徹彻
慶庆 應应 懷怀 懸悬 戰战 揚扬 數数 曉晓 東东 楓枫 極极 橋桥 櫻樱 沖冲
涼凉 淵渊 滿满 潤润 濱滨 瀧泷 瀨濑 無无 燈灯 爾尔 現现 環环 磯矶 節节
簡简 紀纪 純纯 紗纱 細细 終终 結结 綺绮 綾绫 緋绯 緒绪 線线 練练 縣县
織织 繪绘 羅罗 義义 習习 聖圣 聞闻 聰聪 艷艳 華华 蒼苍 蓮莲 藍蓝 藝艺
蘇苏 蘭兰 見见 規规 觀观 訓训 記记 設设 許许 詩诗 話话 語语 誠诚 謙谦
講讲 譯译 讀读 讓让 貝贝 貞贞 負负 財财 貴贵 賀贺 資资 賓宾 賢贤 質质
賴赖 贈赠 趙赵 跡迹 車车 軍军 輝辉 轉转 農农 連连 週周 進进 遊游 運运
達达 遠远 適适 選选 遺遗 遼辽 還还 鈴铃 銀银 錢钱 錦锦 鍵键 鎮镇 鏡镜
鐘钟 長长 門门 開开 間间 陰阴 陽阳 隊队 階阶 際际 雛雏 雲云 電电 靈灵
靜静 響响 頂顶 須须 頭头 題题 類类 顯显 飛飞 飯饭 館馆 馬马 駒驹 騎骑
驗验 驚惊 髮发 魚鱼 鳥鸟 鳩鸠 鳳凤 鳴鸣 麗丽 黃黄 齊齐 齋斋 齒齿
亜亚 広广 戸户 楽乐 釈释";

static ZH_SIMPLIFY: LazyLock<HashMap<char, char>> = LazyLock::new(|| {
    ZH_PAIRS_TEXT
        .split_whitespace()
        .map(|pair| {
            let mut chars = pair.chars();
            (chars.next().unwrap(), chars.next().unwrap())
        })
        .collect()
});

#[derive(Debug, Clone, Default)]
pub struct ActorDb {
    /// 日文原名 → 中文译名
    pub map: BTreeMap<String, String>,
    /// 日文原名 → 候选译名（同一演员有多种写法，尚未裁决）
    pub conflicts: BTreeMap<String, Vec<String>>,
}

/// 冲突演员：列出候选译名，由用户手动选定
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConflictInfo {
    pub ja: String,
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorEntry {
    pub ja: String,
    pub zh: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorDbView {
    pub entries: Vec<ActorEntry>,
    pub conflicts: Vec<ConflictInfo>,
    pub map_path: String,
    pub conflicts_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCounts {
    pub added: usize,
    pub kept: usize,
    pub invalid: usize,
    pub conflicts_added: usize,
    pub conflicts_kept: usize,
}

pub fn map_file(root: &Path) -> PathBuf {
    root.join(MAP_FILE)
}

pub fn conflicts_file(root: &Path) -> PathBuf {
    root.join(CONFLICTS_FILE)
}

fn parse_object(text: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    // PowerShell 导出的 JSON 常带 BOM，serde 不认，先剥掉
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<serde_json::Value>(t) {
        Ok(serde_json::Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn read_object(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| parse_object(&t))
        .unwrap_or_default()
}

pub fn load(root: &Path) -> ActorDb {
    let mut db = ActorDb::default();
    for (k, v) in read_object(&map_file(root)) {
        let ja = k.trim().to_string();
        if let serde_json::Value::String(zh) = v {
            if !ja.is_empty() && !zh.trim().is_empty() {
                db.map.insert(ja, zh);
            }
        }
    }
    for (k, v) in read_object(&conflicts_file(root)) {
        let ja = k.trim().to_string();
        if let serde_json::Value::Array(list) = v {
            let cands: Vec<String> = list
                .iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !ja.is_empty() && !cands.is_empty() {
                db.conflicts.insert(ja, cands);
            }
        }
    }
    db
}

/// 目标文件存在但不是合法 JSON 时先挪开，避免把用户原有的数据覆盖掉
fn preserve_unparsable(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    if text.trim().is_empty() || parse_object(&text).is_some() {
        return;
    }
    let _ = fs::rename(path, path.with_extension("json.corrupt"));
}

pub fn save(db: &ActorDb, root: &Path) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| format!("创建数据目录失败：{}", e))?;
    preserve_unparsable(&map_file(root));
    preserve_unparsable(&conflicts_file(root));
    crate::storage::write_json_atomic(&map_file(root), &db.map)?;
    crate::storage::write_json_atomic(&conflicts_file(root), &db.conflicts)
}

/// 日文汉字 / 繁体 → 简体。只用于中文译名，日文原名不要过这张表
pub fn simplify_zh(s: &str) -> String {
    s.chars()
        .map(|c| ZH_SIMPLIFY.get(&c).copied().unwrap_or(c))
        .collect()
}

fn has_illegal(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// 日文原名保持原样，只去首尾空白；它会作为占位进文件名，所以同样拦非法字符
pub fn clean_ja(raw: &str) -> Result<String, String> {
    let ja = raw.trim();
    if ja.is_empty() {
        return Err("日文原名不能为空".to_string());
    }
    if has_illegal(ja) {
        return Err("日文原名不能包含 \\ / : * ? \" < > | 或控制字符".to_string());
    }
    if ja.chars().count() > JA_MAX_CHARS {
        return Err(format!("日文原名过长（最多 {} 字）", JA_MAX_CHARS));
    }
    Ok(ja.to_string())
}

/// 中文译名：去首尾空白与连接符，并转成简体
pub fn clean_zh(raw: &str) -> Result<String, String> {
    let zh = simplify_zh(raw);
    let zh = zh.trim().trim_matches('-').trim();
    if zh.is_empty() {
        return Err("中文译名不能为空".to_string());
    }
    if has_illegal(zh) {
        return Err("中文译名不能包含 \\ / : * ? \" < > | 或控制字符".to_string());
    }
    if zh.chars().count() > ZH_MAX_CHARS {
        return Err(format!("中文译名过长（最多 {} 字）", ZH_MAX_CHARS));
    }
    Ok(zh.to_string())
}

/// 新增或修改一条译名。若该日文名原本在冲突清单里，视为用户已裁决：移除冲突
pub fn save_entry(db: &mut ActorDb, ja: &str, zh: &str) -> Result<(), String> {
    let ja = clean_ja(ja)?;
    let zh = clean_zh(zh)?;
    db.map.insert(ja.clone(), zh);
    db.conflicts.remove(&ja);
    Ok(())
}

pub fn delete_entry(db: &mut ActorDb, ja: &str) {
    db.map.remove(ja.trim());
}

/// 导入外部 JSON（兼容 `{ "日文名": "中文译名" }` 与 `{ "日文名": ["候选1", "候选2"] }` 两种格式）。
/// 本地已有的条目优先，不被导入覆盖；本地已钦定译名的演员不再加回冲突。
/// `conflicts_only` 为 true 时只收数组格式（冲突清单）
pub fn import_text(db: &mut ActorDb, text: &str, conflicts_only: bool) -> Result<ImportCounts, String> {
    let obj = parse_object(text)
        .ok_or_else(|| "不是有效的 JSON 对象（应形如 {\"日文名\": \"中文译名\"}）".to_string())?;
    let mut c = ImportCounts::default();
    for (k, v) in obj {
        let Ok(key) = clean_ja(&k) else {
            c.invalid += 1;
            continue;
        };
        match v {
            serde_json::Value::String(zh) if !conflicts_only => {
                let Ok(zh) = clean_zh(&zh) else {
                    c.invalid += 1;
                    continue;
                };
                if db.map.contains_key(&key) {
                    c.kept += 1;
                } else {
                    db.map.insert(key, zh);
                    c.added += 1;
                }
            }
            serde_json::Value::Array(list) => {
                let cands: Vec<String> = list
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if cands.is_empty() {
                    c.invalid += 1;
                } else if db.conflicts.contains_key(&key) || db.map.contains_key(&key) {
                    c.conflicts_kept += 1;
                } else {
                    db.conflicts.insert(key, cands);
                    c.conflicts_added += 1;
                }
            }
            _ => c.invalid += 1,
        }
    }
    Ok(c)
}

pub fn view(db: &ActorDb, root: &Path) -> ActorDbView {
    ActorDbView {
        entries: db
            .map
            .iter()
            .map(|(ja, zh)| ActorEntry {
                ja: ja.clone(),
                zh: zh.clone(),
            })
            .collect(),
        conflicts: db
            .conflicts
            .iter()
            .map(|(ja, candidates)| ConflictInfo {
                ja: ja.clone(),
                candidates: candidates.clone(),
            })
            .collect(),
        map_path: map_file(root).to_string_lossy().into_owned(),
        conflicts_path: conflicts_file(root).to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "filmbox_rename_db_{}_{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn simplify_table_is_well_formed() {
        let mut keys = HashSet::new();
        for pair in ZH_PAIRS_TEXT.split_whitespace() {
            let chars: Vec<char> = pair.chars().collect();
            assert_eq!(chars.len(), 2, "每组必须恰好是「原字 + 简体」两个字符：{}", pair);
            assert_ne!(chars[0], chars[1], "不能是自身映射：{}", pair);
            assert!(keys.insert(chars[0]), "原字重复出现：{}", pair);
        }
        assert!(keys.len() > 100);
    }

    #[test]
    fn simplify_only_touches_chinese_translation() {
        // 用户库里已确认的写法
        assert_eq!(simplify_zh("金松季歩"), "金松季步");
        assert_eq!(simplify_zh("三上悠亜"), "三上悠亚");
        assert_eq!(simplify_zh("宮西ひかる"), "宫西ひかる");
        assert_eq!(simplify_zh("涼森れむ"), "凉森れむ");
        assert_eq!(simplify_zh("七瀬アリス"), "七濑アリス");
        assert_eq!(simplify_zh("広瀬りおな"), "广濑りおな");
        // 日文专有写法照用
        assert_eq!(simplify_zh("奥田咲"), "奥田咲");
        assert_eq!(simplify_zh("沙月恵奈"), "沙月恵奈");
        assert_eq!(simplify_zh("浜崎りお"), "浜崎りお");
        // 日文原名不转：clean_ja 原样保留
        assert_eq!(clean_ja(" 金松季歩 ").unwrap(), "金松季歩");
        assert_eq!(clean_ja("三上悠亜").unwrap(), "三上悠亜");
    }

    #[test]
    fn clean_zh_validates_file_name_rules() {
        assert_eq!(clean_zh(" 藤かんな ").unwrap(), "藤かんな");
        assert_eq!(clean_zh("楓カレン-").unwrap(), "枫カレン");
        assert!(clean_zh("").is_err());
        assert!(clean_zh("---").is_err());
        assert!(clean_zh("桥本/有菜").is_err());
        assert!(clean_zh("藤环奈:").is_err());
        assert!(clean_zh("藤环奈?").is_err());
        assert!(clean_ja("").is_err());
        assert!(clean_ja("藤|かんな").is_err());
    }

    #[test]
    fn load_save_roundtrip_with_bom_and_conflicts() {
        let root = temp_root("roundtrip");
        fs::create_dir_all(&root).unwrap();
        // 带 BOM 的外部格式文件
        fs::write(
            map_file(&root),
            "\u{feff}{\"庵ひめか\": \"庵姬花\", \"林ゆな\": \"\", \"\": \"空\"}",
        )
        .unwrap();
        fs::write(
            conflicts_file(&root),
            "{\"林ゆな\": [\"林由奈\", \"林优奈\"], \"空\": []}",
        )
        .unwrap();

        let mut db = load(&root);
        assert_eq!(db.map.len(), 1);
        assert_eq!(db.map["庵ひめか"], "庵姬花");
        assert_eq!(db.conflicts.len(), 1);
        assert_eq!(db.conflicts["林ゆな"], vec!["林由奈", "林优奈"]);

        // 用户为冲突演员选定译名：写入译名表并移除冲突
        save_entry(&mut db, " 林ゆな ", "林由奈").unwrap();
        assert_eq!(db.map["林ゆな"], "林由奈");
        assert!(db.conflicts.is_empty());
        save(&db, &root).unwrap();

        let again = load(&root);
        assert_eq!(again.map.len(), 2);
        assert!(again.conflicts.is_empty());

        delete_entry(&mut db, "庵ひめか");
        save(&db, &root).unwrap();
        assert_eq!(load(&root).map.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_file_is_preserved_instead_of_overwritten() {
        let root = temp_root("corrupt");
        fs::create_dir_all(&root).unwrap();
        let text = "{ this is not json";
        fs::write(map_file(&root), text).unwrap();

        assert!(load(&root).map.is_empty());
        save(&ActorDb::default(), &root).unwrap();

        let backup = map_file(&root).with_extension("json.corrupt");
        assert_eq!(fs::read_to_string(backup).unwrap(), text);
        assert_eq!(fs::read_to_string(map_file(&root)).unwrap().trim(), "{}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn import_merges_without_overwriting_local_entries() {
        let mut db = ActorDb::default();
        db.map.insert("藤かんな".to_string(), "藤环奈".to_string());

        // 现有 actor_map.json 格式；导入会转简体、保留本地写法
        let c = import_text(
            &mut db,
            "\u{feff}{\"藤かんな\": \"藤环奈\", \"金松季歩\": \"金松季歩\", \"橋本ありな\": \"桥本有菜\", \"壞\": 123}",
            false,
        )
        .unwrap();
        assert_eq!(
            c,
            ImportCounts {
                added: 2,
                kept: 1,
                invalid: 1,
                ..Default::default()
            }
        );
        assert_eq!(db.map["金松季歩"], "金松季步");
        assert_eq!(db.map["橋本ありな"], "桥本有菜");

        // 现有 actor_conflicts.json 格式；已钦定译名的演员不加回冲突
        let c = import_text(
            &mut db,
            "{\"林ゆな\": [\"林由奈\", \"林优奈\"], \"藤かんな\": [\"A\", \"B\"]}",
            true,
        )
        .unwrap();
        assert_eq!(c.conflicts_added, 1);
        assert_eq!(c.conflicts_kept, 1);
        assert_eq!(db.conflicts["林ゆな"], vec!["林由奈", "林优奈"]);
        assert!(!db.conflicts.contains_key("藤かんな"));

        // 只收冲突时，字符串格式的条目被跳过
        let c = import_text(&mut db, "{\"新日文名\": \"新译名\"}", true).unwrap();
        assert_eq!(c.invalid, 1);
        assert!(!db.map.contains_key("新日文名"));

        assert!(import_text(&mut db, "[]", false).is_err());
        assert!(import_text(&mut db, "not json", false).is_err());
    }

    #[test]
    fn view_lists_entries_and_conflicts() {
        let root = temp_root("view");
        let mut db = ActorDb::default();
        db.map.insert("b".to_string(), "乙".to_string());
        db.map.insert("a".to_string(), "甲".to_string());
        db.conflicts
            .insert("x".to_string(), vec!["一".to_string(), "二".to_string()]);
        let v = view(&db, &root);
        assert_eq!(v.entries[0].ja, "a");
        assert_eq!(v.entries[1].zh, "乙");
        assert_eq!(v.conflicts[0].candidates, vec!["一", "二"]);
        assert!(v.map_path.ends_with("actor_map.json"));
        assert!(v.conflicts_path.ends_with("actor_conflicts.json"));
    }
}
