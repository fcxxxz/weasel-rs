//! 使用真实的 Windows TSF 与 Named Pipe 进行端到端测试，验证 TIP 向宿主写入文本及同步生命周期的行为；
//! 按键状态机规则另由 `ipc-core` 的测试覆盖。

mod host;
mod properties;
mod refinement;
mod server;
mod ui_host;

use std::{
    cell::Cell,
    rc::Rc,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use weasel_ipc_core::keyboard::{GIVE_UP, INSPECT_INTERVAL, WAIT};

use weasel_common::{comrt::ComApartment, input::Mode};
use windows_core::{ComObject, GUID, IUnknown, Interface};

use self::{
    host::{Editing, FailingRead, TextStore},
    server::Server,
    ui_host::UiHost,
};
use crate::{
    bindings::*,
    keyboard::system::{self, Sent},
    service::{TextService, context::MAX_CONTEXTS},
    session::test_pipe,
};

const CLSID_TF_THREAD_MGR: GUID = GUID::from_u128(0x529a9e6b_6587_4f23_ab9e_9c7d683e3c50);

/// 仅在当前测试进程内标识该 TIP 实例的临时 CLSID，不对应系统中已注册的输入法。
const CLSID_TIP: GUID = GUID::from_u128(0x3d1f6c52_8b0e_4a7e_9c43_5e2a7b90d164);

const SPACE: u16 = VK_SPACE as u16;
const ENTER: u16 = VK_RETURN as u16;
const F4: u16 = VK_F4 as u16;

/// 端到端测试等待条件成立的上限超时时间，远大于正常处理耗时。
const PATIENCE: Duration = INSPECT_INTERVAL.saturating_mul(3);

/// 跟踪成对生命周期（单文档 composition 或 UIElement 候选列表）的 Begin/Update/End 顺序。
///
/// COM 回调内仅记录违规，留待返回测试线程后统一断言。
#[derive(Default)]
struct Lifecycle<Id> {
    active: Cell<Option<Id>>,
    violation: Cell<Option<&'static str>>,
}

impl<Id: Copy + Eq> Lifecycle<Id> {
    fn begin(&self, id: Id) {
        if self.active.replace(Some(id)).is_some() {
            self.violation.set(Some("重复 Begin"));
        }
    }

    fn update(&self, id: Id) {
        if self.active.get() != Some(id) {
            self.violation.set(Some("Update 没有对应的 Begin"));
        }
    }

    fn end(&self, id: Id) {
        if self.active.take() != Some(id) {
            self.violation.set(Some("End 没有对应的 Begin"));
        }
    }
}

struct Document {
    store: ComObject<TextStore>,
    manager: ITfDocumentMgr,
    context: ITfContext,
}

struct Desk {
    client: TfClientId,
    service: ComObject<TextService>,
    server: Server,
    documents: Vec<Document>,
    focused: usize,
    keys: ITfKeyEventSink,
    processor: ITfTextInputProcessor,
    thread_mgr: ITfThreadMgr,
    _apartment: ComApartment,
}

impl Desk {
    fn new() -> Self {
        Self::with_server(Server::start())
    }

    fn with_server(server: Server) -> Self {
        let desk = Self::activate(server);
        desk.wait_for("会话", || desk.mode().is_some());
        desk
    }

    /// 激活 TIP，但不等待其连接到 Server。
    fn activate(server: Server) -> Self {
        super::trace::take_violation();
        let apartment = ComApartment::initialize_sta().unwrap();
        test_pipe::set(server.pipe_name.clone());

        let thread_mgr: ITfThreadMgr =
            unsafe { CoCreateInstance(&CLSID_TF_THREAD_MGR, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let client = unsafe { thread_mgr.Activate() }.unwrap();
        let documents = (0..2).map(|_| document(&thread_mgr, client)).collect();
        let service = ComObject::new(TextService::new());
        let desk = Self {
            client,
            service: service.clone(),
            server,
            documents,
            focused: 0,
            keys: service.to_interface(),
            processor: service.to_interface(),
            thread_mgr,
            _apartment: apartment,
        };
        desk.focus_document();
        let clients: ITfClientId = desk.thread_mgr.cast().unwrap();
        let tip = unsafe { clients.GetClientId(&CLSID_TIP) }.unwrap();
        unsafe { desk.processor.Activate(&desk.thread_mgr, tip) }.unwrap();
        desk
    }

    fn focus(&mut self, document: usize) {
        self.focused = document;
        self.focus_document();
        self.pump();
    }

    /// 切换焦点并直接调用 `OnSetFocus`（不泵窗口消息）；测试进程无前台窗口时 TSF 不会自动发焦点通知。
    fn focus_at_once(&mut self, document: usize) {
        let previous = std::mem::replace(&mut self.focused, document);
        self.focus_document();
        let events: ITfThreadMgrEventSink = self.service.to_interface();
        let manager = |index: usize| &self.documents[index].manager;
        unsafe { events.OnSetFocus(manager(document), manager(previous)) }.unwrap();
    }

    /// 模拟宿主把焦点设为空，不泵窗口消息。
    fn lose_focus(&self) {
        unsafe { self.thread_mgr.SetFocus(None) }.unwrap();
        let events: ITfThreadMgrEventSink = self.service.to_interface();
        unsafe { events.OnSetFocus(None, &self.documents[self.focused].manager) }.unwrap();
    }

    fn focus_document(&self) {
        let manager = &self.documents[self.focused].manager;
        unsafe { self.thread_mgr.SetFocus(manager) }.unwrap();
    }

    fn store(&self) -> &TextStore {
        &self.documents[self.focused].store
    }

    fn text(&self, document: usize) -> String {
        self.documents[document].store.text()
    }

    fn compartment(&self, guid: &GUID) -> ITfCompartment {
        let compartments: ITfCompartmentMgr = self.thread_mgr.cast().unwrap();
        unsafe { compartments.GetCompartment(guid) }.unwrap()
    }

    fn compartment_value(&self, guid: &GUID) -> i32 {
        let value = unsafe { self.compartment(guid).GetValue() }.unwrap();
        unsafe { value.Anonymous.Anonymous.Anonymous.lVal }
    }

    /// 模拟宿主修改 compartment 值。
    fn set_compartment(&self, guid: &GUID, number: i32) {
        let mut value = VARIANT::default();
        unsafe {
            let inner = &mut *value.Anonymous.Anonymous;
            inner.vt = VARTYPE(VT_I4 as u16);
            inner.Anonymous.lVal = number;
            self.compartment(guid).SetValue(self.client, &value)
        }
        .unwrap();
    }

    fn mode(&self) -> Option<Mode> {
        self.service.session.try_lock().unwrap().mode()
    }

    fn has_text_to_write(&self) -> bool {
        self.service.session.try_lock().unwrap().needs_edit()
    }

    fn pending_edit(&self) -> (usize, String) {
        let session = self.service.session.try_lock().unwrap();
        let keyboard = session.keyboard();
        (
            keyboard.output_len(),
            keyboard
                .preedit()
                .map(|p| p.text.clone())
                .unwrap_or_default(),
        )
    }

    fn queued(&self) -> bool {
        self.store().write_pending()
            && self
                .service
                .session
                .try_lock()
                .is_ok_and(|s| !s.keyboard().has_pending())
    }

    fn is_composing(&self) -> bool {
        self.is_composing_in(self.focused)
    }

    fn is_composing_in(&self, document: usize) -> bool {
        let context: ITfContextComposition = self.documents[document].context.cast().unwrap();
        let compositions = unsafe { context.EnumCompositions() }.unwrap();
        let mut composition = None;
        let mut fetched = 0;
        let _ = unsafe { compositions.Next(1, &mut composition, &mut fetched) };
        fetched == 1
    }

    // ------------------------------------------------------------ 用户

    fn type_keys(&self, keys: &str) {
        for key in keys.chars() {
            self.press(match key {
                ' ' => SPACE,
                '\n' => ENTER,
                letter => letter.to_ascii_uppercase() as u16,
            });
        }
    }

    /// 模拟一次完整的按键按下与抬起，并驱动消息循环处理由此产生的窗口消息和补发按键。
    fn press(&self, virtual_key: u16) {
        for released in [false, true] {
            self.key_event(virtual_key, released, 0);
        }
        self.pump();
    }

    fn callback(&self, virtual_key: u16, released: bool, test: bool, lparam: LPARAM) -> bool {
        let context = &self.documents[self.focused].context;
        let wparam = WPARAM(virtual_key.into());
        let eaten = unsafe {
            match (test, released) {
                (true, false) => self.keys.OnTestKeyDown(context, wparam, lparam),
                (true, true) => self.keys.OnTestKeyUp(context, wparam, lparam),
                (false, false) => self.keys.OnKeyDown(context, wparam, lparam),
                (false, true) => self.keys.OnKeyUp(context, wparam, lparam),
            }
        };
        eaten.unwrap().as_bool()
    }

    /// 仅在预检拦截时继续调用正式回调，否则执行宿主默认处理。
    fn key_event(&self, virtual_key: u16, released: bool, extra_info: usize) -> bool {
        unsafe { SetMessageExtraInfo(LPARAM(extra_info as isize)) };
        let eaten = self.callback(virtual_key, released, true, LPARAM(0));
        if eaten {
            assert!(self.callback(virtual_key, released, false, LPARAM(0)));
        } else if !released && virtual_key != VK_SHIFT as u16 {
            let text = match virtual_key {
                ENTER => "\n".to_owned(),
                key => char::from(key as u8).to_ascii_lowercase().to_string(),
            };
            self.store().type_natively(&text);
        }
        unsafe { SetMessageExtraInfo(LPARAM(0)) };
        eaten
    }

    /// 只调用 `OnTestKeyDown` 或 `OnKeyDown`，返回 TIP 是否拦截。
    fn key_down_callback(&self, virtual_key: u16, is_test: bool) -> bool {
        self.callback(virtual_key, false, is_test, LPARAM(0))
    }

    // ------------------------------------------------------------ 系统

    fn dispatch_messages(&self) {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE as u32) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }
    }

    fn pump(&self) {
        loop {
            self.dispatch_messages();
            let sent = system::take_sent();
            if sent.is_empty() {
                return;
            }
            for Sent {
                virtual_key,
                released,
                extra_info,
            } in sent
            {
                self.key_event(virtual_key, released, extra_info);
            }
        }
    }

    #[track_caller]
    fn wait_for(&self, expected: &str, is_reached: impl Fn() -> bool) {
        let start = Instant::now();
        while !is_reached() {
            assert!(start.elapsed() < PATIENCE, "没有等到：{expected}");
            std::thread::sleep(Duration::from_millis(1));
            self.pump();
        }
    }

    #[track_caller]
    fn wait_for_text(&self, document: usize, expected: &str) {
        let start = Instant::now();
        while self.text(document) != expected {
            assert!(
                start.elapsed() < PATIENCE,
                "应为 {expected:?}，实为 {:?}",
                self.text(document)
            );
            std::thread::sleep(Duration::from_millis(1));
            self.pump();
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        system::hold(None);
        system::take_sent();
        let _ = unsafe { self.processor.Deactivate() };
        let _ = unsafe { self.thread_mgr.Deactivate() };
    }
}

fn document(thread_mgr: &ITfThreadMgr, client: TfClientId) -> Document {
    let manager = unsafe { thread_mgr.CreateDocumentMgr() }.unwrap();
    push_context(manager, client)
}

fn push_context(manager: ITfDocumentMgr, client: TfClientId) -> Document {
    let store = TextStore::new();
    let mut context = None;
    let mut cookie = TfEditCookie::default();
    let unknown: IUnknown = store.to_interface();
    unsafe { manager.CreateContext(client, 0, &unknown, &mut context, &mut cookie) }.unwrap();
    let context = context.unwrap();
    unsafe { manager.Push(&context) }.unwrap();
    Document {
        store,
        manager,
        context,
    }
}

#[test]
fn composes_and_commits() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    assert!(desk.is_composing());
    desk.type_keys(" ");
    desk.wait_for_text(0, "NI");
    assert!(!desk.is_composing());
    desk.type_keys("hao \n");
    desk.wait_for_text(0, "NIHAO\n");
}

#[test]
fn a_key_after_text_waits_until_the_host_accepts_the_text() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni \n");
    assert_eq!(desk.text(0), "");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(0, "NI\n");
}

