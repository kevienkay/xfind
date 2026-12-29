//! Windows-format parsing that needs no Win32 calls.
//!
//! Two things live here because they are the two pieces of the Windows backend
//! that are *pure decoding* rather than syscalls: the `USN_RECORD` layout, and
//! drive-letter paths. Everything else in `windows/` needs `DeviceIoControl` and
//! a real NTFS volume, so it can only run on Windows — but these can be tested
//! on macOS and Linux too, which is the point. The riskiest Windows code (byte
//! offsets into a kernel-owned buffer) is not the code that needs a Windows
//! machine to verify.
//!
//! The buffer returned by both `FSCTL_ENUM_USN_DATA` and
//! `FSCTL_READ_USN_JOURNAL` starts with one `u64` (next start FRN, or next USN),
//! followed by back-to-back variable-length records:
//!
//! ```text
//! USN_RECORD_V2  (NTFS)
//!   0  u32  RecordLength
//!   4  u16  MajorVersion (=2)
//!   6  u16  MinorVersion
//!   8  u64  FileReferenceNumber        <- our primary key
//!  16  u64  ParentFileReferenceNumber  <- our parent link
//!  24  i64  Usn
//!  32  i64  TimeStamp
//!  40  u32  Reason
//!  44  u32  SourceInfo
//!  48  u32  SecurityId
//!  52  u32  FileAttributes
//!  56  u16  FileNameLength  (bytes, not chars)
//!  58  u16  FileNameOffset
//!  60  ...  FileName (UTF-16LE, NOT null-terminated)
//!
//! USN_RECORD_V3  (ReFS) — 128-bit FILE_ID_128 keys, header 76 bytes
//! ```

pub const RECORD_V2_HEADER: usize = 60;
pub const RECORD_V3_HEADER: usize = 76;

// USN_REASON_* flags we act on.
pub const REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const REASON_DATA_EXTEND: u32 = 0x0000_0002;
pub const REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const REASON_CLOSE: u32 = 0x8000_0000;

#[derive(Debug, Clone, Copy)]
pub struct UsnRecord<'a> {
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub attrs: u32,
    /// Raw UTF-16LE bytes, no terminator.
    pub name_utf16: &'a [u8],
    pub major_version: u16,
}

/// Decode UTF-16LE bytes into `out`, replacing invalid sequences with U+FFFD.
///
/// Shared by the two representations of a name — `USN_RECORD` and the MFT's
/// `$FILE_NAME` — because they are the same encoding under the same rule: one
/// bad code unit must not abort an enumeration of three million records.
pub fn decode_utf16(bytes: &[u8], out: &mut String) {
    out.clear();
    let units = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    for r in char::decode_utf16(units) {
        out.push(r.unwrap_or('\u{FFFD}'));
    }
}

impl UsnRecord<'_> {
    /// Decode the name into a reusable buffer — no allocation per record.
    pub fn decode_name(&self, out: &mut String) {
        decode_utf16(self.name_utf16, out);
    }

    pub fn is_create(&self) -> bool {
        self.reason & REASON_FILE_CREATE != 0
    }
    pub fn is_delete(&self) -> bool {
        self.reason & REASON_FILE_DELETE != 0
    }
    pub fn is_rename_old(&self) -> bool {
        self.reason & REASON_RENAME_OLD_NAME != 0
    }
    pub fn is_rename_new(&self) -> bool {
        self.reason & REASON_RENAME_NEW_NAME != 0
    }
    pub fn is_data_change(&self) -> bool {
        self.reason & (REASON_DATA_OVERWRITE | REASON_DATA_EXTEND | REASON_DATA_TRUNCATION) != 0
    }
    pub fn is_hard_link(&self) -> bool {
        self.reason & REASON_HARD_LINK_CHANGE != 0
    }
}

