//! yt-dlp 解析（V3）：`hapcd yt <页面链接>`
//!
//! 视频站点的真实地址藏在播放器 JS 里，自己解析不现实，
//! 交给 yt-dlp（它支持 1800+ 站点，和 TDM Fast 一个路子）：
//! 1. `yt-dlp -J` 拿 formats 列表；
//! 2. 有 m3u8 主播放列表 → 走我们自己的 stream 引擎下；
//! 3. 有音画合一的 mp4 直链 → 走 engine 下；
//! 4. 只有分离音视频轨 → 直接让 yt-dlp 自己下并合并（它调 ffmpeg），
//!    不在我们这里重写合并逻辑。
//!
//! yt-dlp 没装会明确报错，不会自动装（brew install yt-dlp / pip install yt-dlp）。

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct YtInfo {
    title: Option<String>,
    formats: Option<Vec<YtFormat>>,
}

#[derive(Debug, Deserialize)]
struct YtFormat {
    url: Option<String>,
    ext: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    vcodec: Option<String>,
    acodec: Option<String>,
    protocol: Option<String>,
    format_id: Option<String>,
    tbr: Option<f64>,
    abr: Option<f64>,
}

/// 清晰度的“p”按短边算：横屏 1920x1080 是 1080p，竖屏 1080x1920 也是 1080p。
/// 一边没给就按另一边算，两边都没给按 0（算满足上限）。
fn short_side(f: &YtFormat) -> u32 {
    match (f.width.unwrap_or(0), f.height.unwrap_or(0)) {
        (0, 0) => 0,
        (0, h) => h,
        (w, 0) => w,
        (w, h) => w.min(h),
    }
}

/// 找 yt-dlp（韬侠的做法）：GUI 程序双击启动时 PATH 里常常没有 Homebrew，
/// 所以除了 PATH 还要看 /opt/homebrew/bin、/usr/local/bin、~/.local/bin、~/bin。
/// 找到一次就缓存起来，后面解析和下载都用同一个。
fn ytdlp_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let mut cands: Vec<PathBuf> = Vec::new();
        if let Ok(path) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path) {
                cands.push(dir.join("yt-dlp"));
            }
        }
        cands.push(PathBuf::from("/opt/homebrew/bin/yt-dlp"));
        cands.push(PathBuf::from("/usr/local/bin/yt-dlp"));
        cands.push(PathBuf::from("/usr/bin/yt-dlp"));
        if let Some(home) = std::env::var("HOME").ok().map(PathBuf::from) {
            cands.push(home.join(".local/bin/yt-dlp"));
            cands.push(home.join("bin/yt-dlp"));
        }
        cands
            .into_iter()
            .find(|c| c.is_file())
            .unwrap_or_else(|| PathBuf::from("yt-dlp"))
    })
    .clone()
}

/// yt-dlp 版本（设置页测试按钮 + 活动日志用）；找不到回说明。
pub fn ytdlp_version() -> String {
    match std::process::Command::new(ytdlp_bin()).arg("--version").output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "未找到 yt-dlp".to_string(),
    }
}

fn check_ytdlp() -> Result<()> {
    let out = std::process::Command::new(ytdlp_bin()).arg("--version").output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        _ => Err(anyhow!(
            "没找到 yt-dlp：Mac 上 `brew install yt-dlp`，或 `pip install yt-dlp`，装好再试"
        )),
    }
}

/// 下载目录分类：名字/目录/后缀列表（逗号分隔）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CategorySetting {
    pub name: String,
    pub dir: String,
    pub suffixes: String,
}

/// 关键字高亮规则（0.10.0 子串；0.15.0 起 `keyword` 是正则表达式）：
/// 终端输出里正则命中的格子前景换成 `color`（"#RRGGBB"），规则按
/// 从上到下应用、同一处先命中的赢。`note` 是备注，`notify` 勾选后
/// 看不到该终端时命中弹系统通知。老设置文件没有新字段也能读；
/// 老子串规则（如 "ERROR"）本身就是合法正则，语义不变。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeywordRule {
    #[serde(default)]
    pub keyword: String,
    #[serde(default = "default_keyword_color")]
    pub color: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub notify: bool,
}

/// 0.15.0 默认 11 条规则（形态参照同类终端的关键字高亮设置页，
/// 正则与文案自写）：错误/成功/警告/IPv4/IPv6/MAC/unspec/
/// 带单位的大小/日期和时间/时间/数字。
pub fn default_keyword_rules() -> Vec<KeywordRule> {
    let mk = |keyword: &str, note: &str, color: &str| KeywordRule {
        keyword: keyword.to_string(),
        color: color.to_string(),
        enabled: true,
        note: note.to_string(),
        notify: false,
    };
    vec![
        mk(r"\b(?:ERROR|FAILED|FAIL|FATAL|PANIC)\b", "错误、故障、断线", "#e14646"),
        mk(r"\b(?:SUCCESS|SUCCEEDED|OK|READY|DONE)\b", "成功、正常、连通", "#22913e"),
        mk(r"\b(?:WARNING|WARN|CHANGED|DEPRECATED)\b", "警告、状态变化、备用", "#7b8312"),
        mk(r"\b(?:(?:25[0-5]|2[0-4][0-9]|1?[0-9]{1,2})\.){3}(?:25[0-5]|2[0-4][0-9]|1?[0-9]{1,2})\b", "IPv4 地址", "#1888a3"),
        mk(r"\b(?:[0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}\b|\b(?:[0-9a-fA-F]{1,4}:)*::(?:[0-9a-fA-F]{1,4}:)*[0-9a-fA-F]{1,4}\b", "IPv6 地址", "#1888a3"),
        mk(r"\b(?:[0-9a-fA-F]{2}[:-]){5}[0-9a-fA-F]{2}\b", "MAC 地址", "#1888a3"),
        mk(r"\bunspec\b", "unspec 字段", "#1888a3"),
        mk(r"\b\d+(?:\.\d+)?\s*(?:[KMGT]i?B|bytes?)\b", "带单位的大小", "#1888a3"),
        mk(r"\b\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}(?::\d{2})?\b", "日期和时间", "#af7007"),
        mk(r"\b\d{2}:\d{2}(?::\d{2})?\b", "时间", "#af7007"),
        mk(r"\b\d+\b", "数字", "#5f74e8"),
    ]
}

fn default_keyword_color() -> String {
    "#FF0000".to_string()
}

