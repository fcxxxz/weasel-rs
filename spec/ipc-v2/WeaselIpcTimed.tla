-------------------------- MODULE WeaselIpcTimed --------------------------
(***************************************************************************)
(* 为 WeaselIpc 引入离散时钟，将“最终发生”的活性收紧为“在规定期限内完成”。 *)
(*                                                                         *)
(* 时间仅在 Tick 动作中推进。已到期的本地动作具有紧迫性（Urgent）：在它们  *)
(* 执行之前，时钟不能继续推进。即使宿主无响应、Server 卡死或响应任意慢，   *)
(* 按键处理的各项时间上界也必须成立。                                      *)
(* Server 处理单条消息的时间上界 SrvLat 由 SharedEngine 保证，本模块直接   *)
(* 将其作为前置假设。                                                      *)
(*                                                                         *)
(* 通信连接还可能发生“停滞”（未断开但无响应）：例如消息已写入管道但对端    *)
(* 未读取，或引擎已处理完毕但回复无法送达 TIP。此时既未触发断线，引擎也未  *)
(* 卡死，因此必须由 TIP 自行计时：当对端本应回复却在期限内毫无进展时，由   *)
(* TIP 主动断开并重建连接。                                                *)
(* 由于多个 TIP 共用同一个引擎，健康状态下排队也可能较久。为此，只要 I/O   *)
(* 线程确认该连接的任务仍在排队或执行，就会定期发送 Busy 保活通知，从而使  *)
(* 停滞检测期限无需随 TIP 数量增加而拉长。                                 *)
(***************************************************************************)
EXTENDS WeaselIpc

CONSTANTS
  FastWait,   \* 字母与选字键的同步等待上限
  SlowWait,   \* 控制键与组合键的同步等待上限
  GiveUpT,    \* 按键等待引擎返回结果的最长时间
  OutT,       \* 一项输出从进入队列起，等待宿主写入或重放完成的总时间上限
  BackoffT,   \* 重连退避间隔；即使收到 Rejected 要求更长退避，也以此为上限
  WatchT,     \* 看门狗判定引擎卡死的时间阈值
  StartT,     \* 新 Server 进程启动并开始接受 Attach 的时间上限
  RecoverT,   \* 待验证的故障恢复时间上限
  Watchdog,   \* 是否启用经过引擎线程的看门狗检测
  SrvLat,     \* 未卡死的 Server 处理单条消息的时间上限；Never 表示无上限
  LinkFaults, \* 连接是否可能发生意外断开
  ProgressT,  \* 期望对端回复但持续无进展时，TIP 主动重建连接的超时阈值；Never 表示不检测
  MaxStall,   \* 连接发生停滞的最大次数
  BusyT,      \* 任务尚未完成时，Server 发送 Busy 通知的周期；Never 表示不发送
  InspectT,   \* 本地检查管道状态的周期，也是空闲后发送 Probe 的间隔
  ProbeT,     \* 从发出 Probe 到收到回复的硬超时上限（Busy 不会为其续期），取值条件见 ProbeInTime
  PauseT,     \* 停止按键达到该时长即视为词边界，允许退出 bypass 恢复正常；0 表示可立即恢复
  Beats       \* 是否在每次时钟推进时翻转 beat（仅验证时钟活性时需要开启）

ASSUME LinkFaults \in BOOLEAN /\ Beats \in BOOLEAN
ASSUME InspectT > 0 /\ ProbeT > 0
ASSUME 0 < FastWait /\ FastWait <= SlowWait /\ SlowWait <= GiveUpT

Never == 99

VARIABLES
  age,        \* 按键送达 TIP 后，在得出最终去向之前已等待的时间
  oage,       \* 按键进入输出队列后已经过的时间
  tWait,      \* 当前同步等待已持续的时间（等待期间收到其他无关消息也不重置）
  stall,      \* 自上次收到 Server 任意消息以来，宿主线程累计被阻塞的时间
  tSrv,       \* Server 处理当前消息已消耗的时间
  tDown, tHung, tStart, tBad,
  hung, ready,
  tProgress,  \* 期望对端回复却毫无进展的持续时间
  tBusy,      \* 该连接有在途任务时，距离上次发送 Busy 通知已过去的时间
  tProbe,     \* 距离下次本地巡检/发送 Probe 的时间，或已发出 Probe 等待回复的时间
  tPause,     \* 距离上次按键经过的时间；遇到词边界时直接置为 PauseT
  unread,     \* 发生上行停滞（消息不再送达 Server）的连接编号集合
  unsent,     \* 发生下行停滞（回复不再送达 TIP）的连接编号集合
  beat        \* 每次时钟推进时翻转一次，用于检测时间活性

