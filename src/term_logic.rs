//! 终端纯逻辑（0.11.2）：设置钳制、危险命令识别、多行粘贴、
//! 历史建议、OSC 7/9/777 解析、编码表、shell 探测、
//! macOS .app 可执行文件解析。
//!
//! 只依赖 std，不碰 gui/pty/文件系统状态（shell 探测的存在性检查
//! 可注入），方便单测，也方便 gui 层直接调用。

// ---------------------------------------------------------------------------
// 设置钳制
// ---------------------------------------------------------------------------

pub const SCROLLBACK_MIN: usize = 1_000;
pub const SCROLLBACK_MAX: usize = 1_000_000;
pub const LINE_HEIGHT_MIN: f32 = 1.0;
pub const LINE_HEIGHT_MAX: f32 = 2.5;
pub const DEFAULT_LINE_HEIGHT: f32 = 1.4;
pub const OPACITY_MIN: f32 = 0.1;
pub const OPACITY_MAX: f32 = 1.0;
pub const DEFAULT_OPACITY: f32 = 1.0;

/// 回滚行数钳到 1_000..=1_000_000（太小没用，太大吃内存）。
pub fn clamp_scrollback(v: usize) -> usize {
    v.clamp(SCROLLBACK_MIN, SCROLLBACK_MAX)
}

/// 行高倍数钳到 1.0..=2.5；NaN（设置文件手改坏了）回退默认 1.4，
/// ±∞ 分别钳到上下限。
pub fn clamp_line_height(v: f32) -> f32 {
    if v.is_nan() {
        DEFAULT_LINE_HEIGHT
    } else {
        v.clamp(LINE_HEIGHT_MIN, LINE_HEIGHT_MAX)
    }
}

/// 窗口不透明度钳到 0.1..=1.0（不许全透明到找不到窗口）；
/// NaN 回退默认 1.0。
pub fn clamp_opacity(v: f32) -> f32 {
    if v.is_nan() {
        DEFAULT_OPACITY
    } else {
        v.clamp(OPACITY_MIN, OPACITY_MAX)
    }
}

// ---------------------------------------------------------------------------
// 危险命令识别
// ---------------------------------------------------------------------------

/// 识别明显毁机/关机的命令，命中返回给用户看的原因（静态文案）。
///
/// 按命令位置解析：先按 `;`、`&&`、`||`、`|`、`&`、换行切段，
/// 每段剥掉 `sudo`/`env`/`command` 等包装和 `VAR=val` 前缀后，
/// 只看第一个词（basename）是不是危险命令。所以 `echo reboot`、
/// `rm file`、`rm -rf ./build` 都不命中；`sudo rm -rf /`、
/// `cd /tmp && mkfs.ext4 /dev/sda1` 命中。
/// 这是防手滑的确认提示，不是安全沙箱：变量展开、别名、脚本文件
/// 里的命令都看不见。
pub fn dangerous_command(line: &str) -> Option<&'static str> {
    if is_fork_bomb(line) {
        return Some("fork 炸弹会瞬间耗尽系统进程");
    }
    for segment in split_segments(line) {
        if let Some(reason) = dangerous_segment(&segment) {
            return Some(reason);
        }
    }
    None
}

/// `:(){ :|:& };:` 及其改名变体（去空白后比对，函数名不限于 `:`）。
fn is_fork_bomb(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){:|:&};:") || compact.contains(":(){:|:&}") {
        return true;
    }
    // 通用形：name(){name|name&};name
    if let Some(open) = compact.find("(){") {
        let name = &compact[..open];
        // 函数名取最后一个分隔符之后的部分。
        let name = name.rsplit([';', '&', '|']).next().unwrap_or(name);
        if !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        {
            let body = format!("{name}(){{{name}|{name}&}}");
            if compact.contains(&body) {
                return true;
            }
        }
    }
    false
}

