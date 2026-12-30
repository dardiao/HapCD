//! 1.0.36 笔记渲染面自研文本画布（真 WPS 选区）：
//! Markdown 源码是唯一真相，画布把每行排成显示行（标记隐藏、
//! 样式保留），cosmic-text 真排版测宽/折行，字形级命中测试，
//! 字符级跨段拖选，选区高亮只包文字宽。纯逻辑在此（可测），
//! iced canvas 绘制/事件在 gui.rs；排版失败时 gui 回退旧渲染面。

use std::sync::Mutex;

pub const PAD_X: f32 = 36.0;
pub const PAD_Y: f32 = 28.0;
pub const TEXT_WIDTH: f32 = 728.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub highlight: bool,
    pub code: bool,
    pub link: bool,
    pub dim: bool,
    pub underline: bool,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub text: String,
    /// 本 run 首字在源码中的字节偏移；后续字按字节序对应
    /// （run 内文本与源码逐字相同，标记已剥在 run 外）。
    pub src_offset: usize,
    pub style: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Normal,
    Heading,
    Code,
    Fence,
    Table,
    TableSep,
    Image,
    Hr,
    Empty,
    Task(bool),
}

#[derive(Debug, Clone)]
pub struct DisplayLine {
    pub src_line: usize,
    pub src_start: usize,
    pub src_end: usize, // 不含换行
    pub size: f32,
    pub kind: LineKind,
    pub indent_x: f32,
    pub runs: Vec<Run>,
    pub image_path: Option<String>,
}

impl DisplayLine {
    pub fn display_text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
    /// 显示文本字节偏移 -> 源码字节偏移。
    pub fn src_offset_at(&self, disp_byte: usize) -> usize {
        let mut acc = 0usize;
        for run in &self.runs {
            if disp_byte < acc + run.text.len() {
                // 1.0.55 cosmic 字形偏移可能落在组合字/emoji
                // 簇中间，吸附到字符边界，后续按偏移切片不 panic。
                let mut d = (disp_byte - acc).min(run.text.len());
                while d > 0 && !run.text.is_char_boundary(d) { d -= 1; }
                return run.src_offset + d;
            }
            acc += run.text.len();
        }
        self.src_end
    }
    pub fn style_at(&self, disp_byte: usize) -> Style {
        let mut acc = 0usize;
        for run in &self.runs {
            if disp_byte < acc + run.text.len() {
                return run.style;
            }
            acc += run.text.len();
        }
        self.runs.last().map(|r| r.style).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    Bold,
    Italic,
    Strike,
    Highlight,
    Code,
    Underline,
    Fg([u8; 3]),
    Bg([u8; 3]),
}

/// 全文行内标记配对（1.0.37）：标记可跨行/跨段，如工具栏对
/// 跨行选区加高亮生成的 `==第一行\n第二行==`。此前画布逐行
/// 解析，跨行标记在行内不闭合被当字面显示、高亮只剩一部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineSpan {
    pub open: std::ops::Range<usize>,
    pub content: std::ops::Range<usize>,
    pub close: std::ops::Range<usize>,
    pub kind: SpanKind,
}

fn apply_kind(style: &mut Style, kind: SpanKind) {
    match kind {
        SpanKind::Bold => style.bold = true,
        SpanKind::Italic => style.italic = true,
        SpanKind::Strike => style.strike = true,
        SpanKind::Highlight => style.highlight = true,
        SpanKind::Code => style.code = true,
        SpanKind::Underline => style.underline = true,
        SpanKind::Fg(c) => style.fg = Some(c),
        SpanKind::Bg(c) => style.bg = Some(c),
    }
}

/// pos 处样式 = 基样式 ∪ 所有覆盖 pos 的全文标记区间。
fn union_span_style(
    style: Style,
    spans: Option<&[InlineSpan]>,
    pos: usize,
) -> Style {
    let mut st = style;
    if let Some(spans) = spans {
        for sp in spans {
            if sp.content.start <= pos && pos < sp.content.end {
                apply_kind(&mut st, sp.kind);
            }
        }
    }
    st
}

/// 代码围栏行/围栏内/分隔线行：不参与行内标记配对。
fn excluded_ranges(src: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut in_fence = false;
    for raw in src.split('\n') {
        let start = offset;
        let end = offset + raw.len();
        offset = end + 1;
        let t = raw.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            out.push((start, end));
            continue;
        }
        if in_fence {
            out.push((start, end));
            continue;
        }
        if ["---", "***", "___"].contains(&t.trim()) {
            out.push((start, end));
        }
    }
    out
}

fn toggle_span(
    pending: &mut [Option<(usize, usize)>; 5],
    spans: &mut Vec<InlineSpan>,
    kind: SpanKind,
    mark_start: usize,
    mark_len: usize,
) {
    let idx = match kind {
        SpanKind::Bold => 0,
        SpanKind::Italic => 1,
        SpanKind::Strike => 2,
        SpanKind::Highlight => 3,
        SpanKind::Code => 4,
        _ => return,
    };
    if let Some((open_start, content_start)) = pending[idx].take() {
        // 空内容（**** / ====）不算配对，两边都按字面。
        if mark_start > content_start {
            spans.push(InlineSpan {
                open: open_start..content_start,
                content: content_start..mark_start,
                close: mark_start..mark_start + mark_len,
                kind,
            });
        }
    } else {
        pending[idx] = Some((mark_start, mark_start + mark_len));
    }
}


/// 1.0.54 颜色/下划线标签解析：`<u>`、`</u>`、
/// `<span style="color:#RRGGBB">`、`background-color:`、
/// `</span>`。返回 (标签字节长, 开标签样式, 是否闭标签, 标签名)。
/// 颜色只认 #RGB/#RRGGBB，认不出按普通 HTML（不配对、不吞字）。
pub fn parse_style_tag(
    src: &str,
    at: usize,
) -> Option<(usize, Option<SpanKind>, bool, &'static str)> {
    let rest = src.get(at..)?;
    let end = rest.find('>')?;
    if rest[..end].contains('\n') {
        return None;
    }
    let tag = rest[..=end].trim();
    let lower = tag.to_ascii_lowercase();
    match lower.as_str() {
        "<u>" => return Some((end + 1, Some(SpanKind::Underline), false, "u")),
        "</u>" => return Some((end + 1, None, true, "u")),
        "</span>" => return Some((end + 1, None, true, "span")),
        _ => {}
    }
    if !lower.starts_with("<span") {
        return None;
    }
    // style 属性里找 color / background-color（后者优先判，
    // 否则 background-color 里的 color 子串会误判成字体色）。
    let hex_at = |from: usize| -> Option<[u8; 3]> {
        let tail = lower.get(from..)?;
        let hash = tail.find('#')?;
        let hex: String = tail.get(hash + 1..)?
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        match hex.len() {
            3 => {
                let v: Vec<u8> = hex
                    .chars()
                    .map(|c| u8::from_str_radix(&c.to_string().repeat(2), 16).ok())
                    .collect::<Option<Vec<_>>>()?;
                Some([v[0], v[1], v[2]])
            }
            6 => Some([
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ]),
            _ => None,
        }
    };
    if let Some(pos) = lower.find("background-color") {
        return hex_at(pos).map(|c| (end + 1, Some(SpanKind::Bg(c)), false, "span"));
    }
    if let Some(pos) = lower.find("color") {
        return hex_at(pos).map(|c| (end + 1, Some(SpanKind::Fg(c)), false, "span"));
    }
    None
}