/// 应用设置（韬侠的 Cookie 策略 + 界面偏好，存在 ~/.hapcd/settings.json，
/// GUI、serve、命令行共用，设一次就不用再管）：
/// - strategy "auto"（默认）：先无 Cookie 直连，被拦截时依次试浏览器
/// - strategy "browser"：只试指定浏览器，失败再回落到直连
/// - strategy "none"：不用 Cookie
/// （导出文件那档已否决并删除：用户不会去导出，只走浏览器直读；
/// 老 settings.json 里的旧策略值加载时按 auto 处理。）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_strategy")]
    pub strategy: String,
    #[serde(default = "default_browser")]
    pub browser: String,
    /// 打开 GUI 就自动启动嗅探服务
    #[serde(default)]
    pub serve_autostart: bool,
    /// 视频页面模式（yt-dlp 解析）是否勾着
    #[serde(default)]
    pub yt_page: bool,
    /// 保存到（空 = 当前目录）
    #[serde(default)]
    pub out_dir: String,
    /// 线程数
    #[serde(default = "default_threads")]
    pub threads: usize,
    /// 旧版在线更新的自动检查开关（0.10.1 功能已去除，字段保留兼容旧 settings.json）
    #[serde(default = "default_true")]
    pub auto_check_update: bool,
    /// 界面主题：follow（跟随系统）/ light / dark
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 主题色下标 0..8（绿/红/玫红/橙/青/蓝/琥珀/紫），默认 0 绿
    #[serde(default)]
    pub theme_color: usize,
    /// 按文件类型自动分类到子目录
    #[serde(default)]
    pub auto_classify: bool,
    /// 下载目录分类（空 = 用默认四类）
    #[serde(default)]
    pub categories: Vec<CategorySetting>,
    /// 同时下载的最大任务数
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// 排队的任务按空位自动开跑
    #[serde(default)]
    pub auto_resume: bool,
    /// HTTP 下载用的 User-Agent
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    /// 下完自动解压 .zip
    #[serde(default)]
    pub auto_unzip: bool,
    /// 无限重试（关 = 按最大重试次数）
    #[serde(default)]
    pub infinite_retry: bool,
    /// 每个任务的最大重试次数
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
    /// 新任务默认直接下载（跳过解析立即创建）
    #[serde(default)]
    pub default_direct: bool,
    /// 下载时显示进度弹窗
    #[serde(default = "default_true")]
    pub show_progress_popup: bool,
    /// 任务完成/失败时发桌面通知
    #[serde(default = "default_true")]
    pub desktop_notify: bool,
    /// 下载模式：first（下载优先，不限速）/ limited（限速下载，全局上限）
    #[serde(default = "default_download_mode")]
    pub download_mode: String,
    /// 全局限速值（限速下载模式用，如 1M；直链和流媒体共用一个令牌桶）
    #[serde(default = "default_global_limit")]
    pub global_limit: String,
    /// 统一下载代理（1.0.58）：off / http / socks5，默认 off 直连。
    /// HTTP 分段、流媒体、yt-dlp 共用；socks5 时 Telegram 也共用
    /// （grammers 只支持 socks5）。设置入口：设置 · 下载 · 通用。
    #[serde(default = "default_proxy_type")]
    pub proxy_type: String,
    #[serde(default)]
    pub proxy_host: String,
    #[serde(default)]
    pub proxy_port: u16,
    /// 老 TG 代理迁入统一设置的一次性标记（迁过就不再复活）。
    #[serde(default)]
    pub proxy_migrated: bool,
    /// 建任务用了别的目录时，自动把默认下载目录改成那个目录（照迅雷）
    #[serde(default = "default_true")]
    pub auto_update_out_dir: bool,
    /// 下载完成后播放提示音
    #[serde(default = "default_true")]
    pub play_sound: bool,
    /// 响应剪贴板：出现新的下载链接时自动打开创建任务
    #[serde(default)]
    pub clipboard_watch: bool,
    /// 终端页主机边栏是否收起（0.6.0：顶栏按钮 / Cmd+B 切换，存在
    /// settings.json 里，下次打开还保持；默认 false = 展开。
    /// 老设置文件没有这个字段也能读）。
    #[serde(default)]
    pub term_host_sidebar_collapsed: bool,
    /// 列表密度（0.9.2）：compact / standard / comfortable，默认
    /// standard（与 0.9.0 视觉一致）。老设置文件没有这个字段也能读。
    #[serde(default = "default_density")]
    pub density: String,
    /// 工具侧栏是否折叠（0.9.2 伸缩：⌘B / 顶栏按钮切换，四工具统一）。
    /// None = 老设置文件没写过，读的时候回退到
    /// `term_host_sidebar_collapsed`（0.6.0 的主机边栏状态）迁移。
    #[serde(default)]
    pub sidebar_collapsed: Option<bool>,
    /// 工具侧栏宽度 px（0.9.2 拖动调宽，180–360，默认 232）。
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    // ---- 0.10.0 设置页重做新增（全 serde default，老文件直接兼容） ----
    /// 界面语言："system"（跟随系统）/ "zh"（简体中文）。先存值，
    /// 旧版界面语言选择（1.0.0 起设置入口已去除，仅保留字段兼容旧 settings.json）。
    #[serde(default = "default_language")]
    pub language: String,
    /// 界面字体（1.0.48 全站字体统一设置）：空 = 自动中英文字体栈
    /// （苹方/雅黑/Noto，与笔记正文同栈）；启动时定为应用默认字体，
    /// 改完重启生效。终端/笔记/代码字体各有字段，设置入口统一在
    /// 设置 · 外观 · 字体一页。
    #[serde(default)]
    pub ui_font: String,
    /// 设置页字号 px（默认 15，只缩放设置页，不影响主界面与终端）。
    #[serde(default = "default_ui_font_size")]
    pub ui_font_size: f32,
    /// 1.0.29 默认字号迁移标记：老默认 14 视为没改过、迁到 15 一次；
    /// 标记置位后用户再选 14 原样保留。
    #[serde(default)]
    pub ui_font_size_default_15_migrated: bool,
    /// 浅色外观时终端用的主题 id（见 term::theme::TERM_THEMES）。
    #[serde(default = "default_term_theme_light")]
    pub term_theme_light: String,
    /// 深色外观时终端用的主题 id。
    #[serde(default = "default_term_theme_dark")]
    pub term_theme_dark: String,
    /// 终端字体名（空 = 系统等宽字体）。
    #[serde(default)]
    pub term_font_family: String,
    /// 终端字号 px（默认 13，与 0.10.0 前写死的 FONT_SIZE 一致）。
    #[serde(default = "default_term_font_size")]
    pub term_font_size: f32,
    /// 旧版浅色终端背景图路径（入口已去除，仅保留字段兼容旧 settings.json）。
    #[serde(default)]
    pub term_bg_light: String,
    /// 旧版深色终端背景图路径（同上）。
    #[serde(default)]
    pub term_bg_dark: String,
    /// 关键字高亮总开关（「关键字高亮 · 常规」；关 = 规则保留但
    /// 终端不上色）。默认开。
    #[serde(default = "default_true")]
    pub keyword_highlight_enabled: bool,
    /// 关键字高亮规则（终端输出上色）。
    #[serde(default)]
    pub keyword_rules: Vec<KeywordRule>,
    /// 0.15.0 默认规则是否已播种：老设置（无此字段）首次加载时
    /// 规则为空才播种默认 11 条，已有自定义规则原样保留；播种后
    /// 用户删光规则也不会复活。
    #[serde(default)]
    pub keyword_rules_seeded: bool,
    /// SFTP 双栏是否显示隐藏文件（名字以 `.` 开头）。默认 true =
    /// 0.10.0 前的行为（不滤），关掉才过滤本地/远程两栏。
    #[serde(default = "default_true")]
    pub sftp_show_hidden: bool,
    /// 终端页下半部文件传输面板的高度 px（0.10.3：SFTP 并入终端页
    /// 下半部，分隔条拖动调高，默认 280；读的时候按窗口高钳制）。
    #[serde(default = "default_sftp_panel_height")]
    pub sftp_panel_height: f32,
    /// 笔记自动保存（0.11.0）：开 = 停笔约一秒自动落盘；
    /// 关 = 手动点保存 / ⌘S。默认开（与 Navop 同口径）。
    #[serde(default = "default_true")]
    pub notes_autosave: bool,
    /// 笔记大纲面板是否展开（0.11.0）。默认收起。
    #[serde(default)]
    pub notes_outline_open: bool,
    /// 笔记目录：空 = ~/.hapcd/notes（设置 · 笔记里改）。
    #[serde(default)]
    pub notes_dir: String,
    /// 笔记默认视图："preview"（所见即所得）/ "source"（Markdown 源码）。
    #[serde(default = "default_notes_view")]
    pub notes_default_view: String,
    /// 笔记正文字体（1.0.48）：空 = 自动中英文字体栈（macOS 苹方、
    /// Windows 微软雅黑、Linux Noto Sans CJK，按已安装顺序解析）；
    /// 非空 = 用户在设置 · 笔记里选的字体族名。
    #[serde(default)]
    pub notes_font: String,
    /// Markdown 代码字体（预览代码 + 源码编辑器，1.0.48 起画布
    /// 行内代码/代码块也真正用它，此前画布写死系统等宽）。
    #[serde(default = "default_notes_code_font")]
    pub notes_code_font: String,
    // ---- SFTP 文件传输 / 远程文件编辑器（0.11.2，学 Navop 两菜单）----
    /// 服务器间直接传输：开 = 允许把远程选中项复制到另一路已连接
    /// SSH 会话（经本机中转，目标已存在则中止不覆盖）；关 = 禁用。
    #[serde(default = "default_true")]
    pub sftp_direct_transfer: bool,
    /// 文件夹冲突提问默认推荐「合并」。
    #[serde(default = "default_true")]
    pub sftp_folder_merge: bool,
    /// 文件冲突提问默认推荐「覆盖」。
    #[serde(default = "default_true")]
    pub sftp_file_overwrite: bool,
    /// SFTP 本地栏默认文件夹：空 = 家目录；不存在时回退家目录。
    #[serde(default)]
    pub sftp_default_local_dir: String,
    /// 远程文件默认打开方式："builtin" / "external"。
    #[serde(default = "default_sftp_editor_open")]
    pub sftp_editor_open_mode: String,
    /// 内置编辑器显示："embedded"（嵌入终端全屏）/ "floating"（浮层）。
    #[serde(default = "default_sftp_editor_display")]
    pub sftp_editor_display: String,
    /// 默认外部编辑器名：空 = 无偏好（系统默认打开）。
    #[serde(default)]
    pub sftp_external_editor: String,
    /// 外部编辑器保存后自动上传回远程。
    #[serde(default = "default_true")]
    pub sftp_external_auto_upload: bool,
    /// 上传前检查远程文件在打开后是否被改过，改过先提问。
    #[serde(default = "default_true")]
    pub sftp_editor_check_remote: bool,
    /// 最大可编辑文件大小 MiB（1–1024，默认 10）。
    #[serde(default = "default_sftp_editor_max_mib")]
    pub sftp_editor_max_mib: u32,
    // ---- 终端设置全菜单（0.12.0，学 Navop 终端组）----
    /// 终端主题选择："follow"（跟随应用明暗，用 light/dark 两栏）或主题 id。
    #[serde(default = "default_term_theme_mode")]
    pub term_theme_mode: String,
    /// 终端行高倍率 1.0–2.5，默认 1.4。
    #[serde(default = "default_term_line_height")]
    pub term_line_height: f32,
    #[serde(default)]
    pub term_cursor_blink: bool,
    #[serde(default = "default_true")]
    pub term_same_text_highlight: bool,
    #[serde(default)]
    pub term_line_numbers: bool,
    #[serde(default)]
    pub term_timestamps: bool,
    /// 回滚行数 1000–1,000,000，默认 10000。
    #[serde(default = "default_term_scrollback")]
    pub term_scrollback: usize,
    #[serde(default = "default_true")]
    pub term_auto_log: bool,
    #[serde(default = "default_true")]
    pub term_auto_copy: bool,
    #[serde(default = "default_true")]
    pub term_middle_paste: bool,
    #[serde(default)]
    pub term_right_paste: bool,
    #[serde(default = "default_true")]
    pub term_paste_image_upload: bool,
    #[serde(default = "default_true")]
    pub term_path_sync: bool,
    #[serde(default = "default_true")]
    pub term_cmd_autocomplete: bool,
    #[serde(default = "default_true")]
    pub term_suggestion_popup: bool,
    #[serde(default = "default_suggestion_opacity")]
    pub term_suggestion_opacity: f32,
    /// 默认终端编码（新建 SSH 用）。
    #[serde(default = "default_term_encoding")]
    pub term_encoding: String,
    #[serde(default)]
    pub term_record_typed_history: bool,
    #[serde(default = "default_true")]
    pub term_multiline_paste_confirm: bool,
    #[serde(default = "default_true")]
    pub term_dangerous_confirm: bool,
    #[serde(default = "default_true")]
    pub term_wheel_arrows: bool,
    /// 系统通知时机："unfocused" / "always" / "never"。
    #[serde(default = "default_notify_timing")]
    pub term_notify_timing: String,
    #[serde(default = "default_true")]
    pub term_notify_sound: bool,
    /// 默认本地终端：空 = 系统默认；否则 shell 路径/命令。
    #[serde(default)]
    pub term_default_shell: String,
    /// 自定义终端列表（名称 + 命令）。
    #[serde(default)]
    pub term_custom_shells: Vec<CustomShell>,
    // ---- 终端文件面板（0.14.0，学 ShellRS 右侧文件栏）----
    /// 右侧文件面板是否展开（本地/SSH 会话都可用）。
    #[serde(default)]
    pub files_panel_open: bool,
    /// 文件面板宽度 px（220–520，默认 300，拖动调宽）。
    #[serde(default = "default_files_panel_width")]
    pub files_panel_width: f32,
    /// 目录跟随：面板目录跟随终端 cwd（OSC 7）。默认开。
    #[serde(default = "default_true")]
    pub files_follow_cwd: bool,
}

fn default_files_panel_width() -> f32 {
    300.0
}

/// 自定义终端（0.12.0 本地终端设置）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CustomShell {
    pub name: String,
    pub command: String,
}


fn default_term_theme_mode() -> String { "follow".to_string() }
fn default_term_line_height() -> f32 { 1.4 }
fn default_term_scrollback() -> usize { 10_000 }
fn default_suggestion_opacity() -> f32 { 0.96 }
fn default_term_encoding() -> String { "UTF-8".to_string() }
fn default_notify_timing() -> String { "unfocused".to_string() }

fn default_sftp_editor_open() -> String { "builtin".to_string() }
fn default_sftp_editor_display() -> String { "embedded".to_string() }
fn default_sftp_editor_max_mib() -> u32 { 10 }

fn default_notes_view() -> String {
    "preview".to_string()
}

fn default_notes_code_font() -> String {
    "Menlo".to_string()
}

fn default_sftp_panel_height() -> f32 {
    280.0
}

fn default_language() -> String {
    "system".to_string()
}

fn default_ui_font_size() -> f32 {
    15.0
}

/// 1.0.29：设置页字号默认 14→15。存量恰为旧默认 14 的视为没改过，
/// 迁到 15 一次（用户已选 15 或其它字号原样保留）；标记置位后
/// 用户再选 14 不再迁移。
pub fn migrate_ui_font_size_default(s: &mut AppSettings) {
    if !s.ui_font_size_default_15_migrated {
        if (s.ui_font_size - 14.0).abs() < 0.01 {
            s.ui_font_size = 15.0;
        }
        s.ui_font_size_default_15_migrated = true;
    }
}

fn default_term_theme_light() -> String {
    crate::term::theme::DEFAULT_THEME_LIGHT.to_string()
}

fn default_term_theme_dark() -> String {
    crate::term::theme::DEFAULT_THEME_DARK.to_string()
}

fn default_term_font_size() -> f32 {
    15.0
}

fn default_sidebar_width() -> f32 {
    232.0
}

fn default_density() -> String {
    "standard".to_string()
}

fn default_download_mode() -> String {
    "first".to_string()
}

fn default_proxy_type() -> String {
    "off".to_string()
}

