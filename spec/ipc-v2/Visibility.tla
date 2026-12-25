---------------------------- MODULE Visibility ----------------------------
\* 每次重新显示、TIP 重连或撤回锚点后重新定位，TIP 分配新的显示编号。
\* Renderer 在呈现及续租时采样窗口显隐；回报可丢失，传输不得延长租约。
EXTENDS Naturals
CONSTANT Bugs
VARIABLES id, active, now, pending, confirmed, expires
vars == <<id, active, now, pending, confirmed, expires>>
Empty == [source |-> 0, until |-> 0]
Init == /\ id = 0 /\ active = FALSE /\ now = 0 /\ pending = Empty
        /\ confirmed = Empty /\ expires = 0
Toggle == /\ active \/ id < 2
          /\ active' = ~active /\ id' = IF active THEN id ELSE id + 1
          /\ confirmed' = Empty /\ expires' = 0 /\ UNCHANGED <<now, pending>>
Sample == /\ active /\ \E visible \in BOOLEAN :
             pending' = [source |-> id, until |-> IF visible THEN now + 2 ELSE 0]
          /\ UNCHANGED <<id, active, now, confirmed, expires>>
Receive == /\ pending # Empty /\ pending' = Empty
           /\ IF active /\ (pending.source = id \/ "Old" \in Bugs)
              THEN /\ confirmed' = pending
                   /\ expires' = IF "Extend" \in Bugs /\ pending.until > 0 THEN now + 2 ELSE pending.until
              ELSE UNCHANGED <<confirmed, expires>>
           /\ UNCHANGED <<id, active, now>>
\* Renderer 断线清除确认，重连后仍可为原显示编号重新采样。
Disconnect == /\ confirmed' = Empty /\ pending' = Empty
              /\ expires' = IF "Keep" \in Bugs THEN expires ELSE 0
              /\ UNCHANGED <<id, active, now>>
Tick == /\ now < 4 /\ now' = now + 1
        /\ UNCHANGED <<id, active, pending, confirmed, expires>>
Spec == Init /\ [][Toggle \/ Sample \/ Receive \/ Disconnect \/ Tick]_vars
Shown == expires > 0 /\ (now < expires \/ "Forever" \in Bugs)
CurrentReport == Shown => active /\ confirmed.source = id
FreshReport == Shown => now < confirmed.until
NeverShown == ~Shown
=============================================================================
