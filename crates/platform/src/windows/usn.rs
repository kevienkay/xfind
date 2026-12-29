//! Incremental updates from the USN journal.

use std::io;

use fastfind_core::checkpoint::{plan_recovery, Checkpoint, Recovery};

use super::record::UsnRecord;
use super::volume::{UsnJournalInfo, Volume};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Create,
    Delete,
    /// Name and/or location changed. Carries the *new* name and parent.
    Rename,
    /// Content or attributes changed; identity and name are unchanged.
    Metadata,
    HardLink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Change {
    pub frn: u64,
    pub parent_frn: u64,
    pub kind: ChangeKind,
    pub attrs: u32,
    pub name: String,
}

impl Change {
    fn from_record(rec: &UsnRecord<'_>) -> Option<Change> {
        // Order matters. A rename emits two records — OLD_NAME then NEW_NAME —
        // and only the NEW one carries the destination. A hard-link change also
        // reports a new parent, so it must be treated as a rename.
        let kind = if rec.is_hard_link() {
            ChangeKind::HardLink
        } else if rec.is_rename_new() {
            ChangeKind::Rename
        } else if rec.is_delete() {
            ChangeKind::Delete
        } else if rec.is_create() {
            ChangeKind::Create
        } else if rec.is_data_change() || rec.reason & super::record::REASON_BASIC_INFO_CHANGE != 0
        {
            ChangeKind::Metadata
        } else if rec.is_rename_old() {
            // The OLD_NAME half is noise: the NEW_NAME record that follows
            // describes the same FRN. Skipping it avoids a spurious delete.
            return None;
        } else {
            ChangeKind::Other
        };
        let mut name = String::new();
        rec.decode_name(&mut name);
        Some(Change {
            frn: rec.frn,
            parent_frn: rec.parent_frn,
            kind,
            attrs: rec.attrs,
            name,
        })
    }
}

/// Read every journal record after `from_usn`. Returns the next USN to persist.
pub fn read_changes(
    vol: &Volume,
    from_usn: i64,
    journal_id: u64,
    cb: &mut dyn FnMut(&Change),
) -> io::Result<i64> {
    let mut buf: Vec<u8> = Vec::new();
    vol.read_journal(from_usn, journal_id, &mut buf, &mut |rec| {
        if let Some(c) = Change::from_record(rec) {
            cb(&c);
        }
    })
}

/// Decide whether the checkpoint can be resumed, and read the journal window we
/// would need if it can.
///
/// This is the single most important correctness question in the whole product:
/// getting it wrong means the index silently diverges from the filesystem, and
/// a search engine that is silently wrong is worse than a slow one.
pub fn resume_plan(
    letter: char,
    cp: Option<&Checkpoint>,
) -> io::Result<(Recovery, UsnJournalInfo)> {
    let vol = Volume::open(letter)?;
    let info = vol.query_journal()?;
    Ok((
        plan_recovery(cp, info.journal_id, info.lowest_valid_usn, info.next_usn),
        info,
    ))
}
