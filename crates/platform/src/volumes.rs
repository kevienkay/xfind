//! Which filesystems are worth indexing.
//!
//! # What counts as a disk
//!
//! The naive answer is "whatever the OS says is mounted", and on macOS that is
//! seventeen entries, of which three are worth searching: `/`, and the two
//! removable volumes. The rest are `/System/Volumes/{VM,Preboot,Update,xarts,…}`
//! — internal to the OS, either duplicates of `/` or machinery nobody searches.
//! Indexing them would multiply the index size and the scan time for files the
//! user cannot open.
//!
//! So the list is filtered, and the filter is a policy with a reason per rule:
//!
//! * **Virtual and network filesystems are out.** `devfs`, `autofs`, `nfs`,
//!   `smbfs`, `afpfs`: they have no stable content, and walking a network share
//!   is a different product (and would hang this one).
//! * **`/System/Volumes/*` is out on macOS.** The user's data volume is reached
//!   through `/` by APFS firmlinks, so `/Users` already lives on it. Mounting it
//!   again would index every file twice under two paths.
//! * **Symlinked mount points are out.** `/Volumes/Macintosh HD` is a symlink to
//!   `/`; it is the same disk under a second name, which is how you get two
//!   results for one file.
//! * **Read-only volumes are in, and flagged.** A mounted disk image is a disk.
//!   The caller decides whether to spend time on it; this module only reports
//!   what is there.
//!
//! # Why `getfsstat` and not `mount(8)`
//!
//! Parsing the output of a shell command puts a subprocess and a text format
//! between the program and a syscall, and the text format is localised on some
//! platforms. `getfsstat` is the same call `mount` makes.

use std::path::PathBuf;

/// One mounted filesystem that could be indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Mount point, as the OS reports it. `/` for the root volume.
    pub root: PathBuf,
    /// The filesystem type, e.g. `apfs`, `hfs`, `ntfs`, `ext4`.
    pub fs: String,
    /// Total and free bytes, or `None` when the platform did not report them.
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub read_only: bool,
    /// Removable, network, or otherwise not the machine's own disk.
    pub external: bool,
}

impl Volume {
    /// The name to show a person: the mount point, except for `/`.
    pub fn label(&self) -> String {
        let s = self.root.to_string_lossy();
        if s == "/" {
            "Macintosh HD".to_string()
        } else {
            s.trim_end_matches(std::path::MAIN_SEPARATOR).to_string()
        }
    }

    /// Whether this mount refuses writes.
    ///
    /// The root volume reports read-only on macOS and that is not what a person
    /// means by it: `/` is the sealed system volume, and every writable path
    /// under it (`/Users`, `/Applications`) is a firmlink into the data volume.
    /// So the flag is reported as the kernel reports it, and the display layer
    /// decides — see `Volume::is_writable_by_people`.
    pub fn is_writable_by_people(&self) -> bool {
        !self.read_only || self.root.to_string_lossy() == "/"
    }
}

/// Filesystem types that are not files a person searches.
const SKIP_FS: &[&str] = &[
    "devfs",
    "autofs",
    "nfs",
    "smbfs",
    "afpfs",
    "webdav",
    "fuse",
    "fusefs",
    "proc",
    "sysfs",
    "devpts",
    "tmpfs",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "ramfs",
    "debugfs",
    "tracefs",
    "securityfs",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "configfs",
    "efivarfs",
    "binfmt_misc",
];

fn worth_indexing(fs: &str) -> bool {
    let fs = fs.to_ascii_lowercase();
    !SKIP_FS.iter().any(|s| fs == *s || fs.starts_with(s))
}

