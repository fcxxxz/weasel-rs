//! 保存每个 TSF 文本上下文独立的会话、组合与路由状态。
//!
//! 同一时间只有当前获得焦点的上下文使用 [`Session`]；焦点切换或退出时会自动收尾其残留的 composition。
use super::*;

static NEXT_CONTEXT: AtomicU64 = AtomicU64::new(1);
pub(super) const MAX_CONTEXTS: usize = 32;

/// 一个 TSF 文本上下文对应的 Rust 状态与 COM 资源集合。
///
/// 组合、布局字段只描述此上下文，不能跨上下文复用。访问 COM 对象及互斥
/// 状态时须考虑宿主回调重入，并避免在锁持有期间引入不受控的回调。
pub(super) struct ContextState {
    /// 订阅事件及请求 TSF 编辑会话时使用的上下文 COM 接口。
    pub context: ITfContext,
    /// 用于 COM 身份比较的规范 `IUnknown`，确保同一对象的不同接口视图仍匹配。
    identity: IUnknown,
    /// 本进程内分配的上下文标识。
    pub id: u64,
    /// 上下文是否存活；停止清理时会先将其置为 `false`，使并发到达的回调失效。
    pub alive: AtomicBool,
    /// 每次退出当前上下文的 composition 或切换焦点时递增，用于作废此前发起的异步查询。
    pub visit: AtomicU64,
    pub session: Arc<Mutex<Session>>,
    /// 当前 TSF 组合对象；终止回调可能与编辑步骤重入交错。
    pub composition: Mutex<Option<ITfComposition>>,
    /// 最近一次记录的插入点范围；启用正向 gravity，随前置文本写入自动后移。
    pub caret: Mutex<Option<ITfRange>>,
    /// 是否已请求只读 edit session 以读取插入点且尚未执行。
    pub caret_requested: AtomicBool,
    /// 文档内的 composition 范围当前是否包含 preedit 文本；仅在 Renderer 中展示外部 preedit 时该值为 `false`。
    pub shows_text: AtomicBool,
    /// 是否已请求异步读写 edit session 且尚未执行。
    pub edit_requested: AtomicBool,
    /// `StartComposition` 被拒后是否已安排过一次延迟重试，避免持续拒写时自旋。
    pub start_refused: AtomicBool,
    /// 此上下文待处理的布局通知计划。
    pub layout: Mutex<layout::LayoutSchedule>,
    /// 是否正由 TSF 编辑会话修改。
    pub editing: AtomicBool,
    /// 安全输入策略探测结果；取值定义于 `secure_input` 模块。
    pub secure_field: AtomicU8,
    /// 上次探测结果是否仍有效，取值定义于 `secure_input` 模块；失效时需重新探测后才能把按键交给 Rime。
    pub secure_field_freshness: AtomicU8,
    /// 本次聚焦期间是否已成功读取过输入框类型。
    pub secure_field_known: AtomicBool,
    /// 此上下文安全输入属性的探测计划。
    pub secure_probe: Mutex<secure_input::SecureProbeSchedule>,
    /// 当前是否已启用安全输入绕过策略。
    pub secure_bypass_active: AtomicBool,
    /// 用户是否已解除当前密码范围的默认直通；焦点或范围变化时重置。
    pub secure_user_override: AtomicBool,
    /// 在 TSF 事件源注册的 Sink cookie；停止时解除订阅。
    cookies: Mutex<Vec<u32>>,
}

/// 捕获一次操作开始时的上下文快照，用于宿主回调返回后核对有效性。
#[derive(Clone)]
pub(super) struct Visit {
    pub state: Arc<ContextState>,
    generation: u64,
    pub number: u64,
}

impl Visit {
    /// 是否仍为同一次输入，不论焦点是否在此。
    pub fn is_same(&self) -> bool {
        self.state.is_same_visit(self.number)
    }
}

impl ContextState {
    /// 判断上下文是否仍存活，且自 `visit` 以来未发生焦点离开或 composition 退出。
    pub fn is_same_visit(&self, visit: u64) -> bool {
        self.alive.load(Ordering::Acquire) && self.visit.load(Ordering::Acquire) == visit
    }

    /// 标记上下文停止，并在不处于 TSF 编辑期间时解除事件订阅并释放组合资源。
    ///
    /// 先将 `alive` 置为假，使并发到达的响应失效。若仍在编辑，则推迟释放并
    /// 返回 `false`；否则递增代次、尝试取得可安全清理的资源锁，再调用 TSF
    /// 解除 Sink。调用者应在返回 `false` 时安排维护重试。
    pub fn stop(&self) -> bool {
        self.alive.store(false, Ordering::Release);
        if self.editing.load(Ordering::Acquire) {
            return false;
        }
        self.visit.fetch_add(1, Ordering::AcqRel);
        let resources = (|| {
            let mut cookies = boundary::try_teardown(&self.cookies)?;
            let mut composition = boundary::try_teardown(&self.composition)?;
            let mut caret = boundary::try_teardown(&self.caret)?;
            Some((
                std::mem::take(&mut *cookies),
                (composition.take(), caret.take()),
            ))
        })();
        let Some((cookies, ranges)) = resources else {
            return false;
        };
        if let Ok(source) = self.context.cast::<ITfSource>() {
            for cookie in cookies {
                unsafe {
                    let _ = source.UnadviseSink(cookie);
                }
            }
        }
        drop(ranges);
        true
    }
}

