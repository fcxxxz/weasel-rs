//! 通过 TSF 的 UIElement 接口向宿主暴露候选列表，并按宿主的决定控制候选窗显隐。
//!
//! 全屏游戏等 UILess 宿主会要求隐藏外部候选窗，改从本接口读取候选自行绘制。
//! 调用 `ITfUIElementMgr` 时宿主可能同步重入，因此调用期间不能持有内部锁。
use super::*;
use crate::bindings::{
    GUID_WEASEL_CANDIDATE_LIST, ITfCandidateListUIElement, ITfCandidateListUIElement_Impl,
    ITfUIElement, ITfUIElement_Impl, ITfUIElementMgr, TF_CLUIE_COUNT, TF_CLUIE_CURRENTPAGE,
    TF_CLUIE_DOCUMENTMGR, TF_CLUIE_PAGEINDEX, TF_CLUIE_SELECTION, TF_CLUIE_STRING,
};
use weasel_common::input::proto::CandidatePage;
use windows_core::ComObject;
use windows_strings::BSTR;

pub(super) struct Published {
    /// `BeginUIElement` 返回的 UIElement ID。
    id: u32,
    list: ComObject<CandidateList>,
    failed_ends: u32,
}

impl Published {
    /// 标记列表失效。
    pub(super) fn expire(&self) {
        self.list.is_ending.store(true, Ordering::Release);
    }

    fn end(&self, manager: &ITfUIElementMgr) -> Result<()> {
        self.expire();
        unsafe { manager.EndUIElement(self.id) }.ok()
    }
}

const MAX_FAILED_ENDS: u32 = 8;
/// `UpdateUIElement` 最大重试次数（不含递归调用导致的失败）。
const MAX_UPDATES: u32 = 8;

#[implement(
    ITfCandidateListUIElement,
    windows_core::imp::IWeakReferenceSource,
    Agile = false
)]
struct CandidateList {
    state: Arc<ContextState>,
    page: Mutex<CandidatePage>,
    is_allowed: AtomicBool,
    /// Renderer 确认当前列表可见的截止时间。
    visible_until: Arc<AtomicU64>,
    /// 待通知 `UpdateUIElement` 的剩余重试次数，0 表示无待通知。
    updates_left: AtomicU32,
    /// 已失效，忽略宿主后续的 `Show` 调用。
    is_ending: AtomicBool,
    _permit: edit_session::Permit,
    _module: ModuleLease,
}

boundary::no_weak_reference!(CandidateList_Impl);

impl CandidateList {
    fn page(&self) -> Result<std::sync::MutexGuard<'_, CandidatePage>> {
        self.page
            .try_lock()
            .map_err(|_| Error::from_hresult(boundary::E_FAIL))
    }

    /// 按宿主的决定控制候选窗显隐；要求隐藏时通知 `Session` 不再显示外部候选窗。
    fn set_allowed(&self, allowed: bool) -> Result<()> {
        if self.is_ending.load(Ordering::Acquire) {
            return Ok(());
        }
        let was_allowed = self.is_allowed.swap(allowed, Ordering::AcqRel);
        if was_allowed && !allowed {
            // 宿主改为自行绘制后，从下一次 `UpdateUIElement` 开始读取候选
            self.updates_left.store(MAX_UPDATES, Ordering::Release);
        }
        self.state
            .session
            .try_lock()
            .map_err(|_| Error::from_hresult(boundary::E_PENDING))?
            .hide_candidates(!allowed);
        Ok(())
    }
}

impl ITfUIElement_Impl for CandidateList_Impl {
    fn GetDescription(&self) -> Result<BSTR> {
        boundary::guard(None, || Ok(BSTR::from("小狼毫候选列表")))
    }

    fn GetGUID(&self) -> Result<GUID> {
        Ok(GUID_WEASEL_CANDIDATE_LIST)
    }

    fn Show(&self, show: BOOL) -> Result<()> {
        boundary::guard(None, || self.set_allowed(show.as_bool()))
    }

    fn IsShown(&self) -> Result<BOOL> {
        Ok((!self.is_ending.load(Ordering::Acquire)
            && self.is_allowed.load(Ordering::Acquire)
            && self.visible_until.load(Ordering::Acquire) > weasel_common::input::uptime_ms())
        .into())
    }
}

impl ITfCandidateListUIElement_Impl for CandidateList_Impl {
    fn GetUpdatedFlags(&self) -> Result<u32> {
        Ok((TF_CLUIE_DOCUMENTMGR
            | TF_CLUIE_COUNT
            | TF_CLUIE_SELECTION
            | TF_CLUIE_STRING
            | TF_CLUIE_PAGEINDEX
            | TF_CLUIE_CURRENTPAGE) as u32)
    }

