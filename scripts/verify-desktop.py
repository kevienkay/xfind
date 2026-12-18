#!/usr/bin/env python3
"""Verify a portable desktop build in a private home and database.

Python 3.9+, standard library only. --ui-smoke needs a graphical session.
Never registers login items or opens user files. Reports are not performance
benchmarks, and a portable directory round-trip is not an installer test.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time
import traceback
import zipfile


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def stop(process):
    if process is not None:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=10)
        else:
            process.wait()


class Acceptance:
    def __init__(self, args):
        self.args = args
        self.out = args.out.resolve()
        self.out.mkdir(parents=True, exist_ok=False)
        self.logs = self.out / 'logs'
        self.logs.mkdir()
        self.work = self.out / 'work'
        self.home = self.work / 'home'
        self.home.mkdir(parents=True)
        self.root = self.home / 'Documents' / 'project spaces'
        self.root.mkdir(parents=True)
        self.db = self.home / '.fastfind'
        self.install = self.work / 'installed app'
        self.suffix = '.exe' if os.name == 'nt' else ''
        self.cli = self.install / ('fastfind' + self.suffix)
        self.ui = self.install / ('fastfind-ui' + self.suffix)
        self.daemon = self.window = None
        self.count = 0
        self.report = {
            'platform': platform.platform(), 'machine': platform.machine(),
            'commit': os.environ.get('GITHUB_SHA'), 'checks': [],
            'ui_smoke_requested': args.ui_smoke, 'passed': False,
            'not_covered': ['installer integration', 'cross-version migration',
                            'login registration', 'tray interaction', 'physical IME',
                            'real monitors and DPI', 'native GPU performance',
                            'Wayland portal and compositor behavior'],
        }
        self.env = os.environ.copy()
        for name in ['FASTFIND_DB', 'FASTFIND_CONFIG', 'FASTFIND_UI_METRICS',
                     'FASTFIND_UI_BENCH_ROUNDS']:
            self.env.pop(name, None)
        self.env.update(HOME=str(self.home), USERPROFILE=str(self.home),
                        XDG_CONFIG_HOME=str(self.home / '.config'),
                        APPDATA=str(self.home / 'AppData' / 'Roaming'),
                        LOCALAPPDATA=str(self.home / 'AppData' / 'Local'))

    def check(self, name):
        self.report['checks'].append(name)
        print('ok  ' + name, flush=True)

    def run(self, *args, binary=None, timeout=30, env=None):
        command = [str(binary or self.cli), *map(str, args)]
        self.count += 1
        result = subprocess.run(command, env=env or self.env, capture_output=True,
                                encoding='utf-8', errors='replace', timeout=timeout)
        log = self.logs / ('command-%03d.log' % self.count)
        log.write_text(json.dumps(command, ensure_ascii=False) + '\n' + result.stdout
                       + '\nSTDERR\n' + result.stderr, encoding='utf-8')
        if result.returncode:
            raise RuntimeError('command failed (%s): %s\n%s' %
                               (result.returncode, command, result.stderr[-3000:]))
        return result.stdout

    def query(self, text, *options):
        return json.loads(self.run('search', text, '--db', self.db, '--json',
                                   '--limit', '100', *options))

    def wait(self, predicate, label, seconds=30):
        deadline = time.monotonic() + seconds
        last = None
        while time.monotonic() < deadline:
            try:
                if predicate():
                    return
            except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
                last = error
            time.sleep(.15)
        raise TimeoutError('%s: %s' % (label, last or 'condition never became true'))

    def unpack(self):
        self.install.mkdir()
        with zipfile.ZipFile(self.archive) as archive:
            archive.extractall(self.install)
        for name, expected in self.manifest['files'].items():
            path = self.install / name
            if digest(path) != expected:
                raise RuntimeError('archive checksum mismatch: ' + name)
        for name in ['fastfind', 'fastfind-ui']:
            (self.install / (name + self.suffix)).chmod(0o755)

    def package(self):
        source = self.args.bin_dir.resolve()
        version = self.run('--version', binary=source / ('fastfind' + self.suffix)).strip()
        self.report['version'] = version
        stage = self.work / 'package'
        stage.mkdir()
        for name in ['fastfind', 'fastfind-ui']:
            shutil.copy2(source / (name + self.suffix), stage / (name + self.suffix))
        scripts = stage / 'scripts'
        scripts.mkdir()
        for name in ['verify-desktop.py', 'verify-linux-desktop.sh', 'verify-windows-desktop.ps1']:
            shutil.copy2(Path(__file__).parent / name, scripts / name)
        (stage / 'README.txt').write_text(
            'FastFind portable desktop build\n\nKeep fastfind and fastfind-ui together.\n'
            'Run fastfind-ui to open the app. No installer or login entry is included.\n'
            'Verify on Windows: python scripts/verify-desktop.py --bin-dir . --out ../check\n'
            'Verify a graphical session: add --ui-smoke\n'
            'Linux: the binary requires compatible system GUI libraries and Vulkan.\n'
            'The same-version replacement check does not prove cross-version migration.\n',
            encoding='utf-8')
        self.manifest = {'version': version, 'commit': self.report['commit'],
                         'system': sys.platform, 'machine': platform.machine(), 'files': {}}
        for path in sorted(stage.rglob('*')):
            if path.is_file():
                self.manifest['files'][path.relative_to(stage).as_posix()] = digest(path)
        (stage / 'manifest.json').write_text(json.dumps(self.manifest, indent=2) + '\n',
                                            encoding='utf-8')
        label = version.replace(' ', '-') + '-' + sys.platform + '-' + platform.machine()
        self.archive = self.out / (label + '.zip')
        with zipfile.ZipFile(self.archive, 'w', zipfile.ZIP_DEFLATED) as archive:
            for path in sorted(stage.rglob('*')):
                if path.is_file():
                    archive.write(path, path.relative_to(stage).as_posix())
        (self.out / 'SHA256SUMS').write_text(digest(self.archive) + '  ' + self.archive.name + '\n')
        self.unpack()
        if self.run('--version').strip() != version:
            raise RuntimeError('packaged CLI version changed')
        if 'fastfind-ui' not in self.run('--help', binary=self.ui):
            raise RuntimeError('packaged UI help is missing')
        self.check('portable ZIP round-trip, file hashes and both executables')

    def first_index(self):
        for i in range(24):
            (self.root / ('chrome-report-%02d.txt' % i)).write_text(
                'Quarterly report: chrome and a quick brown fox.\n', encoding='utf-8')
        (self.root / '报告 空格-é.txt').write_text('A unicode filename and report.\n', encoding='utf-8')
        (self.root / 'report.bin').write_bytes(b'not a text file\0')
        self.run('index', self.root, '--db', self.db)
        self.run('content', self.root, '--db', self.db, '--yes')
        self.run('verify', '--db', self.db)
        self.expected = {p.name for p in self.root.glob('*') if 'report' in p.name}
        plain = self.query('report', '--no-daemon')
        if {r['name'] for r in plain['results']} != self.expected:
            raise RuntimeError('filename search did not return the complete fixture')
        filtered = self.query('report', '--filter', 'ext:txt', '--no-daemon')
        if len(filtered['results']) != 24 or any(r['name'].endswith('.bin') for r in filtered['results']):
            raise RuntimeError('structured filter did not constrain results')
        if len(self.query('fox', '--mode', 'fulltext', '--no-daemon')['results']) != 24:
            raise RuntimeError('content index did not return all text fixtures')
        if self.query('报告', '--no-daemon')['results'][0]['name'] != '报告 空格-é.txt':
            raise RuntimeError('Unicode filename was lost')
        self.check('first index, filename/content search, filters and Unicode paths')

    def start_daemon(self):
        log = (self.logs / ('daemon-%d.log' % self.count)).open('w', encoding='utf-8')
        try:
            self.daemon = subprocess.Popen(
                [str(self.cli), 'serve', str(self.root), '--db', str(self.db),
                 '--idle-exit', '90', '--save-interval', '1', '--content-interval', '0'],
                env=self.env, stdout=log, stderr=subprocess.STDOUT)
        finally:
            log.close()
        def ready():
            if self.daemon.poll() is not None:
                raise RuntimeError('daemon exited before accepting a query')
            response = self.query('report')
            return response['load_us'] is None and {r['name'] for r in response['results']} == self.expected
        self.wait(ready, 'packaged daemon IPC readiness')

    def ui_smoke(self):
        metrics = self.logs / 'ui-samples.jsonl'
        env = dict(self.env, FASTFIND_UI_METRICS=str(metrics), FASTFIND_UI_BENCH_ROUNDS='1')
        log = (self.logs / 'ui.log').open('w', encoding='utf-8')
        try:
            self.window = subprocess.Popen(
                [str(self.ui), '--db', str(self.db), '--query', 'report',
                 '--hotkey', 'ctrl+alt+shift+f12'], env=env, stdout=log, stderr=subprocess.STDOUT)
        finally:
            log.close()
        def records():
            rows = []
            if metrics.exists():
                for line in metrics.read_text(encoding='utf-8').splitlines():
                    try:
                        rows.append(json.loads(line))
                    except json.JSONDecodeError:
                        pass  # The nonblocking logger may still be writing the final line.
            return rows
        def rendered():
            if self.window.poll() is not None:
                raise RuntimeError('UI exited before rendering its probe cases')
            tagged = {r['probe_case']: r for r in records() if r.get('probe_case') is not None}
            return len(tagged) == 10 and tagged[0]['rows'] >= 24 and tagged[7]['rows'] >= 24
        self.wait(rendered, 'native UI paint samples for all ten probe cases', seconds=75)
        previous = max(r['revision'] for r in records())
        self.run('--db', self.db, '--query', '报告', binary=self.ui)
        self.wait(lambda: any(r['revision'] > previous and r['rows'] == 1 for r in records()),
                  'single-instance handoff painted the Unicode query')
        self.report['ui_samples'] = len(records())
        self.check('native GUI renders filename/content results and paints a single-instance handoff')
        stop(self.window)
        self.window = None

    def lifecycle(self):
        self.start_daemon()
        self.check('packaged daemon responds through IPC (no offline fallback)')
        (self.root / 'fresh-live.txt').write_text('new file while serving\n', encoding='utf-8')
        self.wait(lambda: any(r['name'] == 'fresh-live.txt' for r in self.query('fresh-live')['results']),
                  'live filesystem update')
        self.check('daemon observes a newly created file without reindexing')
        if self.args.ui_smoke:
            self.ui_smoke()
        stop(self.daemon)
        self.daemon = None
        self.run('config', 'theme', 'dark', '--db', self.db)
        self.run('config', 'language', 'en', '--db', self.db)
        self.run('config', 'exclude', self.home / 'ignored', '--db', self.db)
        paths = [self.db / 'config', *self.db.rglob('snapshot.bin')]
        if len(paths) < 2:
            raise RuntimeError('no persisted snapshot')
        before = {str(p): digest(p) for p in paths}
        shutil.rmtree(self.install)
        self.unpack()
        if before != {str(p): digest(p) for p in paths}:
            raise RuntimeError('replacing binaries modified settings or snapshots')
        config = self.run('config', '--db', self.db)
        if 'theme = dark' not in config or 'language = en' not in config or 'ignored' not in config:
            raise RuntimeError('saved settings were not preserved')
        self.run('verify', '--db', self.db)
        self.start_daemon()
        if len(self.query('fox', '--mode', 'fulltext')['results']) != 24:
            raise RuntimeError('content index was lost after binary replacement')
        stop(self.daemon)
        self.daemon = None
        self.check('same-version binary replacement preserves config, snapshots and searchable content')
        shutil.rmtree(self.work)
        if self.work.exists():
            raise RuntimeError('private installation was not removed')
        self.check('portable removal leaves no private install or data directory')

    def execute(self):
        try:
            self.package()
            self.first_index()
            self.lifecycle()
            self.report['passed'] = True
        except Exception:
            self.report['error'] = traceback.format_exc()
            print(self.report['error'], file=sys.stderr)
        finally:
            stop(self.window)
            stop(self.daemon)
            (self.out / 'report.json').write_text(json.dumps(self.report, indent=2) + '\n', encoding='utf-8')
            lines = ['# Desktop portable acceptance', '',
                     'Result: ' + ('PASS' if self.report['passed'] else 'FAIL'), '',
                     *['- PASS: ' + name for name in self.report['checks']], '',
                     'Not covered: ' + ', '.join(self.report['not_covered']) + '.']
            (self.out / 'report.md').write_text('\n'.join(lines) + '\n', encoding='utf-8')
        return 0 if self.report['passed'] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, default=Path('target/release'))
    parser.add_argument('--out', type=Path, required=True, help='new directory for package, logs and report')
    parser.add_argument('--ui-smoke', action='store_true', help='requires a graphical session; not a performance benchmark')
    args = parser.parse_args()
    return Acceptance(args).execute()


if __name__ == '__main__':
    sys.exit(main())
