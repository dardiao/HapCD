//! 1.0.45 在线更新（照 HapFQ 口径）：后台只查不下载；用户点下载后
//! 路由竞速（镜像+代理+官方）下载、断点续传、SHA-256/大小校验；
//! 就绪后停在 Ready，绝不自动安装——必须用户点「重启并安装」并
//! 二次确认才装。私有仓库 API 404 时静默（状态保持 Idle）。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateState {
    Idle,
    Checking,
    /// 已检查且是最新（手动检查要有明确结果，不能和没查过长一样）。
    UpToDate { tag: String },
    Available { tag: String },
    Downloading { tag: String, done: u64, total: u64, route: String },
    Ready { tag: String, file: PathBuf },
    Failed(String),
}

pub type Shared = Arc<Mutex<UpdateState>>;

pub fn new_shared() -> Shared {
    Arc::new(Mutex::new(UpdateState::Idle))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    pub asset: Asset,
    pub sums_url: Option<String>,
}

/// 本平台更新包资产名后缀：macOS 用 zip（内含 .app），Windows 用 Inno 安装器。
pub fn asset_suffix() -> &'static str {
    if cfg!(target_os = "windows") {
        "-windows-x86_64-setup.exe"
    } else {
        "-macos-aarch64.zip"
    }
}

pub fn parse_release(v: &serde_json::Value) -> Option<Release> {
    parse_release_for(v, asset_suffix())
}

pub fn parse_release_for(v: &serde_json::Value, suffix: &str) -> Option<Release> {
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let assets = v.get("assets")?.as_array()?;
    let mut asset = None;
    let mut sums_url = None;
    for a in assets {
        let name = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let url = a
            .get("browser_download_url")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        if name == "SHA256SUMS.txt" {
            sums_url = Some(url);
        } else if name.ends_with(suffix) {
            let sha256 = a
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|s| s.to_lowercase());
            asset = Some(Asset {
                name: name.to_string(),
                url,
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                sha256,
            });
        }
    }
    Some(Release { tag, asset: asset?, sums_url })
}

/// 从 SHA256SUMS.txt 内容里取某文件的哈希。
pub fn sha_from_sums(text: &str, name: &str) -> Option<String> {
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(hash), Some(file)) = (it.next(), it.next()) else { continue };
        if file.trim_start_matches('*') == name && hash.len() == 64 {
            return Some(hash.to_lowercase());
        }
    }
    None
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 校验：大小必须等（资产 size 已知时），SHA 已知时必须等。
pub fn verify(path: &Path, size: u64, sha256: Option<&str>) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if size > 0 && meta.len() != size {
        return Err(format!("大小不对：{} ≠ {}", meta.len(), size));
    }
    if let Some(want) = sha256 {
        let got = sha256_file(path).map_err(|e| e.to_string())?;
        if got != want { return Err("SHA-256 校验失败".into()); }
    }
    Ok(())
}

const MIRRORS: &[&str] = &[
    "https://ghfast.top/",
    "https://gh-proxy.com/",
    "https://ghproxy.net/",
];

#[derive(Debug, Clone)]
pub struct Route {
    pub label: String,
    pub url: String,
    pub proxy: Option<String>,
}

/// 路由表：官方直连 + 镜像前缀 + 代理（环境变量或 HapFQ 本地 SOCKS）。
pub fn routes(official_url: &str) -> Vec<Route> {
    let mut out = vec![Route { label: "官方".into(), url: official_url.to_string(), proxy: None }];
    for m in MIRRORS {
        out.push(Route {
            label: format!("镜像 {}", m.trim_start_matches("https://").trim_end_matches('/')),
            url: format!("{m}{official_url}"),
            proxy: None,
        });
    }
    let env_proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    if let Some(p) = env_proxy {
        out.push(Route { label: "代理".into(), url: official_url.to_string(), proxy: Some(p) });
    } else if std::net::TcpStream::connect_timeout(
        &"127.0.0.1:19490".parse().unwrap(),
        Duration::from_millis(300),
    ).is_ok() {
        out.push(Route {
            label: "代理(HapFQ)".into(),
            url: official_url.to_string(),
            proxy: Some("socks5://127.0.0.1:19490".into()),
        });
    }
    out
}

fn client(proxy: Option<&str>, timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    let mut b = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(8))
        .user_agent(concat!("HapCD/", env!("CARGO_PKG_VERSION")));
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(p).map_err(|e| e.to_string())?);
    } else {
        b = b.no_proxy();
    }
    b.build().map_err(|e| e.to_string())
}

