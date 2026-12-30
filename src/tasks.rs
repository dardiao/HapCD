//! 任务仓储（TaskStore）：下载任务的全部引擎侧逻辑，跟界面框架无关。
//!
//! 从 egui 版 gui.rs 里原样抽出来的：GuiTask 数据结构、gui_tasks.json 持久化、
//! 新建/暂停/继续/取消/删除/恢复/彻底删除、排队泵、自动重试、后台下载线程
//! （直链 engine / 流媒体 stream / 视频页 yt-dlp 三条路）、嗅探轮询线程、
//! 限速桶、嗅探服务启停。Iced 界面（gui.rs）只读这里的状态、调这里的方法，
//! 不直接碰引擎。egui 那版的界面状态（selected / detail_task / 弹窗位置）
//! 没搬过来，那些归界面层管。

use crate::engine;
use crate::hf;
use crate::limiter::{make_limiter, parse_limit, RateLimiter};
use crate::progress::fmt_speed;
use crate::queue::filename_from_url;
use crate::stream;
use crate::yt;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};


#[derive(Debug, Clone)]
pub struct GuiTask {
    pub id: usize,
    pub url: String,
    pub out: String,
    pub status: String, // 排队 / 下载中 / 完成 / 失败 / 已暂停 / 已取消
    pub downloaded: u64,
    pub total: u64,
    pub speed: String, // 显示用（"5.60 MB/s"）
    pub speed_bps: f64, // 原始速度，算剩余时间用
    pub avg_bps: f64,   // 平均速度，下完显示用
    pub started_at: Option<Instant>, // 这次开始下的时间（算平均速度）
    pub finished_at: Option<u64>, // 下完的本地时间戳（秒），显示“完成 14:32”
    pub deleted: bool, // 在回收站里（删任务先打标记，不直接删记录）
    pub deleted_at: Option<u64>, // 进回收站的时间戳（秒），回收站“时间”那列用
    pub created_at: u64, // 创建任务的时间戳（秒），下载记录“创建时间”那列和按时间排序用；0 = 老数据没有
    pub error: String,
    pub sniffed: bool, // 嗅探来的（serve 在下，GUI 只显示，不能暂停/取消）
    pub yt_page: bool, // 视频页面（走 yt-dlp 解析），重试时要原样传回去
    pub threads: usize,
    pub limit: String,
    pub paused: bool,    // 用户点了暂停（ worker 看到就停，状态变“已暂停”）
    pub cancelled: bool, // 用户点了取消（ worker 看到就停，状态变“已取消”，部分文件删掉）
    pub cancel: Arc<std::sync::atomic::AtomicBool>, // 传给引擎/流媒体/yt-dlp 的取消标志
    pub name_derived: bool, // 文件名是程序拼的（重试时要不要再问服务器要真名）
    pub yt_out: Option<PathBuf>, // 视频页面的保存目标（文件夹或文件）
    pub skip_probe: bool, // 直接下载：跳过 Content-Disposition 真名探测
    pub checksum: String, // 期望的 SHA-256（空 = 不校验）
    pub title: Option<String>, // 页面/视频真标题（嗅探/候选带来，清洗后）；显示名优先用它
    pub auto_retries: usize, // 已自动重试次数
    pub no_auto_retry: bool, // 1.0.13：鉴权/机器人拦截终局失败，零自动重试（无限重试也不例外）
    pub failed_at: Option<Instant>, // 这次失败的时间（自动重试要隔 10 秒再试）
}

impl GuiTask {
    pub(crate) fn new(id: usize, url: String, out: String, yt_page: bool, threads: usize, limit: String) -> Self {
        Self {
            id,
            url,
            out,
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
            created_at: now_unix(),
            error: String::new(),
            sniffed: false,
            yt_page,
            threads,
            limit,
            paused: false,
            cancelled: false,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            name_derived: true,
            yt_out: None,
            skip_probe: false,
            checksum: String::new(),
            title: None,
            auto_retries: 0,
            no_auto_retry: false,
            failed_at: None,
        }
    }
}

/// 还会不会自动重试（决定失败通知是否该弹：中间失败不弹，最终才弹）。
pub(crate) fn will_auto_retry(auto_retries: usize, max_retries: usize, infinite: bool, terminal: bool) -> bool {
    !terminal && (infinite || auto_retries < max_retries)
}

/// 恢复任务的 auto_retries：已失败且非无限重试 → 视为耗尽（防每次启动
/// 自动重下+重复通知）；其余保留存盘值。手动重试清零不受影响。
pub(crate) fn restored_auto_retries(status: &str, saved: usize, max_retries: usize, infinite: bool) -> usize {
    if status == "失败" && !infinite {
        saved.max(max_retries)
    } else {
        saved
    }
}

/// GUI 任务持久化（~/.hapcd/gui_tasks.json）：只存重建任务要的字段，
/// 速度/计时这些运行时状态不存；下着的下次打开变“排队”。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GuiTaskSave {
    id: usize,
    url: String,
    out: String,
    status: String,
    downloaded: u64,
    total: u64,
    threads: usize,
    limit: String,
    yt_page: bool,
    finished_at: Option<u64>,
    error: String,
    checksum: String,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    deleted_at: Option<u64>,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    auto_retries: usize,
    #[serde(default)]
    title: Option<String>,
}

pub(crate) fn gui_tasks_path() -> PathBuf {
    yt::home_dir().join(".hapcd").join("gui_tasks.json")
}

#[derive(Debug, Deserialize, Clone)]
struct ServeTaskJson {
    id: u64,
    url: String,
    #[allow(dead_code)]
    title: Option<String>,
    output: String,
    status: String,
    downloaded: u64,
    total: u64,
    #[serde(default)]
    error: String,
    #[serde(default)]
    yt_page: bool,
}

// 1.0.14：嗅探候选不在 GUI 展示（设置页列表已去除），GUI 不再轮询
// /candidates；候选只经扩展 popup/页面按钮明确点击才建任务。

/// 假完成判定：状态「完成」但已下/总量都是 0（0.16.2 油管自动任务
/// 瞬间「完成 0% 0 B」），或输出文件存在但 0 字节。真下完的
/// （downloaded>0）哪怕文件后来被用户挪走也不翻案。
pub(crate) fn is_fake_complete(status: &str, downloaded: u64, total: u64, out: &str) -> bool {
    if status != "完成" {
        return false;
    }
    if downloaded == 0 && total == 0 {
        return true;
    }
    matches!(std::fs::metadata(out), Ok(m) if m.is_file() && m.len() == 0)
}



/// 界面无关的任务仓储：任务列表（后台线程和界面共用）、日志、设置、限速桶。
/// 可执行文件是否在 macOS .app 包里（…/X.app/Contents/MacOS/…），
/// 是则返回包所在目录。0.10.1 在线更新模块删除后从 update.rs 迁来，
/// 只剩「.app 启动时默认下载目录」一处用。
fn app_bundle_root(exe: &std::path::Path) -> Option<PathBuf> {
    let comps: Vec<std::path::Component> = exe.components().collect();
    for (i, c) in comps.iter().enumerate() {
        let name = c.as_os_str().to_string_lossy();
        if name.ends_with(".app")
            && comps.get(i + 1).map(|x| x.as_os_str()) == Some(std::ffi::OsStr::new("Contents"))
            && comps.get(i + 2).map(|x| x.as_os_str()) == Some(std::ffi::OsStr::new("MacOS"))
        {
            let mut root = PathBuf::new();
            for c in &comps[..i] {
                root.push(c.as_os_str());
            }
            return Some(root);
        }
    }
    None
}