#[test]
fn a_key_handled_by_the_engine_does_not_reach_the_host() {
    let desk = Desk::new();
    // 按照 SyncTimeout，已有 preedit 时同步等待超时也必须保留 F4，等待引擎判定。
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.press(F4);
    desk.wait_for("处理完 F4", || {
        desk.service
            .session
            .try_lock()
            .is_ok_and(|s| s.is_settled())
    });
    assert_eq!(desk.text(0), "ni");
    assert!(desk.is_composing());
}

#[test]
fn text_is_always_written_inside_a_composition() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(0, "NI");
    assert_eq!(desk.store().text_before_composition().as_deref(), Some(""));
}

#[test]
fn moving_the_caret_leaves_the_code_where_it_was() {
    let desk = Desk::new();
    desk.type_keys("ni ");
    desk.wait_for_text(0, "NI");
    desk.type_keys("hao");
    desk.wait_for_text(0, "NIhao");
    desk.store().move_caret(0);
    desk.wait_for("结束组字", || !desk.is_composing());
    assert_eq!(desk.text(0), "NIhao");
    desk.type_keys("a ");
    desk.wait_for_text(0, "ANIhao");
}

/// 对应协议规约中的 `MoveCaret`：尚未开始 composition 时移动光标，排队中未写入的内容不能被写到新光标处。
#[test]
fn moving_the_caret_drops_text_not_yet_written() {
    let desk = Desk::new();
    desk.type_keys("ab ");
    desk.wait_for_text(0, "AB");
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.store().move_caret(0);
    desk.store().set_editing(Editing::Allowed);
    desk.pump();
    desk.type_keys("a ");
    desk.wait_for_text(0, "AAB");
}

