//! Opt-in investigation only: FASTSH_COLD_TRACE=1, one outstanding MCP run per process.
//! Emit numeric diagnostics to stderr, never commands, paths, file bodies or stdout.
//! Worker samples are elapsed time across overlapping threads, not critical-path time.
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("FASTSH_COLD_TRACE").as_deref() == Ok("1"))
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Samples {
    entries: usize,
    picked: usize,
    visits: usize,
    pub lock_wait: u128,
    pub lock_insert: u128,
    pub entry: u128,
    pub cache_probe_miss: u128,
    pub open: u128,
    pub metadata: u128,
    pub small_read: u128,
    pub preload_rest: u128,
    pub display: u128,
    pub visit: u128,
}

pub(crate) struct Trace {
    last: Option<Instant>,
    phases: Vec<(&'static str, u128)>,
    workers: Mutex<Vec<Samples>>,
}

impl Trace {
    pub fn start() -> Self {
        let on = enabled();
        Self {
            last: on.then(Instant::now),
            phases: Vec::with_capacity(if on { 10 } else { 0 }),
            workers: Mutex::new(Vec::new()),
        }
    }

    pub fn mark(&mut self, phase: &'static str) {
        if let Some(last) = &mut self.last {
            let now = Instant::now();
            self.phases.push((phase, now.duration_since(*last).as_nanos()));
            *last = now;
        }
    }

    pub fn worker(&self) -> Worker<'_> {
        Worker {
            sink: self.last.map(|_| &self.workers),
            sample: None,
            row: Samples::default(),
        }
    }

    pub fn emit(self, kind: &str) {
        if self.last.is_none() {
            return;
        }
        let workers = self.workers.into_inner().unwrap_or_default();
        let line = serde_json::json!({
            "kind": kind,
            "wall_ns": self.phases,
            "worker_samples_ns": workers,
        });
        // Ignore closed diagnostic streams; the server's response is unaffected.
        let _ = writeln!(std::io::stderr().lock(), "FASTSH_TRACE {line}");
    }
}

pub(crate) struct Worker<'a> {
    sink: Option<&'a Mutex<Vec<Samples>>>,
    sample: Option<Instant>,
    row: Samples,
}

impl Worker<'_> {
    #[inline]
    pub fn begin(&mut self) {
        if self.sink.is_some() {
            self.row.entries += 1;
            // No shared counter or clock read on the other 31 callbacks.
            self.sample = if self.row.entries % 32 == 16 {
                self.row.picked += 1;
                Some(Instant::now())
            } else {
                None
            };
        }
    }

    #[inline]
    pub fn tick(&mut self, field: impl FnOnce(&mut Samples) -> &mut u128) {
        if let Some(last) = &mut self.sample {
            let now = Instant::now();
            *field(&mut self.row) += now.duration_since(*last).as_nanos();
            *last = now;
        }
    }

    #[inline]
    pub fn finish_visit(&mut self) {
        if self.sample.is_some() {
            self.tick(|s| &mut s.visit);
            self.row.visits += 1;
        }
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        if let Some(mut rows) = self.sink.and_then(|sink| sink.lock().ok()) {
            rows.push(std::mem::take(&mut self.row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_is_local_and_disabled_tracing_records_nothing() {
        for active in [false, true] {
            let mut trace = Trace {
                last: active.then(Instant::now),
                phases: Vec::new(),
                workers: Mutex::new(Vec::new()),
            };
            for _ in 0..2 {
                let mut worker = trace.worker();
                for _ in 0..64 {
                    worker.begin();
                    worker.tick(|s| &mut s.lock_wait);
                    worker.finish_visit();
                }
            }
            trace.mark("walk");
            let rows = trace.workers.into_inner().unwrap();
            assert_eq!(trace.phases.len(), usize::from(active));
            assert_eq!(rows.len(), if active { 2 } else { 0 });
            for row in rows {
                assert_eq!((row.entries, row.picked, row.visits), (64, 2, 2));
            }
        }
    }
}
