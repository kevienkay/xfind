//! Bounded progress pipe, cancellation and child reaping shared by UI index jobs.
use std::io::{BufRead, BufReader};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use crate::i18n::{t, tf, Key};

/// Why a job ended early. A function, not a constant, so the message is in the
/// language the window is in when the job stops.
pub fn cancelled() -> &'static str {
    t(Key::Cancelled)
}

pub fn run(
    command: &mut Command,
    cancel: &AtomicBool,
    mut line: impl FnMut(&str) -> bool,
) -> Result<ExitStatus, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled().into());
    }
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| tf(Key::CouldNotStartIndexing, &[&e.to_string()]))?;
    let stderr = child.stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::sync_channel(8);
    let reader = std::thread::spawn(move || {
        for value in BufReader::new(stderr).lines() {
            if tx.send(value).is_err() {
                break;
            }
        }
    });
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            break Err(cancelled().into());
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(Ok(value)) => {
                if !line(&value) {
                    let _ = child.kill();
                    break Err(cancelled().into());
                }
            }
            Ok(Err(error)) => {
                let _ = child.kill();
                break Err(tf(Key::CouldNotReadProgress, &[&error.to_string()]));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    let _ = child.kill();
                    break Err(tf(Key::CouldNotWaitIndexing, &[&error.to_string()]));
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    drop(rx); // Unblock a reader waiting to send when the job was cancelled.
    let _ = child.wait();
    let _ = reader.join();
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn cancellation_stops_a_silent_child_and_reaps_it() {
        use std::sync::Arc;
        let flag = Arc::new(AtomicBool::new(false));
        let signal = flag.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            signal.store(true, Ordering::Relaxed);
        });
        // exec avoids a grandchild retaining the stderr pipe after its parent dies.
        let start = std::time::Instant::now();
        let result = run(
            Command::new("sh").args(["-c", "exec sleep 30"]),
            &flag,
            |_| true,
        );
        thread.join().unwrap();
        assert_eq!(result.unwrap_err(), cancelled());
        assert!(start.elapsed() < Duration::from_secs(3));
    }
    #[test]
    fn reports_progress_before_exit_and_keeps_failure_status() {
        let mut seen = Vec::new();
        let status = run(
            Command::new("sh").args([
                "-c",
                "echo 'progress files=2 dirs=1 ms=1' >&2; echo denied >&2; exit 7",
            ]),
            &AtomicBool::new(false),
            |line| {
                seen.push(line.to_owned());
                true
            },
        )
        .unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(seen, ["progress files=2 dirs=1 ms=1", "denied"]);
    }
}
