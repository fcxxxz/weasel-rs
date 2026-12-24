---------------------------- MODULE RustTrace ----------------------------
EXTENDS FixedInputs, TLC

\* 仅引入轨迹编号与观测游标；每条轨迹从 HostInit 出发，观测只用于筛选合法路径，不直接修改协议变量。
VARIABLES trial, pos
marks == Runs[trial]
StartTrace == trial \in DOMAIN Runs /\ pos = 0 /\ InputInit

\* 测试全程停留在同一个 visit（ctx = 1），且每个观测点时已发送按键均已收到回复。
Snapshot == [upto |-> lastKey, body |-> doc[ctx], visible |-> shown,
             target |-> preedit, queued |-> Len(outq[ctx]), scheduled |-> edits]
Quiet == Up /\ ctx = 1 /\ Idle /\ pending = <<>>

Accept ==
  /\ pos' = pos + 1
  /\ PrintT(<<"matched", trial, pos'>>)

\* 匹配 ready 前允许协议推进和异步排队；命中观测时推进游标，底层协议状态保持不变（stuttering）。
Ready(m) ==
  \/ /\ ProtocolStep \/ Schedule
     /\ typed' <= m.upto /\ (typed' = 0 \/ Up)
     /\ UNCHANGED pos
  \/ /\ Quiet /\ edits = <<ctx>> /\ Snapshot = m /\ UNCHANGED all /\ Accept

\* 宿主批准已排队的请求进入编辑会话；持锁期间允许后台协议推进，结束时须匹配实际拒绝阶段与状态快照。
Callback(r) ==
  \/ /\ BeginEdit /\ edits' = <<>> /\ UNCHANGED pos
     /\ PrintT(<<"granted", trial, pos>>)
  \/ /\ cookie # 0 /\ ProtocolStep /\ typed' <= r.frame.upto /\ UNCHANGED pos
  \/ /\ EndEdit \/ DeclineComposition
     /\ refusal' = r.event /\ Quiet' /\ Snapshot' = r.frame /\ Accept

Advance ==
  /\ pos < Len(marks) /\ UNCHANGED trial
  /\ LET r == marks[pos + 1] IN
     CASE r.event = "ready" -> Ready(r.frame)
       [] r.event = "request" -> RefuseEdit /\ refusal' = r.event /\ Quiet' /\ Snapshot' = r.frame /\ Accept
       [] r.event \in {"none", "composition", "restart"} -> Callback(r)

ReplayTrace == StartTrace /\ [][Advance]_<<all, trial, pos>>
=============================================================================
