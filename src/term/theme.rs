//! 终端配色主题表（0.10.0 设置页重做）。
//!
//! 只收公开配色的色值并注明来源：Solarized 是 Ethan Schoonover 公开的
//! 配色方案，Tokyo Night / Tokyo Day 是 folke/tokyonight.nvim 公开主题的
//! 色值；hapcd-dark 是 HapCD 原有写死配色（xterm 16 色 + #d4d4d4/#1e1e1e），
//! hapcd-light 是本项目自配的浅色版。信息架构参考同类终端的设置页，
//! 代码与文案均为自写，不抄任何 GPL 项目的实现。

use crate::yt::KeywordRule;

/// 一套终端配色：默认前景/背景/光标 + ANSI 16 色（0-7 标准、8-15 高亮）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermPalette {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub cursor: [u8; 3],
    pub ansi: [[u8; 3]; 16],
}

/// 一套可选终端主题。`id` 存进设置文件（term_theme_light/dark），
/// 改名会让老设置回退默认，所以 id 只增不改。
#[derive(Debug, Clone, Copy)]
pub struct TermTheme {
    pub id: &'static str,
    pub name: &'static str,
    /// true = 深色栏主题，false = 浅色栏主题。
    pub dark: bool,
    pub palette: TermPalette,
}

const fn rgb(hex: u32) -> [u8; 3] {
    [
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    ]
}

/// HapCD 原有深色配色（0.10.0 前写死在 state.rs 的 DEFAULT_FG/BG +
/// xterm PALETTE_16，原样保留为默认深色主题，升级不换色）。
pub const HAPCD_DARK: TermPalette = TermPalette {
    fg: rgb(0xd4d4d4),
    bg: rgb(0x1e1e1e),
    cursor: rgb(0xd4d4d4),
    ansi: [
        rgb(0x000000),
        rgb(0xcd0000),
        rgb(0x00cd00),
        rgb(0xcdcd00),
        rgb(0x0000ee),
        rgb(0xcd00cd),
        rgb(0x00cdcd),
        rgb(0xe5e5e5),
        rgb(0x7f7f7f),
        rgb(0xff0000),
        rgb(0x00ff00),
        rgb(0xffff00),
        rgb(0x5c5cff),
        rgb(0xff00ff),
        rgb(0x00ffff),
        rgb(0xffffff),
    ],
};

/// HapCD 自配浅色配色（白底深字，ANSI 白/亮白压成灰，免得白字贴白底）。
const HAPCD_LIGHT: TermPalette = TermPalette {
    fg: rgb(0x1f2328),
    bg: rgb(0xffffff),
    cursor: rgb(0x0969da),
    ansi: [
        rgb(0x24292f),
        rgb(0xcf222e),
        rgb(0x116329),
        rgb(0x9a6700),
        rgb(0x0969da),
        rgb(0x8250df),
        rgb(0x1b7c83),
        rgb(0x6e7781),
        rgb(0x57606a),
        rgb(0xa40e26),
        rgb(0x1a7f37),
        rgb(0xbf8700),
        rgb(0x218bff),
        rgb(0xa475f9),
        rgb(0x3192aa),
        rgb(0x8c959f),
    ],
};

/// Solarized 16 色（公开色值：base03 #002b36 … base3 #fdf6e3，
/// yellow #b58900 / orange #cb4b16 / red #dc322f / magenta #d33682 /
/// violet #6c71c4 / blue #268bd2 / cyan #2aa198 / green #859900），
/// 浅/深两套共用同一张 ANSI 表，只换 fg/bg/cursor。
const SOLARIZED_ANSI: [[u8; 3]; 16] = [
    rgb(0x073642), // black = base02
    rgb(0xdc322f), // red
    rgb(0x859900), // green
    rgb(0xb58900), // yellow
    rgb(0x268bd2), // blue
    rgb(0xd33682), // magenta
    rgb(0x2aa198), // cyan
    rgb(0xeee8d5), // white = base2
    rgb(0x002b36), // bright black = base03
    rgb(0xcb4b16), // bright red = orange
    rgb(0x586e75), // bright green = base01
    rgb(0x657b83), // bright yellow = base00
    rgb(0x839496), // bright blue = base0
    rgb(0x6c71c4), // bright magenta = violet
    rgb(0x93a1a1), // bright cyan = base1
    rgb(0xfdf6e3), // bright white = base3
];

