//! 基于真实 Named Pipe 与 librime 的端到端属性测试：验证任意时机断线重连都不会改变输入结果。
//!
//! 该测试依赖 `scripts/download_librime.ps1` 下载的 librime 动态库，因此默认标记为 `#[ignore]`。

use std::{
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use proptest::{prelude::*, test_runner::TestCaseResult};
use prost::Message;
use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    time::timeout,
};
use weasel_common::{
    data_frame,
    input::{
        Action, Composition, FromServer, Mode, Output, Sender, SessionId, TipId,
        proto::{ClientFrame, Key, ServerFrame},
    },
};
use weasel_ipc_core::{client::Client, server::Engine as _};

use super::{Hub, Service, Shared, ime::RimeIme, listen};
use crate::{
    engine::InputModeIndicatorPolicy,
    librime::Librime,
    renderer_bridge::RendererPublisher,
    worker::{Processor, Worker},
};

const SHIFT: i32 = 0xffe1;
const SHIFT_MASK: i32 = 1;
const BACKSPACE: i32 = 0xff08;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CASES: u32 = 64;

#[derive(Clone, Copy, Debug)]
enum Step {
    Input(Action),
    /// 等待所有在途输入返回结果后再触发取消，确保两端引擎状态完全对齐。
    Cancel,
    Reconnect,
    WaitForResults,
    Probe,
}

fn step() -> impl Strategy<Value = Step> {
    let key = |keycode: i32| {
        Action::Key(Key {
            keycode,
            modifiers: 0,
            released: false,
            is_private: false,
        })
    };
    let shift = |released| {
        let modifiers = if released { SHIFT_MASK } else { 0 };
        Action::Key(Key {
            keycode: SHIFT,
            modifiers,
            released,
            is_private: false,
        })
    };
    let letters = prop::sample::select("nihaoma".chars().collect::<Vec<_>>());
    let input = prop_oneof![
        8 => letters.prop_map(move |letter| key(letter as i32)),
        2 => Just(key(' ' as i32)),
        1 => Just(key('2' as i32)),
        1 => Just(key(BACKSPACE)),
        1 => any::<bool>().prop_map(shift),
        1 => any::<bool>().prop_map(|ascii| Action::SetMode(Mode::from_ascii(ascii))),
        1 => Just(Action::Unknown),
    ];
    prop_oneof![
        12 => input.prop_map(Step::Input),
        1 => Just(Step::Cancel),
        2 => Just(Step::Reconnect),
        2 => Just(Step::WaitForResults),
        2 => Just(Step::Probe),
    ]
}

/// 用于在引擎线程上直接调用 librime 计算理想输出（无断线重连）的请求。
struct Ideal {
    steps: Vec<Step>,
    results: tokio::sync::oneshot::Sender<(Vec<Output>, Mode)>,
}

struct EngineThread {
    service: Service,
    shared: Rc<Shared>,
    rime: Librime,
}

impl EngineThread {
    fn open(&self) -> RimeIme {
        let session = self.rime.new_session().expect("可以新建会话");
        RimeIme::new(session, self.shared.clone(), true)
    }
}

impl Processor<Ideal> for EngineThread {
    fn process(&mut self, ideal: Ideal) {
        let mut ime = self.open();
        let mut outputs = Vec::new();
        let mut composing = false;
        for step in ideal.steps {
            match step {
                Step::Input(action) => {
                    let output = ime.process(action).output;
                    composing = output.composition.is_some();
                    outputs.push(output);
                }
                // 取消后会话语义等价于新建会话，仅保留中英文模式
                Step::Cancel => {
                    let mode = if std::mem::take(&mut composing) {
                        // composition 期间的临时西文状态随重置结束
                        ime.reset();
                        ime.mode()
                    } else {
                        ime.mode()
                    };
                    ime = self.open();
                    ime.set_mode(mode);
                }
                Step::Reconnect | Step::WaitForResults | Step::Probe => {}
            }
        }
        let _ = ideal.results.send((outputs, ime.mode()));
    }

    fn idle(&mut self) -> Option<Duration> {
        self.service.step(&self.rime).0
    }
}

struct Tip {
    pipe_name: String,
    pipe: NamedPipeClient,
    client: Client<SessionId, Action, Mode>,
    id: Option<TipId>,
    outputs: Vec<Output>,
    composition: Option<Composition>,
}

impl Tip {
    async fn connect(pipe_name: &str) -> NamedPipeClient {
        loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(pipe) => return pipe,
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
    }

