//! 在 TSF 读编辑会话中检查当前选区的输入范围，并将密码字段状态保存在文档上下文中。
use super::*;
use crate::bindings::{
    CoTaskMemFree, E_NOTIMPL, GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED,
    GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_ALPHANUMERIC_PIN_SET, IS_NUMERIC_PASSWORD,
    IS_NUMERIC_PIN, IS_PASSWORD, IS_PRIVATE, ITfCompartmentMgr, InputScopeManual,
    TF_DEFAULT_SELECTION, VariantClear,
};

/// 宿主未提供、尚未准备好或暂时无法读取 InputScope。
pub(super) const UNAVAILABLE: u8 = 0;
/// 已探测为普通文本字段。
const NORMAL: u8 = 1;
/// 已探测为密码或数字密码字段。
const SECURE: u8 = 2;
/// 已探测为要求不记录输入内容的字段，例如浏览器无痕窗口中的输入框。
const PRIVATE: u8 = 3;
/// 输入范围数组超过此上限时视为无效的宿主返回值。
const MAX_INPUT_SCOPES: u32 = 64;

#[derive(Default)]
/// 合并同一上下文的密码字段探测，并使已被替代的回调失效。
pub(super) struct SecureProbeSchedule {
    /// 单调递增的本地序号；回绕不影响当前待处理 ticket 的判等。
    serial: u64,
    /// 唯一有效的待处理探测 ticket ，以及它是否已提交给 TSF。
    pending: Option<(u64, bool)>,
}

impl SecureProbeSchedule {
    /// 将探测排入 TIP 消息窗口；已有请求尚未执行时合并本次请求。
    fn queue(&mut self) -> Option<u64> {
        if self.pending.is_some() {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        self.pending = Some((self.serial, false));
        Some(self.serial)
    }

    /// 取得尚未提交给 TSF 的 ticket ，并阻止同一请求被重复提交。
    fn submit(&mut self) -> Option<u64> {
        let (ticket, submitted) = self.pending.as_mut()?;
        if *submitted {
            return None;
        }
        *submitted = true;
        Some(*ticket)
    }

    /// 为同步探测分配新 ticket，并作废尚未执行的排队请求。
    fn supersede(&mut self) -> u64 {
        self.serial = self.serial.wrapping_add(1);
        self.pending = Some((self.serial, true));
        self.serial
    }

    /// 仅消费当前 ticket ，防止迟到的旧会话清除新请求。
    fn take(&mut self, ticket: u64) -> bool {
        if self.pending.is_some_and(|pending| pending.0 == ticket) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}

struct ScopeBuffer(*mut InputScopeManual);

/// 释放 `GetInputScopes` 通过 COM 分配器返回的数组。
impl Drop for ScopeBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }
}

/// 在调用方提供的 TSF 编辑 cookie 下取得默认选区，并接管返回的 COM 引用。
fn selected_range(context: &ITfContext, ec: TfEditCookie) -> Result<Option<ITfRange>> {
    let mut selection = TF_SELECTION {
        range: std::mem::ManuallyDrop::new(None),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_NONE,
            fInterimChar: BOOL(0),
        },
    };
    let mut fetched = 0;
    let result =
        unsafe { context.GetSelection(ec, TF_DEFAULT_SELECTION, 1, &mut selection, &mut fetched) };
    let range = unsafe { std::mem::ManuallyDrop::take(&mut selection.range) };
    result.ok()?;
    Ok((fetched == 1).then_some(range).flatten())
}

