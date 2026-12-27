//! 面向 TSF 规约与产品契约的端到端性质测试（PBT）。
//!
//! 通过真实 COM/TSF 回调驱动 `TextService`，以宿主文档、UILess 宿主与模拟 Server 观察到的外部结果作为断言依据。
use super::super::trace;
use super::*;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Field {
    Normal,
    Private,
    Password,
    Refused,
}

/// 选区及其两侧的文字。
#[derive(Clone, Debug)]
struct Surroundings {
    before: String,
    selected: String,
    after: String,
    is_reversed: bool,
}

impl Surroundings {
    fn with(&self, text: &str) -> String {
        [&self.before, text, &self.after].concat()
    }
}

/// 至少含 `least` 段文字，包括换行、合成字符和代理对。
fn passage(least: usize) -> impl Strategy<Value = String> {
    let pieces = vec![
        "中文",
        "ab",
        " ",
        "\r\n",
        "e\u{301}",
        "😀",
        "👨\u{200d}👩",
        "𠀀",
    ];
    prop::collection::vec(prop::sample::select(pieces), least..4).prop_map(|pieces| pieces.concat())
}

fn surroundings(least: usize) -> impl Strategy<Value = Surroundings> {
    let texts = (passage(least), passage(0), passage(least));
    (texts, any::<bool>()).prop_map(|((before, selected, after), is_reversed)| Surroundings {
        is_reversed: is_reversed && !selected.is_empty(),
        before,
        selected,
        after,
    })
}

#[derive(Clone, Copy, Debug)]
enum Finish {
    Commit,
    Focus,
    Terminate,
    Deactivate,
}

impl Desk {
    fn fill(&self, surroundings: &Surroundings) {
        let Surroundings {
            before,
            selected,
            after,
            is_reversed,
        } = surroundings;
        self.store().fill(before, selected, after, *is_reversed);
        self.pump();
    }

    fn reactivate(&self) -> Result<(), TestCaseError> {
        let clients: ITfClientId = self.thread_mgr.cast()?;
        let tip = unsafe { clients.GetClientId(&CLSID_TIP) }?;
        unsafe { self.processor.Activate(&self.thread_mgr, tip) }.ok()?;
        self.wait_for("重新连接", || self.mode().is_some());
        Ok(())
    }

    fn finish(&mut self, finish: Finish) -> Result<(), TestCaseError> {
        match finish {
            Finish::Commit => self.press(SPACE),
            Finish::Focus => self.focus_at_once(1),
            Finish::Terminate => {
                let services: ITfContextOwnerCompositionServices =
                    self.documents[0].context.cast()?;
                unsafe { services.TerminateComposition(None) }.ok()?;
            }
            Finish::Deactivate => {
                unsafe { self.processor.Deactivate() }.ok()?;
                prop_assert!(
                    self.service
                        .registration
                        .try_lock()
                        .is_ok_and(|r| r.thread_mgr.is_none()),
                    "Released"
                );
            }
        }
        Ok(())
    }

