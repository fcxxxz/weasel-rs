//! Session 模式与标准 compartment 的纯状态机同步逻辑，由 `input_mode` 执行 I/O。
//!
//! 记录预期写入值以区分宿主修改与自身写入；读回值不符时以宿主为准。
use crate::bindings::TF_CONVERSIONMODE_NATIVE;
use weasel_common::input::Mode;

const NATIVE: i32 = TF_CONVERSIONMODE_NATIVE;

/// 标准 compartment 的值，`None` 表示未设置。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HostMode {
    pub open: Option<bool>,
    /// 键盘关闭且不影响判断时可以不读取。
    pub conversion: Option<i32>,
}

impl HostMode {
    fn is_closed(self) -> bool {
        self.open == Some(false)
    }

    fn is_native(self) -> Option<bool> {
        self.conversion.map(|flags| flags & NATIVE != 0)
    }

    fn mode(self) -> Option<Mode> {
        if self.is_closed() {
            return Some(Mode::Ascii);
        }
        self.is_native()
            .map(|is_native| Mode::from_ascii(!is_native))
    }

    /// 仅比较 `open` 与 `NATIVE` 位，忽略全角等其他标志。
    fn agrees(self, other: Self) -> bool {
        self.open == other.open && self.is_native() == other.is_native()
    }

