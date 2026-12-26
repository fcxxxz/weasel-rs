//! 由 `weasel-server.exe` 子进程执行、需要独占 Rime 用户数据目录的维护任务。

/// Broker 与 Server 共同识别的维护任务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RimeTask {
    /// 调用 librime 的 `deploy`，重新编译配置与词典。
    Deploy,
    /// 调用 librime 的 `sync_user_data`，备份配置文件并与同步目录合并用户词典。
    Sync,
}

impl RimeTask {
    pub const ALL: [Self; 2] = [Self::Deploy, Self::Sync];

    /// 日志组件名与文件名中使用的标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Sync => "sync",
        }
    }

    /// 界面上显示的任务名称。
    pub fn label(self) -> &'static str {
        match self {
            Self::Deploy => "部署",
            Self::Sync => "同步",
        }
    }

    /// 让 `weasel-server.exe` 直接执行任务的参数。
    pub fn argument(self) -> &'static str {
        match self {
            Self::Deploy => "--deploy",
            Self::Sync => "--sync",
        }
    }

    /// 让 `weasel-server.exe` 显示进度窗口，并由其另起进程执行任务的参数。
    pub fn ui_argument(self) -> &'static str {
        match self {
            Self::Deploy => "--deploy-ui",
            Self::Sync => "--sync-ui",
        }
    }
}
