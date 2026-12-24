use proptest::prelude::*;
use prost::Message;
use weasel_ipc_core::message::{Attach, Input, Outcome, Position, ProbeId, Progress, Seq, Update};

use super::{
    proto::{CandidatePage, ClientFrame, Key, Policy, RendererPreedit, ServerFrame},
    *,
};

// 属性测试策略定义：编解码转换不依赖具体取值范围，保持样本结构简单便于生成易读的反例。
fn seq() -> impl Strategy<Value = Seq> {
    any::<u64>().prop_map(Seq)
}

fn mode() -> impl Strategy<Value = Mode> {
    prop_oneof![Just(Mode::Native), Just(Mode::Ascii)]
}

fn session() -> impl Strategy<Value = SessionId> {
    any::<[u8; ID_LENGTH]>().prop_map(SessionId)
}

fn progress() -> impl Strategy<Value = Progress> {
    (seq(), seq()).prop_map(|(cancel, applied)| Progress { cancel, applied })
}

fn candidate_action() -> impl Strategy<Value = proto::CandidateAction> {
    use proto::candidate_action::Action::{PageNext, Select};
    let action = prop_oneof![
        any::<u32>().prop_map(Select),
        any::<bool>().prop_map(PageNext)
    ];
    (any::<u64>(), action).prop_map(|(candidates_seq, action)| proto::CandidateAction {
        candidates_seq,
        action: Some(action),
    })
}

fn action() -> impl Strategy<Value = Action> {
    let key = (any::<i32>(), any::<i32>(), any::<bool>(), any::<bool>()).prop_map(
        |(keycode, modifiers, released, is_private)| Key {
            keycode,
            modifiers,
            released,
            is_private,
        },
    );
    prop_oneof![
        key.prop_map(Action::Key),
        candidate_action().prop_map(Action::Candidate),
        mode().prop_map(Action::SetMode),
        Just(Action::Unknown),
    ]
}

fn to_server() -> impl Strategy<Value = ToServer> {
    let attach = (
        prop::option::of(session()),
        progress(),
        prop::option::of(mode()),
    );
    prop_oneof![
        attach.prop_map(|(session, progress, mode)| ToServer::Attach(Attach {
            session,
            progress,
            mode,
        })),
        (seq(), progress(), action()).prop_map(|(seq, progress, action)| ToServer::Input(Input {
            seq,
            progress,
            action,
        })),
        progress().prop_map(ToServer::Sync),
        any::<u64>().prop_map(|id| ToServer::Probe(ProbeId(id))),
    ]
}

fn position() -> impl Strategy<Value = Position<Mode>> {
    (seq(), seq(), mode()).prop_map(|(cancel, last, mode)| Position { cancel, last, mode })
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..8).prop_map(String::from_iter)
}

fn composition() -> impl Strategy<Value = Composition> {
    let renderer_preedit = (text(), any::<u32>())
        .prop_map(|(text, cursor_utf16)| RendererPreedit { text, cursor_utf16 });
    let fields = (
        text(),
        any::<u32>(),
        text(),
        prop::option::of(renderer_preedit),
    );
    fields.prop_map(
        |(preedit, cursor_utf16, raw_input, renderer_preedit)| Composition {
            preedit,
            cursor_utf16,
            raw_input,
            renderer_preedit,
        },
    )
}

fn snapshot() -> impl Strategy<Value = Snapshot> {
    let composition = prop::option::of((composition(), seq()));
    (any::<u64>(), session(), position(), composition).prop_map(
        |(id, session, position, composition)| {
            let (composition, candidates) = composition.unzip();
            Snapshot {
                probe: ProbeId(id),
                session,
                position,
                composition,
                candidates: candidates.unwrap_or_default(),
            }
        },
    )
}

fn candidate_page() -> impl Strategy<Value = CandidatePage> {
    let candidates = prop::collection::vec(text(), 1..4);
    let page = (candidates, any::<prop::sample::Index>()).prop_map(|(candidates, selected)| {
        CandidatePage {
            selected: selected.index(candidates.len()) as u32,
            candidates,
        }
    });
    prop::option::of(page).prop_map(Option::unwrap_or_default)
}

fn outcome() -> impl Strategy<Value = Outcome<Output>> {
    (
        any::<bool>(),
        text(),
        prop::option::of((composition(), seq())),
        candidate_page(),
        any::<bool>(),
        prop::option::of(any::<u64>()),
    )
        .prop_map(
            |(handled, commit, composition, page, open_emoji_panel, mode_indicator)| {
                // 不存在 composition 时，候选列表 `seq` 保持默认值
                let (composition, candidates) = composition.unzip();
                Outcome {
                    output: Output {
                        handled,
                        commit,
                        composition,
                        candidates: page,
                        open_emoji_panel,
                        mode_indicator,
                    },
                    candidates: candidates.unwrap_or_default(),
                }
            },
        )
}

fn update() -> impl Strategy<Value = Update<Output, Mode>> {
    (seq(), seq(), outcome(), mode()).prop_map(|(seq, cancel, outcome, mode)| Update {
        seq,
        cancel,
        result: (seq > cancel).then_some(outcome),
        mode,
    })
}

fn policy() -> impl Strategy<Value = Policy> {
    any::<bool>().prop_map(|allow_rime_in_secure_fields| Policy {
        allow_rime_in_secure_fields,
    })
}

