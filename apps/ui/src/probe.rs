//! Opt-in developer probe: drives input state through the production UI and IPC.
//! Only enabled by FASTFIND_UI_BENCH_ROUNDS; never used during normal launches.
use super::*;
use std::time::{Duration, Instant};
const QUERIES: &[&str] = &[
    "chrome",
    "a",
    "ab",
    "co",
    "report",
    "path:project",
    "size:>1MB",
];
pub fn start(view: &Entity<FastFind>, handle: gpui_kit::AnyWindowHandle, cx: &mut App) {
    let Some(rounds) = std::env::var("FASTFIND_UI_BENCH_ROUNDS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=100).contains(n))
    else {
        return;
    };
    let view = view.clone();
    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.reveal(window, cx))
        });
        for round in 0..rounds {
            for (case, query) in QUERIES.iter().enumerate() {
                let deadline = Instant::now() + Duration::from_secs(90);
                loop {
                    let ready = view.update(cx, |view, _| {
                        view.conn.is_some() && !view.searching && view.pending.is_none()
                    });
                    if ready {
                        break;
                    }
                    if Instant::now() >= deadline {
                        eprintln!("UI probe: service readiness timeout");
                        cx.update(|cx| cx.quit());
                        return;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                }
                let revision = handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |view, cx| {
                            view.input
                                .update(cx, |input, cx| input.set_value(*query, window, cx));
                            view.search(cx);
                            view.metrics.tag(view.query_revision, round, case);
                            view.query_revision
                        })
                    })
                    .unwrap();
                loop {
                    if view.update(cx, |view, _| view.metrics.latest(revision).is_some()) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        eprintln!("UI probe: frame timeout round={round}");
                        cx.update(|cx| cx.quit());
                        return;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(5))
                        .await;
                }
            }
        }
        eprintln!(
            "UI probe complete: {rounds} rounds × {} queries",
            QUERIES.len()
        );
        // Leave the window and its bounded history live for an external memory sample.
    })
    .detach();
}