timers == <<age, oage, tWait, stall, tSrv, tDown, tHung, tStart, tBad, hung,
            ready, tProgress, tBusy, tProbe, tPause, unread, unsent, beat>>
tvars  == <<vars, timers>>

InOut(k)      == \E c \in 1..MaxCtx : k \in Range(Flat(outq[c]))
Unresolved(k) == k <= lastKey /\ (k \in Range(pending) \/ InOut(k))
\* 宿主正常时不会触发输出超时。超时从进入队列开始计算，否则按键总延迟会随队列长度线性增长。
\* 队首连续的文本项会一次性写入，因此共享同一段等待时间；排在重放控制键之后的文本轮到时
\* 剩余时间可能所剩无几，因此实际实现在丢弃前应再尝试一次同步写入。
Expired(c)    == HostFaults /\ outq[c] # <<>> /\ oage[Head(outq[c]).ks[1]] >= OutT
\* 已到达本地超时阈值、但尚未执行的清理事项
MustGiveUp == \/ PickBlocked
              \/ pending # <<>> /\ \/ age[Head(pending)] >= GiveUpT
                                   \/ /\ Full /\ Decided # <<>>
                                      /\ ~Throttle(Head(Decided)) \/ "RepeatForcesGiveUp" \in Bugs
Overdue == MustGiveUp \/ \E c \in 1..MaxCtx : Expired(c)
\* 当前连接已处于停滞状态（TIP 无法直接感知，只能靠超时计时发现）
Stalled == phase # "down" /\ conn \in unread \cup unsent

\* I/O 线程确认该连接仍有任务在排队或执行；引擎卡死时也是同样状态，需要等待看门狗介入。
Working == BusyT # Never /\ ready /\ phase # "down" /\ ~Stalled /\ c2s[conn] # <<>>

\* 协议状态已满足退出 bypass 的条件，仅等待到达词边界
CanResume == bypass /\ ~behind /\ Up /\ ~waiting
AtBoundary == tPause >= PauseT /\ "StaysBypassed" \notin Bugs

