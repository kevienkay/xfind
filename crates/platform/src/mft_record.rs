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
//!   0x00  u32 Type      0x10 $STANDARD_INFORMATION, 0x30 $FILE_NAME, 0x80 $DATA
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
//!
//! $FILE_NAME value (always resident)
//!   0x00 u64 ParentDirectory
//!   0x08 i64 Creation, 0x10 i64 Modification, 0x18 i64 MftChange,
//!   0x20 i64 Access,   0x28 u64 AllocatedSize, 0x30 u64 RealSize
//!   0x40 u8  NameLength   in UTF-16 units
//!   0x41 u8  Namespace    0 POSIX, 1 Win32, 2 DOS, 3 Win32&DOS
//!   0x42 ... Name         UTF-16LE, no terminator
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
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

/// The 8.3 short-name namespace. An alias, never the name of a file.
const NS_DOS: u8 = 2;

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
    walk(record).map(Attrs::finish)
}

/// Decode one record including the name that identifies it.
///
/// The name goes into `name` instead of coming back as a slice: it is UTF-16 on
/// disk, so it has to be decoded, and a caller walking three million records
/// cannot allocate a `String` per record.
///
/// This is the function the index build uses. `USN_RECORD` was believed to be
/// the only place a name lived, which is why the build read the volume twice —
/// but `$FILE_NAME` carries the name *and* the parent, while the same record's
/// `$STANDARD_INFORMATION` and `$DATA` carry the times and the size. One pass
/// has everything the two-stream merge was assembling.
///
/// `None` when the record has no `$FILE_NAME` at all. For a base record that is
/// in use, that means a corrupt one: a file without a name does not exist.
pub fn parse_full(record: &mut [u8], name: &mut String) -> Option<RecordInfo> {
    // Cleared up front: on the `None` paths below the caller must not be left
    // holding the previous record's name.
    name.clear();
    let a = walk(record)?;
    let (start, len) = a.name?;
    crate::ntfs::decode_utf16(&record[start..start + len], name);
    let parent_frn = a.parent_frn;
    let sequence = a.sequence;
    let names = a.names;
    let attr_list = a.attr_list;
    Some(RecordInfo {
        meta: a.finish(),
        parent_frn,
        sequence,
        names,
        attr_list,
    })
}

/// Every name the record carries, skipping 8.3 aliases.
///
/// A record can name one file in several directories — hard links — and can
/// also carry a DOS alias. `parse_full` returns one of them, because the index
/// keeps one entry per record, but *which* one is arbitrary: the USN stream and
/// this parser can legitimately pick different names for the same file. A test
/// that compares the two readers needs the whole set to tell a bug from a
/// different pick.
///
/// `None` when the set is not the whole set: the record is unreadable, or it
/// carries an `$ATTRIBUTE_LIST`, which means some of its names live in an
/// extension record this parser does not follow. `AppPackage*` resources are
/// the case that found this — one file with a dozen hard links, and the base
/// record holding only some of them. A caller must not read `Some` as "these
/// are all the names" without checking, but may read it as "these are the ones
/// this record holds".
pub fn all_names(record: &mut [u8], out: &mut Vec<String>) -> Option<usize> {
    out.clear();
    if record.len() < 0x30 || record[0..4] != MAGIC {
        return None;
    }
    let usa_off = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    if apply_fixups(record, usa_off, usa_count).is_none() {
        return None;
    }
    let complete = visit_links(record, |_, name| out.push(name));
    complete.then_some(out.len())
}

