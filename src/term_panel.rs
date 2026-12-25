//! 0.14.0 终端 UX 纯逻辑（学 ShellRS 行为，代码全新自写）：
//! 右键菜单状态机、回滚查找、撰写窗格历史/片段、文件面板
//! 排序过滤、asciinema cast 录制行、目录跟随判定。
//! GUI 只做接线，判定全在这里，方便单测。

use serde::{Deserialize, Serialize};

// ---------------- 右键菜单状态机 ----------------

/// 菜单开关状态。`Open` 带画布相对坐标。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuState {
    Closed,
    Open { x: f32, y: f32 },
}

/// 喂给状态机的事件（GUI 把画布/背景/键盘事件翻译过来）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MenuEvent {
    /// 右键按下（非鼠标上报模式）：打开/换位。
    RightPress { x: f32, y: f32 },
    /// 右键松开：开菜单手势的后半段，绝不能关菜单。
    RightRelease,
    /// 鼠标移动/拖动（无按键或拖选）：不关菜单。
    Move,
    /// 左键点菜单外（背景层）。
    LeftPressOutside,
    /// 点菜单项。
    ItemClick,
    /// Esc。
    Escape,
    /// 滚轮。
    Wheel,
}

/// 状态迁移：菜单打开后只在点外面/Esc/点条目/滚动时关；
/// 右键松开与鼠标移动一律保持（0.13.1 的 bug 正是 Move 事件
/// 无条件清菜单，鼠标一动菜单就没了）。
pub fn menu_transition(state: MenuState, event: MenuEvent) -> MenuState {
    match event {
        MenuEvent::RightPress { x, y } => MenuState::Open { x, y },
        MenuEvent::RightRelease | MenuEvent::Move => state,
        MenuEvent::LeftPressOutside
        | MenuEvent::ItemClick
        | MenuEvent::Escape
        | MenuEvent::Wheel => MenuState::Closed,
    }
}

// ---------------- 回滚查找 ----------------

/// 一处命中：绝对行号（0=最旧保留行）、起始字符列、字符长度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub line: usize,
    pub col: usize,
    pub len: usize,
}

/// 在全部行（回滚+可见）里找 query，大小写不敏感（ASCII 折叠，
/// 中文原样）。空 query 无命中。逐行不重叠扫描。
pub fn find_matches(lines: &[String], query: &str) -> Vec<FindMatch> {
    let q: Vec<char> = query.chars().collect();
    if q.is_empty() {
        return Vec::new();
    }
    let q_fold: Vec<char> = q.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut out = Vec::new();
    for (line_idx, line) in lines.iter().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() < q.len() {
            continue;
        }
        let mut i = 0;
        while i + q.len() <= chars.len() {
            let hit = chars[i..i + q.len()]
                .iter()
                .zip(q_fold.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b);
            if hit {
                out.push(FindMatch {
                    line: line_idx,
                    col: i,
                    len: q.len(),
                });
                i += q.len();
            } else {
                i += 1;
            }
        }
    }
    out
}

/// 下一处/上一处下标（环绕）。`current` 为 None 时 next 取第一处、
/// prev 取最后一处。无命中返回 None。
pub fn find_step(total: usize, current: Option<usize>, forward: bool) -> Option<usize> {
    if total == 0 {
        return None;
    }
    Some(match (current, forward) {
        (None, true) => 0,
        (None, false) => total - 1,
        (Some(i), true) => (i + 1) % total,
        (Some(i), false) => (i + total - 1) % total,
    })
}

// ---------------- 撰写窗格：历史与片段 ----------------

/// 历史上限（条）。
pub const COMPOSE_HISTORY_MAX: usize = 500;

