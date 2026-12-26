//! 本地嗅探服务（V3）：`hapcd serve`
//!
//! 只绑 127.0.0.1:8472，本机浏览器扩展才能连，外网连不进来。
//! - POST /sniff {"url": "...", "title": "...", "kind": "yt", "explicit": true}：
//!   只有 explicit=true（用户在扩展 popup / 页面按钮 / 右键菜单里明确点了下载）
//!   才建任务开下（视频页面走 yt-dlp 解析，直链走 engine，.m3u8/.mpd 走 stream，
//!   HF 链接走 HF 模式），存在 ~/Downloads。没有 explicit 的上报只是嗅探候选：
//!   记进候选列表（GET /candidates），绝不自动建任务；下载只认扩展 popup/页面按钮的明确点击
//!   ——打开 YouTube 页面就自动下是 0.16.2 的 bug，0.16.3 起服务端也挡住。
//!   同一个链接正在下就不重复建任务，直接返回已有的任务 id。
//! - GET /tasks：任务列表（GUI 轮询这个接口，把嗅探任务显示出来）。
//! - GET /：健康检查。
//!
//! 安全：只绑回环，且 POST 校验 Origin——普通网页（http/https Origin）
//! 一律拒绝，只有浏览器扩展（chrome-extension:// 等）与无 Origin 的
//! 本机程序能上报，防止任意网页借本机服务建下载任务。队列不持久化
//! （重启就没了，嗅探任务本来就是一次性的）。

use crate::engine;
use crate::hf;
use crate::queue::filename_from_url;
use crate::stream;
use axum::{extract::State, http::{HeaderMap, HeaderValue, StatusCode}, routing::{get, post}, Json, Router};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct ServeTask {
    pub id: u64,
    pub url: String,
    pub title: Option<String>,
    pub output: String,
    pub status: String, // 排队 / 下载中 / 完成 / 失败
    pub downloaded: u64,
    pub total: u64,
    pub error: String,
    /// 视频页面（yt-dlp 路径）：GUI 来源列显示「视频」而不是 HTTP
    pub yt_page: bool,
}

