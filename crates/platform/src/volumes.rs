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
    "devfs", "autofs", "nfs", "smbfs", "afpfs", "webdav", "fuse", "fusefs", "proc", "sysfs",
    "devpts", "tmpfs", "cgroup", "cgroup2", "overlay", "squashfs", "ramfs", "debugfs", "tracefs",
    "securityfs", "pstore", "bpf", "mqueue", "hugetlbfs", "configfs", "efivarfs", "binfmt_misc",
];

fn worth_indexing(fs: &str) -> bool {
    let fs = fs.to_ascii_lowercase();
    !SKIP_FS.iter().any(|s| fs == *s || fs.starts_with(s))
}

/// Mount points that are the OS's own plumbing rather than the user's data.
fn is_system_internal(mount: &str) -> bool {
    // macOS: the data volume is already visible through `/` via firmlinks, and
    // the others hold the OS image, the VM swapfile and update staging.
    mount.starts_with("/System/Volumes/")
        // macOS: `/private` is where the OS mounts transient images — an
        // installer `.dmg`, the Metal toolchain cryptex. Real disks never land
        // there; `/tmp` and `/var` are symlinks into it, not mount points.
        || mount.starts_with("/private/")
        // Linux: kernel and container plumbing.
        || mount.starts_with("/proc")
        || mount.starts_with("/sys")
        || mount.starts_with("/dev")
        || mount.starts_with("/run/")
}

/// Every mounted filesystem on this machine that could be indexed.
///
/// Ordered with the root volume first, then by mount point, so a caller that
/// wants "the main one" does not have to guess.
pub fn volumes() -> Vec<Volume> {
    let mut out = imp::enumerate();
    out.retain(|v| {
        let mount = v.root.to_string_lossy();
        worth_indexing(&v.fs) && !is_system_internal(&mount) && !is_symlink(&v.root)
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
            let mut f = line.split_whitespace();
            let (Some(_dev), Some(mount), Some(fs)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let mut flags = f.next().unwrap_or("").split(',');
            let read_only = flags.any(|x| x == "ro");
            out.push(Volume {
                root: PathBuf::from(unescape(mount)),
                fs: unescape(fs),
                // Sizes need `statvfs`; the caller can ask if it cares.
                total_bytes: None,
                free_bytes: None,
                read_only,
                external: false,
            });
        }
        out
    }

    /// `\040` for space, `\011` for tab, `\134` for backslash.
    fn unescape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            let digits: String = chars.by_ref().take(3).collect();
            match u8::from_str_radix(&digits, 8) {
                Ok(b) => out.push(b as char),
                Err(_) => out.push('\\'),
            }
        }
        out
    }
}

#[cfg(windows)]
mod imp {
    use super::Volume;
    use std::path::PathBuf;

    pub fn enumerate() -> Vec<Volume> {
        use windows::Win32::Storage::FileSystem::GetLogicalDrives;
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = PathBuf::from(format!("{letter}:\\"));
            // A drive that cannot be queried is a card reader with no card in
            // it: mounted as a letter, with no filesystem behind it.
            let Some((fs, total, free)) = super::windows_info(&root) else {
                continue;
            };
            out.push(Volume {
                root,
                fs,
                total_bytes: total,
                free_bytes: free,
                read_only: false,
                external: false,
            });
        }
        out
    }
}

#[cfg(windows)]
#[allow(non_snake_case)]
fn windows_info(
    root: &std::path::Path,
) -> Option<(String, Option<u64>, Option<u64>)> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    };
    let wide = HSTRING::from(root.as_os_str());
    let mut fs_name = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            &wide,
            None,
            None,
            None,
            None,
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
    let _ = kind;
    Some((fs, sizes.map(|s| s.0), sizes.map(|s| s.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_volume_is_always_indexable() {
        let vs = volumes();
        assert!(
            vs.iter().any(|v| v.root.to_string_lossy() == "/"),
            "no root volume in {:?}",
            vs.iter().map(|v| &v.root).collect::<Vec<_>>()
        );
        // The root sorts first: callers treat "the main disk" as entry zero.
        assert_eq!(vs[0].root.to_string_lossy(), "/");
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
        assert!(!worth_indexing("devfs"));
        assert!(!worth_indexing("autofs"));
        assert!(!worth_indexing("nfs"));
        // Prefix matching, because Linux reports `fuse.sshfs` and friends.
        assert!(!worth_indexing("fuse.sshfs"));
    }
}
