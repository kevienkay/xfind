//! Initial enumeration of an NTFS volume — the MFT walk.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Instant;

use fastfind_core::model::{is_dir, SIZE_UNKNOWN, TIME_UNKNOWN};

use super::record::UsnRecord;
use super::volume::Volume;
use crate::mft_record::{self, FileMeta};
use crate::{Entry, ScanReport};

/// The low 48 bits of a file reference number are the record's index in the
/// MFT; the high 16 are a sequence number that changes when the slot is reused.
/// Two different files can therefore share an index, and only the full 64-bit
/// value identifies one — but the *position* in the file is the index alone.
const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Read granularity. A megabyte is 1024 records, which is more than one
/// `FSCTL_ENUM_USN_DATA` buffer returns, so neither stream stalls the other.
const CHUNK: usize = 1 << 20;

/// Sequential reader over the `$MFT` file.
///
/// Records come back in record-number order, which is also the order
/// `FSCTL_ENUM_USN_DATA` returns them in. That is what lets `meta_for` be a
/// merge instead of a lookup table: for three million files a
/// `HashMap<u64, FileMeta>` would be ~100 MB of transient allocation for data
/// that is already sorted.
pub struct MftRecords {
    file: File,
    rec_size: usize,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    next_recno: u64,
    /// The record the reader is currently parked on.
    cur: Option<(u64, Option<FileMeta>)>,
}

impl MftRecords {
    pub fn open(vol: &Volume) -> io::Result<MftRecords> {
        let rec_size = vol.record_size()? as usize;
        let mut file = vol.open_mft()?;
        file.seek(SeekFrom::Start(0))?;
        let mut r = MftRecords {
            file,
            rec_size,
            buf: Vec::new(),
            pos: 0,
            len: 0,
            next_recno: 0,
            cur: None,
        };
        r.cur = r.next()?;
        Ok(r)
    }

    /// Pull one record. `None` when the file ends.
    ///
    /// The inner `Option` is the parse result: a record can be present and
    /// still be unreadable (torn, zeroed, or an extension record), and the
    /// caller needs to know the stream advanced even when it has nothing to say
    /// about the file.
    fn next(&mut self) -> io::Result<Option<(u64, Option<FileMeta>)>> {
        if !self.fill()? {
            return Ok(None);
        }
        let start = self.pos;
        self.pos += self.rec_size;
        let recno = self.next_recno;
        self.next_recno += 1;
        let meta = mft_record::parse(&mut self.buf[start..start + self.rec_size]);
        Ok(Some((recno, meta)))
    }

    /// Make sure at least one whole record is buffered.
    fn fill(&mut self) -> io::Result<bool> {
        while self.len - self.pos < self.rec_size {
            let rem = self.len - self.pos;
            if rem > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
            }
            self.pos = 0;
            self.len = rem;
            if self.buf.len() < rem + CHUNK {
                self.buf.resize(rem + CHUNK, 0);
            }
            let n = self.file.read(&mut self.buf[rem..])?;
            if n == 0 {
                return Ok(false);
            }
            self.len = rem + n;
        }
        Ok(true)
    }

    /// Advance to `frn`'s record and return its metadata.
    ///
    /// Returns `None` — meaning "unknown", never "zero" — when the record is
    /// not there: past the end of the file, unparseable, or a record number the
    /// stream has already gone by. Attaching a neighbouring record's size to a
    /// file would be worse than attaching none.
    pub fn meta_for(&mut self, frn: u64) -> Option<FileMeta> {
        let want = frn & RECORD_MASK;
        loop {
            let (recno, meta) = self.cur?;
            if recno == want {
                return meta;
            }
            if recno > want {
                return None;
            }
            self.cur = self.next().ok().flatten();
        }
    }
}

/// Metadata for one file reference number, by seeking straight to its record.
///
/// This is the random-access twin of `MftRecords`: same parser, no scan. The
/// index build uses the sequential reader because it needs every record anyway;
/// this exists for the live path and for tests that want one record out of a
/// volume they do not own.
pub fn read_file_meta(vol: &Volume, frn: u64) -> io::Result<Option<FileMeta>> {
    let rec_size = vol.record_size()? as usize;
    let mut file = vol.open_mft()?;
    file.seek(SeekFrom::Start((frn & RECORD_MASK) * rec_size as u64))?;
    let mut rec = vec![0u8; rec_size];
    file.read_exact(&mut rec)?;
    Ok(mft_record::parse(&mut rec))
}

