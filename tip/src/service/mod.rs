//! 管理 TSF 单元中的文本服务状态，并将 COM 回调分派给职责独立的子模块。
//!
//! TSF 接口调用必须遵守宿主的 edit session 和重入规则。具体写入内容与时机由 [`Session`] 决定，
//! 本模块负责向宿主请求执行编辑，并将宿主侧的焦点与文档变化反馈给 [`Session`]。
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
mod callbacks;
mod candidate_list;
mod composition;
mod context;
mod host_edit;
use context::ContextState;
use range::{collapse_end, restore_selection, selection, set_range_text, set_selection};
mod display_attribute;
mod edit_session;
mod input_mode;
mod key_event;
mod language_bar;
mod layout;
mod lifecycle;
mod range;
mod secure_input;
mod turn;
use display_attribute::{DisplayAttributeEnumerator, DisplayAttributeInfo};

use std::{
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::bindings::{
    CLSCTX_INPROC_SERVER, CLSID_TF_CategoryMgr, E_NOINTERFACE, E_NOTIMPL, E_POINTER,
    GUID_PROP_ATTRIBUTE, GUID_WEASEL_DISPLAY_ATTRIBUTE, IEnumTfDisplayAttributeInfo,
    IEnumTfDisplayAttributeInfo_Impl, ITfActiveLanguageProfileNotifySink,
    ITfActiveLanguageProfileNotifySink_Impl, ITfCategoryMgr, ITfCompartmentEventSink,
    ITfCompartmentEventSink_Impl, ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl,
    ITfContext, ITfContextComposition, ITfContextView, ITfDisplayAttributeInfo,
    ITfDisplayAttributeInfo_Impl, ITfDisplayAttributeProvider, ITfDisplayAttributeProvider_Impl,
    ITfDocumentMgr, ITfEditRecord, ITfEditSession, ITfEditSession_Impl, ITfInputScope,
    ITfInsertAtSelection, ITfKeyEventSink, ITfKeyEventSink_Impl, ITfKeystrokeMgr, ITfProperty,
    ITfRange, ITfReadOnlyProperty, ITfSource, ITfTextEditSink, ITfTextEditSink_Impl,
    ITfTextInputProcessor, ITfTextInputProcessor_Impl, ITfTextInputProcessorEx,
    ITfTextInputProcessorEx_Impl, ITfTextLayoutSink, ITfTextLayoutSink_Impl, ITfThreadFocusSink,
    ITfThreadFocusSink_Impl, ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
    LPARAM, RECT, S_FALSE, TF_AE_NONE, TF_ANCHOR_END, TF_ANCHOR_START, TF_ATTR_INPUT, TF_CT_NONE,
    TF_DA_COLOR, TF_DA_COLOR_0, TF_DISPLAYATTRIBUTE, TF_ES_ASYNCDONTCARE, TF_ES_READ,
    TF_ES_READWRITE, TF_ES_SYNC, TF_IAS_QUERYONLY, TF_LS_DOT, TF_SELECTION, TF_SELECTIONSTYLE,
    TF_TMF_SECUREMODE, TfClientId, TfEditCookie, TfGuidAtom, TfLayoutCode, VARIANT, VARIANT_0,
    VARIANT_0_0, VARIANT_0_0_0, VARTYPE, VT_I4, VT_UNKNOWN, WPARAM,
};
use crate::session::Session;
use crate::{bindings, boundary, update_window};
use weasel_common::input::Mode;
use windows_core::{BOOL, Error, GUID, IUnknown, IUnknownImpl, Interface, Ref, Result, implement};

use crate::module::ModuleLease;

/// 为不支持的 COM 操作返回标准 `E_NOTIMPL`。
fn not_implemented<T>() -> Result<T> {
    Err(Error::from_hresult(E_NOTIMPL))
}

#[implement(
    ITfTextInputProcessor,
    ITfTextInputProcessorEx,
    ITfThreadMgrEventSink,
    ITfTextEditSink,
    ITfTextLayoutSink,
    ITfKeyEventSink,
    ITfThreadFocusSink,
    ITfCompositionSink,
    ITfActiveLanguageProfileNotifySink,
    ITfDisplayAttributeProvider,
    ITfCompartmentEventSink
)]
/// 暴露 TSF 文本服务接口并持有线程单元内的上下文、调度器和连接状态。
pub(crate) struct TextService {
    /// 当前存活的文档上下文状态。
    contexts: Mutex<Vec<Arc<ContextState>>>,
    /// 当前焦点上下文 ID；无焦点时为空。
    focused_context: Mutex<Option<u64>>,
    /// 组字期间宿主把焦点设为空的时刻；此时 `focused_context` 仍保留原上下文。
    focus_lost_at: Mutex<Option<Instant>>,
    /// 配对 TSF 测试按键与实际按键回调的单项缓存。
    tested_key: Mutex<Option<key_event::TestedKey>>,
    /// 当前服务持有 TSF 写锁的回调层数，跨 context 重入时仍有效。
    write_depth: AtomicU32,
    /// 服务是否已激活并可接收输入。
    activated: AtomicBool,
    /// 释放资源因重入而延后时置位，供后续维护重试。
    teardown_pending: AtomicBool,
    /// 阻止并发或重入执行重复的拆卸流程。
    tearing_down: AtomicBool,
    /// 记录故障、隔离上下文并请求维护的状态。
    faulted: crate::diagnostics::FaultState,
    /// 服务级激活代次，用于使旧的 edit session 失效。
    generation: Arc<AtomicU64>,
    /// 当前聚焦上下文的输入状态机与 Server 连接。
    session: Arc<Mutex<Session>>,
    /// 已放行补发 Down 的标记与激活代次；重复预检仅限同代，Up 可跨代配对。
    passed_replay: Mutex<Option<(u16, u64)>>,
    /// 已退出但仍等待宿主批准 edit session 收尾的残留 composition 列表。
    leftovers: Mutex<Vec<composition::Leftover>>,
    /// 已持久化写入宿主 compartment 的输入模式缓存，用于避免重复写入。
    remembered_mode: Mutex<Option<Mode>>,
    /// 已响应宿主标准 compartment 变更而向 Server 请求、但尚未确认的目标输入模式。
    requested_mode: Mutex<Option<Mode>>,
    /// 标记正在主动写入标准 compartment，用于忽略由此触发的 `OnChange` 回调。
    publishing_mode: AtomicBool,
    /// 标准输入模式 compartment 的事件订阅 cookie。
    mode_cookies: Mutex<Vec<(GUID, u32)>>,
    /// 用于在 TSF 回调之外请求维护的窗口。
    update_window: Mutex<Option<update_window::UpdateWindow>>,
    /// 当前通过 TSF UIElement 接口向宿主暴露的候选列表。
    candidate_list: Mutex<Option<candidate_list::Published>>,
    /// TSF 语言栏对象。
    language_bar: Mutex<Option<Arc<language_bar::LanguageBar>>>,
    /// 当前宿主线程管理器 COM 接口。
    thread_mgr: Mutex<Option<ITfThreadMgr>>,
    /// 线程管理器事件接收器的订阅 cookie。
    thread_mgr_event_sink_cookie: Mutex<Option<u32>>,
    /// 线程焦点事件接收器的订阅 cookie。
    thread_focus_sink_cookie: Mutex<Option<u32>>,
    /// TSF 按键管理器接口。
    keystroke_mgr: Mutex<Option<ITfKeystrokeMgr>>,
    /// 注册 TSF 按键接收器时分配的客户端 ID。
    keystroke_client_id: Mutex<Option<TfClientId>>,
    /// 注册后供 TSF 文本属性使用的显示属性原子值。
    display_attribute_atom: Mutex<Option<TfGuidAtom>>,
    /// 宿主 TSF 是否处于安全模式。
    secure_mode: AtomicBool,
    /// 保证此 COM 服务实例存活期间实现模块不会卸载。
    _module: ModuleLease,
}

