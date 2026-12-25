//! 验证 `CandidateWindow.tla` 中 I/O 线程相关的候选窗可见性规则：应隐藏的快照立刻隐藏，仍然有效的快照不受影响。

use proptest::prelude::*;
use weasel_common::message::RenderSnapshot;
use weasel_ipc_core::message::{Progress, Seq};

use super::*;

const V1_SESSION: u64 = 1;
const CONNECTIONS: usize = 3;

#[derive(Clone, Copy, Debug)]
enum Step {
    Sync {
        who: usize,
        cancel: u64,
        focused: bool,
    },
    Show {
        who: usize,
        revision: u64,
    },
    ShowV1,
    Reconnect(usize),
}

fn step() -> impl Strategy<Value = Step> {
    let who = 0..CONNECTIONS;
    prop_oneof![
        3 => (who.clone(), 0..8u64, prop::bool::weighted(0.8))
            .prop_map(|(who, cancel, focused)| Step::Sync { who, cancel, focused }),
        4 => (who.clone(), 1..10u64).prop_map(|(who, revision)| Step::Show { who, revision }),
        1 => Just(Step::ShowV1),
        1 => who.prop_map(Step::Reconnect),
    ]
}

fn content(session_id: u64, revision: u64) -> RenderSnapshot {
    RenderSnapshot {
        session_id,
        revision,
        visible: true,
        ..Default::default()
    }
}

struct Tip {
    _slot: Slot,
    connection: Connection,
    cancel: u64,
    focused: bool,
}

fn admit(hub: &Arc<Hub>, connection: Connection) -> (Slot, Admitted) {
    let slot = hub.accept(connection).expect("还有空位");
    let mut admitted = hub.request(connection, None, None);
    (slot, admitted.try_recv().expect("名额没有用完"))
}

fn report(hub: &Hub, connection: Connection, focused: bool) {
    let message = ToServer::Sync(Progress::default());
    let received = FromTip::Protocol {
        message,
        tip: None,
        focused: Some(focused),
    };
    assert_eq!(hub.receive(connection, received), Ok(()));
}

fn connect(hub: &Arc<Hub>, connection: Connection) -> Tip {
    let (slot, _) = admit(hub, connection);
    Tip {
        _slot: slot,
        connection,
        cancel: 0,
        focused: false,
    }
}

#[test]
fn visibility_requires_the_current_layout_request() {
    let hub = Arc::new(Hub::new(RendererPublisher::channel().0));
    let connection = Connection::FIRST;
    let (_slot, Admitted { mut frames, .. }) = admit(&hub, connection);
    let session = connection.renderer_session();
    for id in [0, 2] {
        hub.receive(
            connection,
            FromTip::Layout(proto::Layout {
                visibility_id: id,
                ..Default::default()
            }),
        )
        .unwrap();
        hub.visibility(session, 1, 100);
        hub.visibility(session, 0, 100);
        assert!(frames.try_recv().is_err());
    }
    for until in [100, 0] {
        hub.visibility(session, 2, until);
        assert!(
            matches!(frames.try_recv().unwrap().body, Some(proto::server_frame::Body::Visibility(report)) if report.visible_until_ms == until)
        );
    }
}

#[test]
fn a_refused_connection_is_closed_after_the_reply() {
    let hub = Arc::new(Hub::new(RendererPublisher::channel().0));
    let (_slot, Admitted { mut frames, .. }) = admit(&hub, Connection::FIRST);
    let refusal = weasel_common::input::rejected(proto::rejected::Reason::Overloaded);
    hub.send(Connection::FIRST, refusal.clone());
    assert_eq!(frames.try_recv(), Ok(refusal));
    assert_eq!(
        frames.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    );
}

