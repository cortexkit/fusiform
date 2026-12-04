#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub(crate) fn trim() {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    // Apply and catalog workers share one throttle because glibc trims all
    // arenas. Skip a competing trim rather than making the worker wait for it.
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    let now = Instant::now();
    if last.is_some_and(|then| now.duration_since(then) < Duration::from_secs(5)) {
        return;
    }
    *last = Some(now);
    // SAFETY: malloc_trim takes no pointers and is thread-safe in glibc.
    unsafe { libc::malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn trim() {}
