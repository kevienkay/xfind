#!/usr/bin/env python3
"""Headless daemon/IPC timings and memory on a frozen private index.

Starts target/release/examples/ui_baseline_service on a private database — the
same frozen read-only service the UI benchmark uses — talks to it over the
daemon's newline-JSON socket with the requests the window sends, and records
round-trip latency, engine time and the daemon's own memory. No window and no
graphical session are needed; the typed-input and UI-memory measurements stay
in scripts/bench-ui.py.
"""
import argparse, csv, ctypes, ctypes.util, json, math, os, pathlib, re, socket, statistics, subprocess, sys, time

# Kept in sync with the filename and fulltext rows of CASES in
# apps/ui/src/probe.rs: (query, mode).
CASES = [
    ('chrome', 'filename'),
    ('a', 'filename'),
    ('ab', 'filename'),
    ('co', 'filename'),
    ('report', 'filename'),
    ('path:project', 'filename'),
    ('size:>1MB', 'filename'),
    ('chrome', 'fulltext'),
    ('report', 'fulltext'),
]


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


def endpoint(db):
    h = 0xcbf29ce484222325
    for byte in os.path.realpath(db).encode():
        h ^= byte
        h = (h * 0x100000001b3) & 0xFFFFFFFFFFFFFFFF
    return f'/tmp/fastfind-{h:016x}.sock'


def stop(proc):
    if proc and proc.poll() is None:
        proc.terminate()
        try: proc.wait(timeout=8)
        except subprocess.TimeoutExpired: proc.kill(); proc.wait()


def percentile(values, p):
    return sorted(values)[max(0, math.ceil(len(values) * p) - 1)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--snapshot', required=True, type=pathlib.Path)
    parser.add_argument('--service', default='target/release/examples/ui_baseline_service', type=pathlib.Path)
    parser.add_argument('--content-dir', type=pathlib.Path, help='content-index directory opened read-only by the service, enabling the fulltext cases')
    parser.add_argument('--rounds', type=int, default=51, help='round 0 warms caches and is excluded')
    parser.add_argument('--limit', type=int, default=200, help='page size the window asks for')
    parser.add_argument('--out', required=True, type=pathlib.Path)
    args = parser.parse_args()
    if args.rounds < 2: parser.error('rounds must be at least 2')
    args.out.mkdir(parents=True, exist_ok=False)
    db = args.out.resolve() / 'db'
    service = None
    try:
        cmd = [str(args.service.resolve()), str(args.snapshot.resolve()), str(db)]
        if args.content_dir: cmd.append(str(args.content_dir.resolve()))
        service = subprocess.Popen(cmd, stdout=(args.out / 'service.log').open('w'), stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 60
        while 'UI baseline ready' not in (args.out / 'service.log').read_text():
            if service.poll() is not None: raise RuntimeError('service failed; inspect service.log')
            if time.monotonic() > deadline: raise TimeoutError('service startup')
            time.sleep(.05)
        sock_path = endpoint(db)
        conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        deadline = time.monotonic() + 10
        while True:
            try:
                conn.connect(sock_path); break
            except OSError:
                if time.monotonic() > deadline: raise
                time.sleep(.05)
        reader = conn.makefile('r', encoding='utf-8')
        result = {
            'rounds': args.rounds,
            'cases': [{'query': q, 'mode': m} for q, m in CASES],
            'snapshot_bytes': args.snapshot.stat().st_size,
            'limit': args.limit,
            'memory': {},
        }
        samples = []
        for round_number in range(args.rounds):
            for case, (query, mode) in enumerate(CASES):
                req = {
                    'query': query, 'mode': mode, 'limit': args.limit, 'offset': 0,
                    'filters': [], 'snippets': mode == 'fulltext',
                }
                started = time.perf_counter()
                conn.sendall((json.dumps(req) + '\n').encode())
                line = reader.readline()
                elapsed_ms = (time.perf_counter() - started) * 1000
                if not line: raise RuntimeError('daemon closed the connection')
                reply = json.loads(line)
                if not reply.get('ok'): raise RuntimeError(f'query failed: {reply.get("error")}')
                response = reply['response']
                samples.append({
                    'round': round_number, 'case': case, 'rows': len(response['results']),
                    'candidates': response['candidates'], 'unranked': response['unranked'],
                    'ipc_ms': elapsed_ms, 'engine_ms': response['took_ms'],
                    'warnings': len(response.get('warnings', [])),
                })
        result['nodes'] = reply['nodes']
        result['memory']['daemon_warm'] = memory(service.pid)
        time.sleep(2)
        result['memory']['daemon_after_idle'] = memory(service.pid)
        warm = [s for s in samples if s['round'] > 0]
        summary = []
        for case, (query, mode) in enumerate(CASES):
            rows = [s for s in warm if s['case'] == case]
            entry = {
                'case': case, 'query': query, 'mode': mode, 'samples': len(rows),
                'rows_min': min(s['rows'] for s in rows),
                'candidates_min': min(s['candidates'] for s in rows),
                'unranked': all(s['unranked'] for s in rows),
            }
            for key in ['ipc_ms', 'engine_ms']:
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
        stop(service)


if __name__ == '__main__':
    main()