/// Mount points that are the OS's own plumbing rather than the user's data.
fn is_system_internal(mount: &str) -> bool {
    // `starts_with("/proc")` would also swallow `/process-data`; a prefix test on
    // a path has to end at a separator to mean "under".
    let under = |p: &str| mount == p || mount.starts_with(&format!("{p}/"));
    // macOS: the data volume is already visible through `/` via firmlinks, and
    // the others hold the OS image, the VM swapfile and update staging.
    under("/System/Volumes")
        // macOS: `/private` is where the OS mounts transient images — an
        // installer `.dmg`, the Metal toolchain cryptex. Real disks never land
        // there; `/tmp` and `/var` are symlinks into it, not mount points.
        || under("/private")
        // Linux: kernel and container plumbing.
        || under("/proc")
        || under("/sys")
        || under("/dev")
        || under("/run")
}

/// Every mounted filesystem on this machine that could be indexed.
///
/// Ordered with the root volume first, then by mount point, so a caller that
/// wants "the main one" does not have to guess.
pub fn volumes() -> Vec<Volume> {
    let mut out = imp::enumerate();
    out.retain(|v| {
        let mount = v.root.to_string_lossy();
        worth_indexing(&v.fs)
            && !is_system_internal(&mount)
            && (cfg!(windows) || !is_symlink(&v.root))
    });
    out.sort_by(|a, b| {
        let a_root = a.root.to_string_lossy() == "/";
        let b_root = b.root.to_string_lossy() == "/";
        b_root.cmp(&a_root).then_with(|| a.root.cmp(&b.root))
    });
    out
}

fn is_symlink(p: &std::path::Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// `/proc/self/mounts` is the kernel's own table: one line per mount, whitespace
/// separated, with octal escapes for the characters that would break the format.
///
/// Kept out of the Linux `imp` module so it can be tested anywhere. This is the
/// one piece of Linux volume enumeration that has decisions in it — everything
/// else is `read_to_string` — and a wrong answer here silently offers `/proc` as
/// a disk to index, which is millions of files that are not files.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_mount_line(line: &str) -> Option<(String, String, bool)> {
    let mut f = line.split_whitespace();
    let (Some(_dev), Some(mount), Some(fs)) = (f.next(), f.next(), f.next()) else {
        return None;
    };
    let read_only = f.next().unwrap_or("").split(',').any(|x| x == "ro");
    Some((unescape_mount(mount), unescape_mount(fs), read_only))
}

