//! HapCD's own SSH client layer (0.10.6), written from scratch on
//! upstream `russh` 0.65.
//!
//! Design notes (learned from how mature SSH terminals behave —
//! Navop primarily, shellrs secondarily — code is fresh):
//! - One worker thread owns a current-thread tokio runtime; the GUI
//!   talks to it through the same `SessionHandle` shape as the local
//!   PTY session (events / input / control std channels).
//! - Host-key verification is interactive: unknown or changed keys
//!   become `SshPrompt`s for the GUI; trust-and-save appends to
//!   HapCD's own `known_hosts` (OpenSSH format, under the data dir —
//!   the same file previous versions wrote, so saved hosts carry
//!   over). A changed key is never silently accepted.
//! - Auth: password, private-key file (passphrase prompt on decode
//!   failure), and keyboard-interactive as a fallback (answers the
//!   password prompt). A rejected password re-prompts once. Secrets
//!   live only in memory (`Zeroizing`), never persisted.
//! - The shell channel is pumped with `ChannelMsg` directly, so the
//!   numeric exit status is visible (`Exited(Some(code))`). Input
//!   goes through a bounded queue to a writer task that sends 4KiB
//!   chunks and checks control between chunks — a large paste can
//!   never block output reading or a resize/close. Output applies
//!   backpressure: when the GUI has not drained for a while the pump
//!   pauses reading (the channel window then throttles the server)
//!   instead of growing memory without bound.
//! - Keepalive: russh sends keepalives every 15s, drops after 3
//!   unanswered. 0.16.4 连接不再静默挂死：每阶段往终端写提示行
//!   （解析/TCP/握手/认证方式），TCP 10s、握手 15s、每次认证
//!   尝试 20s 硬超时（等用户回答提问的时间不计）；无显式凭据时
//!   走 Auto：ssh-agent → ~/.ssh 默认密钥 → 密码弹窗，学 OpenSSH。
//!   Close 控制任何阶段可取消。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex as StdMutex, mpsc,
};
use std::time::Duration;

use russh::client::{
    self, Config as ClientConfig, Handle, KeyboardInteractiveAuthResponse,
};
use russh::keys::known_hosts::{
    check_known_hosts_path, known_host_keys_path, learn_known_hosts_path,
};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect, Pty};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use zeroize::Zeroizing;

use super::session::{send_event, SessionControl, SessionHandle, TermEvent};

/// 连接阶段提示回调：往终端写一行（TermEvent::Notice）。
type NoticeFn = Arc<dyn Fn(String) + Send + Sync>;

const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);
/// 0.16.11 打开 shell（通道+PTY+shell 请求）全程硬超时。
const SHELL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// 给一次网络认证尝试套硬超时；超时给中文阶段错误。
async fn auth_step<T>(
    stage: &str,
    fut: impl std::future::Future<Output = Result<T, russh::Error>>,
) -> Result<T, String> {
    match tokio::time::timeout(AUTH_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{stage}失败：{e}")),
        Err(_) => Err(format!(
            "{stage}超时（{} 秒无响应），连接已中止",
            AUTH_TIMEOUT.as_secs()
        )),
    }
}

/// ~/.ssh 下存在的默认私钥（学 OpenSSH 顺序）。
fn default_key_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let dir = PathBuf::from(home).join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// How to log in to the host. Debug is manual: secrets never print.
#[derive(Clone)]
pub enum SshAuth {
    /// 0.16.4 无显式凭据：ssh-agent → ~/.ssh 默认密钥
    /// （id_ed25519/id_ecdsa/id_rsa）→ 密码弹窗，学 OpenSSH。
    Auto,
    /// Password login; held in memory only, for this session.
    Password(String),
    /// One private key file, plus its passphrase when encrypted.
    Key {
        path: PathBuf,
        passphrase: Option<String>,
    },
    /// Private key content from the keychain vault (0.13.0), plus
    /// its passphrase when encrypted. Preferred over a key path.
    KeyContent {
        content: String,
        passphrase: Option<String>,
    },
}

impl std::fmt::Debug for SshAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshAuth::Auto => f.write_str("Auto"),
            SshAuth::Password(_) => f.write_str("Password(<redacted>)"),
            SshAuth::Key { path, passphrase } => f
                .debug_struct("Key")
                .field("path", path)
                .field(
                    "passphrase",
                    &passphrase.as_ref().map(|_| "<redacted>"),
                )
                .finish(),
            SshAuth::KeyContent { passphrase, .. } => f
                .debug_struct("KeyContent")
                .field("content", &"<redacted>")
                .field(
                    "passphrase",
                    &passphrase.as_ref().map(|_| "<redacted>"),
                )
                .finish(),
        }
    }
}

/// Everything one SSH connection needs.
#[derive(Clone)]
pub struct SshConnect {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SshAuth,
    pub cols: u32,
    pub rows: u32,
}

impl std::fmt::Debug for SshConnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConnect")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish()
    }
}

/// A question the connection cannot answer itself.
#[derive(Debug, Clone)]
pub enum SshPrompt {
    UnknownHost {
        request_id: u64,
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
    },
    HostKeyChanged {
        request_id: u64,
        host: String,
        port: u16,
        fingerprint: String,
        old_fingerprints: Vec<String>,
    },
    Password {
        request_id: u64,
    },
    Passphrase {
        request_id: u64,
        key_path: PathBuf,
    },
}

/// GUI answer to an [`SshPrompt`] (own type; replaces the vendored
/// crate's prompt-reply types in 0.10.6).
#[derive(Debug)]
pub enum ConnectionPromptReply {
    TrustAndSave,
    Cancel,
    Answers(Vec<ConnectionSecret>),
}

/// One secret answer (password / passphrase), wiped on drop.
/// Debug is manual: the value never prints.
pub struct ConnectionSecret(Zeroizing<String>);

impl std::fmt::Debug for ConnectionSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConnectionSecret(<redacted>)")
    }
}

impl ConnectionSecret {
    pub fn new(secret: String) -> Self {
        Self(Zeroizing::new(secret))
    }
}

/// The russh client handle type, shared with SFTP.
pub type SshHandle = Handle<ClientHandler>;

/// Prompt broker: worker asks, GUI answers by request id.
struct PromptBroker {
    prompt_tx: mpsc::SyncSender<SshPrompt>,
    waiters: StdMutex<HashMap<u64, oneshot::Sender<ConnectionPromptReply>>>,
    next_id: AtomicU64,
    cancelled: AtomicBool,
}

