//! Multi-session manager for terminal tabs (0.3.0).
//!
//! Phase 1 had a single fixed local session and a single fixed SSH session
//! in `TermUi` (see `gui.rs`). This manager owns an arbitrary list of
//! sessions — local PTY shells and SSH shells alike — behind one shared
//! contract: each [`TermSession`] pairs a [`TermState`] (VT grid) with a
//! [`SessionHandle`] (worker-thread I/O) and a [`SessionStatus`] derived
//! from the drained [`TermEvent`]s.
//!
//! The manager only wraps the existing `local` / `ssh` / `session` /
//! `state` modules; it does not change any of their public interfaces.
//! The GUI worker (a separate task) owns the tab bar and drives this
//! manager: it spawns / registers sessions here, drains each session's
//! `handle.events` on Tick, feeds `Output` bytes into `term`, and maps
//! `Exited` / `Error` to [`SessionStatus`] via
//! [`SessionStatus::from_event`].

use crate::term::local::LocalSession;
use crate::term::session::{SessionControl, SessionHandle, TermEvent};
use crate::term::state::TermState;

/// What kind of terminal a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermSessionKind {
    /// Local PTY shell (`LocalSession::spawn`).
    Local,
    /// SSH shell (registered after `SshSession::connect`).
    Ssh,
}

/// Lifecycle of a session, mirroring [`TermEvent`]:
/// `Running` while output flows, `Exited` when the child / channel ends,
/// `Error` on a fatal failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    /// Session is up; output events keep it here.
    Running,
    /// The child process / channel exited. `Some(code)` = exit code,
    /// `None` = unknown (e.g. killed by a signal, or SSH where the exit
    /// status is not visible — see `ssh.rs`).
    Exited(Option<i32>),
    /// Fatal session error; the message is shown as-is in the Chinese UI.
    Error(String),
}

impl SessionStatus {
    /// Map a drained event to a status change, if any.
    ///
    /// `Output` leaves the session `Running` (returns `None`); `Exited`
    /// and `Error` move it to the matching terminal state. The GUI worker
    /// calls this while draining `handle.events` on Tick.
    pub fn from_event(event: &TermEvent) -> Option<Self> {
        match event {
            TermEvent::Output(_) => None,
            TermEvent::Exited(code) => Some(SessionStatus::Exited(*code)),
            TermEvent::Error(msg) => Some(SessionStatus::Error(msg.clone())),
        }
    }
}

/// One terminal tab: VT grid + worker handle + lifecycle.
pub struct TermSession {
    /// Stable id, handed out by [`TermSessions::next_id`] (never reused).
    pub id: u64,
    /// Tab title, e.g. `本地终端 1` or `root@host:22`.
    pub name: String,
    /// Local PTY shell or SSH shell.
    pub kind: TermSessionKind,
    /// VT parser + grid; the GUI feeds `TermEvent::Output` bytes here.
    pub term: TermState,
    /// Worker-thread I/O: drain `events`, send input / control.
    pub handle: SessionHandle,
    /// Lifecycle, updated by the GUI worker from drained events.
    pub status: SessionStatus,
}

/// The ordered list of terminal sessions plus the selected one.
///
/// `next_local` numbers local tabs (`本地终端 1`, `本地终端 2`, …) and
/// only ever increases: closing tab 1 and opening a new one yields
/// `本地终端 4`, never a reused number.
pub struct TermSessions {
    pub sessions: Vec<TermSession>,
    pub active_id: Option<u64>,
    pub next_id: u64,
    pub next_local: u32,
}

impl TermSessions {
    /// Empty manager: no sessions, nothing selected.
    pub fn new() -> Self {
        Self { sessions: Vec::new(), active_id: None, next_id: 1, next_local: 1 }
    }

    /// Number of sessions.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Whether there are no sessions.
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Look a session up by id (read-only).
    pub fn get(&self, id: u64) -> Option<&TermSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    /// Look a session up by id (mutable).
    pub fn get_mut(&mut self, id: u64) -> Option<&mut TermSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    /// Spawn a local PTY shell and add it as a new tab.
    ///
    /// The tab is named `本地终端 N` with `N` from the never-reused
    /// `next_local` counter, and becomes the active session.
    /// Spawn failures (no PTY, no shell) are returned as `io::Error` —
    /// nothing is registered then.
    pub fn spawn_local(&mut self, cols: u32, rows: u32) -> std::io::Result<u64> {
        let handle = LocalSession::spawn(cols, rows)?;
        let id = self.next_id;
        self.next_id += 1;
        let name = format!("本地终端 {}", self.next_local);
        self.next_local += 1;
        self.sessions.push(TermSession {
            id,
            name,
            kind: TermSessionKind::Local,
            term: TermState::new(cols as u16, rows as u16),
            handle,
            status: SessionStatus::Running,
        });
        self.active_id = Some(id);
        Ok(id)
    }