fn send<Frame: Message + Default>(frame: &Frame) -> Frame {
    Frame::decode(&*frame.encode_to_vec()).unwrap()
}

proptest! {
    #[test]
    fn server_receives_what_the_tip_sent(
        message in to_server(),
        tip in prop::option::of(any::<[u8; ID_LENGTH]>().prop_map(TipId)),
        focused in any::<bool>(),
    ) {
        let sender = Sender { tip, focused };
        let received = FromTip::from(send(&ClientFrame::new(message.clone(), sender)));
        let (tip, focused) = match message {
            ToServer::Attach(_) => (tip, None),
            ToServer::Sync(_) => (None, Some(focused)),
            ToServer::Input(_) | ToServer::Probe(_) => (None, None),
        };
        prop_assert_eq!(received, FromTip::Protocol { message, tip, focused });
    }

    #[test]
    fn tip_receives_the_update(update in update(), policy in policy()) {
        let frame = ServerFrame::new(ToTip::Update(update.clone()), policy);
        prop_assert_eq!(FromServer::from(send(&frame)), FromServer::Update { update, policy });
    }

    #[test]
    fn tip_receives_the_snapshot(snapshot in snapshot(), policy in policy()) {
        let frame = ServerFrame::new(ToTip::Probed(snapshot.clone()), policy);
        prop_assert_eq!(FromServer::from(send(&frame)), FromServer::Probed(snapshot));
    }

    #[test]
    fn tip_receives_the_position(
        session in session(),
        position in position(),
        policy in policy(),
        probes in any::<bool>(),
    ) {
        let attached = ToTip::Attached { session, position, probes };
        let attached = ServerFrame::new(attached, policy);
        prop_assert_eq!(
            FromServer::from(send(&attached)),
            FromServer::Attached { session, position, policy, probes }
        );
        let synced = ServerFrame::new(ToTip::Synced(position), policy);
        prop_assert_eq!(
            FromServer::from(send(&synced)),
            FromServer::Synced { position, mode_indicator: None }
        );
    }

    #[test]
    fn any_bytes_are_accepted(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        if let Ok(frame) = ClientFrame::decode(&*bytes) {
            let _ = FromTip::from(frame);
        }
        if let Ok(frame) = ServerFrame::decode(&*bytes) {
            let _ = FromServer::from(frame);
        }
    }

    #[test]
    fn debug_output_never_contains_what_the_user_typed(outcome in outcome()) {
        let typed = "啊";
        let mut output = outcome.output;
        output.commit = typed.into();
        output.candidates.candidates = vec![typed.into()];
        if let Some(composition) = &mut output.composition {
            composition.preedit = typed.into();
            composition.raw_input = typed.into();
            composition.renderer_preedit = Some(RendererPreedit {
                text: typed.into(),
                cursor_utf16: 0,
            });
        }
        let update = Update {
            seq: Seq(1),
            cancel: Seq(0),
            result: Some(Outcome { output, candidates: outcome.candidates }),
            mode: Mode::Native,
        };
        let frame = ServerFrame::new(ToTip::Update(update.clone()), Policy::default());
        let logged = format!("{update:?} {frame:?}");
        prop_assert!(!logged.contains(typed));
    }
}

#[test]
fn debug_output_never_contains_the_key() {
    let key = Key {
        keycode: 0x61,
        modifiers: 0,
        released: false,
        is_private: false,
    };
    assert_eq!(format!("{key:?}"), "Key { released: false, .. }");
}

#[test]
fn unusable_messages_are_reported() {
    use proto::{client_frame::Body, input::Event as WireEvent};

    let input = |event| ClientFrame {
        body: Some(Body::Input(proto::Input {
            seq: 1,
            progress: None,
            event,
        })),
    };
    let empty_click = WireEvent::CandidateAction(proto::CandidateAction::default());
    for event in [None, Some(empty_click)] {
        let FromTip::Protocol { message, .. } = input(event).into() else {
            panic!("输入必须得到答复");
        };
        assert!(matches!(
            message,
            ToServer::Input(Input {
                action: Action::Unknown,
                ..
            })
        ));
    }

    let attach = ClientFrame {
        body: Some(Body::Attach(proto::Attach {
            min_version: VERSION + 1,
            max_version: VERSION + 1,
            ..Default::default()
        })),
    };
    assert_eq!(FromTip::from(attach), FromTip::UnsupportedVersion);
}

#[test]
fn an_invalid_candidate_page_is_limited() {
    use crate::rpc::limits::protocol::MAX_CANDIDATES_PER_PAGE;

    let page = CandidatePage {
        candidates: vec![String::new(); MAX_CANDIDATES_PER_PAGE + 1],
        selected: u32::MAX,
    };
    let update = proto::Update {
        seq: 1,
        candidate_page: Some(page),
        ..Default::default()
    };
    let frame = ServerFrame {
        body: Some(proto::server_frame::Body::Update(update)),
    };
    let FromServer::Update { update, .. } = frame.into() else {
        panic!("无法解码 Update");
    };
    let page = update.result.map(|outcome| outcome.output.candidates);
    let page = page.unwrap_or_default();
    assert_eq!(page.candidates.len(), MAX_CANDIDATES_PER_PAGE);
    assert_eq!(page.selected as usize, MAX_CANDIDATES_PER_PAGE - 1);
}
