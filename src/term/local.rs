//! Local PTY session (portable-pty).
//!
//! [`LocalSession::spawn`] opens a PTY, spawns the platform shell in it and
//! returns a [`SessionHandle`]: the GUI drains `events` on Tick, sends
//! keyboard bytes to `input` and resize/close to `control`.
//!
//! Thread layout (mirrors the Telegram bridge):
//! * reader thread — blocks reading the PTY master, forwards chunks as
//!   `TermEvent::Output`; on EOF/error it waits for the child and
//!   reports `TermEvent::Exited` with the exit code. It deliberately
//!   does NOT close the pseudoconsole: on Windows `ClosePseudoConsole`
//!   blocks until conhost exits, and conhost blocks until its output
//!   pipe is drained — a reader that stops draining to close the
//!   pseudoconsole deadlocks against conhost (the 0.8.11 hang). The
//!   teardown closure owns the close and runs it while the reader is
//!   still draining.
//! * writer thread — receives `input` bytes and writes them into the PTY.
//! * control thread — receives `SessionControl`: `Resize` resizes the PTY,
//!   `Close` kills the child and breaks (the teardown closure that
//!   always follows a `Close` performs the pseudoconsole close).
//!
//! Teardown is deterministic, synchronous and fully bounded. The
//! `MasterPty` lives in a takeable slot
//! (`Arc<Mutex<Option<...>>>`); the teardown closure takes it out
//! exactly once and drops it, which on Windows runs
//! `ClosePseudoConsole`, the only thing that terminates conhost
//! (killing cmd.exe alone does not close the ConPTY output pipe —
//! conhost holds its write end). The teardown closure runs when the
//! [`SessionHandle`] is dropped (tab close, manager drop, app quit,
//! test end all funnel through it): it kills the child, then
//! triggers the session's closer thread to close the pseudoconsole
//! **first** — while the reader is still draining the output pipe
//! and the input pipe is still open — and waits a short bound for
//! the close to report done. If it does not (Windows: conhost
//! sometimes never completes its shutdown), teardown terminates
//! this session's conhost process directly (pinned at spawn, see
//! `conhost_win`), which EOFs the reader's pipe and lets the
//! blocked close return. Teardown then confirms conhost is gone,
//! joins the reader (which EOFs once conhost exits, reaps the
//! child and reports `Exited`), and only then ends the writer
//! (closing the input pipe) and the control thread. Every wait
//! is time-bounded, so teardown completes before the drop
//! returns and can never hang, yet conhost is terminated and the
//! child reaped before return, so no cleanup races process exit.
//!
//! The close-first ordering mirrors portable-pty's own drop
//! semantics: its `Inner { con, readable, writable }` drops `con`
//! (`ClosePseudoConsole`) before the pipe handles, i.e. the
//! pseudoconsole is closed while the pipes are live and the output
//! is being drained. HapCD takes the writer out of the master, so
//! it must preserve that order manually — the teardown closure
//! holds an input-sender clone until after the close so the writer
//! thread keeps the input pipe open during it. History: before
//! 0.8.11 teardown was asynchronous and process exit orphaned
//! spinning conhost processes; 0.8.11 made it synchronous but left
//! `ClosePseudoConsole` and the control-thread join unbounded,
//! which deadlocked on Windows; 0.8.12 bounded every wait but
//! joined the writer/control threads (closing the input pipe)
//! before the close, and 0.8.13 only widened the bounds — on
//! Windows the reader then never finished: with the input pipe
//! already closed, conhost does not complete its shutdown when
//! `ClosePseudoConsole` is called, the output pipe never EOFs,
//! and the reader stays blocked in `read()` until the bounds
//! fire. 0.8.14 restores the close ordering that worked (the
//! 0.8.9 explicit close: kill, then `ClosePseudoConsole`
//! immediately, reader draining, input open) and keeps the bounds
//! purely as backstops. 0.8.14 still failed on Windows
//! (`close_completed=false`: `ClosePseudoConsole` did not
//! complete within 20s even close-first), proving the close
//! itself cannot be relied on to make conhost exit there. 0.8.15
//! therefore keeps the close-first ordering as the fast path but
//! adds a decisive fallback: if the close has not completed
//! within 3s, teardown terminates this session's conhost process
//! directly (identified and pinned at spawn — see `conhost_win`),
//! which closes the output pipe's write end, EOFs the reader,
//! and lets the blocked `ClosePseudoConsole` return. Teardown
//! returns only after conhost is confirmed gone and the reader
//! joined, so no ordering of conhost's internal shutdown can
//! leave a spinning orphan behind.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::term::session::{SessionControl, SessionHandle, TeardownReport, TermEvent};

/// The takeable `MasterPty` slot shared by the session's threads and
/// its teardown closure. Holding the slot `Arc` does not keep the
/// pseudoconsole alive — only the `MasterPty` inside the `Option`
/// does — so any thread may hold the slot without blocking teardown,
/// and `Option::take` guarantees the pseudoconsole is closed exactly
/// once no matter which exit path fires first.
type MasterSlot = Arc<Mutex<Option<Box<dyn MasterPty>>>>;

/// Local shell session backed by a PTY.
pub struct LocalSession;

