//! 单实例锁（0.16.9）：禁止多开 HapCD。
//!
//! 背景：两个实例同时跑会共享 ~/.hapcd（任务文件互踩）、抢 8472 嗅探
//! 端口、共用 tg.session，表现为重复任务/自动下载/状态互相覆盖。
//!
//! 规则：
//! - GUI（无参数 / `gui`）与 `serve` 必须先拿到 ~/.hapcd/hapcd.lock；
//!   拿不到说明已有实例在跑，第二个直接退出（退出码 0，不报错弹窗），
//!   并尽量把已有窗口带到前台（macOS 按 pid 激活进程）。
//! - 其它 CLI 子命令（下载/add/list/yt 等）豁免：它们不占 8472、
//!   不轮询任务，和 GUI 并存是正常用法（终端里跑 cargo test / 下载）。
//! - 锁是进程级文件锁（unix flock / Windows 独占打开），进程一死
//!   内核自动释放，不存在「锁文件残留导致永远打不开」；hapcd.pid
//!   只是给提示信息看的（已有实例的 pid），不参与判定。
//! - 开发调试可用 HAPCD_ALLOW_MULTI=1 跳过（默认关，别在日常用）。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// 拿到的单实例锁。持有期间别的 GUI/serve 起不来；drop 即释放。
pub struct InstanceLock {
    // Windows: exclusive open holds the lock; field never read.
    #[cfg_attr(windows, allow(dead_code))]
    file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicit LOCK_UN (1.0.9): closing the fd alone is not enough
        // if the fd was duplicated (fork in a parallel test / PTY spawn
        // inheriting it) -- the lock then survives drop and the next
        // acquire is refused (seen on macOS: reacquire after drop
        // failed in second_acquire_refused_while_first_holds).
        // LOCK_UN on any duplicate releases the lock deterministically.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

pub enum Acquire {
    /// 拿到锁，可以启动。
    Got(InstanceLock),
    /// 已有实例在跑（pid 能读到就带上，读不到为 None）。
    AlreadyRunning(Option<u32>),
}

pub fn lock_path() -> PathBuf {
    crate::yt::data_dir().join("hapcd.lock")
}

fn pid_path(lock: &Path) -> PathBuf {
    lock.with_extension("pid")
}

/// 在指定锁文件上尝试拿锁（测试传临时路径，生产传 lock_path()）。
pub fn try_acquire_at(lock: &Path, mode: &str) -> std::io::Result<Acquire> {
    if let Some(parent) = lock.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 独占打开：第二个进程打开同一文件直接失败（sharing violation），
        // 进程退出句柄关闭即释放，效果同 flock。
        opts.share_mode(0);
    }
    let mut file = match opts.open(lock) {
        Ok(f) => f,
        Err(e) if is_lock_held(&e) => {
            return Ok(Acquire::AlreadyRunning(read_pid(lock)));
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if is_lock_held(&e) {
                return Ok(Acquire::AlreadyRunning(read_pid(lock)));
            }
            return Err(e);
        }
    }
    // 拿到锁：把 pid+模式写进锁文件和 pid 旁文件（旁文件 Windows 下
    // 也能被第二个进程读到，锁文件本身是独占打开读不了）。
    let pid = std::process::id();
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{pid} {mode}");
    let _ = file.flush();
    let _ = std::fs::write(pid_path(lock), format!("{pid} {mode}\n"));
    Ok(Acquire::Got(InstanceLock {
        file,
        path: lock.to_path_buf(),
    }))
}

fn is_lock_held(e: &std::io::Error) -> bool {
    // unix flock 冲突：EWOULDBLOCK(=EAGAIN)；Windows 独占打开冲突：
    // ERROR_SHARING_VIOLATION(32) / ERROR_LOCK_VIOLATION(33)。
    matches!(e.raw_os_error(), Some(11) | Some(32) | Some(33))
        || e.kind() == std::io::ErrorKind::WouldBlock
}

fn read_pid(lock: &Path) -> Option<u32> {
    let mut s = String::new();
    File::open(pid_path(lock))
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    s.split_whitespace().next()?.parse().ok()
}

