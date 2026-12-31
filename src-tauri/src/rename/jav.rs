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
/// 文件名尾部残留的站点标记，如 `SSNI-424~dex369.com`、`TEK-099-uncensored-nyap2p.com`
/// 域名主体不含 `-`，避免把 `CODE-tag-site.com` 整串连同番号一起吞掉
static RE_TRAILING_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[~@_\-\s.])(?:www\.)?[a-z0-9]+\.(?:com|net|me|xyz|cc|top|vip|org|site|club|info|tv|la)\s*$")
        .unwrap()
});
/// 垃圾域名（任意位置出现都识别/清除；域名主体不含 `-`，避免跨连字符吞掉番号或演员名）
static RE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:www\.)?[a-z0-9]+\.(?:com|net|me|xyz|cc|top|vip|org|site|club|info|tv|la)")
        .unwrap()
});
static RE_CJK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{4e00}-\u{9fff}\u{3040}-\u{30ff}]").unwrap());
/// 垃圾前缀特征（域名、@）
static RE_GARBAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@|\.com|\.net|\.me|\.xyz|\.vip|\.top").unwrap());
static RE_LEAD_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[-_\s.]+").unwrap());
static RE_MULTI_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_\s.]{2,}").unwrap());
/// 组合画质/帧率/编码词元（无分隔符连写，如 `4K60fps`、`1080p60`、`FHD60fps`、`4KHDR`、`4KHEVC10bit`）
static RE_COMPOUND_SPEC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[-_\s.])(?:(?:[2468]k|480p|720p|1080p|2160p|fhd|uhd|hd|30fps|60fps|120fps|fps30|fps60|fps120|60帧|120帧|h264|h265|x264|x265|hevc|av1|avc|10bit|8bit|hdr|sdr|remux){2,}|(?:[2468]k|720p|1080p|2160p|fhd|uhd|hd)(?:30|60|120)(?:fps|帧)?)([-_\s.]|$)",
    )
    .unwrap()
});

/// 版本标记词表（小写比较）：编号后作为独立词元出现时一律剥离
const MARKER_TOKENS: &[&str] = &[
    // 字幕/语言
    "c", "ch", "cc", "chs", "cht", "sub", "subs",
    "chsub", "cnsub", "engsub", "hardsub", "softsub", "subbed",
    "中文字幕", "中字", "中字版", "中文", "字幕", "字幕版", "内嵌字幕", "外挂字幕", "无字幕",
    // 无码/破解/泄露
    "u", "uc", "v", "uncen", "uncensored", "leak", "leaked", "decensored",
    "umr", "unc", "cracked",
    "无码破解", "無碼破解", "无码流出", "無碼流出", "无码", "無碼", "破解", "破解版",
    "流出", "流出版", "步兵", "去码", "去碼", "高清无码", "高清無碼", "完整版", "未删减", "未刪減",
    // 画质/规格
    "hd", "fhd", "uhd", "sd", "2k", "4k", "6k", "8k",
    "1080p", "720p", "2160p", "480p",
    "h264", "h265", "x264", "x265", "hevc", "av1", "avc",
    "60fps", "fps60", "120fps", "fps120", "30fps", "fps30",
    "60p", "120p", "30p",
    "10bit", "8bit", "hdr", "sdr", "remux", "aac", "flac",
    "webdl", "webrip", "bdrip", "bluray", "mp4", "mkv",
    "60帧", "120帧", "高清", "超清", "蓝光", "原画",
    // 水印/修复/加工
    "ai", "ltx", "wm", "nowm", "nowatermark",
    "restored", "restore", "remastered", "remaster", "enhanced", "enhance",
    "upscale", "upscaled", "denoise", "denoised", "repack", "proper", "clean", "cleaned", "reencode",
    "无水印", "無水印", "去水印", "无水印版", "無水印版", "去水印版",
    "ai修复", "ai增强", "修复", "修复版", "增强", "增强版", "重制", "重制版",
    // 破解组/来源标记
    "pj", "jasna", "nyap", "fhd_ch",
    "avfan", "dmm", "fanza", "mgstage",
    "98t", "sht", "sehuatang", "sis001", "2048", "thzu", "hhd800", "nyap2p", "色花堂", "九八堂",
];