const SOLARIZED_LIGHT: TermPalette = TermPalette {
    fg: rgb(0x657b83), // base00
    bg: rgb(0xfdf6e3), // base3
    cursor: rgb(0x586e75), // base01
    ansi: SOLARIZED_ANSI,
};

const SOLARIZED_DARK: TermPalette = TermPalette {
    fg: rgb(0x839496), // base0
    bg: rgb(0x002b36), // base03
    cursor: rgb(0x93a1a1), // base1
    ansi: SOLARIZED_ANSI,
};

/// Tokyo Night（folke/tokyonight.nvim 公开色值）。
const TOKYO_NIGHT: TermPalette = TermPalette {
    fg: rgb(0xc0caf5),
    bg: rgb(0x1a1b26),
    cursor: rgb(0xc0caf5),
    ansi: [
        rgb(0x15161e),
        rgb(0xf7768e),
        rgb(0x9ece6a),
        rgb(0xe0af68),
        rgb(0x7aa2f7),
        rgb(0xbb9af7),
        rgb(0x7dcfff),
        rgb(0xa9b1d6),
        rgb(0x414868),
        rgb(0xf7768e),
        rgb(0x9ece6a),
        rgb(0xe0af68),
        rgb(0x7aa2f7),
        rgb(0xbb9af7),
        rgb(0x7dcfff),
        rgb(0xc0caf5),
    ],
};

/// Tokyo Day（folke/tokyonight.nvim 的 day 变体公开色值）。
const TOKYO_DAY: TermPalette = TermPalette {
    fg: rgb(0x3760bf),
    bg: rgb(0xe1e2e7),
    cursor: rgb(0x3760bf),
    ansi: [
        rgb(0xb4b5b9),
        rgb(0xf52a65),
        rgb(0x587539),
        rgb(0x8c6c3e),
        rgb(0x2e7de9),
        rgb(0x9854f1),
        rgb(0x007197),
        rgb(0x6172b0),
        rgb(0xa1a6c5),
        rgb(0xf52a65),
        rgb(0x587539),
        rgb(0x8c6c3e),
        rgb(0x2e7de9),
        rgb(0x9854f1),
        rgb(0x007197),
        rgb(0x3760bf),
    ],
};

/// 0.11.2 扩充的自配主题（色值本项目自配，只借通用色相概念，
/// 不抄任何同类产品的具体色表）。用小助手把一张表写成一行。
const fn pal(fg: u32, bg: u32, cursor: u32, ansi: [u32; 16]) -> TermPalette {
    let mut out = [[0u8; 3]; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = rgb(ansi[i]);
        i += 1;
    }
    TermPalette { fg: rgb(fg), bg: rgb(bg), cursor: rgb(cursor), ansi: out }
}

