//! SFTP session over an existing SSH connection (Phase 2, backend only,
//! no GUI here).
//!
//! Wraps the vendored shellrs-ssh [`SftpWorker`]: one worker thread owns a
//! current-thread tokio runtime, the worker serves listings / operations /
//! transfer batches on an SFTP channel opened on the terminal's SSH
//! connection, and the GUI drains [`SftpEvent`]s with [`SftpSession::try_recv`]
//! on Tick (the same worker-thread + std mpsc pattern as `session`).
//!
//! # Wiring (read this before integrating)
//!
//! `SftpSession::open` takes the SSH connection as
//! `Arc<tokio::sync::Mutex<SshHandle>>`, plus the `user@host:port` endpoint
//! string and the host-key fingerprint from `connector.connect`. That is
//! what the engine actually needs, and it differs from the shape
//! `src/term/ssh.rs` has today:
//!
//! - The worker opens SFTP channels through a [`SftpChannelOpener`], whose
//!   `open()` is `'static`: it must own shared access to the handle, it
//!   cannot borrow one. And russh's `Handle` is not `Clone`, so the handle
//!   has to live in an `Arc<Mutex<..>>` (tokio's: the lock is held across
//!   the async channel open).
//! - The fingerprint goes into every `SftpChannel` the opener makes: the
//!   worker's resume journal records it, and a batch whose host key
//!   changed refuses to resume.
//! - `ssh.rs` today keeps both inside its worker thread (`run()` gets
//!   `(handle, _fingerprint)` from `connect` and drops the fingerprint).
//!   The GUI-integration worker has to plumb them out of `ssh.rs` — e.g.
//!   wrap the handle in `Arc<Mutex<..>>` right after `connect`, keep a
//!   clone plus the fingerprint and endpoint on `SshSession`, and work out
//!   what `hang_up` (which takes the handle by value) becomes. This file
//!   deliberately does not touch `ssh.rs`.
//!
//! # Threading
//!
//! `open`, `list_dir`, `download` and `upload` block the calling thread
//! until they finish: call them from a background thread, never the Iced
//! GUI thread. While they block, the GUI thread keeps draining
//! [`SftpSession::try_recv`] on Tick for progress and questions, and
//! answers questions with [`SftpSession::answer_question`]. One transfer
//! batch runs at a time per session; a second `download` / `upload` while
//! one runs fails at once with "已有传输在进行".
//!
//! # Resume (断点续传 — the worker's own, nothing reimplemented here)
//!
//! Files of 100 KB or more go through `<name>.filepart` with a resume
//! record in `~/.hapcd/sftp-resume` (uploads) / `sftp-download-resume`
//! (downloads), keyed by endpoint + host fingerprint + source + target.
//! A connection drop mid-batch makes the worker reconnect on its own (up
//! to 3 tries, 1s / 3s / 10s) and carry on from the `.filepart` length.
//! Starting the same transfer again later finds the record and the
//! partial file and asks a `Resume` question — this wrapper answers it
//! with `Resume` automatically, so a re-run continues where it stopped.
//! A partial file the record no longer matches asks `InvalidResume`
//! instead, which goes to the GUI as an [`SftpEvent::Question`]. Files
//! under 100 KB are sent whole again, as WinSCP does.
//!
//! # Directories
//!
//! The worker scans directory sources recursively, so `download` /
//! `upload` take a file or a directory on either side: a directory is
//! copied whole, with its folders made on the other side. A download
//! target must be an absolute local path; an upload target is the remote
//! directory the item goes into, under its own name.
//!
//! # Questions
//!
//! A batch that meets an existing target, a changed target, or an error
//! asks through [`SftpEvent::Question`]; the batch waits (phase
//! `Waiting`) until the GUI answers with [`SftpSession::answer_question`]
//! (or [`SftpSession::cancel`]). Only `Resume` questions are answered
//! here, automatically.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

use futures_util::future::BoxFuture;
use shellrs_ssh::{
    ChannelError, SecretRef, SecretSource, SftpChannel, SshConnector, SshHandle,
    open_sftp_channel,
};
use shellrs_ssh::sftp::{
    DirectoryEntry, Disconnect, DownloadError, DownloadRequest, EngineEvent, EntryKind,
    EventSink, Reason, RemotePath, SftpChannelOpener, SftpCommand, SftpError, SftpRoute,
    SftpWorker, TransferOutcome, UploadError, UploadRequest,
};
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroizing;

// Re-exported for the GUI layer: it answers questions and reads progress
// with these types. (Also in scope for this module.)
pub use shellrs_ssh::sftp::{
    TransferAnswer, TransferChoice, TransferDirection, TransferPhase, TransferProgress,
    TransferQuestion, TransferQuestionKind,
};

/// How long `open` waits for the first `Connected` / `Disconnected`.
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
/// How long `list_dir` waits for its `Listed` answer.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one SFTP channel open may take (the worker's own init adds up
/// to 15s more on top).
const CHANNEL_TIMEOUT: Duration = Duration::from_secs(15);

/// One row of a remote directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEntry {
    /// The name as listed (never `.` / `..`).
    pub name: String,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Whether it is a symbolic link (to a file or a directory).
    pub is_symlink: bool,
    /// Size in bytes; 0 for directories.
    pub size: u64,
    /// Modification time, Unix seconds; `None` when the server says none.
    pub modified: Option<u32>,
}

