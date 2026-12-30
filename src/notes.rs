//! 笔记（0.11.0）：本地 Markdown 笔记的存储与解析。
//!
//! 设计参考 WPS 云文档（左列表 + 全文编辑器 + 自动保存 +
//! 右侧大纲），代码全新自写。笔记就是 `~/.hapcd/notes/` 下的
//! `.md` 文件，一篇一个文件，标题取首个 `#` 一级标题、没有就取
//! 文件名（去扩展名）。用户可以直接拿别的编辑器改这些文件，
//! HapCD 点刷新重新读。
//!
//! 本模块只做纯逻辑（文件 CRUD、文件名清理去重、Markdown 块解析、
//! 大纲提取、自动保存防抖判定），不碰 GUI，全部可单测。

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// 笔记目录：数据目录下的 `notes/`。
pub fn notes_dir() -> PathBuf {
    crate::yt::data_dir().join("notes")
}

/// 按设置解析笔记目录：空 = 默认 ~/.hapcd/notes；支持 ~ 前缀。
pub fn notes_dir_from(setting: &str) -> PathBuf {
    let t = setting.trim();
    if t.is_empty() {
        return notes_dir();
    }
    if t == "~" {
        return crate::yt::home_dir();
    }
    if let Some(rest) = t.strip_prefix("~/") {
        return crate::yt::home_dir().join(rest);
    }
    PathBuf::from(t)
}

/// 一篇笔记的列表元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMeta {
    /// 文件名（含 `.md`），目录内唯一，是笔记的身份。
    pub file_name: String,
    /// 显示标题：首个一级标题，否则文件名去扩展名。
    pub title: String,
    /// 最后修改时间（排序用，读不到时为 UNIX_EPOCH）。
    pub modified: SystemTime,
}

/// 首次使用播种欢迎笔记：只在目录原本不存在时建目录 + 写
/// `欢迎.md`。目录已存在（哪怕被用户删空）绝不复活欢迎笔记。
/// 返回是否播种了。
pub fn ensure_seed(dir: &Path) -> std::io::Result<bool> {
    if dir.exists() {
        return Ok(false);
    }
    fs::create_dir_all(dir)?;
    let welcome = "\
# 欢迎

这是 HapCD 的笔记页。笔记就是本机 `~/.hapcd/notes/` 目录里的 Markdown 文件，一篇一个 `.md`，也可以用别的编辑器打开改，回来点刷新即可。

## 怎么用

- 左边列表选笔记，右边是整篇编辑器：左键拖选可跨段选字，⌘A/^A 全选，任意位置直接打字，Markdown 语法会高亮
- 停笔约一秒**自动保存**，页脚会显示保存状态
- 右上角按钮打开**大纲**，点标题跳到对应位置

## Markdown 小抄

- `#` 到 `######` 是标题，会进大纲
- `**粗体**`、`*斜体*`、`~~删除线~~`、`` `行内代码` ``
- 列表用 `-` 或 `1.` 开头，引用用 `>` 开头
- 链接写成 `[文字](https://example.com)`

```text
代码块用三个反引号围起来，
里面的 # 不算标题。
```
";
    save_note_atomic(&dir.join("欢迎.md"), welcome)?;
    Ok(true)
}

/// 列出目录里全部 `.md` 笔记，按修改时间倒序（新改的在前），
/// 同时间按文件名升序保稳定。目录不存在返回空表。
pub fn list_notes(dir: &Path) -> Vec<NoteMeta> {
    let mut notes = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return notes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.to_lowercase().ends_with(".md") || file_name.starts_with('.') {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let title = note_title(&path, file_name);
        notes.push(NoteMeta {
            file_name: file_name.to_string(),
            title,
            modified,
        });
    }
    notes.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    notes
}

/// 笔记显示标题：扫前 50 行找首个一级标题（跳过代码围栏），
/// 没有就用文件名去扩展名。
fn note_title(path: &Path, file_name: &str) -> String {
    if let Ok(file) = fs::File::open(path) {
        let mut in_fence = false;
        for line in BufReader::new(file).lines().take(50).map_while(Result::ok) {
            let t = line.trim_start();
            if t.starts_with("```") || t.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            if let Some(rest) = t.strip_prefix("# ") {
                let title = plain_inline(rest.trim().trim_end_matches('#').trim());
                if !title.is_empty() {
                    return title;
                }
            }
        }
    }
    file_name
        .strip_suffix(".md")
        .or_else(|| file_name.strip_suffix(".MD"))
        .unwrap_or(file_name)
        .to_string()
}

/// 读一篇笔记全文。
pub fn load_note(dir: &Path, file_name: &str) -> std::io::Result<String> {
    fs::read_to_string(dir.join(file_name))
}

