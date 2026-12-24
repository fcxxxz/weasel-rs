//! 管理 TIP 与 TSF 线程管理器之间的激活、焦点订阅和停用清理。
//!
//! 注册过程按步骤建立 COM sink，并在中途失败时撤销已完成的订阅；清理过程先使回调失效，
//! 再以可重入安全的方式提取资源。若锁正被同步回调占用，资源保持原位并由 compartment 更新窗口重试。
use super::*;
use std::rc::Rc;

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

/// 将标志置位，离开作用域时清除。
pub(super) struct Raised<'a>(&'a AtomicBool);

impl<'a> Raised<'a> {
    pub fn new(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::AcqRel)).then(|| Self(flag))
    }
}

impl Drop for Raised<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 一次激活向宿主注册的资源与 cookie，停用时一次取走。
///
/// 持锁期间不调用宿主代码，`thread_mgr` 包在 `Rc` 中避免复制时触发 COM `AddRef`。
#[derive(Default)]
pub(super) struct Registration {
    pub thread_mgr: Option<Rc<ITfThreadMgr>>,
    pub client_id: Option<TfClientId>,
    /// 线程管理器与焦点 sink 的订阅 cookie。
    pub sink_cookies: Vec<u32>,
    /// 标准输入模式 compartment 的事件订阅 cookie。
    pub mode_cookies: Vec<(GUID, u32)>,
    pub language_bar: Option<Arc<language_bar::LanguageBar>>,
    /// 当前向宿主暴露的 UIElement 候选列表。
    pub candidate_list: Option<candidate_list::Published>,
    /// 等待 `EndUIElement` 成功的旧候选列表。
    pub ending_lists: std::collections::VecDeque<candidate_list::Published>,
}

impl TextService_Impl {
    /// 完成 TSF 激活：建立基础订阅、启动 compartment 更新窗口、尽力注册语言栏并订阅焦点上下文。
    ///
    /// 语言栏注册失败只记录警告，不阻止 TIP 输入；其他必要步骤失败则调用统一停用逻辑
    /// 回滚已建立的状态。
    pub(super) fn activate_tsf(
        &self,
        thread_mgr: Ref<'_, ITfThreadMgr>,
        tid: TfClientId,
        flags: u32,
    ) -> Result<()> {
        if self.deactivating.load(Ordering::Acquire) {
            return Err(Error::from_hresult(boundary::E_PENDING));
        }
        // 重复激活前先清理上次注册的 sink
        self.deactivate_internal();
        if self.tearing_down.load(Ordering::Acquire)
            || self.teardown_pending.load(Ordering::Acquire)
        {
            return Err(Error::from_hresult(boundary::E_PENDING));
        }
        // 激活过程中多次调用宿主，期间可能重入 `Deactivate`；代次改变后不能再登记资源或报告成功
        let generation = self.generation.load(Ordering::Acquire);
        let owner: IUnknown = self.to_interface();
        let result = (|| {
            self.activate_with_thread_manager(
                thread_mgr,
                tid,
                owner.cast()?,
                owner.cast()?,
                flags,
                generation,
            )?;
            let window = update_window::UpdateWindow::new(self.to_object())?;
            self.faulted.set_window(window.hwnd.0 as usize);
            self.lock(&self.session)?.notify(window.hwnd);
            *self.lock(&self.update_window)? = Some(window);
            let manager = self.thread_manager()?;
            if let Some(manager) = manager {
                match language_bar::LanguageBar::attach(&manager) {
                    Ok(bar) => self.registered(generation)?.language_bar = Some(Arc::new(bar)),
                    Err(error) => {
                        crate::rpc_diagnostics::report("language-bar-register", None, error);
                    }
                }
            }
            self.check_generation(generation)?;
            if let Err(error) = self.attach_mode_compartments(&owner, generation) {
                crate::rpc_diagnostics::report("input-mode-attach", None, error);
            }
            self.check_generation(generation)?;
            self.follow_focus(self.focus_serial(), &owner)?;
            self.check_generation(generation)
        })();
        // 宿主可能已在重入时重新激活，此时不能回滚属于新激活的资源
        let is_replaced =
            self.check_generation(generation).is_err() && self.activated.load(Ordering::Acquire);
        if result.is_err() && !is_replaced {
            self.deactivate_internal();
        }
        result
    }
}

