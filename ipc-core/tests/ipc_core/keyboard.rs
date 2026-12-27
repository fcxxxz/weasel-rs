//! 验证在任意引擎延迟、断线、重启和宿主拒绝编辑等故障下，按键顺序始终保持正确，且每个按键都能在时限内落定。

use std::iter;

use std::time::Duration;

use proptest::prelude::*;
use weasel_ipc_core::{
    client::PROGRESS_LIMIT,
    keyboard::{FAST_WAIT, GIVE_UP, INSPECT_INTERVAL, KeyKind, OUTPUT_TIMEOUT, PAUSE, SLOW_WAIT},
    server::WORK_LIMIT,
};

use crate::support::{
    config,
    desk::{Damage, Desk, Direction, Fate, Step},
};

/// 模拟前方排队了多个其他 TIP、各自耗时接近 [`WORK_LIMIT`] 时的共享引擎延迟。
const SHARED_ENGINE_LATENCY: Duration = WORK_LIMIT.saturating_mul(4);

fn key() -> impl Strategy<Value = Step> {
    let kind = prop_oneof![
        6 => Just(KeyKind::Letter),
        3 => Just(KeyKind::Pick),
        2 => Just(KeyKind::Control),
        1 => Just(KeyKind::Combo),
    ];
    let fate = prop_oneof![
        6 => Just(Fate::Compose),
        2 => Just(Fate::Commit),
        1 => Just(Fate::Replace),
        2 => Just(Fate::Refuse),
    ];
    (kind, fate).prop_map(|(kind, fate)| Step::Type { kind, fate })
}

fn step() -> impl Strategy<Value = Step> {
    let writable = || prop::bool::weighted(0.6);
    let time = prop::sample::select(vec![
        Duration::from_millis(5),
        FAST_WAIT,
        SLOW_WAIT,
        PAUSE,
        GIVE_UP / 3,
        GIVE_UP,
        OUTPUT_TIMEOUT,
        PROGRESS_LIMIT / 2,
        INSPECT_INTERVAL,
    ]);
    prop_oneof![
        14 => key(),
        14 => (writable(), 0..3usize)
            .prop_map(|(writable, handled)| Step::Deliver { writable, handled }),
        6 => Just(Step::Release),
        1 => any::<bool>().prop_map(|english| Step::SetMode { english }),
        1 => (any::<bool>(), any::<bool>())
            .prop_map(|(picks, stale)| Step::Click { picks, stale }),
        5 => Just(Step::Grant),
        1 => Just(Step::LoseSentKeys),
        1 => writable().prop_map(|writable| Step::Blur { writable }),
        2 => time.prop_map(Step::Elapse),
        6 => Just(Step::ServerHandles),
        4 => Just(Step::TipReceives),
        3 => Just(Step::Connect),
        1 => Just(Step::Disconnect),
        1 => Just(Step::Restart),
        1 => prop::sample::select(vec![Direction::ToServer, Direction::ToTip])
            .prop_map(Step::Stall),
        2 => Just(Step::Repeat),
        1 => Just(Step::Sync),
        1 => prop::bool::weighted(0.8).prop_map(Step::Focus),
        1 => Just(Step::OtherTipMode),
    ]
}

fn user_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => key(),
        4 => Just(Step::Deliver { writable: true, handled: 0 }),
        1 => Just(Step::Release),
        1 => any::<bool>().prop_map(|english| Step::SetMode { english }),
        1 => Just(Step::Grant),
        1 => Just(Step::Blur { writable: true }),
        2 => Just(Step::Sync),
    ]
}

/// 生成延迟时长：大多数较短，偶尔覆盖完整区间及上限边界。
fn ms_up_to(limit: Duration) -> impl Strategy<Value = Duration> {
    let limit = limit.as_millis() as u64;
    prop_oneof![0..=limit / 100, 0..=limit, Just(limit)].prop_map(Duration::from_millis)
}

/// 构造宿主持续拒绝编辑的场景（Server 可能正常处理也可能停滞），用于压测各队列达到容量上限时的行为。
fn stalled() -> impl Strategy<Value = Vec<Step>> {
    let typed = prop::collection::vec(key(), 0..160);
    (typed, prop::sample::select(vec![0, 2])).prop_map(|(typed, handled)| {
        let deliver = Step::Deliver {
            writable: false,
            handled,
        };
        typed.into_iter().flat_map(|key| [key, deliver]).collect()
    })
}