    async fn new(pipe_name: &str) -> Self {
        let mut client = Client::default();
        client.connected();
        Self {
            pipe_name: pipe_name.into(),
            pipe: Self::connect(pipe_name).await,
            client,
            id: TipId::random().ok(),
            outputs: Vec::new(),
            composition: None,
        }
    }

    async fn reconnect(&mut self) {
        self.client.disconnected();
        self.pipe = Self::connect(&self.pipe_name).await;
        self.client.connected();
    }

    async fn send(&mut self) {
        let sender = Sender {
            tip: self.id,
            focused: true,
        };
        while let Some(message) = self.client.next_message() {
            data_frame::write(&mut self.pipe, &ClientFrame::new(message, sender))
                .await
                .expect("可以发送");
        }
    }

    async fn receive(&mut self) {
        let bytes = timeout(REPLY_TIMEOUT, data_frame::read(&mut self.pipe))
            .await
            .expect("Server 按时答复")
            .expect("可以接收")
            .expect("Server 没有断开");
        let frame = ServerFrame::decode(bytes.as_slice()).expect("消息合法");
        match FromServer::from(frame) {
            FromServer::Attached {
                session,
                position,
                probes,
                ..
            } => assert!(
                self.client.attached(session, position, probes).is_none(),
                "会话仍在"
            ),
            FromServer::Update { update, .. } => {
                if let Some(outcome) = self.client.updated(update) {
                    self.composition = outcome.output.composition.clone();
                    self.outputs.push(outcome.output);
                }
            }
            FromServer::Synced { position, .. } => self.client.synced(position),
            FromServer::Probed(snapshot) => {
                let is_same_view = snapshot.composition == self.composition;
                assert_eq!(
                    self.client.probed(snapshot, is_same_view),
                    Some(true),
                    "NoFalseReset"
                );
            }
            FromServer::Busy => self.client.busy(),
            other => panic!("意外的消息：{other:?}"),
        }
    }

    async fn wait_for_results(&mut self) {
        self.send().await;
        while self.client.has_pending() || self.client.is_behind() || !self.client.is_attached() {
            self.receive().await;
            self.send().await;
        }
    }

    async fn run(&mut self, steps: &[Step]) {
        for step in steps {
            match step {
                Step::Input(action) => {
                    if self.client.is_full() {
                        self.wait_for_results().await;
                    }
                    self.client.queue(*action);
                    self.send().await;
                }
                Step::Cancel => {
                    self.wait_for_results().await;
                    self.client.cancel();
                    self.composition = None;
                }
                Step::Reconnect => self.reconnect().await,
                Step::WaitForResults => self.wait_for_results().await,
                Step::Probe => {
                    self.wait_for_results().await;
                    self.client.probe();
                    self.send().await;
                    while self.client.is_probing() {
                        self.receive().await;
                    }
                }
            }
        }
        self.wait_for_results().await;
    }
}

/// librime 的状态由整个进程共享，使用它的测试必须依次执行。
static LIBRIME: Mutex<()> = Mutex::new(());

/// 在临时目录中仅部署单一方案，并以 `patch` 修改该方案。
fn deploy(patch: &str) -> (PathBuf, PathBuf) {
    let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let base = std::env::temp_dir().join(format!("weasel-input-test-{}", std::process::id()));
    let (shared, user) = (base.join("rime-data"), base.join("user"));
    fs::create_dir_all(&shared).expect("可以建立目录");
    fs::create_dir_all(&user).expect("可以建立目录");
    fs::copy(
        project.join("artifacts/librime/dist/lib/rime.dll"),
        base.join("rime.dll"),
    )
    .expect("已下载 librime");
    for entry in fs::read_dir(project.join("assets/rime-data")).expect("有 Rime 数据") {
        let entry = entry.expect("可以读取");
        if entry.path().is_file() {
            fs::copy(entry.path(), shared.join(entry.file_name())).expect("可以复制");
        }
    }
    for (name, patch) in [
        ("default", "schema_list: [{schema: luna_pinyin}]"),
        ("luna_pinyin", patch),
    ] {
        fs::write(
            user.join(format!("{name}.custom.yaml")),
            format!("patch:\n  {patch}\n"),
        )
        .expect("可以写入");
    }
    Librime::deploy(&base, &user).expect("部署成功");
    (base, user)
}

