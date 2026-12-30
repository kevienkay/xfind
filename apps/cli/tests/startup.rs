//! Cached searches must work even while startup reconciliation is blocked.
#![cfg(unix)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fastfind_app::ipc::{self, Request};

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

struct Sandbox {
    base: PathBuf,
    daemon: Option<Child>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_file(ipc::endpoint(&self.base.join("db")));
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn cached_search_precedes_catchup_and_then_receives_offline_and_live_changes() {
    let base = std::env::temp_dir().join(format!("ff-startup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let mut sandbox = Sandbox { base, daemon: None };
    let root = sandbox.base.join("tree");
    let db = sandbox.base.join("db");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cached.txt"), "cached").unwrap();
    fs::write(root.join("removed.txt"), "removed").unwrap();
    assert!(Command::new(BIN)
        .arg("index")
        .arg(&root)
        .arg("--db")
        .arg(&db)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success());
    let directory = fastfind_app::paths::indexed_volumes(&db).remove(0).0;
    let native = fastfind_app::paths::native_dir(&directory);
    let snapshot = fs::read(native.join("snapshot.bin")).unwrap();
    let checkpoint = native.join("checkpoint.bin");
    let saved_checkpoint = fs::read(&checkpoint).unwrap();
    fs::remove_file(root.join("removed.txt")).unwrap();
    fs::write(root.join("offline.txt"), "offline").unwrap();

    // Block the real catch-up's checkpoint read without delaying cache loading.
    fs::remove_file(&checkpoint).unwrap();
    assert!(Command::new("mkfifo")
        .arg(&checkpoint)
        .status()
        .unwrap()
        .success());
    let mut gate = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&checkpoint)
        .unwrap();
    sandbox.daemon = Some(
        Command::new(BIN)
            .arg("serve")
            .arg("--db")
            .arg(&db)
            .args(["--idle-exit", "30", "--content-interval", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while ipc::probe(&ipc::endpoint(&db)).is_err() {
        assert!(
            Instant::now() < deadline,
            "cached searches waited for catch-up"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        ipc::query(&db, &Request::new("cached"))
            .unwrap()
            .response
            .unwrap()
            .results
            .len(),
        1
    );
    assert_eq!(
        ipc::query(&db, &Request::new("removed"))
            .unwrap()
            .response
            .unwrap()
            .results
            .len(),
        1
    );

    // Restore the checkpoint pathname before unblocking the existing reader.
    fs::remove_file(&checkpoint).unwrap();
    fs::write(&checkpoint, &saved_checkpoint).unwrap();
    gate.write_all(&saved_checkpoint).unwrap();
    drop(gate);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let offline = ipc::query(&db, &Request::new("offline"))
            .unwrap()
            .response
            .unwrap();
        let removed = ipc::query(&db, &Request::new("removed"))
            .unwrap()
            .response
            .unwrap();
        if offline.results.len() == 1 && removed.results.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background catch-up missed offline changes"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(root.join("live.txt"), "live").unwrap();
    while ipc::query(&db, &Request::new("live"))
        .unwrap()
        .response
        .unwrap()
        .results
        .is_empty()
    {
        assert!(
            Instant::now() < deadline,
            "watcher missed a change after catch-up"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    ipc::shutdown(&db).unwrap();
    assert!(sandbox.daemon.as_mut().unwrap().wait().unwrap().success());
    assert_eq!(fs::read(native.join("snapshot.bin")).unwrap(), snapshot);
}