/// 按 shell 分隔符切段。引号内的分隔符不切（`echo "a; reboot"` 安全）。
fn split_segments(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                cur.push(c);
            }
            ';' | '\n' => {
                out.push(std::mem::take(&mut cur));
            }
            '&' | '|' => {
                // && / || 是分隔符；单个 & 后台、单个 | 管道也分隔。
                // 但 `2>&1`、`>&2` 里的 & 不是分隔符。
                if cur.ends_with('>') || chars.peek() == Some(&'>') {
                    cur.push(c);
                } else {
                    if chars.peek() == Some(&c) {
                        chars.next();
                    }
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// 分词：空白分隔，引号内不拆，剥掉成对引号；`>` 重定向单独成词
/// （`>/dev/sda`、`2>/dev/null` 都能拆出目标）。
fn tokenize(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = segment.chars().peekable();
    let mut quote: Option<char> = None;
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            c if c.is_whitespace() => flush(&mut cur, &mut out),
            '>' => {
                // `2>` 的 2 是 fd 号，跟 > 一起成词；其余先断词。
                if cur.chars().all(|d| d.is_ascii_digit()) && !cur.is_empty() {
                    cur.push('>');
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        cur.push('>');
                    }
                    flush(&mut cur, &mut out);
                } else {
                    flush(&mut cur, &mut out);
                    let mut op = String::from(">");
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        op.push('>');
                    }
                    out.push(op);
                }
            }
            _ => cur.push(c),
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// 剥包装词，返回真正的命令词下标。剥不完（只有包装）返回 tokens.len()。
fn command_index(tokens: &[String]) -> usize {
    let mut i = 0;
    loop {
        // 跳过前导括号/取反/赋值：`(rm …)`、`! rm …`、`FOO=1 rm …`。
        while i < tokens.len() {
            let t = tokens[i].trim_start_matches(['(', '{', '!']);
            if t.is_empty() {
                i += 1;
            } else if is_env_assignment(t) {
                i += 1;
            } else {
                break;
            }
        }
        if i >= tokens.len() {
            return i;
        }
        let word = basename(tokens[i].trim_start_matches(['(', '{', '!']));
        match word {
            "sudo" | "doas" => {
                i += 1;
                // 跳 sudo 选项；-u/-g/-h/-p/-C/-T 带参数，连参数一起跳。
                while i < tokens.len() && tokens[i].starts_with('-') && tokens[i] != "-" {
                    let flag = tokens[i].clone();
                    i += 1;
                    if ["-u", "-g", "-h", "-p", "-C", "-T"].contains(&flag.as_str())
                        && i < tokens.len()
                    {
                        i += 1;
                    }
                }
            }
            "env" => {
                i += 1;
                while i < tokens.len()
                    && (tokens[i].starts_with('-') || is_env_assignment(&tokens[i]))
                {
                    i += 1;
                }
            }
            "command" | "builtin" | "exec" | "nohup" | "time" | "nice" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
            }
            _ => return i,
        }
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// 目标是不是根目录/家目录本身（或其通配全量）。
fn is_catastrophic_target(target: &str) -> bool {
    let t = target.trim_end_matches('/');
    matches!(
        target,
        "/" | "/*" | "~" | "~/" | "~/*" | "$HOME" | "${HOME}" | "$HOME/" | "${HOME}/"
            | "$HOME/*" | "${HOME}/*" | "/." | "/.."
    ) || t == "~"
        || t == "$HOME"
        || t == "${HOME}"
}

/// 块设备路径（写它 = 毁盘）。/dev/null、/dev/stdout、/dev/tty 等不在列。
fn is_block_device(path: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "/dev/sd", "/dev/hd", "/dev/vd", "/dev/xvd", "/dev/nvme", "/dev/mmcblk",
        "/dev/disk", "/dev/rdisk", "/dev/loop", "/dev/dm-", "/dev/mapper/",
    ];
    PREFIXES.iter().any(|p| path.starts_with(p))
}

/// 短选项组里是否含某字母：`-rf` 含 r 和 f；长选项单独判。
fn has_short_flag(args: &[String], letter: char) -> bool {
    args.iter().any(|a| {
        a.starts_with('-')
            && !a.starts_with("--")
            && a[1..].chars().any(|c| c == letter)
    })
}

fn has_long_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag || a.starts_with(&format!("{flag}=")))
}

