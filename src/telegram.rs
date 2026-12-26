//! HapCD Telegram 模块：纯 Rust 实现（grammers MTProto 客户端）。
//!
//! 0.11.0 起不再用 Python 桥：Telegram 下载是 HapCD 原生功能，整个程序只有
//! Rust 一种语言。登录会话存在 ~/.hapcd/tg.session（grammers SQLite），
//! 配置存在 ~/.hapcd/tg_config.json，队列存在 ~/.hapcd/tg_queue.json。
//!
//! 注意：grammers 的会话格式跟 Telethon 不通用，桌面版 tg_downloader 的
//! ~/.tg_downloader/tg_download.session 不能直接拿来用，第一次要在 HapCD 里
//! 重新登录一次（手机号 + 验证码，之后就不用了）。api_id / api_hash / 手机号 /
//! 保存位置会从桌面版的 ~/.tg_downloader/config.json 自动搬一次，不用重新填。

use grammers_client::media::{Document, Media};
use grammers_client::sender::{ConnectionParams, SenderPool};
use grammers_client::{Client, SignInError};
use grammers_session::storages::SqliteSession;
use grammers_session::types::PeerRef;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{channel, Receiver, Sender as StdSender};
use std::time::Instant;
use tokio::sync::{mpsc as TokioMpsc, Mutex};

/// 桥发来的事件（GUI 每帧 drain 一次，更新 Telegram 界面状态）。
#[derive(Debug, Clone)]
pub enum TgEvent {
    Ready,
    Status {
        api_id: String,
        api_hash: String,
        phone: String,
        save_dir: String,
        remember_session: bool,
        proxy_url: String,
    },
    Authorized(bool),
    CodeSent,
    SignedIn(bool),
    NeedPassword,
    Error {
        op: String,
        message: String,
    },
    Dialogs(Vec<TgDialog>),
    Videos {
        group_id: i64,
        videos: Vec<TgVideo>,
    },
    Queue(Vec<TgQueueItem>),
    Progress {
        msg_id: i64,
        downloaded: u64,
        total: u64,
        speed: f64,
        avg: f64,
        status: String,
    },
    Fatal(String),
    Ok,
}

#[derive(Debug, Clone)]
pub struct TgDialog {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct TgVideo {
    pub msg_id: i64,
    pub group_id: i64,
    pub date: String,
    pub size: u64,
    pub text: String,
    /// 媒体原始文件名（如 欧阳克.MP4）；保存时用它，不再随机改名（0.10.8）
    pub file_name: String,
}

#[derive(Debug, Clone)]
pub struct TgQueueItem {
    pub msg_id: i64,
    pub group_id: i64,
    pub size: u64,
    pub text: String,
    /// 媒体原始文件名；out_path 为空时按它定保存名（0.10.8）
    pub file_name: String,
    pub date: String,
    pub status: String,
    pub downloaded: u64,
    pub total: u64,
    pub speed: f64,
    pub avg: f64,
    pub out_path: String,
    pub finish_time: Option<String>,
    pub error: String,
    pub paused: bool,
    /// 并行下载时，每路的下一个块序号（TG_DL_WORKERS 路）；空 = 还没开始或旧的单线程数据
    pub dl_ranges: Vec<u64>,
}

// ---------- 文件位置 ----------

fn tg_data_dir() -> PathBuf {
    crate::yt::data_dir()
}

fn session_path() -> PathBuf {
    tg_data_dir().join("tg.session")
}

fn config_path() -> PathBuf {
    tg_data_dir().join("tg_config.json")
}

fn queue_path() -> PathBuf {
    tg_data_dir().join("tg_queue.json")
}

fn legacy_config_path() -> PathBuf {
    crate::yt::home_dir().join(".tg_downloader").join("config.json")
}

/// 桌面版 Python 程序的队列文件（~/.tg_downloader/queue.json）。
fn py_queue_path() -> PathBuf {
    crate::yt::home_dir().join(".tg_downloader").join("queue.json")
}

// ---------- 配置 ----------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TgConfig {
    api_id: String,
    api_hash: String,
    phone: String,
    save_dir: String,
    remember_session: bool,
    /// TG 连接的 SOCKS5 代理（0.9.2）；空 = 直连。旧 tg_config.json 没有这个
    /// 字段，serde default 保证旧文件照常读。
    #[serde(default)]
    proxy_url: String,
}

impl Default for TgConfig {
    fn default() -> Self {
        Self {
            api_id: String::new(),
            api_hash: String::new(),
            phone: String::new(),
            save_dir: String::new(),
            remember_session: true,
            proxy_url: String::new(),
        }
    }
}

impl TgConfig {
    /// 读配置：先看 ~/.hapcd/tg_config.json；里面空着的项（api_id / api_hash /
    /// 手机号 / 保存位置）再从桌面版的 ~/.tg_downloader/config.json 补一次，
    /// 这样桌面版填过的就不用重新填。补完就存一份，下次直接读自己的。
    fn load() -> Self {
        let mut cfg = TgConfig::default();
        if let Ok(data) = std::fs::read(config_path()) {
            if let Ok(c) = serde_json::from_slice::<TgConfig>(&data) {
                cfg = c;
            }
        }
        // 空项从桌面版配置补（桌面版已经登录过的机器，api 直接搬过来）
        let need_migrate = cfg.api_id.trim().is_empty()
            || cfg.api_hash.trim().is_empty()
            || cfg.phone.trim().is_empty()
            || cfg.save_dir.trim().is_empty();
        if need_migrate {
            if let Ok(data) = std::fs::read(legacy_config_path()) {
                if let Ok(v) = serde_json::from_slice::<Value>(&data) {
                    let mut changed = false;
                    if cfg.api_id.trim().is_empty() {
                        if let Some(s) = v["api_id"].as_str() {
                            cfg.api_id = s.to_string();
                            changed = true;
                        } else if let Some(n) = v["api_id"].as_i64() {
                            cfg.api_id = n.to_string();
                            changed = true;
                        }
                    }
                    if cfg.api_hash.trim().is_empty() {
                        if let Some(s) = v["api_hash"].as_str() {
                            cfg.api_hash = s.to_string();
                            changed = true;
                        }
                    }
                    if cfg.phone.trim().is_empty() {
                        if let Some(s) = v["phone"].as_str() {
                            cfg.phone = s.to_string();
                            changed = true;
                        }
                    }
                    if cfg.save_dir.trim().is_empty() {
                        if let Some(s) = v["save_dir"].as_str() {
                            cfg.save_dir = s.to_string();
                            changed = true;
                        }
                    }
                    if changed {
                        cfg.save();
                    }
                }
            }
        }
        if cfg.save_dir.is_empty() {
            cfg.save_dir = crate::yt::home_dir()
                .join("Desktop")
                .to_string_lossy()
                .to_string();
        }
        cfg
    }

    fn save(&self) {
        let dir = tg_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_path(), text);
        }
    }
}

// ---------- 共享状态（命令循环 + 下载泵共用） ----------

struct Shared {
    ev_tx: StdSender<TgEvent>,
    config: TgConfig,
    client: Option<Client>,
    session: Option<Arc<SqliteSession>>,
    login_token: Option<grammers_client::client::LoginToken>,
    password_token: Option<grammers_client::client::PasswordToken>,
    peers: HashMap<i64, PeerRef>,
    queue: Vec<TgQueueItem>,
    dl_running: bool,
    dl_active: Option<i64>,
}

impl Shared {
    fn emit(&self, ev: TgEvent) {
        let _ = self.ev_tx.send(ev);
    }

    fn emit_status(&self) {
        self.emit(TgEvent::Status {
            api_id: self.config.api_id.clone(),
            api_hash: self.config.api_hash.clone(),
            phone: self.config.phone.clone(),
            save_dir: self.config.save_dir.clone(),
            remember_session: self.config.remember_session,
            proxy_url: self.config.proxy_url.clone(),
        });
    }

    fn emit_queue(&self) {
        self.emit(TgEvent::Queue(self.queue.clone()));
    }

    fn save_queue(&self) {
        let dir = tg_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let data: Vec<Value> = self
            .queue
            .iter()
            .filter(|i| i.status != "已完成")
            .map(|i| {
                serde_json::json!({
                    "msg_id": i.msg_id, "group_id": i.group_id, "size": i.size,
                    "text": i.text, "file_name": i.file_name, "date": i.date, "status": i.status,
                    "downloaded": i.downloaded, "out_path": i.out_path,
                    "paused": i.paused, "finish_time": i.finish_time,
                    "dl_ranges": i.dl_ranges,
                })
            })
            .collect();
        if let Ok(text) = serde_json::to_string_pretty(&data) {
            let _ = std::fs::write(queue_path(), text);
        }
    }

    fn load_queue(&mut self) {
        let Ok(data) = std::fs::read(queue_path()) else {
            return;
        };
        let Ok(list) = serde_json::from_slice::<Vec<Value>>(&data) else {
            return;
        };
        for d in list {
            let Some(msg_id) = d["msg_id"].as_i64() else {
                continue;
            };
            let mut item = TgQueueItem {
                msg_id,
                group_id: d["group_id"].as_i64().unwrap_or(0),
                size: d["size"].as_u64().unwrap_or(0),
                text: d["text"].as_str().unwrap_or("").to_string(),
                file_name: d["file_name"].as_str().unwrap_or("").to_string(),
                date: d["date"].as_str().unwrap_or("").to_string(),
                status: d["status"].as_str().unwrap_or("等待中").to_string(),
                downloaded: d["downloaded"].as_u64().unwrap_or(0),
                total: d["size"].as_u64().unwrap_or(0),
                speed: 0.0,
                avg: 0.0,
                out_path: d["out_path"].as_str().unwrap_or("").to_string(),
                finish_time: d["finish_time"].as_str().map(|s| s.to_string()),
                error: String::new(),
                paused: d["paused"].as_bool().unwrap_or(false),
                dl_ranges: d["dl_ranges"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_u64()).collect())
                    .unwrap_or_default(),
            };
            if item.status == "下载中" {
                item.status = "已暂停".to_string();
                item.paused = true;
            }
            self.queue.push(item);
        }
    }

    /// 从桌面版 Python 程序（~/.tg_downloader/queue.json）把未完成的任务搬进来。
    /// 只认没下完的：已完成/已取消跳过；Python 那边正在下的（“下载中”）先记成已暂停，
    /// 不自动开下，免得两边同时写同一个文件。已下字节以 out_path 文件的实际大小为准，
    /// 跟 Python 版自己的恢复逻辑一样，0.11.5 的并行续传能从这个连续前缀接着下。
    /// 返回搬进来的条数（0 = 没有可搬的）。按 msg_id 去重，多次启动不会重复搬。
    fn import_py_queue(&mut self) -> usize {
        let Ok(data) = std::fs::read(py_queue_path()) else {
            return 0;
        };
        let Ok(list) = serde_json::from_slice::<Vec<Value>>(&data) else {
            return 0;
        };
        self.merge_py_items(list)
    }

    /// 把桌面版 Python 队列里的一批条目并进当前队列（去重、状态换算、断点按文件大小算）。
    fn merge_py_items(&mut self, list: Vec<Value>) -> usize {
        let mut added = 0;
        for d in list {
            let Some(msg_id) = d["msg_id"].as_i64() else {
                continue;
            };
            if self.queue.iter().any(|i| i.msg_id == msg_id) {
                continue;
            }
            let py_status = d["status"].as_str().unwrap_or("等待中");
            if py_status == "已完成" || py_status == "已取消" {
                continue;
            }
            let size = d["size"].as_u64().unwrap_or(0);
            let out_path = d["out_path"].as_str().unwrap_or("").to_string();
            // 已下字节 = 文件实际大小（不超过总大小），文件没了就从 0 开始
            let downloaded = if out_path.is_empty() {
                0
            } else {
                std::fs::metadata(&out_path)
                    .map(|m| m.len().min(size))
                    .unwrap_or(0)
            };
            let (status, paused) = match py_status {
                "已暂停" | "下载中" => ("已暂停".to_string(), true),
                "失败" => ("等待中".to_string(), false),
                _ => ("等待中".to_string(), false),
            };
            self.queue.push(TgQueueItem {
                msg_id,
                group_id: d["group_id"].as_i64().unwrap_or(0),
                size,
                text: d["text"].as_str().unwrap_or("").to_string(),
                file_name: String::new(),
                date: d["date"].as_str().unwrap_or("").to_string(),
                status,
                downloaded,
                total: size,
                speed: 0.0,
                avg: 0.0,
                out_path,
                finish_time: d["finish_time"].as_str().map(|s| s.to_string()),
                error: String::new(),
                paused,
                dl_ranges: Vec::new(),
            });
            added += 1;
        }
        added
    }
}

