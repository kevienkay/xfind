#!/usr/bin/env python3
"""Prepare private synthetic DOCX libraries and measure document searches in the native UI."""
import argparse
import json
import os
from pathlib import Path
import plistlib
import re
import runpy
import shutil
import sys
import subprocess
import tempfile
import time

write_docx = runpy.run_path(str(Path(__file__).with_name("verify-documents.py")))["write_docx"]
ENV = os.environ.copy()
ENV.pop("FASTFIND_CONFIG", None)


def fixture(path, i):
    title = "chrome" if i % 100 == 0 else "browser"
    write_docx(path, [
        f"Project {i} {title} report",
        f"工程验收 条款{i} payment schedule revision 0",
        "Monthly development summary and project milestones. " * 20,
    ])


def command(cli, db, *args):
    return [str(cli), *args, "--db", str(db)]


def run(cli, db, *args):
    return subprocess.check_output(command(cli, db, *args), env=ENV, timeout=900)


def prepare(cli, root, size):
    docs, db = root / "project", root / "db"
    docs.mkdir(parents=True)
    for i in range(size):
        fixture(docs / f"report-{i}.docx", i)
    run(cli, db, "index", str(docs))
    run(cli, db, "documents", "add", str(docs))
    stats = {"documents": size}
    for name in ("initial_s", "unchanged_s"):
        start = time.monotonic()
        run(cli, db, "documents", "refresh")
        stats[name] = time.monotonic() - start
    stats["coverage"] = json.loads(run(cli, db, "documents", "status"))
    print(stats, flush=True)
    (root / "prepared.json").write_text(json.dumps(stats, indent=2) + "\n")


bench = runpy.run_path(str(Path(__file__).with_name("bench-ui.py")))
CASES = bench["CASES"]


def launch_ui(cli, ui, db, out, mode, rounds, reply_only, manual_paint):
    env = ENV.copy()
    env.pop("FASTFIND_UI_BENCH_REPLY_ONLY", None)
    env.pop("FASTFIND_UI_BENCH_MANUAL_PAINT", None)
    if manual_paint:
        env["FASTFIND_UI_BENCH_MANUAL_PAINT"] = "1"
    if reply_only:
        env["FASTFIND_UI_BENCH_REPLY_ONLY"] = "1"
    env.update(FASTFIND_UI_BENCH_ROUNDS=str(rounds),
               FASTFIND_UI_METRICS=str(out / "samples.jsonl"))
    if mode == "soak":
        env.pop("FASTFIND_UI_BENCH_DOCUMENTS", None)
    else:
        env["FASTFIND_UI_BENCH_DOCUMENTS"] = mode
    if sys.platform == "darwin":
        contents = out / "Benchmark.app" / "Contents"
        binaries = contents / "MacOS"
        binaries.mkdir(parents=True)
        shutil.copy2(ui, binaries / "fastfind-ui")
        shutil.copy2(cli, binaries / "fastfind")
        ui = binaries / "fastfind-ui"
        (contents / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleExecutable": "fastfind-ui", "CFBundleName": "FastFind Benchmark",
            "CFBundleIdentifier": "dev.fastfind.documentbenchmark",
            "CFBundlePackageType": "APPL", "LSUIElement": True,
        }))
    with (out / "ui.log").open("w") as log:
        return subprocess.Popen(command(ui, db, "--query", "chrome", "--hotkey", "ctrl+alt+shift+f11"),
                                env=env, stdout=log, stderr=subprocess.STDOUT)


