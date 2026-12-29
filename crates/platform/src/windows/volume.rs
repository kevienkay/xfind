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

use std::io;

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetLogicalDrives, ReadFile, SetFilePointerEx, FILE_BEGIN,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

use super::record::{self, UsnRecord};
use crate::mft_record::Geometry;

pub const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
pub const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
pub const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00E7;
pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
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
    /// Sector size, read from the boot sector once. `read_at` needs it on every
    /// call and the boot sector is not going to change under us.
    sector: std::cell::Cell<u32>,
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
        Ok(Volume {
            handle,
            letter,
            sector: std::cell::Cell::new(0),
        })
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
            Err(e) => Err(os_error(e)),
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
        self.geometry().map(|g| g.record_size)
    }

    /// Sector size, cluster size, record size, and where `$MFT` starts.
    pub fn geometry(&self) -> io::Result<Geometry> {
        let boot = self.boot_sector()?;
        crate::mft_record::geometry(&boot).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not an NTFS boot sector", self.letter),
            )
        })
    }

    fn boot_sector(&self) -> io::Result<Vec<u8>> {
        // The volume handle keeps a file pointer, so asking twice without
        // rewinding would read sector 1 the second time.
        let mut boot = vec![0u8; 512];
        let mut read = 0u32;
        unsafe {
            SetFilePointerEx(self.handle, 0, None, FILE_BEGIN)
                .and_then(|()| ReadFile(self.handle, Some(&mut boot), Some(&mut read), None))
        }
        .map_err(os_error)?;
        boot.truncate(read as usize);
        Ok(boot)
    }

    /// Read bytes off the volume at an absolute byte offset.
    ///
    /// A volume handle is not a file handle: the cache manager works in
    /// sectors, so both the offset and the length must be sector multiples and
    /// anything else fails with `ERROR_INVALID_PARAMETER`. That is checked here
    /// rather than discovered as a driver error, because an unaligned read of a
    /// metadata structure is a bug in the caller and a confusing one to debug
    /// from the other side.
    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        let cached = self.sector.get();
        let sector = if cached == 0 {
            let s = self.geometry()?.bytes_per_sector;
            self.sector.set(s);
            s as u64
        } else {
            cached as u64
        };
        if offset % sector != 0 || out.len() as u64 % sector != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "volume reads must be {sector}-byte aligned: offset {offset}, length {}",
                    out.len()
                ),
            ));
        }
        let mut read = 0u32;
        unsafe {
            SetFilePointerEx(self.handle, offset as i64, None, FILE_BEGIN)
                .and_then(|()| ReadFile(self.handle, Some(out), Some(&mut read), None))
        }
        .map_err(os_error)?;
        Ok(read as usize)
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
        let target = self.query_journal()?.next_usn;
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
            if cursor >= target {
                break;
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

fn os_error(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32)
}
