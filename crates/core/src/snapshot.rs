//! `snapshot.bin` — the persisted, memory-mappable-in-future index.
//!
//! Format (little endian, no alignment padding):
//!
//! ```text
//! header   "FFSN" | u32 version | u32 volume_id | u64 generation
//!          | i64 built_at | u8 sep
//! names    u32 arena_len | arena bytes
//!          u32 count      | u32 offsets[count + 1]
//! table    u32 count      | frn u64* | parent u32* | name u32*
//!                         | size u32* | u32 large_count | (u32 node, u64 size)*
//!                         | mtime u32* | ctime u32* | attrs u16* | flags u8* | depth u8*
//! roots    u32 count      | node u32*
//! delta    u32 count      | node u32*
//! subtree  u32 count      | (u32 dir, u32 end) * count
//! sorted   u32 count      | name_id u32*
//! trigram  u32 keys       | (u32 key, u32 count, u32 offset)*
//!          u32 byte_count | posting bytes (key's high bit selects bitmap)
//! bigram   same layout as trigram
//! ```
//!
//! Derived state (`NamePool` hashes, `FrnMap`, `ChildrenIndex`) is *not* stored:
//! it is cheaper to recompute on load than to serialize, and recomputing is a
//! single linear pass.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use crate::engine::Snapshot;
use crate::index::{NameIndex, PostingBytes, TriEntry};
use crate::namepool::NamePool;
use crate::table::FileTable;
use crate::Error;

const MAGIC: &[u8; 4] = b"FFSN";
/// v8 stores name offsets, compact sizes and adaptive n-gram postings.
/// v6/v7 are converted on load without rescanning the filesystem.
pub const SNAPSHOT_VERSION: u32 = 8;
/// The last layout before the narrowed columns.
const SNAPSHOT_VERSION_V6: u32 = 6;

