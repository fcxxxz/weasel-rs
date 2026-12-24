//! TIP 端的协议收发状态机：负责为输入分配 `seq`、维护待确认队列、在断线重连后补发输入以及推进取消水位。
//!
//! 本模块只负责维护 TIP 与 Server 之间的协议状态一致性；按键何时等待、超时放弃或放行给宿主，
//! 以及如何将结果写入宿主，由上层 [`crate::keyboard::Keyboard`] 决定。

use alloc::{collections::VecDeque, vec::Vec};
use core::{borrow::Borrow, mem, time::Duration};

use crate::{
    message::{
        Attach, Input, Outcome, Position, ProbeId, Progress, Seq, Snapshot, ToServer, Update,
        WINDOW,
    },
    server::BUSY_INTERVAL,
};

/// 等待 Server 响应且无任何进展的超时阈值，超过后应断开并重建连接。
///
/// 多个 TIP 共用同一个引擎线程，排队耗时可能较长；期间 Server 会按 [`BUSY_INTERVAL`] 定期发送
/// `Busy` 通知，因此这里只需要留出容忍 `Busy` 通知延迟的余量。
pub const PROGRESS_LIMIT: Duration = BUSY_INTERVAL.saturating_mul(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Down,
    /// 已发送 `Attach`，在收到 `Attached` 回复前不发送其他消息。
    Attaching,
    Up,
}

/// 尚未收到回复的 `Probe` 请求。
#[derive(Clone, Copy, Debug)]
struct Probe {
    id: ProbeId,
    /// 发出 `Probe` 后又发生了新输入、取消或焦点变化，收到回复后应忽略。
    is_stale: bool,
}

/// 已发出且正在等待 Server 返回结果的输入。
#[derive(Clone, Debug)]
struct Pending<Entry> {
    seq: Seq,
    entry: Entry,
}

/// `Entry` 可携带本地元数据，首次发送与重连补发都只取其中的 `Action`。
#[derive(Clone, Debug)]
pub struct Client<SessionId, Action, Mode, Entry = Action> {
    phase: Phase,
    session: Option<SessionId>,
    /// 待发消息队列。上限为所有未确认输入加上 `Attach`、一条 `Sync`，以及可能存在的一条 `Probe` 及其前置 `Sync`。
    outgoing: VecDeque<ToServer<SessionId, Action, Mode>>,

    /// 最近一次分配的输入序号。
    last: Seq,
    pending: VecDeque<Pending<Entry>>,
    /// 已被本地取消但 Server 尚未处理的输入；恢复原 session 时按序补发。
    void: VecDeque<Pending<Action>>,

    cancel: Seq,
    /// Server 已确认处理到的取消水位。
    confirmed: Seq,
    applied: Seq,

    /// 最近一次获知的输入法模式。
    mode: Option<Mode>,
    /// 单调递增的进展计数，详见 [`Self::steps`]。
    steps: u64,

    /// 当前连接的 Server 是否支持 `Probe`。
    probes: bool,
    probe: Option<Probe>,
    last_probe: ProbeId,
}

impl<SessionId, Action, Mode> Default for Client<SessionId, Action, Mode> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<SessionId, Action, Mode> Client<SessionId, Action, Mode> {
    /// 创建客户端状态机。默认直接保存动作，使调用方能从入队参数推断动作类型。
    pub fn new(mode: Option<Mode>) -> Self {
        Self::with_entries(mode)
    }
}

impl<SessionId, Action, Mode, Entry> Client<SessionId, Action, Mode, Entry> {
    pub(crate) fn with_entries(mode: Option<Mode>) -> Self {
        Self {
            phase: Phase::default(),
            session: None,
            outgoing: VecDeque::new(),
            last: Seq::default(),
            pending: VecDeque::new(),
            void: VecDeque::new(),
            cancel: Seq::default(),
            confirmed: Seq::default(),
            applied: Seq::default(),
            mode,
            steps: 0,
            probes: false,
            probe: None,
            last_probe: ProbeId::default(),
        }
    }
}

