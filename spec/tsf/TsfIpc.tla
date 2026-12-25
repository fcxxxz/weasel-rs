----------------------------- MODULE TsfIpc ------------------------------
(***************************************************************************)
(* TSF 编辑会话与 v2 输入协议（WeaselIpc）的对接模型。                     *)
(*                                                                         *)
(* 在 WeaselIpc 基础上补充 TSF 宿主侧行为：同步与异步 RequestEditSession、 *)
(* 同步请求被拒、StartComposition 返回空指针、失焦后才获锁的旧请求、       *)
(* context 销毁以及失焦遗留 composition 范围的延迟清理。                   *)
(*                                                                         *)
(* ctx 为 WeaselIpc 中的逻辑输入上下文编号（每次失焦递增）：               *)
(*   - doc 记录协议层面的逻辑结果，delivered 仅统计聚焦期间实际交付的输入；*)
(*   - shown 按输入 seq 记录当前已建立的 composition，独立于文档字符数。   *)
(*                                                                         *)
(* 模型检查验证本模块投影仍满足 WeaselIpc!Spec 与 InputMethod 精化关系，   *)
(* 同时保证 TSF 边界上的各项安全性与活性。                                 *)
(***************************************************************************)
EXTENDS WeaselIpc

VARIABLES
  edits,       \* 已返回 TF_S_ASYNC、等待宿主调度的异步写请求队列（按提交顺序存放上下文编号）
  grant,       \* 当前正在执行的 DoEditSession 写会话（记录归属上下文 visit 与用途 job）
  destroyed,   \* 已销毁的 TSF context 所对应的上下文编号集合
  refusal,     \* 最近一次被拒的阶段："none"、"request"、"composition"（写入前）或 "restart"（写入后重建）
  shown,       \* 当前已建立的 composition 对应的输入 seq 序列，独立于范围内的字符数
  delivered,   \* 聚焦期间实际交付给宿主的输入集合，不含 Blur 在逻辑文档中保留的原始输入 raw
  leftovers,   \* 失焦后仍遗留原 composition 范围、尚未结束的旧上下文集合
  finishing    \* 当前计划清理的遗留旧上下文编号；0 表示无待清理目标

Session(c, job) == [visit |-> c, job |-> job]
NoLock == Session(0, "none")
cookie == grant.visit   \* 写请求所属的逻辑 visit（非 TfEditCookie 的值）；0 表示未处于写会话中
ipc == <<vars, hist>>
tsf == <<edits, grant, destroyed, refusal, shown, delivered, leftovers, finishing>>
all == <<ipc, tsf>>
HostInit == Init /\ edits = <<>> /\ grant = NoLock /\ shown = <<>> /\ delivered = {}
                 /\ destroyed = {} /\ refusal = "none" /\ leftovers = {} /\ finishing = 0

----------------------------------------------------------------------------
\* TSF 编辑会话调度与写入

