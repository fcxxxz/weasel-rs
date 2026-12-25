//! Server 发送给 TIP 的 v2 输入协议消息转换。

use weasel_ipc_core::message::{Outcome, Position, ProbeId, Seq, Update};

use crate::rpc::limits::protocol::MAX_CANDIDATES_PER_PAGE;

use super::{
    Composition, Mode, Output, SessionId, Snapshot, ToTip, VERSION,
    proto::{self, Policy, ServerFrame, rejected::Reason, server_frame::Body},
};

/// TIP 从 Server 接收并解码后的消息。
#[derive(Clone, Debug, PartialEq)]
pub enum FromServer {
    Attached {
        session: SessionId,
        position: Position<Mode>,
        policy: Policy,
        /// Server 是否支持 Probe 请求。
        probes: bool,
    },
    Rejected(proto::Rejected),
    Update {
        update: Update<Output, Mode>,
        policy: Policy,
    },
    Synced {
        position: Position<Mode>,
        mode_indicator: Option<u64>,
    },
    Probed(Snapshot),
    /// Server 在当前连接上仍有未完成的处理任务。
    Busy,
    /// Server 转发的用户候选窗操作，TIP 收到后会将其作为输入事件回传给 Server。
    Candidate(proto::CandidateAction),
    Visibility(proto::Visibility),
    /// 无法识别或格式无效的消息，TIP 应直接忽略。
    Unknown,
}

impl ServerFrame {
    pub fn new(message: ToTip, policy: Policy) -> Self {
        frame(match message {
            ToTip::Attached {
                session,
                position,
                probes,
            } => Body::Attached(proto::Attached {
                version: VERSION,
                session_id: session.0.to_vec(),
                last_seq: position.last.0,
                cancel_seq: position.cancel.0,
                ascii_mode: position.mode.is_ascii(),
                policy: Some(policy),
                supports_probe: probes,
            }),
            ToTip::Refused => return rejected(Reason::Overloaded),
            ToTip::Probed(snapshot) => Body::Snapshot(wire_snapshot(snapshot)),
            ToTip::Busy => Body::Busy(proto::Busy {}),
            ToTip::Update(update) => Body::Update(wire_update(update, policy)),
            ToTip::Synced(position) => Body::Synced(proto::Synced {
                cancel_seq: position.cancel.0,
                ascii_mode: position.mode.is_ascii(),
                last_seq: position.last.0,
                mode_indicator_id: None,
            }),
        })
    }
}

pub fn rejected(reason: Reason) -> ServerFrame {
    frame(Body::Rejected(proto::Rejected {
        reason: reason.into(),
        retry_after_ms: 0,
    }))
}

pub fn candidate_action(action: proto::CandidateAction) -> ServerFrame {
    frame(Body::CandidateAction(action))
}

fn frame(body: Body) -> ServerFrame {
    ServerFrame { body: Some(body) }
}

fn wire_update(update: Update<Output, Mode>, policy: Policy) -> proto::Update {
    let common = proto::Update {
        seq: update.seq.0,
        cancel_seq: update.cancel.0,
        ascii_mode: update.mode.is_ascii(),
        policy: Some(policy),
        ..Default::default()
    };
    let Some(Outcome { output, candidates }) = update.result else {
        return common;
    };
    proto::Update {
        handled: output.handled,
        commit: output.commit,
        composition: output
            .composition
            .map(|composition| wire_composition(composition, candidates)),
        open_emoji_panel: output.open_emoji_panel,
        mode_indicator_id: output.mode_indicator,
        candidate_page: (!output.candidates.candidates.is_empty()).then_some(output.candidates),
        ..common
    }
}

fn wire_composition(composition: Composition, candidates: Seq) -> proto::Composition {
    proto::Composition {
        preedit: composition.preedit,
        cursor_utf16: composition.cursor_utf16,
        raw_input: composition.raw_input,
        renderer_preedit: composition.renderer_preedit,
        candidates_seq: candidates.0,
    }
}

