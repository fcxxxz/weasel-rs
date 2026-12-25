//! 端到端测试用的简化版 v2 协议 Server：内置极简转换引擎，按空格时将当前 preedit 转为大写并 commit。

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use prost::Message;
use weasel_common::input::{
    CANDIDATE_LEASE_MS,
    proto::{Visibility, server_frame::Body},
    uptime_ms,
};
use weasel_common::{
    data_frame,
    input::{
        Action, Composition, FromTip, Mode, Output, SessionId, candidate_action,
        proto::{
            CandidateAction, CandidatePage, ClientFrame, Policy, RendererPreedit, ServerFrame,
        },
    },
    pipe::{PipeAccess, PipeListener},
};
use weasel_ipc_core::{
    message::ToServer,
    server::{Engine, Reaction, Sessions, Work},
};

/// X11 键码 `XK_Return`。
const RETURN: i32 = 0xff0d;
/// X11 键码 `XK_Escape`。
const ESCAPE: i32 = 0xff1b;
const SHIFT_L: i32 = 0xffe1;
const POLL: Duration = Duration::from_millis(5);

pub struct Server {
    pub pipe_name: String,
    control: Arc<Control>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
struct Control {
    /// 累计执行完的按键输入数量。
    keys: AtomicUsize,
    /// 其中标记为来自隐私输入框的按键数量。
    private_keys: AtomicUsize,
    /// 模拟服务端挂起：收到客户端消息后暂停处理。
    hangs: AtomicBool,
    /// 回复下一条模式请求后暂停，使宿主能观察到后续请求尚未完成的状态。
    pause_after_mode: AtomicBool,
    /// 模拟服务端重启的计数信号：每次递增都会清空全部会话并断开当前管道。
    restarts: AtomicUsize,
    /// 模拟网络闪断的计数信号：每次递增都会断开当前管道，但保留服务端会话状态。
    drops: AtomicUsize,
    /// 剩余需要拒绝的 `Attach` 次数；拒绝后服务端不主动断开管道，用于验证 TIP 主动重连。
    refusals: AtomicUsize,
    /// 执行收到的消息但不回复，直到当前连接断开。
    mutes: AtomicBool,
    /// 模拟消息洪泛：在挂起期间持续向客户端发送无关消息帧。
    floods: AtomicBool,
    /// 最近一次收到有效候选窗锚点位置（`Layout`）的连接编号（从 1 开始）。
    located: AtomicUsize,
    /// 最近一次上报的锚点坐标。
    anchor: Mutex<Option<(i32, i32)>>,
    no_window: AtomicBool,
    /// 累计观察到客户端从失焦变为聚焦的次数。
    focus_gains: AtomicUsize,
    /// 模拟异常状态：置位后在下一次查询时让引擎返回空的 composition。
    forgets: Arc<AtomicBool>,
    /// 模拟由 Renderer 显示 preedit（`inline_preedit: false`）。
    draws_preedit: Arc<AtomicBool>,
}

impl Server {
    pub fn start() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let pipe_name = format!(r"\\.\pipe\weasel-tip-test-{}-{id}", std::process::id());
        let control = Arc::<Control>::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = PipeListener::new(pipe_name.clone(), PipeAccess::Input);
        runtime.block_on(listener.bind()).unwrap();
        // 每个生成用例结束时退出 accept 或挂起的请求，避免累积后台线程。
        let (stop, stopped) = tokio::sync::oneshot::channel();
        thread::spawn({
            let control = control.clone();
            move || {
                runtime.block_on(async {
                    tokio::select! {
                        _ = stopped => {}
                        _ = serve(listener, control) => {}
                    }
                })
            }
        });
        Self {
            pipe_name,
            control,
            _stop: stop,
        }
    }

    pub fn set_hangs(&self, hangs: bool) {
        self.control.hangs.store(hangs, Ordering::Release);
    }

    pub fn mute(&self) {
        self.control.mutes.store(true, Ordering::Release);
    }

    pub fn pause_after_mode(&self) {
        self.control.pause_after_mode.store(true, Ordering::Release);
    }

    pub fn set_floods(&self, floods: bool) {
        self.control.floods.store(floods, Ordering::Release);
    }

    pub fn refuse(&self, times: usize) {
        self.control.refusals.store(times, Ordering::Release);
    }

    pub fn drop_connection(&self) {
        self.control.drops.fetch_add(1, Ordering::AcqRel);
    }