/// 原子写：先写同目录临时文件并 fsync，再 rename 覆盖。
/// 断电/崩溃时旧文件要么完整保留、要么新文件完整落盘，
/// 不会出现写一半的笔记。临时名带进程号防多实例互踩，
/// 且以 `.` 开头，列表里不会冒出来。
pub fn save_note_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("note"),
        std::process::id()
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 把用户输入的标题清理成可做文件名的词干：去首尾空白与
/// `.md` 后缀、非法字符换 `_`（复用下载侧 sanitize_filename）、
/// 截断到 80 字符。清理后为空返回 None（调用方拒绝并提示）。
pub fn sanitize_note_stem(input: &str) -> Option<String> {
    let mut s = input.trim().to_string();
    for ext in [".md", ".MD", ".markdown"] {
        if let Some(stripped) = s.strip_suffix(ext) {
            s = stripped.trim().to_string();
            break;
        }
    }
    if s.is_empty() {
        return None;
    }
    let cleaned = crate::tasks::sanitize_filename(&s);
    let cleaned = cleaned.trim().trim_matches(|c| c == '.' || c == ' ');
    if cleaned.is_empty() || cleaned == "download.bin" {
        return None;
    }
    let truncated: String = cleaned.chars().take(80).collect();
    let truncated = truncated.trim_end().trim_end_matches('.');
    if truncated.is_empty() {
        None
    } else {
        Some(truncated.to_string())
    }
}

/// 在目录里给词干找一个不撞名的文件名：`词干.md` 被占就
/// `词干 2.md`、`词干 3.md`……`exclude` 是重命名时自己的
/// 旧文件名（改回原名不算撞）。
pub fn unique_file_name(dir: &Path, stem: &str, exclude: Option<&str>) -> String {
    let mut candidate = format!("{stem}.md");
    let mut n = 2;
    while candidate != exclude.unwrap_or("") && dir.join(&candidate).exists() {
        candidate = format!("{stem} {n}.md");
        n += 1;
    }
    candidate
}

/// 新建一篇空笔记（「未命名笔记」自动编号），返回文件名。
pub fn create_note(dir: &Path) -> std::io::Result<String> {
    fs::create_dir_all(dir)?;
    let file_name = unique_file_name(dir, "未命名笔记", None);
    save_note_atomic(&dir.join(&file_name), "")?;
    Ok(file_name)
}

/// 重命名：新标题清理 + 去重后 rename，返回新文件名。
/// 标题清理为空或 rename 失败返回 Err（文案给界面显示）。
pub fn rename_note(dir: &Path, old_file: &str, new_title: &str) -> Result<String, String> {
    let stem = sanitize_note_stem(new_title).ok_or("标题不能为空")?;
    let new_file = unique_file_name(dir, &stem, Some(old_file));
    if new_file == old_file {
        return Ok(new_file);
    }
    fs::rename(dir.join(old_file), dir.join(&new_file))
        .map_err(|e| format!("重命名失败：{e}"))?;
    Ok(new_file)
}

/// 删除一篇笔记文件。
pub fn delete_note(dir: &Path, file_name: &str) -> std::io::Result<()> {
    fs::remove_file(dir.join(file_name))
}

/// 自动保存防抖判定：脏了且距最后一次编辑已过 `delay` 才存。
/// 纯函数，Tick 里每 300ms 问一次（delay 取 800ms，实际落盘
/// 在停笔后 0.8–1.1 秒）。
pub fn autosave_due(last_edit: Option<Instant>, now: Instant, delay: Duration) -> bool {
    match last_edit {
        Some(t) => now.duration_since(t) >= delay,
        None => false,
    }
}

// ---- Markdown 解析（自写简版，只覆盖笔记常用语法） ----

/// 行内片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Strike(String),
    Highlight(String),
    Underline(String),
    Fg(String, [u8; 3]),
    Bg(String, [u8; 3]),
    Link { text: String, url: String },
}

/// 大纲一条：标题级别、纯文本、源码行号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineItem {
    pub level: u8,
    pub text: String,
    pub line: usize,
}

/// ATX 标题行判定：1–6 个 `#` + 空格。返回 (级别， 标题原文)。
fn atx_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    let rest = rest.strip_prefix(' ')?;
    Some((hashes as u8, rest.trim().trim_end_matches('#').trim()))
}

/// 提取大纲：全部 ATX 标题，跳过代码围栏内的 `#`。
pub fn outline(src: &str) -> Vec<OutlineItem> {
    let mut items = Vec::new();
    let mut in_fence = false;
    for (i, raw) in src.lines().enumerate() {
        let t = raw.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((level, text)) = atx_heading(t) {
            let text = plain_inline(text);
            if !text.is_empty() {
                items.push(OutlineItem {
                    level,
                    text,
                    line: i,
                });
            }
        }
    }
    items
}

/// 把行内标记剥成纯文本（大纲/标题显示用）。
pub fn plain_inline(src: &str) -> String {
    parse_inline(src)
        .into_iter()
        .map(|s| match s {
            Span::Text(t)
            | Span::Bold(t)
            | Span::Italic(t)
            | Span::Code(t)
            | Span::Strike(t)
            | Span::Highlight(t)
            | Span::Underline(t)
            | Span::Fg(t, _)
            | Span::Bg(t, _) => t,
            Span::Link { text, .. } => text,
        })
        .collect()
}

