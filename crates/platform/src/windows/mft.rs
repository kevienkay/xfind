//! Initial enumeration of an NTFS volume — the MFT walk.

use std::io;
use std::time::Instant;

use fastfind_core::model::SIZE_UNKNOWN;

use super::volume::Volume;
use crate::mft_record::{self, FileMeta, RecordInfo, Run};
use crate::{Entry, ScanReport};

/// The low 48 bits of a file reference number are the record's index in the
/// MFT; the high 16 are a sequence number that changes when the slot is reused.
/// Two different files can therefore share an index, and only the full 64-bit
/// value identifies one — but the *position* in the file is the index alone.
const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Read granularity. A megabyte is 1024 records, which is more than one
/// `FSCTL_ENUM_USN_DATA` buffer returns, so neither stream stalls the other.
///
/// This is a default, not a law — see `set_read_chunk`. The walk turned out to
/// be I/O bound, at 243 MB/s on a `windows-latest` runner, so how much is asked
/// for per read is the number that decides how long an index build takes.
const CHUNK: usize = 1 << 20;

/// Sequential reader over the `$MFT` file, through the volume.
///
/// Records come back in record-number order, which is also the order
/// `FSCTL_ENUM_USN_DATA` returns them in. That is what lets `meta_for` be a
/// merge instead of a lookup table: for three million files a
/// `HashMap<u64, FileMeta>` would be ~100 MB of transient allocation for data
/// that is already sorted.
///
/// There is no `$MFT` handle. NTFS refuses `CreateFile` on `$MFT` even for an
/// elevated process holding `SeBackupPrivilege` — "Access is denied", measured
/// on a `windows-latest` runner — so the table is reached the way Everything
/// reaches it: record 0 is at the cluster named by the boot sector, and its
/// `$DATA` runlist says where the rest of the file lives. Those runs are then
/// read straight off the volume.
pub struct MftRecords {
    vol: Volume,
    /// The table's extents, in file order: `(offset in $MFT, offset on the
    /// volume, length)`.
    runs: Vec<(u64, u64, u64)>,
    run: usize,
    run_pos: u64,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    rec_size: usize,
    sector: u64,
    next_recno: u64,
    /// The record the reader is currently parked on.
    cur: Option<(u64, Option<RecordInfo>)>,
    /// Name of the record `next` last returned, decoded in place. Reused for
    /// every record: the table has three million of them.
    name: String,
    /// Bytes per read. `CHUNK` unless someone measured otherwise.
    read_chunk: usize,
}

impl MftRecords {
    pub fn open(letter: char) -> io::Result<MftRecords> {
        MftRecords::open_volume(Volume::open(letter)?)
    }

