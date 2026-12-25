--------------------------- MODULE TsfCallbacks ---------------------------
(***************************************************************************)
(* 单个 Text Service 在宿主线程上的同步重入调用栈模型。                    *)
(*                                                                         *)
(* 重点验证三类约束的交互：                                                *)
(*   1. 本地状态锁：外层回调持有本地锁时，同步重入必须非阻塞尝试，避免     *)
(*      自死锁；                                                           *)
(*   2. TSF 编辑权限：在只读 edit session 或通知回调内禁止同步升级写锁，   *)
(*      且 OnEndEdit 内发起的修改请求必须采用异步方式（TF_ES_ASYNC）；     *)
(*   3. 同步等待预算：等待 WeaselIpc 按键结果仅允许出现在按键回调中，等待  *)
(*      期间不得持有本地锁，且累计等待时间不超过 WaitTicks。               *)
(*                                                                         *)
(* 本模块开启 TLC 死锁检测，并通过 NoSpin 验证进入调用栈后每步严格推进。   *)
(***************************************************************************)
EXTENDS Integers, Sequences
CONSTANTS
  Depth,      \* 最大同步嵌套调用深度
  WaitTicks,  \* 单次按键回调允许同步等待的时间片上限
  Bugs        \* 故意注入的规则缺陷集合；正常验证时为空集
ASSUME Depth >= 2 /\ WaitTicks >= 1
VARIABLES
  stack,      \* 同步调用栈；栈帧记录回调类型 cb、阶段 pc、剩余预算 left 与已耗时间 elapsed
  owner       \* 当前持有本地状态锁的栈帧下标（从 1 起）；0 表示锁空闲
frames == <<stack, owner>>
Notifications == {"endEdit", "layout", "status"}
Frame(k) == [cb |-> k, pc |-> "enter", left |-> WaitTicks, elapsed |-> 0]
n == Len(stack)
top == stack[n]
At(pc) == n > 0 /\ top.pc = pc
SetPC(pc) == stack' = [stack EXCEPT ![n].pc = pc]

----------------------------------------------------------------------------
Init == stack = <<>> /\ owner = 0

\* 栈空时由宿主发起一个新的顶层回调（按键、读写会话或 TSF 通知）。
Start ==
  /\ n = 0 /\ UNCHANGED owner
  /\ \E k \in {"key", "read", "write"} \cup Notifications : stack' = <<Frame(k)>>

\* 进入回调后尝试获取本地状态锁。若已被外层回调持有，正常路径采用非阻塞尝试失败后直接返回；
\* 注入 BlockingLock 时改为阻塞等待，触发自死锁。
Acquire ==
  /\ At("enter")
  /\ IF owner = 0
     THEN owner' = n /\ SetPC("locked")
     ELSE /\ UNCHANGED owner
          /\ SetPC(IF "BlockingLock" \in Bugs THEN "blocked" ELSE "return")

\* ITfContext::RequestEditSession（phrSession、Remarks）
\* 同步调用会将 DoEditSession 的返回值写入 phrSession。同一服务可嵌套发起请求，但只读会话中
\* 不能请求写锁；在 OnEndEdit、OnLayoutChange、OnStatusChange 内同步请求 TF_ES_READWRITE 会失败。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession#remarks
\* ITfTextEditSink::OnEndEdit（Remarks）：在 OnEndEdit 中请求修改文本必须使用异步请求（TF_ES_ASYNC）。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itftexteditsink-onendedit#remarks
Push(k, resume) == n < Depth /\ stack' = Append([stack EXCEPT ![n].pc = resume], Frame(k))
\* 持有本地锁期间触发同步嵌套只读重入（当前帧暂挂在 unlock，锁仍归外层持有）。
NestedRead ==
  /\ At("locked") /\ Push("read", "unlock") /\ UNCHANGED owner
CanWrite == \A i \in 1..n : stack[i].cb \in {"key", "write"}
\* 已释放本地锁后调用 RequestEditSession：可能直接结束（失败或异步排队）、在 OnEndEdit 内
\* 进入显式写请求阶段（用于独立检验请求方式），或同步进入读/写会话。
Request ==
  /\ At("call") /\ UNCHANGED owner
  /\ \/ SetPC("return")   \* 无同步回调（请求被拒或转为异步排队）
     \/ /\ top.cb = "endEdit"
        /\ SetPC(IF "SyncOnEnd" \in Bugs THEN "syncWrite" ELSE "asyncWrite")
     \/ Push("read", "return")
     \/ (CanWrite \/ "Upgrade" \in Bugs) /\ Push("write", "notify")

