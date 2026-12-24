//! 通过与极简参考模型逐步骤比对，验证 `Sessions` 的连接归属、离线租约和会话数量上限。

use std::{collections::BTreeMap, time::Duration};

use proptest::{prelude::*, test_runner::TestCaseResult};
use weasel_ipc_core::{
    message::{Attach, Progress, ToServer, ToTip},
    server::{Engine, LEASE, MAX_SESSIONS, Reaction, Sessions, Work},
};

use crate::support::config;

type SessionId = usize;
type Connection = usize;

struct NoEngine;

impl Engine for NoEngine {
    type Action = ();
    type Mode = ();
    type Output = ();
    type Composition = ();

    fn is_release((): &()) -> bool {
        false
    }
    fn reset(&mut self) {}
    fn mode(&self) {}
    fn set_mode(&mut self, (): ()) {}
    fn composition(&self) -> Option<()> {
        None
    }
    fn process(&mut self, (): ()) -> Reaction<()> {
        Reaction {
            output: (),
            candidates_changed: false,
        }
    }
}

/// 连接和会话 ID 均从 0 开始分配，因此随机生成的 ID 有较高概率命中已存在或曾经存在的记录。
#[derive(Clone, Copy, Debug)]
enum Step {
    Attach {
        connection: Connection,
        session: Option<SessionId>,
    },
    Sync(Connection),
    Disconnect(Connection),
    Detach(Connection),
    Wait(Duration),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let connection = 0..8usize;
    let step = prop_oneof![
        4 => (connection.clone(), prop::option::of(0..8usize))
            .prop_map(|(connection, session)| Step::Attach { connection, session }),
        2 => connection.clone().prop_map(Step::Sync),
        2 => connection.clone().prop_map(Step::Disconnect),
        1 => connection.prop_map(Step::Detach),
        1 => (1..=2u32).prop_map(|halves| Step::Wait(LEASE / 2 * halves)),
    ];
    prop::collection::vec(step, 0..60)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Owner {
    connection: Connection,
    disconnected: Option<Duration>,
}

impl Owner {
    fn connected(connection: Connection) -> Self {
        Self {
            connection,
            disconnected: None,
        }
    }

    fn lease_end(&self) -> Option<Duration> {
        self.disconnected.map(|since| since + LEASE)
    }
}

#[derive(Default)]
struct Server {
    sessions: Sessions<Connection, SessionId, NoEngine>,
    opened: usize,
    now: Duration,
}

#[derive(Debug, PartialEq)]
enum Reply {
    Attached(SessionId),
    Refused,
    Synced,
    Nothing,
}

impl Server {
    fn attach(&mut self, connection: Connection, session: Option<SessionId>) -> Reply {
        let attach = Attach {
            session,
            progress: Progress::default(),
            mode: None,
        };
        self.receive(connection, Work::Message(ToServer::Attach(attach)))
    }

    fn receive(&mut self, connection: Connection, work: Work<SessionId, (), ()>) -> Reply {
        let opened = &mut self.opened;
        let replies = self.sessions.receive(connection, work, self.now, || {
            *opened += 1;
            Some((*opened - 1, NoEngine))
        });
        match replies.first() {
            None => Reply::Nothing,
            Some(ToTip::Attached { session, .. }) => Reply::Attached(*session),
            Some(ToTip::Refused) => Reply::Refused,
            Some(ToTip::Synced(_)) => Reply::Synced,
            Some(ToTip::Update(_) | ToTip::Probed(_) | ToTip::Busy) => unreachable!("没有输入"),
        }
    }
}

fn check(steps: &[Step]) -> TestCaseResult {
    let mut server = Server::default();
    let mut model: BTreeMap<SessionId, Owner> = BTreeMap::new();

    for &step in steps {
        let owned_by = |connection| {
            model
                .iter()
                .find(|(_, owner)| **owner == Owner::connected(connection))
                .map(|(id, _)| *id)
        };
        match step {
            Step::Attach {
                connection,
                session,
            } => {
                let known = session.and_then(|id| Some((id, model.get(&id)?)));
                let taken_over = known.is_some_and(|(_, owner)| owner.connection > connection);
                let expected = if owned_by(connection).is_some() || taken_over {
                    Reply::Nothing
                } else {
                    let id = known.map_or(server.opened, |(id, _)| id);
                    model.insert(id, Owner::connected(connection));
                    Reply::Attached(id)
                };
                prop_assert_eq!(server.attach(connection, session), expected);
            }
            Step::Sync(connection) => {
                let expected = match owned_by(connection) {
                    Some(_) => Reply::Synced,
                    None => Reply::Nothing,
                };
                let sync = Work::Message(ToServer::Sync(Progress::default()));
                prop_assert_eq!(server.receive(connection, sync), expected);
            }
            Step::Disconnect(connection) => {
                if let Some(id) = owned_by(connection) {
                    let disconnected = Some(server.now);
                    model.insert(
                        id,
                        Owner {
                            connection,
                            disconnected,
                        },
                    );
                }
                server.receive(connection, Work::Disconnected);
            }
            Step::Detach(connection) => {
                model.retain(|_, owner| *owner != Owner::connected(connection));
                server.receive(connection, Work::Detached);
            }
            Step::Wait(time) => {
                server.now += time;
                model.retain(|_, owner| owner.lease_end().is_none_or(|end| end > server.now));
                let next = model.values().filter_map(Owner::lease_end);
                prop_assert_eq!(server.sessions.expire(server.now), next.min());
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn sessions_follow_ownership_and_lease(steps in steps()) {
        check(&steps)?;
    }
}

#[test]
fn a_full_server_gives_up_the_session_disconnected_longest() {
    let mut server = Server::default();
    for id in 0..MAX_SESSIONS {
        assert_eq!(server.attach(id, None), Reply::Attached(id));
    }
    let (new, resumed) = (MAX_SESSIONS, MAX_SESSIONS + 1);
    assert_eq!(server.attach(new, None), Reply::Refused);

    let (newer, oldest) = (0, 1);
    server.receive(oldest, Work::Disconnected);
    server.now += Duration::from_secs(1);
    server.receive(newer, Work::Disconnected);

    assert_eq!(server.attach(new, None), Reply::Attached(MAX_SESSIONS));
    assert_eq!(server.attach(resumed, Some(newer)), Reply::Attached(newer));
}
