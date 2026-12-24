//! 在 TSF edit session 中执行 [`Session`] 产出的文本写入操作，对应规约 `HostText.tla` 中的宿主侧状态转移。
//!
//! 每次 `Edit` 在同一个 edit session 中应用，若 commit 期间切换焦点则跳过后续 preedit。
//! 调用 TSF 接口期间宿主可能发生同步重入，因此调用时不持有内部锁，返回后也会重新校验当前 composition 是否仍有效。
use super::*;
use crate::rpc_diagnostics::report;
use crate::session::Preedit;
use weasel_ipc_core::keyboard::Edit;

/// 已退出输入焦点或已移出光标区域的残留 composition，等待宿主批准 edit session 后收尾。
pub(super) struct Leftover {
    pub state: Arc<ContextState>,
    pub composition: ITfComposition,
    /// 结束 composition 时用于替换其范围的文本；为 `None` 时保留宿主文档中的现有内容不变。
    pub text: Option<String>,
    /// 已尝试收尾的次数，达到 [`FINISH_ATTEMPTS`] 后不再主动重试。
    pub attempts: u32,
    /// 是否已向宿主提交待执行的收尾 edit session。
    pub is_requested: bool,
}

/// 单个残留 composition 的最大主动重试次数。
const FINISH_ATTEMPTS: u32 = 8;

const MAX_LEFTOVERS: usize = context::MAX_CONTEXTS;

/// 退出当前 composition 时，对尚未 commit 的 preedit 文本的处理策略。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Uncommitted {
    /// 保留未提交的原始文本（详见 [`Session::leave`]）。
    Keep,
    /// 宿主主动终止当前 composition，回调内可立即写入待提交文本。
    Terminated,
    /// 宿主或用户已主动删除 composition 内容，收尾时不应将其重新写回。
    Deleted,
    /// 输入框已变成密码框：保留已显示的文字，丢弃尚未写入的 preedit 和上屏文本。
    Discard,
}

impl TextService {
    /// 向宿主请求读写 edit session 以写入待提交/待显示的文本；宿主可能同步执行，也可能异步延后执行。
    pub(super) fn request_edit(&self, state: &Arc<ContextState>, owner: &IUnknown) -> Result<()> {
        if !self.lock(&self.session)?.needs_edit()
            || state.edit_requested.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let work = edit_session::Work::Scheduled {
            state: state.clone(),
            visit: state.visit.load(Ordering::Acquire),
        };
        self.run_edit(state, work, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, owner)
    }

    /// 向宿主请求同步（`TF_ES_SYNC`）读写 edit session 立即写入待写文本；若宿主拒绝，内容继续保留在队列中。
    pub(super) fn edit_now(&self, state: &Arc<ContextState>, owner: &IUnknown) -> Result<()> {
        if !self.lock(&self.session)?.needs_edit() {
            return Ok(());
        }
        let work = edit_session::Work::Immediate {
            state: state.clone(),
            visit: state.visit.load(Ordering::Acquire),
        };
        self.run_edit(state, work, TF_ES_SYNC | TF_ES_READWRITE, owner)
    }

    /// 在尚未记录当前插入点位置时请求只读 edit session 读取选区；由于宿主可能临时拒绝，可在后续回调中重复调用。
    pub(super) fn request_caret(&self, state: &Arc<ContextState>, owner: &IUnknown) -> Result<()> {
        if self.lock(&state.caret)?.is_some() || state.caret_requested.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let work = edit_session::Work::RememberCaret {
            state: state.clone(),
            visit: state.visit.load(Ordering::Acquire),
        };
        self.run_edit(state, work, TF_ES_ASYNCDONTCARE | TF_ES_READ, owner)
    }

    /// 向 TSF 提交 edit session 请求；宿主拒绝本次请求不视为致命故障，待写内容会留在队列中等待下次机会或超时。
    fn run_edit(
        &self,
        state: &ContextState,
        work: edit_session::Work,
        flags: u32,
        owner: &IUnknown,
    ) -> Result<()> {
        // 即使没有可用的 client ID，也由 HostEdit::drop 归还排队名额。
        let session: ITfEditSession = edit_session::HostEdit::new(self, work, owner).into();
        let Some(tid) = *self.lock(&self.keystroke_client_id)? else {
            return Ok(());
        };
        #[cfg(test)]
        tests::trace::request(flags);
        let requested = unsafe { state.context.RequestEditSession(tid, &session, flags) };
        if let Err(error) = requested.and_then(|result| result.ok()) {
            report("edit-request", None, error);
        }
        Ok(())
    }

