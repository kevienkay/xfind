//! One `FILE` record out of the NTFS Master File Table.
//!
//! `ntfs.rs` decodes `USN_RECORD`s — the kernel parses the MFT and hands us a
//! flattened summary. That summary has no size and no timestamps, which is why
//! `size:` and `modified:` return nothing on Windows. This module reads the
//! other representation: the raw record, whose attributes do carry both.
//!
//! ```text
//! FILE record  (record_size bytes, 1024 on almost every volume)
//!   0x00  char[4] Magic            "FILE" (or "BAAD" for a corrupt record)
//!   0x04  u16     UsaOffset        update sequence array, see below
//!   0x06  u16     UsaCount         sectors in this record + 1
//!   0x08  u64     Lsn
//!   0x10  u16     SequenceNumber   high 16 bits of the FRN
//!   0x12  u16     HardLinkCount
//!   0x14  u16     FirstAttributeOffset
//!   0x16  u16     Flags            0x01 in use, 0x02 directory
//!   0x18  u32     UsedSize         attributes end here
//!   0x1C  u32     AllocatedSize
//!   0x20  u64     BaseFileRecord   0 for a base record
//!   0x28  u16     NextAttributeId
//!   ...   Attribute records, terminated by 0xFFFFFFFF
//!
//! Attribute header
//!   0x00  u32 Type      0x10 $STANDARD_INFORMATION, 0x80 $DATA
//!   0x04  u32 Length    includes the header, 8-byte aligned
//!   0x08  u8  NonResident
//!   0x09  u8  NameLength
//!   0x0A  u16 NameOffset
//!   0x0C  u16 Flags
//!   0x0E  u16 Id
//!   resident:      0x10 u32 ValueLength, 0x14 u16 ValueOffset
//!   non-resident:  0x28 u64 AllocatedSize, 0x30 u64 RealSize
//!
//! $STANDARD_INFORMATION value
//!   0x00 i64 Creation, 0x08 i64 Modification, 0x10 i64 MftChange,
//!   0x18 i64 Access,   0x20 u32 FileAttributes
//! ```
//!
//! # The update sequence array
//!
//! Every sector of a record ends with the same 16-bit number, and the real last
//! two bytes of each sector are stashed in an array at `UsaOffset`. The kernel
//! does this so a torn write is detectable: if a sector's last two bytes are not
//! the expected number, the record is half-written and must be discarded. A
//! parser that skips this step reads two garbage bytes in every 512 and, worse,
//! cannot tell a good record from a torn one — so `parse` applies the fixups and
//! refuses the record when they do not match.
//!
//! # What this does not handle
//!
//! * **Attribute lists.** If a file has more attributes than fit in one record,
//!   the base record holds an `$ATTRIBUTE_LIST` and the rest live in extension
//!   records. This parser reads base records only, so such a file reports
//!   `SIZE_UNKNOWN` rather than a wrong size. Rare for user files; common for
//!   the very large system files that nobody searches for.
//! * **Alternate data streams.** Only the unnamed `$DATA` stream counts, which
//!   is what Explorer and `dir` report.

use fastfind_core::model::{ATTR_DIRECTORY, SIZE_UNKNOWN, TIME_UNKNOWN};

/// `FILE` — a record that has not been torn or zeroed.
const MAGIC: [u8; 4] = *b"FILE";
const FLAG_IN_USE: u16 = 0x0001;
const FLAG_DIRECTORY: u16 = 0x0002;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

/// 1601-01-01 in 100 ns ticks, i.e. the FILETIME epoch as a signed count from
/// the Unix epoch. Subtracting is the whole conversion.
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// What one record says about its file.
///
/// `size` is `SIZE_UNKNOWN` for directories: an NTFS directory has no size in
/// the sense a search result shows, and reporting its index allocation would be
/// a number that changes for no reason a user cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    pub in_use: bool,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub atime: i64,
    pub attrs: u32,
}

impl FileMeta {
    const EMPTY: FileMeta = FileMeta {
        in_use: false,
        is_dir: false,
        size: SIZE_UNKNOWN,
        mtime: TIME_UNKNOWN,
        ctime: TIME_UNKNOWN,
        atime: TIME_UNKNOWN,
        attrs: 0,
    };
}

