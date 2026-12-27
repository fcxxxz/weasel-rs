"""v2 输入协议模型检查套件定义，运行方式见 check.py。

每个模型包含三类检查：

  holds    正向验证：指定性质在模型下必须成立。
  breaks   反向验证：故意注入规则缺陷或收紧参数阈值，指定性质必须被违反，
           用于证明模型确实能够捕获这类错误。
  reaches  可达性探针：验证目标场景确实可达。模型中的 NeverXxx 断言该场景
           永不发生，因此 NeverXxx 必须被违反，否则说明测试未能覆盖该路径。
"""

from dataclasses import dataclass, replace

# 需要跨多个状态判断的时序性质（PROPERTY）；其余均为单状态不变式（INVARIANT）。
TEMPORAL = {
    "Refines", "EngineOnce", "CancelledKept", "NoSkip", "ModeSurvives",
    "KeysResolve", "OutputDrains", "HostReleased", "Recovers", "TimeAdvances",
    "AbandonedSettles", "TipForward", "AlwaysServes",
    "PickInHand", "DropsJustified", "UsableTakesLetter", "RepeatPreservesComposition", "HostGivenTime",
    "ComboInHand", "InPlace", "NoFlicker", "DeployEnds", "WorkEnds", "NeverPickOverflow", "NeverWrittenInHand",
    "ReclaimOnlyIdle", "EventuallyAdmitted", "NeverReclaimed", "NeverEvicts",
    "AttemptEventuallyEnds", "WordEndResumes",
    "Stabilizes", "NoFalseReset", "ReturnsToInput", "ProbeCompletes", "ModeConverges", "ProbeMode",
}


@dataclass(frozen=True)
class Check:
    name: str
    about: str
    module: str
    spec: str
    properties: tuple[str, ...]
    constants: dict
    must_hold: bool


ALL: list[Check] = []


@dataclass(frozen=True)
class Model:
    """封装一个 TLA+ 模块及其默认常量配置。"""

    group: str
    module: str
    constants: dict
    spec: str = "Spec"

    def holds(self, name, about, properties, **constants):
        self._add(name, about, properties, constants, must_hold=True)

    def breaks(self, name, about, prop, bug=None, **constants):
        if bug:
            constants["Bugs"] = {bug}
        self._add(name, about, [prop], constants, must_hold=False)

    def reaches(self, name, about, probe, **constants):
        self._add(name, about, [probe], constants, must_hold=False)

    def _add(self, name, about, properties, constants, must_hold):
        ALL.append(Check(
            name=f"{self.group}/{name}",
            about=about,
            module=self.module,
            spec=self.spec,
            properties=tuple(properties),
            constants=self.constants | constants,
            must_hold=must_hold,
        ))


# ---------------------------------------------------------------- 理想输入法

# 输入类型说明：P 拼音/码表字母，R 字母 auto-repeat，S 选字键，A 英文字母，C 控制键，X 带 Ctrl/Alt/Win 的组合键，
# M 鼠标选词，E 模式切换等事件，D/U 某个特定物理键（如 Shift）的按下与释放
KEYS = {"P", "C"}
PICKS = {"P", "S", "C", "M"}
EVERY = {"P", "R", "S", "A", "C", "X", "M", "E", "D", "U"}

ideal = Model("ideal", "InputMethod", spec="ISpecAll", constants=dict(
    Kinds=EVERY - {"D", "U"},   # 在理想层，D/U 与 E 没有语义区别
    MaxCtx=1,
    HostFaults=False,           # 宿主是否可能拒绝编辑
    CanFill=False,              # 是否可能因容量不足而拒收输入
))
IDEAL = ["IInOrder", "IOnce", "ILettersKept"]

ideal.holds("two-boxes", "理想规约本身满足输入有序与恰好一次语义", IDEAL, N=3, MaxCtx=2)
ideal.holds("one-box", "不切换输入框且无故障时，输入字母不会丢失", IDEAL,
            N=4, Kinds={"P", "R", "S", "C", "M"})

# -------------------------------------------------------------------- 协议

protocol = Model("protocol", "WeaselIpc", dict(
    N=3,                # 输入总数
    Kinds=KEYS,
    Window=2,           # 未确认输入窗口上限
    OutCap=9,           # 单个输入框的输出队列容量上限（默认足够大，不触发溢出）
    MaxCtx=1,           # 输入框数量
    MaxConn=1, MaxCrash=0, MaxExpire=0,   # 最大连接数、崩溃数与租约过期数
    Modes=False,        # 是否启用中英文模式切换
    GlobalAscii=False,  # 其他 TIP 是否可修改全局共享模式
    HostFaults=False,   # 宿主是否可能拒绝编辑请求
    Probes=False, Damage="none",  # 默认验证兼容未启用 Probe 的路径
    Bugs=set(),
))
SAFETY = ["InOrder", "ExactlyOnce", "RightWindow", "LettersNotSwallowed", "DropsJustified",
          "Agreement", "OneWait", "Bounded", "NoSendAfterRefusal", "PickedNeverRaw",
          "PickInHand", "ClickOnShown", "CandidatesCurrent", "KeysFresh", "WholePress",
          "NoLateWrite", "ComboNotReplayed", "ComboInHand", "AcksInOrder"]
PROTOCOL = SAFETY + ["Refines", "EngineOnce", "CancelledKept", "NoSkip", "ModeSurvives"]

protocol.holds("link", "断线重连后保持协议安全与状态一致", PROTOCOL, MaxConn=2)
protocol.holds("crash", "Server 崩溃重启并切换新实例", PROTOCOL, MaxConn=2, MaxCrash=1)
protocol.holds("expire", "断线期间 Server 侧 session 租约过期", PROTOCOL, MaxConn=2, MaxExpire=1)
protocol.holds("focus", "输入途中切换焦点输入框", PROTOCOL, MaxCtx=2)
protocol.holds("host", "宿主拒绝编辑请求或拦截重放按键", PROTOCOL, HostFaults=True)
protocol.holds("auto-repeat", "字母 auto-repeat 与选字交错，限流不影响已接收内容", PROTOCOL,
               Kinds={"P", "R", "S"}, Window=5)
protocol.holds("overflow", "输出队列达到容量上限", PROTOCOL,
               N=4, Kinds={"P", "C", "E"}, Window=1, OutCap=2, HostFaults=True)
protocol.holds("overflow-select", "输出队列已满时按选字键并切换输入框，也不会残留原始输入", PROTOCOL,
               Kinds={"P", "S"}, Window=1, OutCap=2, MaxCtx=2)
protocol.holds("mode", "多次断线重连后中英文模式依然保持一致", PROTOCOL,
               N=2, MaxConn=3, MaxCrash=1, Modes=True)
protocol.holds("select", "已经选字的输入不会退回成原始输入", PROTOCOL, Kinds=PICKS)
protocol.holds("select-faults", "已选字不退回原始输入（叠加崩溃、切框与宿主拒绝）", PROTOCOL,
               N=2, Kinds=PICKS, MaxConn=2, MaxCrash=1, MaxCtx=2, HostFaults=True)