def measure(cli, ui, root, mode, rounds, reply_only, manual_paint):
    db, docs = root / "db", root / "project"
    out = Path(tempfile.mkdtemp(prefix=mode + "-", dir=root))
    stats = json.loads((root / "prepared.json").read_text())
    size = stats["documents"]
    if stats["coverage"]["outcomes"] != {"Indexed": size}:
        raise RuntimeError("incomplete fixture index")
    # Recover even if a previous background run stopped partway through.
    run(cli, db, "documents", "refresh")
    if mode == "refresh":
        # Make only the non-chrome fixtures stale. Keep at least 200
        # up-to-date matches for the broad search while extraction runs.
        for i in range(1, min(501, size)):
            if i % 100:
                os.utime(docs / f"report-{i}.docx", follow_symlinks=False)
    cases = [i for i, (_, kind, _) in enumerate(CASES) if kind == "fulltext" or mode == "soak"]
    expected = rounds * len(cases)
    print(f"{size} {mode} -> {out}", flush=True)
    daemon = window = None
    peak = {"ui": 0, "daemon": 0}
    try:
        with (out / "daemon.log").open("w") as log:
            daemon = subprocess.Popen(command(cli, db, "serve", str(docs), "--content-interval", "0",
                                              "--idle-exit", "180"), env=ENV,
                                      stdout=log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 30
        while json.loads(run(cli, db, "search", "report", "--json", "--limit", "1"))["load_us"] is not None:
            if daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("private daemon unavailable")
            time.sleep(.1)
        window = launch_ui(cli, ui, db, out, mode, rounds, reply_only, manual_paint)
        deadline = time.monotonic() + (240 if mode == "soak" else 35)
        while True:
            if window.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"UI did not finish, see {out / 'ui.log'}")
            for name, proc in (("ui", window), ("daemon", daemon)):
                peak[name] = max(peak[name], bench["resident_bytes"](proc.pid))
            log = (out / "ui.log").read_text(errors="replace")
            if "UI probe complete" in log:
                if reply_only or manual_paint:
                    prefix = "UI paint " if manual_paint else "UI reply "
                    records = [json.loads(line[len(prefix):]) for line in log.splitlines() if line.startswith(prefix)]
                else:
                    records = [r for r in bench["samples"](out / "samples.jsonl") if r["probe_case"] is not None]
                if len(records) >= expected:
                    break
            time.sleep(.05)
    finally:
        bench["stop"](window)
        bench["stop"](daemon)
    if sorted((r["probe_round"], r["probe_case"]) for r in records) != [
            (r, c) for r in range(rounds) for c in cases]:
        raise RuntimeError("missing or duplicated probe samples")
    previews = {int(k): float(v) for k, v in re.findall(r"UI preview (\d+) ([\d.]+)", log)}
    active = {int(k): v for k, v in re.findall(r"UI refresh (\d+) (true|false)", log)}
    result = {"documents": size, "mode": mode, "inputs": len(records), "reply_only": reply_only, "manual_paint": manual_paint,
              "sampled_peak_rss": peak, "queries": []}
    for case in cases:
        rows = [r for r in records if r["probe_case"] == case and r["probe_round"] > 0]
        name, kind, typed = CASES[case]
        summary = {"query": name, "mode": kind, "typed": typed, "samples": len(rows),
                   "min_rows": min(r["rows"] for r in rows)}
        metrics = ["input_to_reply_ms", "engine_ms", "ipc_ms"]
        if not reply_only:
            metrics.append("input_to_paint_ms")
        if mode != "soak":
            for row in rows:
                if active.get(row["revision"]) != str(mode == "refresh").lower():
                    raise RuntimeError("unexpected refresh state during measurement")
                if not row["rows"] or row["revision"] not in previews:
                    raise RuntimeError("missing result or preview")
                row["input_to_preview_ms"] = previews[row["revision"]]
            metrics.append("input_to_preview_ms")
        for metric in metrics:
            summary[metric + "_p95"] = round(bench["percentile"]([r[metric] for r in rows], .95), 3)
        result["queries"].append(summary)
    (out / "summary.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result), flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=Path("target/release/fastfind"))
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--sizes", type=int, nargs="+", default=[1000, 10000])
    parser.add_argument("--ui", type=Path, default=Path("target/release/fastfind-ui"))
    parser.add_argument("--reuse", action="store_true", help="reuse synthetic libraries created by this script")
    parser.add_argument("--modes", nargs="+", choices=("idle", "refresh", "soak"), default=["idle", "refresh"])
    parser.add_argument("--rounds", type=int, default=21)
    timing = parser.add_mutually_exclusive_group()
    timing.add_argument("--manual-paint", action="store_true", help="drive GPUI CPU painting with a timer, without presenting")
    timing.add_argument("--reply-only", action="store_true", help="measure IPC and preview without waiting for paint callbacks")
    args = parser.parse_args()
    if min(args.sizes) < 1000:
        parser.error("use at least 1000 documents per library")
    if not 2 <= args.rounds <= 100:
        parser.error("rounds must be 2..100")
    cli = args.cli.resolve(strict=True)
    ui = args.ui.resolve(strict=True)
    for size in args.sizes:
        root = args.out.resolve() / str(size)
        if not args.reuse:
            prepare(cli, root, size)
        for mode in args.modes:
            measure(cli, ui, root, mode, 100 if mode == "soak" else args.rounds, args.reply_only, args.manual_paint)


if __name__ == "__main__":
    main()