/// 全文扫描行内标记并顺序配对（同种标记第 1-2、3-4… 个成对，
/// 可跨行/跨段/跨空行）。未闭合的标记不产生区间（按字面显示，
/// 且不影响其它种标记配对）；代码围栏内、行内代码内容、链接
/// 地址、HTML 标签/自动链接内的标记不参与配对；`* ` 列表标记
/// 与 snake_case 下划线不误判。行内代码只认同行闭合（跨行反
/// 引号按字面，避免一个 stray 反引号吞掉后文所有标记）。
pub fn inline_spans(src: &str) -> Vec<InlineSpan> {
    let bytes = src.as_bytes();
    let excluded = excluded_ranges(src);
    let mut spans: Vec<InlineSpan> = Vec::new();
    let mut pending: [Option<(usize, usize)>; 5] = [None; 5];
    // 1.0.54 <u>/<span> 嵌套栈：(标签名, 样式, 开起, 内容起)
    let mut tag_stack: Vec<(&'static str, SpanKind, usize, usize)> = Vec::new();
    let mut ex = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        while ex < excluded.len() && excluded[ex].1 <= i {
            ex += 1;
        }
        if ex < excluded.len() && i >= excluded[ex].0 && i < excluded[ex].1 {
            i = excluded[ex].1;
            continue;
        }
        let c = bytes[i];
        // 链接/图片地址 ](…) 内的标记不配对
        if c == b']' && src[i..].starts_with("](") {
            if let Some(p) = src[i + 2..].find(')') {
                i = i + 2 + p + 1;
                continue;
            }
        }
        // 1.0.54 下划线/颜色标签：开标签入栈、闭标签与栈中
        // 最近的同名开标签配对（可跨行/跨段、可嵌套 fg+bg）。
        if c == b'<' {
            if let Some((len, kind, is_close, name)) = parse_style_tag(src, i) {
                if is_close {
                    if let Some(pos) = tag_stack
                        .iter()
                        .rposition(|(n, _, _, _)| *n == name)
                    {
                        let (_, k, open_start, content_start) =
                            tag_stack.remove(pos);
                        if i > content_start {
                            spans.push(InlineSpan {
                                open: open_start..content_start,
                                content: content_start..i,
                                close: i..i + len,
                                kind: k,
                            });
                        }
                    }
                } else if let Some(k) = kind {
                    tag_stack.push((name, k, i, i + len));
                }
                i += len;
                continue;
            }
        }
        // HTML 标签 / 自动链接 <…> 内的标记不配对
        if c == b'<' {
            if let Some(p) = src[i..].find('>') {
                let inner = &src[i + 1..i + p];
                if !inner.contains('\n')
                    && (inner.contains("://")
                        || inner.starts_with(|ch: char| {
                            ch.is_ascii_alphabetic() || ch == '/'
                        }))
                {
                    i = i + p + 1;
                    continue;
                }
            }
        }
        // 行内代码（同行闭合）：内容原样，内部标记不配对
        if c == b'`' {
            let line_end = src[i..].find('\n').map(|p| i + p).unwrap_or(src.len());
            if let Some(p) = src[i + 1..line_end].find('`') {
                if p > 0 {
                    spans.push(InlineSpan {
                        open: i..i + 1,
                        content: i + 1..i + 1 + p,
                        close: i + 1 + p..i + 2 + p,
                        kind: SpanKind::Code,
                    });
                    i = i + 2 + p;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // 双标记 ** __ ~~ ==
        if matches!(c, b'*' | b'_' | b'~' | b'=')
            && bytes.get(i + 1) == Some(&c)
        {
            let kind = match c {
                b'*' | b'_' => SpanKind::Bold,
                b'~' => SpanKind::Strike,
                _ => SpanKind::Highlight,
            };
            // __ 开标记前是字母数字 = snake__case__，不配对
            let prev_alnum = src[..i]
                .chars()
                .next_back()
                .map(|ch| ch.is_alphanumeric())
                .unwrap_or(false);
            if !(c == b'_' && pending[0].is_none() && prev_alnum) {
                toggle_span(&mut pending, &mut spans, kind, i, 2);
            }
            i += 2;
            continue;
        }
        // 单标记斜体 *
        if c == b'*' {
            let line_start = src[..i].rfind('\n').map(|p| p + 1).unwrap_or(0);
            let is_list = src[line_start..i].trim().is_empty()
                && bytes.get(i + 1) == Some(&b' ');
            if !is_list {
                let prev_ws = src[..i]
                    .chars()
                    .next_back()
                    .map(|ch| ch.is_whitespace())
                    .unwrap_or(true);
                let next_ws = src[i + 1..]
                    .chars()
                    .next()
                    .map(|ch| ch.is_whitespace())
                    .unwrap_or(true);
                if pending[1].is_some() {
                    if !prev_ws {
                        toggle_span(
                            &mut pending,
                            &mut spans,
                            SpanKind::Italic,
                            i,
                            1,
                        );
                    }
                } else if !next_ws {
                    toggle_span(&mut pending, &mut spans, SpanKind::Italic, i, 1);
                }
            }
            i += 1;
            continue;
        }
        // 单标记斜体 _（词边界，snake_case 不误判）
        if c == b'_' {
            let prev = src[..i].chars().next_back();
            let next_ws = src[i + 1..]
                .chars()
                .next()
                .map(|ch| ch.is_whitespace())
                .unwrap_or(true);
            if pending[1].is_some() {
                if !prev.map(|ch| ch.is_whitespace()).unwrap_or(true) {
                    toggle_span(&mut pending, &mut spans, SpanKind::Italic, i, 1);
                }
            } else if !prev.map(|ch| ch.is_alphanumeric()).unwrap_or(false)
                && !next_ws
            {
                toggle_span(&mut pending, &mut spans, SpanKind::Italic, i, 1);
            }
            i += 1;
            continue;
        }
        i += src[i..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
    }
    spans.sort_by_key(|sp| sp.open.start);
    spans
}

/// 行内解析（带源码偏移与全文标记区间）：粗/斜/删除线/高亮/
/// 代码/链接/图片。跨行/跨段标记的开/闭标记在本段内隐藏、段
/// 内文字按区间样式渲染（中间整行也一样）；未配对标记按字面
/// 保留，永不吞字。base = 本段在源码中的字节起点。
fn parse_runs_ctx(
    src: &str,
    base: usize,
    style: Style,
    spans: Option<&[InlineSpan]>,
) -> Vec<Run> {
    let bytes = src.as_bytes();
    let mut runs: Vec<Run> = Vec::new();
    let mut buf_start = 0usize;
    let mut i = 0usize;
    let push_buf = |runs: &mut Vec<Run>, from: usize, to: usize| {
        if to > from {
            runs.push(Run {
                text: src[from..to].to_string(),
                src_offset: base + from,
                // 跨行标记区间覆盖本段文字时带上区间样式
                style: union_span_style(style, spans, base + from),
            });
        }
    };
    // 找双字符标记闭合（字节级，标记均为 ASCII 不会切坏 UTF-8）
    let find_pair = |from: usize, mark: u8| -> Option<usize> {
        let mut j = from;
        while j + 1 < bytes.len() {
            if bytes[j] == mark && bytes[j + 1] == mark {
                return Some(j);
            }
            j += 1;
        }
        None
    };
    while i < bytes.len() {
        let c = bytes[i];
        // 全文配对标记：开标记在本段则整段内容递归（闭标记在
        // 段外只隐藏开标记，后续文字靠区间样式）；闭标记在本
        // 段（开在段外）只隐藏；未配对标记按字面。
        if let Some(spans) = spans {
            if matches!(c, b'*' | b'_' | b'~' | b'=' | b'`' | b'<') {
                let gpos = base + i;
                if let Some(sp) = spans.iter().find(|sp| sp.open.start == gpos) {
                    push_buf(&mut runs, buf_start, i);
                    if sp.close.end <= base + src.len() {
                        let cs = sp.content.start - base;
                        let ce = sp.content.end - base;
                        if sp.kind == SpanKind::Code {
                            runs.push(Run {
                                text: src[cs..ce].into(),
                                src_offset: sp.content.start,
                                style: union_span_style(
                                    style,
                                    Some(spans),
                                    sp.content.start,
                                ),
                            });
                        } else {
                            let st = union_span_style(
                                style,
                                Some(spans),
                                sp.content.start,
                            );
                            runs.extend(parse_runs_ctx(
                                &src[cs..ce],
                                sp.content.start,
                                st,
                                Some(spans),
                            ));
                        }
                        i = sp.close.end - base;
                    } else {
                        i = sp.open.end - base;
                    }
                    buf_start = i;
                    continue;
                }
                if let Some(sp) = spans.iter().find(|sp| sp.close.start == gpos) {
                    push_buf(&mut runs, buf_start, i);
                    i = sp.close.end - base;
                    buf_start = i;
                    continue;
                }
                let is_token = matches!(c, b'`' | b'*' | b'_')
                    || bytes.get(i + 1) == Some(&c);
                if is_token {
                    i += 1;
                    continue;
                }
            }
        }
        let mut matched: Option<(usize, usize, Style)> = None; // (内容起, 内容止/标记后, 样式)
        if c == b'`' {
            if let Some(end) = src[i + 1..].find('`') {
                matched = Some((i + 1, i + 1 + end, Style { code: true, ..style }));
                if let Some((cs, ce, st)) = matched {
                    push_buf(&mut runs, buf_start, i);
                    runs.push(Run { text: src[cs..ce].into(), src_offset: base + cs, style: st });
                    i = ce + 1;
                    buf_start = i;
                    continue;
                }
            }
        }
        // 图片 ![alt](url) -> alt
        if c == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some(close) = src[i + 2..].find("](") {
                let alt_end = i + 2 + close;
                if let Some(paren) = src[alt_end + 2..].find(')') {
                    push_buf(&mut runs, buf_start, i);
                    runs.push(Run {
                        text: src[i + 2..alt_end].into(),
                        src_offset: base + i + 2,
                        style: Style { dim: true, ..union_span_style(style, spans, base + i + 2) },
                    });
                    i = alt_end + 2 + paren + 1;
                    buf_start = i;
                    continue;
                }
            }
        }
        // 链接 [text](url)
        if c == b'[' {
            if let Some(close) = src[i + 1..].find("](") {
                let text_end = i + 1 + close;
                if let Some(paren) = src[text_end + 2..].find(')') {
                    push_buf(&mut runs, buf_start, i);
                    let inner = parse_runs_ctx(
                        &src[i + 1..text_end],
                        base + i + 1,
                        Style { link: true, ..style },
                        spans,
                    );
                    runs.extend(inner);
                    i = text_end + 2 + paren + 1;
                    buf_start = i;
                    continue;
                }
            }
        }
        // 双标记 ** __ ~~ ==
        for (mark, apply) in [
            (b'*', 0u8), (b'_', 1), (b'~', 2), (b'=', 3),
        ] {
            if c == mark && bytes.get(i + 1) == Some(&mark) {
                if let Some(end) = find_pair(i + 2, mark) {
                    if end > i + 2 {
                        let mut st = style;
                        match apply {
                            0 | 1 => st.bold = true,
                            2 => st.strike = true,
                            _ => st.highlight = true,
                        }
                        push_buf(&mut runs, buf_start, i);
                        runs.extend(parse_runs_ctx(&src[i + 2..end], base + i + 2, st, spans));
                        i = end + 2;
                        buf_start = i;
                        matched = Some((0, 0, st));
                        break;
                    }
                }
            }
        }
        if matched.is_some() {
            continue;
        }
        // 单标记斜体 *…* / _…_（下划线词边界）
        if c == b'*'
            || (c == b'_' && (i == 0 || bytes[i - 1].is_ascii_whitespace()))
        {
            if let Some(end) = src[i + 1..].find(c as char) {
                if end > 0 {
                    push_buf(&mut runs, buf_start, i);
                    runs.extend(parse_runs_ctx(
                        &src[i + 1..i + 1 + end],
                        base + i + 1,
                        Style { italic: true, ..style },
                        spans,
                    ));
                    i = i + 1 + end + 1;
                    buf_start = i;
                    continue;
                }
            }
        }
        i += src[i..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
    }
    push_buf(&mut runs, buf_start, src.len());
    runs
}

fn prefix_run(text: &str, src_offset: usize, spans: &[InlineSpan]) -> Run {
    Run {
        text: text.to_string(),
        src_offset,
        style: Style {
            dim: true,
            ..union_span_style(Style::default(), Some(spans), src_offset)
        },
    }
}

/// 源码 -> 显示行（标记隐藏、样式保留、偏移可回溯）。
pub fn build_display_lines(src: &str) -> Vec<DisplayLine> {
    // 1.0.37 全文标记配对：跨行/跨段粗斜/删除线/高亮正确渲染
    let spans = inline_spans(src);
    let spans = Some(spans.as_slice());
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut in_fence = false;
    for (idx, raw) in src.split('\n').enumerate() {
        let src_start = offset;
        let src_end = offset + raw.len();
        offset = src_end + 1;
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        let indent_x = (indent.min(8) as f32) * 7.0;
        let t = raw.trim_start();
        let t_off = src_start + (raw.len() - t.len());
        let mut line = DisplayLine {
            src_line: idx,
            src_start,
            src_end,
            size: 14.5,
            kind: LineKind::Normal,
            indent_x,
            runs: Vec::new(),
            image_path: None,
        };
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            line.kind = LineKind::Fence;
            line.size = 12.0;
            line.runs = vec![Run {
                text: t.to_string(),
                src_offset: t_off,
                style: Style { code: true, dim: true, ..Default::default() },
            }];
            out.push(line);
            continue;
        }
        if in_fence {
            line.kind = LineKind::Code;
            line.size = 12.5;
            line.runs = vec![Run {
                text: raw.to_string(),
                src_offset: src_start,
                style: Style { code: true, ..Default::default() },
            }];
            out.push(line);
            continue;
        }
        if t.trim().is_empty() {
            line.kind = LineKind::Empty;
            out.push(line);
            continue;
        }
        if ["---", "***", "___"].contains(&t.trim()) {
            line.kind = LineKind::Hr;
            out.push(line);
            continue;
        }
        // 表格
        let tt = t.trim();
        if tt.starts_with('|') && tt.ends_with('|') && tt.len() > 1 {
            let cells: Vec<&str> = tt.trim_matches('|').split('|').collect();
            if cells.iter().all(|c| {
                let c = c.trim();
                !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
            }) {
                line.kind = LineKind::TableSep;
                out.push(line);
                continue;
            }
            line.kind = LineKind::Table;
            line.size = 13.0;
            // 逐单元格定位源码偏移
            let mut search_from = raw.find('|').unwrap_or(0) + 1;
            for (ci, cell) in cells.iter().enumerate() {
                if ci > 0 {
                    line.runs.push(prefix_run(" │ ", src_start + search_from, spans.unwrap()));
                }
                let cell_trim = cell.trim();
                let cell_pos = raw[search_from..]
                    .find(cell_trim)
                    .map(|p| search_from + p)
                    .unwrap_or(search_from);
                if !cell_trim.is_empty() {
                    line.runs.extend(parse_runs_ctx(
                        cell_trim,
                        src_start + cell_pos,
                        Style::default(),
                        spans,
                    ));
                }
                search_from = cell_pos + cell_trim.len();
                if let Some(p) = raw[search_from..].find('|') {
                    search_from += p + 1;
                }
            }
            out.push(line);
            continue;
        }
        // 标题
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            let body = t[hashes..].trim_start();
            line.kind = LineKind::Heading;
            line.size = [28.0, 22.0, 18.0, 16.0, 15.0, 14.0][hashes - 1];
            line.runs = parse_runs_ctx(
                body,
                src_end - body.len(),
                Style { bold: true, ..Default::default() },
                spans,
            );
            out.push(line);
            continue;
        }
        // 任务
        let task = ["- [ ] ", "- [x] ", "- [X] "]
            .iter()
            .find_map(|m| t.strip_prefix(m).map(|r| (m, r)));
        if let Some((mark, rest)) = task {
            let done = !mark.contains("[ ]");
            line.kind = LineKind::Task(done);
            line.runs.push(prefix_run(if done { "☑ " } else { "☐ " }, t_off, spans.unwrap()));
            line.runs.extend(parse_runs_ctx(rest, t_off + mark.len(), Style::default(), spans));
            out.push(line);
            continue;
        }
        // 图片独占行
        if tt.starts_with("![") {
            if let Some(open) = tt.find("](") {
                if let Some(close) = tt[open..].find(')') {
                    line.kind = LineKind::Image;
                    line.image_path = Some(tt[open + 2..open + close].to_string());
                    line.runs = parse_runs_ctx(tt, t_off, Style::default(), spans);
                    out.push(line);
                    continue;
                }
            }
        }
        // 引用 / 列表 / 段落
        if let Some(rest) = t.strip_prefix("> ") {
            line.runs.push(prefix_run("▎ ", t_off, spans.unwrap()));
            line.runs.extend(parse_runs_ctx(rest, t_off + 2, Style::default(), spans));
        } else if let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
        {
            line.runs.push(prefix_run("•  ", t_off, spans.unwrap()));
            line.runs.extend(parse_runs_ctx(rest, t_off + 2, Style::default(), spans));
        } else {
            let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
            let ordered = if digits > 0 {
                [". ", ") "]
                    .iter()
                    .find_map(|m| t[digits..].strip_prefix(m).map(|r| (digits + 2, r)))
            } else {
                None
            };
            if let Some((mark_len, rest)) = ordered {
                line.runs.push(prefix_run(&t[..mark_len], t_off, spans.unwrap()));
                line.runs.extend(parse_runs_ctx(rest, t_off + mark_len, Style::default(), spans));
            } else {
                line.runs = parse_runs_ctx(t, t_off, Style::default(), spans);
            }
        }
        out.push(line);
    }
    out
}

#[derive(Debug, Clone)]
pub struct Glyph {
    pub x: f32,
    pub w: f32,
    pub disp_start: usize,
    pub disp_end: usize,
    pub src_offset: usize,
    pub style: Style,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub y: f32,
    pub h: f32,
    pub size: f32,
    pub line: usize, // 显示行下标
    pub indent_x: f32,
    pub text_dy: f32, // 文字顶相对行顶（图片行文字在底部）
    pub glyphs: Vec<Glyph>,
    pub display: String,
}

#[derive(Debug, Clone)]
pub struct Layout {
    pub lines: Vec<DisplayLine>,
    pub rows: Vec<Row>,
    pub height: f32,
}

fn font_system() -> &'static Mutex<cosmic_text::FontSystem> {
    static FS: std::sync::OnceLock<Mutex<cosmic_text::FontSystem>> =
        std::sync::OnceLock::new();
    FS.get_or_init(|| Mutex::new(cosmic_text::FontSystem::new()))
}

/// 1.0.48 笔记正文字体栈（中英文都好看的系统字体，按序取第一个
/// 已安装的）：此前画布排版/绘制都用默认 sans，cosmic 在 macOS
/// 上回退到宋体类衬线，中文发虚、英文衬线，与界面字体不匹配
/// （用户截图）。苹方/雅黑/Noto 的拉丁字形与中文同族同风格。
pub const BODY_FONT_STACK: &[&str] = &[
    "PingFang SC",
    "Hiragino Sans GB",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "WenQuanYi Micro Hei",
    "DejaVu Sans",
];

/// 代码字体回退栈：用户选的未安装时按序回退，不落缺字字体。
pub const CODE_FONT_STACK: &[&str] = &[
    "Menlo",
    "Consolas",
    "Cascadia Code",
    "JetBrains Mono",
    "SF Mono",
    "Noto Sans Mono CJK SC",
    "DejaVu Sans Mono",
];

/// 在字体库里按候选序解析：用户选择（非空）优先，未安装则沿栈
/// 回退；全未装返回 None（调用方用通用族）。纯函数可测。
pub fn pick_font<'a>(
    installed: &dyn Fn(&str) -> bool,
    chosen: &'a str,
    stack: &'a [&'a str],
) -> Option<&'a str> {
    let chosen = chosen.trim();
    if !chosen.is_empty() && installed(chosen) {
        return Some(chosen);
    }
    stack.iter().copied().find(|f| installed(f))
}