/// 竞速：各路由并行 Range 拉 256KB 计时，快→慢排序，失败沉底；官方保留兜底。
pub fn rank_routes(rs: Vec<Route>) -> Vec<Route> {
    let handles: Vec<_> = rs.into_iter().enumerate().map(|(i, r)| {
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            let ok = (|| -> bool {
                let Ok(c) = client(r.proxy.as_deref(), Duration::from_secs(6)) else { return false };
                let Ok(mut resp) = c.get(&r.url).header("Range", "bytes=0-262143").send() else { return false };
                if !resp.status().is_success() && resp.status().as_u16() != 206 { return false; }
                let mut buf = [0u8; 8192];
                let mut got = 0usize;
                while got < 262144 {
                    match resp.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(_) => return false,
                    }
                }
                got > 0
            })();
            (if ok { t.elapsed() } else { Duration::from_secs(3600) }, i, r)
        })
    }).collect();
    let mut scored: Vec<_> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    scored.sort_by_key(|(d, i, _)| (*d, *i));
    scored.into_iter().map(|(_, _, r)| r).collect()
}

fn updates_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".hapcd").join("updates")
}

/// 查最新 Release。路由顺序：统一代理（设置·下载）→ 环境代理 →
/// 直连 → HapFQ 本地 SOCKS（探活后）。1.1.1 前只试直连+SOCKS，
/// 且 reqwest 未开 socks feature 时 SOCKS 客户端根本建不起来；
/// 状态栏那套检查读环境代理能检到、弹窗这套检不到，就是这么来的。
/// 失败返回每条路由的原因，手动检查时直接显示，不再静默。
fn fetch_release() -> Result<Release, String> {
    let url = "https://api.github.com/repos/dardiao/HapCD/releases/latest";
    let mut attempts: Vec<(String, Option<String>)> = Vec::new();
    if let Some(p) = crate::engine::current_proxy_url() {
        attempts.push(("统一代理".into(), Some(p)));
    }
    let env_proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    if let Some(p) = env_proxy {
        if !attempts.iter().any(|(_, q)| q.as_deref() == Some(p.trim())) {
            attempts.push(("环境代理".into(), Some(p.trim().to_string())));
        }
    }
    attempts.push(("直连".into(), None));
    if std::net::TcpStream::connect_timeout(
        &"127.0.0.1:19490".parse().unwrap(),
        Duration::from_millis(300),
    ).is_ok() {
        attempts.push(("HapFQ 代理".into(), Some("socks5://127.0.0.1:19490".into())));
    }
    let mut errs = Vec::new();
    for (label, proxy) in attempts {
        match fetch_release_via(url, proxy.as_deref()) {
            Ok(rel) => return Ok(rel),
            Err(e) => errs.push(format!("{label}：{e}")),
        }
    }
    Err(errs.join("；"))
}

fn fetch_release_via(url: &str, proxy: Option<&str>) -> Result<Release, String> {
    let c = client(proxy, Duration::from_secs(10))?;
    let resp = c.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let v = resp.json::<serde_json::Value>().map_err(|e| e.to_string())?;
    parse_release(&v).ok_or_else(|| "Release 里没有本平台更新包".to_string())
}

/// 后台/手动检查共用一条：结果同时写状态机和状态栏 tag 槽，
/// 两处永远一致。已在检查/已检到/下载中/就绪时不重复发起，
/// 免得并发线程互相覆盖（失败线程把成功结果打回 Idle）。
/// manual=true（用户点「检查更新」）失败必须可见；后台失败静默回 Idle。
pub fn spawn_check(
    state: Shared,
    latest: Arc<Mutex<Option<String>>>,
    newer: fn(&str) -> bool,
    manual: bool,
) {
    if cfg!(test) || std::env::var_os("HAPCD_NO_UPDATE_CHECK").is_some() { return; }
    {
        let mut s = state.lock().unwrap();
        match *s {
            UpdateState::Checking
            | UpdateState::Available { .. }
            | UpdateState::Downloading { .. }
            | UpdateState::Ready { .. } => return,
            _ => *s = UpdateState::Checking,
        }
    }
    std::thread::spawn(move || {
        let result = fetch_release();
        apply_check_result(&state, &latest, result, newer, manual);
    });
}

/// 检查结果落状态：只有仍在 Checking 时才写，下载/就绪等
/// 后续状态不被迟到的检查结果覆盖；tag 槽与状态机同写。
fn apply_check_result(
    state: &Shared,
    latest: &Arc<Mutex<Option<String>>>,
    result: Result<Release, String>,
    newer: fn(&str) -> bool,
    manual: bool,
) {
    let mut s = state.lock().unwrap();
    if !matches!(*s, UpdateState::Checking) { return; }
    match result {
        Ok(rel) => {
            *latest.lock().unwrap() = Some(rel.tag.clone());
            *s = if newer(&rel.tag) {
                UpdateState::Available { tag: rel.tag }
            } else {
                UpdateState::UpToDate { tag: rel.tag }
            };
        }
        Err(e) => {
            *s = if manual {
                UpdateState::Failed(format!("检查更新失败：{e}"))
            } else {
                UpdateState::Idle
            };
        }
    }
}

