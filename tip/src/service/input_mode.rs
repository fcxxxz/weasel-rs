//! 通过宿主 TSF 线程管理器的 compartment 持久化并同步输入模式。
//!
//! 私有 compartment 仅保存输入模式本身（不含连接或组字状态），停用或析构时不清除，
//! 也不使用跨进程全局变量。标准 compartment 供宿主读写输入模式：键盘开启且转换模式包含
//! `TF_CONVERSIONMODE_NATIVE` 时为中文，否则为英文。
use super::*;
use crate::bindings::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_WEASEL_INPUT_MODE, ITfCompartment, ITfCompartmentMgr, TF_CONVERSIONMODE_NATIVE,
    VariantClear,
};
use weasel_common::input::Mode;

const MODE_COMPARTMENTS: [GUID; 2] = [
    GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
];
const NATIVE: i32 = TF_CONVERSIONMODE_NATIVE;

fn compartment(manager: &ITfThreadMgr, guid: &GUID) -> Result<ITfCompartment> {
    let compartments: ITfCompartmentMgr = manager.cast()?;
    unsafe { compartments.GetCompartment(guid) }
}

/// 读取 compartment 的 `VT_I4` 值，其他类型视为未设置。
fn read(manager: &ITfThreadMgr, guid: &GUID) -> Result<Option<i32>> {
    let mut value = unsafe { compartment(manager, guid)?.GetValue()? };
    let number = unsafe {
        let inner = &value.Anonymous.Anonymous;
        (inner.vt == VARTYPE(VT_I4 as u16)).then(|| inner.Anonymous.lVal)
    };
    unsafe {
        let _ = VariantClear(&mut value);
    }
    Ok(number)
}

/// 向指定 compartment 写入 `VT_I4` 整数；`tid` 为当前 TIP 的 TSF client ID。
fn write(manager: &ITfThreadMgr, tid: TfClientId, guid: &GUID, number: i32) -> Result<()> {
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
    unsafe { compartment(manager, guid)?.SetValue(tid, &value).ok() }
}

/// 从标准 compartment 解析当前输入模式；键盘开启但尚未设置转换模式时返回 `None`。
fn read_host_mode(manager: &ITfThreadMgr) -> Result<Option<Mode>> {
    if read(manager, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE)? == Some(0) {
        return Ok(Some(Mode::Ascii));
    }
    let conversion = read(manager, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)?;
    Ok(conversion.map(|conversion| Mode::from_ascii(conversion & NATIVE == 0)))
}

/// 将 `mode` 写入标准 compartment，同时保留全角等其他转换标志位。
///
/// 切到英文时只清除 `TF_CONVERSIONMODE_NATIVE` 而不关闭键盘，这样宿主自行关闭再打开键盘时仍能恢复原模式。
fn write_host_mode(manager: &ITfThreadMgr, tid: TfClientId, mode: Mode) -> Result<()> {
    if read_host_mode(manager)? == Some(mode) {
        return Ok(());
    }
    write_conversion(manager, tid, mode)?;
    if mode == Mode::Chinese {
        write(manager, tid, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 1)?;
    }
    Ok(())
}

fn write_conversion(manager: &ITfThreadMgr, tid: TfClientId, mode: Mode) -> Result<()> {
    let conversion =
        read(manager, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION)?.unwrap_or_default();
    let conversion = match mode {
        Mode::Chinese => conversion | NATIVE,
        Mode::Ascii => conversion & !NATIVE,
    };
    write(
        manager,
        tid,
        &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION,
        conversion,
    )
}

impl TextService {
    /// 读取宿主保存的输入模式。读取失败只记为未知，不阻止输入。
    pub(super) fn load_input_mode(&self) -> Result<Option<Mode>> {
        let manager = self.lock(&self.thread_mgr)?.clone();
        let ascii = manager
            .as_ref()
            .map(|manager| read(manager, &GUID_WEASEL_INPUT_MODE))
            .transpose()
            .unwrap_or_else(|error| {
                crate::rpc_diagnostics::report("input-mode-read", None, error);
                None
            });
        let mode = match ascii.flatten() {
            Some(0) => Some(Mode::Chinese),
            Some(1) => Some(Mode::Ascii),
            _ => None,
        };
        *self.lock(&self.remembered_mode)? = mode;
        Ok(mode)
    }

