//! 管理 TIP 与 TSF 线程管理器之间的激活、焦点订阅和停用清理。
//!
//! 注册过程按步骤建立 COM sink，并在中途失败时撤销已完成的订阅；清理过程先使回调失效，
//! 再以可重入安全的方式提取资源。若锁正被同步回调占用，资源保持原位并由 compartment 更新窗口重试。
use super::*;

/// 组字期间焦点为空的最长等待时间，超过后按失焦处理。
const FOCUS_RETURN_TIMEOUT: Duration = Duration::from_millis(50);

#[cfg(not(test))]
fn advise_key_sink(
    keystroke_mgr: &ITfKeystrokeMgr,
    tid: TfClientId,
    sink: &ITfKeyEventSink,
) -> windows_core::HRESULT {
    unsafe { keystroke_mgr.AdviseKeyEventSink(tid, sink, true) }
}

/// 仅用于测试：TSF 只允许已注册到系统的输入法挂载按键接收器，端到端测试不注册输入法，而是直接调用 sink 接口。
#[cfg(test)]
fn advise_key_sink(
    _: &ITfKeystrokeMgr,
    _: TfClientId,
    _: &ITfKeyEventSink,
) -> windows_core::HRESULT {
    windows_core::HRESULT(0)
}

impl TextService {
    /// 完成 TSF 激活：建立基础订阅、启动 compartment 更新窗口、尽力注册语言栏并订阅焦点上下文。
    ///
    /// 语言栏注册失败只记录警告，不阻止 TIP 输入；其他必要步骤失败则调用统一停用逻辑
    /// 回滚已建立的状态。`owner` 的 COM 引用用于保活服务对象及更新窗口回调目标。
    pub(super) fn activate_tsf(
        &self,
        thread_mgr: Ref<'_, ITfThreadMgr>,
        tid: TfClientId,
        owner: IUnknown,
        secure_mode: bool,
    ) -> Result<()> {
        let result = (|| {
            self.activate_with_thread_manager(
                thread_mgr,
                tid,
                owner.cast()?,
                owner.cast()?,
                secure_mode,
            )?;
            self.start_update_window(owner.clone())?;
            let manager = self.lock(&self.thread_mgr)?.clone();
            if let Some(manager) = manager {
                match language_bar::LanguageBar::attach(&manager) {
                    Ok(bar) => *self.lock(&self.language_bar)? = Some(Arc::new(bar)),
                    Err(error) => {
                        crate::rpc_diagnostics::report("language-bar-register", None, error);
                    }
                }
            }
            if let Err(error) = self.attach_mode_compartments(&owner) {
                crate::rpc_diagnostics::report("input-mode-attach", None, error);
            }
            self.follow_focus(&owner)
        })();
        if result.is_err() {
            self.deactivate_internal();
        }
        result
    }