    /// 触发一次 Enter 补发并仅派发窗口消息，将注入的 Down/Up 留在系统队列中待测，返回其 `extra_info`。
    fn delayed_enter(&self) -> Result<usize, TestCaseError> {
        self.store().set_editing(Editing::Postponed);
        self.type_keys("ni \n");
        self.store().set_editing(Editing::Allowed);
        let start = Instant::now();
        loop {
            self.dispatch_messages();
            let sent = system::take_sent();
            if !sent.is_empty() {
                let [down, up] = sent.as_slice() else {
                    return Err(TestCaseError::fail("应补发一对按键"));
                };
                prop_assert_eq!((down.virtual_key, down.released), (ENTER, false));
                prop_assert_eq!((up.virtual_key, up.released), (ENTER, true));
                prop_assert_eq!(down.extra_info, up.extra_info);
                prop_assert_eq!(self.text(self.focused), "NI");
                return Ok(down.extra_info);
            }
            prop_assert!(start.elapsed() < PATIENCE);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn observe_layout(
        &self,
        rect: RECT,
        failure: Option<FailingRead>,
    ) -> windows_core::Result<Option<trace::Placement>> {
        let sink: ITfTextLayoutSink = self.service.to_interface();
        let context = &self.documents[self.focused].context;
        let view = unsafe { context.GetActiveView()? };
        let store = self.store();
        store.rect.set(Some(rect));
        store.set_failing_read(failure);
        *store.on_rect.borrow_mut() = Some(Box::new(|| {}));
        trace::PLACEMENT.take();
        unsafe { sink.OnLayoutChange(context, TF_LC_CHANGE, &view) }.ok()?;
        self.wait_for("读取文本矩形", || {
            store.grant();
            store.on_rect.borrow().is_none()
        });
        Ok(trace::PLACEMENT.take())
    }

    /// 统一检查回调权限追踪与所有测试文档的锁访问、composition 配对及结束状态。
    fn check_store(&self) -> proptest::test_runner::TestCaseResult {
        prop_assert_eq!(trace::take_violation(), None, "TsfCallbacks");
        for doc in &self.documents {
            prop_assert_eq!(
                doc.store.invalid_access.get(),
                None,
                "缺少读写权限 (实际, 需要)"
            );
            prop_assert_eq!(doc.store.composition.violation.get(), None, "EndOnce");
            prop_assert_eq!(
                doc.store.composition.active.get(),
                None,
                "composition 未结束"
            );
        }
        Ok(())
    }
}

proptest! {
    // 每个用例都会创建独立的 TSF 线程管理器、文档和管道。
    #![proptest_config(ProptestConfig { cases: 16, failure_persistence: None, ..Default::default() })]

    /// 对应 `TsfKeys!OneDispatch`：多次重复预检及省略首次确认时，每条按键仍恰好派发一次。
    ///
    /// 连续两次重复按键若参数完全一致且无确认，会被视为同一事件合并。
    #[test]
    fn one_dispatch(
        tests in prop::collection::vec(0..=3usize, 2..6),
        skip_first in any::<bool>(),
        up_tests in 0..=3usize,
    ) {
        let desk = Desk::new();
        let key = u16::from(b'N');
        for (i, &count) in tests.iter().enumerate() {
            let flags = LPARAM(if i == 0 { 0 } else { crate::keyboard::REPEATED as isize });
            for _ in 0..count {
                prop_assert!(desk.callback(key, false, true, flags));
            }
            if !(skip_first && i == 0 && count > 0) {
                prop_assert!(desk.callback(key, false, false, flags));
            }
        }
        for _ in 0..up_tests {
            prop_assert!(desk.callback(key, true, true, LPARAM(0)));
        }
        prop_assert!(desk.callback(key, true, false, LPARAM(0)));
        desk.press(SPACE);
        desk.wait_for("提交", || desk.service.session.try_lock().is_ok_and(|s| s.is_settled()));
        desk.wait_for("按键送达", || desk.server.keys() >= tests.len() + 3);
        prop_assert_eq!(desk.server.keys(), tests.len() + 3);
        prop_assert_eq!(desk.text(0), "N".repeat(tests.len()));
        desk.check_store()?;
    }

    /// 在普通、隐私、密码与拒写字段间随机切换，验证隐私标记、bypass 透传与 composition 清理。
    ///
    /// 仅覆盖焦点或属性变化可观察的场景；宿主静默更换字段时缓存没有失效信号。
    #[test]
    fn field_routing(
        fields in prop::collection::vec(
            prop::sample::select(vec![Field::Normal, Field::Private, Field::Password, Field::Refused]), 2..7)
    ) {
        let mut desk = Desk::new();
        let mut expected = String::new();
        let mut private = 0;
        let mut keys = 0;
        // 以正常字段收尾，等管道处理完前面各字段的按键再核对总数。
        for field in fields.into_iter().chain([Field::Normal]) {
            desk.focus_at_once(1);
            let store = &desk.documents[0].store;
            store.set_private(matches!(field, Field::Private));
            if matches!(field, Field::Password) {
                store.set_password(true);
            }
            desk.focus_at_once(0);
            let bypass = matches!(field, Field::Password | Field::Refused);
            if matches!(field, Field::Refused) {
                desk.store().set_editing(Editing::Refused);
            }
            desk.type_keys("n ");
            desk.store().set_editing(Editing::Allowed);
            if bypass {
                expected.push_str("n ");
            } else {
                expected.push('N');
                keys += 4;
                if matches!(field, Field::Private) {
                    private += 2;
                }
            }
            desk.wait_for_text(0, &expected);
            desk.wait_for("处理释放", || desk.server.keys() >= keys);
            prop_assert_eq!(desk.server.keys(), keys);
            prop_assert_eq!(desk.server.private_keys(), private);
            prop_assert!(!desk.is_composing());
            desk.check_store()?;
        }
    }

    /// 光标移动后立即取消挂起或待写入的输入，后续按键按新光标位置提交。
    #[test]
    fn move_cancels(
        pending in any::<bool>(),
        caret in 0..3i32,
        letters in "[a-z]{1,3}",
    ) {
        let desk = Desk::new();
        desk.type_keys("abc ");
        desk.wait_for_text(0, "ABC");
        desk.store().set_editing(Editing::Postponed);
        desk.server.set_hangs(pending);
        desk.type_keys(&letters);
        if !pending {
            desk.wait_for("等待写锁", || desk.has_text_to_write());
        }
        prop_assert!(desk.service.session.try_lock().is_ok_and(|s| !s.is_settled()));
        desk.store().move_caret(caret);
        desk.server.set_hangs(false);
        desk.store().set_editing(Editing::Allowed);
        desk.pump();
        prop_assert!(desk.service.session.try_lock().is_ok_and(|s| s.is_settled()));
        desk.type_keys("z ");
        let mut expected = String::from("ABC");
        expected.insert(caret as usize, 'Z');
        desk.wait_for_text(0, &expected);
        desk.check_store()?;
    }

    /// 宿主连续切换输入模式时，旧回复不得覆盖最新 compartment 设置，且模式同步不触发反馈循环（`NoFeedback`）。
    #[test]
    fn latest_mode_wins(
        extra in any::<u16>(),
        changes in prop::collection::vec(any::<bool>(), 1..8),
    ) {
        const OPEN: GUID = GUID_COMPARTMENT_KEYBOARD_OPENCLOSE;
        const CONVERSION: GUID = GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION;
        let desk = Desk::new();
        let flags = i32::from(extra) | TF_CONVERSIONMODE_NATIVE;
        desk.set_compartment(&CONVERSION, flags);
        desk.server.pause_after_mode();
        desk.set_compartment(&OPEN, 0);
        for next in changes {
            desk.set_compartment(&OPEN, i32::from(next));
        }
        desk.set_compartment(&OPEN, 1);
        desk.wait_for("首个旧回复", || desk.mode() == Some(Mode::Ascii));
        prop_assert_eq!(desk.compartment_value(&OPEN), 1);
        prop_assert_eq!(desk.compartment_value(&CONVERSION), flags);
        desk.server.set_hangs(false);
        desk.wait_for("模式确认", || desk.service.session.try_lock().is_ok_and(|s| !s.is_switching_mode()));
        prop_assert_eq!(desk.mode(), Some(Mode::Native));
        prop_assert_eq!(desk.compartment_value(&OPEN), 1);
        prop_assert_eq!(desk.compartment_value(&CONVERSION), flags);

        desk.press(VK_SHIFT as u16);
        desk.wait_for("切换英文", || desk.mode() == Some(Mode::Ascii));
        prop_assert_eq!(desk.compartment_value(&OPEN), 1);
        prop_assert_eq!(desk.compartment_value(&CONVERSION), flags & !TF_CONVERSIONMODE_NATIVE);
        prop_assert!(desk.service.session.try_lock().is_ok_and(|s| !s.is_switching_mode()), "NoFeedback");
    }

    /// 补发控制键按 id 匹配且仅对当前焦点生效；若送达时存在组合修饰键则拦截整对 Down/Up，期间切换焦点仍保持配对。
    #[test]
    fn replay_pair(
        modifier in prop::option::of(prop::sample::select(vec![VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN])),
        switch_before_up in any::<bool>(),
    ) {
        let mut desk = Desk::new();
        let old = desk.delayed_enter()?;
        desk.focus_at_once(1);
        let current = desk.delayed_enter()?;
        prop_assert_ne!(old, current);
        for released in [false, true] {
            prop_assert!(desk.key_event(ENTER, released, old), "ReplayId");
        }
        system::hold(modifier);
        let blocked = modifier.is_some();
        prop_assert_eq!(desk.key_event(ENTER, false, current), blocked, "ReplayDown");
        system::hold(None);
        if switch_before_up {
            desk.focus_at_once(0);
        }
        prop_assert_eq!(desk.key_event(ENTER, true, current), blocked, "ReplayPair");
        prop_assert_eq!(desk.text(0), "NI");
        prop_assert_eq!(desk.text(1), if blocked { "NI" } else { "NI\n" });
        desk.check_store()?;
    }

    /// 对应 `TsfIpc!NoExpiredEdit`：两个文档各排队一个异步写请求，无论授锁顺序如何，失焦后的过期请求均不得写入。
    #[test]
    fn no_expired_edit(old in "[a-z]{1,3}", new in "[a-z]{1,3}", old_first in any::<bool>()) {
        let mut desk = Desk::new();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(&old);
        desk.wait_for("旧文档排队", || desk.store().write_pending());
        desk.focus_at_once(1);
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(&new);
        desk.wait_for("新文档排队", || desk.store().write_pending());
        if old_first {
            desk.documents[0].store.set_editing(Editing::Allowed);
            prop_assert_eq!(desk.text(1), "");
        }
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for_text(1, &new);
        if !old_first {
            desk.documents[0].store.set_editing(Editing::Allowed);
        }
        desk.press(SPACE);
        desk.wait_for_text(1, &new.to_ascii_uppercase());
        prop_assert_eq!(desk.text(0), "");
        prop_assert_eq!(desk.documents[0].store.text_before_composition(), None);
        desk.check_store()?;
    }

    /// 对应 `TsfIpc!NoPhantom`：`StartComposition` 被拒时尚未消耗输出队列且不残留虚假 composition，下次授锁仍可正常提交。
    #[test]
    fn no_phantom(text in "[a-z]{1,4}", commit in any::<bool>()) {
        let desk = Desk::new();
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(&text);
        if commit {
            desk.press(SPACE);
        }
        desk.wait_for("等待获锁", || desk.store().write_pending());
        desk.store().start_refusals.set(1);
        desk.store().grant();
        prop_assert_eq!(desk.store().start_refusals.get(), 0);
        prop_assert!(!desk.is_composing());
        prop_assert_eq!(desk.text(0), "");
        prop_assert!(desk.has_text_to_write(), "NoPhantom");
        desk.store().set_editing(Editing::Allowed);
        if !commit {
            desk.wait_for_text(0, &text);
            desk.press(SPACE);
        }
        desk.wait_for_text(0, &text.to_ascii_uppercase());
        desk.check_store()?;
    }

    /// 正文已提交但重建 composition 被拒绝时，只重试新 preedit，不重复提交正文。
    #[test]
    fn retry_after_commit(first in "[a-z]{1,3}", next in "[a-z]{1,3}", extra in any::<bool>()) {
        let desk = Desk::new();
        desk.type_keys(&first);
        desk.wait_for_text(0, &first);
        desk.store().set_editing(Editing::Postponed);
        desk.press(SPACE);
        if extra {
            desk.type_keys("k ");
        }
        desk.type_keys(&next);
        desk.wait_for("提交及下一段就绪", || desk.queued());
        desk.store().start_refusals.set(1);
        desk.store().grant();
        let mut committed = first.to_ascii_uppercase();
        if extra {
            committed.push('K');
        }
        prop_assert_eq!(desk.store().start_refusals.get(), 0);
        prop_assert_eq!(desk.text(0), committed.as_str());
        prop_assert!(!desk.is_composing());
        prop_assert!(desk.has_text_to_write());
        prop_assert_eq!(desk.pending_edit(), (0, next.clone()));
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for_text(0, &format!("{committed}{next}"));
        desk.press(SPACE);
        desk.wait_for_text(0, &format!("{committed}{}", next.to_ascii_uppercase()));
        desk.check_store()?;
    }

    /// 重新激活后只放行旧 Down 尚未送达的 Up，旧补发不能消费新会话的补发。
    #[test]
    fn replay_after_reactivation(delivered in 0..=2usize) {
        let mut desk = Desk::new();
        let old = desk.delayed_enter()?;
        for released in [false, true].into_iter().take(delivered) {
            prop_assert!(!desk.key_event(ENTER, released, old));
        }
        unsafe { desk.processor.Deactivate() }.ok()?;
        desk.focused = 1;
        desk.focus_document();
        let clients: ITfClientId = desk.thread_mgr.cast()?;
        let tip = unsafe { clients.GetClientId(&CLSID_TIP) }?;
        unsafe { desk.processor.Activate(&desk.thread_mgr, tip) }.ok()?;
        desk.wait_for("重新连接", || desk.mode().is_some());
        let new = desk.delayed_enter()?;
        prop_assert_ne!(old, new);
        prop_assert!(desk.key_event(ENTER, false, old));
        if delivered == 1 {
            prop_assert!(!desk.key_event(ENTER, true, old));
        }
        prop_assert!(desk.key_event(ENTER, true, old));
        for released in [false, true] {
            prop_assert!(!desk.key_event(ENTER, released, new));
        }
        prop_assert_eq!(desk.text(1), "NI\n");
        prop_assert_eq!(desk.pending_edit().0, 0);
        desk.check_store()?;
    }

    /// 全零矩形的兼容策略。视图移过原点时同时检查上报位置和宿主读到的显隐。
    #[test]
    fn origin_anchor(
        width in 2..2000i32,
        height in 2..2000i32,
        x in 0..1000i32,
        y in 0..1000i32,
        outside in 0..4u8,
        clipped in any::<bool>(),
    ) {
        let desk = Desk::new();
        let host = UiHost::attach(&desk.thread_mgr);
        let store = desk.store();
        store.clipped.set(clipped);
        store.rect.set(Some(RECT::default()));
        store.screen.set(RECT::default());
        desk.type_keys("n");
        desk.wait_for("首次候选", || host.candidates() == ["N"]);
        host.show(true);
        prop_assert_eq!(host.shown(), Some(false), "ReportsVisibility");

        let view = RECT { left: -x, top: -y, right: width, bottom: height };
        let moved = match outside {
            0 => RECT { left: 1, ..view },
            1 => RECT { top: 1, ..view },
            2 => RECT { left: -width, right: 0, ..view },
            _ => RECT { top: -height, bottom: 0, ..view },
        };
        let corner = RECT { left: 0, top: 0, ..view };
        for (area, expected) in [
            (view, Some((0, 0))),
            (moved, Some((moved.left, moved.top))),
            (corner, Some((0, 0))),
            (RECT::default(), None),
        ] {
            let visible = expected.is_some();
            store.screen.set(area);
            *store.on_rect.borrow_mut() = Some(Box::new(|| {}));
            desk.type_keys("i");
            desk.wait_for("重新采样", || store.on_rect.borrow().is_none());
            if visible {
                desk.wait_for("Renderer 确认", || host.shown() == Some(true));
            }
            prop_assert_eq!(host.shown(), Some(visible), "ReportsVisibility");
            desk.wait_for("同步候选位置", || desk.server.anchor() == expected);
        }
        desk.press(SPACE);
        desk.wait_for_text(0, "NIIII");
        desk.check_store()?;
    }

    /// 对应 `MCLayout!VerifiedOnly`。不重置缓存，逐次核对发布、保留或放弃取样。
    #[test]
    fn layout_history(
        steps in prop::collection::vec(
            (prop::sample::select(vec![0, 2, 10]), -1..=1i32, any::<bool>(), any::<bool>(),
             prop_oneof![8 => Just(None), 1 => Just(Some(FailingRead::TextExt)), 1 => Just(Some(FailingRead::ScreenExt))]),
            1..=64),
    ) {
        use trace::Placement::{Publish, Retain};
        let desk = Desk::new();
        desk.type_keys("n");
        desk.wait_for("首次定位", || desk.server.has_anchor());
        // 视图不包含原点，确保能区分全零兜底和已验证的文字位置。
        desk.store().screen.set(RECT { left: 1, top: 0, right: 10, bottom: 10 });
        let mut verified = false;
        for (x, width, normal, clipped, failure) in steps {
            desk.store().clipped.set(clipped);
            let height = i32::from(normal);
            let rect = RECT { left: x, top: 0, right: x + width, bottom: height };
            let actual = desk.observe_layout(rect, failure)?;
            if failure == Some(FailingRead::TextExt) {
                prop_assert_eq!(actual, None);
                continue;
            }
            let expected = if width < 0 || (!normal && failure == Some(FailingRead::ScreenExt)) {
                Publish(None)
            } else if normal || x == 2 {
                Publish(Some([x, 0, x + width, 1]))
            } else if verified && (x != 0 || width != 0) {
                Retain
            } else {
                Publish(Some([1, 0, 1, 1]))
            };
            prop_assert_eq!(actual, Some(expected));
            verified = expected == Retain || (!normal && x == 2 && matches!(expected, Publish(Some(_))));
        }
        desk.store().set_failing_read(None);
        desk.press(SPACE);
        desk.wait_for_text(0, "N");
        desk.check_store()?;
    }

    /// 对应 `TsfSystem!CurrentAnchor` 与 `SendFresh`：`GetTextExt` 取样期间同视图发生重入滚动时，必须丢弃旧坐标并发布最新位置。
    #[test]
    fn current_anchor(top in 1..=2000i32, scrolls in 1..4usize) {
        let desk = Desk::new();
        desk.type_keys("n");
        desk.wait_for("首次定位", || desk.server.has_anchor());
        let sink: ITfTextLayoutSink = desk.service.to_interface();
        let context = desk.documents[0].context.clone();
        let view = unsafe { context.GetActiveView() }?;
        let change = move || unsafe { sink.OnLayoutChange(&context, TF_LC_CHANGE, &view) };
        let nested = change.clone();
        let store = desk.documents[0].store.clone();
        *desk.store().on_rect.borrow_mut() = Some(Box::new(move || {
            for i in 1..=scrolls {
                store.top.set(top * i as i32);
                let _ = nested();
            }
        }));
        trace::FIRST_TOP.set(None);
        change().ok()?;
        desk.wait_for("滚动后重新定位", || {
            desk.store().grant();
            trace::FIRST_TOP.get().is_some()
        });
        prop_assert_eq!(trace::FIRST_TOP.get(), Some(top * scrolls as i32), "CurrentAnchor");
        desk.press(SPACE);
        desk.wait_for_text(0, "N");
        desk.check_store()?;
    }

    /// 对应 `TsfLifetime!TopOnly`、`UseTop`、`NoRevokedGrant` 与 `Released`：经重新激活或 context 栈 Push/Pop 回到原 context 后，不得复用旧写请求。
    #[test]
    fn revisited_context(
        old in "[a-z]{1,3}",
        new in "[a-z]{1,3}",
        reactivate in any::<bool>(),
    ) {
        let desk = Desk::new();
        let base = &desk.documents[0];
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(&old);
        desk.wait_for("旧请求排队", || desk.store().write_pending());
        let focused = || desk.service.focused_state().ok().flatten().map(|state| state.context.clone());
        if reactivate {
            unsafe { desk.processor.Deactivate() }.ok()?;
            prop_assert!(desk.service.registration.try_lock().is_ok_and(|r| r.thread_mgr.is_none()), "Released");
            let clients: ITfClientId = desk.thread_mgr.cast()?;
            let tip = unsafe { clients.GetClientId(&CLSID_TIP) }?;
            unsafe { desk.processor.Activate(&desk.thread_mgr, tip) }.ok()?;
            desk.wait_for("重新连接", || desk.mode().is_some());
        } else {
            let top = push_context(base.manager.clone(), desk.client);
            prop_assert_eq!(focused(), Some(top.context.clone()), "TopOnly");
            unsafe { base.manager.Pop(0) }.ok()?;
            prop_assert!(desk.service.find_context(&top.context)?.is_none());
        }
        prop_assert_eq!(focused(), Some(base.context.clone()), "TopOnly");
        desk.type_keys(&new);
        desk.wait_for("新输入就绪", || desk.has_text_to_write());
        if !reactivate {
            // 旧异步会话仍占用同一 context 的请求名额。只授予这次锁，暂不派发下一次请求。
            prop_assert!(desk.store().write_pending());
            desk.store().grant();
            prop_assert_eq!(desk.text(0), "", "UseTop");
            prop_assert!(desk.has_text_to_write());
        }
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for_text(0, &new);
        desk.press(SPACE);
        desk.wait_for_text(0, &new.to_ascii_uppercase());
        desk.check_store()?;
    }

    /// 对应 `TsfUi!Paired`、`HiddenUpdated`、`Controlled`：UILess 候选列表与 composition、可见性切换及各类结束路径交错时，保持配对与更新一致。
    #[test]
    fn ui_lifecycle(
        letters in "[a-w]{1,3}",
        shows in prop::collection::vec(any::<bool>(), 1..5),
        finish in prop::sample::select(vec![Finish::Commit, Finish::Focus, Finish::Terminate, Finish::Deactivate]),
    ) {
        let mut desk = Desk::new();
        let host = UiHost::attach(&desk.thread_mgr);
        desk.type_keys("n");
        desk.wait_for("首次隐藏更新", || host.updates() > 0 && host.candidates() == ["N"]);
        prop_assert_eq!(host.shown(), Some(false));
        desk.wait_for("开始组字", || desk.is_composing());
        prop_assert_eq!(desk.store().composition.active.get(), Some(()));
        // 有锚点的无窗口主题仍应报告隐藏，切换主题后允许恢复。
        host.show(true);
        desk.wait_for("首次呈现", || host.shown() == Some(true));
        for no_window in [true, false] {
            desk.server.set_no_window(no_window);
            let sink: ITfTextLayoutSink = desk.service.to_interface();
            let context = &desk.documents[0].context;
            unsafe { sink.OnLayoutChange(context, TF_LC_CHANGE, &context.GetActiveView()?) }.ok()?;
            desk.wait_for("ReportsVisibility", || host.shown() == Some(!no_window));
            prop_assert!(desk.server.has_anchor());
        }
        for show in shows {
            host.show(show);
            desk.wait_for("同步锚点", || desk.server.has_anchor() == show && host.shown() == Some(show));
        }
        host.show(false);
        prop_assert_eq!(host.shown(), Some(false), "ReportsVisibility");
        let mut text = String::from("n");
        for letter in letters.chars() {
            let before = host.updates();
            text.push(letter);
            desk.press(letter.to_ascii_uppercase() as u16);
            let candidate = text.to_ascii_uppercase();
            desk.wait_for("HiddenUpdated", || host.updates() > before && host.candidates() == [candidate.as_str()]);
        }
        desk.wait_for_text(0, &text);
        desk.wait_for("隐藏时撤回锚点", || !desk.server.has_anchor());
        desk.finish(finish)?;
        desk.wait_for("结束组字", || !desk.is_composing_in(0));
        desk.wait_for("结束候选", || host.lifecycle().active.get().is_none());
        prop_assert_eq!(host.lifecycle().violation.get(), None, "Paired");
        prop_assert!(host.candidates().is_empty());
        desk.check_store()?;
    }

    /// 正文和 preedit 只替换选中的文字，两侧保持不变。
    #[test]
    fn replace_selection_in_place(
        around in surroundings(0),
        letters in "[a-w]{1,3}",
        next in "[a-w]{1,3}",
        shows_preedit in any::<bool>(),
    ) {
        let desk = Desk::new();
        desk.fill(&around);
        let first = letters.to_ascii_uppercase();
        if shows_preedit {
            desk.type_keys(&letters);
            desk.wait_for_text(0, &around.with(&letters));
        }
        desk.store().set_editing(Editing::Postponed);
        if !shows_preedit {
            desk.type_keys(&letters);
        }
        desk.press(SPACE);
        desk.type_keys(&next);
        desk.wait_for("正文与下一段 preedit", || desk.pending_edit() == (1, next.clone()));
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for_text(0, &around.with(&format!("{first}{next}")));
        desk.press(SPACE);
        let committed = format!("{first}{}", next.to_ascii_uppercase());
        desk.wait_for_text(0, &around.with(&committed));
        let caret = (around.before + &committed).encode_utf16().count() as i32;
        prop_assert_eq!(desk.store().selection(), (caret, caret));
        desk.check_store()?;
    }

    /// 宿主拒绝写入 preedit 或正文时，重试和清理只涉及已显示的 preedit；从未显示时选区也保持不变。
    #[test]
    fn refusal_preserves_surroundings(
        around in surroundings(0),
        letters in "[a-w]{1,3}",
        shows_preedit in any::<bool>(),
        commits in any::<bool>(),
        refusals in 1..=3u32,
    ) {
        let desk = Desk::new();
        desk.fill(&around);
        let selection = desk.store().selection();
        if shows_preedit {
            desk.type_keys(&letters);
            desk.wait_for_text(0, &around.with(&letters));
        }
        desk.store().set_editing(Editing::Postponed);
        if !shows_preedit {
            desk.type_keys(&letters);
        }
        desk.press(if commits { SPACE } else { b'K'.into() });
        desk.wait_for("等待写入", || desk.queued());
        desk.store().refuse_text(refusals);
        desk.store().set_editing(Editing::Allowed);
        desk.wait_for("结束组字", || !desk.is_composing());
        desk.store().refuse_text(0);
        let left = match (shows_preedit, commits) {
            (false, _) => around.selected.as_str(),
            // 新 preedit 写入失败时，保留之前显示的编码
            (true, false) => &letters,
            (true, true) => "",
        };
        prop_assert_eq!(desk.text(0), around.with(left));
        if !shows_preedit {
            prop_assert_eq!(desk.store().selection(), selection);
            prop_assert_eq!(desk.store().is_reversed(), around.is_reversed);
        }
        let kept = if shows_preedit { left.to_owned() } else { String::new() };
        desk.type_keys("m ");
        desk.wait_for_text(0, &around.with(&format!("{kept}M")));
        desk.check_store()?;
    }

    /// 以任何方式结束输入，即使收尾延后且期间宿主修改了别处，也不改写其他文字。
    #[test]
    fn finish_preserves_surroundings(
        around in surroundings(1),
        letters in "[a-w]{1,3}",
        is_committing in any::<bool>(),
        finish in prop::sample::select(vec![Finish::Focus, Finish::Terminate, Finish::Deactivate]),
        inserted in passage(0),
        at_end in any::<bool>(),
        inserts_first in any::<bool>(),
    ) {
        let mut desk = Desk::new();
        desk.fill(&around);
        desk.type_keys(&letters);
        desk.wait_for_text(0, &around.with(&letters));
        desk.store().set_editing(Editing::Postponed);
        if is_committing {
            desk.press(SPACE);
            desk.wait_for("等待写入", || desk.queued());
        }
        let store = desk.documents[0].store.clone();
        let edit = || {
            let position = if at_end { store.text().encode_utf16().count() as i32 } else { 0 };
            store.insert(position, &inserted);
        };
        if inserts_first {
            edit();
        }
        if matches!(finish, Finish::Terminate) {
            store.allow_editing_later();
        }
        desk.finish(finish)?;
        if !inserts_first {
            edit();
        }
        store.set_editing(Editing::Allowed);
        desk.wait_for("结束组字", || !desk.is_composing_in(0));
        desk.pump();
        let left = match finish {
            _ if !is_committing => letters,
            Finish::Terminate => letters.to_ascii_uppercase(),
            _ => String::new(),
        };
        let text = around.with(&left);
        let expected = if at_end { text + &inserted } else { inserted + &text };
        prop_assert_eq!(desk.text(0), expected);
        desk.check_store()?;
    }

    /// 宿主仍持有已撤销的候选列表时，对它的任何调用都不影响新列表。
    #[test]
    fn stale_ui_element_is_inert(
        finish in prop::sample::select(vec![Finish::Commit, Finish::Focus, Finish::Terminate, Finish::Deactivate]),
        shows_old in any::<bool>(),
        shows_new in any::<bool>(),
        calls in prop::collection::vec(0..4u8, 1..6),
    ) {
        let mut desk = Desk::new();
        let host = UiHost::attach(&desk.thread_mgr);
        desk.type_keys("n");
        desk.wait_for("旧列表", || host.candidates() == ["N"]);
        let old = host.list().unwrap();
        host.show(shows_old);
        desk.wait_for("旧列表同步锚点", || desk.server.has_anchor() == shows_old && host.shown() == Some(shows_old));
        prop_assert_eq!(host.shown(), Some(shows_old));
        desk.finish(finish)?;
        desk.wait_for("撤回旧列表", || host.lifecycle().active.get().is_none());
        prop_assert!(!unsafe { old.IsShown()? }.as_bool(), "stale UIElement");
        if matches!(finish, Finish::Deactivate) {
            desk.reactivate()?;
        }
        desk.type_keys("k");
        desk.wait_for("新列表", || host.candidates() == ["K"]);
        host.show(shows_new);
        desk.wait_for("同步锚点", || desk.server.has_anchor() == shows_new && host.shown() == Some(shows_new));
        for call in calls {
            unsafe {
                match call {
                    0 => old.Show(true).ok()?,
                    1 => old.Show(false).ok()?,
                    2 => drop(old.GetCount()?),
                    _ => drop(old.GetString(0)?),
                }
            }
            prop_assert!(!unsafe { old.IsShown()? }.as_bool(), "stale UIElement");
            // 先不泵消息：后续同步会按新列表的状态改正，从而掩盖短暂的错误
            let hides = desk.service.session.try_lock().unwrap().hides_candidates();
            prop_assert_eq!(hides, !shows_new);
        }
        desk.pump();
        prop_assert_eq!(host.shown(), Some(shows_new));
        prop_assert_eq!(host.candidates(), ["K"]);
        prop_assert_eq!(desk.server.has_anchor(), shows_new);
        desk.press(SPACE);
        desk.wait_for("撤回新列表", || host.lifecycle().active.get().is_none());
        prop_assert_eq!(host.lifecycle().violation.get(), None, "Paired");
        desk.check_store()?;
    }
}

#[test]
fn layout_recovery() -> windows_core::Result<()> {
    let desk = Desk::new();
    desk.type_keys("n");
    desk.wait_for("首次定位", || desk.server.has_anchor());
    let store = desk.store();
    store.screen.set(RECT {
        right: 10,
        bottom: 10,
        ..RECT::default()
    });
    let change = |left, right, failure| {
        desk.observe_layout(
            RECT {
                left,
                right,
                ..RECT::default()
            },
            failure,
        )
    };
    use trace::Placement::{Publish, Retain};
    assert!(matches!(
        change(2, 3, None)?,
        Some(Publish(Some([2, 0, 3, 1])))
    ));
    assert!(change(4, 5, Some(FailingRead::TextExt))?.is_none());
    assert!(matches!(change(10, 11, None)?, Some(Retain)));
    for (right, failure) in [(3, Some(FailingRead::ScreenExt)), (1, None)] {
        assert!(matches!(change(2, right, failure)?, Some(Publish(None))));
        assert!(matches!(
            change(10, 11, None)?,
            Some(Publish(Some([0, 0, 0, 1])))
        ));
    }
    let original = store.screen.get();
    store.screen.set(RECT {
        left: 1,
        ..original
    });
    assert!(matches!(
        change(0, 0, None)?,
        Some(Publish(Some([1, 0, 1, 1])))
    ));
    store.screen.set(original);
    assert!(matches!(
        change(10, 11, None)?,
        Some(Publish(Some([0, 0, 0, 1])))
    ));
    // 重复保留后结束 composition，下一次越界必须重新定位。
    assert_eq!(change(2, 3, None)?, Some(Publish(Some([2, 0, 3, 1]))));
    for _ in 0..2 {
        assert_eq!(change(10, 11, None)?, Some(Retain));
    }
    desk.press(SPACE);
    desk.wait_for_text(0, "N");
    trace::PLACEMENT.take();
    desk.type_keys("i");
    desk.wait_for("新 composition 的首次定位", || {
        trace::PLACEMENT.get().is_some()
    });
    assert_eq!(trace::PLACEMENT.take(), Some(Publish(Some([0, 0, 0, 1]))));
    desk.wait_for("Server 收到新的兜底位置", || {
        desk.server.anchor() == Some((0, 0))
    });
    Ok(())
}
