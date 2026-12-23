//! One thread of its own for work that needs much memory for a short time.
//!
//! glibc gives each thread its own pool of memory and keeps what the thread freed for
//! that thread. The blocking threads of Tokio take turns, so heavy work on them leaves
//! free memory behind in every one of them. On one thread the next job uses it again.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{mpsc, Mutex, PoisonError},
    thread,
};

use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

/// Why a job gave no result.
#[derive(Debug)]
pub(crate) enum JobError {
    Panicked(String),
    Stopped(String),
}

pub(crate) struct JobThread {
    name: &'static str,
    /// Set with the first job, which starts the thread.
    sender: Mutex<Option<mpsc::Sender<Job>>>,
}

impl JobThread {
    pub(crate) const fn new(name: &'static str) -> Self {
        Self {
            name,
            sender: Mutex::new(None),
        }
    }

    fn submit(&self, job: Job) -> Result<(), String> {
        let mut sender = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        let sender = match &mut *sender {
            Some(sender) => sender,
            none => {
                let (tx, rx) = mpsc::channel::<Job>();
                // Dropping the owner closes the channel, and then the thread ends by
                // itself, so nobody has to join it on a Tokio worker.
                thread::Builder::new()
                    .name(self.name.into())
                    .spawn(move || rx.into_iter().for_each(|job| job()))
                    .map_err(|error| format!("the thread did not start: {error}"))?;
                none.insert(tx)
            }
        };
        sender.send(job).map_err(|_| "the thread stopped".into())
    }

    /// Run the jobs in the order they come in. As with Tokio's blocking tasks, a job
    /// that has been handed over finishes even if nobody waits for it any more.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, JobError> {
        let (send, receive) = oneshot::channel();
        self.submit(Box::new(move || {
            // A panic fails only this job.
            let _ = send.send(catch_unwind(AssertUnwindSafe(work)));
        }))
        .map_err(JobError::Stopped)?;
        match receive.await {
            Ok(result) => result.map_err(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied());
                JobError::Panicked(message.unwrap_or("non-string panic payload").into())
            }),
            Err(_) => Err(JobError::Stopped("the thread stopped".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_fails_only_its_own_job() {
        let thread = JobThread::new("test-jobs");
        let before = thread.run(|| thread::current().id()).await.unwrap();
        let failed = thread.run(|| panic!("test failure")).await;
        assert!(matches!(failed, Err(JobError::Panicked(why)) if why == "test failure"));
        assert_eq!(thread.run(|| thread::current().id()).await.unwrap(), before);
    }
}
