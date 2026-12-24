pub mod desk;
pub mod engine;
pub mod link;

use proptest::{
    prelude::*,
    test_runner::{Config, RngAlgorithm, TestCaseResult, TestRng, TestRunner},
};

use engine::{Key, Mode};

/// 固定种子下的测试用例数，足以稳定触发每条故意破坏的协议规则。
const BROKEN_RULE_CASES: u32 = 4096;

pub fn config() -> Config {
    Config {
        failure_persistence: None,
        ..Config::default()
    }
}

/// 使用固定随机种子运行测试，返回第一个违例性质及其最小反例；全部通过时返回空字符串。
pub fn first_violation<S: Strategy>(
    strategy: S,
    test: impl Fn(S::Value) -> TestCaseResult,
) -> String {
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let config = Config {
        cases: BROKEN_RULE_CASES,
        ..config()
    };
    match TestRunner::new_with_rng(config, rng).run(&strategy, test) {
        Ok(()) => String::new(),
        Err(error) => error.to_string(),
    }
}

/// 任意交错的用户输入与环境故障步骤。
#[derive(Clone, Copy, Debug)]
pub enum Step {
    Key(Key),
    SetMode(Mode),
    /// 已直接放行给宿主的按键：仍发送给引擎以同步开关，但发送时已带取消水位，引擎可能短暂更新组合状态后随即重置。
    PassedKey,
    /// 模拟等待超时放弃或切换输入框导致的取消操作。
    Cancel,
    ServerHandles,
    TipHandles,
    Connect,
    Disconnect {
        /// 断线前 Server 已经收到但尚未处理的消息数量。
        received: usize,
        /// Server 是否感知到本次断线；为 `false` 时由后续新连接接管会话。
        noticed: bool,
    },
    /// 投递上一条已断连接的迟到 `Attach`（晚于新连接的 `Attach` 到达）。
    LateAttach,
    LeaseExpires,
    /// 模拟 Server 重复收到最近一次已处理的输入。
    Repeat,
    /// 模拟 Server 重启，清空所有现有会话与调度队列。
    Restart,
}

pub fn steps() -> impl Strategy<Value = Vec<Step>> {
    prop_oneof![
        3 => prop::collection::vec(any_step(), 0..120),
        1 => slow_server(),
        1 => hasty_reconnects(),
    ]
}

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        15 => user_step(),
        8 => Just(Step::ServerHandles),
        8 => Just(Step::TipHandles),
        3 => Just(Step::Connect),
        1 => (0..4usize, any::<bool>())
            .prop_map(|(received, noticed)| Step::Disconnect { received, noticed }),
        2 => Just(Step::LateAttach),
        1 => Just(Step::LeaseExpires),
        1 => Just(Step::Repeat),
        1 => Just(Step::Restart),
    ]
}

fn user_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => Just(Step::Key(Key::Letter)),
        2 => Just(Step::Key(Key::Space)),
        1 => Just(Step::Key(Key::Enter)),
        2 => Just(Step::Key(Key::ShiftDown)),
        2 => Just(Step::Key(Key::ShiftUp)),
        1 => mode().prop_map(Step::SetMode),
        2 => Just(Step::PassedKey),
        1 => Just(Step::Cancel),
    ]
}

fn mode() -> impl Strategy<Value = Mode> {
    prop_oneof![Just(Mode::Native), Just(Mode::Ascii)]
}

const CONNECT: [Step; 3] = [Step::Connect, Step::ServerHandles, Step::TipHandles];

/// 构造建连后 Server 几乎不消费消息的场景，用于触发未确认输入达到 `WINDOW` 上限。
fn slow_server() -> impl Strategy<Value = Vec<Step>> {
    let stalled = prop::collection::vec(user_step(), 0..120);
    let rest = prop::collection::vec(any_step(), 0..20);
    (stalled, rest)
        .prop_map(|(stalled, rest)| CONNECT.into_iter().chain(stalled).chain(rest).collect())
}

/// 构造连续快速断开重连的场景，使多条连接的 `Attach` 更容易乱序到达。
fn hasty_reconnects() -> impl Strategy<Value = Vec<Step>> {
    let lost = Step::Disconnect {
        received: 0,
        noticed: false,
    };
    let reconnects = [lost, Step::Connect, lost, Step::Connect];
    let typed = prop::collection::vec(user_step(), 0..5);
    let rest = prop::collection::vec(any_step(), 0..20);
    (typed, rest).prop_map(move |(typed, rest)| {
        CONNECT
            .into_iter()
            .chain(typed)
            .chain(reconnects)
            .chain(rest)
            .collect()
    })
}
