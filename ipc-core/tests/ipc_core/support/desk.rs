//! 围绕 [`Keyboard`] 搭建的端到端测试环境，模拟用户、宿主、网络管道与 Server：
//! 宿主可拒绝编辑或丢弃补发按键，Server 可延迟、断线、停滞或重启。
//! 每个按键都映射到唯一的测试字符，据此即可追踪其在文档和 `preedit` 中的最终去向。

#![allow(clippy::expect_used, clippy::indexing_slicing)]

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    mem,
    rc::Rc,
    time::Duration,
};

use proptest::{prelude::*, test_runner::TestCaseResult};
use weasel_ipc_core::{
    client::PROGRESS_LIMIT,
    keyboard::{
        self, FAST_WAIT, GIVE_UP, INSPECT_INTERVAL, KeyKind, Keyboard, OUTPUT_CAPACITY,
        OUTPUT_TIMEOUT, PAUSE, PROBE_LIMIT, Preedit, Reply, SLOW_WAIT, Tick, Types, Verdict,
    },
    message::{Position, Seq, ToServer, ToTip, WINDOW},
    server::{BUSY_INTERVAL, Engine, Reaction, Schedule, Sessions},
};

type SessionId = u32;
type Connection = u32;
type KeyId = u32;

/// 原始输入文本与引擎转换后文本分别使用互不重叠的 Unicode 码点区段，便于区分来源。
const RAW: u32 = 0x4e00;
const CONVERTED: u32 = 0xac00;
/// 连续静默的轮数阈值；达到该轮数说明队列和通道中的消息已全部排空。
const SETTLED: usize = WINDOW + 2;
const ENOUGH: usize = 2000;

/// 预先指定的测试引擎对该按键的处理结果。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fate {
    /// 追加进当前 `preedit` 继续组合；控制键则被引擎静默消费。
    Compose,
    /// 将现有 `preedit` 连同当前按键一起转换并提交上屏。
    Commit,
    /// 将现有 `preedit` 转换上屏，并以当前按键开始新的 `preedit`。
    Replace,
    /// 将现有 `preedit` 转换上屏，同时拒绝消费当前按键（交还宿主处理）。
    Refuse,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    id: KeyId,
    kind: KeyKind,
    fate: Fate,
    repeat: bool,
}

impl keyboard::Key for Key {
    type Code = KeyId;
    type Text = String;

    fn code(&self) -> KeyId {
        self.id
    }
    fn kind(&self) -> KeyKind {
        self.kind
    }
    fn is_repeat(&self) -> bool {
        self.repeat
    }
    fn text(&self) -> String {
        glyph(RAW, self.id)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Key(Key),
    Release,
    SetMode {
        english: bool,
    },
    /// `picks` 为 `true` 表示点击选词上屏，为 `false` 表示仅翻页。
    Click {
        picks: bool,
    },
}

impl From<Key> for Action {
    fn from(key: Key) -> Self {
        Self::Key(key)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Composing(String);

impl Preedit for Composing {
    type Text = String;

    fn raw(&self) -> String {
        self.0.clone()
    }
}

struct Host;

impl Types for Host {
    type SessionId = SessionId;
    type Action = Action;
    type Mode = bool;
    type Text = String;
    type Key = Key;
    type Preedit = Composing;

    fn is_english(mode: &bool) -> bool {
        *mode
    }
}

type Output = Reply<String, Composing>;

/// 记录引擎对每个按键的消费或拒绝决策，跨会话保留，仅供测试断言使用。
#[derive(Default)]
struct Verdicts {
    swallowed: BTreeSet<KeyId>,
    refused: BTreeSet<KeyId>,
}

struct Ime {
    composing: Rc<RefCell<Vec<KeyId>>>,
    /// 全局共享的中英文模式标志，模拟多 TIP 共享状态。
    english: Rc<Cell<bool>>,
    /// 组合期间切换的模式仅持续到本次组合结束，模拟 Rime 的 `inline_ascii` 行为。
    is_inline: bool,
    verdicts: Rc<RefCell<Verdicts>>,
}

impl Ime {
    fn end_inline_mode(&mut self) {
        if self.composing.borrow().is_empty() && mem::take(&mut self.is_inline) {
            self.english.set(false);
        }
    }
}

impl Engine for Ime {
    type Action = Action;
    type Mode = bool;
    type Output = Output;
    type Composition = Composing;

    fn is_release(action: &Action) -> bool {
        matches!(action, Action::Release)
    }

    fn reset(&mut self) {
        self.composing.borrow_mut().clear();
        self.end_inline_mode();
    }
    fn mode(&self) -> bool {
        self.english.get()
    }
    /// 全局共享模式以 Server 当前状态为准，忽略 TIP 建连时携带的历史模式。
    fn set_mode(&mut self, _english: bool) {}
    fn composition(&self) -> Option<Composing> {
        preedit_of(&self.composing.borrow())
    }

    fn process(&mut self, action: Action) -> Reaction<Output> {
        let shared = self.composing.clone();
        let composing = &mut *shared.borrow_mut();
        let before = composing.clone();
        let mut commit = Vec::new();
        let mut handled = true;
        match action {
            Action::Release => {}
            Action::SetMode { english } => {
                self.english.set(english);
                self.is_inline = !composing.is_empty();
            }
            Action::Click { picks: false } => {}
            Action::Click { picks: true } => commit = mem::take(composing),
            Action::Key(key) => {
                let is_text = matches!(key.kind, KeyKind::Letter | KeyKind::Pick);
                let fate = if is_text && self.english.get() {
                    Fate::Refuse
                } else {
                    key.fate
                };
                if fate == Fate::Refuse || !is_text {
                    let verdicts = &mut *self.verdicts.borrow_mut();
                    match fate {
                        Fate::Refuse => verdicts.refused.insert(key.id),
                        _ => verdicts.swallowed.insert(key.id),
                    };
                }
                match fate {
                    Fate::Compose if is_text => composing.push(key.id),
                    Fate::Compose => {}
                    Fate::Commit | Fate::Replace | Fate::Refuse => {
                        commit = mem::take(composing);
                        if is_text && fate == Fate::Commit {
                            commit.push(key.id);
                        }
                        if is_text && fate == Fate::Replace {
                            composing.push(key.id);
                        }
                    }
                }
                handled = fate != Fate::Refuse;
            }
        }
        let preedit = preedit_of(composing);
        let candidates_changed = *composing != before;
        if composing.is_empty() && mem::take(&mut self.is_inline) {
            self.english.set(false);
        }
        Reaction {
            output: Reply {
                handled,
                commit: commit.iter().map(|&id| glyph(CONVERTED, id)).collect(),
                preedit,
            },
            candidates_changed,
        }
    }
}

fn preedit_of(composing: &[KeyId]) -> Option<Composing> {
    (!composing.is_empty()).then(|| Composing(composing.iter().map(|&id| glyph(RAW, id)).collect()))
}

#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// 用户按下按键，按键进入操作系统输入队列。
    Type {
        kind: KeyKind,
        fate: Fate,
    },
    /// 系统将队首按键派发给 TIP。`writable` 表示宿主是否允许同步提交编辑，`handled` 表示同步等待期间 Server 处理的消息数。
    Deliver {
        writable: bool,
        handled: usize,
    },
    /// 释放当前按下时间最久的按键。
    Release,
    SetMode {
        english: bool,
    },
    Click {
        picks: bool,
        stale: bool,
    },
    /// 宿主批准之前请求的编辑事务并执行写入。
    Grant,
    /// 模拟补发给系统的按键被系统丢弃。
    LoseSentKeys,
    Blur {
        writable: bool,
    },
    Elapse(Duration),
    ServerHandles,
    TipReceives,
    Connect,
    Disconnect,
    Restart,
    /// 模拟当前连接发生单向静默丢包：该方向上的消息全部丢失，但两端尚未检测到断线。
    Stall(Direction),
    /// 模拟 Server 重复投递一条过时的 `Synced` 回复。
    Repeat,
    /// 单独发送 `Sync` 同步状态，不取消任何输入。
    Sync,
    Focus(bool),
    /// 模拟其他 TIP 切换了全局共享的中英文模式。
    OtherTipMode,
}

/// 向单端注入状态损坏，另一端无法直接感知。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Damage {
    /// TIP 状态机误判已断线，但底层管道仍保持连接（孤立连接）。
    Phase,
    /// TIP 意外丢失了当前的 `preedit`，Server 端引擎仍在组合。
    LostPreedit,
    /// Server 端引擎意外丢失了当前的 `composition`。
    LostView,
    /// Server 端引擎多出了 TIP 端不存在的 `composition`。
    ExtraView,
    /// 其他 TIP 切换了共享模式；这属于正常状态变化，不应触发重建会话。
    Mode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    ToServer,
    ToTip,
}

enum Queued {
    Typed(Key),
    Sent(u16, Key),
}

pub struct Desk {
    keyboard: Keyboard<Host>,
    now: Duration,

