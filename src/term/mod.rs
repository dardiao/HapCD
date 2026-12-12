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
pub mod view;
