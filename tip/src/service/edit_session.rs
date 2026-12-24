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

/// edit session 的优先级用途；名额紧张时优先保留高优先级用途。
#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Auxiliary,
    Layout,
    Write,
    Urgent,
}

impl Purpose {
    /// 允许申请该用途时的存活对象上限。
    pub(super) const fn limit(self) -> usize {
        context::MAX_CONTEXTS
            * match self {
                Self::Auxiliary => 4,
                Self::Layout => 5,
                Self::Write => 6,
                Self::Urgent => 8,
            }
    }
}

/// 单个 COM 对象的名额，析构时归还（按存活数而非请求数限制，防止宿主取消后长期持有）。
pub(super) struct Permit(Arc<AtomicUsize>);

impl Permit {
    /// 名额用完时返回 `None`，调用方按宿主拒绝请求处理。
    pub(super) fn acquire(live: &Arc<AtomicUsize>, purpose: Purpose) -> Option<Self> {
        let limit = purpose.limit();
        live.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < limit).then_some(count + 1)
        })
        .is_ok()
        .then(|| Self(live.clone()))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) enum Work {
    /// 异步写入队列中的编辑内容；记录提交时的 [`Visit`] 以忽略过期回调，且在执行或销毁前不会为同一 context 重复提交请求。
    Scheduled(Visit),
    /// 同步写入队列中的编辑内容（配合 `TF_ES_SYNC` 使用）。
    Immediate(Visit),
    /// 结束并清理队列中指定的残留 composition。
    Finish(ITfComposition),
    /// 读取并记录上下文获得焦点时的初始插入点位置，供后续检测用户是否主动移动了光标。
    RememberCaret(Visit),
}

#[implement(ITfEditSession, windows_core::imp::IWeakReferenceSource, Agile = false)]
pub(super) struct HostEdit {
    /// 指向所属 [`TextService`] 的原始指针，生命周期由 `owner` 持有的 COM 引用保证。
    service: *const TextService,
    work: Mutex<Option<Work>>,
    owner: IUnknown,
    /// `None` 表示名额已用完，此时只用于撤销请求标记，不能提交给宿主。
    permit: Option<Permit>,
    _module: ModuleLease,
}

boundary::no_weak_reference!(HostEdit_Impl);

impl Work {
    fn purpose(&self) -> Purpose {
        match self {
            Self::Scheduled(_) => Purpose::Write,
            Self::Immediate(_) | Self::Finish(_) => Purpose::Urgent,
            Self::RememberCaret(_) => Purpose::Auxiliary,
        }
    }
}

impl HostEdit {
    pub fn new(service: &TextService, work: Work, owner: &IUnknown) -> Self {
        let permit = Permit::acquire(&service.live_sessions, work.purpose());
        Self {
            service,
            work: Mutex::new(Some(work)),
            owner: owner.clone(),
            permit,
            _module: ModuleLease::new(),
        }
    }

    pub fn is_permitted(&self) -> bool {
        self.permit.is_some()
    }
}

impl Drop for HostEdit {
    fn drop(&mut self) {
        boundary::cleanup(|| self.withdraw());
    }
}

impl HostEdit {
    /// 放弃尚未执行的工作并清除排队标记。宿主拒绝请求后仍可能持有 edit session，不能只等析构。
    pub fn withdraw(&self) {
        let work = self
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // SAFETY: `owner` 仍持有该 COM 服务对象的有效引用。
        let service = unsafe { &*self.service };
        match work {
            Some(Work::Scheduled(visit)) => {
                visit.state.edit_requested.store(false, Ordering::Release);
                service.faulted.request_maintenance();
            }
            Some(Work::Finish(composition)) => service.finish_refused(&composition),
            Some(Work::RememberCaret(visit)) => {
                visit.state.caret_requested.store(false, Ordering::Release);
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
            _write = (!matches!(work, Work::RememberCaret(_))).then(|| WriteScope::enter(service));
            #[cfg(test)]
            let _scope = match &work {
                Work::RememberCaret(_) => Some(tests::trace::ReadScope::enter(false)),
                _ => {
                    if let Work::Scheduled(visit) | Work::Immediate(visit) = &work {
                        tests::trace::WRITE_VISIT.set(Some(visit.number));
                    }
                    tests::trace::write_granted();
                    None
                }
            };
            match work {
                Work::Scheduled(visit) => {
                    visit.state.edit_requested.store(false, Ordering::Release);
                    service.write(&visit, ec, &self.owner)?;
                }
                Work::Immediate(visit) => service.write(&visit, ec, &self.owner)?,
                // 即使 TIP 已停用或重新激活，仍需完成残留 composition 的收尾，否则它会一直卡在宿主中
                Work::Finish(composition) => {
                    if let Some(leftover) = service.take_leftover(&composition)? {
                        service.finish(leftover, ec, false, None)?;
                    }
                }
                Work::RememberCaret(visit) => {
                    visit.state.caret_requested.store(false, Ordering::Release);
                    if service.is_current(&visit)? {
                        // 宿主当前没有有效选区时跳过记录，待后续回调再试
                        let _ = service.remember_caret(&visit.state, ec);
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