\* OnEndEdit 发起写请求的完成步骤：先暴露请求方式（asyncWrite/syncWrite）再返回，
\* 即使同步请求会被宿主拒绝，也能被 AsyncOnEndEdit 捕获。
WriteRequest == (At("asyncWrite") \/ At("syncWrite")) /\ SetPC("return") /\ UNCHANGED owner
\* 同步写会话结束后，TSF 派发 OnEndEdit 通知（仅授予只读 edit cookie）。
Notify == At("notify") /\ Push("endEdit", "return") /\ UNCHANGED owner

\* 退出临界区并释放本地锁：可转入 TSF 调用，或在按键回调中进入同步等待。
\* WeaselIpc 的同步等待只允许出现在按键入口，且等待前必须先释放本地锁。
Release ==
  /\ At("locked") \/ At("unlock")
  /\ \/ SetPC("call") /\ owner' = 0
     \/ /\ top.cb = "key" /\ SetPC("wait")
        /\ owner' = IF "WaitLocked" \in Bugs THEN owner ELSE 0

\* 按键同步等待步进：要么收到结果结束等待，要么在预算未耗尽前消耗一个时间片。
WaitStep ==
  /\ At("wait")
  /\ \/ SetPC("call") /\ owner' = 0
     \/ /\ top.left > 0 /\ UNCHANGED owner
        /\ stack' = [stack EXCEPT ![n].elapsed = @ + 1,
                      ![n].left = IF "RestartWait" \in Bugs THEN WaitTicks ELSE @ - 1]
Return == At("return") /\ stack' = SubSeq(stack, 1, n - 1) /\ UNCHANGED owner

Next == Start \/ Acquire \/ NestedRead \/ Release \/ WaitStep \/ Request \/ WriteRequest \/ Notify \/ Return
Spec == Init /\ [][Next]_frames

----------------------------------------------------------------------------
\* 安全性与推进性（Safety & No-Spin）

\* 锁的持有者若非空闲，必然是栈上处于 locked 或 unlock 阶段的栈帧。
OwnerValid == owner = 0 \/ (owner \in 1..n /\ stack[owner].pc \in {"locked", "unlock"})
\* 同步等待只允许发生在按键回调中，且不得持有本地锁。
WaitUnlocked == At("wait") => (owner = 0 /\ top.cb = "key")
\* 任意栈帧的累计同步等待时间不得超过上限 WaitTicks。
WaitBound == \A i \in 1..n : stack[i].elapsed <= WaitTicks
\* OnEndEdit 内的修改请求本身必须异步（TF_ES_ASYNC）；即使同步请求会被拒绝，也不允许发起。
AsyncOnEndEdit == \A i \in 1..n : stack[i].cb = "endEdit" => stack[i].pc # "syncWrite"
\* 禁止提权：任何同步写会话的外层调用链中都不能出现只读会话或通知回调。
NoUpgrade == \A i \in 1..n : stack[i].cb = "write" =>
             \A j \in 1..(i - 1) : stack[j].cb \notin ({"read"} \cup Notifications)

\* 字典序秩函数（栈底权重最高）：除从空栈进入最外层回调外，每一步（包含嵌套调用与等待）
\* 都必须严格减少剩余工作量，杜绝无限等待或无进展空转。
Work(f) == CASE f.pc = "enter" -> WaitTicks + 7
             [] f.pc = "locked" -> WaitTicks + 6
             [] f.pc = "unlock" -> WaitTicks + 5
             [] f.pc = "wait" -> f.left + 4
             [] f.pc = "call" -> 3
             [] f.pc \in {"notify", "asyncWrite", "syncWrite"} -> 2
             [] OTHER -> 1
Base == WaitTicks + 8
RECURSIVE Rank(_)
Rank(s) == IF s = <<>> THEN 0
           ELSE Work(Head(s)) * Base ^ (Len(s) - 1) + Rank(Tail(s))
Remaining == Rank(stack) * Base ^ (Depth - n)
NoSpin == [][n > 0 => Remaining' < Remaining]_frames

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认关键重入路径均被模型覆盖。
NeverAsyncRequest == ~At("asyncWrite")
NeverContended == ~(At("enter") /\ owner # 0)
NeverInline == ~(n > 1 /\ top.cb = "write" /\ stack[n-1].cb = "key")
NeverNotified == ~(n > 1 /\ top.cb = "endEdit")
=============================================================================