impl LocalSession {
    /// Spawn the platform shell in a new PTY of `cols` x `rows` cells.
    ///
    /// macOS: `/bin/zsh`, Linux: `/bin/bash`, Windows: `cmd.exe`.
    /// The shell runs interactively (`-i` on Unix) with
    /// `TERM=xterm-256color`, so prompts and colors work as in a real
    /// terminal. Spawn failures are returned as `io::Error` (Chinese
    /// message); later runtime failures arrive as `TermEvent::Error`.
    ///
    /// Dropping the returned handle tears the session down
    /// synchronously (see the module docs); there is no separate
    /// close call to remember.
    #[cfg(test)]
    pub fn spawn(cols: u32, rows: u32) -> std::io::Result<SessionHandle> {
        spawn_retry(|| Self::spawn_with(cols, rows, None))
    }

    /// Spawn a chosen shell/command (0.12.0 本地终端设置：默认终端 /
    /// 自定义终端）。`command` 是完整命令字符串（程序 + 参数，简单
    /// 空格分词、支持引号段由调用方保证）；None = 平台默认 shell。
    pub fn spawn_with(
        cols: u32,
        rows: u32,
        command: Option<&str>,
    ) -> std::io::Result<SessionHandle> {
        // Windows: serialize pseudoconsole creation and snapshot
        // this process's conhost children before/after, so
        // teardown can force-terminate this session's conhost if
        // ClosePseudoConsole never completes (see conhost_win).
        // The lock is held only across openpty + identification
        // below, then dropped explicitly.
        #[cfg(windows)]
        let conhost_spawn_guard = crate::term::conhost_win::lock_spawn();
        #[cfg(windows)]
        let conhosts_before = crate::term::conhost_win::snapshot_our_conhosts();
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1) as u16,
                cols: cols.max(1) as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| io_error(format!("无法创建伪终端：{e}")))?;

        // Windows: identify + pin this session's conhost now —
        // it exists as soon as openpty returns — so every error
        // path below can terminate it instead of dropping the
        // MasterPty into an unbounded ClosePseudoConsole with
        // no reader draining (the 0.8.11 deadlock shape). `None`
        // (identification not confident) leaves teardown with
        // the bounded close alone.
        #[cfg(windows)]
        let conhost = crate::term::conhost_win::identify_new_conhost(&conhosts_before);
        #[cfg(windows)]
        drop(conhost_spawn_guard);

        let parts: Vec<String> = match command {
            Some(c) if !c.trim().is_empty() => split_command(c),
            _ => Vec::new(),
        };
        let program: String = if parts.is_empty() {
            shell_program().to_string()
        } else {
            parts[0].clone()
        };
        let mut cmd = CommandBuilder::new(&program);
        if parts.len() > 1 {
            for a in &parts[1..] {
                cmd.arg(a);
            }
        } else {
            #[cfg(unix)]
            cmd.args(["-i", "-l"]);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // 1.0.39: start from sane termios so a fresh shell always gets
        // canonical+echo+ISIG and ZLE/readline can take over raw mode
        // itself; arrows then recall history instead of echoing ^[[A.
        #[cfg(unix)]
        if let Some(fd) = pair.master.as_raw_fd() {
            restore_sane_termios(fd);
        }
        // Explicit cwd: portable-pty otherwise defaults to $HOME, which is
        // a process-global env var that other code (tests) may mutate; the
        // process working directory always exists and is the sane default
        // for a terminal anyway.
        if let Ok(cwd) = std::env::current_dir() {
            cmd.cwd(cwd);
        }

        let mut child = match pair.slave.spawn_command(cmd) {
            Ok(child) => child,
            Err(e) => {
                // No reader exists yet to drain the output pipe,
                // so dropping the MasterPty into ClosePseudoConsole
                // could block forever on a stalled conhost.
                // Terminate conhost first; the pair drop at return
                // then completes its close immediately.
                #[cfg(windows)]
                if let Some(conhost) = &conhost {
                    conhost.terminate();
                    let _ = conhost.wait_exited(Duration::from_secs(5));
                }
                return Err(io_error(format!(
                    "无法启动 shell（{}）：{e}",
                    program
                )));
            }
        };
        // The slave end is no longer needed in this process. Dropping it
        // also releases the slave's share of the pseudoconsole, leaving
        // the master slot below as its sole owner.
        drop(pair.slave);

        let mut killer = child.clone_killer();
        let shell_pid = child.process_id();

        // Clone the reader and take the writer synchronously, before
        // the MasterPty goes into the takeable slot: teardown may take
        // the MasterPty at any moment once the handle exists, and the
        // worker threads must already hold their I/O handles by then
        // (cloning them inside the threads races teardown taking the
        // MasterPty first, which would strand the reader with no
        // reader and no Exited to report).
        let reader_io = match pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(e) => {
                let _ = killer.kill();
                // Terminate conhost first so the MasterPty drop at
                // return cannot block in ClosePseudoConsole.
                #[cfg(windows)]
                if let Some(conhost) = &conhost {
                    conhost.terminate();
                    let _ = conhost.wait_exited(Duration::from_secs(5));
                }
                let _ = child.wait();
                return Err(io_error(format!("无法读取终端输出：{e}")));
            }
        };
        let writer_io = match pair.master.take_writer() {
            Ok(writer) => writer,
            Err(e) => {
                let _ = killer.kill();
                #[cfg(windows)]
                if let Some(conhost) = &conhost {
                    conhost.terminate();
                    let _ = conhost.wait_exited(Duration::from_secs(5));
                }
                let _ = child.wait();
                return Err(io_error(format!("无法写入终端输入：{e}")));
            }
        };

        // 1.0.40: dup the master fd for input gating + termios watchdog
        // (query tcgetpgrp/tcgetattr without holding the slot lock).
        #[cfg(unix)]
        let gate_fd: Option<std::os::unix::io::RawFd> = pair
            .master
            .as_raw_fd()
            .map(|fd| unsafe { libc::dup(fd) })
            .filter(|&fd| fd >= 0);
        let master: MasterSlot = Arc::new(Mutex::new(Some(pair.master)));

        let (event_tx, events) = mpsc::channel::<TermEvent>();
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control_tx, control_rx) = mpsc::channel::<SessionControl>();
        // 未读活动计数：发送事件时先加一，GUI drain 后清零（活动轨徽标用）。
        let pending_activity = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // ---- reader thread: PTY -> Output events, then Exited ----
        // Owns the child: it reaps it (wait) before reporting Exited,
        // so whoever joins this thread knows the child is gone.
        let reader = {
            let event_tx = event_tx.clone();
            let pending_activity = pending_activity.clone();
            let mut killer = killer.clone_killer();
            let mut reader = reader_io;
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut read_error: Option<std::io::Error> = None;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break, // EOF: child closed the PTY
                        Ok(n) => {
                            if crate::term::session::send_event(&event_tx, &pending_activity, TermEvent::Output(buf[..n].to_vec())).is_err() {
                                break; // GUI dropped the handle
                            }
                        }
                        Err(e) => {
                            read_error = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = read_error {
                    let _ = crate::term::session::send_event(&event_tx, &pending_activity, TermEvent::Error(format!(
                        "读取终端输出失败：{e}"
                    )));
                    let _ = killer.kill();
                }
                // Do NOT close the pseudoconsole here. On Windows
                // ClosePseudoConsole blocks until conhost exits, and
                // conhost blocks until its output pipe is drained;
                // this thread is the drainer, so closing from here
                // deadlocks (the 0.8.11 hang). The teardown closure
                // owns the close and triggers it first — while this
                // thread is still in the read loop above draining
                // and the input pipe is still open — so conhost can
                // flush its final output to this reader and exit.
                // EOF (Ok(0), which is also how a broken pipe
                // surfaces) means conhost closed its output write
                // end: shell exit takes conhost with it, and on the
                // teardown path the completed close does. A genuine
                // read error means the pipe itself is broken, so
                // conhost cannot be blocked writing to it either.
                // Either way the child is exiting now (EOF / error /
                // killed); wait for its exit code and report it.
                // This wait cannot stall the close: it is only
                // reached after the read loop ended, i.e. after the
                // pipe EOFed (conhost gone) or broke, and the child
                // was killed (TerminateProcess cannot be ignored),
                // so WaitForSingleObject returns promptly. What
                // gates this thread's finish is the read loop
                // EOFing, which teardown guarantees one way or the
                // other: ClosePseudoConsole runs while this thread
                // drains and normally conhost flushes and exits;
                // if the close does not complete promptly, teardown
                // terminates conhost directly, closing the pipe's
                // write end so this read completes as EOF.
                // Reaping here (rather than in teardown) keeps
                // Exited(code) semantics: the code comes from the
                // same wait that proves the child is gone, and
                // whoever joins this thread knows both conhost and
                // child are finished.
                match child.wait() {
                    Ok(status) => {
                        let code = if status.signal().is_some() {
                            None // killed by a signal: no exit code
                        } else {
                            Some(status.exit_code() as i32)
                        };
                        let _ = crate::term::session::send_event(&event_tx, &pending_activity, TermEvent::Exited(code));
                    }
                    Err(e) => {
                        let _ = crate::term::session::send_event(&event_tx, &pending_activity, TermEvent::Error(format!("等待 shell 退出失败：{e}")));
                    }
                }
            })
        };

        // ---- writer thread: input bytes -> PTY ----
        // Holds the PTY input handle. Teardown keeps this thread
        // (and therefore the input pipe) alive across the
        // pseudoconsole close via an input sender clone, and only
        // lets it end afterwards: conhost's shutdown via
        // ClosePseudoConsole does not complete if the input pipe
        // was closed first (the 0.8.12/0.8.13 Windows failure).
        let writer = {
            let mut writer = writer_io;
            #[cfg(unix)]
            let gate_fd = gate_fd;
            #[cfg(unix)]
            let gate_shell = shell_pid;
            std::thread::spawn(move || {
                while let Ok(bytes) = input_rx.recv() {
                    // 1.0.40 prevention: while a non-shell foreground
                    // program owns the tty in canonical+echo mode (hung
                    // `cf logs`, `sleep`, pipeline), arrow/Home/End escape
                    // sequences would be echoed literally as ^[[A by the
                    // line discipline and later pollute the command line.
                    // Never let them reach the PTY in that state. Plain
                    // typing, Ctrl-C (ISIG) etc. pass untouched; raw-mode
                    // apps (vim/less/readline/ZLE, ICANON off) get arrows
                    // normally. This prevents the garbage instead of
                    // recovering after it appears.
                    #[cfg(unix)]
                    let bytes = gate_canonical_input(bytes, gate_fd, gate_shell);
                    if bytes.is_empty() {
                        continue;
                    }
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
                #[cfg(unix)]
                if let Some(fd) = gate_fd {
                    unsafe { libc::close(fd) };
                }
                // input channel closed (teardown dropped its
                // keepalive sender after the pseudoconsole close):
                // dropping the writer closes the input pipe.
            })
        };

        // ---- control thread: resize / close ----
        // On Close it only kills the child and breaks. It must not
        // close the pseudoconsole itself: ClosePseudoConsole can
        // block until conhost exits, and teardown joins this thread
        // (bounded) — a blocked close here was half of the 0.8.11
        // hang. Every Close sender (TermSessions::close / close_all)
        // drops the handle immediately afterwards, so the teardown
        // closure always follows and performs the bounded close.
        // It never runs the joining teardown itself (a thread cannot
        // join itself).
        let control_thread = {
            let master = Arc::clone(&master);
            let mut killer = killer.clone_killer();
            #[cfg(unix)]
            let shell_pid = shell_pid;
            std::thread::spawn(move || {
                while let Ok(control) = control_rx.recv() {
                    match control {
                        SessionControl::Resize { cols, rows } => {
                            // try_lock: resize is best-effort. Teardown
                            // triggers the pseudoconsole close before
                            // joining this thread (close-first
                            // ordering), so a resize can race the
                            // closer taking the MasterPty out of the
                            // slot. The slot lock serializes the two:
                            // either this resize holds it briefly
                            // (the closer's take waits for the fast
                            // ResizePseudoConsole), or the take
                            // already happened and the slot is None.
                            // try_lock additionally skips a contended
                            // resize instead of queueing behind the
                            // close, so a resize can never delay it.
                            let guard = match master.try_lock() {
                                Ok(guard) => guard,
                                Err(std::sync::TryLockError::Poisoned(e)) => {
                                    e.into_inner()
                                }
                                Err(std::sync::TryLockError::WouldBlock) => continue,
                            };
                            if let Some(master_pty) = guard.as_ref() {
                                let _ = master_pty.resize(PtySize {
                                    rows: rows.max(1) as u16,
                                    cols: cols.max(1) as u16,
                                    pixel_width: 0,
                                    pixel_height: 0,
                                });
                            }
                        }
                        SessionControl::ResetTerminal => {
                            // 1.0.39 方向键回显 ^[[A 恢复：前台程序卡住
                            // （如 cf logs 挂起）时 tty 停在 canonical+echo，
                            // 方向键被行规程回显。打断非 shell 前台进程组，
                            // 再恢复 sane termios，shell 提示符回来后 ZLE
                            // 重新接管，方向键恢复历史/光标。
                            #[cfg(unix)]
                            {
                                let guard = master.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(master_pty) = guard.as_ref() {
                                    if let Some(fd) = master_pty.as_raw_fd() {
                                        let fg = unsafe { libc::tcgetpgrp(fd) };
                                        let shell = shell_pid.map(|p| p as libc::pid_t);
                                        if fg > 0 && Some(fg) != shell {
                                            unsafe { libc::kill(-fg, libc::SIGINT); }
                                        }
                                        restore_sane_termios(fd);
                                    }
                                }
                            }
                        }
                        SessionControl::Close => {
                            let _ = killer.kill();
                            break;
                        }
                    }
                }
            })
        };

        // ---- 1.0.40 termios watchdog (Unix) ----
        // Poll foreground pgrp + termios; when foreground returns to
        // the shell but termios is left broken-canonical (ICANON on yet
        // ECHO/ISIG off — an app that died mid-mode-change), restore
        // sane automatically so the prompt types/echoes normally and
        // ZLE/readline can take over. Never touches raw mode (ICANON
        // off = ZLE/vim/readline active) and never signals any
        // foreground program, so legit long commands are untouched.
        #[cfg(unix)]
        let watchdog_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(unix)]
        let watchdog = {
            let stop = Arc::clone(&watchdog_stop);
            let shell = shell_pid;
            // second dup: writer owns gate_fd
            let fd = gate_fd.and_then(|f| {
                let d = unsafe { libc::dup(f) };
                if d >= 0 { Some(d) } else { None }
            });
            std::thread::spawn(move || {
                if let Some(fd) = fd {
                    let mut was_app = false;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(200));
                        let fg = unsafe { libc::tcgetpgrp(fd) };
                        if fg <= 0 { continue; }
                        let is_shell = shell.map(|p| p as libc::pid_t) == Some(fg);
                        if !is_shell {
                            was_app = true;
                            continue;
                        }
                        if was_app {
                            was_app = false;
                            let mut t: libc::termios = unsafe { std::mem::zeroed() };
                            if unsafe { libc::tcgetattr(fd, &mut t) } == 0
                                && should_restore_on_shell_return(t.c_lflag)
                            {
                                restore_sane_termios(fd);
                            }
                        }
                    }
                    unsafe { libc::close(fd) };
                }
            })
        };

        // ---- closer thread: performs the pseudoconsole close ----
        // Created now, while thread creation demonstrably works (the
        // three workers above just spawned), so teardown never has
        // to spawn a thread — and never needs an unbounded fallback
        // close — at close time. It waits for the teardown trigger,
        // then takes+drops the MasterPty (ClosePseudoConsole on
        // Windows) while the reader keeps draining and the input
        // pipe is still open (teardown holds an input sender clone
        // until after the close — see the teardown closure), marks
        // the close completed in the teardown report, and reports
        // done. A disconnected trigger channel (teardown closure
        // dropped without running — not reachable through
        // SessionHandle::drop, which always runs it) also triggers
        // the close, fail-safe.
        let report = Arc::new(TeardownReport::default());
        #[cfg(windows)]
        if conhost.is_some() {
            report.mark_conhost_tracked();
        }
        let (close_trigger_tx, close_trigger_rx) = mpsc::channel::<()>();
        let (close_done_tx, close_done_rx) = mpsc::channel::<()>();
        let closer = {
            let closer_master = Arc::clone(&master);
            let closer_report = Arc::clone(&report);
            match std::thread::Builder::new().spawn(move || {
                let _ = close_trigger_rx.recv();
                close_pseudoconsole(&closer_master);
                closer_report.mark_close_completed();
                let _ = close_done_tx.send(());
            }) {
                Ok(closer) => closer,
                Err(e) => {
                    // Spawn-time failure: no session is returned, so
                    // clean up directly. Terminate conhost first
                    // (Windows) so the pseudoconsole close below
                    // cannot block; the reader then EOFs, reaps
                    // the killed child and exits, and the
                    // writer/control threads end when the channel
                    // senders drop with this return.
                    let _ = killer.kill();
                    #[cfg(windows)]
                    if let Some(conhost) = &conhost {
                        conhost.terminate();
                        let _ = conhost.wait_exited(Duration::from_secs(5));
                    }
                    close_pseudoconsole(&master);
                    return Err(io_error(format!("无法创建终端收尾线程：{e}")));
                }
            }
        };

        // ---- synchronous teardown, run once by SessionHandle::drop ----
        // The handle's Drop drops its input/control senders first;
        // the closure additionally holds an input sender clone
        // (`input_keepalive`) so the writer thread stays in its
        // recv loop — keeping the PTY input pipe open — until after
        // the pseudoconsole close has completed (see ordering
        // below). The control thread needs no keepalive: it exits
        // when its sender drops or on Close, and nothing in the
        // close depends on it (the slot lock + try_lock serialize
        // resize vs the closer's take).
        //
        // Ordering (0.8.15 — close first, force conhost exit if
        // the close stalls, every wait bounded):
        //   1. kill the child;
        //   2. trigger the closer thread and wait 3s for
        //      ClosePseudoConsole to complete, while the reader
        //      thread keeps draining the output pipe and the input
        //      pipe is still open (fast path — normally completes
        //      in milliseconds);
        //   3. Windows fallback: if the close has not completed,
        //      terminate this session's conhost (pinned at spawn)
        //      and wait for it to exit; conhost death closes the
        //      output pipe's write end, EOFing the reader, and
        //      lets the blocked ClosePseudoConsole return. Then
        //      wait for the close to report done (17s more; on
        //      non-Windows this is just the remainder of the
        //      original 20s close bound);
        //   4. confirm conhost is gone (wait on its pinned handle;
        //      terminate if it somehow survived a completed
        //      close) and record it in the teardown report;
        //   5. join the reader (bounded 20s): the completed close
        //      EOFs its pipe (Windows) / the killed shell closed
        //      the slave (Unix), it reaps the child and reports
        //      Exited;
        //   6. drop the input keepalive and join the writer
        //      (bounded 5s): its PTY input handle drops, closing
        //      the input pipe now that the close is done;
        //   7. join the control thread (bounded 5s) and the closer
        //      thread (bounded 5s).
        //
        // Why the fallback: ClosePseudoConsole blocks until
        // conhost exits, and conhost exits by flushing its
        // remaining output to the draining reader and shutting
        // down. That shutdown only completes with the
        // pseudoconsole's pipes still live — portable-pty's own
        // `Inner` drop order (con → readable → writable) closes
        // the pseudoconsole before the pipe handles for the same
        // reason — so the close still runs first, reader
        // draining, input open (0.8.14). But 0.8.14 proved that
        // even in that ordering ClosePseudoConsole does not
        // complete on the user's Windows 10 (close_completed=
        // false after 20s, conhost alive, reader stuck in
        // read()). Whatever conhost is blocked on internally,
        // terminating its process is decisive: the kernel closes
        // its pipe ends, the reader's pending ReadFile completes
        // as a broken pipe (EOF), the reader reaps the killed
        // child and finishes, and ClosePseudoConsole returns
        // because conhost is gone. The fallback therefore turns
        // "conhost may never exit" into "conhost is gone within
        // ~3s + process-exit latency", and step 4 makes "no
        // orphan" a checked fact rather than an assumption. If
        // spawn could not confidently identify the conhost (no
        // pinned handle), step 3 degrades to the pre-0.8.15
        // bounded close and the report shows it.
        //
        // Synchronicity is real, not "probably done": teardown
        // returns only after conhost is confirmed gone and the
        // reader joined (child reaped, Exited sent, its event
        // sender dropped). The bounds are backstops so a
        // pathological block cannot hang the caller (the 0.8.11
        // failure); if one fires, the teardown report records
        // which stage did not complete and whether the fallback
        // fired. In the normal path every step completes in
        // milliseconds-to-seconds and conhost is terminated +
        // the child reaped before the drop returns.
        let teardown = {
            let mut reader = Some(reader);
            let mut writer = Some(writer);
            let mut control_thread = Some(control_thread);
            let mut closer = Some(closer);
            let input_keepalive = input_tx.clone();
            #[cfg(unix)]
            let watchdog_stop = Arc::clone(&watchdog_stop);
            #[cfg(unix)]
            let mut watchdog = Some(watchdog);
            let teardown_report = Arc::clone(&report);
            #[cfg(windows)]
            let conhost = conhost;
            Box::new(move || {
                #[cfg(unix)]
                {
                    watchdog_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    if let Some(w) = watchdog.take() {
                        join_bounded(w, Duration::from_secs(2));
                    }
                }
                let _ = killer.kill();
                let _ = close_trigger_tx.send(());
                // Fast path: the pseudoconsole close normally
                // completes in milliseconds with the reader
                // draining and the input pipe open.
                let mut close_done =
                    close_done_rx.recv_timeout(Duration::from_secs(3)).is_ok();
                if !close_done {
                    // The close stalled. On Windows, force conhost
                    // exit: terminating it closes the output
                    // pipe's write end (EOF for the reader) and
                    // unblocks ClosePseudoConsole. Terminating
                    // while the closer thread is inside
                    // ClosePseudoConsole is safe — the HPCON stays
                    // valid in this process, and the call returns
                    // once conhost is gone, exactly as if conhost
                    // had exited on its own.
                    #[cfg(windows)]
                    if let Some(conhost) = &conhost {
                        teardown_report.mark_conhost_terminated();
                        conhost.terminate();
                        let _ = conhost.wait_exited(Duration::from_secs(5));
                    }
                    close_done =
                        close_done_rx.recv_timeout(Duration::from_secs(17)).is_ok();
                }
                // Confirm conhost is gone before joining the
                // reader, so "no orphan" is checked, not assumed.
                // After a completed close this returns instantly
                // (ClosePseudoConsole waits for conhost exit); the
                // terminate branch covers a conhost that somehow
                // survived. Without a pinned handle, a completed
                // close is the proof conhost exited.
                #[cfg(windows)]
                {
                    let exited = match &conhost {
                        Some(conhost) => {
                            conhost.wait_exited(Duration::from_secs(2)) || {
                                teardown_report.mark_conhost_terminated();
                                conhost.terminate();
                                conhost.wait_exited(Duration::from_secs(5))
                            }
                        }
                        None => close_done,
                    };
                    if exited {
                        teardown_report.mark_conhost_exited();
                    }
                }
                #[cfg(not(windows))]
                if close_done {
                    teardown_report.mark_conhost_exited();
                }
                if let Some(reader) = reader.take() {
                    if join_bounded(reader, Duration::from_secs(20)) {
                        teardown_report.mark_reader_joined();
                    }
                }
                drop(input_keepalive);
                if let Some(writer) = writer.take() {
                    join_bounded(writer, Duration::from_secs(5));
                }
                if let Some(control_thread) = control_thread.take() {
                    join_bounded(control_thread, Duration::from_secs(5));
                }
                if let Some(closer) = closer.take() {
                    join_bounded(closer, Duration::from_secs(5));
                }
            }) as Box<dyn FnOnce() + Send>
        };

        Ok(SessionHandle::with_teardown(events, input_tx, control_tx, pending_activity, teardown, report))
    }
}

