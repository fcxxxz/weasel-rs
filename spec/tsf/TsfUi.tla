------------------------------- MODULE TsfUi -------------------------------
(***************************************************************************)
(* 支持 UILess 模式的候选列表 UIElement 生命周期与异步布局发布模型。       *)
(*                                                                         *)
(* 重点验证：                                                              *)
(*   1. 注册配对：可见前必须先调用 BeginUIElement，结束时按注册身份配对    *)
(*      调用 EndUIElement（serial 标识不同次注册，不要求系统永不复用数值）；*)
(*   2. UILess 控制权：遵循 pbShow 与 Show 切换，隐藏态下持续通过          *)
(*      UpdateUIElement 通知首次及后续内容更新；                           *)
(*   3. 异步布局新鲜度：早于 BeginUIElement 就绪或晚于 EndUIElement 到达的 *)
(*      布局采样，均不得误触发自有候选窗显示。                             *)
(***************************************************************************)
EXTENDS Naturals
CONSTANT
  Bugs      \* 故意注入的规则缺陷集合；正常验证时为空集
VARIABLES
  serial,   \* 候选列表注册会话的单调递增标识（0..2），区分前后不同次注册身份
  phase,    \* UIElement 状态："off"（未注册）、"ready"（待注册）、"shown"（可显示自有 UI）、"hidden"（UILess 隐藏）
  live,     \* 当前已成功注册且尚未 EndUIElement 的会话标识集合
  visible,  \* 自有候选窗的实际显隐
  reported, \* 宿主通过 IsShown 读到的显隐
  content,  \* 候选列表内容版本（在 1 与 2 之间交替）
  updated,  \* 最近一次通过 UpdateUIElement 通知宿主的内容版本；非隐藏态时为 0
  layout    \* 待发布的异步布局采样所属的会话标识；0 表示无待发布采样
vars == <<serial, phase, live, visible, reported, content, updated, layout>>
Init == /\ serial = 0 /\ phase = "off" /\ live = {} /\ visible = FALSE
        /\ reported = FALSE /\ content = 1 /\ updated = 0 /\ layout = 0
Active == phase \in {"shown", "hidden"}

----------------------------------------------------------------------------
\* UIElement 生命周期与内容更新

Prepare ==
  /\ phase = "off" /\ serial < 2 /\ serial' = serial + 1 /\ phase' = "ready"
  /\ UNCHANGED <<live, visible, reported, content, updated, layout>>

\* ITfUIElementMgr::BeginUIElement：pbShow = FALSE 时禁止显示自有 UI，TRUE 时允许显示。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfuielementmgr-beginuielement
\* 选择保留隐藏列表：隐藏态下首次及内容变化均通知 UpdateUIElement，结束时调用 EndUIElement。
\* 将一次成功的更新通知与对应的内容变化合并为一步；Begin 本身不直接置位 visible（需等待 Publish 或 Show）。
\* https://learn.microsoft.com/en-us/windows/win32/tsf/uiless-mode-overview
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfuielementmgr-updateuielement
Update == updated' = IF "SkipUpdate" \in Bugs THEN updated ELSE content'
Begin ==
  /\ phase = "ready" /\ phase' \in {"off", "shown", "hidden"}
  /\ live' = IF phase' = "off" THEN live ELSE live \cup {serial}
  /\ reported' = ("ReportPermission" \in Bugs /\ phase' = "shown")
  /\ UNCHANGED <<serial, visible, content, layout>>
  /\ IF phase' = "hidden" THEN Update ELSE updated' = 0
\* ITfUIElement::Show：宿主可通过 Show(FALSE) 撤销可见性。此处模拟保留列表的分支，直接结束由 End 表示。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfuielement-show
\* 模型同时覆盖 Show(TRUE) 返回前显示和稍后显示两种时序。
Show ==
  /\ Active /\ phase' \in {"shown", "hidden"}
  /\ visible' \in IF phase' = "hidden" THEN {FALSE} ELSE {visible, TRUE}
  /\ reported' = IF "ReportRequest" \in Bugs THEN phase' = "shown" ELSE visible'
  /\ UNCHANGED <<serial, live, content, layout>>
  /\ IF phase' = "hidden" THEN Update ELSE updated' = 0
