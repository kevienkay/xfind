//! The MFT path against a real NTFS volume.
//!
//! `mft_record.rs` proves the decoder on synthetic bytes, which is where the
//! offsets live. This file proves the part synthetic bytes cannot: that the
//! bytes we get from a live volume are the ones we think they are — the right
//! boot sector, the right record size, the right record for a given file.
//!
//! Every test here needs administrator rights, because opening `\\.\C:` for
//! raw reads is what bypasses the filesystem API in the first place. That is
//! not a test convenience, it is the product's requirement, so a failure to
//! open the volume is reported as a failure rather than skipped.
//!
//! The assertions are about a file this test creates, so the expected size and
//! time are known exactly rather than read back from the same API being tested.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fastfind_core::model::SIZE_UNKNOWN;
use fastfind_platform::mft_record::{self, FileMeta};
use fastfind_platform::ntfs::UsnRecord;
use fastfind_platform::windows::{
    drive_letter, file_reference_number, scan_volume, MftRecords, Volume,
};
use fastfind_platform::Entry;

struct Fixture {
    dir: PathBuf,
    path: PathBuf,
    size: u64,
    written_at: i64,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A file of a size that cannot be resident in its own record, so the parser
/// has to read the non-resident `$DATA` attribute rather than the resident one.
///
/// `name` is per test, not per process: the tests share a process and run in
/// parallel, so a process-wide name is one path that several of them write —
/// and whichever finishes first deletes the file the others are still reading.
fn fixture(name: &str) -> Fixture {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("ff-mft-{name}.bin"));
    let size = 300_000u64;
    std::fs::write(&path, vec![0x5Au8; size as usize]).expect("write fixture");
    let written_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    Fixture {
        dir,
        path,
        size,
        written_at,
    }
}

/// The table of the volume holding `path`.
///
/// One reader for everything: the index build and these tests now see the same
/// bytes, so a test cannot pass by reading the record some other way.
fn table_for(path: &Path) -> MftRecords {
    let letter = drive_letter(path).unwrap_or_else(|| panic!("{} has no drive", path.display()));
    MftRecords::open(letter).unwrap_or_else(|e| {
        panic!("cannot read {letter}: — this test needs an elevated process: {e}")
    })
}

/// Read one record and parse it, printing the header numbers when it will not.
///
/// `meta_at` returns `Ok(None)` for a record it cannot decode, which is the
/// right answer in production and a useless one in a test: the bytes are the
/// only thing that explains the refusal, and on CI the bytes are all we have.
/// `diagnose` runs *before* `parse`, because `parse` applies the update
/// sequence fixups in place and the numbers that explain a refusal are the ones
/// that came off the volume.
fn meta_or_dump(scan: &MftRecords, frn: u64) -> FileMeta {
    let mut rec = scan
        .record_at(frn)
        .unwrap_or_else(|e| panic!("record {frn}: {e}"))
        .unwrap_or_else(|| panic!("record {frn} is past the end of $MFT"));
    let dump = mft_record::diagnose(&rec);
    mft_record::parse(&mut rec).unwrap_or_else(|| panic!("record {frn} did not parse: {dump}"))
}

/// The headline claim of the whole change: a real file's size and modification
/// time come out of its MFT record, matching what the filesystem says.
#[test]
fn a_real_file_reports_the_size_and_time_the_filesystem_has() {
    let f = fixture("size-and-time");
    let scan = table_for(&f.dir);
    let frn = file_reference_number(&f.path).expect("file reference number");

    let meta = meta_or_dump(&scan, frn);

    assert!(meta.in_use, "a live file must be flagged in use");
    assert!(!meta.is_dir);
    assert_eq!(meta.size, f.size, "size came from the wrong field");
    // NTFS stores mtime at close; a second of slack covers the round trip
    // through FILETIME's 100 ns units.
    assert!(
        (meta.mtime - f.written_at).abs() <= 2,
        "mtime {} is not within 2 s of {}",
        meta.mtime,
        f.written_at
    );
}

/// The sequential reader is what `scan_volume` uses. If it and the random-access
/// path disagreed, one of the two would be attaching the wrong record's
/// metadata to a file — the failure mode that makes `size:` lie.
#[test]
fn the_sequential_reader_finds_the_same_record() {
    let f = fixture("sequential");
    let frn = file_reference_number(&f.path).expect("file reference number");
    let mut scan = table_for(&f.dir);

    let direct = meta_or_dump(&scan, frn);
    let merged = scan
        .meta_for(frn)
        .expect("sequential scan missed the record");

    assert_eq!(merged.size, direct.size);
    assert_eq!(merged.mtime, direct.mtime);
    assert_eq!(merged.ctime, direct.ctime);
    assert_eq!(merged.is_dir, direct.is_dir);
}

/// `$MFT` is a file, and its first record is at the cluster the boot sector
/// names — but every record after that is only reachable through record 0's
/// data runs. If the runlist were decoded wrong, the stream would start in the
/// wrong place and every size in the index would belong to some other file.
#[test]
fn the_stream_finds_the_table_through_record_zero() {
    let mut scan = table_for(&std::env::temp_dir());

    let (extents, bytes) = scan.extents();
    assert!(extents >= 1, "$MFT is in {extents} extents");
    assert!(
        bytes > 1 << 20,
        "$MFT's runlist covers {bytes} bytes, which is too few to be the table"
    );

    // Record 0 is `$MFT` itself, and it is always there and always large.
    let meta = scan.meta_for(0).expect("record 0 did not parse");
    assert!(meta.in_use);
    assert!(!meta.is_dir);
    assert!(
        meta.size > 1 << 20,
        "$MFT reports {} bytes, which is too small to be the table",
        meta.size
    );
}

