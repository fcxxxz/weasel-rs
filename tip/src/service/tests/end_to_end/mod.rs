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

use weasel_ipc_core::keyboard::{FAST_WAIT, GIVE_UP, INSPECT_INTERVAL, OUTPUT_TIMEOUT};

use weasel_common::{comrt::ComApartment, input::Mode};
use windows_core::{ComObject, GUID, IUnknown, Interface, implement};

use self::{
    host::{Editing, FailingRead, TextStore},
    server::Server,
    ui_host::UiHost,
};
use crate::{
    bindings::*,
    keyboard::system::{self, Sent},
    service::{
        TextService,
        context::MAX_CONTEXTS,
        edit_session::{Permit, Purpose},
        tests::trace,
    },
    session::test_pipe,
};

const CLSID_TF_THREAD_MGR: GUID = GUID::from_u128(0x529a9e6b_6587_4f23_ab9e_9c7d683e3c50);

/// 仅在当前测试进程内标识该 TIP 实例的临时 CLSID，不对应系统中已注册的输入法。
const CLSID_TIP: GUID = GUID::from_u128(0x3d1f6c52_8b0e_4a7e_9c43_5e2a7b90d164);

const SPACE: u16 = VK_SPACE as u16;
const ENTER: u16 = VK_RETURN as u16;
/// 虚拟键码 `VK_ESCAPE`。
const ESCAPE: u16 = 0x1b;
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
        Self::activate_with_flags(server, 0)
    }

    fn activate_with_flags(server: Server, flags: u32) -> Self {
        super::trace::take_violation();
        trace::ON_COMPARTMENT_READ.take();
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
        if flags == 0 {
            unsafe { desk.processor.Activate(&desk.thread_mgr, tip) }.unwrap();
        } else {
            let extended: ITfTextInputProcessorEx = desk.processor.cast().unwrap();
            unsafe { extended.ActivateEx(&desk.thread_mgr, tip, flags) }.unwrap();
        }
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

    fn tip(&self) -> TfClientId {
        let clients: ITfClientId = self.thread_mgr.cast().unwrap();
        unsafe { clients.GetClientId(&CLSID_TIP) }.unwrap()
    }

    fn compartment(&self, guid: &GUID) -> ITfCompartment {
        let compartments: ITfCompartmentMgr = self.thread_mgr.cast().unwrap();
        unsafe { compartments.GetCompartment(guid) }.unwrap()
    }

    /// 宿主禁用当前 context 的键盘输入法，不泵窗口消息。
    fn disable_keyboard(&self) {
        let compartments: ITfCompartmentMgr = self.documents[self.focused].context.cast().unwrap();
        let compartment =
            unsafe { compartments.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_DISABLED) }.unwrap();
        unsafe { compartment.SetValue(self.client, &integer(1)) }.unwrap();
    }

    fn compartment_value(&self, guid: &GUID) -> i32 {
        let value = unsafe { self.compartment(guid).GetValue() }.unwrap();
        unsafe { value.Anonymous.Anonymous.Anonymous.lVal }
    }

    /// 模拟宿主修改 compartment 值。
    fn set_compartment(&self, guid: &GUID, number: i32) {
        unsafe {
            self.compartment(guid)
                .SetValue(self.client, &integer(number))
        }
        .unwrap();
    }

    fn mode(&self) -> Option<Mode> {
        self.service.session.try_lock().unwrap().mode()
    }

    /// 没有未完成的切换要求时的模式。
    fn settled_mode(&self) -> Option<Mode> {
        let session = self.service.session.try_lock().unwrap();
        session.mode().filter(|_| !session.is_switching_mode())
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

fn integer(number: i32) -> VARIANT {
    let mut value = VARIANT::default();
    unsafe {
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VARTYPE(VT_I4 as u16);
        inner.Anonymous.lVal = number;
    }
    value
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
#[ignore = "已知缺口：Outputs.shown 为空时 discard_shown 不会登记清理，残留文字要到下次写入才消失"]
fn cancelling_after_the_shown_record_is_lost_clears_the_host() {
    let desk = Desk::new();
    desk.type_keys("ni");
    desk.wait_for_text(0, "ni");
    let session = || desk.service.session.try_lock().unwrap();
    session().preedit_refused();
    desk.press(ESCAPE);
    desk.wait_for("取消组字", || session().is_settled());
    desk.wait_for("结束组字", || !desk.is_composing());
    desk.wait_for_text(0, "");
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
fn losing_the_thread_focus_while_a_context_is_popped_wins() {
    let desk = Desk::new();
    let manager = desk.documents[0].manager.clone();
    let top = push_context(manager.clone(), desk.client);
    let host = UiHost::attach(&desk.thread_mgr);
    let state = desk.service.focused_state().unwrap().unwrap();
    assert_eq!(state.context, top.context);
    let key = WPARAM(b'N'.into());
    assert!(
        unsafe { desk.keys.OnTestKeyDown(&top.context, key, LPARAM(0)) }
            .unwrap()
            .as_bool()
    );
    desk.wait_for("候选", || host.candidates() == ["N"]);
    let is_lost = Rc::new(Cell::new(false));
    host.on_next_end({
        let events: ITfThreadFocusSink = desk.service.to_interface();
        let is_lost = is_lost.clone();
        move || {
            unsafe { events.OnKillThreadFocus() }.unwrap();
            is_lost.set(true);
        }
    });
    unsafe { manager.Pop(0) }.unwrap();
    assert!(is_lost.get());
    assert!(desk.service.focused_state().unwrap().is_none());
    assert!(!desk.service.session.try_lock().unwrap().is_focused());
}

#[test]
fn switching_across_many_documents_keeps_accepting_keys() {
    let mut desk = Desk::new();
    for _ in 0..MAX_CONTEXTS {
        desk.documents.push(document(&desk.thread_mgr, desk.client));
        desk.focus(desk.documents.len() - 1);
        for mode in [Mode::Ascii, Mode::Native] {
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
    /// 除协议规定的 `FAST_WAIT` 等待上限外，额外预留测试环境的调度开销。
    const LIMIT: Duration = FAST_WAIT.saturating_add(Duration::from_millis(200));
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

#[test]
fn a_changed_scope_that_cannot_be_read_keeps_keys_with_the_host() {
    let desk = Desk::new();
    desk.store().set_private(true);
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.wait_for("处理完按键", || {
        desk.server.keys() == 2 && desk.service.session.try_lock().unwrap().is_settled()
    });
    let state = desk.service.focused_state().unwrap().unwrap();
    assert!(state.secure_field_known.load(Ordering::Acquire));
    desk.store().turn_into_password();
    desk.store().set_failing_read(Some(FailingRead::Attributes));
    for _ in 0..2 {
        assert!(!desk.key_down_callback(b'X'.into(), true));
        desk.pump();
    }
    assert_eq!(desk.server.keys(), 2);
}

#[test]
fn a_field_turning_into_a_password_field_while_a_key_is_checked_keeps_the_key() {
    let desk = Desk::new();
    desk.store().set_private(true);
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.wait_for("处理完按键", || {
        desk.server.keys() == 2 && desk.service.session.try_lock().unwrap().is_settled()
    });
    let state = desk.service.focused_state().unwrap().unwrap();
    assert!(!state.is_secure_field_stale());
    let is_changed = Rc::new(Cell::new(false));
    on_compartment_read({
        let store = desk.documents[0].store.clone();
        let is_changed = is_changed.clone();
        move |guid| {
            if *guid == GUID_COMPARTMENT_KEYBOARD_DISABLED && !is_changed.replace(true) {
                store.turn_into_password();
            }
            Ok(())
        }
    });
    assert!(!desk.key_down_callback(b'I'.into(), true));
    assert!(is_changed.get());
    desk.pump();
    assert_eq!(desk.server.keys(), 2);
}

#[test]
fn allowing_rime_in_a_password_field_does_not_extend_to_the_next_one() {
    let desk = Desk::new();
    desk.store().turn_into_password();
    let state = desk.service.focused_state().unwrap().unwrap();
    desk.wait_for("识别密码框", || {
        desk.service.should_bypass_secure_field(&state).unwrap()
    });
    desk.pump();
    state.secure_user_override.store(true, Ordering::Release);
    desk.type_keys("ni ");
    desk.wait_for_text(0, "NI");
    desk.type_keys("n");
    desk.wait_for_text(0, "NIn");
    assert!(state.secure_user_override.load(Ordering::Acquire));
    let keys = desk.server.keys();
    desk.store().turn_into_password();
    assert!(!desk.key_down_callback(b'I'.into(), true));
    desk.pump();
    assert_eq!(desk.server.keys(), keys);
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

#[test]
fn terminating_the_composition_in_a_forbidden_field_keeps_only_the_shown_text() {
    for is_password in [true, false] {
        let desk = Desk::new();
        desk.type_keys("n");
        desk.wait_for_text(0, "n");
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys("i ");
        desk.wait_for("得到结果", || desk.pending_edit().0 == 1);
        if is_password {
            desk.store().turn_into_password();
        } else {
            desk.disable_keyboard();
        }
        let services: ITfContextOwnerCompositionServices =
            desk.documents[0].context.cast().unwrap();
        desk.store().allow_editing_later();
        unsafe { services.TerminateComposition(None) }.unwrap();
        assert!(!desk.is_composing());
        assert_eq!(desk.text(0), "n");
        desk.pump();
        assert_eq!(desk.text(0), "n");
    }
}

#[test]
fn a_refused_session_kept_by_the_host_does_not_block_later_requests() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    let state = desk.service.focused_state().unwrap().unwrap();
    let owner: IUnknown = desk.service.to_interface();
    for flag in [&state.edit_requested, &state.caret_requested] {
        let visit = desk.service.visit(&state);
        let work = if std::ptr::eq(flag, &state.edit_requested) {
            crate::service::edit_session::Work::Scheduled(visit)
        } else {
            crate::service::edit_session::Work::RememberCaret(visit)
        };
        flag.store(true, Ordering::Release);
        let kept = ComObject::new(crate::service::edit_session::HostEdit::new(
            &desk.service,
            work,
            &owner,
        ));
        kept.withdraw();
        assert!(!flag.load(Ordering::Acquire));
        // 新请求排队后，旧会话才被执行
        flag.store(true, Ordering::Release);
        let session: ITfEditSession = kept.to_interface();
        unsafe { session.DoEditSession(TfEditCookie::default()) }.unwrap();
        drop((session, kept));
        assert!(flag.load(Ordering::Acquire));
        flag.store(false, Ordering::Release);
    }
}

#[test]
fn a_write_granted_after_the_host_disables_the_keyboard_is_dropped() {
    for keys in ["n", "n "] {
        let desk = Desk::new();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(keys);
        desk.wait_for("得到结果", || desk.queued());
        desk.disable_keyboard();
        desk.store().allow_editing_later();
        desk.store().grant();
        assert_eq!(desk.text(0), "");
        assert!(!desk.has_text_to_write());
        desk.pump();
        assert_eq!(desk.text(0), "");
        assert!(!desk.is_composing());
    }
}

#[test]
fn disabling_the_keyboard_while_a_terminated_composition_is_finished_drops_the_result() {
    let desk = Rc::new(Desk::new());
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("i ");
    desk.wait_for("得到结果", || desk.pending_edit().0 == 1);
    desk.store().on_next_read({
        let desk = Rc::downgrade(&desk);
        move || desk.upgrade().unwrap().disable_keyboard()
    });
    desk.store().allow_editing_later();
    let services: ITfContextOwnerCompositionServices = desk.documents[0].context.cast().unwrap();
    unsafe { services.TerminateComposition(None) }.unwrap();
    desk.pump();
    assert_eq!(desk.text(0), "n");
    assert!(!desk.is_composing());
}

#[test]
fn disabling_the_keyboard_while_the_scope_is_read_drops_the_preedit() {
    let desk = Rc::new(Desk::new());
    desk.store().set_private(true);
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni c");
    desk.wait_for("得到结果", || desk.pending_edit() == (1, "c".into()));
    let state = desk.service.focused_state().unwrap().unwrap();
    let is_disabled = Rc::new(Cell::new(false));
    let starts = Rc::new(Cell::new(0));
    // 正文上屏后，为 preedit 新建 composition 时输入框改变，随后须重新查询
    *desk.store().on_start.borrow_mut() = Some(Box::new({
        let desk = Rc::downgrade(&desk);
        let is_disabled = is_disabled.clone();
        move || {
            starts.set(starts.get() + 1);
            if starts.get() == 2 {
                state.secure_field_changed();
                let disables = {
                    let desk = desk.clone();
                    let is_disabled = is_disabled.clone();
                    move || {
                        desk.upgrade().unwrap().disable_keyboard();
                        is_disabled.set(true);
                    }
                };
                *desk.upgrade().unwrap().store().on_scope.borrow_mut() = Some(Box::new(disables));
            }
        }
    }));
    desk.store().allow_editing_later();
    desk.store().grant();
    assert!(is_disabled.get());
    desk.pump();
    assert_eq!(desk.text(0), "NI");
    assert!(!desk.is_composing());
    desk.store().on_start.take();
}

#[test]
fn a_commit_dropped_for_a_password_field_keeps_the_selection() {
    let desk = Desk::new();
    desk.store().type_natively("original");
    desk.store().select_all();
    desk.pump();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.pending_edit() == (1, String::new()));
    let state = desk.service.focused_state().unwrap().unwrap();
    // `StartComposition` 之后依次为取走正文前和写入前的检查
    let checks = Rc::new(Cell::new(None));
    *desk.store().on_start.borrow_mut() = Some(Box::new({
        let checks = checks.clone();
        move || checks.set(Some(0))
    }));
    on_compartment_read({
        let checks = checks.clone();
        let store = desk.documents[0].store.clone();
        move |guid| {
            if *guid == GUID_COMPARTMENT_KEYBOARD_DISABLED
                && let Some(count) = checks.get()
            {
                checks.set(Some(count + 1));
                if count == 1 {
                    store.set_password(true);
                    state.secure_field_changed();
                }
            }
            Ok(())
        }
    });
    desk.store().allow_editing_later();
    desk.store().grant();
    trace::ON_COMPARTMENT_READ.take();
    desk.store().on_start.take();
    assert!(checks.get() >= Some(2));
    assert_eq!(desk.text(0), "original");
    assert_eq!(desk.store().selection(), (0, 8));
    desk.pump();
    assert!(!desk.is_composing());
    assert_eq!(desk.store().selection(), (0, 8));
}

/// 宿主截短 preedit 后光标不能越过其末尾，否则会被当作用户移动了光标而中断组字。
#[test]
fn a_shortened_preedit_keeps_the_caret_inside() {
    let desk = Desk::new();
    desk.store().fill("ab", "", "cd", false);
    desk.pump();
    desk.store().text_limit.set(2);
    desk.type_keys("nih");
    desk.wait_for("处理完按键", || {
        desk.server.keys() == 6 && !desk.has_text_to_write()
    });
    assert_eq!(desk.text(0), "abnicd");
    assert_eq!(desk.store().selection(), (4, 4));
    assert!(desk.is_composing());
    desk.store().text_limit.set(usize::MAX);
    desk.press(SPACE);
    desk.wait_for_text(0, "abNIHcd");
}

#[test]
fn a_selection_changed_by_ending_a_commit_does_not_move_the_following_preedit() {
    // 依次为文首、上屏前的文字、全文和文末
    for (start, end) in [(0, 0), (0, 2), (0, 5), (5, 5)] {
        let desk = Desk::new();
        desk.store().fill("ab", "", "cd", false);
        desk.pump();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys("n i");
        desk.wait_for("正文与下一段 preedit", || {
            desk.pending_edit() == (1, "i".into())
        });
        let store = desk.documents[0].store.clone();
        *desk.store().on_end.borrow_mut() = Some(Box::new(move || store.select(start, end)));
        desk.store().set_editing(Editing::Allowed);
        assert!(desk.store().on_end.borrow().is_none());
        assert_eq!(desk.text(0), "abNicd");
        desk.press(SPACE);
        desk.wait_for_text(0, "abNIcd");
    }
}

#[test]
fn a_refused_preedit_never_replaces_the_text_selected_by_the_host() {
    for (moves_selection, refuses_selection, expected) in [
        (true, false, "abNicd"),
        (true, true, "abNcd"),
        // 选区本来就在正文之后
        (false, true, "abNicd"),
    ] {
        let desk = Desk::new();
        desk.store().fill("ab", "", "cd", false);
        desk.pump();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys("n i");
        desk.wait_for("正文与下一段 preedit", || {
            desk.pending_edit() == (1, "i".into())
        });
        let store = desk.documents[0].store.clone();
        *desk.store().on_end.borrow_mut() = Some(Box::new(move || {
            if moves_selection {
                store.select(0, 2);
            }
            store.start_refusals.set(1);
            store.refuse_selection(refuses_selection.into());
        }));
        desk.store().set_editing(Editing::Allowed);
        assert_eq!(desk.store().start_refusals.get(), 0);
        desk.wait_for("写完", || !desk.has_text_to_write());
        desk.pump();
        assert_eq!(desk.text(0), expected);
    }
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
    let id = desk
        .service
        .registration
        .try_lock()
        .unwrap()
        .client_id
        .take();
    desk.service
        .request_caret(&state, &desk.service.to_interface())
        .unwrap();
    desk.service.registration.try_lock().unwrap().client_id = id;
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
fn a_field_turning_into_a_password_field_after_a_commit_cancels_the_following_preedit() {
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
    let state = desk.service.focused_state().unwrap().unwrap();
    let starts = Rc::new(Cell::new(0));
    *desk.store().on_start.borrow_mut() = Some(Box::new({
        let store = desk.documents[0].store.clone();
        let starts = starts.clone();
        move || {
            starts.set(starts.get() + 1);
            if starts.get() == 2 {
                store.set_password(true);
                state.secure_field_changed();
            }
        }
    }));
    desk.store().allow_editing_later();
    desk.store().grant();
    assert_eq!(starts.get(), 2);
    desk.wait_for("结束组字", || !desk.is_composing());
    assert_eq!(desk.text(0), "A");
    assert!(!desk.has_text_to_write());
    desk.store().on_start.take();
}

#[test]
fn text_expiring_while_a_key_is_checked_is_still_written() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni ");
    desk.wait_for("得到结果", || desk.queued() && desk.server.keys() == 6);
    std::thread::sleep(OUTPUT_TIMEOUT.saturating_sub(Duration::from_millis(200)));
    on_compartment_read(|guid| {
        if *guid == GUID_COMPARTMENT_KEYBOARD_DISABLED {
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    });
    desk.store().allow_editing_later();
    assert!(desk.key_down_callback(b'H'.into(), true));
    trace::ON_COMPARTMENT_READ.take();
    desk.wait_for_text(0, "NIh");
    assert_eq!(desk.server.keys(), 7);
}

/// 对应 `WeaselIpc!NoSendAfterRefusal`：检查 Enter 期间更新窗口重入并丢弃了被拒绝的正文，这次 Enter 也不能放行。
#[test]
fn enter_is_eaten_when_the_text_is_dropped_while_it_is_checked() {
    // 分别在最先调用的 `GetStatus`，以及正文写入被拒后的第二次检查时重入
    for is_first in [true, false] {
        let desk = Rc::new(Desk::new());
        desk.type_keys("ni");
        desk.wait_for_text(0, "ni");
        desk.store().set_editing(Editing::Refused);
        desk.type_keys(" ");
        desk.wait_for("得到结果", || desk.pending_edit().0 == 1);
        std::thread::sleep(OUTPUT_TIMEOUT);
        let is_reentered = Rc::new(Cell::new(false));
        let reenter = {
            let desk = Rc::downgrade(&desk);
            let is_reentered = is_reentered.clone();
            move || {
                let desk = desk.upgrade().unwrap();
                assert_eq!(desk.pending_edit().0, 1);
                desk.service.receive(&desk.service.to_interface()).unwrap();
                assert_eq!(desk.pending_edit().0, 0);
                is_reentered.set(true);
            }
        };
        if is_first {
            *desk.store().on_status.borrow_mut() = Some(Box::new(reenter));
        } else {
            let checks = Cell::new(0);
            on_compartment_read(move |guid| {
                if *guid == GUID_COMPARTMENT_KEYBOARD_DISABLED {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        reenter();
                    }
                }
                Ok(())
            });
        }
        assert!(desk.key_event(ENTER, false, 0));
        assert!(is_reentered.get());
        desk.key_event(ENTER, true, 0);
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for("处理完输出", || {
            desk.service.session.try_lock().unwrap().is_settled()
        });
        // 拦下的 Enter 之后也不能补发
        assert!(!desk.text(0).contains('\n'));
        desk.press(ENTER);
        assert!(desk.text(0).ends_with('\n'));
    }
}

#[test]
fn a_letter_survives_giving_up_while_it_is_checked() {
    for is_disabled in [true, false] {
        let desk = Rc::new(Desk::new());
        desk.type_keys("n");
        desk.wait_for_text(0, "n");
        desk.wait_for("处理完按键", || {
            desk.service.session.try_lock().unwrap().is_settled()
        });
        desk.server.set_hangs(true);
        desk.key_event(b'I'.into(), false, 0);
        std::thread::sleep(GIVE_UP);
        let is_reentered = Rc::new(Cell::new(false));
        on_compartment_read({
            let desk = Rc::downgrade(&desk);
            let is_reentered = is_reentered.clone();
            move |guid| {
                if *guid == GUID_COMPARTMENT_KEYBOARD_DISABLED && !is_reentered.replace(true) {
                    let desk = desk.upgrade().unwrap();
                    if is_disabled {
                        desk.disable_keyboard();
                    }
                    assert!(desk.service.session.try_lock().unwrap().is_overdue());
                    desk.service.receive(&desk.service.to_interface()).unwrap();
                }
                Ok(())
            }
        });
        let is_eaten = desk.key_event(b'A'.into(), false, 0);
        assert!(is_reentered.get());
        if is_disabled {
            assert!(!is_eaten);
        } else {
            desk.wait_for_text(0, "nia");
        }
    }
}

/// 焦点通知到达前就收到新输入框的空格，原输入框放弃等待时不能把它当作自己的选词键。
#[test]
fn a_key_for_another_field_is_not_taken_by_the_previous_composition() {
    let mut desk = Desk::new();
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    desk.wait_for("处理完按键", || {
        desk.service.session.try_lock().unwrap().is_settled()
    });
    desk.server.set_hangs(true);
    desk.key_event(b'I'.into(), false, 0);
    std::thread::sleep(GIVE_UP);
    desk.focused = 1;
    desk.focus_document();
    let is_reentered = Rc::new(Cell::new(false));
    *desk.store().on_status.borrow_mut() = Some(Box::new({
        let service = desk.service.clone();
        let is_reentered = is_reentered.clone();
        move || {
            assert!(service.session.try_lock().unwrap().is_overdue());
            service.receive(&service.to_interface()).unwrap();
            is_reentered.set(true);
        }
    }));
    desk.key_event(SPACE, false, 0);
    assert!(is_reentered.get());
    desk.wait_for_text(1, " ");
    desk.wait_for_text(0, "ni");
}

/// 补发的 Enter 迟迟未回流而到期时，排在其后的正文仍须尝试写入，不能随之丢弃。
#[test]
fn text_behind_an_expired_key_is_still_written() {
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    desk.type_keys("ni \na ");
    desk.wait_for("正文、Enter、正文", || desk.pending_edit().0 == 3);
    desk.store().allow_editing_later();
    desk.store().grant();
    desk.dispatch_messages();
    assert!(!system::take_sent().is_empty());
    assert_eq!(desk.text(0), "NI");
    std::thread::sleep(OUTPUT_TIMEOUT);
    assert!(desk.key_down_callback(b'H'.into(), true));
    desk.wait_for_text(0, "NIAh");
}

#[test]
fn a_focus_change_during_another_one_wins() {
    for (reentered, returns) in [(0, false), (0, true), (1, false), (1, true)] {
        let mut desk = Desk::new();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys("n");
        desk.wait_for("得到结果", || desk.has_text_to_write());
        desk.store().allow_editing_later();
        let is_reentered = Rc::new(Cell::new(false));
        desk.documents[reentered].store.on_next_read({
            let events: ITfThreadMgrEventSink = desk.service.to_interface();
            let is_reentered = is_reentered.clone();
            let first = returns.then(|| desk.documents[0].manager.clone());
            move || {
                unsafe { events.OnSetFocus(first.as_ref(), None) }.unwrap();
                is_reentered.set(true);
            }
        });
        desk.focus_at_once(1);
        assert!(is_reentered.get());
        let expected = returns.then(|| desk.documents[0].context.clone());
        desk.wait_for("最后通知的焦点", || {
            let focused = desk.service.focused_state().unwrap();
            focused.map(|state| state.context.clone()) == expected
        });
        assert_eq!(
            desk.service.session.try_lock().unwrap().is_focused(),
            returns
        );
    }
}

#[test]
fn a_key_from_before_the_focus_returned_stays_with_the_host() {
    let desk = Desk::new();
    let state = desk.service.focused_state().unwrap().unwrap();
    let is_reentered = Rc::new(Cell::new(false));
    *desk.store().on_status.borrow_mut() = Some(Box::new({
        let events: ITfThreadMgrEventSink = desk.service.to_interface();
        let is_reentered = is_reentered.clone();
        let [first, second] = [0, 1].map(|index| desk.documents[index].manager.clone());
        move || {
            unsafe { events.OnSetFocus(&second, &first) }.unwrap();
            unsafe { events.OnSetFocus(&first, &second) }.unwrap();
            is_reentered.set(true);
        }
    }));
    assert!(!desk.key_down_callback(b'N'.into(), true));
    assert!(is_reentered.get());
    assert!(desk.service.is_focused(&state).unwrap());
    desk.pump();
    assert_eq!(desk.server.keys(), 0);
}

/// 对应 `TsfKeys.tla` 的 `OneDispatch`：预检时的写入使焦点改变后，正式回调不能再处理一次。
#[test]
fn a_key_moving_the_focus_in_the_test_is_processed_once() {
    for confirmed in 0..2 {
        let mut desk = Desk::new();
        desk.type_keys("ni");
        desk.wait_for_text(0, "ni");
        desk.wait_for("处理完按键", || {
            desk.service.session.try_lock().unwrap().is_settled()
        });
        let keys = desk.server.keys();
        desk.store().on_next_selection({
            let events: ITfThreadMgrEventSink = desk.service.to_interface();
            let to = desk.documents[1].manager.clone();
            move || unsafe { events.OnSetFocus(&to, None) }.unwrap()
        });
        assert!(desk.key_down_callback(SPACE, true));
        desk.focused = confirmed;
        assert!(desk.key_down_callback(SPACE, false));
        let focused = desk.service.focused_state().unwrap().unwrap();
        assert_eq!(focused.context, desk.documents[1].context);
        desk.pump();
        assert_eq!(desk.server.keys(), keys + 1);
        assert_eq!(desk.text(0), "NI");
        assert_eq!(desk.text(1), "");
    }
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
            let registration = service.registration.try_lock().unwrap();
            released.set(Some(
                registration.thread_mgr.is_none() && registration.language_bar.is_none(),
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

#[implement(ITfCompartmentEventSink, Agile = false)]
struct ReenterOnChange(Cell<Option<Box<dyn FnOnce()>>>);

impl ITfCompartmentEventSink_Impl for ReenterOnChange_Impl {
    fn OnChange(&self, _: *const GUID) -> windows_core::Result<()> {
        if let Some(reenter) = self.0.take() {
            reenter();
        }
        Ok(())
    }
}

fn on_compartment_read(action: impl Fn(&GUID) -> windows_core::Result<()> + 'static) {
    trace::ON_COMPARTMENT_READ.set(Some(Rc::new(action)));
}

#[test]
fn deactivating_while_writing_the_mode_drops_the_last_manager_reference() {
    let desk = Desk::new();
    let released = Rc::new(Cell::new(None));
    let sink: ITfCompartmentEventSink = ReenterOnChange(Cell::new(Some(Box::new({
        let service = desk.service.clone();
        let processor = desk.processor.clone();
        let released = released.clone();
        move || {
            let manager = {
                let registration = service.registration.try_lock().unwrap();
                Rc::downgrade(registration.thread_mgr.as_ref().unwrap())
            };
            unsafe { processor.Deactivate() }.unwrap();
            released.set(Some(manager.strong_count() == 0));
        }
    }))))
    .into();
    let source: ITfSource = desk.compartment(&GUID_WEASEL_INPUT_MODE).cast().unwrap();
    let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, &sink) }.unwrap();
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Ascii);
    desk.wait_for("写入时停用", || released.get().is_some());
    assert_eq!(released.get(), Some(true));
    unsafe { source.UnadviseSink(cookie) }.unwrap();
}

#[test]
fn deactivating_during_activation_fails_the_activation() {
    let desk = Desk::new();
    unsafe { desk.processor.Deactivate() }.unwrap();
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
    let processor = desk.processor.clone();
    let sink: ITfCompartmentEventSink = ReenterOnChange(Cell::new(Some(Box::new(move || {
        unsafe { processor.Deactivate() }.unwrap();
    }))))
    .into();
    let source: ITfSource = desk
        .compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE)
        .cast()
        .unwrap();
    let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, &sink) }.unwrap();
    let activate = || unsafe { desk.processor.Activate(&desk.thread_mgr, desk.tip()) }.ok();
    assert!(activate().is_err());
    assert!(!desk.service.activated.load(Ordering::Acquire));
    let is_released = || {
        let registration = desk.service.registration.try_lock().unwrap();
        registration.thread_mgr.is_none() && registration.mode_cookies.is_empty()
    };
    assert!(is_released());
    unsafe { source.UnadviseSink(cookie) }.unwrap();
    activate().unwrap();
    assert!(!is_released());
}

#[test]
fn activating_during_deactivation_is_rejected() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for("候选", || host.candidates() == ["N"]);
    let activated = Rc::new(Cell::new(None));
    host.on_next_end({
        let processor = desk.processor.clone();
        let thread_mgr = desk.thread_mgr.clone();
        let tip = desk.tip();
        let activated = activated.clone();
        move || {
            activated.set(Some(
                unsafe { processor.Activate(&thread_mgr, tip) }.is_ok(),
            ))
        }
    });
    unsafe { desk.processor.Deactivate() }.unwrap();
    assert_eq!(activated.get(), Some(false));
    assert!(!desk.service.activated.load(Ordering::Acquire));
    let registration = desk.service.registration.try_lock().unwrap();
    assert!(registration.thread_mgr.is_none());
}

#[test]
fn a_busy_service_still_releases_the_thread_manager_at_once() {
    let desk = Desk::new();
    let service = &desk.service;
    let busy = service.tested_key.try_lock().unwrap();
    unsafe { desk.processor.Deactivate() }.unwrap();
    {
        let registration = service.registration.try_lock().unwrap();
        assert!(registration.thread_mgr.is_none());
        assert!(registration.language_bar.is_none());
        assert!(registration.sink_cookies.is_empty());
        assert!(registration.mode_cookies.is_empty());
    }
    assert!(service.teardown_pending.load(Ordering::Acquire));
    drop(busy);
    desk.wait_for("完成清理", || {
        !service.teardown_pending.load(Ordering::Acquire)
    });
}

#[test]
fn sessions_kept_by_the_host_are_bounded() {
    let desk = Desk::new();
    let live = &desk.service.live_sessions;
    desk.wait_for("释放会话", || live.load(Ordering::Acquire) == 0);
    for purpose in [
        Purpose::Auxiliary,
        Purpose::Layout,
        Purpose::Write,
        Purpose::Urgent,
    ] {
        let kept: Vec<_> = std::iter::from_fn(|| Permit::acquire(live, purpose)).collect();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys("n");
        desk.wait_for("得到结果", || desk.has_text_to_write());
        assert!(live.load(Ordering::Acquire) <= Purpose::Urgent.limit());
        desk.store().set_editing(Editing::Allowed);
        drop(kept);
        desk.wait_for("写入", || desk.is_composing());
        desk.type_keys(" ");
        desk.wait_for("上屏", || !desk.is_composing());
    }
    desk.wait_for_text(0, "NNNN");
    desk.wait_for("释放会话", || live.load(Ordering::Acquire) == 0);
}

#[test]
fn a_list_that_cannot_be_registered_stays_hidden() {
    let desk = Desk::new();
    desk.server.set_draws_preedit(true);
    let host = UiHost::attach(&desk.thread_mgr);
    let live = &desk.service.live_sessions;
    let kept: Vec<_> = std::iter::from_fn(|| Permit::acquire(live, Purpose::Auxiliary)).collect();
    desk.type_keys("n");
    desk.wait_for_text(0, "n");
    assert_eq!(host.lifecycle().active.get(), None);
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    assert_eq!(desk.server.located(), 0);
    drop(kept);
    desk.type_keys("i");
    desk.wait_for("候选", || host.candidates() == ["NI"]);
}

#[test]
fn uiless_activation_suppresses_only_the_external_mode_indicator() {
    for flags in [0, TF_TMF_UIELEMENTENABLEDONLY as u32] {
        let desk = Desk::activate_with_flags(Server::start(), flags);
        desk.wait_for("会话", || desk.mode().is_some());
        let host = UiHost::attach(&desk.thread_mgr);
        let state = desk.service.focused_state().unwrap().unwrap();
        desk.service
            .request_mode_indicator_layout(&state, 1)
            .unwrap();
        if flags == 0 {
            desk.wait_for("模式提示位置", || desk.server.located() != 0);
        } else {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(50) {
                desk.pump();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(desk.server.located(), 0);
        }
        desk.type_keys("ni");
        desk.wait_for("候选", || host.candidates() == ["NI"]);
        desk.type_keys(" ");
        desk.wait_for_text(0, "NI");
    }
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
    let updates = host.updates();
    host.show(false);
    desk.wait_for("通知宿主", || host.updates() > updates);
    desk.wait_for_text(0, "n");
    desk.wait_for("清空位置", || !desk.server.has_anchor());
    desk.type_keys(" ");
    desk.wait_for_text(0, "N");
}

/// 模拟 Renderer 停止续租，恢复后重新呈现同一列表。
#[test]
fn visibility_expires_without_renderer_reports() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    desk.type_keys("n");
    desk.wait_for("首次候选", || host.candidates() == ["N"]);
    host.show(true);
    desk.wait_for("首次呈现", || host.shown() == Some(true));
    // 模拟 Server 只在收到 Layout 时回报，期间不泵宿主消息。
    std::thread::sleep(Duration::from_millis(
        weasel_common::input::CANDIDATE_LEASE_MS.into(),
    ));
    assert_eq!(host.shown(), Some(false));
    assert!(desk.server.has_anchor());
    desk.type_keys("i");
    desk.wait_for("恢复呈现", || host.shown() == Some(true));
    desk.press(SPACE);
    desk.wait_for_text(0, "NI");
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
    let processor = desk.processor.clone();
    host.on_next_begin(move || unsafe { processor.Deactivate() }.unwrap());
    desk.key_down_callback(b'N'.into(), true);
    desk.wait_for("停用", || !desk.service.activated.load(Ordering::Acquire));
    desk.pump();
    assert!(
        desk.service
            .registration
            .try_lock()
            .unwrap()
            .candidate_list
            .is_none()
    );
    assert!(host.candidates().is_empty());
}

#[test]
fn switching_focus_while_the_list_begins_leaves_no_list() {
    let desk = Desk::new();
    let host = UiHost::attach(&desk.thread_mgr);
    let events: ITfThreadMgrEventSink = desk.service.to_interface();
    let from = desk.documents[0].manager.clone();
    let to = desk.documents[1].manager.clone();
    let is_switched = Rc::new(Cell::new(false));
    host.on_next_begin({
        let is_switched = is_switched.clone();
        move || {
            let _ = unsafe { events.OnSetFocus(&to, &from) };
            is_switched.set(true);
        }
    });
    desk.key_down_callback(b'N'.into(), true);
    desk.wait_for("切换焦点", || is_switched.get());
    desk.pump();
    assert_eq!(host.updates(), 0);
    assert_eq!(host.lifecycle().active.get(), None);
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
    desk.wait_for("公布 Native 模式", || host_mode() == Mode::Native);
    desk.press(VK_SHIFT as u16);
    desk.wait_for("公布英文", || host_mode() == Mode::Ascii);

    desk.set_compartment(&CONVERSION, NATIVE);
    desk.wait_for("宿主切换到 Native 模式", || {
        desk.mode() == Some(Mode::Native)
    });
    desk.set_compartment(&OPEN, 0);
    desk.wait_for("宿主关闭键盘", || desk.mode() == Some(Mode::Ascii));
    desk.set_compartment(&OPEN, 1);
    desk.wait_for("宿主打开键盘", || desk.mode() == Some(Mode::Native));

    // 首次修改尚未被 Server 确认时立刻改回，最终应以最后一次为准
    desk.set_compartment(&OPEN, 0);
    desk.set_compartment(&OPEN, 1);
    std::thread::sleep(Duration::from_millis(50));
    desk.pump();
    assert_eq!(desk.mode(), Some(Mode::Native));
    assert_eq!(host_mode(), Mode::Native);
}

#[test]
fn a_mode_changed_by_the_host_while_it_is_written_wins() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
    // 分别从关闭键盘和清除转换标志的英文状态开始，宿主在写入其中一个时修改另一个
    for (written, changed) in [(OPEN, CONVERSION), (CONVERSION, OPEN)] {
        let desk = Rc::new(Desk::new());
        desk.set_compartment(&CONVERSION, TF_CONVERSIONMODE_NATIVE);
        desk.wait_for("Native 模式", || desk.mode() == Some(Mode::Native));
        desk.set_compartment(&written, 0);
        desk.wait_for("宿主切换到英文", || {
            let session = desk.service.session.try_lock().unwrap();
            session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
        });
        desk.pump();
        let is_changed = Rc::new(Cell::new(false));
        let sink: ITfCompartmentEventSink = ReenterOnChange(Cell::new(Some(Box::new({
            let desk = Rc::downgrade(&desk);
            let is_changed = is_changed.clone();
            move || {
                desk.upgrade().unwrap().set_compartment(&changed, 0);
                is_changed.set(true);
            }
        }))))
        .into();
        let source: ITfSource = desk.compartment(&written).cast().unwrap();
        let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, &sink) }.unwrap();
        desk.service
            .session
            .try_lock()
            .unwrap()
            .set_mode(Mode::Native);
        desk.wait_for("写入时宿主切换到英文", || is_changed.get());
        desk.wait_for("跟随宿主", || desk.mode() == Some(Mode::Ascii));
        assert_eq!(desk.compartment_value(&changed), 0);
        unsafe { source.UnadviseSink(cookie) }.unwrap();
    }
}

