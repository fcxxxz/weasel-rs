----------------------------- MODULE WeaselIpc -----------------------------
(***************************************************************************)
(* TIP 与 Server 之间的 v2 输入协议状态机模型，精化 InputMethod 规约。     *)
(*                                                                         *)
(* 每次输入用严格递增的整数编号表示，对应协议中的 seq。输入框中的文本建模  *)
(* 为编号序列，因此可以直接在文档内容上验证“顺序正确、不丢失、不重复”。    *)
(*                                                                         *)
(* 所有协议保证都从 TIP 收到输入的那一刻开始生效：对按键而言是进入 TIP 的  *)
(* 按键回调，对鼠标选词而言是 Server 将点击事件转发给 TIP。仍停留在系统    *)
(* 消息队列中的输入，TIP 尚无法感知。                                      *)
(*                                                                         *)
(* 本模块不包含时钟，任何超时都可能在任意时刻触发，以此确保安全性不依赖    *)
(* 时序假设。具体的期限和恢复时间上界由 WeaselIpcTimed 验证。              *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
  N,          \* 总输入事件数
  Kinds,      \* 允许出现的输入事件类型集合
  Window,     \* 未确认输入数的窗口上限，决定所有协议队列的容量上界
  OutCap,     \* 单个输入框的待输出队列容量上限
  MaxConn, MaxCrash, MaxExpire,   \* 连接次数、崩溃次数和租约过期次数的上限
  MaxCtx,     \* 输入框数量；大于 1 时允许切换焦点/输入框
  Modes,      \* 是否允许中英文模式切换
  GlobalAscii, \* 其他 TIP 是否可能修改全局共享的中英文模式
  HostFaults, \* 宿主是否可能拒绝编辑请求，以及重放的按键是否可能被系统拦截
  Probes,     \* 握手阶段是否协商启用空闲状态核对（Probe）
  Damage,     \* 仅用于自稳定验证：注入一次暂态状态损坏
  Bugs        \* 故意注入的规则缺陷集合；正常验证时为空集

Keys == 1..N
\* 确保输出队列为空时，新按键一定有空间存放
ASSUME OutCap > Window
ASSUME GlobalAscii => Modes
\* "shown" 与 "edits" 为宿主侧损坏，仅由 TsfIpc 注入
ASSUME Damage \in {"none", "phase", "view", "shown", "edits"} /\ (Damage # "none" => MaxConn >= 2)
\* 当模拟 composition 状态损坏（view）时，为主动重建连接预留一次连接机会，不计入普通断线次数。
FaultLimit == IF Damage = "view" THEN MaxConn - 1 ELSE MaxConn

VARIABLES
  \* 外部环境
  kind,       \* "P" 拼音/码表字母，"R" 字母 auto-repeat，"S" 选字键（空格、数字、标点），
              \* "A" 英文字母（TIP 确知当前处于英文模式，且队列中没有可能切换模式的输入），
              \* "C" 支持重放的控制键（Enter、方向键等），
              \* "X" 带 Ctrl/Alt/Win 的组合键；若无法原生透传给宿主则只能丢弃，
              \*     因为延后重放时修饰键可能已经释放（例如 Ctrl+C 会误变成 c），
              \* "M" 鼠标选词，"E" 设定中英文模式（不产生文本输出），
              \* "D"/"U" 某个特定物理键（如 Shift）的按下与释放；未释放就再次收到
              \*     按下即为键盘自动重复（auto-repeat），见 IsRepeat
  aim,        \* 鼠标选词事件发生时，用户当前看到的候选列表版本号
  typed,      \* 用户已经触发的输入总数
  osq,        \* 系统输入队列：物理按键和 TIP 重放的按键共用该队列
  doc,        \* 各个输入框最终实际收到的按键序列
  \* TIP 状态
  ctx, keyCtx, lastKey,
  pending,    \* TIP 已接收、仍在等待 Server 返回结果的输入队列
  waiting,    \* 宿主线程当前是否正在同步等待 pending 中唯一的按键结果
  preedit,    \* TIP 当前在输入框中显示的预编辑（preedit）内容
  outq,       \* 各输入框的有序输出队列：等待宿主编辑会话的文本，或待重放的控制键
  muted,      \* 因前文被宿主拒绝而禁止继续发送的控制键集合
  dropped, swallowed,
  raw,        \* 以原始输入形式留在输入框中的按键集合
  passes,     \* 已透传或取消、但 Server 尚未确认处理的输入集合；断线后仍保留，恢复原 session 时补发
  applied,    \* TIP 已应用结果的最后一个 seq
  cancelSeq,  \* 取消水位：seq 不大于该值的结果一律作废；每条消息都会携带，丢包或合并均不影响语义
  confirmed,  \* Server 已确认收到的取消水位
  bypass,     \* 是否处于 bypass 模式（已放弃等待引擎，按键直接透传给宿主）
  phase, conn, sid,
  opened,     \* 底层 Link 是否仍持有当前 Named Pipe，独立于 Client 层的 phase 状态
  mode,       \* TIP 最近一次获知的中英文模式；-1 表示尚未获知
  \* Server 状态
  srvSid, srvConn, sLast, comp, outbox, smode,
  \* comp 是当前 session 最近一次有效 Update 产生的 composition 投影，在取消或重置时清空。
  \* Renderer 能力变化不会重算 comp，且已确认的投影不会随 outbox 清理而丢失。
  \* 候选列表版本号：记录最后一次改变候选列表的 seq
  cand,       \* TIP 最近采纳的结果对应的候选列表版本号；0 表示该结果没有 composition
  sCand,      \* Server 引擎当前的候选列表版本号
  sCancel,    \* Server 引擎线程已处理的取消水位
  \* 特定物理键状态（如 Shift）
  down,       \* TIP 最近一次接收且尚未释放的按键按下 seq；cancelSeq 超过该值后即作废
  eheld,      \* 引擎认为当前仍处于按下状态的那次按键 seq；0 表示未按下
  \* 通信信道
  c2s, s2c,
  \* 故障计数器
  crashes, expires, injected,
  \* 仅供性质检查使用的历史辅助变量
  ran,        \* 引擎在当前 session 中已处理的输入总数
  refusals,   \* 记录被宿主拒绝的文本，以及拒绝发生时 TIP 已收到的最大输入 seq
  chosen,     \* 用户已对其执行过选字的输入字母集合（客观记录，不依赖 TIP 内部判断）
  lostSent    \* 断线时在传输途中丢失、且引擎尚未处理的输入集合

env   == <<kind, aim, typed, osq, doc>>
text  == <<ctx, keyCtx, lastKey, pending, waiting, preedit, outq, muted,
           dropped, swallowed, raw, refusals>>
ctl   == <<passes, applied, cancelSeq, confirmed, bypass>>
link  == <<phase, conn, sid, mode, opened>>
srv   == <<srvSid, srvConn, sLast, comp, outbox, smode, ran, sCand, sCancel, eheld>>
chan  == <<c2s, s2c>>
count == <<crashes, expires, injected>>
extra == <<cand, down>>
vars  == <<env, text, ctl, link, srv, chan, extra, count>>
hist  == <<chosen, lostSent>>

----------------------------------------------------------------------------
Range(s) == {s[i] : i \in 1..Len(s)}
Max(a, b) == IF a > b THEN a ELSE b
IsLetter(k)   == kind[k] \in {"P", "R"}
IsText(k)     == IsLetter(k) \/ kind[k] \in {"S", "A"}
IsControl(k)  == kind[k] \in {"C", "X"}
IsPick(k)     == kind[k] \in {"S", "M"}
IsEvent(k)    == kind[k] \in {"E", "M", "D", "U"}
\* 键盘按住不放触发的自动重复（auto-repeat）。TIP 可直接从系统按键消息标志分辨，无需自行记录。
IsRepeat(k)   == kind[k] = "D" /\ \E d \in 1..(k - 1) :
                   kind[d] = "D" /\ \A u \in (d + 1)..(k - 1) : kind[u] # "U"
Texts(s)      == SelectSeq(s, LAMBDA k : IsText(k))
OnlyEvents(s) == \A i \in 1..Len(s) : IsEvent(s[i])

Text(ks) == IF ks = <<>> THEN <<>> ELSE <<[t |-> "text", ks |-> ks]>>
Item(k)  == IF IsText(k) THEN Text(<<k>>) ELSE <<[t |-> "ctl", ks |-> <<k>>]>>

RECURSIVE Flat(_)
Flat(q) == IF q = <<>> THEN <<>> ELSE Head(q).ks \o Flat(Tail(q))

Up      == phase = "up"
Orphan  == phase = "down" /\ opened
behind  == confirmed < cancelSeq
\* 已有 session 时保留已取消输入以便按序补发；从未连接过则视为丢失。
Resumable == sid # 0 /\ "CancelledLost" \notin Bugs
InFlight == Len(pending) + Cardinality(passes)
Full    == InFlight >= Window

\* 预留 3 个窗口槽位，分别给当前字母释放及下一次选字键的按下与释放；仅限流 composition 中的字母 auto-repeat。
RepeatReserve == 3
Reserved == InFlight + RepeatReserve >= Window
HasLetters == preedit # <<>> \/ \E k \in Range(pending) : IsLetter(k)
Throttle(k) == kind[k] = "R" /\ ~bypass /\ Reserved /\ HasLetters

\* 输出队列的预留占用量，包含已接收输入未来可能产生的输出项：排队中的非事件按键和当前
\* composition 中的 preedit 各计 1 项，事件本身最多促使已有 preedit 上屏，不额外占用。
\* 只要在接收按键时检查一次容量，后续无论引擎返回何种结果都不会超出 OutCap。
Composing == preedit # <<>> \/ ~OnlyEvents(pending)
Load == Len(outq[ctx]) + Len(SelectSeq(pending, LAMBDA k : ~IsEvent(k)))
        + (IF preedit = <<>> THEN 0 ELSE 1)
Room == Load < OutCap \/ "UnboundedOutput" \in Bugs

\* TIP 当前正在按键回调中处理的输入。由于定时器消息优先级低于按键消息，期限到期时
\* 如果系统队列里已有待处理的按键，会先在其按键回调中处理，此时 TIP 已明确知道按键内容。
InHand == IF osq # <<>> /\ ~Head(osq).inj THEN <<Head(osq).k>> ELSE <<>>

\* 处于 composition 期间按下选字键，但输出队列已无空间承接其结果：此时选字注定失败，
\* 必须按放弃整段 composition 处理。如果只悄悄丢弃选字键，后续切换输入框时会把未转换的原始输入（如“a”）留在框里。
PickBlocked ==
  /\ ~Room /\ InHand # <<>> /\ kind[InHand[1]] = "S" /\ "PickJustDropped" \notin Bugs
  /\ HasLetters

\* 先追加待输出项 items，再放行按键 k（仅在按键回调中调用）。如果前面还有未写入的输出，
\* 就不能直接原生透传。TIP 会先尝试向宿主申请在当前回调中同步写入待输出文本；若获准，则可直接原生透传 k，无需重放。
EmitThenPass(items, k) ==
  LET q == outq[ctx] \o items IN
  IF q = <<>> \/ "NativeJumpsQueue" \in Bugs
  THEN /\ doc'  = [doc EXCEPT ![ctx] = Append(@, k)]
       /\ outq' = [outq EXCEPT ![ctx] = q]
  ELSE \/ /\ outq' = [outq EXCEPT ![ctx] = q \o Item(k)]
          /\ UNCHANGED doc
       \/ /\ \A i \in 1..Len(q) : q[i].t = "text"
          /\ doc'  = [doc EXCEPT ![ctx] = @ \o Flat(q) \o <<k>>]
          /\ outq' = [outq EXCEPT ![ctx] = <<>>]

Emit(items) ==
  /\ outq' = [outq EXCEPT ![ctx] = @ \o items]
  /\ UNCHANGED doc

\* 在 composition 期间按选字键，语义上等价于直接输入目标汉字（例如“啊”）：如果未能得到
\* 引擎结果，整段输入都不会上屏，不能退回成原始输入（如“a”）。最后一次选字之后的字母尚未选字，可以保留。
\* 由于 TIP 不感知具体输入方案，所有非字母的可打印按键均视为选字键。
Picks(q) == {j \in 1..Len(q) :
               /\ IsPick(q[j]) /\ "PickedKeepsRaw" \notin Bugs
               /\ preedit # <<>> \/ \E i \in 1..(j - 1) : IsLetter(q[i])}
Kept(q) ==
  IF Picks(q) = {} THEN preedit \o Texts(q)
  ELSE LET last == CHOOSE j \in Picks(q) : \A i \in Picks(q) : i <= j
       IN Texts(SubSeq(q, last + 1, Len(q)))

\* 放弃当前的 composition 及排队输入 q：尚未选字的原始输入保留，其余输入丢弃。
Abandon(q) ==
  /\ Emit(Text(Kept(q))) /\ raw' = raw \cup Range(Kept(q))
  /\ dropped' = dropped \cup (Range(preedit \o q) \ Range(Kept(q)))
  /\ pending' = <<>> /\ preedit' = <<>>

Input(k, c)   == <<[t |-> "input", k |-> k, c |-> c, a |-> applied]>>
Sync(c, a)    == <<[t |-> "sync", c |-> c, a |-> a]>>
HasProbe(q)   == \E i \in 1..Len(q) : q[i].t = "probe"
Probing       == Probes /\ Up /\ (HasProbe(c2s[conn]) \/ HasProbe(s2c))

\* 尚未完成 Attach 握手时不发送数据；完成 Attach 时会自动补齐 pending 输入与 cancelSeq。
Send(msgs) == c2s' = IF Up THEN [c2s EXCEPT ![conn] = @ \o msgs] ELSE c2s

\* Sync 用于同步 TIP 的当前状态，随时可发。Server 收到更新的 Sync 会丢弃队列中尚未处理的
\* 旧 Sync，因此不会堆积；但引擎可能正在处理旧的 Sync，已开始处理的不会撤回。
\* 引擎的最终状态不依赖 Sync 的到达顺序，因为每条输入消息都自带取消水位，见 SrvInput。
SendSync(c) ==
  LET q == IF Up THEN c2s[conn] ELSE <<>>
      others(t) == SelectSeq(t, LAMBDA m : m.t # "sync")
  IN IF ~Up THEN UNCHANGED c2s
     \* 位于 Probe 之前的 Sync 仍需执行，不能被 Probe 之后的取消操作合并掉。
     ELSE IF Probes /\ HasProbe(q)
     THEN LET i == CHOOSE j \in 1..Len(q) : q[j].t = "probe"
          IN c2s' = [c2s EXCEPT ![conn] = SubSeq(q, 1, i)
                           \o others(SubSeq(q, i + 1, Len(q))) \o Sync(c, applied)]
     ELSE \/ c2s' = [c2s EXCEPT ![conn] = others(q) \o Sync(c, applied)]
          \/ /\ q # <<>> /\ Head(q).t = "sync"
             /\ c2s' = [c2s EXCEPT ![conn] = <<Head(q)>> \o others(q) \o Sync(c, applied)]

\* 当取消水位推进且没有新输入可捎带时，显式发送 Sync 通知 Server。
CancelAll(c) == cancelSeq' = c /\ SendSync(c)

\* 中英文模式与 preedit 一样由引擎权威决定：Server 每条回复都携带当时的模式，TIP 直接采纳。
\* 模式切换本身只是一条普通输入，更换 session 后与普通按键一样不再补发。
AnyMode == IF Modes THEN {0, 1} ELSE {0}

----------------------------------------------------------------------------
Init ==
  /\ kind \in [Keys -> Kinds] /\ aim = [k \in Keys |-> 0]
  /\ typed = 0 /\ osq = <<>> /\ doc = [c \in 1..MaxCtx |-> <<>>]
  /\ ctx = 1 /\ keyCtx = [k \in Keys |-> 0] /\ lastKey = 0
  /\ pending = <<>> /\ waiting = FALSE /\ preedit = <<>>
  /\ outq = [c \in 1..MaxCtx |-> <<>>] /\ muted = {}
  /\ dropped = {} /\ swallowed = {} /\ raw = {} /\ refusals = {}
  /\ passes = {} /\ applied = 0 /\ cancelSeq = 0 /\ confirmed = 0
  /\ bypass = FALSE
  /\ phase = "down" /\ conn = 0 /\ sid = 0 /\ mode = -1
  /\ srvSid = 1 /\ srvConn = 0 /\ sLast = 0 /\ comp = <<>>
  /\ outbox = <<>> /\ smode \in AnyMode /\ ran = 0
  /\ cand = 0 /\ sCand = 0 /\ sCancel = 0 /\ down = 0 /\ eheld = 0
  /\ chosen = {} /\ lostSent = {}
  /\ c2s = [n \in 1..MaxConn |-> <<>>] /\ s2c = <<>>
  /\ crashes = 0 /\ expires = 0
  /\ injected = FALSE /\ opened = FALSE

----------------------------------------------------------------------------
\* 外部环境：用户操作与宿主行为

Type ==
  /\ typed < N /\ typed' = typed + 1
  /\ osq' = Append(osq, [k |-> typed + 1, inj |-> FALSE, c |-> 0])
     \* 候选窗可能仍停留在任意一个旧版本的候选列表上
  /\ CASE kind[typed + 1] = "M" -> \E j \in 0..typed : aim' = [aim EXCEPT ![typed + 1] = j]
       [] OTHER -> UNCHANGED aim
  /\ UNCHANGED <<kind, doc, text, ctl, link, srv, chan, extra, count>>

\* 宿主批准编辑会话，一次性写入队首所有连续的文本项。
\* 部分宿主（例如终端）之后还会自行转发字符，这一阶段不在本协议模型范围内。
RECURSIVE TextRun(_)
TextRun(q) == IF q = <<>> \/ Head(q).t # "text" THEN 0 ELSE 1 + TextRun(Tail(q))
Grant(c) ==
  /\ ~waiting /\ TextRun(outq[c]) > 0
  /\ LET n == TextRun(outq[c]) IN
     /\ doc'  = [doc EXCEPT ![c] = @ \o Flat(SubSeq(outq[c], 1, n))]
     /\ outq' = [outq EXCEPT ![c] = SubSeq(@, n + 1, Len(@))]
  /\ UNCHANGED <<kind, aim, typed, osq, ctx, keyCtx, lastKey, pending, waiting,
                 preedit, muted, dropped, swallowed, raw, refusals, ctl, link,
                 srv, chan, extra, count>>

\* 重放的按键可能被系统拦截，永远不会回到 TIP。
InjectLost ==
  /\ HostFaults
  /\ \E i \in 1..Len(osq) :
        /\ osq[i].inj
        /\ osq' = SubSeq(osq, 1, i - 1) \o SubSeq(osq, i + 1, Len(osq))
  /\ UNCHANGED <<kind, aim, typed, doc, text, ctl, link, srv, chan, extra, count>>

\* 本地超时处理：放弃迟迟未回到 TIP 的重放按键，或放弃宿主迟迟未批准写入的文本。
\* 文本被宿主拒绝后，TIP 当时已收到的控制键（如 Enter，包括正在回调中处理的那个）
\* 均禁止再发送给宿主，避免把残缺内容误提交出去。
OutputTimeout(c) ==
  /\ HostFaults /\ ~waiting
  /\ outq[c] # <<>> /\ Head(outq[c]).t \in {"inj", "text"}
  /\ dropped' = dropped \cup Range(Head(outq[c]).ks)
  /\ outq' = [outq EXCEPT ![c] = Tail(@)]
  /\ IF Head(outq[c]).t = "text"
     THEN LET hand == IF c = ctx THEN InHand ELSE <<>>
              seen == {k \in 1..lastKey : keyCtx[k] = c /\ k \notin Range(doc[c])}
                      \cup (IF "HandNotMuted" \in Bugs THEN {} ELSE Range(hand))
          IN /\ muted' = muted \cup {k \in seen : IsControl(k)}
             /\ refusals' = refusals \cup
                  {[c |-> c, first |-> Head(outq[c]).ks[1],
                    upto |-> IF hand = <<>> THEN lastKey ELSE hand[1]]}
     ELSE UNCHANGED <<muted, refusals>>
  /\ UNCHANGED <<env, ctx, keyCtx, lastKey, pending, waiting, preedit,
                 swallowed, raw, ctl, link, srv, chan, extra, count>>

\* 故障注入：无故丢弃队列中尚未处理的尾部输出
LoseTail(c) ==
  /\ "DropQueuedTail" \in Bugs /\ ~waiting /\ Len(outq[c]) > 1
  /\ LET last == Len(outq[c]) IN
     /\ dropped' = dropped \cup Range(outq[c][last].ks)
     /\ outq' = [outq EXCEPT ![c] = SubSeq(@, 1, last - 1)]
  /\ UNCHANGED <<env, ctx, keyCtx, lastKey, pending, waiting, preedit, muted,
                 swallowed, raw, refusals, ctl, link, srv, chan, extra, count>>

----------------------------------------------------------------------------
\* TIP：输入处理

\* 控制键排到输出队列队首时才执行重放，并留在队首充当顺序屏障，直到该重放按键重新回到 TIP。
Inject ==
  /\ ~waiting /\ outq[ctx] # <<>> /\ Head(outq[ctx]).t = "ctl"
  /\ LET k == Head(outq[ctx]).ks[1] IN
     IF \/ k \in muted /\ "SendAfterRefusal" \notin Bugs
        \/ kind[k] = "X" /\ "ReplayCombo" \notin Bugs
     THEN /\ outq' = [outq EXCEPT ![ctx] = Tail(@)]
          /\ dropped' = dropped \cup {k} /\ UNCHANGED osq
     ELSE /\ osq' = Append(osq, [k |-> k, inj |-> TRUE, c |-> ctx])
          /\ outq' = [outq EXCEPT ![ctx] =
                IF "NoBarrier" \in Bugs THEN Tail(@)
                ELSE <<[Head(@) EXCEPT !.t = "inj"]>> \o Tail(@)]
          /\ UNCHANGED dropped
  /\ UNCHANGED <<kind, aim, typed, doc, ctx, keyCtx, lastKey, pending, waiting,
                 preedit, muted, swallowed, raw, refusals, ctl, link, srv,
                 chan, extra, count>>

DeliverInjected ==
  /\ ~waiting /\ osq # <<>> /\ Head(osq).inj
  /\ osq' = Tail(osq)
  /\ LET k == Head(osq).k
         mine == /\ Head(osq).c = ctx /\ outq[ctx] # <<>>
                 /\ Head(outq[ctx]) = [t |-> "inj", ks |-> <<k>>]
     IN IF "NoBarrier" \in Bugs
        THEN doc' = [doc EXCEPT ![ctx] = Append(@, k)] /\ UNCHANGED outq
        ELSE IF mine
        THEN /\ doc' = [doc EXCEPT ![ctx] = Append(@, k)]
             /\ outq' = [outq EXCEPT ![ctx] = Tail(@)]
        ELSE UNCHANGED <<doc, outq>>    \* 焦点已切换或该项已超时：直接拦截丢弃
  /\ UNCHANGED <<kind, aim, typed, ctx, keyCtx, lastKey, pending, waiting, preedit,
                 muted, dropped, swallowed, raw, refusals, ctl, link, srv,
                 chan, extra, count>>

\* TIP 从系统队列接收一个输入；k 即为其 seq。
Take(k) ==
  /\ ~waiting /\ InHand = <<k>> /\ osq' = Tail(osq)
  /\ lastKey' = k /\ keyCtx' = [keyCtx EXCEPT ![k] = ctx]

Queue(k) ==
  /\ pending' = Append(pending, k) /\ Send(Input(k, cancelSeq))
  /\ UNCHANGED <<doc, outq, passes, cancelSeq, bypass, swallowed>>

\* 忽略该输入：直接拦截，不发送给 Server。
Ignore(k) ==
  /\ dropped' = dropped \cup {k}
  /\ UNCHANGED <<pending, doc, outq, passes, cancelSeq, swallowed, c2s>>

\* 事件不触发同步等待，也不透传给宿主。
\* 鼠标选词仅在画面与引擎状态一致时才有效，否则用户点击的已是过期候选。
DeliverEvent == \E k \in Keys :
  /\ Take(k) /\ IsEvent(k)
  /\ LET useless == /\ kind[k] = "M"
                    /\ \/ pending # <<>> \/ preedit = <<>>
                       \/ aim[k] # cand /\ "StaleClick" \notin Bugs
         \* 如果 TIP 从未接收过对应的按键按下，或该按下已被取消（取消操作会清空引擎的按键状态），
         \* 那么后续的按键释放与自动重复对引擎毫无意义；如果把自动重复发给引擎，会被误判为一次全新的按下。
         \* 放弃等待总会伴随取消操作，因此不会导致引擎漏掉按键释放。
         foreign == /\ down <= cancelSeq
                    /\ \/ kind[k] = "U"
                       \/ IsRepeat(k) /\ "RepeatRestarts" \notin Bugs
     IN \/ /\ ~bypass /\ ~Full /\ ~useless /\ ~foreign /\ Queue(k)
           /\ down' = (IF kind[k] = "D" THEN k ELSE IF kind[k] = "U" THEN 0 ELSE down)
           /\ UNCHANGED dropped
        \/ (useless \/ foreign) /\ Ignore(k) /\ UNCHANGED <<bypass, down>>
        \/ /\ ~useless /\ ~foreign
           /\ bypass \/ (Full /\ pending = <<>>)
           /\ bypass' = TRUE /\ dropped' = dropped \cup {k}
           /\ UNCHANGED <<pending, doc, outq, passes, cancelSeq, swallowed, down, c2s>>
  /\ UNCHANGED <<kind, aim, typed, ctx, waiting, preedit, muted, raw, refusals,
                 applied, confirmed, link, srv, s2c, cand, count>>

\* 输出队列已满或触发字母 auto-repeat 限流时拒收新按键，只丢弃当前按键以保住已接收内容。
\* 之后用户再按 Enter 仍会正常送出：与文本被宿主拒绝时一样，只拦截丢弃发生时 TIP 已收到的控制键，
\* 因为此时用户已经能从界面看到内容缺失。
Overflow == \E k \in Keys :
  /\ "FullBlocks" \notin Bugs
  /\ Take(k) /\ ~IsEvent(k)
  /\ ~Room \/ Throttle(k) \/ "DropEarly" \in Bugs
  /\ ~PickBlocked /\ Ignore(k)
  /\ UNCHANGED <<kind, aim, typed, ctx, waiting, preedit, muted, raw, refusals,
                 applied, confirmed, bypass, link, srv, s2c, extra, count>>

\* 协议窗口已满且 pending 非空时，未限流的按键由 GiveUp 连同队列一并处理。
DeliverKey == \E k \in Keys :
  /\ Take(k) /\ ~IsEvent(k) /\ ~Throttle(k)
  /\ \/ \* 前文曾被宿主拒绝：该控制键禁止再送出
        /\ k \in muted /\ Ignore(k) /\ UNCHANGED <<waiting, bypass>>
     \/ /\ k \notin muted /\ UNCHANGED dropped
        /\ Room
        /\ \/ \* 已处于 bypass 模式：直接透传给宿主，Server 不会看到该按键
              /\ bypass /\ EmitThenPass(<<>>, k)
              /\ UNCHANGED <<pending, waiting, passes, cancelSeq, bypass, swallowed, c2s>>
           \/ \* 已有输入在排队，或输出队列仍有未写入项（此时同步等待没有意义）：直接入队
              /\ ~bypass /\ ~Full
              /\ pending # <<>> \/ (~behind /\ outq[ctx] # <<>>)
                 \* 组合键一旦离开当前按键回调就无法再原生透传，因此没有 composition 时不能入队等待
              /\ kind[k] # "X" \/ Composing \/ "ComboQueued" \in Bugs
              /\ Queue(k) /\ UNCHANGED waiting
           \/ \* 已知 Server 落后于取消水位，或队列前面仅有事件：不同步等待，立即决定入队还是透传。
              \* 透传的按键仍发给引擎以同步状态开关，但其文本结果会立即作废；
              \* 排在前面的事件不产生输出，一并视为已消费，避免英文按键被挡在事件后面
              /\ ~bypass /\ ~Full /\ preedit = <<>> /\ OnlyEvents(pending)
              /\ behind \/ pending # <<>> \/ (kind[k] = "X" /\ outq[ctx] # <<>>)
              /\ \/ pending = <<>> /\ IsText(k) /\ Queue(k)
                 \/ /\ ~IsLetter(k) /\ EmitThenPass(<<>>, k)
                    /\ cancelSeq' = k /\ Send(Input(k, k))
                    /\ IF "EventsStuck" \in Bugs
                       THEN /\ passes' = IF Resumable THEN passes \cup {k} ELSE passes
                            /\ UNCHANGED <<pending, swallowed>>
                       ELSE /\ passes' = IF Resumable THEN passes \cup {k} \cup Range(pending)
                                         ELSE passes
                            /\ pending' = <<>>
                            /\ swallowed' = swallowed \cup Range(pending)
                    /\ UNCHANGED bypass
              /\ UNCHANGED waiting
           \/ \* 未确认的透传按键数已达窗口上限：停止发送，转入 bypass 模式
              /\ ~bypass /\ pending = <<>> /\ behind /\ Full
              /\ "UnboundedPass" \notin Bugs
              /\ EmitThenPass(<<>>, k) /\ bypass' = TRUE
              /\ UNCHANGED <<pending, waiting, passes, cancelSeq, swallowed, c2s>>
           \/ /\ ~bypass /\ pending = <<>> /\ behind /\ Full
              /\ "UnboundedPass" \in Bugs
              /\ EmitThenPass(<<>>, k)
              /\ cancelSeq' = k /\ Send(Input(k, k)) /\ passes' = passes \cup {k}
              /\ UNCHANGED <<pending, waiting, bypass, swallowed>>
           \/ \* 正常路径：发送给 Server 并同步等待结果
              /\ ~bypass /\ ~Full /\ pending = <<>> /\ ~behind /\ outq[ctx] = <<>>
              /\ Queue(k) /\ waiting' = TRUE
  /\ UNCHANGED <<kind, aim, typed, ctx, preedit, muted, raw, refusals, applied,
                 confirmed, link, srv, s2c, extra, count>>

Deliver == DeliverKey \/ DeliverEvent \/ Overflow

\* 同步等待超时：若处于 composition 中或按键为可打印字符则保留在队列中等待，其余直接透传给宿主。
SyncTimeout ==
  /\ waiting /\ waiting' = FALSE
  /\ LET k == pending[1] IN
     \/ /\ preedit # <<>> \/ IsText(k)
        /\ UNCHANGED <<pending, doc, outq, passes, cancelSeq, c2s>>
     \/ /\ preedit = <<>> /\ ~IsLetter(k) /\ pending' = <<>>
        /\ EmitThenPass(<<>>, k)
        /\ passes' = IF Resumable THEN passes \cup {k} ELSE passes
        /\ IF "PassWithoutCancel" \in Bugs
           THEN UNCHANGED <<cancelSeq, c2s>> ELSE CancelAll(k)
  /\ UNCHANGED <<kind, aim, typed, osq, ctx, keyCtx, lastKey, preedit, muted,
                 dropped, swallowed, raw, refusals, applied, confirmed, bypass,
                 link, srv, s2c, extra, count>>

\* 队首输入等待已满上限（如 1s），或协议窗口已满时又收到新输入：触发放弃等待。
\* 正在回调中的按键需要一并决策，否则选字键会在原始输入留下之后才被透传，变成“a”后紧跟一个空格。
\* 鼠标选词例外：此时队列中仍有未处理输入，点击的不是当前候选，稍后会被直接忽略。
Decided == SelectSeq(InHand, LAMBDA k : kind[k] # "M")
\* 若队列前面仅有事件，说明没有 composition 需要保护，当前回调中的按键留待后续照常处理，
\* 否则会无故拦截 Ctrl+C 等组合键。
WithHand == IF Composing \/ "HandNotCounted" \in Bugs THEN Decided ELSE <<>>
GiveUp ==
  /\ ~waiting /\ (pending # <<>> \/ PickBlocked)
  /\ LET hand == IF "HandIgnored" \in Bugs THEN <<>> ELSE WithHand
         last == IF hand = <<>> THEN lastKey ELSE hand[1]
     IN /\ Abandon(pending \o hand)
        /\ osq' = IF hand = <<>> THEN osq ELSE Tail(osq)
        /\ lastKey' = last
        /\ keyCtx' = IF hand = <<>> THEN keyCtx ELSE [keyCtx EXCEPT ![last] = ctx]
        /\ CancelAll(last)
  /\ passes' = IF Resumable THEN passes \cup Range(pending) ELSE passes
  /\ bypass' = TRUE
  /\ UNCHANGED <<kind, aim, typed, ctx, waiting, muted, swallowed, refusals,
                 applied, confirmed, link, srv, s2c, extra, count>>

\* Server 追上最新取消水位后退出 bypass 模式、恢复正常输入。实际实现会等到词边界（控制键、
\* 输入停顿或切换输入框）再恢复；输入停顿有本地上限，因此总恢复时间依然有界。
Resume ==
  /\ bypass /\ ~behind /\ Up /\ ~waiting /\ bypass' = FALSE
  /\ UNCHANGED <<env, text, passes, applied, cancelSeq, confirmed, 
                 link, srv, chan, extra, count>>

\* 引擎可能仍处于 composition 中；preedit 损坏丢失时凭最近未取消的回复判断。
EngineComposing == \/ preedit # <<>>
                   \/ cand # 0 /\ applied > cancelSeq /\ "TrustPreedit" \notin Bugs

\* 切换窗口或在同一输入框内移动光标都视为切换输入上下文：已显示且尚未选字的 preedit 以原始
\* 输入留在原输入框，未处理的排队输入全部丢弃。尚未写入的输出会先尝试立即同步写入（对应 Grant），
\* 未获准则直接丢弃，不能延后写入（因为同一个 TSF context 可能已指向新的输入框）。若前文尚未写入，
\* preedit 此时也不会显示在框中，故一并丢弃。除此之外，本模型假设 preedit 已显示；宿主拒绝显示的情况见 HostText。
Blur ==
  /\ ~waiting /\ ctx < MaxCtx /\ ctx' = ctx + 1
  /\ LET stay == IF Picks(pending) = {} /\ outq[ctx] = <<>> THEN preedit ELSE <<>>
         late == IF "WriteAfterBlur" \in Bugs THEN SelectSeq(outq[ctx], LAMBDA i : i.t = "text")
                 ELSE <<>>
     IN /\ outq' = [outq EXCEPT ![ctx] = late]
        /\ doc' = [doc EXCEPT ![ctx] = @ \o stay]
        /\ raw' = raw \cup Range(stay)
        /\ dropped' = dropped \cup (Range(preedit \o pending \o Flat(outq[ctx]))
                                     \ Range(stay \o Flat(late)))
  /\ passes' = IF Resumable THEN passes \cup Range(pending) ELSE passes
  /\ pending' = <<>> /\ preedit' = <<>>
     \* 按下状态的物理键可能在别的窗口释放，因此需要推进取消水位。若均无需清理则不发送取消，
     \* 以免在 bypass 期间反复切换窗口不断推迟恢复。
  /\ IF pending = <<>> /\ ~EngineComposing /\ down <= cancelSeq
     THEN UNCHANGED <<cancelSeq, c2s>> ELSE CancelAll(lastKey)
  /\ UNCHANGED <<kind, aim, typed, osq, keyCtx, lastKey, waiting, muted,
                 swallowed, refusals, applied, confirmed, bypass, link, srv,
                 s2c, extra, count>>

----------------------------------------------------------------------------
\* TIP：连接管理与结果接收

\* Attach 请求携带 TIP 已知的中英文模式，确保重建新 session 后模式不丢失。
Connect ==
  /\ phase = "down" /\ ~opened /\ conn < MaxConn
  /\ conn' = conn + 1 /\ phase' = "attaching" /\ opened' = TRUE
     \* 新连接建立后，旧连接中尚未处理的消息立即作废；不过引擎可能正在处理旧连接的某一条消息
  /\ \E busy \in 0..conn : c2s' = [n \in 1..MaxConn |->
       IF n = conn + 1
       THEN <<[t |-> "attach", sid |-> sid, c |-> cancelSeq, a |-> applied,
               m |-> mode]>>
       ELSE IF n = busy THEN SubSeq(c2s[n], 1, IF c2s[n] = <<>> THEN 0 ELSE 1)
       ELSE <<>>]
  /\ UNCHANGED <<env, text, ctl, sid, mode, srv, s2c, extra, count>>

\* 连接断开：Server 可能仍会读出已写入通道的任意前缀；发往 TIP 的在途消息全部丢失。
Disconnect ==
  /\ phase # "down" /\ conn < FaultLimit
  /\ \E i \in 0..Len(c2s[conn]) :
        c2s' = [c2s EXCEPT ![conn] = SubSeq(@, 1, i)]
  /\ phase' = "down" /\ opened' = FALSE /\ s2c' = <<>>
  /\ passes' = IF Resumable THEN passes ELSE {}
  /\ UNCHANGED <<env, text, applied, cancelSeq, confirmed, bypass, conn, sid,
                 mode, srv, extra, count>>

\* 底层 Link 必须等待当前 Named Pipe 彻底关闭后才能再次发起 Connect，该过程独立于按键与超时定时器。
CloseOrphan ==
  /\ Orphan /\ "TrustDown" \notin Bugs /\ opened' = FALSE
  /\ UNCHANGED <<env, text, ctl, phase, conn, sid, mode, srv, chan, extra, count>>

\* 仅在没有任何未决输入时发起空闲状态核对（Probe）。后续到达的按键照常入队，输入位置变化后直接忽略该次快照。
Cut == <<ctx, lastKey, cancelSeq>>
CanProbe == Probes /\ Up /\ pending = <<>> /\ passes = {} /\ ~behind
            /\ ~Probing /\ "NoProbe" \notin Bugs
Probe ==
  /\ CanProbe /\ Send(<<[t |-> "probe", cut |-> Cut, c |-> cancelSeq]>>)
  /\ UNCHANGED <<env, text, ctl, link, srv, s2c, extra, count>>

\* 已取消的 seq 可能从未发往 Server。没有 composition 时，历史候选列表版本号没有意义。
Matches(p) ==
  /\ sid = p.sid /\ cancelSeq = p.c /\ Max(applied, cancelSeq) = Max(p.last, p.c)
  /\ preedit = p.comp \/ "IgnoreView" \in Bugs
  /\ preedit # <<>> => cand = p.d
  /\ "StrictProbeMode" \in Bugs => mode = p.m

RecvProbe ==
  /\ s2c # <<>> /\ Head(s2c).t = "probe"
  /\ LET p == Head(s2c)
         stale == p.cut # Cut /\ "StaleProbe" \notin Bugs
     IN
     IF stale \/ Matches(p)
     THEN /\ s2c' = Tail(s2c)
          \* 全局共享模式可能被其他 TIP 修改。只采纳当前位置（Cut）一致的快照中的模式，不因此触发连接重建。
          /\ mode' = IF stale \/ "IgnoreProbeMode" \in Bugs THEN mode ELSE p.m
          /\ UNCHANGED <<phase, opened, sid, bypass, preedit, cancelSeq, cand, dropped>>
     ELSE \* 状态出现分歧时不猜测丢失的内容：直接断开旧连接、保留 seq 递增，由下一次 Attach 重建新 session。
          /\ phase' = "down" /\ opened' = FALSE /\ sid' = 0 /\ bypass' = TRUE /\ cancelSeq' = lastKey
          /\ preedit' = <<>> /\ cand' = 0 /\ dropped' = dropped \cup Range(preedit)
          /\ s2c' = <<>> /\ UNCHANGED mode
  /\ UNCHANGED <<env, ctx, keyCtx, lastKey, pending, waiting, outq, muted,
                 swallowed, raw, refusals, passes, applied, confirmed, conn,
                 srv, c2s, down, count>>

\* Server 已切换到新 session，但宿主线程仍在同步等待一个会留下 preedit 的按键：先解除同步等待。
\* 真正的放弃逻辑交由定时器或下一个按键回调执行，届时才能获知后续是否紧跟着选字键。
WaitIsVain == /\ waiting /\ "EnterAfterRaw" \notin Bugs
              /\ preedit # <<>> \/ IsLetter(pending[1])
StopWaiting ==
  /\ s2c # <<>> /\ Head(s2c).t = "attached" /\ sid \notin {0, Head(s2c).sid}
  /\ WaitIsVain /\ waiting' = FALSE
  /\ UNCHANGED <<env, ctx, keyCtx, lastKey, pending, preedit, outq, muted, dropped,
                 swallowed, raw, refusals, ctl, link, srv, chan, extra, count>>

RecvAttached ==
  /\ s2c # <<>> /\ Head(s2c).t = "attached"
  /\ s2c' = Tail(s2c) /\ phase' = "up"
  /\ LET m == Head(s2c) IN
     /\ sid' = m.sid /\ mode' = m.m
     /\ IF sid \in {0, m.sid}
        THEN \* 恢复同一 session：按 seq 补发 Server 尚未见过的输入，再发 Sync 补齐最新取消水位。
             \* 已取消的输入同样补发，其 seq 都小于 pending 中的输入
             LET cancelled == IF "ResendSkipsCancelled" \in Bugs THEN <<>>
                              ELSE SelectSeq([k \in 1..cancelSeq |-> k], LAMBDA k : k \in passes)
                 unseen == SelectSeq(cancelled \o pending, LAMBDA k :
                             k > m.last \/ "EngineRepeats" \in Bugs)
             IN /\ c2s' = [c2s EXCEPT ![conn] = @
                     \o [i \in 1..Len(unseen) |-> Input(unseen[i], cancelSeq)[1]]
                     \o Sync(cancelSeq, applied)]
                /\ passes' = {k \in passes : k > m.last}
                \* 取消水位随 Attach 送达，但已取消的输入可能尚未处理
                /\ confirmed' = IF passes' = {} THEN Max(confirmed, m.c) ELSE confirmed
                /\ UNCHANGED <<pending, waiting, preedit, cancelSeq, dropped,
                               raw, doc, outq, osq, lastKey, keyCtx>>
        ELSE \* 原 session 已不存在：放弃旧 composition 且不重发输入。与 GiveUp 一致，回调中的按键一并决策
             LET hand == IF waiting \/ "AttachIgnoresHand" \in Bugs THEN <<>> ELSE WithHand
                 last == IF hand = <<>> THEN lastKey ELSE hand[1]
             IN
             /\ ~WaitIsVain
             /\ osq' = IF hand = <<>> THEN osq ELSE Tail(osq)
             /\ lastKey' = last
             /\ keyCtx' = IF hand = <<>> THEN keyCtx ELSE [keyCtx EXCEPT ![last] = ctx]
             /\ IF waiting /\ (preedit = <<>> \/ "EnterAfterRaw" \in Bugs)
                THEN /\ EmitThenPass(Text(preedit), pending[1])
                     /\ pending' = <<>> /\ preedit' = <<>>
                     /\ raw' = raw \cup Range(preedit) /\ UNCHANGED dropped
                ELSE Abandon(pending \o hand)    \* 若原始输入已留在框中，禁止再透传 Enter 等控制键
             /\ waiting' = FALSE
             /\ cancelSeq' = last /\ confirmed' = last /\ passes' = {}
             \* 放弃旧 session 的输入后，在发起 Probe 之前必须先让新 session 获知最新取消水位。
             /\ IF "SkipFreshSync" \in Bugs THEN UNCHANGED c2s
                ELSE c2s' = [c2s EXCEPT ![conn] = @ \o Sync(last, applied)]
  /\ UNCHANGED <<kind, aim, typed, ctx, muted, swallowed, refusals, applied,
                 bypass, conn, opened, srv, extra, count>>

RecvSynced ==
  /\ s2c # <<>> /\ Head(s2c).t = "synced"
  /\ s2c' = Tail(s2c)
  /\ LET m == Head(s2c)
     IN /\ confirmed' = Max(confirmed, m.c)
        /\ mode' = IF "SyncKeepsMode" \in Bugs THEN mode ELSE m.m
        /\ passes' = {k \in passes : k > m.c}
  /\ UNCHANGED <<env, text, applied, cancelSeq, bypass, phase, conn, sid, opened, c2s, srv,
                 extra, count>>

\* 每条 Update 对应一个输入；只有 pending 队首输入正在等待结果，其余均已作废。
RecvUpdate ==
  /\ s2c # <<>> /\ Head(s2c).t = "update"
  /\ s2c' = Tail(s2c)
  /\ LET m == Head(s2c)
         valid == \/ pending # <<>> /\ m.k = Head(pending)
                  \/ "ApplyCancelled" \in Bugs
     IN
     /\ mode' = m.m
     /\ confirmed' = Max(confirmed, m.c)
     /\ passes' = {k \in passes : k > m.k}
     /\ IF ~valid
        THEN UNCHANGED <<pending, waiting, preedit, swallowed, applied, doc, outq, cand>>
        ELSE /\ applied' = m.k /\ cand' = IF m.comp = <<>> THEN 0 ELSE m.d
             /\ preedit' = m.comp
             /\ pending' = SelectSeq(pending, LAMBDA k : k # m.k)
             /\ waiting' = FALSE
             /\ IF m.handled
                THEN /\ Emit(Text(m.commit))
                     /\ swallowed' = IF m.k \in Range(m.commit \o m.comp)
                                     THEN swallowed ELSE swallowed \cup {m.k}
                ELSE /\ UNCHANGED swallowed
                     /\ IF waiting
                        THEN EmitThenPass(Text(m.commit), m.k)
                        ELSE Emit(Text(m.commit) \o Item(m.k))
  /\ UNCHANGED <<kind, aim, typed, osq, ctx, keyCtx, lastKey, muted, dropped, raw,
                 refusals, cancelSeq, bypass, phase, conn, sid, opened, c2s,
                 srv, down, count>>

----------------------------------------------------------------------------
\* Server

Reply(n, msgs) ==
  s2c' = IF n = conn /\ phase # "down" THEN s2c \o msgs ELSE s2c

\* 取消操作触发时，Server 通知引擎清空 preedit 并重置物理键状态：之后的按键释放不再有效，
\* 不会误切模式也不会产生输出。具体实现参见 common/proto/input.proto 中的 Progress。
Holds(c) == IF eheld <= c /\ "KeepKeys" \notin Bugs THEN 0 ELSE eheld

\* 引擎对输入的可能反应集合：base 为处理前的 composition，h 表示引擎认为特定物理键正被按住，
\* now 为处理前的模式，m 为处理后的模式。
Reactions(k, base, h, now) ==
  LET anyMode == IF Modes THEN {0, 1} ELSE {now}
      R(handled, commit, new, modes) ==
        [handled : {handled}, commit : {commit}, comp : {new}, m : modes]
      quiet(modes) == R(TRUE, <<>>, base, modes) \cup R(TRUE, base, <<>>, modes)
      letter == R(TRUE, <<>>, Append(base, k), {now})
                \cup R(TRUE, Append(base, k), <<>>, {now})
                \cup R(FALSE, base, <<>>, {now})
                \cup (IF base = <<>> THEN {} ELSE R(TRUE, base, <<k>>, {now}))
  IN CASE kind[k] = "E" -> quiet(anyMode)
       [] kind[k] = "M" -> quiet({now})
       [] kind[k] = "D" -> R(TRUE, <<>>, base, {now})
          \* 释放 Shift 可能切换中英文模式；如果引擎之前没见过对应的按下，Server 不会把释放交给引擎
       [] kind[k] = "U" -> R(TRUE, <<>>, base, IF h THEN anyMode ELSE {now})
       [] IsLetter(k) -> letter
       [] kind[k] = "S" -> letter \cup quiet({now})
       [] IsControl(k) -> quiet({now}) \cup R(FALSE, base, <<>>, anyMode)
          \* 引擎不消费英文字母，也不会拦截它
       [] kind[k] = "A" -> R(FALSE, base, <<>>, {now})

\* 清空 composition 后的模式状态：composition 期间的临时英文模式会随之结束，此时没有新输入触发。
Cleared(base) == IF Modes /\ comp # <<>> /\ base = <<>> THEN {smode, 0} ELSE {smode}

\* 仍可能需要重发给 TIP 的未确认 Update 结果
Unacked(box, a, c) == SelectSeq(box, LAMBDA u : u.k > a /\ u.k > c)

SrvAttach(n) ==
  /\ c2s[n] # <<>> /\ Head(c2s[n]).t = "attach" /\ n > srvConn
  /\ srvConn' = n
     \* 新连接接管后，旧连接中尚未处理的残留消息直接作废
  /\ c2s' = [i \in 1..MaxConn |-> IF i < n THEN <<>>
                                  ELSE IF i = n THEN Tail(c2s[n]) ELSE c2s[i]]
  /\ LET a == Head(c2s[n])
         resumed == a.sid = srvSid
         \* 恢复旧 session 时无需在 Attach 阶段处理取消：TIP 随后发出的每条消息都会携带取消水位
         last    == IF resumed THEN sLast ELSE a.c
         box     == IF ~resumed THEN <<>> ELSE Unacked(outbox, a.a, a.c)
         m       == IF GlobalAscii \/ resumed \/ a.m < 0 \/ "ModeLost" \in Bugs THEN smode ELSE a.m
     IN /\ sLast' = last /\ outbox' = box /\ smode' = m
        /\ srvSid' = IF a.sid = 0 /\ srvConn # 0 THEN srvSid + 1 ELSE srvSid
        /\ IF resumed THEN UNCHANGED <<ran, sCand, eheld>>
           ELSE ran' = 0 /\ sCand' = 0 /\ eheld' = 0
        /\ comp' = IF resumed THEN comp ELSE <<>>
        /\ Reply(n, <<[t |-> "attached", sid |-> srvSid', last |-> last,
                       c |-> a.c, m |-> m]>>
                    \o (IF "NoResultResend" \in Bugs THEN <<>>
                        ELSE [i \in 1..Len(box) |-> [box[i] EXCEPT !.m = m]]))
  /\ sCancel' = Head(c2s[n]).c
  /\ UNCHANGED <<env, text, ctl, link, extra, count>>

