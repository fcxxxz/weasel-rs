//! 处理 TSF 键盘事件回调，对应协议规约中的 `DeliverKey` 及宿主线程的有限时长同步等待。
use super::*;
use crate::keyboard::{self, Code, Injected, Key};
use secure_input::{Decision, context_rejects_tip};
use std::time::{Duration, Instant};
use weasel_ipc_core::keyboard::{Key as _, Tick, Verdict};

/// 记录已在 `OnTestKey*` 阶段决定拦截的按键，避免紧随其后的 `OnKey*` 回调重复送入状态机。
#[derive(Clone, Copy)]
pub(super) struct TestedKey {
    code: Code,
    released: bool,
    repeated: bool,
}

/// 封装单次 TSF 键盘回调（`OnTestKey*` / `OnKey*`）传入的参数。
#[derive(Clone, Copy)]
pub(super) struct KeyCallback {
    pub virtual_key: WPARAM,
    pub lparam: LPARAM,
    pub released: bool,
    /// 是否为 `OnTestKey*` 预检阶段；为 `true` 时仅询问 TIP 是否拦截，之后宿主才会调用 `OnKey*`。
    pub is_test: bool,
}

impl TextService {
    /// 处理 TSF 按键事件，返回 `true` 表示由 TIP 拦截消费，返回 `false` 表示放行给宿主。
    pub(super) fn on_key(
        &self,
        context: Ref<'_, ITfContext>,
        callback: KeyCallback,
        owner: IUnknown,
    ) -> Result<bool> {
        if let Some(injected) = keyboard::injected() {
            return self.on_injected_key(injected, callback.released);
        }
        let tested = self.lock(&self.tested_key)?.take();
        if !self.activated.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(context) = context.to_owned() else {
            return Ok(false);
        };
        let key = Key::read(
            callback.virtual_key.0 as u32,
            callback.lparam.0 as i64,
            callback.released,
        );
        let repeated = key.is_repeat();
        // 正式回调只与紧接在前的预检配对，不看焦点：预检时的写入可能已使宿主切换到另一个 context。
        // `OnTestKey*` 已消费的按键不能因为后面的输入框类型等检查又放行给宿主，否则会输入两次
        if let Some(tested) = tested
            && tested.code == key.code
            && tested.released == callback.released
            && tested.repeated == repeated
        {
            if callback.is_test {
                *self.lock(&self.tested_key)? = Some(tested);
            }
            return Ok(true);
        }
        // 写锁内只维护当前 context 的按键配对，不启动新输入或等待 Server
        let writing = self.write_depth.load(Ordering::Acquire) != 0;
        if writing && tested.is_some() {
            *self.lock(&self.tested_key)? = tested;
        }
        let passes = if writing {
            let Some(state) = self.find_context(&context)? else {
                return Ok(false);
            };
            if !state.alive.load(Ordering::Acquire)
                || !self.is_focused(&state)?
                || state.secure_bypass_active.load(Ordering::Acquire)
            {
                return Ok(false);
            }
            let mut session = self.lock(&self.session)?;
            if !callback.released {
                session.passed_down(key.code);
                return Ok(false);
            }
            session.key_up(key)
        } else if callback.released || key.is_modifier() {
            let Some(visit) = self.enter_context(context, self.focus_serial(), &owner)? else {
                return Ok(false);
            };
            let Some(is_private) = self.admit_key(&visit, callback.released, &owner)? else {
                return Ok(false);
            };
            let key = key.with_privacy(is_private);
            let mut session = self.lock(&self.session)?;
            if callback.released {
                session.key_up(key)
            } else {
                session.modifier_down(key, repeated);
                true
            }
        } else {
            let focus = self.focus_serial();
            // 按键属于另一输入框时须先切换焦点，以免被原来的组字接管
            let is_focused = match self.find_context(&context)? {
                Some(state) => self.is_focused(&state)?,
                None => false,
            };
            let entered = if is_focused {
                None
            } else {
                let Some(visit) = self.enter_context(context.clone(), focus, &owner)? else {
                    return Ok(false);
                };
                Some(visit)
            };
            let generation = self.generation.load(Ordering::Acquire);
            // 此后每次调用宿主都可能重入并丢弃正文，因此须最先记录按键
            let outer = self.lock(&self.session)?.hold(Some(key));
            let passes = self.key_down(context, focus, entered, &owner);
            let hand = self.lock(&self.session)?.hold(outer);
            match passes? {
                Some(passes) => passes,
                // 重新激活后，新的会话不再持有该按键
                None if hand.is_some() || !self.is_activation(generation) => {
                    self.wake();
                    return Ok(false);
                }
                // 状态机已在重入期间接管
                None => false,
            }
        };
        if writing {
            self.wake();
        } else if let Err(error) = self.after_callback(&owner) {
            // 按键已经处理，返回错误会使宿主再输入一次
            crate::rpc_diagnostics::report("key-finish", None, error);
        }
        if !passes && callback.is_test {
            *self.lock(&self.tested_key)? = Some(TestedKey {
                code: key.code,
                released: callback.released,
                repeated,
            });
        }
        Ok(!passes)
    }

    /// 将焦点切换到按键所在的 `context`；不可编辑或焦点又已改变时返回 `None`，按键应放行给宿主。
    fn enter_context(
        &self,
        context: ITfContext,
        focus: u64,
        owner: &IUnknown,
    ) -> Result<Option<Visit>> {
        // 同一个上下文可能对应网页中不可编辑的部分，随后又变为可编辑
        if !context_is_writable(unsafe { context.GetStatus() }) {
            return Ok(None);
        }
        let state = self.ensure_context(context, owner)?;
        if !self.focus_context(Some(state.clone()), focus, owner)? {
            return Ok(None);
        }
        let visit = self.visit(&state);
        self.request_caret(&state, owner)?;
        Ok(Some(visit))
    }