#[test]
fn a_switch_awaiting_the_server_does_not_reopen_the_keyboard() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
    let desk = Desk::new();
    desk.wait_for("写入宿主", || {
        desk.compartment_value(&CONVERSION) == TF_CONVERSIONMODE_NATIVE
    });
    desk.pump();
    desk.server.set_hangs(true);
    desk.set_compartment(&OPEN, 0);
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Ascii);
    desk.key_down_callback(VK_CONTROL as u16, true);
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 0);
    desk.server.set_hangs(false);
    desk.wait_for("切换到英文", || {
        let session = desk.service.session.try_lock().unwrap();
        session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
    });
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 0);
    assert_eq!(
        desk.compartment_value(&CONVERSION),
        TF_CONVERSIONMODE_NATIVE
    );
}

/// 已取消的切换仍可能得到回复；session 恰好已是目标模式时，也要等 Server 确认最后的请求。
#[test]
fn a_reply_to_a_cancelled_switch_does_not_reopen_the_keyboard() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    let desk = Desk::new();
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, 0);
    let is_ascii = || {
        let session = desk.service.session.try_lock().unwrap();
        session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
    };
    desk.wait_for("英文模式", is_ascii);
    desk.pump();
    desk.server.set_hangs(true);
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Native);
    desk.set_compartment(&OPEN, 0);
    // Server 未回复，放行 Enter 时取消此前的请求
    assert!(!desk.key_event(ENTER, false, 0));
    desk.key_event(ENTER, true, 0);
    desk.pump();
    desk.server.pause_after_mode();
    desk.server.set_hangs(false);
    desk.wait_for("回复已取消的请求", || {
        desk.mode() == Some(Mode::Native)
    });
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 0);
    desk.server.set_hangs(false);
    desk.wait_for("切换到英文", is_ascii);
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 0);
}