// ---------- 小工具 ----------

fn video_display_text(text: &str, name: &str) -> String {
    let t = text.trim();
    if !t.is_empty() {
        return t.chars().take(80).collect();
    }
    name.chars().take(80).collect()
}

/// 是不是视频文件：mime 是 video，或文件名是视频后缀，或文档带 Video 属性。
/// 跟原来桌面版的筛选口径一致（还要再加 size > 5MB 那道）。
/// t.me 链接解析结果：用户名形式或内部 id 形式，附消息 id。
#[derive(Debug, PartialEq)]
enum TgLink {
    Username(String, i64),
    Internal(i64, i64),
}

/// 解析 t.me 消息链接：t.me/<用户名>/<id>、t.me/<用户名>/<话题>/<id>、t.me/c/<内部id>/<id>。
fn parse_tg_link(url: &str) -> Option<TgLink> {
    let rest = url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let path = rest
        .strip_prefix("t.me/")
        .or_else(|| rest.strip_prefix("telegram.me/"))?;
    let path = path.trim_matches('/');
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let msg_id: i64 = segs.last()?.parse().ok()?;
    if msg_id <= 0 || segs.len() < 2 {
        return None;
    }
    if segs[0] == "c" {
        let internal: i64 = segs.get(1)?.parse().ok()?;
        Some(TgLink::Internal(internal, msg_id))
    } else {
        Some(TgLink::Username(segs[0].to_string(), msg_id))
    }
}

fn is_video_document(doc: &Document) -> bool {
    if let Some(mime) = doc.mime_type() {
        if mime.contains("video") {
            return true;
        }
    }
    if let Some(name) = doc.name() {
        let lower = name.to_lowercase();
        if lower.ends_with(".mp4")
            || lower.ends_with(".mov")
            || lower.ends_with(".mkv")
            || lower.ends_with(".avi")
            || lower.ends_with(".webm")
        {
            return true;
        }
    }
    // 文档属性里带 Video（duration 只能区分音视频，Video 属性才准）
    if let Some(tl_doc) = doc.raw.document.as_ref() {
        if let grammers_client::tl::enums::Document::Document(d) = tl_doc {
            for attr in &d.attributes {
                if matches!(
                    attr,
                    grammers_client::tl::enums::DocumentAttribute::Video(_)
                ) {
                    return true;
                }
            }
        }
    }
    false
}

fn fmt_tg_date(ts: jiff::Timestamp) -> String {
    let secs = ts.as_second();
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        None => String::new(),
    }
}

fn save_dir_of(config: &TgConfig) -> PathBuf {
    let dir = if config.save_dir.is_empty() {
        crate::yt::home_dir().join("Desktop")
    } else {
        PathBuf::from(&config.save_dir)
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 未完成文件路径：<最终名>.part。下载中只写它，校验通过才改名成最终名
/// （0.10.8：旧版直接预分配最终名 .mp4，下到 5% 在 Finder 里也显示全大小，
/// 看着像下完了、打开却播不了）。
pub fn part_path(final_path: &std::path::Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// 保存文件名（0.10.8）：优先媒体原始名（清理后、保扩展名），没有就
/// tg_video_<msg_id>.mp4。确定性命名，同一视频重下不产生随机后缀副本。
fn desired_file_name(item: &TgQueueItem, media_name: &str) -> String {
    for cand in [media_name, item.file_name.as_str()] {
        let cand = cand.trim();
        if !cand.is_empty() {
            let clean = crate::tasks::sanitize_filename(cand);
            if clean != "download.bin" {
                return if std::path::Path::new(&clean).extension().is_some() {
                    clean
                } else {
                    format!("{clean}.mp4")
                };
            }
        }
    }
    format!("tg_video_{}.mp4", item.msg_id)
}

fn file_len(p: &std::path::Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

/// 旧版随机名 tg_video_<msg_id>_<6位>.mp4（0.10.8 前的保存名）。
fn is_legacy_random_name(path: &std::path::Path, msg_id: i64) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let prefix = format!("tg_video_{msg_id}_");
    name.starts_with(&prefix) && name.ends_with(".mp4")
}

enum DlPlan {
    /// 保存目录里已有同大小的完整文件：不重复下载，指向它。
    AlreadyExists(PathBuf),
    Download { final_path: PathBuf, part: PathBuf },
}

/// 定最终路径 + .part 路径，并处理旧文件迁移（0.10.8）：
/// - 已有完整文件（原始名 / tg_video_<id>.mp4 / 旧随机名，大小==total）
///   → AlreadyExists，不再下第二份；
/// - 旧随机名未完成文件 / 旧版直接写最终名的未完成文件 → 改名成 .part 续传；
/// - 原始名被别的同名不同大小文件占着且本任务没进度 → 换 <主名>_<msg_id> 后缀，
///   绝不覆盖别人的文件。
fn plan_download(config: &TgConfig, item: &TgQueueItem, media_name: &str, total: u64) -> DlPlan {
    let dir = save_dir_of(config);
    let desired = dir.join(desired_file_name(item, media_name));
    // 1) 已有完整文件？
    let mut candidates = vec![desired.clone(), dir.join(format!("tg_video_{}.mp4", item.msg_id))];
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if is_legacy_random_name(&p, item.msg_id) {
                candidates.push(p);
            }
        }
    }
    if !item.out_path.is_empty() {
        candidates.push(PathBuf::from(&item.out_path));
    }
    for c in &candidates {
        if file_len(c) == Some(total) {
            // 队列里记着的未完成任务指向它时，它也可能是预分配的未完成文件；
            // 只有本任务没进度记录、或它不是 out_path 本身，才算真完整。
            let is_own_partial = !item.out_path.is_empty()
                && c == &PathBuf::from(&item.out_path)
                && (!item.dl_ranges.is_empty() || item.downloaded < total);
            if !is_own_partial {
                return DlPlan::AlreadyExists(c.clone());
            }
        }
    }
    // 2) 最终路径：续传沿用已记的 out_path（旧随机名除外，迁移到原始名）
    let has_progress = !item.dl_ranges.is_empty() || item.downloaded > 0;
    let mut final_path = if !item.out_path.is_empty()
        && !is_legacy_random_name(std::path::Path::new(&item.out_path), item.msg_id)
    {
        PathBuf::from(&item.out_path)
    } else {
        desired
    };
    let mut part = part_path(&final_path);
    // 3) 旧未完成文件迁移成 .part：旧随机名文件、或旧版写在最终名上的半成品
    let legacy = if !item.out_path.is_empty() {
        Some(PathBuf::from(&item.out_path))
    } else {
        None
    };
    if file_len(&part).is_none() {
        if let Some(l) = &legacy {
            if l != &final_path && file_len(l).is_some() {
                let _ = std::fs::rename(l, &part);
            }
        }
    }
    if file_len(&part).is_none() && has_progress {
        if let Some(len) = file_len(&final_path) {
            if len != total {
                let _ = std::fs::rename(&final_path, &part);
            }
        }
    }
    // 4) 最终名被同名不同大小文件占着、本任务又没进度：换确定性后缀名
    if !has_progress && file_len(&part).is_none() {
        if let Some(len) = file_len(&final_path) {
            if len != total {
                let stem = final_path
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .unwrap_or("video")
                    .to_string();
                let ext = final_path
                    .extension()
                    .and_then(|x| x.to_str())
                    .unwrap_or("mp4")
                    .to_string();
                for n in 0..100 {
                    let name = if n == 0 {
                        format!("{stem}_{}.{ext}", item.msg_id)
                    } else {
                        format!("{stem}_{}_{n}.{ext}", item.msg_id)
                    };
                    let cand = dir.join(name);
                    match file_len(&cand) {
                        Some(l) if l == total => return DlPlan::AlreadyExists(cand),
                        None => {
                            final_path = cand;
                            part = part_path(&final_path);
                            break;
                        }
                        _ => continue,
                    }
                }
            }
        }
    }
    DlPlan::Download { final_path, part }
}

/// 完成校验（0.10.8）：每路都到区间末尾且字节账 == total，才算下完。
/// 只看字节数会被短块/重复计数骗过，预分配文件里的洞就是零填充坏文件。
fn verify_complete(ranges: &[(i64, i64)], next: &[i64], downloaded: u64, total: u64) -> bool {
    downloaded == total
        && next.len() == ranges.len()
        && ranges.iter().zip(next).all(|(&(_, e), &n)| n >= e)
}

const CHUNK: i64 = 512 * 1024; // grammers 默认块大小（MAX_CHUNK_SIZE），断点续传按块对齐

// ---------- 客户端 ----------

/// 客户端没起来就建一个（要 api_id / api_hash）。建好后 runner 一直跑着，
/// 把用户填的 TG 代理地址归一化成 grammers 要的 `socks5://…` 形式（0.9.2）。
///
/// - 空（或纯空白）→ `Ok(None)`，直连；
/// - `127.0.0.1:20170` → 自动补 `socks5://`；
/// - `socks5://127.0.0.1:20170`、带账号密码的 `socks5://user:pass@host:port` 原样通过；
/// - scheme 不是 socks5、缺端口、端口非法、host 为空 → 中文报错，
///   不把非法值传给 grammers 抛英文错。
fn normalize_proxy_url(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let rest = match raw.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("socks5") {
                return Err(format!(
                    "TG 代理只支持 socks5，填的是「{scheme}」：请改成 socks5://主机:端口，如 socks5://127.0.0.1:20170"
                ));
            }
            rest
        }
        None => raw,
    };
    // 账号密码部分（最后一个 @ 之前）原样保留，只校验主机:端口
    let hostport = match rest.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => rest,
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => {
            return Err(
                "TG 代理缺端口：请填 socks5://主机:端口，如 socks5://127.0.0.1:20170".to_string(),
            )
        }
    };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('/') {
        return Err(
            "TG 代理的主机不对：请填 socks5://主机:端口，如 socks5://127.0.0.1:20170".to_string(),
        );
    }
    match port.parse::<u16>() {
        Ok(0) | Err(_) => {
            return Err(format!(
                "TG 代理的端口「{port}」不对：端口要是 1–65535 的数字，如 socks5://127.0.0.1:20170"
            ));
        }
        Ok(_) => {}
    }
    Ok(Some(format!("socks5://{rest}")))
}