    /// 注册线程管理器、键盘和线程焦点 sink，并初始化本次激活的连接状态。
    ///
    /// 方法先清理旧激活，再依次订阅；任一后续注册失败都会撤销此前成功的订阅。只有资源
    /// 和初始输入/显示属性加载成功后才发布 `activated`。调用方需在 TSF 所属 compartment 中执行。
    pub(super) fn activate_with_thread_manager(
        &self,
        thread_mgr: Ref<'_, ITfThreadMgr>,
        tid: TfClientId,
        sink: ITfThreadMgrEventSink,
        key_sink: ITfKeyEventSink,
        secure_mode: bool,
    ) -> Result<()> {
        // TSF normally activates a TIP once per instance, but a reactivation
        // must not leave the previous sink registered on the thread manager.
        self.deactivate_internal();

        if self.teardown_pending.load(Ordering::Acquire) {
            return Err(Error::from_hresult(boundary::E_PENDING));
        }

        let Some(thread_mgr) = thread_mgr.to_owned() else {
            return Err(Error::from_hresult(E_POINTER));
        };
        let source: ITfSource = thread_mgr.cast()?;
        let cookie = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink)? };
        let keystroke_mgr: ITfKeystrokeMgr = match thread_mgr.cast() {
            Ok(manager) => manager,
            Err(error) => {
                unsafe {
                    let _ = source.UnadviseSink(cookie);
                }
                return Err(error);
            }
        };
        let hr = advise_key_sink(&keystroke_mgr, tid, &key_sink);
        if hr.is_err() {
            unsafe {
                let _ = source.UnadviseSink(cookie);
            }
            return Err(Error::from_hresult(hr));
        }

        let focus_cookie = match unsafe { source.AdviseSink(&ITfThreadFocusSink::IID, &sink) } {
            Ok(cookie) => cookie,
            Err(error) => {
                unsafe {
                    let _ = keystroke_mgr.UnadviseKeyEventSink(tid);
                    let _ = source.UnadviseSink(cookie);
                }
                return Err(error);
            }
        };
        *self.lock(&self.thread_focus_sink_cookie)? = Some(focus_cookie);
        *self.lock(&self.thread_mgr)? = Some(thread_mgr);
        *self.lock(&self.thread_mgr_event_sink_cookie)? = Some(cookie);
        *self.lock(&self.keystroke_mgr)? = Some(keystroke_mgr);
        *self.lock(&self.keystroke_client_id)? = Some(tid);
        self.secure_mode.store(secure_mode, Ordering::Release);
        let mut session = Session::new(self.load_input_mode()?);
        // 后台连接线程启动失败时，TIP 仍需保证按键能正常放行给宿主，因此不将其视作激活失败
        if let Err(error) = session.start() {
            crate::rpc_diagnostics::report("link-start", None, error);
        }
        *self.lock(&self.session)? = session;
        self.register_display_attribute()?;
        self.activated.store(true, Ordering::Release);
        Ok(())
    }

    /// 将焦点切换到指定文档管理器的栈顶上下文；若文档为空或无栈顶上下文则清除当前焦点。
    pub(super) fn focus_document(
        &self,
        document: Option<ITfDocumentMgr>,
        owner: &IUnknown,
    ) -> Result<()> {
        let context = document.and_then(|document| unsafe { document.GetTop().ok() });
        if context.is_none() && self.awaits_focus_return()? {
            return Ok(());
        }
        self.focus_top(context, owner)
    }

    /// 判断是否暂不处理空焦点。
    ///
    /// Excel 从选中单元格进入编辑状态时会先把焦点设为空，再还给同一个 context，期间不终止 composition。
    /// 只有 composition 仍在时才等待：它的范围固定了写入位置，不会写进复用该 context 的其他输入框。
    fn awaits_focus_return(&self) -> Result<bool> {
        let Some(state) = self.focused_state()? else {
            return Ok(false);
        };
        if self.lock(&state.composition)?.is_none() {
            return Ok(false);
        }
        let lost_at = *self
            .lock(&self.focus_lost_at)?
            .get_or_insert_with(Instant::now);
        if lost_at.elapsed() >= FOCUS_RETURN_TIMEOUT {
            return Ok(false);
        }
        // 由更新窗口设置定时器，避免覆盖更早的截止时间
        Ok(self.wake())
    }

    /// 返回空焦点的剩余等待时间；已超时则按失焦处理。
    pub(super) fn check_focus_return(&self, owner: &IUnknown) -> Result<Option<Duration>> {
        let Some(lost_at) = *self.lock(&self.focus_lost_at)? else {
            return Ok(None);
        };
        let time_left = FOCUS_RETURN_TIMEOUT.saturating_sub(lost_at.elapsed());
        if time_left.is_zero() {
            // 收到空焦点通知后 GetFocus 仍可能返回旧文档，因此以通知为准
            self.focus_context(None, owner)?;
            return Ok(None);
        }
        Ok(Some(time_left))
    }

    pub(super) fn focus_top(&self, context: Option<ITfContext>, owner: &IUnknown) -> Result<()> {
        let next = context
            .map(|context| self.ensure_context(context, owner))
            .transpose()?;
        self.focus_context(next.clone(), owner)?;
        if let Some(state) = next {
            self.queue_secure_field_probe(&state)?;
        }
        Ok(())
    }

    /// 向 TSF 重新查询当前获得焦点的文档管理器，并同步本地焦点上下文。
    pub(super) fn follow_focus(&self, owner: &IUnknown) -> Result<()> {
        let thread_mgr = self.lock(&self.thread_mgr)?.clone();
        let document = thread_mgr.and_then(|thread_mgr| unsafe { thread_mgr.GetFocus().ok() });
        self.focus_document(document, owner)
    }

    /// 注销语言栏和各类 sink，并立即释放线程管理器引用。
    ///
    /// TSF 要求在 `Deactivate` 返回前释放这些 COM 对象，不能等待进行中的编辑结束。
    fn release_thread_manager(&self) {
        use boundary::{cleanup, try_teardown};
        cleanup(|| {
            let _ = self.withdraw_candidates();
        });
        cleanup(|| {
            let _ = self.detach_mode_compartments();
        });
        let bar = try_teardown(&self.language_bar).and_then(|mut bar| bar.take());
        cleanup(|| {
            if let Some(bar) = bar {
                bar.detach();
            }
        });
        let keys = try_teardown(&self.keystroke_mgr).and_then(|mut keys| keys.take());
        let tid = try_teardown(&self.keystroke_client_id).and_then(|mut tid| tid.take());
        cleanup(|| {
            if let (Some(keys), Some(tid)) = (keys, tid) {
                unsafe {
                    let _ = keys.UnadviseKeyEventSink(tid);
                }
            }
        });
        let manager = try_teardown(&self.thread_mgr).and_then(|mut manager| manager.take());
        let cookies = [
            &self.thread_mgr_event_sink_cookie,
            &self.thread_focus_sink_cookie,
        ]
        .map(|cookie| try_teardown(cookie).and_then(|mut cookie| cookie.take()));
        cleanup(|| {
            if let Some(source) = manager.and_then(|manager| manager.cast::<ITfSource>().ok()) {
                for cookie in cookies.into_iter().flatten() {
                    unsafe {
                        let _ = source.UnadviseSink(cookie);
                    }
                }
            }
        });
    }

    /// 使回调失效并释放本次激活持有的 TSF、连接、上下文和窗口资源。
    ///
    /// 可能从 TSF 回调或更新窗口重入，因此用原子标志防止并发清理。线程管理器会在入口处立即释放；
    /// 其余资源在停止全部上下文后一次性尝试加锁提取，若发生锁冲突则保持原位，留待更新窗口重试。
    /// 外部注销和析构逐项隔离，单项失败不影响其余清理。
    pub(super) fn deactivate_internal(&self) {
        // 在任何可能触发同步重入的外部调用前，使服务回调失效。
        self.activated.store(false, Ordering::Release);
        self.release_thread_manager();
        if self.tearing_down.swap(true, Ordering::AcqRel) {
            return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.tearing_down);
        if !self.teardown_pending.swap(true, Ordering::AcqRel) {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.faulted.request_maintenance();
        use boundary::{cleanup, try_teardown};
        let states = match try_teardown(&self.contexts) {
            Some(states) => states.clone(),
            None => return,
        };
        for state in &states {
            if !state.stop() {
                return;
            }
        }
        // 先取得全部服务锁再提取资源；重入导致锁不可用时，所有资源仍由服务持有，
        // 后续由 TSF  compartment 定时窗口重试。
        let extracted = (|| {
            let mut session = try_teardown(&self.session)?;
            let mut window = try_teardown(&self.update_window)?;
            let mut tested = try_teardown(&self.tested_key)?;
            let mut leftovers = try_teardown(&self.leftovers)?;
            let mut atom = try_teardown(&self.display_attribute_atom)?;
            let mut focus = try_teardown(&self.focused_context)?;
            let mut focus_lost_at = try_teardown(&self.focus_lost_at)?;
            let mut contexts = try_teardown(&self.contexts)?;
            tested.take();
            atom.take();
            focus.take();
            focus_lost_at.take();
            Some((
                std::mem::replace(&mut *session, Session::new(None)),
                window.take(),
                // 已提交给宿主的收尾请求在停用后仍可能回调执行，保留在队列中
                leftovers
                    .extract_if(.., |leftover| !leftover.is_requested)
                    .collect::<Vec<_>>(),
                std::mem::take(&mut *contexts),
            ))
        })();
        let Some((mut session, window, leftovers, contexts)) = extracted else {
            return;
        };
        cleanup(|| {
            session.detach();
            drop(session);
        });
        cleanup(|| drop(leftovers));
        cleanup(|| drop(contexts));
        self.teardown_pending.store(false, Ordering::Release);
        self.faulted.set_window(0);
        cleanup(|| drop(window));
    }

    /// 在 TSF compartment 创建维护窗口，并将其句柄发布给服务及连接。
    ///
    /// 窗口回调与创建、销毁均在同一 compartment 执行。闭包通过服务对象的原始地址访问状态，
    /// 其有效期由捕获的 COM `session` 引用保证；停用必须先完成清理并销毁窗口，才能释放
    /// 其引用的服务状态。定时回调负责重试停用、清理失效上下文、同步安全字段及语言栏，
    /// 并安排 TSF 编辑事务；每轮错误由边界守卫隔离。
    pub(super) fn start_update_window(&self, session: IUnknown) -> Result<()> {
        let service = self as *const TextService;
        // 捕获的 COM 引用保活服务分配；窗口在 TSF  compartment 创建、派发和销毁，停用会在释放
        // 服务状态前显式销毁窗口。
        let window = update_window::UpdateWindow::new(move || unsafe {
            let service = &*service;
            if service.teardown_pending.load(Ordering::Acquire) {
                service.deactivate_internal();
                return;
            }
            service.faulted.retry_report();
            if let Ok(states) = service.lock(&service.contexts).map(|states| states.clone()) {
                for state in states {
                    if !state.alive.load(Ordering::Acquire) {
                        let _ = service.remove_context(&state, &session);
                    }
                }
            }
            if service.faulted.load(Ordering::Acquire) {
                if boundary::guard(None, || service.refresh_language_bar()).is_err() {
                    service.faulted.request_maintenance();
                }
                return;
            }
            let _ = boundary::guard(Some(&service.faulted), || {
                if !service.activated.load(Ordering::Acquire) {
                    return Ok(());
                }
                service.receive(&mut None, &session)?;
                service.dispatch_secure_field_probes(&session)?;
                service.reconcile_secure_field(&session)?;
                service.after_callback(&session)?;
                Ok(())
            });
        })?;
        self.faulted.set_window(window.hwnd.0 as usize);
        self.lock(&self.session)?.notify(window.hwnd);
        *self.lock(&self.update_window)? = Some(window);
        Ok(())
    }
}