/// 嗅探候选：扩展看到但用户还没点下载的链接，只列表不建任务。
#[derive(Debug, Clone, Serialize)]
pub struct SniffCandidate {
    pub url: String,
    pub title: Option<String>,
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SniffReq {
    pub url: String,
    pub title: Option<String>,
    /// "yt" = 视频页面（YouTube 等），走 yt-dlp 解析；不填按链接类型自动判断
    pub kind: Option<String>,
    /// true = 用户明确点了下载才建任务；缺省/false = 嗅探候选上报，只记列表。
    /// 老扩展打开油管页自动上报没有这个字段，正好被挡成候选，不再自动下。
    #[serde(default)]
    pub explicit: bool,
    /// 点击来源（0.16.8 严格口径）：只有 popup / page_button /
    /// context_menu 三种明确点击才建任务。explicit=true 但没带
    /// source 的（老扩展自动上报、页面打开即 POST 的残留路径）
    /// 一律降为候选，绝不自动下载——用户原话：不能自动下载，
    /// 需要复制链接到程序或在油管视频页点击使用 HapCD 下载。
    #[serde(default)]
    pub source: Option<String>,
}

/// 是否明确点击下载：explicit 且来源是三种点击入口之一。
pub fn is_explicit_download(explicit: bool, source: Option<&str>) -> bool {
    explicit && matches!(source, Some("popup" | "page_button" | "context_menu"))
}

/// POST 来源校验：浏览器扩展的 Origin 是 chrome-extension:// /
/// moz-extension:// / safari-web-extension://；本机程序（curl、GUI）
/// 不带 Origin。普通网页带 http/https Origin，一律拒绝——否则任意
/// 网页都能借 127.0.0.1:8472 建下载任务（回环绑定挡不住浏览器）。
pub fn origin_allowed(origin: Option<&str>) -> bool {
    match origin {
        None => true,
        Some(o) => {
            o.starts_with("chrome-extension://")
                || o.starts_with("moz-extension://")
                || o.starts_with("safari-web-extension://")
        }
    }
}

/// 页面标题清洗：去掉 YouTube 未读数前缀「(1) 」与后缀「 - YouTube」；
/// 清完只剩 YouTube/空 = 没有真标题（页面刚打开标题还没加载），
/// 返回 None，等候选标题更新或 yt-dlp 元数据给真名，
/// 不再出现任务名「(1) YouTube」。
pub fn clean_page_title(title: Option<&str>) -> Option<String> {
    let mut t = title?.trim().to_string();
    if t.starts_with('(') {
        if let Some(end) = t.find(") ") {
            if t[1..end].chars().all(|c| c.is_ascii_digit()) {
                t = t[end + 2..].trim().to_string();
            }
        }
    }
    for suffix in [" - YouTube", " – YouTube"] {
        if let Some(stripped) = t.strip_suffix(suffix) {
            t = stripped.trim().to_string();
        }
    }
    if t.is_empty() || t == "YouTube" {
        None
    } else {
        Some(t)
    }
}

/// YouTube 视频页面（watch / shorts / live / youtu.be 短链）：扩展嗅探到打开的
/// 油管页面就按这个判断，走 yt-dlp 解析而不是当直链下。
pub fn is_yt_page(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    (low.contains("youtube.com/watch")
        || low.contains("youtube.com/shorts")
        || low.contains("youtube.com/live")
        || low.contains("youtu.be/"))
        && (low.starts_with("http://") || low.starts_with("https://"))
}

/// 已知视频页面（YouTube / B 站）：一律走 yt-dlp「视频提取」路径，
/// 绝不当普通 HTTP 直链按页面标题建任务。
pub fn is_video_page(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    (low.starts_with("http://") || low.starts_with("https://"))
        && (is_yt_page(url) || low.contains("bilibili.com/video"))
}

/// 去重键：同一视频不同 URL 形态（watch?v=X&t=3 / youtu.be/X /
/// shorts/X / 带 list 参数）算同一个；B 站按 BV/av 号；其余链接
/// 去掉 fragment 与尾斜杠、scheme/host 小写后原样比。
/// 0.16.7：重复下载根因之一就是只按 URL 原文去重。
pub fn canonical_key(url: &str) -> String {
    let u = url.trim();
    let low = u.to_ascii_lowercase();
    let id_chars = |s: &str| -> String {
        s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect()
    };
    if low.contains("youtube.com/watch") {
        if let Some(q) = u.split('?').nth(1) {
            for pair in q.split('&') {
                if let Some(v) = pair.strip_prefix("v=") {
                    let id = id_chars(v);
                    if !id.is_empty() { return format!("yt:{id}"); }
                }
            }
        }
    }
    for marker in ["youtube.com/shorts/", "youtube.com/live/", "youtube.com/embed/", "youtu.be/"] {
        if let Some(pos) = low.find(marker) {
            let id = id_chars(&u[pos + marker.len()..]);
            if !id.is_empty() { return format!("yt:{id}"); }
        }
    }
    if low.contains("bilibili.com/video/") {
        if let Some(pos) = low.find("bilibili.com/video/") {
            let id = id_chars(&u[pos + "bilibili.com/video/".len()..]);
            if !id.is_empty() { return format!("bili:{}", id.to_ascii_lowercase()); }
        }
    }
    let no_frag = u.split('#').next().unwrap_or(u).trim_end_matches('/');
    // scheme://host 小写，path/query 原样（大小写敏感）
    if let Some(sep) = no_frag.find("://") {
        let (scheme, rest) = no_frag.split_at(sep);
        let host_end = rest[3..].find('/').map(|i| i + 3).unwrap_or(rest.len());
        return format!("{}://{}{}", scheme.to_ascii_lowercase(), rest[3..host_end].to_ascii_lowercase(), &rest[host_end..]);
    }
    no_frag.to_string()
}

/// 1.0.18：视频页链接规范化。扩展/粘贴带来的 watch 链接常带
/// t/list/si 等参数，甚至是 manifest.googlevideo 清单直链（签名
/// 会过期，itag/614 之类拉清单 404）——一律收敛成干净 watch 链接
/// 再交给 yt-dlp 重新解析，绝不拿过期清单当任务链接。
pub fn normalize_video_url(url: &str) -> String {
    let key = canonical_key(url);
    if let Some(id) = key.strip_prefix("yt:") {
        return format!("https://www.youtube.com/watch?v={id}");
    }
    url.trim().to_string()
}

/// 完成判定：输出文件真实存在且大小 > 0 才算完成；0B / 不存在 = 失败。
/// 返回文件大小（完成时回写 downloaded/total，免得列表显示「完成 0% 0 B」）。
pub fn verify_output(path: &std::path::Path) -> Result<u64, String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => Ok(m.len()),
        Ok(_) => Err(format!("下载结束但文件为空：{}", path.display())),
        Err(_) => Err(format!("下载结束但文件不存在：{}", path.display())),
    }
}