/// 用画布自己的 FontSystem 解析正文/代码实际字体名（绘制层也要
/// 用同一名字，否则排版测宽与绘制字形不一致、选区错位）。
pub fn resolved_fonts(body: &str, code: &str) -> (Option<String>, Option<String>) {
    let fs = font_system().lock().unwrap_or_else(|e| e.into_inner());
    let installed = |name: &str| {
        fs.db()
            .faces()
            .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
    };
    (
        pick_font(&installed, body, BODY_FONT_STACK).map(str::to_string),
        pick_font(&installed, code, CODE_FONT_STACK).map(str::to_string),
    )
}

fn attrs_for<'a>(
    style: Style,
    body: Option<&'a str>,
    code: Option<&'a str>,
) -> cosmic_text::Attrs<'a> {
    let mut a = cosmic_text::Attrs::new();
    if style.bold {
        a = a.weight(cosmic_text::fontdb::Weight::BOLD);
    }
    // 1.0.38 排版不请求真斜体：中文无斜体字面，cosmic 回退缺字
    // 字体会给出黑块字形与错误字宽；斜体由画布逐字旋转合成，
    // 排版按正体测宽，命中/选区与显示一致。
    // 1.0.48 正文/代码都指定解析后的字体族（此前默认 sans/等宽，
    // 代码字体设置对画布是假设置）。
    a = match (style.code, code, body) {
        (true, Some(name), _) => a.family(cosmic_text::Family::Name(name)),
        (true, None, _) => a.family(cosmic_text::Family::Monospace),
        (false, _, Some(name)) => a.family(cosmic_text::Family::Name(name)),
        (false, _, None) => a.family(cosmic_text::Family::SansSerif),
    };
    a
}

