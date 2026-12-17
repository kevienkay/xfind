#!/usr/bin/env python3
"""Native UI/IPC timings and process memory on a frozen private index.

Requires a graphical session. Uses the UI's public single-instance handoff to
warm an optional old binary; no system keystrokes or user database are touched.
"""
import argparse, csv, ctypes, ctypes.util, json, math, os, pathlib, plistlib, re, shutil, statistics, subprocess, sys, time
# Kept in sync with CASES in apps/ui/src/probe.rs: (query, mode, typed).
CASES = [
    ('chrome', 'filename', False),
    ('a', 'filename', False),
    ('ab', 'filename', False),
    ('co', 'filename', False),
    ('report', 'filename', False),
    ('path:project', 'filename', False),
    ('size:>1MB', 'filename', False),
    ('chrome', 'fulltext', False),
    ('report', 'fulltext', False),
    ('chrome', 'filename', True),
]
# Filename queries the baseline warm-up can send through `--query`; the old
# binary knows neither fulltext nor the typed case.
QUERIES = [query for query, mode, typed in CASES if mode == 'filename' and not typed]

class _ProcTaskInfo(ctypes.Structure):
    _fields_ = [
        ('virtual_size', ctypes.c_uint64), ('resident_size', ctypes.c_uint64),
        ('total_user', ctypes.c_uint64), ('total_system', ctypes.c_uint64),
        ('threads_user', ctypes.c_uint64), ('threads_system', ctypes.c_uint64),
        ('policy', ctypes.c_int32), ('faults', ctypes.c_int32),
        ('pageins', ctypes.c_int32), ('cow_faults', ctypes.c_int32),
        ('messages_sent', ctypes.c_int32), ('messages_received', ctypes.c_int32),
        ('syscalls_mach', ctypes.c_int32), ('syscalls_unix', ctypes.c_int32),
        ('csw', ctypes.c_int32), ('threadnum', ctypes.c_int32),
        ('numrunning', ctypes.c_int32), ('priority', ctypes.c_int32),
    ]

def resident_bytes(pid):
    # `ps` is not always reachable from a sandboxed shell; libproc answers the
    # same resident_size for a process this user owns.
    if sys.platform == 'darwin':
        try:
            lib = ctypes.CDLL(ctypes.util.find_library('proc'))
            lib.proc_pidinfo.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int]
            lib.proc_pidinfo.restype = ctypes.c_int
            info = _ProcTaskInfo()
            size = ctypes.sizeof(info)
            if lib.proc_pidinfo(pid, 4, 0, ctypes.byref(info), size) == size:  # PROC_PIDTASKINFO
                return info.resident_size
        except OSError:
            pass
    return int(subprocess.check_output(['ps', '-o', 'rss=', '-p', str(pid)], text=True).strip()) * 1024

def memory(pid):
    result = {'rss_bytes': resident_bytes(pid)}
    if sys.platform == 'darwin':
        output = subprocess.check_output(['vmmap', '-summary', str(pid)], text=True, stderr=subprocess.STDOUT)
        for label, key in [('Physical footprint', 'footprint_bytes'), ('Physical footprint \\(peak\\)', 'peak_footprint_bytes')]:
            match = re.search(label + r':\s*([\d.]+)([KMGT])', output)
            if match: result[key] = int(float(match[1]) * 1024 ** ('KMGT'.index(match[2]) + 1))
    return result

def stop(proc):
    if proc and proc.poll() is None:
        proc.terminate()
        try: proc.wait(timeout=8)
        except subprocess.TimeoutExpired: proc.kill(); proc.wait()

def samples(path):
    result = []
    if path.exists():
        for line in path.read_text().splitlines():
            try: result.append(json.loads(line))
            except json.JSONDecodeError: pass
    return result

