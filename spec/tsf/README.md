# TSF 交互规约

本目录包含 Windows TSF 交互边界及其与 v2 输入协议（`spec/ipc-v2/`）衔接的 TLA+ 形式化规约与模型检查套件。TSF / Win32 API 的条文链接标在对应动作旁；独立的产品策略由 Rust 性质测试验证。

## 模块概览

| 模块 | 基础规约 | 检查内容 |
|---|---|---|
| [TsfIpc](TsfIpc.tla) | `WeaselIpc` | 衔接 `WeaselIpc` 与 TSF 编辑会话：区分同步拒绝、异步 FIFO 排队、获锁执行与建立 composition；验证失焦后的过期 edit cookie 不得执行写入或修改状态，销毁前未获锁的请求不得执行，遗留 composition 的延迟清理不干扰当前上下文，且整体投影满足 `WeaselIpc!Spec` 及其对 `InputMethod` 的精化；另验证单次暂态损坏后的自稳定。 |
| [TsfCallbacks](TsfCallbacks.tla) | 独立模块 | 单个 Text Service 的同步重入调用栈：检查只读会话与通知回调内禁止同步升级写锁、`OnEndEdit` 内的修改请求必须采用异步方式（即使同步申请被拒也算违反）、本地状态锁的非阻塞重入以及按键同步等待预算；开启 TLC 死锁检测，并通过 `NoSpin` 验证调用栈非空时每步严格减少剩余工作量。 |
| [TsfKeys](TsfKeys.tla) | `KeyPair` | 对成功送达的单键消息建模 `TestKeyDown`/`KeyDown` 与 `TestKeyUp`/`KeyUp` 两阶段路由：检查按正式回调结果透传、每条按下消息恰好派发一次，以及自动重复（auto-repeat）与释放配对在 `KeyPair` 上的投影。引擎侧的 modifier 配对由 `WeaselIpc` 负责检查。 |
| [TsfLayout](TsfLayout.tla) | `TsfIpc` | 候选窗锚点矩形的取样与发布：允许取样与发送之间交错发生焦点切换、composition 更新/取消或 `OnLayoutChange` 通知；检查发布的矩形同时匹配当前 context、内容版本和屏幕布局，且两个角点属于同一坐标系。 |
| [TsfLifetime](TsfLifetime.tla) | 独立模块 | 服务的激活、初始化回滚、停用与 context 栈管理：验证 `Deactivate` 返回前释放全部 `ptim` 引用、延迟清理期间禁止重新激活、停用前未获锁的请求在重新激活后不再执行，以及单文档两层 context 栈变更后对栈顶绑定和过期回调的约束。 |
| [TsfUi](TsfUi.tla) | 独立模块 | 支持 UILess 的候选列表生命周期：验证先 `BeginUIElement` 再显示、接受 `Show` 可见性切换、保留隐藏列表时通知首次及后续 `UpdateUIElement`、`EndUIElement` 按注册身份配对，以及异步布局采样过期或处于隐藏态时不触发自有 UI 显示。 |

## 建模边界与约定

- **逻辑输出与实际交付**：`TsfIpc` 中的 `doc` 记录协议层面的逻辑结果，`delivered` 仅统计聚焦期间实际交付给宿主的输入（不含失焦 `Blur` 在逻辑文档中保留的原始输入 `raw`）。`shown` 按输入 seq 记录已建立的 composition，独立于文档字符数，允许零长度范围。
- **建立 composition 被拒**：无论是写入前被拒（`composition`），还是写入正文后为新 `preedit` 重建被拒（`restart`），`NoPhantom` 都要求 `shown` 为空。写入前被拒时正文与队列不变；写入后重建被拒时已写正文不变，`WholeGrant` 仍要求整批交付。模型不规定重试策略。
- **原子步与观察粒度**：`EmitThenPass` 沿用 `WeaselIpc` 的原子步骤，将“当场同步获锁写入 + 原生放行按键”合并为一步；`InlineBatch` 检查提交顺序，但不单独观测该步内部的 edit cookie。检查范围止于 Text Service 与 TSF 的交互边界，不含宿主接收字符后的二次转发或最终正文保存。
- **自稳定的损坏范围**：`shown` 同时抽象了宿主 composition、TIP 持有的 `ITfComposition` 与状态机显示记录；`stabilize/shown` 仅覆盖显示记录丢失，不涵盖仅 `ITfComposition` 丢失。`stabilize/edits` 假设宿主丢弃请求时会释放 `ITfEditSession`，不建模已受理却长期不执行的宿主。
- **DPI 坐标样例**：`TsfLayout` 仅使用 96 DPI 主屏与主屏左侧 144 DPI 副屏两组样例验证坐标来源及转换失败时整体回退为原始矩形的逻辑，不验证 Windows 自身的 DPI 换算算法。
- **独立建模限制**：只有显式 `EXTENDS` 或投影到协议的模块才验证对应组合行为。独立模型未验证实际 COM 调用、宿主内部行为或任意跨线程交互均无死锁。

## 运行检查

运行依赖 Python 3.10+、Java 以及 `tla2tools.jar`（默认路径 `/usr/local/lib/tla2tools.jar`，可通过环境变量 `TLA2TOOLS` 指定）。在仓库根目录执行：

```sh
python3 spec/tsf/check.py --list
python3 spec/tsf/check.py
python3 spec/tsf/check.py --keep callback/ fault/lock
```

[tsf_cases.py](tsf_cases.py) 按场景为每项检查设置有限边界，用例分为五类：

- **安全性检查**（`ipc/`、`callback/`、`keys/`、`layout/`、`lifetime/`、`ui/`）：验证对应模块的不变式、动作性质与精化关系成立。
- **活性检查**（`live/`）：仅对已获准的本地回调和协议任务施加公平性，不假设宿主必然授锁或 Server 必然应答。
- **自稳定检查**（`stabilize/`）：注入单次暂态损坏（连接状态、`preedit`、显示记录或排队写请求），验证 `Stabilizes` 与 `ShownStabilizes`；假设故障停止后 Server 恢复响应、宿主最终授锁并接受 composition。
- **可达性探针**（`reach/`）：要求 TLC 找到目标状态或动作的反例，防止安全性检查因关键场景不可达而空过。
- **缺陷注入**（`fault/`）：刻意破坏单条规则，要求精准命中指定性质或真正的 TLC 死锁。

使用 `--keep` 可保留临时目录中的 `.cfg` 配置、TLC 日志及反例轨迹，便于排查。
