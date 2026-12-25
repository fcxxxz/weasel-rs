//! I/O 线程与引擎线程之间的共享状态，负责管理连接准入、待处理消息队列、连接状态及向 Renderer 同步候选窗可见性。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use tokio::sync::{Notify, mpsc, oneshot};
use weasel_common::{
    input::{
        Action, FromTip, Mode, SessionId, TipId, ToServer, candidate_action,
        proto::{self, Layout, ServerFrame, candidate_action::Action as Click, server_frame::Body},
    },
    message::{RenderSnapshot, RendererEvent, RendererEventAction},
};
use weasel_ipc_core::{
    message::{Progress, Seq, WINDOW},
    server::{Admission, Decision, Limits, Overflow, Schedule, Work},
};

use crate::renderer_bridge::RendererPublisher;

const LIMITS: Limits = Limits {
    open: 256,
    pending: 16,
};

/// 下行消息通道容量，需同时容纳窗口内所有补发结果以及 Attached、Synced 和候选窗操作消息。
const OUTGOING_CAPACITY: usize = 2 * WINDOW;

/// v2 连接的 Renderer 会话 ID 起始偏移，避免与共用同一 Renderer 的 v1 会话 ID 冲突。
const RENDERER_SESSION_BASE: u64 = 1 << 63;

/// 按连接建立顺序单调递增分配的连接标识，不复用旧编号。重连后会分配新标识，避免 Renderer 将恢复显示的候选窗误判为已隐藏的旧会话内容。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Connection(u64);

impl Connection {
    pub const FIRST: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }

    pub fn renderer_session(self) -> u64 {
        RENDERER_SESSION_BASE | self.0
    }

    fn from_renderer_session(id: u64) -> Option<Self> {
        (id & RENDERER_SESSION_BASE != 0).then_some(Self(id & !RENDERER_SESSION_BASE))
    }
}

pub(crate) struct Hub {
    state: Mutex<State>,
    renderer: RendererPublisher,
    wake_engine: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// 当连接槽位可能空出时，唤醒正在等待接受新连接的监听任务。
    room: Notify,
}

struct State {
    admission: Admission<Connection, TipId>,
    applicants: HashMap<Connection, Applicant>,
    waiting: Schedule<Connection, SessionId, Action, Mode>,
    links: HashMap<Connection, Link>,
    /// 引擎线程当前正在处理的连接。
    running: Option<Connection>,
}

/// 等待分配连接槽位的待接入连接。
struct Applicant {
    executable: Option<String>,
    admitted: oneshot::Sender<Admitted>,
}

/// 已接入连接在 I/O 线程侧持有的通道句柄。
pub(crate) struct Admitted {
    /// 接收发往 TIP 的下行消息；发送端关闭后，写完队列中剩余消息即断开连接。
    pub frames: mpsc::Receiver<ServerFrame>,
    /// 收到回收通知时立即关闭连接。
    pub evicted: oneshot::Receiver<()>,
}

/// 代表一条连接占用的连接槽位，只有在对应连接完全关闭后才应释放。
pub(crate) struct Slot {
    hub: Arc<Hub>,
    connection: Connection,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.hub.release(self.connection);
    }
}

struct Link {
    outgoing: mpsc::Sender<ServerFrame>,
    evict: oneshot::Sender<()>,
    /// 已入队但尚未由 I/O 线程写入管道的下行消息数。
    unsent: usize,
    executable: Option<String>,
    cancel: Seq,
    /// 连接当前的焦点状态；`None` 表示 TIP 尚未上报过焦点。
    focused: Option<bool>,
    /// 最近一次仍处于 composition 状态的响应对应的 seq。
    composing: Option<Seq>,
    /// 标记该连接自上次引擎读取以来曾获得焦点。多条 Sync 消息在队列中会合并，因此需要在 I/O 线程收到时立刻记录。
    focus_gained: bool,
    layout: Option<Layout>,
    layout_changed: bool,
}

impl Link {
    fn is_focused(&self) -> bool {
        self.focused == Some(true)
    }
}