pub struct TaskStore {
    pub tasks: Arc<Mutex<Vec<GuiTask>>>,
    pub log: Arc<Mutex<Vec<String>>>,
    pub next_id: usize,
    pub auth: yt::AppSettings,
    pub shared_limiter: Option<Arc<RateLimiter>>,
    pub shared_limiter_key: String,
    pub dismissed_sniff: Arc<Mutex<std::collections::HashSet<usize>>>,
    pub serve_ok: Arc<Mutex<bool>>,
    pub serve_local: Arc<Mutex<bool>>,
    pub serve_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    pub tasks_fingerprint: Vec<(usize, String, u64, u64, bool)>,
    pub last_tasks_save: Instant,
    pub settings_dirty: bool,
}

/// 是否轮询真实嗅探服务（127.0.0.1:8472）。测试构建恒关：
/// 真机上 HapCD 正跑着时 serve 里的任务会漏进测试 App（0.16.5）。
fn sniff_poll_enabled() -> bool {
    !cfg!(test) && std::env::var_os("HAPCD_NO_SNIFF_POLL").is_none()
}

impl TaskStore {
    /// 启动：读设置、恢复上次的任务、起嗅探轮询线程、嗅探自启。
    pub fn new() -> Self {
        let tasks: Arc<Mutex<Vec<GuiTask>>> = Arc::new(Mutex::new(Vec::new()));
        let serve_ok = Arc::new(Mutex::new(false));
        let dismissed_sniff: Arc<Mutex<std::collections::HashSet<usize>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));

        // 0.16.5：测试构建绝不轮询真实 8472——用户 Mac 上 HapCD
        // 正跑着时，serve 里的嗅探任务会被合并进测试的 App，
        // paste 测试凭空多 2 条任务（VM 没 serve 所以一直绿）。
        // HAPCD_NO_SNIFF_POLL=1 给生产留同样的逃生口。
        let sniff_poll_enabled = sniff_poll_enabled();
        // 后台轮询嗅探服务：把扩展抓到的任务合并进列表
        if sniff_poll_enabled {
        let tasks_poll = tasks.clone();
        let ok_poll = serve_ok.clone();
        let dismissed_poll = dismissed_sniff.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let rt = match rt {
                Ok(r) => r,
                Err(_) => return,
            };
            let client = reqwest::Client::new();
            // serve 重启后任务 id 从 1 重排：boot 变了就清已删除忽略集，
            // 免得新任务撞上旧 id 被当已删除挡掉（1.0.5 点了没任务）。
            let mut last_boot: Option<u64> = None;
            // 嗅探任务的速度是两次轮询的已下字节数之差算出来的（serve 只给总量）
            let mut last: std::collections::HashMap<usize, (Instant, u64)> = std::collections::HashMap::new();
            loop {
                if let Ok(root) = rt.block_on(async {
                    client
                        .get("http://127.0.0.1:8472/")
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await?
                        .json::<serde_json::Value>()
                        .await
                }) {
                    if let Some(boot) = root.get("boot").and_then(|b| b.as_u64()) {
                        if last_boot.is_some_and(|b| b != boot) {
                            dismissed_poll.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        }
                        last_boot = Some(boot);
                    }
                }
                let res: Result<Vec<ServeTaskJson>, _> = rt.block_on(async {
                    let resp = client
                        .get("http://127.0.0.1:8472/tasks")
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await?;
                    resp.json::<Vec<ServeTaskJson>>().await
                });
                match res {
                    Ok(list) => {
                        *ok_poll.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        let mut tasks = tasks_poll.lock().unwrap_or_else(|e| e.into_inner());
                        for s in list {
                            // 0.16.7 跨路去重：同一视频已通过候选点击建了
                            // GUI 任务时，serve 那条不再合并出第二行
                            // （反之 create_gui_task 也按 canonical 挡）。
                            let skey = crate::serve::canonical_key(&s.url);
                            if tasks.iter().any(|t| !t.sniffed && !t.deleted && crate::serve::canonical_key(&t.url) == skey) {
                                continue;
                            }
                            if let Some(t) = tasks.iter_mut().find(|t| t.sniffed && t.id == s.id as usize) {
                                let was_done = t.status == "完成";
                                // 速度：两次轮询之间多下了多少字节
                                if s.status == "下载中" {
                                    let now = Instant::now();
                                    if let Some((t0, b0)) = last.get(&t.id) {
                                        let dt = now.duration_since(*t0).as_secs_f64();
                                        let db = s.downloaded.saturating_sub(*b0) as f64;
                                        if dt > 0.0 {
                                            t.speed_bps = db / dt;
                                            t.speed = fmt_speed(t.speed_bps);
                                        }
                                    }
                                    last.insert(t.id, (now, s.downloaded));
                                } else {
                                    t.speed_bps = 0.0;
                                    t.speed = String::new();
                                }
                                // 老 serve 的假完成（完成但 0B）不认，标失败可重试
                                let fake = is_fake_complete(&s.status, s.downloaded, s.total, &s.output);
                                if !was_done && s.status == "完成" && !fake {
                                    t.finished_at = Some(now_unix());
                                }
                                t.status = if fake { "失败".to_string() } else { s.status.clone() };
                                if fake {
                                    t.error = "下载未产生文件（0 B），可重试。".to_string();
                                    t.finished_at = None;
                                } else if !s.error.is_empty() {
                                    t.error = s.error.clone();
                                }
                                // 进度只增不减：失败保留最后进度，不被
                                // 后续轮询的 0 刷掉（完成时回写真实大小除外）
                                if s.status == "完成" && !fake {
                                    t.downloaded = s.downloaded;
                                    t.total = s.total;
                                } else {
                                    t.downloaded = t.downloaded.max(s.downloaded);
                                    if s.total > 0 {
                                        t.total = s.total;
                                    }
                                }
                                if let Some(title) = crate::serve::clean_page_title(s.title.as_deref()) {
                                    t.title = Some(title);
                                }
                                t.out = s.output.clone();
                                t.yt_page = s.yt_page || crate::serve::is_video_page(&s.url);
                                // 0.16.3：删掉的嗅探任务不复活（原来轮询把
                                // deleted 清掉，点了删除两秒后又冒出来）
                            } else if !dismissed_poll.lock().unwrap_or_else(|e| e.into_inner()).contains(&(s.id as usize)) {
                                let fake = is_fake_complete(&s.status, s.downloaded, s.total, &s.output);
                                let yt = s.yt_page || crate::serve::is_video_page(&s.url);
                                let mut t = GuiTask::new(
                                    s.id as usize,
                                    s.url,
                                    s.output,
                                    yt,
                                    8,
                                    String::new(),
                                );
                                t.sniffed = true;
                                t.title = crate::serve::clean_page_title(s.title.as_deref());
                                t.status = if fake { "失败".to_string() } else { s.status.clone() };
                                if fake {
                                    t.error = "下载未产生文件（0 B），可重试。".to_string();
                                } else {
                                    t.error = s.error.clone();
                                }
                                t.downloaded = s.downloaded;
                                t.total = s.total;
                                t.finished_at = if s.status == "完成" && !fake { Some(now_unix()) } else { None };
                                tasks.push(t);
                            }
                        }
                    }
                    Err(_) => {
                        *ok_poll.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        }

        let mut auth = yt::load_settings();
        crate::engine::set_proxy_url(auth.proxy_url());
        // 从 .app 包里启动时，工作目录是 /（写不进去），保存到又没填过的话默认放 ~/Downloads，
        // 不然第一次下载会因为写 / 失败；命令行/源码启动保持原来的行为（空 = 当前目录）
        if auth.out_dir.trim().is_empty()
            && std::env::current_exe()
                .map(|e| app_bundle_root(&e).is_some())
                .unwrap_or(false)
        {
            if let Ok(home) = std::env::var("HOME") {
                auth.out_dir = format!("{home}/Downloads");
            }
        }
        // 恢复上次的 GUI 任务（下着的变“排队”，等下按 auto_resume 决定要不要接着下）
        let mut next_id = 1usize;
        if let Ok(data) = std::fs::read(gui_tasks_path()) {
            if let Ok(saved) = serde_json::from_slice::<Vec<GuiTaskSave>>(&data) {
                let mut tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
                for s in saved {
                    next_id = next_id.max(s.id + 1);
                    // 下着的下次打开变“排队”（自动开始开着才接着下；关着就变“已暂停”，手动再续）；
                    // 在回收站里的不接着下（下着的也变“已暂停”，免得泵又把它拉起来）
                    let status = if s.deleted {
                        match s.status.as_str() {
                            "下载中" | "排队" => "已暂停".to_string(),
                            other => other.to_string(),
                        }
                    } else {
                        match s.status.as_str() {
                            "下载中" | "排队" if auth.auto_resume => "排队".to_string(),
                            "下载中" | "排队" => "已暂停".to_string(),
                            other => other.to_string(),
                        }
                    };
                    let mut t = GuiTask::new(s.id, s.url, s.out, s.yt_page, s.threads, s.limit);
                    // 0.16.3：存量假完成（完成 0B）恢复时标失败可重试，不再装完成
                    let status = if is_fake_complete(&status, s.downloaded, s.total, &t.out) {
                        t.error = "下载未产生文件（0 B），可重试。".to_string();
                        t.finished_at = None;
                        "失败".to_string()
                    } else {
                        status
                    };
                    t.status = status;
                    t.downloaded = s.downloaded;
                    t.total = s.total;
                    if t.status != "失败" || s.status == "失败" {
                        t.finished_at = s.finished_at;
                        t.error = s.error;
                    }
                    t.title = crate::serve::clean_page_title(s.title.as_deref());
                    t.deleted = s.deleted;
                    t.deleted_at = s.deleted_at;
                    t.created_at = s.created_at;
                    t.checksum = s.checksum;
                    // 0.16.1：恢复的「失败」任务视为自动重试已耗尽，不再每次
                    // 启动自动重下+弹失败通知（paste-a.zip 误报根因：failed_at
                    // 不落盘为 None、auto_retries 重置 0，泵立刻重试）。
                    // 无限重试开着的照旧；手动重试会清零。
                    t.auto_retries = restored_auto_retries(&t.status, s.auto_retries, auth.max_retries, auth.infinite_retry);
                    // 1.0.13：恢复的鉴权失败任务终局化，重启不再整链重跑
                    t.no_auto_retry = t.status == "失败" && yt::yt_auth_blocked(&t.error);
                    if t.status == "失败" {
                        t.failed_at = Some(Instant::now());
                    }
                    tasks.push(t);
                }
            }
        }
        // 左 rail 的 logo：解 assets/icon-256.png 当纹理

        let mut store = Self {
            auth,
            tasks,
            log: Arc::new(Mutex::new(vec![
                "就绪：点“创建任务”开始下载。".to_string()
            ])),
            next_id,
            dismissed_sniff,
            serve_ok,
            serve_local: Arc::new(Mutex::new(false)),
            serve_shutdown: None,
            shared_limiter: None,
            shared_limiter_key: String::new(),
            tasks_fingerprint: Vec::new(),
            last_tasks_save: Instant::now(),
            settings_dirty: false,
        };
        // 上次关的时候开着“打开就启动嗅探”，这次打开就直接跑起来，不用再点
        if sniff_poll_enabled && store.auth.serve_autostart {
            store.start_serve();
        }
        store
    }

    /// 界面改了设置就调这个：换掉仓储里的设置副本，标脏（Tick 里写回 settings.json）。
    pub fn set_auth(&mut self, auth: yt::AppSettings) {
        // 1.0.58 统一代理随设置即时生效（新任务走新代理）
        crate::engine::set_proxy_url(auth.proxy_url());
        self.auth = auth;
        self.settings_dirty = true;
    }

    /// 设置改了就存回 ~/.hapcd/settings.json
    pub fn save_settings_if_dirty(&mut self) {
        if !self.settings_dirty {
            return;
        }
        yt::save_settings(&self.auth);
        self.settings_dirty = false;
    }


    pub fn start_serve(&mut self) {
        {
            let mut started = self.serve_local.lock().unwrap_or_else(|e| e.into_inner());
            if *started {
                return;
            }
            *started = true;
        }
        self.log("正在启动嗅探服务（127.0.0.1:8472）…".to_string());
        let local = self.serve_local.clone();
        let log = self.log.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        self.serve_shutdown = Some(tx);
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(r) => r,
                Err(e) => {
                    log.lock().unwrap_or_else(|e| e.into_inner()).push(format!("嗅探服务启动失败：{}", e));
                    *local.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    return;
                }
            };
            rt.block_on(async {
                match crate::serve::run_serve_shutdown(8472, async move {
                    let _ = rx.await;
                })
                .await
                {
                    Ok(()) => {
                        log.lock().unwrap_or_else(|e| e.into_inner()).push("嗅探服务已停止。".to_string());
                        *local.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                        if msg.contains("Address already in use") {
                            log.push("8472 端口已被占用：可能已经跑了一个 hapcd serve，直接用现成的就行。".to_string());
                        } else {
                            log.push(format!("嗅探服务启动失败：{}", e));
                        }
                        *local.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    }
                }
            });
        });
    }

    pub fn stop_serve(&mut self) {
        if let Some(tx) = self.serve_shutdown.take() {
            let _ = tx.send(());
            self.log("正在停止嗅探服务…".to_string());
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            for t in tasks.iter_mut().filter(|t| t.sniffed && t.status == "下载中") {
                t.status = "失败".to_string();
                t.error = "嗅探服务已停止，未完成。".to_string();
                t.speed_bps = 0.0;
                t.speed = String::new();
            }
        }
    }

    pub fn ensure_shared_limiter(&mut self) {
        let want = self.auth.download_mode == "limited";
        let key = if want {
            self.auth.global_limit.trim().to_string()
        } else {
            String::new()
        };
        if !want || key.is_empty() {
            if let Some(old) = self.shared_limiter.take() {
                old.stop();
            }
            self.shared_limiter_key.clear();
            return;
        }
        if self.shared_limiter.is_some() && self.shared_limiter_key == key {
            return;
        }
        match parse_limit(&key) {
            Ok(bps) => {
                if let Some(old) = self.shared_limiter.take() {
                    old.stop();
                }
                let l = RateLimiter::new(bps);
                l.spawn_refill_std();
                self.shared_limiter = Some(l);
                self.shared_limiter_key = key;
            }
            Err(_) => {
                // 限速值写错了：桶建不出来，任务先不限速跑，设置里会显示格式错误
                if let Some(old) = self.shared_limiter.take() {
                    old.stop();
                }
                self.shared_limiter_key.clear();
            }
        }
    }

    pub fn log(&self, line: String) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.push(line);
        if log.len() > 100 {
            log.remove(0);
        }
    }

    pub fn maybe_save_gui_tasks(&mut self) {
        let fp: Vec<(usize, String, u64, u64, bool)> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks
                .iter()
                .filter(|t| !t.sniffed)
                .map(|t| (t.id, t.status.clone(), t.downloaded, t.total, t.deleted))
                .collect()
        };
        if fp == self.tasks_fingerprint {
            return;
        }
        if self.last_tasks_save.elapsed() < Duration::from_secs(2) && !self.tasks_fingerprint.is_empty() {
            return;
        }
        self.tasks_fingerprint = fp;
        self.last_tasks_save = Instant::now();
        let saved: Vec<GuiTaskSave> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks
                .iter()
                .filter(|t| !t.sniffed)
                .map(|t| GuiTaskSave {
                    id: t.id,
                    url: t.url.clone(),
                    out: t.out.clone(),
                    status: t.status.clone(),
                    downloaded: t.downloaded,
                    total: t.total,
                    threads: t.threads,
                    limit: t.limit.clone(),
                    yt_page: t.yt_page,
                    finished_at: t.finished_at,
                    error: t.error.clone(),
                    checksum: t.checksum.clone(),
                    deleted: t.deleted,
                    deleted_at: t.deleted_at,
                    created_at: t.created_at,
                    auto_retries: t.auto_retries,
                    title: t.title.clone(),
                })
                .collect()
        };
        if let Some(parent) = gui_tasks_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&saved) {
            let _ = crate::engine::atomic_write(&gui_tasks_path(), text.as_bytes());
        }
    }

    pub fn create_gui_task(&mut self, url: String, rename: String, threads: usize, limit: String, dir: String, yt_page: bool, checksum: String, direct: bool) {
        let url = crate::serve::normalize_video_url(url.trim());
        // 已知视频页面一律走 yt-dlp（除非用户明确选了直接下载）
        let yt_page = yt_page || (!direct && crate::serve::is_video_page(&url));
        if url.is_empty() {
            self.log("链接是空的。".to_string());
            return;
        }
        {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            // 按 canonical 视频 ID 去重（含嗅探合并进来的任务）：
            // watch?v=X&t=3 与 youtu.be/X 是同一个视频，不重复下
            let key = crate::serve::canonical_key(&url);
            if tasks.iter().any(|t| !t.deleted && crate::serve::canonical_key(&t.url) == key) {
                self.log(format!("已在列表里，不重复添加：{}", url));
                return;
            }
        }
        let dir = if dir.trim().is_empty() {
            self.auth.out_dir.clone()
        } else {
            dir
        };
        let id = self.next_id;
        self.next_id += 1;
        // out 存完整文件路径；视频页面先放个占位名（链接尾巴），下完按 yt-dlp 给的真名更新
        let (out, name_derived, yt_out) = if yt_page {
            let name = filename_from_url(&url);
            (
                PathBuf::from(&dir).join(name).to_string_lossy().to_string(),
                false,
                Some(PathBuf::from(&dir)),
            )
        } else if !rename.trim().is_empty() {
            // 改名走统一清理：分隔符/保留名/超长/首尾点空格都挡住，
            // 不然 ../ 之类能写到别的文件夹去
            let name = sanitize_filename(&rename);
            (
                PathBuf::from(&dir).join(&name).to_string_lossy().to_string(),
                false,
                None,
            )
        } else {
            let mut name = filename_from_url(&url);
            if stream::is_stream_url(&url) {
                for ext in [".m3u8", ".mpd"] {
                    if name.to_ascii_lowercase().ends_with(ext) {
                        name.truncate(name.len() - ext.len());
                        break;
                    }
                }
                name = format!("{}.mp4", name);
            }
            (
                PathBuf::from(&dir).join(name).to_string_lossy().to_string(),
                true,
                None,
            )
        };
        let mut t = GuiTask::new(id, url.clone(), out, yt_page, threads, limit);
        t.name_derived = name_derived;
        t.yt_out = yt_out;
        t.checksum = checksum;
        t.skip_probe = direct;
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).push(t);
        self.log(format!("开始：{} -> {}", url, dir));
        self.maybe_start(id, true);
    }

    /// 有空位就让这个排队的任务开始下；空位 = 最大下载数 - 正在下的任务数
    pub fn maybe_start(&mut self, id: usize, first: bool) {
        let max = self.auth.max_concurrent.max(1);
        let active = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            // 1.0.18：嗅探任务由 serve 在下、已删任务不占位，
            // 计数把它们算进去会让 GUI 排队任务永远等不到空位
            tasks.iter().filter(|t| !t.sniffed && !t.deleted && t.status == "下载中").count()
        };
        if active >= max {
            return;
        }
        let queued = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.iter().any(|t| t.id == id && !t.deleted && t.status == "排队")
        };
        if queued {
            self.spawn_download(id, first);
        }
    }

    /// 排队的任务一个一个拉起来下（新任务、恢复任务、重试都走这里；空位不够就停，等下次）
    pub fn pump_queued(&mut self) {
        let max = self.auth.max_concurrent.max(1);
        let ids: Vec<usize> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let active = tasks.iter().filter(|t| !t.sniffed && !t.deleted && t.status == "下载中").count();
            if active >= max {
                return;
            }
            let n = max - active;
            tasks
                .iter()
                .filter(|t| !t.deleted && !t.sniffed && t.status == "排队")
                .take(n)
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            self.spawn_download(id, false);
        }
    }

    /// 失败任务自动重试：超过 10 秒才重试（不然重试又失败又重试，会一直转）。
    /// 无限重试开着就一直重试；没开就按“每连接最大重试次数”算次数。
    pub fn pump_auto_retry(&mut self) {
        let ids: Vec<usize> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks
                .iter()
                .filter(|t| !t.deleted && !t.sniffed && !t.no_auto_retry && t.status == "失败")
                .filter(|t| {
                    let enough_time = t
                        .failed_at
                        .map(|f| f.elapsed() > Duration::from_secs(10))
                        .unwrap_or(true);
                    let retries_left = will_auto_retry(t.auto_retries, self.auth.max_retries, self.auth.infinite_retry, t.no_auto_retry);
                    enough_time && retries_left
                })
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            {
                let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                    t.auto_retries += 1;
                    t.status = "排队".to_string();
                    t.error.clear();
                    t.failed_at = None;
                }
            }
            self.maybe_start(id, false);
        }
    }

    pub fn spawn_download(&mut self, id: usize, first: bool) {
        let (url, out, yt_page, threads, limit_str, name_derived, skip_probe, stored_yt_out, checksum, cancel) = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            match tasks.iter().find(|t| t.id == id) {
                Some(task) => (
                    task.url.clone(),
                    task.out.clone(),
                    task.yt_page,
                    task.threads,
                    task.limit.clone(),
                    task.name_derived,
                    task.skip_probe,
                    task.yt_out.clone(),
                    task.checksum.clone(),
                    task.cancel.clone(),
                ),
                None => return,
            }
        };
        // 先在界面上把任务改成“下载中”，免得用户看到任务一直停在“排队”；
        // 最大下载数按这个状态算，所以这里就要改，不能等线程起来再改
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.status = "下载中".to_string();
                t.error = String::new();
                t.speed = String::new();
                t.speed_bps = 0.0;
                t.started_at = Some(Instant::now());
                t.finished_at = None;
                t.paused = false;
                t.cancelled = false;
                t.cancel
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let tasks = self.tasks.clone();
        let log = self.log.clone();
        let auth = self.auth.clone();
        // 限速下载模式：新任务共用全局桶（直链+流媒体）；视频页面那条路拿同一数值单独限
        let shared_limiter = self.shared_limiter.clone();
        let global_limit = if self.auth.download_mode == "limited" {
            Some(self.auth.global_limit.trim().to_string())
        } else {
            None
        };
        // 直接下载（skip_probe）跳过 yt-dlp 解析，按普通文件直链下
        let use_yt = yt_page && !skip_probe;
        let attempts = if use_yt {
            yt::cookie_attempts(&auth)
        } else {
            Vec::new()
        };
        let ua: Option<String> = if auth.user_agent.trim().is_empty() {
            None
        } else {
            Some(auth.user_agent.clone())
        };
        std::thread::spawn(move || {
            // 刚被点了暂停（比如“全部暂停”抢在线程启动前）：不下，状态改回“已暂停”
            {
                let t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(task) = t.iter().find(|t| t.id == id) {
                    if task.paused {
                        drop(t);
                        let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                            task.status = "已暂停".to_string();
                        }
                        return;
                    }
                }
            }
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    set_status(&tasks, id, "失败", &format!("建运行环境失败：{}", e));
                    return;
                }
            };
            rt.block_on(async {
                let mut out_path = PathBuf::from(&out);
                // 限速：限速下载模式用全局共享桶；下载优先用任务自己的限速
                let task_lim_opt: Option<String> =
                    if limit_str.is_empty() { None } else { Some(limit_str.clone()) };
                let (lim, refill) = if let Some(shared) = shared_limiter {
                    (Some(shared), None)
                } else {
                    match make_limiter(&task_lim_opt) {
                        Ok(v) => v,
                        Err(e) => {
                            set_status(&tasks, id, "失败", &format!("限速写错了：{}", e));
                            return;
                        }
                    }
                };
                // 视频页面（yt-dlp）那条路拿不到共享桶，按同一数值单独限速
                let yt_lim_opt: Option<String> = global_limit.clone().or(task_lim_opt);
                let is_stream = stream::is_stream_url(&url);
                let is_hf = hf::is_hf_url(&url);
                let threads = if is_hf && threads == 8 { 16 } else { threads };
                let hf_auth = if is_hf { hf::token() } else { None };
                let ua_ref = ua.as_deref();
                // 文件名是程序自己拼的（没填保存到，或填的是文件夹）：
                // 问服务器要 Content-Disposition 里的真名，比如链接 /1109824?… 实际是 xxx.exe；
                // 视频页面不问这个，文件名由 yt-dlp 按视频标题定；重试也不问，路径已经定了；
                // 直接下载跳过这步
                if first && !yt_page && !is_stream && name_derived && !skip_probe {
                    if let Some(suggested) =
                        engine::suggested_filename(&url, hf_auth.as_deref(), ua_ref).await
                    {
                        let cur = out_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        // 服务器给的名字也走统一清理（engine 私有版不含保留名/截长）
                        let suggested = sanitize_filename(&suggested);
                        if suggested != cur {
                            out_path.set_file_name(&suggested);
                            set_out(&tasks, id, &out_path.to_string_lossy());
                            let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                            log.push(format!("文件名改用服务器给的：{}", suggested));
                        }
                    }
                }
                // 自动分类：按后缀把文件分到音乐/视频/文档/程序的文件夹里
                // （视频页面标题要解析完才知道，这里先不动，下完再挪）
                if auth.auto_classify && (!yt_page || skip_probe) {
                    if let Some(fname) = out_path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                    {
                        if let Some(catdir) = yt::category_dir_for(&fname, &auth.categories) {
                            let new_path = PathBuf::from(&catdir).join(&fname);
                            if new_path != out_path {
                                let _ = std::fs::create_dir_all(&catdir);
                                out_path = new_path;
                                set_out(&tasks, id, &out_path.to_string_lossy());
                            }
                        }
                    }
                }
                if !first && is_stream {
                    log.lock()
                        .unwrap()
                        .push("流媒体没有断点续传，这次从头开始下。".to_string());
                }
                let start = Instant::now();
                let last = Arc::new(Mutex::new((Instant::now(), 0u64)));
                let tasks_cb = tasks.clone();
                let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, total| {
                    let mut t = tasks_cb.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                        task.downloaded = cur;
                        // 分段下载的 worker 回调传 total=0（只有开头的探测给真总量）：
                        // 0 不能覆盖掉已知的总量，不然进度条和剩余时间全程出不来
                        if total > 0 {
                            task.total = total;
                        }
                        let mut g = last.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        let dt = now.duration_since(g.0).as_secs_f64();
                        let db = cur.saturating_sub(g.1) as f64;
                        if dt >= 0.5 {
                            let speed = if dt > 0.0 { db / dt } else { 0.0 };
                            task.speed = fmt_speed(speed);
                            task.speed_bps = speed;
                            *g = (now, cur);
                        }
                    }
                    let _ = start;
                });
                let yt_out: Option<PathBuf> = if use_yt {
                    Some(
                        stored_yt_out
                            .clone()
                            .unwrap_or_else(|| PathBuf::from(&out)),
                    )
                } else {
                    None
                };
                if use_yt {
                    log.lock().unwrap_or_else(|e| e.into_inner()).push(format!(
                        "yt-dlp 版本 {}；解析尝试顺序：{}",
                        yt::ytdlp_version(),
                        attempts.iter().map(yt::attempt_label_pub).collect::<Vec<_>>().join(" -> ")
                    ));
                }
                let res: Result<PathBuf, anyhow::Error> = if use_yt {
                    // 视频页面：yt-dlp 解析，默认上限 1080p（和命令行 hapcd yt 一样）；
                    // 进度回写到任务行（m3u8 / 直链两档有，yt-dlp 原生合并那档没有）
                    yt::download_yt(
                        &url,
                        &yt_out,
                        threads,
                        &yt_lim_opt,
                        1080,
                        attempts,
                        Some(cb.clone()),
                        Some(cancel.clone()),
                    )
                    .await
                } else if is_stream {
                    stream::download_stream(
                        &url,
                        &out_path,
                        threads,
                        None,
                        lim.clone(),
                        cb,
                        ua_ref,
                        Some(cancel.clone()),
                    )
                    .await
                    .map(|_| out_path.clone())
                } else {
                    // HF 链接也走直链引擎，带 HF_TOKEN（私有/受限模型用）
                    engine::download(
                        &url,
                        &out_path,
                        threads,
                        cb,
                        lim.clone(),
                        hf_auth.as_deref(),
                        ua_ref,
                        Some(cancel.clone()),
                    )
                    .await
                };
                if let Some(h) = refill {
                    h.abort();
                }
                match res {
                    Ok(p) => {
                        // 完成判定：文件真实存在且 >0 才算完成，0B/不存在标失败
                        if let Err(e) = crate::serve::verify_output(&p) {
                            let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                                task.status = "失败".to_string();
                                task.error = e.clone();
                                task.failed_at = Some(Instant::now());
                                task.speed_bps = 0.0;
                                task.speed = String::new();
                            }
                            drop(t);
                            log.lock().unwrap_or_else(|e| e.into_inner()).push(format!("失败：{}（{}）", url, e));
                            return;
                        }
                        // 下完补了后缀（比如 1109824 → 1109824.exe）：列表里显示的名字跟着改
                        if p != out_path {
                            set_out(&tasks, id, &p.to_string_lossy());
                            let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                            log.push(format!(
                                "按文件类型补了后缀：{}",
                                p.file_name().unwrap_or_default().to_string_lossy()
                            ));
                        }
                        let mut final_path = p.clone();
                        // 视频页面 + 自动分类：标题出来了，按后缀挪到分类目录
                        if use_yt && auth.auto_classify {
                            if let Some(fname) =
                                p.file_name().map(|s| s.to_string_lossy().to_string())
                            {
                                if let Some(catdir) =
                                    yt::category_dir_for(&fname, &auth.categories)
                                {
                                    let dest = PathBuf::from(&catdir).join(&fname);
                                    if dest != p {
                                        let _ = std::fs::create_dir_all(&catdir);
                                        if std::fs::rename(&p, &dest).is_ok() {
                                            final_path = dest.clone();
                                            set_out(&tasks, id, &dest.to_string_lossy());
                                            log.lock().unwrap_or_else(|e| e.into_inner()).push(format!(
                                                "已按类型分到 {}",
                                                catdir
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        // 校验和：填了 SHA-256 就验，验不过算失败
                        if !checksum.trim().is_empty() {
                            match verify_sha256(&final_path, &checksum) {
                                Ok(true) => {}
                                Ok(false) => {
                                    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                                        task.status = "失败".to_string();
                                        task.error =
                                            "SHA-256 校验不通过，文件可能不完整。".to_string();
                                        task.failed_at = Some(Instant::now());
                                        task.speed_bps = 0.0;
                                        task.speed = String::new();
                                    }
                                    log.lock()
                                        .unwrap()
                                        .push("SHA-256 校验失败，文件可能不完整。".to_string());
                                    return;
                                }
                                Err(e) => {
                                    set_status(
                                        &tasks,
                                        id,
                                        "失败",
                                        &format!("校验失败：{}", e),
                                    );
                                    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                                        task.failed_at = Some(Instant::now());
                                    }
                                    return;
                                }
                            }
                        }
                        // 平均速度 = 总量 / 用时（yt-dlp 原生那档没进度，总量是 0，就不显示平均）
                        let avg = {
                            let t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                            match t.iter().find(|t| t.id == id) {
                                Some(task) => {
                                    let el = task
                                        .started_at
                                        .map(|s| s.elapsed().as_secs_f64())
                                        .unwrap_or(0.0);
                                    if el > 0.0 && task.total > 0 {
                                        task.total as f64 / el
                                    } else {
                                        0.0
                                    }
                                }
                                None => 0.0,
                            }
                        };
                        set_done(&tasks, id, avg);
                        // 日志里写绝对路径，省得再找文件在哪
                        let abs = std::path::absolute(&final_path).unwrap_or(final_path.clone());
                        log.lock()
                            .unwrap()
                            .push(format!("完成：{}", abs.display()));
                        // 桌面通知：开着就弹一条（macOS 通知中心 / Linux notify-send）
                        if auth.desktop_notify {
                            let name = final_path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| url.clone());
                            notify("HapCD 下载完成", &name);
                        }
                        // 提示音：开着就播一声系统提示音
                        if auth.play_sound {
                            play_done_sound();
                        }
                        // 自动解压：只解 .zip，解到同名文件夹
                        if auth.auto_unzip
                            && final_path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.eq_ignore_ascii_case("zip"))
                                .unwrap_or(false)
                        {
                            match unzip_file(&final_path) {
                                Ok(n) => log.lock().unwrap_or_else(|e| e.into_inner()).push(format!(
                                    "已自动解压（{} 个文件）。",
                                    n
                                )),
                                Err(e) => log
                                    .lock()
                                    .unwrap()
                                    .push(format!("自动解压失败：{}", e)),
                            }
                        }
                    }
                    Err(e) => {
                        // 停下来的原因看任务上的标志：暂停 / 取消 / 真失败
                        let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                            if task.cancelled {
                                task.status = "已取消".to_string();
                                task.error = String::new();
                                // 部分文件删掉（直链的 .part/.json、yt-dlp 的 .part）
                                let _ = std::fs::remove_file(engine::TaskState::part_path(
                                    &out_path,
                                ));
                                let _ = std::fs::remove_file(engine::TaskState::state_path(
                                    &out_path,
                                ));
                                let _ = std::fs::remove_file(format!(
                                    "{}.part",
                                    out_path.display()
                                ));
                            } else if task.paused {
                                task.status = "已暂停".to_string();
                                task.error = String::new();
                            } else {
                                task.status = "失败".to_string();
                                task.error = format!("{}", e);
                                // 1.0.12：YouTube 鉴权拦截整链已试完，自动重试只会
                                // 原样重跑解析链（截图里的循环）——耗尽重试停下，
                                // 等用户在浏览器登录后手动重试
                                if use_yt && yt::yt_auth_blocked(&task.error) {
                                    task.no_auto_retry = true;
                                    task.auto_retries = auth.max_retries.max(task.auto_retries);
                                }
                                task.failed_at = Some(Instant::now());
                                log.lock()
                                    .unwrap()
                                    .push(format!("失败：{}（{}）", task.url, e));
                                // 只在自动重试耗尽的最终失败才通知，中间重试失败不弹
                                if auth.desktop_notify
                                    && !will_auto_retry(task.auto_retries, auth.max_retries, auth.infinite_retry, task.no_auto_retry)
                                {
                                    let name = out_path
                                        .file_name()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_else(|| url.clone());
                                    notify("HapCD 下载失败", &name);
                                }
                            }
                            task.speed_bps = 0.0;
                            task.speed = String::new();
                        }
                    }
                }
            });
        });
    }

    pub fn retry_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.status = "排队".to_string();
                task.error = String::new();
                task.auto_retries = 0;
                task.no_auto_retry = false;
                task.failed_at = None;
                task.paused = false;
                task.cancelled = false;
            }
        }
        self.maybe_start(id, false);
    }

    /// 已暂停的任务继续：和重试一样，断点续传接着下
    pub fn resume_task(&mut self, id: usize) {
        self.retry_task(id);
    }

    /// 正在下载的任务暂停：置标志，引擎 / 流媒体 / yt-dlp 在下一个检查点停下
    pub fn pause_task(&mut self, id: usize) {
        let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
            if task.status == "下载中" {
                task.paused = true;
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            if task.status == "排队" {
                // 线程还没起来：直接标已暂停，线程起来看到标志就不会下
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// 取消：正在下的停掉并删部分文件；已暂停的没有线程在跑，直接标已取消并删部分文件
    pub fn cancel_task(&mut self, id: usize) {
        let (out, was_downloading) = {
            let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            match t.iter_mut().find(|t| t.id == id) {
                Some(task) if task.status == "下载中" => {
                    task.cancelled = true;
                    task.cancel
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    (task.out.clone(), true)
                }
                Some(task) if task.status == "已暂停" => {
                    task.status = "已取消".to_string();
                    task.error = String::new();
                    (task.out.clone(), false)
                }
                _ => return,
            }
        };
        if !was_downloading {
            let out_path = PathBuf::from(&out);
            let _ = std::fs::remove_file(engine::TaskState::part_path(&out_path));
            let _ = std::fs::remove_file(engine::TaskState::state_path(&out_path));
            let _ = std::fs::remove_file(format!("{}.part", out_path.display()));
        }
    }

    /// 删任务：先停掉（部分文件留着，下次加回来还能断点续传），再打删除标记进回收站，
    /// 不是直接删记录。嗅探来的任务一样能删（0.16.3：轮询不再复活已删任务）。
    pub fn delete_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(task) = t.iter_mut().find(|t| t.id == id) else {
                return;
            };
            task.cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
            task.deleted = true;
            task.deleted_at = Some(now_unix());
            // 下着/排队的先标已暂停，免得泵又把它拉起来；worker 随后会把它标成“已取消”
            if task.status == "下载中" || task.status == "排队" {
                task.paused = true;
                task.status = "已暂停".to_string();
            }
        }
        self.log(format!("已移入回收站 #{}", id));
    }

    /// 回收站里恢复：取消删除标记；之前下到一半被停掉的（已取消）变回“排队”，断点续传接着下
    pub fn restore_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.deleted = false;
                task.deleted_at = None;
                if task.status == "已取消" {
                    task.status = "排队".to_string();
                    task.error = String::new();
                    task.cancelled = false;
                    task.paused = false;
                }
            }
        }
        self.log(format!("已从回收站恢复 #{}", id));
    }

    /// 彻底删除：按原来 delete_task 的逻辑删记录（部分文件留着，不动磁盘文件）
    pub fn purge_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                if task.sniffed {
                    // 彻底删掉的嗅探任务记入已忽略集，轮询不再加回来
                    self.dismissed_sniff.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
                }
            }
            t.retain(|t| t.id != id);
        }
        self.log(format!("已彻底删除任务 #{}", id));
    }

    /// 清空回收站：回收站里的任务全部彻底删除
    pub fn clear_trash(&mut self) {
        let ids: Vec<usize> = {
            let t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            t.iter().filter(|t| t.deleted).map(|t| t.id).collect()
        };
        for id in ids {
            self.purge_task(id);
        }
        self.log("已清空回收站。".to_string());
    }

    /// 下载记录页“刷新”：从 ~/.hapcd/gui_tasks.json 重新读一遍，更新列表里的任务；
    /// 文件里有、列表里没有的加回来（嗅探来的不动，轮询线程在管）
    pub fn reload_gui_tasks(&mut self) {
        let Ok(data) = std::fs::read(gui_tasks_path()) else {
            return;
        };
        let Ok(saved) = serde_json::from_slice::<Vec<GuiTaskSave>>(&data) else {
            return;
        };
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            for s in saved {
                if let Some(t) = tasks.iter_mut().find(|t| !t.sniffed && t.id == s.id) {
                    t.status = s.status;
                    t.downloaded = s.downloaded;
                    t.total = s.total;
                    t.finished_at = s.finished_at;
                    t.error = s.error;
                    t.checksum = s.checksum;
                    t.deleted = s.deleted;
                    t.deleted_at = s.deleted_at;
                    t.created_at = s.created_at;
                } else if !tasks.iter().any(|t| t.id == s.id) {
                    let mut t =
                        GuiTask::new(s.id, s.url, s.out, s.yt_page, s.threads, s.limit);
                    t.status = s.status;
                    t.downloaded = s.downloaded;
                    t.total = s.total;
                    t.finished_at = s.finished_at;
                    t.error = s.error;
                    t.checksum = s.checksum;
                    t.deleted = s.deleted;
                    t.deleted_at = s.deleted_at;
                    t.created_at = s.created_at;
                    tasks.push(t);
                    self.next_id = self.next_id.max(s.id + 1);
                }
            }
        }
        self.log("已从 gui_tasks.json 重新读取。".to_string());
    }

    /// 全部暂停：正在下 + 排队的都停（嗅探来的不动，serve 在下，GUI 管不了）
    pub fn pause_all(&mut self) {
        let mut n = 0;
        let mut t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        for task in t.iter_mut() {
            if task.sniffed || task.deleted {
                continue;
            }
            if task.status == "下载中" {
                task.paused = true;
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            } else if task.status == "排队" {
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            }
        }
        drop(t);
        if n > 0 {
            self.log(format!("已暂停 {} 个", n));
        }
    }

    /// 全部继续：暂停的任务全部改回“排队”，再按最大下载数一个一个拉起来下
    pub fn resume_all(&mut self) {
        let ids: Vec<usize> = {
            let t = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            t.iter()
                .filter(|t| !t.sniffed && !t.deleted && t.status == "已暂停")
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            self.resume_task(id);
        }
        self.pump_queued();
    }
}


