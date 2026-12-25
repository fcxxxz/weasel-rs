----------------------------- MODULE TsfLayout -----------------------------
(***************************************************************************)
(* 候选窗锚点（composition 屏幕矩形）的取样与发布模型。                    *)
(*                                                                         *)
(* 仅在实际写出 preedit（shown 非空）后才查询文本范围坐标。取样与发布之间  *)
(* 可能交错发生焦点切换、composition 更新/取消或布局变化通知。             *)
(*                                                                         *)
(* 验证发出的矩形同时匹配当前输入上下文、内容版本和屏幕布局，且矩形的两个  *)
(* 角点均属于同一坐标系。Windows 的 DPI 换算函数视为黑盒，本模块仅用双屏   *)
(* 样例验证坐标来源，以及转换失败时整体回退为 GetTextExt 原始矩形的行为。  *)
(***************************************************************************)
EXTENDS TsfIpc
CONSTANT
  MaxChanges \* 允许发生的 OnLayoutChange 通知次数上限
VARIABLES
  views,     \* 初始屏幕及每次布局通知后的屏幕序列；序列长度作为布局版本号 rev，重复编号表示同屏变化
  version,   \* 当前已显示 shown 对应的协议 applied 版本号；无显示内容时为 0
  probe,     \* 待发布的坐标取样快照 <<元数据, 取样与转换结果>>；空序列表示无待发布采样
  sent       \* 最近一步 Publish 发布的记录 <<probe, 物理矩形>>（丢弃时第二项为空序列）；其余步骤重置为空序列
screen == views[Len(views)]
layoutVars == <<views, version, probe, sent>>
system == <<all, layoutVars>>
LayoutInit ==
  /\ HostInit /\ views = <<1>> /\ version = 0 /\ probe = <<>> /\ sent = <<>>

----------------------------------------------------------------------------
\* 坐标转换样例与边界计算

\* LogicalToPhysicalPointForPerMonitorDPI（hWnd、lpPoint、返回值）
\* 转换以指定窗口为准，仅在调用成功时才得到物理坐标。
\* ITfContextView::GetWnd（Remarks）允许调用成功但返回空 HWND。
\* https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-logicaltophysicalpointforpermonitordpi
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-getwnd#remarks
\* 两组样例分别对应 96 DPI 主屏与主屏左侧的 144 DPI 副屏（负 X 坐标）：
\* 双角点均转换成功时返回物理矩形；转换失败或无 HWND 时整体回退为原始矩形。
Logical(s) == IF s = 1 THEN <<80, 20, 84, 36>> ELSE <<-80, 20, -76, 36>>
Physical(s) == IF s = 1 THEN Logical(s) ELSE <<-120, 30, -114, 54>>
Unconverted == {"first", "neither", "noWnd"}
Bounds(s, result) ==
  LET r == Logical(s)
      p == Physical(s)
  IN CASE result = "both" -> p
       [] result \in Unconverted ->
            IF result = "first" /\ "HalfScaled" \in Bugs THEN <<p[1], p[2], r[3], r[4]>> ELSE r
       [] result = "noLayout" -> <<>>

----------------------------------------------------------------------------
\* 状态演进、坐标取样与发布

\* 协议及 TSF 宿主状态变化与布局查询交错执行。
\* version 仅在当前上下文成功完成写会话时同步为 applied，不随尚未显示的 Update 提前变化。
HostAction ==
  /\ HostNext
  /\ version' = IF shown' = <<>> THEN 0
                ELSE IF cookie = ctx /\ cookie' = 0 THEN applied ELSE version
  /\ UNCHANGED <<views, probe>> /\ sent' = <<>>

\* ITfTextLayoutSink::OnLayoutChange（Remarks）：默认视图仅收到 TF_LC_CHANGE。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itftextlayoutsink-onlayoutchange#remarks
\* 产品契约：一次通知即使没有换屏也让旧样本失效，不能只比较屏幕编号。
LayoutChange ==
  /\ Idle /\ Len(views) <= MaxChanges
  /\ \E next \in {1, 2} : views' = Append(views, next)
  /\ UNCHANGED <<all, version, probe>> /\ sent' = <<>>