/// 从 `VARIANT` 中克隆 `IUnknown` 引用；由调用方清理原 `VARIANT`。
fn input_scope_unknown(value: &mut VARIANT) -> Option<IUnknown> {
    unsafe {
        let inner = &*value.Anonymous.Anonymous;
        if inner.vt != VARTYPE(VT_UNKNOWN as u16) {
            return None;
        }
        // Keep our own COM reference and let VariantClear release the one
        // owned by the VARIANT; never mutate an active union member by hand.
        (*inner.Anonymous.punkVal).clone()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecureFieldState {
    Unavailable,
    Normal,
    Secure,
    Private,
}

impl SecureFieldState {
    fn stored(self) -> u8 {
        match self {
            Self::Unavailable => UNAVAILABLE,
            Self::Normal => NORMAL,
            Self::Secure => SECURE,
            Self::Private => PRIVATE,
        }
    }
}

/// 读取当前选区的应用输入范围属性。
///
/// 查询以选区 range 实际所属的 context 为准。无法读取选区，或宿主提供了 `ITfInputScope`
/// 但读取失败时返回错误，此时不能当作普通输入框处理。
///
/// 读取属性失败时返回 `None`：宿主未提供 InputScope 时 `GetValue` 同样返回 `E_FAIL`，两者无法区分。
fn query_secure_field(context: &ITfContext, ec: TfEditCookie) -> Result<Option<SecureFieldState>> {
    let Some(range) = selected_range(context, ec)? else {
        return Ok(None);
    };
    let Ok(property_context) = (unsafe { range.GetContext() }) else {
        return Ok(None);
    };
    let Ok(property): Result<ITfReadOnlyProperty> =
        (unsafe { property_context.GetAppProperty(&GUID_PROP_INPUTSCOPE) })
    else {
        return Ok(None);
    };
    let Ok(mut value) = (unsafe { property.GetValue(ec, &range) }) else {
        return Ok(None);
    };
    let unknown = input_scope_unknown(&mut value);
    unsafe {
        let _ = VariantClear(&mut value);
    }
    let Some(unknown) = unknown else {
        return Ok(Some(SecureFieldState::Unavailable));
    };
    let Ok(input_scope) = unknown.cast::<ITfInputScope>() else {
        return Ok(Some(SecureFieldState::Unavailable));
    };
    let mut scopes = std::ptr::null_mut();
    let mut count = 0;
    match unsafe { input_scope.GetInputScopes(&mut scopes, &mut count) }.ok() {
        Err(error) if error.code() == E_NOTIMPL => return Ok(Some(SecureFieldState::Unavailable)),
        result => result?,
    }
    let scopes = ScopeBuffer(scopes);
    if count > MAX_INPUT_SCOPES || (count != 0 && scopes.0.is_null()) {
        return Ok(Some(SecureFieldState::Unavailable));
    }
    let values = if count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(scopes.0, count as usize) }
    };
    Ok(Some(if values.iter().copied().any(is_password_scope) {
        SecureFieldState::Secure
    } else if values.contains(&IS_PRIVATE) {
        SecureFieldState::Private
    } else {
        SecureFieldState::Normal
    }))
}

/// 仅密码和 PIN 范围默认使用直通模式；隐私范围不改变输入模式。
fn is_password_scope(scope: InputScopeManual) -> bool {
    matches!(
        scope,
        IS_PASSWORD
            | IS_NUMERIC_PASSWORD
            | IS_NUMERIC_PIN
            | IS_ALPHANUMERIC_PIN
            | IS_ALPHANUMERIC_PIN_SET
    )
}

/// 读取 context 级 TSF compartment 的布尔值；缺失和格式异常按未设置处理。
fn context_compartment_flag(context: &ITfContext, guid: &GUID) -> bool {
    let Ok(compartments) = context.cast::<ITfCompartmentMgr>() else {
        return false;
    };
    let Ok(compartment) = (unsafe { compartments.GetCompartment(guid) }) else {
        return false;
    };
    let Ok(mut value) = (unsafe { compartment.GetValue() }) else {
        return false;
    };
    let enabled = unsafe {
        let inner = &*value.Anonymous.Anonymous;
        inner.vt == VARTYPE(VT_I4 as u16) && inner.Anonymous.lVal != 0
    };
    unsafe {
        let _ = VariantClear(&mut value);
    }
    enabled
}