/// 宿主可能延迟执行先前放行的 Enter，这类由宿主自身插入文本引起的光标推进不应被误判为用户主动移动光标。
#[test]
fn text_typed_by_the_host_does_not_drop_later_keys() {
    let desk = Desk::new();
    desk.type_keys("ab ");
    desk.wait_for_text(0, "AB");
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.store().type_natively("\n");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(0, "AB\nNI");
}

/// 与上一用例相同，验证输入框获得焦点后的首次原生输入也不会误丢弃后续按键结果。
#[test]
fn the_first_text_typed_by_the_host_does_not_drop_later_keys() {
    let mut desk = Desk::new();
    desk.focus(1);
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.store().type_natively("\n");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(1, "\nNI");
}

/// 验证宿主初始拒绝读取光标位置时，TIP 会在后续按键前重新读取，避免把宿主的原生输入误判为光标移动。
#[test]
fn a_refused_caret_is_read_before_the_next_key() {
    let mut desk = Desk::new();
    desk.documents[1].store.set_editing(Editing::Refused);
    desk.focus(1);
    desk.key_event(VK_SHIFT as u16, true, 0);
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.store().type_natively("\n");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(1, "\nNI");
}

/// 验证通过语言栏等非按键入口触发的模式切换请求，即使后续没有任何键盘输入也能按时触发超时处理。
#[test]
fn a_mode_change_outside_any_callback_still_expires() {
    let desk = Desk::new();
    desk.server.set_hangs(true);
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Ascii);
    let is_overdue = || desk.service.session.try_lock().unwrap().is_overdue();
    assert!(!is_overdue());
    std::thread::sleep(GIVE_UP);
    assert!(is_overdue());
    desk.wait_for("处理到期的等待", || !is_overdue());
}

/// 对应协议规约中的 `Stabilizes`：即使后续没有任何键盘输入，失效连接也会通过定时器自动检测并重连。
#[test]
fn a_forgotten_connection_is_replaced_without_any_key() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.wait_for("报告位置", || desk.server.located() == 1);
    desk.service.session.try_lock().unwrap().forget_connection();
    desk.wait_for("重新连接", || desk.server.located() == 2);
    desk.type_keys(" ");
    desk.wait_for_text(0, "NI");
}

#[test]
fn a_composition_lost_by_the_server_is_cleared_without_any_key() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.server.forget_composition();
    desk.wait_for("结束组字", || !desk.is_composing());
    desk.wait_for_text(0, "");
    desk.wait_for("恢复", || {
        desk.type_keys("\nhao ");
        desk.text(0).ends_with("HAO")
    });
}

#[test]
fn popping_a_focused_context_restores_only_the_remaining_context() {
    let desk = Desk::new();
    let doc = &desk.documents[0];
    let top = push_context(doc.manager.clone(), desk.client);
    let focused = || {
        desk.service
            .focused_state()
            .unwrap()
            .map(|state| state.context.clone())
    };
    assert_eq!(focused().as_ref(), Some(&top.context));
    unsafe { doc.manager.Pop(0) }.unwrap();
    assert_eq!(focused().as_ref(), Some(&doc.context));
    assert!(desk.service.find_context(&top.context).unwrap().is_none());
    unsafe { doc.manager.Pop(TF_POPF_ALL) }.unwrap();
    desk.pump();
    assert!(desk.service.find_context(&doc.context).unwrap().is_none());
}

#[test]
fn switching_across_many_documents_keeps_accepting_keys() {
    let mut desk = Desk::new();
    for _ in 0..MAX_CONTEXTS {
        desk.documents.push(document(&desk.thread_mgr, desk.client));
        desk.focus(desk.documents.len() - 1);
        for mode in [Mode::Ascii, Mode::Chinese] {
            desk.press(VK_SHIFT as u16);
            desk.wait_for("Shift 切换模式", || {
                desk.service.session.try_lock().unwrap().mode() == Some(mode)
            });
        }
    }
    assert!(desk.service.contexts.try_lock().unwrap().len() <= MAX_CONTEXTS);
    desk.focus(0);
    desk.type_keys("ni ");
    desk.wait_for_text(desk.focused, "NI");
}

#[test]
fn switching_documents_gains_the_focus_again() {
    let mut desk = Desk::new();
    desk.wait_for("得到焦点", || desk.server.focus_gains() == 1);
    desk.focus(1);
    desk.type_keys("n");
    desk.wait_for("再次得到焦点", || desk.server.focus_gains() == 2);
}

/// 验证补发控制键时若用户正按住 Alt，TIP 会放弃补发以避免意外触发类似 Alt+F4 的组合快捷键。
#[test]
fn a_replayed_key_never_becomes_a_shortcut() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni \n");
    system::hold(Some(VK_MENU));
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(0, "NI");
    desk.wait_for("处理完 Enter", || {
        desk.service.session.try_lock().unwrap().is_settled()
    });
    system::hold(None);
    desk.type_keys("a ");
    desk.wait_for_text(0, "NIA");
}