/// 放行 Enter 取消了宿主的切换，但 Server 仍会按序执行，不能重发覆盖随后的 Shift。
#[test]
fn a_cancelled_switch_does_not_override_a_later_shift() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    let desk = Desk::new();
    desk.wait_for("写入宿主", || {
        let conversion = &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
        desk.compartment_value(conversion) == TF_CONVERSIONMODE_NATIVE
    });
    desk.pump();
    desk.server.set_hangs(true);
    desk.set_compartment(&OPEN, 0);
    desk.set_compartment(&OPEN, 1);
    for released in [false, true] {
        desk.key_event(VK_SHIFT as u16, released, 0);
    }
    assert!(!desk.key_event(ENTER, false, 0));
    desk.key_event(ENTER, true, 0);
    desk.pump();
    desk.server.set_hangs(false);
    desk.wait_for("处理完切换", || {
        let session = desk.service.session.try_lock().unwrap();
        session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
    });
    std::thread::sleep(FAST_WAIT);
    desk.pump();
    assert_eq!(desk.mode(), Some(Mode::Ascii));
}

#[test]
fn a_cancelled_switch_lost_with_the_server_is_requested_again() {
    let desk = Desk::new();
    desk.pump();
    desk.server.set_hangs(true);
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
    assert!(!desk.key_event(ENTER, false, 0));
    desk.key_event(ENTER, true, 0);
    desk.server.restart();
    desk.server.set_hangs(false);
    desk.wait_for("切换到英文", || {
        desk.settled_mode() == Some(Mode::Ascii)
    });
}

