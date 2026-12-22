use std::fmt;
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

    fn abandon(&self, now: impl FnOnce() -> Instant) {
        let phase = match self.0.phase.swap(SETTLED, Relaxed) {
            WAITING => "waiting",
            RUNNING => "running",
            _ => return,
        };
        // label is a &'static str chosen by classify_request from fixed tool and
        // shape names (never caller input), and phase is one of two fixed words,
        // so both and the elapsed milliseconds are publishable. The generator
        // only lists fields with a kinded name: label_ref has kind `ref` (doctor
        // publishes it as a per-report alias and accepts spaces, which `code`
        // rejects) and phase_code has kind `code`.
        let elapsed_ms = now().duration_since(self.0.arrived).as_millis() as u64;
        tracing::warn!(
            label_ref = %self.0.label,
            elapsed_ms,
            phase_code = phase,
            "slow request abandoned"
        );
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.abandon(Instant::now);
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
            );
        }
    }
}

fn report_slow(label: RequestLabel, waited: Duration, ran: Duration) {
    if waited + ran >= SLOW_REQUEST {
        let waited_ms = waited.as_millis() as u64;
        let ran_ms = ran.as_millis() as u64;
        tracing::warn!(label_ref = %label, waited_ms, ran_ms, "slow request");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_doctor::{EvidenceKind, Manifest};
    use cortexkit_log::ParsedLevel;
    use tracing_subscriber::layer::SubscriberExt;

    fn captured(run: impl FnOnce()) -> Vec<(ParsedLevel, String)> {
        let dir = tempfile::tempdir().unwrap();
        let (layer, handle) = crate::logging::layer_in(dir.path().join("logs")).unwrap();
        let subscriber = tracing_subscriber::Registry::default().with(layer);
        tracing::subscriber::with_default(subscriber, run);
        let raw = std::fs::read_to_string(handle.path()).unwrap_or_default();
        raw.lines()
            .map(|line| {
                let parsed = cortexkit_log::parse_line(line).expect("line follows cortexkit-log");
                assert_eq!(parsed.logger, crate::MODULE_ID);
                (parsed.level, parsed.body.to_owned())
            })
            .collect()
    }

    fn assert_template(text: &str, expected_fields: &[(&str, EvidenceKind)]) {
        let manifest =
            Manifest::decode(include_bytes!("../doctor-manifest.json")).expect("valid manifest");
        let template = manifest
            .templates()
            .iter()
            .find(|t| t.text() == text)
            .unwrap_or_else(|| panic!("template {text:?} is in doctor-manifest.json"));
        let actual: Vec<(&str, EvidenceKind)> = template
            .fields()
            .iter()
            .map(|field| (field.name(), field.kind()))
            .collect();
        assert_eq!(actual.as_slice(), expected_fields);
    }

    #[test]
    fn slow_request_at_threshold_combines_wait_and_run() {
        let label = RequestLabel("catalog.get", Some("paged"));
        let waited = Duration::from_millis(1_200);
        assert!(
            captured(|| report_slow(label, waited, Duration::from_millis(799))).is_empty(),
            "logged a fast request"
        );
        let lines = captured(|| report_slow(label, waited, Duration::from_millis(800)));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, ParsedLevel::Warn);
        assert_eq!(
            lines[0].1,
            "slow request label_ref=\"catalog.get paged\" waited_ms=1200 ran_ms=800"
        );
        assert_template(
            "slow request",
            &[
                ("label_ref", EvidenceKind::Ref),
                ("ran_ms", EvidenceKind::DurationMs),
                ("waited_ms", EvidenceKind::DurationMs),
            ],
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
            // Fits the `ref` field-kind length bound (1..=256) so none is dropped.
            assert!((1..=256).contains(&label.to_string().len()));
        }
    }

    #[test]
    fn slow_request_abandonment_reports_the_current_phase_once() {
        fn run_case(phase: &str) -> Vec<(ParsedLevel, String)> {
            captured(|| {
                let label = RequestLabel("catalog.get", Some("paged"));
                if phase == "waiting" {
                    let pending = PendingRequest::new(label);
                    let now = || pending.0.arrived + Duration::from_millis(150);
                    pending.abandon(now);
                    pending.abandon(now);
                } else {
                    let pending = Arc::new(PendingRequest::new(label));
                    let monitor = Arc::clone(&pending);
                    pending.instrument(move || {
                        let now = || monitor.0.arrived + Duration::from_millis(150);
                        monitor.abandon(now);
                        monitor.abandon(now);
                    })();
                }
            })
        }

        for phase in ["waiting", "running"] {
            let lines = run_case(phase);
            assert_eq!(lines.len(), 1, "{phase}: {lines:?}");
            assert_eq!(lines[0].0, ParsedLevel::Warn);
            assert_eq!(
                lines[0].1,
                format!(
                    "slow request abandoned label_ref=\"catalog.get paged\" elapsed_ms=150 phase_code={phase}"
                )
            );
        }
        assert_template(
            "slow request abandoned",
            &[
                ("elapsed_ms", EvidenceKind::DurationMs),
                ("label_ref", EvidenceKind::Ref),
                ("phase_code", EvidenceKind::Code),
            ],
        );
    }
}