fn shared(renderer: RendererPublisher) -> Rc<Shared> {
    Rc::new(Shared {
        global_ascii: Default::default(),
        allow_rime_in_secure_fields: false,
        previews_commit: false,
        indicator_policy: InputModeIndicatorPolicy::Never,
        settings: None,
        renderer,
        next_indicator: Default::default(),
    })
}

fn start(base: PathBuf, user: PathBuf) -> (Worker<Ideal>, Arc<Hub>) {
    let (renderer, _) = RendererPublisher::channel();
    let hub = Arc::new(Hub::new(renderer.clone()));
    let service_hub = hub.clone();
    let worker = Worker::spawn(1, move || {
        let rime = Librime::load(&base, &user)?;
        let shared = shared(renderer);
        Ok(EngineThread {
            service: Service::new(service_hub, shared.clone()),
            shared,
            rime,
        })
    })
    .expect("引擎线程可以启动");
    hub.set_waker(worker.sender.notifier());
    (worker, hub)
}

async fn check(pipe_name: &str, worker: &Worker<Ideal>, steps: Vec<Step>) -> TestCaseResult {
    let mut tip = Tip::new(pipe_name).await;
    tip.run(&steps).await;

    let (results, ideal) = tokio::sync::oneshot::channel();
    let sent = worker.sender.try_send(Ideal { steps, results });
    prop_assert!(sent.is_ok());
    let (outputs, mode) = ideal.await.expect("引擎线程仍在");
    prop_assert_eq!(tip.client.mode(), Some(&mode));
    prop_assert!(tip.outputs == outputs, "与没有故障时的结果不同");
    Ok(())
}

#[test]
#[ignore = "需要下载 librime"]
fn reconnecting_does_not_change_results() {
    let _librime = LIBRIME.lock().unwrap_or_else(PoisonError::into_inner);
    // 关闭用户词典，使结果只取决于输入
    let (base, user) = deploy("translator/enable_user_dict: false");
    let runtime = tokio::runtime::Runtime::new().expect("可以启动");
    let (worker, hub) = start(base.clone(), user);
    let pipe_name = format!(r"\\.\pipe\weasel-input-test-{}", std::process::id());
    runtime.spawn(listen(pipe_name.clone(), hub, worker.ready.clone()));
    while !worker.ready.load(std::sync::atomic::Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut config = ProptestConfig::with_cases(DEFAULT_CASES);
    config.failure_persistence = None;
    if let Some(cases) = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
    {
        config.cases = cases;
    }
    let result = proptest::test_runner::TestRunner::new(config)
        .run(&prop::collection::vec(step(), 1..60), |steps| {
            runtime.block_on(check(&pipe_name, &worker, steps))
        });
    runtime.block_on(worker.shutdown()).expect("引擎正常结束");
    let _ = fs::remove_dir_all(base);
    if let Err(error) = result {
        panic!("{error}");
    }
}

/// 选择第二个候选上屏后，用户词典会将其排到首位；在隐私输入框中则不应改变顺序。
#[test]
#[ignore = "需要下载 librime"]
fn private_fields_do_not_teach_the_user_dictionary() {
    let _librime = LIBRIME.lock().unwrap_or_else(PoisonError::into_inner);
    let (base, user) = deploy("translator/enable_user_dict: true");
    let (renderer, _) = RendererPublisher::channel();
    let rime = Librime::load(&base, &user).expect("可以加载 librime");
    let mut ime = RimeIme::new(
        rime.new_session().expect("可以新建会话"),
        shared(renderer),
        true,
    );
    let mut press = |character: char, is_private| {
        ime.process(Action::Key(Key {
            keycode: character as i32,
            modifiers: 0,
            released: false,
            is_private,
        }))
        .output
    };
    // 返回上屏前的首选与上屏的第二候选；`is_private` 依次对应三次按键
    let mut pick_second = |is_private: [bool; 3]| {
        press('n', is_private[0]);
        let candidates = press('i', is_private[1]).candidates.candidates;
        assert_eq!(press('2', is_private[2]).commit, candidates[1]);
        (candidates[0].clone(), candidates[1].clone())
    };

    let original = pick_second([true; 3]);
    // 始于隐私输入框的 composition 在结束前始终不学习
    assert_eq!(pick_second([true, false, false]), original);
    assert_eq!(pick_second([false; 3]), original);
    assert_eq!(pick_second([true; 3]).0, original.1);

    drop(ime);
    drop(rime);
    let _ = fs::remove_dir_all(base);
}