/// 墨黑：近纯黑底、中性灰阶。
const INK_BLACK: TermPalette = pal(0xd6d6da, 0x09090b, 0xf5f5f7, [
    0x18181b, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe4e4e7,
    0x52525b, 0xfca5a5, 0x86efac, 0xfde047, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xfafafa,
]);
/// 纸白：暖白纸面、墨字。
const PAPER_WHITE: TermPalette = pal(0x2b2620, 0xfbfaf7, 0xb45309, [
    0x3f3a33, 0xb91c1c, 0x15803d, 0xa16207, 0x1d4ed8, 0x7e22ce, 0x0e7490, 0x78716c,
    0x57534e, 0xdc2626, 0x16a34a, 0xca8a04, 0x2563eb, 0x9333ea, 0x0891b2, 0xa8a29e,
]);
/// 海浪：深海青底。
const OCEAN_WAVE: TermPalette = pal(0xd7f0f2, 0x062a33, 0x2dd4bf, [
    0x0b3b47, 0xfb7185, 0x34d399, 0xfbbf24, 0x38bdf8, 0xa78bfa, 0x22d3ee, 0xcffafe,
    0x155e75, 0xfda4af, 0x6ee7b7, 0xfcd34d, 0x7dd3fc, 0xc4b5fd, 0x67e8f9, 0xecfeff,
]);
/// 黑曜：蓝灰黑底。
const OBSIDIAN: TermPalette = pal(0xe2e8f0, 0x111318, 0x94a3b8, [
    0x1e293b, 0xef4444, 0x22c55e, 0xeab308, 0x3b82f6, 0xa855f7, 0x06b6d4, 0xcbd5e1,
    0x475569, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xf8fafc,
]);
/// 莲白：粉白底、藕紫字。
const LOTUS_WHITE: TermPalette = pal(0x3b2f3a, 0xfdf7fa, 0xdb2777, [
    0x4a3548, 0xbe123c, 0x15803d, 0xb45309, 0x2563eb, 0xa21caf, 0x0f766e, 0x9d8a9c,
    0x6b5568, 0xe11d48, 0x16a34a, 0xd97706, 0x3b82f6, 0xc026d3, 0x14b8a6, 0xb8a6b5,
]);
/// 霓蓝：深蓝底、高饱和霓虹色。
const NEON_BLUE: TermPalette = pal(0xdbeafe, 0x050a1f, 0x38bdf8, [
    0x0f1e4d, 0xff4d6d, 0x00e676, 0xffea00, 0x2979ff, 0xd500f9, 0x00e5ff, 0xe3f2fd,
    0x3d5a99, 0xff80ab, 0x69f0ae, 0xffff8d, 0x82b1ff, 0xea80fc, 0x84ffff, 0xffffff,
]);
/// 矩阵：黑底荧光绿。
const MATRIX: TermPalette = pal(0xb6ffc9, 0x020a04, 0x00ff41, [
    0x0a2e14, 0xff5252, 0x00e676, 0xc6ff00, 0x40c4ff, 0xb388ff, 0x64ffda, 0xa7f3c9,
    0x1b5e20, 0xff8a80, 0x69f0ae, 0xeeff41, 0x80d8ff, 0xd1c4e9, 0xa7ffeb, 0xe8fff0,
]);
/// 赤红：暗红底。
const CRIMSON: TermPalette = pal(0xfde8e8, 0x1f0608, 0xef4444, [
    0x3b0d12, 0xef4444, 0x4ade80, 0xf59e0b, 0x60a5fa, 0xf472b6, 0x2dd4bf, 0xfecaca,
    0x7f1d1d, 0xf87171, 0x86efac, 0xfbbf24, 0x93c5fd, 0xf9a8d4, 0x5eead4, 0xfff1f2,
]);
/// 石板：石板蓝灰底。
const SLATE: TermPalette = pal(0xe2e8f0, 0x1e293b, 0x38bdf8, [
    0x0f172a, 0xf87171, 0x4ade80, 0xfbbf24, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe2e8f0,
    0x64748b, 0xfca5a5, 0x86efac, 0xfcd34d, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf8fafc,
]);
/// 极光：深青底、极光绿紫。
const AURORA: TermPalette = pal(0xe0f7ee, 0x071a1c, 0x34d399, [
    0x0c2b2e, 0xfb7185, 0x34d399, 0xfde68a, 0x38bdf8, 0xa78bfa, 0x2dd4bf, 0xd1fae5,
    0x134e4a, 0xfda4af, 0x6ee7b7, 0xfef3c7, 0x7dd3fc, 0xc4b5fd, 0x5eead4, 0xf0fdf9,
]);
/// 兰紫：深紫底。
const ORCHID_PURPLE: TermPalette = pal(0xf0e6ff, 0x180a2e, 0xc084fc, [
    0x2e1065, 0xfb7185, 0x4ade80, 0xfacc15, 0x818cf8, 0xe879f9, 0x22d3ee, 0xe9d5ff,
    0x5b21b6, 0xfda4af, 0x86efac, 0xfde047, 0xa5b4fc, 0xf0abfc, 0x67e8f9, 0xfaf5ff,
]);
/// 余烬：焦棕底、橙色余烬。
const EMBER: TermPalette = pal(0xfde6d8, 0x1c0f08, 0xfb923c, [
    0x331a0d, 0xf87171, 0xa3e635, 0xfbbf24, 0x7dd3fc, 0xf0abfc, 0x2dd4bf, 0xfed7aa,
    0x7c2d12, 0xfca5a5, 0xbef264, 0xfcd34d, 0xbae6fd, 0xf5d0fe, 0x99f6e4, 0xfff7ed,
]);
/// 砂岩：沙色浅底、棕字。
const SANDSTONE: TermPalette = pal(0x3d3125, 0xf5ead9, 0xb45309, [
    0x4a3a28, 0xb91c1c, 0x3f6212, 0xa16207, 0x1e40af, 0x7e22ce, 0x155e75, 0x8a7a63,
    0x6b5a44, 0xdc2626, 0x65a30d, 0xca8a04, 0x2563eb, 0x9333ea, 0x0891b2, 0xb5a58c,
]);
/// 霜白：冷灰白底、石板字。
const FROST_WHITE: TermPalette = pal(0x1e293b, 0xf1f5f9, 0x0284c7, [
    0x334155, 0xdc2626, 0x16a34a, 0xd97706, 0x2563eb, 0x9333ea, 0x0891b2, 0x94a3b8,
    0x64748b, 0xef4444, 0x22c55e, 0xf59e0b, 0x3b82f6, 0xa855f7, 0x06b6d4, 0xcbd5e1,
]);