/// GUI/serve 入口调用：拿到锁返回 guard（调用方持有到进程结束）；
/// 已有实例则提示 + 带前台 + 以 0 退出，绝不启动第二个。
pub fn acquire_or_exit(mode: &str) -> InstanceLock {
    if std::env::var_os("HAPCD_ALLOW_MULTI").is_some_and(|v| v == "1") {
        // 调试逃生口：用一个临时锁文件占位，行为与拿到锁一致。
        let tmp = std::env::temp_dir().join(format!("hapcd-multi-{}.lock", std::process::id()));
        match try_acquire_at(&tmp, mode) {
            Ok(Acquire::Got(g)) => return g,
            _ => std::process::exit(1),
        }
    }
    match try_acquire_at(&lock_path(), mode) {
        Ok(Acquire::Got(g)) => g,
        Ok(Acquire::AlreadyRunning(pid)) => {
            match pid {
                Some(p) => eprintln!("HapCD 已在运行（pid {p}），不再启动第二个实例。"),
                None => eprintln!("HapCD 已在运行，不再启动第二个实例。"),
            }
            focus_existing(pid);
            std::process::exit(0);
        }
        Err(e) => {
            // 锁文件本身出问题（权限/磁盘）：宁可放行也不能让程序打不开，
            // 但要把原因说出来。退回临时锁占位。
            eprintln!("单实例锁获取失败（{e}），本次跳过单实例检查。");
            let tmp = std::env::temp_dir().join(format!("hapcd-nolock-{}.lock", std::process::id()));
            match try_acquire_at(&tmp, mode) {
                Ok(Acquire::Got(g)) => g,
                _ => std::process::exit(1),
            }
        }
    }
}

/// 尽量把已有实例窗口带到前台。macOS 按 pid 用 System Events 激活；
/// 其它平台不做（提示信息已说明）。失败静默——带不带前台都不影响退出。
fn focus_existing(pid: Option<u32>) {
    #[cfg(target_os = "macos")]
    if let Some(p) = pid {
        let script = format!(
            "tell application \"System Events\" to set frontmost of (first process whose unix id is {p}) to true"
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                "display notification \"已在运行，不再启动第二个实例\" with title \"HapCD\"",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_lock(name: &str) -> PathBuf {
        // Unique per call (pid + nanos): pid alone can collide with a
        // leftover/concurrent test process after pid reuse.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "hapcd-instance-test-{}-{nanos}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("hapcd.lock")
    }

    #[test]
    fn second_acquire_refused_while_first_holds() {
        let path = tmp_lock("second");
        let first = try_acquire_at(&path, "gui").unwrap();
        assert!(matches!(first, Acquire::Got(_)));
        // 同进程第二次 flock 也冲突（锁挂在打开文件描述上），
        // 正好模拟第二个实例。
        match try_acquire_at(&path, "gui").unwrap() {
            Acquire::AlreadyRunning(pid) => assert_eq!(pid, Some(std::process::id())),
            Acquire::Got(_) => panic!("second acquire must be refused"),
        }
        drop(first);
        // 释放后能重新拿到（进程退出/崩溃后内核释放锁的等价场景）。
        assert!(matches!(
            try_acquire_at(&path, "gui").unwrap(),
            Acquire::Got(_)
        ));
    }

    #[test]
    fn stale_pid_file_does_not_block_takeover() {
        let path = tmp_lock("stale");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 残留 pid 文件写着一个早已不存在的 pid：判定只看文件锁，
        // 不能被残留内容挡住。
        std::fs::write(pid_path(&path), "999999 gui\n").unwrap();
        std::fs::write(&path, "999999 gui\n").unwrap();
        match try_acquire_at(&path, "serve").unwrap() {
            Acquire::Got(_) => {}
            Acquire::AlreadyRunning(_) => panic!("stale pid must not block takeover"),
        }
        // pid 文件已被更新为当前进程。
        assert_eq!(read_pid(&path), Some(std::process::id()));
    }
}
