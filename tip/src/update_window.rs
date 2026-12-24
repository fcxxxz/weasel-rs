//! 在 TSF 所属线程上分派 Server 的消息与延后操作。
//!
//! 隐藏顶层窗口负责接收系统主题广播，并把需访问 TSF 的工作排入窗口消息队列；
//! 管道工作线程不直接调用宿主或 TSF。窗口及其回调状态必须在同一线程创建和销毁。
use crate::{
    bindings::*,
    service::{TextService, TextService_Impl},
};
use std::{ptr, time::Duration};
use windows_core::{ComObject, Error, IUnknownImpl, Result};
use windows_strings::{HSTRING, PCWSTR};

/// TSF 线程投递更新的窗口消息编号。
pub const UPDATE_MESSAGE: u32 = WM_APP as u32 + 23;
/// 维护定时器在 `SetTimer`/`KillTimer` 中使用的定时器标识。
pub const MAINTENANCE_TIMER: usize = 1;
/// 用于驱动 `ipc-core` 下一次超时检查的定时器标识。
const DEADLINE_TIMER: usize = 2;
const EMOJI_MESSAGE: u32 = UPDATE_MESSAGE + 1;
const THEME_MESSAGE: u32 = UPDATE_MESSAGE + 2;

/// 窗口额外存储的首个槽位用于合并主题广播。
const THEME_PENDING: i32 = 0;

/// 在 TSF 线程上承载异步通知的隐藏 Win32 窗口。
///
/// `GWLP_USERDATA` 只借用 COM 对象的地址，销毁窗口前先清除该地址。
pub struct UpdateWindow {
    /// 隐藏顶层窗口句柄；仅由创建它的 TSF 线程使用和销毁。
    pub hwnd: HWND,
    /// 保持 COM 对象存活，直到停用时窗口销毁。
    _service: ComObject<TextService>,
    /// 注册窗口类时使用的名称，析构时用于注销同一类。
    class_name: HSTRING,
}

impl UpdateWindow {
    /// 将系统表情面板快捷键排入窗口队列。
    ///
    /// 调用方应在 `EndComposition` 成功后调用，使编辑会话释放写锁后才向 Shell 注入输入。
    /// 投递失败只记录诊断，不会跨越窗口过程或 COM 边界传播错误。
    pub fn open_emoji_after_edit(&self) {
        if !unsafe { PostMessageW(Some(self.hwnd), EMOJI_MESSAGE, WPARAM(0), LPARAM(0)) }.as_bool()
        {
            crate::rpc_diagnostics::report("emoji-panel", None, std::io::Error::last_os_error());
        }
    }

    /// 设置在 `time_left` 后触发窗口回调，覆盖之前的定时计划；传入 `None` 时取消定时器。
    pub fn set_deadline(&self, time_left: Option<Duration>) {
        let Some(time_left) = time_left else {
            let _ = unsafe { KillTimer(Some(self.hwnd), DEADLINE_TIMER) };
            return;
        };
        // 毫秒数向上取整，防止定时器在截止时间之前提前触发
        let delay = u32::try_from(time_left.as_millis() + 1)
            .unwrap_or(u32::MAX)
            .max(USER_TIMER_MINIMUM as u32);
        let _ = unsafe { SetTimer(Some(self.hwnd), DEADLINE_TIMER, delay, None) };
    }