/// 估宽兜底（cosmic 排版无字形时）：全角≈字号、半角≈0.55。
fn estimate_glyphs(line: &DisplayLine, width: f32) -> Vec<(f32, Vec<Glyph>)> {
    let display = line.display_text();
    let mut rows = Vec::new();
    let mut glyphs = Vec::new();
    let mut x = 0.0f32;
    for (byte, ch) in display.char_indices() {
        let w = if ch == ' ' {
            line.size * 0.3
        } else if (ch as u32) >= 0x1100 {
            line.size
        } else {
            line.size * 0.55
        };
        if x + w > width && x > 0.0 {
            rows.push((line.size * 1.65, std::mem::take(&mut glyphs)));
            x = 0.0;
        }
        glyphs.push(Glyph {
            x,
            w,
            disp_start: byte,
            disp_end: byte + ch.len_utf8(),
            src_offset: line.src_offset_at(byte),
            style: line.style_at(byte),
        });
        x += w;
    }
    rows.push((line.size * 1.65, glyphs));
    rows
}

/// 排版（自动字体栈）：cosmic-text 真测宽/折行；失败行走估宽兜底。
/// 1.0.49：仅测试用（正式路径走 layout_with_fonts），cfg(test)
/// 免 release 构建 dead_code warning。
#[cfg(test)]
pub fn layout(src: &str, width: f32) -> Layout {
    layout_with_fonts(src, width, "", "")
}

