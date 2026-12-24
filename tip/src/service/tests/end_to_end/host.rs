//! 用于端到端测试的真实 TSF 宿主实现（`ITextStoreACP`），允许测试代码精确控制编辑锁的批准时机。

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use windows_core::{ComObject, IUnknown, Interface, Ref, Result, implement};

use crate::bindings::*;

const VIEW: TsViewCookie = TsViewCookie(1);

/// 控制测试宿主如何响应 TSF 的 `RequestLock` 编辑锁请求。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Editing {
    Allowed,
    /// 拒绝同步写锁，将异步写锁请求挂起，直到测试调用 [`TextStore::grant`] 时再批准。
    Postponed,
    /// 拒绝所有读/写锁请求，直接返回 `E_FAIL`。
    Refused,
}

/// 模拟失败的宿主读取操作。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FailingRead {
    Selection,
    Attributes,
}

/// 模拟单个输入框的文本存储与选区状态。
#[implement(ITextStoreACP, ITfContextOwnerCompositionSink)]
pub struct TextStore {
    text: RefCell<Vec<u16>>,
    selection: Cell<(i32, i32)>,
    sink: RefCell<Option<ITextStoreACPSink>>,
    editing: Cell<Editing>,
    /// 模拟密码框（向 TSF 返回 `IS_PASSWORD`）。
    scope: Cell<Option<InputScopeManual>>,
    /// 下一次 `GetInputScopes` 是否失败。
    fails_scope: Rc<Cell<bool>>,
    failing_read: Cell<Option<FailingRead>>,
    /// 标记 TSF 已请求 InputScope，待 `RetrieveRequestedAttrs` 取走。
    is_scope_requested: Cell<bool>,
    text_refusals: Cell<u32>,
    selection_refusals: Cell<u32>,
    /// 下次 `SetSelection` 时触发的一次性回调，用于模拟宿主重入。
    on_selection: RefCell<Option<Box<dyn FnOnce()>>>,
    lock: Cell<u32>,
    /// 记录缺少所需锁权限的访问（实际锁标志, 需要锁标志）。
    pub(super) invalid_access: Cell<Option<(u32, u32)>>,
    /// 跟踪宿主侧 composition 生命周期的配对状态。
    pub(super) composition: super::Lifecycle<()>,
    /// 剩余需要拒绝 `OnStartComposition` 的次数。
    pub(super) start_refusals: Cell<u32>,
    /// `GetTextExt` 返回矩形的顶部纵坐标，用于模拟视图滚动。
    pub(super) top: Cell<i32>,
    /// 下次 `GetTextExt` 时触发的一次性回调，用于模拟取样期间重入布局变化。
    pub(super) on_rect: RefCell<Option<Box<dyn FnOnce()>>>,
    postponed: Cell<u32>,
    /// 记录最近一次进入 composition 时文档中已有的文本内容。
    text_before_composition: RefCell<Option<String>>,
}

impl TextStore {
    pub fn new() -> ComObject<Self> {
        ComObject::new(Self {
            text: RefCell::default(),
            selection: Cell::default(),
            sink: RefCell::default(),
            editing: Cell::new(Editing::Allowed),
            scope: Cell::new(None),
            fails_scope: Rc::default(),
            failing_read: Cell::default(),
            is_scope_requested: Cell::new(false),
            text_refusals: Cell::new(0),
            selection_refusals: Cell::new(0),
            on_selection: RefCell::default(),
            lock: Cell::new(0),
            invalid_access: Cell::default(),
            composition: super::Lifecycle::default(),
            start_refusals: Cell::default(),
            top: Cell::default(),
            on_rect: RefCell::default(),
            postponed: Cell::new(0),
            text_before_composition: RefCell::default(),
        })
    }

    pub fn text(&self) -> String {
        String::from_utf16_lossy(&self.text.borrow())
    }

    pub fn text_before_composition(&self) -> Option<String> {
        self.text_before_composition.borrow().clone()
    }

    pub fn set_editing(&self, editing: Editing) {
        self.editing.set(editing);
        if editing == Editing::Allowed {
            self.grant();
        }
    }