    fn after(self, write: Write) -> Self {
        match write {
            Write::Open => Self {
                open: Some(true),
                ..self
            },
            Write::Conversion(flags) => Self {
                conversion: Some(flags),
                ..self
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Write {
    Open,
    Conversion(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// 将模式保存到私有 compartment。
    Save(Mode),
    /// 读取标准 compartment（键盘关闭时配合 [`ModeSync::needs_conversion`] 决定是否读 conversion）。
    Read,
    Write(Write),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    /// 跟随宿主模式。
    Follow,
    Publish(Publish),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Publish {
    /// 激活时可能尚无已知的模式，此时只打开键盘。
    target: Option<Mode>,
    /// 激活时无论目标模式为何都要打开键盘。
    opens: bool,
    is_saved: bool,
    /// 宿主应有的值；首次读取前为 `None`。
    expected: Option<HostMode>,
    step: Step,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Look,
    Ready(Write),
    /// 写入返回失败，但可能已经生效。
    Unsure(Write),
}

/// 正在对宿主执行的操作。期间宿主重入时不开始新的操作，由最外层在完成后继续。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Running(Action),
    /// 读取或保存期间宿主又作修改，结果已过期。
    Outdated,
}

/// [`ModeSync::finished`] 之后执行方应做的事。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Next {
    Continue,
    /// 操作失败，留待下次回调重试。
    Stop,
    /// 要求 Server 切换模式，然后继续。
    Request(Mode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Failed,
    Done,
    Seen(HostMode),
}

#[derive(Debug, Default)]
pub(super) struct ModeSync {
    /// 已与宿主同步的模式。
    synced: Option<Mode>,
    /// 已按宿主修改向 Server 请求、尚未完成同步的模式。
    requested: Option<Mode>,
    task: Option<Task>,
    operation: Option<Operation>,
}

impl ModeSync {
    pub fn activated(saved: Option<Mode>) -> Self {
        Self {
            synced: saved,
            requested: None,
            task: Some(Task::Publish(Publish {
                target: saved,
                opens: true,
                is_saved: true,
                expected: None,
                step: Step::Look,
            })),
            operation: None,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.task.is_some()
    }

    /// 未设置 conversion 时需补写 `NATIVE`，避免宿主重开键盘后无法恢复 [`Mode::Native`]。
    fn seeds_native(&self) -> bool {
        self.requested.is_some()
    }

    /// 处理 `OnChange`；返回 `false` 表示当前正在执行的操作会在完成后核对。
    pub fn host_changed(&mut self) -> bool {
        match self.operation {
            // 可能来自 TIP 自己的写入，写入后会重新读取并核对
            Some(Operation::Running(Action::Write(_))) => false,
            Some(_) => {
                self.operation = Some(Operation::Outdated);
                false
            }
            None => {
                self.start_following();
                true
            }
        }
    }

    fn start_following(&mut self) {
        self.synced = None;
        self.task = Some(Task::Follow);
    }

    /// 开始下一步操作，完成后须调用 [`Self::finished`]。`settled` 为已落定的 Session 模式；`OnChange` 内传 `may_write = false` 跳过写入。
    pub fn next(&mut self, settled: Option<Mode>, may_write: bool) -> Option<Action> {
        if self.operation.is_some() {
            return None;
        }
        let action = self.plan(settled, may_write)?;
        self.operation = Some(Operation::Running(action));
        Some(action)
    }

    fn plan(&mut self, settled: Option<Mode>, may_write: bool) -> Option<Action> {
        match &mut self.task {
            None => {
                let mode = settled?;
                if self.synced == Some(mode) && self.requested.is_none_or(|wanted| wanted == mode) {
                    self.requested = None;
                    return None;
                }
                self.task = Some(Task::Publish(Publish {
                    target: Some(mode),
                    opens: false,
                    is_saved: false,
                    expected: None,
                    step: Step::Look,
                }));
            }
            // 会话在上次尝试之后又切换了模式，只需写入最新的
            Some(Task::Publish(publish)) if settled != publish.target => {
                // 正在切换到另一模式，确认后再写入
                settled?;
                publish.target = settled;
                publish.is_saved = false;
                publish.discard_plan();
            }
            Some(_) => {}
        }
        let Some(Task::Publish(publish)) = &mut self.task else {
            return Some(Action::Read);
        };
        if !may_write {
            publish.discard_plan();
            return None;
        }
        Some(match (publish.step, publish.target) {
            (_, Some(mode)) if !publish.is_saved => Action::Save(mode),
            (Step::Ready(write), _) => Action::Write(write),
            _ => Action::Read,
        })
    }

    /// 完成 [`Self::next`] 给出的操作。`target` 为 Server 处理完已发出的输入后的模式，无法确定时为 `None`。
    pub fn finished(&mut self, outcome: Outcome, target: Option<Mode>) -> Next {
        let action = match self.operation.take() {
            Some(Operation::Running(action)) => action,
            // 结果已过期，即使失败也应立即重新读取
            Some(Operation::Outdated) => {
                self.start_following();
                return Next::Continue;
            }
            None => return Next::Stop,
        };
        if let Outcome::Seen(host) = outcome {
            return self
                .observed(host, target)
                .map_or(Next::Continue, Next::Request);
        }
        let is_done = outcome == Outcome::Done;
        if let Some(Task::Publish(publish)) = &mut self.task {
            match action {
                Action::Save(_) if is_done => publish.is_saved = true,
                Action::Write(write) if is_done => {
                    publish.expected = publish.expected.map(|host| host.after(write));
                    publish.step = Step::Look;
                }
                Action::Write(write) => publish.step = Step::Unsure(write),
                Action::Save(_) | Action::Read => {}
            }
        }
        if is_done { Next::Continue } else { Next::Stop }
    }

    /// 读到 `open` 后判断是否还需读 conversion，避免非必要读取失败。
    pub fn needs_conversion(&self, open: Option<bool>) -> bool {
        if open != Some(false) {
            return true;
        }
        match self.task {
            Some(Task::Publish(publish)) => match publish.expected {
                _ if self.seeds_native() => true,
                Some(expected) => expected.is_closed(),
                None => publish.opens || publish.target == Some(Mode::Native),
            },
            _ => false,
        }
    }

    fn observed(&mut self, host: HostMode, target: Option<Mode>) -> Option<Mode> {
        let seeds_native = self.seeds_native();
        match &mut self.task {
            Some(Task::Publish(publish)) => {
                let is_expected = publish.expected.is_none_or(|expected| {
                    let may_be_written = matches!(publish.step, Step::Unsure(write) if host.agrees(expected.after(write)));
                    host.agrees(expected) || may_be_written
                });
                if is_expected {
                    if host.open == Some(true) {
                        publish.opens = false;
                    }
                    if let Some(write) = publish.next_write(host, seeds_native) {
                        publish.expected = Some(host);
                        publish.step = Step::Ready(write);
                        return None;
                    }
                    if publish.target.is_some() {
                        self.synced = publish.target;
                        self.requested = None;
                    }
                    self.task = None;
                    return None;
                }
                self.synced = None;
            }
            Some(Task::Follow) => {}
            None => return None,
        }
        self.task = None;
        self.follow(host, target)
    }

    fn follow(&mut self, host: HostMode, target: Option<Mode>) -> Option<Mode> {
        // 宿主从未设置转换模式时，关闭后又打开键盘表示恢复 `Native`
        let reopened = self.requested.map(|_| Mode::Native);
        let wanted = host.mode().or(reopened)?;
        if target == Some(wanted) {
            return None;
        }
        self.requested = Some(wanted);
        Some(wanted)
    }
}

impl Publish {
    /// 放弃尚未执行的写入，之后重新读取再决定。
    fn discard_plan(&mut self) {
        if let Step::Ready(_) = self.step {
            self.step = Step::Look;
        }
    }

    /// 计算下一次写入。切到英文时只清除 `NATIVE` 不关闭键盘，以保留宿主开关键盘时的恢复行为。
    fn next_write(&self, host: HostMode, seeds_native: bool) -> Option<Write> {
        let flags = host.conversion.unwrap_or_default();
        let conversion = match self.target {
            Some(Mode::Native) => Some(flags | NATIVE),
            Some(Mode::Ascii) if host.is_closed() && !self.opens => {
                (seeds_native && host.conversion.is_none()).then_some(NATIVE)
            }
            Some(Mode::Ascii) => Some(flags & !NATIVE),
            None => None,
        };
        if conversion.is_some() && conversion != host.conversion {
            return conversion.map(Write::Conversion);
        }
        let opens = self.opens || self.target == Some(Mode::Native);
        (opens && host.open != Some(true)).then_some(Write::Open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::VecDeque;

    #[derive(Clone, Copy, Debug)]
    enum Change {
        Open(bool),
        Native(bool),
        /// 与输入模式无关的全角标志。宿主写入的是整个转换模式，因此同样表明了它当时的模式。
        FullWidth(bool),
    }

    /// 单个操作期间发生的意外，各项可以同时出现。
    #[derive(Clone, Copy, Debug, Default)]
    struct Fault {
        /// 宿主重入并作修改；读取时发生在 `OPENCLOSE` 与转换模式之间。
        change: Option<Change>,
        fails: bool,
        /// 写入返回失败，但已经生效。
        is_applied: bool,
    }

    /// 与输入模式无关，不应被 TIP 改变。
    const FULL_WIDTH: i32 = 1 << 3;

    const FAILS: Fault = Fault {
        change: None,
        fails: true,
        is_applied: false,
    };

    #[derive(Clone, Copy, Debug)]
    enum Event {
        HostChanges(Change),
        UserSwitches(Mode),
        ShiftPressed,
        ServerReplies,
        Callback,
    }

    /// 已发往 Server、尚未处理的切换。
    #[derive(Clone, Copy, Debug)]
    enum Switch {
        To(Mode),
        Toggle,
    }

    impl Switch {
        /// 首次连接时默认为 [`Mode::Native`]。
        fn apply(self, mode: Option<Mode>) -> Mode {
            match self {
                Self::To(mode) => mode,
                Self::Toggle => Mode::from_ascii(mode != Some(Mode::Ascii)),
            }
        }
    }

    /// 宿主、用户和 Server。预期结果只由它们的行为得出，不读取 [`ModeSync`] 的内部状态。
    struct World {
        sync: ModeSync,
        host: HostMode,
        saved: Option<Mode>,
        session: Option<Mode>,
        /// Server 按顺序处理，后面的切换不取消前面的。
        in_flight: VecDeque<Switch>,
        faults: std::vec::IntoIter<Fault>,
        /// 最后一次修改期望的目标模式。
        intent: Option<Mode>,
        is_unread: bool,
        /// TIP 向 Server 提出过宿主的要求，且尚未同步完成。
        has_demanded: bool,
        /// 激活时打开键盘的要求仍然有效。
        is_activating: bool,
    }

    impl World {
        fn new(saved: Option<Mode>, host: HostMode, faults: Vec<Fault>) -> Self {
            Self {
                sync: ModeSync::activated(saved),
                host,
                saved,
                session: saved,
                in_flight: VecDeque::new(),
                faults: faults.into_iter(),
                intent: saved,
                is_unread: false,
                has_demanded: false,
                is_activating: true,
            }
        }

        /// 会话与宿主已经同步。
        fn synced(mode: Mode, host: HostMode) -> Self {
            let mut world = Self::new(Some(mode), host, Vec::new());
            world.sync.task = None;
            world.is_activating = false;
            world
        }

        /// 对应 `Session::target_mode`。
        fn target(&self) -> Option<Mode> {
            match self.in_flight.back() {
                Some(Switch::To(mode)) => Some(*mode),
                Some(Switch::Toggle) => None,
                None => self.session,
            }
        }

        /// 对应 `Session::mode` 和 `Session::is_switching_mode`。
        fn settled(&self) -> Option<Mode> {
            let is_switching = self.in_flight.iter().any(|s| matches!(s, Switch::To(_)));
            self.session.filter(|_| !is_switching)
        }

        /// Server 处理完所有切换后的模式。
        fn outcome(&self) -> Option<Mode> {
            let switches = self.in_flight.iter();
            switches.fold(self.session, |mode, switch| Some(switch.apply(mode)))
        }

        /// 宿主的要求尚未读到时，无法与用户的切换比较先后，以宿主为准。
        fn update_intent(&mut self) {
            if self.is_unread {
                let reopened = self.has_demanded.then_some(Mode::Native);
                // 键盘打开而从未设置转换模式时，宿主没有要求任何模式
                self.intent = self.host.mode().or(reopened).or(self.outcome());
            } else {
                self.intent = self.outcome();
            }
        }

        fn change(&mut self, change: Change) -> bool {
            let before = self.host;
            match change {
                Change::Open(open) => {
                    self.is_activating &= self.host.open == Some(open);
                    self.host.open = Some(open);
                }
                Change::Native(is_set) => self.change_flag(NATIVE, is_set),
                Change::FullWidth(is_set) => self.change_flag(FULL_WIDTH, is_set),
            }
            self.host != before
        }

        fn change_flag(&mut self, flag: i32, is_set: bool) {
            let flags = self.host.conversion.unwrap_or_default() & !flag;
            self.host.conversion = Some(flags | if is_set { flag } else { 0 });
        }

        /// 操作期间宿主重入并作修改；重入的回调不能开始新的操作。
        fn interfere(&mut self, change: Option<Change>) -> bool {
            let is_changed = change.is_some_and(|change| self.change(change));
            if is_changed {
                assert!(!self.sync.host_changed());
                assert_eq!(self.sync.next(self.session, true), None);
            }
            is_changed
        }

        fn write(&mut self, write: Write, fault: Fault) {
            assert!(self.settled().is_some() || self.is_activating);
            let before = self.host;
            match write {
                Write::Open => {
                    assert!(self.session == Some(Mode::Native) || self.is_activating);
                }
                Write::Conversion(flags) => {
                    let before = before.conversion.unwrap_or_default();
                    assert_eq!(flags & !NATIVE, before & !NATIVE);
                    let is_wanted = if flags & NATIVE == 0 {
                        self.session == Some(Mode::Ascii)
                            && (!self.host.is_closed() || self.is_activating)
                    } else {
                        self.session == Some(Mode::Native)
                            || self.host.is_closed() && self.host.conversion.is_none()
                    };
                    assert!(is_wanted);
                }
            }
            let written = self.host.after(write);
            if !fault.fails || fault.is_applied {
                self.host = written;
            }
            // 模式与写入前或写入后相同时没有分歧；写入失败时无从得知它是否曾经生效，因此也无法察觉宿主改回原值
            let agrees =
                |host: HostMode| host.agrees(written) || fault.fails && host.agrees(before);
            let is_activating = self.is_activating;
            if self.interfere(fault.change) {
                if !agrees(self.host) {
                    self.is_unread = true;
                    self.update_intent();
                } else if fault.fails && self.host.open == before.open {
                    self.is_activating = is_activating;
                }
            }
        }

        fn run(&mut self, may_write: bool) {
            for _ in 0..64 {
                let settled = self.settled();
                let Some(action) = self.sync.next(settled, may_write) else {
                    if !self.sync.is_pending() && settled.is_some() {
                        self.has_demanded = false;
                    }
                    return;
                };
                let fault = self.faults.next().unwrap_or_default();
                let mut outcome = Outcome::Done;
                match action {
                    Action::Write(write) => self.write(write, fault),
                    Action::Save(_) | Action::Read => {
                        let open = self.host.open;
                        let is_changed = self.interfere(fault.change);
                        if is_changed {
                            self.is_unread = true;
                            self.update_intent();
                        }
                        if let Action::Save(mode) = action
                            && !fault.fails
                        {
                            self.saved = Some(mode);
                        }
                        if action == Action::Read {
                            let conversion = self.host.conversion;
                            let conversion =
                                conversion.filter(|_| self.sync.needs_conversion(open));
                            outcome = Outcome::Seen(HostMode { open, conversion });
                            self.is_unread &= is_changed || fault.fails;
                        }
                    }
                }
                if fault.fails {
                    outcome = Outcome::Failed;
                }
                match self.sync.finished(outcome, self.target()) {
                    Next::Continue => {}
                    Next::Stop => return,
                    Next::Request(wanted) => {
                        self.in_flight.push_back(Switch::To(wanted));
                        self.has_demanded = true;
                    }
                }
            }
            panic!("没有停止");
        }

        fn handle(&mut self, event: Event) {
            match event {
                Event::HostChanges(change) => {
                    if self.change(change) {
                        self.is_unread = true;
                        self.update_intent();
                        assert!(self.sync.host_changed());
                        self.run(false);
                    }
                }
                Event::UserSwitches(mode) => {
                    self.in_flight.push_back(Switch::To(mode));
                    self.update_intent();
                    self.run(true);
                }
                Event::ShiftPressed => {
                    self.in_flight.push_back(Switch::Toggle);
                    self.update_intent();
                    self.run(true);
                }
                Event::ServerReplies => {
                    let mode = self.session.or(Some(Mode::Native));
                    let switch = self.in_flight.pop_front();
                    self.session = switch.map(|switch| switch.apply(mode)).or(mode);
                    self.intent = self.intent.or(self.session);
                    self.run(true);
                }
                Event::Callback => self.run(true),
            }
        }

        fn settle(&mut self) {
            self.faults = Vec::new().into_iter();
            // 同步期间最多再发出数次切换
            for _ in 0..self.in_flight.len() + 4 {
                self.handle(Event::ServerReplies);
            }
        }
    }

    fn change() -> impl Strategy<Value = Change> {
        prop_oneof![
            any::<bool>().prop_map(Change::Open),
            any::<bool>().prop_map(Change::Native),
            any::<bool>().prop_map(Change::FullWidth),
        ]
    }

    fn fault() -> impl Strategy<Value = Fault> {
        let change = prop::option::weighted(0.3, change());
        (change, prop::bool::weighted(0.3), any::<bool>()).prop_map(
            |(change, fails, is_applied)| Fault {
                change,
                fails,
                is_applied,
            },
        )
    }

    fn event() -> impl Strategy<Value = Event> {
        prop_oneof![
            change().prop_map(Event::HostChanges),
            mode().prop_map(Event::UserSwitches),
            Just(Event::ServerReplies),
            Just(Event::ShiftPressed),
            Just(Event::Callback),
        ]
    }

    fn mode() -> impl Strategy<Value = Mode> {
        prop_oneof![Just(Mode::Native), Just(Mode::Ascii)]
    }

    fn host() -> impl Strategy<Value = HostMode> {
        let flags = prop::sample::select(vec![0, NATIVE, FULL_WIDTH, NATIVE | FULL_WIDTH]);
        (any::<Option<bool>>(), prop::option::of(flags))
            .prop_map(|(open, conversion)| HostMode { open, conversion })
    }

    proptest! {
        #[test]
        fn the_last_change_wins(
            saved in prop::option::of(mode()),
            host in host(),
            faults in prop::collection::vec(fault(), 0..24),
            events in prop::collection::vec(event(), 0..12),
        ) {
            let mut world = World::new(saved, host, faults);
            world.run(true);
            for event in events {
                world.handle(event);
            }
            world.settle();
            prop_assert_eq!(world.session, world.intent);
            prop_assert_eq!(world.host.mode(), world.session);
            prop_assert_eq!(world.saved, world.session);
            prop_assert!(!world.sync.is_pending());
        }
    }

    const CLOSED: HostMode = HostMode {
        open: Some(false),
        conversion: Some(NATIVE),
    };

    /// 写入 `NATIVE` 后读回失败，之后两种情形都读到 `OPEN = 0`、`NATIVE = 1`，但只有前者应打开键盘。
    #[test]
    fn a_closed_keyboard_is_opened_only_if_it_was_closed_before_the_write() {
        for (was_open, closes) in [(false, false), (true, true)] {
            let write = Fault {
                change: closes.then_some(Change::Open(false)),
                ..Fault::default()
            };
            let host = HostMode {
                open: Some(was_open),
                conversion: Some(0),
            };
            let mut world = World::synced(Mode::Ascii, host);
            // 依次为保存、读取、写入和读回
            world.faults = vec![Fault::default(), Fault::default(), write, FAILS].into_iter();
            world.handle(Event::UserSwitches(Mode::Native));
            world.handle(Event::ServerReplies);
            assert_eq!(world.host, CLOSED);
            world.settle();
            assert_eq!(world.host.open, Some(!closes));
            assert_eq!(world.session, Some(Mode::from_ascii(closes)));
        }
    }

    #[test]
    fn a_switch_undone_before_it_is_written_leaves_the_keyboard_closed() {
        let mut world = World::synced(Mode::Ascii, CLOSED);
        world.faults = vec![FAILS].into_iter();
        world.handle(Event::UserSwitches(Mode::Native));
        world.handle(Event::ServerReplies);
        world.handle(Event::UserSwitches(Mode::Ascii));
        world.settle();
        assert_eq!(world.host, CLOSED);
        assert_eq!(world.session, Some(Mode::Ascii));
    }

    #[test]
    fn a_switch_awaiting_the_server_does_not_reopen_the_keyboard() {
        let open = HostMode {
            open: Some(true),
            ..CLOSED
        };
        let mut world = World::synced(Mode::Native, open);
        world.sync.synced = Some(Mode::Native);
        world.handle(Event::HostChanges(Change::Open(false)));
        world.handle(Event::UserSwitches(Mode::Ascii));
        assert_eq!(world.host, CLOSED);
        world.settle();
        assert_eq!(world.host, CLOSED);
        assert_eq!(world.session, Some(Mode::Ascii));
    }

    #[test]
    fn a_keyboard_closed_again_while_it_is_read_stays_closed() {
        let closes = Fault {
            change: Some(Change::Open(false)),
            ..Fault::default()
        };
        let mut world = World::synced(Mode::Ascii, CLOSED);
        world.faults = vec![closes, FAILS].into_iter();
        world.handle(Event::HostChanges(Change::Open(true)));
        assert!(world.in_flight.is_empty());
        world.settle();
        assert_eq!(world.host, CLOSED);
        assert_eq!(world.session, Some(Mode::Ascii));
    }

    #[test]
    fn reopening_restores_native_after_a_failure_to_write_the_missing_conversion() {
        for failures in 0..6 {
            let mut world = World::new(None, HostMode::default(), Vec::new());
            world.run(true);
            world.handle(Event::HostChanges(Change::Open(false)));
            world.faults = vec![FAILS; failures].into_iter();
            for _ in 0..8 {
                world.handle(Event::ServerReplies);
            }
            assert_eq!(world.session, Some(Mode::Ascii));
            world.handle(Event::HostChanges(Change::Open(true)));
            world.settle();
            assert_eq!(world.session, Some(Mode::Native));
        }
    }
}