/// 验证只要连接仍有未完成的工作（持有焦点、处于 composition、存在排队/处理中/未发送消息）就不会被回收；全部结束后立即回收，并在管道关闭释放槽位后接入等待中的新连接。
#[test]
fn a_connection_is_reclaimed_only_when_nothing_is_left_to_do() {
    let limits = Limits {
        open: 1,
        pending: 1,
    };
    let hub = Arc::new(Hub::with_limits(RendererPublisher::channel().0, limits));
    let old = Connection::FIRST;
    let new = old.next();
    let (old_slot, mut admitted) = admit(&hub, old);
    let _new_slot = hub.accept(new).unwrap();
    let mut answer = hub.request(new, None, None);
    let is_evicted = |admitted: &mut Admitted| admitted.evicted.try_recv().is_ok();

    // 尚未上报焦点或当前仍持有焦点时，不能回收
    assert!(!is_evicted(&mut admitted));
    report(&hub, old, true);
    while hub.next().is_some() {}
    assert!(!is_evicted(&mut admitted));

    // 依次验证处于 composition 状态、消息排队中、引擎处理中、下行消息尚未写完时均不会触发回收
    hub.set_composing(old, Some(Seq(1)));
    report(&hub, old, false);
    while hub.next().is_some() {}
    assert!(!is_evicted(&mut admitted));
    let cancel = Progress {
        cancel: Seq(1),
        applied: Seq(0),
    };
    let received = FromTip::Protocol {
        message: ToServer::Sync(cancel),
        tip: None,
        focused: Some(false),
    };
    assert_eq!(hub.receive(old, received), Ok(()));
    assert!(!is_evicted(&mut admitted));
    assert!(hub.next().is_some());
    assert!(!is_evicted(&mut admitted));
    hub.send(
        old,
        weasel_common::input::candidate_action(Default::default()),
    );
    assert!(hub.next().is_none());
    assert!(!is_evicted(&mut admitted));
    hub.sent(old);
    assert!(is_evicted(&mut admitted));

    // 只有等旧连接真正关闭、释放 Slot 后，等待中的新连接才能获得槽位
    assert!(answer.try_recv().is_err());
    drop(old_slot);
    assert!(answer.try_recv().is_ok());
}

/// 模拟引擎线程读取焦点状态前，多条 Sync 消息连续到达并合并的场景。
#[derive(Clone, Copy, Debug)]
enum FocusStep {
    Report(bool),
    EngineLooks,
}

proptest! {
    #[test]
    fn no_return_of_the_focus_is_missed(steps in prop::collection::vec(
        prop_oneof![any::<bool>().prop_map(FocusStep::Report), Just(FocusStep::EngineLooks)],
        0..20,
    )) {
        let hub = Arc::new(Hub::new(RendererPublisher::channel().0));
        let connection = Connection::FIRST;
        let _admitted = admit(&hub, connection);
        let (mut focused, mut gained) = (false, false);
        for step in steps {
            match step {
                FocusStep::Report(now) => {
                    report(&hub, connection, now);
                    gained |= now && !focused;
                    focused = now;
                }
                FocusStep::EngineLooks => {
                    let noticed = hub.take_focus_gained(connection);
                    prop_assert_eq!(noticed, std::mem::take(&mut gained) && focused);
                }
            }
        }
    }

    #[test]
    fn only_licensed_candidates_are_shown(steps in prop::collection::vec(step(), 0..40)) {
        let (renderer, screen) = RendererPublisher::channel();
        let hub = Arc::new(Hub::new(renderer.clone()));
        let mut connection = Connection::FIRST;
        let mut reconnect = || {
            connection = connection.next();
            connect(&hub, connection)
        };
        let mut tips = [(); CONNECTIONS].map(|()| reconnect());
        let mut expected: Option<(u64, u64)> = None;

        for step in steps {
            match step {
                Step::Sync { who, cancel, focused } => {
                    let tip = &mut tips[who];
                    tip.cancel = tip.cancel.max(cancel);
                    tip.focused = focused;
                    let progress = Progress { cancel: Seq(cancel), applied: Seq(0) };
                    let received = FromTip::Protocol {
                        message: ToServer::Sync(progress),
                        tip: None,
                        focused: Some(focused),
                    };
                    prop_assert_eq!(hub.receive(tip.connection, received), Ok(()));
                    let session = tip.connection.renderer_session();
                    expected = expected.filter(|&(shown, revision)| {
                        shown != session || (focused && revision > tip.cancel)
                    });
                }
                Step::Show { who, revision } => {
                    let tip = &tips[who];
                    let session = tip.connection.renderer_session();
                    hub.show(tip.connection, content(session, revision));
                    if tip.focused && revision > tip.cancel {
                        expected = Some((session, revision));
                    }
                }
                Step::ShowV1 => {
                    renderer.publish(content(V1_SESSION, 1));
                    expected = Some((V1_SESSION, 1));
                }
                Step::Reconnect(who) => {
                    let session = tips[who].connection.renderer_session();
                    hub.disconnect(tips[who].connection);
                    expected = expected.filter(|&(shown, _)| shown != session);
                    tips[who] = reconnect();
                }
            }
            let shown = screen.borrow().as_ref().and_then(|latest| {
                latest.visible.then_some((latest.session_id, latest.revision))
            });
            prop_assert_eq!(shown, expected);
        }
    }
}