impl AppSettings {
    /// 统一代理 URL（1.0.58）：off / 主机空 / 端口 0 → None 直连（原行为）；
    /// http → http://host:port，socks5 → socks5://host:port。
    /// IPv6 主机自动补方括号。
    pub fn proxy_url(&self) -> Option<String> {
        let host = self.proxy_host.trim();
        if host.is_empty() || self.proxy_port == 0 {
            return None;
        }
        let scheme = match self.proxy_type.as_str() {
            "http" => "http",
            "socks5" => "socks5",
            _ => return None,
        };
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Some(format!("{scheme}://{host}:{}", self.proxy_port))
    }

    /// Telegram 共用的代理：grammers 只支持 socks5，
    /// 统一代理选 http / off 时 TG 直连（不把 http 地址喂给它）。
    pub fn tg_proxy_url(&self) -> String {
        if self.proxy_type == "socks5" {
            self.proxy_url().unwrap_or_default()
        } else {
            String::new()
        }
    }
}

/// 老 TG 代理（tg_config.json 的 proxy_url，socks5）迁入统一设置（1.0.58）：
/// 只在没迁过、统一代理还没填时迁一次；迁完置标记，
/// 用户之后关掉代理也不会被老值复活。解析不了的原样不动（TG 侧仍报错提示）。
pub fn migrate_tg_proxy(s: &mut AppSettings, tg_proxy_raw: &str) {
    if s.proxy_migrated {
        return;
    }
    s.proxy_migrated = true;
    if s.proxy_type != "off" || !s.proxy_host.trim().is_empty() {
        return;
    }
    let raw = tg_proxy_raw.trim();
    let rest = raw.strip_prefix("socks5://").unwrap_or(raw);
    let hostport = rest.rsplit('@').next().unwrap_or(rest);
    if let Some((host, port)) = hostport.rsplit_once(':') {
        let host = host.trim_matches(|c| c == '[' || c == ']');
        if !host.is_empty() {
            if let Ok(p) = port.parse::<u16>() {
                if p > 0 {
                    s.proxy_type = "socks5".to_string();
                    s.proxy_host = host.to_string();
                    s.proxy_port = p;
                }
            }
        }
    }
}

fn default_global_limit() -> String {
    "1M".to_string()
}

fn default_theme() -> String {
    "follow".to_string()
}

fn default_max_concurrent() -> usize {
    5
}

fn default_max_retries() -> usize {
    5
}

fn default_user_agent() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
}

/// 默认四类下载目录（照 Gopeed 的分类）：音乐/视频/文档/程序
pub fn default_categories() -> Vec<CategorySetting> {
    let home = home_dir();
    let dl = |sub: &str| home.join("Downloads").join(sub).to_string_lossy().to_string();
    vec![
        CategorySetting {
            name: "音乐".to_string(),
            dir: dl("Music"),
            suffixes: "mp3, flac, wav, aac, ogg, m4a, wma, ape".to_string(),
        },
        CategorySetting {
            name: "视频".to_string(),
            dir: dl("Video"),
            suffixes: "mp4, mkv, avi, mov, wmv, flv, webm, m4v, mpg, mpeg, 3gp".to_string(),
        },
        CategorySetting {
            name: "文档".to_string(),
            dir: dl("Document"),
            suffixes: "pdf, doc, docx, xls, xlsx, ppt, pptx, txt, md, csv, epub, rtf".to_string(),
        },
        CategorySetting {
            name: "程序".to_string(),
            dir: dl("Program"),
            suffixes: "exe, msi, msix, apk, dmg, deb, rpm, pkg, appimage".to_string(),
        },
    ]
}

/// 文件名按后缀找分类目录；找不到返回 None
pub fn category_dir_for(name: &str, categories: &[CategorySetting]) -> Option<String> {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if ext.is_empty() || ext == name.to_ascii_lowercase() {
        return None;
    }
    for c in categories {
        for s in c.suffixes.split(',') {
            if s.trim().eq_ignore_ascii_case(&ext) {
                return Some(c.dir.clone());
            }
        }
    }
    None
}

fn default_true() -> bool {
    true
}

fn default_strategy() -> String {
    "auto".to_string()
}

fn default_browser() -> String {
    "edge".to_string()
}

fn default_threads() -> usize {
    16
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            strategy: default_strategy(),
            browser: default_browser(),
            serve_autostart: false,
            yt_page: false,
            out_dir: String::new(),
            threads: default_threads(),
            auto_check_update: true,
            theme: default_theme(),
            theme_color: 0,
            auto_classify: false,
            categories: default_categories(),
            max_concurrent: default_max_concurrent(),
            auto_resume: false,
            user_agent: default_user_agent(),
            auto_unzip: false,
            infinite_retry: false,
            max_retries: default_max_retries(),
            default_direct: false,
            show_progress_popup: true,
            desktop_notify: true,
            download_mode: default_download_mode(),
            global_limit: default_global_limit(),
            proxy_type: default_proxy_type(),
            proxy_host: String::new(),
            proxy_port: 0,
            proxy_migrated: true,
            auto_update_out_dir: true,
            play_sound: true,
            clipboard_watch: false,
            term_host_sidebar_collapsed: false,
            density: default_density(),
            sidebar_collapsed: None,
            sidebar_width: default_sidebar_width(),
            language: default_language(),
            ui_font: String::new(),
            ui_font_size: default_ui_font_size(),
            ui_font_size_default_15_migrated: true,
            term_theme_light: default_term_theme_light(),
            term_theme_dark: default_term_theme_dark(),
            term_font_family: String::new(),
            term_font_size: default_term_font_size(),
            term_bg_light: String::new(),
            term_bg_dark: String::new(),
            keyword_highlight_enabled: true,
            keyword_rules: default_keyword_rules(),
            keyword_rules_seeded: true,
            sftp_show_hidden: true,
            sftp_panel_height: default_sftp_panel_height(),
            notes_autosave: true,
            notes_outline_open: false,
            notes_dir: String::new(),
            notes_default_view: default_notes_view(),
            notes_font: String::new(),
            notes_code_font: default_notes_code_font(),
            sftp_direct_transfer: true,
            sftp_folder_merge: true,
            sftp_file_overwrite: true,
            sftp_default_local_dir: String::new(),
            sftp_editor_open_mode: default_sftp_editor_open(),
            sftp_editor_display: default_sftp_editor_display(),
            sftp_external_editor: String::new(),
            sftp_external_auto_upload: true,
            sftp_editor_check_remote: true,
            sftp_editor_max_mib: default_sftp_editor_max_mib(),
            term_theme_mode: default_term_theme_mode(),
            term_line_height: default_term_line_height(),
            term_cursor_blink: false,
            term_same_text_highlight: true,
            term_line_numbers: false,
            term_timestamps: false,
            term_scrollback: default_term_scrollback(),
            term_auto_log: true,
            term_auto_copy: true,
            term_middle_paste: true,
            term_right_paste: false,
            term_paste_image_upload: true,
            term_path_sync: true,
            term_cmd_autocomplete: true,
            term_suggestion_popup: true,
            term_suggestion_opacity: default_suggestion_opacity(),
            term_encoding: default_term_encoding(),
            term_record_typed_history: false,
            term_multiline_paste_confirm: true,
            term_dangerous_confirm: true,
            term_wheel_arrows: true,
            term_notify_timing: default_notify_timing(),
            term_notify_sound: true,
            term_default_shell: String::new(),
            term_custom_shells: Vec::new(),
            files_panel_open: false,
            files_panel_width: default_files_panel_width(),
            files_follow_cwd: true,
        }
    }
}

/// 家目录：先找 HOME（macOS/Linux），没有再找 USERPROFILE（Windows 的 cmd 里一般没有 HOME）。
/// 都没有才退回当前目录。只认 HOME 的话，Windows 上设置会写到运行目录下的 .hapcd 里。
pub fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// 改 HOME 的测试共用的串行锁：HOME 是进程全局的，并行跑的测试
/// 互相改会让对方读到错的目录（hosts.json 写到一个目录、读到另一个
/// 目录就报 NotFound；设置默认值也被读错）。
/// 所有改 HOME 的测试（gui.rs、telegram.rs）和依赖设置默认值的测试
/// 都要在函数开头拿这把锁，整个测试体期间拿着。
/// 0.6.1 的教训：这把锁原来只在 gui.rs 的 tests 模块里，telegram.rs
/// 那个改 HOME 的测试拿不到，Mac 上多核并行一跑就互相踩；
/// 一个测试 panic 还会毒化锁，连累其他测试报 PoisonError，
/// 所以拿锁时用 into_inner() 恢复中毒的锁。
#[cfg(test)]
pub static TEST_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 拿测试用 HOME 锁（中毒也恢复，不让一个测试的 panic 连累其他测试）。
#[cfg(test)]
pub fn lock_test_home() -> std::sync::MutexGuard<'static, ()> {
    TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一次 yt-dlp 鉴权尝试：None = 不带 Cookie，Some = 用那个浏览器的登录 Cookie
pub type CookieAttempt = Option<CookieSpec>;

pub fn settings_path() -> PathBuf {
    home_dir().join(".hapcd").join("settings.json")
}

/// 数据目录 ~/.hapcd（设置、任务队列、日志都在这里）
pub fn data_dir() -> PathBuf {
    settings_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".hapcd"))
}

