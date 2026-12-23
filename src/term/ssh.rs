//! SSH session wrapping the vendored shellrs-ssh crate.
//!
//! Contract: `connect(SshConnect) -> SshSession` returns immediately; the
//! connection runs on a worker thread that owns a current-thread tokio
//! runtime. The GUI drains `SshSession::handle.events` on Tick (same
//! `SessionHandle` shape as the local PTY session) and answers host-key /
//! credential questions arriving on `SshSession::prompts` via
//! `SshSession::answer`.
//!
//! Notes on the wiring, for the next reader:
//! - Secrets are held only in memory, in a `GivenSecrets` pre-filled
//!   with exactly what the caller passed (`SecretRef::password` for the
//!   password, `SecretRef::passphrase` for a key passphrase). Nothing is
//!   read from a keychain and nothing is persisted.
//! - `known_hosts` lives under HapCD's own data dir
//!   (`crate::yt::data_dir()`), never `~/.ssh/known_hosts`. The connector
//!   is also told `with_default_key_dir(None)` so no `~/.ssh` key is ever
//!   tried as a fallback.
//! - `HostLogin::shell_only` is `false`: Phase 2 opens SFTP channels on
//!   this same connection.
//! - The pump does NOT match on `russh::ChannelMsg`: russh is not a direct
//!   dependency of hapcd and `Cargo.toml` is out of scope for this file, so
//!   the message enum cannot be named here. Instead the channel is
//!   `split()` into a read half (whose `make_reader()` yields the shell's
//!   stdout as `AsyncRead`) and a write half (`data_bytes` /
//!   `window_change` / `close` — the same calls `write_shell` /
//!   `resize_pty` delegate to). Observable behaviour is identical except
//!   one thing: the shell's numeric exit status is not visible through the
//!   reader, so the session always ends as `Exited(None)` ("unknown").

use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use shellrs_ssh::{
    AuthError, AuthenticationRequest, ChannelError, ConnectError, ConnectionPrompt,
    ConnectionPromptKind, ConnectionPromptReply, HostLogin, KnownHostsError, LoginMethod,
    LoginRoute, MissingCredential, PasswordWanted, PtySize, SecretRef, SecretSource,
    SharedSecretSource, SshConnectionConfig, SshConnector, SshHandle, SshPrompts, find_cause,
    is_network_error, open_shell,
};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroizing;

use super::session::{send_event, SessionControl, SessionHandle, TermEvent};

/// How to log in to the host.
#[derive(Debug, Clone)]
pub enum SshAuth {
    /// Password login; the password is held in memory only, for this session.
    Password(String),
    /// One private key file, plus its passphrase when the key is encrypted.
    Key {
        path: PathBuf,
        passphrase: Option<String>,
    },
}

/// Everything one SSH connection needs. `cols` / `rows` are the PTY size
/// the shell is opened with.
#[derive(Debug, Clone)]
pub struct SshConnect {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SshAuth,
    pub cols: u32,
    pub rows: u32,
}

/// A question the connection cannot answer itself. The GUI shows it and
/// answers with `SshSession::answer(request_id, reply)`.
#[derive(Debug, Clone)]
pub enum SshPrompt {
    /// The host's key has never been seen: show host/port/algorithm/
    /// fingerprint and let the user trust it (or not).
    UnknownHost {
        request_id: u64,
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
    },
    /// The host's key differs from the saved one(s): show the new
    /// fingerprint and the saved one(s).
    HostKeyChanged {
        request_id: u64,
        host: String,
        port: u16,
        fingerprint: String,
        old_fingerprints: Vec<String>,
    },
    /// The server wants the login password (e.g. the saved one was
    /// rejected). Answer with `ConnectionPromptReply::Answers` holding one
    /// `ConnectionSecret`, or `Cancel`.
    Password { request_id: u64 },
    /// The private key needs its passphrase. Answer the same way as
    /// `Password`.
    Passphrase { request_id: u64, key_path: PathBuf },
}

/// A live (or connecting) SSH session: the GUI-side handle plus the prompt
/// channel. The connection itself runs on a worker thread.
pub struct SshSession {
    pub handle: SessionHandle,
    pub prompts: mpsc::Receiver<SshPrompt>,
    /// Filled by the worker thread once `connect` succeeds: the shared
    /// connection handle SFTP opens channels on, the host-key fingerprint
    /// (resume records are verified against it) and the `user@host:port`
    /// endpoint. `None` while connecting, or when the connection failed.
    pub connection: Arc<std::sync::Mutex<Option<SshConnection>>>,
    broker: Arc<SshPrompts>,
}

