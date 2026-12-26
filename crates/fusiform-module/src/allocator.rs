//! How this program shares memory with the system. glibc keeps freed memory for later,
//! and the module needs a multiple of its usual memory for a few seconds at a time, so
//! without this it would hold that memory for good. Other allocators need no help.

use std::{
    sync::{Condvar, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

/// The least time between two trims. Each one walks through all free memory.
const PAUSE: Duration = Duration::from_secs(5);

/// When the free memory goes back to the system.
#[derive(Default)]
struct Schedule {
    asked: bool,
    last: Option<Instant>,
}

#[derive(Debug, Eq, PartialEq)]
enum Next {
    Trim,
    Wait(Duration),
    /// Nobody has asked since the last trim began.
    Idle,
}

impl Schedule {
    /// A request during the pause is kept until the pause is over, because the last
    /// one of a busy time is the one that finds the most free memory.
    fn next(&mut self, now: Instant) -> Next {
        if !self.asked {
            return Next::Idle;
        }
        let due = self.last.map(|last| last + PAUSE);
        match due.and_then(|due| due.checked_duration_since(now)) {
            Some(rest) if !rest.is_zero() => Next::Wait(rest),
            _ => {
                *self = Self {
                    asked: false,
                    last: Some(now),
                };
                Next::Trim
            }
        }
    }
}

#[derive(Default)]
struct Trimmer {
    schedule: Mutex<Schedule>,
    asked: Condvar,
}

impl Trimmer {
    fn ask(&self) {
        self.schedule
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .asked = true;
        self.asked.notify_one();
    }

    fn serve(&self, release: impl Fn()) -> ! {
        let mut schedule = self.schedule.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            schedule = match schedule.next(Instant::now()) {
                Next::Trim => {
                    drop(schedule);
                    release();
                    self.schedule.lock().unwrap_or_else(PoisonError::into_inner)
                }
                Next::Wait(rest) => {
                    let woken = self.asked.wait_timeout(schedule, rest);
                    woken.unwrap_or_else(PoisonError::into_inner).0
                }
                Next::Idle => {
                    let woken = self.asked.wait(schedule);
                    woken.unwrap_or_else(PoisonError::into_inner)
                }
            }
        }
    }
}

/// Give free memory back to the system soon. This only leaves a note for a thread that
/// does it, so a caller never waits for it.
pub(crate) fn trim() {
    #[cfg(test)]
    ASKED.set(ASKED.get() + 1);
    static TRIMMER: OnceLock<Option<&'static Trimmer>> = OnceLock::new();
    let trimmer = TRIMMER.get_or_init(|| {
        if !cfg!(all(target_os = "linux", target_env = "gnu")) {
            return None;
        }
        let trimmer: &'static Trimmer = Box::leak(Box::default());
        // Without the thread the module needs more memory and works as before.
        std::thread::Builder::new()
            .name("fusiform-trim".into())
            .spawn(|| trimmer.serve(release_free_memory))
            .ok()
            .map(|_| trimmer)
    });
    if let Some(trimmer) = trimmer {
        trimmer.ask();
    }
}

#[cfg(test)]
thread_local! {
    static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How often this thread has called [`trim`]. Tests run beside each other, so a count
/// for the whole process would say nothing.
#[cfg(test)]
pub(crate) fn trims_asked_here() -> usize {
    ASKED.get()
}

fn release_free_memory() {
    let started = Instant::now();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[allow(unsafe_code)]
    // SAFETY: malloc_trim takes no pointers and is thread-safe in glibc.
    unsafe {
        libc::malloc_trim(0)
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    tracing::debug!(duration_ms, "returned free memory to the system");
}

/// Set up glibc's allocator. The program calls this before it starts a thread.
pub fn configure() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[allow(unsafe_code)]
    // Give each buffer from this size on its own mapping, which goes back to the system
    // when it is freed. By default glibc raises this limit up to 32 MiB as soon as such
    // a buffer is freed, and then keeps the memory of downloads and replies.
    // SAFETY: mallopt takes two integers, and no other thread runs yet.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A burst of requests ends with one more trim after the pause, and then with none.
    #[test]
    fn a_request_during_the_pause_is_postponed_and_not_lost() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut schedule = Schedule::default();
        assert_eq!(schedule.next(start), Next::Idle);
        schedule.asked = true;
        assert_eq!(schedule.next(start), Next::Trim);
        assert_eq!(schedule.next(after(1)), Next::Idle);
        for second in 1..5 {
            schedule.asked = true;
            assert_eq!(
                schedule.next(after(second)),
                Next::Wait(Duration::from_secs(5 - second))
            );
        }
        assert_eq!(schedule.next(after(5)), Next::Trim);
        assert_eq!(schedule.next(after(100)), Next::Idle);
    }
}