#[test]
fn a_refused_session_is_requested_again() {
    let server = Server::start();
    server.refuse(2);
    let desk = Desk::with_server(server);
    desk.type_keys("ni ");
    desk.wait_for_text(0, "NI");
}

/// 断线重连后 Server 不知道候选窗锚点坐标，即使此时用户不再继续按键，TIP 也应主动重新上报位置。
#[test]
fn the_position_is_reported_again_after_reconnecting() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for("报告位置", || desk.server.located() > 0);
    let before = desk.server.located();
    desk.server.drop_connection();
    desk.wait_for("重连后报告位置", || desk.server.located() > before);
    assert!(desk.is_composing());
}

#[test]
fn text_never_reaches_another_document() {
    for editing in [Editing::Allowed, Editing::Postponed] {
        let mut desk = Desk::new();
        desk.type_keys("ni");
        desk.wait_for_text(0, "ni");
        desk.store().set_editing(editing);
        desk.type_keys("hao");
        desk.focus(1);
        desk.type_keys("a ");
        desk.wait_for_text(1, "A");
        desk.documents[0].store.set_editing(Editing::Allowed);
        desk.wait_for("结束组字", || !desk.is_composing_in(0));
        // 切换焦点时，尚未拿到引擎结果的按键会被丢弃，已经显示在原文档中的 preedit 文本应保留
        let left = desk.text(0);
        assert!(left.starts_with("ni") && "nihao".starts_with(&left));
        assert_eq!(desk.text(1), "A");
    }
}

#[test]
fn a_late_approval_from_the_previous_document_writes_nothing() {
    let mut desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.focus(1);
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("a ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.documents[0].store.set_editing(Editing::Allowed);
    assert_eq!(desk.text(0), "");
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for_text(1, "A");
    assert_eq!(desk.text(0), "");
}

#[test]
fn a_repeating_letter_leaves_room_for_release_and_commit() {
    use weasel_ipc_core::message::WINDOW;

    let desk = Desk::new();
    let key = u16::from(b'A');
    let flags = LPARAM(crate::keyboard::REPEATED as isize);
    desk.server.set_hangs(true);
    assert!(desk.key_event(key, false, 0));
    for _ in 0..WINDOW {
        assert!(desk.callback(key, false, true, flags));
        assert!(desk.callback(key, false, false, flags));
    }
    let tail = [(key, true), (SPACE, false), (SPACE, true)];
    for (key, released) in tail {
        assert!(desk.key_event(key, released, 0));
    }
    desk.server.set_hangs(false);
    desk.wait_for("按键送达", || desk.server.keys() == WINDOW);
    desk.wait_for_text(0, &"A".repeat(WINDOW - tail.len()));
    assert!(!desk.is_composing());
}

#[test]
fn a_hung_server_blocks_the_host_only_briefly() {
    for floods in [false, true] {
        check_hung_server(floods);
    }
}

fn check_hung_server(floods: bool) {
    /// 除协议规定的 `WAIT` 等待上限外，额外预留测试环境的调度开销。
    const LIMIT: Duration = WAIT.saturating_add(Duration::from_millis(200));
    let desk = Desk::new();
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.server.set_floods(floods);
    desk.server.set_hangs(true);
    for key in "ihao".chars() {
        let start = Instant::now();
        desk.type_keys(&key.to_string());
        assert!(start.elapsed() < LIMIT);
    }
    // 超时放弃后，已输入的 preedit 原始文本应保留在原位，后续按键直接交由宿主处理
    desk.wait_for_text(0, "nihao");
    desk.wait_for("结束组字", || !desk.is_composing());
    desk.type_keys("\nab");
    desk.wait_for_text(0, "nihao\nab");

    // 洪水消息场景下管道中积压的无关帧需要较长时间按限流节奏消化，此处不再等待后续恢复
    if floods {
        return;
    }
    desk.server.set_hangs(false);
    desk.wait_for("恢复", || {
        desk.type_keys("\nc");
        desk.is_composing()
    });
}

#[test]
fn a_restarted_server_keeps_the_code_and_works_again() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.server.restart();
    desk.wait_for("结束组字", || !desk.is_composing());
    assert_eq!(desk.text(0), "ni");
    desk.type_keys("hao ");
    desk.wait_for_text(0, "niHAO");
}

#[test]
fn the_first_key_in_a_password_field_never_reaches_the_server() {
    let mut desk = Desk::new();
    desk.documents[1].store.set_password(true);
    desk.focus_at_once(1);
    desk.type_keys("ni");
    assert_eq!(desk.text(1), "ni");
    assert_eq!(desk.server.keys(), 0);
}

#[test]
fn a_field_turning_into_a_password_field_is_noticed_by_the_next_key() {
    let desk = Desk::new();
    desk.type_keys("ni ");
    desk.wait_for_text(0, "NI");
    let before = desk.server.keys();
    desk.store().set_password(true);
    desk.store().move_caret(0);
    desk.type_keys("a");
    assert_eq!(desk.text(0), "aNI");
    assert_eq!(desk.server.keys(), before);
}

#[test]
fn keys_stay_with_the_host_until_the_field_can_be_read() {
    let mut desk = Desk::new();
    desk.documents[1].store.set_password(true);
    desk.documents[1].store.set_editing(Editing::Refused);
    desk.focus_at_once(1);
    desk.type_keys("ni");
    assert_eq!(desk.text(1), "ni");
    assert_eq!(desk.server.keys(), 0);
}

/// 宿主提供了 `ITfInputScope` 但读取失败时无法排除密码框，不能把按键交给 Rime。
#[test]
fn keys_stay_with_the_host_when_the_scope_cannot_be_read() {
    let mut desk = Desk::new();
    desk.documents[1].store.set_password(true);
    desk.focus_at_once(1);
    desk.store().refuse_scope();
    desk.type_keys("n");
    let state = desk.service.focused_state().unwrap().unwrap();
    desk.wait_for("识别密码框", || {
        desk.service.should_bypass_secure_field(&state).unwrap()
    });
    desk.store().move_caret(0);
    desk.store().refuse_scope();
    desk.type_keys("i");
    assert_eq!(desk.text(1), "in");
    assert_eq!(desk.server.keys(), 0);
}

