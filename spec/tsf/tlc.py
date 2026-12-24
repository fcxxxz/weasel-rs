"""TLC 模型检查运行器与 TLA+ 字面量序列化工具。"""
import json
import os
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
IPC = HERE.parent / "ipc-v2"


@dataclass(frozen=True)
class Result:
    code: int | None
    output: str
    states: int | None

    @property
    def completed(self):
        return self.code == 0 and "Model checking completed" in self.output and self.states is not None


def value(x):
    """将 Python 值序列化为 TLA+ 字面量。"""
    match x:
        case bool() | int():
            return str(x).upper()
        case str():
            return json.dumps(x, ensure_ascii=False)
        case set():
            return "{" + ", ".join(sorted(map(value, x))) + "}"
        case list() | tuple():
            return "<<" + ", ".join(map(value, x)) + ">>"
        case dict():
            return "[" + ", ".join(f"{k} |-> {value(v)}" for k, v in x.items()) + "]"
        case _:
            raise TypeError(f"不支持的 TLA+ 值类型 {type(x).__name__}")


def require_tools(error=sys.exit):
    jar = Path(os.environ.get("TLA2TOOLS", "/usr/local/lib/tla2tools.jar")).resolve()
    if not jar.is_file() or not shutil.which("java"):
        error("需要 java 和 TLA2TOOLS 指向的 tla2tools.jar")
    return jar


def run(work, module, spec, constants, *, properties=(), invariants=(), deadlock=False, timeout=240):
    jar = require_tools()
    # 每个进程独占工作目录和临时目录，避免并发解压标准模块或写反例时冲突。
    for path in [*HERE.glob("[!.]*.tla"), *(IPC / f"{m}.tla" for m in ("WeaselIpc", "InputMethod", "KeyPair"))]:
        shutil.copyfile(path, work / path.name)
    lines = [f"SPECIFICATION {spec}"]
    if not deadlock:
        lines.append("CHECK_DEADLOCK FALSE")
    lines += [f"CONSTANT {k} = {value(v)}" for k, v in constants.items()]
    lines += [f"PROPERTY {p}" for p in properties]
    lines += [f"INVARIANT {p}" for p in invariants]
    (work / "test.cfg").write_text("\n".join(lines) + "\n", encoding="utf-8")
    cmd = ["java", "-Xmx1g", "-XX:+UseSerialGC", f"-Djava.io.tmpdir={work.resolve()}", "-cp", jar,
           "tlc2.TLC", "-workers", "1", "-config", "test.cfg", module + ".tla"]
    log = work / "tlc.log"
    with log.open("w") as stream:
        try:
            code = subprocess.run(cmd, cwd=work, stdout=stream, stderr=subprocess.STDOUT,
                                  timeout=timeout).returncode
        except subprocess.TimeoutExpired:
            code = None
    output = log.read_text(encoding="utf-8", errors="replace")
    counts = re.findall(r"([\d,]+) distinct states found", output)
    return Result(code, output, int(counts[-1].replace(",", "")) if counts else None)