fn notify(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        let clean = |s: &str| s.replace('"', "").replace('\n', " ");
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                &format!(
                    "display notification \"{}\" with title \"{}\"",
                    clean(body),
                    clean(title)
                ),
            ])
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("notify-send")
            .args([title, body])
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (title, body);
    }
}

/// 下载完成后播放提示音：macOS 用系统提示音，Linux 用 freedesktop 的提示音，
/// 找不到播放器就静默跳过（不报错、不弹提示）。下载线程里直接调，所以是自由函数。
fn play_done_sound() {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("afplay")
            .arg("/System/Library/Sounds/Glass.aiff")
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let sound = "/usr/share/sounds/freedesktop/stereo/complete.oga";
        if std::path::Path::new(sound).exists() {
            let _ = std::process::Command::new("paplay").arg(sound).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Windows 暂时不播提示音
    }
}

/// 统一文件名清理（0.9.3 合并 yt/queue/GUI 改名/服务器建议名四条入口；
/// engine.rs 的 Content-Disposition 私有版不在本批范围）。
/// 规则：非法字符（含路径分隔符、控制字符）换 `_`；去首尾点/空格
/// （`..`、`.hidden`、`file.txt.` 都处理）；Windows 保留名
/// （CON/PRN/AUX/NUL/COM1-9/LPT1-9，按首个点前的主名判、大小写不敏感）
/// 主名后加 `_`；按字节截到 255 并保扩展名（扩展名过长则不保）；
/// 清完为空回退 `download.bin`。正常文件名（含中文名）原样返回。
pub fn sanitize_filename(name: &str) -> String {
    const MAX_BYTES: usize = 255;
    let replaced: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 32 || (c as u32) == 127 => '_',
            c => c,
        })
        .collect();
    let trimmed = replaced.trim().trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        return "download.bin".to_string();
    }
    // Windows 保留名：主名（首个点之前）命中就加下划线，CON.txt 也算
    let stem_end = trimmed.find('.').unwrap_or(trimmed.len());
    let stem = &trimmed[..stem_end];
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && matches!(upper.as_bytes()[3], b'1'..=b'9'));
    let mut clean = if reserved {
        [stem, "_", &trimmed[stem_end..]].concat()
    } else {
        trimmed.to_string()
    };
    if clean.len() > MAX_BYTES {
        // 保扩展名：最后一个点之后不超过 32 字节才算扩展名
        let ext = clean
            .rfind('.')
            .filter(|&i| i > 0 && clean.len() - i <= 32)
            .map(|i| clean[i..].to_string());
        let budget = MAX_BYTES - ext.as_ref().map_or(0, |e| e.len());
        let mut cut = budget.min(clean.len());
        while cut > 0 && !clean.is_char_boundary(cut) {
            cut -= 1;
        }
        clean.truncate(cut);
        // 截断可能露出尾随点/空格，再清一次
        let t = clean.trim_end_matches(|c| c == '.' || c == ' ').to_string();
        clean = if t.is_empty() { "download".to_string() } else { t };
        if let Some(ext) = ext {
            clean.push_str(&ext);
        }
    }
    clean
}