impl PromptBroker {
    fn new(prompt_tx: mpsc::SyncSender<SshPrompt>) -> Self {
        Self {
            prompt_tx,
            waiters: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Ask the GUI; `make` builds the prompt with its request id.
    /// Returns None when cancelled / GUI gone / channel full.
    async fn ask(
        &self,
        make: impl FnOnce(u64) -> SshPrompt,
    ) -> Option<ConnectionPromptReply> {
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if self.prompt_tx.try_send(make(id)).is_err() {
            self.waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return None;
        }
        rx.await.ok()
    }

    fn answer(&self, request_id: u64, reply: ConnectionPromptReply) {
        if let Some(tx) = self
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id)
        {
            let _ = tx.send(reply);
        }
    }

    fn cancel_all(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// russh handler: host-key verification via the prompt broker.
pub struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    broker: Arc<PromptBroker>,
    /// Fingerprint of the accepted host key (for SFTP resume records).
    fingerprint: Arc<StdMutex<Option<String>>>,
    /// Why check_server_key refused, for a precise error message.
    refusal: Arc<StdMutex<Option<String>>>,
    /// Auth banner from the server (shown in the terminal).
    banner: Arc<StdMutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if !banner.trim().is_empty() {
            *self.banner.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(banner.to_string());
        }
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let known = known_host_keys_path(&self.host, self.port, &self.known_hosts)
            .unwrap_or_default();
        if check_known_hosts_path(&self.host, self.port, &key, &self.known_hosts)
            .unwrap_or(false)
        {
            *self.fingerprint.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(fingerprint);
            return Ok(true);
        }
        let algorithm = key.algorithm().to_string();
        let reply = if known.is_empty() {
            self.broker
                .ask(|request_id| SshPrompt::UnknownHost {
                    request_id,
                    host: self.host.clone(),
                    port: self.port,
                    algorithm,
                    fingerprint: fingerprint.clone(),
                })
                .await
        } else {
            let old_fingerprints = known
                .iter()
                .map(|(_, k)| k.fingerprint(HashAlg::Sha256).to_string())
                .collect();
            self.broker
                .ask(|request_id| SshPrompt::HostKeyChanged {
                    request_id,
                    host: self.host.clone(),
                    port: self.port,
                    fingerprint: fingerprint.clone(),
                    old_fingerprints,
                })
                .await
        };
        match reply {
            Some(ConnectionPromptReply::TrustAndSave) => {
                if let Err(e) =
                    learn_known_hosts_path(&self.host, self.port, &key, &self.known_hosts)
                {
                    *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("无法保存主机密钥到 known_hosts：{e}"));
                    return Ok(false);
                }
                *self.fingerprint.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(fingerprint);
                Ok(true)
            }
            _ => {
                *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some("主机密钥确认被取消，连接已中止".to_string());
                Ok(false)
            }
        }
    }
}

/// A live (or connecting) SSH session.
pub struct SshSession {
    pub handle: SessionHandle,
    pub prompts: mpsc::Receiver<SshPrompt>,
    pub connection: Arc<StdMutex<Option<SshConnection>>>,
    broker: Arc<PromptBroker>,
}

/// Shareable half of a live connection (what SFTP needs). russh's
/// `Handle` is not Clone, so it lives behind `Arc<Mutex<..>>`; both
/// sides lock only for one channel open / hang-up.
#[derive(Clone)]
pub struct SshConnection {
    pub handle: Arc<AsyncMutex<SshHandle>>,
    pub fingerprint: String,
    pub endpoint: String,
}

/// GUI-side remainder after `split`.
pub struct SshRemainder {
    pub prompts: mpsc::Receiver<SshPrompt>,
    pub connection: Arc<StdMutex<Option<SshConnection>>>,
    broker: Arc<PromptBroker>,
}

impl SshRemainder {
    pub fn answer(&self, request_id: u64, reply: ConnectionPromptReply) {
        self.broker.answer(request_id, reply);
    }
}

impl SshSession {
    pub fn split(self) -> (SessionHandle, SshRemainder) {
        (
            self.handle,
            SshRemainder {
                prompts: self.prompts,
                connection: self.connection,
                broker: self.broker,
            },
        )
    }
}

/// Start an SSH connection and return immediately.
pub fn connect(cfg: SshConnect) -> SshSession {
    let (event_tx, event_rx) = mpsc::channel::<TermEvent>();
    let pending_activity = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let (control_tx, control_rx) = mpsc::channel::<SessionControl>();
    let (prompt_tx, prompt_rx) = mpsc::sync_channel::<SshPrompt>(8);
    let broker = Arc::new(PromptBroker::new(prompt_tx));
    let connection: Arc<StdMutex<Option<SshConnection>>> =
        Arc::new(StdMutex::new(None));

    let session = SshSession {
        handle: SessionHandle::new(event_rx, input_tx, control_tx, pending_activity.clone()),
        prompts: prompt_rx,
        connection: connection.clone(),
        broker: broker.clone(),
    };

    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => {
                let _ = send_event(
                    &event_tx,
                    &pending_activity,
                    TermEvent::Error("无法启动终端运行时".to_string()),
                );
                return;
            }
        };
        // Panic 兜底（0.16.12）：会话线程任何 panic 都必须变成
        // GUI 可见的「连接失败」，绝不能静默死掉留下无限挂的
        // 「正在连接/等待提示符」。先克隆兜底要用的三件套。
        let panic_event_tx = event_tx.clone();
        let panic_pending = pending_activity.clone();
        let panic_connection = connection.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(run(
                cfg,
                broker,
                event_tx,
                pending_activity,
                input_rx,
                control_rx,
                connection,
            ));
        }));
        if outcome.is_err() {
            if let Ok(mut slot) = panic_connection.lock() {
                *slot = None;
            }
            let _ = send_event(
                &panic_event_tx,
                &panic_pending,
                TermEvent::Error(
                    "SSH 会话内部错误，连接已中止，请重试".to_string(),
                ),
            );
        }
    });

    session
}