/// 读取失败时不能丢掉已确认的密码框状态。首次读取属性就失败时与未提供 InputScope 无法区分，不在此列。
#[test]
fn keys_stay_with_the_host_when_a_password_field_cannot_be_read() {
    for (read, is_known) in [
        (FailingRead::Selection, false),
        (FailingRead::Selection, true),
        (FailingRead::Attributes, true),
    ] {
        let mut desk = Desk::new();
        desk.documents[1].store.set_password(true);
        desk.focus_at_once(1);
        if is_known {
            let state = desk.service.focused_state().unwrap().unwrap();
            desk.wait_for("识别密码框", || {
                desk.service.should_bypass_secure_field(&state).unwrap()
            });
            desk.store().move_caret(0);
        }
        desk.store().set_failing_read(Some(read));
        desk.type_keys("n");
        assert_eq!(desk.text(1), "n");
        assert_eq!(desk.server.keys(), 0);
    }
}

/// 组字期间宿主移动光标后，输入框可能已变成密码框；无法读取时也不能把按键交给 Rime。
#[test]
fn a_field_turning_into_a_password_field_while_composing_is_noticed_by_the_next_key() {
    for editing in [Editing::Allowed, Editing::Refused] {
        let desk = Desk::new();
        desk.type_keys("ni");
        desk.wait_for_text(0, "ni");
        desk.wait_for("处理完按键", || {
            desk.service.session.try_lock().unwrap().is_settled()
        });
        let before = desk.server.keys();
        desk.store().set_password(true);
        desk.store().move_caret(1);
        desk.store().set_editing(editing);
        assert!(!desk.key_down_callback(b'X'.into(), true));
        if editing == Editing::Allowed {
            desk.wait_for("结束组字", || !desk.is_composing());
        }
        assert_eq!(desk.text(0), "ni");
        assert_eq!(desk.server.keys(), before);
    }
}

#[test]
fn a_password_scope_set_without_moving_the_caret_is_noticed_by_the_next_key() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.wait_for("处理完按键", || {
        desk.server.keys() == 4 && desk.service.session.try_lock().unwrap().is_settled()
    });
    desk.store().turn_into_password();
    assert!(!desk.key_down_callback(b'X'.into(), true));
    desk.wait_for("结束组字", || !desk.is_composing());
    assert_eq!(desk.text(0), "ni");
    assert_eq!(desk.server.keys(), 4);
}

/// 对应尚未建立 composition、preedit 仍在等待写入的时刻：已有结果也不能再写进密码框。
#[test]
fn a_password_scope_set_before_the_code_is_written_drops_the_code() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("n");
    desk.wait_for("得到结果", || {
        desk.has_text_to_write() && desk.server.keys() == 2
    });
    desk.store().turn_into_password();
    desk.store().set_editing(Editing::Refused);
    assert!(!desk.key_down_callback(b'X'.into(), true));
    desk.store().set_editing(Editing::Allowed);
    desk.pump();
    assert_eq!(desk.text(0), "");
    assert_eq!(desk.server.keys(), 2);
}

/// 对应 Chromium 的普通窗口与无痕窗口：两者共用一个 context，切换时先清除焦点再重新设置。
#[test]
fn keys_from_a_private_field_are_marked() {
    let mut desk = Desk::new();
    desk.type_keys("n ");
    desk.wait_for_text(0, "N");
    assert_eq!(desk.server.private_keys(), 0);
    for (is_private, text) in [(true, "NN"), (false, "NNN")] {
        desk.focus_at_once(1);
        desk.documents[0].store.set_private(is_private);
        desk.focus_at_once(0);
        desk.type_keys("n ");
        desk.wait_for_text(0, text);
        assert_eq!(desk.server.private_keys(), 2);
    }
}

#[test]
fn a_write_granted_after_the_field_turns_into_a_password_field_is_dropped() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("n");
    desk.wait_for("得到结果", || {
        desk.has_text_to_write() && desk.server.keys() == 2
    });
    desk.store().turn_into_password();
    desk.store().set_editing(Editing::Allowed);
    desk.pump();
    assert_eq!(desk.text(0), "");
    assert!(!desk.is_composing());
}

/// 已显示的文字留在原处，尚未写入的 preedit 或上屏文本不能再写进密码框。
#[test]
fn a_composition_keeps_only_its_shown_text_when_the_field_turns_into_a_password_field() {
    for (keys, presses_key) in [("i", false), ("i ", false), ("i", true)] {
        let desk = Desk::new();
        desk.type_keys("n");
        desk.wait_for_text(0, "n");
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(keys);
        desk.wait_for("得到结果", || {
            desk.has_text_to_write() && desk.server.keys() == 2 + 2 * keys.len()
        });
        desk.store().turn_into_password();
        if presses_key {
            desk.store().set_editing(Editing::Refused);
            assert!(!desk.key_down_callback(b'X'.into(), true));
        }
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for("结束组字", || !desk.is_composing());
        desk.pump();
        assert_eq!(desk.text(0), "n");
    }
}

#[test]
fn refused_reads_do_not_interrupt_a_composition_whose_caret_stays() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.store().set_editing(Editing::Refused);
    assert!(desk.key_down_callback(b'H'.into(), true));
    desk.store().set_editing(Editing::Allowed);
    desk.type_keys(" ");
    desk.wait_for_text(0, "NIH");
}

/// `OnTestKeyDown` 已经上屏的按键，即使宿主随后拒绝读取，`OnKeyDown` 也不能放行。
#[test]
fn a_key_eaten_in_the_test_is_still_eaten_when_the_host_refuses_reads() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.wait_for("处理完按键", || {
        desk.service.session.try_lock().unwrap().is_settled()
    });
    assert!(desk.key_down_callback(SPACE, true));
    assert_eq!(desk.text(0), "NI");
    desk.store().set_editing(Editing::Refused);
    assert!(desk.key_down_callback(SPACE, false));
    desk.store().set_editing(Editing::Allowed);
    desk.pump();
    assert_eq!(desk.text(0), "NI");
}

