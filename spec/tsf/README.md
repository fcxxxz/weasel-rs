# TSF 交互规约

本目录用 TLA+ 检查 TIP 与 Windows TSF 及 v2 输入协议（`spec/ipc-v2/`）的交互。TSF / Win32 API 的文档链接标在对应动作旁。

## 模块概览

| 模块 | TSF 接口约定 | 小狼毫实现的验证目标 |
|---|---|---|
| [TsfIpc](TsfIpc.tla) | 同步请求可能失败，异步请求等待授锁。context 销毁前未获锁的请求不再执行。宿主拒绝 `StartComposition` 时可返回 `S_OK` 和空指针。 | 检查旧 visit 的写请求、遗留 composition 清理、整批交付、对 `WeaselIpc` 和 `InputMethod` 的精化及自稳定。 |
| [TsfCallbacks](TsfCallbacks.tla) | 只读会话内不可升级写锁。处理 `OnEndEdit`、`OnLayoutChange`、`OnStatusChange` 时同步读写请求会失败。需要在 `OnEndEdit` 中请求修改时必须异步。 | 检查本地锁的非阻塞重入、按键等待预算、死锁与 `NoSpin`。 |
| [TsfKeys](TsfKeys.tla) | 预检决定是否继续调用 `KeyDown` 或 `KeyUp`，正式回调的结果决定是否透传。 | 检查每条按下消息只派发一次，以及 auto-repeat 和释放事件在 `KeyPair` 上的配对。 |
| [TsfGeometry](TsfGeometry.tla) | 文字矩形、裁剪标志、可见视图和 DPI 转换结果。 | 纯运算，给出定位结果和该结果能否保留。 |
| [TsfLayout](TsfLayout.tla) | 取样时记录版本快照，发布前核对，宿主可丢弃取样或结束 composition。 | 管理待发布取样和位置缓存，不读取 IPC 状态。 |
| [TsfSystem](TsfSystem.tla) | `GetTextExt` 返回屏幕坐标，未布局可返回 `TS_E_NOLAYOUT`。布局通知可与编辑、失焦、取消交错。 | 组合 `TsfIpc` 和 `TsfLayout`，检查发布新鲜度、坐标系和缓存生命周期，以及向 `HostSpec` 和协议 `Spec` 的投影。 |
| [TsfLifetime](TsfLifetime.tla) | context 栈最多两层，仅与栈顶交互。同一 context 的异步请求按接收顺序执行。`Deactivate` 返回前释放所有 `ptim` 引用，停用前未获锁的请求不再执行。 | 检查初始化回滚、延迟清理期间禁止重启、栈顶变化后丢弃旧 visit 的请求。 |
| [TsfUi](TsfUi.tla) | 显示前调用 `BeginUIElement`。遵循 `pbShow` 和 `Show`，保留隐藏列表时发送更新，结束时调用 `EndUIElement`。 | 检查过期的异步布局不会触发显示。获准显示时仍可推迟显示。 |

## 建模边界与约定

- **逻辑输出与实际交付**：`TsfIpc` 中的 `doc` 记录协议层面的逻辑结果，`delivered` 仅统计聚焦期间实际交付给宿主的输入（不含失焦 `Blur` 在逻辑文档中保留的原始输入 `raw`）。`shown` 按输入 seq 记录已建立的 composition，独立于文档字符数，允许零长度范围。
- **建立 composition 被拒**：无论是写入前被拒（`composition`），还是写入正文后为新 `preedit` 重建被拒（`restart`），`NoPhantom` 都要求 `shown` 为空。写入前被拒时正文与队列不变；写入后重建被拒时已写正文不变，`WholeGrant` 仍要求整批交付。模型不规定重试策略。
- **原子步与观察粒度**：`EmitThenPass` 沿用 `WeaselIpc` 的原子步骤，将“当场同步获锁写入 + 原生放行按键”合并为一步；`InlineBatch` 检查提交顺序，但不单独观测该步内部的 edit cookie。检查范围止于 Text Service 与 TSF 的交互边界，不含宿主接收字符后的二次转发或最终正文保存。
- **自稳定的损坏范围**：`shown` 同时抽象了宿主 composition、TIP 持有的 `ITfComposition` 与状态机显示记录；`stabilize/shown` 仅覆盖显示记录丢失，不涵盖仅 `ITfComposition` 丢失。`stabilize/edits` 假设宿主丢弃请求时会释放 `ITfEditSession`，不建模已受理却长期不执行的宿主。
- **DPI 坐标样例**：`TsfSystem` 仅使用 96 DPI 主屏与主屏左侧 144 DPI 副屏两组样例验证坐标来源及转换失败时整体回退为原始矩形的逻辑，不验证 Windows 自身的 DPI 换算算法。
- **独立建模限制**：引入模块定义不会自动组合行为，实际交错由顶层的初始谓词和下一步动作决定。独立模型未验证实际 COM 调用、宿主内部行为或任意跨线程交互均无死锁。