/// 行内解析：`**粗**`、`*斜*`/`_斜_`、`~~删~~`、`` `码` ``、
/// `[文](url)`。不嵌套（粗体里的斜体按纯文本），标记不闭合
/// 就按字面文本显示，永不吞字。
pub fn parse_inline(src: &str) -> Vec<Span> {
    let chars: Vec<char> = src.chars().collect();
    let mut spans: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    let flush = |buf: &mut String, spans: &mut Vec<Span>| {
        if !buf.is_empty() {
            spans.push(Span::Text(std::mem::take(buf)));
        }
    };
    // 在 chars[from..] 里找双字符标记 ** / ~~ 的闭合位置。
    let find_pair = |chars: &[char], from: usize, mark: char| -> Option<usize> {
        let mut j = from;
        while j + 1 < chars.len() {
            if chars[j] == mark && chars[j + 1] == mark {
                return Some(j);
            }
            j += 1;
        }
        None
    };
    while i < chars.len() {
        let c = chars[i];
        // 行内代码：内容原样，不再解析。
        if c == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&x| x == '`') {
                flush(&mut buf, &mut spans);
                spans.push(Span::Code(chars[i + 1..i + 1 + end].iter().collect()));
                i += end + 2;
                continue;
            }
        }
        // 粗体 **…**
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            if let Some(end) = find_pair(&chars, i + 2, '*') {
                if end > i + 2 {
                    flush(&mut buf, &mut spans);
                    spans.push(Span::Bold(chars[i + 2..end].iter().collect()));
                    i = end + 2;
                    continue;
                }
            }
        }
        // 删除线 ~~…~~
        if c == '~' && chars.get(i + 1) == Some(&'~') {
            if let Some(end) = find_pair(&chars, i + 2, '~') {
                if end > i + 2 {
                    flush(&mut buf, &mut spans);
                    spans.push(Span::Strike(chars[i + 2..end].iter().collect()));
                    i = end + 2;
                    continue;
                }
            }
        }
        // 高亮 ==…==（1.0.23）
        if c == '=' && chars.get(i + 1) == Some(&'=') {
            if let Some(end) = find_pair(&chars, i + 2, '=') {
                if end > i + 2 {
                    flush(&mut buf, &mut spans);
                    spans.push(Span::Highlight(chars[i + 2..end].iter().collect()));
                    i = end + 2;
                    continue;
                }
            }
        }
        // 斜体 *…* / _…_（下划线只在词边界，避免 snake_case 误伤）
        if c == '*' || (c == '_' && (i == 0 || chars[i - 1].is_whitespace())) {
            if let Some(end) = chars[i + 1..].iter().position(|&x| x == c) {
                if end > 0 {
                    flush(&mut buf, &mut spans);
                    spans.push(Span::Italic(chars[i + 1..i + 1 + end].iter().collect()));
                    i += end + 2;
                    continue;
                }
            }
        }
        // 1.0.54 下划线 <u>…</u> / 颜色 <span style="…">…</span>
        if c == '<' {
            let byte_pos: usize = chars[..i].iter().map(|ch| ch.len_utf8()).sum();
            if let Some((len, kind, is_close, name)) =
                crate::note_canvas::parse_style_tag(src, byte_pos)
            {
                if !is_close {
                    if let Some(kind) = kind {
                        let close_tag = if name == "u" { "</u>" } else { "</span>" };
                        if let Some(rel) = src[byte_pos + len..].find(close_tag) {
                            let inner = &src[byte_pos + len..byte_pos + len + rel];
                            if !inner.is_empty() {
                                flush(&mut buf, &mut spans);
                                spans.push(match kind {
                                    crate::note_canvas::SpanKind::Underline => {
                                        Span::Underline(inner.to_string())
                                    }
                                    crate::note_canvas::SpanKind::Fg(c) => {
                                        Span::Fg(inner.to_string(), c)
                                    }
                                    crate::note_canvas::SpanKind::Bg(c) => {
                                        Span::Bg(inner.to_string(), c)
                                    }
                                    _ => Span::Text(inner.to_string()),
                                });
                                let consumed = len + rel + close_tag.len();
                                i += src[byte_pos..byte_pos + consumed].chars().count();
                                continue;
                            }
                        }
                    }
                }
            }
        }
        // 链接 [文](url)
        if c == '[' {
            if let Some(close) = chars[i + 1..].iter().position(|&x| x == ']') {
                let after = i + 1 + close;
                if chars.get(after + 1) == Some(&'(') {
                    if let Some(paren) = chars[after + 2..].iter().position(|&x| x == ')') {
                        flush(&mut buf, &mut spans);
                        spans.push(Span::Link {
                            text: chars[i + 1..after].iter().collect(),
                            url: chars[after + 2..after + 2 + paren].iter().collect(),
                        });
                        i = after + 2 + paren + 1;
                        continue;
                    }
                }
            }
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut buf, &mut spans);
    if spans.is_empty() {
        spans.push(Span::Text(String::new()));
    }
    spans
}

