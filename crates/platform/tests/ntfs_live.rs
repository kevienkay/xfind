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
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fastfind_core::model::{SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_platform::mft_record::{self, FileMeta};
use fastfind_platform::ntfs::UsnRecord;
use fastfind_platform::windows::{
    drive_letter, file_reference_number, scan_volume_chunked, MftRecords, Volume,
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

#[test]
fn canonical_subdirectory_stays_scoped_and_preserves_hidden_attributes() {
    use fastfind_platform::{scan, Excludes};
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    let dir = std::env::temp_dir().join(format!("ff-scope-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let root = dir.canonicalize().unwrap();
    assert!(fastfind_platform::ntfs::drive_root(&root).is_none());
    let hidden = root.join("hidden.txt");
    std::fs::write(&hidden, b"data").unwrap();
    unsafe { SetFileAttributesW(&HSTRING::from(hidden.as_os_str()), FILE_ATTRIBUTE_HIDDEN) }
        .unwrap();
    std::fs::create_dir(root.join("Private")).unwrap();
    std::fs::write(root.join(r"Private\secret.txt"), b"secret").unwrap();
    let excludes = Excludes::new(vec![dir.join("private")]);
    assert!(excludes.matches(&root.join(r"PRIVATE\secret.txt")));
    assert!(!excludes.matches(&root.join(r"Private2\visible.txt")));
    let mut names = Vec::new();
    let report = scan(&root, &excludes, &mut |entry| {
        if entry.frn != entry.parent_frn {
            names.push((entry.name.to_owned(), entry.attrs));
        }
    })
    .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(report.journal.is_none());
    assert_eq!(report.excluded, 1);
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].0, "hidden.txt");
    assert_ne!(names[0].1 & fastfind_core::ATTR_HIDDEN, 0);
}

#[test]
fn two_real_directory_entries_share_one_record_and_have_distinct_index_keys() {
    let f = fixture("base-links");
    let other = f.dir.join(format!("ff-other-{}.bin", std::process::id()));
    std::fs::hard_link(&f.path, &other).unwrap();
    let (frn, count) = fastfind_platform::windows::file_identity(&other).unwrap();
    let scan = table_for(&other);
    let mut record = scan.record_at(frn).unwrap().unwrap();
    std::fs::remove_file(&other).unwrap();
    assert_eq!(count, 2);
    assert_eq!(frn, file_reference_number(&f.path).unwrap());
    let mut primary = String::new();
    let info = mft_record::parse_full(&mut record, &mut primary).unwrap();
    let aliases = mft_record::additional_links(&record, &info, &primary);
    let names = std::iter::once(primary.as_str())
        .chain(aliases.iter().map(|(_, name)| name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    for path in [&f.path, &other] {
        assert!(names.contains(&path.file_name().unwrap().to_str().unwrap()));
    }
    assert_ne!(mft_record::link_key(frn, 0).unwrap(), frn);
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
/// to a different representation of the same record — so a disagreement on a
/// record that both readers returned is a bug in the new reader.
///
/// The comparison is one-way on purpose. `FSCTL_ENUM_USN_DATA` does not return
/// the system records at all — that is why the old index had no root directory
/// and every path it built was a level short — so the single pass legitimately
/// has entries the two-pass walk never saw. Those are counted, not compared.
/// The assertion is that everything the old path found is still found, with the
/// same name, size and time.
#[test]
fn one_pass_over_the_table_finds_what_two_passes_found() {
    let dir = std::env::temp_dir();
    let letter = drive_letter(&dir).expect("drive letter");

    // Taken before the walks, not after: the question is which files existed
    // when the first walk began, and a timestamp read afterwards would make
    // everything created during the scan look old.
    //
    // The two walks are seconds apart on a live system volume, and Windows
    // Defender and Windows Update create and delete files in that window. A
    // file that appeared after this instant is allowed to be in one walk and
    // not the other; a file that was already there is not.
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // Timed because the reason for the single pass is cost, not just tidiness,
    // and the only place both readers exist side by side is here. Debug builds
    // are ~10x slower in the decoder, so these numbers are only worth reading
    // when the test runs with `--release` — which is how CI runs this one.
    let t = Instant::now();
    let single = one_pass(letter);
    let single_time = t.elapsed();
    let t = Instant::now();
    let two = two_pass(letter);
    let two_time = t.elapsed();
    // The same walk again, with the volume's metadata still in the page cache.
    // The difference between this and `single_time` is the disk; what is left
    // is what a faster parser could shorten. That is the number that decides
    // whether parsing records in parallel is worth anything — if the first walk
    // is waiting on the volume, more threads wait in parallel.
    let t = Instant::now();
    let warm = one_pass(letter);
    let warm_time = t.elapsed();
    drop(warm);
    // What the walk actually had to read, so the times above can be turned
    // into a throughput and a per-record cost. Without this the only divisor
    // available is the entry count, and the walk also reads every deleted
    // record still occupying a slot.
    let (mft_bytes, mft_records) = {
        let m = MftRecords::open(letter).expect("open $MFT");
        (m.bytes(), m.record_count())
    };
    // Is the disk queue-limited or bandwidth-limited? If asking for eight times
    // as much per read does not make the walk faster, nothing in the software
    // will: it is the volume, and parsing records in parallel would only give
    // more threads the same wait.
    let t = Instant::now();
    let big = one_pass_chunked(letter, 8 << 20);
    let big_time = t.elapsed();
    drop(big);
    // A third reader, used only where the two names disagree: the question
    // there is what names the record actually contains.
    let scan = MftRecords::open(letter).expect("open $MFT");

    assert!(
        single.len() > 1_000,
        "the volume enumerated only {} entries, which is too few to compare",
        single.len()
    );

    // Both walks are in record-number order, so this is a merge and not a
    // lookup table — 1.3 million entries would be ~100 MB as a map.
    let key = |e: &(u64, String, u64, i64)| e.0 & 0x0000_FFFF_FFFF_FFFF;
    let mut missing = 0usize;
    let mut stale_missing = 0usize;
    let mut missing_sample = Vec::new();
    let mut differing = 0usize;
    let mut differing_sample = Vec::new();
    let mut improved = 0usize;
    let mut ambiguous = 0usize;
    let mut changing = 0usize;
    let mut extension_only = 0usize;
    let mut alias_only = 0usize;
    let mut extra = 0usize;
    let (mut i, mut j) = (0usize, 0usize);

    while j < two.len() {
        if i >= single.len() {
            missing += 1;
            // Only a file that predates the test is required to be in both.
            if two[j].3 < started - 5 {
                stale_missing += 1;
                if missing_sample.len() < 5 {
                    missing_sample.push(format!("  {:?}", two[j]));
                }
            }
            j += 1;
            continue;
        }
        let (a, b) = (key(&single[i]), key(&two[j]));
        if a < b {
            // In the single pass only — a record the USN walk never returned.
            extra += 1;
            i += 1;
        } else if a > b {
            missing += 1;
            // Only a file that predates the test is required to be in both.
            if two[j].3 < started - 5 {
                stale_missing += 1;
                if missing_sample.len() < 5 {
                    missing_sample.push(format!("  {:?}", two[j]));
                }
            }
            j += 1;
        } else {
            let (frn, ref a_name, a_size, a_mtime) = single[i];
            let (_, ref b_name, b_size, b_mtime) = two[j];
            // A size or a time may be *unknown* in the old walk and known in
            // the new one — that is the `$FILE_NAME` fallback doing its job, and
            // counting it as a disagreement would make the test refuse an
            // improvement.
            let size_differs = b_size != SIZE_UNKNOWN && a_size != b_size;
            let mtime_differs = b_mtime != TIME_UNKNOWN && a_mtime != b_mtime;
            if size_differs || mtime_differs {
                // A file written between the two walks — an event log, a
                // database, a trace buffer — has a different size in each. So
                // does a record the second reader resolved to the wrong slot.
                //
                // The timestamp only catches the first kind. `Diagtrack-
                // Listener.etl.006` grew by 128 KiB between the walks and its
                // mtime did not move at all, because NTFS updates that field
                // lazily while a handle is still writing through it. So the
                // rule is: ask the record once more, after both walks. If it
                // still says what the one-pass walk said, the second reader was
                // looking at something else — a bug. If it says anything else,
                // the file moved while we looked.
                let settled = scan
                    .meta_at(frn)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.size == a_size && m.mtime == a_mtime);
                if !settled || a_mtime.max(b_mtime) >= started - 5 {
                    changing += 1;
                } else {
                    differing += 1;
                    if differing_sample.len() < 5 {
                        differing_sample.push(format!(
                            "  record {frn}:\n    one-pass {:?}\n    two-pass {:?}",
                            single[i], two[j]
                        ));
                    }
                }
            } else if a_name != b_name {
                // A record can name one file in several directories (hard
                // links) and can carry an 8.3 alias besides. The USN stream and
                // this parser each return one name, and returning different
                // ones is not a bug — returning a name the record does not
                // contain would be.
                match names_of(&scan, frn) {
                    // The record has an `$ATTRIBUTE_LIST`, so the names it holds
                    // are not all of them: `AppPackage*` resources are one file
                    // with a dozen hard links, and the rest are in an extension
                    // record. There is nothing to check against.
                    None => extension_only += 1,
                    // Only the alias survived in the base record; the real name
                    // is in an extension record too.
                    Some(names) if names.is_empty() => alias_only += 1,
                    Some(names) if names.iter().any(|n| n == b_name) => ambiguous += 1,
                    Some(names) => {
                        differing += 1;
                        if differing_sample.len() < 5 {
                            differing_sample.push(format!(
                                "  record {frn}: the USN name is not in the record\n\
                                 \x20   one-pass {:?}\n    two-pass {:?}\n    record has {names:?}",
                                single[i], two[j]
                            ));
                        }
                    }
                }
            } else if (b_size == SIZE_UNKNOWN && a_size != SIZE_UNKNOWN)
                || (b_mtime == TIME_UNKNOWN && a_mtime != TIME_UNKNOWN)
            {
                improved += 1;
            }
            i += 1;
            j += 1;
        }
    }
    extra += single.len() - i;

    assert_eq!(
        stale_missing,
        0,
        "{stale_missing} files that existed before the test started are missing \
         from the single pass:\n{}",
        missing_sample.join("\n")
    );
    assert_eq!(
        differing,
        0,
        "{differing} records decode differently:\n{}",
        differing_sample.join("\n")
    );
    // Not an assertion, just the numbers worth seeing in the log: how much the
    // USN stream was leaving out, how many files the `$FILE_NAME` fallback gave
    // a size or a time the two-pass walk could not, and how many the two
    // readers named differently while both being right.
    println!(
        "one-pass {} entries in {single_time:?} ({} entries/s), \
         two-pass {} entries in {two_time:?} ({} entries/s), \
         the same walk again in {warm_time:?} ({} entries/s)",
        single.len(),
        rate(single.len(), single_time),
        two.len(),
        rate(two.len(), two_time),
        rate(single.len(), warm_time)
    );
    println!(
        "the walk read {mft_bytes} bytes of $MFT in {mft_records} records: \
         {} MB/s cold, {} MB/s warm, {:.2} us per record warm",
        mft_bytes as f64 / single_time.as_secs_f64() / 1e6,
        mft_bytes as f64 / warm_time.as_secs_f64() / 1e6,
        warm_time.as_secs_f64() * 1e6 / mft_records as f64
    );
    println!(
        "the same walk asking for 8 MiB per read took {big_time:?} ({} MB/s, \
         {:.2}x the 1 MiB read)",
        mft_bytes as f64 / big_time.as_secs_f64() / 1e6,
        warm_time.as_secs_f64() / big_time.as_secs_f64()
    );
    println!(
        "one-pass {} entries, two-pass {}: {extra} only in the single pass, \
         {missing} only in the two-pass walk, {improved} with a value the \
         two-pass walk called unknown, {changing} that moved while the walks \
         ran, {ambiguous} with a different name the record also carries, \
         {extension_only} whose names are partly in an extension record, \
         {alias_only} whose only base-record name is an 8.3 alias",
        single.len(),
        two.len()
    );
}

/// Entries per second, for a log line. Zero time is not a division worth
/// having.
fn rate(n: usize, d: std::time::Duration) -> u64 {
    let secs = d.as_secs_f64();
    if secs > 0.0 {
        (n as f64 / secs) as u64
    } else {
        0
    }
}

/// Every name a record carries, 8.3 aliases excluded.
///
/// `None` when the record has an `$ATTRIBUTE_LIST`, because then the names in
/// it are not all of them.
fn names_of(scan: &MftRecords, frn: u64) -> Option<Vec<String>> {
    let mut rec = scan
        .record_at(frn)
        .unwrap_or_else(|e| panic!("record {frn}: {e}"))
        .unwrap_or_else(|| panic!("record {frn} is past the end of $MFT"));
    let mut out = Vec::new();
    mft_record::all_names(&mut rec, &mut out).map(|_| out)
}

/// One pass: names and metadata both out of `FILE` records.
fn one_pass(letter: char) -> Vec<(u64, String, u64, i64)> {
    one_pass_chunked(letter, 1 << 20)
}

/// The same, asking for `chunk` bytes per read.
fn one_pass_chunked(letter: char, chunk: usize) -> Vec<(u64, String, u64, i64)> {
    let mut out = Vec::new();
    scan_volume_chunked(letter, chunk, &mut |e: &Entry<'_>| {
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
        let display = if rec.frn & 0x0000_FFFF_FFFF_FFFF == 5 && name == "." {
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
