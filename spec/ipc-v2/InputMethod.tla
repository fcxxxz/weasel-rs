---------------------------- MODULE InputMethod ----------------------------
(***************************************************************************)
(* 理想输入法模型：忽略网络传输、超时和进程崩溃，只定义每个按键允许的      *)
(* 最终处理结果。协议层（WeaselIpc）必须精化本规约，因此本模块中的每个动作 *)
(* 都代表输入法对用户的行为承诺。                                          *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
  N, Kinds, MaxCtx,
  HostFaults, \* 宿主可能拒绝输入法已提交的内容
  CanFill     \* 单独验证本层时，是否可能因容量不足而拒收输入
VARIABLES
  kind,     \* 输入事件类型："P" 拼音/码表字母，"R" 字母 auto-repeat，"S" 选字键（空格、数字、标点），
            \* "A" 英文字母，"C" 控制键，"X" 带 Ctrl/Alt/Win 的组合键，
            \* "M" 鼠标选词，"E"/"D"/"U" 不产生文本输出的事件
  ctx,      \* 当前焦点的输入框编号
  lastKey,  \* 输入法已接收的按键总数
  queue,    \* 已接收、等待引擎返回结果的按键队列
  comp,     \* 当前处于 composition 状态的预编辑（preedit）序列
  out,      \* 各个输入框当前已写入的内容
  lost, eaten,
  raw,      \* 最终以原始输入形式留在输入框中的按键集合
  capacity, \* 容量状态：open（正常）/ reserved（仅剩预留槽位）/ full（输出已满），由外部环境决定
  offer,    \* 各输入框中当前等待宿主接受的内容集合（由外部环境决定）
  unsent    \* 当前输入框中尚未送达宿主的内容集合（由外部环境决定）

ivars == <<kind, ctx, lastKey, queue, comp, out, lost, eaten, raw>>

Set(s)       == {s[i] : i \in 1..Len(s)}
IsText(k)    == kind[k] \in {"P", "R", "S", "A"}
Texts(s)     == SelectSeq(s, IsText)
Quiet        == {"E", "D", "U", "M"}    \* 本身不构成文本或普通按键的事件
Control(k)   == kind[k] \in {"C", "X"}
Without(s, D) == SelectSeq(s, LAMBDA k : k \notin D)
Write(ks)    == out' = [out EXCEPT ![ctx] = @ \o ks]

\* 在 composition 期间按选字键，语义上等价于直接输入目标汉字（例如“啊”）：
\* 如果引擎未能返回结果，整段输入都不会上屏，不能退回成原始输入（如“a”）。
\* 最后一次选字之后输入的字母尚未选字，可以以原始输入形式保留。
Picks(q) == {j \in 1..Len(q) : /\ kind[q[j]] \in {"S", "M"}
                               /\ comp # <<>> \/ \E i \in 1..(j - 1) : kind[q[i]] \in {"P", "R"}}
Kept(q) ==
  IF Picks(q) = {} THEN comp \o Texts(q)
  ELSE LET last == CHOOSE j \in Picks(q) : \A i \in Picks(q) : i <= j
       IN Texts(SubSeq(q, last + 1, Len(q)))

IInit ==
  /\ ctx = 1 /\ lastKey = 0 /\ queue = <<>> /\ comp = <<>>
  /\ out = [c \in 1..MaxCtx |-> <<>>] /\ lost = {} /\ eaten = {} /\ raw = {}

\* 接收新按键并加入队列等待引擎处理。只有在画面与引擎最新状态一致时，鼠标选词才有效。
Accept ==
  /\ lastKey < N /\ lastKey' = lastKey + 1
  /\ kind[lastKey + 1] = "M" => queue = <<>> /\ comp # <<>>
  /\ queue' = Append(queue, lastKey + 1)
  /\ UNCHANGED <<kind, ctx, comp, out, lost, eaten, raw>>

\* 不经过引擎，直接透传给宿主；仅在当前没有 composition 且队列中没有普通按键时允许。
\* 队列中排在前面的 Quiet 事件不产生输出，不会阻碍透传，直接视为已消费。
Idle == comp = <<>> /\ \A i \in 1..Len(queue) : kind[queue[i]] \in Quiet
Pass ==
  /\ lastKey < N /\ Idle /\ kind[lastKey + 1] \notin Quiet
  /\ lastKey' = lastKey + 1 /\ Write(<<lastKey + 1>>)
  /\ queue' = <<>> /\ eaten' = eaten \cup Set(queue)
  /\ UNCHANGED <<kind, ctx, comp, lost, raw>>

\* 丢弃无效事件（如放弃等待期间的事件，或过期候选列表的鼠标选词）。
\* 仅剩预留槽位时可丢弃 composition 中的字母 auto-repeat；输出队列已满时可丢弃其他按键，
\* 但 composition 期间的选字键不能静默丢弃，必须走 Abandon 处理整段输入。
HasLetters == comp # <<>> \/ \E j \in Set(queue) : kind[j] \in {"P", "R"}
Ignore ==
  /\ lastKey < N
  /\ LET k == lastKey + 1 IN
     \/ kind[k] \in Quiet
     \/ capacity = "full" /\ ~(kind[k] = "S" /\ HasLetters)
     \/ capacity = "reserved" /\ kind[k] = "R" /\ HasLetters
     \/ HostFaults /\ Control(k) /\ \E t \in lost : IsText(t)
  /\ lastKey' = lastKey + 1 /\ lost' = lost \cup {lastKey + 1}
  /\ UNCHANGED <<kind, ctx, queue, comp, out, eaten, raw>>

\* 引擎处理队列中最旧的按键。处理结果完全取决于用户当前看到的 composition 状态，
\* 因此无论处理延迟多大，结果都与无延迟时一致。
Resolve ==
  /\ queue # <<>> /\ queue' = Tail(queue)
  /\ LET k == Head(queue) IN
     \/ /\ kind[k] \in {"P", "R", "S"} /\ comp' = Append(comp, k)   \* 继续 composition
        /\ UNCHANGED <<out, eaten>>
     \/ /\ kind[k] \in {"P", "R", "S"} /\ comp' = <<>>           \* 连同当前按键一起提交上屏
        /\ Write(Append(comp, k)) /\ UNCHANGED eaten
     \/ /\ kind[k] \in {"P", "R", "S"} /\ comp # <<>> /\ comp' = <<k>>   \* 顶字上屏，当前按键开启新的 composition
        /\ Write(comp) /\ UNCHANGED eaten
     \/ /\ kind[k] \notin Quiet /\ comp' = <<>>             \* 引擎未消费当前按键，原样上屏
        /\ Write(Append(comp, k)) /\ UNCHANGED eaten
     \/ /\ kind[k] \notin {"P", "R", "A"} /\ eaten' = eaten \cup {k}   \* 选字键、控制键或事件被引擎消费
        /\ \/ comp' = comp /\ UNCHANGED out
           \/ comp' = <<>> /\ Write(comp)
  /\ UNCHANGED <<kind, ctx, lastKey, lost, raw>>

\* 放弃等待引擎结果，可以连同刚到达的新按键一起处理（刚到的鼠标选词针对的不是当前候选，不参与）。
Abandon == \E with \in BOOLEAN :
  /\ with => /\ lastKey < N /\ kind[lastKey + 1] # "M"
             /\ comp # <<>> \/ \E j \in Set(queue) : kind[j] \notin Quiet
  /\ LET last == IF with THEN lastKey + 1 ELSE lastKey
         q    == IF with THEN Append(queue, last) ELSE queue
     IN /\ Write(Kept(q)) /\ raw' = raw \cup Set(Kept(q))
        /\ lost' = lost \cup (Set(comp \o q) \ Set(Kept(q)))
        /\ lastKey' = last
  /\ comp' = <<>> /\ queue' = <<>>
  /\ UNCHANGED <<kind, ctx, eaten>>

\* 切换输入框：尚未选字的 preedit 以原始输入形式留在原输入框，排队中的按键和尚未送达宿主的内容直接丢弃。
\* 如果前面的内容还未送达宿主，preedit 此时也不会显示在输入框中，因此一并丢弃。
Switch ==
  /\ ctx < MaxCtx /\ ctx' = ctx + 1
  /\ LET D    == unsent \cap Set(out[ctx])
         stay == IF Picks(queue) = {} /\ D = {} THEN comp ELSE <<>> IN
       /\ out' = [out EXCEPT ![ctx] = Without(@, D) \o stay]
       /\ raw' = raw \cup Set(stay)
       /\ lost' = lost \cup (Set(comp \o queue) \ Set(stay)) \cup D
  /\ comp' = <<>> /\ queue' = <<>>
  /\ UNCHANGED <<kind, lastKey, eaten>>

\* 宿主拒绝当前等待写入的内容，或重放的控制键未能送达。这些内容直接丢弃，不会改用
\* 原始输入等其他形式重新提交；关于 composition 残留文本的清理逻辑见 HostText。
Refuse ==
  /\ HostFaults
  /\ \E c \in 1..MaxCtx :
       /\ offer[c] # {} /\ offer[c] \subseteq Set(out[c])
       /\ out' = [out EXCEPT ![c] = Without(@, offer[c])]
       /\ lost' = lost \cup offer[c]
  /\ UNCHANGED <<kind, ctx, lastKey, queue, comp, eaten, raw>>

\* 组合键无法原生透传给宿主时直接丢弃：若延后重放，修饰键可能已经释放，按键含义会改变。
DropCombo ==
  /\ \E k \in unsent \cap Set(out[ctx]) :
       /\ kind[k] = "X" /\ out' = [out EXCEPT ![ctx] = Without(@, {k})]
       /\ lost' = lost \cup {k}
  /\ UNCHANGED <<kind, ctx, lastKey, queue, comp, eaten, raw>>

INext == Accept \/ Pass \/ Ignore \/ Resolve \/ Abandon \/ Switch \/ Refuse \/ DropCombo
ISpec == IInit /\ [][INext]_ivars

----------------------------------------------------------------------------
\* 本层直接保证的核心性质；协议层通过精化关系继承这些性质。
Rising(s) == \A i \in 1..(Len(s) - 1) : s[i] < s[i + 1]
Shown(c)  == out[c] \o (IF c = ctx THEN comp \o queue ELSE <<>>)
IInOrder  == \A c \in 1..MaxCtx : Rising(Shown(c))
IOnce     == \A k \in 1..lastKey :
  Cardinality({c \in 1..MaxCtx : k \in Set(Shown(c))})
    + (IF k \in lost THEN 1 ELSE 0) + (IF k \in eaten THEN 1 ELSE 0) = 1
\* 无宿主故障、容量充足且不切换输入框时，输入字母只可能因为后面按过选字键而被丢弃。
ILettersKept == ~HostFaults /\ ~CanFill /\ MaxCtx = 1 =>
  \A k \in lost : kind[k] \in {"P", "R"} => \E s \in lost : s > k /\ kind[s] \in {"S", "M"}
Capacities == IF CanFill THEN {"open", "reserved", "full"} ELSE {"open"}
Offers   == IF HostFaults THEN [1..MaxCtx -> SUBSET (1..N)] ELSE {[c \in 1..MaxCtx |-> {}]}
\* 尚未送达宿主的内容，只在切换输入框（MaxCtx > 1）或包含组合键（"X"）时产生影响
Unsents  == IF MaxCtx > 1 \/ "X" \in Kinds THEN SUBSET (1..N) ELSE {{}}
ISpecAll == /\ kind \in [1..N -> Kinds] /\ IInit /\ capacity \in Capacities /\ offer \in Offers
            /\ unsent \in Unsents
            /\ [][INext /\ capacity' \in Capacities /\ offer' \in Offers /\ unsent' \in Unsents
                 ]_<<ivars, capacity, offer, unsent>>
=============================================================================