impl<SessionId, Action, Mode, Entry> Client<SessionId, Action, Mode, Entry>
where
    SessionId: Clone + Eq,
    Action: Clone,
    Mode: Clone,
    Entry: Borrow<Action>,
{
    // ------------------------------------------------------------ 状态

    /// 判断未确认输入数是否已达 [`WINDOW`] 上限；返回 `true` 时不能再调用 [`Self::queue`] 或 [`Self::pass`]。
    pub fn is_full(&self) -> bool {
        self.remaining_slots() == 0
    }

    pub(crate) fn remaining_slots(&self) -> usize {
        WINDOW.saturating_sub(self.pending.len() + self.void.len())
    }

    /// 判断 Server 确认的取消水位是否仍落后于本地最新的取消水位。
    pub fn is_behind(&self) -> bool {
        self.confirmed < self.cancel
    }

    /// 判断 Server 是否已处理到取消水位 `seq`。
    pub fn is_cancel_confirmed(&self, seq: Seq) -> bool {
        self.confirmed >= seq
    }

    pub fn is_attached(&self) -> bool {
        self.phase == Phase::Up
    }

    pub fn is_down(&self) -> bool {
        self.phase == Phase::Down
    }

    pub fn is_probing(&self) -> bool {
        self.probe.is_some()
    }

    /// 判断两端是否均无未完成输入且支持 `Probe`，即是否满足发起状态核对的前提。
    pub fn can_probe(&self) -> bool {
        self.probes
            && self.phase == Phase::Up
            && !self.has_pending()
            && self.void.is_empty()
            && !self.is_behind()
            && !self.is_probing()
    }

    /// 判断当前是否有等待 Server 响应的请求（用于停滞检测）。连接空闲时不要求回复，因此无需心跳。
    pub fn needs_reply(&self) -> bool {
        match self.phase {
            Phase::Down => false,
            Phase::Attaching => true,
            Phase::Up => {
                self.has_pending() || !self.void.is_empty() || self.is_behind() || self.is_probing()
            }
        }
    }

    /// 返回进展计数。每当 Server 推进输入结果、取消水位或发送 `Busy` 时递增；重复或过时消息不会增加该值。
    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn pending(&self) -> impl Iterator<Item = &Entry> {
        self.pending.iter().map(|p| &p.entry)
    }

    pub(crate) fn last_seq(&self) -> Seq {
        self.last
    }

    /// 判断当前队首正在等待结果的输入是否恰好为 `seq`。
    pub fn awaits(&self, seq: Seq) -> bool {
        self.pending.front().is_some_and(|oldest| oldest.seq == seq)
    }

    /// 判断 `seq` 是否已被取消（不大于当前取消水位）。
    pub fn is_void(&self, seq: Seq) -> bool {
        seq <= self.cancel
    }

    /// 判断 `seq` 是否已经结束，即既不在待结果队列中，也不在待确认的已取消集合中。
    pub fn is_settled(&self, seq: Seq) -> bool {
        let is_pending = self.pending.iter().any(|pending| pending.seq == seq);
        !is_pending && !self.void.iter().any(|void| void.seq == seq)
    }

    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_known(&self, session: &SessionId) -> bool {
        self.session.as_ref() == Some(session)
    }

    pub fn is_replaced_by(&self, session: &SessionId) -> bool {
        self.session.as_ref().is_some_and(|known| known != session)
    }

    /// 返回 TIP 已应用结果的最后一个输入序号。
    pub fn applied(&self) -> Seq {
        self.applied
    }

    /// 返回最近获知的输入法模式；`None` 表示尚未从 Server 收到模式信息。
    pub fn mode(&self) -> Option<&Mode> {
        self.mode.as_ref()
    }

    // ------------------------------------------------------------ 输入

    /// 分配新 `seq` 并入队一条等待结果的输入。
    pub fn queue(&mut self, entry: Entry) -> Seq {
        let pending = Pending {
            seq: self.next_seq(),
            entry,
        };
        self.send(ToServer::Input(self.input(&pending)));
        let seq = pending.seq;
        self.pending.push_back(pending);
        seq
    }

    /// 发出一个已直接放行给宿主的按键，让引擎同步模式或按键开关，并忽略其输出结果。
    ///
    /// 该操作会将之前的待处理输入一并取消，因此只能在队列中仅剩无输出事件时调用。
    pub fn pass(&mut self, action: Action) -> Seq {
        let seq = self.next_seq();
        self.void_pending();
        self.cancel = seq;
        if self.session.is_some() {
            self.void.push_back(Pending {
                seq,
                entry: action.clone(),
            });
        }
        self.send(ToServer::Input(Input {
            seq,
            progress: self.progress(),
            action,
        }));
        seq
    }

    /// 取消全部待处理输入，推进取消水位并触发 `Sync`，按顺序交还原记录。
    pub fn cancel(&mut self) -> Vec<Entry> {
        let events = self.void_pending();
        self.cancel = self.last;
        self.outdate_probe();
        self.sync();
        events
    }

    /// 单独发送一次 `Sync` 同步进度。队列中只有最新一条 `Sync` 有效，因此会合并未发出的旧 `Sync`，
    /// 但不会跨过尚未发出的 `Probe`（`Probe` 之前的 `Sync` 必须先被处理）。
    pub fn sync(&mut self) {
        let probe = self
            .outgoing
            .iter()
            .rposition(|message| matches!(message, ToServer::Probe(_)));
        let mut later = self.outgoing.split_off(probe.map_or(0, |probe| probe + 1));
        later.retain(|message| !matches!(message, ToServer::Sync(_)));
        self.outgoing.append(&mut later);
        self.send(ToServer::Sync(self.progress()));
    }

    /// 发起一次两端状态核对；调用前应先确认 [`Self::can_probe`] 为 `true`。
    pub fn probe(&mut self) {
        self.last_probe.0 += 1;
        let id = self.last_probe;
        self.probe = Some(Probe {
            id,
            is_stale: false,
        });
        self.send(ToServer::Probe(id));
    }

    /// 标记当前在途的 `Probe` 已过期（例如焦点离开或新按键到达后，其快照已无法代表最新状态）。
    pub fn outdate_probe(&mut self) {
        if let Some(probe) = &mut self.probe {
            probe.is_stale = true;
        }
    }

    /// 处理 Server 返回的 `Probe` 快照。`is_same_view` 表示两端当前的 `composition` 和候选列表视图一致。
    /// 返回 `None` 表示该快照不匹配或已过期、应忽略；返回 `Some(bool)` 表示两端状态是否一致。
    ///
    /// 输入法模式可能由其他 TIP 修改，不视为状态分歧，一致时直接采纳快照中的最新模式。
    pub fn probed<Composition>(
        &mut self,
        snapshot: Snapshot<SessionId, Composition, Mode>,
        is_same_view: bool,
    ) -> Option<bool> {
        let probe = self.probe.take_if(|probe| probe.id == snapshot.probe)?;
        if probe.is_stale {
            return None;
        }
        let Position { cancel, last, mode } = snapshot.position;
        // 本地推进的取消水位可能从未发到 Server，因此允许 Server 记录的 last 小于 cancel
        let is_same = is_same_view
            && self.session == Some(snapshot.session)
            && self.cancel == cancel
            && self.applied.max(self.cancel) == last.max(cancel);
        if is_same {
            self.mode = Some(mode);
        }
        Some(is_same)
    }

    /// 两端状态已确认分歧：断开当前连接、丢弃当前会话 ID，并取消所有待处理输入，下次连接时新建会话。
    pub fn abandon_session(&mut self) {
        self.disconnected();
        self.session = None;
        self.void.clear();
        self.cancel();
    }

    // ------------------------------------------------------------ 连接

    /// 取出下一条待发送给 Server 的消息。
    pub fn next_message(&mut self) -> Option<ToServer<SessionId, Action, Mode>> {
        self.outgoing.pop_front()
    }

    pub fn connected(&mut self) {
        self.disconnected();
        self.phase = Phase::Attaching;
        self.steps += 1;
        self.outgoing.push_back(ToServer::Attach(Attach {
            session: self.session.clone(),
            progress: self.progress(),
            mode: self.mode.clone(),
        }));
    }

    pub fn disconnected(&mut self) {
        self.phase = Phase::Down;
        self.outgoing.clear();
        self.probe = None;
        self.probes = false;
    }

    /// 处理 Server 返回的 `Attached`。
    ///
    /// 若恢复了原有会话，则按序补发 Server 尚未处理的输入（包括已取消的）并返回 `None`；
    /// 若 Server 分配了新会话，则取消所有旧待处理输入且不补发（避免旧输入混入新会话），
    /// 并按顺序交还这些尚未得到结果的记录。
    pub fn attached(
        &mut self,
        session: SessionId,
        position: Position<Mode>,
        probes: bool,
    ) -> Option<Vec<Entry>> {
        self.steps += u64::from(self.phase == Phase::Attaching);
        let replaced = self.is_replaced_by(&session);
        self.session = Some(session);
        self.phase = Phase::Up;
        self.probes = probes;
        self.mode = Some(position.mode);

        if replaced {
            let events = self.cancel();
            self.confirmed = self.cancel;
            // 新会话从未收到过旧会话的已取消输入，直接清空待确认集合
            self.void.clear();
            return Some(events);
        }
        self.settle_void(position.last);
        // 取消水位随 `Attach` 送达，但已取消的输入可能尚未处理
        if self.void.is_empty() {
            self.confirm(position.cancel);
        }
        // 已取消的输入序号都小于仍在等待的输入
        let void = self.void.iter().map(|void| self.input(void));
        let pending = self.pending.iter().map(|pending| self.input(pending));
        let unseen: Vec<_> = void
            .chain(pending)
            .filter(|input| input.seq > position.last)
            .map(ToServer::Input)
            .collect();
        self.outgoing.extend(unseen);
        self.sync();
        None
    }

    pub fn synced(&mut self, position: Position<Mode>) {
        self.mode = Some(position.mode);
        self.confirm(position.cancel);
        // `Sync` 排在已取消的输入之后
        self.settle_void(position.cancel.min(self.cancel));
    }

    /// 收到 Server 的 `Busy` 通知，推进进展计数以延长停滞判定。
    pub fn busy(&mut self) {
        self.steps += 1;
    }

    /// 处理 Server 返回的 `Update`。若该输入有效且与队首匹配则返回其结果，已取消或过期则返回 `None`。
    pub fn updated<Output>(&mut self, update: Update<Output, Mode>) -> Option<Outcome<Output>> {
        self.updated_with_entry(update).map(|(outcome, _)| outcome)
    }

    pub(crate) fn updated_with_entry<Output>(
        &mut self,
        update: Update<Output, Mode>,
    ) -> Option<(Outcome<Output>, Entry)> {
        self.mode = Some(update.mode);
        self.confirm(update.cancel);
        self.settle_void(update.seq);

        // 仅当 TIP 本地已取消该输入时才忽略结果；Server 不能擅自取消仍在等待中的输入
        let outcome = update.result?;
        let pending = self
            .pending
            .pop_front_if(|oldest| oldest.seq == update.seq)?;
        self.applied = update.seq;
        self.steps += 1;
        Some((outcome, pending.entry))
    }

    // ------------------------------------------------------------ 内部

    fn next_seq(&mut self) -> Seq {
        self.outdate_probe();
        self.last.0 += 1;
        self.last
    }

    fn void_pending(&mut self) -> Vec<Entry> {
        let pending = mem::take(&mut self.pending);
        // 尚无 session 时无法补发
        if self.session.is_some() {
            self.void.extend(pending.iter().map(|pending| Pending {
                seq: pending.seq,
                entry: pending.entry.borrow().clone(),
            }));
        }
        pending.into_iter().map(|pending| pending.entry).collect()
    }

    fn confirm(&mut self, cancel: Seq) {
        let cancel = cancel.min(self.cancel);
        self.steps += u64::from(cancel > self.confirmed);
        self.confirmed = self.confirmed.max(cancel);
    }

    /// 清理序号不大于 `seq` 的已取消记录，表示 Server 已处理到该位置。
    fn settle_void(&mut self, seq: Seq) {
        let before = self.void.len();
        self.void.retain(|void| void.seq > seq);
        self.steps += u64::from(self.void.len() < before);
    }

    fn input<Recorded: Borrow<Action>>(&self, pending: &Pending<Recorded>) -> Input<Action> {
        Input {
            seq: pending.seq,
            progress: self.progress(),
            action: pending.entry.borrow().clone(),
        }
    }

    fn progress(&self) -> Progress {
        Progress {
            cancel: self.cancel,
            applied: self.applied,
        }
    }

    /// 仅在连接已就绪（`Phase::Up`）时入队发送；未就绪时的状态会在后续 `Attach` 与补发阶段统一同步。
    fn send(&mut self, message: ToServer<SessionId, Action, Mode>) {
        if self.phase == Phase::Up {
            self.outgoing.push_back(message);
        }
    }
}