/// 下完自动解压 .zip：解到同名文件夹里（只解 .zip，别的不动）
fn unzip_file(zip_path: &std::path::Path) -> Result<usize, String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打不开：{}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("不是 zip：{}", e))?;
    let stem = zip_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unzipped".to_string());
    let dest = zip_path.parent().unwrap_or(std::path::Path::new(".")).join(stem);
    let mut n = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("{}", e))?;
        let Some(name) = entry.enclosed_name() else { continue };
        let out_path = dest.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| format!("{}", e))?;
        } else {
            if let Some(p) = out_path.parent() {
                std::fs::create_dir_all(p).map_err(|e| format!("{}", e))?;
            }
            let mut out_file = std::fs::File::create(&out_path).map_err(|e| format!("{}", e))?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| format!("{}", e))?;
            n += 1;
        }
    }
    Ok(n)
}

/// 校验 SHA-256：算文件的哈希，和期望的比（忽略大小写）
fn verify_sha256(path: &std::path::Path, expected: &str) -> Result<bool, String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path).map_err(|e| format!("打不开：{}", e))?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|e| format!("读文件失败：{}", e))?;
    let got = format!("{:x}", hasher.finalize());
    Ok(got.eq_ignore_ascii_case(expected.trim()))
}


fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 时间戳 → "14:32"（下载完成时间那列用，本地时区）
fn fmt_clock(ts: u64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_else(|| "--".to_string())
}