/// 宿主明确要求该 context 不接受键盘 TIP 时始终直通。
fn context_rejects_tip(context: &ITfContext) -> bool {
    context_compartment_flag(context, &GUID_COMPARTMENT_KEYBOARD_DISABLED)
        || context_compartment_flag(context, &GUID_COMPARTMENT_EMPTYCONTEXT)
}

#[implement(ITfEditSession)]
/// 在 TSF 读会话中探测密码字段；回调只对创建时的 ticket 和上下文代次生效。
struct SecureFieldProbe {
    /// 由 `_owner` 保活的文本服务对象地址。
    service: *const TextService,
    /// 探测目标；回调前后均以该上下文状态核验存活和代次。
    state: Arc<ContextState>,
    /// 本探测在调度器中的唯一 ticket 。
    ticket: u64,
    /// 请求时的 [`ContextState::visit`]，防止旧焦点探测写回新状态。
    visit: u64,
    /// 保持服务对象和 COM 模块在 TSF 回调期间存活。
    _owner: IUnknown,
    _module: ModuleLease,
}

impl Drop for SecureFieldProbe {
    /// 若 TSF 丢弃会话而未执行，撤销仍属于本探测的待处理 ticket 。
    fn drop(&mut self) {
        if let Ok(mut schedule) = self.state.secure_probe.try_lock() {
            schedule.take(self.ticket);
        }
    }
}

impl ITfEditSession_Impl for SecureFieldProbe_Impl {
    /// 消费有效探测请求，在 TSF 提供的读 cookie 下查询输入范围并更新状态。
    fn DoEditSession(&self, ec: TfEditCookie) -> Result<()> {
        boundary::guard(None, || {
            #[cfg(test)]
            let _scope = super::tests::trace::ReadScope::enter(false);
            let requested = self
                .state
                .secure_probe
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .take(self.ticket);
            if !requested || !self.state.is_same_visit(self.visit) {
                return Ok(());
            }
            let service = unsafe { &*self.service };
            service.read_secure_field(&self.state, ec);
            Ok(())
        })
    }
}

impl TextService {
    /// 将密码字段探测投递到 TIP 消息窗口。
    ///
    /// `TF_ES_ASYNCDONTCARE` 仍允许 TSF 当场执行编辑会话，因此不能直接从
    /// `OnPushContext`、`OnSetFocus` 或 `OnEndEdit` 等宿主回调中调用
    /// `RequestEditSession`。先经过窗口消息队列，保证读取应用属性时原回调已经返回。
    pub(super) fn queue_secure_field_probe(&self, state: &Arc<ContextState>) -> Result<()> {
        if !self.activated.load(Ordering::Acquire) || !state.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(ticket) = self.lock(&state.secure_probe)?.queue() else {
            return Ok(());
        };
        if !self.wake() {
            self.lock(&state.secure_probe)?.take(ticket);
        }
        Ok(())
    }

    /// 在 TIP 自有窗口消息中把已排队的探测提交给 TSF。
    pub(super) fn dispatch_secure_field_probes(&self, owner: &IUnknown) -> Result<()> {
        let states = self.lock(&self.contexts)?.clone();
        for state in states {
            if !state.alive.load(Ordering::Acquire) {
                continue;
            }
            let Some(ticket) = self.lock(&state.secure_probe)?.submit() else {
                continue;
            };
            self.request_probe(&state, ticket, TF_ES_ASYNCDONTCARE, owner)?;
        }
        Ok(())
    }