/// Record 5 is the root directory of every NTFS volume, and it is a directory.
/// Cheap, but it is the one record whose contents are fixed by the format, so
/// it catches a record-size or offset error that a file-sized fixture might
/// accidentally satisfy.
#[test]
fn the_root_directory_record_is_a_directory() {
    let scan = table_for(&std::env::temp_dir());
    let root = meta_or_dump(&scan, 5);
    assert!(root.in_use);
    assert!(root.is_dir, "record 5 must be the root directory");
}

/// Record 0 is `$MFT` itself: always present, always huge, never resident. It
/// is the one record whose `$DATA` attribute is guaranteed to be non-resident,
/// so this is the real-volume test of the offset that a resident-only parser
/// would read as garbage.
#[test]
fn the_mft_record_itself_is_big_and_non_resident() {
    let scan = table_for(&std::env::temp_dir());
    let mft = meta_or_dump(&scan, 0);
    assert!(mft.in_use);
    assert!(!mft.is_dir);
    assert!(
        mft.size > 1 << 20,
        "$MFT is {} bytes, which is too small to be the table",
        mft.size
    );
}

/// A directory has no size in the sense a result list shows. Reporting its
/// index allocation would be a number that changes for no reason a user cares
/// about, so the parser and `scan_volume` both say unknown.
#[test]
fn a_directory_reports_no_size() {
    let f = fixture("directory");
    let scan = table_for(&f.dir);
    let frn = file_reference_number(&f.dir).expect("file reference number");

    let meta = meta_or_dump(&scan, frn);
    assert!(meta.is_dir);
    assert_eq!(meta.size, SIZE_UNKNOWN);
    // The timestamp is still there — only the size is meaningless.
    assert!(meta.mtime > 0);
}

/// A record number past the end of the `$MFT` file has no metadata. The
/// important part is that this is an error or a `None`, not a panic and not a
/// neighbouring record's size.
#[test]
fn a_record_past_the_end_is_not_guessed() {
    let scan = table_for(&std::env::temp_dir());
    let beyond = 0x0000_FFFF_FFFFu64;
    match scan.meta_at(beyond) {
        Ok(None) => {}
        Ok(Some(m)) => panic!("invented metadata for a record that does not exist: {m:?}"),
        Err(_) => {}
    }
}

/// One pass over the table must find what two passes found.
///
/// This is what makes dropping the USN stream safe rather than merely faster.
/// The new reader is not a rewrite of the rules — it is the same rules applied
/// to a different representation of the same record — so any disagreement here
/// is a bug in the new reader, not a judgement call about what belongs in the
/// index.
///
/// The four compared fields are the four a result row shows, and the four the
/// two streams each supplied part of: the USN summary had the name, `$MFT` had
/// the size and the time, and neither had the other's half.
#[test]
fn one_pass_over_the_table_finds_what_two_passes_found() {
    let dir = std::env::temp_dir();
    let letter = drive_letter(&dir).expect("drive letter");

    let single = one_pass(letter);
    let two = two_pass(letter);

    assert!(
        single.len() > 1_000,
        "the volume enumerated only {} entries, which is too few to compare",
        single.len()
    );

    let mut report = Vec::new();
    for (i, (a, b)) in single.iter().zip(two.iter()).enumerate() {
        if a != b {
            report.push(format!("  #{i}: one-pass {a:?}\n        two-pass {b:?}"));
            if report.len() == 5 {
                break;
            }
        }
    }
    if single.len() != two.len() {
        report.push(format!(
            "  count: one-pass {} vs two-pass {}",
            single.len(),
            two.len()
        ));
    }
    assert!(
        report.is_empty(),
        "the two enumerations disagree:\n{}",
        report.join("\n")
    );
}

/// One pass: names and metadata both out of `FILE` records.
fn one_pass(letter: char) -> Vec<(u64, String, u64, i64)> {
    let mut out = Vec::new();
    scan_volume(letter, &mut |e: &Entry<'_>| {
        out.push((e.frn, e.name.to_string(), e.size, e.mtime));
    })
    .expect("scan_volume");
    out
}

/// Two passes: the USN summary for names, `$MFT` for everything else.
///
/// This is the shape the index build had before, kept here as the reference the
/// new reader has to match. It filters the way the new one does — a record that
/// is not in use, or whose name is empty, is not a file — because the point is
/// to compare the *decoding*, not the filtering.
fn two_pass(letter: char) -> Vec<(u64, String, u64, i64)> {
    let vol = Volume::open(letter).expect("open volume");
    let mut mft = MftRecords::open(letter).expect("open $MFT");
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut name = String::new();
    let root = format!("{letter}:");
    vol.enumerate_mft(&mut buf, &mut |rec: &UsnRecord<'_>| {
        rec.decode_name(&mut name);
        if name.is_empty() {
            return true;
        }
        let Some(meta) = mft.meta_for(rec.frn) else {
            return true;
        };
        if !meta.in_use {
            return true;
        }
        let display = if rec.frn == 5 && name == "." {
            root.as_str()
        } else {
            name.as_str()
        };
        out.push((rec.frn, display.to_string(), meta.size, meta.mtime));
        true
    })
    .expect("enumerate_mft");
    out
}