/// 把一条已发送命令并入历史：去空、与最后一条相同不重复、
/// 超上限丢最旧。返回是否真的新增（决定要不要落盘）。
pub fn compose_history_push(history: &mut Vec<String>, entry: &str) -> bool {
    let entry = entry.trim_end_matches(['\r', '\n']);
    if entry.trim().is_empty() {
        return false;
    }
    if history.last().map(|l| l.as_str()) == Some(entry) {
        return false;
    }
    history.push(entry.to_string());
    if history.len() > COMPOSE_HISTORY_MAX {
        let drop = history.len() - COMPOSE_HISTORY_MAX;
        history.drain(..drop);
    }
    true
}

/// 历史文件序列化：一行一条，多行命令里的换行转义为 `\n`
/// （反斜杠先转义 `\\`），读回时还原。
pub fn compose_history_encode(history: &[String]) -> String {
    history
        .iter()
        .map(|e| e.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', ""))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn compose_history_decode(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut out = String::new();
            let mut chars = l.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('\\') => out.push('\\'),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            out
        })
        .collect()
}

/// ↑↓ 翻历史的状态机：`pos=None` 表示在编辑新内容（草稿另存）。
/// 返回要显示的文本；到顶/到底停住不环绕。
pub fn compose_history_nav(
    history: &[String],
    pos: &mut Option<usize>,
    draft: &mut String,
    current_text: &str,
    up: bool,
) -> Option<String> {
    if history.is_empty() {
        return None;
    }
    if up {
        match *pos {
            None => {
                *draft = current_text.to_string();
                *pos = Some(history.len() - 1);
            }
            Some(0) => return None,
            Some(i) => *pos = Some(i - 1),
        }
        pos.map(|i| history[i].clone())
    } else {
        match *pos {
            None => None,
            Some(i) if i + 1 < history.len() => {
                *pos = Some(i + 1);
                Some(history[i + 1].clone())
            }
            Some(_) => {
                *pos = None;
                Some(std::mem::take(draft))
            }
        }
    }
}

/// 一条命令片段（名称 + 内容），存 ~/.hapcd/compose_snippets.json。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snippet {
    pub name: String,
    pub text: String,
}

/// 保存片段：同名覆盖，空内容拒绝。返回是否保存了。
pub fn snippet_save(snippets: &mut Vec<Snippet>, name: &str, text: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || text.trim().is_empty() {
        return false;
    }
    if let Some(s) = snippets.iter_mut().find(|s| s.name == name) {
        s.text = text.to_string();
    } else {
        snippets.push(Snippet {
            name: name.to_string(),
            text: text.to_string(),
        });
    }
    true
}

// ---------------- 文件面板 ----------------

/// 面板一行（本地/远程统一形状）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 排序键：名称 / 大小。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelSort {
    Name,
    Size,
}

/// 过滤隐藏 + 排序：目录永远在前；名称升序（大小写不敏感）或
/// 大小降序（目录按名称）。返回 (显示行, 隐藏数)。
pub fn panel_entries(
    all: &[PanelEntry],
    show_hidden: bool,
    sort: PanelSort,
    descending: bool,
) -> (Vec<PanelEntry>, usize) {
    let hidden = all.iter().filter(|e| e.name.starts_with('.')).count();
    let mut shown: Vec<PanelEntry> = all
        .iter()
        .filter(|e| show_hidden || !e.name.starts_with('.'))
        .cloned()
        .collect();
    shown.sort_by(|a, b| {
        let dir_ord = (!a.is_dir).cmp(&(!b.is_dir));
        if dir_ord != std::cmp::Ordering::Equal {
            return dir_ord;
        }
        let ord = match sort {
            PanelSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            PanelSort::Size => {
                if a.is_dir && b.is_dir {
                    a.name.to_lowercase().cmp(&b.name.to_lowercase())
                } else {
                    a.size.cmp(&b.size)
                }
            }
        };
        if descending {
            ord.reverse()
        } else {
            ord
        }
    });
    (shown, if show_hidden { 0 } else { hidden })
}