/// 列表行判定：`- `/`* `/`+ ` 无序，`1. `/`1) ` 有序。
/// 返回 (有序， 序号， 缩进层级， 内容)。
fn list_item(raw: &str) -> Option<(bool, u32, u8, &str)> {
    let indent = raw.len() - raw.trim_start_matches(' ').len();
    let depth = ((indent / 2) as u8).min(4);
    let t = &raw[indent..];
    for mark in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(mark) {
            // `- [ ]` 任务列表：勾选框按字面留着，不吞。
            return Some((false, 0, depth, rest));
        }
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() && digits.len() <= 9 {
        let rest = &t[digits.len()..];
        for mark in [". ", ") "] {
            if let Some(content) = rest.strip_prefix(mark) {
                return Some((true, digits.parse().unwrap_or(1), depth, content));
            }
        }
    }
    None
}

/// 1.0.23 插入图片：复制到笔记目录 assets/（重名加序号），
/// 返回要插入的 Markdown（相对路径，笔记目录可整体搬走）。
pub fn import_image_asset(notes_dir: &Path, src: &Path) -> std::io::Result<String> {
    let assets = notes_dir.join("assets");
    fs::create_dir_all(&assets)?;
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let ext = src.extension().and_then(|s| s.to_str()).unwrap_or("png");
    let clean: String = stem.chars().map(|c| if c.is_alphanumeric() || c=='-' || c=='_' { c } else { '-' }).collect();
    let clean = if clean.trim_matches('-').is_empty() { "image".to_string() } else { clean };
    let mut name = format!("{clean}.{ext}");
    let mut n = 1;
    while assets.join(&name).exists() {
        n += 1;
        name = format!("{clean}-{n}.{ext}");
    }
    fs::copy(src, assets.join(&name))?;
    Ok(format!("\n![{clean}](assets/{name})\n"))
}

pub fn set_heading_line(src: &str, line: usize, level: u8) -> String {
    let mut lines: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    if lines.is_empty() { lines.push(String::new()); }
    let idx = line.min(lines.len() - 1);
    let body = lines[idx].trim_start_matches('#').trim_start().to_string();
    lines[idx] = if level == 0 { body } else { format!("{} {}", "#".repeat(level as usize), body) };
    lines.join("\n")
}
pub fn find_replace_all(src: &str, find: &str, repl: &str) -> (String, usize) {
    if find.is_empty() { return (src.to_string(), 0); }
    let n = src.matches(find).count();
    (src.replace(find, repl), n)
}
/// 1.0.28 全文编辑器 Markdown 高亮区间（单行、无状态）：
/// 返回 (字节区间, 类别)。类别：1 标题 2 粗体 3 斜体
/// 4 代码 5 链接 6 标记（弱色）。区间不重叠、按序。
pub fn md_highlight_ranges(line: &str) -> Vec<(std::ops::Range<usize>, u8)> {
    let mut out: Vec<(std::ops::Range<usize>, u8)> = Vec::new();
    let t = line.trim_start();
    let indent = line.len() - t.len();
    if t.starts_with("```") || t.starts_with("~~~") {
        return vec![(0..line.len(), 4)];
    }
    if let Some((level, _)) = atx_heading(t) {
        let _ = level;
        return vec![(0..line.len(), 1)];
    }
    // 行首标记：引用 / 列表 / 任务 / 分隔线
    if t.starts_with('>') {
        out.push((indent..indent + 1, 6));
    } else if let Some((_, _, _, content)) = list_item(line) {
        let mark_len = line.len() - content.len();
        out.push((0..mark_len, 6));
    } else {
        let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.len() >= 3 && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*') || compact.chars().all(|c| c == '_')) {
            return vec![(0..line.len(), 6)];
        }
    }
    // 表格行：| 弱色
    if t.starts_with('|') {
        for (i, c) in line.char_indices() {
            if c == '|' { out.push((i..i + 1, 6)); }
        }
    }
    // 行内：**粗** *斜* `码` ~~删~~ ==高亮== [文](url)
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        let pair = |mark: &str| -> Option<usize> {
            if rest.starts_with(mark) {
                rest[mark.len()..].find(mark).map(|e| i + mark.len() + e + mark.len())
            } else { None }
        };
        if let Some(end) = pair("**") { out.push((i..end, 2)); i = end; continue; }
        if let Some(end) = pair("`") { out.push((i..end, 4)); i = end; continue; }
        if let Some(end) = pair("~~") { out.push((i..end, 6)); i = end; continue; }
        if let Some(end) = pair("==") { out.push((i..end, 2)); i = end; continue; }
        if rest.starts_with('[') {
            if let Some(close) = rest.find("](") {
                if let Some(paren) = rest[close + 2..].find(')') {
                    let end = i + close + 2 + paren + 1;
                    out.push((i..end, 5)); i = end; continue;
                }
            }
        }
        if bytes[i] == b'*' {
            if let Some(e) = rest[1..].find('*') {
                if e > 0 { let end = i + 1 + e + 1; out.push((i..end, 3)); i = end; continue; }
            }
        }
        i += line[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
    }
    out.sort_by_key(|(r, _)| r.start);
    // 去重叠（保留先出现的大区间）
    let mut clean: Vec<(std::ops::Range<usize>, u8)> = Vec::new();
    for item in out {
        if clean.last().map(|(r, _)| item.0.start < r.end).unwrap_or(false) { continue; }
        clean.push(item);
    }
    clean
}