    fn GetDocumentMgr(&self) -> Result<ITfDocumentMgr> {
        boundary::guard(None, || unsafe { self.state.context.GetDocumentMgr() })
    }

    fn GetCount(&self) -> Result<u32> {
        boundary::guard(None, || Ok(self.page()?.candidates.len() as u32))
    }

    fn GetSelection(&self) -> Result<u32> {
        boundary::guard(None, || {
            let page = self.page()?;
            if page.candidates.is_empty() {
                // TSF 约定没有选中项时返回 `S_FALSE`
                return Err(Error::from_hresult(bindings::S_FALSE));
            }
            Ok(page.selected)
        })
    }

    fn GetString(&self, index: u32) -> Result<BSTR> {
        boundary::guard(None, || {
            self.page()?
                .candidates
                .get(index as usize)
                .map(|text| BSTR::from(text.as_str()))
                .ok_or_else(|| Error::from_hresult(bindings::E_INVALIDARG))
        })
    }

    /// Server 只下发当前页候选，因此这里固定只报告一页。
    fn GetPageIndex(&self, index: *mut u32, size: u32, count: *mut u32) -> Result<()> {
        boundary::guard(None, || {
            if count.is_null() {
                return Err(Error::from_hresult(E_POINTER));
            }
            // SAFETY: `count` 已判空；按 TSF 接口约定，`index` 非空时至少可写入 `size` 项。
            unsafe {
                *count = 1;
                if !index.is_null() && size > 0 {
                    *index = 0;
                }
            }
            Ok(())
        })
    }

    /// 分页大小由 Rime 的 `page_size` 决定，不支持宿主修改。
    fn SetPageIndex(&self, _index: *const u32, _count: u32) -> Result<()> {
        not_implemented()
    }

    fn GetCurrentPage(&self) -> Result<u32> {
        Ok(0)
    }
}

enum Registered {
    Asked,
    Postponed,
    /// 宿主不支持 UIElement 或 `BeginUIElement` 失败，此时仍显示候选窗。
    Unsupported,
}

impl TextService {
    /// 将当前页候选同步到 TSF UIElement，按需创建、更新或结束。
    pub(super) fn publish_candidates(&self) -> Result<()> {
        let _ = self.end_lists();
        let result = self.sync_candidates();
        let is_unsupported = matches!(result, Ok(Registered::Unsupported));
        // `set_allowed` 可能因 Session 正被占用而失败，每次同步时都补上宿主的决定。
        let list = self
            .lock(&self.registration)?
            .candidate_list
            .as_ref()
            .map(|published| published.list.clone());
        let mut session = self.lock(&self.session)?;
        session.watch_visibility(list.as_ref().map(|list| &list.visible_until));
        // 尚未通过 `BeginUIElement` 征得宿主同意时先隐藏，由 Server 把外置 preedit 改为写入文档
        let is_allowed = list.as_ref().map_or_else(
            || is_unsupported || session.candidates().is_none(),
            |list| list.is_allowed.load(Ordering::Acquire),
        );
        session.hide_candidates(!is_allowed);
        result.map(|_| ())
    }

    fn sync_candidates(&self) -> Result<Registered> {
        let page = self.lock(&self.session)?.candidates().cloned();
        let next = page.zip(self.focused_state()?);
        let current = self
            .lock(&self.registration)?
            .candidate_list
            .as_ref()
            .map(|published| (published.id, published.list.clone()));
        match (current, next) {
            (None, None) => Ok(Registered::Asked),
            (Some((id, list)), Some((page, state))) if list.state.id == state.id => {
                let is_changed = std::mem::replace(&mut *list.page()?, page.clone()) != page;
                if is_changed {
                    list.updates_left.store(MAX_UPDATES, Ordering::Release);
                }
                self.update_list(id, &list)?;
                Ok(Registered::Asked)
            }
            (_, next) => {
                self.withdraw_candidates()?;
                next.map_or(Ok(Registered::Asked), |(page, state)| {
                    self.begin_candidates(page, state)
                })
            }
        }
    }