\* ITfContext::GetActiveView 返回当前活动视图；ITfContextView::GetTextExt 需要读权限 ec，
\* 输出屏幕坐标 prc，尚未完成布局时可返回 TS_E_NOLAYOUT。
\* 窗口最小化或文本不可见时返回 S_OK 和全零矩形。TSF 未规定此时的候选窗定位策略，模型不作约束。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-getactiveview
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextview-gettextext
\* 在一次获准的只读会话内完整取样，并记录当时的状态快照与转换结果，供后续发布步骤独立核验。
\* 取样结果涵盖双角点/单角点/均未转换（both/first/neither）、未布局（noLayout）与空 HWND（noWnd）。
ReadRect(result) ==
  /\ Idle /\ shown # <<>> /\ probe = <<>>
  /\ probe' = <<[visit |-> ctx, seq |-> version, keys |-> shown, layout |-> screen, rev |-> Len(views)], result>>
  /\ UNCHANGED <<all, views, version>> /\ sent' = <<>>

\* 发布前核验快照是否仍匹配当前上下文、版本、内容、布局及取消水位；过期的采样必须丢弃。
Publish ==
  /\ Idle /\ probe # <<>> /\ probe' = <<>>
  /\ LET s == probe[1]
         current == /\ s.visit = ctx /\ s.seq = version /\ s.keys = shown
                    /\ (s.rev = Len(views) \/ ("StaleView" \in Bugs /\ s.layout = screen))
                    /\ ((s.seq > cancelSeq /\ s.keys = preedit) \/ "AfterCancel" \in Bugs)
         rect == IF (current \/ "StaleAnchor" \in Bugs) /\ "DropAnchor" \notin Bugs
                 THEN Bounds(s.layout, probe[2]) ELSE <<>>
     IN sent' = <<probe, rect>>
  /\ UNCHANGED <<all, views, version>>

LayoutNext == HostAction \/ LayoutChange \/ Publish
              \/ \E r \in {"both", "first", "neither", "noLayout", "noWnd"} : ReadRect(r)
LayoutSpec == LayoutInit /\ [][LayoutNext]_system

----------------------------------------------------------------------------
\* 安全性（Safety）

Published == sent # <<>> /\ sent[2] # <<>>
Fresh == /\ sent # <<>> /\ version > cancelSeq /\ preedit # <<>> /\ shown = preedit
         /\ sent[1][1] = [visit |-> ctx, seq |-> version, keys |-> shown, layout |-> screen, rev |-> Len(views)]
\* 发出的锚点必须完全新鲜，且对应的 shown 尚未提交进文档。
CurrentAnchor == Published => Fresh /\ Range(shown) \cap Range(doc[ctx]) = {}
\* 发出的两个角点必须属于同一坐标系：转换成功时均为物理坐标，否则均为原始坐标。
BothCorners == Published =>
  \/ sent[1][2] = "both" /\ sent[2] = Physical(sent[1][1].layout)
  \/ sent[1][2] \in Unconverted /\ sent[2] = Logical(sent[1][1].layout)
\* 快照新鲜且取得坐标时必须发出，防止靠恒定丢弃绕过安全检查。
SendFresh == Fresh /\ sent[1][2] \in {"both"} \cup Unconverted => Published

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认跨屏发布与采样过期场景均可到达。
NeverOnLeft == ~(Published /\ screen = 2 /\ sent[2] = Physical(2))
NeverScrolled == ~(sent # <<>> /\ views = <<1,1>> /\ sent[1][1].rev = 1 /\ sent[1][2] = "both")
NeverReturned == ~(sent # <<>> /\ views = <<1,2,1>> /\ sent[1][1].rev = 1 /\ sent[1][2] = "both")
NeverSuperseded == ~(probe # <<>> /\ probe[1].visit = ctx /\ shown # <<>> /\ version > probe[1].seq)
=============================================================================
