//! Windows 可执行组件共用的进程路径与生命周期原语。

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::bindings::{
    CloseHandle, CreateMutexW, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, GetLastError, HANDLE,
    HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW, SW_SHOWNORMAL, ShellExecuteW,
};
use crate::windows_security::{LocalSecurityDescriptor, RuntimeIdentity};
use windows_strings::{HSTRING, PCWSTR, w};

/// 使用 Windows Shell 的默认关联程序打开绝对文件或目录路径。
pub fn open_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Shell target must be an absolute path",
        ));
    }
    let target = HSTRING::from(path.as_os_str());
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        return Err(io::Error::other(format!(
            "ShellExecuteW failed with shell error {code}"
        )));
    }
    Ok(())
}

/// 返回当前进程映像所在目录。
///
/// 结果来自操作系统提供的当前可执行文件路径，不受进程当前工作目录影响。
///
/// # Errors
///
/// 无法取得当前可执行文件路径，或该路径没有父目录时返回错误。
pub fn executable_directory() -> io::Result<PathBuf> {
    std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("executable has no parent directory"))
}

/// `REG_SZ` 值的最大长度（含结尾 NUL，按 UTF-16 计）。
const REG_SZ_MAX_CHARS: usize = 32767;

/// 判断 `path` 是否位于 `directory` 之内（含相等）。Windows 路径不区分大小写。
fn is_within(path: &Path, directory: &Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let Some(directory) = directory.to_str() else {
        return false;
    };
    let normalize = |value: &str| {
        value
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    let path = normalize(path);
    let directory = normalize(directory);
    path == directory || path.starts_with(&format!("{directory}\\"))
}

/// 读取当前用户登记的 Rime 用户数据目录。
///
/// 安装器把用户选定的目录写入 `HKCU\Software\Weasel-RS\UserDataDir`。未登记、读取失败，
/// 或登记的不是绝对路径时返回 `None`，由调用方使用默认目录。
fn configured_user_data() -> Option<PathBuf> {
    let mut buffer = vec![0u16; REG_SZ_MAX_CHARS];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: 输出缓冲区在调用期间有效，其长度以字节计并与缓冲区一致。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Weasel-RS"),
            w!("UserDataDir"),
            RRF_RT_REG_SZ as u32,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.0 != 0 {
        return None;
    }
    user_data_from_reg_sz(&buffer, bytes as usize)
}

/// 从 `RegGetValueW` 填充的 `REG_SZ` 缓冲区解析数据目录。
///
/// `bytes` 是调用返回的数据长度；它把结尾的 NUL 也算在内，所以这里要去掉，
/// 否则路径里会混入 NUL 而无法交给任何 Win32 接口。不是绝对路径时返回 `None`。
fn user_data_from_reg_sz(buffer: &[u16], bytes: usize) -> Option<PathBuf> {
    let length = (bytes / 2).min(buffer.len());
    let value = String::from_utf16_lossy(&buffer[..length]);
    let value = value.trim_end_matches('\0').trim();
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// 当前进程使用的程序、用户数据和日志目录。
///
/// 用户数据默认位于漫游配置目录；当前用户通过安装器另行选定目录后，以登记的目录为准。
/// 日志始终位于本地应用数据目录。此结构只保存路径，不代表目录已经存在；
/// 需要目录时应调用 [`RuntimePaths::ensure`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    /// 当前组件可执行文件所在目录。
    pub executable_directory: PathBuf,
    /// Rime 用户数据目录。
    pub user_data: PathBuf,
    /// 组件日志目录。
    pub logs: PathBuf,
}

impl RuntimePaths {
    /// 根据当前可执行文件位置、进程环境和当前用户的登记解析运行时目录。
    ///
    /// 本方法只计算目录，不创建目录。未登记数据目录时要求 `APPDATA` 环境变量提供
    /// 绝对路径；`LOCALAPPDATA` 必须始终提供绝对路径。
    ///
    /// # Errors
    ///
    /// 无法定位可执行文件，或缺少有效的用户目录环境变量时返回错误。
    pub fn discover() -> io::Result<Self> {
        Self::select(
            executable_directory()?,
            std::env::var_os("APPDATA").map(PathBuf::from),
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            configured_user_data(),
        )
    }

    /// 根据明确提供的输入纯计算目录布局。
    ///
    /// `user_data_override` 是当前用户登记的数据目录。安装目录只允许管理员写入，
    /// 因此落在其中的登记会被忽略，改用默认目录。
    fn select(
        executable_directory: PathBuf,
        appdata: Option<PathBuf>,
        local_appdata: Option<PathBuf>,
        user_data_override: Option<PathBuf>,
    ) -> io::Result<Self> {
        let user_data = user_data_override
            .filter(|path| path.is_absolute() && !is_within(path, &executable_directory));
        let user_data = match user_data {
            Some(path) => path,
            None => appdata
                .filter(|path| path.is_absolute())
                .ok_or_else(|| io::Error::other("APPDATA must be set to an absolute directory"))?
                .join("Weasel-RS")
                .join("Rime"),
        };
        let logs = local_appdata
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("LOCALAPPDATA must be set to an absolute directory"))?
            .join("Weasel-RS")
            .join("Logs");
        Ok(Self {
            executable_directory,
            user_data,
            logs,
        })
    }

    /// 创建用户数据目录和日志目录（若它们尚不存在）。
    ///
    /// # Errors
    ///
    /// 创建任一目录失败时返回底层 I/O 错误。
    pub fn ensure(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.user_data)?;
        std::fs::create_dir_all(&self.logs)
    }
}