fn dangerous_segment(segment: &str) -> Option<&'static str> {
    let tokens = tokenize(segment);
    if tokens.is_empty() {
        return None;
    }

    // 重定向写块设备：`> /dev/sda`、`cat img >/dev/nvme0n1`、`: > /dev/sdb`。
    for pair in tokens.windows(2) {
        if (pair[0] == ">" || pair[0] == ">>") && is_block_device(&pair[1]) {
            return Some("把输出直接写进磁盘设备会毁掉整块盘的数据");
        }
    }

    let i = command_index(&tokens);
    if i >= tokens.len() {
        return None;
    }
    let cmd = basename(tokens[i].trim_start_matches(['(', '{', '!'])).to_string();
    let args: Vec<String> = tokens[i + 1..].to_vec();
    // `--` 之后全是操作数；选项判断只看 `--` 之前，目标判断看全部非选项。
    let operands: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-') || a.as_str() == "-")
        .map(|a| a.as_str())
        .collect();

    // mkfs / mkfs.ext4 / mke2fs …
    if cmd == "mkfs" || cmd.starts_with("mkfs.") || cmd == "mke2fs" {
        return Some("mkfs 会格式化文件系统，盘上数据全没");
    }

    match cmd.as_str() {
        "rm" => {
            let recursive = has_short_flag(&args, 'r')
                || has_short_flag(&args, 'R')
                || has_long_flag(&args, "--recursive");
            if recursive && operands.iter().any(|t| is_catastrophic_target(t)) {
                return Some("递归删除根目录或家目录，整个系统/全部个人文件会被删光");
            }
            None
        }
        "dd" => {
            for a in &args {
                if let Some(dest) = a.strip_prefix("of=") {
                    if is_block_device(dest) {
                        return Some("dd 直接写磁盘设备会覆盖整块盘");
                    }
                }
            }
            None
        }
        "shutdown" => {
            // `shutdown -c` 是取消关机，`--help` 只是看帮助。
            if has_short_flag(&args, 'c')
                || has_long_flag(&args, "--cancel")
                || has_long_flag(&args, "--help")
            {
                None
            } else {
                Some("shutdown 会关机/重启，正在跑的任务会中断")
            }
        }
        "reboot" | "halt" | "poweroff" => {
            if has_long_flag(&args, "--help") || has_short_flag(&args, 'h') && cmd != "halt" {
                None
            } else {
                Some("这条命令会立刻重启/关机，正在跑的任务会中断")
            }
        }
        "init" | "telinit" => {
            if operands.iter().any(|t| *t == "0" || *t == "6") {
                Some("init 0/6 会关机/重启")
            } else {
                None
            }
        }
        "chmod" => {
            let recursive =
                has_short_flag(&args, 'R') || has_long_flag(&args, "--recursive");
            let wide_open = operands
                .iter()
                .any(|t| matches!(*t, "777" | "0777" | "a+rwx" | "ugo+rwx"));
            if recursive
                && wide_open
                && operands.iter().any(|t| is_catastrophic_target(t))
            {
                return Some("递归把根目录/家目录改成 777 会毁掉系统权限");
            }
            None
        }
        "chown" => {
            let recursive =
                has_short_flag(&args, 'R') || has_long_flag(&args, "--recursive");
            if recursive && operands.iter().any(|t| is_catastrophic_target(t)) {
                return Some("递归改根目录/家目录的属主会毁掉系统权限");
            }
            None
        }
        "wipefs" => {
            if operands.iter().any(|t| is_block_device(t) || t.starts_with("/dev/")) {
                Some("wipefs 会擦掉磁盘的文件系统签名")
            } else {
                None
            }
        }
        "fdisk" | "parted" | "sgdisk" | "cfdisk" | "sfdisk" => {
            // `-l`/`--list` 只是列分区表，安全。
            if has_short_flag(&args, 'l') || has_long_flag(&args, "--list") {
                None
            } else if operands.iter().any(|t| t.starts_with("/dev/")) {
                Some("分区工具直接操作磁盘，分区表改错数据就没了")
            } else {
                None
            }
        }
        "kill" => {
            // `kill -9 -1`：给所有进程发 SIGKILL。注意 `kill -1 123`
            // 是给 123 发 SIGHUP，不命中——必须先有 -9/-KILL 再有 -1 目标。
            let mut seen_kill_signal = false;
            for a in &args {
                match a.as_str() {
                    "-9" | "-KILL" | "-SIGKILL" | "-sKILL" | "-s9" => {
                        seen_kill_signal = true;
                    }
                    "-s" | "--signal" => {}
                    "-1" if seen_kill_signal => {
                        return Some("kill -9 -1 会杀掉你所有的进程");
                    }
                    _ => {}
                }
            }
            // `kill -s KILL -1` 形式。
            if args.windows(2).any(|w| w[0] == "-s" && (w[1] == "KILL" || w[1] == "9"))
                && args.last().is_some_and(|a| a == "-1")
            {
                return Some("kill -9 -1 会杀掉你所有的进程");
            }
            None
        }
        "find" => {
            let root = operands.iter().any(|t| is_catastrophic_target(t));
            let deletes = args.iter().any(|a| a == "-delete")
                || args.windows(2).any(|w| {
                    w[0] == "-exec" && basename(&w[1]) == "rm"
                });
            if root && deletes {
                Some("从根目录/家目录 find 并删除会删光文件")
            } else {
                None
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 多行粘贴 / 历史建议
// ---------------------------------------------------------------------------

/// 粘贴内容是否多行（要弹确认，免得粘进去直接逐行执行）。
///
/// 定义：去掉尾部换行后仍含内部换行（`\n` 或 `\r`），且内容非空。
/// 所以 `"ls\n"` 单行带尾换行不算，`"ls\npwd"`、`"ls\n\npwd"`、
/// `"\nls"` 算；纯空白/纯换行不算。
pub fn is_multiline_paste(text: &str) -> bool {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return false;
    }
    trimmed.contains('\n') || trimmed.contains('\r')
}

/// 历史建议（fish 式灰字补全）：最近一条以 `input` 开头、且比
/// `input` 长的历史，返回整条。`input` 少于 2 个字符不建议
/// （太短命中太泛）；含换行的历史不建议。
pub fn suggest(history: &[String], input: &str) -> Option<String> {
    if input.chars().count() < 2 {
        return None;
    }
    history
        .iter()
        .rev()
        .find(|entry| {
            entry.len() > input.len()
                && entry.starts_with(input)
                && !entry.contains('\n')
        })
        .cloned()
}

// ---------------------------------------------------------------------------
// OSC 解析
// ---------------------------------------------------------------------------

/// 从终端输出里扫到的 OSC 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscEvent {
    /// OSC 7 报告的当前工作目录（已百分号解码）。
    Cwd(String),
    /// OSC 9 / OSC 777 桌面通知。OSC 9 只有正文，title 为空串。
    Notify { title: String, body: String },
}

/// 解析 OSC 7 载荷成 cwd 路径。
///
/// 入参是去掉 `ESC ]` 前缀和 BEL/ST 结尾后的载荷，两种写法都收：
/// `"7;file://host/path"` 和 `"file://host/path"`。host 忽略
/// （本机/远端都只取路径），路径百分号解码；Windows 的
/// `file:///C:/Users` 还原成 `C:/Users`。不是 file:// 或没路径返回 None。
pub fn parse_osc7(payload: &str) -> Option<String> {
    let rest = payload.strip_prefix("7;").unwrap_or(payload);
    let rest = rest.strip_prefix("file://")?;
    // rest = host + /path，host 可为空（file:///path）。
    let slash = rest.find('/')?;
    let path = percent_decode(&rest[slash..]);
    if path.is_empty() {
        return None;
    }
    // /C:/… -> C:/…（Windows 盘符）。
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        return Some(path[1..].to_string());
    }
    Some(path)
}