impl RemoteEntry {
    pub fn from_entry(entry: &DirectoryEntry) -> Self {
        let metadata = entry.metadata();
        Self {
            name: entry.name().to_string(),
            is_dir: metadata.kind() == EntryKind::Directory,
            is_symlink: metadata.kind() == EntryKind::Symlink,
            size: metadata.size(),
            modified: metadata.modified(),
        }
    }
}

/// One row of a local directory listing (plain `std::fs`, for the left pane).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Modification time, Unix seconds; `None` when it cannot be read.
    pub modified: Option<u32>,
}

/// What one transfer batch did. `failed > 0` still returns `Ok` from
/// `download` / `upload`: check `failed` (and `is_success`) for that.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferSummary {
    pub direction: TransferDirection,
    pub total_files: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub total_bytes: u64,
    pub completed_bytes: u64,
}

impl TransferSummary {
    fn from_progress(progress: &TransferProgress) -> Self {
        Self {
            direction: progress.direction(),
            total_files: progress.total(),
            succeeded: progress.succeeded(),
            skipped: progress.skipped(),
            failed: progress.failed(),
            total_bytes: progress.total_bytes(),
            completed_bytes: progress.completed_bytes(),
        }
    }

    /// True when every item of the batch ended done or skipped.
    pub fn is_success(&self) -> bool {
        self.failed == 0
    }
}

/// Events flowing from an SFTP session to the GUI, drained on Tick with
/// [`SftpSession::try_recv`] (same shape as `TermEvent`).
#[derive(Debug)]
pub enum SftpEvent {
    /// The SFTP channel is up; `home` is the server-side home directory.
    Connected { home: String },
    /// The connection dropped (or never came up). A batch in flight
    /// reconnects on its own first; this also arrives when it gives up.
    Disconnected(String),
    /// Transfer progress: scanning / transferring / waiting for an answer /
    /// reconnecting / completed / stopped. Read it with the getters on
    /// [`TransferProgress`] (`fraction()`, `current_source()`, `files()`,
    /// `details()`, `remaining()`).
    Progress(TransferProgress),
    /// The running batch asks something (target exists, partial file
    /// unusable, error: retry or skip, ...). Answer with
    /// [`SftpSession::answer_question`]. Resume questions never arrive
    /// here: they are answered with `Resume` automatically.
    Question(TransferQuestion),
    /// Something failed outside any item (a batch that could not start, a
    /// batch that stopped).
    Notice(String),
    /// The worker is idle again after a batch (success or failure).
    Idle,
}

/// An SFTP channel opener on the terminal's SSH connection: every channel
/// (first connect and each reconnect) comes from this same handle.
struct TerminalOpener {
    handle: Arc<AsyncMutex<SshHandle>>,
    fingerprint: String,
}

impl TerminalOpener {
    fn new(handle: Arc<AsyncMutex<SshHandle>>, fingerprint: String) -> Self {
        Self { handle, fingerprint }
    }
}

impl SftpChannelOpener for TerminalOpener {
    fn open(&self) -> BoxFuture<'static, anyhow::Result<SftpChannel>> {
        let handle = self.handle.clone();
        let fingerprint = self.fingerprint.clone();
        Box::pin(async move {
            let guard = handle.lock().await;
            let stream = open_sftp_channel(&guard, CHANNEL_TIMEOUT).await?;
            Ok(SftpChannel {
                stream,
                fingerprint,
            })
        })
    }
}

/// A `SecretSource` holding nothing: the `Channel` route never logs in, so
/// the connector `SftpWorker::new` requires (unused on this route) never
/// asks for a secret.
struct NoSecrets;

impl SecretSource for NoSecrets {
    fn secret(&self, _secret: &SecretRef) -> anyhow::Result<Option<Zeroizing<String>>> {
        Ok(None)
    }
}

/// State shared between the GUI-side `SftpSession` and the worker thread's
/// event sink.
struct Shared {
    /// Whoever `open` waits on for the first `Connected` / `Disconnected`.
    pending_open: Mutex<Option<mpsc::Sender<Result<String, String>>>>,
    /// `list_dir` waiters, by the request id the `List` command carried.
    pending_lists: Mutex<HashMap<u64, mpsc::Sender<Result<Vec<RemoteEntry>, String>>>>,
    /// The running transfer's waiter, if any.
    pending_transfer: Mutex<Option<TransferWaiter>>,
    /// The command sender the event sink uses to auto-answer `Resume`
    /// questions. Cleared when the session ends so a dropped session
    /// cannot keep the command channel open (which would strand the
    /// worker thread).
    cmd_slot: Mutex<Option<async_channel::Sender<SftpCommand>>>,
    next_id: AtomicU64,
    transfer_busy: AtomicBool,
    cancel_requested: AtomicBool,
    done: AtomicBool,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            pending_open: Mutex::new(None),
            pending_lists: Mutex::new(HashMap::new()),
            pending_transfer: Mutex::new(None),
            cmd_slot: Mutex::new(None),
            next_id: AtomicU64::new(1),
            transfer_busy: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            done: AtomicBool::new(false),
        }
    }
}

struct TransferWaiter {
    done_tx: mpsc::Sender<Result<TransferSummary, String>>,
    last_progress: TransferProgress,
}

/// A live SFTP session on one SSH connection. The worker thread owns the
/// [`SftpWorker`]; this is the GUI-side handle. `SftpSession` is `Sync`:
/// `download` / `upload` may block a background thread while the GUI
/// thread drains [`SftpSession::try_recv`] and answers questions.
pub struct SftpSession {
    commands: async_channel::Sender<SftpCommand>,
    events: Mutex<mpsc::Receiver<SftpEvent>>,
    shared: Arc<Shared>,
}

