//! Core data model.
//!
//! The central design rule of FastFind: **a path is never the primary key of a
//! file**. The primary key is `(volume_id, file_reference_number)` — on NTFS
//! that is the 64-bit FRN from the MFT, on POSIX it is `(st_dev, st_ino)`.
//!
//! Renaming or moving a file therefore does not delete-and-insert anything: the
//! node keeps its identity and only `name_id` / `parent` change. This is what
//! makes incremental updates O(1) per event instead of O(subtree).

use std::time::{SystemTime, UNIX_EPOCH};

/// Dense index into [`crate::table::FileTable`]. Stable within one snapshot.
pub type NodeId = u32;
/// Index into [`crate::namepool::NamePool`].
pub type NameId = u32;

pub const NODE_NONE: NodeId = u32::MAX;
pub const NAME_NONE: NameId = u32::MAX;

/// Size is not available (e.g. USN_RECORD carries no size).
pub const SIZE_UNKNOWN: u64 = u64::MAX;
/// Timestamp is not available.
pub const TIME_UNKNOWN: i64 = i64::MIN;

/// Stored timestamp: seconds since the Unix epoch, with `u32::MAX` meaning
/// unknown. This covers 1970-01-01 through 2106-02-07. A timestamp outside
/// that range (or the `TIME_UNKNOWN` sentinel) is stored as unknown; the
/// in-memory columns are half the size of `i64` at three million nodes.
pub const TIME_STAMP_UNKNOWN: u32 = u32::MAX;

/// Fold an `i64` timestamp into the two-u32-byte column representation.
#[inline]
pub fn encode_time(ts: i64) -> u32 {
    if ts == TIME_UNKNOWN || ts < 0 || ts >= TIME_STAMP_UNKNOWN as i64 {
        TIME_STAMP_UNKNOWN
    } else {
        ts as u32
    }
}

/// The inverse of [`encode_time`]. Unknown stays `TIME_UNKNOWN`, not 1970.
#[inline]
pub fn decode_time(stamp: u32) -> i64 {
    if stamp == TIME_STAMP_UNKNOWN {
        TIME_UNKNOWN
    } else {
        stamp as i64
    }
}

// FILE_ATTRIBUTE_* values, reused on POSIX for the directory bit so the core
// never needs to branch on the host platform.
pub const ATTR_READONLY: u32 = 0x0000_0001;
pub const ATTR_HIDDEN: u32 = 0x0000_0002;
pub const ATTR_SYSTEM: u32 = 0x0000_0004;
pub const ATTR_DIRECTORY: u32 = 0x0000_0010;
pub const ATTR_ARCHIVE: u32 = 0x0000_0020;
pub const ATTR_REPARSE_POINT: u32 = 0x0000_0400;

/// Node has been deleted (tombstone). Purged on the next compaction pass.
pub const FLAG_DELETED: u8 = 1 << 0;
/// Node is a volume root or a scan root; its `parent` is `NODE_NONE`.
pub const FLAG_ROOT: u8 = 1 << 1;
/// This node is answered through Snapshot::delta, never through the one-byte
/// scan's baseline CSR. Derived again from delta when loading old snapshots.
pub(crate) const FLAG_UNINDEXED: u8 = 1 << 2;

pub fn is_dir(attrs: u32) -> bool {
    attrs & ATTR_DIRECTORY != 0
}

pub fn is_hidden(attrs: u32) -> bool {
    attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Fold a single byte for case-insensitive comparison.
///
/// ASCII-only on purpose: UTF-8 continuation bytes have the high bit set, so a
/// byte-wise `| 0x20` on them would corrupt the string. Non-ASCII case folding
/// is therefore not supported in v1 — a known limitation, documented in
/// `docs/PHASE0.md`. What matters for correctness is that the index builder and
/// the query matcher use the *same* fold, which they do.
#[inline]
pub fn fold_byte(c: u8) -> u8 {
    if c.is_ascii_uppercase() {
        c | 0x20
    } else {
        c
    }
}

/// ASCII-folded copy of a byte string, used for index keys and query patterns.
pub fn fold_bytes(b: &[u8]) -> Vec<u8> {
    b.iter().map(|&c| fold_byte(c)).collect()
}

/// ASCII-folded `&str` (allocation-free path for the common ASCII case).
pub fn fold_case(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        String::from_utf8_lossy(&fold_bytes(s.as_bytes())).into_owned()
    }
}