/// Close the pseudoconsole: take the `MasterPty` out of the slot
/// (exactly once — later calls are no-ops) and drop it. On Windows
/// the drop runs `ClosePseudoConsole`, terminating conhost and EOFing
/// the reader's pipe; on Unix it closes the master fd. The slot lock
/// is released before the drop, since `ClosePseudoConsole` may block
/// while conhost exits and no thread may hold the lock across it.
///
/// Sole caller in the session lifecycle: the session's closer
/// thread (created at spawn). Teardown triggers it first — before
/// joining any worker — so this runs while the reader thread
/// keeps draining the output pipe and the input pipe is still
/// open (the teardown closure holds an input sender clone until
/// after the close), and teardown waits for it with a bounded
/// timeout. The close itself may block until conhost exits, so it
/// must never run on the reader (the drainer) or unboundedly on
/// the teardown thread. (The one other call site is spawn-failure
/// cleanup in `spawn`, where no session is returned and the
/// just-spawned reader is draining concurrently.)
fn close_pseudoconsole(master: &MasterSlot) {
    let taken = lock_slot(master).take();
    drop(taken);
}

/// Lock the master slot, tolerating poisoning. The slot only holds
/// an `Option`, so proceeding after a poisoned lock (some thread
/// panicked while holding it) is safe — and teardown must never
/// skip closing the pseudoconsole because of an unrelated panic,
/// since that is exactly how conhost gets orphaned.
fn lock_slot(master: &MasterSlot) -> std::sync::MutexGuard<'_, Option<Box<dyn MasterPty>>> {
    master.lock().unwrap_or_else(|e| e.into_inner())
}

