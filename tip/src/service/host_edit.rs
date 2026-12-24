//! 处理宿主自身发起的文本或选区变更回调，必要时退出当前 composition。
//!
//! TSF 禁止在 `OnEndEdit` 回调期间发起新的写 edit session，因此这里只记录待收尾状态，
//! 由更新窗口在回调返回后统一完成清理。
use super::*;
use crate::bindings::GUID_PROP_INPUTSCOPE;
use composition::{Uncommitted, is_deleted_by_host, is_outside};

/// 判断宿主是否通过 `OnAttrsChange` 等方式改变了 InputScope。
fn is_scope_changed(record: &ITfEditRecord) -> Result<bool> {
    let properties: [*const GUID; 1] = [&GUID_PROP_INPUTSCOPE];
    let ranges = unsafe {
        record.GetTextAndPropertyUpdates(0, properties.as_ptr(), properties.len() as u32)?
    };
    let mut range = None;
    let mut fetched = 0;
    unsafe { ranges.Next(1, &mut range, &mut fetched) }.ok()?;
    Ok(fetched > 0)
}

impl TextService {
    pub(super) fn on_host_edit(
        &self,
        context: Ref<'_, ITfContext>,
        ec: TfEditCookie,
        record: Ref<'_, ITfEditRecord>,
    ) -> Result<()> {
        let Some(context) = context.to_owned() else {
            return Ok(());
        };
        let Some(state) = self.find_context(&context)? else {
            return Ok(());
        };
        let record = record.as_ref();
        let scope_changed = match record.map(is_scope_changed) {
            None | Some(Ok(false)) => false,
            Some(Ok(true)) => {
                state.secure_field_changed();
                true
            }
            Some(Err(_)) => {
                state.expire_secure_field();
                true
            }
        };
        let selection_changed = record
            .map(|record| unsafe { record.GetSelectionStatus() })
            .transpose()?
            .is_some_and(|changed| changed.as_bool());
        if selection_changed || scope_changed {
            self.queue_secure_field_probe(&state)?;
        }
        if state.editing.load(Ordering::Acquire) || !self.is_focused(&state)? {
            return Ok(());
        }
        let visit = self.visit(&state);
        // 宿主未提供有效选区时无法判断是否发生光标移动，按未移动处理
        let caret_moved = selection_changed && self.remember_caret(&state, ec).unwrap_or(false);
        let composition = self.lock(&state.composition)?.clone();
        // 组字期间本 TIP 写入 preedit 也会触发本回调，因此只在宿主移动了光标时才需重新探测
        if composition.is_none() || caret_moved {
            state.expire_secure_field();
        }
        let Some(composition) = composition else {
            // 尚未写入宿主的待提交内容属于移动前的光标位置，需在此放弃，对应 `HostText.tla` 中的 `MoveCaret`
            if caret_moved && !self.lock(&self.session)?.is_settled() {
                self.leave(&visit, Uncommitted::Keep)?;
            }
            return Ok(());
        };
        let range = unsafe { composition.GetRange()? };
        if is_deleted_by_host(&state, &range, ec)? {
            return self.leave(&visit, Uncommitted::Deleted);
        }
        if selection_changed
            && let Some((selected, _)) = selection(&context, ec)?
            && is_outside(&selected, &range, ec)?
        {
            self.leave(&visit, Uncommitted::Keep)?;
        }
        Ok(())
    }

    /// 处理宿主主动终止 composition 的回调；传入的写 `TfEditCookie` 仅在本次回调执行期间有效。
    pub(super) fn on_composition_terminated(
        &self,
        terminated: &ITfComposition,
        ec: TfEditCookie,
    ) -> Result<()> {
        let mut left = None;
        if let Some(state) = self.focused_state()? {
            let visit = self.visit(&state);
            let current = self.lock(&state.composition)?.clone();
            // 比较 COM 身份时宿主可能重入，须确认它仍是当前的 composition
            if let Some(current) = current
                && current == *terminated
                && self
                    .lock(&state.composition)?
                    .as_ref()
                    .is_some_and(|active| active.as_raw() == current.as_raw())
            {
                self.leave(&visit, Uncommitted::Terminated)?;
                // 待提交的结果随后才写入，届时须确认输入框仍允许 Rime
                left = Some(self.visit(&state));
            }
        }
        match self.take_leftover(terminated)? {
            Some(leftover) => self.finish(leftover, ec, true, left.as_ref()),
            None => Ok(()),
        }
    }
}
