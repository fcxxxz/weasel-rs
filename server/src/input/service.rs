//! 在引擎线程上驱动 v2 输入会话。每次调用 `step` 只处理一项工作，以便与 v1 消息交替调度、避免饿死任一方。

use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use weasel_common::{
    input::{
        Action, Mode, SessionId, ToServer, ToTip,
        proto::{Layout, Policy, Rect, ServerFrame, server_frame::Body},
    },
    message::{ModeIndicatorReason, RenderRect},
    settings::ConfigSnapshot,
};
use weasel_ipc_core::{
    message::Seq,
    server::{Engine, Sessions, Work},
};

use super::{
    Hub,
    hub::Connection,
    ime::{self, RimeIme},
};
use crate::{
    engine::InputModeIndicatorPolicy,
    librime::Librime,
    renderer_bridge::{RendererPublisher, render_snapshot},
};

/// 引擎线程上所有会话共享的配置与运行时状态，v1 与 v2 共用同一份实例。
pub(crate) struct Shared {
    /// 全局共享的 ASCII 模式状态；`Some` 表示所有应用共用同一模式，`None` 表示各应用独立维护。
    pub global_ascii: Cell<Option<bool>>,
    pub allow_rime_in_secure_fields: bool,
    /// 是否在内联 preedit 位置预览候选上屏文本，而非原始输入编码。
    pub previews_commit: bool,
    pub indicator_policy: InputModeIndicatorPolicy,
    pub settings: Option<ConfigSnapshot>,
    pub renderer: RendererPublisher,
    pub next_indicator: Cell<u64>,
}

impl Shared {
    pub fn allocate_indicator(&self) -> u64 {
        ime::allocate(&self.next_indicator)
    }

    /// 查询指定应用的布尔配置项，未单独配置时回退到全局值；读取失败或配置无效时记录日志并返回 `None`。
    pub fn app_setting(&self, executable: Option<&str>, name: &str) -> Option<bool> {
        self.settings
            .as_ref()?
            .app_bool(executable.unwrap_or_default(), name)
            .inspect_err(|error| tracing::error!(%error, "invalid application setting"))
            .ok()
    }
}

pub(crate) struct Service {
    hub: Arc<Hub>,
    shared: Rc<Shared>,
    sessions: Sessions<Connection, SessionId, RimeIme>,
    attached: HashMap<Connection, Attached>,
    started: Instant,
}

#[derive(Default)]
struct Attached {
    /// 当前这轮 composition 起始于哪个输入 seq。应用进度早于该 seq 的光标 Layout 属于上一轮状态，不能用于当前候选窗定位。
    composing_since: Option<Seq>,
}

impl Attached {
    /// 根据最新输出更新当前 composition 的起始 seq。发生取消后重新进入 composition 时视为新一轮，需要等待新的光标位置。
    fn updated(&mut self, seq: Seq, cancel: Seq, composing: bool) {
        let since = self.composing_since.filter(|&since| since > cancel);
        self.composing_since = composing.then(|| since.unwrap_or(seq));
    }
}

impl Service {
    pub fn new(hub: Arc<Hub>, shared: Rc<Shared>) -> Self {
        Self {
            hub,
            shared,
            sessions: Sessions::default(),
            attached: HashMap::new(),
            started: Instant::now(),
        }
    }

    /// 执行一轮调度：先响应光标位置变化，再取出并处理至多一项待办工作。返回距离下次需要调度的最迟等待时间，以及本轮是否更新了候选窗。
    pub fn step(&mut self, rime: &Librime) -> (Option<Duration>, bool) {
        let mut shown = false;
        for connection in self.hub.take_moved() {
            shown |= self.moved(connection);
        }
        let Some((connection, work)) = self.hub.next() else {
            let now = self.started.elapsed();
            let next = self.sessions.expire(now);
            return (next.map(|next| next.saturating_sub(now)), shown);
        };
        shown |= self.work(rime, connection, work);
        (Some(Duration::ZERO), shown)
    }

    fn work(
        &mut self,
        rime: &Librime,
        connection: Connection,
        work: Work<SessionId, Action, Mode>,
    ) -> bool {
        // 重连恢复的会话在 Attach 阶段暂不展示候选窗，等待收到 Sync 或新输入确认仍持有焦点后再刷新
        let refresh = matches!(work, Work::Message(ToServer::Input(_) | ToServer::Sync(_)));
        if matches!(work, Work::Disconnected | Work::Detached) {
            self.attached.remove(&connection);
        }

        let (hub, shared) = (&self.hub, &self.shared);
        let replies = self
            .sessions
            .receive(connection, work, self.started.elapsed(), || {
                open(rime, shared, hub.executable(connection).as_deref())
            });
        for reply in replies {
            self.reply(connection, reply);
        }
        refresh && self.show(connection)
    }

