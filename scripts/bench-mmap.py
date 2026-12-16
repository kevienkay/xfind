#!/usr/bin/env python3
"""Alternate heap/mmap runs; measure a paused process, never global cache purge.

The Rust example owns a private file copy. Remapping drops process mappings,
not the OS file cache; this experiment does not claim a cold-disk guarantee.
"""
import argparse
import csv
import json
import re
import subprocess
import sys
from pathlib import Path


def physical(pid, prefix):
    rss_kib = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip())
    result = {"rss_bytes": rss_kib * 1024}
    if sys.platform == "darwin":
        proc = subprocess.run(["vmmap", "-summary", str(pid)], capture_output=True, text=True)
        prefix.with_suffix(".vmmap.txt").write_text(proc.stdout + proc.stderr)
        if proc.returncode:
            raise RuntimeError("vmmap failed; see " + str(prefix))
        for label, key in [("Physical footprint:", "footprint_bytes"),
                           ("Physical footprint (peak):", "peak_footprint_bytes")]:
            match = re.search(re.escape(label) + r"\s*([\d.]+)([KMGT])", proc.stdout)
            if not match:
                raise RuntimeError("missing footprint: " + label)
            result[key] = round(float(match[1]) * 1024 ** ("KMGT".index(match[2]) + 1))
    return result


def run(args, mode, round_number):
    name = f"{round_number}-{mode}"
    proc = subprocess.Popen([str(args.binary.resolve()), str(args.snapshot.resolve()),
                             mode, str(args.iterations), "--control"],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, bufsize=1)
    result = {"mode": mode, "round": round_number, "stages": [], "queries": []}
    raw = []
    try:
        for line in proc.stdout:
            raw.append(line)
            fields = line.strip().split("\t")
            if fields[0] == "load_ms":
                result["load_ms"] = float(fields[1])
            elif fields[0] == "stage":
                stage = dict(zip(["phase", "heap_bytes", "peak_heap_bytes", "mapped_bytes"], fields[1:]))
                for key in ["heap_bytes", "peak_heap_bytes", "mapped_bytes"]:
                    stage[key] = int(stage[key])
                stage.update(physical(proc.pid, args.out / f"{name}-{stage['phase']}"))
                result["stages"].append(stage)
                proc.stdin.write("continue\n")
                proc.stdin.flush()
            elif fields[0] == "query":
                row = dict(zip(["phase", "query", "p50_ms", "p95_ms", "max_ms", "digest",
                                "minor_faults", "major_faults"], fields[1:]))
                for key in ["p50_ms", "p95_ms", "max_ms"]:
                    row[key] = float(row[key])
                for key in ["minor_faults", "major_faults"]:
                    row[key] = int(row[key])
                result["queries"].append(row)
        stderr = proc.stderr.read()
        if proc.wait() != 0:
            raise RuntimeError(name + ": " + stderr)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        (args.out / (name + ".tsv")).write_text("".join(raw))
    (args.out / (name + ".json")).write_text(json.dumps(result, indent=2))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/examples/mmap_search"))
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--iterations", type=int, default=100)
    parser.add_argument("--mapped-mode", choices=["private", "mmap"], default="private",
                        help="private is the default daemon's owned backing; mmap is the original raw prototype")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    results = []
    for number in range(1, args.rounds + 1):
        for mode in (["heap", args.mapped_mode] if number % 2 else [args.mapped_mode, "heap"]):
            result = run(args, mode, number)
            results.append(result)
            print(f"{number} {mode}: load {result['load_ms']:.1f} ms", flush=True)
    expected = {}
    for result in results:
        for row in result["queries"]:
            key = row["query"]
            if expected.setdefault(key, row["digest"]) != row["digest"]:
                raise RuntimeError("query results differ: " + key)
    (args.out / "results.json").write_text(json.dumps(results, indent=2))
    print(f"All {len(expected)} query digests agree across all phases and modes.")


if __name__ == "__main__":
    main()
