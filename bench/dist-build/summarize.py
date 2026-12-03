#!/usr/bin/env python3
"""Summarize the logs and sizes that run.sh wrote to OUT_DIR as Markdown."""

import csv
import json
import re
import statistics
import sys
from pathlib import Path

out = Path(sys.argv[1])
methods = ["builder", "crane", "sccache"]
times = {}
with open(out / "times.tsv") as f:
    for row in csv.DictReader(f, delimiter="\t"):
        times.setdefault((row["method"], row["commit"]), []).append(float(row["seconds"]))

compiling = re.compile(r"> +Compiling (\S+) v")
test_result = re.compile(r"test result: (\w+)\. (\d+) passed; (\d+) failed")
stat = re.compile(r"^\S+> (Compile requests executed|Cache hits|Cache misses|Non-cacheable calls)\s+(\d+)", re.M)


def log_facts(path):
    text = path.read_text()
    crates = [c for c in compiling.findall(text) if c != "vug"]
    passed = sum(int(m[1]) for m in test_result.findall(text))
    failed = sum(int(m[2]) for m in test_result.findall(text))
    stats = {}
    for section in re.split(r"sccache stats: ", text)[1:]:
        name = section.split("\n", 1)[0].strip()
        stats[name] = {k: int(v) for k, v in stat.findall(section)}
    return len(crates), passed, failed, stats


def med(xs):
    return f"{statistics.median(xs):.1f}" if xs else "-"


print("| method | A median s | B median s | A runs s | B runs s | dependency `Compiling` lines in B | tests passed / failed (B) |")
print("|---|---|---|---|---|---|---|")
details = []
for m in methods:
    a, b = times.get((m, "a"), []), times.get((m, "b"), [])
    counts, tests = [], set()
    for log in sorted(out.glob(f"{m}-*-b.log")):
        n, passed, failed, stats = log_facts(log)
        counts.append(n)
        tests.add(f"{passed} / {failed}")
        if stats:
            details.append(f"- {log.name}: sccache {json.dumps(stats)}")
    print(
        f"| {m} | {med(a)} | {med(b)} | {', '.join(f'{x:.0f}' for x in a)} | "
        f"{', '.join(f'{x:.0f}' for x in b)} | {', '.join(map(str, counts))} | {', '.join(sorted(tests))} |"
    )

print()
print("| artifact | runs | NAR / dir bytes | zstd -3 bytes |")
print("|---|---|---|---|")
deps = sorted(out.glob("crane-*-deps.json"))
if deps:
    nar = [next(iter(json.loads(p.read_text()).values()))["narSize"] for p in deps]
    zst = [int(p.read_text()) for p in sorted(out.glob("crane-*-deps.zst-bytes"))]
    print(f"| crane deps output | {len(deps)} | {', '.join(map(str, nar))} | {', '.join(map(str, zst))} |")
dirs = sorted(out.glob("sccache-*-dir-bytes"))
if dirs:
    raw = [int(p.read_text()) for p in dirs]
    zst = [int(p.read_text()) for p in sorted(out.glob("sccache-*-dir.zst-bytes"))]
    print(f"| sccache dir after A+B | {len(dirs)} | {', '.join(map(str, raw))} | {', '.join(map(str, zst))} |")
print()
print("\n".join(details))
