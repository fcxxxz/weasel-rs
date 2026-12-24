//! 通过宿主 TSF 线程管理器的 compartment 持久化并同步输入模式。
//!
//! 私有 compartment 仅保存输入模式本身（不含连接或组字状态），停用或析构时不清除，
//! 也不使用跨进程全局变量。标准 compartment 供宿主读写输入模式：键盘开启且转换模式包含
//! `TF_CONVERSIONMODE_NATIVE` 时为 [`Mode::Native`]，否则为 [`Mode::Ascii`]。
use super::*;
use crate::bindings::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_WEASEL_INPUT_MODE, ITfCompartment, ITfCompartmentMgr, VariantClear,
};
use mode_sync::{Action, HostMode, ModeSync, Next, Outcome, Write};
use weasel_common::input::Mode;

const MODE_COMPARTMENTS: [GUID; 2] = [
    GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
];

fn compartment(manager: &ITfThreadMgr, guid: &GUID) -> Result<ITfCompartment> {
    let compartments: ITfCompartmentMgr = manager.cast()?;
    unsafe { compartments.GetCompartment(guid) }
}

/// 在同一次激活内读写 compartment；每次短持 `thread_mgr` 并在操作后校验 `generation`。
struct Compartments<'a> {
    service: &'a TextService,
    generation: u64,
}

impl Compartments<'_> {
    fn get(&self, guid: &GUID) -> Result<(ITfCompartment, TfClientId)> {
        let (manager, tid) = {
            let registration = self.service.registered(self.generation)?;
            (registration.thread_mgr.clone(), registration.client_id)
        };
        let (Some(manager), Some(tid)) = (manager, tid) else {
            return Err(Error::from_hresult(boundary::E_FAIL));
        };
        Ok((compartment(&manager, guid)?, tid))
    }

    fn subscribe(&self, guid: &GUID, owner: &IUnknown) -> Result<()> {
        let source: ITfSource = self.get(guid)?.0.cast()?;
        let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, owner)? };
        let saved = self
            .service
            .registered(self.generation)
            .map(|mut registration| registration.mode_cookies.push((*guid, cookie)));
        if saved.is_err() {
            let _ = unsafe { source.UnadviseSink(cookie) };
        }
        saved
    }

    fn check(&self) -> Result<()> {
        self.service.check_generation(self.generation)
    }

    /// 读取 compartment 的 `VT_I4` 值，其他类型视为未设置。
    fn read(&self, guid: &GUID) -> Result<Option<i32>> {
        let (compartment, _) = self.get(guid)?;
        #[cfg(test)]
        super::tests::trace::read_compartment(guid)?;
        let mut value = unsafe { compartment.GetValue()? };
        let number = unsafe {
            let inner = &value.Anonymous.Anonymous;
            (inner.vt == VARTYPE(VT_I4 as u16)).then(|| inner.Anonymous.lVal)
        };
        unsafe {
            let _ = VariantClear(&mut value);
        }
        self.check()?;
        Ok(number)
    }

    fn write(&self, guid: &GUID, number: i32) -> Result<Outcome> {
        let value = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                    vt: VARTYPE(VT_I4 as u16),
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { lVal: number },
                }),
            },
        };
        let (compartment, tid) = self.get(guid)?;
        unsafe { compartment.SetValue(tid, &value).ok()? };
        self.check()?;
        Ok(Outcome::Done)
    }

    fn read_host(&self) -> Result<Outcome> {
        let open = self
            .read(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE)?
            .map(|open| open != 0);
        let needs_conversion = self
            .service
            .lock(&self.service.mode_sync)?
            .needs_conversion(open);
        let conversion = if needs_conversion {
            self.read(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)?
        } else {
            None
        };
        Ok(Outcome::Seen(HostMode { open, conversion }))
    }
}

/// 单次回调内最多执行的同步操作数，宿主反复改写时留待下次回调。
const MAX_SYNC_STEPS: usize = 16;

fn report(kind: &'static str, error: Error) {
    crate::rpc_diagnostics::report(kind, None, error);
}

