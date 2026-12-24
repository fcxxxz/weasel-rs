//! 通过可注入故障的模拟链路连接 `Client` 与 `Sessions`，并与无故障参考引擎逐条核对输出结果。

use std::{collections::VecDeque, iter, rc::Rc, time::Duration};

use proptest::{prelude::*, test_runner::TestCaseResult};
use weasel_ipc_core::{
    client::Client,
    message::{Input, Seq, ToServer, ToTip, WINDOW},
    server::{Engine, Reaction, Schedule, Sessions, Work},
};

use super::{
    Step,
    engine::{Action, FakeEngine, Key, Mode, Output, Probe},
};

type SessionId = u32;
type Connection = u32;

/// 故障结束后排空两端所有积压消息（含多次断线残留）的最大轮数。
const SETTLED: usize = 1000;

/// 故障注入选项：在协议路径上故意破坏单条规则，用于验证 PBT 确实能捕获对应违例（名称对应 `suite.py`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sabotage {
    None,
    ResultsNotResent,
    TrimEarly,
    KeepKeys,
    ModeLost,
}

/// 已入队等待结果的输入，以及无故障参考引擎算出的预期响应。
struct Expected {
    seq: Seq,
    action: Action,
    reaction: Reaction<Output>,
    /// 预期模式；为 `None` 表示受之前取消或丢包影响，当前无法确定唯一模式。
    mode: Option<Mode>,
}

pub struct Link {
    sabotage: Sabotage,

    client: Client<SessionId, Action, Mode>,
    connected: bool,
    /// 是否已有会话；此前取消的输入从未发出，视为丢失。
    has_session: bool,
    shift_held: bool,
    applied: Seq,

    ideal: FakeEngine,
    expected: VecDeque<Expected>,
    /// 参考模式是否确定（被取消的 Shift 或未送达的模式切换会使其失效）；为 `false` 时跳过强断言。
    ideal_mode_known: bool,

    to_tip: VecDeque<ToTip<SessionId, Output, String, Mode>>,
    connection: Connection,
    /// 断线时尚未发往 Server 的 `Attach`，用于后续模拟迟到到达。
    late_attach: Option<(Connection, ToServer<SessionId, Action, Mode>)>,
    last_session: SessionId,
    schedule: Schedule<Connection, SessionId, Action, Mode>,
    sessions: Sessions<Connection, SessionId, FakeEngine>,

    // 以下字段用于观察当前活跃会话
    probe: Rc<Probe>,
    /// 引擎最近一次处理的输入，用于模拟重复投递。
    processed: Option<Input<Action>>,
}

impl Link {
    pub fn new(sabotage: Sabotage) -> Self {
        Self {
            sabotage,
            client: Client::default(),
            connected: false,
            has_session: false,
            shift_held: false,
            applied: Seq(0),
            ideal: FakeEngine::default(),
            expected: VecDeque::new(),
            ideal_mode_known: true,
            to_tip: VecDeque::new(),
            connection: 0,
            late_attach: None,
            last_session: 0,
            schedule: Schedule::default(),
            sessions: Sessions::default(),
            probe: Rc::default(),
            processed: None,
        }
    }

    pub fn run(mut self, steps: &[Step]) -> TestCaseResult {
        for &step in steps {
            self.step(step)?;
            prop_assert_eq!(self.client.has_pending(), !self.expected.is_empty());
            let mut client = self.client.clone();
            let outgoing = iter::from_fn(|| client.next_message()).count();
            prop_assert!(outgoing <= WINDOW + 2, "Bounded");
        }
        self.settle()
    }