    // 宿主
    system: VecDeque<Queued>,
    /// 每个输入框对应的已提交正文，末尾元素为当前聚焦输入框。
    documents: Vec<String>,
    shown: Option<Composing>,
    /// 用户当前按下的按键列表，第二项记录宿主是否收到过该键的按下事件。
    held: Vec<(KeyId, bool)>,

    // Server 与连接
    /// 底层管道实际是否连通，独立于 [`Keyboard`] 自身感知的状态。
    connected: bool,
    connection: Connection,
    stalled: Option<Direction>,
    /// 最近一次发生有效协议活动（发输入、收结果或确认取消水位）的时刻。
    active: Duration,
    confirmed: Seq,
    /// 最近一次发出 `Probe` 请求的时刻。
    probed: Option<Duration>,
    /// 第一条需要回复却丢失的消息的发送时刻（期间未收到任何有效回复）。
    unanswered_since: Option<Duration>,
    to_server: VecDeque<ToServer<SessionId, Action, bool>>,
    to_tip: VecDeque<ToTip<SessionId, Output, Composing, bool>>,
    schedule: Schedule<Connection, SessionId, Action, bool>,
    sessions: Sessions<Connection, SessionId, Ime>,
    last_session: SessionId,
    /// 最近一次新建会话所用引擎的内部组合内容句柄。
    composing: Rc<RefCell<Vec<KeyId>>>,
    english: Rc<Cell<bool>>,
    /// 是否已主动注入状态分歧故障；仅此时允许触发重建会话。
    damaged: bool,
    /// 因 `Probe` 检测到状态分歧而重建会话的次数。
    rebuilt: usize,
    verdicts: Rc<RefCell<Verdicts>>,

