"""Build WingFind packages. Use --ci-test to verify installation and removal."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
BRANDING = HERE.parents[1] / 'assets/branding'
LINUX_ICON = Path('usr/share/icons/hicolor/128x128/apps/wingfind.png')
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
    return OUT / f'WingFind-{version}-windows-x64-setup.exe'


def linux(version):
    if output('dpkg', '--print-architecture') != 'amd64':
        raise RuntimeError('expected an amd64 Debian build environment')
    deb = OUT / f'wingfind_{version}_amd64.deb'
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
        icon = stage / LINUX_ICON
        icon.parent.mkdir(parents=True)
        shutil.copyfile(BRANDING / icon.name, icon)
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
            'Maintainer: WingFind <kevienkay@users.noreply.github.com>\n'
            'Homepage: https://github.com/kevienkay/xfind\n'
            f'Depends: {", ".join(depends)}\n'
            'Description: WingFind local file and document search with desktop and CLI interfaces\n',
            encoding='utf-8')
        run('dpkg-deb', '--root-owner-group', '--build', stage, deb)
    return deb


def macos(version):
    dmg = OUT / f'WingFind-{version}-macos-arm64.dmg'
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        env = dict(os.environ, FASTFIND_BUNDLE_OUT=str(stage))
        run(HERE.parent / 'bundle.sh', '--no-build', '--no-zip', env=env)
        (stage / 'Applications').symlink_to('/Applications', target_is_directory=True)
        run('hdiutil', 'create', '-ov', '-volname', 'WingFind', '-format', 'UDZO',
            '-srcfolder', stage, dmg)
    return dmg


def verify_binaries_and_search(cli, ui, version, work):
    if output(cli, '--version') != f'fastfind {version}' or 'fastfind-ui' not in output(ui, '--help'):
        raise RuntimeError('installed executables failed version/help checks')
    root, db = work / 'fixture', work / 'private db'
    root.mkdir()
    (root / 'installer-check.txt').write_text('WingFind', encoding='utf-8')
    env = os.environ.copy()
    env.pop('FASTFIND_CONFIG', None)
    run(cli, 'index', root, '--db', db, env=env)
    if 'installer-check.txt' not in output(cli, 'search', 'installer-check', '--no-daemon', '--db', db, env=env):
        raise RuntimeError('installed CLI could not find the indexed file')
    return db


def verify_macos(dmg, version):
    """Mount the image and exercise drag installation in a private directory."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        mount = work / 'volume'
        mount.mkdir()
        installed = work / 'Applications' / 'WingFind.app'
        installed.parent.mkdir()
        contents = installed / 'Contents'
        cli, ui = [contents / 'MacOS' / name for name in PROGRAMS]
        run('hdiutil', 'attach', '-readonly', '-nobrowse', '-mountpoint', mount, dmg)
        try:
            if (mount / 'Applications').readlink() != Path('/Applications'):
                raise RuntimeError('missing Applications shortcut on disk image')
            run('ditto', mount / installed.name, installed)
            for program in (cli, ui):
                mounted = mount / installed.name / program.relative_to(installed)
                if digest(program) != digest(mounted):
                    raise RuntimeError(f'installed file differs from disk image: {program}')
        finally:
            run('hdiutil', 'detach', mount)
        run('codesign', '--verify', '--deep', '--strict', installed)
        with (contents / 'Info.plist').open('rb') as file:
            plist = plistlib.load(file)
        if plist.get('CFBundleShortVersionString') != version or plist.get('CFBundleExecutable') != 'fastfind-ui':
            raise RuntimeError('installed app has the wrong version or entry point')
        if plist.get('LSUIElement') is not False:
            raise RuntimeError('installed app must display a Dock entry')
        if (plist.get('CFBundleDisplayName') != 'WingFind' or plist.get('CFBundleIconFile') != 'wingfind.icns'
                or digest(contents / 'Resources/wingfind.icns') != digest(BRANDING / 'wingfind.icns')):
            raise RuntimeError('installed app has the wrong name or icon')
        for binary in (cli, ui):
            if output('lipo', '-archs', binary) != 'arm64':
                raise RuntimeError(f'expected an arm64 executable: {binary}')
        db = verify_binaries_and_search(cli, ui, version, work)
        shutil.rmtree(installed)
        if installed.exists() or not list(db.rglob('snapshot.bin')):
            raise RuntimeError('uninstall left the app or removed user data')
        print('Verified disk image, signature, private install, offline search and uninstall')


