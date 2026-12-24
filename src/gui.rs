//! 图形界面（V4，Iced 0.14）：主界面照迅雷的样子重做的下载管理器。
//!
//! 两栏布局：左边 60px 图标轨（0.6.0，固定不收起：exec 标志 + 导航图标，
//! 悬停出名字，图标竖列居中；底部主题图标（太阳/月亮/跟随系统三态）+ 设置齿轮）+ 内容区
//!（顶部页签：正在下载 / 已完成 / 回收站 / 下载记录；工具条；表格式任务列表：
//! 名称 / 大小 / 状态）。下载进行时总速度读数在下载页底部状态行显示。
//! 创建任务和设置是窗口内遮罩弹窗（stack + opaque，照官方 examples/modal）。
//! 深色/明亮两套主题（内置 Theme::Light/Dark）。
//!
//! 下载跑在 TaskStore 的后台线程（每个任务一个 tokio runtime），进度通过
//! 共享状态回写；界面每 300ms 用 Subscription 发 Tick 读最新状态重画。
//! 直链、.m3u8/.mpd 流媒体、HF 链接都支持，和命令行走同一套引擎。
//! 第二阶段：Telegram 页接真实 grammers 引擎（登录、群/频道、视频列表、
//! 下载队列全是真的）；扩展页还留“迁移中”占位。

use crate::icons::{icon_accent, Icon, icon, icon_colored};
use crate::progress::{fmt_speed, human_size};
use crate::tasks::{eta_text, fmt_eta_secs, task_display_name, GuiTask, TaskStore};
use crate::telegram::{TelegramBridge, TgDialog, TgQueueItem, TgVideo};
use crate::term::session::{SessionControl, TermEvent};
use crate::term::sessions::{
    SessionStatus, TermSession, TermSessionKind, TermSessions, resize_needs_send,
};
use crate::term::sftp::{
    LocalEntry, RemoteEntry, SftpEvent, SftpSession, TransferAnswer, TransferChoice,
    TransferDirection, TransferPhase, TransferProgress, TransferQuestion, TransferQuestionKind,
    TransferSummary, join_remote_path, list_local_dir, remote_parent,
};
use crate::term::ssh::{
    SshAuth, SshConnect, SshConnection, SshPrompt, SshRemainder, self as term_ssh,
};
use crate::term::state::{FONT_SIZE, TermState, cols_rows_for};
use crate::term::theme::{keyword_matches, palette_for, parse_hex_color, TERM_THEMES};
use crate::term::view::{TermCanvasEvent, key_to_bytes, paste_bytes, term_canvas};
use crate::yt;
use iced::keyboard;
use iced::mouse;
use serde::{Deserialize, Serialize};
use shellrs_ssh::{ConnectionPromptReply, ConnectionSecret};
use iced::time::{self, milliseconds};
use iced::widget::{
    button, center, checkbox, column, container, mouse_area, opaque, pick_list, progress_bar,
    row, scrollable, space, stack, text, text_editor, text_input, tooltip,
};
use iced::{Element, Fill, Length, Size, Subscription, Task, Theme};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// 主题色 8 个（照 Gopeed，egui 版 THEME_COLORS 原样搬）：名字 + 亮色版 + 暗色版。
/// 0.10.5 控件统一规格（用户标注：输入框/下拉框大小与框内字体和外面不一致）。
/// 根源是 text_input/pick_list/无字号按钮都吃 iced 默认字号 16，而正文多为
/// 12–13；run_gui 把应用默认字号定为 13，所有未显式设字号的控件与正文
/// 同档，输入类控件内边距再统一为 INPUT_PADDING，高度随之齐平。
const INPUT_TEXT_SIZE: f32 = 13.0;
const INPUT_PADDING: [u16; 2] = [6, 8];

const THEME_COLORS: [(&str, (u8, u8, u8), (u8, u8, u8)); 9] = [
    // 0.9.0：默认强调色换成设计稿的青蓝（原绿退居普通选项语义不变，
    // 已保存的 theme_color=0 直接落到新默认色）。
    ("青蓝", (0x08, 0x91, 0xB2), (0x22, 0xD3, 0xEE)),
    ("绿", (0x79, 0xC4, 0x76), (0xA7, 0xF5, 0xA2)),
    ("红", (0xE5, 0x48, 0x4D), (0xFF, 0x8A, 0x8E)),
    ("玫红", (0xE9, 0x3D, 0x82), (0xFF, 0x8A, 0xB7)),
    ("橙", (0xF7, 0x6B, 0x15), (0xFF, 0xA4, 0x5B)),
    ("青", (0x0C, 0xA6, 0x78), (0x5E, 0xE0, 0xB5)),
    ("蓝", (0x25, 0x63, 0xEB), (0x73, 0xA7, 0xFF)),
    ("琥珀", (0xD9, 0x9A, 0x00), (0xFF, 0xD1, 0x66)),
    ("紫", (0x8B, 0x5C, 0xF6), (0xB7, 0x94, 0xF6)),
];

/// 扩展安装可选的浏览器（照 egui 版 EXT_BROWSERS）。
const EXT_BROWSERS: [&str; 4] = ["Chrome", "Edge", "Chromium", "Firefox"];

/// 主侧栏：0.6.0 起是固定 60px 的图标轨（Navop dock 栏式），永不收起、
/// 不变化——可收起的只有终端页的主机边栏。`sidebar()` 的宽度和
/// `term_area_size` 里算画布尺寸用的必须是同一个数，否则格子数和
/// 画布实际像素对不上、终端文字会被右边界切掉（0.3.0 的 bug）。
const MAIN_SIDEBAR_W: f32 = 52.0;
/// 0.9.0 新 UI：每工具侧栏默认宽（下载/活动/Telegram 用；终端与文件
/// 工具用各自内嵌侧栏，不占这个）。0.9.2 起可拖动调宽（180–360，
/// 设置文件 sidebar_width），这个常量是默认值与回退值。
const TOOL_SIDEBAR_W: f32 = 232.0;
/// 0.9.2 侧栏拖宽的上下限。
const SIDEBAR_MIN_W: f32 = 180.0;
const SIDEBAR_MAX_W: f32 = 360.0;
/// 侧栏右边缘拖动手柄宽（算在 sidebar_width 之内）。
const SIDEBAR_HANDLE_W: f32 = 6.0;

/// 侧栏宽度钳制（拖动与读设置共用）：非有限值回退默认宽。
fn clamp_sidebar_width(w: f32) -> f32 {
    if w.is_finite() {
        w.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W)
    } else {
        TOOL_SIDEBAR_W
    }
}
/// 0.9.0 新 UI：底部状态栏高。
const STATUS_BAR_H: f32 = 27.0;
/// 0.9.0 新 UI：底部活动面板展开高。
const PANEL_H: f32 = 208.0;
/// 终端页左侧主机边栏的默认宽度（0.9.2 起与工具侧栏统一：同一个
/// sidebar_width / sidebar_collapsed 状态，见 `effective_sidebar_width`）。
/// `term_host_sidebar` 的宽度和 `term_area_size` 里算画布尺寸用的
/// 必须是同一个数，否则格子数和画布实际像素对不上、终端文字会被
/// 右边界切掉（0.3.0 的 bug）。收起时宽度按 0 算。
/// 窗口级标题栏的固定高度（0.8.0：36px 全宽一行，横跨 dock + 内容区；
/// 终端页的会话标签栏搬进这里；`term_area_size` 高度公式用它扣顶）。
const TITLE_BAR_H: f32 = 42.0;
/// 终端页底部状态行的固定高度（`term_area_size` 高度公式用它）。
const TERM_STATUS_H: f32 = 18.0;
/// 0.10.3 文件传输面板（终端页下半部）分隔条高与面板高上下限：
/// 拖动调高、持久化到设置 sftp_panel_height；上限还受窗口高钳制
///（画布至少留 SFTP_PANEL_CANVAS_MIN_H，见 effective_sftp_panel_h）。
const SFTP_PANEL_HANDLE_H: f32 = 6.0;
const SFTP_PANEL_MIN_H: f32 = 140.0;
const SFTP_PANEL_MAX_H: f32 = 640.0;
const SFTP_PANEL_CANVAS_MIN_H: f32 = 120.0;
const SFTP_PANEL_DEFAULT_H: f32 = 280.0;

/// 文件传输面板高度钳制（拖动与读设置共用）：非有限值回退默认高。
fn clamp_sftp_panel_height(h: f32) -> f32 {
    if h.is_finite() {
        h.clamp(SFTP_PANEL_MIN_H, SFTP_PANEL_MAX_H)
    } else {
        SFTP_PANEL_DEFAULT_H
    }
}

/// macOS 红绿灯避让宽度：Navop 实测值 `macos_title_bar_content_padding = 88px`
///（红绿灯本身约 64px 宽，88px 留有余量；spike 在用户 Mac 上验证过）。
/// 其他平台没有红绿灯，留 0。
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHT_INSET: f32 = 88.0;
#[cfg(not(target_os = "macos"))]
const TRAFFIC_LIGHT_INSET: f32 = 0.0;

/// 0.8.0 视觉统一（Navop 干净风）：四页共用的小样式。audit 结果：
/// 下载/Telegram/终端页外层 padding 都是 16、主列间距都是 10、行内
/// 间距都是 8、卡片内边距都是 12，只有扩展页写了 12（主列间距和
/// serve 行间距）；页面大标题 Telegram/扩展都是 20、卡片标题都是
/// 14，只有登录表单标题写了 16。统一成下面这套数，各页外层容器和
/// 卡片都用它，免得每页各写一套慢慢走样。功能逻辑一律不动。
const PAGE_PADDING: f32 = 16.0;
/// 页面主列间距（下载/Telegram/终端页本来就是 10，扩展页的 12 改过来）。
const PAGE_SPACING: f32 = 10.0;
/// 行内间距（四页本来就都是 8，扩展页 serve 行的 12 改过来）。
const ROW_SPACING: f32 = 8.0;
/// 卡片内边距（登录表单、扩展页两张卡本来就是 12）。
const CARD_PADDING: f32 = 12.0;
/// 页面大标题字号（Telegram/扩展页本来就是 20；f32，text().size() 只认 f32/u32）。
const PAGE_TITLE_SIZE: f32 = 20.0;
/// 卡片标题字号（扩展页两张卡本来就是 14，登录表单标题的 16 改过来）。
const SECTION_TITLE_SIZE: f32 = 14.0;

/// 剪贴板里的文本是不是下载链接：单行 http(s) 地址，且是视频页面或带可下载后缀。
/// 随便一个网页链接不算（不然复制个 GitHub 链接也会弹创建任务）。照 egui 版。
const DOWNLOAD_EXTS: [&str; 49] = [
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "3gp", "m3u8",
    "mpd", "mp3", "flac", "wav", "aac", "ogg", "m4a", "wma", "ape", "zip", "rar", "7z",
    "tar", "gz", "bz2", "xz", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt",
    "md", "epub", "exe", "msi", "dmg", "pkg", "deb", "rpm", "apk", "iso", "img", "bin",
    "csv",
];

fn looks_like_download_url(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return false;
    }
    let low = t.to_ascii_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return false;
    }
    // 视频页面（YouTube / B 站）没有文件后缀，单独认
    if crate::serve::is_yt_page(t) || low.contains("bilibili.com/video") {
        return true;
    }
    let path = low.split(['?', '#']).next().unwrap_or("");
    let ext = path.rsplit('.').next().unwrap_or("");
    DOWNLOAD_EXTS.contains(&ext)
}

/// 新建框多链接拆分：一行一个，空行跳过、两端空白去掉（SubmitCreate 用它）。
fn split_create_urls(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 折叠/展开工具侧栏的快捷键：Cmd+B（macOS）/ Ctrl+B（Windows/Linux）。
/// 0.9.2 起四工具统一（原来只管终端页主机边栏，状态已合并）。
///
/// 按物理键 `Code::KeyB` 判，不按字符判：Ctrl+B 在 Linux/X11 下逻辑键
/// 是控制字符 `\x02` 而不是 `'b'`，按字符判会漏掉；逻辑键 `b`/`B` 只
/// 是物理键没认出来（`Unidentified`）时的兜底。
/// `Modifiers::command()` 就是“本平台的主修饰键”（macOS 是 ⌘/logo，
/// 其它平台是 Ctrl），所以 mac 上 Ctrl+B 不劫持——要留给终端里的 ^B
///（例如 readline 里光标左移）；Alt 按着时也不触发。
fn is_sidebar_toggle_shortcut(
    key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    physical_key: keyboard::key::Physical,
) -> bool {
    use keyboard::key::{Code, Physical};
    if !modifiers.command() || modifiers.alt() {
        return false;
    }
    if physical_key == Physical::Code(Code::KeyB) {
        return true;
    }
    // 物理键已识别成别的键（例如 KeyA）时，字符兜底不能把它翻过来；
    // 只有物理键没认出来（Unidentified）时才看逻辑字符 b/B。
    if let Physical::Code(_) = physical_key {
        return false;
    }
    matches!(
        key.as_ref(),
        keyboard::Key::Character("b") | keyboard::Key::Character("B")
    )
}

/// 0.9.0 外壳快捷键的物理键判定：物理键优先，物理键没认出来时用逻辑字符兜底
///（与侧栏 Cmd+B 同一套规矩）。返回命中的 Code（只认 K/J/N/V/T/1-4；
/// T 是 0.9.7 新建本地终端，画布侧 is_app_shortcut_key 同步放行不双发）。
fn shell_shortcut_code(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> Option<keyboard::key::Code> {
    use keyboard::key::{Code, Physical};
    if let Physical::Code(c) = physical_key {
        return match c {
            Code::KeyK | Code::KeyJ | Code::KeyN | Code::KeyV | Code::KeyT | Code::Digit1
            | Code::Digit2 | Code::Digit3 | Code::Digit4 => Some(c),
            _ => None,
        };
    }
    match key.as_ref() {
        keyboard::Key::Character("k") | keyboard::Key::Character("K") => Some(Code::KeyK),
        keyboard::Key::Character("j") | keyboard::Key::Character("J") => Some(Code::KeyJ),
        keyboard::Key::Character("n") | keyboard::Key::Character("N") => Some(Code::KeyN),
        keyboard::Key::Character("v") | keyboard::Key::Character("V") => Some(Code::KeyV),
        keyboard::Key::Character("t") | keyboard::Key::Character("T") => Some(Code::KeyT),
        keyboard::Key::Character("1") => Some(Code::Digit1),
        keyboard::Key::Character("2") => Some(Code::Digit2),
        keyboard::Key::Character("3") => Some(Code::Digit3),
        keyboard::Key::Character("4") => Some(Code::Digit4),
        _ => None,
    }
}

/// 0.9.2「?」速查键判定：逻辑字符就是 `?`（Shift+/ 在主流布局下都产出
/// `?`），或物理键 Slash 带 Shift。调用方还要过焦点守卫（终端页画布、
/// 弹窗开着时不触发；文本输入框有焦点时按键被输入框吃掉、到不了这里）。
fn is_help_key(
    key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    physical_key: keyboard::key::Physical,
) -> bool {
    use keyboard::key::{Code, Physical};
    if modifiers.command() || modifiers.alt() || modifiers.control() {
        return false;
    }
    if matches!(key.as_ref(), keyboard::Key::Character("?")) {
        return true;
    }
    modifiers.shift() && physical_key == Physical::Code(Code::Slash)
}

/// 0.9.5 终端输入判定（捕获时刻决定，不是处理时刻）：画布只在
/// `Forward` 时捕获按键并 publish，`update` 收到画布事件就直接转发，
/// 不再拿处理时刻的弹窗/焦点状态二次守卫——旧守卫按处理时刻判，
/// 排队期间状态一变就把已打的键吞掉。
///
/// 判定口径：覆盖层（命令面板/速查/任一弹窗）打开时键归覆盖层
/// （面板输入框照常收字、Esc 关面板），终端不转发，焦点状态保留、
/// 关掉后继续打；不在终端页时画布不可见，不收键；终端页无覆盖层
/// 但焦点在别处（点了侧栏搜索框、或 0.10.3 起点了下半部文件传输
/// 面板——画布对画布外按下会发 Focus(false)）时键归那个控件，
/// 点回画布即恢复。文件面板开着不挡终端输入：画布在上半部照常
/// 可见可打。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermInputDecision {
    Forward,
    Overlay,
    NotFocused,
    NotTerminal,
}

fn term_input_decision(
    on_terminal_page: bool,
    overlay_open: bool,
    focused: bool,
) -> TermInputDecision {
    if overlay_open {
        TermInputDecision::Overlay
    } else if !on_terminal_page {
        TermInputDecision::NotTerminal
    } else if !focused {
        TermInputDecision::NotFocused
    } else {
        TermInputDecision::Forward
    }
}

/// 0.9.2 列表密度三档：紧凑 / 标准 / 宽松。存进设置文件的字符串是
/// compact / standard / comfortable，认不出的值一律按标准档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Density {
    Compact,
    #[default]
    Standard,
    Comfortable,
}

/// 一档密度对应的尺寸：任务行上下内边距、列表行间距、侧栏/列表项上下内边距。
/// 标准档必须与 0.9.0 的数值一致（任务行 [7,12]、列表间距 4、侧栏项 [5,10]；
/// TG 行用 item_pad_y-1 = 4，与 0.9.0 的 [4,8] 一致）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct DensityMetrics {
    row_pad_y: f32,
    list_spacing: f32,
    item_pad_y: f32,
}

fn density_metrics(d: Density) -> DensityMetrics {
    match d {
        Density::Compact => DensityMetrics {
            row_pad_y: 3.0,
            list_spacing: 2.0,
            item_pad_y: 2.0,
        },
        Density::Standard => DensityMetrics {
            row_pad_y: 7.0,
            list_spacing: 4.0,
            item_pad_y: 5.0,
        },
        Density::Comfortable => DensityMetrics {
            row_pad_y: 11.0,
            list_spacing: 6.0,
            item_pad_y: 8.0,
        },
    }
}

fn density_from_setting(s: &str) -> Density {
    match s {
        "compact" => Density::Compact,
        "comfortable" => Density::Comfortable,
        _ => Density::Standard,
    }
}

fn density_setting_value(d: Density) -> &'static str {
    match d {
        Density::Compact => "compact",
        Density::Standard => "standard",
        Density::Comfortable => "comfortable",
    }
}

fn density_label(d: Density) -> &'static str {
    match d {
        Density::Compact => "紧凑",
        Density::Standard => "标准",
        Density::Comfortable => "宽松",
    }
}

/// 任务表排序模式：队列顺序（任务 Vec 顺序 = 下载队列顺序）/
/// 创建时间倒序 / 创建时间正序。
/// 工具栏排序按钮三档轮换。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SortMode {
    #[default]
    Queue,
    CreatedDesc,
    CreatedAsc,
}

impl SortMode {
    fn next(self) -> Self {
        match self {
            SortMode::Queue => SortMode::CreatedDesc,
            SortMode::CreatedDesc => SortMode::CreatedAsc,
            SortMode::CreatedAsc => SortMode::Queue,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortMode::Queue => "队列顺序",
            SortMode::CreatedDesc => "创建时间 ↓",
            SortMode::CreatedAsc => "创建时间 ↑",
        }
    }
}

/// ⌘V 粘贴内容的分类：TG 链接走 TG 入队，视频页面走 yt-dlp 模式，
/// 可下载直链走 HTTP 建任务，其余不处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteKind {
    Tg,
    YtPage,
    Http,
    None,
}

/// 单行粘贴文本分类（纯函数）。判定口径与现有新建下载/剪贴板监听一致：
/// TG 链接认 t.me 形式（与 telegram.rs 的 parse_tg_link 同形状，
/// 这里只做形状判定，真解析在 TG worker 里）；视频页面认
/// serve::is_yt_page 与 B 站视频页；直链认 looks_like_download_url。
/// 磁力/种子 HapCD 不做 BT，一律 None。
fn classify_paste_line(line: &str) -> PasteKind {
    let t = line.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return PasteKind::None;
    }
    let low = t.to_ascii_lowercase();
    // t.me/<用户名>/<id>、t.me/<用户名>/<话题>/<id>、t.me/c/<内部id>/<id>
    if let Some(rest) = low
        .strip_prefix("https://t.me/")
        .or_else(|| low.strip_prefix("http://t.me/"))
        .or_else(|| low.strip_prefix("t.me/"))
    {
        let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
        let last_numeric = parts
            .last()
            .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
        if parts.len() >= 2 && last_numeric && !parts[0].is_empty() {
            return PasteKind::Tg;
        }
        return PasteKind::None;
    }
    if crate::serve::is_yt_page(t) || low.contains("bilibili.com/video") {
        return PasteKind::YtPage;
    }
    if looks_like_download_url(t) {
        return PasteKind::Http;
    }
    PasteKind::None
}

/// 活动轨终端徽标（纯函数）：不在终端工具页且有会话攒了未读活动
///（输出/退出/报错待 drain）时，徽标显示未读会话数；否则沿用
/// 0.9.0 行为显示会话总数。返回 (文案, 是否错误色)，与下载徽标同形。
fn term_rail_badge(unread_sessions: usize, total_sessions: usize, on_terminal: bool) -> Option<(String, bool)> {
    if !on_terminal && unread_sessions > 0 {
        Some((format!("{unread_sessions}"), false))
    } else if total_sessions > 0 {
        Some((format!("{total_sessions}"), false))
    } else {
        None
    }
}

/// 主修饰键的显示名：macOS 是 ⌘，其它平台是 Ctrl（与主机边栏提示同口径）。
fn cmd_key_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    }
}

/// 快捷键速查表（? 弹窗的唯一数据源）：(按键, 说明)。按键里的 `{cmd}`
/// 渲染时换成平台主修饰键名。逐项与代码里真实存在的键对齐：
/// ⌘1/2/4 切工具、⌘3 文件传输面板开关（0.10.3），⌘K/⌘N/⌘V/⌘T/⌘J
/// 走 shell_shortcut_code，⌘B 走
/// is_sidebar_toggle_shortcut，Esc 关面板/速查，? 开速查。
const SHORTCUT_ROWS: &[(&str, &str)] = &[
    ("{cmd}1", "去下载"),
    ("{cmd}2", "去终端"),
    ("{cmd}3", "文件传输面板开关（终端页下半部）"),
    ("{cmd}4", "去活动"),
    ("{cmd}K", "命令面板（动词 dl / ssh / sftp / tg）"),
    ("{cmd}N", "新建下载"),
    ("{cmd}T", "新建本地终端"),
    ("{cmd}V", "粘贴链接直接建任务（TG 链接入 TG 队列）"),
    ("{cmd}J", "底部活动面板开关"),
    ("{cmd}B", "折叠/展开侧栏"),
    ("Esc", "关闭命令面板 / 本速查"),
    ("?", "本速查"),
];

/// 速查表一行按键的最终文案（把 {cmd} 换成平台修饰键名）。
fn shortcut_key_label(template: &str) -> String {
    template.replace("{cmd}", cmd_key_label())
}

/// 折叠按钮的 tooltip：按当前状态换文案；快捷键名按平台写
///（macOS 是 ⌘B，其它平台是 Ctrl+B）。
fn sidebar_toggle_tooltip(collapsed: bool) -> String {
    let key = if cfg!(target_os = "macos") {
        "⌘B"
    } else {
        "Ctrl+B"
    };
    if collapsed {
        format!("展开侧栏 {key}")
    } else {
        format!("折叠侧栏 {key}")
    }
}

/// 0.8.1：全程序统一的悬浮提示样式——白底黑字（照 Warp 的小说明卡片）。
/// 浅色深色主题都用这个：用户原话就是“白底黑字”，不跟随主题变暗。
/// iced 0.14 没有独立的 tooltip::Style，提示浮层就是 container 样式
///（`Tooltip::style` 收 `Fn(&Theme) -> container::Style`，见
/// iced_widget-0.14.2 的 tooltip.rs：Overlay 按这个样式画底色，
/// text_color 继承给浮层里的文字）。
fn tooltip_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(iced::Background::Color(iced::Color::WHITE)),
        text_color: Some(iced::Color::BLACK),
        border: iced::Border {
            color: iced::Color::from_rgb(0.82, 0.82, 0.82),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}


/// 0.8.1：给任意元素包一层统一白底黑字悬浮提示。`tip` 是悬停时显示的
/// 元素（一般是 `text("…").size(12)`，长文案也可以是定宽容器）；
/// 位置照调用方传。
/// 0.9.4 规则：只有纯图标/无文字控件才弹说明窗（rail 图标、×、＋、
/// 折叠、主题色点、无字复选框），带可见文字的控件不弹；
/// 例外是截断文本悬停看全文（TG 标题）。新控件照此判定。
fn tip<'a>(
    content: impl Into<Element<'a, Message>>,
    tip: impl Into<Element<'a, Message>>,
    position: tooltip::Position,
) -> Element<'a, Message> {
    tooltip(content, tip, position)
        .style(tooltip_style)
        .into()
}

/// 0.8.1：`tip` 的简写——提示就是一行 12px 的静态短文案，位置默认在上方。
/// 0.9.4 起只给纯图标/无文字控件用（见 `tip` 上面的规则）。
fn tip_text<'a>(
    content: impl Into<Element<'a, Message>>,
    tip_str: &'a str,
) -> Element<'a, Message> {
    tip(content, text(tip_str).size(12), tooltip::Position::Top)
}

/// 0.7.3：Telegram 视频表的网格线颜色。取卡片底色（extended palette
/// background.weak，和 rounded_box 的底一致），亮底压暗、暗底提亮 0.10，
/// 刚好能看出来、不扎眼。
fn tg_grid_color(theme: &Theme) -> iced::Color {
    let bg = theme.extended_palette().background.weak.color;
    let lum = 0.299 * bg.r + 0.587 * bg.g + 0.114 * bg.b;
    let d = 0.10;
    if lum > 0.5 {
        iced::Color::from_rgb(
            (bg.r - d).max(0.0),
            (bg.g - d).max(0.0),
            (bg.b - d).max(0.0),
        )
    } else {
        iced::Color::from_rgb(
            (bg.r + d).min(1.0),
            (bg.g + d).min(1.0),
            (bg.b + d).min(1.0),
        )
    }
}

/// 0.7.3：网格底样式——只设底色为线色。表格用“底色网格法”：外层容器
/// 和行容器底色是线色，单元格底色是表底色，1px 间距透出线，形成网格。
/// （iced::Border 只有统一宽度，画不出单边框，所以不用 border。）
fn tg_grid_bg_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(iced::Background::Color(tg_grid_color(theme))),
        ..container::Style::default()
    }
}

/// 0.7.3：网格单元格底样式——底色是表底色（background.weak，和卡片底一致）。
fn tg_grid_cell_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(iced::Background::Color(
            theme.extended_palette().background.weak.color,
        )),
        ..container::Style::default()
    }
}

/// 0.7.3：标题单行截断。先把换行/回车折成空格（Telegram 文本可能带换行，
/// 不折会把行撑成多行）；再按 12px 字号估算宽度——ASCII 约 6.5px、其余
/// 字符约 12px；超出 max_width_px 就截断并加 "…"。
/// 返回（显示文本，是否被截断）。宁可多截一个字，也不让它溢出换行。
fn tg_truncate_title(text: &str, max_width_px: f32) -> (String, bool) {
    const ASCII_W: f32 = 6.5;
    const CJK_W: f32 = 12.0;
    const ELLIPSIS_W: f32 = 12.0;
    let single: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let width_of = |s: &str| -> f32 {
        s.chars()
            .map(|c| if c.is_ascii() { ASCII_W } else { CJK_W })
            .sum()
    };
    if width_of(&single) <= max_width_px {
        return (single, false);
    }
    let mut out = String::new();
    let mut w = 0.0;
    for c in single.chars() {
        let cw = if c.is_ascii() { ASCII_W } else { CJK_W };
        if w + cw + ELLIPSIS_W > max_width_px {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    (out, true)
}

pub fn run_gui() -> anyhow::Result<()> {
    iced::application(App::new, App::update, App::view)
        .title("HapCD")
        // 0.10.5：默认字号 16 → 13，未显式设字号的输入框/下拉/按钮/勾选
        // 标签与正文（12–13）同档，不再框大字大（见 INPUT_TEXT_SIZE）。
        .settings(iced::Settings {
            default_text_size: INPUT_TEXT_SIZE.into(),
            ..iced::Settings::default()
        })
        .window(window_settings())
        .subscription(App::subscription)
        .theme(App::theme)
        .run()
        .map_err(|e| anyhow::anyhow!("GUI 启动失败：{}", e))
}

/// 窗口设置（0.8.0，照 spike 验证过的写法）：decorations 保持 true
///（原生窗口：真红绿灯 + 原生圆角；decorations=false 是 0.7.0 被用户
/// 否掉的全无边框路线，绝对不要开）；macOS 再加三行 PlatformSpecific
///（标题栏透明 + 内容区顶到窗口顶），Linux/Windows 上这三行不存在，
/// 布局不受影响。size 1024×768、min_size 640×480 和原来一样。
fn window_settings() -> iced::window::Settings {
    iced::window::Settings {
        size: Size::new(1024.0, 768.0),
        min_size: Some(Size::new(640.0, 480.0)),
        decorations: true,
        // 窗口图标（0.8.11）：Windows 标题栏左上角和任务栏按钮显示 HapCD
        // logo，不设的话 Windows 显示默认图标。解码失败回退 None，不挡启动；
        // macOS 的 Dock 图标走 .app 的 icns，这里设了也不影响。
        icon: iced::window::icon::from_file_data(
            include_bytes!("../assets/icon-256.png"),
            None,
        )
        .ok(),
        #[cfg(target_os = "macos")]
        platform_specific: {
            use iced::window::settings::PlatformSpecific;
            PlatformSpecific {
                title_hidden: true,
                titlebar_transparent: true,
                fullsize_content_view: true,
            }
        },
        ..iced::window::Settings::default()
    }
}

/// 0.10.2：关掉 macOS 原生标题栏双击缩放（用户标注：顶栏隐藏键等
/// 按键双击会让窗口最大化）。
///
/// 根源：fullsize_content_view 下整个顶栏行都落在系统标题栏区内，
/// 按键是自绘的、不是 NSControl，AppKit 分不清按键和空白——命中
/// 视图的 `mouseDownCanMoveWindow` 默认 YES，于是顶栏任意位置双击
/// 都按系统偏好缩放/最小化（等同 Electron 里按钮没设
/// `-webkit-app-region: no-drag`）。我们自己的双击最大化只挂在空白
/// 区 mouse_area 上，按键双击走的是系统那条。
///
/// 修法：给 winit 内容视图的类加一个返回 NO 的
/// `mouseDownCanMoveWindow`（只加在该子类上，不动 NSView 全局）。
/// 之后系统不再把顶栏点击当标题栏拖拽/双击缩放；拖窗与空白双击
/// 最大化走我们自己的 mouse_area（window::drag 是显式
/// performWindowDragWithEvent，不受这个开关影响），照常工作。
/// 非 macOS 无此问题（原生标题栏与内容区分离），空操作。
#[cfg(target_os = "macos")]
fn tune_titlebar_task() -> Task<Message> {
    iced::window::latest().and_then(|id| {
        iced::window::run(id, |window| {
            use iced::window::raw_window_handle::RawWindowHandle;
            if let Ok(handle) = window.window_handle() {
                if let RawWindowHandle::AppKit(appkit) = handle.as_raw() {
                    // SAFETY: ns_view 是 winit 内容视图的活指针，回调在
                    // 主线程执行（iced window::run 保证）；只给它的类
                    // 加一个返回 NO 的方法，不持有指针。
                    unsafe { disable_mouse_down_can_move_window(appkit.ns_view.as_ptr()) };
                }
            }
        })
        .map(|_| Message::TitleBarTuned)
    })
}

#[cfg(not(target_os = "macos"))]
fn tune_titlebar_task() -> Task<Message> {
    // 非 macOS 无原生标题栏双击缩放问题；仍回一发回执消息，
    // 让 TitleBarTuned 在所有平台都有构造点（零 warning）。
    Task::done(Message::TitleBarTuned)
}

/// 给视图的类加 `mouseDownCanMoveWindow -> NO`。类上已有该方法
/// （重复调用）时改实现，保证幂等。只用 libobjc 运行时 FFI，不引
/// 新依赖。
#[cfg(target_os = "macos")]
unsafe fn disable_mouse_down_can_move_window(ns_view: *mut std::ffi::c_void) {
    use std::ffi::{c_char, c_void};
    #[link(name = "objc")]
    extern "C" {
        fn object_getClass(obj: *const c_void) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn class_addMethod(
            cls: *mut c_void,
            name: *mut c_void,
            imp: *const c_void,
            types: *const c_char,
        ) -> bool;
        fn class_getInstanceMethod(cls: *mut c_void, name: *mut c_void) -> *mut c_void;
        fn method_setImplementation(method: *mut c_void, imp: *const c_void) -> *mut c_void;
    }
    extern "C" fn mouse_down_can_move_window_no(
        _this: *mut c_void,
        _cmd: *mut c_void,
    ) -> bool {
        false
    }
    if ns_view.is_null() {
        return;
    }
    let cls = object_getClass(ns_view);
    let sel = sel_registerName(c"mouseDownCanMoveWindow".as_ptr());
    let imp = mouse_down_can_move_window_no as *const c_void;
    // "B@:" = 返回 BOOL、参数 self + _cmd。
    if !class_addMethod(cls, sel, imp, c"B@:".as_ptr()) {
        let method = class_getInstanceMethod(cls, sel);
        if !method.is_null() {
            method_setImplementation(method, imp);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Page {
    #[default]
    Tasks,
    Telegram,
    Extensions,
    Terminal,
    /// 0.9.0：统一活动（下载/TG/SFTP 传输总览）。
    Activity,
}

/// 设置面板的导航页（0.10.0 重做：左分组导航 + 右卡片区，信息架构
/// 学同类终端设置页，代码自写）。分组按用户圈定：外观/终端/SFTP/
/// 关键字高亮四组，外加 HapCD 自有的「下载」分组——旧四页签
///（通用/通知/浏览器插件/高级）整组迁到下载分组下，一项不丢。
/// 快捷键速查不迁入，保持 ? 弹窗现状。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    AppearanceGeneral,
    AppearanceTheme,
    AppearanceBgLight,
    AppearanceBgDark,
    DownloadGeneral,
    DownloadNotify,
    DownloadPlugins,
    DownloadAdvanced,
    TermFont,
    TermInteraction,
    TermSidebar,
    TermLocal,
    Sftp,
    KeywordGeneral,
    KeywordRules,
    KeywordPreview,
}

/// 左导航分组：(分组名, 图标, 子项)。分组标题可折叠，子项选中高亮。
const SETTINGS_GROUPS: &[(&str, Icon, &[(SettingsPage, &str)])] = &[
    (
        "外观",
        Icon::Sun,
        &[
            (SettingsPage::AppearanceGeneral, "常规"),
            (SettingsPage::AppearanceTheme, "主题"),
            (SettingsPage::AppearanceBgLight, "浅色背景图"),
            (SettingsPage::AppearanceBgDark, "深色背景图"),
        ],
    ),
    (
        "下载",
        Icon::Download,
        &[
            (SettingsPage::DownloadGeneral, "通用"),
            (SettingsPage::DownloadNotify, "通知"),
            (SettingsPage::DownloadPlugins, "插件嗅探"),
            (SettingsPage::DownloadAdvanced, "高级"),
        ],
    ),
    (
        "终端",
        Icon::Terminal,
        &[
            (SettingsPage::TermFont, "字体配置"),
            (SettingsPage::TermInteraction, "终端交互"),
            (SettingsPage::TermSidebar, "侧栏功能"),
            (SettingsPage::TermLocal, "本地终端"),
        ],
    ),
    ("SFTP", Icon::FileTransfer, &[(SettingsPage::Sftp, "文件传输")]),
    (
        "关键字高亮",
        Icon::Search,
        &[
            (SettingsPage::KeywordGeneral, "常规"),
            (SettingsPage::KeywordPreview, "预览"),
            (SettingsPage::KeywordRules, "规则"),
        ],
    ),
];

impl SettingsPage {
    /// 右侧页头标题：分组名 · 子项名。
    fn title(self) -> String {
        for (group, _, items) in SETTINGS_GROUPS {
            for (page, label) in *items {
                if *page == self {
                    return format!("{group} · {label}");
                }
            }
        }
        "设置".to_string()
    }
}

/// 终端字号钳制：设置文件手改坏了（0/负数/NaN）回退默认 13，
/// 正常值钳在 9–24，免得格子算出天文数字。
fn clamp_term_font_size(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v.clamp(9.0, 24.0)
    } else {
        FONT_SIZE
    }
}

/// 设置页文字缩放：ui_font_size 以 14 为 1.0 倍，钳在 12–18。
/// 目前只缩放设置页自身（全界面缩放未接，卡片里已注明）。
fn settings_font_scale(ui_font_size: f32) -> f32 {
    let v = if ui_font_size.is_finite() && ui_font_size > 0.0 {
        ui_font_size.clamp(12.0, 18.0)
    } else {
        14.0
    };
    v / 14.0
}

/// SFTP 列表是否显示这个条目：隐藏文件 = 名字以 `.` 开头
///（`.`/`..` 本来就不在列表里，list_local_dir/远程列表都不产出）。
fn sftp_entry_visible(name: &str, show_hidden: bool) -> bool {
    show_hidden || !name.starts_with('.')
}

/// 关键字规则颜色预设（点选，免手输 hex；存的仍是 "#RRGGBB"）。
const KEYWORD_COLOR_PRESETS: &[&str] = &[
    "#FF0000", "#FF8800", "#FFCC00", "#00C853", "#00B0FF", "#2979FF", "#AA00FF", "#FF4081",
];

/// rfd 选文件夹要填回哪个输入框
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickTarget {
    CreateDir,
    SettingsOutDir,
    TgSaveDir,
    /// 设置页终端背景图（选文件，不是选文件夹）。
    SettingsTermBgLight,
    SettingsTermBgDark,
}

/// 创建任务弹窗的表单状态（链接框是多行 text_editor，一行一个链接，照 egui 版）
struct CreateForm {
    urls: text_editor::Content,
    rename: String,
    threads: String,
    limit: String,
    dir: String,
    yt_page: bool,
    direct: bool,
}

impl CreateForm {
    fn fresh(auth: &yt::AppSettings) -> Self {
        Self {
            urls: text_editor::Content::new(),
            rename: String::new(),
            threads: auth.threads.to_string(),
            limit: String::new(),
            dir: auth.out_dir.clone(),
            yt_page: auth.yt_page,
            direct: auth.default_direct,
        }
    }
}

/// Telegram 页的状态（桥 + 登录表单 + 群/视频/队列 + 提示）。
/// 照 egui 版 TgUi 的字段来，桥的事件（TgEvent）每 300ms Tick 里 drain 一次。
struct TgUi {
    bridge: Option<TelegramBridge>,
    bridge_started: bool,     // 点开 Telegram 页时才启动桥（懒启动，不用就不占进程）
    authorized: Option<bool>, // None = 还没问过桥；Some(true/false) = 已登录/未登录
    api_id: String,
    api_hash: String,
    phone: String,
    code: String,
    password: String,
    need_password: bool,
    remember_session: bool,
    save_dir: String,
    proxy_url: String, // TG 连接的 SOCKS5 代理（0.9.2），空 = 直连
    dialogs: Vec<TgDialog>,
    dialogs_loaded: bool,
    selected_group: Option<i64>,
    selected_group_name: String,
    videos: Vec<TgVideo>,
    videos_loaded_for: Option<i64>, // 视频列表是哪个群的（换群要重新拉）
    videos_loading: bool,
    video_sort: TgVideoSort,
    video_sort_desc: bool, // 排序方向：true = ▼ 降序，false = ▲ 升序
    video_search: String,
    video_selected: HashSet<i64>, // 视频列表里勾中的消息 id
    queue: Vec<TgQueueItem>,
    status_line: String, // 底部/顶部那句状态提示（登录失败、桥没起来等原因放这里）
    login_busy: bool,    // 正在发验证码/登录（防连点）
}

impl Default for TgUi {
    fn default() -> Self {
        Self {
            bridge: None,
            bridge_started: false,
            authorized: None,
            api_id: String::new(),
            api_hash: String::new(),
            phone: String::new(),
            code: String::new(),
            password: String::new(),
            need_password: false,
            remember_session: true,
            save_dir: String::new(),
            proxy_url: String::new(),
            dialogs: Vec::new(),
            dialogs_loaded: false,
            selected_group: None,
            selected_group_name: String::new(),
            videos: Vec::new(),
            videos_loaded_for: None,
            videos_loading: false,
            video_sort: TgVideoSort::Size,
            video_sort_desc: true, // 大小默认倒序
            video_search: String::new(),
            video_selected: HashSet::new(),
            queue: Vec::new(),
            status_line: String::new(),
            login_busy: false,
        }
    }
}

/// 视频列表的排序键（点表头切换；点当前键反向）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TgVideoSort {
    Size,
    Date,
    Id,
}

impl TgVideoSort {
    /// 换到这个键时的默认方向（照 egui 版：大小/日期倒序，消息 id 升序）
    fn default_desc(self) -> bool {
        match self {
            TgVideoSort::Size | TgVideoSort::Date => true,
            TgVideoSort::Id => false,
        }
    }
}

/// pick_list 的群选项：按 id 判等，显示群名（TgDialog 没实现 Display/PartialEq，
/// 引擎文件不动，这里包一层）。
#[derive(Debug, Clone, PartialEq)]
struct TgGroupOpt {
    id: i64,
    name: String,
}

impl std::fmt::Display for TgGroupOpt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 下拉菜单与选中标签共用：长群名单行省略号截断（14 字约
        // 190px，240px 宽的下拉框里不折行；全名在视频区标题里）。
        f.write_str(&truncate_chars(&self.name, 14))
    }
}

/// 按字符数截断加省略号（群名/标题等单行展示用）。
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    } else {
        s.to_string()
    }
}

// ---------------------------------------------------------------- 终端（Phase 1 + 0.3.0）
// 终端页的状态：多会话管理器 TermSessions（本地 + SSH 同一个列表，
// 0.3.0）+ 每路 SSH 会话的提问通道与连接信息 + SFTP 双栏面板。
// 会话只在第一次点开终端页时启动（懒启动），事件在 Tick 里 drain。

/// SSH 表单里的认证方式（pick_list 用，要 Display + PartialEq）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SshAuthKind {
    Password,
    Key,
}

impl std::fmt::Display for SshAuthKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SshAuthKind::Password => "密码",
            SshAuthKind::Key => "密钥文件",
        })
    }
}

/// hosts.json 里的一项：只存 host/port/user + 可选的名字，密码和密钥口令一律不存。
/// `name` 是 0.5.0 加的：`#[serde(default)]`，老 hosts.json 没有这个字段也能读，
/// 空名字显示 `user@host:port`。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedHost {
    #[serde(default)]
    name: String,
    host: String,
    port: u16,
    user: String,
}

impl SavedHost {
    /// 边栏和标签用的显示名：有名字用名字，没有就用 `user@host:port`。
    fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            format!("{}@{}:{}", self.user, self.host, self.port)
        } else {
            self.name.clone()
        }
    }
}

/// SSH 连接表单（0.5.0 起只在“新建主机”弹窗里渲染，不再内联在终端页）。
struct SshForm {
    name: String, // 可空：空了就用 user@host 显示，也不在 hosts.json 里留名字
    host: String,
    port: String,
    user: String,
    auth_kind: SshAuthKind,
    password: String, // 密码认证 = 登录密码；密钥认证 = 密钥口令（可空）
    key_path: String,
}

impl Default for SshForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            port: "22".to_string(),
            user: String::new(),
            auth_kind: SshAuthKind::Password,
            password: String::new(),
            key_path: String::new(),
        }
    }
}

/// 一路 SSH 会话在 TermSessions 之外的部分：提问通道（`split` 后留
/// 下的 `SshRemainder`）+ 连接状态（“正在连接…”→收到第一批输出后变
/// “已连接”）。TermSession 只拿走了 I/O 句柄，prompts 和连接信息
/// （SFTP 要的共享 handle + 指纹 + endpoint）都留在这里，按会话 id
/// 挂在 `TermUi::ssh_extras` 里。会话退出/出错时这一项随之删掉。
struct SshExtra {
    remainder: SshRemainder,
    status: String,
}

/// 后台线程（SFTP open / 列目录 / 传输，都是阻塞调用）回 GUI 的结果，
/// 在 Tick 里从通道里 drain。`Opened` 里的 Arc 是为了让列目录和传输
/// 线程也能拿同一份 `SftpSession`（它是 Sync 的）。
enum SftpBgResult {
    Opened(Result<Arc<SftpSession>, String>),
    Listed(Result<Vec<RemoteEntry>, String>),
    TransferDone(Result<TransferSummary, String>),
}

/// SFTP 双栏面板的状态。传输不进下载任务队列（`TaskStore` 是 HTTP
/// 直链/m3u8 引擎，SFTP 走另一套 worker + 断点续传记录）：进度和
/// 传输历史都显示在这个面板里，见 `sftp_poll`。
struct SftpUi {
    session: Option<Arc<SftpSession>>,
    for_session: Option<u64>, // 这路 SFTP 绑的是哪个 SSH 会话 id
    opening: bool,            // open 正在后台线程跑（45 秒超时在里面）
    open_error: Option<String>,
    connected: bool, // 收到过 Connected 事件（home 已拿到）
    home: String,
    local_dir: PathBuf,
    local_entries: Vec<LocalEntry>,
    local_selected: Option<usize>,
    local_error: Option<String>,
    remote_dir: String,
    remote_entries: Vec<RemoteEntry>,
    remote_selected: Option<usize>,
    remote_error: Option<String>,
    remote_loading: bool, // 列目录正在后台线程跑
    progress: Option<TransferProgress>,
    busy: bool, // 一批传输在跑（同一时间只允许一批）
    question: Option<TransferQuestion>, // 等用户回答的 Conflict 等提问
    history: Vec<String>,               // 传输结果，最新的在前，最多留 8 条
    notice: String,
    tx: mpsc::Sender<SftpBgResult>,
    rx: mpsc::Receiver<SftpBgResult>,
}

impl Default for SftpUi {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            session: None,
            for_session: None,
            opening: false,
            open_error: None,
            connected: false,
            home: String::new(),
            local_dir: sftp_default_local_dir(),
            local_entries: Vec::new(),
            local_selected: None,
            local_error: None,
            remote_dir: String::new(),
            remote_entries: Vec::new(),
            remote_selected: None,
            remote_error: None,
            remote_loading: false,
            progress: None,
            busy: false,
            question: None,
            history: Vec::new(),
            notice: String::new(),
            tx,
            rx,
        }
    }
}

/// SFTP 左栏的初始目录：HOME，没有就用当前工作目录。
fn sftp_default_local_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
}

struct TermUi {
    sessions: TermSessions,
    ssh_extras: HashMap<u64, SshExtra>,
    ssh_form: SshForm,
    show_new_host: bool, // “新建主机”弹窗开着（表单只在这里渲染）
    sftp_panel_open: bool,     // 0.10.3：文件传输面板在终端页下半部展开（画布在上半部照常）
    // 0.9.5 终端显式焦点：点画布聚焦、点画布外失焦（侧栏搜索框等）；
    // 进终端页/切会话/新建会话自动聚焦。弹窗/面板打开期间画布不收键
    // 也不改焦点，关掉后焦点还在。焦点为真且无覆盖层时画布在控件树
    // 阶段直接捕获按键，不再走有界订阅通道。
    focused: bool,
    drain_cursor: usize, // 快速排空轮转起点，多会话洪流时轮流优先
    host_search: String, // 主机边栏的搜索框：按名字/主机/用户名过滤显示
    // 正在连接的 SSH 会话 id 集合（0.4.0：原来是单个 Option，同时连
    // 两台时后一个会盖掉前一个，表单的“正在连接”就再也清不掉、也
    // 没法再连第二台；现在每路连接各记各的，互不干扰）。
    connecting_sessions: std::collections::HashSet<u64>,
    hosts: Vec<SavedHost>,
    hosts_loaded: bool, // hosts.json 只读一次（没有文件就当空列表）
    selected_host: Option<usize>, // 主机边栏当前选中的主机（点行只选中高亮，连接走行内按钮）
    prompt: Option<SshPrompt>, // 正在等用户回答的 SSH 提问（弹窗显示）
    prompt_session: Option<u64>, // 这个提问属于哪路 SSH 会话
    prompt_password: String, // Password/Passphrase 弹窗里现填的密码/口令
    sftp: SftpUi,
    status_line: String,
    window_size: Size, // 窗口 resize 事件更新；算 PTY 尺寸的基准
}

impl Default for TermUi {
    fn default() -> Self {
        Self {
            sessions: TermSessions::new(),
            ssh_extras: HashMap::new(),
            ssh_form: SshForm::default(),
            show_new_host: false,
            sftp_panel_open: false,
            focused: true,
            drain_cursor: 0,
            host_search: String::new(),
            connecting_sessions: std::collections::HashSet::new(),
            hosts: Vec::new(),
            hosts_loaded: false,
            selected_host: None,
            prompt: None,
            prompt_session: None,
            prompt_password: String::new(),
            sftp: SftpUi::default(),
            status_line: String::new(),
            // 和 run_gui() 的 window_size(1024x768) 一致，收到第一个
            // resize 事件前就用它算 PTY 尺寸。
            window_size: Size::new(1024.0, 768.0),
        }
    }
}

/// hosts.json 的位置：数据目录 ~/.hapcd/hosts.json。
fn term_hosts_path() -> PathBuf {
    crate::yt::data_dir().join("hosts.json")
}

/// 关掉一个会话之后状态行该写什么：还有会话就反映关完之后当前选中
/// 的那个（`active` = 它的种类 + 生命周期 + 是否还在连接中），一个
/// 不剩就按关掉的种类写一句中性的“已关闭”。纯函数，措辞表可以脱离
/// 真 PTY 单测；措辞和事件 drain 里写状态行的几处保持一致。
fn term_status_after_close(
    closed_was_ssh: bool,
    active: Option<(TermSessionKind, &SessionStatus, bool)>,
) -> String {
    let Some((kind, status, connecting)) = active else {
        return if closed_was_ssh {
            "已断开 SSH 连接。".to_string()
        } else {
            "已关闭终端".to_string()
        };
    };
    let is_ssh = kind == TermSessionKind::Ssh;
    match status {
        SessionStatus::Running => {
            if is_ssh && connecting {
                "正在连接…".to_string()
            } else if is_ssh {
                "SSH 已连接".to_string()
            } else {
                "本地终端运行中".to_string()
            }
        }
        SessionStatus::Exited(code) => match (is_ssh, code) {
            (true, _) => "SSH 会话已结束".to_string(),
            (false, Some(c)) => format!("本地终端已退出（退出码 {c}）"),
            (false, None) => "本地终端已退出".to_string(),
        },
        // 当前会话报错时就把它的错误信息写上（和 drain 收到 Error 时
        // 写的一样），不让状态行停在别的会话留下的“运行中”旧话上。
        SessionStatus::Error(msg) => msg.clone(),
    }
}

/// SshPrompt 各变体都带 request_id，回答时要它。
fn ssh_prompt_request_id(prompt: &SshPrompt) -> u64 {
    match prompt {
        SshPrompt::UnknownHost { request_id, .. }
        | SshPrompt::HostKeyChanged { request_id, .. }
        | SshPrompt::Password { request_id }
        | SshPrompt::Passphrase { request_id, .. } => *request_id,
    }
}

struct App {
    store: TaskStore,
    page: Page,
    search: String,
    sort_mode: SortMode, // 任务表排序：队列顺序（默认）/ 创建时间倒序 / 创建时间正序
    show_create: bool,
    create_form: CreateForm,
    show_settings: bool,
    settings_page: SettingsPage,
    /// 左导航各分组是否折叠（与 SETTINGS_GROUPS 同序）。
    settings_collapsed: [bool; 5],
    settings_draft: yt::AppSettings, // 设置弹窗里正在改的副本，改动立刻同步到仓储
    max_concurrent_text: String,
    threads_text: String,
    max_retries_text: String,
    pick_target: Option<PickTarget>,
    status_line: String,
    tg: TgUi,
    term: TermUi, // 终端页（Phase 1）：本地终端 + SSH 终端
    ext_browser: usize, // 扩展页装扩展时选的浏览器：下标对应 EXT_BROWSERS
    last_clipboard: String,  // 上次看到的剪贴板内容（变了才处理）
    last_clip_check: Instant, // 上次查剪贴板的时间（1 秒查一次）
    clipboard_pending: bool, // 正在等一次剪贴板读的结果（没回来前不重复发）
    detail_task: Option<usize>, // 当前选中的任务 id（点行选中，描边高亮）
    batch_mode: bool,        // 批量选择模式（行首出现复选框）
    selected: HashSet<usize>, // 批量选择的任务 id
    // ---- 0.9.2 侧栏伸缩（四工具统一，持久化到设置文件） ----
    sidebar_collapsed: bool, // 工具侧栏折叠（⌘B / 顶栏按钮）
    sidebar_width: f32,      // 工具侧栏宽度（拖动调宽，180–360）
    sidebar_dragging: bool,  // 正在拖侧栏右边缘
    // ---- 0.9.0 新 UI 外壳状态 ----
    show_panel: bool,         // 底部活动面板开关（⌘J）
    panel_tab: PanelTab,      // 底部面板当前页签
    palette_open: bool,       // ⌘K 命令面板
    palette_query: String,    // 命令面板输入
    dl_filter: DlFilter,      // 下载侧栏状态筛选
    dl_source: DlSource,      // 下载侧栏来源筛选
    task_speed_hist: HashMap<usize, std::collections::VecDeque<f64>>, // 每任务速度历史（火花线）
    total_speed_hist: std::collections::VecDeque<f64>, // 总速度历史（状态栏火花线）
    // ---- 0.9.2 UI 补齐状态 ----
    show_shortcuts: bool,    // ? 快捷键速查弹窗
    titlebar_tuned: bool,    // 0.10.2：macOS 标题栏双击缩放已关（首个 Tick 做一次）
    // ---- 0.10.3 文件传输面板（终端页下半部，拖动调高、持久化） ----
    sftp_panel_h: f32,       // 面板高（140–640，渲染时再按窗口高钳制）
    sftp_panel_dragging: bool, // 正在拖面板上边缘分隔条
    // 0.10.5 跟随系统：系统明暗缓存（启动读一次，Tick 每秒复查）。
    // 此前 is_dark() 每次调用都 spawn `defaults` 子进程（每帧多次），
    // Windows 更是写死深色、根本不读系统——用户标注「跟随系统好像不能」。
    system_dark: bool,
    last_system_check: Instant,
}

/// 0.9.0 下载侧栏状态筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DlFilter {
    #[default]
    All,
    Active,
    Queued,
    Done,
    Error,
    Trash,
}

/// 0.9.0 下载侧栏来源筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DlSource {
    #[default]
    All,
    Http,
    Yt,
    Tg,
}

/// 0.9.0 底部活动面板页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PanelTab {
    #[default]
    Activity,
    Log,
}

/// 0.9.0 活动轨工具（0.10.3 起三个：文件并入终端页下半部，
/// rail 不再有独立「文件」工具）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Downloads,
    Terminal,
    Activity,
}

struct PaletteItem {
    label: String,
    hint: String,
    action: PaletteAction,
}

enum PaletteAction {
    NewDownload,
    GoPage(Page),
    OpenSftpPanel,
    PauseAll,
    ResumeAll,
    Settings,
    Download(String),
    Ssh(String),
    Sftp(String),
    Tg(String),
}

/// 下载侧栏状态筛选是否命中任务。
fn dl_filter_matches(f: DlFilter, t: &GuiTask) -> bool {
    match f {
        DlFilter::All => !t.deleted,
        DlFilter::Active => !t.deleted && t.status == "下载中",
        DlFilter::Queued => !t.deleted && (t.status == "排队" || t.status == "已暂停"),
        DlFilter::Done => !t.deleted && t.status == "完成",
        DlFilter::Error => !t.deleted && t.status == "失败",
        DlFilter::Trash => t.deleted,
    }
}

/// 来源筛选是否命中任务（TG 来源走 Telegram 页，不进 HTTP 表）。
fn dl_source_matches(s: DlSource, t: &GuiTask) -> bool {
    match s {
        DlSource::All => true,
        DlSource::Http => !t.yt_page,
        DlSource::Yt => t.yt_page,
        DlSource::Tg => false,
    }
}

/// 导航按钮样式：选中 = 强底色 + 强调字；未选 = 透明。比 button::primary 的整块强调色更克制。
fn nav_style(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let p = theme.palette();
        let ext = theme.extended_palette();
        let bg = if active {
            ext.background.strong.color
        } else {
            match status {
                button::Status::Hovered | button::Status::Pressed => ext.background.weak.color,
                _ => iced::Color::TRANSPARENT,
            }
        };
        button::Style {
            background: Some(iced::Background::Color(bg)),
            text_color: if active { p.primary } else { p.text },
            border: iced::Border {
                radius: 8.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// 0.9.7 会话标签单容器样式（仿 ShellRS 标签样子，代码自写）：整个
/// 标签一块底色 + 一圈边框 + 圆角，名称与 × 都在容器内，不再是两段
/// 各自带底色的按钮拼接。选中态底色提亮、边框用强背景色；未选中
/// 弱底色、边框弱一档，仍看得出是一个完整标签。
/// 会话标签宽度估算（0.9.9 新标签自动前滚一个标签宽用）：
/// 容器内边距 8 + 标签按钮左内边距 8 + 图标 12 + 间距 6 +
/// 名称（CJK 按 12px、其余 7px）+ 间距 6 + 状态约 36 +
/// × 区 20。估大一点没关系，scrollable 会钳到末尾。
fn session_tab_width_estimate(name: &str) -> f32 {
    let name_w: f32 = name
        .chars()
        .map(|c| if (c as u32) > 0x2E7F { 12.0 } else { 7.0 })
        .sum();
    8.0 + 8.0 + 12.0 + 6.0 + name_w + 6.0 + 36.0 + 20.0
}

fn session_tab_style(active: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme: &Theme| {
        let ext = theme.extended_palette();
        container::Style {
            background: Some(iced::Background::Color(if active {
                ext.background.strong.color
            } else {
                ext.background.weak.color
            })),
            border: iced::Border {
                color: if active {
                    ext.background.strong.color
                } else {
                    ext.background.weak.color
                },
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

/// 标签内按钮样式：底色透明（底色由单容器统一画），悬停才浮一层
/// 弱高亮；文字色选中态用强调色，与旧 nav_style 口径一致。
fn session_tab_button_style(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let p = theme.palette();
        let ext = theme.extended_palette();
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => ext.background.weak.color,
            _ => iced::Color::TRANSPARENT,
        };
        button::Style {
            background: Some(iced::Background::Color(bg)),
            text_color: if active { p.primary } else { p.text },
            border: iced::Border {
                radius: 6.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// 次级按钮样式：弱底色 + 边框 + 主文字（行内操作/工具栏用）。
fn ghost_style(theme: &Theme, status: button::Status) -> button::Style {
    let p = theme.palette();
    let ext = theme.extended_palette();
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => ext.background.strong.color,
        _ => ext.background.weak.color,
    };
    button::Style {
        background: Some(iced::Background::Color(bg)),
        text_color: p.text,
        border: iced::Border {
            // 0.10.5：次级按钮加一圈描边（用户标注「发送验证码没形成按键
            // 样子」：弱底色在浅色卡片上几乎看不见，必须有边框才像按钮）。
            color: ext.background.strong.color,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

/// 分段条：按线程数画段格，已完成段数按总进度近似（引擎不报逐段进度）。
fn segment_strip(t: &GuiTask, pct: f32) -> Element<'static, Message> {
    let segs = t.threads.clamp(1, 32);
    let filled = (pct * segs as f32).round() as usize;
    let mut r = row![].spacing(2);
    for i in 0..segs {
        let on = i < filled;
        r = r.push(
            container(text(""))
                .width(Length::FillPortion(1))
                .height(5)
                .style(move |theme: &Theme| {
                    let p = theme.palette();
                    container::Style {
                        background: Some(iced::Background::Color(if on {
                            p.primary
                        } else {
                            theme.extended_palette().background.strong.color
                        })),
                        border: iced::Border {
                            radius: 2.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                }),
        );
    }
    r.into()
}

/// 速度火花线（canvas 折线）。
fn sparkline(hist: Vec<f64>, height: f32) -> Element<'static, Message> {
    iced::widget::Canvas::new(SparkProgram { hist })
        .width(Fill)
        .height(Length::Fixed(height))
        .into()
}

struct SparkProgram {
    hist: Vec<f64>,
}

impl iced::widget::canvas::Program<Message> for SparkProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        theme: &Theme,
        bounds: iced::Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Vec<iced::widget::canvas::Geometry> {
        use iced::widget::canvas::{Frame, Path, Stroke};
        let mut frame = Frame::new(renderer, bounds.size());
        if self.hist.len() >= 2 {
            let max = self.hist.iter().copied().fold(1.0f64, f64::max);
            let w = bounds.width;
            let h = bounds.height;
            let step = w / (self.hist.len() - 1) as f32;
            let path = Path::new(|b| {
                for (i, v) in self.hist.iter().enumerate() {
                    let x = i as f32 * step;
                    let y = h - (*v / max) as f32 * (h - 2.0) - 1.0;
                    if i == 0 {
                        b.move_to(iced::Point::new(x, y));
                    } else {
                        b.line_to(iced::Point::new(x, y));
                    }
                }
            });
            frame.stroke(
                &path,
                Stroke::default()
                    .with_width(1.6)
                    .with_color(theme.palette().primary),
            );
        }
        vec![frame.into_geometry()]
    }
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    // ---- 0.9.0 新 UI 外壳 ----
    ShellTogglePanel,
    ToggleSidebar,              // 折叠/展开工具侧栏（⌘B / 顶栏按钮，四工具统一）
    SidebarDragStart,           // 按下侧栏右边缘拖动手柄
    SidebarDragMove(f32),       // 拖动中：光标 x（窗口坐标）
    SidebarDragEnd,             // 松手：落盘侧栏宽度
    GlobalMouseRelease,         // 全局左键松开（侧栏拖宽/面板拖高兜底）
    SftpPanelDragStart,         // 按下文件传输面板上边缘分隔条
    SftpPanelDragMove(f32),     // 拖动中：光标 y（窗口坐标）
    SftpPanelDragEnd,           // 松手：落盘面板高度
    PanelTabSet(PanelTab),
    PaletteClose,
    PaletteInput(String),
    PaletteSubmit,
    PalettePick(usize),
    DlFilterSet(DlFilter),
    DlSourceSet(DlSource),
    SelectTask(usize),
    // ---- 0.9.2 UI 补齐 ----
    PasteClipboard(Option<String>), // ⌘V 读到的剪贴板（建任务用）
    TermPasteClipboard(Option<String>), // 终端页 ⌘V 读到的剪贴板（贴进会话）
    HideShortcuts,
    SetDensity(String),
    TermHostSelect(usize), // 主机边栏点行只选中高亮
    Nav(Page),
    Search(String),
    ToggleSort,
    PauseTask(usize),
    ResumeTask(usize),
    RetryTask(usize),
    CancelTask(usize),
    DeleteTask(usize),
    RestoreTask(usize),
    PurgeTask(usize),
    PauseAll,
    ResumeAll,
    ClearTrash,
    ReloadTasks,
    ShowCreate,
    HideCreate,
    CreateUrlsAction(text_editor::Action),
    CreateRename(String),
    CreateDir(String),
    CreateThreads(String),
    CreateLimit(String),
    CreateYtPage(bool),
    CreateDirect(bool),
    SubmitCreate,
    PickFolder(PickTarget),
    FolderPicked(Option<std::path::PathBuf>),
    ShowSettings,
    HideSettings,
    SettingsPage(SettingsPage),
    SettingsGroupToggle(usize), // 左导航分组折叠/展开
    // ---- 0.10.0 设置页新增 ----
    SetLanguage(String),
    SetThemeMode(String), // 应用外观 light/dark/follow（与 ToggleTheme 同一字段）
    SetUiFontSize(f32),
    SetCompactMode(bool), // 紧凑模式开关 -> density compact/standard
    SetTermTheme(bool, String), // (是否深色栏, 主题 id)
    SetTermFontFamily(String),
    SetTermFontSize(f32),
    SetTermBgLight(String),
    SetTermBgDark(String),
    ClearTermBg(bool), // 清除背景图路径 (是否深色)
    SetKeywordHighlightEnabled(bool),
    KeywordAdd,
    KeywordRemove(usize),
    KeywordText(usize, String),
    KeywordColor(usize, String),
    KeywordEnabled(usize, bool),
    SetSftpShowHidden(bool),
    SettingsNewLocalTerminal, // 设置页里直接新建本地终端并切过去
    SettingsOpenSftp,         // 设置页里直接去终端页展开文件传输面板
    SettingsResetSidebarWidth, // 侧栏宽度恢复默认 232
    SetOutDir(String),
    SetDownloadMode(String),
    SetGlobalLimit(String),
    SetMaxConcurrent(String),
    SetThreads(String),
    SetMaxRetries(String),
    SetUserAgent(String),
    SetAutoResume(bool),
    SetAutoClassify(bool),
    SetDesktopNotify(bool),
    SetPlaySound(bool),
    SetServeAutostart(bool),
    SetAutoUnzip(bool),
    SetInfiniteRetry(bool),
    ToggleTheme,
    StartServe,
    StopServe,
    RevealFile(String),
    // ---- 扩展页（第三阶段） ----
    ExtBrowser(usize),
    InstallExtension,
    ExtServeAutostart(bool),
    // ---- 剪贴板监听（第三阶段） ----
    SetClipboardWatch(bool),
    ClipboardText(Option<String>),
    // ---- 主题色（第三阶段） ----
    SetThemeColor(usize),
    // ---- 批量选择（第三阶段） ----
    ToggleBatchMode,
    BatchToggle(usize),
    BatchSelectAll,
    BatchDeleteSelected,
    BatchClearSelection,
    // ---- Telegram（第二阶段） ----
    TgApiId(String),
    TgApiHash(String),
    TgPhone(String),
    TgCode(String),
    TgPassword(String),
    TgRemember(bool),
    TgProxy(String),
    TgApplyProxy,
    TgSendCode,
    TgSignIn,
    TgLogout,
    TgRefreshDialogs,
    TgGroupSelected(TgGroupOpt),
    TgSort(TgVideoSort),
    TgVideoSearch(String),
    TgVideoToggle(i64),
    TgDownloadSelected,
    TgQueueAddSelected,
    TgSelectAll,
    TgClearSelection,
    TgPickSaveDir,
    TgOpenSaveDir,
    TgQueueStart,
    TgQueuePauseAll,
    TgQueueResumeAll,
    TgQueueRetryFailed,
    TgQueueClearCompleted,
    TgQueuePause(i64),
    TgQueueResume(i64),
    TgQueueRetry(i64),
    TgQueueRemove(i64),
    TgQueueReveal(String),
    // ---- 标题栏（0.8.0）：空白处按下拖窗口、双击最大化/还原 ----
    TitleBarDrag,
    TitleBarToggleMaximize,
    // 0.10.2：macOS 标题栏调谐完成回执（空操作，见 tune_titlebar_task）。
    TitleBarTuned,
    // ---- 终端（Phase 1 + 0.3.0 多会话 / SFTP） ----
    TermNewLocal,
    TermSessionSwitch(u64),
    TermSessionClose(u64),
    TermSshName(String),
    TermSshHost(String),
    TermSshPort(String),
    TermSshUser(String),
    TermSshAuthKind(SshAuthKind),
    TermSshPassword(String),
    TermSshKeyPath(String),
    TermSshPickKey,
    TermKeyPicked(Option<std::path::PathBuf>),
    TermSshConnect,
    TermSshDisconnect,
    TermNewHost,      // 打开“新建主机”弹窗（表单清空成默认值）
    TermNewHostCancel, // 关掉“新建主机”弹窗（点遮罩或取消）
    TermHostSearch(String), // 主机边栏搜索框：只过滤显示
    TermSftpToggle,   // 终端页下半部文件传输面板开关（顶栏文件夹键 / ⌘3）
    TermSshSavedConnect(usize), // 直接连上这台已保存主机（新开 SSH 会话标签）
    TermSshSavedDelete(usize),  // 从 hosts.json 里删掉这台主机
    TermPromptTrust,
    TermPromptCancel,
    TermPromptPassword(String),
    TermPromptSubmit,
    TermScroll(i32), // 滚轮滚动的行数：正数 = 往上进历史，负数 = 往下回到底
    // 0.9.5 终端快速排空（约 16ms，只在终端页订阅）：只排终端事件，
    // 回显/终端回写不再等 300ms Tick。Tick 的其余职责不变。
    TermTick,
    // 画布在控件树阶段捕获的终端输入/焦点事件（0.9.5，绕开有界的
    // keyboard::listen 订阅通道，捕获即决定转发，不再按处理时刻守卫）。
    TermCanvas(TermCanvasEvent),
    // IME Commit 的订阅兜底（画布捕获到的走 TermCanvas，捕获后订阅
    // 只收 Ignored、不会双发；画布不在树上时靠这条）。
    TermCommit(String),
    // 订阅通道只剩应用级快捷键（⌘K 等/Esc/?），终端按键不再走这里。
    TermKey(keyboard::Key, keyboard::Modifiers, keyboard::key::Physical),
    TermResize(Size),
    // ---- SFTP 双栏（0.3.0；0.10.3 起在终端页下半部面板里用） ----
    SftpOpen, // 在当前选中的 SSH 会话上打开 SFTP（后台线程）
    SftpDisconnect,
    SftpLocalSelect(usize),
    SftpLocalEnter, // 进选中的本地目录（选中的是目录才有效）
    SftpLocalUp,    // 本地回上级
    SftpLocalRefresh,
    SftpRemoteSelect(usize),
    SftpRemoteEnter, // 进选中的远程目录（后台线程列目录）
    SftpRemoteUp,    // 远程回上级
    SftpRemoteRefresh,
    SftpDownload, // 远程选中项下载到本地当前目录（后台线程）
    SftpUpload,   // 本地选中项上传到远程当前目录（后台线程）
    SftpCancel,   // 取消正在跑的那批传输
    SftpAnswerOverwrite, // Conflict 提问：覆盖
    SftpAnswerSkip,      // 提问：跳过这一项
    SftpAnswerRetry,     // Error 提问：重试
    SftpAnswerRestart,   // InvalidResume 提问：从头重传
    SftpAnswerCancel,    // 提问：取消整批传输
}

impl App {
    fn new() -> Self {
        let store = TaskStore::new();
        let auth = store.auth.clone();
        let app = Self {
            settings_draft: auth.clone(),
            max_concurrent_text: auth.max_concurrent.to_string(),
            threads_text: auth.threads.to_string(),
            max_retries_text: auth.max_retries.to_string(),
            create_form: CreateForm::fresh(&auth),
            store,
            page: Page::Tasks,
            search: String::new(),
            sort_mode: SortMode::Queue,
            show_create: false,
            show_settings: false,
            settings_page: SettingsPage::AppearanceGeneral,
            // 下载组默认折叠：用户圈定的四组先全露出来，下载设置点开分组就有。
            settings_collapsed: [false, true, false, false, false],
            pick_target: None,
            status_line: "就绪：点“创建任务”开始下载。".to_string(),
            tg: TgUi::default(),
            term: TermUi::default(),
            ext_browser: 0,
            last_clipboard: String::new(),
            last_clip_check: Instant::now(),
            clipboard_pending: false,
            detail_task: None,
            batch_mode: false,
            selected: HashSet::new(),
            // 侧栏伸缩状态从设置恢复：新字段 sidebar_collapsed 优先，
            // 老文件没有时回退 0.6.0 的 term_host_sidebar_collapsed。
            sidebar_collapsed: auth
                .sidebar_collapsed
                .unwrap_or(auth.term_host_sidebar_collapsed),
            sidebar_width: clamp_sidebar_width(auth.sidebar_width),
            sidebar_dragging: false,
            show_panel: true,
            panel_tab: PanelTab::Activity,
            palette_open: false,
            palette_query: String::new(),
            dl_filter: DlFilter::All,
            dl_source: DlSource::All,
            task_speed_hist: HashMap::new(),
            total_speed_hist: std::collections::VecDeque::new(),
            show_shortcuts: false,
            titlebar_tuned: false,
            sftp_panel_h: clamp_sftp_panel_height(auth.sftp_panel_height),
            sftp_panel_dragging: false,
            system_dark: system_is_dark(),
            last_system_check: Instant::now(),
        };
        app
    }

    /// 任一弹窗开着（新建/设置/SSH 提问/新建主机/SFTP 提问）。
    fn modal_open(&self) -> bool {
        self.show_create
            || self.show_settings
            || self.term.prompt.is_some()
            || self.term.show_new_host
            || self.term.sftp.question.is_some()
    }

    /// 任一覆盖层开着：弹窗 + 命令面板 + 快捷键速查。覆盖层期间终端
    /// 画布不收键、不改焦点（见 `term_input_decision`）。
    fn overlay_open(&self) -> bool {
        self.modal_open() || self.palette_open || self.show_shortcuts
    }

    /// 画布此刻是否接受终端输入（捕获时刻判定，view 时算好传给画布）。
    fn term_accept_input(&self) -> bool {
        term_input_decision(
            self.page == Page::Terminal,
            self.overlay_open(),
            self.term.focused,
        ) == TermInputDecision::Forward
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs: Vec<Subscription<Message>> = vec![
            time::every(milliseconds(300)).map(|_| Message::Tick),
            // 键盘订阅收窄（0.9.5）：终端按键由画布在控件树阶段捕获
            // publish，不再走这条有界通道（容量 100、try_send 静默丢弃，
            // 快打/洪流时丢字）。这里只留应用级键：命令修饰键组合
            // （⌘K/⌘J/⌘N/⌘V/⌘T/⌘B/⌘1-4，画布对这些不捕获、专程放行）、
            // Esc（关面板/速查）、?（开速查）。文本输入框有焦点时按键被
            // 输入框捕获、到不了这里（listen 只发 Ignored），原生粘贴/
            // 输入不受影响；画布捕获的键同样不会再到这里，不双发。
            keyboard::listen().filter_map(|event| match event {
                keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    physical_key,
                    ..
                } => {
                    let app_key = modifiers.command()
                        || matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                        || is_help_key(&key, modifiers, physical_key);
                    app_key.then_some(Message::TermKey(key, modifiers, physical_key))
                }
                _ => None,
            }),
            // IME Commit 订阅兜底（0.9.5）：画布在树上且聚焦时 Commit
            // 被画布捕获、这里只收 Ignored 所以不会双发；画布不在树上
            // （无会话等）时靠这条转发。iced 0.14 的 canvas Program
            // 无法请求输入法（Action 无此变体），Commit 是否到达取决于
            // 平台 IME 状态，到达了就不再被丢弃。
            iced::event::listen_with(|event, status, _id| match (event, status) {
                (
                    iced::Event::InputMethod(
                        iced::advanced::input_method::Event::Commit(text),
                    ),
                    iced::event::Status::Ignored,
                ) if !text.is_empty() => Some(Message::TermCommit(text)),
                _ => None,
            }),
            // 窗口尺寸：Iced 0.14 的 window::resize_events（(Id, Size)，
            // 主窗口只有一个，Id 不用分）；收到后更新 window_size 并重算 PTY。
            iced::window::resize_events().map(|(_id, size)| Message::TermResize(size)),
        ];
        // 终端快速排空（0.9.5）：终端页可见时约 16ms 一次，只排终端
        // 事件（输出 feed + 回写转发），回显延迟从 ≤300ms 降到一帧量级。
        // 这打破了旧「Tick 唯一 drain」不变量，理由：Tick 是全局维护
        // 节拍（任务泵/持久化/采样），拿它当终端帧节拍必然迟到；终端
        // 事件改走专用快速通道，Tick 其余职责与节拍不动，SFTP/prompts
        // 仍在 Tick 里。单帧解析预算在 term_poll_events 里防洪流饿输入。
        if self.page == Page::Terminal {
            subs.push(time::every(milliseconds(16)).map(|_| Message::TermTick));
        }
        // 侧栏拖宽 / 文件面板拖高进行中：全局收光标移动与左键松开，
        // 拖出控件范围也不丢（0.9.2 侧栏伸缩兜底，0.10.3 面板同理）。
        // listen_with 只收 fn 指针不能捕获，两种拖动各挂一条订阅。
        if self.sidebar_dragging {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::SidebarDragMove(position.x))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::GlobalMouseRelease),
                _ => None,
            }));
        }
        if self.sftp_panel_dragging {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::SftpPanelDragMove(position.y))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::GlobalMouseRelease),
                _ => None,
            }));
        }
        Subscription::batch(subs)
    }

    /// 当前是不是暗色（设置里跟随系统时读系统）
    fn is_dark(&self) -> bool {
        match self.store.auth.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => self.system_dark,
        }
    }

    /// 跟随系统时复查系统明暗（Tick 调用，每秒至多 spawn 一次子进程；
    /// 变了才更新缓存，theme()/view 下一帧自然换色，终端配色由
    /// apply_term_appearance 跟上）。切到跟随系统时立即复查一次，
    /// 不等下一秒。
    fn refresh_system_dark(&mut self, force: bool) {
        if self.store.auth.theme == "light" || self.store.auth.theme == "dark" {
            return;
        }
        if !force && self.last_system_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_system_check = Instant::now();
        self.system_dark = system_is_dark();
    }

    fn theme(&self) -> Theme {
        // 0.9.0「深海工作台」令牌：深色 = 深海军蓝画布 + 青蓝强调；
        // 浅色 = 冷白派生。theme_color 设置继续决定 primary（强调色）。
        let dark = self.is_dark();
        let (name, light, dark_c) =
            THEME_COLORS[self.store.auth.theme_color.min(THEME_COLORS.len() - 1)];
        let (r, g, b) = if dark { dark_c } else { light };
        let primary = iced::Color::from_rgb8(r, g, b);
        let palette = if dark {
            iced::theme::Palette {
                background: iced::Color::from_rgb8(0x0B, 0x0F, 0x1A),
                primary,
                success: iced::Color::from_rgb8(0x34, 0xD3, 0x99),
                warning: iced::Color::from_rgb8(0xFB, 0xBF, 0x24),
                danger: iced::Color::from_rgb8(0xF8, 0x71, 0x71),
                text: iced::Color::from_rgb8(0xED, 0xF2, 0xFB),
            }
        } else {
            iced::theme::Palette {
                background: iced::Color::from_rgb8(0xF4, 0xF7, 0xFC),
                primary,
                success: iced::Color::from_rgb8(0x05, 0x96, 0x69),
                warning: iced::Color::from_rgb8(0xD9, 0x77, 0x06),
                danger: iced::Color::from_rgb8(0xDC, 0x26, 0x26),
                text: iced::Color::from_rgb8(0x0E, 0x17, 0x2B),
            }
        };
        Theme::custom(format!("HapCD-{name}"), palette)
    }

    /// 设置弹窗的改动立刻同步到仓储（Tick 里写回 settings.json），
    /// 并把终端外观（主题配色/关键字规则/字号格子）立刻应用到
    /// 所有会话，不等重开终端。
    fn apply_settings(&mut self) {
        self.store.set_auth(self.settings_draft.clone());
        self.apply_term_appearance();
        self.term_apply_size();
    }

    /// 按当前设置给所有终端会话应用配色 + 关键字规则：明暗决定用
    /// 浅色栏还是深色栏的主题 id。设置变更、主题切换、新会话创建、
    /// Tick（跟随系统时系统明暗变了）都走这里；没变化时
    /// set_palette/set_keyword_rules 自己不 bump 版本、不重画。
    fn apply_term_appearance(&mut self) {
        let dark = self.is_dark();
        let auth = &self.store.auth;
        let id = if dark { &auth.term_theme_dark } else { &auth.term_theme_light };
        let palette = palette_for(id, dark);
        let rules = if auth.keyword_highlight_enabled {
            auth.keyword_rules.clone()
        } else {
            Vec::new()
        };
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.set_palette(palette);
            session.term.set_keyword_rules(rules.clone());
        }
    }

    /// 当前生效的终端字号（设置值钳制后）。
    fn term_font_size(&self) -> f32 {
        clamp_term_font_size(self.store.auth.term_font_size)
    }

    /// 浏览器不允许程序静默装扩展（防恶意软件），所以这里能做的是：
    /// 打开 extension 文件夹 + 打开浏览器的扩展页，并把要点的三步写进日志，装好一次就行。
    /// 照 egui 版 install_extension。
    fn install_extension(&mut self) {
        let browser = EXT_BROWSERS[self.ext_browser];
        // extension 文件夹：可执行文件在 <项目>/target/release/hapcd，扩展在 <项目>/extension
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let mut ext_dir = exe_dir
            .as_ref()
            .and_then(|d| d.parent().and_then(|t| t.parent()).map(|root| root.join("extension")));
        if ext_dir.as_ref().map(|d| !d.join("manifest.json").exists()).unwrap_or(true) {
            let cwd = std::env::current_dir().unwrap_or_default().join("extension");
            if cwd.join("manifest.json").exists() {
                ext_dir = Some(cwd);
            }
        }
        let ext_dir = match ext_dir {
            Some(d) if d.join("manifest.json").exists() => d,
            _ => {
                self.store.log(
                    "找不到 extension 文件夹：在解压出来的 HapCD 文件夹里才有，先确认解压位置。"
                        .to_string(),
                );
                return;
            }
        };
        // 1. 打开文件夹（访达），等下安装时要选它
        open_dir(&ext_dir);
        // 2. 打开浏览器的扩展页
        let (app, page) = match browser {
            "Edge" => ("Microsoft Edge", "edge://extensions"),
            "Chromium" => ("Chromium", "chrome://extensions"),
            "Firefox" => ("Firefox", "about:debugging#/runtime/this-firefox"),
            _ => ("Google Chrome", "chrome://extensions"),
        };
        let opened = open_app_url(app, page);
        if !opened {
            self.store
                .log(format!("没找到 {browser}（没装？），先装浏览器再点安装扩展。"));
            return;
        }
        self.store
            .log(format!("已打开 {browser} 的扩展页和 extension 文件夹。"));
        if browser == "Firefox" {
            self.store.log(
                "Firefox：点“临时载入附加组件”，选文件夹里的 manifest.json；注意 Firefox 重启后临时扩展会消失，要重装一次。"
                    .to_string(),
            );
        } else {
            self.store.log(
                "三步：1. 扩展页右上角打开“开发者模式”；2. 点“加载已解压的扩展程序”，选刚才打开的 extension 文件夹；3. 扩展装好后，打开视频页面播一下，抓到的视频会出现在任务列表里。"
                    .to_string(),
            );
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => {
                // 每 300ms 的维护（原来 egui 每帧做的事）：拉起排队的任务、
                // 失败自动重试、限速桶、任务和设置持久化、底部状态行。
                self.store.pump_queued();
                self.store.pump_auto_retry();
                self.store.ensure_shared_limiter();
                self.store.maybe_save_gui_tasks();
                self.store.save_settings_if_dirty();
                // 底部状态行 = 最后一条日志。但“正在启动嗅探服务…”这句
                // 只在启动瞬间是真的：一旦嗅探服务已经连上（serve_ok），
                // 就别再让它占着状态行，换回“就绪”。
                let serve_ok = *self.store.serve_ok.lock().unwrap();
                if let Some(last) = self.store.log.lock().unwrap().last() {
                    let stale_sniff =
                        serve_ok && last.starts_with("正在启动嗅探服务");
                    if !stale_sniff {
                        self.status_line = last.clone();
                    } else if self.status_line.starts_with("正在启动嗅探服务") {
                        self.status_line = "就绪".to_string();
                    }
                }
                // Telegram 桥的事件也在这里 drain（桥只在点开 Telegram 页时才启动，
                // 没启动时 poll 是空操作；下载跑着时切到别的页也照样更新队列状态）。
                self.tg_poll_events();
                // 终端事件 0.9.5 起走 16ms 快速通道（TermTick，只在终端页
                // 订阅），不再等 Tick；SFTP 事件仍在 Tick 里读。SSH 提问
                // 通道只有 8 个位置，不及时读会堵住连接，不管在哪个页都读。
                if self.page == Page::Terminal {
                    self.sftp_poll();
                }
                self.term_poll_prompts();
                // 跟随系统外观时每秒复查系统明暗（0.10.5），变了
                // theme()/view 换色、终端配色跟上（无变化时空操作）。
                self.refresh_system_dark(false);
                self.apply_term_appearance();
                // 0.9.0：速度历史采样（任务行与状态栏火花线；300ms 一点，留 24 点）。
                {
                    let tasks = self.store.tasks.lock().unwrap();
                    let mut total = 0f64;
                    for t in tasks.iter() {
                        total += t.speed_bps;
                        let hist = self.task_speed_hist.entry(t.id).or_default();
                        hist.push_back(t.speed_bps);
                        while hist.len() > 24 {
                            hist.pop_front();
                        }
                    }
                    self.total_speed_hist.push_back(total);
                    while self.total_speed_hist.len() > 24 {
                        self.total_speed_hist.pop_front();
                    }
                }
                // 0.10.2：首个 Tick 关掉 macOS 原生标题栏双击缩放
                //（顶栏自绘按键双击会误触最大化，见 tune_titlebar_task）。
                if !self.titlebar_tuned {
                    self.titlebar_tuned = true;
                    return tune_titlebar_task();
                }
                // 剪贴板监听：开着时每秒读一次剪贴板（iced 自带 clipboard::read，
                // 不用再加 arboard；上一次读还没回来时不重复发）。
                if self.store.auth.clipboard_watch
                    && !self.clipboard_pending
                    && self.last_clip_check.elapsed() >= Duration::from_secs(1)
                {
                    self.last_clip_check = Instant::now();
                    self.clipboard_pending = true;
                    return iced::clipboard::read().map(Message::ClipboardText);
                }
                Task::none()
            }
            Message::TermTick => {
                // 终端快速排空：只排终端事件（带单帧预算），其余维护
                // 仍归 300ms Tick。
                if self.page == Page::Terminal {
                    self.term_poll_events();
                }
                Task::none()
            }
            Message::TermCanvas(event) => {
                // 画布捕获即决定（捕获时刻已判过焦点/覆盖层/页面），这里
                // 不再按处理时刻状态二次守卫，排队期间开弹窗也不会吞掉
                // 已打的键。应用级快捷键画布不捕获、走 TermKey，不双发。
                match event {
                    TermCanvasEvent::Focus(focused) => {
                        self.term.focused = focused;
                    }
                    TermCanvasEvent::Key {
                        key,
                        modifiers,
                        text,
                        ..
                    } => {
                        if let Some(session) = self.term.sessions.active() {
                            let mode = session.term.mode();
                            if let Some(bytes) =
                                key_to_bytes(&key, modifiers, text.as_deref(), mode)
                            {
                                let _ = session.handle.input.send(bytes);
                                if session.term.display_offset() > 0 {
                                    session.term.scroll_to_bottom();
                                }
                            }
                        }
                    }
                    TermCanvasEvent::Commit(text) => {
                        self.term_send_text(&text);
                    }
                }
                Task::none()
            }
            Message::TermCommit(text) => {
                // 订阅兜底路径没有捕获时刻判定，按当前状态判：只有终端
                // 聚焦且无覆盖层时才转发（文本框的 Commit 被输入框捕获、
                // 到不了这里）。
                if self.term_accept_input() {
                    self.term_send_text(&text);
                }
                Task::none()
            }
            Message::ShellTogglePanel => {
                self.show_panel = !self.show_panel;
                self.term_apply_size();
                Task::none()
            }
            Message::ToggleSidebar => {
                self.toggle_sidebar();
                Task::none()
            }
            Message::SidebarDragStart => {
                self.sidebar_dragging = true;
                Task::none()
            }
            Message::SidebarDragMove(x) => {
                if self.sidebar_dragging {
                    // 侧栏左边缘在活动轨右沿（x = MAIN_SIDEBAR_W）。
                    self.sidebar_width = clamp_sidebar_width(x - MAIN_SIDEBAR_W);
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::SidebarDragEnd => {
                if self.sidebar_dragging {
                    self.sidebar_dragging = false;
                    self.persist_sidebar_state();
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::GlobalMouseRelease => {
                // 拖动兜底：侧栏拖宽 / 面板拖高在手柄外松手也要落盘。
                if self.sidebar_dragging {
                    self.sidebar_dragging = false;
                    self.persist_sidebar_state();
                    self.term_apply_size();
                }
                if self.sftp_panel_dragging {
                    self.sftp_panel_dragging = false;
                    self.persist_sftp_panel_height();
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::SftpPanelDragStart => {
                self.sftp_panel_dragging = true;
                Task::none()
            }
            Message::SftpPanelDragMove(y) => {
                if self.sftp_panel_dragging {
                    // 面板底边在状态行上方：窗口高 − 光标 y − 面板下方
                    // 固定占用（页内间距+状态行+下 padding+状态栏，
                    // 活动面板展开再加 PANEL_H）− 分隔条半高。
                    let below = PAGE_SPACING
                        + TERM_STATUS_H
                        + PAGE_PADDING
                        + STATUS_BAR_H
                        + if self.show_panel { PANEL_H } else { 0.0 };
                    let h = self.term.window_size.height - y - below
                        - SFTP_PANEL_HANDLE_H / 2.0;
                    self.sftp_panel_h = clamp_sftp_panel_height(h);
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::SftpPanelDragEnd => {
                if self.sftp_panel_dragging {
                    self.sftp_panel_dragging = false;
                    self.persist_sftp_panel_height();
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::PanelTabSet(tab) => {
                self.panel_tab = tab;
                self.show_panel = true;
                self.term_apply_size();
                Task::none()
            }
            Message::PaletteClose => {
                self.palette_open = false;
                Task::none()
            }
            Message::PaletteInput(q) => {
                self.palette_query = q;
                Task::none()
            }
            Message::PaletteSubmit => {
                self.palette_run_first();
                Task::none()
            }
            Message::PalettePick(i) => {
                self.palette_run(i);
                Task::none()
            }
            Message::DlFilterSet(f) => {
                self.dl_filter = f;
                Task::none()
            }
            Message::DlSourceSet(s) => {
                self.dl_source = s;
                if s == DlSource::Tg {
                    self.page = Page::Telegram;
                    self.tg_ensure_bridge();
                } else if self.page == Page::Telegram {
                    self.page = Page::Tasks;
                }
                Task::none()
            }
            Message::SelectTask(id) => {
                self.detail_task = Some(id);
                Task::none()
            }
            Message::PasteClipboard(text) => {
                self.paste_create_tasks(text);
                Task::none()
            }
            Message::TermPasteClipboard(text) => {
                // 终端页 ⌘V：按会话当前模式编码粘贴（0.9.5）——程序开了
                // bracketed paste 就包标记、滤 ESC、换行归一 LF，多行
                // 粘贴不再逐行执行；没开保持换行转 CR，但同样滤 ESC。
                if let Some(text) = text {
                    if !text.is_empty() {
                        if let Some(session) = self.term.sessions.active() {
                            let bytes = paste_bytes(&text, session.term.mode());
                            let _ = session.handle.input.send(bytes);
                            if session.term.display_offset() > 0 {
                                session.term.scroll_to_bottom();
                            }
                        }
                    }
                }
                Task::none()
            }
            Message::HideShortcuts => {
                self.show_shortcuts = false;
                Task::none()
            }
            Message::SetDensity(v) => {
                self.settings_draft.density = v;
                self.apply_settings();
                Task::none()
            }
            Message::TermHostSelect(i) => {
                self.term.selected_host = Some(i);
                Task::none()
            }
            Message::Nav(page) => {
                self.page = page;
                if page == Page::Telegram {
                    self.tg_ensure_bridge();
                }
                if page == Page::Terminal {
                    self.term.focused = true;
                    // 照 Telegram 桥的懒启动：第一次点开才读 hosts.json、
                    // 起本地终端；之后切回来不再重起。
                    self.term_ensure_hosts();
                    self.term_ensure_local();
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::Search(q) => {
                self.search = q;
                Task::none()
            }
            Message::ToggleSort => {
                self.sort_mode = self.sort_mode.next();
                Task::none()
            }
            Message::PauseTask(id) => {
                self.store.pause_task(id);
                Task::none()
            }
            Message::ResumeTask(id) => {
                self.store.resume_task(id);
                self.store.pump_queued();
                Task::none()
            }
            Message::RetryTask(id) => {
                self.store.retry_task(id);
                self.store.pump_queued();
                Task::none()
            }
            Message::CancelTask(id) => {
                self.store.cancel_task(id);
                Task::none()
            }
            Message::DeleteTask(id) => {
                self.store.delete_task(id);
                Task::none()
            }
            Message::RestoreTask(id) => {
                self.store.restore_task(id);
                Task::none()
            }
            Message::PurgeTask(id) => {
                self.store.purge_task(id);
                Task::none()
            }
            Message::PauseAll => {
                self.store.pause_all();
                Task::none()
            }
            Message::ResumeAll => {
                self.store.resume_all();
                Task::none()
            }
            Message::ClearTrash => {
                self.store.clear_trash();
                Task::none()
            }
            Message::ReloadTasks => {
                self.store.reload_gui_tasks();
                Task::none()
            }
            Message::ShowCreate => {
                self.create_form = CreateForm::fresh(&self.store.auth);
                self.show_create = true;
                Task::none()
            }
            Message::HideCreate => {
                self.show_create = false;
                Task::none()
            }
            Message::CreateUrlsAction(action) => {
                self.create_form.urls.perform(action);
                Task::none()
            }
            Message::CreateRename(r) => {
                self.create_form.rename = r;
                Task::none()
            }
            Message::CreateDir(d) => {
                self.create_form.dir = d;
                Task::none()
            }
            Message::CreateThreads(t) => {
                self.create_form.threads = t;
                Task::none()
            }
            Message::CreateLimit(l) => {
                self.create_form.limit = l;
                Task::none()
            }
            Message::CreateYtPage(v) => {
                self.create_form.yt_page = v;
                Task::none()
            }
            Message::CreateDirect(v) => {
                self.create_form.direct = v;
                Task::none()
            }
            Message::SubmitCreate => {
                // 多链接：一行一个，各建一个任务；重命名只在只有一个链接时才生效
                //（照 egui 版 start_download_from_form）。
                let urls = split_create_urls(&self.create_form.urls.text());
                if urls.is_empty() {
                    self.store.log("先贴一个链接。".to_string());
                } else {
                    let single = urls.len() == 1;
                    let threads = self
                        .create_form
                        .threads
                        .trim()
                        .parse::<usize>()
                        .unwrap_or(self.store.auth.threads);
                    let rename = self.create_form.rename.clone();
                    let limit = self.create_form.limit.clone();
                    let dir = self.create_form.dir.clone();
                    let yt_page = self.create_form.yt_page;
                    let direct = self.create_form.direct;
                    for url in urls {
                        self.store.create_gui_task(
                            url,
                            if single { rename.clone() } else { String::new() },
                            threads,
                            limit.clone(),
                            dir.clone(),
                            yt_page,
                            String::new(),
                            direct,
                        );
                    }
                    self.create_form = CreateForm::fresh(&self.store.auth);
                    self.show_create = false;
                    self.page = Page::Tasks;
                }
                Task::none()
            }
            Message::PickFolder(target) => {
                self.pick_target = Some(target);
                // 背景图选文件，其余选文件夹；结果都走 FolderPicked。
                if matches!(
                    target,
                    PickTarget::SettingsTermBgLight | PickTarget::SettingsTermBgDark
                ) {
                    Task::perform(
                        rfd::AsyncFileDialog::new()
                            .add_filter("图片", &["png", "jpg", "jpeg", "webp", "gif", "bmp"])
                            .pick_file(),
                        |h| Message::FolderPicked(h.map(|h| h.path().to_path_buf())),
                    )
                } else {
                    Task::perform(
                        rfd::AsyncFileDialog::new().pick_folder(),
                        |h| Message::FolderPicked(h.map(|h| h.path().to_path_buf())),
                    )
                }
            }
            Message::FolderPicked(path) => {
                if let Some(p) = path {
                    let s = p.to_string_lossy().to_string();
                    match self.pick_target.take() {
                        Some(PickTarget::CreateDir) => self.create_form.dir = s,
                        Some(PickTarget::SettingsOutDir) => {
                            self.settings_draft.out_dir = s;
                            self.apply_settings();
                        }
                        Some(PickTarget::SettingsTermBgLight) => {
                            self.settings_draft.term_bg_light = s;
                            self.apply_settings();
                        }
                        Some(PickTarget::SettingsTermBgDark) => {
                            self.settings_draft.term_bg_dark = s;
                            self.apply_settings();
                        }
                        Some(PickTarget::TgSaveDir) => {
                            self.tg.save_dir = s.clone();
                            self.tg_send(serde_json::json!({
                                "cmd": "set_save_dir", "save_dir": s,
                            }));
                        }
                        None => {}
                    }
                } else {
                    self.pick_target = None;
                }
                Task::none()
            }
            Message::ShowSettings => {
                // 每次打开都从当前设置重读一份副本
                self.settings_draft = self.store.auth.clone();
                self.max_concurrent_text = self.settings_draft.max_concurrent.to_string();
                self.threads_text = self.settings_draft.threads.to_string();
                self.max_retries_text = self.settings_draft.max_retries.to_string();
                self.show_settings = true;
                Task::none()
            }
            Message::HideSettings => {
                self.show_settings = false;
                Task::none()
            }
            Message::SettingsPage(page) => {
                self.settings_page = page;
                Task::none()
            }
            Message::SettingsGroupToggle(i) => {
                if let Some(slot) = self.settings_collapsed.get_mut(i) {
                    *slot = !*slot;
                }
                Task::none()
            }
            Message::SetLanguage(v) => {
                self.settings_draft.language = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetThemeMode(v) => {
                self.settings_draft.theme = v;
                self.apply_settings();
                self.refresh_system_dark(true);
                Task::none()
            }
            Message::SetUiFontSize(v) => {
                self.settings_draft.ui_font_size = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetCompactMode(on) => {
                // 紧凑开关与列表密度三档共用 density 字段：开 = compact，
                // 关 = standard（宽松档只能在密度行选，关紧凑不跳宽松）。
                self.settings_draft.density =
                    if on { "compact" } else { "standard" }.to_string();
                self.apply_settings();
                Task::none()
            }
            Message::SetTermTheme(dark, id) => {
                if dark {
                    self.settings_draft.term_theme_dark = id;
                } else {
                    self.settings_draft.term_theme_light = id;
                }
                self.apply_settings();
                Task::none()
            }
            Message::SetTermFontFamily(v) => {
                self.settings_draft.term_font_family = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetTermFontSize(v) => {
                self.settings_draft.term_font_size = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetTermBgLight(v) => {
                self.settings_draft.term_bg_light = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetTermBgDark(v) => {
                self.settings_draft.term_bg_dark = v;
                self.apply_settings();
                Task::none()
            }
            Message::ClearTermBg(dark) => {
                if dark {
                    self.settings_draft.term_bg_dark.clear();
                } else {
                    self.settings_draft.term_bg_light.clear();
                }
                self.apply_settings();
                Task::none()
            }
            Message::SetKeywordHighlightEnabled(v) => {
                self.settings_draft.keyword_highlight_enabled = v;
                self.apply_settings();
                Task::none()
            }
            Message::KeywordAdd => {
                self.settings_draft.keyword_rules.push(yt::KeywordRule {
                    keyword: String::new(),
                    color: KEYWORD_COLOR_PRESETS[0].to_string(),
                    enabled: true,
                });
                self.apply_settings();
                Task::none()
            }
            Message::KeywordRemove(i) => {
                if i < self.settings_draft.keyword_rules.len() {
                    self.settings_draft.keyword_rules.remove(i);
                    self.apply_settings();
                }
                Task::none()
            }
            Message::KeywordText(i, v) => {
                if let Some(rule) = self.settings_draft.keyword_rules.get_mut(i) {
                    rule.keyword = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::KeywordColor(i, v) => {
                if let Some(rule) = self.settings_draft.keyword_rules.get_mut(i) {
                    rule.color = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::KeywordEnabled(i, v) => {
                if let Some(rule) = self.settings_draft.keyword_rules.get_mut(i) {
                    rule.enabled = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::SetSftpShowHidden(v) => {
                self.settings_draft.sftp_show_hidden = v;
                self.apply_settings();
                // 已列出的两栏立刻按新开关重列（远程走后台重列）。
                self.sftp_refresh_local();
                if self.term.sftp.connected {
                    self.sftp_spawn_list();
                }
                Task::none()
            }
            Message::SettingsNewLocalTerminal => {
                self.show_settings = false;
                self.page = Page::Terminal;
                self.term_ensure_hosts();
                self.update(Message::TermNewLocal)
            }
            Message::SettingsOpenSftp => {
                self.show_settings = false;
                self.open_sftp_panel();
                Task::none()
            }
            Message::SettingsResetSidebarWidth => {
                self.sidebar_width = TOOL_SIDEBAR_W;
                self.persist_sidebar_state();
                self.term_apply_size();
                Task::none()
            }
            Message::SetOutDir(d) => {
                self.settings_draft.out_dir = d;
                self.apply_settings();
                Task::none()
            }
            Message::SetDownloadMode(m) => {
                self.settings_draft.download_mode = m;
                self.apply_settings();
                Task::none()
            }
            Message::SetGlobalLimit(l) => {
                self.settings_draft.global_limit = l;
                self.apply_settings();
                Task::none()
            }
            Message::SetMaxConcurrent(t) => {
                self.max_concurrent_text = t.clone();
                if let Ok(n) = t.trim().parse::<usize>() {
                    self.settings_draft.max_concurrent = n.max(1);
                    self.apply_settings();
                }
                Task::none()
            }
            Message::SetThreads(t) => {
                self.threads_text = t.clone();
                if let Ok(n) = t.trim().parse::<usize>() {
                    self.settings_draft.threads = n.clamp(1, 64);
                    self.apply_settings();
                }
                Task::none()
            }
            Message::SetMaxRetries(t) => {
                self.max_retries_text = t.clone();
                if let Ok(n) = t.trim().parse::<usize>() {
                    self.settings_draft.max_retries = n;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::SetUserAgent(u) => {
                self.settings_draft.user_agent = u;
                self.apply_settings();
                Task::none()
            }
            Message::SetAutoResume(v) => {
                self.settings_draft.auto_resume = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetAutoClassify(v) => {
                self.settings_draft.auto_classify = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetDesktopNotify(v) => {
                self.settings_draft.desktop_notify = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetPlaySound(v) => {
                self.settings_draft.play_sound = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetServeAutostart(v) => {
                self.settings_draft.serve_autostart = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetAutoUnzip(v) => {
                self.settings_draft.auto_unzip = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetInfiniteRetry(v) => {
                self.settings_draft.infinite_retry = v;
                self.apply_settings();
                Task::none()
            }
            Message::ToggleTheme => {
                // 0.6.2：三态循环，按 theme 字符串本身轮转（light → dark →
                // follow → light）。跟随系统的值是 "follow"（yt.rs 的
                // default_theme），is_dark() 里非 light/dark 都按跟随系统算。
                // 先把草稿对齐当前设置，免得旧草稿盖掉别处刚改的值。
                self.settings_draft = self.store.auth.clone();
                self.settings_draft.theme = match self.store.auth.theme.as_str() {
                    "light" => "dark".to_string(),
                    "dark" => "follow".to_string(),
                    _ => "light".to_string(),
                };
                self.apply_settings();
                self.refresh_system_dark(true);
                Task::none()
            }
            Message::StartServe => {
                self.store.start_serve();
                Task::none()
            }
            Message::StopServe => {
                self.store.stop_serve();
                Task::none()
            }
            Message::RevealFile(path) => {
                reveal_in_file_manager(std::path::Path::new(&path));
                Task::none()
            }
            // ---- 扩展页（第三阶段） ----
            Message::ExtBrowser(idx) => {
                self.ext_browser = idx;
                Task::none()
            }
            Message::InstallExtension => {
                self.install_extension();
                Task::none()
            }
            Message::ExtServeAutostart(v) => {
                let mut auth = self.store.auth.clone();
                auth.serve_autostart = v;
                self.store.set_auth(auth);
                Task::none()
            }
            // ---- 剪贴板监听（第三阶段） ----
            Message::SetClipboardWatch(v) => {
                self.settings_draft.clipboard_watch = v;
                self.apply_settings();
                Task::none()
            }
            Message::ClipboardText(text) => {
                self.clipboard_pending = false;
                let Some(text) = text else {
                    return Task::none();
                };
                if text == self.last_clipboard {
                    return Task::none();
                }
                self.last_clipboard = text.clone();
                if self.show_create || !looks_like_download_url(&text) {
                    return Task::none();
                }
                let url = text.trim().to_string();
                if self.store.tasks.lock().unwrap().iter().any(|t| t.url == url) {
                    return Task::none();
                }
                self.create_form = CreateForm::fresh(&self.store.auth);
                self.create_form.urls = text_editor::Content::with_text(&url);
                self.show_create = true;
                self.store.log(format!("剪贴板发现下载链接，已打开创建任务：{url}"));
                Task::none()
            }
            // ---- 主题色（第三阶段） ----
            Message::SetThemeColor(idx) => {
                self.settings_draft.theme_color = idx.min(THEME_COLORS.len() - 1);
                self.apply_settings();
                Task::none()
            }
            // ---- 批量选择（第三阶段） ----
            Message::ToggleBatchMode => {
                self.batch_mode = !self.batch_mode;
                if !self.batch_mode {
                    self.selected.clear();
                }
                Task::none()
            }
            Message::BatchToggle(id) => {
                if self.selected.contains(&id) {
                    self.selected.remove(&id);
                } else {
                    self.selected.insert(id);
                }
                Task::none()
            }
            Message::BatchSelectAll => {
                let ids: Vec<usize> = self
                    .store
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|t| self.task_matches_filters(t))
                    .map(|t| t.id)
                    .collect();
                self.selected = ids.into_iter().collect();
                Task::none()
            }
            Message::BatchDeleteSelected => {
                let ids: Vec<usize> = self.selected.iter().copied().collect();
                for id in ids {
                    self.store.delete_task(id);
                }
                self.selected.clear();
                Task::none()
            }
            Message::BatchClearSelection => {
                self.selected.clear();
                Task::none()
            }
            // ---- Telegram ----
            Message::TgApiId(v) => {
                self.tg.api_id = v;
                Task::none()
            }
            Message::TgApiHash(v) => {
                self.tg.api_hash = v;
                Task::none()
            }
            Message::TgPhone(v) => {
                self.tg.phone = v;
                Task::none()
            }
            Message::TgCode(v) => {
                self.tg.code = v;
                Task::none()
            }
            Message::TgPassword(v) => {
                self.tg.password = v;
                Task::none()
            }
            Message::TgRemember(v) => {
                self.tg.remember_session = v;
                // 照 egui 版：勾选一变就把配置存回去（先把要用的值取出来再发，
                // 免得借着 self.tg 又要 &mut self）
                let api_id = self.tg.api_id.trim().to_string();
                let api_hash = self.tg.api_hash.trim().to_string();
                let phone = self.tg.phone.trim().to_string();
                let save_dir = self.tg.save_dir.clone();
                let proxy_url = self.tg.proxy_url.trim().to_string();
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": v,
                    "proxy_url": proxy_url,
                }));
                Task::none()
            }
            Message::TgProxy(v) => {
                self.tg.proxy_url = v;
                Task::none()
            }
            Message::TgApplyProxy => {
                // 已登录状态下改代理：存配置（代理变了桥会断开旧客户端）+
                // 立刻刷新群列表，用新代理重连验证
                let api_id = self.tg.api_id.trim().to_string();
                let api_hash = self.tg.api_hash.trim().to_string();
                let phone = self.tg.phone.trim().to_string();
                let save_dir = self.tg.save_dir.clone();
                let remember = self.tg.remember_session;
                let proxy_url = self.tg.proxy_url.trim().to_string();
                // 0.10.5：未登录时只落盘、登录时生效，不发 list_dialogs
                // （没登录刷新群列表只会报错）；已登录才重连验证。
                let logged_in = self.tg.authorized == Some(true);
                self.tg.status_line = if logged_in {
                    "代理已保存，正在用新代理重新连接…".to_string()
                } else {
                    "代理已保存，登录时生效。".to_string()
                };
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": remember,
                    "proxy_url": proxy_url,
                }));
                if logged_in {
                    self.tg_send(serde_json::json!({"cmd": "list_dialogs"}));
                }
                Task::none()
            }
            Message::TgSendCode => {
                // 照 egui 版：先存配置（api_id/api_hash 变了才清登录态），再发验证码
                let api_id = self.tg.api_id.trim().to_string();
                let api_hash = self.tg.api_hash.trim().to_string();
                let phone = self.tg.phone.trim().to_string();
                let save_dir = self.tg.save_dir.clone();
                let remember = self.tg.remember_session;
                let proxy_url = self.tg.proxy_url.trim().to_string();
                self.tg.login_busy = true;
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": remember,
                    "proxy_url": proxy_url,
                }));
                self.tg_send(serde_json::json!({"cmd": "send_code", "phone": phone}));
                Task::none()
            }
            Message::TgSignIn => {
                let api_id = self.tg.api_id.trim().to_string();
                let api_hash = self.tg.api_hash.trim().to_string();
                let phone = self.tg.phone.trim().to_string();
                let code = self.tg.code.trim().to_string();
                let password = self.tg.password.clone();
                let save_dir = self.tg.save_dir.clone();
                let remember = self.tg.remember_session;
                let proxy_url = self.tg.proxy_url.trim().to_string();
                self.tg.login_busy = true;
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": remember,
                    "proxy_url": proxy_url,
                }));
                self.tg_send(serde_json::json!({
                    "cmd": "sign_in", "phone": phone, "code": code, "password": password,
                }));
                Task::none()
            }
            Message::TgLogout => {
                self.tg_send(serde_json::json!({"cmd": "logout"}));
                self.tg.authorized = Some(false);
                self.tg.dialogs.clear();
                self.tg.dialogs_loaded = false;
                self.tg.selected_group = None;
                self.tg.selected_group_name.clear();
                self.tg.videos.clear();
                self.tg.videos_loaded_for = None;
                Task::none()
            }
            Message::TgRefreshDialogs => {
                self.tg_send(serde_json::json!({"cmd": "list_dialogs"}));
                Task::none()
            }
            Message::TgGroupSelected(opt) => {
                self.tg.selected_group = Some(opt.id);
                self.tg.selected_group_name = opt.name;
                self.tg.videos_loading = true;
                self.tg.videos_loaded_for = None;
                self.tg_send(serde_json::json!({"cmd": "list_videos", "group_id": opt.id}));
                Task::none()
            }
            Message::TgSort(key) => {
                if self.tg.video_sort == key {
                    // 点当前键：反向
                    self.tg.video_sort_desc = !self.tg.video_sort_desc;
                } else {
                    self.tg.video_sort = key;
                    self.tg.video_sort_desc = key.default_desc();
                }
                Task::none()
            }
            Message::TgVideoSearch(q) => {
                self.tg.video_search = q;
                Task::none()
            }
            Message::TgVideoToggle(id) => {
                if self.tg.video_selected.contains(&id) {
                    self.tg.video_selected.remove(&id);
                } else {
                    self.tg.video_selected.insert(id);
                }
                Task::none()
            }
            Message::TgDownloadSelected => {
                let vids = self.tg_selected_videos_json();
                self.tg.video_selected.clear();
                if !vids.is_empty() {
                    self.tg_send(serde_json::json!({"cmd": "queue_add", "videos": vids}));
                    self.tg_send(serde_json::json!({"cmd": "queue_start"}));
                }
                Task::none()
            }
            Message::TgQueueAddSelected => {
                let vids = self.tg_selected_videos_json();
                self.tg.video_selected.clear();
                if !vids.is_empty() {
                    self.tg_send(serde_json::json!({"cmd": "queue_add", "videos": vids}));
                }
                Task::none()
            }
            Message::TgSelectAll => {
                let ids: Vec<i64> = self
                    .tg_visible_videos()
                    .iter()
                    .map(|v| v.msg_id)
                    .collect();
                self.tg.video_selected = ids.into_iter().collect();
                Task::none()
            }
            Message::TgClearSelection => {
                self.tg.video_selected.clear();
                Task::none()
            }
            Message::TgPickSaveDir => {
                self.pick_target = Some(PickTarget::TgSaveDir);
                Task::perform(
                    rfd::AsyncFileDialog::new().pick_folder(),
                    |h| Message::FolderPicked(h.map(|h| h.path().to_path_buf())),
                )
            }
            Message::TgOpenSaveDir => {
                let dir = if self.tg.save_dir.is_empty() {
                    crate::yt::home_dir().join("Desktop")
                } else {
                    std::path::PathBuf::from(&self.tg.save_dir)
                };
                open_dir(&dir);
                Task::none()
            }
            Message::TgQueueStart => {
                self.tg_send(serde_json::json!({"cmd": "queue_start"}));
                Task::none()
            }
            Message::TgQueuePauseAll => {
                for q in self.tg.queue.clone() {
                    if q.status == "下载中" || q.status == "等待中" {
                        self.tg_send(
                            serde_json::json!({"cmd": "queue_pause", "msg_id": q.msg_id}),
                        );
                    }
                }
                Task::none()
            }
            Message::TgQueueResumeAll => {
                for q in self.tg.queue.clone() {
                    if q.status == "已暂停" || q.status == "失败" {
                        self.tg_send(
                            serde_json::json!({"cmd": "queue_resume", "msg_id": q.msg_id}),
                        );
                    }
                }
                Task::none()
            }
            Message::TgQueueRetryFailed => {
                for q in self.tg.queue.clone() {
                    if q.status == "失败" {
                        self.tg_send(
                            serde_json::json!({"cmd": "queue_retry", "msg_id": q.msg_id}),
                        );
                    }
                }
                Task::none()
            }
            Message::TgQueueClearCompleted => {
                self.tg_send(serde_json::json!({"cmd": "queue_clear_completed"}));
                Task::none()
            }
            Message::TgQueuePause(id) => {
                self.tg_send(serde_json::json!({"cmd": "queue_pause", "msg_id": id}));
                Task::none()
            }
            Message::TgQueueResume(id) => {
                self.tg_send(serde_json::json!({"cmd": "queue_resume", "msg_id": id}));
                Task::none()
            }
            Message::TgQueueRetry(id) => {
                self.tg_send(serde_json::json!({"cmd": "queue_retry", "msg_id": id}));
                Task::none()
            }
            Message::TgQueueRemove(id) => {
                self.tg_send(serde_json::json!({"cmd": "queue_remove", "msg_id": id}));
                Task::none()
            }
            Message::TgQueueReveal(path) => {
                reveal_in_file_manager(std::path::Path::new(&path));
                Task::none()
            }
            // ---- 终端（Phase 1） ----
            Message::TermSftpToggle => {
                // 0.10.3：下半部面板开关。展开时按当前 SSH 会话开
                // SFTP（没连上只显示门提示）；收起后焦点回画布。
                // 画布高度变了，PTY 格子跟着重算。
                self.term.sftp_panel_open = !self.term.sftp_panel_open;
                if self.term.sftp_panel_open {
                    self.sftp_rebind_if_needed();
                } else {
                    self.term.focused = true;
                }
                self.term_apply_size();
                Task::none()
            }
            Message::TermNewLocal => {
                // 只新增一个本地终端，不关已有的（0.3.0 多会话）。
                // spawn 失败（没有 PTY / 没有 shell）时报中文错。
                let (cols, rows) = self.term_size();
                let spawned = match self.term.sessions.spawn_local(cols as u32, rows as u32) {
                    Ok(_) => {
                        self.term.status_line = "已新建本地终端".to_string();
                        true
                    }
                    Err(e) => {
                        self.term.status_line = format!("新建终端失败：{e}");
                        false
                    }
                };
                self.apply_term_appearance();
                if spawned {
                    // 面板开着时新会话成了活动会话：SFTP 跟活动会话
                    // 走，绑的不是这路就重绑（本地会话只显示门提示）。
                    self.sftp_rebind_if_needed();
                }
                self.term_apply_size();
                if spawned {
                    self.term.focused = true;
                    self.term_tabs_scroll_one_tab()
                } else {
                    Task::none()
                }
            }
            Message::TermSessionSwitch(id) => {
                self.term.sessions.switch(id);
                self.term.focused = true;
                // 刚切出来的会话按当前窗口尺寸对齐一次格子（窗口可能
                // 在别的页签时变过，虽然 resize 事件一般已经对齐过）。
                let (cols, rows) = self.term_size();
                if let Some(session) = self.term.sessions.get_mut(id) {
                    session.term.resize(cols, rows);
                    // 尺寸没变不下发（0.9.5 去重，与 term_apply_size 同口径）。
                    if resize_needs_send(
                        session.last_sent_size,
                        cols as u32,
                        rows as u32,
                    ) {
                        session.last_sent_size = Some((cols as u32, rows as u32));
                        let _ = session.handle.control.send(SessionControl::Resize {
                            cols: cols as u32,
                            rows: rows as u32,
                        });
                    }
                }
                // 文件面板开着时切了会话：SFTP 跟当前选中的 SSH 会话
                // 走，绑的不是这路就先断开、再对这路试着开一次。
                if self.term.sftp_panel_open && self.term.sftp.for_session != Some(id) {
                    self.sftp_shutdown();
                    self.sftp_maybe_open();
                }
                Task::none()
            }
            Message::TermSessionClose(id) => {
                self.term_close_session(id);
                Task::none()
            }
            Message::TermSshName(v) => {
                self.term.ssh_form.name = v;
                Task::none()
            }
            Message::TermSshHost(v) => {
                self.term.ssh_form.host = v;
                Task::none()
            }
            Message::TermSshPort(v) => {
                self.term.ssh_form.port = v;
                Task::none()
            }
            Message::TermSshUser(v) => {
                self.term.ssh_form.user = v;
                Task::none()
            }
            Message::TermSshAuthKind(k) => {
                self.term.ssh_form.auth_kind = k;
                Task::none()
            }
            Message::TermSshPassword(v) => {
                self.term.ssh_form.password = v;
                Task::none()
            }
            Message::TermSshKeyPath(v) => {
                self.term.ssh_form.key_path = v;
                Task::none()
            }
            Message::TermSshPickKey => Task::perform(
                rfd::AsyncFileDialog::new().pick_file(),
                |h| Message::TermKeyPicked(h.map(|h| h.path().to_path_buf())),
            ),
            Message::TermKeyPicked(path) => {
                if let Some(p) = path {
                    self.term.ssh_form.key_path = p.to_string_lossy().to_string();
                }
                Task::none()
            }
            Message::TermSshConnect => {
                self.term_ssh_connect();
                self.term_tabs_scroll_one_tab()
            }
            Message::TermSshDisconnect => {
                // 断开当前选中的 SSH 会话（和列表里的 × 一样走 close）。
                let active_is_ssh = self
                    .term
                    .sessions
                    .active_id
                    .and_then(|id| self.term.sessions.get(id))
                    .is_some_and(|s| s.kind == TermSessionKind::Ssh);
                if active_is_ssh {
                    if let Some(active) = self.term.sessions.active_id {
                        self.term_close_session(active);
                        self.term.status_line = "已断开 SSH 连接。".to_string();
                    }
                }
                Task::none()
            }
            Message::TitleBarDrag => {
                // 标题栏空白处按下：拖窗口（spike 验证过的写法；iced 0.14
                // 没有 window::Id::PRIMARY，走 window::latest()）。
                iced::window::latest().and_then(iced::window::drag)
            }
            Message::TitleBarToggleMaximize => {
                // 标题栏空白处双击：最大化/还原（我们自己的 mouse_area，
                // 只在空白区；按键区双击不走这里，macOS 原生那条已在
                // 首个 Tick 关掉，见 tune_titlebar_task）。
                iced::window::latest().and_then(iced::window::toggle_maximize)
            }
            Message::TitleBarTuned => Task::none(),
            Message::TermNewHost => {
                self.term.ssh_form = SshForm::default();
                self.term.show_new_host = true;
                Task::none()
            }
            Message::TermNewHostCancel => {
                self.term.show_new_host = false;
                Task::none()
            }
            Message::TermHostSearch(v) => {
                self.term.host_search = v;
                Task::none()
            }
            Message::TermSshSavedConnect(i) => {
                // 直接连上这台已保存主机：填进表单（名字也带上，标签就用它）
                // 再走正常连接流程，新开一路 SSH 会话标签，不顶掉已有的。
                self.term.selected_host = Some(i);
                if let Some(h) = self.term.hosts.get(i).cloned() {
                    self.term.ssh_form.name = h.name;
                    self.term.ssh_form.host = h.host;
                    self.term.ssh_form.port = h.port.to_string();
                    self.term.ssh_form.user = h.user;
                    self.term_ssh_connect();
                    self.term_tabs_scroll_one_tab()
                } else {
                    Task::none()
                }
            }
            Message::TermSshSavedDelete(i) => {
                if i < self.term.hosts.len() {
                    self.term.hosts.remove(i);
                    // 选中下标跟着调整：删的是选中项就清掉，删的是它前面的就前移一位。
                    self.term.selected_host = match self.term.selected_host {
                        Some(s) if s == i => None,
                        Some(s) if s > i => Some(s - 1),
                        other => other,
                    };
                    self.term_save_hosts();
                    self.term.status_line = "已删除这台已保存主机。".to_string();
                }
                Task::none()
            }
            Message::TermPromptTrust => {
                self.term_answer_prompt(ConnectionPromptReply::TrustAndSave);
                Task::none()
            }
            Message::TermPromptCancel => {
                self.term_answer_prompt(ConnectionPromptReply::Cancel);
                Task::none()
            }
            Message::TermPromptPassword(v) => {
                self.term.prompt_password = v;
                Task::none()
            }
            Message::TermPromptSubmit => {
                let pw = std::mem::take(&mut self.term.prompt_password);
                self.term_answer_prompt(ConnectionPromptReply::Answers(vec![
                    ConnectionSecret::new(pw),
                ]));
                Task::none()
            }
            Message::TermScroll(delta) => {
                // 滚轮只滚当前选中的会话（canvas 包在 mouse_area 里，
                // 看得见的那个才收得到滚轮事件；0.10.3 面板开着时
                // 画布在上半部照常可见，滚轮照常滚历史）。
                if delta != 0 {
                    if let Some(term) = self.term.sessions.active_term() {
                        term.scroll_lines(delta);
                    }
                }
                Task::none()
            }
            Message::TermKey(key, modifiers, physical_key) => {
                // Cmd+B（macOS）/ Ctrl+B（Windows/Linux）先拦下来收放
                // 主机边栏，不往终端里发字符；只在终端页、没有任何弹窗
                // 打开时才响应。文本输入框有焦点时按键本来就被输入框
                // 吃掉、到不了这里（和下面转发给终端同一套机制），所以
                // 在搜索框 / 新建主机弹窗里按 Cmd+B 不会误触发。
                let modal_open = self.modal_open();
                // 守卫收窄（0.9.5）：这条订阅路径只剩应用级键。命令面板
                // 开着时只吞其专属键（Esc 关面板，其余应用快捷键不穿透
                // 覆盖层）；字符键由面板输入框收、根本到不了这里，终端
                // 按键画布在覆盖层期间不捕获，所以不存在「守卫吞终端键」
                // ——关掉面板后焦点还在终端，接着打即可。
                if self.palette_open {
                    if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape)) {
                        self.palette_open = false;
                    }
                    return Task::none();
                }
                // 速查开着时同理：只吞专属键 Esc/? 关闭，其余应用快捷键
                // 不穿透；终端键不经这条路径。
                if self.show_shortcuts {
                    if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                        || is_help_key(&key, modifiers, physical_key)
                    {
                        self.show_shortcuts = false;
                    }
                    return Task::none();
                }
                // ⌘K/⌘J/⌘N/⌘V/⌘T/⌘1-4：阻塞弹窗（SSH 提问/SFTP 提问）开着时不响应。
                // 焦点守卫靠 keyboard::listen() 的 Ignored 语义：文本输入框
                // （含 text_editor）有焦点时按键被输入框吃掉、到不了这里，
                // 所以 ⌘V 在搜索框/TG 登录字段/新建表单里仍是原生粘贴，
                // ? 在输入框里仍是正常输入。
                let blocking = self.term.prompt.is_some() || self.term.sftp.question.is_some();
                if !blocking && modifiers.command() && !modifiers.alt() {
                    use keyboard::key::Code;
                    let code = shell_shortcut_code(&key, physical_key);
                    match code {
                        Some(Code::KeyK) => {
                            self.palette_open = true;
                            self.palette_query.clear();
                            return iced::widget::operation::focus(
                                iced::widget::Id::new("palette-input"),
                            );
                        }
                        Some(Code::KeyJ) => {
                            self.show_panel = !self.show_panel;
                            self.term_apply_size();
                            return Task::none();
                        }
                        Some(Code::KeyN) => {
                            self.create_form = CreateForm::fresh(&self.store.auth);
                            self.show_create = true;
                            return Task::none();
                        }
                        Some(Code::KeyT) => {
                            // 0.9.7 ⌘T 新建本地终端：弹窗开着时不抢；
                            // 不在终端页先切过去，再走 TermNewLocal
                            // 同一条新建路径，不双发。文件面板开着
                            // 不关（0.10.3 起在下半部，不挡画布）。
                            if modal_open {
                                return Task::none();
                            }
                            self.page = Page::Terminal;
                            self.term.focused = true;
                            self.term_ensure_hosts();
                            self.term_apply_size();
                            return self.update(Message::TermNewLocal);
                        }
                        Some(Code::KeyV) => {
                            // 弹窗开着时粘贴归表单（焦点不在输入框时也不抢）。
                            if modal_open {
                                return Task::none();
                            }
                            // 终端画布聚焦时 ⌘V 是终端粘贴，不建任务
                            //（0.10.3 面板开着但画布聚焦同样贴进会话；
                            // 点过面板画布已失焦，走建任务分类）；
                            // 其余页面读剪贴板分类建任务。
                            if self.page == Page::Terminal && self.term.focused {
                                self.term.focused = true;
                                return iced::clipboard::read()
                                    .map(Message::TermPasteClipboard);
                            }
                            return iced::clipboard::read().map(Message::PasteClipboard);
                        }
                        Some(Code::Digit1) => {
                            self.page = Page::Tasks;
                            return Task::none();
                        }
                        Some(Code::Digit2) => {
                            self.page = Page::Terminal;
                            self.term.focused = true;
                            self.term_ensure_hosts();
                            self.term_ensure_local();
                            self.term_apply_size();
                            return Task::none();
                        }
                        Some(Code::Digit3) => {
                            // 0.10.3 ⌘3 = 文件传输面板开关：不在终端
                            // 页先切过去并展开；在终端页点一下放出、
                            // 再点关掉（与顶栏文件夹键同一动作）。
                            if self.page != Page::Terminal {
                                self.open_sftp_panel();
                            } else {
                                return self.update(Message::TermSftpToggle);
                            }
                            return Task::none();
                        }
                        Some(Code::Digit4) => {
                            self.page = Page::Activity;
                            return Task::none();
                        }
                        _ => {}
                    }
                }
                // 0.9.2「?」速查：弹窗开着或终端画布聚焦时不触发
                //（终端里 ? 要正常打进 shell；输入框聚焦时按键到不了这里）。
                if !blocking
                    && !modal_open
                    && !self.term_accept_input()
                    && is_help_key(&key, modifiers, physical_key)
                {
                    self.show_shortcuts = true;
                    return Task::none();
                }
                // ⌘B 折叠/展开当前工具侧栏（0.9.2 四工具统一；弹窗开着
                // 时不触发，输入框聚焦时按键到不了这里，终端画布聚焦时
                // 旧语义就是折叠主机边栏，与新语义一致）。
                if !blocking
                    && !modal_open
                    && is_sidebar_toggle_shortcut(&key, modifiers, physical_key)
                {
                    self.toggle_sidebar();
                    return Task::none();
                }
                // 终端按键不再从这里转发（0.9.5）：画布捕获后走
                // TermCanvas，捕获时刻已判定；这里剩下的应用级键处理完
                // 就结束，不吞也不转发普通键。
                Task::none()
            }
            Message::TermResize(size) => {
                if self.term.window_size != size {
                    self.term.window_size = size;
                    // 窗口尺寸一变就重算 PTY（TermState::resize 尺寸没变时
                    // 是空操作，会话那边收到重复 Resize 也无害）。
                    self.term_apply_size();
                }
                Task::none()
            }
            // ---- SFTP 双栏 ----
            Message::SftpOpen => {
                self.sftp_maybe_open();
                Task::none()
            }
            Message::SftpDisconnect => {
                self.sftp_shutdown();
                self.term.status_line = "已断开 SFTP。".to_string();
                Task::none()
            }
            Message::SftpLocalSelect(i) => {
                self.term.sftp.local_selected = Some(i);
                Task::none()
            }
            Message::SftpLocalEnter => {
                if let Some(i) = self.term.sftp.local_selected {
                    let is_dir = self
                        .term
                        .sftp
                        .local_entries
                        .get(i)
                        .is_some_and(|e| e.is_dir);
                    if is_dir {
                        let name = self.term.sftp.local_entries[i].name.clone();
                        let path = self.term.sftp.local_dir.join(&name);
                        self.term.sftp.local_dir = path;
                        self.term.sftp.local_selected = None;
                        self.sftp_refresh_local();
                    }
                }
                Task::none()
            }
            Message::SftpLocalUp => {
                if let Some(parent) = self.term.sftp.local_dir.parent().map(|p| p.to_path_buf())
                {
                    self.term.sftp.local_dir = parent;
                    self.term.sftp.local_selected = None;
                    self.sftp_refresh_local();
                }
                Task::none()
            }
            Message::SftpLocalRefresh => {
                self.sftp_refresh_local();
                Task::none()
            }
            Message::SftpRemoteSelect(i) => {
                self.term.sftp.remote_selected = Some(i);
                Task::none()
            }
            Message::SftpRemoteEnter => {
                if let Some(i) = self.term.sftp.remote_selected {
                    let is_dir = self
                        .term
                        .sftp
                        .remote_entries
                        .get(i)
                        .is_some_and(|e| e.is_dir);
                    if is_dir {
                        let name = self.term.sftp.remote_entries[i].name.clone();
                        if let Ok(path) =
                            join_remote_path(&self.term.sftp.remote_dir.clone(), &name)
                        {
                            self.term.sftp.remote_dir = path;
                            self.term.sftp.remote_selected = None;
                            self.sftp_spawn_list();
                        }
                    }
                }
                Task::none()
            }
            Message::SftpRemoteUp => {
                if let Ok(parent) = remote_parent(&self.term.sftp.remote_dir.clone()) {
                    if parent != self.term.sftp.remote_dir {
                        self.term.sftp.remote_dir = parent;
                        self.term.sftp.remote_selected = None;
                        self.sftp_spawn_list();
                    }
                }
                Task::none()
            }
            Message::SftpRemoteRefresh => {
                self.sftp_spawn_list();
                Task::none()
            }
            Message::SftpDownload => {
                self.sftp_start_download();
                Task::none()
            }
            Message::SftpUpload => {
                self.sftp_start_upload();
                Task::none()
            }
            Message::SftpCancel => {
                if let Some(session) = &self.term.sftp.session {
                    let _ = session.cancel();
                    self.term.sftp.notice = "正在取消传输…".to_string();
                }
                Task::none()
            }
            Message::SftpAnswerOverwrite => {
                self.sftp_answer_question(TransferChoice::Overwrite);
                Task::none()
            }
            Message::SftpAnswerSkip => {
                self.sftp_answer_question(TransferChoice::Skip);
                Task::none()
            }
            Message::SftpAnswerRetry => {
                self.sftp_answer_question(TransferChoice::Retry);
                Task::none()
            }
            Message::SftpAnswerRestart => {
                self.sftp_answer_question(TransferChoice::Restart);
                Task::none()
            }
            Message::SftpAnswerCancel => {
                self.sftp_answer_question(TransferChoice::Cancel);
                Task::none()
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        // 0.9.0「深海工作台」外壳：标题栏 + 活动轨/工具侧栏/工作区 + 状态栏。
        let base: Element<'_, Message> = column![
            self.title_bar_row(),
            row![self.rail(), self.tool_sidebar(), self.workspace()]
                .height(Fill)
                .spacing(0),
            self.status_bar(),
        ]
        .spacing(0)
        .height(Fill)
        .into();
        // SSH 提问弹窗排最前面：它盖在任何别的弹窗之上，答完才能继续。
        // SFTP 传输提问其次。命令面板排在阻塞弹窗之下、普通弹窗之上。
        if self.term.prompt.is_some() {
            modal(base, self.term_prompt_dialog(), Message::TermPromptCancel)
        } else if self.term.sftp.question.is_some() {
            modal(base, self.sftp_question_dialog(), Message::SftpAnswerCancel)
        } else if self.palette_open {
            modal(base, self.palette_dialog(), Message::PaletteClose)
        } else if self.show_shortcuts {
            modal(base, self.shortcuts_dialog(), Message::HideShortcuts)
        } else if self.term.show_new_host {
            modal(base, self.term_new_host_dialog(), Message::TermNewHostCancel)
        } else if self.show_create {
            modal(base, self.create_dialog(), Message::HideCreate)
        } else if self.show_settings {
            modal(base, self.settings_dialog(), Message::HideSettings)
        } else {
            base
        }
    }

    /// 当前列表密度（设置文件里的字符串 → 档位，认不出按标准）。
    fn density(&self) -> Density {
        density_from_setting(&self.store.auth.density)
    }

    /// 当前工具（活动轨三项，0.10.3）：下载（含 Telegram/扩展）/
    /// 终端（文件传输面板在终端页下半部）/ 活动。
    fn tool(&self) -> Tool {
        match self.page {
            Page::Tasks | Page::Telegram | Page::Extensions => Tool::Downloads,
            Page::Terminal => Tool::Terminal,
            Page::Activity => Tool::Activity,
        }
    }

    /// 活动轨（52px）：三工具（带徽标）+ 设置/主题。
    fn rail(&self) -> Element<'_, Message> {
        let tasks = self.store.tasks.lock().unwrap();
        let dl_active = tasks.iter().filter(|t| t.status == "下载中").count();
        let dl_error = tasks
            .iter()
            .filter(|t| !t.deleted && t.status == "失败")
            .count();
        drop(tasks);
        let tg_error = self
            .tg
            .queue
            .iter()
            .filter(|q| q.status.contains("失败"))
            .count();
        let ssh_n = self.term.sessions.sessions.len();
        // 0.9.2：有未读活动的会话数（输出/退出/报错已发但还没 drain）。
        let term_unread = self
            .term
            .sessions
            .sessions
            .iter()
            .filter(|s| {
                s.handle
                    .pending_activity
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
            })
            .count();
        let tool = self.tool();
        // 0.9.2：活动轨纯图标（设计稿口径）——文字说明靠悬停弹窗
        //（名称 + 快捷键），徽标是图标右上角的计数小丸。
        let rail_btn = |ic: Icon,
                        tip_str: String,
                        active: bool,
                        badge: Option<(String, bool)>,
                        msg: Message|
         -> Element<'_, Message> {
            let icon_el = container(if active { icon_accent(ic, 20.0) } else { icon(ic, 20.0) })
                .width(Fill)
                .height(Length::Fixed(34.0))
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
            let content: Element<'_, Message> = match badge {
                Some((b, is_err)) => stack![
                    icon_el,
                    container(
                        container(text(b).size(9).style(|_theme: &Theme| text::Style {
                            color: Some(iced::Color::WHITE),
                        }))
                        .padding([1, 5])
                        .style(move |theme: &Theme| {
                            let p = theme.palette();
                            container::Style {
                                background: Some(iced::Background::Color(if is_err {
                                    p.danger
                                } else {
                                    p.primary
                                })),
                                border: iced::Border {
                                    radius: 999.0.into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            }
                        }),
                    )
                    .width(Fill)
                    .height(Length::Fixed(34.0))
                    .align_x(iced::alignment::Horizontal::Right)
                    .align_y(iced::alignment::Vertical::Top)
                    .padding([2, 2]),
                ]
                .into(),
                None => icon_el.into(),
            };
            let btn = button(content)
                .width(Fill)
                .padding([4, 0])
                .on_press(msg)
                .style(nav_style(active));
            tip(btn, text(tip_str).size(12), tooltip::Position::Right)
        };
        let dl_badge = if dl_error + tg_error > 0 {
            Some((format!("{}", dl_error + tg_error), true))
        } else if dl_active > 0 {
            Some((format!("{dl_active}"), false))
        } else {
            None
        };
        let (theme_icon, theme_tip) = match self.store.auth.theme.as_str() {
            "light" => (Icon::Sun, "浅色（点击切换到深色）"),
            "dark" => (Icon::Moon, "深色（点击切换到跟随系统）"),
            _ => (Icon::System, "跟随系统（点击切换到浅色）"),
        };
        container(
            column![
                // 0.10.2：rail 顶部 V2 logo 去除（用户标注），图标上移
                // 补位（0.10.4 顶栏品牌组亦去除）。
                rail_btn(
                    Icon::Download,
                    format!("下载 {}1", cmd_key_label()),
                    tool == Tool::Downloads,
                    dl_badge,
                    Message::Nav(Page::Tasks),
                ),
                rail_btn(
                    Icon::Terminal,
                    format!("终端 {}2", cmd_key_label()),
                    tool == Tool::Terminal,
                    term_rail_badge(term_unread, ssh_n, tool == Tool::Terminal),
                    Message::Nav(Page::Terminal),
                ),
                // 0.10.3：rail「文件」工具去除，SFTP 并入终端页
                // 下半部（顶栏文件夹键 / ⌘3 开关面板）。
                rail_btn(
                    Icon::Activity,
                    format!("活动 {}4", cmd_key_label()),
                    tool == Tool::Activity,
                    None,
                    Message::Nav(Page::Activity),
                ),
                space::vertical(),
                tip(
                    button(
                        container(icon(Icon::Settings, 18.0))
                            .width(Fill)
                            .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Fill)
                    .padding([8, 0])
                    .style(button::text)
                    .on_press(Message::ShowSettings),
                    text("设置").size(12),
                    tooltip::Position::Right,
                ),
                tip(
                    button(
                        container(icon(theme_icon, 18.0))
                            .width(Fill)
                            .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Fill)
                    .padding([8, 0])
                    .style(button::text)
                    .on_press(Message::ToggleTheme),
                    text(theme_tip).size(12),
                    tooltip::Position::Right,
                ),
            ]
            .spacing(4)
            .height(Fill),
        )
        .width(Length::Fixed(MAIN_SIDEBAR_W))
        .height(Fill)
        .padding([6, 4])
        .style(|theme: &Theme| {
            let p = theme.palette();
            container::Style {
                background: Some(iced::Background::Color(p.background)),
                border: iced::Border {
                    color: theme.extended_palette().background.strong.color,
                    width: 0.0,
                    radius: 0.0.into(),
                },
                ..Default::default()
            }
        })
        .into()
    }

    /// 每工具侧栏：下载/活动/Telegram 用下载侧栏；终端与文件用内嵌
    /// 侧栏（这里留空）。折叠时整个不渲染，工作区占满。
    fn tool_sidebar(&self) -> Element<'_, Message> {
        if self.sidebar_collapsed {
            return container(text(""))
                .width(Length::Fixed(0.0))
                .height(Fill)
                .into();
        }
        match self.tool() {
            Tool::Downloads | Tool::Activity => self.sidebar_frame(self.downloads_sidebar()),
            Tool::Terminal => container(text(""))
                .width(Length::Fixed(0.0))
                .height(Fill)
                .into(),
        }
    }

    fn downloads_sidebar(&self) -> Element<'_, Message> {
        let (c_all, c_active, c_queued, c_done, c_error, c_trash, yt_n, http_n) = {
            let tasks = self.store.tasks.lock().unwrap();
            let c = |f: DlFilter| tasks.iter().filter(|t| dl_filter_matches(f, t)).count();
            (
                c(DlFilter::All),
                c(DlFilter::Active),
                c(DlFilter::Queued),
                c(DlFilter::Done),
                c(DlFilter::Error),
                c(DlFilter::Trash),
                tasks.iter().filter(|t| !t.deleted && t.yt_page).count(),
                tasks.iter().filter(|t| !t.deleted && !t.yt_page).count(),
            )
        };
        let tg_n = self.tg.queue.len();
        let item_pad_y = density_metrics(self.density()).item_pad_y;
        let item = |label: &str, n: usize, active: bool, msg: Message| -> Element<'_, Message> {
            let btn = button(
                row![
                    text(label.to_string()).size(12.5),
                    space::horizontal(),
                    text(format!("{n}")).size(11),
                ]
                .align_y(iced::alignment::Vertical::Center),
            )
            .width(Fill)
            .padding([item_pad_y, 10.0])
            .on_press(msg);
            btn.style(nav_style(active)).into()
        };
        let section = |title: &str| -> Element<'_, Message> {
            container(text(title.to_string()).size(10.5))
                .padding([10, 10])
                .into()
        };
        let on_tasks = self.page == Page::Tasks;
        container(
            column![
                container(
                    button(row![icon(Icon::Plus, 14.0), text("新建下载").size(13)].spacing(6).align_y(iced::alignment::Vertical::Center))
                        .width(Fill)
                        .padding([8, 10])
                        .style(button::primary)
                        .on_press(Message::ShowCreate),
                )
                .padding([12, 12]),
                section("状态"),
                item("全部任务", c_all, on_tasks && self.dl_filter == DlFilter::All, Message::DlFilterSet(DlFilter::All)),
                item("进行中", c_active, on_tasks && self.dl_filter == DlFilter::Active, Message::DlFilterSet(DlFilter::Active)),
                item("排队 / 暂停", c_queued, on_tasks && self.dl_filter == DlFilter::Queued, Message::DlFilterSet(DlFilter::Queued)),
                item("已完成", c_done, on_tasks && self.dl_filter == DlFilter::Done, Message::DlFilterSet(DlFilter::Done)),
                item("失败", c_error, on_tasks && self.dl_filter == DlFilter::Error, Message::DlFilterSet(DlFilter::Error)),
                item("回收站", c_trash, on_tasks && self.dl_filter == DlFilter::Trash, Message::DlFilterSet(DlFilter::Trash)),
                section("来源"),
                item("全部来源", http_n + yt_n + tg_n, self.dl_source == DlSource::All, Message::DlSourceSet(DlSource::All)),
                item("HTTP 直链", http_n, self.dl_source == DlSource::Http, Message::DlSourceSet(DlSource::Http)),
                item("Telegram", tg_n, self.page == Page::Telegram, Message::DlSourceSet(DlSource::Tg)),
                item("视频提取", yt_n, self.dl_source == DlSource::Yt, Message::DlSourceSet(DlSource::Yt)),
                space::vertical(),
                container(
                    column![
                        text(format!(
                            "全局限速 {}",
                            if self.store.auth.global_limit.parse::<f64>().unwrap_or(0.0) > 0.0 {
                                fmt_speed(self.store.auth.global_limit.parse::<f64>().unwrap_or(0.0) * 1024.0)
                            } else {
                                "不限速".to_string()
                            }
                        ))
                        .size(11.5),
                        text("浏览器扩展：嗅探网页视频与链接").size(11),
                        button(text("打开扩展页").size(11.5))
                            .padding([4, 8])
                            .style(button::text)
                            .on_press(Message::Nav(Page::Extensions)),
                    ]
                    .spacing(4),
                )
                .padding([12, 12]),
            ]
            .spacing(2)
            .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .style(|theme: &Theme| container::Style {
            background: Some(iced::Background::Color(
                theme.extended_palette().background.weak.color,
            )),
            ..Default::default()
        })
        .into()
    }

    /// 侧栏外框：内容 + 右边缘拖动手柄，总宽 = sidebar_width。
    /// 下载侧栏与终端主机边栏共用（四工具伸缩行为一致）。
    fn sidebar_frame<'a>(
        &'a self,
        content: Element<'a, Message>,
    ) -> Element<'a, Message> {
        row![
            container(content)
                .width(Length::Fixed(self.sidebar_width - SIDEBAR_HANDLE_W))
                .height(Fill),
            self.sidebar_handle(),
        ]
        .spacing(0)
        .width(Length::Fixed(self.sidebar_width))
        .height(Fill)
        .into()
    }

    /// 侧栏右边缘拖动手柄（6px）：按下开始拖，移动改宽，松手落盘。
    fn sidebar_handle(&self) -> Element<'_, Message> {
        let dragging = self.sidebar_dragging;
        mouse_area(
            container(text(""))
                .width(Length::Fixed(SIDEBAR_HANDLE_W))
                .height(Fill)
                .style(move |theme: &Theme| {
                    let p = theme.palette();
                    container::Style {
                        background: Some(iced::Background::Color(if dragging {
                            p.primary
                        } else {
                            theme.extended_palette().background.strong.color
                        })),
                        ..Default::default()
                    }
                }),
        )
        .on_press(Message::SidebarDragStart)
        .on_release(Message::SidebarDragEnd)
        .interaction(iced::mouse::Interaction::ResizingHorizontally)
        .into()
    }

    /// 工作区：标签栏 + 工具栏 + 中心 + 底部面板。
    fn workspace(&self) -> Element<'_, Message> {
        let tool = self.tool();
        let mut col = column![].spacing(0).height(Fill);
        // 终端工具的会话标签在标题栏里，工作区不再重复标签栏。
        if tool != Tool::Terminal {
            col = col.push(self.workspace_tabbar());
            col = col.push(self.workspace_toolbar());
        }
        col = col.push(row![self.main()].spacing(0).height(Fill));
        if self.show_panel {
            col = col.push(self.bottom_panel());
        }
        container(col).width(Fill).height(Fill).into()
    }

    fn workspace_tabbar(&self) -> Element<'_, Message> {
        let (label, sub) = match self.page {
            Page::Tasks => ("全部任务", "下载"),
            Page::Telegram => ("Telegram", "频道与视频"),
            Page::Extensions => ("浏览器扩展", "嗅探"),
            Page::Activity => ("统一队列", "活动"),
            Page::Terminal => ("终端", ""),
        };
        container(
            row![
                container(text(format!("{label} · {sub}")).size(12))
                    .padding([6, 12])
                    .style(|theme: &Theme| {
                        container::Style {
                            background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                            border: iced::Border {
                                radius: 6.0.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    }),
                space::horizontal(),
                // 0.10.4：右上「活动面板」按钮去除（用户标注）；
                // ⌘J 快捷键、底部面板本身与状态栏提示保留。
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center),
        )
        .width(Fill)
        .padding([4, 10])
        .into()
    }

    fn workspace_toolbar(&self) -> Element<'_, Message> {
        match self.page {
            Page::Tasks => {
                let sort_label = self.sort_mode.label();
                let mut bar = row![
                    text_input("搜索任务…", &self.search)
                        .on_input(Message::Search)
                        .width(Length::Fixed(240.0))
                        .padding(INPUT_PADDING),
                    button(text("全部暂停").size(12)).style(ghost_style).on_press(Message::PauseAll),
                    button(text("全部继续").size(12)).style(ghost_style).on_press(Message::ResumeAll),
                    button(text(if self.batch_mode { "完成选择" } else { "批量选择" }).size(12))
                        .style(ghost_style)
                        .on_press(Message::ToggleBatchMode),
                    button(text("刷新").size(12)).style(ghost_style).on_press(Message::ReloadTasks),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center);
                // 回收站筛选下给「清空回收站」（彻底删除全部已删任务）。
                if self.dl_filter == DlFilter::Trash {
                    bar = bar.push(button(text("清空回收站").size(12))
                        .style(ghost_style)
                        .on_press(Message::ClearTrash));
                }
                bar = bar.push(space::horizontal());
                bar = bar.push(button(text(sort_label).size(12)).style(ghost_style).on_press(Message::ToggleSort));
                container(bar)
                .width(Fill)
                .padding([4, 12])
                .into()
            }
            Page::Activity => container(
                row![
                    text("统一传输队列：HTTP / Telegram / SFTP 同列").size(12),
                    space::horizontal(),
                    button(text("全部暂停").size(12)).on_press(Message::PauseAll),
                    button(text("全部继续").size(12)).on_press(Message::ResumeAll),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            )
            .width(Fill)
            .padding([4, 12])
            .into(),
            _ => container(text("")).width(Fill).into(),
        }
    }

    /// 底部活动面板：统一活动 / 日志 两页签。
    fn bottom_panel(&self) -> Element<'_, Message> {
        let tab_btn = |label: &str, tab: PanelTab| -> Element<'_, Message> {
            let btn = button(text(label.to_string()).size(11.5))
                .padding([4, 10])
                .on_press(Message::PanelTabSet(tab));
            if self.panel_tab == tab {
                btn.style(button::primary).into()
            } else {
                btn.style(button::text).into()
            }
        };
        let body: Element<'_, Message> = match self.panel_tab {
            PanelTab::Activity => self.activity_rows(true),
            PanelTab::Log => {
                let log = self.store.log.lock().unwrap();
                let mut col = column![].spacing(2);
                for line in log.iter().rev().take(60) {
                    col = col.push(text(line.clone()).size(11));
                }
                scrollable(col).height(Fill).into()
            }
        };
        container(
            column![
                row![
                    tab_btn("活动", PanelTab::Activity),
                    tab_btn("日志", PanelTab::Log),
                    space::horizontal(),
                    button(text("收起 ⌘J").size(11))
                        .padding([4, 8])
                        .style(button::text)
                        .on_press(Message::ShellTogglePanel),
                ]
                .spacing(4)
                .align_y(iced::alignment::Vertical::Center),
                body,
            ]
            .spacing(4),
        )
        .width(Fill)
        .height(Length::Fixed(PANEL_H))
        .padding([6, 10])
        .style(|theme: &Theme| {
            container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                ..Default::default()
            }
        })
        .into()
    }

    /// 统一活动行：HTTP 任务 + TG 队列 + SFTP 进度同列（compact=面板用，false=活动页用）。
    fn activity_rows(&self, compact: bool) -> Element<'_, Message> {
        let tasks = self.store.tasks.lock().unwrap();
        let mut col = column![].spacing(density_metrics(self.density()).list_spacing);
        let mut any = false;
        for t in tasks.iter().filter(|t| !t.deleted && t.status != "完成") {
            any = true;
            let pct = if t.total > 0 {
                (t.downloaded as f32 / t.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            col = col.push(
                row![
                    text("HTTP").size(10),
                    text(truncate_name(&task_display_name(t))).size(12),
                    container(progress_bar(0.0..=1.0, pct).girth(Length::Fixed(5.0))).width(Length::Fixed(140.0)),
                    text(format!("{:.0}% · {}", pct * 100.0, fmt_speed(t.speed_bps))).size(11),
                    text(t.status.clone()).size(11),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        drop(tasks);
        for q in self.tg.queue.iter() {
            any = true;
            let pct = if q.total > 0 {
                (q.downloaded as f32 / q.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            col = col.push(
                row![
                    text("TG").size(10),
                    text(truncate_name(&q.text)).size(12),
                    container(progress_bar(0.0..=1.0, pct).girth(Length::Fixed(5.0))).width(Length::Fixed(140.0)),
                    text(format!("{:.0}%", pct * 100.0)).size(11),
                    text(q.status.clone()).size(11),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        if let Some(p) = &self.term.sftp.progress {
            any = true;
            let pct = p.fraction();
            let shown = crate::term::sftp::remote_file_name(p.current_source())
                .unwrap_or_else(|_| p.current_source().to_string());
            col = col.push(
                row![
                    text("SFTP").size(10),
                    text(truncate_name(&shown)).size(12),
                    container(progress_bar(0.0..=1.0, pct).girth(Length::Fixed(5.0))).width(Length::Fixed(140.0)),
                    text(format!("{:.0}%", pct * 100.0)).size(11),
                    text(if self.term.sftp.busy { "传输中" } else { "已完成" }.to_string()).size(11),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        if !any {
            col = col.push(text("暂无进行中的传输。新建下载、TG 入队或 SFTP 传输后会出现在这里。").size(12));
        }
        let _ = compact;
        scrollable(col).height(Fill).into()
    }

    fn activity_page(&self) -> Element<'_, Message> {
        container(
            column![
                text("统一传输队列").size(16),
                text("HTTP、Telegram 与 SFTP 的进行中传输同列一表；已完成任务在下载页查看。").size(12),
                self.activity_rows(false),
            ]
            .spacing(10),
        )
        .padding(PAGE_PADDING)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// 底部状态栏：引擎状态、总速度火花线、计数、快捷键提示、版本。
    fn status_bar(&self) -> Element<'_, Message> {
        let tasks = self.store.tasks.lock().unwrap();
        let (total_speed, downloading_n) = downloading_speed(&tasks);
        let failed_n = tasks.iter().filter(|t| !t.deleted && t.status == "失败").count();
        drop(tasks);
        let serve_ok = *self.store.serve_ok.lock().unwrap();
        let ssh_n = self.term.sessions.sessions.len();
        let hist: Vec<f64> = self.total_speed_hist.iter().copied().collect();
        container(
            row![
                text(if serve_ok { "● 嗅探服务运行中" } else { "○ 嗅探服务未启动" }).size(11),
                text(format!("↓ {}", fmt_speed(total_speed))).size(11),
                sparkline(hist, 18.0),
                text(format!("下载中 {downloading_n}")).size(11),
                button(text(format!("失败 {failed_n}")).size(11))
                    .padding([2, 6])
                    .style(button::text)
                    .on_press(Message::DlFilterSet(DlFilter::Error)),
                text(format!("SSH 会话 {ssh_n}")).size(11),
                space::horizontal(),
                text(&self.status_line).size(11),
                space::horizontal(),
                text("⌘K 命令 · ⌘J 面板 · ⌘1/2/4 工具 · ⌘3 文件").size(11),
                text(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11),
            ]
            .spacing(12)
            .align_y(iced::alignment::Vertical::Center),
        )
        .width(Fill)
        .height(Length::Fixed(STATUS_BAR_H))
        .padding([0, 12])
        .style(|theme: &Theme| {
            container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                ..Default::default()
            }
        })
        .into()
    }

    /// ⌘K 命令面板：动词（dl/ssh/sftp/tg）+ 动作搜索。
    /// 0.9.2 快捷键速查弹窗（? 打开，Esc/再按 ?/点关闭关掉）。
    /// 内容来自 SHORTCUT_ROWS，与代码里真实存在的键逐项对齐。
    fn shortcuts_dialog(&self) -> Element<'_, Message> {
        let mut col = column![
            row![
                text("快捷键速查").size(14),
                space::horizontal(),
                button(text("关闭").size(12))
                    .padding([4, 10])
                    .style(ghost_style)
                    .on_press(Message::HideShortcuts),
            ]
            .align_y(iced::alignment::Vertical::Center),
        ]
        .spacing(8);
        for (key, desc) in SHORTCUT_ROWS {
            col = col.push(
                row![
                    container(text(shortcut_key_label(key)).size(12))
                        .width(Length::Fixed(90.0))
                        .padding([3, 8])
                        .style(container::rounded_box),
                    text(desc.to_string()).size(12.5),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        col = col.push(
            text(format!(
                "命令面板动词：dl <链接> 新建下载 · ssh <主机名> 连接 · sftp <主机名> 打开文件传输 · tg <链接> 加入 TG 队列。终端里粘贴用 {}V（贴进会话），其余页面 {}V 是粘贴链接建任务。",
                cmd_key_label(),
                cmd_key_label()
            ))
            .size(11.5),
        );
        container(col)
            .width(Length::Fixed(520.0))
            .padding(14)
            .style(container::rounded_box)
            .into()
    }

    fn palette_dialog(&self) -> Element<'_, Message> {
        let items = self.palette_items();
        let mut col = column![
            text_input("输入命令或搜索动作… 试试 dl <链接> / ssh <主机名> / sftp <主机名> / tg <链接>", &self.palette_query)
                .id(iced::widget::Id::new("palette-input"))
                .on_input(Message::PaletteInput)
                .on_submit(Message::PaletteSubmit)
                .padding(INPUT_PADDING),
        ]
        .spacing(6);
        if items.is_empty() {
            col = col.push(text("没有匹配的动作。动词：dl <链接> 新建下载；ssh <主机名> 连接；sftp <主机名> 打开文件传输；tg <链接> 加入 TG 队列。").size(11.5));
        } else {
            for (i, it) in items.iter().enumerate() {
                col = col.push(
                    button(
                        row![
                            text(it.label.clone()).size(12.5),
                            space::horizontal(),
                            text(it.hint.clone()).size(11),
                        ]
                        .align_y(iced::alignment::Vertical::Center),
                    )
                    .width(Fill)
                    .padding([7, 10])
                    .style(button::text)
                    .on_press(Message::PalettePick(i)),
                );
            }
        }
        container(col)
            .width(Length::Fixed(620.0))
            .padding(12)
            .style(container::rounded_box)
            .into()
    }

    fn palette_items(&self) -> Vec<PaletteItem> {
        let q = self.palette_query.trim().to_lowercase();
        let mut items: Vec<PaletteItem> = Vec::new();
        // 动词命令（输入以动词开头时排最前）。
        let mut push_verb = |verb: &str, label: String, hint: &str, action: PaletteAction| {
            if q.is_empty() || q.starts_with(verb) || label.to_lowercase().contains(&q) {
                items.push(PaletteItem { label, hint: hint.to_string(), action });
            }
        };
        if let Some(rest) = self.palette_query.trim().strip_prefix("dl ") {
            push_verb("dl", format!("新建下载：{}", rest.trim()), "dl <链接>", PaletteAction::Download(rest.trim().to_string()));
        }
        if let Some(rest) = self.palette_query.trim().strip_prefix("ssh ") {
            push_verb("ssh", format!("SSH 连接：{}", rest.trim()), "ssh <主机名>", PaletteAction::Ssh(rest.trim().to_string()));
        }
        if let Some(rest) = self.palette_query.trim().strip_prefix("sftp ") {
            push_verb("sftp", format!("SFTP 打开：{}", rest.trim()), "sftp <主机名>", PaletteAction::Sftp(rest.trim().to_string()));
        }
        if let Some(rest) = self.palette_query.trim().strip_prefix("tg ") {
            push_verb("tg", format!("TG 下载：{}", rest.trim()), "tg <链接>", PaletteAction::Tg(rest.trim().to_string()));
        }
        let mut push_act = |label: &str, hint: &str, action: PaletteAction| {
            if q.is_empty() || label.to_lowercase().contains(&q) || hint.to_lowercase().contains(&q) {
                items.push(PaletteItem { label: label.to_string(), hint: hint.to_string(), action });
            }
        };
        push_act("新建下载", "⌘N", PaletteAction::NewDownload);
        push_act("去下载", "⌘1", PaletteAction::GoPage(Page::Tasks));
        push_act("去终端", "⌘2", PaletteAction::GoPage(Page::Terminal));
        push_act("文件传输面板", "⌘3", PaletteAction::OpenSftpPanel);
        push_act("去活动", "⌘4", PaletteAction::GoPage(Page::Activity));
        push_act("去 Telegram", "tg", PaletteAction::GoPage(Page::Telegram));
        push_act("全部暂停", "下载", PaletteAction::PauseAll);
        push_act("全部继续", "下载", PaletteAction::ResumeAll);
        push_act("打开设置", "设置", PaletteAction::Settings);
        push_act("浏览器扩展", "嗅探", PaletteAction::GoPage(Page::Extensions));
        items.truncate(9);
        items
    }

    fn palette_run_first(&mut self) {
        self.palette_run(0);
    }

    fn palette_run(&mut self, i: usize) {
        let items = self.palette_items();
        let Some(it) = items.get(i) else {
            return;
        };
        self.palette_open = false;
        match &it.action {
            PaletteAction::NewDownload => {
                self.create_form = CreateForm::fresh(&self.store.auth);
                self.show_create = true;
            }
            PaletteAction::GoPage(p) => {
                self.page = *p;
                if *p == Page::Telegram {
                    self.tg_ensure_bridge();
                }
                if *p == Page::Terminal {
                    self.term_ensure_hosts();
                    self.term_ensure_local();
                    self.term_apply_size();
                }
            }
            PaletteAction::OpenSftpPanel => {
                self.open_sftp_panel();
            }
            PaletteAction::PauseAll => self.store.pause_all(),
            PaletteAction::ResumeAll => {
                self.store.resume_all();
                self.store.pump_queued();
            }
            PaletteAction::Settings => {
                self.settings_draft = self.store.auth.clone();
                self.show_settings = true;
            }
            PaletteAction::Download(url) => {
                let form = CreateForm::fresh(&self.store.auth);
                self.store.create_gui_task(
                    url.clone(),
                    form.rename.clone(),
                    form.threads.parse().unwrap_or(8),
                    form.limit.clone(),
                    form.dir.clone(),
                    form.yt_page,
                    String::new(),
                    form.direct,
                );
                self.store.pump_queued();
                self.page = Page::Tasks;
            }
            PaletteAction::Ssh(name) => {
                self.page = Page::Terminal;
                self.term_ensure_hosts();
                self.term_ensure_local();
                if let Some(idx) = self
                    .term
                    .hosts
                    .iter()
                    .position(|h| h.name.to_lowercase().contains(&name.to_lowercase()))
                {
                    if let Some(h) = self.term.hosts.get(idx).cloned() {
                        self.term.ssh_form.name = h.name;
                        self.term.ssh_form.host = h.host;
                        self.term.ssh_form.port = h.port.to_string();
                        self.term.ssh_form.user = h.user;
                        self.term_ssh_connect();
                    }
                }
                self.term_apply_size();
            }
            PaletteAction::Sftp(name) => {
                self.page = Page::Terminal;
                self.term_ensure_hosts();
                self.term_ensure_local();
                if let Some(idx) = self
                    .term
                    .hosts
                    .iter()
                    .position(|h| h.name.to_lowercase().contains(&name.to_lowercase()))
                {
                    if let Some(h) = self.term.hosts.get(idx).cloned() {
                        self.term.ssh_form.name = h.name;
                        self.term.ssh_form.host = h.host;
                        self.term.ssh_form.port = h.port.to_string();
                        self.term.ssh_form.user = h.user;
                        self.term_ssh_connect();
                    }
                }
                self.term.sftp_panel_open = true;
                self.sftp_rebind_if_needed();
                self.term_apply_size();
            }
            PaletteAction::Tg(url) => {
                self.tg_ensure_bridge();
                self.tg_send(serde_json::json!({"cmd": "queue_add_link", "url": url}));
                self.page = Page::Telegram;
            }
        }
    }

    /// ⌘V 粘贴建任务：逐行分类，TG 链接入 TG 队列、视频页面走
    /// yt-dlp 模式、可下载直链建 HTTP 任务；一行都认不出就什么都不做
    ///（不打扰）。建了任务就切到下载页、清筛选、选中第一个新任务，
    /// 反馈走状态行日志（与命令面板 dl 同一条建任务路径）。
    fn paste_create_tasks(&mut self, text: Option<String>) {
        let Some(text) = text else {
            return;
        };
        let form = CreateForm::fresh(&self.store.auth);
        let mut created: Vec<String> = Vec::new();
        let mut tg_sent = 0usize;
        for line in split_create_urls(&text) {
            match classify_paste_line(&line) {
                PasteKind::Tg => {
                    self.tg_ensure_bridge();
                    self.tg_send(serde_json::json!({"cmd": "queue_add_link", "url": line}));
                    tg_sent += 1;
                }
                PasteKind::YtPage | PasteKind::Http => {
                    let yt_page = classify_paste_line(&line) == PasteKind::YtPage;
                    self.store.create_gui_task(
                        line.clone(),
                        form.rename.clone(),
                        form.threads.parse().unwrap_or(8),
                        form.limit.clone(),
                        form.dir.clone(),
                        yt_page,
                        String::new(),
                        form.direct,
                    );
                    created.push(line);
                }
                PasteKind::None => {}
            }
        }
        if tg_sent > 0 {
            self.store
                .log(format!("已把 {tg_sent} 个 TG 链接加入 Telegram 队列。"));
        }
        if !created.is_empty() {
            self.store.pump_queued();
            self.page = Page::Tasks;
            self.dl_filter = DlFilter::All;
            self.dl_source = DlSource::All;
            // 选中第一个新任务（建任务按 url 去重，重复链接不会新建，
            // 选中的是已有的那条）。
            if let Some(first) = created.first() {
                let id = self
                    .store
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| &t.url == first)
                    .map(|t| t.id);
                if let Some(id) = id {
                    self.detail_task = Some(id);
                }
            }
            self.store
                .log(format!("⌘V 已建 {} 个下载任务。", created.len()));
        }
    }

    fn main(&self) -> Element<'_, Message> {
        match self.page {
            Page::Tasks => self.download_page(),
            Page::Telegram => self.telegram_page(),
            Page::Extensions => self.extensions_page(),
            Page::Terminal => self.terminal_page(),
            Page::Activity => self.activity_page(),
        }
    }

    /// 任务是否命中当前筛选（侧栏状态 + 来源 + 搜索框）：
    /// 任务表显示与批量全选共用同一口径。
    fn task_matches_filters(&self, t: &GuiTask) -> bool {
        if !dl_filter_matches(self.dl_filter, t) || !dl_source_matches(self.dl_source, t) {
            return false;
        }
        let q = self.search.trim().to_lowercase();
        q.is_empty()
            || task_display_name(t).to_lowercase().contains(&q)
            || t.url.to_lowercase().contains(&q)
    }

    fn download_page(&self) -> Element<'_, Message> {
        let tasks: Vec<GuiTask> = self.store.tasks.lock().unwrap().clone();
        // 过滤：侧栏状态 + 来源 + 搜索；排序按创建时间。
        let mut shown: Vec<&GuiTask> = tasks
            .iter()
            .filter(|t| self.task_matches_filters(t))
            .collect();
        // 排序（0.9.2）：队列顺序 = Vec 顺序（下载队列顺序，可拖动）；
        // 两个时间模式只改显示顺序，不动队列。
        match self.sort_mode {
            SortMode::Queue => {}
            SortMode::CreatedDesc => {
                shown.sort_by_key(|t| t.created_at);
                shown.reverse();
            }
            SortMode::CreatedAsc => {
                shown.sort_by_key(|t| t.created_at);
            }
        }
        let shown_count = shown.len();
        let density = density_metrics(self.density());
        let header = container(
            row![
                text("名称").size(11).width(Length::FillPortion(5)),
                text("进度").size(11).width(Length::FillPortion(4)),
                text("大小").size(11).width(Length::FillPortion(2)),
                text("剩余").size(11).width(Length::FillPortion(2)),
                text("操作").size(11).width(Length::FillPortion(4)),
            ]
            .spacing(10)
            .align_y(iced::alignment::Vertical::Center),
        )
        .padding([6, 12]);
        let mut list = column![].spacing(density.list_spacing);
        if shown.is_empty() {
            list = list.push(
                container(
                    column![
                        text("这里还没有任务").size(14),
                        text("点左上角「新建下载」粘贴链接，或按 ⌘K 输入 dl <链接>，也可以直接 ⌘V 粘贴链接。")
                            .size(12),
                        button(row![icon(Icon::Plus, 13.0), text("新建下载").size(12.5)].spacing(5).align_y(iced::alignment::Vertical::Center))
                            .padding([6, 12])
                            .style(button::primary)
                            .on_press(Message::ShowCreate),
                    ]
                    .spacing(8),
                )
                .padding(24),
            );
        } else {
            for t in shown {
                list = list.push(self.task_row_new(t));
            }
        }
        let mut main_col = column![header, scrollable(list).height(Fill).width(Fill)]
            .spacing(4)
            .height(Fill);
        // 批量操作条：批量模式下才出现
        if self.batch_mode {
            let n_sel = self.selected.len();
            main_col = main_col.push(
                container(
                    row![
                        button(text("全选").size(12)).on_press(Message::BatchSelectAll),
                        button(text(format!("删除所选（{n_sel}）")).size(12))
                            .on_press_maybe((n_sel > 0).then_some(Message::BatchDeleteSelected)),
                        button(text("清空选择").size(12)).on_press(Message::BatchClearSelection),
                        text(format!("已选 {n_sel} 个 · 共 {shown_count} 个任务")).size(12),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .padding([6, 12]),
            );
        }
        container(main_col).width(Fill).height(Fill).into()
    }

    /// 任务行：名称+来源、进度条+分段条、大小、速度+火花线、剩余、状态、行内操作。
    /// 点行选中（SelectTask，描边高亮）；批量模式行首出现复选框。
    /// 0.10.1：无填充底色，只留浅色描边框与背景区分，选中态描边
    /// 加强为强调色；行高随密度三档变。
    fn task_row_new(&self, t: &GuiTask) -> Element<'_, Message> {
        let density = density_metrics(self.density());
        let name = task_display_name(t);
        let pct = if t.total > 0 {
            (t.downloaded as f32 / t.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let selected_row = self.detail_task == Some(t.id);
        let hist: Vec<f64> = self
            .task_speed_hist
            .get(&t.id)
            .map(|h| h.iter().copied().collect())
            .unwrap_or_default();
        let source_label = if t.yt_page { "视频" } else { "HTTP" };
        let mut name_cell = row![].spacing(6).align_y(iced::alignment::Vertical::Center);
        if self.batch_mode {
            let tid = t.id;
            name_cell = name_cell.push(
                checkbox(self.selected.contains(&tid))
                    .on_toggle(move |_| Message::BatchToggle(tid)),
            );
        }
        name_cell = name_cell.push(text(source_label).size(10));
        name_cell = name_cell.push(text(truncate_name(&name.chars().take(20).collect::<String>())).size(12.5));
        let mut actions = row![].spacing(4);
        match t.status.as_str() {
            "下载中" => {
                actions = actions.push(button(text("暂停").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::PauseTask(t.id)));
                actions = actions.push(button(text("取消").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::CancelTask(t.id)));
            }
            "已暂停" | "排队" => {
                actions = actions.push(button(text("继续").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::ResumeTask(t.id)));
            }
            "失败" => {
                actions = actions.push(button(text("重试").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::RetryTask(t.id)));
            }
            "完成" => {
                actions = actions.push(button(text("定位").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::RevealFile(t.out.clone())));
            }
            _ => {}
        }
        if !t.deleted {
            actions = actions.push(button(text("删除").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::DeleteTask(t.id)));
        } else {
            actions = actions.push(button(text("恢复").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::RestoreTask(t.id)));
            actions = actions.push(button(text("彻底删除").size(11)).padding([3, 7]).style(ghost_style).on_press(Message::PurgeTask(t.id)));
        }
        let row_el = container(
            row![
                name_cell.width(Length::FillPortion(5)),
                column![
                    progress_bar(0.0..=1.0, pct).girth(Length::Fixed(5.0)),
                    segment_strip(t, pct),
                    row![
                        text(format!("{} {:.0}%", t.status, pct * 100.0)).size(10.5),
                        text(fmt_speed(t.speed_bps)).size(10.5),
                    ]
                    .spacing(8),
                ]
                .spacing(3)
                .width(Length::FillPortion(4)),
                column![
                    text(human_size(t.downloaded)).size(11),
                    text(format!("/ {}", human_size(t.total))).size(10.5),
                ]
                .spacing(1)
                .width(Length::FillPortion(2)),
                column![text(eta_text(t)).size(11), sparkline(hist, 14.0)]
                    .spacing(2)
                    .width(Length::FillPortion(2)),
                actions.width(Length::FillPortion(4)),
            ]
            .spacing(10)
            .align_y(iced::alignment::Vertical::Center),
        )
        .padding([density.row_pad_y, 12.0])
        .style(move |theme: &Theme| {
            let p = theme.palette();
            container::Style {
                // 无填充底色（0.10.1）：只留浅色描边框区别于背景，
                // 选中态描边加强为强调色、加宽。
                background: None,
                border: iced::Border {
                    color: if selected_row {
                        p.primary
                    } else {
                        theme.extended_palette().background.strong.color
                    },
                    width: if selected_row { 1.5 } else { 1.0 },
                    radius: 8.0.into(),
                },
                ..Default::default()
            }
        });
        mouse_area(row_el)
            .on_press(Message::SelectTask(t.id))
            .into()
    }
    /// 视频列表右三列的宽度（表头和每行共用，对齐用）
    const TG_DATE_W: f32 = 110.0;
    const TG_SIZE_W: f32 = 80.0;
    const TG_ID_W: f32 = 70.0;

    /// 第一次点开 Telegram 页时才启动桥（懒启动，不用就不占进程）。桥起来后问一次登录状态。
    fn tg_ensure_bridge(&mut self) {
        if self.tg.bridge_started {
            return;
        }
        self.tg.bridge_started = true;
        let bridge = TelegramBridge::start();
        if let Some(err) = bridge.start_error.clone() {
            self.tg.status_line = err;
        }
        self.tg.bridge = Some(bridge);
        self.tg_send(serde_json::json!({"cmd": "status"}));
    }

    /// 给桥发一个命令（桥没起来就静默丢掉）。
    fn tg_send(&mut self, cmd: serde_json::Value) {
        if let Some(b) = self.tg.bridge.as_mut() {
            b.send(cmd);
        }
    }

    /// 把桥发来的事件全取出来，更新 Telegram 界面状态（每 300ms Tick 里调一次）。
    /// 照 egui 版 tg_poll_events 的逻辑来。
    fn tg_poll_events(&mut self) {
        let events = match self.tg.bridge.as_ref() {
            Some(b) => b.poll(),
            None => return,
        };
        for ev in events {
            use crate::telegram::TgEvent;
            match ev {
                TgEvent::Ready => {}
                TgEvent::Status {
                    api_id,
                    api_hash,
                    phone,
                    save_dir,
                    remember_session,
                    proxy_url,
                } => {
                    if self.tg.api_id.is_empty() {
                        self.tg.api_id = api_id;
                    }
                    if self.tg.api_hash.is_empty() {
                        self.tg.api_hash = api_hash;
                    }
                    if self.tg.phone.is_empty() {
                        self.tg.phone = phone;
                    }
                    if !save_dir.is_empty() {
                        self.tg.save_dir = save_dir;
                    }
                    if self.tg.proxy_url.is_empty() {
                        self.tg.proxy_url = proxy_url;
                    }
                    self.tg.remember_session = remember_session;
                }
                TgEvent::Authorized(ok) => {
                    self.tg.authorized = Some(ok);
                    self.tg.login_busy = false;
                    if ok {
                        self.tg.status_line = "已登录".to_string();
                        if !self.tg.dialogs_loaded {
                            self.tg_send(serde_json::json!({"cmd": "list_dialogs"}));
                        }
                    } else {
                        self.tg.status_line = "未登录".to_string();
                    }
                }
                TgEvent::CodeSent => {
                    self.tg.login_busy = false;
                    self.tg.status_line =
                        "验证码已发送，去手机 Telegram 查收，填进来点登录。".to_string();
                }
                TgEvent::SignedIn(ok) => {
                    self.tg.login_busy = false;
                    self.tg.authorized = Some(ok);
                    if ok {
                        self.tg.status_line = "已登录".to_string();
                        self.tg.code.clear();
                        self.tg.password.clear();
                        self.tg.need_password = false;
                        self.tg_send(serde_json::json!({"cmd": "list_dialogs"}));
                    } else {
                        self.tg.status_line =
                            "登录失败：验证码或密码不对，再试一次。".to_string();
                    }
                }
                TgEvent::NeedPassword => {
                    self.tg.login_busy = false;
                    self.tg.need_password = true;
                    self.tg.status_line =
                        "这个账号开了两步验证，在下面填两步密码再点登录。".to_string();
                }
                TgEvent::Error { op, message } => {
                    self.tg.login_busy = false;
                    self.tg.videos_loading = false;
                    self.tg.status_line = if op.is_empty() {
                        message
                    } else {
                        format!("{op}：{message}")
                    };
                }
                TgEvent::Dialogs(dialogs) => {
                    self.tg.dialogs = dialogs;
                    self.tg.dialogs_loaded = true;
                    self.tg.status_line =
                        format!("已登录，共 {} 个群/频道", self.tg.dialogs.len());
                }
                TgEvent::Videos {
                    group_id,
                    videos,
                } => {
                    self.tg.videos = videos;
                    self.tg.videos_loaded_for = Some(group_id);
                    self.tg.videos_loading = false;
                    self.tg.video_selected.clear();
                    self.tg.status_line = format!(
                        "{} 个视频（最近 500 条里大于 5MB 的）",
                        self.tg.videos.len()
                    );
                }
                TgEvent::Queue(queue) => {
                    self.tg.queue = queue;
                }
                TgEvent::Progress {
                    msg_id,
                    downloaded,
                    total,
                    speed,
                    avg,
                    status,
                } => {
                    if let Some(it) = self.tg.queue.iter_mut().find(|q| q.msg_id == msg_id) {
                        it.downloaded = downloaded;
                        it.total = total;
                        it.speed = speed;
                        it.avg = avg;
                        it.status = status;
                    }
                }
                TgEvent::Fatal(msg) => {
                    self.tg.status_line = msg;
                }
                TgEvent::Ok => {}
            }
        }
    }

    // ================= 终端（Phase 1 + 0.3.0 多会话 / SFTP） =================
    // 本地终端 + SSH 终端的接线：懒启动、hosts.json、Tick drain、
    // 尺寸换算、SSH 连接与 prompt 回答、SFTP 后台线程。渲染在 terminal_page()。

    /// 第一次点开终端页时读 hosts.json（没有文件就当空列表）。
    fn term_ensure_hosts(&mut self) {
        if self.term.hosts_loaded {
            return;
        }
        self.term.hosts_loaded = true;
        if let Ok(text) = std::fs::read_to_string(term_hosts_path()) {
            if let Ok(hosts) = serde_json::from_str::<Vec<SavedHost>>(&text) {
                self.term.hosts = hosts;
            }
        }
    }

    /// hosts.json 写回（只存 host/port/user，不存密码）。
    fn term_save_hosts(&self) {
        if let Ok(text) = serde_json::to_string_pretty(&self.term.hosts) {
            let _ = std::fs::create_dir_all(crate::yt::data_dir());
            let _ = std::fs::write(term_hosts_path(), text);
        }
    }

    /// 记一台主机：按 host+port+user 去重，没记过才追加并写盘。
    /// 点“连接”时调（连上之前就记，失败了下次也能一点重连）。
    /// 已记过的同名主机：新名字非空就把名字补上（弹窗里填了名字，
    /// 老 hosts.json 那条原来没名字），再写盘。
    fn term_remember_host(&mut self, name: String, host: String, port: u16, user: String) {
        if let Some(existing) = self
            .term
            .hosts
            .iter_mut()
            .find(|h| h.host == host && h.port == port && h.user == user)
        {
            if !name.trim().is_empty() && existing.name != name {
                existing.name = name;
                self.term_save_hosts();
            }
            return;
        }
        self.term.hosts.push(SavedHost { name, host, port, user });
        self.term_save_hosts();
    }

    /// 第一次点开终端页时起一个本地终端（懒启动，照 tg_ensure_bridge）。
    /// 之后会话列表空了（全关了）再点开，也补一个，不让终端页空着。
    fn term_ensure_local(&mut self) {
        if !self.term.sessions.is_empty() {
            return;
        }
        let (cols, rows) = self.term_size();
        match self.term.sessions.spawn_local(cols as u32, rows as u32) {
            Ok(_) => {
                self.apply_term_appearance();
                self.term.status_line = "本地终端运行中".to_string();
            }
            Err(e) => {
                self.term.status_line = format!("启动本地终端失败：{e}");
            }
        }
    }

    /// 关一个会话：TermSessions 发 Close 关通道、移出列表；是 SSH 会话
    /// 时顺带删掉它的提问通道与连接信息（prompts broker 一丢，工作线程
    /// 自己收尾），正在显示的提问也清掉；SFTP 绑在这路会话上时先断开。
    fn term_close_session(&mut self, id: u64) {
        // 先记下关掉的是不是 SSH 会话：下面会把它的 extra 和会话本身
        // 都移掉，事后就查不到了；状态行刷新要用它来决定“一个会话都
        // 不剩”时写哪句。
        let closed_was_ssh = self
            .term
            .sessions
            .get(id)
            .map(|s| s.kind == TermSessionKind::Ssh)
            .unwrap_or(false);
        if self.term.sftp.for_session == Some(id) {
            self.sftp_shutdown();
        }
        if self.term.prompt_session == Some(id) {
            self.term.prompt = None;
            self.term.prompt_session = None;
            self.term.prompt_password.clear();
        }
        self.term.ssh_extras.remove(&id);
        self.term.connecting_sessions.remove(&id);
        self.term.sessions.close(id);
        // × 关会话时 sessions.close 立刻把会话（连同事件接收端）移出
        // 列表，工作线程的 Exited 永远不会被 drain 到这个会话，状态行
        // 就停在旧文字上（比如最后一个终端都关了还写着“本地终端运行中”）。
        // 这里按关完之后剩下的当前会话重写状态行，让它始终说真话。
        self.term_refresh_status_after_close(closed_was_ssh);
    }

    /// 关掉一个会话后重写状态行：还有会话就反映当前选中的那个
    /// （运行中 / 已退出 / 报错），一个不剩就写一句中性的“已关闭”。
    fn term_refresh_status_after_close(&mut self, closed_was_ssh: bool) {
        let active = self.term.sessions.active_id.and_then(|id| {
            self.term.sessions.get(id).map(|s| {
                (
                    s.kind,
                    s.status.clone(),
                    self.term.connecting_sessions.contains(&id),
                )
            })
        });
        self.term.status_line = term_status_after_close(
            closed_was_ssh,
            active
                .as_ref()
                .map(|(kind, status, connecting)| (*kind, status, *connecting)),
        );
    }

    /// 折叠 / 展开工具侧栏（0.9.2 四工具统一）：翻状态、按当前窗口
    /// 尺寸重算 PTY、把新状态写回设置（`set_auth` 标脏，Tick 里存进
    /// settings.json，下次打开还保持）。活动轨固定 52px，不参与收放。
    fn toggle_sidebar(&mut self) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        self.persist_sidebar_state();
        self.term_apply_size();
    }

    /// 把侧栏折叠状态与宽度写回设置（新字段；老字段
    /// term_host_sidebar_collapsed 只作迁移读，不再写）。
    fn persist_sidebar_state(&mut self) {
        let mut auth = self.store.auth.clone();
        auth.sidebar_collapsed = Some(self.sidebar_collapsed);
        auth.sidebar_width = self.sidebar_width;
        self.store.set_auth(auth);
        // 设置草稿同步一份，免得下次 apply_settings 用旧草稿盖回去。
        self.settings_draft.sidebar_collapsed = Some(self.sidebar_collapsed);
        self.settings_draft.sidebar_width = self.sidebar_width;
    }

    /// 把文件传输面板高度写回设置（拖动松手时；草稿同步一份，
    /// 免得下次 apply_settings 用旧草稿盖回去，与侧栏同口径）。
    fn persist_sftp_panel_height(&mut self) {
        let mut auth = self.store.auth.clone();
        auth.sftp_panel_height = self.sftp_panel_h;
        self.store.set_auth(auth);
        self.settings_draft.sftp_panel_height = self.sftp_panel_h;
    }

    /// 文件传输面板实际渲染高：存的高度再按窗口高钳制，画布至少
    /// 留 SFTP_PANEL_CANVAS_MIN_H。布局与 term_area_size 共用这一个
    /// 数，格子数和画布实际像素不会对不上。
    fn effective_sftp_panel_h(&self) -> f32 {
        let avail = self.term.window_size.height
            - TITLE_BAR_H
            - STATUS_BAR_H
            - if self.show_panel { PANEL_H } else { 0.0 }
            - TERM_STATUS_H
            - 32.0
            - 10.0
            - SFTP_PANEL_HANDLE_H
            - SFTP_PANEL_CANVAS_MIN_H;
        self.sftp_panel_h.min(avail.max(SFTP_PANEL_MIN_H))
    }

    /// 去终端页并展开下半部文件传输面板（⌘3 不在终端页时、命令
    /// 面板、设置页入口共用）：按当前 SSH 会话开 SFTP，没连上只
    /// 显示门提示。
    fn open_sftp_panel(&mut self) {
        self.page = Page::Terminal;
        self.term_ensure_hosts();
        self.term_ensure_local();
        self.term.sftp_panel_open = true;
        self.sftp_rebind_if_needed();
        self.term_apply_size();
    }

    /// 面板开着且 SFTP 绑的不是当前活动会话时重绑（切会话/新建
    /// 会话/新连 SSH 后调用）：先断开旧的，再对当前会话试着开；
    /// 当前是本地会话或没连上时只留门提示，不报错。
    fn sftp_rebind_if_needed(&mut self) {
        if !self.term.sftp_panel_open {
            return;
        }
        if self.term.sftp.for_session != self.term.sessions.active_id {
            self.sftp_shutdown();
        }
        self.sftp_maybe_open();
    }

    /// 工具侧栏当前占的宽度：展开 = sidebar_width，折叠 0（工作区
    /// 占满腾出来的宽度）。和各侧栏的渲染条件是同一个状态，终端
    /// 格子数和画布实际像素不会对不上。
    fn effective_sidebar_width(&self) -> f32 {
        if self.sidebar_collapsed {
            0.0
        } else {
            self.sidebar_width
        }
    }

    /// 终端 canvas 占的主区尺寸（像素）：窗口宽 − 60 图标轨 −
    /// 终端页 container 左右 padding 16×2 − 主机边栏（展开 220 /
    /// 收起 0）− 边栏与主区间距 8；窗口高 − 标题栏高 36 − 状态行
    /// 高 18 − 上下 padding 16×2 − 终端页列间距 10。
    /// 0.8.0：标签栏搬进窗口级标题栏，终端页内不再扣“标签栏与内容
    /// 之间的 8px 间距”，高度公式从 0.7.1 的“窗口高 − 104”变成
    /// “窗口高 − 96”（36 标题栏 + 18 状态行 + 32 padding + 10
    /// 列间距）。1024×768 画布 704×672、1600×900 画布 1280×804；
    /// 行数不变，仍是 39 / 47 行（多了 8px，不够跨过一个 16.9px 的行高）。
    /// macOS 上 fullsize_content_view 让 Iced 内容区包含原来系统标题栏
    /// 的高度，但 window_size 取的是可绘制区尺寸，所以 H − 96 的公式
    /// 在 macOS 和 Linux 下一致。
    /// 宽度必须把主机边栏扣掉：0.4.0 只扣了侧边栏和 padding，算出的
    /// 格子数比画布实际能放的多，终端文字会被右边界切掉。
    fn term_area_size(&self) -> Size {
        let w = (self.term.window_size.width
            - MAIN_SIDEBAR_W
            - 32.0
            - self.effective_sidebar_width()
            - 8.0)
            .max(100.0);
        let h = (self.term.window_size.height
            - TITLE_BAR_H
            - STATUS_BAR_H
            - if self.show_panel { PANEL_H } else { 0.0 }
            - TERM_STATUS_H
            - 32.0
            - 10.0
            // 0.10.3：文件面板展开时画布只占上半部，扣面板高 +
            // 分隔条（与 terminal_page 布局同一个 effective 数）。
            - if self.term.sftp_panel_open {
                self.effective_sftp_panel_h() + SFTP_PANEL_HANDLE_H
            } else {
                0.0
            })
            .max(60.0);
        Size::new(w, h)
    }

    /// 主区能放下的格子数（和渲染用的 cell_size 同一套数学）。
    fn term_size(&self) -> (u16, u16) {
        cols_rows_for(self.term_area_size(), self.term_font_size())
    }

    /// 把一段文本（IME Commit）原样发进当前会话并滚到底。
    fn term_send_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(session) = self.term.sessions.active() {
            let _ = session.handle.input.send(text.as_bytes().to_vec());
            if session.term.display_offset() > 0 {
                session.term.scroll_to_bottom();
            }
        }
    }

    /// 按当前窗口尺寸重算 PTY：每个会话都 resize 网格，但 Resize
    /// 控制只在尺寸真变时下发（0.9.5 去重；侧栏/面板开关等
    /// 布局动作频繁调用这里，重复下发只让 shell 反复重绘）。
    fn term_apply_size(&mut self) {
        let (cols, rows) = self.term_size();
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.resize(cols, rows);
            if resize_needs_send(session.last_sent_size, cols as u32, rows as u32) {
                session.last_sent_size = Some((cols as u32, rows as u32));
                let _ = session.handle.control.send(SessionControl::Resize {
                    cols: cols as u32,
                    rows: rows as u32,
                });
            }
        }
    }

    /// 快速排空每个会话的事件（0.9.5：TermTick 约 16ms，只在终端页
    /// 调）：Output 合并后 feed 进对应会话的 TermState（同批连续输出
    /// 拼成一块只 feed 一次，版本只 bump 一次，回写保序）；Exited /
    /// Error → 该会话的 SessionStatus。单帧解析预算：每会话 256KiB、
    /// 全局 1MiB，超量留到下一帧——洪流输出（yes/cat 大文件）不能占满
    /// GUI 线程饿死输入；多会话按 drain_cursor 轮转优先。SSH 会话：
    /// 收到第一批输出 = shell 已打开，连接成功。SFTP 绑在这路会话上
    /// 时先断开。回滚时保持位置不动（alacritty 自身语义）。
    fn term_poll_events(&mut self) {
        const PER_SESSION_BUDGET: usize = 256 * 1024;
        const GLOBAL_BUDGET: usize = 1024 * 1024;
        // 先只收事件、记结果：sessions 和 ssh_extras 是 TermUi 里两个
        // 并列的字段，循环里同时借会打架，所以收完再统一处理。
        struct Drained {
            id: u64,
            got_output: bool,
            exited: Option<Option<i32>>,
            error: Option<String>,
        }
        let mut drained = Vec::new();
        let mut global_remaining = GLOBAL_BUDGET;
        let count = self.term.sessions.sessions.len();
        let start = if count == 0 {
            0
        } else {
            let start = self.term.drain_cursor % count;
            self.term.drain_cursor = self.term.drain_cursor.wrapping_add(1);
            start
        };
        for offset in 0..count {
            let session = &mut self.term.sessions.sessions[(start + offset) % count];
            let mut item = Drained {
                id: session.id,
                got_output: false,
                exited: None,
                error: None,
            };
            let budget = PER_SESSION_BUDGET.min(global_remaining);
            let mut fed = 0usize;
            let mut fully_drained = true;
            if budget == 0 {
                fully_drained = false;
            } else {
                let mut merged: Vec<u8> = Vec::new();
                while let Ok(ev) = session.handle.events.try_recv() {
                    match ev {
                        TermEvent::Output(bytes) => {
                            item.got_output = true;
                            merged.extend_from_slice(&bytes);
                            if merged.len() >= budget {
                                // 预算到顶：先 feed 已合并的，剩余事件
                                // 留到下一帧（16ms 后），输入不被饿死。
                                fed += merged.len();
                                session.feed_output(&merged);
                                merged.clear();
                                fully_drained = false;
                                break;
                            }
                        }
                        TermEvent::Exited(code) => {
                            if !merged.is_empty() {
                                fed += merged.len();
                                session.feed_output(&merged);
                                merged.clear();
                            }
                            item.exited = Some(code);
                            if let Some(status) =
                                SessionStatus::from_event(&TermEvent::Exited(code))
                            {
                                session.status = status;
                            }
                        }
                        TermEvent::Error(msg) => {
                            if !merged.is_empty() {
                                fed += merged.len();
                                session.feed_output(&merged);
                                merged.clear();
                            }
                            item.error = Some(msg.clone());
                            if let Some(status) =
                                SessionStatus::from_event(&TermEvent::Error(msg))
                            {
                                session.status = status;
                            }
                        }
                    }
                }
                if !merged.is_empty() {
                    fed += merged.len();
                    session.feed_output(&merged);
                }
            }
            global_remaining = global_remaining.saturating_sub(fed);
            // 这一轮 drain 完了才清未读计数；预算截断时留着，下一帧
            // drain 完再清（徽标语义不变）。
            if fully_drained {
                session
                    .handle
                    .pending_activity
                    .store(0, std::sync::atomic::Ordering::Relaxed);
            }
            drained.push(item);
        }
        for item in drained {
            if item.got_output {
                let mut became_connected = false;
                if let Some(extra) = self.term.ssh_extras.get_mut(&item.id) {
                    if extra.status != "已连接" {
                        extra.status = "已连接".to_string();
                        became_connected = true;
                    }
                }
                if became_connected {
                    self.term.connecting_sessions.remove(&item.id);
                    self.term.status_line = "SSH 已连接".to_string();
                    // 文件面板开着且这路是活动会话：刚连上就把 SFTP
                    // 打开，不用用户再开关一次面板。
                    if self.term.sessions.active_id == Some(item.id) {
                        self.sftp_rebind_if_needed();
                    }
                }
            }
            if let Some(code) = item.exited {
                if self.term.sftp.for_session == Some(item.id) {
                    self.sftp_shutdown();
                }
                let is_ssh = self.term.ssh_extras.remove(&item.id).is_some();
                self.term.connecting_sessions.remove(&item.id);
                if self.term.prompt_session == Some(item.id) {
                    self.term.prompt = None;
                    self.term.prompt_session = None;
                    self.term.prompt_password.clear();
                }
                if item.error.is_none() {
                    self.term.status_line = match (is_ssh, code) {
                        (true, _) => "SSH 会话已结束".to_string(),
                        (false, Some(c)) => format!("本地终端已退出（退出码 {c}）"),
                        (false, None) => "本地终端已退出".to_string(),
                    };
                }
            }
            if let Some(msg) = item.error {
                if self.term.sftp.for_session == Some(item.id) {
                    self.sftp_shutdown();
                }
                self.term.ssh_extras.remove(&item.id);
                self.term.connecting_sessions.remove(&item.id);
                if self.term.prompt_session == Some(item.id) {
                    self.term.prompt = None;
                    self.term.prompt_session = None;
                    self.term.prompt_password.clear();
                }
                self.term.status_line = msg;
            }
        }
    }

    /// 每 300ms Tick 里 drain 各路 SSH 会话的 prompts 通道（不管在哪个页
    /// 都读，通道只有 8 个位置，不读会堵住连接）。一次只取一个显示，
    /// 答完再取下一个（broker 一次只问一个问题）；记下提问属于哪路会话，
    /// 回答时找对 broker，会话已关就只清提问。
    fn term_poll_prompts(&mut self) {
        if self.term.prompt.is_some() {
            return;
        }
        let mut ids: Vec<u64> = self.term.ssh_extras.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let Some(extra) = self.term.ssh_extras.get_mut(&id) else {
                continue;
            };
            if let Ok(prompt) = extra.remainder.prompts.try_recv() {
                self.term.prompt_password.clear();
                self.term.prompt = Some(prompt);
                self.term.prompt_session = Some(id);
                return;
            }
        }
    }

    /// 点“连接”：按表单建 SshConnect（cols/rows 用当前窗口算出的值），
    /// 调 ssh::connect（立即返回，连接跑在工作线程上）；I/O 句柄拆出来
    /// 登记进 TermSessions（名字 `user@host:port`），提问通道和连接信息
    /// 留在 ssh_extras 里；主机去重（host+port+user）后存进 hosts.json；
    /// 状态行写“正在连接…”。每点一次就新增一路会话，不顶掉已有的：
    /// 正在连别的也不拦（connecting_sessions 每路各记各的）。
    fn term_ssh_connect(&mut self) {
        let host = self.term.ssh_form.host.trim().to_string();
        let user = self.term.ssh_form.user.trim().to_string();
        if host.is_empty() || user.is_empty() {
            self.term.status_line = "先填主机和用户名。".to_string();
            return;
        }
        let port: u16 = self.term.ssh_form.port.trim().parse().unwrap_or(22);
        let auth = match self.term.ssh_form.auth_kind {
            SshAuthKind::Password => SshAuth::Password(self.term.ssh_form.password.clone()),
            SshAuthKind::Key => SshAuth::Key {
                path: PathBuf::from(self.term.ssh_form.key_path.trim()),
                passphrase: if self.term.ssh_form.password.is_empty() {
                    None
                } else {
                    Some(self.term.ssh_form.password.clone())
                },
            },
        };
        let (cols, rows) = self.term_size();
        let session = term_ssh::connect(SshConnect {
            host: host.clone(),
            port,
            user: user.clone(),
            auth,
            cols: cols as u32,
            rows: rows as u32,
        });
        let (handle, remainder) = session.split();
        // 标签名：弹窗里填了名字就用名字，空了用 user@host:port。
        let name = if self.term.ssh_form.name.trim().is_empty() {
            format!("{user}@{host}:{port}")
        } else {
            self.term.ssh_form.name.trim().to_string()
        };
        let id = self.term.sessions.add_ssh(
            name,
            TermState::new(cols, rows),
            handle,
        );
        self.apply_term_appearance();
        self.term.ssh_extras.insert(
            id,
            SshExtra {
                remainder,
                status: "正在连接…".to_string(),
            },
        );
        // 每路连接各记各的：已有一路在连也不拦着再连一台。
        self.term.connecting_sessions.insert(id);
        self.term.show_new_host = false;
        self.term.focused = true;
        // 主机去重（host+port+user）后存进 hosts.json，只存名字+三项，不存密码。
        // 名字非空才记名字：空名字的主机不占名字位，边栏显示 user@host:port。
        let saved_name = self.term.ssh_form.name.trim().to_string();
        self.term_remember_host(saved_name, host, port, user);
        // 密码/口令只留在内存里用一次，弹窗关了就清掉，不留着。
        self.term.ssh_form.password.clear();
        self.term.status_line = "正在连接…".to_string();
        // 文件面板开着：新会话成了活动会话，先断开绑在旧会话上的
        // SFTP；这路连上后（became_connected）再自动打开。
        self.sftp_rebind_if_needed();
    }

    /// 回答当前显示的 SSH prompt（信任/取消/密码三路共用）：按提问所属
    /// 会话找 broker 回答，答完清掉 prompt 和现填的密码，下一个 Tick
    /// 再取下一个提问。会话已经不在了（断开过）就只清 prompt，不回答。
    fn term_answer_prompt(&mut self, reply: ConnectionPromptReply) {
        let Some(prompt) = self.term.prompt.take() else {
            return;
        };
        let request_id = ssh_prompt_request_id(&prompt);
        let session_id = self.term.prompt_session.take();
        if let Some(id) = session_id {
            if let Some(extra) = self.term.ssh_extras.get(&id) {
                extra.remainder.answer(request_id, reply);
            }
        }
        self.term.prompt_password.clear();
    }

    // ================= SFTP 双栏（0.3.0） =================
    // open / list_dir / download / upload 都会阻塞调用线程，所以全在
    // 后台线程调（结果经 SftpBgResult 通道回 GUI）；GUI 线程只在 Tick
    // 里 try_recv 事件（进度 / 提问）+ answer_question。
    // 传输不进 TaskStore 任务队列：那是 HTTP 直链/m3u8 引擎，SFTP 走
    // 另一套 worker + 断点续传记录，硬塞要改两套状态机；进度和传输
    // 历史直接显示在这个面板里。

    /// 当前选中的 SSH 会话是不是已连接、连接信息（共享 handle + 指纹
    /// + endpoint）拿到了：SFTP tab 的可用条件。返回会话 id 和连接信息。
    fn active_ssh_connection(&self) -> Option<(u64, SshConnection)> {
        let id = self.term.sessions.active_id?;
        let session = self.term.sessions.get(id)?;
        if session.kind != TermSessionKind::Ssh {
            return None;
        }
        let extra = self.term.ssh_extras.get(&id)?;
        if extra.status != "已连接" {
            return None;
        }
        let conn = extra.remainder.connection.lock().ok()?.clone()?;
        Some((id, conn))
    }

    /// 在当前选中的 SSH 会话上打开 SFTP（后台线程跑 open，45 秒超时
    /// 在里面）。没连上 SSH、已在开、已开好时什么都不做——面板里只
    /// 显示提示，不在这里报错。
    fn sftp_maybe_open(&mut self) {
        if self.term.sftp.session.is_some() || self.term.sftp.opening {
            return;
        }
        let Some((id, conn)) = self.active_ssh_connection() else {
            return;
        };
        self.term.sftp.opening = true;
        self.term.sftp.open_error = None;
        self.term.sftp.for_session = Some(id);
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = SftpSession::open(conn.handle, &conn.endpoint, &conn.fingerprint)
                .map(Arc::new);
            let _ = tx.send(SftpBgResult::Opened(result));
        });
    }

    /// 断开 SFTP：worker 关掉，会话状态清掉（本地目录和传输历史留着）。
    /// SSH 会话退出/关闭时也调这个（先断 SFTP 再关终端）。
    fn sftp_shutdown(&mut self) {
        if let Some(session) = self.term.sftp.session.take() {
            session.shutdown();
        }
        self.term.sftp.for_session = None;
        self.term.sftp.opening = false;
        self.term.sftp.connected = false;
        self.term.sftp.remote_entries.clear();
        self.term.sftp.remote_selected = None;
        self.term.sftp.remote_loading = false;
        self.term.sftp.progress = None;
        self.term.sftp.busy = false;
        self.term.sftp.question = None;
    }

    /// 读本地当前目录（std::fs，同步，很快，直接在 GUI 线程读）。
    fn sftp_refresh_local(&mut self) {
        match list_local_dir(&self.term.sftp.local_dir) {
            Ok(mut entries) => {
                let show_hidden = self.store.auth.sftp_show_hidden;
                entries.retain(|e| sftp_entry_visible(&e.name, show_hidden));
                self.term.sftp.local_entries = entries;
                self.term.sftp.local_error = None;
            }
            Err(e) => {
                self.term.sftp.local_entries.clear();
                self.term.sftp.local_error = Some(e);
            }
        }
        if self
            .term
            .sftp
            .local_selected
            .is_some_and(|i| i >= self.term.sftp.local_entries.len())
        {
            self.term.sftp.local_selected = None;
        }
    }

    /// 列远程当前目录（后台线程跑 list_dir，结果经通道回来）。
    fn sftp_spawn_list(&mut self) {
        let Some(session) = self.term.sftp.session.clone() else {
            return;
        };
        if self.term.sftp.remote_loading || !self.term.sftp.connected {
            return;
        }
        self.term.sftp.remote_loading = true;
        self.term.sftp.remote_error = None;
        let path = self.term.sftp.remote_dir.clone();
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = session.list_dir(&path);
            let _ = tx.send(SftpBgResult::Listed(result));
        });
    }

    /// 下载远程选中项到本地当前目录（后台线程；进度经 SftpEvent 回来）。
    fn sftp_start_download(&mut self) {
        if self.term.sftp.busy || !self.term.sftp.connected {
            return;
        }
        let Some(session) = self.term.sftp.session.clone() else {
            return;
        };
        let Some(i) = self.term.sftp.remote_selected else {
            self.term.sftp.notice = "先在右侧选一个远程文件或目录。".to_string();
            return;
        };
        let Some(entry) = self.term.sftp.remote_entries.get(i) else {
            return;
        };
        let Ok(remote) = join_remote_path(&self.term.sftp.remote_dir.clone(), &entry.name)
        else {
            return;
        };
        let local = self.term.sftp.local_dir.clone();
        let name = entry.name.clone();
        self.term.sftp.busy = true;
        self.term.sftp.progress = None;
        self.term.sftp.notice = format!("正在下载 {name}…");
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = session.download(&remote, &local);
            let _ = tx.send(SftpBgResult::TransferDone(result));
        });
    }

    /// 上传本地选中项到远程当前目录（后台线程；进度经 SftpEvent 回来）。
    fn sftp_start_upload(&mut self) {
        if self.term.sftp.busy || !self.term.sftp.connected {
            return;
        }
        let Some(session) = self.term.sftp.session.clone() else {
            return;
        };
        let Some(i) = self.term.sftp.local_selected else {
            self.term.sftp.notice = "先在左侧选一个本地文件或目录。".to_string();
            return;
        };
        let Some(entry) = self.term.sftp.local_entries.get(i) else {
            return;
        };
        let local = self.term.sftp.local_dir.join(&entry.name);
        let remote = self.term.sftp.remote_dir.clone();
        let name = entry.name.clone();
        self.term.sftp.busy = true;
        self.term.sftp.progress = None;
        self.term.sftp.notice = format!("正在上传 {name}…");
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = session.upload(&local, &remote);
            let _ = tx.send(SftpBgResult::TransferDone(result));
        });
    }

    /// 回答当前显示的 SFTP 提问（覆盖 / 跳过 / 重试 / 从头重传 / 取消）：
    /// 答完清掉提问，传输继续等 worker 的下一步事件。
    fn sftp_answer_question(&mut self, choice: TransferChoice) {
        let Some(question) = self.term.sftp.question.take() else {
            return;
        };
        if let Some(session) = &self.term.sftp.session {
            let _ = session.answer_question(
                question.id(),
                TransferAnswer::new(choice, false),
            );
        }
    }

    /// 传输历史记一条（最新的在前，最多留 8 条）。
    fn sftp_history_push(&mut self, line: String) {
        self.term.sftp.history.insert(0, line);
        self.term.sftp.history.truncate(8);
    }

    /// 每 300ms Tick 里 drain SFTP 的后台结果和会话事件（只在终端页调）：
    /// Opened → 记下会话、读本地目录，等 Connected 事件拿 home 再列
    /// 远程目录；Listed → 远程列表；TransferDone → 记历史、刷新两栏；
    /// Progress → 进度条；Question → 弹提问对话框；Disconnected →
    /// 记一句提示。open 时 SSH 会话已被关掉的过期结果直接丢掉（刚开
    /// 好的会话也随手关掉，不留孤儿 worker）。
    fn sftp_poll(&mut self) {
        while let Ok(result) = self.term.sftp.rx.try_recv() {
            match result {
                SftpBgResult::Opened(result) => {
                    if !self.term.sftp.opening {
                        if let Ok(session) = result {
                            session.shutdown();
                        }
                        continue;
                    }
                    self.term.sftp.opening = false;
                    match result {
                        Ok(session) => {
                            self.term.sftp.session = Some(session);
                            self.term.sftp.open_error = None;
                            self.sftp_refresh_local();
                        }
                        Err(e) => {
                            self.term.sftp.session = None;
                            self.term.sftp.for_session = None;
                            self.term.sftp.open_error = Some(e);
                        }
                    }
                }
                SftpBgResult::Listed(result) => {
                    self.term.sftp.remote_loading = false;
                    match result {
                        Ok(mut entries) => {
                            let show_hidden = self.store.auth.sftp_show_hidden;
                            entries.retain(|e| sftp_entry_visible(&e.name, show_hidden));
                            self.term.sftp.remote_entries = entries;
                            self.term.sftp.remote_error = None;
                        }
                        Err(e) => {
                            self.term.sftp.remote_error = Some(e);
                        }
                    }
                    if self
                        .term
                        .sftp
                        .remote_selected
                        .is_some_and(|i| i >= self.term.sftp.remote_entries.len())
                    {
                        self.term.sftp.remote_selected = None;
                    }
                }
                SftpBgResult::TransferDone(result) => {
                    self.term.sftp.busy = false;
                    self.term.sftp.progress = None;
                    match result {
                        Ok(summary) => {
                            let dir = if summary.direction == TransferDirection::Download {
                                "下载"
                            } else {
                                "上传"
                            };
                            self.sftp_history_push(format!(
                                "{dir}完成：成功 {} 个，跳过 {} 个，失败 {} 个",
                                summary.succeeded, summary.skipped, summary.failed
                            ));
                            self.term.sftp.notice = if summary.is_success() {
                                format!("{dir}完成")
                            } else {
                                format!("{dir}完成，但有 {} 个失败", summary.failed)
                            };
                            self.sftp_refresh_local();
                            self.sftp_spawn_list();
                        }
                        Err(e) => {
                            self.sftp_history_push(format!("传输失败：{e}"));
                            self.term.sftp.notice = format!("传输失败：{e}");
                        }
                    }
                }
            }
        }
        let Some(session) = self.term.sftp.session.clone() else {
            return;
        };
        while let Some(event) = session.try_recv() {
            match event {
                SftpEvent::Connected { home } => {
                    self.term.sftp.connected = true;
                    self.term.sftp.home = home.clone();
                    if self.term.sftp.remote_dir.is_empty() {
                        self.term.sftp.remote_dir = home;
                    }
                    self.term.sftp.notice = "SFTP 已连接".to_string();
                    self.sftp_spawn_list();
                }
                SftpEvent::Disconnected(msg) => {
                    self.term.sftp.connected = false;
                    self.term.sftp.notice = msg;
                }
                SftpEvent::Progress(progress) => {
                    let done = matches!(
                        progress.phase(),
                        TransferPhase::Completed | TransferPhase::Stopped
                    );
                    self.term.sftp.progress = Some(progress);
                    if done {
                        self.term.sftp.busy = false;
                    }
                }
                SftpEvent::Question(question) => {
                    self.term.sftp.question = Some(question);
                }
                SftpEvent::Notice(msg) => {
                    self.term.sftp.notice = msg;
                }
                SftpEvent::Idle => {}
            }
        }
    }

    /// 视频列表按当前排序 + 搜索过滤后的结果（搜不到就空列表）。
    /// 搜索：纯数字按消息 id 精确找，否则按标题文字包含。
    fn tg_visible_videos(&self) -> Vec<TgVideo> {
        let mut list = self.tg.videos.clone();
        let q = self.tg.video_search.trim();
        if !q.is_empty() {
            if let Ok(id) = q.parse::<i64>() {
                list.retain(|v| v.msg_id == id);
            } else {
                list.retain(|v| v.text.contains(q));
            }
        }
        let desc = self.tg.video_sort_desc;
        match self.tg.video_sort {
            TgVideoSort::Size => {
                if desc {
                    list.sort_by(|a, b| b.size.cmp(&a.size));
                } else {
                    list.sort_by(|a, b| a.size.cmp(&b.size));
                }
            }
            TgVideoSort::Date => {
                if desc {
                    list.sort_by(|a, b| b.date.cmp(&a.date));
                } else {
                    list.sort_by(|a, b| a.date.cmp(&b.date));
                }
            }
            TgVideoSort::Id => {
                if desc {
                    list.sort_by(|a, b| b.msg_id.cmp(&a.msg_id));
                } else {
                    list.sort_by(|a, b| a.msg_id.cmp(&b.msg_id));
                }
            }
        }
        list
    }

    /// 勾中的视频拼成 queue_add 要的 JSON 数组。
    fn tg_selected_videos_json(&self) -> Vec<serde_json::Value> {
        self.tg
            .videos
            .iter()
            .filter(|v| self.tg.video_selected.contains(&v.msg_id))
            .map(|v| {
                serde_json::json!({
                    "msg_id": v.msg_id, "group_id": v.group_id,
                    "size": v.size, "text": v.text, "date": v.date,
                })
            })
            .collect()
    }

    /// 队列里一行的状态列：下载中显示剩余时间，已完成显示完成时间，其余显示状态。
    fn tg_queue_status_text(it: &TgQueueItem) -> String {
        match it.status.as_str() {
            "下载中" => {
                if it.total > it.downloaded && it.speed > 0.0 {
                    fmt_eta_secs((it.total - it.downloaded) as f64 / it.speed)
                } else {
                    "下载中".to_string()
                }
            }
            "已完成" => match &it.finish_time {
                Some(t) => format!("完成 {t}"),
                None => "已完成".to_string(),
            },
            "已暂停" => "已暂停".to_string(),
            "失败" => {
                if it.error.is_empty() {
                    "失败".to_string()
                } else {
                    format!("失败：{}", it.error)
                }
            }
            "已取消" => "已取消".to_string(),
            _ => it.status.clone(),
        }
    }

    /// Telegram 页：顶栏（标题 + 登录状态 + 刷新/退出）+ 状态行 + 登录表单 / 群+视频+队列。
    fn telegram_page(&self) -> Element<'_, Message> {
        // 0.9.0：登录融入工作区——顶部登录带/账号条，下方频道列表 + 视频/队列。
        let mut col = column![].spacing(8).height(Fill);
        if self.tg.authorized == Some(true) {
            col = col.push(self.tg_account_bar());
        } else {
            col = col.push(self.tg_login_band());
        }
        if !self.tg.status_line.is_empty() {
            col = col.push(text(&self.tg.status_line).size(12));
        }
        // 视频卡高度按窗口高取定值（下限 210）：FillPortion 在
        // 嵌套容器里会塌成内容高，矮窗口下表格被压没；定值保证
        // 表格区始终有可视行，队列区吃剩余高度。
        let video_h = (self.term.window_size.height * 0.36).max(210.0);
        let right = column![
            container(self.tg_video_card()).height(Length::Fixed(video_h)),
            self.tg_queue_toolbar(),
            container(self.tg_queue_list()).height(Fill),
        ]
        .spacing(8)
        .width(Fill)
        .height(Fill);
        // 0.9.2：频道/群列表改成视频区顶行的下拉，左侧列去掉，
        // 宽度全给视频表与队列。
        col = col.push(right);
        container(col)
            .padding([10, 12])
            .width(Fill)
            .height(Fill)
            .into()
    }

    /// 已登录：顶部账号条（原保存目录行并入）。
    fn tg_account_bar(&self) -> Element<'_, Message> {
        let dir_txt = if self.tg.save_dir.is_empty() {
            "（默认下载目录）".to_string()
        } else {
            self.tg.save_dir.clone()
        };
        container(
            column![
                row![
                    row![icon_colored(Icon::Check, 14.0, Some(iced::Color::from_rgb8(0x22,0xC5,0x5E))), text("已登录").size(12.5)].spacing(4).align_y(iced::alignment::Vertical::Center),
                    container(
                        text(format!("{} · 保存到 {}", self.tg.phone, dir_txt))
                            .size(11.5)
                            .wrapping(iced::widget::text::Wrapping::None),
                    )
                    .width(Fill)
                    .clip(true),
                    button(text("保存目录…").size(11.5).wrapping(iced::widget::text::Wrapping::None)).on_press(Message::TgPickSaveDir),
                    button(text("打开目录").size(11.5).wrapping(iced::widget::text::Wrapping::None)).on_press(Message::TgOpenSaveDir),
                    button(text("刷新群列表").size(11.5).wrapping(iced::widget::text::Wrapping::None)).on_press(Message::TgRefreshDialogs),
                    button(text("退出登录").size(11.5).wrapping(iced::widget::text::Wrapping::None)).on_press(Message::TgLogout),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                row![
                    // 已登录也要能改代理（0.9.2）：改完点「应用代理」保存并重连
                    text("TG 代理").size(11.5),
                    text_input("socks5://127.0.0.1:20170", &self.tg.proxy_url)
                        .on_input(Message::TgProxy)
                        .padding(INPUT_PADDING)
                        .width(Fill),
                    button(text("应用代理").size(12).wrapping(iced::widget::text::Wrapping::None)).padding([6, 12]).style(ghost_style).on_press(Message::TgApplyProxy),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(6),
        )
        .padding([8, 12])
        .style(container::rounded_box)
        .width(Fill)
        .into()
    }

    /// 未登录：紧凑登录带（两行短字段 + 就地说明），融入工作区顶部。
    fn tg_login_band(&self) -> Element<'_, Message> {
        let busy = self.tg.login_busy;
        fn field<'a>(
            label: &'static str,
            hint: &'static str,
            input: Element<'a, Message>,
        ) -> Element<'a, Message> {
            column![text(label).size(10.5), input, text(hint).size(10)]
                .spacing(2)
                .into()
        }
        let row1 = row![
            field(
                "api_id",
                "在 my.telegram.org 申请",
                text_input("12345678", &self.tg.api_id)
                    .on_input(Message::TgApiId)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(110.0))
                    .into(),
            ),
            field(
                "api_hash",
                "与 api_id 同页获取",
                text_input("32 位哈希", &self.tg.api_hash)
                    .on_input(Message::TgApiHash)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(200.0))
                    .into(),
            ),
            field(
                "手机号",
                "带国家码，如 +86…",
                text_input("+86 138…", &self.tg.phone)
                    .on_input(Message::TgPhone)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(150.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                button(text("发送验证码").size(12))
                    .padding([6, 14])
                    .style(ghost_style)
                    .on_press_maybe((!busy).then_some(Message::TgSendCode)),
                text("").size(10),
            ]
            .spacing(2),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Top);
        let row2 = row![
            field(
                "保存目录",
                "视频下载落点",
                text_input("", &self.tg.save_dir)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(180.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                button(text("选择…").size(12))
                    .padding([6, 14])
                    .style(ghost_style)
                    .on_press(Message::TgPickSaveDir),
                text("").size(10),
            ]
            .spacing(2),
            field(
                "验证码",
                "Telegram 官方账号发来",
                text_input("5 位数字", &self.tg.code)
                    .on_input(Message::TgCode)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(110.0))
                    .into(),
            ),
            field(
                "二步验证密码",
                if self.tg.need_password {
                    "账号开了二步验证，必填"
                } else {
                    "没开可留空"
                },
                text_input("", &self.tg.password)
                    .on_input(Message::TgPassword)
                    .secure(true)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(150.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                checkbox(self.tg.remember_session)
                    .label("记住会话")
                    .on_toggle(Message::TgRemember),
                text("").size(10),
            ]
            .spacing(2),
            column![
                text("").size(10.5),
                button(text("登录").size(12))
                    .padding([6, 14])
                    .on_press_maybe(
                        (!busy && !self.tg.code.trim().is_empty())
                            .then_some(Message::TgSignIn),
                    )
                    .style(button::primary),
                text("").size(10),
            ]
            .spacing(2),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Top);
        // 第三行：TG 代理（0.9.2）。grammers 直连不走系统代理，直连被重置时
        // 在这里填 HapFQ 的 SOCKS 地址；留空直连。
        // 0.10.5：未登录也要有「应用代理」（用户标注按键没了——此前只有
        // 已登录账号条里有，未登录登录带只有输入框、改了无处应用）。
        let row3 = row![
            field(
                "TG 代理（SOCKS5）",
                "留空直连；连不上时填 HapFQ 的 SOCKS 地址",
                text_input("socks5://127.0.0.1:20170", &self.tg.proxy_url)
                    .on_input(Message::TgProxy)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(230.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                button(text("应用代理").size(12))
                    .padding([6, 12])
                    .style(ghost_style)
                    .on_press(Message::TgApplyProxy),
                text("").size(10),
            ]
            .spacing(2),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Top);
        let mut col = column![
            row1,
            row2,
            row3,
            text("会话只存本机 ~/.hapcd，首次登录后免重复登录；桌面版配置会自动搬入，不用重填。")
                .size(11),
        ]
        .spacing(8);
        if self.tg.status_line.starts_with("代理已保存") {
            col = col.push(text(self.tg.status_line.clone()).size(11));
        }
        if busy {
            col = col.push(text("正在联系 Telegram…").size(12));
        }
        container(col)
            .padding([10, 12])
            .style(container::rounded_box)
            .width(Fill)
            .into()
    }

    /// 排序表头按钮：当前键带 ▼/▲，点当前键反向，点别的键切过去（默认方向照 egui 版）。
    fn tg_sort_button(&self, label: &str, key: TgVideoSort, width: f32) -> Element<'_, Message> {
        let mark = if self.tg.video_sort == key {
            if self.tg.video_sort_desc {
                " ▼"
            } else {
                " ▲"
            }
        } else {
            ""
        };
        button(text(format!("{label}{mark}")).size(12))
            .style(button::text)
            .width(Length::Fixed(width))
            .on_press(Message::TgSort(key))
            .into()
    }

    /// 0.7.3：标题列里标题文本的可用宽度（px）。窗口宽 − 活动轨
    /// − 工具侧栏（有效宽，折叠为 0）− 页面左右 padding 24
    /// − 卡片 padding 20 − 表框 2 − 日期/大小/消息 id 三列
    ///（定宽 + 单元格内边距 16）− 列间隙 3 − 标题单元格内边距 16
    /// − 复选框及间距 26 − 安全余量 8。0.9.2：频道/群列已改下拉、
    /// 不再扣那 280px；标题单元格另有 clip 兜底，算宽偏差也不会
    /// 压到日期列上。
    /// 多扣 8px 安全余量：宁可多截一个字，也不让标题溢出换行。
    fn tg_title_text_width(&self) -> f32 {
        let w = self.term.window_size.width;
        let fixed = MAIN_SIDEBAR_W
            + self.effective_sidebar_width()
            + 24.0
            + 20.0
            + 2.0
            + (Self::TG_DATE_W + 16.0)
            + (Self::TG_SIZE_W + 16.0)
            + (Self::TG_ID_W + 16.0)
            + 3.0
            + 16.0
            + 26.0
            + 8.0;
        (w - fixed).max(120.0)
    }

    /// 0.7.3：视频表表头（网格）：标题列 + 日期/大小/消息 id 三个排序按钮。
    /// 单元格与数据行同宽、同内边距，列分隔线对齐。
    fn tg_video_header(&self) -> Element<'_, Message> {
        container(
            row![
                container(text("标题 / 说明").size(12).width(Fill))
                    .style(tg_grid_cell_style)
                    .padding([4, 8])
                    .width(Fill),
                container(self.tg_sort_button("日期", TgVideoSort::Date, Self::TG_DATE_W))
                    .style(tg_grid_cell_style)
                    .padding([4, 8]),
                container(self.tg_sort_button("大小", TgVideoSort::Size, Self::TG_SIZE_W))
                    .style(tg_grid_cell_style)
                    .padding([4, 8]),
                container(self.tg_sort_button("消息 id", TgVideoSort::Id, Self::TG_ID_W))
                    .style(tg_grid_cell_style)
                    .padding([4, 8]),
            ]
            .spacing(1)
            .align_y(iced::alignment::Vertical::Center),
        )
        .style(tg_grid_bg_style)
        .width(Fill)
        .into()
    }

    /// 视频框（整宽，只显示要下载的视频）：标题+搜索、表头、滚动列表、批量按钮。
    /// 0.7.3：列表改成网格表——外层 1px 表框，每行之间有横线、每列之间有竖线
    /// （底色网格法：外层和行容器底色是线色，单元格底色是表底色，1px 间距透出线）；
    /// 标题单行截断，悬停看全文。没选群 / 正在拉列表时不画空表，只显示一句状态。
    fn tg_video_card(&self) -> Element<'_, Message> {
        // 标题按可用宽截断：固定件（频道/群标签+下拉+计数+搜索）
        // 约 489px，剩余给标题，约 14px/字换算截断字数，窄窗口
        // 下标题自动变短，不与下拉标签挤叠。
        let title_avail = (self.term.window_size.width
            - MAIN_SIDEBAR_W
            - self.effective_sidebar_width()
            - 24.0
            - 489.0)
            .max(80.0);
        let title_chars = ((title_avail / 14.0) as usize).saturating_sub(5).max(4);
        let title = if self.tg.selected_group_name.is_empty() {
            "视频".to_string()
        } else {
            format!(
                "视频 — {}",
                truncate_chars(&self.tg.selected_group_name, title_chars)
            )
        };
        let show_table = self.tg.selected_group.is_some() && !self.tg.videos_loading;
        let table: Element<'_, Message> = if show_table {
            let mut list = column![].spacing(1);
            let visible = self.tg_visible_videos();
            if visible.is_empty() {
                let msg = if self.tg.videos.is_empty() {
                    "这个群最近 500 条里没有大于 5MB 的视频。"
                } else {
                    "没有匹配的视频。"
                };
                list = list.push(
                    container(text(msg).size(12))
                        .style(tg_grid_cell_style)
                        .padding([4, 8])
                        .width(Fill),
                );
            } else {
                for v in visible {
                    list = list.push(self.tg_video_row(&v));
                }
            }
            container(
                column![
                    self.tg_video_header(),
                    scrollable(
                        container(list).style(tg_grid_bg_style).width(Fill)
                    )
                    .height(Fill)
                    .width(Fill)
                    .style(|theme: &Theme, status| {
                        // 滚动区空白处（行不够填满时）用表底色，别透出外层线色，
                        // 不然空着的表身会比有数据的行深一块。
                        let mut s = scrollable::default(theme, status);
                        s.container = tg_grid_cell_style(theme);
                        s
                    }),
                ]
                .spacing(1),
            )
            .style(tg_grid_bg_style)
            .padding(1)
            .width(Fill)
            .height(Fill)
            .into()
        } else {
            let msg = if self.tg.videos_loading {
                "正在拉视频列表…（最近 500 条）"
            } else if self.tg.authorized == Some(true) && self.tg.dialogs.is_empty() {
                "还没有群列表，点右上角「刷新群列表」。"
            } else {
                "在上方下拉里选一个群，这里列出它最近 500 条里的视频（大于 5MB 的）。"
            };
            text(msg).size(12).into()
        };
        let n_sel = self.tg.video_selected.len();
        let has_sel = n_sel > 0;
        let buttons = row![
            button(text(format!("下载选中（{n_sel}）")).size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(has_sel.then_some(Message::TgDownloadSelected)),
            button(text("加入队列").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(has_sel.then_some(Message::TgQueueAddSelected)),
            button(text("全选").size(11.5)).padding([4, 8]).style(ghost_style).on_press(Message::TgSelectAll),
            button(text("清空选择").size(11.5)).padding([4, 8]).style(ghost_style).on_press(Message::TgClearSelection),
        ]
        .spacing(8);
        // 频道/群下拉（0.9.2 取代左侧列表列）：选项来自 dialogs，
        // 选中走原 TgGroupSelected 逻辑（发 list_videos，不改协议）。
        let group_options: Vec<TgGroupOpt> = self
            .tg
            .dialogs
            .iter()
            .map(|d| TgGroupOpt {
                id: d.id,
                name: d.name.clone(),
            })
            .collect();
        let group_selected = group_options
            .iter()
            .find(|o| Some(o.id) == self.tg.selected_group)
            .cloned();
        let group_picker = pick_list(group_options, group_selected, Message::TgGroupSelected)
            .placeholder(if self.tg.authorized == Some(true) {
                "选择频道/群"
            } else {
                "登录后选择频道/群"
            })
            .width(Length::Fixed(240.0))
            .menu_height(Length::Fixed(320.0))
            .padding(INPUT_PADDING);
        container(
            column![
                row![
                    // 标题占剩余宽并裁剪：窗口窄时标题先
                    // 让位，下拉、计数与搜索框始终完整可见。
                    container(text(title).size(14).wrapping(iced::widget::text::Wrapping::None))
                        .width(Fill)
                        .clip(true),
                    text("频道/群：").size(12),
                    group_picker,
                    text(format!("{} 个", self.tg.dialogs.len())).size(11),
                    text_input("搜消息 id 或标题", &self.tg.video_search)
                        .on_input(Message::TgVideoSearch)
                        .width(Length::Fixed(130.0))
                        .padding(INPUT_PADDING),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
                table,
                buttons,
            ]
            .spacing(8)
            .height(Fill),
        )
        .padding(10)
        .style(container::rounded_box)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// 视频列表里的一行（网格）：复选框 + 标题（单行截断，悬停看全文）
    /// + 日期/大小/消息 id（右，跟表头对齐）。
    /// 0.7.3：每个单元格底色是表底色，单元格之间 1px 间距透出行容器的线色，
    /// 形成列分隔线；行与行之间 1px 间距透出列表容器的线色，形成行分隔线。
    /// 标题只占一行（Wrapping::None 兜底，绝不换行），超出列宽的截断加 "…"，
    /// 被截断时鼠标悬停弹出全文（tooltip 在行上方，移开即消失）。
    fn tg_video_row(&self, v: &TgVideo) -> Element<'_, Message> {
        let checked = self.tg.video_selected.contains(&v.msg_id);
        let title = if v.text.is_empty() {
            format!("视频 {}", v.msg_id)
        } else {
            v.text.clone()
        };
        let (shown, truncated) = tg_truncate_title(&title, self.tg_title_text_width());
        // 日期/size 都先 clone 成 owned——text(&v.date) 会借 v，返回的 Element
        // 生命周期跟 &self 对不上。
        let date = v.date.clone();
        let size = human_size(v.size);
        let msg_id = v.msg_id;
        let title_txt = text(shown)
            .size(12)
            .width(Fill)
            .wrapping(text::Wrapping::None);
        let title_el: Element<'_, Message> = if truncated {
            // 全文放进定宽浮层：窄标题贴着内容、长标题在 480px 内换行显示全文。
            // 0.8.1：浮层本身就是白底黑字（共享 tooltip_style，浅色深色都一样），
            // 里层容器不再画自己的底色（原来 bordered_box 是主题底色，暗色下会变暗），
            // 只留定宽 + 内边距，文字颜色从浮层样式继承。
            tooltip(
                title_txt,
                container(text(title).size(12))
                    .width(Length::Shrink)
                    .max_width(480.0)
                    .padding(8),
                tooltip::Position::Top,
            )
            .style(tooltip_style)
            .into()
        } else {
            title_txt.into()
        };
        container(
            row![
                container(
                    row![
                        // 0.8.1：行首复选框没有文字说明，补悬浮提示。
                        tip_text(
                            checkbox(checked)
                                .label("")
                                .on_toggle(move |_| Message::TgVideoToggle(msg_id)),
                            "选择此视频",
                        ),
                        title_el,
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .style(tg_grid_cell_style)
                .padding([density_metrics(self.density()).item_pad_y - 1.0, 8.0])
                .width(Fill)
                // 硬兜底：标题文本绝不画出单元格压到日期列上。
                .clip(true),
                container(
                    text(date)
                        .size(12)
                        .width(Length::Fixed(Self::TG_DATE_W))
                        .wrapping(text::Wrapping::None),
                )
                .style(tg_grid_cell_style)
                .width(Length::Fixed(Self::TG_DATE_W + 16.0))
                .clip(true)
                .padding([density_metrics(self.density()).item_pad_y - 1.0, 8.0]),
                container(
                    text(size)
                        .size(12)
                        .width(Length::Fixed(Self::TG_SIZE_W))
                        .wrapping(text::Wrapping::None),
                )
                .style(tg_grid_cell_style)
                .width(Length::Fixed(Self::TG_SIZE_W + 16.0))
                .clip(true)
                .padding([density_metrics(self.density()).item_pad_y - 1.0, 8.0]),
                container(
                    text(format!("#{msg_id}"))
                        .size(12)
                        .width(Length::Fixed(Self::TG_ID_W))
                        .wrapping(text::Wrapping::None),
                )
                .style(tg_grid_cell_style)
                .width(Length::Fixed(Self::TG_ID_W + 16.0))
                .clip(true)
                .padding([density_metrics(self.density()).item_pad_y - 1.0, 8.0]),
            ]
            .spacing(1)
            .align_y(iced::alignment::Vertical::Center),
        )
        .style(tg_grid_bg_style)
        .width(Fill)
        .into()
    }

    /// 下载队列的批量工具栏。
    fn tg_queue_toolbar(&self) -> Element<'_, Message> {
        let any_waiting = self.tg.queue.iter().any(|q| {
            q.status == "等待中" || q.status == "已暂停" || q.status == "失败"
        });
        let any_active = self
            .tg
            .queue
            .iter()
            .any(|q| q.status == "下载中" || q.status == "等待中");
        let any_paused = self
            .tg
            .queue
            .iter()
            .any(|q| q.status == "已暂停" || q.status == "失败");
        let any_done = self.tg.queue.iter().any(|q| q.status == "已完成");
        row![
            text("下载队列").size(14),
            space::horizontal(),
            button(text("开始下载").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(any_waiting.then_some(Message::TgQueueStart)),
            button(text("全部暂停").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(any_active.then_some(Message::TgQueuePauseAll)),
            button(text("全部继续").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(any_paused.then_some(Message::TgQueueResumeAll)),
            button(text("重试失败").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(any_paused.then_some(Message::TgQueueRetryFailed)),
            button(text("清空已完成").size(11.5)).padding([4, 8]).style(ghost_style)
            .on_press_maybe(any_done.then_some(Message::TgQueueClearCompleted)),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    }

    /// 下载队列列表（滚动区；空了就一句话说明队列文件位置和断点续传）。
    fn tg_queue_list(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(8);
        if self.tg.queue.is_empty() {
            list = list.push(text("队列是空的。上面选视频，点“下载选中”或“加入队列”。未完成的队列存在 ~/.hapcd/tg_queue.json，关掉再打开会自动恢复，可断点续传。").size(12));
        } else {
            for q in &self.tg.queue {
                list = list.push(self.tg_queue_row(q));
            }
        }
        scrollable(list)
            .height(Fill)
            .width(Fill)
            .into()
    }

    /// 队列里的一项：标题 + 定位/暂停/继续/重试/删除；进度条；已下/总量/百分比 + 速度 + 状态。
    fn tg_queue_row(&self, q: &TgQueueItem) -> Element<'_, Message> {
        let title = if q.text.is_empty() {
            format!("视频 #{}", q.msg_id)
        } else {
            q.text.clone()
        };
        let total = q.total.max(1);
        let pct = (q.downloaded as f32 / total as f32).clamp(0.0, 1.0);
        let mut actions = row![].spacing(6);
        let done = q.status == "已完成";
        if done && !q.out_path.is_empty() {
            actions = actions.push(
                button(text("定位")).on_press(Message::TgQueueReveal(q.out_path.clone())),
            );
        }
        match q.status.as_str() {
            "下载中" => {
                actions = actions
                    .push(button(text("暂停")).on_press(Message::TgQueuePause(q.msg_id)));
            }
            "已暂停" => {
                actions = actions
                    .push(button(text("继续")).on_press(Message::TgQueueResume(q.msg_id)));
            }
            "失败" => {
                actions = actions
                    .push(button(text("重试")).on_press(Message::TgQueueRetry(q.msg_id)));
            }
            _ => {}
        }
        if q.status != "下载中" {
            actions = actions
                .push(button(text("删除")).on_press(Message::TgQueueRemove(q.msg_id)));
        }
        let mut meta = row![text(format!(
            "{} / {}（{:.1}%）",
            human_size(q.downloaded),
            human_size(q.total),
            pct * 100.0
        ))
        .size(12)]
        .spacing(8);
        if q.status == "下载中" {
            meta = meta.push(
                text(format!("{} · 平均 {}", fmt_speed(q.speed), fmt_speed(q.avg))).size(12),
            );
        }
        meta = meta.push(space::horizontal());
        meta = meta.push(text(Self::tg_queue_status_text(q)).size(12));
        container(
            column![
                row![text(title).width(Fill), actions]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                progress_bar(0.0..=1.0, pct)
                    .girth(Length::Fixed(8.0))
                    .length(Fill),
                meta.align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(6),
        )
        .padding(10)
        .style(container::rounded_box)
        .into()
    }

    // ================= 终端页（Phase 1 + 0.3.0） =================
    // 三个页签：本地终端 / SSH 终端 / SFTP。本地和 SSH 页签左侧是会话
    // 列表（本地 + SSH 同一个列表），右侧是当前选中会话的画布；SSH 页签
    // 右侧顶上还有一直显示的已保存主机列表。canvas 填满主区，外包
    // mouse_area 收滚轮滚动回滚。

    /// 窗口级标题栏行（0.8.0：全宽一行，横跨 dock + 内容区；照 spike
    /// 验证过的机制——decorations 保持 true 原生窗口，macOS 透明标题
    /// 栏，真红绿灯 + 原生圆角都在）。
    /// 0.9.6 顶栏（仿 ShellRS 布局样子，代码自写）：V2 图标 + HapCD
    /// 名称在前，接着隐藏键（侧栏折叠开关，三工具通用，纯图标保留
    /// tooltip），不显示版本号（只在状态栏右下角）。
    /// 0.10.3：页面标题（下载/终端/文件/活动）与右上「搜索或输入
    /// 命令… ⌘K」pill 全部去除（用户标注）——隐藏键后直接接内容：
    /// 终端页接 >_ 新建 + 会话标签，右端是文件传输面板开关（纯图标
    /// 文件夹 + tooltip，点一下放出下半部面板、再点关掉）与「断开」
    /// （活动会话是 SSH 时）；其他页隐藏键后就是空白拖动区。⌘K 命令
    /// 面板快捷键保留，只去 pill 入口。
    /// macOS 上行首留 88px 空白避开红绿灯（其他平台 0），空白区
    /// （88px 避让区 + 标签与右端按钮之间的剩余空间）是拖动区：按下
    /// 拖窗口、双击最大化/还原。样式不画底色块，和主题底色融为一体。
    /// 关键坑（spike 实测）：不要把整个标签包进一个 mouse_area，会吃掉
    /// × 按钮的点击——标签是单容器、内含名称与 × 两个 button
    ///（term_session_tabs 维护这个结构，这里只负责搬运）。
    fn title_bar_row(&self) -> Element<'_, Message> {
        // 红绿灯避让区：macOS 88px 空白（系统红绿灯画在这里的上方，
        // 点在按钮上的点击红绿灯自己吃掉）；它本身也是拖动区。
        let inset = mouse_area(
            container(text(""))
                .width(Length::Fixed(TRAFFIC_LIGHT_INSET))
                .height(Length::Fixed(TITLE_BAR_H)),
        )
        .on_press(Message::TitleBarDrag)
        .on_double_click(Message::TitleBarToggleMaximize);
        // 右侧剩余空白区：拖窗口 + 双击最大化。标签滚动区占 3 份、这里
        // 占 1 份——标签多了还有地方横向滚动，空白区也始终留一块可拖。
        let drag_spacer = mouse_area(
            container(text(""))
                .width(Length::FillPortion(1))
                .height(Length::Fixed(TITLE_BAR_H)),
        )
        .on_press(Message::TitleBarDrag)
        .on_double_click(Message::TitleBarToggleMaximize);
        let mut bar = row![inset]
            .spacing(8)
            .height(Length::Fixed(TITLE_BAR_H))
            .align_y(iced::alignment::Vertical::Center);
        let collapse = tooltip(
            button(icon(Icon::SidebarCollapse, 16.0))
                .on_press(Message::ToggleSidebar)
                .padding([4, 8])
                .style(button::secondary),
            text(sidebar_toggle_tooltip(self.sidebar_collapsed)).size(12),
            tooltip::Position::Bottom,
        )
        .style(tooltip_style);
        // 0.10.4：左上角图标 + HapCD 文字去除（用户标注），顶栏以
        // 隐藏键起头；macOS 红绿灯 88px 避让保留。
        bar = bar.push(collapse);
        if self.page == Page::Terminal {
            // 0.9.9：>_ 新建本地终端移到隐藏键后面（用户标注），
            // 然后才是会话标签；纯图标 tooltip 带快捷键（⌘T）。
            let add = tooltip(
                button(icon(Icon::Terminal, 14.0))
                    .on_press(Message::TermNewLocal)
                    .padding([4, 10])
                    .style(button::secondary),
                text(format!("新建本地终端 {}T", cmd_key_label())).size(12),
                tooltip::Position::Bottom,
            )
            .style(tooltip_style);
            bar = bar.push(add);
            bar = bar.push(self.term_session_tabs());
            // 右端：文件传输面板开关 + 断开（活动会话是 SSH 时）。
            // 开关纯图标（0.9.4 tooltip 规矩），展开态图标走强调色、
            // 按钮底色高亮，一眼看出面板开着。
            let panel_open = self.term.sftp_panel_open;
            let files_btn = tooltip(
                button(if panel_open {
                    icon_accent(Icon::FileTransfer, 16.0)
                } else {
                    icon(Icon::FileTransfer, 16.0)
                })
                .on_press(Message::TermSftpToggle)
                .padding([4, 10])
                .style(nav_style(panel_open)),
                text(format!("文件传输 {}3", cmd_key_label())).size(12),
                tooltip::Position::Bottom,
            )
            .style(tooltip_style);
            let mut right = row![files_btn]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center);
            let active_is_ssh = self
                .term
                .sessions
                .active_id
                .and_then(|id| self.term.sessions.get(id))
                .is_some_and(|s| s.kind == TermSessionKind::Ssh);
            if active_is_ssh {
                right = right.push(
                    button(text("断开"))
                    .on_press(Message::TermSshDisconnect)
                    .padding([4, 10])
                    .style(button::secondary),
                );
            }
            bar = bar.push(right);
        }
        bar = bar.push(drag_spacer);
        container(bar)
            .width(Fill)
            .height(Length::Fixed(TITLE_BAR_H))
            .into()
    }

    /// 终端页（0.5.0，ShellS 风格；0.8.0 标签栏搬进窗口级标题栏，
    /// 见 `title_bar_row()`；0.10.3 SFTP 并入下半部）：左侧主机边栏
    /// （可收起）+ 右侧列。右侧列上半部是终端画布；文件传输面板
    /// 展开时下半部是 SFTP 双栏，中间分隔条可拖动调高（高度持久化，
    /// 画布格子按 term_area_size 同步重算）。会话标签、>_ 新建、
    /// 文件面板开关、断开都在顶栏；收起按钮在顶栏最左，收起后按钮
    /// 还在，随时能叫回边栏。
    fn terminal_page(&self) -> Element<'_, Message> {
        let canvas: Element<'_, Message> = match self
            .term
            .sessions
            .active_id
            .and_then(|id| self.term.sessions.get(id))
        {
            Some(session) => self.term_canvas_wrapped(&session.term),
            None => container(
                text("没有会话，点顶栏 >_ 新建一个本地终端，或从左侧选一台已保存的主机连上。")
                    .size(14),
            )
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into(),
        };
        let mut main_col = column![container(canvas).width(Fill).height(Fill)]
            .spacing(0)
            .height(Fill)
            .width(Fill);
        if self.term.sftp_panel_open {
            main_col = main_col.push(self.sftp_panel_handle());
            main_col = main_col.push(
                container(self.term_sftp_view())
                    .width(Fill)
                    .height(Length::Fixed(self.effective_sftp_panel_h())),
            );
        }
        // 主机边栏折叠时整个不渲染（不是压成 0 宽），主区占满腾出来的宽度；
        // 格子数按 `term_area_size()`（折叠态不扣侧栏宽）重算。
        let mut main_row = row![].spacing(8).height(Fill);
        if !self.sidebar_collapsed {
            main_row = main_row.push(self.sidebar_frame(self.term_host_sidebar()));
        }
        main_row = main_row.push(main_col);
        container(
            column![
                main_row,
                container(text(&self.term.status_line).size(12))
                    .height(Length::Fixed(TERM_STATUS_H)),
            ]
            .spacing(PAGE_SPACING),
        )
        .padding(PAGE_PADDING)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// 文件传输面板上边缘分隔条（6px）：按下开始拖，上下移动改面板
    /// 高（画布格子实时重算），松手落盘。拖动中整条走强调色。
    fn sftp_panel_handle(&self) -> Element<'_, Message> {
        let dragging = self.sftp_panel_dragging;
        mouse_area(
            container(text(""))
                .width(Fill)
                .height(Length::Fixed(SFTP_PANEL_HANDLE_H))
                .style(move |theme: &Theme| {
                    let p = theme.palette();
                    container::Style {
                        background: Some(iced::Background::Color(if dragging {
                            p.primary
                        } else {
                            theme.extended_palette().background.strong.color
                        })),
                        ..Default::default()
                    }
                }),
        )
        .on_press(Message::SftpPanelDragStart)
        .on_release(Message::SftpPanelDragEnd)
        .interaction(iced::mouse::Interaction::ResizingVertically)
        .into()
    }

    /// 新开一路会话后标签栏自动往前移一个标签页的长度（0.9.9
    /// 用户标注），让新标签完整露出来；滚过头由 scrollable 自行
    /// 钳制。宽度按新标签名估算（图标+名称+状态+×+内边距）。
    fn term_tabs_scroll_one_tab(&self) -> Task<Message> {
        let name = self
            .term
            .sessions
            .active_id
            .and_then(|id| self.term.sessions.get(id))
            .map(|s| s.name.as_str())
            .unwrap_or("");
        iced::widget::operation::scroll_by(
            "term-tab-bar",
            iced::widget::scrollable::AbsoluteOffset {
                x: session_tab_width_estimate(name),
                y: 0.0,
            },
        )
    }

    /// 终端页的会话标签横向滚动区（0.7.0：从旧 term_tab_bar 拆出来；
    /// 0.8.0：由窗口级标题栏 `title_bar_row()` 渲染；收起边栏按钮、
    /// >_ 新建、断开、文件传输都在标题栏里，这里只剩 tab 本身）：
    /// 每个会话（本地或 SSH）一个标签，显示名字 + 状态短文字
    /// （运行中 / 正在连接… / 已退出 / 错误，沿用
    /// `term_active_state_short` 的短状态逻辑，按会话算），× 关闭，
    /// 点标签切换。标签多了放不下时横向滚动（Iced scrollable 横向），
    /// id "term-tab-bar" 保留，新会话后 `term_tabs_scroll_one_tab()`
    /// 前移一个标签宽。宽度占标题栏剩余空间的 3/4（FillPortion(3)，拖动区
    /// 占 1/4），标签多了还有地方，空白拖动区也始终留一块。
    /// 注意：标签是单容器（0.9.7），内含名称 button 与 × button——
    /// 不能把整个标签包进一个 mouse_area，会吃掉 × 的点击（spike 实测）。
    fn term_session_tabs(&self) -> Element<'_, Message> {
        let mut tabs = row![].spacing(6).align_y(iced::alignment::Vertical::Center).height(Fill);
        for session in &self.term.sessions.sessions {
            let status = self.term_session_state_short(session);
            let active = Some(session.id) == self.term.sessions.active_id;
            // 0.9.7 单标签容器（仿 ShellRS 样子，代码自写）：>_ 图标 +
            // 名称 + 状态 + × 全在同一容器内，底色/边框由容器统一画，
            // 内部两个按钮底色透明——不再是 [名称段][× 段] 两段拼接。
            // 点击分工不变：名称区切换会话，× 只关该会话；不包
            // mouse_area，× 点击不会被吃（spike 实测的坑仍避开）。
            let label = button(
                row![
                    icon(Icon::Terminal, 12.0),
                    text(session.name.clone()).size(12),
                    text(status).size(11),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
            )
            .on_press(Message::TermSessionSwitch(session.id))
            .padding(iced::Padding { top: 4.0, right: 4.0, bottom: 4.0, left: 8.0 })
            .style(session_tab_button_style(active));
            let close = button(icon(Icon::Close, 12.0))
                .on_press(Message::TermSessionClose(session.id))
                .padding(iced::Padding { top: 4.0, right: 6.0, bottom: 4.0, left: 2.0 })
                .style(session_tab_button_style(active));
            tabs = tabs.push(
                // 0.9.4 tooltip 规矩不变：标签带文字不弹提示，× 是
                // 纯图标保留“关闭这个会话”。
                container(
                    row![label, tip_text(close, "关闭这个会话")]
                        .spacing(0)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .style(session_tab_style(active))
                .align_y(iced::alignment::Vertical::Center)
                .padding([2, 4]),
            );
        }
        scrollable(tabs)
            .id(iced::widget::Id::new("term-tab-bar"))
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::hidden(),
            ))
            .height(Fill)
            .width(Length::FillPortion(3))
            .into()
    }

    /// 左侧主机边栏（固定 220px）：搜索框（放大镜图标 + 输入框）+
    /// “新建主机”按钮（图标 + 短文字）+ 已保存主机列表。点一行选中它，
    /// 行内「连接」按钮连上（新开 SSH 会话标签，
    /// 不顶掉已有的）；每行一个小 × 删除（内存和 hosts.json 一起删）。
    /// 搜索按名字/主机/用户名过滤，只影响显示。
    /// 主机边栏搜索框的过滤结果（原下标，供连接/删除消息用）：
    /// 按名字/主机/用户名包含匹配，只影响显示，不动 hosts 顺序。
    fn term_visible_host_indices(&self) -> Vec<usize> {
        let q = self.term.host_search.trim().to_lowercase();
        self.term
            .hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                q.is_empty()
                    || h.display_name().to_lowercase().contains(&q)
                    || h.host.to_lowercase().contains(&q)
                    || h.user.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn term_host_sidebar(&self) -> Element<'_, Message> {
        let visible: Vec<(usize, &SavedHost)> = self
            .term_visible_host_indices()
            .into_iter()
            .map(|i| (i, &self.term.hosts[i]))
            .collect();
        let mut list = column![].spacing(density_metrics(self.density()).list_spacing);
        if self.term.hosts.is_empty() {
            list = list.push(
                text("还没有已保存的主机：连一次就会自动记下来。").size(12),
            );
        } else if visible.is_empty() {
            list = list.push(text("没有匹配的主机。").size(12));
        }
        for (i, h) in visible {
            let label = h.display_name();
            let sub = format!("{}@{}:{}", h.user, h.host, h.port);
            // 没填名字的主机：显示名本身就是 user@host:port，不再重复一行。
            let label_col = if h.name.trim().is_empty() {
                column![text(label).size(12)].spacing(0)
            } else {
                column![text(label).size(12), text(sub).size(11)].spacing(0)
            };
            let selected = self.term.selected_host == Some(i);
            let row_btn = button(label_col)
                .on_press(Message::TermHostSelect(i))
                .style(nav_style(selected))
                .width(Fill);
            list = list.push(
                row![
                    // 点行只选中高亮，连接走行内「连接」按钮。
                    row_btn,
                    button(text("连接").size(11))
                    .on_press(Message::TermSshSavedConnect(i))
                    .style(ghost_style)
                    .padding([3, 7]),
                    tip_text(button(icon(Icon::Close, 13.0))
                        .on_press(Message::TermSshSavedDelete(i))
                        .style(button::text)
                        .padding([4, 6]), "删除这台主机"),
                ]
                .spacing(4)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        container(
            column![
                text("主机").size(14),
                // 搜索框：放大镜图标 + 输入框（text_input 本身没有图标槽，
                // 图标放输入框左边一行里）。
                row![
                    icon(Icon::Search, 16.0),
                    text_input("搜索名字 / 主机 / 用户名…", &self.term.host_search)
                        .on_input(Message::TermHostSearch)
                        .padding(INPUT_PADDING)
                        .width(Fill),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
                button(
                row![icon(Icon::NewHost, 16.0), text("新建主机").size(13)]
                    .spacing(6)
                    .align_y(iced::alignment::Vertical::Center),
            )
            .on_press(Message::TermNewHost)
            .style(button::primary)
            .width(Fill),
                scrollable(list).height(Fill).width(Fill),
                text(format!("会话 {} 个", self.term.sessions.len())).size(11),
            ]
            .spacing(8)
            .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .padding(8)
        .style(container::rounded_box)
        .into()
    }

    /// 一路会话的状态短文字（标签栏里每路都用它；完整错误信息在
    /// 底部状态行里，这里不放，避免长文本把标签挤出右边界）。
    fn term_session_state_short(&self, session: &TermSession) -> String {
        match &session.status {
            SessionStatus::Running => match self.term.ssh_extras.get(&session.id) {
                Some(extra) => extra.status.clone(),
                None => "运行中".to_string(),
            },
            SessionStatus::Exited(code) => match code {
                Some(c) => format!("已退出（{c}）"),
                None => "已退出".to_string(),
            },
            SessionStatus::Error(_) => "错误".to_string(),
        }
    }

    /// “新建主机”弹窗（照 view() 里现有的 stack! 弹窗模式，点遮罩或
    /// [取消] 关闭；SSH 提问弹窗优先级更高，仍在最上层）：
    /// 名称（可空）/ 主机 / 端口（默认 22）/ 用户名 / 认证方式
    /// pick_list（密码 / 密钥文件）/ 密码（密文）或密钥文件路径 +
    /// [浏览…] + 密钥口令（密文）。点 [连接]：名字非空就按
    /// host+port+user 去重存进 hosts.json，然后走现有的
    /// `term_ssh_connect` 新开一个 SSH 会话标签并选中它，关弹窗。
    /// 连接按钮只看主机/用户名填没填（正在连别的也不拦着再连一台）。
    fn term_new_host_dialog(&self) -> Element<'_, Message> {
        let f = &self.term.ssh_form;
        let mut form = column![
            text("新建主机").size(20),
            row![
                text("名称：").size(14).width(Length::Fixed(80.0)),
                text_input("可空，空了就用 user@host", &f.name)
                    .on_input(Message::TermSshName)
                    .padding(INPUT_PADDING)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("主机：").size(14).width(Length::Fixed(80.0)),
                text_input("example.com 或 IP", &f.host)
                    .on_input(Message::TermSshHost)
                    .padding(INPUT_PADDING)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("端口：").size(14).width(Length::Fixed(80.0)),
                text_input("22", &f.port)
                    .on_input(Message::TermSshPort)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(80.0)),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("用户名：").size(14).width(Length::Fixed(80.0)),
                text_input("root", &f.user)
                    .on_input(Message::TermSshUser)
                    .padding(INPUT_PADDING)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("认证方式：").size(14).width(Length::Fixed(80.0)),
                pick_list(
                    vec![SshAuthKind::Password, SshAuthKind::Key],
                    Some(f.auth_kind),
                    Message::TermSshAuthKind,
                )
                .width(Length::Fixed(140.0))
                .padding(INPUT_PADDING),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        ]
        .spacing(8);
        match f.auth_kind {
            SshAuthKind::Password => {
                form = form.push(
                    row![
                        text("密码：").size(14).width(Length::Fixed(80.0)),
                        text_input("", &f.password)
                            .on_input(Message::TermSshPassword)
                            .secure(true)
                            .padding(INPUT_PADDING)
                            .width(Fill),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                );
            }
            SshAuthKind::Key => {
                form = form.push(
                    row![
                        text("密钥文件：").size(14).width(Length::Fixed(80.0)),
                        text_input("~/.ssh/id_ed25519", &f.key_path)
                            .on_input(Message::TermSshKeyPath)
                            .padding(INPUT_PADDING)
                            .width(Fill),
                        button(text("浏览…")).on_press(Message::TermSshPickKey),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                );
                form = form.push(
                    row![
                        text("密钥口令：").size(14).width(Length::Fixed(80.0)),
                        text_input("没有口令就留空", &f.password)
                            .on_input(Message::TermSshPassword)
                            .secure(true)
                            .padding(INPUT_PADDING)
                            .width(Fill),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                );
            }
        }
        // 连接按钮只看主机/用户名填没填：正在连别的也不拦着再连一台
        //（connecting_sessions 每路各记各的，0.4.0 多 SSH）。
        let can_connect = !f.host.trim().is_empty() && !f.user.trim().is_empty();
        form = form.push(
            row![
                space::horizontal(),
                button(text("取消")).on_press(Message::TermNewHostCancel),
                button(text("连接"))
                .on_press_maybe(can_connect.then_some(Message::TermSshConnect))
                .style(button::primary),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        form = form.push(
            text("密码和密钥口令只留在内存里，不会写进 hosts.json。").size(12),
        );
        container(form)
            .width(Length::Fixed(520.0))
            .padding(16)
            .style(container::rounded_box)
            .into()
    }

    /// 终端 canvas 外包一层收滚轮事件的 mouse_area：滚轮上（y>0）
    /// 进历史 3 行，下（y<0）回到底 3 行；像素级滚轮按约 16px 一行折算。
    /// 只滚当前页签的终端（看得见的 canvas 才收得到滚轮事件）。
    fn term_canvas_wrapped<'a>(&'a self, term: &'a TermState) -> Element<'a, Message> {
        // 画布事件映射回应用 Message；焦点/接受输入在 view 时按当前
        // 状态算好（捕获时刻判定），覆盖层期间 accept=false。
        // 字号/字体名读设置，与 term_size 的格子数学同源。
        let canvas: Element<'a, Message> = term_canvas(
            term,
            self.term.focused,
            self.term_accept_input(),
            self.term_font_size(),
            &self.store.auth.term_font_family,
        )
        .map(Message::TermCanvas);
        mouse_area(canvas)
            .on_scroll(|delta| {
                let y = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / 16.0,
                };
                let steps = if y > 0.0 {
                    3
                } else if y < 0.0 {
                    -3
                } else {
                    0
                };
                Message::TermScroll(steps)
            })
            .into()
    }

    // ================= SFTP 双栏（0.3.0） =================
    // 左本地、右远程；只有当前选中会话是已连接的 SSH 会话时才可用，
    // 否则只显示提示。open / 列目录 / 传输都在后台线程跑，进度经
    // SftpEvent 在 Tick 里显示；Conflict 等提问弹对话框。

    /// SFTP 面板（终端页下半部）：没连 SSH 时只显示门提示；连上了显示双栏 + 进度 + 历史。
    fn term_sftp_view(&self) -> Element<'_, Message> {
        let sftp = &self.term.sftp;
        let active = self
            .term
            .sessions
            .active_id
            .and_then(|id| self.term.sessions.get(id));
        let ssh_name = active
            .filter(|s| s.kind == TermSessionKind::Ssh)
            .map(|s| s.name.clone());
        let usable = self.active_ssh_connection().is_some();
        let hint: Element<'_, Message> = match (ssh_name, usable) {
            (None, _) => text("先在 SSH 终端连上一台主机，再来这里传文件。")
                .size(14)
                .into(),
            (Some(name), false) => {
                let msg = match active.map(|s| &s.status) {
                    Some(SessionStatus::Error(_)) => {
                        format!("{name} 连接失败，重新连上再来这里传文件。")
                    }
                    Some(SessionStatus::Exited(_)) => {
                        format!("{name} 已断开，重新连上再来这里传文件。")
                    }
                    _ => format!("{name} 还在连接中，等它连上再来这里传文件。"),
                };
                text(msg).size(14).into()
            }
            (Some(_), true) => text("").size(14).into(),
        };
        if !usable {
            return container(
                column![
                    text("SFTP 文件传输").size(16),
                    hint,
                    text(&sftp.notice).size(12),
                ]
                .spacing(10),
            )
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into();
        }
        let endpoint = self
            .active_ssh_connection()
            .map(|(_, conn)| conn.endpoint)
            .unwrap_or_default();
        let toolbar = row![
            text(format!("SFTP：{endpoint}")).size(14),
            text(if sftp.connected {
                "已连接"
            } else if sftp.opening {
                "正在打开…"
            } else {
                "未连接"
            })
            .size(12),
            space::horizontal(),
            if sftp.session.is_none() && !sftp.opening {
                button(text("重新连接")).on_press(Message::SftpOpen)
            } else {
                button(text("断开 SFTP")).on_press(Message::SftpDisconnect)
            },
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        let panes = row![
            self.sftp_local_pane(),
            self.sftp_remote_pane(),
        ]
        .spacing(8)
        .height(Fill);
        let transfer_row = row![
            button(row![icon(Icon::Download, 14.0), text("下载到本地")].spacing(6).align_y(iced::alignment::Vertical::Center))
            .on_press_maybe(
                (!sftp.busy
                    && sftp.connected
                    && sftp.remote_selected.is_some())
                .then_some(Message::SftpDownload),
            )
            .style(button::primary),
            button(row![icon(Icon::Upload, 14.0), text("上传到远程")].spacing(6).align_y(iced::alignment::Vertical::Center))
            .on_press_maybe(
                (!sftp.busy && sftp.connected && sftp.local_selected.is_some())
                    .then_some(Message::SftpUpload),
            )
            .style(button::primary),
            if sftp.busy {
                button(text("取消传输")).on_press(Message::SftpCancel)
            } else {
                button(text("取消传输"))
            },
            text(&sftp.notice).size(12),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        let mut col = column![toolbar, panes, transfer_row].spacing(8);
        if let Some(progress) = &sftp.progress {
            col = col.push(self.sftp_progress_view(progress));
        } else if sftp.busy {
            col = col.push(text("传输准备中…").size(12));
        }
        if let Some(err) = &sftp.open_error {
            col = col.push(text(format!("打开 SFTP 失败：{err}")).size(12));
        }
        if !sftp.history.is_empty() {
            let mut history = column![text("传输历史：").size(12)].spacing(2);
            for line in &sftp.history {
                history = history.push(text(line).size(12));
            }
            col = col.push(history);
        }
        container(col.spacing(8).height(Fill))
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into()
    }

    /// SFTP 左栏：本地目录。行点一下选中（目录再点 [进入] 才进），
    /// 目录名后面带 `/`，后面是大小。
    fn sftp_local_pane(&self) -> Element<'_, Message> {
        let sftp = &self.term.sftp;
        let mut list = column![].spacing(2);
        if let Some(err) = &sftp.local_error {
            list = list.push(text(format!("读目录失败：{err}")).size(12));
        }
        for (i, entry) in sftp.local_entries.iter().enumerate() {
            let label = if entry.is_dir {
                format!("{}/", entry.name)
            } else {
                format!("{}  ({})", entry.name, human_size(entry.size))
            };
            let btn = button(text(label).size(12))
                .on_press(Message::SftpLocalSelect(i))
                .width(Fill);
            let btn = if sftp.local_selected == Some(i) {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            list = list.push(btn);
        }
        let enter_row = row![
            button(text("进入选中目录"))
            .on_press_maybe(
                sftp.local_selected
                    .and_then(|i| sftp.local_entries.get(i))
                    .is_some_and(|e| e.is_dir)
                    .then_some(Message::SftpLocalEnter),
            ),
            text("点一行选中它，目录再点“进入选中目录”。").size(12),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        container(
            column![
                row![
                    text("本地").size(14),
                    space::horizontal(),
                    button(text("上级")).on_press(Message::SftpLocalUp),
                    button(text("刷新")).on_press(Message::SftpLocalRefresh),
                ]
                .spacing(4)
                .align_y(iced::alignment::Vertical::Center),
                text(format!("{}", sftp.local_dir.display())).size(12),
                scrollable(list).height(Fill),
                enter_row,
            ]
            .spacing(6)
            .height(Fill),
        )
        .padding(8)
        .style(container::rounded_box)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// SFTP 右栏：远程目录。行点一下选中（目录再点 [进入] 才进）。
    fn sftp_remote_pane(&self) -> Element<'_, Message> {
        let sftp = &self.term.sftp;
        let mut list = column![].spacing(2);
        if sftp.remote_loading {
            list = list.push(text("正在列出目录…").size(12));
        }
        if let Some(err) = &sftp.remote_error {
            list = list.push(text(format!("读目录失败：{err}")).size(12));
        }
        for (i, entry) in sftp.remote_entries.iter().enumerate() {
            let label = if entry.is_dir {
                format!("{}/", entry.name)
            } else {
                format!("{}  ({})", entry.name, human_size(entry.size))
            };
            let btn = button(text(label).size(12))
                .on_press(Message::SftpRemoteSelect(i))
                .width(Fill);
            let btn = if sftp.remote_selected == Some(i) {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            list = list.push(btn);
        }
        let enter_row = row![
            button(text("进入选中目录"))
            .on_press_maybe(
                sftp.remote_selected
                    .and_then(|i| sftp.remote_entries.get(i))
                    .is_some_and(|e| e.is_dir)
                    .then_some(Message::SftpRemoteEnter),
            ),
            text("点一行选中它，目录再点“进入选中目录”。").size(12),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        container(
            column![
                row![
                    text("远程").size(14),
                    space::horizontal(),
                    button(text("上级")).on_press(Message::SftpRemoteUp),
                    button(text("刷新")).on_press(Message::SftpRemoteRefresh),
                ]
                .spacing(4)
                .align_y(iced::alignment::Vertical::Center),
                text(if sftp.remote_dir.is_empty() {
                    "（未连接）".to_string()
                } else {
                    sftp.remote_dir.clone()
                })
                .size(12),
                scrollable(list).height(Fill),
                enter_row,
            ]
            .spacing(6)
            .height(Fill),
        )
        .padding(8)
        .style(container::rounded_box)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// SFTP 传输进度：进度条 + 百分比 + 当前文件名 + 速度。
    /// 当前文件名只显示最后一段（remote_file_name），不显示全路径。
    fn sftp_progress_view(&self, progress: &TransferProgress) -> Element<'_, Message> {
        let pct = (progress.fraction() * 100.0).round() as u32;
        let current = progress.current_source();
        let shown = crate::term::sftp::remote_file_name(current)
            .unwrap_or_else(|_| current.to_string());
        let line = if current.is_empty() {
            format!(
                "传输中… {pct}%（{} / {}）",
                human_size(progress.completed_bytes()),
                human_size(progress.total_bytes()),
            )
        } else {
            format!(
                "{shown}  {pct}%（{} / {}，{}）",
                human_size(progress.completed_bytes()),
                human_size(progress.total_bytes()),
                fmt_speed(progress.bytes_per_second() as f64),
            )
        };
        column![
            progress_bar(0.0..=1.0, progress.fraction()).girth(Length::Fixed(8.0)),
            text(line).size(12),
        ]
        .spacing(4)
        .into()
    }

    /// SFTP 传输提问弹窗（Conflict / InvalidResume / Error 三种）：
    /// 覆盖 / 跳过 / 重试 / 从头重传 / 取消整批。Resume 提问不会到
    /// 这里（sftp.rs 里自动答了断点续传）。
    fn sftp_question_dialog(&self) -> Element<'_, Message> {
        let Some(question) = &self.term.sftp.question else {
            return container(text("")).into();
        };
        let (title, desc, buttons): (&str, String, Vec<(String, Message)>) = match question
            .kind()
        {
            TransferQuestionKind::Conflict => (
                "目标已存在",
                format!(
                    "{} 已存在，怎么办？",
                    question.path()
                ),
                vec![
                    ("覆盖".to_string(), Message::SftpAnswerOverwrite),
                    ("跳过".to_string(), Message::SftpAnswerSkip),
                    ("取消传输".to_string(), Message::SftpAnswerCancel),
                ],
            ),
            TransferQuestionKind::InvalidResume => (
                "断点续传记录对不上",
                format!(
                    "{} 的临时文件和续传记录对不上，从头重传还是跳过？",
                    question.path()
                ),
                vec![
                    ("从头重传".to_string(), Message::SftpAnswerRestart),
                    ("跳过".to_string(), Message::SftpAnswerSkip),
                    ("取消传输".to_string(), Message::SftpAnswerCancel),
                ],
            ),
            TransferQuestionKind::Error => (
                "传输遇到问题",
                format!(
                    "{}：{}",
                    question.path(),
                    question.message().error()
                ),
                vec![
                    ("重试".to_string(), Message::SftpAnswerRetry),
                    ("跳过".to_string(), Message::SftpAnswerSkip),
                    ("取消传输".to_string(), Message::SftpAnswerCancel),
                ],
            ),
            TransferQuestionKind::Resume => (
                "断点续传",
                format!("{} 有未完成的临时文件。", question.path()),
                vec![
                    ("继续传".to_string(), Message::SftpAnswerRetry),
                    ("跳过".to_string(), Message::SftpAnswerSkip),
                ],
            ),
        };
        let mut row_btns = row![space::horizontal()].spacing(8);
        for (i, (label, msg)) in buttons.into_iter().enumerate() {
            let btn = button(text(label.clone())).on_press(msg);
            // 第一个是首选操作（覆盖 / 从头重传 / 重试），其余默认样式。
            let btn = if i == 0 { btn.style(button::primary) } else { btn };
            row_btns = row_btns.push(btn);
        }
        container(
            column![
                text(title).size(20),
                text(desc).size(14),
                row_btns,
            ]
            .spacing(10),
        )
        .width(Length::Fixed(520.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }
    /// SSH 提问弹窗（stack+opaque 覆盖层，和别的弹窗同一套 modal）：
    /// UnknownHost / HostKeyChanged 显示指纹 + [信任并保存][取消]；
    /// Password / Passphrase 显示一个密码输入 + [确定][取消]。
    fn term_prompt_dialog(&self) -> Element<'_, Message> {
        let Some(prompt) = &self.term.prompt else {
            // 调用方（view）只在 prompt 存在时才调这里，走不到这行。
            return container(text("")).into();
        };
        let body: Element<'_, Message> = match prompt {
            SshPrompt::UnknownHost {
                host,
                port,
                algorithm,
                fingerprint,
                ..
            } => column![
                text("未知主机").size(20),
                text(format!("首次连接 {host}:{port}，服务器主机密钥未见过。")).size(14),
                label_row("算法", text(algorithm.clone()).size(14).into()),
                label_row("指纹", text(fingerprint.clone()).size(12).into()),
                text("确认指纹无误再信任：首次连接请通过其它渠道核对指纹，信任后会保存到 known_hosts。").size(12),
                row![
                    space::horizontal(),
                    button(text("取消")).on_press(Message::TermPromptCancel),
                    button(text("信任并保存"))
                    .on_press(Message::TermPromptTrust)
                    .style(button::primary),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .into(),
            SshPrompt::HostKeyChanged {
                host,
                port,
                fingerprint,
                old_fingerprints,
                ..
            } => {
                let mut col = column![
                    text("主机密钥变了").size(20),
                    text(format!("{host}:{port} 的主机密钥和保存的不一样，可能是服务器重装，也可能是中间人。核对无误再信任。"))
                        .size(14),
                    label_row("新指纹", text(fingerprint.clone()).size(12).into()),
                ]
                .spacing(10);
                for old in old_fingerprints {
                    col = col.push(label_row(
                        "旧指纹",
                        text(old.clone()).size(12).into(),
                    ));
                }
                col = col.push(
                    row![
                        space::horizontal(),
                        button(text("取消")).on_press(Message::TermPromptCancel),
                        button(text("信任并保存"))
                        .on_press(Message::TermPromptTrust)
                        .style(button::primary),
                    ]
                    .spacing(8),
                );
                col.into()
            }
            SshPrompt::Password { .. } => column![
                text("输入密码").size(20),
                text("服务器要求输入登录密码（之前填的密码可能被拒绝了）。").size(14),
                text_input("", &self.term.prompt_password)
                    .on_input(Message::TermPromptPassword)
                    .on_submit(Message::TermPromptSubmit)
                    .secure(true)
                    .padding(INPUT_PADDING),
                row![
                    space::horizontal(),
                    button(text("取消")).on_press(Message::TermPromptCancel),
                    button(text("确定"))
                    .on_press(Message::TermPromptSubmit)
                    .style(button::primary),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .into(),
            SshPrompt::Passphrase { key_path, .. } => column![
                text("输入密钥口令").size(20),
                text(format!("私钥 {} 需要口令。", key_path.display())).size(14),
                text_input("", &self.term.prompt_password)
                    .on_input(Message::TermPromptPassword)
                    .on_submit(Message::TermPromptSubmit)
                    .secure(true)
                    .padding(INPUT_PADDING),
                row![
                    space::horizontal(),
                    button(text("取消")).on_press(Message::TermPromptCancel),
                    button(text("确定"))
                    .on_press(Message::TermPromptSubmit)
                    .style(button::primary),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .into(),
        };
        container(body)
            .width(Length::Fixed(520.0))
            .padding(16)
            .style(container::rounded_box)
            .into()
    }

    /// 扩展页（照 egui 版 extensions_page）：嗅探服务卡片 + 安装浏览器扩展卡片。
    fn extensions_page(&self) -> Element<'_, Message> {
        let serve_ok = *self.store.serve_ok.lock().unwrap();
        let serve_local = *self.store.serve_local.lock().unwrap();
        let mut serve_row = row![].spacing(ROW_SPACING).align_y(iced::alignment::Vertical::Center);
        if serve_ok {
            serve_row = serve_row.push(text("嗅探服务已连接（127.0.0.1:8472）").size(14));
        } else {
            if !serve_local {
                serve_row = serve_row
                    .push(button(text("启动嗅探服务")).on_press(Message::StartServe));
            }
            if serve_local {
                serve_row = serve_row
                    .push(text("嗅探服务启动中…（端口 8472，关窗口即停）").size(14));
            } else {
                serve_row = serve_row.push(text("嗅探服务未启动（要抓浏览器视频，先点启动）").size(14));
            }
        }
        if serve_local {
            serve_row = serve_row.push(button(text("停止嗅探服务")).on_press(Message::StopServe));
        }
        serve_row = serve_row.push(
            checkbox(self.store.auth.serve_autostart)
                .label("打开就启动嗅探")
                .on_toggle(Message::ExtServeAutostart),
        );
        let browsers: Vec<String> = EXT_BROWSERS.iter().map(|b| b.to_string()).collect();
        let selected_browser = EXT_BROWSERS[self.ext_browser].to_string();
        let ext_browser_opt = |label: String| {
            let idx = EXT_BROWSERS.iter().position(|b| *b == label).unwrap_or(0);
            Message::ExtBrowser(idx)
        };
        container(
            column![
                text("扩展").size(PAGE_TITLE_SIZE),
                container(
                    column![
                        text("浏览器扩展嗅探").size(SECTION_TITLE_SIZE),
                        text("扩展抓到正在播放的视频后，会自动出现在任务列表里。").size(12),
                        serve_row,
                    ]
                    .spacing(8),
                )
                .padding(CARD_PADDING)
                .style(container::rounded_box),
                container(
                    column![
                        text("安装浏览器扩展").size(SECTION_TITLE_SIZE),
                        row![
                            text("浏览器：").size(14),
                            pick_list(browsers, Some(selected_browser), ext_browser_opt)
                                .width(Length::Fixed(140.0))
                                .padding(INPUT_PADDING),
                            button(text("安装扩展"))
                            .on_press(Message::InstallExtension)
                            .style(button::primary),
                        ]
                        .spacing(8)
                        .align_y(iced::alignment::Vertical::Center),
                        text("点一下打开扩展页和文件夹，浏览器不让程序静默装扩展，装好一次就行。")
                            .size(12),
                        text("怎么用：1. 点“安装扩展”按提示装到浏览器；2. 打开视频页面播一下；3. 抓到的视频自动出现在任务列表里。")
                            .size(12),
                    ]
                    .spacing(8),
                )
                .padding(CARD_PADDING)
                .style(container::rounded_box),
            ]
            .spacing(PAGE_SPACING),
        )
        .padding(PAGE_PADDING)
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn create_dialog(&self) -> Element<'_, Message> {
        container(
            column![
                text("新建下载任务").size(20),
                column![
                    text("链接（一行一个，可一次贴多个）").size(12),
                    text_editor(&self.create_form.urls)
                        .on_action(Message::CreateUrlsAction)
                        .placeholder("https://… 或粘贴视频链接")
                        .height(Length::Fixed(80.0))
                        .padding(INPUT_PADDING),
                ]
                .spacing(4),
                column![
                    text("保存路径").size(12),
                    row![
                        text_input("默认下载目录", &self.create_form.dir)
                            .on_input(Message::CreateDir)
                            .on_submit(Message::SubmitCreate)
                            .padding(INPUT_PADDING)
                            .width(Fill),
                        button(text("浏览…"))
                        .on_press(Message::PickFolder(PickTarget::CreateDir)),
                    ]
                    .spacing(8),
                ]
                .spacing(4),
                column![
                    text("重命名（可选）").size(12),
                    text_input("不填就用链接里的文件名", &self.create_form.rename)
                        .on_input(Message::CreateRename)
                        .on_submit(Message::SubmitCreate)
                        .padding(INPUT_PADDING),
                ]
                .spacing(4),
                row![
                    column![
                        text("线程数").size(12),
                        text_input("", &self.create_form.threads)
                            .on_input(Message::CreateThreads)
                            .padding(INPUT_PADDING)
                            .width(Length::Fixed(80.0)),
                    ]
                    .spacing(4),
                    column![
                        text("限速（可选，如 1M）").size(12),
                        text_input("", &self.create_form.limit)
                            .on_input(Message::CreateLimit)
                            .padding(INPUT_PADDING)
                            .width(Length::Fixed(120.0)),
                    ]
                    .spacing(4),
                    space::horizontal(),
                    checkbox(self.create_form.yt_page).label("视频页面")
                        .on_toggle(Message::CreateYtPage),
                    checkbox(self.create_form.direct).label("直接下载")
                        .on_toggle(Message::CreateDirect),
                ]
                .spacing(12)
                .align_y(iced::alignment::Vertical::Center),
                row![
                    space::horizontal(),
                    button(text("取消")).on_press(Message::HideCreate),
                    button(text("确定"))
                    .on_press(Message::SubmitCreate)
                    .style(button::primary),
                ]
                .spacing(8),
            ]
            .spacing(12),
        )
        .width(Length::Fixed(460.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    /// 设置面板（0.10.0 重做）：约 920×640 大面板，左分组导航
    ///（可折叠分组 + 子项高亮）+ 右侧可滚动卡片区。窗口小时按
    /// 窗口尺寸钳制（各留 32px 边距），不溢出。改动仍走
    /// settings_draft + apply_settings 立刻同步（Tick 写回
    /// settings.json），与重做前同一套机制。
    fn settings_dialog(&self) -> Element<'_, Message> {
        let win = self.term.window_size;
        let width = 920.0f32.min((win.width - 32.0).max(320.0));
        let height = 640.0f32.min((win.height - 32.0).max(320.0));
        let header = row![
            text("设置").size(self.set_fs(18.0)),
            space::horizontal(),
            button(text("关闭").size(self.set_fs(13.0)))
                .padding([5, 14])
                .style(ghost_style)
                .on_press(Message::HideSettings),
        ]
        .align_y(iced::alignment::Vertical::Center);
        let content = match self.settings_page {
            SettingsPage::AppearanceGeneral => self.settings_appearance_general(),
            SettingsPage::AppearanceTheme => self.settings_appearance_theme(),
            SettingsPage::AppearanceBgLight => self.settings_appearance_background(false),
            SettingsPage::AppearanceBgDark => self.settings_appearance_background(true),
            SettingsPage::DownloadGeneral => self.settings_general(),
            SettingsPage::DownloadNotify => self.settings_notify(),
            SettingsPage::DownloadPlugins => self.settings_plugins(),
            SettingsPage::DownloadAdvanced => self.settings_advanced(),
            SettingsPage::TermFont => self.settings_term_font(),
            SettingsPage::TermInteraction => self.settings_term_interaction(),
            SettingsPage::TermSidebar => self.settings_term_sidebar(),
            SettingsPage::TermLocal => self.settings_term_local(),
            SettingsPage::Sftp => self.settings_sftp_page(),
            SettingsPage::KeywordGeneral => self.settings_keyword_general_page(),
            SettingsPage::KeywordRules => self.settings_keyword_rules_page(),
            SettingsPage::KeywordPreview => self.settings_keyword_preview_page(),
        };
        let right = column![
            text(self.settings_page.title()).size(self.set_fs(16.0)),
            scrollable(container(content).width(Fill).padding(iced::Padding { right: 8.0, ..iced::Padding::ZERO }))
                .height(Fill)
                .width(Fill),
        ]
        .spacing(10)
        .width(Fill)
        .height(Fill);
        container(
            column![
                header,
                row![self.settings_nav(), right]
                    .spacing(16)
                    .height(Fill),
            ]
            .spacing(12)
            .height(Fill),
        )
        .width(Length::Fixed(width))
        .height(Length::Fixed(height))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    /// 左分组导航：分组标题（图标+名+折叠箭头）可点折叠，子项
    /// 缩进排列、选中高亮（nav_style 与侧栏同一套）。
    fn settings_nav(&self) -> Element<'_, Message> {
        let mut nav = column![].spacing(2);
        for (gi, (group, group_icon, items)) in SETTINGS_GROUPS.iter().enumerate() {
            let collapsed = self.settings_collapsed.get(gi).copied().unwrap_or(false);
            nav = nav.push(
                button(
                    row![
                        icon(*group_icon, 14.0),
                        text(*group).size(self.set_fs(13.5)),
                        space::horizontal(),
                        text(if collapsed { "▸" } else { "▾" }).size(self.set_fs(11.0)),
                    ]
                    .spacing(7)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Fill)
                .padding([6, 8])
                .style(nav_style(false))
                .on_press(Message::SettingsGroupToggle(gi)),
            );
            if !collapsed {
                for (page, label) in *items {
                    let label = if *page == SettingsPage::KeywordRules {
                        format!("规则（{}）", self.settings_draft.keyword_rules.len())
                    } else {
                        label.to_string()
                    };
                    nav = nav.push(
                        row![
                            space::horizontal().width(Length::Fixed(14.0)),
                            button(text(label).size(self.set_fs(13.0)))
                                .width(Fill)
                                .padding([5, 10])
                                .style(nav_style(*page == self.settings_page))
                                .on_press(Message::SettingsPage(*page)),
                        ]
                        .align_y(iced::alignment::Vertical::Center),
                    );
                }
            }
        }
        // 右侧留 10px 给滚动条，免得它压住分组的折叠箭头。
        container(
            scrollable(container(nav).padding(iced::Padding {
                right: 10.0,
                ..iced::Padding::ZERO
            }))
            .height(Fill),
        )
        .width(Length::Fixed(188.0))
            .height(Fill)
            .into()
    }

    /// 设置页字号缩放后的尺寸（ui_font_size 只缩放设置页自身）。
    fn set_fs(&self, base: f32) -> f32 {
        base * settings_font_scale(self.settings_draft.ui_font_size)
    }

    /// 设置卡片统一外形：标题 + 可选说明（弱色）+ 控件区。
    fn settings_card<'a>(
        &self,
        title: &'a str,
        desc: Option<&'a str>,
        body: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let mut col = column![text(title).size(self.set_fs(14.0))].spacing(4);
        if let Some(desc) = desc {
            col = col.push(
                container(text(desc.to_string()).size(self.set_fs(12.0))).style(
                    |theme: &Theme| container::Style {
                        text_color: Some(iced::Color {
                            a: 0.65,
                            ..theme.palette().text
                        }),
                        ..container::Style::default()
                    },
                ),
            );
        }
        col = col.push(container(body).padding(iced::Padding { top: 6.0, ..iced::Padding::ZERO }));
        container(col.spacing(2))
            .width(Fill)
            .padding(14)
            .style(|theme: &Theme| {
                let ext = theme.extended_palette();
                container::Style {
                    background: Some(iced::Background::Color(ext.background.weak.color)),
                    border: iced::Border {
                        color: ext.background.strong.color,
                        width: 1.0,
                        radius: 10.0.into(),
                    },
                    ..container::Style::default()
                }
            })
            .into()
    }

    /// 一排分段选项按钮（选中 = primary，未选 = text），设置页各
    /// 档位选择共用，与旧下载模式按钮同一套样子。
    fn settings_segmented(
        &self,
        options: Vec<(String, bool, Message)>,
    ) -> Element<'_, Message> {
        let mut r = row![].spacing(6);
        for (label, active, msg) in options {
            let btn = button(text(label).size(self.set_fs(12.5)))
                .padding([4, 12])
                .on_press(msg);
            let btn = if active {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            r = r.push(btn);
        }
        r.align_y(iced::alignment::Vertical::Center).into()
    }

    // ---- 外观 · 常规 ----
    fn settings_appearance_general(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let language = self.settings_segmented(vec![
            (
                "跟随系统".to_string(),
                draft.language != "zh",
                Message::SetLanguage("system".to_string()),
            ),
            (
                "简体中文".to_string(),
                draft.language == "zh",
                Message::SetLanguage("zh".to_string()),
            ),
        ]);
        let appearance = self.settings_segmented(vec![
            (
                "跟随系统".to_string(),
                draft.theme != "light" && draft.theme != "dark",
                Message::SetThemeMode("follow".to_string()),
            ),
            (
                "浅色".to_string(),
                draft.theme == "light",
                Message::SetThemeMode("light".to_string()),
            ),
            (
                "深色".to_string(),
                draft.theme == "dark",
                Message::SetThemeMode("dark".to_string()),
            ),
        ]);
        let ui_sizes: Vec<(String, bool, Message)> = [12.0f32, 13.0, 14.0, 15.0, 16.0]
            .iter()
            .map(|v| {
                let label = if *v == 14.0 {
                    "14（默认）".to_string()
                } else {
                    format!("{v:.0}")
                };
                (
                    label,
                    (draft.ui_font_size - v).abs() < 0.01,
                    Message::SetUiFontSize(*v),
                )
            })
            .collect();
        let compact = draft.density == "compact";
        column![
            self.settings_card(
                "界面语言",
                Some("先保存选择；界面文案目前只有简体中文，暂不随此项翻译。"),
                language,
            ),
            self.settings_card(
                "应用外观",
                Some("浅色 / 深色 / 跟随系统，与左侧活动轨底部的主题图标是同一个开关；终端配色随明暗在「外观 · 主题」里分栏选择。"),
                appearance,
            ),
            self.settings_card(
                "界面字号",
                Some("目前只缩放本设置页的文字；全界面字号缩放还没接上。终端字号在「终端 · 字体配置」里单独设置。"),
                self.settings_segmented(ui_sizes),
            ),
            self.settings_card(
                "紧凑模式",
                Some("开 = 列表密度「紧凑」，关 =「标准」，与下面的密度三档共用同一个设置；「宽松」只能在三档里选。"),
                column![
                    checkbox(compact)
                        .label("紧凑模式")
                        .on_toggle(Message::SetCompactMode),
                    self.density_row(),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 外观 · 主题 ----
    fn settings_appearance_theme(&self) -> Element<'_, Message> {
        let dark = self.is_dark();
        let current_id = if dark {
            &self.settings_draft.term_theme_dark
        } else {
            &self.settings_draft.term_theme_light
        };
        let current_name = crate::term::theme::theme_by_id(current_id)
            .map(|t| t.name)
            .unwrap_or("默认");
        let mut light_col = column![text("浅色").size(self.set_fs(13.0))].spacing(10);
        let mut dark_col = column![text("深色").size(self.set_fs(13.0))].spacing(10);
        for theme in TERM_THEMES {
            let selected = if theme.dark {
                self.settings_draft.term_theme_dark == theme.id
            } else {
                self.settings_draft.term_theme_light == theme.id
            };
            let card = self.term_theme_card(theme, selected);
            if theme.dark {
                dark_col = dark_col.push(card);
            } else {
                light_col = light_col.push(card);
            }
        }
        column![
            self.settings_card(
                "界面主题色",
                Some("强调色（按钮、选中态、徽标），点一下立刻换。"),
                self.theme_color_row(),
            ),
            self.settings_card(
                "终端主题",
                Some("浅色外观时用左栏选中的主题，深色外观时用右栏的；改完所有终端会话立刻换色。"),
                column![
                    text(format!(
                        "当前外观：{}，终端正在用 {}",
                        if dark { "深色" } else { "浅色" },
                        current_name
                    ))
                    .size(self.set_fs(12.0)),
                    row![
                        container(light_col).width(Length::FillPortion(1)),
                        container(dark_col).width(Length::FillPortion(1)),
                    ]
                    .spacing(14),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    /// 一张终端主题卡：名字 + 选中对勾 + 用主题色画的 ls 三行预览
    ///（提示符/目录/链接各一色），整卡可点选。
    fn term_theme_card(
        &self,
        theme: &'static crate::term::theme::TermTheme,
        selected: bool,
    ) -> Element<'_, Message> {
        let p = theme.palette;
        let fg = iced::Color::from_rgb8(p.fg[0], p.fg[1], p.fg[2]);
        let mono = |s: &str, c: [u8; 3]| {
            text(s.to_string())
                .size(self.set_fs(11.5))
                .font(iced::Font::MONOSPACE)
                .color(iced::Color::from_rgb8(c[0], c[1], c[2]))
        };
        let preview = container(
            column![
                row![
                    mono("root@hapcd", p.ansi[2]),
                    mono(":~$ ", p.fg),
                    mono("ls -l", p.fg),
                ],
                row![mono("drwxr-xr-x 2 root  ", p.fg), mono("boot", p.ansi[4])],
                row![
                    mono("lrwxrwxrwx 1 root  ", p.fg),
                    mono("bin", p.ansi[6]),
                    mono(" -> usr/bin", p.fg),
                ],
            ]
            .spacing(2),
        )
        .width(Fill)
        .padding(10)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(iced::Color::from_rgb8(
                p.bg[0], p.bg[1], p.bg[2],
            ))),
            border: iced::Border {
                radius: 6.0.into(),
                ..iced::Border::default()
            },
            text_color: Some(fg),
            ..container::Style::default()
        });
        let mut head = row![text(theme.name).size(self.set_fs(13.0)), space::horizontal()]
            .align_y(iced::alignment::Vertical::Center);
        if selected {
            head = head.push(icon_accent(Icon::Check, 16.0));
        }
        button(column![head, preview].spacing(8))
            .width(Fill)
            .padding(10)
            .style(move |theme_: &Theme, status: button::Status| {
                let ext = theme_.extended_palette();
                let bg = if selected {
                    ext.background.strong.color
                } else {
                    match status {
                        button::Status::Hovered | button::Status::Pressed => {
                            ext.background.strong.color
                        }
                        _ => ext.background.weak.color,
                    }
                };
                button::Style {
                    background: Some(iced::Background::Color(bg)),
                    text_color: theme_.palette().text,
                    border: iced::Border {
                        color: if selected {
                            theme_.palette().primary
                        } else {
                            ext.background.strong.color
                        },
                        width: if selected { 2.0 } else { 1.0 },
                        radius: 10.0.into(),
                    },
                    ..button::Style::default()
                }
            })
            .on_press(Message::SetTermTheme(theme.dark, theme.id.to_string()))
            .into()
    }

    // ---- 外观 · 浅色/深色背景图（两页同形，dark 区分存哪张） ----
    fn settings_appearance_background(&self, dark: bool) -> Element<'_, Message> {
        let (title, path, on_input, pick) = if dark {
            (
                "深色终端背景图",
                &self.settings_draft.term_bg_dark,
                Message::SetTermBgDark as fn(String) -> Message,
                PickTarget::SettingsTermBgDark,
            )
        } else {
            (
                "浅色终端背景图",
                &self.settings_draft.term_bg_light,
                Message::SetTermBgLight as fn(String) -> Message,
                PickTarget::SettingsTermBgLight,
            )
        };
        column![self.settings_card(
            title,
            Some("尚未生效：路径先保存下来，终端画布目前不绘制背景图，后续版本再接。浅色/深色外观各存一张。"),
            row![
                text_input("图片文件路径（空 = 无背景图）", path)
                    .on_input(on_input)
                    .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                    .width(Fill),
                button(text("浏览…").size(self.set_fs(12.5)))
                    .on_press(Message::PickFolder(pick)),
                button(text("清除").size(self.set_fs(12.5)))
                    .on_press_maybe((!path.is_empty()).then_some(Message::ClearTermBg(dark))),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center)
            .into(),
        )]
        .spacing(12)
        .into()
    }

    // ---- 下载 · 通用（旧「通用」页签迁入，控件一项不少；
    // 主题色/列表密度搬去「外观」分组） ----
    fn settings_general(&self) -> Element<'_, Message> {
        let mode_first = self.settings_draft.download_mode == "first";
        let mode_btn = |label: &'static str, active: bool, mode: &'static str| {
            let btn = button(text(label).size(self.set_fs(12.5)))
                .padding([4, 12])
                .on_press(Message::SetDownloadMode(mode.to_string()));
            let btn = if active {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            btn
        };
        column![
            self.settings_card(
                "默认下载目录",
                Some("新建任务默认存到这里；任务里改了目录，下次默认目录会跟着改。"),
                row![
                    text_input("默认下载目录", &self.settings_draft.out_dir)
                        .on_input(Message::SetOutDir)
                        .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Fill),
                    button(text("浏览…").size(self.set_fs(12.5)))
                        .on_press(Message::PickFolder(PickTarget::SettingsOutDir)),
                ]
                .spacing(8)
                .into(),
            ),
            self.settings_card(
                "下载模式",
                Some("下载优先 = 不限速；限速下载 = 全局上限（直链和流媒体共用一个令牌桶）。"),
                row![
                    mode_btn("下载优先", mode_first, "first"),
                    mode_btn("限速下载", !mode_first, "limited"),
                    text("全局限速").size(self.set_fs(12.0)),
                    text_input("如 1M", &self.settings_draft.global_limit)
                        .on_input(Message::SetGlobalLimit)
                        .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Length::Fixed(100.0)),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center)
                .into(),
            ),
            self.settings_card(
                "并发与线程",
                None,
                column![
                    row![
                        column![
                            text("同时下载数").size(self.set_fs(12.0)),
                            text_input("", &self.max_concurrent_text)
                                .on_input(Message::SetMaxConcurrent)
                                .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                                .width(Length::Fixed(80.0)),
                        ]
                        .spacing(4),
                        column![
                            text("默认线程数").size(self.set_fs(12.0)),
                            text_input("", &self.threads_text)
                                .on_input(Message::SetThreads)
                                .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                                .width(Length::Fixed(80.0)),
                        ]
                        .spacing(4),
                    ]
                    .spacing(16),
                    checkbox(self.settings_draft.auto_resume)
                        .label("启动时自动开始未完成的任务")
                        .on_toggle(Message::SetAutoResume),
                    checkbox(self.settings_draft.auto_classify)
                        .label("按文件类型自动分类到子目录")
                        .on_toggle(Message::SetAutoClassify),
                ]
                .spacing(12)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    /// 列表密度三档（紧凑/标准/宽松）：作用于任务表、侧栏、TG 列表
    /// 与活动列表的行高。0.10.0 起在「外观 · 常规」与紧凑模式开关
    /// 同卡共存（同一个 density 字段）。
    fn density_row(&self) -> Element<'_, Message> {
        let current = density_from_setting(&self.settings_draft.density);
        let mut r = row![text("列表密度：").size(self.set_fs(12.0))].spacing(6);
        for d in [Density::Compact, Density::Standard, Density::Comfortable] {
            let btn = button(text(density_label(d)).size(self.set_fs(12.0)))
                .padding([4, 10])
                .on_press(Message::SetDensity(density_setting_value(d).to_string()));
            let btn = if current == d {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            r = r.push(btn);
        }
        r.align_y(iced::alignment::Vertical::Center).into()
    }

    /// 主题色圆点（点一下就换肤）。圆点是带颜色背景的小按钮，
    /// 当前选中的那个带一圈描边；0.10.0 起在「外观 · 主题」。
    fn theme_color_row(&self) -> Element<'_, Message> {
        let dark = self.is_dark();
        let mut dots = row![text("主题色：").size(self.set_fs(12.0))].spacing(6);
        for (i, (name, light, dark_c)) in THEME_COLORS.iter().enumerate() {
            let (r, g, b) = if dark { *dark_c } else { *light };
            let color = iced::Color::from_rgb8(r, g, b);
            let selected = self.settings_draft.theme_color == i;
            let btn = button(text("").size(12))
                .width(Length::Fixed(24.0))
                .height(Length::Fixed(24.0))
                .on_press(Message::SetThemeColor(i))
                .style(move |_theme, _status| button::Style {
                    background: Some(iced::Background::Color(color)),
                    border: iced::Border {
                        color: if selected {
                            iced::Color::BLACK
                        } else {
                            iced::Color::TRANSPARENT
                        },
                        width: if selected { 2.0 } else { 0.0 },
                        radius: 12.0.into(),
                    },
                    text_color: iced::Color::TRANSPARENT,
                    ..button::Style::default()
                });
            // 圆点本身没有文字，提示报出颜色名（纯图标才弹的规矩）。
            dots = dots.push(tip(
                btn,
                text(format!("主题色：{name}")).size(12),
                tooltip::Position::Top,
            ));
        }
        dots.align_y(iced::alignment::Vertical::Center).into()
    }

    // ---- 下载 · 通知（旧「通知」页签迁入） ----
    fn settings_notify(&self) -> Element<'_, Message> {
        column![self.settings_card(
            "下载通知",
            Some("桌面通知与提示音的全局开关。"),
            column![
                checkbox(self.settings_draft.desktop_notify)
                    .label("任务完成 / 失败时发桌面通知")
                    .on_toggle(Message::SetDesktopNotify),
                checkbox(self.settings_draft.play_sound)
                    .label("下载完成后播放提示音")
                    .on_toggle(Message::SetPlaySound),
            ]
            .spacing(12)
            .into(),
        )]
        .spacing(12)
        .into()
    }

    // ---- 下载 · 插件嗅探（旧「浏览器插件」页签迁入） ----
    fn settings_plugins(&self) -> Element<'_, Message> {
        column![self.settings_card(
            "浏览器插件嗅探",
            Some("浏览器插件安装和嗅探开关在左侧“扩展”页。"),
            checkbox(self.settings_draft.serve_autostart)
                .label("打开就启动嗅探服务")
                .on_toggle(Message::SetServeAutostart)
                .into(),
        )]
        .spacing(12)
        .into()
    }

    // ---- 下载 · 高级（旧「高级」页签迁入） ----
    fn settings_advanced(&self) -> Element<'_, Message> {
        column![
            self.settings_card(
                "剪贴板",
                Some("开着时每秒检查剪贴板，出现新的下载链接就自动打开创建任务并填好链接。"),
                checkbox(self.settings_draft.clipboard_watch)
                    .label("响应剪贴板")
                    .on_toggle(Message::SetClipboardWatch)
                    .into(),
            ),
            self.settings_card(
                "下载后处理与重试",
                None,
                column![
                    checkbox(self.settings_draft.auto_unzip)
                        .label("下载完成后自动解压 .zip")
                        .on_toggle(Message::SetAutoUnzip),
                    checkbox(self.settings_draft.infinite_retry)
                        .label("无限重试（关 = 按最大重试次数）")
                        .on_toggle(Message::SetInfiniteRetry),
                    column![
                        text("每个任务的最大重试次数").size(self.set_fs(12.0)),
                        text_input("", &self.max_retries_text)
                            .on_input(Message::SetMaxRetries)
                            .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                            .width(Length::Fixed(80.0)),
                    ]
                    .spacing(4),
                ]
                .spacing(12)
                .into(),
            ),
            self.settings_card(
                "User-Agent",
                Some("HTTP 下载时发给服务器的浏览器标识。"),
                text_input("", &self.settings_draft.user_agent)
                    .on_input(Message::SetUserAgent)
                    .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 字体配置 ----
    fn settings_term_font(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let sizes: Vec<(String, bool, Message)> = [11.0f32, 12.0, 13.0, 14.0, 15.0, 16.0]
            .iter()
            .map(|v| {
                let label = if *v == 13.0 {
                    "13（默认）".to_string()
                } else {
                    format!("{v:.0}")
                };
                (
                    label,
                    (clamp_term_font_size(draft.term_font_size) - v).abs() < 0.01,
                    Message::SetTermFontSize(*v),
                )
            })
            .collect();
        let dark = self.is_dark();
        let palette = palette_for(
            if dark { &draft.term_theme_dark } else { &draft.term_theme_light },
            dark,
        );
        let font_size = clamp_term_font_size(draft.term_font_size);
        let preview = container(
            column![
                text("$ ls -l ~/Downloads")
                    .size(font_size)
                    .font(crate::term::view::term_font(&draft.term_font_family, false))
                    .color(iced::Color::from_rgb8(
                        palette.fg[0], palette.fg[1], palette.fg[2]
                    )),
                text("HapCD 终端 AaBbCc 0123456789 中文预览")
                    .size(font_size)
                    .font(crate::term::view::term_font(&draft.term_font_family, false))
                    .color(iced::Color::from_rgb8(
                        palette.fg[0], palette.fg[1], palette.fg[2]
                    )),
            ]
            .spacing(4),
        )
        .width(Fill)
        .padding(12)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(iced::Color::from_rgb8(
                palette.bg[0], palette.bg[1], palette.bg[2],
            ))),
            border: iced::Border {
                radius: 6.0.into(),
                ..iced::Border::default()
            },
            ..container::Style::default()
        });
        column![
            self.settings_card(
                "终端字体",
                Some("留空 = 系统等宽字体；填已安装的字体名（如 Menlo、Consolas、JetBrains Mono），改完所有终端会话立刻生效。字体不存在时系统会回退到默认字体。"),
                text_input("系统等宽字体", &draft.term_font_family)
                    .on_input(Message::SetTermFontFamily)
                    .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                    .into(),
            ),
            self.settings_card(
                "终端字号",
                Some("改完立刻生效，终端行列数按新字号重算并同步给会话。"),
                self.settings_segmented(sizes),
            ),
            self.settings_card("预览", None, preview.into()),
            self.settings_card(
                "终端配色",
                Some("配色主题在「外观 · 主题」里按浅色/深色分栏选择。"),
                button(text("去选终端主题").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::SettingsPage(SettingsPage::AppearanceTheme))
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 终端交互（只写真实存在的行为，不造假开关；
    // 布局开关在「侧栏功能」） ----
    fn settings_term_interaction(&self) -> Element<'_, Message> {
        let cmd = cmd_key_label();
        column![
            self.settings_card(
                "会话与标签",
                None,
                column![
                    text(format!("{cmd}T 新建本地终端；标签栏的 × 只关那一个会话，关掉就结束那个 shell。"))
                        .size(self.set_fs(12.5)),
                    text("SSH 主机在终端页左侧主机边栏里添加、连接；每点一次连接就多一路会话，不顶掉已有的。")
                        .size(self.set_fs(12.5)),
                    text(format!(
                        "{cmd}1/2/4 在下载/终端/活动之间切换，{cmd}3 开关终端页下半部的文件传输面板，{cmd}K 打开命令面板。"
                    ))
                    .size(self.set_fs(12.5)),
                ]
                .spacing(8)
                .into(),
            ),
            self.settings_card(
                "输入、粘贴与滚动",
                None,
                column![
                    text(format!(
                        "在终端里 {cmd}V 是把剪贴板贴进会话（多行粘贴按会话的 bracketed-paste 模式安全编码，不会逐行误执行）；其它页面 {cmd}V 是粘贴链接建任务。"
                    ))
                    .size(self.set_fs(12.5)),
                    text("鼠标滚轮上下滚动查看历史输出；敲任意键或粘贴会回到底部。")
                        .size(self.set_fs(12.5)),
                    text("点终端画布聚焦、点画布外失焦；弹窗/命令面板打开时按键归它们，关掉后焦点还在终端。")
                        .size(self.set_fs(12.5)),
                    text("侧栏、活动面板的显隐在「终端 · 侧栏功能」里。")
                        .size(self.set_fs(12.5)),
                ]
                .spacing(8)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 侧栏功能（真实开关：侧栏折叠/宽度、活动面板） ----
    fn settings_term_sidebar(&self) -> Element<'_, Message> {
        let cmd = cmd_key_label();
        column![
            self.settings_card(
                "工具侧栏",
                Some("四个工具共用同一个侧栏状态（下载/终端主机边栏/文件/活动），折叠与宽度都会记住，下次打开还保持。"),
                column![
                    checkbox(!self.sidebar_collapsed)
                        .label(format!("显示工具侧栏（{cmd}B）"))
                        .on_toggle(|_| Message::ToggleSidebar),
                    row![
                        text(format!("当前侧栏宽度：{:.0}px（拖侧栏右边缘可调，180–360）", self.sidebar_width))
                            .size(self.set_fs(12.5)),
                        button(text("恢复默认宽度").size(self.set_fs(12.5)))
                            .style(ghost_style)
                            .on_press(Message::SettingsResetSidebarWidth),
                    ]
                    .spacing(10)
                    .align_y(iced::alignment::Vertical::Center),
                ]
                .spacing(12)
                .into(),
            ),
            self.settings_card(
                "活动面板",
                Some("与顶栏按钮、快捷键是同一个开关。"),
                column![
                    checkbox(self.show_panel)
                        .label(format!("显示底部活动面板（{cmd}J）"))
                        .on_toggle(|_| Message::ShellTogglePanel),
                ]
                .spacing(12)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 本地终端 ----
    fn settings_term_local(&self) -> Element<'_, Message> {
        let sessions = self.term.sessions.sessions.len();
        column![self.settings_card(
            "本地终端",
            Some("本地终端跑系统默认 shell，第一次点开终端页时自动起一个；每个会话独立，关掉标签就结束那个 shell。SSH 主机在终端页左侧主机边栏里添加和连接。"),
            column![
                text(format!("当前打开的终端会话：{sessions} 个")).size(self.set_fs(12.5)),
                button(text("新建本地终端").size(self.set_fs(12.5)))
                    .style(button::primary)
                    .on_press(Message::SettingsNewLocalTerminal),
            ]
            .spacing(10)
            .into(),
        )]
        .spacing(12)
        .into()
    }

    // ---- SFTP ----
    fn settings_sftp_page(&self) -> Element<'_, Message> {
        column![
            self.settings_card(
                "文件列表",
                Some("隐藏文件指名字以「.」开头的文件（如 .ssh、.gitignore）；关掉后本地与远程两栏都不显示，正在看的目录会立刻重列。默认显示，与旧版本一致。"),
                checkbox(self.settings_draft.sftp_show_hidden)
                    .label("显示隐藏文件")
                    .on_toggle(Message::SetSftpShowHidden)
                    .into(),
            ),
            self.settings_card(
                "文件传输",
                Some("SFTP 在终端页里用：先连上一台 SSH 主机，再打开文件传输双栏上传/下载。"),
                button(text("打开文件传输").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::SettingsOpenSftp)
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 关键字高亮 · 常规 ----
    fn settings_keyword_general_page(&self) -> Element<'_, Message> {
        let total = self.settings_draft.keyword_rules.len();
        let enabled = self
            .settings_draft
            .keyword_rules
            .iter()
            .filter(|r| r.enabled && !r.keyword.is_empty())
            .count();
        column![
            self.settings_card(
                "关键字高亮",
                Some("终端输出里出现关键字的部分前景换成规则颜色（背景不动）。子串匹配、区分大小写；多条规则命中同一处时后写的覆盖先写的。"),
                column![
                    checkbox(self.settings_draft.keyword_highlight_enabled)
                        .label("启用关键字高亮")
                        .on_toggle(Message::SetKeywordHighlightEnabled),
                    text(format!("现有规则 {total} 条，其中生效 {enabled} 条。"))
                        .size(self.set_fs(12.5)),
                    row![
                        button(text("编辑规则").size(self.set_fs(12.5)))
                            .style(ghost_style)
                            .on_press(Message::SettingsPage(SettingsPage::KeywordRules)),
                        button(text("看预览").size(self.set_fs(12.5)))
                            .style(ghost_style)
                            .on_press(Message::SettingsPage(SettingsPage::KeywordPreview)),
                    ]
                    .spacing(8),
                ]
                .spacing(12)
                .into(),
            ),
            self.keyword_preview_card(),
        ]
        .spacing(12)
        .into()
    }

    // ---- 关键字高亮 · 规则 ----
    fn settings_keyword_rules_page(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(10);
        if self.settings_draft.keyword_rules.is_empty() {
            list = list.push(
                text("还没有规则。加一条，比如把 ERROR 标红，终端里出现这个词就会上色。")
                    .size(self.set_fs(12.5)),
            );
        }
        for (i, rule) in self.settings_draft.keyword_rules.iter().enumerate() {
            let mut dots = row![].spacing(5);
            for preset in KEYWORD_COLOR_PRESETS {
                let rgb = parse_hex_color(preset).unwrap_or([255, 0, 0]);
                let color = iced::Color::from_rgb8(rgb[0], rgb[1], rgb[2]);
                let selected = rule.color.eq_ignore_ascii_case(preset);
                let btn = button(text("").size(12))
                    .width(Length::Fixed(20.0))
                    .height(Length::Fixed(20.0))
                    .on_press(Message::KeywordColor(i, preset.to_string()))
                    .style(move |_theme, _status| button::Style {
                        background: Some(iced::Background::Color(color)),
                        border: iced::Border {
                            color: if selected {
                                iced::Color::BLACK
                            } else {
                                iced::Color::TRANSPARENT
                            },
                            width: if selected { 2.0 } else { 0.0 },
                            radius: 10.0.into(),
                        },
                        text_color: iced::Color::TRANSPARENT,
                        ..button::Style::default()
                    });
                // 色点没有文字，提示报色值（纯图标才弹的规矩）。
                dots = dots.push(tip(
                    btn,
                    text(format!("颜色 {preset}")).size(12),
                    tooltip::Position::Top,
                ));
            }
            list = list.push(
                row![
                    checkbox(rule.enabled)
                        .on_toggle(move |v| Message::KeywordEnabled(i, v)),
                    text_input("关键字，如 ERROR", &rule.keyword)
                        .on_input(move |v| Message::KeywordText(i, v))
                        .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Length::Fixed(180.0)),
                    dots,
                    button(text("删除").size(self.set_fs(12.5)))
                        .style(ghost_style)
                        .on_press(Message::KeywordRemove(i)),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        list = list.push(
            button(text("＋ 添加规则").size(self.set_fs(12.5)))
                .style(ghost_style)
                .on_press(Message::KeywordAdd),
        );
        column![
            self.settings_card(
                "高亮规则",
                Some("终端输出里出现关键字的部分前景换成规则颜色（背景不动）。子串匹配、区分大小写；多条规则命中同一处时后写的覆盖先写的。改完所有会话立刻生效。"),
                list.into(),
            ),
            self.keyword_preview_card(),
        ]
        .spacing(12)
        .into()
    }

    // ---- 关键字高亮 · 预览 ----
    fn settings_keyword_preview_page(&self) -> Element<'_, Message> {
        column![
            self.keyword_preview_card(),
            self.settings_card(
                "规则",
                Some("增删改规则在「关键字高亮 · 规则」里，预览会实时跟着变。"),
                button(text("去编辑规则").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::SettingsPage(SettingsPage::KeywordRules))
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    /// 关键字预览卡：示例日志行按当前规则实时上色（与终端里
    /// 同一套 keyword_matches，底色/默认字色用当前终端主题）。
    fn keyword_preview_card(&self) -> Element<'_, Message> {
        let dark = self.is_dark();
        let palette = palette_for(
            if dark {
                &self.settings_draft.term_theme_dark
            } else {
                &self.settings_draft.term_theme_light
            },
            dark,
        );
        let sample = [
            "$ make build && ./run-tests",
            "INFO  server started on port 8080",
            "WARN  cache miss, retrying once",
            "ERROR connection refused, build FAILED",
            "下载完成，校验通过 ok",
        ];
        let mut lines = column![].spacing(3);
        for line in sample {
            let matches = keyword_matches(line, &self.settings_draft.keyword_rules);
            let mut r = row![];
            // 相邻同色字符合并成一段文字，免得一字一个控件。
            let mut seg = String::new();
            let mut seg_color: Option<[u8; 3]> = None;
            for (ch, color) in line.chars().zip(matches.iter()) {
                if *color != seg_color {
                    if !seg.is_empty() {
                        let c = seg_color.unwrap_or(palette.fg);
                        r = r.push(
                            text(std::mem::take(&mut seg))
                                .size(self.set_fs(12.0))
                                .font(iced::Font::MONOSPACE)
                                .color(iced::Color::from_rgb8(c[0], c[1], c[2])),
                        );
                    }
                    seg_color = *color;
                }
                seg.push(ch);
            }
            if !seg.is_empty() {
                let c = seg_color.unwrap_or(palette.fg);
                r = r.push(
                    text(seg)
                        .size(self.set_fs(12.0))
                        .font(iced::Font::MONOSPACE)
                        .color(iced::Color::from_rgb8(c[0], c[1], c[2])),
                );
            }
            lines = lines.push(r);
        }
        let preview = container(lines)
            .width(Fill)
            .padding(12)
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(iced::Color::from_rgb8(
                    palette.bg[0], palette.bg[1], palette.bg[2],
                ))),
                border: iced::Border {
                    radius: 6.0.into(),
                    ..iced::Border::default()
                },
                ..container::Style::default()
            });
        self.settings_card(
            "预览",
            Some("示例日志按当前规则上色，和终端里看到的一致。"),
            preview.into(),
        )
    }

}

// ---------------------------------------------------------------- Modal
// 照 iced 官方 examples/modal（0.14）：stack + opaque + mouse_area。
// 外层 opaque 让遮罩盖住底下；内层 opaque(content) 让点弹窗内部不透到遮罩上。

fn modal<'a>(
    base: impl Into<Element<'a, Message>>,
    content: impl Into<Element<'a, Message>>,
    on_blur: Message,
) -> Element<'a, Message>
where
    Message: Clone + 'a,
{
    stack![
        base.into(),
        opaque(
            mouse_area(
                center(opaque(content)).style(|_theme| {
                    container::Style {
                        background: Some(
                            iced::Color {
                                a: 0.8,
                                ..iced::Color::BLACK
                            }
                            .into(),
                        ),
                        ..container::Style::default()
                    }
                }),
            )
            .on_press(on_blur),
        ),
    ]
    .into()
}

/// 下载中任务的总速度（B/s）和个数。
/// 算法就是原来 Tick 里给边栏仪表算的那份（下载中任务的 speed_bps 求和）；
/// 0.6.2 仪表拿掉后，下载页底部状态行复用它，不另写一套。
fn downloading_speed(tasks: &[GuiTask]) -> (f64, usize) {
    let mut total = 0.0;
    let mut n = 0;
    for t in tasks.iter().filter(|t| t.status == "下载中") {
        total += t.speed_bps;
        n += 1;
    }
    (total, n)
}

/// 任务名太长就截断（iced 的 text 不自动省略）
fn truncate_name(name: &str) -> String {
    if name.chars().count() > 60 {
        format!("{}…", name.chars().take(60).collect::<String>())
    } else {
        name.to_string()
    }
}

/// 系统是不是暗色（0.10.5：macOS 读 AppleInterfaceStyle，Windows 读
/// 注册表 AppsUseLightTheme——此前 Windows 写死 true，跟随系统在
/// Windows 上永远深色；其它系统默认暗色）。只在启动与 Tick 每秒
/// 复查时调用，不再每帧 spawn。
fn system_is_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Dark")
            .unwrap_or(true)
    }
    #[cfg(target_os = "windows")]
    {
        // HKCU\...\Themes\Personalize\AppsUseLightTheme：0 = 深色，
        // 1 = 浅色。reg query 输出含 "0x0"/"0x1"；读不到按深色。
        std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .output()
            .map(|o| !String::from_utf8_lossy(&o.stdout).contains("0x1"))
            .unwrap_or(true)
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        true
    }
}

/// 在系统文件管理器里打开一个文件夹（macOS 访达 / Windows 资源管理器 / Linux xdg-open）
fn open_dir(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// 用指定浏览器打开一个 URL（macOS 上 open -a；其它系统 xdg-open）。
/// 照 egui 版 open_app_url。
fn open_app_url(app: &str, url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-a", app, url])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| true)
            .unwrap_or(false)
    }
}

/// 两列表格的一行：固定 90px 的标签 + 值（SSH 提问弹窗用）。
fn label_row<'a>(label: &'static str, value: Element<'a, Message>) -> Element<'a, Message> {
    row![
        text(label).size(14).width(Length::Fixed(90.0)),
        value,
    ]
    .spacing(8)
    .align_y(iced::alignment::Vertical::Center)
    .into()
}


/// 在系统文件管理器里定位文件：macOS 访达选中、Windows 资源管理器选中、Linux 打开所在文件夹
fn reveal_in_file_manager(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg("/select,")
            .arg(path)
            .spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let dir = path.parent().unwrap_or(std::path::Path::new("."));
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 改 HOME 的锁在 crate::yt::lock_test_home()（共享的，telegram.rs
    // 的测试也要拿同一把；中毒时恢复，不让一个测试的 panic 连累其他测试）。
    #[test]
    fn window_settings_carries_logo_icon() {
        // 0.8.11：窗口设置必须带 logo 图标，Windows 标题栏左上角和
        // 任务栏按钮才显示 HapCD 图标而不是默认图标。
        assert!(window_settings().icon.is_some());
    }

    #[test]
    fn versions_agree_everywhere() {
        // 版本号五处必须一致：Cargo.toml（CARGO_PKG_VERSION）、
        // engine 的 DEFAULT_UA、extension/manifest.json、Cargo.lock
        // 与 README 更新日志。0.8.17 首版补丁漏了 manifest.json
        // （还停在 0.8.16），这条测试钉住五处，漏改任何一处都红。
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            crate::engine::DEFAULT_UA,
            format!("HapCD/{version}"),
            "engine DEFAULT_UA 版本与 Cargo.toml 不一致"
        );
        let manifest = include_str!("../extension/manifest.json");
        let manifest_version = manifest
            .split("\"version\"")
            .nth(1)
            .and_then(|rest| rest.split('"').nth(1))
            .expect("manifest.json 应有 version 字段");
        assert_eq!(
            manifest_version, version,
            "extension/manifest.json 版本与 Cargo.toml 不一致"
        );
        let lock = include_str!("../Cargo.lock");
        let lock_version = lock
            .split("name = \"hapcd\"")
            .nth(1)
            .and_then(|rest| rest.split("\"").nth(1))
            .expect("Cargo.lock 应有 hapcd 包版本");
        assert_eq!(lock_version, version, "Cargo.lock 版本与 Cargo.toml 不一致");
        let readme = include_str!("../README.md");
        assert!(
            readme.contains(&format!("**{version}**")),
            "README 更新日志应有 {version} 条目"
        );
    }

    #[test]
    fn clipboard_url_heuristic_matches_egui_rules() {
        // 视频页面（没后缀也认）
        assert!(looks_like_download_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(looks_like_download_url("https://www.bilibili.com/video/BV1xx411c7mD"));
        // 带可下载后缀的直链
        assert!(looks_like_download_url("https://example.com/a/b.mp4?x=1"));
        assert!(looks_like_download_url("https://example.com/file.ZIP"));
        assert!(looks_like_download_url("https://example.com/list.m3u8"));
        // 不认的：普通网页、多行、非 http(s)
        assert!(!looks_like_download_url("https://github.com/dardiao/HapCD"));
        assert!(!looks_like_download_url("https://example.com/a.mp4\nhttps://example.com/b.mp4"));
        assert!(!looks_like_download_url("ftp://example.com/a.mp4"));
        assert!(!looks_like_download_url(""));
        assert!(!looks_like_download_url("随便复制的一段话"));
        // 以下并入自 tasks.rs 已删的重复实现测试（0.9.3 删重复 DOWNLOAD_EXTS）
        assert!(looks_like_download_url("https://example.com/file.mp4"));
        assert!(looks_like_download_url("https://example.com/a.zip?x=1"));
        assert!(looks_like_download_url("https://example.com/dir/file.m3u8"));
        assert!(looks_like_download_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(looks_like_download_url("https://www.bilibili.com/video/BV123"));
        assert!(!looks_like_download_url("https://example.com/page"));
        assert!(!looks_like_download_url("hello world"));
        assert!(!looks_like_download_url(
            "https://example.com/page\nhttps://example.com/a.mp4"
        ));
        assert!(!looks_like_download_url("magnet:?xt=urn:btih:abc"));
    }

    #[test]
    fn tg_truncate_title_short_text_unchanged() {
        // 短标题：原样返回，不截断。
        assert_eq!(tg_truncate_title("精选系列—探花", 551.0), ("精选系列—探花".to_string(), false));
        assert_eq!(tg_truncate_title("", 551.0), (String::new(), false));
        // 刚好放得下（"ab" = 13px）也不截断。
        assert_eq!(tg_truncate_title("ab", 13.0), ("ab".to_string(), false));
    }

    #[test]
    fn tg_truncate_title_long_cjk_gets_ellipsis() {
        // 中文 12px/字：100px 预算放 7 个字 + "…"（7*12+12=96），第 8 个字放不下。
        assert_eq!(
            tg_truncate_title("一二三四五六七八九十", 100.0),
            ("一二三四五六七…".to_string(), true)
        );
        // 预算太窄、连一个字 + "…" 都放不下时，只剩 "…"。
        assert_eq!(tg_truncate_title("abc", 13.0), ("…".to_string(), true));
    }

    #[test]
    fn tg_truncate_title_long_ascii_gets_ellipsis() {
        // ASCII 6.5px/字：100px 预算放 13 个 "a" + "…"（13*6.5+12=96.5）。
        assert_eq!(
            tg_truncate_title(&"a".repeat(100), 100.0),
            (format!("{}…", "a".repeat(13)), true)
        );
    }

    #[test]
    fn tg_truncate_title_folds_newlines_and_mixed_width() {
        // 换行折成空格：行数不会被撑成多行。
        assert_eq!(
            tg_truncate_title("第一行\n第二行", 551.0),
            ("第一行 第二行".to_string(), false)
        );
        // 中英混排："abc中文" = 43.5px，下一个 'd' 再加 "…" 就超 60px 预算。
        assert_eq!(
            tg_truncate_title("abc中文defgh", 60.0),
            ("abc中文…".to_string(), true)
        );
    }

    #[test]
    fn tg_title_text_width_follows_window_width() {
        // 标题列宽 = 窗口宽 − 691（活动轨 52 + 侧栏 232 + 页面 24
        // + 卡片 20 + 表框 2 + 三列固定宽及内边距 308 + 列间隙 3
        // + 标题内边距 16 + 复选框及间距 26 + 安全余量 8）。
        // 0.9.2：频道/群列改下拉后不再扣那 280px。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-tg-title-width-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.term.window_size = Size::new(1024.0, 768.0);
        assert_eq!(app.tg_title_text_width(), 333.0);
        app.term.window_size = Size::new(1600.0, 900.0);
        assert_eq!(app.tg_title_text_width(), 909.0);
    }


    #[test]
    fn ssh_saved_host_roundtrip_save_reload_dedup_and_fill() {
        // hosts.json 链路：保存 → 写盘 → 新 App 重载 → 去重 → 点一下填进表单。
        // 数据目录用临时 HOME（照 telegram 测试的做法），不碰真 ~/.hapcd/。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-hosts-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);

        let mut app = App::new();
        app.term_ensure_hosts();
        assert!(app.term.hosts.is_empty(), "新数据目录里应没有已保存主机");
        app.term_remember_host(
            "生产机".to_string(),
            "43.108.96.51".to_string(),
            22,
            "root".to_string(),
        );
        assert_eq!(app.term.hosts.len(), 1);
        assert_eq!(app.term.hosts[0].display_name(), "生产机");
        // 写盘了：文件存在且内容就是这一条（只存名字+三项，不存密码）
        let text = std::fs::read_to_string(term_hosts_path()).expect("hosts.json 应已写盘");
        let saved: Vec<SavedHost> = serde_json::from_str(&text).expect("hosts.json 应是合法 JSON");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "生产机");
        assert_eq!(saved[0].host, "43.108.96.51");
        assert_eq!(saved[0].port, 22);
        assert_eq!(saved[0].user, "root");
        // 老 hosts.json 没有 name 字段也能读：空名字显示 user@host:port。
        let old: Vec<SavedHost> =
            serde_json::from_str(r#"[{"host":"10.0.0.1","port":22,"user":"root"}]"#)
                .expect("老 hosts.json 应能读");
        assert_eq!(old[0].name, "");
        assert_eq!(old[0].display_name(), "root@10.0.0.1:22");

        // 新 App（模拟重启）重载：列表里有它
        let mut app2 = App::new();
        app2.term_ensure_hosts();
        assert_eq!(app2.term.hosts.len(), 1);
        assert_eq!(app2.term.hosts[0].host, "43.108.96.51");
        assert_eq!(app2.term.hosts[0].port, 22);
        assert_eq!(app2.term.hosts[0].user, "root");

        // 去重：同一 host+port+user 再记一次，不重复存，文件里也只有一条
        app2.term_remember_host("".to_string(), "43.108.96.51".to_string(), 22, "root".to_string());
        assert_eq!(app2.term.hosts.len(), 1);
        // 空名字再记一次不把已有的名字盖掉。
        assert_eq!(app2.term.hosts[0].name, "生产机");
        let text = std::fs::read_to_string(term_hosts_path()).unwrap();
        let saved: Vec<SavedHost> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved.len(), 1);

        // 搜索框过滤只影响显示：按名字/主机/用户名都能找到，
        // 不匹配的词一个都找不到，清空后全回来。
        app2.term.host_search = "生产".to_string();
        assert_eq!(app2.term_visible_host_indices(), vec![0]);
        app2.term.host_search = "43.108".to_string();
        assert_eq!(app2.term_visible_host_indices(), vec![0]);
        app2.term.host_search = "root".to_string();
        assert_eq!(app2.term_visible_host_indices(), vec![0]);
        app2.term.host_search = "不存在的主机".to_string();
        assert!(app2.term_visible_host_indices().is_empty());
        app2.term.host_search.clear();
        assert_eq!(app2.term_visible_host_indices(), vec![0]);

        // [删除]：再记一条 127.0.0.1:1，删掉第一条，内存和文件里都只剩第二条。
        app2.term_remember_host("".to_string(), "127.0.0.1".to_string(), 1, "root".to_string());
        assert_eq!(app2.term.hosts.len(), 2);
        let _ = app2.update(Message::TermSshSavedDelete(0));
        assert_eq!(app2.term.hosts.len(), 1);
        assert_eq!(app2.term.hosts[0].host, "127.0.0.1");
        let text = std::fs::read_to_string(term_hosts_path()).unwrap();
        let saved: Vec<SavedHost> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].host, "127.0.0.1");

        // [连接]：填进表单 + 登记了一路 SSH 会话（正在连接）。
        // 连 127.0.0.1:1（没人听）立刻报连接错误，验证新的 SSH 登记 +
        // Tick drain + 出错清理整条链路；不要连真主机。
        let _ = app2.update(Message::TermSshSavedConnect(0));
        assert_eq!(app2.term.ssh_form.host, "127.0.0.1");
        assert_eq!(app2.term.ssh_form.port, "1");
        assert_eq!(app2.term.ssh_form.user, "root");
        assert_eq!(app2.term.sessions.len(), 1);
        let id = app2.term.sessions.active_id.unwrap();
        // 没填名字的主机：会话标签用 user@host:port。
        assert_eq!(
            app2.term.sessions.get(id).unwrap().name,
            "root@127.0.0.1:1"
        );
        assert!(app2.term.ssh_extras.contains_key(&id));

        // 等连接失败的事件被 Tick drain：会话留在列表里标错误，
        // 提问通道已清理，状态行写了连接失败。
        let mut failed = false;
        for _ in 0..50 {
            app2.term_poll_events();
            if let SessionStatus::Error(_) = &app2.term.sessions.get(id).unwrap().status {
                failed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(failed, "连接 127.0.0.1:1 应该很快失败");
        assert!(!app2.term.ssh_extras.contains_key(&id));
        assert!(
            app2.term.status_line.contains("127.0.0.1"),
            "状态行应写连接失败：{}",
            app2.term.status_line
        );

        let _ = app2.update(Message::TermSessionClose(id));
        assert!(app2.term.sessions.is_empty());
    }

    #[test]
    fn term_poll_events_forwards_terminal_replies_to_input() {
        // 0.8.16：GUI 排空输出时必须把终端回复（DSR 光标位置等）
        // 发回会话输入通道——conhost 启动时等这个回复，丢了它关
        // 伪控制台就永远等不到 conhost 退出。这里用假会话注入一
        // 个 DSR 查询输出，断言回复到达输入通道。
        use std::sync::mpsc;
        let mut app = App::new();
        let (event_tx, events) = mpsc::channel::<TermEvent>();
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control, _control_rx) =
            mpsc::channel::<crate::term::session::SessionControl>();
        app.term.sessions.add_ssh(
            "test".to_string(),
            TermState::new(20, 5),
            crate::term::session::SessionHandle::new(events, input, control, std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        event_tx
            .send(TermEvent::Output(b"\x1b[6n".to_vec()))
            .unwrap();
        app.term_poll_events();
        assert_eq!(
            input_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            b"\x1b[1;1R".to_vec()
        );
    }

    #[test]
    fn term_new_local_spawns_three_switch_and_close_middle() {
        // 0.3.0 多会话：点三次“新建终端”得三个本地终端（名字 1/2/3，
        // 编号永不复用），切到中间再关掉它不影响另外两个。
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        // 注意：这个测试不碰 hosts.json / 数据目录，所以不改 HOME
        //（并行跑的其他测试会改 HOME，改了反而互相干扰）。
        let mut app = App::new();
        let _ = app.update(Message::TermNewLocal);
        let _ = app.update(Message::TermNewLocal);
        let _ = app.update(Message::TermNewLocal);
        assert_eq!(app.term.sessions.len(), 3);
        let ids: Vec<u64> = app
            .term
            .sessions
            .sessions
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(app.term.sessions.get(ids[0]).unwrap().name, "本地终端 1");
        assert_eq!(app.term.sessions.get(ids[1]).unwrap().name, "本地终端 2");
        assert_eq!(app.term.sessions.get(ids[2]).unwrap().name, "本地终端 3");
        assert_eq!(app.term.sessions.active_id, Some(ids[2]));

        // 切到中间再关掉它：剩下 1 和 3，当前选中回到 3。
        let _ = app.update(Message::TermSessionSwitch(ids[1]));
        assert_eq!(app.term.sessions.active_id, Some(ids[1]));
        let _ = app.update(Message::TermSessionClose(ids[1]));
        assert_eq!(app.term.sessions.len(), 2);
        assert!(app.term.sessions.get(ids[1]).is_none());
        assert_eq!(app.term.sessions.active_id, Some(ids[2]));
        assert_eq!(app.term.sessions.get(ids[0]).unwrap().name, "本地终端 1");
        assert_eq!(app.term.sessions.get(ids[2]).unwrap().name, "本地终端 3");

        // 再新建一个：编号是 4，不是复用的 2。
        let _ = app.update(Message::TermNewLocal);
        assert_eq!(app.term.sessions.len(), 3);
        let active = app.term.sessions.active_id.unwrap();
        assert_eq!(
            app.term.sessions.get(active).unwrap().name,
            "本地终端 4"
        );

        // 收尾：全关掉，不留 shell。
        for id in app
            .term
            .sessions
            .sessions
            .iter()
            .map(|s| s.id)
            .collect::<Vec<u64>>()
        {
            let _ = app.update(Message::TermSessionClose(id));
        }
        assert!(app.term.sessions.is_empty());
    }

    #[test]
    fn term_status_after_close_wording_table() {
        // 关会话后状态行的措辞表（纯函数，不用真 PTY）：一个不剩按
        // 关掉的种类写“已关闭”；还有会话就反映当前那个的种类+状态。
        use TermSessionKind::{Local, Ssh};
        // 关掉最后一个：本地 → 已关闭终端；SSH → 已断开 SSH 连接。
        assert_eq!(term_status_after_close(false, None), "已关闭终端");
        assert_eq!(term_status_after_close(true, None), "已断开 SSH 连接。");
        // 当前是运行中的本地终端。
        assert_eq!(
            term_status_after_close(false, Some((Local, &SessionStatus::Running, false))),
            "本地终端运行中"
        );
        // 当前是已连接的 SSH。
        assert_eq!(
            term_status_after_close(false, Some((Ssh, &SessionStatus::Running, false))),
            "SSH 已连接"
        );
        // 当前是还在连接中的 SSH：不许冒充已连接。
        assert_eq!(
            term_status_after_close(false, Some((Ssh, &SessionStatus::Running, true))),
            "正在连接…"
        );
        // 当前已退出：SSH / 本地带退出码 / 本地无退出码。
        assert_eq!(
            term_status_after_close(false, Some((Ssh, &SessionStatus::Exited(None), false))),
            "SSH 会话已结束"
        );
        assert_eq!(
            term_status_after_close(false, Some((Local, &SessionStatus::Exited(Some(3)), false))),
            "本地终端已退出（退出码 3）"
        );
        assert_eq!(
            term_status_after_close(false, Some((Local, &SessionStatus::Exited(None), false))),
            "本地终端已退出"
        );
        // 当前报错：写它自己的错误信息，不停在旧的“运行中”上。
        assert_eq!(
            term_status_after_close(
                false,
                Some((Ssh, &SessionStatus::Error("连接失败".to_string()), false))
            ),
            "连接失败"
        );
    }

    #[test]
    fn closing_terminal_tab_refreshes_status_line() {
        // 0.8.10：× 关会话后状态行要说真话。关掉唯一一个本地终端，
        // 状态行从“本地终端运行中”变成“已关闭终端”；两个会话关掉
        // 当前那个，状态行反映剩下的那个；关掉唯一的 SSH 会话写
        // “已断开 SSH 连接。”。本地终端是真 PTY（照
        // term_new_local_spawns_three_switch_and_close_middle 的做法），
        // SSH 会话用假 handle 登记，不连真主机。
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let mut app = App::new();

        // 唯一一个本地终端：关掉后状态行不再声称有终端在运行。
        let _ = app.update(Message::TermNewLocal);
        let only = app.term.sessions.active_id.unwrap();
        app.term.status_line = "本地终端运行中".to_string();
        let _ = app.update(Message::TermSessionClose(only));
        assert!(app.term.sessions.is_empty());
        assert_eq!(app.term.status_line, "已关闭终端");

        // 两个本地终端：关掉当前那个，剩下的在运行，状态行反映它。
        let _ = app.update(Message::TermNewLocal);
        let _ = app.update(Message::TermNewLocal);
        assert_eq!(app.term.sessions.len(), 2);
        let active = app.term.sessions.active_id.unwrap();
        app.term.status_line = "已新建本地终端".to_string();
        let _ = app.update(Message::TermSessionClose(active));
        assert_eq!(app.term.sessions.len(), 1);
        assert_eq!(app.term.status_line, "本地终端运行中");
        // 关掉剩下的那个，又回到“已关闭终端”。
        let last = app.term.sessions.active_id.unwrap();
        let _ = app.update(Message::TermSessionClose(last));
        assert!(app.term.sessions.is_empty());
        assert_eq!(app.term.status_line, "已关闭终端");

        // 唯一的 SSH 会话（假 handle 登记）：关掉写“已断开 SSH 连接。”。
        let (_etx, events) = std::sync::mpsc::channel::<TermEvent>();
        let (input, _irx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (control, _crx) = std::sync::mpsc::channel::<SessionControl>();
        let handle = crate::term::session::SessionHandle::new(events, input, control, std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let ssh_id = app
            .term
            .sessions
            .add_ssh("root@h:22".to_string(), TermState::new(80, 24), handle);
        app.term.status_line = "SSH 已连接".to_string();
        let _ = app.update(Message::TermSessionClose(ssh_id));
        assert!(app.term.sessions.is_empty());
        assert_eq!(app.term.status_line, "已断开 SSH 连接。");
    }

    #[test]
    fn two_ssh_connects_are_independent_sessions() {
        // 0.4.0 多 SSH：连续点两次“连接”（同一台 127.0.0.1:1），得两路
        // 独立会话，谁也不顶掉谁；两路都失败后 connecting 集合清空，
        // 本地终端不受影响。数据目录用临时 HOME，不碰真 ~/.hapcd/。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-two-ssh-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let mut app = App::new();
        let _ = app.update(Message::TermNewLocal);
        let local_id = app.term.sessions.active_id.unwrap();
        assert_eq!(app.term.sessions.len(), 1);

        // 填表单连 127.0.0.1:1（没人听），连点两次。
        app.term.ssh_form.host = "127.0.0.1".to_string();
        app.term.ssh_form.port = "1".to_string();
        app.term.ssh_form.user = "root".to_string();
        let _ = app.update(Message::TermSshConnect);
        let id1 = app.term.sessions.active_id.unwrap();
        let _ = app.update(Message::TermSshConnect);
        let id2 = app.term.sessions.active_id.unwrap();
        assert_ne!(id1, id2, "第二路 SSH 应该是新会话，不是顶掉第一路");
        assert_eq!(app.term.sessions.len(), 3);
        // 第二路没被第一路的“正在连接”拦住：两路都在 connecting 集合里。
        assert!(app.term.connecting_sessions.contains(&id1));
        assert!(app.term.connecting_sessions.contains(&id2));
        assert_eq!(
            app.term.sessions.get(id1).unwrap().name,
            "root@127.0.0.1:1"
        );
        assert_eq!(
            app.term.sessions.get(id2).unwrap().name,
            "root@127.0.0.1:1"
        );

        // 等两路都失败：会话留在列表里标错误，connecting 集合清空，
        // 本地终端还在运行中。
        let mut drained = false;
        for _ in 0..50 {
            app.term_poll_events();
            if app.term.connecting_sessions.is_empty() {
                drained = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(drained, "两路 127.0.0.1:1 连接应该很快都失败");
        assert!(matches!(
            app.term.sessions.get(id1).unwrap().status,
            SessionStatus::Error(_)
        ));
        assert!(matches!(
            app.term.sessions.get(id2).unwrap().status,
            SessionStatus::Error(_)
        ));
        assert!(!app.term.ssh_extras.contains_key(&id1));
        assert!(!app.term.ssh_extras.contains_key(&id2));
        assert_eq!(
            app.term.sessions.get(local_id).unwrap().status,
            SessionStatus::Running
        );
        // 工具条只显示短状态“错误”，不把整句错误信息塞进工具条（否则按钮被挤出右边界）。
        assert_eq!(
            app.term_session_state_short(app.term.sessions.get(id1).unwrap()),
            "错误"
        );
        assert_eq!(
            app.term_session_state_short(app.term.sessions.get(local_id).unwrap()),
            "运行中"
        );

        for id in [local_id, id1, id2] {
            let _ = app.update(Message::TermSessionClose(id));
        }
        assert!(app.term.sessions.is_empty());
    }

    #[test]
    fn term_area_size_subtracts_host_sidebar_width() {
        // 0.6.0：图标轨 60px（固定不收起）+ 主机边栏展开 220px。
        // 展开态 1024×768：宽 1024-60-32-220-8=704 → 704/7.8=90 列；
        // 0.8.0：标签栏搬进窗口级标题栏，终端页内不再扣标签栏与内容
        // 之间的 8px 间距，高度公式变成“窗口高 − 96”：
        // 高 768-36-18-32-10=672 → 672/16.9=39 行（行数不变）。
        // 0.6.1：这个测试断言默认展开态（collapsed=false，来自设置），
        // 所以也要拿 HOME 锁 + 用全新临时 HOME，否则并行跑的其他测试
        // 改了 HOME、App::new() 读到别人存的 collapsed=true 就挂。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-term-size-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let app = App::new();
        assert!(!app.sidebar_collapsed);
        assert_eq!(app.term_area_size(), Size::new(700.0, 431.0));
        assert_eq!(app.term_size(), (89, 25));
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 7.8 <= 700.0, "格子总宽不能超过画布实际宽度");
        // 更宽的窗口也一样：1600×900 → 宽 1280 → 164 列，804/16.9=47 行。
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        assert_eq!(wide.term_area_size(), Size::new(1276.0, 563.0));
        assert_eq!(wide.term_size(), (163, 33));
    }

    #[test]
    fn term_area_size_collapsed_sidebar_gives_canvas_the_width_back() {
        // 0.6.0 收起态：主机边栏 220px 不扣，画布占满腾出来的宽度。
        // 1024×768：宽 1024-60-32-8=924 → 924/7.8=118 列，行数不变 39 行；
        // 1600×900：宽 1600-60-32-8=1500 → 1500/7.8=192 列，47 行。
        // 0.8.0：高度公式同展开态（窗口高 − 96）：672 / 804px，行数不变。
        let mut app = App::new();
        app.sidebar_collapsed = true;
        assert_eq!(app.term_area_size(), Size::new(932.0, 431.0));
        assert_eq!(app.term_size(), (119, 25));
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 7.8 <= 932.0, "格子总宽不能超过画布实际宽度");
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        wide.sidebar_collapsed = true;
        assert_eq!(wide.term_area_size(), Size::new(1508.0, 563.0));
        assert_eq!(wide.term_size(), (193, 33));
    }

    #[test]
    fn tool_is_three_tools_and_sftp_panel_stays_terminal() {
        // 0.10.3：rail 三工具（下载/终端/活动），文件并入终端页
        // 下半部——面板展开时当前工具仍是终端，顶栏不再显示页面
        // 标题、⌘K pill 已去除（title_bar_row 冒烟在下一测试）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-three-tools-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.page = Page::Tasks;
        assert_eq!(app.tool(), Tool::Downloads);
        app.page = Page::Telegram;
        assert_eq!(app.tool(), Tool::Downloads);
        app.page = Page::Extensions;
        assert_eq!(app.tool(), Tool::Downloads);
        app.page = Page::Terminal;
        assert_eq!(app.tool(), Tool::Terminal);
        app.term.sftp_panel_open = true;
        assert_eq!(app.tool(), Tool::Terminal);
        app.page = Page::Activity;
        assert_eq!(app.tool(), Tool::Activity);
    }

    #[test]
    fn title_bar_row_and_view_build_for_every_page() {
        // 0.8.0 冒烟：四页的标题栏行 + 整窗 view() 都能建成不 panic。
        // 终端页的 terminal_page() 里不再单独渲染标签栏行（标签栏只在
        // title_bar_row 里）；标签栏上移后画布高度变成 H − 96，见上面
        // 两个 term_area_size 测试的 672 / 804 断言。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-titlebar-view-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        for page in [Page::Tasks, Page::Telegram, Page::Extensions, Page::Terminal] {
            app.page = page;
            let _ = app.title_bar_row();
            let _ = app.view();
        }
        // 终端页单独再建一次：无会话时是空状态，不依赖标签栏行。
        app.page = Page::Terminal;
        let _ = app.terminal_page();
    }

    #[test]
    fn title_bar_drag_and_maximize_messages_are_handled() {
        // 0.8.0：标题栏空白处的拖窗口 / 双击最大化消息有人接（发
        // window::latest().and_then(window::drag / toggle_maximize)），
        // 不改任何应用状态（窗口操作本身由 iced 发出去，这里只断言
        // update 不 panic、不碰状态）。
        let mut app = App::new();
        app.page = Page::Terminal;
        let _ = app.update(Message::TitleBarDrag);
        assert_eq!(app.page, Page::Terminal);
        assert!(app.term.sessions.is_empty());
        let _ = app.update(Message::TitleBarToggleMaximize);
        assert_eq!(app.page, Page::Terminal);
        assert!(app.term.sessions.is_empty());
    }

    #[test]
    fn close_tab_via_x_never_selects_the_closed_tab() {
        // 0.8.0 × 回归：点 × 是关闭会话，不是选中它——关掉非活动标签
        // 时当前选中不动；关掉活动标签时选中移到幸存的会话，绝不能还
        // 指着已关闭的 id。标签文字 button + × 独立 button 并列的结构
        // （term_session_tabs）是这个行为的前提，别改成 mouse_area 包裹。
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let mut app = App::new();
        let _ = app.update(Message::TermNewLocal);
        let _ = app.update(Message::TermNewLocal);
        let _ = app.update(Message::TermNewLocal);
        assert_eq!(app.term.sessions.len(), 3);
        let ids: Vec<u64> = app
            .term
            .sessions
            .sessions
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(app.term.sessions.active_id, Some(ids[2]));

        // 关一个没选中的：选中不动，剩下 2 个。
        let _ = app.update(Message::TermSessionClose(ids[0]));
        assert_eq!(app.term.sessions.len(), 2);
        assert!(app.term.sessions.get(ids[0]).is_none());
        assert_eq!(app.term.sessions.active_id, Some(ids[2]));

        // 关当前选中的：选中移到幸存者，绝不指着已关的 id。
        let _ = app.update(Message::TermSessionClose(ids[2]));
        assert_eq!(app.term.sessions.len(), 1);
        assert!(app.term.sessions.get(ids[2]).is_none());
        assert_eq!(app.term.sessions.active_id, Some(ids[1]));
        assert!(app.term.sessions.get(ids[1]).is_some());

        // 收尾：全关掉，不留 shell。
        for id in app
            .term
            .sessions
            .sessions
            .iter()
            .map(|s| s.id)
            .collect::<Vec<u64>>()
        {
            let _ = app.update(Message::TermSessionClose(id));
        }
        assert!(app.term.sessions.is_empty());
    }

    #[test]
    fn sidebar_toggle_flips_state_and_resizes_grid() {
        // 顶栏折叠按钮的消息：展开 → 折叠（格子 89→119 列）→ 再点回来。
        // 活动轨固定 52px，不参与收放：两次切换只动工具侧栏。
        // 初始格子数依赖默认展开态，拿 HOME 锁 + 全新临时 HOME，
        // 免得并行测试改了 HOME 导致读到折叠态。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-toggle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        assert_eq!(app.term_size(), (89, 25));
        let _ = app.update(Message::ToggleSidebar);
        assert!(app.sidebar_collapsed);
        assert_eq!(app.store.auth.sidebar_collapsed, Some(true));
        assert_eq!(app.term_size(), (119, 25));
        let _ = app.update(Message::ToggleSidebar);
        assert!(!app.sidebar_collapsed);
        assert_eq!(app.store.auth.sidebar_collapsed, Some(false));
        assert_eq!(app.term_size(), (89, 25));
    }

    #[test]
    fn theme_button_cycles_light_dark_follow() {
        // 0.6.2：主题按钮三态循环 light → dark → follow → light，
        // 按 theme 字符串本身轮转，不再按 is_dark() 反切。
        // 临时 HOME + 锁：App::new() 读设置，免得并行测试互相踩。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-theme-cycle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        // 从 light 起：draft 和 auth 都先对齐，避免旧草稿干扰。
        app.store.auth.theme = "light".to_string();
        app.settings_draft.theme = "light".to_string();
        let _ = app.update(Message::ToggleTheme);
        assert_eq!(app.store.auth.theme, "dark");
        let _ = app.update(Message::ToggleTheme);
        assert_eq!(app.store.auth.theme, "follow");
        let _ = app.update(Message::ToggleTheme);
        assert_eq!(app.store.auth.theme, "light");
        // 从 follow 起也一样：follow → light。
        app.store.auth.theme = "follow".to_string();
        app.settings_draft.theme = "follow".to_string();
        let _ = app.update(Message::ToggleTheme);
        assert_eq!(app.store.auth.theme, "light");
    }

    #[test]
    fn show_settings_opens_modal() {
        // 0.8.5：设置入口从 dock 搬到下载页，齿轮按钮发的还是
        // ShowSettings；钉住这条线——点它必须打开设置弹窗，并且
        // 草稿从当前设置重读一份。视图本身（按钮放哪）由 Xvfb 验。
        // 临时 HOME + 锁：App::new() 读设置，免得并行测试互相踩。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-show-settings-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        assert!(!app.show_settings);
        app.store.auth.threads = 7;
        let _ = app.update(Message::ShowSettings);
        assert!(app.show_settings);
        assert_eq!(app.settings_draft.threads, 7);
        let _ = app.update(Message::HideSettings);
        assert!(!app.show_settings);
    }

    #[test]
    fn settings_nav_groups_match_scoped_structure() {
        // 0.10.0 导航结构钉死：用户圈定的外观/终端/SFTP/关键字高亮
        // 四组 + HapCD 自有下载组（旧四页签不丢项）；快捷键速查
        // 不迁入（保持 ? 弹窗）。
        let groups: Vec<(&str, Vec<&str>)> = SETTINGS_GROUPS
            .iter()
            .map(|(g, _, items)| (*g, items.iter().map(|(_, l)| *l).collect()))
            .collect();
        assert_eq!(
            groups,
            vec![
                ("外观", vec!["常规", "主题", "浅色背景图", "深色背景图"]),
                ("下载", vec!["通用", "通知", "插件嗅探", "高级"]),
                (
                    "终端",
                    vec!["字体配置", "终端交互", "侧栏功能", "本地终端"]
                ),
                ("SFTP", vec!["文件传输"]),
                ("关键字高亮", vec!["常规", "预览", "规则"]),
            ]
        );
        assert_eq!(SettingsPage::AppearanceTheme.title(), "外观 · 主题");
        assert_eq!(SettingsPage::KeywordRules.title(), "关键字高亮 · 规则");
    }

    #[test]
    fn settings_new_controls_sync_draft_to_store() {
        // 0.10.0 新控件全走 settings_draft + apply_settings：
        // 改完 store.auth 立刻是新值（Tick 再写回 settings.json）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-settings-0100-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        let _ = app.update(Message::ShowSettings);
        let _ = app.update(Message::SetLanguage("zh".to_string()));
        let _ = app.update(Message::SetThemeMode("light".to_string()));
        let _ = app.update(Message::SetUiFontSize(16.0));
        // 紧凑开关与密度三档同一字段。
        let _ = app.update(Message::SetCompactMode(true));
        assert_eq!(app.store.auth.density, "compact");
        let _ = app.update(Message::SetCompactMode(false));
        assert_eq!(app.store.auth.density, "standard");
        let _ = app.update(Message::SetTermTheme(true, "tokyo-night".to_string()));
        let _ = app.update(Message::SetTermTheme(false, "solarized-light".to_string()));
        let _ = app.update(Message::SetTermFontFamily("Menlo".to_string()));
        let _ = app.update(Message::SetTermFontSize(15.0));
        let _ = app.update(Message::SetTermBgLight("/tmp/a.png".to_string()));
        let _ = app.update(Message::SetTermBgDark("/tmp/b.png".to_string()));
        let _ = app.update(Message::ClearTermBg(false));
        let _ = app.update(Message::KeywordAdd);
        let _ = app.update(Message::KeywordText(0, "ERROR".to_string()));
        let _ = app.update(Message::KeywordColor(0, "#FF8800".to_string()));
        let _ = app.update(Message::SetSftpShowHidden(false));
        let auth = &app.store.auth;
        assert_eq!(auth.language, "zh");
        assert_eq!(auth.theme, "light");
        assert_eq!(auth.ui_font_size, 16.0);
        assert_eq!(auth.term_theme_dark, "tokyo-night");
        assert_eq!(auth.term_theme_light, "solarized-light");
        assert_eq!(auth.term_font_family, "Menlo");
        assert_eq!(app.term_font_size(), 15.0);
        assert_eq!(auth.term_bg_light, "", "清除后浅色背景图路径为空");
        assert_eq!(auth.term_bg_dark, "/tmp/b.png");
        assert_eq!(auth.keyword_rules.len(), 1);
        assert_eq!(auth.keyword_rules[0].keyword, "ERROR");
        assert_eq!(auth.keyword_rules[0].color, "#FF8800");
        assert!(auth.keyword_rules[0].enabled);
        assert!(!auth.sftp_show_hidden);
        // 删规则 + 越界删不 panic。
        let _ = app.update(Message::KeywordRemove(0));
        let _ = app.update(Message::KeywordRemove(9));
        assert!(app.store.auth.keyword_rules.is_empty());
    }

    #[test]
    fn term_appearance_applies_to_all_sessions() {
        // 主题/关键字设置变更立刻应用到所有会话；明暗切换换栏；
        // 关键字总开关关掉后不上色（规则保留）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-term-appearance-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        for name in ["root@a:22", "root@b:22"] {
            let (_etx, events) = std::sync::mpsc::channel();
            let (input, _irx) = std::sync::mpsc::channel();
            let (control, _crx) = std::sync::mpsc::channel();
            let handle = crate::term::session::SessionHandle::new(
                events,
                input,
                control,
                std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            app.term
                .sessions
                .add_ssh(name.to_string(), TermState::new(40, 5), handle);
        }
        for session in app.term.sessions.sessions.iter_mut() {
            session.term.feed(b"ERROR here");
        }
        let _ = app.update(Message::ShowSettings);
        let _ = app.update(Message::SetThemeMode("dark".to_string()));
        let _ = app.update(Message::SetTermTheme(true, "tokyo-night".to_string()));
        let _ = app.update(Message::KeywordAdd);
        let _ = app.update(Message::KeywordText(0, "ERROR".to_string()));
        let tokyo = crate::term::theme::theme_by_id("tokyo-night").unwrap().palette;
        for session in app.term.sessions.sessions.iter() {
            assert_eq!(session.term.palette(), tokyo);
            assert_eq!(
                session.term.visible_cells()[0].fg,
                iced::Color::from_rgb8(0xff, 0, 0),
                "关键字 ERROR 应标红"
            );
        }
        // 切浅色外观：换浅色栏主题（默认 hapcd-light）。
        let _ = app.update(Message::SetThemeMode("light".to_string()));
        let light = crate::term::theme::theme_by_id("hapcd-light").unwrap().palette;
        for session in app.term.sessions.sessions.iter() {
            assert_eq!(session.term.palette(), light);
        }
        // 总开关关：规则还在，但不再上色。
        let _ = app.update(Message::SetKeywordHighlightEnabled(false));
        assert_eq!(app.store.auth.keyword_rules.len(), 1);
        for session in app.term.sessions.sessions.iter() {
            assert_eq!(
                session.term.visible_cells()[0].fg,
                iced::Color::from_rgb8(light.fg[0], light.fg[1], light.fg[2])
            );
        }
    }

    #[test]
    fn sftp_hidden_filter_and_font_clamps() {
        assert!(sftp_entry_visible(".ssh", true));
        assert!(!sftp_entry_visible(".ssh", false));
        assert!(sftp_entry_visible("notes.txt", false));
        assert_eq!(clamp_term_font_size(13.0), 13.0);
        assert_eq!(clamp_term_font_size(100.0), 24.0);
        assert_eq!(clamp_term_font_size(0.0), FONT_SIZE);
        assert_eq!(clamp_term_font_size(f32::NAN), FONT_SIZE);
        assert_eq!(settings_font_scale(14.0), 1.0);
        assert_eq!(settings_font_scale(28.0), 18.0 / 14.0);
        assert_eq!(settings_font_scale(f32::NAN), 1.0);
    }

    #[test]
    fn downloading_speed_sums_only_downloading_tasks() {
        // 0.6.2：下载页底部状态行的总速度 = 下载中任务 speed_bps 求和，
        // 其他状态（完成/排队/已暂停）不计；没下载时个数为 0。
        let mk = |status: &str, speed_bps: f64| GuiTask {
            id: 1,
            url: "https://example.com/a.mp4".to_string(),
            out: "/tmp/a.mp4".to_string(),
            status: status.to_string(),
            downloaded: 0,
            total: 0,
            speed: String::new(),
            speed_bps,
            avg_bps: 0.0,
            started_at: None,
            finished_at: None,
            deleted: false,
            deleted_at: None,
            created_at: 0,
            error: String::new(),
            sniffed: false,
            yt_page: false,
            threads: 8,
            limit: String::new(),
            paused: false,
            cancelled: false,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            name_derived: false,
            yt_out: None,
            skip_probe: false,
            checksum: String::new(),
            auto_retries: 0,
            failed_at: None,
        };
        let tasks = vec![
            mk("下载中", 1_500_000.0),
            mk("下载中", 500_000.0),
            mk("完成", 9_999_999.0),
            mk("排队", 7_000_000.0),
            mk("已暂停", 3_000_000.0),
        ];
        assert_eq!(downloading_speed(&tasks), (2_000_000.0, 2));
        assert_eq!(downloading_speed(&[]), (0.0, 0));
        assert_eq!(downloading_speed(&tasks[2..]), (0.0, 0));
    }

    #[test]
    fn host_sidebar_shortcut_matches_physical_b_with_command_modifier() {
        // 快捷键判别：物理键 KeyB + 本平台主修饰键（Linux 上是 Ctrl，
        // macOS 上是 Cmd/logo）才算；只按 B、只按 Ctrl、Alt+B 都不算。
        use keyboard::key::{Code, Physical};
        let b = keyboard::Key::Character("b".into());
        let plain_b = keyboard::Key::Character("b".into());
        assert!(is_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB)
        ));
        // 物理键是 KeyB 时逻辑键是控制字符 \x02（Linux 上 Ctrl+B 的
        // 样子）也认——按字符判会漏掉这一路。
        let ctrl_char = keyboard::Key::Character("\u{2}".into());
        assert!(is_sidebar_toggle_shortcut(
            &ctrl_char,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_sidebar_toggle_shortcut(
            &plain_b,
            keyboard::Modifiers::empty(),
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT,
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyA)
        ));
        // mac 上 Ctrl+B（control 不是 command）不劫持：留给终端里的 ^B。
        #[cfg(target_os = "macos")]
        assert!(!is_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::CTRL,
            Physical::Code(Code::KeyB)
        ));
    }

    #[test]
    fn sidebar_shortcut_toggles_on_every_tool_page() {
        // TermKey 通路：⌘B 在每个工具页都折叠/展开当前侧栏（0.9.2
        // 统一语义）；弹窗开着时不触发。断言初始展开态，拿 HOME 锁 +
        // 全新临时 HOME 隔离真实 settings.json。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-shortcut-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        use keyboard::key::{Code, Physical};
        let mut app = App::new();
        let toggle = Message::TermKey(
            keyboard::Key::Character("b".into()),
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB),
        );
        // 下载页：折叠 → 展开。
        app.page = Page::Tasks;
        let _ = app.update(toggle.clone());
        assert!(app.sidebar_collapsed);
        let _ = app.update(toggle.clone());
        assert!(!app.sidebar_collapsed);
        // 终端页：同样折叠（旧主机边栏语义并入）。
        app.page = Page::Terminal;
        let _ = app.update(toggle.clone());
        assert!(app.sidebar_collapsed);
        let _ = app.update(toggle.clone());
        assert!(!app.sidebar_collapsed);
        // 弹窗开着（新建主机）：不触发。
        app.term.show_new_host = true;
        let _ = app.update(toggle);
        assert!(!app.sidebar_collapsed);
    }

    #[test]
    fn shell_shortcuts_open_palette_and_switch_tools() {
        // 外壳快捷键走 TermKey 通路：⌘K 开命令面板、Esc 关、
        // ⌘J 收放面板、⌘1/⌘4 切工具、⌘N 开新建下载。
        // 物理键没认出来时逻辑字符兜底（与 Cmd+B 同一套规矩）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-shell-shortcut-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        use keyboard::key::{Code, NativeCode, Physical};
        let cmd = keyboard::Modifiers::COMMAND;
        let mut app = App::new();
        // ⌘K 开面板。
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("k".into()),
            cmd,
            Physical::Code(Code::KeyK),
        ));
        assert!(app.palette_open);
        // 面板开着时再按 ⌘K 不关（只 Esc 关）。
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("k".into()),
            cmd,
            Physical::Code(Code::KeyK),
        ));
        assert!(app.palette_open);
        // Esc 关面板。
        let _ = app.update(Message::TermKey(
            keyboard::Key::Named(keyboard::key::Named::Escape),
            keyboard::Modifiers::empty(),
            Physical::Code(Code::Escape),
        ));
        assert!(!app.palette_open);
        // ⌘J 收放活动面板。
        let panel_before = app.show_panel;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("j".into()),
            cmd,
            Physical::Code(Code::KeyJ),
        ));
        assert_eq!(app.show_panel, !panel_before);
        // ⌘4 去活动、⌘1 回下载。
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("4".into()),
            cmd,
            Physical::Code(Code::Digit4),
        ));
        assert_eq!(app.page, Page::Activity);
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("1".into()),
            cmd,
            Physical::Code(Code::Digit1),
        ));
        assert_eq!(app.page, Page::Tasks);
        // ⌘N 开新建下载弹窗。
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("n".into()),
            cmd,
            Physical::Code(Code::KeyN),
        ));
        assert!(app.show_create);
        // 物理键没认出来时逻辑字符兜底；物理键已认成别的键时不翻案。
        assert_eq!(
            shell_shortcut_code(
                &keyboard::Key::Character("k".into()),
                Physical::Unidentified(NativeCode::Unidentified)
            ),
            Some(Code::KeyK)
        );
        assert_eq!(
            shell_shortcut_code(
                &keyboard::Key::Character("k".into()),
                Physical::Code(Code::KeyA)
            ),
            None
        );
        // 没按 command 时 ⌘K 不触发。
        let mut app2 = App::new();
        let _ = app2.update(Message::TermKey(
            keyboard::Key::Character("k".into()),
            keyboard::Modifiers::empty(),
            Physical::Code(Code::KeyK),
        ));
        assert!(!app2.palette_open);
    }

    #[test]
    fn paste_line_classification() {
        // 0.9.2 ⌘V 分类：直链/视频页/TG/其余，口径与新建下载一致。
        assert_eq!(classify_paste_line("https://example.com/a.zip"), PasteKind::Http);
        assert_eq!(classify_paste_line("https://example.com/v.mp4?x=1"), PasteKind::Http);
        assert_eq!(
            classify_paste_line("https://www.youtube.com/watch?v=abc"),
            PasteKind::YtPage
        );
        assert_eq!(
            classify_paste_line("https://www.bilibili.com/video/BV1xx"),
            PasteKind::YtPage
        );
        assert_eq!(classify_paste_line("https://t.me/somechan/123"), PasteKind::Tg);
        assert_eq!(classify_paste_line("https://t.me/somechan/45/123"), PasteKind::Tg);
        assert_eq!(classify_paste_line("https://t.me/c/123456/789"), PasteKind::Tg);
        assert_eq!(classify_paste_line("t.me/somechan/123"), PasteKind::Tg);
        // 不是可下载链接：一律不处理
        assert_eq!(classify_paste_line("https://github.com/dardiao/HapCD"), PasteKind::None);
        assert_eq!(classify_paste_line("https://t.me/somechan"), PasteKind::None);
        assert_eq!(classify_paste_line("magnet:?xt=urn:btih:abc"), PasteKind::None);
        assert_eq!(classify_paste_line("随便一段文字"), PasteKind::None);
        assert_eq!(classify_paste_line(""), PasteKind::None);
        assert_eq!(classify_paste_line("https://example.com/a.zip 多了字"), PasteKind::None);
    }

    #[test]
    fn density_metrics_standard_matches_090() {
        // 标准档必须与 0.9.0 视觉数值一致；三档单调递增；字符串往返。
        let std_m = density_metrics(Density::Standard);
        assert_eq!(std_m.row_pad_y, 7.0);
        assert_eq!(std_m.list_spacing, 4.0);
        assert_eq!(std_m.item_pad_y, 5.0);
        let c = density_metrics(Density::Compact);
        let w = density_metrics(Density::Comfortable);
        assert!(c.row_pad_y < std_m.row_pad_y && std_m.row_pad_y < w.row_pad_y);
        assert!(c.list_spacing < std_m.list_spacing && std_m.list_spacing < w.list_spacing);
        assert!(c.item_pad_y < std_m.item_pad_y && std_m.item_pad_y < w.item_pad_y);
        for d in [Density::Compact, Density::Standard, Density::Comfortable] {
            assert_eq!(density_from_setting(density_setting_value(d)), d);
        }
        assert_eq!(density_from_setting("不存在的值"), Density::Standard);
        assert_eq!(density_from_setting(""), Density::Standard);
    }

    #[test]
    fn term_rail_badge_rules() {
        // 不在终端页 + 有未读 → 未读会话数；否则沿用会话总数。
        assert_eq!(term_rail_badge(2, 3, false), Some(("2".to_string(), false)));
        assert_eq!(term_rail_badge(0, 3, false), Some(("3".to_string(), false)));
        assert_eq!(term_rail_badge(2, 3, true), Some(("3".to_string(), false)));
        assert_eq!(term_rail_badge(0, 0, false), None);
        assert_eq!(term_rail_badge(1, 1, false), Some(("1".to_string(), false)));
    }

    #[test]
    fn shortcut_rows_cover_real_keys() {
        // 速查表与真实快捷键一致性：shell_shortcut_code 认的键
        //（K/J/N/V/T/1-4）必须都在表里，外加 B/Esc/?；表里不许有
        // 代码里不存在的键（逐项核对集合）。
        use keyboard::key::{Code, Physical};
        let codes = [
            Code::KeyK, Code::KeyJ, Code::KeyN, Code::KeyV, Code::KeyT,
            Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4,
        ];
        for c in codes {
            assert_eq!(
                shell_shortcut_code(&keyboard::Key::Character("x".into()), Physical::Code(c)),
                Some(c),
                "shell_shortcut_code 应认 {c:?}"
            );
        }
        let keys: Vec<String> = SHORTCUT_ROWS.iter().map(|(k, _)| shortcut_key_label(k)).collect();
        let cmd = cmd_key_label();
        for want in [
            format!("{cmd}1"), format!("{cmd}2"), format!("{cmd}3"), format!("{cmd}4"),
            format!("{cmd}K"), format!("{cmd}N"), format!("{cmd}V"), format!("{cmd}T"),
            format!("{cmd}J"), format!("{cmd}B"),
            "Esc".to_string(), "?".to_string(),
        ] {
            assert!(keys.contains(&want), "速查表缺 {want}");
        }
        assert_eq!(keys.len(), 12);
        // ? 判定：字符 ? 命中，带主修饰键不命中，普通字母不命中。
        assert!(is_help_key(
            &keyboard::Key::Character("?".into()),
            keyboard::Modifiers::SHIFT,
            Physical::Code(Code::Slash)
        ));
        assert!(!is_help_key(
            &keyboard::Key::Character("?".into()),
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::Slash)
        ));
        assert!(!is_help_key(
            &keyboard::Key::Character("a".into()),
            keyboard::Modifiers::empty(),
            Physical::Code(Code::KeyA)
        ));
    }

    #[test]
    fn sort_mode_cycles_three_states() {
        assert_eq!(SortMode::Queue.next(), SortMode::CreatedDesc);
        assert_eq!(SortMode::CreatedDesc.next(), SortMode::CreatedAsc);
        assert_eq!(SortMode::CreatedAsc.next(), SortMode::Queue);
        assert_eq!(SortMode::default(), SortMode::Queue);
    }

    #[test]
    fn paste_clipboard_creates_task_and_ignores_non_links() {
        // 0.9.2 ⌘V：直链建任务并切下载页选中；非链接什么都不做；重复链接不重复建。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-paste-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.page = Page::Activity;
        let _ = app.update(Message::PasteClipboard(Some("随便一段文字".to_string())));
        assert_eq!(app.store.tasks.lock().unwrap().len(), 0);
        assert_eq!(app.page, Page::Activity);
        let _ = app.update(Message::PasteClipboard(Some(
            "https://example.com/paste-a.zip".to_string(),
        )));
        {
            let tasks = app.store.tasks.lock().unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].url, "https://example.com/paste-a.zip");
        }
        assert_eq!(app.page, Page::Tasks);
        assert!(app.detail_task.is_some());
        // 重复粘贴同一链接不重复建
        let _ = app.update(Message::PasteClipboard(Some(
            "https://example.com/paste-a.zip".to_string(),
        )));
        assert_eq!(app.store.tasks.lock().unwrap().len(), 1);
        // 多行：一行直链 + 一行废话 → 只建一个
        let _ = app.update(Message::PasteClipboard(Some(
            "废话一行\nhttps://example.com/paste-b.zip".to_string(),
        )));
        assert_eq!(app.store.tasks.lock().unwrap().len(), 2);
    }

    #[test]
    fn help_key_opens_shortcuts_with_guards() {
        // ? 在下载页开速查、Esc 关；终端页 ? 不开（打进 shell）；
        // 新建弹窗开着时 ? 不开。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-help-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        use keyboard::key::{Code, Physical};
        let mut app = App::new();
        let help = || {
            Message::TermKey(
                keyboard::Key::Character("?".into()),
                keyboard::Modifiers::SHIFT,
                Physical::Code(Code::Slash),
            )
        };
        let _ = app.update(help());
        assert!(app.show_shortcuts);
        let _ = app.update(Message::TermKey(
            keyboard::Key::Named(keyboard::key::Named::Escape),
            keyboard::Modifiers::empty(),
            Physical::Code(Code::Escape),
        ));
        assert!(!app.show_shortcuts);
        // 终端页：? 不开速查
        app.page = Page::Terminal;
        let _ = app.update(help());
        assert!(!app.show_shortcuts);
        // 新建弹窗开着：? 不开速查
        app.page = Page::Tasks;
        app.show_create = true;
        let _ = app.update(help());
        assert!(!app.show_shortcuts);
    }

    #[test]
    fn density_setting_persists() {
        // 密度切换写进 settings.json，新 App 读回来保持；老文件无此字段默认标准。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-density-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        assert_eq!(app.density(), Density::Standard);
        let _ = app.update(Message::SetDensity("compact".to_string()));
        assert_eq!(app.density(), Density::Compact);
        let _ = app.update(Message::Tick);
        let text = std::fs::read_to_string(crate::yt::settings_path()).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["density"], "compact");
        let app2 = App::new();
        assert_eq!(app2.density(), Density::Compact);
    }

    #[test]
    fn term_pending_activity_clears_after_drain() {
        // 0.9.2 徽标计数：事件到达计数 +1（send_event），终端页 drain 后清零；
        // drain 前计数非零（徽标据此显示），且输出没有被提前消费。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-badge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        let (event_tx, events) = std::sync::mpsc::channel();
        let (input_tx, _input_rx) = std::sync::mpsc::channel();
        let (control_tx, _control_rx) = std::sync::mpsc::channel();
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        app.term.sessions.sessions.push(crate::term::sessions::TermSession {
            id: 99,
            name: "测试终端".to_string(),
            kind: crate::term::sessions::TermSessionKind::Local,
            term: crate::term::state::TermState::new(80, 24),
            handle: crate::term::session::SessionHandle::new(
                events,
                input_tx,
                control_tx,
                pending.clone(),
            ),
            status: crate::term::sessions::SessionStatus::Running,
            last_sent_size: None,
        });
        crate::term::session::send_event(
            &event_tx,
            &pending,
            crate::term::session::TermEvent::Output(b"hello".to_vec()),
        )
        .unwrap();
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 1);
        // 不在终端页时不 drain，计数保持（徽标显示）；0.9.5 起终端
        // 事件走 TermTick 快速通道，300ms Tick 不再排终端事件。
        app.page = Page::Tasks;
        let _ = app.update(Message::TermTick);
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 1);
        app.page = Page::Terminal;
        let _ = app.update(Message::Tick);
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 1);
        // 终端页 TermTick drain 后清零
        let _ = app.update(Message::TermTick);
        assert_eq!(pending.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn sidebar_state_persists_and_migrates_old_field() {
        // 持久化：折叠状态与宽度写进 settings.json（Tick 存盘），新
        // App 启动时读回来还保持；老设置只有
        // term_host_sidebar_collapsed 时迁移为折叠态。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-sidebar-persist-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        std::fs::create_dir_all(crate::yt::data_dir()).unwrap();
        // 老设置：只有 0.6.0 的主机边栏字段 = true → 迁移为折叠。
        let old_settings = serde_json::json!({"theme": "dark", "term_host_sidebar_collapsed": true});
        std::fs::write(
            crate::yt::settings_path(),
            serde_json::to_string_pretty(&old_settings).unwrap(),
        )
        .unwrap();
        let mut app = App::new();
        assert!(app.sidebar_collapsed);
        assert_eq!(app.sidebar_width, TOOL_SIDEBAR_W);
        // 展开 + 拖宽到 300 → Tick 存盘 → 新字段落盘 → 新 App 读回。
        let _ = app.update(Message::ToggleSidebar);
        let _ = app.update(Message::SidebarDragStart);
        let _ = app.update(Message::SidebarDragMove(MAIN_SIDEBAR_W + 300.0));
        assert_eq!(app.sidebar_width, 300.0);
        let _ = app.update(Message::SidebarDragEnd);
        let _ = app.update(Message::Tick);
        let text = std::fs::read_to_string(crate::yt::settings_path()).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["sidebar_collapsed"], false);
        assert_eq!(saved["sidebar_width"], 300.0);
        let app2 = App::new();
        assert!(!app2.sidebar_collapsed);
        assert_eq!(app2.sidebar_width, 300.0);
    }

    #[test]
    fn sidebar_width_clamp_and_drag_bounds() {
        // 拖宽钳制：180–360；非有限值回退默认 232。
        assert_eq!(clamp_sidebar_width(100.0), SIDEBAR_MIN_W);
        assert_eq!(clamp_sidebar_width(500.0), SIDEBAR_MAX_W);
        assert_eq!(clamp_sidebar_width(260.0), 260.0);
        assert_eq!(clamp_sidebar_width(f32::NAN), TOOL_SIDEBAR_W);
        // 拖动消息：没按下时 Move 不改宽；按下后按光标 x 钳制改宽。
        // App::new 读设置，拿 HOME 锁 + 全新临时 HOME 隔离。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-sidebar-drag-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        let _ = app.update(Message::SidebarDragMove(MAIN_SIDEBAR_W + 300.0));
        assert_eq!(app.sidebar_width, TOOL_SIDEBAR_W);
        let _ = app.update(Message::SidebarDragStart);
        let _ = app.update(Message::SidebarDragMove(MAIN_SIDEBAR_W + 9999.0));
        assert_eq!(app.sidebar_width, SIDEBAR_MAX_W);
        let _ = app.update(Message::GlobalMouseRelease);
        assert!(!app.sidebar_dragging);
        assert_eq!(app.store.auth.sidebar_width, SIDEBAR_MAX_W);
    }

    #[test]
    fn tg_title_width_follows_sidebar_and_truncates() {
        // TG 标题可用宽随侧栏有效宽变化：折叠时更宽；截断加省略号。
        let _home_guard = crate::yt::lock_test_home();
        let mut app = App::new();
        app.term.window_size = Size::new(1280.0, 800.0);
        let expanded = app.tg_title_text_width();
        app.sidebar_collapsed = true;
        let collapsed = app.tg_title_text_width();
        assert!(collapsed > expanded);
        assert_eq!(truncate_chars("短名", 28), "短名");
        assert_eq!(truncate_chars("一二三四五六七八九十", 5), "一二三四…");
    }

    #[test]
    fn new_host_dialog_connect_uses_name_as_tab_and_saves_it() {
        // 0.5.0 新建主机弹窗：填名字 + 主机 + 用户名，点“连接”后
        // 会话标签用名字，hosts.json 里按 host+port+user 去重存下名字。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-new-host-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.term_ensure_hosts();
        assert!(app.term.hosts.is_empty());
        // 打开弹窗：表单是默认值（端口 22），再填名字/主机/用户名。
        let _ = app.update(Message::TermNewHost);
        assert!(app.term.show_new_host);
        assert_eq!(app.term.ssh_form.port, "22");
        app.term.ssh_form.name = "测试机".to_string();
        app.term.ssh_form.host = "127.0.0.1".to_string();
        app.term.ssh_form.port = "1".to_string();
        app.term.ssh_form.user = "root".to_string();
        let _ = app.update(Message::TermSshConnect);
        assert!(!app.term.show_new_host, "连接后弹窗应关掉");
        assert_eq!(app.term.sessions.len(), 1);
        let id = app.term.sessions.active_id.unwrap();
        assert_eq!(app.term.sessions.get(id).unwrap().name, "测试机");
        assert_eq!(app.term.hosts.len(), 1);
        assert_eq!(app.term.hosts[0].name, "测试机");
        let text = std::fs::read_to_string(term_hosts_path()).unwrap();
        let saved: Vec<SavedHost> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "测试机");
        // 再连一次同一台：去重，只有一条，不重复存。
        let _ = app.update(Message::TermSshConnect);
        assert_eq!(app.term.hosts.len(), 1);
        let text = std::fs::read_to_string(term_hosts_path()).unwrap();
        let saved: Vec<SavedHost> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved.len(), 1);
        // 取消关弹窗：点遮罩/取消后 show_new_host 为 false。
        let _ = app.update(Message::TermNewHost);
        assert!(app.term.show_new_host);
        let _ = app.update(Message::TermNewHostCancel);
        assert!(!app.term.show_new_host);
        // 收尾：关掉两路会话（连 127.0.0.1:1 失败的会话也在列表里）。
        for sid in app
            .term
            .sessions
            .sessions
            .iter()
            .map(|s| s.id)
            .collect::<Vec<u64>>()
        {
            let _ = app.update(Message::TermSessionClose(sid));
        }
        assert!(app.term.sessions.is_empty());
    }

    #[test]
    fn sftp_panel_toggle_shrinks_canvas_and_drag_persists() {
        // 0.10.3：文件传输面板在终端页下半部开关；没连 SSH 时展开
        // 也打不开 SFTP（不报错，门提示保留）。展开后画布高扣掉
        // 面板高 + 分隔条，收起恢复；拖分隔条改高并落盘。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-sftp-panel-toggle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.page = Page::Terminal;
        app.term.window_size = Size::new(1280.0, 900.0);
        let closed_h = app.term_area_size().height;
        assert!(!app.term.sftp_panel_open);
        let _ = app.update(Message::TermSftpToggle);
        assert!(app.term.sftp_panel_open);
        assert!(!app.term.sftp.opening);
        assert!(app.term.sftp.session.is_none());
        let open_h = app.term_area_size().height;
        assert_eq!(
            closed_h - open_h,
            app.effective_sftp_panel_h() + SFTP_PANEL_HANDLE_H
        );
        // 拖分隔条：没按下 Move 不改高；按下后按光标 y 改高并钳制。
        let h0 = app.sftp_panel_h;
        let _ = app.update(Message::SftpPanelDragMove(100.0));
        assert_eq!(app.sftp_panel_h, h0);
        let _ = app.update(Message::SftpPanelDragStart);
        let _ = app.update(Message::SftpPanelDragMove(-9999.0));
        assert_eq!(app.sftp_panel_h, SFTP_PANEL_MAX_H);
        // 窗口高钳制：存的高再大，实际渲染高也要给画布留最小高。
        assert!(app.effective_sftp_panel_h() < SFTP_PANEL_MAX_H);
        let _ = app.update(Message::SftpPanelDragMove(99999.0));
        assert_eq!(app.sftp_panel_h, SFTP_PANEL_MIN_H);
        let _ = app.update(Message::SftpPanelDragEnd);
        assert!(!app.sftp_panel_dragging);
        assert_eq!(app.store.auth.sftp_panel_height, SFTP_PANEL_MIN_H);
        let _ = app.update(Message::Tick);
        let text = std::fs::read_to_string(crate::yt::settings_path()).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["sftp_panel_height"], SFTP_PANEL_MIN_H);
        let app2 = App::new();
        assert_eq!(app2.sftp_panel_h, SFTP_PANEL_MIN_H);
        // 收起：画布高恢复，焦点回画布。
        app.term.focused = false;
        let _ = app.update(Message::TermSftpToggle);
        assert!(!app.term.sftp_panel_open);
        assert!(app.term.focused);
        assert_eq!(app.term_area_size().height, closed_h);
        // 高度钳制纯函数：非有限值回退默认。
        assert_eq!(clamp_sftp_panel_height(f32::NAN), SFTP_PANEL_DEFAULT_H);
        assert_eq!(clamp_sftp_panel_height(300.0), 300.0);
    }

    #[test]
    fn tick_replaces_stale_sniff_starting_line_once_connected() {
        // 0.4.0：嗅探服务已连上后，最后一条日志若还是“正在启动嗅探服务…”
        // 就是过时的，状态行回“就绪”，不再顶着它；没连上时（真在启动）
        // 还是正常显示那句。临时 HOME 保证默认设置（嗅探不自启）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-stale-sniff-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.store.log("正在启动嗅探服务（127.0.0.1:8472）…".to_string());
        // 还没连上：照常显示。显式把 serve_ok 置 false——TaskStore::new()
        // 起的后台轮询线程会在 8472 有服务时把它翻成 true（用户 Mac 上
        // 正好有 serve 在跑），不显式置 false，这个断言就看机器脸色。
        *app.store.serve_ok.lock().unwrap() = false;
        let _ = app.update(Message::Tick);
        assert_eq!(
            app.status_line,
            "正在启动嗅探服务（127.0.0.1:8472）…"
        );
        // 连上了：同一句变过时，状态行回“就绪”。
        *app.store.serve_ok.lock().unwrap() = true;
        let _ = app.update(Message::Tick);
        assert_eq!(app.status_line, "就绪");
    }

    #[test]
    fn sftp_panel_needs_connected_ssh_and_local_pane_navigates() {
        // SFTP 面板：没连 SSH 时打不开（也不报错）；本地栏不依赖
        // 服务器，进目录 / 回上级直接走 std::fs。
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-sftp-panel-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join("a.txt"), b"hi").unwrap();
        // 注意：不改 HOME（并行跑的其他测试会改 HOME）；本地栏的目录
        // 直接指到 tmp 上，照样覆盖进目录 / 回上级的逻辑。
        let mut app = App::new();
        app.term.sftp.local_dir = tmp.clone();
        assert!(app.active_ssh_connection().is_none());
        app.sftp_maybe_open();
        assert!(!app.term.sftp.opening);
        assert!(app.term.sftp.session.is_none());

        // 切到 SFTP 视图：当前没有 SSH 会话，同样打不开。
        let _ = app.update(Message::TermSftpToggle);
        assert!(!app.term.sftp.opening);
        assert!(app.term.sftp.session.is_none());

        // 本地栏：HOME 就是 tmp，刷新后看到 a.txt 和 sub。
        app.sftp_refresh_local();
        assert!(app.term.sftp.local_error.is_none());
        assert_eq!(app.term.sftp.local_entries.len(), 2);
        let sub_idx = app
            .term
            .sftp
            .local_entries
            .iter()
            .position(|e| e.name == "sub")
            .unwrap();
        assert!(app.term.sftp.local_entries[sub_idx].is_dir);

        // 选中 sub 再 [进入]：目录变了；[上级]：回来了。
        let _ = app.update(Message::SftpLocalSelect(sub_idx));
        let _ = app.update(Message::SftpLocalEnter);
        assert_eq!(app.term.sftp.local_dir, tmp.join("sub"));
        assert!(app.term.sftp.local_entries.is_empty());
        let _ = app.update(Message::SftpLocalUp);
        assert_eq!(app.term.sftp.local_dir, tmp);
        assert_eq!(app.term.sftp.local_entries.len(), 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn split_create_urls_one_per_line_skips_blanks() {
        assert_eq!(
            split_create_urls(
                "http://127.0.0.1:8899/test20c.bin\nhttp://127.0.0.1:8899/test20d.bin"
            ),
            vec![
                "http://127.0.0.1:8899/test20c.bin".to_string(),
                "http://127.0.0.1:8899/test20d.bin".to_string(),
            ]
        );
        // 空行跳过、首尾空白去掉、只有一行的不拆
        assert_eq!(
            split_create_urls("\n  https://example.com/a.mp4  \n\n"),
            vec!["https://example.com/a.mp4".to_string()]
        );
        assert!(split_create_urls("  \n \n").is_empty());
    }

    #[test]
    fn tooltip_style_is_white_on_black_in_both_themes() {
        // 0.8.1：全程序统一白底黑字悬浮提示（Warp 风格），浅色深色主题都一样——
        // tooltip_style 根本不看 theme 参数，两个主题下断言同一套值。
        // 白 #FFFFFF、黑 #000000、1px 浅灰边框、6px 圆角。
        for theme in [Theme::Light, Theme::Dark] {
            let style = tooltip_style(&theme);
            assert_eq!(
                style.background,
                Some(iced::Background::Color(iced::Color::WHITE))
            );
            assert_eq!(style.text_color, Some(iced::Color::BLACK));
            assert_eq!(style.border.width, 1.0);
            assert_eq!(style.border.color, iced::Color::from_rgb(0.82, 0.82, 0.82));
            assert_eq!(style.border.radius, 6.0.into());
        }
    }


    #[test]
    fn term_input_decision_matrix() {
        // 0.9.5 捕获时刻判定：覆盖层 > 页面 > 焦点。0.10.3 文件
        // 面板开着不挡输入（画布在上半部，点面板画布自动失焦）。
        use TermInputDecision::*;
        assert_eq!(term_input_decision(true, false, true), Forward);
        assert_eq!(term_input_decision(true, true, true), Overlay);
        assert_eq!(term_input_decision(true, true, false), Overlay);
        assert_eq!(term_input_decision(false, false, true), NotTerminal);
        assert_eq!(term_input_decision(true, false, false), NotFocused);
    }

    #[test]
    fn term_canvas_key_forwards_at_capture_decision() {
        // 画布捕获的键在 update 时直接转发：哪怕处理时刻面板已打开
        // （排队期间状态变化），也不按处理时刻守卫吞掉。焦点消息
        // 同步显式焦点状态。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-canvas-key-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        let (_event_tx, events) = std::sync::mpsc::channel();
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        let (control_tx, _control_rx) = std::sync::mpsc::channel();
        app.term.sessions.add_ssh(
            "test".to_string(),
            TermState::new(80, 24),
            crate::term::session::SessionHandle::new(
                events,
                input_tx,
                control_tx,
                std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ),
        );
        app.page = Page::Terminal;
        app.palette_open = true; // 处理时刻覆盖层已开
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Key {
            key: keyboard::Key::Character("a".into()),
            modifiers: keyboard::Modifiers::empty(),
            text: Some("a".to_string()),
        }));
        assert_eq!(input_rx.try_recv().unwrap(), b"a".to_vec());
        // IME Commit 经画布转发整串。
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Commit(
            "中文".to_string(),
        )));
        assert_eq!(input_rx.try_recv().unwrap(), "中文".as_bytes().to_vec());
        // 焦点消息更新显式焦点。
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Focus(false)));
        assert!(!app.term.focused);
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Focus(true)));
        assert!(app.term.focused);
    }
}