    // 以下字段仅供断言检查
    keys: Vec<Key>,
    /// 记录每个按键派发给 TIP 时所在的输入框编号。
    received: BTreeMap<KeyId, usize>,
    sent: BTreeMap<Seq, Option<KeyId>>,
    /// TIP 已采纳引擎结果的按键集合。
    applied: BTreeSet<KeyId>,
    /// 已被引擎转换并提交上屏的按键集合。
    converted: BTreeSet<KeyId>,
    /// 前序文本因宿主拒绝而超时丢弃时已入队、之后禁止再补发的控制键集合。
    muted: BTreeSet<KeyId>,
    /// 已触发过选词动作的字母键及其对应的选词按键；`None` 表示通过鼠标点击选词。
    chosen: BTreeMap<KeyId, Option<KeyId>>,
    /// 尚未最终落定时，其后又按下过选词键的按键集合。
    picked_over: BTreeSet<KeyId>,
    /// 已确定最终输出去向的按键集合，后续选词不再影响它们。
    decided: BTreeSet<KeyId>,
    clicked: bool,
    /// TIP 当前显示的候选列表版本号。
    candidates: Seq,
    /// 累计发生的按键、释放及其他输入事件总数。
    inputs: usize,
    lost_sent_keys: bool,
}

/// 记录测试结束前可能合法导致按键被丢弃的异常条件。
struct Excuses {
    host_refused: bool,
    gave_up: bool,
    overflowed: bool,
}

impl Desk {
    pub fn new() -> Self {
        Self {
            keyboard: Keyboard::new(None),
            now: Duration::ZERO,
            system: VecDeque::new(),
            documents: vec![String::new()],
            shown: None,
            held: Vec::new(),
            connected: false,
            connection: 0,
            stalled: None,
            active: Duration::ZERO,
            confirmed: Seq(0),
            probed: None,
            unanswered_since: None,
            to_server: VecDeque::new(),
            to_tip: VecDeque::new(),
            schedule: Schedule::default(),
            sessions: Sessions::default(),
            last_session: 0,
            composing: Rc::default(),
            english: Rc::default(),
            damaged: false,
            rebuilt: 0,
            verdicts: Rc::default(),
            keys: Vec::new(),
            received: BTreeMap::new(),
            sent: BTreeMap::new(),
            applied: BTreeSet::new(),
            converted: BTreeSet::new(),
            muted: BTreeSet::new(),
            chosen: BTreeMap::new(),
            picked_over: BTreeSet::new(),
            decided: BTreeSet::new(),
            clicked: false,
            candidates: Seq(0),
            inputs: 0,
            lost_sent_keys: false,
        }
    }

    /// 返回恢复检查前，当前输入框实际收到的按键编号。
    pub fn run(mut self, steps: &[Step]) -> Result<Vec<KeyId>, TestCaseError> {
        for &step in steps {
            self.step(step)?;
        }
        self.settle()
    }

    /// 执行完给定步骤后，立即返回当前输入框已收到的按键编号，不等待 Server。
    pub fn run_natively(mut self, steps: &[Step]) -> Result<Vec<KeyId>, TestCaseError> {
        for &step in steps {
            self.step(step)?;
        }
        Ok(all_ids(self.document()))
    }

    /// 执行完给定步骤后，模拟 Server 与宿主同时完全停止响应，验证所有待处理按键均能在有限期限内结束。
    pub fn run_then_everything_hangs(mut self, steps: &[Step]) -> TestCaseResult {
        for &step in steps {
            self.step(step)?;
        }
        while !self.system.is_empty() {
            self.deliver(false, 0)?;
        }
        let limit = self.now + GIVE_UP + OUTPUT_TIMEOUT;
        self.disconnect();
        self.keyboard.set_focused(false, self.now);
        for round in 0.. {
            let Some(deadline) = self.keyboard.deadline() else {
                break;
            };
            prop_assert!(deadline <= limit && round < ENOUGH, "KeyBounded");
            self.now = self.now.max(deadline);
            self.tick(&mut None, false)?;
            self.system.clear();
        }
        Ok(())
    }

    /// 模拟连接健康但引擎持续忙于其他 TIP 的场景（期间定期收到 `Busy`），验证延迟再高也不会误判停滞并重建连接。
    ///
    /// `work` 每项依次为：用户步骤、该步骤后的空闲等待时长、以及 Server 处理后续每条消息的耗时。
    pub fn run_with_slow_server(mut self, work: &[(Step, Duration, Duration)]) -> TestCaseResult {
        self.step(Step::Connect)?;
        let mut finish = None;
        let mut started = self.now;
        let mut notice = self.now + BUSY_INTERVAL;
        for &(step, pause, latency) in work {
            self.step(step)?;
            let end = self.now + pause;
            loop {
                if finish.is_none() && self.server_has_work() {
                    started = self.now;
                    finish = Some(self.now + latency);
                }
                let due = [finish, Some(notice), self.keyboard.deadline()]
                    .into_iter()
                    .flatten()
                    .min();
                let next = due.map_or(end, |due| due.clamp(self.now, end));
                self.now = next;
                prop_assert!(!self.keyboard.is_stalled(self.now), "OnlyStalledReplaced");
                if notice <= next {
                    notice = next + BUSY_INTERVAL;
                    // 处理很快完成的请求可能刚好在下次 Busy 周期前结束
                    let is_slow = next.saturating_sub(started) >= BUSY_INTERVAL;
                    if finish.is_some() && is_slow {
                        self.keyboard.receive(ToTip::Busy, self.now, &mut None);
                    }
                    self.after_callback();
                } else if finish.is_some_and(|finish| finish <= next) {
                    finish = None;
                    self.step(Step::ServerHandles)?;
                    self.step(Step::TipReceives)?;
                } else if due.is_some_and(|due| due <= next) {
                    self.step(Step::Elapse(Duration::ZERO))?;
                } else {
                    break;
                }
            }
        }
        Ok(())
    }