/// 连接类失败（被重置/超时/拒绝等）时给一句能照着做的中文提示（0.9.2）。
/// grammers 直连 TG 数据中心不走系统代理，直连被拦截时错误只有英文
/// 「Connection reset by peer (os error 54)」，用户无从下手。
fn conn_error_hint(err: &str) -> Option<&'static str> {
    let e = err.to_ascii_lowercase();
    const MARKS: [&str; 12] = [
        "connection reset",
        "os error 54",
        "timed out",
        "timeout",
        "os error 60",
        "connection refused",
        "os error 61",
        "broken pipe",
        "connection aborted",
        "network is unreachable",
        "failed to lookup",
        "dns error",
    ];
    if MARKS.iter().any(|m| e.contains(m)) {
        // 真机实测（2026-12-19）：HapFQ TUN 能抓到连接，但 MTProto 是纯 IP
        // 连接、没有域名可匹配，落到自定义规则的默认直连照样被重置。
        // 决定性路径是 TG 代理走 HapFQ 的 SOCKS 口，绕开 TUN 分流。
        Some("连接被重置/超时：Telegram 是纯 IP 连接，TUN 按域名分流时可能落到直连。请在上方 TG 代理填 socks5://127.0.0.1:20170（走 HapFQ 的 SOCKS 口）后重试；还不行就在 HapFQ 里换一个节点再试。")
    } else {
        None
    }
}

/// 给连接类错误信息缀上行动提示（非连接类原样返回）。
fn with_conn_hint(msg: String) -> String {
    match conn_error_hint(&msg) {
        Some(hint) => format!("{msg}。{hint}"),
        None => msg,
    }
}

///
/// 会话自动写进 ~/.hapcd/tg.session（SQLite），下次打开不用重新登录。
async fn ensure_client(shared: &Arc<Mutex<Shared>>) -> Result<Client, String> {
    {
        let s = shared.lock().await;
        if let Some(c) = &s.client {
            return Ok(c.clone());
        }
    }
    let (api_id, api_hash, proxy_raw) = {
        let s = shared.lock().await;
        (
            s.config.api_id.trim().to_string(),
            s.config.api_hash.trim().to_string(),
            s.config.proxy_url.clone(),
        )
    };
    if api_id.is_empty() || api_hash.is_empty() {
        return Err("先填 api_id 和 api_hash".to_string());
    }
    let api_id: i32 = api_id
        .parse()
        .map_err(|_| "api_id 不是数字，请检查".to_string())?;
    // 代理地址先归一化校验：非法就中文报错停在这里，不传给 grammers
    let proxy_url = normalize_proxy_url(&proxy_raw)?;
    let dir = tg_data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建数据目录失败：{e}"))?;
    let session = Arc::new(
        SqliteSession::open(session_path())
            .await
            .map_err(|e| format!("打不开会话文件：{e}"))?,
    );
    // grammers 直连不走系统代理；填了 TG 代理就把连接交给 SOCKS5（0.9.2）
    let params = ConnectionParams {
        proxy_url,
        ..Default::default()
    };
    let SenderPool { runner, handle, .. } =
        SenderPool::with_configuration(Arc::clone(&session), api_id, params);
    let client = Client::new(handle);
    tokio::spawn(runner.run());
    {
        let mut s = shared.lock().await;
        s.client = Some(client.clone());
        s.session = Some(session);
    }
    Ok(client)
}

async fn is_authorized(shared: &Arc<Mutex<Shared>>) -> bool {
    let client = match ensure_client(shared).await {
        Ok(c) => c,
        Err(_) => return false,
    };
    client.is_authorized().await.unwrap_or(false)
}


/// 1.0.19：为并行下载的其余路各建一个独立 SenderPool（独立 TCP 连接，
/// 共用同一会话/auth key）。单连接经 SOCKS 代理时 4 路请求挤一条流，
/// 速度被单流限住；多连接是官方客户端的常规做法。返回 (client, runner
/// 任务句柄)，下载结束 abort 句柄即断开。建不出来就少一路，不挡下载。
async fn make_extra_clients(
    shared: &Arc<Mutex<Shared>>,
    n: usize,
) -> Vec<(Client, tokio::task::JoinHandle<()>)> {
    let (session, api_id, proxy_raw) = {
        let s = shared.lock().await;
        (s.session.clone(), s.config.api_id.clone(), s.config.proxy_url.clone())
    };
    let (Some(session), Ok(api_id)) = (session, api_id.trim().parse::<i32>()) else {
        return Vec::new();
    };
    let Ok(proxy_url) = normalize_proxy_url(&proxy_raw) else {
        return Vec::new();
    };
    (0..n)
        .map(|_| {
            let params = ConnectionParams { proxy_url: proxy_url.clone(), ..Default::default() };
            let SenderPool { runner, handle, .. } =
                SenderPool::with_configuration(Arc::clone(&session), api_id, params);
            (Client::new(handle), tokio::spawn(runner.run()))
        })
        .collect()
}

