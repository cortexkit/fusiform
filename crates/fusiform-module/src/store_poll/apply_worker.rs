use crate::job_thread::{JobError, JobThread};

/// Keep release replay on one thread so successive applies can reuse its
/// allocator arena rather than leaving free pages on rotating pool threads.
pub(super) struct ApplyWorker(JobThread);

impl Default for ApplyWorker {
    fn default() -> Self {
        Self(JobThread::new("fusiform-apply"))
    }
}

impl ApplyWorker {
    pub(super) async fn run<T: Send + 'static, E: From<String> + Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E> {
        let step = name.to_owned();
        let result = self.0.run(move || {
            // The memory rehearsal reads the phases of an update from these events.
            tracing::debug!(step, "release worker step");
            work()
        });
        result.await.map_err(|error| {
            E::from(match error {
                JobError::Panicked(message) => {
                    format!("{name}: release worker panicked: {message}")
                }
                JobError::Stopped(why) => format!("{name}: release worker: {why}"),
            })
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};
    use tokio::sync::oneshot;

    #[test]
    fn apply_worker_reuses_thread_while_blocking_pool_is_occupied() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let worker = ApplyWorker::default();
                let thread_id = || Ok::<_, String>(thread::current().id());
                let first = worker.run("first apply", thread_id).await.unwrap();
                let (parked, waiting) = oneshot::channel();
                let (release, hold) = mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    parked.send(()).unwrap();
                    let _ = hold.recv();
                });
                waiting.await.unwrap();
                let second = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    worker.run("second apply", thread_id),
                )
                .await;
                release.send(()).unwrap();
                blocker.await.unwrap();
                assert_eq!(
                    second
                        .expect("apply must not wait for the blocking pool")
                        .unwrap(),
                    first
                );
            });
    }

    #[tokio::test]
    async fn panic_fails_only_the_current_apply_job() {
        let worker = ApplyWorker::default();
        let failed = worker
            .run::<(), String>("replay", || panic!("test failure"))
            .await;
        assert_eq!(
            failed.unwrap_err(),
            "replay: release worker panicked: test failure"
        );
        assert_eq!(
            worker.run("next replay", || Ok::<_, String>(42)).await,
            Ok(42)
        );
    }
}