/// 用户明确点「下载更新」后才跑：竞速→续传下载→校验→Ready 停住。
pub fn spawn_download(state: Shared) {
    std::thread::spawn(move || {
        let rel = match fetch_release() {
            Ok(rel) => rel,
            Err(e) => {
                *state.lock().unwrap() = UpdateState::Failed(format!("查不到最新 Release：{e}"));
                return;
            }
        };
        let dir = updates_dir();
        let _ = std::fs::create_dir_all(&dir);
        let part = dir.join(format!("{}.part", rel.asset.name));
        let ready = dir.join(&rel.asset.name);
        let want_sha = rel.asset.sha256.clone().or_else(|| {
            rel.sums_url.as_ref().and_then(|u| {
                client(None, Duration::from_secs(10)).ok()?.get(u).send().ok()?.text().ok()
                    .and_then(|t| sha_from_sums(&t, &rel.asset.name))
            })
        });
        if ready.exists() && verify(&ready, rel.asset.size, want_sha.as_deref()).is_ok() {
            *state.lock().unwrap() = UpdateState::Ready { tag: rel.tag.clone(), file: ready };
            return;
        }
        let mut last_err = String::new();
        for route in &rank_routes(routes(&rel.asset.url)) {
            match download_route(route, &part, &rel, &state) {
                Ok(()) => match verify(&part, rel.asset.size, want_sha.as_deref()) {
                    Ok(()) => {
                        let _ = std::fs::rename(&part, &ready);
                        *state.lock().unwrap() = UpdateState::Ready { tag: rel.tag.clone(), file: ready.clone() };
                        return;
                    }
                    Err(e) => { let _ = std::fs::remove_file(&part); last_err = e; }
                },
                Err(e) => last_err = e,
            }
        }
        *state.lock().unwrap() = UpdateState::Failed(format!("下载失败：{last_err}"));
    });
}

