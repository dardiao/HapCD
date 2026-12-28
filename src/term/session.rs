//! Shared session contract for terminal sessions (local PTY and SSH).
//!
//! Pattern follows the Telegram bridge: a worker thread owns the I/O and
//! pushes events through a std mpsc channel; the GUI drains `events` on
//! every 300ms Tick and feeds output bytes into `TermState`. Input and
//! control flow the other way through `input` / `control`.
//!
//! Teardown: a local PTY session carries a synchronous teardown closure
//! (see [`SessionHandle::with_teardown`]) that runs exactly once when
//! the handle is dropped — tab close, manager drop, app quit and
//! test-end all funnel through it — and completes before the drop
//! returns: child killed and reaped, pseudoconsole closed, worker
//! threads joined. This is what keeps Windows conhost processes from
//! being orphaned when a session ends without an explicit Close (the
//! previous asynchronous cleanup raced process exit and leaked
//! spinning conhosts). SSH sessions carry no teardown closure: their
//! worker ends when the channels drop, and there is no local child
//! process or console host to orphan.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

/// Bytes/events flowing from a terminal session to the GUI (drained on Tick).
#[derive(Debug)]
pub enum TermEvent {
    /// Raw output bytes from the PTY / SSH channel — feed into TermState.
    Output(Vec<u8>),
    /// The child process / channel exited. Some(code) = exit code, None = unknown.
    Exited(Option<i32>),
    /// Fatal session error (spawn failed, connection failed, ...). Display as-is in Chinese UI.
    Error(String),
    /// 0.16.4 连接阶段提示行（SSH 解析/TCP/握手/认证）：只写进
    /// 终端画面，不算会话输出（不能触发「已连接」判定/日志/通知）。
    Notice(String),
    /// 0.16.11 SSH shell 通道已打开（不等第一批输出）：GUI 据此
    /// 把状态翻「已连接」；不带画面内容。
    Connected,
}

/// Control messages from the GUI to a session.
#[derive(Debug, Clone, Copy)]
pub enum SessionControl {
    /// Resize the PTY / SSH channel to cols x rows.
    Resize { cols: u32, rows: u32 },
    /// 1.0.39: recover a stuck tty (arrows echo as ^[[A): interrupt a
    /// hung foreground program and restore sane termios locally;
    /// SSH sends Ctrl-C + stty sane instead.
    ResetTerminal,
    /// Terminate the session (close PTY / channel).
    Close,
}

/// Which stages of a local PTY session's synchronous teardown
/// actually completed, recorded by the teardown closure as it runs.
///
/// This exists so a teardown failure is diagnosable instead of a
/// bare "channel still open": `close_completed` distinguishes "the
/// pseudoconsole close never completed (conhost did not exit, so
/// the reader never saw EOF)" from `reader_joined` being false
/// after a completed close ("close finished but the reader did not
/// finish reaping/reporting"). Since 0.8.15 teardown can also
/// force-terminate the session's conhost when the close stalls
/// (see `conhost_win`); `conhost_tracked` / `conhost_terminated` /
/// `conhost_exited` record whether spawn identified the conhost,
/// whether the forced-termination fallback fired, and whether
/// teardown confirmed the console host is gone — together they
/// distinguish "close stuck, fallback fired, conhost died, all
/// good" (a pass) from "conhost never identified" and "conhost
/// survived termination" (failures with different fixes). Tests
/// clone the `Arc` before closing and assert the completion
/// stages after the close returns; the flags are set
/// synchronously during teardown, so reading them right after
/// the close returns needs no waiting. No user-visible behavior
/// reads this; the read side is exercised by the teardown tests,
/// hence the dead-code allowance in non-test builds.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct TeardownReport {
    close_completed: AtomicBool,
    reader_joined: AtomicBool,
    conhost_tracked: AtomicBool,
    conhost_terminated: AtomicBool,
    conhost_exited: AtomicBool,
}

#[allow(dead_code)]
impl TeardownReport {
    /// Record that the pseudoconsole close ran to completion
    /// (Windows: `ClosePseudoConsole` returned, conhost exited).
    pub fn mark_close_completed(&self) {
        self.close_completed.store(true, Ordering::SeqCst);
    }

    /// Record that the reader thread was joined within its bound
    /// (it EOFed, reaped the child, sent `Exited`, and exited).
    pub fn mark_reader_joined(&self) {
        self.reader_joined.store(true, Ordering::SeqCst);
    }

    /// Record that spawn identified and pinned this session's
    /// conhost process (Windows only; stays false elsewhere).
    pub fn mark_conhost_tracked(&self) {
        self.conhost_tracked.store(true, Ordering::SeqCst);
    }

    /// Record that teardown force-terminated conhost because the
    /// pseudoconsole close did not complete promptly (the 0.8.15
    /// fallback fired).
    pub fn mark_conhost_terminated(&self) {
        self.conhost_terminated.store(true, Ordering::SeqCst);
    }