impl State {
    fn decide(&mut self) -> Option<Decision<Connection>> {
        let (links, waiting, running) = (&self.links, &self.waiting, self.running);
        // 判定连接是否处于规约定义的 `Idle` 状态（可被安全回收）
        self.admission.next(|connection| {
            running != Some(connection)
                && !waiting.has_work(&connection)
                && links.get(&connection).is_some_and(|link| {
                    link.focused == Some(false)
                        && link.composing.is_none_or(|seq| seq <= link.cancel)
                        && link.unsent == 0
                })
        })
    }

    fn admit(&mut self, connection: Connection) -> bool {
        let Some(applicant) = self.applicants.remove(&connection) else {
            return false;
        };
        let (outgoing, frames) = mpsc::channel(OUTGOING_CAPACITY);
        let (evict, evicted) = oneshot::channel();
        let link = Link {
            outgoing,
            evict,
            unsent: 0,
            executable: applicant.executable,
            cancel: Seq::default(),
            focused: None,
            composing: None,
            focus_gained: false,
            layout: None,
            layout_changed: false,
        };
        self.links.insert(connection, link);
        applicant
            .admitted
            .send(Admitted { frames, evicted })
            .is_ok()
    }
}

impl Hub {
    pub fn new(renderer: RendererPublisher) -> Self {
        Self::with_limits(renderer, LIMITS)
    }

    pub fn with_limits(renderer: RendererPublisher, limits: Limits) -> Self {
        Self {
            state: Mutex::new(State {
                admission: Admission::new(limits),
                applicants: HashMap::new(),
                waiting: Schedule::default(),
                links: HashMap::new(),
                running: None,
            }),
            renderer,
            wake_engine: OnceLock::new(),
            room: Notify::new(),
        }
    }

    pub fn set_waker(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.wake_engine.set(wake);
    }

    // 以下方法由 I/O 线程调用

    /// 异步等待，直到当前连接数低于上限、可以继续接受新连接。
    pub async fn wait_for_room(&self) {
        while !self.lock().admission.has_room() {
            self.room.notified().await;
        }
    }

    /// 为新建立的连接登记槽位；如果已达到并发连接上限则返回 `None`，调用方应关闭该连接。
    pub fn accept(self: &Arc<Self>, connection: Connection) -> Option<Slot> {
        self.lock().admission.accept(connection).then(|| Slot {
            hub: self.clone(),
            connection,
        })
    }

    /// 在收到合法的 Attach 消息后申请接入连接槽位，返回一个用于等待准入结果的通道（超时由调用方控制）。
    pub fn request(
        &self,
        connection: Connection,
        tip: Option<TipId>,
        executable: Option<String>,
    ) -> oneshot::Receiver<Admitted> {
        let (admitted, answer) = oneshot::channel();
        let applicant = Applicant {
            executable,
            admitted,
        };
        let mut state = self.lock();
        state.applicants.insert(connection, applicant);
        state.admission.request(connection, tip);
        self.settle(state);
        answer
    }

    fn release(&self, connection: Connection) {
        self.leave(connection, Schedule::disconnect);
        let mut state = self.lock();
        state.applicants.remove(&connection);
        state.admission.released(connection);
        self.settle(state);
    }

    /// 状态变更后统一推进准入与连接回收决策，并唤醒监听任务与引擎线程。
    fn settle(&self, mut state: MutexGuard<'_, State>) {
        while let Some(decision) = state.decide() {
            match decision {
                Decision::Admit(connection) => {
                    if !state.admit(connection) {
                        self.remove(&mut state, connection, Schedule::disconnect);
                    }
                }
                Decision::Close(connection) => {
                    tracing::info!(?connection, "input connection reclaimed");
                    state.applicants.remove(&connection);
                    if let Some(link) = self.remove(&mut state, connection, Schedule::disconnect) {
                        let _ = link.evict.send(());
                    }
                }
            }
        }
        drop(state);
        self.room.notify_one();
        self.wake();
    }

