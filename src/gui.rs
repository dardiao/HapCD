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

use crate::icons::{disc_logo, Icon, icon, icon_colored};
use crate::progress::{fmt_speed, human_size};
use crate::tasks::{eta_text, fmt_eta_secs, task_display_name, GuiTask, TaskStore};
use crate::telegram::{TelegramBridge, TgDialog, TgQueueItem, TgVideo};
use crate::term::session::{SessionControl, TermEvent};
use crate::term::sessions::{SessionStatus, TermSession, TermSessionKind, TermSessions};
use crate::term::sftp::{
    LocalEntry, RemoteEntry, SftpEvent, SftpSession, TransferAnswer, TransferChoice,
    TransferDirection, TransferPhase, TransferProgress, TransferQuestion, TransferQuestionKind,
    TransferSummary, join_remote_path, list_local_dir, remote_parent,
};
use crate::term::ssh::{
    SshAuth, SshConnect, SshConnection, SshPrompt, SshRemainder, self as term_ssh,
};
use crate::term::state::{FONT_SIZE, TermState, cols_rows_for};
use crate::term::view::{key_to_bytes, term_canvas};
use crate::update::{UpdateCheckState, UpdateStatus};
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
/// 0.9.0 新 UI：每工具侧栏宽（下载/活动/Telegram 用；终端与文件工具
/// 用各自内嵌侧栏，不占这个）。
const TOOL_SIDEBAR_W: f32 = 232.0;
/// 0.9.0 新 UI：底部状态栏高。
const STATUS_BAR_H: f32 = 27.0;
/// 0.9.0 新 UI：底部活动面板展开高。
const PANEL_H: f32 = 208.0;
/// 0.9.0 新 UI：右侧检查器宽。
const INSPECTOR_W: f32 = 280.0;
/// 终端页左侧主机边栏的固定宽度。`term_host_sidebar` 的宽度和
/// `term_area_size` 里算画布尺寸用的必须是同一个数，否则格子数和
/// 画布实际像素对不上、终端文字会被右边界切掉（0.3.0 的 bug）。
/// 收起时宽度按 0 算（`term_host_sidebar_width()`）。
const TERM_HOST_SIDEBAR_W: f32 = 220.0;
/// 窗口级标题栏的固定高度（0.8.0：36px 全宽一行，横跨 dock + 内容区；
/// 终端页的会话标签栏搬进这里；`term_area_size` 高度公式用它扣顶）。
const TITLE_BAR_H: f32 = 42.0;
/// 终端页底部状态行的固定高度（`term_area_size` 高度公式用它）。
const TERM_STATUS_H: f32 = 18.0;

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

/// 收起/展开主机边栏的快捷键：Cmd+B（macOS）/ Ctrl+B（Windows/Linux）。
///
/// 按物理键 `Code::KeyB` 判，不按字符判：Ctrl+B 在 Linux/X11 下逻辑键
/// 是控制字符 `\x02` 而不是 `'b'`，按字符判会漏掉；逻辑键 `b`/`B` 只
/// 是物理键没认出来（`Unidentified`）时的兜底。
/// `Modifiers::command()` 就是“本平台的主修饰键”（macOS 是 ⌘/logo，
/// 其它平台是 Ctrl），所以 mac 上 Ctrl+B 不劫持——要留给终端里的 ^B
///（例如 readline 里光标左移）；Alt 按着时也不触发。
fn is_host_sidebar_toggle_shortcut(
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
///（与主机边栏 Cmd+B 同一套规矩）。返回命中的 Code（只认 K/J/I/N/1-4）。
fn shell_shortcut_code(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> Option<keyboard::key::Code> {
    use keyboard::key::{Code, Physical};
    if let Physical::Code(c) = physical_key {
        return match c {
            Code::KeyK | Code::KeyJ | Code::KeyI | Code::KeyN | Code::Digit1 | Code::Digit2
            | Code::Digit3 | Code::Digit4 => Some(c),
            _ => None,
        };
    }
    match key.as_ref() {
        keyboard::Key::Character("k") | keyboard::Key::Character("K") => Some(Code::KeyK),
        keyboard::Key::Character("j") | keyboard::Key::Character("J") => Some(Code::KeyJ),
        keyboard::Key::Character("i") | keyboard::Key::Character("I") => Some(Code::KeyI),
        keyboard::Key::Character("n") | keyboard::Key::Character("N") => Some(Code::KeyN),
        keyboard::Key::Character("1") => Some(Code::Digit1),
        keyboard::Key::Character("2") => Some(Code::Digit2),
        keyboard::Key::Character("3") => Some(Code::Digit3),
        keyboard::Key::Character("4") => Some(Code::Digit4),
        _ => None,
    }
}

/// 收起按钮的 tooltip：按当前状态换文案；快捷键名按平台写
///（macOS 是 ⌘B，其它平台是 Ctrl+B）。
fn host_sidebar_toggle_tooltip(collapsed: bool) -> String {
    let key = if cfg!(target_os = "macos") {
        "⌘B"
    } else {
        "Ctrl+B"
    };
    if collapsed {
        format!("显示侧栏 {key}")
    } else {
        format!("隐藏侧栏 {key}")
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

/// 0.8.7：dock（左侧边栏）底色去除，继承主窗口底色。不要 rounded_box——
/// 它会画 background.weak 的底色块（浅色下就是那块浅灰方框，和主窗口
/// 割裂开）；透明容器不画底，dock 区域直接透出窗口底色。logo 自身的
/// 海军蓝底（disc_logo）和当前页按钮的蓝底不受影响，它们是各自画的。
fn sidebar_style(_theme: &Theme) -> container::Style {
    container::transparent(_theme)
}

/// 0.8.1：给任意元素包一层统一白底黑字悬浮提示。`tip` 是悬停时显示的
/// 元素（一般是 `text("…").size(12)`，长文案也可以是定宽容器）；
/// 位置照调用方传。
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
/// 大多数文字按钮直接用这个，提示文案就是按钮文字本身。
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

impl Page {
    const ALL: &'static [(Self, &'static str)] = &[
        (Self::Tasks, "下载"),
        (Self::Telegram, "Telegram"),
        (Self::Extensions, "扩展"),
        (Self::Terminal, "终端"),
    ];

    /// 图标轨里的图标（0.6.0，HapDNS 风格手绘图标）。
    fn icon(self) -> Icon {
        match self {
            Self::Tasks => Icon::Download,
            Self::Telegram => Icon::Telegram,
            Self::Extensions => Icon::Extension,
            Self::Terminal => Icon::Terminal,
            Self::Activity => Icon::Activity,
        }
    }
}

/// 主区顶上的页签（照迅雷）：正在下载 / 已完成 / 回收站 / 下载记录
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MainTab {
    #[default]
    Downloading,
    Done,
    Trash,
    History,
}

impl MainTab {
    const ALL: &'static [(Self, &'static str)] = &[
        (Self::Downloading, "正在下载"),
        (Self::Done, "已完成"),
        (Self::Trash, "回收站"),
        (Self::History, "下载记录"),
    ];

    /// 空状态那句灰字
    fn empty_text(self) -> &'static str {
        match self {
            MainTab::Downloading => "无下载的任务",
            MainTab::Done => "无已完成的任务",
            MainTab::Trash => "无删除的任务",
            MainTab::History => "暂无下载记录",
        }
    }
}

/// 设置弹窗的页签（照迅雷：通用/通知/浏览器插件/高级）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Notify,
    Plugins,
    Advanced,
}

impl SettingsTab {
    const ALL: &'static [(Self, &'static str)] = &[
        (Self::General, "通用"),
        (Self::Notify, "通知"),
        (Self::Plugins, "浏览器插件"),
        (Self::Advanced, "高级"),
    ];
}