impl TextService {
    /// 读取宿主保存的输入模式。读取失败只记为未知，不阻止输入。
    pub(super) fn load_input_mode(&self, generation: u64) -> Result<Option<Mode>> {
        let compartments = Compartments {
            service: self,
            generation,
        };
        let ascii = compartments
            .read(&GUID_WEASEL_INPUT_MODE)
            .unwrap_or_else(|error| {
                report("input-mode-read", error);
                None
            });
        compartments.check()?;
        let mode = match ascii {
            Some(0) => Some(Mode::Native),
            Some(1) => Some(Mode::Ascii),
            _ => None,
        };
        *self.lock(&self.mode_sync)? = ModeSync::activated(mode);
        Ok(mode)
    }

    /// 激活时订阅标准 compartment 并初始化输入模式。
    pub(super) fn attach_mode_compartments(&self, owner: &IUnknown, generation: u64) -> Result<()> {
        let compartments = Compartments {
            service: self,
            generation,
        };
        // 除非服务已停用，否则一项订阅失败不影响其余步骤
        for guid in MODE_COMPARTMENTS {
            if let Err(error) = compartments.subscribe(&guid, owner) {
                compartments.check()?;
                report("input-mode-subscribe", error);
            }
        }
        self.sync_mode(true)
    }

    pub(super) fn unadvise_mode(manager: &ITfThreadMgr, guid: &GUID, cookie: u32) -> Result<()> {
        let source: ITfSource = compartment(manager, guid)?.cast()?;
        unsafe { source.UnadviseSink(cookie) }.ok()
    }

    fn compartments(&self) -> Result<Option<Compartments<'_>>> {
        let is_registered = self.lock(&self.registration)?.thread_mgr.is_some();
        Ok(is_registered.then(|| Compartments {
            service: self,
            generation: self.generation.load(Ordering::Acquire),
        }))
    }

    /// 响应宿主对标准 compartment 的修改，向 Server 请求切换输入模式。
    pub(super) fn follow_host_mode(&self) -> Result<()> {
        if !self.activated.load(Ordering::Acquire) || !self.lock(&self.mode_sync)?.host_changed() {
            return Ok(());
        }
        self.sync_mode(false)?;
        if self.lock(&self.mode_sync)?.is_pending() {
            self.wake();
        }
        Ok(())
    }

    /// 按 [`ModeSync`] 同步 [`Session`] 与宿主模式，失败留待下次回调重试。
    pub(super) fn sync_mode(&self, may_write: bool) -> Result<()> {
        let Some(compartments) = self.compartments()? else {
            return Ok(());
        };
        for _ in 0..MAX_SYNC_STEPS {
            let settled = {
                let session = self.lock(&self.session)?;
                // 切换完成前会话仍是旧模式，不能据此写回 compartment
                session.mode().filter(|_| !session.is_switching_mode())
            };
            let Some(action) = self.lock(&self.mode_sync)?.next(settled, may_write) else {
                return Ok(());
            };
            let result = match action {
                Action::Save(mode) => {
                    compartments.write(&GUID_WEASEL_INPUT_MODE, mode.is_ascii().into())
                }
                Action::Write(Write::Open) => {
                    compartments.write(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 1)
                }
                Action::Write(Write::Conversion(flags)) => {
                    compartments.write(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, flags)
                }
                Action::Read => compartments.read_host(),
            };
            // 停用时 `ModeSync` 已重置，不能再把结果交给它
            if compartments.check().is_err() {
                return Ok(());
            }
            let target = self.lock(&self.session)?.target_mode();
            let outcome = *result.as_ref().unwrap_or(&Outcome::Failed);
            let next = self.lock(&self.mode_sync)?.finished(outcome, target);
            if let Err(error) = result {
                report("input-mode-sync", error);
            }
            match next {
                Next::Continue => {}
                Next::Stop => return Ok(()),
                Next::Request(mode) => {
                    self.lock(&self.session)?.set_mode(mode);
                    self.wake();
                }
            }
        }
        Ok(())
    }
}