/// Join a worker thread, giving up after `timeout`. Returns
/// `true` when the thread finished within the bound, `false` when
/// the join was abandoned (timeout, or the helper thread could not
/// be spawned).
///
/// In every normal path the thread finishes quickly: the
/// pseudoconsole close runs first (reader draining, input open)
/// and teardown force-terminates conhost if the close stalls, so
/// the reader EOFs and reaps; the writer/control channels are
/// closed by the time they are joined. The timeouts are generous
/// because a Windows ConPTY close can take seconds — conhost
/// process teardown under load — and the reader only finishes
/// once conhost has exited; a tight bound would abandon a
/// merely-slow reader and let teardown return before the session
/// is actually torn down. The bound remains a backstop for
/// pathological cases — e.g. on Unix a detached process that
/// still holds the PTY slave open (`setsid sleep …` with stdio
/// left on the PTY) keeps the reader's `read()` from EOFing even
/// after the shell died. Abandoning the join then leaks that one
/// thread until its blocking call returns (it then reaps the
/// shell and exits on its own); the pseudoconsole close has
/// already been issued and the child killed, so nothing spins,
/// and teardown — tab close or app quit — never hangs. The
/// boolean lets teardown record in the teardown report whether
/// the reader actually finished, so a backstop firing is
/// diagnosable instead of silent.
fn join_bounded(handle: JoinHandle<()>, timeout: Duration) -> bool {
    let (done_tx, done_rx) = mpsc::channel::<()>();
    // Builder::spawn rather than thread::spawn: if the OS refuses a
    // new thread, abandon the join instead of panicking through
    // teardown and skipping the remaining joins. Dropping the
    // handle detaches the worker, which self-cleans once the PTY
    // closes — the same outcome as the timeout path below.
    if std::thread::Builder::new()
        .spawn(move || {
            let _ = handle.join();
            let _ = done_tx.send(());
        })
        .is_err()
    {
        return false;
    }
    done_rx.recv_timeout(timeout).is_ok()
}