fn wire_snapshot(snapshot: Snapshot) -> proto::Snapshot {
    proto::Snapshot {
        probe_id: snapshot.probe.0,
        session_id: snapshot.session.0.to_vec(),
        last_seq: snapshot.position.last.0,
        cancel_seq: snapshot.position.cancel.0,
        ascii_mode: snapshot.position.mode.is_ascii(),
        composition: snapshot
            .composition
            .map(|composition| wire_composition(composition, snapshot.candidates)),
    }
}

impl From<ServerFrame> for FromServer {
    fn from(frame: ServerFrame) -> Self {
        match frame.body {
            Some(Body::Attached(attached)) => {
                let Some(session) = SessionId::from_wire(&attached.session_id) else {
                    return Self::Unknown;
                };
                Self::Attached {
                    session,
                    position: Position {
                        cancel: Seq(attached.cancel_seq),
                        last: Seq(attached.last_seq),
                        mode: Mode::from_ascii(attached.ascii_mode),
                    },
                    policy: attached.policy.unwrap_or_default(),
                    probes: attached.supports_probe,
                }
            }
            Some(Body::Rejected(rejected)) => Self::Rejected(rejected),
            Some(Body::Update(update)) => {
                let policy = update.policy.unwrap_or_default();
                Self::Update {
                    update: read_update(update),
                    policy,
                }
            }
            Some(Body::Synced(synced)) => Self::Synced {
                position: Position {
                    cancel: Seq(synced.cancel_seq),
                    last: Seq(synced.last_seq),
                    mode: Mode::from_ascii(synced.ascii_mode),
                },
                mode_indicator: synced.mode_indicator_id,
            },
            Some(Body::Busy(_)) => Self::Busy,
            Some(Body::Snapshot(snapshot)) => {
                read_snapshot(snapshot).map_or(Self::Unknown, Self::Probed)
            }
            Some(Body::CandidateAction(action)) => Self::Candidate(action),
            Some(Body::Visibility(report)) => Self::Visibility(report),
            None => Self::Unknown,
        }
    }
}

fn read_update(update: proto::Update) -> Update<Output, Mode> {
    let (composition, candidates) = read_composition(update.composition);
    let output = Output {
        handled: update.handled,
        commit: update.commit,
        composition,
        candidates: read_candidates(update.candidate_page.unwrap_or_default()),
        open_emoji_panel: update.open_emoji_panel,
        mode_indicator: update.mode_indicator_id,
    };
    Update {
        seq: Seq(update.seq),
        cancel: Seq(update.cancel_seq),
        result: (update.seq > update.cancel_seq).then_some(Outcome { output, candidates }),
        mode: Mode::from_ascii(update.ascii_mode),
    }
}

/// 宿主会用数量和选中项索引自己的数组，因此限制在有效范围内。
fn read_candidates(mut page: proto::CandidatePage) -> proto::CandidatePage {
    page.candidates.truncate(MAX_CANDIDATES_PER_PAGE);
    page.candidates.shrink_to_fit();
    let last = page.candidates.len().saturating_sub(1);
    page.selected = page.selected.min(last as u32);
    page
}

fn read_snapshot(snapshot: proto::Snapshot) -> Option<Snapshot> {
    let (composition, candidates) = read_composition(snapshot.composition);
    Some(Snapshot {
        probe: ProbeId(snapshot.probe_id),
        session: SessionId::from_wire(&snapshot.session_id)?,
        position: Position {
            cancel: Seq(snapshot.cancel_seq),
            last: Seq(snapshot.last_seq),
            mode: Mode::from_ascii(snapshot.ascii_mode),
        },
        composition,
        candidates,
    })
}

/// 解码 protobuf 中的 composition 及其对应的候选列表 `seq`；无 composition 时候选 `seq` 返回默认值。
fn read_composition(composition: Option<proto::Composition>) -> (Option<Composition>, Seq) {
    let candidates = composition.as_ref().map(|wire| Seq(wire.candidates_seq));
    let composition = composition.map(|wire| Composition {
        preedit: wire.preedit,
        cursor_utf16: wire.cursor_utf16,
        raw_input: wire.raw_input,
        renderer_preedit: wire.renderer_preedit,
    });
    (composition, candidates.unwrap_or_default())
}
