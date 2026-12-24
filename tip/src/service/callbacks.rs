//! 实现 TIP 对 TSF 线程管理器、文本上下文、键盘、合成和显示属性接口的回调。
//!
//! 回调参数来自宿主 COM 边界，所有可能失败的业务处理都经 `boundary::guard` 隔离，避免
//! Rust panic 或内部错误越过 ABI。回调只在对应 TSF  compartment 中使用传入接口；键盘路径在故障态
//! 直接将按键交还宿主，文档/焦点变化则更新上下文订阅与其生命周期。
use super::*;
use key_event::KeyCallback;

impl ITfTextInputProcessor_Impl for TextService_Impl {
    /// 接受 TSF 激活请求，并在 COM 边界内完成线程管理器订阅及初始状态同步。
    fn Activate(&self, ptim: Ref<'_, ITfThreadMgr>, tid: TfClientId) -> Result<()> {
        boundary::guard(Some(&self.faulted), || self.activate_tsf(ptim, tid, false))
    }

    /// 停用 TIP：返回前必须先释放线程管理器，其余清理若遇重入则延后到更新窗口重试。
    fn Deactivate(&self) -> Result<()> {
        boundary::guard(None, || {
            // 以下收尾也会调用宿主，返回前不接受重新激活
            let _deactivating = lifecycle::Raised::new(&self.deactivating);
            // 停用前尽力将当前未提交的 preedit 文本保留在输入框中，即使失败也不阻塞停用流程
            let owner = self.to_interface();
            let _ = self.focus_context(None, self.focus_serial(), &owner);
            let _ = self.finish_leftovers(&owner);
            self.deactivate_internal();
            Ok(())
        })
    }
}

impl ITfTextInputProcessorEx_Impl for TextService_Impl {
    /// 处理带安全模式标志的 TSF 激活请求。
    fn ActivateEx(&self, ptim: Ref<'_, ITfThreadMgr>, tid: TfClientId, dwflags: u32) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            self.activate_tsf(ptim, tid, dwflags & TF_TMF_SECUREMODE as u32 != 0)
        })
    }
}

impl ITfThreadMgrEventSink_Impl for TextService_Impl {
    /// 文档管理器创建时无需额外订阅，仍通过边界保护统一处理故障状态。
    fn OnInitDocumentMgr(&self, _pdim: Ref<'_, ITfDocumentMgr>) -> Result<()> {
        boundary::guard(Some(&self.faulted), || Ok(()))
    }

    /// 文档管理器销毁时移除其所有文本上下文，释放对应订阅与会话状态。
    fn OnUninitDocumentMgr(&self, pdim: Ref<'_, ITfDocumentMgr>) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            if let Some(document) = pdim.to_owned() {
                let states = self.lock(&self.contexts)?.clone();
                for state in states {
                    if unsafe { state.context.GetDocumentMgr().ok() }.as_ref() == Some(&document) {
                        self.remove_context(&state, &self.to_interface())?;
                    }
                }
            }
            Ok(())
        })
    }

    /// 焦点文档变化时选取其栈顶上下文，并更新焦点上下文关联。
    fn OnSetFocus(
        &self,
        pdimfocus: Ref<'_, ITfDocumentMgr>,
        _pdimprevfocus: Ref<'_, ITfDocumentMgr>,
    ) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            let focus = self.notice_focus();
            self.focus_document(pdimfocus.to_owned(), focus, &self.to_interface())
        })
    }

    /// 压栈时只订阅取得焦点的栈顶 context。
    fn OnPushContext(&self, _pic: Ref<'_, ITfContext>) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            self.follow_focus(self.focus_serial(), &self.to_interface())
        })
    }

    /// 上下文出栈时移除其状态，再按 TSF 当前焦点恢复订阅。
    fn OnPopContext(&self, pic: Ref<'_, ITfContext>) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            if let Some(context) = pic.to_owned()
                && let Some(state) = self.find_context(&context)?
            {
                let owner = self.to_interface();
                if let Some(focus) = self.remove_context(&state, &owner)? {
                    // OnPopContext 期间 GetTop 仍可能返回出栈对象；TSF 栈最多两层，只有栈底可能保留。
                    let base = unsafe { context.GetDocumentMgr().and_then(|doc| doc.GetBase()) };
                    self.focus_top(base.ok().filter(|base| *base != context), focus, &owner)?;
                }
            }
            Ok(())
        })
    }
}

impl ITfTextEditSink_Impl for TextService_Impl {
    /// 在宿主编辑事务结束时读取编辑记录并同步相关上下文状态。
    fn OnEndEdit(
        &self,
        pic: Ref<'_, ITfContext>,
        ecreadonly: TfEditCookie,
        peditrecord: Ref<'_, ITfEditRecord>,
    ) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            #[cfg(test)]
            let _scope = tests::trace::ReadScope::enter(true);
            self.on_host_edit(pic, ecreadonly, peditrecord)
        })
    }
}

impl ITfTextLayoutSink_Impl for TextService_Impl {
    /// 仅为当前焦点上下文请求合成布局；非焦点或已移除上下文的通知会被忽略。
    fn OnLayoutChange(
        &self,
        pic: Ref<'_, ITfContext>,
        _lcode: TfLayoutCode,
        _pview: Ref<'_, ITfContextView>,
    ) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            #[cfg(test)]
            let _scope = tests::trace::ReadScope::enter(false);
            let Some(context) = pic.to_owned() else {
                return Ok(());
            };
            let Some(state) = self.find_context(&context)? else {
                return Ok(());
            };
            if *self.lock(&self.focused_context)? != Some(state.id) {
                return Ok(());
            }
            let _ = self.request_composition_layout(&state);
            let _ = self.retry_mode_indicator_layout(&state);
            Ok(())
        })
    }
}

