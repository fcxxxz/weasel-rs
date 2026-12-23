//! 安装后的部署和当前用户自启动项维护在交互用户上下文中执行，避免提升权限的
//! 安装进程直接改写用户服务状态。

use std::{path::PathBuf, process::Command};

use windows_registry::CURRENT_USER;

/// 当前用户登录时运行 broker 的注册表键。
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// broker 自启动命令使用的注册表值名称。
const RUN_VALUE: &str = "小狼毫RS算法服务";
/// 登记当前用户 Rime 用户数据目录的注册表键（`HKCU` 之下）。
const DATA_KEY: &str = r"Software\Weasel-RS";
/// 登记数据目录的注册表值名称。
const DATA_VALUE: &str = "UserDataDir";

/// 获取当前 broker 可执行文件所在目录。
///
/// 若当前可执行文件没有父目录则返回错误；该目录也是安装后服务命令的工作目录。
fn executable_directory() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(std::env::current_exe()?
        .parent()
        .ok_or("broker executable has no parent directory")?
        .to_owned())
}

/// 构造带引号的 broker 自启动命令，确保含空格的安装路径作为单一路径解析。
fn startup_command(directory: &std::path::Path) -> String {
    format!("\"{}\"", directory.join("weasel-broker.exe").display())
}

/// 登记当前用户的 Rime 用户数据目录，各组件启动时都会读取这一登记。
///
/// 目录必须是绝对路径；注册表访问或写入失败时返回错误。
fn set_user_data_directory(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    if !path.is_absolute() {
        return Err("user data directory must be an absolute path".into());
    }
    let value = path
        .to_str()
        .ok_or("user data directory is not valid Unicode")?;
    CURRENT_USER
        .create(DATA_KEY)?
        .set_string(DATA_VALUE, value)?;
    Ok(())
}

/// 执行安装后部署，并登记当前用户的 broker 自启动项。
///
/// `user_data` 是安装器为当前用户选定的 Rime 用户数据目录；给出时先登记再部署。
/// 部署失败会中止并返回错误。已有的同名注册表值若仍指向当前安装目录则保留，
/// 不覆盖用户追加的参数；指向别处的值是旧版本卸载后的残留，会被替换。
/// 注册表访问或写入失败同样会返回错误。
pub(crate) fn post_install(
    user_data: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = executable_directory()?;
    if let Some(path) = user_data {
        set_user_data_directory(path)?;
    }
    let status = Command::new(directory.join("weasel-server.exe"))
        .args(["--deploy", "--silent"])
        .current_dir(&directory)
        .status()?;
    if !status.success() {
        return Err(format!("Rime deployment failed with {status}").into());
    }

    let run = CURRENT_USER.create(RUN_KEY)?;
    let expected = startup_command(&directory);
    let broker = directory.join("weasel-broker.exe").display().to_string();
    // 安装目录可以变化，而旧版本的卸载并不清理自启动项：只保留仍指向本目录的命令。
    if !run
        .get_string(RUN_VALUE)
        .is_ok_and(|command| command.contains(&broker))
    {
        run.set_string(RUN_VALUE, expected)?;
    }
    Ok(())
}

/// 移除指向当前安装目录的自启动项和数据目录登记。
///
/// 注册表键不存在时视为已清理；若同名值已被用户改成其他命令则保留该值。
/// 只清除登记，用户数据本身留在原处。
pub(crate) fn post_uninstall() -> Result<(), Box<dyn std::error::Error>> {
    let directory = executable_directory()?;
    let expected = startup_command(&directory);
    // 删除值需要写权限，而 open() 只申请读权限；也不用 create()，免得卸载反而建出空键。
    if let Ok(run) = CURRENT_USER.options().read().write().open(RUN_KEY) {
        if run.get_string(RUN_VALUE).ok().as_deref() == Some(expected.as_str()) {
            run.remove_value(RUN_VALUE)?;
        }
    }
    if let Ok(data) = CURRENT_USER.options().read().write().open(DATA_KEY) {
        if data.get_string(DATA_VALUE).is_ok() {
            data.remove_value(DATA_VALUE)?;
        }
    }
    Ok(())
}