#[allow(clippy::too_many_arguments)]
async fn run(
    cfg: SshConnect,
    broker: Arc<PromptBroker>,
    event_tx: mpsc::Sender<TermEvent>,
    pending_activity: Arc<std::sync::atomic::AtomicUsize>,
    input_rx_std: mpsc::Receiver<Vec<u8>>,
    control_rx_std: mpsc::Receiver<SessionControl>,
    connection: Arc<StdMutex<Option<SshConnection>>>,
) {
    // Take the auth out of cfg immediately: the plaintext secret is
    // moved into Zeroizing inside authenticate() and wiped there;
    // cfg (kept for host/user/port) never retains it for the session.
    let mut cfg = cfg;
    let auth = std::mem::replace(&mut cfg.auth, SshAuth::Auto);
    // 0.16.4 阶段提示行直达终端画面（Notice 不触发已连接判定）。
    let notice: NoticeFn = {
        let event_tx = event_tx.clone();
        let pending = pending_activity.clone();
        Arc::new(move |line: String| {
            let _ = send_event(&event_tx, &pending, TermEvent::Notice(line));
        })
    };
    // Bridge GUI std channels into tokio (bounded input: a paste flood
    // backpressures here instead of growing without bound).
    let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (control_tx, mut control_rx) =
        tokio::sync::mpsc::unbounded_channel::<SessionControl>();
    let done = Arc::new(AtomicBool::new(false));
    let done_in = done.clone();
    tokio::task::spawn_blocking(move || {
        while !done_in.load(Ordering::Relaxed) {
            match input_rx_std.recv_timeout(Duration::from_millis(200)) {
                Ok(bytes) => {
                    if input_tx.blocking_send(bytes).is_err() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    let done_ctl = done.clone();
    tokio::task::spawn_blocking(move || {
        while !done_ctl.load(Ordering::Relaxed) {
            match control_rx_std.recv_timeout(Duration::from_millis(200)) {
                Ok(ctrl) => {
                    if control_tx.send(ctrl).is_err() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    // Connect + authenticate, watching for Close throughout. Input
    // typed before the shell exists is discarded (OpenSSH behaviour),
    // never queued up and executed in a batch on connect. A resize
    // arriving before the shell exists folds into the PTY size.
    let mut pending_resize: Option<(u32, u32)> = None;
    let connect_fut = connect_and_auth(&cfg, auth, broker.clone(), notice.clone());
    tokio::pin!(connect_fut);
    let connected = loop {
        tokio::select! {
            result = &mut connect_fut => break result,
            ctrl = control_rx.recv() => match ctrl {
                Some(SessionControl::Close) | None => {
                    broker.cancel_all();
                    done.store(true, Ordering::Relaxed);
                    let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
                    return;
                }
                Some(SessionControl::Resize { cols, rows }) => {
                    pending_resize = Some((cols.max(1), rows.max(1)));
                }
                Some(SessionControl::ResetTerminal) => {}
            },
            input = input_rx.recv() => {
                if input.is_none() {
                    broker.cancel_all();
                    done.store(true, Ordering::Relaxed);
                    let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
                    return;
                }
                // Discard pre-shell input.
            },
        }
    };
    let (handle, fingerprint, banner) = match connected {
        Ok(triple) => triple,
        Err(message) => {
            notice(format!("连接失败：{message}"));
            done.store(true, Ordering::Relaxed);
            let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(message));
            return;
        }
    };
    notice("认证成功，打开 shell…".to_string());
    let shared = Arc::new(AsyncMutex::new(handle));

    // Open the shell channel: each stage (open / PTY / shell) waits
    // for the server's Success/Failure with a 15s timeout and stays
    // responsive to Close. request_pty/request_shell alone only
    // enqueue the request in russh — without waiting, a refused PTY
    // left a permanently blank terminal with no error.
    let mut early_output: Vec<Vec<u8>> = Vec::new();
    let mut early_exit: Option<i32> = None;
    let open_result = open_shell(
        &shared,
        pending_resize.unwrap_or((cfg.cols.max(1), cfg.rows.max(1))),
        &mut control_rx,
        &mut input_rx,
        &mut pending_resize,
        &mut early_output,
        &mut early_exit,
        &notice,
        SHELL_OPEN_TIMEOUT,
    )
    .await;
    let channel = match open_result {
        OpenOutcome::Channel(channel) => channel,
        OpenOutcome::Closed => {
            done.store(true, Ordering::Relaxed);
            let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
            hang_up_shared(&shared).await;
            return;
        }
        OpenOutcome::Error(message) => {
            notice(format!("连接失败：{message}"));
            done.store(true, Ordering::Relaxed);
            let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(message));
            hang_up_shared(&shared).await;
            return;
        }
    };

    // Publish the connection slot only now that the shell is up;
    // it is cleared again on every exit path below.
    if let Ok(mut slot) = connection.lock() {
        *slot = Some(SshConnection {
            handle: shared.clone(),
            fingerprint,
            endpoint: format!("{}@{}:{}", cfg.user, cfg.host, cfg.port),
        });
    }
    // shell 已打开：先翻「已连接」，不等提示符输出（0.16.11）。
    let _ = send_event(&event_tx, &pending_activity, TermEvent::Connected);
    if let Some(banner) = banner {
        let text = format!("{}\r\n", banner.trim_end_matches(['\r', '\n']));
        let _ = send_event(
            &event_tx,
            &pending_activity,
            TermEvent::Output(text.into_bytes()),
        );
    }
    for chunk in early_output {
        let _ = send_event(&event_tx, &pending_activity, TermEvent::Output(chunk));
    }

    // Writer task: 4KiB chunks, control checked between chunks,
    // resize coalesced latest-wins, first write error reported up.
    let (mut read_half, write_half) = channel.split();
    let (writer_input_tx, mut writer_input_rx) =
        tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (writer_control_tx, mut writer_control_rx) =
        tokio::sync::mpsc::unbounded_channel::<SessionControl>();
    let write_error: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
    let write_error_w = write_error.clone();
    let writer = tokio::spawn(async move {
        let mut pending: std::collections::VecDeque<Vec<u8>> =
            std::collections::VecDeque::new();
        // Apply queued controls: latest resize wins, Close last.
        macro_rules! drain_controls {
            () => {{
                let mut latest_resize: Option<(u32, u32)> = None;
                let mut close = false;
                loop {
                    match writer_control_rx.try_recv() {
                        Ok(SessionControl::Resize { cols, rows }) => {
                            latest_resize = Some((cols.max(1), rows.max(1)));
                        }
                        Ok(SessionControl::Close) => close = true,
                        Ok(SessionControl::ResetTerminal) => {}
                        Err(_) => break,
                    }
                }
                if let Some((cols, rows)) = latest_resize {
                    if let Err(e) = write_half.window_change(cols, rows, 0, 0).await {
                        *write_error_w.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(format!("调整远程终端尺寸失败：{e}"));
                        return;
                    }
                }
                if close {
                    let _ = write_half.close().await;
                    return;
                }
            }};
        }
        loop {
            drain_controls!();
            if let Some(chunk) = pending.pop_front() {
                if let Err(e) = write_half.data_bytes(chunk).await {
                    *write_error_w.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("向远程终端写入失败：{e}"));
                    return;
                }
                continue;
            }
            tokio::select! {
                biased;
                ctrl = writer_control_rx.recv() => match ctrl {
                    Some(SessionControl::Resize { cols, rows }) => {
                        // Coalesce with anything queued behind it.
                        let mut latest = (cols.max(1), rows.max(1));
                        let mut close = false;
                        while let Ok(next) = writer_control_rx.try_recv() {
                            match next {
                                SessionControl::Resize { cols, rows } => {
                                    latest = (cols.max(1), rows.max(1));
                                }
                                SessionControl::Close => close = true,
                                SessionControl::ResetTerminal => {}
                            }
                        }
                        if let Err(e) =
                            write_half.window_change(latest.0, latest.1, 0, 0).await
                        {
                            *write_error_w
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) =
                                Some(format!("调整远程终端尺寸失败：{e}"));
                            return;
                        }
                        if close {
                            let _ = write_half.close().await;
                            return;
                        }
                    }
                    Some(SessionControl::Close) | None => {
                        let _ = write_half.close().await;
                        return;
                    }
                    Some(SessionControl::ResetTerminal) => {}
                },
                bytes = writer_input_rx.recv() => match bytes {
                    Some(bytes) => pending.extend(split_input_chunks(bytes)),
                    None => return,
                },
            }
        }
    });

    // Pump: control first, then input with a quota so output cannot
    // starve, output backpressure pauses reading when the GUI is far
    // behind (~128 chunks ≈ 4MiB at max packet size).
    let mut exit_code: Option<i32> = early_exit;
    let mut failure: Option<String> = None;
    let mut eof_deadline: Option<tokio::time::Instant> = None;
    let mut input_streak: u32 = 0;
    'pump: loop {
        if write_error.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            break;
        }
        let gui_behind = pending_activity.load(Ordering::Relaxed) > 128;
        // select! 每轮都会构造所有分支的 future（guard 只决定
        // 是否 poll，不决定是否构造），所以这里绝不能对
        // eof_deadline 直接 unwrap：None 时第一轮就 panic，
        // pump 线程死掉、shell 输出永远送不到 GUI（0.16.11
        // 真机事故）。None 时给一个远期时刻，guard 挡住不触发。
        let eof_at = eof_deadline.unwrap_or_else(|| {
            tokio::time::Instant::now() + Duration::from_secs(3600)
        });
        tokio::select! {
            biased;
            ctrl = control_rx.recv() => match ctrl {
                Some(ctrl) => {
                    let closing = matches!(ctrl, SessionControl::Close);
                    let _ = writer_control_tx.send(ctrl);
                    if closing {
                        break 'pump;
                    }
                }
                // GUI dropped the handle: tear down (session contract).
                None => break 'pump,
            },
            input = input_rx.recv(), if input_streak < 16 => match input {
                Some(bytes) => {
                    input_streak += 1;
                    if writer_input_tx.send(bytes).await.is_err() {
                        break 'pump;
                    }
                }
                None => break 'pump,
            },
            msg = read_half.wait(), if !gui_behind => {
                input_streak = 0;
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        let _ = send_event(&event_tx, &pending_activity, TermEvent::Output(data.to_vec()));
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let _ = send_event(&event_tx, &pending_activity, TermEvent::Output(data.to_vec()));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = Some(exit_status as i32);
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        failure = Some(format!("远程 shell 被信号终止：{signal_name:?}"));
                    }
                    Some(ChannelMsg::Failure) => {
                        failure = Some("服务器拒绝了终端请求".to_string());
                        break 'pump;
                    }
                    Some(ChannelMsg::Eof) => {
                        // Exit status may still follow; give it a
                        // short grace period instead of ending here.
                        if eof_deadline.is_none() {
                            eof_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_millis(500),
                            );
                        }
                    }
                    Some(ChannelMsg::Close) | None => break 'pump,
                    Some(_) => {}
                }
            },
            _ = tokio::time::sleep(Duration::from_millis(20)), if gui_behind => {}
            _ = tokio::time::sleep_until(eof_at),
                if eof_deadline.is_some() => break 'pump,
            else => break 'pump,
        }
    }
    drop(writer_input_tx);
    drop(writer_control_tx);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    done.store(true, Ordering::Relaxed);
    if let Ok(mut slot) = connection.lock() {
        *slot = None;
    }
    let write_failure = write_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(message) = write_failure.or(failure) {
        let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(message));
    } else {
        let _ = send_event(
            &event_tx,
            &pending_activity,
            TermEvent::Exited(exit_code),
        );
    }
    hang_up_shared(&shared).await;
}

