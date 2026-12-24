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
//!   unanswered. TCP connect timeout 15s, handshake+auth bounded by
//!   the prompt-aware overall flow (prompts wait for the user; the
//!   Close control cancels at any point).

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

/// How to log in to the host. Debug is manual: secrets never print.
#[derive(Clone)]
pub enum SshAuth {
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
        runtime.block_on(run(
            cfg,
            broker,
            event_tx,
            pending_activity,
            input_rx,
            control_rx,
            connection,
        ));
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
    let auth = std::mem::replace(
        &mut cfg.auth,
        SshAuth::Password(String::new()),
    );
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
    let connect_fut = connect_and_auth(&cfg, auth, broker.clone());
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
            done.store(true, Ordering::Relaxed);
            let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(message));
            return;
        }
    };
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
            _ = tokio::time::sleep_until(eof_deadline.unwrap()),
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

/// Open session channel + PTY + shell, waiting for Success/Failure
/// at each stage (15s per stage), responsive to Close throughout.
/// Pre-shell input is discarded; resizes fold into the PTY size or
/// are applied right after the shell opens; early output/exit are
/// handed back to the caller.
#[allow(clippy::too_many_arguments)]
async fn open_shell(
    shared: &Arc<AsyncMutex<SshHandle>>,
    initial_size: (u32, u32),
    control_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionControl>,
    input_rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    pending_resize: &mut Option<(u32, u32)>,
    early_output: &mut Vec<Vec<u8>>,
    early_exit: &mut Option<i32>,
) -> OpenOutcome {
    // Stage 1: channel open (lock held only for this).
    let channel = {
        let guard = shared.lock().await;
        let open_fut = guard.channel_open_session();
        tokio::pin!(open_fut);
        let deadline = tokio::time::sleep(Duration::from_secs(15));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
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
                },
                input = input_rx.recv() => {
                    if input.is_none() {
                        return OpenOutcome::Closed;
                    }
                },
                _ = &mut deadline => {
                    return OpenOutcome::Error(
                        "打开 SSH 会话通道超时（15 秒）".to_string(),
                    );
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
    // Stage 2: PTY, then Stage 3: shell — same wait shape.
    for (stage, request) in [
        ("创建终端", 0u8),
        ("启动 shell", 1u8),
    ] {
        let send_result = if request == 0 {
            channel
                .request_pty(true, "xterm-256color", cols, rows, 0, 0, &modes)
                .await
        } else {
            channel.request_shell(true).await
        };
        if let Err(e) = send_result {
            return OpenOutcome::Error(format!("服务器拒绝{stage}：{e}"));
        }
        let deadline = tokio::time::sleep(Duration::from_secs(15));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                msg = channel.wait() => match msg {
                    Some(ChannelMsg::Success) => break,
                    Some(ChannelMsg::Failure) => {
                        return OpenOutcome::Error(format!(
                            "服务器拒绝{stage}"
                        ));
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
                        return OpenOutcome::Error(format!(
                            "SSH 通道在{stage}前已关闭"
                        ));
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
                },
                input = input_rx.recv() => {
                    if input.is_none() {
                        return OpenOutcome::Closed;
                    }
                },
                _ = &mut deadline => {
                    return OpenOutcome::Error(format!(
                        "服务器{stage}超时（15 秒）"
                    ));
                },
            }
        }
    }
    // Resize that arrived while opening: apply now if it differs.
    if let Some((cols2, rows2)) = pending_resize.take() {
        if (cols2, rows2) != (cols, rows) {
            let _ = channel.window_change(cols2, rows2, 0, 0).await;
        }
    }
    OpenOutcome::Channel(channel)
}

/// TCP connect (15s timeout) + SSH handshake + authentication.
/// Returns the handle and the accepted host-key fingerprint, or a
/// Chinese error message for the GUI.
async fn connect_and_auth(
    cfg: &SshConnect,
    auth: SshAuth,
    broker: Arc<PromptBroker>,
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
    let socket = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| {
        format!(
            "无法连接到 {}:{}，请检查主机地址、端口和网络",
            cfg.host, cfg.port
        )
    })?
    .map_err(|e| {
        format!(
            "无法连接到 {}:{}，请检查主机地址、端口和网络（{e}）",
            cfg.host, cfg.port
        )
    })?;
    let mut handle = client::connect_stream(config, socket, handler)
        .await
        .map_err(|e| {
            if let Some(reason) =
                refusal.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                reason
            } else {
                format!("SSH 握手失败：服务器可能不是 SSH 服务，或网络不稳定（{e}）")
            }
        })?;

    authenticate(&mut handle, cfg, auth, &broker).await?;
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
) -> Result<(), String> {
    match auth {
        SshAuth::Password(password) => {
            let mut password = Zeroizing::new(password);
            for attempt in 0..2 {
                let result = handle
                    .authenticate_password(cfg.user.clone(), password.as_str())
                    .await
                    .map_err(|e| format!("登录失败：{e}"))?;
                if result.success() {
                    return Ok(());
                }
                if attempt == 0 {
                    // Rejected once: ask the user (maybe a typo), then
                    // keyboard-interactive gets its chance below.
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
            let result = handle
                .authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                )
                .await
                .map_err(|e| format!("私钥认证失败：{e}"))?;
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
            let result = handle
                .authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                )
                .await
                .map_err(|e| format!("私钥认证失败：{e}"))?;
            if result.success() {
                Ok(())
            } else {
                Err("服务器拒绝了该私钥，请检查钥匙串里的密钥是否正确".to_string())
            }
        }
    }
}

/// Keyboard-interactive: answer every prompt with the password
/// (the common single-password-prompt shape). True on success.
async fn keyboard_interactive(
    handle: &mut SshHandle,
    cfg: &SshConnect,
    password: &str,
) -> Result<bool, String> {
    let mut response = handle
        .authenticate_keyboard_interactive_start(cfg.user.clone(), None::<String>)
        .await
        .map_err(|e| format!("登录失败：{e}"))?;
    for _ in 0..8 {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts.iter().map(|_| password.to_string()).collect();
                response = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(|e| format!("登录失败：{e}"))?;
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
        let event = handle
            .events
            .recv_timeout(Duration::from_secs(20))
            .expect("an event arrives within the timeout");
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
        let event = session
            .handle
            .events
            .recv_timeout(Duration::from_secs(20))
            .expect("an event arrives within the timeout");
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
}
