----------------------------- MODULE TsfLifetime ---------------------------
(***************************************************************************)
(* Text Service 生命周期（两次激活）与单文档 context 栈模型。              *)
(*                                                                         *)
(* 重点验证：                                                              *)
(*   1. 初始化回滚与资源释放：部分初始化失败必须回滚已获取资源；Deactivate *)
(*      返回前必须释放 Activate 传入的全部 ptim 引用，延迟清理本地窗口期间 *)
(*      不得重新激活；                                                     *)
(*   2. 停用撤销：停用前尚未获锁的异步请求不会延续到重新激活后执行；       *)
(*   3. 两层 context 栈：仅与栈顶交互；base context 被覆盖后再次露出时，   *)
(*      不得沿用覆盖前排队的旧请求权限。                                   *)
(***************************************************************************)
EXTENDS Naturals
CONSTANT
  Bugs        \* 故意注入的规则缺陷集合；正常验证时为空集
VARIABLES
  phase,      \* 服务生命周期阶段："off"、"starting"、"active" 或 "closing"（延迟清理本地窗口）
  activation, \* 累计激活代次（0..2），用于区分不同激活周期
  owned,      \* 当前已取得且尚未释放的资源集合（Resources 的子集）
  pending,    \* 已排队的异步编辑请求集合；每项记录激活代次 service、栈变更计数 origin 与目标栈层 level
  granted,    \* 最近一次 Grant 实际生效使用的激活代次；0 表示未使用（已停用或回调过期被忽略）
  visit,      \* 文档 context 栈变更的递增计数（最多 2 次），用于识别同一层重新露出时的旧请求
  depth,      \* ITfDocumentMgr 的 context 栈深度：0 为空栈，1 为仅有 base，2 为存在顶层覆盖
  selected    \* 服务当前绑定的栈顶层级；未激活或空栈时为 0
vars == <<phase, activation, owned, pending, granted, visit, depth, selected>>
Resources == {"ptim", "sink", "window"}
Init == /\ phase = "off" /\ activation = 0 /\ owned = {} /\ pending = {}
        /\ granted = 0 /\ visit = 0 /\ depth = 1 /\ selected = 0

----------------------------------------------------------------------------
\* 激活、初始化回滚与停用

\* 产品契约：只在完成初始化后接收编辑请求，允许在任意部分初始化后失败并回滚；
\* 延迟清理（closing）完成前不得重新激活。
Start ==
  /\ phase = "off" \/ (phase = "closing" /\ "RestartEarly" \in Bugs)
  /\ activation < 2 /\ activation' = activation + 1
  /\ phase' = "starting" /\ owned' = {"ptim"}
  /\ UNCHANGED <<pending, granted, visit, depth, selected>>
Acquire ==
  /\ phase = "starting" /\ \E r \in Resources \ owned : owned' = owned \cup {r}
  /\ UNCHANGED <<phase, activation, pending, granted, visit, depth, selected>>
Activate ==
  /\ phase = "starting" /\ owned = Resources /\ phase' = "active" /\ selected' = depth
  /\ UNCHANGED <<activation, owned, pending, granted, visit, depth>>
Rollback ==
  /\ phase = "starting" /\ phase' = "off"
  /\ owned' = IF "LeakSink" \in Bugs THEN owned \cap {"sink"} ELSE {}
  /\ UNCHANGED <<activation, pending, granted, visit, depth, selected>>

----------------------------------------------------------------------------
\* context 栈变更与异步编辑请求

\* ITfDocumentMgr 的 context 栈最多两层（base 与 top），只与栈顶交互；
\* Pop(0) 弹出顶层并保留 base，Pop(TF_POPF_ALL) 清空整栈。
\* 此处仅观察栈操作完成后的状态，不规定 OnPopContext 内调用 GetTop 的时机。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfdocumentmgr-push#remarks
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfdocumentmgr-pop#remarks
\* 产品契约：出栈后撤销出栈层级的本地待办，不把 Pop 当作销毁；
\* 被覆盖的 base 恢复为栈顶时（如 1 -> 2 -> 1），通过 visit 递增区分，不沿用旧权限。
Stack ==
  /\ phase = "active" /\ visit < 2 /\ visit' = visit + 1
  /\ depth' \in (CASE depth = 0 -> {1} [] depth = 1 -> {0,2} [] OTHER -> {0,1})
  /\ selected' = IF depth' = 1 /\ depth = 2 /\ "KeepTop" \in Bugs THEN depth ELSE depth'
  /\ pending' = {r \in pending : r.level <= depth'}
  /\ UNCHANGED <<phase, activation, owned, granted>>