impl SftpSession {
    /// Open SFTP on `handle` (the terminal's live SSH connection, shared
    /// because the worker re-opens channels on it for reconnects) and
    /// start the worker. `endpoint` is `user@host:port` — the key the
    /// resume journal files records under. `fingerprint` is the host key
    /// fingerprint from `connector.connect`; it is what resume records
    /// are verified against (empty keeps resume working but drops the
    /// host-key check — pass the real one when it is available).
    ///
    /// Blocks the calling thread until the channel is up (or fails, or
    /// [`OPEN_TIMEOUT`] passes): call it from a background thread, never
    /// the GUI thread.
    pub fn open(
        handle: Arc<AsyncMutex<SshHandle>>,
        endpoint: &str,
        fingerprint: &str,
    ) -> Result<SftpSession, String> {
        let data_dir = crate::yt::data_dir();
        // The connector is required by `SftpWorker::new` but unused on
        // the `Channel` route; it still needs a known_hosts path and a
        // secret source, so give it the same ones the terminal uses.
        let connector =
            SshConnector::new(data_dir.join("known_hosts"), Arc::new(NoSecrets));
        let route = SftpRoute::Channel {
            endpoint: endpoint.to_string(),
            opener: Arc::new(TerminalOpener::new(handle, fingerprint.to_string())),
        };
        let resume_dir = data_dir.join("sftp-resume");
        let download_resume_dir = data_dir.join("sftp-download-resume");
        Self::open_with_route(connector, route, resume_dir, download_resume_dir)
    }

    /// `open` on an already-built route; also the seam the tests use to
    /// drive the worker with an opener that needs no server.
    pub(crate) fn open_with_route(
        connector: SshConnector,
        route: SftpRoute,
        resume_dir: PathBuf,
        download_resume_dir: PathBuf,
    ) -> Result<SftpSession, String> {
        if route.endpoint().is_empty() {
            return Err("SFTP endpoint 不能为空（user@host:port）".to_string());
        }
        for dir in [&resume_dir, &download_resume_dir] {
            std::fs::create_dir_all(dir)
                .map_err(|error| format!("无法创建断点续传记录目录 {}：{error}", dir.display()))?;
        }
        let shared = Arc::new(Shared::default());
        let (gui_tx, gui_rx) = mpsc::channel::<SftpEvent>();
        let (open_tx, open_rx) = mpsc::channel::<Result<String, String>>();
        if let Ok(mut open) = shared.pending_open.lock() {
            *open = Some(open_tx);
        }
        let commands = spawn_worker(
            connector,
            route,
            resume_dir,
            download_resume_dir,
            shared.clone(),
            gui_tx,
        );
        let session = SftpSession {
            commands,
            events: Mutex::new(gui_rx),
            shared: shared.clone(),
        };
        match open_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(_home)) => Ok(session),
            Ok(Err(message)) => {
                session.shutdown();
                Err(message)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut open) = shared.pending_open.lock() {
                    *open = None;
                }
                session.shutdown();
                Err("打开 SFTP 通道超时（45 秒）".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("SFTP 会话在打开时已结束".to_string())
            }
        }
    }

    /// List a remote directory. Blocks until the listing arrives (or
    /// [`LIST_TIMEOUT`] passes). The returned path is canonicalised by
    /// the server; entries never include `.` / `..`.
    pub fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.check_alive()?;
        let path = RemotePath::new(path).map_err(|error| format!("远程路径无效：{error}"))?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        if let Ok(mut pending) = self.shared.pending_lists.lock() {
            pending.insert(request_id, tx);
        }
        if let Err(error) = self
            .commands
            .send_blocking(SftpCommand::List { request_id, path })
        {
            if let Ok(mut pending) = self.shared.pending_lists.lock() {
                pending.remove(&request_id);
            }
            return Err(format!("发送列目录命令失败：{error}"));
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut pending) = self.shared.pending_lists.lock() {
                    pending.remove(&request_id);
                }
                Err("列出目录超时（60 秒）".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("SFTP 会话已结束".to_string()),
        }
    }

    /// Download a remote file or directory into local directory `local`
    /// (absolute path), under its own name. Directories come down whole.
    /// Blocks until the batch ends; progress arrives as
    /// [`SftpEvent::Progress`] on [`SftpSession::try_recv`] meanwhile.
    /// Files of 100 KB or more resume from their `.filepart` (see the
    /// module docs); a batch that ends with `failed > 0` still returns
    /// `Ok` — check [`TransferSummary::is_success`].
    pub fn download(&self, remote: &str, local: &Path) -> Result<TransferSummary, String> {
        self.check_alive()?;
        let remote = RemotePath::new(remote).map_err(|error| format!("远程路径无效：{error}"))?;
        if !local.is_absolute() {
            return Err("本地下载目标必须是绝对路径".to_string());
        }
        let request = DownloadRequest::new(vec![remote], local.to_path_buf())
            .map_err(|error| format!("下载请求无效：{error}"))?;
        self.run_transfer(SftpCommand::Download(request))
    }

    /// Upload a local file or directory into remote directory `remote`,
    /// under its own name. Directories go up whole. Blocks until the
    /// batch ends; otherwise as [`SftpSession::download`].
    pub fn upload(&self, local: &Path, remote: &str) -> Result<TransferSummary, String> {
        self.check_alive()?;
        let remote = RemotePath::new(remote).map_err(|error| format!("远程路径无效：{error}"))?;
        let request = UploadRequest::new(vec![local.to_path_buf()], remote)
            .map_err(|error| format!("上传请求无效：{error}"))?;
        self.run_transfer(SftpCommand::Upload(request))
    }

    /// Answer a [`SftpEvent::Question`] (by its `question.id()`), e.g.
    /// overwrite / skip / retry / restart. The batch waits until it is
    /// answered (or cancelled).
    pub fn answer_question(
        &self,
        question_id: u64,
        answer: TransferAnswer,
    ) -> Result<(), String> {
        self.check_alive()?;
        self.commands
            .send_blocking(SftpCommand::Answer {
                request_id: question_id,
                answer,
            })
            .map_err(|error| format!("发送回答失败：{error}"))
    }

    /// Stop the running transfer batch. Progress already made is kept
    /// (partial files and resume records stay, so a later re-run resumes).
    /// The blocking `download` / `upload` then returns `Err("传输已取消")`.
    pub fn cancel(&self) -> Result<(), String> {
        if self.shared.transfer_busy.load(Ordering::Acquire) {
            self.shared
                .cancel_requested
                .store(true, Ordering::Release);
        }
        self.commands
            .send_blocking(SftpCommand::Cancel)
            .map_err(|error| format!("发送取消失败：{error}"))
    }

    /// Non-blocking drain for the GUI's Tick: the next [`SftpEvent`], or
    /// `None` when there is nothing waiting.
    pub fn try_recv(&self) -> Option<SftpEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .try_recv()
            .ok()
    }

    /// True once the worker thread has ended (shutdown, dropped session,
    /// or the connection went away for good).
    pub fn is_done(&self) -> bool {
        self.shared.done.load(Ordering::Acquire)
    }

    /// Ask the worker to stop. Also runs from `Drop`.
    pub fn shutdown(&self) {
        let _ = self.commands.send_blocking(SftpCommand::Shutdown);
    }

    fn run_transfer(&self, command: SftpCommand) -> Result<TransferSummary, String> {
        self.check_alive()?;
        if self.shared.transfer_busy.swap(true, Ordering::AcqRel) {
            return Err("已有传输在进行，请等它完成".to_string());
        }
        self.shared
            .cancel_requested
            .store(false, Ordering::Release);
        let (done_tx, done_rx) = mpsc::channel();
        if let Ok(mut pending) = self.shared.pending_transfer.lock() {
            *pending = Some(TransferWaiter {
                done_tx,
                last_progress: TransferProgress::default(),
            });
        }
        if let Err(error) = self.commands.send_blocking(command) {
            if let Ok(mut pending) = self.shared.pending_transfer.lock() {
                *pending = None;
            }
            self.shared.transfer_busy.store(false, Ordering::Release);
            return Err(format!("发送传输命令失败：{error}"));
        }
        match done_rx.recv() {
            Ok(result) => result,
            Err(_) => {
                self.shared.transfer_busy.store(false, Ordering::Release);
                Err("SFTP 会话已结束".to_string())
            }
        }
    }

    fn check_alive(&self) -> Result<(), String> {
        if self.is_done() {
            Err("SFTP 会话已结束".to_string())
        } else {
            Ok(())
        }
    }
}