    /// 在宿主批准的 edit session 回调中，将队列中的编辑操作写入文档。
    pub(super) fn write(
        &self,
        state: &Arc<ContextState>,
        ec: TfEditCookie,
        owner: &IUnknown,
        visit: u64,
        generation: u64,
    ) -> Result<()> {
        if !state.is_same_visit(visit) || !self.is_focused(state)? {
            return Ok(());
        }
        let moved = self.caret_moved(state, ec)?;
        if !state.is_same_visit(visit) {
            return Ok(());
        }
        if moved {
            return self.leave(Uncommitted::Keep);
        }
        if self.lock(&self.session)?.needs_edit() {
            let accepts = self.accepts_output(state, ec)?;
            if !state.is_same_visit(visit) {
                return Ok(());
            }
            if !accepts {
                return self.leave(Uncommitted::Discard);
            }
        }
        self.finish_leftovers_of(state, ec)?;
        if !state.is_same_visit(visit) || !self.lock(&self.session)?.needs_edit() {
            return Ok(());
        }
        let shows_preedit = self.lock(&state.composition)?.is_some();
        if !shows_preedit {
            // StartComposition 可被宿主拒绝，成功前不能从输出队列取走文本。
            state.editing.store(true, Ordering::Release);
            let started = self.composition(state, ec, owner);
            state.editing.store(false, Ordering::Release);
            if let Err(error) = started {
                // 连续拒绝时只主动重试一次，后续由新输入或协议超时驱动。
                if !state.start_refused.swap(true, Ordering::AcqRel) {
                    self.faulted.request_maintenance();
                }
                return Err(error);
            }
            state.start_refused.store(false, Ordering::Release);
        }
        // StartComposition 期间可能发生重入，取走待写输出前重新确认服务、焦点和 composition 仍有效。
        if !self.activated.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != generation
            || !state.is_same_visit(visit)
            || !self.is_focused(state)?
            || self.lock(&state.composition)?.is_none()
        {
            return Ok(());
        }
        let Some(edit) = self.lock(&self.session)?.edit() else {
            return Ok(());
        };
        state.editing.store(true, Ordering::Release);
        let written = self.apply(state, edit, ec, owner, shows_preedit, visit);
        if state.is_same_visit(visit) {
            let _ = self.remember_caret(state, ec);
        }
        state.editing.store(false, Ordering::Release);
        if let Err(error) = written {
            // 写入中途失败时无法确定宿主实际接收了多少字符，放弃重试以免造成文本重复
            report("edit-write", None, error);
            if state.is_same_visit(visit) {
                self.leave(Uncommitted::Deleted)?;
            }
        }
        Ok(())
    }

    fn apply(
        &self,
        state: &Arc<ContextState>,
        edit: Edit<String, Preedit>,
        ec: TfEditCookie,
        owner: &IUnknown,
        shows_preedit: bool,
        visit: u64,
    ) -> Result<()> {
        if !edit.text.is_empty() || edit.preedit.is_none() {
            let moved_caret = self.commit(state, &edit.text, ec, shows_preedit)?;
            if let Err(error) = moved_caret {
                // 上屏后光标没移到文本末尾；如果后面还要写 preedit，继续写入会错位
                if edit.preedit.is_some() {
                    return Err(error);
                }
                report("commit-caret", None, error);
            }
        }
        // commit 中的 SetSelection 等调用可能重入并切换焦点。
        if let Some(preedit) = edit.preedit
            && state.is_same_visit(visit)
        {
            let active = match self.composition(state, ec, owner) {
                Ok(active) => active,
                Err(error) => {
                    // 正文已提交，重建 composition 失败只能重试新 preedit。
                    if state.is_same_visit(visit) {
                        self.lock(&self.session)?.preedit_refused();
                        // 本次写入结束时会唤醒更新窗口触发一次重试，提前置位避免持续拒绝时反复自旋。
                        state.start_refused.store(true, Ordering::Release);
                        report("preedit-start", None, error);
                    }
                    return Ok(());
                }
            };
            self.show(state, &preedit, ec, &active)?;
            // 此时若暂时无法获取文本几何，后续收到 TSF 布局变更通知时会再次查询
            let _ = self.request_composition_layout(state);
        }
        Ok(())
    }