/// 目录跟随判定：跟随开且终端 cwd 已知且与面板当前目录不同
/// 时，面板应切到 cwd。返回要切到的目录。
pub fn follow_target(follow: bool, panel_dir: &str, term_cwd: Option<&str>) -> Option<String> {
    if !follow {
        return None;
    }
    let cwd = term_cwd?;
    if cwd.is_empty() || cwd == panel_dir {
        return None;
    }
    Some(cwd.to_string())
}

/// 新建文件/文件夹的名字校验：非空、不含路径分隔符、不是 . / ..。
pub fn valid_new_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.contains('\\')
}

// ---------------- 录制（asciinema cast v2） ----------------

/// cast 头行 JSON。
pub fn cast_header(cols: u16, rows: u16, timestamp: u64, title: &str) -> String {
    serde_json::json!({
        "version": 2,
        "width": cols,
        "height": rows,
        "timestamp": timestamp,
        "title": title,
        "env": {"TERM": "xterm-256color"},
    })
    .to_string()
}

/// cast 输出事件行：[相对秒, "o", 文本]。非 UTF-8 字节用
/// lossy 解码（cast 格式本身是文本）。
pub fn cast_output_event(elapsed_secs: f64, bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    serde_json::json!([elapsed_secs, "o", text.as_ref()]).to_string()
}

/// 录制文件名：<会话名>-<时间戳>.cast，名字做安全化。
pub fn recording_file_name(session_name: &str, stamp: &str) -> String {
    let safe: String = session_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_.@".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}-{stamp}.cast")
}


// ---------------- 历史命令面板（0.16.0） ----------------

/// 历史命令条目：命令 + 记录时间（unix 秒，0=播种无时间）+ 会话名。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CmdEntry {
    pub cmd: String,
    #[serde(default)]
    pub ts: i64,
    #[serde(default)]
    pub session: String,
}

pub const CMD_HISTORY_MAX: usize = 500;

/// 并入一条：去空、连续重复不入、超上限丢最旧。
pub fn cmd_history_push(list: &mut Vec<CmdEntry>, entry: CmdEntry) -> bool {
    let cmd = entry.cmd.trim().to_string();
    if cmd.is_empty() {
        return false;
    }
    if list.last().map(|e| e.cmd.as_str()) == Some(cmd.as_str()) {
        return false;
    }
    list.push(CmdEntry { cmd, ..entry });
    if list.len() > CMD_HISTORY_MAX {
        let drop = list.len() - CMD_HISTORY_MAX;
        list.drain(..drop);
    }
    true
}

