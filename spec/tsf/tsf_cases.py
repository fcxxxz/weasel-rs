"""TSF 模型检查用例定义与性质分类。"""
import sys
from dataclasses import dataclass

from spec.tsf import tlc

sys.path.insert(0, str(tlc.IPC))
import suite as ipc  # noqa: E402
sys.path.pop(0)

TEMPORAL = ipc.TEMPORAL | {
    "Spec", "HostSpec", "CacheTransition", "NoExpiredEdit", "WholeGrant", "FinishOwnRange", "NeverTerminated",
    "NeverDestroyedPending", "AsyncFIFO", "GrantOne", "RejectedIntact", "NoSpin", "Routing",
    "NoPhantom", "CallbackReturns", "NeverUnwritten", "NeverDeclinedCommit", "NeverRevoked",
    "InlineBatch", "CurrentLayout", "NeverDeferred", "NoEarlyStart", "UseTop", "NeverRevisited", "NeverRestart",
    "ShownStabilizes", "NeverNewFirst", "NeverShownByLayout", "NeverDeferredShow",
    "NeverImmediate", "NeverHiddenByShow",
}
# TLC 报活性性质违反时不输出性质名，check.py 按此集合匹配通用报错（负向用例一次只测一条）
LIVENESS = {"Stabilizes", "ShownStabilizes"}


@dataclass(frozen=True)
class Case:
    name: str
    module: str
    spec: str
    constants: dict
    checks: tuple
    expected: str = ""


def classify(checks):
    return dict(properties=[p for p in checks if p in TEMPORAL],
                invariants=[p for p in checks if p not in TEMPORAL])


CASES = []


def model(module, spec, **defaults):
    def add(name, *checks, bug=None, expect="", **options):
        constants = dict(defaults, Bugs={bug} if bug else set()) | options
        if expect and expect != "Deadlock":
            checks = (expect,)
        if any(c.name == name for c in CASES):
            raise ValueError(f"重复的 TSF 检查名 {name}")
        CASES.append(Case(name, module, spec, constants, checks, expect))
    return add


# 状态空间随输入数、上下文数与外部故障组合呈指数增长，因此按场景分别设置边界。
# 1. TsfIpc：编辑会话安全性、活性、自稳定、缺陷注入与可达性探针
base = ipc.protocol.constants | dict(N=1, Kinds={"P"}, MaxCtx=2, HostFaults=True)
host = model("TsfIpc", "HostSpec", **base)
safety = ["Spec", *ipc.PROTOCOL, "NoExpiredEdit", "WholeGrant", "CountOnce", "FinishOwnRange", "EndOnce",
          "ShownInVisit", "EditBound", "NoNestedWait", "GrantOne", "NoGrantAfterDestroy",
          "RejectedIntact", "NoPhantom", "DeliveryMatches", "NoCommittedPreedit", "InlineBatch"]
host("ipc/edit", *safety, N=2)
host("ipc/select", *safety, N=2, Kinds={"P", "S"}, MaxCtx=1)
host("ipc/replay", *safety, N=2, Kinds={"P", "C"}, MaxCtx=1)
host("ipc/reconnect", *safety, MaxConn=2, MaxCrash=1)
host("ipc/modifier", *safety, N=3, Kinds={"D", "U"}, MaxCtx=1)
live = model("TsfIpc", "Progress", **(base | dict(Kinds={"P", "C"})))
progress = ["HostReleased", "KeysResolve", "OutputDrains", "CallbackReturns"]
live("live/refusal", *progress)
live("live/replay", *progress, N=2, MaxCtx=1)
damaged = model("TsfIpc", "Recovering",
                **(base | dict(MaxCtx=1, MaxConn=2, Probes=True, HostFaults=False)))
for damage in ("phase", "view", "shown", "edits"):
    damaged(f"stabilize/{damage}", "Stabilizes", "ShownStabilizes", Damage=damage)
    damaged(f"reach/{damage}", expect="NeverShownLate", Damage=damage)