/// 剩余秒数 → "剩余 45秒" / "剩余 3分20秒" / "剩余 1小时5分"
pub(crate) fn fmt_eta_secs(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "剩余 --".to_string();
    }
    let s = secs as u64;
    if s < 60 {
        format!("剩余 {}秒", s)
    } else if s < 3600 {
        format!("剩余 {}分{}秒", s / 60, s % 60)
    } else {
        format!("剩余 {}小时{}分", s / 3600, (s % 3600) / 60)
    }
}

/// 任务行的剩余时间 / 完成时间那段文字：下着显示剩余，停了显示状态，下完显示完成几点
pub fn eta_text(t: &GuiTask) -> String {
    match t.status.as_str() {
        "下载中" => {
            if t.total > t.downloaded && t.speed_bps > 0.0 {
                fmt_eta_secs((t.total - t.downloaded) as f64 / t.speed_bps)
            } else {
                "剩余 --".to_string()
            }
        }
        "完成" => match t.finished_at {
            Some(ts) => format!("完成 {}", fmt_clock(ts)),
            None => "已完成".to_string(),
        },
        "已暂停" => "已暂停".to_string(),
        "已取消" => "已取消".to_string(),
        "失败" => "失败".to_string(),
        _ => "--".to_string(),
    }
}

/// 下完：状态变“完成”，记下完成时间和平均速度
fn set_done(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, avg_bps: f64) {
    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = "完成".to_string();
        task.avg_bps = avg_bps;
        task.finished_at = Some(now_unix());
        task.speed_bps = 0.0;
        task.speed = String::new();
    }
}

