# 小狼毫 RS 输入法

基于 中州韵输入法引擎 / Rime Input Method Engine 的 Windows 输入法

项目主页：[https://rime.im](https://rime.im)

项目使用 [BSD-3-Clause](LICENSE) 开源许可，

本项目基于诸多开源组件及技术，其许可清单见 [第三方许可清单](THIRD-PARTY-LICENSES.txt)。

## 下载安装

1. 打开 [本仓库的安装包下载页](https://github.com/fcxxxz/weasel-rs/releases/latest)，在 **Assets** 中下载与系统匹配的完整版。常见的 Intel 或 AMD 电脑选以 `-x64-setup.exe` 结尾的文件。`.sha256` 是校验文件。
2. **双击下载的安装包**，确认 Windows 的管理员权限提示。阅读并接受许可协议后，按向导继续。
3. **安装目录**用于存放程序。首次安装建议保留默认位置 `C:\Program Files\Weasel-RS`，也可以点“浏览”选择其他空文件夹。升级时自动沿用原安装目录。
4. **数据目录**用于保存当前 Windows 用户的 Rime 词典、输入方案和配置。默认位置为 `%APPDATA%\Weasel-RS\Rime`。如果要使用其他位置已有的词典和配置，点“浏览”选中存放它们的文件夹。升级时可点“恢复原目录”撤销本次选择。**更换目录不会自动复制旧数据**，卸载也会保留数据。
5. 保留默认组件，点“安装”。如果向导询问是否启用系统界面候选框，可按需选择。安装完成后，按 **Win + 空格** 切换到小狼毫 RS。如果向导提示重启，请先保存工作并重启电脑。

完整版已包含所需的 VC++ 运行库。安装器会自动安装依赖、注册输入法并启动服务。更新时下载本仓库的新安装包，双击覆盖安装即可。本版默认关闭上游自动更新。

### 系统界面候选框

在默认安装位置，启用此选项可改善开始菜单等系统界面的候选框显示。安装器会将一张本机自签名证书加入受信任的根证书库，并为候选框程序启用 UIAccess。选择“否”也能正常安装。

如果将程序安装在 Program Files 和 Windows 目录之外，向导会跳过此选项。为保护程序文件，安装器会将该目录设为仅管理员和 SYSTEM 可写，普通用户只读。

## 使用与配置

软件适用于 Windows 10（1809 版本及以上）和 Windows 11，部分功能需要 Windows 10 1903 或更新版本。

右键输入法状态指示器（或在设置中开启托盘图标后，右键系统*托盘区* Rime 图标），
可通过设置 / 用户文件夹对小狼毫及 Rime 输入引擎进行自定义配置。

Rime 配置决定输入法的输入方案与交互，见 [Rime定制指南](https://github.com/rime/home/wiki/CustomizationGuide) 进行配置。

小狼毫配置决定输入法的外观、与操作系统和应用的交互方式，见程序附带【设置】应用或源码中的配置文件 schema 进行配置。

小狼毫 RS **不兼容** 小狼毫 (C/C++版) 的配置文件 (weasel.yaml/weasel.custom.yaml) 。

## 自定义皮肤

小狼毫通过 wasm 提供自定义皮肤接口，但目前并不保证接口稳定。
`themes/wasm/` 下包括 SDK 及自带主题源码，可供参考。

## 自动构建与上游同步

推送到 `master` 后，GitHub Actions 会运行 Windows 测试，构建 x64 和 ARM64 的完整版、Mini 版，并校验安装包。全部通过后自动发布带独立版本号的 [Release](https://github.com/fcxxxz/weasel-rs/releases)。拉取请求只做检查和构建。

[上游同步](https://github.com/fcxxxz/weasel-rs/actions/workflows/sync-upstream.yml) 每小时检查一次 `ksqsf/weasel-rs` 的 `master`。有新提交时先在临时分支合并，测试和打包通过后再更新主分支并发布。同步时保留本仓库的 `.github/workflows/`，上游对该目录的改动会单独提示审核。

合并成功、拒绝合并或发布失败都会在「上游更新通知」Issue 中 @ 维护者，并附上同步记录。没有新提交或同一对提交已报告时，定时检查保持静默。可在 Actions 页面选择 **Sync upstream → Run workflow** 手动重试。

<details>
<summary>开发者选项 · 从源码构建</summary>

发布构建默认不内置更新源。如需配置自己的更新服务，可设置 `WINSPARKLE_APPCAST_URL` 和 `WINSPARKLE_PUBLIC_KEY`。传入 `-DisableUpdater` 可强制关闭自动更新。

### 开发构建

```powershell
# 首先下载构建所需要的组件
.\scripts\download_librime.ps1
.\scripts\download_vcredist.ps1
cargo build --workspace --release
```

### 发布构建

```powershell
# 构建输入法及安装包
.\scripts\build-release.ps1
.\scripts\build-installer.ps1
```

</details>