    /// Register an already-connected SSH session as a new tab.
    ///
    /// `name` comes from the caller, e.g. `root@host:22`; `term` and
    /// `handle` come from the `SshSession` returned by
    /// `SshSession::connect`. The new tab becomes the active session.
    pub fn add_ssh(&mut self, name: String, term: TermState, handle: SessionHandle) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.sessions.push(TermSession {
            id,
            name,
            kind: TermSessionKind::Ssh,
            term,
            handle,
            status: SessionStatus::Running,
        });
        self.active_id = Some(id);
        id
    }

    /// Close a session: send [`SessionControl::Close`] to its worker
    /// (best effort — the send is ignored if the worker is already gone),
    /// then remove it from the list.
    ///
    /// If the closed session was the active one, the selection moves to
    /// the nearest remaining session: the one that slides into the closed
    /// session's position (the next tab), or the previous tab when the
    /// closed one was last; `None` when no session remains. Closing any
    /// other session leaves the selection untouched. Returns `false` when
    /// no session with this id exists.
    pub fn close(&mut self, id: u64) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == id) else {
            return false;
        };
        let session = &self.sessions[pos];
        // Best effort: the worker may already have exited and dropped its
        // control receiver; dropping the handle below finishes the job.
        let _ = session.handle.control.send(SessionControl::Close);
        self.sessions.remove(pos);
        if self.active_id == Some(id) {
            self.active_id = if self.sessions.is_empty() {
                None
            } else if pos < self.sessions.len() {
                // The next tab slid into the closed one's position.
                Some(self.sessions[pos].id)
            } else {
                // The closed tab was last: fall back to the new last tab.
                Some(self.sessions[self.sessions.len() - 1].id)
            };
        }
        true
    }

    /// Select a session by id. Returns `false` when no session with this
    /// id exists (the selection is left untouched then).
    pub fn switch(&mut self, id: u64) -> bool {
        if self.sessions.iter().any(|s| s.id == id) {
            self.active_id = Some(id);
            true
        } else {
            false
        }
    }

    /// The active session, if any.
    pub fn active(&mut self) -> Option<&mut TermSession> {
        let id = self.active_id?;
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    /// The active session's VT grid, if any — the shortcut the renderer
    /// and the event drain use.
    pub fn active_term(&mut self) -> Option<&mut TermState> {
        self.active().map(|s| &mut s.term)
    }
}