/// Parse a single record at the start of `buf`. Returns the record and its
/// declared length, or `None` if the buffer is too short / malformed.
pub fn parse_one(buf: &[u8]) -> Option<(UsnRecord<'_>, usize)> {
    if buf.len() < 8 {
        return None;
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
    if len < RECORD_V2_HEADER || len > buf.len() {
        return None;
    }
    let rec = &buf[..len];
    let major = u16::from_le_bytes(rec[4..6].try_into().ok()?);
    let (frn, parent_frn, usn, ts, reason, attrs, name_off, name_len) = match major {
        3 => {
            if len < RECORD_V3_HEADER {
                return None;
            }
            // 128-bit ids: we keep the low 64 bits. Collisions require two files
            // on the same volume sharing the low half — not reachable in practice
            // for NTFS, and ReFS support is out of scope for Phase 0.
            let frn = u64::from_le_bytes(buf[8..16].try_into().ok()?);
            let parent = u64::from_le_bytes(buf[24..32].try_into().ok()?);
            (
                frn,
                parent,
                i64::from_le_bytes(buf[40..48].try_into().ok()?),
                i64::from_le_bytes(buf[48..56].try_into().ok()?),
                u32::from_le_bytes(buf[56..60].try_into().ok()?),
                u32::from_le_bytes(buf[68..72].try_into().ok()?),
                u16::from_le_bytes(buf[74..76].try_into().ok()?) as usize,
                u16::from_le_bytes(buf[72..74].try_into().ok()?) as usize,
            )
        }
        _ => (
            u64::from_le_bytes(buf[8..16].try_into().ok()?),
            u64::from_le_bytes(buf[16..24].try_into().ok()?),
            i64::from_le_bytes(buf[24..32].try_into().ok()?),
            i64::from_le_bytes(buf[32..40].try_into().ok()?),
            u32::from_le_bytes(buf[40..44].try_into().ok()?),
            u32::from_le_bytes(buf[52..56].try_into().ok()?),
            u16::from_le_bytes(buf[58..60].try_into().ok()?) as usize,
            u16::from_le_bytes(buf[56..58].try_into().ok()?) as usize,
        ),
    };

    if name_off + name_len > len {
        return None;
    }
    let name_end = name_off + name_len;
    Some((
        UsnRecord {
            frn,
            parent_frn,
            usn,
            timestamp: ts,
            reason,
            attrs,
            name_utf16: &buf[name_off..name_end],
            major_version: major,
        },
        len,
    ))
}

/// Iterate all records in a DeviceIoControl output buffer, skipping the leading
/// `u64` header.
pub fn iter(buf: &[u8]) -> RecordIter<'_> {
    RecordIter {
        buf,
        pos: 8.min(buf.len()),
    }
}

pub struct RecordIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = UsnRecord<'a>;

    fn next(&mut self) -> Option<UsnRecord<'a>> {
        // Not a loop: one step either yields a record or ends the stream, so
        // there is never a second iteration. Written as `if` because clippy
        // treats `never_loop` as a correctness bug, and it is right to.
        if self.pos + 8 <= self.buf.len() {
            match parse_one(&self.buf[self.pos..]) {
                Some((rec, len)) if len > 0 => {
                    self.pos += len;
                    return Some(rec);
                }
                _ => return None,
            }
        }
        None
    }
}

/// `C:`, `C:\`, `C:/` all identify drive C.
///
/// A bare `C` does not: on Windows that is a *relative* path (a file named `C`),
/// and treating it as a drive would send `fastfind index C` down the MFT path
/// for a volume the user never named. `C:` with no separator does count — it is
/// how you spell "the current directory on C".
///
/// Pure string work, so it lives here rather than behind `#[cfg(windows)]`: the
/// CLI decides between the MFT path and the directory walk from this answer, and
/// getting it wrong on `C:` (no slash) silently sends a whole NTFS volume down
/// the slow path.
pub fn drive_letter(path: &std::path::Path) -> Option<char> {
    let raw = path.as_os_str().to_string_lossy();
    let s = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/') {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as char);
        }
    }
    None
}

