//! FC2 命名规范化（继承 define-fc2 技能规则）
//!
//! 目标格式 `FC2-数字编号[-后缀].[ext]`：
//! - 前缀变体 `FC2[-_ ]*PPV[-_ ]*` → `FC2-`：从**最后一个**匹配处起切片，
//!   `hhd800.com@`、`第一會所新片@SIS001@` 等下载站前缀随之丢弃
//! - 短编号 `fc数字` → `FC2-数字`：编号原样保留（至少 5 位数字，避免误判 `FC2-` 里的 `fc2`）
//! - 编号后紧跟的第一个 `_` 改 `-`，后缀内部的其它 `_` 不动
//! - 结尾的「合并」连连接符整段删除，前面的后缀保留
//!   （`FC2-2705724-顶_合并` → `FC2-2705724-顶`；`-合并-极品` 在中间，保守不动）
//!
//! 文件与文件夹分开判定：文件按最后一个点拆出扩展名，文件夹名整体就是名称。
//! 原脚本对文件夹同样按 `splitext` 拆，`hhd800.com@FC2-PPV-2681255` 这类带点号前缀的
//! 文件夹会被漏认——单独使用时只是跳过，合并进本工具后会落进 JAV 规则被改成 `PPV-268125`。

use regex::Regex;
use std::sync::LazyLock;

static RE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)FC2[-_ ]*PPV[-_ ]*").unwrap());
/// 已是 `FC2-数字` 开头（无 PPV 前缀）
static RE_PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?i)FC2-\d+").unwrap());
/// 数字编号后紧跟的下划线（仅编号与后缀之间的第一个连接符）
static RE_SUFFIX_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(FC2-\d+)_").unwrap());
/// 结尾的「合并」标记，兼容 `_合并` / `-合并`
static RE_MERGE_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_]合并$").unwrap());
/// 短编号：`fc` 后直接跟数字编号（无 PPV）
static RE_SHORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)fc(\d{5,10})").unwrap());
static RE_ONE_DIGIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d$").unwrap());
static RE_CJK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{4e00}-\u{9fff}\u{3040}-\u{30ff}]").unwrap());

const FC2_NON_ACTOR_TAGS: &[&str] = &[
    "极品", "極品", "精选", "精選", "合集", "无码", "無碼", "有码", "有碼", "破解", "破解版",
    "无码破解", "無碼破解", "流出", "无码流出", "無碼流出", "中字", "字幕", "中文字幕", "高清",
    "超清", "原画", "原畫", "蓝光", "藍光", "收藏", "珍藏", "推荐", "推薦", "自留", "必看",
    "合并", "合併", "完整", "完整版", "未删减", "未刪減", "无水印", "無水印", "素人", "无修",
    "無修",
];

fn is_digit(c: char) -> bool {
    let mut buf = [0u8; 4];
    RE_ONE_DIGIT.is_match(c.encode_utf8(&mut buf))
}

/// 拆出扩展名：等价于 Python 的 `os.path.splitext`（最后一个点，点在开头不算）
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// 名称主体与扩展名：文件用 `split_ext`；文件夹不拆——没有扩展名可拆，
/// `hhd800.com@FC2-PPV-2681255` 里的点是下载站前缀的一部分
fn stem_ext(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        (name, "")
    } else {
        split_ext(name)
    }
}

/// 名称里最后一个短编号，返回 (编号, 编号结束位置)。
/// 等价于 `fc(\d{5,10})(?!\d)`：编号后不能再跟数字，连续 11 位以上不属于短编号。
/// 被拒绝的匹配内部不可能再出现新的 `fc`，所以跳过整段继续找即可
fn last_short(stem: &str) -> Option<(String, usize)> {
    let mut last = None;
    for caps in RE_SHORT.captures_iter(stem) {
        let whole = caps.get(0).unwrap();
        let followed_by_digit = stem[whole.end()..]
            .chars()
            .next()
            .map(is_digit)
            .unwrap_or(false);
        if !followed_by_digit {
            last = Some((caps[1].to_string(), whole.end()));
        }
    }
    last
}

/// 名称是否属于 FC2 系列（任一种前缀写法，含已合规的 `FC2-数字`）。
/// `is_dir`：是文件夹则不拆扩展名——调用方必须按真实类型传，否则带点号前缀的文件夹会漏认
pub fn is_fc2_name(name: &str, is_dir: bool) -> bool {
    let (stem, _) = stem_ext(name, is_dir);
    RE_PREFIX.is_match(stem) || RE_PLAIN.is_match(stem) || last_short(stem).is_some()
}

