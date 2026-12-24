//! 检测 UI 线程是否卡死，超时后终止进程以便 Broker 重启。

use crate::bindings::Windows::Win32::{GetCurrentProcess, TerminateProcess};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const EXIT_UI_STUCK: u32 = 3;
const INTERVAL: Duration = Duration::from_secs(2);
/// 判定卡死所需的连续无进展检查次数（按次数计，避免系统睡眠误判）。
const STUCK_CHECKS: u32 = 5;

/// UI 线程主消息循环从 `GetMessageW` 取得消息的计数。
///
/// `GetMessageW` 等待期间仍可能直接派发跨线程窗口过程，只有成功取回消息才代表循环未卡死。
#[derive(Clone, Default)]
pub struct Progress(Arc<AtomicU64>);

impl Progress {
    pub fn advance(&self) {
        self.0.fetch_add(1, Ordering::Release);
    }

    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct Watch {
    seen: Option<u64>,
    checks: u32,
}

impl Watch {
    fn is_stuck(&mut self, progress: &Progress) -> bool {
        let now = Some(progress.count());
        self.checks = if now == self.seen { self.checks + 1 } else { 0 };
        self.seen = now;
        self.checks >= STUCK_CHECKS
    }
}

/// 周期性投递 `probe` 并检查 `progress`，连续无进展时终止进程。
pub async fn kill_when_stuck(progress: Progress, probe: impl Fn()) {
    let mut watch = Watch::default();
    while !watch.is_stuck(&progress) {
        probe();
        tokio::time::sleep(INTERVAL).await;
    }
    crate::diagnostics::record(format_args!("UI thread is stuck; terminating"));
    terminate(EXIT_UI_STUCK);
}

/// 直接调用 `TerminateProcess` 结束进程，跳过可能被卡死线程阻塞的 DLL 清理。
pub fn terminate(code: u32) {
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loop_without_progress_counts_as_stuck() {
        let progress = Progress::default();
        let mut watch = Watch::default();
        for _ in 0..3 * STUCK_CHECKS {
            assert!(!watch.is_stuck(&progress));
            progress.advance();
        }
        let checks = (0..).take_while(|_| !watch.is_stuck(&progress)).count();
        assert_eq!(checks, STUCK_CHECKS as usize);
        progress.advance();
        assert!(!watch.is_stuck(&progress));
    }
}
