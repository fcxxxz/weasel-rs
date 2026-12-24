----------------------------- MODULE RustEdits -----------------------------
EXTENDS TsfIpc, RustRows

\* 每条样本只记录一次回调前后的观测，非完整协议轨迹；未观测字段以 HostInit 初始化。
VARIABLE sample
r == Rows[sample]
Start == HostInit /\ sample = 0

\* 按样本构造编辑前状态：过期请求将当前 context 切到 2，但编辑会话仍持有旧的 cookie 1。
LoadSample ==
  /\ sample = 0 /\ sample' \in DOMAIN Rows
  /\ LET src == Rows[sample']
     IN /\ ctx' = IF src.stale THEN 2 ELSE 1
        /\ grant' = IF src.action = "refused" THEN NoLock ELSE Session(1, "write")
        /\ edits' = IF src.action = "refused" THEN <<1>> ELSE <<>>
        /\ outq' = [outq EXCEPT ![ctx'] = src.queue]
        /\ shown' = src.before /\ preedit' = src.target
  /\ UNCHANGED <<env, keyCtx, lastKey, pending, waiting, muted, dropped, swallowed,
                 raw, refusals, ctl, link, srv, chan, extra, count, hist,
                 destroyed, refusal, delivered, leftovers, finishing>>

\* 直接投影 Rust 观测到的结果，不调用规约算子计算预期输出，交由 MatchesEdit 检验是否合法。
Return ==
  /\ sample # 0 /\ refusal = "none" /\ (cookie # 0 \/ r.action = "refused")
  /\ doc' = [doc EXCEPT ![ctx] = r.written]
  /\ delivered' = Range(r.written)
  /\ outq' = [outq EXCEPT ![ctx] = r.rest]
  /\ shown' = r.after /\ preedit' = r.nextTarget
  /\ edits' = IF r.pending THEN <<1>> ELSE <<>>
  /\ grant' = NoLock
  /\ refusal' = CASE r.action = "declined" -> "composition"
                 [] r.action = "refused" -> "request"
                 [] OTHER -> "none"
  /\ UNCHANGED <<kind, aim, typed, osq, ctx, keyCtx, lastKey, pending, waiting,
                 muted, dropped, swallowed, raw, refusals, ctl, link, srv, chan,
                 extra, count, hist, sample, destroyed, leftovers, finishing>>

Replay == Start /\ [][LoadSample \/ Return]_<<all, sample>>
MatchesEdit == [][sample # 0 =>
                    CASE r.action = "refused" -> RefuseEdit
                      [] r.action = "declined" -> DeclineComposition
                      [] OTHER -> EndEdit]_<<all, sample>>
=============================================================================