\* ITfContext::RequestEditSession（dwFlags、phrSession、Remarks）
\* TF_ES_ASYNCDONTCARE 允许当场同步执行或排队异步执行；TF_ES_SYNC 在无法立即获锁时直接失败。
\* 同一 context 的异步请求按接收顺序执行，同步请求可先执行。S_OK 时再检查 phrSession。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession
\* 本模型只跟踪 visit，不区分底层 ITfContext。每个 visit 至多排一个写请求，穷举跨 visit 的授锁顺序。
\* 多个 visit 可能复用同一 ITfContext，此时实际顺序还受 TsfLifetime!AsyncFIFO 约束。
\* https://learn.microsoft.com/en-us/windows/win32/tsf/edit-sessions
WantsWrite == TextRun(outq[ctx]) > 0
              \/ (outq[ctx] = <<>> /\ shown # preedit /\ "IgnoreShown" \notin Bugs)
Idle == ~waiting /\ cookie = 0
\* 缺陷：请求已被宿主丢弃，排队标记却未清除，此后不再发出任何写请求。
RequestStuck == "KeepRequested" \in Bugs /\ Damage = "edits" /\ injected
Schedule ==
  /\ Idle /\ WantsWrite /\ ctx \notin Range(edits) /\ ~RequestStuck
  /\ edits' = Append(edits, ctx)
  /\ UNCHANGED <<ipc, grant, destroyed, refusal, shown, delivered, leftovers, finishing>>

\* 同步写请求被拒（如返回 TF_E_SYNCHRONOUS），不会进入 DoEditSession；不得清空已排队的异步请求。
RefuseEdit ==
  /\ Idle /\ WantsWrite /\ refusal' = "request"
  /\ edits' = IF "CancelPending" \in Bugs THEN <<>> ELSE edits
  /\ UNCHANGED <<ipc, grant, destroyed, shown, delivered, leftovers, finishing>>

\* ITfEditSession::DoEditSession：ec 标识本次编辑会话的权限。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfeditsession-doeditsession
\* 可为当前 visit 同步授锁，或取出一个排队的异步请求。
BeginEdit ==
  /\ Idle /\ refusal' = "none"
  /\ \/ /\ WantsWrite /\ ~RequestStuck /\ grant' = Session(ctx, "write") /\ UNCHANGED edits
     \/ \E c \in Range(edits) :
          /\ grant' = Session(c, "write")
          /\ edits' = IF "DropOtherEdits" \in Bugs THEN <<>> ELSE SelectSeq(edits, LAMBDA v : v # c)
  /\ UNCHANGED <<ipc, destroyed, shown, delivered, leftovers, finishing>>

\* 从输出队列队首逐项收集连续文本，遇到待重放按键即停止。此处独立计算文档变更与剩余队列，
\* 再由 TLC 验证投影是否满足 WeaselIpc!Spec（尤其是 Grant 的整批写入语义）。
RECURSIVE Drain(_, _)
Drain(q, buf) ==
  IF q = <<>> \/ Head(q).t # "text" \/ ("ShortBatch" \in Bugs /\ buf # <<>>)
  THEN [buf |-> buf, rest |-> q]
  ELSE Drain(Tail(q), buf \o Head(q).ks)

\* 写入队首连续文本并更新交付记录（对应 SetText 写入正文、EndComposition 结束旧范围）。
\* 队列清空后若仍有剩余 preedit，会再次调用 StartComposition；宿主仍可拒绝（"restart"），
\* 但已完成的写入不变，仅将 shown 置空。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfrange-settext
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcomposition-endcomposition#remarks
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextcomposition-startcomposition#remarks
WriteBatch ==
  /\ LET batch == Drain(outq[ctx], <<>>)
         payload == IF "DoubleWrite" \in Bugs THEN batch.buf \o batch.buf ELSE batch.buf
     IN /\ doc' = [doc EXCEPT ![cookie] = @ \o payload]
        /\ delivered' = IF "SkipDelivery" \in Bugs THEN delivered ELSE delivered \cup Range(payload)
        /\ outq' = [outq EXCEPT ![ctx] = batch.rest]
        /\ \/ /\ refusal' = "none"
              /\ shown' = IF batch.rest = <<>> THEN preedit ELSE <<>>
           \/ /\ batch.buf # <<>> /\ batch.rest = <<>> /\ preedit # <<>>
              /\ refusal' = "restart"
              /\ shown' = IF "PhantomRestart" \in Bugs THEN preedit ELSE <<>>
  /\ UNCHANGED <<kind, aim, typed, osq, ctx, keyCtx, lastKey, pending, waiting, preedit,
                 muted, dropped, swallowed, raw, refusals, ctl, link, srv, chan, extra, count, hist>>

\* ITfContextComposition::StartComposition（ppComposition、Remarks）
\* context owner 拒绝时返回 S_OK 且 ppComposition 为空指针；只有成功取得 composition 才能登记 shown。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextcomposition-startcomposition#remarks
\* ITfComposition::GetRange 的 ppRange 允许是零长度范围，因此 shown 不以字符数判空。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcomposition-getrange
DeclineComposition ==
  /\ cookie = ctx /\ shown = <<>> /\ WantsWrite
  /\ grant' = NoLock /\ refusal' = "composition"
  /\ shown' = IF "NullComposition" \in Bugs THEN preedit ELSE <<>>
  /\ UNCHANGED <<ipc, edits, destroyed, delivered, leftovers, finishing>>

\* TIP 仅在写请求仍属于当前 visit 时使用获授的写锁。
EndEdit ==
  /\ grant.job = "write" /\ grant' = NoLock
  /\ IF cookie = ctx \/ "StaleCookie" \in Bugs
     THEN WriteBatch
     ELSE UNCHANGED <<ipc, shown, delivered, refusal>>
  /\ UNCHANGED <<edits, destroyed, leftovers, finishing>>

----------------------------------------------------------------------------
\* 焦点切换、composition 终止、context 销毁与遗留范围清理

\* ITfThreadMgrEventSink::OnSetFocus 的 pdimFocus 为空表示没有文档接收焦点，pdimPrevFocus 为空表示此前没有文档持有焦点。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfthreadmgreventsink-onsetfocus
\* Blur 在 doc 中保留的 raw 属于协议层逻辑结果；未在聚焦期间实际写入的内容不计入 delivered。
\* 若失焦时仍存在已建立的 composition（shown 非空），将旧上下文记入 leftovers 等待后续清理。
\* Focus 表示 TIP 结束本次逻辑 visit。未结束 visit 的短暂失焦不改变本模型的状态。
Focus ==
  /\ Idle /\ Blur /\ History /\ shown' = <<>>
  /\ leftovers' = IF shown = <<>> THEN leftovers ELSE leftovers \cup {ctx}
  /\ UNCHANGED <<edits, grant, destroyed, refusal, delivered, finishing>>

\* 实现 text store 的 context owner 调用 TerminateComposition 前须能授予同步写锁。
\* ITfCompositionSink::OnCompositionTerminated 通过 ecWrite 与 pComposition 传递权限及被终止对象。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontextownercompositionservices-terminatecomposition#remarks
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcompositionsink-oncompositionterminated
\* TSF 不要求 TIP 在此回调中执行特定操作。此处只投影到 WeaselIpc 的 Blur，不计入 leftovers。
Terminate ==
  /\ Idle /\ shown # <<>> /\ Blur /\ History /\ shown' = <<>>
  /\ UNCHANGED <<edits, grant, destroyed, refusal, delivered, leftovers, finishing>>

\* ITfEditSession（Remarks）：在授锁前销毁 context 或停用服务时，DoEditSession 不会被调用。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nn-msctf-itfeditsession#remarks
\* 当前上下文被销毁时，撤销其尚未获锁的异步请求并切换上下文。
Destroy ==
  /\ Idle /\ Blur /\ History /\ shown' = <<>>
  /\ destroyed' = destroyed \cup {ctx}
  /\ edits' = IF "GrantDestroyed" \in Bugs THEN edits ELSE SelectSeq(edits, LAMBDA c : c # ctx)
  /\ UNCHANGED <<grant, refusal, delivered, leftovers, finishing>>

\* 失焦后的旧 context 也可能在获锁前被销毁：撤销其待办请求与清理计划，不影响当前上下文。
DestroyOld ==
  /\ Idle
  /\ \E c \in (Range(edits) \cup leftovers \cup {finishing}) \cap (1..(ctx - 1)) :
       /\ destroyed' = destroyed \cup {c}
       /\ edits' = SelectSeq(edits, LAMBDA v : v # c)
       /\ leftovers' = leftovers \ {c}
       /\ finishing' = IF finishing = c THEN 0 ELSE finishing
  /\ UNCHANGED <<ipc, grant, refusal, shown, delivered>>

\* ITfComposition::EndComposition（ecWrite；已终止或嵌套写入时返回 E_UNEXPECTED）
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcomposition-endcomposition
\* PlanFinish 仅登记本地待清理目标；宿主可能先一步终止原 composition，迟到的清理不得误结束新上下文的 shown。
PlanFinish ==
  /\ Idle /\ finishing = 0 /\ finishing' \in leftovers
  /\ UNCHANGED <<ipc, edits, grant, destroyed, refusal, shown, delivered, leftovers>>
HostEndsOld ==
  /\ Idle /\ \E c \in leftovers : leftovers' = leftovers \ {c}
  /\ UNCHANGED <<ipc, edits, grant, destroyed, refusal, shown, delivered, finishing>>
\* RequestEditSession（Remarks）：此处通过同步分支当场请求并获得写锁，可先于异步队列 edits 执行。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfcontext-requesteditsession#remarks
GrantFinish ==
  /\ Idle /\ finishing # 0
  /\ grant' = Session(finishing, IF finishing \in leftovers \/ "EndTwice" \in Bugs
                                 THEN "finish" ELSE "skip")
  /\ UNCHANGED <<ipc, edits, destroyed, refusal, shown, delivered, leftovers, finishing>>
