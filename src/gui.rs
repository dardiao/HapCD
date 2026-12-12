//! 图形界面（V4，Iced 0.14）：主界面照迅雷的样子重做的下载管理器。
//!
//! 两栏布局：左边 230px 宽栏（HapCD + 版本；导航下载/Telegram/扩展；
//! 底部当前速度 + 月亮切明暗、齿轮开设置）+ 内容区（顶部页签：正在下载 /
//! 已完成 / 回收站 / 下载记录；工具条；表格式任务列表：名称 / 大小 / 状态）。
//! 创建任务和设置是窗口内遮罩弹窗（stack + opaque，照官方 examples/modal）。
//! 深色/明亮两套主题（内置 Theme::Light/Dark）。
//!
//! 下载跑在 TaskStore 的后台线程（每个任务一个 tokio runtime），进度通过
//! 共享状态回写；界面每 300ms 用 Subscription 发 Tick 读最新状态重画。
//! 直链、.m3u8/.mpd 流媒体、HF 链接都支持，和命令行走同一套引擎。
//! 第二阶段：Telegram 页接真实 grammers 引擎（登录、群/频道、视频列表、
//! 下载队列全是真的）；扩展页还留“迁移中”占位。

use crate::progress::{fmt_speed, human_size};
use crate::tasks::{eta_text, fmt_eta_secs, task_display_name, GuiTask, TaskStore};
use crate::telegram::{TelegramBridge, TgDialog, TgQueueItem, TgVideo};
use crate::update::{UpdateCheckState, UpdateStatus};
use crate::yt;
use iced::mouse;
use iced::time::{self, milliseconds};
use iced::widget::canvas::{Cache, Geometry, LineCap, Path, Stroke, stroke};
use iced::widget::{
    button, canvas, center, checkbox, column, container, mouse_area, opaque, pick_list,
    progress_bar, row, scrollable, space, stack, text, text_editor, text_input,
};
use iced::{Element, Fill, Length, Point, Rectangle, Renderer, Size, Subscription, Task, Theme};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// 主题色 8 个（照 Gopeed，egui 版 THEME_COLORS 原样搬）：名字 + 亮色版 + 暗色版。
const THEME_COLORS: [(&str, (u8, u8, u8), (u8, u8, u8)); 8] = [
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

pub fn run_gui() -> anyhow::Result<()> {
    iced::application(App::new, App::update, App::view)
        .title("HapCD")
        .window_size(Size::new(1024.0, 768.0))
        .subscription(App::subscription)
        .theme(App::theme)
        .run()
        .map_err(|e| anyhow::anyhow!("GUI 启动失败：{}", e))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Page {
    #[default]
    Tasks,
    Telegram,
    Extensions,
}

impl Page {
    const ALL: &'static [(Self, &'static str)] = &[
        (Self::Tasks, "下载"),
        (Self::Telegram, "Telegram"),
        (Self::Extensions, "扩展"),
    ];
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
    ext_browser: usize, // 扩展页装扩展时选的浏览器：下标对应 EXT_BROWSERS
    update_state: UpdateCheckState, // 在线更新：启动自动查 + 手动查 + 下载编译替换
    show_version_info: bool, // 版本信息弹窗（应用程序/版本/更新通道/更新状态/数据目录）
    gauge: Gauge,            // 边栏 canvas 速度仪表
    last_clipboard: String,  // 上次看到的剪贴板内容（变了才处理）
    last_clip_check: Instant, // 上次查剪贴板的时间（1 秒查一次）
    clipboard_pending: bool, // 正在等一次剪贴板读的结果（没回来前不重复发）
    detail_task: Option<usize>, // 详情弹窗里的任务 id
    batch_mode: bool,        // 批量选择模式（行首出现复选框）
    selected: HashSet<usize>, // 批量选择的任务 id
    cat_filter: Option<String>, // 分类筛选（已完成页“全部”/下载记录页“所有资源”共用）
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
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
}