/// FLOOD_WAIT_<秒> 解析（1.0.19）：限流不是失败，等够秒数重试同一块。
fn flood_wait_secs(err: &str) -> Option<u64> {
    let pos = err.find("FLOOD_WAIT_")? + "FLOOD_WAIT_".len();
    let digits: String = err[pos..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// 速度平滑（1.0.19）：指数滑动平均，避免 500ms 采样在 0 与峰值间跳。
fn smooth_speed(prev: f64, sample: f64) -> f64 {
    if prev <= 0.0 { sample } else { prev * 0.7 + sample * 0.3 }
}

// ---------- 下载 ----------

/// 下一项：按块循环写文件，中途可暂停/取消，断点续传从已有的部分文件大小开始。
/// 返回 Ok(()) = 下完了；Err(Paused) / Err(Cancelled) / Err(msg) = 停下了。
enum DlOutcome {
    Done,
    /// 保存目录已有完整文件，未重复下载
    AlreadyExists,
    Paused,
    Cancelled,
    Failed(String),
}

/// 并行下载的路数（1.0.19：4→8，且每路独立 MTProto 连接，见
/// make_extra_clients——此前 4 路共用一条连接，单 TCP 流经代理被限速，
/// 实测 1.11GB 只有约 1–3 MB/s）。仍只同时下 1 个视频，文件内并行。
const TG_DL_WORKERS: usize = 8;

/// 第 c 块的实际字节数（最后一块可能不足 512KB）。
fn chunk_len(c: i64, total: u64) -> u64 {
    let start = c as u64 * CHUNK as u64;
    if start >= total {
        0
    } else {
        (CHUNK as u64).min(total - start)
    }
}

/// 把 total_chunks 块尽量均分成 workers 路连续区间（每路 [start, end)）。
/// 块 c 是否在旧 dl_ranges 记录的已下区间内（续传迁移用）。
fn chunk_pre_done(old_ranges: &[(i64, i64)], old_next: &[u64], c: i64) -> bool {
    old_ranges.iter().zip(old_next).any(|(&(s, _), &n)| c >= s && c < n as i64)
}

fn split_ranges(total_chunks: i64, workers: usize) -> Vec<(i64, i64)> {
    let workers = workers.max(1) as i64;
    let mut ranges = Vec::with_capacity(workers as usize);
    let base = total_chunks / workers;
    let rem = total_chunks % workers;
    let mut cur = 0i64;
    for w in 0..workers {
        let n = base + if w < rem { 1 } else { 0 };
        ranges.push((cur, cur + n));
        cur += n;
    }
    ranges
}

async fn download_one(
    shared: &Arc<Mutex<Shared>>,
    item: &TgQueueItem,
    ev_tx: &StdSender<TgEvent>,
) -> DlOutcome {
    let client = match ensure_client(shared).await {
        Ok(c) => c,
        Err(e) => return DlOutcome::Failed(e),
    };
    let peer = {
        let s = shared.lock().await;
        s.peers.get(&item.group_id).copied()
    };
    let Some(peer) = peer else {
        return DlOutcome::Failed("这个群不在列表里，点一下“刷新群列表”再试".to_string());
    };
    let msgs = match client.get_messages_by_id(peer, &[item.msg_id as i32]).await {
        Ok(m) => m,
        Err(e) => return DlOutcome::Failed(format!("找消息失败：{e}")),
    };
    let Some(Some(msg)) = msgs.into_iter().next() else {
        return DlOutcome::Failed(format!("找不到消息 {}，可能已被删除", item.msg_id));
    };
    let Some(media) = msg.media() else {
        return DlOutcome::Failed("这条消息没有媒体文件".to_string());
    };
    let (total, media_name) = match &media {
        Media::Document(d) => (
            d.size().unwrap_or(item.size as usize) as u64,
            d.name().unwrap_or("").to_string(),
        ),
        // 只下视频（Document），其他媒体不会走到这里；真走到了就用队列里记的大小
        _ => (item.size, String::new()),
    };
    if total == 0 {
        return DlOutcome::Failed("这个视频大小是 0，下不了".to_string());
    }
    // 定最终名 + .part（0.10.8）：原始文件名保存、已有完整文件不重下、
    // 未完成只写 .part。out_path 记最终路径，界面标题/定位都指它。
    let cfg = shared.lock().await.config.clone();
    let (out_path, part) = match plan_download(&cfg, item, &media_name, total) {
        DlPlan::AlreadyExists(existing) => {
            let mut s = shared.lock().await;
            if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                it.out_path = existing.to_string_lossy().to_string();
                it.downloaded = total;
                it.total = total;
                if it.file_name.is_empty() {
                    it.file_name = media_name.clone();
                }
            }
            return DlOutcome::AlreadyExists;
        }
        DlPlan::Download { final_path, part } => (final_path, part),
    };
    {
        let mut s = shared.lock().await;
        if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
            it.out_path = out_path.to_string_lossy().to_string();
            if it.file_name.is_empty() {
                it.file_name = media_name.clone();
            }
        }
        s.save_queue();
    }
    let part_existed = file_len(&part).is_some();
    // ---- 分块：总块数按 512KB 切，分成 TG_DL_WORKERS 路连续区间 ----
    let total_chunks = ((total + CHUNK as u64 - 1) / CHUNK as u64).max(1) as i64;
    let workers = (TG_DL_WORKERS as i64).min(total_chunks).max(1) as usize;
    let ranges = split_ranges(total_chunks, workers);
    // ---- 每路的下一个块：优先用队列里存的 dl_ranges（断点续传）；
    // 没有就是旧的单线程数据，文件是连续前缀，已下块数 = 文件大小 / 512KB ----
    let mut next_chunks: Vec<i64> = Vec::with_capacity(workers);
    if !part_existed {
        // .part 不在，dl_ranges 记的进度没有文件支撑：全部重下。
        // 旧版预分配最终名后文件大小==total，按文件大小推进度会把洞当下完。
        for &(s, _) in &ranges {
            next_chunks.push(s);
        }
    } else if !item.dl_ranges.is_empty() {
        // 1.0.19 路数 4→8：旧 dl_ranges 按旧路数还原已下区间，
        // 新每路从区间内第一个未下块开始；已下块重下时不重复计数
        // （pre_done 标记，见下方计数）。同路数时退化为原行为。
        let old_ranges = split_ranges(total_chunks, item.dl_ranges.len());
        for (w, &(s, e)) in ranges.iter().enumerate() {
            let mut n = s;
            while n < e && chunk_pre_done(&old_ranges, &item.dl_ranges, n) {
                n += 1;
            }
            let _ = w;
            next_chunks.push(n);
        }
    } else {
        // 旧单线程数据：连续前缀长度以队列记的 downloaded 为准，不看文件大小
        // （预分配过的半成品文件大小是 total，看它等于宣布下完）。
        let done_chunks = ((item.downloaded as i64) / CHUNK).max(0);
        for &(s, e) in &ranges {
            next_chunks.push(done_chunks.clamp(s, e));
        }
    }
    // ---- 预分配文件到 total（稀疏文件），保留已有内容，洞以后由各路填 ----
    {
        let f = match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(&part)
        {
            Ok(f) => f,
            Err(e) => return DlOutcome::Failed(format!("打不开保存文件：{e}")),
        };
        if let Err(e) = f.set_len(total) {
            return DlOutcome::Failed(format!("预分配文件失败：{e}"));
        }
    }
    // 已下载字节数（从每路 next_chunk 推导，只算整块写完的）
    // 已下字节：按旧区间全量算（新区间内跳过的已下块也算），
    // 无旧记录时按新每路前缀算。
    let pre_done: Vec<bool> = if part_existed && !item.dl_ranges.is_empty() {
        let old_ranges = split_ranges(total_chunks, item.dl_ranges.len());
        (0..total_chunks).map(|c| chunk_pre_done(&old_ranges, &item.dl_ranges, c)).collect()
    } else {
        vec![false; total_chunks as usize]
    };
    let mut downloaded0: u64 = 0;
    if pre_done.iter().any(|&d| d) {
        for c in 0..total_chunks {
            if pre_done[c as usize] { downloaded0 += chunk_len(c, total); }
        }
    } else {
        for (w, &(s, _)) in ranges.iter().enumerate() {
            for c in s..next_chunks[w] {
                downloaded0 += chunk_len(c, total);
            }
        }
    }
    let pre_done = Arc::new(pre_done);
    let downloaded = Arc::new(std::sync::atomic::AtomicU64::new(downloaded0));
    // 每路的下一个块（各路写完一块就推进，暂停/续传都靠它）
    let next_shared = Arc::new(Mutex::new(next_chunks.clone()));
    let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let start_t = Instant::now();
    // ---- 进度上报：每 500ms 把各路进度汇总到队列项 + 发事件 ----
    let reporter = {
        let shared = Arc::clone(shared);
        let downloaded = Arc::clone(&downloaded);
        let next_shared = Arc::clone(&next_shared);
        let done_flag = Arc::clone(&done_flag);
        let ev_tx = ev_tx.clone();
        let msg_id = item.msg_id;
        tokio::spawn(async move {
            let last_t = Instant::now();
            let last_b = downloaded.load(std::sync::atomic::Ordering::Relaxed);
            let base_b = last_b;
            let mut smoothed = 0.0f64;
            // 1.0.19：5 秒滚动窗口——分块到达是突发式的（512KB 一块
            // 一块到），500ms 采样必然 0 与峰值交替；窗口内字节/时长
            // 再 EMA，显示才稳。
            let mut window: std::collections::VecDeque<(Instant, u64)> =
                std::collections::VecDeque::from([(last_t, last_b)]);
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let now = Instant::now();
                let cur = downloaded.load(std::sync::atomic::Ordering::Relaxed);
                window.push_back((now, cur));
                while window.len() > 2
                    && now.duration_since(window[0].0).as_secs_f64() > 5.0
                {
                    window.pop_front();
                }
                let (t0, b0) = window[0];
                let span = now.duration_since(t0).as_secs_f64();
                let sample = if span > 0.5 {
                    cur.saturating_sub(b0) as f64 / span
                } else {
                    0.0
                };
                smoothed = smooth_speed(smoothed, sample);
                let speed = smoothed;
                let elapsed = now.duration_since(start_t).as_secs_f64();
                let avg = if elapsed > 0.0 { cur.saturating_sub(base_b) as f64 / elapsed } else { 0.0 }; // 只算本次新增，续传已下部分不灌水
                let ranges_now = next_shared.lock().await.clone();
                {
                    let mut s = shared.lock().await;
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == msg_id) {
                        it.downloaded = cur;
                        it.total = total;
                        it.speed = speed;
                        it.avg = avg;
                        it.dl_ranges = ranges_now.iter().map(|&c| c as u64).collect();
                    }
                }
                let _ = ev_tx.send(TgEvent::Progress {
                    msg_id,
                    downloaded: cur,
                    total,
                    speed,
                    avg,
                    status: "下载中".to_string(),
                });
            }
        })
    };
    // ---- 开 workers 路并行下：每路一个 iter_download，从自己的 next_chunk 开始 ----
    // 1.0.19：其余路用独立连接（extra），建不出来回退主连接。
    let mut extra = make_extra_clients(shared, workers.saturating_sub(1)).await;
    let mut runner_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let (_s, e) = ranges[w];
        let start_chunk = next_chunks[w];
        let (client_w, is_extra) = if w == 0 || extra.is_empty() {
            (client.clone(), false)
        } else {
            let (c, rh) = extra.remove(0);
            runner_handles.push(rh);
            (c, true)
        };
        let main_client = client.clone();
        let pre_done_w = Arc::clone(&pre_done);
        let media_w = media.clone();
        let shared_w = Arc::clone(shared);
        let downloaded_w = Arc::clone(&downloaded);
        let next_shared_w = Arc::clone(&next_shared);
        let out_w = part.clone();
        let msg_id = item.msg_id;
        handles.push(tokio::spawn(async move {
            use tokio::io::{AsyncSeekExt, AsyncWriteExt};
            if start_chunk >= e {
                return DlOutcome::Done;
            }
            let mut file = match tokio::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .open(&out_w)
                .await
            {
                Ok(f) => f,
                Err(e) => return DlOutcome::Failed(format!("打不开保存文件：{e}")),
            };
            let mut cur_client = client_w;
            let mut fell_back = !is_extra;
            let mut iter = cur_client
                .iter_download(&media_w)
                .chunk_size(CHUNK as i32)
                .skip_chunks(start_chunk as i32);
            let mut idx = start_chunk;
            loop {
                // 每块都看一眼暂停/取消（块是 512KB，暂停几乎立刻生效）
                let (paused, cancelled) = {
                    let s = shared_w.lock().await;
                    match s.queue.iter().find(|i| i.msg_id == msg_id) {
                        Some(i) => (i.paused, i.status == "已取消"),
                        None => (false, true),
                    }
                };
                if cancelled {
                    return DlOutcome::Cancelled;
                }
                if paused {
                    return DlOutcome::Paused;
                }
                if idx >= e {
                    return DlOutcome::Done;
                }
                match iter.next().await {
                    Ok(Some(chunk)) => {
                        // 块长必须与该块应有字节数一致，短块会留零填充洞（0.10.8）
                        if chunk.len() as u64 != chunk_len(idx, total) {
                            return DlOutcome::Failed(format!(
                                "下载不完整：第 {idx} 块只有 {} 字节（应 {}）",
                                chunk.len(),
                                chunk_len(idx, total)
                            ));
                        }
                        let offset = idx as u64 * CHUNK as u64;
                        if let Err(e) = file.seek(std::io::SeekFrom::Start(offset)).await {
                            return DlOutcome::Failed(format!("定位文件失败：{e}"));
                        }
                        if let Err(e) = file.write_all(&chunk).await {
                            return DlOutcome::Failed(format!("写文件失败：{e}"));
                        }
                        if !pre_done_w.get(idx as usize).copied().unwrap_or(false) {
                            downloaded_w
                                .fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        }
                        idx += 1;
                        {
                            let mut n = next_shared_w.lock().await;
                            n[w] = idx;
                        }
                    }
                    Ok(None) => {
                        // 流提前结束了：这一路剩下的块下不到
                        if idx < e {
                            return DlOutcome::Failed(format!(
                                "下载不完整：{}/{}",
                                downloaded_w.load(std::sync::atomic::Ordering::Relaxed),
                                total
                            ));
                        }
                        return DlOutcome::Done;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Some(secs) = flood_wait_secs(&msg) {
                            // 限流：等够秒数（封顶 120s）重试同一块
                            tokio::time::sleep(std::time::Duration::from_secs(secs.min(120) + 1)).await;
                            iter = cur_client.iter_download(&media_w)
                                .chunk_size(CHUNK as i32).skip_chunks(idx as i32);
                            continue;
                        }
                        if !fell_back {
                            // 独立连接失败：回退主连接重试当前块一次
                            fell_back = true;
                            cur_client = main_client.clone();
                            iter = cur_client.iter_download(&media_w)
                                .chunk_size(CHUNK as i32).skip_chunks(idx as i32);
                            continue;
                        }
                        return DlOutcome::Failed(format!("下载失败：{e}"));
                    }
                }
            }
        }));
    }
    // 等各路都停下，汇总结果：失败 > 取消 > 暂停 > 完成
    let mut outcome = DlOutcome::Done;
    for h in handles {
        match h.await {
            Ok(DlOutcome::Done) | Ok(DlOutcome::AlreadyExists) => {}
            Ok(DlOutcome::Paused) => {
                if !matches!(outcome, DlOutcome::Failed(_) | DlOutcome::Cancelled) {
                    outcome = DlOutcome::Paused;
                }
            }
            Ok(DlOutcome::Cancelled) => {
                if !matches!(outcome, DlOutcome::Failed(_)) {
                    outcome = DlOutcome::Cancelled;
                }
            }
            Ok(DlOutcome::Failed(e)) => outcome = DlOutcome::Failed(e),
            Err(e) => outcome = DlOutcome::Failed(format!("下载任务出错：{e}")),
        }
    }
    for rh in runner_handles { rh.abort(); }
    done_flag.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = reporter.await;
    // 把各路最后的进度写回队列项（暂停/失败后靠它续传）
    {
        let final_next = next_shared.lock().await.clone();
        let final_dl = downloaded.load(std::sync::atomic::Ordering::Relaxed);
        let mut s = shared.lock().await;
        if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
            it.downloaded = final_dl;
            it.total = total;
            it.dl_ranges = final_next.iter().map(|&c| c as u64).collect();
        }
    }
    let final_dl = downloaded.load(std::sync::atomic::Ordering::Relaxed);
    match &outcome {
        DlOutcome::Done => {
            let final_next = next_shared.lock().await.clone();
            if !verify_complete(&ranges, &final_next, final_dl, total)
                || file_len(&part) != Some(total)
            {
                return DlOutcome::Failed(format!(
                    "下载不完整：{final_dl}/{total}，保留 .part 可重试续传"
                ));
            }
            // 校验通过才把 .part 改名成最终名（0.10.8）
            if let Ok(f) = std::fs::File::open(&part) {
                let _ = f.sync_all();
            }
            if file_len(&out_path) == Some(total) {
                let _ = std::fs::remove_file(&part);
                return DlOutcome::AlreadyExists;
            }
            match std::fs::rename(&part, &out_path) {
                Ok(()) => DlOutcome::Done,
                Err(e) => DlOutcome::Failed(format!("改名保存文件失败：{e}（.part 还在，可重试）")),
            }
        }
        DlOutcome::Paused => DlOutcome::Paused,
        DlOutcome::Cancelled => DlOutcome::Cancelled,
        DlOutcome::Failed(e) => DlOutcome::Failed(e.clone()),
        DlOutcome::AlreadyExists => DlOutcome::AlreadyExists,
    }
}