/// 全部可选主题，浅色在前、深色在后（设置页两栏各取一半）。
/// 「跟随应用」不是一套配色，由 gui 层按应用明暗在浅/深两栏间选，不入表。
/// 老 id（hapcd-light/hapcd-dark 等）只改显示名（明亮/暗夜），id 不动，
/// 老设置文件继续命中；新主题 id 为拼音/英文短名，同样只增不改。
pub const TERM_THEMES: &[TermTheme] = &[
    TermTheme { id: "hapcd-light", name: "明亮", dark: false, palette: HAPCD_LIGHT },
    TermTheme { id: "paper-white", name: "纸白", dark: false, palette: PAPER_WHITE },
    TermTheme { id: "lotus-white", name: "莲白", dark: false, palette: LOTUS_WHITE },
    TermTheme { id: "sandstone", name: "砂岩", dark: false, palette: SANDSTONE },
    TermTheme { id: "frost-white", name: "霜白", dark: false, palette: FROST_WHITE },
    TermTheme { id: "solarized-light", name: "Solarized Light", dark: false, palette: SOLARIZED_LIGHT },
    TermTheme { id: "tokyo-day", name: "Tokyo Day", dark: false, palette: TOKYO_DAY },
    TermTheme { id: "hapcd-dark", name: "暗夜", dark: true, palette: HAPCD_DARK },
    TermTheme { id: "ink-black", name: "墨黑", dark: true, palette: INK_BLACK },
    TermTheme { id: "ocean-wave", name: "海浪", dark: true, palette: OCEAN_WAVE },
    TermTheme { id: "obsidian", name: "黑曜", dark: true, palette: OBSIDIAN },
    TermTheme { id: "neon-blue", name: "霓蓝", dark: true, palette: NEON_BLUE },
    TermTheme { id: "matrix", name: "矩阵", dark: true, palette: MATRIX },
    TermTheme { id: "crimson", name: "赤红", dark: true, palette: CRIMSON },
    TermTheme { id: "slate", name: "石板", dark: true, palette: SLATE },
    TermTheme { id: "aurora", name: "极光", dark: true, palette: AURORA },
    TermTheme { id: "orchid-purple", name: "兰紫", dark: true, palette: ORCHID_PURPLE },
    TermTheme { id: "ember", name: "余烬", dark: true, palette: EMBER },
    TermTheme { id: "solarized-dark", name: "Solarized Dark", dark: true, palette: SOLARIZED_DARK },
    TermTheme { id: "tokyo-night", name: "Tokyo Night", dark: true, palette: TOKYO_NIGHT },
];

/// 全部主题（与 [`TERM_THEMES`] 同一份表，浅色在前、深色在后）。
pub fn all_themes() -> &'static [TermTheme] {
    TERM_THEMES
}

/// 按明暗取主题子集（设置页浅/深两栏用），保持表内顺序。
pub fn themes_by_dark(dark: bool) -> Vec<&'static TermTheme> {
    TERM_THEMES.iter().filter(|t| t.dark == dark).collect()
}

