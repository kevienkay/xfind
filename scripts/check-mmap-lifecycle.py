#!/usr/bin/env python3
"""Inspect a paused mmap_lifecycle soak; macOS vmmap confirms mappings vanish."""
import argparse
import json
import subprocess
import sys
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cycles", type=int, default=100)
    parser.add_argument("--binary", type=Path, default=Path("target/release/examples/mmap_lifecycle"))
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--fd-pressure", action="store_true")
    parser.add_argument("--private-backing", action="store_true")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    command = [str(args.binary.resolve()), str(args.snapshot.resolve()), str(args.cycles), "--control"]
    if args.fd_pressure:
        command.append("--fd-pressure")
    if args.private_backing:
        command.append("--private-backing")
    proc = subprocess.Popen(command, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)
    stages, cycles, raw = [], [], []
    result = None
    try:
        for line in proc.stdout:
            raw.append(line)
            fields = line.strip().split("\t")
            if fields[0] == "stage":
                phase, heap, descriptors, mapped = fields[1:]
                record = dict(phase=phase, heap_bytes=int(heap), descriptors=int(descriptors), mapped_bytes=int(mapped))
                record["rss_bytes"] = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(proc.pid)], text=True).strip()) * 1024
                if sys.platform == "darwin":
                    dump = subprocess.check_output(["vmmap", "-w", str(proc.pid)], text=True, stderr=subprocess.STDOUT)
                    (args.out / f"{phase}.vmmap.txt").write_text(dump)
                    record["snapshot_regions"] = sum("ff-mmap-soak-" in row for row in dump.splitlines())
                    assert (record["snapshot_regions"] > 0) == (phase == "mapped"), record
                stages.append(record)
                proc.stdin.write("continue\n")
                proc.stdin.flush()
            elif fields[0] == "result":
                result = dict(cycles=int(fields[1]), min_heap_after_drop=int(fields[2]),
                              max_heap_after_drop=int(fields[3]), verified_queries=int(fields[4]))
            elif fields[0].isdigit():
                cycles.append(dict(cycle=int(fields[0]), heap_after_drop=int(fields[1]), descriptors=int(fields[2])))
                if (int(fields[0]) + 1) % 10 == 0:
                    print(f"{int(fields[0]) + 1} cycles completed", flush=True)
        stderr = proc.stderr.read()
        if proc.wait() != 0:
            raise RuntimeError(stderr)
        assert result is not None and result["cycles"] == args.cycles
        print(json.dumps(result), flush=True)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        (args.out / "lifecycle.tsv").write_text("".join(raw))
        (args.out / "lifecycle.json").write_text(json.dumps(dict(stages=stages, cycles=cycles, result=result), indent=2))


if __name__ == "__main__":
    main()