/// What to report as the size of one entry.
///
/// Directories are excluded on purpose: a directory's `$DATA` is its index
/// allocation, which grows and shrinks with no relation to anything a user
/// would search for. POSIX backends report `SIZE_UNKNOWN` for the same reason,
/// so the two platforms agree about what an empty size means.
fn size_for(dir: bool, meta: Option<FileMeta>) -> u64 {
    match meta {
        Some(m) if !dir && m.size != SIZE_UNKNOWN => m.size,
        _ => SIZE_UNKNOWN,
    }
}

/// Enumerate every MFT record on `letter` and hand each one to `cb`.
///
/// Two passes over the volume's metadata, merged as they stream:
///
/// * `FSCTL_ENUM_USN_DATA` supplies the name, the parent, and the attributes;
/// * the `$MFT` file supplies the size and the timestamps.
///
/// They are separate because the kernel's USN summary deliberately carries no
/// size or times, and because reading the raw records gives us those without a
/// syscall per file. Both arrive in ascending record order, so the merge is a
/// one-record lookahead rather than a table.
///
/// What this deliberately does *not* do: `FindFirstFile`, `CreateFile` per file,
/// or any directory traversal.
pub fn scan_volume(letter: char, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    let started = Instant::now();
    let vol = Volume::open(letter)?;
    vol.ensure_journal()?;

    // Best effort. Without it the names still arrive, so the index is still
    // correct — just without size and timestamps. Failing the whole run over a
    // missing `$MFT` would turn a partial index into no index.
    let mut mft = match MftRecords::open(&vol) {
        Ok(m) => Some(m),
        Err(e) => {
            if std::env::var_os("FF_DEBUG_MFT").is_some() {
                eprintln!("  $MFT unavailable ({e}); size and times will be unknown");
            }
            None
        }
    };

    let mut report = ScanReport::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut name = String::with_capacity(260);
    let root_label = format!("{letter}:");
    let cb_ref = &mut *cb;

    vol.enumerate_mft(&mut buf, &mut |rec: &UsnRecord<'_>| {
        rec.decode_name(&mut name);
        // The MFT root record (FRN 5) is named "."; render it as "C:" so
        // reconstructed paths look like `C:\Users\...` rather than `.\Users\...`.
        let display: &str = if rec.frn == 5 && name == "." {
            root_label.as_str()
        } else {
            name.as_str()
        };
        if display.is_empty() {
            return true;
        }
        let dir = is_dir(rec.attrs);
        let meta = mft.as_mut().and_then(|m| m.meta_for(rec.frn));
        if meta.is_some() {
            report.with_meta += 1;
        }
        if dir {
            report.dirs += 1;
        } else {
            report.files += 1;
        }
        cb_ref(&Entry {
            frn: rec.frn,
            parent_frn: rec.parent_frn,
            name: display,
            // A directory's `$DATA` is its index allocation, not a size anyone
            // asked for; POSIX reports `SIZE_UNKNOWN` for the same reason.
            size: size_for(dir, meta),
            mtime: meta.map(|m| m.mtime).unwrap_or(TIME_UNKNOWN),
            ctime: meta.map(|m| m.ctime).unwrap_or(TIME_UNKNOWN),
            attrs: rec.attrs,
        });
        true
    })?;

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(size: u64) -> FileMeta {
        FileMeta {
            in_use: true,
            is_dir: false,
            size,
            mtime: 1,
            ctime: 1,
            atime: 1,
            attrs: 0,
        }
    }

    #[test]
    fn a_file_takes_its_size_from_the_record() {
        assert_eq!(size_for(false, Some(meta(4096))), 4096);
    }

    /// A directory's `$DATA` is its index, not a size. Reporting it would make
    /// `size:>1mb` match directories, which is never what was asked.
    #[test]
    fn a_directory_never_reports_a_size() {
        assert_eq!(size_for(true, Some(meta(8192))), SIZE_UNKNOWN);
    }

    /// No record, no size. Zero would be a claim, and a wrong one.
    #[test]
    fn an_unknown_record_is_unknown_not_zero() {
        assert_eq!(size_for(false, None), SIZE_UNKNOWN);
    }

    /// A record whose `$DATA` spilled into an extension record parses with
    /// `SIZE_UNKNOWN`; that must survive the glue rather than becoming 0.
    #[test]
    fn an_unparsed_size_stays_unknown() {
        assert_eq!(size_for(false, Some(meta(SIZE_UNKNOWN))), SIZE_UNKNOWN);
    }
}