    fn reply(&mut self, connection: Connection, reply: ToTip) {
        let attached = self.attached.entry(connection).or_default();
        let mut focus_gained = false;
        match &reply {
            ToTip::Synced(_) => {
                focus_gained = self.hub.take_focus_gained(connection);
            }
            ToTip::Update(update) => {
                let composing = update
                    .result
                    .as_ref()
                    .is_some_and(|outcome| outcome.output.composition.is_some());
                attached.updated(update.seq, update.cancel, composing);
                self.hub
                    .set_composing(connection, composing.then_some(update.seq));
            }
            ToTip::Attached { .. } | ToTip::Refused | ToTip::Probed(_) | ToTip::Busy => {}
        }

        let mut frame = ServerFrame::new(
            reply,
            Policy {
                allow_rime_in_secure_fields: self.shared.allow_rime_in_secure_fields,
            },
        );
        if focus_gained
            && let Some((_, ime)) = self.sessions.get_mut(&connection)
            && let Some(Body::Synced(synced)) = &mut frame.body
        {
            synced.mode_indicator_id = ime.request_indicator(ModeIndicatorReason::Focus);
        }
        self.hub.send(connection, frame);
    }

    fn moved(&mut self, connection: Connection) -> bool {
        let Some(layout) = self.hub.layout(connection) else {
            return false;
        };
        let Some(id) = layout.mode_indicator_id else {
            return self.show(connection);
        };
        let Some((session, ime)) = self.sessions.get_mut(&connection) else {
            return false;
        };
        let Some((indicator, anchor)) = ime.take_indicator(id).zip(layout.anchor) else {
            return false;
        };
        let mut snapshot = render_snapshot(
            connection.renderer_session(),
            session.candidates().0,
            &ime.view(),
            &screen_rect(anchor),
        );
        snapshot.mode_indicator = Some(indicator);
        self.hub.show(connection, snapshot)
    }

    /// 根据当前会话状态向 Renderer 发布候选窗快照；若尚未收到对应本轮 composition 的有效光标锚点，则先不显示。
    fn show(&mut self, connection: Connection) -> bool {
        let Some((session, ime)) = self.sessions.get_mut(&connection) else {
            return false;
        };
        let since = self
            .attached
            .get(&connection)
            .and_then(|attached| attached.composing_since)
            .unwrap_or_default();
        let layout = self
            .hub
            .layout(connection)
            .filter(|layout| Seq(layout.applied_seq) >= since);
        let anchor = layout
            .and_then(|layout: Layout| layout.anchor)
            .map(screen_rect)
            .unwrap_or_default();
        let mut snapshot = render_snapshot(
            connection.renderer_session(),
            session.candidates().0,
            &ime.view(),
            &anchor,
        );
        if snapshot.visible
            && let Some(layout) = layout
        {
            snapshot.visibility_id = layout.visibility_id;
        }
        self.hub.show(connection, snapshot)
    }
}

fn open(
    rime: &Librime,
    shared: &Rc<Shared>,
    executable: Option<&str>,
) -> Option<(SessionId, RimeIme)> {
    let id = SessionId::random()
        .inspect_err(|error| tracing::error!(%error, "session id creation failed"))
        .ok()?;
    let session = rime
        .new_session()
        .inspect_err(|error| tracing::error!(%error, "session creation failed"))
        .ok()?;
    let inline_preedit = shared
        .app_setting(executable, "inline_preedit")
        .unwrap_or(true);
    let mut ime = RimeIme::new(session, shared.clone(), inline_preedit);
    if let Some(ascii) = shared.app_setting(executable, "ascii_mode") {
        ime.set_mode(Mode::from_ascii(ascii));
    }
    Some((id, ime))
}

fn screen_rect(rect: Rect) -> RenderRect {
    RenderRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        valid: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_composition_after_a_cancel_needs_a_new_position() {
        let mut attached = Attached::default();
        attached.updated(Seq(1), Seq(0), true);
        attached.updated(Seq(2), Seq(0), true);
        assert_eq!(attached.composing_since, Some(Seq(1)));
        attached.updated(Seq(4), Seq(3), true);
        assert_eq!(attached.composing_since, Some(Seq(4)));
        attached.updated(Seq(5), Seq(3), false);
        assert_eq!(attached.composing_since, None);
    }
}
