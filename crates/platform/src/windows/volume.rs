//! Raw NTFS volume access via `DeviceIoControl`.
//!
//! Everything here requires **administrator** privileges: opening `\\.\C:` for
//! `GENERIC_READ` is what lets us bypass the filesystem API entirely.
//!
//! Four control codes carry the whole engine:
//!
//! | code | name | purpose |
//! |------|------|---------|
//! | `0x000900F4` | `FSCTL_QUERY_USN_JOURNAL` | journal id + valid USN window |
//! | `0x000900B3` | `FSCTL_ENUM_USN_DATA`     | walk the MFT, no directory I/O |
//! | `0x000900BB` | `FSCTL_READ_USN_JOURNAL`  | incremental change stream |
//! | `0x000900E7` | `FSCTL_CREATE_USN_JOURNAL`| ensure a journal exists |

use std::fs::File;
use std::io;
use std::os::windows::io::{FromRawHandle, RawHandle};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetLogicalDrives, ReadFile, SetFilePointerEx, FILE_BEGIN,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

use super::record::{self, UsnRecord};

pub const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
pub const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
pub const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00E7;
pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
/// `FSCTL_GET_NTFS_FILE_RECORD` — one raw FILE record by reference number.
///
/// `CTL_CODE(FILE_DEVICE_FILE_SYSTEM=9, 26, METHOD_BUFFERED, FILE_ANY_ACCESS)`
/// = `0x90000 | 26 << 2`. Spelled out because it is the one code here that is
/// not already a named constant in this file.
const FSCTL_GET_NTFS_FILE_RECORD: u32 = 0x0009_0068;

