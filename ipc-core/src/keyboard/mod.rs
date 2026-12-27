//! TIP 端的按键状态机：决定每个按键是等待引擎、超时放弃还是直接放行给宿主，并管理写入宿主的顺序。
//! 对应 `WeaselIpc.tla` 中的 TIP 逻辑，超时规则对应 `WeaselIpcTimed.tla`。
//!
//! 调用方负责提供单调时钟、收发 IPC 消息以及对接 TSF 宿主回调。每次按键回调的处理流程如下：
//!
//! 1. 将已收到的 Server 消息全部交给 [`Keyboard::receive`]，再调用 [`Keyboard::tick`]；
//!    这两步都可能直接接管并消费正在回调中的按键；
//! 2. 如果回调中的按键未被消费，再交给 [`Keyboard::key_down`]；
//! 3. 如果返回 [`Verdict::Wait`]，宿主线程按返回的时限同步等待，期间继续投递收到的消息，
//!    等待超时后调用 [`Keyboard::stop_waiting`]。
//!
//! 每次状态更新后，调用方都应排空 [`Keyboard::next_message`] 并发送；若 [`Keyboard::is_stalled`]
//! 为 `true`，则断开并重建连接。宿主批准编辑时写入 [`Keyboard::edit`]，然后通过
//! [`Keyboard::next_key`] 补发排队中的按键。

mod output;

use alloc::{collections::BTreeMap, vec::Vec};
use core::{borrow::Borrow, mem, time::Duration};

pub use output::{Batch, Edit, OUTPUT_TIMEOUT};
use output::{Item, Outputs};

use crate::{
    client::{Client, PROGRESS_LIMIT},
    key_pair::KeyPair,
    message::{Seq, Snapshot, ToServer, ToTip, WINDOW},
    server::WORK_LIMIT,
};

/// 字母与选字键的同步等待上限。
pub const FAST_WAIT: Duration = Duration::from_millis(30);
/// 控制键与组合键的同步等待上限。
pub const SLOW_WAIT: Duration = Duration::from_millis(100);
/// 队首未决按键等待引擎结果的超时上限，超过后放弃等待并进入 `bypass` 模式。
pub const GIVE_UP: Duration = Duration::from_millis(2500);
/// 进入 `bypass` 模式后，无按键输入持续达到该空闲间隔即视为词边界，可以恢复正常输入。
pub const PAUSE: Duration = Duration::from_millis(500);
/// 窗口处于聚焦状态时，检查孤立连接的周期，以及连续空闲后触发 `Probe` 核对的等待间隔。
pub const INSPECT_INTERVAL: Duration = Duration::from_secs(5);
/// `Probe` 请求等待回复的超时上限，超过后应重建连接；[`ToTip::Busy`] 不会延长该期限。
///
/// 当引擎前方积压了大量其他 TIP 的任务时，健康连接也可能触发该超时，此时重建连接并续接原会话即可。
pub const PROBE_LIMIT: Duration = WORK_LIMIT.saturating_mul(3);
/// 待写入宿主的队列容量上限；必须大于 [`WINDOW`]，确保输出队列为空时总能接纳新按键。
pub const OUTPUT_CAPACITY: usize = 2 * WINDOW;
/// 长按字母自动重复时在 [`WINDOW`] 中预留的空位，用于容纳本键释放和下一个按键的按下、释放。
const REPEAT_RESERVE: usize = 3;

/// 以调用方选定起点为准的单调时间戳。
pub type Time = Duration;

/// 文本抽象类型，状态机仅执行拼接和判等，不解析具体字符内容。
pub trait Text: Clone + Default + PartialEq + Extend<Self> {}

impl<Content: Clone + Default + PartialEq + Extend<Self>> Text for Content {}

/// 组合状态中的预编辑（preedit）内容。
pub trait Preedit: Clone + PartialEq {
    type Text;

    /// 返回用户实际键入的原始输入文本。
    fn raw(&self) -> Self::Text;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// 可参与组词的字母键，原样输出为 [`Key::text`]。
    Letter,
    /// 其他可打印字符（如空格、数字、标点），处于组合状态时可能用于选词；原样输出为 [`Key::text`]。
    Pick,
    /// 可通过模拟按键补发的控制键（如 Enter、方向键）。
    Control,
    /// 携带 Ctrl、Alt 或 Win 的组合快捷键。补发时修饰键可能已释放，因此不能补发。
    Combo,
}

pub trait Key: Clone {
    /// 物理按键标识（用于按下和释放配对）。
    type Code: Clone + Ord;
    type Text;