impl App {
    fn new() -> Self {
        let store = TaskStore::new();
        let auth = store.auth.clone();
        Self {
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
            ext_browser: 0,
            update_state: UpdateCheckState::default(),
            show_version_info: false,
            gauge: Gauge::new(),
            last_clipboard: String::new(),
            last_clip_check: Instant::now(),
            clipboard_pending: false,
            detail_task: None,
            batch_mode: false,
            selected: HashSet::new(),
            cat_filter: None,
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        time::every(milliseconds(300)).map(|_| Message::Tick)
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
        // 主题色（settings.json 里 theme_color，默认 0 绿）只换 primary，
        // 背景/文字沿用内置明/暗那套，保证深浅两套都协调。
        let dark = self.is_dark();
        let base = if dark { Theme::Dark } else { Theme::Light };
        let mut palette = base.palette();
        let (name, light, dark_c) =
            THEME_COLORS[self.store.auth.theme_color.min(THEME_COLORS.len() - 1)];
        let (r, g, b) = if dark { dark_c } else { light };
        palette.primary = iced::Color::from_rgb8(r, g, b);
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
                if let Some(last) = self.store.log.lock().unwrap().last() {
                    self.status_line = last.clone();
                }
                // Telegram 桥的事件也在这里 drain（桥只在点开 Telegram 页时才启动，
                // 没启动时 poll 是空操作；下载跑着时切到别的页也照样更新队列状态）。
                self.tg_poll_events();
                // 在线更新：轮询后台结果；启动 4 秒后自动查一次，之后每 6 小时查一次。
                self.update_state.poll();
                self.update_state
                    .maybe_periodic_check(self.store.auth.auto_check_update);
                // 新版本已就位、替换脚本已启动：让用户看清提示 1.5 秒再退出，
                // 脚本等本进程退出后替换并重开。
                if let Some(at) = self.update_state.ready_at {
                    if at.elapsed() > Duration::from_millis(1500) {
                        std::process::exit(0);
                    }
                }
                // 边栏速度仪表跟着真实总速度走（值变了才清 canvas 缓存）。
                let total_speed: f64 = self
                    .store
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|t| t.status == "下载中")
                    .map(|t| t.speed_bps)
                    .sum();
                let value = (total_speed / 10_000_000.0).clamp(0.0, 1.0) as f32;
                let label = fmt_speed(total_speed);
                if (self.gauge.value - value).abs() > f32::EPSILON || self.gauge.label != label {
                    self.gauge.value = value;
                    self.gauge.label = label;
                    self.gauge.cache.clear();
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
            Message::Nav(page) => {
                self.page = page;
                if page == Page::Telegram {
                    self.tg_ensure_bridge();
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
                // 跟随系统时按当前实际的明暗反着切（切完变成显式的明亮/暗黑）
                let dark_now = self.is_dark();
                self.settings_draft.theme = if dark_now {
                    "light".to_string()
                } else {
                    "dark".to_string()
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
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let base = row![self.sidebar(), self.main()].into();
        // 版本信息是从设置里打开的，必须排在设置前面，不然设置弹窗一直盖着它出不来。
        if self.show_version_info {
            modal(base, self.version_info_dialog(), Message::HideVersionInfo)
        } else if self.show_create {
            modal(base, self.create_dialog(), Message::HideCreate)
        } else if self.show_settings {
            modal(base, self.settings_dialog(), Message::HideSettings)
        } else if let Some(id) = self.detail_task {
            modal(base, self.detail_dialog(id), Message::HideDetail)
        } else {
            base
        }
    }

    /// 左侧 230px 边栏：导航 + 底部速度汇总 + 主题切换 + 设置。
    fn sidebar(&self) -> Element<'_, Message> {
        // 速度已经画进边栏的 canvas 仪表里（Tick 里更新），这里只数下载中/已完成
        let (downloading, done) = {
            let tasks = self.store.tasks.lock().unwrap();
            let downloading = tasks.iter().filter(|t| t.status == "下载中").count();
            let done = tasks
                .iter()
                .filter(|t| !t.deleted && t.status == "完成")
                .count();
            (downloading, done)
        };
        let mut nav = column![
            text("HapCD").size(20),
            text(format!("v{}", env!("CARGO_PKG_VERSION"))).size(12),
        ]
        .spacing(2)
        .padding(12);
        for (page, label) in Page::ALL {
            let active = *page == self.page;
            let btn = button(row![text(*label).width(Fill)].padding([6, 10]).width(Fill))
                .width(Fill)
                .on_press(Message::Nav(*page));
            let btn = if active {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            nav = nav.push(btn);
        }
        let theme_btn = button(text(if self.is_dark() {
            "浅色模式"
        } else {
            "深色模式"
        }))
        .width(Fill)
        .on_press(Message::ToggleTheme);
        let settings_btn = button(text("设置"))
            .width(Fill)
            .on_press(Message::ShowSettings);
        // 速度仪表：canvas 画的表盘（spike 验证过的 Gauge），数值在 Tick 里跟着真实总速度走。
        let gauge = canvas(&self.gauge)
            .width(Fill)
            .height(Length::Fixed(120.0));
        container(
            column![
                nav,
                space::vertical(),
                container(gauge).padding([0, 8]),
                text(format!("下载中 {} 个 · 已完成 {} 个", downloading, done)).size(12),
                theme_btn,
                settings_btn,
            ]
            .spacing(8)
            .height(Fill),
        )
        .width(Length::Fixed(230.0))
        .height(Fill)
        .padding(8)
        .style(container::rounded_box)
        .into()
    }

    fn main(&self) -> Element<'_, Message> {
        match self.page {
            Page::Tasks => self.download_page(),
            Page::Telegram => self.telegram_page(),
            Page::Extensions => self.extensions_page(),
        }
    }

    fn download_page(&self) -> Element<'_, Message> {
        let tasks: Vec<GuiTask> = self.store.tasks.lock().unwrap().clone();
        let mut tabs_row = row![].spacing(8);
        for (tab, label) in MainTab::ALL {
            let n = tasks.iter().filter(|t| tab_matches(*tab, t)).count();
            let btn = button(text(format!("{} ({})", label, n))).on_press(Message::Tab(*tab));
            let btn = if *tab == self.tab {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            };
            tabs_row = tabs_row.push(btn);
        }
        // 过滤 + 排序（默认按创建时间倒序）
        let mut shown: Vec<&GuiTask> = tasks.iter().filter(|t| tab_matches(self.tab, t)).collect();
        // 分类筛选（已完成页“全部”/下载记录页“所有资源”共用，照 egui 版）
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
        let mut toolbar = row![
            button(text("全部暂停")).on_press(Message::PauseAll),
            button(text("全部继续")).on_press(Message::ResumeAll),
            button(text(if self.batch_mode { "完成选择" } else { "批量选择" }))
                .on_press(Message::ToggleBatchMode),
        ]
        .spacing(8);
        if self.tab == MainTab::Trash {
            toolbar = toolbar.push(button(text("清空回收站")).on_press(Message::ClearTrash));
        }
        if self.tab == MainTab::History {
            toolbar = toolbar.push(button(text("刷新")).on_press(Message::ReloadTasks));
        }
        // 分类筛选下拉（只在已完成/下载记录页出现，照 egui 版）
        if matches!(self.tab, MainTab::Done | MainTab::History) {
            toolbar = toolbar.push(self.category_filter());
        }
        let sort_label = if self.sort_desc {
            "创建时间 ↓"
        } else {
            "创建时间 ↑"
        };
        let mut list = column![].spacing(8);
        if shown.is_empty() {
            list = list.push(text(self.tab.empty_text()).size(14));
        } else {
            for t in shown {
                list = list.push(self.task_row(t));
            }
        }
        // 更新提示条：有新版/正在下载更新/更新失败时顶在最上面（设置里也有同一块面板）
        let mut main_col = column![];
        if !matches!(self.update_state.status, UpdateStatus::Idle) {
            main_col = main_col.push(self.update_panel());
        }
        main_col = main_col.push(
            column![
            row![
                    tabs_row,
                    space::horizontal(),
                    text_input("搜索任务…", &self.search)
                        .on_input(Message::Search)
                        .width(Length::Fixed(200.0))
                        .padding(6),
                    button(text("+ 新建任务"))
                        .on_press(Message::ShowCreate)
                        .style(button::primary),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                row![
                    toolbar,
                    space::horizontal(),
                    button(text(sort_label)).on_press(Message::ToggleSort),
                    text(format!("共 {} 个任务", shown_count)).size(12),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                scrollable(list).height(Fill).width(Fill),
                text(&self.status_line).size(12),
            ]
            .spacing(10),
        );
        // 批量操作条：批量模式下才出现
        if self.batch_mode {
            let n_sel = self.selected.len();
            main_col = main_col.push(
                row![
                    button(text("全选")).on_press(Message::BatchSelectAll),
                    button(text(format!("删除所选（{n_sel}）")))
                        .on_press_maybe((n_sel > 0).then_some(Message::BatchDeleteSelected)),
                    button(text("清空选择")).on_press(Message::BatchClearSelection),
                    text(format!("已选 {n_sel} 个")).size(12),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        container(main_col)
        .padding(16)
        .width(Fill)
        .height(Fill)
        .into()
    }

    /// 一行任务：名字 + 状态/速度/剩余时间、进度条、已下/总量、操作按钮。
    fn task_row(&self, t: &GuiTask) -> Element<'_, Message> {
        let name = task_display_name(t);
        let pct = if t.total > 0 {
            (t.downloaded as f32 / t.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sizes = if t.total > 0 {
            format!("{} / {}", human_size(t.downloaded), human_size(t.total))
        } else if t.downloaded > 0 {
            human_size(t.downloaded)
        } else {
            "未知大小".to_string()
        };
        let mut actions = row![].spacing(6);
        match self.tab {
            MainTab::Downloading => match t.status.as_str() {
                "下载中" | "排队" => {
                    actions =
                        actions.push(button(text("暂停")).on_press(Message::PauseTask(t.id)));
                }
                "已暂停" => {
                    actions =
                        actions.push(button(text("继续")).on_press(Message::ResumeTask(t.id)));
                    actions =
                        actions.push(button(text("取消")).on_press(Message::CancelTask(t.id)));
                }
                "失败" | "已取消" => {
                    actions =
                        actions.push(button(text("重试")).on_press(Message::RetryTask(t.id)));
                }
                _ => {}
            },
            MainTab::Done => {
                actions = actions
                    .push(button(text("定位文件")).on_press(Message::RevealFile(t.out.clone())));
            }
            MainTab::Trash => {
                actions =
                    actions.push(button(text("恢复")).on_press(Message::RestoreTask(t.id)));
                actions =
                    actions.push(button(text("彻底删除")).on_press(Message::PurgeTask(t.id)));
            }
            MainTab::History => {
                if t.deleted {
                    actions =
                        actions.push(button(text("恢复")).on_press(Message::RestoreTask(t.id)));
                    actions = actions
                        .push(button(text("彻底删除")).on_press(Message::PurgeTask(t.id)));
                } else if t.status == "完成" {
                    actions = actions.push(
                        button(text("定位文件")).on_press(Message::RevealFile(t.out.clone())),
                    );
                }
            }
        }
        // 删除按钮（回收站页除外，那里已经有彻底删除；已删任务也不需要）
        if self.tab != MainTab::Trash && !t.deleted {
            actions = actions.push(button(text("删除")).on_press(Message::DeleteTask(t.id)));
        }
        // 详情按钮（点开任务详情弹窗）
        actions = actions.push(button(text("详情")).on_press(Message::ShowDetail(t.id)));
        // 状态和 ETA 二选一：完成/已暂停/已取消/失败时 eta_text 已包含状态，
        // 再并排显示会读成“完成 完成 12:43”。
        let mut row1 = row![text(truncate_name(&name)).width(Fill)]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center);
        // 批量选择模式：行首复选框（照 egui 版 batch_mode）
        if self.batch_mode {
            let checked = self.selected.contains(&t.id);
            let id = t.id;
            row1 = row![checkbox(checked).label("").on_toggle(move |_| Message::BatchToggle(id))]
                .push(row1)
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center);
        }
        if !matches!(t.status.as_str(), "完成" | "已暂停" | "已取消" | "失败") {
            row1 = row1.push(text(t.status.clone()).size(12));
        }
        row1 = row1
            .push(text(t.speed.clone()).size(12))
            .push(text(eta_text(t)).size(12));
        container(
            column![
                row1,
                row![
                    progress_bar(0.0..=1.0, pct)
                        .girth(Length::Fixed(8.0))
                        .length(Fill),
                    text(format!("{:.0}%", pct * 100.0)).size(12),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                row![text(sizes).size(12), space::horizontal(), actions,]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing(6),
        )
        .padding(10)
        .style(container::rounded_box)
        .into()
    }

    // ================= Telegram（第二阶段）：登录 / 群+视频 / 下载队列 =================
    // 桥只在第一次点开 Telegram 页时启动（懒启动），事件在 Tick 里 drain。
    // 引擎是 telegram.rs 的 TelegramBridge（grammers 纯 Rust），界面只发 JSON 命令、
    // 收 TgEvent 更新状态；并行下载 4 路、dl_ranges 断点续传、Python 队列导入都在引擎里。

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
        let auth_txt = match self.tg.authorized {
            Some(true) => "已登录",
            Some(false) => "未登录",
            None => "…",
        };
        let mut header = row![
            text("Telegram").size(20),
            text(auth_txt).size(14),
            space::horizontal(),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        if self.tg.authorized == Some(true) {
            header = header.push(button(text("刷新群列表")).on_press(Message::TgRefreshDialogs));
            header = header.push(button(text("退出登录")).on_press(Message::TgLogout));
        }
        let mut col = column![header].spacing(10);
        if !self.tg.status_line.is_empty() {
            col = col.push(text(&self.tg.status_line).size(12));
        }
        if self.tg.authorized != Some(true) {
            col = col.push(self.tg_login_form());
        } else {
            col = col.push(self.tg_save_dir_row());
            col = col.push(self.tg_group_row());
            col = col.push(self.tg_video_card());
            col = col.push(self.tg_queue_toolbar());
            col = col.push(self.tg_queue_list());
        }
        container(col)
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into()
    }

    /// 未登录：登录表单（api_id / api_hash 只填一次，存在 ~/.hapcd/tg_config.json）。
    fn tg_login_form(&self) -> Element<'_, Message> {
        let busy = self.tg.login_busy;
        let mut form = column![
            text("登录 Telegram").size(16),
            text("api_id / api_hash 去 https://my.telegram.org 申请：登录 → API development tools → Create application。只填一次，下次打开不用再填。")
                .size(12),
        ]
        .spacing(8);
        // 登录行：标签（80px）+ 输入框（占满）。不用闭包包一层——
        // text(label) 和 input 的生命周期不一样，闭包推不出来。
        form = form.push(
            row![
                text("api_id：").size(14).width(Length::Fixed(80.0)),
                text_input("", &self.tg.api_id)
                    .on_input(Message::TgApiId)
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        form = form.push(
            row![
                text("api_hash：").size(14).width(Length::Fixed(80.0)),
                text_input("", &self.tg.api_hash)
                    .on_input(Message::TgApiHash)
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        form = form.push(
            row![
                text("手机号：").size(14).width(Length::Fixed(80.0)),
                text_input("", &self.tg.phone)
                    .on_input(Message::TgPhone)
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        form = form.push(
            row![
                text("验证码：").size(14).width(Length::Fixed(80.0)),
                text_input("", &self.tg.code)
                    .on_input(Message::TgCode)
                    .padding(6)
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        if self.tg.need_password {
            form = form.push(
                row![
                    text("两步密码：").size(14).width(Length::Fixed(80.0)),
                    text_input("", &self.tg.password)
                        .on_input(Message::TgPassword)
                        .secure(true)
                        .padding(6)
                        .width(Fill),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
            );
        }
        form = form.push(
            row![
                button(text("发送验证码"))
                    .on_press_maybe((!busy).then_some(Message::TgSendCode)),
                button(text("登录"))
                    .on_press_maybe(
                        (!busy && !self.tg.code.trim().is_empty()).then_some(Message::TgSignIn)
                    )
                    .style(button::primary),
                checkbox(self.tg.remember_session)
                    .label("保存登录（下次打开直接已登录）")
                    .on_toggle(Message::TgRemember),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center),
        );
        if busy {
            form = form.push(text("正在联系 Telegram…").size(12));
        }
        container(form)
            .padding(12)
            .style(container::rounded_box)
            .width(Fill)
            .into()
    }

    /// 已登录：保存位置行。
    fn tg_save_dir_row(&self) -> Element<'_, Message> {
        let dir_txt = if self.tg.save_dir.is_empty() {
            "桌面".to_string()
        } else {
            self.tg.save_dir.clone()
        };
        row![
            text(format!("保存位置：{dir_txt}")).size(14),
            button(text("浏览…")).on_press(Message::TgPickSaveDir),
            button(text("打开文件夹")).on_press(Message::TgOpenSaveDir),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    }

    /// 已登录：群 / 频道下拉框（放视频框上面、框外面；30 个群用 pick_list 下拉，不横排）。
    fn tg_group_row(&self) -> Element<'_, Message> {
        let options: Vec<TgGroupOpt> = self
            .tg
            .dialogs
            .iter()
            .map(|d| TgGroupOpt {
                id: d.id,
                name: d.name.clone(),
            })
            .collect();
        let selected: Option<TgGroupOpt> = options
            .iter()
            .find(|o| Some(o.id) == self.tg.selected_group)
            .cloned();
        let mut r = row![
            text("群 / 频道：").size(14),
            pick_list(options, selected, Message::TgGroupSelected)
                .placeholder("请选择群 / 频道")
                .width(Length::Fixed(360.0)),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        if self.tg.dialogs.is_empty() {
            r = r.push(text("还没有群列表，点右上角“刷新群列表”。").size(12));
        }
        r.into()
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

    /// 视频框（整宽，只显示要下载的视频）：标题+搜索、表头、滚动列表、批量按钮。
    fn tg_video_card(&self) -> Element<'_, Message> {
        let title = if self.tg.selected_group_name.is_empty() {
            "视频".to_string()
        } else {
            format!("视频 — {}", self.tg.selected_group_name)
        };
        let header = row![
            text("标题 / 说明").size(12).width(Fill),
            self.tg_sort_button("日期", TgVideoSort::Date, Self::TG_DATE_W),
            self.tg_sort_button("大小", TgVideoSort::Size, Self::TG_SIZE_W),
            self.tg_sort_button("消息 id", TgVideoSort::Id, Self::TG_ID_W),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center);
        let mut list = column![].spacing(4);
        if self.tg.videos_loading {
            list = list.push(text("正在拉视频列表…（最近 500 条）").size(12));
        } else if self.tg.selected_group.is_none() {
            list = list.push(
                text("上面选一个群，这里列出它最近 500 条里的视频（大于 5MB 的）。").size(12),
            );
        } else if self.tg.videos.is_empty() {
            list = list.push(text("这个群最近 500 条里没有大于 5MB 的视频。").size(12));
        } else {
            for v in self.tg_visible_videos() {
                list = list.push(self.tg_video_row(&v));
            }
        }
        let n_sel = self.tg.video_selected.len();
        let has_sel = n_sel > 0;
        let buttons = row![
            button(text(format!("下载选中（{n_sel}）")))
                .on_press_maybe(has_sel.then_some(Message::TgDownloadSelected)),
            button(text("加入队列"))
                .on_press_maybe(has_sel.then_some(Message::TgQueueAddSelected)),
            button(text("全选")).on_press(Message::TgSelectAll),
            button(text("清空选择")).on_press(Message::TgClearSelection),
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
                header,
                scrollable(list).height(Fill).width(Fill),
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

    /// 视频列表里的一行：复选框 + 标题（左）+ 日期/大小/消息 id（右，跟表头对齐）。
    fn tg_video_row(&self, v: &TgVideo) -> Element<'_, Message> {
        let checked = self.tg.video_selected.contains(&v.msg_id);
        let title = if v.text.is_empty() {
            format!("视频 {}", v.msg_id)
        } else {
            v.text.clone()
        };
        // 日期/size 都先 clone 成 owned——text(&v.date) 会借 v，返回的 Element
        // 生命周期跟 &self 对不上。
        let date = v.date.clone();
        let size = human_size(v.size);
        let msg_id = v.msg_id;
        row![
            checkbox(checked)
                .label("")
                .on_toggle(move |_| Message::TgVideoToggle(msg_id)),
            text(title).width(Fill),
            text(date).size(12).width(Length::Fixed(Self::TG_DATE_W)),
            text(size).size(12).width(Length::Fixed(Self::TG_SIZE_W)),
            text(format!("#{msg_id}"))
                .size(12)
                .width(Length::Fixed(Self::TG_ID_W)),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center)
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
            button(text("开始下载"))
                .on_press_maybe(any_waiting.then_some(Message::TgQueueStart)),
            button(text("全部暂停"))
                .on_press_maybe(any_active.then_some(Message::TgQueuePauseAll)),
            button(text("全部继续"))
                .on_press_maybe(any_paused.then_some(Message::TgQueueResumeAll)),
            button(text("重试失败"))
                .on_press_maybe(any_paused.then_some(Message::TgQueueRetryFailed)),
            button(text("清空已完成"))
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

    /// 扩展页（照 egui 版 extensions_page）：嗅探服务卡片 + 安装浏览器扩展卡片。
    fn extensions_page(&self) -> Element<'_, Message> {
        let serve_ok = *self.store.serve_ok.lock().unwrap();
        let serve_local = *self.store.serve_local.lock().unwrap();
        let mut serve_row = row![].spacing(12).align_y(iced::alignment::Vertical::Center);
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
                text("扩展").size(20),
                container(
                    column![
                        text("浏览器扩展嗅探").size(14),
                        text("扩展抓到正在播放的视频后，会自动出现在任务列表里。").size(12),
                        serve_row,
                    ]
                    .spacing(8),
                )
                .padding(12)
                .style(container::rounded_box),
                container(
                    column![
                        text("安装浏览器扩展").size(14),
                        row![
                            text("浏览器：").size(14),
                            pick_list(browsers, Some(selected_browser), ext_browser_opt)
                                .width(Length::Fixed(140.0)),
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
                .padding(12)
                .style(container::rounded_box),
                text(&self.status_line).size(12),
            ]
            .spacing(12),
        )
        .padding(16)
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
                        button(text("立即更新"))
                            .on_press(Message::UpdateStartDownload(version.clone()))
                            .style(button::primary),
                        button(text("稍后再说")).on_press(Message::UpdateDismiss),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                ]
                .spacing(6);
                if !notes.is_empty() {
                    if self.update_state.show_notes {
                        col = col.push(text(notes).size(12));
                        col = col.push(
                            button(text("收起更新内容")).on_press(Message::UpdateToggleNotes),
                        );
                    } else {
                        col = col.push(
                            button(text("看更新了什么")).on_press(Message::UpdateToggleNotes),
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
                        button(text("取消")).on_press(Message::UpdateCancel),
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
                        button(text("取消")).on_press(Message::UpdateCancel),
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
                        button(text("重试")).on_press(Message::UpdateRetry),
                        button(text("关闭")).on_press(Message::UpdateClose),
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
                    button(text("关闭")).on_press(Message::UpdateClose),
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
                        button(text("打开")).on_press(Message::OpenDataDir),
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center)
                    .into(),
                ),
                label_row(
                    "GitHub",
                    button(text("github.com/dardiao/HapCD"))
                        .on_press(Message::OpenGithub)
                        .into(),
                ),
                row![
                    space::horizontal(),
                    button(text("关闭"))
                        .on_press(Message::HideVersionInfo)
                        .style(button::primary),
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
                        button(text("关闭"))
                            .on_press(Message::HideDetail)
                            .style(button::primary),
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
                actions = actions.push(button(text("暂停")).on_press(Message::PauseTask(id)));
                actions = actions.push(button(text("取消")).on_press(Message::CancelTask(id)));
            }
            "已暂停" => {
                actions = actions.push(button(text("继续")).on_press(Message::ResumeTask(id)));
                actions = actions.push(button(text("取消")).on_press(Message::CancelTask(id)));
            }
            "失败" | "已取消" => {
                actions = actions.push(button(text("重试")).on_press(Message::RetryTask(id)));
            }
            "完成" => {
                actions = actions
                    .push(button(text("定位文件")).on_press(Message::RevealFile(t.out.clone())));
            }
            _ => {}
        }
        if !t.deleted {
            actions = actions.push(button(text("删除")).on_press(Message::DeleteTask(id)));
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
                    button(text("关闭"))
                        .on_press(Message::HideDetail)
                        .style(button::primary),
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
            tabs_row = tabs_row.push(btn);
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
                    button(text("关闭"))
                        .on_press(Message::HideSettings)
                        .style(button::primary),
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
            if active {
                btn.style(button::primary)
            } else {
                btn.style(button::text)
            }
        };
        column![
            column![
                text("默认下载目录").size(12),
                row![
                    text_input("默认下载目录", &self.settings_draft.out_dir)
                        .on_input(Message::SetOutDir)
                        .padding(6)
                        .width(Fill),
                    button(text("浏览…"))
                        .on_press(Message::PickFolder(PickTarget::SettingsOutDir)),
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
            let _ = name;
            dots = dots.push(btn);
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
                button(text("检查更新")).on_press(Message::CheckUpdate),
                button(text("版本信息")).on_press(Message::ShowVersionInfo),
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

// ---------------------------------------------------------------- Gauge
// 边栏速度仪表（照 spike 验证过的实现）：表盘圆 + 240° 刻度弧（折线近似）+ 指针 + 数字。
// 角度按屏幕坐标（y 向下）顺时针算：0° 朝东，150° 是左下，30° 是右下。
// 满格按 10 MB/s 算（照 egui 版 draw_speed_gauge）；值在 Tick 里跟着真实总速度走，
// 值变了才 clear() 缓存，不然画面不更新（spike 里踩过的坑）。

struct Gauge {
    value: f32, // 0.0..=1.0（速度 / 10MB/s）
    label: String,
    cache: Cache,
}

impl Gauge {
    fn new() -> Self {
        Self {
            value: 0.0,
            label: "0 B/s".to_string(),
            cache: Cache::default(),
        }
    }
}

impl<Message> canvas::Program<Message> for Gauge {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let palette = theme.extended_palette();
        let value = self.value.clamp(0.0, 1.0);
        let label = self.label.clone();
        let geometry = self.cache.draw(renderer, bounds.size(), |frame| {
            let center = frame.center();
            let radius = frame.width().min(frame.height()) / 2.0 - 8.0;

            // 表盘底
            let dial = Path::circle(center, radius);
            frame.fill(&dial, palette.background.strong.color);

            // 刻度弧：从 150° 到 30° 顺时针扫过顶部（共 240°）
            let start = 150.0f32;
            let sweep = 240.0f32;
            let arc = |from: f32, to: f32| {
                let steps = 48;
                let mut pts = Vec::with_capacity(steps + 1);
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let a = (from + (to - from) * t).to_radians();
                    pts.push(Point::new(
                        center.x + radius * 0.92 * a.cos(),
                        center.y + radius * 0.92 * a.sin(),
                    ));
                }
                Path::new(|builder| {
                    builder.move_to(pts[0]);
                    for p in &pts[1..] {
                        builder.line_to(*p);
                    }
                })
            };
            let track = arc(start, start + sweep);
            frame.stroke(
                &track,
                Stroke {
                    width: 5.0,
                    style: stroke::Style::Solid(palette.secondary.strong.color),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
            );
            // 已走过的弧
            if value > 0.02 {
                let done = arc(start, start + sweep * value);
                frame.stroke(
                    &done,
                    Stroke {
                        width: 5.0,
                        style: stroke::Style::Solid(palette.primary.strong.color),
                        line_cap: LineCap::Round,
                        ..Stroke::default()
                    },
                );
            }

            // 指针：角度 = 起点 + sweep * value
            let angle = (start + sweep * value).to_radians();
            let tip = Point::new(
                center.x + radius * 0.68 * angle.cos(),
                center.y + radius * 0.68 * angle.sin(),
            );
            let needle = Path::line(center, tip);
            frame.stroke(
                &needle,
                Stroke {
                    width: 2.5,
                    style: stroke::Style::Solid(palette.primary.strong.color),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                },
            );
            let hub = Path::circle(center, 4.0);
            frame.fill(&hub, palette.primary.strong.color);

            // 数字
            frame.fill_text(canvas::Text {
                content: label,
                size: (radius / 3.2).into(),
                position: Point::new(center.x, center.y + radius * 0.45),
                color: palette.background.base.text,
                align_x: iced::widget::text::Alignment::Center,
                align_y: iced::alignment::Vertical::Center,
                ..canvas::Text::default()
            });
        });
        vec![geometry]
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
}