const GENERIC_READ: u32 = 0x8000_0000;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)` — normal end of enumeration.
const HRESULT_HANDLE_EOF: u32 = 0x8007_0026;

/// `MFT_ENUM_DATA_V0`
#[repr(C)]
#[derive(Clone, Copy)]
struct MftEnumDataV0 {
    start_file_reference_number: u64,
    low_usn: i64,
    high_usn: i64,
}

/// `CREATE_USN_JOURNAL_DATA`
#[repr(C)]
#[derive(Clone, Copy)]
struct CreateUsnJournalData {
    maximum_size: u64,
    allocation_delta: u64,
}

/// `READ_USN_JOURNAL_DATA_V0`
#[repr(C)]
#[derive(Clone, Copy)]
struct ReadUsnJournalDataV0 {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    usn_journal_id: u64,
}

/// `USN_JOURNAL_DATA_V0`
#[derive(Debug, Clone, Copy, Default)]
pub struct UsnJournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
    pub maximum_size: u64,
    pub allocation_delta: u64,
}

pub struct Volume {
    handle: HANDLE,
    pub letter: char,
}

// The handle is only touched from the thread that created the volume.
unsafe impl Send for Volume {}

impl Volume {
    /// Open a volume for raw I/O. Fails with `PermissionDenied` without admin.
    pub fn open(letter: char) -> io::Result<Volume> {
        let path = HSTRING::from(format!(r"\\.\{}:", letter));
        let handle = unsafe {
            CreateFileW(
                &path,
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cannot open volume {letter}: (administrator required) {}",
                    e.message()
                ),
            )
        })?;
        Ok(Volume { handle, letter })
    }

    fn ctl(&self, code: u32, input: Option<&[u8]>, out: &mut [u8]) -> io::Result<usize> {
        let mut returned = 0u32;
        let r = unsafe {
            DeviceIoControl(
                self.handle,
                code,
                input.map(|i| i.as_ptr() as *const _),
                input.map(|i| i.len() as u32).unwrap_or(0),
                Some(out.as_mut_ptr() as *mut _),
                out.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        match r {
            Ok(()) => Ok(returned as usize),
            Err(e) => Err(io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32)),
        }
    }

    pub fn query_journal(&self) -> io::Result<UsnJournalInfo> {
        let mut out = [0u8; 56];
        let n = self.ctl(FSCTL_QUERY_USN_JOURNAL, None, &mut out)?;
        if n < 56 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short USN_JOURNAL_DATA",
            ));
        }
        let g = |o: usize| i64::from_le_bytes(out[o..o + 8].try_into().unwrap());
        Ok(UsnJournalInfo {
            journal_id: g(0) as u64,
            first_usn: g(8),
            next_usn: g(16),
            lowest_valid_usn: g(24),
            max_usn: g(32),
            maximum_size: g(40) as u64,
            allocation_delta: g(48) as u64,
        })
    }

    /// Create the journal if the volume has none (e.g. freshly formatted).
    pub fn ensure_journal(&self) -> io::Result<()> {
        match self.query_journal() {
            Ok(_) => Ok(()),
            Err(_) => {
                let input = CreateUsnJournalData {
                    maximum_size: 128 * 1024 * 1024,
                    allocation_delta: 32 * 1024 * 1024,
                };
                let mut out = [0u8; 8];
                self.ctl(FSCTL_CREATE_USN_JOURNAL, Some(as_bytes(&input)), &mut out)?;
                Ok(())
            }
        }
    }

    /// Bytes per FILE record, from the volume's boot sector.
    ///
    /// Almost always 1024, but "almost" is not a reason to hardcode it: a
    /// volume formatted with a different cluster size reports something else,
    /// and every record would then be read at the wrong offset.
    pub fn record_size(&self) -> io::Result<u32> {
        // The volume handle keeps a file pointer, so asking twice without
        // rewinding would read sector 1 the second time.
        let mut boot = [0u8; 512];
        let mut read = 0u32;
        unsafe {
            SetFilePointerEx(self.handle, 0, None, FILE_BEGIN)
                .and_then(|()| ReadFile(self.handle, Some(&mut boot), Some(&mut read), None))
        }
        .map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32))?;
        crate::mft_record::record_size(&boot[..read as usize]).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not an NTFS boot sector", self.letter),
            )
        })
    }

    /// The raw FILE record for one file reference number.
    ///
    /// Returns `(offset, length)` into `buf` rather than a slice, so the caller
    /// can apply the update-sequence fixups in place without a second copy.
    ///
    /// This goes through `FSCTL_GET_NTFS_FILE_RECORD` on the volume handle
    /// rather than seeking into `$MFT`, so it needs no file ACL to be bypassed:
    /// one ioctl, one record, no privileges beyond the volume handle the caller
    /// already has. The sequential scan still reads `$MFT` directly, because
    /// one ioctl per file for three million files is a syscall storm.
    ///
    /// `NTFS_FILE_RECORD_OUTPUT_BUFFER` is `u64 FRN, u32 length, record`.
    pub fn read_file_record(&self, frn: u64, buf: &mut Vec<u8>) -> io::Result<(usize, usize)> {
        const HEADER: usize = 12;
        if buf.len() < HEADER + 4096 {
            buf.resize(HEADER + 4096, 0);
        }
        let input = frn.to_le_bytes();
        let n = self.ctl(FSCTL_GET_NTFS_FILE_RECORD, Some(&input), buf)?;
        if n < HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short NTFS_FILE_RECORD_OUTPUT_BUFFER",
            ));
        }
        let len = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
        if len == 0 || len > n {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("record length {len} does not fit in {n} bytes"),
            ));
        }
        // The header is documented as 12 bytes (`u64` FRN, `u32` length), but
        // `sizeof` the struct is 16 because it is 8-aligned, and it is not
        // worth betting the whole parse on which of the two the driver used.
        // `n - len` is exact whenever the driver returns only what it wrote;
        // the magic then confirms it, and 12 is the documented fallback.
        let start = n - len;
        let magic = |at: usize| buf.get(at..at + 4) == Some(&b"FILE"[..]);
        let start = if (8..=64).contains(&start) && magic(start) {
            start
        } else if magic(HEADER) {
            HEADER
        } else {
            let head: String = buf[..n.min(32)]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no FILE record in {n} bytes (length {len}, first bytes {head})"),
            ));
        };
        Ok((start, len))
    }

    /// A handle to the `$MFT` file itself, for reading raw FILE records.
    ///
    /// This is a *file* handle, not the volume handle above, so ordinary
    /// unaligned `Read`/`Seek` work and record `n` is simply at `n *
    /// record_size`. Reading the same bytes off the volume handle would need
    /// the MFT's own data runs, which means parsing `$MFT`'s record to find out
    /// where `$MFT` is — a bootstrap problem with no upside here.
    ///
    /// `$MFT` has an ACL that denies everyone, because nothing is supposed to
    /// read it as a file; opening it as an administrator still fails with
    /// "Access is denied" until `SeBackupPrivilege` is turned on. See
    /// `enable_backup_privilege`.
    pub fn open_mft(&self) -> io::Result<File> {
        // Best effort: if the privilege cannot be enabled the open below
        // reports why, and the caller degrades to no size or timestamps.
        let _ = enable_backup_privilege();

        let path = HSTRING::from(format!(r"\\.\{}:\$MFT", self.letter));
        let handle = unsafe {
            CreateFileW(
                &path,
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                // Bypasses the ACL check that `SeBackupPrivilege` is for.
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32))?;
        Ok(unsafe { File::from_raw_handle(handle.0 as RawHandle) })
    }

    /// Enumerate the MFT.
    ///
    /// This is the whole trick: no `FindFirstFile`, no directory traversal, no
    /// per-file `CreateFile`. The kernel streams MFT records; a 10M-file volume
    /// arrives as ~10M records at disk-read speed.
    ///
    /// The callback returns `false` to stop early.
    pub fn enumerate_mft(
        &self,
        buf: &mut Vec<u8>,
        cb: &mut dyn FnMut(&UsnRecord<'_>) -> bool,
    ) -> io::Result<u64> {
        if buf.len() < 1 << 20 {
            buf.resize(1 << 20, 0);
        }
        let mut start = 0u64;
        let mut count = 0u64;
        loop {
            let input = MftEnumDataV0 {
                start_file_reference_number: start,
                // 0..=i64::MAX means "every record regardless of USN".
                low_usn: 0,
                high_usn: i64::MAX,
            };
            let n = match self.ctl(FSCTL_ENUM_USN_DATA, Some(as_bytes(&input)), &mut buf[..]) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(38) => break, // ERROR_HANDLE_EOF
                Err(e) => return Err(e),
            };
            if n <= 8 {
                break;
            }
            start = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            for rec in record::iter(&buf[..n]) {
                count += 1;
                if !cb(&rec) {
                    return Ok(count);
                }
            }
        }
        Ok(count)
    }

    /// Read change records starting at `from_usn`. Returns the next USN to
    /// checkpoint.
    pub fn read_journal(
        &self,
        from_usn: i64,
        journal_id: u64,
        buf: &mut Vec<u8>,
        cb: &mut dyn FnMut(&UsnRecord<'_>),
    ) -> io::Result<i64> {
        if buf.len() < 1 << 20 {
            buf.resize(1 << 20, 0);
        }
        let mut cursor = from_usn;
        loop {
            let input = ReadUsnJournalDataV0 {
                start_usn: cursor,
                reason_mask: u32::MAX,
                return_only_on_close: 0,
                timeout: 0,
                bytes_to_wait_for: 0,
                usn_journal_id: journal_id,
            };
            let n = match self.ctl(FSCTL_READ_USN_JOURNAL, Some(as_bytes(&input)), &mut buf[..]) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(38) => break,
                Err(e) => return Err(e),
            };
            if n <= 8 {
                break;
            }
            let next = i64::from_le_bytes(buf[0..8].try_into().unwrap());
            for rec in record::iter(&buf[..n]) {
                cb(&rec);
            }
            if next <= cursor {
                break; // no progress: avoid a spin
            }
            cursor = next;
            if n < buf.len() {
                break; // drained
            }
        }
        Ok(cursor)
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn as_bytes<T>(v: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, std::mem::size_of::<T>()) }
}