/// 绝不作为 JAV 系列名的标记/技术/来源/分卷/域名后缀词（小写）
const NON_SERIES_PREFIXES: &[&str] = &[
    "ch", "cc", "chs", "cht", "sub", "subs",
    "uc", "uncen", "uncensored", "leak", "leaked", "decensored",
    "hd", "fhd", "uhd", "sd", "hevc", "avc", "fps", "hdr", "sdr",
    "ai", "ltx", "wm", "nowm", "restored", "remastered", "enhanced",
    "pj", "jasna", "nyap", "sht", "thzu", "hhd",
    "cd", "part", "disc", "disk", "vol",
    "com", "net", "org", "vip", "top", "www",
];

/// 整段命中即视为站点前缀而非番号（小写）
const NON_SERIES_WHOLE: &[&str] = &["sis001", "hhd800"];

/// 词元边界 = 开头或分隔符（含 `.`）之后、分隔符（含 `.`）或结尾之前。
/// 保留前后分隔符，这样相邻的同类标记也能各自命中
static TOKEN_RES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
    let mut toks: Vec<&'static str> = MARKER_TOKENS.to_vec();
    // 长的优先：`uncensored` 先于 `uncen`、`chs` 先于 `ch`
    toks.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    toks.into_iter()
        .map(|t| {
            let re = Regex::new(&format!(r"(^|[-_\s.])(?i:{})([-_\s.]|$)", regex::escape(t)))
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

/// 规范化数字编号：剥离 DMM/FANZA 常见的前导补零（如 `00459` → `459`、`00012` → `012`、`01024` → `1024`），
/// 常规系列至少保留 3 位，`HEYZO` 至少保留 4 位
fn normalize_id(series: &str, raw_id: &str) -> String {
    let min_len = if series == "HEYZO" { 4 } else { 3 };
    let mut s = raw_id;
    while s.len() > min_len && s.starts_with('0') {
        s = &s[1..];
    }
    s.to_string()
}

/// 排除 `SERIES-DIGITS.<tld>`（如 `FNS-257.cc`）被误判为域名
fn is_series_digit_domain(s: &str, domain_start: usize, domain_end: usize) -> bool {
    let host = s[domain_start..domain_end].split('.').next().unwrap_or("");
    if !(2..=6).contains(&host.len()) || !host.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let prefix = &s[..domain_start];
    let Some(before_sep) = prefix.strip_suffix('-').or_else(|| prefix.strip_suffix('_')) else {
        return false;
    };
    let bytes = before_sep.as_bytes();
    let mut i = bytes.len();
    while i > 0 && bytes[i - 1].is_ascii_alphabetic() {
        i -= 1;
    }
    let alpha_len = bytes.len() - i;
    if !(2..=8).contains(&alpha_len) {
        return false;
    }
    let series_low = before_sep[i..].to_ascii_lowercase();
    !NON_SERIES_PREFIXES.contains(&series_low.as_str())
}

/// 从名字中解析 系列-编号 段：过滤域名区间、非番号前缀词与 `@` 前的垃圾前缀，取首个有效匹配
pub fn parse_series(name: &str) -> Option<Parsed<'_>> {
    let domain_spans: Vec<(usize, usize)> = RE_DOMAIN
        .find_iter(name)
        .filter(|m| !is_series_digit_domain(name, m.start(), m.end()))
        .map(|m| (m.start(), m.end()))
        .collect();

    let mut candidates: Vec<regex::Captures<'_>> = Vec::new();
    for caps in RE_SEG.captures_iter(name) {
        let whole = caps.get(0).unwrap();
        let (start, end) = (whole.start(), whole.end());
        if domain_spans.iter().any(|&(ds, de)| start < de && end > ds) {
            continue;
        }
        let prefix_low = caps[1].to_ascii_lowercase();
        if NON_SERIES_PREFIXES.contains(&prefix_low.as_str()) {
            continue;
        }
        let whole_low = whole.as_str().to_ascii_lowercase();
        if NON_SERIES_WHOLE.contains(&whole_low.as_str()) {
            continue;
        }
        candidates.push(caps);
    }

    if let Some(at_pos) = name.rfind('@') {
        if candidates.iter().any(|c| c.get(0).unwrap().start() > at_pos) {
            candidates.retain(|c| c.get(0).unwrap().start() > at_pos);
        }
    }

    let caps = candidates.into_iter().next()?;
    let whole = caps.get(0).unwrap();
    let series = caps[1].to_ascii_uppercase();
    let id = normalize_id(&series, &caps[2]);
    Some(Parsed {
        start: whole.start(),
        end: whole.end(),
        series,
        id,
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
    if let Some(m) = RE_TRAILING_DOMAIN.find(stem) {
        let mut domain_start = m.start();
        if let Some(first) = stem[domain_start..].chars().next() {
            if matches!(first, '~' | '@' | '_' | '-' | '.') || first.is_whitespace() {
                domain_start += first.len_utf8();
            }
        }
        if is_series_digit_domain(stem, domain_start, m.end()) {
            return stem.to_string();
        }
        return stem[..m.start()].to_string();
    }
    stem.to_string()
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
    loop {
        let next = RE_COMPOUND_SPEC.replace_all(&s, "$1$2").into_owned();
        if next == s {
            break;
        }
        s = next;
    }
    for (_, re) in TOKEN_RES.iter() {
        // 每轮保留分隔符，相邻的同类标记要到下一轮才露出边界
        loop {
            let next = re.replace_all(&s, "$1$2").into_owned();
            if next == s {
                break;
            }
            s = next;
        }
    }
    s = RE_MULTI_SEP.replace_all(&s, "-").into_owned();
    s = s.trim_matches(|c| matches!(c, '-' | '_' | ' ' | '~' | '.')).to_string();
    if s.is_empty() {
        return String::new();
    }
    if lead.is_empty() {
        let orig_first = rest
            .split(|c| matches!(c, '-' | '_' | ' ' | '.'))
            .find(|tok| !tok.is_empty())
            .unwrap_or("");
        let new_first = s
            .split(|c| matches!(c, '-' | '_' | ' ' | '.'))
            .find(|tok| !tok.is_empty())
            .unwrap_or("");
        if orig_first.eq_ignore_ascii_case(new_first) {
            s
        } else {
            format!("-{}", s)
        }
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
        // 点同时作为左边界和右边界
        assert_eq!(strip_markers("-x.C"), "-x");
        assert_eq!(strip_markers(".restored"), "");
        assert_eq!(strip_markers(".restored.4K60fps"), "");
        assert_eq!(strip_markers("-C.restored"), "");
        assert_eq!(strip_markers(".restored-三上悠亚"), "-三上悠亚");
        assert_eq!(strip_markers(".三上悠亚"), "-三上悠亚");
        assert_eq!(strip_markers("-羽月乃苍.4K.有冈美羽"), "-羽月乃苍-有冈美羽");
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

    #[test]
    fn parse_ignores_marker_segments_and_strips_watermark_tokens() {
        let p = parse_series("SONE-492-LTX-98T").unwrap();
        assert_eq!(p.code(), "SONE-492");
        let t = build_target(&p, true);
        assert_eq!(t.core, "SONE-492");
        assert!(t.tail.is_empty());

        let p = parse_series("SSIS-469_60fps-LTX_无水印").unwrap();
        assert_eq!(p.code(), "SSIS-469");
        let t = build_target(&p, true);
        assert_eq!(t.core, "SSIS-469");
        assert!(t.tail.is_empty());
        assert!(named_actors(&t.tail).is_empty());

        let p = parse_series("SSIS-469_60fps-LTX_无水印-三上悠亚").unwrap();
        let t = build_target(&p, true);
        assert_eq!(t.core, "SSIS-469-三上悠亚");
        assert_eq!(named_actors(&t.tail), vec!["三上悠亚"]);

        for raw in [
            "hhd800.com@SONE-492-LTX-98T",
            "第一會所新片@SIS001@SONE-492-LTX-98T",
            "SONE-492-FPS60",
            "SONE-492-HD1080P",
            "SONE-492-CH-2024",
            "SONE-492-XYZ-98T",
            "SONE-492@uploader",
        ] {
            assert_eq!(parse_series(raw).unwrap().code(), "SONE-492", "case: {}", raw);
        }

        for raw in ["SSIS-469-无码破解-中文字幕", "SSIS-469_去水印版_AI修复"] {
            let p = parse_series(raw).unwrap();
            assert_eq!(build_target(&p, true).core, "SSIS-469", "case: {}", raw);
        }

        assert!(parse_series("LTX-98T").is_none());

        let p = parse_series("MIAA-598-素人").unwrap();
        let t = build_target(&p, true);
        assert_eq!(t.core, "MIAA-598-素人");
        assert_eq!(named_actors(&t.tail), vec!["素人"]);
    }

    #[test]
    fn domain_regex_does_not_swallow_hyphenated_codes_and_strips_v_marker() {
        assert_eq!(
            strip_trailing_domain("START-560v-uncensored-nyap2p.com"),
            "START-560v-uncensored"
        );
        assert_eq!(
            strip_trailing_domain("TEK-099-uncensored-nyap2p.com"),
            "TEK-099-uncensored"
        );
        assert_eq!(
            strip_trailing_domain("SSIS-655-miru-nyap2p.com"),
            "SSIS-655-miru"
        );

        for (raw, want) in [
            ("START-560v-uncensored-nyap2p.com", "START-560"),
            ("TEK-099-uncensored-nyap2p.com", "TEK-099"),
        ] {
            let p1 = parse_series(raw).unwrap();
            let t1 = build_target(&p1, true);
            assert_eq!(t1.core, want, "raw case: {}", raw);
            assert!(t1.tail.is_empty(), "raw case: {}", raw);

            let stripped = strip_trailing_domain(raw);
            let p2 = parse_series(&stripped).unwrap();
            let t2 = build_target(&p2, true);
            assert_eq!(t2.core, want, "stripped case: {}", raw);
            assert!(t2.tail.is_empty(), "stripped case: {}", raw);
        }

        let p = parse_series("START-560v-三上悠亚").unwrap();
        assert_eq!(build_target(&p, true).core, "START-560-三上悠亚");

        let p = parse_series("TEK-099-uncensored-nyap2p.com-三上悠亚").unwrap();
        assert_eq!(build_target(&p, true).core, "TEK-099-三上悠亚");

        let p = parse_series("SSIS-655-miru-nyap2p.com").unwrap();
        assert_eq!(build_target(&p, true).core, "SSIS-655-miru");

        assert_eq!(strip_markers("F-苍井真奈美"), "F-苍井真奈美");
    }

    #[test]
    fn normalizes_dmm_leading_zeros_and_strips_compound_spec_tokens() {
        for (raw, want_code, want_core) in [
            ("mida00459_4K60fps", "MIDA-459", "MIDA-459"),
            ("mimk00267_4K60fps", "MIMK-267", "MIMK-267"),
            ("sone00012", "SONE-012", "SONE-012"),
            ("ssis00001", "SSIS-001", "SSIS-001"),
            ("sdde01024", "SDDE-1024", "SDDE-1024"),
            ("118abp00123_4K60fps", "ABP-123", "ABP-123"),
            ("HEYZO-0123", "HEYZO-0123", "HEYZO-0123"),
            ("HEYZO-00123", "HEYZO-0123", "HEYZO-0123"),
            ("MIDA-459_1080p60fps-三上悠亚", "MIDA-459", "MIDA-459-三上悠亚"),
            ("MIDA-459_4KHDR_FHD60", "MIDA-459", "MIDA-459"),
            ("SSIS-655-miru", "SSIS-655", "SSIS-655-miru"),
        ] {
            let p = parse_series(raw).unwrap();
            assert_eq!(p.code(), want_code, "code case: {}", raw);
            let t = build_target(&p, true);
            assert_eq!(t.core, want_core, "core case: {}", raw);
        }
    }

    #[test]
    fn strips_dot_separated_markers_and_preserves_series_digit_tld_codes() {
        for (raw, want_code, want_core) in [
            ("avfan08.com@FNS-257.restored", "FNS-257", "FNS-257"),
            ("avfan07.com@NPJS-268_restored", "NPJS-268", "NPJS-268"),
            ("avfan08.com@FNS-257.4K60fps", "FNS-257", "FNS-257"),
            ("avfan08.com@FNS-257.cc", "FNS-257", "FNS-257"),
            ("avfan08.com@FNS-257.restored-三上悠亚", "FNS-257", "FNS-257-三上悠亚"),
        ] {
            let cleaned = strip_trailing_domain(raw);
            let p = parse_series(&cleaned).unwrap();
            assert_eq!(p.code(), want_code, "code case: {}", raw);
            let t = build_target(&p, true);
            assert_eq!(t.core, want_core, "core case: {}", raw);
        }

        // 受保护名字与真实站点前缀/后缀不受影响
        let p = parse_series("SSIS-655-miru").unwrap();
        assert_eq!(build_target(&p, true).core, "SSIS-655-miru");
        assert_eq!(strip_markers("F-苍井真奈美"), "F-苍井真奈美");
        assert_eq!(
            parse_series("madoubt.com 938382.xyz VDD-200").unwrap().code(),
            "VDD-200"
        );
        assert_eq!(
            parse_series("489155.com@ABF-017-UC").unwrap().code(),
            "ABF-017"
        );
        assert_eq!(
            strip_trailing_domain("TEK-099-uncensored-nyap2p.com"),
            "TEK-099-uncensored"
        );
    }
}