impl ITfKeyEventSink_Impl for TextService_Impl {
    /// 键盘焦点切换使先前 `OnTestKey` 的暂存结果失效。
    fn OnSetFocus(&self, _fforeground: BOOL) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            self.lock(&self.tested_key)?.take();
            Ok(())
        })
    }

    /// 预判按键是否由 TIP 处理；故障态不拦截按键，避免影响宿主输入。
    fn OnTestKeyDown(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        if self.faulted.load(Ordering::Acquire) {
            return Ok(BOOL(0));
        }

        boundary::guard(Some(&self.faulted), || {
            let callback = KeyCallback {
                virtual_key: wparam,
                lparam,
                released: false,
                is_test: true,
            };
            self.on_key(pic, callback, self.to_interface())
                .map(BOOL::from)
        })
    }

    /// 预判按键释放是否由 TIP 处理；与按下阶段共用暂存判定。
    fn OnTestKeyUp(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        if self.faulted.load(Ordering::Acquire) {
            return Ok(BOOL(0));
        }

        boundary::guard(Some(&self.faulted), || {
            let callback = KeyCallback {
                virtual_key: wparam,
                lparam,
                released: true,
                is_test: true,
            };
            self.on_key(pic, callback, self.to_interface())
                .map(BOOL::from)
        })
    }

    /// 处理已由测试阶段确认的按键按下，并将处理结果交还 TSF。
    fn OnKeyDown(&self, pic: Ref<'_, ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        if self.faulted.load(Ordering::Acquire) {
            return Ok(BOOL(0));
        }

        boundary::guard(Some(&self.faulted), || {
            let callback = KeyCallback {
                virtual_key: wparam,
                lparam,
                released: false,
                is_test: false,
            };
            self.on_key(pic, callback, self.to_interface())
                .map(BOOL::from)
        })
    }

    /// 处理已由测试阶段确认的按键释放；故障时按键留给宿主。
    fn OnKeyUp(&self, pic: Ref<'_, ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        if self.faulted.load(Ordering::Acquire) {
            return Ok(BOOL(0));
        }

        boundary::guard(Some(&self.faulted), || {
            let callback = KeyCallback {
                virtual_key: wparam,
                lparam,
                released: true,
                is_test: false,
            };
            self.on_key(pic, callback, self.to_interface())
                .map(BOOL::from)
        })
    }

    /// 当前没有注册保留键，因此不声明处理任何保留键通知。
    fn OnPreservedKey(&self, _pic: Ref<'_, ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        boundary::guard(Some(&self.faulted), || Ok(BOOL(0)))
    }
}

impl ITfThreadFocusSink_Impl for TextService_Impl {
    /// TSF 线程获得焦点后重新查询其焦点文档和顶层上下文。
    fn OnSetThreadFocus(&self) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            self.follow_focus(self.notice_focus(), &self.to_interface())
        })
    }

    /// TSF 线程失去焦点时清除按键预判，并解除当前上下文焦点状态。
    fn OnKillThreadFocus(&self) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            self.lock(&self.tested_key)?.take();
            self.focus_context(None, self.notice_focus(), &self.to_interface())?;
            Ok(())
        })
    }
}

impl ITfCompositionSink_Impl for TextService_Impl {
    /// 处理宿主主动终止 composition 的回调；由 TIP 自身发起的结束流程会提前清除本地引用，因此不会进入此分支。
    fn OnCompositionTerminated(
        &self,
        ecwrite: TfEditCookie,
        pcomposition: Ref<'_, ITfComposition>,
    ) -> Result<()> {
        boundary::guard(Some(&self.faulted), || {
            let _write = edit_session::WriteScope::enter(self);
            let Some(terminated) = pcomposition.to_owned() else {
                return Ok(());
            };
            self.on_composition_terminated(&terminated, ecwrite)
        })
    }
}

impl ITfActiveLanguageProfileNotifySink_Impl for TextService_Impl {
    /// 语言配置文件切换通知目前不改变服务状态。
    fn OnActivated(
        &self,
        _clsid: *const GUID,
        _guidprofile: *const GUID,
        _factivated: BOOL,
    ) -> Result<()> {
        boundary::guard(Some(&self.faulted), || Ok(()))
    }
}

impl ITfDisplayAttributeProvider_Impl for TextService_Impl {
    /// 枚举本 TIP 提供的显示属性描述对象。
    fn EnumDisplayAttributeInfo(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        boundary::guard(Some(&self.faulted), || {
            Ok(DisplayAttributeEnumerator::new().into())
        })
    }

    /// 只响应本 TIP 的显示属性 GUID，其他 GUID 按 COM 约定返回无接口错误。
    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> Result<ITfDisplayAttributeInfo> {
        boundary::guard(Some(&self.faulted), || {
            if guid.is_null() || unsafe { *guid } != GUID_WEASEL_DISPLAY_ATTRIBUTE {
                return Err(Error::from_hresult(E_NOINTERFACE));
            }
            Ok(DisplayAttributeInfo::new().into())
        })
    }
}

impl ITfCompartmentEventSink_Impl for TextService_Impl {
    /// 宿主修改标准输入模式 compartment 时，同步切换 Rime 的输入模式。
    fn OnChange(&self, _rguid: *const GUID) -> Result<()> {
        boundary::guard(Some(&self.faulted), || self.follow_host_mode())
    }
}