/// Decode one record, applying its update sequence array in place.
///
/// Takes `&mut` because the fixups overwrite the placeholder bytes — the record
/// cannot be parsed twice, which is fine because it is read into a scratch
/// buffer that is reused for the next one.
///
/// Returns `None` for anything that is not a whole, intact base record: a
/// zeroed page, a `BAAD` marker, a torn record whose sequence numbers disagree,
/// or an extension record (whose attributes belong to another file).
pub fn parse(record: &mut [u8]) -> Option<FileMeta> {
    if record.len() < 0x30 {
        return None;
    }
    if record[0..4] != MAGIC {
        // Also covers `BAAD` (the kernel's marker for a record it could not
        // read) and the all-zero tail of a sparse MFT.
        return None;
    }
    let usa_off = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    apply_fixups(record, usa_off, usa_count)?;

    let flags = u16::from_le_bytes([record[0x16], record[0x17]]);
    // An extension record's attributes describe the file whose base record
    // points at it, not the file this record number names.
    if u64::from_le_bytes(record[0x20..0x28].try_into().ok()?) != 0 {
        return None;
    }

    let used = u32::from_le_bytes(record[0x18..0x1C].try_into().ok()?) as usize;
    let first = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
    let end = used.min(record.len());

    let mut meta = FileMeta {
        in_use: flags & FLAG_IN_USE != 0,
        is_dir: flags & FLAG_DIRECTORY != 0,
        ..FileMeta::EMPTY
    };
    if meta.is_dir {
        meta.attrs |= ATTR_DIRECTORY;
    }

    let mut off = first;
    while off + 8 <= end {
        let ty = u32::from_le_bytes(record[off..off + 4].try_into().ok()?);
        if ty == ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(record[off + 4..off + 8].try_into().ok()?) as usize;
        // A zero or negative length would spin forever on a corrupt record.
        if len < 16 || off + len > end {
            break;
        }
        let attr = &record[off..off + len];
        let non_resident = attr[0x08] != 0;
        let name_len = attr[0x09];

        match ty {
            ATTR_STANDARD_INFORMATION if !non_resident => {
                if let Some(v) = resident_value(attr) {
                    if v.len() >= 0x24 {
                        meta.ctime = filetime(&v[0x00..0x08]);
                        meta.mtime = filetime(&v[0x08..0x10]);
                        meta.atime = filetime(&v[0x18..0x20]);
                        meta.attrs |= u32::from_le_bytes(v[0x20..0x24].try_into().ok()?);
                    }
                }
            }
            // Alternate data streams have a name; the file's own size is the
            // unnamed one.
            ATTR_DATA if name_len == 0 && !meta.is_dir => {
                meta.size = if non_resident {
                    u64::from_le_bytes(attr[0x30..0x38].try_into().ok()?)
                } else {
                    resident_value(attr).map(|v| v.len() as u64).unwrap_or(0)
                };
            }
            _ => {}
        }

        off += len;
    }

    Some(meta)
}

/// What the update sequence array said about a record's sectors.
///
/// There are two legitimate shapes for the same record and no flag anywhere
/// that distinguishes them. A raw read off the volume — or of the `$MFT` file —
/// gives the on-disk form, where every sector's last two bytes hold the same
/// sequence number and the bytes they displaced live in the array. But NTFS
/// keeps its records in cache *after* restoring those bytes, and hands that
/// form out through `FSCTL_GET_NTFS_FILE_RECORD`: no trailer carries the
/// sequence number, because the trailers are real data again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fixups {
    /// On-disk form: the displaced bytes have been put back.
    Restored,
    /// Already restored by the filesystem. Nothing to do, and nothing wrong.
    AlreadyApplied,
}