    /// 正常运行一段后向单端注入故障，期间用户可能再按几个键，随后静置并验证系统能否自动恢复一致。
    pub fn run_damaged(
        mut self,
        steps: &[Step],
        damage: Damage,
        meanwhile: &[Step],
    ) -> TestCaseResult {
        for &step in steps {
            self.step(step)?;
        }
        self.step(Step::Focus(true))?;
        self.work_undisturbed()?;
        self.damaged = !matches!(damage, Damage::Mode);
        // 注入故障直接篡改了引擎内容，不再对历史选词来源做严格追踪
        self.clicked = true;
        match damage {
            Damage::Phase => self.keyboard.disconnected(),
            Damage::LostPreedit => self.keyboard.forget_preedit(),
            Damage::Mode => self.step(Step::OtherTipMode)?,
            Damage::LostView => self.composing.borrow_mut().clear(),
            Damage::ExtraView => {
                let id = self.keys.len() as KeyId;
                self.keys.push(Key {
                    id,
                    kind: KeyKind::Letter,
                    fate: Fate::Compose,
                    repeat: false,
                });
                self.received.insert(id, self.documents.len());
                self.composing.borrow_mut().push(id);
            }
        }
        for &step in meanwhile {
            self.step(step)?;
        }

        // 不再产生新用户输入，仅推进时间并允许 Server 持续处理消息
        let limit = self.now + GIVE_UP + 2 * INSPECT_INTERVAL + PAUSE;
        while self.now < limit {
            let due = self.keyboard.deadline();
            let next = due.map_or(limit, |due| due.clamp(self.now, limit));
            self.step(Step::Elapse(next - self.now))?;
            for _ in 0..SETTLED {
                self.step(Step::Connect)?;
                self.step(Step::ServerHandles)?;
                self.step(Step::TipReceives)?;
            }
            self.step(Step::Grant)?;
        }
        let preedit = preedit_of(&self.composing.borrow());
        prop_assert_eq!(self.keyboard.preedit(), preedit.as_ref(), "Stabilizes");
        prop_assert_eq!(
            self.keyboard.mode(),
            Some(&self.english.get()),
            "ModeConverges"
        );
        prop_assert_eq!(self.shown.as_ref(), preedit.as_ref(), "Stabilizes");

        self.step(Step::SetMode { english: false })?;
        self.work_undisturbed()?;
        self.step(Step::Type {
            kind: KeyKind::Letter,
            fate: Fate::Compose,
        })?;
        self.step(Step::Deliver {
            writable: true,
            handled: 1,
        })?;
        prop_assert!(self.keyboard.preedit().is_some(), "RecoveryBounded");
        Ok(())
    }

    /// 发出 `Probe` 后不再收到有效快照（仅持续收到 `Busy`），验证在 [`PROBE_LIMIT`] 到达时触发连接重建。
    pub fn run_unanswered_probe(mut self) -> TestCaseResult {
        self.step(Step::Focus(true))?;
        self.work_undisturbed()?;
        self.step(Step::Elapse(INSPECT_INTERVAL))?;
        let limit = self.now + PROBE_LIMIT;
        while self.now < limit {
            prop_assert!(!self.keyboard.is_stalled(self.now), "ProbeInTime");
            self.now += BUSY_INTERVAL;
            self.keyboard.receive(ToTip::Busy, self.now, &mut None);
            self.send_messages();
        }
        prop_assert!(self.keyboard.is_stalled(self.now), "ProbeCompletes");
        Ok(())
    }

    /// 焦点空闲期间发生定时唤醒但不改变协议状态时，不会推迟原定的 `Probe` 触发时间。
    pub fn run_idle(mut self) -> TestCaseResult {
        self.step(Step::Focus(true))?;
        self.step(Step::Elapse(INSPECT_INTERVAL / 2))?;
        self.work_undisturbed()?;
        let due = self.now + INSPECT_INTERVAL;
        self.step(Step::Elapse(INSPECT_INTERVAL / 2))?;
        self.step(Step::Elapse(INSPECT_INTERVAL / 2))?;
        prop_assert_eq!(self.probed, Some(due), "InspectDue");
        Ok(())
    }

    /// `Probe` 在途时又发生新按键，随后仅收到已过时的 `Probe` 快照：该快照不算有效进展，停滞计时仍从发出 `Probe` 时起算。
    pub fn run_outdated_probe(mut self) -> TestCaseResult {
        self.step(Step::Focus(true))?;
        self.work_undisturbed()?;
        self.step(Step::Elapse(INSPECT_INTERVAL))?;
        let limit = self.now + PROGRESS_LIMIT;
        self.step(Step::Elapse(PROGRESS_LIMIT - GIVE_UP / 2))?;
        self.step(Step::Type {
            kind: KeyKind::Letter,
            fate: Fate::Compose,
        })?;
        self.step(Step::Deliver {
            writable: true,
            handled: 0,
        })?;
        self.step(Step::ServerHandles)?;
        self.step(Step::TipReceives)?;
        prop_assert!(self.keyboard.has_pending() && !self.keyboard.is_stalled(self.now));
        prop_assert!(self.keyboard.is_stalled(limit), "StallDetected");
        Ok(())
    }

    fn server_has_work(&self) -> bool {
        !self.to_server.is_empty() || self.schedule.has_work(&self.connection)
    }

    fn step(&mut self, step: Step) -> TestCaseResult {
        let is_input = matches!(
            step,
            Step::Type { .. } | Step::Release | Step::SetMode { .. } | Step::Click { .. }
        );
        self.inputs += usize::from(is_input);
        match step {
            Step::Type { kind, fate } => {
                let id = self.keys.len() as KeyId;
                let key = Key {
                    id,
                    kind,
                    fate,
                    repeat: false,
                };
                self.keys.push(key);
                self.system.push_back(Queued::Typed(key));
            }
            Step::Deliver { writable, handled } => self.deliver(writable, handled)?,
            Step::Release => {
                if !self.held.is_empty() {
                    let (id, host_saw_it) = self.held.remove(0);
                    let passed = self.keyboard.key_up(&id, Action::Release, self.now);
                    prop_assert_eq!(passed, host_saw_it, "NothingStuck");
                }
            }
            Step::SetMode { english } => {
                self.keyboard.event(Action::SetMode { english }, self.now);
            }
            Step::Click { picks, stale } => {
                self.receive_all(&mut None)?;
                let candidates = Seq(self.candidates.0 + u64::from(stale));
                if !stale {
                    self.clicked = true;
                }
                let had_pending = self.keyboard.has_pending();
                self.keyboard
                    .click(candidates, Action::Click { picks }, self.now);
                if stale {
                    prop_assert_eq!(self.keyboard.has_pending(), had_pending, "StaleClick");
                }
            }
            Step::Grant => self.grant()?,
            Step::LoseSentKeys => {
                let before = self.system.len();
                self.system
                    .retain(|queued| matches!(queued, Queued::Typed(_)));
                self.lost_sent_keys |= self.system.len() < before;
            }
            Step::Blur { writable } => {
                if writable {
                    self.grant()?;
                }
                match self.keyboard.leave() {
                    Some(text) => {
                        prop_assert!(self.shown.take().is_some(), "RightWindow");
                        self.check_left(&text)?;
                        self.write(&text)?;
                    }
                    None => prop_assert!(self.shown.is_none(), "NothingLost"),
                }
                self.documents.push(String::new());
                self.held.clear();
            }
            Step::Elapse(time) => {
                self.now += time;
                self.tick(&mut None, false)?;
                let since = self.unanswered_since.unwrap_or(self.now);
                prop_assert!(self.now < since + PROGRESS_LIMIT, "StallDetected");
            }
            Step::ServerHandles => self.server_handles(),
            Step::TipReceives => self.receive_all(&mut None)?,
            Step::Connect => {
                if !self.connected {
                    self.connected = true;
                    self.connection += 1;
                    self.keyboard.connected();
                }
            }
            Step::Sync => self.keyboard.sync(),
            Step::Focus(focused) => self.keyboard.set_focused(focused, self.now),
            Step::OtherTipMode => self.english.set(!self.english.get()),
            Step::Repeat => {
                if self.connected {
                    let position = Position {
                        cancel: Seq(0),
                        last: Seq(0),
                        mode: self.keyboard.mode().copied().unwrap_or_default(),
                    };
                    self.keyboard
                        .receive(ToTip::Synced(position), self.now, &mut None);
                }
            }
            Step::Stall(direction) => {
                if self.connected && self.stalled.is_none() {
                    self.stalled = Some(direction);
                }
            }
            Step::Disconnect => self.disconnect(),
            Step::Restart => {
                self.disconnect();
                self.schedule = Schedule::default();
                self.sessions = Sessions::default();
            }
        }
        self.after_callback();
        let outputs = self.keyboard.output_len();
        prop_assert!(outputs <= OUTPUT_CAPACITY, "Bounded");
        prop_assert!(self.damaged || self.rebuilt == 0, "NoFalseReset");
        self.check_order()
    }