    fn request_probe(
        &self,
        state: &Arc<ContextState>,
        ticket: u64,
        timing: u32,
        owner: &IUnknown,
    ) -> Result<()> {
        let Some(tid) = *self.lock(&self.keystroke_client_id)? else {
            return Ok(());
        };
        let probe: ITfEditSession = SecureFieldProbe {
            service: self,
            state: state.clone(),
            ticket,
            visit: state.visit.load(Ordering::Acquire),
            _owner: owner.clone(),
            _module: ModuleLease::new(),
        }
        .into();
        let result = unsafe {
            state
                .context
                .RequestEditSession(tid, &probe, timing | TF_ES_READ)
        }
        .and_then(|session| session.ok());
        if result.is_err() {
            self.lock(&state.secure_probe)?.take(ticket);
        }
        Ok(())
    }

    /// 在把按键交给 Rime 前确认当前输入框类型，结果过期时尝试同步探测一次。
    ///
    /// 返回 `false` 表示宿主暂不允许读取、无法排除密码框，按键应交还宿主处理；此时会先放弃未完成的输入。
    pub(super) fn confirm_field(
        &self,
        state: &Arc<ContextState>,
        owner: &IUnknown,
    ) -> Result<bool> {
        let is_stale = || state.secure_field_stale.load(Ordering::Acquire);
        if !is_stale() {
            return Ok(true);
        }
        let ticket = self.lock(&state.secure_probe)?.supersede();
        self.request_probe(state, ticket, TF_ES_SYNC, owner)?;
        if !is_stale() {
            return Ok(true);
        }
        self.queue_secure_field_probe(state)?;
        if self
            .lock(&self.session)?
            .policy()
            .allow_rime_in_secure_fields
        {
            return Ok(true);
        }
        let is_composing = self.lock(&state.composition)?.is_some();
        if is_composing || !self.lock(&self.session)?.is_settled() {
            // 待写入的内容也要放弃，否则之后会写进密码框
            self.leave(composition::Uncommitted::Discard)?;
            self.finish_leftovers(owner)?;
        }
        Ok(false)
    }

    /// 使用已有的 edit cookie 更新字段状态；读取失败时结果保持过期，由后续按键或写入重试。
    fn read_secure_field(&self, state: &ContextState, ec: TfEditCookie) {
        match query_secure_field(&state.context, ec) {
            Ok(Some(secure)) => {
                state.secure_field_known.store(true, Ordering::Release);
                self.set_secure_field(state, secure);
            }
            // 沿用本次聚焦期间已确认的结果，等待下一次失效通知再重新读取
            Ok(None) if state.secure_field_known.load(Ordering::Acquire) => {
                state.secure_field_stale.store(false, Ordering::Release);
            }
            Ok(None) => self.set_secure_field(state, SecureFieldState::Unavailable),
            Err(error) => crate::rpc_diagnostics::report("input-scope-read", None, error),
        }
    }

    /// 判断当前输入框是否允许写入 Rime 的输出，结果过期时用 `ec` 重新读取。
    ///
    /// 宿主延后批准 edit session 时，即使 TSF context 和光标未变，输入框也可能已变成密码框。
    /// 因密码框或探测失败而禁止写入时，调用方按 WeaselIpc 的 `Blur` 结束当前逻辑输入上下文。
    pub(super) fn accepts_output(&self, state: &ContextState, ec: TfEditCookie) -> Result<bool> {
        let is_stale = || state.secure_field_stale.load(Ordering::Acquire);
        if is_stale() {
            self.read_secure_field(state, ec);
        }
        let is_allowed = self
            .lock(&self.session)?
            .policy()
            .allow_rime_in_secure_fields;
        Ok(is_allowed || !(is_stale() || self.is_password_field(state)))
    }

    /// 判断当前是否处于密码框且用户未手动解除直通。
    fn is_password_field(&self, state: &ContextState) -> bool {
        self.secure_mode.load(Ordering::Acquire)
            || (state.secure_field.load(Ordering::Acquire) == SECURE
                && !state.secure_user_override.load(Ordering::Acquire))
    }