/// 队列泵：按顺序下一个，失败的停在原地等重试，不堵后面的手动操作。
async fn pump_queue(shared: Arc<Mutex<Shared>>) {
    loop {
        let item = {
            let s = shared.lock().await;
            s.queue.iter().find(|i| i.status == "等待中").cloned()
        };
        let Some(item) = item else {
            break;
        };
        {
            let mut s = shared.lock().await;
            if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                it.status = "下载中".to_string();
                it.paused = false;
                it.error.clear();
            }
            s.dl_active = Some(item.msg_id);
            s.emit_queue();
        }
        let ev_tx = shared.lock().await.ev_tx.clone();
        let outcome = download_one(&shared, &item, &ev_tx).await;
        {
            let mut s = shared.lock().await;
            match outcome {
                DlOutcome::AlreadyExists => {
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                        it.status = "已完成".to_string();
                        it.downloaded = it.total.max(it.downloaded);
                        it.error = "文件已存在，未重复下载".to_string();
                        it.finish_time =
                            Some(chrono::Local::now().format("%H:%M").to_string());
                    }
                }
                DlOutcome::Done => {
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                        it.status = "已完成".to_string();
                        it.downloaded = it.total.max(it.downloaded);
                        it.finish_time = Some(
                            chrono::Local::now().format("%H:%M").to_string(),
                        );
                    }
                    let total = s
                        .queue
                        .iter()
                        .find(|i| i.msg_id == item.msg_id)
                        .map(|i| i.total)
                        .unwrap_or(0);
                    let downloaded = s
                        .queue
                        .iter()
                        .find(|i| i.msg_id == item.msg_id)
                        .map(|i| i.downloaded)
                        .unwrap_or(0);
                    let _ = ev_tx.send(TgEvent::Progress {
                        msg_id: item.msg_id,
                        downloaded,
                        total,
                        speed: 0.0,
                        avg: 0.0,
                        status: "已完成".to_string(),
                    });
                }
                DlOutcome::Paused => {
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                        it.status = "已暂停".to_string();
                        it.paused = true;
                    }
                }
                DlOutcome::Cancelled => {
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                        it.status = "已取消".to_string();
                        if !it.out_path.is_empty() {
                            // 只删未完成的 .part，绝不删已完整的最终文件（0.10.8）
                            let _ = std::fs::remove_file(part_path(std::path::Path::new(
                                &it.out_path,
                            )));
                        }
                        it.downloaded = 0;
                        it.out_path = String::new();
                        it.dl_ranges.clear();
                    }
                }
                DlOutcome::Failed(e) => {
                    if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == item.msg_id) {
                        it.status = "失败".to_string();
                        it.error = e.chars().take(200).collect();
                    }
                }
            }
            s.dl_active = None;
            s.save_queue();
            s.emit_queue();
        }
    }
    let mut s = shared.lock().await;
    s.dl_running = false;
    s.dl_active = None;
    s.save_queue();
    s.emit_queue();
}

async fn maybe_start_pump(shared: &Arc<Mutex<Shared>>) {
    let mut s = shared.lock().await;
    if s.dl_running {
        return;
    }
    if s.client.is_none() {
        return;
    }
    if !s.queue.iter().any(|i| i.status == "等待中") {
        return;
    }
    s.dl_running = true;
    let shared2 = Arc::clone(shared);
    tokio::spawn(async move {
        pump_queue(shared2).await;
    });
}

// ---------- 命令处理 ----------

