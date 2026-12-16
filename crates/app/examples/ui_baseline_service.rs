//! Frozen read-only IPC service for repeatable UI measurements, no filesystem writer.
//! ui_baseline_service PRIVATE_SNAPSHOT PRIVATE_DB
use fastfind_app::ipc::{self, ServeOptions};
use fastfind_core::{snapshot, LiveIndex};
use std::{path::PathBuf, sync::Arc};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let source = PathBuf::from(args.next().ok_or("snapshot required")?);
    let db = PathBuf::from(args.next().ok_or("private database required")?);
    // Explicit opt-in and refuse endpoints that are already serving. No snapshot
    // is written and no real index directory is needed: the UI attaches via IPC.
    if db.exists() && std::fs::read_dir(&db)?.next().is_some() {
        return Err("use an empty private database directory".into());
    }
    std::fs::create_dir_all(&db)?;
    let mut snap = snapshot::load(&source)?;
    snap.index.map_postings_in(&db)?;
    eprintln!("UI baseline ready · {} nodes", snap.table.len());
    ipc::serve(
        Arc::new(LiveIndex::new(snap)),
        None,
        &db,
        ServeOptions {
            idle_exit: Some(std::time::Duration::from_secs(180)),
            on_exit: None,
        },
    )?;
    Ok(())
}