/// Restore the two bytes the kernel moved into the update sequence array.
///
/// Returns `None` when the record is torn — some sectors carry the sequence
/// number and others do not, which is what a half-written record looks like
/// when it is read mid-update.
fn apply_fixups(record: &mut [u8], usa_off: usize, usa_count: usize) -> Option<Fixups> {
    // One entry is the number itself, so a record must have at least two.
    if usa_count < 2 {
        return None;
    }
    let sectors = usa_count - 1;
    if record.len() % sectors != 0 {
        return None;
    }
    let sector_size = record.len() / sectors;
    if sector_size < 2 || usa_off + usa_count * 2 > record.len() {
        return None;
    }
    let usn = [record[usa_off], record[usa_off + 1]];
    let matching = (1..usa_count)
        .filter(|&i| {
            let trailer = i * sector_size - 2;
            record[trailer..trailer + 2] == usn
        })
        .count();

    if matching == 0 {
        return Some(Fixups::AlreadyApplied);
    }
    if matching != sectors {
        return None;
    }
    for i in 1..usa_count {
        let trailer = i * sector_size - 2;
        let saved = usa_off + i * 2;
        record[trailer] = record[saved];
        record[trailer + 1] = record[saved + 1];
    }
    Some(Fixups::Restored)
}

/// A one-line dump of a record's header, for when `parse` says no.
///
/// The only way to tell "this is not a FILE record at all" from "this is one
/// whose update sequence array has already been applied" is to look at the
/// numbers: a valid on-disk record has `usa_count` equal to its sector count
/// plus one, and every sector trailer equal to the number at `usa_off`.
pub fn diagnose(record: &[u8]) -> String {
    if record.len() < 0x30 {
        return format!("{} bytes, shorter than a header", record.len());
    }
    let u16at = |o: usize| u16::from_le_bytes([record[o], record[o + 1]]);
    let u32at = |o: usize| u32::from_le_bytes(record[o..o + 4].try_into().unwrap());
    let u64at = |o: usize| u64::from_le_bytes(record[o..o + 8].try_into().unwrap());

    let usa_off = u16at(4) as usize;
    let usa_count = u16at(6) as usize;
    let usn = if usa_off + 2 <= record.len() {
        u16at(usa_off)
    } else {
        0
    };
    let sectors = usa_count.saturating_sub(1).max(1);
    let sector = record.len() / sectors;
    let trailers: Vec<String> = (1..=sectors)
        .filter_map(|i| {
            let t = i * sector;
            (t <= record.len() && t >= 2).then(|| format!("{:04x}", u16at(t - 2)))
        })
        .collect();
    let head: String = record[..record.len().min(48)]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        "len {} magic {:?} usa_off {usa_off:#x} usa_count {usa_count} usn {usn:#06x} \
         trailers {trailers:?} flags {:#06x} base {} used {} first_attr {:#x} head {head}",
        record.len(),
        String::from_utf8_lossy(&record[0..4]),
        u16at(0x16),
        u64at(0x20),
        u32at(0x18),
        u16at(0x14),
    )
}

fn resident_value(attr: &[u8]) -> Option<&[u8]> {
    if attr.len() < 0x18 {
        return None;
    }
    let len = u32::from_le_bytes(attr[0x10..0x14].try_into().ok()?) as usize;
    let off = u16::from_le_bytes([attr[0x14], attr[0x15]]) as usize;
    if off.checked_add(len)? > attr.len() {
        return None;
    }
    Some(&attr[off..off + len])
}

/// FILETIME (100 ns ticks since 1601) to Unix seconds.
///
/// Zero means "not set" rather than 1601 — a record written by a tool that does
/// not track a timestamp leaves the field empty, and rendering that as the year
/// 1601 would sort it below everything for no reason.
fn filetime(raw: &[u8]) -> i64 {
    let ft = i64::from_le_bytes(raw.try_into().unwrap_or([0; 8]));
    if ft == 0 {
        return TIME_UNKNOWN;
    }
    (ft - FILETIME_UNIX_EPOCH) / TICKS_PER_SECOND
}

/// Where a volume keeps its metadata, from its boot sector.
///
/// `$MFT` is a file, and its first record is always at `mft_lcn` — that is the
/// one fixed point in the whole scheme. Every other record has to be reached by
/// following that file's data runs, because the table is not contiguous on any
/// volume that has been used for a while.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub record_size: u32,
    /// Cluster holding record 0 of `$MFT`.
    pub mft_lcn: u64,
}

impl Geometry {
    pub fn cluster_size(&self) -> u64 {
        self.bytes_per_sector as u64 * self.sectors_per_cluster as u64
    }
}

/// One extent of a file: `clusters` clusters starting at `lcn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub lcn: u64,
    pub clusters: u64,
}