/// Word 会对同一按键多次调用 `OnTestKeyDown`，引擎只应处理一次。
#[test]
fn a_key_tested_twice_is_processed_once() {
    let desk = Desk::new();
    assert!(desk.key_down_callback(b'N'.into(), true));
    assert!(desk.key_down_callback(b'N'.into(), true));
    assert!(desk.key_down_callback(b'N'.into(), false));
    desk.wait_for_text(0, "n");
    assert_eq!(desk.server.keys(), 1);
}

/// 预检与 `OnKeyDown` 之间探测到密码框时，已消费的按键不能再交给宿主，之后的按键才放行。
#[test]
fn a_key_eaten_in_the_test_is_still_eaten_when_the_field_becomes_secure() {
    let desk = Desk::new();
    assert!(desk.key_down_callback(b'N'.into(), true));
    desk.store().set_password(true);
    desk.store().move_caret(0);
    let state = desk.service.focused_state().unwrap().unwrap();
    desk.wait_for("探测到密码框", || {
        desk.service.should_bypass_secure_field(&state).unwrap()
    });
    assert!(desk.key_down_callback(b'N'.into(), false));
    assert!(!desk.key_down_callback(b'I'.into(), true));
}

/// 对应 `HostText.tla` 的 `NoRawFallback` 与 `AbandonedSettles`：拒写 1 次时当场清空，拒写 2 次时延后重试清空。
#[test]
fn a_refused_commit_leaves_neither_text_nor_composition() {
    for refusals in [1, 2] {
        let desk = Desk::new();
        desk.type_keys("ni");
        desk.wait_for_text(0, "ni");
        desk.store().refuse_text(refusals);
        desk.type_keys(" ");
        desk.wait_for("结束组字", || !desk.is_composing());
        assert_eq!(desk.text(0), "");
        desk.type_keys("hao ");
        desk.wait_for_text(0, "HAO");
    }
}

/// 宿主持续拒绝 `StartComposition` 时只主动重试一次，不会在维护周期中反复自旋。
#[test]
fn repeated_composition_refusals_do_not_spin() {
    const REFUSALS: u32 = 100;
    for (keys, committed) in [("n", ""), (" n", "A")] {
        let desk = Desk::new();
        if !committed.is_empty() {
            desk.type_keys("a");
            desk.wait_for_text(0, "a");
        }
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(keys);
        desk.wait_for("等待获锁", || desk.queued());
        desk.store().start_refusals.set(REFUSALS);
        desk.store().grant();
        assert_eq!(desk.store().start_refusals.get(), REFUSALS - 1);
        desk.wait_for("首次重试", || desk.queued());
        desk.store().grant();
        assert_eq!(desk.store().start_refusals.get(), REFUSALS - 2);
        // 再等一个维护周期，持续拒绝不应自行唤醒下一轮。
        std::thread::sleep(Duration::from_millis(350));
        desk.pump();
        assert!(!desk.store().write_pending(), "{keys:?}");
        assert_eq!(desk.text(0), committed);
        desk.store().start_refusals.set(0);
        desk.store().set_editing(Editing::Allowed);
        desk.press(SPACE);
        desk.wait_for_text(0, &format!("{committed}N"));
    }
}

/// 临时 composition 的范围是用户原先选中的文字，拒写后不能清空。
#[test]
fn a_refused_commit_keeps_the_selected_text() {
    let desk = Desk::new();
    desk.store().type_natively("original");
    desk.store().select_all();
    desk.pump();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    desk.store().refuse_text(1);
    desk.store().set_editing(Editing::Allowed);
    desk.pump();
    assert!(!desk.is_composing());
    assert_eq!(desk.text(0), "original");
    desk.type_keys("hao ");
    desk.wait_for_text(0, "HAO");
}

#[test]
fn a_refused_caret_move_keeps_the_committed_text() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.store().refuse_selection(1);
    desk.type_keys(" ");
    desk.wait_for_text(0, "NI");
    assert!(!desk.is_composing());
}

#[test]
fn a_brief_loss_of_focus_keeps_composing() {
    let mut desk = Desk::new();
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.lose_focus();
    desk.pump();
    assert!(desk.is_composing());
    desk.focus_at_once(0);
    desk.type_keys("i ");
    desk.wait_for_text(0, "NI");
    assert!(!desk.is_composing());
}

#[test]
fn a_lasting_loss_of_focus_stops_composing() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.lose_focus();
    desk.wait_for("结束组字", || !desk.is_composing());
    assert_eq!(desk.text(0), "ni");
    assert!(desk.service.focused_state().unwrap().is_none());
}

#[test]
fn a_refused_finish_is_requested_again() {
    let mut desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.store().set_editing(Editing::Refused);
    desk.focus_at_once(1);
    desk.pump();
    desk.documents[0].store.set_editing(Editing::Allowed);
    desk.wait_for("结束组字", || !desk.is_composing_in(0));
    assert_eq!(desk.text(0), "ni");
}

/// 对应 `HostText!Terminate`：宿主直接终止当前 composition 时，可在回调内写入已有结果。
#[test]
fn terminating_the_current_composition_writes_the_result() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.store().set_editing(Editing::Refused);
    desk.type_keys(" ");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    let services: ITfContextOwnerCompositionServices = desk.documents[0].context.cast().unwrap();
    desk.store().set_editing(Editing::Allowed);
    assert!(desk.is_composing());
    unsafe { services.TerminateComposition(None) }.unwrap();
    assert!(!desk.is_composing());
    assert_eq!(desk.text(0), "NI");
    desk.pump();
    assert_eq!(desk.text(0), "NI");
}

/// 对应 `TsfIpc!HostEndsOld` 和 `Finish`：失焦后只能清理旧范围，不得补交排队的文本。
#[test]
fn finishing_after_blur_drops_unwritten_results() {
    for (editing, keys, count, preedit) in [
        (Editing::Refused, " ", 1, ""),
        (Editing::Postponed, " b ", 2, ""),
        (Editing::Postponed, " b", 1, "b"),
    ] {
        let mut desk = Desk::new();
        desk.type_keys("a");
        desk.wait_for_text(0, "a");
        desk.store().set_editing(editing);
        desk.type_keys(keys);
        desk.wait_for("等待上屏", || {
            desk.pending_edit() == (count, preedit.into())
        });
        desk.focus_at_once(1);
        desk.type_keys("d");
        desk.wait_for_text(1, "d");
        assert_eq!(desk.text(0), "a");
        desk.documents[0].store.set_editing(Editing::Allowed);
        if editing == Editing::Refused {
            let services: ITfContextOwnerCompositionServices =
                desk.documents[0].context.cast().unwrap();
            unsafe { services.TerminateComposition(None) }.unwrap();
        }
        desk.wait_for("结束旧组字", || !desk.is_composing_in(0));
        desk.pump();
        assert_eq!(desk.text(0), "");
        assert_eq!(desk.text(1), "d");
        assert!(desk.is_composing_in(1));
    }
}

