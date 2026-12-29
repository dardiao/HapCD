//! 限速：令牌桶（V1.2）
//!
//! 做法：桶里最多存 1 秒的量（burst 上限 = 限速值），
//! 每 100ms 补一次（限速/10）。worker 每写一块数据前先拿令牌，
//! 拿不到就睡 20ms 再试。令牌是全局共享的，多线程加起来不超过限速，
//! 不是每线程各限一份。
//!
//! 为什么不用 governor crate：就这点逻辑，自己写 60 行，少一个依赖，
//! 行为也完全可控；精度要求是“平均速度约等于限速”，不是精确到字节。

use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

pub struct RateLimiter {
    tokens: AtomicU64,
    capacity: u64,
    rate_per_sec: u64,
    /// 停掉补令牌线程（共享桶换限速值时用；单任务桶走 JoinHandle::abort，不用这个）
    stop: AtomicBool,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            // 初始给满一桶，刚开始不至于等 100ms 才有第一块
            tokens: AtomicU64::new(bytes_per_sec.min(1024 * 1024)),
            capacity: bytes_per_sec,
            rate_per_sec: bytes_per_sec,
            stop: AtomicBool::new(false),
        })
    }

    /// 停掉补令牌线程（只对 spawn_refill_std 起的线程有效）
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// 后台补令牌任务，调用方在下载结束时 abort 掉
    pub fn spawn_refill(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let l = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
            loop {
                tick.tick().await;
                let add = l.rate_per_sec / 10;
                l.tokens
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                        Some(t.saturating_add(add).min(l.capacity))
                    })
                    .ok();
            }
        })
    }

    /// 和 spawn_refill 一样的补令牌，但用普通线程跑（GUI 线程里没有 tokio runtime，
    /// 共享的全局桶要在那里建，只能走这条；停掉时调 stop()，线程 100ms 内自己退出）
    pub fn spawn_refill_std(self: &Arc<Self>) {
        let l = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if l.stop.load(Ordering::Relaxed) {
                return;
            }
            let add = l.rate_per_sec / 10;
            let _ = l.tokens.try_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                Some(t.saturating_add(add).min(l.capacity))
            });
        });
    }

    /// 拿 n 字节令牌，拿不到就等。n 大于桶容量时按容量分片循环扣：
    /// 以前按容量封顶只扣一桶就放行，1KB/s 时 64KB 块只扣 1024，
    /// 实际速度数倍于设定；分片扣满 n 才返回，低速档才准。
    pub async fn acquire(&self, n: u64) {
        let cap = self.capacity.max(1);
        let mut remaining = n.max(1);
        while remaining > 0 {
            let need = remaining.min(cap);
            loop {
                let cur = self.tokens.load(Ordering::Relaxed);
                if cur >= need {
                    if self
                        .tokens
                        .compare_exchange(cur, cur - need, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
            remaining -= need;
        }
    }
}

/// 限速字符串 → Option<Arc<RateLimiter>>，并启动补令牌任务；返回 (limiter, refill_handle)
pub fn make_limiter(limit: &Option<String>) -> Result<(Option<Arc<RateLimiter>>, Option<tokio::task::JoinHandle<()>>)> {
    match limit {
        None => Ok((None, None)),
        Some(s) => {
            let bps = parse_limit(s)?;
            let l = RateLimiter::new(bps);
            let h = l.spawn_refill();
            println!("限速：{}（{} 字节/秒）", s, bps);
            Ok((Some(l), Some(h)))
        }
    }
}

/// 解析限速字符串：500、500K、500KB、1M、1MB、2.5M、1MB/s（不分大小写）
/// 返回每秒字节数，最小 1KB/s
pub fn parse_limit(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches("/S").trim().to_string();
    let (num_part, mult) = if let Some(x) = t.strip_suffix("KB") {
        (x, 1024u64)
    } else if let Some(x) = t.strip_suffix("MB") {
        (x, 1024u64 * 1024)
    } else if let Some(x) = t.strip_suffix("GB") {
        (x, 1024u64 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('K') {
        (x, 1024u64)
    } else if let Some(x) = t.strip_suffix('M') {
        (x, 1024u64 * 1024)
    } else if let Some(x) = t.strip_suffix('G') {
        (x, 1024u64 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('B') {
        (x, 1u64)
    } else {
        (t.as_str(), 1u64)
    };
    let v: f64 = num_part
        .parse()
        .map_err(|_| anyhow!("限速格式不对：{}（例：500K、1M、5MB）", s))?;
    // 1.0.44：inf/NaN/天文数字此前能过，补令牌溢出后限速失效甚至挂死。
    if !v.is_finite() || v <= 0.0 {
        return Err(anyhow!("限速必须大于 0"));
    }
    let bps = v * mult as f64;
    if bps > 10.0 * 1024.0 * 1024.0 * 1024.0 {
        return Err(anyhow!("限速过大（上限 10GB/s）"));
    }
    Ok((bps as u64).max(1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_limit_table() {
        // (输入, 期望字节/秒)；裸数字和 B 是字节，最小钳到 1KB/s
        let ok: &[(&str, u64)] = &[
            ("2048", 2048),
            ("500", 1024),
            ("500B", 1024),
            ("2048B", 2048),
            ("500K", 500 * 1024),
            ("500KB", 500 * 1024),
            ("1.5K", 1536),
            ("1M", 1024 * 1024),
            ("1MB", 1024 * 1024),
            ("2.5M", 2621440),
            ("1G", 1024 * 1024 * 1024),
            ("1GB", 1024 * 1024 * 1024),
            ("1MB/s", 1024 * 1024),
            ("1mb/s", 1024 * 1024),
            (" 500k ", 500 * 1024),
        ];
        for (s, want) in ok {
            assert_eq!(parse_limit(s).unwrap(), *want, "parse_limit({:?})", s);
        }
        for s in ["", "abc", "0", "-5", "K", "1X"] {
            assert!(parse_limit(s).is_err(), "parse_limit({:?}) 应该报错", s);
        }
    }

    #[tokio::test]
    async fn acquire_over_capacity_waits_for_full_amount() {
        // 10KB/s、桶容量 10KB：拿 20KB 必须等第二桶补满（约 1 秒），
        // 以前封顶只扣一桶立刻放行，实际速度翻倍
        let l = RateLimiter::new(10 * 1024);
        let refill = l.spawn_refill();
        let t0 = std::time::Instant::now();
        l.acquire(20 * 1024).await;
        let elapsed = t0.elapsed();
        refill.abort();
        assert!(
            elapsed >= std::time::Duration::from_millis(700),
            "20KB 在 10KB/s 下不该立刻放行，实际等了 {:?}",
            elapsed
        );
        assert!(elapsed < std::time::Duration::from_secs(5), "等太久了：{:?}", elapsed);
    }

    #[tokio::test]
    async fn acquire_within_capacity_is_immediate() {
        // 初始满桶：容量内一次拿完不等待
        let l = RateLimiter::new(10 * 1024);
        let t0 = std::time::Instant::now();
        l.acquire(10 * 1024).await;
        assert!(t0.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn parse_limit_rejects_non_finite_and_huge() {
        assert!(parse_limit("inf").is_err());
        assert!(parse_limit("NaN").is_err());
        assert!(parse_limit("100G").is_err());
        assert_eq!(parse_limit("1MB/S").unwrap(), 1024 * 1024);
    }
}