Finish ==
  /\ finishing # 0 /\ cookie = finishing /\ (grant.job \in {"finish", "skip"} \/ "WrongJob" \in Bugs)
  /\ finishing' = 0 /\ grant' = NoLock
  /\ leftovers' = IF grant.job = "skip" \/ "RetainFinished" \in Bugs THEN leftovers
                  ELSE IF "ClearAllFinished" \in Bugs THEN {} ELSE leftovers \ {finishing}
  /\ shown' = IF "EndCurrent" \in Bugs /\ finishing \notin leftovers THEN <<>> ELSE shown
  /\ UNCHANGED <<ipc, edits, destroyed, refusal, delivered>>

----------------------------------------------------------------------------
\* 与 WeaselIpc 协议步进的衔接

\* 环境与服务端动作（Background）可随时推进；客户端动作仅在不持有写锁（cookie = 0）时执行。
\* 同步等待按键结果（waiting）期间不泵 TSF 回调或宿主输入交付，但连接、收包与超时仍可独立推进。
Background == Type \/ Server \/ Crash \/ Expire
ClientStep == Connect \/ Disconnect \/ Recv \/ SyncTimeout \/ CloseOrphan
           \/ ( ~waiting /\ (Deliver \/ Inject \/ DeliverInjected \/ InjectLost
                           \/ GiveUp \/ Resume \/ Probe
                           \/ \E c \in 1..MaxCtx : OutputTimeout(c)) )
