//! 在 TSF 读编辑会话中检查当前选区的输入范围，并将密码字段状态保存在文档上下文中。
use super::*;
use crate::bindings::{
    CoTaskMemFree, E_NOTIMPL, GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED,
    GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_ALPHANUMERIC_PIN_SET, IS_NUMERIC_PASSWORD,
    IS_NUMERIC_PIN, IS_PASSWORD, IS_PRIVATE, ITfCompartmentMgr, InputScopeManual, VariantClear,
};

/// 宿主未提供、尚未准备好或暂时无法读取 InputScope。
pub(super) const UNAVAILABLE: u8 = 0;
/// 已探测为普通文本字段。
const NORMAL: u8 = 1;
/// 已探测为密码或数字密码字段。
const SECURE: u8 = 2;
/// 已探测为要求不记录输入内容的字段，例如浏览器无痕窗口中的输入框。
const PRIVATE: u8 = 3;
pub(super) const EXPIRED: u8 = 0;
/// 宿主明确通知曾读到类型的输入框改变了 InputScope；读取失败时不能沿用此前的结果。
const CHANGED: u8 = 1;
/// 正在读取；期间若再次过期，就不采用这次的结果。
const READING: u8 = 2;
const FRESH: u8 = 3;
/// 输入范围数组超过此上限时视为无效的宿主返回值。
const MAX_INPUT_SCOPES: u32 = 64;

#[derive(Default)]
/// 合并同一上下文的密码字段探测，并使已被替代的回调失效。
pub(super) struct SecureProbeSchedule {
    /// 单调递增的本地序号；回绕不影响当前待处理 ticket 的判等。
    serial: u64,
    pending: Pending,
}

type Ticket = Arc<u64>;

#[derive(Default)]
enum Pending {
    #[default]
    None,
    Queued(Ticket),
    /// ticket 由 edit session 持有，释放后 `Weak` 自动失效。
    Submitted(Weak<u64>),
}

impl SecureProbeSchedule {
    /// 将探测排入 TIP 消息窗口；已有请求尚未执行时合并本次请求。
    fn queue(&mut self) -> Option<Ticket> {
        let is_free = match &self.pending {
            Pending::None => true,
            Pending::Queued(_) => false,
            Pending::Submitted(ticket) => ticket.strong_count() == 0,
        };
        is_free.then(|| {
            let ticket = self.allocate();
            self.pending = Pending::Queued(ticket.clone());
            ticket
        })
    }

    fn allocate(&mut self) -> Ticket {
        self.serial = self.serial.wrapping_add(1);
        Arc::new(self.serial)
    }

    /// 取得尚未提交给 TSF 的 ticket ，并阻止同一请求被重复提交。
    fn submit(&mut self) -> Option<Ticket> {
        let Pending::Queued(ticket) = &self.pending else {
            return None;
        };
        let ticket = ticket.clone();
        self.pending = Pending::Submitted(Arc::downgrade(&ticket));
        Some(ticket)
    }

    /// 为同步探测分配新 ticket，并作废尚未执行的排队请求。
    fn supersede(&mut self) -> Ticket {
        let ticket = self.allocate();
        self.pending = Pending::Submitted(Arc::downgrade(&ticket));
        ticket
    }