impl Drop for ContextState {
    /// 最后一道无异常清理保障；TSF 清理错误在对象析构边界内被封装处理。
    fn drop(&mut self) {
        boundary::cleanup(|| {
            self.stop();
        });
    }
}

impl TextService {
    /// 按规范 COM 身份查找已登记的上下文状态。
    pub(super) fn find_context(&self, context: &ITfContext) -> Result<Option<Arc<ContextState>>> {
        let identity: IUnknown = context.cast()?;
        Ok(self
            .lock(&self.contexts)?
            .iter()
            .find(|state| state.identity.as_raw() == identity.as_raw())
            .cloned())
    }

    /// 查找或创建上下文状态，并向 TSF 注册文本编辑与布局 Sink。
    ///
    /// 上下文数量受限，服务必须处于激活状态。订阅期间若服务代次变化或
    /// 服务停用，会撤销部分初始化并返回错误；只有设置成功后状态才进入
    /// 全局上下文列表。
    pub(super) fn ensure_context(
        &self,
        context: ITfContext,
        owner: &IUnknown,
    ) -> Result<Arc<ContextState>> {
        if let Some(state) = self.find_context(&context)? {
            return Ok(state);
        }
        if !self.activated.load(Ordering::Acquire) {
            return Err(Error::from_hresult(boundary::E_FAIL));
        }
        let generation = self.generation.load(Ordering::Acquire);
        // 宿主可同时保留大量文档，优先释放最早登记的闲置 context。
        if self.lock(&self.contexts)?.len() >= MAX_CONTEXTS {
            let focused = *self.lock(&self.focused_context)?;
            let idle = self
                .lock(&self.contexts)?
                .iter()
                .find(|state| Some(state.id) != focused && !state.editing.load(Ordering::Acquire))
                .cloned()
                .ok_or_else(|| Error::from_hresult(boundary::E_FAIL))?;
            self.remove_context(&idle, owner)?;
        }
        let state = Arc::new(ContextState {
            identity: context.cast()?,
            context,
            id: NEXT_CONTEXT.fetch_add(1, Ordering::AcqRel),
            alive: AtomicBool::new(true),
            visit: AtomicU64::new(0),
            session: self.session.clone(),
            composition: Mutex::new(None),
            caret: Mutex::new(None),
            caret_requested: AtomicBool::new(false),
            shows_text: AtomicBool::new(false),
            edit_requested: AtomicBool::new(false),
            start_refused: AtomicBool::new(false),
            layout: Mutex::default(),
            editing: AtomicBool::new(false),
            secure_field: AtomicU8::new(secure_input::UNAVAILABLE),
            secure_field_freshness: AtomicU8::new(secure_input::EXPIRED),
            secure_field_known: AtomicBool::new(false),
            secure_probe: Mutex::default(),
            secure_bypass_active: AtomicBool::new(false),
            secure_user_override: AtomicBool::new(false),
            cookies: Mutex::new(Vec::new()),
        });
        let source: ITfSource = state.context.cast()?;
        let setup: Result<()> = (|| {
            for iid in [ITfTextEditSink::IID, ITfTextLayoutSink::IID] {
                let cookie = unsafe { source.AdviseSink(&iid, owner)? };
                self.lock(&state.cookies)?.push(cookie);
            }
            if self.generation.load(Ordering::Acquire) != generation
                || !self.activated.load(Ordering::Acquire)
            {
                return Err(Error::from_hresult(boundary::E_FAIL));
            }
            Ok(())
        })();
        if let Err(error) = setup {
            state.stop();
            return Err(error);
        }
        // 订阅和退订都可能重入，发布前再次检查容量和是否已登记同一 context。
        let mut contexts = self.lock(&self.contexts)?;
        let registered = contexts
            .iter()
            .find(|known| known.identity.as_raw() == state.identity.as_raw())
            .cloned();
        if let Some(registered) = registered {
            drop(contexts);
            state.stop();
            return Ok(registered);
        }
        if contexts.len() >= MAX_CONTEXTS {
            return Err(Error::from_hresult(boundary::E_FAIL));
        }
        contexts.push(state.clone());
        Ok(state)
    }