/// 排版（指定正文/代码字体，空 = 自动栈；未安装自动回退）。
pub fn layout_with_fonts(src: &str, width: f32, body_font: &str, code_font: &str) -> Layout {
    let lines = build_display_lines(src);
    let mut rows: Vec<Row> = Vec::new();
    let mut y = 0.0f32;
    let mut fs = font_system().lock().unwrap_or_else(|e| e.into_inner());
    // 1.0.48 解析实际字体（与绘制层 resolved_fonts 同口径）
    let (body_name, code_name) = {
        let installed = |name: &str| {
            fs.db()
                .faces()
                .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)))
        };
        (
            pick_font(&installed, body_font, BODY_FONT_STACK).map(str::to_string),
            pick_font(&installed, code_font, CODE_FONT_STACK).map(str::to_string),
        )
    };
    for (li, line) in lines.iter().enumerate() {
        let avail = (width - line.indent_x).max(80.0);
        let (row_h, text_dy) = match line.kind {
            LineKind::Empty => (14.0, 0.0),
            LineKind::Hr => (18.0, 0.0),
            LineKind::TableSep => (8.0, 0.0),
            LineKind::Image => (252.0, 224.0),
            LineKind::Fence => (20.0, 2.0),
            _ => (line.size * 1.65 + 6.0, 3.0),
        };
        if matches!(line.kind, LineKind::Empty | LineKind::Hr | LineKind::TableSep) {
            rows.push(Row {
                y,
                h: row_h,
                size: line.size,
                line: li,
                indent_x: line.indent_x,
                text_dy,
                glyphs: Vec::new(),
                display: String::new(),
            });
            y += row_h;
            continue;
        }
        let display = line.display_text();
        // cosmic 排版
        let mut shaped: Vec<(f32, Vec<Glyph>)> = Vec::new();
        if !display.is_empty() {
            let metrics = cosmic_text::Metrics::new(line.size, line.size * 1.65);
            let mut buf = cosmic_text::Buffer::new(&mut fs, metrics);
            buf.set_size(&mut fs, Some(avail), None);
            let spans: Vec<(&str, cosmic_text::Attrs)> = line
                .runs
                .iter()
                .map(|r| {
                    (
                        r.text.as_str(),
                        attrs_for(r.style, body_name.as_deref(), code_name.as_deref()),
                    )
                })
                .collect();
            buf.set_rich_text(
                &mut fs,
                spans,
                &attrs_for(Style::default(), body_name.as_deref(), code_name.as_deref()),
                cosmic_text::Shaping::Advanced,
                None,
            );
            buf.shape_until_scroll(&mut fs, false);
            for run in buf.layout_runs() {
                let glyphs = run
                    .glyphs
                    .iter()
                    .map(|g| Glyph {
                        x: g.x,
                        w: g.w,
                        disp_start: g.start,
                        disp_end: g.end,
                        src_offset: line.src_offset_at(g.start),
                        style: line.style_at(g.start),
                    })
                    .collect();
                shaped.push((run.line_height, glyphs));
            }
        }
        if shaped.is_empty() || shaped.iter().all(|(_, g)| g.is_empty()) {
            shaped = estimate_glyphs(line, avail);
        }
        let n = shaped.len();
        for (ri, (lh, glyphs)) in shaped.into_iter().enumerate() {
            let h = if line.kind == LineKind::Image {
                row_h
            } else if n == 1 {
                row_h.max(lh + 6.0)
            } else {
                lh + if ri + 1 == n { 6.0 } else { 0.0 }
            };
            rows.push(Row {
                y,
                h,
                size: line.size,
                line: li,
                indent_x: line.indent_x,
                text_dy,
                glyphs,
                display: display.clone(),
            });
            y += h;
        }
    }
    Layout { lines, rows, height: y + PAD_Y }
}

/// 命中测试：(x,y) 为文字区坐标（已扣 PAD）-> 源码字节偏移。
/// 字形中点判定前后半；行外钳到最近行首/尾。
pub fn hit_test(lay: &Layout, x: f32, y: f32) -> usize {
    if lay.rows.is_empty() {
        return 0;
    }
    let row = lay
        .rows
        .iter()
        .find(|r| y >= r.y && y < r.y + r.h)
        .unwrap_or_else(|| {
            if y < lay.rows[0].y {
                &lay.rows[0]
            } else {
                lay.rows.last().unwrap()
            }
        });
    let line = &lay.lines[row.line];
    if row.glyphs.is_empty() {
        return line.src_start;
    }
    let gx = x - row.indent_x;
    for g in &row.glyphs {
        if gx < g.x + g.w / 2.0 {
            return g.src_offset;
        }
        if gx < g.x + g.w {
            // 后半：落到本字形之后（源码中本字之后）
            let disp_after = g.disp_end;
            return line.src_offset_at(disp_after);
        }
    }
    // 行尾之后：本视觉行最后一个字形之后
    let last = row.glyphs.last().unwrap();
    line.src_offset_at(last.disp_end)
}

/// 源码偏移 -> 光标 (x, y, h)（文字区坐标）。
pub fn cursor_xy(lay: &Layout, offset: usize) -> (f32, f32, f32) {
    for row in &lay.rows {
        let line = &lay.lines[row.line];
        if offset < line.src_start || offset > line.src_end {
            continue;
        }
        for g in &row.glyphs {
            if g.src_offset >= offset {
                return (row.indent_x + g.x, row.y + row.text_dy, row.size * 1.3);
            }
        }
        if let Some(last) = row.glyphs.last() {
            // 本行末尾（或折行后段）：若偏移在本视觉行覆盖内
            let row_end_src = line.src_offset_at(last.disp_end);
            if offset <= row_end_src {
                return (
                    row.indent_x + last.x + last.w,
                    row.y + row.text_dy,
                    row.size * 1.3,
                );
            }
            continue;
        }
        return (row.indent_x, row.y + row.text_dy, row.size * 1.3);
    }
    lay.rows
        .last()
        .map(|r| (r.indent_x, r.y + r.text_dy, r.size * 1.3))
        .unwrap_or((0.0, 0.0, 18.0))
}