/// 对应 `WeaselIpc!CancelledKept`：Server 执行已取消的切换前断线，恢复 session 后它仍先于后来的字母生效。
#[test]
fn a_cancelled_switch_keeps_its_place_after_reconnecting() {
    let desk = Desk::new();
    desk.pump();
    desk.server.set_hangs(true);
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
    desk.type_keys("\na");
    desk.server.drop_connection();
    desk.server.set_hangs(false);
    desk.wait_for_text(0, "\na");
    desk.wait_for("切换到英文", || {
        desk.settled_mode() == Some(Mode::Ascii)
    });
    // 若字母先于切换处理，会留在组字中，被空格转成大写
    desk.type_keys(" ");
    desk.wait_for_text(0, "\na ");
}

/// Server 执行了切换和随后的 Shift，但回复随断线丢失，恢复 session 后不能重发覆盖 Shift。
#[test]
fn a_switch_whose_reply_was_lost_is_not_requested_again() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    let desk = Desk::new();
    desk.wait_for("写入宿主", || {
        let conversion = &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
        desk.compartment_value(conversion) == TF_CONVERSIONMODE_NATIVE
    });
    desk.pump();
    desk.server.mute();
    let keys = desk.server.keys();
    desk.set_compartment(&OPEN, 0);
    desk.set_compartment(&OPEN, 1);
    for released in [false, true] {
        desk.key_event(VK_SHIFT as u16, released, 0);
    }
    assert!(!desk.key_event(ENTER, false, 0));
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.server.keys() < keys + 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(desk.server.keys(), keys + 3);
    desk.server.drop_connection();
    desk.wait_for("切换到英文", || {
        desk.settled_mode() == Some(Mode::Ascii)
    });
    std::thread::sleep(FAST_WAIT);
    desk.pump();
    assert_eq!(desk.settled_mode(), Some(Mode::Ascii));
}

