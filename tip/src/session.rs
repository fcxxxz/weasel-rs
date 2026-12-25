//! 宿主线程上的输入会话封装，负责把 `ipc-core` 的 [`Keyboard`] 状态机与管道连接、本地时钟桥接起来。
//!
//! 本模块不直接调用任何 TSF 接口，因此在更新内部状态时不会触发宿主回调重入。

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use weasel_common::input::{
    self, Action, FromServer, Mode, Output, Sender, SessionId, TipId, detach,
    proto::{CandidatePage, ClientFrame, Layout, Policy, RendererPreedit},
};
use weasel_ipc_core::{
    keyboard::{self, Batch, Edit, Key as _, KeyKind, Keyboard, Reply, Tick, Verdict},
    message::{Outcome, Seq, Snapshot, ToTip, Update},
};

use crate::{
    bindings::HWND,
    keyboard::{Code, Key},
    link::{Event, Inbox, Link},
};

pub(crate) struct Host;

impl keyboard::Types for Host {
    type SessionId = SessionId;
    type Action = Action;
    type Mode = Mode;
    type Text = String;
    type Key = Key;
    type Preedit = Preedit;

    fn is_english(mode: &Mode) -> bool {
        mode.is_ascii()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Preedit {
    pub text: String,
    pub cursor_utf16: usize,
    raw: String,
    /// preedit 由 Renderer 显示时的实际内容，仅在宿主隐藏外部候选窗时写入文档。
    in_renderer: Option<RendererPreedit>,
}

impl keyboard::Preedit for Preedit {
    type Text = String;

    fn raw(&self) -> String {
        self.raw.clone()
    }
}

impl Preedit {
    fn new(composition: input::Composition) -> Self {
        Self {
            cursor_utf16: align_cursor(&composition.preedit, composition.cursor_utf16),
            text: composition.preedit,
            raw: composition.raw_input,
            in_renderer: composition.renderer_preedit,
        }
    }

    /// 将原本由 Renderer 显示的内容改为写入文档。
    fn into_inline(self) -> Self {
        match self.in_renderer {
            Some(RendererPreedit { text, cursor_utf16 }) => Self {
                cursor_utf16: align_cursor(&text, cursor_utf16),
                text,
                raw: self.raw,
                in_renderer: None,
            },
            None => self,
        }
    }
}

/// 若光标偏移落在 UTF-16 代理对中间或越界，则向下对齐到前一个有效字符边界。
fn align_cursor(text: &str, cursor_utf16: u32) -> usize {
    text.chars()
        .scan(0, |end, character| {
            *end += character.len_utf16();
            Some(*end)
        })
        .take_while(|&end| end <= cursor_utf16 as usize)
        .last()
        .unwrap_or(0)
}

#[cfg(not(test))]
fn pipe_name() -> io::Result<String> {
    input::pipe_name()
}

#[cfg(test)]
pub(crate) use test_pipe::pipe_name;

/// 测试专用的命名管道注入模块，避免单元测试误连用户正在运行的真实 Server。
#[cfg(test)]
pub(crate) mod test_pipe {
    use std::{cell::RefCell, io};

    thread_local! {
        static NAME: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(name: String) {
        NAME.set(Some(name));
    }

    pub(crate) fn pipe_name() -> io::Result<String> {
        NAME.with_borrow(Clone::clone)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

/// 需等待所有待写文本同步到宿主后再执行的附加 UI/布局请求。
#[derive(Default)]
pub(crate) struct Requests {
    pub open_emoji_panel: bool,
    /// 请求向 Server 上报当前插入点位置，用于展示模式切换提示，值为对应的请求 ID。
    pub mode_indicator: Option<u64>,
    /// 标记是否需要重新上报 composition 锚点位置（重连后新连接不知道之前的窗口坐标）。
    pub composition_layout: bool,
}

pub(crate) struct Session {
    keyboard: Keyboard<Host>,
    /// 队首唯一在途的补发按键，记录 `SendInput` 标记和状态机内的 ID。
    pending_replay: Option<(u16, u16)>,
    /// 当前 TIP 实例的随机标识；若生成失败则为 `None`，仅影响 Server 在断线重连后识别同一实例。
    id: Option<TipId>,
    /// 更新窗口当前已设置的下一次定时器截止时间。
    armed: Option<keyboard::Time>,
    link: Link,
    started: Instant,
    focused: bool,
    unavailable: bool,
    policy: Policy,
    requests: Requests,
    /// 正在 `OnKeyDown` 回调中、尚未交给 [`Keyboard`] 的按键。
    ///
    /// 回调期间宿主可能重入并触发超时或重建会话，此时必须一并处理它，见 [`Self::with_hand`]。
    hand: Option<Key>,
    /// 用户或宿主最后要求切换到的模式及其请求序号；`None` 序号表示尚未成功排队。Server 处理完后清除。
    mode_request: Option<(Mode, Option<Seq>)>,
    /// 最近一次 Update 附带的当前页候选，仅在 composition 期间有效。
    candidates: CandidatePage,
    /// 宿主是否要求隐藏外部候选窗（自行绘制）；为 `true` 时不上报候选窗锚点。
    hides_candidates: bool,
    /// 同一候选列表重新显示时也分配新编号，避免采信隐藏前的回报。
    visibility_id: u64,
    awaiting_visibility: bool,
    visible_until: Option<Arc<AtomicU64>>,
    /// 最近一次写入宿主的编辑结果对应的输入序号 `seq`。
    written: Seq,
    /// 宿主当前显示的 preedit 可由 Renderer 显示时，记录它是否已改为写入文档。
    is_inline: Option<bool>,
}

impl Session {
    /// 创建新的输入会话；`mode` 为宿主先前保存的输入模式，将作为初始模式传给 Server。
    pub fn new(mode: Option<Mode>) -> Self {
        Self {
            keyboard: Keyboard::new(mode),
            pending_replay: None,
            id: TipId::random().ok(),
            armed: None,
            link: Link::default(),
            started: Instant::now(),
            focused: false,
            unavailable: false,
            policy: Policy::default(),
            requests: Requests::default(),
            hand: None,
            mode_request: None,
            candidates: CandidatePage::default(),
            hides_candidates: false,
            visibility_id: 0,
            awaiting_visibility: false,
            visible_until: None,
            written: Seq::default(),
            is_inline: None,
        }
    }

    pub fn start(&mut self) -> io::Result<()> {
        self.link.start(pipe_name()?)
    }

    pub fn notify(&self, window: HWND) {
        self.link.notify(window);
    }

    /// 返回连接收件箱的共享引用，供宿主线程在未持有 [`Session`] 锁的情况下等待事件。
    pub fn inbox(&self) -> Arc<Inbox> {
        self.link.inbox()
    }

    // ------------------------------------------------------------ 状态

    /// 返回当前已知的输入模式；尚未与 Server 同步完成时返回 `None`。
    pub fn mode(&self) -> Option<Mode> {
        self.keyboard.mode().copied()
    }

    /// 判断用户或宿主要求的模式切换是否仍未完成。
    pub fn is_switching_mode(&self) -> bool {
        self.mode_request.is_some()
    }

    /// 已发出的输入全部处理后的模式；其中若有 Shift 等可能切换模式的按键，
    /// 或临时英文模式可能随组字结束，则结果未知，返回 `None`。
    pub fn target_mode(&self) -> Option<Mode> {
        match self.mode_request {
            Some((mode, seq)) => {
                let last = self.keyboard.last_switch();
                seq.is_none_or(|seq| seq >= last).then_some(mode)
            }
            None => self.mode().filter(|_| self.keyboard.is_mode_settled()),
        }
    }

    /// 判断当前是否处于稳定态：既没有在途等待处理的按键，也没有尚未写入宿主的编辑内容。
    pub fn is_settled(&self) -> bool {
        self.keyboard.is_settled()
    }

    /// 当前是否无法连接到 Server。
    pub fn is_unavailable(&self) -> bool {
        self.unavailable
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// 返回宿主文档当前所显示内容对应的输入序号 `seq`。
    pub fn shown_seq(&self) -> Seq {
        if self.keyboard.needs_edit() {
            self.written
        } else {
            self.keyboard.applied()
        }
    }

    /// 计算距离下一次需要调用 [`Self::tick`] 的剩余时间，调用方应据此配置更新窗口的定时器。
    pub fn arm(&mut self) -> Option<Duration> {
        self.armed = self.keyboard.deadline();
        self.armed
            .map(|deadline| deadline.saturating_sub(self.now()))
    }

    /// 判断是否存在已超过截止时间但尚未触发 [`Self::tick`] 处理的超时任务。
    #[cfg(test)]
    pub fn is_overdue(&self) -> bool {
        self.keyboard
            .deadline()
            .is_some_and(|deadline| deadline <= self.now())
    }

    #[cfg(test)]
    pub fn keyboard(&self) -> &Keyboard<Host> {
        &self.keyboard
    }

    #[cfg(test)]
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// 仅用于测试：模拟状态机误判连接已断开，但底层命名管道仍保持打开的场景。
    #[cfg(test)]
    pub fn forget_connection(&mut self) {
        self.keyboard.disconnected();
    }

    // ------------------------------------------------------------ 收发

    /// 消费连接队列中已到达的事件，直到得出当前等待按键的处理结果（[`Verdict`]）或队列为空。
    /// 队列为空时检查连接，孤立或停滞则主动重连。
    ///
    /// 期间安全策略可能改变，因此须随后再确认输入框是否允许 Rime。
    pub fn receive(&mut self) -> Option<Verdict> {
        while let Some(event) = self.link.try_next() {
            let verdict = match event {
                Event::Connected => {
                    self.unavailable = false;
                    self.keyboard.connected();
                    None
                }
                Event::Disconnected => {
                    self.disconnected();
                    None
                }
                Event::Unavailable => {
                    self.unavailable = true;
                    None
                }
                Event::Received(received) => self.accept(received),
            };
            self.send();
            if verdict.is_some() {
                return verdict;
            }
        }
        let now = self.now();
        let is_orphaned = self.link.is_open() && self.keyboard.is_orphaned(now);
        if is_orphaned || self.keyboard.is_stalled(now) {
            self.replace_link();
        }
        None
    }

    fn accept(&mut self, received: FromServer) -> Option<Verdict> {
        let message = match received {
            FromServer::Attached {
                session,
                position,
                policy,
                probes,
            } => {
                self.policy = policy;
                self.requests.composition_layout = true;
                ToTip::Attached {
                    session,
                    position,
                    probes,
                }
            }
            FromServer::Update { update, policy } => {
                self.policy = policy;
                ToTip::Update(self.read_update(update))
            }
            FromServer::Synced {
                position,
                mode_indicator,
            } => {
                self.requests.mode_indicator = mode_indicator.or(self.requests.mode_indicator);
                ToTip::Synced(position)
            }
            FromServer::Probed(snapshot) => ToTip::Probed(Snapshot {
                probe: snapshot.probe,
                session: snapshot.session,
                position: snapshot.position,
                composition: snapshot.composition.map(Preedit::new),
                candidates: snapshot.candidates,
            }),
            FromServer::Busy => ToTip::Busy,
            FromServer::Visibility(report) => {
                if self.awaiting_visibility
                    && report.visibility_id == self.visibility_id
                    && let Some(until) = &self.visible_until
                {
                    let limit = input::uptime_ms().saturating_add(input::CANDIDATE_LEASE_MS.into());
                    until.store(report.visible_until_ms.min(limit), Ordering::Release);
                }
                return None;
            }
            FromServer::Candidate(action) => {
                let candidates = Seq(action.candidates_seq);
                self.keyboard
                    .click(candidates, Action::Candidate(action), self.now());
                return None;
            }
            FromServer::Rejected(_) | FromServer::Unknown => return None,
        };
        if let ToTip::Attached { session, .. } = &message
            && !self.keyboard.resumes(session)
        {
            self.lose_mode_request();
        }
        let reports_progress = matches!(
            message,
            ToTip::Attached { .. } | ToTip::Update(_) | ToTip::Synced(_)
        );
        let now = self.now();
        let verdict = self.with_hand(false, |keyboard, hand| keyboard.receive(message, now, hand));
        if reports_progress {
            let keyboard = &self.keyboard;
            self.mode_request
                .take_if(|(_, seq)| seq.is_some_and(|seq| keyboard.is_input_settled(seq)));
        }
        if self.keyboard.take_diverged() {
            self.replace_link();
        }
        verdict
    }

    fn read_update(
        &mut self,
        update: Update<Output, Mode>,
    ) -> Update<Reply<String, Preedit>, Mode> {
        let is_awaited = self.keyboard.awaits(update.seq);
        let result = update.result.map(|Outcome { output, candidates }| {
            if is_awaited {
                self.candidates = output.candidates;
                self.requests.open_emoji_panel |= output.open_emoji_panel;
                self.requests.mode_indicator =
                    output.mode_indicator.or(self.requests.mode_indicator);
            }
            let output = Reply {
                handled: output.handled,
                commit: output.commit,
                preedit: output.composition.map(Preedit::new),
            };
            Outcome { output, candidates }
        });
        Update {
            seq: update.seq,
            cancel: update.cancel,
            result,
            mode: update.mode,
        }
    }

    /// 将 [`Keyboard`] 状态机生成的待发协议消息全部推入发送队列，并在出现更早截止时间时唤醒更新窗口。
    pub fn send(&mut self) {
        while let Some(message) = self.keyboard.next_message(self.now()) {
            let sender = Sender {
                tip: self.id,
                focused: self.focused,
            };
            if !self.link.send(ClientFrame::new(message, sender)) {
                self.disconnected();
            }
        }
        // 语言栏点击等非按键入口不会在返回后主动重新配置定时器，若出现更早的截止时间则唤醒更新窗口统一更新
        let is_unarmed = self
            .keyboard
            .deadline()
            .is_some_and(|deadline| self.armed.is_none_or(|armed| deadline < armed));
        if is_unarmed {
            self.link.wake();
        }
    }

    fn replace_link(&mut self) {
        self.link.replace();
        self.disconnected();
    }

    fn disconnected(&mut self) {
        self.clear_visibility();
        self.policy = Policy::default();
        self.keyboard.disconnected();
    }

    /// 返回当前页候选；Renderer 不会显示窗口时返回 `None`。
    ///
    /// preedit 由 Renderer 显示时，即使没有候选也会显示窗口，因此仍返回空页，由宿主决定显隐。
    pub fn candidates(&self) -> Option<&CandidatePage> {
        let preedit = self.keyboard.preedit()?;
        (preedit.in_renderer.is_some() || !self.candidates.candidates.is_empty())
            .then_some(&self.candidates)
    }

    #[cfg(test)]
    pub fn hides_candidates(&self) -> bool {
        self.hides_candidates
    }

    /// 切换是否隐藏外部候选窗，并在状态变化时重新上报布局以通知 Server。
    pub fn hide_candidates(&mut self, hides: bool) {
        if self.hides_candidates != hides {
            self.hides_candidates = hides;
            self.requests.composition_layout = true;
            if hides {
                // 清空锚点无需读取文档，不能等待宿主批准 edit session
                self.send_layout(Layout {
                    applied_seq: self.shown_seq().0,
                    ..Layout::default()
                });
            }
            self.link.wake();
        }
    }

    pub fn watch_visibility(&mut self, next: Option<&Arc<AtomicU64>>) {
        if self.visible_until.as_ref().map(Arc::as_ptr) != next.map(Arc::as_ptr) {
            self.clear_visibility();
            self.visible_until = next.cloned();
        }
    }

    fn clear_visibility(&mut self) {
        self.awaiting_visibility = false;
        if let Some(until) = &self.visible_until {
            until.store(0, Ordering::Release);
        }
    }

    pub fn send_layout(&mut self, mut layout: Layout) {
        if layout.mode_indicator_id.is_none() {
            if self.hides_candidates {
                layout.anchor = None;
            }
            if self.focused
                && self.link.is_open()
                && layout.anchor.is_some()
                && self.visible_until.is_some()
            {
                if !self.awaiting_visibility {
                    self.visibility_id = self.visibility_id.wrapping_add(1).max(1);
                    self.awaiting_visibility = true;
                }
                layout.visibility_id = self.visibility_id;
            } else {
                self.clear_visibility();
            }
        }
        self.link.send_layout(layout);
    }

    /// TIP 停用时向 Server 发送 `Detach` 通知。
    pub fn detach(&mut self) {
        if !self.link.send(detach()) {
            self.disconnected();
        }
    }

    // ------------------------------------------------------------ 输入

    /// 推进状态机时间逻辑（详见 [`Keyboard::tick`]）。
    ///
    /// 返回 [`Tick::NeedsWrite`] 时，调用方须请求宿主同步写入一次，再以其中的 [`Batch`] 重新调用。
    /// `is_admitted` 含义见 [`Self::with_hand`]。
    ///
    /// 不在此发送消息：发送失败会重置安全策略，使先前对输入框的判断失效。调用方须随后调用
    /// [`Self::key_down`] 或 [`Self::send`]。
    pub fn tick(&mut self, is_admitted: bool, tried: Option<Batch>) -> Tick {
        let now = self.now();
        let tick = self.with_hand(is_admitted, |keyboard, hand| {
            keyboard.tick(now, hand, tried)
        });
        self.renew_mode_request();
        tick
    }

    /// 推进状态机，并允许它接管回调中的按键。
    ///
    /// `is_admitted` 为 `false` 时宿主仍可能拒绝 Rime，字母须留待放行，仅控制键和选词键可被接管。
    fn with_hand<Answer>(
        &mut self,
        is_admitted: bool,
        advance: impl FnOnce(&mut Keyboard<Host>, &mut Option<Key>) -> Answer,
    ) -> Answer {
        let is_letter = |key: &Key| key.kind() == KeyKind::Letter;
        if !is_admitted && self.hand.as_ref().is_some_and(is_letter) {
            advance(&mut self.keyboard, &mut None)
        } else {
            advance(&mut self.keyboard, &mut self.hand)
        }
    }

    /// 记录正在回调中的按键并返回之前的，回调结束时须恢复。
    pub fn hold(&mut self, key: Option<Key>) -> Option<Key> {
        std::mem::replace(&mut self.hand, key)
    }

    /// 回调中的按键是否仍待处理；状态机可能已在处理超时或消息时接管了它。
    pub fn is_holding(&self) -> bool {
        self.hand.is_some()
    }

    /// 将回调中的按键交给状态机；已被接管时返回 `None`。
    pub fn key_down(&mut self, is_private: bool) -> Option<Verdict> {
        let key = self.hand.take().map(|key| key.with_privacy(is_private));
        let verdict = key.map(|key| self.keyboard.key_down(key, self.now()));
        self.send();
        verdict
    }

    pub fn stop_waiting(&mut self) -> Verdict {
        let verdict = self.keyboard.stop_waiting(self.now());
        self.send();
        verdict
    }

    pub fn take_back_key(&mut self) -> bool {
        self.keyboard.take_back_key()
    }

    /// 记录未送入状态机而直接放行给宿主的按键按下，确保后续按键抬起能配对放行。
    pub fn passed_down(&mut self, code: Code) {
        self.keyboard.passed_down(code);
    }

    /// 处理按键抬起事件，返回是否应将该事件放行给宿主。
    pub fn key_up(&mut self, key: Key) -> bool {
        let passes = self.keyboard.key_up(&key.code, key.into(), self.now());
        self.send();
        passes
    }

    pub fn modifier_down(&mut self, key: Key, is_repeat: bool) {
        self.renew_mode_request();
        self.keyboard
            .modifier_down(key.code, key.into(), is_repeat, self.now());
        self.send();
    }

    /// 按用户或宿主的要求切换模式，取代先前尚未完成的要求，直到 Server 处理完成。
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode_request = Some((mode, None));
        self.renew_mode_request();
        self.send();
    }

    /// 新会话不会执行旧会话中的请求；首次连接时，仍在等待的请求则照常发出，只丢失已取消的。
    fn lose_mode_request(&mut self) {
        let is_first = !self.keyboard.has_session();
        let keyboard = &self.keyboard;
        if let Some((_, seq)) = &mut self.mode_request {
            seq.take_if(|seq| !is_first || keyboard.is_input_settled(*seq));
        }
    }

    /// 请求尚未发出，或因更换 session 等原因丢失时，生成新的 `E` 事件（见 WeaselIpc），不复用已取消的 seq。
    ///
    /// 其他已取消的请求仍会由 Server 按序执行（断线恢复后亦会补发），重发会覆盖用户随后按 Shift 的切换。
    fn renew_mode_request(&mut self) {
        let Some((mode, seq)) = self.mode_request else {
            return;
        };
        if seq.is_some_and(|seq| !self.keyboard.is_input_settled(seq)) {
            return;
        }
        let seq = self.keyboard.event(Action::SetMode(mode), self.now());
        self.mode_request = Some((mode, seq));
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.link.set_wanted(focused);
        self.keyboard.set_focused(focused, self.now());
        if focused && self.focused {
            // 在已聚焦状态下直接切换到另一个输入框时，先向 Server 上报失焦再上报聚焦，以便服务端重置焦点状态
            self.report_focus(false);
        }
        self.report_focus(focused);
    }

    fn report_focus(&mut self, focused: bool) {
        if !focused {
            self.clear_visibility();
        }
        self.focused = focused;
        // 即使没有需要取消的 composition，也要发送 Sync 让 Server 及时感知焦点变化
        self.keyboard.sync();
        self.send();
    }

    // ------------------------------------------------------------ 写入宿主

    pub fn needs_edit(&self) -> bool {
        self.keyboard.needs_edit() || self.needs_redraw()
    }

    /// 判断已写入的 preedit 是否因候选窗显隐变化而需要移入或移出文档。
    fn needs_redraw(&self) -> bool {
        self.is_inline
            .is_some_and(|is_inline| is_inline != self.hides_candidates)
    }

    pub fn edit(&mut self) -> Option<Edit<String, Preedit>> {
        let edit = self.keyboard.edit().or_else(|| {
            self.needs_redraw().then(|| Edit {
                text: String::new(),
                preedit: self.keyboard.preedit().cloned(),
            })
        });
        self.written = self.keyboard.applied();
        let mut edit = edit?;
        self.is_inline = edit
            .preedit
            .as_ref()
            .and_then(|preedit| preedit.in_renderer.as_ref())
            .map(|_| self.hides_candidates);
        if self.hides_candidates {
            edit.preedit = edit.preedit.map(Preedit::into_inline);
        }
        Some(edit)
    }

    /// 正文已提交但新建 composition 失败时调用，保留新 preedit 待重试并重置内联状态。
    pub fn preedit_refused(&mut self) {
        self.keyboard.preedit_refused();
        self.is_inline = None;
    }

    /// 取出下一个待通过 `SendInput` 补发的按键，并分配跨会话唯一的标记。
    pub fn next_key(&mut self) -> Option<(u16, Key)> {
        // 重新激活会重建状态机，仍在系统队列中的旧按键不能与新按键共用标记
        static NEXT_TAG: AtomicU16 = AtomicU16::new(1);
        let (id, key) = self.keyboard.next_key()?;
        let tag = NEXT_TAG.update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(1).unwrap_or(1)
        });
        self.pending_replay = Some((tag, id));
        Some((tag, key))
    }

    /// 核对通过 `SendInput` 回流的补发按键标记；仅当与当前在途补发一致时通知状态机并返回 `true`。
    pub fn key_returned(&mut self, tag: u16) -> bool {
        self.pending_replay
            .take_if(|(pending, _)| *pending == tag)
            .is_some_and(|(_, id)| self.keyboard.key_returned(id))
    }

    /// 离开当前输入上下文并清理待办请求，返回收尾时需写入宿主的文本；仅 `ended_by_host` 为 `true` 时保留排队待提交的文本。
    pub fn leave(&mut self, ended_by_host: bool) -> Option<String> {
        self.clear_visibility();
        self.requests = Requests::default();
        self.pending_replay = None;
        self.is_inline = None;
        let text = if ended_by_host {
            self.keyboard.terminate()
        } else {
            self.keyboard.leave()
        };
        self.send();
        text
    }

    /// 仅当所有待写文本均已应用到宿主时，才取出并清空延后的 UI/布局请求。
    pub fn take_requests(&mut self) -> Requests {
        if self.needs_edit() {
            Requests::default()
        } else {
            std::mem::take(&mut self.requests)
        }
    }

    fn now(&self) -> keyboard::Time {
        self.started.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn current_and_fresh_report(id in 2..u64::MAX, delay in 1..3000u64) {
            let mut session = Session::new(None);
            let until = Arc::new(AtomicU64::new(0));
            session.watch_visibility(Some(&until));
            session.visibility_id = id;
            session.awaiting_visibility = true;
            let now = input::uptime_ms();
            let report = |visibility_id, visible_until_ms| FromServer::Visibility(
                input::proto::Visibility {visibility_id, visible_until_ms});
            session.accept(report(id-1, now + delay));
            proptest::prop_assert_eq!(until.load(Ordering::Acquire), 0, "CurrentReport");
            session.accept(report(id, now));
            proptest::prop_assert!(until.load(Ordering::Acquire) <= now, "FreshReport");
            session.accept(report(id, now + delay));
            proptest::prop_assert_eq!(until.load(Ordering::Acquire), now + delay);
            session.disconnected();
            session.accept(report(id, now + delay));
            proptest::prop_assert_eq!(until.load(Ordering::Acquire), 0, "CurrentReport");
        }
    }

    #[test]
    fn cursor_is_moved_to_a_character_boundary() {
        for (cursor, expected) in [(0, 0), (1, 1), (2, 1), (3, 3), (4, 4), (u32::MAX, 4)] {
            let preedit = Preedit::new(input::Composition {
                preedit: "a😀b".into(),
                cursor_utf16: cursor,
                raw_input: String::new(),
                renderer_preedit: None,
            });
            assert_eq!(preedit.cursor_utf16, expected);
        }
    }
}