/// Decode a mapping-pairs runlist — where a non-resident attribute's bytes are.
///
/// Each entry is a header byte, then the run length, then the run's offset from
/// the *previous* run. Both are variable width, given by the header's two
/// nibbles, and the offset is signed because a file can go backwards on the
/// disk. A zero header ends the list.
///
/// The sign extension is the part that is easy to skip and impossible to notice
/// until a file has three or more runs: without it every run after a backwards
/// jump lands terabytes away.
pub fn decode_runs(runlist: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    let mut i = 0;
    while i < runlist.len() {
        let head = runlist[i];
        if head == 0 {
            return Some(runs);
        }
        i += 1;
        let len_bytes = (head & 0x0F) as usize;
        let off_bytes = (head >> 4) as usize;
        // A run with no offset field is a hole. `$MFT` has none: the table is
        // allocated, and treating a hole as "same LCN as before" would read the
        // previous run twice and number the records wrong.
        if len_bytes == 0 || len_bytes > 8 || off_bytes == 0 || off_bytes > 8 {
            return None;
        }
        if i + len_bytes + off_bytes > runlist.len() {
            return None;
        }
        let mut clusters = 0u64;
        for k in 0..len_bytes {
            clusters |= (runlist[i + k] as u64) << (8 * k);
        }
        i += len_bytes;
        let mut delta = 0i64;
        for k in 0..off_bytes {
            delta |= (runlist[i + k] as i64) << (8 * k);
        }
        if off_bytes < 8 {
            let shift = 64 - off_bytes * 8;
            delta = (delta << shift) >> shift;
        }
        i += off_bytes;
        lcn = lcn.checked_add(delta)?;
        if clusters == 0 || lcn < 0 {
            return None;
        }
        runs.push(Run {
            lcn: lcn as u64,
            clusters,
        });
    }
    Some(runs)
}

/// The mapping pairs of a record's unnamed `$DATA` attribute.
///
/// Only `$MFT` needs this, and only once: record 0 says where the rest of the
/// table is, which is the bootstrap that makes a raw read of the volume
/// possible at all.
pub fn data_runs(record: &mut [u8]) -> Option<Vec<u8>> {
    if record.len() < 0x30 || record[0..4] != MAGIC {
        return None;
    }
    let usa_off = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    apply_fixups(record, usa_off, usa_count)?;

    let used = u32::from_le_bytes(record[0x18..0x1C].try_into().ok()?) as usize;
    let end = used.min(record.len());
    let mut off = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
    while off + 8 <= end {
        let ty = u32::from_le_bytes(record[off..off + 4].try_into().ok()?);
        if ty == ATTR_END {
            break;
        }
        let len = u32::from_le_bytes(record[off + 4..off + 8].try_into().ok()?) as usize;
        if len < 16 || off + len > end {
            break;
        }
        let attr = &record[off..off + len];
        // Alternate data streams are named; the file's own bytes are the
        // unnamed one.
        if ty == ATTR_DATA && attr[0x08] != 0 && attr[0x09] == 0 && attr.len() >= 0x28 {
            let at = u16::from_le_bytes([attr[0x20], attr[0x21]]) as usize;
            if at < 0x28 || at > attr.len() {
                return None;
            }
            return Some(attr[at..].to_vec());
        }
        off += len;
    }
    None
}

/// Bytes per FILE record, from the volume boot sector.
///
/// `ClustersPerFileRecordSegment` is a signed byte: positive is a cluster count,
/// negative is a power of two. Almost every NTFS volume uses `-10`, i.e. 1024
/// bytes, but a parser that assumes 1024 reads every record at the wrong offset
/// on the volumes that do not.
pub fn geometry(boot_sector: &[u8]) -> Option<Geometry> {
    if boot_sector.len() < 0x48 || &boot_sector[3..11] != b"NTFS    " {
        return None;
    }
    let bytes_per_sector = u16::from_le_bytes([boot_sector[0x0B], boot_sector[0x0C]]) as u32;
    let sectors_per_cluster = boot_sector[0x0D] as u32;
    let per_record = boot_sector[0x40] as i8;
    if bytes_per_sector == 0 || sectors_per_cluster == 0 {
        return None;
    }
    let record_size = if per_record > 0 {
        bytes_per_sector * per_record as u32
    } else {
        // -n means 2^n bytes, independent of the sector size.
        1u32.checked_shl(per_record.unsigned_abs() as u32)?
    };
    // A record smaller than the header cannot hold anything.
    if !(0x30..=64 * 1024).contains(&record_size) {
        return None;
    }
    Some(Geometry {
        bytes_per_sector,
        sectors_per_cluster,
        record_size,
        mft_lcn: u64::from_le_bytes(boot_sector[0x30..0x38].try_into().ok()?),
    })
}