    /// 激活时开启键盘、同步当前输入模式到标准 compartment，并订阅宿主的后续修改。
    pub(super) fn attach_mode_compartments(&self, owner: &IUnknown) -> Result<()> {
        let Some((manager, tid)) = self.thread_client()? else {
            return Ok(());
        };
        self.publish_mode(|| {
            write(&manager, tid, &GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, 1)?;
            let mode = *self.lock(&self.remembered_mode)?;
            mode.map_or(Ok(()), |mode| write_host_mode(&manager, tid, mode))
        })?;
        for guid in MODE_COMPARTMENTS {
            let source: ITfSource = compartment(&manager, &guid)?.cast()?;
            let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, owner)? };
            self.lock(&self.mode_cookies)?.push((guid, cookie));
        }
        Ok(())
    }

    pub(super) fn detach_mode_compartments(&self) -> Result<()> {
        let cookies = std::mem::take(&mut *self.lock(&self.mode_cookies)?);
        self.lock(&self.requested_mode)?.take();
        let Some((manager, _)) = self.thread_client()? else {
            return Ok(());
        };
        for (guid, cookie) in cookies {
            let source: ITfSource = compartment(&manager, &guid)?.cast()?;
            unsafe {
                let _ = source.UnadviseSink(cookie);
            }
        }
        Ok(())
    }

    fn thread_client(&self) -> Result<Option<(ITfThreadMgr, TfClientId)>> {
        let manager = self.lock(&self.thread_mgr)?.clone();
        Ok(manager.zip(*self.lock(&self.keystroke_client_id)?))
    }

    /// 写入标准 compartment 期间屏蔽 `OnChange` 回调，避免把自身写入误当成宿主修改。
    fn publish_mode(&self, write: impl FnOnce() -> Result<()>) -> Result<()> {
        self.publishing_mode.store(true, Ordering::Release);
        let result = write();
        self.publishing_mode.store(false, Ordering::Release);
        result
    }

    /// 响应宿主对标准 compartment 的修改，向 Server 请求切换输入模式。
    ///
    /// Server 确认前宿主可能连续修改多次，因此除当前已知模式外，还需与在途请求的目标模式比较。
    pub(super) fn follow_host_mode(&self) -> Result<()> {
        if self.publishing_mode.load(Ordering::Acquire) || !self.activated.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some((manager, _)) = self.thread_client()? else {
            return Ok(());
        };
        let requested = *self.lock(&self.requested_mode)?;
        // 连接 Server 前转换模式可能尚未设置，此时关闭后又打开键盘表示恢复中文
        let reopened = requested.map(|_| Mode::Chinese);
        let Some(wanted) = read_host_mode(&manager)?.or(reopened) else {
            return Ok(());
        };
        let known = self.lock(&self.session)?.mode().or(requested);
        if known == Some(wanted) && requested.is_none_or(|requested| requested == wanted) {
            return Ok(());
        }
        self.request_mode(wanted)
    }

    fn request_mode(&self, wanted: Mode) -> Result<()> {
        *self.lock(&self.requested_mode)? = Some(wanted);
        self.lock(&self.session)?.request_mode(wanted);
        self.wake();
        Ok(())
    }

    /// 输入模式变化时，尽力同步写入宿主的私有和标准 compartment。
    pub(super) fn remember_input_mode(&self) -> Result<()> {
        let mode = {
            let session = self.lock(&self.session)?;
            // 旧回复也会更新会话模式，宿主的最新请求完成前不能据此写回 compartment。
            if session.is_switching_mode() {
                return Ok(());
            }
            let Some(mode) = session.mode() else {
                return Ok(());
            };
            mode
        };
        let requested = self.lock(&self.requested_mode)?.take();
        let known = self.lock(&self.remembered_mode)?.replace(mode);
        if known == Some(mode) && requested.is_none_or(|wanted| wanted == mode) {
            return Ok(());
        }
        let Some((manager, tid)) = self.thread_client()? else {
            return Ok(());
        };
        if known.is_none() && requested.is_some() {
            // 宿主可能只关闭了键盘而未设置转换模式，写入中文标志后，宿主再次打开键盘时能恢复中文
            let written = read(&manager, &GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION).and_then(
                |conversion| match conversion {
                    Some(_) => Ok(()),
                    None => self.publish_mode(|| write_conversion(&manager, tid, Mode::Chinese)),
                },
            );
            if let Err(error) = written {
                crate::rpc_diagnostics::report("input-mode-write", None, error);
            }
        }
        let written = write(
            &manager,
            tid,
            &GUID_WEASEL_INPUT_MODE,
            mode.is_ascii().into(),
        )
        .and_then(|()| self.publish_mode(|| write_host_mode(&manager, tid, mode)));
        if let Err(error) = written {
            crate::rpc_diagnostics::report("input-mode-write", None, error);
        }
        Ok(())
    }
}