/// Shift 尚未得到回复时宿主关闭键盘，不能因 session 恰好仍为英文而忽略，否则 Shift 生效后会重新打开键盘。
#[test]
fn the_host_closing_the_keyboard_after_a_pending_shift_wins() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    let desk = Desk::new();
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, 0);
    desk.wait_for("英文模式", || desk.settled_mode() == Some(Mode::Ascii));
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 1);
    desk.server.set_hangs(true);
    for released in [false, true] {
        desk.key_event(VK_SHIFT as u16, released, 0);
    }
    desk.set_compartment(&OPEN, 0);
    let keys = desk.server.keys();
    desk.server.set_hangs(false);
    desk.wait_for("处理完 Shift", || {
        desk.server.keys() >= keys + 2 && desk.settled_mode() == Some(Mode::Ascii)
    });
    std::thread::sleep(FAST_WAIT);
    desk.pump();
    assert_eq!(desk.compartment_value(&OPEN), 0);
    assert_eq!(desk.settled_mode(), Some(Mode::Ascii));
}

#[test]
fn a_mode_that_could_not_be_written_is_written_later() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
    let desk = Desk::new();
    desk.set_compartment(&CONVERSION, 0);
    desk.set_compartment(&OPEN, 0);
    desk.wait_for("宿主关闭键盘", || {
        let session = desk.service.session.try_lock().unwrap();
        session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
    });
    desk.pump();
    // 第一次读取用于得知宿主当前的模式，第二次是写入后的核对
    let reads = Rc::new(Cell::new(0));
    on_compartment_read({
        let reads = reads.clone();
        move |guid| {
            if *guid == CONVERSION {
                reads.set(reads.get() + 1);
                if reads.get() == 2 {
                    return Err(windows_core::Error::from_hresult(E_FAIL));
                }
            }
            Ok(())
        }
    });
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Native);
    desk.wait_for("写入失败", || reads.get() >= 2);
    desk.key_down_callback(VK_CONTROL as u16, true);
    desk.wait_for("重新写入", || desk.compartment_value(&OPEN) == 1);
    assert_eq!(desk.mode(), Some(Mode::Native));
}

