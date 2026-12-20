//! JAV 命名规范化（继承 define-jav 技能规则）
//!
//! 目标格式 `系列名(全大写)-数字编号-演员名.ext`，演员名可缺省（缺省时不留尾部 `-`）。
//! 两种模式：
//! - 文件夹模式（核心）：子文件夹名就是标准答案，内部唯一视频改为 `文件夹标准名.ext`，
//!   文件夹名同步规范化（去垃圾前缀、系列大写、补横线）
//! - 散落文件模式：根层散落视频去垃圾前缀（含下载站域名）、系列大写、补横线、剥离版本标记

use regex::Regex;
use std::sync::LazyLock;

/// 系列-编号段：字母 2-8 位 + 可选连接符 + 数字 2-6 位。
/// 不加锚点：垃圾前缀里可能含字母段（如 `hkbisi.com@`），要取最后一个匹配
static RE_SEG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Za-z]{2,8})[-_ ]?(\d{2,6})").unwrap());
/// 文件名尾部残留的站点标记，如 `SSNI-424~dex369.com`
static RE_TRAILING_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[~@_\- ]?[a-z0-9][a-z0-9\-]*\.(?:com|net|me|xyz|cc|top|vip|org|site|club|info|tv|la)\s*$")
        .unwrap()
});
/// 垃圾域名（番号后任意位置出现都清除）
static RE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[a-z0-9][a-z0-9\-]*\.(?:com|net|me|xyz|cc|top|vip|org|site|club|info|tv|la)")
        .unwrap()
});
static RE_CJK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{4e00}-\u{9fff}\u{3040}-\u{30ff}]").unwrap());
/// 垃圾前缀特征（域名、@）
static RE_GARBAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@|\.com|\.net|\.me|\.xyz|\.vip|\.top").unwrap());
static RE_LEAD_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[-_\s]+").unwrap());
static RE_MULTI_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_\s]{2,}").unwrap());

/// 版本标记词表（小写比较）：编号后作为独立词元出现时一律剥离
const MARKER_TOKENS: &[&str] = &[
    // 字幕/语言
    "c", "ch", "cc", "chs", "cht", "sub", "subs",
    // 无码/破解/泄露
    "u", "uc", "uncen", "uncensored", "leak", "leaked", "decensored",
    // 画质/规格
    "hd", "fhd", "uhd", "sd", "2k", "4k", "6k", "8k",
    "h264", "h265", "x264", "x265", "hevc", "av1", "60fps", "fps60",
    // 修复/加工
    "ai", "ltx", "wm", "restored", "remastered", "enhanced",
    // 破解组/来源标记
    "pj", "jasna", "nyap", "fhd_ch",
];

/// 词元边界 = 开头或分隔符之后、分隔符/点/结尾之前。
/// 等价于 Python 的 `(?<=[-_\s])tok(?=[-\s_.]|$)` 与 `^tok(?=[-\s_.]|$)` 两条，
/// 保留前后分隔符，这样相邻的同类标记也能各自命中
static TOKEN_RES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
    let mut toks: Vec<&'static str> = MARKER_TOKENS.to_vec();
    // 长的优先：`uncensored` 先于 `uncen`、`chs` 先于 `ch`
    toks.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    toks.into_iter()
        .map(|t| {
            let re = Regex::new(&format!(r"(^|[-_\s])(?i:{})([-_\s.]|$)", regex::escape(t)))
                .expect("marker token regex");
            (t.to_string(), re)
        })
        .collect()
});

/// 解析出的 系列-编号 段。`start` / `end` 是 `rest` 所在名字里的字节位置
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub start: usize,
    pub end: usize,
    /// 系列名，已转全大写
    pub series: String,
    pub id: String,
    /// 编号之后的剩余部分（含连接符），如 `-C-爱音麻里亚`
    pub rest: &'a str,
}

impl<'a> Parsed<'a> {
    pub fn code(&self) -> String {
        format!("{}-{}", self.series, self.id)
    }
}