    /// 故障停止后，验证所有按键都落到正确位置，并且切换新输入框后能恢复正常输入。
    fn settle(mut self) -> Result<Vec<KeyId>, TestCaseError> {
        self.step(Step::Focus(false))?;
        self.work_undisturbed()?;
        let excuses = Excuses {
            host_refused: self.now >= OUTPUT_TIMEOUT || self.lost_sent_keys,
            gave_up: self.now >= GIVE_UP || self.last_session > 1 || self.inputs >= WINDOW,
            overflowed: self.inputs >= OUTPUT_CAPACITY,
        };
        // 先推进时间让已丢失的补发按键超时，解除其对后续输出的阻塞
        self.step(Step::Elapse(OUTPUT_TIMEOUT))?;
        self.work_undisturbed()?;
        prop_assert!(
            self.system.is_empty() && !self.keyboard.needs_edit(),
            "KeysResolve"
        );
        prop_assert_eq!(self.keyboard.deadline(), None, "KeysResolve");
        prop_assert_eq!(self.shown.as_ref(), self.keyboard.preedit(), "NothingLost");
        self.check_places(&excuses)?;
        let delivered = all_ids(self.document());

        // 切换到新的输入框，验证字母键能重新正常进入组合状态
        self.step(Step::Blur { writable: true })?;
        // 若空闲连接在之前已单向停滞，需通过发送消息触发停滞检测并重建连接
        for _ in 0..2 {
            self.step(Step::SetMode { english: false })?;
            self.work_undisturbed()?;
        }
        prop_assert_eq!(self.stalled, None, "Recovers");
        self.step(Step::Type {
            kind: KeyKind::Letter,
            fate: Fate::Compose,
        })?;
        self.step(Step::Deliver {
            writable: true,
            handled: 1,
        })?;
        prop_assert!(self.keyboard.preedit().is_some(), "UsableTakesLetter");
        Ok(delivered)
    }

