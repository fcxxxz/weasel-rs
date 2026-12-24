#!/usr/bin/env python3
"""使用 TLC 运行 TSF 交互规约的模型检查套件。

  python3 spec/tsf/check.py                       运行全部检查
  python3 spec/tsf/check.py --list                列出所有检查及预期结果
  python3 spec/tsf/check.py --keep callback/      筛选运行并保留配置、日志与反例

正向用例要求全部性质成立；负向用例（reach/ 与 fault/）要求精准命中指定性质或真正的 TLC 死锁。
"""
import argparse
import re
import shutil
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from spec.tsf import tlc  # noqa: E402
from spec.tsf.tsf_cases import CASES, LIVENESS, classify  # noqa: E402


def run(case, root, timeout):
    folder = root / case.name.replace("/", ".")
    folder.mkdir()
    # 只有回调栈随时可接收新调用，其余模块在有限输入耗尽后允许正常停机。
    result = tlc.run(folder, case.module, case.spec, case.constants,
                     **classify(case.checks),
                     deadlock=case.module == "TsfCallbacks", timeout=timeout)
    code, output = result.code, result.output
    if code is None:
        return False, "超时"
    if case.expected == "Deadlock":
        ok = code == 11 and "Error: Deadlock reached." in output
    elif case.expected in LIVENESS:
        ok = code == 13 and "Error: Temporal properties were violated." in output
    elif case.expected:
        ok = code in (12, 13) and re.search(
            rf"Error: (?:Invariant|Action property) {case.expected} is violated", output)
    else:
        ok = result.completed
    detail = f"{result.states if result.states is not None else '?'} states"
    if not ok:
        detail += f"  exit={code}  {folder / 'tlc.log'}"
    return bool(ok), detail


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("names", nargs="*", help="按名称子串筛选检查项")
    parser.add_argument("--list", action="store_true", help="仅列出匹配的检查及预期结果，不实际运行")
    parser.add_argument("--keep", action="store_true", help="保留临时目录中的配置、日志与反例")
    parser.add_argument("--jobs", type=int, default=2, help="并发运行的检查任务数（默认 2）")
    parser.add_argument("--timeout", type=int, default=240, help="单项检查的超时时间，单位为秒（默认 240）")
    args = parser.parse_args()
    cases = [c for c in CASES if not args.names or any(s in c.name for s in args.names)]
    if not cases or min(args.timeout, args.jobs) < 1:
        parser.error("检查项、并发数和超时必须为正")
    if args.list:
        for c in cases:
            print(c.name, c.expected and f"反例 {c.expected}" or "成立")
        return
    tlc.require_tools(parser.error)
    root = Path(tempfile.mkdtemp(prefix="tsf-tlc-"))
    print(root, flush=True)
    failed = 0
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        tasks = {pool.submit(run, c, root, args.timeout): c for c in cases}
        for task in as_completed(tasks):
            c = tasks[task]
            ok, detail = task.result()
            failed += not ok
            expected = f"反例 {c.expected}" if c.expected else "成立"
            print(f"{'OK' if ok else 'FAIL'} {c.name:<24} {expected:<24} {detail}", flush=True)
    if failed:
        sys.exit(f"{failed}/{len(cases)} 项不符合预期")
    print(f"{len(cases)} 项全部符合预期")
    if not args.keep:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