/// 从名字中解析最后一个 系列-编号 段（取结束位置最靠后的匹配）
pub fn parse_series(name: &str) -> Option<Parsed<'_>> {
    let mut best: Option<regex::Captures<'_>> = None;
    for caps in RE_SEG.captures_iter(name) {
        let end = caps.get(0).unwrap().end();
        if best.as_ref().map(|b| b.get(0).unwrap().end() < end).unwrap_or(true) {
            best = Some(caps);
        }
    }
    let caps = best?;
    let whole = caps.get(0).unwrap();
    Some(Parsed {
        start: whole.start(),
        end: whole.end(),
        series: caps[1].to_ascii_uppercase(),
        id: caps[2].to_string(),
        rest: &name[whole.end()..],
    })
}

pub fn has_cjk(s: &str) -> bool {
    RE_CJK.is_match(s)
}

/// 前缀是否带垃圾样式（域名 / @）
pub fn is_garbage_prefix(prefix: &str) -> bool {
    RE_GARBAGE.is_match(prefix)
}

/// 去掉文件名尾部残留的站点标记
pub fn strip_trailing_domain(stem: &str) -> String {
    RE_TRAILING_DOMAIN.replace(stem, "").into_owned()
}

/// 编号后的部分是否只有版本标记（无演员名），如 `-C` / `-AI` / `_restored`
pub fn looks_like_marker(rest: &str) -> bool {
    let r = rest.trim_matches(|c| matches!(c, '-' | '_' | '.' | ' '));
    !r.is_empty() && r.chars().count() <= 9 && !has_cjk(r)
}

/// 剥离编号后紧跟的版本标记与垃圾域名，保留原有连接方式
///
/// - `-C-爱音麻里亚` → `-爱音麻里亚`
/// - `_Uncen_6K-唯井真寻` → `-唯井真寻`
/// - `_CH-nyap2p.com-五日市芽依` → `-五日市芽依`
/// - `-C` → `""`（纯标记整体丢弃）
/// - `-miru` → `-miru`（演员名不是标记）
/// - `F-苍井真奈美` → `F-苍井真奈美`（番号后缀 F，不擅自加横线）
pub fn strip_markers(rest: &str) -> String {
    if rest.is_empty() {
        return String::new();
    }
    let lead_len = RE_LEAD_SEP.find(rest).map(|m| m.end()).unwrap_or(0);
    let lead = &rest[..lead_len];
    let mut s = rest[lead_len..].to_string();

    s = RE_DOMAIN.replace_all(&s, "").into_owned();
    for (_, re) in TOKEN_RES.iter() {
        // 每轮保留分隔符，相邻的同类标记要到下一轮才露出边界
        loop {
            let next = re.replace_all(&s, "$1$3").into_owned();
            if next == s {
                break;
            }
            s = next;
        }
    }
    s = RE_MULTI_SEP.replace_all(&s, "-").into_owned();
    s = s.trim_matches(|c| matches!(c, '-' | '_' | ' ' | '~')).to_string();
    if s.is_empty() {
        return String::new();
    }
    if lead.is_empty() {
        s
    } else {
        format!("-{}", s)
    }
}

/// 目标名主体（不含扩展名）：`系列-编号` + 处理后的剩余部分
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub core: String,
    /// 编号后的剩余部分（已按需剥离标记），如 `-柏木文香`；没有演员名时为空
    pub tail: String,
}

pub fn build_target(p: &Parsed<'_>, strip: bool) -> Target {
    let tail = if strip {
        strip_markers(p.rest)
    } else {
        p.rest.to_string()
    };
    Target {
        core: format!("{}-{}{}", p.series, p.id, tail),
        tail,
    }
}