/// The shareable half of a live SSH connection: what SFTP needs.
///
/// The russh `Handle` is not `Clone`, so it lives behind
/// `Arc<tokio::sync::Mutex<..>>`: the terminal worker holds one clone for
/// its shell, the SFTP worker holds another for its channels, and both
/// lock it only for the duration of one channel open / hang-up. Cloning
/// this struct clones the `Arc`s and the strings, never the handle.
#[derive(Clone)]
pub struct SshConnection {
    pub handle: Arc<AsyncMutex<SshHandle>>,
    pub fingerprint: String,
    pub endpoint: String,
}

/// The half of an [`SshSession`] the GUI keeps after the terminal I/O
/// handle moves into `TermSessions` ([`SshSession::split`]): the prompt
/// channel (with its broker, for answering) and the connection slot.
pub struct SshRemainder {
    pub prompts: mpsc::Receiver<SshPrompt>,
    pub connection: Arc<std::sync::Mutex<Option<SshConnection>>>,
    broker: Arc<SshPrompts>,
}

impl SshRemainder {
    /// Answer a prompt the GUI received on `prompts`. Unknown or already
    /// answered ids are ignored.
    pub fn answer(&self, request_id: u64, reply: ConnectionPromptReply) {
        self.broker.respond(request_id, reply);
    }
}

/// A `SecretSource` holding exactly the secrets the caller passed, in
/// memory only (`Zeroizing`, wiped on drop). Anything it does not hold
/// comes back as `None`, and the crate then asks the GUI through the
/// prompt channel instead of failing.
struct GivenSecrets {
    /// `SecretRef::password(user, host, port)` -> password.
    password: Option<(SecretRef, Zeroizing<String>)>,
    /// `SecretRef::passphrase(key path)` -> passphrase.
    passphrase: Option<(SecretRef, Zeroizing<String>)>,
}

impl SecretSource for GivenSecrets {
    fn secret(&self, secret: &SecretRef) -> anyhow::Result<Option<Zeroizing<String>>> {
        for held in [&self.password, &self.passphrase] {
            if let Some((reference, value)) = held {
                if reference == secret {
                    return Ok(Some(value.clone()));
                }
            }
        }
        Ok(None)
    }
}