async fn handle_command(shared: &Arc<Mutex<Shared>>, req: Value) {
    let cmd = req["cmd"].as_str().unwrap_or("").to_string();
    let ev_tx = shared.lock().await.ev_tx.clone();
    let emit_err = |op: &str, e: String| {
        let _ = ev_tx.send(TgEvent::Error {
            op: op.to_string(),
            message: e,
        });
    };
    match cmd.as_str() {
        "status" => {
            let ok = is_authorized(shared).await;
            let s = shared.lock().await;
            s.emit_status();
            s.emit(TgEvent::Authorized(ok));
            s.emit_queue();
        }
        "save_config" => {
            let mut s = shared.lock().await;
            // 先记下旧的 api_id / api_hash / 代理：下面只在它们真换了时才断开客户端
            let old_api_id = s.config.api_id.clone();
            let old_api_hash = s.config.api_hash.clone();
            let old_proxy = s.config.proxy_url.clone();
            if let Some(v) = req.get("api_id").and_then(|v| v.as_str()) {
                s.config.api_id = v.to_string();
            }
            if let Some(v) = req.get("api_hash").and_then(|v| v.as_str()) {
                s.config.api_hash = v.to_string();
            }
            if let Some(v) = req.get("phone").and_then(|v| v.as_str()) {
                s.config.phone = v.to_string();
            }
            if let Some(v) = req.get("save_dir").and_then(|v| v.as_str()) {
                s.config.save_dir = v.to_string();
            }
            if let Some(b) = req.get("remember_session").and_then(|v| v.as_bool()) {
                s.config.remember_session = b;
            }
            if let Some(v) = req.get("proxy_url").and_then(|v| v.as_str()) {
                s.config.proxy_url = v.trim().to_string();
            }
            s.config.save();
            // 只有 api_id / api_hash / 代理真换了，才断开旧客户端、丢掉登录流程的
            // token。代理换了旧连接还走旧代理，必须重建；不换就留着——登录按钮是
            // 先 save_config 再 sign_in，无条件清空会把刚拿到的 LoginToken 丢掉，
            // 登录就报“请先点发送验证码”（0.11.1 的 bug）。
            if s.config.api_id != old_api_id
                || s.config.api_hash != old_api_hash
                || s.config.proxy_url != old_proxy
            {
                s.client = None;
                s.login_token = None;
                s.password_token = None;
            }
            // 代理填错了当场中文报错（值照存，ensure_client 会再拦一道，
            // 后面的 send_code/sign_in 不会拿着非法代理去连）
            match normalize_proxy_url(&s.config.proxy_url) {
                Ok(_) => s.emit(TgEvent::Ok),
                Err(msg) => emit_err("save_config", msg),
            }
        }
        "send_code" => {
            let phone = req["phone"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            if phone.is_empty() {
                emit_err("send_code", "先填手机号".to_string());
                return;
            }
            {
                let mut s = shared.lock().await;
                s.config.phone = phone.clone();
                s.config.save();
            }
            let client = match ensure_client(shared).await {
                Ok(c) => c,
                Err(e) => {
                    emit_err("send_code", e);
                    return;
                }
            };
            if client.is_authorized().await.unwrap_or(false) {
                let _ = ev_tx.send(TgEvent::SignedIn(true));
                return;
            }
            let api_hash = shared.lock().await.config.api_hash.clone();
            match client.request_login_code(&phone, &api_hash).await {
                Ok(token) => {
                    let mut s = shared.lock().await;
                    s.login_token = Some(token);
                    let _ = ev_tx.send(TgEvent::CodeSent);
                }
                Err(e) => emit_err("send_code", with_conn_hint(format!("发验证码失败：{e}"))),
            }
        }
        "sign_in" => {
            let phone = req["phone"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            let code = req["code"].as_str().unwrap_or("").trim().to_string();
            let password = req["password"].as_str().unwrap_or("").to_string();
            if phone.is_empty() || code.is_empty() {
                emit_err("sign_in", "先填手机号和验证码".to_string());
                return;
            }
            let client = match ensure_client(shared).await {
                Ok(c) => c,
                Err(e) => {
                    emit_err("sign_in", e);
                    return;
                }
            };
            // 已经有两步验证的 token 且这次带了密码：直接走 check_password
            if !password.is_empty() {
                let token = {
                    let mut s = shared.lock().await;
                    s.password_token.take()
                };
                if let Some(token) = token {
                    match client.check_password(token, password.as_bytes()).await {
                        Ok(_) => {
                            let _ = ev_tx.send(TgEvent::SignedIn(true));
                        }
                        Err(SignInError::InvalidPassword(t)) => {
                            let mut s = shared.lock().await;
                            s.password_token = Some(t);
                            let _ = ev_tx.send(TgEvent::NeedPassword);
                        }
                        Err(e) => emit_err("sign_in", with_conn_hint(format!("登录失败：{e}"))),
                    }
                    return;
                }
            }
            // LoginToken 不能 Clone：一次加锁直接 take（用完即弃，失败了
            // 要重新发码，这跟 Telegram 的流程一致）。旧写法先查 is_some
            // 再二次加锁 take，两步之间 token 被清掉就会 unwrap panic。
            let login_token = {
                let mut s = shared.lock().await;
                s.login_token.take()
            };
            let Some(login_token) = login_token else {
                emit_err("sign_in", "请先点“发送验证码”".to_string());
                return;
            };
            match client.sign_in(&login_token, &code).await {
                Ok(_) => {
                    let _ = ev_tx.send(TgEvent::SignedIn(true));
                }
                Err(SignInError::PasswordRequired(t)) => {
                    let mut s = shared.lock().await;
                    s.password_token = Some(t);
                    let _ = ev_tx.send(TgEvent::NeedPassword);
                }
                Err(SignInError::InvalidCode) => {
                    emit_err("sign_in", "验证码不对，再试一次".to_string());
                }
                Err(SignInError::SignUpRequired) => {
                    emit_err(
                        "sign_in",
                        "这个手机号还没注册 Telegram，请先在官方 App 里注册".to_string(),
                    );
                }
                Err(e) => emit_err("sign_in", with_conn_hint(format!("登录失败：{e}"))),
            }
        }
        "logout" => {
            let client = {
                let s = shared.lock().await;
                s.client.clone()
            };
            if let Some(c) = client {
                let _ = c.sign_out().await;
            }
            {
                let mut s = shared.lock().await;
                s.client = None;
                s.login_token = None;
                s.password_token = None;
                if !s.config.remember_session {
                    let _ = std::fs::remove_file(session_path());
                }
            }
            let _ = ev_tx.send(TgEvent::SignedIn(false));
        }
        "list_dialogs" => {
            let client = match ensure_client(shared).await {
                Ok(c) => c,
                Err(e) => {
                    emit_err("list_dialogs", e);
                    return;
                }
            };
            if !client.is_authorized().await.unwrap_or(false) {
                emit_err("list_dialogs", "未登录，请先登录".to_string());
                return;
            }
            let mut dialogs = client.iter_dialogs();
            let mut out: Vec<TgDialog> = Vec::new();
            let mut peers: HashMap<i64, PeerRef> = HashMap::new();
            loop {
                match dialogs.next().await {
                    Ok(Some(d)) => {
                        let peer = d.peer();
                        let is_groupish = matches!(
                            peer,
                            grammers_client::peer::Peer::Group(_)
                                | grammers_client::peer::Peer::Channel(_)
                                | grammers_client::peer::Peer::Community(_)
                        );
                        if !is_groupish {
                            continue;
                        }
                        let id = peer.id().bare_id_unchecked();
                        let name = peer.name().unwrap_or("?").to_string();
                        peers.insert(id, d.peer_ref());
                        out.push(TgDialog { id, name });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        emit_err("list_dialogs", format!("拉群列表失败：{e}"));
                        return;
                    }
                }
            }
            {
                let mut s = shared.lock().await;
                s.peers = peers;
            }
            let _ = ev_tx.send(TgEvent::Dialogs(out));
        }
        "list_videos" => {
            let group_id = req["group_id"].as_i64().unwrap_or(0);
            let client = match ensure_client(shared).await {
                Ok(c) => c,
                Err(e) => {
                    emit_err("list_videos", e);
                    return;
                }
            };
            let peer = {
                let s = shared.lock().await;
                s.peers.get(&group_id).copied()
            };
            let Some(peer) = peer else {
                emit_err("list_videos", "这个群不在列表里，点一下“刷新群列表”再试".to_string());
                return;
            };
            let mut msgs = client.iter_messages(peer).limit(500);
            let mut out: Vec<TgVideo> = Vec::new();
            loop {
                match msgs.next().await {
                    Ok(Some(m)) => {
                        let Some(media) = m.media() else {
                            continue;
                        };
                        let (size, is_video) = match &media {
                            Media::Document(d) => {
                                (d.size().unwrap_or(0) as u64, is_video_document(d))
                            }
                            _ => continue,
                        };
                        if size <= 5 * 1024 * 1024 || !is_video {
                            continue;
                        }
                        let name = match &media {
                            Media::Document(d) => d.name().unwrap_or("").to_string(),
                            _ => String::new(),
                        };
                        out.push(TgVideo {
                            msg_id: m.id() as i64,
                            group_id,
                            date: fmt_tg_date(m.date()),
                            size,
                            text: video_display_text(m.text(), &name),
                            file_name: name,
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        emit_err("list_videos", format!("拉视频列表失败：{e}"));
                        return;
                    }
                }
            }
            out.sort_by(|a, b| b.size.cmp(&a.size));
            let _ = ev_tx.send(TgEvent::Videos {
                group_id,
                videos: out,
            });
        }
        "queue_add_link" => {
            // 0.9.0：t.me 链接直加队列（命令面板 tg 动词 / 粘贴链接）。
            // 支持 t.me/<用户名>/<消息id> 与 t.me/c/<内部id>/<消息id>。
            let url = req["url"].as_str().unwrap_or("").trim().to_string();
            let client = match ensure_client(shared).await {
                Ok(c) => c,
                Err(e) => {
                    emit_err("queue_add_link", e);
                    return;
                }
            };
            if !client.is_authorized().await.unwrap_or(false) {
                emit_err("queue_add_link", "未登录，请先登录".to_string());
                return;
            }
            let (peer_ref, group_id, msg_id) = match parse_tg_link(&url) {
                Some(TgLink::Internal(internal, msg_id)) => {
                    let peer = {
                        let s = shared.lock().await;
                        s.peers.get(&internal).copied()
                    };
                    match peer {
                        Some(p) => (p, internal, msg_id),
                        None => {
                            emit_err(
                                "queue_add_link",
                                "这个频道不在列表里，点一下“刷新群列表”再试".to_string(),
                            );
                            return;
                        }
                    }
                }
                Some(TgLink::Username(username, msg_id)) => {
                    match client.resolve_username(&username).await {
                        Ok(Some(peer)) => {
                            let gid = peer.id().bare_id_unchecked();
                            match peer.to_ref().await {
                                Ok(Some(r)) => (r, gid, msg_id),
                                _ => {
                                    emit_err("queue_add_link", "解析频道失败".to_string());
                                    return;
                                }
                            }
                        }
                        Ok(None) => {
                            emit_err("queue_add_link", format!("找不到频道 {username}"));
                            return;
                        }
                        Err(e) => {
                            emit_err("queue_add_link", format!("解析链接失败：{e}"));
                            return;
                        }
                    }
                }
                None => {
                    emit_err("queue_add_link", format!("认不出这个链接：{url}"));
                    return;
                }
            };
            let msgs = match client.get_messages_by_id(peer_ref, &[msg_id as i32]).await {
                Ok(m) => m,
                Err(e) => {
                    emit_err("queue_add_link", format!("找消息失败：{e}"));
                    return;
                }
            };
            let Some(Some(msg)) = msgs.into_iter().next() else {
                emit_err("queue_add_link", format!("找不到消息 {msg_id}，可能已被删除"));
                return;
            };
            let Some(media) = msg.media() else {
                emit_err("queue_add_link", "这条消息没有媒体文件".to_string());
                return;
            };
            let (size, is_video, name) = match &media {
                Media::Document(d) => (
                    d.size().unwrap_or(0) as u64,
                    is_video_document(d),
                    d.name().unwrap_or("").to_string(),
                ),
                _ => (0, false, String::new()),
            };
            if !is_video || size == 0 {
                emit_err("queue_add_link", "这条消息不是可下载的视频".to_string());
                return;
            }
            {
                let mut s = shared.lock().await;
                s.peers.insert(group_id, peer_ref);
                if s.queue.iter().any(|i| i.msg_id == msg_id && i.group_id == group_id) {
                    emit_err("queue_add_link", "这个视频已在队列里".to_string());
                    return;
                }
                s.queue.push(TgQueueItem {
                    msg_id,
                    group_id,
                    size,
                    text: video_display_text(msg.text(), &name),
                    file_name: name,
                    date: fmt_tg_date(msg.date()),
                    status: "等待中".to_string(),
                    downloaded: 0,
                    total: size,
                    speed: 0.0,
                    avg: 0.0,
                    out_path: String::new(),
                    finish_time: None,
                    error: String::new(),
                    paused: false,
                    dl_ranges: Vec::new(),
                });
                s.save_queue();
                s.emit_queue();
            }
            maybe_start_pump(shared).await;
            let _ = ev_tx.send(TgEvent::Ok);
        }
        "queue_add" => {
            {
                let mut s = shared.lock().await;
                // 按 (group_id, msg_id) 去重：同一视频重复加入不产生第二份（0.10.8）
                let mut have: std::collections::HashSet<(i64, i64)> =
                    s.queue.iter().map(|i| (i.group_id, i.msg_id)).collect();
                if let Some(videos) = req["videos"].as_array() {
                    for v in videos {
                        let Some(msg_id) = v["msg_id"].as_i64() else {
                            continue;
                        };
                        let gid = v["group_id"].as_i64().unwrap_or(0);
                        if !have.insert((gid, msg_id)) {
                            continue;
                        }
                        let size = v["size"].as_u64().unwrap_or(0);
                        s.queue.push(TgQueueItem {
                            msg_id,
                            group_id: gid,
                            size,
                            text: v["text"].as_str().unwrap_or("").to_string(),
                            file_name: v["file_name"].as_str().unwrap_or("").to_string(),
                            date: v["date"].as_str().unwrap_or("").to_string(),
                            status: "等待中".to_string(),
                            downloaded: 0,
                            total: size,
                            speed: 0.0,
                            avg: 0.0,
                            out_path: String::new(),
                            finish_time: None,
                            error: String::new(),
                            paused: false,
                            dl_ranges: Vec::new(),
                        });
                    }
                }
                s.save_queue();
                s.emit_queue();
            }
            let _ = ev_tx.send(TgEvent::Ok);
        }
        "queue_start" => {
            maybe_start_pump(shared).await;
            let _ = ev_tx.send(TgEvent::Ok);
        }
        "queue_pause" => {
            let msg_id = req["msg_id"].as_i64().unwrap_or(0);
            let mut s = shared.lock().await;
            if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == msg_id) {
                it.paused = true;
                if it.status == "等待中" {
                    it.status = "已暂停".to_string();
                }
            }
            s.save_queue();
            s.emit_queue();
        }
        "queue_resume" | "queue_retry" => {
            let msg_id = req["msg_id"].as_i64().unwrap_or(0);
            {
                let mut s = shared.lock().await;
                if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == msg_id) {
                    it.paused = false;
                    if it.status == "已暂停" || it.status == "失败" {
                        it.status = "等待中".to_string();
                        it.error.clear();
                    }
                }
                s.save_queue();
                s.emit_queue();
            }
            maybe_start_pump(shared).await;
        }
        "queue_remove" => {
            let msg_id = req["msg_id"].as_i64().unwrap_or(0);
            let is_active = {
                let s = shared.lock().await;
                s.dl_active == Some(msg_id)
            };
            let mut s = shared.lock().await;
            if is_active {
                // 正在下载：先标记取消，让下载循环自己停下来删部分文件
                if let Some(it) = s.queue.iter_mut().find(|i| i.msg_id == msg_id) {
                    it.status = "已取消".to_string();
                }
            } else {
                s.queue.retain(|i| i.msg_id != msg_id);
            }
            s.save_queue();
            s.emit_queue();
        }
        "queue_clear_completed" => {
            let mut s = shared.lock().await;
            s.queue.retain(|i| i.status != "已完成");
            s.save_queue();
            s.emit_queue();
        }
        "queue_move" => {
            let msg_id = req["msg_id"].as_i64().unwrap_or(0);
            let dir = req["dir"].as_i64().unwrap_or(-1);
            let mut s = shared.lock().await;
            if let Some(idx) = s.queue.iter().position(|i| i.msg_id == msg_id) {
                let j = idx as i64 + dir;
                if j >= 0 && (j as usize) < s.queue.len() {
                    s.queue.swap(idx, j as usize);
                }
            }
            s.save_queue();
            s.emit_queue();
        }
        "set_save_dir" => {
            let mut s = shared.lock().await;
            if let Some(v) = req["save_dir"].as_str() {
                s.config.save_dir = v.to_string();
                s.config.save();
            }
            let _ = ev_tx.send(TgEvent::Ok);
        }
        "shutdown" => {
            // 命令循环退出，worker 线程随之结束；客户端 drop 时会话自动同步
        }
        _ => {
            emit_err(&cmd, format!("未知命令：{cmd}"));
        }
    }
}

async fn worker_main(
    mut cmd_rx: TokioMpsc::UnboundedReceiver<Value>,
    ev_tx: StdSender<TgEvent>,
) {
    let shared = Arc::new(Mutex::new(Shared {
        ev_tx: ev_tx.clone(),
        config: TgConfig::load(),
        client: None,
            session: None,
        login_token: None,
        password_token: None,
        peers: HashMap::new(),
        queue: Vec::new(),
        dl_running: false,
        dl_active: None,
    }));
    {
        let mut s = shared.lock().await;
        s.load_queue();
        // 桌面版 Python 程序留下的未完成任务，第一次打开就搬进来接着下
        if s.import_py_queue() > 0 {
            s.save_queue();
        }
    }
    let _ = ev_tx.send(TgEvent::Ready);
    while let Some(cmd) = cmd_rx.recv().await {
        if cmd["cmd"].as_str() == Some("shutdown") {
            break;
        }
        handle_command(&shared, cmd).await;
    }
}

// ---------- 对 GUI 的接口（跟原来 Python 桥那版同一套，GUI 不用改） ----------

pub struct TelegramBridge {
    cmd_tx: Option<TokioMpsc::UnboundedSender<Value>>,
    rx: Receiver<TgEvent>,
    /// 桥没起来时的原因。纯 Rust 版没有外部依赖，正常是 None。
    pub start_error: Option<String>,
}

impl TelegramBridge {
    /// 启动 Telegram 工作线程（懒启动：第一次打开 Telegram 页时调一次）。
    /// 失败也不 panic，只把原因记在 start_error 里，界面显示出来。
    pub fn start() -> Self {
        let (cmd_tx, cmd_rx) = TokioMpsc::unbounded_channel::<Value>();
        let (ev_tx, ev_rx) = channel::<TgEvent>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build();
            match rt {
                Ok(rt) => {
                    rt.block_on(worker_main(cmd_rx, ev_tx));
                }
                Err(e) => {
                    let _ = ev_tx.send(TgEvent::Fatal(format!(
                        "启动 Telegram 线程失败：{e}"
                    )));
                }
            }
        });
        Self {
            cmd_tx: Some(cmd_tx),
            rx: ev_rx,
            start_error: None,
        }
    }

    /// 桥还在不在（工作线程活着）。目前只有测试用，留着给以后查状态。
    #[allow(dead_code)]
    pub fn running(&self) -> bool {
        self.cmd_tx.is_some()
    }

    /// 发一个命令给工作线程（JSON 一行，内部直接走 channel，不经过子进程）。
    pub fn send(&mut self, cmd: Value) {
        if let Some(tx) = self.cmd_tx.as_ref() {
            let _ = tx.send(cmd);
        }
    }

    /// 把工作线程这帧发来的事件全取出来（非阻塞）。
    pub fn poll(&self) -> Vec<TgEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// 停掉工作线程（退出时调）。
    pub fn stop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(serde_json::json!({"cmd": "shutdown"}));
        }
    }
}

