//! `USN_RECORD` parsing — pure byte decoding, no Win32 calls.
//!
//! Deliberately platform-independent so it can be unit-tested anywhere. The
//! buffer returned by both `FSCTL_ENUM_USN_DATA` and `FSCTL_READ_USN_JOURNAL`
//! starts with one `u64` (next start FRN, or next USN), followed by
//! back-to-back variable-length records:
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

impl UsnRecord<'_> {
    /// Decode the name into a reusable buffer — no allocation per record.
    /// Invalid UTF-16 becomes U+FFFD instead of aborting the enumeration.
    pub fn decode_name(&self, out: &mut String) {
        out.clear();
        let units = self
            .name_utf16
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]));
        for r in char::decode_utf16(units) {
            out.push(r.unwrap_or('\u{FFFD}'));
        }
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
        while self.pos + 8 <= self.buf.len() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic USN_RECORD_V2, exactly as the kernel lays it out.
    fn v2(frn: u64, parent: u64, reason: u32, name: &str) -> Vec<u8> {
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
        b[52..56].copy_from_slice(&0x20u32.to_le_bytes()); // FILE_ATTRIBUTE_ARCHIVE
        b[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        b[58..60].copy_from_slice(&(RECORD_V2_HEADER as u16).to_le_bytes());
        for (i, u) in utf16.iter().enumerate() {
            b[RECORD_V2_HEADER + i * 2..RECORD_V2_HEADER + i * 2 + 2]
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

    #[test]
    fn non_bmp_names_decode() {
        // "😀.txt" exercises surrogate pairs.
        let raw = v2(7, 5, 0, "😀.txt");
        let (rec, _) = parse_one(&raw).unwrap();
        let mut s = String::new();
        rec.decode_name(&mut s);
        assert_eq!(s, "😀.txt");
    }
}
