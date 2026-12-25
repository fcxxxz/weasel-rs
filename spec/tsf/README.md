# TSF 交互规约

本目录用 TLA+ 检查 TIP 与 Windows TSF 及 v2 输入协议（`spec/ipc-v2/`）的交互。TSF / Win32 API 的文档链接标在对应动作旁。

## 模块概览

| 模块 | TSF 接口约定 | 小狼毫实现的验证目标 |
|---|---|---|
| [TsfIpc](TsfIpc.tla) | 同步请求可能失败，异步请求等待授锁。context 销毁前未获锁的请求不再执行。宿主拒绝 `StartComposition` 时可返回 `S_OK` 和空指针。 | 检查旧 visit 的写请求、遗留 composition 清理、整批交付、对 `WeaselIpc` 和 `InputMethod` 的精化及自稳定。 |
| [TsfCallbacks](TsfCallbacks.tla) | 只读会话内不可升级写锁。处理 `OnEndEdit`、`OnLayoutChange`、`OnStatusChange` 时同步读写请求会失败。需要在 `OnEndEdit` 中请求修改时必须异步。 | 检查本地锁的非阻塞重入、按键等待预算、死锁与 `NoSpin`。 |
| [TsfKeys](TsfKeys.tla) | 预检决定是否继续调用 `KeyDown` 或 `KeyUp`，正式回调的结果决定是否透传。 | 检查每条按下消息只派发一次，以及 auto-repeat 和释放事件在 `KeyPair` 上的配对。 |
| [TsfLayout](TsfLayout.tla) | `GetTextExt` 返回屏幕坐标。文本不可见时返回 `S_OK` 和全零矩形。布局未完成时可返回 `TS_E_NOLAYOUT`。 | 在 `TsfIpc` 上检查锚点与当前 visit、内容版本和布局匹配，两个角点使用同一坐标系。全零矩形的兼容策略只在 Rust 中测试。 |
| [TsfLifetime](TsfLifetime.tla) | context 栈最多两层，仅与栈顶交互。同一 context 的异步请求按接收顺序执行。`Deactivate` 返回前释放所有 `ptim` 引用，停用前未获锁的请求不再执行。 | 检查初始化回滚、延迟清理期间禁止重启、栈顶变化后丢弃旧 visit 的请求。 |
| [TsfUi](TsfUi.tla) | 显示前调用 `BeginUIElement`。遵循 `pbShow` 和 `Show`，保留隐藏列表时发送更新，结束时调用 `EndUIElement`。 | 检查过期的异步布局不会触发显示。获准显示时仍可推迟显示。 |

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