/// 数据目录改名：老名字 ~/.rdl、~/.haprdl → ~/.hapcd。第一次运行时把老目录里的
/// 全部文件搬过来（settings.json、tasks.json、gui_tasks.json、tg.session、
/// tg_config.json、tg_queue.json——Telegram 登录状态和队列都在里面），老目录留着不动。
/// 新目录里已有的文件不覆盖；两个老目录都有时，~/.haprdl（较新）优先。
pub fn migrate_legacy_data_dir() {
    let home = home_dir();
    let new = home.join(".hapcd");
    for legacy_name in [".haprdl", ".rdl"] {
        let legacy = home.join(legacy_name);
        if !legacy.is_dir() {
            continue;
        }
        if std::fs::create_dir_all(&new).is_err() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&legacy) else {
            continue;
        };
        for entry in entries.flatten() {
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let Some(name) = src.file_name() else {
                continue;
            };
            let dst = new.join(name);
            if !dst.exists() {
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
}

pub fn load_settings() -> AppSettings {
    let mut s: AppSettings = std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // 老设置文件里没有分类：补默认四类（不写回文件，改了设置时才存）
    if s.categories.is_empty() {
        s.categories = default_categories();
    }
    // 0.8.0 起默认连接数改为 16；旧默认值 8 视为没改过，一并迁到 16
    if s.threads == 8 {
        s.threads = 16;
    }
    seed_keyword_rules(&mut s);
    migrate_ui_font_size_default(&mut s);
    // 1.0.58：老 TG 代理迁入统一下载代理（只迁一次）
    if !s.proxy_migrated {
        let tg_raw = std::fs::read_to_string(data_dir().join("tg_config.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("proxy_url").and_then(|p| p.as_str()).map(str::to_string))
            .unwrap_or_default();
        migrate_tg_proxy(&mut s, &tg_raw);
    }
    s
}

/// 0.15.0：老设置首次加载播种默认关键字规则（已有自定义规则
/// 原样保留）；播种标记置位后用户删光规则也不复活。
pub fn seed_keyword_rules(s: &mut AppSettings) {
    if !s.keyword_rules_seeded {
        if s.keyword_rules.is_empty() {
            s.keyword_rules = default_keyword_rules();
        }
        s.keyword_rules_seeded = true;
    }
}

pub fn save_settings(s: &AppSettings) {
    if let Some(dir) = settings_path().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let _ = crate::engine::atomic_write(&settings_path(), text.as_bytes());
    }
}

pub fn attempt_label_pub(a: &CookieAttempt) -> String {
    match a {
        None => "无 Cookie 直连".to_string(),
        Some(CookieSpec::Browser(b)) => format!("浏览器 {}", b),
    }
}

/// 浏览器 Cookie 库/配置目录候选（macOS/Windows/Linux 都列，存在任一即算已装）。
/// 1.0.12：auto 只试本机真装了的浏览器——旧版 7 个全试，没装的也逐个
/// 报「找不到 Cookie 库」，加上任务自动重试整链重跑，看起来像无限循环。
fn browser_profile_candidates(name: &str, home: &std::path::Path) -> Vec<PathBuf> {
    let rels: &[&str] = match name {
        "safari" => &["Library/Cookies", "Library/Containers/com.apple.Safari/Data/Library/Cookies"],
        // Windows：home = C:\Users\<用户>，%LOCALAPPDATA% = home/AppData/Local、
        // %APPDATA% = home/AppData/Roaming。Chromium 系 Cookie 库在
        // User Data/Default/Network/Cookies（旧版 Default/Cookies），
        // yt-dlp --cookies-from-browser 按浏览器名自己定位，这里只判已装。
        "chrome" => &["Library/Application Support/Google/Chrome/Default/Network/Cookies", "Library/Application Support/Google/Chrome", "AppData/Local/Google/Chrome/User Data/Default/Network/Cookies", "AppData/Local/Google/Chrome/User Data/Default/Cookies", "AppData/Local/Google/Chrome/User Data", ".config/google-chrome/Default/Network/Cookies", ".config/google-chrome"],
        "edge" => &["Library/Application Support/Microsoft Edge/Default/Network/Cookies", "Library/Application Support/Microsoft Edge/Default/Cookies", "Library/Application Support/Microsoft Edge", "AppData/Local/Microsoft/Edge/User Data/Default/Network/Cookies", "AppData/Local/Microsoft/Edge/User Data/Default/Cookies", "AppData/Local/Microsoft/Edge/User Data", ".config/microsoft-edge/Default/Network/Cookies", ".config/microsoft-edge/Default/Cookies", ".config/microsoft-edge"],
        "firefox" => &["Library/Application Support/Firefox/Profiles", "AppData/Roaming/Mozilla/Firefox/Profiles", "AppData/Roaming/Mozilla/Firefox/profiles.ini", ".mozilla/firefox"],
        "chromium" => &["Library/Application Support/Chromium/Default/Network/Cookies", "Library/Application Support/Chromium", "AppData/Local/Chromium/User Data/Default/Network/Cookies", "AppData/Local/Chromium/User Data/Default/Cookies", "AppData/Local/Chromium/User Data", ".config/chromium/Default/Network/Cookies", ".config/chromium"],
        "brave" => &["Library/Application Support/BraveSoftware/Brave-Browser/Default/Network/Cookies", "Library/Application Support/BraveSoftware/Brave-Browser", "AppData/Local/BraveSoftware/Brave-Browser/User Data/Default/Network/Cookies", "AppData/Local/BraveSoftware/Brave-Browser/User Data/Default/Cookies", "AppData/Local/BraveSoftware/Brave-Browser/User Data", ".config/BraveSoftware/Brave-Browser/Default/Network/Cookies", ".config/BraveSoftware/Brave-Browser"],
        "arc" => &["Library/Application Support/Arc"],
        _ => &[],
    };
    rels.iter().map(|r| home.join(r)).collect()
}

pub fn browser_installed(name: &str, home: &std::path::Path) -> bool {
    browser_profile_candidates(name, home).iter().any(|p| p.exists())
}

/// 按策略生成鉴权尝试列表。auto：直连 + 本机已装浏览器（Edge 在前），
/// 每档只出现一次；browser 为用户显式指定，照单试再回落直连；
/// 老设置的 strategy "file" 落进 auto（导出文件方向已删除）。
pub fn cookie_attempts(s: &AppSettings) -> Vec<CookieAttempt> {
    cookie_attempts_in(s, &home_dir())
}

pub fn cookie_attempts_in(s: &AppSettings, home: &std::path::Path) -> Vec<CookieAttempt> {
    const BROWSERS: [&str; 7] = ["edge", "safari", "chrome", "firefox", "chromium", "brave", "arc"]; // 1.0.13 Edge 优先（用户 YouTube 登录在 Edge）
    match s.strategy.as_str() {
        "none" => vec![None],
        "browser" => vec![Some(CookieSpec::Browser(s.browser.clone())), None],
        _ => {
            let mut v = vec![None];
            for b in BROWSERS {
                if browser_installed(b, home) {
                    v.push(Some(CookieSpec::Browser(b.to_string())));
                }
            }
            v
        }
    }
}

/// YouTube 鉴权拦截（要登录/机器人验证/PO Token）：整链试完仍失败时，
/// GUI 自动重试只会把同一条链原样重跑（截图里的循环），必须停下等用户
/// 处理（浏览器登录/换网络）后手动重试。
pub fn yt_auth_blocked(text: &str) -> bool {
    let low = text.to_lowercase();
    ["sign in to confirm", "not a bot", "sign in to watch", "please sign in", "login required", "authentication required", "要求验证登录", "仍被站点拦截", "po token", "potoken"]
        .iter().any(|h| low.contains(h))
}

/// 这个错误值不值得换个方式再试（韬侠的两组关键词）：
/// 一组是站点拦截（要登录、机器人验证、429/403、nsig、player_response），
/// 一组是 Cookie 没读到（找不到库、解密失败、钥匙串、打不开）。
/// 不是这两类（比如视频不存在、私享视频）就别浪费时间，直接报错。
fn error_needs_retry(text: &str) -> bool {
    const AUTH_BLOCK_HINTS: &[&str] = &[
        "sign in to confirm",
        "not a bot",
        "http error 429",
        "http error 403",
        "sign in to watch",
        "log in",
        "cookies",
        "account",
        "nsig",
        "player_response",
        "potd",
    ];
    const COOKIE_READ_HINTS: &[&str] = &[
        "cookies-from-browser",
        "could not find",
        "cannot decrypt",
        "failed to decrypt",
        "keyring",
        "cookies database",
        "unable to open",
        "browser",
    ];
    let low = text.to_lowercase();
    AUTH_BLOCK_HINTS.iter().any(|h| low.contains(h))
        || COOKIE_READ_HINTS.iter().any(|h| low.contains(h))
}

/// yt-dlp 参数组装：页面 URL 前一律加 `--` 分隔，以 `-` 开头的 URL
/// 不会被 yt-dlp 当选项解析（0.9.3）。三处调用（解析尝试、安卓重试、
/// 原生下载合并）都走这两个组装函数，单测钉住 `--` 在 URL 前。
fn ytdlp_page_args(args: Vec<String>, page_url: &str) -> Vec<String> {
    ytdlp_page_args_with_proxy(args, page_url, crate::engine::current_proxy_url())
}

/// 代理做成参数：单测直接传值，不再改进程全局代理——此前测试
/// set_proxy_url(3067) 与并行跑的 engine 本地服务器测试竞态，
/// 那一瞬间建的客户端把 127.0.0.1 请求发去死端口，3 个测试假红。
fn ytdlp_page_args_with_proxy(mut args: Vec<String>, page_url: &str, proxy: Option<String>) -> Vec<String> {
    // 1.0.58 统一代理：yt-dlp 解析与原生下载都走 --proxy（空 = 不传，原行为）
    if let Some(p) = proxy {
        args.push("--proxy".to_string());
        args.push(p);
    }
    args.push("--".to_string());
    args.push(page_url.to_string());
    args
}

fn ytdlp_download_args(
    client: Option<&str>,
    cookies: &CookieAttempt,
    format_sel: &str,
    out_file: &std::path::Path,
    page_url: &str,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(c) = client {
        args.push("--extractor-args".to_string());
        args.push(format!("youtube:player_client={}", c));
    }
    args.extend(cookie_args(cookies));
    args.push("-f".to_string());
    args.push(format_sel.to_string());
    args.push("--merge-output-format".to_string());
    args.push("mp4".to_string());
    // 机器可读进度（0.16.7）：原生下载档以前不报进度，任务行
    // 全程 0% 空条；--newline 让每条进度独占一行便于逐行解析
    args.push("--newline".to_string());
    args.push("--progress-template".to_string());
    args.push(
        "hapcd-progress:%(progress.downloaded_bytes)s/%(progress.total_bytes)s/%(progress.total_bytes_estimate)s"
            .to_string(),
    );
    args.push("-o".to_string());
    args.push(out_file.to_string_lossy().to_string());
    ytdlp_page_args(args, page_url)
}

/// 在上限内挑格式：先取满足 0 < dim <= quality 的最高者；
/// 都不满足（比如只有 2160p）就退回最低清晰度，不让下载直接失败。
/// quality == 0 为不设限；dim == 0（没给尺寸）按满足上限算。
/// 调用方传的是短边（见 short_side），不是高。
fn pick_under_cap(cands: &[(u32, String)], quality: u32) -> Option<(u32, String)> {
    if cands.is_empty() {
        return None;
    }
    let mut under: Vec<&(u32, String)> = cands
        .iter()
        .filter(|(h, _)| quality == 0 || *h == 0 || *h <= quality)
        .collect();
    under.sort_by_key(|(h, _)| *h);
    if let Some(best) = under.last() {
        return Some((*best).clone());
    }
    // 全都高于上限：退回最低清晰度
    let mut sorted: Vec<&(u32, String)> = cands.iter().collect();
    sorted.sort_by_key(|(h, _)| *h);
    sorted.first().map(|c| (*c).clone())
}

/// 从 yt-dlp 的 formats 里挑 m3u8：返回（视频那档（高，地址，是否纯视频），纯音频 m3u8 地址）。
/// video_only 为真时，调用方还要再下音频那档并合并，不然下到的是没声音的文件。
/// 音画合一的 m3u8（vcodec/acodec 都有，或没给）不用另下音频；纯音频按 abr/tbr 挑最高的。
fn pick_m3u8_video_audio(formats: &[YtFormat], quality: u32) -> (Option<(u32, String, bool)>, Option<String>) {
    let mut video_cands: Vec<(u32, String, bool)> = Vec::new(); // (height, url, video_only)
    let mut audio_cands: Vec<(f64, String)> = Vec::new(); // (abr/tbr, url) 纯音频
    for f in formats {
        let proto = f.protocol.as_deref().unwrap_or("");
        let url = match &f.url {
            Some(u) => u.clone(),
            None => continue,
        };
        if !proto.contains("m3u8") && !url.contains(".m3u8") {
            continue;
        }
        // 1.0.18：YouTube HLS 清单（manifest.googlevideo，itag/614 等）
        // 签名短命、拉清单常 404，且分片是 fMP4——不走 m3u8 档，
        // 直接落到直链/yt-dlp 原生档重新解析
        if url.contains("manifest.googlevideo.com") || url.contains("googlevideo.com/api/manifest") {
            continue;
        }
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v == "none" && a != "none" {
            audio_cands.push((f.abr.or(f.tbr).unwrap_or(0.0), url));
        } else {
            // 纯视频（a == "none"）或音画合一（a 有值或没给）；清晰度按短边算
            video_cands.push((short_side(f), url, a == "none"));
        }
    }
    let pairs: Vec<(u32, String)> = video_cands.iter().map(|(h, u, _)| (*h, u.clone())).collect();
    let picked = pick_under_cap(&pairs, quality).and_then(|(h, u)| {
        video_cands
            .iter()
            .find(|(_, uu, _)| *uu == u)
            .map(|(_, _, vo)| (h, u, *vo))
    });
    let audio = audio_cands
        .iter()
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, u)| u.clone());
    (picked, audio)
}

/// 直链音画合一格式里挑：按短边上限取最高分（短边*10 + mp4 加 1）；
/// 都不满足上限就退回短边最小的，不让下载直接失败。
fn pick_direct_combined(formats: &[YtFormat], quality: u32) -> Option<String> {
    let mut combined: Vec<(u32, u32, String)> = Vec::new(); // (score, short_side, url)
    for f in formats {
        let url = match &f.url {
            Some(u) => u,
            None => continue,
        };
        // vcodec/acodec 没给（None）一般是直链文件，按音画合一算；
        // 明确标 "none" 的才是纯视频轨/纯音频轨
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v != "none" && a != "none" {
            let d = short_side(f);
            let is_mp4 = f.ext.as_deref() == Some("mp4");
            let score = d * 10 + if is_mp4 { 1 } else { 0 };
            combined.push((score, d, url.clone()));
        }
    }
    let mut under: Vec<&(u32, u32, String)> = combined
        .iter()
        .filter(|(_, d, _)| quality == 0 || *d == 0 || *d <= quality)
        .collect();
    under.sort_by_key(|(s, _, _)| *s);
    match under.last() {
        Some((_, _, u)) => Some((*u).clone()),
        None => {
            let mut sorted: Vec<&(u32, u32, String)> = combined.iter().collect();
            sorted.sort_by_key(|(_, d, _)| *d);
            sorted.first().map(|(_, _, u)| (*u).clone())
        }
    }
}

/// 只有分离音视频轨时用：按短边上限挑最好的纯视频轨（format_id）和最好的纯音频轨（format_id），
/// 调用方拿 `-f <视频>+<音频>` 让 yt-dlp 自己下合并。
fn pick_split_tracks(formats: &[YtFormat], quality: u32) -> (Option<String>, Option<String>) {
    let mut video_cands: Vec<(u32, u32, String)> = Vec::new(); // (short_side, score, format_id)
    let mut audio_cands: Vec<(f64, String)> = Vec::new(); // (abr/tbr, format_id)
    for f in formats {
        let Some(fid) = &f.format_id else {
            continue;
        };
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v != "none" && a == "none" {
            let d = short_side(f);
            let score = d * 10 + if f.ext.as_deref() == Some("mp4") { 1 } else { 0 };
            video_cands.push((d, score, fid.clone()));
        } else if v == "none" && a != "none" {
            audio_cands.push((f.abr.or(f.tbr).unwrap_or(0.0), fid.clone()));
        }
    }
    // 视频：上限内短边最大的；都不满足退回短边最小的
    let video = {
        let mut under: Vec<&(u32, u32, String)> = video_cands
            .iter()
            .filter(|(d, _, _)| quality == 0 || *d == 0 || *d <= quality)
            .collect();
        under.sort_by_key(|(_, s, _)| *s);
        under
            .last()
            .map(|(_, _, id)| (*id).clone())
            .or_else(|| {
                let mut sorted: Vec<&(u32, u32, String)> = video_cands.iter().collect();
                sorted.sort_by_key(|(d, _, _)| *d);
                sorted.first().map(|(_, _, id)| (*id).clone())
            })
    };
    let audio = audio_cands
        .iter()
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, id)| id.clone());
    (video, audio)
}