/// 1.0.40: gate decision (pure). Gate only when a non-shell
/// foreground program owns a canonical-mode tty.
#[cfg(unix)]
fn should_gate_canonical(fg: libc::pid_t, shell: Option<u32>, lflag: libc::tcflag_t) -> bool {
    fg > 0
        && shell.map(|p| p as libc::pid_t) != Some(fg)
        && lflag & libc::ICANON != 0
}

/// 1.0.40: auto-restore decision on foreground returning to shell
/// (pure). Only broken-canonical (echo/isig stripped); raw mode
/// (ZLE/readline) and healthy canonical are left alone.
#[cfg(unix)]
fn should_restore_on_shell_return(lflag: libc::tcflag_t) -> bool {
    lflag & libc::ICANON != 0 && (lflag & libc::ECHO == 0 || lflag & libc::ISIG == 0)
}

/// 1.0.40: strip escape sequences (CSI/SS3/Alt-char) from input
/// destined for a canonical tty, keeping plain bytes and control
/// chars like Ctrl-C/Tab/Backspace/Enter (pure, testable).
#[cfg(unix)]
fn strip_escape_sequences(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                Some(b'[') => {
                    // CSI: params/intermediates until final 0x40..=0x7e
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    i = (j + 1).min(bytes.len());
                }
                Some(b'O') => {
                    i = (i + 3).min(bytes.len()); // SS3 + final
                }
                Some(_) => {
                    i += 2; // Alt+char
                }
                None => {
                    i += 1; // lone ESC
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[cfg(unix)]
fn gate_canonical_input(
    bytes: Vec<u8>,
    fd: Option<std::os::unix::io::RawFd>,
    shell: Option<u32>,
) -> Vec<u8> {
    let Some(fd) = fd else { return bytes };
    if !bytes.contains(&0x1b) {
        return bytes; // fast path: nothing to gate
    }
    let fg = unsafe { libc::tcgetpgrp(fd) };
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return bytes;
    }
    if should_gate_canonical(fg, shell, t.c_lflag) {
        strip_escape_sequences(&bytes)
    } else {
        bytes
    }
}

/// 1.0.39: `stty sane` equivalent flag transform (pure, testable).
#[cfg(unix)]
fn sane_termios(mut t: libc::termios) -> libc::termios {
    t.c_iflag |= libc::BRKINT | libc::ICRNL | libc::IXON;
    t.c_iflag &= !(libc::IGNBRK | libc::INLCR | libc::IGNCR | libc::IXOFF | libc::IXANY);
    t.c_oflag |= libc::OPOST | libc::ONLCR;
    t.c_oflag &= !(libc::OCRNL | libc::ONOCR | libc::ONLRET);
    t.c_lflag |= libc::ISIG | libc::ICANON | libc::IEXTEN | libc::ECHO
        | libc::ECHOE | libc::ECHOK | libc::ECHOCTL | libc::ECHOKE;
    t.c_lflag &= !(libc::ECHONL | libc::NOFLSH | libc::TOSTOP);
    t.c_cflag |= libc::CREAD | libc::CS8;
    t.c_cc[libc::VERASE as usize] = 0x7f;
    t.c_cc[libc::VINTR as usize] = 3;
    t.c_cc[libc::VQUIT as usize] = 0x1c;
    t.c_cc[libc::VSUSP as usize] = 26;
    t.c_cc[libc::VEOF as usize] = 4;
    t.c_cc[libc::VMIN as usize] = 1;
    t.c_cc[libc::VTIME as usize] = 0;
    t
}

#[cfg(unix)]
fn restore_sane_termios(fd: std::os::unix::io::RawFd) {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            let t = sane_termios(t);
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
    }
}