    fn begin_candidates(
        &self,
        page: CandidatePage,
        state: Arc<ContextState>,
    ) -> Result<Registered> {
        let Some(manager) = self.ui_elements()? else {
            return Ok(Registered::Unsupported);
        };
        let visit = state.visit.load(Ordering::Acquire);
        let Some(permit) =
            edit_session::Permit::acquire(&self.live_sessions, edit_session::Purpose::Auxiliary)
        else {
            return Ok(Registered::Postponed);
        };
        let list = ComObject::new(CandidateList {
            state: state.clone(),
            page: Mutex::new(page),
            is_allowed: AtomicBool::new(true),
            visible_until: Arc::default(),
            updates_left: AtomicU32::new(0),
            is_ending: AtomicBool::new(false),
            _permit: permit,
            _module: ModuleLease::new(),
        });
        let element: ITfUIElement = list.to_interface::<ITfCandidateListUIElement>().cast()?;
        let generation = self.generation.load(Ordering::Acquire);
        let mut allowed = BOOL(1);
        let mut id = 0;
        let begun = unsafe { manager.BeginUIElement(&element, &mut allowed, &mut id) };
        if let Err(error) = begun.ok() {
            list.is_ending.store(true, Ordering::Release);
            // 递归调用时返回 `E_UNEXPECTED`，宿主仍支持 UIElement，稍后重试
            let is_recursive = error.code() == bindings::E_UNEXPECTED;
            crate::rpc_diagnostics::report("candidate-list-begin", None, error);
            if is_recursive {
                self.faulted.request_maintenance();
                return Ok(Registered::Postponed);
            }
            return Ok(Registered::Unsupported);
        }
        // 先保存 ID 再做其余检查，防止重入或后续失败导致无法 `EndUIElement`
        let is_current = self.activated.load(Ordering::Acquire)
            && state.is_same_visit(visit)
            && self.is_focused(&state).unwrap_or(false);
        // 重入期间候选可能已更新
        let latest = self
            .lock(&self.session)
            .ok()
            .and_then(|session| session.candidates().cloned());
        let mut published = Some(Published {
            id,
            list: list.clone(),
            failed_ends: 0,
        });
        if is_current
            && let Some(latest) = latest
            && let Ok(mut page) = list.page()
            && let Ok(mut registration) = self.registered(generation)
            && registration.candidate_list.is_none()
        {
            *page = latest;
            registration.candidate_list = published.take();
        }
        if let Some(published) = published {
            self.end_list(published, &manager, generation);
            return Ok(Registered::Postponed);
        }
        let _ = list.set_allowed(allowed.as_bool());
        self.update_list(id, &list)?;
        Ok(Registered::Asked)
    }

    /// 通知宿主更新候选列表；失败时留待后续重试。
    fn update_list(&self, id: u32, list: &CandidateList) -> Result<()> {
        if list.updates_left.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let Some(manager) = self.ui_elements()? else {
            return Ok(());
        };
        // 先清零再调用，避免覆盖重入产生的新通知
        let left = list.updates_left.swap(0, Ordering::AcqRel);
        if left == 0 {
            return Ok(());
        }
        let Err(error) = unsafe { manager.UpdateUIElement(id) }.ok() else {
            return Ok(());
        };
        let is_recursive = error.code() == bindings::E_UNEXPECTED;
        crate::rpc_diagnostics::report("candidate-list-update", None, error);
        let left = if is_recursive { left } else { left - 1 };
        if left > 0 && !list.is_ending.load(Ordering::Acquire) {
            list.updates_left.fetch_max(left, Ordering::AcqRel);
            self.faulted.request_maintenance();
        }
        Ok(())
    }

    fn withdraw_candidates(&self) -> Result<()> {
        {
            let mut registration = self.lock(&self.registration)?;
            if let Some(published) = registration.candidate_list.take() {
                published.expire();
                registration.ending_lists.push_back(published);
            }
        }
        self.end_lists()
    }

    /// 结束不再使用的候选列表；宿主拒绝时保留 ID 留待重试。
    fn end_lists(&self) -> Result<()> {
        let count = self.lock(&self.registration)?.ending_lists.len();
        for _ in 0..count {
            // 每次重取 manager，防止上一次调用触发 `Deactivate` 后仍持有旧引用
            let Some(manager) = self.ui_elements()? else {
                return Ok(());
            };
            let generation = self.generation.load(Ordering::Acquire);
            let Some(published) = self.lock(&self.registration)?.ending_lists.pop_front() else {
                return Ok(());
            };
            self.end_list(published, &manager, generation);
        }
        Ok(())
    }

    fn end_list(&self, mut published: Published, manager: &ITfUIElementMgr, generation: u64) {
        let Err(error) = published.end(manager) else {
            return;
        };
        crate::rpc_diagnostics::report("candidate-list-end", None, error);
        published.failed_ends += 1;
        // 重入 `Deactivate` 后旧 ID 失效
        if published.failed_ends < MAX_FAILED_ENDS
            && self.activated.load(Ordering::Acquire)
            && let Ok(mut registration) = self.registered(generation)
        {
            registration.ending_lists.push_back(published);
            self.faulted.request_maintenance();
        }
    }

    /// 停用时直接结束候选列表，不重试。
    pub(super) fn end_candidates(manager: &ITfThreadMgr, published: &Published) -> Result<()> {
        published.end(&manager.cast()?)
    }

    fn ui_elements(&self) -> Result<Option<ITfUIElementMgr>> {
        let manager = self.thread_manager()?;
        Ok(manager.and_then(|manager| manager.cast().ok()))
    }
}