/// rfd 选文件夹要填回哪个输入框
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickTarget {
    CreateDir,
    SettingsOutDir,
    TgSaveDir,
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
        f.write_str(&self.name)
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
    show_sftp: bool,     // 主区域在看 SFTP 双栏（而不是终端画布）
    host_search: String, // 主机边栏的搜索框：按名字/主机/用户名过滤显示
    /// 主机边栏是否收起（0.6.0：顶栏按钮 / Cmd+B 切换；初始值从
    /// settings.json 的 `term_host_sidebar_collapsed` 读，切换后写回
    /// 设置，Tick 里存盘，下次打开还保持。图标轨（60px）固定不收起，
    /// 只有这条 220px 边栏可收放）。
    host_sidebar_collapsed: bool,
    // 正在连接的 SSH 会话 id 集合（0.4.0：原来是单个 Option，同时连
    // 两台时后一个会盖掉前一个，表单的“正在连接”就再也清不掉、也
    // 没法再连第二台；现在每路连接各记各的，互不干扰）。
    connecting_sessions: std::collections::HashSet<u64>,
    hosts: Vec<SavedHost>,
    hosts_loaded: bool, // hosts.json 只读一次（没有文件就当空列表）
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
            show_sftp: false,
            host_search: String::new(),
            host_sidebar_collapsed: false,
            connecting_sessions: std::collections::HashSet::new(),
            hosts: Vec::new(),
            hosts_loaded: false,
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
    tab: MainTab,
    search: String,
    sort_desc: bool, // 按创建时间排序：true = 新的在上（默认），false = 老的在上
    show_create: bool,
    create_form: CreateForm,
    show_settings: bool,
    settings_tab: SettingsTab,
    settings_draft: yt::AppSettings, // 设置弹窗里正在改的副本，改动立刻同步到仓储
    max_concurrent_text: String,
    threads_text: String,
    max_retries_text: String,
    pick_target: Option<PickTarget>,
    status_line: String,
    tg: TgUi,
    term: TermUi, // 终端页（Phase 1）：本地终端 + SSH 终端
    ext_browser: usize, // 扩展页装扩展时选的浏览器：下标对应 EXT_BROWSERS
    update_state: UpdateCheckState, // 在线更新：启动自动查 + 手动查 + 下载编译替换
    show_version_info: bool, // 版本信息弹窗（应用程序/版本/更新通道/更新状态/数据目录）
    last_clipboard: String,  // 上次看到的剪贴板内容（变了才处理）
    last_clip_check: Instant, // 上次查剪贴板的时间（1 秒查一次）
    clipboard_pending: bool, // 正在等一次剪贴板读的结果（没回来前不重复发）
    detail_task: Option<usize>, // 详情弹窗里的任务 id（0.9.0 起改作检查器当前任务）
    batch_mode: bool,        // 批量选择模式（行首出现复选框）
    selected: HashSet<usize>, // 批量选择的任务 id
    cat_filter: Option<String>, // 分类筛选（已完成页“全部”/下载记录页“所有资源”共用）
    // ---- 0.9.0 新 UI 外壳状态 ----
    show_inspector: bool,     // 右侧检查器开关（⌘I）
    show_panel: bool,         // 底部活动面板开关（⌘J）
    panel_tab: PanelTab,      // 底部面板当前页签
    palette_open: bool,       // ⌘K 命令面板
    palette_query: String,    // 命令面板输入
    dl_filter: DlFilter,      // 下载侧栏状态筛选
    dl_source: DlSource,      // 下载侧栏来源筛选
    task_speed_hist: HashMap<usize, std::collections::VecDeque<f64>>, // 每任务速度历史（火花线）
    total_speed_hist: std::collections::VecDeque<f64>, // 总速度历史（状态栏火花线）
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

/// 0.9.0 活动轨工具。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Downloads,
    Terminal,
    Files,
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
    GoFiles,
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
            radius: 6.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 紧凑大小对："1.88 / 5.00 GB"（同单位合并）。
fn compact_size_pair(done: u64, total: u64) -> String {
    let t = human_size(total);
    let d = human_size(done);
    let t_unit = t.rsplit(' ').next().unwrap_or("");
    let d_unit = d.rsplit(' ').next().unwrap_or("");
    if t_unit == d_unit && !t_unit.is_empty() {
        let d_num = d.rsplit_once(' ').map(|(n, _)| n).unwrap_or(&d);
        format!("{d_num} / {t}")
    } else {
        format!("{d} / {t}")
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
    ShellToggleInspector,
    ShellTogglePanel,
    PanelTabSet(PanelTab),
    PaletteOpen,
    PaletteClose,
    PaletteInput(String),
    PaletteSubmit,
    PalettePick(usize),
    DlFilterSet(DlFilter),
    DlSourceSet(DlSource),
    SelectTask(usize),
    Nav(Page),
    Tab(MainTab),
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
    SettingsTab(SettingsTab),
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
    // ---- 在线更新（第三阶段） ----
    CheckUpdate,
    UpdateStartDownload(String),
    UpdateDismiss,
    UpdateToggleNotes,
    UpdateCancel,
    UpdateRetry,
    UpdateClose,
    ShowVersionInfo,
    HideVersionInfo,
    SetAutoCheckUpdate(bool),
    OpenDataDir,
    OpenGithub,
    // ---- 剪贴板监听（第三阶段） ----
    SetClipboardWatch(bool),
    ClipboardText(Option<String>),
    // ---- 主题色（第三阶段） ----
    SetThemeColor(usize),
    // ---- 任务详情（第三阶段） ----
    ShowDetail(usize),
    HideDetail,
    // ---- 批量选择（第三阶段） ----
    ToggleBatchMode,
    BatchToggle(usize),
    BatchSelectAll,
    BatchDeleteSelected,
    BatchClearSelection,
    // ---- 分类筛选（第三阶段） ----
    CatFilter(Option<String>),
    // ---- Telegram（第二阶段） ----
    TgApiId(String),
    TgApiHash(String),
    TgPhone(String),
    TgCode(String),
    TgPassword(String),
    TgRemember(bool),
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
    TermToggleHostSidebar, // 收起 / 展开主机边栏（顶栏按钮或 Cmd+B）
    TermHostSearch(String), // 主机边栏搜索框：只过滤显示
    TermSftpToggle,   // 主区域在终端画布和 SFTP 双栏之间切换
    TermSshSavedConnect(usize), // 直接连上这台已保存主机（新开 SSH 会话标签）
    TermSshSavedDelete(usize),  // 从 hosts.json 里删掉这台主机
    TermPromptTrust,
    TermPromptCancel,
    TermPromptPassword(String),
    TermPromptSubmit,
    TermScroll(i32), // 滚轮滚动的行数：正数 = 往上进历史，负数 = 往下回到底
    TermKey(keyboard::Key, keyboard::Modifiers, keyboard::key::Physical),
    TermResize(Size),
    // ---- SFTP 双栏（0.3.0）：只在终端页的 SFTP 页签里用 ----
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
        let mut app = Self {
            settings_draft: auth.clone(),
            max_concurrent_text: auth.max_concurrent.to_string(),
            threads_text: auth.threads.to_string(),
            max_retries_text: auth.max_retries.to_string(),
            create_form: CreateForm::fresh(&auth),
            store,
            page: Page::Tasks,
            tab: MainTab::Downloading,
            search: String::new(),
            sort_desc: true,
            show_create: false,
            show_settings: false,
            settings_tab: SettingsTab::General,
            pick_target: None,
            status_line: "就绪：点“创建任务”开始下载。".to_string(),
            tg: TgUi::default(),
            term: TermUi::default(),
            ext_browser: 0,
            update_state: UpdateCheckState::default(),
            show_version_info: false,
            last_clipboard: String::new(),
            last_clip_check: Instant::now(),
            clipboard_pending: false,
            detail_task: None,
            batch_mode: false,
            selected: HashSet::new(),
            cat_filter: None,
            show_inspector: true,
            show_panel: true,
            panel_tab: PanelTab::Activity,
            palette_open: false,
            palette_query: String::new(),
            dl_filter: DlFilter::All,
            dl_source: DlSource::All,
            task_speed_hist: HashMap::new(),
            total_speed_hist: std::collections::VecDeque::new(),
        };
        // 主机边栏收起状态从设置恢复（0.6.0，settings.json 里
        // term_host_sidebar_collapsed；老文件没有该字段时默认展开）。
        app.term.host_sidebar_collapsed = auth.term_host_sidebar_collapsed;
        app
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            time::every(milliseconds(300)).map(|_| Message::Tick),
            // 键盘：只收 KeyPressed（filter_map 把 KeyReleased /
            // ModifiersChanged 滤掉，不发空消息）；转发条件在 update 里再判
            //（只在终端页、无弹窗、对应会话存在时才进会话）。
            keyboard::listen().filter_map(|event| match event {
                keyboard::Event::KeyPressed {
                    key,
                    modifiers,
                    physical_key,
                    ..
                } => Some(Message::TermKey(key, modifiers, physical_key)),
                _ => None,
            }),
            // 窗口尺寸：Iced 0.14 的 window::resize_events（(Id, Size)，
            // 主窗口只有一个，Id 不用分）；收到后更新 window_size 并重算 PTY。
            iced::window::resize_events().map(|(_id, size)| Message::TermResize(size)),
        ])
    }

    /// 当前是不是暗色（设置里跟随系统时读系统）
    fn is_dark(&self) -> bool {
        match self.store.auth.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => system_is_dark(),
        }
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

    /// 设置弹窗的改动立刻同步到仓储（Tick 里写回 settings.json）
    fn apply_settings(&mut self) {
        self.store.set_auth(self.settings_draft.clone());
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
                // 终端会话的事件和 SSH 提问也在 Tick 里 drain：事件只在终端页
                // 读（切走时攒在无界通道里，回来再读）；prompts 通道只有 8 个
                // 位置，不及时读会堵住连接，所以不管在哪个页都读。
                if self.page == Page::Terminal {
                    self.term_poll_events();
                    self.sftp_poll();
                }
                self.term_poll_prompts();
                // 在线更新：轮询后台结果；启动 4 秒后自动查一次，之后每 6 小时查一次。
                self.update_state.poll();
                self.update_state
                    .maybe_periodic_check(self.store.auth.auto_check_update);
                // 新版本已就位、替换脚本已启动：让用户看清提示 1.5 秒再退出，
                // 脚本等本进程退出后替换并重开。process::exit 不跑任何
                // Drop，退出前先同步收掉所有终端会话，不然 Windows 上
                // conhost 会变孤儿空转。
                if let Some(at) = self.update_state.ready_at {
                    if at.elapsed() > Duration::from_millis(1500) {
                        self.term.sessions.close_all();
                        std::process::exit(0);
                    }
                }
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
            Message::ShellToggleInspector => {
                self.show_inspector = !self.show_inspector;
                self.term_apply_size();
                Task::none()
            }
            Message::ShellTogglePanel => {
                self.show_panel = !self.show_panel;
                self.term_apply_size();
                Task::none()
            }
            Message::PanelTabSet(tab) => {
                self.panel_tab = tab;
                self.show_panel = true;
                self.term_apply_size();
                Task::none()
            }
            Message::PaletteOpen => {
                self.palette_open = true;
                self.palette_query.clear();
                iced::widget::operation::focus(iced::widget::Id::new("palette-input"))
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
                self.show_inspector = true;
                Task::none()
            }
            Message::Nav(page) => {
                self.page = page;
                if page == Page::Telegram {
                    self.tg_ensure_bridge();
                }
                if page == Page::Terminal {
                    // 照 Telegram 桥的懒启动：第一次点开才读 hosts.json、
                    // 起本地终端；之后切回来不再重起。
                    self.term_ensure_hosts();
                    self.term_ensure_local();
                    self.term_apply_size();
                }
                Task::none()
            }
            Message::Tab(tab) => {
                self.tab = tab;
                Task::none()
            }
            Message::Search(q) => {
                self.search = q;
                Task::none()
            }
            Message::ToggleSort => {
                self.sort_desc = !self.sort_desc;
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
                    self.tab = MainTab::Downloading;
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
            Message::SettingsTab(tab) => {
                self.settings_tab = tab;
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
                self.settings_draft.theme = match self.store.auth.theme.as_str() {
                    "light" => "dark".to_string(),
                    "dark" => "follow".to_string(),
                    _ => "light".to_string(),
                };
                self.apply_settings();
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
            // ---- 在线更新（第三阶段） ----
            Message::CheckUpdate => {
                self.update_state.check_now(Duration::ZERO);
                self.store.log("正在检查更新…".to_string());
                Task::none()
            }
            Message::UpdateStartDownload(version) => {
                self.store.log(format!("开始更新到 {version}…"));
                self.update_state.start_download(&version);
                Task::none()
            }
            Message::UpdateDismiss => {
                self.update_state.dismissed = true;
                self.update_state.status = UpdateStatus::Idle;
                Task::none()
            }
            Message::UpdateToggleNotes => {
                self.update_state.show_notes = !self.update_state.show_notes;
                Task::none()
            }
            Message::UpdateCancel => {
                self.update_state.cancel_download_now();
                self.store.log("已取消更新下载。".to_string());
                Task::none()
            }
            Message::UpdateRetry => {
                self.update_state.retry_download();
                Task::none()
            }
            Message::UpdateClose => {
                self.update_state.status = UpdateStatus::Idle;
                Task::none()
            }
            Message::ShowVersionInfo => {
                self.show_version_info = true;
                Task::none()
            }
            Message::HideVersionInfo => {
                self.show_version_info = false;
                Task::none()
            }
            Message::SetAutoCheckUpdate(v) => {
                self.settings_draft.auto_check_update = v;
                self.apply_settings();
                Task::none()
            }
            Message::OpenDataDir => {
                if let Some(dir) = yt::settings_path().parent() {
                    open_dir(dir);
                }
                Task::none()
            }
            Message::OpenGithub => {
                open_url("https://github.com/dardiao/HapCD");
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
            // ---- 任务详情（第三阶段） ----
            Message::ShowDetail(id) => {
                self.detail_task = Some(id);
                Task::none()
            }
            Message::HideDetail => {
                self.detail_task = None;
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
                    .filter(|t| tab_matches(self.tab, t))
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
            // ---- 分类筛选（第三阶段） ----
            Message::CatFilter(name) => {
                self.cat_filter = name;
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
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": v,
                }));
                Task::none()
            }
            Message::TgSendCode => {
                // 照 egui 版：先存配置（api_id/api_hash 变了才清登录态），再发验证码
                let api_id = self.tg.api_id.trim().to_string();
                let api_hash = self.tg.api_hash.trim().to_string();
                let phone = self.tg.phone.trim().to_string();
                let save_dir = self.tg.save_dir.clone();
                let remember = self.tg.remember_session;
                self.tg.login_busy = true;
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": remember,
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
                self.tg.login_busy = true;
                self.tg_send(serde_json::json!({
                    "cmd": "save_config",
                    "api_id": api_id, "api_hash": api_hash, "phone": phone,
                    "save_dir": save_dir, "remember_session": remember,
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
                self.term.show_sftp = !self.term.show_sftp;
                if self.term.show_sftp {
                    self.sftp_maybe_open();
                }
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
                self.term_apply_size();
                if spawned {
                    Self::term_tabs_scroll_to_end()
                } else {
                    Task::none()
                }
            }
            Message::TermSessionSwitch(id) => {
                self.term.sessions.switch(id);
                // 刚切出来的会话按当前窗口尺寸对齐一次格子（窗口可能
                // 在别的页签时变过，虽然 resize 事件一般已经对齐过）。
                let (cols, rows) = self.term_size();
                if let Some(session) = self.term.sessions.get_mut(id) {
                    session.term.resize(cols, rows);
                    let _ = session.handle.control.send(SessionControl::Resize {
                        cols: cols as u32,
                        rows: rows as u32,
                    });
                }
                // 正在看 SFTP 时切了会话：SFTP 跟当前选中的 SSH 会话走，
                // 绑的不是这路就先断开、再对这路试着开一次。
                if self.term.show_sftp && self.term.sftp.for_session != Some(id) {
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
                Self::term_tabs_scroll_to_end()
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
                // 标题栏空白处双击：最大化/还原。
                iced::window::latest().and_then(iced::window::toggle_maximize)
            }
            Message::TermNewHost => {
                self.term.ssh_form = SshForm::default();
                self.term.show_new_host = true;
                Task::none()
            }
            Message::TermNewHostCancel => {
                self.term.show_new_host = false;
                Task::none()
            }
            Message::TermToggleHostSidebar => {
                self.term_toggle_host_sidebar();
                Task::none()
            }
            Message::TermHostSearch(v) => {
                self.term.host_search = v;
                Task::none()
            }
            Message::TermSshSavedConnect(i) => {
                // 直接连上这台已保存主机：填进表单（名字也带上，标签就用它）
                // 再走正常连接流程，新开一路 SSH 会话标签，不顶掉已有的。
                if let Some(h) = self.term.hosts.get(i).cloned() {
                    self.term.ssh_form.name = h.name;
                    self.term.ssh_form.host = h.host;
                    self.term.ssh_form.port = h.port.to_string();
                    self.term.ssh_form.user = h.user;
                    self.term_ssh_connect();
                    Self::term_tabs_scroll_to_end()
                } else {
                    Task::none()
                }
            }
            Message::TermSshSavedDelete(i) => {
                if i < self.term.hosts.len() {
                    self.term.hosts.remove(i);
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
                // 看得见的那个才收得到滚轮事件）。
                if delta != 0 && !self.term.show_sftp {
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
                let modal_open = self.show_create
                    || self.show_settings
                    || self.show_version_info
                    || self.term.prompt.is_some()
                    || self.term.show_new_host
                    || self.term.sftp.question.is_some();
                // 0.9.0 外壳快捷键：命令面板开着时 Esc 先关它（面板输入框
                // 有焦点时字符键被输入框吃掉，Esc 会漏到这里）。
                if self.palette_open {
                    if matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape)) {
                        self.palette_open = false;
                    }
                    return Task::none();
                }
                // ⌘K/⌘J/⌘I/⌘1-4/⌘N：阻塞弹窗（SSH 提问/SFTP 提问）开着时不响应。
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
                        Some(Code::KeyI) => {
                            self.show_inspector = !self.show_inspector;
                            self.term_apply_size();
                            return Task::none();
                        }
                        Some(Code::KeyN) => {
                            self.create_form = CreateForm::fresh(&self.store.auth);
                            self.show_create = true;
                            return Task::none();
                        }
                        Some(Code::Digit1) => {
                            self.page = Page::Tasks;
                            return Task::none();
                        }
                        Some(Code::Digit2) => {
                            self.page = Page::Terminal;
                            self.term.show_sftp = false;
                            self.term_ensure_hosts();
                            self.term_ensure_local();
                            self.term_apply_size();
                            return Task::none();
                        }
                        Some(Code::Digit3) => {
                            self.page = Page::Terminal;
                            self.term_ensure_hosts();
                            self.term_ensure_local();
                            if !self.term.show_sftp {
                                self.term.show_sftp = true;
                                self.sftp_maybe_open();
                            }
                            self.term_apply_size();
                            return Task::none();
                        }
                        Some(Code::Digit4) => {
                            self.page = Page::Activity;
                            return Task::none();
                        }
                        _ => {}
                    }
                }
                if self.page == Page::Terminal
                    && !modal_open
                    && is_host_sidebar_toggle_shortcut(&key, modifiers, physical_key)
                {
                    self.term_toggle_host_sidebar();
                    return Task::none();
                }
                // 只在终端页（本地/SSH 页签）、没有任何弹窗打开时才转发
                // 给当前选中的会话；SFTP 页签里不转发（画布不可见）。
                // 另外 keyboard::listen() 只发 Ignored 的按键：焦点在输入框里
                // 时按键被输入框吃掉，本来就到不了这里。
                if self.page == Page::Terminal
                    && !modal_open
                    && !self.term.show_sftp
                {
                    if let Some(bytes) = key_to_bytes(&key, modifiers) {
                        if let Some(session) = self.term.sessions.active() {
                            let _ = session.handle.input.send(bytes);
                            // 键盘输入时回到最底下（回滚中按了键也一样）。
                            if session.term.display_offset() > 0 {
                                session.term.scroll_to_bottom();
                            }
                        }
                    }
                }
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
        } else if self.term.show_new_host {
            modal(base, self.term_new_host_dialog(), Message::TermNewHostCancel)
        } else if self.show_version_info {
            modal(base, self.version_info_dialog(), Message::HideVersionInfo)
        } else if self.show_create {
            modal(base, self.create_dialog(), Message::HideCreate)
        } else if self.show_settings {
            modal(base, self.settings_dialog(), Message::HideSettings)
        } else {
            base
        }
    }

    /// 当前工具（活动轨四项）：下载（含 Telegram/扩展）/ 终端 / 文件 / 活动。
    fn tool(&self) -> Tool {
        match self.page {
            Page::Tasks | Page::Telegram | Page::Extensions => Tool::Downloads,
            Page::Terminal => {
                if self.term.show_sftp {
                    Tool::Files
                } else {
                    Tool::Terminal
                }
            }
            Page::Activity => Tool::Activity,
        }
    }

    /// 活动轨（52px）：logo + 四工具（带徽标）+ 设置/主题。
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
        let tool = self.tool();
        let rail_btn = |ic: Icon,
                        label: &str,
                        active: bool,
                        badge: Option<(String, bool)>,
                        msg: Message|
         -> Element<'_, Message> {
            let mut inner = column![
                container(icon(ic, 20.0))
                    .width(Fill)
                    .align_x(iced::alignment::Horizontal::Center),
                text(label.to_string())
                    .size(9)
                    .align_x(iced::alignment::Horizontal::Center),
            ]
            .spacing(2)
            .width(Fill);
            if let Some((b, is_err)) = badge {
                inner = inner.push(
                    container(text(b).size(9))
                        .width(Fill)
                        .align_x(iced::alignment::Horizontal::Center)
                        .style(move |theme: &Theme| {
                            let p = theme.palette();
                            container::Style {
                                text_color: Some(if is_err { p.danger } else { p.primary }),
                                ..Default::default()
                            }
                        }),
                );
            }
            let btn = button(inner)
                .width(Fill)
                .padding([8, 0])
                .on_press(msg);
            let btn = btn.style(nav_style(active));
            btn.into()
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
                container(disc_logo(34.0))
                    .width(Fill)
                    .align_x(iced::alignment::Horizontal::Center)
                    .padding([6, 0]),
                rail_btn(
                    Icon::Download,
                    "下载",
                    tool == Tool::Downloads,
                    dl_badge,
                    Message::Nav(Page::Tasks),
                ),
                rail_btn(
                    Icon::Terminal,
                    "终端",
                    tool == Tool::Terminal,
                    (ssh_n > 0).then(|| (format!("{ssh_n}"), false)),
                    Message::Nav(Page::Terminal),
                ),
                rail_btn(
                    Icon::FileTransfer,
                    "文件",
                    tool == Tool::Files,
                    None,
                    Message::TermSftpToggle,
                ),
                rail_btn(
                    Icon::Activity,
                    "活动",
                    tool == Tool::Activity,
                    None,
                    Message::Nav(Page::Activity),
                ),
                space::vertical(),
                tip_text(
                    button(
                        container(icon(Icon::Settings, 18.0))
                            .width(Fill)
                            .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Fill)
                    .padding([8, 0])
                    .style(button::text)
                    .on_press(Message::ShowSettings),
                    "设置",
                ),
                tip_text(
                    button(
                        container(icon(theme_icon, 18.0))
                            .width(Fill)
                            .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Fill)
                    .padding([8, 0])
                    .style(button::text)
                    .on_press(Message::ToggleTheme),
                    theme_tip,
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

    /// 每工具侧栏：下载/活动/Telegram 用下载侧栏；终端与文件用内嵌侧栏（这里留空）。
    fn tool_sidebar(&self) -> Element<'_, Message> {
        match self.tool() {
            Tool::Downloads | Tool::Activity => self.downloads_sidebar(),
            Tool::Terminal | Tool::Files => container(text(""))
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
            .padding([5, 10])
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
                    button(text("＋ 新建下载").size(13))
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
        .width(Length::Fixed(TOOL_SIDEBAR_W))
        .height(Fill)
        .style(|theme: &Theme| {
            let p = theme.palette();
            container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                ..Default::default()
            }
        })
        .into()
    }

    /// 工作区：标签栏 + 工具栏 +（中心 + 检查器）+ 底部面板。
    fn workspace(&self) -> Element<'_, Message> {
        let tool = self.tool();
        let mut col = column![].spacing(0).height(Fill);
        // 终端/文件工具的会话标签在标题栏里，工作区不再重复标签栏。
        if !matches!(tool, Tool::Terminal | Tool::Files) {
            col = col.push(self.workspace_tabbar());
            col = col.push(self.workspace_toolbar());
        }
        let mut center_row = row![self.main()].spacing(0).height(Fill);
        // 检查器只在任务/活动页出现（TG 页的检查器在下一批做成 TG 专属）。
        if self.show_inspector && matches!(self.page, Page::Tasks | Page::Activity) {
            center_row = center_row.push(self.inspector());
        }
        col = col.push(center_row);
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
                        let p = theme.palette();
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
                tip_text(
                    button(text("⌘K 命令面板").size(11.5))
                        .padding([4, 8])
                        .style(button::text)
                        .on_press(Message::PaletteOpen),
                    "命令面板",
                ),
                tip_text(
                    button(text(if self.show_inspector { "检查器 ✓" } else { "检查器" }).size(11.5))
                        .padding([4, 8])
                        .style(button::text)
                        .on_press(Message::ShellToggleInspector),
                    "右侧检查器（⌘I）",
                ),
                tip_text(
                    button(text(if self.show_panel { "活动面板 ✓" } else { "活动面板" }).size(11.5))
                        .padding([4, 8])
                        .style(button::text)
                        .on_press(Message::ShellTogglePanel),
                    "底部活动面板（⌘J）",
                ),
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
                let sort_label = if self.sort_desc { "创建时间 ↓" } else { "创建时间 ↑" };
                container(
                    row![
                        text_input("搜索任务…", &self.search)
                            .on_input(Message::Search)
                            .width(Length::Fixed(240.0))
                            .padding(6),
                        tip_text(button(text("全部暂停").size(12)).style(ghost_style).on_press(Message::PauseAll), "全部暂停"),
                        tip_text(button(text("全部继续").size(12)).style(ghost_style).on_press(Message::ResumeAll), "全部继续"),
                        tip_text(
                            button(text(if self.batch_mode { "完成选择" } else { "批量选择" }).size(12))
                                .style(ghost_style)
                                .on_press(Message::ToggleBatchMode),
                            "批量选择",
                        ),
                        space::horizontal(),
                        tip_text(button(text(sort_label).size(12)).style(ghost_style).on_press(Message::ToggleSort), "按创建时间排序"),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Fill)
                .padding([4, 12])
                .into()
            }
            Page::Activity => container(
                row![
                    text("统一传输队列：HTTP / Telegram / SFTP 同列").size(12),
                    space::horizontal(),
                    tip_text(button(text("全部暂停").size(12)).on_press(Message::PauseAll), "暂停 HTTP 任务"),
                    tip_text(button(text("全部继续").size(12)).on_press(Message::ResumeAll), "继续 HTTP 任务"),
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

    /// 右侧检查器：当前选中任务的详情（原详情弹窗内容改常驻面板）。
    fn inspector(&self) -> Element<'_, Message> {
        let body: Element<'_, Message> = match self.detail_task {
            Some(id) => {
                let tasks = self.store.tasks.lock().unwrap();
                match tasks.iter().find(|t| t.id == id) {
                    Some(t) => self.inspector_task(t),
                    None => text("任务已不存在。").size(12).into(),
                }
            }
            None => column![
                text("检查器").size(13),
                text("在任务表里点一行，这里显示它的分段、速度曲线、来源与操作。")
                    .size(11.5),
            ]
            .spacing(6)
            .into(),
        };
        container(scrollable(body).height(Fill))
            .width(Length::Fixed(INSPECTOR_W))
            .height(Fill)
            .padding(12)
            .style(|theme: &Theme| {
                let p = theme.palette();
                container::Style {
                    background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                    ..Default::default()
                }
            })
            .into()
    }

    fn inspector_task(&self, t: &GuiTask) -> Element<'_, Message> {
        let pct = if t.total > 0 {
            (t.downloaded as f32 / t.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let hist: Vec<f64> = self
            .task_speed_hist
            .get(&t.id)
            .map(|h| h.iter().copied().collect())
            .unwrap_or_default();
        let kv = |k: &str, v: String| -> Element<'_, Message> {
            row![
                text(k.to_string()).size(11),
                space::horizontal(),
                text(v).size(11.5),
            ]
            .spacing(8)
            .into()
        };
        let mut actions = row![].spacing(6);
        match t.status.as_str() {
            "下载中" => {
                actions = actions.push(button(text("暂停").size(11.5)).style(ghost_style).on_press(Message::PauseTask(t.id)));
                actions = actions.push(button(text("取消").size(11.5)).style(ghost_style).on_press(Message::CancelTask(t.id)));
            }
            "已暂停" | "排队" => {
                actions = actions.push(button(text("继续").size(11.5)).style(ghost_style).on_press(Message::ResumeTask(t.id)));
            }
            "失败" => {
                actions = actions.push(button(text("重试").size(11.5)).style(ghost_style).on_press(Message::RetryTask(t.id)));
            }
            "完成" => {
                actions = actions.push(button(text("打开文件夹").size(11.5)).style(ghost_style).on_press(Message::RevealFile(t.out.clone())));
            }
            _ => {}
        }
        if !t.deleted {
            actions = actions.push(button(text("删除").size(11.5)).style(ghost_style).on_press(Message::DeleteTask(t.id)));
        } else {
            actions = actions.push(button(text("恢复").size(11.5)).style(ghost_style).on_press(Message::RestoreTask(t.id)));
            actions = actions.push(button(text("彻底删除").size(11.5)).style(ghost_style).on_press(Message::PurgeTask(t.id)));
        }
        column![
            text(truncate_name(&task_display_name(t))).size(13),
            text(format!("{} · {}", t.status, eta_text(t))).size(11.5),
            progress_bar(0.0..=1.0, pct).girth(Length::Fixed(6.0)),
            segment_strip(t, pct),
            sparkline(hist, 64.0),
            kv("已下载", format!("{} / {}", human_size(t.downloaded), human_size(t.total))),
            kv("当前速度", fmt_speed(t.speed_bps)),
            kv("平均速度", fmt_speed(t.avg_bps)),
            kv("分段线程", format!("{}", t.threads.max(1))),
            kv("来源", if t.yt_page { "视频提取".to_string() } else { "HTTP 直链".to_string() }),
            kv("保存位置", t.out.clone()),
            kv("链接", truncate_name(&t.url)),
            if !t.error.is_empty() {
                text(format!("错误：{}", t.error)).size(11)
            } else {
                text("").size(11)
            },
            actions,
        ]
        .spacing(8)
        .into()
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
                    tip_text(
                        button(text("收起 ⌘J").size(11))
                            .padding([4, 8])
                            .style(button::text)
                            .on_press(Message::ShellTogglePanel),
                        "收起活动面板",
                    ),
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
            let p = theme.palette();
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
        let mut col = column![].spacing(4);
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
                text("⌘K 命令 · ⌘J 面板 · ⌘I 检查器 · ⌘1–4 切换工具").size(11),
                text(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11),
            ]
            .spacing(12)
            .align_y(iced::alignment::Vertical::Center),
        )
        .width(Fill)
        .height(Length::Fixed(STATUS_BAR_H))
        .padding([0, 12])
        .style(|theme: &Theme| {
            let p = theme.palette();
            container::Style {
                background: Some(iced::Background::Color(theme.extended_palette().background.weak.color)),
                ..Default::default()
            }
        })
        .into()
    }

    /// ⌘K 命令面板：动词（dl/ssh/sftp/tg）+ 动作搜索。
    fn palette_dialog(&self) -> Element<'_, Message> {
        let items = self.palette_items();
        let mut col = column![
            text_input("输入命令或搜索动作… 试试 dl <链接> / ssh <主机名> / sftp <主机名> / tg <链接>", &self.palette_query)
                .id(iced::widget::Id::new("palette-input"))
                .on_input(Message::PaletteInput)
                .on_submit(Message::PaletteSubmit)
                .padding(10),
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
        push_act("去文件（SFTP）", "⌘3", PaletteAction::GoFiles);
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
            PaletteAction::GoFiles => {
                self.page = Page::Terminal;
                self.term_ensure_hosts();
                self.term_ensure_local();
                if !self.term.show_sftp {
                    self.term.show_sftp = true;
                    self.sftp_maybe_open();
                }
                self.term_apply_size();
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
                self.term.show_sftp = false;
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
                if !self.term.show_sftp {
                    self.term.show_sftp = true;
                    self.sftp_maybe_open();
                }
                self.term_apply_size();
            }
            PaletteAction::Tg(url) => {
                self.tg_ensure_bridge();
                self.tg_send(serde_json::json!({"cmd": "queue_add_link", "url": url}));
                self.page = Page::Telegram;
            }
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

    fn download_page(&self) -> Element<'_, Message> {
        let tasks: Vec<GuiTask> = self.store.tasks.lock().unwrap().clone();
        // 过滤：侧栏状态 + 来源 + 分类 + 搜索；排序按创建时间。
        let mut shown: Vec<&GuiTask> = tasks
            .iter()
            .filter(|t| dl_filter_matches(self.dl_filter, t) && dl_source_matches(self.dl_source, t))
            .collect();
        if let Some(cat) = &self.cat_filter {
            let cats = if self.store.auth.categories.is_empty() {
                yt::default_categories()
            } else {
                self.store.auth.categories.clone()
            };
            shown.retain(|t| task_category_name(t, &cats).as_deref() == Some(cat.as_str()));
        }
        if !self.search.trim().is_empty() {
            let q = self.search.to_lowercase();
            shown.retain(|t| {
                task_display_name(t).to_lowercase().contains(&q)
                    || t.url.to_lowercase().contains(&q)
            });
        }
        shown.sort_by_key(|t| t.created_at);
        if self.sort_desc {
            shown.reverse();
        }
        let shown_count = shown.len();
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
        let mut list = column![].spacing(4);
        if shown.is_empty() {
            list = list.push(
                container(
                    column![
                        text("这里还没有任务").size(14),
                        text("点左上角「＋ 新建下载」粘贴链接，或按 ⌘K 输入 dl <链接>。")
                            .size(12),
                        button(text("＋ 新建下载").size(12.5))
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
                        tip_text(button(text("全选").size(12)).on_press(Message::BatchSelectAll), "全选"),
                        tip_text(
                            button(text(format!("删除所选（{n_sel}）")).size(12))
                                .on_press_maybe((n_sel > 0).then_some(Message::BatchDeleteSelected)),
                            "删除所选",
                        ),
                        tip_text(button(text("清空选择").size(12)).on_press(Message::BatchClearSelection), "清空选择"),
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

    /// 0.9.0 任务行：名称+来源、进度条+分段条、大小、速度+火花线、剩余、状态、行内操作。
    /// 点行进检查器（SelectTask）；批量模式行首出现复选框。
    fn task_row_new(&self, t: &GuiTask) -> Element<'_, Message> {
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
        .padding([7, 12])
        .style(move |theme: &Theme| {
            let p = theme.palette();
            container::Style {
                background: Some(iced::Background::Color(if selected_row {
                    theme.extended_palette().background.strong.color
                } else {
                    theme.extended_palette().background.weak.color
                })),
                border: iced::Border {
                    radius: 8.0.into(),
                    ..Default::default()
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

    /// 收起 / 展开主机边栏：翻状态、按当前窗口尺寸重算 PTY、把新
    /// 状态写回设置（`set_auth` 标脏，Tick 里存进 settings.json，
    /// 下次打开还保持）。图标轨固定 60px，不参与收放。
    fn term_toggle_host_sidebar(&mut self) {
        let collapsed = !self.term.host_sidebar_collapsed;
        self.term.host_sidebar_collapsed = collapsed;
        let mut auth = self.store.auth.clone();
        auth.term_host_sidebar_collapsed = collapsed;
        self.store.set_auth(auth);
        self.term_apply_size();
    }

    /// 主机边栏当前占的宽度：展开 220px，收起 0（画布和 SFTP 双栏
    /// 占满腾出来的宽度）。和 `term_host_sidebar()` 的渲染条件是
    /// 同一个状态，格子数和画布实际像素不会对不上。
    fn term_host_sidebar_width(&self) -> f32 {
        if self.term.host_sidebar_collapsed {
            0.0
        } else {
            TERM_HOST_SIDEBAR_W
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
            - self.term_host_sidebar_width()
            - 8.0)
            .max(100.0);
        let h = (self.term.window_size.height
            - TITLE_BAR_H
            - STATUS_BAR_H
            - if self.show_panel { PANEL_H } else { 0.0 }
            - TERM_STATUS_H
            - 32.0
            - 10.0)
            .max(60.0);
        Size::new(w, h)
    }

    /// 主区能放下的格子数（和渲染用的 cell_size 同一套数学）。
    fn term_size(&self) -> (u16, u16) {
        cols_rows_for(self.term_area_size(), FONT_SIZE)
    }

    /// 按当前窗口尺寸重算 PTY：每个会话都 resize
    ///（TermState::resize 尺寸没变时是空操作）。
    fn term_apply_size(&mut self) {
        let (cols, rows) = self.term_size();
        for session in self.term.sessions.sessions.iter_mut() {
            session.term.resize(cols, rows);
            let _ = session.handle.control.send(SessionControl::Resize {
                cols: cols as u32,
                rows: rows as u32,
            });
        }
    }

    /// 每 300ms Tick 里 drain 每个会话的事件（只在终端页调）：
    /// Output → feed 进对应会话的 TermState；Exited / Error → 该会话
    /// 的 SessionStatus（列表里显示“已退出”/报错，状态行也写一句）。
    /// SSH 会话：收到第一批输出 = shell 已打开，连接成功，extra 的
    /// status 变“已连接”；出错/退出后 extra 删掉（提问通道随之关闭），
    /// 会话本身留在列表里等用户 × 掉，表单不用再藏起来——SSH 页签的
    /// 表单和已保存主机列表本来就一直显示。SFTP 绑在这路会话上时先断开。
    /// 回滚时保持位置不动：alacritty 的 scroll_up 在 display_offset != 0
    /// 时会自动把偏移量往上顶，feed 不用额外处理。
    fn term_poll_events(&mut self) {
        // 先只收事件、记结果：sessions 和 ssh_extras 是 TermUi 里两个
        // 并列的字段，循环里同时借会打架，所以收完再统一处理。
        struct Drained {
            id: u64,
            got_output: bool,
            exited: Option<Option<i32>>,
            error: Option<String>,
        }
        let mut drained = Vec::new();
        for session in self.term.sessions.sessions.iter_mut() {
            let mut item = Drained {
                id: session.id,
                got_output: false,
                exited: None,
                error: None,
            };
            while let Ok(ev) = session.handle.events.try_recv() {
                match ev {
                    TermEvent::Output(bytes) => {
                        item.got_output = true;
                        // Feed + forward terminal replies (DSR/DA) to
                        // the session input in the same drain pass.
                        session.feed_output(&bytes);
                    }
                    TermEvent::Exited(code) => {
                        item.exited = Some(code);
                        if let Some(status) = SessionStatus::from_event(&TermEvent::Exited(code))
                        {
                            session.status = status;
                        }
                    }
                    TermEvent::Error(msg) => {
                        item.error = Some(msg.clone());
                        if let Some(status) =
                            SessionStatus::from_event(&TermEvent::Error(msg))
                        {
                            session.status = status;
                        }
                    }
                }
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
        // 主机去重（host+port+user）后存进 hosts.json，只存名字+三项，不存密码。
        // 名字非空才记名字：空名字的主机不占名字位，边栏显示 user@host:port。
        let saved_name = self.term.ssh_form.name.trim().to_string();
        self.term_remember_host(saved_name, host, port, user);
        // 密码/口令只留在内存里用一次，弹窗关了就清掉，不留着。
        self.term.ssh_form.password.clear();
        self.term.status_line = "正在连接…".to_string();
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
            Ok(entries) => {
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
                        Ok(entries) => {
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
        let right = column![
            container(self.tg_video_card()).height(Length::FillPortion(3)),
            self.tg_queue_toolbar(),
            container(self.tg_queue_list()).height(Length::FillPortion(2)),
        ]
        .spacing(8)
        .width(Fill)
        .height(Fill);
        col = col.push(
            row![self.tg_dialogs_pane(), right]
                .spacing(10)
                .height(Fill),
        );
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
            row![
                text("● 已登录").size(12.5),
                text(format!("{} · 保存到 {}", self.tg.phone, dir_txt)).size(11.5),
                space::horizontal(),
                tip_text(button(text("保存目录…").size(11.5)).on_press(Message::TgPickSaveDir), "选择 TG 视频保存目录"),
                tip_text(button(text("打开目录").size(11.5)).on_press(Message::TgOpenSaveDir), "打开保存目录"),
                tip_text(button(text("刷新群列表").size(11.5)).on_press(Message::TgRefreshDialogs), "刷新群列表"),
                tip_text(button(text("退出登录").size(11.5)).on_press(Message::TgLogout), "退出登录 Telegram"),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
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
                    .padding(6)
                    .width(Length::Fixed(110.0))
                    .into(),
            ),
            field(
                "api_hash",
                "与 api_id 同页获取",
                text_input("32 位哈希", &self.tg.api_hash)
                    .on_input(Message::TgApiHash)
                    .padding(6)
                    .width(Length::Fixed(200.0))
                    .into(),
            ),
            field(
                "手机号",
                "带国家码，如 +86…",
                text_input("+86 138…", &self.tg.phone)
                    .on_input(Message::TgPhone)
                    .padding(6)
                    .width(Length::Fixed(150.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                tip_text(
                    button(text("发送验证码").size(12))
                        .style(ghost_style)
                        .on_press_maybe((!busy).then_some(Message::TgSendCode)),
                    "发送验证码",
                ),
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
                    .padding(6)
                    .width(Length::Fixed(180.0))
                    .into(),
            ),
            column![
                text("").size(10.5),
                tip_text(
                    button(text("选择…").size(11.5))
                        .style(ghost_style)
                        .on_press(Message::TgPickSaveDir),
                    "选择保存目录",
                ),
                text("").size(10),
            ]
            .spacing(2),
            field(
                "验证码",
                "Telegram 官方账号发来",
                text_input("5 位数字", &self.tg.code)
                    .on_input(Message::TgCode)
                    .padding(6)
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
                    .padding(6)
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
                tip_text(
                    button(text("登录").size(12))
                        .on_press_maybe(
                            (!busy && !self.tg.code.trim().is_empty())
                                .then_some(Message::TgSignIn),
                        )
                        .style(button::primary),
                    "登录 Telegram",
                ),
                text("").size(10),
            ]
            .spacing(2),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Top);
        let mut col = column![
            row1,
            row2,
            text("会话只存本机 ~/.hapcd，首次登录后免重复登录；桌面版配置会自动搬入，不用重填。")
                .size(11),
        ]
        .spacing(8);
        if busy {
            col = col.push(text("正在联系 Telegram…").size(12));
        }
        container(col)
            .padding([10, 12])
            .style(container::rounded_box)
            .width(Fill)
            .into()
    }

    /// 左侧频道/群列表（点选加载视频）。
    fn tg_dialogs_pane(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(2);
        if self.tg.authorized != Some(true) {
            list = list.push(text("登录后这里显示你的频道与群。").size(12));
        } else if self.tg.dialogs.is_empty() {
            list = list.push(text("还没有群列表，点右上角「刷新群列表」。").size(12));
        } else {
            for d in self.tg.dialogs.iter() {
                let selected = self.tg.selected_group == Some(d.id);
                let btn = button(text(truncate_name(&d.name)).size(12.5))
                    .width(Fill)
                    .padding([6, 10])
                    .on_press(Message::TgGroupSelected(TgGroupOpt {
                        id: d.id,
                        name: d.name.clone(),
                    }));
                list = list.push(btn.style(nav_style(selected)));
            }
        }
        container(
            column![
                row![
                    text("频道 / 群").size(12.5),
                    space::horizontal(),
                    text(format!("{} 个", self.tg.dialogs.len())).size(11),
                ]
                .align_y(iced::alignment::Vertical::Center),
                scrollable(list).height(Fill),
            ]
            .spacing(6),
        )
        .width(Length::Fixed(280.0))
        .height(Fill)
        .padding(10)
        .style(container::rounded_box)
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
        // 0.8.1：提示说明按哪一列排序（按钮本身只显示列名 + 方向箭头）。
        tip(
            button(text(format!("{label}{mark}")).size(12))
                .style(button::text)
                .width(Length::Fixed(width))
                .on_press(Message::TgSort(key)),
            text(format!("按{label}排序")).size(12),
            tooltip::Position::Top,
        )
    }

    /// 0.7.3：标题列里标题文本的可用宽度（px）。窗口宽 − dock 60
    /// − 页面 padding 32 − 卡片 padding 20 − 表框 2 − 日期/大小/
    /// 消息 id 三列（固定宽 + 单元格内边距 16）− 列间隙 3
    /// − 标题单元格内边距 16 − 复选框及间距 24 − 安全余量 8。
    /// 多扣 8px 安全余量：宁可多截一个字，也不让标题溢出换行。
    fn tg_title_text_width(&self) -> f32 {
        let w = self.term.window_size.width;
        // 0.9.0：TG 页在新外壳里，宽度还要扣工具侧栏与检查器。
        let fixed = MAIN_SIDEBAR_W
            + TOOL_SIDEBAR_W
            + 280.0
            + 32.0
            + 20.0
            + 2.0
            + (Self::TG_DATE_W + 16.0)
            + (Self::TG_SIZE_W + 16.0)
            + (Self::TG_ID_W + 16.0)
            + 3.0
            + 16.0
            + 24.0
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
        let title = if self.tg.selected_group_name.is_empty() {
            "视频".to_string()
        } else {
            format!("视频 — {}", self.tg.selected_group_name)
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
            } else {
                "上面选一个群，这里列出它最近 500 条里的视频（大于 5MB 的）。"
            };
            text(msg).size(12).into()
        };
        let n_sel = self.tg.video_selected.len();
        let has_sel = n_sel > 0;
        let buttons = row![
            tip_text(button(text(format!("下载选中（{n_sel}）")).size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(has_sel.then_some(Message::TgDownloadSelected)), "下载选中"),
            tip_text(button(text("加入队列").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(has_sel.then_some(Message::TgQueueAddSelected)), "加入队列"),
            tip_text(button(text("全选").size(11.5)).padding([4, 8]).style(ghost_style).on_press(Message::TgSelectAll), "全选"),
            tip_text(button(text("清空选择").size(11.5)).padding([4, 8]).style(ghost_style).on_press(Message::TgClearSelection), "清空选择"),
        ]
        .spacing(8);
        container(
            column![
                row![
                    text(title).size(14),
                    space::horizontal(),
                    text("搜索：").size(12),
                    text_input("消息 id 或标题", &self.tg.video_search)
                        .on_input(Message::TgVideoSearch)
                        .width(Length::Fixed(160.0))
                        .padding(6),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                table,
                buttons,
            ]
            .spacing(8),
        )
        .padding(10)
        .style(container::rounded_box)
        .width(Fill)
        .height(Length::FillPortion(3))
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
                .padding([4, 8])
                .width(Fill),
                container(text(date).size(12).width(Length::Fixed(Self::TG_DATE_W)))
                    .style(tg_grid_cell_style)
                    .padding([4, 8]),
                container(text(size).size(12).width(Length::Fixed(Self::TG_SIZE_W)))
                    .style(tg_grid_cell_style)
                    .padding([4, 8]),
                container(
                    text(format!("#{msg_id}"))
                        .size(12)
                        .width(Length::Fixed(Self::TG_ID_W))
                )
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
            tip_text(button(text("开始下载").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(any_waiting.then_some(Message::TgQueueStart)), "开始下载"),
            tip_text(button(text("全部暂停").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(any_active.then_some(Message::TgQueuePauseAll)), "全部暂停"),
            tip_text(button(text("全部继续").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(any_paused.then_some(Message::TgQueueResumeAll)), "全部继续"),
            tip_text(button(text("重试失败").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(any_paused.then_some(Message::TgQueueRetryFailed)), "重试失败"),
            tip_text(button(text("清空已完成").size(11.5)).padding([4, 8]).style(ghost_style)
                .on_press_maybe(any_done.then_some(Message::TgQueueClearCompleted)), "清空已完成"),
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
            .height(Length::FillPortion(2))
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
                tip_text(button(text("定位")).on_press(Message::TgQueueReveal(q.out_path.clone())), "定位文件"),
            );
        }
        match q.status.as_str() {
            "下载中" => {
                actions = actions
                    .push(tip_text(button(text("暂停")).on_press(Message::TgQueuePause(q.msg_id)), "暂停"));
            }
            "已暂停" => {
                actions = actions
                    .push(tip_text(button(text("继续")).on_press(Message::TgQueueResume(q.msg_id)), "继续"));
            }
            "失败" => {
                actions = actions
                    .push(tip_text(button(text("重试")).on_press(Message::TgQueueRetry(q.msg_id)), "重试"));
            }
            _ => {}
        }
        if q.status != "下载中" {
            actions = actions
                .push(tip_text(button(text("删除")).on_press(Message::TgQueueRemove(q.msg_id)), "删除"));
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

    /// 标题栏里显示的页面名：非终端页显示名字，终端页显示会话标签
    ///（不是名字），所以返回 None。测试直接断言这个函数，不用去
    /// 拆 Element 树。
    fn title_bar_page_name(&self) -> Option<&'static str> {
        match self.page {
            Page::Tasks => Some("下载"),
            Page::Telegram => Some("Telegram"),
            Page::Extensions => Some("扩展"),
            Page::Activity => Some("活动"),
            Page::Terminal => None,
        }
    }

    /// 窗口级标题栏行（0.8.0：36px 全宽，横跨 dock + 内容区；照 spike
    /// 验证过的机制——decorations 保持 true 原生窗口，macOS 三行
    /// PlatformSpecific 透明标题栏，真红绿灯 + 原生圆角都在）。
    /// 终端页 = 0.7.1 的 term_tab_bar 整个搬上来：收起边栏按钮 → 会话
    /// 标签横向滚动 → ＋新建，右端“断开”+“文件传输”，逻辑一字不动；
    /// 其他页 = 页面名 + 右侧空白。macOS 上行首留 88px 空白避开红绿灯
    ///（其他平台 0），空白区（88px 避让区 + 标签与右端按钮之间的剩余
    /// 空间）是拖动区：按下拖窗口、双击最大化/还原。
    /// 样式不画底色块（不用 rounded_box、不用深色块），和主题底色融为
    /// 一体，看起来像原生标题栏区。
    /// 关键坑（spike 实测）：不要把整个标签包进一个 mouse_area，会吃掉
    /// × 按钮的点击——标签文字是 button、× 是外面的独立 button 并列
    /// 在 row 里（term_session_tabs 原样保留这个结构，这里只负责搬运）。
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
        match self.title_bar_page_name() {
            None => {
                // 终端页：0.7.1 term_tab_bar 的内容原样搬上来。
                // 收起边栏按钮：收起后按钮还在标题栏里，随时叫回边栏。
                let collapse = tooltip(
                    button(icon(Icon::SidebarCollapse, 16.0))
                        .on_press(Message::TermToggleHostSidebar)
                        .padding([4, 8])
                        .style(button::secondary),
                    text(host_sidebar_toggle_tooltip(self.term.host_sidebar_collapsed))
                        .size(12),
                    tooltip::Position::Bottom,
                )
                .style(tooltip_style);
                bar = bar.push(collapse);
                bar = bar.push(self.term_session_tabs());
                // ＋ 钉在滚动区外面：标签多了横向滚动时 ＋ 不会被推出可视区。
                let add = tooltip(
                    button(icon(Icon::Plus, 14.0))
                        .on_press(Message::TermNewLocal)
                        .padding([4, 10])
                        .style(button::secondary),
                    text("新建本地终端").size(12),
                    tooltip::Position::Bottom,
                )
                .style(tooltip_style);
                bar = bar.push(add);
                // 右端：断开 + 文件传输。
                let mut right = row![].spacing(8).align_y(iced::alignment::Vertical::Center);
                let active_is_ssh = self
                    .term
                    .sessions
                    .active_id
                    .and_then(|id| self.term.sessions.get(id))
                    .is_some_and(|s| s.kind == TermSessionKind::Ssh);
                if active_is_ssh {
                    right = right.push(
                        tip_text(button(text("断开"))
                            .on_press(Message::TermSshDisconnect)
                            .padding([4, 10])
                            .style(button::secondary), "断开 SSH 连接"),
                    );
                }
                // 文件传输按钮：图标 + 短文字；SFTP 开着时图标用主题强调色标出活动态。
                let sftp_icon = if self.term.show_sftp {
                    icon_colored(
                        Icon::FileTransfer,
                        16.0,
                        Some(self.theme().palette().primary),
                    )
                } else {
                    icon(Icon::FileTransfer, 16.0)
                };
                right = right.push(
                    tip_text(button(
                        row![sftp_icon, text("文件传输").size(12)]
                            .spacing(6)
                            .align_y(iced::alignment::Vertical::Center),
                    )
                    .on_press(Message::TermSftpToggle)
                    .padding([4, 10])
                    .style(if self.term.show_sftp {
                        button::primary
                    } else {
                        button::secondary
                    }), "打开文件传输"),
                );
                bar = bar.push(right);
            }
            Some(name) => {
                bar = bar.push(container(text(name).size(14)).padding([0, 12]));
            }
        }
        bar = bar.push(drag_spacer);
        container(bar)
            .width(Fill)
            .height(Length::Fixed(TITLE_BAR_H))
            .into()
    }

    /// 终端页（0.5.0，ShellS 风格；0.6.0 加主机边栏收起；0.8.0 标签栏
    /// 搬进窗口级标题栏，见 `title_bar_row()`）：左侧 220px 主机边栏
    /// （可收起，收起后画布/SFTP 占满腾出来的宽度）+ 右侧列（画布或
    /// SFTP 双栏、底部状态行）。
    /// 会话标签在顶上的标题栏里：每个会话一个圆角标签（名字 + 状态短
    /// 文字，选中态高亮），× 只关那一个；末尾 ＋ 新建一个本地终端；
    /// 标签多了横向滚动。标题栏最右是“文件传输”按钮，主区域在画布和
    /// SFTP 之间切换。收起按钮在标题栏最左（不在边栏里），收起后按钮
    /// 还在，随时能叫回边栏。
    fn terminal_page(&self) -> Element<'_, Message> {
        let content: Element<'_, Message> = if self.term.show_sftp {
            self.term_sftp_view()
        } else {
            match self
                .term
                .sessions
                .active_id
                .and_then(|id| self.term.sessions.get(id))
            {
                Some(session) => self.term_canvas_wrapped(&session.term),
                None => container(
                    text("没有会话，点 ＋ 新建一个本地终端，或从左侧选一台已保存的主机连上。")
                        .size(14),
                )
                .padding(16)
                .width(Fill)
                .height(Fill)
                .into(),
            }
        };
        // 0.8.0：标签栏搬进窗口级标题栏（title_bar_row），这里只剩内容；
        // 标签栏和内容之间的 8px 间距随之消失，term_area_size 高度公式
        // 改成“窗口高 − 96”。
        let main_col = column![content].height(Fill).width(Fill);
        // 主机边栏收起时整个不渲染（不是压成 0 宽），主区占满腾出来的宽度；
        // 格子数按 `term_area_size()`（收起态不扣 220px）重算。
        let mut main_row = row![].spacing(8).height(Fill);
        if !self.term.host_sidebar_collapsed {
            main_row = main_row.push(self.term_host_sidebar());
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

    /// 新开一路会话后把标签栏滚到最右，让刚激活的新标签可见
    ///（标签多了横向滚动时默认停在最左，新标签会被藏在滚动区外）。
    fn term_tabs_scroll_to_end() -> Task<Message> {
        iced::widget::operation::snap_to_end("term-tab-bar")
    }

    /// 终端页的会话标签横向滚动区（0.7.0：从旧 term_tab_bar 拆出来；
    /// 0.8.0：由窗口级标题栏 `title_bar_row()` 渲染；收起边栏按钮、
    /// ＋ 新建、断开、文件传输都在标题栏里，这里只剩 tab 本身）：
    /// 每个会话（本地或 SSH）一个标签，显示名字 + 状态短文字
    /// （运行中 / 正在连接… / 已退出 / 错误，沿用
    /// `term_active_state_short` 的短状态逻辑，按会话算），× 关闭，
    /// 点标签切换。标签多了放不下时横向滚动（Iced scrollable 横向），
    /// id "term-tab-bar" 保留，新会话后 `term_tabs_scroll_to_end()`
    /// 滚到最右。宽度占标题栏剩余空间的 3/4（FillPortion(3)，拖动区
    /// 占 1/4），标签多了还有地方，空白拖动区也始终留一块。
    /// 注意：标签文字是 button、× 是外面的独立 button 并列在 row 里——
    /// 不能把整个标签包进一个 mouse_area，会吃掉 × 的点击（spike 实测）。
    fn term_session_tabs(&self) -> Element<'_, Message> {
        let mut tabs = row![].spacing(6);
        for session in &self.term.sessions.sessions {
            let status = self.term_session_state_short(session);
            let active = Some(session.id) == self.term.sessions.active_id;
            let label = button(
                row![
                    text(session.name.clone()).size(12),
                    text(status).size(11),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
            )
            .on_press(Message::TermSessionSwitch(session.id))
            .padding([4, 8]);
            let label = label.style(nav_style(active));
            let close = button(icon(Icon::Close, 12.0))
                .on_press(Message::TermSessionClose(session.id))
                .padding([4, 6]);
            let close = close.style(nav_style(active));
            tabs = tabs.push(
                // 0.8.1：标签按钮补“切换到这个会话”、× 补“关闭这个会话”。
                container(
                    row![
                        tip_text(label, "切换到这个会话"),
                        tip_text(close, "关闭这个会话")
                    ]
                    .spacing(0),
                )
                .style(container::rounded_box)
                .padding(0),
            );
        }
        scrollable(tabs)
            .id(iced::widget::Id::new("term-tab-bar"))
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default(),
            ))
            .height(Fill)
            .width(Length::FillPortion(3))
            .into()
    }

    /// 左侧主机边栏（固定 220px）：搜索框（放大镜图标 + 输入框）+
    /// “新建主机”按钮（图标 + 短文字）+ 已保存主机列表。点一行就连上（新开 SSH 会话标签，不顶掉已有
    /// 的）；每行一个小 × 删除（内存和 hosts.json 一起删）。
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
        let mut list = column![].spacing(4);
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
            let row_btn = button(label_col)
                .on_press(Message::TermSshSavedConnect(i))
                .style(button::text)
                .width(Fill);
            list = list.push(
                row![
                    // 0.8.1：整行就是连接按钮，补“连接这台主机”。
                    tip_text(row_btn, "连接这台主机"),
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
                        .padding(6)
                        .width(Fill),
                ]
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center),
                tip_text(button(
                    row![icon(Icon::NewHost, 16.0), text("新建主机").size(13)]
                        .spacing(6)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .on_press(Message::TermNewHost)
                .style(button::primary)
                .width(Fill), "新建主机"),
                scrollable(list).height(Fill).width(Fill),
                text(format!("会话 {} 个", self.term.sessions.len())).size(11),
            ]
            .spacing(8)
            .height(Fill),
        )
        .width(Length::Fixed(TERM_HOST_SIDEBAR_W))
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
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("主机：").size(14).width(Length::Fixed(80.0)),
                text_input("example.com 或 IP", &f.host)
                    .on_input(Message::TermSshHost)
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("端口：").size(14).width(Length::Fixed(80.0)),
                text_input("22", &f.port)
                    .on_input(Message::TermSshPort)
                    .padding(6)
                    .width(Length::Fixed(80.0)),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            row![
                text("用户名：").size(14).width(Length::Fixed(80.0)),
                text_input("root", &f.user)
                    .on_input(Message::TermSshUser)
                    .padding(6)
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
                .width(Length::Fixed(140.0)),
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
                            .padding(6)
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
                            .padding(6)
                            .width(Fill),
                        tip_text(button(text("浏览…")).on_press(Message::TermSshPickKey), "浏览密钥文件"),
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
                            .padding(6)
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
                tip_text(button(text("取消")).on_press(Message::TermNewHostCancel), "取消"),
                tip_text(button(text("连接"))
                    .on_press_maybe(can_connect.then_some(Message::TermSshConnect))
                    .style(button::primary), "连接"),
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
    fn term_canvas_wrapped<'a>(&self, term: &'a TermState) -> Element<'a, Message> {
        mouse_area(term_canvas(term))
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

    /// SFTP 页签：没连 SSH 时只显示提示；连上了显示双栏 + 进度 + 历史。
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
                tip_text(button(text("重新连接")).on_press(Message::SftpOpen), "重新连接 SFTP")
            } else {
                tip_text(button(text("断开 SFTP")).on_press(Message::SftpDisconnect), "断开 SFTP")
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
            tip_text(button(text("↓ 下载到本地"))
                .on_press_maybe(
                    (!sftp.busy
                        && sftp.connected
                        && sftp.remote_selected.is_some())
                    .then_some(Message::SftpDownload),
                )
                .style(button::primary), "下载到本地"),
            tip_text(button(text("↑ 上传到远程"))
                .on_press_maybe(
                    (!sftp.busy && sftp.connected && sftp.local_selected.is_some())
                        .then_some(Message::SftpUpload),
                )
                .style(button::primary), "上传到远程"),
            if sftp.busy {
                tip_text(button(text("取消传输")).on_press(Message::SftpCancel), "取消传输")
            } else {
                tip_text(button(text("取消传输")), "取消传输")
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
            // 0.8.1：行按钮就是文件名本身，提示说明点一下是选中（目录/文件）。
            let row_tip = if entry.is_dir { "选中此目录" } else { "选中此文件" };
            list = list.push(tip_text(btn, row_tip));
        }
        let enter_row = row![
            tip_text(button(text("进入选中目录"))
                .on_press_maybe(
                    sftp.local_selected
                        .and_then(|i| sftp.local_entries.get(i))
                        .is_some_and(|e| e.is_dir)
                        .then_some(Message::SftpLocalEnter),
                ), "进入选中目录"),
            text("点一行选中它，目录再点“进入选中目录”。").size(12),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        container(
            column![
                row![
                    text("本地").size(14),
                    space::horizontal(),
                    tip_text(button(text("上级")).on_press(Message::SftpLocalUp), "返回上级目录"),
                    tip_text(button(text("刷新")).on_press(Message::SftpLocalRefresh), "刷新"),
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
            // 0.8.1：同本地栏，提示说明点一下是选中（目录/文件）。
            let row_tip = if entry.is_dir { "选中此目录" } else { "选中此文件" };
            list = list.push(tip_text(btn, row_tip));
        }
        let enter_row = row![
            tip_text(button(text("进入选中目录"))
                .on_press_maybe(
                    sftp.remote_selected
                        .and_then(|i| sftp.remote_entries.get(i))
                        .is_some_and(|e| e.is_dir)
                        .then_some(Message::SftpRemoteEnter),
                ), "进入选中目录"),
            text("点一行选中它，目录再点“进入选中目录”。").size(12),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        container(
            column![
                row![
                    text("远程").size(14),
                    space::horizontal(),
                    tip_text(button(text("上级")).on_press(Message::SftpRemoteUp), "返回上级目录"),
                    tip_text(button(text("刷新")).on_press(Message::SftpRemoteRefresh), "刷新"),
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
            // 0.8.1：提示就是按钮文字本身（label 是 String，text() 直接收走，不借用）。
            row_btns = row_btns.push(tip(btn, text(label).size(12), tooltip::Position::Top));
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
                    tip_text(button(text("取消")).on_press(Message::TermPromptCancel), "取消"),
                    tip_text(button(text("信任并保存"))
                        .on_press(Message::TermPromptTrust)
                        .style(button::primary), "信任并保存此主机密钥"),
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
                        tip_text(button(text("取消")).on_press(Message::TermPromptCancel), "取消"),
                        tip_text(button(text("信任并保存"))
                            .on_press(Message::TermPromptTrust)
                            .style(button::primary), "信任并保存此主机密钥"),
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
                    .padding(6),
                row![
                    space::horizontal(),
                    tip_text(button(text("取消")).on_press(Message::TermPromptCancel), "取消"),
                    tip_text(button(text("确定"))
                        .on_press(Message::TermPromptSubmit)
                        .style(button::primary), "确定"),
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
                    .padding(6),
                row![
                    space::horizontal(),
                    tip_text(button(text("取消")).on_press(Message::TermPromptCancel), "取消"),
                    tip_text(button(text("确定"))
                        .on_press(Message::TermPromptSubmit)
                        .style(button::primary), "确定"),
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
                    .push(tip_text(button(text("启动嗅探服务")).on_press(Message::StartServe), "启动嗅探服务"));
            }
            if serve_local {
                serve_row = serve_row
                    .push(text("嗅探服务启动中…（端口 8472，关窗口即停）").size(14));
            } else {
                serve_row = serve_row.push(text("嗅探服务未启动（要抓浏览器视频，先点启动）").size(14));
            }
        }
        if serve_local {
            serve_row = serve_row.push(tip_text(button(text("停止嗅探服务")).on_press(Message::StopServe), "停止嗅探服务"));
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
                                .width(Length::Fixed(140.0)),
                            tip_text(button(text("安装扩展"))
                                .on_press(Message::InstallExtension)
                                .style(button::primary), "安装扩展"),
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

    /// 在线更新面板：有新版本、下载中、编译中、失败时才显示（Idle / 已是最新时不占地方，
    /// “已是最新”只在刚手动查完时显示一行）。下载页顶上和设置高级页共用同一块。
    /// 照 egui 版 show_update_panel。
    fn update_panel(&self) -> Element<'_, Message> {
        let status = self.update_state.status.clone();
        match status {
            UpdateStatus::Idle => space::vertical().height(Length::Fixed(0.0)).into(),
            UpdateStatus::Checking => {
                container(text("正在检查更新…").size(12))
                    .padding(8)
                    .style(container::rounded_box)
                    .into()
            }
            UpdateStatus::UpToDate => {
                container(text("已是最新版本。").size(12))
                    .padding(8)
                    .style(container::rounded_box)
                    .into()
            }
            UpdateStatus::UpdateAvailable { version, notes } => {
                if self.update_state.dismissed {
                    return space::vertical().height(Length::Fixed(0.0)).into();
                }
                let mut col = column![
                    row![
                        text(format!(
                            "发现新版本 {}（当前 {}）",
                            version,
                            crate::update::current_version()
                        ))
                        .size(14),
                        tip_text(button(text("立即更新"))
                            .on_press(Message::UpdateStartDownload(version.clone()))
                            .style(button::primary), "立即更新"),
                        tip_text(button(text("稍后再说")).on_press(Message::UpdateDismiss), "稍后再说"),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                ]
                .spacing(6);
                if !notes.is_empty() {
                    if self.update_state.show_notes {
                        col = col.push(text(notes).size(12));
                        col = col.push(
                            tip_text(button(text("收起更新内容")).on_press(Message::UpdateToggleNotes), "收起更新内容"),
                        );
                    } else {
                        col = col.push(
                            tip_text(button(text("看更新了什么")).on_press(Message::UpdateToggleNotes), "看更新了什么"),
                        );
                    }
                }
                container(col)
                    .padding(10)
                    .style(container::rounded_box)
                    .into()
            }
            UpdateStatus::Downloading {
                version,
                transferred,
                total,
                speed_bps,
            } => {
                let pct = if total > 0 {
                    (transferred as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut col = column![
                    row![
                        text(format!("正在下载新版本 {version}…")).size(14),
                        tip_text(button(text("取消")).on_press(Message::UpdateCancel), "取消"),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                    progress_bar(0.0..=1.0, pct)
                        .girth(Length::Fixed(8.0))
                        .length(Fill),
                ]
                .spacing(6);
                if total > 0 {
                    col = col.push(text(format!(
                        "{}/{}  {}",
                        human_size(transferred),
                        human_size(total),
                        fmt_speed(speed_bps)
                    )));
                } else {
                    col = col.push(text(format!("已下载 {}", human_size(transferred))).size(12));
                }
                container(col)
                    .padding(10)
                    .style(container::rounded_box)
                    .into()
            }
            UpdateStatus::Building { version, line } => container(
                column![
                    row![
                        text(format!("正在编译新版本 {version}（全新编译，一般 2–4 分钟）…"))
                            .size(14),
                        tip_text(button(text("取消")).on_press(Message::UpdateCancel), "取消"),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                    text(line).size(12),
                ]
                .spacing(6),
            )
            .padding(10)
            .style(container::rounded_box)
            .into(),
            UpdateStatus::DownloadFailed { version, message } => container(
                column![
                    text(format!("更新到 {version} 失败：{message}")).size(14),
                    row![
                        tip_text(button(text("重试")).on_press(Message::UpdateRetry), "重试"),
                        tip_text(button(text("关闭")).on_press(Message::UpdateClose), "关闭"),
                    ]
                    .spacing(8),
                ]
                .spacing(6),
            )
            .padding(10)
            .style(container::rounded_box)
            .into(),
            UpdateStatus::ReadyToInstall => container(
                text("新版本已就位，正在重启到新版本…").size(14),
            )
            .padding(10)
            .style(container::rounded_box)
            .into(),
            UpdateStatus::Error(message) => container(
                column![
                    text(format!("检查更新失败：{message}")).size(14),
                    tip_text(button(text("关闭")).on_press(Message::UpdateClose), "关闭"),
                ]
                .spacing(6),
            )
            .padding(10)
            .style(container::rounded_box)
            .into(),
        }
    }

    /// 版本信息弹窗：照 egui 版 show_version_info_window
    ///（应用程序、版本、更新通道、更新状态、数据目录、GitHub）。
    fn version_info_dialog(&self) -> Element<'_, Message> {
        let status_text = match &self.update_state.status {
            UpdateStatus::Idle => "未检查".to_string(),
            UpdateStatus::Checking => "正在检查…".to_string(),
            UpdateStatus::UpToDate => "已是最新版本".to_string(),
            UpdateStatus::UpdateAvailable { version, .. } => format!("发现新版本 {version}"),
            UpdateStatus::Downloading { version, .. } => format!("正在下载新版本 {version}…"),
            UpdateStatus::Building { version, .. } => format!("正在编译新版本 {version}…"),
            UpdateStatus::DownloadFailed { version, message } => {
                format!("更新到 {version} 失败：{message}")
            }
            UpdateStatus::ReadyToInstall => "新版本已就位，正在重启…".to_string(),
            UpdateStatus::Error(message) => format!("检查更新失败：{message}"),
        };
        let data_dir = yt::settings_path()
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        container(
            column![
                text("版本信息").size(20),
                label_row("应用程序", text("HapCD").size(14).into()),
                label_row("版本", text(crate::update::current_version()).size(14).into()),
                label_row("更新通道", text("稳定版（main 分支）").size(14).into()),
                label_row("更新状态", text(status_text).size(14).into()),
                label_row(
                    "数据目录",
                    row![
                        text(data_dir).size(12).width(Fill),
                        tip_text(button(text("打开")).on_press(Message::OpenDataDir), "打开数据目录"),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center)
                    .into(),
                ),
                label_row(
                    "GitHub",
                    tip_text(button(text("github.com/dardiao/HapCD"))
                        .on_press(Message::OpenGithub), "在浏览器中打开 GitHub"),
                ),
                row![
                    space::horizontal(),
                    tip_text(button(text("关闭"))
                        .on_press(Message::HideVersionInfo)
                        .style(button::primary), "关闭"),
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

    /// 任务详情弹窗：文件名、链接、状态、进度、速度、时间、保存路径、错误 + 操作按钮。
    /// 照 egui 版 show_detail_modal；任务不在了就提示一句、只留关闭。
    fn detail_dialog(&self, id: usize) -> Element<'_, Message> {
        let task = self
            .store
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned();
        let Some(t) = task else {
            return container(
                column![
                    text("任务详情").size(20),
                    text("这个任务已经不在列表里了。").size(14),
                    row![
                        space::horizontal(),
                        tip_text(button(text("关闭"))
                            .on_press(Message::HideDetail)
                            .style(button::primary), "关闭"),
                    ]
                    .spacing(8),
                ]
                .spacing(12),
            )
            .width(Length::Fixed(520.0))
            .padding(16)
            .style(container::rounded_box)
            .into();
        };
        let progress = if t.total > 0 {
            format!(
                "{}/{}（{:.1}%）",
                human_size(t.downloaded),
                human_size(t.total),
                t.downloaded as f64 / t.total as f64 * 100.0
            )
        } else {
            human_size(t.downloaded)
        };
        let speed = if t.status == "下载中" {
            t.speed.clone()
        } else if t.avg_bps > 0.0 {
            format!("平均 {}", fmt_speed(t.avg_bps))
        } else {
            "--".to_string()
        };
        let mut actions = row![].spacing(8);
        match t.status.as_str() {
            "下载中" => {
                actions = actions.push(tip_text(button(text("暂停")).on_press(Message::PauseTask(id)), "暂停"));
                actions = actions.push(tip_text(button(text("取消")).on_press(Message::CancelTask(id)), "取消"));
            }
            "已暂停" => {
                actions = actions.push(tip_text(button(text("继续")).on_press(Message::ResumeTask(id)), "继续"));
                actions = actions.push(tip_text(button(text("取消")).on_press(Message::CancelTask(id)), "取消"));
            }
            "失败" | "已取消" => {
                actions = actions.push(tip_text(button(text("重试")).on_press(Message::RetryTask(id)), "重试"));
            }
            "完成" => {
                actions = actions
                    .push(tip_text(button(text("定位文件")).on_press(Message::RevealFile(t.out.clone())), "定位文件"));
            }
            _ => {}
        }
        if !t.deleted {
            actions = actions.push(tip_text(button(text("删除")).on_press(Message::DeleteTask(id)), "删除"));
        }
        container(
            column![
                text("任务详情").size(20),
                label_row("文件名", text(task_display_name(&t)).size(14).into()),
                label_row("链接", text(t.url.clone()).size(12).into()),
                label_row("状态", text(t.status.clone()).size(14).into()),
                label_row("进度", text(progress).size(14).into()),
                label_row("速度", text(speed).size(14).into()),
                label_row("时间", text(eta_text(&t)).size(14).into()),
                label_row("保存到", text(t.out.clone()).size(12).into()),
                if t.error.is_empty() {
                    label_row("错误", text("--").size(14).into())
                } else {
                    label_row("错误", text(t.error.clone()).size(14).into())
                },
                row![
                    actions,
                    space::horizontal(),
                    tip_text(button(text("关闭"))
                        .on_press(Message::HideDetail)
                        .style(button::primary), "关闭"),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(520.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    /// 分类筛选下拉（已完成页“全部”/下载记录页“所有资源”共用，照 egui 版）。
    fn category_filter(&self) -> Element<'_, Message> {
        let cats = if self.store.auth.categories.is_empty() {
            yt::default_categories()
        } else {
            self.store.auth.categories.clone()
        };
        let all_label = if self.tab == MainTab::Done {
            "全部"
        } else {
            "所有资源"
        };
        let options: Vec<String> = std::iter::once(all_label.to_string())
            .chain(cats.iter().map(|c| c.name.clone()))
            .collect();
        let selected = self.cat_filter.clone().unwrap_or_else(|| all_label.to_string());
        pick_list(options, Some(selected), move |label| {
            if label == all_label {
                Message::CatFilter(None)
            } else {
                Message::CatFilter(Some(label))
            }
        })
        .into()
    }

    /// 新建任务弹窗内容：链接 + 保存路径（浏览…）+ 重命名 + 线程数/限速 + 两个勾选。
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
                        .padding(6),
                ]
                .spacing(4),
                column![
                    text("保存路径").size(12),
                    row![
                        text_input("默认下载目录", &self.create_form.dir)
                            .on_input(Message::CreateDir)
                            .on_submit(Message::SubmitCreate)
                            .padding(6)
                            .width(Fill),
                        tip_text(button(text("浏览…"))
                            .on_press(Message::PickFolder(PickTarget::CreateDir)), "浏览文件夹"),
                    ]
                    .spacing(8),
                ]
                .spacing(4),
                column![
                    text("重命名（可选）").size(12),
                    text_input("不填就用链接里的文件名", &self.create_form.rename)
                        .on_input(Message::CreateRename)
                        .on_submit(Message::SubmitCreate)
                        .padding(6),
                ]
                .spacing(4),
                row![
                    column![
                        text("线程数").size(12),
                        text_input("", &self.create_form.threads)
                            .on_input(Message::CreateThreads)
                            .padding(6)
                            .width(Length::Fixed(80.0)),
                    ]
                    .spacing(4),
                    column![
                        text("限速（可选，如 1M）").size(12),
                        text_input("", &self.create_form.limit)
                            .on_input(Message::CreateLimit)
                            .padding(6)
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
                    tip_text(button(text("取消")).on_press(Message::HideCreate), "取消"),
                    tip_text(button(text("确定"))
                        .on_press(Message::SubmitCreate)
                        .style(button::primary), "确定"),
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

    /// 设置弹窗：4 个页签，改动立刻同步到仓储（Tick 写回 settings.json）。
    fn settings_dialog(&self) -> Element<'_, Message> {
        let mut tabs_row = row![].spacing(8);
        for (tab, label) in SettingsTab::ALL {
            let btn = button(text(*label)).on_press(Message::SettingsTab(*tab));
            let btn = if *tab == self.settings_tab {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            // 0.8.1：提示就是页签名本身。
            tabs_row = tabs_row.push(tip_text(btn, label));
        }
        let content = match self.settings_tab {
            SettingsTab::General => self.settings_general(),
            SettingsTab::Notify => self.settings_notify(),
            SettingsTab::Plugins => self.settings_plugins(),
            SettingsTab::Advanced => self.settings_advanced(),
        };
        container(
            column![
                text("设置").size(20),
                tabs_row,
                content,
                row![
                    space::horizontal(),
                    tip_text(button(text("关闭"))
                        .on_press(Message::HideSettings)
                        .style(button::primary), "关闭"),
                ]
                .spacing(8),
            ]
            .spacing(12),
        )
        .width(Length::Fixed(560.0))
        .padding(16)
        .style(container::rounded_box)
        .into()
    }

    fn settings_general(&self) -> Element<'_, Message> {
        let mode_first = self.settings_draft.download_mode == "first";
        let mode_btn = |label: &'static str, active: bool, mode: &'static str| {
            let btn =
                button(text(label)).on_press(Message::SetDownloadMode(mode.to_string()));
            // 0.8.1：提示就是模式名本身。
            let btn = tip_text(
                if active {
                    btn.style(button::primary)
                } else {
                    btn.style(button::text)
                },
                label,
            );
            btn
        };
        column![
            column![
                text("默认下载目录").size(12),
                row![
                    text_input("默认下载目录", &self.settings_draft.out_dir)
                        .on_input(Message::SetOutDir)
                        .padding(6)
                        .width(Fill),
                    tip_text(button(text("浏览…"))
                        .on_press(Message::PickFolder(PickTarget::SettingsOutDir)), "浏览文件夹"),
                ]
                .spacing(8),
            ]
            .spacing(4),
            column![
                text("下载模式").size(12),
                row![
                    mode_btn("下载优先", mode_first, "first"),
                    mode_btn("限速下载", !mode_first, "limited"),
                    text("全局限速").size(12),
                    text_input("如 1M", &self.settings_draft.global_limit)
                        .on_input(Message::SetGlobalLimit)
                        .padding(6)
                        .width(Length::Fixed(100.0)),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(4),
            row![
                column![
                    text("同时下载数").size(12),
                    text_input("", &self.max_concurrent_text)
                        .on_input(Message::SetMaxConcurrent)
                        .padding(6)
                        .width(Length::Fixed(80.0)),
                ]
                .spacing(4),
                column![
                    text("默认线程数").size(12),
                    text_input("", &self.threads_text)
                        .on_input(Message::SetThreads)
                        .padding(6)
                        .width(Length::Fixed(80.0)),
                ]
                .spacing(4),
            ]
            .spacing(12),
            checkbox(self.settings_draft.auto_resume).label("启动时自动开始未完成的任务")
                .on_toggle(Message::SetAutoResume),
            checkbox(self.settings_draft.auto_classify
            ).label("按文件类型自动分类到子目录")
            .on_toggle(Message::SetAutoClassify),
            self.theme_color_row(),
        ]
        .spacing(12)
        .into()
    }

    /// 主题色 8 个点（绿/红/玫红/橙/青/蓝/琥珀/紫），点一下就换肤（照 egui 版 theme_color_dots）。
    /// 圆点是带颜色背景的小按钮，当前选中的那个带一圈描边。
    fn theme_color_row(&self) -> Element<'_, Message> {
        let dark = self.is_dark();
        let mut dots = row![text("主题色：").size(12)].spacing(6);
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
            // 0.8.1：圆点本身没有文字，提示报出颜色名。
            dots = dots.push(tip(
                btn,
                text(format!("主题色：{name}")).size(12),
                tooltip::Position::Top,
            ));
        }
        dots.align_y(iced::alignment::Vertical::Center).into()
    }

    fn settings_notify(&self) -> Element<'_, Message> {
        column![
            checkbox(self.settings_draft.desktop_notify
            ).label("任务完成 / 失败时发桌面通知")
            .on_toggle(Message::SetDesktopNotify),
            checkbox(self.settings_draft.play_sound).label("下载完成后播放提示音")
                .on_toggle(Message::SetPlaySound),
        ]
        .spacing(12)
        .into()
    }

    fn settings_plugins(&self) -> Element<'_, Message> {
        column![
            text("浏览器插件安装和嗅探开关在左侧“扩展”页。").size(14),
            checkbox(self.settings_draft.serve_autostart).label("打开就启动嗅探服务")
                .on_toggle(Message::SetServeAutostart),
        ]
        .spacing(12)
        .into()
    }

    fn settings_advanced(&self) -> Element<'_, Message> {
        column![
            text("其他设置").size(14),
            checkbox(self.settings_draft.clipboard_watch).label("响应剪贴板")
                .on_toggle(Message::SetClipboardWatch),
            text("开着时每秒检查剪贴板，出现新的下载链接就自动打开创建任务并填好链接。").size(12),
            text("在线更新").size(14),
            row![
                checkbox(self.settings_draft.auto_check_update).label("启动时检查更新")
                    .on_toggle(Message::SetAutoCheckUpdate),
                text(format!("当前版本 {}", crate::update::current_version())).size(12),
                tip_text(button(text("检查更新")).on_press(Message::CheckUpdate), "检查更新"),
                tip_text(button(text("版本信息")).on_press(Message::ShowVersionInfo), "版本信息"),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
            self.update_panel(),
            checkbox(self.settings_draft.auto_unzip).label("下载完成后自动解压 .zip")
                .on_toggle(Message::SetAutoUnzip),
            checkbox(self.settings_draft.infinite_retry
            ).label("无限重试（关 = 按最大重试次数）")
            .on_toggle(Message::SetInfiniteRetry),
            column![
                text("每个任务的最大重试次数").size(12),
                text_input("", &self.max_retries_text)
                    .on_input(Message::SetMaxRetries)
                    .padding(6)
                    .width(Length::Fixed(80.0)),
            ]
            .spacing(4),
            column![
                text("User-Agent").size(12),
                text_input("", &self.settings_draft.user_agent)
                    .on_input(Message::SetUserAgent)
                    .padding(6),
            ]
            .spacing(4),
        ]
        .spacing(12)
        .into()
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

/// 任务属于哪个页签（照 egui 版的过滤）
fn tab_matches(tab: MainTab, t: &GuiTask) -> bool {
    match tab {
        MainTab::Downloading => !t.deleted && t.status != "完成",
        MainTab::Done => !t.deleted && t.status == "完成",
        MainTab::Trash => t.deleted,
        MainTab::History => true,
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

/// 系统是不是暗色（macOS 读 AppleInterfaceStyle；其它系统默认暗色）
fn system_is_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Dark")
            .unwrap_or(true)
    }
    #[cfg(not(target_os = "macos"))]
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

/// 用默认浏览器打开一个 URL（macOS open / Windows start / Linux xdg-open）。
fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 两列表格的一行：固定 90px 的标签 + 值（版本信息弹窗和任务详情弹窗共用）。
fn label_row<'a>(label: &'static str, value: Element<'a, Message>) -> Element<'a, Message> {
    row![
        text(label).size(14).width(Length::Fixed(90.0)),
        value,
    ]
    .spacing(8)
    .align_y(iced::alignment::Vertical::Center)
    .into()
}

/// 任务属于哪个分类（按保存路径的后缀找，照 egui 版 task_category_name）
fn task_category_name(t: &GuiTask, cats: &[yt::CategorySetting]) -> Option<String> {
    let ext = std::path::Path::new(&t.out)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext.is_empty() {
        return None;
    }
    for c in cats {
        for sfx in c.suffixes.split(',') {
            if sfx.trim().eq_ignore_ascii_case(&ext) {
                return Some(c.name.clone());
            }
        }
    }
    None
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
        // 0.7.3：标题列宽 = 窗口宽 − 473（dock 60 + 页面 32 + 卡片 20
        // + 表框 2 + 三列固定宽及内边距 308 + 列间隙 3 + 标题内边距 16
        // + 复选框 24 + 安全余量 8）。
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
        assert_eq!(app.tg_title_text_width(), 120.0);
        app.term.window_size = Size::new(1600.0, 900.0);
        assert_eq!(app.tg_title_text_width(), 623.0);
    }

    #[test]
    fn task_category_name_uses_out_suffix() {
        let cats = yt::default_categories();
        let mut t = GuiTask {
            id: 1,
            url: "https://example.com/a.mp4".to_string(),
            out: "/tmp/a.mp4".to_string(),
            status: "排队".to_string(),
            downloaded: 0,
            total: 0,
            speed: String::new(),
            speed_bps: 0.0,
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
        assert_eq!(task_category_name(&t, &cats).as_deref(), Some("视频"));
        t.out = "/tmp/b.mp3".to_string();
        assert_eq!(task_category_name(&t, &cats).as_deref(), Some("音乐"));
        t.out = "/tmp/c.pdf".to_string();
        assert_eq!(task_category_name(&t, &cats).as_deref(), Some("文档"));
        t.out = "/tmp/d.exe".to_string();
        assert_eq!(task_category_name(&t, &cats).as_deref(), Some("程序"));
        t.out = "/tmp/e.xyz".to_string();
        assert_eq!(task_category_name(&t, &cats), None);
        t.out = "/tmp/noext".to_string();
        assert_eq!(task_category_name(&t, &cats), None);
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
            crate::term::session::SessionHandle::new(events, input, control),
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
        let handle = crate::term::session::SessionHandle::new(events, input, control);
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
        assert!(!app.term.host_sidebar_collapsed);
        assert_eq!(app.term_area_size(), Size::new(712.0, 431.0));
        assert_eq!(app.term_size(), (91, 25));
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 7.8 <= 712.0, "格子总宽不能超过画布实际宽度");
        // 更宽的窗口也一样：1600×900 → 宽 1280 → 164 列，804/16.9=47 行。
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        assert_eq!(wide.term_area_size(), Size::new(1288.0, 563.0));
        assert_eq!(wide.term_size(), (165, 33));
    }

    #[test]
    fn term_area_size_collapsed_sidebar_gives_canvas_the_width_back() {
        // 0.6.0 收起态：主机边栏 220px 不扣，画布占满腾出来的宽度。
        // 1024×768：宽 1024-60-32-8=924 → 924/7.8=118 列，行数不变 39 行；
        // 1600×900：宽 1600-60-32-8=1500 → 1500/7.8=192 列，47 行。
        // 0.8.0：高度公式同展开态（窗口高 − 96）：672 / 804px，行数不变。
        let mut app = App::new();
        app.term.host_sidebar_collapsed = true;
        assert_eq!(app.term_area_size(), Size::new(932.0, 431.0));
        assert_eq!(app.term_size(), (119, 25));
        let (cols, _) = app.term_size();
        assert!((cols as f32) * 7.8 <= 932.0, "格子总宽不能超过画布实际宽度");
        let mut wide = App::new();
        wide.term.window_size = Size::new(1600.0, 900.0);
        wide.term.host_sidebar_collapsed = true;
        assert_eq!(wide.term_area_size(), Size::new(1508.0, 563.0));
        assert_eq!(wide.term_size(), (193, 33));
    }

    #[test]
    fn title_bar_page_name_matches_page() {
        // 0.8.0：标题栏行按当前页显示内容——终端页是会话标签（返回
        // None），其他页显示页面名。直接断言 title_bar_page_name()，
        // 不用去拆 Element 树。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-titlebar-test-{}-{}",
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
        assert_eq!(app.title_bar_page_name(), Some("下载"));
        app.page = Page::Telegram;
        assert_eq!(app.title_bar_page_name(), Some("Telegram"));
        app.page = Page::Extensions;
        assert_eq!(app.title_bar_page_name(), Some("扩展"));
        app.page = Page::Terminal;
        assert_eq!(app.title_bar_page_name(), None);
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
    fn host_sidebar_toggle_flips_state_and_resizes_grid() {
        // 标签栏按钮的消息：展开 → 收起（格子 90→118 列）→ 再点回来。
        // 图标轨固定 60px，不参与收放：两次切换只动主机边栏。
        // 0.6.1：初始格子数 (90, 39) 依赖默认展开态，同样拿 HOME 锁 +
        // 全新临时 HOME，免得并行测试改了 HOME 导致读到收起态。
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
        assert_eq!(app.term_size(), (91, 25));
        let _ = app.update(Message::TermToggleHostSidebar);
        assert!(app.term.host_sidebar_collapsed);
        assert!(app.store.auth.term_host_sidebar_collapsed);
        assert_eq!(app.term_size(), (119, 25));
        let _ = app.update(Message::TermToggleHostSidebar);
        assert!(!app.term.host_sidebar_collapsed);
        assert!(!app.store.auth.term_host_sidebar_collapsed);
        assert_eq!(app.term_size(), (91, 25));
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
        assert!(is_host_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB)
        ));
        // 物理键是 KeyB 时逻辑键是控制字符 \x02（Linux 上 Ctrl+B 的
        // 样子）也认——按字符判会漏掉这一路。
        let ctrl_char = keyboard::Key::Character("\u{2}".into());
        assert!(is_host_sidebar_toggle_shortcut(
            &ctrl_char,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_host_sidebar_toggle_shortcut(
            &plain_b,
            keyboard::Modifiers::empty(),
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_host_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT,
            Physical::Code(Code::KeyB)
        ));
        assert!(!is_host_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyA)
        ));
        // mac 上 Ctrl+B（control 不是 command）不劫持：留给终端里的 ^B。
        #[cfg(target_os = "macos")]
        assert!(!is_host_sidebar_toggle_shortcut(
            &b,
            keyboard::Modifiers::CTRL,
            Physical::Code(Code::KeyB)
        ));
    }

    #[test]
    fn host_sidebar_shortcut_message_toggles_only_on_terminal_page() {
        // TermKey 通路：终端页上 Ctrl+B（Linux）/ Cmd+B（macOS）收起，
        // 再按展开；切到别的页按了没反应；弹窗开着时也不触发。
        // 0.6.3：这个测试断言初始是展开态（第一下收起），所以也要拿
        // HOME 锁 + 全新临时 HOME——用户 Mac 上真实 settings.json 里
        // 存着 collapsed=true（之前收起过），不隔离就第一下变成展开，
        // 断言直接挂。0.6.1 修 term_area_size 和 host_sidebar_toggle 时
        // 漏了这一个。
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
        app.page = Page::Terminal;
        let toggle = Message::TermKey(
            keyboard::Key::Character("b".into()),
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB),
        );
        let _ = app.update(toggle.clone());
        assert!(app.term.host_sidebar_collapsed);
        let _ = app.update(toggle);
        assert!(!app.term.host_sidebar_collapsed);
        // 不在终端页：不触发。
        app.page = Page::Tasks;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("b".into()),
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB),
        ));
        assert!(!app.term.host_sidebar_collapsed);
        // 弹窗开着（新建主机）：不触发。
        app.page = Page::Terminal;
        app.term.show_new_host = true;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("b".into()),
            keyboard::Modifiers::COMMAND,
            Physical::Code(Code::KeyB),
        ));
        assert!(!app.term.host_sidebar_collapsed);
    }

    #[test]
    fn shell_shortcuts_open_palette_and_switch_tools() {
        // 0.9.0 外壳快捷键走 TermKey 通路：⌘K 开命令面板、Esc 关、
        // ⌘J/⌘I 收放面板与检查器、⌘1/⌘4 切工具、⌘N 开新建下载。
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
        // ⌘J 收放活动面板、⌘I 收放检查器。
        let panel_before = app.show_panel;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("j".into()),
            cmd,
            Physical::Code(Code::KeyJ),
        ));
        assert_eq!(app.show_panel, !panel_before);
        let inspector_before = app.show_inspector;
        let _ = app.update(Message::TermKey(
            keyboard::Key::Character("i".into()),
            cmd,
            Physical::Code(Code::KeyI),
        ));
        assert_eq!(app.show_inspector, !inspector_before);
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
    fn host_sidebar_collapsed_persists_in_settings() {
        // 持久化：收起状态写进 settings.json（Tick 存盘），新 App
        // 启动时读回来还保持；老设置文件没有该字段时默认展开。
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
        // 老设置：没有 term_host_sidebar_collapsed 字段也能读，默认展开。
        let old_settings = serde_json::json!({"theme": "dark"});
        std::fs::create_dir_all(crate::yt::data_dir()).unwrap();
        std::fs::write(
            crate::yt::settings_path(),
            serde_json::to_string_pretty(&old_settings).unwrap(),
        )
        .unwrap();
        let app = App::new();
        assert!(!app.term.host_sidebar_collapsed);
        assert!(!app.store.auth.term_host_sidebar_collapsed);
        // 收起 → Tick 存盘 → 文件里有 true → 新 App 读回来还是收起。
        let mut app = app;
        let _ = app.update(Message::TermToggleHostSidebar);
        assert!(app.term.host_sidebar_collapsed);
        let _ = app.update(Message::Tick);
        let text = std::fs::read_to_string(crate::yt::settings_path()).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["term_host_sidebar_collapsed"], true);
        let app2 = App::new();
        assert!(app2.term.host_sidebar_collapsed);
        assert_eq!(app2.term_size(), (119, 25));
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
    fn sftp_toggle_switches_view_without_tab() {
        // 0.5.0：SFTP 不再是页签，TermSftpToggle 在画布和 SFTP 之间切；
        // 没连 SSH 时切过去也打不开（也不报错），门控提示原样保留。
        let mut app = App::new();
        assert!(!app.term.show_sftp);
        let _ = app.update(Message::TermSftpToggle);
        assert!(app.term.show_sftp);
        assert!(!app.term.sftp.opening);
        assert!(app.term.sftp.session.is_none());
        let _ = app.update(Message::TermSftpToggle);
        assert!(!app.term.show_sftp);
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
    fn sidebar_style_is_transparent_in_both_themes() {
        // 0.8.7：dock 底色去除，继承主窗口底色。sidebar_style 在浅色/深色
        // 主题下都没有 background（透明），也不画边框和阴影——dock 区域
        // 直接透出窗口底色。如果有人把它改回 rounded_box，这个测试会失败。
        for theme in [Theme::Light, Theme::Dark] {
            let style = sidebar_style(&theme);
            assert_eq!(style.background, None);
            assert_eq!(style.border.width, 0.0);
            assert_eq!(style.shadow.blur_radius, 0.0);
        }
    }
}