#[test]
fn a_finish_approved_after_deactivation_still_ends_the_composition() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    desk.store().set_editing(Editing::Postponed);
    unsafe { desk.processor.Deactivate() }.unwrap();
    assert!(desk.is_composing());
    desk.store().set_editing(Editing::Allowed);
    assert!(!desk.is_composing());
    assert_eq!(desk.text(0), "ni");
}

#[test]
fn missing_client_id_releases_the_pending_request() {
    let desk = Desk::new();
    let state = desk.service.focused_state().unwrap().unwrap();
    state.caret.try_lock().unwrap().take();
    let id = desk.service.keystroke_client_id.try_lock().unwrap().take();
    desk.service
        .request_caret(&state, &desk.service.to_interface())
        .unwrap();
    *desk.service.keystroke_client_id.try_lock().unwrap() = id;
    assert!(!state.caret_requested.load(Ordering::Acquire));
}

#[test]
fn a_key_reentering_during_commit_passes_without_waiting() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.press(b'A'.into());
    assert!(desk.key_down_callback(SPACE, true));
    desk.wait_for("提交等待写锁", || desk.queued());
    let keys = desk.keys.clone();
    let context = desk.documents[0].context.clone();
    let eaten = Rc::new(Cell::new([None; 5]));
    let observed = eaten.clone();
    desk.store().on_next_selection(move || {
        let space = WPARAM(SPACE.into());
        let results = unsafe {
            [
                keys.OnTestKeyDown(&context, WPARAM(b'B'.into()), LPARAM(0)),
                keys.OnTestKeyUp(&context, WPARAM(b'B'.into()), LPARAM(0)),
                keys.OnKeyDown(&context, space, LPARAM(0)),
                keys.OnTestKeyUp(&context, space, LPARAM(0)),
                keys.OnKeyUp(&context, space, LPARAM(0)),
            ]
        };
        observed.set(results.map(|result| result.ok().map(|value| value.as_bool())));
    });
    let waits = super::trace::WAITS.get();
    desk.store().set_editing(Editing::Allowed);
    assert_eq!(
        eaten.get(),
        [Some(false), Some(false), Some(true), Some(true), Some(true)]
    );
    assert_eq!(super::trace::WAITS.get(), waits);
    desk.type_keys("c ");
    desk.wait_for_text(0, "AC");
}

#[test]
fn a_repeat_passed_during_write_also_passes_key_up() {
    let desk = Desk::new();
    let key = u16::from(b'A');
    desk.store().set_editing(Editing::Postponed);
    assert!(desk.key_event(key, false, 0));
    desk.wait_for("组字等待写锁", || desk.queued());
    let keys = desk.keys.clone();
    let context = desk.documents[0].context.clone();
    let eaten = Rc::new(Cell::new(None));
    let observed = eaten.clone();
    desk.store().on_next_selection(move || {
        let flags = LPARAM(crate::keyboard::REPEATED as isize);
        let repeat = unsafe { keys.OnTestKeyDown(&context, WPARAM(key.into()), flags) };
        observed.set(repeat.ok().map(|value| value.as_bool()));
    });
    let waits = super::trace::WAITS.get();
    desk.store().set_editing(Editing::Allowed);
    assert_eq!(eaten.get(), Some(false));
    assert!(!desk.key_event(key, true, 0));
    assert_eq!(super::trace::WAITS.get(), waits);
}

#[test]
fn switching_focus_during_commit_cancels_the_following_preedit() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("a b");
    desk.wait_for("提交和下一段组字同时就绪", || {
        desk.store().write_pending()
            && desk
                .service
                .session
                .try_lock()
                .is_ok_and(|s| s.candidates().is_some_and(|page| page.candidates == ["B"]))
    });
    let events: ITfThreadMgrEventSink = desk.service.to_interface();
    let from = desk.documents[0].manager.clone();
    let to = desk.documents[1].manager.clone();
    desk.store().on_next_selection(move || {
        let _ = unsafe { events.OnSetFocus(&to, &from) };
    });
    desk.store().grant();
    let focused = desk.service.focused_state().unwrap().unwrap();
    assert_eq!(focused.context, desk.documents[1].context);
    assert_eq!(desk.text(0), "A");
    assert!(!desk.is_composing_in(0));
    assert_eq!(desk.text(1), "");
}

#[test]
fn deactivating_during_an_edit_releases_the_thread_manager_at_once() {
    let desk = Desk::new();
    let released = Rc::new(Cell::new(None));
    desk.store().on_next_selection({
        let service = desk.service.clone();
        let processor = desk.processor.clone();
        let released = released.clone();
        move || {
            unsafe { processor.Deactivate() }.unwrap();
            released.set(Some(
                service.thread_mgr.try_lock().unwrap().is_none()
                    && service.keystroke_mgr.try_lock().unwrap().is_none()
                    && service.language_bar.try_lock().unwrap().is_none(),
            ));
        }
    });
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("n");
    desk.wait_for("得到结果", || desk.has_text_to_write());
    desk.store().set_editing(Editing::Allowed);
    desk.wait_for("编辑中停用", || released.get().is_some());
    assert_eq!(released.get(), Some(true));
    desk.wait_for("完成清理", || {
        !desk.service.teardown_pending.load(Ordering::Acquire)
    });
    desk.wait_for("结束组字", || !desk.is_composing());
}

#[test]
fn a_host_drawing_its_own_ui_receives_the_candidates() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for("首次候选", || host.candidates() == ["N"]);
    desk.type_keys("i");
    desk.wait_for("候选", || host.candidates() == ["NI"]);
    assert_eq!(desk.text(0), "ni");
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    assert_eq!(desk.server.located(), 0);

    host.show(true);
    desk.wait_for("报告位置", || desk.server.has_anchor());
    desk.type_keys(" ");
    desk.wait_for("撤回候选", || host.candidates().is_empty());
    desk.wait_for_text(0, "NI");
}