impl TextService {
    /// 注册线程管理器、键盘和线程焦点 sink，并初始化本次激活的连接状态。
    ///
    /// 方法依次订阅；任一后续注册失败都会撤销此前成功的订阅。只有资源
    /// 和初始输入/显示属性加载成功后才发布 `activated`。调用方需在 TSF 所属 compartment 中执行。
    pub(super) fn activate_with_thread_manager(
        &self,
        thread_mgr: Ref<'_, ITfThreadMgr>,
        tid: TfClientId,
        sink: ITfThreadMgrEventSink,
        key_sink: ITfKeyEventSink,
        flags: u32,
        generation: u64,
    ) -> Result<()> {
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
        let thread_mgr = Rc::new(thread_mgr);
        let saved = self.check_generation(generation).and_then(|()| {
            let mut registration = self.lock(&self.registration)?;
            registration.thread_mgr = Some(thread_mgr);
            registration.client_id = Some(tid);
            registration.sink_cookies = vec![cookie, focus_cookie];
            Ok(())
        });
        if let Err(error) = saved {
            unsafe {
                let _ = source.UnadviseSink(focus_cookie);
                let _ = keystroke_mgr.UnadviseKeyEventSink(tid);
                let _ = source.UnadviseSink(cookie);
            }
            return Err(error);
        }
        // 后续步骤可能重入 `Deactivate`，不能继续持有线程管理器的引用
        drop((source, keystroke_mgr));
        self.secure_mode
            .store(flags & TF_TMF_SECUREMODE as u32 != 0, Ordering::Release);
        self.ui_less.store(
            flags & TF_TMF_UIELEMENTENABLEDONLY as u32 != 0,
            Ordering::Release,
        );
        let mode = self.load_input_mode(generation)?;
        let mut session = Session::new(mode);
        // 后台连接线程启动失败时，TIP 仍需保证按键能正常放行给宿主，因此不将其视作激活失败
        if let Err(error) = session.start() {
            crate::rpc_diagnostics::report("link-start", None, error);
        }
        *self.lock(&self.session)? = session;
        self.register_display_attribute()?;
        self.check_generation(generation)?;
        self.activated.store(true, Ordering::Release);
        Ok(())
    }