protocol.holds("events", "模式切换等事件与普通按键交错", PROTOCOL, Kinds=KEYS | {"E"})
protocol.holds("english", "英文字母不会被引擎吞掉，组合键不会因重放改变含义", PROTOCOL,
               Kinds={"P", "A", "X"}, HostFaults=True)
protocol.holds("combo-events", "事件与组合键交错输入", PROTOCOL,
               Kinds={"P", "E", "X"}, HostFaults=True)
protocol.holds("english-faults", "英文与组合键处理（叠加崩溃与切框）", PROTOCOL,
               N=2, Kinds={"P", "A", "X"}, MaxConn=2, MaxCrash=1, MaxCtx=2)
protocol.holds("held-key", "漏掉按键释放后，引擎处理后续输入时不会误判该键仍处于按下状态", PROTOCOL,
               Kinds={"P", "D", "U"}, MaxConn=2, Modes=True)
protocol.holds("held-key-restart", "物理键按下期间重建 session 并切换输入框", PROTOCOL,
               Kinds={"D", "U"}, MaxConn=2, MaxCrash=1, MaxCtx=2)
protocol.holds("events-faults", "事件与按键交错（叠加崩溃、切框与模式切换）", PROTOCOL,
               N=2, Kinds=KEYS | {"E"}, MaxConn=2, MaxCrash=1, MaxCtx=2, Modes=True)
protocol.holds("mixed", "全类型输入与全类型故障同时出现（耗时较长）", PROTOCOL,
               N=2, Kinds=EVERY, Modes=True, HostFaults=True,
               MaxConn=3, MaxCrash=1, MaxExpire=1, MaxCtx=2)

replace(protocol, spec="DeadSrvSpec").holds(
    "dead-server", "Server 永不响应时，排队按键与输出队列仍能最终结束",
    ["KeysResolve", "OutputDrains", "HostReleased"],
    N=2, MaxConn=2, MaxCrash=1, MaxCtx=2, HostFaults=True)
replace(protocol, spec="DeadSrvSpec").holds(
    "overflow-drains", "宿主正常但输出队列已满时，不会发生互相阻塞", ["KeysResolve", "OutputDrains"],
    N=4, Window=1, OutCap=2)
replace(protocol, spec="LiveSpec").holds(
    "recovers", "故障停止后协议自动恢复到正常输入状态", ["Recovers", "KeysResolve", "OutputDrains"],
    N=2, MaxConn=2, MaxCrash=1)

protocol.breaks("queue-jump", "透传按键越过尚未写入宿主的待输出文本", "InOrder", bug="NativeJumpsQueue")
protocol.breaks("no-barrier", "重放的控制键未充当屏障，导致后续输出插队", "InOrder", bug="NoBarrier")
protocol.breaks("pass-without-cancel", "超时透传按键后未发送取消，导致引擎将其用于开启 composition", "Agreement",
                bug="PassWithoutCancel", N=2, Kinds={"S"})
protocol.breaks("late-result", "错误采纳了已被取消按键的滞后结果", "InOrder", bug="ApplyCancelled")
protocol.breaks("late-result-refines", "错误采纳已取消按键的结果（精化验证也必须捕获）", "Refines", bug="ApplyCancelled")
protocol.breaks("no-resend", "断线重连后未补发未确认的 Update 结果", "Agreement", bug="NoResultResend", MaxConn=2)
protocol.breaks("trim-early", "TIP 尚未确认就提前清理 outbox 中的结果", "Agreement", bug="TrimEarly", MaxConn=2)
protocol.breaks("unbounded", "Server 卡住时仍无上限地继续发送透传记录", "Bounded", bug="UnboundedPass")
protocol.breaks("unbounded-output", "宿主无响应时输出队列无上限累积", "Bounded",
                bug="UnboundedOutput", N=4, Kinds={"P"}, Window=1, OutCap=2, HostFaults=True)
protocol.breaks("event-overflow", "放弃等待时多保留一个按键导致输出队列超限", "Bounded",
                bug="HandNotCounted", N=5, Kinds={"P", "E"}, Window=1, OutCap=2, HostFaults=True)
protocol.breaks("event-takes-key", "队列中仅有事件时，放弃等待却误吞当前控制键", "DropsJustified",
                bug="HandNotCounted", N=2, Kinds={"E", "X"})
protocol.breaks("drop-early", "输出队列未满时提前丢弃按键", "DropsJustified", bug="DropEarly")
protocol.breaks("drop-early-refines", "输出队列未满时提前丢弃按键（精化验证也必须捕获）", "Refines", bug="DropEarly")
protocol.breaks("lose-queued", "无故丢弃输出队列中仍在排队的尾部项", "DropsJustified",
                bug="DropQueuedTail", HostFaults=True)
protocol.breaks("lose-queued-refines", "无故丢弃排队尾部输出（精化验证也必须捕获）", "Refines",
                bug="DropQueuedTail", HostFaults=True)
protocol.breaks("cancel-by-queue", "等到引擎线程处理到取消消息才隐藏候选窗", "CandidatesCurrent",
                bug="CancelByQueue", MaxCtx=2)
protocol.breaks("pick-just-dropped", "输出队列已满时仅悄悄丢弃选字键，导致后续残留原始输入", "PickedNeverRaw",
                bug="PickJustDropped", Kinds={"P", "S"}, Window=1, OutCap=2, MaxCtx=2)
replace(protocol, spec="DeadSrvSpec").breaks(
    "full-blocks", "输出队列已满时既不接收也不丢弃新键，卡住后面的重放控制键", "OutputDrains",
    bug="FullBlocks", N=4, Window=1, OutCap=2)
protocol.breaks("event-stuck", "透传按键时未将排在前面的事件标记为已消费", "InOrder",
                bug="EventsStuck", Kinds=KEYS | {"E"})
protocol.breaks("mode-lost", "新建 session 时未沿用本地已知的中英文模式", "ModeSurvives",
                bug="ModeLost", N=1, MaxConn=2, MaxCrash=1, Modes=True)
protocol.breaks("cancelled-lost", "断线时丢弃已取消但尚未处理的输入，模式切换随之丢失", "CancelledKept",
                bug="CancelledLost", N=2, Kinds=KEYS | {"E"}, MaxConn=2, Modes=True)
protocol.breaks("resend-skips-cancelled", "重连后漏发较早的已取消输入，直接执行后面的输入", "NoSkip",
                bug="ResendSkipsCancelled", N=2, Kinds=KEYS | {"E"}, MaxConn=2, Modes=True)
protocol.breaks("sync-keeps-mode", "忽略清空 composition 后引擎返回的新模式", "Agreement",
                bug="SyncKeepsMode", N=2, MaxCtx=2, Modes=True)
protocol.breaks("engine-repeats", "重连补发的按键被引擎重复处理两次", "EngineOnce",
                bug="EngineRepeats", N=2, MaxConn=2)