    /// 原子更新字段状态；只有状态实际变化时才通知更新窗口重新协调输入。
    fn set_secure_field(&self, state: &ContextState, secure: SecureFieldState) {
        state.secure_field_stale.store(false, Ordering::Release);
        let next = secure.stored();
        if state.secure_field.swap(next, Ordering::AcqRel) == next {
            return;
        }
        state.secure_user_override.store(false, Ordering::Release);
        self.wake();
    }

    /// 判断 Rime 是否不应从当前输入框学习用户词；探测结果过期时按隐私输入框处理。
    pub(super) fn is_private_field(&self, state: &ContextState) -> bool {
        self.secure_mode.load(Ordering::Acquire)
            || state.secure_field_stale.load(Ordering::Acquire)
            || matches!(state.secure_field.load(Ordering::Acquire), SECURE | PRIVATE)
    }

    /// 判断安全策略是否要求绕过 Rime。
    ///
    /// context 禁用 compartment 不受用户密码字段选项覆盖；InputScope 不可用
    /// 则不阻断输入，等待后续焦点或编辑通知重新探测。
    pub(super) fn should_bypass_secure_field(&self, state: &ContextState) -> Result<bool> {
        if context_rejects_tip(&state.context) {
            return Ok(true);
        }
        let allowed = self
            .lock(&self.session)?
            .policy()
            .allow_rime_in_secure_fields;
        Ok(!allowed && self.is_password_field(state))
    }

    /// 密码范围的默认直通允许用户解除；宿主禁用及全局安全模式不可解除。
    pub(super) fn can_override_secure_field(&self, state: &ContextState) -> bool {
        state.secure_field.load(Ordering::Acquire) == SECURE
            && !self.secure_mode.load(Ordering::Acquire)
            && !context_rejects_tip(&state.context)
    }

    /// 当焦点进入需要绕过输入法的安全字段时，退出当前的 composition 并收尾残留状态。
    pub(super) fn reconcile_secure_field(&self, owner: &IUnknown) -> Result<()> {
        let Some(state) = self.focused_state()? else {
            return Ok(());
        };
        let bypass = self.should_bypass_secure_field(&state)?;
        if !state.secure_bypass_active.swap(bypass, Ordering::AcqRel) && bypass {
            self.leave(composition::Uncommitted::Discard)?;
            self.finish_leftovers(owner)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// 旧探测会话的 `DoEditSession` 和 `Drop` 可能在新请求提交前后乱序到达，均不得消费新 ticket。
        #[test]
        fn late_probe_cannot_consume_a_new_ticket(
            serial in prop_oneof![Just(u64::MAX), any::<u64>()],
            steps in prop::collection::vec((any::<bool>(), any::<bool>(), any::<proptest::sample::Index>()), 2..40),
        ) {
            let mut probes = SecureProbeSchedule { serial, pending: None };
            let mut stale = Vec::new();
            for (submit, sync, index) in steps {
                let Some(ticket) = probes.queue() else {
                    return Err(TestCaseError::fail("旧请求仍占用队列"));
                };
                prop_assert_eq!(probes.queue(), None);
                if submit {
                    prop_assert_eq!(probes.submit(), Some(ticket));
                }
                let current = if sync {
                    stale.push(ticket);
                    probes.supersede()
                } else {
                    ticket
                };
                if !stale.is_empty() {
                    prop_assert!(!probes.take(stale[index.index(stale.len())]));
                }
                prop_assert_eq!(probes.submit(), (!submit && !sync).then_some(ticket));
                prop_assert_eq!(probes.submit(), None);
                prop_assert!(probes.take(current));
                prop_assert!(!probes.take(current));
                stale.push(current);
            }
        }
    }

    #[test]
    fn private_scope_does_not_request_password_mode() {
        assert!(!is_password_scope(crate::bindings::IS_PRIVATE));
        assert!(is_password_scope(IS_PASSWORD));
        assert!(is_password_scope(IS_NUMERIC_PIN));
    }
}
