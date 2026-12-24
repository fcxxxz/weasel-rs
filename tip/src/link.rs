//! 在专用后台线程中维护与 Server 的 Named Pipe 连接并收发消息，对应协议规约中的连接与通道层。
//!
//! 宿主线程不执行任何阻塞 I/O：后台线程收到 Server 消息后将其推入有界队列，由宿主线程按需读取；
//! 待发送的客户端帧则写入当前连接的发送通道。连接断开时，通道内尚未发出的消息会随连接一并丢弃，
//! 后续由 `ipc-core` 状态机决定需要重发哪些协议消息。

use std::{
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle, Thread},
    time::{Duration, Instant},
};

use prost::Message;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::windows::named_pipe::ClientOptions,
    sync::{mpsc, watch},
    time::timeout,
};
use weasel_common::{
    data_frame,
    input::{
        FromServer, layout,
        proto::{ClientFrame, Layout, ServerFrame},
    },
};
use weasel_ipc_core::message::WINDOW;

use crate::{
    bindings::{HWND, LPARAM, PostMessageW, WPARAM},
    boundary,
    module::{self, ModuleLease},
    queue::Queue,
    rpc_diagnostics::report,
    update_window::UPDATE_MESSAGE,
};

const MIN_RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// 当接收队列已满、宿主线程尚未取走消息时，后台线程重试投递的等待间隔。
const DELIVERY_RETRY_DELAY: Duration = Duration::from_millis(10);
/// 每个限流周期内最多向宿主线程投递 [`QUEUE_CAPACITY`] 条消息。
///
/// 由于 Windows 窗口消息的优先级高于键盘输入，若 Server 持续高频发送消息，
/// 不限流会导致宿主线程长期处理窗口消息而无法响应按键。
const DELIVERY_PERIOD: Duration = Duration::from_millis(50);
const STOP_TIMEOUT_MS: u32 = 100;
/// 停止后发送剩余帧的时限，须小于 [`STOP_TIMEOUT_MS`]。
const FLUSH_TIMEOUT: Duration = Duration::from_millis(50);

/// 收发队列容量：除在途输入窗口外，还需为 Attach、Sync、Detach 及诊断类消息预留空间。
const QUEUE_CAPACITY: usize = 2 * WINDOW;

pub(crate) enum Event {
    Connected,
    Received(FromServer),
    Disconnected,
    /// 当前未连接到 Server，且最近一次建连尝试失败。
    Unavailable,
}

/// 后台工作线程发往宿主线程的内部事件。
enum Delivery {
    Connected(Outgoing),
    Received(FromServer),
    Disconnected,
    Unavailable,
}

/// 单次连接的发送句柄；将其丢弃后，后台线程会在发送完队列中已有的帧后关闭连接。
struct Outgoing {
    frames: mpsc::Sender<ClientFrame>,
    /// 候选窗位置只需保留最新值，旧坐标可以直接覆盖。
    layout: watch::Sender<Option<Layout>>,
}

/// 宿主线程持有的连接管理句柄。
pub(crate) struct Link {
    inbox: Arc<Inbox>,
    /// 当前活跃连接的发送端；未连接或已主动废弃时为 `None`。
    outgoing: Option<Outgoing>,
    wanted: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    /// 持有 DLL 模块引用计数，必须在后台线程完全退出后才能释放，防止线程执行期间 DLL 被提前卸载。
    module: Option<ModuleLease>,
}

/// 后台线程与宿主线程之间共享的事件收件箱。
#[derive(Default)]
pub(crate) struct Inbox {
    deliveries: Queue<Delivery, QUEUE_CAPACITY>,
    /// 负责消费事件的宿主线程句柄，用于有新事件到达时唤醒同步等待。
    host: OnceLock<Thread>,
    window: AtomicUsize,
    /// 是否已向更新窗口投递通知且尚未被宿主线程消费，用于合并重复的窗口消息。
    notified: AtomicBool,
    /// 宿主线程已关闭连接，不再继续读取事件。
    closed: AtomicBool,
}

impl Default for Link {
    /// 创建一个尚未启动后台线程的初始 [`Link`]，此时不建立任何连接。
    fn default() -> Self {
        Self {
            inbox: Arc::default(),
            outgoing: None,
            wanted: watch::channel(false).0,
            thread: None,
            module: None,
        }
    }
}