    /// 是否存在挂起且尚未授锁的异步读写请求。
    pub fn write_pending(&self) -> bool {
        self.postponed.get() & TS_LF_READWRITE == TS_LF_READWRITE
    }

    /// 批准并执行此前挂起的异步编辑锁请求。
    pub fn grant(&self) {
        let flags = self.postponed.take();
        if flags != 0 {
            let _ = self.run_locked(flags);
        }
    }

    /// 模拟宿主应用自身在当前插入点直接输入文本，并向 TSF 发送文本与选区变更通知。
    pub fn type_natively(&self, text: &str) {
        let (start, end) = self.selection.get();
        let change = self.replace(start, end, text.encode_utf16().collect());
        self.selection.set((change.acpNewEnd, change.acpNewEnd));
        if let Some(sink) = self.sink() {
            let _ = unsafe { sink.OnTextChange(0, &change) };
            let _ = unsafe { sink.OnSelectionChange() };
        }
    }

    pub fn move_caret(&self, position: i32) {
        self.selection.set((position, position));
        if let Some(sink) = self.sink() {
            let _ = unsafe { sink.OnSelectionChange() };
        }
    }

    pub fn select_all(&self) {
        self.selection.set((0, self.end()));
        if let Some(sink) = self.sink() {
            let _ = unsafe { sink.OnSelectionChange() };
        }
    }

    /// 让接下来 `times` 次文本写入失败。
    pub fn refuse_text(&self, times: u32) {
        self.text_refusals.set(times);
    }

    /// 让接下来 `times` 次选区更新失败。
    pub fn refuse_selection(&self, times: u32) {
        self.selection_refusals.set(times);
    }

    pub fn on_next_selection(&self, action: impl FnOnce() + 'static) {
        *self.on_selection.borrow_mut() = Some(Box::new(action));
    }

    pub fn set_password(&self, is_password: bool) {
        self.scope.set(is_password.then_some(IS_PASSWORD));
    }

    pub fn set_private(&self, is_private: bool) {
        self.scope.set(is_private.then_some(IS_PRIVATE));
    }

    /// 指定持续失败的读取操作，`None` 表示恢复正常。
    pub fn set_failing_read(&self, read: Option<FailingRead>) {
        self.failing_read.set(read);
    }

    fn check_read(&self, read: FailingRead) -> Result<()> {
        if self.failing_read.get() == Some(read) {
            return fail(E_FAIL.0);
        }
        Ok(())
    }

    /// 让下一次 `GetInputScopes` 失败。
    pub fn refuse_scope(&self) {
        self.fails_scope.set(true);
    }

    /// 在光标不动的情况下将输入框变为密码框，并通知 TSF。
    pub fn turn_into_password(&self) {
        self.set_password(true);
        if let Some(sink) = self.sink() {
            let _ = unsafe { sink.OnAttrsChange(0, self.end(), 1, &GUID_PROP_INPUTSCOPE) };
        }
    }

    fn request_scope(&self, count: u32, attributes: *const TS_ATTRID) {
        let is_scope = |index| unsafe { *attributes.add(index as usize) } == GUID_PROP_INPUTSCOPE;
        self.is_scope_requested
            .set(self.scope.get().is_some() && !attributes.is_null() && (0..count).any(is_scope));
    }

    fn sink(&self) -> Option<ITextStoreACPSink> {
        self.sink.borrow().clone()
    }

    fn run_locked(&self, flags: u32) -> windows_core::HRESULT {
        let Some(sink) = self.sink() else {
            return E_FAIL;
        };
        self.lock.set(flags);
        let result = unsafe { sink.OnLockGranted(flags) };
        self.lock.set(0);
        result
    }

    fn replace(&self, start: i32, end: i32, new: Vec<u16>) -> TS_TEXTCHANGE {
        let length = new.len() as i32;
        self.text
            .borrow_mut()
            .splice(start as usize..end as usize, new);
        TS_TEXTCHANGE {
            acpStart: start,
            acpOldEnd: end,
            acpNewEnd: start + length,
        }
    }