/// 搜索过滤：返回命中下标（新→旧），大小写不敏感子串。
pub fn cmd_history_filter(list: &[CmdEntry], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    list.iter()
        .enumerate()
        .rev()
        .filter(|(_, e)| q.is_empty() || e.cmd.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// 密码提示判定（echo-off 守卫）：当前行像在等输密码时，
/// 键入内容绝不进历史。覆盖 sudo/ssh/通用 password/passphrase
/// 与中文「密码」提示（行尾冒号或含 password 字样）。
pub fn password_prompt_like(line: &str) -> bool {
    let l = line.trim().to_lowercase();
    if l.is_empty() {
        return false;
    }
    (l.contains("password") || l.contains("passphrase") || l.contains("密码"))
        && (l.ends_with(':') || l.ends_with('：') || l.contains("for "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_stays_open_on_move_and_release() {
        // 复现 0.13.1 bug 序列：右键按下开菜单，松开 + 鼠标移动
        // 都不许关；只有点外面/Esc/条目/滚动才关。
        let mut s = MenuState::Closed;
        s = menu_transition(s, MenuEvent::RightPress { x: 10.0, y: 20.0 });
        assert_eq!(s, MenuState::Open { x: 10.0, y: 20.0 });
        s = menu_transition(s, MenuEvent::RightRelease);
        assert!(matches!(s, MenuState::Open { .. }));
        for _ in 0..5 {
            s = menu_transition(s, MenuEvent::Move);
            assert!(matches!(s, MenuState::Open { .. }), "移动不许关菜单");
        }
        // 再右键换位不关。
        s = menu_transition(s, MenuEvent::RightPress { x: 30.0, y: 40.0 });
        assert_eq!(s, MenuState::Open { x: 30.0, y: 40.0 });
        s = menu_transition(s, MenuEvent::LeftPressOutside);
        assert_eq!(s, MenuState::Closed);
        // Esc / 条目 / 滚动各关一次。
        for ev in [MenuEvent::Escape, MenuEvent::ItemClick, MenuEvent::Wheel] {
            let open = menu_transition(MenuState::Closed, MenuEvent::RightPress { x: 1.0, y: 1.0 });
            assert_eq!(menu_transition(open, ev), MenuState::Closed);
        }
    }

    #[test]
    fn find_matches_case_insensitive_and_steps_wrap() {
        let lines = vec![
            "Hello world".to_string(),
            "say HELLO again hello".to_string(),
            "没有命中".to_string(),
        ];
        let m = find_matches(&lines, "hello");
        assert_eq!(m.len(), 3);
        assert_eq!(m[0], FindMatch { line: 0, col: 0, len: 5 });
        assert_eq!(m[1].line, 1);
        assert_eq!(m[2].col, 16);
        assert!(find_matches(&lines, "").is_empty());
        assert!(find_matches(&lines, "不存在").is_empty());
        // 中文命中按字符列。
        let m2 = find_matches(&["你好世界你好".to_string()], "你好");
        assert_eq!(m2.len(), 2);
        assert_eq!(m2[1].col, 4);
        assert_eq!(find_step(3, None, true), Some(0));
        assert_eq!(find_step(3, None, false), Some(2));
        assert_eq!(find_step(3, Some(2), true), Some(0));
        assert_eq!(find_step(3, Some(0), false), Some(2));
        assert_eq!(find_step(0, None, true), None);
    }

    #[test]
    fn compose_history_push_encode_nav() {
        let mut h = Vec::new();
        assert!(compose_history_push(&mut h, "ls -la"));
        assert!(!compose_history_push(&mut h, "ls -la"), "连续重复不入");
        assert!(!compose_history_push(&mut h, "  "));
        assert!(compose_history_push(&mut h, "echo a\necho b"));
        let enc = compose_history_encode(&h);
        assert_eq!(compose_history_decode(&enc), h);
        // ↑↓：草稿保存与还原、到顶停住。
        let mut pos = None;
        let mut draft = String::new();
        assert_eq!(
            compose_history_nav(&h, &mut pos, &mut draft, "草稿", true).as_deref(),
            Some("echo a\necho b")
        );
        assert_eq!(
            compose_history_nav(&h, &mut pos, &mut draft, "", true).as_deref(),
            Some("ls -la")
        );
        assert_eq!(compose_history_nav(&h, &mut pos, &mut draft, "", true), None);
        assert_eq!(
            compose_history_nav(&h, &mut pos, &mut draft, "", false).as_deref(),
            Some("echo a\necho b")
        );
        assert_eq!(
            compose_history_nav(&h, &mut pos, &mut draft, "", false).as_deref(),
            Some("草稿")
        );
        assert_eq!(pos, None);
    }

    #[test]
    fn snippets_save_overwrite_and_reject_empty() {
        let mut s = Vec::new();
        assert!(snippet_save(&mut s, "看日志", "tail -f /var/log/x"));
        assert!(snippet_save(&mut s, "看日志", "tail -n 100 /var/log/x"));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].text, "tail -n 100 /var/log/x");
        assert!(!snippet_save(&mut s, "", "x"));
        assert!(!snippet_save(&mut s, "x", "  "));
    }

    #[test]
    fn panel_entries_sort_filter_hidden_count() {
        let all = vec![
            PanelEntry { name: "b.txt".into(), is_dir: false, size: 10 },
            PanelEntry { name: ".hidden".into(), is_dir: false, size: 1 },
            PanelEntry { name: "adir".into(), is_dir: true, size: 0 },
            PanelEntry { name: "a.txt".into(), is_dir: false, size: 99 },
            PanelEntry { name: "zdir".into(), is_dir: true, size: 0 },
        ];
        let (shown, hidden) = panel_entries(&all, false, PanelSort::Name, false);
        assert_eq!(hidden, 1);
        let names: Vec<&str> = shown.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["adir", "zdir", "a.txt", "b.txt"]);
        let (shown, hidden) = panel_entries(&all, true, PanelSort::Size, true);
        assert_eq!(hidden, 0);
        // 目录在前（大小降序时目录名反序），文件按大小降序。
        let names: Vec<&str> = shown.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["zdir", "adir", "a.txt", "b.txt", ".hidden"]);
    }

    #[test]
    fn follow_target_rules() {
        assert_eq!(follow_target(true, "/home/a", Some("/home/b")).as_deref(), Some("/home/b"));
        assert_eq!(follow_target(true, "/home/a", Some("/home/a")), None);
        assert_eq!(follow_target(false, "/home/a", Some("/home/b")), None);
        assert_eq!(follow_target(true, "/home/a", None), None);
        assert!(valid_new_name("new.txt"));
        assert!(!valid_new_name("a/b"));
        assert!(!valid_new_name(".."));
        assert!(!valid_new_name(" "));
    }

    #[test]
    fn cast_lines_are_valid_json() {
        let header: serde_json::Value =
            serde_json::from_str(&cast_header(80, 24, 123, "本地终端 1")).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 80);
        let ev: serde_json::Value =
            serde_json::from_str(&cast_output_event(1.5, b"hi\x1b[31mred\x1b[0m\r\n")).unwrap();
        assert_eq!(ev[1], "o");
        assert!(ev[2].as_str().unwrap().contains("red"));
        assert_eq!(
            recording_file_name("root@host:22", "20261224-235500"),
            "root@host_22-20261224-235500.cast"
        );
    }

    #[test]
    fn cmd_history_push_dedupe_cap_filter() {
        let mut list = Vec::new();
        assert!(cmd_history_push(&mut list, CmdEntry { cmd: "ls".into(), ts: 1, session: "本地".into() }));
        assert!(!cmd_history_push(&mut list, CmdEntry { cmd: "ls".into(), ts: 2, session: String::new() }), "连续重复不入");
        assert!(!cmd_history_push(&mut list, CmdEntry { cmd: "  ".into(), ts: 3, session: String::new() }));
        assert!(cmd_history_push(&mut list, CmdEntry { cmd: "Git Status".into(), ts: 4, session: String::new() }));
        assert_eq!(cmd_history_filter(&list, "git"), vec![1]);
        assert_eq!(cmd_history_filter(&list, ""), vec![1, 0], "新到旧");
        for i in 0..600 {
            cmd_history_push(&mut list, CmdEntry { cmd: format!("cmd{i}"), ts: i, session: String::new() });
        }
        assert_eq!(list.len(), CMD_HISTORY_MAX);
        let json = serde_json::to_string(&list).unwrap();
        let back: Vec<CmdEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, list, "落盘往返");
    }

    #[test]
    fn password_prompt_guard() {
        assert!(password_prompt_like("[sudo] password for gnotihz:"));
        assert!(password_prompt_like("user@host's password:"));
        assert!(password_prompt_like("Enter passphrase for key '/home/x/.ssh/id':"));
        assert!(password_prompt_like("请输入密码："));
        assert!(!password_prompt_like("gnotihz@Mac ~ %"));
        assert!(!password_prompt_like("echo password"));
        assert!(!password_prompt_like(""));
    }
}
