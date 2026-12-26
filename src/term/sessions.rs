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
            TermEvent::Output(_) | TermEvent::Notice(_) | TermEvent::Connected => None,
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
    /// Last (cols, rows) actually sent to the worker as a Resize control
    /// (0.9.5 dedup): layout churn (sidebar/panel toggles) calls
    /// `term_apply_size` often, and re-sending an unchanged size only
    /// makes the shell redraw / the SSH channel churn. Seeded with the
    /// spawn size, since the worker already starts at that size.
    pub last_sent_size: Option<(u32, u32)>,
    /// Local shell command as spawned (None = platform default /
    /// SSH). Clear-screen picks its sequence from this: cmd.exe
    /// echoes ^L literally, PowerShell/unix shells clear on it.
    pub shell_cmd: Option<String>,
}

/// Bytes that clear the screen for this session's shell (1.0.8):
/// cmd.exe has no ^L binding (it echoes `^L`), so send `cls`;
/// PowerShell clears on the `clear` alias (and ^L, but the alias
/// also resets PSReadLine's prompt); unix shells and SSH keep ^L.
/// Platform-default local shell: cmd.exe on Windows, unix elsewhere.
pub fn clear_screen_bytes(kind: TermSessionKind, shell_cmd: Option<&str>) -> Vec<u8> {
    if kind == TermSessionKind::Ssh {
        return vec![0x0c];
    }
    let prog = shell_cmd
        .map(|c| {
            c.split_whitespace()
                .next()
                .unwrap_or("")
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if prog.starts_with("powershell") || prog.starts_with("pwsh") {
        b"clear\r".to_vec()
    } else if prog.starts_with("cmd") || (prog.is_empty() && cfg!(windows)) {
        b"cls\r".to_vec()
    } else {
        vec![0x0c]
    }
}

/// Whether a Resize control needs sending: only when the size differs
/// from the last one sent (or none was sent yet).
pub fn resize_needs_send(last_sent: Option<(u32, u32)>, cols: u32, rows: u32) -> bool {
    last_sent != Some((cols, rows))
}

impl TermSession {
    /// Feed one chunk of session output into the VT grid and forward
    /// any terminal replies it triggered (DSR / DA / mode reports)
    /// straight back to the session input — the same channel
    /// keystrokes take, for local PTY and SSH alike. The GUI calls
    /// this for every drained `TermEvent::Output`, so a query in the
    /// output stream is answered within the same drain pass. Sends
    /// to a session whose worker already ended fail silently.
    pub fn feed_output(&mut self, bytes: &[u8]) {
        self.term.feed(bytes);
        for reply in self.term.take_replies() {
            let _ = self.handle.input.send(reply);
        }
    }

    /// Drain every pending output event and feed it (forwarding any
    /// terminal replies), discarding `Exited` / `Error` events.
    /// Called on the close paths before teardown starts: output the
    /// GUI has not polled yet — e.g. conhost's startup DSR when the
    /// tab is closed within one Tick of spawning, or while another
    /// page is showing — still gets its reply out while the writer
    /// is alive, so the pseudoconsole close can complete on the
    /// fast path. Discarding lifecycle events is safe here: the
    /// session is being removed, and the GUI close path refreshes
    /// status and cleans up extras itself (a ×-closed session's
    /// `Exited` is never polled either way).
    pub fn drain_pending_output(&mut self) {
        while let Ok(ev) = self.handle.events.try_recv() {
            if let TermEvent::Output(bytes) = ev {
                self.feed_output(&bytes);
            }
        }
    }
}

impl Drop for TermSession {
    /// Last-chance reply drain for drop paths that never go through
    /// `close` / `close_all` (window close, app teardown): answer
    /// any pending output queries before the handle drops and
    /// synchronous teardown begins.
    fn drop(&mut self) {
        self.drain_pending_output();
    }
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
    #[cfg(test)]
    pub fn spawn_local(&mut self, cols: u32, rows: u32) -> std::io::Result<u64> {
        // Test-only EMFILE retry (see local::spawn_retry): parallel
        // tests under macOS's 256 soft fd limit can transiently
        // exhaust fds; production spawn_local_with does not retry.
        let handle = crate::term::local::spawn_retry(|| {
            LocalSession::spawn_with(cols, rows, None)
        })?;
        Ok(self.register_local(handle, cols, rows, None, None))
    }

    /// Spawn local with chosen shell command + tab name (0.12.0).
    pub fn spawn_local_with(
        &mut self,
        cols: u32,
        rows: u32,
        command: Option<&str>,
        name: Option<String>,
    ) -> std::io::Result<u64> {
        let handle = LocalSession::spawn_with(cols, rows, command)?;
        Ok(self.register_local(handle, cols, rows, name, command.map(str::to_string)))
    }

    /// Register an already-spawned local session as a new tab
    /// (naming, numbering, activation shared by the real spawn path
    /// and dummy-handle tests).
    fn register_local(
        &mut self,
        handle: SessionHandle,
        cols: u32,
        rows: u32,
        name: Option<String>,
        shell_cmd: Option<String>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let name = name.unwrap_or_else(|| format!("本地终端 {}", self.next_local));
        self.next_local += 1;
        self.sessions.push(TermSession {
            id,
            name,
            kind: TermSessionKind::Local,
            term: TermState::new(cols as u16, rows as u16),
            handle,
            status: SessionStatus::Running,
            last_sent_size: Some((cols, rows)),
            shell_cmd,
        });
        self.active_id = Some(id);
        id
    }

    /// Register an already-connected SSH session as a new tab.
    ///
    /// `name` comes from the caller, e.g. `root@host:22`; `term` and
    /// `handle` come from the `SshSession` returned by
    /// `SshSession::connect`. The new tab becomes the active session.
    pub fn add_ssh(&mut self, name: String, term: TermState, handle: SessionHandle) -> u64 {
        let spawn_size = (term.cols() as u32, term.rows() as u32);
        let id = self.next_id;
        self.next_id += 1;
        self.sessions.push(TermSession {
            id,
            name,
            kind: TermSessionKind::Ssh,
            term,
            handle,
            status: SessionStatus::Running,
            last_sent_size: Some(spawn_size),
            shell_cmd: None,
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
        let session = &mut self.sessions[pos];
        // Answer any not-yet-polled output queries (e.g. conhost's
        // startup DSR) before the close starts, so teardown's
        // pseudoconsole close can complete on the fast path.
        session.drain_pending_output();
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

    /// Close every session at once: send [`SessionControl::Close`]
    /// best-effort (SSH hang-up), then clear the list. Dropping each
    /// handle runs its synchronous teardown, so when this returns no
    /// local PTY session has a live child, pseudoconsole, or worker
    /// thread left. Kept for hard process exit paths, where `Drop`
    /// would otherwise never run and Windows conhost processes would
    /// be orphaned (the auto-update restart that used it was removed
    /// in 0.10.1; no current caller, hence the allow).
    #[allow(dead_code)]
    pub fn close_all(&mut self) {
        for session in &mut self.sessions {
            // Same pre-close reply drain as `close`.
            session.drain_pending_output();
            let _ = session.handle.control.send(SessionControl::Close);
        }
        self.sessions.clear();
        self.active_id = None;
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

    /// The active session's VT grid, if any (test shortcut; the GUI
    /// goes through `active()` since 0.10.6 wheel handling moved into
    /// the canvas).
    #[cfg(test)]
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
    use std::sync::Arc;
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
        SessionHandle::new(events, input, control, Arc::new(std::sync::atomic::AtomicUsize::new(0)))
    }

    /// Register a local tab backed by a dummy handle: naming /
    /// numbering / switch / close logic without spawning a real
    /// shell (no PTY fds — see local::pty_test_guard for why real
    /// spawns in parallel tests are fd-fragile on macOS).
    fn add_dummy_local(mgr: &mut TermSessions) -> u64 {
        mgr.register_local(dummy_handle(), 80, 24, None, None)
    }

    #[test]
    fn clear_screen_bytes_match_shell() {
        use TermSessionKind::{Local, Ssh};
        // cmd.exe echoes ^L literally (user Windows 1.0.7): cls.
        assert_eq!(clear_screen_bytes(Local, Some("cmd.exe")), b"cls\r".to_vec());
        assert_eq!(
            clear_screen_bytes(Local, Some(r"C:\Windows\System32\cmd.exe /k")),
            b"cls\r".to_vec()
        );
        assert_eq!(
            clear_screen_bytes(Local, Some("powershell.exe -NoLogo")),
            b"clear\r".to_vec()
        );
        assert_eq!(clear_screen_bytes(Local, Some("pwsh")), b"clear\r".to_vec());
        assert_eq!(clear_screen_bytes(Local, Some("/bin/zsh -i")), vec![0x0c]);
        assert_eq!(clear_screen_bytes(Ssh, None), vec![0x0c]);
        // Platform default: cls on Windows, ^L elsewhere.
        let want: Vec<u8> = if cfg!(windows) { b"cls\r".to_vec() } else { vec![0x0c] };
        assert_eq!(clear_screen_bytes(Local, None), want);
    }

    #[test]
    fn feed_output_forwards_terminal_replies_to_session_input() {
        // Dummy handle whose input receiver we keep: whatever
        // `feed_output` forwards lands there, exactly as the PTY
        // writer / SSH channel would receive it.
        let (_event_tx, events) = mpsc::channel::<TermEvent>();
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control, _control_rx) = mpsc::channel::<SessionControl>();
        let mut session = TermSession {
            id: 1,
            name: "test".to_string(),
            kind: TermSessionKind::Local,
            term: TermState::new(20, 5),
            handle: SessionHandle::new(events, input, control, Arc::new(std::sync::atomic::AtomicUsize::new(0))),
            status: SessionStatus::Running,
            last_sent_size: None,
            shell_cmd: None,
        };

        // conhost's startup DSR cursor query must be answered on the
        // input path, verbatim.
        session.feed_output(b"\x1b[6n");
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"\x1b[1;1R".to_vec()
        );

        // Plain output forwards nothing.
        session.feed_output(b"hello");
        assert!(input_rx.try_recv().is_err());

        // Multiple queries in one chunk forward in order; the cursor
        // has advanced past "hello", so the position report says 1;6.
        session.feed_output(b"\x1b[c\x1b[6n");
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"\x1b[?6c".to_vec()
        );
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"\x1b[1;6R".to_vec()
        );
    }

    #[test]
    fn close_drains_pending_output_and_replies_before_teardown() {
        // Output sitting un-polled in the events channel (tab closed
        // within one Tick of spawning) must still be answered when
        // the session closes, not dropped with the session.
        let (event_tx, events) = mpsc::channel::<TermEvent>();
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control, _control_rx) = mpsc::channel::<SessionControl>();
        let mut sessions = TermSessions::new();
        let id = sessions.add_ssh(
            "test".to_string(),
            TermState::new(20, 5),
            SessionHandle::new(events, input, control, Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        event_tx.send(TermEvent::Output(b"\x1b[6n".to_vec())).unwrap();

        assert!(sessions.close(id));
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"\x1b[1;1R".to_vec()
        );
    }

    #[test]
    fn dropping_session_drains_pending_output_and_replies() {
        // Window-close / app-teardown path: no close() call, the
        // session just drops. Pending queries are still answered
        // before the handle (and its teardown) drops.
        let (event_tx, events) = mpsc::channel::<TermEvent>();
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control, _control_rx) = mpsc::channel::<SessionControl>();
        let session = TermSession {
            id: 1,
            name: "test".to_string(),
            kind: TermSessionKind::Local,
            term: TermState::new(20, 5),
            handle: SessionHandle::new(events, input, control, Arc::new(std::sync::atomic::AtomicUsize::new(0))),
            status: SessionStatus::Running,
            last_sent_size: None,
            shell_cmd: None,
        };
        event_tx.send(TermEvent::Output(b"\x1b[6n".to_vec())).unwrap();
        drop(session);
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"\x1b[1;1R".to_vec()
        );
    }

    #[test]
    fn spawn_three_locals_are_named_1_2_3_and_last_is_active() {
        // Pure tab logic: dummy handles, no real shells (fd-safe
        // under parallel tests; real spawn is covered elsewhere).
        let mut mgr = TermSessions::new();
        let id1 = add_dummy_local(&mut mgr);
        let id2 = add_dummy_local(&mut mgr);
        let id3 = add_dummy_local(&mut mgr);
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
        // Pure tab logic: dummy handles, no real shells (fd-safe
        // under parallel tests; real spawn is covered elsewhere).
        let mut mgr = TermSessions::new();
        let id1 = add_dummy_local(&mut mgr);
        let id2 = add_dummy_local(&mut mgr);
        let id3 = add_dummy_local(&mut mgr);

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
        let id4 = add_dummy_local(&mut mgr);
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
        let _pty_guard = crate::term::local::pty_test_guard();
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

    #[test]
    fn dropping_manager_tears_down_synchronously_without_close() {
        if !shell_available() {
            return;
        }
        let _pty_guard = crate::term::local::pty_test_guard();
        let mut mgr = TermSessions::new();
        let id = mgr.spawn_local(80, 24).expect("spawn");
        // Take the events receiver out of the manager so it survives
        // the drop (same trick as the close() test above), and clone
        // the teardown report so the failure mode is diagnosable.
        let events = std::mem::replace(
            &mut mgr.get_mut(id).unwrap().handle.events,
            mpsc::channel::<TermEvent>().1,
        );
        let report = mgr
            .get(id)
            .unwrap()
            .handle
            .teardown_report
            .clone()
            .expect("local session carries a teardown report");
        // Drop the whole manager WITHOUT close(): the handle's Drop
        // must tear the session down synchronously — child killed and
        // reaped, pseudoconsole closed, reader thread joined — before
        // this drop returns. This is the app-quit / test-end path that
        // used to orphan conhost processes on Windows.
        drop(mgr);
        // Stage-level diagnosis first (recorded synchronously during
        // teardown, so no waiting): a close that never completed
        // (conhost did not exit, reader never EOFed) is a different
        // failure from a completed close whose reader still did not
        // finish, and the Windows iterations of this bug conflated
        // them. The conhost flags distinguish the 0.8.15 fallback
        // outcomes: tracked=false means spawn never identified the
        // conhost; terminated=true + exited=false would mean
        // termination failed to kill it.
        #[cfg(windows)]
        assert!(
            report.conhost_tracked(),
            "spawn did not identify the session conhost \
             (forced-termination fallback unavailable)"
        );
        assert!(
            report.close_completed(),
            "pseudoconsole close did not complete during drop teardown \
             (conhost did not exit; reader never saw EOF; \
             conhost_tracked={}, conhost_terminated={})",
            report.conhost_tracked(),
            report.conhost_terminated()
        );
        assert!(
            report.conhost_exited(),
            "console host (conhost) still alive after drop teardown \
             (orphan!; conhost_tracked={}, conhost_terminated={})",
            report.conhost_tracked(),
            report.conhost_terminated()
        );
        assert!(
            report.reader_joined(),
            "pseudoconsole close completed but the reader thread did \
             not finish within its join bound"
        );
        // Synchronous teardown means the reader has already reaped the
        // child, sent Exited, and exited: the channel holds Exited and
        // is then disconnected, with no waiting. An asynchronous
        // teardown would still be in flight here (Empty, not
        // Disconnected) — that is the regression this guards.
        let mut saw_exited = false;
        loop {
            match events.try_recv() {
                Ok(TermEvent::Exited(_)) => saw_exited = true,
                Ok(_) => continue,
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    panic!("teardown not synchronous: events channel still open after drop")
                }
            }
        }
        assert!(saw_exited, "expected Exited buffered before drop returned");
    }

    #[test]
    fn close_all_tears_down_every_session_synchronously() {
        if !shell_available() {
            return;
        }
        let _pty_guard = crate::term::local::pty_test_guard();
        let mut mgr = TermSessions::new();
        let id1 = mgr.spawn_local(80, 24).expect("spawn 1");
        let id2 = mgr.spawn_local(80, 24).expect("spawn 2");
        let events1 = std::mem::replace(
            &mut mgr.get_mut(id1).unwrap().handle.events,
            mpsc::channel::<TermEvent>().1,
        );
        let events2 = std::mem::replace(
            &mut mgr.get_mut(id2).unwrap().handle.events,
            mpsc::channel::<TermEvent>().1,
        );
        let report1 = mgr
            .get(id1)
            .unwrap()
            .handle
            .teardown_report
            .clone()
            .expect("local session carries a teardown report");
        let report2 = mgr
            .get(id2)
            .unwrap()
            .handle
            .teardown_report
            .clone()
            .expect("local session carries a teardown report");
        mgr.close_all();
        assert!(mgr.is_empty());
        assert_eq!(mgr.active_id, None);
        // Stage-level diagnosis first (recorded synchronously during
        // teardown, so no waiting): distinguish a pseudoconsole
        // close that never completed (conhost did not exit, reader
        // stuck in read()) from a completed close whose reader
        // still did not finish. The 0.8.12/0.8.13 Windows failures
        // reported only "channel still open", which conflated them.
        // Since 0.8.15 teardown force-terminates conhost when the
        // close stalls, so a failure here also reports whether the
        // conhost was tracked and whether the fallback fired.
        for (which, report) in [("session 1", &report1), ("session 2", &report2)] {
            #[cfg(windows)]
            assert!(
                report.conhost_tracked(),
                "{which}: spawn did not identify the session conhost \
                 (forced-termination fallback unavailable)"
            );
            assert!(
                report.close_completed(),
                "{which}: pseudoconsole close did not complete during \
                 close_all (conhost did not exit; reader never saw EOF; \
                 conhost_tracked={}, conhost_terminated={})",
                report.conhost_tracked(),
                report.conhost_terminated()
            );
            assert!(
                report.conhost_exited(),
                "{which}: console host (conhost) still alive after \
                 close_all (orphan!; conhost_tracked={}, \
                 conhost_terminated={})",
                report.conhost_tracked(),
                report.conhost_terminated()
            );
            assert!(
                report.reader_joined(),
                "{which}: pseudoconsole close completed but the reader \
                 thread did not finish within its join bound"
            );
        }
        // Both readers finished before close_all returned: Exited is
        // buffered and each channel is disconnected, no waiting.
        for events in [events1, events2] {
            let mut saw_exited = false;
            loop {
                match events.try_recv() {
                    Ok(TermEvent::Exited(_)) => saw_exited = true,
                    Ok(_) => continue,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => {
                        panic!("close_all not synchronous: channel still open after return")
                    }
                }
            }
            assert!(saw_exited, "expected Exited buffered before close_all returned");
        }
    }

    #[test]
    fn closing_sessions_returns_promptly() {
        if !shell_available() {
            return;
        }
        // Regression guard for the 0.8.11 Windows hang: teardown's
        // pseudoconsole close deadlocked against conhost when the
        // reader had stopped draining, and an unbounded join made
        // close() block forever. Teardown is now fully bounded,
        // closes first (reader draining, input pipe open), and —
        // since 0.8.15 — force-terminates conhost if the close
        // has not completed within 3s, so a session closes in
        // ~3s worst case even when ClosePseudoConsole stalls
        // (0.8.14 took 90s for 3 sessions because every close
        // burned its full 20s+20s bounds). The 60s bar (~20s per
        // session) sits well above that worst case and trips only
        // if teardown blocks pathologically; it is deliberately
        // not raised — the fallback makes closing genuinely
        // prompt, and synchronicity itself (close completed,
        // conhost gone, reader finished before return) is guarded
        // by the close_all / dropping_manager tests above.
        let _pty_guard = crate::term::local::pty_test_guard();
        let mut mgr = TermSessions::new();
        let id1 = mgr.spawn_local(80, 24).expect("spawn 1");
        let id2 = mgr.spawn_local(80, 24).expect("spawn 2");
        let id3 = mgr.spawn_local(80, 24).expect("spawn 3");
        let started = std::time::Instant::now();
        assert!(mgr.close(id1));
        assert!(mgr.close(id2));
        assert!(mgr.close(id3));
        let elapsed = started.elapsed();
        assert!(mgr.is_empty());
        assert!(
            elapsed < Duration::from_secs(60),
            "closing 3 sessions took {elapsed:?}; teardown must not block"
        );
    }

    #[test]
    fn resize_dedup_only_sends_on_change() {
        // 0.9.5: unchanged size is not re-sent to the worker.
        assert!(resize_needs_send(None, 80, 24));
        assert!(!resize_needs_send(Some((80, 24)), 80, 24));
        assert!(resize_needs_send(Some((80, 24)), 81, 24));
        assert!(resize_needs_send(Some((80, 24)), 80, 25));
    }
}