    fn code(&self) -> Self::Code;
    fn kind(&self) -> KeyKind;
    /// 本次按下是否为系统自动重复。
    fn is_repeat(&self) -> bool;
    /// 该按键不经输入法转换、直接上屏时对应的原始文本。
    fn text(&self) -> Self::Text;
}

/// TIP 侧状态机所需的具体业务类型集合。
pub trait Types {
    type SessionId: Clone + Eq;
    type Action: Clone;
    type Mode: Clone;
    type Text: Text;
    type Key: Key<Text = Self::Text> + Into<Self::Action>;
    type Preedit: Preedit<Text = Self::Text>;

    /// 判断当前模式是否为英文直通模式（引擎不拦截字母键，由宿主直接输入）。
    fn is_english(mode: &Self::Mode) -> bool;
}

/// 引擎处理单条输入后的输出：先提交 `commit`，再更新显示的 `preedit`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply<Text, Preedit> {
    /// 为 `false` 表示引擎未消费该按键，应在提交 `commit` 之后将按键本身放行或补发给宿主。
    pub handled: bool,
    pub commit: Text,
    pub preedit: Option<Preedit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "`NeedsWrite` 须先尝试写入"]
pub enum Tick {
    Done,
    /// 这批正文已到期，丢弃前须先尝试写入。
    NeedsWrite(Batch),
}

/// [`Keyboard::key_down`] 或 [`Keyboard::stop_waiting`] 对本次按键按下的处置决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 直接放行给宿主原生处理。
    Pass,
    /// 队列前方还有未写入宿主的内容。调用方应先请求宿主同步提交编辑，再调用
    /// [`Keyboard::take_back_key`] 决定是直接放行给宿主，还是留待后续补发。
    PassOnceWritten,
    /// 由输入法消费该按键，不放行给宿主。
    Eat,
    /// 在指定时限内同步等待 Server 回复。
    Wait(Duration),
}

/// 已发往 Server、正在等待结果的本地输入记录。
#[derive(Clone, Debug)]
struct Entry<Action, Key> {
    action: Action,
    input: Input<Key>,
    since: Time,
}

impl<Action, Key> Entry<Action, Key> {
    fn is_key(&self) -> bool {
        matches!(self.input, Input::Key { .. })
    }
}

impl<Action, Key> Borrow<Action> for Entry<Action, Key> {
    fn borrow(&self) -> &Action {
        &self.action
    }
}

#[derive(Clone, Debug)]
enum Input<Key> {
    Key {
        key: Key,
        /// 按下该键时，TIP 已确认处于英文模式。
        english: bool,
    },
    Click,
    /// 不预留输出位置的控制事件（如按键释放、模式切换）。
    Event,
}

type Incoming<Host> = ToTip<
    <Host as Types>::SessionId,
    Reply<<Host as Types>::Text, <Host as Types>::Preedit>,
    <Host as Types>::Preedit,
    <Host as Types>::Mode,
>;
type Outgoing<Host> =
    ToServer<<Host as Types>::SessionId, <Host as Types>::Action, <Host as Types>::Mode>;
type PendingInput<Host> = Entry<<Host as Types>::Action, <Host as Types>::Key>;

pub struct Keyboard<Host: Types> {
    client: Client<Host::SessionId, Host::Action, Host::Mode, PendingInput<Host>>,
    /// 宿主拒绝前序文本时，禁止补发当时已入队的控制键。
    muted_through: Seq,
    /// 宿主线程当前是否正阻塞等待 `pending` 中唯一的按键。
    waiting: bool,
    /// 是否处于放弃等待的直通模式（`bypass`）；该模式下新按键直接放行给宿主。
    bypass: bool,

    preedit: Option<Host::Preedit>,
    /// 最近一次有效回复的候选列表版本；无 composition 时为 `None`。
    candidates: Option<Seq>,
    outputs: Outputs<Host::Key, Host::Text, Host::Preedit>,
    /// 收到新会话替换的 `Attached` 时，若宿主线程仍在等待且需先消费按键，则暂存到等待结束后处理。
    postponed: Option<Incoming<Host>>,

