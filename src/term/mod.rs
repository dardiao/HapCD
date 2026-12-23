//! Terminal support (Phase 1): local PTY + SSH shell.
//! Rendered with alacritty_terminal (VT parsing + grid) + Iced canvas.
//! Local PTY and SSH share the session contract in `session`:
//! worker thread pumps bytes, GUI drains events on Tick.
pub mod local;
pub mod session;
pub mod sftp;
pub mod sessions;
pub mod ssh;
pub mod state;
pub mod theme;
pub mod view;

/// Windows ConPTY host (conhost.exe) tracking + forced
/// termination for decisive local-terminal teardown (0.8.15).
#[cfg(windows)]
pub mod conhost_win;
