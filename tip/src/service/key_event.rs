//! 处理 TSF 键盘事件回调，对应协议规约中的 `DeliverKey` 及宿主线程的有限时长同步等待。
use super::*;
use crate::keyboard::{self, Code, Injected, Key};
use std::time::Instant;
use weasel_ipc_core::keyboard::{Key as _, Verdict, WAIT};

/// 记录已在 `OnTestKey*` 阶段决定拦截的按键，避免紧随其后的 `OnKey*` 回调重复送入状态机。
#[derive(Clone, Copy)]
pub(super) struct TestedKey {
    context: u64,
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
        // `OnTestKey*` 已消费的按键不能因为后面的 `confirm_field` 等检查又放行给宿主，否则会输入两次
        if let Some(tested) = tested
            && tested.code == key.code
            && tested.released == callback.released
            && tested.repeated == repeated
            && let Some(state) = self.find_context(&context)?
            && state.id == tested.context
            && self.is_focused(&state)?
        {
            if callback.is_test {
                *self.lock(&self.tested_key)? = Some(tested);
            }
            return Ok(true);
        }
        // 写锁内只维护当前 context 的按键配对，不启动新输入或等待 Server
        let writing = self.write_depth.load(Ordering::Acquire) != 0;
        let state = if writing {
            if tested.is_some() {
                *self.lock(&self.tested_key)? = tested;
            }
            let Some(state) = self.find_context(&context)? else {
                return Ok(false);
            };
            if !state.alive.load(Ordering::Acquire)
                || !self.is_focused(&state)?
                || state.secure_bypass_active.load(Ordering::Acquire)
            {
                return Ok(false);
            }
            if !callback.released {
                self.lock(&self.session)?.passed_down(key.code);
                return Ok(false);
            }
            state
        } else {
            // 同一个上下文可能对应网页中不可编辑的部分，随后又变为可编辑
            if !context_is_writable(unsafe { context.GetStatus() }) {
                return Ok(false);
            }
            let state = self.ensure_context(context, &owner)?;
            self.focus_context(Some(state.clone()), &owner)?;
            self.request_caret(&state, &owner)?;
            if !callback.released && !self.confirm_field(&state, &owner)? {
                return Ok(false);
            }
            if self.should_bypass_secure_field(&state)? {
                self.reconcile_secure_field(&owner)?;
                self.refresh_language_bar()?;
                return Ok(false);
            }
            state
        };
        let key = key.with_privacy(!callback.released && self.is_private_field(&state));

        let passes = if callback.released {
            self.lock(&self.session)?.key_up(key)
        } else if key.is_modifier() {
            self.lock(&self.session)?.modifier_down(key, repeated);
            true
        } else {
            self.key_down(&state, key, &owner)?
        };
        if writing {
            self.wake();
        } else {
            self.after_callback(&owner)?;
        }
        if !passes && callback.is_test {
            *self.lock(&self.tested_key)? = Some(TestedKey {
                context: state.id,
                code: key.code,
                released: callback.released,
                repeated,
            });
        }
        Ok(!passes)
    }

    /// 处理非修饰键按下事件，返回 `true` 表示放行给宿主，返回 `false` 表示由 TIP 拦截。
    fn key_down(&self, state: &Arc<ContextState>, key: Key, owner: &IUnknown) -> Result<bool> {
        let visit = state.visit.load(Ordering::Acquire);
        let mut hand = Some(key);
        self.receive(&mut hand, owner)?;
        let Some(key) = hand else {
            return Ok(false);
        };
        // `receive` 可能同步写入，宿主可在写入期间切换焦点
        if !state.is_same_visit(visit) || !self.is_focused(state)? {
            return Ok(true);
        }
        let mut verdict = self.lock(&self.session)?.key_down(key);
        if verdict == Verdict::Wait {
            verdict = self.wait()?;
        }
        Ok(match verdict {
            Verdict::Pass => true,
            Verdict::Eat | Verdict::Wait => false,
            Verdict::PassOnceWritten => {
                self.edit_now(state, owner)?;
                state.is_same_visit(visit)
                    && self.is_focused(state)?
                    && self.lock(&self.session)?.take_back_key()
            }
        })
    }

    /// 在有限时间窗口 `WAIT` 内同步等待 Server 返回当前按键的判定结果；
    /// 等待期间不持有任何锁且不泵送窗口消息，避免触发 TSF 重入。
    fn wait(&self) -> Result<Verdict> {
        #[cfg(test)]
        super::tests::trace::WAITS.set(super::tests::trace::WAITS.get() + 1);
        let deadline = Instant::now() + WAIT;
        let inbox = self.lock(&self.session)?.inbox();
        // 超过等待期限后仍最后读取一次收件箱，避免错过恰好在超时瞬间到达的结果
        loop {
            inbox.wait_until(deadline);
            if let Some(verdict) = self.lock(&self.session)?.receive(&mut None) {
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