    /// 将焦点切换到新的上下文，并退出原上下文的输入状态。
    ///
    /// 切换前会先尝试同步写入队列中尚未落盘的内容，否则只能将其丢弃，确保旧上下文的文本不会误写到新输入框中。
    ///
    /// 若 `focus` 已过期（重入期间收到更新的焦点通知），直接返回 `false`。
    pub(super) fn focus_context(
        &self,
        next: Option<Arc<ContextState>>,
        focus: u64,
        owner: &IUnknown,
    ) -> Result<bool> {
        if self.focus_serial() != focus {
            return Ok(false);
        }
        // 停用期间宿主仍可能通知新的焦点
        if next.is_some() && self.deactivating.load(Ordering::Acquire) {
            return Ok(false);
        }
        let returned = self.lock(&self.focus_lost_at)?.take().is_some();
        if *self.lock(&self.focused_context)? == next.as_ref().map(|state| state.id) {
            if returned && let Some(state) = next {
                state.expire_secure_field();
                let _ = self.request_composition_layout(&state);
            }
            return Ok(self.focus_serial() == focus);
        }
        if let Some(previous) = self.focused_state()? {
            self.edit_now(&previous, owner)?;
            if self.focus_serial() != focus {
                return Ok(false);
            }
            self.leave(&self.visit(&previous), composition::Uncommitted::Keep)?;
        }
        // 写入期间宿主也可能销毁了 `next`
        let next = next.filter(|state| state.alive.load(Ordering::Acquire));
        let mut previous_caret = None;
        if let Some(state) = &next {
            state.reset_secure_field();
            previous_caret = self.lock(&state.caret)?.take();
        }
        let focus = {
            // 先更新内部焦点状态再调用宿主，防止重入看到半更新状态
            let mut session = self.lock(&self.session)?;
            let mut focused = self.lock(&self.focused_context)?;
            *focused = next.as_ref().map(|state| state.id);
            session.set_focused(next.is_some());
            self.focus_serial.fetch_add(1, Ordering::AcqRel) + 1
        };
        drop(previous_caret);
        if let Some(state) = next {
            self.request_caret(&state, owner)?;
        }
        self.finish_leftovers(owner)?;
        self.publish_candidates()?;
        self.refresh_language_bar()?;
        Ok(self.focus_serial() == focus)
    }

    pub(super) fn focus_serial(&self) -> u64 {
        self.focus_serial.load(Ordering::Acquire)
    }

    /// 递增焦点序号，使未完成的旧焦点切换失效（同焦点也需调用；停用期间不递增）。
    pub(super) fn notice_focus(&self) -> u64 {
        if self.deactivating.load(Ordering::Acquire) {
            return self.focus_serial();
        }
        self.focus_serial.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn visit(&self, state: &Arc<ContextState>) -> Visit {
        Visit {
            state: state.clone(),
            generation: self.generation.load(Ordering::Acquire),
            number: state.visit.load(Ordering::Acquire),
        }
    }

    /// 服务是否仍处于 `generation` 对应的那次激活。
    pub(super) fn is_activation(&self, generation: u64) -> bool {
        self.activated.load(Ordering::Acquire)
            && self.generation.load(Ordering::Acquire) == generation
    }

    /// 操作是否仍属于当前的激活、焦点和输入。只读取本地状态。
    pub(super) fn is_current(&self, visit: &Visit) -> Result<bool> {
        Ok(self.is_activation(visit.generation)
            && visit.is_same()
            && self.is_focused(&visit.state)?)
    }

    pub(super) fn is_focused(&self, state: &ContextState) -> Result<bool> {
        Ok(*self.lock(&self.focused_context)? == Some(state.id))
    }

    pub(super) fn focused_state(&self) -> Result<Option<Arc<ContextState>>> {
        let focused = *self.lock(&self.focused_context)?;
        Ok(self
            .lock(&self.contexts)?
            .iter()
            .find(|state| Some(state.id) == focused)
            .cloned())
    }

    /// 停止并移除指定上下文；仍在编辑时保留它，稍后重试。
    ///
    /// 若移除使它失去焦点，返回当时的 [`Self::focus_serial`]，供调用方改为聚焦其他 context；
    /// 期间宿主另有焦点通知时返回 `None`。
    pub(super) fn remove_context(
        &self,
        state: &ContextState,
        owner: &IUnknown,
    ) -> Result<Option<u64>> {
        let mut released = None;
        if self.is_focused(state)? && self.focus_context(None, self.focus_serial(), owner)? {
            released = Some(self.focus_serial());
        }
        if !state.stop() {
            self.faulted.request_maintenance();
            return Ok(released);
        }
        // 上面的步骤可能重入并让它重新取得焦点
        if self.is_focused(state)? {
            self.focus_context(None, self.focus_serial(), owner)?;
        }
        self.lock(&self.contexts)?
            .retain(|known| known.id != state.id);
        Ok(released)
    }
}