    /// 已发送给引擎按下事件、尚未收到释放事件的按键映射（物理键 -> 输入 `seq`）。
    held: BTreeMap<<Host::Key as Key>::Code, Seq>,
    pairs: KeyPair<<Host::Key as Key>::Code>,
    /// 最近一次可能改变输入法模式的输入序号。
    last_switch: Seq,
    /// 最近一次可能结束组合状态的取消水位；临时英文模式会随组合状态一同结束。
    last_reset: Seq,
    last_key: Time,
    /// 记录对端开始无进展的时刻及当时的 [`Client::steps`]，用于检测连接停滞。
    unanswered: Option<(Time, u64)>,
    /// 上次检查连接或窗口获得焦点的时刻；失去焦点时为 `None`，暂停连接巡检与 `Probe`。
    inspected: Option<Time>,
    /// 两端持续满足可 `Probe` 条件的起始时刻。
    idle: Option<Time>,
    /// 最近一次发出 `Probe` 请求的时刻。
    probed: Time,
    /// 标记两端状态已发生分歧，当前连接必须弃用并重建。
    diverged: bool,
}

impl<Host: Types> Keyboard<Host> {
    /// 创建键盘状态机。`mode` 为之前获知的输入法模式，将在新建会话时传给 Server。
    pub fn new(mode: Option<Host::Mode>) -> Self {
        Self {
            client: Client::with_entries(mode),
            muted_through: Seq::default(),
            waiting: false,
            bypass: false,
            preedit: None,
            candidates: None,
            outputs: Outputs::default(),
            postponed: None,
            held: BTreeMap::new(),
            pairs: KeyPair::default(),
            last_switch: Seq::default(),
            last_reset: Seq::default(),
            last_key: Time::ZERO,
            unanswered: None,
            inspected: None,
            idle: None,
            probed: Time::ZERO,
            diverged: false,
        }
    }

    // ------------------------------------------------------------ 状态

    pub fn mode(&self) -> Option<&Host::Mode> {
        self.client.mode()
    }

    pub fn preedit(&self) -> Option<&Host::Preedit> {
        self.preedit.as_ref()
    }

    /// 返回 TIP 已应用结果的最后一个输入序号。
    pub fn applied(&self) -> Seq {
        self.client.applied()
    }

    /// 返回待写入或待补发给宿主的队列长度。
    pub fn output_len(&self) -> usize {
        self.outputs.len()
    }

    pub fn has_pending(&self) -> bool {
        self.client.has_pending()
    }

    /// 判断状态机是否已完全稳定：没有待写入或待补发的输出，也没有等待结果的按键或点击。
    pub fn is_settled(&self) -> bool {
        self.outputs.is_empty()
            && !self.needs_edit()
            && self
                .client
                .pending()
                .all(|p| matches!(p.input, Input::Event))
    }

    /// 判断下一个收到的回复如果对应 `seq`，是否会被状态机采纳。
    pub fn awaits(&self, seq: Seq) -> bool {
        self.client.awaits(seq)
    }

    /// 判断连接到 `session` 时是否恢复原 session。
    pub fn resumes(&self, session: &Host::SessionId) -> bool {
        self.client.is_known(session)
    }

    pub fn has_session(&self) -> bool {
        self.client.has_session()
    }

    pub fn last_switch(&self) -> Seq {
        self.last_switch
    }

    /// 判断已发出的输入和取消是否都不会再改变 [`Self::mode`]。
    ///
    /// 组合期间切换的英文模式可能只是临时的，随组合状态结束而恢复。
    pub fn is_mode_settled(&self) -> bool {
        let may_end_composition = self.preedit.is_some() && self.client.has_pending();
        self.client.is_settled(self.last_switch)
            && self.client.is_cancel_confirmed(self.last_reset)
            && !(may_end_composition && self.client.mode().is_some_and(Host::is_english))
    }

    /// 判断 `seq` 是否已经结束，见 [`Client::is_settled`]。
    pub fn is_input_settled(&self, seq: Seq) -> bool {
        self.client.is_settled(seq)
    }