enum OpenOutcome {
    Channel(russh::Channel<client::Msg>),
    Closed,
    Error(String),
}

/// Open session channel + PTY + shell (0.16.11 rewrite).
///
/// Hard overall deadline (`timeout`, 15s in production) covering
/// every await — including *sending* the PTY/shell requests, which
/// previously had no timeout at all (a wedged session task could
/// block the send forever, past the per-stage wait deadlines).
/// Each sub-stage writes a notice line so a hang names its stage.
/// PTY still waits for Success/Failure (a refused PTY must not
/// silently degrade to a non-tty shell); the shell request is
/// sent with want_reply=false and not awaited — the prompt data
/// is the evidence, and a refusal surfaces as ChannelMsg::Failure
/// in the pump. Waiting for the shell Success was the last place
/// a server could leave us hanging with a blank terminal.
/// Responsive to Close throughout; pre-shell input discarded;
/// resizes fold into the PTY size or apply right after open;
/// early output/exit handed back to the caller.
#[allow(clippy::too_many_arguments)]
async fn open_shell<H: client::Handler>(
    shared: &Arc<AsyncMutex<Handle<H>>>,
    initial_size: (u32, u32),
    control_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionControl>,
    input_rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    pending_resize: &mut Option<(u32, u32)>,
    early_output: &mut Vec<Vec<u8>>,
    early_exit: &mut Option<i32>,
    notice: &NoticeFn,
    timeout: Duration,
) -> OpenOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    let secs = timeout.as_secs();
    macro_rules! remaining {
        () => {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        };
    }
    // Stage 1: channel open (lock held only for this).
    notice("打开会话通道…".to_string());
    let channel = {
        let guard = match tokio::time::timeout(remaining!(), shared.lock()).await {
            Ok(guard) => guard,
            Err(_) => {
                return OpenOutcome::Error(format!(
                    "打开 SSH 会话通道超时（{secs} 秒无响应），请重试"
                ));
            }
        };
        let open_fut = guard.channel_open_session();
        tokio::pin!(open_fut);
        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    return OpenOutcome::Error(format!(
                        "打开 SSH 会话通道超时（{secs} 秒无响应），请重试"
                    ));
                }
                result = &mut open_fut => match result {
                    Ok(channel) => break channel,
                    Err(e) => {
                        return OpenOutcome::Error(format!(
                            "无法打开 SSH 会话通道：{e}"
                        ));
                    }
                },
                ctrl = control_rx.recv() => match ctrl {
                    Some(SessionControl::Close) | None => {
                        return OpenOutcome::Closed;
                    }
                    Some(SessionControl::Resize { cols, rows }) => {
                        *pending_resize = Some((cols.max(1), rows.max(1)));
                    }
                    Some(SessionControl::ResetTerminal) => {}
                },
                input = input_rx.recv() => {
                    if input.is_none() {
                        return OpenOutcome::Closed;
                    }
                },
            }
        }
    };
    let mut channel = channel;
    let (cols, rows) = pending_resize.take().unwrap_or(initial_size);
    let modes = [
        (Pty::IUTF8, 1),
        (Pty::TTY_OP_ISPEED, 38400),
        (Pty::TTY_OP_OSPEED, 38400),
    ];
    // Stage 2: PTY request — send and Success/Failure wait, both
    // inside the overall deadline.
    notice(format!("请求 PTY（{cols}×{rows}）…"));
    match tokio::time::timeout(
        remaining!(),
        channel.request_pty(true, "xterm-256color", cols, rows, 0, 0, &modes),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return OpenOutcome::Error(format!("服务器拒绝创建终端：{e}"));
        }
        Err(_) => {
            return OpenOutcome::Error(format!(
                "发送 PTY 请求超时（{secs} 秒无响应），请重试"
            ));
        }
    }
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                return OpenOutcome::Error(format!(
                    "服务器创建终端超时（{secs} 秒无响应），请重试"
                ));
            }
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::Failure) => {
                    return OpenOutcome::Error(
                        "服务器拒绝创建终端（PTY）".to_string(),
                    );
                }
                Some(ChannelMsg::Data { data }) => {
                    early_output.push(data.to_vec());
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    early_output.push(data.to_vec());
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    *early_exit = Some(exit_status as i32);
                }
                Some(ChannelMsg::Close) | None => {
                    return OpenOutcome::Error(
                        "SSH 通道在创建终端前已关闭".to_string(),
                    );
                }
                Some(_) => {}
            },
            ctrl = control_rx.recv() => match ctrl {
                Some(SessionControl::Close) | None => {
                    return OpenOutcome::Closed;
                }
                Some(SessionControl::Resize { cols, rows }) => {
                    *pending_resize = Some((cols.max(1), rows.max(1)));
                }
                Some(SessionControl::ResetTerminal) => {}
            },
            input = input_rx.recv() => {
                if input.is_none() {
                    return OpenOutcome::Closed;
                }
            },
        }
    }
    // Stage 3: shell request, want_reply=false — do not wait for
    // Success; prompt data (or a Failure in the pump) is the reply.
    notice("请求 shell…".to_string());
    match tokio::time::timeout(remaining!(), channel.request_shell(false)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return OpenOutcome::Error(format!("服务器拒绝启动 shell：{e}"));
        }
        Err(_) => {
            return OpenOutcome::Error(format!(
                "发送 shell 请求超时（{secs} 秒无响应），请重试"
            ));
        }
    }
    notice("shell 已打开，等待提示符…".to_string());
    // Resize that arrived while opening: apply now if it differs.
    if let Some((cols2, rows2)) = pending_resize.take() {
        if (cols2, rows2) != (cols, rows) {
            let _ = tokio::time::timeout(
                remaining!(),
                channel.window_change(cols2, rows2, 0, 0),
            )
            .await;
        }
    }
    OpenOutcome::Channel(channel)
}