/// 默认主题 id（浅/深各一）：老设置文件没有新字段时落到这里，
/// 深色与升级前写死的配色一致。
pub const DEFAULT_THEME_LIGHT: &str = "hapcd-light";
pub const DEFAULT_THEME_DARK: &str = "hapcd-dark";

/// 按 id 查主题，查不到返回 None（调用方回退默认）。
pub fn theme_by_id(id: &str) -> Option<&'static TermTheme> {
    TERM_THEMES.iter().find(|t| t.id == id)
}

/// 解析设置里存的主题 id 成配色：id 不认识（老版本/手改坏了）时
/// 按当前明暗回退到默认主题，绝不让终端没颜色。
pub fn palette_for(id: &str, dark: bool) -> TermPalette {
    if let Some(theme) = theme_by_id(id) {
        return theme.palette;
    }
    let fallback = if dark { DEFAULT_THEME_DARK } else { DEFAULT_THEME_LIGHT };
    theme_by_id(fallback).expect("默认主题 id 必须在表里").palette
}

/// 解析 "#RRGGBB" / "RRGGBB" / "#RGB" 颜色（关键字规则的颜色存这个格式）。
/// 解析不了返回 None，调用方跳过这条规则而不是画错色。
pub fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.trim().strip_prefix('#').unwrap_or_else(|| s.trim());
    let byte = |part: &str| u8::from_str_radix(part, 16).ok();
    match hex.len() {
        6 => Some([byte(&hex[0..2])?, byte(&hex[2..4])?, byte(&hex[4..6])?]),
        3 => {
            let mut out = [0u8; 3];
            for (i, c) in hex.chars().enumerate() {
                let v = c.to_digit(16)? as u8;
                out[i] = v * 16 + v;
            }
            Some(out)
        }
        _ => None,
    }
}

/// 编译好的关键字规则（0.15.0）：正则只在规则变更时编译一次，
/// 终端每帧渲染走 `keyword_matches_compiled`，不重复编译。
pub struct CompiledKeywordRule {
    pub regex: regex::Regex,
    pub color: [u8; 3],
}

/// 把规则表编译成可匹配形态：未启用/空正则/正则不合法/颜色
/// 解析不了的规则跳过（设置页对不合法正则与颜色单独标红）。
pub fn compile_keyword_rules(rules: &[KeywordRule]) -> Vec<CompiledKeywordRule> {
    rules
        .iter()
        .filter(|r| r.enabled && !r.keyword.trim().is_empty())
        .filter_map(|r| {
            Some(CompiledKeywordRule {
                regex: regex::Regex::new(&r.keyword).ok()?,
                color: parse_hex_color(&r.color)?,
            })
        })
        .collect()
}

/// 正则是否合法（设置页标红用；空串视为未填、不算错）。
pub fn keyword_regex_valid(pattern: &str) -> bool {
    pattern.trim().is_empty() || regex::Regex::new(pattern).is_ok()
}

/// 关键字高亮匹配（终端格子后处理与设置页预览共用）：对 `line`
/// 的每个字符返回命中规则的颜色（None = 不上色）。正则匹配、
/// 区分大小写；规则按从上到下应用，同一字符先命中的规则赢，
/// 后面的规则只补还没上色的部分。
pub fn keyword_matches_compiled(
    line: &str,
    compiled: &[CompiledKeywordRule],
) -> Vec<Option<[u8; 3]>> {
    // 字符下标 -> 字节偏移，方便把正则的字节区间换算成字符区间。
    let mut byte_of_char: Vec<usize> = line.char_indices().map(|(b, _)| b).collect();
    byte_of_char.push(line.len());
    let mut out: Vec<Option<[u8; 3]>> = vec![None; byte_of_char.len() - 1];
    if compiled.is_empty() || line.is_empty() {
        return out;
    }
    for rule in compiled {
        for m in rule.regex.find_iter(line) {
            if m.start() == m.end() {
                continue; // 零宽命中不上色
            }
            let cs = byte_of_char.partition_point(|&b| b < m.start());
            let ce = byte_of_char.partition_point(|&b| b < m.end());
            for slot in &mut out[cs..ce] {
                if slot.is_none() {
                    *slot = Some(rule.color);
                }
            }
        }
    }
    out
}