    fn step(&mut self, step: Step) -> TestCaseResult {
        match step {
            // 模拟真实键盘约束：不能重复按下已按下的 Shift，也不能释放未按下的 Shift
            Step::Key(Key::ShiftDown) if self.shift_held => {}
            Step::Key(Key::ShiftUp) if !self.shift_held => {}
            Step::Key(key) => self.queue(Action::Key(key)),
            Step::SetMode(mode) => self.queue(Action::SetMode(mode)),
            Step::PassedKey => {
                let only_events = self
                    .expected
                    .iter()
                    .all(|expected| is_silent(expected.action));
                if !self.client.is_full() && only_events {
                    self.client.pass(Action::Key(Key::Letter));
                    self.void_expected();
                }
            }
            Step::Cancel => {
                let events = self.client.cancel();
                let expected: Vec<_> = self.expected.iter().map(|e| e.action).collect();
                prop_assert_eq!(events, expected, "ExactlyOnce");
                self.void_expected();
            }
            Step::ServerHandles => self.server_handles()?,
            Step::TipHandles => self.tip_handles()?,
            Step::Connect => self.connect(),
            Step::Disconnect { received, noticed } => {
                for _ in 0..received {
                    self.server_receives();
                }
                if noticed {
                    self.schedule.disconnect(self.connection);
                }
                self.disconnect();
            }
            Step::LateAttach => {
                if let Some((connection, attach)) = self.late_attach.take() {
                    self.engine_handles(connection, Work::Message(attach))?;
                }
            }
            Step::LeaseExpires => {
                self.sessions.expire(Duration::MAX);
            }
            Step::Repeat => {
                if let Some(input) = self.processed.clone() {
                    self.engine_handles(self.connection, Work::Message(ToServer::Input(input)))?;
                }
            }
            Step::Restart => {
                self.disconnect();
                self.late_attach = None;
                self.schedule = Schedule::default();
                self.sessions = Sessions::default();
            }
        }
        Ok(())
    }

    /// 故障停止后恢复连接并排空所有消息，验证所有待处理输入都已收敛且两端模式一致。
    fn settle(mut self) -> TestCaseResult {
        self.connect();
        for _ in 0..SETTLED {
            self.server_handles()?;
            self.tip_handles()?;
        }
        prop_assert!(!self.client.has_pending(), "KeysResolve");
        prop_assert!(!self.client.is_behind(), "Recovers");
        prop_assert!(!self.client.is_full(), "Recovers");

        let mode = self.client.mode().copied();
        if self.ideal_mode_known {
            prop_assert_eq!(mode, Some(self.ideal.mode()), "ModeHonoured");
        }
        prop_assert_eq!(mode, Some(self.probe.mode.get()), "Agreement");
        prop_assert_eq!(self.probe.stray_releases.get(), 0, "ReleasedOnce");
        Ok(())
    }

    fn queue(&mut self, action: Action) {
        if self.client.is_full() {
            return;
        }
        match action {
            Action::Key(Key::ShiftDown) => self.shift_held = true,
            Action::Key(Key::ShiftUp) => self.shift_held = false,
            _ => {}
        }
        let seq = self.client.queue(action);
        let reaction = self.ideal.process(action);
        self.ideal_mode_known |= matches!(action, Action::SetMode(_));
        self.expected.push_back(Expected {
            seq,
            action,
            reaction,
            mode: self.ideal_mode_known.then(|| self.ideal.mode()),
        });
    }

    fn void_expected(&mut self) {
        // 已有 session 时被取消的 SetMode 仍会按序补发；Shift 状态已随取消清空，结果不确定
        let has_session = self.has_session;
        let mut actions = self.expected.drain(..).map(|expected| expected.action);
        if actions.any(|action| match action {
            Action::SetMode(_) => !has_session,
            Action::Key(key) => matches!(key, Key::ShiftUp),
        }) {
            self.ideal_mode_known = false;
        }
        self.shift_held = false;
        self.ideal.reset();
    }

    // ---------------------------------------------------------------- 连接

    fn connect(&mut self) {
        if !self.connected {
            self.connected = true;
            self.connection += 1;
            self.client.connected();
        }
    }

    fn disconnect(&mut self) {
        if self.connected {
            self.late_attach = self
                .client
                .next_message()
                .filter(|message| matches!(message, ToServer::Attach(_)))
                .map(|attach| (self.connection, attach));
        }
        self.connected = false;
        self.to_tip.clear();
        self.client.disconnected();
        assert!(self.client.is_full() || self.expected.len() < WINDOW);
    }

