//! HapCD's own SFTP layer (0.10.6), written from scratch on upstream
//! `russh-sftp` 3.0 over the terminal's SSH connection.
//!
//! Shape (learned from mature SFTP clients' behaviour, fresh code):
//! - One worker thread owns a current-thread tokio runtime and the
//!   SFTP session; the GUI side blocks on `list_dir` / `download` /
//!   `upload` from background threads and drains [`SftpEvent`]s on
//!   Tick (progress + questions).
//! - Transfers scan recursively first (so progress totals are real),
//!   then move files one by one in 64KiB chunks with throttled
//!   progress events and a speed estimate.
//! - Resume: files >= 100KiB go through `<name>.filepart`; a partial
//!   smaller than the source resumes by appending (download: local
//!   partial; upload: remote partial), a partial that cannot match
//!   (larger than source) asks InvalidResume. Publishing is a rename
//!   over the target. Existing targets ask Conflict (overwrite /
//!   skip / cancel); per-file errors ask Error (retry / skip /
//!   cancel). Cancel keeps partials for a later resume.
//! - If the SFTP channel dies mid-batch, the worker reopens it on
//!   the same SSH connection and retries the current file (resume
//!   makes that cheap); if the connection itself is gone, the file
//!   errors through the normal question path.
//!
//! Parity note vs the previous vendored engine: no on-disk resume
//! journal (`.filepart` length + source size/mtime is the record),
//! so a source changed between runs with the same size could resume
//! wrongly — the size check catches most cases; host-key fingerprint
//! is accepted for API compatibility but not journaled.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, mpsc,
};
use std::time::{Duration, Instant};

use russh::client::Msg;
use russh::Channel;
use russh_sftp::client::SftpSession as RusshSftp;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

use super::ssh::{open_channel, SshHandle};

const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK: usize = 64 * 1024;
/// Files at least this large transfer through `.filepart` + resume.
const RESUME_MIN: u64 = 100 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferDirection {
    #[default]
    Download,
    Upload,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferPhase {
    #[default]
    Scanning,
    Transferring,
    Waiting,
    Completed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferChoice {
    Overwrite,
    Skip,
    Retry,
    Restart,
    /// Kept for GUI/question parity; resume is automatic when the
    /// `.filepart` length is sane, so no Resume question is asked.
    #[allow(dead_code)]
    Resume,
    Cancel,
}

#[derive(Clone, Copy, Debug)]
pub struct TransferAnswer {
    choice: TransferChoice,
    #[allow(dead_code)]
    apply_to_all: bool,
}

impl TransferAnswer {
    pub fn new(choice: TransferChoice, apply_to_all: bool) -> Self {
        Self { choice, apply_to_all }
    }
    pub fn choice(&self) -> TransferChoice {
        self.choice
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferQuestionKind {
    Conflict,
    InvalidResume,
    Error,
    /// See TransferChoice::Resume — automatic, never asked.
    #[allow(dead_code)]
    Resume,
}

/// Error text carried by an Error question.
#[derive(Clone, Debug)]
pub struct TransferMessage(String);

impl TransferMessage {
    pub fn error(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub struct TransferQuestion {
    id: u64,
    kind: TransferQuestionKind,
    path: String,
    message: TransferMessage,
    /// Conflict 提问的目标是不是文件夹（合并 vs 覆盖的默认动作不同）。
    is_dir: bool,
}

impl TransferQuestion {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn kind(&self) -> TransferQuestionKind {
        self.kind
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn message(&self) -> &TransferMessage {
        &self.message
    }
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }
}

#[derive(Clone, Debug, Default)]
pub struct TransferProgress {
    direction: TransferDirection,
    phase: TransferPhase,
    total_files: usize,
    succeeded: usize,
    skipped: usize,
    failed: usize,
    total_bytes: u64,
    completed_bytes: u64,
    current_source: String,
    bytes_per_second: u64,
}

// Getters are the GUI-facing surface (activity panel / tests); not
// every one is read on every build path.
#[allow(dead_code)]
impl TransferProgress {
    pub fn direction(&self) -> TransferDirection {
        self.direction
    }
    pub fn phase(&self) -> TransferPhase {
        self.phase
    }
    pub fn total(&self) -> usize {
        self.total_files
    }
    pub fn succeeded(&self) -> usize {
        self.succeeded
    }
    pub fn skipped(&self) -> usize {
        self.skipped
    }
    pub fn failed(&self) -> usize {
        self.failed
    }
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
    pub fn completed_bytes(&self) -> u64 {
        self.completed_bytes
    }
    pub fn current_source(&self) -> &str {
        &self.current_source
    }
    pub fn bytes_per_second(&self) -> u64 {
        self.bytes_per_second
    }
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            if self.phase == TransferPhase::Completed {
                1.0
            } else {
                0.0
            }
        } else {
            (self.completed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
                as f32
        }
    }
}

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
            direction: progress.direction,
            total_files: progress.total_files,
            succeeded: progress.succeeded,
            skipped: progress.skipped,
            failed: progress.failed,
            total_bytes: progress.total_bytes,
            completed_bytes: progress.completed_bytes,
        }
    }
    pub fn is_success(&self) -> bool {
        self.failed == 0
    }
}

#[derive(Debug)]
pub enum SftpEvent {
    Connected { home: String },
    Disconnected(String),
    Progress(TransferProgress),
    Question(TransferQuestion),
    /// GUI handles it; current worker reports through Progress/Idle.
    #[allow(dead_code)]
    Notice(String),
    Idle,
}

enum Command {
    List {
        request_id: u64,
        path: String,
    },
    Download {
        remote: String,
        local: PathBuf,
    },
    Upload {
        local: PathBuf,
        remote: String,
    },
    Answer {
        request_id: u64,
        answer: TransferAnswer,
    },
    /// 远程编辑：读文件（带大小上限）/ 写文件（原子发布）/ 查状态。
    ReadFile {
        request_id: u64,
        path: String,
        max_bytes: u64,
    },
    WriteFile {
        request_id: u64,
        path: String,
        bytes: Vec<u8>,
    },
    Stat {
        request_id: u64,
        path: String,
    },
    /// 文件面板操作（0.14.0）：建目录/重命名/删除。
    FsOp {
        request_id: u64,
        op: FsOp,
    },
    Cancel,
    Shutdown,
}

/// 远程文件面板操作（0.14.0）。
#[derive(Debug, Clone)]
pub enum FsOp {
    Mkdir(String),
    Rename(String, String),
    Remove { path: String, is_dir: bool },
}

struct Shared {
    pending_open: Mutex<Option<mpsc::Sender<Result<String, String>>>>,
    pending_lists: Mutex<HashMap<u64, mpsc::Sender<Result<Vec<RemoteEntry>, String>>>>,
    pending_reads: Mutex<HashMap<u64, mpsc::Sender<Result<RemoteFileData, String>>>>,
    pending_writes: Mutex<HashMap<u64, mpsc::Sender<Result<RemoteStat, String>>>>,
    pending_stats: Mutex<HashMap<u64, mpsc::Sender<Result<RemoteStat, String>>>>,
    pending_fsops: Mutex<HashMap<u64, mpsc::Sender<Result<(), String>>>>,
    pending_transfer: Mutex<Option<mpsc::Sender<Result<TransferSummary, String>>>>,
    answers: Mutex<HashMap<u64, mpsc::Sender<TransferAnswer>>>,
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
            pending_reads: Mutex::new(HashMap::new()),
            pending_writes: Mutex::new(HashMap::new()),
            pending_stats: Mutex::new(HashMap::new()),
            pending_fsops: Mutex::new(HashMap::new()),
            pending_transfer: Mutex::new(None),
            answers: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            transfer_busy: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            done: AtomicBool::new(false),
        }
    }
}

