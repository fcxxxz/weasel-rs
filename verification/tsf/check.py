"""比对 TSF 编辑、连续轨迹与候选窗定位，或穷举固定按键下的模型调度。"""
import argparse
from collections import defaultdict
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from typing import NamedTuple

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT))
from spec.tsf import tlc, tsf_cases  # noqa: E402


def collect(package, path=None, test="export_tsf_edits"):
    if path:
        log = path.read_text(encoding="utf-8-sig")
    else:
        log = subprocess.check_output(
            ["cargo", "test", "--locked", "-p", package, "--lib", test,
             "--", "--ignored", "--nocapture", "--test-threads=1"],
            cwd=ROOT, text=True, timeout=600 if test == "export_tsf_layout" else 180,
        )
    if log.count("test result:") != 1 or "test result: ok. 1 passed" not in log:
        raise ValueError(f"{package} 需要一次成功的导出测试日志")
    return log


def observations(log, tag):
    # libtest 可能在首条记录前拼接测试名，因此按标签切分而非要求行首匹配。
    for line in log.splitlines():
        _, found, data = line.partition(tag + " ")
        if found:
            yield json.loads(data)


def verify(module, spec, constants, data_module, definitions, **checks):
    with tempfile.TemporaryDirectory(prefix="tsf-") as directory:
        work = Path(directory)
        for source in HERE.glob("*.tla"):
            shutil.copyfile(source, work / source.name)
        if data_module:
            lines = [f"---- MODULE {data_module} ----"]
            lines += [f"{name} == {tlc.value(data)}" for name, data in definitions.items()]
            (work / f"{data_module}.tla").write_text("\n".join([*lines, "====", ""]), encoding="utf-8")
        result = tlc.run(work, module, spec, constants, **checks)
        if not result.completed or not result.states:
            print(result.output, file=sys.stderr)
            raise SystemExit(f"{module} 超时" if result.code is None else f"{module} 检查失败")
        return result


# 单步样本按字母表编号（a=1..z=26）；连续轨迹传入完整按键序列，按位置编号（空格也占序号）。
def ids(text, alphabet="abcdefghijklmnopqrstuvwxyz"):
    if not isinstance(text, str) or not re.fullmatch("[a-z]*", text):
        raise ValueError(f"无效的输入编号 {text!r}")
    return [alphabet.index(c) + 1 for c in text]


def queue(items):
    kinds = {"t": "text", "k": "ctl", "i": "inj"}
    return [dict(t=kinds[item[0]], ks=ids(item[1:])) for item in items]


def edit(action, commits, before, target, written, rest, after, next_target, pending):
    if type(pending) is not bool:
        raise ValueError("异步请求状态必须是布尔值")
    return dict(action=action, stale=action == "stale", pending=pending, queue=queue(commits),
                before=ids(before), target=ids(target), written=ids(written), rest=queue(rest),
                after=ids(after), nextTarget=ids(next_target))


def edit_inputs(cases):
    def sample(action, keys, before=""):
        validate_keys(keys)
        *words, target = keys.split(" ")
        return [action, ["t" + word for word in words], before, target]

    for keys in cases["edits"]:
        for action in ("write", "refused", "declined", "stale"):
            yield sample(action, keys)
            if action != "write":
                yield sample("write", keys)
    for before, extra in cases["updates"]:
        yield sample("write", before + extra, before)


def check_edits(tip_log, expected):
    rows = [row + [False] for row in observations(collect("weasel-ipc-core"), "TSF_EDIT")]
    # 校验组合总数：(shown 2 种 × preedit 2 种) × (空队列 + 1~3 项队列；首项 4 种，后续各项 3 种，不含已补发项)。
    unique = {(tuple(q), before, target) for action, q, before, target, *_ in rows if action == "core"}
    if len(unique) != len(rows) or len(rows) != 4 * (1 + 4 * (1 + 3 + 9)):
        raise ValueError("ipc-core 枚举不完整")
    if tip_log is not None:
        tip = list(observations(tip_log, "TSF_EDIT"))
        if [row[:4] for row in tip] != expected:
            raise ValueError("TIP 单步观测与 cases.json 不符")
        rows.extend(tip)
    result = verify("RustEdits", "Replay", tsf_cases.base | dict(N=26), "RustRows",
                    dict(Rows=[edit(*row) for row in rows]),
                    properties=["WholeGrant", "NoExpiredEdit", "NoPhantom", "RejectedIntact", "MatchesEdit"])
    # 每条观测必须有独立的前后两个状态，另有一个公共初态。
    if result.states != 1 + 2 * len(rows):
        raise ValueError("未覆盖全部编辑")
    print(f"TLC 通过 {len(rows)} 条编辑，{result.states} 个状态")


class Observation(NamedTuple):
    event: str
    keys: str
    body: str
    shown: str
    target: str
    queued: int
    scheduled: bool

    def project(self):
        if type(self.scheduled) is not bool or type(self.queued) is not int or self.queued < 0:
            raise ValueError(f"无效的排队状态 {self}")
        if self.event == "ready" and not self.scheduled:
            raise ValueError("夹具未排入异步请求")
        frame = dict(upto=len(self.keys), body=ids(self.body, self.keys), visible=ids(self.shown, self.keys),
                     target=ids(self.target, self.keys), queued=self.queued, scheduled=[1] if self.scheduled else [])
        return dict(event=self.event, frame=frame)


def unique_names(pairs):
    data = dict(pairs)
    if len(data) != len(pairs):
        raise ValueError("cases.json 存在重名字段或轨迹")
    return data