impl Drop for SftpSession {
    fn drop(&mut self) {
        self.shutdown();
        if let Ok(mut slot) = self.shared.cmd_slot.lock() {
            *slot = None;
        }
    }
}

/// Start the worker thread; returns the command sender the session holds.
/// The thread builds a current-thread tokio runtime (same as `ssh::connect`)
/// and runs the [`SftpWorker`] on it until `Shutdown`, a dropped session,
/// or the event sink closing.
fn spawn_worker(
    connector: SshConnector,
    route: SftpRoute,
    resume_dir: PathBuf,
    download_resume_dir: PathBuf,
    shared: Arc<Shared>,
    gui_tx: mpsc::Sender<SftpEvent>,
) -> async_channel::Sender<SftpCommand> {
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<SftpCommand>();
    if let Ok(mut slot) = shared.cmd_slot.lock() {
        *slot = Some(cmd_tx.clone());
    }
    let sink_shared = shared.clone();
    let sink = EventSink::new(move |event| route_event(&sink_shared, &gui_tx, event));
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                if let Ok(mut open) = shared.pending_open.lock() {
                    if let Some(tx) = open.take() {
                        let _ = tx.send(Err(format!("无法启动 SFTP 运行时：{error}")));
                    }
                }
                shared.done.store(true, Ordering::Release);
                return;
            }
        };
        let worker = SftpWorker::new(connector, route, resume_dir, download_resume_dir);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = runtime.block_on(worker.run(cmd_rx, sink));
        }));
        // The worker ended: release everyone waiting on this session.
        // Dropping the waiter senders makes `list_dir` / `download` /
        // `upload` fail as "SFTP 会话已结束" instead of hanging.
        shared.done.store(true, Ordering::Release);
        if let Ok(mut slot) = shared.cmd_slot.lock() {
            *slot = None;
        }
        if let Ok(mut open) = shared.pending_open.lock() {
            if let Some(tx) = open.take() {
                let _ = tx.send(Err("SFTP 会话已结束".to_string()));
            }
        }
        if let Ok(mut lists) = shared.pending_lists.lock() {
            lists.clear();
        }
        if let Ok(mut transfer) = shared.pending_transfer.lock() {
            *transfer = None;
        }
    });
    cmd_tx
}