/// 解析 OSC 9 / OSC 777 通知载荷成 (title, body)。
///
/// 入参同 [`parse_osc7`]，是去掉 `ESC ]` 与结尾后的载荷：
/// - `"9;正文"` → `("", "正文")`（iTerm2 式；`9;4;…` 是
///   ConEmu 进度条，不是通知，返回 None）
/// - `"777;notify;标题;正文"` → `("标题", "正文")`，正文可含 `;`
///
/// 标题正文都空返回 None。
pub fn parse_osc_notify(payload: &str) -> Option<(String, String)> {
    if let Some(rest) = payload.strip_prefix("777;") {
        let rest = rest.strip_prefix("notify;")?;
        let (title, body) = match rest.split_once(';') {
            Some((t, b)) => (t.to_string(), b.to_string()),
            None => (rest.to_string(), String::new()),
        };
        if title.is_empty() && body.is_empty() {
            None
        } else {
            Some((title, body))
        }
    } else if let Some(rest) = payload.strip_prefix("9;") {
        // OSC 9;4;state;pct 是进度上报，别当通知弹。
        if rest == "4" || rest.starts_with("4;") {
            return None;
        }
        if rest.is_empty() {
            None
        } else {
            Some((String::new(), rest.to_string()))
        }
    } else {
        None
    }
}