SrvInput(n) ==
  /\ n = srvConn /\ c2s[n] # <<>> /\ Head(c2s[n]).t = "input"
  /\ c2s' = [c2s EXCEPT ![n] = Tail(@)] /\ sCancel' = Max(sCancel, Head(c2s[n]).c)
  /\ LET i == Head(c2s[n])
         base == IF sLast <= i.c THEN <<>> ELSE comp
         held == Holds(Max(sCancel, i.c))
     IN IF i.k <= sLast /\ "EngineRepeats" \notin Bugs
        THEN UNCHANGED <<sLast, comp, outbox, smode, ran, sCand, eheld, s2c>>
        ELSE \E now \in Cleared(base) : \E r \in Reactions(i.k, base, held # 0, now) :
             LET u == [t |-> "update", k |-> i.k, c |-> i.c, handled |-> r.handled,
                       commit |-> r.commit, comp |-> r.comp, m |-> r.m,
                       d |-> sCand']
             IN \* 按键释放等未改变候选列表的输入不更新候选版本号，否则用户随后的鼠标点击会被误判过期
                /\ sCand' = IF "M" \notin Kinds THEN IF r.comp = <<>> THEN 0 ELSE 1
                            ELSE IF kind[i.k] \in {"E", "D", "U"} /\ r.comp = base
                            THEN sCand ELSE i.k
                /\ eheld' = CASE kind[i.k] = "D" /\ i.k > i.c -> i.k
                              [] kind[i.k] = "U" -> 0 [] OTHER -> held
                /\ sLast' = i.k /\ smode' = r.m /\ ran' = ran + 1
                \* 已取消的按键仅用于更新引擎内部状态开关，不保留其产生的 composition
                /\ comp' = IF i.k <= i.c THEN <<>> ELSE r.comp
                /\ outbox' = Unacked(Append(outbox, u),
                       IF "TrimEarly" \in Bugs THEN i.k - 1 ELSE i.a, i.c)
                /\ Reply(n, <<u>>)
  /\ UNCHANGED <<env, text, ctl, link, srvSid, srvConn, extra, count>>

SrvSync(n) ==
  /\ n = srvConn /\ c2s[n] # <<>> /\ Head(c2s[n]).t = "sync"
  /\ c2s' = [c2s EXCEPT ![n] = Tail(@)] /\ sCancel' = Max(sCancel, Head(c2s[n]).c)
  /\ LET y == Head(c2s[n]) IN
     /\ comp' = IF sLast <= y.c THEN <<>> ELSE comp
     /\ outbox' = Unacked(outbox, y.a, y.c)
     /\ eheld' = Holds(Max(sCancel, y.c))
     /\ smode' \in Cleared(comp')
     /\ Reply(n, <<[t |-> "synced", c |-> y.c, m |-> smode', last |-> sLast]>>)
  /\ UNCHANGED <<env, text, ctl, link, srvSid, srvConn, sLast, ran, sCand, extra, count>>

\* 其他 TIP 修改全局共享模式不会改变本 TIP 的 Cut，且修改可能发生在 Probe 快照返回途中。
OtherTipMode ==
  /\ GlobalAscii /\ smode' = 1 - smode
  /\ UNCHANGED <<env, text, ctl, link, srvSid, srvConn, sLast, comp, outbox,
                 ran, sCand, sCancel, eheld, chan, extra, count>>

\* Probe 与普通输入共用同一 FIFO 通道，用于读取该时间点上的当前模式与已上报的 composition，不改变引擎处理进度。
SrvProbe(n) ==
  /\ Probes /\ n = srvConn /\ c2s[n] # <<>> /\ Head(c2s[n]).t = "probe"
  /\ c2s' = [c2s EXCEPT ![n] = Tail(@)]
  /\ Reply(n, <<[t |-> "probe", cut |-> Head(c2s[n]).cut, sid |-> srvSid,
                  last |-> sLast, c |-> sCancel, comp |-> comp, d |-> sCand, m |-> smode]>>)
  /\ UNCHANGED <<env, text, ctl, link, srv, extra, count>>

\* Server 崩溃后由新实例接替。TIP 延迟感知到断线的情形，等价于旧 Server 先变慢随后崩溃。
Crash ==
  /\ crashes < MaxCrash /\ conn < FaultLimit /\ crashes' = crashes + 1
  /\ srvSid' = srvSid + 1 /\ srvConn' = 0 /\ sLast' = 0 /\ comp' = <<>>
  /\ outbox' = <<>> /\ smode' \in AnyMode /\ ran' = 0
  /\ sCand' = 0 /\ sCancel' = 0 /\ eheld' = 0
  /\ c2s' = [n \in 1..MaxConn |-> <<>>] /\ s2c' = <<>>
  /\ phase' = "down" /\ opened' = FALSE /\ passes' = IF Resumable THEN passes ELSE {}
  /\ UNCHANGED <<env, text, applied, cancelSeq, confirmed, bypass, conn, sid,
                 mode, extra, expires, injected>>

\* 断线期间 Server 侧的 session 租约过期。此时 TIP 可能正在重连，Attach 消息可能已在途中。
Expire ==
  /\ expires < MaxExpire /\ srvConn # 0
  /\ phase = "down" \/ srvConn # conn
  /\ expires' = expires + 1 /\ srvSid' = srvSid + 1
  /\ sLast' = 0 /\ comp' = <<>> /\ outbox' = <<>> /\ smode' \in AnyMode /\ ran' = 0
  /\ sCand' = 0 /\ sCancel' = 0 /\ eheld' = 0
  \* 旧连接上残留的消息随 session 过期一并作废
  /\ c2s' = [c2s EXCEPT ![srvConn] = <<>>]
  /\ UNCHANGED <<env, text, ctl, link, srvConn, s2c, extra, crashes, injected>>

\* 候选窗的显隐由 Server 的 I/O 线程负责（详见 CandidateWindow）。I/O 线程收到消息后立即登记
\* 取消水位，无需等待引擎线程处理到该位置；连接一旦断开，也立即丧失显示候选窗的资格。
\* 本模块假设消息立即到达 I/O 线程，通道传输延迟由 CandidateWindow 单独建模。
Registered == LET q == c2s[srvConn] IN
              IF q = <<>> \/ "CancelByQueue" \in Bugs THEN sCancel ELSE q[Len(q)].c
Licensed   == srvConn # 0 /\ srvConn = conn /\ Up /\ comp # <<>> /\ sLast > Registered

----------------------------------------------------------------------------
Serve(n) == SrvAttach(n) \/ SrvInput(n) \/ SrvSync(n) \/ SrvProbe(n)
Server == \E n \in 1..MaxConn : Serve(n)
Recv   == StopWaiting \/ RecvAttached \/ RecvSynced \/ RecvUpdate \/ RecvProbe
Host   == \/ \E c \in 1..MaxCtx : Grant(c) \/ OutputTimeout(c) \/ LoseTail(c)
          \/ Inject \/ InjectLost \/ DeliverInjected \/ Deliver

\* 历史辅助变量：仅记录用户客观操作与信道丢包，不影响协议状态转移。
Letters(q) == {k \in Range(q) : IsLetter(k)}
History ==
  /\ chosen' =
       LET k     == lastKey'
           pick  == k # lastKey /\ (kind[k] = "S" \/ (kind[k] = "M" /\ k \notin dropped'))
           all   == chosen \cup (IF pick THEN Letters(preedit \o pending) ELSE {})
           \* 引擎返回结果后仍处于 composition 状态，说明该按键实际上并未触发选字
           again == /\ applied' # applied /\ IsPick(applied')
                    /\ \A p \in Range(pending') : ~IsPick(p)
       IN (IF again THEN all \ Range(preedit') ELSE all)
            \cap (raw' \cup Range(preedit' \o pending'))
  /\ lostSent' =
       LET sent(q) == {q[i].k : i \in {j \in 1..Len(q) : q[j].t = "input"}}
           cut     == UNION {sent(c2s[n]) \ sent(c2s'[n]) : n \in 1..MaxConn}
       IN IF srvSid' # srvSid THEN {}
          ELSE {k \in lostSent \cup cut : k > sLast' /\ k \in Range(pending')}

Settled == Up /\ s2c = <<>> /\ c2s[conn] = <<>>
\* 开启全局共享模式时，即使通道空闲模式也可能随时变化，该场景改由 ModeConverges 单独验证。
ModeConsistent == GlobalAscii \/ mode = smode
Aligned == /\ sid = srvSid /\ cancelSeq = sCancel /\ Max(applied, cancelSeq) = Max(sLast, sCancel)
           /\ preedit = comp /\ ModeConsistent /\ (comp # <<>> => cand = sCand)

\* 故障注入：仅在正常握手且通道空闲时扰动单个状态字段。协议动作不可读取 injected。
Upset ==
  /\ Damage # "none" /\ ~injected /\ conn = 1 /\ Settled /\ Aligned
  /\ ~bypass /\ ~waiting /\ ~behind /\ pending = <<>> /\ passes = {}
  /\ injected' = TRUE
  /\ \/ /\ Damage = "phase" /\ typed = 0 /\ phase' = "down"
        /\ UNCHANGED preedit
     \/ /\ Damage = "view" /\ preedit # <<>> /\ preedit' = <<>>
        /\ UNCHANGED phase
  /\ UNCHANGED <<env, ctx, keyCtx, lastKey, pending, waiting, outq, muted, dropped,
                 swallowed, raw, refusals, ctl, conn, sid, mode, srv, chan, extra,
                 crashes, expires, opened>>

Move == \/ Type \/ Host \/ SyncTimeout \/ GiveUp \/ Resume \/ Blur
         \/ Connect \/ Disconnect \/ Recv
         \/ Server \/ Crash \/ Expire \/ Upset \/ CloseOrphan \/ Probe \/ OtherTipMode
Next == Move /\ History

\* 仅要求 TIP 自身的定时器和按键回调最终会执行，不对 Server 的响应性作任何假设。
\* 当 HostFaults 为 TRUE 时，也不假设宿主一定会批准编辑请求。
LocalFairness ==
  /\ \A c \in 1..MaxCtx : WF_vars(IF HostFaults THEN OutputTimeout(c) ELSE Grant(c))
  /\ WF_vars(Inject) /\ WF_vars(DeliverInjected \/ Deliver)
  /\ WF_vars(SyncTimeout) /\ WF_vars(GiveUp) /\ WF_vars(Resume)
  /\ WF_vars(CloseOrphan) /\ WF_vars(Probe)

ServerFairness == WF_vars(Connect) /\ WF_vars(Recv) /\ WF_vars(Server)

Spec         == Init /\ [][Next]_<<vars, hist>>
DeadSrvSpec  == Spec /\ LocalFairness                       \* Server 可能永不响应
LiveSpec     == Spec /\ LocalFairness /\ ServerFairness

----------------------------------------------------------------------------
\* 精化映射：尚未写入宿主的待输出内容在理想模型中视为已写入；Server 与传输信道对用户不可见。
Ideal == INSTANCE InputMethod WITH
  capacity <- IF ~Room THEN "full" ELSE IF Reserved THEN "reserved" ELSE "open",
  CanFill <- TRUE,
  unsent <- Range(Flat(outq[ctx])),
  offer <- [c \in 1..MaxCtx |-> IF outq[c] = <<>> THEN {} ELSE Range(Head(outq[c]).ks)],
  queue <- pending, comp <- preedit,
  out   <- [c \in 1..MaxCtx |-> doc[c] \o Flat(outq[c])],
  lost  <- dropped, eaten <- swallowed
Refines == Ideal!ISpec

----------------------------------------------------------------------------
\* 安全性（Safety）

View(c) == doc[c] \o Flat(outq[c])
           \o (IF c = ctx THEN preedit \o pending ELSE <<>>)
Increasing(s) == \A i \in 1..(Len(s) - 1) : s[i] < s[i + 1]

\* 1. 顺序性：同一输入框内的内容严格按输入顺序排列（这也同时排除了框内重复）。
InOrder == \A c \in 1..MaxCtx : Increasing(View(c))

\* 2. 恰好一次（Exactly-once）：每个已接收的输入有且仅有一个去向。
Places(k) == Cardinality({c \in 1..MaxCtx : k \in Range(View(c))})
             + (IF k \in dropped THEN 1 ELSE 0)
             + (IF k \in swallowed THEN 1 ELSE 0)
ExactlyOnce == \A k \in 1..lastKey : Places(k) = 1

\* 3. 窗口归属正确：任何内容都只出现在按键触发时所在的输入框中。
RightWindow == \A c \in 1..MaxCtx : \A k \in Range(View(c)) : keyCtx[k] = c

\* 4. 丢弃有据：每次丢弃都必须对应当时确实发生的合法原因，“可能发生故障”不能成为无故丢弃的借口。
\*    宿主每次只处理输出队列队首，因此宿主拒绝的必然是队首的整项内容。
Refused(k) == HostFaults /\ \E c \in 1..MaxCtx :
  /\ outq[c] # <<>> /\ k \in Range(Head(outq[c]).ks)
  /\ outq'[c] = Tail(outq[c]) /\ doc' = doc
DropsJustified == [][\A k \in dropped' \ dropped :
  \/ IsEvent(k)
  \/ ctx' # ctx                             \* 切换了输入框
  \/ Refused(k)                             \* 已提交给宿主，但宿主拒绝接受
  \/ kind[k] = "X" /\ k \in Range(Flat(outq[ctx]))   \* 组合键无法原生透传给宿主
  \/ /\ k = lastKey' /\ lastKey' # lastKey  \* 输出已满、auto-repeat 限流或因前文被拒而禁发
     /\ Load >= OutCap \/ Throttle(k) \/ k \in muted
  \/ /\ (bypass' /\ ~bypass) \/ sid' # sid  \* 引擎未返回结果（进入 bypass 或重建 session）
        \* 控制键仅在仍有 composition 或未决按键时一并丢弃，字母仅在其后按过选字键时才允许丢弃
     /\ \/ IsControl(k) /\ Composing
        \/ \E p \in dropped' \ dropped : p >= k /\ IsPick(p)]_vars
\*    此外，引擎绝不会拦截吞掉输入字母或英文字母。
LettersNotSwallowed == \A k \in swallowed : ~IsLetter(k) /\ kind[k] # "A"

\* 5. 最终状态一致：当通道中没有在途消息时，两端的 preedit/composition、模式与取消水位必须一致。
\*    断言引擎认为仍处于按下状态的物理键，在输入 k 之前确实尚未释放。
ReleasedBefore(k, h) == h # 0 => \A u \in (h + 1)..(k - 1) : kind[u] # "U"
Agreement == Settled => /\ preedit = comp /\ ModeConsistent
                        /\ pending = <<>> /\ passes = {}
                        /\ ~behind
                        /\ ReleasedBefore(lastKey + 1, eheld)

\* 6. 宿主线程单键等待：宿主线程同一时间最多只同步等待一个按键。
OneWait == waiting => Len(pending) = 1

\* 7. 队列有界：所有队列长度均有固定上限，与打字速度、Server 状态和宿主响应无关。
Bounded ==
  /\ Len(pending) + Cardinality(passes) <= Window
  /\ \A n \in 1..MaxConn : Len(c2s[n]) <= Window + 2 + (IF HasProbe(c2s[n]) THEN 1 ELSE 0)
  /\ Up => Len(SelectSeq(c2s[conn] \o s2c, LAMBDA m : m.t = "probe")) <= 1
  /\ Len(outbox) <= Window
  /\ \A c \in 1..MaxCtx : Len(outq[c]) <= OutCap

\* 8. 拒绝后禁发控制键：前文被宿主拒绝后，TIP 当时已收到的控制键绝不再送出。
\*    本性质直接验证最终写入结果，不依赖 muted 的具体维护方式。
NoSendAfterRefusal ==
  \A r \in refusals : \A k \in Range(doc[r.c]) :
    IsControl(k) /\ k > r.first => k > r.upto

\* 9. 有效鼠标选词：引擎实际执行的鼠标选词，针对的一定是引擎当前的候选列表。
ClickOnShown ==
  srvConn # 0 /\ c2s[srvConn] # <<>> =>
    LET i == Head(c2s[srvConn]) IN
    i.t = "input" /\ kind[i.k] = "M" /\ i.k > sLast /\ i.k > i.c
      => comp # <<>> /\ aim[i.k] = sCand

\* 10. 已选字字母不退回原始输入：经过选字的字母绝不会以原始输入形式留框。
\*     放弃等待或重建 session 时，正在按键回调中处理的选字键也计入在内。
PickedNeverRaw == chosen \cap raw = {}
PickInHand == [][((~bypass /\ bypass') \/ sid' # sid) /\ InHand # <<>> /\ kind[InHand[1]] = "S"
                 => \A k \in raw' \ raw : ~IsLetter(k)]_vars

\* 11. 候选窗资格有效：具备候选窗显示资格时，TIP 必然仍处于 composition 或有排队输入；取消后不会靠旧输入重新获得资格。
CandidatesCurrent == Licensed => preedit # <<>> \/ pending # <<>>

\* 12. 物理键状态新鲜：引擎处理每个输入时看到的物理键按下状态都是最新的，而非仅在空闲时一致。
KeysFresh ==
  srvConn # 0 /\ c2s[srvConn] # <<>> =>
    LET i == Head(c2s[srvConn]) IN
    i.t = "input" /\ i.k > sLast /\ i.k > i.c
      => ReleasedBefore(i.k, Holds(Max(sCancel, i.c)))

\*     物理键按下完整：引擎只看到成对的按键周期，收到自动重复或释放之前必定见过对应的按下。
WholePress ==
  srvConn # 0 /\ c2s[srvConn] # <<>> =>
    LET i == Head(c2s[srvConn]) IN
    i.t = "input" /\ i.k > sLast /\ i.k > i.c /\ (kind[i.k] = "U" \/ IsRepeat(i.k))
      => Holds(Max(sCancel, i.c)) # 0

\* 13. 失焦后不延迟写入：只有当前聚焦的输入框才允许存在待写入的输出队列。
NoLateWrite == \A c \in 1..MaxCtx : c # ctx => outq[c] = <<>>

\* 14. 组合键绝不重放：带修饰键的组合键绝不会通过注入重放给宿主。
ComboNotReplayed == \A i \in 1..Len(osq) : osq[i].inj => kind[osq[i].k] # "X"
\*     在没有 composition 时，也不会将其拖延到离开回调后才处理（要么同步等待，要么当场决定）。
ComboInHand == [][lastKey' # lastKey /\ kind[lastKey'] = "X" /\ ~Composing
                  /\ lastKey' \in Range(pending') => waiting']_vars

\* 协议内部一致性：所有未作废的 Update 结果必然对应 pending 队首的输入，不会被静默忽略。
AcksInOrder ==
  (s2c # <<>> /\ Head(s2c).t = "update"
     /\ Head(s2c).k > applied /\ Head(s2c).k > cancelSeq)
  => (pending # <<>> /\ Head(pending) = Head(s2c).k)

\* 引擎幂等有序：同一 session 内每个输入最多处理一次且严格按序，避免污染词频学习。
EngineOnce == [][srvSid' = srvSid /\ ran' = ran + 1 => sLast' > sLast]_vars

\* 顺序保持：同一 session 内，已取消的输入须等引擎处理后才能停止追踪（含断线重连），避免遗漏其中的模式切换。
CancelledKept == [][sid # 0 /\ sid' = sid /\ srvSid = sid =>
  \A k \in (passes \cup Range(pending)) \ (passes' \cup Range(pending')) : k <= sLast]_vars

\* 引擎不得越过 TIP 仍在追踪的较早输入。进入 bypass 后未发送的输入不受追踪，其 seq 空缺属正常情况。
NoSkip == [][srvSid' = srvSid /\ sid = srvSid /\ ran' = ran + 1 =>
  ~\E k \in passes \cup Range(pending) : sLast < k /\ k < sLast']_vars

\* 模式继承与同步：新建 session 沿用本地已知模式，全局共享模式则以 Attached 返回值为准。
ModeSurvives == [][sid # 0 /\ sid' # sid =>
  mode' = (IF GlobalAscii /\ sid' # 0 THEN Head(s2c).m ELSE mode)]_vars
ProbeMode == [][RecvProbe /\ sid' = sid =>
  mode' = (IF Head(s2c).cut = Cut THEN Head(s2c).m ELSE mode)]_vars

----------------------------------------------------------------------------
\* 活性（Liveness）

\* 即使 Server 永不响应，所有排队输入最终都会得出结果，每个输入框的输出队列也都会排空。
KeysResolve  == \A k \in Keys : (k \in Range(pending)) ~> (k \notin Range(pending))
OutputDrains == \A c \in 1..MaxCtx : (outq[c] # <<>>) ~> (outq[c] = <<>>)
HostReleased == waiting ~> ~waiting

\* 故障停止后，协议最终会恢复到正常输入状态。
Recovers == <>[](Up /\ ~behind /\ ~bypass)
\* 有限输入结束后，即使持续进行空闲状态核对（Probe），两端也必须收敛至一致，不能仅靠通道非空来满足 Agreement。
Stabilizes == <>[](Up /\ ~behind /\ ~bypass /\ pending = <<>> /\ passes = {} /\ Aligned)
\* 全局共享模式最终稳定后，即使不再按键，TIP 的本地模式最终也会追上。
ModeConverges == \A m \in AnyMode : (<>[](smode = m)) => <>[](mode = m)
ReturnsToInput == (injected /\ bypass) ~> (Up /\ ~behind /\ ~bypass)
NoFalseReset == [][sid # 0 => sid' # 0]_vars

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认模型确实覆盖了以下关键场景。
NeverResume       == ~(Up /\ conn > 1 /\ sid = 1 /\ preedit # <<>>)
NeverStuckAfterKey == ~(injected /\ Orphan /\ bypass /\ typed > 0)
NeverDisagrees == ~(injected /\ conn = 2 /\ sid = 1 /\ Settled /\ preedit # comp)
NeverRebuilt == ~(injected /\ Settled /\ sid > 1 /\ ~bypass /\ Aligned)
NeverCrossed == ~(Probing /\ pending # <<>>)
\* 断线时在传输途中丢失的输入，在重连后被重新发送
NeverResentKey    == ~(\E n \in 2..MaxConn : \E i \in 1..Len(c2s[n]) :
                         c2s[n][i].t = "input" /\ c2s[n][i].k \in lostSent)
NeverResentResult == ~(conn > 1 /\ s2c # <<>> /\ Len(s2c) > 1
                         /\ s2c[1].t = "attached" /\ s2c[1].sid = sid)
NeverBarrier      == ~(\E i \in 1..Len(osq) : osq[i].inj /\ pending # <<>>)
NeverNewServer    == ~(sid > 1 /\ doc[1] # <<>>)
NeverClickApplied == ~(\E k \in swallowed : kind[k] = "M" /\ k - 1 \in Range(doc[1]))
NeverEventAhead   == ~(\E e \in swallowed, k \in Range(doc[1]) :
                         kind[e] = "E" /\ e < k /\ kind[k] = "C" /\ e \in passes)
NeverWindowFull   == ~(Full /\ pending = <<>>)
NeverPickOverflow == [][~(GiveUp /\ Full /\ InHand # <<>> /\ IsPick(InHand[1])
                          /\ lastKey' = InHand[1])]_vars
NeverPickDropped  == ~(\E k, s \in dropped : k < s /\ IsLetter(k) /\ IsPick(s))
NeverMuted        == ~(muted \cap dropped # {})
NeverPickBlocked  == ~(~waiting /\ PickBlocked)
NeverOutputFull   == ~(~Room /\ InHand # <<>> /\ ~IsEvent(InHand[1]))
NeverStaleClick   == ~(InHand # <<>> /\ kind[InHand[1]] = "M" /\ pending = <<>> /\ ~waiting
                         /\ preedit # <<>> /\ aim[InHand[1]] # cand)
\* 漏掉物理键释放后，由后续第一个有效输入携带的取消水位清空引擎按键状态
NeverKeysReset    == ~(eheld # 0 /\ srvConn # 0 /\ c2s[srvConn] # <<>>
                         /\ LET i == Head(c2s[srvConn]) IN
                            /\ i.t = "input" /\ i.k > sLast /\ i.k > i.c /\ i.c >= eheld
                            /\ \E u \in (eheld + 1)..(i.k - 1) :
                                 kind[u] = "U" /\ u \in dropped)
\* 取消水位已在 I/O 层登记，但引擎线程仍在处理先前的旧输入
NeverCancelAhead  == ~(Up /\ srvConn = conn /\ comp # <<>>
                         /\ sLast > sCancel /\ sLast <= Registered)
\* 清空 composition 时，引擎自行切换了中英文模式
NeverModeCleared  == ~(s2c # <<>> /\ Head(s2c).t = "synced" /\ Head(s2c).m # mode)
NeverModeLearned  == ~(sid = 1 /\ mode = 1 /\ applied = 0)
\* 在按键回调中立即同步写入前文，随后直接原生透传当前按键
NeverWrittenInHand == [][~(/\ lastKey' # lastKey /\ ctx' = ctx
                            /\ Len(doc'[ctx]) > Len(doc[ctx]) + 1)]_vars
NeverFullyDone    == ~(lastKey = N /\ Settled /\ \A c \in 1..MaxCtx : outq[c] = <<>>)
=============================================================================