fn download_route(route: &Route, part: &Path, rel: &Release, state: &Shared) -> Result<(), String> {
    if rel.asset.size > 0 && std::fs::metadata(part).map(|m| m.len()).unwrap_or(0) > rel.asset.size {
        let _ = std::fs::remove_file(part);
    }
    let have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let c = client(route.proxy.as_deref(), Duration::from_secs(900))?;
    let mut req = c.get(&route.url);
    if have > 0 { req = req.header("Range", format!("bytes={have}-")); }
    let mut resp = req.send().map_err(|e| e.to_string())?;
    let resumed = resp.status().as_u16() == 206;
    if !resp.status().is_success() && !resumed {
        return Err(format!("{} HTTP {}", route.label, resp.status()));
    }
    let mut done = if resumed { have } else { 0 };
    let mut f = std::fs::OpenOptions::new().create(true).write(true)
        .append(resumed).truncate(!resumed).open(part).map_err(|e| e.to_string())?;
    // 卡死看门狗：读线程 + 通道，20 秒无数据切下一条路由（part 保留续传）。
    let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();
    std::thread::spawn(move || loop {
        let mut buf = [0u8; 65536];
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => { if tx.send(Ok(buf[..n].to_vec())).is_err() { break; } }
            Err(e) => { let _ = tx.send(Err(e.to_string())); break; }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(chunk)) => {
                f.write_all(&chunk).map_err(|e| e.to_string())?;
                done += chunk.len() as u64;
                *state.lock().unwrap() = UpdateState::Downloading {
                    tag: rel.tag.clone(), done, total: rel.asset.size, route: route.label.clone(),
                };
            }
            Ok(Err(e)) => return Err(e),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) =>
                return Err(format!("{} 卡住，换路由", route.label)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    f.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/// 用户二次确认后才调用。装完由调用方退出进程。
pub fn install(file: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // Inno 静默安装：SuppressibleMsgBox 口径由安装器自身保证，
        // 这里 /VERYSILENT + /SUPPRESSMSGBOXES + 不重启。
        std::process::Command::new(file)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS"])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        // 等本进程退出后解 zip、替换 .app、重新打开；脚本独立于本进程。
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let app = exe
            .ancestors()
            .find(|p| p.extension().map(|e| e == "app").unwrap_or(false))
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/Applications/HapCD.app"));
        let pid = std::process::id();
        let script = format!(
            "while kill -0 {pid} 2>/dev/null; do sleep 0.3; done; \
             tmp=$(mktemp -d); ditto -x -k {zip:?} \"$tmp\"; \
             src=$(find \"$tmp\" -maxdepth 2 -name 'HapCD.app' | head -1); \
             [ -n \"$src\" ] && rm -rf {app:?} && ditto \"$src\" {app:?}; \
             open {app:?}",
            zip = file.display().to_string(),
            app = app.display().to_string(),
        );
        std::process::Command::new("sh")
            .args(["-c", &script])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = file;
        Err("此平台不支持在线安装".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v1.0.46",
            "assets": [
                {"name":"HapCD-1.0.46-macos-aarch64.zip","browser_download_url":"https://github.com/dardiao/HapCD/releases/download/v1.0.46/HapCD-1.0.46-macos-aarch64.zip","size":123,"digest":"sha256:ABCDEF"},
                {"name":"HapCD-1.0.46-windows-x86_64-setup.exe","browser_download_url":"https://x/setup.exe","size":456},
                {"name":"SHA256SUMS.txt","browser_download_url":"https://x/SHA256SUMS.txt","size":10}
            ]
        })
    }

    #[test]
    fn parse_picks_platform_asset_and_sums() {
        let mac = parse_release_for(&sample(), "-macos-aarch64.zip").unwrap();
        assert_eq!(mac.tag, "v1.0.46");
        assert_eq!(mac.asset.size, 123);
        assert_eq!(mac.asset.sha256.as_deref(), Some("abcdef"));
        assert!(mac.sums_url.is_some());
        let win = parse_release_for(&sample(), "-windows-x86_64-setup.exe").unwrap();
        assert_eq!(win.asset.size, 456);
        assert!(parse_release_for(&sample(), "-linux.zip").is_none());
    }

    #[test]
    fn sums_and_verify() {
        let hash = "a".repeat(64);
        let text = format!("{hash}  HapCD-1.0.46-macos-aarch64.zip\n");
        assert_eq!(
            sha_from_sums(&text, "HapCD-1.0.46-macos-aarch64.zip").as_deref(),
            Some(hash.as_str())
        );
        let dir = std::env::temp_dir().join(format!("hapcd-upd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.bin");
        std::fs::write(&f, b"hello").unwrap();
        let sha = sha256_file(&f).unwrap();
        assert!(verify(&f, 5, Some(&sha)).is_ok());
        assert!(verify(&f, 6, None).is_err());
        assert!(verify(&f, 5, Some(&hash)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routes_include_official_and_mirrors() {
        let rs = routes("https://github.com/dardiao/HapCD/releases/download/v1/x.zip");
        assert_eq!(rs[0].label, "官方");
        assert!(rs.iter().any(|r| r.url.starts_with("https://ghfast.top/https://github.com/")));
    }
    fn rel(tag: &str) -> Release {
        Release {
            tag: tag.into(),
            asset: Asset { name: "x".into(), url: "https://x".into(), size: 1, sha256: None },
            sums_url: None,
        }
    }

    #[test]
    fn check_result_manual_failure_visible_background_silent() {
        let latest = Arc::new(Mutex::new(None));
        let st = Arc::new(Mutex::new(UpdateState::Checking));
        apply_check_result(&st, &latest, Err("直连：timeout".into()), |_| true, true);
        assert!(matches!(&*st.lock().unwrap(), UpdateState::Failed(e) if e.contains("timeout")));
        *st.lock().unwrap() = UpdateState::Checking;
        apply_check_result(&st, &latest, Err("x".into()), |_| true, false);
        assert_eq!(*st.lock().unwrap(), UpdateState::Idle);
    }

    #[test]
    fn check_result_writes_tag_slot_and_never_overwrites_download() {
        let latest = Arc::new(Mutex::new(None));
        let st = Arc::new(Mutex::new(UpdateState::Checking));
        apply_check_result(&st, &latest, Ok(rel("v9.9.9")), |_| true, false);
        assert_eq!(*st.lock().unwrap(), UpdateState::Available { tag: "v9.9.9".into() });
        assert_eq!(latest.lock().unwrap().as_deref(), Some("v9.9.9"));
        // 下载中迟到的检查失败不覆盖
        *st.lock().unwrap() = UpdateState::Downloading {
            tag: "v9.9.9".into(), done: 1, total: 2, route: "官方".into(),
        };
        apply_check_result(&st, &latest, Err("x".into()), |_| true, true);
        assert!(matches!(&*st.lock().unwrap(), UpdateState::Downloading { .. }));
        // 不新于当前 -> UpToDate
        *st.lock().unwrap() = UpdateState::Checking;
        apply_check_result(&st, &latest, Ok(rel("v1.1.1")), |_| false, true);
        assert_eq!(*st.lock().unwrap(), UpdateState::UpToDate { tag: "v1.1.1".into() });
    }
}