/// 名字里已带的演员名（编号后含中日韩文字的部分），没有则返回空
pub fn named_actors(tail: &str) -> Vec<String> {
    if !has_cjk(tail) {
        return Vec::new();
    }
    tail.trim_matches(|c| matches!(c, '-' | '_' | ' ' | '~'))
        .split('-')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_takes_the_last_series_segment() {
        // 垃圾前缀里的字母段 `hkbisi`、`com 938382` 都会被跳过
        let p = parse_series("hkbisi.com@EBWH-365-柏木文香").unwrap();
        assert_eq!((p.start, p.end), (11, 19));
        assert_eq!(p.code(), "EBWH-365");
        assert_eq!(p.rest, "-柏木文香");

        let p = parse_series("madoubt.com 938382.xyz VDD-200").unwrap();
        assert_eq!(p.code(), "VDD-200");
        assert_eq!(p.rest, "");

        // 补横线前的写法
        let p = parse_series("EBWH287-柏木文香").unwrap();
        assert_eq!(p.code(), "EBWH-287");
        assert_eq!(p.rest, "-柏木文香");

        // FC2 名字会被拆成 `PPV-194808` + `5`：FC2 系列必须先于 JAV 识别并排除
        let p = parse_series("fc2ppv_1948085").unwrap();
        assert_eq!((p.code(), p.rest), ("PPV-194808".to_string(), "5"));

        assert!(parse_series("无码破解").is_none());
        assert!(parse_series("A-1").is_none());
        assert!(parse_series("MIDV").is_none());
    }

    #[test]
    fn strip_marker_examples_from_skill_doc() {
        let cases = [
            ("-C-爱音麻里亚", "-爱音麻里亚"),
            ("_Uncen_6K-唯井真寻", "-唯井真寻"),
            ("_CH-nyap2p.com-五日市芽依", "-五日市芽依"),
            ("-C", ""),
            ("_restored", ""),
            ("-UC", ""),
            ("-FHD", ""),
            // 演员名与番号后缀受保护
            ("-miru", "-miru"),
            ("F-苍井真奈美", "F-苍井真奈美"),
            ("-羽月乃苍-有冈美羽", "-羽月乃苍-有冈美羽"),
            ("", ""),
        ];
        for (rest, want) in cases {
            assert_eq!(strip_markers(rest), want, "case: {:?}", rest);
        }
    }

    #[test]
    fn strip_markers_edge_cases() {
        // 相邻的同类标记逐个剥离
        assert_eq!(strip_markers("-C-C-C"), "");
        assert_eq!(strip_markers("-CHS-C-CHT"), "");
        // 长标记先于短标记
        assert_eq!(strip_markers("-uncensored-x"), "-x");
        // 点只算右边界，不算左边界
        assert_eq!(strip_markers("-x.C"), "-x.C");
        // 空格分隔也认
        assert_eq!(strip_markers(" -4K 愛音"), "-愛音");
        // 标记剥完只剩分隔符时整体丢弃
        assert_eq!(strip_markers("-HD_"), "");
    }

    #[test]
    fn looks_like_marker_only_without_actress() {
        for rest in ["-C", "_CH", "-AI", "_restored", "-U", "-miru", "F"] {
            assert!(looks_like_marker(rest), "case: {}", rest);
        }
        for rest in ["", "-爱音麻里亚", "-柏木文香", "-VeryLongLatinName"] {
            assert!(!looks_like_marker(rest), "case: {}", rest);
        }
    }

    #[test]
    fn trailing_domain_and_garbage_prefix() {
        assert_eq!(strip_trailing_domain("SSNI-424~dex369.com"), "SSNI-424");
        assert_eq!(strip_trailing_domain("SSNI-424"), "SSNI-424");
        assert!(is_garbage_prefix("hkbisi.com@"));
        assert!(is_garbage_prefix("madoubt.com 938382.xyz "));
        assert!(!is_garbage_prefix("我的收藏 "));
    }

    #[test]
    fn build_target_and_named_actors() {
        let p = parse_series("MIAA-598-日泉舞香").unwrap();
        assert_eq!(build_target(&p, true).core, "MIAA-598-日泉舞香");
        assert_eq!(named_actors(&build_target(&p, true).tail), vec!["日泉舞香"]);

        let p = parse_series("JUFE-495_CH-nyap2p.com-五日市芽依").unwrap();
        assert_eq!(build_target(&p, true).core, "JUFE-495-五日市芽依");
        assert_eq!(build_target(&p, false).core, "JUFE-495_CH-nyap2p.com-五日市芽依");

        let p = parse_series("@MIDV-186-U").unwrap();
        let t = build_target(&p, true);
        assert_eq!(t.core, "MIDV-186");
        assert!(t.tail.is_empty());
        assert!(named_actors(&t.tail).is_empty());
    }
}