    /// 判断该连接是否仍有消息在队列中等待处理或正在由引擎线程执行。
    pub fn is_working(&self, connection: Connection) -> bool {
        let state = self.lock();
        state.running == Some(connection) || state.waiting.has_work(&connection)
    }

    /// 通知 Hub 该连接的一条下行消息已写入完成，更新未发送计数并检查是否可回收空闲连接。
    pub fn sent(&self, connection: Connection) {
        let mut state = self.lock();
        if let Some(link) = state.links.get_mut(&connection) {
            link.unsent = link.unsent.saturating_sub(1);
        }
        self.settle(state);
    }

    pub fn receive(&self, connection: Connection, received: FromTip) -> Result<(), Overflow> {
        let mut state = self.lock();
        let State {
            admission,
            waiting,
            links,
            ..
        } = &mut *state;
        let Some(link) = links.get_mut(&connection) else {
            return Ok(());
        };
        admission.touch(connection);
        match received {
            FromTip::Protocol {
                message, focused, ..
            } => {
                link.cancel = link.cancel.max(progress(&message).cancel);
                let was_focused = link.is_focused();
                link.focused = focused.or(link.focused);
                link.focus_gained |= link.is_focused() && !was_focused;
                let hidden = if link.is_focused() {
                    link.cancel
                } else {
                    Seq(u64::MAX)
                };
                self.renderer.hide(connection.renderer_session(), hidden.0);
                waiting.push(connection, message)?;
            }
            FromTip::Layout(layout) => {
                link.layout = Some(layout);
                link.layout_changed = true;
            }
            FromTip::Diagnostic(diagnostic) => {
                // 诊断消息正文可能包含用户输入，按约定只记录日志级别
                tracing::debug!(level = diagnostic.level, "client diagnostic received");
            }
            FromTip::Detach | FromTip::UnsupportedVersion | FromTip::Unknown => {}
        }
        self.settle(state);
        Ok(())
    }

    pub fn disconnect(&self, connection: Connection) {
        self.leave(connection, Schedule::disconnect);
    }

    pub fn detach(&self, connection: Connection) {
        self.leave(connection, Schedule::detach);
    }

    fn leave(
        &self,
        connection: Connection,
        leave: impl FnOnce(&mut Schedule<Connection, SessionId, Action, Mode>, Connection),
    ) {
        let mut state = self.lock();
        self.remove(&mut state, connection, leave);
        self.settle(state);
    }

    /// 立即通知 Renderer 隐藏该连接的候选窗并移出活动连接表；连接槽位需等到管道关闭、对应的 `Slot` 释放时才归还。
    fn remove(
        &self,
        state: &mut State,
        connection: Connection,
        leave: impl FnOnce(&mut Schedule<Connection, SessionId, Action, Mode>, Connection),
    ) -> Option<Link> {
        state.admission.close(connection);
        let link = state.links.remove(&connection)?;
        self.renderer.hide(connection.renderer_session(), u64::MAX);
        leave(&mut state.waiting, connection);
        Some(link)
    }

    /// 显隐回报不占用按键序号。队列满时丢弃，等待续租重发。
    pub fn visibility(&self, session: u64, id: u64, until: u64) {
        let Some(connection) = Connection::from_renderer_session(session) else {
            return;
        };
        if let Some(link) = self.lock().links.get_mut(&connection)
            && id != 0
            && link.layout.is_some_and(|layout| layout.visibility_id == id)
            && let Ok(slot) = link.outgoing.try_reserve()
        {
            link.unsent += 1;
            slot.send(ServerFrame {
                body: Some(Body::Visibility(proto::Visibility {
                    visibility_id: id,
                    visible_until_ms: until,
                })),
            });
        }
    }