    /// 用 `text` 替换当前 composition 范围并结束本次 composition。
    ///
    /// 即使当前尚未处于 composition 中，也会先启动一个临时 composition 再写入并结束：
    /// 部分通过 IMM32 兼容层接入的宿主（例如 WezTerm）仅将 composition 结束时的文本视为正常上屏内容，
    /// 若直接插入文本，它们会将其误当作普通键盘按键处理。
    ///
    /// 返回值区分两种失败：外层 `Err` 表示文本未写入，内层 `Err` 表示文本已写入但移动光标失败。
    /// 无论哪一步出错，composition 都会尝试结束，失败时转入待收尾队列。
    fn commit(
        &self,
        state: &Arc<ContextState>,
        text: &str,
        ec: TfEditCookie,
        shows_preedit: bool,
    ) -> Result<Result<()>> {
        self.lock(&state.layout)?.clear_point_anchor();
        // 提前清空本地 composition 引用，避免写入过程中宿主触发 OnCompositionTerminated 造成重复收尾
        let composition = self
            .lock(&state.composition)?
            .take()
            .ok_or_else(|| Error::from_hresult(E_POINTER))?;
        let mut leftover = Leftover {
            state: state.clone(),
            composition,
            text: Some(text.to_owned()),
            attempts: 0,
            is_requested: false,
        };
        let written = self.settle_text(&mut leftover, ec, shows_preedit);
        let moved_caret = written
            .as_ref()
            .map(|range| {
                collapse_end(range, ec)?;
                set_selection(&state.context, ec, range, 0)
            })
            .unwrap_or(Ok(()));
        self.end(leftover, ec)?;
        written.map(|_| moved_caret)
    }

    /// 将 `leftover.text` 写入 composition 范围；为 `None` 时仅清除显示属性。
    ///
    /// 写入失败时会尝试清空该范围，避免残留未提交的原始输入；若清空也失败，则把
    /// `leftover.text` 置为空串，留待后续重试继续清空。
    ///
    /// `shows_preedit` 为 `false` 表示 composition 刚为上屏而创建，其范围仍是用户原先选中的文字，此时不清空。
    fn settle_text(
        &self,
        leftover: &mut Leftover,
        ec: TfEditCookie,
        shows_preedit: bool,
    ) -> Result<ITfRange> {
        let text = leftover.text.take();
        // 后续任一步骤失败时，重试只负责清空范围，不再重发原文本
        leftover.text = (shows_preedit && text.is_some()).then(String::new);
        let range = unsafe { leftover.composition.GetRange()? };
        self.clear_display_attribute_best_effort(&leftover.state.context, ec, &range);
        if let Some(text) = text
            && let Err(error) = set_range_text(&range, ec, &text)
        {
            if shows_preedit && set_range_text(&range, ec, "").is_ok() {
                leftover.text = None;
            }
            return Err(error);
        }
        leftover.text = None;
        Ok(range)
    }

    /// 结束 composition；若仍有文本待清空或宿主拒绝结束，则放回队列稍后重试，达到次数上限后放弃。
    fn end(&self, leftover: Leftover, ec: TfEditCookie) -> Result<()> {
        let is_last = leftover.attempts >= FINISH_ATTEMPTS;
        let is_ended = (leftover.text.is_none() || is_last)
            && match unsafe { leftover.composition.EndComposition(ec) }.ok() {
                Ok(()) => true,
                // 宿主已自行结束该 composition 时返回 `E_UNEXPECTED`
                Err(error) => error.code() == bindings::E_UNEXPECTED,
            };
        if !is_ended && !is_last {
            self.keep_leftover(leftover)?;
            self.faulted.request_maintenance();
        }
        Ok(())
    }

    /// 在当前 composition 中显示 `preedit`，设置显示属性和光标位置。
    fn show(
        &self,
        state: &ContextState,
        preedit: &Preedit,
        ec: TfEditCookie,
        active: &ITfComposition,
    ) -> Result<()> {
        let context = &state.context;
        let range = unsafe { active.GetRange()? };
        state
            .shows_text
            .store(!preedit.text.is_empty(), Ordering::Release);
        set_range_text(&range, ec, &preedit.text)?;
        self.set_display_attribute_best_effort(context, ec, &range);
        set_selection(context, ec, &range, preedit.cursor_utf16)
    }

