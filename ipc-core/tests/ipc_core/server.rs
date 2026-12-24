//! 验证在任意断线、重启和取消场景下，TIP 收到的数据结果与无故障引擎完全一致，且多 TIP 调度互不阻塞。

use std::iter;

use proptest::prelude::*;
use weasel_ipc_core::{
    client::Client,
    message::{Attach, Input, Outcome, Position, ProbeId, Progress, Seq, ToServer, Update, WINDOW},
    server::{Schedule, Work},
};

use crate::support::{
    config, first_violation,
    link::{Link, Sabotage},
    steps,
};

proptest! {
    #![proptest_config(config())]

    #[test]
    fn faults_do_not_change_results(steps in steps()) {
        Link::new(Sabotage::None).run(&steps)?;
    }
}

#[test]
fn broken_rules_are_caught() {
    for (sabotage, property) in [
        (Sabotage::ResultsNotResent, "KeysResolve"),
        (Sabotage::TrimEarly, "KeysResolve"),
        (Sabotage::KeepKeys, "KeysFresh"),
        (Sabotage::ModeLost, "ModeHonoured"),
    ] {
        let error = first_violation(steps(), |steps| Link::new(sabotage).run(&steps));
        assert!(error.contains(property), "{sabotage:?}: {error}");
    }
}

proptest! {
    #![proptest_config(config())]

    /// 对应 `HeadLatencyBounded`：其他连接积压再多消息，每轮调度中也各只执行一项，不会饿死新连接。
    #[test]
    fn busy_tips_do_not_delay_others(
        backlog in prop::collection::vec(1..=WINDOW, 1..8),
        started in 0..WINDOW,
    ) {
        let mut schedule = Schedule::default();
        for (id, &count) in (1..).zip(&backlog) {
            for _ in 0..count {
                prop_assert_eq!(schedule.push(id, input()), Ok(()));
            }
        }
        for _ in 0..started {
            schedule.pop();
        }
        prop_assert_eq!(schedule.push(0, sync()), Ok(()));
        let ahead = iter::from_fn(|| schedule.pop())
            .take_while(|(connection, _)| *connection != 0)
            .count();
        prop_assert!(ahead <= backlog.len());
    }
}

#[test]
fn queue_of_one_connection_is_bounded() {
    let mut schedule = Schedule::default();
    let accepted = (0..10 * WINDOW)
        .take_while(|_| schedule.push(0, input()).is_ok())
        .count();
    assert!((WINDOW..=WINDOW + 2).contains(&accepted));
}

#[test]
fn waiting_syncs_are_merged() {
    let mut schedule = Schedule::default();
    for _ in 0..10 * WINDOW {
        assert_eq!(schedule.push(0, sync()), Ok(()));
    }
    assert_eq!(iter::from_fn(|| schedule.pop()).count(), 1);
}

/// `Probe` 之前的 `Sync` 可能携带了取消水位，必须先于 `Probe` 处理，因此合并 `Sync` 时不能跨过 `Probe`。
#[test]
fn syncs_are_not_merged_across_a_probe() {
    let probe = ToServer::Probe(ProbeId(1));
    let sent = [sync(), probe.clone(), sync(), sync()];
    let merged = [sync(), probe, sync()];

    let mut schedule = Schedule::default();
    for message in sent {
        assert_eq!(schedule.push(0, message), Ok(()));
    }
    let handled: Vec<_> = iter::from_fn(|| schedule.pop()).collect();
    assert_eq!(handled, merged.clone().map(|m| (0, Work::Message(m))));

    let mut client = Client::<(), (), ()>::new(None);
    client.connected();
    let start = Position {
        cancel: Seq(0),
        last: Seq(0),
        mode: (),
    };
    assert_eq!(client.attached((), start, true), None);
    while client.next_message().is_some() {}
    client.sync();
    client.probe();
    client.sync();
    client.sync();
    let sent: Vec<_> = iter::from_fn(|| client.next_message()).collect();
    assert_eq!(sent, merged);
}

#[test]
fn a_probe_has_its_own_place_in_the_queue() {
    let mut schedule = Schedule::default();
    let fills = |schedule: &mut Schedule<_, _, _, _>| {
        (0..10 * WINDOW)
            .take_while(|_| schedule.push(0, input()).is_ok())
            .count()
    };
    fills(&mut schedule);
    assert_eq!(schedule.push(0, ToServer::Probe(ProbeId(1))), Ok(()));
    assert_eq!(fills(&mut schedule), 0);
}

#[test]
fn disconnecting_drops_waiting_messages() {
    let mut schedule = Schedule::default();
    assert_eq!(schedule.push(0, attach()), Ok(()));
    assert_eq!(schedule.pop(), Some((0, Work::Message(attach()))));
    assert_eq!(schedule.push(0, input()), Ok(()));
    assert_eq!(schedule.push(1, input()), Ok(()));
    schedule.disconnect(0);
    let work: Vec<_> = iter::from_fn(|| schedule.pop()).collect();
    assert_eq!(work, [(1, Work::Message(input())), (0, Work::Disconnected)]);
}

/// 对应 `Bounded`：引擎停顿期间 TIP 反复断开重连，调度队列中不应无限堆积失效连接的工作项。
#[test]
fn reconnecting_while_the_engine_is_stalled_leaves_nothing_behind() {
    // 覆盖 Attach 前、Attach 后、Input 后三种断线时机
    for queued in 0..=2 {
        let mut schedule = Schedule::default();
        for connection in 0..10 * WINDOW {
            for message in [attach(), input()].into_iter().take(queued) {
                assert_eq!(schedule.push(connection, message), Ok(()));
            }
            schedule.disconnect(connection);
        }
        assert_eq!(schedule.pop(), None);
    }
}

#[test]
fn a_peer_cannot_void_an_input_that_was_not_cancelled() {
    let mut client = Client::<(), (), ()>::new(None);
    client.connected();
    let nowhere = Position {
        cancel: Seq(0),
        last: Seq(0),
        mode: (),
    };
    assert_eq!(client.attached((), nowhere, true), None);
    let seq = client.queue(());
    let update = |result| Update {
        seq,
        cancel: Seq(u64::MAX),
        result,
        mode: (),
    };
    assert_eq!(client.updated::<()>(update(None)), None);
    assert!(client.awaits(seq));

    let outcome = Outcome {
        output: (),
        candidates: seq,
    };
    assert_eq!(client.updated(update(Some(outcome.clone()))), Some(outcome));
    client.queue(());
    client.cancel();
    assert!(client.is_behind());
}

fn attach() -> ToServer<(), (), ()> {
    ToServer::Attach(Attach {
        session: None,
        progress: Progress::default(),
        mode: None,
    })
}

fn sync() -> ToServer<(), (), ()> {
    ToServer::Sync(Progress::default())
}

fn input() -> ToServer<(), (), ()> {
    ToServer::Input(Input {
        seq: Seq(1),
        progress: Progress::default(),
        action: (),
    })
}
