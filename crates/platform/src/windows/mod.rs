//! Windows backend.
//!
//! Two very different code paths behind one interface:
//!
//! * **NTFS** — MFT enumeration + USN journal. No directory traversal at all.
//! * **everything else** (FAT32, exFAT, network shares) — normal directory walk,
//!   because there is no MFT to read.
//!
//! The probe happens *before* emitting any record, so a volume that fails to
//! open cannot leave a half-built index behind.

pub mod mft;
pub mod usn;
pub mod volume;

/// The record parser and the drive-letter test are pure decoding, so they are
/// compiled on every platform (see `crate::ntfs`). Re-exported under the old
/// name so `super::record::...` keeps working and Windows-only code reads the
/// same as it always did.
pub use crate::ntfs as record;
pub use crate::ntfs::drive_letter;

use std::io;
use std::path::Path;

pub use mft::{scan_volume, scan_volume_chunked, MftRecords};
pub use usn::{read_changes, resume_plan, Change, ChangeKind};
pub use volume::{list_volumes, Volume};

use crate::{Entry, ScanReport};

/// Check volume eligibility before invoking the callback. A readable drive
/// alone does not imply NTFS (e.g. removable FAT volumes).
pub fn mft_drive(path: &Path, excludes: &crate::Excludes) -> Option<char> {
    let letter = record::drive_root(path)?;
    if excludes
        .paths()
        .iter()
        .any(|p| drive_letter(p) == Some(letter))
    {
        return None;
    }
    let vol = Volume::open(letter).ok()?;
    vol.geometry().ok()?;
    vol.ensure_journal().ok()?;
    Some(letter)
}

/// A scoped walk preserves directory boundaries, including exclusions.
pub fn scan_path(
    path: &Path,
    excludes: &crate::Excludes,
    cb: &mut dyn FnMut(&Entry<'_>),
) -> io::Result<ScanReport> {
    if let Some(letter) = mft_drive(path, excludes) {
        return mft::scan_index(letter, &mut |e| {
            if e.frn == e.parent_frn {
                cb(&Entry {
                    name: &path.to_string_lossy(),
                    ..*e
                });
            } else {
                cb(e);
            }
        });
    }
    crate::walk::scan(path, excludes, cb)
}

/// The NTFS file reference number behind `path`.
///
/// The USN journal and the MFT both identify files by FRN, so anything that has
/// to line a path up with either one needs this. It is also how a test can ask
/// "what does the index call this file" without scanning a whole volume.
///
/// Asks for no access rights at all — `GetFileInformationByHandle` only needs
/// the handle to exist, so this works on files the caller could not open.
/// `FILE_FLAG_BACKUP_SEMANTICS` is what lets it work on directories too.
pub fn file_reference_number(path: &Path) -> io::Result<u64> {
    file_identity(path).map(|(id, _)| id)
}

/// The link count tells the watcher when one path event needs a whole
/// MFT record refresh. Fetch both values from the same open handle.
pub fn file_identity(path: &Path) -> io::Result<(u64, u32)> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let name = HSTRING::from_wide(&wide);
    let handle = unsafe {
        CreateFileW(
            &name,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            // Required to open a *directory* at all; harmless for a file. The
            // flag is about backup software walking a tree, which is exactly
            // what this is for.
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32))?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let r = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    r.map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32))?;
    Ok((
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        info.nNumberOfLinks,
    ))
}