/// 下纯音频 m3u8，ffmpeg 合到视频文件里（-c copy，不重编码）。
/// 合失败、音频下失败、没装 ffmpeg 都只警告，不让整个下载失败——视频文件本身还在。
async fn merge_m3u8_audio(audio_url: &str, out_file: &std::path::Path, threads: usize, limit: &Option<String>, cancel: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
    println!("这个 m3u8 只有画面，正在下音频再合并…");
    if !crate::stream::ffmpeg_available() {
        println!("没装 ffmpeg，合不了音视频：视频文件已在 {}（只有画面）", out_file.display());
        return;
    }
    let stem = out_file
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    let audio_tmp = out_file.with_file_name(format!(".{}-audio-tmp.mp4", stem));
    let merged_tmp = out_file.with_file_name(format!(".{}-merged-tmp.mp4", stem));
    let noop: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(|_, _| {});
    let res = (|| async {
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let r = crate::stream::download_stream(audio_url, &audio_tmp, threads, None, lim.clone(), noop, None, cancel.clone()).await;
        if let Some(h) = refill {
            h.abort();
        }
        r
    })()
    .await;
    if let Err(e) = res {
        println!("音频下载失败（{}），留下的只有画面：{}", e, out_file.display());
        let _ = std::fs::remove_file(&audio_tmp);
        return;
    }
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(out_file)
        .arg("-i")
        .arg(&audio_tmp)
        .args(["-c", "copy", "-map", "0:v:0", "-map", "1:a:0"])
        .arg(&merged_tmp)
        .status();
    match status {
        Ok(s) if s.success() => {
            if std::fs::rename(&merged_tmp, out_file).is_ok() {
                println!("音视频已合并");
            } else {
                println!("合并好了但改不回原名，合并后的文件在 {}", merged_tmp.display());
            }
            let _ = std::fs::remove_file(&audio_tmp);
        }
        _ => {
            println!("ffmpeg 合并失败，留下的只有画面：{}（音频临时文件在 {}）", out_file.display(), audio_tmp.display());
            let _ = std::fs::remove_file(&merged_tmp);
        }
    }
}

/// Cookie 只走浏览器直读（--cookies-from-browser）：应用直接从已登录
/// 浏览器读，用户无需导出任何文件（导出方向已否决删除）。
#[derive(Clone, Debug, PartialEq)]
pub enum CookieSpec {
    Browser(String),
}

fn cookie_args(spec: &Option<CookieSpec>) -> Vec<String> {
    match spec {
        Some(CookieSpec::Browser(b)) => vec!["--cookies-from-browser".to_string(), b.clone()],
        None => vec![],
    }
}

async fn ytdlp_json(args: &[String]) -> Result<std::process::Output> {
    tokio::process::Command::new(ytdlp_bin())
        .args(args)
        .output()
        .await
        .context("调 yt-dlp 失败")
}