impl Link {
    /// 启动后台连接线程。必须由后续负责调用 [`Self::try_next`] 的宿主线程调用，以便记录唤醒目标。
    pub fn start(&mut self, pipe_name: String) -> io::Result<()> {
        self.inbox.host.get_or_init(thread::current);
        let worker = Worker {
            pipe_name,
            wanted: self.wanted.subscribe(),
            inbox: self.inbox.clone(),
        };
        let module = ModuleLease::new();
        let thread = thread::Builder::new()
            .name("weasel-tip-link".to_owned())
            .spawn(move || boundary::cleanup(|| worker.run()))?;
        self.thread = Some(thread);
        self.module = Some(module);
        Ok(())
    }

    /// 绑定通知窗口句柄；后续收到来自后台线程的事件时，会向该窗口投递 [`UPDATE_MESSAGE`]。
    pub fn notify(&self, window: HWND) {
        self.inbox
            .window
            .store(window.0 as usize, Ordering::Release);
        self.inbox.post();
    }

    /// 主动向更新窗口投递一次 [`UPDATE_MESSAGE`]，促使其在下一轮消息循环中处理状态。
    pub fn wake(&self) {
        self.inbox.post();
    }

    /// 获取收件箱的共享引用，供宿主线程在无锁状态下等待事件到达。
    pub fn inbox(&self) -> Arc<Inbox> {
        self.inbox.clone()
    }

    /// 设置是否需要保持连接：仅在获得输入焦点时发起建连并立即触发重试，失去焦点不会主动断开现有连接。
    pub fn set_wanted(&self, wanted: bool) {
        self.wanted.send_replace(wanted);
    }

    /// 非阻塞地取出下一个已到达的有效事件；已废弃连接的残留事件会被自动过滤。
    pub fn try_next(&mut self) -> Option<Event> {
        self.inbox.notified.store(false, Ordering::Release);
        loop {
            let delivery = self.inbox.deliveries.pop()?;
            if let Some(event) = self.accept(delivery) {
                return Some(event);
            }
        }
    }

    /// 将客户端帧放入当前连接的发送队列。返回 `false` 表示当前无可用连接或发送队列已失效，同时会清除本地连接句柄。
    #[must_use]
    pub fn send(&mut self, frame: ClientFrame) -> bool {
        let sent = self
            .outgoing
            .as_ref()
            .is_some_and(|outgoing| outgoing.frames.try_send(frame).is_ok());
        if !sent {
            self.outgoing = None;
        }
        sent
    }

    /// 主动废弃当前连接；丢弃发送端后后台线程会关闭旧管道，并在需要时重新建连。
    pub fn replace(&mut self) {
        self.outgoing = None;
    }

    pub fn is_open(&self) -> bool {
        self.outgoing.is_some()
    }

    pub fn send_layout(&self, layout: Layout) {
        if let Some(outgoing) = &self.outgoing {
            outgoing.layout.send_replace(Some(layout));
        }
    }

    /// 将后台线程投递的内部事件转换为对外事件，并忽略已废弃连接上的残留消息。
    fn accept(&mut self, delivery: Delivery) -> Option<Event> {
        match delivery {
            Delivery::Connected(outgoing) => {
                self.outgoing = Some(outgoing);
                Some(Event::Connected)
            }
            Delivery::Received(received) => {
                self.outgoing.as_ref().map(|_| Event::Received(received))
            }
            Delivery::Disconnected => self.outgoing.take().map(|_| Event::Disconnected),
            Delivery::Unavailable => Some(Event::Unavailable),
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.inbox.window.store(0, Ordering::Release);
        // 丢弃发送端并标记收件箱关闭，使后台线程在发完剩余消息后感知退出并停止循环
        self.outgoing = None;
        self.inbox.closed.store(true, Ordering::Release);
        while self.inbox.deliveries.pop().is_some() {}
        self.wanted = watch::channel(false).0;
        let Some(thread) = self.thread.take() else {
            return;
        };
        if module::has_ended(&thread, STOP_TIMEOUT_MS) {
            let _ = thread.join();
        } else if let Some(lease) = self.module.take() {
            module::retire(thread, lease);
        }
    }
}

/// 表示宿主线程已停止接收事件，后台工作线程应当退出。
struct Stopped;

impl Inbox {
    /// 阻塞当前宿主线程直到有事件可取或到达 `deadline`；返回 `false` 表示超时。这是宿主线程上唯一的同步等待点。
    pub fn wait_until(&self, deadline: Instant) -> bool {
        while self.deliveries.is_empty() {
            let limit = deadline.saturating_duration_since(Instant::now());
            if limit.is_zero() {
                return false;
            }
            thread::park_timeout(limit);
        }
        true
    }