\* 巡检孤立 pipe 独立于 Client 是否正在等待对端回复。
InspectDue == tProbe >= InspectT /\ ((Orphan /\ "TrustDown" \notin Bugs) \/ CanProbe)
ProbeExpired == Probing /\ tProbe >= ProbeT /\ "NoExpiry" \notin Bugs
NeedReply == phase = "attaching" \/ (Up /\ (pending # <<>> \/ passes # {} \/ behind \/ Probing))
Watching  == ProgressT # Never /\
  CASE "AttachUnwatched" \in Bugs -> NeedReply /\ phase # "attaching"
    [] "PendingOnly" \in Bugs     -> phase = "attaching" \/ (Up /\ pending # <<>>)
    [] OTHER                      -> NeedReply
\* 模型中总连接次数有上限，发起主动断线前需要为看门狗重启后的重连预留一次机会
LinkExpired == (ProbeExpired \/ (Watching /\ tProgress >= ProgressT))
               /\ conn + (IF hung THEN 1 ELSE 0) < FaultLimit

\* 可用状态：此时按下输入字母必定进入正常 composition 流程（由 UsableTakesLetter 验证）。
\* 若引擎已卡死或新 Server 尚未就绪，即使 TIP 尚未察觉，也不算处于可用状态。
Usable == Up /\ ready /\ ~hung /\ ~Stalled /\ ~bypass /\ ~Full /\ Room /\ ~MustGiveUp
\* 或者协议上已可恢复正常，只是用户正在输入当前词尚未遇到词边界。
\* 注意：此处仅在度量恢复时间时观察两端状态；TIP 在协议运行中只能依据收到的消息判断状态分歧。
Able   == /\ Usable \/ (CanResume /\ tPause < PauseT /\ ready /\ ~hung /\ ~Stalled)
          /\ (Probes /\ pending = <<>> /\ passes = {} /\ ~behind) => Aligned
Min(a, b)     == IF a < b THEN a ELSE b

TInit ==
  /\ Init
  /\ age = [k \in Keys |-> 0] /\ oage = [k \in Keys |-> 0] /\ stall = 0 /\ tWait = 0 /\ tSrv = 0
  /\ tDown = BackoffT /\ tHung = 0 /\ tStart = 0 /\ tBad = 0
  /\ hung = FALSE /\ ready = TRUE /\ beat = FALSE
  /\ tProgress = 0 /\ tBusy = 0 /\ tProbe = 0 /\ tPause = PauseT /\ unread = {} /\ unsent = {}

StillBusy == tBusy' = IF Working' THEN tBusy ELSE 0
Keep      == /\ UNCHANGED <<age, oage, tDown, tHung, tStart, hung, ready, unread, unsent, beat>>
             /\ StillBusy
\* 按键或切换输入框时更新停顿计时；非字母按键本身即视为词边界
Paused    == tPause' = CASE lastKey' # lastKey ->
                              IF CanResume' /\ ~IsLetter(lastKey') THEN PauseT ELSE 0
                         [] ctx' # ctx /\ CanResume' -> PauseT
                         [] OTHER -> tPause
\* 只有对端发回实质性回复才视为有进展。触发 GiveUp 后转为等待取消水位被确认，不重置计时。
Carry     == tProgress' = IF Watching /\ Watching' /\ ~("GiveUpRenews" \in Bugs /\ bypass' # bypass)
                          THEN tProgress ELSE 0
\* 认定为有效进展的事件：完成握手、应用了新结果、确认了更新的取消水位，或释放了透传槽位；重复确认不算进展。
Progress  == phase' # phase \/ applied' # applied \/ confirmed' > confirmed \/ passes' # passes
BadReset  == tBad' = IF Able' THEN 0 ELSE tBad

\* 等待期间 pending 只有当前按键。无关消息不重置本次等待。
WaitLimit == IF waiting /\ IsControl(Head(pending)) THEN SlowWait ELSE FastWait
WaitExpired == waiting /\ tWait >= WaitLimit

\* 不涉及故障的常规本地步骤
Local ==
  /\ \/ Type \/ Inject \/ InjectLost \/ Blur
     \* 优先处理已到期的超时事项，再处理新按键，防止持续打字导致超时逻辑饿死；
     \* 重放按键回到 TIP 本身就是推进输出队列的进展，不受此限制
     \/ DeliverInjected
     \/ ("KeysStarveTimers" \in Bugs \/ ~Overdue) /\ Deliver
     \/ \E c \in 1..MaxCtx : Grant(c) \/ (Expired(c) /\ OutputTimeout(c))
     \/ WaitExpired /\ SyncTimeout
     \/ MustGiveUp /\ GiveUp
     \/ AtBoundary /\ Resume
     \/ InspectDue /\ (CloseOrphan \/ Probe)
     \/ ready /\ tDown >= BackoffT /\ Connect
     \/ LinkExpired /\ Disconnect
     \/ /\ "TimeoutDisconnects" \in Bugs /\ WaitExpired /\ Disconnect
     \/ \* 租约过期在真实环境中需满一个租约周期，此处放宽为断线后的任意时刻以增强覆盖
        ready /\ Expire
  /\ UNCHANGED tSrv
  /\ tWait' = (IF waiting' THEN tWait ELSE 0)
  /\ UNCHANGED stall /\ Paused /\ Keep /\ Carry /\ BadReset

\* TIP 关闭停滞连接后，残留在旧通道中的消息仍可能被 Server 处理，但不再有时间上限保证。
SrvStep ==
  /\ ready /\ ~hung /\ tSrv' = 0
  /\ \E n \in 1..MaxConn : /\ n \notin unread \/ n # conn \/ phase = "down"
                           /\ Serve(n)
  /\ UNCHANGED <<tWait, stall, tPause>> /\ Keep /\ Carry /\ BadReset

Arrived == s2c # <<>> /\ conn \notin unsent
Contact ==
  /\ Arrived /\ Recv /\ stall' = 0 /\ tWait' = (IF waiting' THEN tWait ELSE 0)
  /\ IF Progress THEN tProgress' = 0 ELSE Carry
  /\ UNCHANGED <<tSrv, tPause>> /\ Keep /\ BadReset

\* Server 的 I/O 线程定期发送 Busy 通知告知任务尚未完成，计作有效进展。若连接已发生停滞导致消息或回复丢失，则不会触发。
Busy ==
  /\ Working /\ tBusy >= BusyT /\ tBusy' = 0 /\ tProgress' = 0
  /\ UNCHANGED <<vars, age, oage, tWait, stall, tSrv, tDown, tHung, tStart, tBad, hung, ready,
                 tPause, unread, unsent, beat>>

\* 故障注入：把无关消息也当作有效进展。按正确规则，无关消息不应重置停滞计时器
Noise ==
  /\ "NoiseRenews" \in Bugs /\ phase # "down" /\ tProgress > 0 /\ tProgress' = 0
  /\ UNCHANGED <<vars, age, oage, tWait, stall, tSrv, tDown, tHung, tStart, tBad, hung, ready,
                 tBusy, tPause, unread, unsent, beat>>

\* 故障注入动作：故障恢复计时 tBad 从最近一次故障发生起重新计算
Fault ==
  \* 模型中的连接次数有上限，注入故障前需要为看门狗重启后的重连预留一次机会
  /\ \/ /\ Upset /\ UNCHANGED <<tHung, tStart, hung, ready, unread, unsent>>
     \/ /\ LinkFaults /\ conn + (IF hung THEN 1 ELSE 0) < FaultLimit
        /\ Disconnect /\ UNCHANGED <<tHung, tStart, hung, ready, unread, unsent>>
     \/ /\ ~hung /\ ready /\ Crash
        /\ ready' = FALSE /\ tStart' = 0 /\ UNCHANGED <<tHung, hung, unread, unsent>>
     \/ /\ ~hung /\ ready /\ crashes < MaxCrash
        /\ conn + (IF phase = "down" \/ Stalled THEN 1 ELSE 0) < FaultLimit
        /\ hung' = TRUE /\ tHung' = 0
        /\ UNCHANGED <<vars, tStart, ready, unread, unsent>>
     \/ /\ phase # "down" /\ ~Stalled /\ Cardinality(unread) + Cardinality(unsent) < MaxStall
        /\ conn + (IF hung THEN 1 ELSE 0) < FaultLimit
        /\ \/ unread' = unread \cup {conn} /\ UNCHANGED unsent
           \/ unsent' = unsent \cup {conn} /\ UNCHANGED unread
        /\ UNCHANGED <<vars, tHung, tStart, hung, ready>>
  /\ tDown' = (IF phase' = "down" THEN 0 ELSE tDown) /\ tBad' = 0
  /\ tSrv' = 0 /\ Carry
  /\ UNCHANGED <<age, oage, tWait, stall, tPause, beat>>
  /\ StillBusy

\* 看门狗强制终止卡死的 Server 进程
Kill ==
  /\ Watchdog /\ hung /\ tHung >= WatchT
  /\ Crash
  /\ hung' = FALSE /\ ready' = FALSE /\ tStart' = 0 /\ tDown' = 0
  /\ tSrv' = 0 /\ Carry
  /\ UNCHANGED <<age, oage, tWait, stall, tHung, tBad, tPause, unread, unsent, beat>>
  /\ StillBusy

Started ==
  /\ ~ready /\ tStart >= StartT /\ ready' = TRUE
  /\ UNCHANGED <<vars, age, oage, tWait, stall, tSrv, tDown, tHung, tStart, tBad, hung,
                 tProgress, tBusy, tPause, unread, unsent, beat>>

\* Server 尚未就绪（无法连上，或返回 Rejected）。TIP 无法预知其就绪时刻，只能按 BackoffT
\* 定期重试，因此若刚好在就绪前尝试过一次，需要再多等待一个 BackoffT 间隔。
NotYet ==
  /\ ~ready /\ phase = "down" /\ tDown >= BackoffT /\ conn < MaxConn /\ tDown' = 0
  /\ UNCHANGED <<vars, age, oage, tWait, stall, tSrv, tHung, tStart, tBad, hung, ready,
                 tProgress, tBusy, tPause, unread, unsent, beat>>

SrvHasWork == \E n \in (1..MaxConn) \ unread : n >= srvConn /\ c2s[n] # <<>>
SrvBusy    == ready /\ ~hung /\ SrvHasWork

Urgent ==
  \/ WaitExpired
  \/ /\ ~waiting
     /\ \/ osq # <<>>
        \/ Overdue /\ ~("KeysStarveTimers" \in Bugs /\ typed < N)
        \/ outq[ctx] # <<>> /\ Head(outq[ctx]).t = "ctl"
  \/ Arrived \/ LinkExpired \/ InspectDue
  \/ phase = "down" /\ ~opened /\ tDown >= BackoffT /\ conn < MaxConn
  \/ Watchdog /\ hung /\ tHung >= WatchT
  \/ ~ready /\ tStart >= StartT
  \/ SrvBusy /\ tSrv >= SrvLat
  \/ CanResume /\ AtBoundary
  \/ Working /\ tBusy >= BusyT
  \/ \* 宿主行为正常意味着会及时批准待写入文本的编辑会话
     /\ ~HostFaults /\ ~waiting
     /\ \E c \in 1..MaxCtx : outq[c] # <<>> /\ Head(outq[c]).t = "text"

Tick ==
  /\ ~Urgent
  /\ age'  = [k \in Keys |-> IF Unresolved(k) THEN age[k] + 1 ELSE 0]
  /\ oage' = [k \in Keys |-> IF InOut(k) THEN oage[k] + 1 ELSE 0]
  /\ tWait' = IF waiting THEN tWait + 1 ELSE 0
  /\ stall' = IF waiting THEN stall + 1 ELSE stall
  /\ tSrv' = IF SrvBusy /\ SrvLat # Never THEN tSrv + 1 ELSE 0
  /\ tDown'  = IF phase = "down" THEN Min(tDown + 1, BackoffT) ELSE 0
  /\ tHung'  = IF hung THEN Min(tHung + 1, WatchT) ELSE 0
  /\ tStart' = IF ready THEN 0 ELSE tStart + 1
     \* 未启用 Probe 的旧端在下一次需要回复时才开始计入恢复时间；启用 Probe 时则把等待 Probe 的时间也计入。
  /\ tBad'   = CASE Able -> 0
                 [] ~Probes /\ Stalled /\ Up /\ ~NeedReply /\ ~bypass -> tBad
                 [] OTHER -> Min(tBad + 1, RecoverT + 1)
  /\ tProgress' = IF Watching THEN Min(tProgress + 1, ProgressT) ELSE 0
  /\ tBusy' = IF Working THEN tBusy + 1 ELSE 0
  /\ tProbe' = CASE Probing -> Min(tProbe + 1, ProbeT)
                 [] Orphan \/ CanProbe -> Min(tProbe + 1, InspectT)
                 [] OTHER -> 0
  /\ tPause' = Min(tPause + 1, PauseT)
  /\ beat' = (beat # Beats)
  /\ UNCHANGED <<vars, hung, ready, unread, unsent>>

\* 发出、收到或撤销 Probe 时重置计时；期间的新按键和 Busy 通知不会延长 Probe 的硬超时期限。
CarryProbe == tProbe' = IF (Probing /\ Probing') \/ (CanProbe /\ CanProbe') \/ (Orphan /\ Orphan')
                         THEN tProbe ELSE 0
Step  == (Local \/ SrvStep \/ Contact \/ Busy \/ Kill \/ Started \/ NotYet) /\ CarryProbe
TNext == /\ \/ Step \/ ((Noise \/ Fault) /\ CarryProbe) \/ Tick
            \/ ready /\ ~hung /\ OtherTipMode /\ UNCHANGED timers
         /\ History
TSpec == TInit /\ [][TNext]_<<tvars, hist>>
TLive == TSpec /\ WF_tvars(Step) /\ WF_tvars(Tick)

----------------------------------------------------------------------------
\* T1. 单键遵守各自的等待上限；未收到 Server 新消息时，两档等待不得累加。
HostStallBounded == tWait <= WaitLimit /\ stall <= SlowWait

\* T2. 任何按键最迟在 GiveUpT + OutT 内得到最终去向，与队列长度无关。
KeyBounded == \A k \in Keys : Unresolved(k) => age[k] <= GiveUpT + OutT

\* T3. 最近一次故障后，系统最迟在 RecoverT 内回到可恢复/可用状态，与用户期间的按键次数无关。
\*     协议层追上之后还需等待词边界才退出 bypass，避免英文单词打到一半突然进入 composition；
\*     若用户持续不停地输入字母，词边界不会到来，详见 T10。
\*     当 Server 长期无法接受 Attach（例如长时间部署）时没有恢复时间上限，但其他本地期限依然成立。
RecoveryBounded == tBad <= RecoverT

\* T5. 当 Server 响应较慢但未发生故障时，TIP 不会自行断线重连，始终保持同一个 session。
\*     早期版本中的反复重连死循环正是违反了这一性质。
NoSelfInflictedRestart == conn <= 1 /\ sid <= 1

\* T9. 停滞检测时间从故障发生起计算（不依赖 tProgress）。启用空闲状态核对（Probe）时最多额外增加一个 InspectT 周期。
StallDetected == Stalled => tBad <= ProgressT + (IF Probes THEN InspectT ELSE 0)
\*     健康的连接即使响应很慢，或引擎已卡死正等待看门狗处理，都不会被误判停滞而重建连接。
OnlyStalledReplaced == tProgress >= ProgressT => Stalled \/ ProgressT = Never
\* 要保证 Probe 不会误判重建连接，ProbeT 必须严格大于健康状态下的最大往返时间（含同连接前序任务、
\* 其他 TIP 的轮转排队以及交付延迟）。由 SharedEngine 可知队首等待上限为 |Tips| * OpT，因此仅凭
\* 单次操作 10 秒上限并不能推导出 30 秒内必有回复。如果实现取 30 秒，在极端排队时允许误判重建并
\* 尝试续接原 session；Probe 超时不会清除 session ID，但若期间发生租约过期、连接回收或进程重启，
\* composition 仍可能丢失。
ProbeInTime == ProbeExpired => Stalled \/ hung
ProbeCompletes == Probing ~> ~Probing

\* T6. 只要单个按键的往返时间在 GiveUpT 以内，即使 Server 较慢也不会触发放弃等待。
NeverGivesUp == ~bypass

\* T7. 系统可用时，输入字母必然入队（被限流的 auto-repeat 除外）。
UsableTakesLetter ==
  [][Usable /\ lastKey' # lastKey /\ IsLetter(lastKey') /\ ~Throttle(lastKey')
     => lastKey' \in Range(pending')]_tvars