/// 规范化名称。不含 FC2 模式、或结果与原名相同时返回 None（无需改名）。
///
/// 1) 有 `FC2[-_ ]*PPV[-_ ]*` 前缀：从最后一个前缀起切片，换成 `FC2-`
/// 2) 无前缀但已是 `FC2-数字` 开头：仍要检查后缀连接符与结尾「合并」
/// 3) 短编号 `fc+数字`：从最后一个 `fc数字` 起切片，换成 `FC2-数字`
pub fn make_new(name: &str, is_dir: bool) -> Option<String> {
    let (stem, ext) = stem_ext(name, is_dir);
    let mut core = if let Some(last) = RE_PREFIX.find_iter(stem).last() {
        format!("FC2-{}", &stem[last.end()..])
    } else if let Some(plain) = RE_PLAIN.find(stem) {
        // 前缀换成大写的 `FC2-`，编号与后缀原样接着
        format!("FC2-{}", &stem[plain.start() + "FC2-".len()..])
    } else if let Some((digits, rest_at)) = last_short(stem) {
        format!("FC2-{}{}", digits, &stem[rest_at..])
    } else {
        return None;
    };
    core = RE_MERGE_TAIL.replacen(&core, 1, "").into_owned();
    core = RE_SUFFIX_SEP.replacen(&core, 1, "${1}-").into_owned();
    if core == stem {
        return None;
    }
    Some(core + ext)
}

/// 从已规范化的名称里取编号，如 `FC2-3964877-极品.mp4` → `FC2-3964877`
pub fn code_of(new_name: &str, is_dir: bool) -> Option<String> {
    let (stem, _) = stem_ext(new_name, is_dir);
    let caps = RE_PLAIN.captures(stem)?;
    Some(caps[0].to_ascii_uppercase())
}

/// 从已规范化的名称里取出编号之后的后缀（含前导 `-`），如 `FC2-3609377-极品.mp4` → `"-极品"`
pub fn suffix_of(name: &str, is_dir: bool) -> String {
    let (stem, _) = stem_ext(name, is_dir);
    match RE_PLAIN.find(stem) {
        Some(m) => stem[m.end()..].to_string(),
        None => String::new(),
    }
}

/// 从 FC2 后缀里识别已有的演员名段（排除单字评价标记与常见画质/备注词）
pub fn named_actors_in_suffix(suffix: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in suffix.split('-') {
        let seg = raw.trim();
        if seg.is_empty() || seg.chars().count() < 2 || !RE_CJK.is_match(seg) {
            continue;
        }
        if FC2_NON_ACTOR_TAGS.contains(&seg) {
            continue;
        }
        if !out.iter().any(|x: &String| x == seg) {
            out.push(seg.to_string());
        }
    }
    out
}

/// FC2 后缀中是否已包含演员名
#[allow(dead_code)]
pub fn has_actor_suffix(suffix: &str) -> bool {
    !named_actors_in_suffix(suffix).is_empty()
}