protocol.breaks("send-after-refusal", "前文被宿主拒绝后，仍发送已排队的 Enter 控制键", "NoSendAfterRefusal",
                bug="SendAfterRefusal", HostFaults=True)
protocol.breaks("send-in-hand", "前文被宿主拒绝后，仍发送正在回调中的 Enter 控制键", "NoSendAfterRefusal",
                bug="HandNotMuted", HostFaults=True)
protocol.breaks("picked-keeps-raw", "选字后引擎未返回结果，却将原始输入留在了框中", "Refines",
                bug="PickedKeepsRaw", Kinds=PICKS)
protocol.breaks("hand-ignored", "放弃等待时忽略了正在回调中的选字键", "PickInHand",
                bug="HandIgnored", Kinds=PICKS)
protocol.breaks("attach-ignores-hand", "切换新 session 时忽略了正在回调中的选字键", "PickInHand",
                bug="AttachIgnoresHand", N=2, Kinds={"P", "S"}, MaxConn=2, MaxCrash=1)
protocol.breaks("stale-click", "允许针对旧候选列表的过期鼠标选词生效", "ClickOnShown",
                bug="StaleClick", Kinds={"P", "M"})
protocol.breaks("keep-keys", "取消操作未清空引擎侧的物理键按下状态", "KeysFresh",
                bug="KeepKeys", Kinds={"P", "D", "U"})
protocol.breaks("repeat-restarts", "取消后将物理键自动重复发给引擎，被误判为重新按下", "WholePress",
                bug="RepeatRestarts", Kinds={"P", "D", "U"})
protocol.breaks("late-write", "切换输入框后仍延迟写入原输入框的旧输出", "NoLateWrite",
                bug="WriteAfterBlur", MaxCtx=2)
protocol.breaks("late-write-refines", "切换输入框后延迟写入旧输出（精化验证也必须捕获）", "Refines",
                bug="WriteAfterBlur", MaxCtx=2)
protocol.breaks("replay-combo", "对 Ctrl+C 等组合键执行了重放", "ComboNotReplayed",
                bug="ReplayCombo", Kinds={"P", "X"})
protocol.breaks("combo-queued", "队列前仅有事件时将 Ctrl+C 入队，导致离开回调后无法透传", "ComboInHand",
                bug="ComboQueued", N=2, Kinds={"E", "X"})
protocol.breaks("enter-after-raw", "切换新 Server 实例留下原始输入后，又把 Enter 透传给了宿主", "Refines",
                bug="EnterAfterRaw", N=2, MaxConn=2, MaxCrash=1)

protocol.reaches("resume", "断线重连后成功续接原 session 的 composition", "NeverResume", MaxConn=2)
protocol.reaches("resent-key", "断线时在传输途中丢失的按键，在重连后被重新发送", "NeverResentKey",
                 N=2, MaxConn=2)
protocol.reaches("resent-result", "重连后补发 TIP 未收到的 Update 结果", "NeverResentResult", MaxConn=2)
protocol.reaches("barrier", "重放控制键返回 TIP 之前又有新按键到达", "NeverBarrier")
protocol.reaches("new-server", "切换新 Server 实例后继续正常输入", "NeverNewServer", MaxConn=2, MaxCrash=1)
protocol.reaches("click", "鼠标选词的结果成功提交上屏", "NeverClickApplied", N=2, Kinds=PICKS)
protocol.reaches("stale-click-seen", "出现点击过期候选列表的场景", "NeverStaleClick", Kinds={"P", "M"})
protocol.reaches("keys-reset", "漏掉按键释放后，由下一个有效输入携带的取消水位重置按键状态", "NeverKeysReset",
                 Kinds={"P", "D", "U"}, MaxConn=2, MaxCtx=2)
protocol.reaches("written-in-hand", "在按键回调中同步写入前文，随后直接原生透传当前按键", "NeverWrittenInHand")
protocol.reaches("mode-learned", "首次连接时由 Server 决定初始中英文模式", "NeverModeLearned",
                 N=1, Modes=True)
protocol.reaches("mode-cleared", "清空 composition 时引擎自行切换了中英文模式", "NeverModeCleared",
                 N=2, MaxCtx=2, Modes=True)
protocol.reaches("cancel-ahead", "取消水位已在 I/O 层登记，而引擎仍在处理先前输入", "NeverCancelAhead", MaxCtx=2)
protocol.reaches("event-ahead", "透传按键时队列前面仍有未消费事件", "NeverEventAhead", Kinds=KEYS | {"E"})
protocol.reaches("window-full", "未确认输入数量达到协议窗口上限", "NeverWindowFull")
protocol.reaches("pick-overflow", "协议窗口已满时按下选字键", "NeverPickOverflow", Kinds=PICKS)
protocol.reaches("pick-blocked", "输出队列已满时按下选字键", "NeverPickBlocked",
                 Kinds={"P", "S"}, Window=1, OutCap=2)
protocol.reaches("pick-dropped", "选字后引擎未返回结果，整段输入被放弃丢弃", "NeverPickDropped", Kinds=PICKS)
protocol.reaches("muted", "控制键因前文被宿主拒绝而被禁发丢弃", "NeverMuted", HostFaults=True)
protocol.reaches("output-full", "输出队列已满时到达新按键", "NeverOutputFull",
                 Window=1, OutCap=2, HostFaults=True)
protocol.reaches("done", "所有输入全部处理完毕且通道排空", "NeverFullyDone")

# -------------------------------------------------------------------- 期限

NEVER = 99   # 与 WeaselIpcTimed 中的 Never 一致


def recovery_bound(c):
    """计算故障后的最长不可用时间上界（与用户期间按多少键无关）。

    该上界从 Server 准备好接受 Attach 时起算，其中 StartT 涵盖启动及被拒重试阶段。
    """
    # 追赶阶段包含：1 次 Attach、最多 Window 条补发输入，以及 2 条 Sync（重连时补发
    # 的旧 Sync 可能已在引擎执行无法撤回，期间若触发 GiveUp 还会再发一条最新 Sync）。
    # 之后不再发送新输入，因此不会产生额外工作。
    catch_up = (1 + c["Window"] + 2) * c["SrvLat"]
    # 崩溃/卡死路径：看门狗检测 + 新进程启动 + 若恰在就绪前重试则多等 1 个退避周期 + 追赶。
    # 若首次连接尚未完成即发生崩溃，因尚无旧 session 可作废，已接收的输入仍会在新实例补发。
    crash = c["WatchT"] + c["StartT"] + c["BackoffT"] + catch_up
    # 普通断线路径：退避重连 + 引擎处理完旧连接残留的 1 条消息 + 追赶。
    link = c["BackoffT"] + c["SrvLat"] + catch_up
    # 连接停滞路径：先经过 ProgressT 检测出停滞，再走断线重连路径。
    stalled = c["ProgressT"] + link if c["MaxStall"] else 0
    return max(crash, link, stalled)


def progress_bound(c):
    """健康连接在期望对端回复时，相邻两次有效进展之间的最长时间间隔。

    停滞检测超时 ProgressT 必须严格大于该值。由于任务未完成时 Server 会定期
    发送 Busy 通知，该间隔与引擎单次处理耗时及 TIP 总数无关。
    """
    return c["BusyT"]