/// 表示当前组件持有单实例互斥体的 RAII 守卫。
///
/// 该类型拥有底层 Win32 句柄，并在丢弃时关闭句柄。互斥体只用于检测对象是否
/// 已存在，不由任何线程取得所有权，因此释放时无需调用 `ReleaseMutex`。
pub struct SingleInstance {
    handle: HANDLE,
}

/// 获取单实例互斥体时可能发生的错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleInstanceError {
    /// 同一用户登录会话中已有该组件实例。
    AlreadyRunning,
    /// 创建互斥体或准备其安全属性失败，包含对应的 Win32 错误码。
    CreateFailed(u32),
}

impl std::fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another instance is already running"),
            Self::CreateFailed(error) => write!(f, "CreateMutexW failed with Win32 error {error}"),
        }
    }
}

impl std::error::Error for SingleInstanceError {}

impl SingleInstance {
    /// 根据当前进程的 Windows 用户和登录会话身份获取组件互斥体。
    ///
    /// `component` 会成为内核对象名称的一部分，必须符合
    /// [`RuntimeIdentity::mutex_name`] 的命名约束。
    ///
    /// # Errors
    ///
    /// 若无法读取当前进程身份、构造安全描述符或创建互斥体，则返回
    /// [`SingleInstanceError::CreateFailed`]；若对象已存在，则返回
    /// [`SingleInstanceError::AlreadyRunning`]。
    pub fn acquire(component: &str) -> Result<Self, SingleInstanceError> {
        let identity = RuntimeIdentity::current().map_err(platform_error)?;
        Self::acquire_for(&identity, component)
    }