/// Read long-name directory entries from an already fixed-up FILE record.
/// Returning false signals that additional names can live in other records.
fn visit_links(record: &[u8], mut emit: impl FnMut(u64, String)) -> bool {
    let used = u32::from_le_bytes(record[0x18..0x1C].try_into().unwrap_or([0; 4])) as usize;
    let first = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
    let end = used.min(record.len());

    let mut has_list = false;
    let mut off = first;
    while off + 8 <= end {
        let ty = u32::from_le_bytes(record[off..off + 4].try_into().unwrap_or([0; 4]));
        if ty == ATTR_END {
            break;
        }
        let len =
            u32::from_le_bytes(record[off + 4..off + 8].try_into().unwrap_or([0; 4])) as usize;
        if len < 16 || off + len > end {
            break;
        }
        let attr = &record[off..off + len];
        if ty == ATTR_ATTRIBUTE_LIST {
            has_list = true;
        }
        if ty == ATTR_FILE_NAME && attr[0x08] == 0 {
            if let Some((at, at_len)) = resident_range(attr) {
                if at_len >= 0x42 {
                    let v = &attr[at..at + at_len];
                    let chars = v[0x40] as usize;
                    let bytes = chars * 2;
                    if v[0x41] != NS_DOS && 0x42 + bytes <= at_len {
                        let mut s = String::new();
                        crate::ntfs::decode_utf16(&v[0x42..0x42 + bytes], &mut s);
                        emit(u64::from_le_bytes(v[..8].try_into().unwrap()), s);
                    }
                }
            }
        }
        off += len;
    }
    !has_list
}

/// Additional directory entries in a base record, after parse_full.
/// Skip the primary entry, not all entries with its basename: hard links
/// in different folders can have identical names.
pub fn additional_links(record: &[u8], info: &RecordInfo, primary: &str) -> Vec<(u64, String)> {
    let mut links = Vec::new();
    if info.names > 1 && !info.meta.is_dir && record.len() >= 0x30 {
        visit_links(record, |parent, name| {
            if !name.is_empty() && (parent != info.parent_frn || name != primary) {
                links.push((parent, name));
            }
        });
    }
    links
}

/// NTFS file record numbers are 32-bit on the supported volumes. Keep
/// the sequence and record number intact, with the extra name's ordinal
/// in bits 32..47. Refuse unsupported layouts rather than truncate IDs.
pub fn link_key(frn: u64, index: usize) -> Option<u64> {
    if frn & 0x0000_ffff_0000_0000 != 0 {
        return None;
    }
    let ordinal = u16::try_from(index.checked_add(1)?).ok()?;
    Some(frn | (u64::from(ordinal) << 32))
}

/// A base record's file, with the parent that places it in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordInfo {
    pub meta: FileMeta,
    pub parent_frn: u64,
    /// The high 16 bits of this record's own file reference number. The low 48
    /// are the record index, which the caller already has — but a parent's FRN
    /// is the full 64 bits, so an entry built from the index alone would never
    /// match the parent that names it.
    pub sequence: u16,
    /// How many `$FILE_NAME` attributes the record carries, 8.3 aliases
    /// included.
    ///
    /// More than one means the file has hard links (or a DOS alias), and since
    /// `parse_full` returns *one* name, the caller is indexing one directory
    /// entry out of several. `docs/HARDLINKS.md` is why that is a number rather
    /// than a silence: the POSIX walk indexes every entry, and a Windows volume
    /// that quietly does something else makes `fastfind` two products.
    ///
    /// Counted in the attribute loop that already runs, so this costs nothing.
    pub names: u32,
    /// Whether the record has an `$ATTRIBUTE_LIST`, i.e. some of its attributes
    /// — including possibly some of its `$FILE_NAME`s — live in extension
    /// records this parser does not follow.
    ///
    /// `names` is then a lower bound, and `size` may be `SIZE_UNKNOWN`. Reported
    /// so that "how much of this volume did we actually read" has an answer.
    pub attr_list: bool,
}

