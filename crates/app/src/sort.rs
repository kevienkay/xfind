//! The same ordering applies before volume truncation and during IPC merge.
use super::{NodeId, SearchResult, Snapshot, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{cmp_fold, ext_of_name};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, cmp::Ordering};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Column {
    Name,
    Path,
    Ext,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Sort {
    pub column: Column,
    pub descending: bool,
}

#[derive(Debug)]
enum Value<'a> {
    Text(Cow<'a, [u8]>),
    Number(i128),
    Unknown,
}

#[derive(Debug)]
pub(crate) struct Key<'a> {
    value: Value<'a>,
    descending: bool,
    id: u64,
}

impl Ord for Key<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        use Value::*;
        if self.descending != other.descending {
            return self.descending.cmp(&other.descending);
        }
        // Unknown metadata goes last in both directions.
        let order = match (&self.value, &other.value) {
            (Unknown, Unknown) => Ordering::Equal,
            (Unknown, _) => return Ordering::Greater,
            (_, Unknown) => return Ordering::Less,
            (Text(a), Text(b)) => cmp_fold(a, b),
            (Number(a), Number(b)) => a.cmp(b),
            (Text(_), Number(_)) => Ordering::Less,
            (Number(_), Text(_)) => Ordering::Greater,
        };
        let order = if self.descending {
            order.reverse()
        } else {
            order
        };
        order.then(self.id.cmp(&other.id))
    }
}
impl PartialOrd for Key<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Key<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Key<'_> {}

impl Sort {
    pub fn parse(raw: &str) -> Option<Self> {
        let (field, order) = raw.split_once(':').unwrap_or((raw, "asc"));
        let descending = match order {
            "asc" => false,
            "desc" => true,
            _ => return None,
        };
        let column = match field {
            "name" => Column::Name,
            "path" => Column::Path,
            "ext" => Column::Ext,
            "size" => Column::Size,
            "modified" => Column::Modified,
            _ => return None,
        };
        Some(Self { column, descending })
    }

    fn key<'a>(
        self,
        id: u64,
        name: &'a [u8],
        path: impl FnOnce() -> Cow<'a, [u8]>,
        size: Option<u64>,
        mtime: Option<i64>,
    ) -> Key<'a> {
        use Value::*;
        let value = match self.column {
            Column::Name => Text(name.into()),
            Column::Path => Text(path()),
            Column::Ext => Text(ext_of_name(name).into()),
            Column::Size => size.map(|n| Number(n as i128)).unwrap_or(Unknown),
            Column::Modified => mtime.map(|n| Number(n as i128)).unwrap_or(Unknown),
        };
        Key {
            value,
            descending: self.descending,
            id,
        }
    }

    pub(crate) fn row_key(self, r: &SearchResult) -> Key<'_> {
        self.key(
            r.file_id,
            r.name.as_bytes(),
            || r.path.as_bytes().into(),
            r.size,
            r.modified_at,
        )
    }
    pub(crate) fn node_key(self, s: &Snapshot, n: NodeId) -> Key<'_> {
        let i = n as usize;
        let t = &s.table;
        let size = t.size.get(i);
        let mtime = t.mtime_at(n);
        self.key(
            t.frn[i],
            s.names.get(t.name[i]),
            || s.path_of(n).into_bytes().into(),
            (size != SIZE_UNKNOWN).then_some(size),
            (mtime != TIME_UNKNOWN).then_some(mtime),
        )
    }
}
