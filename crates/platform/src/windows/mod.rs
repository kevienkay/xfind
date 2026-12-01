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
pub mod record;
pub mod usn;
pub mod volume;

use std::io;
use std::path::Path;

pub use mft::scan_volume;
pub use usn::{read_changes, resume_plan, Change, ChangeKind};
pub use volume::{list_volumes, Volume};

use crate::{Entry, ScanReport};

/// Enumerate `path`, preferring the MFT path when it is a drive root.
pub fn scan_path(path: &Path, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    if let Some(letter) = drive_letter(path) {
        // Probe only. `Volume::open` needs administrator; on failure we fall
        // back to a walk rather than failing the whole index run.
        if Volume::open(letter).is_ok() {
            return scan_volume(letter, cb);
        }
    }
    crate::walk::scan(path, cb)
}

/// `C`, `C:`, `C:\`, `C:/` all identify drive C.
pub fn drive_letter(path: &Path) -> Option<char> {
    let s = path.as_os_str().to_string_lossy();
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/') {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as char);
        }
    }
    None
}