/// What one pass over a record's attributes found.
///
/// `name` is a byte range into the record rather than a `String`: decoding
/// UTF-16 allocates, and `parse` does not need the name at all.
struct Attrs {
    meta: FileMeta,
    parent_frn: u64,
    /// This record's own sequence number, the high 16 bits of its FRN.
    sequence: u16,
    /// Offset and byte length of the name inside the record.
    name: Option<(usize, usize)>,
    /// Whether `name` came from the 8.3 namespace — true only when that was the
    /// only name the record had.
    name_is_dos: bool,
    /// `$FILE_NAME`'s real size. `$DATA` wins when it is there, but a file whose
    /// streams were split by an `$ATTRIBUTE_LIST` keeps its `$DATA` in an
    /// extension record, and this field is still right.
    file_name_size: u64,
    /// Whether `$DATA` was found — including a zero-length one, because an
    /// empty file really is zero bytes.
    size_from_data: bool,
    /// `$FILE_NAME` attributes seen, 8.3 aliases included. See
    /// [`RecordInfo::names`].
    names: u32,
    /// An `$ATTRIBUTE_LIST` was present. See [`RecordInfo::attr_list`].
    attr_list: bool,
}

impl Attrs {
    fn finish(self) -> FileMeta {
        let mut meta = self.meta;
        if !self.size_from_data && !meta.is_dir && self.file_name_size != SIZE_UNKNOWN {
            meta.size = self.file_name_size;
        }
        meta
    }
}

fn walk(record: &mut [u8]) -> Option<Attrs> {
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

    let mut a = Attrs {
        meta: FileMeta {
            in_use: flags & FLAG_IN_USE != 0,
            is_dir: flags & FLAG_DIRECTORY != 0,
            ..FileMeta::EMPTY
        },
        parent_frn: 0,
        sequence: u16::from_le_bytes([record[0x10], record[0x11]]),
        name: None,
        name_is_dos: false,
        file_name_size: SIZE_UNKNOWN,
        size_from_data: false,
        names: 0,
        attr_list: false,
    };
    if a.meta.is_dir {
        a.meta.attrs |= ATTR_DIRECTORY;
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
                        a.meta.ctime = filetime(&v[0x00..0x08]);
                        a.meta.mtime = filetime(&v[0x08..0x10]);
                        a.meta.atime = filetime(&v[0x18..0x20]);
                        a.meta.attrs |= u32::from_le_bytes(v[0x20..0x24].try_into().ok()?);
                    }
                }
            }
            // A record can carry several names: one per hard link, plus an 8.3
            // alias. The alias must not win — `PROGRA~1` is not the name of
            // anything — but it is better than dropping a file whose only name
            // happens to be one, so it is kept until a real name shows up.
            ATTR_FILE_NAME if !non_resident => {
                a.names += 1;
                if let Some((at, at_len)) = resident_range(attr) {
                    if at_len >= 0x42 {
                        let v = &attr[at..at + at_len];
                        let chars = v[0x40] as usize;
                        let bytes = chars * 2;
                        let is_dos = v[0x41] == NS_DOS;
                        let better = a.name.is_none() || (a.name_is_dos && !is_dos);
                        if better && 0x42 + bytes <= at_len {
                            a.parent_frn = u64::from_le_bytes(v[0x00..0x08].try_into().ok()?);
                            a.file_name_size = u64::from_le_bytes(v[0x30..0x38].try_into().ok()?);
                            a.name = Some((off + at + 0x42, bytes));
                            a.name_is_dos = is_dos;
                        }
                    }
                }
            }
            // Alternate data streams have a name; the file's own size is the
            // unnamed one.
            ATTR_DATA if name_len == 0 && !a.meta.is_dir => {
                a.meta.size = if non_resident {
                    u64::from_le_bytes(attr[0x30..0x38].try_into().ok()?)
                } else {
                    resident_value(attr).map(|v| v.len() as u64).unwrap_or(0)
                };
                a.size_from_data = true;
            }
            ATTR_ATTRIBUTE_LIST => a.attr_list = true,
            _ => {}
        }

        off += len;
    }

    Some(a)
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