impl Default for TermSessions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The dev VM may lack /bin/bash; the real-spawn tests skip there,
    /// mirroring `local::tests`.
    fn shell_available() -> bool {
        #[cfg(target_os = "linux")]
        return std::path::Path::new("/bin/bash").exists();
        #[cfg(target_os = "macos")]
        return std::path::Path::new("/bin/zsh").exists();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return true;
    }

    /// A fabricated handle with live channels but no worker behind them:
    /// enough to exercise registration / close logic without an SSH server.
    fn dummy_handle() -> SessionHandle {
        let (_event_tx, events) = mpsc::channel::<TermEvent>();
        let (input, _input_rx) = mpsc::channel::<Vec<u8>>();
        let (control, _control_rx) = mpsc::channel::<SessionControl>();
        SessionHandle { events, input, control }
    }

    #[test]
    fn spawn_three_locals_are_named_1_2_3_and_last_is_active() {
        if !shell_available() {
            return;
        }
        let mut mgr = TermSessions::new();
        let id1 = mgr.spawn_local(80, 24).expect("spawn 1");
        let id2 = mgr.spawn_local(80, 24).expect("spawn 2");
        let id3 = mgr.spawn_local(80, 24).expect("spawn 3");
        assert_eq!(mgr.len(), 3);
        assert_ne!(id1, id2);
        assert_ne!(id2, id3);
        assert_eq!(mgr.get(id1).unwrap().name, "本地终端 1");
        assert_eq!(mgr.get(id2).unwrap().name, "本地终端 2");
        assert_eq!(mgr.get(id3).unwrap().name, "本地终端 3");
        assert!(mgr.get(id1).unwrap().kind == TermSessionKind::Local);
        assert!(mgr.get(id1).unwrap().status == SessionStatus::Running);
        // The newest tab becomes active.
        assert_eq!(mgr.active_id, Some(id3));
        assert_eq!(mgr.active().unwrap().id, id3);
        assert!(mgr.active_term().is_some());
        // Clean up: close everything so no shells linger.
        assert!(mgr.close(id1));
        assert!(mgr.close(id2));
        assert!(mgr.close(id3));
        assert!(mgr.is_empty());
    }

    #[test]
    fn switch_and_close_middle_leaves_others_untouched() {
        if !shell_available() {
            return;
        }
        let mut mgr = TermSessions::new();
        let id1 = mgr.spawn_local(80, 24).expect("spawn 1");
        let id2 = mgr.spawn_local(80, 24).expect("spawn 2");
        let id3 = mgr.spawn_local(80, 24).expect("spawn 3");

        assert!(mgr.switch(id2));
        assert_eq!(mgr.active().unwrap().id, id2);
        assert!(!mgr.switch(9999)); // unknown id: selection untouched
        assert_eq!(mgr.active().unwrap().id, id2);

        // Close the middle (active) tab: the next tab takes over.
        assert!(mgr.close(id2));
        assert_eq!(mgr.len(), 2);
        assert!(mgr.get(id2).is_none());
        assert_eq!(mgr.active_id, Some(id3));
        assert_eq!(mgr.active().unwrap().id, id3);
        // The survivors are unaffected: still listed, still Running.
        assert_eq!(mgr.get(id1).unwrap().name, "本地终端 1");
        assert_eq!(mgr.get(id3).unwrap().name, "本地终端 3");
        assert_eq!(mgr.get(id1).unwrap().status, SessionStatus::Running);
        assert_eq!(mgr.get(id3).unwrap().status, SessionStatus::Running);

        // Closing a non-active tab leaves the selection alone.
        assert!(mgr.close(id1));
        assert_eq!(mgr.active_id, Some(id3));
        assert_eq!(mgr.len(), 1);

        // Closing the last one leaves nothing selected.
        assert!(mgr.close(id3));
        assert!(mgr.is_empty());
        assert_eq!(mgr.active_id, None);
        assert!(mgr.active().is_none());
        assert!(mgr.active_term().is_none());

        // Unknown id: nothing happens.
        assert!(!mgr.close(9999));
        assert!(!mgr.close(id1));

        // Numbering is never reused: the next local tab is 4, not 1.
        let id4 = mgr.spawn_local(80, 24).expect("spawn 4");
        assert_eq!(mgr.get(id4).unwrap().name, "本地终端 4");
        assert_eq!(mgr.active_id, Some(id4));
        assert!(mgr.close(id4));
    }

    #[test]
    fn add_ssh_registers_with_caller_name_and_close_falls_back_to_previous() {
        let mut mgr = TermSessions::new();
        let id1 = mgr.add_ssh(
            "root@10.0.0.1:22".to_string(),
            TermState::new(80, 24),
            dummy_handle(),
        );
        let id2 = mgr.add_ssh(
            "admin@10.0.0.2:2222".to_string(),
            TermState::new(80, 24),
            dummy_handle(),
        );
        assert_eq!(mgr.get(id1).unwrap().name, "root@10.0.0.1:22");
        assert_eq!(mgr.get(id2).unwrap().name, "admin@10.0.0.2:2222");
        assert!(mgr.get(id2).unwrap().kind == TermSessionKind::Ssh);
        assert_eq!(mgr.active_id, Some(id2));

        // Closing the last (active) tab falls back to the previous one.
        assert!(mgr.close(id2));
        assert_eq!(mgr.active_id, Some(id1));
        assert_eq!(mgr.active().unwrap().id, id1);
        assert!(mgr.close(id1));
        assert_eq!(mgr.active_id, None);
    }

    #[test]
    fn session_status_maps_from_term_events() {
        assert_eq!(SessionStatus::from_event(&TermEvent::Output(vec![b'x'])), None);
        assert_eq!(
            SessionStatus::from_event(&TermEvent::Exited(Some(0))),
            Some(SessionStatus::Exited(Some(0)))
        );
        assert_eq!(
            SessionStatus::from_event(&TermEvent::Exited(None)),
            Some(SessionStatus::Exited(None))
        );
        assert_eq!(
            SessionStatus::from_event(&TermEvent::Error("boom".to_string())),
            Some(SessionStatus::Error("boom".to_string()))
        );
    }

    #[test]
    fn close_kills_shell_and_worker_reports_exited() {
        if !shell_available() {
            return;
        }
        let mut mgr = TermSessions::new();
        let id = mgr.spawn_local(80, 24).expect("spawn");
        // Take the events receiver out of the manager so it survives
        // close(): the worker still reports into it after being killed.
        let events = std::mem::replace(
            &mut mgr.get_mut(id).unwrap().handle.events,
            mpsc::channel::<TermEvent>().1,
        );
        assert!(mgr.close(id));
        assert!(mgr.is_empty());
        // Close kills the child; the reader thread then reports Exited.
        let mut exited = false;
        for _ in 0..10 {
            match events.recv_timeout(Duration::from_secs(1)) {
                Ok(TermEvent::Exited(_)) => {
                    exited = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(exited, "expected Exited after close()");
    }
}