    /// The same, on a volume the caller already opened.
    ///
    /// `scan_volume` needs the handle anyway — it makes sure the USN journal
    /// exists before it starts — and opening a volume twice is two handles
    /// where one would do.
    pub fn open_volume(vol: Volume) -> io::Result<MftRecords> {
        let letter = vol.letter;
        let geo = vol.geometry()?;
        let cluster = geo.cluster_size();
        let rec_size = geo.record_size as usize;

        // Record 0 is the one record whose position is fixed, so it is also the
        // only one that can be read without already knowing the runlist. Read a
        // whole cluster rather than a record: `read_at` works in sectors, and a
        // record can be smaller than one.
        let head_len = cluster.max(rec_size as u64);
        let mut head = vec![0u8; head_len as usize];
        let n = vol.read_at(geo.mft_lcn * cluster, &mut head)?;
        if n < rec_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{letter}: $MFT starts past the end of the volume ({n} bytes read)"),
            ));
        }
        let mut rec0 = head[..rec_size].to_vec();
        let runlist = mft_record::data_runs(&mut rec0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{letter}: record 0 has no $DATA runlist, so $MFT has no location"),
            )
        })?;
        let decoded: Vec<Run> = mft_record::decode_runs(&runlist).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{letter}: $MFT's runlist does not decode"),
            )
        })?;
        if decoded.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{letter}: $MFT's runlist is empty"),
            ));
        }

        // Both offsets are needed: the volume one to read from, the file one
        // to answer "where in `$MFT` is record n" without walking to it.
        let mut file_off = 0u64;
        let runs = decoded
            .iter()
            .map(|run| {
                let len = run.clusters * cluster;
                let at = (file_off, run.lcn * cluster, len);
                file_off += len;
                at
            })
            .collect();

        Ok(MftRecords {
            vol,
            runs,
            run: 0,
            run_pos: 0,
            buf: Vec::new(),
            pos: 0,
            len: 0,
            rec_size,
            sector: geo.bytes_per_sector as u64,
            next_recno: 0,
            cur: None,
            name: String::with_capacity(260),
            read_chunk: CHUNK,
        })
    }

    /// How many runs `$MFT` is in, and how many bytes they cover.
    ///
    /// A freshly formatted volume has one run and this says nothing; a used one
    /// has several, and a stream that ignored the runlist would stop at the
    /// first. It is also the cheapest way for a test to see that the table is
    /// where the boot sector claims.
    pub fn extents(&self) -> (usize, u64) {
        (
            self.runs.len(),
            self.runs.iter().map(|(_, _, len)| len).sum(),
        )
    }

    /// Pull one record. `None` when the file ends.
    ///
    /// The inner `Option` is the parse result: a record can be present and
    /// still be unreadable (torn, zeroed, or an extension record), and the
    /// caller needs to know the stream advanced even when it has nothing to say
    /// about the file.
    fn next(&mut self) -> io::Result<Option<(u64, Option<RecordInfo>)>> {
        if !self.fill()? {
            return Ok(None);
        }
        let start = self.pos;
        self.pos += self.rec_size;
        let recno = self.next_recno;
        self.next_recno += 1;
        let info =
            mft_record::parse_full(&mut self.buf[start..start + self.rec_size], &mut self.name);
        Ok(Some((recno, info)))
    }

    /// The name of the record `next` last returned.
    ///
    /// Borrowed, not copied: the buffer is reused for every record, and three
    /// million `String`s is not a thing to allocate on the way past.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How many bytes of `$MFT` this reader will walk.
    ///
    /// The runs are the table's extents, so their total is the file's size —
    /// the same number `fsutil` would print. A caller that wants a throughput
    /// has to divide by this rather than by the entries it got out: the walk
    /// also reads every deleted record whose slot has not been reused, and
    /// dividing by the survivors would report a speed no disk ever ran at.
    pub fn bytes(&self) -> u64 {
        self.runs.iter().map(|(_, _, len)| *len).sum()
    }

    /// How many records that is.
    pub fn record_count(&self) -> u64 {
        self.bytes() / self.rec_size as u64
    }

    /// Ask for `bytes` per read instead of `CHUNK`.
    ///
    /// This is a knob and not a constant because the walk is I/O bound: on a
    /// `windows-latest` runner it reads at 243 MB/s whether the page cache is
    /// warm or cold, and 1.32 GiB of records at that rate is 5.8 seconds. If
    /// the disk is queue-limited rather than bandwidth-limited, asking for more
    /// per read is the whole fix and costs nothing; if it is bandwidth-limited,
    /// nothing here helps and the number says so. Either way the answer comes
    /// from one measurement instead of an argument.
    ///
    /// Clamped below at a record and a sector, both of which the read path
    /// requires anyway.
    pub fn set_read_chunk(&mut self, bytes: usize) {
        self.read_chunk = bytes.max(self.rec_size).max(self.sector as usize);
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

            // A record can straddle two runs, so the leftovers above carry into
            // the next one rather than being padded or dropped.
            while self.run < self.runs.len() && self.run_pos == self.runs[self.run].2 {
                self.run += 1;
                self.run_pos = 0;
            }
            if self.run >= self.runs.len() {
                return Ok(false);
            }
            let (_, base, run_len) = self.runs[self.run];
            // Volume reads are sector-granular, so both the offset and the
            // length have to be. A run is a whole number of clusters, which
            // bounds the length without breaking that.
            let need = ((self.rec_size - rem) as u64).max(self.read_chunk as u64);
            let need = need.div_ceil(self.sector) * self.sector;
            let want = need.min(run_len - self.run_pos) as usize;
            if want == 0 {
                self.run += 1;
                self.run_pos = 0;
                continue;
            }
            if self.buf.len() < rem + want {
                self.buf.resize(rem + want, 0);
            }
            let n = self
                .vol
                .read_at(base + self.run_pos, &mut self.buf[rem..rem + want])?;
            if n == 0 {
                return Ok(false);
            }
            self.run_pos += n as u64;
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
            // Read the first record on demand rather than in `open`: `open`
            // pulling one would mean every caller that walks the stream from
            // the start never sees record 0, which is `$MFT` itself.
            if self.cur.is_none() {
                self.cur = self.next().ok().flatten();
            }
            let (recno, info) = self.cur?;
            if recno == want {
                return info.map(|i| i.meta);
            }
            if recno > want {
                return None;
            }
            self.cur = self.next().ok().flatten();
        }
    }
    /// The raw bytes of one record, without walking to it.
    ///
    /// The record's byte offset in `$MFT` is just `index * record_size`, so
    /// this is one read once the run holding that offset is found. `None` means
    /// the record number is past the end of the table.
    pub fn record_at(&self, frn: u64) -> io::Result<Option<Vec<u8>>> {
        let index = frn & RECORD_MASK;
        let offset = index
            .checked_mul(self.rec_size as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record offset overflow"))?;
        let at = match self
            .runs
            .iter()
            .find(|(file_off, _, len)| offset >= *file_off && offset - file_off < *len)
        {
            Some(&(file_off, vol_off, _)) => vol_off + (offset - file_off),
            None => return Ok(None),
        };
        // Volume reads are sector-granular, so a record smaller than a sector
        // — or not aligned to one — has to be fetched inside an aligned read.
        let aligned = at - at % self.sector;
        let within = (at - aligned) as usize;
        let want = (within + self.rec_size).next_multiple_of(self.sector as usize);
        let mut buf = vec![0u8; want];
        let n = self.vol.read_at(aligned, &mut buf)?;
        if n < within + self.rec_size {
            return Ok(None);
        }
        Ok(Some(buf[within..within + self.rec_size].to_vec()))
    }

    /// Metadata for one file reference number. The index build uses the
    /// sequential reader because it needs every record anyway; this is for
    /// asking about one file.
    pub fn meta_at(&self, frn: u64) -> io::Result<Option<FileMeta>> {
        Ok(match self.record_at(frn)? {
            Some(mut rec) => mft_record::parse(&mut rec),
            None => None,
        })
    }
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

/// Enumerate every file on `letter` and hand each one to `cb`.
///
/// One pass over the volume's metadata. A `FILE` record carries everything a
/// search result needs: `$FILE_NAME` has the name and the parent, and the same
/// record's `$STANDARD_INFORMATION` and `$DATA` have the times and the size.
///
/// That is a change from reading two streams. `USN_RECORD` was believed to be
/// the only source for a name, so the build also walked `$MFT` for the size and
/// the times — while `FSCTL_ENUM_USN_DATA` reads the MFT itself to produce
/// those summaries. The same table was therefore read twice, by two readers
/// interleaving on the same disk region.
///
/// What this deliberately does *not* do: `FindFirstFile`, `CreateFile` per
/// file, or any directory traversal.
pub fn scan_volume(letter: char, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    scan_volume_chunked(letter, CHUNK, cb)
}

/// The same walk, asking for `chunk` bytes per read.
///
/// Split out so the read size can be measured on a real volume — the walk is
/// I/O bound, so this is the only knob that changes how long it takes — without
/// a second copy of the filtering rules. Every rule about what counts as a file
/// lives in one place; only the buffer size differs.
pub fn scan_volume_chunked(
    letter: char,
    chunk: usize,
    cb: &mut dyn FnMut(&Entry<'_>),
) -> io::Result<ScanReport> {
    scan_entries(letter, chunk, false, cb)
}

/// The raw benchmark compares a single primary name against USN per FRN.
/// The file index also needs the additional names stored in the base record.
pub(super) fn scan_index(letter: char, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    scan_entries(letter, CHUNK, true, cb)
}

fn scan_entries(
    letter: char,
    chunk: usize,
    include_links: bool,
    cb: &mut dyn FnMut(&Entry<'_>),
) -> io::Result<ScanReport> {
    let started = Instant::now();
    let vol = Volume::open(letter)?;
    // The live path needs a journal to follow; creating it here means the first
    // `serve` after an index build finds one.
    vol.ensure_journal()?;
    let journal = vol.query_journal()?;
    let mut mft = MftRecords::open_volume(vol)?;
    mft.set_read_chunk(chunk);

    let mut report = ScanReport {
        journal: Some(journal),
        ..Default::default()
    };
    let root_label = format!("{letter}:");
    let cb_ref = &mut *cb;

    while let Some((recno, info)) = mft.next()? {
        let Some(info) = info else {
            // Torn, zeroed, or an extension record: present in the table, but
            // not a file this record number names.
            continue;
        };
        // A record that is not in use is a deleted file whose slot has not been
        // reused. The USN stream filtered these out; reading the table directly
        // does not, and indexing them would resurrect everything ever deleted.
        if !info.meta.in_use {
            continue;
        }
        let name = mft.name();
        if name.is_empty() {
            continue;
        }
        // The full 64-bit reference. The parent this record names is a full FRN
        // too, so an entry built from the index alone would never match the
        // directory that contains it.
        let frn = (info.sequence as u64) << 48 | recno;
        // The root record is named "."; render it as "C:" so reconstructed
        // paths look like `C:\Users\...` rather than `.\Users\...`. Keyed on the
        // record number, not the FRN: a formatted volume gives record 5 a
        // sequence number of 5, so its FRN is 0x0005_0000_0000_0005 and
        // `frn == 5` never matched.
        let display: &str = if recno == 5 && name == "." {
            root_label.as_str()
        } else {
            name
        };
        let dir = info.meta.is_dir;
        if dir {
            report.dirs += 1;
        } else {
            report.files += 1;
        }
        report.with_meta += 1;
        if include_links && recno > u32::MAX as u64 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "NTFS record number exceeds link key capacity",
            ));
        }
        if info.names > 1 && !dir {
            let links = mft_record::additional_links(
                &mft.buf[mft.pos - mft.rec_size..mft.pos],
                &info,
                name,
            );
            if !links.is_empty() {
                report.hardlinks += 1;
            }
            if include_links {
                for (idx, (parent_frn, alias)) in links.iter().enumerate() {
                    let key = mft_record::link_key(frn, idx).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "NTFS link key overflow")
                    })?;
                    cb_ref(&Entry {
                        frn: key,
                        parent_frn: *parent_frn,
                        name: alias,
                        size: info.meta.size,
                        mtime: info.meta.mtime,
                        ctime: info.meta.ctime,
                        attrs: info.meta.attrs,
                    });
                    report.files += 1;
                    report.with_meta += 1;
                }
            }
        }
        if info.attr_list {
            report.attr_list += 1;
        }
        cb_ref(&Entry {
            frn,
            parent_frn: info.parent_frn,
            name: display,
            // A directory's `$DATA` is its index allocation, not a size anyone
            // asked for; POSIX reports `SIZE_UNKNOWN` for the same reason.
            size: size_for(dir, Some(info.meta)),
            mtime: info.meta.mtime,
            ctime: info.meta.ctime,
            attrs: info.meta.attrs,
        });
    }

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