/// 候选上报入表：同 URL 去重，标题有更新就刷新（页面标题后到）。
pub fn upsert_candidate(list: &mut Vec<SniffCandidate>, url: String, title: Option<String>, kind: Option<String>) {
    let key = canonical_key(&url);
    if let Some(c) = list.iter_mut().find(|c| canonical_key(&c.url) == key) {
        // 占位标题（(1) YouTube）清成 None 后不覆盖已有的真标题
        if title.is_some() {
            c.title = title;
        }
        if kind.is_some() {
            c.kind = kind;
        }
    } else {
        list.push(SniffCandidate { url, title, kind });
        if list.len() > 100 {
            list.remove(0);
        }
    }
}

#[derive(Debug, Serialize)]
struct SniffResp {
    id: u64,
    status: String,
    /// true = 真建了任务（或已在列表）；false = 只记候选/被拒绝。
    /// 1.0.5：扩展必须看这个字段——旧版只看 HTTP 成功就报「已发送 #0」，
    /// 用户点了下载没任务还以为发了（真机事故）。
    created: bool,
    /// serve 版本：扩展与之比对，不一致提示重载扩展。
    version: &'static str,
}

fn sniff_resp(id: u64, status: String, created: bool) -> SniffResp {
    SniffResp { id, status, created, version: env!("CARGO_PKG_VERSION") }
}

#[derive(Clone)]
struct AppState {
    tasks: Arc<Mutex<Vec<ServeTask>>>,
    candidates: Arc<Mutex<Vec<SniffCandidate>>>,
    next_id: Arc<AtomicU64>,
    /// 本次 serve 启动标识：任务 id 从 1 重排，GUI 靠 boot 变化
    /// 清掉「已删除嗅探任务」忽略集，免得新任务撞旧 id 被挡（1.0.5）。
    boot: u64,
}

fn downloads_dir() -> PathBuf {
    let d = crate::yt::home_dir().join("Downloads");
    if d.is_dir() {
        return d;
    }
    PathBuf::from(".")
}

/// 扩展 Origin 的 CORS/PNA 响应头：Chrome 对公网页面→回环的
/// fetch 可能先发预检（Private Network Access），1.0.4 前
/// OPTIONS 直接 405，预检不过 POST 就发不出去（1.0.5 补齐）。
/// 只回显已通过 origin_allowed 的扩展 Origin，普通网页不给。
fn cors_headers(origin: Option<&str>) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Some(o) = origin.filter(|o| origin_allowed(Some(o)) && *o != "null") {
        if let Ok(v) = HeaderValue::from_str(o) {
            h.insert("access-control-allow-origin", v);
            h.insert("access-control-allow-methods", HeaderValue::from_static("POST, GET, OPTIONS"));
            h.insert("access-control-allow-headers", HeaderValue::from_static("content-type"));
            h.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
        }
    }
    h
}

async fn handle_sniff_preflight(headers: HeaderMap) -> (StatusCode, HeaderMap) {
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if origin_allowed(origin) {
        (StatusCode::NO_CONTENT, cors_headers(origin))
    } else {
        (StatusCode::FORBIDDEN, HeaderMap::new())
    }
}