/// 构造连接单向丢包停滞后，用户仍继续输入且可能收到过时回复的场景。
fn lost_link() -> impl Strategy<Value = Vec<Step>> {
    let direction = prop::sample::select(vec![Direction::ToServer, Direction::ToTip]);
    let time = prop::sample::select(vec![GIVE_UP, PROGRESS_LIMIT / 2, PROGRESS_LIMIT - GIVE_UP]);
    let meanwhile = prop_oneof![
        1 => key(),
        1 => Just(Step::Deliver { writable: true, handled: 1 }),
        1 => Just(Step::Repeat),
        2 => time.prop_map(Step::Elapse),
    ];
    let typed = prop::collection::vec(user_step(), 0..6);
    (typed, direction, prop::collection::vec(meanwhile, 0..12)).prop_map(
        |(typed, direction, meanwhile)| {
            let connect = [Step::Connect, Step::ServerHandles, Step::TipReceives];
            let lost = vec![Step::Stall(direction)];
            [connect.to_vec(), typed, lost, meanwhile].concat()
        },
    )
}

/// 构造两端空闲并触发 `Probe` 核对后，在快照返回前又交错发生其他事件的场景。
fn inspected() -> impl Strategy<Value = Vec<Step>> {
    let meanwhile = prop_oneof![
        3 => user_step(),
        2 => Just(Step::ServerHandles),
        1 => Just(Step::TipReceives),
        1 => Just(Step::OtherTipMode),
    ];
    let round = (
        prop::collection::vec(user_step(), 0..5),
        prop::collection::vec(meanwhile, 0..6),
    );
    prop::collection::vec(round, 1..5).prop_map(|rounds| {
        let quiet = [Step::ServerHandles, Step::TipReceives].repeat(6);
        let start = vec![Step::Connect, Step::Focus(true)];
        let rounds = rounds.into_iter().flat_map(|(typed, meanwhile)| {
            let due = vec![Step::Elapse(INSPECT_INTERVAL)];
            [typed, quiet.clone(), due, meanwhile, quiet.clone()].concat()
        });
        start.into_iter().chain(rounds).collect()
    })
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let any_steps = || prop::collection::vec(step(), 0..80);
    prop_oneof![
        4 => prop::collection::vec(step(), 0..150),
        1 => lost_link(),
        1 => inspected(),
        1 => (any_steps(), stalled(), any_steps()).prop_map(|(before, stalled, after)| {
            [before, vec![Step::Connect], stalled, after].concat()
        }),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn keys_go_to_the_right_place_in_order(steps in steps()) {
        Desk::new().run(&steps)?;
    }

    #[test]
    fn a_slow_server_is_not_replaced(work in prop::collection::vec(
        (user_step(), ms_up_to(2 * WORK_LIMIT), ms_up_to(SHARED_ENGINE_LATENCY)),
        0..60,
    )) {
        Desk::new().run_with_slow_server(&work)?;
    }

    #[test]
    fn damaged_state_recovers_without_any_key(
        steps in prop::collection::vec(user_step(), 0..20),
        damage in prop::sample::select(vec![
            Damage::Phase,
            Damage::LostPreedit,
            Damage::LostView,
            Damage::ExtraView,
            Damage::Mode,
        ]),
        meanwhile in prop::collection::vec(key(), 0..3),
    ) {
        let connect = vec![Step::Connect];
        let typed: Vec<_> = meanwhile
            .into_iter()
            .flat_map(|key| [key, Step::Deliver { writable: true, handled: 1 }])
            .collect();
        Desk::new().run_damaged(&[connect, steps].concat(), damage, &typed)?;
    }

    /// preedit 丢失后切换输入框，旧内容不得进入新输入框。
    #[test]
    fn a_lost_preedit_does_not_reach_the_next_document(
        composed in 1..4usize,
        meanwhile in prop::collection::vec(key(), 1..4),
    ) {
        let press = |key| {
            let deliver = Step::Deliver { writable: true, handled: 1 };
            [key, deliver, Step::Release, deliver]
        };
        let letter = Step::Type { kind: KeyKind::Letter, fate: Fate::Compose };
        let steps = iter::once(Step::Connect)
            .chain(iter::repeat_n(letter, composed).flat_map(press));
        let typed = iter::once(Step::Blur { writable: true })
            .chain(meanwhile.into_iter().flat_map(press));
        Desk::new().run_damaged(
            &steps.collect::<Vec<_>>(),
            Damage::LostPreedit,
            &typed.collect::<Vec<_>>(),
        )?;
    }

    #[test]
    fn keys_are_settled_in_time(steps in steps()) {
        Desk::new().run_then_everything_hangs(&steps)?;
    }
}

/// 定向覆盖随机序列难以命中的场景：每条结果返回前就按下下一个键，使队列始终非空，
/// 验证正常慢速输入不会误判为连接停滞。
#[test]
fn typing_without_a_pause_does_not_replace_the_link() -> Result<(), TestCaseError> {
    let latency = GIVE_UP / 4;
    let typed = Step::Type {
        kind: KeyKind::Letter,
        fate: Fate::Compose,
    };
    let deliver = Step::Deliver {
        writable: true,
        handled: 0,
    };
    let presses = 2 * PROGRESS_LIMIT.as_millis() / latency.as_millis();
    let work: Vec<_> = (0..presses)
        .flat_map(|_| {
            let press = (typed, Duration::ZERO, latency);
            [press, (deliver, latency, latency)]
        })
        .collect();
    let mut head = work[..2].to_vec();
    // 第二个键在第一个键的结果返回前按下
    head[1].1 = latency / 2;
    Desk::new().run_with_slow_server(&[head, work].concat())
}

/// 定向覆盖随机序列难以命中的场景：前序文本因宿主拒绝而超时丢弃时，
/// 只禁止补发此前排队的 Enter，拒绝后新按下的 Enter 仍应送达。
#[test]
fn enter_waiting_for_the_engine_is_not_sent_after_refusal() -> Result<(), TestCaseError> {
    let typed = |kind, fate| Step::Type { kind, fate };
    let deliver = |handled| Step::Deliver {
        writable: false,
        handled,
    };
    let half = Step::Elapse(OUTPUT_TIMEOUT / 2);
    let delivered = Desk::new().run(&[
        Step::Connect,
        typed(KeyKind::Letter, Fate::Commit),
        deliver(2),
        half,
        typed(KeyKind::Control, Fate::Refuse),
        deliver(0),
        half,
        typed(KeyKind::Control, Fate::Refuse),
        deliver(0),
    ])?;
    prop_assert_eq!(delivered, [2], "NoSendAfterRefusal");
    Ok(())
}

/// 英文模式下 Server 停止响应，等待超时的按键不影响后续按键直通。
#[test]
fn english_keys_reach_the_host_while_the_server_hangs() -> Result<(), TestCaseError> {
    let press = |kind| {
        let deliver = Step::Deliver {
            writable: true,
            handled: 0,
        };
        let fate = Fate::Refuse;
        [Step::Type { kind, fate }, deliver]
    };
    let start = [
        Step::Connect,
        Step::ServerHandles,
        Step::TipReceives,
        Step::SetMode { english: true },
        Step::ServerHandles,
        Step::ServerHandles,
        Step::TipReceives,
    ];
    let typed = [KeyKind::Letter, KeyKind::Letter, KeyKind::Pick].map(press);
    let typed = Desk::new().run_natively(&[&start[..], &typed.concat()].concat())?;
    prop_assert_eq!(typed, [0, 1, 2], "UsableTakesLetter");
    Ok(())
}

/// 引擎持续忙于其他 TIP 时，定期发回的 `Busy` 通知不能无限延长 `Probe` 的超时期限。
#[test]
fn notices_do_not_extend_a_probe() -> Result<(), TestCaseError> {
    Desk::new().run_unanswered_probe()
}

#[test]
fn an_outdated_probe_is_not_progress() -> Result<(), TestCaseError> {
    Desk::new().run_outdated_probe()
}

#[test]
fn an_idle_link_is_probed_on_time() -> Result<(), TestCaseError> {
    Desk::new().run_idle()
}
