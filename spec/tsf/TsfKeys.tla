----------------------------- MODULE TsfKeys -----------------------------
(***************************************************************************)
(* TSF 两阶段按键事件路由模型（TestKeyDown/KeyDown、TestKeyUp/KeyUp），    *)
(* 验证成功送达的单键消息在 KeyPair 上的投影。                             *)
(*                                                                         *)
(* 重点检查：预检返回 pfEaten = TRUE 后，正式回调仍可改为放行给宿主；每条  *)
(* 按下消息恰好派发一次；同一次按住期间（含 auto-repeat）只要向宿主透传过  *)
(* 任意一次按下，释放时就必须放行，防止宿主卡键或收到孤立释放。引擎侧的    *)
(* modifier 配对由 WeaselIpc 负责验证。                                    *)
(***************************************************************************)
EXTENDS KeyPair
VARIABLES
  messages,   \* 累计送达的按下消息总数（KeyPair 的 downs 记录实际处理次数）
  follow,     \* 预检后等待正式回调的状态："none"、"down" 或 "up"
  result      \* 最近一次正式回调的 pfEaten 语义结果："none"、"eaten" 或 "pass"
keyVars == <<vars, messages, follow, result>>
KeyInit == Init /\ messages = 0 /\ follow = "none" /\ result = "none"

----------------------------------------------------------------------------
\* 预检与正式回调

\* ITfKeystrokeMgr::TestKeyDown、TestKeyUp（Remarks）
\* 宿主仅在返回 S_OK 且 pfEaten 为 TRUE 时才继续调用对应的 KeyDown 或 KeyUp。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeystrokemgr-testkeydown#remarks
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeystrokemgr-testkeyup#remarks
\* WM_KEYDOWN（lParam 位 30、Remarks）：按住触发自动重复时，释放前可连续收到多次按下消息。
\* https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-keydown
TestDown ==
  /\ follow = "none" /\ messages < MaxDown /\ messages' = messages + 1
  /\ \/ follow' = "none" /\ Down /\ lastToHost'
     \/ /\ follow' = "down"
        /\ IF "DispatchTwice" \in Bugs THEN Down /\ ~lastToHost' ELSE UNCHANGED vars
  /\ UNCHANGED result
TestUp ==
  /\ follow = "none" /\ held
  /\ \/ toHost /\ follow' = "none" /\ Up
     \/ follow' = "up" /\ UNCHANGED vars
  /\ UNCHANGED <<messages, result>>

\* ITfKeyEventSink：pfEaten 在预检回调中表示预计处理，在正式回调中表示实际处理结果。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeyeventsink-ontestkeydown
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeyeventsink-onkeydown
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeyeventsink-ontestkeyup
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeyeventsink-onkeyup
\* ITfKeystrokeMgr::KeyDown、KeyUp（Remarks）：调用成功且按键已被消费时，宿主跳过该消息。
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeystrokemgr-keydown#remarks
\* https://learn.microsoft.com/en-us/windows/win32/api/msctf/nf-msctf-itfkeystrokemgr-keyup#remarks
Confirm ==
  /\ follow' = "none" /\ UNCHANGED messages
  /\ \/ /\ follow = "down" /\ result' \in {"eaten", "pass"}
        /\ Down /\ lastToHost' = (result' = "pass" \/ "ForwardEaten" \in Bugs)
     \/ /\ follow = "up" /\ Up
        /\ result' = IF toHost THEN "pass" ELSE "eaten"

KeyNext == TestDown \/ TestUp \/ Confirm
KeySpec == KeyInit /\ [][KeyNext]_keyVars

----------------------------------------------------------------------------
\* 安全性（Safety）

\* 预检为真仍可在正式处理时改为放行；验证实际透传与最终 pfEaten 结果严格一致。
Routing ==
  [][ /\ follow = "down" /\ follow' = "none" => lastToHost' = (result' = "pass")
      /\ follow = "up" /\ follow' = "none" =>
         host' = (host /\ result' = "eaten") /\ stray' = (stray \/ (~host /\ result' = "pass"))]_keyVars
\* 每条按下消息恰好派发一次，不得遗漏，也不得在预检和正式回调中重复处理。
OneDispatch == messages = downs + (IF follow = "down" THEN 1 ELSE 0)

----------------------------------------------------------------------------
\* 可达性探针：验证时预期被违反，用于确认自动重复及两类回调结果均可到达。
NeverRepeat == ~(held /\ toHost /\ ~lastToHost)
NeverConfirmed == result # "eaten"
NeverPassed == result # "pass"
===========================================================================