/// 扫一段原始输出字节，提取其中的 OSC 7/9/777 事件（按出现顺序）。
///
/// 认 `ESC ] … BEL` 和 `ESC ] … ESC \`（ST）两种结尾；未终止的
/// 尾巴（分片到达）直接丢弃，调用方跨片拼接后再扫。其它 OSC
/// （标题、超链接、颜色等）忽略。
pub fn scan_osc_sequences(bytes: &[u8]) -> Vec<OscEvent> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != 0x1b || bytes[i + 1] != b']' {
            i += 1;
            continue;
        }
        // 找结尾：BEL 或 ESC \。
        let start = i + 2;
        let mut j = start;
        let mut end: Option<usize> = None;
        let mut terminator_len = 0;
        while j < bytes.len() {
            match bytes[j] {
                0x07 => {
                    end = Some(j);
                    terminator_len = 1;
                    break;
                }
                0x1b if j + 1 < bytes.len() && bytes[j + 1] == b'\\' => {
                    end = Some(j);
                    terminator_len = 2;
                    break;
                }
                // 载荷里出现别的 ESC：这条序列坏了，放弃，从该 ESC 重扫。
                0x1b => break,
                _ => j += 1,
            }
        }
        let Some(end) = end else {
            if j < bytes.len() && bytes[j] == 0x1b && j > start {
                i = j;
                continue;
            }
            break; // 未终止，等下一片
        };
        let payload = String::from_utf8_lossy(&bytes[start..end]);
        if payload.starts_with("7;") {
            if let Some(cwd) = parse_osc7(&payload) {
                out.push(OscEvent::Cwd(cwd));
            }
        } else if payload.starts_with("9;") || payload.starts_with("777;") {
            if let Some((title, body)) = parse_osc_notify(&payload) {
                out.push(OscEvent::Notify { title, body });
            }
        }
        i = end + terminator_len;
    }
    out
}

