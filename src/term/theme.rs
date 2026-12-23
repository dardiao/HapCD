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

/// 全部可选主题，浅色在前、深色在后（设置页两栏各取一半）。
pub const TERM_THEMES: &[TermTheme] = &[
    TermTheme { id: "hapcd-light", name: "HapCD Light", dark: false, palette: HAPCD_LIGHT },
    TermTheme { id: "solarized-light", name: "Solarized Light", dark: false, palette: SOLARIZED_LIGHT },
    TermTheme { id: "tokyo-day", name: "Tokyo Day", dark: false, palette: TOKYO_DAY },
    TermTheme { id: "hapcd-dark", name: "HapCD Dark", dark: true, palette: HAPCD_DARK },
    TermTheme { id: "solarized-dark", name: "Solarized Dark", dark: true, palette: SOLARIZED_DARK },
    TermTheme { id: "tokyo-night", name: "Tokyo Night", dark: true, palette: TOKYO_NIGHT },
];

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

/// 关键字高亮匹配（纯函数，终端格子后处理与设置页预览共用）：
/// 对 `line` 的每个字符返回命中规则的颜色（None = 不上色）。
/// 子串匹配、区分大小写；空关键词/未启用/颜色解析不了的规则跳过；
/// 多条规则命中同一字符时后写的覆盖先写的（方便叠加修正）。
pub fn keyword_matches(line: &str, rules: &[KeywordRule]) -> Vec<Option<[u8; 3]>> {
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<Option<[u8; 3]>> = vec![None; chars.len()];
    for rule in rules {
        if !rule.enabled || rule.keyword.is_empty() {
            continue;
        }
        let Some(color) = parse_hex_color(&rule.color) else {
            continue;
        };
        let needle: Vec<char> = rule.keyword.chars().collect();
        if needle.len() > chars.len() {
            continue;
        }
        for start in 0..=(chars.len() - needle.len()) {
            if chars[start..start + needle.len()] == needle[..] {
                for slot in &mut out[start..start + needle.len()] {
                    *slot = Some(color);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(keyword: &str, color: &str, enabled: bool) -> KeywordRule {
        KeywordRule {
            keyword: keyword.to_string(),
            color: color.to_string(),
            enabled,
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
    fn keyword_matches_later_rule_wins_and_cjk() {
        let rules = vec![rule("失败", "#FF0000", true), rule("败", "#0000FF", true)];
        let m = keyword_matches("下载失败了", &rules);
        assert_eq!(m[0], None);
        assert_eq!(m[2], Some([255, 0, 0]));
        assert_eq!(m[3], Some([0, 0, 255]), "后写的规则覆盖先写的");
        assert_eq!(m[4], None);
        // 关键词比整行还长：不 panic、全无色。
        assert!(keyword_matches("ab", &[rule("abcdef", "#FF0000", true)])
            .iter()
            .all(|c| c.is_none()));
    }
}