    /// 将焦点切换到指定文档管理器的栈顶上下文；若文档为空或无栈顶上下文则清除当前焦点。
    pub(super) fn focus_document(
        &self,
        document: Option<ITfDocumentMgr>,
        focus: u64,
        owner: &IUnknown,
    ) -> Result<()> {
        let context = document.and_then(|document| unsafe { document.GetTop().ok() });
        if self.focus_serial() != focus {
            return Ok(());
        }
        if context.is_none() && self.awaits_focus_return()? {
            return Ok(());
        }
        self.focus_top(context, focus, owner)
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
            self.focus_context(None, self.focus_serial(), owner)?;
            return Ok(None);
        }
        Ok(Some(time_left))
    }

    pub(super) fn focus_top(
        &self,
        context: Option<ITfContext>,
        focus: u64,
        owner: &IUnknown,
    ) -> Result<()> {
        let next = context
            .map(|context| self.ensure_context(context, owner))
            .transpose()?;
        if self.focus_context(next.clone(), focus, owner)?
            && let Some(state) = next
        {
            self.queue_secure_field_probe(&state)?;
        }
        Ok(())
    }

    /// 向 TSF 重新查询当前获得焦点的文档管理器，并同步本地焦点上下文。
    pub(super) fn follow_focus(&self, focus: u64, owner: &IUnknown) -> Result<()> {
        let thread_mgr = self.thread_manager()?;
        let document = thread_mgr.and_then(|thread_mgr| unsafe { thread_mgr.GetFocus().ok() });
        self.focus_document(document, focus, owner)
    }

    /// 校验激活代次，已停用时返回错误。
    pub(super) fn check_generation(&self, generation: u64) -> Result<()> {
        if self.generation.load(Ordering::Acquire) == generation {
            Ok(())
        } else {
            Err(Error::from_hresult(boundary::E_FAIL))
        }
    }

    pub(super) fn thread_manager(&self) -> Result<Option<Rc<ITfThreadMgr>>> {
        Ok(self.lock(&self.registration)?.thread_mgr.clone())
    }

    pub(super) fn client_id(&self) -> Result<Option<TfClientId>> {
        Ok(self.lock(&self.registration)?.client_id)
    }

    /// 校验 `generation` 后返回当前 [`Registration`] 锁。
    pub(super) fn registered(
        &self,
        generation: u64,
    ) -> Result<std::sync::MutexGuard<'_, Registration>> {
        self.check_generation(generation)?;
        let registration = self.lock(&self.registration)?;
        if registration.thread_mgr.is_none() {
            return Err(Error::from_hresult(boundary::E_FAIL));
        }
        Ok(registration)
    }

    /// 注销语言栏和各类 sink，并立即释放线程管理器引用。
    ///
    /// TSF 要求在 `Deactivate` 返回前释放这些 COM 对象，不能等待进行中的编辑结束，
    /// 因此某项注销失败时只记录诊断，仍继续注销其余各项并释放引用。
    ///
    /// 登记信息的锁被占用时返回 `false`，由更新窗口重试。
    fn release_thread_manager(&self) -> bool {
        use boundary::{cleanup, try_teardown};
        let Some(registration) = try_teardown(&self.registration)
            .map(|mut registration| std::mem::take(&mut *registration))
        else {
            return false;
        };
        let Registration {
            thread_mgr,
            client_id,
            sink_cookies,
            mode_cookies,
            language_bar,
            candidate_list,
            ending_lists,
        } = registration;
        let attempt = |stage: &str, operation: &dyn Fn() -> Result<()>| {
            cleanup(|| {
                if let Err(error) = operation() {
                    crate::rpc_diagnostics::report(stage, None, error);
                }
            });
        };
        // 先全部标记失效，结束其中一个时宿主可能对另一个调用 `Show`
        for published in candidate_list.iter().chain(&ending_lists) {
            published.expire();
        }
        if let Some(manager) = &thread_mgr {
            for published in candidate_list.iter().chain(&ending_lists) {
                attempt("candidate-list-end", &|| {
                    Self::end_candidates(manager, published)
                });
            }
            for (guid, cookie) in &mode_cookies {
                attempt("input-mode-unadvise", &|| {
                    Self::unadvise_mode(manager, guid, *cookie)
                });
            }
            if let Some(tid) = client_id {
                attempt("key-sink-unadvise", &|| {
                    let keys: ITfKeystrokeMgr = manager.cast()?;
                    unsafe { keys.UnadviseKeyEventSink(tid) }.ok()
                });
            }
            for cookie in sink_cookies {
                attempt("thread-sink-unadvise", &|| {
                    let source: ITfSource = manager.cast()?;
                    unsafe { source.UnadviseSink(cookie) }.ok()
                });
            }
        }
        cleanup(|| drop((candidate_list, ending_lists)));
        cleanup(|| {
            if let Some(bar) = language_bar {
                bar.detach();
            }
        });
        cleanup(|| drop(thread_mgr));
        true
    }

    /// 使回调失效并释放本次激活持有的 TSF、连接、上下文和窗口资源。
    ///
    /// 可能从 TSF 回调或更新窗口重入，因此用原子标志防止并发清理。线程管理器会在入口处立即释放；
    /// 其余资源在停止全部上下文后一次性尝试加锁提取，若发生锁冲突则保持原位，留待更新窗口重试。
    /// 外部注销和析构逐项隔离，单项失败不影响其余清理。
    pub(super) fn deactivate_internal(&self) {
        // 在任何可能触发同步重入的外部调用前，使服务回调失效。
        self.activated.store(false, Ordering::Release);
        // 注销各项资源时宿主可能重入；先设置保护，拆卸完成前拒绝重新激活
        let Some(_tearing_down) = Raised::new(&self.tearing_down) else {
            return;
        };
        if !self.teardown_pending.swap(true, Ordering::AcqRel) {
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.focus_serial.fetch_add(1, Ordering::AcqRel);
        }
        let is_released = self.release_thread_manager();
        self.faulted.request_maintenance();
        if !is_released {
            return;
        }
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
            let mut mode_sync = try_teardown(&self.mode_sync)?;
            tested.take();
            *mode_sync = Default::default();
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

    /// 在 TSF 线程处理维护窗口通知，停用未完成时只重试拆除。
    pub(crate) fn on_update(&self, owner: &IUnknown) {
        if self.teardown_pending.load(Ordering::Acquire) {
            self.deactivate_internal();
            return;
        }
        self.faulted.retry_report();
        if let Ok(states) = self.lock(&self.contexts).map(|states| states.clone()) {
            for state in states {
                if !state.alive.load(Ordering::Acquire) {
                    let _ = self.remove_context(&state, owner);
                }
            }
        }
        if self.faulted.load(Ordering::Acquire) {
            if boundary::guard(None, || self.refresh_language_bar()).is_err() {
                self.faulted.request_maintenance();
            }
            return;
        }
        let _ = boundary::guard(Some(&self.faulted), || {
            if !self.activated.load(Ordering::Acquire) {
                return Ok(());
            }
            self.receive(owner)?;
            self.dispatch_secure_field_probes(owner)?;
            self.reconcile_secure_field(owner)?;
            self.after_callback(owner)
        });
    }
}
