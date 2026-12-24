//! 汇总 COM 对象、辅助线程和服务器锁对 DLL 存活期的约束。
//!
//! COM 卸载查询只在所有租约及显式服务器锁归零时允许卸载；计数采用原子操作，避免依赖
//! 某个具体接口的析构顺序或跨线程锁。
use std::{
    io,
    os::windows::io::AsRawHandle,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::{
    bindings::{HANDLE, WAIT_OBJECT_0, WaitForSingleObject},
    boundary,
};

/// 暂存尚未确认终止的后台线程及其租约；按槽位分锁且仅 `try_lock`，避免阻塞宿主线程。
static RETIRED: [Mutex<Option<Retired>>; MAX_RETIRED] = [const { Mutex::new(None) }; MAX_RETIRED];
const MAX_RETIRED: usize = 32;

struct Retired {
    thread: JoinHandle<()>,
    _lease: ModuleLease,
}

static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static SERVER_LOCKS: AtomicUsize = AtomicUsize::new(0);

/// 保持 DLL 加载的 RAII 租约。
///
/// 若作为结构体字段，必须放在最后，使其他字段先释放、租约最后释放，确保其析构所需代码
/// 和依赖仍处于已加载状态。
pub(crate) struct ModuleLease;

impl ModuleLease {
    /// 创建租约并增加全局对象计数。
    pub(crate) fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ModuleLease {
    /// 释放租约并减少全局对象计数。
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 更新 COM `IClassFactory::LockServer` 对应的服务器锁计数。
///
/// 解锁采用饱和式失败处理，不会在计数已为零时发生下溢。
pub(crate) fn lock_server(lock: bool) {
    if lock {
        SERVER_LOCKS.fetch_add(1, Ordering::AcqRel);
    } else {
        let _ = SERVER_LOCKS.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }
}

/// 在 `timeout_ms` 内等待操作系统线程终止。
///
/// `JoinHandle::is_finished` 在线程仍执行 DLL 内的 TLS 析构时就可能返回 true，因此须等待线程内核句柄。
pub(crate) fn has_ended(thread: &JoinHandle<()>, timeout_ms: u32) -> bool {
    let status = unsafe { WaitForSingleObject(HANDLE(thread.as_raw_handle()), timeout_ms) };
    status == WAIT_OBJECT_0 as u32
}

/// 托管线程及其租约直至确认终止；无空闲槽位时泄漏租约以防止 DLL 提前卸载。
pub(crate) fn retire(thread: JoinHandle<()>, lease: ModuleLease) {
    match free_slot() {
        Some(mut slot) => {
            *slot = Some(Retired {
                thread,
                _lease: lease,
            });
        }
        None => std::mem::forget(lease),
    }
}

/// 启动后台线程并托管其租约直至线程终止；无空闲槽位时返回错误。
pub(crate) fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let mut slot = free_slot().ok_or(io::ErrorKind::WouldBlock)?;
    let lease = ModuleLease::new();
    let thread = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || boundary::cleanup(work))?;
    *slot = Some(Retired {
        thread,
        _lease: lease,
    });
    Ok(())
}

fn free_slot() -> Option<MutexGuard<'static, Option<Retired>>> {
    reap();
    RETIRED
        .iter()
        .filter_map(boundary::try_teardown)
        .find(|slot| slot.is_none())
}

/// 非阻塞回收已终止线程的租约。
fn reap() {
    for mut slot in RETIRED.iter().filter_map(boundary::try_teardown) {
        slot.take_if(|retired| has_ended(&retired.thread, 0));
    }
}

/// 判断 COM 是否可以卸载 DLL，并顺手归还已终止线程的租约。
pub(crate) fn can_unload() -> bool {
    reap();
    OBJECTS.load(Ordering::Acquire) == 0 && SERVER_LOCKS.load(Ordering::Acquire) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };

    #[test]
    fn leases_are_kept_until_their_threads_end() {
        const THREADS: usize = 8;
        const LIMIT: Duration = Duration::from_secs(5);
        let gate = Arc::new(());
        let (stop, stopped) = mpsc::channel::<()>();
        let blocked = thread::spawn(move || {
            let _ = stopped.recv();
        });
        retire(blocked, ModuleLease::new());
        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for _ in 0..THREADS {
                        let held = gate.clone();
                        // 槽位已满时不会启动线程
                        let _ = spawn("weasel-tip-test", move || drop(held));
                        assert!(!can_unload());
                    }
                });
            }
        });
        let start = Instant::now();
        while Arc::strong_count(&gate) > 1 {
            assert!(start.elapsed() < LIMIT);
            thread::yield_now();
        }
        assert!(!can_unload());
        drop(stop);
    }
}