Change ==
  /\ Active /\ content' = 3 - content
  /\ IF phase = "hidden" THEN
       IF "MissChange" \in Bugs THEN UNCHANGED updated ELSE Update
     ELSE updated' = 0
  /\ UNCHANGED <<serial, phase, live, visible, reported, layout>>
End ==
  /\ Active /\ phase' = "off" /\ visible' = FALSE /\ reported' = FALSE /\ updated' = 0
  /\ live' = IF "SkipEnd" \in Bugs THEN live ELSE live \ {serial}
  /\ UNCHANGED <<serial, content, layout>>

----------------------------------------------------------------------------
\* 异步布局取样与发布

\* 产品契约：异步布局可早于 BeginUIElement 就绪（ready 阶段），也可能晚于 EndUIElement 才发布。
Sample ==
  /\ phase # "off" /\ layout = 0 /\ layout' = serial
  /\ UNCHANGED <<serial, phase, live, visible, reported, content, updated>>
Publish ==
  /\ layout # 0 /\ layout' = 0
  /\ \/ UNCHANGED <<visible, reported>>
     \/ /\ layout = serial \/ "OldUI" \in Bugs
        /\ phase = "shown" \/ "IgnoreHide" \in Bugs
        /\ visible' \in BOOLEAN
        /\ reported' = IF "StaleReport" \in Bugs THEN reported ELSE visible'
  /\ UNCHANGED <<serial, phase, live, content, updated>>
Spec == Init /\ [][Prepare \/ Begin \/ Show \/ Change \/ End \/ Sample \/ Publish]_vars

----------------------------------------------------------------------------
\* 安全性（Safety）

\* BeginUIElement 与 EndUIElement 严格按会话身份配对，不泄漏或遗漏注销。
Paired == live = (IF Active THEN {serial} ELSE {})
\* 自有 UI 仅在已注册且允许显示（shown）时才可呈现。
Controlled == visible => phase = "shown" /\ serial \in live
\* ITfUIElement::IsShown 返回实际显隐。pbShow 为 TRUE 时仍可能尚未显示。
\* https://learn.microsoft.com/en-us/windows/win32/tsf/uiless-mode-overview
ReportsVisibility == Active => (reported = visible)
\* 处于隐藏态时，宿主侧收到的更新版本始终与当前候选内容一致。
HiddenUpdated == phase = "hidden" => updated = content
\* 过期或未获显示许可的布局采样不能改变候选窗显隐。
CurrentLayout == [][layout # 0 /\ layout' = 0 /\ visible' # visible =>
                    layout \in live /\ phase = "shown"]_vars

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认隐藏态同步与跨会话过期布局场景均可到达。
NeverHidden == ~(layout # 0 /\ phase = "hidden" /\ updated = content)
NeverReused == ~(phase = "shown" /\ layout # 0 /\ layout # serial)
NeverShownByLayout == [][~(Publish /\ ~visible /\ visible')]_vars
NeverImmediate == [][~(Show /\ phase = "hidden" /\ phase' = "shown" /\ visible')]_vars
NeverHiddenByShow == [][~(Show /\ visible /\ phase' = "hidden" /\ ~visible')]_vars
NeverDeferredShow == [][~(Publish /\ phase = "shown" /\ layout = serial /\ ~visible /\ ~visible')]_vars

\* 仅用于可达性检查：从隐藏列表发出 Show(TRUE)，随后通过 Publish 显示。
PendingSpec == Init /\ [][Prepare \/ (Begin /\ phase' = "hidden") \/ (Show /\ ~visible')
                          \/ Sample \/ Publish]_vars
=============================================================================