/// 1.0.37 全文语法高亮区间（逐行返回）：行内标记按全文配对，
/// 跨行/跨段的 ==高亮==、**粗** 等在每一行都着色（此前逐行
/// 无状态着色，跨行标记所在行与中间行都不上色/错配）。块级
/// 区间仍来自 md_highlight_ranges，合并去重叠（长区间优先，
/// 标题整行/链接不被内部标记区间切碎）。
pub fn md_highlight_ranges_doc(
    src: &str,
) -> Vec<Vec<(std::ops::Range<usize>, u8)>> {
    use crate::note_canvas::SpanKind;
    let spans = crate::note_canvas::inline_spans(src);
    let mut out = Vec::new();
    let mut offset = 0usize;
    for line in src.split('\n') {
        let line_start = offset;
        let line_end = offset + line.len();
        offset = line_end + 1;
        let mut ranges = md_highlight_ranges(line);
        for sp in &spans {
            let a = sp.open.start.max(line_start);
            let b = sp.close.end.min(line_end);
            if a < b {
                let kind = match sp.kind {
                    SpanKind::Bold | SpanKind::Highlight => 2,
                    SpanKind::Italic => 3,
                    SpanKind::Code => 4,
                    SpanKind::Strike => 6,
                    SpanKind::Underline => 3,
                    SpanKind::Fg(_) | SpanKind::Bg(_) => 2,
                };
                ranges.push((a - line_start..b - line_start, kind));
            }
        }
        ranges.sort_by(|x, y| {
            x.0.start
                .cmp(&y.0.start)
                .then((y.0.end - y.0.start).cmp(&(x.0.end - x.0.start)))
        });
        let mut clean: Vec<(std::ops::Range<usize>, u8)> = Vec::new();
        for item in ranges {
            if clean
                .last()
                .map(|(r, _)| item.0.start < r.end)
                .unwrap_or(false)
            {
                continue;
            }
            clean.push(item);
        }
        out.push(clean);
    }
    out
}