def validate_keys(keys):
    letters = keys.replace(" ", "")
    if not re.fullmatch("[a-z]+( [a-z]+)* ?", keys) or len(set(letters)) != len(letters):
        raise ValueError(f"输入 {keys!r} 应为不重复的小写字母，词间用空格选字")


def trace_groups(plans):
    groups = defaultdict(list)
    for name, steps in plans.items():
        previous = ""
        for keys, event in steps:
            validate_keys(keys)
            if not keys.startswith(previous) or event not in {"none", "request", "composition", "restart"}:
                raise ValueError(f"{name} 输入前缀或宿主行为不合法")
            previous = keys
        if not previous:
            raise ValueError(f"{name} 缺少按键")
        kinds = "".join("S" if c == " " else "P" for c in previous)
        groups[kinds].append(name)
    if not groups:
        raise ValueError("未配置轨迹")
    return groups


def read_traces(log, plans):
    runs = {name: [] for name in plans}
    for name, *row in observations(log, "TSF_TRACE"):
        runs[name].append(Observation(*row))
    for name, steps in plans.items():
        expected = [(keys, event) for keys, outcome in steps for event in ("ready", outcome)]
        if [(r.keys, r.event) for r in runs[name]] != expected:
            raise ValueError(f"{name} 观测序列或拒绝阶段不符")
    return runs


def match_traces(inputs, runs, constants):
    table = [[r.project() for r in rows] for rows in runs.values()]
    result = verify("RustTrace", "ReplayTrace", constants, "RustRuns", dict(Inputs=list(inputs), Runs=table),
                    properties=["HostSpec", "Spec", "Refines"])
    print(f"{inputs} 从 HostInit 搜索 {result.states} 个状态")
    # TLC 只检查已走到的路径不违反规约，允许轨迹提前停住；需通过 PrintT 确认每条轨迹的全部观测均可达。
    reached = {(tag, int(i), int(n)) for tag, i, n in re.findall(
        r'<<"(matched|granted)",\s*(\d+),\s*(\d+)>>', result.output)}
    for i, (name, rows) in enumerate(runs.items(), 1):
        for n, row in enumerate(rows, 1):
            if ("matched", i, n) not in reached:
                granted = ("granted", i, n - 1) in reached
                raise ValueError(f"{name} 第 {n} 个观测无匹配，已授锁={granted}\n{row}")
        print(f"{name} 匹配全部 {len(rows)} 个观测")


def check_layout(log):
    result = verify("RustLayout", "DesktopSpec", dict(Bugs=set()), None, {},
                    invariants=["Export"])
    # TLC 输出仅含元组、整数、布尔值及 retain。空元组表示隐藏。
    model = set()
    for line in result.output.splitlines():
        if line.startswith('"TSF_LAYOUT '):
            row = json.loads(line).removeprefix("TSF_LAYOUT ")
            row = row.replace("<<", "[").replace(">>", "]").replace("TRUE", "true").replace("FALSE", "false")
            sample, before, after, follow = json.loads(row)
            model.add(json.dumps([sample, before, after or None, follow]))
    if len(model) != result.states:
        raise ValueError(f"TLC 导出不完整 {len(model)}/{result.states}")
    rows = [json.dumps(row) for row in observations(log, "TSF_LAYOUT")]
    observed = set(rows)
    if len(rows) != len(observed):
        raise ValueError("TIP 重复导出布局")
    if model != observed:
        for label, diff in [("TIP 缺少", model - observed), ("规约未允许", observed - model)]:
            if diff:
                print(f"{label} {len(diff)} 项，示例 {min(diff)}", file=sys.stderr)
        raise ValueError("布局观测不一致")
    print(f"TLC 与 TIP 连续定位一致，共 {len(model)} 个状态")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--layout", action="store_true", help="双向比对连续候选定位")
    mode.add_argument("--traces", action="store_true", help="从 HostInit 匹配连续观测")
    mode.add_argument("--model", action="store_true", help="固定轨迹中的按键类型，穷举模型调度，无需 Rust")
    mode.add_argument("--core-only", action="store_true", help="只运行 ipc-core 的单步枚举")
    parser.add_argument("--tip-log", type=Path, help="读取另行运行的 Windows 测试输出")
    args = parser.parse_args()
    if args.tip_log and (args.model or args.core_only):
        parser.error("--model 和 --core-only 不读取 TIP 日志")
    if args.layout:
        log = collect("weasel-tip", args.tip_log, "export_tsf_layout")
        return check_layout(log)
    if args.core_only:
        return check_edits(None, [])
    cases = json.loads((HERE / "cases.json").read_text(encoding="utf-8"), object_pairs_hook=unique_names)
    plans = cases["traces"]
    groups = trace_groups(plans)
    expected = list(edit_inputs(cases))
    log = None if args.model else collect("weasel-tip", args.tip_log)
    if not (args.model or args.traces):
        return check_edits(log, expected)

    runs = read_traces(log, plans) if args.traces else None
    for inputs, names in groups.items():
        constants = tsf_cases.base | dict(N=len(inputs), Kinds=set(inputs), MaxCtx=1)
        if args.model:
            result = verify("FixedInputs", "FixedSpec", constants, "RustRuns", dict(Inputs=list(inputs)),
                            **tsf_cases.classify(tsf_cases.safety))
            print(f"{inputs} 共 {result.states} 个状态，{len(tsf_cases.safety)} 项性质成立")
        else:
            match_traces(inputs, {name: runs[name] for name in names}, constants)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, IndexError) as error:
        sys.exit(f"验证失败　{error}")