impl TextService {
    #[track_caller]
    /// 以非阻塞方式获取 TSF 单元状态锁。
    ///
    /// COM 回调可能在调用 TSF 或宿主代码时重入，因此锁竞争返回 `E_PENDING` 并请求维护；
    /// 锁中毒则记录故障并返回 `E_FAIL`，绝不在回调线程等待锁释放。
    fn lock<'a, T>(&'a self, state: &'a Mutex<T>) -> Result<std::sync::MutexGuard<'a, T>> {
        match state.try_lock() {
            Ok(guard) => Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.faulted.request_maintenance();
                Err(Error::from_hresult(boundary::E_PENDING))
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                let address = state as *const Mutex<T> as usize as u64;
                self.faulted.mark("lock.poisoned", address);
                Err(Error::from_hresult(boundary::E_FAIL))
            }
        }
    }

    /// 初始化尚未激活的服务状态和所有 TSF 资源槽位。
    pub(crate) fn new() -> Self {
        Self {
            contexts: Mutex::new(Vec::new()),
            focused_context: Mutex::new(None),
            focus_lost_at: Mutex::new(None),
            tested_key: Mutex::new(None),
            write_depth: AtomicU32::new(0),
            activated: AtomicBool::new(false),
            teardown_pending: AtomicBool::new(false),
            tearing_down: AtomicBool::new(false),
            faulted: crate::diagnostics::FaultState::new(false),
            generation: Arc::new(AtomicU64::new(0)),
            session: Arc::new(Mutex::new(Session::new(None))),
            passed_replay: Mutex::new(None),
            leftovers: Mutex::new(Vec::new()),
            remembered_mode: Mutex::new(None),
            requested_mode: Mutex::new(None),
            publishing_mode: AtomicBool::new(false),
            mode_cookies: Mutex::new(Vec::new()),
            update_window: Mutex::new(None),
            candidate_list: Mutex::new(None),
            language_bar: Mutex::new(None),
            thread_mgr: Mutex::new(None),
            thread_mgr_event_sink_cookie: Mutex::new(None),
            thread_focus_sink_cookie: Mutex::new(None),
            keystroke_mgr: Mutex::new(None),
            keystroke_client_id: Mutex::new(None),
            display_attribute_atom: Mutex::new(None),
            secure_mode: AtomicBool::new(false),
            _module: ModuleLease::new(),
        }
    }
}