#[test]
fn closing_the_keyboard_is_noticed_even_if_the_conversion_cannot_be_read() {
    let desk = Desk::new();
    desk.wait_for("Native 模式", || desk.mode() == Some(Mode::Native));
    desk.pump();
    on_compartment_read(|guid| {
        if *guid == GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION {
            return Err(windows_core::Error::from_hresult(E_FAIL));
        }
        Ok(())
    });
    desk.set_compartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 0);
    desk.wait_for("跟随宿主", || desk.mode() == Some(Mode::Ascii));
}

#[test]
fn a_keyboard_closed_while_the_mode_is_written_stays_closed_after_a_failed_read() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
    let desk = Rc::new(Desk::new());
    desk.wait_for("Native 模式", || desk.mode() == Some(Mode::Native));
    desk.set_compartment(&CONVERSION, 0);
    desk.wait_for("宿主切换到英文", || {
        let session = desk.service.session.try_lock().unwrap();
        session.mode() == Some(Mode::Ascii) && !session.is_switching_mode()
    });
    desk.pump();
    let failures = Rc::new(Cell::new(0));
    let sink: ITfCompartmentEventSink = ReenterOnChange(Cell::new(Some(Box::new({
        let desk = Rc::downgrade(&desk);
        let failures = failures.clone();
        move || {
            desk.upgrade().unwrap().set_compartment(&OPEN, 0);
            on_compartment_read(move |_| {
                if failures.replace(failures.get() + 1) == 0 {
                    return Err(windows_core::Error::from_hresult(E_FAIL));
                }
                Ok(())
            });
        }
    }))))
    .into();
    let source: ITfSource = desk.compartment(&CONVERSION).cast().unwrap();
    let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, &sink) }.unwrap();
    desk.service
        .session
        .try_lock()
        .unwrap()
        .set_mode(Mode::Native);
    desk.wait_for("读回失败", || failures.get() >= 1);
    desk.key_down_callback(VK_CONTROL as u16, true);
    desk.wait_for("跟随宿主", || desk.mode() == Some(Mode::Ascii));
    assert_eq!(desk.compartment_value(&OPEN), 0);
    unsafe { source.UnadviseSink(cookie) }.unwrap();
}

#[test]
fn the_host_mode_is_followed_even_if_it_could_not_be_read_on_activation() {
    const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
    let desk = Desk::new();
    unsafe { desk.processor.Deactivate() }.unwrap();
    on_compartment_read(|guid| {
        if *guid == OPEN {
            return Err(windows_core::Error::from_hresult(E_FAIL));
        }
        Ok(())
    });
    unsafe { desk.processor.Activate(&desk.thread_mgr, desk.tip()) }.unwrap();
    trace::ON_COMPARTMENT_READ.take();
    desk.wait_for("会话", || desk.mode() == Some(Mode::Native));
    desk.pump();
    desk.set_compartment(&OPEN, 0);
    desk.wait_for("跟随宿主", || desk.mode() == Some(Mode::Ascii));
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
        desk.wait_for("宿主打开键盘", || desk.mode() == Some(Mode::Native));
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