/// Where a resident attribute's value is, as `(offset, length)` inside `attr`.
///
/// The offset form exists because `$FILE_NAME`'s value has to be located inside
/// the *record*, not the attribute: the name comes back as a byte range so the
/// caller can decode it in place, without a copy per record.
fn resident_range(attr: &[u8]) -> Option<(usize, usize)> {
    if attr.len() < 0x18 {
        return None;
    }
    let len = u32::from_le_bytes(attr[0x10..0x14].try_into().ok()?) as usize;
    let off = u16::from_le_bytes([attr[0x14], attr[0x15]]) as usize;
    if off.checked_add(len)? > attr.len() {
        return None;
    }
    Some((off, len))
}

fn resident_value(attr: &[u8]) -> Option<&[u8]> {
    let (off, len) = resident_range(attr)?;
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

    /// A `$FILE_NAME` attribute. `ns` is the namespace: 1 Win32, 2 DOS (8.3),
    /// 3 both — a name that is already 8.3-compatible is stored as 3, so it is
    /// a real name rather than an alias.
    fn file_name(parent: u64, name: &str, ns: u8, real_size: u64) -> Vec<u8> {
        let name16: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42 + name16.len() * 2];
        v[0x00..0x08].copy_from_slice(&parent.to_le_bytes());
        v[0x30..0x38].copy_from_slice(&real_size.to_le_bytes());
        v[0x40] = name16.len() as u8;
        v[0x41] = ns;
        for (i, u) in name16.iter().enumerate() {
            v[0x42 + i * 2..0x42 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        resident(ATTR_FILE_NAME, &v)
    }

    /// What one record costs to decode, in nanoseconds.
    ///
    /// Not a benchmark with a threshold — a number that had to be known before
    /// anyone could argue about making the walk faster. The walk on a
    /// `windows-latest` runner spends 2.7 to 4.1 microseconds per record, and
    /// that is either a disk being read at 240-380 MB/s or a parser that is
    /// eight times slower than it should be. Those two have opposite fixes, so
    /// guessing was not an option: this runs the decode alone, on a record
    /// already in memory, and the number it prints is the part a faster parser
    /// could shorten.
    ///
    /// Measured: **105 ns** in release on an M-series Mac, 1963 ns in debug.
    /// So the decode is under 4% of the walk, the rest is the volume, and
    /// parsing records on several threads would buy at most that 4% while
    /// making the walk's one ordering guarantee someone's problem.
    ///
    /// The assertion is only that it stays in the same order of magnitude. A
    /// record is a thousand bytes of offsets; if this ever takes 10 us, the
    /// walk would be spending more time parsing than the disk spends reading,
    /// and the comment above every `parse` call would be wrong.
    #[test]
    fn a_record_decodes_in_nanoseconds_not_microseconds() {
        let template = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "some-reasonably-long-file-name.txt", 1, 5000),
                resident(ATTR_DATA, &[0u8; 100]),
            ],
        );

        const ROUNDS: u32 = 200_000;
        let mut rec = template.clone();
        let mut name = String::new();
        let start = std::time::Instant::now();
        for _ in 0..ROUNDS {
            rec.copy_from_slice(&template);
            assert!(parse_full(&mut rec, &mut name).is_some());
        }
        let per = start.elapsed().as_nanos() / ROUNDS as u128;
        // In a debug build this is dominated by bounds checks that the real
        // binary does not emit, so the print is the measurement and the bound
        // only catches a collapse.
        println!("{per} ns per record");
        assert!(per < 20_000, "{per} ns per record is not a parser");
    }

    /// The name and the parent come out of the record itself. That is the whole
    /// point of reading `$MFT` for names: `USN_RECORD` used to be the only
    /// source for both, and that is why the volume was read twice.
    #[test]
    fn a_record_carries_its_own_name_and_parent() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "report.docx", 1, 5000),
                resident(ATTR_DATA, &[0u8; 100]),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record");
        assert_eq!(name, "report.docx");
        assert_eq!(info.parent_frn, 42);
        assert_eq!(info.meta.size, 100);
        assert_eq!(info.meta.mtime, 1_700_000_000);
    }

    /// `PROGRA~1` is not the name of anything. A record that carries both an
    /// 8.3 alias and the real name must report the real one — and the alias is
    /// usually the one that comes first.
    #[test]
    fn the_dos_alias_does_not_win_over_the_real_name() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "PROGRA~1", 2, 0),
                file_name(42, "Program Files", 1, 0),
            ],
        );
        let mut name = String::new();
        parse_full(&mut r, &mut name).expect("record");
        assert_eq!(name, "Program Files");
    }

    /// A file whose only name is 8.3-compatible still has a name. Dropping it
    /// would lose the file from the index over a cosmetic rule.
    #[test]
    fn a_dos_alias_is_used_when_it_is_the_only_name() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "SETUP.EXE", 2, 0),
            ],
        );
        let mut name = String::new();
        parse_full(&mut r, &mut name).expect("record");
        assert_eq!(name, "SETUP.EXE");
    }

    /// A hard link adds a second real name. The first one wins, which is what
    /// the USN stream did: one entry per record, not one per link.
    #[test]
    fn links_preserve_parents_and_skip_dos_aliases() {
        let mut record = build(
            FLAG_IN_USE,
            0,
            &[
                file_name(42, "same.txt", 1, 0),
                file_name(42, "SAME~1.TXT", 2, 0),
                file_name(99, "same.txt", 1, 0),
                file_name(42, "other.txt", 1, 0),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut record, &mut name).unwrap();
        assert_eq!(
            additional_links(&record, &info, &name),
            [(99, "same.txt".into()), (42, "other.txt".into())]
        );
        let frn = (7u64 << 48) | 55;
        assert_ne!(link_key(frn, 0), link_key(frn, 1));
        assert_ne!(link_key(frn, 0), Some(frn));
        assert_eq!(link_key(1 << 32, 0), None);
    }

    #[test]
    fn a_hard_link_does_not_replace_the_first_name() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "first.txt", 1, 0),
                file_name(99, "second.txt", 1, 0),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record");
        assert_eq!(name, "first.txt");
        assert_eq!(info.parent_frn, 42);
    }

    /// The set of names a record holds is checkable — unless the record says
    /// there is more of it elsewhere.
    ///
    /// An `$ATTRIBUTE_LIST` means the base record holds only some of the file's
    /// attributes; the rest are in an extension record this parser never opens.
    /// Reporting the names it did find as if they were all of them is what made
    /// a comparison against the USN stream fail on 704 `AppPackage*` resources:
    /// the base record named some of a dozen hard links, the kernel named
    /// another, and both were right.
    #[test]
    fn a_record_that_points_elsewhere_does_not_claim_to_hold_every_name() {
        let mut out = Vec::new();

        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "first.txt", 1, 0),
                file_name(99, "second.txt", 1, 0),
            ],
        );
        assert_eq!(all_names(&mut r, &mut out), Some(2));
        assert_eq!(out, ["first.txt", "second.txt"]);

        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                resident(ATTR_ATTRIBUTE_LIST, &[0u8; 8]),
                file_name(42, "first.txt", 1, 0),
            ],
        );
        assert_eq!(
            all_names(&mut r, &mut out),
            None,
            "a record with an attribute list cannot answer for its names"
        );
    }

    /// No `$FILE_NAME` means no name, and a file without a name does not exist.
    /// `parse` still answers about the metadata — it never needed the name —
    /// but `parse_full` refuses, because the index cannot file it.
    #[test]
    fn a_record_without_a_name_is_not_a_file() {
        let attrs = [resident(
            ATTR_STANDARD_INFORMATION,
            &std_info(1_700_000_000, 0x20),
        )];
        let mut r = build(FLAG_IN_USE, 0, &attrs);
        let mut name = String::from("stale");
        assert!(parse_full(&mut r, &mut name).is_none());
        assert!(name.is_empty(), "a refusal must not leak the last name");

        let mut r2 = build(FLAG_IN_USE, 0, &attrs);
        assert!(parse(&mut r2).is_some());
    }

    /// When `$ATTRIBUTE_LIST` splits the streams, the base record has no
    /// `$DATA` and the size used to come back unknown. `$FILE_NAME` carries its
    /// own copy of the real size, so the answer is right anyway.
    #[test]
    fn a_missing_data_attribute_falls_back_to_the_name_attribute() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "big.iso", 1, 4_000_000_000),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record");
        assert_eq!(info.meta.size, 4_000_000_000);
    }

    /// A zero-length `$DATA` is a real answer — the file is empty — and it must
    /// beat the `$FILE_NAME` copy, which can be stale.
    #[test]
    fn an_empty_data_attribute_is_zero_not_a_fallback() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "empty.txt", 1, 999),
                resident(ATTR_DATA, &[]),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record");
        assert_eq!(info.meta.size, 0);
    }

    /// A directory's `$FILE_NAME` real size is its index allocation. It has to
    /// stay unknown, or `size:` queries would start matching directories.
    #[test]
    fn a_directory_does_not_take_its_size_from_the_name_attribute() {
        let mut r = build(
            FLAG_IN_USE | FLAG_DIRECTORY,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x10)),
                file_name(5, "Users", 1, 8192),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record");
        assert!(info.meta.is_dir);
        assert_eq!(info.meta.size, SIZE_UNKNOWN);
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
        assert_eq!(apply_fixups(&mut r, USA_OFF, 3), Some(Fixups::Restored));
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

    /// A record that names one file in three directories is a hard link, and
    /// `parse_full` returns one of those names — so the caller is indexing one
    /// entry out of three. `names` is how it can say so.
    ///
    /// The count is free: it is incremented in the attribute loop that already
    /// runs. What it buys is that the Windows walk can report "N files with more
    /// than one name" instead of a number that is silently right on POSIX and
    /// silently different here (`docs/HARDLINKS.md`).
    #[test]
    fn a_record_with_three_names_says_so() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "one.txt", 1, 5000),
                file_name(43, "two.txt", 1, 5000),
                file_name(44, "three.txt", 1, 5000),
                resident(ATTR_DATA, &[0u8; 16]),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("three names parse");
        assert_eq!(info.names, 3);
        // One name is returned, and which one is arbitrary — that is the whole
        // point of counting rather than assuming.
        assert!(name.ends_with(".txt"), "{name:?}");
        assert!(!info.attr_list);
    }

    /// The 8.3 alias is a second `$FILE_NAME` in the same record, so it counts
    /// too. It is not a hard link, but it *is* a name that is not indexed, and a
    /// counter that ignored it would under-report on every pre-Longhorn name.
    #[test]
    fn an_eight_dot_three_alias_counts_as_a_second_name() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                file_name(42, "Program Files", 1, 0),
                file_name(42, "PROGRA~1", 2, 0),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record parses");
        assert_eq!(info.names, 2);
        // The alias must not win, even though it is the second attribute.
        assert_eq!(name, "Program Files");
    }

    /// `$ATTRIBUTE_LIST` means the rest of the attributes — possibly including
    /// more names — live in an extension record this parser does not follow.
    /// Flagged rather than ignored: `names` is then a lower bound, and the walk
    /// reports it as "N records whose names may be incomplete".
    #[test]
    fn an_attribute_list_is_flagged_even_when_the_record_looks_complete() {
        let mut r = build(
            FLAG_IN_USE,
            0,
            &[
                resident(ATTR_STANDARD_INFORMATION, &std_info(1_700_000_000, 0x20)),
                resident(ATTR_ATTRIBUTE_LIST, &[0u8; 0x30]),
                file_name(42, "only-one-here.txt", 1, 5000),
            ],
        );
        let mut name = String::new();
        let info = parse_full(&mut r, &mut name).expect("record parses");
        assert!(info.attr_list, "the flag has to survive the walk");
        assert_eq!(
            info.names, 1,
            "one name found — and possibly not all of them"
        );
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
        let mut r = build(FLAG_IN_USE, 0, &[resident(ATTR_DATA, &[0u8; 64])]);
        assert_eq!(data_runs(&mut r), None);
    }
}
