//! 测试专用的线程本地观测钩子。
//!
//! 用于检查 `TsfCallbacks` 权限约束（在 TSF 拒绝请求前记录 `RequestEditSession` 参数，并在 `DoEditSession` 入口核对实际授锁权限），
//! 以及记录 `TsfLayout` 首个发布的锚点纵坐标。
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows_core::{GUID, Result};

use crate::bindings::{TF_ES_ASYNC, TF_ES_READWRITE};

type OnCompartmentRead = Rc<dyn Fn(&GUID) -> Result<()>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Retain,
    Publish(Option<[i32; 4]>),
}

thread_local! {
    pub static PLACEMENT: Cell<Option<Placement>> = const { Cell::new(None) };
    /// 读取 compartment 前执行，用于模拟宿主重入；返回错误时模拟读取失败。
    pub static ON_COMPARTMENT_READ: RefCell<Option<OnCompartmentRead>> = const { RefCell::new(None) };
    /// 最近一次进入 DoEditSession 的正文写请求所携带的 visit。
    pub static WRITE_VISIT: Cell<Option<u64>> = const { Cell::new(None) };
    pub static WRITE_CALLBACKS: Cell<usize> = const { Cell::new(0) };
    pub static SYNC_WRITES: Cell<usize> = const { Cell::new(0) };
    pub static WAITS: Cell<usize> = const { Cell::new(0) };
    /// 在管道合并相邻布局前记下首个锚点纵坐标，防止后续刷新掩盖短暂的过期发布。
    pub static FIRST_TOP: Cell<Option<i32>> = const { Cell::new(None) };
    static READ_ONLY: Cell<bool> = const { Cell::new(false) };
    static END_EDIT: Cell<bool> = const { Cell::new(false) };
    static VIOLATION: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// 标记当前线程正处于只读会话或 TSF 通知回调内，离开作用域时恢复外层状态。
pub struct ReadScope {
    read_only: bool,
    end_edit: bool,
}

impl ReadScope {
    /// 进入只读作用域；`end_edit` 为 `true` 时同时标记当前位于 `OnEndEdit` 回调内。
    pub fn enter(end_edit: bool) -> Self {
        Self {
            read_only: READ_ONLY.replace(true),
            end_edit: END_EDIT.replace(end_edit || END_EDIT.get()),
        }
    }
}

impl Drop for ReadScope {
    fn drop(&mut self) {
        READ_ONLY.set(self.read_only);
        END_EDIT.set(self.end_edit);
    }
}

/// 记录 `RequestEditSession` 的请求标志；在 `OnEndEdit` 内发起非异步写请求即违反 `AsyncOnEndEdit`。
pub fn request(flags: u32) {
    if flags & TF_ES_READWRITE == TF_ES_READWRITE && flags & crate::bindings::TF_ES_SYNC != 0 {
        SYNC_WRITES.set(SYNC_WRITES.get() + 1);
    }
    if END_EDIT.get() && flags & TF_ES_READWRITE == TF_ES_READWRITE && flags & TF_ES_ASYNC == 0 {
        VIOLATION.set(Some("AsyncOnEndEdit"));
    }
}

/// 在写会话 `DoEditSession` 入口调用；若外层处于只读或通知回调内则违反 `NoUpgrade`。
pub fn write_granted() {
    WRITE_CALLBACKS.set(WRITE_CALLBACKS.get() + 1);
    if READ_ONLY.get() {
        VIOLATION.set(Some("NoUpgrade"));
    }
}

pub fn read_compartment(guid: &GUID) -> Result<()> {
    let action = ON_COMPARTMENT_READ.with_borrow(Clone::clone);
    action.map_or(Ok(()), |action| action(guid))
}

/// 取出并清空当前线程记录的回调权限违规项。
pub fn take_violation() -> Option<&'static str> {
    VIOLATION.take()
}
