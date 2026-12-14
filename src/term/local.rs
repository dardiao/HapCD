//! Local PTY session (portable-pty).
//!
//! [`LocalSession::spawn`] opens a PTY, spawns the platform shell in it and
//! returns a [`SessionHandle`]: the GUI drains `events` on Tick, sends
//! keyboard bytes to `input` and resize/close to `control`.
//!
//! Thread layout (mirrors the Telegram bridge):
//! * reader thread — blocks reading the PTY master, forwards chunks as
//!   `TermEvent::Output`; on EOF it waits for the child and reports
//!   `TermEvent::Exited` with the exit code. It drops its master `Arc`
//!   clone right after cloning the reader, so it never keeps the
//!   `MasterPty` alive while blocked in `read()` (on Windows ConPTY the
//!   pseudoconsole must close for that read to end — see `spawn`).
//! * writer thread — receives `input` bytes and writes them into the PTY;
//!   likewise drops its master `Arc` clone after taking the writer.
//! * control thread — receives `SessionControl`: `Resize` resizes the PTY,
//!   `Close` kills the child and breaks, dropping the last master `Arc`
//!   so the `MasterPty` (and the Windows pseudoconsole) closes and the
//!   reader reports `Exited`.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

use crate::term::session::{SessionControl, SessionHandle, TermEvent};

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
    pub fn spawn(cols: u32, rows: u32) -> std::io::Result<SessionHandle> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1) as u16,
                cols: cols.max(1) as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| io_error(format!("无法创建伪终端：{e}")))?;

        let mut cmd = CommandBuilder::new(shell_program());
        #[cfg(unix)]
        cmd.arg("-i");
        cmd.env("TERM", "xterm-256color");
        // Explicit cwd: portable-pty otherwise defaults to $HOME, which is
        // a process-global env var that other code (tests) may mutate; the
        // process working directory always exists and is the sane default
        // for a terminal anyway.
        if let Ok(cwd) = std::env::current_dir() {
            cmd.cwd(cwd);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| io_error(format!("无法启动 shell（{}）：{e}", shell_program())))?;
        // The slave end is no longer needed in this process.
        drop(pair.slave);

        // `MasterPty` is `Send` but not `Sync`, so the shared handle goes
        // behind a Mutex; each thread locks only to take its own handle
        // (reader / writer) or to resize. The reader and writer threads
        // drop their `Arc` clone right after that setup, leaving the
        // control thread as the only holder for the session's lifetime:
        // when it breaks on Close, the last `Arc` drops, the `MasterPty`
        // drops with it, and on Windows that runs `ClosePseudoConsole`,
        // which is what gives the reader its EOF (killing cmd.exe alone
        // does not close the ConPTY output pipe — conhost holds its write
        // end). On Unix the same drop is harmless: EOF still comes from
        // the killed child closing the slave side.
        let master = Arc::new(Mutex::new(pair.master));
        let mut killer = child.clone_killer();

        let (event_tx, events) = mpsc::channel::<TermEvent>();
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
        let (control_tx, control_rx) = mpsc::channel::<SessionControl>();

        // ---- reader thread: PTY -> Output events, then Exited ----
        {
            let master = Arc::clone(&master);
            let event_tx = event_tx.clone();
            let mut killer = killer.clone_killer();
            std::thread::spawn(move || {
                let mut reader = match master.lock().unwrap().try_clone_reader() {
                    Ok(reader) => reader,
                    Err(e) => {
                        let _ = event_tx.send(TermEvent::Error(format!(
                            "无法读取终端输出：{e}"
                        )));
                        let _ = killer.kill();
                        return;
                    }
                };
                // Release the master handle: this thread only needs the
                // cloned reader. Keeping the Arc would keep the MasterPty
                // (and on Windows the pseudoconsole) alive for as long as
                // this thread blocks in read() — and that read only ends
                // once the pseudoconsole closes. Deadlock; see the Arc
                // note at `master` above.
                drop(master);
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break, // EOF: child closed the PTY
                        Ok(n) => {
                            if event_tx.send(TermEvent::Output(buf[..n].to_vec())).is_err() {
                                break; // GUI dropped the handle
                            }
                        }
                        Err(e) => {
                            let _ = event_tx.send(TermEvent::Error(format!(
                                "读取终端输出失败：{e}"
                            )));
                            let _ = killer.kill();
                            break;
                        }
                    }
                }
                // Child should be exiting now (EOF / error / killed); wait
                // for its exit code and report it.
                match child.wait() {
                    Ok(status) => {
                        let code = if status.signal().is_some() {
                            None // killed by a signal: no exit code
                        } else {
                            Some(status.exit_code() as i32)
                        };
                        let _ = event_tx.send(TermEvent::Exited(code));
                    }
                    Err(e) => {
                        let _ = event_tx
                            .send(TermEvent::Error(format!("等待 shell 退出失败：{e}")));
                    }
                }
            });
        }

        // ---- writer thread: input bytes -> PTY ----
        {
            let master = Arc::clone(&master);
            std::thread::spawn(move || {
                let mut writer = match master.lock().unwrap().take_writer() {
                    Ok(writer) => writer,
                    Err(_) => return,
                };
                // Release the master handle: this thread only needs the
                // taken writer. Keeping the Arc would keep the MasterPty
                // alive past session close (see the Arc note at `master`
                // above).
                drop(master);
                while let Ok(bytes) = input_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
                // input channel closed (GUI dropped the handle): dropping the
                // writer sends EOF to the shell.
            });
        }

        // ---- control thread: resize / close ----
        {
            let master = Arc::clone(&master);
            std::thread::spawn(move || {
                while let Ok(control) = control_rx.recv() {
                    match control {
                        SessionControl::Resize { cols, rows } => {
                            let _ = master.lock().unwrap().resize(PtySize {
                                rows: rows.max(1) as u16,
                                cols: cols.max(1) as u16,
                                pixel_width: 0,
                                pixel_height: 0,
                            });
                        }
                        SessionControl::Close => {
                            // Kill the child, then break: dropping this
                            // thread's master Arc (the last one — reader
                            // and writer released theirs at setup) drops
                            // the MasterPty, which on Windows closes the
                            // pseudoconsole and gives the reader its EOF;
                            // on Unix the killed child's slave closing
                            // does the same. Either way the reader then
                            // reports Exited. Dropping the writer is
                            // handled by the GUI dropping `input`
                            // afterwards.
                            let _ = killer.kill();
                            break;
                        }
                    }
                }
            });
        }

        Ok(SessionHandle { events, input: input_tx, control: control_tx })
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
}
