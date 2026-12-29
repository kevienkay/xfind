//! Regular-file moves initiated from a search result. The OS makes the
//! destination-exists decision atomically, including for dangling links.
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, PartialEq)]
pub struct MoveSource {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    created: SystemTime,
}

impl MoveSource {
    pub fn capture(path: &Path) -> io::Result<Self> {
        let md = fs::symlink_metadata(path)?;
        if !md.is_file() || !path.is_absolute() || path.file_name().is_none() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if md.file_attributes() & fastfind_core::ATTR_REPARSE_POINT != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        Ok(Self {
            path: path.to_owned(),
            len: md.len(),
            modified: md.modified()?,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (md.dev(), md.ino())
            },
            #[cfg(windows)]
            created: md.created()?,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn move_to(&self, dest: &Path) -> io::Result<()> {
        if !dest.is_absolute() || dest.file_name().is_none() || dest == self.path {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // A picker can sit open indefinitely. Reject obvious substitutions
        // and intervening edits before handing the paths to the OS.
        if *self != Self::capture(&self.path)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        rename_exclusive(&self.path, dest)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_exclusive(source: &Path, dest: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(dest.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live through the call.
    #[cfg(target_os = "macos")]
    let ret = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_exclusive(source: &Path, dest: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::HSTRING,
        Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS},
    };
    let wide = |p: &Path| -> io::Result<HSTRING> {
        let raw: Vec<_> = p.as_os_str().encode_wide().collect();
        if raw.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(HSTRING::from_wide(&raw))
    };
    // Neither MOVEFILE_REPLACE_EXISTING nor MOVEFILE_COPY_ALLOWED.
    unsafe { MoveFileExW(&wide(source)?, &wide(dest)?, MOVE_FILE_FLAGS(0)) }
        .map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xffff) as i32))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn rename_exclusive(_source: &Path, _dest: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_checks_both_ends_and_preserves_conflicts() {
        let dir = std::env::temp_dir().join(format!("xfind-move-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let from = dir.join("原名.txt");
        let to = dir.join("新名.txt");
        fs::write(&from, b"one").unwrap();
        let src = MoveSource::capture(&from).unwrap();
        assert!(MoveSource::capture(&dir).is_err());
        fs::write(&to, b"existing").unwrap();
        assert!(src.move_to(&to).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"existing");
        assert_eq!(fs::read(&from).unwrap(), b"one");
        fs::remove_file(&to).unwrap();
        fs::write(&from, b"changed").unwrap();
        assert!(src.move_to(&to).is_err());
        assert!(!to.exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("dangling"), &to).unwrap();
            assert!(MoveSource::capture(&to).is_err());
            assert!(MoveSource::capture(&from).unwrap().move_to(&to).is_err());
            assert!(to.is_symlink());
            fs::remove_file(&to).unwrap();
        }
        MoveSource::capture(&from).unwrap().move_to(&to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read(&to).unwrap(), b"changed");
        fs::remove_dir_all(dir).unwrap();
    }
}