/// `inline_preedit: false` 时编码由 Renderer 显示，外部候选窗被隐藏后须改为写入文档。
#[test]
fn a_host_drawing_its_own_ui_still_shows_the_code() {
    let desk = Desk::new();
    desk.server.set_draws_preedit(true);
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.wait_for("候选", || host.candidates() == ["N"]);
    // 没有候选时 Renderer 仍会为编码显示窗口，因此须继续由宿主控制显隐
    desk.type_keys("x");
    desk.wait_for_text(0, "nx");
    assert!(host.candidates().is_empty());
    assert_eq!(host.selection_status(), S_FALSE);
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    assert_eq!(desk.server.located(), 0);
    desk.type_keys(" ");
    desk.wait_for_text(0, "NX");
}

#[test]
fn the_code_moves_when_the_host_shows_or_hides_the_list() {
    let desk = Desk::new();
    desk.server.set_draws_preedit(true);
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    host.show(true);
    desk.wait_for("报告位置", || desk.server.has_anchor());
    desk.wait_for_text(0, "");
    assert!(desk.is_composing());
    host.show(false);
    desk.wait_for_text(0, "n");
    desk.wait_for("清空位置", || !desk.server.has_anchor());
    desk.type_keys(" ");
    desk.wait_for_text(0, "N");
}

#[test]
fn hiding_the_list_needs_no_access_to_the_document() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for("候选", || host.candidates() == ["N"]);
    host.show(true);
    desk.wait_for("报告位置", || desk.server.has_anchor());
    desk.store().set_editing(Editing::Refused);
    host.show(false);
    desk.wait_for("清空位置", || !desk.server.has_anchor());
}

#[test]
fn deactivating_while_the_list_begins_leaves_no_list() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    host.deactivate_on_begin(desk.processor.clone());
    desk.key_down_callback(b'N'.into(), true);
    desk.wait_for("停用", || !desk.service.activated.load(Ordering::Acquire));
    desk.pump();
    assert!(desk.service.candidate_list.try_lock().unwrap().is_none());
    assert!(host.candidates().is_empty());
}

#[test]
fn the_code_drawn_by_the_renderer_stays_out_of_the_document() {
    let desk = Desk::new();
    desk.server.set_draws_preedit(true);
    desk.type_keys("nx");
    desk.wait_for("报告位置", || desk.server.has_anchor());
    assert_eq!(desk.text(0), "");
    desk.type_keys(" ");
    desk.wait_for_text(0, "NX");
}

#[test]
fn the_host_and_rime_share_the_input_mode() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
    const NATIVE: i32 = TF_CONVERSIONMODE_NATIVE;
    let desk = Desk::new();
    let host_mode = || {
        let is_native = desk.compartment_value(&CONVERSION) & NATIVE != 0;
        Mode::from_ascii(!is_native || desk.compartment_value(&OPEN) == 0)
    };
    desk.wait_for("公布中文", || host_mode() == Mode::Chinese);
    desk.press(VK_SHIFT as u16);
    desk.wait_for("公布英文", || host_mode() == Mode::Ascii);

    desk.set_compartment(&CONVERSION, NATIVE);
    desk.wait_for("宿主切换到中文", || {
        desk.mode() == Some(Mode::Chinese)
    });
    desk.set_compartment(&OPEN, 0);
    desk.wait_for("宿主关闭键盘", || desk.mode() == Some(Mode::Ascii));
    desk.set_compartment(&OPEN, 1);
    desk.wait_for("宿主打开键盘", || desk.mode() == Some(Mode::Chinese));

    // 首次修改尚未被 Server 确认时立刻改回，最终应以最后一次为准
    desk.set_compartment(&OPEN, 0);
    desk.set_compartment(&OPEN, 1);
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    assert_eq!(desk.mode(), Some(Mode::Chinese));
    assert_eq!(host_mode(), Mode::Chinese);
}

#[test]
fn the_host_changes_the_input_mode_before_the_server_connects() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    for is_reopened in [false, true] {
        let server = Server::start();
        server.set_hangs(true);
        let desk = Desk::activate(server);
        desk.set_compartment(&OPEN, 0);
        if is_reopened {
            desk.set_compartment(&OPEN, 1);
        }
        assert_eq!(desk.mode(), None);
        desk.server.set_hangs(false);
        desk.wait_for("会话", || desk.mode().is_some());
        std::thread::sleep(Duration::from_millis(50));
        desk.pump();
        assert_eq!(desk.mode(), Some(Mode::from_ascii(!is_reopened)));
        assert_eq!(desk.compartment_value(&OPEN), i32::from(is_reopened));

        desk.set_compartment(&OPEN, 1);
        desk.wait_for("宿主打开键盘", || desk.mode() == Some(Mode::Chinese));
    }
}

/// 连接 Server 前宿主关闭键盘后，随即输入的按键也应按英文处理。
#[test]
fn keys_typed_after_the_host_closes_the_keyboard_are_english_before_the_server_connects() {
    let server = Server::start();
    server.set_hangs(true);
    let desk = Desk::activate(server);
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
    assert_eq!(desk.mode(), None);
    desk.type_keys("ni ");
    desk.server.set_hangs(false);
    desk.wait_for_text(0, "ni ");
    desk.wait_for("切换到英文", || desk.mode() == Some(Mode::Ascii));
}

/// 放行 Enter 和切换输入框都会取消未完成的输入，宿主要求的模式切换不能随之丢失。
#[test]
fn a_mode_requested_by_the_host_survives_a_cancel() {
    for changes_field in [false, true] {
        let server = Server::start();
        server.set_hangs(true);
        let mut desk = Desk::activate(server);
        desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
        assert_eq!(desk.mode(), None);
        let expected = if changes_field {
            desk.focus_at_once(1);
            "ni "
        } else {
            desk.type_keys("\n");
            "\nni "
        };
        desk.type_keys("ni ");
        desk.server.set_hangs(false);
        desk.wait_for_text(changes_field.into(), expected);
        desk.wait_for("切换到英文", || desk.mode() == Some(Mode::Ascii));
        assert_eq!(
            desk.compartment_value(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE),
            0
        );
    }
}