timed = Model("timed", "WeaselIpcTimed", spec="TSpec", constants=protocol.constants | dict(
    FastWait=1,         # 字母、选字键 30 ms
    SlowWait=2,         # 控制键、组合键 100 ms
    GiveUpT=2,          # 队首按键等待引擎结果的超时上限
    OutT=2,             # 输出项等待宿主写入或重放完成的总上限
    BackoffT=1, WatchT=2, StartT=1,
    RecoverT=0,         # 故障恢复时间上限（在对应检查中单独覆盖）
    SrvLat=0,           # Server 处理单条消息的时间上限
    Watchdog=True,
    LinkFaults=True,
    ProgressT=NEVER, MaxStall=0,   # 连接停滞检测阈值与次数（在对应检查中单独覆盖）
    BusyT=NEVER, PauseT=0,
    InspectT=2, ProbeT=4,
    Beats=False,        # 仅在验证时钟推进活性时开启
))
BOUNDS = ["HostStallBounded", "KeyBounded", "NoTimeLock", "UsableTakesLetter", "HostGivenTime"]

waits = replace(timed, constants=timed.constants | dict(N=1, SrvLat=NEVER, LinkFaults=False))
waits.holds("wait-text", "字母与选字键只使用短等待", ["NeverPastFastWait", "HostStallBounded"],
            Kinds={"P", "S", "A"})
for key in ("C", "X"):
    waits.reaches(f"wait-{key}", "控制键或组合键能够等到短等待上限之后", "NeverPastFastWait", Kinds={key})
waits.holds("wait-mixed", "两档等待不累加", BOUNDS, N=2, Kinds={"P", "C", "X"})

repeat = replace(timed, constants=timed.constants | dict(
    N=2, Kinds={"P", "R"}, SrvLat=NEVER, LinkFaults=False))
repeat.holds("auto-repeat", "窗口仅剩预留槽位时限流字母 auto-repeat，普通按下与原有时限不受影响",
             SAFETY + BOUNDS + ["RepeatPreservesComposition", "Refines"], Window=4)
repeat.holds("auto-repeat-full", "窗口已满时，字母 auto-repeat 不得提前放弃未超时的 composition",
             BOUNDS + ["RepeatPreservesComposition"], Window=1)
repeat.breaks("auto-repeat-give-up", "窗口已满时收到字母 auto-repeat 就提前放弃未超时的 composition",
              "RepeatPreservesComposition", Window=1, bug="RepeatForcesGiveUp")

timed.holds("dead-server", "Server 永不响应且无看门狗时，按键处理与宿主等待仍有时间上界", SAFETY + BOUNDS,
            N=2, SrvLat=NEVER, Watchdog=False, MaxConn=2, MaxCrash=1, HostFaults=True)
timed.holds("queue", "按键处理期限不随排队长度增加", BOUNDS + ["Bounded"],
            SrvLat=NEVER, HostFaults=True)
timed.holds("overflow", "宿主正常但输出队列已满时，时钟推进与各项期限不受影响", SAFETY + BOUNDS,
            N=4, Window=1, OutCap=2, SrvLat=NEVER, LinkFaults=False)
timed.holds("select", "协议窗口溢出或等待超时时，选字键不会导致原始输入留框", SAFETY + BOUNDS + ["Refines"],
            Kinds={"P", "S"}, SrvLat=NEVER)
timed.holds("focus", "切换输入框后，原输入框的待输出项仍有明确期限", SAFETY + BOUNDS,
            N=2, SrvLat=NEVER, MaxCtx=2, HostFaults=True)
timed.holds("events", "物理键释放与模式切换事件不影响按键期限", SAFETY + BOUNDS,
            N=2, SrvLat=NEVER, MaxConn=2, HostFaults=True, Kinds=KEYS | {"E"})
timed.holds("combo", "重放控制键与组合键交错时，时钟与期限不受影响", SAFETY + BOUNDS,
            Kinds={"C", "E", "X"}, SrvLat=NEVER, HostFaults=True)
# 输入数至少超过窗口大小，且至少允许断线两次，才能覆盖取消水位与旧连接残留消息叠加的场景
recovery = replace(timed, constants=timed.constants | dict(N=3, MaxConn=3, MaxCrash=1, SrvLat=1))
RECOVER_T = recovery_bound(recovery.constants)
recovery.holds("recover", "发生故障后在 RecoverT 期限内恢复正常", SAFETY + BOUNDS + ["RecoveryBounded"],
               RecoverT=RECOVER_T)
recovery.holds("recover-held-key", "故障后在期限内恢复（期间漏掉物理键释放）",
               ["RecoveryBounded", "Agreement", "KeysFresh"],
               RecoverT=RECOVER_T, Kinds={"P", "D", "U"}, MaxConn=2)
recovery.holds("recover-mode", "故障后在期限内恢复（期间发生模式切换）",
               ["RecoveryBounded", "Agreement"],
               RecoverT=RECOVER_T, Kinds={"P", "E"}, Modes=True, MaxConn=2)
# 为断线和崩溃两条恢复路径分别构造由该路径主导上界的参数，避免较短路径的计算错误被掩盖。
# 仅当 Window = 1 时两条 Sync 才会叠在一起，适合验证上界紧度；更大窗口下该上界可能略宽。
slow_link = replace(recovery, constants=recovery.constants | dict(
    Window=1, SrvLat=2, WatchT=1, MaxConn=2, MaxCrash=0))
slow_start = replace(recovery, constants=recovery.constants | dict(
    Window=1, WatchT=3, StartT=2, MaxConn=2))
for path, name, about in ((slow_link, "recover-slow-link", "单条消息处理耗时长于看门狗期限，断线后"),
                          (slow_start, "recover-slow-start", "卡死后重启耗时较长，切换新实例后")):
    bound = recovery_bound(path.constants)
    path.holds(name, about + "仍在期限内恢复", ["RecoveryBounded"], RecoverT=bound)
    path.breaks(name + "-too-tight", about + "，期限不能再缩短", "RecoveryBounded",
                RecoverT=bound - 1)
replace(timed, spec="TLive").holds("no-zeno", "离散时钟持续推进，不存在同一时刻内的 Zeno 死循环", ["TimeAdvances"],
                                   N=2, MaxConn=2, MaxCrash=1, HostFaults=True, Beats=True)

slow = replace(timed, constants=timed.constants | dict(
    SrvLat=2, MaxConn=2, LinkFaults=False))   # 每条消息处理时间均超过 FastWait，但不发生故障
slow.holds("slow", "Server 响应较慢但未故障时，TIP 不会自行断线重连",
           SAFETY + BOUNDS + ["NoSelfInflictedRestart"], GiveUpT=3)
slow.holds("slow-one-key", "往返时间在 GiveUpT 以内的单个按键不会被放弃",
           BOUNDS + ["NoSelfInflictedRestart", "NeverGivesUp"], N=1, GiveUpT=5)