    /// 将来自 Renderer 候选窗的交互事件转发给对应的 TIP；若该事件不属于 v2 会话则返回 `false`。
    pub fn click(&self, event: &RendererEvent) -> bool {
        let Some(connection) = Connection::from_renderer_session(event.session_id) else {
            return false;
        };
        let action = match event.action() {
            RendererEventAction::ItemInvoked => Click::Select(event.item_index),
            RendererEventAction::NavigatePrevious => Click::PagePrevious(true),
            RendererEventAction::NavigateNext => Click::PageNext(true),
            RendererEventAction::Dismiss => Click::Dismiss(true),
            RendererEventAction::OpenEmojiPanel => Click::OpenEmojiPanel(true),
            RendererEventAction::Unspecified | RendererEventAction::Visibility => return true,
        };
        self.send(
            connection,
            candidate_action(proto::CandidateAction {
                candidates_seq: event.revision,
                action: Some(action),
            }),
        );
        true
    }

    // 以下方法由引擎线程调用

    pub fn next(&self) -> Option<(Connection, Work<SessionId, Action, Mode>)> {
        let mut state = self.lock();
        let work = state.waiting.pop();
        let finished = state.running;
        state.running = work.as_ref().map(|&(connection, _)| connection);
        if finished.is_some() {
            self.settle(state);
        }
        work
    }

    /// 记录该连接最近一次输出是否仍处于 composition 状态（以及对应的 seq）。
    pub fn set_composing(&self, connection: Connection, composing: Option<Seq>) {
        if let Some(link) = self.lock().links.get_mut(&connection) {
            link.composing = composing;
        }
    }

    /// 向指定连接发送下行消息。若发送队列已满（对端长时间未读取），直接断开连接而不阻塞；若发送的是拒绝消息，则在队列中剩余消息写完后关闭连接。
    pub fn send(&self, connection: Connection, frame: ServerFrame) {
        let is_last = matches!(frame.body, Some(Body::Rejected(_)));
        let sent = self.lock().links.get_mut(&connection).is_none_or(|link| {
            link.unsent += 1;
            link.outgoing.try_send(frame).is_ok()
        });
        if !sent {
            tracing::warn!(
                ?connection,
                "client does not read; closing input connection"
            );
        }
        if !sent || is_last {
            self.disconnect(connection);
        }
    }

    pub fn executable(&self, connection: Connection) -> Option<String> {
        self.lock().links.get(&connection)?.executable.clone()
    }

    /// 消费焦点获取标记：仅当自上次检查以来曾获得焦点且当前仍持有焦点时返回 `true`。
    pub fn take_focus_gained(&self, connection: Connection) -> bool {
        self.lock()
            .links
            .get_mut(&connection)
            .is_some_and(|link| std::mem::take(&mut link.focus_gained) && link.is_focused())
    }

    pub fn layout(&self, connection: Connection) -> Option<Layout> {
        self.lock().links.get(&connection)?.layout
    }

    /// 取出并重置所有 Layout 发生变化的连接列表。
    pub fn take_moved(&self) -> Vec<Connection> {
        self.lock()
            .links
            .iter_mut()
            .filter_map(|(&connection, link)| {
                std::mem::take(&mut link.layout_changed).then_some(connection)
            })
            .collect()
    }

    /// 将渲染快照发布给 Renderer；若连接已断开、已失焦，或快照对应的内容已被更高 seq 的取消操作覆盖，则忽略并返回 `false`。
    pub fn show(&self, connection: Connection, snapshot: RenderSnapshot) -> bool {
        let state = self.lock();
        let licensed = state.links.get(&connection).is_some_and(|link| {
            link.is_focused() && (!snapshot.visible || snapshot.revision > link.cancel.0)
        });
        if licensed {
            self.renderer.publish(snapshot);
        }
        licensed
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn wake(&self) {
        if let Some(wake) = self.wake_engine.get() {
            wake();
        }
    }
}

fn progress(message: &ToServer) -> Progress {
    match message {
        ToServer::Attach(attach) => attach.progress,
        ToServer::Input(input) => input.progress,
        ToServer::Sync(progress) => *progress,
        ToServer::Probe(_) => Progress::default(),
    }
}

#[cfg(test)]
#[path = "tests/hub.rs"]
mod tests;