#[cfg(target_os = "macos")]
fn shell_program() -> &'static str {
    "/bin/zsh"
}

#[cfg(target_os = "linux")]
fn shell_program() -> &'static str {
    "/bin/bash"
}

#[cfg(target_os = "windows")]
fn shell_program() -> &'static str {
    "cmd.exe"
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn shell_program() -> &'static str {
    "/bin/sh"
}

/// 简单命令分词：空格分隔，双引号段保留为一个参数。
fn split_command(c: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in c.chars() {
        match ch {
            '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Test-only: serialize tests that spawn real PTY shells. Each live
/// session holds ~3 fds (master + cloned reader + writer) and the
/// macOS default soft fd limit is 256, while cargo runs the whole
/// suite in parallel — several PTY tests at once plus file/socket
/// tests can exhaust fds and fail a spawn with EMFILE
/// ("dup of fd N failed", seen on the user's Mac 2026-12-25).
/// Real-spawn tests take this guard for their whole body.
#[cfg(test)]
pub(crate) fn pty_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Test-only spawn retry: even serialized, unrelated parallel tests
/// (files, sockets) can momentarily hold enough fds to EMFILE a PTY
/// spawn under a 256 soft limit. Retry briefly with backoff; any
/// non-EMFILE error returns immediately. Production spawn paths do
/// not retry — a real EMFILE there must surface to the user.
#[cfg(test)]
pub(crate) fn spawn_retry(
    mut attempt: impl FnMut() -> std::io::Result<SessionHandle>,
) -> std::io::Result<SessionHandle> {
    let mut last = None;
    for i in 0..20 {
        match attempt() {
            Ok(handle) => return Ok(handle),
            Err(e) if is_emfile(&e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(100 + i * 50));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("retry loop ran"))
}

#[cfg(test)]
fn is_emfile(e: &std::io::Error) -> bool {
    if e.raw_os_error() == Some(24) {
        return true;
    }
    let msg = e.to_string();
    msg.contains("Too many open files") || msg.contains("dup of fd")
}

fn io_error(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn spawn_shell_outputs_and_exits() {
        // The dev VM has no /bin/bash; skip instead of failing there.
        // On macOS (/bin/zsh) and normal Linux desktops this runs for real.
        if !std::path::Path::new(shell_program()).exists() {
            return;
        }
        let _pty_guard = pty_test_guard();
        let handle = LocalSession::spawn(80, 24).expect("spawn shell");
        // The interactive shell prints a prompt; wait briefly for output.
        let first = handle
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("first event from shell");
        match first {
            TermEvent::Output(bytes) => assert!(!bytes.is_empty()),
            TermEvent::Error(msg) => panic!("session error: {msg}"),
            TermEvent::Exited(code) => panic!("shell exited immediately: {code:?}"),
            TermEvent::Notice(line) => panic!("unexpected notice: {line}"),
            TermEvent::Connected => panic!("unexpected connected"),
        }
        // Ask the shell to exit, then expect Exited(0). 用 exit 0 而不是
        // 光秃秃的 exit：zsh 里不带参数的 exit 按上一条命令的状态退出，
        // 用户 .zshrc 末尾若有失败的命令，exit 就会带 1 出来（Mac 上实测）。
        handle.input.send(b"exit 0\r".to_vec()).unwrap();
        let mut exited = None;
        for _ in 0..20 {
            match handle.events.recv_timeout(Duration::from_secs(5)) {
                Ok(TermEvent::Exited(code)) => {
                    exited = Some(code);
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert_eq!(exited, Some(Some(0)));
    }

    #[test]
    fn emfile_detection_covers_wrapped_spawn_errors() {
        // The exact Mac failure shape (portable-pty dup error wrapped
        // by spawn_with) plus the plain OS error; unrelated errors
        // must not retry.
        assert!(is_emfile(&io_error(
            "无法启动 shell（/bin/zsh）：dup of fd 247 failed".to_string()
        )));
        assert!(is_emfile(&std::io::Error::from_raw_os_error(24)));
        assert!(is_emfile(&io_error(
            "无法创建伪终端：Too many open files (os error 24)".to_string()
        )));
        assert!(!is_emfile(&io_error(
            "无法启动 shell（/bin/zsh）：No such file or directory".to_string()
        )));
    }
    #[cfg(unix)]
    #[test]
    fn canonical_gate_prevents_arrow_echo() {
        // Hung foreground app (fg != shell) + canonical: gate.
        assert!(should_gate_canonical(999, Some(111), libc::ICANON | libc::ECHO));
        // Shell foreground (ZLE prompt): never gate.
        assert!(!should_gate_canonical(111, Some(111), libc::ICANON | libc::ECHO));
        // Raw-mode app (vim/less/readline, ICANON off): arrows pass.
        assert!(!should_gate_canonical(999, Some(111), libc::ECHO));
        // Arrows/Home/SS3 stripped, typing + Ctrl-C preserved.
        assert_eq!(strip_escape_sequences(b"\x1b[A\x1b[B"), b"");
        assert_eq!(strip_escape_sequences(b"\x1bOA"), b"");
        assert_eq!(strip_escape_sequences(b"ab\x1b[Hc\x03\r"), b"abc\x03\r");
        assert_eq!(strip_escape_sequences(b"\x1b[1;2D"), b"");
        assert_eq!(strip_escape_sequences(b"plain"), b"plain");
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_restores_only_broken_canonical() {
        assert!(should_restore_on_shell_return(libc::ICANON));
        assert!(should_restore_on_shell_return(libc::ICANON | libc::ECHO));
        assert!(!should_restore_on_shell_return(
            libc::ICANON | libc::ECHO | libc::ISIG
        ));
        // Raw ZLE/readline: never touch.
        assert!(!should_restore_on_shell_return(0));
    }

    #[cfg(unix)]
    #[test]
    fn sane_termios_restores_canonical_echo_isig() {
        // 1.0.39: a program leaving tty raw/noecho/noisig (or the
        // reverse stuck canonical echo) must come back sane.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        t.c_lflag = libc::ECHONL | libc::TOSTOP;
        let t = sane_termios(t);
        assert!(t.c_lflag & libc::ICANON != 0);
        assert!(t.c_lflag & libc::ECHO != 0);
        assert!(t.c_lflag & libc::ISIG != 0);
        assert!(t.c_lflag & libc::TOSTOP == 0);
        assert_eq!(t.c_cc[libc::VERASE as usize], 0x7f);
        assert_eq!(t.c_cc[libc::VINTR as usize], 3);
    }
}