slow.breaks("timeout-disconnects", "同步等待超时即断开重连（v1 的旧做法）", "NoSelfInflictedRestart",
            bug="TimeoutDisconnects", GiveUpT=3)
slow.breaks("give-up-too-early", "放弃等待的期限短于正常往返时间", "NeverGivesUp", N=1, GiveUpT=3)

timed.breaks("keys-starve-timers", "持续按键会饿死已到期的超时定时器", "KeyBounded",
             bug="KeysStarveTimers", SrvLat=NEVER)
recovery.breaks("no-watchdog", "缺少看门狗时无法从引擎卡死中恢复", "RecoveryBounded",
                Watchdog=False, RecoverT=RECOVER_T)

# 连接停滞（未断开但无响应）：由于引擎并未卡死，看门狗不会介入
stalling = replace(timed, constants=timed.constants | dict(
    N=2, MaxConn=3, MaxStall=2, LinkFaults=False, SrvLat=1, BusyT=1))
stalling = replace(stalling, constants=stalling.constants | dict(
    ProgressT=progress_bound(stalling.constants) + 1))
STALL = ["StallDetected", "OnlyStalledReplaced", "RecoveryBounded"]
STALL_T = recovery_bound(stalling.constants)

stalling.holds("stall", "连接停滞后，在期限内主动重建连接并恢复", SAFETY + BOUNDS + STALL + ["EngineOnce"],
               RecoverT=STALL_T)
stalling.holds("stall-focus", "连接停滞后在期限内恢复（期间切换输入框）", SAFETY + BOUNDS + STALL + ["EngineOnce"],
               RecoverT=STALL_T, MaxCtx=2, MaxStall=1, MaxConn=2)
stalling.holds("stall-faults", "连接停滞后在期限内恢复（叠加断线、崩溃与租约过期）", SAFETY + BOUNDS + STALL + ["EngineOnce"],
               RecoverT=STALL_T, LinkFaults=True, MaxCrash=1, MaxExpire=1, MaxStall=1)
stalling.holds("stall-dead-server", "重建连接后 Server 仍无响应，按键与宿主阻塞依然有期限",
               SAFETY + BOUNDS, SrvLat=NEVER, HostFaults=True, Watchdog=False)
stalling.holds("slow-watched", "健康但响应很慢的连接不会被误判停滞而重建",
               BOUNDS + ["NoSelfInflictedRestart", "OnlyStalledReplaced"],
               SrvLat=4, MaxStall=0, MaxConn=2)
stalling.holds("slow-watched-link", "健康但很慢的连接在断线重连后同样不会被误判重建", ["OnlyStalledReplaced"],
               SrvLat=4, LinkFaults=True, MaxStall=0)
stalling.holds("hung-watched", "引擎卡死时等待看门狗处理，不会因误判停滞而反复重建连接", ["OnlyStalledReplaced"],
               WatchT=4, MaxCrash=1, MaxStall=0)
replace(stalling, spec="TLive").holds("stall-no-zeno", "连接停滞期间时钟照常推进，无 Zeno 死循环", ["TimeAdvances"],
                                      MaxStall=1, MaxConn=2, Beats=True)
stalling.breaks("progress-too-tight", "停滞检测期限等于健康连接的最大间隔，导致误判重建", "OnlyStalledReplaced",
                SrvLat=4, MaxStall=0, ProgressT=progress_bound(stalling.constants))
stalling.breaks("silent-queue", "引擎排队很久但 Server 不发 Busy 通知，导致健康连接被误判重建", "OnlyStalledReplaced",
                SrvLat=4, MaxStall=0, BusyT=NEVER)
stalling.breaks("progress-is-wait", "错误地将同步等待期限当作停滞重建期限", "NoSelfInflictedRestart",
                N=1, MaxStall=0, SrvLat=2, BusyT=2, ProgressT=1)
timed.holds("mid-word", "恢复需等待词边界时，达到可恢复状态的时间仍有上界", ["RecoveryBounded", "KeyBounded"],
            MaxConn=2, SrvLat=1, PauseT=2, LinkFaults=True, Kinds={"P", "C"},
            RecoverT=recovery_bound(timed.constants | dict(SrvLat=1)))
replace(timed, spec="TLive").holds("word-end", "到达词边界后自动退出 bypass 恢复正常输入", ["WordEndResumes"],
                                   N=2, MaxConn=2, SrvLat=1, PauseT=2)
replace(timed, spec="TLive").breaks("stays-bypassed", "Server 追上后始终不退出 bypass 模式", "WordEndResumes",
                                    bug="StaysBypassed", N=2, MaxConn=2, SrvLat=1, PauseT=2)
timed.reaches("mid-word-typing", "协议已满足恢复条件，但用户仍在输入同一个词", "NeverMidWord",
              MaxConn=2, SrvLat=1, PauseT=2)
stalling.breaks("never-replaced", "仅给写入设超时而不检测连接停滞，停滞后永远卡死", "RecoveryBounded",
                ProgressT=NEVER, RecoverT=STALL_T)
stalling.breaks("attach-unwatched", "Attach 握手无回复时未启动停滞计时", "StallDetected",
                bug="AttachUnwatched", RecoverT=STALL_T)
stalling.breaks("pending-only", "仅在有 pending 输入时计时，导致取消水位永远得不到确认", "StallDetected",
                bug="PendingOnly", RecoverT=STALL_T)
stalling.breaks("noise-renews", "将无关消息当作有效进展，错误重置停滞计时", "StallDetected",
                bug="NoiseRenews", RecoverT=STALL_T)
stalling.breaks("give-up-renews", "触发放弃等待时错误重置停滞计时", "StallDetected",
                bug="GiveUpRenews", RecoverT=STALL_T)
stalling.breaks("stall-engine-repeats", "重建连接后引擎重复执行了已处理过的输入", "EngineOnce",
                bug="EngineRepeats")
stalling.reaches("stall-attach", "Attach 握手停滞，重建连接后输入正常返回结果", "NeverAttachReplaced")
stalling.reaches("stall-result", "引擎已执行但回复停滞丢失，重建连接后补发结果", "NeverResultRecovered")
stalling.reaches("stall-expired", "重建连接时原 session 租约已过期", "NeverStallExpired", MaxExpire=1)
stalling.reaches("stall-behind", "无排队输入，仅剩取消水位等待确认时触发停滞检测", "NeverOnlyBehind", MaxCtx=2)

# ------------------------------------------------------------ 暂态故障后自稳定

stable = replace(protocol, group="stabilize", spec="LiveSpec",
                 constants=protocol.constants | dict(N=1, MaxConn=2, Kinds={"P"}, Probes=True))