/// yt-dlp 解析页面：按鉴权尝试列表依次试（韬侠的自动模式）——先直连，被拦截时
/// 换浏览器 Cookie 再试；每一步的错误先分类：不是拦截/读不到 Cookie 这类
/// （比如视频不存在）就直接报错，不浪费时间。
/// 链条走完还被拦，最后换安卓客户端再试一次（不带 Cookie；安卓客户端常能绕过，
/// 但 SABR 实验可能只剩低清晰度）。
/// 注意：浏览器里登录了不等于 yt-dlp 能用——yt-dlp 是独立进程，读不到浏览器的
/// 登录状态，必须显式传 Cookie 才行。
/// 返回（JSON 文本，用的客户端：None=默认，Some("android")=安卓，解析成功那档用的 Cookie）。
/// 后面原生下载那档也要带同一个客户端参数和 Cookie，不然又会撞上验证。
async fn fetch_yt_json(
    page_url: &str,
    attempts: &[CookieAttempt],
) -> Result<(Vec<u8>, Option<&'static str>, CookieAttempt)> {
    // 每档只试一次（去重），总尝试数有界，绝不循环
    let mut uniq: Vec<CookieAttempt> = Vec::new();
    for a in attempts { if !uniq.contains(a) { uniq.push(a.clone()); } }
    let attempts = &uniq[..];
    let core: Vec<String> = vec!["-J".to_string(), "--no-playlist".to_string(), "--no-warnings".to_string()];
    let mut last_err = String::new();
    let mut last_retryable = false;
    let mut decrypt_failure = String::new();
    for (i, attempt) in attempts.iter().enumerate() {
        println!("解析尝试：{}…", attempt_label_pub(attempt));
        let mut args: Vec<String> = core.clone();
        args.extend(cookie_args(attempt));
        let args = ytdlp_page_args(args, page_url);
        // 活动日志留确切参数（只有浏览器名，无 Cookie 值）
        println!("yt-dlp 参数：{}", args.join(" "));
        let out = ytdlp_json(&args).await?;
        if out.status.success() {
            return Ok((out.stdout, None, attempt.clone()));
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // 1.0.13：钥匙串解密失败单独记（Edge/Chrome macOS 常见：浏览器没退、
        // 钥匙串弹窗点了拒绝），最终错误里与站点拦截分开说明
        let low_err = last_err.to_lowercase();
        if low_err.contains("decrypt") || low_err.contains("keyring") || low_err.contains("safe storage") {
            decrypt_failure = format!("{}：{}", attempt_label_pub(attempt), last_err.lines().last().unwrap_or(""));
            println!("⚠️ Cookie 解密失败（{}）：完全退出该浏览器后重试，macOS 钥匙串弹窗点「允许」；或换指定浏览器。", attempt_label_pub(attempt));
        }
        last_retryable = error_needs_retry(&last_err);
        if last_retryable && i + 1 < attempts.len() {
            continue;
        }
        break;
    }
    if !last_retryable {
        return Err(anyhow!("yt-dlp 解析失败：{}", last_err.trim()));
    }
    // 链条走完还被拦：换安卓客户端（不带 Cookie）最后试一次
    println!("YouTube 要求验证登录，换 ios/android_vr 客户端最后试一次（清晰度可能低一些）…");
    let mut retry: Vec<String> = vec!["--extractor-args".to_string(), "youtube:player_client=ios,android_vr".to_string()];
    retry.extend(core.iter().cloned());
    let retry = ytdlp_page_args(retry, page_url);
    let out2 = ytdlp_json(&retry).await?;
    if out2.status.success() {
        return Ok((out2.stdout, Some("ios,android_vr"), None));
    }
    let err2 = String::from_utf8_lossy(&out2.stderr).trim().to_string();
    let tried: Vec<String> = attempts.iter().map(attempt_label_pub).collect();
    let decrypt_note = if decrypt_failure.is_empty() { String::new() } else { format!("\n🔑 Cookie 解密失败（与站点拦截是两回事）：{decrypt_failure}。处理：完全退出 Edge/Chrome 后重试，macOS 钥匙串弹窗（Microsoft Edge Safe Storage）点「允许」；仍不行就在设置·下载换一个指定浏览器再试。") };
    Err(anyhow!(
        "yt-dlp 解析失败：{}{}\n\n已尝试：{}\n💡 提示：仍被站点拦截（YouTube 要求验证登录/PO Token），已停止自动重试，不会循环。处理办法：①在已装浏览器里登录 YouTube 后，在设置·下载把解锁方式选为该浏览器（Chrome/Edge 读 Cookie 前需完全退出浏览器）；②或在设置·下载把解锁方式切到指定浏览器选 Edge（读前完全退出 Edge，钥匙串弹窗点允许）；③更新 yt-dlp 到最新版；④换个网络/IP 再手动重试。",
        err2,
        decrypt_note,
        tried.join(" -> ")
    ))
}

/// progress：有就把下载进度回写给调用方（GUI 的任务行就靠它刷进度条）；
/// 不填就用空回调，命令行照常用 indicatif 的进度条。
/// 三档都有进度：m3u8 / 直链走引擎回调，原生合并档解析 yt-dlp 进度模板行（0.16.7）。
/// 等 yt-dlp 子进程结束，期间每 200ms 查一次取消标志；点了暂停/取消就杀掉子进程。
/// （tokio::select! 拿不到 child 的可变借用，所以用 try_wait 轮询。）
#[cfg(test)]
async fn wait_child(
    child: &mut tokio::process::Child,
    cancel: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<std::process::ExitStatus> {
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(status),
            None => {
                if crate::engine::is_cancelled(cancel) {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(crate::engine::stopped_err());
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

/// 解析 yt-dlp 进度模板行 `hapcd-progress:<已下>/<总量>/<估算总量>`
/// （字段可能是 NA）。返回（已下，总量）；总量优先真值、其次估算。
pub fn parse_ytdlp_progress(line: &str) -> Option<(u64, u64)> {
    let rest = line.trim().strip_prefix("hapcd-progress:")?;
    let mut it = rest.split('/');
    let downloaded: u64 = it.next()?.trim().parse().ok()?;
    let total: u64 = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let estimate: u64 = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    Some((downloaded, if total > 0 { total } else { estimate }))
}

/// 分离轨两段下载（视频轨下完再下音频轨）的进度聚合：第二段
/// downloaded 从 0 重来时，把第一段总量垫进基数，任务行进度
/// 单调前进不回跳。返回（聚合已下，聚合总量）。
#[derive(Default)]
pub struct YtProgressAgg {
    base: u64,
    base_total: u64,
    last_downloaded: u64,
    last_total: u64,
}

impl YtProgressAgg {
    pub fn feed(&mut self, downloaded: u64, total: u64) -> (u64, u64) {
        if downloaded < self.last_downloaded && self.last_total > 0 {
            // 新一段开始：上一段按其总量计入基数
            self.base += self.last_total;
            self.base_total += self.last_total;
        }
        self.last_downloaded = downloaded;
        if total > 0 {
            self.last_total = total;
        }
        (self.base + downloaded, self.base_total + self.last_total)
    }
}

pub async fn download_yt(
    page_url: &str,
    output: &Option<PathBuf>,
    threads: usize,
    limit: &Option<String>,
    quality: u32,
    attempts: Vec<CookieAttempt>,
    progress: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<PathBuf> {
    check_ytdlp()?;
    println!("yt-dlp 版本：{}（{}）", ytdlp_version(), ytdlp_bin().display());
    println!("解析：{}", page_url);
    if quality == 0 {
        println!("清晰度：不设限（拿最高）");
    } else {
        println!("清晰度上限：{}p（短边；--quality 可改，0 为不设限）", quality);
    }
    let (json, client, cookies) = fetch_yt_json(page_url, &attempts).await?;
    let info: YtInfo = serde_json::from_slice(&json).context("yt-dlp 返回的 JSON 解析失败")?;
    let title = crate::tasks::sanitize_filename(info.title.as_deref().unwrap_or("video"));
    let formats = info.formats.unwrap_or_default();
    if formats.is_empty() {
        return Err(anyhow!("这个页面没找到可下载的视频格式"));
    }
    // GUI 传了进度回调就用它的；命令行没传，各档里现建 indicatif 进度条自己的回调
    let gui_cb = progress;
    let out_dir = match output {
        Some(p) if p.is_dir() => p.clone(),
        _ => PathBuf::from("."),
    };
    let out_file = match output {
        Some(p) if !p.is_dir() => p.clone(),
        _ => out_dir.join(format!("{}.mp4", title)),
    };
    // 输出目录不存在先建，免得 yt-dlp/engine 写 .part 时才失败
    if let Some(parent) = out_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }

    // 1. m3u8 主播放列表 → 自己的 stream 引擎（按上限挑清晰度）
    // YouTube 的 HLS 是音视频分离的：视频 m3u8 只有画面，音频是另一个 m3u8；
    // 只下视频那档就会没声音——视频那档是纯视频时，再下最好的纯音频 m3u8，ffmpeg 合在一起。
    // 音画合一的 m3u8（比如 Mux 测试流）不用另下音频。
    let (picked_video, audio_url) = pick_m3u8_video_audio(&formats, quality);
    if let Some((h, url, video_only)) = picked_video {
        println!("解析到 m3u8（{}p），走流媒体引擎", h);
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let (pb, cb) = match gui_cb.clone() {
            Some(g) => (None, g),
            None => {
                let (pb, c) = crate::progress::new_stream_bar();
                (Some(pb), c)
            }
        };
        let cap = if quality == 0 { None } else { Some(quality) };
        let res = crate::stream::download_stream(&url, &out_file, threads, cap, lim.clone(), cb, None, cancel.clone()).await;
        if let Some(pb) = pb {
            if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
        }
        if let Some(handle) = refill {
            handle.abort();
        }
        match res {
            Ok(_) => {
                // 纯视频 + 有音频 m3u8：下音频并合并；合失败不报错，留视频文件并明说
                if video_only {
                    match audio_url {
                        Some(au) => merge_m3u8_audio(&au, &out_file, threads, limit, &cancel).await,
                        None => println!("这个视频的 m3u8 没找到音频轨，下到的是只有画面的文件"),
                    }
                }
                return Ok(out_file);
            }
            // 1.0.18：m3u8 档任何失败（fMP4 分片、清单过期 404 等）
            // 都不报错退出，改走下面的直链 / yt-dlp 原生下载；
            // 只有用户暂停/取消才真停
            Err(e) if !crate::engine::is_cancelled(&cancel) => {
                println!("m3u8 档失败（{}），改走直链 / yt-dlp 原生下载", e);
                println!("这个 HLS 是 fMP4 分片，流媒体引擎下不了，改走 yt-dlp 原生下载");
                // stream 引擎可能留了临时目录（.<文件名>-hapcd-tmp-<随机>），清理掉
                if let Some(stem) = out_file.file_stem().and_then(|s| s.to_str()) {
                    let parent = out_file
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from("."));
                    let prefix = format!(".{}-hapcd-tmp-", stem);
                    if let Ok(rd) = std::fs::read_dir(&parent) {
                        for ent in rd.flatten() {
                            if ent.file_name().to_string_lossy().starts_with(&prefix) {
                                let _ = std::fs::remove_dir_all(ent.path());
                            }
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }

    // 2. 音画合一的直链 → 自己的 engine（按短边上限挑）
    if let Some(url) = pick_direct_combined(&formats, quality) {
        println!("解析到直链，走下载引擎：{}", url);
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let (pb, cb) = match gui_cb.clone() {
            Some(g) => (None, g),
            None => {
                let (pb, c) = crate::progress::new_progress_bar();
                (Some(pb), c)
            }
        };
        let auth = if crate::hf::is_hf_url(&url) { crate::hf::token() } else { None };
        let res = crate::engine::download(&url, &out_file, threads, cb, lim.clone(), auth.as_deref(), None, cancel.clone()).await;
        if let Some(pb) = pb {
            if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
        }
        if let Some(handle) = refill {
            handle.abort();
        }
        return res;
    }

    // 3. 只有分离音视频轨 → yt-dlp 自己下并合并
    // 清晰度按短边算：yt-dlp 的选择器写不出“短边 ≤ 上限”（height<=1080 会把竖屏 1080x1920 漏掉，
    // width<=1080 又会把横屏 1080p 漏掉），所以直接在 Rust 里按短边挑好 format_id 传进去。
    println!("只有分离音视频轨，让 yt-dlp 自己下载合并（调 ffmpeg）");
    let (vid, aid) = pick_split_tracks(&formats, quality);
    let format_sel = match (vid, aid) {
        (Some(v), Some(a)) => format!("{}+{}", v, a),
        (Some(v), None) => v,
        (None, Some(a)) => a,
        // 拿不到 format_id（基本不会）：退回老的选择器
        (None, None) => if quality == 0 {
            "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/b".to_string()
        } else {
            format!(
                "bv*[height<={}][ext=mp4]+ba[ext=m4a]/b[height<={}][ext=mp4]/b[height<={}]",
                quality, quality, quality
            )
        },
    };
    // 解析时换了客户端 / 用了 Cookie，这里也要带同一个（按解析成功那档的 Cookie），
    // 不然原生下载又会撞上验证
    // yt-dlp 自己下并合并：起子进程后轮询取消标志，点了停就杀掉它；
    // 它留下的 .part 文件还在，下次重试会从断点续传。
    let dl_args = ytdlp_download_args(client, &cookies, &format_sel, &out_file, page_url);
    let mut child = tokio::process::Command::new(ytdlp_bin())
        .args(&dl_args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("调 yt-dlp 下载失败")?;
    // 逐行读 stdout 的进度模板行回写任务行；stderr 收尾巴做错误信息。
    // 读行放后台任务，主循环轮询子进程+取消（同 wait_child 口径）。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let err_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(err) = child.stderr.take() {
        let buf = err_buf.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                g.push_str(&line);
                g.push('\n');
                if g.len() > 4096 {
                    // 1.0.44：cut 可能落在多字节字符中间，drain 会 panic
                    // 杀掉读 stderr 的任务，管道塞满后 yt-dlp 永久挂住。
                    let mut cut = g.len() - 4096;
                    while !g.is_char_boundary(cut) { cut += 1; }
                    g.drain(..cut);
                }
            }
        });
    }
    let mut agg = YtProgressAgg::default();
    let status = loop {
        while let Ok(line) = rx.try_recv() {
            if let (Some((cur, total)), Some(cb)) = (parse_ytdlp_progress(&line), gui_cb.as_ref()) {
                let (cur, total) = agg.feed(cur, total);
                cb(cur, total);
            }
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if crate::engine::is_cancelled(&cancel) {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(crate::engine::stopped_err());
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    };
    if status.success() {
        Ok(out_file)
    } else {
        let tail = err_buf.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
        if tail.is_empty() {
            Err(anyhow!("yt-dlp 下载失败"))
        } else {
            Err(anyhow!("yt-dlp 下载失败：{}", tail.lines().last().unwrap_or("")))
        }
    }
}


#[cfg(test)]
mod tests {
    use super::{browser_profile_candidates, cookie_attempts, cookie_attempts_in, yt_auth_blocked, error_needs_retry, parse_ytdlp_progress, YtProgressAgg, pick_direct_combined, pick_m3u8_video_audio, pick_split_tracks, pick_under_cap, short_side, wait_child, ytdlp_download_args, ytdlp_page_args, ytdlp_page_args_with_proxy, CookieSpec, AppSettings, KeywordRule, YtFormat, migrate_tg_proxy};

    #[test]
    fn old_settings_json_without_0100_fields_still_loads() {
        // 0.9.x 的 settings.json（没有 0.10.0 新字段）必须原样读进来，
        // 新字段全落默认值；老字段的值不能被默认值盖掉。
        let old = r#"{
            "strategy": "browser", "browser": "chrome", "theme": "dark",
            "theme_color": 3, "density": "compact", "threads": 8,
            "desktop_notify": false, "sidebar_width": 260.0
        }"#;
        let s: AppSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.theme, "dark");
        assert_eq!(s.theme_color, 3);
        assert_eq!(s.density, "compact");
        assert!(!s.desktop_notify);
        assert_eq!(s.language, "system");
        assert_eq!(s.ui_font_size, 15.0); // 1.0.29 默认 15
        assert_eq!(s.term_theme_light, "hapcd-light");
        assert_eq!(s.term_theme_dark, "hapcd-dark");
        assert_eq!(s.term_font_family, "");
        assert_eq!(s.term_font_size, 15.0); // 0.12.0 默认字号 15
        // 0.12.0 终端设置新字段：老文件缺失时取 Navop 同款默认。
        assert_eq!(s.term_theme_mode, "follow");
        assert_eq!(s.term_line_height, 1.4);
        assert!(!s.term_cursor_blink);
        assert!(s.term_same_text_highlight);
        assert!(!s.term_line_numbers);
        assert!(!s.term_timestamps);
        assert_eq!(s.term_scrollback, 10_000);
        assert!(s.term_auto_log);
        assert!(s.term_auto_copy);
        assert!(s.term_middle_paste);
        assert!(!s.term_right_paste);
        assert!(s.term_paste_image_upload);
        assert!(s.term_path_sync);
        assert!(s.term_cmd_autocomplete);
        assert!(s.term_suggestion_popup);
        assert_eq!(s.term_suggestion_opacity, 0.96);
        assert_eq!(s.term_encoding, "UTF-8");
        assert!(!s.term_record_typed_history);
        assert!(s.term_multiline_paste_confirm);
        assert!(s.term_dangerous_confirm);
        assert!(s.term_wheel_arrows);
        assert_eq!(s.term_notify_timing, "unfocused");
        assert!(s.term_custom_shells.is_empty());
        assert_eq!(s.term_bg_light, "");
        assert_eq!(s.term_bg_dark, "");
        assert!(s.keyword_highlight_enabled);
        assert!(s.keyword_rules.is_empty(), "serde 层老文件无规则字段为空，播种在 load 时做");
        assert!(!s.keyword_rules_seeded);
        assert!(s.sftp_show_hidden, "默认显示隐藏文件 = 升级前行为");
        // 0.11.0 笔记字段：老文件没有 → 全落默认值。
        assert!(s.notes_autosave);
        assert!(!s.notes_outline_open);
        assert_eq!(s.notes_dir, "");
        assert_eq!(s.notes_default_view, "preview");
        assert_eq!(s.notes_font, ""); // 1.0.48 空 = 自动字体栈
        assert_eq!(s.notes_code_font, "Menlo");
        // 0.11.2 SFTP 字段：老文件没有 → 全落默认值。
        assert!(s.sftp_direct_transfer && s.sftp_folder_merge && s.sftp_file_overwrite);
        assert_eq!(s.sftp_default_local_dir, "");
        assert_eq!(s.sftp_editor_open_mode, "builtin");
        assert_eq!(s.sftp_editor_display, "embedded");
        assert_eq!(s.sftp_external_editor, "");
        assert!(s.sftp_external_auto_upload && s.sftp_editor_check_remote);
        assert_eq!(s.sftp_editor_max_mib, 10);
        // 空对象（什么字段都没有）也要能读。
        let empty: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.term_font_size, 15.0);
    }

    #[test]
    fn keyword_rules_round_trip_through_json() {
        let mut s = AppSettings::default();
        s.keyword_rules = vec![
            KeywordRule { keyword: "ERROR".into(), color: "#FF0000".into(), enabled: true, note: "错".into(), notify: true },
            KeywordRule { keyword: "失败".into(), color: "#00FF00".into(), enabled: false, note: String::new(), notify: false },
        ];
        s.term_theme_dark = "tokyo-night".into();
        let text = serde_json::to_string(&s).unwrap();
        let back: AppSettings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.keyword_rules, s.keyword_rules);
        assert_eq!(back.term_theme_dark, "tokyo-night");
        // 规则只写了 keyword 时 color/enabled 落默认值，不整份设置报废。
        let partial: AppSettings =
            serde_json::from_str(r#"{"keyword_rules":[{"keyword":"WARN"}]}"#).unwrap();
        assert_eq!(partial.keyword_rules[0].color, "#FF0000");
        assert!(partial.keyword_rules[0].enabled);
        assert_eq!(partial.keyword_rules[0].note, "");
        assert!(!partial.keyword_rules[0].notify);
    }

    #[test]
    fn keyword_rules_seeding_migration() {
        // 老设置无规则：播种默认 11 条。
        let mut old: AppSettings = serde_json::from_str("{}").unwrap();
        super::seed_keyword_rules(&mut old);
        assert_eq!(old.keyword_rules.len(), 11);
        assert!(old.keyword_rules_seeded);
        // 已有自定义规则：原样保留，只置标记。
        let mut custom: AppSettings =
            serde_json::from_str(r##"{"keyword_rules":[{"keyword":"MYERR","color":"#123456"}]}"##)
                .unwrap();
        super::seed_keyword_rules(&mut custom);
        assert_eq!(custom.keyword_rules.len(), 1);
        assert_eq!(custom.keyword_rules[0].keyword, "MYERR");
        // 播种后删光：不复活。
        old.keyword_rules.clear();
        super::seed_keyword_rules(&mut old);
        assert!(old.keyword_rules.is_empty());
        // 全新默认设置直接带 11 条。
        assert_eq!(AppSettings::default().keyword_rules.len(), 11);
    }

    #[test]
    fn ytdlp_args_put_dashdash_before_url() {
        // 以 - 开头的 URL 也必须落在 -- 之后，不被当选项
        let args = ytdlp_page_args(vec!["-J".to_string()], "-evil");
        assert_eq!(args, vec!["-J", "--", "-evil"]);
        let dl = ytdlp_download_args(
            Some("android"),
            &None,
            "137+140",
            std::path::Path::new("/tmp/out.mp4"),
            "https://example.com/watch?v=1",
        );
        let sep = dl.iter().position(|a| a == "--").expect("应有 -- 分隔");
        assert_eq!(dl[sep + 1], "https://example.com/watch?v=1");
        assert_eq!(sep + 2, dl.len());
        // -o 的值在 -- 之前
        let o = dl.iter().position(|a| a == "-o").unwrap();
        assert_eq!(dl[o + 1], "/tmp/out.mp4");
        assert!(o < sep);
    }

    #[test]
    fn unified_proxy_url_and_tg_migration() {
        // 默认关 = 直连（原行为）
        let mut s = AppSettings::default();
        assert_eq!(s.proxy_url(), None);
        assert_eq!(s.tg_proxy_url(), "");
        // HTTP：下载/yt-dlp 用，TG 不用（grammers 只支持 socks5）
        s.proxy_type = "http".into();
        s.proxy_host = "127.0.0.1".into();
        s.proxy_port = 3067;
        assert_eq!(s.proxy_url().as_deref(), Some("http://127.0.0.1:3067"));
        assert_eq!(s.tg_proxy_url(), "");
        // SOCKS5：TG 共用
        s.proxy_type = "socks5".into();
        assert_eq!(s.tg_proxy_url(), "socks5://127.0.0.1:3067");
        // 主机空/端口 0 不生效
        s.proxy_port = 0;
        assert_eq!(s.proxy_url(), None);
        // 老 TG 代理迁入一次，关掉后不复活
        let mut old = AppSettings { proxy_migrated: false, ..Default::default() };
        migrate_tg_proxy(&mut old, "socks5://127.0.0.1:20170");
        assert_eq!(old.proxy_url().as_deref(), Some("socks5://127.0.0.1:20170"));
        old.proxy_type = "off".into();
        migrate_tg_proxy(&mut old, "socks5://127.0.0.1:20170");
        assert_eq!(old.proxy_url(), None);
        // yt-dlp 参数带 --proxy（全局代理设置后），且在 -- 之前
        let args = ytdlp_page_args_with_proxy(
            vec!["-J".into()],
            "https://example.com/v",
            Some("http://127.0.0.1:3067".into()),
        );
        let p = args.iter().position(|a| a == "--proxy").expect("应有 --proxy");
        assert_eq!(args[p + 1], "http://127.0.0.1:3067");
        assert!(p < args.iter().position(|a| a == "--").unwrap());
    }

    #[test]
    fn ytdlp_progress_template_parses() {
        assert_eq!(
            parse_ytdlp_progress("hapcd-progress:1048576/41943040/NA"),
            Some((1048576, 41943040))
        );
        // 总量未知用估算；都未知总量 0（不覆盖已知总量由回调侧守卫）
        assert_eq!(parse_ytdlp_progress("hapcd-progress:500/NA/2000"), Some((500, 2000)));
        assert_eq!(parse_ytdlp_progress("hapcd-progress:500/NA/NA"), Some((500, 0)));
        assert_eq!(parse_ytdlp_progress("[download]  42.0% of 40MiB"), None);
        assert_eq!(parse_ytdlp_progress("hapcd-progress:NA/100/100"), None);
    }

    #[test]
    fn yt_progress_agg_two_tracks_monotonic() {
        let mut agg = YtProgressAgg::default();
        assert_eq!(agg.feed(10, 100), (10, 100)); // 视频轨
        assert_eq!(agg.feed(100, 100), (100, 100));
        assert_eq!(agg.feed(5, 20), (105, 120)); // 音频轨从 0 重来
        assert_eq!(agg.feed(20, 20), (120, 120));
    }

    #[test]
    fn auto_attempts_only_installed_browsers_once() {
        // 1.0.12：auto 只试已装浏览器（假 HOME 里只造 safari+firefox 配置目录）
        let s = AppSettings::default();
        assert_eq!(s.strategy, "auto");
        let home = std::env::temp_dir().join(format!("hapcd-yt-home-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(home.join("Library/Cookies")).unwrap();
        std::fs::create_dir_all(home.join("Library/Application Support/Firefox/Profiles")).unwrap();
        let a = cookie_attempts_in(&s, &home);
        assert_eq!(a, vec![None, Some(CookieSpec::Browser("safari".into())), Some(CookieSpec::Browser("firefox".into()))]);
        let _ = std::fs::remove_dir_all(&home);
        assert!(yt_auth_blocked("Sign in to confirm you're not a bot"));
        assert!(!yt_auth_blocked("This video is unavailable"));
    }

    #[test]
    fn browser_attempts_fall_back_to_no_cookies() {
        let s = AppSettings {
            strategy: "browser".to_string(),
            browser: "edge".to_string(),
            ..Default::default()
        };
        let a = cookie_attempts(&s);
        assert_eq!(a, vec![Some(CookieSpec::Browser("edge".to_string())), None]);
    }

    #[test]
    fn none_strategy_is_just_direct() {
        let s = AppSettings {
            strategy: "none".to_string(),
            ..Default::default()
        };
        assert_eq!(cookie_attempts(&s), vec![None]);
    }

    /// 跨平台地启动一个会睡 ~30 秒的子进程：Windows 没有 sleep 命令，
    /// 用 ping -n 31 凑 30 秒（ping 是真程序，杀掉就是停掉，不会留孤儿进程）。
    fn sleep_child() -> tokio::process::Child {
        #[cfg(windows)]
        {
            let mut c = tokio::process::Command::new("ping");
            c.args(["-n", "31", "127.0.0.1"]);
            c.stdout(std::process::Stdio::null());
            c.stderr(std::process::Stdio::null());
            c.spawn().unwrap()
        }
        #[cfg(not(windows))]
        {
            tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap()
        }
    }

    /// 跨平台地启动一个立即成功退出的子进程：Windows 没有 true 命令。
    fn true_child() -> tokio::process::Child {
        #[cfg(windows)]
        {
            let mut c = tokio::process::Command::new("ping");
            c.args(["-n", "1", "127.0.0.1"]);
            c.stdout(std::process::Stdio::null());
            c.stderr(std::process::Stdio::null());
            c.spawn().unwrap()
        }
        #[cfg(not(windows))]
        {
            tokio::process::Command::new("true").spawn().unwrap()
        }
    }

    #[tokio::test]
    async fn wait_child_kills_on_cancel() {
        // 子进程睡 30 秒：300ms 后置取消标志，wait_child 应该很快返回 Err，而不是等 30 秒
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            c2.store(true, Ordering::Relaxed);
        });
        let mut child = sleep_child();
        let start = std::time::Instant::now();
        let r = wait_child(&mut child, &Some(cancel)).await;
        assert!(r.is_err(), "取消后 wait_child 应该返回 Err");
        assert!(start.elapsed().as_secs() < 5, "应该很快停下，而不是等 30 秒，实际 {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn wait_child_ok_when_child_finishes() {
        let mut child = true_child();
        let r = wait_child(&mut child, &None).await;
        assert!(r.is_ok() && r.unwrap().success());
    }

    #[test]
    fn legacy_file_strategy_falls_back_to_auto() {
        // 导出文件方向已删除：老 settings 的 strategy "file" 按 auto 处理，
        // 只试已装浏览器，绝不读任何导出文件。
        let s = AppSettings {
            strategy: "file".to_string(),
            ..Default::default()
        };
        let home = std::env::temp_dir().join(format!("hapcd-yt-legacy-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(home.join("AppData/Local/Microsoft/Edge/User Data/Default/Network")).unwrap();
        std::fs::write(home.join("AppData/Local/Microsoft/Edge/User Data/Default/Network/Cookies"), b"x").unwrap();
        let a = cookie_attempts_in(&s, &home);
        assert_eq!(a, vec![None, Some(CookieSpec::Browser("edge".into()))]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn windows_browser_cookie_paths_constructed() {
        // Windows 路径构造：home=C:\Users\u 时各浏览器候选必须含
        // %LOCALAPPDATA%/%APPDATA% 下的真实 Cookie 库位置。
        let home = std::path::Path::new("C:/Users/u");
        let has = |name: &str, suffix: &str| browser_profile_candidates(name, home).iter()
            .any(|p| p.to_string_lossy().replace('\\', "/").ends_with(suffix));
        assert!(has("edge", "AppData/Local/Microsoft/Edge/User Data/Default/Network/Cookies"));
        assert!(has("chrome", "AppData/Local/Google/Chrome/User Data/Default/Network/Cookies"));
        assert!(has("chromium", "AppData/Local/Chromium/User Data/Default/Network/Cookies"));
        assert!(has("brave", "AppData/Local/BraveSoftware/Brave-Browser/User Data/Default/Network/Cookies"));
        assert!(has("firefox", "AppData/Roaming/Mozilla/Firefox/Profiles"));
        let dir = std::env::temp_dir().join(format!("hapcd-yt-win-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        for rel in [
            "AppData/Local/Microsoft/Edge/User Data/Default/Network",
            "AppData/Local/Google/Chrome/User Data/Default/Network",
            "AppData/Roaming/Mozilla/Firefox/Profiles/abc.default",
        ] { std::fs::create_dir_all(dir.join(rel)).unwrap(); }
        let a = cookie_attempts_in(&AppSettings::default(), &dir);
        assert_eq!(a, vec![None,
            Some(CookieSpec::Browser("edge".into())),
            Some(CookieSpec::Browser("chrome".into())),
            Some(CookieSpec::Browser("firefox".into()))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_classification() {
        assert!(error_needs_retry("ERROR: [youtube] x: Sign in to confirm you're not a bot"));
        assert!(error_needs_retry("ERROR: could not find edge cookies database in \"...\""));
        assert!(error_needs_retry("ERROR: HTTP Error 429: Too Many Requests"));
        assert!(error_needs_retry("Failed to decrypt cookie (keyring)"));
        assert!(!error_needs_retry("ERROR: [youtube] x: This video is unavailable"));
        assert!(!error_needs_retry("ERROR: [youtube] x: Private video"));
    }

    fn fmt(url: &str, height: Option<u32>, vcodec: &str, acodec: &str, abr: Option<f64>) -> YtFormat {
        YtFormat {
            url: Some(url.to_string()),
            ext: Some("mp4".to_string()),
            width: None,
            height,
            vcodec: Some(vcodec.to_string()),
            acodec: Some(acodec.to_string()),
            protocol: Some("m3u8_native".to_string()),
            format_id: None,
            tbr: None,
            abr,
        }
    }

    fn fmt_wh(url: &str, width: Option<u32>, height: Option<u32>, vcodec: &str, acodec: &str, format_id: &str) -> YtFormat {
        YtFormat {
            url: Some(url.to_string()),
            ext: Some("mp4".to_string()),
            width,
            height,
            vcodec: Some(vcodec.to_string()),
            acodec: Some(acodec.to_string()),
            protocol: Some("m3u8_native".to_string()),
            format_id: Some(format_id.to_string()),
            tbr: None,
            abr: None,
        }
    }

    #[test]
    fn short_side_uses_min_dimension() {
        // 横屏 1920x1080 和竖屏 1080x1920 都是 1080p
        assert_eq!(short_side(&fmt_wh("a", Some(1920), Some(1080), "avc1", "mp4a", "1")), 1080);
        assert_eq!(short_side(&fmt_wh("a", Some(1080), Some(1920), "avc1", "mp4a", "1")), 1080);
        assert_eq!(short_side(&fmt_wh("a", Some(720), Some(1280), "avc1", "mp4a", "1")), 720);
        // 一边没给按另一边算
        assert_eq!(short_side(&fmt("a", Some(720), "avc1", "mp4a", None)), 720);
        assert_eq!(short_side(&fmt_wh("a", None, None, "avc1", "mp4a", "1")), 0);
    }

    #[test]
    fn googlevideo_hls_manifest_never_picked() {
        // 1.0.18 回归：itag/614 清单 404，YouTube HLS 不进 m3u8 档
        let fs = vec![
            fmt("https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/614/x.m3u8", Some(1080), "avc1", "none", None),
            fmt("https://cdn.example.com/v.m3u8", Some(720), "avc1", "mp4a", None),
        ];
        let (v, _) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v.map(|(_, u, _)| u), Some("https://cdn.example.com/v.m3u8".to_string()));
    }

    #[test]
    fn portrait_m3u8_picks_1080_short_side() {
        // 竖屏 Shorts：1080x1920 那档短边是 1080，上限 1080 就该拿它，不退到 854p
        let fs = vec![
            fmt_wh("v1080.m3u8", Some(1080), Some(1920), "avc1", "none", "137"),
            fmt_wh("v720.m3u8", Some(720), Some(1280), "avc1", "none", "136"),
            fmt_wh("a.m3u8", None, None, "none", "mp4a", "140"),
        ];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((1080, "v1080.m3u8".to_string(), true)));
        assert_eq!(a, Some("a.m3u8".to_string()));
    }

    #[test]
    fn portrait_direct_combined_picks_short_side() {
        let fs = vec![
            fmt_wh("d1080.mp4", Some(1080), Some(1920), "avc1", "mp4a", "1"),
            fmt_wh("d720.mp4", Some(720), Some(1280), "avc1", "mp4a", "2"),
        ];
        assert_eq!(pick_direct_combined(&fs, 1080), Some("d1080.mp4".to_string()));
        assert_eq!(pick_direct_combined(&fs, 720), Some("d720.mp4".to_string()));
    }

    #[test]
    fn split_tracks_picks_format_ids_by_short_side() {
        // 分离轨：视频按短边挑 format_id，音频按码率挑
        let mut v137 = fmt_wh("", Some(1080), Some(1920), "avc1", "none", "137");
        v137.url = None;
        let mut v136 = fmt_wh("", Some(720), Some(1280), "avc1", "none", "136");
        v136.url = None;
        let mut a140 = fmt_wh("", None, None, "none", "mp4a", "140");
        a140.url = None;
        a140.abr = Some(128.0);
        let fs = vec![v137, v136, a140];
        assert_eq!(pick_split_tracks(&fs, 1080), (Some("137".to_string()), Some("140".to_string())));
        assert_eq!(pick_split_tracks(&fs, 720), (Some("136".to_string()), Some("140".to_string())));
    }

    #[test]
    fn split_av_picks_video_and_best_audio() {
        // YouTube 式：视频 m3u8 纯画面 + 两档纯音频
        let fs = vec![
            fmt("v854.m3u8", Some(854), "avc1", "none", None),
            fmt("a128.m3u8", None, "none", "mp4a", Some(128.0)),
            fmt("a64.m3u8", None, "none", "mp4a", Some(64.0)),
        ];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((854, "v854.m3u8".to_string(), true)));
        assert_eq!(a, Some("a128.m3u8".to_string()));
    }

    #[test]
    fn combined_m3u8_needs_no_audio() {
        // Mux 式：音画合一的 m3u8，不用另下音频
        let fs = vec![fmt("c720.m3u8", Some(720), "avc1", "mp4a", None)];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((720, "c720.m3u8".to_string(), false)));
        assert_eq!(a, None);
    }

    #[test]
    fn video_only_without_audio_track() {
        let fs = vec![fmt("v480.m3u8", Some(480), "avc1", "none", None)];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((480, "v480.m3u8".to_string(), true)));
        assert_eq!(a, None);
    }

    #[test]
    fn audio_only_alone_is_not_a_video() {
        let fs = vec![fmt("a128.m3u8", None, "none", "mp4a", Some(128.0))];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, None);
        assert_eq!(a, Some("a128.m3u8".to_string()));
    }

    fn cands() -> Vec<(u32, String)> {
        vec![
            (2160, "u2160".into()),
            (1080, "u1080".into()),
            (720, "u720".into()),
            (360, "u360".into()),
        ]
    }

    #[test]
    fn under_cap_picks_highest_within() {
        assert_eq!(
            pick_under_cap(&cands(), 1080),
            Some((1080, "u1080".into()))
        );
        assert_eq!(pick_under_cap(&cands(), 360), Some((360, "u360".into())));
    }

    #[test]
    fn all_above_cap_falls_back_to_lowest() {
        assert_eq!(pick_under_cap(&cands(), 144), Some((360, "u360".into())));
    }

    #[test]
    fn zero_means_no_cap() {
        assert_eq!(pick_under_cap(&cands(), 0), Some((2160, "u2160".into())));
    }

    #[test]
    fn unknown_height_counts_as_within_cap() {
        let c = vec![(0, "u0".into()), (2160, "u2160".into())];
        assert_eq!(pick_under_cap(&c, 1080), Some((0, "u0".into())));
    }

    #[test]
    fn empty_candidates_is_none() {
        assert_eq!(pick_under_cap(&[], 1080), None);
    }
    #[test]
    fn ui_font_size_default_15_migration() {
        // 存量旧默认 14 → 迁到 15 一次。
        let mut old: AppSettings = serde_json::from_str(r#"{"ui_font_size":14.0}"#).unwrap();
        super::migrate_ui_font_size_default(&mut old);
        assert_eq!(old.ui_font_size, 15.0);
        assert!(old.ui_font_size_default_15_migrated);
        // 迁移后用户再选 14：原样保留，不再迁。
        old.ui_font_size = 14.0;
        super::migrate_ui_font_size_default(&mut old);
        assert_eq!(old.ui_font_size, 14.0);
        // 已选 15 / 其它字号：原样保留。
        let mut chosen: AppSettings = serde_json::from_str(r#"{"ui_font_size":16.0}"#).unwrap();
        super::migrate_ui_font_size_default(&mut chosen);
        assert_eq!(chosen.ui_font_size, 16.0);
        // 新设置默认 15 且标记已置位。
        let fresh = AppSettings::default();
        assert_eq!(fresh.ui_font_size, 15.0);
        assert!(fresh.ui_font_size_default_15_migrated);
    }
}
