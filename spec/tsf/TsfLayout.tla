----------------------------- MODULE TsfLayout -----------------------------
EXTENDS TsfGeometry
CONSTANT Bugs
VARIABLES probe, cached
vars == <<probe, cached>>
Init == probe = <<>> /\ cached = FALSE

\* 环境提供版本快照和当前内容是否仍可发布，不读取 IPC 状态。
Current(old, now, eligible) ==
  \/ "StaleAnchor" \in Bugs
  \/ /\ old.visit = now.visit /\ old.seq = now.seq /\ old.keys = now.keys
     /\ (old.rev = now.rev \/ ("StaleView" \in Bugs /\ old.layout = now.layout))
     /\ (eligible \/ "AfterCancel" \in Bugs)

Locate(box, area, clipped) == Place(box, area, clipped, cached, Bugs)

\* 只有发布当前取样时才能更新缓存。
Read(item) == probe = <<>> /\ probe' = item /\ UNCHANGED cached
Resolve(result) == probe # <<>> /\ probe' = <<>> /\ cached' = result.cache
Discard == probe # <<>> /\ probe' = <<>> /\ UNCHANGED cached
EndComposition == probe' = <<>> /\ cached' = ("LeakAnchor" \in Bugs /\ cached)
=============================================================================