impl SshSession {
    /// Split the terminal I/O handle off for `TermSessions::add_ssh`; the
    /// remainder keeps the prompt channel and the connection slot, so the
    /// GUI can still answer host-key / credential questions and open SFTP
    /// on the same connection afterwards. (Answering lives on the
    /// remainder — `SshRemainder::answer` — since the session itself is
    /// consumed by the split.)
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

/// Start an SSH connection and return immediately. The connection, the
/// shell and the byte pump run on a worker thread; outcomes arrive as
/// `TermEvent`s on the returned handle, questions as `SshPrompt`s on
/// `prompts`.
pub fn connect(cfg: SshConnect) -> SshSession {
    let (event_tx, event_rx) = mpsc::channel::<TermEvent>();
    // 未读活动计数：发送事件时先加一，GUI drain 后清零（活动轨徽标用）。
    let pending_activity = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let (control_tx, control_rx) = mpsc::channel::<SessionControl>();
    let (prompt_tx, prompt_rx) = mpsc::sync_channel::<SshPrompt>(8);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let done = Arc::new(AtomicBool::new(false));

    // The broker's events callback: translate the crate's prompt into our
    // own and hand it to the GUI without blocking. A full or disconnected
    // channel returns false, which makes the connection fail as
    // `ViewClosed` rather than hang.
    let events_cb: Arc<dyn Fn(ConnectionPrompt) -> bool + Send + Sync> =
        Arc::new(move |prompt: ConnectionPrompt| {
            let request_id = prompt.request_id();
            let ssh_prompt = match prompt.kind() {
                ConnectionPromptKind::UnknownHost(unknown) => SshPrompt::UnknownHost {
                    request_id,
                    host: unknown.host().to_string(),
                    port: unknown.port(),
                    algorithm: unknown.algorithm().to_string(),
                    fingerprint: unknown.fingerprint().to_string(),
                },
                ConnectionPromptKind::HostKeyChanged(changed) => SshPrompt::HostKeyChanged {
                    request_id,
                    host: changed.host().to_string(),
                    port: changed.port(),
                    fingerprint: changed.fingerprint().to_string(),
                    old_fingerprints: changed.old_fingerprints().to_vec(),
                },
                ConnectionPromptKind::Authentication(auth) => match auth.request() {
                    AuthenticationRequest::Password { .. } => {
                        SshPrompt::Password { request_id }
                    }
                    AuthenticationRequest::Passphrase { key_path, .. } => {
                        SshPrompt::Passphrase {
                            request_id,
                            key_path: key_path.clone(),
                        }
                    }
                    // Keyboard-interactive has no dedicated variant in
                    // Phase 1: it usually asks for the password, so the
                    // GUI shows the password dialog and the answer (one
                    // secret per field, in order) still applies.
                    AuthenticationRequest::KeyboardInteractive { .. } => {
                        SshPrompt::Password { request_id }
                    }
                },
            };
            prompt_tx.try_send(ssh_prompt).is_ok()
        });
    let broker = Arc::new(SshPrompts::new(events_cb, shutdown_rx));
    // The connection slot: still None while connecting; the worker fills
    // it with the shared handle + fingerprint once connect succeeds, so
    // the GUI (SFTP tab) can pick it up without touching the worker.
    let connection: Arc<std::sync::Mutex<Option<SshConnection>>> =
        Arc::new(std::sync::Mutex::new(None));

    let session = SshSession {
        handle: SessionHandle::new(event_rx, input_tx, control_tx, pending_activity.clone()),
        prompts: prompt_rx,
        connection: connection.clone(),
        broker: broker.clone(),
    };

    let done_flag = done.clone();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => {
                let _ = send_event(&event_tx, &pending_activity, TermEvent::Error("无法启动终端运行时".to_string()));
                return;
            }
        };
        runtime.block_on(run(
            cfg, broker, shutdown_tx, done_flag, event_tx, pending_activity, input_rx, control_rx, connection,
        ));
        done.store(true, Ordering::Relaxed);
    });

    session
}