    /// 将事件写入有界接收队列；队列满时暂缓读取管道并重试，通过背压避免丢弃消息。
    async fn deliver(&self, mut delivery: Delivery) -> Result<(), Stopped> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(Stopped);
            }
            match self.deliveries.push(delivery) {
                Ok(()) => break,
                Err(refused) => delivery = refused,
            }
            self.post();
            tokio::time::sleep(DELIVERY_RETRY_DELAY).await;
        }
        if let Some(host) = self.host.get() {
            host.unpark();
        }
        self.post();
        Ok(())
    }

    fn post(&self) {
        let window = self.window.load(Ordering::Acquire);
        if window == 0 || self.notified.swap(true, Ordering::AcqRel) {
            return;
        }
        let posted = unsafe {
            PostMessageW(
                Some(HWND(window as *mut _)),
                UPDATE_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if !posted.as_bool() {
            self.notified.store(false, Ordering::Release);
        }
    }
}

struct Worker {
    pipe_name: String,
    wanted: watch::Receiver<bool>,
    inbox: Arc<Inbox>,
}

impl Worker {
    fn run(mut self) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build();
        match runtime {
            Ok(runtime) => {
                let mut wanted = self.wanted.clone();
                // 若 `Connected` 在清空收件箱后才入队，其 sender 会保活连接，因此超时后直接退出
                let expired = async {
                    while wanted.changed().await.is_ok() {}
                    tokio::time::sleep(FLUSH_TIMEOUT).await;
                    Stopped
                };
                let Stopped = runtime.block_on(async {
                    tokio::select! {
                        stopped = self.keep_connected() => stopped,
                        stopped = expired => stopped,
                    }
                });
            }
            Err(error) => report("runtime-start", Some(&self.pipe_name), error),
        }
    }

    async fn keep_connected(&mut self) -> Stopped {
        let mut delay = MIN_RETRY_DELAY;
        loop {
            if self.wanted.wait_for(|&wanted| wanted).await.is_err() {
                return Stopped;
            }
            match self.connect_once().await {
                Ok(Ended::AfterAttached) => delay = MIN_RETRY_DELAY,
                Ok(Ended::Rejected { retry_after }) => delay = delay.max(retry_after),
                Ok(Ended::BeforeAttached) => {}
                Err(stopped) => return stopped,
            }
            tokio::select! {
                () = tokio::time::sleep(delay.min(MAX_RETRY_DELAY)) => {
                    delay = (delay * 2).min(MAX_RETRY_DELAY);
                }
                changed = self.wanted.changed() => {
                    if changed.is_err() {
                        return Stopped;
                    }
                    delay = MIN_RETRY_DELAY;
                }
            }
        }
    }

    async fn connect_once(&mut self) -> Result<Ended, Stopped> {
        let pipe = match ClientOptions::new().open(&self.pipe_name) {
            Ok(pipe) => pipe,
            Err(error) => {
                report("pipe-connect", Some(&self.pipe_name), error);
                self.inbox.deliver(Delivery::Unavailable).await?;
                return Ok(Ended::BeforeAttached);
            }
        };
        let (mut reader, mut writer) = tokio::io::split(pipe);
        let (frames, mut queued) = mpsc::channel(QUEUE_CAPACITY);
        let (layout, mut layouts) = watch::channel(None);
        self.inbox
            .deliver(Delivery::Connected(Outgoing { frames, layout }))
            .await?;

        let mut ended = Ended::BeforeAttached;
        tokio::select! {
            received = receive(&self.inbox, &mut ended, &mut reader) => received?,
            () = send(&mut queued, &mut layouts, &mut writer) => {}
        }
        self.inbox.deliver(Delivery::Disconnected).await?;
        Ok(ended)
    }
}

