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
//! 下载队列全是真的）；浏览器扩展设置在设置·下载·浏览器扩展。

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
    FsOp, RemoteStat, TransferSummary, join_remote_path, list_local_dir, remote_parent,
};
use crate::term::ssh::{
    SshAuth, SshConnect, SshConnection, SshPrompt, SshRemainder, self as term_ssh,
};
use crate::term::state::TermState;
use crate::term::theme::{
    all_themes, keyword_matches, keyword_regex_valid, palette_for, parse_hex_color, themes_by_dark,
};
use crate::term::view::{
    MouseButton, MouseKind, TermCanvasEvent, TermCanvasOpts, key_to_bytes, mouse_report_bytes, paste_bytes,
    term_canvas, wheel_report_bytes,
};
use crate::notes::{self, NoteMeta};
use crate::note_canvas;
use crate::keychain::{self, Credential, ExpectWatcher, KeyAlgorithm, Vault};
use crate::remote_edit;
use crate::term_panel::{self, FindMatch, MenuEvent, MenuState, PanelEntry, PanelSort, Snippet};
use crate::yt;
use iced::keyboard;
use serde::{Deserialize, Serialize};
use crate::term::ssh::{ConnectionPromptReply, ConnectionSecret};
use iced::time::{self, milliseconds};
use iced::widget::{
    button, center, checkbox, column, container, mouse_area, opaque, pick_list, progress_bar,
    row, scrollable, space, stack, text, text_editor, text_input, toggler, tooltip,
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

/// 0.16.4 关键字规则行距（行高约 34 + 列间距 8）：拖拽位移
/// 除以它取整得目标位。行内控件高度由 INPUT_PADDING 定死，
/// 改行高时同步这里。
const KEYWORD_ROW_PITCH: f32 = 42.0;

/// 拖拽目标位：起始位 + 位移折算行数，四舍五入、钳到表内。
fn keyword_drag_target(from: usize, dy: f32, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    let steps = (dy / KEYWORD_ROW_PITCH).round() as i32;
    (from as i32 + steps).clamp(0, total as i32 - 1) as usize
}

/// 把 from 位规则挪到 to 位（其余顺移），拖拽落点提交用。
fn keyword_reorder<T>(rules: &mut Vec<T>, from: usize, to: usize) {
    if from >= rules.len() || to >= rules.len() || from == to {
        return;
    }
    let rule = rules.remove(from);
    rules.insert(to, rule);
}

/// 0.16.4 关键字规则手抓拖拽进行中状态。start_y 为按下时光标
/// y（手柄 hover 时记录；没记录到则首个移动事件补），target 为
/// 当前插入位，松手才真正改顺序，Esc 直接丢弃本状态即取消。
#[derive(Debug, Clone, Copy)]
struct KeywordDrag {
    from: usize,
    start_y: Option<f32>,
    target: usize,
}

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
/// 终端页左侧主机边栏的默认宽度（0.9.2 起与工具侧栏统一：同一个
/// sidebar_width / sidebar_collapsed 状态，见 `effective_sidebar_width`）。
/// `term_host_sidebar` 的宽度和 `term_area_size` 里算画布尺寸用的
/// 必须是同一个数，否则格子数和画布实际像素对不上、终端文字会被
/// 右边界切掉（0.3.0 的 bug）。收起时宽度按 0 算。
/// 窗口级标题栏的固定高度（0.8.0：36px 全宽一行，横跨 dock + 内容区；
/// 终端页的会话标签栏搬进这里；`term_area_size` 高度公式用它扣顶）。
const TITLE_BAR_H: f32 = 42.0;
/// 1.0.46：顶排所有图标键/标签/文字键统一高度（用户标注调一致）。
const TITLE_BAR_ITEM_H: f32 = 28.0;
/// 撰写窗格高 / 查找条高（0.14.0，渲染与 term_area_size 共用）。
const COMPOSE_PANE_H: f32 = 132.0;
/// 片段区展开时撰写窗格多出的高度（片段名输入行 + 片段列表 +
/// 间距）。1.0.8 前窗格定高 132，展开后输入框被压扁、文字裁切
/// （用户 Windows 截图）；渲染与 term_area_size 共用 compose_pane_h。
const COMPOSE_SNIPPETS_H: f32 = 80.0;
const FIND_BAR_H: f32 = 34.0;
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
/// 1.0.11 全程序页面外边距统一（用户标注终端页与其它菜单页
/// 大小不一致）：终端/笔记/钥匙串/下载/Telegram 五页
/// 外层统一 12px，由 main() 一处包裹，各页不再自带外边距；
/// 设置弹窗内边距同数。终端画布尺寸公式扣 2×此值。
const PAGE_PADDING: f32 = 12.0;
/// 1.0.17 设置页滚动条槽（用户标注：卡片太宽，右框线被滚动条
/// 覆盖断线）：设置右侧卡片区与左导航的滚动内容右侧统一留
/// 16px（滚动条宽约 10 + 间隙），卡片右框线完整露在滚动条
/// 左边，不再被压住。原右侧只留 8px、导航留 10px，都不够。
const SETTINGS_SCROLL_GUTTER: f32 = 16.0;
/// 行内间距（四页本来就都是 8，扩展页 serve 行的 12 改过来）。
const ROW_SPACING: f32 = 8.0;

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

/// 1.0.49 链接类型自动识别（去掉「视频页面/直接下载」勾选）：
/// 已知视频页面 -> (yt_page=true, direct=false) 走 yt-dlp；
/// 带可下载文件后缀 -> (false, true) 直接下载跳过探测；
/// 其余 http(s) -> (false, false) 先探测再下。
fn auto_link_kind(url: &str) -> (bool, bool) {
    let low = url.trim().to_ascii_lowercase();
    const VIDEO_HOSTS: [&str; 8] = [
        "vimeo.com/", "dailymotion.com/video", "twitch.tv/videos",
        "nicovideo.jp/watch", "youku.com/v_show", "iqiyi.com/v_",
        "v.qq.com/x/", "mgtv.com/b/",
    ];
    if crate::serve::is_video_page(url) || VIDEO_HOSTS.iter().any(|h| low.contains(h)) {
        return (true, false);
    }
    if looks_like_download_url(url) {
        return (false, true);
    }
    (false, false)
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
///（与侧栏 Cmd+B 同一套规矩）。返回命中的 Code（只认 K/N/V/T/S/1-5；
/// T 是 0.9.7 新建本地终端，画布侧 is_app_shortcut_key 同步放行不双发）。
fn shell_shortcut_code(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> Option<keyboard::key::Code> {
    use keyboard::key::{Code, Physical};
    if let Physical::Code(c) = physical_key {
        return match c {
            Code::KeyK | Code::KeyN | Code::KeyV | Code::KeyT | Code::KeyS
            | Code::Digit1 | Code::Digit2 | Code::Digit3 | Code::Digit4 | Code::Digit5 => Some(c),
            _ => None,
        };
    }
    match key.as_ref() {
        keyboard::Key::Character("k") | keyboard::Key::Character("K") => Some(Code::KeyK),
        keyboard::Key::Character("n") | keyboard::Key::Character("N") => Some(Code::KeyN),
        keyboard::Key::Character("v") | keyboard::Key::Character("V") => Some(Code::KeyV),
        keyboard::Key::Character("t") | keyboard::Key::Character("T") => Some(Code::KeyT),
        keyboard::Key::Character("s") | keyboard::Key::Character("S") => Some(Code::KeyS),
        keyboard::Key::Character("1") => Some(Code::Digit1),
        keyboard::Key::Character("2") => Some(Code::Digit2),
        keyboard::Key::Character("3") => Some(Code::Digit3),
        keyboard::Key::Character("4") => Some(Code::Digit4),
        keyboard::Key::Character("5") => Some(Code::Digit5),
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
/// 0.16.10 三档拉开差距（任务行 pad 2/8/16、间距 1/5/10），切档肉眼可见；
/// 作用于任务表、侧栏、TG 列表，设置里点选立刻生效并落盘。
#[derive(Debug, Clone, Copy, PartialEq)]
struct DensityMetrics {
    row_pad_y: f32,
    list_spacing: f32,
    item_pad_y: f32,
}

fn density_metrics(d: Density) -> DensityMetrics {
    match d {
        Density::Compact => DensityMetrics {
            row_pad_y: 2.0,
            list_spacing: 1.0,
            item_pad_y: 2.0,
        },
        Density::Standard => DensityMetrics {
            row_pad_y: 8.0,
            list_spacing: 5.0,
            item_pad_y: 6.0,
        },
        Density::Comfortable => DensityMetrics {
            row_pad_y: 16.0,
            list_spacing: 10.0,
            item_pad_y: 11.0,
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

/// 主修饰键的显示名：macOS 是 ⌘，其它平台是 ^（Ctrl 用 ^ 表示，不用文字）。
fn cmd_key_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "^"
    }
}

/// 快捷键速查表（? 弹窗的唯一数据源）：(按键, 说明)。按键里的 `{cmd}`
/// 渲染时换成平台主修饰键名。逐项与代码里真实存在的键对齐：
/// ⌘1-4 按 rail 顺序切工具（终端/笔记/钥匙串/下载，1.0.53 去活动）、
/// ⌘5 文件传输面板开关，⌘K/⌘N/⌘V/⌘T/⌘S
/// 走 shell_shortcut_code，⌘B 走
/// is_sidebar_toggle_shortcut，Esc 关面板/速查，? 开速查。
const SHORTCUT_ROWS: &[(&str, &str)] = &[
    ("{cmd}1", "去终端"),
    ("{cmd}2", "去笔记"),
    ("{cmd}3", "去钥匙串"),
    ("{cmd}4", "去下载"),
    ("{cmd}5", "文件传输面板开关（终端页下半部）"),
    ("{cmd}S", "保存笔记（笔记页）"),
    ("{cmd}K", "命令面板（动词 dl / ssh / sftp / tg）"),
    ("{cmd}N", "新建下载"),
    ("{cmd}T", "新建本地终端"),
    ("{cmd}V", "粘贴链接直接建任务（TG 链接入 TG 队列）"),
    ("{cmd}B", "折叠/展开侧栏"),
    ("{cmd}F", "终端查找（回滚）"),
    ("⇧{cmd}E", "撰写窗格开关（终端页）"),
    ("⇧{cmd}K", "清屏（终端页）"),
    ("Esc", "关闭命令面板 / 本速查 / 右键菜单"),
    ("?", "本速查"),
];

/// 速查表一行按键的最终文案（把 {cmd} 换成平台修饰键名）。
fn shortcut_key_label(template: &str) -> String {
    template.replace("{cmd}", cmd_key_label())
}

/// 折叠按钮的 tooltip：按当前状态换文案；快捷键名按平台写
///（macOS 是 ⌘B，其它平台是 ^B）。
fn sidebar_toggle_tooltip(collapsed: bool) -> String {
    let key = format!("{}B", cmd_key_label());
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
        shadow: iced::Shadow::default(),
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
    // 1.0.48 界面字体：启动时按设置解析（空 = 苹方/雅黑/Noto 自动栈），
    // 定为应用默认字体，全站未显式设字体的控件都用它；改完重启生效。
    let ui_font = note_canvas::resolved_fonts(&yt::load_settings().ui_font, "")
        .0
        .map(|name| font_named(&name))
        .unwrap_or_default();
    iced::application(App::new, App::update, App::view)
        .title("HapCD")
        // 0.10.5：默认字号 16 → 13，未显式设字号的输入框/下拉/按钮/勾选
        // 标签与正文（12–13）同档，不再框大字大（见 INPUT_TEXT_SIZE）。
        .settings(iced::Settings {
            default_font: ui_font,
            default_text_size: INPUT_TEXT_SIZE.into(),
            // 0.10.6：内嵌 Symbols Nerd Font（子集，OFL，见
            // assets/fonts/LICENSE-NerdFonts.txt），终端 PUA 图标
            // 字形靠它，不再依赖用户装没装 Nerd Font（tofu 根因）。
            fonts: vec![std::borrow::Cow::Borrowed(include_bytes!(
                "../assets/fonts/SymbolsNerdFontMono-Regular.ttf"
            ) as &[u8])],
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
    Terminal,
    /// 0.11.0：笔记（本地 Markdown，设计参考 Navop Notes 页）。
    Notes,
    /// 0.13.0：钥匙串（加密凭据库，设计参考 Navop 钥匙串页）。
    Keychain,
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
    AppearanceFonts,
    DownloadGeneral,
    DownloadNotify,
    DownloadPlugins,
    DownloadAdvanced,
    TermAppearance,
    TermScrollback,
    TermCopyPaste,
    TermInputAssist,
    TermDanger,
    TermUiKeys,
    TermNotify,
    TermLocal,
    Sftp,
    SftpEditor,
    KeywordGeneral,
    KeywordRules,
    KeywordPreview,
    NotesGeneral,
}

/// 左导航分组：(分组名, 图标, 子项)。分组标题可折叠，子项选中高亮。
const SETTINGS_GROUPS: &[(&str, Icon, &[(SettingsPage, &str)])] = &[
    (
        "外观",
        Icon::Sun,
        &[
            (SettingsPage::AppearanceGeneral, "常规"),
            (SettingsPage::AppearanceTheme, "主题"),
            (SettingsPage::AppearanceFonts, "字体"),
        ],
    ),
    (
        "下载",
        Icon::Download,
        &[
            (SettingsPage::DownloadGeneral, "通用"),
            (SettingsPage::DownloadNotify, "通知"),
            (SettingsPage::DownloadPlugins, "浏览器扩展"),
            (SettingsPage::DownloadAdvanced, "高级"),
        ],
    ),
    (
        "终端",
        Icon::Terminal,
        &[
            (SettingsPage::TermAppearance, "外观"),
            (SettingsPage::TermScrollback, "回滚与日志"),
            (SettingsPage::TermCopyPaste, "复制与粘贴"),
            (SettingsPage::TermInputAssist, "输入辅助"),
            (SettingsPage::TermDanger, "危险操作确认"),
            (SettingsPage::TermUiKeys, "界面与按键"),
            (SettingsPage::TermNotify, "系统通知"),
            (SettingsPage::TermLocal, "本地终端"),
        ],
    ),
    (
        "SFTP",
        Icon::FileTransfer,
        &[
            (SettingsPage::Sftp, "文件传输"),
            (SettingsPage::SftpEditor, "远程文件编辑器"),
        ],
    ),
    ("笔记", Icon::Note, &[(SettingsPage::NotesGeneral, "笔记")]),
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
        v.clamp(8.0, 32.0)
    } else {
        // 0.12.0 默认字号 15（Navop 同款默认）。
        15.0
    }
}

/// 设置页文字缩放：ui_font_size 以 14 为 1.0 倍基准（默认 15），钳在 12–18。
/// 目前只缩放设置页自身（全界面缩放未接，卡片里已注明）。
fn settings_font_scale(ui_font_size: f32) -> f32 {
    let v = if ui_font_size.is_finite() && ui_font_size > 0.0 {
        ui_font_size.clamp(12.0, 18.0)
    } else {
        15.0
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
    /// 设置页笔记目录（选文件夹）。
    SettingsNotesDir,
}

/// 创建任务弹窗的表单状态（链接框是多行 text_editor，一行一个链接，照 egui 版）
struct CreateForm {
    urls: text_editor::Content,
    rename: String,
    threads: String,
    limit: String,
    dir: String,
}

impl CreateForm {
    fn fresh(auth: &yt::AppSettings) -> Self {
        Self {
            urls: text_editor::Content::new(),
            rename: String::new(),
            threads: auth.threads.to_string(),
            limit: String::new(),
            dir: auth.out_dir.clone(),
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
    video_sort_desc: bool, // 排序方向：true = 降序（chevron 向下），false = 升序（向上）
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
    /// 0.13.0：引用的钥匙串凭据 id（空=手动填写；只存 id 不存秘密）。
    #[serde(default)]
    credential_id: String,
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
    credential_id: String, // 0.13.0：选的钥匙串凭据 id，空=手动填写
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
            credential_id: String::new(),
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
    EditorOpened {
        remote_path: String,
        name: String,
        result: Result<(String, RemoteStat), String>,
    },
    EditorSaved(Result<RemoteStat, String>),
    EditorRemoteChanged,
    ExternalReady {
        remote_path: String,
        name: String,
        result: Result<(PathBuf, RemoteStat), String>,
    },
    ExternalUploaded {
        remote_path: String,
        result: Result<RemoteStat, String>,
    },
    ExternalRemoteChanged {
        remote_path: String,
        temp_path: PathBuf,
    },
    ImageReady(Result<PathBuf, String>),
    CopyToDone(Result<String, String>),
    /// 文件面板远程列目录（0.14.0）：带目录，过期结果丢弃。
    FilesListed {
        dir: String,
        result: Result<Vec<RemoteEntry>, String>,
    },
    /// 文件面板远程操作（建/改名/删）完成。
    FilesOpDone(Result<String, String>),
}

/// 内置远程编辑器状态（0.11.2）。
struct RemoteEditorUi {
    remote_path: String,
    name: String,
    content: text_editor::Content,
    dirty: bool,
    orig: RemoteStat,
    saving: bool,
    status: String,
    confirm_overwrite: bool,
}

/// 外部编辑器监听项：临时文件被保存（mtime/大小变化）后自动上传。
struct ExternalEditWatch {
    remote_path: String,
    temp_path: PathBuf,
    orig: RemoteStat,
    last_mtime: Option<std::time::SystemTime>,
    last_size: u64,
    uploading: bool,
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
    editor: Option<RemoteEditorUi>,
    editor_loading: bool,
    external_watches: Vec<ExternalEditWatch>,
    external_confirm: Option<(String, PathBuf)>, // (remote, temp) 等确认覆盖
    copy_to_open: bool,
    copy_busy: bool,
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
            editor: None,
            editor_loading: false,
            external_watches: Vec::new(),
            external_confirm: None,
            copy_to_open: false,
            copy_busy: false,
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


/// 终端查找（0.14.0）：查找条开着时 Some。命中在打开/输入时
/// 按当前回滚快照算，next/prev 滚动并用选区高亮当前处。
struct FindUi {
    query: String,
    matches: Vec<FindMatch>,
    current: Option<usize>,
}

/// 撰写窗格（0.14.0，学 ShellRS）：底部多行输入，回车发送、
/// ⇧Enter 换行、↑↓ 翻历史（~/.hapcd/compose_history）、
/// 片段（~/.hapcd/compose_snippets.json）点选插入。
struct ComposeUi {
    open: bool,
    content: text_editor::Content,
    history: Vec<String>,
    history_loaded: bool,
    hist_pos: Option<usize>,
    hist_draft: String,
    snippets: Vec<Snippet>,
    snippets_loaded: bool,
    snippets_open: bool,
    snippet_name: String,
    status: String,
    focused: bool,
}

impl Default for ComposeUi {
    fn default() -> Self {
        Self {
            open: false,
            content: text_editor::Content::new(),
            history: Vec::new(),
            history_loaded: false,
            hist_pos: None,
            hist_draft: String::new(),
            snippets: Vec::new(),
            snippets_loaded: false,
            snippets_open: false,
            snippet_name: String::new(),
            status: String::new(),
            focused: false,
        }
    }
}

/// 右侧文件面板（0.14.0，学 ShellRS）：本地会话浏览本地文件
/// 系统，SSH 会话走 SFTP 远程。目录跟随开时跟终端 cwd
/// （OSC 7）。本地/远程各记目录与前进后退栈，切会话不丢。
struct FilesUi {
    local_dir: PathBuf,
    local_back: Vec<PathBuf>,
    local_fwd: Vec<PathBuf>,
    remote_dir: String,
    remote_back: Vec<String>,
    remote_fwd: Vec<String>,
    /// 当前显示行（已过滤隐藏+排序，含 .. 由渲染层加）。
    entries: Vec<PanelEntry>,
    hidden_count: usize,
    total_count: usize,
    selected: Option<usize>,
    error: Option<String>,
    loading: bool,
    sort: PanelSort,
    descending: bool,
    /// 行右键小菜单开在哪一行（重命名/删除/复制路径/在文件
    /// 管理器显示）。
    ctx_row: Option<usize>,
    /// 右键菜单弹窗位置（窗口坐标，右键那一刻的光标处）。
    ctx_pos: Option<(f32, f32)>,
    /// 最近光标位置（窗口坐标，文件面板开着时订阅更新）。
    cursor: (f32, f32),
    /// 新建输入：Some(true)=文件夹 Some(false)=文件。
    new_kind: Option<bool>,
    new_name: String,
    rename_of: Option<String>,
    rename_text: String,
    delete_of: Option<(String, bool)>,
    notice: String,
    dragging: bool,
    /// 面板当前绑的会话（切会话时重绑/刷新）。
    for_session: Option<u64>,
}

impl Default for FilesUi {
    fn default() -> Self {
        Self {
            local_dir: sftp_default_local_dir(),
            local_back: Vec::new(),
            local_fwd: Vec::new(),
            remote_dir: String::new(),
            remote_back: Vec::new(),
            remote_fwd: Vec::new(),
            entries: Vec::new(),
            hidden_count: 0,
            total_count: 0,
            selected: None,
            error: None,
            loading: false,
            sort: PanelSort::Name,
            descending: false,
            ctx_row: None,
            ctx_pos: None,
            cursor: (0.0, 0.0),
            new_kind: None,
            new_name: String::new(),
            rename_of: None,
            rename_text: String::new(),
            delete_of: None,
            notice: String::new(),
            dragging: false,
            for_session: None,
        }
    }
}

/// 一路正在录制的会话（asciinema cast，0.14.0）。
struct Recording {
    file: std::fs::File,
    path: PathBuf,
    started: Instant,
}

struct TermUi {
    sessions: TermSessions,
    ssh_extras: HashMap<u64, SshExtra>,
    ssh_retry: HashMap<u64, SavedHost>, // 0.16.4 每路 SSH 的连接参数（失败后重试用，不含秘密）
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
    focus_redraw_frames: u8, // 1.0.47 焦点恢复后剩余强制重绘帧数
    // 0.10.6 鼠标/滚轮/闪烁状态。
    wheel_remainder: f32, // 像素滚轮分数行余数（触控板小幅滑动累积）
    selecting: bool,      // 左键拖选进行中
    mouse_reported: bool, // 本次按下已上报给程序（拖动/释放跟随上报）
    last_input: std::time::Instant, // 光标闪烁相位基准（打字后常亮一拍）
    // ---- 0.12.0 终端设置全菜单 ----
    typed_line: String,         // 当前键入行（建议/高危/历史）
    history: Vec<String>,       // 命令历史（建议来源，落盘 ~/.hapcd/term-history）
    history_loaded: bool,
    history_seed_len: usize,    // 前 N 条是 shell 历史播种，不回写 term-history
    confirm: Option<TermConfirm>,
    context_menu: Option<(f32, f32)>, // 右键菜单位置
    session_encoding: HashMap<u64, String>,
    session_cwd: HashMap<u64, String>,
    log_files: HashMap<u64, std::fs::File>,
    expect_watchers: HashMap<u64, ExpectWatcher>, // 0.13.0 自动登录观察器（按会话）
    // ---- 0.14.0 ShellRS 式终端 UX ----
    find: Option<FindUi>,
    compose: ComposeUi,
    files: FilesUi,
    recordings: HashMap<u64, Recording>,
    // 0.15.0 关键字通知：编译缓存（规则指纹 -> 通知规则）+ 限频表
    keyword_notify_cache: (u64, Vec<(usize, regex::Regex, String)>),
    keyword_notify_last: HashMap<(u64, usize), std::time::Instant>,
    // ---- 0.16.0 历史命令面板 ----
    cmd_hist: Vec<term_panel::CmdEntry>,
    cmd_hist_loaded: bool,
    cmd_hist_open: bool,
    cmd_hist_query: String,
    cmd_hist_clear_confirm: bool,
}

/// 终端确认弹窗（多行粘贴 / 高危命令）。
enum TermConfirm {
    MultilinePaste(String),
    Dangerous(String, String), // 命令行, 原因
    Compose(String, String),   // 撰写窗格待发送文本, 原因（0.14.0）
}

impl Default for TermUi {
    fn default() -> Self {
        Self {
            sessions: TermSessions::new(),
            ssh_extras: HashMap::new(),
            ssh_retry: HashMap::new(),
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
            focus_redraw_frames: 0,
            wheel_remainder: 0.0,
            selecting: false,
            mouse_reported: false,
            last_input: std::time::Instant::now(),
            typed_line: String::new(),
            history: Vec::new(),
            history_loaded: false,
            history_seed_len: 0,
            confirm: None,
            context_menu: None,
            session_encoding: HashMap::new(),
            session_cwd: HashMap::new(),
            log_files: HashMap::new(),
            expect_watchers: HashMap::new(),
            find: None,
            compose: ComposeUi::default(),
            files: FilesUi::default(),
            recordings: HashMap::new(),
            keyword_notify_cache: (0, Vec::new()),
            keyword_notify_last: HashMap::new(),
            cmd_hist: Vec::new(),
            cmd_hist_loaded: false,
            cmd_hist_open: false,
            cmd_hist_query: String::new(),
            cmd_hist_clear_confirm: false,
        }
    }
}



/// 关键字通知限频判定：上次通知距今 >= 10 秒（或从未通知）才弹。
fn keyword_notify_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_secs(10))
}

/// 粗剥 ANSI 转义（CSI/OSC/单字符转义），给关键字通知匹配纯文本用。
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev = '\0';
                    for n in chars.by_ref() {
                        if n == '\u{7}' || (prev == '\u{1b}' && n == '\\') {
                            break;
                        }
                        prev = n;
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// 终端输出按会话编码解码为 UTF-8 字节再喂 VT 解析器。
fn decode_term_output(encoding: &str, bytes: &[u8]) -> Vec<u8> {
    let encoding = crate::term_logic::encoding_label(encoding).unwrap_or("UTF-8");
    if encoding == "UTF-8" {
        return bytes.to_vec();
    }
    match encoding_rs::Encoding::for_label(encoding.as_bytes()) {
        Some(enc) => enc.decode(bytes).0.into_owned().into_bytes(),
        None => bytes.to_vec(),
    }
}

/// 读剪贴板图片为 PNG 字节（平台工具；iced 剪贴板只支持文本）。
/// macOS: osascript 取 PNGf 写临时文件；Linux: wl-paste/xclip；
/// Windows: PowerShell Get-Clipboard -Format Image 存临时文件。
#[allow(unused_variables)]
fn read_clipboard_image() -> Option<Vec<u8>> {
    let tmp = std::env::temp_dir().join(format!(
        "hapcd-clip-{}.png",
        std::process::id()
    ));
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "set f to open for access POSIX file \"{}\" with write permission\nset eof of f to 0\nwrite (the clipboard as «class PNGf») to f\nclose access f",
            tmp.display()
        );
        let ok = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            return None;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("wl-paste")
            .args(["--type", "image/png"])
            .output()
            .ok()
            .filter(|o| o.status.success() && !o.stdout.is_empty())
            .or_else(|| {
                std::process::Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", "image/png", "-o"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success() && !o.stdout.is_empty())
            })?;
        return Some(out.stdout);
    }
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "$img = Get-Clipboard -Format Image; if ($img) {{ $img.Save('{}', [System.Drawing.Imaging.ImageFormat]::Png) }}",
            tmp.display()
        );
        let ok = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            return None;
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        return None;
    }
    #[allow(unreachable_code)]
    {
        let bytes = std::fs::read(&tmp).ok()?;
        let _ = std::fs::remove_file(&tmp);
        if bytes.is_empty() {
            None
        } else {
            Some(bytes)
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
    settings_collapsed: [bool; 6],
    settings_draft: yt::AppSettings, // 设置弹窗里正在改的副本，改动立刻同步到仓储
    max_concurrent_text: String,
    threads_text: String,
    proxy_port_text: String,
    max_retries_text: String,
    pick_target: Option<PickTarget>,
    status_line: String,
    tg: TgUi,
    term: TermUi, // 终端页（Phase 1）：本地终端 + SSH 终端
    notes: NotesUi, // 笔记页（0.11.0）
    keychain: KeychainUi, // 钥匙串页（0.13.0）
    ext_browser: usize, // 设置·下载·浏览器扩展装扩展时选的浏览器：下标对应 EXT_BROWSERS
    ytdlp_test_status: String, // 1.0.13 设置·下载 Cookie 卡测试按钮结果（yt-dlp 版本）
    last_clipboard: String,  // 上次看到的剪贴板内容（变了才处理）
    last_clip_check: Instant, // 上次查剪贴板的时间（1 秒查一次）
    clipboard_pending: bool, // 正在等一次剪贴板读的结果（没回来前不重复发）
    detail_task: Option<usize>, // 当前选中的任务 id（点行选中，描边高亮）
    task_menu: Option<usize>,   // 0.16.8 操作下拉开着的任务 id（学 HapDNS）
    task_menu_pos: Option<(f32, f32)>, // 1.0.57 操作菜单悬浮弹窗位置（窗口坐标，点击处）
    task_cursor: (f32, f32),    // 1.0.57 下载页最近光标位置（窗口坐标，订阅更新）
    batch_mode: bool,        // 批量选择模式（行首出现复选框）
    selected: HashSet<usize>, // 批量选择的任务 id
    // ---- 0.9.2 侧栏伸缩（四工具统一，持久化到设置文件） ----
    sidebar_collapsed: bool, // 工具侧栏折叠（⌘B / 顶栏按钮）
    sidebar_width: f32,      // 工具侧栏宽度（拖动调宽，180–360）
    sidebar_dragging: bool,  // 正在拖侧栏右边缘
    // ---- 0.9.0 新 UI 外壳状态 ----
    palette_open: bool,       // ⌘K 命令面板
    palette_query: String,    // 命令面板输入
    dl_filter: DlFilter,      // 下载侧栏状态筛选
    dl_source: DlSource,      // 下载侧栏来源筛选
    task_speed_hist: HashMap<usize, std::collections::VecDeque<f64>>, // 每任务速度历史（火花线）
    // ---- 0.9.2 UI 补齐状态 ----
    show_shortcuts: bool,    // ? 快捷键速查弹窗
    titlebar_tuned: bool,    // 0.10.2：macOS 标题栏双击缩放已关（首个 Tick 做一次）
    // ---- 0.10.3 文件传输面板（终端页下半部，拖动调高、持久化） ----
    sftp_panel_h: f32,       // 面板高（140–640，渲染时再按窗口高钳制）
    sftp_panel_dragging: bool, // 正在拖面板上边缘分隔条
    keyword_drag: Option<KeywordDrag>, // 0.16.4 关键字规则手抓拖拽中
    keyword_hover: Option<usize>, // 光标正悬在第几行手柄上
    keyword_cursor_y: f32,        // 设置打开期间的最新光标 y
    // 0.10.5 跟随系统：系统明暗缓存（启动读一次，Tick 每秒复查）。
    // 此前 is_dark() 每次调用都 spawn `defaults` 子进程（每帧多次），
    // Windows 更是写死深色、根本不读系统——用户标注「跟随系统好像不能」。
    system_dark: bool,
    last_system_check: Instant,
    /// 1.0.20 后台查 GitHub 最新 Release tag（如 v1.0.21），状态栏版本号变绿+↑。
    latest_release: Arc<std::sync::Mutex<Option<String>>>,
    /// 1.0.45 在线更新状态机（下载先行、校验、确认才装）。
    update_state: crate::update::Shared,
    show_update: bool,
    update_confirm_install: bool,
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

/// 0.9.0 活动轨工具（0.10.3 起三个：文件并入终端页下半部，
/// rail 不再有独立「文件」工具；0.11.0 加笔记为第四个）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Downloads,
    Terminal,
    Notes,
    Keychain,
}

/// 0.11.0 笔记页状态。笔记文件在 ~/.hapcd/notes/*.md，
/// 存储/解析在 crate::notes，这里只管界面状态。
struct NotesUi {
    loaded: bool,
    /// 已加载的笔记目录（设置改了目录，下次进笔记页重读）。
    loaded_dir: std::path::PathBuf, // 第一次进笔记页才播种+读目录（懒加载，照终端页）
    notes: Vec<NoteMeta>,
    selected: Option<String>, // 当前笔记文件名（含 .md）
    content: text_editor::Content,
    saved_text: String, // 上次落盘/读入的全文，dirty 由它与编辑器比对
    last_edit: Option<Instant>, // 最后一次编辑时刻（自动保存防抖）
    search: String,
    rename_target: Option<String>, // 正在重命名的文件名（弹窗开着）
    rename_text: String,
    delete_target: Option<String>, // 待确认删除的文件名（弹窗开着）
    status: String,     // 已保存 / 未保存 / 保存失败：…
    find_open: bool,
    find_text: String,
    replace_text: String,
    undo_stack: Vec<String>,
    redo_stack: Vec<String>,
    insert_open: bool, // 1.0.23 ⊕插入下拉菜单
    color_open: bool, // 1.0.54 A 颜色下拉（字体色/背景色）
    source_mode: bool, // 1.0.30 false=渲染面（WPS 默认）true=源码面
    word_popup: bool,
    guide_open: bool,
    focus_mode: bool,
    theme_idx: usize, // 0 跟随 1 纸白 2 护眼 3 深空
    find_replace_tab: bool,
    // 1.0.31 笔记滚动：外层 scrollable 视口（on_scroll 回报）、
    // 拖选到边缘自动滚动、中键自动滚动。
    scroll_y: f32,
    viewport_h: f32,
    content_h: f32,
    drag_point: Option<iced::Point>,
    drag_edge_dir: i32,
    mouse_y: f32,
    mouse_x: f32,
    // 1.0.33 渲染面拖选翻页：视口在窗口中的 y（on_scroll 回报）、
    // 左键按下位置/是否已拖动、拖选松手后短时抑制段点击切换
    // （scrollable 里 mouse_area on_press 在松手时才触发，拖选跨段
    // 松手会误切编辑段、选区丢失且布局跳变/重影）。
    viewport_y: f32,
    press_y: Option<f32>,
    press_x: Option<f32>,
    // 1.0.34 行几何缓存：(全文, 累计行偏移)，拖选映射二分查找、
    // 渲染窗口化共用；全文变了才重建，不再每次移动全量扫行。
    line_geom: std::cell::RefCell<Option<(String, Vec<f32>)>>,
    press_dragged: bool,
    suppress_rendered_click_until: Option<Instant>,
    // 1.0.33 渲染面跨段选区层：(锚点行, 当前行)。段编辑器只能选
    // 当前段，拖选起点不在编辑段时走选区层：全局按下/移动按渲染
    // 行高映射到行、整行高亮（只加底色不改布局，无抖动/重影），
    // ⌘C 复制选中行原文，边缘自动滚动时选区随之延伸。
    rendered_sel: Option<(usize, usize)>,
    sel_dragging: bool,
    middle_anchor: Option<f32>,
    middle_vel: f32,
    // 1.0.32 渲染面原地编辑：点哪段就在渲染面改哪段（不进源码），
    // 编辑内容实时同步回全文，工具栏作用于这段选区。
    rendered_edit: Option<RenderedEdit>,
    // 1.0.36 自研文本画布：光标/锚点为源码字节偏移，布局缓存
    // 按全文比对失效；画布在窗口中的 bounds 供边缘滚动延伸选区。
    canvas_cursor: usize,
    canvas_anchor: Option<usize>,
    canvas_focused: bool,
    canvas_dragging: bool,
    canvas_layout: std::cell::RefCell<Option<((String, String, String), std::rc::Rc<note_canvas::Layout>)>>,
    canvas_bounds: (f32, f32, f32),
}

/// 1.0.32 渲染面正在原地编辑的一段（行区间 + 段内编辑器）。
struct RenderedEdit {
    line: usize,
    span: usize,
    content: text_editor::Content,
}


/// 1.0.31 笔记源码面行高（14.5 字号 × 1.65）。
const NOTE_LINE_H: f32 = 14.5 * 1.65;
/// 拖选自动滚动的边缘触发带（px）。
const NOTE_EDGE_MARGIN: f32 = 48.0;

/// 1.0.31 拖选边缘判定：鼠标在内容坐标 mouse_y，视口可见
/// [scroll_y, scroll_y+viewport_h]；进上下边缘带返回 -1/+1。
fn note_edge_dir(mouse_y: f32, scroll_y: f32, viewport_h: f32) -> i32 {
    if viewport_h <= 0.0 { return 0; }
    if mouse_y < scroll_y + NOTE_EDGE_MARGIN { -1 }
    else if mouse_y > scroll_y + viewport_h - NOTE_EDGE_MARGIN { 1 }
    else { 0 }
}

/// 1.0.33 渲染行估高（与 notes_rendered 同口径：字号×1.65+内边距，
/// 段间距 6；长段按约 52 字/行估折行）。选区层行映射用。
fn note_rendered_line_height(raw: &str) -> f32 {
    let t = raw.trim();
    if t.is_empty() { return 8.0 + 6.0; }
    if t.starts_with("```") || t.starts_with("~~~") { return 6.0; }
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
        let size = [28.0, 22.0, 18.0, 16.0, 15.0, 14.0][hashes - 1];
        return size * 1.65 + 12.0 + 6.0;
    }
    if t.starts_with('|') && t.ends_with('|') {
        let cells: Vec<&str> = t.trim_matches('|').split('|').map(|c| c.trim()).collect();
        if cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')) {
            return 0.0;
        }
        return 13.0 * 1.65 + 14.0 + 6.0;
    }
    if t.starts_with("![") { return 240.0 + 6.0; }
    let chars = t.chars().count() as f32;
    let wrapped = (chars / 52.0).ceil().max(1.0);
    wrapped * NOTE_LINE_H + 4.0 + 6.0
}

/// 1.0.36 渲染面选区底色宽度：只包文字本身，不刷满整行
/// （此前底色在 Fill 容器上，短文本 ads 也整宽蓝）。按纯文本
/// 估宽：全角≈字号、半角≈0.55 字号、空格≈0.3 字号；封顶
/// 内容宽 728（800-内边距 72），长段折行时才满宽。
fn note_sel_text_width(plain: &str, size: f32) -> f32 {
    let w: f32 = plain.chars().map(|c| {
        if c == ' ' { size * 0.3 }
        else if (c as u32) >= 0x1100 { size }
        else { size * 0.55 }
    }).sum();
    (w + 6.0).clamp(18.0, 728.0)
}

/// 1.0.36 拆行首块标记与正文（包裹类动作只包正文）：
/// 标题/引用/任务/无序·有序列表标记留作前缀。
fn note_split_block_prefix(line: &str) -> (&str, &str) {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    for mark in ["> ", "- [ ] ", "- [x] ", "- [X] ", "- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(mark) {
            return (&line[..line.len() - rest.len()], rest);
        }
    }
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
        let rest = t[hashes..].trim_start();
        return (&line[..line.len() - rest.len()], rest);
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        for mark in [". ", ") "] {
            if let Some(rest) = t[digits..].strip_prefix(mark) {
                return (&line[..line.len() - rest.len()], rest);
            }
        }
    }
    (&line[..indent], t)
}

/// 1.0.34 拖动阈值（欧氏距离 4px，横竖/四方向对称）。
fn note_drag_exceeded(dx: f32, dy: f32) -> bool {
    dx * dx + dy * dy > 16.0
}

/// 1.0.34 累计行偏移表（len = 行数+1），几何缓存与窗口化共用。
fn note_line_offsets(text: &str) -> Vec<f32> {
    let mut offs = Vec::with_capacity(text.lines().count() + 1);
    let mut acc = 0.0f32;
    offs.push(0.0);
    for raw in text.lines() {
        acc += note_rendered_line_height(raw);
        offs.push(acc);
    }
    if offs.len() == 1 { offs.push(0.0); }
    offs
}

/// 1.0.34 偏移表二分映射内容 y → 行号（与逐行扫描同口径）。
fn note_line_at_offsets(offs: &[f32], content_y: f32) -> usize {
    if offs.len() < 2 { return 0; }
    let y = content_y.max(0.0);
    let idx = offs.partition_point(|&o| o <= y);
    idx.saturating_sub(1).min(offs.len() - 2)
}

/// 1.0.34 渲染窗口：只建视口上下 margin 内的段，窗口外用
/// 等高占位（总高恒为估算总高，滚动不跳）。返回
/// (起始行, 结束行exclusive, 顶部占位高, 底部占位高)。
fn note_visible_window(
    offs: &[f32], scroll_y: f32, viewport_h: f32, margin: f32,
) -> (usize, usize, f32, f32) {
    let lines = offs.len().saturating_sub(1);
    if lines == 0 || viewport_h <= 0.0 {
        return (0, lines, 0.0, 0.0);
    }
    let top = (scroll_y - margin).max(0.0);
    let bottom = scroll_y + viewport_h + margin;
    let start = note_line_at_offsets(offs, top);
    let end = (note_line_at_offsets(offs, bottom) + 1).min(lines);
    (start, end, offs[start], (offs[lines] - offs[end]).max(0.0))
}

/// 1.0.31 中键自动滚动速度（px/tick）：离锚点越远越快，
/// 8px 死区内不动，封顶 40。
fn note_middle_velocity(mouse_y: f32, anchor_y: f32) -> f32 {
    let d = mouse_y - anchor_y;
    if d.abs() < 8.0 { 0.0 } else { (d * 0.35).clamp(-40.0, 40.0) }
}

impl NotesUi {
    fn dirty(&self) -> bool {
        self.selected.is_some() && self.content.text() != self.saved_text
    }
}


/// 0.13.0 钥匙串页状态。vault 解锁后才有值（主密钥只在内存，
/// 锁定/退出即丢）；凭据明文只在解锁后的内存与编辑表单里出现。
struct KeychainUi {
    vault: Option<Vault>,
    search: String,
    status: String,
    unlock_pw: String,
    setup_pw: String,
    setup_pw2: String,
    change_open: bool,
    change_pw: String,
    change_pw2: String,
    form: Option<CredForm>,
    delete_target: Option<String>,
}

impl Default for KeychainUi {
    fn default() -> Self {
        Self {
            vault: None,
            search: String::new(),
            status: String::new(),
            unlock_pw: String::new(),
            setup_pw: String::new(),
            setup_pw2: String::new(),
            change_open: false,
            change_pw: String::new(),
            change_pw2: String::new(),
            form: None,
            delete_target: None,
        }
    }
}

/// 新增/编辑凭据弹窗表单（基础信息 / SSH 密钥 / 自动登录三页签）。
struct CredForm {
    cred: Credential,
    is_new: bool,
    tab: usize,
    show_password: bool,
    show_expect_password: bool,
    key_alg: usize, // 0 Ed25519 / 1 ECDSA P-256 / 2 ECDSA P-384 / 3 RSA 3072
    key_content: text_editor::Content,
    error: String,
}

const CRED_KEY_ALGS: [(&str, KeyAlgorithm); 4] = [
    ("Ed25519（推荐）", KeyAlgorithm::ALL[0]),
    ("ECDSA P-256", KeyAlgorithm::ALL[1]),
    ("ECDSA P-384", KeyAlgorithm::ALL[2]),
    ("RSA 3072", KeyAlgorithm::ALL[3]),
];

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
    /// 0.14.1：打开设置并定位到指定子页（浏览器扩展嗅探迁入设置后用）。
    OpenSettings(SettingsPage),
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
                width: 0.0,
                ..Default::default()
            },
            // 1.0.22：普通图标键无阴影（阴影只给顶栏 >_ 默认定位键）。
            shadow: iced::Shadow::default(),
            ..Default::default()
        }
    }
}

/// 1.0.22：顶栏 >_ 新建本地终端默认定位键带阴影层（用户标注：
/// 打开程序默认定位在这里、原本无阴影，加上）。静止弱底+投影，
/// 悬浮底色加深、投影保留。
fn top_add_style() -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let ext = theme.extended_palette();
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => {
                ext.background.strong.color
            }
            _ => ext.background.weak.color,
        };
        button::Style {
            background: Some(iced::Background::Color(bg)),
            text_color: theme.palette().text,
            border: iced::Border {
                radius: 8.0.into(),
                width: 0.0,
                ..Default::default()
            },
            shadow: iced::Shadow {
                color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.28),
                offset: iced::Vector::new(0.0, 2.0),
                blur_radius: 6.0,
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
        // 0.15.5：未选中标签静止时完全透明、无描边（与顶栏文件夹键
        // 同口径，悬浮胶囊由内部按钮的 hover 底色给出）；选中标签
        // 保留常驻胶囊作状态指示。
        // 1.0.25：生成标签不要阴影块——选中胶囊改弱底色、无描边、
        // 明确无阴影（阴影只留给顶栏 >_ 默认定位键）。
        container::Style {
            background: Some(iced::Background::Color(if active {
                ext.background.weak.color
            } else {
                iced::Color::TRANSPARENT
            })),
            border: iced::Border {
                width: 0.0,
                radius: 8.0.into(),
                ..Default::default()
            },
            shadow: iced::Shadow::default(),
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
            // 1.0.25：标签内按钮同样无阴影。
            shadow: iced::Shadow::default(),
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

/// 1.0.32 笔记工具栏禁用样式（WPS 源码面置灰）：无底色、
/// 文字与描边淡灰，悬停也不变色（按钮无 on_press 即 Disabled）。
fn note_toolbar_disabled_style(theme: &Theme, _status: button::Status) -> button::Style {
    let ext = theme.extended_palette();
    let mut text = ext.background.base.text;
    text.a = 0.35;
    let mut border = ext.background.strong.color;
    border.a = 0.4;
    button::Style {
        background: Some(iced::Background::Color(iced::Color::TRANSPARENT)),
        text_color: text,
        border: iced::Border { color: border, width: 1.0, radius: 6.0.into() },
        ..Default::default()
    }
}

/// 终端右键菜单项样式（0.15.3，学 ShellRS）：胶囊底只在鼠标
/// 悬浮（或按下）时出现，未悬浮项完全透明、无描边——不能用
/// ghost_style（常驻弱底色+边框，每项都像胶囊）。菜单容器
/// 自带 4px 内边距，胶囊天然内缩。浅/深主题都取背景强色，
/// 深色下即深灰胶囊。
fn menu_item_style(theme: &Theme, status: button::Status) -> button::Style {
    let p = theme.palette();
    let ext = theme.extended_palette();
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => ext.background.strong.color,
        _ => iced::Color::TRANSPARENT,
    };
    button::Style {
        background: Some(iced::Background::Color(bg)),
        text_color: p.text,
        border: iced::Border {
            radius: 6.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 下拉菜单危险项（删除/彻底删除）：红字，悬浮胶囊同 menu_item_style。
fn menu_item_danger_style(theme: &Theme, status: button::Status) -> button::Style {
    let mut s = menu_item_style(theme, status);
    s.text_color = theme.palette().danger;
    s
}

/// 任务行操作下拉的菜单项（0.16.8 学 HapDNS）：按状态给项，
/// (文案, 是否危险)。行内不再平铺一排按钮，统一收进「操作⌄」。
fn task_menu_items(status: &str, deleted: bool) -> Vec<(&'static str, bool)> {
    let mut items: Vec<(&'static str, bool)> = match status {
        "下载中" => vec![("暂停", false), ("取消", false)],
        "已暂停" | "排队" => vec![("继续", false)],
        "失败" => vec![("重试", false)],
        "完成" => vec![("定位", false)],
        _ => vec![],
    };
    if deleted {
        items.push(("恢复", false));
        items.push(("彻底删除", true));
    } else {
        items.push(("删除", true));
    }
    items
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

/// 1.0.36 笔记自研文本画布 Program：字形级命中、字符级拖选、
/// 键盘/IME 输入。布局来自 note_canvas（cosmic-text 真排版）。
struct NoteCanvasProgram {
    layout: std::rc::Rc<note_canvas::Layout>,
    cursor: usize,
    anchor: Option<usize>,
    focused: bool,
    focus_mode: bool,
    fg: Option<iced::Color>,
    notes_dir: PathBuf,
    // 1.0.48 画布实际字体（与排版同一解析结果，绘制/测宽一致）
    body_font: Option<String>,
    code_font: Option<String>,
}

#[derive(Default)]
struct NoteCanvasState {
    held: bool,
    modifiers: keyboard::Modifiers,
    last_click: Option<(Instant, usize, u8)>,
    cache: iced::widget::canvas::Cache,
    cache_key: std::cell::RefCell<((usize, usize, Option<usize>, bool, u32, bool), Option<String>, Option<String>, (u32,u32,u32,u32,u32,u32))>,
}

impl NoteCanvasProgram {
    fn origin_x(bounds: iced::Rectangle) -> f32 {
        ((bounds.width - (note_canvas::TEXT_WIDTH + note_canvas::PAD_X * 2.0)) / 2.0)
            .max(0.0)
            + note_canvas::PAD_X
    }
    fn hit(&self, bounds: iced::Rectangle, pos: iced::Point) -> usize {
        note_canvas::hit_test(
            &self.layout,
            pos.x - bounds.x - Self::origin_x(bounds),
            pos.y - bounds.y - note_canvas::PAD_Y,
        )
    }
}

impl iced::widget::canvas::Program<Message> for NoteCanvasProgram {
    type State = NoteCanvasState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &iced::widget::canvas::Event,
        bounds: iced::Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::canvas::Action<Message>> {
        use iced::widget::canvas::{Action, Event};
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => {
                state.modifiers = *m;
                None
            }
            Event::Mouse(iced::mouse::Event::ButtonPressed(
                iced::mouse::Button::Left,
            )) => {
                if !cursor.is_over(bounds) {
                    if self.focused {
                        return Some(Action::publish(Message::NoteCanvasFocus(false)));
                    }
                    return None;
                }
                let pos = cursor.position()?;
                let offset = self.hit(bounds, pos);
                let now = Instant::now();
                let clicks = match state.last_click {
                    Some((t, o, n))
                        if now.duration_since(t) < Duration::from_millis(400)
                            && o == offset =>
                    {
                        (n % 3) + 1
                    }
                    _ => 1,
                };
                state.last_click = Some((now, offset, clicks));
                state.held = true;
                Some(
                    Action::publish(Message::NoteCanvasPress {
                        offset,
                        clicks,
                        shift: state.modifiers.shift(),
                        x: pos.x - bounds.x - Self::origin_x(bounds)
                            + note_canvas::PAD_X,
                        y: pos.y - bounds.y,
                        bounds: (bounds.x, bounds.y, bounds.width),
                    })
                    .and_capture(),
                )
            }
            Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                if !state.held {
                    return None;
                }
                let offset = self.hit(bounds, *position);
                Some(Action::publish(Message::NoteCanvasDrag {
                    offset,
                    bounds: (bounds.x, bounds.y, bounds.width),
                }))
            }
            Event::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left,
            )) => {
                if !state.held {
                    return None;
                }
                state.held = false;
                Some(Action::publish(Message::NoteCanvasRelease).and_capture())
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                physical_key,
                text,
                ..
            }) => {
                state.modifiers = *modifiers;
                if !self.focused {
                    return None;
                }
                // 应用级快捷键放行给订阅层（⌘K/⌘1-5 等）
                if modifiers.command() {
                    use keyboard::key::{Code, Physical};
                    if let Physical::Code(code) = physical_key {
                        if matches!(
                            code,
                            Code::KeyK
                                | Code::KeyN
                                | Code::KeyT
                                | Code::Digit1
                                | Code::Digit2
                                | Code::Digit3
                                | Code::Digit4
                                | Code::Digit5
                               
                        ) {
                            return None;
                        }
                    }
                }
                Some(
                    Action::publish(Message::NoteCanvasKey(
                        key.clone(),
                        *modifiers,
                        text.as_ref().map(|t| t.to_string()),
                    ))
                    .and_capture(),
                )
            }
            Event::InputMethod(
                iced::advanced::input_method::Event::Commit(content),
            ) => {
                if !self.focused || content.is_empty() {
                    return None;
                }
                Some(
                    Action::publish(Message::NoteCanvasCommit(content.clone()))
                        .and_capture(),
                )
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        theme: &Theme,
        bounds: iced::Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Vec<iced::widget::canvas::Geometry> {
        use iced::widget::canvas::{Path, Stroke, Text};
        let key = (
            std::rc::Rc::as_ptr(&self.layout) as usize,
            self.cursor,
            self.anchor,
            self.focused,
            bounds.width.to_bits(),
            self.focus_mode,
        );
        // 1.0.58 浅色画布修复：缓存键必须含主题色——此前切纸白/
        // 护眼浅底后几何缓存不失效，仍画深色主题的浅字，白字白底看不清。
        let cb = |c: iced::Color| (c.r.to_bits(), c.g.to_bits(), c.b.to_bits());
        let (fr, fg_, fb) = cb(self.fg.unwrap_or(theme.extended_palette().background.base.text));
        let (pr, pg, pb) = cb(theme.extended_palette().primary.base.color);
        let key = (key, self.body_font.clone(), self.code_font.clone(), (fr, fg_, fb, pr, pg, pb));
        if *state.cache_key.borrow() != key {
            state.cache.clear();
            *state.cache_key.borrow_mut() = key;
        }
        let geometry = state.cache.draw(renderer, bounds.size(), |frame| {
            let ox = Self::origin_x(bounds);
            let oy = note_canvas::PAD_Y;
            let base_fg = self.fg.unwrap_or(
                theme.extended_palette().background.base.text);
            // 代码块/分隔线随画布字色派生（半透明叠加），浅底浅块、
            // 深底深块，不再拿应用主题的深色 weak 铺在纸白页上。
            let weak_bg = iced::Color { a: 0.08, ..base_fg };
            let strong = iced::Color { a: 0.28, ..base_fg };
            let (lo, hi) = note_canvas::sel_range(
                self.cursor, self.anchor, usize::MAX);
            // 选区底色（只包文字宽）
            for (x, y, w, h) in note_canvas::selection_rects(&self.layout, lo, hi) {
                frame.fill(
                    &Path::rectangle(
                        iced::Point::new(ox + x, oy + y),
                        iced::Size::new(w, h),
                    ),
                    iced::Color::from_rgba(0.25, 0.50, 0.95, 0.30),
                );
            }
            let cursor_line = self.layout.lines.iter()
                .find(|l| self.cursor >= l.src_start && self.cursor <= l.src_end)
                .map(|l| l.src_line)
                .unwrap_or(0);
            for row in &self.layout.rows {
                let line = &self.layout.lines[row.line];
                let alpha = if self.focus_mode && line.src_line != cursor_line {
                    0.35
                } else {
                    1.0
                };
                let row_x = ox + row.indent_x;
                let row_y = oy + row.y;
                match line.kind {
                    note_canvas::LineKind::Code
                    | note_canvas::LineKind::Fence => {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(ox - 8.0, row_y),
                                iced::Size::new(
                                    note_canvas::TEXT_WIDTH + 16.0, row.h),
                            ),
                            weak_bg,
                        );
                    }
                    note_canvas::LineKind::Hr => {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(ox, row_y + row.h / 2.0),
                                iced::Size::new(note_canvas::TEXT_WIDTH, 1.0),
                            ),
                            strong,
                        );
                    }
                    note_canvas::LineKind::Table => {
                        frame.stroke(
                            &Path::rectangle(
                                iced::Point::new(ox, row_y),
                                iced::Size::new(note_canvas::TEXT_WIDTH, row.h),
                            ),
                            Stroke::default().with_width(0.5).with_color(strong),
                        );
                    }
                    note_canvas::LineKind::Image => {
                        if let Some(rel) = &line.image_path {
                            let path = self.notes_dir.join(rel);
                            if path.exists() {
                                let handle =
                                    iced::widget::image::Handle::from_path(path);
                                frame.draw_image(
                                    iced::Rectangle::new(
                                        iced::Point::new(ox, row_y),
                                        iced::Size::new(360.0, 216.0),
                                    ),
                                    &handle,
                                );
                            }
                        }
                    }
                    _ => {}
                }
                // 高亮底 + 删除线/链接下划线（逐字形）
                for g in &row.glyphs {
                    let gx = row_x + g.x;
                    let gy = row_y + row.text_dy;
                    // 1.0.54 背景色（无背景色时高亮黄底）
                    if let Some(bg) = g.style.bg {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(gx, gy),
                                iced::Size::new(g.w, row.size * 1.35),
                            ),
                            iced::Color::from_rgba(
                                bg[0] as f32 / 255.0,
                                bg[1] as f32 / 255.0,
                                bg[2] as f32 / 255.0,
                                alpha,
                            ),
                        );
                    } else if g.style.highlight {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(gx, gy),
                                iced::Size::new(g.w, row.size * 1.35),
                            ),
                            iced::Color::from_rgb(1.0, 0.92, 0.45),
                        );
                    }
                    if g.style.strike {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(gx, gy + row.size * 0.62),
                                iced::Size::new(g.w, 1.0),
                            ),
                            iced::Color { a: alpha, ..base_fg },
                        );
                    }
                    if g.style.underline {
                        let uc = match g.style.fg {
                            Some(c) => iced::Color::from_rgba(
                                c[0] as f32 / 255.0,
                                c[1] as f32 / 255.0,
                                c[2] as f32 / 255.0,
                                alpha,
                            ),
                            None => iced::Color { a: alpha, ..base_fg },
                        };
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(gx, gy + row.size * 1.25),
                                iced::Size::new(g.w, 1.0),
                            ),
                            uc,
                        );
                    }
                    if g.style.link {
                        frame.fill(
                            &Path::rectangle(
                                iced::Point::new(gx, gy + row.size * 1.25),
                                iced::Size::new(g.w, 1.0),
                            ),
                            iced::Color::from_rgba(0.10, 0.45, 0.95, alpha),
                        );
                    }
                }
                // 文字：同样式连续字形合并一次 fill_text
                let mut i = 0usize;
                while i < row.glyphs.len() {
                    let g0 = &row.glyphs[i];
                    let mut j = i + 1;
                    while j < row.glyphs.len()
                        && row.glyphs[j].style == g0.style
                        && row.glyphs[j].disp_start == row.glyphs[j - 1].disp_end
                    {
                        j += 1;
                    }
                    let g1 = &row.glyphs[j - 1];
                    let content =
                        row.display[g0.disp_start..g1.disp_end].to_string();
                    // 1.0.58 背景色块上无显式字色时按底色亮度选黑/白，
                    // 浅黄/浅紫底不再配浅字、深色底不再配黑字。
                    let bg_contrast = g0.style.bg.map(|bg| {
                        let lum = 0.2126 * bg[0] as f32 + 0.7152 * bg[1] as f32 + 0.0722 * bg[2] as f32;
                        if lum > 140.0 { iced::Color::from_rgba(0.10, 0.10, 0.12, alpha) }
                        else { iced::Color::from_rgba(0.97, 0.97, 0.98, alpha) }
                    });
                    let light_page = base_fg.r * 0.2126 + base_fg.g * 0.7152 + base_fg.b * 0.0722 < 0.5;
                    let color = if g0.style.fg.is_none() && bg_contrast.is_some() {
                        bg_contrast.unwrap()
                    } else if let Some(c) = g0.style.fg {
                        iced::Color::from_rgba(
                            c[0] as f32 / 255.0,
                            c[1] as f32 / 255.0,
                            c[2] as f32 / 255.0,
                            alpha,
                        )
                    } else if g0.style.highlight && g0.style.bg.is_none() {
                        iced::Color::from_rgb(0.15, 0.13, 0.0)
                    } else if g0.style.link {
                        if light_page { iced::Color::from_rgba(0.05, 0.35, 0.85, alpha) } else { iced::Color::from_rgba(0.35, 0.65, 1.0, alpha) }
                    } else if g0.style.code {
                        if light_page { iced::Color::from_rgba(0.72, 0.16, 0.16, alpha) } else { iced::Color::from_rgba(0.95, 0.55, 0.50, alpha) }
                    } else if g0.style.dim {
                        iced::Color { a: alpha * 0.55, ..base_fg }
                    } else {
                        iced::Color { a: alpha, ..base_fg }
                    };
                    // 1.0.38 斜体合成，绝不向字体系统要真斜体字面：
                    // 中文字体普遍没有斜体面，iced/cosmic 回退会落到
                    // 缺字字体，整段变二维码式黑块（tofu）。改用正体
                    // 字形逐字绕基线中心旋转约 12° 合成斜体，中英文
                    // 混排都不缺字、基线不漂。
                    // 1.0.48 用解析后的正文/代码字体绘制（此前默认
                    // sans/等宽，macOS 回退宋体类衬线、中英文不搭，
                    // 且代码字体设置对画布无效）。
                    let base = if g0.style.code {
                        match &self.code_font {
                            Some(name) => font_named(name),
                            None => iced::Font::MONOSPACE,
                        }
                    } else {
                        match &self.body_font {
                            Some(name) => font_named(name),
                            None => iced::Font::default(),
                        }
                    };
                    let font = iced::Font {
                        weight: if g0.style.bold {
                            iced::font::Weight::Bold
                        } else {
                            iced::font::Weight::Normal
                        },
                        style: iced::font::Style::Normal,
                        ..base
                    };
                    if g0.style.italic {
                        for g in &row.glyphs[i..j] {
                            let ch = &row.display[g.disp_start..g.disp_end];
                            let cx = row_x + g.x + g.w / 2.0;
                            let cy = row_y + row.text_dy + row.size * 0.85;
                            frame.with_save(|f| {
                                f.translate(iced::Vector::new(cx, cy));
                                f.rotate(0.21);
                                f.translate(iced::Vector::new(-cx, -cy));
                                f.fill_text(Text {
                                    content: ch.to_string(),
                                    position: iced::Point::new(
                                        row_x + g.x,
                                        row_y + row.text_dy,
                                    ),
                                    max_width: g.w * 1.5 + 8.0,
                                    color,
                                    size: iced::Pixels(row.size),
                                    font,
                                    ..Default::default()
                                });
                            });
                        }
                    } else {
                        frame.fill_text(Text {
                            content,
                            position: iced::Point::new(
                                row_x + g0.x,
                                row_y + row.text_dy,
                            ),
                            max_width: (g1.x + g1.w - g0.x) * 1.5 + 8.0,
                            color,
                            size: iced::Pixels(row.size),
                            font,
                            ..Default::default()
                        });
                    }
                    i = j;
                }
            }
            // 光标
            if self.focused {
                let (cx, cy, ch) =
                    note_canvas::cursor_xy(&self.layout, self.cursor);
                frame.fill(
                    &Path::rectangle(
                        iced::Point::new(ox + cx, oy + cy),
                        iced::Size::new(2.0, ch),
                    ),
                    theme.extended_palette().primary.base.color,
                );
            }
        });
        vec![geometry]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: iced::Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        if cursor.is_over(bounds) {
            iced::mouse::Interaction::Text
        } else {
            iced::mouse::Interaction::default()
        }
    }
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    OpenReleases, // 状态栏版本号点击：打开在线更新弹窗
    UpdateClose,
    UpdateDownload,
    UpdateInstallAsk,
    UpdateInstallConfirm,
    UpdateOpenReleasesPage,
    // ---- 0.9.0 新 UI 外壳 ----
    ToggleSidebar,              // 折叠/展开工具侧栏（⌘B / 顶栏按钮，四工具统一）
    SidebarDragStart,           // 按下侧栏右边缘拖动手柄
    SidebarDragMove(f32),       // 拖动中：光标 x（窗口坐标）
    SidebarDragEnd,             // 松手：落盘侧栏宽度
    GlobalMouseRelease,         // 全局左键松开（侧栏拖宽/面板拖高兜底）
    SftpPanelDragStart,         // 按下文件传输面板上边缘分隔条
    SftpPanelDragMove(f32),     // 拖动中：光标 y（窗口坐标）
    SftpPanelDragEnd,           // 松手：落盘面板高度
    PaletteClose,
    PaletteInput(String),
    PaletteSubmit,
    PalettePick(usize),
    DlFilterSet(DlFilter),
    DlSourceSet(DlSource),
    SelectTask(usize),
    ToggleTaskMenu(usize), // 操作⌄下拉开关（0.16.8）
    TaskMenuClose,         // 点菜单外/Esc 关下拉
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
    SubmitCreate,
    PickFolder(PickTarget),
    FolderPicked(Option<std::path::PathBuf>),
    ShowSettings,
    HideSettings,
    SettingsPage(SettingsPage),
    SettingsGroupToggle(usize), // 左导航分组折叠/展开
    // ---- 0.10.0 设置页新增 ----
    SetThemeMode(String), // 应用外观 light/dark/follow（与 ToggleTheme 同一字段）
    SetUiFontSize(f32),
    SetTermTheme(bool, String), // (是否深色栏, 主题 id)
    SetTermFontFamily(String),
    SetTermFontSize(f32),
    SetKeywordHighlightEnabled(bool),
    KeywordAdd,
    KeywordRemove(usize),
    KeywordText(usize, String),
    KeywordColor(usize, String),
    KeywordEnabled(usize, bool),
    KeywordNote(usize, String),
    KeywordNotify(usize, bool),
    KeywordHandleEnter(Option<usize>), // 0.16.4 光标进/出手柄
    KeywordPress,            // 设置内全局左键按下（悬在手柄上则起拖）
    KeywordDragMove(f32),    // 光标 y（窗口坐标）
    KeywordDragEnd,          // 松手提交
    SetSftpShowHidden(bool),
    SetSftpDirectTransfer(bool),
    SetSftpFolderMerge(bool),
    SetSftpFileOverwrite(bool),
    SetSftpDefaultLocalDir(String),
    SetSftpEditorOpenMode(String),
    SetSftpEditorDisplay(String),
    SetSftpExternalEditor(String),
    SetSftpExternalAutoUpload(bool),
    SetSftpEditorCheckRemote(bool),
    SetSftpEditorMaxMib(u32),
    TermOptBool(&'static str, bool),
    TermOptF32(&'static str, f32),
    TermOptUsize(&'static str, usize),
    TermOptString(&'static str, String),
    TermTestNotify,
    TermCopyCodexConfig,
    CustomShellAdd,
    CustomShellRemove(usize),
    CustomShellName(usize, String),
    CustomShellCommand(usize, String),
    TermContextAction(&'static str),
    TermContextClose,
    // ---- 0.14.0 查找 / 撰写 / 文件面板 ----
    TermFindOpen,
    TermFindInput(String),
    TermFindStep(bool), // true=下一处 false=上一处
    TermFindClose,
    ComposeToggle,
    TermRecordToggle, // 右边缘录制键（1.0.10，原右键菜单项）
    ComposeEdit(text_editor::Action),
    ComposeSend,
    ComposeEnterKey(bool), // 订阅层回车：true=⇧Enter 换行
    ComposeHistoryKey(bool), // 订阅层 ↑/↓：true=上
    ComposeCtrlC,
    ComposeSnippetsToggle,
    ComposeSnippetName(String),
    ComposeSnippetSave,
    ComposeSnippetInsert(usize),
    ComposeSnippetDelete(usize),
    FilesToggle,
    CmdHistToggle,
    CmdHistQuery(String),
    CmdHistInsert(usize),
    CmdHistRun(usize),
    CmdHistCopy(usize),
    CmdHistDelete(usize),
    CmdHistClear,
    CmdHistClearConfirm,
    FilesDragStart,
    FilesDragMove(f32),
    FilesSelect(usize),
    FilesOpen(usize),
    FilesUp,
    FilesBack,
    FilesForward,
    FilesHome,
    FilesRefresh,
    FilesShowHidden(bool),
    FilesFollow(bool),
    FilesSort(PanelSort),
    FilesCtx(usize),
    FilesCtxAction(&'static str),
    FilesCtxClose,
    FilesCursorMove(f32, f32),
    TaskCursorMove(f32, f32), // 1.0.57 下载页光标（操作菜单悬浮定位）
    FilesNewKind(Option<bool>),
    FilesNewName(String),
    FilesNewSubmit,
    FilesRenameText(String),
    FilesRenameSubmit,
    FilesRenameCancel,
    FilesDeleteConfirm,
    FilesDeleteCancel,
    TermConfirmYes,
    TermImagePasted(Option<Vec<u8>>),
    TermConfirmNo,
    SettingsOpenSftp,         // 设置页里直接去终端页展开文件传输面板
    SettingsResetSidebarWidth, // 侧栏宽度恢复默认 232
    SetOutDir(String),
    SetDownloadMode(String),
    SetGlobalLimit(String),
    SetProxyType(String),
    SetProxyHost(String),
    SetProxyPort(String),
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
    SetCookieStrategy(String), // auto/browser/none
    SetCookieBrowser(String),
    TestYtdlp,
    YtdlpVersion(String),
    ToggleTheme,
    StartServe,
    StopServe,
    RevealFile(String),
    // ---- 浏览器扩展（设置·下载子页，0.14.1 迁入） ----
    ExtBrowser(usize),
    InstallExtension,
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
    TermSshRetry, // 0.16.4 连接失败后按原参数重试
    TermNewHost,      // 打开“新建主机”弹窗（表单清空成默认值）
    TermNewHostCancel, // 关掉“新建主机”弹窗（点遮罩或取消）
    TermHostSearch(String), // 主机边栏搜索框：只过滤显示
    TermSftpToggle,   // 终端页下半部文件传输面板开关（顶栏文件夹键 / ⌘5）
    TermSshSavedConnect(usize), // 直接连上这台已保存主机（新开 SSH 会话标签）
    TermSshSavedDelete(usize),  // 从 hosts.json 里删掉这台主机
    TermPromptTrust,
    TermPromptCancel,
    TermPromptPassword(String),
    TermPromptSubmit,
    // 0.9.5 终端快速排空（约 16ms，只在终端页订阅）：只排终端事件，
    // 回显/终端回写不再等 300ms Tick。Tick 的其余职责不变。
    TermTick,
    // 画布在控件树阶段捕获的终端输入/焦点事件（0.9.5，绕开有界的
    // keyboard::listen 订阅通道，捕获即决定转发，不再按处理时刻守卫）。
    TermCanvas(TermCanvasEvent),
    TermCanvasPane(u64, TermCanvasEvent),
    // IME Commit 的订阅兜底（画布捕获到的走 TermCanvas，捕获后订阅
    // 只收 Ignored、不会双发；画布不在树上时靠这条）。
    TermCommit(String),
    // 订阅通道只剩应用级快捷键（⌘K 等/Esc/?），终端按键不再走这里。
    TermKey(keyboard::Key, keyboard::Modifiers, keyboard::key::Physical),
    TermResize(Size),
    // 1.0.42：窗口重新获得焦点 / DPI 缩放变化。Windows 切回窗口后
    // 终端画布可能白屏、提示符只剩尾段、游标错位（缓存几何失效
    // 而网格/尺寸没变），收到就强制重绘 + 重发 PTY 尺寸让 shell 重画。
    WindowFocusRegained,
    // ---- SFTP 双栏（0.3.0；0.10.3 起在终端页下半部面板里用） ----
    SftpOpen, // 在当前选中的 SSH 会话上打开 SFTP（后台线程）
    SftpStandaloneConnect, // 1.0.27 面板内填表单直接连接（新开 SSH 标签，连上自动开 SFTP）
    SftpSavedConnect(usize), // 1.0.27 面板内点已保存主机直接连接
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
    // ---- SFTP 远程编辑 / 跨会话复制（0.11.2）----
    SftpRemoteOpen(usize),       // 双击远程行：目录进入，文件按默认方式打开
    SftpEditBuiltin,             // 选中远程文件用内置编辑器打开
    SftpEditExternal,            // 选中远程文件用外部编辑器打开
    SftpEditorAction(text_editor::Action),
    SftpEditorSave,              // 内置编辑器保存（上传）
    SftpEditorSaveForce,         // 远程已变更确认后仍覆盖
    SftpEditorClose,
    SftpExternalUploadForce,     // 外部编辑远程已变更确认后仍上传
    SftpExternalUploadCancel,
    SftpCopyToOpen,              // 打开「复制到另一台服务器」选择
    SftpCopyToSession(u64),
    SftpCopyToCancel,
    // ---- 笔记（0.11.0） ----
    NoteSelect(String),        // 选一篇（文件名）；切走前未保存的先落盘
    NoteNew,                   // 新建笔记并切到源码编辑
    NoteRefresh,               // 重读目录（外部改过文件时）
    NoteSearch(String),
    NoteEditorAction(text_editor::Action), // 1.0.28 全文单编辑器
    NoteOutlineToggle,
    NoteOutlineJump(usize),    // 大纲点击：源码行号
    NoteRenameOpen(String),    // 打开重命名弹窗（文件名）
    NoteRenameText(String),
    NoteRenameSubmit,
    NoteRenameCancel,
    NoteDeleteOpen(String),    // 打开删除确认（文件名）
    NoteDeleteConfirm,
    NoteDeleteCancel,
    NoteToolbar(&'static str), // 1.0.21 工具栏动作
    NoteStyle(String),
    NoteFindToggle,
    NoteFindText(String),
    NoteReplaceText(String),
    NoteReplaceAll,
    NoteInsertToggle,          // 1.0.23 ⊕插入下拉开关
    NoteColorToggle,           // 1.0.54 A 颜色下拉开关
    NoteColorPick(bool, Option<&'static str>), // (背景?, hex；None=恢复默认)
    NoteHighlightPick,         // 1.0.55 A 下拉内高亮（与字体色合并）
    NoteInsert(&'static str),  // 插入菜单项（点后关菜单）
    NoteImagePicked(Option<PathBuf>),
    NoteModeToggle, NoteWordPopup, NoteGuideToggle, NoteFocusToggle,
    NoteThemeCycle, NoteFindTab(bool), NoteReplaceNext,
    NoteRenderedClick(usize), NoteTaskToggle(usize),
    // 1.0.36 自研文本画布事件（偏移均为源码字节）
    NoteCanvasPress { offset: usize, clicks: u8, shift: bool, x: f32, y: f32, bounds: (f32, f32, f32) },
    NoteCanvasDrag { offset: usize, bounds: (f32, f32, f32) },
    NoteCanvasRelease,
    NoteCanvasFocus(bool),
    NoteCanvasKey(keyboard::Key, keyboard::Modifiers, Option<String>),
    NoteCanvasCommit(String),
    NoteCanvasPaste(Option<String>),
    NoteRenderedEditAction(text_editor::Action),
    // 1.0.31 笔记滚动修复
    NoteScrollViewport(iced::widget::scrollable::Viewport),
    NoteAutoScrollTick,
    NoteMouseMove(f32, f32),
    NoteMouseMiddle,
    NoteMouseLeftPress,
    NoteMouseLeftRelease,
    // ---- 钥匙串（0.13.0） ----
    KeychainSearch(String),
    KeychainSetupPw(String),
    KeychainSetupPw2(String),
    KeychainSetupSubmit,
    KeychainUnlockPw(String),
    KeychainUnlockSubmit,
    KeychainLock,
    KeychainRefresh,
    KeychainChangeOpen,
    KeychainChangePw(String),
    KeychainChangePw2(String),
    KeychainChangeSubmit,
    KeychainChangeCancel,
    CredNew,
    CredEdit(String),
    CredDeleteOpen(String),
    CredDeleteConfirm,
    CredDeleteCancel,
    CredFormCancel,
    CredFormSave,
    CredTab(usize),
    CredField(&'static str, String),
    CredShowPassword,
    CredShowExpectPassword,
    CredKeyAlg(usize),
    CredGenerateKey,
    CredGenerated(Result<(String, String), String>),
    CredKeyContentEdit(text_editor::Action),
    CredPickKeyPath,
    CredKeyPathPicked(Option<std::path::PathBuf>),
    TermSshCredential(String), // 新建主机弹窗选的凭据 id（空=手动填写）
    SetNotesDir(String),
    SetUiFont(String),
    SetNotesFont(String),
    SetNotesCodeFont(String),
}

impl App {
    fn new() -> Self {
        let store = TaskStore::new();
        let auth = store.auth.clone();
        let app = Self {
            settings_draft: auth.clone(),
            max_concurrent_text: auth.max_concurrent.to_string(),
            threads_text: auth.threads.to_string(),
            proxy_port_text: if auth.proxy_port == 0 { String::new() } else { auth.proxy_port.to_string() },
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
            settings_collapsed: [false, true, false, false, false, false],
            pick_target: None,
            status_line: "就绪：点“创建任务”开始下载。".to_string(),
            tg: TgUi::default(),
            term: TermUi::default(),
            notes: NotesUi {
                loaded: false,
            loaded_dir: std::path::PathBuf::new(),
                notes: Vec::new(),
                selected: None,
                content: text_editor::Content::new(),
                saved_text: String::new(),
                last_edit: None,
                search: String::new(),
                rename_target: None,
                rename_text: String::new(),
                delete_target: None,
                status: "已保存".to_string(),
                find_open: false,
                find_text: String::new(),
                replace_text: String::new(),
                undo_stack: Vec::new(),
                redo_stack: Vec::new(),
                insert_open: false,
                color_open: false,
                source_mode: false,
                word_popup: false,
                guide_open: false,
                focus_mode: false,
                theme_idx: 0,
                find_replace_tab: false,
                scroll_y: 0.0,
                viewport_h: 0.0,
                content_h: 0.0,
                drag_point: None,
                drag_edge_dir: 0,
                viewport_y: 0.0,
                press_y: None,
                press_x: None,
                line_geom: std::cell::RefCell::new(None),
                press_dragged: false,
                suppress_rendered_click_until: None,
                rendered_sel: None,
                sel_dragging: false,
                mouse_y: 0.0,
                mouse_x: 0.0,
                middle_anchor: None,
                middle_vel: 0.0,
                rendered_edit: None,
                canvas_cursor: 0,
                canvas_anchor: None,
                canvas_focused: false,
                canvas_dragging: false,
                canvas_layout: std::cell::RefCell::new(None),
                canvas_bounds: (0.0, 0.0, 0.0),
            },
            keychain: KeychainUi::default(),
            ext_browser: 0,
            ytdlp_test_status: String::new(),
            last_clipboard: String::new(),
            last_clip_check: Instant::now(),
            clipboard_pending: false,
            detail_task: None,
            task_menu: None,
            task_menu_pos: None,
            task_cursor: (0.0, 0.0),
            batch_mode: false,
            selected: HashSet::new(),
            // 侧栏伸缩状态从设置恢复：新字段 sidebar_collapsed 优先，
            // 老文件没有时回退 0.6.0 的 term_host_sidebar_collapsed。
            sidebar_collapsed: auth
                .sidebar_collapsed
                .unwrap_or(auth.term_host_sidebar_collapsed),
            sidebar_width: clamp_sidebar_width(auth.sidebar_width),
            sidebar_dragging: false,
            palette_open: false,
            palette_query: String::new(),
            dl_filter: DlFilter::All,
            dl_source: DlSource::All,
            task_speed_hist: HashMap::new(),
            show_shortcuts: false,
            titlebar_tuned: false,
            sftp_panel_h: clamp_sftp_panel_height(auth.sftp_panel_height),
            sftp_panel_dragging: false,
            keyword_drag: None,
            keyword_hover: None,
            keyword_cursor_y: 0.0,
            system_dark: system_is_dark(),
            last_system_check: Instant::now(),
            latest_release: Arc::new(std::sync::Mutex::new(None)),
            update_state: crate::update::new_shared(),
            show_update: false,
            update_confirm_install: false,
        };
        spawn_release_check(app.latest_release.clone());
        crate::update::spawn_check(app.update_state.clone(), |tag| {
            version_newer(tag, env!("CARGO_PKG_VERSION"))
        });
        app
    }

    /// 任一弹窗开着（新建/设置/SSH 提问/新建主机/SFTP 提问）。
    fn modal_open(&self) -> bool {
        self.show_create
            || self.show_update
            || self.show_settings
            || self.term.prompt.is_some()
            || self.term.show_new_host
            || self.term.sftp.question.is_some()
            || self.notes.rename_target.is_some()
            || self.notes.delete_target.is_some()
            || self.keychain.form.is_some()
            || self.keychain.delete_target.is_some()
            || self.keychain.change_open
    }

    /// 任一覆盖层开着：弹窗 + 命令面板 + 快捷键速查。覆盖层期间终端
    /// 画布不收键、不改焦点（见 `term_input_decision`）。
    fn overlay_open(&self) -> bool {
        self.modal_open() || self.palette_open || self.show_shortcuts || self.term.confirm.is_some()
    }

    /// 画布此刻是否接受事件（捕获时刻判定，view 时算好传给画布）。
    /// 0.14.2：不再要求 focused——旧口径把 focused 也算进
    /// accept_input，画布失焦后连鼠标按下都被 early-return，
    /// 点画布/右键永远叫不回焦点（录制停止后终端假死，用户
    /// 2026-12-25 报：空心光标、右键无反应、打不了字）。
    /// 键盘/IME 仍由画布的 focused 标志单独把关（view.rs），
    /// 鼠标按下则负责把焦点叫回来。
    fn term_accept_input(&self) -> bool {
        self.page == Page::Terminal && !self.overlay_open()
    }

    /// 覆盖层/菜单动作结束后把键盘焦点还给终端（终端页、无覆盖层、
    /// 查找条没开时）。撰写窗格编辑器正聚焦时不抢（它自己的关闭
    /// 路径负责还焦点）。
    fn term_refocus(&mut self) {
        if self.page == Page::Terminal
            && !self.overlay_open()
            && self.term.find.is_none()
            && !(self.term.compose.open && self.term.compose.focused)
        {
            self.term_set_focused(true);
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs: Vec<Subscription<Message>> = vec![
            time::every(milliseconds(300)).map(|_| Message::Tick),
            // 键盘订阅收窄（0.9.5）：终端按键由画布在控件树阶段捕获
            // publish，不再走这条有界通道（容量 100、try_send 静默丢弃，
            // 快打/洪流时丢字）。这里只留应用级键：命令修饰键组合
            // （⌘K/⌘N/⌘V/⌘T/⌘B/⌘1-6，画布对这些不捕获、专程放行）、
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
            iced::window::events().filter_map(|(_id, event)| match event {
                iced::window::Event::Resized(size) => Some(Message::TermResize(size)),
                iced::window::Event::Focused
                | iced::window::Event::Moved(_)
                | iced::window::Event::Rescaled(_) => {
                    Some(Message::WindowFocusRegained)
                }
                _ => None,
            }),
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
        if self.term.files.dragging {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::FilesDragMove(position.x))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::GlobalMouseRelease),
                _ => None,
            }));
        }
        // 文件面板右键菜单定位：面板开着时记光标（窗口坐标），
        // 右键那一刻用它把弹窗放到点击处（照终端右键菜单）。
        if self.page == Page::Terminal && self.store.auth.files_panel_open {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::FilesCursorMove(position.x, position.y))
                }
                _ => None,
            }));
        }
        // 撰写窗格回车/↑↓：编辑器 Action 分不清 Shift+Enter，
        // 订阅层看修饰键判定（只收被控件捕获的，画布聚焦时
        // compose.focused 为假、处理处忽略，不抢终端键）。
        if self.term.compose.open && self.page == Page::Terminal {
            subs.push(iced::event::listen_with(|event, status, _id| match (event, status) {
                (
                    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                        key,
                        modifiers,
                        ..
                    }),
                    iced::event::Status::Captured,
                ) if !modifiers.command() && !modifiers.control() && !modifiers.alt() => {
                    match key {
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter) => {
                            Some(Message::ComposeEnterKey(modifiers.shift()))
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowUp) => {
                            Some(Message::ComposeHistoryKey(true))
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowDown) => {
                            Some(Message::ComposeHistoryKey(false))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }));
        }
        // 0.16.4 规则拖拽：设置开着就常挂全局鼠标订阅。手柄在
        // scrollable 里，mouse_area on_press 被滚动容器延迟到松手
        // 才发（Xvfb 实测），所以起拖走全局按下 + 手柄 hover 行号，
        // 移动/松手也走全局，拖出列表不丢。
        if self.show_settings {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::KeywordDragMove(position.y))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                    iced::mouse::Button::Left,
                )) => Some(Message::KeywordPress),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::KeywordDragEnd),
                _ => None,
            }));
        }
        // 1.0.57 下载页记光标：点「操作」那一刻用它把悬浮菜单
        // 放到点击处（照文件面板右键菜单）。
        if self.page == Page::Tasks {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::TaskCursorMove(position.x, position.y))
                }
                _ => None,
            }));
        }
        // 0.16.8 操作下拉开着时：没被控件捕获的左键按下 = 点菜单外，关闭。
        // 操作按钮/菜单项的按下会被按钮捕获（Captured），不误关。
        if self.task_menu.is_some() {
            subs.push(iced::event::listen_with(|event, status, _id| match (event, status) {
                (
                    iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                        iced::mouse::Button::Left,
                    )),
                    iced::event::Status::Ignored,
                ) => Some(Message::TaskMenuClose),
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
        // 1.0.31 笔记页鼠标：中键自动滚动锚点/速度、拖选松手清
        // 边缘滚动。只在笔记页挂，移动只记 y（不触发重画逻辑）。
        if self.page == Page::Notes {
            subs.push(iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::NoteMouseMove(position.x, position.y))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                    iced::mouse::Button::Middle,
                )) => Some(Message::NoteMouseMiddle),
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                    iced::mouse::Button::Left,
                )) => Some(Message::NoteMouseLeftPress),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )) => Some(Message::NoteMouseLeftRelease),
                _ => None,
            }));
            if self.notes.drag_edge_dir != 0
                || (self.notes.middle_anchor.is_some() && self.notes.middle_vel != 0.0)
            {
                subs.push(time::every(milliseconds(16)).map(|_| Message::NoteAutoScrollTick));
            }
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

    /// 0.16.4 规则拖拽松手提交：挪到目标位并落盘，预览随
    /// apply_settings 立刻按新顺序上色。非拖拽时调用无副作用。
    fn keyword_drag_commit(&mut self) {
        if let Some(drag) = self.keyword_drag.take() {
            if drag.target != drag.from {
                keyword_reorder(
                    &mut self.settings_draft.keyword_rules,
                    drag.from,
                    drag.target,
                );
                self.apply_settings();
            }
        }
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
        let id = if auth.term_theme_mode != "follow" {
            &auth.term_theme_mode
        } else if dark {
            &auth.term_theme_dark
        } else {
            &auth.term_theme_light
        };
        let palette = palette_for(id, dark);
        let display = crate::term::state::TermDisplayOpts {
            line_numbers: auth.term_line_numbers,
            timestamps: auth.term_timestamps,
            same_text_highlight: auth.term_same_text_highlight,
            cursor_blink: auth.term_cursor_blink,
        };
        let scrollback = crate::term_logic::clamp_scrollback(auth.term_scrollback);
        let line_height = crate::term_logic::clamp_line_height(auth.term_line_height);
        let rules = if auth.keyword_highlight_enabled {
            auth.keyword_rules.clone()
        } else {
            Vec::new()
        };
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.set_palette(palette);
            session.term.set_keyword_rules(rules.clone());
            if session.term.display_opts() != display {
                session.term.set_display_opts(display);
            }
            if session.term.scrollback() != scrollback {
                session.term.set_scrollback(scrollback);
            }
            if (session.term.line_height() - line_height).abs() > f32::EPSILON {
                session.term.set_line_height(line_height);
            }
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
            Message::OpenReleases => {
                self.show_update = true;
                self.update_confirm_install = false;
                crate::update::spawn_check(self.update_state.clone(), |tag| {
                    version_newer(tag, env!("CARGO_PKG_VERSION"))
                });
                Task::none()
            }
            Message::UpdateClose => {
                self.show_update = false;
                self.update_confirm_install = false;
                Task::none()
            }
            Message::UpdateDownload => {
                crate::update::spawn_download(self.update_state.clone());
                Task::none()
            }
            Message::UpdateInstallAsk => {
                self.update_confirm_install = true;
                Task::none()
            }
            Message::UpdateInstallConfirm => {
                let file = match &*self.update_state.lock().unwrap() {
                    crate::update::UpdateState::Ready { file, .. } => Some(file.clone()),
                    _ => None,
                };
                if let Some(file) = file {
                    match crate::update::install(&file) {
                        Ok(()) => std::process::exit(0),
                        Err(e) => {
                            *self.update_state.lock().unwrap() =
                                crate::update::UpdateState::Failed(format!("安装启动失败：{e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::UpdateOpenReleasesPage => {
                open_url("https://github.com/dardiao/HapCD/releases");
                Task::none()
            }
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
                    // 0.10.6：“正在启动嗅探服务…”在服务连上后是过时
                    // 的，换回“就绪”。0.14.3：“8472 端口已被占用”
                    // 不再进状态栏（复用现成服务是正常路径，看着像
                    // 故障；嗅探状态在设置·下载·浏览器扩展卡里看），
                    // 只留在活动日志里。
                    let stale_sniff = last.starts_with("8472 端口已被占用")
                        || (serve_ok && last.starts_with("正在启动嗅探服务"));
                    if !stale_sniff {
                        self.status_line = last.clone();
                    } else if self.status_line.starts_with("正在启动嗅探服务")
                        || self.status_line.starts_with("8472 端口已被占用")
                    {
                        self.status_line = "就绪".to_string();
                    }
                }
                // Telegram 桥的事件也在这里 drain（桥只在点开 Telegram 页时才启动，
                // 没启动时 poll 是空操作；下载跑着时切到别的页也照样更新队列状态）。
                self.tg_poll_events();
                // 终端事件 0.9.5 起走 16ms 快速通道（TermTick，只在终端页
                // 订阅），不再等 Tick；SFTP 事件仍在 Tick 里读。SSH 提问
                // 通道只有 8 个位置，不及时读会堵住连接，不管在哪个页都读。
                if self.page == Page::Terminal
                    || self.term.sftp.editor.is_some()
                    || !self.term.sftp.external_watches.is_empty()
                {
                    self.sftp_poll();
                    self.sftp_poll_external();
                }
                self.term_poll_prompts();
                // 笔记自动保存（0.11.0）：停笔约 800ms 后落盘，
                // Tick 300ms 节拍问一次防抖判定。
                if self.notes.dirty()
                    && notes::autosave_due(
                        self.notes.last_edit,
                        Instant::now(),
                        Duration::from_millis(800),
                    )
                {
                    self.notes_save();
                }
                // 跟随系统外观时每秒复查系统明暗（0.10.5），变了
                // theme()/view 换色、终端配色跟上（无变化时空操作）。
                self.refresh_system_dark(false);
                self.apply_term_appearance();
                // 0.9.0：速度历史采样（任务行火花线；300ms 一点，留 24 点）。
                {
                    let tasks = self.store.tasks.lock().unwrap();
                    for t in tasks.iter() {
                        let hist = self.task_speed_hist.entry(t.id).or_default();
                        hist.push_back(t.speed_bps);
                        while hist.len() > 24 {
                            hist.pop_front();
                        }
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
                // 仍归 300ms Tick。OSC 52 复制请求顺带写剪贴板。
                if self.term.focus_redraw_frames > 0 {
                    self.term.focus_redraw_frames -= 1;
                    for session in self.term.sessions.sessions.iter_mut() {
                        session.term.force_redraw();
                    }
                }
                if self.page == Page::Terminal {
                    if let Some(text) = self.term_poll_events() {
                        return iced::clipboard::write(text);
                    }
                }
                Task::none()
            }
            Message::TermCanvasPane(pane_id, event) => {
                // 事件来自哪个会话画布，活动会话就切到哪个。
                if self.term.sessions.active_id != Some(pane_id)
                    && self.term.sessions.get(pane_id).is_some()
                {
                    self.term_focus_leave_active();
                    self.term.sessions.switch(pane_id);
                    self.term.typed_line.clear();
                    self.term_focus_new_active();
                }
                return self.update(Message::TermCanvas(event));
            }
            Message::TermCanvas(event) => {
                // 画布捕获即决定（捕获时刻已判过焦点/覆盖层/页面），这里
                // 不再按处理时刻状态二次守卫，排队期间开弹窗也不会吞掉
                // 已打的键。应用级快捷键画布不捕获、走 TermKey，不双发。
                match event {
                    TermCanvasEvent::Focus(focused) => {
                        if focused {
                            self.term.compose.focused = false;
                        }
                        self.term_set_focused(focused);
                    }
                    TermCanvasEvent::Mouse {
                        kind,
                        col,
                        row,
                        button,
                        modifiers,
                        clicks,
                        auto_copy,
                    } => {
                        // 0.14.2：点画布即聚焦（任何键按下），失焦
                        // 后点回来立刻能打字。
                        if kind == MouseKind::Press {
                            self.term.compose.focused = false;
                            self.term_set_focused(true);
                        }
                        // 0.14.0 菜单状态机：只有左键按下（点画布=
                        // 菜单外）关菜单；Move/Drag/Release 一律
                        // 保持——旧代码任何 Mouse 事件都清菜单，
                        // 鼠标一动菜单就消失（用户 0.13.1 后报）。
                        if kind == MouseKind::Press && button == MouseButton::Left {
                            self.term_menu_event(MenuEvent::LeftPressOutside);
                        } else if kind == MouseKind::Release && button == MouseButton::Right {
                            self.term_menu_event(MenuEvent::RightRelease);
                        } else {
                            self.term_menu_event(MenuEvent::Move);
                        }
                        if let Some(text) =
                            self.term_mouse(kind, col, row, button, modifiers, clicks, auto_copy)
                        {
                            return iced::clipboard::write(text);
                        }
                    }
                    TermCanvasEvent::Wheel {
                        lines,
                        col,
                        row,
                        modifiers,
                    } => {
                        self.term_menu_event(MenuEvent::Wheel);
                        self.term_wheel(lines, col, row, modifiers);
                    }
                    TermCanvasEvent::Key {
                        key,
                        modifiers,
                        text,
                        ..
                    } => {
                        if self.term.context_menu.is_some()
                            && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                        {
                            self.term_menu_event(MenuEvent::Escape);
                        } else if self.term.confirm.is_some()
                            && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                        {
                            return self.update(Message::TermConfirmNo);
                        } else {
                            self.term_handle_key(&key, modifiers, text.as_deref());
                        }
                    }
                    TermCanvasEvent::Commit(text) => {
                        self.term.typed_line.push_str(&text);
                        self.term_send_text(&text);
                    }
                    TermCanvasEvent::MiddlePaste => {
                        self.term.compose.focused = false;
                        self.term_set_focused(true);
                        if self.store.auth.term_middle_paste {
                            return iced::clipboard::read()
                                .map(Message::TermPasteClipboard);
                        }
                    }
                    TermCanvasEvent::ContextMenu { x, y } => {
                        // 右键开菜单前先聚焦：菜单动作后焦点在终端。
                        self.term.compose.focused = false;
                        self.term_set_focused(true);
                        if self.store.auth.term_right_paste {
                            return iced::clipboard::read()
                                .map(Message::TermPasteClipboard);
                        }
                        self.term_menu_event(MenuEvent::RightPress { x, y });
                    }
                    TermCanvasEvent::WheelArrows(bytes) => {
                        if self.store.auth.term_wheel_arrows {
                            self.term_send_bytes(bytes);
                        }
                    }
                }
                Task::none()
            }
            Message::TermCommit(text) => {
                if self.page == Page::Notes && !self.notes.source_mode
                    && self.notes.canvas_focused
                {
                    self.notes_canvas_insert(&text);
                    return Task::none();
                }
                // 订阅兜底路径没有捕获时刻判定，按当前状态判：只有终端
                // 聚焦且无覆盖层时才转发（文本框的 Commit 被输入框捕获、
                // 到不了这里）。
                if term_input_decision(
                    self.page == Page::Terminal,
                    self.overlay_open(),
                    self.term.focused,
                ) == TermInputDecision::Forward
                {
                    self.term_send_text(&text);
                }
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
                if self.term.files.dragging {
                    self.term.files.dragging = false;
                    self.term_apply_size();
                }
                self.keyword_drag_commit();
                Task::none()
            }
            Message::SftpPanelDragStart => {
                self.sftp_panel_dragging = true;
                Task::none()
            }
            Message::SftpPanelDragMove(y) => {
                if self.sftp_panel_dragging {
                    // 面板底边在状态栏上方：窗口高 − 光标 y − 面板下方
                    // 固定占用（下 padding+状态栏）
                    // − 分隔条半高。
                    let below = PAGE_PADDING + STATUS_BAR_H;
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
            Message::PaletteClose => {
                self.palette_open = false;
                self.term_refocus();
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
                if self.task_menu != Some(id) {
                    self.task_menu = None;
                }
                Task::none()
            }
            Message::ToggleTaskMenu(id) => {
                if self.task_menu == Some(id) {
                    self.task_menu = None;
                    self.task_menu_pos = None;
                } else {
                    self.task_menu = Some(id);
                    self.task_menu_pos = Some(self.task_cursor);
                }
                self.detail_task = Some(id);
                Task::none()
            }
            Message::TaskMenuClose => {
                self.task_menu = None;
                self.task_menu_pos = None;
                Task::none()
            }
            Message::TaskCursorMove(x, y) => {
                self.task_cursor = (x, y);
                Task::none()
            }
            Message::PasteClipboard(text) => {
                self.paste_create_tasks(text);
                Task::none()
            }
            Message::TermPasteClipboard(text) => {
                match text {
                    Some(text) if !text.is_empty() => {
                        if self.store.auth.term_multiline_paste_confirm
                            && crate::term_logic::is_multiline_paste(&text)
                        {
                            self.term.confirm =
                                Some(TermConfirm::MultilinePaste(text));
                        } else {
                            self.term_paste_text(&text);
                        }
                        Task::none()
                    }
                    _ => {
                        // 剪贴板无文本：粘贴图片上传（SSH 会话）。
                        let is_ssh = self
                            .term
                            .sessions
                            .active_id
                            .map(|id| self.term.ssh_extras.contains_key(&id))
                            .unwrap_or(false);
                        if self.store.auth.term_paste_image_upload && is_ssh {
                            Task::perform(
                                async { read_clipboard_image() },
                                Message::TermImagePasted,
                            )
                        } else {
                            Task::none()
                        }
                    }
                }
            }
            Message::TermImagePasted(bytes) => {
                match bytes {
                    Some(bytes) if !bytes.is_empty() => {
                        self.term_upload_pasted_image(bytes);
                    }
                    _ => {
                        self.term.status_line =
                            "剪贴板里没有图片（或系统工具不可用）。".to_string();
                    }
                }
                Task::none()
            }
            Message::HideShortcuts => {
                self.show_shortcuts = false;
                self.term_refocus();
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
                self.task_menu = None;
                if page != Page::Terminal && self.page == Page::Terminal {
                    self.term_set_focused(false);
                }
                self.page = page;
                if page == Page::Telegram {
                    self.tg_ensure_bridge();
                }
                if page == Page::Notes {
                    self.notes_ensure();
                }
                if page == Page::Terminal {
                    // 照 Telegram 桥的懒启动：第一次点开才读 hosts.json、
                    // 起本地终端；之后切回来不再重起。
                    self.term_ensure_hosts();
                    self.term_ensure_local();
                    self.term_apply_size();
                    self.term_set_focused(true);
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
                self.task_menu = None;
                self.store.pause_task(id);
                Task::none()
            }
            Message::ResumeTask(id) => {
                self.task_menu = None;
                self.store.resume_task(id);
                self.store.pump_queued();
                Task::none()
            }
            Message::RetryTask(id) => {
                self.task_menu = None;
                self.store.retry_task(id);
                self.store.pump_queued();
                Task::none()
            }
            Message::CancelTask(id) => {
                self.task_menu = None;
                self.store.cancel_task(id);
                Task::none()
            }
            Message::DeleteTask(id) => {
                self.task_menu = None;
                self.store.delete_task(id);
                Task::none()
            }
            Message::RestoreTask(id) => {
                self.task_menu = None;
                self.store.restore_task(id);
                Task::none()
            }
            Message::PurgeTask(id) => {
                self.task_menu = None;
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
                self.term_refocus();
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
                    for url in urls {
                        let (yt_page, direct) = auto_link_kind(&url);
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
                Task::perform(
                    rfd::AsyncFileDialog::new().pick_folder(),
                    |h| Message::FolderPicked(h.map(|h| h.path().to_path_buf())),
                )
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
                        Some(PickTarget::SettingsNotesDir) => {
                            self.settings_draft.notes_dir = s;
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
                self.proxy_port_text = if self.settings_draft.proxy_port == 0 { String::new() } else { self.settings_draft.proxy_port.to_string() };
                self.max_retries_text = self.settings_draft.max_retries.to_string();
                self.show_settings = true;
                Task::none()
            }
            Message::HideSettings => {
                self.show_settings = false;
                self.term_refocus();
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
            Message::KeychainSearch(v) => {
                self.keychain.search = v;
                Task::none()
            }
            Message::KeychainSetupPw(v) => {
                self.keychain.setup_pw = v;
                Task::none()
            }
            Message::KeychainSetupPw2(v) => {
                self.keychain.setup_pw2 = v;
                Task::none()
            }
            Message::KeychainSetupSubmit => {
                let pw = std::mem::take(&mut self.keychain.setup_pw);
                let pw2 = std::mem::take(&mut self.keychain.setup_pw2);
                if pw.chars().count() < 8 {
                    self.keychain.status = "主密码至少 8 位。".to_string();
                } else if pw != pw2 {
                    self.keychain.status = "两次输入的主密码不一致。".to_string();
                } else {
                    match Vault::create(&pw) {
                        Ok(vault) => {
                            self.keychain.vault = Some(vault);
                            self.keychain.status =
                                "钥匙串已启用并解锁。主密码忘记无法恢复，请妥善保管。".to_string();
                        }
                        Err(e) => self.keychain.status = format!("启用失败：{e}"),
                    }
                }
                Task::none()
            }
            Message::KeychainUnlockPw(v) => {
                self.keychain.unlock_pw = v;
                Task::none()
            }
            Message::KeychainUnlockSubmit => {
                let pw = std::mem::take(&mut self.keychain.unlock_pw);
                match Vault::unlock(&pw) {
                    Ok(vault) => {
                        self.keychain.vault = Some(vault);
                        self.keychain.status = "钥匙串已解锁。".to_string();
                    }
                    Err(e) => self.keychain.status = format!("解锁失败：{e}"),
                }
                Task::none()
            }
            Message::KeychainLock => {
                // 锁定 = 丢弃内存里的主密钥与凭据明文（Zeroizing 清理）。
                self.keychain.vault = None;
                self.keychain.form = None;
                self.keychain.status = "钥匙串已锁定。".to_string();
                Task::none()
            }
            Message::KeychainRefresh => {
                self.keychain.status = if self.keychain.vault.is_some() {
                    "已刷新（凭据在内存中，落盘即时加密保存）。".to_string()
                } else if keychain::vault_exists() {
                    "钥匙串已锁定，解锁后查看凭据。".to_string()
                } else {
                    "尚未设置主密码。".to_string()
                };
                Task::none()
            }
            Message::KeychainChangeOpen => {
                self.keychain.change_open = true;
                self.keychain.change_pw.clear();
                self.keychain.change_pw2.clear();
                Task::none()
            }
            Message::KeychainChangePw(v) => {
                self.keychain.change_pw = v;
                Task::none()
            }
            Message::KeychainChangePw2(v) => {
                self.keychain.change_pw2 = v;
                Task::none()
            }
            Message::KeychainChangeCancel => {
                self.keychain.change_open = false;
                self.keychain.change_pw.clear();
                self.keychain.change_pw2.clear();
                Task::none()
            }
            Message::KeychainChangeSubmit => {
                let pw = std::mem::take(&mut self.keychain.change_pw);
                let pw2 = std::mem::take(&mut self.keychain.change_pw2);
                if pw.chars().count() < 8 {
                    self.keychain.status = "新主密码至少 8 位。".to_string();
                } else if pw != pw2 {
                    self.keychain.status = "两次输入的新主密码不一致。".to_string();
                } else if let Some(vault) = &mut self.keychain.vault {
                    match vault.change_password(&pw) {
                        Ok(()) => {
                            self.keychain.change_open = false;
                            self.keychain.status = "主密码已修改，凭据已用新主密码重新加密。".to_string();
                        }
                        Err(e) => self.keychain.status = format!("修改失败：{e}"),
                    }
                }
                Task::none()
            }
            Message::CredNew => {
                if self.keychain.vault.is_some() {
                    self.keychain.form = Some(CredForm {
                        cred: Credential::new(),
                        is_new: true,
                        tab: 0,
                        show_password: false,
                        show_expect_password: false,
                        key_alg: 0,
                        key_content: text_editor::Content::new(),
                        error: String::new(),
                    });
                }
                Task::none()
            }
            Message::CredEdit(id) => {
                if let Some(cred) = self
                    .keychain
                    .vault
                    .as_ref()
                    .and_then(|v| v.credentials().iter().find(|c| c.id == id).cloned())
                {
                    let key_content = text_editor::Content::with_text(&cred.key_content);
                    self.keychain.form = Some(CredForm {
                        cred,
                        is_new: false,
                        tab: 0,
                        show_password: false,
                        show_expect_password: false,
                        key_alg: 0,
                        key_content,
                        error: String::new(),
                    });
                }
                Task::none()
            }
            Message::CredDeleteOpen(id) => {
                self.keychain.delete_target = Some(id);
                Task::none()
            }
            Message::CredDeleteCancel => {
                self.keychain.delete_target = None;
                Task::none()
            }
            Message::CredDeleteConfirm => {
                if let Some(id) = self.keychain.delete_target.take() {
                    if let Some(vault) = &mut self.keychain.vault {
                        match vault.remove(&id) {
                            Ok(()) => {
                                // 引用它的已保存主机改回手动填写。
                                let mut changed = false;
                                for h in &mut self.term.hosts {
                                    if h.credential_id == id {
                                        h.credential_id.clear();
                                        changed = true;
                                    }
                                }
                                if changed {
                                    self.term_save_hosts();
                                }
                                if self.term.ssh_form.credential_id == id {
                                    self.term.ssh_form.credential_id.clear();
                                }
                                self.keychain.status = "凭据已删除。".to_string();
                            }
                            Err(e) => self.keychain.status = format!("删除失败：{e}"),
                        }
                    }
                }
                Task::none()
            }
            Message::CredFormCancel => {
                self.keychain.form = None;
                Task::none()
            }
            Message::CredFormSave => {
                let mut error = String::new();
                if let Some(form) = &mut self.keychain.form {
                    form.cred.key_content = form.key_content.text();
                    if form.cred.name.trim().is_empty() {
                        error = "名称不能为空。".to_string();
                    } else if let Err(e) = keychain::validate_expect(&form.cred) {
                        error = e;
                        form.tab = 2;
                    }
                    form.error = error.clone();
                }
                if error.is_empty() {
                    if let Some(form) = self.keychain.form.take() {
                        if let Some(vault) = &mut self.keychain.vault {
                            match vault.upsert(form.cred) {
                                Ok(()) => {
                                    self.keychain.status = "凭据已加密保存。".to_string()
                                }
                                Err(e) => {
                                    self.keychain.status = format!("保存失败：{e}")
                                }
                            }
                        }
                    }
                }
                Task::none()
            }
            Message::CredTab(idx) => {
                if let Some(form) = &mut self.keychain.form {
                    form.tab = idx.min(2);
                }
                Task::none()
            }
            Message::CredField(name, v) => {
                if let Some(form) = &mut self.keychain.form {
                    let c = &mut form.cred;
                    match name {
                        "name" => c.name = v,
                        "username" => c.username = v,
                        "password" => c.password = v,
                        "key_username" => c.key_username = v,
                        "key_path" => c.key_path = v,
                        "key_passphrase" => c.key_passphrase = v,
                        "expect_username" => c.expect_username = v,
                        "expect_username_send" => c.expect_username_send = v,
                        "expect_password" => c.expect_password = v,
                        "expect_password_send" => c.expect_password_send = v,
                        _ => {}
                    }
                }
                Task::none()
            }
            Message::CredShowPassword => {
                if let Some(form) = &mut self.keychain.form {
                    form.show_password = !form.show_password;
                }
                Task::none()
            }
            Message::CredShowExpectPassword => {
                if let Some(form) = &mut self.keychain.form {
                    form.show_expect_password = !form.show_expect_password;
                }
                Task::none()
            }
            Message::CredKeyAlg(idx) => {
                if let Some(form) = &mut self.keychain.form {
                    form.key_alg = idx.min(3);
                }
                Task::none()
            }
            Message::CredGenerateKey => {
                // RSA 3072 生成要数秒，放后台任务不卡界面。
                if let Some(form) = &mut self.keychain.form {
                    form.error = "正在生成密钥…".to_string();
                    let alg = CRED_KEY_ALGS[form.key_alg.min(3)].1;
                    Task::perform(
                        async move { keychain::generate_keypair(alg) },
                        Message::CredGenerated,
                    )
                } else {
                    Task::none()
                }
            }
            Message::CredGenerated(result) => {
                let mut task = Task::none();
                if let Some(form) = &mut self.keychain.form {
                    match result {
                        Ok((private, public)) => {
                            form.key_content = text_editor::Content::with_text(&private);
                            form.cred.key_content = private;
                            form.error = "密钥已生成，私钥已填入表单，公钥已复制到剪贴板。保存凭据后私钥加密落盘。".to_string();
                            task = iced::clipboard::write(public);
                        }
                        Err(e) => form.error = format!("生成密钥失败：{e}"),
                    }
                }
                task
            }
            Message::CredKeyContentEdit(action) => {
                if let Some(form) = &mut self.keychain.form {
                    form.key_content.perform(action);
                }
                Task::none()
            }
            Message::CredPickKeyPath => Task::perform(
                rfd::AsyncFileDialog::new().pick_file(),
                |h| Message::CredKeyPathPicked(h.map(|h| h.path().to_path_buf())),
            ),
            Message::CredKeyPathPicked(path) => {
                if let (Some(p), Some(form)) = (path, &mut self.keychain.form) {
                    form.cred.key_path = p.to_string_lossy().to_string();
                }
                Task::none()
            }
            Message::TermSshCredential(id) => {
                self.term.ssh_form.credential_id = id;
                Task::none()
            }
            Message::SetNotesDir(v) => {
                self.settings_draft.notes_dir = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetUiFont(v) => {
                self.settings_draft.ui_font = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetNotesFont(v) => {
                self.settings_draft.notes_font = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetNotesCodeFont(v) => {
                self.settings_draft.notes_code_font = v;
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
            Message::SetTermTheme(dark, id) => {
                if dark {
                    self.settings_draft.term_theme_dark = id;
                } else {
                    self.settings_draft.term_theme_light = id;
                }
                self.apply_settings();
                Task::none()
            }
            Message::TermOptBool(key, v) => {
                let d = &mut self.settings_draft;
                match key {
                    "cursor_blink" => d.term_cursor_blink = v,
                    "same_text" => d.term_same_text_highlight = v,
                    "line_numbers" => d.term_line_numbers = v,
                    "timestamps" => d.term_timestamps = v,
                    "auto_log" => d.term_auto_log = v,
                    "auto_copy" => d.term_auto_copy = v,
                    "middle_paste" => d.term_middle_paste = v,
                    "right_paste" => d.term_right_paste = v,
                    "paste_image" => d.term_paste_image_upload = v,
                    "path_sync" => d.term_path_sync = v,
                    "autocomplete" => d.term_cmd_autocomplete = v,
                    "suggestion_popup" => d.term_suggestion_popup = v,
                    "record_history" => d.term_record_typed_history = v,
                    "multiline_confirm" => d.term_multiline_paste_confirm = v,
                    "dangerous_confirm" => d.term_dangerous_confirm = v,
                    "wheel_arrows" => d.term_wheel_arrows = v,
                    "notify_sound" => d.term_notify_sound = v,
                    _ => {}
                }
                self.apply_settings();
                Task::none()
            }
            Message::TermOptF32(key, v) => {
                match key {
                    "line_height" => {
                        self.settings_draft.term_line_height =
                            crate::term_logic::clamp_line_height(v)
                    }
                    "suggestion_opacity" => {
                        self.settings_draft.term_suggestion_opacity =
                            crate::term_logic::clamp_opacity(v)
                    }
                    _ => {}
                }
                self.apply_settings();
                Task::none()
            }
            Message::TermOptUsize(key, v) => {
                if key == "scrollback" {
                    self.settings_draft.term_scrollback =
                        crate::term_logic::clamp_scrollback(v);
                }
                self.apply_settings();
                Task::none()
            }
            Message::TermOptString(key, v) => {
                let d = &mut self.settings_draft;
                match key {
                    "theme_mode" => d.term_theme_mode = v,
                    "encoding" => {
                        if crate::term_logic::is_valid_encoding(&v) {
                            d.term_encoding = v;
                        }
                    }
                    "notify_timing" => d.term_notify_timing = v,
                    "default_shell" => d.term_default_shell = v,
                    _ => {}
                }
                self.apply_settings();
                Task::none()
            }
            Message::TermTestNotify => {
                self.term_system_notify("HapCD 测试通知", "终端系统通知工作正常。", true);
                Task::none()
            }
            Message::TermCopyCodexConfig => {
                return iced::clipboard::write(
                    "[tui]\nnotifications = true\nnotification_method = \"osc9\"\nnotification_condition = \"always\"\n"
                        .to_string(),
                );
            }
            Message::CustomShellAdd => {
                self.settings_draft.term_custom_shells.push(yt::CustomShell {
                    name: String::new(),
                    command: String::new(),
                });
                self.apply_settings();
                Task::none()
            }
            Message::CustomShellRemove(i) => {
                if i < self.settings_draft.term_custom_shells.len() {
                    self.settings_draft.term_custom_shells.remove(i);
                    self.apply_settings();
                }
                Task::none()
            }
            Message::CustomShellName(i, v) => {
                if let Some(c) = self.settings_draft.term_custom_shells.get_mut(i) {
                    c.name = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::CustomShellCommand(i, v) => {
                if let Some(c) = self.settings_draft.term_custom_shells.get_mut(i) {
                    c.command = crate::term_logic::resolve_app_executable(&v);
                    self.apply_settings();
                }
                Task::none()
            }
            Message::TermContextClose => {
                self.term_menu_event(MenuEvent::LeftPressOutside);
                // 点菜单外关菜单：那一下点在画布上，焦点回终端。
                self.term.compose.focused = false;
                self.term_set_focused(true);
                Task::none()
            }
            Message::TermContextAction(action) => {
                self.term_menu_event(MenuEvent::ItemClick);
                // 0.14.2：菜单动作后焦点回终端（查找自己转移焦点）。
                // 旧代码动作后不还焦点，点菜单项时画布先收到
                // 画布外左键按下发 Focus(false)，之后 accept_input
                // 又挡住点画布 refocus，终端假死。
                if action != "find" {
                    self.term.compose.focused = false;
                    self.term_set_focused(true);
                }
                match action {
                    "copy" => {
                        if let Some(session) = self.term.sessions.active() {
                            if let Some(text) = session.term.selection_text() {
                                return iced::clipboard::write(text);
                            }
                        }
                    }
                    "paste" => {
                        return iced::clipboard::read().map(Message::TermPasteClipboard);
                    }
                    "select_all" => {
                        if let Some(session) = self.term.sessions.active() {
                            let (cols, rows) = (session.term.cols(), session.term.rows());
                            session.term.selection_start(0, 0, 0);
                            session
                                .term
                                .selection_update(cols.saturating_sub(1) as usize, rows.saturating_sub(1) as usize);
                        }
                    }
                    "clear" => self.term_clear_screen(),
                    "reset_term" => {
                        if let Some(session) = self.term.sessions.active() {
                            let _ = session.handle.control.send(
                                crate::term::session::SessionControl::ResetTerminal,
                            );
                            // SSH 无本地 tty 可恢复：Ctrl-C 打断前台 + stty sane。
                            if session.kind == crate::term::sessions::TermSessionKind::Ssh {
                                let _ = session.handle.input.send(b"\x03stty sane\r".to_vec());
                            }
                        }
                    }
                    "find" => return self.update(Message::TermFindOpen),
                    _ => {}
                }
                Task::none()
            }
            // ---- 0.14.0 查找 ----
            Message::TermFindOpen => {
                self.term.find = Some(FindUi {
                    query: String::new(),
                    matches: Vec::new(),
                    current: None,
                });
                iced::widget::operation::focus(iced::widget::Id::new("term-find-input"))
            }
            Message::TermFindInput(q) => {
                self.term_find_refresh(q);
                Task::none()
            }
            Message::TermFindStep(forward) => {
                self.term_find_step(forward);
                Task::none()
            }
            Message::TermFindClose => {
                self.term.find = None;
                if let Some(session) = self.term.sessions.active() {
                    session.term.selection_clear();
                    session.term.scroll_to_bottom();
                }
                self.term_set_focused(true);
                Task::none()
            }
            Message::TermRecordToggle => {
                self.term_menu_event(MenuEvent::ItemClick);
                self.term_toggle_recording();
                self.term.compose.focused = false;
                self.term_set_focused(true);
                Task::none()
            }
            // ---- 0.14.0 撰写窗格 ----
            Message::ComposeToggle => {
                self.term.compose.open = !self.term.compose.open;
                if self.term.compose.open {
                    self.term.compose.focused = true;
                    self.compose_ensure_loaded();
                    self.term_apply_size();
                    return iced::widget::operation::focus(iced::widget::Id::new(
                        "compose-input",
                    ));
                }
                self.term.compose.focused = false;
                self.term_apply_size();
                self.term_set_focused(true);
                Task::none()
            }
            Message::ComposeEdit(action) => {
                self.compose_edit(action);
                Task::none()
            }
            Message::ComposeSend => {
                self.compose_send();
                Task::none()
            }
            Message::ComposeEnterKey(shift) => {
                if self.term.compose.open && self.term.compose.focused {
                    if shift {
                        self.term
                            .compose
                            .content
                            .perform(text_editor::Action::Edit(text_editor::Edit::Enter));
                    } else {
                        self.compose_send();
                    }
                }
                Task::none()
            }
            Message::ComposeHistoryKey(up) => {
                if self.term.compose.open && self.term.compose.focused {
                    self.compose_history_key(up);
                }
                Task::none()
            }
            Message::ComposeCtrlC => {
                self.term_send_bytes(vec![0x03]);
                Task::none()
            }
            Message::ComposeSnippetsToggle => {
                self.compose_ensure_loaded();
                self.term.compose.snippets_open = !self.term.compose.snippets_open;
                // 窗格高度变了，画布行数跟着重算。
                self.term_apply_size();
                Task::none()
            }
            Message::ComposeSnippetName(v) => {
                self.term.compose.snippet_name = v;
                Task::none()
            }
            Message::ComposeSnippetSave => {
                self.compose_snippet_save();
                Task::none()
            }
            Message::ComposeSnippetInsert(i) => {
                if let Some(snippet) = self.term.compose.snippets.get(i).cloned() {
                    let cur = self.term.compose.content.text();
                    let text = if cur.trim().is_empty() {
                        snippet.text.clone()
                    } else {
                        format!("{cur}\n{}", snippet.text)
                    };
                    self.term.compose.content = text_editor::Content::with_text(&text);
                    self.term.compose.hist_pos = None;
                    self.term.compose.status = format!("已插入片段「{}」", snippet.name);
                }
                Task::none()
            }
            Message::ComposeSnippetDelete(i) => {
                if i < self.term.compose.snippets.len() {
                    self.term.compose.snippets.remove(i);
                    self.compose_save_snippets();
                }
                Task::none()
            }
            // ---- 0.14.0 文件面板 ----
            Message::FilesToggle => {
                self.term.cmd_hist_open = false;
                let mut auth = self.store.auth.clone();
                auth.files_panel_open = !auth.files_panel_open;
                self.store.set_auth(auth);
                self.settings_draft.files_panel_open = self.store.auth.files_panel_open;
                if self.store.auth.files_panel_open {
                    self.files_rebind();
                }
                self.term_apply_size();
                // 开关按钮在画布外，点它画布已失焦；开关后焦点
                // 回终端（要操作面板再点面板即可）。
                self.term.compose.focused = false;
                self.term_set_focused(true);
                Task::none()
            }
            Message::CmdHistToggle => {
                self.term.cmd_hist_open = !self.term.cmd_hist_open;
                if self.term.cmd_hist_open {
                    self.cmd_hist_ensure_loaded();
                    // 与文件面板互斥（同槽位同宽）。
                    if self.store.auth.files_panel_open {
                        let mut auth = self.store.auth.clone();
                        auth.files_panel_open = false;
                        self.store.set_auth(auth);
                        self.settings_draft.files_panel_open = false;
                    }
                }
                self.term.cmd_hist_clear_confirm = false;
                self.term_apply_size();
                self.term.compose.focused = false;
                self.term_set_focused(true);
                Task::none()
            }
            Message::CmdHistQuery(q) => {
                self.term.cmd_hist_query = q;
                Task::none()
            }
            Message::CmdHistInsert(i) => {
                if let Some(e) = self.term.cmd_hist.get(i).cloned() {
                    self.term_send_bytes(e.cmd.into_bytes());
                    self.term_set_focused(true);
                }
                Task::none()
            }
            Message::CmdHistRun(i) => {
                if let Some(e) = self.term.cmd_hist.get(i).cloned() {
                    let mut bytes = e.cmd.clone().into_bytes();
                    bytes.push(b'\r');
                    self.term_send_bytes(bytes);
                    self.term_record_history(&e.cmd);
                    self.term_set_focused(true);
                }
                Task::none()
            }
            Message::CmdHistCopy(i) => {
                if let Some(e) = self.term.cmd_hist.get(i) {
                    return iced::clipboard::write(e.cmd.clone());
                }
                Task::none()
            }
            Message::CmdHistDelete(i) => {
                if i < self.term.cmd_hist.len() {
                    self.term.cmd_hist.remove(i);
                    self.cmd_hist_save();
                }
                Task::none()
            }
            Message::CmdHistClear => {
                self.term.cmd_hist_clear_confirm = true;
                Task::none()
            }
            Message::CmdHistClearConfirm => {
                self.term.cmd_hist.clear();
                self.term.cmd_hist_clear_confirm = false;
                self.cmd_hist_save();
                Task::none()
            }
            Message::FilesDragStart => {
                self.term.files.dragging = true;
                Task::none()
            }
            Message::FilesDragMove(x) => {
                if self.term.files.dragging {
                    // 面板贴右边缘：宽 = 窗口宽 - 光标 x - 右 padding。
                    let w = (self.term.window_size.width - x - PAGE_PADDING)
                        .clamp(220.0, 520.0);
                    let mut auth = self.store.auth.clone();
                    auth.files_panel_width = w;
                    self.store.set_auth(auth);
                    self.settings_draft.files_panel_width = w;
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::FilesSelect(i) => {
                self.term.files.selected = Some(i);
                self.term.files.ctx_row = None;
                Task::none()
            }
            Message::FilesOpen(i) => {
                self.files_open(i);
                Task::none()
            }
            Message::FilesUp => {
                self.files_navigate_up();
                Task::none()
            }
            Message::FilesBack => {
                self.files_history_nav(true);
                Task::none()
            }
            Message::FilesForward => {
                self.files_history_nav(false);
                Task::none()
            }
            Message::FilesHome => {
                self.files_go_home();
                Task::none()
            }
            Message::FilesRefresh => {
                self.files_refresh();
                Task::none()
            }
            Message::FilesShowHidden(show) => {
                let mut auth = self.store.auth.clone();
                auth.sftp_show_hidden = show;
                self.store.set_auth(auth);
                self.settings_draft.sftp_show_hidden = show;
                self.files_refresh();
                self.sftp_refresh_local();
                Task::none()
            }
            Message::FilesFollow(follow) => {
                let mut auth = self.store.auth.clone();
                auth.files_follow_cwd = follow;
                self.store.set_auth(auth);
                self.settings_draft.files_follow_cwd = follow;
                if follow {
                    self.files_follow_now();
                }
                Task::none()
            }
            Message::FilesSort(sort) => {
                if self.term.files.sort == sort {
                    self.term.files.descending = !self.term.files.descending;
                } else {
                    self.term.files.sort = sort;
                    self.term.files.descending = sort == PanelSort::Size;
                }
                self.files_resort();
                Task::none()
            }
            Message::FilesCursorMove(x, y) => {
                self.term.files.cursor = (x, y);
                Task::none()
            }
            Message::FilesCtxClose => {
                self.term.files.ctx_row = None;
                self.term.files.ctx_pos = None;
                Task::none()
            }
            Message::FilesCtx(i) => {
                self.term.files.selected = Some(i);
                if self.term.files.ctx_row == Some(i) {
                    self.term.files.ctx_row = None;
                    self.term.files.ctx_pos = None;
                } else {
                    self.term.files.ctx_row = Some(i);
                    self.term.files.ctx_pos = Some(self.term.files.cursor);
                }
                Task::none()
            }
            Message::FilesCtxAction(action) => {
                self.term.files.ctx_row = None;
                self.term.files.ctx_pos = None;
                match action {
                    "rename" => {
                        if let Some(entry) = self.files_selected_entry() {
                            self.term.files.rename_text = entry.name.clone();
                            self.term.files.rename_of = Some(entry.name);
                        }
                        Task::none()
                    }
                    "delete" => {
                        if let Some(entry) = self.files_selected_entry() {
                            self.term.files.delete_of = Some((entry.name, entry.is_dir));
                        }
                        Task::none()
                    }
                    "copy_path" => {
                        if let Some(path) = self.files_selected_path() {
                            return iced::clipboard::write(path);
                        }
                        Task::none()
                    }
                    "reveal" => {
                        if let Some(path) = self.files_selected_path() {
                            reveal_in_file_manager(std::path::Path::new(&path));
                        }
                        Task::none()
                    }
                    "open" => {
                        if let Some(i) = self.term.files.selected {
                            self.files_open(i);
                        }
                        Task::none()
                    }
                    _ => Task::none(),
                }
            }
            Message::FilesNewKind(kind) => {
                self.term.files.new_kind = kind;
                self.term.files.new_name.clear();
                Task::none()
            }
            Message::FilesNewName(v) => {
                self.term.files.new_name = v;
                Task::none()
            }
            Message::FilesNewSubmit => {
                self.files_new_submit();
                Task::none()
            }
            Message::FilesRenameText(v) => {
                self.term.files.rename_text = v;
                Task::none()
            }
            Message::FilesRenameSubmit => {
                self.files_rename_submit();
                Task::none()
            }
            Message::FilesRenameCancel => {
                self.term.files.rename_of = None;
                Task::none()
            }
            Message::FilesDeleteConfirm => {
                self.files_delete_confirm();
                Task::none()
            }
            Message::FilesDeleteCancel => {
                self.term.files.delete_of = None;
                Task::none()
            }
            Message::TermConfirmYes => {
                let was_compose =
                    matches!(self.term.confirm, Some(TermConfirm::Compose(..)));
                match self.term.confirm.take() {
                    Some(TermConfirm::MultilinePaste(text)) => {
                        self.term_paste_text(&text);
                    }
                    Some(TermConfirm::Dangerous(line, _)) => {
                        self.term_record_history(&line);
                        self.term_send_bytes(vec![b'\r']);
                        self.term.typed_line.clear();
                    }
                    Some(TermConfirm::Compose(text, _)) => {
                        self.compose_do_send(&text);
                    }
                    None => {}
                }
                if was_compose && self.term.compose.open {
                    self.term.compose.focused = true;
                    return iced::widget::operation::focus(iced::widget::Id::new(
                        "compose-input",
                    ));
                }
                self.term_refocus();
                Task::none()
            }
            Message::TermConfirmNo => {
                // 高危取消：Ctrl+U 清掉已键入行；多行粘贴取消：什么都不发。
                if matches!(self.term.confirm, Some(TermConfirm::Dangerous(..))) {
                    self.term_send_bytes(vec![0x15]);
                    self.term.typed_line.clear();
                }
                let was_compose =
                    matches!(self.term.confirm, Some(TermConfirm::Compose(..)));
                self.term.confirm = None;
                if was_compose && self.term.compose.open {
                    self.term.compose.focused = true;
                    return iced::widget::operation::focus(iced::widget::Id::new(
                        "compose-input",
                    ));
                }
                self.term_refocus();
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
                    note: String::new(),
                    notify: false,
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
            Message::KeywordNote(i, v) => {
                if let Some(rule) = self.settings_draft.keyword_rules.get_mut(i) {
                    rule.note = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::KeywordNotify(i, v) => {
                if let Some(rule) = self.settings_draft.keyword_rules.get_mut(i) {
                    rule.notify = v;
                    self.apply_settings();
                }
                Task::none()
            }
            Message::KeywordHandleEnter(row) => {
                self.keyword_hover = row;
                // 拖拽中光标进入哪行手柄，目标位就是哪行
                // （移动事件可能被控件捕获漏掉，hover 更可靠）。
                if let (Some(drag), Some(row)) = (&mut self.keyword_drag, row) {
                    drag.target = row;
                }
                Task::none()
            }
            Message::KeywordPress => {
                if self.keyword_drag.is_none() {
                    if let Some(i) = self.keyword_hover {
                        if i < self.settings_draft.keyword_rules.len() {
                            self.keyword_drag = Some(KeywordDrag {
                                from: i,
                                start_y: Some(self.keyword_cursor_y),
                                target: i,
                            });
                        }
                    }
                }
                Task::none()
            }
            Message::KeywordDragEnd => {
                self.keyword_drag_commit();
                Task::none()
            }
            Message::KeywordDragMove(y) => {
                self.keyword_cursor_y = y;
                let total = self.settings_draft.keyword_rules.len();
                if let Some(drag) = &mut self.keyword_drag {
                    let start = *drag.start_y.get_or_insert(y);
                    drag.target = keyword_drag_target(drag.from, y - start, total);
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
            Message::SetSftpDirectTransfer(v) => {
                self.settings_draft.sftp_direct_transfer = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpFolderMerge(v) => {
                self.settings_draft.sftp_folder_merge = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpFileOverwrite(v) => {
                self.settings_draft.sftp_file_overwrite = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpDefaultLocalDir(v) => {
                self.settings_draft.sftp_default_local_dir = v;
                self.apply_settings();
                // 立刻按新默认目录切本地栏（不存在回退家目录+提示）。
                self.sftp_apply_default_local_dir();
                Task::none()
            }
            Message::SetSftpEditorOpenMode(v) => {
                self.settings_draft.sftp_editor_open_mode = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpEditorDisplay(v) => {
                self.settings_draft.sftp_editor_display = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpExternalEditor(v) => {
                self.settings_draft.sftp_external_editor =
                    if v == "无偏好" { String::new() } else { v };
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpExternalAutoUpload(v) => {
                self.settings_draft.sftp_external_auto_upload = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpEditorCheckRemote(v) => {
                self.settings_draft.sftp_editor_check_remote = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetSftpEditorMaxMib(v) => {
                self.settings_draft.sftp_editor_max_mib = v.clamp(1, 1024);
                self.apply_settings();
                Task::none()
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
            // 1.0.58 统一代理：改完即时生效（引擎全局 + TG 字段同步，
            // TG 重连仍点它页面的「应用代理」）
            Message::SetProxyType(t) => {
                self.settings_draft.proxy_type = t;
                self.tg.proxy_url = self.settings_draft.tg_proxy_url();
                self.apply_settings();
                Task::none()
            }
            Message::SetProxyHost(h) => {
                self.settings_draft.proxy_host = h;
                self.tg.proxy_url = self.settings_draft.tg_proxy_url();
                self.apply_settings();
                Task::none()
            }
            Message::SetProxyPort(t) => {
                self.proxy_port_text = t.clone();
                self.settings_draft.proxy_port = t.trim().parse::<u16>().unwrap_or(0);
                self.tg.proxy_url = self.settings_draft.tg_proxy_url();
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
            Message::SetCookieStrategy(v) => {
                self.settings_draft.strategy = v;
                self.apply_settings();
                Task::none()
            }
            Message::SetCookieBrowser(v) => {
                self.settings_draft.browser = v;
                self.apply_settings();
                Task::none()
            }
            Message::TestYtdlp => {
                self.ytdlp_test_status = "测试中…".to_string();
                Task::perform(async { crate::yt::ytdlp_version() }, Message::YtdlpVersion)
            }
            Message::YtdlpVersion(v) => {
                self.ytdlp_test_status = format!("yt-dlp 版本：{v}");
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
                self.task_menu = None;
                // 文件不存在就明说（原来静默调 open -R，点了没反应像摆设）
                if std::path::Path::new(&path).exists() {
                    reveal_in_file_manager(std::path::Path::new(&path));
                } else {
                    self.store.log(format!("定位失败：文件不存在 {}", path));
                }
                Task::none()
            }
            // ---- 浏览器扩展（设置·下载子页，0.14.1 迁入） ----
            Message::ExtBrowser(idx) => {
                self.ext_browser = idx;
                Task::none()
            }
            Message::InstallExtension => {
                self.install_extension();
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
                    self.term_set_focused(true);
                }
                self.term_apply_size();
                Task::none()
            }
            Message::TermNewLocal => {
                // 只新增一个本地终端，不关已有的（0.3.0 多会话）。
                // spawn 失败（没有 PTY / 没有 shell）时报中文错。
                self.term_focus_leave_active();
                let (cols, rows) = self.term_size();
                let shell = self.term_default_shell_cmd();
                let spawned = match self.term.sessions.spawn_local_with(
                    cols as u32,
                    rows as u32,
                    shell.as_deref(),
                    None,
                ) {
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
                    self.term_focus_new_active();
                    self.term_tabs_scroll_one_tab()
                } else {
                    // 没建成：焦点还给原活动会话。
                    self.term_focus_new_active();
                    Task::none()
                }
            }
            Message::TermSessionSwitch(id) => {
                self.term.context_menu = None;
                if self.term.sessions.active_id != Some(id) {
                    self.term_focus_leave_active();
                }
                if self.term.sessions.switch(id) {
                    self.term_focus_new_active();
                }
                // 刚切出来的会话按当前窗口尺寸对齐一次格子（窗口可能
                // 在别的页签时变过，虽然 resize 事件一般已经对齐过）。
                let (cols, rows) = self.term_size();
                if let Some(session) = self.term.sessions.get_mut(id) {
                    session.term.resize(cols, rows);
                    // 1.0.8：切回来强制重发一次尺寸（不去重），让
                    // shell 按当前宽度重画提示符——布局变动后提示符
                    // 可能只剩尾段（Windows 实测截断）。ConPTY/SSH
                    // 收到同尺寸 resize 无害。
                    session.last_sent_size = Some((cols as u32, rows as u32));
                    let _ = session.handle.control.send(SessionControl::Resize {
                        cols: cols as u32,
                        rows: rows as u32,
                    });
                }
                // 文件面板开着时切了会话：SFTP 跟当前选中的 SSH 会话
                // 走，绑的不是这路就先断开、再对这路试着开一次。
                if self.term.sftp_panel_open && self.term.sftp.for_session != Some(id) {
                    self.sftp_shutdown();
                    self.sftp_maybe_open();
                }
                self.term.find = None;
                self.files_rebind();
                Task::none()
            }
            Message::TermSessionClose(id) => {
                self.term.context_menu = None;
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
            Message::TermSshRetry => {
                // 0.16.4 失败重试：关掉失败会话，按原参数（名字/主机/
                // 端口/用户/凭据引用）重新走连接表单逻辑。
                if let Some(active) = self.term.sessions.active_id {
                    if let Some(host) = self.term.ssh_retry.get(&active).cloned() {
                        self.term_close_session(active);
                        self.term.ssh_form.name = host.name;
                        self.term.ssh_form.host = host.host;
                        self.term.ssh_form.port = host.port.to_string();
                        self.term.ssh_form.user = host.user;
                        self.term.ssh_form.credential_id = host.credential_id;
                        self.term.ssh_form.password.clear();
                        self.term.ssh_form.key_path.clear();
                        self.term_ssh_connect();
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
                    self.term.ssh_form.credential_id = h.credential_id;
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
            Message::TermKey(key, modifiers, physical_key) => {
                // Cmd+B（macOS）/ Ctrl+B（Windows/Linux）先拦下来收放
                // 主机边栏，不往终端里发字符；只在终端页、没有任何弹窗
                // 打开时才响应。文本输入框有焦点时按键本来就被输入框
                // 吃掉、到不了这里（和下面转发给终端同一套机制），所以
                // 在搜索框 / 新建主机弹窗里按 Cmd+B 不会误触发。
                // 0.16.8 操作下拉 Esc 关闭。
                if self.task_menu.is_some()
                    && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                {
                    self.task_menu = None;
                    self.task_menu_pos = None;
                    return Task::none();
                }
                // 0.16.4 规则拖拽中 Esc 取消（顺序未提交，丢弃状态即可）。
                if self.keyword_drag.is_some()
                    && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                {
                    self.keyword_drag = None;
                    return Task::none();
                }
                if self.term.context_menu.is_some()
                    && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                {
                    self.term_menu_event(MenuEvent::Escape);
                    return Task::none();
                }
                if self.term.files.ctx_row.is_some()
                    && matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                {
                    self.term.files.ctx_row = None;
                    self.term.files.ctx_pos = None;
                    return Task::none();
                }
                // 0.14.0：Esc 先关查找条；⌘F 查找、⇧⌘E 撰写窗格、
                // ⇧⌘K 清屏（⌘K 仍是命令面板）。只在终端页。
                if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                    && self.term.find.is_some()
                {
                    return self.update(Message::TermFindClose);
                }
                if self.page == Page::Terminal
                    && modifiers.command()
                    && !modifiers.alt()
                    && !self.modal_open()
                {
                    use keyboard::key::{Code, Physical};
                    match physical_key {
                        Physical::Code(Code::KeyF) if !modifiers.shift() => {
                            return self.update(Message::TermFindOpen);
                        }
                        Physical::Code(Code::KeyE) if modifiers.shift() => {
                            return self.update(Message::ComposeToggle);
                        }
                        Physical::Code(Code::KeyK) if modifiers.shift() => {
                            self.term_clear_screen();
                            return Task::none();
                        }
                        _ => {}
                    }
                }
                let modal_open = self.modal_open();
                // 守卫收窄（0.9.5）：这条订阅路径只剩应用级键。命令面板
                // 开着时只吞其专属键（Esc 关面板，其余应用快捷键不穿透
                // 覆盖层）；字符键由面板输入框收、根本到不了这里，终端
                // 按键画布在覆盖层期间不捕获，所以不存在「守卫吞终端键」
                // ——关掉面板后焦点还在终端，接着打即可。
                if self.palette_open {
                    if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape)) {
                        self.palette_open = false;
                        self.term_refocus();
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
                        self.term_refocus();
                    }
                    return Task::none();
                }
                // ⌘K/⌘N/⌘V/⌘T/⌘S/⌘1-6：阻塞弹窗（SSH 提问/SFTP 提问）开着时不响应。
                // 焦点守卫靠 keyboard::listen() 的 Ignored 语义：文本输入框
                // （含 text_editor）有焦点时按键被输入框吃掉、到不了这里，
                // 所以 ⌘V 在搜索框/TG 登录字段/新建表单里仍是原生粘贴，
                // ? 在输入框里仍是正常输入。
                let blocking = self.term.prompt.is_some() || self.term.sftp.question.is_some();
                if !blocking && modifiers.command() && !modifiers.alt() {
                    use keyboard::key::Code;
                    let code = shell_shortcut_code(&key, physical_key);
                    if code.is_some() {
                        self.term.context_menu = None;
                    }
                    match code {
                        Some(Code::KeyK) => {
                            self.palette_open = true;
                            self.palette_query.clear();
                            return iced::widget::operation::focus(
                                iced::widget::Id::new("palette-input"),
                            );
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
                            self.term_ensure_hosts();
                            self.term_apply_size();
                            return self.update(Message::TermNewLocal);
                        }
                        Some(Code::KeyC) => {
                            // ⌘C（macOS）复制终端选区；无选区不做事
                            //（绝不发 SIGINT）。非 macOS Ctrl+C 已在
                            // 画布捕获进 shell，到不了这里。
                            if self.page == Page::Terminal && self.term.focused {
                                if let Some(text) = self
                                    .term
                                    .sessions
                                    .active()
                                    .and_then(|s| s.term.selection_text())
                                {
                                    return iced::clipboard::write(text);
                                }
                            }
                            // 笔记渲染面 ⌘C：画布字符选区优先，旧整行兜底。
                            if self.page == Page::Notes && !self.notes.source_mode {
                                let (lo, hi) = self.notes_canvas_sel();
                                if lo < hi {
                                    let text = self.notes.content.text();
                                    return iced::clipboard::write(
                                        text[lo..hi].to_string());
                                }
                                if let Some(text) = self.notes_rendered_sel_text() {
                                    return iced::clipboard::write(text);
                                }
                            }
                            return Task::none();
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
                                return iced::clipboard::read()
                                    .map(Message::TermPasteClipboard);
                            }
                            return iced::clipboard::read().map(Message::PasteClipboard);
                        }
                        // rail：⌘1 终端、⌘2 笔记、⌘3 钥匙串、⌘4 下载；
                        // 1.0.53 去活动，文件传输面板由 ⌘6 顺延回 ⌘5。
                        Some(Code::Digit1) => {
                            self.page = Page::Terminal;
                            self.term_ensure_hosts();
                            self.term_ensure_local();
                            self.term_apply_size();
                            self.term_set_focused(true);
                            return Task::none();
                        }
                        Some(Code::Digit2) => {
                            if self.page == Page::Terminal {
                                self.term_set_focused(false);
                            }
                            self.page = Page::Notes;
                            self.notes_ensure();
                            return Task::none();
                        }
                        Some(Code::Digit3) => {
                            if self.page == Page::Terminal {
                                self.term_set_focused(false);
                            }
                            self.page = Page::Keychain;
                            return Task::none();
                        }
                        Some(Code::Digit4) => {
                            if self.page == Page::Terminal {
                                self.term_set_focused(false);
                            }
                            self.page = Page::Tasks;
                            return Task::none();
                        }
                        Some(Code::Digit5) => {
                            // 文件传输面板开关（1.0.53 活动去除后 ⌘5）：
                            // 不在终端页先切过去并展开；在终端页点一下
                            // 放出、再点关掉（与顶栏文件夹键同一动作）。
                            if self.page != Page::Terminal {
                                self.open_sftp_panel();
                            } else {
                                return self.update(Message::TermSftpToggle);
                            }
                            return Task::none();
                        }
                        Some(Code::KeyS) => {
                            // ⌘S 保存笔记（只在笔记页；终端里 Ctrl+S
                            // 是 XOFF 流控，画布已放行到这里也不能抢）。
                            if self.page == Page::Notes && !modal_open {
                                self.notes_save();
                            }
                            return Task::none();
                        }
                        _ => {}
                    }
                }
                // 0.9.2「?」速查：弹窗开着或终端画布聚焦时不触发
                //（终端里 ? 要正常打进 shell；输入框聚焦时按键到不了这里）。
                if !blocking
                    && !modal_open
                    && term_input_decision(
                        self.page == Page::Terminal,
                        self.overlay_open(),
                        self.term.focused,
                    ) != TermInputDecision::Forward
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
                // 1.0.47: Windows 最小化/遮挡恢复时可能先报异常小尺寸，
                // 照单全收会把网格缩到几列、提示符 reflow 只剩尾段
                // ('ams\HapCD>')，恢复后也回不来。异常小尺寸直接忽略，
                // 等真尺寸事件。
                if size.width < 320.0 || size.height < 240.0 {
                    return Task::none();
                }
                if self.term.window_size != size {
                    self.term.window_size = size;
                    // 窗口尺寸一变就重算 PTY（TermState::resize 尺寸没变时
                    // 是空操作，会话那边收到重复 Resize 也无害）。
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::WindowFocusRegained => {
                // 1.0.42：切回窗口强制全量重绘。每个会话 bump 重绘
                // 版本清画布缓存（网格/回滚不动），并清掉尺寸去重
                // 记录后重发 PTY 尺寸——同 1.0.8 切会话的修法，
                // ConPTY/shell 收到 resize 会按当前宽度重画提示符，
                // 截断的尾段和错位游标随之恢复。新开标签正常、
                // 旧标签白屏正是缓存失效而非会话坏了。
                // 1.0.47 深修：1.0.42 在焦点恢复时清 last_sent_size
                // 重发同尺寸 PTY resize，ConPTY 收到同尺寸 resize 会
                // 整屏重绘/清屏，cmd 只重画提示符尾段——切回变异
                // 反而被这一步触发/放大。焦点恢复只重绘画布，绝不
                // 碰 PTY 尺寸；且 wgpu surface 刚恢复时首帧可能被丢，
                // 连排 12 帧（TermTick 16ms）强制重绘兜底。
                for session in self.term.sessions.sessions.iter_mut() {
                    session.term.force_redraw();
                }
                self.term.focus_redraw_frames = 12;
                Task::none()
            }
            // ---- SFTP 双栏 ----
            Message::SftpOpen => {
                self.sftp_maybe_open();
                Task::none()
            }
            Message::SftpStandaloneConnect => {
                // 1.0.27：本地终端里敲 ssh 是外部进程，HapCD 拿不到
                // 那条连接，SFTP 绑不上。面板内直接按表单连接：新开
                // 一路 HapCD SSH 标签（凭据/提问/记主机全走原流程），
                // 面板保持展开，连上后 became_connected 自动开 SFTP。
                self.term.sftp_panel_open = true;
                self.term.sftp.notice = "正在连接，连上后自动打开 SFTP…".to_string();
                self.term_ssh_connect();
                self.term_apply_size();
                self.term_tabs_scroll_one_tab()
            }
            Message::SftpSavedConnect(i) => {
                self.term.sftp_panel_open = true;
                self.term.selected_host = Some(i);
                if let Some(h) = self.term.hosts.get(i).cloned() {
                    self.term.ssh_form.name = h.name;
                    self.term.ssh_form.host = h.host;
                    self.term.ssh_form.port = h.port.to_string();
                    self.term.ssh_form.user = h.user;
                    self.term.ssh_form.credential_id = h.credential_id;
                    self.term.ssh_form.password.clear();
                    self.term.sftp.notice = "正在连接，连上后自动打开 SFTP…".to_string();
                    self.term_ssh_connect();
                    self.term_apply_size();
                    self.term_tabs_scroll_one_tab()
                } else {
                    Task::none()
                }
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
                            self.term.sftp.remote_dir = path.clone();
                            self.term.sftp.remote_selected = None;
                            self.sftp_spawn_list();
                            self.term_path_sync_cd(&path);
                        }
                    }
                }
                Task::none()
            }
            Message::SftpRemoteUp => {
                if let Ok(parent) = remote_parent(&self.term.sftp.remote_dir.clone()) {
                    if parent != self.term.sftp.remote_dir {
                        self.term.sftp.remote_dir = parent.clone();
                        self.term.sftp.remote_selected = None;
                        self.sftp_spawn_list();
                        self.term_path_sync_cd(&parent);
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
            Message::SftpRemoteOpen(i) => {
                self.term.sftp.remote_selected = Some(i);
                self.sftp_remote_open_selected();
                Task::none()
            }
            Message::SftpEditBuiltin => {
                self.sftp_edit_selected(false);
                Task::none()
            }
            Message::SftpEditExternal => {
                self.sftp_edit_selected(true);
                Task::none()
            }
            Message::SftpEditorAction(action) => {
                if let Some(editor) = &mut self.term.sftp.editor {
                    let is_edit = action.is_edit();
                    editor.content.perform(action);
                    if is_edit {
                        editor.dirty = true;
                        editor.status = "未保存".to_string();
                    }
                }
                Task::none()
            }
            Message::SftpEditorSave => {
                self.sftp_editor_save(false);
                Task::none()
            }
            Message::SftpEditorSaveForce => {
                self.sftp_editor_save(true);
                Task::none()
            }
            Message::SftpEditorClose => {
                self.term.sftp.editor = None;
                Task::none()
            }
            Message::SftpExternalUploadForce => {
                if let Some((remote, temp)) = self.term.sftp.external_confirm.take() {
                    self.sftp_external_upload(&remote, &temp, true);
                }
                Task::none()
            }
            Message::SftpExternalUploadCancel => {
                self.term.sftp.external_confirm = None;
                self.term.sftp.notice = "已取消上传，远程文件未改动。".to_string();
                Task::none()
            }
            Message::SftpCopyToOpen => {
                self.term.sftp.copy_to_open = true;
                Task::none()
            }
            Message::SftpCopyToCancel => {
                self.term.sftp.copy_to_open = false;
                Task::none()
            }
            Message::SftpCopyToSession(id) => {
                self.term.sftp.copy_to_open = false;
                self.sftp_copy_to_session(id);
                Task::none()
            }
            // ---- 笔记（0.11.0） ----
            Message::NoteSelect(file) => {
                self.notes_select(&file);
                Task::none()
            }
            Message::NoteNew => {
                self.notes_flush();
                match notes::create_note(&self.notes_dir_path()) {
                    Ok(file) => {
                        self.notes_reload();
                        self.notes_select(&file);
                    }
                    Err(e) => self.notes.status = format!("新建失败：{e}"),
                }
                Task::none()
            }
            Message::NoteRefresh => {
                self.notes_flush();
                self.notes_reload();
                // 当前笔记被外部删掉时切到第一篇（或空态）。
                if let Some(sel) = self.notes.selected.clone() {
                    if !self.notes.notes.iter().any(|n| n.file_name == sel) {
                        self.notes.selected = None;
                        if let Some(first) = self.notes.notes.first().map(|n| n.file_name.clone())
                        {
                            self.notes_select(&first);
                        } else {
                            self.notes.content = text_editor::Content::new();
                            self.notes.saved_text = String::new();
                        }
                    } else {
                        // 外部改过内容：重新读入（本地未保存的已在上面落盘）。
                        self.notes_select(&sel);
                    }
                }
                Task::none()
            }
            Message::NoteSearch(q) => {
                self.notes.search = q;
                Task::none()
            }
            Message::NoteEditorAction(action) => {
                // 1.0.31 滚轮修复：编辑器高度撑满全文、滚动在外层
                // scrollable，但 text_editor 会捕获滚轮发 Action::Scroll
                // 并吞掉事件，外层收不到——此前滚轮/中键在编辑器上
                // 不滚动。把行数换算成像素转交外层 scrollable。
                if let text_editor::Action::Scroll { lines } = action {
                    return iced::widget::operation::scroll_by(
                        "note-scroll",
                        iced::widget::scrollable::AbsoluteOffset {
                            x: 0.0,
                            y: lines as f32 * NOTE_LINE_H,
                        },
                    );
                }
                // 1.0.31 拖选边缘：记下拖动点（编辑器坐标，已扣
                // padding；内容坐标 = y+28 顶部内边距），进视口
                // 上下边缘带就挂自动滚动（tick 里滚动+延伸选区）。
                match &action {
                    text_editor::Action::Drag(point) => {
                        self.notes.drag_point = Some(*point);
                        self.notes.drag_edge_dir = note_edge_dir(
                            point.y + 28.0,
                            self.notes.scroll_y,
                            self.notes.viewport_h,
                        );
                    }
                    text_editor::Action::Click(_) => {
                        self.notes.drag_point = None;
                        self.notes.drag_edge_dir = 0;
                    }
                    _ => {}
                }
                let is_edit = matches!(action, text_editor::Action::Edit(_));
                if is_edit {
                    // 撤销快照按停顿合并：连续打字不逐字入栈。
                    let coalesce = self.notes.last_edit
                        .map(|t| t.elapsed() < Duration::from_millis(800))
                        .unwrap_or(false);
                    if !coalesce {
                        let cur = self.notes.content.text();
                        if self.notes.undo_stack.last() != Some(&cur) {
                            self.notes.undo_stack.push(cur);
                            if self.notes.undo_stack.len() > 100 { self.notes.undo_stack.remove(0); }
                        }
                        self.notes.redo_stack.clear();
                    }
                }
                self.notes.content.perform(action);
                if is_edit {
                    self.notes.last_edit = Some(Instant::now());
                    self.notes.status = "保存中…".to_string();
                }
                Task::none()
            }
            Message::NoteScrollViewport(viewport) => {
                self.notes.scroll_y = viewport.absolute_offset().y;
                self.notes.viewport_y = viewport.bounds().y;
                self.notes.viewport_h = viewport.bounds().height;
                self.notes.content_h = viewport.content_bounds().height;
                Task::none()
            }
            Message::NoteMouseMove(x, y) => {
                self.notes.mouse_x = x;
                self.notes.mouse_y = y;
                // 1.0.34 拖动判定横竖对称（欧氏距离）：此前只看
                // 纵向 >6px，单行内左上→右下横拖不算拖动，选区
                // 不更新、松手被清（失录）且段点击误触发切段卡住；
                // 右下→左上纵向分量大反而好选——方向不对称根源。
                if let (Some(px), Some(py)) = (self.notes.press_x, self.notes.press_y) {
                    if note_drag_exceeded(x - px, y - py) {
                        self.notes.press_dragged = true;
                    }
                }
                // 1.0.33 渲染面拖选：鼠标进视口上下边缘带挂自动滚动。
                if self.notes.sel_dragging && self.notes.press_dragged {
                    let line = self.notes_line_at_mouse(y);
                    if let Some((anchor, cur)) = self.notes.rendered_sel {
                        if cur != line {
                            self.notes.rendered_sel = Some((anchor, line));
                        }
                    }
                }
                if !self.notes.source_mode
                    && self.notes.press_y.is_some()
                    && (self.notes.rendered_edit.is_some() || self.notes.sel_dragging || self.notes.canvas_dragging)
                    && self.notes.viewport_h > 0.0
                {
                    let top = self.notes.viewport_y;
                    let bottom = top + self.notes.viewport_h;
                    self.notes.drag_edge_dir = if y < top + NOTE_EDGE_MARGIN { -1 }
                        else if y > bottom - NOTE_EDGE_MARGIN { 1 } else { 0 };
                }
                if let Some(anchor) = self.notes.middle_anchor {
                    self.notes.middle_vel = note_middle_velocity(y, anchor);
                }
                Task::none()
            }
            Message::NoteMouseMiddle => {
                // 中键再按一次停；左键按下也停（见 NoteMouseLeftPress）。
                if self.notes.middle_anchor.is_some() {
                    self.notes.middle_anchor = None;
                    self.notes.middle_vel = 0.0;
                } else {
                    self.notes.middle_anchor = Some(self.notes.mouse_y);
                    self.notes.middle_vel = 0.0;
                }
                Task::none()
            }
            Message::NoteMouseLeftPress => {
                self.notes.middle_anchor = None;
                self.notes.middle_vel = 0.0;
                self.notes.press_y = Some(self.notes.mouse_y);
                self.notes.press_x = Some(self.notes.mouse_x);
                self.notes.press_dragged = false;
                // 1.0.33 渲染面按下（非编辑段内）：起跨段选区层；
                // 单击未拖动时松手清除、照常点段进编辑。
                if self.page == Page::Notes && !self.notes.source_mode
                    && self.notes.viewport_h > 0.0
                    && self.notes.mouse_y >= self.notes.viewport_y
                    && self.notes.mouse_y <= self.notes.viewport_y + self.notes.viewport_h
                {
                    let line = self.notes_line_at_mouse(self.notes.mouse_y);
                    let in_edit = self.notes.rendered_edit.as_ref()
                        .map(|e| line >= e.line && line < e.line + e.span)
                        .unwrap_or(false);
                    if !in_edit && self.notes.canvas_dragging {
                        // 1.0.36 画布接管拖选，旧整行选区层不再起拖
                        let _ = line;
                    }
                }
                Task::none()
            }
            Message::NoteMouseLeftRelease => {
                self.notes.drag_point = None;
                self.notes.drag_edge_dir = 0;
                if self.notes.press_dragged && !self.notes.source_mode {
                    self.notes.suppress_rendered_click_until =
                        Some(Instant::now() + Duration::from_millis(400));
                }
                if self.notes.sel_dragging && !self.notes.press_dragged {
                    self.notes.rendered_sel = None;
                }
                self.notes.sel_dragging = false;
                self.notes.press_y = None;
                self.notes.press_x = None;
                self.notes.press_dragged = false;
                Task::none()
            }
            Message::NoteAutoScrollTick => {
                let id = if self.notes.source_mode { "note-scroll" } else { "note-scroll-rendered" };
                if self.notes.drag_edge_dir != 0 && !self.notes.source_mode {
                    // 1.0.33 渲染面拖选翻页（此前只源码面有，渲染面
                    // 拖到边缘不翻页、松手还误切段）：平滑滚动渲染
                    // 面，段选区随之延伸，选到段尾/段首自动扩段
                    // 跨段继续选。
                    let dir = self.notes.drag_edge_dir;
                    let at_top = dir < 0 && self.notes.scroll_y <= 0.0;
                    let at_bottom = dir > 0 && self.notes.content_h > 0.0
                        && self.notes.scroll_y + self.notes.viewport_h >= self.notes.content_h - 1.0;
                    if at_top || at_bottom {
                        self.notes.drag_edge_dir = 0;
                        return Task::none();
                    }
                    let dy = dir as f32 * 18.0;
                    if let Some(point) = &mut self.notes.drag_point {
                        point.y += dy;
                    }
                    if self.notes.canvas_dragging {
                        // 1.0.36 画布拖选边缘滚动：滚动后按鼠标
                        // 位置重新命中，字符选区随翻页延伸。
                        self.notes.scroll_y = (self.notes.scroll_y + dy).max(0.0);
                        let lay = self.notes_canvas_layout();
                        let (bx, _by, bw) = self.notes.canvas_bounds;
                        let ox = ((bw - (note_canvas::TEXT_WIDTH
                            + note_canvas::PAD_X * 2.0)) / 2.0).max(0.0)
                            + note_canvas::PAD_X;
                        let offset = note_canvas::hit_test(
                            &lay,
                            self.notes.mouse_x - bx - ox,
                            self.notes.scroll_y
                                + (self.notes.mouse_y - self.notes.viewport_y)
                                - note_canvas::PAD_Y,
                        );
                        self.notes.canvas_cursor = offset;
                    } else if self.notes.sel_dragging {
                        // 滚动后鼠标下内容行变了，选区当前行随之延伸。
                        self.notes.scroll_y = (self.notes.scroll_y + dy).max(0.0);
                        let line = self.notes_line_at_mouse(self.notes.mouse_y);
                        if let Some((anchor, _)) = self.notes.rendered_sel {
                            self.notes.rendered_sel = Some((anchor, line));
                        }
                    } else {
                        self.notes_extend_rendered_drag(dir);
                    }
                    return iced::widget::operation::scroll_by(
                        id,
                        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: dy },
                    );
                }
                if self.notes.drag_edge_dir != 0 && self.notes.source_mode {
                    let dir = self.notes.drag_edge_dir;
                    // 到顶/到底停（content_h 未知时不判底）。
                    let at_top = dir < 0 && self.notes.scroll_y <= 0.0;
                    let at_bottom = dir > 0 && self.notes.content_h > 0.0
                        && self.notes.scroll_y + self.notes.viewport_h >= self.notes.content_h - 1.0;
                    if at_top || at_bottom {
                        self.notes.drag_edge_dir = 0;
                        return Task::none();
                    }
                    let dy = dir as f32 * 18.0;
                    // 鼠标窗口位置不动、内容上移：拖动点内容坐标
                    // 同步 +dy 并重发 Drag，选区随滚动延伸翻页。
                    if let Some(point) = &mut self.notes.drag_point {
                        point.y += dy;
                        let point = *point;
                        self.notes.content.perform(text_editor::Action::Drag(point));
                    }
                    return iced::widget::operation::scroll_by(
                        id,
                        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: dy },
                    );
                }
                if self.notes.middle_anchor.is_some() && self.notes.middle_vel != 0.0 {
                    return iced::widget::operation::scroll_by(
                        id,
                        iced::widget::scrollable::AbsoluteOffset {
                            x: 0.0,
                            y: self.notes.middle_vel,
                        },
                    );
                }
                Task::none()
            }
            Message::NoteOutlineToggle => {
                let mut auth = self.store.auth.clone();
                auth.notes_outline_open = !auth.notes_outline_open;
                self.store.set_auth(auth);
                Task::none()
            }
            Message::NoteOutlineJump(line) => self.notes_outline_jump(line),
            Message::NoteRenameOpen(file) => {
                self.notes.rename_text = self
                    .notes
                    .notes
                    .iter()
                    .find(|n| n.file_name == file)
                    .map(|n| n.title.clone())
                    .unwrap_or_default();
                self.notes.rename_target = Some(file);
                iced::widget::operation::focus(iced::widget::Id::new("note-rename-input"))
            }
            Message::NoteRenameText(t) => {
                self.notes.rename_text = t;
                Task::none()
            }
            Message::NoteRenameSubmit => {
                if let Some(old) = self.notes.rename_target.take() {
                    self.notes_flush();
                    match notes::rename_note(&self.notes_dir_path(), &old, &self.notes.rename_text) {
                        Ok(new_file) => {
                            let was_selected = self.notes.selected.as_deref() == Some(&old);
                            self.notes_reload();
                            if was_selected {
                                self.notes.selected = Some(new_file);
                            }
                            self.notes.status = "已保存".to_string();
                        }
                        Err(e) => self.notes.status = e,
                    }
                }
                Task::none()
            }
            Message::NoteRenameCancel => {
                self.notes.rename_target = None;
                Task::none()
            }
            Message::NoteDeleteOpen(file) => {
                self.notes.delete_target = Some(file);
                Task::none()
            }
            Message::NoteDeleteConfirm => {
                if let Some(file) = self.notes.delete_target.take() {
                    match notes::delete_note(&self.notes_dir_path(), &file) {
                        Ok(()) => {
                            let was_selected = self.notes.selected.as_deref() == Some(&file);
                            self.notes_reload();
                            if was_selected {
                                self.notes.selected = None;
                                self.notes.content = text_editor::Content::new();
                                self.notes.saved_text = String::new();
                                self.notes.last_edit = None;
                                if let Some(first) =
                                    self.notes.notes.first().map(|n| n.file_name.clone())
                                {
                                    self.notes_select(&first);
                                }
                            }
                            self.notes.status = "已保存".to_string();
                        }
                        Err(e) => self.notes.status = format!("删除失败：{e}"),
                    }
                }
                Task::none()
            }
            Message::NoteDeleteCancel => {
                self.notes.delete_target = None;
                Task::none()
            }
            // 1.0.32 WPS：源码面工具栏置灰禁用（只留查找）；
            // 渲染面工具栏可用且不进源码（原地编辑段上生效）。
            Message::NoteToolbar(act) => {
                if !self.notes.source_mode {
                    self.notes_toolbar(act);
                }
                Task::none()
            }
            Message::NoteRenderedEditAction(action) => self.notes_rendered_edit_action(action),
            Message::NoteInsertToggle => {
                if !self.notes.source_mode {
                    self.notes.insert_open = !self.notes.insert_open;
                    self.notes.color_open = false;
                }
                Task::none()
            }
            Message::NoteColorToggle => {
                if !self.notes.source_mode {
                    self.notes.color_open = !self.notes.color_open;
                    self.notes.insert_open = false;
                }
                Task::none()
            }
            Message::NoteColorPick(is_bg, hex) => {
                self.notes.color_open = false;
                if !self.notes.source_mode {
                    match hex {
                        Some(hex) => {
                            let prop = if is_bg { "background-color" } else { "color" };
                            let pre = format!("<span style=\"{prop}:{hex}\">");
                            let placeholder = if is_bg { "背景色" } else { "字体颜色" };
                            self.notes_wrap_rendered(&pre, "</span>", placeholder);
                        }
                        None => self.notes_strip_colors(),
                    }
                }
                Task::none()
            }
            Message::NoteHighlightPick => {
                self.notes.color_open = false;
                if !self.notes.source_mode {
                    self.notes_wrap_rendered("==", "==", "高亮");
                }
                Task::none()
            }
            Message::NoteInsert(act) => {
                if self.notes.source_mode {
                    self.notes.insert_open = false;
                    self.notes.color_open = false;
                    return Task::none();
                }
                self.notes.insert_open = false;
                if act == "image" {
                    Task::perform(
                        rfd::AsyncFileDialog::new()
                            .add_filter("图片", &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
                            .pick_file(),
                        |h| Message::NoteImagePicked(h.map(|h| h.path().to_path_buf())),
                    )
                } else {
                    self.notes_toolbar(act);
                    Task::none()
                }
            }
            Message::NoteImagePicked(path) => {
                if let Some(src) = path {
                    match notes::import_image_asset(&self.notes_dir_path(), &src) {
                        Ok(md) => self.notes_insert_after_current(&md),
                        Err(e) => self.notes.status = format!("插入图片失败：{e}"),
                    }
                }
                Task::none()
            }
            Message::NoteStyle(v) => {
                if self.notes.source_mode { return Task::none(); }
                let level = match v.as_str() { "H1"=>1,"H2"=>2,"H3"=>3,"H4"=>4,"H5"=>5,"H6"=>6,_=>0 };
                let line = self.notes.rendered_edit.as_ref().map(|e| e.line)
                    .unwrap_or_else(|| {
                        let text = self.notes.content.text();
                        text[..note_canvas::snap_boundary(&text, self.notes.canvas_cursor)]
                            .matches('\n').count()
                    });
                let out = notes::set_heading_line(&self.notes.content.text(), line, level);
                self.notes_apply(out);
                self.notes_refresh_rendered_edit();
                Task::none()
            }
            Message::NoteModeToggle => {
                self.notes.rendered_edit = None;
                self.notes.source_mode = !self.notes.source_mode;
                if self.notes.source_mode {
                    self.notes.insert_open = false;
                    self.notes.color_open = false;
                    // 画布光标同步到源码编辑器
                    let text = self.notes.content.text();
                    let cur = note_canvas::snap_boundary(&text, self.notes.canvas_cursor);
                    let line = text[..cur].matches('\n').count();
                    // 1.0.56 column 是行内字节偏移（cosmic index），
                    // 不是字符数：填字符数中文行光标落字中间，
                    // 段内 Paste 插入 split_off 断言崩（按 U 崩溃）。
                    let col = text[..cur].rsplit('\n').next()
                        .map(|s| s.len()).unwrap_or(0);
                    self.notes.content.move_to(text_editor::Cursor {
                        position: text_editor::Position { line, column: col },
                        selection: None,
                    });
                } else {
                    // 源码光标同步回画布
                    let text = self.notes.content.text();
                    let pos = self.notes.content.cursor().position;
                    let mut offset = 0usize;
                    for (i, l) in text.split('\n').enumerate() {
                        if i == pos.line {
                            offset += note_canvas::snap_boundary(l, pos.column);
                            break;
                        }
                        offset += l.len() + 1;
                    }
                    self.notes.canvas_cursor = offset.min(text.len());
                    self.notes.canvas_anchor = None;
                }
                Task::none()
            }
            Message::NoteWordPopup => { self.notes.word_popup = !self.notes.word_popup; Task::none() }
            Message::NoteGuideToggle => { self.notes.guide_open = !self.notes.guide_open; Task::none() }
            Message::NoteFocusToggle => { self.notes.focus_mode = !self.notes.focus_mode; Task::none() }
            Message::NoteThemeCycle => { self.notes.theme_idx = (self.notes.theme_idx + 1) % 4; Task::none() }
            Message::NoteFindTab(r) => { self.notes.find_replace_tab = r; Task::none() }
            Message::NoteReplaceNext => {
                self.notes.rendered_edit = None;
                let (out, ok) = notes::replace_next(&self.notes.content.text(), &self.notes.find_text.clone(), &self.notes.replace_text.clone());
                if ok { self.notes_apply(out); }
                self.notes.status = if ok { "已替换 1 处".into() } else { "未找到".into() };
                Task::none()
            }
            Message::NoteRenderedClick(line) => {
                if self.notes.suppress_rendered_click_until
                    .map(|t| Instant::now() < t).unwrap_or(false)
                {
                    Task::none()
                } else {
                    self.notes_start_rendered_edit(line)
                }
            }
            Message::NoteTaskToggle(line) => {
                self.notes.rendered_edit = None;
                let out = notes::toggle_task_line(&self.notes.content.text(), line);
                self.notes_apply(out); Task::none()
            }
            Message::NoteCanvasPress { offset, clicks, shift, x, y, bounds } => {
                self.notes.canvas_bounds = bounds;
                self.notes.canvas_focused = true;
                self.notes.canvas_dragging = true;
                self.notes.rendered_sel = None;
                // 任务勾选框点击翻转（前缀区 x<24）
                let lay = self.notes_canvas_layout();
                let row = lay.rows.iter().find(|r| {
                    let ry = r.y + note_canvas::PAD_Y;
                    y >= ry && y < ry + r.h
                });
                if let Some(row) = row {
                    let line = &lay.lines[row.line];
                    if matches!(line.kind, note_canvas::LineKind::Task(_))
                        && x - note_canvas::PAD_X - row.indent_x < 24.0
                    {
                        self.notes.canvas_dragging = false;
                        let out = notes::toggle_task_line(
                            &self.notes.content.text(), line.src_line);
                        self.notes_apply(out);
                        return Task::none();
                    }
                }
                let src = self.notes.content.text();
                match clicks {
                    2 => {
                        let (lo, hi) = note_canvas::word_bounds(&src, offset);
                        self.notes.canvas_anchor = Some(lo);
                        self.notes.canvas_cursor = hi;
                    }
                    3 => {
                        let (lo, hi) = note_canvas::line_bounds(&src, offset);
                        self.notes.canvas_anchor = Some(lo);
                        self.notes.canvas_cursor = hi;
                    }
                    _ => {
                        if shift {
                            if self.notes.canvas_anchor.is_none() {
                                self.notes.canvas_anchor =
                                    Some(self.notes.canvas_cursor);
                            }
                        } else {
                            self.notes.canvas_anchor = Some(offset);
                        }
                        self.notes.canvas_cursor = offset;
                    }
                }
                Task::none()
            }
            Message::NoteCanvasDrag { offset, bounds } => {
                self.notes.canvas_bounds = bounds;
                if self.notes.canvas_dragging {
                    if self.notes.canvas_anchor.is_none() {
                        self.notes.canvas_anchor = Some(self.notes.canvas_cursor);
                    }
                    self.notes.canvas_cursor = offset;
                }
                Task::none()
            }
            Message::NoteCanvasRelease => {
                self.notes.canvas_dragging = false;
                if self.notes.canvas_anchor == Some(self.notes.canvas_cursor) {
                    self.notes.canvas_anchor = None;
                }
                Task::none()
            }
            Message::NoteCanvasFocus(f) => {
                self.notes.canvas_focused = f;
                if !f { self.notes.canvas_dragging = false; }
                Task::none()
            }
            Message::NoteCanvasKey(key, modifiers, text) => {
                self.notes_canvas_key(key, modifiers, text)
            }
            Message::NoteCanvasCommit(text) => {
                if self.notes.canvas_focused && !self.notes.source_mode {
                    self.notes_canvas_insert(&text);
                }
                Task::none()
            }
            Message::NoteCanvasPaste(text) => {
                if let Some(text) = text {
                    if !text.is_empty() {
                        self.notes_canvas_insert(&text);
                    }
                }
                Task::none()
            }
            Message::NoteFindToggle => { self.notes.find_open = !self.notes.find_open; Task::none() }
            Message::NoteFindText(v) => { self.notes.find_text = v; Task::none() }
            Message::NoteReplaceText(v) => { self.notes.replace_text = v; Task::none() }
            Message::NoteReplaceAll => {
                self.notes.rendered_edit = None;
                let (out, n) = notes::find_replace_all(&self.notes.content.text(), &self.notes.find_text.clone(), &self.notes.replace_text.clone());
                if n > 0 { self.notes_apply(out); }
                self.notes.status = format!("已替换 {n} 处");
                Task::none()
            }
        }
    }

    // ---- 笔记（0.11.0）helper ----

    /// 第一次进笔记页：播种欢迎笔记 + 读目录 + 选第一篇。
    fn notes_dir_path(&self) -> std::path::PathBuf {
        notes::notes_dir_from(&self.store.auth.notes_dir)
    }

    fn notes_ensure(&mut self) {
        let dir = self.notes_dir_path();
        if self.notes.loaded && self.notes.loaded_dir == dir {
            return;
        }
        if self.notes.loaded {
            // 设置里换了笔记目录：旧目录未保存先落盘，再整页重读。
            self.notes_flush();
            self.notes.selected = None;
            self.notes.saved_text.clear();
            self.notes.content = text_editor::Content::new();
        }
        self.notes.loaded = true;
        self.notes.loaded_dir = dir;
        let _ = notes::ensure_seed(&self.notes_dir_path());
        self.notes_reload();
        if self.notes.selected.is_none() {
            if let Some(first) = self.notes.notes.first().map(|n| n.file_name.clone()) {
                self.notes_select(&first);
            }
        }
    }

    fn notes_reload(&mut self) {
        self.notes.notes = notes::list_notes(&self.notes_dir_path());
    }

    /// 切到一篇笔记：当前未保存的先落盘（不弹确认，照任务书
    /// 口径），再读入新笔记。
    fn notes_select(&mut self, file: &str) {
        if self.notes.selected.as_deref() != Some(file) {
            self.notes_flush();
        }
        match notes::load_note(&self.notes_dir_path(), file) {
            Ok(text) => {
                self.notes.selected = Some(file.to_string());
                self.notes.rendered_edit = None;
                self.notes.canvas_cursor = 0;
                self.notes.canvas_anchor = None;
                self.notes.canvas_focused = false;
                self.notes.rendered_sel = None;
                self.notes.content = text_editor::Content::with_text(&text);
                self.notes.saved_text = text;
                self.notes.last_edit = None;
                self.notes.status = "已保存".to_string();
            }
            Err(e) => {
                self.notes.status = format!("打开失败：{e}");
                self.notes_reload();
            }
        }
    }

    /// 把编辑器内容原子落盘并更新状态。没选笔记/没脏时空操作。
    fn notes_save(&mut self) {
        let Some(file) = self.notes.selected.clone() else {
            return;
        };
        let text = self.notes.content.text();
        if text == self.notes.saved_text {
            self.notes.status = "已保存".to_string();
            return;
        }
        self.notes.status = "保存中…".to_string();
        match notes::save_note_atomic(&self.notes_dir_path().join(&file), &text) {
            Ok(()) => {
                self.notes.saved_text = text;
                self.notes.last_edit = None;
                self.notes.status = "已保存".to_string();
                self.notes_reload();
            }
            Err(e) => self.notes.status = format!("保存失败：{e}"),
        }
    }

    /// 有未保存改动就落盘（切笔记/新建/刷新/重命名前调用）。
    fn notes_flush(&mut self) {
        if self.notes.dirty() {
            self.notes_save();
        }
    }

    /// 1.0.21 工具栏/表格变换统一入口：入撤销栈、换内容、标脏。
    fn notes_apply(&mut self, new_text: String) {
        let old = self.notes.content.text();
        if old == new_text { return; }
        let cursor = self.notes.content.cursor();
        self.notes.undo_stack.push(old);
        if self.notes.undo_stack.len() > 100 { self.notes.undo_stack.remove(0); }
        self.notes.redo_stack.clear();
        self.notes.content = text_editor::Content::with_text(&new_text);
        // 旧光标 column 是字节偏移，新文本里可能越界/落字中间，
        // 钳到该行内并吸附边界，防下一次插入崩。
        let lines: Vec<&str> = new_text.split('\n').collect();
        let line = cursor.position.line.min(lines.len().saturating_sub(1));
        let column = lines.get(line)
            .map(|l| note_canvas::snap_boundary(l, cursor.position.column))
            .unwrap_or(0);
        self.notes.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
        self.notes.last_edit = Some(Instant::now());
        self.notes.status = "保存中…".to_string();
    }

    /// 1.0.32 渲染面点段原地编辑（不进源码）：段 = 一行，
    /// 代码围栏段 = 整块围栏。入撤销快照一次，编辑实时同步全文。
    /// 1.0.33 鼠标窗口 y 映射到渲染行（内容坐标扣顶部内边距 28）。
    /// 1.0.34 行几何缓存（全文不变不重建）：拖选每次移动只做
    /// 一次文本比对 + 二分查找，不再逐行算高/数字符。
    fn notes_line_offsets(&self, text: &str) -> Vec<f32> {
        let mut cache = self.notes.line_geom.borrow_mut();
        if let Some((cached, offs)) = &*cache {
            if cached == text {
                return offs.clone();
            }
        }
        let offs = note_line_offsets(text);
        *cache = Some((text.to_string(), offs.clone()));
        offs
    }

    fn notes_line_at_mouse(&self, mouse_y: f32) -> usize {
        let content_y = self.notes.scroll_y + (mouse_y - self.notes.viewport_y) - 28.0;
        let text = self.notes.content.text();
        let offs = self.notes_line_offsets(&text);
        note_line_at_offsets(&offs, content_y)
    }

    /// 1.0.33 跨段选区原文（整行，含 Markdown 标记）。
    fn notes_rendered_sel_text(&self) -> Option<String> {
        let (a, b) = self.notes.rendered_sel?;
        let (lo, hi) = (a.min(b), a.max(b));
        let text = self.notes.content.text();
        let lines: Vec<&str> = text.lines().collect();
        if lo >= lines.len() { return None; }
        Some(lines[lo..=hi.min(lines.len() - 1)].join("\n"))
    }

    fn notes_start_rendered_edit(&mut self, line: usize) -> Task<Message> {
        if self.notes.rendered_edit.as_ref().map(|e| e.line) == Some(line) {
            return iced::widget::operation::focus(iced::widget::Id::new("note-rendered-editor"));
        }
        let text = self.notes.content.text();
        let lines: Vec<&str> = text.split('\n').collect();
        let line = line.min(lines.len().saturating_sub(1));
        let mut span = 1usize;
        if lines.get(line).map(|l| l.trim().starts_with("```") || l.trim().starts_with("~~~")).unwrap_or(false) {
            span = lines.len() - line;
            for (j, l) in lines.iter().enumerate().skip(line + 1) {
                if l.trim().starts_with("```") || l.trim().starts_with("~~~") {
                    span = j - line + 1;
                    break;
                }
            }
        }
        let block = lines[line..(line + span).min(lines.len())].join("\n");
        self.notes.undo_stack.push(text);
        if self.notes.undo_stack.len() > 100 { self.notes.undo_stack.remove(0); }
        self.notes.redo_stack.clear();
        let mut content = text_editor::Content::with_text(&block);
        let last = block.split('\n').count() - 1;
        let col = block.split('\n').last().map(|l| l.len()).unwrap_or(0);
        content.move_to(text_editor::Cursor {
            position: text_editor::Position { line: last, column: col },
            selection: None,
        });
        self.notes.rendered_edit = Some(RenderedEdit { line, span, content });
        self.notes.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column: 0 },
            selection: None,
        });
        iced::widget::operation::focus(iced::widget::Id::new("note-rendered-editor"))
    }

    /// 段编辑实时同步回全文（不入撤销栈，快照在进段时已入）。
    fn notes_sync_rendered_edit(&mut self) {
        let Some(edit) = &self.notes.rendered_edit else { return };
        let (line, span, block) = (edit.line, edit.span, edit.content.text());
        let text = self.notes.content.text();
        let mut lines: Vec<String> = text.split('\n').map(|l| l.to_string()).collect();
        if lines.is_empty() { lines.push(String::new()); }
        let line = line.min(lines.len() - 1);
        let block_lines: Vec<String> = block.split('\n').map(|l| l.to_string()).collect();
        let new_span = block_lines.len();
        lines.splice(line..(line + span).min(lines.len()), block_lines);
        let new_text = lines.join("\n");
        if new_text != text {
            self.notes.content = text_editor::Content::with_text(&new_text);
            self.notes.content.move_to(text_editor::Cursor {
                position: text_editor::Position { line, column: 0 },
                selection: None,
            });
            self.notes.last_edit = Some(Instant::now());
            self.notes.status = "保存中…".to_string();
        }
        if let Some(edit) = &mut self.notes.rendered_edit {
            edit.span = new_span;
        }
    }

    fn notes_rendered_edit_action(&mut self, action: text_editor::Action) -> Task<Message> {
        // 滚轮转交渲染面外层滚动（与源码面同一修复）。
        if let text_editor::Action::Scroll { lines } = action {
            return iced::widget::operation::scroll_by(
                "note-scroll-rendered",
                iced::widget::scrollable::AbsoluteOffset {
                    x: 0.0,
                    y: lines as f32 * NOTE_LINE_H,
                },
            );
        }
        let is_edit = matches!(action, text_editor::Action::Edit(_));
        match &action {
            text_editor::Action::Drag(point) => {
                self.notes.drag_point = Some(*point);
                // 拖出段编辑器上下界：扩段跨段选（不切段）。
                let est_h = self.notes.rendered_edit.as_ref()
                    .map(|e| e.content.line_count() as f32 * NOTE_LINE_H)
                    .unwrap_or(0.0);
                // 1.0.34 按拖出距离一次扩多行：此前每次 Drag
                // 只扩一行并重建段编辑器，快速下拖逐行重建
                // 卡顿、选区跟不上（左上→右下尤甚）。
                if point.y > est_h + 30.0 {
                    let n = ((point.y - est_h) / NOTE_LINE_H).ceil() as usize;
                    self.notes_expand_rendered_edit(1, n.clamp(1, 40));
                } else if point.y < -30.0 {
                    let n = ((-point.y) / NOTE_LINE_H).ceil() as usize;
                    self.notes_expand_rendered_edit(-1, n.clamp(1, 40));
                }
            }
            text_editor::Action::Click(_) => {
                self.notes.drag_point = None;
                self.notes.drag_edge_dir = 0;
            }
            _ => {}
        }
        if let Some(edit) = &mut self.notes.rendered_edit {
            edit.content.perform(action);
        }
        // 1.0.33 只有真编辑才同步全文；拖选/点击不再重建全文
        // Content（此前每次 Drag 都走同步、布局抖动/重影）。
        if is_edit {
            self.notes_sync_rendered_edit();
        }
        Task::none()
    }

    /// 1.0.33 渲染段扩段：拖选跨出当前段时把相邻行并入段编辑器，
    /// 保留选区锚点、光标落到扩入方向的段端，选区跨段延续。
    /// 返回是否扩了。
    fn notes_expand_rendered_edit(&mut self, dir: i32, count: usize) -> bool {
        let Some(edit) = &self.notes.rendered_edit else { return false };
        let (line, span) = (edit.line, edit.span);
        let cursor = edit.content.cursor();
        let text = self.notes.content.text();
        let lines: Vec<&str> = text.split('\n').collect();
        let (new_line, new_span, added) = if dir > 0 {
            let avail = lines.len().saturating_sub(line + span);
            if avail == 0 { return false; }
            let added = count.min(avail);
            (line, span + added, added)
        } else {
            if line == 0 { return false; }
            let added = count.min(line);
            (line - added, span + added, added)
        };
        let block = lines[new_line..(new_line + new_span).min(lines.len())].join("\n");
        let mut content = text_editor::Content::with_text(&block);
        let anchor = cursor.selection.map(|sel| {
            if dir < 0 {
                text_editor::Position { line: sel.line + added, column: sel.column }
            } else { sel }
        });
        let position = if dir > 0 {
            let last = block.split('\n').count() - 1;
            let col = block.split('\n').last().map(|l| l.len()).unwrap_or(0);
            text_editor::Position { line: last, column: col }
        } else {
            text_editor::Position { line: 0, column: 0 }
        };
        content.move_to(text_editor::Cursor { position, selection: anchor });
        self.notes.rendered_edit = Some(RenderedEdit {
            line: new_line, span: new_span, content,
        });
        true
    }

    /// 1.0.33 边缘自动滚动时延伸渲染段选区：选区已到段端先扩段，
    /// 再把拖动点重发给段编辑器，选区随滚动翻页。
    fn notes_extend_rendered_drag(&mut self, dir: i32) {
        let at_end = self.notes.rendered_edit.as_ref().map(|e| {
            let cur = e.content.cursor();
            if dir > 0 {
                cur.position.line + 1 >= e.content.line_count()
            } else {
                cur.position.line == 0
            }
        }).unwrap_or(false);
        if at_end {
            self.notes_expand_rendered_edit(dir, 1);
        }
        if let Some(point) = self.notes.drag_point {
            if let Some(edit) = &mut self.notes.rendered_edit {
                edit.content.perform(text_editor::Action::Drag(point));
            }
        }
    }

    /// 全文被工具栏/样式改动后，刷新段编辑器内容。
    fn notes_refresh_rendered_edit(&mut self) {
        let Some(edit) = &self.notes.rendered_edit else { return };
        let (line, span) = (edit.line, edit.span);
        let text = self.notes.content.text();
        let lines: Vec<&str> = text.split('\n').collect();
        if line >= lines.len() {
            self.notes.rendered_edit = None;
            return;
        }
        let block = lines[line..(line + span).min(lines.len())].join("\n");
        if let Some(edit) = &mut self.notes.rendered_edit {
            edit.content = text_editor::Content::with_text(&block);
        }
    }

    /// 1.0.36 跨段选区行变换：对选中行逐行变换正文、保留
    /// 行首块标记（标题/引用/列表/任务）。返回是否处理了。
    fn notes_transform_rendered_sel(
        &mut self,
        f: impl Fn(&str) -> String,
    ) -> bool {
        let seg_sel = self.notes.rendered_edit.as_ref()
            .and_then(|e| e.content.selection())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if seg_sel { return false; }
        let Some((a, b)) = self.notes.rendered_sel else { return false };
        let (lo, hi) = (a.min(b), a.max(b));
        self.notes.rendered_edit = None;
        let text = self.notes.content.text();
        let mut lines: Vec<String> =
            text.split('\n').map(|l| l.to_string()).collect();
        if lo >= lines.len() { return true; }
        let hi = hi.min(lines.len() - 1);
        for line in lines.iter_mut().take(hi + 1).skip(lo) {
            if line.trim().is_empty() { continue; }
            let (prefix, body) = note_split_block_prefix(line);
            if !body.trim().is_empty() {
                *line = format!("{prefix}{}", f(body));
            }
        }
        self.notes_apply(lines.join("\n"));
        true
    }

    /// 渲染面工具栏包裹：段选区优先；跨段选区作用于选中行
    /// 正文（1.0.36，此前高亮落到光标行占位词、看不出落哪）；
    /// 都没有先开光标行段。
    fn notes_wrap_rendered(&mut self, pre: &str, post: &str, placeholder: &str) {
        // 1.0.36 画布字符选区：标记恰好包选中文字，选区留在标记内。
        let seg_sel = self.notes.rendered_edit.as_ref()
            .and_then(|e| e.content.selection())
            .map(|s| !s.is_empty()).unwrap_or(false);
        if !seg_sel {
            let (lo, hi) = self.notes_canvas_sel();
            if lo < hi {
                let src = self.notes.content.text();
                let out = format!("{}{}{}{}{}", &src[..lo], pre, &src[lo..hi], post, &src[hi..]);
                let anchor = lo + pre.len();
                let cursor = hi + pre.len();
                self.notes_canvas_apply(out, cursor, false);
                self.notes.canvas_anchor = Some(anchor);
                self.notes.canvas_cursor = cursor;
                return;
            }
            if self.notes.canvas_focused && self.notes.rendered_sel.is_none() {
                let src = self.notes.content.text();
                let cur = note_canvas::snap_boundary(&src, self.notes.canvas_cursor);
                let out = format!("{}{}{}{}{}", &src[..cur], pre, placeholder, post, &src[cur..]);
                let anchor = cur + pre.len();
                let cursor = anchor + placeholder.len();
                self.notes_canvas_apply(out, cursor, false);
                self.notes.canvas_anchor = Some(anchor);
                self.notes.canvas_cursor = cursor;
                return;
            }
        }
        if self.notes_transform_rendered_sel(|body| format!("{pre}{body}{post}")) {
            return;
        }
        if self.notes.rendered_edit.is_none() {
            let line = self.notes.content.cursor().position.line;
            let _ = self.notes_start_rendered_edit(line);
        }
        if let Some(edit) = &mut self.notes.rendered_edit {
            let sel = edit.content.selection().unwrap_or_default();
            let inner = if sel.is_empty() { placeholder.to_string() } else { sel };
            edit.content.perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                format!("{pre}{inner}{post}").into(),
            )));
        }
        self.notes_sync_rendered_edit();
    }

    /// 渲染面列表/引用前缀：跨段选区逐行加（已有不重复），
    /// 否则作用于段首行（无段编辑先开光标行段）。
    fn notes_prefix_rendered(&mut self, prefix: &str) {
        // 1.0.36 画布选区覆盖的行逐行加前缀。
        let (clo, chi) = self.notes_canvas_sel();
        if clo < chi {
            let src = self.notes.content.text();
            let lo_line = src[..clo].matches('\n').count();
            let hi_line = src[..chi].matches('\n').count();
            let mut lines: Vec<String> =
                src.split('\n').map(|l| l.to_string()).collect();
            for line in lines.iter_mut().take(hi_line + 1).skip(lo_line) {
                if !line.trim().is_empty() && !line.trim_start().starts_with(prefix) {
                    *line = format!("{prefix}{}", line.trim_start());
                }
            }
            let out = lines.join("\n");
            self.notes_canvas_apply(out, chi, false);
            return;
        }
        // 前缀作用于整行（不剥原块标记），逐行加、已有不重复。
        let seg_sel = self.notes.rendered_edit.as_ref()
            .and_then(|e| e.content.selection())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if !seg_sel {
            if let Some((a, b)) = self.notes.rendered_sel {
                let (lo, hi) = (a.min(b), a.max(b));
                self.notes.rendered_edit = None;
                let text = self.notes.content.text();
                let mut lines: Vec<String> =
                    text.split('\n').map(|l| l.to_string()).collect();
                if lo < lines.len() {
                    let hi = hi.min(lines.len() - 1);
                    for line in lines.iter_mut().take(hi + 1).skip(lo) {
                        if !line.trim().is_empty()
                            && !line.trim_start().starts_with(prefix)
                        {
                            *line = format!("{prefix}{}", line.trim_start());
                        }
                    }
                    self.notes_apply(lines.join("\n"));
                }
                return;
            }
        }
        if self.notes.rendered_edit.is_none() {
            let line = self.notes.content.cursor().position.line;
            let _ = self.notes_start_rendered_edit(line);
        }
        if let Some(edit) = &mut self.notes.rendered_edit {
            let block = edit.content.text();
            let mut blines: Vec<String> = block.split('\n').map(|l| l.to_string()).collect();
            if blines.is_empty() { blines.push(String::new()); }
            if let Some(rest) = blines[0].strip_prefix(prefix) {
                blines[0] = rest.to_string();
            } else {
                blines[0] = format!("{prefix}{}", blines[0]);
            }
            edit.content = text_editor::Content::with_text(&blines.join("\n"));
        }
        self.notes_sync_rendered_edit();
    }

    /// 插入片段到当前段之后（渲染面插入菜单/图片），留在渲染面。
    fn notes_insert_after_current(&mut self, snippet: &str) {
        self.notes_sync_rendered_edit();
        let (line, span) = match &self.notes.rendered_edit {
            Some(e) => (e.line, e.span),
            None => (self.notes.content.cursor().position.line, 1),
        };
        self.notes.rendered_edit = None;
        let text = self.notes.content.text();
        let mut lines: Vec<String> = text.split('\n').map(|l| l.to_string()).collect();
        if lines.is_empty() { lines.push(String::new()); }
        let at = (line + span).min(lines.len());
        let snippet_lines: Vec<String> = snippet.trim_matches('\n')
            .split('\n').map(|l| l.to_string()).collect();
        let mut insert: Vec<String> = vec![String::new()];
        insert.extend(snippet_lines);
        lines.splice(at..at, insert);
        self.notes_apply(lines.join("\n"));
    }

    /// 1.0.54 颜色「恢复默认」：只剥选区内颜色 span 标签，
    /// 其它样式保留。选区口径同清除样式（段选区/画布选区/
    /// 跨段行/光标行）。
    fn notes_strip_colors(&mut self) {
        let seg_sel = self.notes.rendered_edit.as_ref()
            .and_then(|e| e.content.selection())
            .filter(|x| !x.is_empty());
        if let Some(sel) = seg_sel {
            let stripped = notes::strip_color_tags(&sel);
            if stripped != sel {
                if let Some(edit) = &mut self.notes.rendered_edit {
                    edit.content.perform(text_editor::Action::Edit(
                        text_editor::Edit::Paste(stripped.into()),
                    ));
                }
                self.notes_sync_rendered_edit();
            }
            return;
        }
        let (clo, chi) = self.notes_canvas_sel();
        if clo < chi {
            let src = self.notes.content.text();
            let stripped = notes::strip_color_tags(&src[clo..chi]);
            let out = format!("{}{}{}", &src[..clo], stripped, &src[chi..]);
            let cursor = clo + stripped.len();
            self.notes_canvas_apply(out, cursor, false);
            self.notes.canvas_anchor = Some(clo);
            self.notes.canvas_cursor = cursor;
            return;
        }
        if let Some((a, b)) = self.notes.rendered_sel {
            let (lo, hi) = (a.min(b), a.max(b));
            self.notes.rendered_edit = None;
            let text = self.notes.content.text();
            let mut lines: Vec<String> =
                text.split('\n').map(|l| l.to_string()).collect();
            if lo < lines.len() {
                let hi = hi.min(lines.len() - 1);
                for line in lines.iter_mut().take(hi + 1).skip(lo) {
                    *line = notes::strip_color_tags(line);
                }
                self.notes_apply(lines.join("\n"));
            }
            return;
        }
        let line = self.notes.rendered_edit.as_ref().map(|e| e.line)
            .unwrap_or_else(|| {
                let text = self.notes.content.text();
                text[..note_canvas::snap_boundary(&text, self.notes.canvas_cursor)]
                    .matches('\n').count()
            });
        let text = self.notes.content.text();
        let mut lines: Vec<String> =
            text.split('\n').map(|l| l.to_string()).collect();
        if line < lines.len() {
            lines[line] = notes::strip_color_tags(&lines[line]);
            self.notes_apply(lines.join("\n"));
            self.notes_refresh_rendered_edit();
        }
    }

    /// 1.0.36 WPS「清除样式」：段内字符选区优先，其次渲染面
    /// 跨段整行选区，都没有则清光标所在行（段落级）。只剥标记
    /// 留纯文本，入撤销栈（段内走段同步、快照在进段时已入）。
    fn notes_clear_style(&mut self) {
        let seg_sel = self.notes.rendered_edit.as_ref()
            .and_then(|e| e.content.selection())
            .filter(|s| !s.is_empty());
        if let Some(sel) = seg_sel {
            let cleared = notes::clear_style(&sel);
            if cleared != sel {
                if let Some(edit) = &mut self.notes.rendered_edit {
                    edit.content.perform(text_editor::Action::Edit(
                        text_editor::Edit::Paste(cleared.into()),
                    ));
                }
                self.notes_sync_rendered_edit();
            }
            return;
        }
        let (clo, chi) = self.notes_canvas_sel();
        if clo < chi {
            let src = self.notes.content.text();
            let cleared = notes::clear_style(&src[clo..chi]);
            let out = format!("{}{}{}", &src[..clo], cleared, &src[chi..]);
            let cursor = clo + cleared.len();
            self.notes_canvas_apply(out, cursor, false);
            self.notes.canvas_anchor = Some(clo);
            self.notes.canvas_cursor = cursor;
            return;
        }
        if let Some((a, b)) = self.notes.rendered_sel {
            let (lo, hi) = (a.min(b), a.max(b));
            self.notes.rendered_edit = None;
            let text = self.notes.content.text();
            let mut lines: Vec<String> =
                text.split('\n').map(|l| l.to_string()).collect();
            if lo < lines.len() {
                let hi = hi.min(lines.len() - 1);
                let block = lines[lo..=hi].join("\n");
                let cleared = notes::clear_style(&block);
                lines.splice(lo..=hi, cleared.split('\n').map(|l| l.to_string()));
                self.notes_apply(lines.join("\n"));
            }
            return;
        }
        let line = self.notes.rendered_edit.as_ref().map(|e| e.line)
            .unwrap_or_else(|| {
                let text = self.notes.content.text();
                text[..note_canvas::snap_boundary(&text, self.notes.canvas_cursor)]
                    .matches('\n').count()
            });
        let text = self.notes.content.text();
        let mut lines: Vec<String> =
            text.split('\n').map(|l| l.to_string()).collect();
        if line < lines.len() {
            lines[line] = notes::clear_style(&lines[line]);
            self.notes_apply(lines.join("\n"));
            self.notes_refresh_rendered_edit();
        }
    }

    /// 1.0.36 画布布局（全文不变复用缓存，拖选不重排版）。
    fn notes_canvas_layout(&self) -> std::rc::Rc<note_canvas::Layout> {
        let text = self.notes.content.text();
        // 1.0.48 缓存键含正文/代码字体，设置里换字体立刻重排版
        let key = (
            text,
            self.store.auth.notes_font.clone(),
            self.store.auth.notes_code_font.clone(),
        );
        let mut cache = self.notes.canvas_layout.borrow_mut();
        if let Some((cached, lay)) = &*cache {
            if *cached == key {
                return lay.clone();
            }
        }
        let lay = std::rc::Rc::new(note_canvas::layout_with_fonts(
            &key.0,
            note_canvas::TEXT_WIDTH,
            &key.1,
            &key.2,
        ));
        *cache = Some((key, lay.clone()));
        lay
    }

    fn notes_canvas_sel(&self) -> (usize, usize) {
        // 1.0.55 吸附字符边界：偏移落在字中间时切片 panic
        // （点字体颜色崩溃），选区整字入选。
        note_canvas::sel_range_in(
            &self.notes.content.text(),
            self.notes.canvas_cursor,
            self.notes.canvas_anchor,
        )
    }

    /// 画布编辑落全文：入撤销栈（连续打字 800ms 内合并一步）、
    /// 标脏自动保存、光标落新位置、清旧选区层状态。
    fn notes_canvas_apply(&mut self, new_text: String, cursor: usize, coalesce: bool) {
        let old = self.notes.content.text();
        if old == new_text {
            self.notes.canvas_cursor = cursor;
            self.notes.canvas_anchor = None;
            return;
        }
        let merge = coalesce
            && self.notes.last_edit
                .map(|t| t.elapsed() < Duration::from_millis(800))
                .unwrap_or(false);
        if !merge {
            self.notes.undo_stack.push(old);
            if self.notes.undo_stack.len() > 100 {
                self.notes.undo_stack.remove(0);
            }
        }
        self.notes.redo_stack.clear();
        self.notes.content = text_editor::Content::with_text(&new_text);
        self.notes.canvas_cursor =
            note_canvas::snap_boundary(&new_text, cursor);
        self.notes.canvas_anchor = None;
        self.notes.rendered_sel = None;
        self.notes.rendered_edit = None;
        self.notes.last_edit = Some(Instant::now());
        self.notes.status = "保存中…".to_string();
    }

    fn notes_canvas_insert(&mut self, text: &str) {
        let src = self.notes.content.text();
        let (out, cur) = note_canvas::insert_text(
            &src, self.notes.canvas_cursor, self.notes.canvas_anchor, text);
        self.notes_canvas_apply(out, cur, text.chars().count() <= 2);
    }

    fn notes_canvas_key(
        &mut self,
        key: keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<String>,
    ) -> Task<Message> {
        use keyboard::key::Named;
        if !self.notes.canvas_focused || self.notes.source_mode {
            return Task::none();
        }
        let src = self.notes.content.text();
        if modifiers.command() && !modifiers.alt() {
            if let keyboard::Key::Character(c) = &key {
                match c.to_lowercase().as_str() {
                    "c" => {
                        let (lo, hi) = self.notes_canvas_sel();
                        if lo < hi {
                            return iced::clipboard::write(src[lo..hi].to_string());
                        }
                    }
                    "x" => {
                        let (lo, hi) = self.notes_canvas_sel();
                        if lo < hi {
                            let cut = src[lo..hi].to_string();
                            let out = format!("{}{}", &src[..lo], &src[hi..]);
                            self.notes_canvas_apply(out, lo, false);
                            return iced::clipboard::write(cut);
                        }
                    }
                    "v" => {
                        return iced::clipboard::read()
                            .map(Message::NoteCanvasPaste);
                    }
                    "a" => {
                        self.notes.canvas_anchor = Some(0);
                        self.notes.canvas_cursor = src.len();
                    }
                    "z" => {
                        if modifiers.shift() {
                            self.notes_toolbar("redo");
                        } else {
                            self.notes_toolbar("undo");
                        }
                        let text = self.notes.content.text();
                        self.notes.canvas_cursor =
                            note_canvas::snap_boundary(&text, self.notes.canvas_cursor);
                        self.notes.canvas_anchor = None;
                    }
                    "y" => {
                        self.notes_toolbar("redo");
                        let text = self.notes.content.text();
                        self.notes.canvas_cursor =
                            note_canvas::snap_boundary(&text, self.notes.canvas_cursor);
                        self.notes.canvas_anchor = None;
                    }
                    "b" => self.notes_toolbar("bold"),
                    "i" => self.notes_toolbar("italic"),
                    "u" => self.notes_toolbar("underline"),
                    "s" => self.notes_flush(),
                    _ => {}
                }
            }
            return Task::none();
        }
        match &key {
            keyboard::Key::Named(Named::Backspace) => {
                if let Some((out, cur)) = note_canvas::delete_back(
                    &src, self.notes.canvas_cursor, self.notes.canvas_anchor)
                {
                    self.notes_canvas_apply(out, cur, true);
                }
            }
            keyboard::Key::Named(Named::Delete) => {
                if let Some((out, cur)) = note_canvas::delete_forward(
                    &src, self.notes.canvas_cursor, self.notes.canvas_anchor)
                {
                    self.notes_canvas_apply(out, cur, true);
                }
            }
            keyboard::Key::Named(Named::Enter) => self.notes_canvas_insert("\n"),
            keyboard::Key::Named(Named::Tab) => self.notes_canvas_insert("  "),
            keyboard::Key::Named(Named::ArrowLeft) => {
                let (cur, anchor) = note_canvas::move_horizontal(
                    &src, self.notes.canvas_cursor, self.notes.canvas_anchor,
                    -1, modifiers.shift());
                self.notes.canvas_cursor = cur;
                self.notes.canvas_anchor = anchor;
            }
            keyboard::Key::Named(Named::ArrowRight) => {
                let (cur, anchor) = note_canvas::move_horizontal(
                    &src, self.notes.canvas_cursor, self.notes.canvas_anchor,
                    1, modifiers.shift());
                self.notes.canvas_cursor = cur;
                self.notes.canvas_anchor = anchor;
            }
            keyboard::Key::Named(Named::ArrowUp)
            | keyboard::Key::Named(Named::ArrowDown) => {
                let dir = if matches!(key, keyboard::Key::Named(Named::ArrowUp)) {
                    -1.0
                } else {
                    1.0
                };
                let lay = self.notes_canvas_layout();
                let (cx, cy, ch) =
                    note_canvas::cursor_xy(&lay, self.notes.canvas_cursor);
                let target_y = cy + dir * (ch + 8.0);
                let offset = note_canvas::hit_test(&lay, cx, target_y);
                if modifiers.shift() {
                    if self.notes.canvas_anchor.is_none() {
                        self.notes.canvas_anchor = Some(self.notes.canvas_cursor);
                    }
                } else {
                    self.notes.canvas_anchor = None;
                }
                self.notes.canvas_cursor = offset;
            }
            keyboard::Key::Named(Named::Home) => {
                let (lo, _) = note_canvas::line_bounds(&src, self.notes.canvas_cursor);
                if modifiers.shift() && self.notes.canvas_anchor.is_none() {
                    self.notes.canvas_anchor = Some(self.notes.canvas_cursor);
                }
                if !modifiers.shift() { self.notes.canvas_anchor = None; }
                self.notes.canvas_cursor = lo;
            }
            keyboard::Key::Named(Named::End) => {
                let (_, hi) = note_canvas::line_bounds(&src, self.notes.canvas_cursor);
                if modifiers.shift() && self.notes.canvas_anchor.is_none() {
                    self.notes.canvas_anchor = Some(self.notes.canvas_cursor);
                }
                if !modifiers.shift() { self.notes.canvas_anchor = None; }
                self.notes.canvas_cursor = hi;
            }
            keyboard::Key::Named(Named::Escape) => {
                self.notes.canvas_anchor = None;
                self.notes.canvas_focused = false;
            }
            _ => {
                if !modifiers.control() && !modifiers.alt() {
                    if let Some(t) = text {
                        if !t.is_empty()
                            && t.chars().all(|c| !c.is_control())
                        {
                            self.notes_canvas_insert(&t);
                        }
                    }
                }
            }
        }
        Task::none()
    }

    fn notes_toolbar(&mut self, act: &str) {
        let src = self.notes.content.text();
        match act {
            "undo" => {
                self.notes.rendered_edit = None;
                if let Some(prev) = self.notes.undo_stack.pop() {
                    self.notes.redo_stack.push(src);
                    self.notes.content = text_editor::Content::with_text(&prev);
                    self.notes.canvas_cursor =
                        note_canvas::snap_boundary(&prev, self.notes.canvas_cursor);
                    self.notes.canvas_anchor = None;
                    self.notes.last_edit = Some(Instant::now());
                }
            }
            "redo" => {
                self.notes.rendered_edit = None;
                if let Some(next) = self.notes.redo_stack.pop() {
                    self.notes.undo_stack.push(src);
                    self.notes.content = text_editor::Content::with_text(&next);
                    self.notes.canvas_cursor =
                        note_canvas::snap_boundary(&next, self.notes.canvas_cursor);
                    self.notes.canvas_anchor = None;
                    self.notes.last_edit = Some(Instant::now());
                }
            }
            "bold" => self.notes_wrap_rendered("**", "**", "粗体"),
            "italic" => self.notes_wrap_rendered("*", "*", "斜体"),
            "strike" => self.notes_wrap_rendered("~~", "~~", "删除线"),
            "underline" => self.notes_wrap_rendered("<u>", "</u>", "下划线"),
            "highlight" => self.notes_wrap_rendered("==", "==", "高亮"),
            "code" => self.notes_wrap_rendered("`", "`", "代码"),
            "link" => self.notes_wrap_rendered("[", "](https://)", "链接文字"),
            "clear_style" => self.notes_clear_style(),
            "ul" => self.notes_prefix_rendered("- "),
            "ol" => self.notes_prefix_rendered("1. "),
            "task" => self.notes_prefix_rendered("- [ ] "),
            "quote" => self.notes_prefix_rendered("> "),
            "table" => self.notes_insert_after_current("\n| 列1 | 列2 | 列3 |\n| --- | :---: | ---: |\n|  |  |  |\n"),
            "codeblock" => self.notes_insert_after_current("\n```\n代码\n```\n"),
            "hr" => self.notes_insert_after_current("\n---\n"),
            "formula" => self.notes_insert_after_current("$公式$"),
            "formula_block" => self.notes_insert_after_current("\n$$\n公式\n$$\n"),
            "mermaid" => self.notes_insert_after_current("\n```mermaid\ngraph TD\n  A --> B\n```\n"),
            "flowchart" => self.notes_insert_after_current("\n```mermaid\nflowchart TD\n  开始 --> 判断{条件} --> 结束\n```\n"),
            _ => {}
        }
    }

    /// 大纲点击：光标移到标题行并聚焦全文编辑器。
    fn notes_outline_jump(&mut self, line: usize) -> Task<Message> {
        self.notes.content.move_to(text_editor::Cursor {
            position: text_editor::Position { line, column: 0 },
            selection: None,
        });
        if self.notes.source_mode {
            iced::widget::operation::focus(iced::widget::Id::new("note-editor"))
        } else {
            // 1.0.36 渲染面大纲点击：画布光标落标题行首并聚焦。
            let text = self.notes.content.text();
            let offset: usize = text.split('\n').take(line)
                .map(|l| l.len() + 1).sum();
            self.notes.canvas_cursor = offset.min(text.len());
            self.notes.canvas_anchor = None;
            self.notes.canvas_focused = true;
            Task::none()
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
        // 文件行右键菜单：悬浮弹窗（照终端右键菜单），叠在整窗
        // 之上、定位在右键点击处，不再在列表里内嵌展开挤行；
        // 全窗透明遮罩垫底，点菜单外任意处关闭，Esc 同样关闭。
        let base: Element<'_, Message> = if self.term.files.ctx_row.is_some() {
            let (mx, my) = self.term.files.ctx_pos.unwrap_or((0.0, 0.0));
            let remote = self.files_is_remote();
            let item = |label: &'static str, action: &'static str| {
                let style: fn(&Theme, button::Status) -> button::Style =
                    if action == "delete" {
                        menu_item_danger_style
                    } else {
                        menu_item_style
                    };
                button(text(label).size(12.5))
                    .padding([4, 12])
                    .width(Length::Fixed(216.0))
                    .style(style)
                    .on_press(Message::FilesCtxAction(action))
            };
            let mut menu = column![
                item("打开", "open"),
                item("重命名", "rename"),
                item("删除", "delete"),
                item("复制路径", "copy_path"),
            ]
            .spacing(2);
            if !remote {
                menu = menu.push(item("在文件管理器显示", "reveal"));
            }
            let menu_h = if remote { 132.0 } else { 164.0 };
            let win = self.term.window_size;
            let left = mx.clamp(0.0, (win.width - 228.0).max(0.0));
            let top = my.clamp(0.0, (win.height - menu_h).max(0.0));
            stack![
                base,
                mouse_area(container(text("")).width(Fill).height(Fill))
                    .on_press(Message::FilesCtxClose),
                container(
                    container(menu).padding(4).style(|theme: &Theme| {
                        container::Style {
                            background: Some(iced::Background::Color(
                                theme.extended_palette().background.weak.color,
                            )),
                            border: iced::Border {
                                color: theme
                                    .extended_palette()
                                    .background
                                    .strong
                                    .color,
                                width: 1.0,
                                radius: 8.0.into(),
                            },
                            shadow: iced::Shadow {
                                color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.22),
                                offset: iced::Vector::new(0.0, 4.0),
                                blur_radius: 14.0,
                            },
                            ..Default::default()
                        }
                    }),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Left)
                .align_y(iced::alignment::Vertical::Top)
                .padding(iced::Padding {
                    top,
                    left,
                    ..iced::Padding::ZERO
                }),
            ]
            .width(Fill)
            .height(Fill)
            .into()
        } else {
            base
        };
        // 1.0.57 下载任务「操作」菜单：悬浮弹窗叠在整窗之上、
        // 定位在点击处（照文件行右键菜单/HapDNS），不再在列表
        // 里内嵌展开挤行；全窗透明遮罩垫底，点菜单外/Esc 关闭，
        // 选一项由各动作消息关菜单。
        let base: Element<'_, Message> = if let Some(tid) = self.task_menu {
            let task = {
                let tasks = self.store.tasks.lock().unwrap();
                tasks.iter().find(|t| t.id == tid)
                    .map(|t| (t.status.clone(), t.deleted, t.out.clone()))
            };
            match task {
                Some((status, deleted, out)) => {
                    let (mx, my) = self.task_menu_pos.unwrap_or((0.0, 0.0));
                    let items = task_menu_items(&status, deleted);
                    let menu_h = items.len() as f32 * 34.0 + 10.0;
                    let win = self.term.window_size;
                    let left = (mx - 140.0).clamp(0.0, (win.width - 168.0).max(0.0));
                    let top = (my + 10.0).clamp(0.0, (win.height - menu_h).max(0.0));
                    let mut menu = column![].spacing(2).padding(4);
                    for (label, danger) in items {
                        let msg = match label {
                            "暂停" => Message::PauseTask(tid),
                            "取消" => Message::CancelTask(tid),
                            "继续" => Message::ResumeTask(tid),
                            "重试" => Message::RetryTask(tid),
                            "定位" => Message::RevealFile(out.clone()),
                            "恢复" => Message::RestoreTask(tid),
                            "彻底删除" => Message::PurgeTask(tid),
                            _ => Message::DeleteTask(tid),
                        };
                        let item = button(text(label).size(12))
                            .width(Length::Fixed(148.0))
                            .padding([6, 10])
                            .on_press(msg);
                        menu = menu.push(if danger {
                            item.style(menu_item_danger_style)
                        } else {
                            item.style(menu_item_style)
                        });
                    }
                    stack![
                        base,
                        mouse_area(container(text("")).width(Fill).height(Fill))
                            .on_press(Message::TaskMenuClose),
                        container(
                            container(menu).style(|theme: &Theme| {
                                let ext = theme.extended_palette();
                                container::Style {
                                    background: Some(iced::Background::Color(
                                        ext.background.weak.color,
                                    )),
                                    border: iced::Border {
                                        color: ext.background.strong.color,
                                        width: 1.0,
                                        radius: 8.0.into(),
                                    },
                                    shadow: iced::Shadow {
                                        color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.35),
                                        offset: iced::Vector::new(0.0, 4.0),
                                        blur_radius: 12.0,
                                    },
                                    ..Default::default()
                                }
                            }),
                        )
                        .width(Fill)
                        .height(Fill)
                        .align_x(iced::alignment::Horizontal::Left)
                        .align_y(iced::alignment::Vertical::Top)
                        .padding(iced::Padding {
                            top,
                            left,
                            ..iced::Padding::ZERO
                        }),
                    ]
                    .width(Fill)
                    .height(Fill)
                    .into()
                }
                None => base,
            }
        } else {
            base
        };
        // SSH 提问弹窗排最前面：它盖在任何别的弹窗之上，答完才能继续。
        // SFTP 传输提问其次。命令面板排在阻塞弹窗之下、普通弹窗之上。
        if self.term.prompt.is_some() {
            modal(base, self.term_prompt_dialog(), Message::TermPromptCancel)
        } else if self.term.sftp.question.is_some() {
            modal(base, self.sftp_question_dialog(), Message::SftpAnswerCancel)
        } else if self.term.sftp.external_confirm.is_some() {
            modal(base, self.sftp_external_confirm_dialog(), Message::SftpExternalUploadCancel)
        } else if self.term.sftp.copy_to_open {
            modal(base, self.sftp_copy_to_dialog(), Message::SftpCopyToCancel)
        } else if self.term.sftp.editor.is_some()
            && self.store.auth.sftp_editor_display == "floating"
        {
            modal(base, self.sftp_editor_view(), Message::SftpEditorClose)
        } else if self.show_update {
            modal(base, self.update_dialog(), Message::UpdateClose)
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
        } else if self.notes.rename_target.is_some() {
            modal(base, self.note_rename_dialog(), Message::NoteRenameCancel)
        } else if self.notes.delete_target.is_some() {
            modal(base, self.note_delete_dialog(), Message::NoteDeleteCancel)
        } else if self.keychain.form.is_some() {
            modal(base, self.cred_form_dialog(), Message::CredFormCancel)
        } else if self.keychain.delete_target.is_some() {
            modal(base, self.cred_delete_dialog(), Message::CredDeleteCancel)
        } else if self.keychain.change_open {
            modal(base, self.keychain_change_dialog(), Message::KeychainChangeCancel)
        } else {
            base
        }
    }

    /// 当前列表密度（设置文件里的字符串 → 档位，认不出按标准）。
    fn density(&self) -> Density {
        density_from_setting(&self.store.auth.density)
    }

    /// 当前工具（左轨四项）：终端 / 笔记 / 钥匙串 / 下载（含 Telegram）。
    fn tool(&self) -> Tool {
        match self.page {
            Page::Tasks | Page::Telegram => Tool::Downloads,
            Page::Terminal => Tool::Terminal,
            Page::Notes => Tool::Notes,
            Page::Keychain => Tool::Keychain,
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
                // rail：终端 1、笔记 2、钥匙串 3、下载 4；徽标随工具走。
                rail_btn(
                    Icon::Terminal,
                    format!("终端 {}1", cmd_key_label()),
                    tool == Tool::Terminal,
                    term_rail_badge(term_unread, ssh_n, tool == Tool::Terminal),
                    Message::Nav(Page::Terminal),
                ),
                rail_btn(
                    Icon::Note,
                    format!("笔记 {}2", cmd_key_label()),
                    tool == Tool::Notes,
                    None,
                    Message::Nav(Page::Notes),
                ),
                rail_btn(
                    Icon::Key,
                    format!("钥匙串 {}3", cmd_key_label()),
                    tool == Tool::Keychain,
                    None,
                    Message::Nav(Page::Keychain),
                ),
                rail_btn(
                    Icon::Download,
                    format!("下载 {}4", cmd_key_label()),
                    tool == Tool::Downloads,
                    dl_badge,
                    Message::Nav(Page::Tasks),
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
                    .style(nav_style(false))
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
                    .style(nav_style(false))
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

    /// 每工具侧栏：下载/Telegram 用下载侧栏；终端与文件用内嵌
    /// 侧栏（这里留空）。折叠时整个不渲染，工作区占满。
    fn tool_sidebar(&self) -> Element<'_, Message> {
        if self.sidebar_collapsed {
            return container(text(""))
                .width(Length::Fixed(0.0))
                .height(Fill)
                .into();
        }
        match self.tool() {
            Tool::Downloads => self.sidebar_frame(self.downloads_sidebar()),
            Tool::Notes => self.sidebar_frame(self.notes_sidebar()),
            Tool::Terminal | Tool::Keychain => container(text(""))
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

    /// 工作区：标签栏 + 工具栏 + 中心。
    fn workspace(&self) -> Element<'_, Message> {
        let tool = self.tool();
        let mut col = column![].spacing(0).height(Fill);
        // 终端工具的会话标签在标题栏里，工作区不再重复标签栏；
        // 笔记页自带工具栏，同样不重复。
        if tool != Tool::Terminal && tool != Tool::Notes && tool != Tool::Keychain {
            col = col.push(self.workspace_tabbar());
            col = col.push(self.workspace_toolbar());
        }
        col = col.push(row![self.main()].spacing(0).height(Fill));
        container(col).width(Fill).height(Fill).into()
    }

    fn workspace_tabbar(&self) -> Element<'_, Message> {
        let (label, sub) = match self.page {
            Page::Tasks => ("全部任务", "下载"),
            Page::Telegram => ("Telegram", "频道与视频"),
            Page::Terminal => ("终端", ""),
            Page::Notes => ("笔记", "Markdown"),
            Page::Keychain => ("钥匙串", "凭据"),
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
            _ => container(text("")).width(Fill).into(),
        }
    }

    /// 笔记侧栏（0.11.0）：标题 + 新建/刷新纯图标键 + 搜索 + 列表。
    /// 设计参考 Navop Notes 左列，代码自写。
    fn notes_sidebar(&self) -> Element<'_, Message> {
        let icon_btn = |ic: Icon, tip_str: &'static str, msg: Message| -> Element<'_, Message> {
            tip_text(
                button(container(icon(ic, 15.0)).padding(2))
                    .padding([4, 6])
                    .style(button::text)
                    .on_press(msg),
                tip_str,
            )
        };
        let q = self.notes.search.trim().to_lowercase();
        let mut list = column![].spacing(2);
        let mut shown = 0usize;
        for n in &self.notes.notes {
            if !q.is_empty()
                && !n.title.to_lowercase().contains(&q)
                && !n.file_name.to_lowercase().contains(&q)
            {
                continue;
            }
            shown += 1;
            let active = self.notes.selected.as_deref() == Some(&n.file_name);
            let mut row_items = row![
                icon(Icon::Note, 14.0),
                text(truncate_name(&n.title)).size(12.5),
                space::horizontal(),
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center);
            if active {
                row_items = row_items
                    .push(icon_btn(
                        Icon::Pencil,
                        "重命名",
                        Message::NoteRenameOpen(n.file_name.clone()),
                    ))
                    .push(icon_btn(
                        Icon::Trash,
                        "删除",
                        Message::NoteDeleteOpen(n.file_name.clone()),
                    ));
            }
            list = list.push(
                button(row_items)
                    .width(Fill)
                    .padding([7, 10])
                    .style(nav_style(active))
                    .on_press(Message::NoteSelect(n.file_name.clone())),
            );
        }
        if shown == 0 {
            list = list.push(
                container(text(if self.notes.notes.is_empty() {
                    "还没有笔记，点右上角 ＋ 新建。"
                } else {
                    "没有匹配的笔记。"
                }).size(12))
                .padding([10, 10]),
            );
        }
        container(
            column![
                row![
                    text("笔记").size(13),
                    space::horizontal(),
                    icon_btn(Icon::Plus, "新建笔记", Message::NoteNew),
                    icon_btn(Icon::Refresh, "刷新", Message::NoteRefresh),
                ]
                .spacing(2)
                .align_y(iced::alignment::Vertical::Center),
                text_input("搜索笔记…", &self.notes.search)
                    .on_input(Message::NoteSearch)
                    .padding(INPUT_PADDING),
                scrollable(list).height(Fill),
                text(format!("共 {} 篇 · {}", self.notes.notes.len(), self.notes_dir_path().display())).size(11),
            ]
            .spacing(8)
            .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .padding([12, 12])
        .style(|theme: &Theme| container::Style {
            background: Some(iced::Background::Color(
                theme.extended_palette().background.weak.color,
            )),
            ..Default::default()
        })
        .into()
    }

    /// 笔记页（1.0.24 合并即时编辑，照 WPS/飞书）：无顶栏
    /// 分段/保存键，工具栏图标排 + 单一渲染面点块原地编辑，
    /// 自动保存恒开，状态在页脚。
    fn notes_page(&self) -> Element<'_, Message> {
        let body: Element<'_, Message> = if self.notes.selected.is_none() {
            center(
                column![
                    text("还没有打开的笔记").size(14),
                    button(
                        row![icon(Icon::Plus, 13.0), text("新建笔记").size(12.5)]
                            .spacing(5)
                            .align_y(iced::alignment::Vertical::Center),
                    )
                    .padding([6, 12])
                    .style(button::primary)
                    .on_press(Message::NoteNew),
                ]
                .spacing(10)
                .align_x(iced::alignment::Horizontal::Center),
            )
            .width(Fill)
            .height(Fill)
            .into()
        } else if self.notes.source_mode {
            self.notes_editor()
        } else {
            self.notes_rendered()
        };
        // 1.0.30 WPS：目录在左、效率指南在右。
        let mut main_row = row![].spacing(0).height(Fill);
        if self.store.auth.notes_outline_open {
            main_row = main_row.push(self.notes_outline_panel());
        }
        main_row = main_row.push(body);
        if self.notes.guide_open {
            main_row = main_row.push(self.notes_guide_panel());
        }
        // 1.0.23 工具栏照云文档截图：纯图标排（悬停出说明），
        // 插入项收进 ⊕插入 下拉，点开才显示，不再一排铺开。
        // 1.0.32 WPS：源码面工具栏置灰禁用（撤销/样式/格式/列表/
        // 插入全灰），只有查找可用；渲染面照常。
        let tb_disabled = self.notes.source_mode;
        let tb = move |glyph: &'static str, tip_s: &'static str, act: &'static str| -> Element<'_, Message> {
            let btn = button(text(glyph).size(14)).padding([4, 7]);
            let btn = if tb_disabled {
                btn.style(note_toolbar_disabled_style)
            } else {
                btn.style(ghost_style).on_press(Message::NoteToolbar(act))
            };
            tip_text(btn, tip_s)
        };
        let sep = || -> Element<'_, Message> {
            container(text(""))
                .width(Length::Fixed(1.0))
                .height(Length::Fixed(18.0))
                .style(|theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(
                        theme.extended_palette().background.strong.color,
                    )),
                    ..Default::default()
                })
                .into()
        };
        let styles: Vec<String> = ["T 正文","H1","H2","H3","H4","H5","H6"].iter().map(|x| x.to_string()).collect();
        // pick_list 无禁用态，源码面换同尺寸置灰按钮占位。
        let style_el: Element<'_, Message> = if tb_disabled {
            button(text("T 正文  ⌄").size(12.5)).padding([4, 8])
                .width(Length::Fixed(86.0)).style(note_toolbar_disabled_style).into()
        } else {
            pick_list(styles, Some("T 正文".to_string()), Message::NoteStyle)
                .text_size(12.5).padding([4, 8]).width(Length::Fixed(86.0)).into()
        };
        let toolbar = container(row![
            tb("↩", "撤销", "undo"), tb("↪", "重做", "redo"), sep(),
            style_el,
            tb("B", "粗体", "bold"), tb("I", "斜体", "italic"),
            tb("S̶", "删除线", "strike"),
            tb("U̲", "下划线", "underline"),
            // 1.0.55 高亮与字体色合并为一个 A⌄ 下拉（此前两个
            // A 按钮并排）：点开选高亮/字体颜色/背景颜色/恢复
            // 默认。1.0.58 重打：按钮 A 去掉高亮黄底，与 B/I
            // 同样素面（下拉内高亮项仍黄底 A）。
            tip_text(
                {
                    let btn = button(row![
                        text("A").size(14),
                        text("⌄").size(10),
                    ].spacing(1).align_y(iced::alignment::Vertical::Center))
                    .padding([4, 7]);
                    if tb_disabled {
                        btn.style(note_toolbar_disabled_style)
                    } else {
                        btn.style(if self.notes.color_open { button::primary } else { ghost_style })
                            .on_press(Message::NoteColorToggle)
                    }
                },
                "高亮 / 字体颜色 / 背景颜色",
            ),
            tb("</>", "行内代码", "code"),
            tip_text(
                {
                    let btn = button(container(icon(Icon::Link, 15.0)).padding(1)).padding([4, 7]);
                    if tb_disabled {
                        btn.style(note_toolbar_disabled_style)
                    } else {
                        btn.style(ghost_style).on_press(Message::NoteToolbar("link"))
                    }
                },
                "超链接",
            ),
            // 1.0.36 WPS 清除样式（橡皮，源码面随工具栏置灰）。
            tb("⌫", "清除样式", "clear_style"),
            sep(),
            tb("•≡", "无序列表", "ul"), tb("1≡", "有序列表", "ol"), tb("☑", "任务列表", "task"),
            space::horizontal(),
            {
                let btn = button(row![text("⊕").size(14), text("插入").size(12.5)].spacing(4)
                    .align_y(iced::alignment::Vertical::Center))
                    .padding([4, 10]);
                if tb_disabled {
                    btn.style(note_toolbar_disabled_style)
                } else {
                    btn.style(if self.notes.insert_open { button::primary } else { ghost_style })
                        .on_press(Message::NoteInsertToggle)
                }
            },
            tip_text(
                button(container(icon(Icon::Search, 15.0)).padding(1)).padding([4, 7])
                    .style(if self.notes.find_open { button::primary } else { ghost_style })
                    .on_press(Message::NoteFindToggle),
                "查找/替换",
            ),
        ].spacing(3).align_y(iced::alignment::Vertical::Center))
        .width(Fill).padding([6, 12]);
        // ⊕插入 下拉菜单（浮层，点项插入并关闭；再点 ⊕ 关闭）
        let insert_menu: Element<'_, Message> = if self.notes.insert_open && !self.notes.source_mode {
            let item = |glyph: &'static str, label: &'static str, act: &'static str| -> Element<'_, Message> {
                button(row![text(glyph).size(13).width(Length::Fixed(22.0)), text(label).size(12.5)]
                    .spacing(6).align_y(iced::alignment::Vertical::Center))
                    .width(Fill).padding([7, 12]).style(button::text)
                    .on_press(Message::NoteInsert(act)).into()
            };
            container(column![
                item("▣", "图片", "image"),
                item("▦", "表格", "table"),
                item("{}", "代码块", "codeblock"),
                item("❝", "引用", "quote"),
                item("↗", "超链接", "link"),
                item("—", "分隔线", "hr"),
                item("fx", "行内公式", "formula"),
                item("fx", "公式块", "formula_block"),
                item("◇", "Mermaid 图表", "mermaid"),
                item("⧉", "流程图", "flowchart"),
            ].spacing(0))
            .width(Length::Fixed(190.0))
            .padding([6, 0])
            .style(|theme: &Theme| container::Style {
                background: Some(iced::Background::Color(
                    theme.extended_palette().background.base.color,
                )),
                border: iced::Border {
                    color: theme.extended_palette().background.strong.color,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                shadow: iced::Shadow {
                    color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.22),
                    offset: iced::Vector::new(0.0, 4.0),
                    blur_radius: 14.0,
                },
                ..Default::default()
            })
            .into()
        } else {
            space::vertical().height(Length::Fixed(0.0)).into()
        };
        // 1.0.54 A 颜色下拉（照飞书云文档截图）：字体颜色一排
        // 彩色 A、背景颜色两排色块、恢复默认。点色块给选区套
        // <span style="color/background-color:#…"> 并关弹窗。
        let color_menu: Element<'_, Message> = if self.notes.color_open && !self.notes.source_mode {
            let rgb = |hex: &'static str| {
                let v = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
                iced::Color::from_rgb8((v >> 16) as u8, (v >> 8) as u8, v as u8)
            };
            let fg_btn = |hex: &'static str| -> Element<'_, Message> {
                button(text("A").size(14).color(rgb(hex)))
                    .padding([3, 7]).style(ghost_style)
                    .on_press(Message::NoteColorPick(false, Some(hex))).into()
            };
            let bg_btn = |hex: &'static str| -> Element<'_, Message> {
                button(container(space::horizontal()).width(Length::Fixed(18.0))
                    .height(Length::Fixed(18.0))
                    .style(move |_t: &Theme| container::Style {
                        background: Some(iced::Background::Color(rgb(hex))),
                        border: iced::Border { radius: 3.0.into(), ..Default::default() },
                        ..Default::default()
                    }))
                    .padding(2).style(ghost_style)
                    .on_press(Message::NoteColorPick(true, Some(hex))).into()
            };
            container(column![
                text("高亮").size(11.5),
                row![
                    button(container(text("A").size(13)).padding([0, 4])
                        .style(|_t: &Theme| container::Style {
                            background: Some(iced::Background::Color(
                                iced::Color::from_rgb(1.0, 0.92, 0.45))),
                            border: iced::Border { radius: 2.0.into(), ..Default::default() },
                            ..Default::default()
                        }))
                        .padding([3, 7]).style(ghost_style)
                        .on_press(Message::NoteHighlightPick),
                    text("==文字==").size(11.5),
                ].spacing(6).align_y(iced::alignment::Vertical::Center),
                text("字体颜色").size(11.5),
                row![
                    fg_btn("#1F2329"), fg_btn("#8F959E"), fg_btn("#D83931"),
                    fg_btn("#DE7802"), fg_btn("#D9A400"), fg_btn("#2EA121"),
                    fg_btn("#245BDB"), fg_btn("#7B2CBF"),
                ].spacing(2),
                text("背景颜色").size(11.5),
                row![
                    bg_btn("#F2F3F5"), bg_btn("#FDE2E2"), bg_btn("#FEEBD6"),
                    bg_btn("#FFF3C4"), bg_btn("#DFF5D2"), bg_btn("#DCEBFD"),
                    bg_btn("#E9E2FD"), bg_btn("#E8E8E8"),
                ].spacing(2),
                row![
                    bg_btn("#DEE0E3"), bg_btn("#BBBFC4"), bg_btn("#F76964"),
                    bg_btn("#FF9A3D"), bg_btn("#FFD60A"), bg_btn("#5BD45B"),
                    bg_btn("#6EA8FE"), bg_btn("#B388FF"),
                ].spacing(2),
                button(text("恢复默认").size(12)).width(Fill).padding([5, 0])
                    .style(ghost_style)
                    .on_press(Message::NoteColorPick(false, None)),
            ].spacing(6))
            .width(Length::Fixed(268.0))
            .padding(12)
            .style(|theme: &Theme| container::Style {
                background: Some(iced::Background::Color(
                    theme.extended_palette().background.base.color,
                )),
                border: iced::Border {
                    color: theme.extended_palette().background.strong.color,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                shadow: iced::Shadow {
                    color: iced::Color::from_rgba(0.0, 0.0, 0.0, 0.22),
                    offset: iced::Vector::new(0.0, 4.0),
                    blur_radius: 14.0,
                },
                ..Default::default()
            })
            .into()
        } else {
            space::vertical().height(Length::Fixed(0.0)).into()
        };
        let find_bar: Element<'_, Message> = if self.notes.find_open {
            let hits = if self.notes.find_text.is_empty() { 0 } else { self.notes.content.text().matches(&self.notes.find_text).count() };
            let tab = |label: &'static str, r: bool| -> Element<'_, Message> {
                button(text(label).size(12)).padding([4, 12])
                    .style(if self.notes.find_replace_tab == r { button::primary } else { ghost_style })
                    .on_press(Message::NoteFindTab(r)).into()
            };
            let mut bar = row![
                tab("查找", false), tab("替换", true),
                text_input("查找内容", &self.notes.find_text).on_input(Message::NoteFindText).padding(INPUT_PADDING).width(Length::Fixed(200.0)),
                text(format!("{hits} 处")).size(12),
            ].spacing(8).align_y(iced::alignment::Vertical::Center);
            if self.notes.find_replace_tab {
                bar = bar.push(text_input("替换为", &self.notes.replace_text).on_input(Message::NoteReplaceText).padding(INPUT_PADDING).width(Length::Fixed(200.0)))
                    .push(button(text("替换").size(12)).padding([5, 12]).style(ghost_style).on_press(Message::NoteReplaceNext))
                    .push(button(text("全部替换").size(12)).padding([5, 12]).style(button::primary).on_press(Message::NoteReplaceAll));
            }
            bar = bar.push(space::horizontal())
                .push(button(text("✕").size(12)).padding([4, 8]).style(ghost_style).on_press(Message::NoteFindToggle));
            container(bar).width(Fill).padding([6, 12]).into()
        } else { space::vertical().height(Length::Fixed(0.0)).into() };
        let (wcount, _c1, _c2) = notes::word_stats(&self.notes.content.text());
        let theme_names = ["跟随", "纸白", "护眼", "深空"];
        let foot_btn = |label: String, tip_s: &'static str, active: bool, msg: Message| -> Element<'_, Message> {
            tip_text(button(text(label).size(11.5)).padding([3, 8])
                .style(if active { button::primary } else { ghost_style }).on_press(msg), tip_s)
        };
        let footer = container(row![
            foot_btn("☰ 目录".into(), "目录", self.store.auth.notes_outline_open, Message::NoteOutlineToggle),
            foot_btn(if self.notes.source_mode { "</> 源码".into() } else { "▦ 渲染".into() },
                // 1.0.32 WPS 左下角：源码面悬停「退出源码模式」、
                // 渲染面悬停「打开源码模式」。
                if self.notes.source_mode { "退出源码模式" } else { "打开源码模式" },
                self.notes.source_mode, Message::NoteModeToggle),
            foot_btn(format!("{wcount} 字 ⌄"), "字数统计", self.notes.word_popup, Message::NoteWordPopup),
            space::horizontal(),
            text(&self.notes.status).size(11),
            foot_btn("◎ 专注".into(), "专注模式：非当前段变淡", self.notes.focus_mode, Message::NoteFocusToggle),
            foot_btn(format!("◐ {}", theme_names[self.notes.theme_idx]), "笔记主题", self.notes.theme_idx != 0, Message::NoteThemeCycle),
            foot_btn("⚡ 效率指南".into(), "快捷键与 Markdown 语法", self.notes.guide_open, Message::NoteGuideToggle),
        ].spacing(4).align_y(iced::alignment::Vertical::Center))
            .width(Fill).padding([4, 12]);
        let page = column![toolbar, find_bar, main_row, footer].spacing(0).height(Fill);
        let mut layers = stack![page];
        // 1.0.38 弹窗点外关闭（照终端右键菜单 0.13.1 结构）：
        // 全页透明 mouse_area 垫在弹窗下，点弹窗外任意处关闭；
        // 弹窗本体 opaque，点菜单项不透到遮罩。插入/字数同理，
        // 不必再点一次触发键才能缩回。
        if self.notes.insert_open && !self.notes.source_mode {
            layers = layers.push(
                mouse_area(container(text("")).width(Fill).height(Fill))
                    .on_press(Message::NoteInsertToggle),
            );
            layers = layers.push(
                container(opaque(insert_menu)).width(Fill).height(Fill)
                    .align_x(iced::alignment::Horizontal::Right)
                    .padding(iced::Padding { top: 48.0, right: 52.0, bottom: 0.0, left: 0.0 }));
        }
        if self.notes.color_open && !self.notes.source_mode {
            layers = layers.push(
                mouse_area(container(text("")).width(Fill).height(Fill))
                    .on_press(Message::NoteColorToggle),
            );
            layers = layers.push(
                container(opaque(color_menu)).width(Fill).height(Fill)
                    .align_x(iced::alignment::Horizontal::Left)
                    .padding(iced::Padding { top: 48.0, right: 0.0, bottom: 0.0, left: 380.0 }));
        }
        if self.notes.word_popup {
            let (w, c_no, c_yes) = notes::word_stats(&self.notes.content.text());
            let lines = self.notes.content.text().lines().count();
            let popup = container(column![
                text("字数统计").size(13),
                text(format!("字数：{w}")).size(12.5),
                text(format!("字符数（不计空格）：{c_no}")).size(12.5),
                text(format!("字符数（计空格）：{c_yes}")).size(12.5),
                text(format!("行数：{lines}")).size(12.5),
            ].spacing(6)).width(Length::Fixed(230.0)).padding(14)
            .style(|theme: &Theme| container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.base.color)),
                border: iced::Border { color: theme.extended_palette().background.strong.color, width: 1.0, radius: 10.0.into() },
                shadow: iced::Shadow { color: iced::Color::from_rgba(0.0,0.0,0.0,0.22), offset: iced::Vector::new(0.0,4.0), blur_radius: 14.0 },
                ..Default::default()
            });
            layers = layers.push(
                mouse_area(container(text("")).width(Fill).height(Fill))
                    .on_press(Message::NoteWordPopup),
            );
            layers = layers.push(container(opaque(popup)).width(Fill).height(Fill)
                .align_x(iced::alignment::Horizontal::Left)
                .align_y(iced::alignment::Vertical::Bottom)
                .padding(iced::Padding { top: 0.0, right: 0.0, bottom: 40.0, left: 130.0 }));
        }
        layers.into()
    }

    /// 1.0.28 WPS 式全文编辑器：一个编辑面装下整篇笔记，
    /// 左键拖选可跨段/选全文、⌘A 全选、任意位置直接打字；
    /// Markdown 语法高亮（标题粗体着色、标记/链接/代码着色；
    /// iced 高亮只能改颜色与字体，标题不放大字号）。
    /// 表格/代码/任务就是编辑器里的 Markdown 文本，不再有
    /// 块把手、gutter、斜杠菜单、表格控制行。
    fn notes_editor(&self) -> Element<'_, Message> {
        // 1.0.30 WPS 源码面：行号槽 + 全文编辑器同在外层滚动里
        // （编辑器高度按行数撑满，行号与正文同滚不脱节；不折行）。
        let lines = self.notes.content.line_count().max(1);
        let line_h = 14.5 * 1.65;
        let total_h = lines as f32 * line_h + 56.0;
        let cursor_line = self.notes.content.cursor().position.line;
        // 1.0.37 全文传给高亮器：跨行标记按全文配对着色
        let focus = (
            self.notes.focus_mode,
            cursor_line,
            self.notes.content.text(),
        );
        let theme_colors = self.notes_theme_colors();
        let editor = text_editor(&self.notes.content)
            .id(iced::widget::Id::new("note-editor"))
            .size(14.5)
            .line_height(1.65)
            .height(Length::Fixed(total_h))
            .padding([28, 24])
            .wrapping(iced::widget::text::Wrapping::None)
            .placeholder("开始写…支持 Markdown：# 标题、**粗体**、- 列表、| 表格 |")
            .on_action(Message::NoteEditorAction)
            .highlight_with::<MdHighlighter>(focus, md_highlight_format)
            .style(move |theme: &Theme, _status| iced::widget::text_editor::Style {
                background: iced::Background::Color(iced::Color::TRANSPARENT),
                border: iced::Border::default(),
                placeholder: theme.extended_palette().background.strong.color,
                value: theme_colors.map(|(_, fg)| fg)
                    .unwrap_or(theme.extended_palette().background.base.text),
                selection: theme.extended_palette().primary.weak.color,
            });
        let mut gutter = column![].spacing(0).padding(iced::Padding { top: 28.0, right: 8.0, bottom: 28.0, left: 0.0 });
        for n in 1..=lines {
            gutter = gutter.push(container(text(n.to_string()).size(11)
                .color(if n - 1 == cursor_line { iced::Color::from_rgb(0.10, 0.45, 0.95) }
                       else { iced::Color::from_rgba(0.55, 0.55, 0.55, 0.7) }))
                .height(Length::Fixed(line_h)).align_y(iced::alignment::Vertical::Center)
                .align_x(iced::alignment::Horizontal::Right));
        }
        let inner = container(row![
            container(gutter).width(Length::Fixed(44.0)),
            container(editor).width(Fill),
        ].spacing(0)).width(Fill).max_width(900.0);
        let page = container(scrollable(container(inner).width(Fill)
            .align_x(iced::alignment::Horizontal::Center)).height(Fill)
            .id(iced::widget::Id::new("note-scroll"))
            .on_scroll(Message::NoteScrollViewport))
            .width(Fill).height(Fill);
        match theme_colors {
            Some((bg, _)) => page.style(move |_t: &Theme| container::Style {
                background: Some(iced::Background::Color(bg)), ..Default::default()
            }).into(),
            None => page.into(),
        }
    }

    /// 1.0.30 笔记主题色（bg, fg）：0 跟随系统返回 None。
    fn notes_theme_colors(&self) -> Option<(iced::Color, iced::Color)> {
        match self.notes.theme_idx {
            1 => Some((iced::Color::from_rgb(0.99, 0.99, 0.98), iced::Color::from_rgb(0.13, 0.13, 0.14))),
            2 => Some((iced::Color::from_rgb(0.93, 0.96, 0.90), iced::Color::from_rgb(0.16, 0.20, 0.16))),
            3 => Some((iced::Color::from_rgb(0.07, 0.08, 0.12), iced::Color::from_rgb(0.88, 0.90, 0.95))),
            _ => None,
        }
    }

    /// 1.0.30 WPS 渲染面（默认）：标题大字、表格渲染、任务
    /// 可勾、代码卡片。1.0.32 点任意段在渲染面原地编辑
    /// （不进源码，段编辑器同字号/行高/内边距、无框线防抖），
    /// 工具栏作用于段选区；全文拖选在源码面。
    /// 1.0.36 渲染面 = 自研文本画布；布局异常（空行表）回退
    /// 旧渲染面，源码面始终可用，不半坏交付。
    fn notes_rendered(&self) -> Element<'_, Message> {
        let lay = self.notes_canvas_layout();
        if lay.rows.is_empty() && !self.notes.content.text().trim().is_empty() {
            return self.notes_rendered_legacy();
        }
        let theme_colors = self.notes_theme_colors();
        let height = lay.height + note_canvas::PAD_Y;
        let program = NoteCanvasProgram {
            layout: lay,
            cursor: self.notes.canvas_cursor,
            anchor: self.notes.canvas_anchor,
            focused: self.notes.canvas_focused,
            focus_mode: self.notes.focus_mode,
            fg: theme_colors.map(|(_, fg)| fg),
            notes_dir: self.notes_dir_path(),
            body_font: note_canvas::resolved_fonts(
                &self.store.auth.notes_font,
                &self.store.auth.notes_code_font,
            )
            .0,
            code_font: note_canvas::resolved_fonts(
                &self.store.auth.notes_font,
                &self.store.auth.notes_code_font,
            )
            .1,
        };
        let canvas = iced::widget::canvas(program)
            .width(Fill)
            .height(Length::Fixed(height.max(200.0)));
        let page = container(scrollable(canvas).height(Fill)
            .id(iced::widget::Id::new("note-scroll-rendered"))
            .on_scroll(Message::NoteScrollViewport))
            .width(Fill).height(Fill);
        match theme_colors {
            Some((bg, _fg)) => page.style(move |_t: &Theme| container::Style {
                background: Some(iced::Background::Color(bg)), ..Default::default()
            }).into(),
            None => page.into(),
        }
    }

    fn notes_rendered_legacy(&self) -> Element<'_, Message> {
        let src = self.notes.content.text();
        let cursor_line = self.notes.content.cursor().position.line;
        let theme_colors = self.notes_theme_colors();
        let mut col = column![].spacing(6).width(Fill);
        // 1.0.33 跨段选区高亮（只加底色，不改布局）。
        let sel_range = self.notes.rendered_sel.map(|(a, b)| (a.min(b), a.max(b)));
        let sel_bg = move |line: usize| -> Option<iced::Color> {
            sel_range.filter(|(lo, hi)| line >= *lo && line <= *hi)
                .map(|_| iced::Color::from_rgba(0.25, 0.50, 0.95, 0.28))
        };
        // 1.0.34 渲染窗口化（WPS 同理只渲染可见区）：长笔记
        // 此前每次鼠标移动/拖选都全量重建所有段的富文本，
        // 是拖选卡顿主因。只建视口上下 900px 内的段，窗口外
        // 等高占位；编辑段与代码围栏整块纳入窗口不切断。
        let all_lines: Vec<&str> = src.lines().collect();
        let offs = self.notes_line_offsets(&src);
        let (mut win_start, mut win_end, _, _) = note_visible_window(
            &offs, self.notes.scroll_y, self.notes.viewport_h, 900.0);
        if let Some(edit) = &self.notes.rendered_edit {
            win_start = win_start.min(edit.line);
            win_end = win_end.max((edit.line + edit.span).min(all_lines.len()));
        }
        // 窗口起点落在围栏内：回退到围栏起始行整块渲染。
        {
            let mut fence_open: Option<usize> = None;
            for (i, raw) in all_lines.iter().enumerate().take(win_start) {
                let t = raw.trim();
                if t.starts_with("```") || t.starts_with("~~~") {
                    fence_open = if fence_open.is_some() { None } else { Some(i) };
                }
            }
            if let Some(fs) = fence_open { win_start = fs; }
        }
        let top_spacer = offs.get(win_start).copied().unwrap_or(0.0);
        let total_h = offs.last().copied().unwrap_or(0.0);
        let bottom_spacer = (total_h - offs.get(win_end).copied().unwrap_or(total_h)).max(0.0);
        if top_spacer > 0.0 {
            col = col.push(space::vertical().height(Length::Fixed(top_spacer)));
        }
        let mut in_fence = false;
        let mut fence_buf: Vec<String> = Vec::new();
        let mut fence_start = 0usize;
        let mut skip_until = 0usize;
        for (i, raw) in all_lines.iter().enumerate().take(win_end).skip(win_start) {
            let raw = *raw;
            if i < skip_until { continue; }
            // 1.0.32 正在原地编辑的段：同字号/行高/内边距的
            // 无框编辑器占位，其余段照常渲染（不进源码、不抖）。
            if let Some(edit) = &self.notes.rendered_edit {
                if edit.line == i {
                    skip_until = i + edit.span;
                    let t0 = raw.trim();
                    let hashes = t0.chars().take_while(|c| *c == '#').count();
                    let (size, font, pad): (f32, iced::Font, [u16; 2]) =
                        if t0.starts_with("```") || t0.starts_with("~~~") {
                            (12.5, iced::Font::MONOSPACE, [10, 14])
                        } else if (1..=6).contains(&hashes) && t0[hashes..].starts_with(' ') {
                            ([28.0, 22.0, 18.0, 16.0, 15.0, 14.0][hashes - 1],
                             iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::default() },
                             [6, 0])
                        } else if t0.starts_with('|') {
                            (13.0, iced::Font::MONOSPACE, [7, 10])
                        } else {
                            (14.5, iced::Font::default(), [2, 0])
                        };
                    let editor = text_editor(&edit.content)
                        .id(iced::widget::Id::new("note-rendered-editor"))
                        .size(size)
                        .font(font)
                        .line_height(1.65)
                        .height(iced::Length::Shrink)
                        .padding(pad)
                        .on_action(Message::NoteRenderedEditAction)
                        .style(move |theme: &Theme, _status| iced::widget::text_editor::Style {
                            background: iced::Background::Color(iced::Color::TRANSPARENT),
                            border: iced::Border::default(),
                            placeholder: theme.extended_palette().background.strong.color,
                            value: theme_colors.map(|(_, fg)| fg)
                                .unwrap_or(theme.extended_palette().background.base.text),
                            selection: theme.extended_palette().primary.weak.color,
                        });
                    col = col.push(container(editor).width(Fill));
                    continue;
                }
            }
            let t = raw.trim();
            if t.starts_with("```") || t.starts_with("~~~") {
                if in_fence {
                    let code = fence_buf.join("\n");
                    col = col.push(mouse_area(container(text(code).size(12.5).font(iced::Font::MONOSPACE))
                        .width(Fill).padding([10, 14])
                        .style(|theme: &Theme| container::Style {
                            background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                            border: iced::Border { radius: 8.0.into(), ..Default::default() },
                            ..Default::default()
                        })).on_press(Message::NoteRenderedClick(fence_start)));
                    fence_buf.clear();
                } else { fence_start = i; }
                in_fence = !in_fence;
                continue;
            }
            if in_fence { fence_buf.push(raw.to_string()); continue; }
            let _ = fence_start;
            if t.is_empty() { col = col.push(space::vertical().height(Length::Fixed(8.0))); continue; }
            let dim = self.notes.focus_mode && i != cursor_line;
            let alpha = if dim { 0.35 } else { 1.0 };
            // 分隔线
            if t == "---" || t == "***" || t == "___" {
                col = col.push(container(text("")).width(Fill).height(Length::Fixed(1.0))
                    .style(|theme: &Theme| container::Style {
                        background: Some(iced::Background::Color(theme.extended_palette().background.strong.color)),
                        ..Default::default()
                    }));
                continue;
            }
            // 表格行（分隔行跳过）
            if t.starts_with('|') && t.ends_with('|') {
                let cells: Vec<&str> = t.trim_matches('|').split('|').map(|c| c.trim()).collect();
                if cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')) { continue; }
                let mut r = row![].spacing(0);
                for c in cells {
                    r = r.push(container(note_rich(c, 13.0, alpha)).width(Fill).padding([7, 10])
                        .style(|theme: &Theme| container::Style {
                            border: iced::Border { color: theme.extended_palette().background.strong.color, width: 0.5, radius: 0.0.into() },
                            ..Default::default()
                        }));
                }
                let bg = sel_bg(i);
                col = col.push(mouse_area(container(r).width(Fill)
                    .style(move |_t: &Theme| container::Style {
                        background: bg.map(iced::Background::Color), ..Default::default()
                    })).on_press(Message::NoteRenderedClick(i)));
                continue;
            }
            // 标题
            let hashes = t.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
                let size = [28.0, 22.0, 18.0, 16.0, 15.0, 14.0][hashes - 1];
                let body = t[hashes..].trim();
                let bg = sel_bg(i);
                // 1.0.36 选区底色只包标题文字宽度，不刷满整行。
                let sel_w = if bg.is_some() {
                    Length::Fixed(note_sel_text_width(&notes::plain_inline(body), size))
                } else { Fill };
                col = col.push(mouse_area(container(
                    container(note_rich_bold(body, size, alpha)).width(sel_w)
                        .style(move |_t: &Theme| container::Style {
                            background: bg.map(iced::Background::Color), ..Default::default()
                        }))
                    .width(Fill).padding([6, 0]))
                    .on_press(Message::NoteRenderedClick(i)));
                continue;
            }
            // 任务
            if let Some(rest) = t.strip_prefix("- [ ] ").or_else(|| t.strip_prefix("- [x] ")).or_else(|| t.strip_prefix("- [X] ")) {
                let done = !t.starts_with("- [ ]");
                let bg = sel_bg(i);
                let sel_w = if bg.is_some() {
                    Length::Fixed(note_sel_text_width(&notes::plain_inline(rest), 14.5) + 34.0)
                } else { Fill };
                col = col.push(container(container(row![
                    checkbox(done).on_toggle(move |_| Message::NoteTaskToggle(i)),
                    mouse_area(note_rich(rest, 14.5, alpha)).on_press(Message::NoteRenderedClick(i)),
                ].spacing(8).align_y(iced::alignment::Vertical::Center)).width(sel_w)
                    .style(move |_t: &Theme| container::Style {
                        background: bg.map(iced::Background::Color), ..Default::default()
                    })).width(Fill));
                continue;
            }
            // 图片独占行真渲染
            if t.starts_with("![") {
                if let Some(open) = t.find("](") {
                    if let Some(close) = t[open..].find(')') {
                        let rel = &t[open + 2..open + close];
                        let path = self.notes_dir_path().join(rel);
                        if path.exists() {
                            col = col.push(mouse_area(container(
                                iced::widget::image(iced::widget::image::Handle::from_path(path))
                                    .height(Length::Fixed(240.0)))
                                .width(Fill).align_x(iced::alignment::Horizontal::Center))
                                .on_press(Message::NoteRenderedClick(i)));
                            continue;
                        }
                    }
                }
            }
            // 列表 / 引用 / 段落
            let (prefix, body) = if let Some(r) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                ("•  ", r)
            } else if let Some(r) = t.strip_prefix("> ") {
                ("▎ ", r)
            } else { ("", t) };
            let line_text = format!("{prefix}{body}");
            let bg = sel_bg(i);
            // 1.0.36 选区底色只包文字宽度（ads 不再整宽蓝），
            // 外层仍整宽可点进编辑。
            let sel_w = if bg.is_some() {
                Length::Fixed(note_sel_text_width(&notes::plain_inline(&line_text), 14.5))
            } else { Fill };
            col = col.push(mouse_area(container(
                container(note_rich(&line_text, 14.5, alpha)).width(sel_w)
                    .style(move |_t: &Theme| container::Style {
                        background: bg.map(iced::Background::Color), ..Default::default()
                    }))
                .width(Fill).padding([2, 0]))
                .on_press(Message::NoteRenderedClick(i)));
        }
        if in_fence && !fence_buf.is_empty() {
            col = col.push(text(fence_buf.join("\n")).size(12.5).font(iced::Font::MONOSPACE));
        }
        if bottom_spacer > 0.0 {
            col = col.push(space::vertical().height(Length::Fixed(bottom_spacer)));
        }
        if src.trim().is_empty() && self.notes.rendered_edit.is_none() {
            col = col.push(mouse_area(text("点这里开始写…").size(14.5))
                .on_press(Message::NoteRenderedClick(0)));
        }
        let inner = container(col).width(Fill).max_width(800.0).padding([28, 36]);
        let page = container(scrollable(container(inner).width(Fill)
            .align_x(iced::alignment::Horizontal::Center)).height(Fill)
            .id(iced::widget::Id::new("note-scroll-rendered"))
            .on_scroll(Message::NoteScrollViewport))
            .width(Fill).height(Fill);
        match theme_colors {
            Some((bg, _fg)) => page.style(move |_t: &Theme| container::Style {
                background: Some(iced::Background::Color(bg)), ..Default::default()
            }).into(),
            None => page.into(),
        }
    }

    /// 效率指南：功能 / 快捷键 / Markdown 语法（1.0.53 表格整理）。
    fn notes_guide_panel(&self) -> Element<'_, Message> {
        let rows: [(&str, &str, &str); 17] = [
            ("粗体", "工具栏 B", "**文字**"), ("斜体", "工具栏 I", "*文字*"),
            ("删除线", "工具栏 S", "~~文字~~"), ("行内代码", "工具栏 </>", "`代码`"),
            ("超链接", "工具栏 🔗", "[文字](url)"), ("高亮", "工具栏 A⌄", "==文字=="),
            ("正文", "T 正文", "纯文本"), ("标题一", "T → H1", "# 标题"),
            ("标题二", "T → H2", "## 标题"), ("标题三", "T → H3", "### 标题"),
            ("无序列表", "—", "- 项目"), ("有序列表", "—", "1. 项目"),
            ("任务列表", "—", "- [ ] 待办"), ("分隔线", "—", "---"),
            ("下划线", "工具栏 U", "<u>文字</u>"),
            ("字体/背景色", "工具栏 A⌄", "<span …>文字</span>"),
            ("清除样式", "工具栏 ⌫", "选中后点橡皮"),
        ];
        // 1.0.57 三列同字体同行高定高：第三列此前 MONOSPACE
        // 基线/行高与前两列不同，符号上下错位；现统一默认字体、
        // line_height 1.0、定高 18，整行 align center 对齐。
        let cell = |t: &str, w: f32| text(t.to_string()).size(12).line_height(1.0)
            .width(Length::Fixed(w)).height(Length::Fixed(18.0))
            .align_y(iced::alignment::Vertical::Center)
            .wrapping(iced::widget::text::Wrapping::None);
        let mut list = column![
            row![text("效率指南").size(13), space::horizontal(),
                button(text("✕").size(12)).padding([2, 6]).style(ghost_style)
                    .on_press(Message::NoteGuideToggle)]
                .align_y(iced::alignment::Vertical::Center),
            row![cell("功能", 84.0), cell("快捷键", 104.0), cell("Markdown", 160.0)]
                .spacing(8).padding([4, 8])
                .align_y(iced::alignment::Vertical::Center),
        ].spacing(4);
        for (i, (name, key, md)) in rows.iter().enumerate() {
            let row = row![cell(name, 84.0), cell(key, 104.0), cell(md, 160.0)]
                .spacing(8).align_y(iced::alignment::Vertical::Center);
            list = list.push(container(row).width(Fill).padding([5, 8]).style(
                move |theme: &Theme| container::Style {
                    background: (i % 2 == 0).then(|| iced::Background::Color(
                        theme.extended_palette().background.base.color)),
                    border: iced::Border { radius: 6.0.into(), ..Default::default() },
                    ..Default::default()
                }));
        }
        for line in ["表格：| 列1 | 列2 |  /  |---|---|", "代码块：``` 包住代码",
                     "图片：⊕插入 → 图片"] {
            list = list.push(container(text(line).size(11.5)
                .wrapping(iced::widget::text::Wrapping::None)).padding([2, 8]));
        }
        list = list.push(container(text(format!("{0}A 全选（源码面）· {0}S 立即保存", cmd_key_label()))
            .size(11.5).wrapping(iced::widget::text::Wrapping::None)).padding([2, 8]));
        container(scrollable(list).height(Fill))
            .width(Length::Fixed(380.0)).height(Fill).padding([12, 12])
            .style(|theme: &Theme| container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                ..Default::default()
            }).into()
    }

    /// 大纲面板（0.11.0）：标题按级别缩进，点一条跳过去；
    /// 无标题显示「暂无标题」（照 Navop 空态文案）。
    fn notes_outline_panel(&self) -> Element<'_, Message> {
        let items = notes::outline(&self.notes.content.text());
        let mut list = column![].spacing(1);
        if items.is_empty() {
            list = list.push(container(text("暂无标题").size(12)).padding([8, 10]));
        }
        for item in &items {
            list = list.push(
                button(
                    text(truncate_name(&item.text))
                        .size(if item.level <= 1 { 12.5 } else { 12.0 }),
                )
                .width(Fill)
                .padding([5, 10 + (item.level.saturating_sub(1) as u16) * 12])
                .style(button::text)
                .on_press(Message::NoteOutlineJump(item.line)),
            );
        }
        container(
            column![
                text("目录").size(13),
                scrollable(list).height(Fill),
            ]
            .spacing(8)
            .height(Fill),
        )
        .width(Length::Fixed(220.0))
        .height(Fill)
        .padding([12, 10])
        .style(|theme: &Theme| container::Style {
            background: Some(iced::Background::Color(
                theme.extended_palette().background.weak.color,
            )),
            ..Default::default()
        })
        .into()
    }

    fn note_rename_dialog(&self) -> Element<'_, Message> {
        container(
            column![
                text("重命名笔记").size(14),
                text_input("笔记标题", &self.notes.rename_text)
                    .id(iced::widget::Id::new("note-rename-input"))
                    .on_input(Message::NoteRenameText)
                    .on_submit(Message::NoteRenameSubmit)
                    .padding(INPUT_PADDING),
                row![
                    space::horizontal(),
                    button(text("取消").size(12))
                        .padding([6, 12])
                        .style(ghost_style)
                        .on_press(Message::NoteRenameCancel),
                    button(text("确定").size(12))
                        .padding([6, 12])
                        .style(button::primary)
                        .on_press(Message::NoteRenameSubmit),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(360.0))
        .padding(14)
        .style(container::rounded_box)
        .into()
    }

    fn note_delete_dialog(&self) -> Element<'_, Message> {
        let title = self
            .notes
            .delete_target
            .as_ref()
            .and_then(|f| {
                self.notes
                    .notes
                    .iter()
                    .find(|n| &n.file_name == f)
                    .map(|n| n.title.clone())
            })
            .unwrap_or_default();
        container(
            column![
                text("删除笔记").size(14),
                text(format!("确定删除「{title}」？文件会从 ~/.hapcd/notes 里删掉，不能恢复。"))
                    .size(12.5),
                row![
                    space::horizontal(),
                    button(text("取消").size(12))
                        .padding([6, 12])
                        .style(ghost_style)
                        .on_press(Message::NoteDeleteCancel),
                    button(text("删除").size(12))
                        .padding([6, 12])
                        .style(button::danger)
                        .on_press(Message::NoteDeleteConfirm),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(380.0))
        .padding(14)
        .style(container::rounded_box)
        .into()
    }

    /// 钥匙串页（0.13.0）：未设置主密码→设置表单；已锁定→解锁表单；
    /// 已解锁→凭据列表。设计参考 Navop 钥匙串页，代码自写。
    fn keychain_page(&self) -> Element<'_, Message> {
        let unlocked = self.keychain.vault.is_some();
        let count = self
            .keychain
            .vault
            .as_ref()
            .map(|v| v.credentials().len())
            .unwrap_or(0);
        let header = container(
            row![
                button(
                    row![icon(Icon::Plus, 13.0), text("新建凭据").size(12.5)]
                        .spacing(5)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .padding([6, 12])
                .style(button::primary)
                .on_press_maybe(unlocked.then_some(Message::CredNew)),
                button(
                    row![icon(Icon::Refresh, 13.0), text("刷新").size(12.5)]
                        .spacing(5)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .padding([6, 12])
                .style(ghost_style)
                .on_press(Message::KeychainRefresh),
                space::horizontal(),
                text_input("按名称、类型或用户名搜索", &self.keychain.search)
                    .on_input(Message::KeychainSearch)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(320.0)),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        )
        .width(Fill)
        .padding([8, 12]);
        let badge = container(
            text(if unlocked { "已解锁" } else { "已锁定" }).size(11),
        )
        .padding([2, 8])
        .style(move |theme: &Theme| {
            let p = theme.palette();
            container::Style {
                background: Some(iced::Background::Color(if unlocked {
                    p.success
                } else {
                    p.danger
                })),
                text_color: Some(iced::Color::WHITE),
                border: iced::Border {
                    radius: 999.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        });
        let mut title_row = row![
            text("钥匙串").size(18),
            badge,
            space::horizontal(),
            text(format!("{count} 条凭据")).size(12),
        ]
        .spacing(10)
        .align_y(iced::alignment::Vertical::Center);
        if unlocked {
            title_row = title_row.push(
                button(text("修改主密码").size(12))
                    .padding([5, 10])
                    .style(ghost_style)
                    .on_press(Message::KeychainChangeOpen),
            );
            title_row = title_row.push(
                button(text("锁定").size(12))
                    .padding([5, 10])
                    .style(ghost_style)
                    .on_press(Message::KeychainLock),
            );
        }
        let mut col = column![
            header,
            container(
                column![
                    title_row,
                    text("敏感字段使用主密钥加密保存（Argon2id + XChaCha20-Poly1305），仅在打开单条凭据进行编辑时解密。")
                        .size(12),
                ]
                .spacing(6),
            )
            .padding([4, 12]),
        ]
        .spacing(4)
        .height(Fill);
        if !self.keychain.status.is_empty() {
            col = col.push(
                container(text(&self.keychain.status).size(12.5)).padding([2, 12]),
            );
        }
        let body: Element<'_, Message> = if !keychain::vault_exists() && !unlocked {
            // 首次使用：设置主密码。
            center(
                container(
                    column![
                        text("设置钥匙串").size(16),
                        text("保存可供连接复用的用户名、密码、私钥和终端自动登录规则。先设置主密码：它用来加密全部凭据，忘记主密码将无法恢复（没有找回通道）。")
                            .size(12.5),
                        text_input("主密码（至少 8 位）", &self.keychain.setup_pw)
                            .on_input(Message::KeychainSetupPw)
                            .on_submit(Message::KeychainSetupSubmit)
                            .secure(true)
                            .padding(INPUT_PADDING),
                        text_input("再输一次主密码", &self.keychain.setup_pw2)
                            .on_input(Message::KeychainSetupPw2)
                            .on_submit(Message::KeychainSetupSubmit)
                            .secure(true)
                            .padding(INPUT_PADDING),
                        button(text("设置主密码并启用").size(13))
                            .padding([7, 14])
                            .style(button::primary)
                            .on_press(Message::KeychainSetupSubmit),
                    ]
                    .spacing(10),
                )
                .width(Length::Fixed(440.0))
                .padding(16)
                .style(container::rounded_box),
            )
            .width(Fill)
            .height(Fill)
            .into()
        } else if !unlocked {
            center(
                container(
                    column![
                        text("钥匙串已锁定").size(16),
                        text("输入主密码解锁。锁定状态下凭据不可见、也不能用于连接。")
                            .size(12.5),
                        text_input("主密码", &self.keychain.unlock_pw)
                            .on_input(Message::KeychainUnlockPw)
                            .on_submit(Message::KeychainUnlockSubmit)
                            .secure(true)
                            .padding(INPUT_PADDING),
                        button(text("解锁").size(13))
                            .padding([7, 14])
                            .style(button::primary)
                            .on_press(Message::KeychainUnlockSubmit),
                    ]
                    .spacing(10),
                )
                .width(Length::Fixed(400.0))
                .padding(16)
                .style(container::rounded_box),
            )
            .width(Fill)
            .height(Fill)
            .into()
        } else {
            let vault = self.keychain.vault.as_ref().expect("unlocked");
            let q = self.keychain.search.trim();
            let mut list = column![].spacing(6);
            let mut shown = 0usize;
            for cred in vault.credentials() {
                if !q.is_empty() && !cred.search_matches(q) {
                    continue;
                }
                shown += 1;
                let mut badges = row![].spacing(6);
                if cred.has_password() {
                    badges = badges.push(cred_badge("密码"));
                }
                if cred.has_key() {
                    badges = badges.push(cred_badge("密钥"));
                }
                if cred.has_expect() {
                    badges = badges.push(cred_badge("自动登录"));
                }
                let user = cred.effective_username();
                list = list.push(
                    container(
                        row![
                            icon(Icon::Key, 18.0),
                            column![
                                text(if cred.name.trim().is_empty() {
                                    "（未命名凭据）".to_string()
                                } else {
                                    cred.name.clone()
                                })
                                .size(13.5),
                                text(if user.is_empty() {
                                    "无用户名".to_string()
                                } else {
                                    user.to_string()
                                })
                                .size(11.5),
                            ]
                            .spacing(2),
                            badges,
                            space::horizontal(),
                            tip_text(
                                button(container(icon(Icon::Pencil, 15.0)).padding(2))
                                    .padding([4, 6])
                                    .style(button::text)
                                    .on_press(Message::CredEdit(cred.id.clone())),
                                "编辑这条凭据",
                            ),
                            tip_text(
                                button(container(icon(Icon::Trash, 15.0)).padding(2))
                                    .padding([4, 6])
                                    .style(button::text)
                                    .on_press(Message::CredDeleteOpen(cred.id.clone())),
                                "删除这条凭据",
                            ),
                        ]
                        .spacing(10)
                        .align_y(iced::alignment::Vertical::Center),
                    )
                    .width(Fill)
                    .padding([10, 12])
                    .style(container::rounded_box),
                );
            }
            if shown == 0 {
                list = list.push(
                    center(
                        column![
                            text(if count == 0 { "设置钥匙串" } else { "没有匹配的凭据" })
                                .size(15),
                            text("保存可供连接复用的用户名、密码、私钥和终端自动登录规则。")
                                .size(12.5),
                            button(
                                row![icon(Icon::Plus, 13.0), text("新建凭据").size(12.5)]
                                    .spacing(5)
                                    .align_y(iced::alignment::Vertical::Center),
                            )
                            .padding([6, 12])
                            .style(button::primary)
                            .on_press(Message::CredNew),
                        ]
                        .spacing(10)
                        .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Fill)
                    .padding([40, 0]),
                );
            }
            scrollable(container(list).width(Fill).padding([8, 12]))
                .width(Fill)
                .height(Fill)
                .into()
        };
        col = col.push(body);
        col.into()
    }

    fn keychain_change_dialog(&self) -> Element<'_, Message> {
        container(
            column![
                text("修改主密码").size(15),
                text("改完后全部凭据用新主密码重新加密；旧主密码立即失效，忘记新主密码无法恢复。")
                    .size(12.5),
                text_input("新主密码（至少 8 位）", &self.keychain.change_pw)
                    .on_input(Message::KeychainChangePw)
                    .on_submit(Message::KeychainChangeSubmit)
                    .secure(true)
                    .padding(INPUT_PADDING),
                text_input("再输一次新主密码", &self.keychain.change_pw2)
                    .on_input(Message::KeychainChangePw2)
                    .on_submit(Message::KeychainChangeSubmit)
                    .secure(true)
                    .padding(INPUT_PADDING),
                row![
                    space::horizontal(),
                    button(text("取消").size(12))
                        .padding([6, 12])
                        .style(ghost_style)
                        .on_press(Message::KeychainChangeCancel),
                    button(text("确定").size(12))
                        .padding([6, 12])
                        .style(button::primary)
                        .on_press(Message::KeychainChangeSubmit),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(420.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    fn cred_delete_dialog(&self) -> Element<'_, Message> {
        let name = self
            .keychain
            .delete_target
            .as_ref()
            .and_then(|id| {
                self.keychain
                    .vault
                    .as_ref()
                    .and_then(|v| v.credentials().iter().find(|c| &c.id == id))
                    .map(|c| c.name.clone())
            })
            .unwrap_or_default();
        container(
            column![
                text("删除凭据").size(15),
                text(format!(
                    "确定删除凭据「{name}」？引用它的已保存主机将改回手动填写，不能恢复。"
                ))
                .size(12.5),
                row![
                    space::horizontal(),
                    button(text("取消").size(12))
                        .padding([6, 12])
                        .style(ghost_style)
                        .on_press(Message::CredDeleteCancel),
                    button(text("删除").size(12))
                        .padding([6, 12])
                        .style(button::danger)
                        .on_press(Message::CredDeleteConfirm),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(400.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    /// 新增/编辑凭据弹窗：基础信息 / SSH 密钥 / 自动登录三页签
    ///（照 Navop 形态，代码自写）。
    fn cred_form_dialog(&self) -> Element<'_, Message> {
        let Some(form) = &self.keychain.form else {
            return container(text("")).into();
        };
        let c = &form.cred;
        let tab_btn = |label: &'static str, idx: usize| -> Element<'_, Message> {
            let btn = button(text(label).size(13)).padding([6, 14]).on_press(Message::CredTab(idx));
            if form.tab == idx {
                btn.style(button::primary).into()
            } else {
                btn.style(ghost_style).into()
            }
        };
        let field = |label: &'static str,
                     placeholder: &'static str,
                     value: &str,
                     name: &'static str|
         -> Element<'_, Message> {
            column![
                text(label).size(12.5),
                text_input(placeholder, value)
                    .on_input(move |v| Message::CredField(name, v))
                    .padding(INPUT_PADDING),
            ]
            .spacing(4)
            .into()
        };
        let secret_field = |label: &'static str,
                            placeholder: &'static str,
                            value: &str,
                            name: &'static str,
                            shown: bool,
                            toggle: Message|
         -> Element<'_, Message> {
            column![
                text(label).size(12.5),
                row![
                    text_input(placeholder, value)
                        .on_input(move |v| Message::CredField(name, v))
                        .secure(!shown)
                        .padding(INPUT_PADDING)
                        .width(Fill),
                    button(text(if shown { "隐藏" } else { "显示" }).size(12))
                        .padding([6, 10])
                        .style(ghost_style)
                        .on_press(toggle),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(4)
            .into()
        };
        let body: Element<'_, Message> = match form.tab {
            1 => {
                let alg_labels: Vec<&'static str> =
                    CRED_KEY_ALGS.iter().map(|(l, _)| *l).collect();
                column![
                    text("SSH 私钥").size(13.5),
                    text("保存本机私钥路径，或加密保存私钥内容。连接时私钥内容优先于路径。")
                        .size(12),
                    row![
                        column![
                            text("生成 SSH 密钥").size(12.5),
                            text("先选择算法，再生成一对密钥：私钥自动填入下方表单，公钥复制到剪贴板。")
                                .size(11.5),
                        ]
                        .spacing(2),
                        space::horizontal(),
                        pick_list(
                            alg_labels,
                            Some(CRED_KEY_ALGS[form.key_alg.min(3)].0),
                            |label| {
                                let idx = CRED_KEY_ALGS
                                    .iter()
                                    .position(|(l, _)| *l == label)
                                    .unwrap_or(0);
                                Message::CredKeyAlg(idx)
                            },
                        )
                        .padding(INPUT_PADDING),
                        button(text("生成").size(12.5))
                            .padding([6, 12])
                            .style(ghost_style)
                            .on_press(Message::CredGenerateKey),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                    field("用户名", "可选用户名", &c.key_username, "key_username"),
                    text("密钥登录还需要一个用户名；留空时，需要在连接里单独填写用户名。")
                        .size(11.5),
                    column![
                        text("私钥路径").size(12.5),
                        row![
                            text_input("例如：~/.ssh/id_ed25519（仅本机使用）", &c.key_path)
                                .on_input(|v| Message::CredField("key_path", v))
                                .padding(INPUT_PADDING)
                                .width(Fill),
                            tip_text(
                                button(container(icon(Icon::FileTransfer, 15.0)).padding(2))
                                    .padding([4, 6])
                                    .style(button::text)
                                    .on_press(Message::CredPickKeyPath),
                                "选择私钥文件",
                            ),
                        ]
                        .spacing(6)
                        .align_y(iced::alignment::Vertical::Center),
                    ]
                    .spacing(4),
                    column![
                        text("私钥内容").size(12.5),
                        container(
                            text_editor(&form.key_content)
                                .on_action(Message::CredKeyContentEdit)
                                .placeholder("可选，粘贴 PEM/OpenSSH 私钥内容")
                                .height(Length::Fixed(130.0))
                                .padding([8, 10]),
                        )
                        .style(container::rounded_box),
                    ]
                    .spacing(4),
                    secret_field(
                        "私钥密码",
                        "可选，私钥有口令时填写",
                        &c.key_passphrase,
                        "key_passphrase",
                        form.show_password,
                        Message::CredShowPassword,
                    ),
                ]
                .spacing(10)
                .into()
            }
            2 => column![
                text("自动登录（Expect）").size(13.5),
                text("仅对引用此凭据的 SSH 连接生效，不参与 SSH 协议认证。自动应答终端里等待输入的提示：通道打开后的设备登录提示，以及会话中途命令行工具的提示（例如 git 的 Username/Password 提示）。密码提示只紧跟在用户名提示之后应答；sudo、su 等单独出现的密码提示不会自动填入。")
                    .size(12),
                field("用户名 Expect", r"例如：(?i)(?:login|username)\s*:", &c.expect_username, "expect_username"),
                field("用户名发送", "留空时使用运行时用户名", &c.expect_username_send, "expect_username_send"),
                field("密码 Expect", r"例如：(?i)password\s*:", &c.expect_password, "expect_password"),
                secret_field(
                    "密码发送",
                    "留空时使用运行时密码",
                    &c.expect_password_send,
                    "expect_password_send",
                    form.show_expect_password,
                    Message::CredShowExpectPassword,
                ),
            ]
            .spacing(10)
            .into(),
            _ => column![
                field("名称", "例如：生产环境账号", &c.name, "name"),
                field("用户名", "可选用户名", &c.username, "username"),
                text("使用 SSH 密钥登录时需要用户名；只用密码连接时可以留空。").size(11.5),
                secret_field(
                    "密码",
                    "可选密码",
                    &c.password,
                    "password",
                    form.show_password,
                    Message::CredShowPassword,
                ),
            ]
            .spacing(10)
            .into(),
        };
        let mut col = column![
            text(if form.is_new { "新增凭据" } else { "编辑凭据" }).size(16),
            row![tab_btn("基础信息", 0), tab_btn("SSH 密钥", 1), tab_btn("自动登录", 2)]
                .spacing(6),
            scrollable(body).height(Length::Fixed(430.0)),
        ]
        .spacing(12);
        if !form.error.is_empty() {
            col = col.push(text(&form.error).size(12.5).style(|theme: &Theme| {
                text::Style {
                    color: Some(theme.palette().danger),
                }
            }));
        }
        col = col.push(
            row![
                space::horizontal(),
                button(text("取消").size(12.5))
                    .padding([7, 14])
                    .style(ghost_style)
                    .on_press(Message::CredFormCancel),
                button(text("保存").size(12.5))
                    .padding([7, 14])
                    .style(button::primary)
                    .on_press(Message::CredFormSave),
            ]
            .spacing(8),
        );
        container(col)
            .width(Length::Fixed(640.0))
            .padding(16)
            .style(container::rounded_box)
            .into()
    }

    /// 底部状态栏（0.14.3 精简）：嗅探服务状态 + 当前页状态提示
    /// （终端页是会话状态，如“本地终端运行中”；其余页是全局日志
    /// 状态行）+ ⌘K 提示 + 版本（1.0.5 用户标注去掉 ⌘1/2/4/5/6 工具·⌘3 文件提示）。原中段的总速度/下载中/失败/
    /// SSH 会话计数按用户标注去除。
    fn status_bar(&self) -> Element<'_, Message> {
        let serve_ok = *self.store.serve_ok.lock().unwrap();
        let page_status: &str = match self.page {
            Page::Terminal => &self.term.status_line,
            _ => &self.status_line,
        };
        container(
            row![
                text(if serve_ok { "● 嗅探服务运行中" } else { "○ 嗅探服务未启动" }).size(11),
                text(page_status).size(11),
                space::horizontal(),
                text(format!("{}K 命令", cmd_key_label())).size(11),
                {
                    let latest = self.latest_release.lock().unwrap().clone();
                    let newer = latest.as_deref().map(|t| version_newer(t, env!("CARGO_PKG_VERSION"))).unwrap_or(false);
                    let label = if newer {
                        format!("↑ v{}（{}）", env!("CARGO_PKG_VERSION"), latest.unwrap())
                    } else {
                        format!("v{}", env!("CARGO_PKG_VERSION"))
                    };
                    let mut t = text(label).size(11);
                    if newer {
                        t = t.color(iced::Color::from_rgb(0.22, 0.85, 0.45));
                    }
                    button(t).padding([2, 4]).style(ghost_style).on_press(Message::OpenReleases)
                },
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
    /// 1.0.45 在线更新弹窗：检查→（点下载）竞速下载+校验→就绪停住
    /// →「重启并安装」二次确认。后台绝不自动下载/安装。
    fn update_dialog(&self) -> Element<'_, Message> {
        use crate::update::UpdateState as U;
        let state = self.update_state.lock().unwrap().clone();
        let (status, mut actions): (String, Vec<Element<'_, Message>>) = match &state {
            U::Idle => (
                format!("当前 v{}。点「检查更新」或打开 Releases 页。", env!("CARGO_PKG_VERSION")),
                vec![button(text("检查更新").size(12)).padding([4, 12]).on_press(Message::OpenReleases).into()],
            ),
            U::Checking => ("正在检查…".into(), vec![]),
            U::Available { tag } => (
                format!("有新版 {tag}（当前 v{}）。下载在后台进行，装不装你说了算。", env!("CARGO_PKG_VERSION")),
                vec![button(text("下载更新").size(12)).padding([4, 12]).on_press(Message::UpdateDownload).into()],
            ),
            U::Downloading { tag, done, total, route } => {
                let pct = if *total > 0 { done * 100 / total } else { 0 };
                (format!("下载 {tag}：{pct}%（{done}/{total} 字节 · {route}）"), vec![])
            }
            U::Ready { tag, .. } => {
                if self.update_confirm_install {
                    (
                        format!("{tag} 已下载并校验通过。重启并安装会退出当前 HapCD，确认？"),
                        vec![button(text("确认重启并安装").size(12)).padding([4, 12]).on_press(Message::UpdateInstallConfirm).into()],
                    )
                } else {
                    (
                        format!("{tag} 已下载并校验通过，尚未安装。"),
                        vec![button(text("重启并安装").size(12)).padding([4, 12]).on_press(Message::UpdateInstallAsk).into()],
                    )
                }
            }
            U::Failed(e) => (
                format!("更新失败：{e}"),
                vec![button(text("重试下载").size(12)).padding([4, 12]).on_press(Message::UpdateDownload).into()],
            ),
        };
        actions.push(
            button(text("打开 Releases").size(12))
                .padding([4, 12])
                .style(ghost_style)
                .on_press(Message::UpdateOpenReleasesPage)
                .into(),
        );
        actions.push(
            button(text("关闭").size(12))
                .padding([4, 12])
                .style(ghost_style)
                .on_press(Message::UpdateClose)
                .into(),
        );
        let mut btn_row = row![].spacing(8);
        for a in actions {
            btn_row = btn_row.push(a);
        }
        container(
            column![
                text("在线更新").size(14),
                text(status).size(12.5),
                btn_row,
            ]
            .spacing(10),
        )
        .width(Length::Fixed(460.0))
        .padding(14)
        .style(container::rounded_box)
        .into()
    }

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
        push_act("新建下载", &format!("{}N", cmd_key_label()), PaletteAction::NewDownload);
        push_act("去终端", &format!("{}1", cmd_key_label()), PaletteAction::GoPage(Page::Terminal));
        push_act("去笔记", &format!("{}2", cmd_key_label()), PaletteAction::GoPage(Page::Notes));
        push_act("去钥匙串", &format!("{}3", cmd_key_label()), PaletteAction::GoPage(Page::Keychain));
        push_act("去下载", &format!("{}4", cmd_key_label()), PaletteAction::GoPage(Page::Tasks));
        push_act("文件传输面板", &format!("{}5", cmd_key_label()), PaletteAction::OpenSftpPanel);
        push_act("去 Telegram", "tg", PaletteAction::GoPage(Page::Telegram));
        push_act("全部暂停", "下载", PaletteAction::PauseAll);
        push_act("全部继续", "下载", PaletteAction::ResumeAll);
        push_act("打开设置", "设置", PaletteAction::Settings);
        push_act("浏览器扩展", "嗅探 · 设置", PaletteAction::OpenSettings(SettingsPage::DownloadPlugins));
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
                if *p == Page::Notes {
                    self.notes_ensure();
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
            PaletteAction::OpenSettings(page) => {
                self.settings_draft = self.store.auth.clone();
                self.settings_page = *page;
                // 下载分组若被折叠，先展开，免得定位到的子项藏起来。
                if let Some(i) = SETTINGS_GROUPS.iter().position(|(g, _, _)| *g == "下载") {
                    if let Some(slot) = self.settings_collapsed.get_mut(i) {
                        *slot = false;
                    }
                }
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
                    auto_link_kind(&url).0,
                    String::new(),
                    auto_link_kind(&url).1,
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
                        auto_link_kind(&line).1,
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
                .log(format!("{}V 已建 {} 个下载任务。", cmd_key_label(), created.len()));
        }
    }

    fn main(&self) -> Element<'_, Message> {
        // 1.0.11：五页统一外边距 PAGE_PADDING（12px），一处包裹，
        // 各页内部不再自带外层 padding，页面大小口径一致。
        let page = match self.page {
            Page::Tasks => self.download_page(),
            Page::Telegram => self.telegram_page(),
            Page::Terminal => self.terminal_page(),
            Page::Notes => self.notes_page(),
            Page::Keychain => self.keychain_page(),
        };
        container(page)
            .padding(PAGE_PADDING)
            .width(Fill)
            .height(Fill)
            .into()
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
                // 1.0.14 列宽重分配：名称/进度弹性吃满，大小/剩余/操作
                // 定宽收窄，操作列后不再留空，整表铺满页面宽。
                text("名称").size(11).width(Length::FillPortion(6)),
                text("进度").size(11).width(Length::FillPortion(4)),
                text("大小").size(11).width(Length::Fixed(88.0)),
                text("剩余").size(11).width(Length::Fixed(110.0)),
                text("操作").size(11).width(Length::Fixed(84.0)),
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
                        text(format!("点左上角「新建下载」粘贴链接，或按 {0}K 输入 dl <链接>，也可以直接 {0}V 粘贴链接。", cmd_key_label()))
                            .size(12),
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
        name_cell = name_cell.push(text(truncate_name(&name.chars().take(40).collect::<String>())).size(12.5));
        // 0.16.8 操作列学 HapDNS：单个「操作⌄」下拉，菜单项按状态变，
        // 不再平铺暂停/取消/删除一排按钮。菜单在行下方展开（右对齐），
        // 点菜单外/Esc/选一项即关（见 ToggleTaskMenu/TaskMenuClose）。
        let menu_open = self.task_menu == Some(t.id);
        let actions = row![
            button(text(if menu_open { "操作⌃" } else { "操作⌄" }).size(11.5))
                .padding([4, 10])
                .style(ghost_style)
                .on_press(Message::ToggleTaskMenu(t.id)),
        ]
        .spacing(4);
        let row_el = container(
            row![
                name_cell.width(Length::FillPortion(6)),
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
                // 大小列只显示实际已下载容量，单值一行（1.0.14 收窄定宽）。
                text(human_size(t.downloaded))
                    .size(11)
                    .width(Length::Fixed(88.0)),
                column![text(eta_text(t)).size(11), sparkline(hist, 14.0)]
                    .spacing(2)
                    .width(Length::Fixed(110.0)),
                actions.width(Length::Fixed(84.0)),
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
        // 1.0.57 操作菜单改悬浮弹窗（view 整窗 overlay，照文件
        // 菜单/HapDNS），行内不再展开挤行。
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
                    // 1.0.58 统一代理为准（老 TG 值已迁入设置）；
                    // 设置里没填才用桥回的老值兜底显示
                    let unified = self.settings_draft.tg_proxy_url();
                    self.tg.proxy_url = if unified.is_empty() && self.settings_draft.proxy_type == "off" {
                        proxy_url
                    } else {
                        unified
                    };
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
    fn term_remember_host(&mut self, name: String, host: String, port: u16, user: String, credential_id: String) {
        if let Some(existing) = self
            .term
            .hosts
            .iter_mut()
            .find(|h| h.host == host && h.port == port && h.user == user)
        {
            let mut changed = false;
            if !name.trim().is_empty() && existing.name != name {
                existing.name = name;
                changed = true;
            }
            if existing.credential_id != credential_id {
                existing.credential_id = credential_id;
                changed = true;
            }
            if changed {
                self.term_save_hosts();
            }
            return;
        }
        self.term.hosts.push(SavedHost { name, host, port, user, credential_id });
        self.term_save_hosts();
    }

    /// 第一次点开终端页时起一个本地终端（懒启动，照 tg_ensure_bridge）。
    /// 之后会话列表空了（全关了）再点开，也补一个，不让终端页空着。
    fn term_ensure_local(&mut self) {
        if !self.term.sessions.is_empty() {
            return;
        }
        let (cols, rows) = self.term_size();
        let shell = self.term_default_shell_cmd();
        match self
            .term
            .sessions
            .spawn_local_with(cols as u32, rows as u32, shell.as_deref(), None)
        {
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
        self.term.session_encoding.remove(&id);
        self.term.session_cwd.remove(&id);
        self.term.log_files.remove(&id);
        self.term.recordings.remove(&id);
        if self.term.prompt_session == Some(id) {
            self.term.prompt = None;
            self.term.prompt_session = None;
            self.term.prompt_password.clear();
        }
        self.term.ssh_extras.remove(&id);
        self.term.ssh_retry.remove(&id);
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
            - 32.0
            - SFTP_PANEL_HANDLE_H
            - SFTP_PANEL_CANVAS_MIN_H;
        self.sftp_panel_h.min(avail.max(SFTP_PANEL_MIN_H))
    }

    /// 去终端页并展开下半部文件传输面板（⌘5 不在终端页时、命令
    /// 面板、设置页入口共用）：按当前 SSH 会话开 SFTP，没连上只
    /// 显示门提示。
    fn open_sftp_panel(&mut self) {
        self.page = Page::Terminal;
        self.term_ensure_hosts();
        self.term_ensure_local();
        self.term.sftp_panel_open = true;
        self.sftp_rebind_if_needed();
        self.term_apply_size();
        self.term_set_focused(true);
    }

    /// 面板开着且 SFTP 绑的不是当前活动会话时重绑（切会话/新建
    /// 会话/新连 SSH 后调用）：先断开旧的，再对当前会话试着开；
    /// 当前是本地会话或没连上时只留门提示，不报错。
    fn sftp_rebind_if_needed(&mut self) {
        if !self.term.sftp_panel_open && !self.store.auth.files_panel_open {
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
    /// 页面统一外边距左右 PAGE_PADDING×2（1.0.11 起 12×2） − 主机边栏（展开 220 /
    /// 收起 0）− 边栏与主区间距 8；窗口高 − 标题栏高 36 − 状态行
    /// 高 18 − 上下外边距 12×2 − 终端页列间距 10。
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
            - 2.0 * PAGE_PADDING
            - self.effective_sidebar_width()
            - 8.0
            // 0.14.0 右侧文件面板（含拖动手柄与间距）。
            - if self.store.auth.files_panel_open || self.term.cmd_hist_open {
                self.store.auth.files_panel_width.clamp(220.0, 520.0) + 22.0
            } else {
                0.0
            })
            .max(100.0);
        let h = (self.term.window_size.height
            - TITLE_BAR_H
            - STATUS_BAR_H
            - 2.0 * PAGE_PADDING
            // 0.10.3：文件面板展开时画布只占上半部，扣面板高 +
            // 分隔条（与 terminal_page 布局同一个 effective 数）。
            - if self.term.sftp_panel_open {
                self.effective_sftp_panel_h() + SFTP_PANEL_HANDLE_H
            } else {
                0.0
            }
            // 0.14.0 撰写窗格高（与渲染同一常量）+ 查找条。
            - if self.term.compose.open { self.compose_pane_h() } else { 0.0 }
            - if self.term.find.is_some() { FIND_BAR_H } else { 0.0 })
            .max(60.0);
        Size::new(w, h)
    }

    /// 行号/时间戳槽总宽（0.16.12 单槽紧凑：左垫 4 + 行号 32
    /// + 间隔 6 + 时间戳 52 + 右垫 6 + 分隔线 1）。渲染与
    /// 格子数共用，关掉哪项就不占哪项。
    fn term_gutter_width(&self) -> f32 {
        let numbers = self.store.auth.term_line_numbers;
        let stamps = self.store.auth.term_timestamps;
        match (numbers, stamps) {
            (true, true) => 4.0 + 32.0 + 6.0 + 52.0 + 6.0 + 1.0,
            (true, false) => 4.0 + 32.0 + 6.0 + 1.0,
            (false, true) => 4.0 + 52.0 + 6.0 + 1.0,
            (false, false) => 0.0,
        }
    }

    /// 主区能放下的格子数（和渲染用的 cell_size 同一套数学）。
    fn term_size(&self) -> (u16, u16) {
        let mut area = self.term_area_size();
        // 行号/时间戳槽占左侧宽度，格子数相应减少。
        let gutter = self.term_gutter_width();
        if gutter > 0.0 {
            area.width = (area.width - gutter).max(100.0);
        }
        crate::term::state::cols_rows_for_with(
            area,
            self.term_font_size(),
            crate::term_logic::clamp_line_height(self.store.auth.term_line_height),
        )
    }

    /// 终端焦点变化（0.10.6）：程序开了焦点上报（DECSET 1004）就发
    /// CSI I / CSI O。所有改 focused 的路径都走这里，避免漏发。
    fn term_set_focused(&mut self, focused: bool) {
        if self.term.focused == focused {
            return;
        }
        self.term.focused = focused;
        if let Some(session) = self.term.sessions.active() {
            Self::term_send_focus(session, focused);
        }
    }

    /// 给指定会话发焦点上报（切会话时旧会话发 O、新会话发 I，
    /// focused 布尔本身不变也要发，所以和 term_set_focused 分开）。
    fn term_send_focus(session: &TermSession, focused: bool) {
        if session
            .term
            .mode()
            .contains(alacritty_terminal::term::TermMode::FOCUS_IN_OUT)
        {
            let bytes: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
            let _ = session.handle.input.send(bytes.to_vec());
        }
    }

    /// 活动会话即将换人（切标签/新建/新连 SSH）前：旧活动会话若
    /// 正聚焦，先给它发焦点离开。换完后调 term_focus_new_active。
    fn term_focus_leave_active(&mut self) {
        if self.term.focused {
            if let Some(session) = self.term.sessions.active() {
                Self::term_send_focus(session, false);
            }
        }
    }

    /// 活动会话已换人且终端页聚焦：给新活动会话发焦点进入。
    fn term_focus_new_active(&mut self) {
        self.term.focused = true;
        if let Some(session) = self.term.sessions.active() {
            Self::term_send_focus(session, true);
        }
    }


    /// 右键菜单状态机入口（0.14.0）：所有开/关都走 term_panel
    /// 的迁移表，Move/右键松开不关菜单。
    fn term_menu_event(&mut self, event: MenuEvent) {
        let state = match self.term.context_menu {
            Some((x, y)) => MenuState::Open { x, y },
            None => MenuState::Closed,
        };
        match term_panel::menu_transition(state, event) {
            MenuState::Open { x, y } => self.term.context_menu = Some((x, y)),
            MenuState::Closed => {
                self.term.context_menu = None;
            }
        }
    }

    // ---- 0.14.0 查找 ----
    fn term_find_refresh(&mut self, query: String) {
        let lines = self
            .term
            .sessions
            .active()
            .map(|s| s.term.all_lines())
            .unwrap_or_default();
        let matches = term_panel::find_matches(&lines, &query);
        if let Some(find) = &mut self.term.find {
            find.query = query;
            find.current = if matches.is_empty() { None } else { Some(0) };
            find.matches = matches;
        }
        self.term_find_jump();
    }

    fn term_find_step(&mut self, forward: bool) {
        // 输出可能已变：步进前按当前回滚重算命中，保持下标语义。
        let (query, current) = match &self.term.find {
            Some(f) => (f.query.clone(), f.current),
            None => return,
        };
        let lines = self
            .term
            .sessions
            .active()
            .map(|s| s.term.all_lines())
            .unwrap_or_default();
        let matches = term_panel::find_matches(&lines, &query);
        let next = term_panel::find_step(matches.len(), current, forward);
        if let Some(find) = &mut self.term.find {
            find.matches = matches;
            find.current = next;
        }
        self.term_find_jump();
    }

    fn term_find_jump(&mut self) {
        let hit = self
            .term
            .find
            .as_ref()
            .and_then(|f| f.current.and_then(|i| f.matches.get(i).copied()));
        if let (Some(hit), Some(session)) = (hit, self.term.sessions.active()) {
            session.term.scroll_to_abs_line(hit.line);
            session.term.select_abs_range(hit.line, hit.col, hit.len);
        }
    }

    // ---- 0.14.0 录制 ----
    fn term_toggle_recording(&mut self) {
        let Some(session) = self.term.sessions.active() else {
            return;
        };
        let (id, name, cols, rows) =
            (session.id, session.name.clone(), session.term.cols(), session.term.rows());
        if let Some(rec) = self.term.recordings.remove(&id) {
            self.term.status_line = format!("录制已停止：{}", rec.path.display());
            return;
        }
        let dir = crate::yt::data_dir().join("recordings");
        if std::fs::create_dir_all(&dir).is_err() {
            self.term.status_line = "录制失败：建不了 ~/.hapcd/recordings".to_string();
            return;
        }
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let path = dir.join(term_panel::recording_file_name(&name, &stamp));
        match std::fs::File::create(&path) {
            Ok(mut file) => {
                use std::io::Write;
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let _ = writeln!(file, "{}", term_panel::cast_header(cols, rows, ts, &name));
                self.term.recordings.insert(
                    id,
                    Recording { file, path: path.clone(), started: Instant::now() },
                );
                self.term.status_line =
                    format!("正在录制（asciinema cast）：{}", path.display());
            }
            Err(e) => {
                self.term.status_line = format!("录制失败：{e}");
            }
        }
    }

    fn term_record_output(&mut self, id: u64, bytes: &[u8]) {
        if let Some(rec) = self.term.recordings.get_mut(&id) {
            use std::io::Write;
            let elapsed = rec.started.elapsed().as_secs_f64();
            let _ = writeln!(rec.file, "{}", term_panel::cast_output_event(elapsed, bytes));
        }
    }

    // ---- 0.14.0 撰写窗格 ----
    fn compose_history_path() -> PathBuf {
        crate::yt::data_dir().join("compose_history")
    }
    fn compose_snippets_path() -> PathBuf {
        crate::yt::data_dir().join("compose_snippets.json")
    }

    fn compose_ensure_loaded(&mut self) {
        if !self.term.compose.history_loaded {
            self.term.compose.history_loaded = true;
            if let Ok(text) = std::fs::read_to_string(Self::compose_history_path()) {
                self.term.compose.history = term_panel::compose_history_decode(&text);
            }
        }
        if !self.term.compose.snippets_loaded {
            self.term.compose.snippets_loaded = true;
            if let Ok(text) = std::fs::read_to_string(Self::compose_snippets_path()) {
                if let Ok(snippets) = serde_json::from_str::<Vec<Snippet>>(&text) {
                    self.term.compose.snippets = snippets;
                }
            }
        }
    }

    fn compose_save_history(&self) {
        let path = Self::compose_history_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &path,
            term_panel::compose_history_encode(&self.term.compose.history),
        );
    }

    fn compose_save_snippets(&self) {
        let path = Self::compose_snippets_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.term.compose.snippets) {
            let _ = std::fs::write(&path, text);
        }
    }

    fn compose_edit(&mut self, action: text_editor::Action) {
        // 回车/↑↓ 由订阅层按修饰键判定（ComposeEnterKey /
        // ComposeHistoryKey），编辑器自身的 Enter 动作忽略，
        // 免得 Shift+Enter 与 Enter 分不清。
        if matches!(
            action,
            text_editor::Action::Edit(text_editor::Edit::Enter)
        ) {
            return;
        }
        self.term.compose.focused = true;
        self.term.compose.content.perform(action);
        self.term.compose.hist_pos = None;
    }

    fn compose_history_key(&mut self, up: bool) {
        self.compose_ensure_loaded();
        let current = self.term.compose.content.text();
        let compose = &mut self.term.compose;
        if let Some(text) = term_panel::compose_history_nav(
            &compose.history.clone(),
            &mut compose.hist_pos,
            &mut compose.hist_draft,
            &current,
            up,
        ) {
            compose.content = text_editor::Content::with_text(&text);
        }
    }

    fn compose_send(&mut self) {
        let text = self.term.compose.content.text();
        let text = text.trim_end_matches(['\r', '\n']).to_string();
        if text.trim().is_empty() {
            return;
        }
        // 危险/多行确认与终端键入同一套设置。
        if self.store.auth.term_dangerous_confirm {
            for line in text.lines() {
                if let Some(reason) = crate::term_logic::dangerous_command(line) {
                    self.term.confirm =
                        Some(TermConfirm::Compose(text, reason.to_string()));
                    return;
                }
            }
        }
        if self.store.auth.term_multiline_paste_confirm && text.lines().count() > 1 {
            self.term.confirm = Some(TermConfirm::Compose(
                text,
                "多行命令确认：发送后逐行执行。".to_string(),
            ));
            return;
        }
        self.compose_do_send(&text);
    }

    fn compose_do_send(&mut self, text: &str) {
        self.compose_ensure_loaded();
        if term_panel::compose_history_push(&mut self.term.compose.history, text) {
            self.compose_save_history();
        }
        self.term_record_history(text);
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(b'\r');
        self.term_send_bytes(bytes);
        self.term.compose.content = text_editor::Content::new();
        self.term.compose.hist_pos = None;
        self.term.compose.status = "已发送".to_string();
    }

    fn compose_snippet_save(&mut self) {
        self.compose_ensure_loaded();
        let name = if self.term.compose.snippet_name.trim().is_empty() {
            // 没填名：用内容首行前 16 字当名字。
            let first = self
                .term
                .compose
                .content
                .text()
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            first.chars().take(16).collect::<String>()
        } else {
            self.term.compose.snippet_name.trim().to_string()
        };
        let text = self.term.compose.content.text();
        if term_panel::snippet_save(&mut self.term.compose.snippets, &name, &text) {
            self.compose_save_snippets();
            self.term.compose.snippet_name.clear();
            self.term.compose.status = format!("片段「{name}」已保存");
        } else {
            self.term.compose.status = "片段保存失败：先写点内容".to_string();
        }
    }

    // ---- 0.14.0 文件面板 ----
    fn files_is_remote(&self) -> bool {
        self.term
            .sessions
            .active_id
            .and_then(|id| self.term.sessions.get(id))
            .is_some_and(|s| s.kind == TermSessionKind::Ssh)
    }

    fn files_selected_entry(&self) -> Option<PanelEntry> {
        self.term
            .files
            .selected
            .and_then(|i| self.term.files.entries.get(i).cloned())
    }

    fn files_selected_path(&self) -> Option<String> {
        let entry = self.files_selected_entry()?;
        if self.files_is_remote() {
            join_remote_path(&self.term.files.remote_dir, &entry.name).ok()
        } else {
            Some(
                self.term
                    .files
                    .local_dir
                    .join(&entry.name)
                    .display()
                    .to_string(),
            )
        }
    }

    /// 面板打开/切会话时重绑：SSH 会话确保 SFTP 已开，目录跟随
    /// 时切到终端 cwd，否则远程家目录/本地当前目录刷新。
    fn files_rebind(&mut self) {
        if !self.store.auth.files_panel_open {
            return;
        }
        self.term.files.for_session = self.term.sessions.active_id;
        if self.files_is_remote() {
            // SFTP 跟活动 SSH 会话走（与下半部传输面板同一路）。
            if self.term.sftp.for_session != self.term.sessions.active_id {
                self.sftp_shutdown();
            }
            self.sftp_maybe_open();
            if self.term.files.remote_dir.is_empty() && !self.term.sftp.home.is_empty() {
                self.term.files.remote_dir = self.term.sftp.home.clone();
            }
        }
        self.files_follow_now();
        self.files_refresh();
    }

    fn files_follow_now(&mut self) {
        if !self.store.auth.files_panel_open || !self.store.auth.files_follow_cwd {
            return;
        }
        let Some(id) = self.term.sessions.active_id else { return };
        let cwd = self.term.session_cwd.get(&id).cloned();
        if self.files_is_remote() {
            if let Some(target) = term_panel::follow_target(
                true,
                &self.term.files.remote_dir.clone(),
                cwd.as_deref(),
            ) {
                self.term.files.remote_dir = target;
                self.files_refresh();
            }
        } else if let Some(target) = term_panel::follow_target(
            true,
            &self.term.files.local_dir.display().to_string(),
            cwd.as_deref(),
        ) {
            let path = PathBuf::from(target);
            if path.is_dir() {
                self.term.files.local_dir = path;
                self.files_refresh();
            }
        }
    }

    fn files_refresh(&mut self) {
        self.term.files.ctx_row = None;
        if self.files_is_remote() {
            let Some(session) = self.term.sftp.session.clone() else {
                self.term.files.entries.clear();
                self.term.files.error = Some(
                    if self.term.sftp.opening {
                        "SFTP 正在打开…".to_string()
                    } else {
                        "SFTP 未连接（等 SSH 连上后自动打开）".to_string()
                    },
                );
                return;
            };
            if self.term.files.remote_dir.is_empty() {
                if !self.term.sftp.home.is_empty() {
                    self.term.files.remote_dir = self.term.sftp.home.clone();
                } else {
                    self.term.files.error = Some("SFTP 正在打开…".to_string());
                    return;
                }
            }
            self.term.files.loading = true;
            self.term.files.error = None;
            let dir = self.term.files.remote_dir.clone();
            let tx = self.term.sftp.tx.clone();
            std::thread::spawn(move || {
                let result = session.list_dir(&dir);
                let _ = tx.send(SftpBgResult::FilesListed { dir, result });
            });
        } else {
            match list_local_dir(&self.term.files.local_dir) {
                Ok(entries) => {
                    let all: Vec<PanelEntry> = entries
                        .into_iter()
                        .map(|e| PanelEntry { name: e.name, is_dir: e.is_dir, size: e.size })
                        .collect();
                    self.files_apply_entries(all);
                    self.term.files.error = None;
                }
                Err(e) => {
                    self.term.files.entries.clear();
                    self.term.files.error = Some(e);
                }
            }
        }
    }

    fn files_apply_entries(&mut self, all: Vec<PanelEntry>) {
        self.term.files.total_count = all.len();
        let (shown, hidden) = term_panel::panel_entries(
            &all,
            self.store.auth.sftp_show_hidden,
            self.term.files.sort,
            self.term.files.descending,
        );
        self.term.files.entries = shown;
        self.term.files.hidden_count = hidden;
        if self
            .term
            .files
            .selected
            .is_some_and(|i| i >= self.term.files.entries.len())
        {
            self.term.files.selected = None;
        }
    }

    fn files_resort(&mut self) {
        // 已显示行重排（隐藏行不在手边，计数不变）。
        let all = self.term.files.entries.clone();
        let (shown, _) = term_panel::panel_entries(
            &all,
            true,
            self.term.files.sort,
            self.term.files.descending,
        );
        self.term.files.entries = shown;
        self.term.files.selected = None;
    }

    fn files_navigate_local(&mut self, dir: PathBuf, push_history: bool) {
        if push_history && dir != self.term.files.local_dir {
            let cur = self.term.files.local_dir.clone();
            self.term.files.local_back.push(cur);
            self.term.files.local_fwd.clear();
        }
        self.term.files.local_dir = dir;
        self.term.files.selected = None;
        self.files_refresh();
    }

    fn files_navigate_remote(&mut self, dir: String, push_history: bool) {
        if push_history && dir != self.term.files.remote_dir {
            let cur = self.term.files.remote_dir.clone();
            if !cur.is_empty() {
                self.term.files.remote_back.push(cur);
            }
            self.term.files.remote_fwd.clear();
        }
        self.term.files.remote_dir = dir;
        self.term.files.selected = None;
        self.files_refresh();
    }

    fn files_open(&mut self, i: usize) {
        let Some(entry) = self.term.files.entries.get(i).cloned() else { return };
        self.term.files.selected = Some(i);
        if entry.is_dir {
            if self.files_is_remote() {
                if let Ok(dir) = join_remote_path(&self.term.files.remote_dir.clone(), &entry.name) {
                    self.files_navigate_remote(dir, true);
                }
            } else {
                let dir = self.term.files.local_dir.join(&entry.name);
                self.files_navigate_local(dir, true);
            }
            return;
        }
        // 文件：本地系统默认打开；远程走既有编辑/预览路径
        // （把选中同步给 SFTP 状态再复用 sftp_remote_open_selected
        // 前先对齐目录与条目）。
        if self.files_is_remote() {
            self.term.sftp.remote_dir = self.term.files.remote_dir.clone();
            if let Some(session) = self.term.sftp.session.clone() {
                let dir = self.term.files.remote_dir.clone();
                let tx = self.term.sftp.tx.clone();
                std::thread::spawn(move || {
                    let result = session.list_dir(&dir);
                    let _ = tx.send(SftpBgResult::Listed(result));
                });
            }
            self.term.files.notice =
                format!("远程文件请在下半部文件传输面板双击打开编辑（{}5）", cmd_key_label());
            self.term.sftp_panel_open = true;
            self.term_apply_size();
        } else {
            let path = self.term.files.local_dir.join(&entry.name);
            match remote_edit::open_external("", &path) {
                Ok(()) => {
                    self.term.files.notice = format!("已打开 {}", entry.name);
                }
                Err(e) => self.term.files.notice = e,
            }
        }
    }

    fn files_navigate_up(&mut self) {
        if self.files_is_remote() {
            if let Ok(parent) = remote_parent(&self.term.files.remote_dir.clone()) {
                if parent != self.term.files.remote_dir {
                    self.files_navigate_remote(parent, true);
                }
            }
        } else if let Some(parent) =
            self.term.files.local_dir.parent().map(|p| p.to_path_buf())
        {
            self.files_navigate_local(parent, true);
        }
    }

    fn files_history_nav(&mut self, back: bool) {
        if self.files_is_remote() {
            let target = if back {
                self.term.files.remote_back.pop()
            } else {
                self.term.files.remote_fwd.pop()
            };
            if let Some(dir) = target {
                let cur = self.term.files.remote_dir.clone();
                if back {
                    self.term.files.remote_fwd.push(cur);
                } else {
                    self.term.files.remote_back.push(cur);
                }
                self.files_navigate_remote(dir, false);
            }
        } else {
            let target = if back {
                self.term.files.local_back.pop()
            } else {
                self.term.files.local_fwd.pop()
            };
            if let Some(dir) = target {
                let cur = self.term.files.local_dir.clone();
                if back {
                    self.term.files.local_fwd.push(cur);
                } else {
                    self.term.files.local_back.push(cur);
                }
                self.files_navigate_local(dir, false);
            }
        }
    }

    fn files_go_home(&mut self) {
        if self.files_is_remote() {
            let home = if self.term.sftp.home.is_empty() {
                "/".to_string()
            } else {
                self.term.sftp.home.clone()
            };
            self.files_navigate_remote(home, true);
        } else {
            self.files_navigate_local(sftp_default_local_dir(), true);
        }
    }

    fn files_new_submit(&mut self) {
        let Some(is_dir) = self.term.files.new_kind else { return };
        let name = self.term.files.new_name.trim().to_string();
        if !term_panel::valid_new_name(&name) {
            self.term.files.notice = "名字不合法（不能为空、不能含 / ）".to_string();
            return;
        }
        self.term.files.new_kind = None;
        self.term.files.new_name.clear();
        if self.files_is_remote() {
            let Some(session) = self.term.sftp.session.clone() else {
                self.term.files.notice = "SFTP 未连接".to_string();
                return;
            };
            let Ok(path) = join_remote_path(&self.term.files.remote_dir.clone(), &name)
            else {
                return;
            };
            let tx = self.term.sftp.tx.clone();
            std::thread::spawn(move || {
                let result = if is_dir {
                    session.fs_op(FsOp::Mkdir(path))
                } else {
                    session.write_file(&path, Vec::new()).map(|_| ())
                }
                .map(|_| format!("已新建 {name}"));
                let _ = tx.send(SftpBgResult::FilesOpDone(result));
            });
        } else {
            let path = self.term.files.local_dir.join(&name);
            let result = if is_dir {
                std::fs::create_dir(&path)
            } else if path.exists() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "已存在",
                ))
            } else {
                std::fs::File::create(&path).map(|_| ())
            };
            self.term.files.notice = match result {
                Ok(()) => format!("已新建 {name}"),
                Err(e) => format!("新建失败：{e}"),
            };
            self.files_refresh();
        }
    }

    fn files_rename_submit(&mut self) {
        let Some(old) = self.term.files.rename_of.take() else { return };
        let new = self.term.files.rename_text.trim().to_string();
        if !term_panel::valid_new_name(&new) || new == old {
            self.term.files.notice = "新名字不合法或与原名相同".to_string();
            return;
        }
        if self.files_is_remote() {
            let Some(session) = self.term.sftp.session.clone() else { return };
            let dir = self.term.files.remote_dir.clone();
            let (Ok(from), Ok(to)) = (
                join_remote_path(&dir, &old),
                join_remote_path(&dir, &new),
            ) else {
                return;
            };
            let tx = self.term.sftp.tx.clone();
            std::thread::spawn(move || {
                let result = session
                    .fs_op(FsOp::Rename(from, to))
                    .map(|_| format!("已重命名为 {new}"));
                let _ = tx.send(SftpBgResult::FilesOpDone(result));
            });
        } else {
            let from = self.term.files.local_dir.join(&old);
            let to = self.term.files.local_dir.join(&new);
            self.term.files.notice = match std::fs::rename(&from, &to) {
                Ok(()) => format!("已重命名为 {new}"),
                Err(e) => format!("重命名失败：{e}"),
            };
            self.files_refresh();
        }
    }

    fn files_delete_confirm(&mut self) {
        let Some((name, is_dir)) = self.term.files.delete_of.take() else { return };
        if self.files_is_remote() {
            let Some(session) = self.term.sftp.session.clone() else { return };
            let Ok(path) = join_remote_path(&self.term.files.remote_dir.clone(), &name)
            else {
                return;
            };
            let tx = self.term.sftp.tx.clone();
            std::thread::spawn(move || {
                let result = session
                    .fs_op(FsOp::Remove { path, is_dir })
                    .map(|_| format!("已删除 {name}"));
                let _ = tx.send(SftpBgResult::FilesOpDone(result));
            });
        } else {
            let path = self.term.files.local_dir.join(&name);
            let result = if is_dir {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            self.term.files.notice = match result {
                Ok(()) => format!("已删除 {name}"),
                Err(e) => format!("删除失败：{e}"),
            };
            self.files_refresh();
        }
    }

    /// 画布鼠标（0.10.6）：程序开鼠标上报且没按 Shift → 上报
    /// （SGR/legacy）；否则本地选择（拖选/双击选词/三击选行，
    /// 松开自动复制，返回要写剪贴板的文本）。右键：上报模式下
    /// 上报，否则粘贴由 ⌘V 负责、右键不做事（避免误贴）。
    fn term_mouse(
        &mut self,
        kind: MouseKind,
        col: usize,
        row: usize,
        button: MouseButton,
        modifiers: iced::keyboard::Modifiers,
        clicks: u8,
        auto_copy: bool,
    ) -> Option<String> {
        use alacritty_terminal::term::TermMode;
        if kind == MouseKind::Press {
            self.term_set_focused(true);
            self.term.last_input = std::time::Instant::now();
        }
        let session = self.term.sessions.active()?;
        let mode = session.term.mode();
        let reporting = mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift();
        match kind {
            MouseKind::Press => {
                if reporting {
                    self.term.mouse_reported = true;
                    self.term.selecting = false;
                    if let Some(bytes) =
                        mouse_report_bytes(mode, kind, button, col, row, modifiers)
                    {
                        let _ = session.handle.input.send(bytes);
                    }
                } else if button == MouseButton::Left {
                    self.term.mouse_reported = false;
                    self.term.selecting = true;
                    let sel_kind = match clicks {
                        2 => 1,
                        3 => 2,
                        _ => 0,
                    };
                    session.term.selection_start(col, row, sel_kind);
                } else {
                    session.term.selection_clear();
                }
                None
            }
            MouseKind::Drag => {
                if self.term.mouse_reported {
                    if mode.contains(TermMode::MOUSE_DRAG)
                        || mode.contains(TermMode::MOUSE_MOTION)
                    {
                        if let Some(bytes) =
                            mouse_report_bytes(mode, kind, button, col, row, modifiers)
                        {
                            let _ = session.handle.input.send(bytes);
                        }
                    }
                } else if self.term.selecting {
                    session.term.selection_update(col, row);
                }
                None
            }
            MouseKind::Move => {
                if reporting && mode.contains(TermMode::MOUSE_MOTION) {
                    if let Some(bytes) =
                        mouse_report_bytes(mode, kind, button, col, row, modifiers)
                    {
                        let _ = session.handle.input.send(bytes);
                    }
                }
                None
            }
            MouseKind::Release => {
                if self.term.mouse_reported {
                    self.term.mouse_reported = false;
                    if let Some(bytes) =
                        mouse_report_bytes(mode, kind, button, col, row, modifiers)
                    {
                        let _ = session.handle.input.send(bytes);
                    }
                    None
                } else if self.term.selecting {
                    self.term.selecting = false;
                    session.term.selection_update(col, row);
                    // 松开自动复制（设置可关）；选区保留显示，⌘C 可再复制。
                    if auto_copy {
                        session.term.selection_text()
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    /// 画布滚轮（0.10.6）三路分发：鼠标上报 → 滚轮报告；
    /// alt-screen + alternate-scroll → 方向键；否则滚历史。
    /// 分数行累积，触控板小幅滑动不再每事件跳 3 行。
    fn term_wheel(
        &mut self,
        lines: f32,
        col: usize,
        row: usize,
        modifiers: iced::keyboard::Modifiers,
    ) {
        use alacritty_terminal::term::TermMode;
        self.term.wheel_remainder += lines;
        let whole = self.term.wheel_remainder.trunc() as i32;
        if whole == 0 {
            return;
        }
        self.term.wheel_remainder -= whole as f32;
        let count = whole.unsigned_abs().min(12) as usize;
        let up = whole > 0;
        let Some(session) = self.term.sessions.active() else {
            return;
        };
        let mode = session.term.mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift() {
            let bytes = wheel_report_bytes(mode, up, col, row, modifiers);
            for _ in 0..count {
                let _ = session.handle.input.send(bytes.clone());
            }
        } else if mode.contains(TermMode::ALT_SCREEN)
            && mode.contains(TermMode::ALTERNATE_SCROLL)
            && self.store.auth.term_wheel_arrows
        {
            let key: &[u8] = if mode.contains(TermMode::APP_CURSOR) {
                if up { b"\x1bOA" } else { b"\x1bOB" }
            } else if up {
                b"\x1b[A"
            } else {
                b"\x1b[B"
            };
            for _ in 0..count * 3 {
                let _ = session.handle.input.send(key.to_vec());
            }
        } else {
            session.term.scroll_lines(whole * 3);
        }
    }


    // ---- 0.12.0 终端设置集成辅助 ----
    fn term_encoding_for(&self, id: u64) -> String {
        self.term
            .session_encoding
            .get(&id)
            .cloned()
            .unwrap_or_else(|| "UTF-8".to_string())
    }

    /// 输入字节按会话编码转码（UTF-8 直通；非 UTF-8 时把可解码的
    /// UTF-8 文本转过去，控制序列是 ASCII 不受影响）。
    fn term_encode_input(&self, id: u64, bytes: Vec<u8>) -> Vec<u8> {
        let enc = self.term_encoding_for(id);
        if enc.eq_ignore_ascii_case("UTF-8") {
            return bytes;
        }
        let Some(encoding) = encoding_rs::Encoding::for_label(enc.as_bytes()) else {
            return bytes;
        };
        match std::str::from_utf8(&bytes) {
            Ok(text) => encoding.encode(text).0.into_owned(),
            Err(_) => bytes,
        }
    }

    /// 清屏（1.0.8）：按会话 shell 选序列——cmd.exe 发 cls、
    /// PowerShell 发 clear、unix/SSH 发 ^L（cmd 里 ^L 只会原样
    /// 打出，用户 Windows 实测）。菜单与 ⇧⌘K 共用。
    fn term_clear_screen(&mut self) {
        let bytes = self.term.sessions.active().map(|session| {
            crate::term::sessions::clear_screen_bytes(
                session.kind,
                session.shell_cmd.as_deref(),
            )
        });
        if let Some(bytes) = bytes {
            self.term_send_bytes(bytes);
        }
    }

    fn term_send_bytes(&mut self, bytes: Vec<u8>) {
        if let Some(session) = self.term.sessions.active() {
            let id = session.id;
            let bytes = self.term_encode_input(id, bytes);
            if let Some(session) = self.term.sessions.active() {
                let _ = session.handle.input.send(bytes);
                if session.term.display_offset() > 0 {
                    session.term.scroll_to_bottom();
                }
            }
        }
    }

    fn term_paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(session) = self.term.sessions.active() {
            let id = session.id;
            let bytes = paste_bytes(text, session.term.mode());
            let bytes = self.term_encode_input(id, bytes);
            if let Some(session) = self.term.sessions.active() {
                let _ = session.handle.input.send(bytes);
                if session.term.display_offset() > 0 {
                    session.term.scroll_to_bottom();
                }
            }
        }
        self.term.typed_line.clear();
    }

    fn term_history_path() -> PathBuf {
        crate::yt::data_dir().join("term-history")
    }

    fn term_ensure_history(&mut self) {
        if self.term.history_loaded {
            return;
        }
        self.term.history_loaded = true;
        // 建议源：先播种 shell 历史文件（只读，zsh 扩展格式
        // ": 时间戳:0;命令" 剥前缀），再叠 HapCD 自己记录的。
        let home = crate::yt::home_dir();
        for name in [".zsh_history", ".bash_history"] {
            if let Ok(text) = std::fs::read_to_string(home.join(name)) {
                for line in text.lines() {
                    let cmd = match line.strip_prefix(": ") {
                        Some(rest) => rest
                            .split_once(';')
                            .map(|(_, c)| c)
                            .unwrap_or(rest),
                        None => line,
                    };
                    let cmd = cmd.trim();
                    if !cmd.is_empty() {
                        self.term.history.push(cmd.to_string());
                    }
                }
            }
        }
        if self.term.history.len() > 4000 {
            let drop = self.term.history.len() - 4000;
            self.term.history.drain(..drop);
        }
        self.term.history_seed_len = self.term.history.len();
        if let Ok(text) = std::fs::read_to_string(Self::term_history_path()) {
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                self.term.history.push(line.to_string());
            }
        }
    }

    /// 记录一条命令到历史（建议来源）。记录开关关时只进内存不落盘？
    /// Navop 口径：关 = 不靠键入补历史。建议仍可用已有历史文件。
    fn term_record_history(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.term_ensure_history();
        if self.term.history.last().map(|l| l.as_str()) != Some(line) {
            self.term.history.push(line.to_string());
            let own = self.term.history.len() - self.term.history_seed_len;
            if own > 2000 {
                let drop = own - 2000;
                let start = self.term.history_seed_len;
                self.term.history.drain(start..start + drop);
            }
            if self.store.auth.term_record_typed_history {
                let path = Self::term_history_path();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let own = &self.term.history[self.term.history_seed_len..];
                let _ = std::fs::write(&path, own.join("\n"));
            }
        }
        // 0.16.0 历史命令面板条目（时间+会话）；记录开关关时
        // 不记（与 term-history 同口径，密码提示内容不落盘）。
        if self.store.auth.term_record_typed_history {
            self.cmd_hist_ensure_loaded();
            let session = self
                .term
                .sessions
                .active_id
                .and_then(|id| self.term.sessions.get(id))
                .map(|s| s.name.clone())
                .unwrap_or_default();
            let entry = term_panel::CmdEntry {
                cmd: line.to_string(),
                ts: chrono::Local::now().timestamp(),
                session,
            };
            if term_panel::cmd_history_push(&mut self.term.cmd_hist, entry) {
                self.cmd_hist_save();
            }
        }
    }

    fn cmd_hist_path() -> PathBuf {
        crate::yt::data_dir().join("command_history.json")
    }

    fn cmd_hist_ensure_loaded(&mut self) {
        if self.term.cmd_hist_loaded {
            return;
        }
        self.term.cmd_hist_loaded = true;
        let path = Self::cmd_hist_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(list) = serde_json::from_str::<Vec<term_panel::CmdEntry>>(&text) {
                self.term.cmd_hist = list;
                return;
            }
        }
        // 首次：用已有命令历史（shell 播种 + HapCD 记录）播种，
        // 之后以 command_history.json 为准（删光不复活）。
        self.term_ensure_history();
        let seed: Vec<String> = self.term.history.clone();
        for cmd in seed {
            term_panel::cmd_history_push(
                &mut self.term.cmd_hist,
                term_panel::CmdEntry { cmd, ts: 0, session: String::new() },
            );
        }
        self.cmd_hist_save();
    }

    fn cmd_hist_save(&self) {
        let path = Self::cmd_hist_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&self.term.cmd_hist) {
            let _ = std::fs::write(&path, text);
        }
    }

    /// 当前键入行的历史建议（幽灵文本只显示剩余部分）。
    fn term_suggestion(&self) -> Option<String> {
        let auth = &self.store.auth;
        if !auth.term_cmd_autocomplete || !auth.term_suggestion_popup {
            return None;
        }
        let full = crate::term_logic::suggest(&self.term.history, &self.term.typed_line)?;
        Some(full[self.term.typed_line.len()..].to_string())
    }

    /// 关键字通知扫描（0.15.0）：勾选「通知」的规则在看不到的
    /// 会话（非当前标签/不在终端页/窗口未聚焦）输出里命中时弹
    /// 系统通知；同一会话同一规则 10 秒内只弹一次，防刷屏。
    fn keyword_notify_scan(&mut self, session_id: u64, name: &str, raw: &[u8]) {
        let auth = &self.store.auth;
        if !auth.keyword_highlight_enabled {
            return;
        }
        let visible = self.page == Page::Terminal
            && self.term.sessions.active_id == Some(session_id)
            && self.term.focused;
        if visible {
            return;
        }
        // 规则指纹变了才重编译通知正则。
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for r in &auth.keyword_rules {
            r.keyword.hash(&mut hasher);
            r.enabled.hash(&mut hasher);
            r.notify.hash(&mut hasher);
            r.note.hash(&mut hasher);
        }
        let fingerprint = hasher.finish();
        if self.term.keyword_notify_cache.0 != fingerprint {
            let compiled = auth
                .keyword_rules
                .iter()
                .enumerate()
                .filter(|(_, r)| r.enabled && r.notify && !r.keyword.trim().is_empty())
                .filter_map(|(i, r)| {
                    regex::Regex::new(&r.keyword)
                        .ok()
                        .map(|re| (i, re, r.note.clone()))
                })
                .collect();
            self.term.keyword_notify_cache = (fingerprint, compiled);
        }
        if self.term.keyword_notify_cache.1.is_empty() {
            return;
        }
        let text = strip_ansi(&String::from_utf8_lossy(raw));
        let now = std::time::Instant::now();
        let mut to_notify: Vec<(usize, String, String)> = Vec::new();
        for (idx, re, note) in &self.term.keyword_notify_cache.1 {
            if let Some(line) = text.lines().find(|l| re.is_match(l)) {
                if keyword_notify_due(
                    self.term.keyword_notify_last.get(&(session_id, *idx)).copied(),
                    now,
                ) {
                    let snippet: String = line.trim().chars().take(120).collect();
                    to_notify.push((*idx, note.clone(), snippet));
                }
            }
        }
        for (idx, note, snippet) in to_notify {
            self.term.keyword_notify_last.insert((session_id, idx), now);
            let title = if note.is_empty() {
                format!("HapCD · {name}")
            } else {
                format!("HapCD · {name} · {note}")
            };
            self.term_system_notify(&title, &snippet, true);
        }
    }

    /// 系统通知（OSC 9/777 与测试按钮）：平台命令实现，无新依赖。
    fn term_system_notify(&self, title: &str, body: &str, force: bool) {
        let auth = &self.store.auth;
        if !force {
            match auth.term_notify_timing.as_str() {
                "never" => return,
                "always" => {}
                _ => {
                    // 窗口未聚焦或非当前标签页时通知：终端页聚焦时不打扰。
                    if self.page == Page::Terminal && self.term.focused {
                        return;
                    }
                }
            }
        }
        let sound = auth.term_notify_sound;
        let title = title.replace('"', "'");
        let body = body.replace('"', "'");
        std::thread::spawn(move || {
            #[cfg(target_os = "macos")]
            {
                let script = if sound {
                    format!(
                        "display notification \"{body}\" with title \"{title}\" sound name \"Glass\""
                    )
                } else {
                    format!("display notification \"{body}\" with title \"{title}\"")
                };
                let _ = std::process::Command::new("osascript")
                    .args(["-e", &script])
                    .output();
            }
            #[cfg(target_os = "linux")]
            {
                let _ = std::process::Command::new("notify-send")
                    .args([&title, &body])
                    .output();
                if sound {
                    let _ = std::process::Command::new("paplay")
                        .arg("/usr/share/sounds/freedesktop/stereo/message.oga")
                        .output();
                }
            }
            #[cfg(target_os = "windows")]
            {
                let audio = if sound { "" } else { "<audio silent='true'/>" };
                let script = format!(
                    "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; $t = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); $t.GetElementsByTagName('text')[0].AppendChild($t.CreateTextNode('{title}')) > $null; $t.GetElementsByTagName('text')[1].AppendChild($t.CreateTextNode('{body}')) > $null; if ('{audio}' -ne '') {{ $a=$t.CreateElement('audio'); $a.SetAttribute('silent','true'); $t.DocumentElement.AppendChild($a) > $null }}; [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('HapCD').Show([Windows.UI.Notifications.ToastNotification]::new($t))"
                );
                let _ = std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", &script])
                    .output();
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            {
                let _ = (title, body, sound);
            }
        });
    }


    /// 默认终端命令解析：空 = 系统默认；自定义名称查表；否则原样路径。
    fn term_default_shell_cmd(&self) -> Option<String> {
        let v = self.store.auth.term_default_shell.trim();
        if v.is_empty() {
            return None;
        }
        if let Some(c) = self
            .store
            .auth
            .term_custom_shells
            .iter()
            .find(|c| c.name == v)
        {
            if !c.command.trim().is_empty() {
                return Some(c.command.clone());
            }
            return None;
        }
        Some(v.to_string())
    }

    /// 会话日志文件（自动记录会话）：~/.hapcd/logs/<名>-<id>.log，
    /// 输出原样追加（ANSI 保留，less -R 可看）。
    fn term_log_output(&mut self, id: u64, name: &str, bytes: &[u8]) {
        if !self.store.auth.term_auto_log {
            return;
        }
        use std::io::Write;
        if !self.term.log_files.contains_key(&id) {
            let dir = crate::yt::data_dir().join("logs");
            if std::fs::create_dir_all(&dir).is_err() {
                return;
            }
            let safe: String = name
                .chars()
                .map(|c| if c.is_alphanumeric() || "-_.@".contains(c) { c } else { '_' })
                .collect();
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let path = dir.join(format!("{safe}-{id}-{stamp}.log"));
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                self.term.log_files.insert(id, f);
            }
        }
        if let Some(f) = self.term.log_files.get_mut(&id) {
            let _ = f.write_all(bytes);
        }
    }


    /// 终端按键（0.12.0）：键入行跟踪（建议/历史/高危确认）+
    /// 编码转码后发送。→ 接受建议（有建议时），Tab 归 shell。
    fn term_handle_key(
        &mut self,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<&str>,
    ) {
        use keyboard::key::Named;
        self.term_ensure_history();
        // 全屏程序（vim 等）里不做建议接受/高危拦截，键入行也清掉防串话。
        let alt_screen = self
            .term
            .sessions
            .active()
            .map(|s| {
                s.term
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
            })
            .unwrap_or(false);
        if alt_screen {
            self.term.typed_line.clear();
        }
        // 建议接受：→ 且有幽灵建议且无修饰键。
        if !alt_screen
            && matches!(key, keyboard::Key::Named(Named::ArrowRight))
            && !modifiers.command()
            && !modifiers.control()
            && !modifiers.alt()
        {
            if let Some(rest) = self.term_suggestion() {
                self.term.typed_line.push_str(&rest);
                self.term_send_bytes(rest.into_bytes());
                return;
            }
        }
        let is_enter = matches!(key, keyboard::Key::Named(Named::Enter));
        if is_enter && !alt_screen && self.store.auth.term_dangerous_confirm {
            if let Some(reason) =
                crate::term_logic::dangerous_command(&self.term.typed_line)
            {
                let line = self.term.typed_line.clone();
                self.term.confirm =
                    Some(TermConfirm::Dangerous(line, reason.to_string()));
                return;
            }
        }
        let Some(session) = self.term.sessions.active() else {
            return;
        };
        let mode = session.term.mode();
        let id = session.id;
        let Some(bytes) = key_to_bytes(key, modifiers, text, mode) else {
            return;
        };
        session.term.selection_clear();
        self.term.last_input = std::time::Instant::now();
        let bytes = self.term_encode_input(id, bytes);
        if let Some(session) = self.term.sessions.active() {
            let _ = session.handle.input.send(bytes);
            if session.term.display_offset() > 0 {
                session.term.scroll_to_bottom();
            }
        }
        // 键入行维护（粗粒度：可打印字符追加、退格删一字、
        // Ctrl+C/U 清行、回车记录历史后清行、方向键清行防错位）。
        match key {
            keyboard::Key::Named(Named::Enter) => {
                let line = std::mem::take(&mut self.term.typed_line);
                // echo-off 守卫：当前行像密码提示时绝不记录。
                let pw_prompt = self
                    .term
                    .sessions
                    .active()
                    .map(|s| {
                        s.term
                            .all_lines()
                            .iter()
                            .rev()
                            .find(|l| !l.trim().is_empty())
                            .is_some_and(|l| term_panel::password_prompt_like(l))
                    })
                    .unwrap_or(false);
                if self.store.auth.term_record_typed_history && !pw_prompt {
                    self.term_record_history(&line);
                }
                // 记录开关关时键入行不留内存（密码提示下键入的
                // 内容不会进建议源）；建议改靠 shell 历史文件播种。
            }
            keyboard::Key::Named(Named::Backspace) => {
                self.term.typed_line.pop();
            }
            keyboard::Key::Named(
                Named::ArrowUp | Named::ArrowDown | Named::ArrowLeft | Named::Tab
                | Named::Escape,
            ) => {
                self.term.typed_line.clear();
            }
            keyboard::Key::Character(c) => {
                if modifiers.control() {
                    if c.as_str() == "c" || c.as_str() == "u" {
                        self.term.typed_line.clear();
                    }
                } else if !modifiers.command() {
                    if let Some(t) = text {
                        if t.chars().all(|ch| !ch.is_control()) {
                            self.term.typed_line.push_str(t);
                        }
                    }
                }
            }
            _ => {}
        }
    }



    /// 路径同步反向：SFTP 远程栏导航后终端 cd 过去（单引号转义）。
    fn term_path_sync_cd(&mut self, path: &str) {
        if !self.store.auth.term_path_sync {
            return;
        }
        let Some(id) = self.term.sftp.for_session else {
            return;
        };
        if self.term.session_cwd.get(&id).map(|c| c.as_str()) == Some(path) {
            return;
        }
        let quoted = path.replace('\'', "'\\''");
        if let Some(session) = self.term.sessions.get_mut(id) {
            let _ = session
                .handle
                .input
                .send(format!("cd '{quoted}'\r").into_bytes());
        }
    }

    /// 粘贴图片上传：写远程 /tmp/hapcd-paste-<ts>.png 并把路径插入终端。
    /// 需要 SFTP 已连接（文件面板打开过）；没连则提示先开文件面板。
    fn term_upload_pasted_image(&mut self, bytes: Vec<u8>) {
        let Some(session) = &self.term.sftp.session else {
            self.term.status_line =
                "粘贴图片上传需要先打开文件传输面板连上 SFTP。".to_string();
            return;
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let remote = format!("/tmp/hapcd-paste-{stamp}.png");
        match session.write_file(&remote, bytes) {
            Ok(_) => {
                self.term_send_bytes(remote.clone().into_bytes());
                self.term.status_line = format!("图片已上传：{remote}");
            }
            Err(e) => {
                self.term.status_line = format!("图片上传失败：{e}");
            }
        }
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
        let font_size = self.term_font_size();
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.set_font_size(font_size);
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
    fn term_poll_events(&mut self) -> Option<String> {
        const PER_SESSION_BUDGET: usize = 256 * 1024;
        const GLOBAL_BUDGET: usize = 1024 * 1024;
        // 先只收事件、记结果：sessions 和 ssh_extras 是 TermUi 里两个
        // 并列的字段，循环里同时借会打架，所以收完再统一处理。
        struct Drained {
            id: u64,
            got_output: bool,
            exited: Option<Option<i32>>,
            error: Option<String>,
            osc: Vec<crate::term_logic::OscEvent>,
            raw: Vec<u8>,
            name: String,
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
            let sid = self.term.sessions.sessions[(start + offset) % count].id;
            let encoding = self.term_encoding_for(sid);
            let session = &mut self.term.sessions.sessions[(start + offset) % count];
            let mut item = Drained {
                id: session.id,
                got_output: false,
                exited: None,
                error: None,
                osc: Vec::new(),
                raw: Vec::new(),
                name: session.name.clone(),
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
                                item.osc.extend(crate::term_logic::scan_osc_sequences(&merged));
                                item.raw.extend_from_slice(&merged);
                                let decoded = decode_term_output(&encoding, &merged);
                                session.feed_output(&decoded);
                                merged.clear();
                                fully_drained = false;
                                break;
                            }
                        }
                        TermEvent::Connected => {
                            // 0.16.11 shell 已打开：立刻算已连接，
                            // 不等提示符第一批输出（慢 motd 不再
                            // 长时间挂「正在连接…」）。
                            item.got_output = true;
                        }
                        TermEvent::Notice(line) => {
                            // 0.16.4 连接阶段行：只进画面，不算输出
                            // （不触发已连接/日志/关键字通知）。
                            if !merged.is_empty() {
                                fed += merged.len();
                                item.osc.extend(crate::term_logic::scan_osc_sequences(&merged));
                                item.raw.extend_from_slice(&merged);
                                let decoded = decode_term_output(&encoding, &merged);
                                session.feed_output(&decoded);
                                merged.clear();
                            }
                            session.feed_output(format!("{line}\r\n").as_bytes());
                        }
                        TermEvent::Exited(code) => {
                            if !merged.is_empty() {
                                fed += merged.len();
                                item.osc.extend(crate::term_logic::scan_osc_sequences(&merged));
                                item.raw.extend_from_slice(&merged);
                                let decoded = decode_term_output(&encoding, &merged);
                                session.feed_output(&decoded);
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
                                item.osc.extend(crate::term_logic::scan_osc_sequences(&merged));
                                item.raw.extend_from_slice(&merged);
                                let decoded = decode_term_output(&encoding, &merged);
                                session.feed_output(&decoded);
                                merged.clear();
                            }
                            session.feed_output(format!("连接失败：{msg}\r\n").as_bytes());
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
                    item.osc.extend(crate::term_logic::scan_osc_sequences(&merged));
                    item.raw.extend_from_slice(&merged);
                    let decoded = decode_term_output(&encoding, &merged);
                    session.feed_output(&decoded);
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
            if !item.raw.is_empty() {
                self.term_log_output(item.id, &item.name, &item.raw);
                self.term_record_output(item.id, &item.raw);
                self.keyword_notify_scan(item.id, &item.name, &item.raw);
                // 0.13.0 自动登录（Expect）：把输出喂观察器，
                // 命中的应答行发回会话（不写日志、不回显秘密）。
                if let Some(watcher) = self.term.expect_watchers.get_mut(&item.id) {
                    let text = String::from_utf8_lossy(&item.raw);
                    let answers = watcher.feed(&text);
                    if !answers.is_empty() {
                        if let Some(session) = self.term.sessions.get(item.id) {
                            for line in answers {
                                let _ = session
                                    .handle
                                    .input
                                    .send(format!("{line}\r").into_bytes());
                            }
                        }
                    }
                }
            }
            for ev in &item.osc {
                match ev {
                    crate::term_logic::OscEvent::Cwd(path) => {
                        self.term.session_cwd.insert(item.id, path.clone());
                        // 文件面板目录跟随（0.14.0）。
                        if self.term.sessions.active_id == Some(item.id) {
                            self.files_follow_now();
                        }
                        // 路径同步：SFTP 远程栏跟随终端 cwd。
                        if self.store.auth.term_path_sync
                            && self.term.sftp.for_session == Some(item.id)
                            && self.term.sftp.remote_dir != *path
                        {
                            self.term.sftp.remote_dir = path.clone();
                            if self.term.sftp.connected {
                                self.sftp_spawn_list();
                            }
                        }
                    }
                    crate::term_logic::OscEvent::Notify { title, body } => {
                        let title = if title.is_empty() { "HapCD 终端" } else { title };
                        self.term_system_notify(title, body, false);
                    }
                }
            }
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
                        self.files_rebind();
                    }
                }
            }
            if let Some(code) = item.exited {
                if self.term.sftp.for_session == Some(item.id) {
                    self.sftp_shutdown();
                }
                let is_ssh = self.term.ssh_extras.remove(&item.id).is_some();
                self.term.expect_watchers.remove(&item.id);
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
        // OSC 52 复制 + 同步帧超时兜底（0.10.6）。
        let mut clipboard_text = None;
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.flush_expired_sync();
            if let Some(text) = session.term.take_clipboard().pop() {
                clipboard_text = Some(text);
            }
        }
        clipboard_text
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
        // 0.13.0 钥匙串凭据：选了凭据就用它的用户名/密码/私钥，
        // 不用再手填；钥匙串锁定或凭据已删时先去钥匙串页处理。
        let cred: Option<Credential> = if self.term.ssh_form.credential_id.is_empty() {
            None
        } else {
            match self.keychain.vault.as_ref().and_then(|v| {
                v.credentials()
                    .iter()
                    .find(|c| c.id == self.term.ssh_form.credential_id)
                    .cloned()
            }) {
                Some(c) => Some(c),
                None => {
                    self.term.show_new_host = false;
                    self.page = Page::Keychain;
                    self.keychain.status = if self.keychain.vault.is_none() {
                        "这台主机引用了钥匙串凭据，先解锁钥匙串再连接。".to_string()
                    } else {
                        "引用的凭据已不存在，请重新选择或改回手动填写。".to_string()
                    };
                    self.term.status_line = "先解锁钥匙串再连接。".to_string();
                    return;
                }
            }
        };
        let user = if self.term.ssh_form.user.trim().is_empty() {
            cred.as_ref()
                .map(|c| c.effective_username().trim().to_string())
                .unwrap_or_default()
        } else {
            self.term.ssh_form.user.trim().to_string()
        };
        if host.is_empty() || user.is_empty() {
            self.term.status_line = "先填主机和用户名（或选一条带用户名的凭据）。".to_string();
            return;
        }
        let port: u16 = self.term.ssh_form.port.trim().parse().unwrap_or(22);
        let auth = if let Some(c) = &cred {
            if !c.key_content.trim().is_empty() {
                SshAuth::KeyContent {
                    content: c.key_content.clone(),
                    passphrase: if c.key_passphrase.is_empty() {
                        None
                    } else {
                        Some(c.key_passphrase.clone())
                    },
                }
            } else if !c.key_path.trim().is_empty() {
                SshAuth::Key {
                    path: expand_tilde(&c.key_path),
                    passphrase: if c.key_passphrase.is_empty() {
                        None
                    } else {
                        Some(c.key_passphrase.clone())
                    },
                }
            } else if c.password.is_empty() {
                SshAuth::Auto
            } else {
                SshAuth::Password(c.password.clone())
            }
        } else {
            match self.term.ssh_form.auth_kind {
                // 0.16.4 密码留空 = Auto（agent/默认密钥/弹窗），
                // 密钥路径留空同理，不再静默挂死。
                SshAuthKind::Password => {
                    if self.term.ssh_form.password.is_empty() {
                        SshAuth::Auto
                    } else {
                        SshAuth::Password(self.term.ssh_form.password.clone())
                    }
                }
                SshAuthKind::Key => {
                    if self.term.ssh_form.key_path.trim().is_empty() {
                        SshAuth::Auto
                    } else {
                        SshAuth::Key {
                            path: expand_tilde(self.term.ssh_form.key_path.trim()),
                            passphrase: if self.term.ssh_form.password.is_empty() {
                                None
                            } else {
                                Some(self.term.ssh_form.password.clone())
                            },
                        }
                    }
                }
            }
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
        self.term_focus_leave_active();
        let id = self.term.sessions.add_ssh(
            name,
            TermState::new(cols, rows),
            handle,
        );
        self.term
            .session_encoding
            .insert(id, self.store.auth.term_encoding.clone());
        self.apply_term_appearance();
        self.term.ssh_extras.insert(
            id,
            SshExtra {
                remainder,
                status: "正在连接…".to_string(),
            },
        );
        self.term.ssh_retry.insert(
            id,
            SavedHost {
                name: self.term.ssh_form.name.trim().to_string(),
                host: host.clone(),
                port,
                user: user.clone(),
                credential_id: self.term.ssh_form.credential_id.clone(),
            },
        );
        // 0.13.0 自动登录：凭据带 Expect 规则时挂观察器，
        // 输出里出现用户名/密码提示按序自动应答。
        if let Some(c) = &cred {
            if c.has_expect() {
                if let Some(watcher) = ExpectWatcher::new(c) {
                    self.term.expect_watchers.insert(id, watcher);
                }
            }
        }
        // 每路连接各记各的：已有一路在连也不拦着再连一台。
        self.term.connecting_sessions.insert(id);
        self.term.show_new_host = false;
        self.term_focus_new_active();
        // 主机去重（host+port+user）后存进 hosts.json，只存名字+三项，不存密码。
        // 名字非空才记名字：空名字的主机不占名字位，边栏显示 user@host:port。
        let saved_name = self.term.ssh_form.name.trim().to_string();
        let saved_cred = self.term.ssh_form.credential_id.clone();
        self.term_remember_host(saved_name, host, port, user, saved_cred);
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

    /// 按设置「默认本地文件夹」切本地栏（0.11.2）。
    fn sftp_apply_default_local_dir(&mut self) {
        let home = sftp_default_local_dir();
        let (dir, hint) = remote_edit::resolve_default_local_dir(
            &self.store.auth.sftp_default_local_dir,
            &home,
        );
        self.term.sftp.local_dir = dir;
        self.term.sftp.local_selected = None;
        if let Some(hint) = hint {
            self.term.sftp.notice = hint;
        }
        self.sftp_refresh_local();
    }

    /// 双击远程行：目录进入；图片下载到临时目录用系统查看器打开；
    /// 普通文件按设置默认打开方式（内置/外部编辑器）。
    fn sftp_remote_open_selected(&mut self) {
        let Some(i) = self.term.sftp.remote_selected else { return };
        let Some(entry) = self.term.sftp.remote_entries.get(i).cloned() else { return };
        if entry.is_dir {
            let _ = self.update(Message::SftpRemoteEnter);
            return;
        }
        if remote_edit::is_image_name(&entry.name) {
            self.sftp_open_image(&entry);
            return;
        }
        let external = self.store.auth.sftp_editor_open_mode == "external";
        self.sftp_edit_selected(external);
    }

    fn sftp_selected_remote(&self) -> Option<(RemoteEntry, String)> {
        let i = self.term.sftp.remote_selected?;
        let entry = self.term.sftp.remote_entries.get(i)?.clone();
        if entry.is_dir {
            return None;
        }
        let path = join_remote_path(&self.term.sftp.remote_dir, &entry.name).ok()?;
        Some((entry, path))
    }

    fn sftp_open_image(&mut self, entry: &RemoteEntry) {
        let Some(session) = self.term.sftp.session.clone() else { return };
        if !remote_edit::within_editor_cap(entry.size, self.store.auth.sftp_editor_max_mib) {
            self.term.sftp.notice = format!(
                "图片 {} 超过上限 {}，未打开（可在设置 · SFTP · 远程文件编辑器调大）。",
                human_size(entry.size),
                human_size(remote_edit::editor_cap_bytes(self.store.auth.sftp_editor_max_mib))
            );
            return;
        }
        let Ok(remote) = join_remote_path(&self.term.sftp.remote_dir.clone(), &entry.name)
        else { return };
        let cap = remote_edit::editor_cap_bytes(self.store.auth.sftp_editor_max_mib);
        let name = entry.name.clone();
        self.term.sftp.notice = format!("正在打开图片 {name}…");
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = session.read_file(&remote, cap).and_then(|data| {
                let dir = std::env::temp_dir().join("hapcd-remote-images");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join(&name);
                std::fs::write(&path, &data.bytes).map_err(|e| e.to_string())?;
                Ok(path)
            });
            let _ = tx.send(SftpBgResult::ImageReady(result));
        });
    }

    /// 用内置/外部编辑器打开选中远程文件（大小上限先拦）。
    fn sftp_edit_selected(&mut self, external: bool) {
        if !self.term.sftp.connected {
            return;
        }
        let Some((entry, remote)) = self.sftp_selected_remote() else {
            self.term.sftp.notice = "先在右侧选一个远程文件。".to_string();
            return;
        };
        if !remote_edit::within_editor_cap(entry.size, self.store.auth.sftp_editor_max_mib) {
            self.term.sftp.notice = format!(
                "{} 有 {}，超过可编辑上限 {}，未打开（设置 · SFTP · 远程文件编辑器可调）。",
                entry.name,
                human_size(entry.size),
                human_size(remote_edit::editor_cap_bytes(self.store.auth.sftp_editor_max_mib))
            );
            return;
        }
        let Some(session) = self.term.sftp.session.clone() else { return };
        let cap = remote_edit::editor_cap_bytes(self.store.auth.sftp_editor_max_mib);
        let name = entry.name.clone();
        let tx = self.term.sftp.tx.clone();
        if external {
            self.term.sftp.notice = format!("正在用外部编辑器打开 {name}…");
            std::thread::spawn(move || {
                let result = session.read_file(&remote, cap).and_then(|data| {
                    let dir = std::env::temp_dir()
                        .join("hapcd-remote-edit")
                        .join(format!("{}", std::process::id()));
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let path = dir.join(&name);
                    std::fs::write(&path, &data.bytes).map_err(|e| e.to_string())?;
                    Ok((path, data.stat))
                });
                let _ = tx.send(SftpBgResult::ExternalReady {
                    remote_path: remote,
                    name,
                    result,
                });
            });
        } else {
            self.term.sftp.editor_loading = true;
            self.term.sftp.notice = format!("正在打开 {name}…");
            std::thread::spawn(move || {
                let result = session.read_file(&remote, cap).and_then(|data| {
                    String::from_utf8(data.bytes)
                        .map(|text| (text, data.stat))
                        .map_err(|_| "文件不是 UTF-8 文本，内置编辑器打不开，可用外部编辑器。".to_string())
                });
                let _ = tx.send(SftpBgResult::EditorOpened {
                    remote_path: remote,
                    name,
                    result,
                });
            });
        }
    }

    /// 内置编辑器保存：上传前（设置开时）先比远程状态，变了先确认。
    fn sftp_editor_save(&mut self, force: bool) {
        let Some(session) = self.term.sftp.session.clone() else { return };
        let Some(editor) = &mut self.term.sftp.editor else { return };
        if editor.saving {
            return;
        }
        editor.saving = true;
        editor.confirm_overwrite = false;
        editor.status = "保存中…".to_string();
        let remote = editor.remote_path.clone();
        let orig = editor.orig;
        let bytes = editor.content.text().into_bytes();
        let check = self.store.auth.sftp_editor_check_remote && !force;
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            if check {
                match session.stat(&remote) {
                    Ok(now)
                        if remote_edit::remote_changed(
                            orig.size,
                            orig.modified,
                            now.size,
                            now.modified,
                        ) =>
                    {
                        let _ = tx.send(SftpBgResult::EditorRemoteChanged);
                        return;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(SftpBgResult::EditorSaved(Err(e)));
                        return;
                    }
                }
            }
            let result = session.write_file(&remote, bytes);
            let _ = tx.send(SftpBgResult::EditorSaved(result));
        });
    }

    /// 外部编辑临时文件上传回远程（自动监听或确认后调用）。
    fn sftp_external_upload(&mut self, remote: &str, temp: &std::path::Path, force: bool) {
        let Some(session) = self.term.sftp.session.clone() else { return };
        let orig = self
            .term
            .sftp
            .external_watches
            .iter()
            .find(|w| w.remote_path == remote)
            .map(|w| w.orig);
        for watch in &mut self.term.sftp.external_watches {
            if watch.remote_path == remote {
                watch.uploading = true;
            }
        }
        let remote = remote.to_string();
        let temp = temp.to_path_buf();
        let check = self.store.auth.sftp_editor_check_remote && !force;
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let bytes = match std::fs::read(&temp) {
                Ok(b) => b,
                Err(e) => {
                    let _ = tx.send(SftpBgResult::ExternalUploaded {
                        remote_path: remote,
                        result: Err(format!("读取临时文件失败：{e}")),
                    });
                    return;
                }
            };
            if check {
                if let (Some(orig), Ok(now)) = (orig, session.stat(&remote)) {
                    if remote_edit::remote_changed(
                        orig.size,
                        orig.modified,
                        now.size,
                        now.modified,
                    ) {
                        let _ = now;
                        let _ = tx.send(SftpBgResult::ExternalRemoteChanged {
                            remote_path: remote,
                            temp_path: temp,
                        });
                        return;
                    }
                }
            }
            let result = session.write_file(&remote, bytes);
            let _ = tx.send(SftpBgResult::ExternalUploaded {
                remote_path: remote,
                result,
            });
        });
    }

    /// Tick 里轮询外部编辑临时文件：保存了就自动上传（设置开时）。
    fn sftp_poll_external(&mut self) {
        if !self.store.auth.sftp_external_auto_upload {
            return;
        }
        let mut changed: Vec<(String, PathBuf)> = Vec::new();
        for watch in &mut self.term.sftp.external_watches {
            if watch.uploading {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&watch.temp_path) else { continue };
            let mtime = meta.modified().ok();
            if mtime != watch.last_mtime || meta.len() != watch.last_size {
                watch.last_mtime = mtime;
                watch.last_size = meta.len();
                changed.push((watch.remote_path.clone(), watch.temp_path.clone()));
            }
        }
        for (remote, temp) in changed {
            self.term.sftp.notice = "外部编辑器已保存，正在上传…".to_string();
            self.sftp_external_upload(&remote, &temp, false);
        }
    }

    /// 其它已连接 SSH 会话（跨会话复制的目标候选）。
    fn sftp_other_sessions(&self) -> Vec<(u64, String, SshConnection)> {
        let current = self.term.sftp.for_session;
        self.term
            .sessions
            .sessions
            .iter()
            .filter(|s| s.kind == TermSessionKind::Ssh && Some(s.id) != current)
            .filter_map(|s| {
                let extra = self.term.ssh_extras.get(&s.id)?;
                if extra.status != "已连接" {
                    return None;
                }
                let conn = extra.remainder.connection.lock().ok()?.clone()?;
                Some((s.id, s.name.clone(), conn))
            })
            .collect()
    }

    /// 服务器间复制：选中远程项经本机临时目录中转到目标会话家目录；
    /// 目标已有同名项则中止（不覆盖）。开关关时按钮不可用。
    fn sftp_copy_to_session(&mut self, target_id: u64) {
        if !self.store.auth.sftp_direct_transfer || self.term.sftp.copy_busy {
            return;
        }
        let Some(src_session) = self.term.sftp.session.clone() else { return };
        let Some(i) = self.term.sftp.remote_selected else {
            self.term.sftp.notice = "先在右侧选一个远程文件或目录。".to_string();
            return;
        };
        let Some(entry) = self.term.sftp.remote_entries.get(i).cloned() else { return };
        let Ok(remote) = join_remote_path(&self.term.sftp.remote_dir.clone(), &entry.name)
        else { return };
        let Some((_, target_name, conn)) =
            self.sftp_other_sessions().into_iter().find(|(id, _, _)| *id == target_id)
        else {
            self.term.sftp.notice = "目标会话已断开。".to_string();
            return;
        };
        self.term.sftp.copy_busy = true;
        self.term.sftp.notice = format!("正在复制 {} 到 {target_name}…", entry.name);
        let name = entry.name.clone();
        let tx = self.term.sftp.tx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let dest = SftpSession::open(conn.handle, &conn.endpoint, &conn.fingerprint)?;
                // 等 Connected 事件拿目标家目录。
                let mut home = String::new();
                for _ in 0..200 {
                    match dest.try_recv() {
                        Some(SftpEvent::Connected { home: h }) => {
                            home = h;
                            break;
                        }
                        Some(SftpEvent::Disconnected(m)) => return Err(m),
                        _ => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
                if home.is_empty() {
                    return Err("目标 SFTP 未就绪".to_string());
                }
                if dest
                    .list_dir(&home)?
                    .iter()
                    .any(|e| e.name == name)
                {
                    dest.shutdown();
                    return Err(format!(
                        "目标家目录已有 {name}，未覆盖（先在目标上改名或删除再复制）。"
                    ));
                }
                let tmp = std::env::temp_dir()
                    .join(format!("hapcd-copy-{}-{}", std::process::id(), target_id));
                let _ = std::fs::remove_dir_all(&tmp);
                std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
                // 中转下载/上传的冲突提问自动答覆盖：临时目录是新建的、
                // 目标已查过无同名，不会真冲突；Error 自动跳过防挂死。
                let answer = |session: &SftpSession| {
                    while let Some(event) = session.try_recv() {
                        if let SftpEvent::Question(q) = event {
                            let choice = match q.kind() {
                                TransferQuestionKind::Conflict => TransferChoice::Overwrite,
                                _ => TransferChoice::Skip,
                            };
                            let _ = session.answer_question(
                                q.id(),
                                TransferAnswer::new(choice, true),
                            );
                        }
                    }
                };
                let dl = {
                    let src = src_session.clone();
                    let remote2 = remote.clone();
                    let tmp2 = tmp.clone();
                    let handle = std::thread::spawn(move || src.download(&remote2, &tmp2));
                    while !handle.is_finished() {
                        answer(&src_session);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    handle.join().map_err(|_| "下载线程异常".to_string())?
                };
                dl?;
                let local = tmp.join(&name);
                let dest = Arc::new(dest);
                let up = {
                    let dest2 = dest.clone();
                    let home2 = home.clone();
                    let handle =
                        std::thread::spawn(move || dest2.upload(&local, &home2));
                    while !handle.is_finished() {
                        answer(&dest);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    handle.join().map_err(|_| "上传线程异常".to_string())?
                };
                let summary = up?;
                dest.shutdown();
                let _ = std::fs::remove_dir_all(&tmp);
                Ok(format!(
                    "已复制 {name} 到 {target_name} 家目录（{} 个文件，经本机中转）",
                    summary.succeeded
                ))
            })();
            let _ = tx.send(SftpBgResult::CopyToDone(result));
        });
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
                            self.sftp_apply_default_local_dir();
                            self.files_refresh();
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
                SftpBgResult::EditorOpened { remote_path, name, result } => {
                    self.term.sftp.editor_loading = false;
                    match result {
                        Ok((text, stat)) => {
                            self.term.sftp.editor = Some(RemoteEditorUi {
                                remote_path,
                                name: name.clone(),
                                content: text_editor::Content::with_text(&text),
                                dirty: false,
                                orig: stat,
                                saving: false,
                                status: "已保存".to_string(),
                                confirm_overwrite: false,
                            });
                            self.term.sftp.notice = format!("正在编辑 {name}");
                        }
                        Err(e) => self.term.sftp.notice = e,
                    }
                }
                SftpBgResult::EditorSaved(result) => {
                    if let Some(editor) = &mut self.term.sftp.editor {
                        editor.saving = false;
                        match result {
                            Ok(stat) => {
                                editor.orig = stat;
                                editor.dirty = false;
                                editor.status = "已保存".to_string();
                                self.term.sftp.notice =
                                    format!("{} 已保存到远程", editor.name);
                            }
                            Err(e) => editor.status = format!("保存失败：{e}"),
                        }
                    }
                    self.sftp_spawn_list();
                }
                SftpBgResult::EditorRemoteChanged => {
                    if let Some(editor) = &mut self.term.sftp.editor {
                        editor.saving = false;
                        editor.confirm_overwrite = true;
                        editor.status =
                            "远程文件在打开后被改过，覆盖会丢掉那边的修改。".to_string();
                    }
                }
                SftpBgResult::ExternalReady { remote_path, name, result } => {
                    match result {
                        Ok((temp_path, stat)) => {
                            let editor_name = self.store.auth.sftp_external_editor.clone();
                            match remote_edit::open_external(&editor_name, &temp_path) {
                                Ok(()) => {
                                    let meta = std::fs::metadata(&temp_path).ok();
                                    self.term.sftp.external_watches.retain(|w| {
                                        w.remote_path != remote_path
                                    });
                                    self.term.sftp.external_watches.push(ExternalEditWatch {
                                        remote_path,
                                        last_mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                                        last_size: meta.map(|m| m.len()).unwrap_or(0),
                                        temp_path,
                                        orig: stat,
                                        uploading: false,
                                    });
                                    self.term.sftp.notice = if self.store.auth.sftp_external_auto_upload {
                                        format!("{name} 已在外部编辑器打开，保存后自动上传")
                                    } else {
                                        format!("{name} 已在外部编辑器打开（自动上传关，修改不会回传）")
                                    };
                                }
                                Err(e) => self.term.sftp.notice = e,
                            }
                        }
                        Err(e) => self.term.sftp.notice = e,
                    }
                }
                SftpBgResult::ExternalUploaded { remote_path, result } => {
                    for watch in &mut self.term.sftp.external_watches {
                        if watch.remote_path == remote_path {
                            watch.uploading = false;
                            if let Ok(stat) = result {
                                watch.orig = stat;
                            }
                        }
                    }
                    self.term.sftp.notice = match result {
                        Ok(_) => "外部编辑的修改已上传到远程".to_string(),
                        Err(e) => format!("上传失败：{e}"),
                    };
                    self.sftp_spawn_list();
                }
                SftpBgResult::ExternalRemoteChanged { remote_path, temp_path } => {
                    for watch in &mut self.term.sftp.external_watches {
                        if watch.remote_path == remote_path {
                            watch.uploading = false;
                        }
                    }
                    self.term.sftp.external_confirm = Some((remote_path, temp_path));
                    self.term.sftp.notice =
                        "远程文件在打开后被改过，上传会覆盖那边的修改。".to_string();
                }
                SftpBgResult::ImageReady(result) => {
                    self.term.sftp.notice = match result {
                        Ok(path) => {
                            let _ = remote_edit::open_external("", &path);
                            "图片已用系统查看器打开".to_string()
                        }
                        Err(e) => e,
                    };
                }
                SftpBgResult::CopyToDone(result) => {
                    self.term.sftp.copy_busy = false;
                    self.term.sftp.notice = match result {
                        Ok(msg) => msg,
                        Err(e) => format!("复制失败：{e}"),
                    };
                }
                SftpBgResult::FilesListed { dir, result } => {
                    self.term.files.loading = false;
                    // 目录已切走的过期结果丢弃。
                    if dir == self.term.files.remote_dir {
                        match result {
                            Ok(entries) => {
                                let all: Vec<PanelEntry> = entries
                                    .into_iter()
                                    .map(|e| PanelEntry {
                                        name: e.name,
                                        is_dir: e.is_dir,
                                        size: e.size,
                                    })
                                    .collect();
                                self.files_apply_entries(all);
                                self.term.files.error = None;
                            }
                            Err(e) => {
                                self.term.files.entries.clear();
                                self.term.files.error = Some(e);
                            }
                        }
                    }
                }
                SftpBgResult::FilesOpDone(result) => {
                    self.term.files.notice = match result {
                        Ok(msg) => msg,
                        Err(e) => e,
                    };
                    self.files_refresh();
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
                            self.files_refresh();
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
                    "size": v.size, "text": v.text, "file_name": v.file_name, "date": v.date,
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
                    text(if self.tg.proxy_url.is_empty() {
                        "直连（在设置 · 下载 · 通用里填统一代理，socks5 时 TG 共用）".to_string()
                    } else {
                        format!("{}（设置 · 下载 · 通用）", self.tg.proxy_url)
                    })
                    .size(11.5)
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
                "在设置 · 下载 · 通用填统一代理",
                text(if self.tg.proxy_url.is_empty() {
                    "直连".to_string()
                } else {
                    self.tg.proxy_url.clone()
                })
                .size(12)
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

    /// 排序表头按钮：当前键带细线 chevron（降序向下/升序向上，
    /// 0.10.7 与设置分组统一，不再用 ▼/▲ 小三角字形），点当前键
    /// 反向，点别的键切过去（默认方向照 egui 版）。
    fn tg_sort_button(&self, label: &str, key: TgVideoSort, width: f32, right: bool) -> Element<'_, Message> {
        let mut content = row![text(label.to_string()).size(12)]
            .spacing(2)
            .align_y(iced::alignment::Vertical::Center);
        if self.tg.video_sort == key {
            content = content.push(icon_colored(
                if self.tg.video_sort_desc {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronUp
                },
                12.0,
                Some(if self.is_dark() {
                    iced::Color::from_rgb8(0x94, 0xa3, 0xb8)
                } else {
                    iced::Color::from_rgb8(0x64, 0x74, 0x8b)
                }),
            ));
        }
        // padding 归零：iced button 默认内边距会把表头文字顶偏、
        // 撑高表头行，与数据行列线对不齐（1.0.58 表格样式修复）。
        button(container(content).width(Fill).align_x(if right {
            iced::alignment::Horizontal::Right
        } else {
            iced::alignment::Horizontal::Left
        }))
            .style(button::text)
            .padding(0)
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
        // 表头与数据行同口径：单元格定宽（列宽+16 内边距）、同
        // 纵向内边距、标题列留复选框位（26px），列线上下贯通对齐；
        // 日期左对齐、大小/id 右对齐，表头与数据同向。
        let pad_y = density_metrics(self.density()).item_pad_y - 1.0;
        container(
            row![
                container(
                    row![
                        space::horizontal().width(Length::Fixed(26.0)),
                        text("标题 / 说明").size(12).width(Fill),
                    ]
                    .align_y(iced::alignment::Vertical::Center),
                )
                .style(tg_grid_cell_style)
                .padding([pad_y, 8.0])
                .width(Fill)
                .clip(true),
                container(self.tg_sort_button("日期", TgVideoSort::Date, Self::TG_DATE_W, false))
                    .style(tg_grid_cell_style)
                    .width(Length::Fixed(Self::TG_DATE_W + 16.0))
                    .clip(true)
                    .padding([pad_y, 8.0]),
                container(self.tg_sort_button("大小", TgVideoSort::Size, Self::TG_SIZE_W, true))
                    .style(tg_grid_cell_style)
                    .width(Length::Fixed(Self::TG_SIZE_W + 16.0))
                    .clip(true)
                    .padding([pad_y, 8.0]),
                container(self.tg_sort_button("消息 id", TgVideoSort::Id, Self::TG_ID_W, true))
                    .style(tg_grid_cell_style)
                    .width(Length::Fixed(Self::TG_ID_W + 16.0))
                    .clip(true)
                    .padding([pad_y, 8.0]),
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
                        .align_x(iced::alignment::Horizontal::Right)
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
                        .align_x(iced::alignment::Horizontal::Right)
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
        // 标题显示实际保存文件名（0.10.8）：out_path 的文件名优先，
        // 其次原始名，最后才是消息文案——桌面上找得到同名文件。
        let saved_name = std::path::Path::new(&q.out_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let title = if !saved_name.is_empty() {
            saved_name
        } else if !q.file_name.is_empty() {
            q.file_name.clone()
        } else if q.text.is_empty() {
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
        if !q.error.is_empty() && q.status == "已完成" {
            meta = meta.push(text(q.error.clone()).size(12));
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
            button(container(icon(Icon::SidebarCollapse, 16.0)).height(Fill).align_y(iced::alignment::Vertical::Center))
                .on_press(Message::ToggleSidebar)
                .height(Length::Fixed(TITLE_BAR_ITEM_H))
                .padding([0, 8])
                // 0.15.5：与右端文件夹键同口径，静止纯图标、悬浮才胶囊
                .style(nav_style(false)),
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
                button(container(icon(Icon::Terminal, 14.0)).height(Fill).align_y(iced::alignment::Vertical::Center))
                    .on_press(Message::TermNewLocal)
                    .height(Length::Fixed(TITLE_BAR_ITEM_H))
                    .padding([0, 10])
                    .style(top_add_style()),
                text(format!("新建本地终端 {}T", cmd_key_label())).size(12),
                tooltip::Position::Bottom,
            )
            .style(tooltip_style);
            bar = bar.push(add);
            bar = bar.push(self.term_session_tabs());
            // 右端：文件传输面板开关 + 断开（活动会话是 SSH 时）。
            // 开关纯图标（0.9.4 tooltip 规矩），展开态图标走强调色、
            // 按钮底色高亮，一眼看出面板开着。
            // 1.0.22：SFTP 键移到顶栏最右端（见下方，与右列对齐）。
            let mut right = row![]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center);
            let active_is_ssh = self
                .term
                .sessions
                .active_id
                .and_then(|id| self.term.sessions.get(id))
                .is_some_and(|s| s.kind == TermSessionKind::Ssh);
            if active_is_ssh {
                // 0.16.4 连接失败的会话给「重试」（按原参数重连）。
                let active_failed = self
                    .term
                    .sessions
                    .active_id
                    .and_then(|id| self.term.sessions.get(id))
                    .is_some_and(|s| matches!(s.status, SessionStatus::Error(_)));
                if active_failed {
                    right = right.push(
                        button(container(text("重试")).height(Fill).align_y(iced::alignment::Vertical::Center))
                        .on_press(Message::TermSshRetry)
                        .height(Length::Fixed(TITLE_BAR_ITEM_H))
                        .padding([0, 10])
                        .style(button::primary),
                    );
                }
                right = right.push(
                    button(container(text("断开")).height(Fill).align_y(iced::alignment::Vertical::Center))
                    .on_press(Message::TermSshDisconnect)
                    .height(Length::Fixed(TITLE_BAR_ITEM_H))
                    .padding([0, 10])
                    .style(button::secondary),
                );
            }
            bar = bar.push(right);
        }
        bar = bar.push(drag_spacer);
        if self.page == Page::Terminal {
            // 1.0.22：SFTP 键与隐藏键同行（顶栏行高）、右端与下方
            // 右边缘图标列同 x 垂直并列；换双向传输图标（原文件夹）。
            let panel_open = self.term.sftp_panel_open;
            bar = bar.push(
                tooltip(
                    button(container(if panel_open {
                        icon_accent(Icon::Transfer, 15.0)
                    } else {
                        icon(Icon::Transfer, 15.0)
                    }).height(Fill).align_y(iced::alignment::Vertical::Center))
                    .height(Length::Fixed(TITLE_BAR_ITEM_H))
                    .padding([0, 6])
                    .style(nav_style(panel_open))
                    .on_press(Message::TermSftpToggle),
                    text(format!("SFTP 文件传输 {}5", cmd_key_label())).size(12),
                    tooltip::Position::Bottom,
                )
                .style(tooltip_style),
            );
        }
        container(bar)
            .padding(iced::Padding {
                right: 6.0,
                ..iced::Padding::ZERO
            })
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
        if self.term.sftp.editor.is_some()
            && self.store.auth.sftp_editor_display != "floating"
        {
            return self.sftp_editor_view();
        }
        let pane = |id: u64| -> Option<Element<'_, Message>> {
            self.term
                .sessions
                .get(id)
                .map(|session| self.term_canvas_wrapped(&session.term, id))
        };
        let canvas: Element<'_, Message> = match self.term.sessions.active_id.and_then(pane) {
            Some(el) => el,
            None => container(
                text("没有会话，点顶栏 >_ 新建一个本地终端，或从左侧选一台已保存的主机连上。")
                    .size(14),
            )
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into(),
        };
        // 右键菜单 + 确认弹窗叠在画布上。菜单层结构（0.13.1 修
        // 「退不出来」）：全画布透明 mouse_area 背景垫在菜单下，
        // 左键点菜单外任意处关闭；右键不设 on_right_press，事件
        // 落到画布重新定位菜单；Esc/滚动/切页在各自处理处关闭。
        let canvas: Element<'_, Message> = {
            let mut layers = stack![container(canvas).width(Fill).height(Fill)];
            if let Some((menu_x, menu_y)) = self.term.context_menu {
                layers = layers.push(
                    mouse_area(container(text("")).width(Fill).height(Fill))
                        .on_press(Message::TermContextClose),
                );
                let cmd = cmd_key_label();
                let item = |label: String, shortcut: String, action: &'static str| {
                    button(
                        row![
                            text(label).size(12.5),
                            space::horizontal(),
                            text(shortcut).size(11),
                        ]
                        .align_y(iced::alignment::Vertical::Center),
                    )
                    .padding([4, 12])
                    .width(Length::Fixed(216.0))
                    .style(menu_item_style)
                    .on_press(Message::TermContextAction(action))
                };
                let sep = || {
                    container(
                        container(text("").size(2))
                            .width(Fill)
                            .height(Length::Fixed(1.0))
                            .style(|theme: &Theme| container::Style {
                                background: Some(iced::Background::Color(
                                    theme.extended_palette().background.strong.color,
                                )),
                                ..Default::default()
                            }),
                    )
                    .width(Length::Fixed(216.0))
                    .padding([2, 8])
                };
                // 1.0.10：传输文件/录制/撰写窗格移出右键菜单
                // （传输走右边缘文件面板，撰写/录制改右边缘图标键）。
                let menu = column![
                    item("复制".into(), format!("{cmd}C"), "copy"),
                    item("粘贴".into(), format!("{cmd}V"), "paste"),
                    item("全选".into(), format!("{cmd}A"), "select_all"),
                    sep(),
                    item("查找…".into(), format!("{cmd}F"), "find"),
                    item("清屏".into(), format!("⇧{cmd}K"), "clear"),
                    item("恢复终端（方向键异常）".into(), "".into(), "reset_term"),
                ]
                .spacing(2);
                layers = layers.push(
                    container(
                        container(menu).padding(4).style(|theme: &Theme| {
                            container::Style {
                                background: Some(iced::Background::Color(
                                    theme.extended_palette().background.weak.color,
                                )),
                                border: iced::Border {
                                    color: theme
                                        .extended_palette()
                                        .background
                                        .strong
                                        .color,
                                    width: 1.0,
                                    radius: 8.0.into(),
                                },
                                ..Default::default()
                            }
                        }),
                    )
                    .width(Fill)
                    .height(Fill)
                    .align_x(iced::alignment::Horizontal::Left)
                    .align_y(iced::alignment::Vertical::Top)
                    .padding(iced::Padding {
                        top: menu_y.max(0.0),
                        left: menu_x.max(0.0),
                        ..iced::Padding::ZERO
                    }),
                );
            }
            if let Some(confirm) = &self.term.confirm {
                let (title, body) = match confirm {
                    TermConfirm::MultilinePaste(text) => (
                        "多行粘贴确认",
                        format!(
                            "要粘贴 {} 行内容到终端吗？\n{}",
                            text.lines().count(),
                            text.lines().take(6).collect::<Vec<_>>().join("\n")
                        ),
                    ),
                    TermConfirm::Dangerous(line, reason) => (
                        "高危命令确认",
                        format!("{reason}\n命令：{line}\n确定执行吗？"),
                    ),
                    TermConfirm::Compose(text, reason) => (
                        "发送确认",
                        format!(
                            "{reason}\n{}\n确定发送吗？",
                            text.lines().take(6).collect::<Vec<_>>().join("\n")
                        ),
                    ),
                };
                layers = layers.push(
                    container(
                        container(
                            column![
                                text(title).size(15),
                                text(body).size(13),
                                row![
                                    button(text("取消").size(13))
                                        .style(ghost_style)
                                        .on_press(Message::TermConfirmNo),
                                    button(text("确定").size(13))
                                        .style(button::primary)
                                        .on_press(Message::TermConfirmYes),
                                ]
                                .spacing(10),
                            ]
                            .spacing(12),
                        )
                        .padding(18)
                        .width(Length::Fixed(460.0))
                        .style(|theme: &Theme| container::Style {
                            background: Some(iced::Background::Color(
                                theme.extended_palette().background.weak.color,
                            )),
                            border: iced::Border {
                                color: theme.extended_palette().background.strong.color,
                                width: 1.0,
                                radius: 10.0.into(),
                            },
                            ..Default::default()
                        }),
                    )
                    .width(Fill)
                    .height(Fill)
                    .center_x(Fill)
                    .center_y(Fill),
                );
            }
            layers.width(Fill).height(Fill).into()
        };
        let mut main_col = column![].spacing(0).height(Fill).width(Fill);
        if self.term.find.is_some() {
            main_col = main_col.push(self.term_find_bar());
        }
        // 右边缘文件夹开关（学 ShellRS）：浮在画布右上角，
        // 本地终端也能打开文件面板。
        let canvas = stack![
            container(canvas).width(Fill).height(Fill),
            container(
                column![
                    tooltip(
                        button(icon(Icon::FileTransfer, 15.0))
                            .padding(5)
                            .style(nav_style(self.store.auth.files_panel_open))
                            .on_press(Message::FilesToggle),
                        text("文件面板").size(12),
                        tooltip::Position::Left,
                    )
                    .style(tooltip_style),
                    tooltip(
                        button(icon(Icon::History, 15.0))
                            .padding(5)
                            .style(nav_style(self.term.cmd_hist_open))
                            .on_press(Message::CmdHistToggle),
                        text("历史命令").size(12),
                        tooltip::Position::Left,
                    )
                    .style(tooltip_style),
                    // 1.0.10：撰写窗格/录制从右键菜单移到右边缘，
                    // 历史正下方撰写、再下录制（用户标注顺序）。
                    tooltip(
                        button(icon(Icon::Compose, 15.0))
                            .padding(5)
                            .style(nav_style(self.term.compose.open))
                            .on_press(Message::ComposeToggle),
                        text(format!("撰写窗格 ⇧{}E", cmd_key_label())).size(12),
                        tooltip::Position::Left,
                    )
                    .style(tooltip_style),
                    tooltip(
                        button(if self
                            .term
                            .sessions
                            .active_id
                            .is_some_and(|id| self.term.recordings.contains_key(&id))
                        {
                            icon_colored(
                                Icon::Record,
                                15.0,
                                Some(iced::Color::from_rgb8(0xE5, 0x48, 0x4D)),
                            )
                        } else {
                            icon(Icon::Record, 15.0)
                        })
                        .padding(5)
                        .style(nav_style(
                            self.term
                                .sessions
                                .active_id
                                .is_some_and(|id| self.term.recordings.contains_key(&id)),
                        ))
                        .on_press(Message::TermRecordToggle),
                        text(
                            if self
                                .term
                                .sessions
                                .active_id
                                .is_some_and(|id| self.term.recordings.contains_key(&id))
                            {
                                "停止录制 ●"
                            } else {
                                "录制当前终端"
                            },
                        )
                        .size(12),
                        tooltip::Position::Left,
                    )
                    .style(tooltip_style),
                ]
                .spacing(4),
            )
            .width(Fill)
            .align_x(iced::alignment::Horizontal::Right)
            .padding(iced::Padding {
                top: 6.0,
                right: 6.0,
                ..iced::Padding::ZERO
            }),
        ]
        .width(Fill)
        .height(Fill);
        main_col = main_col.push(container(canvas).width(Fill).height(Fill));
        if self.term.compose.open {
            main_col = main_col.push(self.compose_pane_view());
        }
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
        if self.store.auth.files_panel_open {
            main_row = main_row.push(self.files_panel_handle());
            main_row = main_row.push(
                container(self.files_panel_view())
                    .width(Length::Fixed(
                        self.store.auth.files_panel_width.clamp(220.0, 520.0),
                    ))
                    .height(Fill),
            );
        } else if self.term.cmd_hist_open {
            main_row = main_row.push(self.files_panel_handle());
            main_row = main_row.push(
                container(self.cmd_hist_panel_view())
                    .width(Length::Fixed(
                        self.store.auth.files_panel_width.clamp(220.0, 520.0),
                    ))
                    .height(Fill),
            );
        }
        // 0.14.3：状态提示（本地终端运行中/录制已停止…）搬进底部
        // 状态栏、跟在嗅探服务状态后面；页内不再单独占一行，主机
        // 边栏与终端/撰写区占满腾出来的高度。
        container(main_row)
        .width(Fill)
        .height(Fill)
        .into()
    }


    /// 查找条（0.14.0）：输入即找、回车/↓ 下一处、↑ 上一处、
    /// Esc 关闭。命中数与当前位置显示在右侧。
    fn term_find_bar(&self) -> Element<'_, Message> {
        let find = self.term.find.as_ref().expect("find bar only when open");
        let count = if find.query.is_empty() {
            String::new()
        } else if find.matches.is_empty() {
            "无命中".to_string()
        } else {
            format!(
                "{}/{}",
                find.current.map(|i| i + 1).unwrap_or(0),
                find.matches.len()
            )
        };
        container(
            row![
                icon(Icon::Search, 14.0),
                text_input("在回滚中查找…", &find.query)
                    .id(iced::widget::Id::new("term-find-input"))
                    .on_input(Message::TermFindInput)
                    .on_submit(Message::TermFindStep(true))
                    .size(INPUT_TEXT_SIZE)
                    .padding(INPUT_PADDING)
                    .width(Length::Fixed(420.0)),
                text(count).size(12),
                button(text("↑").size(12))
                    .style(ghost_style)
                    .on_press(Message::TermFindStep(false)),
                button(text("↓").size(12))
                    .style(ghost_style)
                    .on_press(Message::TermFindStep(true)),
                space::horizontal(),
                button(icon(Icon::Close, 13.0))
                    .style(ghost_style)
                    .on_press(Message::TermFindClose),
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center),
        )
        .height(Length::Fixed(FIND_BAR_H))
        .width(Fill)
        .padding([2, 6])
        .into()
    }

    /// 撰写窗格（0.14.0，学 ShellRS）：标题带会话名，片段/
    /// Ctrl+C/发送/关闭在右上；回车发送、⇧Enter 换行、
    /// ↑↓ 翻历史（订阅层判定，见 ComposeEnterKey）。
    /// 撰写窗格当前高度（片段区展开时更高）。
    fn compose_pane_h(&self) -> f32 {
        if self.term.compose.snippets_open {
            COMPOSE_PANE_H + COMPOSE_SNIPPETS_H
        } else {
            COMPOSE_PANE_H
        }
    }

    fn compose_pane_view(&self) -> Element<'_, Message> {
        let compose = &self.term.compose;
        let session_name = self
            .term
            .sessions
            .active_id
            .and_then(|id| self.term.sessions.get(id))
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let header = row![
            text(format!("撰写窗格 · {session_name}")).size(12.5),
            text(&compose.status).size(11.5),
            space::horizontal(),
            button(text("片段").size(12))
                .style(ghost_style)
                .on_press(Message::ComposeSnippetsToggle),
            button(text("^C").size(12))
                .style(ghost_style)
                .on_press(Message::ComposeCtrlC),
            button(text("发送").size(12))
                .style(button::primary)
                .on_press(Message::ComposeSend),
            button(icon(Icon::Close, 13.0))
                .style(ghost_style)
                .on_press(Message::ComposeToggle),
        ]
        .spacing(6)
        .align_y(iced::alignment::Vertical::Center);
        let editor = text_editor(&compose.content)
            .id(iced::widget::Id::new("compose-input"))
            .placeholder("输入命令，回车执行，⇧Enter 换行，↑ ↓ 翻看历史")
            .on_action(Message::ComposeEdit)
            .height(Length::Fixed(64.0));
        let mut col = column![header, editor].spacing(4);
        if compose.snippets_open {
            let mut list = column![].spacing(2);
            for (i, snippet) in compose.snippets.iter().enumerate() {
                list = list.push(
                    row![
                        button(text(&snippet.name).size(12))
                            .style(ghost_style)
                            .on_press(Message::ComposeSnippetInsert(i)),
                        text(snippet.text.lines().next().unwrap_or("")).size(11.5),
                        space::horizontal(),
                        button(icon(Icon::Trash, 12.0))
                            .style(ghost_style)
                            .on_press(Message::ComposeSnippetDelete(i)),
                    ]
                    .spacing(6)
                    .align_y(iced::alignment::Vertical::Center),
                );
            }
            if compose.snippets.is_empty() {
                list = list.push(text("还没有片段：写好内容点「存为片段」").size(11.5));
            }
            col = col.push(
                row![
                    text_input("片段名（可空）", &compose.snippet_name)
                        .on_input(Message::ComposeSnippetName)
                        .size(INPUT_TEXT_SIZE)
                        .padding(INPUT_PADDING)
                        .width(Length::Fixed(160.0)),
                    button(text("存为片段").size(12))
                        .style(ghost_style)
                        .on_press(Message::ComposeSnippetSave),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
            );
            col = col.push(scrollable(list).height(Length::Fixed(28.0)));
        }
        container(col)
            .height(Length::Fixed(self.compose_pane_h()))
            .width(Fill)
            .padding([6, 8])
            .style(container::rounded_box)
            .into()
    }

    /// 文件面板左边缘拖动手柄（6px）。
    fn files_panel_handle(&self) -> Element<'_, Message> {
        let dragging = self.term.files.dragging;
        mouse_area(
            container(text(""))
                .width(Length::Fixed(6.0))
                .height(Fill)
                .style(move |theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(if dragging {
                        theme.palette().primary
                    } else {
                        theme.extended_palette().background.strong.color
                    })),
                    ..Default::default()
                }),
        )
        .on_press(Message::FilesDragStart)
        .into()
    }

    /// 历史命令面板（0.16.0，学 ShellRS/Navop）：搜索 + 新→旧
    /// 列表；单击插入当前终端（不执行），▶/双击执行，复制/删除，
    /// 清空需确认。与文件面板同槽互斥、同宽可拖。
    fn cmd_hist_panel_view(&self) -> Element<'_, Message> {
        let header = row![
            text("历史命令").size(13),
            space::horizontal(),
            if self.term.cmd_hist_clear_confirm {
                button(text("确认清空").size(11.5))
                    .style(button::danger)
                    .on_press(Message::CmdHistClearConfirm)
            } else {
                button(text("清空").size(11.5))
                    .style(ghost_style)
                    .on_press(Message::CmdHistClear)
            },
            button(icon(Icon::Close, 13.0))
                .style(ghost_style)
                .on_press(Message::CmdHistToggle),
        ]
        .spacing(4)
        .align_y(iced::alignment::Vertical::Center);
        let search = text_input("搜索历史命令…", &self.term.cmd_hist_query)
            .on_input(Message::CmdHistQuery)
            .size(INPUT_TEXT_SIZE)
            .padding(INPUT_PADDING)
            .width(Fill);
        let indices = term_panel::cmd_history_filter(&self.term.cmd_hist, &self.term.cmd_hist_query);
        let mut list = column![].spacing(1);
        if indices.is_empty() {
            list = list.push(
                text(if self.term.cmd_hist.is_empty() {
                    "还没有历史命令：在终端里执行过的命令会出现在这里。"
                } else {
                    "没有匹配的命令。"
                })
                .size(12),
            );
        }
        for i in indices.into_iter().take(200) {
            let e = &self.term.cmd_hist[i];
            let meta = if e.ts > 0 {
                let t = chrono::DateTime::from_timestamp(e.ts, 0)
                    .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                if e.session.is_empty() { t } else { format!("{t} · {}", e.session) }
            } else {
                e.session.clone()
            };
            let row_el = row![
                button(
                    column![
                        text(e.cmd.clone()).size(12.5),
                        text(meta).size(10.5),
                    ]
                    .spacing(1),
                )
                .style(menu_item_style)
                .on_press(Message::CmdHistInsert(i))
                .width(Fill),
                button(icon(Icon::Play, 12.0))
                    .style(ghost_style)
                    .on_press(Message::CmdHistRun(i)),
                button(text("复制").size(11))
                    .style(ghost_style)
                    .on_press(Message::CmdHistCopy(i)),
                button(icon(Icon::Trash, 12.0))
                    .style(ghost_style)
                    .on_press(Message::CmdHistDelete(i)),
            ]
            .spacing(2)
            .align_y(iced::alignment::Vertical::Center);
            list = list.push(mouse_area(row_el).on_double_click(Message::CmdHistRun(i)));
        }
        container(
            column![header, search, scrollable(list).height(Fill)]
                .spacing(6)
                .height(Fill),
        )
        .padding(8)
        .height(Fill)
        .into()
    }

    /// 右侧文件面板（0.14.0，学 ShellRS）：工具栏（新建文件/
    /// 新建文件夹/主目录/刷新/后退/前进/显示隐藏）+ 路径 +
    /// 名称/大小可排序列表（.. 上级、目录在前、双击打开、
    /// 右键小菜单）+ 页脚项目数/隐藏数/目录跟随。
    fn files_panel_view(&self) -> Element<'_, Message> {
        let files = &self.term.files;
        let remote = self.files_is_remote();
        let tool = |label: &'static str, msg: Message| {
            button(text(label).size(11.5)).style(ghost_style).on_press(msg)
        };
        let toolbar = row![
            tool("新建文件", Message::FilesNewKind(Some(false))),
            tool("新建文件夹", Message::FilesNewKind(Some(true))),
            tool("主目录", Message::FilesHome),
            tool("刷新", Message::FilesRefresh),
            tool("←", Message::FilesBack),
            tool("→", Message::FilesForward),
            tool(
                if self.store.auth.sftp_show_hidden { "隐藏文件✓" } else { "隐藏文件" },
                Message::FilesShowHidden(!self.store.auth.sftp_show_hidden),
            ),
            space::horizontal(),
            button(icon(Icon::Close, 13.0))
                .style(ghost_style)
                .on_press(Message::FilesToggle),
        ]
        .spacing(2)
        .align_y(iced::alignment::Vertical::Center);
        let path_text = if remote {
            if files.remote_dir.is_empty() {
                "（SFTP 未连接）".to_string()
            } else {
                files.remote_dir.clone()
            }
        } else {
            files.local_dir.display().to_string()
        };
        let sort_label = |key: PanelSort, label: &'static str| {
            if files.sort == key {
                format!("{label} {}", if files.descending { "↓" } else { "↑" })
            } else {
                label.to_string()
            }
        };
        let header = row![
            button(text(sort_label(PanelSort::Name, "名称")).size(12))
                .style(ghost_style)
                .on_press(Message::FilesSort(PanelSort::Name))
                .width(Fill),
            button(text(sort_label(PanelSort::Size, "大小")).size(12))
                .style(ghost_style)
                .on_press(Message::FilesSort(PanelSort::Size)),
        ]
        .spacing(4);
        let mut list = column![].spacing(1);
        // .. 上级
        list = list.push(
            mouse_area(
                button(text("..").size(12.5))
                    .style(ghost_style)
                    .on_press(Message::FilesUp)
                    .width(Fill),
            )
            .on_double_click(Message::FilesUp),
        );
        if files.loading {
            list = list.push(text("正在列出目录…").size(12));
        }
        if let Some(err) = &files.error {
            list = list.push(text(err.clone()).size(12));
        }
        for (i, entry) in files.entries.iter().enumerate() {
            let label = if entry.is_dir {
                format!("{}/", entry.name)
            } else {
                entry.name.clone()
            };
            let size = if entry.is_dir {
                String::new()
            } else {
                human_size(entry.size)
            };
            let btn = button(
                row![
                    text(label).size(12.5),
                    space::horizontal(),
                    text(size).size(11.5),
                ]
                .align_y(iced::alignment::Vertical::Center),
            )
            .on_press(Message::FilesSelect(i))
            .width(Fill);
            let btn = if files.selected == Some(i) {
                btn.style(button::primary)
            } else {
                btn.style(ghost_style)
            };
            list = list.push(
                mouse_area(btn)
                    .on_double_click(Message::FilesOpen(i))
                    .on_right_press(Message::FilesCtx(i)),
            );
        }
        let mut col = column![
            row![
                text("文件").size(13.5),
                text(if remote { "远程" } else { "本地" }).size(11.5),
            ]
            .spacing(6),
            toolbar,
            text(path_text).size(11.5),
        ]
        .spacing(4);
        if let Some(is_dir) = files.new_kind {
            col = col.push(
                row![
                    text_input(
                        if is_dir { "文件夹名" } else { "文件名" },
                        &files.new_name,
                    )
                    .on_input(Message::FilesNewName)
                    .on_submit(Message::FilesNewSubmit)
                    .size(INPUT_TEXT_SIZE)
                    .padding(INPUT_PADDING)
                    .width(Fill),
                    button(text("新建").size(12))
                        .style(button::primary)
                        .on_press(Message::FilesNewSubmit),
                    button(text("取消").size(12))
                        .style(ghost_style)
                        .on_press(Message::FilesNewKind(None)),
                ]
                .spacing(4),
            );
        }
        if files.rename_of.is_some() {
            col = col.push(
                row![
                    text_input("新名字", &files.rename_text)
                        .on_input(Message::FilesRenameText)
                        .on_submit(Message::FilesRenameSubmit)
                        .size(INPUT_TEXT_SIZE)
                        .padding(INPUT_PADDING)
                        .width(Fill),
                    button(text("改名").size(12))
                        .style(button::primary)
                        .on_press(Message::FilesRenameSubmit),
                    button(text("取消").size(12))
                        .style(ghost_style)
                        .on_press(Message::FilesRenameCancel),
                ]
                .spacing(4),
            );
        }
        if let Some((name, is_dir)) = &files.delete_of {
            col = col.push(
                row![
                    text(format!(
                        "删除{}{}？",
                        name,
                        if *is_dir { "（整个文件夹）" } else { "" }
                    ))
                    .size(12),
                    button(text("删除").size(12))
                        .style(button::danger)
                        .on_press(Message::FilesDeleteConfirm),
                    button(text("取消").size(12))
                        .style(ghost_style)
                        .on_press(Message::FilesDeleteCancel),
                ]
                .spacing(4)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        col = col.push(header);
        col = col.push(scrollable(list).height(Fill));
        if !files.notice.is_empty() {
            col = col.push(text(&files.notice).size(11.5));
        }
        col = col.push(
            row![
                text(format!(
                    "{} 个项目{}",
                    files.total_count,
                    if files.hidden_count > 0 {
                        format!(" · 隐藏 {} 项", files.hidden_count)
                    } else {
                        String::new()
                    }
                ))
                .size(11.5),
                space::horizontal(),
                text("目录跟随").size(11.5),
                toggler(self.store.auth.files_follow_cwd)
                    .on_toggle(Message::FilesFollow)
                    .size(16),
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center),
        );
        container(col.height(Fill))
            .padding(8)
            .style(container::rounded_box)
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
            let mut label_row = row![
                icon(Icon::Terminal, 12.0),
                text(session.name.clone()).size(12),
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center);
            if !status.is_empty() {
                label_row = label_row.push(text(status).size(11));
            }
            let label = button(container(label_row).height(Fill).align_y(iced::alignment::Vertical::Center))
            .on_press(Message::TermSessionSwitch(session.id))
            .height(Length::Fixed(TITLE_BAR_ITEM_H))
            .padding(iced::Padding { top: 0.0, right: 4.0, bottom: 0.0, left: 8.0 })
            .style(session_tab_button_style(active));
            let close = button(container(icon(Icon::Close, 12.0)).height(Fill).align_y(iced::alignment::Vertical::Center))
                .on_press(Message::TermSessionClose(session.id))
                .height(Length::Fixed(TITLE_BAR_ITEM_H))
                .padding(iced::Padding { top: 0.0, right: 6.0, bottom: 0.0, left: 2.0 })
                .style(session_tab_button_style(active));
            tabs = tabs.push(
                // 标签带文字不弹提示；× 关闭谁都懂，也不弹
                // （0.10.7，用户标注）。
                container(
                    row![label, close]
                        .spacing(0)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .style(session_tab_style(active))
                .height(Length::Fixed(TITLE_BAR_ITEM_H))
                .align_y(iced::alignment::Vertical::Center)
                .padding([0, 4]),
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
            // 运行中是默认态，标签上不写（0.10.7，用户标注）；
            // SSH 已连接同理。只留非默认态：正在连接…/已退出/错误。
            SessionStatus::Running => match self.term.ssh_extras.get(&session.id) {
                Some(extra) if extra.status != "已连接" => extra.status.clone(),
                _ => String::new(),
            },
            SessionStatus::Exited(code) => match code {
                Some(c) => format!("已退出（{c}）"),
                None => "已退出".to_string(),
            },
            SessionStatus::Error(_) => "连接失败".to_string(),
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
    /// 新建主机弹窗凭据下拉的标签：手动填写 + 已解锁时的凭据
    ///（名称 · id，尾部 id 供选择回调解析）；锁定时只给手动填写
    /// 与已选凭据的占位（连接时会先引导解锁）。
    fn cred_choice_labels(&self) -> Vec<String> {
        let mut labels = vec!["手动填写".to_string()];
        if let Some(vault) = &self.keychain.vault {
            for c in vault.credentials() {
                let name = if c.name.trim().is_empty() {
                    "未命名凭据"
                } else {
                    c.name.trim()
                };
                labels.push(format!("{name} · {}", c.id));
            }
        } else if !self.term.ssh_form.credential_id.is_empty() {
            labels.push(format!(
                "钥匙串凭据（已锁定） · {}",
                self.term.ssh_form.credential_id
            ));
        }
        labels
    }

    fn cred_choice_selected_label(&self) -> String {
        let id = &self.term.ssh_form.credential_id;
        if id.is_empty() {
            return "手动填写".to_string();
        }
        self.cred_choice_labels()
            .into_iter()
            .find(|l| l.rsplit_once('·').is_some_and(|(_, t)| t.trim() == id))
            .unwrap_or_else(|| format!("钥匙串凭据 · {id}"))
    }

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
                text("凭据：").size(14).width(Length::Fixed(80.0)),
                pick_list(
                    self.cred_choice_labels(),
                    Some(self.cred_choice_selected_label()),
                    move |label: String| {
                        // 标签格式「名称（id 前 6 位）」或「手动填写」；
                        // 按标签反查 id 在 update 里做不到（无 self），
                        // 这里把 id 编进标签尾部解析。
                        let id = label
                            .rsplit_once('·')
                            .map(|(_, tail)| tail.trim().to_string())
                            .filter(|t| t != "手动填写")
                            .unwrap_or_default();
                        Message::TermSshCredential(id)
                    },
                )
                .width(Fill)
                .padding(INPUT_PADDING),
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
        if f.credential_id.is_empty() {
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
        } else {
            form = form.push(
                text("将使用钥匙串凭据的用户名与密码/私钥连接，用户名留空则用凭据里的。")
                    .size(12),
            );
        }
        // 连接按钮只看主机/用户名填没填：正在连别的也不拦着再连一台
        //（connecting_sessions 每路各记各的，0.4.0 多 SSH）。
        let can_connect = !f.host.trim().is_empty()
            && (!f.user.trim().is_empty() || !f.credential_id.is_empty());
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
            text("密码和密钥口令只留在内存里，不会写进 hosts.json；凭据只记 id，秘密在钥匙串里加密保存。").size(12),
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
    fn term_canvas_wrapped<'a>(
        &'a self,
        term: &'a TermState,
        session_id: u64,
    ) -> Element<'a, Message> {
        let since_input = self.term.last_input.elapsed().as_millis();
        let blink_on = if self.store.auth.term_cursor_blink {
            since_input < 530 || (since_input / 530) % 2 == 0
        } else {
            true
        };
        let is_active = self.term.sessions.active_id == Some(session_id);
        let opts = TermCanvasOpts {
            wheel_arrows: self.store.auth.term_wheel_arrows,
            auto_copy: self.store.auth.term_auto_copy,
            suggestion: if is_active { self.term_suggestion() } else { None },
            suggestion_opacity: self.store.auth.term_suggestion_opacity,
            line_height: crate::term_logic::clamp_line_height(
                self.store.auth.term_line_height,
            ),
        };
        let canvas = term_canvas(
            term,
            self.term.focused && is_active,
            self.term_accept_input(),
            self.term_font_size(),
            &self.store.auth.term_font_family,
            blink_on,
            opts,
        )
        .map(move |ev| Message::TermCanvasPane(session_id, ev));
        // 行号/时间戳单槽（0.16.12 重做）：底色跟终端主题走
        // （不是纯黑板），右侧 1px 淡分隔线；行号右对齐弱化、
        // 时间戳更小一号弱化，固定宽禁止换行防重叠；只有有
        // 内容的行才标号（gutter_parts 已过滤空行）。
        if self.store.auth.term_line_numbers || self.store.auth.term_timestamps {
            let parts = term.gutter_parts();
            let (_, cell_h) = crate::term::state::cell_size_with(
                self.term_font_size(),
                crate::term_logic::clamp_line_height(self.store.auth.term_line_height),
            );
            let palette = term.palette();
            let gutter_bg = iced::Color::from_rgb8(
                palette.bg[0],
                palette.bg[1],
                palette.bg[2],
            );
            let muted = iced::Color::from_rgba8(
                palette.fg[0],
                palette.fg[1],
                palette.fg[2],
                0.45,
            );
            let divider_color = iced::Color::from_rgba8(
                palette.fg[0],
                palette.fg[1],
                palette.fg[2],
                0.16,
            );
            let num_font = self.term_font_size() * 0.68;
            let ts_font = self.term_font_size() * 0.62;
            let cell = |label: Option<String>,
                        width: f32,
                        size: f32,
                        right: bool| {
                container(
                    text(label.unwrap_or_default())
                        .size(size)
                        .color(muted)
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .height(Length::Fixed(cell_h))
                .width(Length::Fixed(width))
                .clip(true)
                .align_y(iced::alignment::Vertical::Center)
                .align_x(if right {
                    iced::alignment::Horizontal::Right
                } else {
                    iced::alignment::Horizontal::Left
                })
            };
            let mut gutter = column![].spacing(0);
            for (num, ts) in parts {
                let mut row = row![].spacing(0);
                if self.store.auth.term_line_numbers {
                    row = row.push(cell(num, 32.0, num_font, true));
                }
                if self.store.auth.term_line_numbers
                    && self.store.auth.term_timestamps
                {
                    row = row.push(space::horizontal().width(Length::Fixed(6.0)));
                }
                if self.store.auth.term_timestamps {
                    row = row.push(cell(ts, 52.0, ts_font, false));
                }
                gutter = gutter.push(row);
            }
            let gutter = container(gutter)
                .padding(iced::Padding {
                    // 与画布 TERM_PAD_Y 对齐，行号/时间戳与文本行同高。
                    top: crate::term::state::TERM_PAD_Y,
                    right: 6.0,
                    bottom: 0.0,
                    left: 4.0,
                })
                .height(Fill)
                .style(move |_theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(gutter_bg)),
                    ..container::Style::default()
                });
            let divider = container(space::horizontal())
                .width(Length::Fixed(1.0))
                .height(Fill)
                .style(move |_theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(divider_color)),
                    ..container::Style::default()
                });
            row![
                gutter,
                divider,
                container(canvas).width(Fill).height(Fill)
            ]
            .spacing(0)
            .height(Fill)
            .into()
        } else {
            canvas
        }
    }

    // ================= SFTP 双栏（0.3.0） =================
    // 左本地、右远程；只有当前选中会话是已连接的 SSH 会话时才可用，
    // 否则只显示提示。open / 列目录 / 传输都在后台线程跑，进度经
    // SftpEvent 在 Tick 里显示；Conflict 等提问弹对话框。

    /// SFTP 面板（终端页下半部）：没绑上 SSH 时显示独立连接表单
    /// （1.0.27，含已保存主机一键连）；连上了显示双栏 + 进度 + 历史。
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
        let hint = match (ssh_name, usable) {
            (None, _) => "本地终端里敲 ssh 是外部进程，HapCD 拿不到那条连接，SFTP 绑不上。在下面直接连接（会新开一个 SSH 标签，连上自动打开 SFTP），或点已保存主机。".to_string(),
            (Some(name), false) => {
                match active.map(|s| &s.status) {
                    Some(SessionStatus::Error(_)) => {
                        format!("{name} 连接失败，在下面重新连接。")
                    }
                    Some(SessionStatus::Exited(_)) => {
                        format!("{name} 已断开，在下面重新连接。")
                    }
                    _ => format!("{name} 还在连接中，连上后自动打开 SFTP。"),
                }
            }
            (Some(_), true) => String::new(),
        };
        if !usable {
            // 1.0.27 独立连接表单：复用新建主机同一份 ssh_form 与
            // 消息（主机/端口/用户/凭据/认证方式/密码或密钥），
            // 连接走 SftpStandaloneConnect。已保存主机一键连。
            let f = &self.term.ssh_form;
            let can_connect = !f.host.trim().is_empty()
                && (!f.user.trim().is_empty() || !f.credential_id.is_empty());
            let mut col = column![
                text("SFTP 文件传输").size(16),
                text(hint).size(13),
            ]
            .spacing(8);
            if !self.term.hosts.is_empty() {
                let mut saved = row![text("已保存主机：").size(13)].spacing(6)
                    .align_y(iced::alignment::Vertical::Center);
                for (i, h) in self.term.hosts.iter().enumerate() {
                    saved = saved.push(
                        button(text(h.display_name()).size(13))
                            .on_press(Message::SftpSavedConnect(i)),
                    );
                }
                col = col.push(scrollable(saved).direction(
                    iced::widget::scrollable::Direction::Horizontal(
                        iced::widget::scrollable::Scrollbar::hidden(),
                    ),
                ));
            }
            col = col.push(
                row![
                    text("主机：").size(13),
                    text_input("example.com 或 IP", &f.host)
                        .on_input(Message::TermSshHost)
                        .padding(INPUT_PADDING)
                        .width(Length::Fixed(220.0)),
                    text("端口：").size(13),
                    text_input("22", &f.port)
                        .on_input(Message::TermSshPort)
                        .padding(INPUT_PADDING)
                        .width(Length::Fixed(64.0)),
                    text("用户名：").size(13),
                    text_input("root", &f.user)
                        .on_input(Message::TermSshUser)
                        .padding(INPUT_PADDING)
                        .width(Length::Fixed(140.0)),
                    text("凭据：").size(13),
                    pick_list(
                        self.cred_choice_labels(),
                        Some(self.cred_choice_selected_label()),
                        move |label: String| {
                            let id = label
                                .rsplit_once('·')
                                .map(|(_, tail)| tail.trim().to_string())
                                .filter(|t| t != "手动填写")
                                .unwrap_or_default();
                            Message::TermSshCredential(id)
                        },
                    )
                    .width(Length::Fixed(200.0))
                    .padding(INPUT_PADDING),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
            );
            if f.credential_id.is_empty() {
                let auth_row = match f.auth_kind {
                    SshAuthKind::Password => row![
                        text("认证：").size(13),
                        pick_list(
                            vec![SshAuthKind::Password, SshAuthKind::Key],
                            Some(f.auth_kind),
                            Message::TermSshAuthKind,
                        )
                        .width(Length::Fixed(130.0))
                        .padding(INPUT_PADDING),
                        text("密码：").size(13),
                        text_input("留空则试 agent/默认密钥/弹窗", &f.password)
                            .on_input(Message::TermSshPassword)
                            .secure(true)
                            .padding(INPUT_PADDING)
                            .width(Length::Fixed(260.0)),
                    ],
                    SshAuthKind::Key => row![
                        text("认证：").size(13),
                        pick_list(
                            vec![SshAuthKind::Password, SshAuthKind::Key],
                            Some(f.auth_kind),
                            Message::TermSshAuthKind,
                        )
                        .width(Length::Fixed(130.0))
                        .padding(INPUT_PADDING),
                        text("密钥文件：").size(13),
                        text_input("~/.ssh/id_ed25519", &f.key_path)
                            .on_input(Message::TermSshKeyPath)
                            .padding(INPUT_PADDING)
                            .width(Length::Fixed(220.0)),
                        button(text("浏览…").size(13))
                            .on_press(Message::TermSshPickKey),
                        text("口令：").size(13),
                        text_input("没有就留空", &f.password)
                            .on_input(Message::TermSshPassword)
                            .secure(true)
                            .padding(INPUT_PADDING)
                            .width(Length::Fixed(140.0)),
                    ],
                }
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center);
                col = col.push(auth_row);
            } else {
                col = col.push(
                    text("将使用钥匙串凭据的用户名与密码/私钥连接，用户名留空则用凭据里的。")
                        .size(12),
                );
            }
            col = col.push(
                row![
                    button(text("连接并打开 SFTP"))
                        .on_press_maybe(
                            can_connect.then_some(Message::SftpStandaloneConnect),
                        )
                        .style(button::primary),
                    text(&sftp.notice).size(12),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            );
            return container(scrollable(col.spacing(8)))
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
            button(text("复制到另一台服务器"))
            .on_press_maybe(
                (self.store.auth.sftp_direct_transfer
                    && !sftp.busy
                    && !sftp.copy_busy
                    && sftp.connected
                    && sftp.remote_selected.is_some())
                .then_some(Message::SftpCopyToOpen),
            ),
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
            // 双击：目录进入、文件按默认方式打开、图片预览（0.11.2）。
            list = list.push(
                mouse_area(btn).on_double_click(Message::SftpRemoteOpen(i)),
            );
        }
        let file_selected = sftp
            .remote_selected
            .and_then(|i| sftp.remote_entries.get(i))
            .is_some_and(|e| !e.is_dir);
        let enter_row = row![
            button(text("进入选中目录"))
            .on_press_maybe(
                sftp.remote_selected
                    .and_then(|i| sftp.remote_entries.get(i))
                    .is_some_and(|e| e.is_dir)
                    .then_some(Message::SftpRemoteEnter),
            ),
            button(text("编辑"))
                .on_press_maybe(file_selected.then_some(Message::SftpEditBuiltin)),
            button(text("外部编辑"))
                .on_press_maybe(file_selected.then_some(Message::SftpEditExternal)),
            text("双击文件打开编辑，图片双击预览。").size(12),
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

    /// 内置远程编辑器（0.11.2）：嵌入全屏占终端工作区，浮窗走 modal。
    fn sftp_editor_view(&self) -> Element<'_, Message> {
        let Some(editor) = &self.term.sftp.editor else {
            return container(text("")).into();
        };
        let mut header = row![
            text(format!("编辑 {}", editor.name)).size(14),
            text(&editor.remote_path).size(12),
            text(&editor.status).size(12),
            space::horizontal(),
            button(text(if editor.dirty { "保存 *" } else { "保存" }))
                .on_press_maybe(
                    (editor.dirty && !editor.saving).then_some(Message::SftpEditorSave)
                )
                .style(button::primary),
            button(text("关闭")).on_press(Message::SftpEditorClose),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        if editor.confirm_overwrite {
            header = header.push(
                button(text("仍要覆盖"))
                    .on_press(Message::SftpEditorSaveForce)
                    .style(button::danger),
            );
        }
        container(
            column![
                header,
                text_editor(&editor.content)
                    .on_action(Message::SftpEditorAction)
                    .height(Fill)
                    .font(mono_font_named(&self.store.auth.notes_code_font)),
            ]
            .spacing(8)
            .height(Fill),
        )
        .padding(12)
        .width(Fill)
        .height(Fill)
        .style(container::rounded_box)
        .into()
    }

    /// 「复制到另一台服务器」目标选择（0.11.2）。
    fn sftp_copy_to_dialog(&self) -> Element<'_, Message> {
        let others = self.sftp_other_sessions();
        let mut col = column![
            text("复制到另一台服务器").size(16),
            text("复制到目标会话的家目录，经本机中转；目标已有同名项则中止、不覆盖。")
                .size(12),
        ]
        .spacing(8);
        if others.is_empty() {
            col = col.push(text("没有其它已连接的 SSH 会话，先再连一台。").size(13));
        }
        for (id, name, conn) in others {
            col = col.push(
                button(text(format!("{name}（{}）", conn.endpoint)).size(13))
                    .width(Fill)
                    .on_press(Message::SftpCopyToSession(id)),
            );
        }
        col = col.push(
            row![space::horizontal(), button(text("取消")).on_press(Message::SftpCopyToCancel)]
                .spacing(8),
        );
        container(col.spacing(8))
            .width(Length::Fixed(480.0))
            .padding(16)
            .style(container::rounded_box)
            .into()
    }

    /// 外部编辑上传前远程已变更确认（0.11.2）。
    fn sftp_external_confirm_dialog(&self) -> Element<'_, Message> {
        let remote = self
            .term
            .sftp
            .external_confirm
            .as_ref()
            .map(|(r, _)| r.clone())
            .unwrap_or_default();
        container(
            column![
                text("远程文件已变更").size(16),
                text(format!(
                    "{remote} 在打开后被改过，上传外部编辑的修改会覆盖那边的改动。"
                ))
                .size(13),
                row![
                    space::horizontal(),
                    button(text("取消上传")).on_press(Message::SftpExternalUploadCancel),
                    button(text("仍要覆盖"))
                        .on_press(Message::SftpExternalUploadForce)
                        .style(button::danger),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(520.0))
        .padding(16)
        .style(container::rounded_box)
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
            TransferQuestionKind::Conflict => {
                // 默认推荐按设置：文件夹合并 / 文件覆盖（0.11.2）。
                let proceed_label = if question.is_dir() { "合并" } else { "覆盖" };
                let proceed_first = remote_edit::conflict_default(
                    question.is_dir(),
                    self.store.auth.sftp_folder_merge,
                    self.store.auth.sftp_file_overwrite,
                ) == remote_edit::ConflictDefault::Proceed;
                let mut btns = vec![
                    (proceed_label.to_string(), Message::SftpAnswerOverwrite),
                    ("跳过".to_string(), Message::SftpAnswerSkip),
                    ("取消传输".to_string(), Message::SftpAnswerCancel),
                ];
                if !proceed_first {
                    btns.swap(0, 1);
                }
                (
                    if question.is_dir() { "目标文件夹已存在" } else { "目标已存在" },
                    format!(
                        "{} 已存在，怎么办？{}",
                        question.path(),
                        if question.is_dir() {
                            "合并会保留已有文件，同名文件再逐个问。"
                        } else {
                            ""
                        }
                    ),
                    btns,
                )
            }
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
                    text("链接类型自动识别").size(12),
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
            // 1.0.49：设置关闭改 × 符号（纯图标，悬停提示「关闭」）
            tip_text(
                button(text("×").size(self.set_fs(16.0)))
                    .padding([2, 10])
                    .style(ghost_style)
                    .on_press(Message::HideSettings),
                "关闭",
            ),
        ]
        .align_y(iced::alignment::Vertical::Center);
        let content = match self.settings_page {
            SettingsPage::AppearanceGeneral => self.settings_appearance_general(),
            SettingsPage::AppearanceTheme => self.settings_appearance_theme(),
            SettingsPage::AppearanceFonts => self.settings_fonts_page(),
            SettingsPage::DownloadGeneral => self.settings_general(),
            SettingsPage::DownloadNotify => self.settings_notify(),
            SettingsPage::DownloadPlugins => self.settings_plugins(),
            SettingsPage::DownloadAdvanced => self.settings_advanced(),
            SettingsPage::TermAppearance => self.settings_term_appearance(),
            SettingsPage::TermScrollback => self.settings_term_scrollback(),
            SettingsPage::TermCopyPaste => self.settings_term_copy_paste(),
            SettingsPage::TermInputAssist => self.settings_term_input_assist(),
            SettingsPage::TermDanger => self.settings_term_danger(),
            SettingsPage::TermUiKeys => self.settings_term_ui_keys(),
            SettingsPage::TermNotify => self.settings_term_notify(),
            SettingsPage::TermLocal => self.settings_term_local(),
            SettingsPage::Sftp => self.settings_sftp_page(),
            SettingsPage::SftpEditor => self.settings_sftp_editor_page(),
            SettingsPage::KeywordGeneral => self.settings_keyword_general_page(),
            SettingsPage::KeywordRules => self.settings_keyword_rules_page(),
            SettingsPage::KeywordPreview => self.settings_keyword_preview_page(),
            SettingsPage::NotesGeneral => self.settings_notes_page(),
        };
        let right = column![
            text(self.settings_page.title()).size(self.set_fs(16.0)),
            // 右侧留滚动条槽，卡片右框线不被滚动条覆盖（1.0.17）。
            scrollable(container(content).width(Fill).padding(iced::Padding {
                right: SETTINGS_SCROLL_GUTTER,
                ..iced::Padding::ZERO
            }))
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
        .padding(PAGE_PADDING)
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
                        // HapDNS FAQ 式细线 chevron（0.10.7，用户标注）：
                        // 展开向下、折叠向右，16px 矢量图标、弱化色，
                        // 不再用小实心三角文字字形。
                        icon_colored(
                            if collapsed {
                                Icon::ChevronRight
                            } else {
                                Icon::ChevronDown
                            },
                            16.0,
                            Some(if self.is_dark() {
                                iced::Color::from_rgb8(0x94, 0xa3, 0xb8)
                            } else {
                                iced::Color::from_rgb8(0x64, 0x74, 0x8b)
                            }),
                        ),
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
        // 右侧留滚动条槽，免得它压住分组的折叠箭头（1.0.17 同宽）。
        container(
            scrollable(container(nav).padding(iced::Padding {
                right: SETTINGS_SCROLL_GUTTER,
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
        // 1.0.15：按估算宽度折行，数字/选项再多也不溢出卡片被裁。
        let mut rows: Vec<Element<'_, Message>> = Vec::new();
        let mut r = row![].spacing(6);
        let mut used = 0.0f32;
        for (label, active, msg) in options {
            let est = label.chars().map(|c| if c.is_ascii() { 7.0 } else { 13.0 }).sum::<f32>() + 30.0;
            if used > 0.0 && used + est > 620.0 {
                rows.push(r.align_y(iced::alignment::Vertical::Center).into());
                r = row![].spacing(6);
                used = 0.0;
            }
            used += est;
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
        rows.push(r.align_y(iced::alignment::Vertical::Center).into());
        column(rows).spacing(6).into()
    }

    /// 1.0.15 紧凑步进器：数值框 + 上下箭头，替代一排数字按钮。
    fn settings_stepper(
        &self,
        label: &'static str,
        value: String,
        dec: Message,
        inc: Message,
        can_dec: bool,
        can_inc: bool,
    ) -> Element<'_, Message> {
        let arrow = |glyph: &'static str, msg: Message, enabled: bool| {
            let b = button(text(glyph).size(self.set_fs(9.0)))
                .padding([1, 7])
                .style(button::secondary);
            if enabled { b.on_press(msg) } else { b }
        };
        column![
            text(label).size(self.set_fs(12.5)),
            row![
                container(text(value).size(self.set_fs(13.0)))
                    .padding([6, 12])
                    .width(Length::Fixed(64.0))
                    .style(|t: &Theme| container::Style {
                        background: Some(iced::Background::Color(
                            t.extended_palette().background.weak.color,
                        )),
                        border: iced::Border {
                            color: t.extended_palette().background.strong.color,
                            width: 1.0,
                            radius: 6.0.into(),
                        },
                        ..Default::default()
                    }),
                column![
                    arrow("▲", inc, can_inc),
                    arrow("▼", dec, can_dec),
                ]
                .spacing(2),
            ]
            .spacing(4)
            .align_y(iced::alignment::Vertical::Center),
        ]
        .spacing(6)
        .into()
    }

    // ---- 外观 · 常规 ----
    fn settings_appearance_general(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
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
                let label = if *v == 15.0 {
                    "15（默认）".to_string()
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
        column![
            self.settings_card(
                "应用外观",
                Some("浅色 / 深色 / 跟随系统，与左侧活动轨底部的主题图标是同一个开关；终端配色在「终端 · 外观」里分栏选择。"),
                appearance,
            ),
            self.settings_card(
                "设置页字号",
                Some("只缩放本设置页的文字，不影响主界面与终端；终端字号在「终端 · 外观」里单独设置。"),
                self.settings_segmented(ui_sizes),
            ),
            self.settings_card(
                "列表密度",
                Some("紧凑 / 标准 / 宽松三档，立刻作用于任务表、侧栏与各列表的行高和间距，并保存下来。"),
                self.density_row(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 外观 · 主题（0.13.2：终端主题卡去除，与「终端 · 外观」重复，
    // 终端主题选择只在「终端 · 外观」一处）----
    fn settings_appearance_theme(&self) -> Element<'_, Message> {
        column![self.settings_card(
            "界面主题色",
            Some("强调色（按钮、选中态、徽标），点一下立刻换。终端配色在「终端 · 外观」里选。"),
            self.theme_color_row(),
        )]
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
        let proxy_btn = |label: &'static str, active: bool, t: &'static str| {
            let btn = button(text(label).size(self.set_fs(12.5)))
                .padding([4, 12])
                .on_press(Message::SetProxyType(t.to_string()));
            if active { btn.style(button::primary) } else { btn.style(button::text) }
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
                "下载代理",
                Some("HTTP 下载、流媒体、yt-dlp 共用；选 SOCKS5 时 Telegram 也共用。关 = 直连。Karing/HapFQ 填 127.0.0.1 和它的端口（如 3067）。"),
                column![
                    row![
                        proxy_btn("关", self.settings_draft.proxy_type == "off", "off"),
                        proxy_btn("HTTP", self.settings_draft.proxy_type == "http", "http"),
                        proxy_btn("SOCKS5", self.settings_draft.proxy_type == "socks5", "socks5"),
                    ]
                    .spacing(8),
                    row![
                        column![
                            text("主机").size(self.set_fs(12.0)),
                            text_input("127.0.0.1", &self.settings_draft.proxy_host)
                                .on_input(Message::SetProxyHost)
                                .padding(INPUT_PADDING)
                                .size(self.set_fs(INPUT_TEXT_SIZE))
                                .width(Length::Fixed(180.0)),
                        ]
                        .spacing(4),
                        column![
                            text("端口").size(self.set_fs(12.0)),
                            text_input("3067", &self.proxy_port_text)
                                .on_input(Message::SetProxyPort)
                                .padding(INPUT_PADDING)
                                .size(self.set_fs(INPUT_TEXT_SIZE))
                                .width(Length::Fixed(100.0)),
                        ]
                        .spacing(4),
                    ]
                    .spacing(16),
                ]
                .spacing(12)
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
    /// 与列表的行高。0.16.10 去掉重复的紧凑开关，只留三档。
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

    // ---- 下载 · 浏览器扩展（0.14.1：原下载主区「扩展」页整页迁入，
    // 嗅探服务卡 + 安装扩展卡都在这里；旧「插件嗅探」子项的
    // 打开就启动开关合并进嗅探卡，不再重复一份） ----
    // 1.0.14：嗅探候选不在设置页展示（没人会在后台设置里操作），
    // 只经扩展 popup / 页面按钮明确点击才建任务。
    fn settings_plugins(&self) -> Element<'_, Message> {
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
            checkbox(self.settings_draft.serve_autostart)
                .label("打开就启动嗅探")
                .on_toggle(Message::SetServeAutostart),
        );
        let browsers: Vec<String> = EXT_BROWSERS.iter().map(|b| b.to_string()).collect();
        let selected_browser = EXT_BROWSERS[self.ext_browser].to_string();
        let ext_browser_opt = |label: String| {
            let idx = EXT_BROWSERS.iter().position(|b| *b == label).unwrap_or(0);
            Message::ExtBrowser(idx)
        };
        let cookie_seg = self.settings_segmented(vec![
            ("自动（已装浏览器）".to_string(), self.settings_draft.strategy == "auto", Message::SetCookieStrategy("auto".to_string())),
            ("指定浏览器".to_string(), self.settings_draft.strategy == "browser", Message::SetCookieStrategy("browser".to_string())),
            ("不使用 Cookie".to_string(), self.settings_draft.strategy == "none", Message::SetCookieStrategy("none".to_string())),
        ]);
        let cookie_browsers: Vec<String> = ["safari","chrome","edge","firefox","chromium","brave","arc"].iter().map(|b| b.to_string()).collect();
        column![
            self.settings_card(
                "YouTube 解锁（Cookie）",
                Some("被 YouTube 要求验证登录/机器人验证时用。照原版 taoxia：自动模式先无 Cookie 直连，被拦截时依次尝试已装浏览器（Edge 优先，你的 YouTube 登录在 Edge；读 ~/Library/Application Support/Microsoft Edge/Default/Cookies，macOS 钥匙串弹窗点允许，读前完全退出 Edge）；指定浏览器只读所选浏览器。无需导出任何文件。鉴权拦截失败不会自动重试，处理好后手动重试任务。"),
                column![
                    cookie_seg,
                    row![
                        text("浏览器：").size(14),
                        pick_list(cookie_browsers, Some(self.settings_draft.browser.clone()), Message::SetCookieBrowser)
                            .width(Length::Fixed(220.0)).padding(INPUT_PADDING),
                        
                        button(text("测试 yt-dlp")).on_press(Message::TestYtdlp),
                    ].spacing(8).align_y(iced::alignment::Vertical::Center),
                    text("无需导出任何文件：应用直接从已登录的浏览器读取 Cookie。Chrome/Edge 读取前先完全退出浏览器，macOS 钥匙串弹窗点允许。").size(12),
                    text(self.ytdlp_test_status.clone()).size(12),
                ].spacing(8).into(),
            ),
            self.settings_card(
                "浏览器扩展嗅探",
                Some("扩展嗅探到的视频只记候选、不会自动下载；在扩展 popup 点「下载当前页面视频」或页面上的「使用 HapCD 下载」才建任务。"),
                serve_row.into(),
            ),
            self.settings_card(
                "安装浏览器扩展",
                None,
                column![
                    row![
                        text("浏览器：").size(14),
                        pick_list(browsers, Some(selected_browser), ext_browser_opt)
                            .width(Length::Fixed(220.0))
                            .padding(INPUT_PADDING),
                        button(text("安装扩展"))
                            .on_press(Message::InstallExtension)
                            .style(button::primary),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                    text("点一下打开扩展页和文件夹，浏览器不让程序静默装扩展，装好一次就行。")
                        .size(12),
                    text("怎么用：1. 点“安装扩展”按提示装到浏览器；2. 打开视频页面播一下；3. 在扩展 popup 点「下载当前页面视频」，或点页面上的「使用 HapCD 下载」，才会建任务。")
                        .size(12),
                ]
                .spacing(8)
                .into(),
            ),
        ]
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

    // ---- 外观 · 字体（1.0.48 全站字体一处统一设置）----
    // 界面 / 终端 / 笔记正文 / 代码四处字体都在这一页选，不再散在
    // 终端外观、笔记页。自动 = 中英文字体栈（苹方/雅黑/Noto 按已
    // 安装解析）；标「未安装」的选了也会沿栈回退，不变黑块。
    fn settings_fonts_page(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let installed = installed_font_families();
        // 正文类（界面/笔记共用候选与自动栈）
        let body_card = |title: &'static str,
                         desc: &'static str,
                         current: &str,
                         preview: &'static str,
                         msg: fn(String) -> Message|
         -> Element<'_, Message> {
            let resolved = note_canvas::resolved_fonts(current, "")
                .0
                .unwrap_or_else(|| "系统字体".to_string());
            let options: Vec<String> = NOTES_BODY_FONTS
                .iter()
                .map(|f| {
                    if f.is_empty() {
                        format!("自动（当前：{resolved}）")
                    } else if installed.contains(&f.to_lowercase()) {
                        f.to_string()
                    } else {
                        format!("{f}（未安装）")
                    }
                })
                .collect();
            let selected = if current.is_empty() {
                options[0].clone()
            } else {
                options
                    .iter()
                    .find(|o| o.trim_end_matches("（未安装）") == current)
                    .cloned()
                    .unwrap_or_else(|| current.to_string())
            };
            self.settings_card(
                title,
                Some(desc),
                column![
                    pick_list(options, Some(selected), move |v: String| {
                        msg(if v.starts_with("自动") {
                            String::new()
                        } else {
                            v.trim_end_matches("（未安装）").to_string()
                        })
                    })
                    .text_size(self.set_fs(13.0))
                    .width(Length::Fixed(420.0)),
                    text(preview)
                        .size(self.set_fs(14.0))
                        .font(font_named(&resolved)),
                ]
                .spacing(8)
                .into(),
            )
        };
        // 等宽类（终端/代码共用候选；终端可空=系统等宽，代码默认 Menlo）
        let mono_options = |allow_auto: bool| -> Vec<String> {
            let mut v: Vec<String> = Vec::new();
            if allow_auto {
                v.push("系统等宽字体".to_string());
            }
            v.extend(NOTES_CODE_FONTS.iter().map(|f| {
                if installed.contains(&f.to_lowercase()) {
                    f.to_string()
                } else {
                    format!("{f}（未安装）")
                }
            }));
            v
        };
        let mono_selected = |options: &[String], current: &str| -> String {
            if current.is_empty() {
                "系统等宽字体".to_string()
            } else {
                options
                    .iter()
                    .find(|o| o.trim_end_matches("（未安装）") == current)
                    .cloned()
                    .unwrap_or_else(|| current.to_string())
            }
        };
        let term_options = mono_options(true);
        let term_selected = mono_selected(&term_options, &draft.term_font_family);
        let code_options = mono_options(false);
        let code_selected = mono_selected(&code_options, &draft.notes_code_font);
        let cur_size = clamp_term_font_size(draft.term_font_size).round();
        let cur_height =
            (crate::term_logic::clamp_line_height(draft.term_line_height) * 10.0).round() / 10.0;
        column![
            body_card(
                "界面字体",
                "全站界面文字用这个字体。自动 = macOS 苹方、Windows 微软雅黑、Linux Noto Sans CJK。改完重启 HapCD 生效（预览立刻变）。",
                &draft.ui_font,
                "界面预览 HapCD 下载 终端 笔记 AaBbCc 0123",
                Message::SetUiFont,
            ),
            self.settings_card(
                "终端字体",
                Some("终端等宽字体、字号（8–32，默认 15）与行高（1.0–2.5，默认 1.4）。改完所有会话立刻生效，行列数重算并同步。"),
                column![
                    row![
                        column![
                            text("字体").size(self.set_fs(12.5)),
                            pick_list(term_options, Some(term_selected), |v: String| {
                                Message::SetTermFontFamily(
                                    if v == "系统等宽字体" {
                                        String::new()
                                    } else {
                                        v.trim_end_matches("（未安装）").to_string()
                                    },
                                )
                            })
                            .text_size(self.set_fs(13.0))
                            .width(Length::Fixed(300.0)),
                        ]
                        .spacing(6),
                        self.settings_stepper(
                            "字号",
                            format!("{cur_size:.0}"),
                            Message::SetTermFontSize((cur_size - 1.0).clamp(8.0, 32.0)),
                            Message::SetTermFontSize((cur_size + 1.0).clamp(8.0, 32.0)),
                            cur_size > 8.0,
                            cur_size < 32.0,
                        ),
                        self.settings_stepper(
                            "行高",
                            format!("{cur_height:.1}"),
                            Message::TermOptF32(
                                "line_height",
                                ((cur_height - 0.1) * 10.0).round() / 10.0,
                            ),
                            Message::TermOptF32(
                                "line_height",
                                ((cur_height + 0.1) * 10.0).round() / 10.0,
                            ),
                            cur_height > 1.0,
                            cur_height < 2.5,
                        ),
                    ]
                    .spacing(18)
                    .align_y(iced::alignment::Vertical::Bottom),
                    text("gnotihz@Mac HapCD-repo % ls 终端预览 AaBbCc 0123")
                        .size(self.set_fs(12.5))
                        .font(mono_font_named(&draft.term_font_family)),
                ]
                .spacing(8)
                .into(),
            ),
            body_card(
                "笔记正文字体",
                "笔记画布正文与标题用这个字体，中英文同族才不别扭。改完回笔记页立刻重排版生效。",
                &draft.notes_font,
                "欢迎使用 HapCD 笔记 AaBbCc 0123，中英文混排预览。",
                Message::SetNotesFont,
            ),
            self.settings_card(
                "代码字体",
                Some("笔记行内代码、代码块、源码编辑器与远程文件编辑器用这个等宽字体。改完立刻生效。"),
                column![
                    pick_list(code_options, Some(code_selected), |v: String| {
                        Message::SetNotesCodeFont(
                            v.trim_end_matches("（未安装）").to_string(),
                        )
                    })
                    .text_size(self.set_fs(13.0))
                    .width(Length::Fixed(420.0)),
                    text("const hapcd = \"代码预览 AaBbCc 0123\";")
                        .size(self.set_fs(12.5))
                        .font(mono_font_named(&draft.notes_code_font)),
                ]
                .spacing(8)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 笔记 ----
    // ---- 笔记（0.11.0，照 Navop 设置 · 笔记三项） ----
    fn settings_notes_page(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        column![
            self.settings_card(
                "笔记路径",
                Some("笔记以 .md 文件存在这个目录，一篇一个文件。留空 = ~/.hapcd/notes。改完下次打开笔记页生效（自动保存先落盘再切换）。笔记正文与代码字体在「外观 · 字体」统一设置。"),
                row![
                    text_input("~/.hapcd/notes", &draft.notes_dir)
                        .on_input(Message::SetNotesDir)
                        .padding(INPUT_PADDING)
                        .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Fill),
                    button(text("选择目录").size(self.set_fs(12.5)))
                        .padding([6, 14])
                        .style(ghost_style)
                        .on_press(Message::PickFolder(PickTarget::SettingsNotesDir)),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 外观（0.12.0 学 Navop 终端组）----
    fn settings_term_appearance(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        // 主题卡：跟随应用 + 全部命名主题，色条预览。
        let mut theme_cards: Vec<Element<'_, Message>> = Vec::new();
        let follow_active = draft.term_theme_mode == "follow";
        theme_cards.push(
            button(
                column![
                    text(if follow_active { "● 跟随应用" } else { "○ 跟随应用" })
                        .size(self.set_fs(12.5)),
                    text("按应用浅色/深色自动切换").size(self.set_fs(11.0)),
                ]
                .spacing(4),
            )
            .padding(10)
            .width(Length::Fixed(150.0))
            .style(if follow_active { button::primary } else { button::text })
            .on_press(Message::TermOptString("theme_mode", "follow".to_string()))
            .into(),
        );
        for theme in all_themes() {
            let active = draft.term_theme_mode == theme.id;
            let bg = iced::Color::from_rgb8(theme.palette.bg[0], theme.palette.bg[1], theme.palette.bg[2]);
            let fg = iced::Color::from_rgb8(theme.palette.fg[0], theme.palette.fg[1], theme.palette.fg[2]);
            let accent = theme.palette.ansi[4];
            let id = theme.id.to_string();
            theme_cards.push(
                button(
                    column![
                        text(format!("{} {}", if active { "●" } else { "○" }, theme.name))
                            .size(self.set_fs(12.5))
                            .color(fg),
                        container(text("").size(4))
                            .width(Fill)
                            .height(Length::Fixed(6.0))
                            .style(move |_t: &Theme| container::Style {
                                background: Some(iced::Background::Color(iced::Color::from_rgb8(
                                    accent[0], accent[1], accent[2],
                                ))),
                                border: iced::Border { radius: 3.0.into(), ..Default::default() },
                                ..Default::default()
                            }),
                    ]
                    .spacing(6),
                )
                .padding(10)
                .width(Length::Fixed(150.0))
                .style(move |_t: &Theme, _s| button::Style {
                    background: Some(iced::Background::Color(bg)),
                    text_color: fg,
                    border: iced::Border {
                        color: if active { fg } else { iced::Color::from_rgb8(0x88, 0x88, 0x88) },
                        width: if active { 2.0 } else { 1.0 },
                        radius: 8.0.into(),
                    },
                    ..Default::default()
                })
                .on_press(Message::TermOptString("theme_mode", id))
                .into(),
            );
        }
        let mut theme_rows: Vec<Element<'_, Message>> = Vec::new();
        let mut iter = theme_cards.into_iter();
        loop {
            let chunk: Vec<Element<'_, Message>> = iter.by_ref().take(4).collect();
            if chunk.is_empty() {
                break;
            }
            let mut r = row![].spacing(8);
            for c in chunk {
                r = r.push(c);
            }
            theme_rows.push(r.into());
        }
        // 跟随应用时的浅/深分栏主题（0.13.2 从「外观 · 主题」迁来，
        // 与上面的跟随/固定是同一套状态：follow 时按分栏取色）。
        let dark_now = self.is_dark();
        let current_name = crate::term::theme::theme_by_id(if dark_now {
            &draft.term_theme_dark
        } else {
            &draft.term_theme_light
        })
        .map(|t| t.name)
        .unwrap_or("默认");
        let mut light_col = column![text("浅色").size(self.set_fs(13.0))].spacing(10);
        let mut dark_col = column![text("深色").size(self.set_fs(13.0))].spacing(10);
        for theme in themes_by_dark(false) {
            let selected = draft.term_theme_light == theme.id;
            light_col = light_col.push(self.term_theme_card(theme, selected));
        }
        for theme in themes_by_dark(true) {
            let selected = draft.term_theme_dark == theme.id;
            dark_col = dark_col.push(self.term_theme_card(theme, selected));
        }
        column![
            self.settings_card(
                "终端主题",
                Some("跟随应用 = 按下面浅色/深色分栏配色；选具体主题则固定用它。改完所有终端会话立刻换色。终端字体在「外观 · 字体」统一设置。"),
                column![
                    column(theme_rows).spacing(8),
                    text(format!(
                        "跟随应用分栏：当前外观{}，终端正在用 {}",
                        if dark_now { "深色" } else { "浅色" },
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

    // ---- 终端 · 回滚与日志 ----
    fn settings_term_scrollback(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let opts: Vec<(String, bool, Message)> = [1_000usize, 5_000, 10_000, 50_000, 100_000, 1_000_000]
            .iter()
            .map(|v| {
                (
                    if *v == 10_000 { "10000（默认）".to_string() } else { v.to_string() },
                    draft.term_scrollback == *v,
                    Message::TermOptUsize("scrollback", *v),
                )
            })
            .collect();
        column![
            self.settings_card(
                "回滚行数",
                Some("向上可回看的最大行数，范围 1,000–1,000,000。改完对已有会话生效。"),
                self.settings_segmented(opts),
            ),
            self.settings_card(
                "自动记录会话",
                Some("自动把终端会话输出写入 ~/.hapcd/logs/ 日志文件（每会话一个文件，ANSI 颜色保留，less -R 可看）。"),
                checkbox(draft.term_auto_log)
                    .label("自动记录会话")
                    .on_toggle(|v| Message::TermOptBool("auto_log", v))
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 复制与粘贴 ----
    fn settings_term_copy_paste(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        column![
            self.settings_card(
                "复制与粘贴",
                None,
                column![
                    checkbox(draft.term_auto_copy)
                        .label("自动复制（选中终端文本后自动复制到剪贴板）")
                        .on_toggle(|v| Message::TermOptBool("auto_copy", v)),
                    checkbox(draft.term_middle_paste)
                        .label("中键粘贴（点击鼠标中键时粘贴剪贴板内容）")
                        .on_toggle(|v| Message::TermOptBool("middle_paste", v)),
                    checkbox(draft.term_right_paste)
                        .label("右键粘贴（右键直接粘贴，而不是弹出菜单）")
                        .on_toggle(|v| Message::TermOptBool("right_paste", v)),
                    checkbox(draft.term_paste_image_upload)
                        .label("粘贴图片上传（SSH 会话粘贴图片时上传到远程主机并插入路径）")
                        .on_toggle(|v| Message::TermOptBool("paste_image", v)),
                    checkbox(draft.term_path_sync)
                        .label("路径与终端同步（文件面板跟随终端当前目录，反之亦然）")
                        .on_toggle(|v| Message::TermOptBool("path_sync", v)),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 输入辅助 ----
    fn settings_term_input_assist(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let opacity: Vec<(String, bool, Message)> = [0.5f32, 0.8, 0.96, 1.0]
            .iter()
            .map(|v| {
                (
                    format!("{v:.2}"),
                    (draft.term_suggestion_opacity - v).abs() < 0.01,
                    Message::TermOptF32("suggestion_opacity", *v),
                )
            })
            .collect();
        let encodings: Vec<String> = crate::term_logic::ENCODINGS
            .iter()
            .map(|e| e.to_string())
            .collect();
        column![
            self.settings_card(
                "命令建议",
                Some("输入命令时按历史显示建议（幽灵文本）；按 → 接受整条，Tab 仍归 shell 补全。"),
                column![
                    checkbox(draft.term_cmd_autocomplete)
                        .label("命令自动补全（输入命令时显示历史命令建议）")
                        .on_toggle(|v| Message::TermOptBool("autocomplete", v)),
                    checkbox(draft.term_suggestion_popup)
                        .label("命令建议弹层（输入时以浮层显示历史命令建议）")
                        .on_toggle(|v| Message::TermOptBool("suggestion_popup", v)),
                ]
                .spacing(10)
                .into(),
            ),
            self.settings_card(
                "建议弹层不透明度",
                Some("取值 0.1–1.0。"),
                self.settings_segmented(opacity),
            ),
            self.settings_card(
                "默认终端编码",
                Some("新建 SSH 连接默认使用；已有连接保持连接时的编码。输出与输入按此编码转码。"),
                pick_list(encodings, Some(draft.term_encoding.clone()), |v: String| {
                    Message::TermOptString("encoding", v)
                })
                .text_size(self.set_fs(13.0))
                .width(Length::Fixed(320.0))
                .into(),
            ),
            self.settings_card(
                "记录键入命令到历史",
                Some("没有 shell 集成的设备靠键入内容补历史：回车后记录。密码提示（echo off）不回显、不记录。关掉则建议只用已有历史。"),
                checkbox(draft.term_record_typed_history)
                    .label("记录键入命令到历史")
                    .on_toggle(|v| Message::TermOptBool("record_history", v))
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 危险操作确认 ----
    fn settings_term_danger(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        column![
            self.settings_card(
                "危险操作确认",
                None,
                column![
                    checkbox(draft.term_multiline_paste_confirm)
                        .label("多行粘贴确认（粘贴多行内容前先确认）")
                        .on_toggle(|v| Message::TermOptBool("multiline_confirm", v)),
                    checkbox(draft.term_dangerous_confirm)
                        .label("高危命令确认（执行可能破坏数据的命令前先确认，如 rm -rf /、mkfs、dd 写设备、关机重启）")
                        .on_toggle(|v| Message::TermOptBool("dangerous_confirm", v)),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 界面与按键 ----
    fn settings_term_ui_keys(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let cmd = cmd_key_label();
        column![
            self.settings_card(
                "界面与按键",
                None,
                column![
                    checkbox(draft.term_wheel_arrows)
                        .label("滚轮映射为方向键（在 vim 等全屏程序里把鼠标滚轮映射为方向键）")
                        .on_toggle(|v| Message::TermOptBool("wheel_arrows", v)),
                ]
                .spacing(10)
                .into(),
            ),
            self.settings_card(
                "光标与高亮",
                None,
                column![
                    checkbox(draft.term_cursor_blink)
                        .label("光标闪烁（终端光标空闲时闪烁）")
                        .on_toggle(|v| Message::TermOptBool("cursor_blink", v)),
                    checkbox(draft.term_same_text_highlight)
                        .label("相同文本高亮（选中文本时高亮所有相同内容）")
                        .on_toggle(|v| Message::TermOptBool("same_text", v)),
                    checkbox(draft.term_line_numbers)
                        .label("显示行号（终端内容左侧）")
                        .on_toggle(|v| Message::TermOptBool("line_numbers", v)),
                    checkbox(draft.term_timestamps)
                        .label("显示时间戳（每行输出产生的时间）")
                        .on_toggle(|v| Message::TermOptBool("timestamps", v)),
                ]
                .spacing(10)
                .into(),
            ),
            self.settings_card(
                "工具侧栏",
                Some("四个工具共用侧栏状态，折叠与宽度都会记住。"),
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
                    text(format!("{cmd}T 新建本地终端；{cmd}1-4 切换工具；{cmd}5 文件传输面板；{cmd}K 命令面板。"))
                        .size(self.set_fs(12.5)),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 系统通知 ----
    fn settings_term_notify(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let timing = self.settings_segmented(vec![
            (
                "窗口未聚焦或非当前标签页时通知".to_string(),
                draft.term_notify_timing == "unfocused",
                Message::TermOptString("notify_timing", "unfocused".to_string()),
            ),
            (
                "总是通知".to_string(),
                draft.term_notify_timing == "always",
                Message::TermOptString("notify_timing", "always".to_string()),
            ),
            (
                "从不通知".to_string(),
                draft.term_notify_timing == "never",
                Message::TermOptString("notify_timing", "never".to_string()),
            ),
        ]);
        column![
            self.settings_card(
                "系统通知时机",
                Some("终端通知（OSC 9 / OSC 777，如 CLI 审批与任务完成提示）弹出系统通知的时机。"),
                timing,
            ),
            self.settings_card(
                "通知提示音",
                Some("弹出系统通知时播放系统提示音。"),
                checkbox(draft.term_notify_sound)
                    .label("通知提示音")
                    .on_toggle(|v| Message::TermOptBool("notify_sound", v))
                    .into(),
            ),
            self.settings_card(
                "测试系统通知",
                Some("立即发送一条示例系统通知，用于验证系统通知权限与提示音。"),
                button(text("发送测试通知").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::TermTestNotify)
                    .into(),
            ),
            self.settings_card(
                "提示：在终端中使用 Codex CLI？",
                Some("Codex CLI 需要在 ~/.codex/config.toml 中启用 OSC 9 通知，才能触发标签页提醒与系统通知。"),
                column![
                    text("[tui]\nnotifications = true\nnotification_method = \"osc9\"\nnotification_condition = \"always\"")
                        .size(self.set_fs(12.5)),
                    button(text("复制配置").size(self.set_fs(12.5)))
                        .style(ghost_style)
                        .on_press(Message::TermCopyCodexConfig),
                ]
                .spacing(8)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- 终端 · 本地终端 ----
    fn settings_term_local(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let mut shell_options: Vec<String> = vec!["系统默认".to_string()];
        for (name, path) in crate::term_logic::known_shell_candidates() {
            shell_options.push(format!("{name}（{path}）"));
        }
        for c in &draft.term_custom_shells {
            if !c.name.trim().is_empty() {
                shell_options.push(c.name.clone());
            }
        }
        let selected = if draft.term_default_shell.trim().is_empty() {
            "系统默认".to_string()
        } else if let Some(c) = draft
            .term_custom_shells
            .iter()
            .find(|c| c.command == draft.term_default_shell)
        {
            c.name.clone()
        } else {
            shell_options
                .iter()
                .find(|o| o.contains(&draft.term_default_shell))
                .cloned()
                .unwrap_or_else(|| draft.term_default_shell.clone())
        };
        let customs = draft.term_custom_shells.clone();
        let mut custom_rows: Vec<Element<'_, Message>> = Vec::new();
        for (i, c) in customs.iter().enumerate() {
            custom_rows.push(
                row![
                    text_input("名称", &c.name)
                        .on_input(move |v| Message::CustomShellName(i, v))
                        .padding(INPUT_PADDING)
                        .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Length::Fixed(140.0)),
                    text_input("命令或 .app 路径", &c.command)
                        .on_input(move |v| Message::CustomShellCommand(i, v))
                        .padding(INPUT_PADDING)
                        .size(self.set_fs(INPUT_TEXT_SIZE))
                        .width(Fill),
                    button(text("删除").size(self.set_fs(12.5)))
                        .style(ghost_style)
                        .on_press(Message::CustomShellRemove(i)),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center)
                .into(),
            );
        }
        column![
            self.settings_card(
                "默认终端",
                Some("选择新建本地终端标签页时使用的 shell。"),
                pick_list(shell_options, Some(selected), |v: String| {
                    let cmd = if v == "系统默认" {
                        String::new()
                    } else if let Some(open) = v.rfind('（') {
                        v[open + '（'.len_utf8()..].trim_end_matches('）').to_string()
                    } else {
                        v
                    };
                    Message::TermOptString("default_shell", cmd)
                })
                .text_size(self.set_fs(13.0))
                .width(Length::Fixed(560.0))
                .into(),
            ),
            self.settings_card(
                "自定义终端",
                Some("添加多个带名称的终端命令。macOS 的 .app 路径会自动解析到应用内的可执行文件。在上面「默认终端」里选它生效。"),
                column![
                    column(custom_rows).spacing(8),
                    button(text("+ 添加自定义终端").size(self.set_fs(12.5)))
                        .style(ghost_style)
                        .on_press(Message::CustomShellAdd),
                ]
                .spacing(10)
                .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- SFTP · 文件传输（0.11.2 学 Navop，行为全接线）----
    fn settings_sftp_page(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        column![
            self.settings_card(
                "服务器间直接传输",
                Some("开 = SFTP 面板里可把远程选中项复制到另一路已连接的 SSH 会话家目录（经本机中转，目标已有同名项则中止、不覆盖）；关 = 禁用跨会话复制。"),
                checkbox(draft.sftp_direct_transfer)
                    .label("允许服务器间复制")
                    .on_toggle(Message::SetSftpDirectTransfer)
                    .into(),
            ),
            self.settings_card(
                "文件夹冲突默认合并",
                Some("整目录传输时目标文件夹已存在会先提问；开 = 默认推荐「合并」（保留已有文件，同名文件再逐个问），关 = 默认推荐「跳过」。"),
                checkbox(draft.sftp_folder_merge)
                    .label("文件夹冲突默认合并")
                    .on_toggle(Message::SetSftpFolderMerge)
                    .into(),
            ),
            self.settings_card(
                "文件冲突默认覆盖",
                Some("目标文件已存在会提问；开 = 默认推荐「覆盖」，关 = 默认推荐「跳过」。文件夹冲突仍按上面的合并偏好。"),
                checkbox(draft.sftp_file_overwrite)
                    .label("文件冲突默认覆盖")
                    .on_toggle(Message::SetSftpFileOverwrite)
                    .into(),
            ),
            self.settings_card(
                "默认本地文件夹",
                Some("文件传输面板本地栏的初始目录。留空 = 家目录，支持 ~ 前缀；路径不存在时回退家目录并提示。改完立刻切换本地栏。"),
                text_input("留空 = 家目录", &draft.sftp_default_local_dir)
                    .on_input(Message::SetSftpDefaultLocalDir)
                    .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                    .into(),
            ),
            self.settings_card(
                "文件列表",
                Some("隐藏文件指名字以「.」开头的文件（如 .ssh、.gitignore）；关掉后本地与远程两栏都不显示，正在看的目录会立刻重列。默认显示，与旧版本一致。"),
                checkbox(draft.sftp_show_hidden)
                    .label("显示隐藏文件")
                    .on_toggle(Message::SetSftpShowHidden)
                    .into(),
            ),
            self.settings_card(
                "文件传输",
                Some("SFTP 在终端页里用：先连上一台 SSH 主机，再打开文件传输双栏上传/下载。双击远程文件按「远程文件编辑器」的默认方式打开。"),
                button(text("打开文件传输").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::SettingsOpenSftp)
                    .into(),
            ),
        ]
        .spacing(12)
        .into()
    }

    // ---- SFTP · 远程文件编辑器（0.11.2 学 Navop）----
    fn settings_sftp_editor_page(&self) -> Element<'_, Message> {
        let draft = &self.settings_draft;
        let open_seg = self.settings_segmented(vec![
            (
                "内置编辑器".to_string(),
                draft.sftp_editor_open_mode != "external",
                Message::SetSftpEditorOpenMode("builtin".to_string()),
            ),
            (
                "外部编辑器".to_string(),
                draft.sftp_editor_open_mode == "external",
                Message::SetSftpEditorOpenMode("external".to_string()),
            ),
        ]);
        let display_seg = self.settings_segmented(vec![
            (
                "嵌入终端全屏（再点击关闭）".to_string(),
                draft.sftp_editor_display != "floating",
                Message::SetSftpEditorDisplay("embedded".to_string()),
            ),
            (
                "独立浮窗".to_string(),
                draft.sftp_editor_display == "floating",
                Message::SetSftpEditorDisplay("floating".to_string()),
            ),
        ]);
        let editor_options = remote_edit::editor_options(&remote_edit::detect_editors());
        let editor_selected = if draft.sftp_external_editor.is_empty() {
            "无偏好".to_string()
        } else {
            draft.sftp_external_editor.clone()
        };
        let mib = draft.sftp_editor_max_mib.clamp(1, 1024);
        column![
            self.settings_card(
                "默认打开方式",
                Some("双击远程普通文件时用哪种编辑器打开；图片用系统查看器预览。面板里的「编辑 / 外部编辑」按钮不受此项影响。"),
                open_seg,
            ),
            self.settings_card(
                "内置编辑器显示方式",
                Some("嵌入终端全屏 = 编辑器占满终端工作区，点关闭回到终端；独立浮窗 = 应用内居中浮层（HapCD 单窗口，暂不是系统独立窗口）。"),
                display_seg,
            ),
            self.settings_card(
                "默认外部编辑器",
                Some("只列本机探测到的编辑器；无偏好 = 系统默认程序打开。用外部编辑器打开远程文件时优先用它。"),
                pick_list(editor_options, Some(editor_selected), Message::SetSftpExternalEditor)
                    .text_size(self.set_fs(13.0))
                    .width(Length::Fixed(420.0))
                    .into(),
            ),
            self.settings_card(
                "自动上传外部编辑器的修改",
                Some("外部编辑器保存本地临时文件后，自动把修改上传回远程服务器。关掉则只打开、不回传。"),
                checkbox(draft.sftp_external_auto_upload)
                    .label("自动上传外部编辑器的修改")
                    .on_toggle(Message::SetSftpExternalAutoUpload)
                    .into(),
            ),
            self.settings_card(
                "上传前检查远程文件变更",
                Some("远程文件在打开后发生变化时，覆盖前先提问确认（内置保存与外部自动上传都查）。"),
                checkbox(draft.sftp_editor_check_remote)
                    .label("上传前检查远程文件变更")
                    .on_toggle(Message::SetSftpEditorCheckRemote)
                    .into(),
            ),
            self.settings_card(
                "最大可编辑文件大小（MiB）",
                Some("内置和外部编辑器允许打开的最大远程文件大小（1–1024 MiB，默认 10）。超限不打开并提示。"),
                row![
                    button(text("−").size(self.set_fs(14.0)))
                        .padding([4, 12])
                        .style(ghost_style)
                        .on_press(Message::SetSftpEditorMaxMib(mib.saturating_sub(1).max(1))),
                    text(format!("{mib}")).size(self.set_fs(13.0)),
                    button(text("+").size(self.set_fs(14.0)))
                        .padding([4, 12])
                        .style(ghost_style)
                        .on_press(Message::SetSftpEditorMaxMib((mib + 1).min(1024))),
                ]
                .spacing(10)
                .align_y(iced::alignment::Vertical::Center)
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
                "常规",
                None,
                column![
                    row![
                        column![
                            text("启用关键字高亮").size(self.set_fs(13.0)),
                            text("全屏程序（vim、less、tmux 等）里不高亮。")
                                .size(self.set_fs(12.0)),
                        ]
                        .spacing(2),
                        iced::widget::Space::new().width(Length::Fill),
                        checkbox(self.settings_draft.keyword_highlight_enabled)
                            .on_toggle(Message::SetKeywordHighlightEnabled),
                    ]
                    .align_y(iced::alignment::Vertical::Center),
                    text(format!("现有规则 {total} 条，其中生效 {enabled} 条。规则按从上到下应用，同一处先命中的赢。"))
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
        let total = self.settings_draft.keyword_rules.len();
        let mut list = column![].spacing(8);
        // 表头：启用 / 正则表达式 / 备注 / 颜色 / 通知
        list = list.push(
            row![
                text("").width(Length::Fixed(44.0)),
                text("启用").size(self.set_fs(12.0)).width(Length::Fixed(36.0)),
                text("正则表达式").size(self.set_fs(12.0)).width(Length::Fixed(205.0)),
                text("备注").size(self.set_fs(12.0)).width(Length::Fixed(105.0)),
                text("颜色").size(self.set_fs(12.0)).width(Length::Fixed(110.0)),
                text("通知").size(self.set_fs(12.0)).width(Length::Fixed(36.0)),
                text("").width(Length::Fixed(44.0)),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        if total == 0 {
            list = list.push(
                text("还没有规则。点「添加规则」加一条，比如把 ERROR 标红。")
                    .size(self.set_fs(12.5)),
            );
        }
        for (i, rule) in self.settings_draft.keyword_rules.iter().enumerate() {
            let regex_ok = keyword_regex_valid(&rule.keyword);
            let color_ok = parse_hex_color(&rule.color).is_some();
            let swatch_rgb = parse_hex_color(&rule.color).unwrap_or([255, 0, 0]);
            let swatch = container(text(""))
                .width(Length::Fixed(20.0))
                .height(Length::Fixed(20.0))
                .style(move |_theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(iced::Color::from_rgb8(
                        swatch_rgb[0], swatch_rgb[1], swatch_rgb[2],
                    ))),
                    border: iced::Border {
                        radius: 4.0.into(),
                        ..iced::Border::default()
                    },
                    ..container::Style::default()
                });
            let mut regex_input = text_input("正则，如 \\bERROR\\b", &rule.keyword)
                .on_input(move |v| Message::KeywordText(i, v))
                .padding(INPUT_PADDING)
                .size(self.set_fs(INPUT_TEXT_SIZE))
                .width(Length::Fixed(205.0));
            if !regex_ok {
                regex_input = regex_input.style(|theme: &Theme, status| {
                    let mut st = iced::widget::text_input::default(theme, status);
                    st.border.color = iced::Color::from_rgb8(0xe1, 0x46, 0x46);
                    st.border.width = 1.5;
                    st
                });
            }
            let mut color_input = text_input("#RRGGBB", &rule.color)
                .on_input(move |v| Message::KeywordColor(i, v))
                .padding(INPUT_PADDING)
                .size(self.set_fs(INPUT_TEXT_SIZE))
                .width(Length::Fixed(84.0));
            if !color_ok {
                color_input = color_input.style(|theme: &Theme, status| {
                    let mut st = iced::widget::text_input::default(theme, status);
                    st.border.color = iced::Color::from_rgb8(0xe1, 0x46, 0x46);
                    st.border.width = 1.5;
                    st
                });
            }
            // 0.16.4 手抓手柄（原 ↑↓ 位）：按下拖动整行调顺序，
            // 光标 grab、拖中 grabbing；hover 记录光标 y 作起始位。
            let dragging_this = self.keyword_drag.map(|d| d.from) == Some(i);
            let handle = mouse_area(
                container(text("⠿").size(self.set_fs(15.0)))
                    .width(Length::Fixed(44.0))
                    .height(Length::Fixed(34.0))
                    .center_x(Length::Fixed(44.0))
                    .center_y(Length::Fixed(34.0)),
            )
            .on_enter(Message::KeywordHandleEnter(Some(i)))
            .on_exit(Message::KeywordHandleEnter(None))
            // 松手若落在手柄上会被控件捕获、全局订阅收不到
            // （Xvfb 实测），每行手柄都挂 on_release 兜底提交。
            .on_release(Message::KeywordDragEnd)
            .interaction(if dragging_this {
                iced::mouse::Interaction::Grabbing
            } else {
                iced::mouse::Interaction::Grab
            });
            let mut row_el = row![
                handle,
                container(
                    checkbox(rule.enabled).on_toggle(move |v| Message::KeywordEnabled(i, v))
                )
                .width(Length::Fixed(36.0)),
                regex_input,
                text_input("备注", &rule.note)
                    .on_input(move |v| Message::KeywordNote(i, v))
                    .padding(INPUT_PADDING)
                    .size(self.set_fs(INPUT_TEXT_SIZE))
                    .width(Length::Fixed(105.0)),
                row![swatch, color_input]
                    .spacing(6)
                    .align_y(iced::alignment::Vertical::Center)
                    .width(Length::Fixed(110.0)),
                container(
                    checkbox(rule.notify).on_toggle(move |v| Message::KeywordNotify(i, v))
                )
                .width(Length::Fixed(36.0)),
                button(text("删除").size(self.set_fs(12.5)))
                    .style(ghost_style)
                    .on_press(Message::KeywordRemove(i)),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center);
            if !regex_ok || !color_ok {
                let hint = if !regex_ok {
                    "正则不合法，这条规则暂不生效"
                } else {
                    "颜色要写 #RRGGBB，这条规则暂不生效"
                };
                row_el = row![
                    row_el,
                    text(hint)
                        .size(self.set_fs(11.5))
                        .color(iced::Color::from_rgb8(0xe1, 0x46, 0x46)),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center);
            }
            // 拖拽视觉：被抓行抬起（弱底+强调描边），目标位行
            // 出插入线（下拖线在行下缘、上拖线在行上缘）。
            let drag = self.keyword_drag;
            let lifted = drag.map(|d| d.from) == Some(i);
            let insert_edge = drag.and_then(|d| {
                (d.target == i && d.target != d.from).then_some(d.target > d.from)
            });
            let row_el = container(row_el)
                .padding([2, 4])
                .style(move |theme: &Theme| {
                    let p = theme.palette();
                    let ext = theme.extended_palette();
                    let mut style = container::Style::default();
                    if lifted {
                        style.background =
                            Some(iced::Background::Color(ext.background.weak.color));
                        style.border = iced::Border {
                            color: p.primary,
                            width: 1.0,
                            radius: 6.0.into(),
                        };
                    } else if insert_edge.is_some() {
                        // iced 边框四边同宽：用整圈强调描边示插入位。
                        style.border = iced::Border {
                            color: p.primary,
                            width: 1.5,
                            radius: 6.0.into(),
                        };
                    }
                    style
                });
            list = list.push(row_el);
        }
        column![
            self.settings_card(
                "规则",
                Some("规则按从上到下应用，同一处先命中的赢；勾选「通知」的规则在看不到终端时弹出提醒。抓住行首 ⠿ 手柄上下拖动调顺序，松手生效，拖拽中按 Esc 取消；改完所有会话立刻生效。"),
                column![
                    list,
                    row![
                        iced::widget::Space::new().width(Length::Fill),
                        button(text("＋ 添加规则").size(self.set_fs(12.5)))
                            .style(ghost_style)
                            .on_press(Message::KeywordAdd),
                    ],
                ]
                .spacing(10)
                .into(),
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
            "root@web-01:~# tail -f /var/log/orders/app.log",
            "09:12:03 INFO  orders READY on 0.0.0.0:8080",
            "09:12:41 WARN  slow query: 2.31s on table order_items",
            "09:13:07 ERROR upstream 10.20.3.15:5432 refused connection",
            "09:13:08 INFO  retrying in 5s (attempt 2/5)",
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
            Some("使用当前终端主题，示例日志按当前规则实时上色，和终端里看到的一致。"),
            preview.into(),
        )
    }

}

// ---------------------------------------------------------------- Modal
// 照 iced 官方 examples/modal（0.14）：stack + opaque + mouse_area。
// 外层 opaque 让遮罩盖住底下；内层 opaque(content) 让点弹窗内部不透到遮罩上。

/// 凭据类型小徽标（密码/密钥/自动登录）。
fn cred_badge(label: &'static str) -> Element<'static, Message> {
    container(text(label).size(10.5))
        .padding([2, 7])
        .style(|theme: &Theme| container::Style {
            background: Some(iced::Background::Color(
                theme.extended_palette().background.strong.color,
            )),
            border: iced::Border {
                radius: 999.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

/// 展开路径开头的 ~/（钥匙串私钥路径、手动密钥文件共用）。
fn expand_tilde(path: &str) -> PathBuf {
    let t = path.trim();
    if let Some(rest) = t.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(t)
}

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

/// 任意字体族名 -> iced Font（1.0.48 画布正文/代码共用；
/// Font::with_name 要 &'static str，名字泄漏一份并缓存）。
fn font_named(name: &str) -> iced::Font {
    let n = name.trim();
    if n.is_empty() {
        return iced::Font::default();
    }
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, &'static str>>> =
        std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(Default::default);
    let leaked = map
        .entry(n.to_string())
        .or_insert_with(|| Box::leak(n.to_string().into_boxed_str()));
    iced::Font::with_name(leaked)
}

fn mono_font_named(name: &str) -> iced::Font {
    // Font::with_name 要 &'static str：候选表里的是静态串直接用；
    // 表外名字（手改 settings）泄漏一份并缓存，避免每帧泄漏。
    let n = name.trim();
    if n.is_empty() {
        return iced::Font::with_name("Menlo");
    }
    if let Some(f) = NOTES_CODE_FONTS.iter().find(|f| **f == n) {
        return iced::Font::with_name(f);
    }
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, &'static str>>> =
        std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(Default::default);
    let leaked = map
        .entry(n.to_string())
        .or_insert_with(|| Box::leak(n.to_string().into_boxed_str()));
    iced::Font::with_name(leaked)
}

/// 笔记正文字体候选（设置 · 笔记下拉，1.0.48）：空 = 自动栈
/// （苹方/雅黑/Noto 按已安装解析）；其余中英文都耐看的系统字体，
/// 未装的标「未安装」（选了也会沿栈回退，不变黑块）。
const NOTES_BODY_FONTS: &[&str] = &[
    "",
    "PingFang SC",
    "Hiragino Sans GB",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "Songti SC",
    "SimSun",
    "KaiTi",
    "Helvetica Neue",
    "Segoe UI",
];

/// 代码字体候选（设置 · 笔记下拉）：常见等宽字体，未装的标「未安装」。
const NOTES_CODE_FONTS: &[&str] = &[
    "Menlo",
    "Monaco",
    "SF Mono",
    "Consolas",
    "Courier New",
    "Fira Code",
    "JetBrains Mono",
    "Source Code Pro",
    "Cascadia Code",
    "Hack",
    "IBM Plex Mono",
    "Ubuntu Mono",
    "DejaVu Sans Mono",
];

/// 系统已装字体族名（小写集合），首次查时扫一遍并缓存。
fn installed_font_families() -> &'static std::collections::HashSet<String> {
    static CACHE: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db.faces()
            .flat_map(|f| f.families.iter().map(|(name, _)| name.to_lowercase()))
            .collect()
    })
}

/// 笔记预览块间距（大纲点击滚动的块高估算共用同一口径）。

/// 1.0.30 渲染面行内富文本（粗/斜/代码/链接/高亮/删除线）。
fn note_rich<'a>(src: &str, size: f32, alpha: f32) -> Element<'a, Message> {
    note_rich_inner(src, size, alpha, false)
}
fn note_rich_bold<'a>(src: &str, size: f32, alpha: f32) -> Element<'a, Message> {
    note_rich_inner(src, size, alpha, true)
}
fn note_rich_inner<'a>(src: &str, size: f32, alpha: f32, bold_all: bool) -> Element<'a, Message> {
    use iced::widget::text::{Rich, Span};
    let bold = iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::default() };
    // 1.0.38 不向字体系统要真斜体（中文无斜体面→黑块 tofu）；
    // 旧渲染面斜体以正体呈现，真斜体在画布合成。
    let italic = iced::Font::default();
    let dim = |c: iced::Color| iced::Color { a: alpha, ..c };
    let mut spans: Vec<Span<'a, (), iced::Font>> = Vec::new();
    for sp in notes::parse_inline(src) {
        let mut underline = false;
        let (t, font, color, bg) = match sp {
            notes::Span::Text(t) => (t, if bold_all { Some(bold) } else { None }, None, None),
            notes::Span::Bold(t) => (t, Some(bold), None, None),
            notes::Span::Italic(t) => (t, Some(italic), None, None),
            notes::Span::Code(t) => (t, Some(iced::Font::MONOSPACE), Some(dim(iced::Color::from_rgb(0.85, 0.35, 0.35))), None),
            notes::Span::Strike(t) => (t, None, Some(dim(iced::Color::from_rgb(0.55, 0.55, 0.55))), None),
            notes::Span::Highlight(t) => (t, None, Some(iced::Color::from_rgb(0.15, 0.13, 0.0)), Some(iced::Color::from_rgb(1.0, 0.92, 0.45))),
            notes::Span::Link { text, .. } => (text, None, Some(dim(iced::Color::from_rgb(0.10, 0.45, 0.95))), None),
            notes::Span::Underline(t) => { underline = true; (t, None, None, None) }
            notes::Span::Fg(t, c) => (t, None, Some(dim(iced::Color::from_rgb(
                c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0))), None),
            notes::Span::Bg(t, c) => (t, None, Some(if 0.2126 * c[0] as f32 + 0.7152 * c[1] as f32 + 0.0722 * c[2] as f32 > 140.0 {
                iced::Color::from_rgb(0.10, 0.10, 0.12)
            } else {
                iced::Color::from_rgb(0.97, 0.97, 0.98)
            }), Some(iced::Color::from_rgb(
                c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0))),
        };
        let mut span = Span::new(t).size(size);
        if let Some(f) = font { span = span.font(f); }
        if let Some(c) = color { span = span.color(c); }
        else if alpha < 1.0 { span = span.color(iced::Color::from_rgba(0.55, 0.55, 0.55, alpha)); }
        if let Some(b) = bg { span = span.background(b); }
        if underline { span = span.underline(true); }
        spans.push(span);
    }
    Rich::with_spans(spans).size(size).line_height(1.65).width(Fill).into()
}

/// 1.0.28 Markdown 语法高亮（全文编辑器）；1.0.37 起带全文
/// 计算逐行区间，跨行/跨段标记（==高亮==、**粗**）每一行都
/// 着色，区间计算在 notes::md_highlight_ranges_doc（可测）。
struct MdHighlighter {
    line: usize,
    settings: (bool, usize, String),
    ranges: Vec<Vec<(std::ops::Range<usize>, u8)>>,
}

impl iced::advanced::text::Highlighter for MdHighlighter {
    type Settings = (bool, usize, String);
    type Highlight = u8;
    type Iterator<'a> = std::vec::IntoIter<(std::ops::Range<usize>, u8)>;

    fn new(settings: &(bool, usize, String)) -> Self {
        Self {
            line: 0,
            ranges: notes::md_highlight_ranges_doc(&settings.2),
            settings: settings.clone(),
        }
    }
    fn update(&mut self, new_settings: &(bool, usize, String)) {
        if self.settings != *new_settings {
            if self.settings.2 != new_settings.2 {
                self.ranges = notes::md_highlight_ranges_doc(&new_settings.2);
            }
            self.settings = new_settings.clone();
        }
    }
    fn change_line(&mut self, line: usize) { self.line = line; }
    fn highlight_line(&mut self, line: &str) -> Self::Iterator<'_> {
        let cur = self.line;
        self.line += 1;
        if self.settings.0 && cur != self.settings.1 && !line.is_empty() {
            return vec![(0..line.len(), 9u8)].into_iter();
        }
        self.ranges.get(cur).cloned().unwrap_or_default().into_iter()
    }
    fn current_line(&self) -> usize { self.line }
}

fn md_highlight_format(
    kind: &u8,
    theme: &Theme,
) -> iced::advanced::text::highlighter::Format<iced::Font> {
    use iced::advanced::text::highlighter::Format;
    let bold = iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::default() };
    // 1.0.38 不向字体系统要真斜体（中文无斜体面→黑块 tofu）；
    // 旧渲染面斜体以正体呈现，真斜体在画布合成。
    let italic = iced::Font::default();
    match kind {
        // 标题：粗体 + 主色
        1 => Format { color: Some(theme.extended_palette().primary.base.color), font: Some(bold) },
        // 粗体
        2 => Format { color: None, font: Some(bold) },
        // 斜体
        3 => Format { color: None, font: Some(italic) },
        // 行内代码/代码围栏：等宽 + 弱色
        4 => Format {
            color: Some(theme.extended_palette().background.strong.text),
            font: Some(iced::Font::MONOSPACE),
        },
        // 链接
        5 => Format { color: Some(iced::Color::from_rgb(0.05, 0.45, 0.75)), font: None },
        // 专注模式非当前行：整体变淡
        9 => Format { color: Some(iced::Color::from_rgba(0.55, 0.55, 0.55, 0.40)), font: None },
        // 标记（#、-、>、|、~~、== 等）：弱色
        _ => Format { color: Some(theme.extended_palette().background.strong.color), font: None },
    }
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

/// 1.0.20 版本比较：tag（可带 v 前缀）是否比当前版本新。
fn version_newer(tag: &str, current: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim().trim_start_matches('v').split(['.', '-'])
            .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0))
            .collect()
    }
    parts(tag) > parts(current)
}

/// 1.0.20 后台查 GitHub 最新 Release（只查不下载不安装；失败静默）。
/// 私有仓库未带 token 时 API 返回 404，状态栏保持原样；仓库公开后自动生效。
fn spawn_release_check(slot: Arc<std::sync::Mutex<Option<String>>>) {
    if cfg!(test) || std::env::var_os("HAPCD_NO_UPDATE_CHECK").is_some() {
        return;
    }
    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .user_agent(concat!("HapCD/", env!("CARGO_PKG_VERSION")))
            .build() { Ok(c) => c, Err(_) => return };
        if let Ok(resp) = client.get("https://api.github.com/repos/dardiao/HapCD/releases/latest").send() {
            if let Ok(v) = resp.json::<serde_json::Value>() {
                if let Some(tag) = v.get("tag_name").and_then(|t| t.as_str()) {
                    *slot.lock().unwrap() = Some(tag.to_string());
                }
            }
        }
    });
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    { let _ = std::process::Command::new("open").arg(url).spawn(); }
    #[cfg(target_os = "windows")]
    { let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn(); }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    { let _ = std::process::Command::new("xdg-open").arg(url).spawn(); }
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
    fn version_newer_compares_tags() {
        assert!(version_newer("v1.0.21", "1.0.20"));
        assert!(version_newer("v1.1.0", "1.0.20"));
        assert!(!version_newer("v1.0.20", "1.0.20"));
        assert!(!version_newer("v1.0.9", "1.0.20"));
    }

    #[test]
    fn keyword_notify_rate_limit_and_strip_ansi() {
        let now = std::time::Instant::now();
        assert!(keyword_notify_due(None, now));
        assert!(!keyword_notify_due(Some(now), now), "刚通知过不重复弹");
        assert!(!keyword_notify_due(
            Some(now - std::time::Duration::from_secs(9)),
            now
        ));
        assert!(keyword_notify_due(
            Some(now - std::time::Duration::from_secs(10)),
            now
        ));
        assert_eq!(strip_ansi("\u{1b}[31mERROR\u{1b}[0m plain\r\n"), "ERROR plain\n");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}after"), "after");
        assert_eq!(strip_ansi("no escapes"), "no escapes");
    }

    #[test]
    fn menu_item_capsule_only_on_hover() {
        // 0.15.3：右键菜单胶囊只在悬浮/按下出现，未悬浮透明无描边，
        // 浅/深主题同口径。
        for theme in [Theme::Light, Theme::Dark] {
            let idle = menu_item_style(&theme, button::Status::Active);
            assert_eq!(
                idle.background,
                Some(iced::Background::Color(iced::Color::TRANSPARENT))
            );
            assert_eq!(idle.border.width, 0.0);
            assert_eq!(idle.shadow, iced::Shadow::default());
            for status in [button::Status::Hovered, button::Status::Pressed] {
                let hover = menu_item_style(&theme, status);
                assert_eq!(
                    hover.background,
                    Some(iced::Background::Color(
                        theme.extended_palette().background.strong.color
                    ))
                );
                assert_eq!(hover.border.width, 0.0);
            }
        }
    }

    #[test]
    fn task_operation_dropdown_items_by_status() {
        // 0.16.8 操作下拉：菜单项随状态变，删除/彻底删除是危险项。
        assert_eq!(task_menu_items("下载中", false), vec![("暂停", false), ("取消", false), ("删除", true)]);
        assert_eq!(task_menu_items("已暂停", false), vec![("继续", false), ("删除", true)]);
        assert_eq!(task_menu_items("排队", false), vec![("继续", false), ("删除", true)]);
        assert_eq!(task_menu_items("失败", false), vec![("重试", false), ("删除", true)]);
        assert_eq!(task_menu_items("完成", false), vec![("定位", false), ("删除", true)]);
        assert_eq!(task_menu_items("完成", true), vec![("定位", false), ("恢复", false), ("彻底删除", true)]);
        // 开关/点外关闭状态机
        let mut app = App::new();
        let _ = app.update(Message::ToggleTaskMenu(7));
        assert_eq!(app.task_menu, Some(7));
        let _ = app.update(Message::ToggleTaskMenu(7));
        assert_eq!(app.task_menu, None);
        let _ = app.update(Message::ToggleTaskMenu(9));
        let _ = app.update(Message::TaskMenuClose);
        assert_eq!(app.task_menu, None);
        // 1.0.57 悬浮定位：开菜单记点击处光标，关菜单清位置。
        let _ = app.update(Message::TaskCursorMove(900.0, 300.0));
        let _ = app.update(Message::ToggleTaskMenu(7));
        assert_eq!(app.task_menu_pos, Some((900.0, 300.0)));
        let _ = app.update(Message::TaskMenuClose);
        assert_eq!(app.task_menu_pos, None);
    }

    #[test]
    fn top_bar_icon_capsule_only_on_hover() {
        // 0.15.5：顶栏纯图标键（侧栏开关/>_ 新建/rail 设置与主题）
        // 走 nav_style(false)：静止透明、悬浮弱底胶囊，与右端文件
        // 夹键一致；未选中会话标签容器静止透明无描边，选中保留胶囊。
        for theme in [Theme::Light, Theme::Dark] {
            let idle = nav_style(false)(&theme, button::Status::Active);
            assert_eq!(
                idle.background,
                Some(iced::Background::Color(iced::Color::TRANSPARENT))
            );
            assert_eq!(idle.border.width, 0.0);
            let hover = nav_style(false)(&theme, button::Status::Hovered);
            assert_eq!(
                hover.background,
                Some(iced::Background::Color(
                    theme.extended_palette().background.weak.color
                ))
            );
            let tab_idle = session_tab_style(false)(&theme);
            assert_eq!(
                tab_idle.background,
                Some(iced::Background::Color(iced::Color::TRANSPARENT))
            );
            assert_eq!(tab_idle.border.width, 0.0);
            let tab_active = session_tab_style(true)(&theme);
            // 1.0.25：选中标签弱底胶囊、无描边、无阴影块。
            assert_eq!(
                tab_active.background,
                Some(iced::Background::Color(
                    theme.extended_palette().background.weak.color
                ))
            );
            assert_eq!(tab_active.border.width, 0.0);
            assert_eq!(tab_active.shadow, iced::Shadow::default());
            assert_eq!(tab_idle.shadow, iced::Shadow::default());
            for status in [button::Status::Active, button::Status::Hovered] {
                assert_eq!(
                    session_tab_button_style(true)(&theme, status).shadow,
                    iced::Shadow::default()
                );
            }
            // >_ 默认定位键阴影保留（1.0.22）。
            assert!(top_add_style()(&theme, button::Status::Active).shadow.color.a > 0.0);
        }
    }

    #[test]
    fn notes_wps_full_editor_no_feishu_blocks() {
        // 1.0.28：全文单编辑器，飞书块件全删（源码级断言防回归）。
        let gui_src = include_str!("gui.rs");
        for gone in [concat!("Note", "BlockEdit"), concat!("Note", "BlockHover"),
                     concat!("Note", "Slash"), concat!("Note", "TableOp"),
                     concat!("note_block", "_editor"), concat!("notes_", "preview"),
                     concat!("hover_", "block"), concat!("block_", "menu")] {
            assert!(!gui_src.contains(gone), "飞书块件残留：{gone}");
        }
        assert!(gui_src.contains("fn notes_editor"));
        assert!(gui_src.contains("NoteEditorAction"));
        // 工具栏包裹作用于全文选区、插入到光标处。
        let mut app = App::new();
        app.notes.content = text_editor::Content::with_text("# 标题

第一段

第二段");
        app.notes.content.perform(text_editor::Action::SelectAll);
        assert!(app.notes.content.selection().unwrap().contains("第二段"));
        // 1.0.32 渲染面原地编辑：点段编辑、工具栏包裹段选区、
        // 插入落当前段之后，全程不进源码。
        let _ = app.update(Message::NoteRenderedClick(2));
        if let Some(edit) = &mut app.notes.rendered_edit {
            edit.content.perform(text_editor::Action::SelectAll);
        }
        app.notes_wrap_rendered("**", "**", "粗体");
        assert!(app.notes.content.text().contains("**第一段**"));
        assert!(!app.notes.source_mode);
        app.notes_insert_after_current("| 列1 | 列2 |");
        assert!(app.notes.content.text().contains("| 列1 | 列2 |"));
        app.notes_toolbar("undo");
        assert!(!app.notes.content.text().contains("| 列1 |"));
    }

    #[test]
    fn notes_clear_style_selection_paths() {
        // 1.0.36 WPS 清除样式：跨段整行选区、段内字符选区、
        // 无选区清当前行；选区底色只包文字宽。
        let mut app = App::new();
        app.notes.content = text_editor::Content::with_text(
            "## 标题 **粗**\n- [x] 任务 *斜*\n正文 [文](https://x)",
        );
        app.notes.rendered_sel = Some((0, 1));
        app.notes_toolbar("clear_style");
        assert_eq!(
            app.notes.content.text(),
            "标题 粗\n任务 斜\n正文 [文](https://x)"
        );
        // 段内选区优先于跨段选区
        app.notes.rendered_sel = Some((2, 2));
        let _ = app.update(Message::NoteRenderedClick(2));
        if let Some(edit) = &mut app.notes.rendered_edit {
            edit.content.perform(text_editor::Action::SelectAll);
        }
        app.notes_toolbar("clear_style");
        assert_eq!(app.notes.content.text(), "标题 粗\n任务 斜\n正文 文");
        // 无选区清当前行 + 撤销可恢复
        app.notes.rendered_sel = None;
        app.notes.rendered_edit = None;
        app.notes.content = text_editor::Content::with_text("> 引用 **粗**\n第二行");
        app.notes_toolbar("clear_style");
        assert_eq!(app.notes.content.text(), "引用 粗\n第二行");
        app.notes_toolbar("undo");
        assert_eq!(app.notes.content.text(), "> 引用 **粗**\n第二行");
        // 选区底色只包文字宽：ads 远小于整行、长段封顶内容宽
        assert!(note_sel_text_width("ads", 14.5) < 60.0);
        assert_eq!(note_sel_text_width(&"长".repeat(200), 14.5), 728.0);
        assert_eq!(note_split_block_prefix("## 标题"), ("## ", "标题"));
        assert_eq!(note_split_block_prefix("- [x] 任务"), ("- [x] ", "任务"));
        assert_eq!(note_split_block_prefix("正文"), ("", "正文"));
        // 跨段选区点高亮：黄底标记恰好包选中行正文、保留块标记
        app.notes.source_mode = false;
        app.notes.content = text_editor::Content::with_text("ads\n- 项目\n未选行");
        app.notes.rendered_sel = Some((0, 1));
        app.notes_toolbar("highlight");
        assert_eq!(app.notes.content.text(), "==ads==\n- ==项目==\n未选行");
        // 画布打字/IME/退格/清除样式（字符选区）
        app.notes.source_mode = false;
        app.notes.content = text_editor::Content::with_text("**粗体** ads");
        app.notes.canvas_focused = true;
        app.notes.canvas_anchor = Some(0);
        app.notes.canvas_cursor = 10;
        app.notes_toolbar("clear_style");
        assert_eq!(app.notes.content.text(), "粗体 ads");
        app.notes.canvas_anchor = None;
        app.notes.canvas_cursor = app.notes.content.text().len();
        let _ = app.update(Message::NoteCanvasCommit("中文".into()));
        assert!(app.notes.content.text().ends_with("ads中文"));
        let _ = app.update(Message::NoteCanvasKey(
            keyboard::Key::Named(keyboard::key::Named::Backspace),
            keyboard::Modifiers::empty(), None));
        assert!(app.notes.content.text().ends_with("ads中"));
        // 源码面工具栏动作被拦截
        app.notes.source_mode = true;
        app.notes.rendered_sel = Some((0, 0));
        let _ = app.update(Message::NoteToolbar("clear_style"));
        assert_eq!(app.notes.content.text(), "粗体 ads中");
    }

    #[test]
    fn notes_scroll_edge_and_middle_velocity() {
        // 1.0.31：拖选进视口上下 48px 边缘带才自动滚动；
        // 中键速度死区 8px、封顶 40px/tick。
        assert_eq!(note_edge_dir(500.0, 0.0, 600.0), 0);
        assert_eq!(note_edge_dir(580.0, 0.0, 600.0), 1);
        assert_eq!(note_edge_dir(620.0, 100.0, 600.0), 0);
        assert_eq!(note_edge_dir(120.0, 100.0, 600.0), -1);
        assert_eq!(note_edge_dir(580.0, 0.0, 0.0), 0);
        assert_eq!(note_middle_velocity(105.0, 100.0), 0.0);
        assert!(note_middle_velocity(200.0, 100.0) > 0.0);
        assert_eq!(note_middle_velocity(1000.0, 100.0), 40.0);
        assert_eq!(note_middle_velocity(-1000.0, 100.0), -40.0);
        // 滚轮 Action::Scroll 必须转交外层 scrollable（源码级钉住）。
        let gui_src = include_str!("gui.rs");
        assert!(gui_src.contains(concat!("note-", "scroll")));
        assert!(gui_src.contains(concat!("Action::Scroll", " { lines }")));
    }

    #[test]
    fn notes_rendered_drag_expand_and_click_suppress() {
        // 1.0.33：渲染面拖选跨段扩段、选区延续；拖选松手后
        // 段点击被抑制（不误切段丢选区）。
        let mut app = App::new();
        app.notes.content = text_editor::Content::with_text("第一段\n第二段\n第三段");
        let _ = app.update(Message::NoteRenderedClick(0));
        assert!(app.notes_expand_rendered_edit(1, 1));
        let edit = app.notes.rendered_edit.as_ref().unwrap();
        assert_eq!((edit.line, edit.span), (0, 2));
        assert!(edit.content.text().contains("第二段"));
        assert!(app.notes_expand_rendered_edit(1, 1));
        assert!(!app.notes_expand_rendered_edit(1, 1), "到底不再扩");
        // 向上扩：从第二段起选往上并入第一段。
        let _ = app.update(Message::NoteRenderedClick(1));
        assert!(app.notes_expand_rendered_edit(-1, 1));
        let edit = app.notes.rendered_edit.as_ref().unwrap();
        assert_eq!((edit.line, edit.span), (0, 2));
        // 选区层行映射与选区原文。
        let offs = note_line_offsets("第一段\n第二段\n第三段");
        assert_eq!(note_line_at_offsets(&offs, 0.0), 0);
        assert_eq!(note_line_at_offsets(&offs, 40.0), 1);
        assert_eq!(note_line_at_offsets(&offs, 9999.0), 2);
        app.notes.rendered_sel = Some((2, 0));
        assert_eq!(app.notes_rendered_sel_text().unwrap(), "第一段\n第二段\n第三段");
        app.notes.rendered_sel = None;
        // 拖选松手抑制点击切换。
        app.notes.suppress_rendered_click_until =
            Some(Instant::now() + Duration::from_millis(400));
        let _ = app.update(Message::NoteRenderedClick(2));
        assert_eq!(app.notes.rendered_edit.as_ref().unwrap().line, 0,
            "拖选后点击不应切段");
    }

    #[test]
    fn notes_drag_symmetric_window_and_geom_cache() {
        // 1.0.34：拖动判定四方向对称（单行横拖也算拖动）；
        // 几何偏移二分与窗口化占位总高守恒；一次扩多行。
        assert!(note_drag_exceeded(30.0, 1.0), "左→右横拖");
        assert!(note_drag_exceeded(-30.0, -1.0), "右→左横拖");
        assert!(note_drag_exceeded(1.0, 30.0));
        assert!(note_drag_exceeded(-1.0, -30.0));
        assert!(!note_drag_exceeded(2.0, 2.0), "微动不算拖");
        let text = (0..200).map(|i| format!("第{i}段文字")).collect::<Vec<_>>().join("\n");
        let offs = note_line_offsets(&text);
        assert_eq!(offs.len(), 201);
        for y in [0.0f32, 100.0, 999.0, 3000.0, 1e6] {
            let line = note_line_at_offsets(&offs, y);
            assert!(line < 200);
            if y < *offs.last().unwrap() {
                assert!(offs[line] <= y && y < offs[line + 1]);
            }
        }
        let (start, end, top, bottom) = note_visible_window(&offs, 2000.0, 700.0, 900.0);
        assert!(start > 0 && end < 200 && end > start);
        assert!((top + (offs[end] - offs[start]) + bottom - offs[200]).abs() < 0.01,
            "窗口+占位总高守恒");
        assert_eq!(note_visible_window(&offs, 0.0, 0.0, 900.0), (0, 200, 0.0, 0.0));
        // 单行内左上→右下横拖：选区保留不被松手清除。
        let mut app = App::new();
        app.page = Page::Notes;
        app.notes.content = text_editor::Content::with_text("第一段\n第二段\n第三段");
        app.notes.viewport_y = 100.0;
        app.notes.viewport_h = 600.0;
        app.notes.mouse_x = 200.0;
        app.notes.mouse_y = 140.0;
        let _ = app.update(Message::NoteMouseLeftPress);
        let _ = app.update(Message::NoteMouseMove(500.0, 143.0));
        assert!(app.notes.press_dragged, "横拖应判定为拖动");
        let _ = app.update(Message::NoteMouseLeftRelease);
        // 1.0.36 画布接管拖选：旧整行选区层不再起拖，字符选区
        // 由 NoteCanvasPress/Drag 维护（见画布测试）。
        assert!(app.notes.rendered_sel.is_none(), "旧选区层不再起拖");
        let _ = app.update(Message::NoteCanvasPress {
            offset: 0, clicks: 1, shift: false,
            x: 40.0, y: 40.0, bounds: (0.0, 100.0, 900.0),
        });
        let _ = app.update(Message::NoteCanvasDrag {
            offset: 9, bounds: (0.0, 100.0, 900.0),
        });
        let _ = app.update(Message::NoteCanvasRelease);
        assert_eq!(app.notes_canvas_sel(), (0, 9), "画布横拖选区不失录");
        // 一次扩多行。
        let _ = app.update(Message::NoteRenderedClick(0));
        // 点击可能被拖选抑制窗挡住，清掉再点。
        app.notes.suppress_rendered_click_until = None;
        let _ = app.update(Message::NoteRenderedClick(0));
        assert!(app.notes_expand_rendered_edit(1, 2));
        assert_eq!(app.notes.rendered_edit.as_ref().unwrap().span, 3);
    }

    #[test]
    fn notes_source_mode_toolbar_disabled() {
        // 1.0.32 WPS：源码面工具栏禁用（处理层拦截），查找不受影响；
        // 渲染面工具栏照常生效并切源码。
        let mut app = App::new();
        app.notes.content = text_editor::Content::with_text("正文");
        app.notes.content.perform(text_editor::Action::SelectAll);
        app.notes.source_mode = true;
        let _ = app.update(Message::NoteToolbar("bold"));
        assert_eq!(app.notes.content.text(), "正文", "源码面粗体应被拦截");
        let _ = app.update(Message::NoteStyle("H1".to_string()));
        assert_eq!(app.notes.content.text(), "正文", "源码面样式应被拦截");
        let _ = app.update(Message::NoteInsertToggle);
        assert!(!app.notes.insert_open, "源码面插入菜单不应打开");
        let _ = app.update(Message::NoteFindToggle);
        assert!(app.notes.find_open, "源码面查找可用");
        app.notes.source_mode = false;
        // 渲染面点段原地编辑（不进源码），工具栏作用于段选区。
        let _ = app.update(Message::NoteRenderedClick(0));
        assert!(!app.notes.source_mode, "点段不进源码");
        assert!(app.notes.rendered_edit.is_some());
        if let Some(edit) = &mut app.notes.rendered_edit {
            edit.content.perform(text_editor::Action::SelectAll);
        }
        let _ = app.update(Message::NoteToolbar("bold"));
        assert_eq!(app.notes.content.text(), "**正文**");
        assert!(!app.notes.source_mode, "渲染面工具栏不进源码");
        // 段内打字实时同步全文。
        let _ = app.update(Message::NoteRenderedEditAction(
            text_editor::Action::Edit(text_editor::Edit::Paste("新".to_string().into()))));
        assert!(app.notes.content.text().contains("新"));
        // 置灰样式：文字半透明、无底色。
        let style = note_toolbar_disabled_style(&Theme::Dark, button::Status::Disabled);
        assert!(style.text_color.a < 0.5);
    }

    #[test]
    fn notes_popups_close_on_outside_click_and_italic_no_tofu() {
        // 1.0.38 插入/字数弹窗遮罩点外发同一 Toggle 关闭（遮罩
        // 仅在打开时存在，点外任意处即关，不必再点触发键）。
        let mut app = App::new();
        app.page = Page::Notes;
        let _ = app.update(Message::NoteInsertToggle);
        assert!(app.notes.insert_open);
        let _ = app.update(Message::NoteInsertToggle);
        assert!(!app.notes.insert_open, "点弹窗外关闭插入菜单");
        let _ = app.update(Message::NoteWordPopup);
        assert!(app.notes.word_popup);
        let _ = app.update(Message::NoteWordPopup);
        assert!(!app.notes.word_popup, "点弹窗外关闭字数统计");
        // 斜体排版不请求真斜体字面：中英文混排字形齐全、字宽
        // 为正（黑块 tofu 时字形缺失/宽度异常），样式标记保留
        // 供画布合成斜体。
        let lay = note_canvas::layout("*macOS 拖进应用程序 dmg*", 700.0);
        let glyphs: Vec<_> = lay.rows.iter().flat_map(|r| &r.glyphs).collect();
        assert!(!glyphs.is_empty());
        assert!(glyphs.iter().all(|g| g.w > 0.0), "斜体字形宽度正常");
        assert!(glyphs.iter().any(|g| g.style.italic), "斜体样式保留");
        assert!(lay.rows.iter().any(|r| r.display.contains("拖进应用程序")),
            "中文内容完整排版");
    }

    #[test]
    fn window_settings_carries_logo_icon() {
        // 0.8.11：窗口设置必须带 logo 图标，Windows 标题栏左上角和
        // 任务栏按钮才显示 HapCD 图标而不是默认图标。
        assert!(window_settings().icon.is_some());
    }

    #[test]
    fn versions_agree_everywhere() {
        // 版本号必须一致：Cargo.toml（CARGO_PKG_VERSION）、engine 的
        // DEFAULT_UA、extension/manifest.json、Cargo.lock、iss 与
        // README「当前最新版」。1.0.0 起 README 不放更新日志（历史在
        // CHANGELOG.md），这条测试钉住各处，漏改任何一处都红。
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
        let iss = include_str!("../packaging/windows/hapcd.iss");
        assert!(
            iss.contains(&format!("#define MyAppVersion \"{version}\"")),
            "hapcd.iss 版本与 Cargo.toml 不一致"
        );
        let readme = include_str!("../README.md");
        assert!(
            readme.contains(&format!("当前最新版：v{version}")),
            "README 应说明当前最新版 v{version}"
        );
        assert!(
            !readme.contains("## 版本历史"),
            "README 不直接放更新日志，历史记录在 CHANGELOG.md"
        );
        // 1.0.1 起本体 MIT：LICENSE 必须在仓库根且与 Cargo.toml
        // license = "MIT" 对齐，README 许可一节链接它。
        let license = include_str!("../LICENSE");
        assert!(license.starts_with("MIT License"), "LICENSE 应为 MIT 全文");
        assert!(
            license.contains("Copyright (c) 2026 Hap Series Inc."),
            "LICENSE 版权持有人应为 Hap Series Inc."
        );
        assert!(readme.contains("[MIT 许可](LICENSE)"), "README 应链接 LICENSE");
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
    fn auto_link_kind_detects_video_direct_probe() {
        // 1.0.49：视频页面走 yt-dlp、文件后缀直接下载、其余探测
        assert_eq!(auto_link_kind("https://www.youtube.com/watch?v=x"), (true, false));
        assert_eq!(auto_link_kind("https://www.bilibili.com/video/BV1"), (true, false));
        assert_eq!(auto_link_kind("https://vimeo.com/123"), (true, false));
        assert_eq!(auto_link_kind("https://example.com/a.mp4?x=1"), (false, true));
        assert_eq!(auto_link_kind("https://example.com/file.ZIP"), (false, true));
        assert_eq!(auto_link_kind("https://example.com/page"), (false, false));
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
            "".to_string(),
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
        app2.term_remember_host("".to_string(), "43.108.96.51".to_string(), 22, "root".to_string(), "".to_string());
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
        app2.term_remember_host("".to_string(), "127.0.0.1".to_string(), 1, "root".to_string(), "".to_string());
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
        // 工具条只显示短状态“连接失败”，不把整句错误信息塞进工具条（否则按钮被挤出右边界）。
        assert_eq!(
            app.term_session_state_short(app.term.sessions.get(id1).unwrap()),
            "连接失败"
        );
        // 运行中是默认态，标签短状态为空（0.10.7）。
        assert_eq!(
            app.term_session_state_short(app.term.sessions.get(local_id).unwrap()),
            ""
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
        assert_eq!(app.term_area_size(), Size::new(708.0, 675.0));
        assert_eq!(app.term_size(), (76, 31)); // 1.0.7 画布内边距扣 16px
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 9.0 <= 708.0, "格子总宽不能超过画布实际宽度");
        // 更宽的窗口也一样：1600×900 → 宽 1280 → 164 列，804/16.9=47 行。
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        assert_eq!(wide.term_area_size(), Size::new(1284.0, 807.0));
        assert_eq!(wide.term_size(), (140, 37));
    }

    #[test]
    fn bogus_tiny_resize_ignored_and_focus_schedules_redraw_frames() {
        // 1.0.47: Windows minimize/occlusion restore can report a
        // bogus tiny size first; accepting it shrinks the grid to a
        // few cols and reflows the prompt to its tail. Focus regain
        // must schedule repaint frames without touching PTY size.
        let mut app = App::new();
        let before = app.term.window_size;
        let _ = app.update(Message::TermResize(Size::new(160.0, 28.0)));
        assert_eq!(app.term.window_size, before);
        let _ = app.update(Message::WindowFocusRegained);
        assert_eq!(app.term.focus_redraw_frames, 12);
        let _ = app.update(Message::TermTick);
        assert_eq!(app.term.focus_redraw_frames, 11);
    }

    #[test]
    fn term_area_size_collapsed_sidebar_gives_canvas_the_width_back() {
        // 0.6.0 收起态：主机边栏 220px 不扣，画布占满腾出来的宽度。
        // 1024×768：宽 1024-60-32-8=924 → 924/7.8=118 列，行数不变 39 行；
        // 1600×900：宽 1600-60-32-8=1500 → 1500/7.8=192 列，47 行。
        // 0.8.0：高度公式同展开态（窗口高 − 96）：672 / 804px，行数不变。
        let mut app = App::new();
        app.sidebar_collapsed = true;
        assert_eq!(app.term_area_size(), Size::new(940.0, 675.0));
        assert_eq!(app.term_size(), (102, 31));
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 9.0 <= 940.0, "格子总宽不能超过画布实际宽度");
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        wide.sidebar_collapsed = true;
        assert_eq!(wide.term_area_size(), Size::new(1516.0, 807.0));
        assert_eq!(wide.term_size(), (166, 37));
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
        app.page = Page::Terminal;
        assert_eq!(app.tool(), Tool::Terminal);
        app.term.sftp_panel_open = true;
        assert_eq!(app.tool(), Tool::Terminal);
        app.page = Page::Notes;
        assert_eq!(app.tool(), Tool::Notes);
        app.page = Page::Keychain;
        assert_eq!(app.tool(), Tool::Keychain);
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
        for page in [Page::Tasks, Page::Telegram, Page::Terminal] {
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
        assert_eq!(app.term_size(), (76, 31)); // 1.0.7 画布内边距扣 16px
        let _ = app.update(Message::ToggleSidebar);
        assert!(app.sidebar_collapsed);
        assert_eq!(app.store.auth.sidebar_collapsed, Some(true));
        assert_eq!(app.term_size(), (102, 31));
        let _ = app.update(Message::ToggleSidebar);
        assert!(!app.sidebar_collapsed);
        assert_eq!(app.store.auth.sidebar_collapsed, Some(false));
        assert_eq!(app.term_size(), (76, 31)); // 1.0.7 画布内边距扣 16px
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
                ("外观", vec!["常规", "主题", "字体"]),
                ("下载", vec!["通用", "通知", "浏览器扩展", "高级"]),
                (
                    "终端",
                    vec![
                        "外观",
                        "回滚与日志",
                        "复制与粘贴",
                        "输入辅助",
                        "危险操作确认",
                        "界面与按键",
                        "系统通知",
                        "本地终端",
                    ]
                ),
                ("SFTP", vec!["文件传输", "远程文件编辑器"]),
                ("笔记", vec!["笔记"]),
                ("关键字高亮", vec!["常规", "预览", "规则"]),
            ]
        );
        assert_eq!(SettingsPage::AppearanceTheme.title(), "外观 · 主题");
        assert_eq!(SettingsPage::KeywordRules.title(), "关键字高亮 · 规则");
        // 0.14.1：扩展嗅探整页迁入设置·下载，子项名与页头一致。
        assert_eq!(SettingsPage::DownloadPlugins.title(), "下载 · 浏览器扩展");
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
        let _ = app.update(Message::SetThemeMode("light".to_string()));
        let _ = app.update(Message::SetUiFontSize(16.0));
        // 列表密度三档（0.16.10 去掉重复紧凑开关）。
        let _ = app.update(Message::SetDensity("compact".to_string()));
        assert_eq!(app.store.auth.density, "compact");
        let _ = app.update(Message::SetDensity("standard".to_string()));
        assert_eq!(app.store.auth.density, "standard");
        let _ = app.update(Message::SetTermTheme(true, "tokyo-night".to_string()));
        let _ = app.update(Message::SetTermTheme(false, "solarized-light".to_string()));
        let _ = app.update(Message::SetTermFontFamily("Menlo".to_string()));
        let _ = app.update(Message::SetTermFontSize(15.0));
        app.settings_draft.keyword_rules.clear(); // 0.15.0 默认播种 11 条，本测从空表起
        let _ = app.update(Message::KeywordAdd);
        let _ = app.update(Message::KeywordText(0, "ERROR".to_string()));
        let _ = app.update(Message::KeywordColor(0, "#FF8800".to_string()));
        let _ = app.update(Message::SetSftpShowHidden(false));
        let auth = &app.store.auth;
        assert_eq!(auth.theme, "light");
        assert_eq!(auth.ui_font_size, 16.0);
        assert_eq!(auth.term_theme_dark, "tokyo-night");
        assert_eq!(auth.term_theme_light, "solarized-light");
        assert_eq!(auth.term_font_family, "Menlo");
        assert_eq!(app.term_font_size(), 15.0);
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
        app.settings_draft.keyword_rules.clear(); // 0.15.0 默认播种 11 条，本测从空表起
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
    fn keyword_drag_target_and_reorder_math() {
        // 位移折算：半行内不动，过半行进一位，钳到两端。
        assert_eq!(keyword_drag_target(2, 0.0, 5), 2);
        assert_eq!(keyword_drag_target(2, 20.0, 5), 2);
        assert_eq!(keyword_drag_target(2, 22.0, 5), 3);
        assert_eq!(keyword_drag_target(2, -22.0, 5), 1);
        assert_eq!(keyword_drag_target(2, 1000.0, 5), 4);
        assert_eq!(keyword_drag_target(2, -1000.0, 5), 0);
        assert_eq!(keyword_drag_target(0, 100.0, 0), 0);
        // 挪位：下拖/上拖其余顺移，同位与越界不动。
        let mut v = vec!["a", "b", "c", "d"];
        keyword_reorder(&mut v, 0, 2);
        assert_eq!(v, ["b", "c", "a", "d"]);
        keyword_reorder(&mut v, 3, 1);
        assert_eq!(v, ["b", "d", "c", "a"]);
        keyword_reorder(&mut v, 1, 1);
        keyword_reorder(&mut v, 9, 0);
        assert_eq!(v, ["b", "d", "c", "a"]);
    }

    #[test]
    fn keyword_drag_commit_and_esc_cancel() {
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-keyword-drag-test-{}-{}",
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
        app.settings_draft.keyword_rules.clear();
        for kw in ["AAA", "BBB", "CCC"] {
            let _ = app.update(Message::KeywordAdd);
            let i = app.settings_draft.keyword_rules.len() - 1;
            let _ = app.update(Message::KeywordText(i, kw.to_string()));
        }
        let order = |app: &App| {
            app.settings_draft
                .keyword_rules
                .iter()
                .map(|r| r.keyword.clone())
                .collect::<Vec<_>>()
        };
        // 抓第 0 行下拖两行松手：AAA 落到末位并同步 store。
        let _ = app.update(Message::KeywordDragMove(100.0));
        let _ = app.update(Message::KeywordHandleEnter(Some(0)));
        let _ = app.update(Message::KeywordPress);
        let _ = app.update(Message::KeywordDragMove(100.0 + KEYWORD_ROW_PITCH * 2.0));
        let _ = app.update(Message::KeywordDragEnd);
        assert_eq!(order(&app), ["BBB", "CCC", "AAA"]);
        assert_eq!(app.store.auth.keyword_rules[2].keyword, "AAA");
        assert!(app.keyword_drag.is_none());
        // 拖拽中 Esc 取消：顺序不变。
        let _ = app.update(Message::KeywordDragMove(200.0));
        let _ = app.update(Message::KeywordHandleEnter(Some(2)));
        let _ = app.update(Message::KeywordPress);
        let _ = app.update(Message::KeywordDragMove(200.0 - KEYWORD_ROW_PITCH * 2.0));
        let _ = app.update(Message::TermKey(
            keyboard::Key::Named(keyboard::key::Named::Escape),
            keyboard::Modifiers::empty(),
            keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        ));
        assert!(app.keyword_drag.is_none());
        assert_eq!(order(&app), ["BBB", "CCC", "AAA"]);
    }

    #[test]
    fn sftp_hidden_filter_and_font_clamps() {
        assert!(sftp_entry_visible(".ssh", true));
        assert!(!sftp_entry_visible(".ssh", false));
        assert!(sftp_entry_visible("notes.txt", false));
        assert_eq!(clamp_term_font_size(13.0), 13.0);
        assert_eq!(clamp_term_font_size(100.0), 32.0);
        assert_eq!(clamp_term_font_size(0.0), 15.0);
        assert_eq!(clamp_term_font_size(f32::NAN), 15.0);
        assert_eq!(settings_font_scale(14.0), 1.0);
        assert_eq!(settings_font_scale(28.0), 18.0 / 14.0);
        assert_eq!(settings_font_scale(f32::NAN), 15.0 / 14.0);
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
        // ⌘J 已去除（0.11.1：不捕获、不动作）、⌘1-4 按 rail 顺序
        // 切工具（1.0.6 重排）、⌘N 开新建下载。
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
        // ⌘J（0.11.1 已去除底部面板与快捷键）：按了不动作、
        // 不切页、不开任何覆盖层。
        let page_before = app.page;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("j".into()),
            cmd,
            Physical::Code(Code::KeyJ),
        ));
        assert_eq!(app.page, page_before);
        assert!(!app.palette_open && !app.show_create && !app.show_shortcuts);
        // rail：⌘2 笔记、⌘3 钥匙串、⌘4 回下载（⌘5 文件面板另测）。
        for (ch, code, page) in [
            ("2", Code::Digit2, Page::Notes),
            ("3", Code::Digit3, Page::Keychain),
            ("4", Code::Digit4, Page::Tasks),
        ] {
            let _ = app.update(Message::TermKey(
                keyboard::Key::Character(ch.into()),
                cmd,
                Physical::Code(code),
            ));
            assert_eq!(app.page, page);
        }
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
        // 0.16.10 三档拉开：标准 8/5/6，紧凑/宽松与标准差一截；单调递增。
        let std_m = density_metrics(Density::Standard);
        assert_eq!(std_m.row_pad_y, 8.0);
        assert_eq!(std_m.list_spacing, 5.0);
        assert_eq!(std_m.item_pad_y, 6.0);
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
    fn context_menu_dismissal_transitions() {
        // 0.13.1：右键菜单各关闭路径的状态迁移（背景点击消息、
        // 条目动作、切会话）。Esc/滚动在画布事件分支清同一字段。
        let mut app = App::new();
        app.term.context_menu = Some((10.0, 10.0));
        let _ = app.update(Message::TermContextClose);
        assert!(app.term.context_menu.is_none());
        app.term.context_menu = Some((10.0, 10.0));
        let _ = app.update(Message::TermContextAction("clear"));
        assert!(app.term.context_menu.is_none());
        app.term.context_menu = Some((10.0, 10.0));
        let _ = app.update(Message::TermSessionSwitch(999_999));
        assert!(app.term.context_menu.is_none());
    }


    #[test]
    fn context_menu_stays_open_while_mouse_moves() {
        // 0.14.0 回归：右键开菜单后鼠标移动/右键松开不许关
        // （0.13.1 后用户报「菜单一出现就丢失」）；左键点画布才关。
        let mut app = App::new();
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::ContextMenu {
            x: 30.0,
            y: 40.0,
        }));
        assert_eq!(app.term.context_menu, Some((30.0, 40.0)));
        for kind in [MouseKind::Move, MouseKind::Drag, MouseKind::Release] {
            let _ = app.update(Message::TermCanvas(TermCanvasEvent::Mouse {
                kind,
                col: 5,
                row: 5,
                button: if kind == MouseKind::Release {
                    MouseButton::Right
                } else {
                    MouseButton::None
                },
                modifiers: keyboard::Modifiers::empty(),
                clicks: 0,
                auto_copy: false,
            }));
            assert!(app.term.context_menu.is_some(), "{kind:?} 不许关菜单");
        }
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Mouse {
            kind: MouseKind::Press,
            col: 5,
            row: 5,
            button: MouseButton::Left,
            modifiers: keyboard::Modifiers::empty(),
            clicks: 1,
            auto_copy: false,
        }));
        assert!(app.term.context_menu.is_none(), "左键点菜单外关闭");
    }

    #[test]
    fn terminal_focus_recovers_after_menu_and_recording() {
        // 0.14.2 回归（用户 2026-12-25 报）：录制停止后终端假死
        // ——空心光标、右键无反应、打不了字。根因 accept_input
        // 含 focused，失焦后画布连鼠标都不收，点不回焦点；
        // 菜单动作后也不还焦点。现：失焦时画布仍收鼠标，点
        // 画布/右键/菜单动作/关菜单/文件面板开关/确认弹窗后
        // 焦点都回终端，输入判定 Forward。
        let _guard = crate::yt::lock_test_home();
        let home = std::env::temp_dir().join(format!(
            "hapcd-0142-focus-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        let mut app = App::new();
        app.page = Page::Terminal;
        let _ = app.update(Message::TermNewLocal);
        assert!(app.term.sessions.active_id.is_some());
        let forward = |app: &App| {
            term_input_decision(
                app.page == Page::Terminal,
                app.overlay_open(),
                app.term.focused,
            ) == TermInputDecision::Forward
        };
        // 失焦后画布仍接受鼠标事件（点得回来）。
        app.term.focused = false;
        assert!(app.term_accept_input(), "失焦不许挡住点画布 refocus");
        assert!(!forward(&app));
        // 点画布 refocus。
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::Mouse {
            kind: MouseKind::Press,
            col: 1,
            row: 1,
            button: MouseButton::Left,
            modifiers: keyboard::Modifiers::empty(),
            clicks: 1,
            auto_copy: false,
        }));
        assert!(app.term.focused && forward(&app), "点画布后能打字");
        // 失焦后右键：菜单打开且聚焦。
        app.term.focused = false;
        let _ = app.update(Message::TermCanvas(TermCanvasEvent::ContextMenu {
            x: 10.0,
            y: 10.0,
        }));
        assert!(app.term.context_menu.is_some());
        assert!(app.term.focused, "右键开菜单先聚焦");
        // 模拟点右边缘录制键时画布先失焦，再走录制开始/停止：
        // 两次动作后焦点都在终端、菜单都关。
        for round in 0..2 {
            app.term.focused = false;
            app.term.context_menu = Some((10.0, 10.0));
            let _ = app.update(Message::TermRecordToggle);
            assert!(app.term.context_menu.is_none());
            assert!(
                app.term.focused && forward(&app),
                "录制{}后焦点回终端",
                if round == 0 { "开始" } else { "停止" }
            );
        }
        assert!(app.term.recordings.is_empty(), "第二下已停止录制");
        // 其余菜单动作同样还焦点。
        for action in ["copy", "select_all", "clear"] {
            app.term.focused = false;
            app.term.context_menu = Some((10.0, 10.0));
            let _ = app.update(Message::TermContextAction(action));
            assert!(app.term.focused, "菜单动作 {action} 后焦点回终端");
        }
        // 点菜单外关闭 refocus。
        app.term.focused = false;
        app.term.context_menu = Some((10.0, 10.0));
        let _ = app.update(Message::TermContextClose);
        assert!(app.term.context_menu.is_none() && app.term.focused);
        // 文件面板开关 refocus。
        app.term.focused = false;
        let _ = app.update(Message::FilesToggle);
        assert!(app.term.focused, "文件面板开关后焦点回终端");
        let _ = app.update(Message::FilesToggle);
        // 确认弹窗取消 refocus。
        app.term.focused = false;
        app.term.confirm = Some(TermConfirm::MultilinePaste("a\nb".to_string()));
        let _ = app.update(Message::TermConfirmNo);
        assert!(app.term.confirm.is_none() && app.term.focused);
        // 查找条关闭 refocus（既有路径，防回归）。
        let _ = app.update(Message::TermFindOpen);
        app.term.focused = false;
        let _ = app.update(Message::TermFindClose);
        assert!(app.term.focused);
        // 撰写窗格关闭 refocus（既有路径，防回归）。
        let _ = app.update(Message::ComposeToggle);
        assert!(app.term.compose.open);
        app.term.focused = false;
        let _ = app.update(Message::ComposeToggle);
        assert!(!app.term.compose.open && app.term.focused);
        // 覆盖层关闭 refocus。
        app.palette_open = true;
        app.term.focused = false;
        let _ = app.update(Message::PaletteClose);
        assert!(app.term.focused);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn term_find_and_compose_and_files_panel() {
        let _guard = crate::yt::lock_test_home();
        let home = std::env::temp_dir().join(format!(
            "hapcd-0140-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("sub")).unwrap();
        std::fs::write(home.join("a.txt"), b"hello").unwrap();
        std::fs::write(home.join(".hidden"), b"x").unwrap();
        std::env::set_var("HOME", &home);
        let mut app = App::new();
        app.page = Page::Terminal;
        let _ = app.update(Message::TermNewLocal);
        // 喂输出后查找。
        if let Some(session) = app.term.sessions.active() {
            session.feed_output(b"alpha beta\r\ngamma ALPHA\r\n");
        }
        let _ = app.update(Message::TermFindOpen);
        let _ = app.update(Message::TermFindInput("alpha".to_string()));
        let find = app.term.find.as_ref().expect("find open");
        assert_eq!(find.matches.len(), 2);
        assert_eq!(find.current, Some(0));
        let _ = app.update(Message::TermFindStep(true));
        assert_eq!(app.term.find.as_ref().unwrap().current, Some(1));
        let _ = app.update(Message::TermFindStep(true));
        assert_eq!(app.term.find.as_ref().unwrap().current, Some(0), "环绕");
        let _ = app.update(Message::TermFindClose);
        assert!(app.term.find.is_none());
        // 撰写窗格：发送进历史、↑ 翻回。
        let _ = app.update(Message::ComposeToggle);
        assert!(app.term.compose.open && app.term.compose.focused);
        app.term.compose.content = text_editor::Content::with_text("echo hi");
        let _ = app.update(Message::ComposeEnterKey(false));
        assert_eq!(app.term.compose.content.text(), "");
        assert_eq!(app.term.compose.history.last().map(|s| s.as_str()), Some("echo hi"));
        let _ = app.update(Message::ComposeHistoryKey(true));
        assert_eq!(app.term.compose.content.text(), "echo hi");
        // ⇧Enter 换行不发送。
        let _ = app.update(Message::ComposeEnterKey(true));
        assert!(app.term.compose.content.text().contains('\n'));
        let _ = app.update(Message::ComposeToggle);
        // 文件面板（本地）：列目录、隐藏计数、新建/改名/删除。
        app.term.files.local_dir = home.clone();
        let _ = app.update(Message::FilesToggle);
        assert!(app.store.auth.files_panel_open);
        let names: Vec<&str> = app
            .term
            .files
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(names.contains(&"sub") && names.contains(&"a.txt"));
        // sftp_show_hidden 默认开：隐藏文件也显示、计数 0。
        if app.store.auth.sftp_show_hidden {
            assert!(names.contains(&".hidden"));
            assert_eq!(app.term.files.hidden_count, 0);
        }
        let _ = app.update(Message::FilesShowHidden(false));
        // .hidden + 撰写历史落盘建的 .hapcd。
        assert!(app.term.files.hidden_count >= 1);
        assert!(!app.term.files.entries.iter().any(|e| e.name == ".hidden"));
        let _ = app.update(Message::FilesNewKind(Some(false)));
        let _ = app.update(Message::FilesNewName("new.txt".to_string()));
        let _ = app.update(Message::FilesNewSubmit);
        assert!(home.join("new.txt").exists());
        let idx = app
            .term
            .files
            .entries
            .iter()
            .position(|e| e.name == "new.txt")
            .unwrap();
        let _ = app.update(Message::FilesCtx(idx));
        let _ = app.update(Message::FilesCtxAction("rename"));
        let _ = app.update(Message::FilesRenameText("renamed.txt".to_string()));
        let _ = app.update(Message::FilesRenameSubmit);
        assert!(home.join("renamed.txt").exists());
        let idx = app
            .term
            .files
            .entries
            .iter()
            .position(|e| e.name == "renamed.txt")
            .unwrap();
        let _ = app.update(Message::FilesCtx(idx));
        let _ = app.update(Message::FilesCtxAction("delete"));
        let _ = app.update(Message::FilesDeleteConfirm);
        assert!(!home.join("renamed.txt").exists());
        // 目录跟随：session_cwd 指向 sub 后 follow 切过去。
        let id = app.term.sessions.active_id.unwrap();
        app.term.session_cwd.insert(id, home.join("sub").display().to_string());
        let _ = app.update(Message::FilesFollow(true));
        assert_eq!(app.term.files.local_dir, home.join("sub"));
        let _ = std::fs::remove_dir_all(&home);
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
        //（K/N/V/T/S/1-5）必须都在表里，外加 B/Esc/?；表里不许有
        // 代码里不存在的键（逐项核对集合）。
        use keyboard::key::{Code, Physical};
        let codes = [
            Code::KeyK, Code::KeyN, Code::KeyV, Code::KeyT, Code::KeyS,
            Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4, Code::Digit5,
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
            format!("{cmd}5"), format!("{cmd}S"),
            format!("{cmd}K"), format!("{cmd}N"), format!("{cmd}V"), format!("{cmd}T"),
            format!("{cmd}B"), format!("{cmd}F"),
            format!("⇧{cmd}E"), format!("⇧{cmd}K"),
            "Esc".to_string(), "?".to_string(),
        ] {
            assert!(keys.contains(&want), "速查表缺 {want}");
        }
        assert_eq!(keys.len(), 16);
        // ⌘J 已去除（0.11.1）：shell_shortcut_code 不认、速查表没有。
        assert_eq!(
            shell_shortcut_code(&keyboard::Key::Character("j".into()), Physical::Code(Code::KeyJ)),
            None
        );
        assert!(!keys.contains(&format!("{cmd}J")));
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
        app.page = Page::Notes;
        let _ = app.update(Message::PasteClipboard(Some("随便一段文字".to_string())));
        assert_eq!(app.store.tasks.lock().unwrap().len(), 0);
        assert_eq!(app.page, Page::Notes);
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
            shell_cmd: None,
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
        // 0.11.1 底部面板去除后可用高变大，窗口取 700 高，
        // 窗口高钳制断言（effective < MAX）才仍然成立。
        app.term.window_size = Size::new(1280.0, 700.0);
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
    fn sftp_standalone_connect_opens_ssh_session_and_keeps_panel() {
        // 1.0.27：本地终端里敲 ssh 绑不上 SFTP，面板内独立连接：
        // 填表单点连接 -> 新开一路 HapCD SSH 会话、面板保持展开，
        // 连上后自动开 SFTP（became_connected 路径）。连 127.0.0.1:1
        // （没人听）只验会话建立，不等连接结果。临时 HOME 不碰真数据。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-sftp-standalone-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let mut app = App::new();
        app.term.ssh_form.host = "127.0.0.1".to_string();
        app.term.ssh_form.port = "1".to_string();
        app.term.ssh_form.user = "root".to_string();
        let _ = app.update(Message::SftpStandaloneConnect);
        assert!(app.term.sftp_panel_open, "独立连接后面板应保持展开");
        let id = app.term.sessions.active_id.expect("应新开 SSH 会话");
        let session = app.term.sessions.get(id).unwrap();
        assert_eq!(session.kind, TermSessionKind::Ssh);
        assert!(app.term.sftp.notice.contains("自动打开 SFTP"));
        // 源码钉住：旧门提示已删，独立表单与已保存主机入口在。
        let src = include_str!("gui.rs");
        assert!(!src.contains(concat!("先在 SSH 终端连上一台主机", "，再来这里传文件")));
        assert!(src.contains("连接并打开 SFTP"));
        assert!(src.contains("Message::SftpSavedConnect(i)"));
        let _ = std::fs::remove_dir_all(&tmp);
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

    #[test]
    fn notes_color_pick_all_selection_states_no_panic() {
        // 1.0.55 回归：点字体颜色崩溃。无选区/画布选区/段选区/
        // 跨段选区/光标偏移落在字符中间，点字体色/背景色/恢复
        // 默认/高亮都不得 panic。
        let mut app = App::new();
        app.notes.selected = Some("t.md".into());
        for (anchor, cursor, focused) in [
            (None, 0usize, false), (None, 0, true), (Some(0), 6, true),
            (Some(1), 4, true), (Some(4), 1, true), (None, 2, true),
            (Some(2), 5, true), (None, 999, true), (Some(999), 0, true),
        ] {
            app.notes.content = text_editor::Content::with_text("中文 ads 第二行\n尾");
            app.notes.rendered_edit = None;
            app.notes.rendered_sel = None;
            app.notes.canvas_anchor = anchor;
            app.notes.canvas_cursor = cursor;
            app.notes.canvas_focused = focused;
            app.notes.source_mode = false;
            let _ = app.update(Message::NoteColorToggle);
            assert!(app.notes.color_open);
            let _ = app.view();
            let _ = app.update(Message::NoteColorPick(false, Some("#D83931")));
            assert!(!app.notes.color_open);
            let _ = app.view();
            let _ = app.update(Message::NoteColorPick(true, Some("#FFF3C4")));
            let _ = app.update(Message::NoteColorPick(false, None));
            let _ = app.view();
        }
        // 跨段整行选区 + 段内选区
        app.notes.content = text_editor::Content::with_text("第一行\n- 项目二\n第三行");
        app.notes.rendered_sel = Some((0, 2));
        app.notes.canvas_anchor = None;
        let _ = app.update(Message::NoteColorPick(false, Some("#245BDB")));
        assert!(app.notes.content.text().contains("color:#245BDB"));
        let _ = app.update(Message::NoteRenderedClick(0));
        if let Some(edit) = &mut app.notes.rendered_edit {
            edit.content.perform(text_editor::Action::SelectAll);
        }
        let _ = app.update(Message::NoteColorPick(true, Some("#DFF5D2")));
        let _ = app.view();
        // 空笔记
        app.notes.content = text_editor::Content::with_text("");
        app.notes.rendered_edit = None;
        app.notes.rendered_sel = None;
        app.notes.canvas_cursor = 0;
        app.notes.canvas_anchor = None;
        app.notes.canvas_focused = true;
        let _ = app.update(Message::NoteColorPick(false, Some("#D83931")));
        let _ = app.view();
        // 1.0.55 高亮并入 A 下拉：NoteHighlightPick 套 == 并关菜单
        app.notes.content = text_editor::Content::with_text("选中文字");
        app.notes.canvas_anchor = Some(0);
        app.notes.canvas_cursor = 12;
        app.notes.color_open = true;
        let _ = app.update(Message::NoteHighlightPick);
        assert!(!app.notes.color_open);
        assert_eq!(app.notes.content.text(), "==选中文字==");
    }

    #[test]
    fn notes_underline_chinese_segment_no_panic() {
        // 1.0.56 回归：按 U 下划线崩溃（is_char_boundary 断言）。
        // iced text_editor 的 column 是行内字节偏移，此前三处填
        // 字符数，中文行光标落字中间，段内 Paste 插入即崩。
        let mut app = App::new();
        app.notes.selected = Some("t.md".into());
        // 无选区、画布未聚焦：走段编辑回退（开段+Paste 占位词）
        app.notes.content = text_editor::Content::with_text("电泳：把整架车架泡进漆槽里");
        app.notes.rendered_edit = None;
        app.notes.rendered_sel = None;
        app.notes.canvas_anchor = None;
        app.notes.canvas_cursor = 0;
        app.notes.canvas_focused = false;
        app.notes.source_mode = false;
        app.notes_toolbar("underline");
        assert!(app.notes.content.text().contains("<u>下划线</u>"),
            "{}", app.notes.content.text());
        let _ = app.view();
        // 段已开、无选区再按 U（光标在中文行尾）
        app.notes_toolbar("underline");
        let _ = app.view();
        // 画布选区偏移落在字符中间按 U
        app.notes.content = text_editor::Content::with_text("中文下划线测试");
        app.notes.rendered_edit = None;
        app.notes.rendered_sel = None;
        app.notes.canvas_anchor = Some(1);
        app.notes.canvas_cursor = 8;
        app.notes.canvas_focused = true;
        app.notes_toolbar("underline");
        assert!(app.notes.content.text().contains("<u>"));
        let _ = app.view();
        // 渲染↔源码切换光标同步（中文行中间）
        app.notes.content = text_editor::Content::with_text("第一行中文\n第二行");
        app.notes.rendered_edit = None;
        app.notes.canvas_cursor = 7; // 字中间
        app.notes.canvas_anchor = None;
        app.notes.source_mode = false;
        let _ = app.update(Message::NoteModeToggle);
        assert!(app.notes.source_mode);
        // 源码面工具栏包裹走段回退也不崩
        app.notes.source_mode = false;
        let _ = app.update(Message::NoteModeToggle);
        let _ = app.view();
    }
}