pub struct SftpSession {
    commands: mpsc::Sender<Command>,
    events: Mutex<mpsc::Receiver<SftpEvent>>,
    shared: Arc<Shared>,
}

/// 远程文件状态（编辑器打开/上传前比对用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteStat {
    pub size: u64,
    pub modified: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct RemoteFileData {
    pub bytes: Vec<u8>,
    pub stat: RemoteStat,
}

impl SftpSession {
    /// Open SFTP on the terminal's SSH connection. Blocks until the
    /// channel is up (call from a background thread).
    pub fn open(
        handle: Arc<AsyncMutex<SshHandle>>,
        endpoint: &str,
        _fingerprint: &str,
    ) -> Result<SftpSession, String> {
        if endpoint.is_empty() {
            return Err("SFTP endpoint 不能为空（user@host:port）".to_string());
        }
        let shared = Arc::new(Shared::default());
        let (gui_tx, gui_rx) = mpsc::channel::<SftpEvent>();
        let (open_tx, open_rx) = mpsc::channel::<Result<String, String>>();
        *shared.pending_open.lock().unwrap_or_else(|e| e.into_inner()) = Some(open_tx);
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        spawn_worker(handle, cmd_rx, shared.clone(), gui_tx);
        let session = SftpSession {
            commands: cmd_tx,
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
                session.shutdown();
                Err("打开 SFTP 通道超时（45 秒）".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("SFTP 会话在打开时已结束".to_string())
            }
        }
    }

