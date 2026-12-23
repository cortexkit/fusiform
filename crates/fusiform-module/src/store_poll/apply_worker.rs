use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{mpsc, Mutex},
    thread,
};

use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

/// Keep release replay on one thread so successive applies can reuse its
/// allocator arena rather than leaving free pages on rotating pool threads.
#[derive(Default)]
pub(super) struct ApplyWorker {
    sender: Mutex<Option<mpsc::Sender<Job>>>,
}

impl ApplyWorker {
    fn submit(&self, job: Job) -> Result<(), String> {
        let mut sender = self.sender.lock().expect("release worker lock poisoned");
        if sender.is_none() {
            let (tx, rx) = mpsc::channel::<Job>();
            thread::Builder::new()
                .name("fusiform-apply".into())
                .spawn(move || {
                    // Closing the channel on poller drop lets the thread exit
                    // without joining it on a Tokio worker.
                    while let Ok(job) = rx.recv() {
                        job();
                    }
                })
                .map_err(|error| format!("could not start release worker: {error}"))?;
            *sender = Some(tx);
        }
        sender
            .as_ref()
            .expect("release worker started")
            .send(job)
            .map_err(|_| "release worker stopped".into())
    }

    pub(super) async fn run<T: Send + 'static, E: From<String> + Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E> {
        let (send, receive) = oneshot::channel();
        let step = name.to_owned();
        self.submit(Box::new(move || {
            // The memory rehearsal reads the phases of an update from these events.
            tracing::debug!(step, "release worker step");
            // Like detached blocking tasks, submitted work finishes if the
            // awaiting poll is cancelled. A panic fails only the current job.
            let result = catch_unwind(AssertUnwindSafe(work)).map_err(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic payload");
                format!("release worker panicked: {message}")
            });
            let _ = send.send(result);
        }))
        .map_err(|error| E::from(format!("{name}: {error}")))?;
        receive
            .await
            .map_err(|_| E::from(format!("{name}: release worker stopped")))?
            .map_err(|error| E::from(format!("{name}: {error}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