/// Drive letters that currently exist.
pub fn list_volumes() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i as u8) as char)
        .collect()
}

/// `true` when the device error is the normal end-of-enumeration marker.
pub fn is_eof(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(c) if (c as u32) == (HRESULT_HANDLE_EOF & 0xFFFF))
}

/// Turn on `SeBackupPrivilege` for this process.
///
/// `$MFT` is a filesystem file whose ACL denies everyone, so opening it fails
/// with `ERROR_ACCESS_DENIED` even for an administrator. The backup privilege
/// is the documented way to bypass a file ACL, and an elevated administrator
/// holds it — but disabled, which is why the failure looks like a permissions
/// problem rather than a missing privilege.
///
/// Enabling it is process-wide and permanent for the token, so there is no
/// matching "disable": the process is a short-lived indexer that already runs
/// elevated, and narrowing the window would mean re-opening the token around
/// every read.
fn enable_backup_privilege() -> io::Result<()> {
    use windows::Win32::Foundation::{ERROR_NOT_ALL_ASSIGNED, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_BACKUP_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .map_err(os_error)?;

    let mut luid = LUID::default();
    let r = unsafe {
        LookupPrivilegeValueW(PCWSTR::null(), SE_BACKUP_NAME, &mut luid).and_then(|()| {
            let state = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(token, false, Some(&state), 0, None, None)
        })
    };
    unsafe {
        let _ = CloseHandle(token);
    }

    // `AdjustTokenPrivileges` reports success when the token does not hold the
    // privilege at all; the error code is the only signal that nothing changed.
    if r.is_ok() && unsafe { windows::Win32::Foundation::GetLastError() } == ERROR_NOT_ALL_ASSIGNED
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this process does not hold SeBackupPrivilege (run elevated)",
        ));
    }
    r.map_err(os_error)
}

fn os_error(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32)
}