/// TCP connect (10s) + SSH handshake (15s) + authentication
/// (每次尝试 20s；等用户答提问不计）。每阶段写提示行。
/// Returns the handle and the accepted host-key fingerprint, or a
/// Chinese error message for the GUI.
async fn connect_and_auth(
    cfg: &SshConnect,
    auth: SshAuth,
    broker: Arc<PromptBroker>,
    notice: NoticeFn,
) -> Result<(SshHandle, String, Option<String>), String> {
    connect_and_auth_timed(cfg, auth, broker, notice, TCP_TIMEOUT, HANDSHAKE_TIMEOUT)
        .await
}

async fn connect_and_auth_timed(
    cfg: &SshConnect,
    auth: SshAuth,
    broker: Arc<PromptBroker>,
    notice: NoticeFn,
    tcp_timeout: Duration,
    handshake_timeout: Duration,
) -> Result<(SshHandle, String, Option<String>), String> {
    let data_dir = crate::yt::data_dir();
    std::fs::create_dir_all(&data_dir).map_err(|e| {
        format!("无法创建数据目录 {}：{e}", data_dir.display())
    })?;
    let fingerprint = Arc::new(StdMutex::new(None));
    let refusal = Arc::new(StdMutex::new(None));
    let banner = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        known_hosts: data_dir.join("known_hosts"),
        broker: broker.clone(),
        fingerprint: fingerprint.clone(),
        refusal: refusal.clone(),
        banner: banner.clone(),
    };
    let config = Arc::new(ClientConfig {
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        nodelay: true,
        ..ClientConfig::default()
    });
    notice(format!(
        "正在连接 {}@{}:{}（解析并建立 TCP 连接，{} 秒超时）…",
        cfg.user,
        cfg.host,
        cfg.port,
        tcp_timeout.as_secs()
    ));
    let socket = tokio::time::timeout(
        tcp_timeout,
        tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| {
        format!(
            "TCP 连接 {}:{} 超时（{} 秒），请检查主机地址、端口和网络",
            cfg.host,
            cfg.port,
            tcp_timeout.as_secs()
        )
    })?
    .map_err(|e| {
        format!(
            "无法连接到 {}:{}，请检查主机地址、端口和网络（{e}）",
            cfg.host, cfg.port
        )
    })?;
    notice(format!(
        "TCP 已连接，SSH 握手（{} 秒超时）…",
        handshake_timeout.as_secs()
    ));
    let mut handle = tokio::time::timeout(
        handshake_timeout,
        client::connect_stream(config, socket, handler),
    )
    .await
    .map_err(|_| {
        format!(
            "SSH 握手超时（{} 秒无响应），服务器可能不是 SSH 服务或被防火墙拦截",
            handshake_timeout.as_secs()
        )
    })?
    .map_err(|e| {
        if let Some(reason) =
            refusal.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            reason
        } else {
            format!("SSH 握手失败：服务器可能不是 SSH 服务，或网络不稳定（{e}）")
        }
    })?;
    notice(format!("握手完成，认证 {}@{}…", cfg.user, cfg.host));
    authenticate(&mut handle, cfg, auth, &broker, &notice).await?;
    let fingerprint = fingerprint
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    let banner = banner.lock().unwrap_or_else(|e| e.into_inner()).take();
    Ok((handle, fingerprint, banner))
}

async fn authenticate(
    handle: &mut SshHandle,
    cfg: &SshConnect,
    auth: SshAuth,
    broker: &Arc<PromptBroker>,
    notice: &NoticeFn,
) -> Result<(), String> {
    match auth {
        SshAuth::Auto => authenticate_auto(handle, cfg, broker, notice).await,
        // 空密码等同无凭据：走 Auto（agent/默认密钥/弹窗），
        // 不再拿空密码去试然后静默等（0.16.4 挂死根因之一）。
        SshAuth::Password(password) if password.is_empty() => {
            authenticate_auto(handle, cfg, broker, notice).await
        }
        SshAuth::Password(password) => {
            notice("尝试密码认证…".to_string());
            let mut password = Zeroizing::new(password);
            for attempt in 0..2 {
                let result = auth_step(
                    "密码认证",
                    handle.authenticate_password(cfg.user.clone(), password.as_str()),
                )
                .await?;
                if result.success() {
                    return Ok(());
                }
                if attempt == 0 {
                    // Rejected once: ask the user (maybe a typo), then
                    // keyboard-interactive gets its chance below.
                    notice("密码被拒绝，等待输入密码…".to_string());
                    match broker
                        .ask(|request_id| SshPrompt::Password { request_id })
                        .await
                    {
                        Some(ConnectionPromptReply::Answers(mut answers))
                            if !answers.is_empty() =>
                        {
                            password = std::mem::take(&mut answers[0].0);
                            continue;
                        }
                        _ => return Err("密码错误，请检查密码后重试".to_string()),
                    }
                }
            }
            // Last resort: keyboard-interactive with the same password
            // (some servers only offer that method).
            if keyboard_interactive(handle, cfg, &password).await? {
                return Ok(());
            }
            Err("密码错误，请检查密码后重试".to_string())
        }
        SshAuth::Key { path, passphrase } => {
            let mut passphrase = passphrase.map(Zeroizing::new);
            let key = loop {
                match russh::keys::load_secret_key(
                    &path,
                    passphrase.as_ref().map(|p| p.as_str()),
                ) {
                    Ok(key) => break key,
                    Err(e) => {
                        // Encrypted key / wrong passphrase: prompt once.
                        if passphrase.is_some() {
                            return Err(format!(
                                "无法读取私钥文件 {}（口令错误或文件损坏：{e}）",
                                path.display()
                            ));
                        }
                        match broker
                            .ask(|request_id| SshPrompt::Passphrase {
                                request_id,
                                key_path: path.clone(),
                            })
                            .await
                        {
                            Some(ConnectionPromptReply::Answers(mut answers))
                                if !answers.is_empty() =>
                            {
                                passphrase =
                                    Some(std::mem::take(&mut answers[0].0));
                            }
                            _ => {
                                return Err(format!(
                                    "无法读取私钥文件 {}：{e}",
                                    path.display()
                                ))
                            }
                        }
                    }
                }
            };
            let hash_alg = if key.algorithm().is_rsa() {
                Some(HashAlg::Sha256)
            } else {
                None
            };
            notice(format!("尝试私钥认证 {}…", path.display()));
            let result = auth_step(
                "私钥认证",
                handle.authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                ),
            )
            .await?;
            if result.success() {
                Ok(())
            } else {
                Err("服务器拒绝了该私钥，请检查密钥文件是否正确".to_string())
            }
        }
        SshAuth::KeyContent {
            content,
            passphrase,
        } => {
            let content = Zeroizing::new(content);
            let key = russh::keys::decode_secret_key(
                &content,
                passphrase.as_deref(),
            )
            .map_err(|e| {
                format!("无法解析钥匙串里的私钥内容（口令错误或内容损坏：{e}）")
            })?;
            let hash_alg = if key.algorithm().is_rsa() {
                Some(HashAlg::Sha256)
            } else {
                None
            };
            notice("尝试钥匙串私钥认证…".to_string());
            let result = auth_step(
                "私钥认证",
                handle.authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                ),
            )
            .await?;
            if result.success() {
                Ok(())
            } else {
                Err("服务器拒绝了该私钥，请检查钥匙串里的密钥是否正确".to_string())
            }
        }
    }
}