    fn work_undisturbed(&mut self) -> TestCaseResult {
        let mut quiet = 0;
        for round in 0.. {
            if quiet == SETTLED {
                break;
            }
            prop_assert!(round < ENOUGH, "KeysResolve");
            let is_quiet = !self.keyboard.has_pending()
                && !self.keyboard.needs_edit()
                && self.system.is_empty()
                && self.to_tip.is_empty()
                && self.unanswered_since.is_none();
            quiet = if is_quiet { quiet + 1 } else { 0 };
            self.step(Step::Connect)?;
            self.step(Step::ServerHandles)?;
            self.step(Step::TipReceives)?;
            if let Some(due) = self.keyboard.deadline()
                && (due <= self.now || self.stalled.is_some())
            {
                self.step(Step::Elapse(due.saturating_sub(self.now)))?;
            }
            self.step(Step::Grant)?;
            self.step(Step::Deliver {
                writable: true,
                handled: 2,
            })?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- TIP 的回调

    fn deliver(&mut self, writable: bool, handled: usize) -> TestCaseResult {
        let key = match self.system.pop_front() {
            None => return Ok(()),
            Some(Queued::Sent(id, key)) => {
                if self.keyboard.key_returned(id) {
                    self.type_natively(key)?;
                }
                return Ok(());
            }
            Some(Queued::Typed(key)) => key,
        };
        self.received.insert(key.id, self.documents.len());
        self.held.push((key.id, false));
        self.choose(key);
        let mut hand = Some(key);
        self.receive_all(&mut hand)?;
        self.tick(&mut hand, writable)?;
        let Some(key) = hand else {
            return Ok(());
        };

        let mut verdict = self.keyboard.key_down(key, self.now);
        if let Verdict::Wait(limit) = verdict {
            let expected = match key.kind {
                KeyKind::Letter | KeyKind::Pick => FAST_WAIT,
                KeyKind::Control | KeyKind::Combo => SLOW_WAIT,
            };
            prop_assert_eq!(limit, expected, "HostStallBounded");
            verdict = self.wait(handled, limit)?;
        }
        let passes = match verdict {
            Verdict::Pass => true,
            Verdict::Eat => false,
            Verdict::PassOnceWritten => {
                if writable {
                    self.grant()?;
                }
                self.keyboard.take_back_key()
            }
            Verdict::Wait(_) => return Err(TestCaseError::fail("HostStallBounded")),
        };
        if passes {
            if let Some(held) = self.held.last_mut() {
                held.1 = true;
            }
            self.type_natively(key)?;
        }
        Ok(())
    }

    fn wait(&mut self, handled: usize, limit: Duration) -> Result<Verdict, TestCaseError> {
        for _ in 0..handled {
            self.server_handles();
            while let Some(message) = self.to_tip.pop_front() {
                self.heard(&message);
                self.observe(&message);
                let verdict = self.keyboard.receive(message, self.now, &mut None);
                self.send_messages();
                if let Some(verdict) = verdict {
                    return Ok(verdict);
                }
            }
        }
        self.now += limit;
        Ok(self.keyboard.stop_waiting(self.now))
    }

    fn receive_all(&mut self, hand: &mut Option<Key>) -> TestCaseResult {
        while let Some(message) = self.to_tip.pop_front() {
            self.heard(&message);
            self.observe(&message);
            let verdict = self.keyboard.receive(message, self.now, hand);
            prop_assert_eq!(verdict, None);
            if self.keyboard.take_diverged() {
                self.rebuilt += 1;
                self.disconnect();
            }
            self.send_messages();
        }
        Ok(())
    }

    fn heard(&mut self, message: &ToTip<SessionId, Output, Composing, bool>) {
        // 过时的 Probe 回复不构成有效进展，不刷新无响应计时
        if !matches!(message, ToTip::Probed(_)) {
            self.unanswered_since = self.unanswered_since.map(|_| self.now);
        }
    }

    /// `writable` 表示宿主是否接受正文到期时的同步写入。
    fn tick(&mut self, hand: &mut Option<Key>, writable: bool) -> TestCaseResult {
        let is_orphaned = self.connected && self.keyboard.is_orphaned(self.now);
        if is_orphaned || self.keyboard.is_stalled(self.now) {
            self.disconnect();
        }
        let mut tried = None;
        while let Tick::NeedsWrite(batch) = self.keyboard.tick(self.now, hand, tried) {
            prop_assert_ne!(tried, Some(batch), "NothingLost");
            tried = Some(batch);
            if writable {
                self.grant()?;
                continue;
            }
            let here = self.documents.len();
            let written = all_ids(self.document());
            let unsent = self.received.iter().filter(|&(id, &document)| {
                let is_control = matches!(
                    self.keys[*id as usize].kind,
                    KeyKind::Control | KeyKind::Combo
                );
                is_control && document == here && !written.contains(id)
            });
            self.muted.extend(unsent.map(|(id, _)| id));
        }
        Ok(())
    }

    fn after_callback(&mut self) {
        self.send_messages();
        if !self.keyboard.has_pending() {
            let composing = self.composing();
            let received = self.received.keys().copied();
            self.decided
                .extend(received.filter(|id| !composing.contains(id)));
        }
        while let Some((id, key)) = self.keyboard.next_key() {
            assert_ne!(key.kind, KeyKind::Combo, "ReplayCombo");
            self.system.push_back(Queued::Sent(id, key));
        }
    }

    // ---------------------------------------------------------------- 宿主

    fn grant(&mut self) -> TestCaseResult {
        if let Some(edit) = self.keyboard.edit() {
            let before = self.shown.take();
            self.write(&edit.text)?;
            self.shown = edit.preedit;
            self.check_vanished(before)?;
        }
        Ok(())
    }

    fn type_natively(&mut self, key: Key) -> TestCaseResult {
        prop_assert!(self.shown.is_none(), "NativeJumpsQueue");
        prop_assert!(!self.muted.contains(&key.id), "NoSendAfterRefusal");
        self.write(&glyph(RAW, key.id))
    }

    fn write(&mut self, text: &str) -> TestCaseResult {
        for letter in ids(RAW, text) {
            prop_assert!(!self.converted.contains(&letter), "NoRawFallback");
            let Some(pick) = self.chosen.get(&letter) else {
                continue;
            };
            let refused =
                self.applied.contains(&letter) && self.verdicts.borrow().refused.contains(&letter);
            let still_composing = pick.is_some_and(|pick| self.applied.contains(&pick));
            prop_assert!(refused || still_composing, "PickNeverLeavesRaw");
        }
        self.document().push_str(text);
        Ok(())
    }

    fn document(&mut self) -> &mut String {
        self.documents.last_mut().expect("至少有一个输入框")
    }

    // ---------------------------------------------------------------- Server

    fn disconnect(&mut self) {
        if self.connected {
            self.connected = false;
            self.stalled = None;
            self.unanswered_since = None;
            self.to_server.clear();
            self.to_tip.clear();
            self.schedule.disconnect(self.connection);
            self.keyboard.disconnected();
        }
    }

    /// 记录消息丢失；`Sync` 不要求回复，因此仅对需要回复的消息启动停滞检测。
    fn lose(&mut self, needs_reply: bool) {
        if needs_reply {
            self.unanswered_since.get_or_insert(self.now);
        }
    }

    fn send_messages(&mut self) {
        while let Some(message) = self.keyboard.next_message(self.now) {
            if matches!(message, ToServer::Probe(_)) {
                let idle = self.now - self.active;
                assert!(idle >= INSPECT_INTERVAL, "InspectDue: {idle:?}");
                self.probed = Some(self.now);
            }
            if let ToServer::Input(input) = &message {
                self.active = self.now;
                let key = match input.action {
                    Action::Key(key) => Some(key.id),
                    _ => None,
                };
                self.sent.insert(input.seq, key);
            }
            if self.stalled == Some(Direction::ToServer) {
                self.lose(!matches!(message, ToServer::Sync(_)));
            } else {
                self.to_server.push_back(message);
            }
        }
    }

    fn server_handles(&mut self) {
        self.send_messages();
        while let Some(message) = self.to_server.pop_front() {
            assert_eq!(self.schedule.push(self.connection, message), Ok(()));
        }
        let Some((connection, work)) = self.schedule.pop() else {
            return;
        };
        let mode = self.english.get();
        let is_mode_settled = self.keyboard.is_mode_settled();
        let last_session = &mut self.last_session;
        let verdicts = self.verdicts.clone();
        let (current, english) = (&mut self.composing, self.english.clone());
        let replies = self.sessions.receive(connection, work, Duration::ZERO, || {
            *last_session += 1;
            *current = Rc::default();
            let ime = Ime {
                composing: current.clone(),
                english,
                is_inline: false,
                verdicts,
            };
            Some((*last_session, ime))
        });
        // 注入的损坏会使 TIP 放弃旧会话，其中的输入仍可能改变共享模式
        assert!(
            self.damaged || !is_mode_settled || self.english.get() == mode,
            "ModeSettled"
        );
        if !self.connected || connection != self.connection {
            return;
        }
        if self.stalled == Some(Direction::ToTip) {
            let needs_reply = |reply: &ToTip<_, _, _, _>| !matches!(reply, ToTip::Synced(_));
            self.lose(replies.iter().any(needs_reply));
        } else {
            self.to_tip.extend(replies);
        }
    }

    // ---------------------------------------------------------------- 检查

    fn observe(&mut self, message: &ToTip<SessionId, Output, Composing, bool>) {
        let cancel = match message {
            ToTip::Attached { position, .. } | ToTip::Synced(position) => position.cancel,
            ToTip::Update(update) => update.cancel,
            _ => self.confirmed,
        };
        if cancel > self.confirmed {
            self.confirmed = cancel;
            self.active = self.now;
        }
        if let ToTip::Update(update) = message
            && self.keyboard.awaits(update.seq)
        {
            self.active = self.now;
            self.applied.extend(self.sent[&update.seq]);
            if let Some(outcome) = &update.result {
                self.converted
                    .extend(ids(CONVERTED, &outcome.output.commit));
            }
            self.candidates = update
                .result
                .as_ref()
                .map_or(self.candidates, |o| o.candidates);
        }
    }

    fn composing(&self) -> Vec<KeyId> {
        self.keyboard
            .preedit()
            .map_or_else(Vec::new, |preedit| ids(RAW, &preedit.0))
    }

    /// 组合状态下按下选词键时，将当前输入框内尚未确定去向的字母键标记为已参与选词。
    fn choose(&mut self, pick: Key) {
        if pick.kind != KeyKind::Pick {
            return;
        }
        let here = self.documents.len();
        let composing = self.composing();
        for (&id, &document) in self.received.range(..pick.id) {
            if document != here || self.decided.contains(&id) {
                continue;
            }
            self.picked_over.insert(id);
            if self.keys[id as usize].kind == KeyKind::Letter || composing.contains(&id) {
                self.chosen.entry(id).or_insert(Some(pick.id));
            }
        }
    }

    /// 验证宿主中原本显示的 `preedit` 字符不会无故消失（只能因上屏、转换、选词或点击而变化）。
    fn check_vanished(&self, before: Option<Composing>) -> TestCaseResult {
        let mut content = self.documents.last().cloned().unwrap_or_default();
        content.extend(self.shown.iter().map(|shown| shown.0.as_str()));
        let remaining = all_ids(&content);
        for id in before.iter().flat_map(|shown| ids(RAW, &shown.0)) {
            let justified = remaining.contains(&id)
                || self.converted.contains(&id)
                || self.picked_over.contains(&id)
                || self.clicked;
            prop_assert!(justified, "NothingLost");
        }
        Ok(())
    }

    /// 离开输入框时不得补交转换结果，后续 `preedit` 也不能越过尚未送达的控制键。
    fn check_left(&self, text: &str) -> TestCaseResult {
        prop_assert!(ids(CONVERTED, text).is_empty(), "NoExpiredEdit");
        if self.now >= OUTPUT_TIMEOUT || self.lost_sent_keys {
            return Ok(());
        }
        let here = self.documents.len();
        let written = all_ids(&self.documents[here - 1]);
        let refused = &self.verdicts.borrow().refused;
        for letter in ids(RAW, text) {
            let skipped = self.received.range(..letter).any(|(id, &document)| {
                document == here
                    && self.keys[*id as usize].kind == KeyKind::Control
                    && self.applied.contains(id)
                    && refused.contains(id)
                    && !written.contains(id)
            });
            prop_assert!(!skipped, "DropsJustified");
        }
        Ok(())
    }

    /// 验证每个输入框内的字符严格按原始按键顺序排列（不乱序、不重复），且全部来自该输入框收到的按键。
    fn check_order(&self) -> TestCaseResult {
        for (index, text) in self.documents.iter().enumerate() {
            let mut content = text.clone();
            if index + 1 == self.documents.len()
                && let Some(shown) = &self.shown
            {
                content.push_str(&shown.0);
            }
            let ids = all_ids(&content);
            prop_assert!(ids.is_sorted_by(|before, after| before < after), "InOrder");
            for id in ids {
                prop_assert_eq!(self.received[&id], index + 1, "RightWindow");
            }
        }
        Ok(())
    }

    /// 在未切换输入框且宿主未拒绝编辑的情况下，验证所有未写入文档的按键都有合法的丢弃原因。
    fn check_places(&self, excuses: &Excuses) -> TestCaseResult {
        if self.documents.len() > 1 || excuses.host_refused {
            return Ok(());
        }
        let mut content = self.documents[0].clone();
        if let Some(shown) = &self.shown {
            content.push_str(&shown.0);
        }
        let written: BTreeSet<_> = all_ids(&content).into_iter().collect();
        let is_lost = |key: &&Key| !written.contains(&key.id);
        let verdicts = self.verdicts.borrow();
        for key in self.keys.iter().filter(is_lost) {
            let pick_was_lost = self.keys[key.id as usize..]
                .iter()
                .filter(is_lost)
                .any(|later| later.kind == KeyKind::Pick);
            let justified = match key.kind {
                KeyKind::Letter | KeyKind::Pick => {
                    pick_was_lost || self.clicked || excuses.overflowed
                }
                KeyKind::Control => verdicts.swallowed.contains(&key.id) || excuses.gave_up,
                KeyKind::Combo => true,
            };
            prop_assert!(justified, "DropsJustified: {:?}", key);
        }
        Ok(())
    }
}

proptest! {
    #![proptest_config(super::config())]

    #[test]
    fn modifier_commits_are_bounded(extra in 1..=WINDOW) {
        let mut desk = Desk::new();
        desk.step(Step::Connect)?;
        desk.server_handles();
        desk.receive_all(&mut None)?;
        // 让引擎为修饰键的每次按下都直接提交一个字符，宿主暂不接受编辑。
        for n in 0..OUTPUT_CAPACITY + extra {
            let key = Key { id: n as KeyId, kind: KeyKind::Letter, fate: Fate::Commit, repeat: n > 0 };
            desk.keyboard.modifier_down(0, Action::Key(key), key.repeat, desk.now);
            desk.server_handles();
            desk.receive_all(&mut None)?;
            prop_assert!(desk.keyboard.output_len() <= OUTPUT_CAPACITY, "Bounded");
        }
        let expected: String = (0..OUTPUT_CAPACITY).map(|id| glyph(CONVERTED, id as KeyId)).collect();
        prop_assert_eq!(desk.keyboard.edit().map(|edit| edit.text), Some(expected), "NothingLost");
    }

    #[test]
    fn repeat_preserves_composition(
        preedit in any::<bool>(),
        free in 0..=4usize,
        repeats in 1..=WINDOW,
        next in prop::sample::select(vec![KeyKind::Letter, KeyKind::Pick, KeyKind::Control]),
    ) {
        let mut desk = Desk::new();
        desk.step(Step::Connect)?;
        let fate = if preedit { Fate::Compose } else { Fate::Commit };
        desk.step(Step::Type { kind: KeyKind::Letter, fate })?;
        desk.deliver(true, 2)?;
        desk.step(Step::Grant)?;
        let repeat = Key { repeat: true, ..desk.keys[0] };
        for _ in usize::from(!preedit)..WINDOW - free {
            desk.step(Step::SetMode { english: false })?;
        }
        let press = |desk: &mut Desk, key| -> TestCaseResult {
            let mut hand = Some(key);
            desk.tick(&mut hand, false)?;
            if let Some(key) = hand {
                let verdict = desk.keyboard.key_down(key, desk.now);
                prop_assert_eq!(verdict, Verdict::Eat, "RepeatPreservesComposition");
            }
            desk.send_messages();
            Ok(())
        };
        if !preedit {
            // 队列中仅有事件且无 preedit 时，首个自动重复字母仍应入队
            let before = desk.sent.len();
            press(&mut desk, repeat)?;
            prop_assert_eq!(desk.sent.len(), before + 1, "UsableTakesLetter");
        }
        let before = desk.sent.len();
        desk.now = GIVE_UP / 2;
        let accepted = before + free.saturating_sub(3);
        for _ in 0..repeats {
            press(&mut desk, repeat)?;
            prop_assert_eq!(desk.sent.len(), accepted, "RepeatPreservesComposition");
        }
        prop_assert_eq!(desk.keyboard.preedit().is_some(), preedit, "RepeatPreservesComposition");
        prop_assert_eq!(desk.keyboard.deadline(), Some(GIVE_UP), "KeyBounded");
        if free >= 3 {
            // 预留的 3 个空位恰好容纳本键释放和下一个按键的按下、释放
            prop_assert!(!desk.keyboard.key_up(&repeat.id, Action::Release, desk.now), "NoStrayUp");
            let key = Key { id: 1, kind: next, repeat: next != KeyKind::Letter, ..repeat };
            press(&mut desk, key)?;
            prop_assert!(!desk.keyboard.key_up(&key.id, Action::Release, desk.now), "NoStrayUp");
            desk.send_messages();
            prop_assert_eq!(desk.sent.len(), before + free, "RepeatPreservesComposition");
        } else {
            desk.now = GIVE_UP;
            press(&mut desk, repeat)?;
            prop_assert!(!desk.keyboard.has_pending(), "KeyBounded");
        }
    }
}

/// 放弃等待后失焦且不可编辑时，仅保留宿主已显示且未被选词覆盖的 `preedit` 原始输入。
#[test]
fn blur_after_give_up_keeps_only_shown_unpicked_text() -> TestCaseResult {
    let press = |kind| Step::Type {
        kind,
        fate: Fate::Compose,
    };
    let deliver = |handled| Step::Deliver {
        writable: false,
        handled,
    };
    for (kind, expected) in [
        (KeyKind::Letter, glyph(RAW, 0)),
        (KeyKind::Pick, String::new()),
    ] {
        let mut desk = Desk::new();
        for step in [
            Step::Connect,
            press(KeyKind::Letter),
            deliver(2),
            Step::Grant,
            press(kind),
            deliver(0),
            Step::Elapse(GIVE_UP),
            Step::Blur { writable: false },
        ] {
            desk.step(step)?;
        }
        prop_assert_eq!(&desk.documents[0], &expected, "NothingLost / NoRawFallback");
    }
    Ok(())
}

fn glyph(section: u32, id: KeyId) -> String {
    char::from_u32(section + id).expect("编号不大").to_string()
}

fn ids(section: u32, text: &str) -> Vec<KeyId> {
    text.chars()
        .filter_map(|c| (c as u32).checked_sub(section))
        .filter(|&id| id < CONVERTED - RAW)
        .collect()
}

fn all_ids(text: &str) -> Vec<KeyId> {
    text.chars()
        .map(|c| c as u32)
        .map(|c| {
            if c >= CONVERTED {
                c - CONVERTED
            } else {
                c - RAW
            }
        })
        .collect()
}