/// 单次连接的结束原因，用于计算下一次重连的退避延迟。
enum Ended {
    BeforeAttached,
    AfterAttached,
    Rejected { retry_after: Duration },
}

async fn receive(
    inbox: &Inbox,
    ended: &mut Ended,
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<(), Stopped> {
    let mut period = Instant::now();
    let mut delivered = 0;
    // 仅在底层分帧读取失败时断开连接；protobuf 解码失败则视作未知消息交给上层忽略
    while let Ok(Some(bytes)) = data_frame::read(reader).await {
        let received =
            ServerFrame::decode(bytes.as_slice()).map_or(FromServer::Unknown, FromServer::from);
        match &received {
            FromServer::Attached { .. } => *ended = Ended::AfterAttached,
            // 握手被 Server 拒绝后该连接无法继续复用，直接按服务端建议的延迟退出并重连，无需等待对端关闭管道
            FromServer::Rejected(rejected) if matches!(ended, Ended::BeforeAttached) => {
                *ended = Ended::Rejected {
                    retry_after: Duration::from_millis(rejected.retry_after_ms.into()),
                };
                return Ok(());
            }
            _ => {}
        }
        if period.elapsed() >= DELIVERY_PERIOD {
            period = Instant::now();
            delivered = 0;
        } else if delivered == QUEUE_CAPACITY {
            tokio::time::sleep(DELIVERY_PERIOD.saturating_sub(period.elapsed())).await;
            period = Instant::now();
            delivered = 0;
        }
        delivered += 1;
        inbox.deliver(Delivery::Received(received)).await?;
    }
    Ok(())
}

async fn send(
    frames: &mut mpsc::Receiver<ClientFrame>,
    layouts: &mut watch::Receiver<Option<Layout>>,
    writer: &mut (impl AsyncWrite + Unpin),
) {
    loop {
        let frame = tokio::select! {
            biased;
            frame = frames.recv() => frame,
            Ok(()) = layouts.changed() => {
                let latest = *layouts.borrow_and_update();
                match latest {
                    Some(latest) => Some(layout(latest)),
                    None => continue,
                }
            }
        };
        let Some(frame) = frame else {
            return;
        };
        let written = timeout(WRITE_TIMEOUT, data_frame::write(writer, &frame)).await;
        if !matches!(written, Ok(Ok(()))) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        net::windows::named_pipe::NamedPipeServer,
        runtime::{Builder, Runtime},
    };
    use weasel_common::{
        input::{
            candidate_action, detach,
            proto::{CandidateAction, client_frame::Body, rejected::Reason},
            rejected,
        },
        pipe::{PipeAccess, PipeListener},
    };

    use super::*;

    const LIMIT: Duration = Duration::from_secs(5);

    fn next(link: &mut Link) -> Event {
        let deadline = Instant::now() + LIMIT;
        while link.inbox().wait_until(deadline) {
            match link.try_next() {
                // 测试用的 Server 在旧连接断开后需要短暂时间重新监听，期间建连失败属于正常现象
                None | Some(Event::Unavailable) => {}
                Some(event) => return event,
            }
        }
        panic!("应有事件");
    }

    struct Server {
        runtime: Runtime,
        listener: PipeListener,
    }

    impl Server {
        fn new(name: &str) -> Self {
            let name = format!(r"\\.\pipe\weasel-link-{name}-{}", std::process::id());
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            let listener = PipeListener::new(name, PipeAccess::Input);
            runtime.block_on(listener.bind()).unwrap();
            Self { runtime, listener }
        }

        fn link(&self) -> Link {
            let mut link = Link::default();
            link.start(self.listener.name().to_owned()).unwrap();
            link
        }

        fn accept(&self) -> NamedPipeServer {
            self.runtime
                .block_on(async { timeout(LIMIT, self.listener.accept()).await })
                .unwrap()
                .unwrap()
        }

        fn send(&self, pipe: &mut NamedPipeServer, frame: &ServerFrame) {
            self.runtime
                .block_on(data_frame::write(pipe, frame))
                .unwrap();
        }

        fn receive(&self, pipe: &mut NamedPipeServer) -> Option<ClientFrame> {
            let bytes = self
                .runtime
                .block_on(async { timeout(LIMIT, data_frame::read(pipe)).await })
                .expect("读取超时")
                .ok()??;
            Some(ClientFrame::decode(bytes.as_slice()).unwrap())
        }
    }

    #[test]
    fn connects_only_when_wanted_and_reconnects() {
        let server = Server::new("reconnect");
        let mut link = server.link();
        assert!(!link.inbox().wait_until(Instant::now() + MIN_RETRY_DELAY));

        link.set_wanted(true);
        for _ in 0..2 {
            let mut pipe = server.accept();
            assert!(matches!(next(&mut link), Event::Connected));
            server.send(&mut pipe, &candidate_action(CandidateAction::default()));
            assert!(matches!(
                next(&mut link),
                Event::Received(FromServer::Candidate(_))
            ));
            pipe.disconnect().unwrap();
            assert!(matches!(next(&mut link), Event::Disconnected));
            assert!(!link.send(detach()));
        }
    }

    #[test]
    fn a_rejected_connection_is_replaced_even_if_the_server_keeps_it_open() {
        let server = Server::new("rejected");
        let mut link = server.link();
        link.set_wanted(true);
        let mut kept = server.accept();
        assert!(matches!(next(&mut link), Event::Connected));
        server.send(&mut kept, &rejected(Reason::Overloaded));
        assert!(matches!(next(&mut link), Event::Disconnected));
        let _pipe = server.accept();
        assert!(matches!(next(&mut link), Event::Connected));
    }

    #[test]
    fn a_replaced_connection_is_closed_and_its_messages_are_ignored() {
        let server = Server::new("replace");
        let mut link = server.link();
        link.set_wanted(true);
        let mut stalled = server.accept();
        assert!(matches!(next(&mut link), Event::Connected));
        server.send(&mut stalled, &candidate_action(CandidateAction::default()));
        assert!(link.inbox().wait_until(Instant::now() + LIMIT));
        link.replace();
        assert!(server.receive(&mut stalled).is_none());
        let _pipe = server.accept();
        assert!(matches!(next(&mut link), Event::Connected));
    }

    #[test]
    fn queued_messages_are_sent_before_stopping() {
        let server = Server::new("stop");
        let mut link = server.link();
        link.set_wanted(true);
        let mut pipe = server.accept();
        assert!(matches!(next(&mut link), Event::Connected));
        assert!(link.send(detach()));
        drop(link);
        let received = server.receive(&mut pipe).and_then(|frame| frame.body);
        assert!(matches!(received, Some(Body::Detach(_))));
        assert!(server.receive(&mut pipe).is_none());
    }

    #[test]
    fn a_connection_delivered_too_late_does_not_keep_the_thread_alive() {
        let server = Server::new("late");
        let link = server.link();
        link.set_wanted(true);
        let mut pipe = server.accept();
        assert!(link.inbox().wait_until(Instant::now() + LIMIT));
        let late = link.inbox.deliveries.pop();
        assert!(matches!(late, Some(Delivery::Connected(_))));
        drop(link);
        assert!(server.receive(&mut pipe).is_none());
        drop(late);
    }

    #[test]
    fn a_host_that_stops_reading_neither_loses_messages_nor_grows_the_queue() {
        const SENT: usize = 3 * QUEUE_CAPACITY;
        let server = Server::new("slow");
        let mut link = server.link();
        link.set_wanted(true);
        let mut pipe = server.accept();
        for id in 0..SENT as u64 {
            let action = CandidateAction {
                candidates_seq: id,
                ..Default::default()
            };
            server.send(&mut pipe, &candidate_action(action));
        }
        thread::sleep(MIN_RETRY_DELAY);
        assert!(matches!(next(&mut link), Event::Connected));
        for id in 0..SENT as u64 {
            let Event::Received(FromServer::Candidate(action)) = next(&mut link) else {
                panic!("消息丢失");
            };
            assert_eq!(action.candidates_seq, id);
        }
    }
}