    /// Record that teardown confirmed the console host is gone
    /// (Windows: the conhost process object signaled, or the
    /// close completed without a tracked conhost; elsewhere: the
    /// close completed — there is no console host to orphan).
    pub fn mark_conhost_exited(&self) {
        self.conhost_exited.store(true, Ordering::SeqCst);
    }

    /// Whether the pseudoconsole close completed.
    pub fn close_completed(&self) -> bool {
        self.close_completed.load(Ordering::SeqCst)
    }

    /// Whether the reader thread finished within its join bound.
    pub fn reader_joined(&self) -> bool {
        self.reader_joined.load(Ordering::SeqCst)
    }

    /// Whether spawn identified this session's conhost (Windows).
    pub fn conhost_tracked(&self) -> bool {
        self.conhost_tracked.load(Ordering::SeqCst)
    }

    /// Whether teardown force-terminated conhost (fallback fired).
    pub fn conhost_terminated(&self) -> bool {
        self.conhost_terminated.load(Ordering::SeqCst)
    }

    /// Whether teardown confirmed the console host is gone.
    pub fn conhost_exited(&self) -> bool {
        self.conhost_exited.load(Ordering::SeqCst)
    }
}

/// Send a session event, bumping the pending-activity counter first.
/// The GUI only drains `events` on the terminal page; the counter lets
/// the activity rail show an unread badge for sessions with output /
/// exit / error waiting, without consuming anything from the channel.
/// The GUI resets the counter to 0 after each drain pass.
pub fn send_event(
    tx: &Sender<TermEvent>,
    pending: &AtomicUsize,
    ev: TermEvent,
) -> Result<(), std::sync::mpsc::SendError<TermEvent>> {
    pending.fetch_add(1, Ordering::Relaxed);
    tx.send(ev)
}

/// The GUI-side handle for a running terminal session.
/// Both local PTY (`local`) and SSH (`ssh`) return this same shape.
pub struct SessionHandle {
    /// GUI drains this on Tick.
    pub events: Receiver<TermEvent>,
    /// Events sent but not yet drained (see [`send_event`]). The GUI
    /// reads this for the rail unread badge and resets it after draining.
    pub pending_activity: Arc<AtomicUsize>,
    /// GUI sends keyboard input bytes here.
    pub input: Sender<Vec<u8>>,
    /// GUI sends control messages here (resize / close).
    pub control: Sender<SessionControl>,
    /// Synchronous teardown for local PTY sessions (kill child, close
    /// the pseudoconsole, join worker threads). `None` for SSH, whose
    /// worker ends when the channels drop. Taken and run exactly once
    /// by the `Drop` impl, after the senders above are dropped so the
    /// writer/control threads can finish.
    teardown: Option<Box<dyn FnOnce() + Send>>,
    /// Teardown stage outcomes for local PTY sessions (see
    /// [`TeardownReport`]); `None` for SSH / test dummies. Clone the
    /// `Arc` before dropping the handle to inspect it afterwards.
    /// Written by the constructors and read by the teardown tests;
    /// nothing in the running app reads it.
    #[allow(dead_code)]
    pub teardown_report: Option<Arc<TeardownReport>>,
}

impl SessionHandle {
    /// A handle with no synchronous teardown (SSH sessions, test
    /// dummies): dropping it just drops the channels.
    pub fn new(
        events: Receiver<TermEvent>,
        input: Sender<Vec<u8>>,
        control: Sender<SessionControl>,
        pending_activity: Arc<AtomicUsize>,
    ) -> Self {
        Self { events, pending_activity, input, control, teardown: None, teardown_report: None }
    }

    /// A handle whose drop runs `teardown` synchronously (local PTY
    /// sessions). The closure must complete the session teardown:
    /// child dead and reaped, pseudoconsole closed, worker threads
    /// finished. It runs after this handle's `input`/`control`
    /// senders are dropped, so threads blocked on those channels can
    /// end and be joined. `teardown_report` is the shared record
    /// the closure fills in as its stages complete.
    pub fn with_teardown(
        events: Receiver<TermEvent>,
        input: Sender<Vec<u8>>,
        control: Sender<SessionControl>,
        pending_activity: Arc<AtomicUsize>,
        teardown: Box<dyn FnOnce() + Send>,
        teardown_report: Arc<TeardownReport>,
    ) -> Self {
        Self {
            events,
            pending_activity,
            input,
            control,
            teardown: Some(teardown),
            teardown_report: Some(teardown_report),
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        if let Some(teardown) = self.teardown.take() {
            // Drop the senders first: the writer/control threads block
            // on recv() and only end once every sender is gone. Swap
            // in disconnected placeholders so the fields stay valid
            // until the struct's own field drop runs right after this.
            drop(std::mem::replace(&mut self.input, disconnected_sender()));
            drop(std::mem::replace(&mut self.control, disconnected_sender()));
            teardown();
        }
    }
}

/// A sender whose receiver is already gone (sends fail). Only used as
/// the placeholder swapped in during `Drop`; it is dropped with the
/// struct immediately afterwards.
fn disconnected_sender<T>() -> Sender<T> {
    let (tx, _rx) = mpsc::channel();
    tx
}