    fn is_alive(&self) -> bool {
        let target = unsafe { GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) };
        ptr::eq(target as *const TextService_Impl, &*self._service)
    }

    /// 注册并创建接收通知的隐藏顶层窗口。
    ///
    /// 必须在服务所属的 TSF 线程创建和销毁。
    pub fn new(service: ComObject<TextService>) -> Result<Self> {
        let target = ptr::from_ref(&*service);
        let name = HSTRING::from(format!("weasel-rs-tip-updates-{target:p}"));
        unsafe {
            let instance = GetModuleHandleW(None);
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                cbWndExtra: size_of::<isize>() as i32,
                hInstance: instance,
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            if RegisterClassW(&class).0 == 0 {
                return Err(Error::from_thread());
            }
            let hwnd = CreateWindowExW(
                (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as u32,
                PCWSTR(name.as_ptr()),
                PCWSTR(name.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            );
            if hwnd.0.is_null() {
                let error = Error::from_thread();
                let _ = UnregisterClassW(PCWSTR(name.as_ptr()), Some(instance));
                return Err(error);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, target as _);
            Ok(Self {
                hwnd,
                _service: service,
                class_name: name,
            })
        }
    }
}

impl Drop for UpdateWindow {
    /// 清除窗口用户数据后销毁 HWND，并注销本实例的窗口类。
    fn drop(&mut self) {
        unsafe {
            // 窗口可能已被宿主销毁，其句柄可能已分配给宿主的其他窗口。
            if self.is_alive() {
                let _ = KillTimer(Some(self.hwnd), MAINTENANCE_TIMER);
                let _ = KillTimer(Some(self.hwnd), DEADLINE_TIMER);
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
            let _ = UnregisterClassW(
                PCWSTR(self.class_name.as_ptr()),
                Some(GetModuleHandleW(None)),
            );
        }
    }
}

/// Win32 窗口过程 ABI 入口；捕获 Rust panic，绝不向系统回调栈传播异常。
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    crate::boundary::guard(None, || Ok(unsafe { dispatch(hwnd, message, wp, lp) }))
        .unwrap_or(LRESULT(0))
}

/// 处理窗口消息：主题广播只排队，维护与用户操作则在本窗口线程分派。
///
/// TSF 回调可能重入停用并销毁窗口，因此先取得服务引用；系统广播期间不直接进入
/// TSF，未知消息交还给默认窗口过程。
unsafe fn dispatch(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if is_theme_notification(message) {
        // A hidden top-level window receives broadcasts; HWND_MESSAGE does not.
        // Never call TSF synchronously while the system broadcasts settings.
        if unsafe { SetWindowLongPtrW(hwnd, THEME_PENDING, 1) } == 0
            && !unsafe { PostMessageW(Some(hwnd), THEME_MESSAGE, WPARAM(0), LPARAM(0)) }.as_bool()
        {
            unsafe { SetWindowLongPtrW(hwnd, THEME_PENDING, 0) };
        }
        LRESULT(0)
    } else if message == WM_CLOSE as u32 {
        // DefWindowProcW 会销毁窗口，此后异步更新和维护都会停止。
        LRESULT(0)
    } else if message == EMOJI_MESSAGE {
        crate::keyboard::open_emoji_panel();
        LRESULT(0)
    } else if message == UPDATE_MESSAGE
        || message == THEME_MESSAGE
        || (message == WM_TIMER as u32 && matches!(wp.0, MAINTENANCE_TIMER | DEADLINE_TIMER))
    {
        if message == WM_TIMER as u32 {
            unsafe {
                let _ = KillTimer(Some(hwnd), wp.0);
            }
        }
        if message == THEME_MESSAGE {
            unsafe { SetWindowLongPtrW(hwnd, THEME_PENDING, 0) };
        }
        let target = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TextService_Impl;
        // 同线程取出地址后立即 AddRef，允许 on_update 重入销毁窗口。
        if let Some(service) = unsafe { target.as_ref() }.map(IUnknownImpl::to_object) {
            service.on_update(&service.as_interface());
        }
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, message, wp, lp) }
    }
}

/// 识别需要延后处理的系统主题和配色广播消息。
fn is_theme_notification(message: u32) -> bool {
    message == WM_SETTINGCHANGE as u32
        || message == WM_THEMECHANGED as u32
        || message == WM_SYSCOLORCHANGE as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_destroys_the_window() -> Result<()> {
        let window = UpdateWindow::new(ComObject::new(TextService::new()))?;
        unsafe { window_proc(window.hwnd, WM_CLOSE as u32, WPARAM(0), LPARAM(0)) };
        assert!(window.is_alive());
        assert!(unsafe { DestroyWindow(window.hwnd) }.as_bool());
        assert!(!window.is_alive());
        Ok(())
    }

    #[test]
    fn theme_broadcasts_are_deferred_without_interpreting_external_pointers() {
        assert!(is_theme_notification(WM_SETTINGCHANGE as u32));
        assert!(is_theme_notification(WM_THEMECHANGED as u32));
        assert!(is_theme_notification(WM_SYSCOLORCHANGE as u32));
        assert!(!is_theme_notification(UPDATE_MESSAGE));
    }
}