\* EmitThenPass 将“同步获锁写入 + 原生放行按键”合并为单一原子步（拒绝分支则将按键留入队列）。
\* InlineText 独立提取本步应提交的文本序列（来自队首 Update 或积压的 outq），供 Account 与 InlineBatch 核对。
InlineText == IF waiting /\ s2c # <<>> /\ Head(s2c).t = "update"
              THEN Head(s2c).commit ELSE Flat(outq[ctx])
\* 同步协议步进后的交付记账：单键原生放行仅追加该键；内联提交（Len(added) > 1）同时清空 shown。
Account ==
  /\ History
  /\ LET added == SubSeq(doc'[ctx], Len(doc[ctx]) + 1, Len(doc'[ctx]))
     IN /\ shown' = IF Len(added) > 1 /\ "KeepCommitted" \notin Bugs THEN <<>> ELSE shown
        /\ delivered' = IF Len(added) > 1
                        THEN delivered \cup Range(InlineText) \cup {added[Len(added)]}
                        ELSE delivered \cup Range(added)
  /\ UNCHANGED <<edits, grant, destroyed, refusal, leftovers, finishing>>
ProtocolStep == (Background \/ (cookie = 0 /\ ClientStep)) /\ Account

\* 单次暂态损坏（正常协议与宿主动作不可读取 injected）。
\* 协议侧沿用 WeaselIpc!Upset（"phase"、"view"）；宿主侧模拟显示记录丢失（"shown"）或排队写请求被丢弃（"edits"）。
HostUpset ==
  /\ ~injected /\ injected' = TRUE
  /\ \/ /\ Damage = "shown" /\ shown # <<>> /\ shown' = <<>> /\ UNCHANGED edits
     \/ /\ Damage = "edits" /\ edits # <<>> /\ edits' = <<>> /\ UNCHANGED shown
  /\ UNCHANGED <<env, text, ctl, link, srv, chan, extra, crashes, expires, hist,
                 grant, destroyed, refusal, delivered, leftovers, finishing>>
Damaged == (Upset /\ Account) \/ HostUpset

HostNext == \/ ProtocolStep \/ Damaged \/ Schedule \/ RefuseEdit \/ BeginEdit \/ EndEdit
            \/ Focus \/ Terminate \/ Destroy \/ DestroyOld \/ DeclineComposition
            \/ PlanFinish \/ HostEndsOld \/ GrantFinish \/ Finish
HostSpec == HostInit /\ [][HostNext]_all

----------------------------------------------------------------------------
\* 活性（Liveness）

\* 仅对已获准的本地回调及反复可执行的本地协议任务施加公平性；不要求宿主必然授锁或 Server 必然应答。
LocalTask(A) == cookie = 0 /\ A /\ Account
ProgressFairness ==
  /\ WF_all(EndEdit \/ DeclineComposition \/ Finish)
  /\ WF_all(LocalTask(SyncTimeout)) /\ SF_all(LocalTask(GiveUp))
  /\ SF_all(LocalTask(Inject)) /\ SF_all(LocalTask(DeliverInjected \/ Deliver))
  /\ \A c \in 1..MaxCtx : SF_all(LocalTask(OutputTimeout(c)))