/// Case-insensitive ordering used to keep the name index sorted.
#[inline]
pub fn cmp_fold(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let n = a.len().min(b.len());
    for i in 0..n {
        let (x, y) = (fold_byte(a[i]), fold_byte(b[i]));
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

/// Split a file name into `(stem, extension)`, extension lowercase without dot.
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        // A leading dot means a hidden file with no extension (".bashrc").
        Some(0) | None => (name, ""),
        Some(i) => (&name[..i], &name[i + 1..]),
    }
}

/// The extension of a raw name: the bytes after the last dot, or empty.
///
/// Byte-level twin of [`split_ext`], for the search hot loop where names are
/// borrowed slices of the arena and building a `&str` would cost a UTF-8 check
/// per node.
#[inline]
pub fn ext_of_name(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&c| c == b'.') {
        // A leading dot means a hidden file with no extension (".bashrc").
        Some(0) | None => b"",
        Some(i) => &name[i + 1..],
    }
}

/// Broad category used by `type:` queries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileType {
    Image,
    Video,
    Audio,
    Document,
    Code,
    Archive,
    Executable,
    Other,
}

impl FileType {
    /// The extensions that map to this category.
    ///
    /// `type:` used to be a per-node comparison against the `from_ext` table.
    /// Naming the members explicitly lets the query start from the name index
    /// instead: a category is a small set of extensions, and each one of three
    /// bytes or more is a trigram.
    pub fn exts(self) -> &'static [&'static str] {
        match self {
            FileType::Image => &[
                "png", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff", "svg", "heic", "ico",
                "raw", "cr2", "nef", "avif",
            ],
            FileType::Video => &[
                "mp4", "mkv", "mov", "avi", "webm", "flv", "wmv", "m4v", "mpg", "mpeg", "ts",
                "rmvb",
            ],
            FileType::Audio => &[
                "mp3", "flac", "wav", "aac", "ogg", "m4a", "wma", "opus", "aiff",
            ],
            FileType::Document => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt",
                "ods", "epub", "mobi", "pages", "numbers", "key", "csv",
            ],
            FileType::Code => &[
                "rs", "c", "h", "cpp", "hpp", "cc", "go", "py", "js", "tsx", "jsx", "java", "kt",
                "swift", "rb", "php", "cs", "sh", "toml", "yaml", "yml", "json", "xml", "html",
                "css", "scss", "sql", "lua", "zig", "vue", "ini", "conf", "lock",
            ],
            FileType::Archive => &[
                "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "iso", "dmg",
            ],
            FileType::Executable => &[
                "exe", "dll", "so", "dylib", "msi", "app", "bin", "sys", "o", "a", "deb", "rpm",
            ],
            // "Everything else" is not a set of extensions, so there is nothing
            // to look up. `type:other` keeps the scan.
            FileType::Other => &[],
        }
    }

    pub fn from_ext(ext: &str) -> FileType {
        match ext {
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "svg" | "heic"
            | "ico" | "raw" | "cr2" | "nef" | "avif" => FileType::Image,
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv" | "m4v" | "mpg" | "mpeg"
            | "ts" | "rmvb" => FileType::Video,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "aiff" => {
                FileType::Audio
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "rtf"
            | "odt" | "ods" | "epub" | "mobi" | "pages" | "numbers" | "key" | "csv" => {
                FileType::Document
            }
            "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "go" | "py" | "js" | "tsx" | "jsx"
            | "java" | "kt" | "swift" | "rb" | "php" | "cs" | "sh" | "toml" | "yaml" | "yml"
            | "json" | "xml" | "html" | "css" | "scss" | "sql" | "lua" | "zig" | "vue" | "ini"
            | "conf" | "lock" => FileType::Code,
            "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso" | "dmg" => {
                FileType::Archive
            }
            "exe" | "dll" | "so" | "dylib" | "msi" | "app" | "bin" | "sys" | "o" | "a" | "deb"
            | "rpm" => FileType::Executable,
            _ => FileType::Other,
        }
    }

    /// Allocation-free variant used in the search hot loop. Extensions are at
    /// most a handful of bytes, so we fold into a stack buffer and match on
    /// byte-string literals instead of building a `String` per candidate.
    pub fn from_ext_bytes(ext: &[u8]) -> FileType {
        let mut buf = [0u8; 8];
        let n = ext.len().min(buf.len());
        for i in 0..n {
            buf[i] = fold_byte(ext[i]);
        }
        match &buf[..n] {
            b"png" | b"jpg" | b"jpeg" | b"gif" | b"bmp" | b"webp" | b"tif" | b"tiff" | b"svg"
            | b"heic" | b"ico" | b"raw" | b"cr2" | b"nef" | b"avif" => FileType::Image,
            b"mp4" | b"mkv" | b"mov" | b"avi" | b"webm" | b"flv" | b"wmv" | b"m4v" | b"mpg"
            | b"mpeg" | b"ts" | b"rmvb" => FileType::Video,
            b"mp3" | b"flac" | b"wav" | b"aac" | b"ogg" | b"m4a" | b"wma" | b"opus" | b"aiff" => {
                FileType::Audio
            }
            b"pdf" | b"doc" | b"docx" | b"xls" | b"xlsx" | b"ppt" | b"pptx" | b"txt" | b"md"
            | b"rtf" | b"odt" | b"ods" | b"epub" | b"mobi" | b"pages" | b"numbers" | b"key"
            | b"csv" => FileType::Document,
            b"rs" | b"c" | b"h" | b"cpp" | b"hpp" | b"cc" | b"go" | b"py" | b"js" | b"tsx"
            | b"jsx" | b"java" | b"kt" | b"swift" | b"rb" | b"php" | b"cs" | b"sh" | b"toml"
            | b"yaml" | b"yml" | b"json" | b"xml" | b"html" | b"css" | b"scss" | b"sql"
            | b"lua" | b"zig" | b"vue" | b"ini" | b"conf" | b"lock" => FileType::Code,
            b"zip" | b"rar" | b"7z" | b"tar" | b"gz" | b"bz2" | b"xz" | b"zst" | b"iso"
            | b"dmg" => FileType::Archive,
            b"exe" | b"dll" | b"so" | b"dylib" | b"msi" | b"app" | b"bin" | b"sys" | b"o"
            | b"a" | b"deb" | b"rpm" => FileType::Executable,
            _ => FileType::Other,
        }
    }

    pub fn parse(s: &str) -> Option<FileType> {
        Some(match s {
            "image" | "img" | "photo" => FileType::Image,
            "video" | "movie" => FileType::Video,
            "audio" | "music" => FileType::Audio,
            "doc" | "document" => FileType::Document,
            "code" | "src" => FileType::Code,
            "archive" | "zip" => FileType::Archive,
            "exe" | "executable" | "bin" => FileType::Executable,
            "other" => FileType::Other,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_split() {
        assert_eq!(split_ext("chrome.exe"), ("chrome", "exe"));
        assert_eq!(split_ext("archive.tar.gz"), ("archive.tar", "gz"));
        assert_eq!(split_ext(".bashrc"), (".bashrc", ""));
        assert_eq!(split_ext("README"), ("README", ""));
    }

    #[test]
    fn folding() {
        assert_eq!(fold_case("Chrome.EXE"), "chrome.exe");
    }

    #[test]
    fn timestamps_roundtrip_through_the_narrow_column() {
        assert_eq!(encode_time(0), 0);
        assert_eq!(decode_time(encode_time(1_700_000_000)), 1_700_000_000);
        assert_eq!(decode_time(encode_time(TIME_UNKNOWN)), TIME_UNKNOWN);
        assert_eq!(decode_time(encode_time(-1)), TIME_UNKNOWN);
        assert_eq!(decode_time(encode_time(u32::MAX as i64)), TIME_UNKNOWN);
        assert_eq!(decode_time(TIME_STAMP_UNKNOWN), TIME_UNKNOWN);
    }

    #[test]
    fn the_type_table_and_the_ext_table_agree() {
        // `exts()` exists so `type:` can start from the trigram index instead of
        // testing every node. Two hand-written lists drift; this is the pin.
        let all = [
            FileType::Image,
            FileType::Video,
            FileType::Audio,
            FileType::Document,
            FileType::Code,
            FileType::Archive,
            FileType::Executable,
        ];
        for t in all {
            for e in t.exts() {
                assert_eq!(FileType::from_ext(e), t, "{e} is listed under {t:?}");
            }
        }
        assert!(FileType::Other.exts().is_empty());
    }

    #[test]
    fn extension_of_a_raw_name() {
        assert_eq!(ext_of_name(b"chrome.exe"), b"exe");
        assert_eq!(ext_of_name(b"archive.tar.gz"), b"gz");
        assert_eq!(ext_of_name(b".bashrc"), b"");
        assert_eq!(ext_of_name(b"README"), b"");
        assert_eq!(ext_of_name(b"trailing."), b"");
    }
}
