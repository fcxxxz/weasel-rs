//! Server 端等待引擎线程处理的工作调度队列，对应 `SharedEngine.tla`。

use alloc::{collections::VecDeque, vec::Vec};

use crate::message::{ToServer, WINDOW};

/// 单条连接的常规队列容量：[`WINDOW`] 条未确认输入，加上 `Attach` 和一条 `Sync`。
const CAPACITY: usize = WINDOW + 2;
/// 队列中包含 `Probe` 时额外预留的槽位数。
const PROBE_CAPACITY: usize = 1;

/// 按连接轮转（round-robin）调度工作项，确保单条连接的等待延迟不受其他连接消息积压量的影响。
#[derive(Debug)]
pub struct Schedule<Connection, SessionId, Action, Mode> {
    /// 仅存放仍有待处理工作的连接队列，按轮转顺序从队首依次取出。
    lanes: VecDeque<Lane<Connection, Work<SessionId, Action, Mode>>>,
    /// 引擎已取走 `Attach`、但尚未取走断线通知的连接；只有它们离开时需要引擎清理会话。
    attached: Vec<Connection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work<SessionId, Action, Mode> {
    Message(ToServer<SessionId, Action, Mode>),
    /// 与普通消息在同一队列中顺序排队，确保已入队的 `Attach` 不会在断线之后才持有会话。
    Disconnected,
    /// TIP 主动停用，通知服务端立即销毁会话而无需保留租约。
    Detached,
}

#[derive(Debug)]
struct Lane<Connection, Item> {
    connection: Connection,
    items: VecDeque<Item>,
}

/// 单条连接发送的未处理消息数超出协议允许的队列上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow;

impl<Connection, SessionId, Action, Mode> Default
    for Schedule<Connection, SessionId, Action, Mode>
{
    fn default() -> Self {
        Self {
            lanes: VecDeque::new(),
            attached: Vec::new(),
        }
    }
}

impl<Connection: Eq, SessionId, Action, Mode> Schedule<Connection, SessionId, Action, Mode> {
    /// 将一条来自 `connection` 的消息加入调度队列。
    ///
    /// # Errors
    ///
    /// 当该连接的队列已满时返回 [`Overflow`]；正常行为的 TIP 不会触发此错误，调用方应断开该连接。
    pub fn push(
        &mut self,
        connection: Connection,
        message: ToServer<SessionId, Action, Mode>,
    ) -> Result<(), Overflow> {
        let lane = self
            .lanes
            .iter_mut()
            .find(|lane| lane.connection == connection);
        let Some(lane) = lane else {
            self.add_lane(connection, Work::Message(message));
            return Ok(());
        };
        let probe = lane
            .items
            .iter()
            .rposition(|item| matches!(item, Work::Message(ToServer::Probe(_))));
        if matches!(message, ToServer::Sync(_)) {
            // 连续的 Sync 只需保留最新一条，但不能合并到尚未处理的 Probe 之前
            let mut later = lane.items.split_off(probe.map_or(0, |probe| probe + 1));
            later.retain(|item| !matches!(item, Work::Message(ToServer::Sync(_))));
            lane.items.append(&mut later);
        }
        let has_probe = probe.is_some() || matches!(message, ToServer::Probe(_));
        let capacity = CAPACITY + if has_probe { PROBE_CAPACITY } else { 0 };
        if lane.items.len() >= capacity {
            return Err(Overflow);
        }
        lane.items.push_back(Work::Message(message));
        Ok(())
    }

    /// 判断该连接是否仍有待引擎处理的工作项。
    pub fn has_work(&self, connection: &Connection) -> bool {
        self.lanes.iter().any(|lane| lane.connection == *connection)
    }

    /// 标记连接已断开，之后不再向其投递消息；未处理的消息将由 TIP 重连后补发。
    pub fn disconnect(&mut self, connection: Connection) {
        self.leave(connection, Work::Disconnected);
    }

    /// 标记 TIP 已停用并清理该连接的待处理消息，之后不再使用该连接。
    pub fn detach(&mut self, connection: Connection) {
        self.leave(connection, Work::Detached);
    }

    fn leave(&mut self, connection: Connection, work: Work<SessionId, Action, Mode>) {
        self.lanes.retain(|lane| lane.connection != connection);
        // Attach 尚未被引擎取走时连接还未关联 session，直接丢弃以免引擎卡顿时堆积无效任务
        if self.attached.contains(&connection) {
            self.add_lane(connection, work);
        }
    }

    fn add_lane(&mut self, connection: Connection, work: Work<SessionId, Action, Mode>) {
        self.lanes.push_back(Lane {
            connection,
            items: VecDeque::from([work]),
        });
    }
}

impl<Connection: Clone + Eq, SessionId, Action, Mode>
    Schedule<Connection, SessionId, Action, Mode>
{
    pub fn pop(&mut self) -> Option<(Connection, Work<SessionId, Action, Mode>)> {
        let mut lane = self.lanes.pop_front()?;
        let item = lane.items.pop_front()?;
        let connection = lane.connection.clone();
        match item {
            Work::Message(ToServer::Attach(_)) => self.attached.push(connection.clone()),
            Work::Message(_) => {}
            Work::Disconnected | Work::Detached => {
                self.attached.retain(|attached| *attached != connection);
            }
        }
        if !lane.items.is_empty() {
            self.lanes.push_back(lane);
        }
        Some((connection, item))
    }
}