/// 执行后残留校验：范围内是否仍有旧格式。四类残留与扫描规则一一对应
pub fn residue_reason(name: &str, is_dir: bool) -> Option<&'static str> {
    let (stem, _) = stem_ext(name, is_dir);
    if RE_PREFIX.is_match(stem) {
        Some("仍带 FC2-PPV 旧前缀")
    } else if last_short(stem).is_some() {
        Some("仍是 fc+数字 短编号")
    } else if RE_SUFFIX_SEP.is_match(stem) {
        Some("编号后仍用 _ 连接后缀")
    } else if RE_PLAIN.is_match(stem) && RE_MERGE_TAIL.is_match(stem) {
        Some("结尾仍带「合并」标记")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_from_skill_doc() {
        let cases = [
            ("FC2-PPV-3964877.mp4", "FC2-3964877.mp4"),
            ("FC2-PPV-3609377-极品.mp4", "FC2-3609377-极品.mp4"),
            ("FC2PPV-4810346-极.mp4", "FC2-4810346-极.mp4"),
            ("fc2ppv_1948085.mp4", "FC2-1948085.mp4"),
            ("FC2PPV 4159457.mp4", "FC2-4159457.mp4"),
            ("hhd800.com@FC2-PPV-2681255_1.mp4", "FC2-2681255-1.mp4"),
            ("fc1476124_合并.mp4", "FC2-1476124.mp4"),
            ("fc1711670_sp1.mp4", "FC2-1711670-sp1.mp4"),
            ("fc1867550_1.mp4", "FC2-1867550-1.mp4"),
            ("hhd800.com@fc2767346.mp4", "FC2-2767346.mp4"),
            ("FC2-1370164_合并.mp4", "FC2-1370164.mp4"),
            ("FC2-2705724-顶_合并.mp4", "FC2-2705724-顶.mp4"),
            ("FC2-PPV-4679178_合并.mp4", "FC2-4679178.mp4"),
            ("FC2-PPV-3107276_sp1.mp4", "FC2-3107276-sp1.mp4"),
            (
                "第一會所新片@SIS001@fc2ppv-3107276-极品",
                "FC2-3107276-极品",
            ),
            ("FC2PPV4785976-顶", "FC2-4785976-顶"),
        ];
        for (old, new) in cases {
            assert_eq!(make_new(old, false).as_deref(), Some(new), "case: {}", old);
        }
    }

    #[test]
    fn keeps_suffix_content_and_original_extension() {
        // 后缀内部的 _ 不动，只改编号后的第一个连接符
        assert_eq!(
            make_new("FC2-1234567_顶_合并.mp4", false).as_deref(),
            Some("FC2-1234567-顶.mp4")
        );
        assert_eq!(
            make_new("hhd800.com@FC2-PPV-1234567_a_b.mkv", false).as_deref(),
            Some("FC2-1234567-a_b.mkv")
        );
        // 垃圾前缀只会从 FC2 前缀写法起丢弃：已是 `FC2-数字` 写法但前面挂了域名的不动（继承原脚本）
        assert_eq!(make_new("hhd800.com@FC2-1234567_a_b.mkv", false), None);
        // 无扩展名、原始扩展名大小写都原样保留
        assert_eq!(make_new("FC2PPV-123-NoExt", false).as_deref(), Some("FC2-123-NoExt"));
        assert_eq!(make_new("fc2ppv_1948085.MP4", false).as_deref(), Some("FC2-1948085.MP4"));
        // 最后一个点才算扩展名
        assert_eq!(make_new("FC2-PPV-123.456.mp4", false).as_deref(), Some("FC2-123.456.mp4"));
    }

    #[test]
    fn already_compliant_or_unrelated_names_are_left_alone() {
        for name in [
            "FC2-3964877.mp4",
            "FC2-3609377-极品.mp4",
            "FC2-2681255-1.mp4",
            "FC2-3107276-sp1.mp4",
            "FC2-1234567-HD.mp4",
            "Myfans-123.mp4",
            "ABF-017.mp4",
            "无码破解",
        ] {
            assert_eq!(make_new(name, false), None, "case: {}", name);
        }
        // 「合并」出现在中间，保守不动
        assert_eq!(make_new("FC2-1234567-合并-极品.mp4", false), None);
    }

    #[test]
    fn short_number_needs_exactly_five_to_ten_digits() {
        // 11 位以上不是短编号，不能截断编号
        assert_eq!(make_new("fc12345678901.mp4", false), None);
        assert_eq!(last_short("fc12345678901"), None);
        // 编号后是数字以外的字符才算边界
        assert_eq!(make_new("hhd800.com@fc12345_合并.mp4", false).as_deref(), Some("FC2-12345.mp4"));
        // 取最后一个短编号，前面的内容当作前缀丢弃
        assert_eq!(make_new("fc111111_fc222222.mp4", false).as_deref(), Some("FC2-222222.mp4"));
    }

    #[test]
    fn plain_prefix_is_normalized_to_uppercase() {
        // 已是 FC2-数字 写法但前缀是小写：统一成大写（纯大小写改名由执行层走两步法）
        assert_eq!(make_new("fc2-1370164_合并.mp4", false).as_deref(), Some("FC2-1370164.mp4"));
    }

    #[test]
    fn detect_fc2_family() {
        // 文件夹：不拆扩展名，带点号的下载站前缀原样参与匹配
        for name in [
            "hhd800.com@FC2-PPV-2681255",
            "第一會所新片@SIS001@fc2ppv-3107276-极品",
            "FC2-PPV-3964877",
            "fc2ppv_1948085",
            "fc2767346",
            "FC2-3964877-极品",
        ] {
            assert!(is_fc2_name(name, true), "case: {}", name);
        }
        // 文件：域名前缀里的点不是扩展名——必须传完整名字判定
        for name in ["hhd800.com@FC2-PPV-2681255_1.mp4", "FC2-PPV-3964877.mp4"] {
            assert!(is_fc2_name(name, false), "case: {}", name);
        }
        for name in ["MIDV-186", "SSIS-655-miru", "素人", ""] {
            assert!(!is_fc2_name(name, false), "case: {}", name);
            assert!(!is_fc2_name(name, true), "case: {}", name);
        }
    }

    #[test]
    fn code_of_normalized_name() {
        assert_eq!(code_of("FC2-3964877-极品.mp4", false).as_deref(), Some("FC2-3964877"));
        assert_eq!(code_of("FC2-2681255-1", false).as_deref(), Some("FC2-2681255"));
        assert_eq!(code_of("MIDV-186.mp4", false), None);
    }

    #[test]
    fn residue_matches_the_four_legacy_kinds() {
        assert_eq!(residue_reason("FC2-PPV-3964877.mp4", false), Some("仍带 FC2-PPV 旧前缀"));
        assert_eq!(residue_reason("hhd800.com@fc2767346.mp4", false), Some("仍是 fc+数字 短编号"));
        assert_eq!(residue_reason("FC2-1370164_合并.mp4", false), Some("编号后仍用 _ 连接后缀"));
        assert_eq!(residue_reason("FC2-1370164-合并.mp4", false), Some("结尾仍带「合并」标记"));
        assert_eq!(residue_reason("FC2-2705724-顶-合并.mkv", false), Some("结尾仍带「合并」标记"));
        for name in [
            "FC2-3964877.mp4",
            "FC2-1370164.mp4",
            "FC2-2705724-顶.mp4",
            "FC2-2681255-1.mp4",
            "MIDV-186-C.mp4",
        ] {
            assert_eq!(residue_reason(name, false), None, "case: {}", name);
        }
    }
    #[test]
    fn dotted_site_prefix_on_folders_is_not_an_extension() {
        // 文件夹名没有扩展名可拆：`hhd800.com@` 里的点是下载站前缀的一部分
        for (old, new) in [
            ("hhd800.com@FC2-PPV-2681255", "FC2-2681255"),
            ("hhd800.com@fc2767346", "FC2-2767346"),
            ("4k688.com@FC2-PPV-3107276-极品", "FC2-3107276-极品"),
            ("FC2-PPV-123.456", "FC2-123.456"),
        ] {
            assert!(is_fc2_name(old, true), "case: {}", old);
            assert_eq!(make_new(old, true).as_deref(), Some(new), "case: {}", old);
            assert!(residue_reason(old, true).is_some(), "case: {}", old);
            assert_eq!(residue_reason(new, true), None, "case: {}", new);
        }
        assert_eq!(code_of("FC2-2681255", true).as_deref(), Some("FC2-2681255"));
        // 已合规的文件夹不动
        for name in ["FC2-3964877-极品", "FC2-123.456", "FC2-2681255-1"] {
            assert_eq!(make_new(name, true), None, "case: {}", name);
        }
        // 对照：同样的名字当成文件时按最后一个点拆——所以调用方必须按真实类型传
        assert!(!is_fc2_name("hhd800.com@FC2-PPV-2681255", false));
        assert_eq!(make_new("hhd800.com@FC2-PPV-2681255", false), None);
    }

    #[test]
    fn suffix_and_actor_detection() {
        assert_eq!(suffix_of("FC2-3609377-极品.mp4", false), "-极品");
        assert_eq!(suffix_of("FC2-2681255-1.mp4", false), "-1");
        assert_eq!(suffix_of("FC2-3174072.mp4", false), "");
        assert_eq!(suffix_of("FC2-4785976-顶", true), "-顶");

        for no_actor in ["", "-极品", "-1", "-sp1", "-顶", "-HD", "-无码", "-极品-1"] {
            assert!(!has_actor_suffix(no_actor), "expected no actor: {}", no_actor);
            assert!(named_actors_in_suffix(no_actor).is_empty(), "{}", no_actor);
        }

        assert!(has_actor_suffix("-らんちゃん"));
        assert_eq!(named_actors_in_suffix("-らんちゃん"), vec!["らんちゃん"]);
        assert_eq!(named_actors_in_suffix("-兰酱"), vec!["兰酱"]);
        assert_eq!(named_actors_in_suffix("-兰酱-极品"), vec!["兰酱"]);
        assert_eq!(named_actors_in_suffix("-小宵虎南-1"), vec!["小宵虎南"]);
        assert!(has_actor_suffix("-兰酱-极品"));
    }
}
