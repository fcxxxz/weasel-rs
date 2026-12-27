# TSF 行为与 TLA+ 规约比对

本目录用 `TsfIpc` 和 `TsfGeometry` 规约校验 `weasel-tip` 和 `weasel-ipc-core` 导出的实际编辑观测，验证 Rust 实现与形式化模型的一致性。

## 运行方式

需要 Python 3.10+、Java 和 `tla2tools.jar`（默认 `/usr/local/lib/tla2tools.jar`，可通过环境变量 `TLA2TOOLS` 指定）。在仓库根目录执行：

| 命令 | 检查内容 | 依赖 |
|---|---|---|
| `python verification/tsf/check.py` | 比对 TIP 与 `ipc-core` 的单步编辑 | Windows 测试或 `--tip-log` |
| `python verification/tsf/check.py --core-only` | 仅比对 `ipc-core` 的单步编辑 | 仅需 Rust（可跨平台） |
| `python verification/tsf/check.py --traces` | 从 `HostInit` 匹配 TIP 的连续轨迹 | Windows 测试或 `--tip-log` |
| `python verification/tsf/check.py --layout` | 双向比对三次布局通知的定位结果 | Windows 测试或专用 `--tip-log` |
| `python verification/tsf/check.py --model` | 固定按键类型，穷举模型内全部调度 | 无需 Rust |

### 复用 Windows 导出日志

如果在非 Windows 环境运行 TLC，可在 Windows 上导出一次完整的 UTF-8 标准输出，再通过 `--tip-log` 复用于单步和连续检查。修改测试、实现或 [cases.json](cases.json) 后需重新导出：

```sh
cargo test --locked -p weasel-tip --lib export_tsf_edits -- --ignored --nocapture --test-threads=1 > tip.log
python verification/tsf/check.py --tip-log tip.log
python verification/tsf/check.py --tip-log tip.log --traces
```

### 候选窗定位

```sh
cargo test --locked -p weasel-tip --lib export_tsf_layout -- --ignored --nocapture --test-threads=1 > layout.log
python verification/tsf/check.py --layout --tip-log layout.log
```

[定位检查模型](../../spec/tsf/MCGeometry.tla) 和 TIP 测试独立枚举起点、宽高、裁剪标志、视图和前态。对每组输入，Windows 测试在同一 composition 内通过三次 `OnLayoutChange` 建立前态、重新定位，再让文本起点落在视图右下边界以检查缓存，在管道合并前记录发布矩形、隐藏或保留。脚本同时报告规约要求但 TIP 缺少的结果和 TIP 额外产生的结果。

当前共 21,420 组。增加的 1,620 组用于检查反向文本、退化视图及缓存失效。测试宿主返回空 HWND，允许两次查询之间视图移动或隐藏。零高非零宽等兼容样例来自宿主行为，TSF 文档没有穷举这些组合。定位与保留是产品策略。该检查不覆盖全部 TSF 调度、跨 DPI 转换或 Renderer 最终显隐。

`layout_recovery` 另用 Windows 回调检查 `GetTextExt` 和 `GetScreenExt` 失败后的恢复。`both_corners` 使用模拟的缩放和失败结果，检查双角点整体回退及正高度取整。两者不计入上述状态数。

## 编辑验证模式

- **单步编辑（[RustEdits.tla](RustEdits.tla)）**：直接按样本构造编辑前状态（不要求从 `HostInit` 可达），将编辑结果投影到 `TsfIpc`，检查动作是否符合 `RefuseEdit`、`DeclineComposition` 或 `EndEdit` 及对应安全性质。TIP 侧运行在真实 Windows TSF、测试用文本存储与管道 Server 上；`ipc-core` 侧穷举最多 3 项的队列组合（包含控制键和已补发队首）。
- **连续轨迹（[RustTrace.tla](RustTrace.tla)）**：在同一个 visit 内连续采集正文、composition、目标 preedit、输出队列长度、异步请求和实际拒绝阶段。脚本将字母映射为 `P`、空格映射为 `S`，按完整按键类型序列分组设置 `N` 和 `Kinds`，让 TLC 从 `HostInit` 检查 `HostSpec`、`Spec` 与 `Refines`，并确认每条轨迹的全部观测均可到达。
- **固定输入模型检查（[FixedInputs.tla](FixedInputs.tla)）**：沿用与连续轨迹相同的按键类型分组，但不引入任何 Rust 观测，直接运行 [TSF 套件](../../spec/tsf/tsf_cases.py) 中的 `safety` 性质，穷举模型内的全部调度。输入越长，状态空间增长越快。

## 添加用例

[Windows 测试](../../tip/src/service/tests/end_to_end/refinement.rs) 与 `check.py` 共用 [cases.json](cases.json)。按键记法约定：每个小写字母代表一个独立按键，同一用例内不可重复；空格表示选字上屏。测试引擎用小写显示 preedit，用大写表示上屏正文。

- **`edits`**：每个输入依次测试正常写入、同步请求被拒、首次建立 composition 被拒、过期请求四种情况；后三种场景之后还会再次授锁重试。
- **`updates`**：每一项为 `[已有 composition, 追加按键]`。例如 `["x", " y"]` 表示先显示 `x`，再按空格上屏并输入 `y`。
- **`traces`**：按名称列出连续操作序列，每一步为 `[累计按键, 宿主行为]`。每步按键必须延续上一步的前缀（前缀不变表示没有新按键），最后一步须完成待写内容。下例先拒绝建立 composition，再对原输入授锁，最后追加 `y`：

```json
"append": [["x", "composition"], ["x", "none"], ["xy", "none"]]
```

宿主行为可选值：

- `none`：正常授锁并完成写入
- `request`：拒绝同步编辑请求
- `composition`：写入前拒绝建立 composition
- `restart`：正文已提交，但拒绝重建 composition

## 局限与边界

- **轨迹匹配的证明力**：连续轨迹匹配仅说明「存在合法的模型路径可以解释此次执行」，无法证明任意 Rust 执行都满足规约。
- **队列观测精度**：TIP 侧的队列内容由已知输入和实测长度推导，无法捕捉同长度下的瞬时内容变化。
- **产品策略归属**：模型只约束协议安全，不规定重试策略。例如 `restart` 场景下（如输入 `a`、空格、`b` 后提交 `A`，但宿主拒绝重建 composition，此时 `shown` 为空而 `preedit` 仍为 `b`），模型允许再次授锁；而「只重试新 preedit、正文只提交一次」这类产品契约由 [retry_after_commit](../../tip/src/service/tests/end_to_end/properties.rs) 的 PBT 验证。
- **未覆盖范围**：不含旧范围收尾、按键等待期间的重入，以及宿主主动终止 composition 时的同步写入（`TsfIpc!Terminate` 仅建模 `Blur` 与清理，主动终止的同步写入由 `HostText!Terminate` 单独验证）。