/// 百分号解码（UTF-8）；非法 `%` 原样保留，不报错。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                (Some(hi), Some(lo)) => Some((hi * 16 + lo) as u8),
                _ => None,
            }
        } else {
            None
        };
        if let Some(byte) = decoded {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 编码
// ---------------------------------------------------------------------------

/// 终端可选字符编码（设置页下拉）。
pub const ENCODINGS: [&str; 5] = ["UTF-8", "GBK", "Big5", "Shift_JIS", "ISO-8859-1"];

/// 编码名是否在可选表里（大小写不敏感，但须是表里的正式名，
/// 别名如 `utf8` 不算——存设置时统一存正式名）。
pub fn is_valid_encoding(label: &str) -> bool {
    ENCODINGS.iter().any(|e| e.eq_ignore_ascii_case(label.trim()))
}

/// 把用户/外部给的编码名归一成表里的正式名，别名也认
/// （`utf8`→`UTF-8`、`sjis`→`Shift_JIS`、`latin1`→`ISO-8859-1`）。
/// 不认识返回 None，调用方回退 UTF-8。
pub fn encoding_label(label: &str) -> Option<&'static str> {
    let key = label.trim().to_ascii_lowercase();
    match key.as_str() {
        "utf-8" | "utf8" => Some("UTF-8"),
        "gbk" | "gb2312" | "gb-2312" => Some("GBK"),
        "big5" | "big-5" => Some("Big5"),
        "shift_jis" | "shift-jis" | "sjis" | "shiftjis" => Some("Shift_JIS"),
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" => Some("ISO-8859-1"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// shell 探测
// ---------------------------------------------------------------------------

/// 本平台已知的 shell 候选（名字, 路径），不查存在性，顺序即
/// 设置页展示顺序（默认 shell 在前）。
pub fn shell_candidates_all() -> Vec<(&'static str, &'static str)> {
    #[cfg(target_os = "macos")]
    {
        vec![
            ("zsh", "/bin/zsh"),
            ("bash", "/bin/bash"),
            ("sh", "/bin/sh"),
            ("fish", "/opt/homebrew/bin/fish"),
            ("fish", "/usr/local/bin/fish"),
            ("pwsh", "/opt/homebrew/bin/pwsh"),
            ("pwsh", "/usr/local/bin/pwsh"),
        ]
    }
    #[cfg(target_os = "windows")]
    {
        vec![
            ("PowerShell", r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            ("pwsh", r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ("cmd", r"C:\Windows\System32\cmd.exe"),
            ("Git Bash", r"C:\Program Files\Git\bin\bash.exe"),
            ("Git Bash", r"C:\Program Files (x86)\Git\bin\bash.exe"),
        ]
    }
    #[cfg(target_os = "linux")]
    {
        vec![
            ("bash", "/bin/bash"),
            ("zsh", "/bin/zsh"),
            ("fish", "/usr/bin/fish"),
            ("sh", "/bin/sh"),
            ("dash", "/bin/dash"),
            ("pwsh", "/usr/bin/pwsh"),
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        vec![("sh", "/bin/sh"), ("bash", "/bin/bash"), ("zsh", "/bin/zsh")]
    }
}

/// 从候选里挑出实际存在的（`exists` 注入，方便单测和远端探测）。
/// 同名只保留第一个存在的（如 fish 的两个安装位置）。
pub fn filter_existing(
    candidates: &[(&str, &str)],
    exists: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, path) in candidates {
        if exists(path) && !out.iter().any(|(n, _)| n == name) {
            out.push((name.to_string(), path.to_string()));
        }
    }
    out
}

/// 本机实际存在的 shell 列表（名字, 路径）。
pub fn known_shell_candidates() -> Vec<(String, String)> {
    filter_existing(&shell_candidates_all(), |p| {
        std::path::Path::new(p).exists()
    })
}

// ---------------------------------------------------------------------------
// macOS .app
// ---------------------------------------------------------------------------

/// 把 macOS `.app` 包路径解析成包内可执行文件：
/// `/Applications/Foo.app` → `/Applications/Foo.app/Contents/MacOS/Foo`
/// （尾斜杠、两侧引号都容忍）。不是 `.app` 的路径原样返回
/// （只去两侧空白/引号）。
pub fn resolve_app_executable(path: &str) -> String {
    let trimmed = path.trim().trim_matches(['"', '\'']).trim();
    let trimmed = trimmed.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if let Some(stem_end) = lower.strip_suffix(".app").map(|s| s.len()) {
        let stem = trimmed[..stem_end]
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim();
        if !stem.is_empty() {
            return format!("{trimmed}/Contents/MacOS/{stem}");
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps() {
        assert_eq!(clamp_scrollback(0), 1_000);
        assert_eq!(clamp_scrollback(5_000), 5_000);
        assert_eq!(clamp_scrollback(usize::MAX), 1_000_000);

        assert_eq!(clamp_line_height(0.5), 1.0);
        assert_eq!(clamp_line_height(1.4), 1.4);
        assert_eq!(clamp_line_height(9.0), 2.5);
        assert_eq!(clamp_line_height(f32::NAN), DEFAULT_LINE_HEIGHT);
        assert_eq!(clamp_line_height(f32::INFINITY), 2.5);
        assert_eq!(clamp_line_height(f32::NEG_INFINITY), 1.0);

        assert_eq!(clamp_opacity(0.0), 0.1);
        assert_eq!(clamp_opacity(0.85), 0.85);
        assert_eq!(clamp_opacity(2.0), 1.0);
        assert_eq!(clamp_opacity(f32::NAN), 1.0);
    }

    #[test]
    fn dangerous_hits() {
        for line in [
            "rm -rf /",
            "rm -rf /*",
            "rm -fr ~",
            "rm -rf ~/",
            "rm -rf $HOME",
            "rm -rf ${HOME}/*",
            "sudo rm -rf /",
            "sudo -u root rm -rf /",
            "FOO=1 rm -rf /",
            "env FOO=1 rm -rf /",
            "/bin/rm -rf /",
            "rm -rf --no-preserve-root /",
            "cd /tmp && rm -rf /",
            "echo hi; reboot",
            "ls | xargs echo; shutdown -h now",
            "mkfs.ext4 /dev/sda1",
            "sudo mkfs /dev/nvme0n1",
            "dd if=/dev/zero of=/dev/sda bs=1M",
            "dd if=img.iso of=/dev/rdisk2",
            "shutdown now",
            "reboot",
            "sudo poweroff",
            "halt",
            ":(){ :|:& };:",
            ":(){:|:&};:",
            "bomb(){ bomb|bomb& };bomb",
            "chmod -R 777 /",
            "sudo chmod -R 0777 ~",
            "chown -R nobody /",
            "cat /dev/zero > /dev/sda",
            "echo x >/dev/nvme0n1",
            ": > /dev/sdb",
            "wipefs -a /dev/sda",
            "fdisk /dev/sda",
            "parted /dev/sda mklabel gpt",
            "init 0",
            "telinit 6",
            "kill -9 -1",
            "kill -s KILL -1",
            "find / -delete",
        ] {
            assert!(dangerous_command(line).is_some(), "应命中：{line}");
        }
    }

    #[test]
    fn dangerous_misses() {
        for line in [
            "rm -rf ./build",
            "rm -rf node_modules",
            "rm file.txt",
            "rm -rf /tmp/my-cache",
            "rm -rf ~/Downloads/old",
            "echo reboot",
            "echo \"a; reboot\"",
            "grep shutdown log.txt",
            "ls -la /",
            "dd if=/dev/zero of=disk.img",
            "dd if=a of=/dev/null",
            "echo hi > /dev/null",
            "cmd 2>/dev/null",
            "chmod -R 755 ./dist",
            "chmod 777 script.sh",
            "chown -R me ./project",
            "fdisk -l",
            "parted -l",
            "shutdown -c",
            "init 3",
            "kill -9 1234",
            "kill -1 1234",
            "find . -name '*.tmp' -delete",
            "git reboot-branch",
            "",
            "   ",
        ] {
            assert!(dangerous_command(line).is_none(), "不应命中：{line}");
        }
    }

    #[test]
    fn multiline_paste_rules() {
        assert!(!is_multiline_paste("ls -la"));
        assert!(!is_multiline_paste("ls -la\n"));
        assert!(!is_multiline_paste("ls -la\r\n"));
        assert!(!is_multiline_paste(""));
        assert!(!is_multiline_paste("\n\n"));
        assert!(is_multiline_paste("ls\npwd"));
        assert!(is_multiline_paste("ls\n\npwd"));
        assert!(is_multiline_paste("\nls"));
        assert!(is_multiline_paste("ls\r\npwd"));
        assert!(is_multiline_paste("ls\n   "));
    }

    #[test]
    fn suggest_most_recent_longer() {
        let history: Vec<String> = [
            "git status",
            "cargo test",
            "git commit -m x",
            "git",
            "ls",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // 最近的 git 开头且更长的是 git commit（"git" 本身不算更长）。
        assert_eq!(suggest(&history, "git").as_deref(), Some("git commit -m x"));
        assert_eq!(suggest(&history, "ca").as_deref(), Some("cargo test"));
        assert_eq!(suggest(&history, "g"), None, "少于 2 字符不建议");
        assert_eq!(suggest(&history, "xyz"), None);
        assert_eq!(suggest(&[], "git"), None);
        assert_eq!(suggest(&history, "ls"), None, "等长不算补全");
    }

    #[test]
    fn osc7_parse() {
        assert_eq!(
            parse_osc7("7;file://myhost/Users/me/proj").as_deref(),
            Some("/Users/me/proj")
        );
        assert_eq!(parse_osc7("file:///home/me").as_deref(), Some("/home/me"));
        assert_eq!(
            parse_osc7("7;file://host/Users/me/My%20Docs/%E4%B8%AD%E6%96%87").as_deref(),
            Some("/Users/me/My Docs/中文")
        );
        assert_eq!(
            parse_osc7("7;file:///C:/Users/me").as_deref(),
            Some("C:/Users/me")
        );
        assert_eq!(parse_osc7("7;file://host").as_deref(), None);
        assert_eq!(parse_osc7("7;https://example.com/x").as_deref(), None);
        assert_eq!(parse_osc7("0;window title").as_deref(), None);
    }

    #[test]
    fn osc_notify_parse() {
        assert_eq!(
            parse_osc_notify("9;build done"),
            Some((String::new(), "build done".to_string()))
        );
        assert_eq!(
            parse_osc_notify("777;notify;HapCD;下载完成;共 3 个"),
            Some(("HapCD".to_string(), "下载完成;共 3 个".to_string()))
        );
        assert_eq!(parse_osc_notify("9;4;1;50"), None, "进度条不是通知");
        assert_eq!(parse_osc_notify("9;"), None);
        assert_eq!(parse_osc_notify("777;notify;;"), None);
        assert_eq!(parse_osc_notify("0;title"), None);
    }

    #[test]
    fn osc_scan_raw_bytes() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"hello \x1b]7;file://h/tmp/a%20b\x07world ");
        bytes.extend_from_slice(b"\x1b]0;title\x07"); // 忽略
        bytes.extend_from_slice(b"\x1b]777;notify;T;B\x1b\\");
        bytes.extend_from_slice(b"\x1b]9;done\x07");
        bytes.extend_from_slice(b"\x1b]9;4;1;50\x07"); // 进度，忽略
        bytes.extend_from_slice(b"\x1b]7;file://h/unfinished"); // 未终止，丢弃
        assert_eq!(
            scan_osc_sequences(&bytes),
            vec![
                OscEvent::Cwd("/tmp/a b".to_string()),
                OscEvent::Notify { title: "T".to_string(), body: "B".to_string() },
                OscEvent::Notify { title: String::new(), body: "done".to_string() },
            ]
        );
        assert!(scan_osc_sequences(b"plain output\n").is_empty());
        assert!(scan_osc_sequences(b"").is_empty());
    }

    #[test]
    fn encodings_table() {
        assert_eq!(ENCODINGS, ["UTF-8", "GBK", "Big5", "Shift_JIS", "ISO-8859-1"]);
        for e in ENCODINGS {
            assert!(is_valid_encoding(e));
            assert_eq!(encoding_label(e), Some(e));
        }
        assert!(is_valid_encoding("utf-8"));
        assert!(!is_valid_encoding("utf8"), "别名不算正式名");
        assert!(!is_valid_encoding("KOI8-R"));
        assert_eq!(encoding_label("utf8"), Some("UTF-8"));
        assert_eq!(encoding_label("SJIS"), Some("Shift_JIS"));
        assert_eq!(encoding_label("latin1"), Some("ISO-8859-1"));
        assert_eq!(encoding_label("KOI8-R"), None);
    }

    #[test]
    fn shell_filter_existing_injectable() {
        let candidates = [
            ("zsh", "/bin/zsh"),
            ("fish", "/opt/homebrew/bin/fish"),
            ("fish", "/usr/local/bin/fish"),
            ("pwsh", "/opt/homebrew/bin/pwsh"),
        ];
        let found = filter_existing(&candidates, |p| {
            p == "/bin/zsh" || p == "/usr/local/bin/fish"
        });
        assert_eq!(
            found,
            vec![
                ("zsh".to_string(), "/bin/zsh".to_string()),
                ("fish".to_string(), "/usr/local/bin/fish".to_string()),
            ]
        );
        // 同名两个都存在时只留第一个。
        let both = filter_existing(&candidates, |_| true);
        assert_eq!(both.iter().filter(|(n, _)| n == "fish").count(), 1);
        assert_eq!(both[1].1, "/opt/homebrew/bin/fish");
        // 本平台候选表非空且路径非空。
        assert!(!shell_candidates_all().is_empty());
        assert!(shell_candidates_all().iter().all(|(n, p)| !n.is_empty() && !p.is_empty()));
    }

    #[test]
    fn resolve_app() {
        assert_eq!(
            resolve_app_executable("/Applications/Foo.app"),
            "/Applications/Foo.app/Contents/MacOS/Foo"
        );
        assert_eq!(
            resolve_app_executable("/Applications/Visual Studio Code.app/"),
            "/Applications/Visual Studio Code.app/Contents/MacOS/Visual Studio Code"
        );
        assert_eq!(
            resolve_app_executable("\"/Applications/Foo.app\""),
            "/Applications/Foo.app/Contents/MacOS/Foo"
        );
        assert_eq!(resolve_app_executable("/bin/zsh"), "/bin/zsh");
        assert_eq!(resolve_app_executable("  /usr/bin/fish "), "/usr/bin/fish");
    }
}