    pub fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.check_alive()?;
        validate_remote_path(path)?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.shared
            .pending_lists
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id, tx);
        if self
            .commands
            .send(Command::List {
                request_id,
                path: path.to_string(),
            })
            .is_err()
        {
            self.shared
                .pending_lists
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&request_id);
            return Err("SFTP 会话已结束".to_string());
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.shared
                    .pending_lists
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id);
                Err("列出目录超时（60 秒）".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("SFTP 会话已结束".to_string())
            }
        }
    }

    pub fn download(&self, remote: &str, local: &Path) -> Result<TransferSummary, String> {
        self.check_alive()?;
        validate_remote_path(remote)?;
        if !local.is_absolute() {
            return Err("本地下载目标必须是绝对路径".to_string());
        }
        self.run_transfer(Command::Download {
            remote: remote.to_string(),
            local: local.to_path_buf(),
        })
    }

    pub fn upload(&self, local: &Path, remote: &str) -> Result<TransferSummary, String> {
        self.check_alive()?;
        validate_remote_path(remote)?;
        self.run_transfer(Command::Upload {
            local: local.to_path_buf(),
            remote: remote.to_string(),
        })
    }

    /// 读远程文件全文（超过 max_bytes 报错，不截断）。
    pub fn read_file(&self, path: &str, max_bytes: u64) -> Result<RemoteFileData, String> {
        self.check_alive()?;
        validate_remote_path(path)?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.shared.pending_reads.lock().unwrap_or_else(|e| e.into_inner()).insert(request_id, tx);
        if self.commands.send(Command::ReadFile { request_id, path: path.to_string(), max_bytes }).is_err() {
            self.shared.pending_reads.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
            return Err("SFTP 会话已结束".to_string());
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err("读取远程文件超时（60 秒）".to_string()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("SFTP 会话已结束".to_string()),
        }
    }

    /// 写远程文件：先写 `.hapcd-edit` 临时名再 rename 发布。
    pub fn write_file(&self, path: &str, bytes: Vec<u8>) -> Result<RemoteStat, String> {
        self.check_alive()?;
        validate_remote_path(path)?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.shared.pending_writes.lock().unwrap_or_else(|e| e.into_inner()).insert(request_id, tx);
        if self.commands.send(Command::WriteFile { request_id, path: path.to_string(), bytes }).is_err() {
            self.shared.pending_writes.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
            return Err("SFTP 会话已结束".to_string());
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err("写入远程文件超时（60 秒）".to_string()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("SFTP 会话已结束".to_string()),
        }
    }

    pub fn stat(&self, path: &str) -> Result<RemoteStat, String> {
        self.check_alive()?;
        validate_remote_path(path)?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.shared.pending_stats.lock().unwrap_or_else(|e| e.into_inner()).insert(request_id, tx);
        if self.commands.send(Command::Stat { request_id, path: path.to_string() }).is_err() {
            self.shared.pending_stats.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
            return Err("SFTP 会话已结束".to_string());
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err("查询远程文件超时（60 秒）".to_string()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("SFTP 会话已结束".to_string()),
        }
    }

    /// 文件面板操作：建目录/重命名/删除（0.14.0）。阻塞调用，
    /// 后台线程里跑。
    pub fn fs_op(&self, op: FsOp) -> Result<(), String> {
        self.check_alive()?;
        let request_id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.shared.pending_fsops.lock().unwrap_or_else(|e| e.into_inner()).insert(request_id, tx);
        if self.commands.send(Command::FsOp { request_id, op }).is_err() {
            self.shared.pending_fsops.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
            return Err("SFTP 会话已结束".to_string());
        }
        match rx.recv_timeout(LIST_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err("远程文件操作超时（60 秒）".to_string()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("SFTP 会话已结束".to_string()),
        }
    }

    pub fn answer_question(
        &self,
        question_id: u64,
        answer: TransferAnswer,
    ) -> Result<(), String> {
        self.check_alive()?;
        self.commands
            .send(Command::Answer {
                request_id: question_id,
                answer,
            })
            .map_err(|_| "SFTP 会话已结束".to_string())
    }

    pub fn cancel(&self) -> Result<(), String> {
        // Only a running transfer can be cancelled; queueing a Cancel
        // while idle would poison the next transfer (the worker would
        // set the flag after run_transfer reset it).
        if self.shared.transfer_busy.load(Ordering::Acquire) {
            self.shared.cancel_requested.store(true, Ordering::Release);
            self.commands
                .send(Command::Cancel)
                .map_err(|_| "SFTP 会话已结束".to_string())?;
        }
        Ok(())
    }

    pub fn try_recv(&self) -> Option<SftpEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_recv()
            .ok()
    }

    pub fn is_done(&self) -> bool {
        self.shared.done.load(Ordering::Acquire)
    }

    pub fn shutdown(&self) {
        // Dropping/shutting down mid-transfer cancels it (partials are
        // kept for resume); the Shutdown command itself is only read
        // between transfers / while a question is up.
        self.shared.cancel_requested.store(true, Ordering::Release);
        let _ = self.commands.send(Command::Shutdown);
    }

    fn run_transfer(&self, command: Command) -> Result<TransferSummary, String> {
        self.check_alive()?;
        if self.shared.transfer_busy.swap(true, Ordering::AcqRel) {
            return Err("已有传输在进行，请等它完成".to_string());
        }
        self.shared.cancel_requested.store(false, Ordering::Release);
        let (done_tx, done_rx) = mpsc::channel();
        *self
            .shared
            .pending_transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(done_tx);
        if self.commands.send(command).is_err() {
            *self
                .shared
                .pending_transfer
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.shared.transfer_busy.store(false, Ordering::Release);
            return Err("SFTP 会话已结束".to_string());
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
    }
}

fn validate_remote_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.contains('\0') {
        return Err("远程路径无效".to_string());
    }
    Ok(())
}

/// Join a remote directory and a file name (POSIX rules always).
pub fn join_remote_path(dir: &str, name: &str) -> Result<String, String> {
    validate_remote_path(dir)?;
    // 1.0.44：反斜杠/冒号/控制字符一并拒，防 Windows 下 ..\..\ 穿越下载目录。
    if name.is_empty() || name == "." || name == ".."
        || name.contains(['/', '\\', ':']) || name.chars().any(|c| c.is_control())
        || name.ends_with(['.', ' ']) {
        return Err(format!("文件名无效：{name}"));
    }
    Ok(format!("{}/{name}", dir.trim_end_matches('/')))
}

pub fn remote_parent(path: &str) -> Result<String, String> {
    validate_remote_path(path)?;
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok("/".to_string());
    }
    match trimmed.rfind('/') {
        Some(0) | None => Ok("/".to_string()),
        Some(i) => Ok(trimmed[..i].to_string()),
    }
}

pub fn remote_file_name(path: &str) -> Result<String, String> {
    validate_remote_path(path)?;
    let trimmed = path.trim_end_matches('/');
    Ok(trimmed
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string())
}

pub fn list_local_dir(path: &Path) -> Result<Vec<LocalEntry>, String> {
    let read = std::fs::read_dir(path)
        .map_err(|e| format!("无法读取本地目录 {}：{e}", path.display()))?;
    let mut entries = Vec::new();
    for entry in read {
        let entry =
            entry.map_err(|e| format!("读取本地目录 {} 失败：{e}", path.display()))?;
        let metadata = entry
            .metadata()
            .map_err(|e| format!("读取 {} 失败：{e}", entry.path().display()))?;
        entries.push(LocalEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: metadata.is_dir(),
            size: metadata.len(),
            modified: metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| u32::try_from(d.as_secs()).ok()),
        });
    }
    entries.sort_by(|a, b| {
        (!a.is_dir)
            .cmp(&(!b.is_dir))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

// ---------- worker ----------

struct Worker {
    handle: Arc<AsyncMutex<SshHandle>>,
    sftp: Option<RusshSftp>,
    shared: Arc<Shared>,
    gui_tx: mpsc::Sender<SftpEvent>,
    /// Commands received while a transfer question was up; processed
    /// in order once the transfer finishes.
    deferred: std::collections::VecDeque<Command>,
}

fn spawn_worker(
    handle: Arc<AsyncMutex<SshHandle>>,
    cmd_rx: mpsc::Receiver<Command>,
    shared: Arc<Shared>,
    gui_tx: mpsc::Sender<SftpEvent>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                if let Some(tx) = shared
                    .pending_open
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = tx.send(Err(format!("无法启动 SFTP 运行时：{e}")));
                }
                shared.done.store(true, Ordering::Release);
                return;
            }
        };
        let mut worker = Worker {
            handle,
            sftp: None,
            shared: shared.clone(),
            gui_tx,
            deferred: std::collections::VecDeque::new(),
        };
        runtime.block_on(worker.run(cmd_rx));
        shared.done.store(true, Ordering::Release);
        if let Some(tx) = shared
            .pending_open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(Err("SFTP 会话已结束".to_string()));
        }
        shared
            .pending_lists
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *shared
            .pending_transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    });
}