/// Only a rooted local drive may authorize a whole-volume scan. A bare
/// drive is relative to its per-drive current directory on Windows.
pub fn drive_root(path: &std::path::Path) -> Option<char> {
    let letter = drive_letter(path)?;
    let raw = path.as_os_str().to_string_lossy();
    let s = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    (s.len() == 3 && matches!(s.as_bytes()[2], b'\\' | b'/')).then_some(letter)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_explicit_drive_roots_select_whole_volume() {
        use super::{drive_letter, drive_root};
        use std::path::Path;
        for s in [r"C:\", "c:/", r"\\?\C:\"] {
            assert_eq!(drive_root(Path::new(s)), Some('C'));
        }
        for s in [
            r"C:",
            r"C:\Users",
            r"\\?\C:\Users",
            r"\\host\share",
            r"\\?\UNC\host\share",
            r"\\.\C:\",
        ] {
            assert_eq!(drive_root(Path::new(s)), None, "{s}");
        }
        assert_eq!(drive_letter(Path::new(r"\\?\C:\Users")), Some('C'));
    }

    use super::*;
    use fastfind_core::model::is_dir;

    /// Build a synthetic USN_RECORD_V2, exactly as the kernel lays it out.
    fn v2(frn: u64, parent: u64, reason: u32, name: &str) -> Vec<u8> {
        v2_attrs(frn, parent, reason, name, 0x20) // FILE_ATTRIBUTE_ARCHIVE
    }

    fn v2_attrs(frn: u64, parent: u64, reason: u32, name: &str, attrs: u32) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = utf16.len() * 2;
        let len = RECORD_V2_HEADER + name_bytes;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&2u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[16..24].copy_from_slice(&parent.to_le_bytes());
        b[24..32].copy_from_slice(&1234i64.to_le_bytes());
        b[40..44].copy_from_slice(&reason.to_le_bytes());
        b[52..56].copy_from_slice(&attrs.to_le_bytes());
        b[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        b[58..60].copy_from_slice(&(RECORD_V2_HEADER as u16).to_le_bytes());
        for (i, u) in utf16.iter().enumerate() {
            b[RECORD_V2_HEADER + i * 2..RECORD_V2_HEADER + i * 2 + 2]
                .copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    /// USN_RECORD_V3 (ReFS): 128-bit ids, header 76 bytes, name offset/len at
    /// 74/72 — note the fields are in the opposite order from V2.
    fn v3(frn: u64, parent: u64, name: &str) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = utf16.len() * 2;
        let len = RECORD_V3_HEADER + name_bytes;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&3u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[24..32].copy_from_slice(&parent.to_le_bytes());
        b[40..48].copy_from_slice(&77i64.to_le_bytes());
        b[56..60].copy_from_slice(&REASON_FILE_CREATE.to_le_bytes());
        b[68..72].copy_from_slice(&0x10u32.to_le_bytes()); // FILE_ATTRIBUTE_DIRECTORY
        b[72..74].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        b[74..76].copy_from_slice(&(RECORD_V3_HEADER as u16).to_le_bytes());
        for (i, u) in utf16.iter().enumerate() {
            b[RECORD_V3_HEADER + i * 2..RECORD_V3_HEADER + i * 2 + 2]
                .copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_v2() {
        let raw = v2(0x0000_0000_0001_2345, 5, REASON_FILE_CREATE, "test.txt");
        let (rec, len) = parse_one(&raw).unwrap();
        assert_eq!(len, raw.len());
        assert_eq!(rec.frn, 0x0000_0000_0001_2345);
        assert_eq!(rec.parent_frn, 5);
        assert_eq!(rec.usn, 1234);
        assert!(rec.is_create());
        assert!(!rec.is_delete());
        let mut s = String::new();
        rec.decode_name(&mut s);
        assert_eq!(s, "test.txt");
    }

    /// V3 is ReFS, and the field offsets are not a superset of V2's: name length
    /// and name offset swap places, and every field after the parent moves by 8.
    /// A parser that "handles both" by widening one branch gets this wrong and
    /// silently returns names shifted by one character.
    #[test]
    fn parses_v3_with_its_own_field_offsets() {
        let raw = v3(0xABCD, 5, "Documents");
        let (rec, len) = parse_one(&raw).unwrap();
        assert_eq!(len, raw.len());
        assert_eq!(rec.major_version, 3);
        assert_eq!(rec.frn, 0xABCD);
        assert_eq!(rec.parent_frn, 5);
        assert_eq!(rec.usn, 77);
        assert_eq!(rec.attrs, 0x10);
        let mut s = String::new();
        rec.decode_name(&mut s);
        assert_eq!(s, "Documents");
    }

    /// The directory bit is what makes `path:` a subtree range instead of a
    /// single node. Losing it turns every directory into a file that matches
    /// itself and covers nothing underneath.
    #[test]
    fn the_directory_attribute_survives_the_parse() {
        let dir = v2_attrs(9, 5, REASON_FILE_CREATE, "Users", 0x10);
        let (rec, _) = parse_one(&dir).unwrap();
        assert!(is_dir(rec.attrs));

        let file = v2(10, 9, REASON_FILE_CREATE, "notes.txt");
        let (rec, _) = parse_one(&file).unwrap();
        assert!(!is_dir(rec.attrs));
    }

    #[test]
    fn walks_multiple_records_after_header() {
        let mut buf = vec![0u8; 8]; // leading "next USN" header
        buf.extend(v2(10, 5, REASON_FILE_CREATE, "a.txt"));
        buf.extend(v2(11, 5, REASON_FILE_DELETE, "b.txt"));
        buf.extend(v2(12, 5, REASON_RENAME_NEW_NAME, "c.txt"));

        let recs: Vec<_> = iter(&buf).collect();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].frn, 10);
        assert!(recs[1].is_delete());
        assert!(recs[2].is_rename_new());
    }

    #[test]
    fn rejects_truncated() {
        let raw = v2(1, 5, 0, "abc.txt");
        assert!(parse_one(&raw[..20]).is_none());
        assert!(parse_one(&[]).is_none());
    }

    /// `RecordLength` is kernel-supplied and the only thing standing between a
    /// short read and an infinite loop: `RecordIter` advances by exactly `len`,
    /// so a zero or undersized length would spin forever. Both are rejected.
    #[test]
    fn a_length_that_would_stall_the_iterator_is_rejected() {
        let mut raw = v2(1, 5, 0, "a.txt");
        raw[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_one(&raw).is_none());

        let mut raw = v2(1, 5, 0, "a.txt");
        raw[0..4].copy_from_slice(&(RECORD_V2_HEADER as u32 - 1).to_le_bytes());
        assert!(parse_one(&raw).is_none());

        // A length past the end of the buffer is a partial read, not a record.
        let mut raw = v2(1, 5, 0, "a.txt");
        let past_end = raw.len() as u32 + 64;
        raw[0..4].copy_from_slice(&past_end.to_le_bytes());
        assert!(parse_one(&raw).is_none());
    }

    /// The name lives at an offset the kernel chooses, not at a fixed one. If
    /// `name_off + name_len` runs past the record, slicing would panic — this is
    /// the only unchecked arithmetic in the parser.
    #[test]
    fn a_name_that_runs_past_the_record_is_rejected() {
        let mut raw = v2(1, 5, 0, "a.txt");
        let len = raw.len() as u16;
        // Move the name 4 bytes further out than the record allows.
        raw[58..60].copy_from_slice(&(len - 2).to_le_bytes());
        assert!(parse_one(&raw).is_none());
    }

    #[test]
    fn non_bmp_names_decode() {
        // "😀.txt" exercises surrogate pairs.
        let raw = v2(7, 5, 0, "😀.txt");
        let (rec, _) = parse_one(&raw).unwrap();
        let mut s = String::new();
        rec.decode_name(&mut s);
        assert_eq!(s, "😀.txt");
    }

    /// NTFS will not produce an odd name length, but a truncated read can, and
    /// `decode_name` runs on every record of a full-disk scan. It must not
    /// panic, and it must not lose the rest of the name.
    #[test]
    fn an_odd_name_length_does_not_panic() {
        let mut raw = v2(8, 5, 0, "ab");
        // Claim one extra byte of name, and shrink the record to match so the
        // length check still passes.
        raw.push(0);
        let len = raw.len() as u32;
        raw[0..4].copy_from_slice(&len.to_le_bytes());
        raw[56..58].copy_from_slice(&5u16.to_le_bytes());

        let (rec, _) = parse_one(&raw).unwrap();
        let mut s = String::new();
        rec.decode_name(&mut s);
        assert_eq!(s, "ab", "the dangling byte was not dropped");
    }

    #[test]
    fn drive_letters() {
        for (input, want) in [
            ("C:", Some('C')),
            ("C:\\", Some('C')),
            ("C:/", Some('C')),
            ("c:\\Users", Some('C')),
            ("Z:\\", Some('Z')),
        ] {
            assert_eq!(drive_letter(std::path::Path::new(input)), want, "{input}");
        }
        // A bare letter is a relative path on Windows, not a drive.
        for input in [
            "",
            "C",
            "\\",
            "/",
            "AB:\\",
            "C:foo",
            "1:\\",
            "\\\\server\\share",
        ] {
            assert_eq!(drive_letter(std::path::Path::new(input)), None, "{input}");
        }
    }
}
