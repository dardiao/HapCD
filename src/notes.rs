//! 笔记（0.11.0）：本地 Markdown 笔记的存储与解析。
//!
//! 设计参考云文档（左列表 + 合并即时编辑 + 自动保存 +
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

- 左边列表选笔记，正文即时渲染，点任意一块就在原地改它的 Markdown，点别处或按完成即重新渲染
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
    Link { text: String, url: String },
}

/// 一块渲染单元。`line` 是源码行号（0 起），大纲点击定位用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        spans: Vec<Span>,
        line: usize,
    },
    Paragraph {
        spans: Vec<Span>,
        line: usize,
    },
    Code {
        text: String,
        line: usize,
    },
    ListItem {
        ordered: bool,
        /// 有序列表的序号（无序为 0）。
        index: u32,
        /// 缩进层级（每 2 空格一级，上限 4）。
        depth: u8,
        spans: Vec<Span>,
        line: usize,
    },
    Quote {
        spans: Vec<Span>,
        line: usize,
    },
    Task {
        checked: bool,
        depth: u8,
        spans: Vec<Span>,
        line: usize,
    },
    Table {
        header: Vec<Vec<Span>>,
        aligns: Vec<u8>, // 0 左 1 中 2 右
        rows: Vec<Vec<Vec<Span>>>,
        line: usize,
    },
    Rule {
        line: usize,
    },
    /// 1.0.23 独占一行的图片 ![alt](path)，预览真渲染。
    Image {
        alt: String,
        path: String,
        line: usize,
    },
}

impl Block {
    pub fn line(&self) -> usize {
        match self {
            Block::Heading { line, .. }
            | Block::Paragraph { line, .. }
            | Block::Code { line, .. }
            | Block::ListItem { line, .. }
            | Block::Quote { line, .. }
            | Block::Task { line, .. }
            | Block::Table { line, .. }
            | Block::Image { line, .. }
            | Block::Rule { line } => *line,
        }
    }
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
            | Span::Highlight(t) => t,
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

/// 全文块解析：标题/段落/代码围栏/列表/引用/分隔线。
/// 连续普通行并成一段（行间空格连接）；空行分段。
pub fn parse_markdown(src: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let t = raw.trim_start();
        // 代码围栏
        if t.starts_with("```") || t.starts_with("~~~") {
            let fence = &t[..3];
            let start = i;
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with(fence) {
                body.push(lines[i]);
                i += 1;
            }
            i += 1; // 跳过闭合围栏（没闭合则越过文末，无害）
            blocks.push(Block::Code {
                text: body.join("\n"),
                line: start,
            });
            continue;
        }
        if t.trim().is_empty() {
            i += 1;
            continue;
        }
        // 图片独占一行 ![alt](path)（1.0.23）
        if let Some((alt, path)) = parse_image_line(t.trim()) {
            blocks.push(Block::Image { alt, path, line: i });
            i += 1;
            continue;
        }
        // 图片独占一行 ![alt](path)（1.0.23）
        if let Some((alt, path)) = parse_image_line(t.trim()) {
            blocks.push(Block::Image { alt, path, line: i });
            i += 1;
            continue;
        }
        if let Some((level, text)) = atx_heading(t) {
            blocks.push(Block::Heading {
                level,
                spans: parse_inline(text),
                line: i,
            });
            i += 1;
            continue;
        }
        // 分隔线 --- / *** / ___
        let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.len() >= 3
            && (compact.chars().all(|c| c == '-')
                || compact.chars().all(|c| c == '*')
                || compact.chars().all(|c| c == '_'))
        {
            blocks.push(Block::Rule { line: i });
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix('>') {
            blocks.push(Block::Quote {
                spans: parse_inline(rest.trim_start()),
                line: i,
            });
            i += 1;
            continue;
        }
        // 表格：| a | b | 下一行 |---|---| 
        if t.starts_with('|') && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            let header = split_row(t).iter().map(|c| parse_inline(c)).collect();
            let aligns = split_row(lines[i + 1].trim())
                .iter()
                .map(|c| {
                    let c = c.trim();
                    if c.starts_with(':') && c.ends_with(':') { 1 } else if c.ends_with(':') { 2 } else { 0 }
                })
                .collect();
            let start = i;
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                rows.push(split_row(lines[i].trim()).iter().map(|c| parse_inline(c)).collect());
                i += 1;
            }
            blocks.push(Block::Table { header, aligns, rows, line: start });
            continue;
        }
        if let Some((ordered, index, depth, content)) = list_item(raw) {
            if !ordered {
                if let Some(rest) = content.strip_prefix("[ ] ").or_else(|| content.strip_prefix("[x] ")).or_else(|| content.strip_prefix("[X] ")) {
                    blocks.push(Block::Task {
                        checked: !content.starts_with("[ ]"),
                        depth,
                        spans: parse_inline(rest),
                        line: i,
                    });
                    i += 1;
                    continue;
                }
            }
            blocks.push(Block::ListItem {
                ordered,
                index,
                depth,
                spans: parse_inline(content),
                line: i,
            });
            i += 1;
            continue;
        }
        // 段落：并到空行或其它块起始为止。
        let start = i;
        let mut parts: Vec<&str> = vec![t.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim_start();
            if nt.trim().is_empty()
                || nt.starts_with("```")
                || nt.starts_with("~~~")
                || nt.starts_with('>')
                || atx_heading(nt).is_some()
                || list_item(next).is_some()
                || nt.starts_with('|')
            {
                break;
            }
            parts.push(nt.trim_end());
            i += 1;
        }
        blocks.push(Block::Paragraph {
            spans: parse_inline(&parts.join(" ")),
            line: start,
        });
    }
    blocks
}