damaged("stabilize/blur", "Stabilizes", "ShownStabilizes", Damage="view", MaxCtx=2)
damaged("fault/retain-stable", expect="ShownStabilizes", bug="RetainFinished", Damage="view", MaxCtx=2)
switched_bounds = base | dict(N=2, MaxConn=2, Probes=True, HostFaults=False, Damage="view")
switched = model("TsfIpc", "HostSpec", **switched_bounds)
switched("stabilize/right-window", "RightWindow", "InOrder", "NoLateWrite")
switched("fault/trust-preedit", expect="RightWindow", bug="TrustPreedit")
scripted = model("TsfIpc", "SwitchRecovering", **switched_bounds)
scripted("stabilize/switch", "Stabilizes", "ShownStabilizes")
scripted("reach/typed-before-probe", expect="NeverTypedBeforeProbe")
damaged("fault/no-probe", expect="Stabilizes", bug="NoProbe", Damage="view")
damaged("stabilize/protocol-only", "Stabilizes", bug="IgnoreShown", Damage="shown")
damaged("fault/ignore-shown", expect="ShownStabilizes", bug="IgnoreShown", Damage="shown")
damaged("fault/keep-requested", expect="ShownStabilizes", bug="KeepRequested", Damage="edits")
host("fault/inline", expect="NoCommittedPreedit", bug="KeepCommitted", N=2, MaxCtx=1)
host("fault/delivery", expect="DeliveryMatches", bug="SkipDelivery")
host("fault/drop-edits", expect="GrantOne", bug="DropOtherEdits", N=2)
host("fault/destroy", expect="NoGrantAfterDestroy", bug="GrantDestroyed")
host("fault/refuse", expect="RejectedIntact", bug="CancelPending")
host("fault/composition", expect="NoPhantom", bug="NullComposition")
host("fault/phantom-restart", expect="NoPhantom", bug="PhantomRestart", N=2, MaxCtx=1)
host("fault/expired", expect="NoExpiredEdit", bug="StaleCookie", N=2)
host("ipc/ranges", "FinishOwnRange", "EndOnce", N=2, MaxCtx=3, HostFaults=False)
host("fault/finish-all", expect="FinishOwnRange", bug="ClearAllFinished", N=2, MaxCtx=3, HostFaults=False)
host("fault/retain", expect="FinishOwnRange", bug="RetainFinished")
host("fault/end-twice", expect="EndOnce", bug="EndTwice")
host("fault/finish", expect="FinishOwnRange", bug="EndCurrent", N=2)
host("fault/job", expect="FinishOwnRange", bug="WrongJob")
host("fault/duplicate", expect="CountOnce", bug="DoubleWrite")
host("fault/batch", expect="WholeGrant", bug="ShortBatch", N=2, MaxCtx=1)
host("fault/repeat", expect="WholePress", bug="RepeatRestarts", N=2, Kinds={"D"})
host("reach/stale", expect="NeverStale")
host("reach/late-finish", expect="NeverFinishedLate", N=2)
host("reach/sync-first", expect="NeverOvertaken")
host("reach/new-first", expect="NeverNewFirst", N=2)
host("reach/refuse", expect="NeverRefused")
host("reach/terminate", expect="NeverTerminated")
host("reach/decline", expect="NeverDeclined")
host("reach/decline-commit", expect="NeverDeclinedCommit")
host("reach/restart", expect="NeverRestart", N=2, MaxCtx=1)
host("reach/unwritten", expect="NeverUnwritten")
host("reach/destroy", expect="NeverDestroyedPending")
host("reach/revoke", expect="NeverRevoked")
host("reach/replay", expect="NeverInjected", N=2, Kinds={"P", "C"}, MaxCtx=1)
host("reach/batch", expect="NeverBatch", N=2, MaxCtx=1)

# 2. TsfCallbacks：同步重入调用栈、本地锁死锁检测与等待预算
stack = model("TsfCallbacks", "Spec", Depth=3, WaitTicks=2)
stack("callback/stack", "OwnerValid", "NoUpgrade", "AsyncOnEndEdit", "WaitUnlocked", "WaitBound", "NoSpin")
stack("fault/sync-notify", expect="AsyncOnEndEdit", bug="SyncOnEnd")
stack("reach/async-notify", expect="NeverAsyncRequest")
stack("fault/lock", expect="Deadlock", bug="BlockingLock")
stack("fault/upgrade", expect="NoUpgrade", bug="Upgrade")
stack("fault/wait", expect="WaitUnlocked", bug="WaitLocked")
stack("fault/budget", expect="WaitBound", bug="RestartWait")
stack("reach/contention", expect="NeverContended")
stack("reach/inline", expect="NeverInline")
stack("reach/notify", expect="NeverNotified")

# 3. TsfKeys：两阶段按键路由与 KeyPair 投影
key = model("TsfKeys", "KeySpec", MaxDown=3)
key("keys/pair", "Spec", "NothingStuck", "NoStrayUp", "Routing", "OneDispatch")
key("fault/key-twice", expect="OneDispatch", bug="DispatchTwice")
key("fault/key-verdict", expect="Routing", bug="ForwardEaten")
key("fault/key-up", expect="NothingStuck", bug="FollowLastDown")
key("reach/repeat", expect="NeverRepeat")
key("reach/confirm", expect="NeverConfirmed")
key("reach/forward", expect="NeverPassed")