## 布局输入的枚举范围

[MCGeometry](MCGeometry.tla) 将每组输入和前态作为一个初始状态，独立检查 `TsfGeometry` 的定位决策。[MCLayout](MCLayout.tla) 用相同样本驱动 `TsfLayout` 的动作。两个检查模型都不加载 `TsfIpc`。

`TsfSystem` 引入 `TsfIpc` 的 `HostInit` 和 `HostNext`，用 `INSTANCE TsfLayout` 连接布局状态。它将 visit、版本、内容和视图修订号组成快照，并在失焦或结束 composition 时同步清空布局。`layout/change` 和 `layout/update` 检查组合行为，`CacheScope` 和 `CacheTransition` 分别检查缓存所属的 composition 及取样前后的缓存变化。丢弃旧取样和发布隐藏结果是两种不同的观测。

- `layout/geometry` 穷举起点各轴 −2 到 2、宽高各 0 到 3、视图各边 −1 到 1 的全部正面积矩形及全零视图，交叉两种裁剪标志和两种前态，共 16,000 组。
- `layout/desktop` 检查 19,800 组桌面边界样本和 1,620 组防御性样本（包括反向文本、零面积及反向视图），可与 Windows TIP [双向比对](../../verification/tsf/README.md#候选窗定位)。两个集合有重叠。未枚举的值不能据此判定为 TSF 禁止。
- `RetainVerified` 在第二步后加入固定的第三次越界通知。只有此前已验证且仍有效的文本锚点可以保留。`fault/cache-hidden` 将隐藏的反向零高矩形误记为可用，必须在第三步检出。
- `reach/stardew` 复现一次已通过前置检查的 WinDbg 观测。中文主语言、内部候选索引和默认 composition 样式是样本背景。公开的 [CANDIDATEFORM](https://learn.microsoft.com/en-us/windows/win32/api/imm/ns-imm-candidateform) 索引范围为 0 到 3。模型不推断 MSCTF 内部路径的充分条件，也不要求其他宿主满足它们。视图取 2560×1600 是测试假设。
- `fault/point-only` 和 `fault/clipped` 分别注入宽度和裁剪限制，都应违反 `VisibleFallback`。

### 连续定位

`layout/history` 从空缓存出发，每次只选取与当前缓存位匹配的输入。发布后记录位置来源（隐藏、普通文本、文字点、视图角点或保留），再开始下一轮。丢弃未完成的取样不改变缓存，结束 composition 则清空缓存。`VerifiedOnly` 检查缓存与来源一致，`CurrentDecision` 检查当前决策。TLC 穷举可达状态直至不再产生新状态，无需指定通知次数。此模型抽象了具体旧坐标和 IPC 调度。

`fault/cache-corner` 与 `fault/anchor-leak` 分别注入错误缓存视图角点和跨 composition 保留。`reach/retain-twice` 用于确认连续两次保留可达。Windows 测试 `layout_history` 随机生成 1 到 64 次通知，混入两类读取失败，逐步核对可观测结果。`layout_recovery` 另检查连续保留后重新开始 composition 的首次定位。

## 运行检查

运行依赖 Python 3.10+、Java 以及 `tla2tools.jar`（默认路径 `/usr/local/lib/tla2tools.jar`，可通过环境变量 `TLA2TOOLS` 指定）。在仓库根目录执行：

```sh
python3 spec/tsf/check.py --list
python3 spec/tsf/check.py
python3 spec/tsf/check.py --keep callback/ fault/lock
python3 spec/tsf/check.py layout/history fault/cache-corner fault/anchor-leak reach/retain-twice
cargo test --locked -p weasel-tip --lib layout_ -- --test-threads=1
```

[tsf_cases.py](tsf_cases.py) 按场景为每项检查设置有限边界，用例分为五类：

- **安全性检查**（`ipc/`、`callback/`、`keys/`、`layout/`、`lifetime/`、`ui/`）：验证对应模块的不变式、动作性质与精化关系成立。
- **活性检查**（`live/`）：仅对已获准的本地回调和协议任务施加公平性，不假设宿主必然授锁或 Server 必然应答。
- **自稳定检查**（`stabilize/`）：注入单次暂态损坏（连接状态、`preedit`、显示记录或排队写请求），验证 `Stabilizes` 与 `ShownStabilizes`；假设故障停止后 Server 恢复响应、宿主最终授锁并接受 composition。
- **可达性探针**（`reach/`）：要求 TLC 找到目标状态或动作的反例，防止安全性检查因关键场景不可达而空过。
- **缺陷注入**（`fault/`）：刻意破坏单条规则，要求精准命中指定性质或真正的 TLC 死锁。

使用 `--keep` 可保留临时目录中的 `.cfg` 配置、TLC 日志及反例轨迹，便于排查。
