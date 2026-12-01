//! Initial enumeration of an NTFS volume — the MFT walk.

use std::io;
use std::time::Instant;

use fastfind_core::model::{is_dir, SIZE_UNKNOWN, TIME_UNKNOWN};

use super::record::UsnRecord;
use super::volume::Volume;
use crate::{Entry, ScanReport};

/// Enumerate every MFT record on `letter` and hand each one to `cb`.
///
/// What this deliberately does *not* do: `FindFirstFile`, `CreateFile` per file,
/// or any directory traversal. The kernel reads the MFT sequentially and streams
/// records, so wall time is bounded by disk throughput, not by file count.
///
/// What it also cannot do: provide size or timestamps. `USN_RECORD` has no such
/// fields (see docs/PHASE0.md §5 — the "metadata gap"). Those columns stay
/// `SIZE_UNKNOWN` / `TIME_UNKNOWN` until Phase 2 parses
/// `$STANDARD_INFORMATION` out of the raw `$MFT` stream, or until the UI lazily
/// stats the handful of rows it is about to display.
pub fn scan_volume(letter: char, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    let started = Instant::now();
    let vol = Volume::open(letter)?;
    vol.ensure_journal()?;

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
        if is_dir(rec.attrs) {
            report.dirs += 1;
        } else {
            report.files += 1;
        }
        cb_ref(&Entry {
            frn: rec.frn,
            parent_frn: rec.parent_frn,
            name: display,
            // Not available from USN records.
            size: SIZE_UNKNOWN,
            mtime: TIME_UNKNOWN,
            ctime: TIME_UNKNOWN,
            attrs: rec.attrs,
        });
        true
    })?;

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}