/// 选区高亮矩形（文字宽）：每视觉行一段 (x,y,w,h)。
pub fn selection_rects(lay: &Layout, lo: usize, hi: usize) -> Vec<(f32, f32, f32, f32)> {
    let mut out = Vec::new();
    if lo >= hi {
        return out;
    }
    for row in &lay.rows {
        let line = &lay.lines[row.line];
        if line.src_end < lo || line.src_start >= hi {
            continue;
        }
        let mut x0: Option<f32> = None;
        let mut x1 = 0.0f32;
        for g in &row.glyphs {
            let g_end = line.src_offset_at(g.disp_end);
            if g_end > lo && g.src_offset < hi {
                if x0.is_none() {
                    x0 = Some(row.indent_x + g.x);
                }
                x1 = row.indent_x + g.x + g.w;
            }
        }
        if let Some(x0) = x0 {
            out.push((x0, row.y + row.text_dy, (x1 - x0).max(2.0), row.size * 1.35));
        } else if row.glyphs.is_empty()
            && line.src_start >= lo
            && line.src_start < hi
        {
            // 空行在选区内：小块示意
            out.push((row.indent_x, row.y + 2.0, 8.0, row.h - 4.0));
        }
    }
    out
}

/// 词边界（双击选词）：同类字符（字母数字/汉字连排）一段。
pub fn word_bounds(src: &str, offset: usize) -> (usize, usize) {
    let offset = snap_boundary(src, offset);
    let class = |c: char| -> u8 {
        if c.is_alphanumeric() || (c as u32) >= 0x4e00 {
            1
        } else if c.is_whitespace() {
            0
        } else {
            2
        }
    };
    let mut lo = offset;
    while lo > 0 {
        let prev = src[..lo].chars().next_back().unwrap();
        let cur = src[lo..].chars().next();
        match cur {
            Some(c) if class(prev) == class(c) && class(c) != 0 => {
                lo -= prev.len_utf8();
            }
            _ => break,
        }
    }
    let mut hi = offset;
    while hi < src.len() {
        let c = src[hi..].chars().next().unwrap();
        if class(c) == 0 {
            break;
        }
        if hi > offset {
            let prev = src[..hi].chars().next_back().unwrap();
            if class(prev) != class(c) {
                break;
            }
        }
        hi += c.len_utf8();
    }
    if lo == hi && hi < src.len() {
        hi += src[hi..].chars().next().unwrap().len_utf8();
    }
    (lo, hi)
}

/// 行边界（三击选行，不含换行）。
pub fn line_bounds(src: &str, offset: usize) -> (usize, usize) {
    let offset = snap_boundary(src, offset);
    let lo = src[..offset].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let hi = src[offset..]
        .find('\n')
        .map(|p| offset + p)
        .unwrap_or(src.len());
    (lo, hi)
}

/// 插入/替换选区，返回 (新全文, 新光标)。
pub fn insert_text(
    src: &str,
    cursor: usize,
    anchor: Option<usize>,
    text: &str,
) -> (String, usize) {
    let (lo, hi) = sel_range_in(src, cursor, anchor);
    let mut out = String::with_capacity(src.len() + text.len());
    out.push_str(&src[..lo]);
    out.push_str(text);
    out.push_str(&src[hi..]);
    (out, lo + text.len())
}

pub fn sel_range(cursor: usize, anchor: Option<usize>, len: usize) -> (usize, usize) {
    let cursor = cursor.min(len);
    match anchor {
        Some(a) => {
            let a = a.min(len);
            (a.min(cursor), a.max(cursor))
        }
        None => (cursor, cursor),
    }
}

/// 偏移吸附到字符边界（向下）。1.0.55 崩溃根治：画布光标/
/// 选区偏移来自字形命中或旧文本残留，可能落在中文/emoji
/// 字符中间，直接按偏移切片即 panic（点字体颜色退出）。
pub fn snap_boundary(src: &str, offset: usize) -> usize {
    let mut o = offset.min(src.len());
    while o > 0 && !src.is_char_boundary(o) { o -= 1; }
    o
}

/// 同 snap_boundary，向上吸附（选区右端扩到整字）。
pub fn snap_boundary_up(src: &str, offset: usize) -> usize {
    let mut o = offset.min(src.len());
    while o < src.len() && !src.is_char_boundary(o) { o += 1; }
    o
}

/// 选区范围并吸附字符边界：左端向下、右端向上，整字入选。
pub fn sel_range_in(src: &str, cursor: usize, anchor: Option<usize>) -> (usize, usize) {
    let (lo, hi) = sel_range(cursor, anchor, src.len());
    if lo == hi {
        let o = snap_boundary(src, lo);
        (o, o)
    } else {
        (snap_boundary(src, lo), snap_boundary_up(src, hi))
    }
}

/// 退格：有选区删选区，否则删光标前一字。
pub fn delete_back(
    src: &str,
    cursor: usize,
    anchor: Option<usize>,
) -> Option<(String, usize)> {
    let (lo, hi) = sel_range_in(src, cursor, anchor);
    if lo < hi {
        return Some((format!("{}{}", &src[..lo], &src[hi..]), lo));
    }
    if lo == 0 {
        return None;
    }
    let prev = src[..lo].chars().next_back().unwrap();
    let start = lo - prev.len_utf8();
    Some((format!("{}{}", &src[..start], &src[lo..]), start))
}

pub fn delete_forward(
    src: &str,
    cursor: usize,
    anchor: Option<usize>,
) -> Option<(String, usize)> {
    let (lo, hi) = sel_range_in(src, cursor, anchor);
    if lo < hi {
        return Some((format!("{}{}", &src[..lo], &src[hi..]), lo));
    }
    if lo >= src.len() {
        return None;
    }
    let next = src[lo..].chars().next().unwrap();
    let end = lo + next.len_utf8();
    Some((format!("{}{}", &src[..lo], &src[end..]), lo))
}