\* 窗口仅剩预留槽位时，若 composition 未超时且未切换 session，字母 auto-repeat 只会被丢弃，
\* 不会取消已接收输入或改动队首计时。
RepeatPreservesComposition ==
  [][ /\ lastKey' # lastKey /\ kind[lastKey'] = "R" /\ HasLetters /\ ~bypass
      /\ InFlight + RepeatReserve >= Window /\ sid' = sid
      /\ pending = <<>> \/ age[Head(pending)] < GiveUpT
      => /\ dropped' = dropped \cup {lastKey'}
         /\ UNCHANGED <<pending, preedit, age, bypass, cancelSeq, passes, doc, outq, c2s>> ]_tvars

\* T8. 一项输出进入队列未满 OutT 时，不会被误判为宿主拒绝而丢弃。
HostGivenTime ==
  [][\A c \in 1..MaxCtx :
       outq[c] # <<>> /\ outq'[c] = Tail(outq[c]) /\ doc' = doc /\ ctx' = ctx
         => \/ Expired(c)
            \/ \A k \in Range(Head(outq[c]).ks) : k \in muted \/ kind[k] = "X"]_tvars

\* T10. 协议层已满足恢复条件且遇到词边界时，必然退出 bypass 恢复正常输入；停止按键满 PauseT 即构成词边界。
WordEndResumes == (CanResume /\ tPause >= PauseT) ~> ~bypass

