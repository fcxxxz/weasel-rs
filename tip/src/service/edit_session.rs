//! 封装提交给 TSF 的 edit session 实现；宿主可能同步执行、异步延后执行，也可能直接丢弃不执行。
use super::*;

/// 标记当前处于持有 TSF 写锁的回调内，离开作用域时递减 [`TextService::write_depth`]。
pub(super) struct WriteScope<'a>(&'a AtomicU32);

impl<'a> WriteScope<'a> {
    pub(super) fn enter(service: &'a TextService) -> Self {
        service.write_depth.fetch_add(1, Ordering::AcqRel);
        Self(&service.write_depth)
    }
}

impl Drop for WriteScope<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) enum Work {
    /// 异步写入队列中的编辑内容；记录提交时的 `visit` 以忽略过期回调，且在执行或销毁前不会为同一 context 重复提交请求。
    Scheduled {
        state: Arc<ContextState>,
        visit: u64,
    },
    /// 同步写入队列中的编辑内容（配合 `TF_ES_SYNC` 使用）。
    Immediate {
        state: Arc<ContextState>,
        visit: u64,
    },
    /// 结束并清理队列中指定的残留 composition。
    Finish(ITfComposition),
    /// 读取并记录上下文获得焦点时的初始插入点位置，供后续检测用户是否主动移动了光标。
    RememberCaret {
        state: Arc<ContextState>,
        /// 发起请求时的 [`ContextState::visit`] 计数，用于丢弃过期的读取结果。
        visit: u64,
    },
}

#[implement(ITfEditSession)]
pub(super) struct HostEdit {
    /// 指向所属 [`TextService`] 的原始指针，生命周期由 `owner` 持有的 COM 引用保证。
    service: *const TextService,
    work: Mutex<Option<Work>>,
    /// 请求时的激活代次；服务重新激活后不再执行旧会话。
    generation: u64,
    owner: IUnknown,
    _module: ModuleLease,
}

impl HostEdit {
    pub fn new(service: &TextService, work: Work, owner: &IUnknown) -> Self {
        Self {
            service,
            work: Mutex::new(Some(work)),
            generation: service.generation.load(Ordering::Acquire),
            owner: owner.clone(),
            _module: ModuleLease::new(),
        }
    }
}

impl Drop for HostEdit {
    fn drop(&mut self) {
        let work = self
            .work
            .get_mut()
            .map_or_else(|p| p.into_inner().take(), Option::take);
        // SAFETY: `owner` 仍持有该 COM 服务对象的有效引用。
        let service = unsafe { &*self.service };
        match work {
            Some(Work::Scheduled { state, .. }) => {
                state.edit_requested.store(false, Ordering::Release);
                service.faulted.request_maintenance();
            }
            Some(Work::Finish(composition)) => service.finish_refused(&composition),
            Some(Work::RememberCaret { state, .. }) => {
                state.caret_requested.store(false, Ordering::Release);
            }
            _ => {}
        }
    }
}

impl ITfEditSession_Impl for HostEdit_Impl {
    fn DoEditSession(&self, ec: TfEditCookie) -> Result<()> {
        // SAFETY: `owner` 保证服务对象存活，且 TSF 保证在发起请求的同一线程上执行 `DoEditSession`。
        let service = unsafe { &*self.service };
        boundary::guard(Some(&service.faulted), || {
            // `work` 释放 COM 引用时仍可能重入，写锁标记需最后撤销。
            let _write;
            let Some(work) = service.lock(&self.work)?.take() else {
                return Ok(());
            };
            _write =
                (!matches!(work, Work::RememberCaret { .. })).then(|| WriteScope::enter(service));
            #[cfg(test)]
            let _scope = match &work {
                Work::RememberCaret { .. } => Some(tests::trace::ReadScope::enter(false)),
                _ => {
                    if let Work::Scheduled { visit, .. } | Work::Immediate { visit, .. } = &work {
                        tests::trace::WRITE_VISIT.set(Some(*visit));
                    }
                    tests::trace::write_granted();
                    None
                }
            };
            match &work {
                Work::Scheduled { state, .. } => {
                    state.edit_requested.store(false, Ordering::Release)
                }
                Work::RememberCaret { state, .. } => {
                    state.caret_requested.store(false, Ordering::Release);
                }
                _ => {}
            }
            // 即使 TIP 已停用或重新激活，仍需完成残留 composition 的收尾，否则它会一直卡在宿主中
            if let Work::Finish(composition) = &work {
                if let Some(leftover) = service.take_leftover(composition)? {
                    service.finish(leftover, ec, false)?;
                }
                service.wake();
                return Ok(());
            }
            if !service.activated.load(Ordering::Acquire)
                || service.generation.load(Ordering::Acquire) != self.generation
            {
                return Ok(());
            }
            match work {
                Work::Scheduled { state, visit } | Work::Immediate { state, visit } => {
                    service.write(&state, ec, &self.owner, visit, self.generation)?;
                }
                Work::Finish(_) => {}
                Work::RememberCaret { state, visit } => {
                    if state.is_same_visit(visit) && service.is_focused(&state)? {
                        // 宿主当前没有有效选区时跳过记录，待后续回调再试
                        let _ = service.remember_caret(&state, ec);
                        return Ok(());
                    }
                    // 该读取请求属于之前的聚焦周期，当前焦点可能仍需重新发起请求，因此唤醒更新窗口补发
                }
            }
            // 不能在当前 edit session 回调内直接发起下一个 edit session，通过更新窗口延后调度
            service.wake();
            Ok(())
        })
    }
}