    /// 完成按键前的宿主查询并决定是否接受；返回 `Some(is_private)` 或 `None`（放行给宿主）。
    fn admit_key(&self, visit: &Visit, released: bool, owner: &IUnknown) -> Result<Option<bool>> {
        if !released {
            self.refresh_secure_field(&visit.state, owner)?;
        }
        let is_rejected = context_rejects_tip(&visit.state.context);
        let decision = match self.decide(visit, is_rejected)? {
            Decision::Unconfirmed if released => Decision::Allow { is_private: false },
            decision => decision,
        };
        if let Decision::Allow { is_private } = decision {
            return Ok(Some(is_private && !released));
        }
        self.decline_input(visit, decision, owner)?;
        Ok(None)
    }

    /// 处理 [`Session`] 持有的非修饰键按下事件，返回 `true` 表示放行给宿主，返回 `false` 表示由 TIP 拦截。
    ///
    /// 未能将按键交给状态机时返回 `None`，此时若 [`Session`] 仍持有按键则应放行。
    fn key_down(
        &self,
        context: ITfContext,
        focus: u64,
        entered: Option<Visit>,
        owner: &IUnknown,
    ) -> Result<Option<bool>> {
        let entered = match entered {
            Some(visit) => Some(visit),
            None => self.enter_context(context, focus, owner)?,
        };
        let Some(visit) = &entered else {
            return Ok(None);
        };
        let mut tried = None;
        let mut verdict = loop {
            if self.lock(&self.session)?.is_holding()
                && self.admit_key(visit, false, owner)?.is_none()
            {
                return Ok(None);
            }
            // 处理已到达的消息时，状态机也可能直接接管该按键
            let is_holding = {
                let mut session = self.lock(&self.session)?;
                session.receive();
                session.is_holding()
            };
            let mut is_key_private = false;
            if is_holding {
                // 收到的消息可能更新了安全策略；`admit_key` 之后没有调用宿主，无需再次查询
                let decision = self.decide(visit, false)?;
                let Decision::Allow { is_private } = decision else {
                    self.decline_input(visit, decision, owner)?;
                    return Ok(None);
                };
                is_key_private = is_private;
            }
            {
                let mut session = self.lock(&self.session)?;
                match session.tick(true, tried) {
                    Tick::NeedsWrite(batch) => tried = Some(batch),
                    Tick::Done => match session.key_down(is_key_private) {
                        Some(verdict) => break verdict,
                        None => return Ok(None),
                    },
                }
            }
            self.edit_now(&visit.state, owner)?;
        };
        if let Verdict::Wait(limit) = verdict {
            verdict = self.wait(limit)?;
        }
        Ok(Some(match verdict {
            Verdict::Pass => true,
            Verdict::Eat | Verdict::Wait(_) => false,
            Verdict::PassOnceWritten => {
                self.edit_now(&visit.state, owner)?;
                self.is_current(visit)? && self.lock(&self.session)?.take_back_key()
            }
        }))
    }

    /// 在指定时限内同步等待 Server 返回当前按键的判定结果；
    /// 等待期间不持有任何锁且不泵送窗口消息，避免触发 TSF 重入。
    fn wait(&self, limit: Duration) -> Result<Verdict> {
        #[cfg(test)]
        super::tests::trace::WAITS.set(super::tests::trace::WAITS.get() + 1);
        let deadline = Instant::now() + limit;
        let inbox = self.lock(&self.session)?.inbox();
        // 超过等待期限后仍最后读取一次收件箱，避免错过恰好在超时瞬间到达的结果
        loop {
            inbox.wait_until(deadline);
            if let Some(verdict) = self.lock(&self.session)?.receive() {
                return Ok(verdict);
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(self.lock(&self.session)?.stop_waiting())
    }

    /// 处理由本服务通过 `SendInput` 注入后重新到达 TIP 的按键；
    /// 已被状态机放弃的过期补发键必须拦截，防止其误落入已切换的新输入框。
    fn on_injected_key(&self, injected: Injected, released: bool) -> Result<bool> {
        let Injected::Replayed(tag) = injected else {
            return Ok(false);
        };
        if released {
            let mut passed = self.lock(&self.passed_replay)?;
            return Ok(passed.take_if(|(id, _)| *id == tag).is_none());
        }
        let replay = (tag, self.generation.load(Ordering::Acquire));
        if !self.lock(&self.session)?.key_returned(tag) {
            return Ok(*self.lock(&self.passed_replay)? != Some(replay));
        }
        let blocked = keyboard::replay_is_combo();
        *self.lock(&self.passed_replay)? = (!blocked).then_some(replay);
        self.wake();
        Ok(blocked)
    }
}

/// 判断文本上下文当前是否可写；查询状态失败时保守按只读处理，将按键放行给宿主。
pub(super) fn context_is_writable(status: Result<bindings::TF_STATUS>) -> bool {
    status.is_ok_and(|status| status.dwDynamicFlags & bindings::TF_SD_READONLY == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_and_unavailable_contexts_pass_keys_through() {
        assert!(!context_is_writable(Ok(bindings::TF_STATUS {
            dwDynamicFlags: bindings::TF_SD_READONLY,
            ..Default::default()
        })));
        assert!(!context_is_writable(Err(Error::from_hresult(
            boundary::E_FAIL
        ))));
        assert!(context_is_writable(Ok(bindings::TF_STATUS::default())));
    }
}