/// 1.0.54「恢复默认」：只剥颜色 span 标签（字体色/背景色），
/// 其它样式（粗斜/下划线/高亮）保留。未配对的 </span> 同样剥。
pub fn strip_color_tags(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if src.as_bytes()[i] == b'<' {
            if let Some((len, _, _, name)) =
                crate::note_canvas::parse_style_tag(src, i)
            {
                if name == "span" {
                    i += len;
                    continue;
                }
            }
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 1.0.36 WPS「清除样式」：剥掉选区内的行内标记（粗/斜/删除线/
/// 高亮/行内代码/链接/图片保留替代文字/HTML 标签）与行首块标记
/// （标题/引用/无序·有序·任务列表），只留纯文本。嵌套标记递归
/// 剥净；表格行保留 `|` 结构只清单元格内标记；代码围栏行原样
/// （清样式不动代码块本身）；不闭合的标记按字面保留、不吞字。
pub fn clear_style(src: &str) -> String {
    // 1.0.37 跨行标记（==第一行\n第二行== 等）先按全文配对
    // 剥掉开/闭标记，否则逐行清会把不闭合标记当字面留下。
    // 只剥跨行配对：同行标记仍走逐行逻辑（行内代码内容里
    // 的标记要原样保留）。
    let spans = crate::note_canvas::inline_spans(src);
    let mut marks: Vec<(usize, usize)> = spans
        .iter()
        .filter(|sp| src[sp.open.start..sp.close.end].contains('\n'))
        .flat_map(|sp| {
            [
                (sp.open.start, sp.open.end),
                (sp.close.start, sp.close.end),
            ]
        })
        .collect();
    marks.sort_unstable();
    let mut stripped = String::with_capacity(src.len());
    let mut last = 0usize;
    for (a, b) in marks {
        if a >= last {
            stripped.push_str(&src[last..a]);
            last = b;
        }
    }
    stripped.push_str(&src[last..]);
    let src = &stripped;
    let mut in_fence = false;
    src.split('\n')
        .map(|line| {
            let t = line.trim_start();
            if t.starts_with("```") || t.starts_with("~~~") {
                in_fence = !in_fence;
                return line.to_string();
            }
            if in_fence {
                return line.to_string();
            }
            clear_style_line(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn clear_style_line(line: &str) -> String {
    let indent_len = line.len() - line.trim_start_matches(' ').len();
    let (indent, mut rest) = line.split_at(indent_len.min(4));
    // 表格行：保留管道结构，逐单元格清行内标记；分隔行原样。
    let trimmed = rest.trim();
    if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() > 1 {
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').collect();
        if cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
        }) {
            return line.to_string();
        }
        let cleared: Vec<String> = cells
            .iter()
            .map(|c| format!(" {} ", clear_style_inline(c.trim())))
            .collect();
        return format!("{indent}|{}|", cleared.join("|"));
    }
    // 块标记可叠加（引用里套列表、标题等），循环剥到没有为止。
    loop {
        let t = rest.trim_start();
        if let Some(r) = t.strip_prefix('>') {
            rest = r.strip_prefix(' ').unwrap_or(r);
            continue;
        }
        if let Some((_, body)) = atx_heading(t) {
            rest = body;
            continue;
        }
        // 任务列表先于无序列表判（- [ ] / - [x]）。
        let task = ["- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "+ [ ] ", "+ [x] "]
            .iter()
            .find_map(|m| t.strip_prefix(m));
        if let Some(r) = task {
            rest = r;
            continue;
        }
        if let Some((_, _, _, content)) = list_item(t) {
            rest = content;
            continue;
        }
        rest = t;
        break;
    }
    format!("{indent}{}", clear_style_inline(rest))
}

/// 行内清样式：递归剥嵌套（粗体里套斜体等），未闭合标记保留字面。
fn clear_style_inline(src: &str) -> String {
    // 先处理 parse_inline 不认的：__粗__、***粗斜***、![图](url)、
    // <u>HTML</u>，再走 parse_inline 递归。
    let pre = strip_extra_inline(src);
    parse_inline(&pre)
        .into_iter()
        .map(|s| match s {
            Span::Text(t) => t,
            // 行内代码内容原样留（只去掉反引号，不再解析内部）。
            Span::Code(t) => t,
            Span::Bold(t)
            | Span::Italic(t)
            | Span::Strike(t)
            | Span::Highlight(t)
            | Span::Underline(t)
            | Span::Fg(t, _)
            | Span::Bg(t, _) => clear_style_inline(&t),
            Span::Link { text, .. } => clear_style_inline(&text),
        })
        .collect()
}

fn strip_extra_inline(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        // 图片 ![替代](url) → 替代文字
        if chars[i] == '!' && chars.get(i + 1) == Some(&'[') {
            if let Some(close) = chars[i + 2..].iter().position(|&x| x == ']') {
                let after = i + 2 + close;
                if chars.get(after + 1) == Some(&'(') {
                    if let Some(paren) = chars[after + 2..].iter().position(|&x| x == ')') {
                        out.extend(&chars[i + 2..after]);
                        i = after + 2 + paren + 1;
                        continue;
                    }
                }
            }
        }
        // ***粗斜*** / ___粗斜___
        let triple = ['*', '_'].iter().copied().find(|&mark| {
            chars[i] == mark
                && chars.get(i + 1) == Some(&mark)
                && chars.get(i + 2) == Some(&mark)
        });
        if let Some(mark) = triple {
            let mut j = i + 3;
            let mut found = None;
            while j + 2 < chars.len() {
                if chars[j] == mark && chars[j + 1] == mark && chars[j + 2] == mark {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                if end > i + 3 {
                    out.extend(&chars[i + 3..end]);
                    i = end + 3;
                    continue;
                }
            }
        }
        // __粗体__（parse_inline 只认 **）
        if chars[i] == '_' && chars.get(i + 1) == Some(&'_') {
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < chars.len() {
                if chars[j] == '_' && chars[j + 1] == '_' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                if end > i + 2 {
                    out.extend(&chars[i + 2..end]);
                    i = end + 2;
                    continue;
                }
            }
        }
        // HTML 标签 <u>…</u> 等：剥标签留内容（自闭合/注释同样剥）。
        if chars[i] == '<'
            && chars.get(i + 1).map(|c| c.is_ascii_alphabetic() || *c == '/' || *c == '!')
                .unwrap_or(false)
        {
            if let Some(end) = chars[i + 1..].iter().position(|&x| x == '>') {
                i += end + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hapcd-notes-test-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn seed_only_when_dir_missing() {
        let base = temp_dir("seed");
        let dir = base.join("notes");
        assert!(ensure_seed(&dir).unwrap());
        let notes = list_notes(&dir);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].file_name, "欢迎.md");
        assert_eq!(notes[0].title, "欢迎");
        // 删空后不复活
        delete_note(&dir, "欢迎.md").unwrap();
        assert!(!ensure_seed(&dir).unwrap());
        assert!(list_notes(&dir).is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn crud_create_rename_delete_dedup() {
        let dir = temp_dir("crud");
        let a = create_note(&dir).unwrap();
        let b = create_note(&dir).unwrap();
        assert_eq!(a, "未命名笔记.md");
        assert_eq!(b, "未命名笔记 2.md");
        save_note_atomic(&dir.join(&a), "# 服务器清单\n\n正文").unwrap();
        assert_eq!(load_note(&dir, &a).unwrap(), "# 服务器清单\n\n正文");
        // 标题取一级标题
        let notes = list_notes(&dir);
        assert!(notes.iter().any(|n| n.title == "服务器清单"));
        // 重命名撞名自动编号
        let renamed = rename_note(&dir, &b, "未命名笔记").unwrap();
        assert_eq!(renamed, "未命名笔记 2.md");
        let renamed = rename_note(&dir, &a, "a/b:c.md").unwrap();
        assert_eq!(renamed, "a_b_c.md");
        assert!(rename_note(&dir, &renamed, "   ").is_err());
        delete_note(&dir, &renamed).unwrap();
        assert!(!dir.join(&renamed).exists());
        // 原子写不留临时文件
        assert!(fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp-")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_stem_rules() {
        assert_eq!(sanitize_note_stem("  会议记录  ").as_deref(), Some("会议记录"));
        assert_eq!(sanitize_note_stem("x.md").as_deref(), Some("x"));
        assert_eq!(sanitize_note_stem("a/b").as_deref(), Some("a_b"));
        assert_eq!(sanitize_note_stem(""), None);
        assert_eq!(sanitize_note_stem("..."), None);
        assert_eq!(sanitize_note_stem("CON").as_deref(), Some("CON_"));
    }

    #[test]
    fn notes_dir_from_setting() {
        assert_eq!(notes_dir_from(""), notes_dir());
        assert_eq!(notes_dir_from("  "), notes_dir());
        assert_eq!(
            notes_dir_from("/tmp/my notes"),
            PathBuf::from("/tmp/my notes")
        );
        assert_eq!(
            notes_dir_from("~/Notes"),
            crate::yt::home_dir().join("Notes")
        );
    }

    #[test]
    fn autosave_debounce() {
        let t0 = Instant::now();
        let delay = Duration::from_millis(800);
        assert!(!autosave_due(None, t0, delay));
        assert!(!autosave_due(Some(t0), t0 + Duration::from_millis(500), delay));
        assert!(autosave_due(Some(t0), t0 + Duration::from_millis(800), delay));
        assert!(autosave_due(Some(t0), t0 + Duration::from_secs(5), delay));
    }


    #[test]
    fn outline_skips_fences_and_strips_markup() {
        let src = "# 一级 **粗**\n\n```\n# 不是标题\n```\n\n## 二级\n### 三级 ###\n#没有空格不是标题\n####### 七个井号不是\n";
        let items = outline(src);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], OutlineItem { level: 1, text: "一级 粗".into(), line: 0 });
        assert_eq!(items[1].level, 2);
        assert_eq!(items[2], OutlineItem { level: 3, text: "三级".into(), line: 7 });
        assert!(outline("没有标题\n\n正文").is_empty());
    }

    #[test]
    fn parse_inline_marks() {
        let spans = parse_inline("a **粗** *斜* `码` ~~删~~ [文](https://x.y) 未闭合 **");
        assert_eq!(spans[0], Span::Text("a ".into()));
        assert_eq!(spans[1], Span::Bold("粗".into()));
        assert_eq!(spans[3], Span::Italic("斜".into()));
        assert_eq!(spans[5], Span::Code("码".into()));
        assert_eq!(spans[7], Span::Strike("删".into()));
        assert_eq!(
            spans[9],
            Span::Link { text: "文".into(), url: "https://x.y".into() }
        );
        // 未闭合标记按字面保留，不吞字
        assert_eq!(plain_inline("未闭合 **"), "未闭合 **");
        // snake_case 不误伤
        assert_eq!(parse_inline("a_b_c"), vec![Span::Text("a_b_c".into())]);
    }

    #[test]
    fn edit_helpers() {
        assert_eq!(set_heading_line("标题
正文", 0, 2), "## 标题
正文");
        assert_eq!(set_heading_line("## 标题", 0, 0), "标题");
        assert_eq!(find_replace_all("a a b", "a", "x"), ("x x b".into(), 2));
    }
    #[test]
    fn md_highlight_ranges_kinds() {
        assert_eq!(md_highlight_ranges("# 标题"), vec![(0..8, 1)]);
        assert_eq!(md_highlight_ranges("```rust"), vec![(0..7, 4)]);
        let r = md_highlight_ranges("a **粗** `码` [文](https://x) *斜*");
        assert!(r.iter().any(|(_, k)| *k == 2));
        assert!(r.iter().any(|(_, k)| *k == 4));
        assert!(r.iter().any(|(_, k)| *k == 5));
        assert!(r.iter().any(|(_, k)| *k == 3));
        // 区间不重叠且在行内
        for w in r.windows(2) { assert!(w[0].0.end <= w[1].0.start); }
        assert!(md_highlight_ranges("- [ ] 任务")[0].1 == 6);
        assert!(md_highlight_ranges("| a | b |").iter().all(|(_, k)| *k == 6));
        assert!(md_highlight_ranges("普通正文").is_empty());
    }

    #[test]
    fn image_asset_import() {
        let dir = temp_dir("img");
        let src = dir.join("my pic.png");
        fs::write(&src, b"png").unwrap();
        let md = import_image_asset(&dir, &src).unwrap();
        assert_eq!(md, "\n![my-pic](assets/my-pic.png)\n");
        assert!(dir.join("assets/my-pic.png").exists());
        let md2 = import_image_asset(&dir, &src).unwrap();
        assert!(md2.contains("my-pic-2.png"));
    }

    #[test]
    fn clear_style_strips_all_markers() {
        // 行内全套 + 嵌套
        assert_eq!(
            clear_style("**粗** *斜* ~~删~~ ==亮== `码` [文](https://x) __粗2__ ***粗斜***"),
            "粗 斜 删 亮 码 文 粗2 粗斜"
        );
        assert_eq!(clear_style("**外 *内* 外**"), "外 内 外");
        assert_eq!(clear_style("![图注](assets/a.png) <u>下划</u>"), "图注 下划");
        // 块标记：标题/引用/列表/任务/有序，可叠加
        assert_eq!(clear_style("## 标题 **粗**"), "标题 粗");
        assert_eq!(clear_style("> 引用 *斜*"), "引用 斜");
        assert_eq!(clear_style("> - 引用里列表"), "引用里列表");
        assert_eq!(clear_style("- [x] 任务 **粗**"), "任务 粗");
        assert_eq!(clear_style("3. 有序 [文](u)"), "有序 文");
        assert_eq!(clear_style("  - 缩进列表"), "  缩进列表");
        // 多行选区逐行清，空行保留
        assert_eq!(clear_style("# 一\n\n- 二\n正文"), "一\n\n二\n正文");
        // 表格保留结构、分隔行原样；围栏内不动
        assert_eq!(
            clear_style("| **列** | 列2 |\n| --- | --- |\n| *a* | b |"),
            "| 列 | 列2 |\n| --- | --- |\n| a | b |"
        );
        assert_eq!(clear_style("```\n**代码**\n```"), "```\n**代码**\n```");
        // 未闭合/普通文本不吞字，snake_case 不误伤
        assert_eq!(clear_style("**未闭合 与 a_b_c"), "**未闭合 与 a_b_c");
        assert_eq!(clear_style("普通正文"), "普通正文");
        // 1.0.37 跨行标记整段清除（开/闭在不同行）
        assert_eq!(
            clear_style("==甲\n乙== **粗\n体** *斜\n体*"),
            "甲\n乙 粗\n体 斜\n体"
        );
        assert_eq!(clear_style("前==甲\n\n乙==后"), "前甲\n\n乙后");
        // 行内代码内容里的标记原样保留
        assert_eq!(clear_style("`**粗**` 与 ==亮\n续=="), "**粗** 与 亮\n续");
        // 1.0.54 下划线/颜色：清除样式剥净，恢复默认只剥颜色
        assert_eq!(
            clear_style("<u>下</u> <span style=\"color:#D83931\">红</span>"),
            "下 红"
        );
        assert_eq!(
            clear_style("<span style=\"background-color:#FFF3C4\">甲\n乙</span>"),
            "甲\n乙"
        );
        assert_eq!(
            strip_color_tags("<u>下</u><span style=\"color:#D83931\">红</span>"),
            "<u>下</u>红"
        );
        assert_eq!(plain_inline("<u>下</u>"), "下");
    }

    #[test]
    fn md_highlight_ranges_doc_multiline_spans() {
        let src = "前==第一行\n第二行\n第三行==后\n普通";
        let doc = md_highlight_ranges_doc(src);
        assert_eq!(doc.len(), 4);
        // 开标记行：==第一行 着色（kind 2）
        assert!(doc[0].iter().any(|(r, k)| *k == 2 && r.end == "前==第一行".len()));
        // 中间整行着色
        assert_eq!(doc[1], vec![(0.."第二行".len(), 2)]);
        // 闭标记行：第三行== 着色，后 不着色
        assert!(doc[2].iter().any(|(r, k)| *k == 2 && r.start == 0));
        assert!(doc[3].is_empty());
        // 区间不重叠
        for line in &doc {
            for w in line.windows(2) {
                assert!(w[0].0.end <= w[1].0.start);
            }
        }
    }

    #[test]
    fn wps_word_stats_task_replace() {
        assert_eq!(word_stats("你好 world"), (3, 7, 8));
        assert_eq!(toggle_task_line("- [ ] a\n- [x] b", 0), "- [x] a\n- [x] b");
        assert_eq!(replace_next("aa aa", "aa", "b"), ("b aa".to_string(), true));
    }
}
/// 1.0.30 WPS 字数弹窗三数：字数（汉字+英文词）、字符数
/// （不计空格）、字符数（计空格）。
pub fn word_stats(src: &str) -> (usize, usize, usize) {
    let han = src.chars().filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c)).count();
    let words = src.split(|c: char| !c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c))
        .filter(|w| !w.is_empty()).count();
    (han + words,
     src.chars().filter(|c| !c.is_whitespace()).count(),
     src.chars().count())
}

/// 1.0.30 渲染面任务勾选：翻转第 line 行的 [ ]/[x]。
pub fn toggle_task_line(src: &str, line: usize) -> String {
    let mut lines: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    if let Some(l) = lines.get_mut(line) {
        if l.contains("- [ ]") { *l = l.replacen("- [ ]", "- [x]", 1); }
        else if l.contains("- [x]") { *l = l.replacen("- [x]", "- [ ]", 1); }
        else if l.contains("- [X]") { *l = l.replacen("- [X]", "- [ ]", 1); }
    }
    lines.join("\n")
}

/// 1.0.30 查找替换「替换下一个」：替换第一处。
pub fn replace_next(src: &str, find: &str, repl: &str) -> (String, bool) {
    if find.is_empty() { return (src.to_string(), false); }
    match src.find(find) {
        Some(i) => (format!("{}{}{}", &src[..i], repl, &src[i + find.len()..]), true),
        None => (src.to_string(), false),
    }
}