\* ITfEditSession（Remarks）：停用前尚未获锁的请求不会收到 DoEditSession。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nn-msctf-itfeditsession#remarks
\* 激活代次与栈顶变化分开计数，为当前栈顶排队一个异步编辑请求。
Queue ==
  /\ phase = "active" /\ selected # 0
  /\ pending' = pending \cup {[service |-> activation, origin |-> visit, level |-> depth]}
  /\ UNCHANGED <<phase, activation, owned, granted, visit, depth, selected>>
\* ITfContext::RequestEditSession（Remarks）：同一 context 的异步请求按接收顺序回调。
\* TIP 在栈顶已发生变更（r.origin # visit）时忽略旧请求。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession#remarks
TopRequests == {r \in pending : r.level = depth}
Grant ==
  /\ phase = "active" /\ \E r \in TopRequests :
       /\ "OutOfOrder" \in Bugs \/ (\A other \in TopRequests : r.origin <= other.origin)
       /\ pending' = pending \ {r}
       /\ granted' = IF r.origin = visit \/ "StaleTop" \in Bugs THEN r.service ELSE 0
  /\ UNCHANGED <<phase, activation, owned, visit, depth, selected>>

\* ITfTextInputProcessor::Deactivate（Remarks）：返回前必须释放 Activate 传入的 ptim 的所有引用。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itftextinputprocessor-deactivate#remarks
\* 产品契约：撤销 sink 订阅并清空未获锁请求，可将不持有 ptim 的本地 window 留待 closing 阶段延迟清理。
Deactivate ==
  /\ phase = "active" /\ phase' \in {"off","closing"} /\ selected' = 0 /\ granted' = 0
  /\ owned' = (IF phase' = "closing" THEN {"window"} ELSE {})
              \cup (IF "KeepManager" \in Bugs THEN {"ptim"} ELSE {})
  /\ pending' = IF "GrantRevoked" \in Bugs THEN pending ELSE {}
  /\ UNCHANGED <<activation, visit, depth>>
Cleanup ==
  /\ phase = "closing" /\ phase' = "off" /\ owned' = {}
  /\ UNCHANGED <<activation, pending, granted, visit, depth, selected>>

Next == Start \/ Acquire \/ Activate \/ Rollback \/ Stack \/ Queue \/ Grant \/ Deactivate \/ Cleanup
Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
\* 安全性与可达性探针

\* 停用返回后（closing 或 off）不得再持有 ptim 引用。
Released == phase \in {"closing","off"} => "ptim" \notin owned
\* 所有待办请求只能存在于 active 阶段且归属当前激活代次。
NoRevokedGrant == \A r \in pending : phase = "active" /\ r.service = activation
\* 同一 context 每个 visit 至多排一个请求。获锁时不能越过该 context 中更早的请求。
AsyncFIFO == [][Grant => \A r \in pending \ pending' :
                 \A other \in pending' : other.level = r.level => r.origin < other.origin]_vars
\* 每次 Grant 只能针对当前栈顶层；即使收到旧请求的回调，也不得用于写入已变更的栈顶。
UseTop == [][Grant => \A r \in pending \ pending' :
             /\ r.level = depth
             /\ granted' = (IF r.origin = visit THEN activation ELSE 0)]_vars
\* 可达性探针：确认栈经 1 -> 2 -> 1 回到 base 后，确实可达并忽略覆盖前（origin = 0）的旧请求回调。
NeverRevisited == [][~(Grant /\ visit = 2 /\ depth = 1 /\ granted' = 0
                       /\ \E r \in pending \ pending' : r.origin = 0)]_vars
\* 激活时始终绑定当前栈顶，且所有待办请求均位于当前有效栈层 1..depth 内。
TopOnly == /\ selected = (IF phase = "active" THEN depth ELSE 0)
           /\ \A r \in pending : r.level \in 1..depth
\* 各阶段持有的资源集合严格受控，无初始化回滚或停用后的资源泄漏。
ResourcesClosed == /\ (phase = "off" => owned = {})
                   /\ (phase = "closing" => owned = {"window"})
                   /\ (phase = "active" => owned = Resources)
\* 延迟清理本地窗口期间不得开始新一轮激活。
NoEarlyStart == [][phase = "closing" => UNCHANGED activation]_vars
\* 可达性探针：确认存在待办请求时停用并进入延迟清理，以及二次激活并获锁的路径均可到达。
NeverDeferred == [][~(pending # {} /\ Deactivate /\ phase' = "closing")]_vars
NeverResumed == ~(activation = 2 /\ granted = 2)
=============================================================================