stable.holds("clean", "健康连接不触发误重建，按键与空闲状态核对（Probe）可正常交错", PROTOCOL + ["NoFalseReset", "Stabilizes"])
stable.reaches("cross", "Probe 尚未返回时 TIP 已接收新按键", "NeverCrossed")
# 反例一：握手后仅 Client 侧 phase 变为 down。按键经 DeliverKey → SyncTimeout → GiveUp 进入 bypass，取消发不出，旧 pipe 也不释放。
stable.reaches("stuck", "底层旧 pipe 仍未关闭，按键超时后进入 bypass 模式", "NeverStuckAfterKey", Damage="phase")
stable.breaks("trust-down", "仅凭逻辑 phase=down 就停止巡检，导致永久滞留在 bypass 模式", "ReturnsToInput",
              bug="TrustDown", Damage="phase")
stable.holds("phase", "即使未收到管道 EOF，也能关闭并替换孤立连接", ["ReturnsToInput", "Stabilizes", "KeysResolve"],
             Damage="phase", Probes=False)
# 反例二：applied = sLast = 1，但 TIP 丢失了本地 preedit 后停止输入。续接原 session 时没有可补发的 Update。
stable.reaches("disagrees", "续接原 session 后两端 composition 仍存在分歧", "NeverDisagrees", Damage="view", MaxConn=3)
stable.holds("weak-recovery", "仅存在 composition 损坏时，原有 Recovers 性质仍会误判已恢复", ["Recovers"],
             Damage="view", Probes=False)
stable.breaks("no-probe", "空闲时从不发起 Probe，两端状态分歧将永久残留", "Stabilizes", bug="NoProbe", Damage="view")
stable.breaks("ignore-view", "Probe 仅核对处理进度而不比对 composition，无法发现视图分歧", "Stabilizes", bug="IgnoreView", Damage="view")
stable.holds("view", "停止输入后通过 Probe 消除 composition 分歧（允许中途续接原 session）", ["Stabilizes", "Bounded"],
             Damage="view", MaxConn=3)
stable.reaches("rebuilt", "Probe 发现分歧后重建新 session，重新达成一致", "NeverRebuilt", Damage="view")
stable.holds("next-key", "发生状态分歧后再按新键，两端最终仍能收敛一致", ["Stabilizes", "KeysResolve"], N=2, Damage="view")
probing = replace(stable, spec="Spec")
probing.holds("overlap", "Probe 与新按键、取消及切换输入框交错发生", PROTOCOL + ["NoFalseReset"],
              N=2, MaxConn=1, MaxCtx=2, Window=1)
probing.holds("restart", "经历崩溃或租约过期后，Probe 不会误判新 session 状态不一致", PROTOCOL + ["NoFalseReset"],
              MaxCrash=1, MaxExpire=1)
probing.breaks("skip-sync", "切换新 session 后漏发 Sync 同步取消水位，导致首次 Probe 误判", "NoFalseReset",
               bug="SkipFreshSync", MaxCrash=1)
probing.breaks("stale", "拿旧位置（Cut）的 Probe 快照核对后续取消状态，导致误重建", "NoFalseReset", bug="StaleProbe")
shared_mode = replace(stable, constants=stable.constants | dict(Modes=True, GlobalAscii=True, MaxConn=1))
shared_mode.holds("shared-mode", "其他 TIP 修改全局共享模式后，无需重建连接或再按键即可通过 Probe 同步",
                  PROTOCOL + ["NoFalseReset", "Stabilizes", "ModeConverges", "ProbeMode"])
shared_mode.breaks("strict-mode", "将全局共享模式差异误判为状态分歧，导致无谓重建", "NoFalseReset", bug="StrictProbeMode")
shared_mode.breaks("ignore-mode", "忽略 Probe 回复中的模式字段，停打后本地模式可能一直过时", "ModeConverges",
                   bug="IgnoreProbeMode")

inspected = replace(timed, group="stabilize", constants=timed.constants | dict(
    N=1, Kinds={"P"}, Window=1, MaxConn=2, LinkFaults=False, Probes=True, SrvLat=1))
limit = inspected.constants["InspectT"] + inspected.constants["SrvLat"] + recovery_bound(inspected.constants)
for damage in ("phase", "view"):
    inspected.holds("timed-" + damage, "启用定期巡检与 Probe 后，暂态损坏在期限内完成自愈", BOUNDS + ["RecoveryBounded", "ProbeInTime"],
                    Damage=damage, RecoverT=limit)
inspected.holds("healthy", "Probe 不会导致健康连接误断或延长按键处理期限",
                SAFETY + BOUNDS + ["ProbeInTime", "NoSelfInflictedRestart", "NoFalseReset"], BusyT=1)
inspected.breaks("too-short", "Probe 硬超时（ProbeT）过短，会误断健康连接", "ProbeInTime", ProbeT=1)
inspected.breaks("busy-queue", "其他 TIP 排队耗时超过 Probe 硬超时时，即使持续收到 Busy 也会重建连接",
                 "NoSelfInflictedRestart", N=0, SrvLat=4, ProbeT=3, BusyT=1, ProgressT=2)
replace(inspected, spec="TLive").holds("timed-mode", "全局共享模式切换不阻塞时钟，停止切换后两端模式收敛一致",
                                      ["NoFalseReset", "ModeConverges", "TimeAdvances"],
                                      N=0, Modes=True, GlobalAscii=True, Beats=True)
inspected.holds("lost", "Probe 请求或回复在停滞连接上丢失，即使不再按键也能在期限内恢复", BOUNDS + ["StallDetected", "RecoveryBounded"],
                N=0, MaxStall=1, ProgressT=2, RecoverT=limit)
inspected.breaks("unwatched", "空闲状态下的视图分歧也必须计入不可用恢复时间", "RecoveryBounded",
                 bug="NoProbe", Damage="view", RecoverT=limit)
idle = replace(inspected, spec="TLive", constants=inspected.constants | dict(N=0, MaxStall=1))
idle.holds("expiry", "不依赖通用停滞检测（ProgressT），Probe 自身超时也能保证核对结束", ["ProbeCompletes"])
idle.breaks("no-expiry", "缺少 Probe 超时机制，在途 Probe 可能永远无法结束", "ProbeCompletes", bug="NoExpiry")
replace(inspected, spec="TLive").holds("clock", "空闲状态核对期间时钟持续推进，composition 最终恢复一致",
                                      ["Stabilizes", "TimeAdvances"], Damage="view", Beats=True)

# ---------------------------------------------------- 宿主中的 composition 文本

host_text = Model("host-text", "HostText", dict(
    N=2, MaxRefuse=1, DropsEdits=False, Bugs=set()))

host_text.holds("refusal", "宿主拒绝提交“啊”时，不会残留或退回改送原始输入“a”",
                ["NoRawFallback", "NoGuess", "InOrder", "NothingLost", "InPlace", "ShownInPlace",
                 "AbandonedSettles"],
                N=3, MaxRefuse=2)
host_text.holds("drops-edits", "宿主丢弃终止回调中的编辑时，其余内容仍保证不丢不重",
                ["NoRawFallback", "NoGuess", "InOrder", "NothingLost", "InPlace", "ShownInPlace",
                 "AbandonedSettles"],
                N=3, DropsEdits=True)