# 4. TsfSystem：锚点矩形取样、DPI 转换与发布新鲜度
layout = model("TsfSystem", "SystemSpec", MaxChanges=1, **base)
layout_checks = ("Spec", "HostSpec", "CurrentAnchor", "BothCorners", "SendFresh", "CacheScope", "CacheTransition")
layout("layout/change", *layout_checks, MaxChanges=2)
layout("layout/update", *layout_checks, N=2, MaxCtx=1)
layout("fault/screen", expect="CurrentAnchor", bug="StaleView")
layout("fault/cancel", expect="CurrentAnchor", bug="AfterCancel", N=2, MaxCtx=1)
layout("fault/drop", expect="SendFresh", bug="DropAnchor")
layout("fault/fallback", expect="SendFresh", bug="SkipFallback")
layout("fault/anchor", expect="CurrentAnchor", bug="StaleAnchor")
layout("fault/dpi", expect="BothCorners", bug="HalfScaled")
layout("reach/retained", expect="NeverRetained")
layout("fault/system-cache", expect="CacheScope", bug="LeakAnchor")
layout("reach/scroll", expect="NeverScrolled")
layout("reach/round-trip", expect="NeverReturned", MaxChanges=2)
layout("reach/left", expect="NeverOnLeft")
layout("reach/supersede", expect="NeverSuperseded", N=2, MaxCtx=1)

geometry = model("MCGeometry", "SmallSpec")
geometry("layout/geometry", "VisibleFallback", "Placement", "RetainVerified")
desktop = model("MCGeometry", "DesktopSpec")
desktop("layout/desktop", "VisibleFallback", "Placement", "RetainVerified")
desktop("fault/cache-hidden", expect="RetainVerified", bug="CacheHidden")
desktop("reach/stardew", expect="NeverStardew")
geometry("fault/point-only", expect="VisibleFallback", bug="PointOnly")
geometry("fault/clipped", expect="VisibleFallback", bug="RejectClipped")

anchor = model("MCLayout", "HistorySpec")
anchor("layout/history", "VerifiedOnly", "CurrentDecision")
anchor("fault/cache-corner", expect="VerifiedOnly", bug="CacheCorner")
anchor("fault/anchor-leak", expect="VerifiedOnly", bug="LeakAnchor")
anchor("reach/retain-twice", expect="NeverRetainTwice")

# 5. TsfLifetime：激活、停用资源释放与 context 栈
life = model("TsfLifetime", "Spec")
life("lifetime/service", "Released", "NoRevokedGrant", "TopOnly", "ResourcesClosed", "NoEarlyStart", "UseTop", "AsyncFIFO")
life("fault/fifo", expect="AsyncFIFO", bug="OutOfOrder")
life("fault/pop-grant", expect="UseTop", bug="StaleTop")
life("reach/pop-grant", expect="NeverRevisited")
life("fault/restart", expect="NoEarlyStart", bug="RestartEarly")
life("fault/manager", expect="Released", bug="KeepManager")
life("fault/rollback", expect="ResourcesClosed", bug="LeakSink")
life("fault/reactivate", expect="NoRevokedGrant", bug="GrantRevoked")
life("fault/pop", expect="TopOnly", bug="KeepTop")
life("reach/deferred", expect="NeverDeferred")
life("reach/resume", expect="NeverResumed")

# 6. TsfUi：UILess 候选列表生命周期与异步布局发布
ui = model("TsfUi", "Spec")
ui("ui/list", "Paired", "Controlled", "ReportsVisibility", "HiddenUpdated", "CurrentLayout")
ui("fault/is-shown", expect="ReportsVisibility", bug="ReportPermission")
ui("fault/show-early", expect="ReportsVisibility", bug="ReportRequest")
ui("fault/stale-report", expect="ReportsVisibility", bug="StaleReport")
ui("fault/hide", expect="Controlled", bug="IgnoreHide")
ui("fault/update-ui", expect="HiddenUpdated", bug="SkipUpdate")
ui("fault/miss-change", expect="HiddenUpdated", bug="MissChange")
ui("fault/end-ui", expect="Paired", bug="SkipEnd")
ui("fault/old-ui", expect="CurrentLayout", bug="OldUI")
ui("reach/hidden", expect="NeverHidden")
ui("reach/reused", expect="NeverReused")
ui("reach/layout-show", expect="NeverShownByLayout")
ui("reach/show-immediate", expect="NeverImmediate")
ui("reach/show-hide", expect="NeverHiddenByShow")
model("TsfUi", "PendingSpec")("reach/show-pending", expect="NeverShownByLayout")
ui("reach/deferred-show", expect="NeverDeferredShow")