impl Worker {
    async fn run(&mut self, cmd_rx: mpsc::Receiver<Command>) {
        // Open the first SFTP channel + learn home.
        match self.open_sftp().await {
            Ok(home) => {
                if let Some(tx) = self
                    .shared
                    .pending_open
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = tx.send(Ok(home.clone()));
                }
                let _ = self.gui_tx.send(SftpEvent::Connected { home });
            }
            Err(message) => {
                if let Some(tx) = self
                    .shared
                    .pending_open
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = tx.send(Err(message.clone()));
                }
                let _ = self
                    .gui_tx
                    .send(SftpEvent::Disconnected(format!("SFTP 连接失败：{message}")));
                return;
            }
        }
        // Commands arrive on a std channel; bridge via spawn_blocking.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        tokio::task::spawn_blocking(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                if tx.send(cmd).is_err() {
                    break;
                }
            }
        });
        loop {
            let cmd = match self.deferred.pop_front() {
                Some(cmd) => cmd,
                None => match rx.recv().await {
                    Some(cmd) => cmd,
                    None => break,
                },
            };
            match cmd {
                Command::Shutdown => break,
                Command::Cancel => {
                    self.shared.cancel_requested.store(true, Ordering::Release);
                }
                Command::Answer { request_id, answer } => {
                    if let Some(tx) = self
                        .shared
                        .answers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&request_id)
                    {
                        let _ = tx.send(answer);
                    }
                }
                Command::List { request_id, path } => {
                    let result = self.list_dir(&path).await;
                    if let Some(tx) = self
                        .shared
                        .pending_lists
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&request_id)
                    {
                        let _ = tx.send(result);
                    }
                }
                Command::ReadFile { request_id, path, max_bytes } => {
                    let result = self.read_file(&path, max_bytes).await;
                    if let Some(tx) = self.shared.pending_reads.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id) {
                        let _ = tx.send(result);
                    }
                }
                Command::WriteFile { request_id, path, bytes } => {
                    let result = self.write_file(&path, &bytes).await;
                    if let Some(tx) = self.shared.pending_writes.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id) {
                        let _ = tx.send(result);
                    }
                }
                Command::Stat { request_id, path } => {
                    let result = self.stat(&path).await;
                    if let Some(tx) = self.shared.pending_stats.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id) {
                        let _ = tx.send(result);
                    }
                }
                Command::FsOp { request_id, op } => {
                    let result = self.fs_op(&op).await;
                    if let Some(tx) = self.shared.pending_fsops.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id) {
                        let _ = tx.send(result);
                    }
                }
                Command::Download { remote, local } => {
                    self.transfer(TransferDirection::Download, &remote, &local, &mut rx)
                        .await;
                }
                Command::Upload { local, remote } => {
                    self.transfer(TransferDirection::Upload, &remote, &local, &mut rx)
                        .await;
                }
            }
        }
        let _ = self.gui_tx.send(SftpEvent::Disconnected("SFTP 已断开".to_string()));
    }

    async fn open_sftp(&mut self) -> Result<String, String> {
        let channel: Channel<Msg> = open_channel(&self.handle).await?;
        tokio::time::timeout(
            Duration::from_secs(15),
            channel.request_subsystem(true, "sftp"),
        )
        .await
        .map_err(|_| "打开 SFTP 通道超时".to_string())?
        .map_err(|e| format!("服务器没有开启 SFTP：{e}"))?;
        let sftp = tokio::time::timeout(
            Duration::from_secs(15),
            RusshSftp::new(channel.into_stream()),
        )
        .await
        .map_err(|_| "打开 SFTP 通道超时".to_string())?
        .map_err(|e| format!("SFTP 启动失败：{e}"))?;
        sftp.set_timeout(30);
        let home = sftp
            .canonicalize(".")
            .await
            .unwrap_or_else(|_| "/".to_string());
        self.sftp = Some(sftp);
        Ok(home)
    }

    async fn ensure_sftp(&mut self) -> Result<(), String> {
        if self.sftp.is_none() {
            self.open_sftp().await?;
        }
        Ok(())
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteStat, String> {
        self.ensure_sftp().await?;
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let meta = sftp
            .metadata(path.to_string())
            .await
            .map_err(|e| format!("查询远程文件失败：{e}"))?;
        Ok(RemoteStat { size: meta.size.unwrap_or(0), modified: meta.mtime })
    }

    async fn read_file(&mut self, path: &str, max_bytes: u64) -> Result<RemoteFileData, String> {
        let stat = self.stat(path).await?;
        if stat.size > max_bytes {
            return Err(format!(
                "文件 {} 超过可编辑上限 {}，未打开。",
                crate::progress::human_size(stat.size),
                crate::progress::human_size(max_bytes)
            ));
        }
        self.ensure_sftp().await?;
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let mut file = sftp.open(path.to_string()).await.map_err(|e| format!("打开远程文件失败：{e}"))?;
        let mut bytes = Vec::with_capacity(stat.size as usize);
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = file.read(&mut buf).await.map_err(|e| format!("读取远程文件失败：{e}"))?;
            if n == 0 { break; }
            bytes.extend_from_slice(&buf[..n]);
            if bytes.len() as u64 > max_bytes {
                return Err("文件在读取时超过可编辑上限，未打开。".to_string());
            }
        }
        Ok(RemoteFileData { stat: RemoteStat { size: bytes.len() as u64, modified: stat.modified }, bytes })
    }

    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<RemoteStat, String> {
        self.ensure_sftp().await?;
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let part = format!("{path}.hapcd-edit");
        {
            let mut file = sftp
                .open_with_flags(part.clone(), OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE)
                .await
                .map_err(|e| format!("打开远程临时文件失败：{e}"))?;
            file.write_all(bytes).await.map_err(|e| format!("写入远程文件失败：{e}"))?;
            file.flush().await.map_err(|e| format!("写入远程文件失败：{e}"))?;
        }
        publish_remote(sftp, &part, path).await?;
        self.stat(path).await
    }

    async fn fs_op(&mut self, op: &FsOp) -> Result<(), String> {
        self.ensure_sftp().await?;
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        match op {
            FsOp::Mkdir(path) => sftp
                .create_dir(path.clone())
                .await
                .map_err(|e| format!("新建远程文件夹失败：{e}")),
            FsOp::Rename(from, to) => sftp
                .rename(from.clone(), to.clone())
                .await
                .map_err(|e| format!("远程重命名失败：{e}")),
            FsOp::Remove { path, is_dir } => {
                if *is_dir {
                    sftp.remove_dir(path.clone())
                        .await
                        .map_err(|e| format!("删除远程文件夹失败（非空目录删不掉）：{e}"))
                } else {
                    sftp.remove_file(path.clone())
                        .await
                        .map_err(|e| format!("删除远程文件失败：{e}"))
                }
            }
        }
    }

    async fn list_dir(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        match self.list_dir_once(path).await {
            Ok(entries) => Ok(entries),
            Err(first) => {
                // Channel may be dead (server closed it / connection
                // hiccup): reopen on the same SSH connection and retry
                // once before surfacing the error.
                self.sftp = None;
                match self.list_dir_once(path).await {
                    Ok(entries) => Ok(entries),
                    Err(_) => Err(first),
                }
            }
        }
    }

    async fn list_dir_once(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.ensure_sftp().await?;
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let read_dir = sftp
            .read_dir(path.to_string())
            .await
            .map_err(|e| format!("读取目录失败：{e}"))?;
        let mut entries: Vec<RemoteEntry> = read_dir
            .map(|entry| {
                let metadata = entry.metadata();
                RemoteEntry {
                    name: entry.file_name(),
                    is_dir: metadata.is_dir(),
                    is_symlink: metadata.is_symlink(),
                    size: metadata.size.unwrap_or(0),
                    modified: metadata.mtime,
                }
            })
            .filter(|e| e.name != "." && e.name != "..")
            .collect();
        entries.sort_by(|a, b| {
            (!a.is_dir)
                .cmp(&(!b.is_dir))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    /// Ask a question and wait for the GUI answer, still servicing
    /// Cancel/Answer commands from the command stream.
    async fn ask(
        &mut self,
        kind: TransferQuestionKind,
        path: &str,
        message: &str,
        is_dir: bool,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) -> TransferChoice {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, answer_rx) = mpsc::channel::<TransferAnswer>();
        self.shared
            .answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let _ = self.gui_tx.send(SftpEvent::Question(TransferQuestion {
            id,
            kind,
            path: path.to_string(),
            message: TransferMessage(message.to_string()),
            is_dir,
        }));
        // Poll the std answer channel while draining commands.
        loop {
            if self.shared.cancel_requested.load(Ordering::Acquire) {
                self.shared
                    .answers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return TransferChoice::Cancel;
            }
            match answer_rx.try_recv() {
                Ok(answer) => return answer.choice(),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return TransferChoice::Cancel;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                Ok(Some(Command::Answer { request_id, answer })) => {
                    if let Some(tx) = self
                        .shared
                        .answers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&request_id)
                    {
                        let _ = tx.send(answer);
                    }
                }
                Ok(Some(Command::Cancel)) => {
                    self.shared.cancel_requested.store(true, Ordering::Release);
                }
                Ok(Some(Command::Shutdown)) => {
                    self.shared.cancel_requested.store(true, Ordering::Release);
                    return TransferChoice::Cancel;
                }
                Ok(Some(other)) => self.deferred.push_back(other),
                Ok(None) => return TransferChoice::Cancel,
                Err(_) => {}
            }
        }
    }

    async fn transfer(
        &mut self,
        direction: TransferDirection,
        remote: &str,
        local: &Path,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) {
        let result = self.transfer_inner(direction, remote, local, rx).await;
        self.shared.transfer_busy.store(false, Ordering::Release);
        if let Some(tx) = self
            .shared
            .pending_transfer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(result);
        }
        let _ = self.gui_tx.send(SftpEvent::Idle);
    }

    async fn transfer_inner(
        &mut self,
        direction: TransferDirection,
        remote: &str,
        local: &Path,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) -> Result<TransferSummary, String> {
        self.ensure_sftp().await?;
        let mut progress = TransferProgress {
            direction,
            phase: TransferPhase::Scanning,
            ..Default::default()
        };
        self.emit(&progress);
        // 文件夹冲突（0.11.2）：整目录传输且目标目录已存在时先问
        // 合并/跳过/取消；合并后同名文件仍逐个问文件冲突。
        let folder_target: Option<String> = match direction {
            TransferDirection::Download => {
                let name = remote_file_name(remote)?;
                let target = local.join(&name);
                let src_is_dir = match self.sftp.as_ref() {
                    Some(sftp) => sftp
                        .symlink_metadata(remote.to_string())
                        .await
                        .map(|m| m.is_dir())
                        .unwrap_or(false),
                    None => false,
                };
                (src_is_dir && target.is_dir())
                    .then(|| target.to_string_lossy().into_owned())
            }
            TransferDirection::Upload => {
                if local.is_dir() {
                    let name = local
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let target = join_remote_path(remote, &name)?;
                    let exists_dir = match self.sftp.as_ref() {
                        Some(sftp) => sftp
                            .metadata(target.clone())
                            .await
                            .map(|m| m.is_dir())
                            .unwrap_or(false),
                        None => false,
                    };
                    exists_dir.then_some(target)
                } else {
                    None
                }
            }
        };
        if let Some(target) = folder_target {
            progress.phase = TransferPhase::Waiting;
            self.emit(&progress);
            let choice = self
                .ask(
                    TransferQuestionKind::Conflict,
                    &target,
                    "目标文件夹已存在",
                    true,
                    rx,
                )
                .await;
            progress.phase = TransferPhase::Transferring;
            match choice {
                TransferChoice::Overwrite | TransferChoice::Retry => {}
                TransferChoice::Skip => {
                    progress.phase = TransferPhase::Completed;
                    self.emit(&progress);
                    return Ok(TransferSummary::from_progress(&progress));
                }
                _ => {
                    progress.phase = TransferPhase::Stopped;
                    self.emit(&progress);
                    return Err("传输已取消".to_string());
                }
            }
        }
        // Scan into a flat file list: (source path, target path, size).
        // For download source=remote target=local; upload the reverse.
        let items = match direction {
            TransferDirection::Download => {
                let name = remote_file_name(remote)?;
                if name.is_empty() {
                    return Err("远程路径无效".to_string());
                }
                self.scan_remote(remote, &local.join(&name)).await?
            }
            TransferDirection::Upload => {
                let name = local
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or_else(|| "本地路径无效".to_string())?;
                let target = join_remote_path(remote, &name)?;
                let (items, dirs) = scan_local(local, &target)?;
                if let Some(sftp) = self.sftp.as_ref() {
                    for dir in &dirs {
                        ensure_remote_dir(sftp, dir).await;
                    }
                }
                items
            }
        };
        progress.total_files = items.len();
        progress.total_bytes = items.iter().map(|i| i.size).sum();
        progress.phase = TransferPhase::Transferring;
        self.emit(&progress);

        let started = Instant::now();
        let mut last_emit = Instant::now();
        for item in &items {
            if self.shared.cancel_requested.load(Ordering::Acquire) {
                progress.phase = TransferPhase::Stopped;
                self.emit(&progress);
                return Err("传输已取消".to_string());
            }
            progress.current_source = item.source.clone();
            self.emit(&progress);
            // Per-file loop: conflict / error questions can retry.
            // completed_bytes is reset to the per-item base on every
            // attempt so a retry (which re-adds the resume offset)
            // never double-counts.
            let item_base = progress.completed_bytes;
            let mut mode = Attempt::Normal;
            loop {
                progress.completed_bytes = item_base;
                match self
                    .transfer_one(direction, item, mode, &mut progress, started, &mut last_emit)
                    .await
                {
                    Ok(Outcome::Done) => {
                        progress.succeeded += 1;
                        break;
                    }
                    Ok(Outcome::Conflict) => {
                        progress.phase = TransferPhase::Waiting;
                        self.emit(&progress);
                        let choice = self
                            .ask(
                                TransferQuestionKind::Conflict,
                                &item.target,
                                "目标已存在",
                                false,
                                rx,
                            )
                            .await;
                        progress.phase = TransferPhase::Transferring;
                        match choice {
                            TransferChoice::Overwrite | TransferChoice::Retry => {
                                // Overwrite may still resume/publish a
                                // complete .filepart.
                                mode = Attempt::Overwrite;
                            }
                            TransferChoice::Skip => {
                                progress.skipped += 1;
                                progress.completed_bytes = item_base + item.size;
                                break;
                            }
                            _ => {
                                progress.phase = TransferPhase::Stopped;
                                self.emit(&progress);
                                return Err("传输已取消".to_string());
                            }
                        }
                    }
                    Ok(Outcome::InvalidResume) => {
                        progress.phase = TransferPhase::Waiting;
                        self.emit(&progress);
                        let choice = self
                            .ask(
                                TransferQuestionKind::InvalidResume,
                                &item.target,
                                "临时文件和续传记录对不上",
                                false,
                                rx,
                            )
                            .await;
                        progress.phase = TransferPhase::Transferring;
                        match choice {
                            TransferChoice::Restart | TransferChoice::Retry => {
                                // Invalid partial: discard and redo.
                                mode = Attempt::Restart;
                            }
                            TransferChoice::Skip => {
                                progress.skipped += 1;
                                progress.completed_bytes = item_base + item.size;
                                break;
                            }
                            _ => {
                                progress.phase = TransferPhase::Stopped;
                                self.emit(&progress);
                                return Err("传输已取消".to_string());
                            }
                        }
                    }
                    Err(message) => {
                        if self.shared.cancel_requested.load(Ordering::Acquire) {
                            progress.phase = TransferPhase::Stopped;
                            self.emit(&progress);
                            return Err("传输已取消".to_string());
                        }
                        progress.phase = TransferPhase::Waiting;
                        self.emit(&progress);
                        let choice = self
                            .ask(
                                TransferQuestionKind::Error,
                                &item.source,
                                &message,
                                false,
                                rx,
                            )
                            .await;
                        progress.phase = TransferPhase::Transferring;
                        match choice {
                            TransferChoice::Retry | TransferChoice::Restart => {
                                // Channel may be dead: reopen before retry.
                                mode = Attempt::Normal;
                                self.sftp = None;
                                let _ = self.ensure_sftp().await;
                            }
                            TransferChoice::Skip => {
                                progress.failed += 1;
                                break;
                            }
                            _ => {
                                progress.phase = TransferPhase::Stopped;
                                self.emit(&progress);
                                return Err("传输已取消".to_string());
                            }
                        }
                    }
                }
            }
            self.emit(&progress);
        }
        progress.phase = TransferPhase::Completed;
        progress.current_source.clear();
        self.emit(&progress);
        Ok(TransferSummary::from_progress(&progress))
    }

    fn emit(&self, progress: &TransferProgress) {
        let _ = self.gui_tx.send(SftpEvent::Progress(progress.clone()));
    }

    async fn scan_remote(
        &mut self,
        remote: &str,
        local_target: &Path,
    ) -> Result<Vec<Item>, String> {
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let metadata = sftp
            .symlink_metadata(remote.to_string())
            .await
            .map_err(|e| format!("远程文件不存在：{e}"))?;
        if !metadata.is_dir() {
            return Ok(vec![Item {
                source: remote.to_string(),
                target: local_target.to_string_lossy().into_owned(),
                size: metadata.size.unwrap_or(0),
            }]);
        }
        // Breadth-first recursive scan.
        let mut items = Vec::new();
        let mut stack = vec![(remote.to_string(), local_target.to_path_buf())];
        while let Some((dir, local_dir)) = stack.pop() {
            std::fs::create_dir_all(&local_dir)
                .map_err(|e| format!("无法创建本地目录 {}：{e}", local_dir.display()))?;
            for entry in self.list_dir(&dir).await? {
                let child_remote = join_remote_path(&dir, &entry.name)?;
                let child_local = local_dir.join(&entry.name);
                if entry.is_dir {
                    stack.push((child_remote, child_local));
                } else {
                    items.push(Item {
                        source: child_remote,
                        target: child_local.to_string_lossy().into_owned(),
                        size: entry.size,
                    });
                }
            }
        }
        Ok(items)
    }

    async fn transfer_one(
        &mut self,
        direction: TransferDirection,
        item: &Item,
        mode: Attempt,
        progress: &mut TransferProgress,
        started: Instant,
        last_emit: &mut Instant,
    ) -> Result<Outcome, String> {
        match direction {
            TransferDirection::Download => {
                self.download_one(item, mode, progress, started, last_emit)
                    .await
            }
            TransferDirection::Upload => {
                self.upload_one(item, mode, progress, started, last_emit)
                    .await
            }
        }
    }

    async fn download_one(
        &mut self,
        item: &Item,
        mode: Attempt,
        progress: &mut TransferProgress,
        started: Instant,
        last_emit: &mut Instant,
    ) -> Result<Outcome, String> {
        let target = PathBuf::from(&item.target);
        if target.exists() && mode == Attempt::Normal {
            // Existing target: ask — the GUI contract is Conflict,
            // user decides (overwrite may still publish a complete
            // .filepart without re-downloading).
            return Ok(Outcome::Conflict);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建本地目录 {}：{e}", parent.display()))?;
        }
        // Always stage through .filepart (atomic publish; a failed
        // or cancelled overwrite never destroys the existing file).
        // Resume only for files >= RESUME_MIN.
        let part = PathBuf::from(format!("{}.filepart", item.target));
        let mut offset: u64 = 0;
        if item.size >= RESUME_MIN && mode != Attempt::Restart {
            if let Ok(meta) = std::fs::metadata(&part) {
                offset = meta.len();
                if offset > item.size {
                    return Ok(Outcome::InvalidResume);
                }
                if offset == item.size && item.size > 0 {
                    // Complete partial: publish without re-downloading.
                    std::fs::rename(&part, &target)
                        .map_err(|e| format!("发布文件失败：{e}"))?;
                    progress.completed_bytes += item.size;
                    return Ok(Outcome::Done);
                }
            }
        }
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let mut remote_file = sftp
            .open(item.source.clone())
            .await
            .map_err(|e| format!("打开远程文件失败：{e}"))?;
        if offset > 0 {
            remote_file
                .seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| format!("定位远程文件失败：{e}"))?;
        }
        let mut local_file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(offset == 0)
            .open(&part)
            .await
            .map_err(|e| format!("打开本地文件失败：{e}"))?;
        if offset > 0 {
            local_file
                .seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| format!("定位本地文件失败：{e}"))?;
        }
        progress.completed_bytes += offset;
        let mut buf = vec![0u8; CHUNK];
        loop {
            if self.shared.cancel_requested.load(Ordering::Acquire) {
                let _ = local_file.flush().await;
                return Err("传输已取消".to_string());
            }
            let n = remote_file
                .read(&mut buf)
                .await
                .map_err(|e| format!("下载失败：{e}"))?;
            if n == 0 {
                break;
            }
            local_file
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("写入本地文件失败：{e}"))?;
            progress.completed_bytes += n as u64;
            self.maybe_emit(progress, started, last_emit);
        }
        local_file
            .flush()
            .await
            .map_err(|e| format!("写入本地文件失败：{e}"))?;
        drop(local_file);
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&part, &target).map_err(|e| format!("发布文件失败：{e}"))?;
        Ok(Outcome::Done)
    }

    async fn upload_one(
        &mut self,
        item: &Item,
        mode: Attempt,
        progress: &mut TransferProgress,
        started: Instant,
        last_emit: &mut Instant,
    ) -> Result<Outcome, String> {
        let sftp = self.sftp.as_ref().ok_or_else(|| "SFTP 通道未打开，请重试".to_string())?;
        let target_exists = sftp.try_exists(item.target.clone()).await.unwrap_or(false);
        if target_exists && mode == Attempt::Normal {
            return Ok(Outcome::Conflict);
        }
        // Ensure remote parent directories exist.
        if let Ok(parent) = remote_parent(&item.target) {
            ensure_remote_dir(sftp, &parent).await;
        }
        // Always stage through .filepart; resume only >= RESUME_MIN.
        let part = format!("{}.filepart", item.target);
        let mut offset: u64 = 0;
        if item.size >= RESUME_MIN && mode != Attempt::Restart {
            if let Ok(meta) = sftp.metadata(part.clone()).await {
                offset = meta.size.unwrap_or(0);
                if offset > item.size {
                    return Ok(Outcome::InvalidResume);
                }
                if offset == item.size && item.size > 0 {
                    publish_remote(sftp, &part, &item.target).await?;
                    progress.completed_bytes += item.size;
                    return Ok(Outcome::Done);
                }
            }
        }
        let mut local_file = tokio::fs::File::open(&item.source)
            .await
            .map_err(|e| format!("打开本地文件失败：{e}"))?;
        if offset > 0 {
            local_file
                .seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| format!("定位本地文件失败：{e}"))?;
        }
        let flags = if offset > 0 {
            OpenFlags::WRITE | OpenFlags::APPEND
        } else {
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE
        };
        let mut remote_file = sftp
            .open_with_flags(part.clone(), flags)
            .await
            .map_err(|e| format!("打开远程文件失败：{e}"))?;
        progress.completed_bytes += offset;
        let mut buf = vec![0u8; CHUNK];
        loop {
            if self.shared.cancel_requested.load(Ordering::Acquire) {
                let _ = remote_file.flush().await;
                return Err("传输已取消".to_string());
            }
            let n = local_file
                .read(&mut buf)
                .await
                .map_err(|e| format!("读取本地文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            remote_file
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("上传失败：{e}"))?;
            progress.completed_bytes += n as u64;
            self.maybe_emit(progress, started, last_emit);
        }
        remote_file
            .flush()
            .await
            .map_err(|e| format!("上传失败：{e}"))?;
        drop(remote_file);
        publish_remote(sftp, &part, &item.target).await?;
        Ok(Outcome::Done)
    }

    fn maybe_emit(
        &self,
        progress: &mut TransferProgress,
        started: Instant,
        last_emit: &mut Instant,
    ) {
        if last_emit.elapsed() >= Duration::from_millis(100) {
            let secs = started.elapsed().as_secs_f64();
            if secs > 0.0 {
                progress.bytes_per_second =
                    (progress.completed_bytes as f64 / secs) as u64;
            }
            self.emit(progress);
            *last_emit = Instant::now();
        }
    }
}