    /// 获取当前活跃的 composition；若尚不存在，则在当前插入点新建一个。
    fn composition(
        &self,
        state: &ContextState,
        ec: TfEditCookie,
        owner: &IUnknown,
    ) -> Result<ITfComposition> {
        if let Some(active) = self.lock(&state.composition)?.clone() {
            return Ok(active);
        }
        let visit = state.visit.load(Ordering::Acquire);
        let insert: ITfInsertAtSelection = state.context.cast()?;
        let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, ptr::null(), 0)? };
        let compositions: ITfContextComposition = state.context.cast()?;
        let sink: ITfCompositionSink = owner.cast()?;
        let started = unsafe { compositions.StartComposition(ec, &range, &sink)? };
        // StartComposition 期间宿主可能重入并切换焦点，若 visit 已变化则立即结束新建的 composition。
        if !state.is_same_visit(visit) {
            let _ = unsafe { started.EndComposition(ec) };
            return Err(Error::from_hresult(boundary::E_PENDING));
        }
        *self.lock(&state.composition)? = Some(started.clone());
        self.lock(&state.layout)?.clear_point_anchor();
        Ok(started)
    }

    // ------------------------------------------------------------ 退出 composition

    /// 退出当前上下文的输入状态，并将残留的 composition 放入待收尾队列。
    ///
    /// 实际的结束操作延迟到 [`Self::finish_leftovers`] 执行，因为部分调用方（如 `OnEndEdit`）无权直接请求新的 edit session。
    pub(super) fn leave(&self, uncommitted: Uncommitted) -> Result<()> {
        let text = self
            .lock(&self.session)?
            .leave(uncommitted == Uncommitted::Terminated);
        let Some(state) = self.focused_state()? else {
            return Ok(());
        };
        state.visit.fetch_add(1, Ordering::AcqRel);
        state.start_refused.store(false, Ordering::Release);
        state.secure_field_stale.store(true, Ordering::Release);
        self.lock(&state.layout)?.clear_point_anchor();
        self.lock(&state.layout)?.cancel_indicator();
        let composition = self.lock(&state.composition)?.take();
        if let Some(composition) = composition {
            let text =
                text.filter(|_| matches!(uncommitted, Uncommitted::Keep | Uncommitted::Terminated));
            self.keep_leftover(Leftover {
                state,
                composition,
                text,
                attempts: 0,
                is_requested: false,
            })?;
            self.wake();
        }
        Ok(())
    }

    /// 将残留 composition 放入待收尾队列；队列满时丢弃最早的一项。
    fn keep_leftover(&self, leftover: Leftover) -> Result<()> {
        let evicted = {
            let mut leftovers = self.lock(&self.leftovers)?;
            let evicted = (leftovers.len() >= MAX_LEFTOVERS).then(|| leftovers.remove(0));
            leftovers.push(leftover);
            evicted
        };
        drop(evicted);
        Ok(())
    }

    /// 从待收尾队列中取出对应的 `Leftover`；若已处理则返回 `None`。
    pub(super) fn take_leftover(&self, composition: &ITfComposition) -> Result<Option<Leftover>> {
        let mut leftovers = self.lock(&self.leftovers)?;
        let index = leftovers
            .iter()
            .position(|leftover| leftover.composition == *composition);
        Ok(index.map(|index| leftovers.remove(index)))
    }

    /// 为队列中尚未发起请求的残留 composition 申请异步读写 edit session。
    ///
    /// 条目在真正结束前保留在队列里，这样即使请求被拒或宿主提前终止 composition 也能找回并处理。
    pub(super) fn finish_leftovers(&self, owner: &IUnknown) -> Result<()> {
        if self.lock(&self.keystroke_client_id)?.is_none() {
            return Ok(());
        }
        let requests: Vec<_> = self
            .lock(&self.leftovers)?
            .iter_mut()
            .filter(|leftover| !leftover.is_requested)
            .map(|leftover| {
                leftover.is_requested = true;
                (leftover.state.clone(), leftover.composition.clone())
            })
            .collect();
        for (state, composition) in requests {
            let work = edit_session::Work::Finish(composition);
            self.run_edit(&state, work, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, owner)?;
        }
        Ok(())
    }

    /// 收尾 edit session 未被宿主执行时重置请求标记，准备下次重试。
    ///
    /// 超过重试上限后不再触发定时维护，仅在后续回调中顺带再试；所属 context 已销毁时直接丢弃。
    pub(super) fn finish_refused(&self, composition: &ITfComposition) {
        let Ok(Some(mut leftover)) = self.take_leftover(composition) else {
            return;
        };
        // 停用后已无 client ID，无法重新申请 edit session
        if !self.activated.load(Ordering::Acquire) {
            return;
        }
        leftover.is_requested = false;
        leftover.attempts = leftover.attempts.saturating_add(1);
        if leftover.attempts < FINISH_ATTEMPTS {
            self.faulted.request_maintenance();
        } else if !leftover.state.alive.load(Ordering::Acquire) {
            return;
        }
        let _ = self.keep_leftover(leftover);
    }

    /// 写入新内容前先结束 `state` 下的残留 composition，避免与新的 preedit 重叠。
    fn finish_leftovers_of(&self, state: &ContextState, ec: TfEditCookie) -> Result<()> {
        let leftovers: Vec<_> = self
            .lock(&self.leftovers)?
            .extract_if(.., |leftover| leftover.state.id == state.id)
            .collect();
        for leftover in leftovers {
            if let Err(error) = self.finish(leftover, ec, false) {
                report("edit-finish", None, error);
            }
        }
        Ok(())
    }

    /// 在 edit session 中收尾一个残留的 composition，同时尽量保持用户当前的选区不变。
    pub(super) fn finish(
        &self,
        mut leftover: Leftover,
        ec: TfEditCookie,
        ended_by_host: bool,
    ) -> Result<()> {
        leftover.attempts = leftover.attempts.saturating_add(1);
        leftover.is_requested = false;
        let state = leftover.state.clone();
        let selection = selection(&state.context, ec);
        let is_deleted = unsafe { leftover.composition.GetRange() }
            .and_then(|range| is_deleted_by_host(&state, &range, ec));
        if is_deleted.unwrap_or(false) {
            leftover.text = None;
        }
        let written = self.settle_text(&mut leftover, ec, true);
        if !ended_by_host {
            self.end(leftover, ec)?;
        }
        if let Ok(Some((range, style))) = selection {
            restore_selection(&state.context, ec, range, style)?;
        }
        written.map(drop)
    }

    /// 记录当前插入点位置，并返回它相较于上次记录是否发生了位移；若此前尚无记录，同样返回 `true`。
    ///
    /// 利用正向 gravity（`TF_GRAVITY_FORWARD`），宿主在原插入点处追加文字（例如执行先前放行的 Enter）时，
    /// 旧标记会随插入文本向后移动，因此不会被误判为用户移动了光标。
    pub(super) fn remember_caret(&self, state: &ContextState, ec: TfEditCookie) -> Result<bool> {
        let Some((caret, _)) = selection(&state.context, ec)? else {
            return Ok(false);
        };
        unsafe {
            caret.SetGravity(
                ec,
                bindings::TF_GRAVITY_FORWARD,
                bindings::TF_GRAVITY_FORWARD,
            )
        }
        .ok()?;
        let previous = self.lock(&state.caret)?.replace(caret.clone());
        match previous {
            Some(previous) => {
                Ok(is_outside(&caret, &previous, ec)? || is_outside(&previous, &caret, ec)?)
            }
            None => Ok(true),
        }
    }

    /// 检测用户是否已将选区或光标移出当前 composition 范围。
    fn caret_moved(&self, state: &ContextState, ec: TfEditCookie) -> Result<bool> {
        let Some(active) = self.lock(&state.composition)?.clone() else {
            return Ok(false);
        };
        let range = unsafe { active.GetRange()? };
        Ok(matches!(
            selection(&state.context, ec),
            Ok(Some((selected, _))) if is_outside(&selected, &range, ec)?
        ))
    }
}

/// 判断 composition 范围是否已被宿主删除：仅当此前确实在文档内写入过 preedit 文本、而当前范围变空时才视作被删除；
/// 使用外部候选窗显示 preedit 时，文档内的 composition 范围原本就是空的。
pub(super) fn is_deleted_by_host(
    state: &ContextState,
    range: &ITfRange,
    ec: TfEditCookie,
) -> Result<bool> {
    let is_empty = unsafe { range.IsEmpty(ec)? }.as_bool();
    Ok(is_empty && state.shows_text.load(Ordering::Acquire))
}

pub(super) fn is_outside(selected: &ITfRange, range: &ITfRange, ec: TfEditCookie) -> Result<bool> {
    let before = unsafe { selected.CompareStart(ec, range, TF_ANCHOR_START)? } < 0;
    let after = unsafe { selected.CompareEnd(ec, range, TF_ANCHOR_END)? } > 0;
    Ok(before || after)
}
