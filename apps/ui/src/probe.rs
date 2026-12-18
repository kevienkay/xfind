//! Opt-in developer probe: drives input state through the production UI and IPC.
//! Only enabled by FASTFIND_UI_BENCH_ROUNDS; never used during normal launches.
use super::*;
use std::time::{Duration, Instant};

/// One measured input. `mode` is the search mode the window is switched to
/// before the input; `typed` types the text one character at a time with a
/// pause between keys instead of setting it in one step, so the window sees
/// the overlapping queries real typing produces.
pub(super) struct Case {
    pub query: &'static str,
    pub mode: SearchMode,
    pub typed: bool,
}

/// Kept in sync with `CASES` in scripts/bench-ui.py: the script counts one
/// sample per case per round from this order.
pub(super) const CASES: &[Case] = &[
    Case {
        query: "chrome",
        mode: SearchMode::Filename,
        typed: false,
    },
    // Single byte: the widest filename query there is, answered unranked.
    Case {
        query: "a",
        mode: SearchMode::Filename,
        typed: false,
    },
    Case {
        query: "ab",
        mode: SearchMode::Filename,
        typed: false,
    },
    Case {
        query: "co",
        mode: SearchMode::Filename,
        typed: false,
    },
    Case {
        query: "report",
        mode: SearchMode::Filename,
        typed: false,
    },
    Case {
        query: "path:project",
        mode: SearchMode::Filename,
        typed: false,
    },
    Case {
        query: "size:>1MB",
        mode: SearchMode::Filename,
        typed: false,
    },
    // Full-text results. The selected preview is loaded independently.
    Case {
        query: "chrome",
        mode: SearchMode::FullText,
        typed: false,
    },
    Case {
        query: "report",
        mode: SearchMode::FullText,
        typed: false,
    },
    // Continuous input: seven keystrokes in quick succession.
    Case {
        query: "chrome",
        mode: SearchMode::Filename,
        typed: true,
    },
];

/// The pause between two keys of a typed case. Short enough that the query
/// started by one key is still in flight when the next arrives, long enough
/// to be a plausible typing cadence.
const KEY_INTERVAL: Duration = Duration::from_millis(25);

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
            for (case, spec) in CASES.iter().enumerate() {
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
                let revision = if spec.typed {
                    let mut revision = 0;
                    let mut end = 0;
                    for ch in spec.query.chars() {
                        end += ch.len_utf8();
                        let prefix = &spec.query[..end];
                        let last = end == spec.query.len();
                        revision = handle
                            .update(cx, |_, window, cx| {
                                view.update(cx, |view, cx| {
                                    view.mode = spec.mode;
                                    view.input.update(cx, |input, cx| {
                                        input.set_value(prefix, window, cx)
                                    });
                                    view.search(cx);
                                    if last {
                                        // Tag inside the same update: the
                                        // sample can be painted before the
                                        // next timer tick.
                                        view.metrics.tag(view.query_revision, round, case);
                                    }
                                    view.query_revision
                                })
                            })
                            .unwrap();
                        cx.background_executor().timer(KEY_INTERVAL).await;
                    }
                    revision
                } else {
                    handle
                        .update(cx, |_, window, cx| {
                            view.update(cx, |view, cx| {
                                view.mode = spec.mode;
                                view.input.update(cx, |input, cx| {
                                    input.set_value(spec.query, window, cx)
                                });
                                view.search(cx);
                                view.metrics.tag(view.query_revision, round, case);
                                view.query_revision
                            })
                        })
                        .unwrap()
                };
                loop {
                    if view.update(cx, |view, _| view.metrics.latest(revision).is_some()) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        eprintln!("UI probe: frame timeout round={round} case={case}");
                        cx.update(|cx| cx.quit());
                        return;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(5))
                        .await;
                }
            }
        }
        eprintln!("UI probe complete: {rounds} rounds × {} cases", CASES.len());
        // Leave the window and its bounded history live for an external memory sample.
    })
    .detach();
}