def windows_subsystem(binary):
    with binary.open('rb') as file:
        if file.read(2) != b'MZ':
            raise RuntimeError(f'missing DOS header: {binary}')
        file.seek(0x3c)
        pe_offset = int.from_bytes(file.read(4), 'little')
        file.seek(pe_offset)
        if file.read(4) != b'PE\0\0':
            raise RuntimeError(f'missing PE header: {binary}')
        # The subsystem field is 68 bytes into the optional header, after the
        # four-byte signature and 20-byte COFF header.
        file.seek(pe_offset + 4 + 20 + 68)
        return int.from_bytes(file.read(2), 'little')


def verify_install(package, version):
    """Exercise the actual installer on a disposable GitHub-hosted runner."""
    if os.environ.get('RUNNER_ENVIRONMENT') != 'github-hosted':
        raise RuntimeError('--ci-test requires a GitHub-hosted runner')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        if os.name == 'nt':
            dest = work / 'WingFind Test'
            shortcut = Path(os.environ['APPDATA']) / 'Microsoft/Windows/Start Menu/Programs/WingFind.lnk'
            silent = ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART']
            install = [package, *silent, f'/DIR={dest}']
            uninstall = [dest / 'unins000.exe', *silent]
        else:
            dest = Path('/usr/bin')
            shortcut = Path('/usr/share/applications/fastfind.desktop')
            install = ['sudo', 'dpkg', '--install', package]
            uninstall = ['sudo', 'dpkg', '--purge', 'fastfind']

        suffix = '.exe' if os.name == 'nt' else ''
        cli, ui = [dest / (name + suffix) for name in PROGRAMS]
        files = [cli, ui, shortcut]
        if os.name != 'nt':
            icon = Path('/') / LINUX_ICON
            files.append(icon)
        if any(path.exists() for path in files):
            raise RuntimeError('refusing to replace an existing WingFind installation')
        run(*install, timeout=120)
        try:
            for program in (cli, ui):
                if digest(program) != digest(BIN / program.name):
                    raise RuntimeError(f'installed file differs from build: {program}')
            if os.name == 'nt' and (windows_subsystem(cli), windows_subsystem(ui)) != (3, 2):
                raise RuntimeError('expected a console CLI and a windowed desktop executable')
            if not shortcut.is_file():
                raise RuntimeError(f'missing application launcher: {shortcut}')
            if os.name != 'nt' and digest(icon) != digest(BRANDING / icon.name):
                raise RuntimeError('wrong desktop icon')
            db = verify_binaries_and_search(cli, ui, version, work)
        finally:
            run(*uninstall, timeout=120)
        if any(path.exists() for path in files) or not list(db.rglob('snapshot.bin')):
            raise RuntimeError('uninstall left program files or removed user data')
        print('Verified installation, launcher, both binaries, offline search and uninstall')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ci-test', action='store_true', help='install and uninstall on a disposable runner')
    args = parser.parse_args()
    machine = platform.machine().lower()
    if sys.platform == 'darwin' and machine == 'arm64':
        build, verify = macos, verify_macos
    elif sys.platform in ('win32', 'linux') and machine in ('amd64', 'x86_64'):
        build = windows if os.name == 'nt' else linux
        verify = verify_install
    else:
        parser.error('build on macOS arm64, Windows x64 or Ubuntu amd64')
    cli = BIN / ('fastfind.exe' if os.name == 'nt' else 'fastfind')
    version = output(cli, '--version').removeprefix('fastfind ')
    if not re.fullmatch(r'\d+\.\d+\.\d+(?:-[\w.-]+)?', version):
        raise RuntimeError(f'unexpected WingFind version: {version}')
    OUT.mkdir(parents=True, exist_ok=True)
    package = build(version)
    if args.ci_test:
        verify(package, version)
    checksum = f'{digest(package)}  {package.name}\n'
    (OUT / 'SHA256SUMS').write_bytes(checksum.encode('ascii'))
    print(checksum, end='')


if __name__ == '__main__':
    main()