pub fn save(snap: &Snapshot, path: &Path) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("bin.tmp");
    {
        let f = File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(1 << 20, f);
        write_snapshot(snap, &mut w)?;
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    // Atomic replace: a crash mid-write never leaves a half snapshot behind.
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load(path: &Path) -> Result<Snapshot, Error> {
    let f = File::open(path)?;
    // Not `read_to_end` into a `Vec` and parse that: the whole file plus every
    // structure built from it would be resident at once. Measured on a 280 MiB
    // index, that peak was 710 MB — 2.5 times the index. Sections are read
    // straight into the `Vec` that will hold them instead, so the peak is the
    // structures plus a 64 KiB chunk.
    read_snapshot_from(io::BufReader::with_capacity(1 << 20, f))
}

/// Experimental v8 loader: map posting arenas, copy the mutable columns.
/// The normal application never calls this loader.
///
/// # Safety
/// The opened file must not be modified or truncated while the snapshot lives.
/// Atomic path replacement is allowed: existing mappings keep the old inode.
/// The caller must arrange exclusive ownership or an equivalent writer protocol.
#[cfg(feature = "mmap")]
pub unsafe fn load_mapped(path: &Path) -> Result<Snapshot, Error> {
    let file = File::open(path)?;
    let mut r = R {
        source: Source::Mapped(io::BufReader::with_capacity(1 << 20, file)),
        position: 0,
    };
    let mut snap = parse(&mut r)?;
    // Complete stream validation touches every posting page. Release those
    // process mappings after validation, retaining the same immutable inode.
    // This drops validation's page-table residency without evicting file cache.
    snap.index.remap_postings()?;
    Ok(snap)
}

/// Parse a snapshot from any reader, one section at a time.
///
/// The sections are already flat little-endian columns, so nothing here needs
/// the file to be seekable or complete in memory — which is what makes the
/// streaming load possible at all.
pub fn read_snapshot_from<Rd: Read>(r: Rd) -> Result<Snapshot, Error> {
    let mut r = R::from_reader(r);
    parse(&mut r)
}

pub fn write_snapshot<W: Write>(snap: &Snapshot, w: &mut W) -> Result<(), Error> {
    w.write_all(MAGIC)?;
    put_u32(w, SNAPSHOT_VERSION)?;
    put_u32(w, snap.volume_id)?;
    w.write_all(&snap.generation.to_le_bytes())?;
    w.write_all(&snap.built_at.to_le_bytes())?;
    w.write_all(&[snap.sep])?;

    let (arena, offsets) = snap.names.raw_parts();
    put_u32(w, arena.len() as u32)?;
    w.write_all(arena)?;
    put_u32(w, snap.names.len() as u32)?;
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    put_u32s(w, offsets, &mut buf)?;

    let t = &snap.table;
    let n = t.len();
    put_u32(w, n as u32)?;
    put_u64s(w, &t.frn, &mut buf)?;
    put_u32s(w, &t.parent, &mut buf)?;
    put_u32s(w, &t.name, &mut buf)?;
    put_u32s(w, t.size.small(), &mut buf)?;
    put_u32(w, t.size.large().len() as u32)?;
    for &(node, size) in t.size.large() {
        put_u32(w, node)?;
        w.write_all(&size.to_le_bytes())?;
    }
    put_u32s(w, &t.mtime, &mut buf)?;
    put_u32s(w, &t.ctime, &mut buf)?;
    put_u16s(w, &t.attrs, &mut buf)?;
    w.write_all(&t.flags)?;
    w.write_all(&t.depth)?;

    put_u32(w, snap.roots.len() as u32)?;
    put_u32s(w, &snap.roots, &mut buf)?;

    // Delta: nodes the index could not see when it was built. Persisting it
    // means a save does not have to rebuild the index first.
    put_u32(w, snap.delta.len() as u32)?;
    put_u32s(w, &snap.delta, &mut buf)?;

    // Subtree ranges. Derived from the table, but recomputing them needs a full
    // DFS + child index at load; 8 bytes per directory is the cheaper trade.
    put_u32(w, snap.dir_end.len() as u32)?;
    let mut pairs: Vec<u32> = Vec::with_capacity(snap.dir_end.len() * 2);
    for &(d, end) in &snap.dir_end {
        pairs.push(d);
        pairs.push(end);
    }
    put_u32s(w, &pairs, &mut buf)?;

    // by_name CSR is implied by the table, so it is not stored; `NameIndex`
    // rebuilds it on load with a single counting sort.
    let sorted = snap.index.sorted_ids();
    put_u32(w, sorted.len() as u32)?;
    put_u32s(w, sorted, &mut buf)?;

    // Trigram table: one (key, count, offset) row each, then the delta-encoded
    // postings as one byte arena. The rows are read together and are 12 bytes
    // either way, so they are written as a flat array of u32 triples rather
    // than three separate columns.
    let tri = snap.index.tri_entries();
    put_u32(w, tri.len() as u32)?;
    put_rows(w, tri, &mut buf)?;
    let bytes = snap.index.tri_bytes();
    put_u32(w, bytes.len() as u32)?;
    w.write_all(bytes)?;

    // Bigram table: same shape, one byte shorter per key. Written by the same
    // code, which is the reason both tables share a row type.
    let bi = snap.index.bigram_entries();
    put_u32(w, bi.len() as u32)?;
    put_rows(w, bi, &mut buf)?;
    let bytes = snap.index.bigram_bytes();
    put_u32(w, bytes.len() as u32)?;
    w.write_all(bytes)?;
    Ok(())
}

/// One n-gram table's `(key, count, offset)` rows, as a flat array of triples.
fn put_rows<W: Write>(w: &mut W, rows: &[TriEntry], buf: &mut Vec<u8>) -> io::Result<()> {
    let mut flat: Vec<u32> = Vec::with_capacity(rows.len() * 3);
    for e in rows {
        flat.push(e.key);
        flat.push(e.count);
        flat.push(e.at);
    }
    put_u32s(w, &flat, buf)
}

/// Serialize a column in chunks.
///
/// The obvious `for v in col { w.write_all(&v.to_le_bytes()) }` is one `write`
/// syscall per element — 4.2 million of them for a 519k-node snapshot, which
/// turns a 37 MB save into 200 ms of syscall overhead. Chunking into 64 KB
/// buffers makes it a few hundred calls and the disk the bottleneck again.
fn put_u32s<W: Write>(w: &mut W, v: &[u32], buf: &mut Vec<u8>) -> io::Result<()> {
    for chunk in v.chunks(16_384) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(buf)?;
    }
    Ok(())
}

