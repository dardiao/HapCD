//! Shared session contract for terminal sessions (local PTY and SSH).
//!
//! Pattern follows the Telegram bridge: a worker thread owns the I/O and
//! pushes events through a std mpsc channel; the GUI drains `events` on
//! every 300ms Tick and feeds output bytes into `TermState`. Input and
//! control flow the other way through `input` / `control`.

use std::sync::mpsc::{Receiver, Sender};

/// Bytes/events flowing from a terminal session to the GUI (drained on Tick).
#[derive(Debug)]
pub enum TermEvent {
    /// Raw output bytes from the PTY / SSH channel — feed into TermState.
    Output(Vec<u8>),
    /// The child process / channel exited. Some(code) = exit code, None = unknown.
    Exited(Option<i32>),
    /// Fatal session error (spawn failed, connection failed, ...). Display as-is in Chinese UI.
    Error(String),
}

/// Control messages from the GUI to a session.
#[derive(Debug, Clone, Copy)]
pub enum SessionControl {
    /// Resize the PTY / SSH channel to cols x rows.
    Resize { cols: u32, rows: u32 },
    /// Terminate the session (close PTY / channel).
    Close,
}

/// The GUI-side handle for a running terminal session.
/// Both local PTY (`local`) and SSH (`ssh`) return this same shape.
pub struct SessionHandle {
    /// GUI drains this on Tick.
    pub events: Receiver<TermEvent>,
    /// GUI sends keyboard input bytes here.
    pub input: Sender<Vec<u8>>,
    /// GUI sends control messages here (resize / close).
    pub control: Sender<SessionControl>,
}