/// How one transfer attempt treats an existing target / partial.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// First try / error retry: conflict asks, partial resumes.
    Normal,
    /// User chose overwrite: no conflict ask, partial may resume or
    /// publish if already complete.
    Overwrite,
    /// User chose restart after InvalidResume: partial discarded.
    Restart,
}

enum Outcome {
    Done,
    Conflict,
    InvalidResume,
}

struct Item {
    source: String,
    target: String,
    size: u64,
}

/// Scan a local file/dir into transfer items plus every remote
/// directory that must exist (so empty directories survive upload).
fn scan_local(
    local: &Path,
    remote_target: &str,
) -> Result<(Vec<Item>, Vec<String>), String> {
    let metadata = std::fs::metadata(local)
        .map_err(|e| format!("本地文件不存在 {}：{e}", local.display()))?;
    if !metadata.is_dir() {
        return Ok((
            vec![Item {
                source: local.to_string_lossy().into_owned(),
                target: remote_target.to_string(),
                size: metadata.len(),
            }],
            Vec::new(),
        ));
    }
    let mut items = Vec::new();
    let mut dirs = vec![remote_target.to_string()];
    let mut stack = vec![(local.to_path_buf(), remote_target.to_string())];
    while let Some((dir, remote_dir)) = stack.pop() {
        for entry in list_local_dir(&dir)? {
            let child_local = dir.join(&entry.name);
            let child_remote = join_remote_path(&remote_dir, &entry.name)?;
            if entry.is_dir {
                dirs.push(child_remote.clone());
                stack.push((child_local, child_remote));
            } else {
                items.push(Item {
                    source: child_local.to_string_lossy().into_owned(),
                    target: child_remote,
                    size: entry.size,
                });
            }
        }
    }
    Ok((items, dirs))
}