fn set_status(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, status: &str, error: &str) {
    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = status.to_string();
        if !error.is_empty() {
            task.error = error.to_string();
        }
    }
}

/// 服务器给了真名后，更新列表里这条任务的保存路径（标题行显示的文件名跟着变）
fn set_out(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, out: &str) {
    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.out = out.to_string();
    }
}


pub fn task_display_name(t: &GuiTask) -> String {
    // 真标题优先（清洗掉「(1) 」未读数与「 - YouTube」后缀）；
    // 老任务 out 文件名就是「(1) YouTube」占位的也不再原样显示，
    // 标题还没解析出来时明说解析中，不装成真名。
    if let Some(title) = crate::serve::clean_page_title(t.title.as_deref()) {
        return title;
    }
    let base = std::path::Path::new(&t.out)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| filename_from_url(&t.url));
    let stem = base.rsplit_once('.').map(|(s, _)| s).unwrap_or(&base);
    if crate::serve::clean_page_title(Some(stem)).is_none() && t.yt_page {
        return "视频（标题解析中）".to_string();
    }
    base
}

#[cfg(test)]
mod tests {
    use super::{
        is_fake_complete, restored_auto_retries, sanitize_filename, sniff_poll_enabled,
        will_auto_retry,
    };

    #[test]
    fn sniff_poll_never_touches_real_serve_in_tests() {
        // 0.16.5 回归：真机 HapCD 跑着时 8472 的嗅探任务漏进
        // 测试 App，paste 测试多 2 条。测试构建恒不轮询。
        assert!(!sniff_poll_enabled());
    }

