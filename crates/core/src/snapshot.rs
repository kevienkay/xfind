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
//!                         | size u64* | mtime i64* | ctime i64*
//!                         | attrs u32* | flags u8*
//! roots    u32 count      | node u32*
//! delta    u32 count      | node u32*
//! sorted   u32 count      | name_id u32*
//! trigram  u32 keys       | u32 keys* | u32 offsets (keys+1)*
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
use crate::index::NameIndex;
use crate::namepool::NamePool;
use crate::table::FileTable;
use crate::Error;

const MAGIC: &[u8; 4] = b"FFSN";
pub const SNAPSHOT_VERSION: u32 = 2;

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
    let mut f = File::open(path)?;
    let mut buf = Vec::with_capacity(f.metadata()?.len() as usize);
    f.read_to_end(&mut buf)?;
    read_snapshot(&buf)
}

pub fn write_snapshot<W: Write>(snap: &Snapshot, w: &mut W) -> Result<(), Error> {
    w.write_all(MAGIC)?;
    put_u32(w, SNAPSHOT_VERSION)?;
    put_u32(w, snap.volume_id)?;
    put_u64(w, snap.generation)?;
    put_i64(w, snap.built_at)?;
    w.write_all(&[snap.sep])?;

    let (arena, spans) = snap.names.raw_parts();
    put_u32(w, arena.len() as u32)?;
    w.write_all(arena)?;
    put_u32(w, spans.len() as u32)?;
    for &(off, len) in spans {
        put_u32(w, off)?;
        put_u32(w, len)?;
    }

    let t = &snap.table;
    let n = t.len();
    put_u32(w, n as u32)?;
    for v in &t.frn {
        put_u64(w, *v)?;
    }
    for v in &t.parent {
        put_u32(w, *v)?;
    }
    for v in &t.name {
        put_u32(w, *v)?;
    }
    for v in &t.size {
        put_u64(w, *v)?;
    }
    for v in &t.mtime {
        put_i64(w, *v)?;
    }
    for v in &t.ctime {
        put_i64(w, *v)?;
    }
    for v in &t.attrs {
        put_u32(w, *v)?;
    }
    w.write_all(&t.flags)?;

    put_u32(w, snap.roots.len() as u32)?;
    for v in &snap.roots {
        put_u32(w, *v)?;
    }

    // Delta: nodes the index could not see when it was built. Persisting it
    // means a save does not have to rebuild the index first.
    put_u32(w, snap.delta.len() as u32)?;
    for v in &snap.delta {
        put_u32(w, *v)?;
    }

    let (by_off, by_ids, sorted, tri_keys, tri_offs, tri_ids) = snap.index.raw();
    put_u32(w, sorted.len() as u32)?;
    for v in sorted {
        put_u32(w, *v)?;
    }
    // by_name CSR is implied by the table + sorted arrays, but keeping it makes
    // loading a straight copy instead of a rebuild.
    let _ = by_off;
    let _ = by_ids;
    put_u32(w, tri_keys.len() as u32)?;
    for v in tri_keys {
        put_u32(w, *v)?;
    }
    for v in tri_offs {
        put_u32(w, *v)?;
    }
    put_u32(w, tri_ids.len() as u32)?;
    for v in tri_ids {
        put_u32(w, *v)?;
    }
    Ok(())
}

pub fn read_snapshot(buf: &[u8]) -> Result<Snapshot, Error> {
    let t0 = std::time::Instant::now();
    let mark = |label: &str| {
        if std::env::var_os("FF_DEBUG_LOAD").is_some() {
            eprintln!(
                "  [{:>6.1} ms] {label}",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    };
    let mut r = R { d: buf, p: 0 };
    if r.take(4)? != MAGIC {
        return Err(Error::Corrupt("bad magic"));
    }
    let version = r.u32()?;
    if version != SNAPSHOT_VERSION {
        return Err(Error::Corrupt("snapshot version mismatch"));
    }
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
    let mut table = FileTable::with_capacity(n);
    table.frn = read_u64s(&mut r, n)?;
    table.parent = read_u32s(&mut r, n)?;
    table.name = read_u32s(&mut r, n)?;
    table.size = read_u64s(&mut r, n)?;
    table.mtime = read_i64s(&mut r, n)?;
    table.ctime = read_i64s(&mut r, n)?;
    table.attrs = read_u32s(&mut r, n)?;
    table.flags = r.take(n)?.to_vec();
    mark("table-columns");
    table.reserve(n / 64 + 1024);
    table.rebuild_frn_map();
    mark("frn-map");

    let root_count = r.u32()? as usize;
    let roots = read_u32s(&mut r, root_count)?;

    let delta_count = r.u32()? as usize;
    let delta = read_u32s(&mut r, delta_count)?;
    let tombs = table
        .flags
        .iter()
        .filter(|f| **f & crate::model::FLAG_DELETED != 0)
        .count();

    let sorted_count = r.u32()? as usize;
    let sorted = read_u32s(&mut r, sorted_count)?;
    let key_count = r.u32()? as usize;
    let tri_keys = read_u32s(&mut r, key_count)?;
    let tri_offsets = read_u32s(&mut r, key_count + 1)?;
    let id_count = r.u32()? as usize;
    let tri_ids = read_u32s(&mut r, id_count)?;

    // by_name CSR: rebuilt from the table, cheaper than a second 40 MB section.
    mark("sorted+trigram-read");
    let index = NameIndex::rebuild(&names, &table, sorted, tri_keys, tri_offsets, tri_ids);
    mark("by-name-csr");

    Ok(Snapshot {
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
    })
}

// ------------------------------------------------------------------ io ----

fn put_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn put_u64<W: Write>(w: &mut W, v: u64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn put_i64<W: Write>(w: &mut W, v: i64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

struct R<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.p + n > self.d.len() {
            return Err(Error::Corrupt("truncated snapshot"));
        }
        let s = &self.d[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64, Error> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

fn read_u32s(r: &mut R, n: usize) -> Result<Vec<u32>, Error> {
    let bytes = r.take(n * 4)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect())
}

fn read_u64s(r: &mut R, n: usize) -> Result<Vec<u64>, Error> {
    let bytes = r.take(n * 8)?;
    Ok(bytes
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect())
}

fn read_i64s(r: &mut R, n: usize) -> Result<Vec<i64>, Error> {
    let bytes = r.take(n * 8)?;
    Ok(bytes
        .chunks_exact(8)
        .map(|c| i64::from_le_bytes(c.try_into().unwrap()))
        .collect())
}