def percentile(values, p):
    return sorted(values)[max(0, math.ceil(len(values) * p) - 1)]

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--snapshot', required=True, type=pathlib.Path)
    parser.add_argument('--ui', default='target/release/fastfind-ui', type=pathlib.Path)
    parser.add_argument('--baseline-ui', type=pathlib.Path)
    parser.add_argument('--service', default='target/release/examples/ui_baseline_service', type=pathlib.Path)
    parser.add_argument('--content-dir', type=pathlib.Path, help='content-index directory opened read-only by the service, enabling the fulltext cases')
    parser.add_argument('--rounds', type=int, default=21)
    parser.add_argument('--memory-checkpoints', action='store_true', help='sample memory every 20 rounds; do not use those timings as a latency benchmark')
    parser.add_argument('--control', action='store_true', help='pause before baseline memory sampling for native activation/inspection')
    parser.add_argument('--out', required=True, type=pathlib.Path)
    args = parser.parse_args()
    if not 2 <= args.rounds <= 100: parser.error('rounds must be 2..100 (round 0 warms caches)')
    args.out.mkdir(parents=True, exist_ok=False)
    db = args.out.resolve() / 'db'
    log = args.out / 'samples.jsonl'
    base_env = os.environ.copy()
    base_env.pop('FASTFIND_UI_BENCH_ROUNDS', None); base_env.pop('FASTFIND_UI_METRICS', None)
    service = ui = None
    result = {'rounds': args.rounds, 'cases': [{'query': q, 'mode': m, 'typed': t} for q, m, t in CASES], 'snapshot_bytes': args.snapshot.stat().st_size, 'memory': {}}
    def launch(binary, env, label):
        if sys.platform == 'darwin':
            contents = args.out.resolve() / (label + '.app') / 'Contents'
            (contents / 'MacOS').mkdir(parents=True)
            shutil.copy2(binary, contents / 'MacOS' / 'fastfind-ui')
            (contents / 'Info.plist').write_bytes(plistlib.dumps({'CFBundleExecutable': 'fastfind-ui', 'CFBundleIdentifier': f'dev.fastfind.benchmark.{label}', 'CFBundleName': 'FastFind Benchmark', 'CFBundlePackageType': 'APPL', 'NSHighResolutionCapable': True, 'LSUIElement': True}))
            binary = contents / 'MacOS' / 'fastfind-ui'
        return subprocess.Popen([str(binary.resolve()), '--db', str(db), '--query', 'chrome', '--hotkey', 'ctrl+alt+shift+f11'], env=env, stdout=(args.out / (label + '.log')).open('w'), stderr=subprocess.STDOUT)
    try:
        service_cmd = [str(args.service.resolve()), str(args.snapshot.resolve()), str(db)]
        if args.content_dir: service_cmd.append(str(args.content_dir.resolve()))
        service = subprocess.Popen(service_cmd, stdout=(args.out / 'service.log').open('w'), stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 60
        while 'UI baseline ready' not in (args.out / 'service.log').read_text():
            if service.poll() is not None: raise RuntimeError('service failed; inspect service.log')
            if time.monotonic() > deadline: raise TimeoutError('service startup')
            time.sleep(.05)
        time.sleep(.2) # allow the ready process to bind its endpoint
        if args.baseline_ui:
            ui = launch(args.baseline_ui, base_env, 'baseline-ui')
            time.sleep(2)
            for _ in range(args.rounds):
                for query in QUERIES:
                    subprocess.run([str(args.baseline_ui.resolve()), '--db', str(db), '--query', query], env=base_env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
                    time.sleep(.15)
            if args.control:
                print('BASELINE_WARM: activate and inspect baseline-ui.app, then press Enter', flush=True)
                input()
                for _ in range(3):
                    for query in QUERIES:
                        subprocess.run([str(args.baseline_ui.resolve()), '--db', str(db), '--query', query], env=base_env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
                        time.sleep(.15)
            result['memory']['baseline_ui_warm'] = memory(ui.pid)
            stop(ui); ui = None
            (args.out / 'baseline-memory.json').write_text(json.dumps(result['memory'], indent=2) + '\n')
            time.sleep(.2)
        env = base_env | {'FASTFIND_UI_BENCH_ROUNDS': str(args.rounds), 'FASTFIND_UI_METRICS': str(log.resolve())}
        ui = launch(args.ui, env, 'ui')
        print('UI_RUNNING: native window can be inspected; warm-up round 0 is excluded', flush=True)
        deadline = time.monotonic() + (600 if args.memory_checkpoints else 180)
        expected = args.rounds * len(CASES)
        checkpoints = [20, 40, 60, 80, 100] if args.memory_checkpoints else []
        while True:
            records = [s for s in samples(log) if s.get('probe_case') is not None]
            if checkpoints and len(records) >= checkpoints[0] * len(CASES):
                milestone = checkpoints.pop(0)
                result['memory'][f'after_{milestone * len(CASES)}_queries'] = memory(ui.pid)
            if len(records) >= expected: break
            if ui.poll() is not None: raise RuntimeError('UI exited; inspect ui.log')
            if time.monotonic() > deadline: raise TimeoutError(f'only {len(records)}/{expected} post-render samples')
            time.sleep(.05)
        result['memory']['ui_warm'] = memory(ui.pid)
        result['memory']['daemon_warm'] = memory(service.pid)
        time.sleep(2)
        result['memory']['ui_after_idle'] = memory(ui.pid)
        warm = [s for s in records if s['probe_round'] > 0]
        summary = []
        for case, (query, mode, typed) in enumerate(CASES):
            rows = [s for s in warm if s['probe_case'] == case]
            entry = {'case': case, 'query': query, 'mode': mode, 'typed': typed, 'samples': len(rows), 'rows_min': min(s['rows'] for s in rows)}
            for key in ['queue_ms', 'ipc_ms', 'engine_ms', 'input_to_reply_ms', 'reply_to_frame_ms', 'input_to_frame_ms', 'reply_to_paint_ms', 'input_to_paint_ms']:
                values = [s[key] for s in rows]
                entry[key + '_p50'] = statistics.median(values)
                entry[key + '_p95'] = percentile(values, .95)
            summary.append(entry)
        result['summary'] = summary
        (args.out / 'results.json').write_text(json.dumps(result, indent=2) + '\n')
        with (args.out / 'queries.csv').open('w', newline='') as file:
            writer = csv.DictWriter(file, fieldnames=list(summary[0]), lineterminator='\n')
            writer.writeheader(); writer.writerows(summary)
        print(json.dumps(result, indent=2), flush=True)
    finally:
        stop(ui); stop(service)
if __name__ == '__main__': main()