    fn tip_handles(&mut self) -> TestCaseResult {
        match self.to_tip.pop_front() {
            None => {}
            Some(ToTip::Attached {
                session,
                position,
                probes,
            }) => {
                let known = self.client.mode().copied();
                if self.client.attached(session, position, probes).is_some() {
                    self.void_expected();
                    // 会话重建后会沿用 TIP 已知的模式；若旧会话后续还有未同步的模式变化，则参考模式不再确定
                    self.ideal_mode_known &= known == Some(self.ideal.mode());
                }
                self.has_session = true;
            }
            Some(ToTip::Refused) => return Err(TestCaseError::fail("会话太多")),
            Some(ToTip::Busy | ToTip::Probed(_)) => self.client.busy(),
            Some(ToTip::Synced(position)) => {
                self.client.synced(position);
            }
            Some(ToTip::Update(update)) => {
                let void = update.seq <= update.cancel;
                prop_assert_eq!(update.result.is_none(), void);
                let (seq, mode) = (update.seq, update.mode);
                let outcome = self.client.updated(update);
                let Some(outcome) = outcome else {
                    return Ok(());
                };
                self.applied = seq;
                prop_assert!(!void, "NoLateResult");
                let expected = self
                    .expected
                    .pop_front()
                    .ok_or_else(|| TestCaseError::fail("InOrder"))?;
                prop_assert_eq!(seq, expected.seq, "InOrder");
                if self.expected.is_empty()
                    && let Some(expected) = expected.mode
                {
                    prop_assert_eq!(mode, expected, "ModeHonoured");
                }
                let changed = outcome.candidates == seq;
                prop_assert_eq!(outcome.output, expected.reaction.output, "KeysFresh");
                prop_assert_eq!(changed, expected.reaction.candidates_changed);
            }
        }
        Ok(())
    }

    fn server_receives(&mut self) {
        let Some(mut message) = self.client.next_message() else {
            return;
        };
        if let ToServer::Attach(attach) = &mut message
            && self.sabotage == Sabotage::ModeLost
        {
            attach.mode = None;
        }
        assert_eq!(
            self.schedule.push(self.connection, message),
            Ok(()),
            "Bounded"
        );
    }

    fn server_handles(&mut self) -> TestCaseResult {
        self.server_receives();
        match self.schedule.pop() {
            None => Ok(()),
            Some((connection, work)) => self.engine_handles(connection, work),
        }
    }

    fn engine_handles(
        &mut self,
        connection: Connection,
        work: Work<SessionId, Action, Mode>,
    ) -> TestCaseResult {
        let before = self.probe.processed.get();
        let mut opened = None;
        let next_session = self.last_session + 1;
        let keeps_keys_on_reset = self.sabotage == Sabotage::KeepKeys;
        let mut replies = self
            .sessions
            .receive(connection, work.clone(), Duration::ZERO, || {
                let mut engine = FakeEngine::default();
                engine.keeps_keys_on_reset = keeps_keys_on_reset;
                opened = Some(engine.probe.clone());
                Some((next_session, engine))
            });

        match work {
            Work::Message(ToServer::Attach(attach)) => {
                if let Some(ToTip::Attached { position, .. }) = replies.first() {
                    prop_assert_eq!(position.cancel, attach.progress.cancel);
                }
                if connection == self.connection {
                    prop_assert_eq!(attach.progress.applied, self.applied);
                }
                prop_assert!(replies.len() <= WINDOW + 1, "Bounded");
                if self.sabotage == Sabotage::ResultsNotResent {
                    replies.truncate(1);
                }
            }
            Work::Message(ToServer::Input(input)) if self.probe.processed.get() != before => {
                let previous = self.processed.as_ref().map(|processed| processed.seq);
                prop_assert_eq!(self.probe.processed.get(), before + 1, "EngineOnce");
                prop_assert!(previous.is_none_or(|seq| input.seq > seq), "EngineOnce");
                if self.sabotage == Sabotage::TrimEarly {
                    let mut progress = input.progress;
                    progress.applied = input.seq;
                    let sync = Work::Message(ToServer::Sync(progress));
                    self.sessions
                        .receive(connection, sync, Duration::ZERO, || unreachable!());
                }
                self.processed = Some(input);
            }
            Work::Message(_) | Work::Disconnected | Work::Detached => {}
        }
        if let Some(probe) = opened {
            self.last_session = next_session;
            // 迟到的旧连接若新建了孤立会话，不影响当前活跃连接的观测探针
            if connection == self.connection {
                self.probe = probe;
                self.processed = None;
            }
        }
        if self.connected && connection == self.connection {
            self.to_tip.extend(replies);
        }
        Ok(())
    }
}

/// 判断动作本身是否不产生文本输出，从而不妨碍后续按键直接放行。
fn is_silent(action: Action) -> bool {
    matches!(
        action,
        Action::SetMode(_) | Action::Key(Key::ShiftDown | Key::ShiftUp)
    )
}