host_text.breaks("raw-fallback", "提交被宿主拒绝后退回改送原始输入", "NoRawFallback", bug="RawFallback")
host_text.breaks("lose-commit", "显示更新曾被宿主拒绝，导致后续获准的上屏内容未写入", "NothingLost",
                 bug="LoseCommit")
host_text.breaks("leave-composition", "提交被拒后仅结束 composition，未清除已显示的 preedit", "NoRawFallback",
                 bug="LeaveComposition")
host_text.breaks("forget-composition", "留框操作被拒后忘记继续处理残留的 composition", "AbandonedSettles",
                 bug="ForgetComposition")
host_text.breaks("discard-keeps-raw", "选字后未获引擎结果，却将原始输入留在了框中", "NoRawFallback",
                 bug="DiscardKeepsRaw", MaxRefuse=0)
host_text.breaks("terminate-restores-raw", "宿主终止 composition 时错误写回原始输入", "NoRawFallback",
                 bug="TerminateRestoresRaw", MaxRefuse=0)
host_text.breaks("write-elsewhere", "用户点击别处移动光标后，排队文本被写入新位置", "InPlace",
                 bug="WriteElsewhere")
host_text.reaches("leaks", "宿主丢弃终止回调编辑导致已选字的原始输入残留（已接受的例外）", "NeverLeaks",
                  DropsEdits=True)
host_text.reaches("loses-later", "宿主丢弃终止回调编辑并连带丢失排在后面的未写入内容（已接受的例外）", "NeverLosesLater",
                  DropsEdits=True)
host_text.reaches("residue", "出现残留 preedit 等待后续编辑会话清除的场景", "NeverResidue")

# ------------------------------------------------------ 共用引擎与看门狗

engine = Model("engine", "SharedEngine", dict(
    Tips={1, 2}, Cap=2, OpT=2, WatchT=3, MaxHang=0, Bugs=set()))

engine.holds("fair", "多 TIP 轮转调度互不拖累，看门狗只终止真正卡死的引擎",
             ["HeadLatencyBounded", "NoFalseKill", "HangDetected", "WorkEnds"], Tips={1, 2, 3}, Cap=3, MaxHang=1)
engine.breaks("global-queue", "不按 TIP 轮转调度，单个繁忙 TIP 会拖垮其他 TIP 延迟", "HeadLatencyBounded", bug="GlobalQueue")
engine.breaks("queued-heartbeat", "看门狗心跳随任务排队，导致引擎繁忙被误判为卡死", "NoFalseKill", bug="QueuedHeartbeat")
engine.breaks("no-kill", "看门狗发现引擎卡死却不执行终止", "WorkEnds", bug="NoKill", MaxHang=1)
engine.breaks("watchdog-too-tight", "看门狗超时阈值等于正常操作最长耗时，导致误杀健康引擎", "NoFalseKill", WatchT=2)

# ---------------------------------------------------------- 连接接入与槽位回收

admission = Model("admission", "Admission", dict(
    Tips={1, 2}, Cap=1, PendingCap=1, SessionCap=1,
    HandshakeT=1, AdmitT=2, KnockT=3, CloseT=1,
    Mute=set(), Hold=set(), MaxAbandon=0, Notices=True, LastStep=3, Bugs=set()))
ADMISSION = ["CapacityBounded", "ReclaimOnlyIdle", "OneSessionOwner", "AttemptEnds"]
admitted = replace(admission, spec="Fair", constants=admission.constants | dict(LastStep=1))

admission.holds("reclaim", "并发连接满载时回收闲置连接，不影响其他活跃连接", ADMISSION)
admission.holds("contended", "多个 TIP 并发竞争连接槽位时正常回收闲置连接", ADMISSION, Tips={1, 2, 3})
admission.holds("roomy", "连接槽位上限与 session 上限大于 1 且多 TIP 竞争", ADMISSION, Cap=2, SessionCap=2, Tips={1, 2, 3})
admission.holds("mute", "部分 TIP 连上管道后不发送 Attach，每次接入尝试仍会在期限内结束", ADMISSION, Mute={2})
admission.holds("busy", "没有可回收的闲置连接时，新的接入尝试仍会在期限内结束", ADMISSION, Hold={1})
admission.holds("abandoned", "TIP 主动放弃并重建连接但 Server 未立即感知", ADMISSION, MaxAbandon=1, Notices=False)
admitted.holds("admitted", "持续保持焦点的 TIP 最终一定能接入", ["EventuallyAdmitted"])
admitted.holds("admitted-abandoned", "Server 能感知已离开的 TIP 时，其他焦点 TIP 也能顺利接入",
               ["EventuallyAdmitted"], MaxAbandon=1)
admitted.holds("admitted-self", "即使 Server 未感知旧连接已弃用，同一 TIP 仍能通过新连接接管自身 session",
               ["EventuallyAdmitted"], Tips={1}, MaxAbandon=1, Notices=False)

admitted.holds("attempt-ends", "不发送 Attach 时，每次接入尝试最终都会结束而非停留在超时边界", ["AttemptEventuallyEnds"], Mute={2})
admitted.holds("attempt-ends-busy", "始终无空闲槽位时，每次接入尝试最终都会结束", ["AttemptEventuallyEnds"], Hold={1})
admitted.breaks("no-reject", "接入等待超时后未执行拒绝，导致尝试永远挂起", "AttemptEventuallyEnds", bug="NoReject", Mute={2})

admitted.breaks("known-by-session", "TIP 未收到过 Attached 时，Server 无法识别是同一 TIP 的新连接", "EventuallyAdmitted",
                bug="KnownBySession", Tips={1}, MaxAbandon=1, Notices=False)
admission.breaks("drop-takes-slot", "未获准接入即关闭的连接错误占用了正式连接槽位", "CapacityBounded",
                 bug="DropTakesSlot", Tips={1}, PendingCap=2, MaxAbandon=1, Notices=False)
admitted.breaks("stop-accept", "正式连接满载后停止 accept 新连接（旧版 v2 做法），导致焦点 TIP 无法接入", "EventuallyAdmitted", bug="StopAccept")
admitted.breaks("no-reclaim", "满载时不主动回收闲置连接、只等对端自断，导致新 TIP 无法接入", "EventuallyAdmitted", bug="NoReclaim")
admitted.breaks("no-supersede", "旧连接被误认为仍在活跃，挡住同一 TIP 的新连接接入", "EventuallyAdmitted",
                bug="NoSupersede", Tips={1}, MaxAbandon=1, Notices=False)
admitted.breaks("unnoticed", "Server 永远无法感知已离开的 TIP，导致其他 TIP 无法接入（已接受的例外）",
                "EventuallyAdmitted", MaxAbandon=1, Notices=False)
admission.breaks("stale-choice", "执行连接回收前未在锁内重新核对闲置条件", "ReclaimOnlyIdle", bug="StaleChoice")
admission.breaks("force-active", "强制回收仍在活跃使用中的连接", "ReclaimOnlyIdle", bug="ForceActive")
admission.breaks("clean-by-session", "旧连接的延迟断线清理误伤了新连接已接管的 session", "OneSessionOwner",
                 bug="CleanBySession")
