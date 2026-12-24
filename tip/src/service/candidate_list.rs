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
}

#[implement(ITfCandidateListUIElement)]
struct CandidateList {
    state: Arc<ContextState>,
    page: Mutex<CandidatePage>,
    is_shown: AtomicBool,
    _module: ModuleLease,
}

impl CandidateList {
    fn page(&self) -> Result<std::sync::MutexGuard<'_, CandidatePage>> {
        self.page
            .try_lock()
            .map_err(|_| Error::from_hresult(boundary::E_FAIL))
    }

    /// 按宿主的决定控制候选窗显隐；要求隐藏时通知 `Session` 不再显示外部候选窗。
    fn set_shown(&self, is_shown: bool) -> Result<()> {
        self.is_shown.store(is_shown, Ordering::Release);
        self.state
            .session
            .try_lock()
            .map_err(|_| Error::from_hresult(boundary::E_PENDING))?
            .hide_candidates(!is_shown);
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
        boundary::guard(None, || self.set_shown(show.as_bool()))
    }

    fn IsShown(&self) -> Result<BOOL> {
        Ok(self.is_shown.load(Ordering::Acquire).into())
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

impl TextService {
    /// 将当前页候选同步到 TSF UIElement，按需创建、更新或结束。
    pub(super) fn publish_candidates(&self) -> Result<()> {
        let page = self.lock(&self.session)?.candidates().cloned();
        let next = page.zip(self.focused_state()?);
        let current = self
            .lock(&self.candidate_list)?
            .as_ref()
            .map(|published| (published.id, published.list.clone()));
        match (current, next) {
            (None, None) => Ok(()),
            (Some((id, list)), Some((page, state))) if list.state.id == state.id => {
                if std::mem::replace(&mut *list.page()?, page.clone()) != page
                    && let Some(manager) = self.ui_elements()?
                {
                    let _ = unsafe { manager.UpdateUIElement(id) };
                }
                Ok(())
            }
            (_, next) => {
                self.withdraw_candidates()?;
                next.map_or(Ok(()), |(page, state)| self.begin_candidates(page, state))
            }
        }
    }

    fn begin_candidates(&self, page: CandidatePage, state: Arc<ContextState>) -> Result<()> {
        let Some(manager) = self.ui_elements()? else {
            return Ok(());
        };
        let list = ComObject::new(CandidateList {
            state,
            page: Mutex::new(page),
            is_shown: AtomicBool::new(true),
            _module: ModuleLease::new(),
        });
        let element: ITfUIElement = list.to_interface::<ITfCandidateListUIElement>().cast()?;
        let generation = self.generation.load(Ordering::Acquire);
        let mut is_shown = BOOL(1);
        let mut id = 0;
        let begun = unsafe { manager.BeginUIElement(&element, &mut is_shown, &mut id) };
        if let Err(error) = begun.ok() {
            crate::rpc_diagnostics::report("candidate-list-begin", None, error);
            return Ok(());
        }
        // 宿主可能在 `BeginUIElement` 期间重入 `Deactivate` 或再次触发本流程
        if !self.activated.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != generation
            || self.lock(&self.candidate_list)?.is_some()
        {
            let _ = unsafe { manager.EndUIElement(id) };
            return Ok(());
        }
        list.set_shown(is_shown.as_bool())?;
        *self.lock(&self.candidate_list)? = Some(Published { id, list });
        if !is_shown.as_bool() {
            // TSF 要求 `pbShow` 为 `FALSE` 时随即调用 `UpdateUIElement`，宿主据此首次读取候选
            let _ = unsafe { manager.UpdateUIElement(id) };
        }
        Ok(())
    }

    /// 结束当前 UIElement 候选列表，并恢复由 Renderer 显示候选窗。
    pub(super) fn withdraw_candidates(&self) -> Result<()> {
        let published = self.lock(&self.candidate_list)?.take();
        let Some(Published { id, list }) = published else {
            return Ok(());
        };
        if let Some(manager) = self.ui_elements()? {
            let _ = unsafe { manager.EndUIElement(id) };
        }
        list.set_shown(true)
    }

    fn ui_elements(&self) -> Result<Option<ITfUIElementMgr>> {
        let manager = self.lock(&self.thread_mgr)?.clone();
        Ok(manager.and_then(|manager| manager.cast().ok()))
    }
}