    fn check_lock(&self, needed: u32) -> Result<()> {
        if self.lock.get() & needed == needed {
            Ok(())
        } else {
            self.invalid_access.set(Some((self.lock.get(), needed)));
            fail(TS_E_NOLOCK)
        }
    }

    fn end(&self) -> i32 {
        self.text.borrow().len() as i32
    }
}

fn refuse(refusals: &Cell<u32>) -> Result<()> {
    match refusals.get().checked_sub(1) {
        Some(left) => {
            refusals.set(left);
            fail(E_FAIL.0)
        }
        None => Ok(()),
    }
}

fn fail<Value>(code: i32) -> Result<Value> {
    Err(windows_core::HRESULT(code).into())
}

/// SAFETY: 当 `length > 0` 时，`text` 必须指向至少包含 `length` 个有效 UTF-16 code unit 的内存区域。
unsafe fn read(text: *const u16, length: u32) -> Vec<u16> {
    if length == 0 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(text, length as usize) }.to_vec()
}

impl ITfContextOwnerCompositionSink_Impl for TextStore_Impl {
    fn OnStartComposition(&self, _: Ref<'_, ITfCompositionView>) -> Result<windows_core::BOOL> {
        if refuse(&self.start_refusals).is_err() {
            return Ok(false.into());
        }
        self.composition.begin(());
        *self.text_before_composition.borrow_mut() = Some(self.text());
        Ok(true.into())
    }

    fn OnUpdateComposition(
        &self,
        _: Ref<'_, ITfCompositionView>,
        _: Ref<'_, ITfRange>,
    ) -> Result<()> {
        self.composition.update(());
        Ok(())
    }