    /// 仅消费当前 ticket ，防止迟到的旧会话清除新请求。
    fn take(&mut self, ticket: &Ticket) -> bool {
        let current = match &self.pending {
            Pending::None => return false,
            Pending::Queued(current) => Arc::as_ptr(current),
            Pending::Submitted(current) => current.as_ptr(),
        };
        let is_current = ptr::eq(current, Arc::as_ptr(ticket));
        if is_current {
            self.pending = Pending::None;
        }
        is_current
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

/// Rime 能否处理某次输入，见 [`TextService::decide`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Obsolete,
    Bypass,
    Unconfirmed,
    Allow { is_private: bool },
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
    let Some((range, _)) = selection(context, ec)? else {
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
    #[cfg(test)]
    let _ = super::tests::trace::read_compartment(guid);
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
pub(super) fn context_rejects_tip(context: &ITfContext) -> bool {
    context_compartment_flag(context, &GUID_COMPARTMENT_KEYBOARD_DISABLED)
        || context_compartment_flag(context, &GUID_COMPARTMENT_EMPTYCONTEXT)
}

#[implement(ITfEditSession, windows_core::imp::IWeakReferenceSource, Agile = false)]
/// 在 TSF 读会话中探测密码字段；回调只对创建时的 ticket 和上下文代次生效。
struct SecureFieldProbe {
    /// 由 `_owner` 保活的文本服务对象地址。
    service: *const TextService,
    /// 请求探测时的输入，防止旧焦点的探测写回新状态。
    visit: Visit,
    /// 本探测在调度器中的唯一 ticket 。
    ticket: Ticket,
    /// 保持服务对象和 COM 模块在 TSF 回调期间存活。
    _owner: IUnknown,
    _permit: edit_session::Permit,
    _module: ModuleLease,
}

boundary::no_weak_reference!(SecureFieldProbe_Impl);

impl ITfEditSession_Impl for SecureFieldProbe_Impl {
    /// 消费有效探测请求，在 TSF 提供的读 cookie 下查询输入范围并更新状态。
    fn DoEditSession(&self, ec: TfEditCookie) -> Result<()> {
        boundary::guard(None, || {
            #[cfg(test)]
            let _scope = super::tests::trace::ReadScope::enter(false);
            let requested = self
                .visit
                .state
                .secure_probe
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .take(&self.ticket);
            if !requested || !self.visit.is_same() {
                return Ok(());
            }
            let service = unsafe { &*self.service };
            service.read_secure_field(&self.visit.state, ec);
            Ok(())
        })
    }
}

impl ContextState {
    pub(super) fn expire_secure_field(&self) {
        let next = match self.secure_field_freshness.load(Ordering::Acquire) {
            CHANGED => return,
            // 正在进行的读取可能就是为了确认 InputScope 变更，不能丢掉这一要求
            READING if self.secure_field_known.load(Ordering::Acquire) => CHANGED,
            _ => EXPIRED,
        };
        self.secure_field_freshness.store(next, Ordering::Release);
    }

    /// InputScope 变更时清除用户对原密码框的覆盖选择。
    pub(super) fn secure_field_changed(&self) {
        self.secure_user_override.store(false, Ordering::Release);
        // 从未读到过类型时，读取失败与宿主未提供 InputScope 无法区分，不能因此一直不处理按键
        let next = if self.secure_field_known.load(Ordering::Acquire) {
            CHANGED
        } else {
            EXPIRED
        };
        self.secure_field_freshness.store(next, Ordering::Release);
    }

    pub(super) fn reset_secure_field(&self) {
        self.secure_user_override.store(false, Ordering::Release);
        self.secure_field_known.store(false, Ordering::Release);
        self.secure_field_freshness
            .store(EXPIRED, Ordering::Release);
    }

    pub(super) fn is_secure_field_stale(&self) -> bool {
        self.secure_field_freshness.load(Ordering::Acquire) != FRESH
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
            self.lock(&state.secure_probe)?.take(&ticket);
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
        ticket: Ticket,
        timing: u32,
        owner: &IUnknown,
    ) -> Result<()> {
        let Some(tid) = self.client_id()? else {
            return Ok(());
        };
        let purpose = if timing == TF_ES_SYNC {
            edit_session::Purpose::Urgent
        } else {
            edit_session::Purpose::Auxiliary
        };
        let Some(permit) = edit_session::Permit::acquire(&self.live_sessions, purpose) else {
            return Ok(());
        };
        let probe: ITfEditSession = SecureFieldProbe {
            service: self,
            visit: self.visit(state),
            ticket: ticket.clone(),
            _owner: owner.clone(),
            _permit: permit,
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
            // 宿主拒绝后仍可能持有 edit session，不能只依赖 `Weak` 失效
            self.lock(&state.secure_probe)?.take(&ticket);
        }
        Ok(())
    }

    /// 刷新已过期的输入框类型（先同步探测，失败则排队异步探测）。
    pub(super) fn refresh_secure_field(
        &self,
        state: &Arc<ContextState>,
        owner: &IUnknown,
    ) -> Result<()> {
        if !state.is_secure_field_stale() {
            return Ok(());
        }
        let ticket = self.lock(&state.secure_probe)?.supersede();
        self.request_probe(state, ticket, TF_ES_SYNC, owner)?;
        if state.is_secure_field_stale() {
            self.queue_secure_field_probe(state)?;
        }
        Ok(())
    }

    /// 仅根据当前本地状态判断 `visit` 能否交给 Rime（不可跨宿主调用缓存结果）。
    ///
    /// `is_rejected` 为刚由 [`context_rejects_tip`] 查得的结果。
    pub(super) fn decide(&self, visit: &Visit, is_rejected: bool) -> Result<Decision> {
        if !self.is_current(visit)? {
            return Ok(Decision::Obsolete);
        }
        if is_rejected {
            return Ok(Decision::Bypass);
        }
        let state = &visit.state;
        if !self.allows_secure_fields()? {
            if self.secure_mode.load(Ordering::Acquire) {
                return Ok(Decision::Bypass);
            }
            if state.is_secure_field_stale() {
                return Ok(Decision::Unconfirmed);
            }
            if self.is_password_field(state) {
                return Ok(Decision::Bypass);
            }
        }
        Ok(Decision::Allow {
            is_private: self.is_private_field(state),
        })
    }

    /// 同 [`Self::decide`]，探测结果过期时先用 `ec` 重新读取，再检查宿主是否禁用输入法。
    ///
    /// 宿主延后批准 edit session 时，即使 TSF context 和光标未变，输入框也可能已变成密码框。
    pub(super) fn decide_writing(&self, visit: &Visit, ec: TfEditCookie) -> Result<Decision> {
        if visit.state.is_secure_field_stale() && self.is_current(visit)? {
            self.read_secure_field(&visit.state, ec);
        }
        // 探测期间宿主可能禁用输入法，因此最后查询；若此时输入框类型又改变，则按尚未确认处理
        let is_rejected = context_rejects_tip(&visit.state.context);
        self.decide(visit, is_rejected)
    }

    /// 不把按键交给 Rime 时，放弃当前输入中未完成的内容，否则之后会写进密码框。
    pub(super) fn decline_input(
        &self,
        visit: &Visit,
        decision: Decision,
        owner: &IUnknown,
    ) -> Result<()> {
        match decision {
            Decision::Allow { .. } | Decision::Obsolete => Ok(()),
            Decision::Bypass => {
                self.set_bypass(visit, true, owner)?;
                self.refresh_language_bar()
            }
            Decision::Unconfirmed => {
                let is_composing = self.lock(&visit.state.composition)?.is_some();
                if is_composing || !self.lock(&self.session)?.is_settled() {
                    self.leave(visit, composition::Uncommitted::Discard)?;
                    self.finish_leftovers(owner)?;
                }
                Ok(())
            }
        }
    }

    fn allows_secure_fields(&self) -> Result<bool> {
        Ok(self
            .lock(&self.session)?
            .policy()
            .allow_rime_in_secure_fields)
    }

    /// 使用已有的 edit cookie 更新字段状态；读取失败时结果保持过期，由后续按键或写入重试。
    fn read_secure_field(&self, state: &ContextState, ec: TfEditCookie) {
        let freshness = &state.secure_field_freshness;
        let previous = freshness.swap(READING, Ordering::AcqRel);
        // 读取期间重入，由外层得出结果
        if previous == READING {
            return;
        }
        let queried = query_secure_field(&state.context, ec);
        // 读取期间焦点或 InputScope 变化过，结果可能已不适用于当前输入框
        if freshness.load(Ordering::Acquire) != READING {
            return;
        }
        match queried {
            Ok(Some(secure)) => {
                state.secure_field_known.store(true, Ordering::Release);
                self.set_secure_field(state, secure);
            }
            // 可能已变成密码框，等待下次读取
            Ok(None) if previous == CHANGED => freshness.store(CHANGED, Ordering::Release),
            // 沿用本次聚焦期间已确认的结果，等待下一次失效通知再重新读取
            Ok(None) if state.secure_field_known.load(Ordering::Acquire) => {
                freshness.store(FRESH, Ordering::Release);
            }
            Ok(None) => self.set_secure_field(state, SecureFieldState::Unavailable),
            Err(error) => {
                freshness.store(previous, Ordering::Release);
                crate::rpc_diagnostics::report("input-scope-read", None, error);
            }
        }
    }

    /// 判断当前是否处于密码框且用户未手动解除直通。
    fn is_password_field(&self, state: &ContextState) -> bool {
        self.secure_mode.load(Ordering::Acquire)
            || (state.secure_field.load(Ordering::Acquire) == SECURE
                && !state.secure_user_override.load(Ordering::Acquire))
    }

    /// 原子更新字段状态；只有状态实际变化时才通知更新窗口重新协调输入。
    fn set_secure_field(&self, state: &ContextState, secure: SecureFieldState) {
        state.secure_field_freshness.store(FRESH, Ordering::Release);
        let next = secure.stored();
        if state.secure_field.swap(next, Ordering::AcqRel) == next {
            return;
        }
        state.secure_user_override.store(false, Ordering::Release);
        self.wake();
    }

    /// 判断 Rime 是否不应从当前输入框学习用户词；探测结果过期时按隐私输入框处理。
    fn is_private_field(&self, state: &ContextState) -> bool {
        self.secure_mode.load(Ordering::Acquire)
            || state.is_secure_field_stale()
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
        Ok(self.is_password_field(state) && !self.allows_secure_fields()?)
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
        let visit = self.visit(&state);
        let bypass = self.should_bypass_secure_field(&state)?;
        self.set_bypass(&visit, bypass, owner)
    }

    fn set_bypass(&self, visit: &Visit, bypass: bool, owner: &IUnknown) -> Result<()> {
        if visit.is_same()
            && !visit
                .state
                .secure_bypass_active
                .swap(bypass, Ordering::AcqRel)
            && bypass
        {
            self.leave(visit, composition::Uncommitted::Discard)?;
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
            let mut probes = SecureProbeSchedule { serial, pending: Pending::None };
            let mut stale = Vec::new();
            for (submit, sync, index) in steps {
                let Some(ticket) = probes.queue() else {
                    return Err(TestCaseError::fail("旧请求仍占用队列"));
                };
                prop_assert_eq!(probes.queue(), None);
                if submit {
                    prop_assert_eq!(probes.submit(), Some(ticket.clone()));
                }
                let current = if sync {
                    stale.push(ticket.clone());
                    probes.supersede()
                } else {
                    ticket.clone()
                };
                if !stale.is_empty() {
                    prop_assert!(!probes.take(&stale[index.index(stale.len())]));
                }
                prop_assert_eq!(probes.submit(), (!submit && !sync).then_some(ticket));
                prop_assert_eq!(probes.submit(), None);
                prop_assert!(probes.take(&current));
                prop_assert!(!probes.take(&current));
                stale.push(current);
            }
        }
    }

    #[test]
    fn a_probe_released_without_running_frees_the_queue() {
        let mut probes = SecureProbeSchedule::default();
        drop(probes.queue());
        assert!(probes.queue().is_none());
        let submitted = probes.submit();
        assert!(probes.queue().is_none());
        drop(submitted);
        assert!(probes.queue().is_some());
    }

    #[test]
    fn private_scope_does_not_request_password_mode() {
        assert!(!is_password_scope(crate::bindings::IS_PRIVATE));
        assert!(is_password_scope(IS_PASSWORD));
        assert!(is_password_scope(IS_NUMERIC_PIN));
    }
}