    pub fn focus_gains(&self) -> usize {
        self.control.focus_gains.load(Ordering::Acquire)
    }

    pub fn keys(&self) -> usize {
        self.control.keys.load(Ordering::Acquire)
    }

    pub fn private_keys(&self) -> usize {
        self.control.private_keys.load(Ordering::Acquire)
    }

    pub fn set_no_window(&self, hidden: bool) {
        self.control.no_window.store(hidden, Ordering::Release);
    }

    pub fn has_anchor(&self) -> bool {
        self.anchor().is_some()
    }

    pub fn anchor(&self) -> Option<(i32, i32)> {
        *self.control.anchor.lock().unwrap()
    }

    pub fn located(&self) -> usize {
        self.control.located.load(Ordering::Acquire)
    }

    pub fn forget_composition(&self) {
        self.control.forgets.store(true, Ordering::Release);
    }

    pub fn set_draws_preedit(&self, draws: bool) {
        self.control.draws_preedit.store(draws, Ordering::Release);
    }

    pub fn restart(&self) {
        self.control.restarts.fetch_add(1, Ordering::AcqRel);
    }
}

async fn serve(listener: PipeListener, control: Arc<Control>) {
    let mut sessions = Sessions::default();
    let mut generation = 0;
    let mut dropped = 0;
    let mut was_focused = false;
    for connection in 1_usize.. {
        let pipe = listener.accept().await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(pipe);
        control.mutes.store(false, Ordering::Release);
        loop {
            let restarted = async {
                while control.restarts.load(Ordering::Acquire) == generation {
                    tokio::time::sleep(POLL).await;
                }
            };
            let is_dropped = async {
                while control.drops.load(Ordering::Acquire) == dropped {
                    tokio::time::sleep(POLL).await;
                }
            };
            let bytes = tokio::select! {
                bytes = data_frame::read(&mut reader) => bytes,
                () = is_dropped => {
                    dropped = control.drops.load(Ordering::Acquire);
                    sessions.receive(connection, Work::Disconnected, Duration::ZERO, || None);
                    break;
                }
                () = restarted => {
                    generation = control.restarts.load(Ordering::Acquire);
                    sessions = Sessions::default();
                    break;
                }
            };
            let Ok(Some(bytes)) = bytes else {
                sessions.receive(connection, Work::Disconnected, Duration::ZERO, || None);
                break;
            };
            while control.hangs.load(Ordering::Acquire)
                && control.restarts.load(Ordering::Acquire) == generation
                && control.drops.load(Ordering::Acquire) == dropped
            {
                if control.floods.load(Ordering::Acquire) {
                    let frame = candidate_action(CandidateAction::default());
                    let _ = data_frame::write(&mut writer, &frame).await;
                } else {
                    tokio::time::sleep(POLL).await;
                }
            }
            // 挂起期间断开时，已读到的消息尚未执行
            if control.restarts.load(Ordering::Acquire) != generation {
                generation = control.restarts.load(Ordering::Acquire);
                sessions = Sessions::default();
                break;
            }
            if control.drops.load(Ordering::Acquire) != dropped {
                dropped = control.drops.load(Ordering::Acquire);
                sessions.receive(connection, Work::Disconnected, Duration::ZERO, || None);
                break;
            }
            let frame = ClientFrame::decode(bytes.as_slice()).unwrap();
            let message = match FromTip::from(frame) {
                FromTip::Protocol {
                    message, focused, ..
                } => {
                    let focused = focused.unwrap_or(was_focused);
                    if focused && !was_focused {
                        control.focus_gains.fetch_add(1, Ordering::AcqRel);
                    }
                    was_focused = focused;
                    message
                }
                FromTip::Layout(layout) => {
                    *control.anchor.lock().unwrap() =
                        layout.anchor.map(|rect| (rect.left, rect.top));
                    if layout.anchor.is_some() {
                        control.located.store(connection, Ordering::Release);
                    }
                    if layout.visibility_id != 0 {
                        let visible =
                            layout.anchor.is_some() && !control.no_window.load(Ordering::Acquire);
                        let report = Visibility {
                            visibility_id: layout.visibility_id,
                            visible_until_ms: if visible {
                                uptime_ms() + u64::from(CANDIDATE_LEASE_MS)
                            } else {
                                0
                            },
                        };
                        let frame = ServerFrame {
                            body: Some(Body::Visibility(report)),
                        };
                        if data_frame::write(&mut writer, &frame).await.is_err() {
                            break;
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            if let ToServer::Input(input) = &message
                && matches!(input.action, Action::SetMode(_))
                && control.pause_after_mode.swap(false, Ordering::AcqRel)
            {
                control.hangs.store(true, Ordering::Release);
            }
            let key = match &message {
                ToServer::Input(input) => match input.action {
                    Action::Key(key) => Some(key),
                    _ => None,
                },
                _ => None,
            };
            let replies =
                sessions.receive(connection, Work::Message(message), Duration::ZERO, || {
                    let refusals = &control.refusals;
                    let is_refused = refusals
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                            left.checked_sub(1)
                        })
                        .is_ok();
                    (!is_refused).then(|| {
                        let engine = Uppercase {
                            forgets: control.forgets.clone(),
                            draws_preedit: control.draws_preedit.clone(),
                            ..Uppercase::default()
                        };
                        (SessionId::random().unwrap(), engine)
                    })
                });
            if let Some(key) = key {
                if key.is_private {
                    control.private_keys.fetch_add(1, Ordering::AcqRel);
                }
                control.keys.fetch_add(1, Ordering::AcqRel);
            }
            for reply in replies {
                if control.mutes.load(Ordering::Acquire) {
                    break;
                }
                let frame = ServerFrame::new(reply, Policy::default());
                if data_frame::write(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct Uppercase {
    composing: String,
    is_ascii: bool,
    forgets: Arc<AtomicBool>,
    draws_preedit: Arc<AtomicBool>,
}

impl Engine for Uppercase {
    type Action = Action;
    type Mode = Mode;
    type Output = Output;
    type Composition = Composition;

    fn is_release(action: &Action) -> bool {
        matches!(action, Action::Key(key) if key.released)
    }

    fn reset(&mut self) {
        self.composing.clear();
    }

    fn mode(&self) -> Mode {
        Mode::from_ascii(self.is_ascii)
    }

    fn set_mode(&mut self, mode: Mode) {
        self.is_ascii = mode.is_ascii();
    }

    fn composition(&self) -> Option<Composition> {
        if self.forgets.swap(false, Ordering::AcqRel) {
            return None;
        }
        (!self.composing.is_empty()).then(|| {
            let cursor = self.composing.len() as u32;
            let draws_preedit = self.draws_preedit.load(Ordering::Acquire);
            Composition {
                preedit: if draws_preedit {
                    String::new()
                } else {
                    self.composing.clone()
                },
                cursor_utf16: if draws_preedit { 0 } else { cursor },
                raw_input: self.composing.clone(),
                renderer_preedit: draws_preedit.then(|| RendererPreedit {
                    text: self.composing.clone(),
                    cursor_utf16: cursor,
                }),
            }
        })
    }

    fn process(&mut self, action: Action) -> Reaction<Output> {
        let mut commit = String::new();
        let handled = match action {
            Action::Key(key) if key.released && key.keycode == SHIFT_L => {
                self.is_ascii = !self.is_ascii;
                true
            }
            Action::Key(key) if !key.released && key.keycode == ESCAPE => {
                self.composing.clear();
                true
            }
            Action::Key(key) if !key.released => match u8::try_from(key.keycode) {
                Ok(letter @ b'a'..=b'z') if !self.is_ascii => {
                    self.composing.push(letter.into());
                    true
                }
                Ok(b' ') if !self.composing.is_empty() => {
                    commit = std::mem::take(&mut self.composing).to_uppercase();
                    true
                }
                // 功能键的 keysym 超出 Latin-1 范围；除 Enter 放行给宿主外，其余由引擎消费
                Err(_) => key.keycode != RETURN,
                _ => false,
            },
            Action::SetMode(mode) => {
                self.set_mode(mode);
                true
            }
            _ => true,
        };
        let composition = self.composition();
        let candidates = CandidatePage {
            candidates: composition
                .iter()
                .filter(|composition| !composition.raw_input.contains('x'))
                .map(|composition| composition.raw_input.to_uppercase())
                .collect(),
            selected: 0,
        };
        Reaction {
            output: Output {
                handled,
                commit,
                composition,
                candidates,
                open_emoji_panel: false,
                mode_indicator: None,
            },
            candidates_changed: handled,
        }
    }
}