    fn OnEndComposition(&self, _: Ref<'_, ITfCompositionView>) -> Result<()> {
        self.composition.end(());
        Ok(())
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl ITextStoreACP_Impl for TextStore_Impl {
    fn AdviseSink(
        &self,
        _: *const windows_core::GUID,
        sink: Ref<'_, IUnknown>,
        _: u32,
    ) -> Result<()> {
        *self.sink.borrow_mut() = Some(sink.ok()?.cast()?);
        Ok(())
    }

    fn UnadviseSink(&self, _: Ref<'_, IUnknown>) -> Result<()> {
        self.sink.take();
        Ok(())
    }

    fn RequestLock(&self, flags: u32) -> Result<windows_core::HRESULT> {
        if self.editing.get() == Editing::Refused {
            return fail(E_FAIL.0);
        }
        let is_sync = flags & TS_LF_SYNC != 0;
        let writes = flags & TS_LF_READWRITE == TS_LF_READWRITE;
        let is_postponed = writes && self.editing.get() == Editing::Postponed;
        if self.lock.get() != 0 || is_postponed {
            if is_sync {
                return Ok(windows_core::HRESULT(TS_E_SYNCHRONOUS));
            }
            self.postponed.set(self.postponed.get() | flags);
            return Ok(windows_core::HRESULT(TS_S_ASYNC));
        }
        Ok(self.run_locked(flags))
    }

    fn GetStatus(&self) -> Result<TS_STATUS> {
        Ok(TS_STATUS::default())
    }

    fn QueryInsert(
        &self,
        start: i32,
        end: i32,
        _: u32,
        result_start: *mut i32,
        result_end: *mut i32,
    ) -> Result<()> {
        unsafe {
            *result_start = start;
            *result_end = end;
        }
        Ok(())
    }

    fn GetSelection(
        &self,
        _: u32,
        _: u32,
        selection: *mut TS_SELECTION_ACP,
        fetched: *mut u32,
    ) -> Result<()> {
        self.check_read(FailingRead::Selection)?;
        self.check_lock(TS_LF_READ)?;
        let (start, end) = self.selection.get();
        unsafe {
            *selection = TS_SELECTION_ACP {
                acpStart: start,
                acpEnd: end,
                ..Default::default()
            };
            *fetched = 1;
        }
        Ok(())
    }

    fn SetSelection(&self, _: u32, selection: *const TS_SELECTION_ACP) -> Result<()> {
        self.check_lock(TS_LF_READWRITE)?;
        refuse(&self.selection_refusals)?;
        let action = self.on_selection.take();
        if let Some(action) = action {
            action();
        }
        let selection = unsafe { &*selection };
        self.selection.set((selection.acpStart, selection.acpEnd));
        Ok(())
    }

    fn GetText(
        &self,
        start: i32,
        end: i32,
        plain: *mut u16,
        plain_capacity: u32,
        plain_length: *mut u32,
        runs: *mut TS_RUNINFO,
        run_capacity: u32,
        run_count: *mut u32,
        next: *mut i32,
    ) -> Result<()> {
        self.check_lock(TS_LF_READ)?;
        let end = if end < 0 { self.end() } else { end };
        if start < 0 || end > self.end() || start > end {
            return fail(TS_E_INVALIDPOS);
        }
        let mut length = (end - start) as u32;
        if plain_capacity > 0 {
            length = length.min(plain_capacity);
        }
        unsafe {
            if plain_capacity > 0 {
                let text = self.text.borrow();
                plain.copy_from_nonoverlapping(text[start as usize..].as_ptr(), length as usize);
            }
            *plain_length = if plain_capacity > 0 { length } else { 0 };
            *run_count = 0;
            if run_capacity > 0 && length > 0 {
                *runs = TS_RUNINFO {
                    uCount: length,
                    ..Default::default()
                };
                *run_count = 1;
            }
            *next = start + length as i32;
        }
        Ok(())
    }

    fn SetText(
        &self,
        _: u32,
        start: i32,
        end: i32,
        text: *const u16,
        length: u32,
    ) -> Result<TS_TEXTCHANGE> {
        self.check_lock(TS_LF_READWRITE)?;
        refuse(&self.text_refusals)?;
        if start < 0 || end > self.end() || start > end {
            return fail(TS_E_INVALIDPOS);
        }
        let change = self.replace(start, end, unsafe { read(text, length) });
        self.selection.set((change.acpNewEnd, change.acpNewEnd));
        Ok(change)
    }

    fn InsertTextAtSelection(
        &self,
        flags: u32,
        text: *const u16,
        length: u32,
        result_start: *mut i32,
        result_end: *mut i32,
        change: *mut TS_TEXTCHANGE,
    ) -> Result<()> {
        self.check_lock(TS_LF_READ)?;
        let (start, end) = self.selection.get();
        let mut range = (start, end);
        if flags & TS_IAS_QUERYONLY == 0 {
            self.check_lock(TS_LF_READWRITE)?;
            let made = self.replace(start, end, unsafe { read(text, length) });
            range = (made.acpStart, made.acpNewEnd);
            self.selection.set(range);
            if !change.is_null() {
                unsafe { *change = made };
            }
        }
        unsafe {
            if !result_start.is_null() {
                *result_start = range.0;
            }
            if !result_end.is_null() {
                *result_end = range.1;
            }
        }
        Ok(())
    }

    fn GetEndACP(&self) -> Result<i32> {
        self.check_lock(TS_LF_READ)?;
        Ok(self.end())
    }

    fn GetActiveView(&self) -> Result<TsViewCookie> {
        Ok(VIEW)
    }

    fn GetTextExt(
        &self,
        _: TsViewCookie,
        start: i32,
        end: i32,
        rect: *mut RECT,
        clipped: *mut windows_core::BOOL,
    ) -> Result<()> {
        const WIDTH: i32 = 10;
        const HEIGHT: i32 = 20;
        self.check_lock(TS_LF_READ)?;
        unsafe {
            *rect = RECT {
                left: start * WIDTH,
                top: self.top.get(),
                right: end * WIDTH,
                bottom: self.top.get() + HEIGHT,
            };
            *clipped = false.into();
        }
        let callback = self.on_rect.take();
        if let Some(callback) = callback {
            callback();
        }
        Ok(())
    }

    fn GetScreenExt(&self, _: TsViewCookie) -> Result<RECT> {
        Ok(RECT::default())
    }

    fn GetWnd(&self, _: TsViewCookie) -> Result<HWND> {
        Ok(HWND::default())
    }

    fn GetACPFromPoint(&self, _: TsViewCookie, _: *const POINT, _: u32) -> Result<i32> {
        Err(E_NOTIMPL.into())
    }

    fn GetFormattedText(&self, _: i32, _: i32) -> Result<IDataObject> {
        Err(E_NOTIMPL.into())
    }

    fn GetEmbedded(
        &self,
        _: i32,
        _: *const windows_core::GUID,
        _: *const windows_core::GUID,
        _: *mut *mut core::ffi::c_void,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryInsertEmbedded(
        &self,
        _: *const windows_core::GUID,
        _: *const FORMATETC,
    ) -> Result<windows_core::BOOL> {
        Ok(false.into())
    }

    fn InsertEmbedded(
        &self,
        _: u32,
        _: i32,
        _: i32,
        _: Ref<'_, IDataObject>,
    ) -> Result<TS_TEXTCHANGE> {
        Err(E_NOTIMPL.into())
    }

    fn InsertEmbeddedAtSelection(
        &self,
        _: u32,
        _: Ref<'_, IDataObject>,
        _: *mut i32,
        _: *mut i32,
        _: *mut TS_TEXTCHANGE,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn RequestSupportedAttrs(&self, _: u32, count: u32, attrs: *const TS_ATTRID) -> Result<()> {
        self.request_scope(count, attrs);
        Ok(())
    }

    fn RequestAttrsAtPosition(
        &self,
        _: i32,
        count: u32,
        attrs: *const TS_ATTRID,
        _: u32,
    ) -> Result<()> {
        self.request_scope(count, attrs);
        Ok(())
    }

    fn RequestAttrsTransitioningAtPosition(
        &self,
        _: i32,
        _: u32,
        _: *const TS_ATTRID,
        _: u32,
    ) -> Result<()> {
        Ok(())
    }

    fn FindNextAttrTransition(
        &self,
        _: i32,
        halt: i32,
        _: u32,
        _: *const TS_ATTRID,
        _: u32,
        next: *mut i32,
        found: *mut windows_core::BOOL,
        offset: *mut i32,
    ) -> Result<()> {
        unsafe {
            *next = halt;
            *found = false.into();
            *offset = 0;
        }
        Ok(())
    }

    fn RetrieveRequestedAttrs(
        &self,
        count: u32,
        attr: *mut TS_ATTRVAL,
        fetched: *mut u32,
    ) -> Result<()> {
        self.check_read(FailingRead::Attributes)?;
        if count > 0
            && self.is_scope_requested.take()
            && let Some(scope) = self.scope.get()
        {
            let scope: IUnknown = Scope {
                scope,
                fails: self.fails_scope.clone(),
            }
            .into();
            unsafe {
                let mut value = TS_ATTRVAL {
                    idAttr: GUID_PROP_INPUTSCOPE,
                    ..Default::default()
                };
                let inner = &mut *value.varValue.Anonymous.Anonymous;
                inner.vt = VARTYPE(VT_UNKNOWN as u16);
                inner.Anonymous.punkVal = std::mem::ManuallyDrop::new(Some(scope));
                attr.write(value);
                *fetched = 1;
            }
            return Ok(());
        }
        unsafe { *fetched = 0 };
        Ok(())
    }
}

#[implement(ITfInputScope)]
struct Scope {
    scope: InputScopeManual,
    fails: Rc<Cell<bool>>,
}

impl ITfInputScope_Impl for Scope_Impl {
    fn GetInputScopes(&self, scopes: *mut *mut InputScopeManual, count: *mut u32) -> Result<()> {
        if self.fails.take() {
            return fail(E_FAIL.0);
        }
        unsafe {
            *scopes = CoTaskMemAlloc(size_of::<InputScopeManual>()).cast();
            if (*scopes).is_null() {
                return fail(E_FAIL.0);
            }
            **scopes = self.scope;
            *count = 1;
        }
        Ok(())
    }
}