admission.breaks("no-handshake-limit", "连上管道但不发 Attach 的连接无限期占用握手槽位", "AttemptEnds",
                 bug="NoHandshakeLimit", Mute={2})
admission.breaks("over-cap", "旧连接尚未彻底关闭归还槽位就允许新连接接入", "CapacityBounded", bug="OverCap")
admission.reaches("reclaimed", "成功触发回收闲置连接", "NeverReclaimed")
admission.reaches("spared", "选定待回收连接后收到新输入，及时取消回收", "NeverSpared")
admission.reaches("late-clean", "新连接接管 session 之后，旧连接的断线通知才被引擎处理", "NeverLateClean")
admission.reaches("rejected", "等待连接槽位超时被拒绝", "NeverRejected", Hold={1})
admission.reaches("handshake-ends", "握手阶段等待 Attach 超时结束", "NeverHandshakeEnds", Mute={2})
admission.reaches("evicts", "session 满载时驱逐已断线的旧 session", "NeverEvicts")
admission.reaches("self-unknown", "TIP 尚未获知 session ID 时，旧连接也能被新连接识别并接管", "NeverSelfUnknown",
                  Tips={1}, MaxAbandon=1, Notices=False)
admission.reaches("dropped", "新连接已接入后，旧连接的 Attach 才延迟到达并被直接丢弃", "NeverDropped",
                  Tips={1}, PendingCap=2, MaxAbandon=1, Notices=False)
admission.reaches("superseded", "同一 TIP 的新连接成功接管并挤掉旧连接", "NeverSuperseded",
                  MaxAbandon=1, Notices=False)

# -------------------------------------------------------- 新旧 Server 交接

handover = Model("handover", "Handover", dict(
    Procs={1, 2, 3, 4},   # 进程池大小需足以覆盖所有故障重启与部署次数
    MaxFault=1, MaxDeploy=1, Bugs=set()))
HANDOVER = ["OneOwner", "OneListener", "TipForward", "AlwaysServes", "DeployEnds"]

handover.holds("faults", "崩溃、卡死、重启与部署交错时，用户词库始终至多有一个持有者", HANDOVER,
               Procs={1, 2, 3, 4, 5, 6}, MaxFault=3)
handover.holds("launch-early", "即使 Broker 提前拉起新进程，用户数据锁仍能保证安全交接", HANDOVER,
               Procs={1, 2, 3, 4, 5, 6}, MaxFault=3, Bugs={"LaunchEarly"})
handover.breaks("open-before-lock", "未获取数据锁就提前打开词库预建 session", "OneOwner", bug="OpenBeforeLock")
handover.breaks("unlock-before-close", "尚有 session 未关闭就提前释放数据锁", "OneOwner", bug="UnlockBeforeClose")
handover.breaks("deploy-without-lock", "部署进程未获取数据锁就直接打开词库", "OneOwner", bug="DeployWithoutLock")
handover.breaks("steal-lock", "未终止卡死进程就直接强行抢占数据锁", "OneOwner",
                Bugs={"StealLock", "LaunchEarly"}, MaxFault=2)
handover.breaks("listen-before-lock", "未获取数据锁就开始监听输入管道", "OneListener", bug="ListenBeforeLock")
handover.breaks("never-force", "从不强制终止卡死的 Server 进程，导致服务永久不可用", "AlwaysServes", bug="NeverForce")
handover.breaks("no-yield", "服务中的 Server 拒绝为部署让位，导致部署永远等不到锁", "DeployEnds", bug="NoYield")
handover.reaches("waits", "新启动的 Server 等待旧进程或部署进程释放数据锁", "NeverWaits")

# ------------------------------------------------------------------ 候选窗

visibility = Model("visibility", "Visibility", dict(Bugs=set()))
visibility.holds("current", "TIP 只采信当前显示编号的有效回报", ["CurrentReport", "FreshReport"])
visibility.breaks("old", "迟到的回报使新列表误报可见", "CurrentReport", bug="Old")
visibility.breaks("timeout", "Renderer 停滞后仍报告可见", "FreshReport", bug="Forever")
visibility.breaks("disconnect", "Renderer 断线通知未撤回显示", "CurrentReport", bug="Keep")
visibility.breaks("delay", "传输延迟错误地延长可见时间", "FreshReport", bug="Extend")
visibility.reaches("shown", "有效回报使 TIP 确认可见", "NeverShown")

candidates = Model("candidates", "CandidateWindow", dict(
    MaxSeg=2, LeaseT=5, RefreshT=2, IoT=1, DrawT=1,
    LinkT=1, MaxStall=0, Bugs=set()))

candidates.holds("lease", "计入传输延迟后，候选窗在 composition 结束后不残留且期间不闪烁",
                 ["HiddenSoon", "NoOrphan", "StaysHidden", "NoFlicker", "TimeAdvances"])
candidates.holds("stall", "连接停滞时，候选窗最迟在 TIP 重建连接之后隐藏",
                 ["HiddenSoon", "NoOrphan", "StaysHidden", "NoFlicker", "TimeAdvances"],
                 LinkT=9, MaxStall=1)
candidates.breaks("stall-outlives-lease", "连接停滞但 Server 仍在续租，仅靠租约有效期无法隐藏候选窗",
                  "LeaseIsEnough", LinkT=9, MaxStall=1)
candidates.breaks("hide-by-queue", "等到引擎线程处理到取消才发送隐藏，期间 I/O 线程仍在续租", "HiddenSoon", bug="HideByQueue")
candidates.breaks("send-stale", "引擎提交旧快照时未与当前取消水位比对就直接发送", "HiddenSoon", bug="SendStale")
candidates.breaks("draw-stale", "Renderer 未与隐藏水位比对，导致迟到的旧内容重新闪现", "StaysHidden",
                  bug="DrawStale")
candidates.breaks("no-lease", "候选窗未启用租约有效期，Server 崩溃后候选窗永久残留", "NoOrphan", bug="NoLease")
candidates.breaks("lease-too-tight", "租约有效期未覆盖续租间隔与传输延迟，导致候选窗闪烁", "NoFlicker", LeaseT=3)
candidates.reaches("serves-again", "更换新 Server 实例后正常显示新的 composition 候选窗", "NeverServesAgain")
candidates.reaches("overtaken", "隐藏指令先于更早发出的展示消息到达 Renderer", "NeverOvertaken")

# -------------------------------------------------------- 按键按下与释放配对

key_pair = Model("key-pair", "KeyPair", dict(MaxDown=4, Bugs=set()))

key_pair.holds("paired", "透传给宿主的物理键按下与释放始终严格成对", ["NothingStuck", "NoStrayUp"])
key_pair.breaks("follow-last-down", "释放事件仅依据最后一次按下的结果决定是否透传，导致宿主卡键", "NothingStuck", bug="FollowLastDown")
key_pair.breaks("always-pass-up", "宿主未收到过按下也透传释放事件，产生孤立释放", "NoStrayUp", bug="AlwaysPassUp")
