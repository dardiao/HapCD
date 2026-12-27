//! 文件描述符上限（0.16.1）：macOS 默认软上限只有 256，全套测试并行
//! （PTY/临时文件/socket）或多任务下载时很容易 TooManyOpenFiles。
//! 进程启动时把软上限抬向硬上限（封顶 8192），子进程（终端 shell、
//! 在 HapCD 终端里跑的 cargo test）继承抬高后的上限。
//! HAPCD_NO_FD_RAISE=1 可关（验证/排障用）。

/// 软上限目标封顶：够用即可，不无限制抬。
#[cfg(any(unix, test))]
pub const FD_SOFT_CAP: u64 = 8192;

/// 纯逻辑：给定当前软/硬上限，算要抬到的值（不用抬返回 None）。
#[cfg(any(unix, test))]
pub fn raised_soft(soft: u64, hard: u64) -> Option<u64> {
    let target = hard.min(FD_SOFT_CAP);
    if soft < target {
        Some(target)
    } else {
        None
    }
}

#[cfg(unix)]
pub fn raise_nofile_limit() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("HAPCD_NO_FD_RAISE").is_some() {
            return;
        }
        unsafe {
            let mut rl: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
                return;
            }
            if let Some(target) = raised_soft(rl.rlim_cur as u64, rl.rlim_max as u64) {
                rl.rlim_cur = target as libc::rlim_t;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            }
        }
    });
}

#[cfg(not(unix))]
pub fn raise_nofile_limit() {}

/// 测试二进制不走 main()：用 init_array/mod_init_func 在进程启动时就抬，
/// 这样从任何终端直接 `cargo test`（软上限 256）也不会并行爆 fd。
#[cfg(unix)]
extern "C" fn raise_at_process_start() {
    raise_nofile_limit();
}

#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static RAISE_AT_START: extern "C" fn() = raise_at_process_start;

#[cfg(target_os = "macos")]
#[used]
#[link_section = "__DATA,__mod_init_func"]
static RAISE_AT_START: extern "C" fn() = raise_at_process_start;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raised_soft_caps_and_noops() {
        assert_eq!(raised_soft(256, u64::MAX), Some(FD_SOFT_CAP));
        assert_eq!(raised_soft(256, 1024), Some(1024));
        assert_eq!(raised_soft(8192, u64::MAX), None);
        assert_eq!(raised_soft(1024, 1024), None);
        assert_eq!(raised_soft(4096, 2048), None);
    }

    #[cfg(unix)]
    #[test]
    fn raise_is_idempotent_and_effective() {
        raise_nofile_limit();
        raise_nofile_limit();
        unsafe {
            let mut rl: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl), 0);
            // 抬过之后软上限至少不低于目标（除非硬上限更低或被环境关掉）
            if std::env::var_os("HAPCD_NO_FD_RAISE").is_none() {
                let expect = (rl.rlim_max as u64).min(FD_SOFT_CAP);
                assert!(rl.rlim_cur as u64 >= expect.min(1024));
            }
        }
    }
}