impl Drop for TextService {
    /// 最后一个 COM 持有者释放服务时执行可重入安全的内部拆卸。
    fn drop(&mut self) {
        self.deactivate_internal();
    }
}

#[cfg(test)]
mod tests {
    mod end_to_end;
    pub(super) mod trace;

    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn poisoned_state_is_contained_at_com_boundary_and_drop_is_safe() {
        let service = windows_core::ComObject::new(TextService::new());
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _lock = service.tested_key.lock().unwrap();
            panic!("injected poisoned input cache");
        }));
        let keys: ITfKeyEventSink = service.to_interface();
        assert!(unsafe { keys.OnSetFocus(true) }.is_err());
        assert!(service.faulted.load(Ordering::Acquire));
        assert!(
            !unsafe { keys.OnTestKeyDown(None, WPARAM(65), LPARAM(0)) }
                .unwrap()
                .as_bool()
        );
        let processor: ITfTextInputProcessor = service.to_interface();
        unsafe {
            processor.Deactivate().unwrap();
            processor.Deactivate().unwrap();
        }
        // Dropping all COM references also exercises no-panic teardown.
    }

    #[test]
    fn reentrant_state_access_fails_without_waiting() {
        let service = TextService::new();
        let guard = service.tested_key.lock().unwrap();
        assert_eq!(
            service.lock(&service.tested_key).err().unwrap().code(),
            boundary::E_PENDING
        );
        assert!(!service.faulted.load(Ordering::Acquire));
        drop(guard);
        assert!(service.lock(&service.tested_key).is_ok());
    }

    #[test]
    fn teardown_busy_state_is_retained_until_retry() {
        let service = TextService::new();
        service.activated.store(true, Ordering::Release);
        let guard = service.tested_key.lock().unwrap();
        service.deactivate_internal();
        assert!(service.teardown_pending.load(Ordering::Acquire));
        assert!(!service.activated.load(Ordering::Acquire));
        assert!(!service.faulted.load(Ordering::Acquire));
        drop(guard);
        service.deactivate_internal();
        assert!(!service.teardown_pending.load(Ordering::Acquire));
    }
}