    /// 返回下一次需要调用 [`Self::tick`] 的最早截止时刻（可能已早于当前时间）。
    pub fn deadline(&self) -> Option<Time> {
        let resume = self
            .can_resume()
            .then(|| self.last_key.saturating_add(PAUSE));
        let postponed = self.postponed.is_some().then_some(Time::ZERO);
        [
            postponed,
            self.give_up_deadline(),
            resume,
            self.outputs.deadline(),
            self.stall_deadline(),
            self.inspect_deadline(),
            self.probe_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// 判断当前连接是否因停滞或 `Probe` 超时而失效；返回 `true` 时应立即断开并重建连接，无需等待下次按键。
    pub fn is_stalled(&self, now: Time) -> bool {
        self.stall_deadline()
            .is_some_and(|deadline| deadline <= now)
    }

    /// 判断连接是否已与状态机脱节（状态机处于断开态且已到巡检时间）。
    /// 若调用方此时仍持有旧管道，应主动断开重建；该检测不依赖按键或待回复请求。
    pub fn is_orphaned(&self, now: Time) -> bool {
        self.client.is_down() && self.is_inspection_due(now)
    }

    /// 取出并清除状态分歧标记；返回 `true` 时调用方必须弃用当前连接并重新连接。
    pub fn take_diverged(&mut self) -> bool {
        mem::take(&mut self.diverged)
    }

    fn stall_deadline(&self) -> Option<Time> {
        let stalled = self
            .unanswered
            .map(|(since, _)| since.saturating_add(PROGRESS_LIMIT));
        let probe = self
            .client
            .is_probing()
            .then(|| self.probed.saturating_add(PROBE_LIMIT));
        stalled.into_iter().chain(probe).min()
    }

    fn give_up_deadline(&self) -> Option<Time> {
        let first = self.client.pending().next()?;
        Some(first.since.saturating_add(GIVE_UP))
    }

    fn inspect_deadline(&self) -> Option<Time> {
        Some(self.inspected?.saturating_add(INSPECT_INTERVAL))
    }

    fn probe_deadline(&self) -> Option<Time> {
        self.inspected?;
        Some(self.idle?.saturating_add(INSPECT_INTERVAL))
    }

    fn is_inspection_due(&self, now: Time) -> bool {
        self.inspect_deadline()
            .is_some_and(|deadline| deadline <= now)
    }

    // ------------------------------------------------------------ 按键

    /// 处理所有到期的定时事件与阻塞回退。`hand` 为当前正在回调中的按键，若状态机在本次处理中
    /// 决定接管并消费它，会将其取出（置为 `None`），调用方应视该按键已被输入法消费。
    ///
    /// 返回 [`Tick::NeedsWrite`] 时处理尚未完成：调用方应请求宿主同步写入一次，再将其中的 [`Batch`]
    /// 作为 `tried` 重新调用。届时仍未写入的正文才会丢弃。
    pub fn tick(&mut self, now: Time, hand: &mut Option<Host::Key>, tried: Option<Batch>) -> Tick {
        self.receive_postponed(now, hand);
        if self.outputs.expire(now, tried) {
            self.mute(hand);
        }
        if let Some(batch) = self.outputs.overdue_text(now) {
            return Tick::NeedsWrite(batch);
        }
        let expired = self
            .give_up_deadline()
            .is_some_and(|deadline| deadline <= now);
        let blocked = hand.as_ref().is_some_and(|key| {
            let stuck = self.client.is_full() && self.has_pending() && !self.throttle_repeat(key);
            let pick_is_lost =
                key.kind() == KeyKind::Pick && self.is_composing() && !self.has_room();
            !self.bypass && stuck || pick_is_lost
        });
        if expired || blocked {
            self.give_up(now, hand);
        }
        if self.last_key.saturating_add(PAUSE) <= now {
            self.resume();
        }
        self.inspect(now);
        Tick::Done
    }

    pub fn key_down(&mut self, key: Host::Key, now: Time) -> Verdict {
        self.last_key = now;
        self.client.outdate_probe();
        self.pairs.down(key.code(), false);
        if self.throttle_repeat(&key) || !self.has_room() {
            return Verdict::Eat;
        }
        if self.bypass {
            let at_boundary = key.kind() != KeyKind::Letter;
            let verdict = self.pass(key, now);
            if at_boundary {
                self.resume();
            }
            return verdict;
        }
        if self.client.is_full() {
            self.bypass = true;
            return self.pass(key, now);
        }

        let english = self.is_english(&key);
        let is_idle = !self.has_pending() && !self.client.is_behind();
        if is_idle && self.outputs.is_empty() {
            let limit = if key.is_control() {
                SLOW_WAIT
            } else {
                FAST_WAIT
            };
            self.queue_key(key, english, now);
            self.waiting = true;
            return Verdict::Wait(limit);
        }
        let needs_engine = match key.kind() {
            KeyKind::Letter | KeyKind::Pick => !english,
            KeyKind::Control => is_idle,
            KeyKind::Combo => false,
        };
        if needs_engine || self.is_composing() {
            self.queue_key(key, english, now);
            return Verdict::Eat;
        }
        // 队列中仅剩无输出事件，直接取消它们并放行当前按键
        let seq = self.client.pass(key.clone().into());
        self.held.insert(key.code(), seq);
        if !english {
            self.last_switch = seq;
        }
        self.pass(key, now)
    }

    /// 宿主线程同步等待超时后调用，返回对该按键的最终处置决定。
    pub fn stop_waiting(&mut self, now: Time) -> Verdict {
        if !mem::take(&mut self.waiting) || self.loses_text_if_passed() {
            return Verdict::Eat;
        }
        let key = Self::waiting_key(self.cancel());
        key.map_or(Verdict::Eat, |key| self.pass(key, now))
    }

    /// 在 [`Verdict::PassOnceWritten`] 并尝试写入宿主后调用，返回是否可直接将按键放行给宿主。
    pub fn take_back_key(&mut self) -> bool {
        if self.outputs.needs_edit(self.preedit.as_ref()) {
            return false;
        }
        let Some(key) = self.outputs.take_back_key() else {
            return false;
        };
        self.pairs.down(key.code(), true);
        true
    }

    /// 记录未经引擎直接放行的按键按下或自动重复，使对应的释放事件也放行给宿主。
    pub fn passed_down(&mut self, code: <Host::Key as Key>::Code) {
        self.pairs.down(code, true);
    }

    /// 处理按键释放事件，返回是否应将释放事件放行给宿主。
    pub fn key_up(
        &mut self,
        code: &<Host::Key as Key>::Code,
        action: Host::Action,
        now: Time,
    ) -> bool {
        if self
            .held
            .remove(code)
            .is_some_and(|seq| !self.client.is_void(seq))
        {
            self.event(action, now);
        }
        self.pairs.up(code)
    }

    /// 处理单独修饰键的按下事件，始终放行给宿主。
    pub fn modifier_down(
        &mut self,
        code: <Host::Key as Key>::Code,
        action: Host::Action,
        is_repeat: bool,
        now: Time,
    ) {
        self.pairs.down(code.clone(), true);
        // 若引擎未收到最初的按下事件，直接发送重复按下会被引擎误判为首次按下
        let is_foreign = self
            .held
            .get(&code)
            .is_none_or(|&seq| self.client.is_void(seq));
        if is_repeat && is_foreign {
            return;
        }
        if let Some(seq) = self.event(action, now) {
            self.held.insert(code, seq);
        }
    }

    /// 发送一条无需同步等待的事件（如切换中英文模式）。处于 `bypass` 模式时忽略。
    pub fn event(&mut self, action: Host::Action, now: Time) -> Option<Seq> {
        self.send(Input::Event, action, now)
    }

    /// 处理鼠标点击候选词。当存在待处理输入或候选版本号不匹配时说明画面已过时，直接忽略。
    pub fn click(&mut self, candidates: Seq, action: Host::Action, now: Time) {
        if !self.has_pending() && self.preedit.is_some() && self.candidates == Some(candidates) {
            self.send(Input::Click, action, now);
        }
    }

    // ------------------------------------------------------------ 写入宿主

    pub fn needs_edit(&self) -> bool {
        self.outputs.needs_edit(self.preedit.as_ref())
    }

    /// 宿主批准编辑事务时调用，返回必须立即写入宿主的编辑内容。
    pub fn edit(&mut self) -> Option<Edit<Host::Text, Host::Preedit>> {
        self.outputs.edit(self.preedit.as_ref())
    }

    /// 正文写入成功但宿主拒绝建立下一段 `composition` 时调用，保留目标 `preedit` 供下次编辑。
    pub fn preedit_refused(&mut self) {
        self.outputs.preedit_refused();
    }

    /// 取出下一个待补发给系统的按键及其非零跟踪 ID（短时间内不会回绕重复）。
    pub fn next_key(&mut self) -> Option<(u16, Host::Key)> {
        self.outputs.retain_keys(|key| key.kind() != KeyKind::Combo);
        self.outputs.send(self.preedit.as_ref())
    }

    /// 补发出去的按键回流到 TIP 时调用，返回是否应将其放行给宿主。
    pub fn key_returned(&mut self, id: u16) -> bool {
        self.outputs.returned(id)
    }

    /// 切换输入框或移动光标时调用，丢弃未能同步写入的输出。
    ///
    /// 返回应保留在原组合范围内的文本；`None` 表示当前没有显示 `preedit`，无需写入。
    /// 若调用时允许同步编辑，应先写入 [`Self::edit`]。
    pub fn leave(&mut self) -> Option<Host::Text> {
        self.finish(false)
    }

    /// 宿主直接终止当前 `composition` 并授予写权限时调用。
    ///
    /// 返回应在本次回调中写入原组合范围的文本（含队列前部尚未写入的文本）；`None` 表示当前没有显示 `preedit`，无需写入。
    pub fn terminate(&mut self) -> Option<Host::Text> {
        self.finish(true)
    }

    fn finish(&mut self, ended_by_host: bool) -> Option<Host::Text> {
        let picked = self
            .client
            .pending()
            .any(|p| p.input.picks(self.preedit.is_some()));
        let stay = self.preedit.as_ref().filter(|_| !picked).map(Preedit::raw);
        let engine_is_clean = !self.has_pending()
            && !self.is_engine_composing()
            && self.held.values().all(|&seq| self.client.is_void(seq));
        if !engine_is_clean {
            self.cancel();
        }
        self.client.outdate_probe();
        self.preedit = None;
        self.waiting = false;
        self.held.clear();
        self.pairs.clear();
        self.resume();
        self.outputs.finish(stay, ended_by_host)
    }

    // ------------------------------------------------------------ 收发

    pub fn connected(&mut self) {
        self.postponed = None;
        self.client.connected();
    }

    /// 仅用于测试：模拟 preedit 异常丢失。
    #[doc(hidden)]
    pub fn forget_preedit(&mut self) {
        self.preedit = None;
    }

    pub fn disconnected(&mut self) {
        self.postponed = None;
        self.unanswered = None;
        self.client.disconnected();
    }

    /// 更新输入框焦点状态；仅在有焦点时执行连接巡检与空闲 `Probe`。
    pub fn set_focused(&mut self, focused: bool, now: Time) {
        if focused && self.inspected.is_none() {
            self.inspected = Some(now);
            self.idle = self.idle.map(|_| now);
        } else if !focused {
            self.inspected = None;
        }
    }

    /// 主动发送一次 `Sync`，用于同步随进度附带的外部状态（如焦点变化）。
    pub fn sync(&mut self) {
        self.client.sync();
    }

    pub fn next_message(&mut self, now: Time) -> Option<Outgoing<Host>> {
        let steps = self.client.steps();
        self.unanswered = if self.client.needs_reply() {
            self.unanswered
                .filter(|&(_, known)| known == steps)
                .or(Some((now, steps)))
        } else {
            None
        };
        self.idle = self.client.can_probe().then(|| self.idle.unwrap_or(now));
        self.client.next_message()
    }

    /// 处理从 Server 收到的消息，并在结束同步等待时返回对等待按键的决定。`hand` 含义见
    /// [`Self::tick`]，同步等待期间应传 `None`。
    pub fn receive(
        &mut self,
        message: Incoming<Host>,
        now: Time,
        hand: &mut Option<Host::Key>,
    ) -> Option<Verdict> {
        self.receive_postponed(now, hand);
        match message {
            ToTip::Attached {
                session,
                position,
                probes,
            } => {
                let replaced = self.client.is_replaced_by(&session);
                if replaced && self.waiting && self.loses_text_if_passed() {
                    // 会话已被替换，需要先消费正在等待的按键，并暂存该消息待等待结束后再处理
                    self.waiting = false;
                    self.postponed = Some(ToTip::Attached {
                        session,
                        position,
                        probes,
                    });
                    return Some(Verdict::Eat);
                }
                let pending = self.client.attached(session, position, probes)?;
                if mem::take(&mut self.waiting) {
                    let key = Self::waiting_key(pending)?;
                    return Some(self.pass(key, now));
                }
                self.abandon(pending, now, hand);
                None
            }
            ToTip::Refused => None,
            ToTip::Probed(snapshot) => {
                self.compare(snapshot);
                None
            }
            ToTip::Busy => {
                self.client.busy();
                None
            }
            ToTip::Synced(position) => {
                self.client.synced(position);
                None
            }
            ToTip::Update(update) => {
                let (outcome, pending) = self.client.updated_with_entry(update)?;
                self.candidates = outcome.output.preedit.as_ref().map(|_| outcome.candidates);
                self.apply(outcome.output, pending.input, now)
            }
        }
    }

    // ------------------------------------------------------------ 核对

    fn inspect(&mut self, now: Time) {
        if self.is_inspection_due(now) {
            self.inspected = Some(now);
        }
        let is_due = self
            .probe_deadline()
            .is_some_and(|deadline| deadline <= now);
        if is_due && self.client.can_probe() {
            self.client.probe();
            self.probed = now;
        }
    }

    /// 对应规约中的 `RecvProbe`。检测到两端状态分歧后不猜测缺失内容，直接清除本地 `preedit` 并丢弃旧会话。
    fn compare(&mut self, snapshot: Snapshot<Host::SessionId, Host::Preedit, Host::Mode>) {
        let is_same_view = self.preedit == snapshot.composition
            && (self.preedit.is_none() || self.candidates == Some(snapshot.candidates));
        if self.client.probed(snapshot, is_same_view) != Some(false) {
            return;
        }
        self.client.abandon_session();
        self.preedit = None;
        self.candidates = None;
        self.outputs.discard_shown();
        self.bypass = true;
        self.diverged = true;
    }

    // ------------------------------------------------------------ 内部

    fn receive_postponed(&mut self, now: Time, hand: &mut Option<Host::Key>) {
        if let Some(message) = self.postponed.take() {
            self.receive(message, now, hand);
        }
    }

    fn apply(
        &mut self,
        reply: Reply<Host::Text, Host::Preedit>,
        input: Input<Host::Key>,
        now: Time,
    ) -> Option<Verdict> {
        let waited = mem::take(&mut self.waiting);
        self.preedit = reply.preedit;
        // 事件也可能直接上屏，不能占用待处理按键和新 preedit 的预留位置。
        let commit = reply.commit != Host::Text::default()
            && (!matches!(input, Input::Event) || self.has_room());
        if self.preedit.is_none() || commit {
            self.outputs.discard_shown();
        }
        if commit {
            self.write(reply.commit, now);
        }
        let Input::Key { key, .. } = input else {
            return None;
        };
        if reply.handled {
            return waited.then_some(Verdict::Eat);
        }
        if waited {
            return Some(self.pass(key, now));
        }
        if self.applied() > self.muted_through || !key.is_control() {
            self.push_key(key, now);
        }
        None
    }

    /// 在确保已有待输出项顺序的前提下，将按键放行给宿主或排入输出队列。
    fn pass(&mut self, key: Host::Key, now: Time) -> Verdict {
        if self.outputs.is_empty() && !self.needs_edit() {
            self.pairs.down(key.code(), true);
            return Verdict::Pass;
        }
        self.push_key(key, now);
        Verdict::PassOnceWritten
    }

    fn push_key(&mut self, key: Host::Key, now: Time) {
        if key.is_control() {
            self.outputs.push(Item::Key(key), now);
        } else {
            self.write(key.text(), now);
        }
    }

    fn write(&mut self, text: Host::Text, now: Time) {
        if text != Host::Text::default() {
            self.outputs.push(
                Item::Text {
                    text,
                    keeps_shown: false,
                },
                now,
            );
        }
    }

    fn queue_key(&mut self, key: Host::Key, english: bool, now: Time) {
        let code = key.code();
        let action = key.clone().into();
        if let Some(seq) = self.send(Input::Key { key, english }, action, now) {
            self.held.insert(code, seq);
        }
    }

    fn send(&mut self, input: Input<Host::Key>, action: Host::Action, now: Time) -> Option<Seq> {
        if !self.bypass && self.client.is_full() {
            self.give_up(now, &mut None);
        }
        if self.bypass {
            return None;
        }
        let may_switch = !matches!(input, Input::Key { english: true, .. });
        let seq = self.client.queue(Entry {
            action,
            input,
            since: now,
        });
        if may_switch {
            self.last_switch = seq;
        }
        Some(seq)
    }

    fn give_up(&mut self, now: Time, hand: &mut Option<Host::Key>) {
        let pending = self.cancel();
        self.abandon(pending, now, hand);
        self.bypass = true;
    }

    /// 取消全部待处理输入；须在清空 `preedit` 之前调用。
    fn cancel(&mut self) -> Vec<PendingInput<Host>> {
        // 英文按键不会开始组合，等待超时后仍须让后续英文按键直通
        let may_compose = |pending: &PendingInput<Host>| matches!(&pending.input, Input::Key { key, english: false } if !key.is_control());
        let ends_composition = self.is_engine_composing() || self.client.pending().any(may_compose);
        let pending = self.client.cancel();
        if ends_composition {
            self.last_reset = self.client.last_seq();
        }
        pending
    }

    /// 放弃当前的组合状态与所有待处理输入：未参与选词的原始输入尽量保留上屏，其余丢弃。
    ///
    /// 组合状态下按下选词键代表用户期望上屏候选词；若因超时或断线未拿到转换结果，
    /// 这段未完成的选词应直接丢弃，避免退化成原始字母。
    fn abandon(
        &mut self,
        pending: Vec<PendingInput<Host>>,
        now: Time,
        hand: &mut Option<Host::Key>,
    ) {
        // 当前没有需要保护的组合状态时，回调中的按键留给后续流程正常处理
        let hand = if self.preedit.is_some() || pending.iter().any(Entry::is_key) {
            self.eat(hand, |_| true)
        } else {
            None
        };
        let mut is_composing = self.preedit.is_some();
        let mut picked = false;
        let mut kept = self
            .preedit
            .take()
            .map_or_else(Host::Text::default, |preedit| preedit.raw());
        let inputs = pending
            .into_iter()
            .map(|p| p.input)
            .chain(hand.map(|key| Input::Key {
                key,
                english: false,
            }));
        for input in inputs {
            if input.picks(is_composing) {
                picked = true;
                kept = Host::Text::default();
            } else if let Input::Key { key, .. } = &input
                && !key.is_control()
            {
                is_composing |= input.is_letter();
                kept.extend(Some(key.text()));
            }
        }
        if picked {
            self.outputs.discard_shown();
            self.write(kept, now);
        } else if kept != Host::Text::default() {
            self.outputs.keep_shown(kept, now);
        }
    }

    /// 文本因宿主拒绝编辑而超时丢弃后，屏蔽已入队的控制键（如 Enter），避免误发送不完整的文本。
    fn mute(&mut self, hand: &mut Option<Host::Key>) {
        self.outputs.retain_keys(|_| false);
        self.muted_through = self.client.last_seq();
        self.eat(hand, |key| key.is_control());
    }

    /// 若回调中的按键满足条件，则接管并消费该按键（不会再放行给宿主）。
    fn eat(
        &mut self,
        hand: &mut Option<Host::Key>,
        which: impl FnOnce(&Host::Key) -> bool,
    ) -> Option<Host::Key> {
        let key = hand.take_if(|key| which(key))?;
        self.pairs.down(key.code(), false);
        Some(key)
    }

    fn can_resume(&self) -> bool {
        self.bypass && self.client.is_attached() && !self.client.is_behind()
    }

    fn resume(&mut self) {
        if self.can_resume() {
            self.bypass = false;
        }
    }

    fn waiting_key(pending: Vec<PendingInput<Host>>) -> Option<Host::Key> {
        match pending.into_iter().next()?.input {
            Input::Key { key, .. } => Some(key),
            Input::Click | Input::Event => None,
        }
    }

    /// 判断如果将当前等待中的按键直接放行给宿主，是否会导致 `preedit` 残留或丢失引擎的转换结果。
    fn loses_text_if_passed(&self) -> bool {
        self.preedit.is_some()
            || self.client.pending().next().is_some_and(
                |p| matches!(&p.input, Input::Key { key, english: false } if !key.is_control()),
            )
    }

    fn is_english(&self, key: &Host::Key) -> bool {
        !key.is_control()
            && !self.is_composing()
            && self.is_mode_settled()
            && self.client.mode().is_some_and(Host::is_english)
    }

    /// 判断引擎是否可能仍处于组合状态，对应规约中的 `EngineComposing`。
    ///
    /// preedit 异常丢失时，仍凭最近未取消回复的 `candidates` 判断。
    fn is_engine_composing(&self) -> bool {
        self.preedit.is_some() || self.candidates.is_some() && !self.client.is_void(self.applied())
    }

    /// 判断当前是否处于组合状态，或队列中存在可能产生文本输出的待处理按键。
    fn is_composing(&self) -> bool {
        self.preedit.is_some() || self.client.pending().any(Entry::is_key)
    }

    /// 判断是否应丢弃本次自动重复的字母键，避免在 composition 期间挤满 [`WINDOW`]。
    fn throttle_repeat(&self, key: &Host::Key) -> bool {
        key.is_repeat()
            && key.kind() == KeyKind::Letter
            && !self.bypass
            && self.client.remaining_slots() <= REPEAT_RESERVE
            && (self.preedit.is_some() || self.client.pending().any(|p| p.input.is_letter()))
    }

    /// 判断再接纳一个按键后，无论引擎返回何种结果，待输出队列都不会超过 [`OUTPUT_CAPACITY`]。
    fn has_room(&self) -> bool {
        let keys = self.client.pending().filter(|p| p.is_key()).count();
        self.outputs.len() + keys + usize::from(self.preedit.is_some()) < OUTPUT_CAPACITY
    }
}

impl<Pressed: Key> Input<Pressed> {
    fn is_letter(&self) -> bool {
        matches!(self, Self::Key { key, english: false } if key.kind() == KeyKind::Letter)
    }

    /// 判断该输入是否在组合状态下触发了选词动作；`is_composing` 表示在此之前已存在组合状态。
    fn picks(&self, is_composing: bool) -> bool {
        is_composing
            && match self {
                Self::Key { key, english } => !english && key.kind() == KeyKind::Pick,
                Self::Click => true,
                Self::Event => false,
            }
    }
}

trait KeyExt {
    fn is_control(&self) -> bool;
}

impl<Pressed: Key> KeyExt for Pressed {
    fn is_control(&self) -> bool {
        matches!(self.kind(), KeyKind::Control | KeyKind::Combo)
    }
}