/// Route one worker event: to the `open` / `list_dir` / transfer waiter
/// that owns it, or on to the GUI channel. Returns false only when the GUI
/// no longer listens, which ends the worker.
fn route_event(shared: &Arc<Shared>, gui_tx: &mpsc::Sender<SftpEvent>, event: EngineEvent) -> bool {
    match event {
        EngineEvent::Connecting => true,
        EngineEvent::Connected { home } => {
            if let Ok(mut open) = shared.pending_open.lock() {
                if let Some(tx) = open.take() {
                    let _ = tx.send(Ok(home.to_string()));
                }
            }
            gui_tx
                .send(SftpEvent::Connected {
                    home: home.to_string(),
                })
                .is_ok()
        }
        EngineEvent::Disconnected(reason) => {
            let message = describe_disconnect(&reason);
            if let Ok(mut open) = shared.pending_open.lock() {
                if let Some(tx) = open.take() {
                    let _ = tx.send(Err(message.clone()));
                }
            }
            gui_tx.send(SftpEvent::Disconnected(message)).is_ok()
        }
        EngineEvent::Listed {
            request_id,
            result,
        } => {
            let waiter = if let Ok(mut pending) = shared.pending_lists.lock() {
                pending.remove(&request_id)
            } else {
                None
            };
            if let Some(tx) = waiter {
                let _ = tx.send(
                    result
                        .map(|listing| {
                            listing
                                .entries()
                                .iter()
                                .map(RemoteEntry::from_entry)
                                .collect()
                        })
                        .map_err(|reason| describe_reason(&reason)),
                );
            }
            true
        }
        EngineEvent::Progress(progress) => {
            let mut completed: Option<(
                mpsc::Sender<Result<TransferSummary, String>>,
                Result<TransferSummary, String>,
            )> = None;
            if let Ok(mut pending) = shared.pending_transfer.lock() {
                if let Some(waiter) = pending.as_mut() {
                    waiter.last_progress = progress.clone();
                    match progress.phase() {
                        TransferPhase::Completed => {
                            let waiter = pending.take().expect("waiter present");
                            shared.transfer_busy.store(false, Ordering::Release);
                            let summary =
                                TransferSummary::from_progress(&waiter.last_progress);
                            completed = Some((waiter.done_tx, Ok(summary)));
                        }
                        TransferPhase::Stopped => {
                            let waiter = pending.take().expect("waiter present");
                            shared.transfer_busy.store(false, Ordering::Release);
                            let message = if shared
                                .cancel_requested
                                .swap(false, Ordering::AcqRel)
                            {
                                "传输已取消".to_string()
                            } else {
                                stopped_reason(&waiter.last_progress)
                            };
                            completed = Some((waiter.done_tx, Err(message)));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((done_tx, result)) = completed {
                let _ = done_tx.send(result);
            }
            gui_tx.send(SftpEvent::Progress(progress)).is_ok()
        }
        EngineEvent::Question(question) => {
            if question.kind() == TransferQuestionKind::Resume {
                // Resume is the point of 断点续传: answer it here so a
                // re-run carries on from the `.filepart` without asking.
                if let Ok(slot) = shared.cmd_slot.lock() {
                    if let Some(cmd_tx) = slot.as_ref() {
                        let _ = cmd_tx.try_send(SftpCommand::Answer {
                            request_id: question.id(),
                            answer: TransferAnswer::new(TransferChoice::Resume, false),
                        });
                    }
                }
                true
            } else {
                gui_tx.send(SftpEvent::Question(question)).is_ok()
            }
        }
        EngineEvent::Notice(reason) => gui_tx
            .send(SftpEvent::Notice(describe_reason(&reason)))
            .is_ok(),
        EngineEvent::Idle => {
            // A batch that ended without a terminal Progress: the worker
            // dropped the operation because the connection was gone when
            // it arrived. Release the waiter instead of hanging the caller.
            if let Ok(mut pending) = shared.pending_transfer.lock() {
                if let Some(waiter) = pending.take() {
                    shared.transfer_busy.store(false, Ordering::Release);
                    let _ = waiter
                        .done_tx
                        .send(Err("传输未能开始：SFTP 连接不可用".to_string()));
                }
            }
            gui_tx.send(SftpEvent::Idle).is_ok()
        }
        // Latency / Log / Prompt: the file panel does not show them (a
        // `Channel` route has no login prompts). Operated / FileRead /
        // BytesRead / FileWritten / FileFetched: this wrapper never sends
        // those commands.
        _ => true,
    }
}

/// Why a batch stopped, from its final progress: the first failed item's
/// reason, else the reconnect note, else a plain "传输已停止".
fn stopped_reason(progress: &TransferProgress) -> String {
    if let Some(detail) = progress
        .details()
        .iter()
        .find(|detail| detail.outcome() == TransferOutcome::Failed)
    {
        if let Some(reason) = detail.reason() {
            return describe_reason(reason);
        }
        return format!("传输失败：{}", detail.path());
    }
    if let Some(note) = progress.note() {
        return describe_reason(note);
    }
    "传输已停止".to_string()
}

fn describe_disconnect(reason: &Disconnect) -> String {
    match reason {
        Disconnect::ByUser => "SFTP 已断开".to_string(),
        Disconnect::Dropped => "SFTP 连接已断开".to_string(),
        Disconnect::DroppedKept => "SFTP 连接已断开，传输正在重连".to_string(),
        Disconnect::LoginFailed(reason) => {
            format!("SFTP 连接失败：{}", describe_reason(reason))
        }
        Disconnect::Failed(reason) => format!("SFTP 重连失败：{}", describe_reason(reason)),
    }
}

/// Word a worker `Reason` in Chinese: the typed leaf is recognised first,
/// anything else falls back to the last link of the anyhow chain.
fn describe_reason(reason: &Reason) -> String {
    let error = reason.error();
    for cause in error.chain() {
        if let Some(sftp) = cause.downcast_ref::<SftpError>() {
            return describe_sftp_error(sftp);
        }
        if let Some(upload) = cause.downcast_ref::<UploadError>() {
            return describe_upload_error(upload);
        }
        if let Some(download) = cause.downcast_ref::<DownloadError>() {
            return describe_download_error(download);
        }
        if let Some(channel) = cause.downcast_ref::<ChannelError>() {
            return describe_channel_error(channel);
        }
    }
    error
        .chain()
        .map(|cause| cause.to_string())
        .last()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "SFTP 操作失败".to_string())
}

fn describe_sftp_error(error: &SftpError) -> String {
    match error {
        SftpError::StartTimeout => "SFTP 启动超时".to_string(),
        SftpError::NoV3 => "服务器不支持 SFTP v3".to_string(),
        SftpError::NoPath => "服务器没有返回路径".to_string(),
        SftpError::NoLinkTarget => "无法读取链接目标".to_string(),
        SftpError::AmbiguousName => "文件名包含无法可靠表示的字符".to_string(),
        SftpError::RemotePathInvalid => "远程路径无效".to_string(),
        SftpError::FileNameInvalid { name } => format!("文件名无效：{name}"),
        SftpError::NothingToUpload => "没有要上传的文件".to_string(),
        SftpError::NothingToDownload => "没有要下载的文件".to_string(),
        SftpError::DownloadTargetRelative => "下载目标必须是绝对路径".to_string(),
        SftpError::FileNameNotUtf8 => "文件名不是 UTF-8".to_string(),
        SftpError::Exists { name } => format!("{name} 已存在"),
        SftpError::HostKeyChanged => "服务器主机密钥已变更，断点续传记录已失效".to_string(),
        SftpError::NotConnected => "SFTP 未连接".to_string(),
        SftpError::NoConnection => "SFTP 没有可用连接".to_string(),
        SftpError::ListFailed => "读取目录失败".to_string(),
        SftpError::Busy => "已有传输在进行".to_string(),
        SftpError::LocalFolderMissing { path } => {
            format!("本地目录 {} 不存在", path.display())
        }
        SftpError::RemoteFolderMissing { path } => format!("远程目录 {path} 不存在"),
        SftpError::NotAFolder { path } => format!("远程路径 {path} 不是目录"),
        SftpError::SyncToRoot => "不能同步到根目录".to_string(),
        SftpError::ReconnectIn { seconds, attempt } => {
            format!("正在重连（{attempt}/3），{seconds} 秒后重试")
        }
        SftpError::DeleteFailed => "删除失败".to_string(),
    }
}

fn describe_upload_error(error: &UploadError) -> String {
    match error {
        UploadError::SourceNameNotUtf8 => "源文件名不是 UTF-8".to_string(),
        UploadError::TargetBusy => "另一个传输正在写入同一目标".to_string(),
        UploadError::ParentMissing => "父目录尚未创建".to_string(),
        UploadError::Failed => "上传失败".to_string(),
        UploadError::FolderInTheWay => "远程目录挡住了目标".to_string(),
        UploadError::Exists { size, .. } => format!("目标已存在（{size} 字节）"),
        UploadError::ExistsChanged { size, .. } => {
            format!("目标在上传过程中被修改（{size} 字节）")
        }
        UploadError::TargetGone => "目标在上传过程中消失".to_string(),
        UploadError::SourceNowFolder => "源现在是目录".to_string(),
        UploadError::TargetNotFolder => "目标已存在且不是目录".to_string(),
        UploadError::SpecialFile => "特殊文件无法上传".to_string(),
        UploadError::ResumeFound => "发现未完成的 .filepart".to_string(),
        UploadError::LinkTargetNotUtf8 => "链接目标不是 UTF-8".to_string(),
        UploadError::RecordWithoutLink | UploadError::RecordWithoutSource => {
            "断点续传记录不完整".to_string()
        }
        UploadError::TemporaryLinkChanged => "远程临时链接被改动".to_string(),
        UploadError::TemporaryKindChanged => "远程临时文件类型变了".to_string(),
        UploadError::PartialTooLarge => "远程临时文件比源文件大".to_string(),
        UploadError::PipelineEnded => "上传管道意外结束".to_string(),
        UploadError::PublishUnconfirmed => "无法确认文件已发布".to_string(),
        UploadError::TemporaryChanged => "临时文件被改动".to_string(),
        UploadError::TargetCreated => "目标在替换时被创建".to_string(),
        UploadError::BackupChanged | UploadError::BackupChangedAfterPublish => {
            "备份文件被改动".to_string()
        }
        UploadError::BackupAndTarget => "备份和目标同时存在".to_string(),
    }
}

fn describe_download_error(error: &DownloadError) -> String {
    match error {
        DownloadError::NameInvalid { name } => format!("{name} 在本机上不是有效文件名"),
        DownloadError::SourceMissing => "远程文件不存在".to_string(),
        DownloadError::TargetBusy => "另一个传输正在写入同一位置".to_string(),
        DownloadError::ParentMissing => "父目录尚未创建".to_string(),
        DownloadError::Failed => "下载失败".to_string(),
        DownloadError::TargetInvalid => "下载目标无效".to_string(),
        DownloadError::FolderInTheWay => "本地目录挡住了目标".to_string(),
        DownloadError::Exists { size, .. } => format!("目标已存在（{size} 字节）"),
        DownloadError::ExistsChanged { size, .. } => {
            format!("目标在下载过程中被修改（{size} 字节）")
        }
        DownloadError::FileInTheWay => "本地文件挡住了目标目录".to_string(),
        DownloadError::SpecialFile => "特殊文件无法下载".to_string(),
        DownloadError::PartialNotFile { path } => {
            format!("临时文件 {} 不是文件", path.display())
        }
        DownloadError::PartialTooLarge => "本地临时文件比源文件大".to_string(),
        DownloadError::SourceChanged => "远程文件自上次传输后变了".to_string(),
        DownloadError::ResumeFound => "发现未完成的 .filepart".to_string(),
        DownloadError::PipelineEnded => "下载管道意外结束".to_string(),
        DownloadError::SourceShrank => "远程文件在下载过程中变小了".to_string(),
        DownloadError::LinksUnsupported => "本机不支持符号链接".to_string(),
    }
}

fn describe_channel_error(error: &ChannelError) -> String {
    match error {
        ChannelError::SessionFailed => "无法打开 SSH 会话通道".to_string(),
        ChannelError::PtyRefused => "服务器拒绝创建终端".to_string(),
        ChannelError::ShellRefused => "服务器拒绝启动 shell".to_string(),
        ChannelError::WriteFailed => "无法向远程终端写入数据".to_string(),
        ChannelError::ResizeFailed => "无法调整远程终端大小".to_string(),
        ChannelError::ExecChannelFailed => "无法打开 SSH 通道".to_string(),
        ChannelError::ExecSendFailed => "无法发送命令".to_string(),
        ChannelError::ExecRefused => "服务器拒绝执行命令".to_string(),
        ChannelError::ExecTimeout => "命令超时".to_string(),
        ChannelError::ExecLost => "连接在命令结束前断开".to_string(),
        ChannelError::SftpRefused => "服务器没有开启 SFTP".to_string(),
        ChannelError::SftpTimeout => "打开 SFTP 通道超时".to_string(),
        ChannelError::ShellOnly => "该连接只承载 shell".to_string(),
        ChannelError::ShellOnlySftp => "该连接只承载 shell，不支持 SFTP".to_string(),
    }
}

/// List a local directory (left pane): plain `std::fs`, directories first,
/// then by name (case-insensitive).
pub fn list_local_dir(path: &Path) -> Result<Vec<LocalEntry>, String> {
    let read = std::fs::read_dir(path)
        .map_err(|error| format!("无法读取本地目录 {}：{error}", path.display()))?;
    let mut entries = Vec::new();
    for entry in read {
        let entry = entry
            .map_err(|error| format!("读取本地目录 {} 失败：{error}", path.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let metadata = entry
            .metadata()
            .map_err(|error| format!("读取 {} 失败：{error}", entry.path().display()))?;
        entries.push(LocalEntry {
            name,
            is_dir: metadata.is_dir(),
            size: metadata.len(),
            modified: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|duration| u32::try_from(duration.as_secs()).ok()),
        });
    }
    entries.sort_by(|a, b| {
        (!a.is_dir)
            .cmp(&(!b.is_dir))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

/// Join a remote directory and a file name (`/home/u` + `a.txt`).
/// Server paths are never interpreted with local OS rules.
pub fn join_remote_path(dir: &str, name: &str) -> Result<String, String> {
    RemotePath::new(dir)
        .map_err(|error| format!("远程路径无效：{error}"))?
        .join(name)
        .map(|path| path.to_string())
        .map_err(|error| format!("文件名无效：{error}"))
}

/// The parent of a remote path (`/a/b/c.txt` -> `/a/b`; `/` -> `/`).
pub fn remote_parent(path: &str) -> Result<String, String> {
    RemotePath::new(path)
        .map(|path| path.parent().to_string())
        .map_err(|error| format!("远程路径无效：{error}"))
}

/// The last component of a remote path (`/a/b/c.txt` -> `c.txt`).
pub fn remote_file_name(path: &str) -> Result<String, String> {
    RemotePath::new(path)
        .map(|path| path.file_name().to_string())
        .map_err(|error| format!("远程路径无效：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shellrs_ssh::sftp::{FileMetadata, SftpChannelOpener, TransferDetail};
    use shellrs_ssh::{SftpChannel, SshConnector};

    fn entry(name: &str, kind: EntryKind, size: u64, modified: Option<u32>) -> DirectoryEntry {
        DirectoryEntry::new(name, FileMetadata::new(kind, size, modified, None))
    }

    #[test]
    fn remote_entry_keeps_name_kind_size_and_mtime() {
        let file = RemoteEntry::from_entry(&entry("a.txt", EntryKind::File, 1234, Some(1_700_000_000)));
        assert_eq!(file.name, "a.txt");
        assert!(!file.is_dir);
        assert!(!file.is_symlink);
        assert_eq!(file.size, 1234);
        assert_eq!(file.modified, Some(1_700_000_000));

        let dir = RemoteEntry::from_entry(&entry("src", EntryKind::Directory, 0, None));
        assert!(dir.is_dir);
        assert_eq!(dir.size, 0);
        assert_eq!(dir.modified, None);

        let link = RemoteEntry::from_entry(&entry("latest", EntryKind::Symlink, 0, None));
        assert!(!link.is_dir);
        assert!(link.is_symlink);
    }

    #[test]
    fn join_remote_path_joins_and_rejects_bad_names() {
        assert_eq!(join_remote_path("/home/u", "a.txt").unwrap(), "/home/u/a.txt");
        assert_eq!(join_remote_path("/home/u/", "a.txt").unwrap(), "/home/u/a.txt");
        assert_eq!(join_remote_path("/", "x").unwrap(), "/x");
        assert!(join_remote_path("", "x").is_err());
        assert!(join_remote_path("/a", "..").is_err());
        assert!(join_remote_path("/a", "").is_err());
        assert!(join_remote_path("/a", "b/c").is_err());
    }

    #[test]
    fn remote_parent_and_file_name_follow_remote_rules() {
        assert_eq!(remote_parent("/a/b/c.txt").unwrap(), "/a/b");
        assert_eq!(remote_file_name("/a/b/c.txt").unwrap(), "c.txt");
        assert_eq!(remote_parent("/").unwrap(), "/");
        assert_eq!(remote_file_name("/").unwrap(), "");
        assert_eq!(remote_parent("/a/").unwrap(), "/");
        assert_eq!(remote_file_name("/a/").unwrap(), "a");
        assert!(remote_parent("").is_err());
    }

    #[test]
    fn list_local_dir_sorts_dirs_first_then_names() {
        let dir = std::env::temp_dir()
            .join(format!("hapcd-sftp-test-{}-local", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("zeta")).unwrap();
        std::fs::create_dir_all(dir.join("alpha")).unwrap();
        std::fs::write(dir.join("b.txt"), b"hello").unwrap();
        std::fs::write(dir.join("A.txt"), b"hi").unwrap();

        let entries = list_local_dir(&dir).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["alpha", "zeta", "A.txt", "b.txt"]);
        assert!(entries[0].is_dir && entries[1].is_dir);
        assert_eq!(entries[2].size, 2);
        assert_eq!(entries[3].size, 5);
        assert!(entries.iter().all(|entry| entry.modified.is_some()));

        assert!(list_local_dir(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_summary_from_progress_counts_items_and_bytes() {
        let progress = TransferProgress::default()
            .with_direction(TransferDirection::Download)
            .with_bytes(300, 1000)
            .with_items(3)
            .with_details(vec![
                TransferDetail::done("/a"),
                TransferDetail::skipped("/b"),
                TransferDetail::failed("/c", Reason::new(SftpError::NotConnected)),
            ]);
        let summary = TransferSummary::from_progress(&progress);
        assert_eq!(summary.direction, TransferDirection::Download);
        assert_eq!(summary.total_files, 3);
        assert_eq!(summary.succeeded, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.total_bytes, 1000);
        assert_eq!(summary.completed_bytes, 300);
        assert!(!summary.is_success());
        assert!(TransferSummary {
            failed: 0,
            ..summary
        }
        .is_success());
    }

    #[test]
    fn stopped_reason_prefers_the_first_failed_item() {
        let progress = TransferProgress::default().with_details(vec![
            TransferDetail::done("/a"),
            TransferDetail::failed("/c", Reason::new(SftpError::NotConnected)),
        ]);
        assert_eq!(stopped_reason(&progress), "SFTP 未连接");

        let empty = TransferProgress::default();
        assert_eq!(stopped_reason(&empty), "传输已停止");
    }

    #[test]
    fn describe_reason_maps_typed_sftp_errors() {
        assert_eq!(
            describe_reason(&Reason::new(SftpError::NotConnected)),
            "SFTP 未连接"
        );
        assert_eq!(
            describe_reason(&Reason::new(SftpError::ListFailed)),
            "读取目录失败"
        );
        assert_eq!(
            describe_reason(&Reason::new(SftpError::HostKeyChanged)),
            "服务器主机密钥已变更，断点续传记录已失效"
        );
        assert_eq!(
            describe_reason(&Reason::new(ChannelError::SftpRefused)),
            "服务器没有开启 SFTP"
        );
    }

    #[test]
    fn describe_disconnect_words_login_failure() {
        assert_eq!(
            describe_disconnect(&Disconnect::LoginFailed(Reason::new(
                SftpError::NotConnected
            ))),
            "SFTP 连接失败：SFTP 未连接"
        );
        assert_eq!(describe_disconnect(&Disconnect::ByUser), "SFTP 已断开");
    }

    /// An opener that can never open a channel: drives the whole
    /// open-failure path (worker thread, event sink, open oneshot) with
    /// no server at all.
    struct FailingOpener;

    impl SftpChannelOpener for FailingOpener {
        fn open(&self) -> BoxFuture<'static, anyhow::Result<SftpChannel>> {
            Box::pin(async { Err(anyhow::anyhow!("no server here")) })
        }
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("hapcd-sftp-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_with_failing_opener_reports_the_failure() {
        let dir = test_dir("failing");
        let connector = SshConnector::new(dir.join("known_hosts"), Arc::new(NoSecrets));
        let route = SftpRoute::Channel {
            endpoint: "test@127.0.0.1:1".to_string(),
            opener: Arc::new(FailingOpener),
        };
        let result = SftpSession::open_with_route(
            connector,
            route,
            dir.join("resume"),
            dir.join("dl-resume"),
        );
        let message = match result {
            Ok(_) => panic!("expected open to fail with a failing opener"),
            Err(message) => message,
        };
        assert!(
            message.contains("SFTP 连接失败"),
            "unexpected open error: {message}"
        );
        assert!(message.contains("no server here"), "unexpected: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_with_route_rejects_an_empty_endpoint() {
        let dir = test_dir("empty-endpoint");
        let connector = SshConnector::new(dir.join("known_hosts"), Arc::new(NoSecrets));
        let route = SftpRoute::Channel {
            endpoint: String::new(),
            opener: Arc::new(FailingOpener),
        };
        let result = SftpSession::open_with_route(
            connector,
            route,
            dir.join("resume"),
            dir.join("dl-resume"),
        );
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
