use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SLOW_REQUEST: Duration = Duration::from_secs(2);
const WAITING: u8 = 0;
const RUNNING: u8 = 1;
const SETTLED: u8 = 2;

#[derive(Clone, Copy)]
pub(crate) struct RequestLabel(pub &'static str, pub Option<&'static str>);

impl fmt::Display for RequestLabel {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.0)?;
        if let Some(shape) = self.1 {
            write!(out, " {shape}")?;
        }
        Ok(())
    }
}

pub(crate) struct PendingRequest(Arc<Timing>);

struct Timing {
    label: RequestLabel,
    arrived: Instant,
    phase: AtomicU8,
}

impl PendingRequest {
    pub(crate) fn new(label: RequestLabel) -> Self {
        Self(Arc::new(Timing {
            label,
            arrived: Instant::now(),
            phase: AtomicU8::new(WAITING),
        }))
    }

    pub(crate) fn instrument<T>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> impl FnOnce() -> T + Send + 'static {
        let timing = Arc::clone(&self.0);
        move || {
            let running = RunningRequest {
                started: Instant::now(),
                timing: &timing,
            };
            // A queued job can still start after its handler was dropped.
            let _ = timing
                .phase
                .compare_exchange(WAITING, RUNNING, Relaxed, Relaxed);
            let outcome = work();
            drop(running);
            outcome
        }
    }

    pub(crate) fn finish(self) {
        // A join error can arrive without the blocking job ever starting.
        self.0.phase.store(SETTLED, Relaxed);
    }

    fn abandon(&self, now: impl FnOnce() -> Instant, emit: impl FnOnce(fmt::Arguments<'_>)) {
        let phase = match self.0.phase.swap(SETTLED, Relaxed) {
            WAITING => "waiting",
            RUNNING => "running",
            _ => return,
        };
        emit(format_args!(
            "fusiform: slow request: {} abandoned after {} ms while {phase}",
            self.0.label,
            now().duration_since(self.0.arrived).as_millis(),
        ));
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.abandon(Instant::now, stderr);
    }
}

struct RunningRequest<'a> {
    started: Instant,
    timing: &'a Timing,
}

impl Drop for RunningRequest<'_> {
    fn drop(&mut self) {
        // Completion and abandonment race to settle the same log record.
        if self.timing.phase.swap(SETTLED, Relaxed) == RUNNING {
            report_slow(
                self.timing.label,
                self.started.duration_since(self.timing.arrived),
                self.started.elapsed(),
                stderr,
            );
        }
    }
}

fn report_slow(
    label: RequestLabel,
    waited: Duration,
    ran: Duration,
    emit: impl FnOnce(fmt::Arguments<'_>),
) {
    if waited + ran >= SLOW_REQUEST {
        emit(format_args!(
            "fusiform: slow request: {label} waited {} ms, ran {} ms",
            waited.as_millis(),
            ran.as_millis(),
        ));
    }
}

fn stderr(line: fmt::Arguments<'_>) {
    // A stderr write failure must not panic in a cancellation or unwind guard.
    let _ = writeln!(io::stderr(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_request_at_threshold_combines_wait_and_run() {
        let label = RequestLabel("catalog.get", Some("paged"));
        let waited = Duration::from_millis(1_200);
        report_slow(label, waited, Duration::from_millis(799), |line| {
            panic!("logged a fast request: {line}");
        });
        let mut lines = Vec::new();
        report_slow(label, waited, Duration::from_millis(800), |line| {
            lines.push(line.to_string());
        });
        assert_eq!(
            lines,
            ["fusiform: slow request: catalog.get paged waited 1200 ms, ran 800 ms"]
        );
    }

    #[test]
    fn slow_request_labels_contain_only_tool_and_shape() {
        for (body, expected) in [
            (b"".as_slice(), "catalog.get unpaged"),
            (br#"{"name":"catalog.get","arguments":{"paged":false}}"#, "catalog.get unpaged"),
            (br#"{"name":"catalog.get","arguments":{"paged":true,"page_token":"private-token"}}"#, "catalog.get paged"),
            (br#"{"name":"catalog.get","arguments":{"provider_id":"private-provider"}}"#, "catalog.get provider"),
            (br#"{"name":"catalog.get","arguments":{"provider_id":"private-provider","model_id":"private-model"}}"#, "catalog.get model"),
            (br#"{"name":"catalog.history","arguments":{"model_id":"private-model"}}"#, "catalog.history"),
            (br#"{"name":"private-unknown-tool"}"#, "unknown tool"),
            (b"private-malformed-body", "unknown tool"),
        ] {
            let (_, label) = crate::route::classify_request(body);
            assert_eq!(label.to_string(), expected);
        }
    }

    #[test]
    fn slow_request_abandonment_reports_the_current_phase_once() {
        fn check(pending: &PendingRequest, phase: &str) {
            let now = || pending.0.arrived + Duration::from_millis(150);
            let mut lines = Vec::new();
            pending.abandon(now, |line| lines.push(line.to_string()));
            pending.abandon(now, |line| lines.push(line.to_string()));
            assert_eq!(lines, [format!("fusiform: slow request: catalog.get paged abandoned after 150 ms while {phase}")]);
        }

        let label = RequestLabel("catalog.get", Some("paged"));
        check(&PendingRequest::new(label), "waiting");

        let pending = Arc::new(PendingRequest::new(label));
        let monitor = Arc::clone(&pending);
        pending.instrument(move || check(&monitor, "running"))();
    }
}