Progress == HostSpec /\ ProgressFairness
\* 已进入的编辑会话回调最终必然返回并释放写锁。
CallbackReturns == (cookie # 0) ~> (cookie = 0)

\* 自稳定公平性：假设故障停止后 Server 恢复响应，宿主最终授锁并接受 composition。
\* 写会话会反复打断 cookie = 0 的本地任务，因此使用 SF。
HostAccepts ==
  /\ SF_all(BeginEdit) /\ SF_all(EndEdit /\ refusal' = "none")
  /\ SF_all(PlanFinish \/ GrantFinish)
RecoveryFairness ==
  /\ ProgressFairness /\ HostAccepts /\ WF_all(Server /\ Account)
  /\ SF_all(LocalTask(Recv)) /\ SF_all(LocalTask(Connect \/ CloseOrphan))
  /\ SF_all(LocalTask(~waiting /\ Resume)) /\ SF_all(LocalTask(~waiting /\ Probe))
Recovering == HostSpec /\ RecoveryFairness
\* 用户依次组字、切换输入框、再输入，且损坏发生在切换之前。只约束没有公平性要求的用户操作。
DamagedFirst == /\ ctx' # ctx => injected
                /\ typed' # typed /\ typed > 0 => ctx > 1
SwitchRecovering == HostInit /\ [][HostNext /\ DamagedFirst]_all /\ RecoveryFairness
\* 在 WeaselIpc!Stabilizes 之外，同时要求宿主侧显示与待办状态彻底收敛。
ShownStabilizes == <>[](/\ cookie = 0 /\ edits = <<>> /\ shown = preedit
                        /\ leftovers = {} /\ finishing = 0
                        /\ \A c \in 1..MaxCtx : outq[c] = <<>>)

----------------------------------------------------------------------------
\* 安全性（Safety）

\* 一次异步授锁只移除对应请求。
GrantOne == [][cookie' # 0 /\ edits' # edits =>
               cookie' \in Range(edits) /\ Range(edits') = Range(edits) \ {cookie'}]_all
\* 已销毁的 context 绝不会被授予写锁，也不会保留待清理计划。
NoGrantAfterDestroy == {cookie, finishing} \cap destroyed = {}
\* 同步写请求被拒时，不得破坏已排队的异步请求、文档、输出队列与 preedit。
RejectedIntact == [][RefuseEdit =>
                     UNCHANGED <<edits, grant, doc, outq, shown, preedit>>]_all
\* StartComposition 被拒时不得留下虚假的 shown：写入前被拒（"composition"）时不消费输出，
\* 写入后重建被拒（"restart"）时正文已整批交付且队列已清空。
NoPhantom == [][grant.job = "write" /\ cookie' = 0 /\ refusal' \in {"composition", "restart"} =>
                /\ cookie = ctx /\ shown' = <<>> /\ UNCHANGED preedit
                /\ IF refusal' = "composition"
                   THEN shown = <<>> /\ UNCHANGED <<doc, delivered, outq>>
                   ELSE /\ preedit # <<>> /\ TextRun(outq[ctx]) = Len(outq[ctx])
                        /\ Len(doc'[ctx]) > Len(doc[ctx]) /\ outq'[ctx] = <<>>
                        /\ delivered' = delivered \cup Range(Flat(outq[ctx]))]_all
\* 失焦后的过期写会话不得修改文档、输出队列、shown 或 delivered。
NoExpiredEdit == [][cookie # 0 /\ cookie # ctx /\ cookie' = 0 =>
                    UNCHANGED <<doc, outq, shown, delivered>>]_all
\* 当前上下文执行含待写文本的写会话时，正文必须与 WeaselIpc!Grant(ctx) 整批对应；
\* 即使写入后重建 composition 被拒（"restart"），该对应关系依然成立。
WholeGrant == [][cookie = ctx /\ cookie' = 0
                 /\ (refusal' = "restart" \/ (refusal' = "none" /\ TextRun(outq[ctx]) > 0))
                 => Grant(ctx)]_all
\* 产品契约：仍持有原 composition 时才调用 EndComposition，否则只退出写会话。
EndOnce == grant.job \in {"finish", "skip"} => (grant.job = "finish") = (cookie \in leftovers)
\* 待清理任务结束时，要么旧 context 已销毁，要么确实在对应的清理会话（finish/skip）内完成，
\* 仅移除该目标遗留项且不干扰当前 shown。
FinishOwnRange == [][finishing # 0 /\ finishing' = 0 =>
                    (finishing \in destroyed' \/ (cookie = finishing /\ grant.job \in {"finish", "skip"}))
                    /\ leftovers' = leftovers \ {finishing} /\ UNCHANGED shown]_all
\* EmitThenPass 同步写入并放行时，按序写入全部待提交文本与当前按键并清空输出队列。
InlineBatch == [][ctx' = ctx /\ Len(doc'[ctx]) > Len(doc[ctx]) + 1 /\ cookie = 0 =>
                  doc'[ctx] = doc[ctx] \o InlineText \o <<lastKey'>> /\ outq'[ctx] = <<>>]_all
\* 已交付给宿主的输入绝不会继续残留在 shown 中。
NoCommittedPreedit == Range(shown) \cap delivered = {}
\* 聚焦期间实际交付的输入与逻辑文档 doc 一致（旧上下文的差集仅限 Blur 保留的 raw）。
DeliveryMatches == \A c \in 1..ctx :
  LET seen == {k \in delivered : keyCtx[k] = c}
  IN /\ seen \subseteq Range(doc[c])
     /\ Range(doc[c]) \ seen \subseteq (IF c = ctx THEN {} ELSE raw)
\* WeaselIpc!Places 仅按输入框个数计数；此处按 <<上下文, 位置>> 逐位计数（含已写入 doc 与待输出 outq），
\* 加上 swallowed 与 dropped 后每个已接收输入恰好计一次，从而也能捕获同一输入框内的重复写入。
Occurrences(k) == UNION {{<<c,i>> : i \in {j \in DOMAIN View(c) : View(c)[j] = k}}
                        : c \in 1..MaxCtx}
CountOnce == \A k \in Keys :
  Cardinality(Occurrences(k)) + (IF k \in swallowed THEN 1 ELSE 0)
    + (IF k \in dropped THEN 1 ELSE 0) = (IF k <= lastKey THEN 1 ELSE 0)
\* shown 中的所有输入均归属当前上下文。
ShownInVisit == \A k \in Range(shown) : keyCtx[k] = ctx
\* 写请求队列无重复，各上下文索引及遗留清理目标均在有效范围内。
EditBound == /\ Range(edits) \subseteq 1..ctx /\ Len(edits) = Cardinality(Range(edits)) /\ cookie \in 0..ctx
             /\ leftovers \subseteq 1..(ctx - 1) /\ finishing \in 0..(ctx - 1)
\* 同步等待按键结果期间不得持有 TSF 写锁。
NoNestedWait == waiting => cookie = 0

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认关键边界场景均可到达。
\* 损坏后先切换输入框，Probe 核对前又在新输入框中输入。
NeverTypedBeforeProbe ==
  ~(injected /\ conn = 1 /\ ctx = 2
    /\ keyCtx[1] = 1 /\ keyCtx[2] = 2
    /\ pending = <<2>> /\ comp = <<1>>
    /\ sCancel = 0)
NeverShownLate == ~(injected /\ Settled /\ Aligned /\ shown # preedit)
NeverStale == ~(cookie # 0 /\ cookie # ctx)
NeverFinishedLate == ~(finishing # 0 /\ finishing \notin leftovers /\ shown # <<>>)
NeverOvertaken == ~(cookie = ctx /\ ctx \in Range(edits))
\* 新 visit 先获锁时，旧 visit 的请求仍在排队。
NeverNewFirst == [][~(BeginEdit /\ cookie' = ctx /\ ctx \in Range(edits)
                      /\ ctx \notin Range(edits') /\ edits' # <<>>)]_all
NeverRefused == ~(refusal = "request" /\ edits # <<>>)
NeverDeclined == refusal # "composition" \/ preedit = <<>>
NeverDeclinedCommit == [][~(DeclineComposition /\ TextRun(outq[ctx]) > 0)]_all
NeverRestart == [][~(EndEdit /\ shown # <<>> /\ refusal' = "restart")]_all
NeverRevoked == [][~(finishing # 0 /\ DestroyOld /\ finishing' = 0)]_all
NeverInjected == ~(outq[ctx] # <<>> /\ Head(outq[ctx]).t = "inj")
NeverUnwritten == [][~(refusal = "composition" /\ Focus /\ raw' \ raw # {}
                        /\ (raw' \ raw) \cap delivered' = {})]_all
NeverTerminated == [][~Terminate]_all
NeverBatch == TextRun(outq[ctx]) < 2
NeverDestroyedPending == [][~(ctx \in Range(edits) /\ Destroy)]_all
=============================================================================
