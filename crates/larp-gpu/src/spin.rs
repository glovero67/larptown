//! Probes that burn CPU time at one place, to tell whether the thread that
//! runs it is on the frame's critical path: `LARP_BIND_SPIN_NS` (every
//! `crate::draw::State::bind`, the recording threads),
//! `LARP_TITLE_SPIN_NS` (every present of the title, its presenting
//! thread) and `LARP_SUBMIT_SPIN_NS` (every `ExecuteCommandLists` call of
//! the title, its submitting thread). Each takes nanoseconds; unset or 0
//! is off. The time is spun on the clock: no sleep, no lock.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The nanoseconds `name` gives (read once by the caller), said if any.
fn read(name: &str, place: &str) -> u64 {
    let ns = std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    if ns != 0 {
        tracing::info!(ns, "{name}: a busy spin of this many nanoseconds at {place}");
    }
    ns
}

#[inline]
fn spin(ns: u64) {
    if ns == 0 {
        return;
    }
    let span = Duration::from_nanos(ns);
    let started = Instant::now();
    while started.elapsed() < span {
        std::hint::spin_loop();
    }
}

/// `LARP_BIND_SPIN_NS`.
#[inline]
pub(crate) fn bind() {
    static NS: OnceLock<u64> = OnceLock::new();
    spin(*NS.get_or_init(|| read("LARP_BIND_SPIN_NS", "every bind of a draw or dispatch")));
}

/// `LARP_TITLE_SPIN_NS`.
#[inline]
pub(crate) fn title() {
    static NS: OnceLock<u64> = OnceLock::new();
    spin(*NS.get_or_init(|| read("LARP_TITLE_SPIN_NS", "every present of the title")));
}

/// `LARP_SUBMIT_SPIN_NS`.
#[inline]
pub(crate) fn submit() {
    static NS: OnceLock<u64> = OnceLock::new();
    spin(*NS.get_or_init(|| read("LARP_SUBMIT_SPIN_NS", "every ExecuteCommandLists call of the title")));
}