/// 0.16.4 Auto 认证（无显式凭据，学 OpenSSH）：ssh-agent →
/// ~/.ssh 默认密钥 → 密码弹窗。每步写阶段行，绝不静默等待；
/// 加密的默认密钥跳过并注明（不弹口令，避免连环弹窗）。
async fn authenticate_auto(
    handle: &mut SshHandle,
    cfg: &SshConnect,
    broker: &Arc<PromptBroker>,
    notice: &NoticeFn,
) -> Result<(), String> {
    // 1) ssh-agent（Unix socket；Windows 无 agent 时跳过）。
    #[cfg(unix)]
    {
        use russh::keys::agent::{client::AgentClient, AgentIdentity};
        match tokio::time::timeout(Duration::from_secs(5), AgentClient::connect_env())
            .await
        {
            Ok(Ok(mut agent)) => {
                let identities = tokio::time::timeout(
                    Duration::from_secs(5),
                    agent.request_identities(),
                )
                .await;
                match identities {
                    Ok(Ok(list)) if !list.is_empty() => {
                        for identity in list {
                            let AgentIdentity::PublicKey { key, comment } = identity
                            else {
                                continue;
                            };
                            let label = if comment.is_empty() {
                                "ssh-agent 密钥".to_string()
                            } else {
                                format!("ssh-agent 密钥 {comment}")
                            };
                            notice(format!("尝试{label}…"));
                            let hash_alg = if key.algorithm().is_rsa() {
                                Some(HashAlg::Sha256)
                            } else {
                                None
                            };
                            let attempt = tokio::time::timeout(
                                AUTH_TIMEOUT,
                                handle.authenticate_publickey_with(
                                    cfg.user.clone(),
                                    key,
                                    hash_alg,
                                    &mut agent,
                                ),
                            )
                            .await;
                            match attempt {
                                Ok(Ok(result)) if result.success() => return Ok(()),
                                Ok(Ok(_)) => notice(format!("{label}被拒绝")),
                                Ok(Err(e)) => {
                                    notice(format!("{label}签名失败（{e}）"))
                                }
                                Err(_) => {
                                    return Err(format!(
                                        "ssh-agent 认证超时（{} 秒无响应），连接已中止",
                                        AUTH_TIMEOUT.as_secs()
                                    ))
                                }
                            }
                        }
                    }
                    _ => notice("ssh-agent 无可用密钥".to_string()),
                }
            }
            _ => notice("未检测到 ssh-agent".to_string()),
        }
    }
    #[cfg(not(unix))]
    notice("此平台跳过 ssh-agent".to_string());
    // 2) ~/.ssh 默认密钥。
    for path in default_key_paths() {
        let key = match russh::keys::load_secret_key(&path, None) {
            Ok(key) => key,
            Err(_) => {
                notice(format!(
                    "跳过 {}（加密或无法读取）",
                    path.display()
                ));
                continue;
            }
        };
        notice(format!("尝试默认密钥 {}…", path.display()));
        let hash_alg = if key.algorithm().is_rsa() {
            Some(HashAlg::Sha256)
        } else {
            None
        };
        let result = auth_step(
            "私钥认证",
            handle.authenticate_publickey(
                cfg.user.clone(),
                PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
            ),
        )
        .await?;
        if result.success() {
            return Ok(());
        }
        notice(format!("默认密钥 {} 被拒绝", path.display()));
    }
    // 3) 密码弹窗（立刻弹，不静默等）。
    notice("等待输入密码…".to_string());
    let password = match broker
        .ask(|request_id| SshPrompt::Password { request_id })
        .await
    {
        Some(ConnectionPromptReply::Answers(mut answers)) if !answers.is_empty() => {
            std::mem::take(&mut answers[0].0)
        }
        _ => {
            return Err(
                "未提供密码，且 ssh-agent/默认密钥均未通过认证".to_string()
            )
        }
    };
    let password = Zeroizing::new(password);
    notice("尝试密码认证…".to_string());
    let result = auth_step(
        "密码认证",
        handle.authenticate_password(cfg.user.clone(), password.as_str()),
    )
    .await?;
    if result.success() {
        return Ok(());
    }
    if keyboard_interactive(handle, cfg, &password).await? {
        return Ok(());
    }
    Err("密码错误，请检查密码后重试".to_string())
}

/// Keyboard-interactive: answer every prompt with the password
/// (the common single-password-prompt shape). True on success.
async fn keyboard_interactive(
    handle: &mut SshHandle,
    cfg: &SshConnect,
    password: &str,
) -> Result<bool, String> {
    let mut response = auth_step(
        "键盘交互认证",
        handle.authenticate_keyboard_interactive_start(cfg.user.clone(), None::<String>),
    )
    .await?;
    for _ in 0..8 {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts.iter().map(|_| password.to_string()).collect();
                response = auth_step(
                    "键盘交互认证",
                    handle.authenticate_keyboard_interactive_respond(answers),
                )
                .await?;
            }
        }
    }
    Ok(false)
}

fn split_input_chunks(bytes: Vec<u8>) -> Vec<Vec<u8>> {
    const CHUNK: usize = 4096;
    if bytes.len() <= CHUNK {
        return vec![bytes];
    }
    bytes.chunks(CHUNK).map(|c| c.to_vec()).collect()
}

