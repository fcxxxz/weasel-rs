# v2 输入协议规约

本目录包含 TIP 与 Server 之间 v2 输入协议的 TLA+ 形式化规约与模型检查套件。其中 `WeaselIpc.tla` 定义了核心协议，其余模块分别用于描述顶层行为约束或验证周边子系统的边界。

```text
InputMethod      理想输入法模型：定义每个按键在用户视角下允许出现的结果
     ▲ 精化（refinement）
WeaselIpc        核心协议模型：涵盖 TIP、Server 与通信通道（不含时钟约束）
     ▲ 扩展
WeaselIpcTimed   带时钟的协议模型：验证各项超时上限，以及如何检测并恢复停滞连接
```

以下周边模块相互独立，没有代码级依赖，仅通过约定接口与核心协议衔接：

| 模块 | 覆盖范围 | 与核心协议的约定 |
|---|---|---|
| `HostText` | TIP ↔ 宿主应用：preedit 显示、文本提交与清理 | 核心协议假定 preedit 已成功显示；宿主拒绝编辑或异常终止时由本模块处理 |
| `KeyPair` | TIP ↔ 宿主应用：按键按下（key down）与释放（key up）配对 | 核心协议决定按下事件是否透传给宿主，本模块据此决定对应释放事件的处理方式 |
| `CandidateWindow` | TIP → Server → Renderer：候选窗的显示与隐藏 | 核心协议的 `Licensed` 状态决定当前会话是否拥有候选窗展示权 |
| `Visibility` | Renderer → Server → TIP 的候选窗显隐回报 | 仅接受当前显示编号的回报，沿用候选窗租期，不分配输入 seq |
| `Admission` | TIP ↔ Server：连接准入与满载时的闲置连接淘汰 | 核心协议假定连接已成功接入；会话被淘汰回收时等效于连接断开 |
| `SharedEngine` | Server 内部：多 TIP 共享引擎调度与卡死检测 | 保证 `WeaselIpcTimed` 所依赖的服务端处理延迟上界 `SrvLat` |
| `Handover` | Server 进程重启交接与用户词库所有权切换 | 对应核心协议中 `Crash` 动作所假设的新进程接管行为 |

相关文件：

- `common/proto/input.proto`：v2 协议的 Protobuf 消息定义与各字段说明。
- `suite.py`：模型检查用例集合，按上述模块分组。
- `check.py`：检查运行脚本，执行 `./check.py --list` 可列出全部检查项。

建议阅读顺序：先读 `InputMethod.tla` 了解顶层承诺，再读 `WeaselIpc.tla` 了解协议细节，其余模块按需查阅。