pub fn record_size(boot_sector: &[u8]) -> Option<u32> {
    geometry(boot_sector).map(|g| g.record_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REC: usize = 1024;
    const SECTOR: usize = 512;
    const USA_OFF: usize = 0x30;
    const FIRST_ATTR: usize = 0x38;

    /// Build a record the way the kernel lays one out, including the update
    /// sequence array — the point is to exercise the fixups, so a builder that
    /// skipped them would test the wrong thing.
    fn build(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; REC];
        r[0..4].copy_from_slice(&MAGIC);
        r[4..6].copy_from_slice(&(USA_OFF as u16).to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // 2 sectors + the number
        r[0x10..0x12].copy_from_slice(&1u16.to_le_bytes()); // sequence
        r[0x14..0x16].copy_from_slice(&(FIRST_ATTR as u16).to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());

        let mut off = FIRST_ATTR;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        off += 8;
        r[0x18..0x1C].copy_from_slice(&(off as u32).to_le_bytes());

        // Now stamp the sectors: every sector ends with the same number, and
        // the bytes it displaced live in the array. The number is deliberately
        // not zero, so a zeroed record cannot pass the check by accident.
        r[USA_OFF] = 0xAA;
        r[USA_OFF + 1] = 0xBB;
        for i in 1..3usize {
            let t = i * SECTOR - 2;
            r[USA_OFF + i * 2] = r[t];
            r[USA_OFF + i * 2 + 1] = r[t + 1];
            r[t] = 0xAA;
            r[t + 1] = 0xBB;
        }
        r
    }

    fn resident(ty: u32, value: &[u8]) -> Vec<u8> {
        let voff = 0x18;
        let mut len = voff + value.len();
        len = (len + 7) & !7;
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&ty.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[0x08] = 0;
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&(voff as u16).to_le_bytes());
        a[voff..voff + value.len()].copy_from_slice(value);
        a
    }

    fn non_resident(ty: u32, real_size: u64, name: &str) -> Vec<u8> {
        let name_off = 0x40;
        let name16: Vec<u16> = name.encode_utf16().collect();
        let mut len = name_off + name16.len() * 2;
        len = (len + 7) & !7;
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&ty.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[0x08] = 1;
        a[0x09] = name16.len() as u8;
        a[0x0A..0x0C].copy_from_slice(&(name_off as u16).to_le_bytes());
        a[0x28..0x30].copy_from_slice(&(real_size + 4096).to_le_bytes());
        a[0x30..0x38].copy_from_slice(&real_size.to_le_bytes());
        for (i, u) in name16.iter().enumerate() {
            a[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        a
    }

    fn std_info(mtime_unix: i64, attrs: u32) -> Vec<u8> {
        let mut v = vec![0u8; 0x48];
        let ft = |s: i64| -> i64 {
            if s == TIME_UNKNOWN {
                0
            } else {
                s * TICKS_PER_SECOND + FILETIME_UNIX_EPOCH
            }
        };
        v[0x00..0x08].copy_from_slice(&ft(mtime_unix - 100).to_le_bytes());
        v[0x08..0x10].copy_from_slice(&ft(mtime_unix).to_le_bytes());
        v[0x10..0x18].copy_from_slice(&ft(mtime_unix - 50).to_le_bytes());
        v[0x18..0x20].copy_from_slice(&ft(mtime_unix - 10).to_le_bytes());
        v[0x20..0x24].copy_from_slice(&attrs.to_le_bytes());
        v
    }

    #[test]
    fn a_file_record_yields_size_and_times() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                // Resident data has to fit inside the record, which is why any
                // file over a few hundred bytes is non-resident.
                resident(ATTR_DATA, &[0u8; 200]),
            ],
        );
        let m = parse(&mut r).unwrap();
        assert!(m.in_use);
        assert!(!m.is_dir);
        assert_eq!(m.size, 200);
        assert_eq!(m.mtime, 1_700_000_000);
        assert_eq!(m.ctime, 1_699_999_900);
        assert_eq!(m.atime, 1_699_999_990);
    }

    /// The case that matters on a real disk: a file big enough that its data is
    /// not resident in the record. The size then lives at 0x30, not 0x10, and
    /// reading the resident field instead yields a plausible-looking garbage
    /// number rather than an obvious zero.
    #[test]
    fn a_non_resident_data_stream_reports_its_real_size() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                non_resident(ATTR_DATA, 5_000_000_000, ""),
            ],
        );
        let m = parse(&mut r).unwrap();
        assert_eq!(m.size, 5_000_000_000);
    }

    /// A named `$DATA` attribute is an alternate data stream. Taking it would
    /// report the size of a thumbnail or a zone identifier instead of the file.
    #[test]
    fn an_alternate_data_stream_is_not_the_file_size() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                resident(ATTR_DATA, &[0u8; 64]),
                non_resident(ATTR_DATA, 26, "Zone.Identifier"),
            ],
        );
        let m = parse(&mut r).unwrap();
        assert_eq!(m.size, 64);
    }

    #[test]
    fn a_directory_has_no_size_but_keeps_its_times() {
        let mut r = build(
            FLAG_IN_USE | FLAG_DIRECTORY,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x10)),
                non_resident(ATTR_DATA, 8192, ""),
            ],
        );
        let m = parse(&mut r).unwrap();
        assert!(m.is_dir);
        assert_eq!(
            m.size, SIZE_UNKNOWN,
            "a directory's $INDEX_ALLOCATION is not its size"
        );
        assert_eq!(m.mtime, 1_700_000_000);
        assert_eq!(m.attrs & ATTR_DIRECTORY, ATTR_DIRECTORY);
    }

    /// A torn record is the whole reason the update sequence array exists. If
    /// the trailer disagrees, the record is half-written and its attributes are
    /// pointing at whatever the previous occupant left there.
    #[test]
    fn a_torn_record_is_refused() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[resident(
                ATTR_STANDARD_INFORMATION,
                &std_info(1_700_000_000, 0x20),
            )],
        );
        r[SECTOR - 2] ^= 0xFF;
        assert!(parse(&mut r).is_none());
    }

    #[test]
    fn the_fixup_restores_the_bytes_it_displaced() {
        // Put a recognisable value in the last two bytes of sector 0, which is
        // where the $DATA size would be for a record small enough to fit there.
        let mut r = build(FLAG_IN_USE, 0, &[]);
        r[SECTOR - 2] = 0x34;
        r[SECTOR - 1] = 0x12;
        // Re-stamp so the builder's saved copy matches the new value.
        r[USA_OFF + 2] = 0x34;
        r[USA_OFF + 3] = 0x12;
        r[SECTOR - 2] = 0xAA;
        r[SECTOR - 1] = 0xBB;
        assert_eq!(
            apply_fixups(&mut r, USA_OFF, 3),
            Some(Fixups::Restored)
        );
        assert_eq!(&r[SECTOR - 2..SECTOR], &[0x34, 0x12]);
    }

    #[test]
    fn zeroed_and_bad_records_are_refused() {
        assert!(parse(&mut vec![0u8; REC]).is_none());
        let mut bad = vec![0u8; REC];
        bad[0..4].copy_from_slice(b"BAAD");
        assert!(parse(&mut bad).is_none());
        assert!(parse(&mut []).is_none());
        assert!(parse(&mut [0u8; 8]).is_none());
    }

    /// A deleted record still has its old attributes. The enumerator never
    /// hands one out, but the MFT scan walks every slot, so the flag has to
    /// survive parsing or a deleted file reappears with a stale size.
    #[test]
    fn a_deleted_record_is_reported_but_flagged() {
        let mut r = build(
            0,
            0,
            &[resident(
                ATTR_STANDARD_INFORMATION,
                &std_info(1_700_000_000, 0x20),
            )],
        );
        let m = parse(&mut r).unwrap();
        assert!(!m.in_use);
    }

    #[test]
    fn an_extension_record_is_not_a_file() {
        let mut r = build(
            FLAG_IN_USE,
            42,
            &[resident(
                ATTR_STANDARD_INFORMATION,
                &std_info(1_700_000_000, 0x20),
            )],
        );
        assert!(
            parse(&mut r).is_none(),
            "base_file_record != 0 means extension"
        );
    }

    /// A record with no `$DATA` (or one whose attributes spilled into an
    /// extension record) must say "unknown", not "zero". Zero is a size.
    #[test]
    fn a_missing_data_attribute_is_unknown_not_zero() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[resident(
                ATTR_STANDARD_INFORMATION,
                &std_info(1_700_000_000, 0x20),
            )],
        );
        assert_eq!(parse(&mut r).unwrap().size, SIZE_UNKNOWN);
    }

    #[test]
    fn a_zero_timestamp_is_unknown_not_1601() {
        let mut v = vec![0u8; 0x48];
        v[0x20..0x24].copy_from_slice(&0x20u32.to_le_bytes());
        let mut r = build(FLAG_IN_USE, 0, &[resident(ATTR_STANDARD_INFORMATION, &v)]);
        let m = parse(&mut r).unwrap();
        assert_eq!(m.mtime, TIME_UNKNOWN);
        assert_eq!(m.ctime, TIME_UNKNOWN);
    }

    /// The attribute walk must not run off the end of a record whose length
    /// fields are nonsense. A zero-length attribute would otherwise loop
    /// forever on a corrupt volume, which is a hang in the indexer.
    #[test]
    fn a_zero_length_attribute_stops_the_walk() {
        let mut a = resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20));
        a[4..8].copy_from_slice(&0u32.to_le_bytes());
        let mut r = build(FLAG_IN_USE, 0, &[a]);
        // Parsing terminates and simply finds nothing.
        assert_eq!(parse(&mut r).unwrap().size, SIZE_UNKNOWN);
    }

    #[test]
    fn the_record_size_comes_from_the_boot_sector() {
        let mut boot = vec![0u8; 512];
        boot[3..11].copy_from_slice(b"NTFS    ");
        boot[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        boot[0x0D] = 8;
        // -10: 2^10 = 1024 bytes, the usual case.
        boot[0x40] = (-10i8) as u8;
        assert_eq!(record_size(&boot), Some(1024));
        // Positive: a cluster count.
        boot[0x40] = 2;
        assert_eq!(record_size(&boot), Some(1024));
        // Not NTFS.
        boot[3..11].copy_from_slice(b"MSDOS5.0");
        assert_eq!(record_size(&boot), None);
    }

    #[test]
    fn the_geometry_names_where_the_table_starts() {
        let mut boot = vec![0u8; 512];
        boot[3..11].copy_from_slice(b"NTFS    ");
        boot[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        boot[0x0D] = 8; // 8 sectors of 512 = a 4 KB cluster
        boot[0x30..0x38].copy_from_slice(&0x0000_0000_000C_0000u64.to_le_bytes());
        boot[0x40] = (-10i8) as u8;

        let g = geometry(&boot).expect("geometry");
        assert_eq!(g.record_size, 1024);
        assert_eq!(g.cluster_size(), 4096);
        assert_eq!(g.mft_lcn, 0xC0000);
    }

    /// Zero sectors per cluster would make the cluster size zero and every
    /// offset derived from it zero as well.
    #[test]
    fn a_boot_sector_without_clusters_is_refused() {
        let mut boot = vec![0u8; 512];
        boot[3..11].copy_from_slice(b"NTFS    ");
        boot[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        boot[0x40] = (-10i8) as u8;
        assert_eq!(geometry(&boot), None);
    }

    /// One run. The header's low nibble is the width of the length field and
    /// the high nibble the width of the offset, so `0x11` is one byte each.
    #[test]
    fn one_run_decodes_to_its_cluster_count_and_position() {
        let runs = decode_runs(&[0x11, 0x18, 0x03, 0x00]).expect("runs");
        assert_eq!(
            runs,
            vec![Run {
                lcn: 3,
                clusters: 0x18
            }]
        );
    }

    /// The offset of every run after the first is relative to the one before
    /// it, and signed. A runlist that only ever went forwards would not need
    /// the sign extension; a real one does, and getting it wrong puts the run
    /// petabytes away instead of a few clusters back.
    #[test]
    fn later_runs_are_relative_to_the_previous_one_and_can_go_backwards() {
        // 24 clusters at 3, then 8 clusters at 3 + 40, then 4 clusters at
        // 43 - 11 = 32.
        let runs = decode_runs(&[0x11, 0x18, 0x03, 0x11, 0x08, 0x28, 0x11, 0x04, 0xF5, 0x00])
            .expect("runs");
        assert_eq!(
            runs,
            vec![
                Run {
                    lcn: 3,
                    clusters: 0x18
                },
                Run {
                    lcn: 43,
                    clusters: 8
                },
                Run {
                    lcn: 32,
                    clusters: 4
                },
            ]
        );
    }

    /// A two-byte length, which is how the larger runs of a big table are
    /// written.
    #[test]
    fn a_two_byte_run_length_is_read_low_byte_first() {
        let runs = decode_runs(&[0x12, 0x00, 0x02, 0x05, 0x00]).expect("runs");
        assert_eq!(
            runs,
            vec![Run {
                lcn: 5,
                clusters: 0x200
            }]
        );
    }

    /// A hole has no offset field. `$MFT` never has one, and reading it as
    /// "the same place as last time" would number the records wrong.
    #[test]
    fn a_sparse_run_is_refused_rather_than_read_twice() {
        assert_eq!(decode_runs(&[0x01, 0x10, 0x00]), None);
    }

    /// Truncated input must not panic and must not invent a run.
    #[test]
    fn a_truncated_runlist_is_refused() {
        assert_eq!(decode_runs(&[0x21, 0x18]), None);
        assert_eq!(decode_runs(&[0x00]), Some(Vec::new()));
    }

    /// The form NTFS hands out through `FSCTL_GET_NTFS_FILE_RECORD` has the
    /// sector trailers already restored, so no trailer carries the sequence
    /// number. That is a whole, healthy record — the first version of this
    /// parser refused every record a real volume produced because it only knew
    /// the on-disk form.
    #[test]
    fn a_record_the_filesystem_already_fixed_up_is_still_a_record() {
        let attrs = [
            resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
            non_resident(ATTR_DATA, 300_000, ""),
        ];
        let mut raw = build(FLAG_IN_USE, 0, &attrs);
        let want = parse(&mut raw).expect("on-disk form");

        // Restore the trailers without removing the sequence number: exactly
        // what the cache holds.
        let mut cached = build(FLAG_IN_USE, 0, &attrs);
        for i in 1..3usize {
            let t = i * SECTOR - 2;
            cached[t] = cached[USA_OFF + i * 2];
            cached[t + 1] = cached[USA_OFF + i * 2 + 1];
        }
        let got = parse(&mut cached).expect("cached form");

        assert_eq!(got.size, want.size);
        assert_eq!(got.mtime, want.mtime);
        assert_eq!(got.ctime, want.ctime);
        assert!(got.in_use);
    }

    /// Record 0 of `$MFT` says where the rest of `$MFT` is. Without that, a
    /// raw read of the volume can reach exactly one record.
    #[test]
    fn the_data_runs_of_a_record_come_back_as_a_runlist() {
        let mut attr = non_resident(ATTR_DATA, 4 << 20, "");
        // Room for the mapping pairs, and a header that points at them the way
        // a real record does. `non_resident` builds a header with no runlist
        // because a size is all the parser needs from it.
        attr.resize(0x48, 0);
        attr[4..8].copy_from_slice(&0x48u32.to_le_bytes());
        attr[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        attr[0x40..0x44].copy_from_slice(&[0x11, 0x18, 0x03, 0x00]);
        let mut r = build(FLAG_IN_USE, 0, &[attr]);

        let runlist = data_runs(&mut r).expect("runlist");
        // The runlist runs to the end of the attribute, padding included;
        // the zero terminator is what ends it.
        assert_eq!(&runlist[..4], &[0x11, 0x18, 0x03, 0x00]);
        assert_eq!(
            decode_runs(&runlist).expect("runs"),
            vec![Run {
                lcn: 3,
                clusters: 0x18
            }]
        );
    }

    /// A file small enough to be resident has no runlist, and asking for one
    /// must say so rather than return an empty list that reads as "no bytes".
    #[test]
    fn a_resident_data_attribute_has_no_runs() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[resident(ATTR_DATA, &[0u8; 64])],
        );
        assert_eq!(data_runs(&mut r), None);
    }
}