/// 图片行判定：整行就是 ![alt](path)。
pub fn parse_image_line(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = &rest[..close];
    let tail = &rest[close + 2..];
    let path = tail.strip_suffix(')')?;
    if path.is_empty() || path.contains(char::is_whitespace) { return None; }
    Some((alt.to_string(), path.to_string()))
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

fn split_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_matches('|');
    t.split('|').map(|c| c.trim().to_string()).collect()
}
fn is_table_sep(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// 1.0.21 编辑变换（纯函数，工具栏/勾选/表格共用）。
pub fn toggle_task(src: &str, line: usize) -> String {
    let mut lines: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    if let Some(l) = lines.get_mut(line) {
        if l.contains("- [ ] ") { *l = l.replacen("- [ ] ", "- [x] ", 1); }
        else if l.contains("- [x] ") { *l = l.replacen("- [x] ", "- [ ] ", 1); }
        else if l.contains("- [X] ") { *l = l.replacen("- [X] ", "- [ ] ", 1); }
    }
    let mut out = lines.join("\n");
    if src.ends_with('\n') { out.push('\n'); }
    out
}
pub fn word_count(src: &str) -> (usize, usize) {
    let chars = src.chars().filter(|c| !c.is_whitespace()).count();
    let words = src.split_whitespace().count();
    (chars, words)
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
fn table_lines(src: &str, start: usize) -> Vec<String> {
    src.lines().skip(start).take_while(|l| l.trim_start().starts_with('|')).map(|l| l.to_string()).collect()
}
fn rebuild_table(src: &str, start: usize, rows: Vec<Vec<String>>, aligns: &[u8]) -> String {
    let old = table_lines(src, start).len();
    let mut out: Vec<String> = src.lines().take(start).map(|l| l.to_string()).collect();
    for (ri, row) in rows.iter().enumerate() {
        out.push(format!("| {} |", row.join(" | ")));
        if ri == 0 {
            let sep: Vec<String> = (0..row.len()).map(|c| match aligns.get(c) { Some(1) => ":---:".into(), Some(2) => "---:".into(), _ => "---".into() }).collect();
            out.push(format!("| {} |", sep.join(" | ")));
        }
    }
    out.extend(src.lines().skip(start + old).map(|l| l.to_string()));
    out.join("\n")
}
fn parse_table_raw(src: &str, start: usize) -> (Vec<Vec<String>>, Vec<u8>) {
    let ls = table_lines(src, start);
    if ls.len() < 2 { return (vec![], vec![]); }
    let aligns = split_row(&ls[1]).iter().map(|c| { let c=c.trim(); if c.starts_with(':')&&c.ends_with(':'){1}else if c.ends_with(':'){2}else{0} }).collect();
    let mut rows = vec![split_row(&ls[0])];
    rows.extend(ls[2..].iter().map(|l| split_row(l)));
    (rows, aligns)
}
/// row 0=表头，1..=数据行。
pub fn table_set_cell(src: &str, start: usize, row: usize, col: usize, val: &str) -> String {
    let (mut rows, aligns) = parse_table_raw(src, start);
    if let Some(r) = rows.get_mut(row) {
        if col < r.len() { r[col] = val.replace('|', "\\|"); }
    }
    rebuild_table(src, start, rows, &aligns)
}
pub fn table_add_col(src: &str, start: usize) -> String {
    let (mut rows, mut aligns) = parse_table_raw(src, start);
    for (i, r) in rows.iter_mut().enumerate() { r.push(if i == 0 { "新列".into() } else { String::new() }); }
    aligns.push(0);
    rebuild_table(src, start, rows, &aligns)
}
pub fn table_del_col(src: &str, start: usize, col: usize) -> String {
    let (mut rows, mut aligns) = parse_table_raw(src, start);
    if rows.first().map(|r| r.len()).unwrap_or(0) <= 1 { return src.to_string(); }
    for r in rows.iter_mut() { if col < r.len() { r.remove(col); } }
    if col < aligns.len() { aligns.remove(col); }
    rebuild_table(src, start, rows, &aligns)
}
pub fn table_cycle_align(src: &str, start: usize, col: usize) -> String {
    let (rows, mut aligns) = parse_table_raw(src, start);
    if col < aligns.len() { aligns[col] = (aligns[col] + 1) % 3; }
    rebuild_table(src, start, rows, &aligns)
}
pub fn table_add_row(src: &str, start: usize) -> String {
    let (mut rows, aligns) = parse_table_raw(src, start);
    let n = rows.first().map(|r| r.len()).unwrap_or(0);
    rows.push(vec![String::new(); n]);
    rebuild_table(src, start, rows, &aligns)
}


/// 1.0.24 合并即时编辑：每块的源码行范围 (start, end)（end 不含，
/// 已去掉块间空行），与 parse_markdown 的块一一对应。点块编辑时
/// 取这段原文，提交时整段替换，块外内容原样保留。
pub fn block_ranges(src: &str) -> Vec<(usize, usize)> {
    let blocks = parse_markdown(src);
    let lines: Vec<&str> = src.lines().collect();
    let mut out = Vec::with_capacity(blocks.len());
    for (i, b) in blocks.iter().enumerate() {
        let start = b.line();
        let mut end = blocks.get(i + 1).map(|n| n.line()).unwrap_or(lines.len());
        while end > start + 1 && lines.get(end - 1).map(|l| l.trim().is_empty()).unwrap_or(false) {
            end -= 1;
        }
        out.push((start, end.max(start + 1)));
    }
    out
}

/// 把 [start,end) 行替换成 new_text（可多行；空 = 删掉该块）。
pub fn replace_block(src: &str, start: usize, end: usize, new_text: &str) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let start = start.min(lines.len());
    let end = end.clamp(start, lines.len());
    let mut out: Vec<String> = lines[..start].iter().map(|l| l.to_string()).collect();
    let trimmed = new_text.trim_end_matches('\n');
    if !trimmed.is_empty() {
        out.extend(trimmed.lines().map(|l| l.to_string()));
    }
    out.extend(lines[end..].iter().map(|l| l.to_string()));
    let mut text = out.join("\n");
    if src.ends_with('\n') && !text.is_empty() { text.push('\n'); }
    text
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
    fn block_ranges_and_replace_for_merged_edit() {
        let src = "# 标题\n\n第一段\n第二行\n\n- [ ] 任务\n\n```\ncode\n\nmore\n```\n\n| a |\n| --- |\n| 1 |\n";
        let ranges = block_ranges(src);
        assert_eq!(ranges, vec![(0,1),(2,4),(5,6),(7,12),(13,16)]);
        let out = replace_block(src, 2, 4, "改过的段落");
        assert!(out.contains("# 标题\n\n改过的段落\n\n- [ ] 任务"));
        assert!(out.ends_with("| 1 |\n"));
        let out = replace_block(src, 0, 1, "");
        assert!(out.starts_with("\n第一段"));
        assert_eq!(block_ranges(""), Vec::<(usize,usize)>::new());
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
    fn parse_blocks_kinds() {
        let src = "# 标题\n\n第一段\n第二行\n\n- 甲\n  - 乙\n1. 一\n2. 二\n\n> 引用\n\n---\n\n```rust\nlet x = 1;\n```\n";
        let blocks = parse_markdown(src);
        assert!(matches!(blocks[0], Block::Heading { level: 1, line: 0, .. }));
        assert!(matches!(&blocks[1], Block::Paragraph { line: 2, spans } if plain_inline("第一段 第二行") == spans.iter().map(|s| match s { Span::Text(t) => t.clone(), _ => String::new() }).collect::<String>()));
        assert!(matches!(blocks[2], Block::ListItem { ordered: false, depth: 0, .. }));
        assert!(matches!(blocks[3], Block::ListItem { ordered: false, depth: 1, .. }));
        assert!(matches!(blocks[4], Block::ListItem { ordered: true, index: 1, .. }));
        assert!(matches!(blocks[5], Block::ListItem { ordered: true, index: 2, .. }));
        assert!(matches!(blocks[6], Block::Quote { .. }));
        assert!(matches!(blocks[7], Block::Rule { .. }));
        assert!(matches!(&blocks[8], Block::Code { text, .. } if text == "let x = 1;"));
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
    fn task_table_and_edit_helpers() {
        let src = "- [ ] 甲\n- [x] 乙\n\n| 名 | 值 |\n| :--- | ---: |\n| a | 1 |\n";
        let blocks = parse_markdown(src);
        assert!(matches!(blocks[0], Block::Task { checked: false, .. }));
        assert!(matches!(blocks[1], Block::Task { checked: true, .. }));
        assert!(matches!(&blocks[2], Block::Table { aligns, rows, .. } if aligns == &vec![0,2] && rows.len()==1));
        assert!(toggle_task(src, 0).starts_with("- [x] 甲"));
        assert!(toggle_task(src, 1).contains("- [ ] 乙"));
        assert_eq!(set_heading_line("标题\n正文", 0, 2), "## 标题\n正文");
        assert_eq!(set_heading_line("## 标题", 0, 0), "标题");
        assert_eq!(find_replace_all("a a b", "a", "x"), ("x x b".into(), 2));
        assert!(table_set_cell(src, 3, 1, 1, "2").contains("| a | 2 |"));
        assert!(table_add_col(src, 3).contains("新列"));
        assert!(!table_del_col(src, 3, 0).contains("| 名"));
        assert!(table_cycle_align(src, 3, 0).contains(":---:"));
        assert_eq!(word_count("你好 world"), (7, 2));
    }
    #[test]
    fn image_line_highlight_and_asset_import() {
        let blocks = parse_markdown("![图](assets/a.png)\n\n==重点== 和正文");
        assert!(matches!(&blocks[0], Block::Image { alt, path, .. } if alt == "图" && path == "assets/a.png"));
        assert!(matches!(&blocks[1], Block::Paragraph { spans, .. } if spans.iter().any(|x| matches!(x, Span::Highlight(t) if t == "重点"))));
        assert_eq!(parse_image_line("x ![a](b.png)"), None);
        let dir = temp_dir("img");
        let src = dir.join("my pic.png");
        fs::write(&src, b"png").unwrap();
        let md = import_image_asset(&dir, &src).unwrap();
        assert_eq!(md, "\n![my-pic](assets/my-pic.png)\n");
        assert!(dir.join("assets/my-pic.png").exists());
        let md2 = import_image_asset(&dir, &src).unwrap();
        assert!(md2.contains("my-pic-2.png"));
    }

}