/// 左右移动一字（选区时先塌到选区端，照编辑器惯例）。
pub fn move_horizontal(
    src: &str,
    cursor: usize,
    anchor: Option<usize>,
    dir: i32,
    extend: bool,
) -> (usize, Option<usize>) {
    let (lo, hi) = sel_range_in(src, cursor, anchor);
    if !extend && lo < hi {
        return (if dir < 0 { lo } else { hi }, None);
    }
    let cursor = snap_boundary(src, cursor);
    let next = if dir < 0 {
        if cursor == 0 {
            0
        } else {
            cursor - src[..cursor].chars().next_back().unwrap().len_utf8()
        }
    } else if cursor >= src.len() {
        src.len()
    } else {
        cursor + src[cursor..].chars().next().unwrap().len_utf8()
    };
    (next, if extend { Some(snap_boundary(src, anchor.unwrap_or(cursor))) } else { None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_lines_hide_markers_keep_offsets() {
        let src = "## 标题 **粗**\n- [x] 任务 *斜*\n正文 [文](https://x) `码`";
        let lines = build_display_lines(src);
        assert_eq!(lines[0].display_text(), "标题 粗");
        assert_eq!(lines[0].kind, LineKind::Heading);
        assert_eq!(lines[1].display_text(), "☑ 任务 斜");
        assert_eq!(lines[1].kind, LineKind::Task(true));
        assert_eq!(lines[2].display_text(), "正文 文 码");
        // 显示偏移回溯源码：粗字落在 ** 之间
        let disp = lines[0].display_text();
        let pos = disp.find('粗').unwrap();
        assert!(src[lines[0].src_offset_at(pos)..].starts_with('粗'));
        assert!(lines[0].style_at(pos).bold);
    }

    #[test]
    fn layout_hit_test_char_level() {
        let src = "ads 目标\n第二段文字在这里";
        let lay = layout(src, TEXT_WIDTH);
        assert!(lay.height > 40.0);
        // 点第一行最左 -> 0；点 ads 之后（x 足够大但未到行尾）落在中间
        assert_eq!(hit_test(&lay, 0.0, 5.0), 0);
        let mid = hit_test(&lay, 30.0, 5.0);
        assert!(mid > 0 && mid < src.find('\n').unwrap(), "mid={mid}");
        // 第二行
        let row2_y = lay.rows[1].y + 5.0;
        let off = hit_test(&lay, 0.0, row2_y);
        assert_eq!(off, src.find('第').unwrap());
        // 行尾之后钳到行尾
        let end = hit_test(&lay, 700.0, 5.0);
        assert_eq!(end, src.find('\n').unwrap());
    }

    #[test]
    fn selection_rects_text_width_only() {
        let src = "ads\n很长的一段文字用来验证选区宽度只包文字本身不刷满整行啊啊啊";
        let lay = layout(src, TEXT_WIDTH);
        let rects = selection_rects(&lay, 0, 3);
        assert_eq!(rects.len(), 1);
        assert!(rects[0].2 < 80.0, "ads 选区宽 {} 应远小于整行", rects[0].2);
        // 跨行选区每行一段
        let rects2 = selection_rects(&lay, 1, src.len());
        assert!(rects2.len() >= 2);
    }

    #[test]
    fn edit_ops_insert_delete_move() {
        let src = "你好 world";
        let (out, cur) = insert_text(src, 6, None, "，");
        assert_eq!(out, "你好， world");
        assert_eq!(cur, 9);
        let (out, cur) = insert_text(src, 6, Some(0), "Hi");
        assert_eq!(out, "Hi world");
        assert_eq!(cur, 2);
        assert_eq!(delete_back(src, 6, None).unwrap(), ("你 world".into(), 3));
        assert_eq!(delete_forward(src, 0, None).unwrap().0, "好 world");
        assert!(delete_back(src, 0, None).is_none());
        // 选区左右塌陷
        assert_eq!(move_horizontal(src, 6, Some(0), -1, false), (0, None));
        assert_eq!(move_horizontal(src, 6, Some(0), 1, false), (6, None));
        assert_eq!(move_horizontal(src, 6, None, 1, true), (7, Some(6)));
    }

    #[test]
    fn word_and_line_bounds() {
        let src = "hello 世界 test\n第二行";
        assert_eq!(word_bounds(src, 2), (0, 5));
        let (lo, hi) = word_bounds(src, src.find('世').unwrap());
        assert_eq!(&src[lo..hi], "世界");
        assert_eq!(line_bounds(src, 2), (0, src.find('\n').unwrap()));
    }

    #[test]
    fn table_image_fence_lines() {
        let src = "| **列** | 列2 |\n| --- | --- |\n| a | b |\n```rust\nlet x=1;\n```\n![图](assets/a.png)";
        let lines = build_display_lines(src);
        assert_eq!(lines[0].kind, LineKind::Table);
        assert_eq!(lines[0].display_text(), "列 │ 列2");
        assert_eq!(lines[1].kind, LineKind::TableSep);
        assert_eq!(lines[3].kind, LineKind::Fence);
        assert_eq!(lines[4].kind, LineKind::Code);
        assert_eq!(lines[6].kind, LineKind::Image);
        assert_eq!(lines[6].image_path.as_deref(), Some("assets/a.png"));
        let lay = layout(src, TEXT_WIDTH);
        assert!(lay.rows.iter().any(|r| r.h > 200.0), "图片行占高");
    }

    #[test]
    fn multiline_highlight_markers_hidden_all_lines_styled() {
        // 截图形态：工具栏对跨行选区加高亮，== 开在第一行、
        // 闭在第三行，中间整行也应黄底且标记不露。
        let src = "前==第一行\n第二行\n第三行==后";
        let lines = build_display_lines(src);
        let texts: Vec<String> = lines.iter().map(|l| l.display_text()).collect();
        assert_eq!(texts, ["前第一行", "第二行", "第三行后"]);
        let hl = |li: usize, ch: char| {
            let pos = lines[li].display_text().find(ch).unwrap();
            lines[li].style_at(pos).highlight
        };
        assert!(!hl(0, '前'));
        assert!(hl(0, '第'));
        assert!(hl(1, '二'));
        assert!(hl(2, '三'));
        assert!(!hl(2, '后'));
        // 跨段（空行）同样
        let lines = build_display_lines("==甲\n\n乙==");
        assert_eq!(lines[0].display_text(), "甲");
        assert_eq!(lines[2].display_text(), "乙");
        assert!(lines[0].style_at(0).highlight);
        assert!(lines[2].style_at(0).highlight);
        // 布局字形带高亮样式（绘制黄底的数据源）
        let lay = layout(src, TEXT_WIDTH);
        assert!(lay
            .rows
            .iter()
            .flat_map(|r| &r.glyphs)
            .any(|g| g.style.highlight));
    }

    #[test]
    fn multiline_bold_italic_strike_and_nesting() {
        let src = "**粗\n体** 与 *斜\n体* ~~删\n除~~";
        let lines = build_display_lines(src);
        let texts: Vec<String> = lines.iter().map(|l| l.display_text()).collect();
        assert_eq!(texts, ["粗", "体 与 斜", "体 删", "除"]);
        assert!(lines[0].style_at(0).bold);
        assert!(lines[1].style_at(0).bold);
        let pos = lines[2].display_text().find('删').unwrap();
        assert!(lines[2].style_at(pos).strike);
        assert!(lines[3].style_at(0).strike);
        // 高亮里套跨行粗体：两样式叠加
        let lines = build_display_lines("==外 **内\n续** 外== 后");
        assert_eq!(lines[0].display_text(), "外 内");
        assert_eq!(lines[1].display_text(), "续 外 后");
        let st = lines[1].style_at(0);
        assert!(st.bold && st.highlight);
        let pos = lines[1].display_text().find('后').unwrap();
        assert!(!lines[1].style_at(pos).highlight);
    }

    #[test]
    fn unpaired_markers_literal_and_fence_code_untouched() {
        // 未闭合标记按字面，且不影响其它标记配对
        let lines = build_display_lines("a == b\n**粗** c ** d");
        assert_eq!(lines[0].display_text(), "a == b");
        assert_eq!(lines[1].display_text(), "粗 c ** d");
        assert!(lines[1].style_at(0).bold);
        // 围栏内标记不配对，围栏后跨行高亮正常
        let lines = build_display_lines("```\n==代码==\n```\n==真\n亮==");
        assert_eq!(lines[1].display_text(), "==代码==");
        assert_eq!(lines[3].display_text(), "真");
        assert_eq!(lines[4].display_text(), "亮");
        assert!(lines[4].style_at(0).highlight);
        // 行内代码里的 == 不参与配对
        let lines = build_display_lines("`==` 与 ==亮\n续==");
        assert_eq!(lines[0].display_text(), "== 与 亮");
        assert!(lines[0].style_at(0).code);
        assert!(!lines[0].style_at(0).highlight);
        assert_eq!(lines[1].display_text(), "续");
        assert!(lines[1].style_at(0).highlight);
        // snake_case 与列表标记不误判斜体
        let lines = build_display_lines("- a_b_c 与 * 列表");
        assert_eq!(lines[0].display_text(), "•  a_b_c 与 * 列表");
    }

    #[test]
    fn multiline_span_through_list_and_heading() {
        let lines = build_display_lines("==甲\n- 乙\n## 丙==丁");
        assert_eq!(lines[1].display_text(), "•  乙");
        let pos = lines[1].display_text().find('乙').unwrap();
        assert!(lines[1].style_at(pos).highlight);
        assert_eq!(lines[2].display_text(), "丙丁");
        assert!(lines[2].style_at(0).highlight);
        assert!(lines[2].style_at(0).bold);
        let pos = lines[2].display_text().find('丁').unwrap();
        assert!(!lines[2].style_at(pos).highlight);
    }

    #[test]
    fn font_stack_pick_chosen_then_fallback() {
        // 1.0.48：用户选的已装优先；未装沿栈回退；全未装 None。
        let installed = |n: &str| matches!(n, "Microsoft YaHei" | "Consolas");
        assert_eq!(
            pick_font(&installed, "Microsoft YaHei", BODY_FONT_STACK),
            Some("Microsoft YaHei")
        );
        // 选了苹方但这台是 Windows（未装）→ 栈里第一个已装的雅黑
        assert_eq!(
            pick_font(&installed, "PingFang SC", BODY_FONT_STACK),
            Some("Microsoft YaHei")
        );
        // 空 = 自动栈
        assert_eq!(pick_font(&installed, "", BODY_FONT_STACK), Some("Microsoft YaHei"));
        assert_eq!(pick_font(&installed, "Menlo", CODE_FONT_STACK), Some("Consolas"));
        let none = |_: &str| false;
        assert_eq!(pick_font(&none, "", BODY_FONT_STACK), None);
        // 栈首必须是苹方（macOS 中英文同族），雅黑在栈内
        assert_eq!(BODY_FONT_STACK[0], "PingFang SC");
        assert!(BODY_FONT_STACK.contains(&"Microsoft YaHei"));
        assert!(BODY_FONT_STACK.contains(&"Noto Sans CJK SC"));
    }

    #[test]
    fn wrap_long_line_multiple_rows_hit() {
        let src = "长".repeat(200);
        let lay = layout(&src, TEXT_WIDTH);
        assert!(lay.rows.len() > 2, "长段应折多行: {}", lay.rows.len());
        // 第二视觉行开头偏移 > 第一行
        let y2 = lay.rows[1].y + 5.0;
        assert!(hit_test(&lay, 0.0, y2) > 0);
        let (cx, cy, _) = cursor_xy(&lay, src.len());
        assert!(cx >= 0.0 && cy > lay.rows[0].y);
    }

    #[test]
    fn underline_and_colors_render_nested_multiline() {
        // 1.0.54：<u> 下划线 + span 字体色/背景色嵌套，标记隐藏
        let src = "前<u>下划</u> <span style=\"color:#D83931\"><span style=\"background-color:#FFF3C4\">红字黄底</span></span>后";
        let lines = build_display_lines(src);
        assert_eq!(lines[0].display_text(), "前下划 红字黄底后");
        let d = lines[0].display_text();
        assert!(lines[0].style_at(d.find('下').unwrap()).underline);
        let st = lines[0].style_at(d.find('红').unwrap());
        assert_eq!(st.fg, Some([0xD8, 0x39, 0x31]));
        assert_eq!(st.bg, Some([0xFF, 0xF3, 0xC4]));
        assert_eq!(lines[0].style_at(d.find('后').unwrap()).fg, None);
        // 跨行颜色：中间行也带色，标签不露
        let lines = build_display_lines("<span style=\"color:#245BDB\">甲\n乙</span>丙");
        assert_eq!(lines[0].display_text(), "甲");
        assert_eq!(lines[1].display_text(), "乙丙");
        assert_eq!(lines[1].style_at(0).fg, Some([0x24, 0x5B, 0xDB]));
        assert_eq!(lines[1].style_at(3).fg, None);
        // 160~180 这类单 ~ 不误判下划线；未闭合 <u> 按字面
        let lines = build_display_lines("160~180°C <u>未闭合");
        assert_eq!(lines[0].display_text(), "160~180°C <u>未闭合");
        // 围栏内标签不配对
        let lines = build_display_lines("```\n<u>码</u>\n```");
        assert_eq!(lines[1].display_text(), "<u>码</u>");
    }

    #[test]
    fn color_wrap_every_selection_no_panic() {
        // 1.0.55 回归：点字体颜色崩溃。对含各种标记的笔记，
        // 每个字符选区套字体色/背景色后，排版/解析/高亮/清除
        // 全路径不得 panic（切片必须落在字符边界）。
        let docs = [
            "# 欢迎\n\n这是 **粗体** 和 ==高亮== 与 `代码`。\n- 列表 [链接](https://x.y)\n普通一行 160~180°C。",
            "前<u>下划</u> <span style=\"color:#D83931\">红</span>后\n第二段 *斜* ~~删~~。",
            "| 甲 | 乙 |\n|---|---|\n| 1 | 2 |\n> 引用文字\n- [ ] 任务文字",
            "```\ncode <u>x</u>\n```\n尾行 🎉 emoji 与 e\u{301} 组合字。",
        ];
        for doc in docs {
            let bounds: Vec<usize> = doc.char_indices().map(|(i, _)| i)
                .chain([doc.len()]).collect();
            for (ai, &lo) in bounds.iter().enumerate() {
                for &hi in bounds.iter().skip(ai + 1).step_by(7) {
                    for pre in ["<span style=\"color:#D83931\">",
                                "<span style=\"background-color:#FFF3C4\">", "<u>"] {
                        let post = if pre == "<u>" { "</u>" } else { "</span>" };
                        let out = format!("{}{}{}{}{}",
                            &doc[..lo], pre, &doc[lo..hi], post, &doc[hi..]);
                        let lay = layout(&out, TEXT_WIDTH);
                        for row in &lay.rows {
                            for g in &row.glyphs {
                                let _ = &row.display[g.disp_start..g.disp_end];
                            }
                        }
                        let _ = crate::notes::parse_inline(&out);
                        let _ = crate::notes::md_highlight_ranges_doc(&out);
                        let _ = crate::notes::clear_style(&out);
                        let _ = crate::notes::strip_color_tags(&out);
                        let _ = selection_rects(&lay, lo, hi + pre.len());
                        let _ = cursor_xy(&lay, hi + pre.len());
                        let _ = hit_test(&lay, 100.0, 40.0);
                    }
                }
            }
        }
    }
}
