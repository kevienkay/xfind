//! `snapshot.bin` — the persisted, memory-mappable-in-future index.
//!
//! Format (little endian, no alignment padding):
//!
//! ```text
//! header   "FFSN" | u32 version | u32 volume_id | u64 generation
//!          | i64 built_at | u8 sep
//! names    u32 arena_len | arena bytes
//!          u32 count      | (u32 off, u32 len) * count
//! table    u32 count      | frn u64* | parent u32* | name u32*
//!                         | size u64* | mtime u32* | ctime u32*
//!                         | attrs u16* | flags u8*
//! roots    u32 count      | node u32*
//! delta    u32 count      | node u32*
//! subtree  u32 count      | (u32 dir, u32 end) * count
//! sorted   u32 count      | name_id u32*
//! trigram  u32 keys       | u32 keys* | u32 offsets (keys+1)*
//!                         | u32 ids   | u32 ids*
//! bigram   u32 keys       | u32 keys* | u32 offsets (keys+1)*
//!                         | u32 ids   | u32 ids*
//! ```
//!
//! Derived state (`NamePool` hashes, `FrnMap`, `ChildrenIndex`) is *not* stored:
//! it is cheaper to recompute on load than to serialize, and recomputing is a
//! single linear pass.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use crate::engine::Snapshot;
use crate::index::{NameIndex, TriEntry};
use crate::namepool::NamePool;
use crate::table::FileTable;
use crate::Error;

const MAGIC: &[u8; 4] = b"FFSN";
/// v7 narrows the timestamp and attribute columns (u32/u16). v6 is still read
/// and converted on load, so upgrading does not force an 85-second rebuild.
pub const SNAPSHOT_VERSION: u32 = 7;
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

    let (arena, spans) = snap.names.raw_parts();
    put_u32(w, arena.len() as u32)?;
    w.write_all(arena)?;
    put_u32(w, spans.len() as u32)?;
    for &(off, len) in spans {
        w.write_all(&off.to_le_bytes())?;
        w.write_all(&len.to_le_bytes())?;
    }

    let t = &snap.table;
    let n = t.len();
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 16);
    put_u32(w, n as u32)?;
    put_u64s(w, &t.frn, &mut buf)?;
    put_u32s(w, &t.parent, &mut buf)?;
    put_u32s(w, &t.name, &mut buf)?;
    put_u64s(w, &t.size, &mut buf)?;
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
    if version != SNAPSHOT_VERSION && version != SNAPSHOT_VERSION_V6 {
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
    let mut spans = Vec::with_capacity(span_count);
    for _ in 0..span_count {
        let off = r.u32()?;
        let len = r.u32()?;
        spans.push((off, len));
    }
    mark("header+names-read");
    let names = NamePool::from_raw(arena, spans);
    mark("namepool-hash");

    let n = r.u32()? as usize;
    // `empty`, not `with_capacity`: every column below is read into a vector of
    // its own, so a pre-sized table would be a second copy of it.
    let mut table = FileTable::empty();
    table.frn = read_u64s(r, n)?;
    table.parent = read_u32s(r, n)?;
    table.name = read_u32s(r, n)?;
    table.size = read_u64s(r, n)?;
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
    let tri_bytes = r.take(bytes_len)?.to_vec();

    let (bi, bi_postings) = read_rows(r)?;
    let bytes_len = r.u32()? as usize;
    let bi_bytes = r.take(bytes_len)?.to_vec();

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

// ------------------------------------------------------------------ io ----

/// Read one n-gram table's rows and the number of postings they describe.
fn read_rows(r: &mut R) -> Result<(Vec<TriEntry>, u32), Error> {
    let count = r.u32()? as usize;
    let flat = read_u32s(r, count * 3)?;
    let mut rows = Vec::with_capacity(count);
    let mut postings = 0u32;
    for i in 0..count {
        let e = TriEntry {
            key: flat[i * 3],
            count: flat[i * 3 + 1],
            at: flat[i * 3 + 2],
        };
        postings += e.count;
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
struct R<'a> {
    r: Box<dyn Read + 'a>,
}

impl<'a> R<'a> {
    fn new(bytes: &'a [u8]) -> R<'a> {
        R {
            r: Box::new(io::Cursor::new(bytes)),
        }
    }

    fn from_reader(r: impl Read + 'a) -> R<'a> {
        R { r: Box::new(r) }
    }

    fn fill(&mut self, dst: &mut [u8]) -> Result<(), Error> {
        self.r.read_exact(dst).map_err(|e| {
            // A file that ends mid-section was the wrong file, not a disk
            // problem — `unexpected end of file` sends the reader looking in
            // the wrong place.
            if e.kind() == io::ErrorKind::UnexpectedEof {
                Error::Corrupt("truncated snapshot")
            } else {
                Error::from(e)
            }
        })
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