    #[test]
    fn sanitize_normal_names_unchanged() {
        // 正常文件名行为不变（含中文名、内部空格、多段后缀）
        for name in [
            "movie.mp4",
            "华阳车架 方向把.mp4",
            "台州华阳机车有限公司-物料表.xlsx",
            "archive.tar.gz",
            "my file (final) [v2].pdf",
            "CONSOLE.txt",
            "COM10.txt",
            "lpt0.md",
            "a.b.c",
            "报告-2026-12-23.docx",
        ] {
            assert_eq!(sanitize_filename(name), name, "{name}");
        }
    }

    #[test]
    fn sanitize_hostile_names() {
        let cases: &[(&str, &str)] = &[
            ("", "download.bin"),
            ("   ", "download.bin"),
            ("...", "download.bin"),
            ("..", "download.bin"),
            (".", "download.bin"),
            ("../etc/passwd", "_etc_passwd"),
            ("..\\..\\windows\\win.ini", "_.._windows_win.ini"),
            ("/etc/passwd", "_etc_passwd"),
            ("a/b\\c:d*e?f\"g<h>i|j.txt", "a_b_c_d_e_f_g_h_i_j.txt"),
            ("a\u{0}b\u{1f}c\u{7f}.txt", "a_b_c_.txt"),
            ("CON", "CON_"),
            ("con.txt", "con_.txt"),
            ("PRN.", "PRN_"),
            ("aux.tar.gz", "aux_.tar.gz"),
            ("NUL", "NUL_"),
            ("COM1", "COM1_"),
            ("lpt9.md", "lpt9_.md"),
            ("  con  ", "con_"),
            (".hidden", "hidden"),
            ("file.txt.", "file.txt"),
            (" file.txt ", "file.txt"),
            ("..file.txt..", "file.txt"),
        ];
        for (input, want) in cases {
            assert_eq!(&sanitize_filename(input), want, "{input:?}");
        }
    }