/// `\040` for space, `\011` for tab, `\134` for backslash.
///
/// `/proc/self/mounts` cannot contain a literal space or tab in a field, so the
/// kernel escapes them. A mount point like `/Volumes/My Passport` arrives as
/// `/Volumes/My\040Passport`; not unescaping it produces a path that does not
/// exist, and the volume is silently dropped.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape_mount(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let digits: String = chars.by_ref().take(3).collect();
        match u8::from_str_radix(&digits, 8) {
            // Push the *byte* into the output as a char. For the escapes the
            // kernel actually emits (space, tab, backslash) that is exact;
            // a non-ASCII byte would need UTF-8 reassembly, which the kernel
            // does not escape in the first place.
            Ok(b) => out.push(b as char),
            // Not an escape. Put back everything that was consumed for the
            // attempt: dropping it would silently shorten the mount point, and
            // a path that is merely truncated can still *exist*, which is worse
            // than one that does not.
            Err(_) => {
                out.push('\\');
                out.push_str(&digits);
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Volume;
    use std::path::PathBuf;

    fn cstr(buf: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn enumerate() -> Vec<Volume> {
        // Two calls, the usual pattern: ask how many, then fetch them. A single
        // fixed buffer would either truncate or need a retry loop anyway.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count <= 0 {
            return Vec::new();
        }
        let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; count as usize];
        let bytes = (buf.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        let n = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if n <= 0 {
            return Vec::new();
        }
        buf.truncate(n as usize);

        buf.iter()
            .map(|fs| {
                // `f_bsize` is 32-bit and the block counts are 64-bit on every
                // target this builds for, so the block size is the only value
                // that needs widening.
                let block = fs.f_bsize as u64;
                let read_only = fs.f_flags & (libc::MNT_RDONLY as u32) != 0;
                let local = fs.f_flags & (libc::MNT_LOCAL as u32) != 0;
                Volume {
                    root: PathBuf::from(cstr(&fs.f_mntonname)),
                    fs: cstr(&fs.f_fstypename),
                    total_bytes: Some(fs.f_blocks * block),
                    free_bytes: Some(fs.f_bavail * block),
                    read_only,
                    external: !local,
                }
            })
            .collect()
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::Volume;
    use std::path::PathBuf;

    /// `/proc/self/mounts` is the kernel's own table: one line per mount,
    /// whitespace separated, with octal escapes for spaces and tabs.
    pub fn enumerate() -> Vec<Volume> {
        let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in text.lines() {
            let Some((mount, fs, read_only)) = super::parse_mount_line(line) else {
                continue;
            };
            out.push(Volume {
                root: PathBuf::from(mount),
                fs,
                // Sizes need `statvfs`; the caller can ask if it cares.
                total_bytes: None,
                free_bytes: None,
                read_only,
                external: false,
            });
        }
        out
    }
}

#[cfg(windows)]
mod imp {
    use super::Volume;
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetLogicalDrives,
        GetVolumePathNamesForVolumeNameW,
    };

    pub fn enumerate() -> Vec<Volume> {
        let mut out = Vec::new();
        let mut drive_aliases = BTreeSet::new();
        // Query the mount manager for volumes with folder mount points as
        // well as drive letters. Each volume may have several names.
        let mut name = [0u16; 64];
        if let Ok(handle) = unsafe { FindFirstVolumeW(&mut name) } {
            loop {
                let mut mounts = mount_paths(&name);
                mounts.sort_unstable_by(|a, b| {
                    crate::ntfs::drive_root(a)
                        .is_none()
                        .cmp(&crate::ntfs::drive_root(b).is_none())
                        .then_with(|| a.cmp(b))
                });
                if let Some(volume) = mounts.iter().find_map(|path| indexable_volume(path)) {
                    drive_aliases.extend(mounts.iter().filter_map(|p| crate::ntfs::drive_root(p)));
                    out.push(volume);
                }
                if unsafe { FindNextVolumeW(handle, &mut name) }.is_err() {
                    break;
                }
            }
            // The enumeration handle is distinct from a file handle.
            let _ = unsafe { FindVolumeClose(handle) };
        }
        // Include mapped drives, which need not appear in the local mount
        // manager, and keep drive-letter discovery if its enumeration fails.
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            let letter = (b'A' + i as u8) as char;
            if mask & (1 << i) != 0 && !drive_aliases.contains(&letter) {
                let path = PathBuf::from(format!("{letter}:\\"));
                if let Some(volume) = indexable_volume(&path) {
                    out.push(volume);
                }
            }
        }
        out
    }

    fn mount_paths(volume_name: &[u16; 64]) -> Vec<PathBuf> {
        let mut paths = vec![0; 260];
        let mut needed = 0;
        // FindFirstVolumeW and FindNextVolumeW supply a NUL-terminated GUID path.
        let name = PCWSTR(volume_name.as_ptr());
        let get_paths = |paths: &mut [u16], needed: &mut u32| unsafe {
            GetVolumePathNamesForVolumeNameW(name, Some(paths), needed)
        };
        if get_paths(&mut paths, &mut needed).is_err() {
            if needed as usize <= paths.len() {
                return Vec::new();
            }
            paths.resize(needed as usize, 0);
            if get_paths(&mut paths, &mut needed).is_err() {
                return Vec::new();
            }
        }
        paths
            .split(|&value| value == 0)
            .take_while(|path| !path.is_empty())
            .map(|path| PathBuf::from(OsString::from_wide(path)))
            .collect()
    }

    fn indexable_volume(root: &Path) -> Option<Volume> {
        let (fs, total_bytes, free_bytes, external, read_only) = super::windows_info(root)?;
        if !super::worth_indexing(&fs)
            || super::is_symlink(root)
            || std::fs::read_dir(root).is_err()
        {
            return None;
        }
        Some(Volume {
            root: root.to_path_buf(),
            fs,
            total_bytes,
            free_bytes,
            external,
            read_only,
        })
    }
}