async fn ensure_remote_dir(sftp: &RusshSftp, dir: &str) {
    // mkdir -p by walking components; errors ignored (exists etc.).
    // Relative dirs stay relative (no leading slash invented).
    let absolute = dir.starts_with('/');
    let mut current = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if absolute || !current.is_empty() {
            current.push('/');
        }
        current.push_str(part);
        let _ = sftp.create_dir(current.clone()).await;
    }
}

async fn publish_remote(sftp: &RusshSftp, part: &str, target: &str) -> Result<(), String> {
    if sftp.try_exists(target.to_string()).await.unwrap_or(false) {
        let _ = sftp.remove_file(target.to_string()).await;
    }
    sftp.rename(part.to_string(), target.to_string())
        .await
        .map_err(|e| format!("发布文件失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_remote_path_joins_and_rejects_bad_names() {
        assert_eq!(join_remote_path("/home/u", "a.txt").unwrap(), "/home/u/a.txt");
        assert_eq!(join_remote_path("/home/u/", "a.txt").unwrap(), "/home/u/a.txt");
        assert_eq!(join_remote_path("/", "x").unwrap(), "/x");
        assert!(join_remote_path("", "x").is_err());
        assert!(join_remote_path("/a", "..").is_err());
        assert!(join_remote_path("/a", "").is_err());
        assert!(join_remote_path("/a", "b/c").is_err());
        assert!(join_remote_path("/a", "..\\..\\evil.exe").is_err());
        assert!(join_remote_path("/a", "C:evil").is_err());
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
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "zeta", "A.txt", "b.txt"]);
        assert!(entries[0].is_dir && entries[1].is_dir);
        assert_eq!(entries[2].size, 2);
        assert!(list_local_dir(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_local_recurses_with_remote_targets() {
        let dir = std::env::temp_dir()
            .join(format!("hapcd-sftp-test-{}-scan", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"hello").unwrap();
        let (items, dirs) = scan_local(&dir, "/remote/dir").unwrap();
        assert!(dirs.iter().any(|d| d == "/remote/dir"));
        assert!(dirs.iter().any(|d| d == "/remote/dir/sub"));
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|i| i.target == "/remote/dir/a.txt" && i.size == 2));
        assert!(items
            .iter()
            .any(|i| i.target == "/remote/dir/sub/b.txt" && i.size == 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_fraction_and_summary() {
        let mut progress = TransferProgress {
            direction: TransferDirection::Download,
            total_files: 3,
            succeeded: 1,
            skipped: 1,
            failed: 1,
            total_bytes: 1000,
            completed_bytes: 300,
            ..Default::default()
        };
        assert!((progress.fraction() - 0.3).abs() < 0.001);
        let summary = TransferSummary::from_progress(&progress);
        assert_eq!(summary.total_files, 3);
        assert!(!summary.is_success());
        progress.phase = TransferPhase::Completed;
        progress.total_bytes = 0;
        assert_eq!(progress.fraction(), 1.0);
    }
}