/// 一次性匹配（设置页预览用；终端渲染走编译缓存版）。
pub fn keyword_matches(line: &str, rules: &[KeywordRule]) -> Vec<Option<[u8; 3]>> {
    keyword_matches_compiled(line, &compile_keyword_rules(rules))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(keyword: &str, color: &str, enabled: bool) -> KeywordRule {
        KeywordRule {
            keyword: keyword.to_string(),
            color: color.to_string(),
            enabled,
            note: String::new(),
            notify: false,
        }
    }

    #[test]
    fn theme_table_is_complete_and_unique() {
        // 至少浅深各三套，id 不重复，默认 id 都在表里且明暗对得上。
        assert!(TERM_THEMES.iter().filter(|t| !t.dark).count() >= 3);
        assert!(TERM_THEMES.iter().filter(|t| t.dark).count() >= 3);
        for (i, a) in TERM_THEMES.iter().enumerate() {
            for b in &TERM_THEMES[i + 1..] {
                assert_ne!(a.id, b.id, "主题 id 重复：{}", a.id);
            }
            assert!(!a.name.is_empty());
        }
        assert!(!theme_by_id(DEFAULT_THEME_LIGHT).unwrap().dark);
        assert!(theme_by_id(DEFAULT_THEME_DARK).unwrap().dark);
        for id in ["hapcd-light", "hapcd-dark", "solarized-light", "solarized-dark", "tokyo-day", "tokyo-night"] {
            assert!(theme_by_id(id).is_some(), "缺主题 {id}");
        }
    }

    #[test]
    fn named_theme_set_present_with_correct_dark_flags() {
        // 0.11.2 命名集：明亮/暗夜是老 hapcd-light/dark 改显示名（id 不变），
        // 其余为新增；浅色五套 dark=false，其余 dark=true。
        let light = ["明亮", "纸白", "莲白", "砂岩", "霜白"];
        let dark = [
            "暗夜", "墨黑", "海浪", "黑曜", "霓蓝", "矩阵", "赤红", "石板", "极光", "兰紫",
            "余烬",
        ];
        for name in light {
            let t = all_themes().iter().find(|t| t.name == name);
            assert!(t.is_some_and(|t| !t.dark), "浅色主题 {name} 缺失或 dark 标错");
        }
        for name in dark {
            let t = all_themes().iter().find(|t| t.name == name);
            assert!(t.is_some_and(|t| t.dark), "深色主题 {name} 缺失或 dark 标错");
        }
        // 名字也不重复（设置页靠名字区分），且浅色在前、深色在后。
        for (i, a) in TERM_THEMES.iter().enumerate() {
            for b in &TERM_THEMES[i + 1..] {
                assert_ne!(a.name, b.name, "主题名重复：{}", a.name);
            }
            if a.dark {
                assert!(TERM_THEMES[i..].iter().all(|t| t.dark), "深色后不应再有浅色");
            }
        }
        assert_eq!(all_themes().len(), TERM_THEMES.len());
        assert_eq!(themes_by_dark(false).len() + themes_by_dark(true).len(), TERM_THEMES.len());
        // 老 id 仍命中且就是明亮/暗夜（老设置兼容）。
        assert_eq!(theme_by_id("hapcd-light").unwrap().name, "明亮");
        assert_eq!(theme_by_id("hapcd-dark").unwrap().name, "暗夜");
        // 每套 fg 与 bg 不能同色（同色即看不见字）。
        for t in TERM_THEMES {
            assert_ne!(t.palette.fg, t.palette.bg, "{} fg==bg", t.name);
        }
    }

    #[test]
    fn palette_for_unknown_id_falls_back_by_mode() {
        assert_eq!(palette_for("no-such-theme", true), HAPCD_DARK);
        assert_eq!(palette_for("", false), theme_by_id(DEFAULT_THEME_LIGHT).unwrap().palette);
        // 认识的 id 原样返回，哪怕明暗栏对不上（用户手改设置也不拦）。
        assert_eq!(palette_for("tokyo-night", false), TOKYO_NIGHT);
    }

    #[test]
    fn hapcd_dark_matches_legacy_hardcoded_colors() {
        // 升级不换色：默认深色 = 0.10.0 前写死的 fg/bg 与 xterm 红。
        assert_eq!(HAPCD_DARK.fg, [0xd4, 0xd4, 0xd4]);
        assert_eq!(HAPCD_DARK.bg, [0x1e, 0x1e, 0x1e]);
        assert_eq!(HAPCD_DARK.ansi[1], [0xcd, 0x00, 0x00]);
        assert_eq!(HAPCD_DARK.ansi[15], [0xff, 0xff, 0xff]);
    }

    #[test]
    fn parse_hex_color_forms() {
        assert_eq!(parse_hex_color("#FF0000"), Some([255, 0, 0]));
        assert_eq!(parse_hex_color("00ff80"), Some([0, 255, 128]));
        assert_eq!(parse_hex_color("#f00"), Some([255, 0, 0]));
        assert_eq!(parse_hex_color("red"), None);
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color(""), None);
    }

    #[test]
    fn keyword_matches_substring_rules() {
        let rules = vec![
            rule("ERROR", "#FF0000", true),
            rule("ok", "#00FF00", false), // 未启用不算
            rule("", "#0000FF", true),    // 空关键词跳过
            rule("bad", "not-a-color", true),
        ];
        let m = keyword_matches("ok ERROR bad ERROR", &rules);
        // "ok " 三格无色，ERROR 五格红，空格+bad+空格无色，再 ERROR 红。
        assert_eq!(&m[0..3], &[None, None, None]);
        assert!(m[3..8].iter().all(|c| *c == Some([255, 0, 0])));
        assert!(m[8..13].iter().all(|c| c.is_none()));
        assert!(m[13..18].iter().all(|c| *c == Some([255, 0, 0])));
    }

    #[test]
    fn keyword_matches_first_rule_wins_and_cjk() {
        let rules = vec![rule("失败", "#FF0000", true), rule("败", "#0000FF", true)];
        let m = keyword_matches("下载失败了", &rules);
        assert_eq!(m[0], None);
        assert_eq!(m[2], Some([255, 0, 0]));
        assert_eq!(m[3], Some([255, 0, 0]), "先命中的规则赢");
        assert_eq!(m[4], None);
        // 关键词比整行还长：不 panic、全无色。
        assert!(keyword_matches("ab", &[rule("abcdef", "#FF0000", true)])
            .iter()
            .all(|c| c.is_none()));
    }

    #[test]
    fn keyword_matches_regex_and_invalid_pattern() {
        let rules = vec![
            rule(r"\b\d+\.\d+\.\d+\.\d+\b", "#1888a3", true),
            rule("[unclosed", "#FF0000", true), // 不合法正则跳过不 panic
            rule(r"\d+", "#5f74e8", true),
        ];
        assert!(!keyword_regex_valid("[unclosed"));
        assert!(keyword_regex_valid(r"\d+"));
        assert!(keyword_regex_valid(""));
        let m = keyword_matches("ip 10.0.3.15 port 8080", &rules);
        // IP 整段青（先命中赢，数字规则不覆盖），8080 蓝。
        assert!(m[3..12].iter().all(|c| *c == Some([0x18, 0x88, 0xa3])));
        assert!(m[18..22].iter().all(|c| *c == Some([0x5f, 0x74, 0xe8])));
    }

    #[test]
    fn default_keyword_rules_all_compile() {
        let defaults = crate::yt::default_keyword_rules();
        assert_eq!(defaults.len(), 11);
        assert_eq!(compile_keyword_rules(&defaults).len(), 11);
        let m = keyword_matches(
            "09:13:07 ERROR upstream 10.20.3.15:5432 refused",
            &defaults,
        );
        assert!(m.iter().any(|c| *c == Some([0xe1, 0x46, 0x46])), "ERROR 红");
        assert!(m.iter().any(|c| *c == Some([0x18, 0x88, 0xa3])), "IPv4 青");
        assert!(m.iter().any(|c| *c == Some([0xaf, 0x70, 0x07])), "时间金");
    }
}