    /// 使用给定 Windows 身份获取组件互斥体。
    ///
    /// 调用方负责确保 `identity` 对应当前进程的预期用户和登录会话。返回的
    /// 守卫拥有互斥体句柄；守卫存活期间，同名实例无法再次成功获取。
    ///
    /// # Errors
    ///
    /// 对象名称无效、安全描述符创建失败或 Win32 互斥体创建失败时返回
    /// [`SingleInstanceError::CreateFailed`]；同名对象已存在时返回
    /// [`SingleInstanceError::AlreadyRunning`]。
    pub fn acquire_for(
        identity: &RuntimeIdentity,
        component: &str,
    ) -> Result<Self, SingleInstanceError> {
        let name = identity.mutex_name(component).map_err(platform_error)?;
        let security = LocalSecurityDescriptor::for_logon(identity).map_err(platform_error)?;
        let attributes = security.security_attributes();
        let wide = HSTRING::from(name);
        // Presence only: no thread owns this mutex and no ReleaseMutex is needed.
        let handle = unsafe {
            CreateMutexW(
                Some(&attributes),
                false,
                windows_core::PCWSTR(wide.as_ptr()),
            )
        };
        if handle.0.is_null() {
            return Err(SingleInstanceError::CreateFailed(unsafe { GetLastError() }));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS as u32 {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(SingleInstanceError::AlreadyRunning);
        }
        Ok(Self { handle })
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

unsafe impl Send for SingleInstance {}
unsafe impl Sync for SingleInstance {}

fn platform_error(error: std::io::Error) -> SingleInstanceError {
    SingleInstanceError::CreateFailed(error.raw_os_error().unwrap_or(ERROR_INVALID_PARAMETER) as u32)
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn selects_installed_paths_without_touching_directories() {
        let base = std::env::temp_dir().join("weasel-path-selection-only");
        let installed = RuntimePaths::select(
            base.clone(),
            Some(base.join("roaming")),
            Some(base.join("local")),
            None,
        )
        .unwrap();
        assert_eq!(installed.user_data, base.join("roaming/Weasel-RS/Rime"));
        assert_eq!(installed.logs, base.join("local/Weasel-RS/Logs"));
        assert!(RuntimePaths::select(base.clone(), Some(base.clone()), None, None).is_err());
        assert!(
            RuntimePaths::select(base.clone(), Some(base), Some("relative".into()), None).is_err()
        );
    }

    #[test]
    fn installed_data_uses_roaming_directory() {
        let roaming = PathBuf::from(r"C:\Users\测试\AppData\Roaming");
        let local = PathBuf::from(r"C:\Users\测试\AppData\Local");
        assert_eq!(
            RuntimePaths::select(
                PathBuf::from(r"C:\Program Files\Weasel-RS"),
                Some(roaming.clone()),
                Some(local),
                None,
            )
            .unwrap()
            .user_data,
            roaming.join("Weasel-RS").join("Rime")
        );
    }

    #[test]
    fn user_data_does_not_fall_back_to_install_directory() {
        let directory = PathBuf::from(r"C:\Program Files\Weasel-RS");
        let local = Some(PathBuf::from(r"C:\Users\测试\AppData\Local"));
        assert!(RuntimePaths::select(directory.clone(), None, local.clone(), None).is_err());
        assert!(RuntimePaths::select(directory, Some("relative".into()), local, None).is_err());
    }

    #[test]
    fn configured_user_data_replaces_roaming_directory() {
        let local = PathBuf::from(r"C:\Users\测试\AppData\Local");
        let configured = PathBuf::from(r"D:\rime\Rime");
        let paths = RuntimePaths::select(
            PathBuf::from(r"C:\Program Files\Weasel-RS"),
            None,
            Some(local.clone()),
            Some(configured.clone()),
        )
        .unwrap();
        assert_eq!(paths.user_data, configured);
        assert_eq!(paths.logs, local.join("Weasel-RS").join("Logs"));
    }

    #[test]
    fn configured_user_data_inside_install_directory_is_ignored() {
        let directory = PathBuf::from(r"C:\Program Files\Weasel-RS");
        let roaming = PathBuf::from(r"C:\Users\测试\AppData\Roaming");
        let local = PathBuf::from(r"C:\Users\测试\AppData\Local");
        for configured in [
            r"C:\Program Files\Weasel-RS\Rime",
            r"c:\program files\weasel-rs",
            r"C:/Program Files/Weasel-RS/Rime",
            "relative",
        ] {
            let paths = RuntimePaths::select(
                directory.clone(),
                Some(roaming.clone()),
                Some(local.clone()),
                Some(configured.into()),
            )
            .unwrap();
            assert_eq!(paths.user_data, roaming.join("Weasel-RS").join("Rime"));
        }
        // 被忽略的登记不能让数据目录退回安装目录。
        let inside = Some(PathBuf::from(r"C:\Program Files\Weasel-RS\Rime"));
        assert!(RuntimePaths::select(directory, None, None, inside).is_err());
    }

    #[test]
    fn registry_value_never_keeps_its_terminator() {
        let value: Vec<u16> = r"D:\rime\Rime".encode_utf16().collect();
        let expected = Some(PathBuf::from(r"D:\rime\Rime"));
        assert_eq!(user_data_from_reg_sz(&value, value.len() * 2), expected);
        // RegGetValueW 的返回长度包含结尾的 NUL；混入路径的 NUL 会让所有 Win32 调用失败。
        let terminated = value.iter().copied().chain(Some(0)).collect::<Vec<_>>();
        assert_eq!(
            user_data_from_reg_sz(&terminated, terminated.len() * 2),
            expected
        );
        let relative: Vec<u16> = "relative".encode_utf16().collect();
        assert_eq!(user_data_from_reg_sz(&relative, relative.len() * 2), None);
        assert_eq!(user_data_from_reg_sz(&[], 0), None);
    }
}