/// The worker thread's whole job: connect, open the shell, pump bytes
/// until the channel ends or the GUI closes it.
#[allow(clippy::too_many_arguments)]
async fn run(
    cfg: SshConnect,
    broker: Arc<SshPrompts>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    done: Arc<AtomicBool>,
    event_tx: mpsc::Sender<TermEvent>,
    pending_activity: Arc<std::sync::atomic::AtomicUsize>,
    input_rx_std: mpsc::Receiver<Vec<u8>>,
    control_rx_std: mpsc::Receiver<SessionControl>,
    connection: Arc<std::sync::Mutex<Option<SshConnection>>>,
) {
    // Secrets: only what the caller passed, kept in memory for this
    // connection. Anything the crate asks for that is not here comes back
    // as None and is asked of the GUI through the prompt channel instead.
    let (method, key_path, given) = match &cfg.auth {
        SshAuth::Password(password) => (
            LoginMethod::Password,
            None,
            GivenSecrets {
                password: Some((
                    SecretRef::password(cfg.user.clone(), cfg.host.clone(), cfg.port),
                    Zeroizing::new(password.clone()),
                )),
                passphrase: None,
            },
        ),
        SshAuth::Key { path, passphrase } => (
            LoginMethod::Key,
            Some(path.clone()),
            GivenSecrets {
                password: None,
                passphrase: passphrase.as_ref().map(|passphrase| {
                    (
                        SecretRef::passphrase(path),
                        Zeroizing::new(passphrase.clone()),
                    )
                }),
            },
        ),
    };
    let secrets: SharedSecretSource = Arc::new(given);

    let mut login = HostLogin::new(cfg.host.clone(), cfg.port, cfg.user.clone(), method);
    login.key_path = key_path;
    login.route = LoginRoute::Direct;
    // Must stay false: Phase 2 opens SFTP channels on this connection.
    login.shell_only = false;

    let data_dir = crate::yt::data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let connector =
        SshConnector::new(data_dir.join("known_hosts"), secrets).with_default_key_dir(None);
    let config = SshConnectionConfig::from(&login);

    // Bridge the GUI's std mpsc channels into tokio mpsc, on blocking
    // threads that poll with a timeout so they notice `done` and exit
    // shortly after the session ends.
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<SessionControl>();
    let done_input = done.clone();
    tokio::task::spawn_blocking(move || {
        while !done_input.load(Ordering::Relaxed) {
            match input_rx_std.recv_timeout(Duration::from_millis(200)) {
                Ok(bytes) => {
                    if input_tx.send(bytes).is_err() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    let done_control = done.clone();
    tokio::task::spawn_blocking(move || {
        while !done_control.load(Ordering::Relaxed) {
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

    // Connect, watching for Close while it runs. A resize that arrives
    // before the shell exists is remembered and applied right after the
    // shell opens. Cancelling the broker makes the connector's own
    // timeouts give up at once (prompt time does not count against them).
    let mut pending_resize: Option<(u32, u32)> = None;
    let connect_fut = connector.connect(&config, broker.clone());
    tokio::pin!(connect_fut);
    let connected = loop {
        tokio::select! {
            result = &mut connect_fut => break result,
            ctrl = control_rx.recv() => match ctrl {
                Some(SessionControl::Close) => {
                    broker.cancel_all();
                    let _ = shutdown_tx.send(true);
                    let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
                    return;
                }
                Some(SessionControl::Resize { cols, rows }) => {
                    pending_resize = Some((cols, rows));
                }
                None => {
                    // The GUI dropped the control sender: give up.
                    broker.cancel_all();
                    let _ = shutdown_tx.send(true);
                    let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
                    return;
                }
            },
        }
    };
    let (handle, fingerprint) = match connected {
        Ok(pair) => pair,
        Err(error) => {
            if matches!(
                find_cause::<ConnectError>(&error),
                Some(ConnectError::Cancelled)
            ) {
                // The user closed the tab while connecting: quiet end.
                let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
            } else {
                let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(describe_error(&error)));
            }
            return;
        }
    };
    // The connection is up: share the handle before opening the shell, so
    // SFTP can open channels on it while the shell runs. russh's Handle
    // is not Clone, so it lives in Arc<Mutex<..>> from here on; hang-up
    // goes through `hang_up_shared`, which borrows it instead of taking
    // it by value (what `hang_up` wants). The fingerprint and endpoint
    // go into the same slot for the SFTP resume journal.
    let shared = Arc::new(AsyncMutex::new(handle));
    if let Ok(mut slot) = connection.lock() {
        *slot = Some(SshConnection {
            handle: shared.clone(),
            fingerprint,
            endpoint: format!("{}@{}:{}", cfg.user, cfg.host, cfg.port),
        });
    }

    let size = PtySize {
        columns: cfg.cols,
        rows: cfg.rows,
        width: 0,
        height: 0,
    };
    let channel = {
        let guard = shared.lock().await;
        open_shell(&guard, "xterm-256color", size).await
    };
    let channel = match channel {
        Ok(channel) => channel,
        Err(error) => {
            let _ = send_event(&event_tx, &pending_activity, TermEvent::Error(describe_error(&error)));
            hang_up_shared(&shared, "shell failed to open").await;
            return;
        }
    };
    // Split the channel so reading, writing and resizing can proceed
    // concurrently: the reader owns the read half, a writer task owns
    // the write half (0.9.5). The writer is separate so a large paste
    // blocked in `data_bytes` (channel window full) never stops the
    // pump from reading output — the old single-task pump awaited the
    // whole paste inline, and echo filling the window while input was
    // blocked is the classic mutual-wait. Input is split into 4KiB
    // chunks and control (resize/close) is checked between chunks, so
    // neither waits behind a whole paste. Cancelling a `data_bytes`
    // future in a select could re-send a prefix, which is why the
    // writer awaits each chunk to completion instead.
    let (mut read_half, write_half) = channel.split();
    if let Some((cols, rows)) = pending_resize {
        let _ = write_half.window_change(cols, rows, 0, 0).await;
    }
    let (writer_input_tx, mut writer_input_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (writer_control_tx, mut writer_control_rx) =
        tokio::sync::mpsc::unbounded_channel::<SessionControl>();
    let writer = tokio::spawn(async move {
        let mut pending: std::collections::VecDeque<Vec<u8>> =
            std::collections::VecDeque::new();
        loop {
            // Control first between chunks: a close/resize queued during
            // a paste takes effect at the next chunk boundary.
            match writer_control_rx.try_recv() {
                Ok(SessionControl::Resize { cols, rows }) => {
                    let _ = write_half.window_change(cols, rows, 0, 0).await;
                    continue;
                }
                Ok(SessionControl::Close) => {
                    let _ = write_half.close().await;
                    return;
                }
                Err(_) => {}
            }
            if let Some(chunk) = pending.pop_front() {
                let _ = write_half.data_bytes(chunk).await;
                continue;
            }
            tokio::select! {
                biased;
                ctrl = writer_control_rx.recv() => match ctrl {
                    Some(SessionControl::Resize { cols, rows }) => {
                        let _ = write_half.window_change(cols, rows, 0, 0).await;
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

    // Pump bytes until the shell ends or the GUI closes the session.
    // `read` returning 0 is the channel's EOF/close. Biased select:
    // input and control are forwarded before output is read, so typing
    // is never queued behind a flood of echo.
    let mut reader = read_half.make_reader();
    let mut buf = [0u8; 8192];
    loop {
        tokio::select! {
            biased;
            Some(bytes) = input_rx.recv() => {
                if writer_input_tx.send(bytes).is_err() {
                    break;
                }
            }
            Some(ctrl) = control_rx.recv() => {
                let closing = matches!(ctrl, SessionControl::Close);
                let _ = writer_control_tx.send(ctrl);
                if closing {
                    break;
                }
            }
            result = reader.read(&mut buf) => match result {
                Ok(0) => break,
                Ok(n) => {
                    let _ = send_event(&event_tx, &pending_activity, TermEvent::Output(buf[..n].to_vec()));
                }
                Err(_) => break,
            },
            else => break,
        }
    }
    // Closing the writer channels lets the writer finish/close; bound
    // the wait so a writer stuck on a full window cannot hang teardown
    // (the disconnect below ends the session regardless).
    drop(writer_input_tx);
    drop(writer_control_tx);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    let _ = send_event(&event_tx, &pending_activity, TermEvent::Exited(None));
    hang_up_shared(&shared, "session ended").await;
}

/// Split one input payload into 4KiB chunks for the SSH writer task
/// (0.9.5): a paste is sent chunk by chunk with control checks in
/// between, instead of one `data_bytes` await for the whole payload.
fn split_input_chunks(bytes: Vec<u8>) -> Vec<Vec<u8>> {
    const CHUNK: usize = 4096;
    if bytes.len() <= CHUNK {
        return vec![bytes];
    }
    bytes.chunks(CHUNK).map(|c| c.to_vec()).collect()
}

/// End a shared connection the way OpenSSH does: ping first (so what was
/// sent before has been read), then disconnect with a goodbye.
///
/// This is `hang_up` for a handle that lives in `Arc<Mutex<..>>` because
/// SFTP shares it: russh's `Handle` is not `Clone`, so the owned handle
/// cannot be taken out for `hang_up` while SFTP may hold a clone. Both
/// `send_ping` and `disconnect` take `&self`, so borrowing is enough; the
/// one thing lost against `hang_up` is awaiting the session task itself
/// (its join handle lives inside the owned `Handle`) — the session ends
/// when the last `Arc` clone is dropped instead.
async fn hang_up_shared(shared: &Arc<AsyncMutex<SshHandle>>, description: &str) {
    const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);
    const END_TIMEOUT: Duration = Duration::from_secs(2);
    let guard = shared.lock().await;
    let _ = tokio::time::timeout(SETTLE_TIMEOUT, guard.send_ping()).await;
    let _ = tokio::time::timeout(
        END_TIMEOUT,
        guard.disconnect(russh::Disconnect::ByApplication, description, "en"),
    )
    .await;
}

/// Turn a connection failure into the Chinese message the GUI shows.
/// Typed causes from the crate are recognised first; anything else falls
/// back to the last link of the anyhow chain, in its original wording.
fn describe_error(error: &anyhow::Error) -> String {
    if let Some(cause) = find_cause::<ConnectError>(error) {
        return match cause {
            ConnectError::Unreachable { host, port } => {
                format!("无法连接到 {host}:{port}，请检查主机地址、端口和网络")
            }
            ConnectError::Handshake => {
                "SSH 握手失败：服务器可能不是 SSH 服务，或网络不稳定".to_string()
            }
            ConnectError::Cancelled => "连接已取消".to_string(),
            ConnectError::ViewClosed => "连接窗口已关闭".to_string(),
            ConnectError::PromptCancelled => "主机密钥确认被取消，连接已中止".to_string(),
            ConnectError::NoJumpHosts => "没有可用的跳板机".to_string(),
        };
    }
    if let Some(cause) = find_cause::<AuthError>(error) {
        return match cause {
            AuthError::PasswordFailed => "密码错误，请检查密码后重试".to_string(),
            AuthError::KeyRejected => "服务器拒绝了该私钥，请检查密钥文件是否正确".to_string(),
            AuthError::NoKeyAccepted => "服务器没有接受任何默认密钥".to_string(),
            AuthError::KeyFailed => "私钥认证失败".to_string(),
            AuthError::KeyUnreadable { path } => {
                format!("无法读取私钥文件 {}", path.display())
            }
            AuthError::KeyNotChosen => "未选择私钥文件".to_string(),
            AuthError::KeyTooManyAttempts => "密钥口令尝试次数过多".to_string(),
            AuthError::AgentRejected => "服务器拒绝了 SSH agent 中的密钥".to_string(),
            AuthError::AgentNoPublicKey => "服务器不支持公钥认证".to_string(),
            AuthError::MethodsUnknown => "无法获取服务器支持的登录方式".to_string(),
            AuthError::Failed => "服务器没有接受任何登录方式".to_string(),
            _ => "登录失败".to_string(),
        };
    }
    if let Some(cause) = find_cause::<ChannelError>(error) {
        return match cause {
            ChannelError::SessionFailed => "无法打开 SSH 会话通道".to_string(),
            ChannelError::PtyRefused => "服务器拒绝创建终端".to_string(),
            ChannelError::ShellRefused => "服务器拒绝启动 shell".to_string(),
            ChannelError::WriteFailed => "无法向远程终端写入数据".to_string(),
            ChannelError::ResizeFailed => "无法调整远程终端大小".to_string(),
            _ => "通道打开失败".to_string(),
        };
    }
    if let Some(cause) = find_cause::<KnownHostsError>(error) {
        return match cause {
            KnownHostsError::ReadFailed { .. }
            | KnownHostsError::Unreadable { .. }
            | KnownHostsError::Corrupt { .. } => "known_hosts 文件损坏或无法读取".to_string(),
            KnownHostsError::WriteFailed { .. } => {
                "无法保存主机密钥到 known_hosts".to_string()
            }
            KnownHostsError::ChangedWhileSaving => {
                "保存主机密钥时 known_hosts 被其他连接修改".to_string()
            }
        };
    }
    if let Some(cause) = find_cause::<MissingCredential>(error) {
        return match cause {
            MissingCredential::Password { rejected: true } => {
                "密码错误，请重新输入密码".to_string()
            }
            MissingCredential::Password { rejected: false } => "需要输入密码".to_string(),
            MissingCredential::Passphrase { rejected: true } => "密钥口令错误".to_string(),
            MissingCredential::Passphrase { rejected: false } => "私钥需要口令".to_string(),
            MissingCredential::KeyboardInteractive => "服务器要求键盘交互认证".to_string(),
        };
    }
    if find_cause::<PasswordWanted>(error).is_some() {
        return "服务器要求密码登录".to_string();
    }
    if is_network_error(error) {
        return "网络连接失败或超时，请检查网络和主机地址".to_string();
    }
    error
        .chain()
        .map(|cause| cause.to_string())
        .last()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "连接失败".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_hands_handle_to_manager_and_keeps_connection_slot() {
        // No SSH server: connect fails fast on port 1, but split() itself
        // is pure plumbing — the handle moves out, the remainder keeps
        // the (still empty) connection slot for the SFTP tab to read.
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
        // Port 1 on loopback is never listening: the whole
        // connect -> error-event path runs without a real SSH server.
        // recv_timeout bounds the test even if the worker ever hangs.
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
        assert_eq!(chunks[1].len(), 4096);
        assert_eq!(chunks[2].len(), 17);
        assert!(chunks.concat().iter().all(|&b| b == b'x'));
    }
}