impl Drop for TelegramBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;


    fn test_item(msg_id: i64) -> TgQueueItem {
        TgQueueItem {
            msg_id, group_id: 1, size: 1000, text: String::new(),
            file_name: String::new(), date: String::new(),
            status: "等待中".into(), downloaded: 0, total: 1000,
            speed: 0.0, avg: 0.0, out_path: String::new(),
            finish_time: None, error: String::new(), paused: false,
            dl_ranges: Vec::new(),
        }
    }
    fn test_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hapcd_tgplan_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn cfg_in(dir: &PathBuf) -> TgConfig {
        TgConfig { save_dir: dir.to_string_lossy().to_string(), ..Default::default() }
    }

    #[test]
    fn desired_name_uses_original_no_random() {
        let it = test_item(14989);
        assert_eq!(desired_file_name(&it, "欧阳克.MP4"), "欧阳克.MP4");
        assert_eq!(desired_file_name(&it, ""), "tg_video_14989.mp4");
        assert_eq!(desired_file_name(&it, "a/b:c.mp4"), "a_b_c.mp4");
    }

    #[test]
    fn plan_existing_complete_skips_redownload() {
        // 用户实况：桌面已有旧随机名完整文件，再下同一条不应产生第二份
        let dir = test_dir("exists");
        std::fs::write(dir.join("tg_video_14989_666iii.mp4"), vec![0u8; 1000]).unwrap();
        let it = test_item(14989);
        match plan_download(&cfg_in(&dir), &it, "欧阳克.MP4", 1000) {
            DlPlan::AlreadyExists(p) => {
                assert!(p.ends_with("tg_video_14989_666iii.mp4"), "{p:?}")
            }
            _ => panic!("应识别已有完整文件"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plan_legacy_partial_migrates_to_part() {
        let dir = test_dir("legacy");
        let legacy = dir.join("tg_video_14975_mmmyyy.mp4");
        std::fs::write(&legacy, vec![0u8; 1000]).unwrap(); // 预分配全大小半成品
        let mut it = test_item(14975);
        it.out_path = legacy.to_string_lossy().to_string();
        it.downloaded = 100; // 只下了 100，文件大小是预分配的
        it.dl_ranges = vec![0, 0, 0, 0];
        match plan_download(&cfg_in(&dir), &it, "片子.mp4", 1000) {
            DlPlan::Download { final_path, part } => {
                assert!(final_path.ends_with("片子.mp4"), "{final_path:?}");
                assert!(part.ends_with("片子.mp4.part"), "{part:?}");
                assert!(part.exists() && !legacy.exists(), "旧半成品应迁移成 .part");
            }
            _ => panic!("半成品不能当已完成"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plan_name_collision_never_overwrites() {
        let dir = test_dir("collision");
        std::fs::write(dir.join("欧阳克.MP4"), vec![0u8; 500]).unwrap(); // 别人的同名文件
        let it = test_item(14989);
        match plan_download(&cfg_in(&dir), &it, "欧阳克.MP4", 1000) {
            DlPlan::Download { final_path, .. } => {
                assert!(final_path.ends_with("欧阳克_14989.MP4"), "{final_path:?}")
            }
            _ => panic!("同名不同大小不能算已存在"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_complete_requires_all_ranges() {
        let ranges = vec![(0, 10), (10, 20)];
        assert!(verify_complete(&ranges, &[10, 20], 1000, 1000));
        assert!(!verify_complete(&ranges, &[10, 19], 1000, 1000), "一路没到尾有洞");
        assert!(!verify_complete(&ranges, &[10, 20], 999, 1000));
    }

    #[test]
    fn bridge_status_roundtrip() {
        // 纯 Rust 版：桥起来、回 ready，status 命令能拿到 authorized 事件。
        // 没有配 api_id/api_hash 时应为未登录（false），不能卡住。
        let mut b = TelegramBridge::start();
        assert!(b.start_error.is_none());
        assert!(b.running());
        b.send(serde_json::json!({"cmd": "status"}));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut saw_authorized = false;
        while std::time::Instant::now() < deadline {
            for ev in b.poll() {
                if let TgEvent::Authorized(_) = ev {
                    saw_authorized = true;
                }
            }
            if saw_authorized {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(saw_authorized, "Telegram 工作线程没有回 authorized 事件");
        b.stop();
    }

    #[test]
    fn save_config_keeps_client_when_api_unchanged() {
        // 0.11.1 的 bug：登录按钮先发 save_config 再发 sign_in，save_config
        // 无条件清空 client / login_token，导致 sign_in 报“请先点发送验证码”。
        // 修完：api 没变就不清，变了才清（这时 token 本来就失效了）。
        // 0.6.1：这个测试也改 HOME，必须拿共享的 HOME 锁，否则并行跑时
        // 会踩到 gui.rs 那些改 HOME 的测试（Mac 上 4 个测试因此挂过）。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-tg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ev_tx, _rx) = std::sync::mpsc::channel::<TgEvent>();
            let shared = Arc::new(Mutex::new(Shared {
                ev_tx,
                config: TgConfig {
                    api_id: "12345678".to_string(),
                    api_hash: "test_hash_aaa".to_string(),
                    phone: "+8613800000000".to_string(),
                    save_dir: tmp.join("Desktop").to_string_lossy().to_string(),
                    remember_session: true,
                    proxy_url: String::new(),
                },
                client: None,
                session: None,
                login_token: None,
                password_token: None,
                peers: HashMap::new(),
                queue: Vec::new(),
                dl_running: false,
                dl_active: None,
            }));
            // 先建一个客户端（ensure_client 不联网，只建会话文件 + 客户端对象）
            ensure_client(&shared).await.expect("建客户端");
            assert!(shared.lock().await.client.is_some());
            // api 没变：save_config 不能把客户端清掉（登录流程的 token 也一样）
            handle_command(
                &shared,
                serde_json::json!({"cmd": "save_config", "api_id": "12345678", "api_hash": "test_hash_aaa", "phone": "+8613800000000"}),
            )
            .await;
            assert!(
                shared.lock().await.client.is_some(),
                "api 没变，save_config 不应清空客户端"
            );
            // api_hash 真换了：客户端必须清掉，下次操作重建
            handle_command(
                &shared,
                serde_json::json!({"cmd": "save_config", "api_id": "12345678", "api_hash": "test_hash_bbb", "phone": "+8613800000000"}),
            )
            .await;
            assert!(
                shared.lock().await.client.is_none(),
                "api_hash 换了，save_config 应该清空客户端"
            );
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_proxy_url_cases() {
        // 空 = 直连
        assert_eq!(normalize_proxy_url("").unwrap(), None);
        assert_eq!(normalize_proxy_url("   ").unwrap(), None);
        // 裸 host:port 自动补 socks5://
        assert_eq!(
            normalize_proxy_url("127.0.0.1:20170").unwrap(),
            Some("socks5://127.0.0.1:20170".to_string())
        );
        // 完整 URL 原样通过（含账号密码、域名主机）
        assert_eq!(
            normalize_proxy_url("socks5://127.0.0.1:20170").unwrap(),
            Some("socks5://127.0.0.1:20170".to_string())
        );
        assert_eq!(
            normalize_proxy_url("socks5://user:pass@example.com:5678").unwrap(),
            Some("socks5://user:pass@example.com:5678".to_string())
        );
        // scheme 不是 socks5、缺端口、端口非法、host 为空：中文拒绝
        for bad in [
            "http://127.0.0.1:20170",
            "socks5://127.0.0.1",
            "127.0.0.1",
            "socks5://127.0.0.1:abc",
            "socks5://127.0.0.1:0",
            "socks5://127.0.0.1:99999",
            "socks5://:20170",
        ] {
            let err = normalize_proxy_url(bad).expect_err("非法代理应被拒绝");
            assert!(err.contains("TG 代理"), "{bad} 的报错应是中文提示：{err}");
        }
    }

    #[test]
    fn tg_config_old_json_without_proxy_loads() {
        // 0.9.0 及更早的 tg_config.json 没有 proxy_url 字段，必须照常读
        let old = br#"{"api_id":"12345678","api_hash":"test_hash_aaa","phone":"+8613800000000","save_dir":"/tmp/x","remember_session":true}"#;
        let cfg: TgConfig = serde_json::from_slice(old).expect("旧配置应能读");
        assert_eq!(cfg.proxy_url, "");
        assert_eq!(cfg.api_id, "12345678");
    }

    #[test]
    fn conn_error_hint_cases() {
        // 真机原样错误（os error 54）必须命中提示
        let hint = conn_error_hint("request error: Connection reset by peer (os error 54)")
            .expect("连接重置应给提示");
        assert!(hint.contains("socks5://127.0.0.1:20170"));
        assert!(hint.contains("换一个节点"));
        assert!(conn_error_hint("operation timed out (os error 60)").is_some());
        assert!(conn_error_hint("Connection refused (os error 61)").is_some());
        // 非连接类错误不缀提示
        assert!(conn_error_hint("PHONE_CODE_INVALID").is_none());
        assert_eq!(
            with_conn_hint("验证码不对，再试一次".to_string()),
            "验证码不对，再试一次"
        );
        assert!(with_conn_hint("发验证码失败：Connection reset by peer (os error 54)".to_string())
            .contains("TG 代理"));
    }

    #[test]
    fn save_config_proxy_change_clears_client() {
        // 0.9.2：代理换了旧连接还走旧代理，必须清 client 重建；
        // 代理没变不清（保住 0.11.1 的登录 token 修复）；非法代理当场报错。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-tg-proxy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ev_tx, rx) = std::sync::mpsc::channel::<TgEvent>();
            let shared = Arc::new(Mutex::new(Shared {
                ev_tx,
                config: TgConfig {
                    api_id: "12345678".to_string(),
                    api_hash: "test_hash_aaa".to_string(),
                    phone: "+8613800000000".to_string(),
                    save_dir: tmp.join("Desktop").to_string_lossy().to_string(),
                    remember_session: true,
                    proxy_url: String::new(),
                },
                client: None,
                session: None,
                login_token: None,
                password_token: None,
                peers: HashMap::new(),
                queue: Vec::new(),
                dl_running: false,
                dl_active: None,
            }));
            ensure_client(&shared).await.expect("建客户端");
            assert!(shared.lock().await.client.is_some());
            // 代理没变（仍为空）：不清
            handle_command(
                &shared,
                serde_json::json!({"cmd": "save_config", "api_id": "12345678", "api_hash": "test_hash_aaa", "proxy_url": ""}),
            )
            .await;
            assert!(
                shared.lock().await.client.is_some(),
                "代理没变，save_config 不应清空客户端"
            );
            // 代理换了：必须清
            handle_command(
                &shared,
                serde_json::json!({"cmd": "save_config", "api_id": "12345678", "api_hash": "test_hash_aaa", "proxy_url": "socks5://127.0.0.1:20170"}),
            )
            .await;
            assert!(
                shared.lock().await.client.is_none(),
                "代理换了，save_config 应该清空客户端"
            );
            // 非法代理：清 client + 中文 Error 事件，ensure_client 也拦
            ensure_client(&shared).await.expect("带代理重建客户端");
            handle_command(
                &shared,
                serde_json::json!({"cmd": "save_config", "api_id": "12345678", "api_hash": "test_hash_aaa", "proxy_url": "http://127.0.0.1:20170"}),
            )
            .await;
            assert!(shared.lock().await.client.is_none());
            let mut saw_proxy_err = false;
            while let Ok(ev) = rx.try_recv() {
                if let TgEvent::Error { op, message } = ev {
                    if op == "save_config" && message.contains("TG 代理") {
                        saw_proxy_err = true;
                    }
                }
            }
            assert!(saw_proxy_err, "非法代理应发中文 Error 事件");
            let err = match ensure_client(&shared).await {
                Ok(_) => panic!("非法代理不应建客户端"),
                Err(e) => e,
            };
            assert!(err.contains("TG 代理"), "ensure_client 应中文报错：{err}");
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn flood_wait_and_speed_smoothing() {
        assert_eq!(flood_wait_secs("rpc error FLOOD_WAIT_37"), Some(37));
        assert_eq!(flood_wait_secs("timeout"), None);
        assert_eq!(smooth_speed(0.0, 100.0), 100.0);
        assert!((smooth_speed(100.0, 0.0) - 70.0).abs() < 0.01);
    }

    #[test]
    fn resume_migration_4_to_8_workers() {
        // 旧 4 路已下区间，新 8 路每路起点 = 区间内首个未下块
        let total_chunks = 80;
        let old = split_ranges(total_chunks, 4);
        let old_next = vec![20u64, 25, 40, 65];
        let new = split_ranges(total_chunks, 8);
        let starts: Vec<i64> = new.iter().map(|&(s, e)| {
            let mut n = s;
            while n < e && chunk_pre_done(&old, &old_next, n) { n += 1; }
            n
        }).collect();
        assert_eq!(starts, vec![10, 20, 25, 30, 40, 50, 65, 70]);
    }

    #[test]
    fn split_ranges_covers_all_chunks_evenly() {
        // 10 块分 4 路：3/3/2/2，连续不重不漏
        assert_eq!(
            split_ranges(10, 4),
            vec![(0, 3), (3, 6), (6, 8), (8, 10)]
        );
        // 块比路少：每路最多 1 块，空路是 (n, n)
        assert_eq!(split_ranges(2, 4), vec![(0, 1), (1, 2), (2, 2), (2, 2)]);
        // 1 块 1 路
        assert_eq!(split_ranges(1, 4), vec![(0, 1), (1, 1), (1, 1), (1, 1)]);
        // 100 块分 4 路：正好 25/25/25/25
        let r = split_ranges(100, 4);
        assert_eq!(r, vec![(0, 25), (25, 50), (50, 75), (75, 100)]);
        // 覆盖性：所有区间首尾相接，总和 = 总块数
        for total in [1i64, 2, 3, 4, 5, 7, 10, 100, 1000] {
            let r = split_ranges(total, 4);
            assert_eq!(r.len(), 4);
            assert_eq!(r[0].0, 0);
            assert_eq!(r[3].1, total);
            for w in 0..3 {
                assert_eq!(r[w].1, r[w + 1].0, "total={total}");
            }
        }
    }

    #[test]
    fn merge_py_items_imports_unfinished_only() {
        // 模拟桌面版 Python 队列：一个等待中（带 1MB 断点文件）、一个下载中、
        // 一个已完成（应跳过）、一个重复 msg_id（应去重）。
        let tmp = std::env::temp_dir().join(format!(
            "hapcd_pyq_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let partial = tmp.join("tg_video_111_abc123.mp4");
        std::fs::write(&partial, vec![0u8; 1024 * 1024]).unwrap();
        let partial_str = partial.to_string_lossy().to_string();
        let (ev_tx, _rx) = channel::<TgEvent>();
        let mut sh = Shared {
            ev_tx,
            config: TgConfig::default(),
            client: None,
            session: None,
            login_token: None,
            password_token: None,
            peers: HashMap::new(),
            queue: vec![TgQueueItem {
                msg_id: 111,
                group_id: 1,
                size: 5_000_000,
                text: "已在队列里".into(),
                file_name: String::new(),
                date: "".into(),
                status: "等待中".into(),
                downloaded: 0,
                total: 5_000_000,
                speed: 0.0,
                avg: 0.0,
                out_path: String::new(),
                finish_time: None,
                error: String::new(),
                paused: false,
                dl_ranges: Vec::new(),
            }],
            dl_running: false,
            dl_active: None,
        };
        let list = vec![
            // 111 已在队列里，应去重跳过
            serde_json::json!({"msg_id": 111, "group_id": 1, "size": 5_000_000,
                "text": "重复", "date": "", "status": "等待中",
                "downloaded": 0, "out_path": partial_str, "paused": false}),
            // 222 等待中，带 1MB 断点文件，应搬进来且 downloaded=1MB
            serde_json::json!({"msg_id": 222, "group_id": 2, "size": 5_000_000,
                "text": "等待中", "date": "", "status": "等待中",
                "downloaded": 0, "out_path": partial_str, "paused": false}),
            // 333 下载中，应搬进来但记成已暂停（不自动开下）
            serde_json::json!({"msg_id": 333, "group_id": 2, "size": 5_000_000,
                "text": "下载中", "date": "", "status": "下载中",
                "downloaded": 0, "out_path": "", "paused": false}),
            // 444 已完成，应跳过
            serde_json::json!({"msg_id": 444, "group_id": 2, "size": 5_000_000,
                "text": "已完成", "date": "", "status": "已完成",
                "downloaded": 5_000_000, "out_path": "", "paused": false}),
        ];
        assert_eq!(sh.merge_py_items(list), 2);
        assert_eq!(sh.queue.len(), 3);
        let it222 = sh.queue.iter().find(|i| i.msg_id == 222).unwrap();
        assert_eq!(it222.status, "等待中");
        assert!(!it222.paused);
        assert_eq!(it222.downloaded, 1024 * 1024);
        assert_eq!(it222.out_path, partial_str);
        let it333 = sh.queue.iter().find(|i| i.msg_id == 333).unwrap();
        assert_eq!(it333.status, "已暂停");
        assert!(it333.paused);
        assert!(sh.queue.iter().all(|i| i.msg_id != 444));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_tg_link_forms() {
        assert_eq!(
            parse_tg_link("https://t.me/techchannel/412"),
            Some(TgLink::Username("techchannel".to_string(), 412))
        );
        assert_eq!(
            parse_tg_link("t.me/techchannel/99/412"),
            Some(TgLink::Username("techchannel".to_string(), 412))
        );
        assert_eq!(
            parse_tg_link("https://t.me/c/1234567890/55"),
            Some(TgLink::Internal(1234567890, 55))
        );
        assert_eq!(parse_tg_link("https://example.com/x/1"), None);
        assert_eq!(parse_tg_link("https://t.me/onlyname"), None);
        assert_eq!(parse_tg_link("https://t.me/name/abc"), None);
    }

    #[test]
    fn chunk_len_last_chunk_is_partial() {
        // total = 3.44GB：前面每块 512KB，最后一块是余数
        let total: u64 = 3_440_000_000;
        assert_eq!(chunk_len(0, total), CHUNK as u64);
        let last = (total + CHUNK as u64 - 1) / CHUNK as u64 - 1;
        let expect_last = total - last as u64 * CHUNK as u64;
        assert!(expect_last < CHUNK as u64);
        assert_eq!(chunk_len(last as i64, total), expect_last);
        // 超出总块的序号是 0
        assert_eq!(chunk_len(last as i64 + 1, total), 0);
        // 整除时最后一块也是满的
        assert_eq!(chunk_len(1, CHUNK as u64 * 2), CHUNK as u64);
    }
}
