//! 记录与开发模式无关的 RPC 连接故障，直接输出到 Windows 调试器。
//!
//! 行缓冲区固定为 UTF-16 容量，禁止记录按键、预编辑和提交文本；诊断格式化和写出均有界，
//! 避免连接失败路径意外暴露用户输入或分配无界缓冲区。
use std::{
    fmt::{self, Write},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// 等待写出的诊断行数上限，超出后丢弃新行。
const MAX_PENDING: usize = 32;

static PENDING: Mutex<Vec<DebugLine>> = Mutex::new(Vec::new());
static WRITING: AtomicBool = AtomicBool::new(false);

struct DebugLine {
    /// 留出终止 NUL 的固定容量缓冲区。
    units: [u16; 1024],
    /// 当前有效 UTF-16 单元数，不含末尾 NUL。
    len: usize,
}
impl Default for DebugLine {
    fn default() -> Self {
        Self {
            units: [0; 1024],
            len: 0,
        }
    }
}
impl DebugLine {
    fn write(&self) {
        unsafe {
            crate::bindings::OutputDebugStringW(windows_strings::PCWSTR(self.units.as_ptr()));
        }
    }
}
impl Write for DebugLine {
    /// 编码完整 Unicode 标量；换行和 NUL 改为空格，容量不足时整体报告格式化失败。
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for ch in text.chars() {
            let ch = if matches!(ch, '\0' | '\r' | '\n') {
                ' '
            } else {
                ch
            };
            let mut encoded = [0; 2];
            let units = ch.encode_utf16(&mut encoded);
            if self.len + units.len() > self.units.len() - 2 {
                return Err(fmt::Error);
            }
            self.units[self.len..self.len + units.len()].copy_from_slice(units);
            self.len += units.len();
        }
        Ok(())
    }
}

/// 异步输出诊断行；队列满或锁争用时丢弃。
///
/// `OutputDebugStringW` 可能阻塞等待调试器消费上一条输出，不能在宿主或连接线程直接调用。
pub fn report(stage: &str, pipe: Option<&str>, error: impl fmt::Display) {
    let line = format_line(stage, pipe, error);
    {
        let Ok(mut pending) = PENDING.try_lock() else {
            return;
        };
        if pending.len() < MAX_PENDING {
            pending.push(line);
        }
    }
    // 队列已满时也要尝试启动写出线程，因为之前的启动可能失败
    if !WRITING.swap(true, Ordering::AcqRel)
        && crate::module::spawn("weasel-tip-log", write_pending).is_err()
    {
        WRITING.store(false, Ordering::Release);
    }
}

fn write_pending() {
    let pending = || PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let lines = std::mem::take(&mut *pending());
        for line in &lines {
            line.write();
        }
        if lines.is_empty() {
            WRITING.store(false, Ordering::Release);
            // 清除标志前入队的行不会启动新线程，须在此接着写出
            if pending().is_empty() || WRITING.swap(true, Ordering::AcqRel) {
                return;
            }
        }
    }
}

/// 格式化 RPC 连接阶段、错误及可选管道名，不包含输入事件或编辑文本。
///
/// 即使格式化超出固定容量，也只保留已安全编码的前缀；缓冲区始终保留 NUL 终止空间。
fn format_line(stage: &str, pipe: Option<&str>, error: impl fmt::Display) -> DebugLine {
    let mut line = DebugLine::default();
    let _ = write!(
        line,
        "weasel-tip: rpc failure pid={} thread={:?} stage={} reason={} pipe={}",
        std::process::id(),
        std::thread::current().id(),
        stage,
        error,
        pipe.unwrap_or("<unresolved>")
    );
    line.units[line.len] = b'\n' as u16;
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_is_bounded_terminated_and_utf16_safe() {
        let mut line = DebugLine::default();
        assert!(write!(line, "{}", "🙂".repeat(1024)).is_err());
        assert!(line.len <= 1022);
        assert!(String::from_utf16(&line.units[..line.len]).is_ok());
        assert_eq!(line.units[line.len], 0);
        let mut line = DebugLine::default();
        write!(line, "a\0b\nc\rd").unwrap();
        assert_eq!(
            String::from_utf16(&line.units[..line.len]).unwrap(),
            "a b c d"
        );
    }
}