async fn handle_sniff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SniffReq>,
) -> Result<(HeaderMap, Json<SniffResp>), StatusCode> {
    let cors = cors_headers(headers.get("origin").and_then(|v| v.to_str().ok()));
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if !origin_allowed(origin) {
        return Err(StatusCode::FORBIDDEN);
    }
    let url = normalize_video_url(req.url.trim());
    if url.len() > 8192 || req.title.as_deref().is_some_and(|s| s.len() > 1024) {
        return Ok((cors, Json(sniff_resp(0, "拒绝：链接或标题过长".to_string(), false))));
    }
    // 嗅探协议校验（0.9.3）：只接受 http/https，挡 file:// 等本地协议与
    // 以 - 开头的伪 URL（下游 yt-dlp 位置参数注入面）
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Ok((cors, Json(sniff_resp(0, "拒绝：仅支持 http/https 链接".to_string(), false))));
    }
    // 非明确点击上报 = 嗅探候选：只记列表，绝不建任务。
    // 打开/导航/标题变化只更新候选；建任务只有三条路：复制链接
    // 到 HapCD、扩展 popup 点击、页面内「使用 HapCD 下载」点击
    // （右键菜单同属明确点击）。explicit 没带 source 的老路径
    // 也降为候选（0.16.8，用户真机仍见自动建任务后收紧）。
    let title = clean_page_title(req.title.as_deref());
    if !is_explicit_download(req.explicit, req.source.as_deref()) {
        let mut list = state.candidates.lock().unwrap_or_else(|e| e.into_inner());
        upsert_candidate(&mut list, url, title, req.kind.clone());
        // explicit 却没带合法 source = 浏览器里还是旧扩展（0.16.8 前
        // 的点击不带 source），明说要重载，别让用户以为点了没反应。
        let status = if req.explicit {
            "未建任务：扩展版本太旧，请在 chrome://extensions 重新加载 HapCD 扩展后再点下载".to_string()
        } else {
            "已嗅探，未下载（点「使用 HapCD 下载」才建任务）".to_string()
        };
        return Ok((cors, Json(sniff_resp(0, status, false))));
    }
    // 去重（0.16.7）：按 canonical 视频 ID 比，不按 URL 原文；
    // 排队/下载中/已完成都算已在列表（完成后再点不再重复下）；
    // 失败的那条复用同一行重试，不再添一条重复任务。
    // 占位任务在任何 await 之前就入表：两次 explicit 并发进来时
    // 第二次立刻撞见占位，不会双双通过检查各建一条（旧代码先
    // 检查、await 探文件名、再入表，竞态窗口里重复下载）。
    let is_yt = req.kind.as_deref() == Some("yt") || is_video_page(&url);
    let key = canonical_key(&url);
    let id = {
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.iter_mut().find(|t| canonical_key(&t.url) == key) {
            // 已完成但文件已被删/移走：再点下载要真重下，不能回
            // 「已在列表：完成」装没事（1.0.5，用户删了文件点不起来）。
            let done_but_gone = t.status == "完成"
                && (t.output.is_empty() || !std::path::Path::new(&t.output).is_file());
            if t.status == "失败" || done_but_gone {
                t.status = "排队".to_string();
                t.error.clear();
                t.url = url.clone();
                if title.is_some() { t.title = title.clone(); }
                t.id
            } else {
                return Ok((cors, Json(sniff_resp(t.id, format!("已在列表：{}", t.status), true))));
            }
        } else {
            // 任务表封顶：只清最老的已完成/失败，下载中的绝不动。
            while tasks.len() >= 200 {
                match tasks.iter().position(|t| t.status == "完成" || t.status == "失败") {
                    Some(pos) => { tasks.remove(pos); }
                    None => break,
                }
            }
            let id = state.next_id.fetch_add(1, Ordering::Relaxed);
            tasks.push(ServeTask {
                id,
                url: url.clone(),
                title: title.clone(),
                output: String::new(),
                status: "排队".to_string(),
                downloaded: 0,
                total: 0,
                error: String::new(),
                yt_page: is_yt,
            });
            id
        }
    };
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
    // 没标题且不是流媒体：问服务器要 Content-Disposition 里的真名（比如 xxx.exe）
    if title.is_none() && !stream::is_stream_url(&url) {
        let auth = if crate::hf::is_hf_url(&url) { crate::hf::token() } else { None };
        if let Some(suggested) = crate::engine::suggested_filename(&url, auth.as_deref(), None).await {
            if suggested != name {
                name = suggested;
            }
        }
    }
    // 标题优先：扩展有时能拿到页面标题，比链接文件名可读
    if let Some(title) = &title {
        // 标题清理统一走 tasks::sanitize_filename（0.9.3），空回退 download.bin
        // 时视为无标题，保留 URL 派生名
        let clean = crate::tasks::sanitize_filename(title);
        if clean != "download.bin" {
            let ext = if stream::is_stream_url(&url) {
                ".mp4".to_string()
            } else {
                PathBuf::from(&name)
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default()
            };
            name = format!("{}{}", clean, ext);
        }
    }
    let dir = downloads_dir();
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join(&name);
    {
        // 占位任务补上真名/输出路径（失败复用的那条也更新）
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
            t.output = out.display().to_string();
            t.yt_page = is_yt;
        }
    }
    let tasks = state.tasks.clone();
    tokio::spawn(async move {
        set_status(&tasks, id, "下载中", "");
        let start = Instant::now();
        let last = Arc::new(Mutex::new((Instant::now(), 0u64)));
        let tasks_cb = tasks.clone();
        let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, total| {
            let mut t = tasks_cb.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                // 0.16.7：分段 worker 回调 total=0（只有探测给真总量），
                // 0 覆盖总量会让进度条全程 0%（真机「没有进度条」根因，
                // GUI 侧回调早有此守卫，serve 侧漏了）；已下只增不减，
                // 失败时保留最后进度不归零。
                task.downloaded = task.downloaded.max(cur);
                if total > 0 {
                    task.total = total;
                }
                let mut g = last.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if now.duration_since(g.0).as_secs_f64() >= 0.5 {
                    *g = (now, cur);
                }
            }
            let _ = start;
        });
        let is_stream = stream::is_stream_url(&url);
        let is_hf = hf::is_hf_url(&url);
        let threads = if is_hf { 16 } else { 8 };
        let auth = if is_hf { hf::token() } else { None };
        // 视频页面（YouTube 等）：走 yt-dlp 解析，解锁策略读 ~/.hapcd/settings.json
        // （GUI 里设一次，serve 和命令行都跟着用）；文件名按视频标题定，下完回写任务行
        let res = if is_yt {
            let attempts = crate::yt::cookie_attempts(&crate::yt::load_settings());
            crate::yt::download_yt(&url, &Some(downloads_dir()), 8, &None, 1080, attempts, Some(cb.clone()), None).await
        } else if is_stream {
            stream::download_stream(&url, &out, threads, None, None, cb, None, None)
                .await
                .map(|_| out.clone())
        } else {
            engine::download(&url, &out, threads, cb, None, auth.as_deref(), None, None).await
        };
        match res {
            Ok(p) => match verify_output(&p) {
                Ok(size) => {
                    // 下完补了后缀：任务列表里显示的保存路径跟着改；
                    // 已下/总量回写真实文件大小，不显示「完成 0% 0 B」
                    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                        task.output = p.display().to_string();
                        task.downloaded = size;
                        task.total = size;
                    }
                    drop(t);
                    set_status(&tasks, id, "完成", "");
                }
                Err(e) => set_status(&tasks, id, "失败", &e),
            },
            Err(e) => set_status(&tasks, id, "失败", &format!("{}", e)),
        }
    });
    Ok((cors, Json(sniff_resp(id, "排队".to_string(), true))))
}