fn put_u64s<W: Write>(w: &mut W, v: &[u64], buf: &mut Vec<u8>) -> io::Result<()> {
    for chunk in v.chunks(8192) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(buf)?;
    }
    Ok(())
}

fn put_u16s<W: Write>(w: &mut W, v: &[u16], buf: &mut Vec<u8>) -> io::Result<()> {
    for chunk in v.chunks(8192) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(buf)?;
    }
    Ok(())
}

pub fn read_snapshot(buf: &[u8]) -> Result<Snapshot, Error> {
    let mut r = R::new(buf);
    parse(&mut r)
}

fn parse(r: &mut R) -> Result<Snapshot, Error> {
    let t0 = std::time::Instant::now();
    let mark = |label: &str| {
        if std::env::var_os("FF_DEBUG_LOAD").is_some() {
            eprintln!(
                "  [{:>6.1} ms] {label}",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    };
    if r.take(4)? != MAGIC {
        return Err(Error::Corrupt("bad magic"));
    }
    let version = r.u32()?;
    #[cfg(feature = "mmap")]
    if matches!(r.source, Source::Mapped(_)) && version != SNAPSHOT_VERSION {
        return Err(Error::Corrupt("experimental mmap requires a v8 snapshot"));
    }
    if !matches!(version, 6 | 7 | SNAPSHOT_VERSION) {
        return Err(Error::Corrupt("snapshot version mismatch"));
    }
    let v6 = version == SNAPSHOT_VERSION_V6;
    let volume_id = r.u32()?;
    let generation = r.u64()?;
    let built_at = r.i64()?;
    let sep = r.u8()?;

    let arena_len = r.u32()? as usize;
    let arena = r.take(arena_len)?.to_vec();
    let span_count = r.u32()? as usize;
    let offsets = if version >= 8 {
        read_u32s(
            r,
            span_count
                .checked_add(1)
                .ok_or(Error::Corrupt("name count overflow"))?,
        )?
    } else {
        let mut offsets = Vec::with_capacity(span_count + 1);
        offsets.push(0u32);
        for _ in 0..span_count {
            let off = r.u32()?;
            let len = r.u32()?;
            if offsets.last() != Some(&off) {
                return Err(Error::Corrupt("non-contiguous name spans"));
            }
            offsets.push(
                off.checked_add(len)
                    .ok_or(Error::Corrupt("name span overflow"))?,
            );
        }
        offsets
    };
    if offsets.first() != Some(&0)
        || offsets.last().copied() != Some(arena_len as u32)
        || offsets.windows(2).any(|w| w[0] > w[1])
    {
        return Err(Error::Corrupt("invalid name offsets"));
    }
    mark("header+names-read");
    let names = NamePool::from_raw(arena, offsets);
    mark("namepool-hash");

    let n = r.u32()? as usize;
    // `empty`, not `with_capacity`: every column below is read into a vector of
    // its own, so a pre-sized table would be a second copy of it.
    let mut table = FileTable::empty();
    table.frn = read_u64s(r, n)?;
    table.parent = read_u32s(r, n)?;
    table.name = read_u32s(r, n)?;
    table.size = if version >= 8 {
        let small = read_u32s(r, n)?;
        let count = r.u32()? as usize;
        if count > n {
            return Err(Error::Corrupt("too many large sizes"));
        }
        let mut large = Vec::with_capacity(count);
        for _ in 0..count {
            let node = r.u32()?;
            let value = r.u64()?;
            if node as usize >= n
                || small[node as usize] != crate::sizes::LARGE
                || large.last().is_some_and(|&(prev, _)| prev >= node)
                || value < crate::sizes::LARGE as u64
                || value == crate::model::SIZE_UNKNOWN
            {
                return Err(Error::Corrupt("invalid large size"));
            }
            large.push((node, value));
        }
        if small.iter().filter(|&&v| v == crate::sizes::LARGE).count() != count {
            return Err(Error::Corrupt("missing large sizes"));
        }
        crate::sizes::SizeColumn::from_parts(small, large)
    } else {
        let mut sizes = crate::sizes::SizeColumn::with_capacity(n);
        let mut buf = [0u8; READ_CHUNK];
        for start in (0..n).step_by(READ_CHUNK / 8) {
            let k = (n - start).min(READ_CHUNK / 8);
            r.fill(&mut buf[..k * 8])?;
            for chunk in buf[..k * 8].chunks_exact(8) {
                sizes.push(u64::from_le_bytes(chunk.try_into().unwrap()));
            }
        }
        sizes
    };
    if v6 {
        // The pre-narrowing layout stored i64 times and a u32 attribute word.
        // Convert in place: the old column is read, then dropped before the next.
        table.mtime = read_i64s(r, n)?
            .into_iter()
            .map(crate::model::encode_time)
            .collect();
        table.ctime = read_i64s(r, n)?
            .into_iter()
            .map(crate::model::encode_time)
            .collect();
        table.attrs = read_u32s(r, n)?.into_iter().map(|a| a as u16).collect();
    } else {
        table.mtime = read_u32s(r, n)?;
        table.ctime = read_u32s(r, n)?;
        table.attrs = read_u16s(r, n)?;
    }
    table.flags = r.take(n)?.to_vec();
    table.depth = r.take(n)?.to_vec();
    mark("table-columns");
    table.reserve(n / 64 + 1024);
    table.rebuild_frn_map();
    mark("frn-map");

    let root_count = r.u32()? as usize;
    let roots = read_u32s(r, root_count)?;

    let delta_count = r.u32()? as usize;
    let delta = read_u32s(r, delta_count)?;
    // v6/v7/v8 snapshots predate the derived flag. Never trust a saved bit:
    // delta is authoritative, including when a name now uses an existing id
    // and the CSR rebuilt below would otherwise count that node twice.
    for flags in &mut table.flags {
        *flags &= !crate::model::FLAG_UNINDEXED;
    }
    for &node in &delta {
        let flags = table
            .flags
            .get_mut(node as usize)
            .ok_or(Error::Corrupt("delta node out of range"))?;
        *flags |= crate::model::FLAG_UNINDEXED;
    }

    let range_count = r.u32()? as usize;
    let mut dir_end = Vec::with_capacity(range_count);
    for _ in 0..range_count {
        let d = r.u32()?;
        let end = r.u32()?;
        dir_end.push((d, end));
    }
    let tombs = table
        .flags
        .iter()
        .filter(|f| **f & crate::model::FLAG_DELETED != 0)
        .count();

    let sorted_count = r.u32()? as usize;
    let sorted = read_u32s(r, sorted_count)?;

    let (tri, postings) = read_rows(r)?;
    let bytes_len = r.u32()? as usize;
    let tri_bytes = r.posting_bytes(bytes_len)?;

    let (bi, bi_postings) = read_rows(r)?;
    let bytes_len = r.u32()? as usize;
    let bi_bytes = r.posting_bytes(bytes_len)?;
    validate_postings(&tri, &tri_bytes, sorted_count, version)?;
    validate_postings(&bi, &bi_bytes, sorted_count, version)?;

    // by_name CSR: rebuilt from the table, cheaper than a second 40 MB section.
    mark("sorted+ngram-read");
    let index = NameIndex::rebuild(
        &names,
        &table,
        sorted,
        tri,
        tri_bytes,
        postings,
        bi,
        bi_bytes,
        bi_postings,
    );
    mark("by-name-csr");

    let mut snap = Snapshot {
        volume_id,
        generation,
        built_at,
        sep,
        table,
        names,
        index,
        roots,
        delta,
        tombs,
        dir_end,
    };
    // An index written before the orphan rule existed carries a root for every
    // node whose parent was missing. Healing here rather than at the next
    // rescan means `stats` stops lying about `roots` the moment the binary is
    // replaced.
    snap.drop_orphan_roots();
    Ok(snap)
}

fn validate_postings(
    rows: &[TriEntry],
    bytes: &[u8],
    names: usize,
    version: u32,
) -> Result<(), Error> {
    if rows.is_empty() {
        return if bytes.is_empty() {
            Ok(())
        } else {
            Err(Error::Corrupt("orphan postings"))
        };
    }
    if rows[0].at != 0 {
        return Err(Error::Corrupt("invalid posting offset"));
    }
    for (i, row) in rows.iter().enumerate() {
        let end = rows.get(i + 1).map_or(bytes.len(), |r| r.at as usize);
        if end > bytes.len()
            || row.at as usize > end
            || row.count == 0
            || row.count as usize > names
            || row.gram() > 0x00ff_ffff
            || (version < 8 && row.is_bitmap())
            || (i > 0 && rows[i - 1].gram() >= row.gram())
        {
            return Err(Error::Corrupt("invalid posting row"));
        }
        if row.is_bitmap() {
            let data = &bytes[row.at as usize..end];
            if data.len() != names.div_ceil(8)
                || data.iter().map(|b| b.count_ones() as usize).sum::<usize>() != row.count as usize
                || (names % 8 != 0 && data.last().is_some_and(|&b| b >> (names % 8) != 0))
            {
                return Err(Error::Corrupt("invalid posting bitmap"));
            }
        } else if !crate::index::valid_varints(&bytes[row.at as usize..end], names, row.count) {
            return Err(Error::Corrupt("invalid posting varints"));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ io ----

/// Read one n-gram table's rows and the number of postings they describe.
fn read_rows(r: &mut R) -> Result<(Vec<TriEntry>, u32), Error> {
    let count = r.u32()? as usize;
    let flat = read_u32s(
        r,
        count
            .checked_mul(3)
            .ok_or(Error::Corrupt("posting row count overflow"))?,
    )?;
    let mut rows = Vec::with_capacity(count);
    let mut postings = 0u32;
    for i in 0..count {
        let e = TriEntry {
            key: flat[i * 3],
            count: flat[i * 3 + 1],
            at: flat[i * 3 + 2],
        };
        postings = postings
            .checked_add(e.count)
            .ok_or(Error::Corrupt("posting count overflow"))?;
        rows.push(e);
    }
    Ok((rows, postings))
}

fn put_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

/// A cursor over a snapshot, backed by anything that reads.
///
/// A reader and not a slice, because `load` used to read the whole file into a
/// `Vec<u8>` and parse that: the process then held the file *and* every
/// structure built from it at the same time. Measured on a 280 MiB index, that
/// peak was 710 MB. Reading each section straight into the `Vec` that will hold
/// it drops the file copy entirely — the sections are flat columns of
/// little-endian scalars, so there is nothing to seek back to.
enum Source<'a> {
    Reader(Box<dyn Read + 'a>),
    #[cfg(feature = "mmap")]
    Mapped(io::BufReader<File>),
}
struct R<'a> {
    source: Source<'a>,
    position: u64,
}

impl<'a> R<'a> {
    fn new(bytes: &'a [u8]) -> R<'a> {
        R {
            source: Source::Reader(Box::new(io::Cursor::new(bytes))),
            position: 0,
        }
    }

    fn from_reader(r: impl Read + 'a) -> R<'a> {
        R {
            source: Source::Reader(Box::new(r)),
            position: 0,
        }
    }

    fn fill(&mut self, dst: &mut [u8]) -> Result<(), Error> {
        let result = match &mut self.source {
            Source::Reader(r) => r.read_exact(dst),
            #[cfg(feature = "mmap")]
            Source::Mapped(r) => r.read_exact(dst),
        };
        result.map_err(|e| {
            // A file that ends mid-section was the wrong file, not a disk
            // problem — `unexpected end of file` sends the reader looking in
            // the wrong place.
            if e.kind() == io::ErrorKind::UnexpectedEof {
                Error::Corrupt("truncated snapshot")
            } else {
                Error::from(e)
            }
        })?;
        self.position += dst.len() as u64;
        Ok(())
    }

    fn posting_bytes(&mut self, n: usize) -> Result<PostingBytes, Error> {
        #[cfg(feature = "mmap")]
        if let Source::Mapped(reader) = &mut self.source {
            use std::io::{Seek, SeekFrom};
            if n == 0 {
                return Ok(Vec::new().into());
            }
            let end = self
                .position
                .checked_add(n as u64)
                .ok_or(Error::Corrupt("posting size overflow"))?;
            if end > reader.get_ref().metadata()?.len() {
                return Err(Error::Corrupt("truncated postings"));
            }
            // SAFETY: load_mapped's caller guarantees immutable backing bytes.
            let map = unsafe {
                memmap2::MmapOptions::new()
                    .offset(self.position)
                    .len(n)
                    .map(reader.get_ref())?
            };
            let file = reader.get_ref().try_clone()?;
            let offset = self.position;
            reader.seek(SeekFrom::Current(n as i64))?;
            self.position = end;
            return Ok(PostingBytes::Mapped { map, file, offset });
        }
        Ok(self.take(n)?.into())
    }

    fn take(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        let mut v = vec![0u8; n];
        self.fill(&mut v)?;
        Ok(v)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        let mut b = [0u8; 1];
        self.fill(&mut b)?;
        Ok(b[0])
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let mut b = [0u8; 4];
        self.fill(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        let mut b = [0u8; 8];
        self.fill(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn i64(&mut self) -> Result<i64, Error> {
        let mut b = [0u8; 8];
        self.fill(&mut b)?;
        Ok(i64::from_le_bytes(b))
    }
}

/// Big enough that the syscall count is a rounding error, small enough that it
/// is not a second copy of the column being read.
const READ_CHUNK: usize = 1 << 16;

fn read_u32s(r: &mut R, n: usize) -> Result<Vec<u32>, Error> {
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; READ_CHUNK];
    let per = READ_CHUNK / 4;
    for _ in 0..n.div_ceil(per) {
        let k = (n - out.len()).min(per);
        r.fill(&mut buf[..k * 4])?;
        out.extend(
            buf[..k * 4]
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap())),
        );
    }
    Ok(out)
}

fn read_u16s(r: &mut R, n: usize) -> Result<Vec<u16>, Error> {
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; READ_CHUNK];
    let per = READ_CHUNK / 2;
    for _ in 0..n.div_ceil(per) {
        let k = (n - out.len()).min(per);
        r.fill(&mut buf[..k * 2])?;
        out.extend(
            buf[..k * 2]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes(c.try_into().unwrap())),
        );
    }
    Ok(out)
}

fn read_u64s(r: &mut R, n: usize) -> Result<Vec<u64>, Error> {
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; READ_CHUNK];
    let per = READ_CHUNK / 8;
    for _ in 0..n.div_ceil(per) {
        let k = (n - out.len()).min(per);
        r.fill(&mut buf[..k * 8])?;
        out.extend(
            buf[..k * 8]
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap())),
        );
    }
    Ok(out)
}

fn read_i64s(r: &mut R, n: usize) -> Result<Vec<i64>, Error> {
    let mut out = Vec::with_capacity(n);
    let mut buf = [0u8; READ_CHUNK];
    let per = READ_CHUNK / 8;
    for _ in 0..n.div_ceil(per) {
        let k = (n - out.len()).min(per);
        r.fill(&mut buf[..k * 8])?;
        out.extend(
            buf[..k * 8]
                .chunks_exact(8)
                .map(|c| i64::from_le_bytes(c.try_into().unwrap())),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;
    use crate::{IndexBuilder, ATTR_DIRECTORY, SIZE_UNKNOWN};

    // Emit the actual v6/v7 wire layout, rather than changing just a version
    // byte on a v8 snapshot. Single-byte names have no n-gram postings.
    fn legacy(snap: &Snapshot, version: u32) -> Vec<u8> {
        let mut current = Vec::new();
        write_snapshot(snap, &mut current).unwrap();
        let (arena, offsets) = snap.names.raw_parts();
        let t = &snap.table;
        let table_end = 29
            + 4
            + arena.len()
            + 4
            + offsets.len() * 4
            + 4
            + t.len() * 32
            + 4
            + t.size.large().len() * 12;
        let mut out = current[..29].to_vec();
        out[4..8].copy_from_slice(&version.to_le_bytes());
        let mut scratch = Vec::new();
        put_u32(&mut out, arena.len() as u32).unwrap();
        out.extend_from_slice(arena);
        put_u32(&mut out, snap.names.len() as u32).unwrap();
        for pair in offsets.windows(2) {
            put_u32(&mut out, pair[0]).unwrap();
            put_u32(&mut out, pair[1] - pair[0]).unwrap();
        }
        put_u32(&mut out, t.len() as u32).unwrap();
        put_u64s(&mut out, &t.frn, &mut scratch).unwrap();
        put_u32s(&mut out, &t.parent, &mut scratch).unwrap();
        put_u32s(&mut out, &t.name, &mut scratch).unwrap();
        put_u64s(&mut out, &t.size.iter().collect::<Vec<_>>(), &mut scratch).unwrap();
        for col in [&t.mtime, &t.ctime] {
            if version == 6 {
                for &v in col {
                    out.extend_from_slice(&crate::model::decode_time(v).to_le_bytes());
                }
            } else {
                put_u32s(&mut out, col, &mut scratch).unwrap();
            }
        }
        if version == 6 {
            for &v in &t.attrs {
                put_u32(&mut out, v as u32).unwrap();
            }
        } else {
            put_u16s(&mut out, &t.attrs, &mut scratch).unwrap();
        }
        out.extend_from_slice(&t.flags);
        out.extend_from_slice(&t.depth);
        out.extend_from_slice(&current[table_end..]);
        out
    }

    #[test]
    fn old_snapshots_and_v8_preserve_sizes_names_and_incremental_growth() {
        let mut b = IndexBuilder::new(8, 1, b'/');
        b.upsert(1, 1, "/", SIZE_UNKNOWN, 123, 123, ATTR_DIRECTORY);
        for (i, size) in [0, u32::MAX as u64, 1u64 << 40, u64::MAX - 1]
            .into_iter()
            .enumerate()
        {
            b.upsert(
                i as u64 + 2,
                1,
                &((b'a' + i as u8) as char).to_string(),
                size,
                123,
                123,
                0,
            );
        }
        let snap = b.finish();
        let mut current = Vec::new();
        write_snapshot(&snap, &mut current).unwrap();
        for bytes in [legacy(&snap, 6), legacy(&snap, 7), current] {
            let mut loaded = read_snapshot(&bytes).unwrap();
            assert_eq!(
                loaded.table.size.iter().collect::<Vec<_>>(),
                snap.table.size.iter().collect::<Vec<_>>()
            );
            assert_eq!(loaded.names.get(0), b"/");
            assert_eq!(loaded.table.mtime_at(0), 123);
            let id = loaded.names.intern(b"new.txt");
            assert_eq!(loaded.names.get(id), b"new.txt");
            let mut migrated = Vec::new();
            write_snapshot(&loaded, &mut migrated).unwrap();
            let again = read_snapshot(&migrated).unwrap();
            assert_eq!(again.names.get(id), b"new.txt");
            assert_eq!(
                again.table.size.iter().collect::<Vec<_>>(),
                snap.table.size.iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn malformed_bitmap_rows_are_rejected() {
        let row = TriEntry {
            key: crate::index::BITMAP | 1,
            count: 1,
            at: 0,
        };
        assert!(validate_postings(&[row], &[1], 9, 8).is_err());
        assert!(validate_postings(&[row], &[0, 2], 9, 8).is_err());
        assert!(validate_postings(&[row], &[0, 1], 9, 8).is_ok());
        assert!(validate_postings(&[row], &[0, 1], 9, 7).is_err());
    }

    #[test]
    fn malformed_varint_lists_are_rejected_before_search() {
        let row = TriEntry {
            key: 1,
            count: 1,
            at: 0,
        };
        for data in [
            vec![0x80],
            vec![0x80, 0x80, 0x80, 0x80, 0x10],
            vec![9],
            vec![],
        ] {
            assert!(validate_postings(&[row], &data, 9, 8).is_err(), "{data:?}");
        }
        let two = TriEntry { count: 2, ..row };
        assert!(validate_postings(&[two], &[1, 0], 9, 8).is_err());
        assert!(validate_postings(&[row], &[0], 9, 8).is_ok());
    }

    #[test]
    fn posting_count_overflow_returns_corruption_instead_of_panicking() {
        let mut bytes = Vec::new();
        for v in [2u32, 1, u32::MAX, 0, 2, 1, 1] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        assert!(matches!(
            read_rows(&mut R::new(&bytes)),
            Err(Error::Corrupt(_))
        ));
    }
}
