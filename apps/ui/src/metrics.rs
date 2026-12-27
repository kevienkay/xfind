//! Bounded local timings. No query text or result paths are recorded.
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;
use std::time::Instant;

#[derive(Clone, Debug, serde::Serialize)]
pub struct Sample {
    pub revision: u64,
    pub probe_round: Option<usize>,
    pub probe_case: Option<usize>,
    pub rows: usize,
    pub queue_ms: f64,
    pub ipc_ms: f64,
    pub engine_ms: f64,
    pub input_to_reply_ms: f64,
    pub reply_to_frame_ms: f64,
    pub input_to_paint_ms: f64,
    pub reply_to_paint_ms: f64,
    /// GPUI's post-render callback; not a GPU completion or screen scanout timestamp.
    pub input_to_frame_ms: f64,
}
#[derive(Clone)]
pub struct Trace {
    pub revision: u64,
    probe_round: Option<usize>,
    probe_case: Option<usize>,
    start: Instant,
    reply: Option<Instant>,
    worker_start: Option<Instant>,
    ipc_ms: f64,
    engine_ms: f64,
    rows: usize,
}
impl Trace {
    /// The timer-driven benchmark intentionally has no presentation timestamp.
    pub fn log_manual_paint(&self, painted: Instant) -> bool {
        if self.probe_case.is_none() || std::env::var_os("FASTFIND_UI_BENCH_MANUAL_PAINT").is_none()
        {
            return false;
        }
        eprintln!(
            "UI paint {}",
            serde_json::json!({
                "revision": self.revision, "probe_round": self.probe_round, "probe_case": self.probe_case,
                "rows": self.rows, "engine_ms": self.engine_ms, "ipc_ms": self.ipc_ms,
                "input_to_reply_ms": millis(self.reply.unwrap(), self.start),
                "input_to_paint_ms": millis(painted, self.start),
            })
        );
        true
    }
}

pub struct Metrics {
    trace: Option<Trace>,
    preview_start: Option<(u64, Instant)>,
    samples: VecDeque<Sample>,
    logger: Option<SyncSender<Sample>>,
}
impl Default for Metrics {
    fn default() -> Self {
        let logger = std::env::var_os("FASTFIND_UI_METRICS").and_then(|path| {
            use std::io::Write;
            let mut file = match std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
            {
                Ok(file) => file,
                Err(error) => {
                    eprintln!("UI metrics: {error}");
                    return None;
                }
            };
            let (tx, rx) = std::sync::mpsc::sync_channel::<Sample>(128);
            std::thread::spawn(move || {
                while let Ok(sample) = rx.recv() {
                    if serde_json::to_writer(&mut file, &sample).is_err()
                        || file.write_all(b"\n").is_err()
                    {
                        break;
                    }
                    let _ = file.flush();
                }
            });
            Some(tx)
        });
        Self {
            trace: None,
            preview_start: None,
            samples: VecDeque::with_capacity(128),
            logger,
        }
    }
}
impl Metrics {
    pub fn begin(&mut self, revision: u64) {
        self.trace = Some(Trace {
            revision,
            probe_round: None,
            probe_case: None,
            start: Instant::now(),
            reply: None,
            worker_start: None,
            ipc_ms: 0.,
            engine_ms: 0.,
            rows: 0,
        });
    }
    pub fn tag(&mut self, revision: u64, round: usize, case: usize) {
        if let Some(trace) = self.trace.as_mut().filter(|t| t.revision == revision) {
            self.preview_start = Some((revision, trace.start));
            trace.probe_round = Some(round);
            trace.probe_case = Some(case);
        }
    }
    // The result frame may have consumed the trace before the preview arrives.
    pub fn preview_ready(&mut self, revision: u64) {
        if let Some((_, start)) = self.preview_start.filter(|(id, _)| *id == revision) {
            self.preview_start = None;
            eprintln!("UI preview {revision} {:.4}", millis(Instant::now(), start));
        }
    }
    pub fn reply(
        &mut self,
        revision: u64,
        worker_start: Instant,
        reply: Instant,
        engine_ms: f64,
        rows: usize,
    ) {
        if let Some(trace) = self
            .trace
            .as_mut()
            .filter(|trace| trace.revision == revision)
        {
            trace.reply = Some(reply);
            trace.worker_start = Some(worker_start);
            trace.ipc_ms = millis(reply, worker_start);
            trace.engine_ms = engine_ms;
            trace.rows = rows;
            if trace.probe_case.is_some()
                && std::env::var_os("FASTFIND_UI_BENCH_REPLY_ONLY").is_some()
            {
                eprintln!(
                    "UI reply {}",
                    serde_json::json!({
                        "revision": revision, "probe_round": trace.probe_round, "probe_case": trace.probe_case,
                        "rows": rows, "engine_ms": engine_ms, "ipc_ms": trace.ipc_ms,
                        "input_to_reply_ms": millis(reply, trace.start),
                    })
                );
            }
        }
    }
    pub fn awaiting_paint(&self) -> bool {
        self.trace.is_some()
    }

    pub fn take_frame(&mut self, revision: u64) -> Option<Trace> {
        if self
            .trace
            .as_ref()
            .is_some_and(|t| t.revision == revision && t.reply.is_some())
        {
            self.trace.take()
        } else {
            None
        }
    }
    pub fn frame(&mut self, trace: Trace, painted: Instant) {
        let now = Instant::now();
        let sample = Sample {
            revision: trace.revision,
            probe_round: trace.probe_round,
            probe_case: trace.probe_case,
            rows: trace.rows,
            queue_ms: millis(trace.worker_start.unwrap(), trace.start),
            ipc_ms: trace.ipc_ms,
            engine_ms: trace.engine_ms,
            input_to_reply_ms: millis(trace.reply.unwrap(), trace.start),
            input_to_paint_ms: millis(painted, trace.start),
            reply_to_paint_ms: millis(painted, trace.reply.unwrap()),
            reply_to_frame_ms: millis(now, trace.reply.unwrap()),
            input_to_frame_ms: millis(now, trace.start),
        };
        if let Some(logger) = &self.logger {
            let _ = logger.try_send(sample.clone());
        }
        if self.samples.len() == 128 {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }
    pub fn latest(&self, revision: u64) -> Option<&Sample> {
        self.samples.back().filter(|s| s.revision == revision)
    }
}
fn millis(end: Instant, start: Instant) -> f64 {
    end.saturating_duration_since(start).as_secs_f64() * 1000.
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_replies_do_not_complete_new_input_and_samples_stay_bounded() {
        let mut metrics = Metrics {
            trace: None,
            preview_start: None,
            samples: VecDeque::new(),
            logger: None,
        };
        metrics.begin(1);
        metrics.begin(2);
        metrics.reply(1, Instant::now(), Instant::now(), 0.1, 5);
        assert!(metrics.take_frame(2).is_none());
        for revision in 2..=200 {
            metrics.begin(revision);
            let worker = Instant::now();
            metrics.reply(revision, worker, Instant::now(), 0.1, 5);
            let trace = metrics.take_frame(revision).unwrap();
            metrics.frame(trace, Instant::now());
        }
        assert_eq!(metrics.samples.len(), 128);
        let last = metrics.latest(200).unwrap();
        assert!(last.input_to_frame_ms >= last.input_to_reply_ms);
        assert_eq!(last.rows, 5);
    }
}
