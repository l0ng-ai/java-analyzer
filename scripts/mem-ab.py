#!/usr/bin/env python3
"""用 ja-mem-stats 自动对比基线分支与当前工作区的分阶段内存分配 / 释放。

用法:
    scripts/mem-ab.py [--baseline REF] [--runs N] [--dev] [--keep] <工程目录>...

做法:
  1. 在临时目录创建 `--baseline`（默认 origin/main）的 detached worktree；
  2. 若基线还没有 `crates/mem-stats`，把当前工作区的工具复制过去；
     基线用 `--no-default-features` 构建（旧版本没有 `trigger_lru_eviction`）；
  3. 两个构建共享同一个临时 target 目录（第三方依赖只编译一次）；
  4. 分别以独立进程运行 `ja-mem-stats --json --offline <工程>`，解析 JSON 后输出
     各阶段与合计的 baseline / perf / delta 对比表。

每个工程建议单独调用一次（进程隔离）；`--runs N` 会在同一次运行里取 N 次中位数。
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

STAGE_ORDER = [
    "load_projects",
    "build_class_paths",
    "load_sources",
    "apply_change",
    "prime_caches",
    "diagnostics",
    "lru_eviction",
    "release_all",
]

METRICS = [
    "delta_live",
    "live",
    "peak",
    "alloc_bytes",
    "free_bytes",
    "allocs",
    "frees",
    "reallocs",
    "elapsed_ms",
]


def run(cmd, *, env=None, cwd=None):
    proc = subprocess.run(cmd, env=env, cwd=cwd, text=True, capture_output=True)
    if proc.returncode != 0:
        sys.stderr.write(f"命令失败 ({proc.returncode}): {' '.join(map(str, cmd))}\n")
        sys.stderr.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        raise SystemExit(1)
    return proc.stdout


def measure(binary: Path, project: Path) -> dict:
    out = run([str(binary), "--json", "--offline", str(project)])
    try:
        return json.loads(out)
    except json.JSONDecodeError as err:
        sys.stderr.write(f"无法解析 {binary} 的 JSON 输出: {err}\n{out[:2000]}\n")
        raise SystemExit(1)


def median_runs(reports: list[dict]) -> dict:
    if len(reports) == 1:
        return reports[0]
    merged = {
        "baseline": {},
        "totals": {},
        "stages": [],
        "notes": reports[0].get("notes", []),
        "rss_kb": None,
        "hwm_kb": None,
    }
    for key in reports[0]["baseline"]:
        merged["baseline"][key] = statistics.median(r["baseline"][key] for r in reports)
    for key in reports[0]["totals"]:
        merged["totals"][key] = statistics.median(r["totals"][key] for r in reports)
    by_name = {}
    for report in reports:
        for stage in report["stages"]:
            by_name.setdefault(stage["name"], []).append(stage)
    for name in STAGE_ORDER:
        rows = by_name.get(name)
        if not rows:
            continue
        row = {"name": name}
        for key in METRICS:
            row[key] = statistics.median(r[key] for r in rows)
        merged["stages"].append(row)
    for report in reports:
        for stage in report["stages"]:
            if stage["name"] not in [s["name"] for s in merged["stages"]]:
                merged["stages"].append(stage)
    for key in ("rss_kb", "hwm_kb"):
        vals = [r[key] for r in reports if r.get(key) is not None]
        merged[key] = statistics.median(vals) if vals else None
    return merged


def fmt_int(value) -> str:
    if value is None:
        return "-"
    return f"{value:,.0f}"


def fmt_delta(after, before) -> str:
    if after is None or before is None:
        return "-"
    diff = after - before
    return f"{diff:+,.0f}"


def print_comparison(project: Path, base: dict, perf: dict, baseline_ref: str):
    print()
    print(f"=== 工程: {project} ===")
    print(f"基线: {baseline_ref}    perf: 当前工作区")

    print("\n合计:")
    print(
        f"{'指标':<18} {'baseline':>16} {'perf':>16} {'delta':>16}"
    )
    for key in (
        "peak",
        "live",
        "alloc_bytes",
        "freed_bytes",
        "alloc_count",
        "dealloc_count",
        "realloc_count",
    ):
        b = base["totals"].get(key)
        p = perf["totals"].get(key)
        print(f"{key:<18} {fmt_int(b):>16} {fmt_int(p):>16} {fmt_delta(p, b):>16}")

    base_stages = {s["name"]: s for s in base["stages"]}
    perf_stages = {s["name"]: s for s in perf["stages"]}
    names = [n for n in STAGE_ORDER if n in base_stages or n in perf_stages]
    names += [n for n in base_stages if n not in names]
    names += [n for n in perf_stages if n not in names]

    print("\n阶段净存活（delta_live）与峰值:")
    print(
        f"{'stage':<20} {'Δlive base':>14} {'Δlive perf':>14} {'Δ':>14} "
        f"{'peak base':>14} {'peak perf':>14} {'Δ':>14}"
    )
    for name in names:
        b = base_stages.get(name)
        p = perf_stages.get(name)
        bl = b["delta_live"] if b else None
        pl = p["delta_live"] if p else None
        bp = b["peak"] if b else None
        pp = p["peak"] if p else None
        print(
            f"{name:<20} {fmt_int(bl):>14} {fmt_int(pl):>14} {fmt_delta(pl, bl):>14} "
            f"{fmt_int(bp):>14} {fmt_int(pp):>14} {fmt_delta(pp, bp):>14}"
        )

    print("\n阶段分配 / 释放（字节与次数）:")
    print(
        f"{'stage':<20} {'alloc base':>13} {'alloc perf':>13} {'Δ':>13} "
        f"{'free base':>13} {'free perf':>13} {'Δ':>13} "
        f"{'allocs Δ':>10} {'frees Δ':>10}"
    )
    for name in names:
        b = base_stages.get(name)
        p = perf_stages.get(name)
        ba = b["alloc_bytes"] if b else None
        pa = p["alloc_bytes"] if p else None
        bf = b["free_bytes"] if b else None
        pf = p["free_bytes"] if p else None
        bc = b["allocs"] if b else None
        pc = p["allocs"] if p else None
        fd = b["frees"] if b else None
        pd = p["frees"] if p else None
        print(
            f"{name:<20} {fmt_int(ba):>13} {fmt_int(pa):>13} {fmt_delta(pa, ba):>13} "
            f"{fmt_int(bf):>13} {fmt_int(pf):>13} {fmt_delta(pf, bf):>13} "
            f"{fmt_delta(pc, bc):>10} {fmt_delta(pd, fd):>10}"
        )

    print("\n阶段耗时（毫秒）:")
    print(f"{'stage':<20} {'base ms':>12} {'perf ms':>12} {'Δ ms':>12}")
    for name in names:
        b = base_stages.get(name)
        p = perf_stages.get(name)
        bt = b["elapsed_ms"] if b else None
        pt = p["elapsed_ms"] if p else None
        print(f"{name:<20} {fmt_int(bt):>12} {fmt_int(pt):>12} {fmt_delta(pt, bt):>12}")

    for label, report in (("baseline", base), ("perf", perf)):
        if report.get("hwm_kb") is not None:
            print(f"进程内存 {label}: VmRSS={fmt_int(report['rss_kb'])} KB  VmHWM={fmt_int(report['hwm_kb'])} KB")
        else:
            print(f"进程内存 {label}: 当前平台不可读 /proc/self/status")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("projects", nargs="+", type=Path, help="要测量的工程目录")
    parser.add_argument("--baseline", default="origin/main", help="基线 git ref（默认 origin/main）")
    parser.add_argument("--runs", type=int, default=1, help="每个二进制的运行次数，取中位数（默认 1）")
    parser.add_argument("--dev", action="store_true", help="用 dev 配置构建（更快，内存数字与 release 不同）")
    parser.add_argument("--keep", action="store_true", help="保留临时目录（worktree、target、二进制）")
    args = parser.parse_args()

    if args.runs < 1:
        raise SystemExit("--runs 至少为 1")
    for project in args.projects:
        if not project.exists():
            raise SystemExit(f"工程目录不存在: {project}")

    repo = Path(run(["git", "rev-parse", "--show-toplevel"]).strip())
    base_commit = run(["git", "-C", str(repo), "rev-parse", "--short", args.baseline]).strip()
    perf_commit = run(["git", "-C", str(repo), "rev-parse", "--short", "HEAD"]).strip()

    tmp = Path(tempfile.mkdtemp(prefix="ja-mem-ab-"))
    base_wt = tmp / "baseline"
    target_dir = tmp / "target"
    worktree_added = False
    try:
        run(["git", "-C", str(repo), "worktree", "add", "--detach", str(base_wt), args.baseline])
        worktree_added = True
        src_tool = repo / "crates" / "mem-stats"
        dst_tool = base_wt / "crates" / "mem-stats"
        if not dst_tool.exists():
            shutil.copytree(src_tool, dst_tool)

        env = os.environ.copy()
        env["CARGO_TARGET_DIR"] = str(target_dir)
        profile = "debug" if args.dev else "release"
        exe = "ja-mem-stats.exe" if os.name == "nt" else "ja-mem-stats"

        def build(manifest: Path, worktree: Path, name: str, extra: list[str]) -> Path:
            # 两个 worktree 共享同一个 target 目录时，cargo 按 mtime 判断工作区 crate 是否
            # 需要重编；后创建的 worktree 文件更新，会让另一份源码被误判为未变更。
            # 构建前 touch 工作区源码，强制重编本分支的 crate（第三方依赖仍复用）。
            for pattern in ("crates/*/src/**/*.rs", "crates/*/Cargo.toml", "Cargo.toml"):
                for path in worktree.glob(pattern):
                    if path.is_file():
                        os.utime(path, None)
            cmd = ["cargo", "build", "-p", "mem-stats", "--manifest-path", str(manifest)]
            if not args.dev:
                cmd.append("--release")
            cmd.extend(extra)
            run(cmd, env=env, cwd=str(repo))
            binary = tmp / name
            shutil.copy2(target_dir / profile / exe, binary)
            return binary

        base_bin = build(
            base_wt / "Cargo.toml",
            base_wt,
            "ja-mem-stats-base",
            ["--no-default-features"],
        )
        perf_bin = build(repo / "Cargo.toml", repo, "ja-mem-stats-perf", [])

        print(f"基线: {args.baseline} ({base_commit})    perf: 当前工作区 ({perf_commit})")
        print(f"临时目录: {tmp}")

        for project in args.projects:
            project_abs = project.resolve()
            base_reports = [measure(base_bin, project_abs) for _ in range(args.runs)]
            perf_reports = [measure(perf_bin, project_abs) for _ in range(args.runs)]
            print_comparison(
                project_abs,
                median_runs(base_reports),
                median_runs(perf_reports),
                f"{args.baseline} ({base_commit})",
            )
    finally:
        if worktree_added:
            subprocess.run(
                ["git", "-C", str(repo), "worktree", "remove", "--force", str(base_wt)],
                check=False,
                capture_output=True,
            )
        if args.keep:
            print(f"\n保留临时目录: {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