    #[test]
    fn sanitize_truncates_by_bytes_keeping_ext() {
        // ASCII 超长：截到 255 字节且保扩展名
        let long = format!("{}.mp4", "a".repeat(300));
        let got = sanitize_filename(&long);
        assert_eq!(got.len(), 255);
        assert!(got.ends_with(".mp4"));
        // 中文超长：按字节截、不切坏字符，仍保扩展名
        let long_cn = format!("{}.mp4", "汉".repeat(100));
        let got = sanitize_filename(&long_cn);
        assert!(got.len() <= 255, "{}", got.len());
        assert!(got.ends_with(".mp4"));
        assert_eq!(got, format!("{}.mp4", "汉".repeat(83)));
        // 无扩展名超长：直接截 255
        assert_eq!(sanitize_filename(&"b".repeat(300)).len(), 255);
        // 扩展名本身超长：不保，整体截 255
        let weird = format!("a.{}", "c".repeat(300));
        assert_eq!(sanitize_filename(&weird).len(), 255);
        // 刚好 255 不动
        let exact = format!("{}.mp4", "d".repeat(251));
        assert_eq!(sanitize_filename(&exact), exact);
    }
    #[test]
    fn failure_notify_only_when_retries_exhausted() {
        // 中间自动重试失败不通知，最终失败才通知
        assert!(will_auto_retry(0, 3, false, false));
        assert!(will_auto_retry(2, 3, false, false));
        assert!(!will_auto_retry(3, 3, false, false));
        assert!(will_auto_retry(99, 3, true, false));
        // 1.0.13：鉴权终局失败零自动重试，无限重试也不例外
        assert!(!will_auto_retry(0, 3, true, true));
        assert!(!will_auto_retry(0, 3, false, true));
    }

    #[test]
    fn fake_complete_zero_byte_not_done() {
        assert!(is_fake_complete("完成", 0, 0, "/nonexistent/x.mp4"));
        assert!(!is_fake_complete("完成", 1024, 1024, "/nonexistent/x.mp4"));
        assert!(!is_fake_complete("下载中", 0, 0, "/nonexistent/x.mp4"));
        assert!(!is_fake_complete("失败", 0, 0, "/nonexistent/x.mp4"));
    }

    #[test]
    fn restored_failed_task_retries_exhausted() {
        // 老存档 auto_retries=0 的失败任务恢复后视为耗尽，不再每次启动重下
        assert_eq!(restored_auto_retries("失败", 0, 3, false), 3);
        assert_eq!(restored_auto_retries("失败", 5, 3, false), 5);
        assert_eq!(restored_auto_retries("失败", 0, 3, true), 0);
        assert_eq!(restored_auto_retries("已暂停", 1, 3, false), 1);
        assert_eq!(restored_auto_retries("完成", 0, 3, false), 0);
    }
}