fn set_status(tasks: &Arc<Mutex<Vec<ServeTask>>>, id: u64, status: &str, error: &str) {
    let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = status.to_string();
        if !error.is_empty() {
            task.error = error.to_string();
        }
    }
}

async fn handle_tasks(State(state): State<AppState>) -> Json<Vec<ServeTask>> {
    Json(state.tasks.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

async fn handle_candidates(State(state): State<AppState>) -> Json<Vec<SniffCandidate>> {
    Json(state.candidates.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

async fn handle_root(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "service": "hapcd-sniff",
        "version": env!("CARGO_PKG_VERSION"),
        "boot": state.boot,
    }))
}

pub async fn run_serve(port: u16) -> anyhow::Result<()> {
    run_serve_shutdown(port, std::future::pending()).await
}

/// 带停止信号的嗅探服务：收到 shutdown 就优雅停掉（GUI 里的“停止”按钮用；
/// 命令行 `hapcd serve` 走 run_serve，永远等下去，Ctrl+C 停）
pub async fn run_serve_shutdown(
    port: u16,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let state = AppState {
        tasks: Arc::new(Mutex::new(Vec::new())),
        candidates: Arc::new(Mutex::new(Vec::new())),
        next_id: Arc::new(AtomicU64::new(1)),
        boot: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1),
    };
    let app = Router::new()
        .route("/", get(handle_root))
        .route("/sniff", post(handle_sniff).options(handle_sniff_preflight))
        .route("/tasks", get(handle_tasks))
        .route("/candidates", get(handle_candidates))
        .with_state(state);
    let addr = format!("127.0.0.1:{}", port);
    println!("嗅探服务：http://{}（只绑本机，浏览器扩展用）", addr);
    println!("文件存到：{}", downloads_dir().display());
    println!("按 Ctrl+C 停止。");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{canonical_key, normalize_video_url, clean_page_title, cors_headers, is_explicit_download, is_video_page, origin_allowed, sniff_resp, upsert_candidate, verify_output, SniffCandidate, SniffReq};

    #[test]
    fn video_pages_route_to_ytdlp_not_http() {
        for u in [
            "https://www.youtube.com/watch?v=9sKL40bKBaA",
            "https://youtube.com/shorts/abc",
            "https://youtu.be/abc",
            "https://www.bilibili.com/video/BV1xx",
        ] {
            assert!(is_video_page(u), "{u}");
        }
        for u in ["https://example.com/file.mp4", "https://www.youtube.com/", "file:///etc/passwd"] {
            assert!(!is_video_page(u), "{u}");
        }
    }

    #[test]
    fn candidate_upsert_dedupes_and_updates_title() {
        let mut list: Vec<SniffCandidate> = Vec::new();
        upsert_candidate(&mut list, "https://www.youtube.com/watch?v=1".into(), Some("(1) YouTube".into()), Some("yt".into()));
        upsert_candidate(&mut list, "https://www.youtube.com/watch?v=1".into(), Some("真标题".into()), None);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title.as_deref(), Some("真标题"));
        assert_eq!(list[0].kind.as_deref(), Some("yt"));
    }

    #[test]
    fn canonical_key_same_video_all_url_forms() {
        let k = canonical_key("https://www.youtube.com/watch?v=9sKL40bKBaA&t=42&list=PLx");
        assert_eq!(k, "yt:9sKL40bKBaA");
        assert_eq!(canonical_key("https://youtu.be/9sKL40bKBaA?si=abc"), k);
        assert_eq!(canonical_key("https://www.youtube.com/shorts/9sKL40bKBaA"), k);
        assert_eq!(canonical_key("https://m.youtube.com/watch?list=PLx&v=9sKL40bKBaA"), k);
        assert_ne!(canonical_key("https://www.youtube.com/watch?v=other12345"), k);
        assert_eq!(
            canonical_key("https://www.bilibili.com/video/BV1xx411c7mD?p=2"),
            canonical_key("https://www.bilibili.com/video/BV1xx411c7mD")
        );
        assert_eq!(
            canonical_key("HTTPS://Example.COM/File.zip#frag"),
            "https://example.com/File.zip"
        );
    }

    #[test]
    fn normalize_video_url_strips_params_to_clean_watch() {
        assert_eq!(normalize_video_url("https://www.youtube.com/watch?v=bjiqKV4GzAQ&t=42&list=PLx"),
                   "https://www.youtube.com/watch?v=bjiqKV4GzAQ");
        assert_eq!(normalize_video_url("https://youtu.be/bjiqKV4GzAQ?si=abc"),
                   "https://www.youtube.com/watch?v=bjiqKV4GzAQ");
        assert_eq!(normalize_video_url("https://example.com/a.mp4"), "https://example.com/a.mp4");
    }

    #[test]
    fn only_explicit_click_sources_create_tasks() {
        // 0.16.8 回归：打开页面/老扩展自动上报绝不建任务，
        // 只有三种明确点击入口才行。
        assert!(!is_explicit_download(false, None));
        assert!(!is_explicit_download(false, Some("popup")));
        assert!(!is_explicit_download(true, None)); // 老扩展自动 POST
        assert!(!is_explicit_download(true, Some("page_open")));
        assert!(!is_explicit_download(true, Some("tabs_on_updated")));
        assert!(is_explicit_download(true, Some("popup")));
        assert!(is_explicit_download(true, Some("page_button")));
        assert!(is_explicit_download(true, Some("context_menu")));
    }

    #[test]
    fn sniff_origin_only_extension_or_local() {
        // 1.0.0：任意网页不能借本机嗅探服务建任务。
        assert!(origin_allowed(None));
        assert!(origin_allowed(Some("chrome-extension://abc")));
        assert!(origin_allowed(Some("moz-extension://abc")));
        assert!(!origin_allowed(Some("https://www.youtube.com")));
        assert!(!origin_allowed(Some("http://127.0.0.1:8472")));
        assert!(!origin_allowed(Some("null")));
    }

    #[test]
    fn extension_click_payloads_create_tasks() {
        // 1.0.5 回归：按扩展 background.js sendToRdl 实际发的 JSON
        // 原文模拟三种点击 + 候选上报 + 旧扩展无 source，断言判定。
        let ext = Some("chrome-extension://abcdefghijklmnopabcdefghijklmnop");
        for (json, want) in [
            // popup「下载当前页面视频」
            (r#"{"url":"https://www.youtube.com/watch?v=y7GyBemTvXs","title":"t - YouTube","explicit":true,"source":"popup","kind":"yt"}"#, true),
            // 页面内「使用 HapCD 下载」
            (r#"{"url":"https://www.youtube.com/watch?v=y7GyBemTvXs","title":"t","explicit":true,"source":"page_button","kind":"yt"}"#, true),
            // 右键菜单（无 kind/title）
            (r#"{"url":"https://example.com/a.mp4","title":null,"explicit":true,"source":"context_menu"}"#, true),
            // popup 列表项下载（无 kind）
            (r#"{"url":"https://cdn.example.com/v.m3u8","title":"t","explicit":true,"source":"popup"}"#, true),
            // 打开页面候选上报（tabs.onUpdated，无 explicit/source）
            (r#"{"url":"https://www.youtube.com/watch?v=y7GyBemTvXs","title":"t","kind":"yt"}"#, false),
            // 旧扩展点击（explicit 无 source）→ 降候选并提示重载
            (r#"{"url":"https://www.youtube.com/watch?v=y7GyBemTvXs","title":"t","explicit":true,"kind":"yt"}"#, false),
        ] {
            let req: SniffReq = serde_json::from_str(json).unwrap();
            assert!(origin_allowed(ext), "{json}");
            assert_eq!(is_explicit_download(req.explicit, req.source.as_deref()), want, "{json}");
        }
        // 响应 created 标记与版本：扩展靠它区分真建任务/只记候选
        let r = sniff_resp(0, "未建任务".into(), false);
        assert!(!r.created && r.version == env!("CARGO_PKG_VERSION"));
        // 预检头只给扩展 Origin，普通网页拿不到
        assert!(cors_headers(ext).contains_key("access-control-allow-private-network"));
        assert!(cors_headers(Some("https://www.youtube.com")).is_empty());
        assert!(cors_headers(None).is_empty());
    }

    #[test]
    fn page_title_cleaned_of_unread_count_and_site_suffix() {
        assert_eq!(clean_page_title(Some("(1) YouTube")), None);
        assert_eq!(clean_page_title(Some("YouTube")), None);
        assert_eq!(clean_page_title(Some("")), None);
        assert_eq!(clean_page_title(None), None);
        assert_eq!(
            clean_page_title(Some("(3) 真视频标题 - YouTube")).as_deref(),
            Some("真视频标题")
        );
        assert_eq!(clean_page_title(Some("普通标题")).as_deref(), Some("普通标题"));
    }

    #[test]
    fn zero_byte_output_is_not_complete() {
        let dir = std::env::temp_dir().join(format!("hapcd-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();
        assert!(verify_output(&empty).is_err());
        assert!(verify_output(&dir.join("missing.mp4")).is_err());
        let real = dir.join("real.mp4");
        std::fs::write(&real, b"12345").unwrap();
        assert_eq!(verify_output(&real).unwrap(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
