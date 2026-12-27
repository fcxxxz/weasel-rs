------------------------------ MODULE MCLayout ------------------------------
EXTENDS MCGeometry
VARIABLES cached, source
L == INSTANCE TsfLayout WITH probe <- sample

\* 只记录最近一次定位来源，独立检查缓存。输入前态由上一步决定。
Start == L!Init /\ source = "hidden"
Read == /\ sample = <<>> /\ \E item \in Desktop : item[7] = cached /\ L!Read(item)
        /\ UNCHANGED source
Resolve ==
  /\ sample # <<>> /\ L!Resolve(L!Locate(Box, Area, sample[5]))
  /\ source' = CASE After = <<>> -> "hidden"
                 [] After = Retain -> "retained"
                 [] sample[4] > 0 -> "normal"
                 [] Inside -> "point"
                 [] OTHER -> "corner"
Next == Read \/ Resolve \/ (L!Discard /\ UNCHANGED source)
        \/ (L!EndComposition /\ source' = "hidden")
HistorySpec == Start /\ [][Next]_<<L!vars,source>>
VerifiedOnly == cached = (source \in {"point", "retained"})
CurrentDecision == sample # <<>> => Placement /\ RetainVerified
NeverRetainTwice == ~(source = "retained" /\ sample # <<>> /\ After = Retain)
=============================================================================