\* T4. 时钟无死锁：系统不会卡死在某个时刻无法前进。
NoTimeLock == ENABLED TNext
\*     只要 TIP 与 Server 的公平步骤正常执行，时钟必然无限次前进：所有到期事项都能及时处理完，
\*     不存在同一时刻内无限循环的 Zeno 行为，从而保证上述所有时间上界都是真实有效的。
TimeAdvances == []<>beat /\ []<>~beat

----------------------------------------------------------------------------
\* 可达性探针
NeverPastFastWait == ~(waiting /\ tWait > FastWait)
Replaced(lost)    == conn > 1 /\ (conn - 1) \in lost
\* 替换掉握手停滞的首条连接后，输入成功得到结果
NeverAttachReplaced == ~(conn = 2 /\ 1 \in unread /\ sid = 1 /\ applied > 0 /\ srvConn = 2 /\ ran = 1)
\* 引擎已执行但回复丢失，重建连接后在原 session 补发结果
NeverResultRecovered == ~(Replaced(unsent) /\ phase = "attaching" /\ Len(s2c) > 1
                            /\ s2c[1].t = "attached" /\ s2c[1].sid = sid /\ s2c[2].t = "update")
\* 重建连接时原 session 租约已过期，切换到新 session
NeverStallExpired == ~(Replaced(unread \cup unsent) /\ Up /\ sid = 2 /\ expires = 1)
\* 协议层已满足恢复条件，但用户仍在输入同一个词的字母
NeverMidWord == ~(CanResume /\ tPause = 0 /\ PauseT > 0 /\ IsLetter(lastKey))
\* 当前无排队输入，仅剩取消水位等待对端确认
NeverOnlyBehind == ~(Stalled /\ Up /\ pending = <<>> /\ passes = {} /\ behind)
=============================================================================
