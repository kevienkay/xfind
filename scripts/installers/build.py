"""Build native FastFind installers. Only --ci-test installs or removes software."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
TARGET = HERE.parents[1] / 'target'
BIN = TARGET / 'release'
# Cargo's cache can restore output directories from previous jobs.
OUT = Path(os.environ.get('RUNNER_TEMP', TARGET)) / 'installers'
PROGRAMS = ('fastfind', 'fastfind-ui')


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def output(*args, **kwargs):
    return subprocess.check_output(args, text=True, encoding='utf-8', **kwargs).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def windows(version):
    iscc = shutil.which('ISCC.exe') or Path(os.environ['ProgramFiles(x86)']) / 'Inno Setup 6' / 'ISCC.exe'
    run(iscc, '/Qp', f'/DAppVersion={version}', f'/DBinDir={BIN}', f'/O{OUT}', HERE / 'fastfind.iss')
    return OUT / f'FastFind-{version}-windows-x64-setup.exe'


def linux(version):
    if output('dpkg', '--print-architecture') != 'amd64':
        raise RuntimeError('expected an amd64 Debian build environment')
    deb = OUT / f'fastfind_{version}_amd64.deb'
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        stage = work / 'debian' / 'fastfind'
        binaries = stage / 'usr/bin'
        binaries.mkdir(parents=True)
        for name in PROGRAMS:
            shutil.copyfile(BIN / name, binaries / name)
            (binaries / name).chmod(0o755)
        desktop = stage / 'usr/share/applications/fastfind.desktop'
        desktop.parent.mkdir(parents=True)
        shutil.copyfile(HERE / desktop.name, desktop)
        run('desktop-file-validate', desktop)

        # Resolve ELF dependencies on the runner that built both programs.
        # The desktop also uses xdg-open and dynamically loaded GUI libraries.
        (work / 'debian/control').write_text(
            'Source: fastfind\n\nPackage: fastfind\nArchitecture: amd64\n', encoding='utf-8')
        deps = output('dpkg-shlibdeps', '-O', *(binaries / name for name in PROGRAMS), cwd=work)
        if not deps.startswith('shlibs:Depends='):
            raise RuntimeError(f'cannot determine package dependencies: {deps}')
        depends = deps.split('=', 1)[1].split(', ')
        for name in ('xdg-utils', 'libvulkan1', 'libxkbcommon-x11-0', 'libwayland-client0'):
            if not any(item.split()[0] == name for item in depends):
                depends.append(name)
        control = stage / 'DEBIAN/control'
        control.parent.mkdir()
        control.write_text(
            f'Package: fastfind\nVersion: {version}\nArchitecture: amd64\n'
            'Section: utils\nPriority: optional\n'
            'Maintainer: FastFind <kevienkay@users.noreply.github.com>\n'
            'Homepage: https://github.com/kevienkay/xfind\n'
            f'Depends: {", ".join(depends)}\n'
            'Description: Local file and document search with desktop and CLI interfaces\n',
            encoding='utf-8')
        run('dpkg-deb', '--root-owner-group', '--build', stage, deb)
    return deb


def verify_install(package, version):
    """Exercise the actual installer on a disposable GitHub-hosted runner."""
    if os.environ.get('RUNNER_ENVIRONMENT') != 'github-hosted':
        raise RuntimeError('--ci-test requires a GitHub-hosted runner')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        if os.name == 'nt':
            dest = work / 'FastFind Test'
            shortcut = Path(os.environ['APPDATA']) / 'Microsoft/Windows/Start Menu/Programs/FastFind.lnk'
            silent = ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART']
            install = [package, *silent, f'/DIR={dest}']
            uninstall = [dest / 'unins000.exe', *silent]
        else:
            dest = Path('/usr/bin')
            shortcut = Path('/usr/share/applications/fastfind.desktop')
            install = ['sudo', 'dpkg', '--install', package]
            uninstall = ['sudo', 'dpkg', '--purge', 'fastfind']

        cli, ui = [dest / (name + ('.exe' if os.name == 'nt' else '')) for name in PROGRAMS]
        files = [cli, ui, shortcut]
        if any(path.exists() for path in files):
            raise RuntimeError('refusing to replace an existing FastFind installation')
        run(*install, timeout=120)
        try:
            for program in (cli, ui):
                if digest(program) != digest(BIN / program.name):
                    raise RuntimeError(f'installed file differs from build: {program}')
            if not shortcut.is_file():
                raise RuntimeError(f'missing application launcher: {shortcut}')
            if output(cli, '--version') != f'fastfind {version}' or 'fastfind-ui' not in output(ui, '--help'):
                raise RuntimeError('installed executables failed version/help checks')
            root, db = work / 'fixture', work / 'private db'
            root.mkdir()
            (root / 'installer-check.txt').write_text('FastFind', encoding='utf-8')
            run(cli, 'index', root, '--db', db)
            if 'installer-check.txt' not in output(cli, 'search', 'installer-check', '--no-daemon', '--db', db):
                raise RuntimeError('installed CLI could not find the indexed file')
        finally:
            run(*uninstall, timeout=120)
        if any(path.exists() for path in files) or not list(db.rglob('snapshot.bin')):
            raise RuntimeError('uninstall left program files or removed user data')
        print('Verified installation, launcher, both binaries, offline search and uninstall')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ci-test', action='store_true', help='install and uninstall on a disposable runner')
    args = parser.parse_args()
    if sys.platform not in ('win32', 'linux') or platform.machine().lower() not in ('amd64', 'x86_64'):
        parser.error('build on Windows x64 or Ubuntu amd64')
    cli = BIN / ('fastfind.exe' if os.name == 'nt' else 'fastfind')
    version = output(cli, '--version').removeprefix('fastfind ')
    if not re.fullmatch(r'\d+\.\d+\.\d+(?:-[\w.-]+)?', version):
        raise RuntimeError(f'unexpected FastFind version: {version}')
    OUT.mkdir(parents=True, exist_ok=True)
    package = windows(version) if os.name == 'nt' else linux(version)
    if args.ci_test:
        verify_install(package, version)
    checksum = f'{digest(package)}  {package.name}\n'
    (OUT / 'SHA256SUMS').write_bytes(checksum.encode('ascii'))
    print(checksum, end='')


if __name__ == '__main__':
    main()