/// Open a channel on a shared connection (SFTP subsystem helper).
pub async fn open_channel(
    shared: &Arc<AsyncMutex<SshHandle>>,
) -> Result<russh::Channel<russh::client::Msg>, String> {
    let guard = tokio::time::timeout(Duration::from_secs(15), shared.lock())
        .await
        .map_err(|_| "打开 SSH 通道超时".to_string())?;
    tokio::time::timeout(Duration::from_secs(15), guard.channel_open_session())
        .await
        .map_err(|_| "打开 SSH 通道超时".to_string())?
        .map_err(|e| format!("无法打开 SSH 通道：{e}"))
}

async fn hang_up_shared(shared: &Arc<AsyncMutex<SshHandle>>) {
    // Bounded lock wait: SFTP may be mid channel-open; teardown must
    // not hang behind it. After disconnect (which only enqueues),
    // poll is_closed so the goodbye actually reaches the socket
    // before the runtime drops.
    let Ok(guard) =
        tokio::time::timeout(Duration::from_secs(2), shared.lock()).await
    else {
        return;
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        guard.disconnect(Disconnect::ByApplication, "session ended", "en"),
    )
    .await;
    for _ in 0..40 {
        if guard.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_hands_handle_to_manager_and_keeps_connection_slot() {
        let session = connect(SshConnect {
            host: "127.0.0.1".to_string(),
            port: 1,
            user: "test".to_string(),
            auth: SshAuth::Password("test".to_string()),
            cols: 80,
            rows: 24,
        });
        assert!(session.connection.lock().unwrap().is_none());
        let (handle, remainder) = session.split();
        assert!(remainder.connection.lock().unwrap().is_none());
        // 0.16.4 先有阶段 Notice 行，最后才是 Error。
        let mut notices = Vec::new();
        let event = loop {
            let ev = handle
                .events
                .recv_timeout(Duration::from_secs(20))
                .expect("an event arrives within the timeout");
            match ev {
                TermEvent::Notice(line) => notices.push(line),
                other => break other,
            }
        };
        assert!(
            notices.iter().any(|l| l.contains("正在连接")),
            "stage notices missing: {notices:?}"
        );
        assert!(
            matches!(event, TermEvent::Error(_)),
            "expected TermEvent::Error, got {event:?}"
        );
    }

    #[test]
    fn refused_connection_reports_an_error_event() {
        let session = connect(SshConnect {
            host: "127.0.0.1".to_string(),
            port: 1,
            user: "test".to_string(),
            auth: SshAuth::Password("test".to_string()),
            cols: 80,
            rows: 24,
        });
        let event = loop {
            let ev = session
                .handle
                .events
                .recv_timeout(Duration::from_secs(20))
                .expect("an event arrives within the timeout");
            if !matches!(ev, TermEvent::Notice(_)) {
                break ev;
            }
        };
        match event {
            TermEvent::Error(message) => {
                assert!(
                    message.contains("127.0.0.1"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected TermEvent::Error, got {other:?}"),
        }
    }

    #[test]
    fn input_chunks_split_at_4kib() {
        assert_eq!(split_input_chunks(b"abc".to_vec()), vec![b"abc".to_vec()]);
        let big = vec![b'x'; 4096 * 2 + 17];
        let chunks = split_input_chunks(big);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 4096);
        assert_eq!(chunks[2].len(), 17);
    }

    #[tokio::test]
    async fn silent_server_handshake_times_out_with_stage_notices() {
        // 假服务器：接受 TCP 后一言不发，握手必须超时报错，
        // 不能无限挂在「正在连接…」（0.16.4）。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let (prompt_tx, _prompt_rx) = mpsc::sync_channel::<SshPrompt>(8);
        let broker = Arc::new(PromptBroker::new(prompt_tx));
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let lines2 = lines.clone();
        let notice: NoticeFn = Arc::new(move |line| {
            lines2.lock().unwrap().push(line);
        });
        let cfg = SshConnect {
            host: "127.0.0.1".to_string(),
            port,
            user: "test".to_string(),
            auth: SshAuth::Auto,
            cols: 80,
            rows: 24,
        };
        let err = connect_and_auth_timed(
            &cfg,
            SshAuth::Auto,
            broker,
            notice,
            Duration::from_secs(2),
            Duration::from_millis(300),
        )
        .await
        .err()
        .expect("silent server must time out");
        assert!(err.contains("握手超时"), "unexpected error: {err}");
        let lines = lines.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("正在连接")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("TCP 已连接")), "{lines:?}");
    }

    #[test]
    fn default_key_paths_only_existing_in_order() {
        // HOME 指向临时目录：只列存在的默认密钥，顺序固定。
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-ssh-keys-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join(".ssh")).unwrap();
        std::fs::write(tmp.join(".ssh/id_rsa"), "x").unwrap();
        std::fs::write(tmp.join(".ssh/id_ed25519"), "x").unwrap();
        let old = std::env::var_os("HOME");
        std::env::set_var("HOME", &tmp);
        let paths = default_key_paths();
        match old {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, ["id_ed25519", "id_rsa"]);
    }

    #[tokio::test]
    async fn prompt_broker_roundtrip_and_cancel() {
        let (tx, rx) = mpsc::sync_channel::<SshPrompt>(8);
        let broker = Arc::new(PromptBroker::new(tx));
        let broker2 = broker.clone();
        let ask = tokio::spawn(async move {
            broker2
                .ask(|request_id| SshPrompt::Password { request_id })
                .await
        });
        // recv_timeout would block the current-thread runtime and the
        // spawned ask() would never run; poll instead.
        let prompt = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.try_recv() {
                    Ok(prompt) => break prompt,
                    Err(mpsc::TryRecvError::Empty) => {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        panic!("prompt channel closed");
                    }
                }
            }
        })
        .await
        .unwrap();
        let SshPrompt::Password { request_id } = prompt else {
            panic!("expected password prompt");
        };
        broker.answer(
            request_id,
            ConnectionPromptReply::Answers(vec![ConnectionSecret::new(
                "pw".to_string(),
            )]),
        );
        let reply = ask.await.unwrap();
        assert!(matches!(reply, Some(ConnectionPromptReply::Answers(_))));
        broker.cancel_all();
        assert!(broker
            .ask(|request_id| SshPrompt::Password { request_id })
            .await
            .is_none());
    }

    // 0.16.11 本地 russh 服务端：密码认证 + PTY + shell 全序列。
    struct TestServer {
        stall_pty: bool,
    }
    impl russh::server::Handler for TestServer {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }
        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _term: &str,
            _col: u32,
            _row: u32,
            _pix_w: u32,
            _pix_h: u32,
            _modes: &[(Pty, u32)],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            if !self.stall_pty {
                let _ = session.channel_success(channel);
            }
            Ok(())
        }
        async fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let _ = session.channel_success(channel);
            let _ = session.data(channel, b"prompt$ ".to_vec());
            Ok(())
        }
        async fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            // Echo back so the full-session test can round-trip.
            let _ = session.data(channel, data.to_vec());
            Ok(())
        }
    }
    struct TestClient;
    impl client::Handler for TestClient {
        type Error = russh::Error;
        async fn check_server_key(
            &mut self,
            _key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    async fn spawn_test_server(stall_pty: bool) -> u16 {
        use ssh_key::rand_core::UnwrapErr;
        let mut rng = UnwrapErr(ssh_key::getrandom::SysRng);
        let host_key =
            ssh_key::PrivateKey::random(&mut rng, ssh_key::Algorithm::Ed25519)
                .unwrap();
        let mut config = russh::server::Config::default();
        config.keys.push(host_key);
        config.auth_rejection_time = Duration::from_millis(10);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = russh::server::run_stream(
                Arc::new(config),
                socket,
                TestServer { stall_pty },
            )
            .await;
        });
        port
    }

    async fn test_handle(stall_pty: bool) -> Arc<AsyncMutex<Handle<TestClient>>> {
        let port = spawn_test_server(stall_pty).await;
        let mut handle = client::connect(
            Arc::new(ClientConfig::default()),
            ("127.0.0.1", port),
            TestClient,
        )
        .await
        .unwrap();
        assert!(handle
            .authenticate_password("test", "test")
            .await
            .unwrap()
            .success());
        Arc::new(AsyncMutex::new(handle))
    }

    #[tokio::test]
    async fn open_shell_reaches_prompt_with_stage_notices() {
        let shared = test_handle(false).await;
        let (_ctl_tx, mut control_rx) =
            tokio::sync::mpsc::unbounded_channel::<SessionControl>();
        let (_in_tx, mut input_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let lines2 = lines.clone();
        let notice: NoticeFn = Arc::new(move |line| {
            lines2.lock().unwrap().push(line);
        });
        let mut pending = None;
        let mut early = Vec::new();
        let mut early_exit = None;
        let outcome = open_shell(
            &shared,
            (80, 24),
            &mut control_rx,
            &mut input_rx,
            &mut pending,
            &mut early,
            &mut early_exit,
            &notice,
            Duration::from_secs(5),
        )
        .await;
        let mut channel = match outcome {
            OpenOutcome::Channel(c) => c,
            OpenOutcome::Closed => panic!("closed"),
            OpenOutcome::Error(e) => panic!("error: {e}"),
        };
        let lines = lines.lock().unwrap();
        for stage in ["打开会话通道", "请求 PTY", "请求 shell", "shell 已打开"] {
            assert!(lines.iter().any(|l| l.contains(stage)), "{stage}: {lines:?}");
        }
        drop(lines);
        let mut got: Vec<u8> = early.concat();
        while got.len() < 8 {
            match tokio::time::timeout(Duration::from_secs(5), channel.wait())
                .await
                .expect("prompt within timeout")
            {
                Some(ChannelMsg::Data { data }) => got.extend_from_slice(&data),
                Some(_) => {}
                None => break,
            }
        }
        assert_eq!(got, b"prompt$ ");
    }

    #[tokio::test]
    async fn open_shell_pty_stall_times_out() {
        // 服务端收 PTY 请求但永不回 Success：open_shell 必须在
        // 总超时内报错并点名阶段，不能无限挂（0.16.11）。
        let shared = test_handle(true).await;
        let (_ctl_tx, mut control_rx) =
            tokio::sync::mpsc::unbounded_channel::<SessionControl>();
        let (_in_tx, mut input_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let notice: NoticeFn = Arc::new(|_| {});
        let mut pending = None;
        let mut early = Vec::new();
        let mut early_exit = None;
        let started = tokio::time::Instant::now();
        let outcome = open_shell(
            &shared,
            (80, 24),
            &mut control_rx,
            &mut input_rx,
            &mut pending,
            &mut early,
            &mut early_exit,
            &notice,
            Duration::from_millis(400),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
        match outcome {
            OpenOutcome::Error(e) => {
                assert!(e.contains("创建终端超时"), "{e}");
            }
            _ => panic!("expected timeout error"),
        }
    }

    #[test]
    fn full_session_connect_shell_prompt_echo_roundtrip() {
        // 0.16.12 回归：0.16.11 pump 第一轮 select! 构造
        // sleep_until(eof_deadline.unwrap()) 时 eof_deadline
        // 还是 None，pump 线程 panic，shell 已打开却永远
        // 等不到提示符。open_shell 单测测不到 pump，必须
        // 走 connect() 全会话：连接→认证→shell→提示符→
        // 输入 echo 回环。
        let _home_guard = crate::yt::lock_test_home();
        let tmp = std::env::temp_dir().join(format!(
            "hapcd-ssh-e2e-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &tmp);

        // 本地 russh 服务端跑在自己的 runtime 线程里。
        let (port_tx, port_rx) = mpsc::channel::<u16>();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let port = spawn_test_server(false).await;
                let _ = port_tx.send(port);
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        });
        let port = port_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("test server starts");

        let session = connect(SshConnect {
            host: "127.0.0.1".to_string(),
            port,
            user: "test".to_string(),
            auth: SshAuth::Password("test".to_string()),
            cols: 80,
            rows: 24,
        });
        let (handle, remainder) = session.split();

        // 回答未知主机密钥提问（信任并保存到临时 HOME）。
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut connected = false;
        let mut output: Vec<u8> = Vec::new();
        let mut sent_echo = false;
        while std::time::Instant::now() < deadline {
            while let Ok(prompt) = remainder.prompts.try_recv() {
                match prompt {
                    SshPrompt::UnknownHost { request_id, .. }
                    | SshPrompt::HostKeyChanged { request_id, .. } => {
                        remainder
                            .answer(request_id, ConnectionPromptReply::TrustAndSave);
                    }
                    other => panic!("unexpected prompt: {other:?}"),
                }
            }
            match handle
                .events
                .recv_timeout(Duration::from_millis(100))
            {
                Ok(TermEvent::Connected) => connected = true,
                Ok(TermEvent::Output(bytes)) => {
                    output.extend_from_slice(&bytes);
                    if !sent_echo
                        && output
                            .windows(8)
                            .any(|w| w == b"prompt$ ")
                    {
                        handle.input.send(b"echo hi\n".to_vec()).unwrap();
                        sent_echo = true;
                    }
                    if sent_echo
                        && output
                            .windows(8)
                            .filter(|w| *w == b"echo hi\n")
                            .count()
                            >= 1
                    {
                        break;
                    }
                }
                Ok(TermEvent::Error(e)) => panic!("session error: {e}"),
                Ok(TermEvent::Exited(code)) => {
                    panic!("session exited early: {code:?}, output={output:?}")
                }
                Ok(TermEvent::Notice(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("event channel closed, output={output:?}")
                }
            }
        }
        let _ = handle.control.send(SessionControl::Close);
        match old_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(connected, "Connected event must arrive");
        assert!(
            output.windows(8).any(|w| w == b"prompt$ "),
            "prompt must arrive through the pump: {output:?}"
        );
        assert!(
            output.windows(8).any(|w| w == b"echo hi\n"),
            "echo roundtrip must arrive through the pump: {output:?}"
        );
    }
}