#[cfg(windows)]
#[allow(non_snake_case)]
fn windows_info(root: &std::path::Path) -> Option<(String, Option<u64>, Option<u64>, bool, bool)> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    };
    let wide = HSTRING::from(root.as_os_str());
    let mut fs_name = [0u16; 32];
    let mut flags = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            &wide,
            None,
            None,
            None,
            Some(&mut flags),
            Some(&mut fs_name),
        )
    };
    if ok.is_err() {
        return None;
    }
    let fs: String = String::from_utf16_lossy(&fs_name)
        .trim_end_matches('\0')
        .to_string();
    let mut free = 0u64;
    let mut total = 0u64;
    let sizes = unsafe { GetDiskFreeSpaceExW(&wide, None, Some(&mut total), Some(&mut free)) };
    let sizes = sizes.is_ok().then_some((total, free));
    let kind = unsafe { GetDriveTypeW(&wide) };
    // DRIVE_REMOTE = 4, DRIVE_REMOVABLE = 2
    Some((
        fs,
        sizes.map(|s| s.0),
        sizes.map(|s| s.1),
        matches!(kind, 2 | 4 | 5),
        flags & 0x0008_0000 != 0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_volume_is_always_indexable() {
        let vs = volumes();
        assert!(
            !vs.is_empty(),
            "no indexable volume found at all on this machine"
        );

        // "The main disk" is entry zero: every caller that does not name a
        // volume takes this one. Its spelling is platform-defined — `/` on
        // POSIX, `C:\` on Windows — so the assertion is about being the root,
        // not about the character.
        let first = vs[0].root.to_string_lossy();
        #[cfg(windows)]
        {
            assert!(
                first.len() == 3
                    && first.ends_with(":\\")
                    && first.starts_with(|c: char| c.is_ascii_uppercase()),
                "the first volume is not a drive root: {first}"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(first, "/");
    }

    #[test]
    fn system_internals_are_not_offered() {
        // On macOS these hold the OS image, the swapfile and update staging.
        // Indexing them duplicates `/` or indexes files nobody can open.
        for v in volumes() {
            let m = v.root.to_string_lossy();
            assert!(!m.starts_with("/System/Volumes/"), "offered {m}");
            assert!(!m.starts_with("/proc"), "offered {m}");
            assert!(!m.starts_with("/dev/"), "offered {m}");
        }
    }

    #[test]
    fn a_symlinked_mount_point_is_not_a_second_disk() {
        // `/Volumes/Macintosh HD` points at `/`. Two names for one disk is how
        // you get two rows for one file.
        for v in volumes() {
            assert!(
                !is_symlink(&v.root),
                "{} is a symlink to another mount",
                v.root.display()
            );
        }
    }

    #[test]
    fn virtual_filesystems_are_filtered_by_name() {
        assert!(worth_indexing("apfs"));
        assert!(worth_indexing("hfs"));
        assert!(worth_indexing("ntfs"));
        assert!(worth_indexing("ext4"));
        assert!(worth_indexing("btrfs"));
        assert!(worth_indexing("xfs"));
        assert!(!worth_indexing("devfs"));
        assert!(!worth_indexing("autofs"));
        assert!(!worth_indexing("nfs"));
        assert!(!worth_indexing("tmpfs"));
        assert!(!worth_indexing("overlay"));
        assert!(!worth_indexing("squashfs"));
        // Prefix matching, because Linux reports `fuse.sshfs` and friends.
        assert!(!worth_indexing("fuse.sshfs"));
    }

    /// A prefix test on a path means "under this directory", and it has to stop
    /// at a separator. `starts_with("/proc")` also matches `/process-data`,
    /// which would drop a real disk from the list with no error anywhere.
    #[test]
    fn a_prefix_only_matches_at_a_separator() {
        assert!(is_system_internal("/proc"));
        assert!(is_system_internal("/proc/sys/fs"));
        assert!(is_system_internal("/run/user/1000"));
        assert!(is_system_internal("/System/Volumes/Data"));
        assert!(is_system_internal("/private/var/vm"));

        assert!(!is_system_internal("/process-data"));
        assert!(!is_system_internal("/sysadmin"));
        assert!(!is_system_internal("/devices"));
        assert!(!is_system_internal("/runs"));
        assert!(!is_system_internal("/privateer"));
        assert!(!is_system_internal("/"));
        assert!(!is_system_internal("/Volumes/Backup"));
        assert!(!is_system_internal("/home/kevin"));
    }

    /// The kernel escapes the three characters that would break the
    /// space-separated format. A mount point with a space is the common case
    /// (`/Volumes/My Passport`), and not unescaping it produces a path that does
    /// not exist — the volume vanishes from the list instead of failing loudly.
    #[test]
    fn mount_points_are_unescaped() {
        assert_eq!(
            unescape_mount("/Volumes/My\\040Passport"),
            "/Volumes/My Passport"
        );
        assert_eq!(unescape_mount("/mnt/a\\011b"), "/mnt/a\tb");
        assert_eq!(unescape_mount("/mnt/a\\134b"), "/mnt/a\\b");
        // No escape at all: the fast path, and it must not touch the string.
        assert_eq!(unescape_mount("/home/kevin"), "/home/kevin");
        // A lone backslash is not an escape; keep it rather than dropping it.
        assert_eq!(unescape_mount("/mnt/\\x"), "/mnt/\\x");
    }

    /// A real `/proc/self/mounts` excerpt, as the kernel writes it.
    #[test]
    fn a_mounts_line_yields_mount_fs_and_read_only() {
        let (mount, fs, ro) =
            parse_mount_line("/dev/nvme0n1p2 / ext4 rw,relatime,discard 0 0").unwrap();
        assert_eq!(mount, "/");
        assert_eq!(fs, "ext4");
        assert!(!ro);

        // The root of a read-only container image.
        let (mount, fs, ro) =
            parse_mount_line("overlay /etc/hosts overlay ro,relatime 0 0").unwrap();
        assert_eq!(mount, "/etc/hosts");
        assert_eq!(fs, "overlay");
        assert!(ro);

        // Escaped space, and the size fields are absent in some kernels.
        let (mount, _, _) =
            parse_mount_line("/dev/sdb1 /Volumes/My\\040Passport exfat rw,nosuid,nodev 0 0")
                .unwrap();
        assert_eq!(mount, "/Volumes/My Passport");

        // Malformed: a blank line, and a line with fewer than three fields.
        assert!(parse_mount_line("").is_none());
        assert!(parse_mount_line("/dev/sda1").is_none());
        assert!(parse_mount_line("/dev/sda1 /mnt").is_none());
    }

    /// The end-to-end consequence: a full mount table in, a sane disk list out.
    #[test]
    fn a_linux_mount_table_becomes_the_disks_a_person_can_search() {
        let table = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
devtmpfs /dev devtmpfs rw,nosuid,size=8192k 0 0
tmpfs /run tmpfs rw,nosuid,nodev 0 0
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/nvme0n1p1 /boot/efi vfat rw,relatime 0 0
/dev/sdb1 /Volumes/My\\040Passport exfat rw,nosuid,nodev 0 0
server:/export /mnt/nfs nfs4 rw,relatime 0 0
/dev/loop0 /snap/core22/1380 squashfs ro,nodev 0 0
";

        let mut kept: Vec<(String, String, bool)> = table
            .lines()
            .filter_map(parse_mount_line)
            .filter(|(mount, fs, _)| worth_indexing(fs) && !is_system_internal(mount))
            .collect();

        // What is left is exactly the storage a person put there.
        assert_eq!(
            kept.drain(..).map(|(m, _, _)| m).collect::<Vec<_>>(),
            ["/", "/boot/efi", "/Volumes/My Passport"]
        );
    }
}
