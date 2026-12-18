//! The title's `Sleep`, passed to the host with the call's place in the
//! title noted for the frame's waits (`larp_gpu::framewaits`): its
//! polls sleep where its render thread ends a frame and where one of its
//! pools has run out, and only the place tells those apart.
//!
//! The optional `LARP_WAIT_SPIN_US` setting lets all title-imported non-alertable single-object waits poll briefly
//! before blocking; it has no caller-RVA filter. It is off by default; see the FAQ before enabling it.
//!
//! `LARP_SLEEP_PRECISE=1` sleeps the title's `Sleep(ms)` (ms > 0) on a
//! high-resolution waitable timer for that time instead of the host `Sleep`
//! (which with a 1 ms timer period lasts up to a period more); `Sleep(0)`
//! and `Sleep(INFINITE)` stay host calls. `LARP_SLEEP_PRECISE=log` keeps the
//! host `Sleep` and only logs. Either logs, once at 4096 and once at 65536
//! sleeps, the ms values asked for (with the mean time actually slept) and
//! the first places that asked. `LARP_SLEEP_SCALE_PCT=<1..100>` (probe)
//! sleeps that percentage of the time asked (on the precise timer when on).
#![allow(non_snake_case)]

use std::hint::spin_loop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    WaitForSingleObject as host_wait_for_single_object,
    WaitForSingleObjectEx as host_wait_for_single_object_ex,
};

use crate::{HleModule, hle_export, runtime};

/// `Sleep(ms)`: the return address is the place, and it is on the stack
/// only here, before any frame of ours.
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from)
}

/// `Sleep(ms)` called from `caller`.
extern "system" fn sleep_from(ms: u32, caller: usize) {
    // An offset past the image's end is a caller above the title, and
    // reads as one.
    let place = runtime::main_image()
        .and_then(|base| caller.checked_sub(base))
        .unwrap_or(0);
    let config = sleep_config();
    if !config.precise && !config.log && config.scale_pct == 100 {
        // SAFETY: plain wait.
        larp_gpu::framewaits::title_sleep(place, ms, || unsafe {
            windows_sys::Win32::System::Threading::Sleep(ms)
        });
        return;
    }
    let start = Instant::now();
    larp_gpu::framewaits::title_sleep(place, ms, || sleep_for(ms, config));
    if config.log {
        note_sleep(place, ms, start.elapsed());
    }
}

/// `LARP_SLEEP_PRECISE` and `LARP_SLEEP_SCALE_PCT`, read once.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SleepConfig {
    precise: bool,
    log: bool,
    scale_pct: u32,
}

fn parse_sleep_config(precise: Option<&str>, scale: Option<&str>) -> SleepConfig {
    let precise = precise.map(|v| v.trim().to_ascii_lowercase());
    let (precise, log) = match precise.as_deref() {
        Some("1" | "on" | "true" | "yes") => (true, true),
        Some("log") => (false, true),
        _ => (false, false),
    };
    let scale_pct = scale
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
        .map_or(100, |p| p.min(100));
    SleepConfig { precise, log: log || scale_pct != 100, scale_pct }
}

fn sleep_config() -> SleepConfig {
    static CONFIG: OnceLock<SleepConfig> = OnceLock::new();
    *CONFIG.get_or_init(|| {
        let precise = std::env::var("LARP_SLEEP_PRECISE").ok();
        let scale = std::env::var("LARP_SLEEP_SCALE_PCT").ok();
        let config = parse_sleep_config(precise.as_deref(), scale.as_deref());
        if config.log {
            tracing::info!(
                precise = config.precise,
                scale_pct = config.scale_pct,
                "title Sleep: LARP_SLEEP_PRECISE / LARP_SLEEP_SCALE_PCT"
            );
        }
        config
    })
}

/// The 100 ns units a `Sleep(ms)` lasts at `scale_pct` percent.
fn sleep_units(ms: u32, scale_pct: u32) -> i64 {
    i64::from(ms) * 10_000 * i64::from(scale_pct) / 100
}

/// The title's sleep as configured: `Sleep(0)` (a yield) and
/// `Sleep(INFINITE)` stay host calls.
fn sleep_for(ms: u32, config: SleepConfig) {
    use windows_sys::Win32::System::Threading::Sleep as host_sleep;
    if ms == 0 || ms == u32::MAX {
        // SAFETY: plain wait.
        unsafe { host_sleep(ms) };
        return;
    }
    let units = sleep_units(ms, config.scale_pct);
    if config.precise && precise_sleep(units) {
        return;
    }
    // SAFETY: plain wait (whole ms, at least 1).
    unsafe { host_sleep(((units + 9_999) / 10_000).max(1) as u32) };
}

/// Sleeps `units` (100 ns) on this thread's high-resolution waitable
/// timer; false if there is none.
fn precise_sleep(units: i64) -> bool {
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
        TIMER_ALL_ACCESS,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    /// The thread's timer, closed when the thread ends.
    struct Timer(HANDLE);
    impl Drop for Timer {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: our timer.
                unsafe { CloseHandle(self.0) };
            }
        }
    }
    thread_local! {
        // SAFETY: an unnamed timer with default security.
        static TIMER: Timer = Timer(unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        });
    }
    TIMER
        .try_with(|timer| {
            if timer.0.is_null() {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| tracing::warn!("title Sleep: no high-resolution timer; host Sleep"));
                return false;
            }
            // Negative: relative to now.
            let due = -units;
            // SAFETY: our timer; one-shot, no completion routine.
            if unsafe { SetWaitableTimer(timer.0, &due, 0, None, std::ptr::null(), 0) } == 0 {
                return false;
            }
            // SAFETY: our timer.
            unsafe { host_wait_for_single_object(timer.0, u32::MAX) == WAIT_OBJECT_0 }
        })
        .unwrap_or(false)
}

/// What the title's sleeps asked for: per ms value (calls, time slept),
/// and the first places with their ms.
#[derive(Default)]
struct SleepLog {
    calls: u64,
    by_ms: std::collections::BTreeMap<u32, (u64, Duration)>,
    places: Vec<(usize, u32, u64)>,
}

/// Distinct ms values and places kept.
const LOGGED_MS: usize = 32;
const LOGGED_PLACES: usize = 24;

impl SleepLog {
    fn note(&mut self, place: usize, ms: u32, slept: Duration) -> bool {
        self.calls += 1;
        if let Some(entry) = self.by_ms.get_mut(&ms) {
            entry.0 += 1;
            entry.1 += slept;
        } else if self.by_ms.len() < LOGGED_MS {
            self.by_ms.insert(ms, (1, slept));
        }
        if let Some(entry) = self.places.iter_mut().find(|e| e.0 == place && e.1 == ms) {
            entry.2 += 1;
        } else if self.places.len() < LOGGED_PLACES {
            self.places.push((place, ms, 1));
        }
        matches!(self.calls, 4096 | 65536)
    }

    fn lines(&self) -> (String, String) {
        let ms = self
            .by_ms
            .iter()
            .map(|(ms, (n, slept))| format!("{ms}ms x{n} (mean {:.2} ms)", slept.as_secs_f64() * 1e3 / *n as f64))
            .collect::<Vec<_>>()
            .join(", ");
        let places = self
            .places
            .iter()
            .map(|(place, ms, n)| format!("{place:#x}:{ms}ms x{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        (ms, places)
    }
}

fn note_sleep(place: usize, ms: u32, slept: Duration) {
    static LOG: std::sync::Mutex<Option<SleepLog>> = std::sync::Mutex::new(None);
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let log = log.get_or_insert_with(SleepLog::default);
    if log.note(place, ms, slept) {
        let (by_ms, places) = log.lines();
        tracing::info!(calls = log.calls, by_ms = %by_ms, places = %places, "title Sleep: ms asked (mean slept), places (title RVA)");
    }
}

/// Maximum spin window accepted from the environment. Longer windows
/// have already shown diminishing returns and can steal time from workers.
const MAX_WAIT_SPIN_US: u32 = 200;

/// Poll cadence while the title's wait is in its short spin window.
const WAIT_POLL_INTERVAL: Duration = Duration::from_micros(1);

/// Parse the opt-in spin window, keeping malformed values and unset values off.
fn parse_wait_spin_us(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .min(MAX_WAIT_SPIN_US)
}

/// The spin window is fixed at module initialization, before title imports are resolved.
fn wait_spin_us() -> u32 {
    static SPIN_US: OnceLock<u32> = OnceLock::new();
    *SPIN_US.get_or_init(|| {
        let raw = std::env::var("LARP_WAIT_SPIN_US").ok();
        let requested = raw
            .as_deref()
            .and_then(|value| value.trim().parse::<u32>().ok());
        let spin_us = parse_wait_spin_us(raw.as_deref());

        if let Some(requested) = requested {
            if requested > MAX_WAIT_SPIN_US {
                tracing::warn!(
                    requested_us = requested,
                    max_us = MAX_WAIT_SPIN_US,
                    "LARP_WAIT_SPIN_US was clamped"
                );
            }
        } else if raw.is_some() {
            tracing::warn!("invalid LARP_WAIT_SPIN_US; wait polling remains disabled");
        }

        if spin_us != 0 {
            tracing::info!(
                spin_us,
                "opt-in title wait polling enabled (non-alertable single-object waits)"
            );
        }
        spin_us
    })
}

/// Poll a waitable object briefly before making the requested blocking wait.
///
/// A zero-timeout wait is not a peek: if the object is signaled, the call
/// performs the normal acquisition/auto-reset and that result belongs to
/// the caller. Only WAIT_TIMEOUT is safe to retry. If the object is signaled
/// after the last poll, it remains signaled for the final blocking wait.
///
/// A finite timeout can be extended by the spin window plus one in-flight poll;
/// INFINITE remains infinite because internal WAIT_TIMEOUT results are never returned.
#[inline]
fn wait_with_spin(timeout_ms: u32, spin_us: u32, mut wait: impl FnMut(u32) -> u32) -> u32 {
    if timeout_ms == 0 || spin_us == 0 {
        return wait(timeout_ms);
    }

    let deadline = Instant::now() + Duration::from_micros(u64::from(spin_us));
    let mut first_poll = true;
    loop {
        if !first_poll && Instant::now() >= deadline {
            break;
        }
        first_poll = false;

        let result = wait(0);
        if result != WAIT_TIMEOUT {
            return result;
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }

        let next_poll = now + WAIT_POLL_INTERVAL;
        while {
            let now = Instant::now();
            now < next_poll && now < deadline
        } {
            spin_loop();
        }
    }

    wait(timeout_ms)
}

/// Alertable waits are passed straight through so APC delivery remains exactly
/// the host API's responsibility.
#[inline]
fn wait_ex_with_spin(
    timeout_ms: u32,
    spin_us: u32,
    alertable: i32,
    mut wait: impl FnMut(u32, i32) -> u32,
) -> u32 {
    if alertable != 0 {
        return wait(timeout_ms, alertable);
    }

    wait_with_spin(timeout_ms, spin_us, |timeout| wait(timeout, alertable))
}

/// The title's WaitForSingleObject, with the optional poll-before-block path.
extern "system" fn WaitForSingleObject(handle: HANDLE, timeout_ms: u32) -> u32 {
    wait_with_spin(timeout_ms, wait_spin_us(), |timeout| unsafe {
        host_wait_for_single_object(handle, timeout)
    })
}

/// The title's WaitForSingleObjectEx; alertable waits are never polled.
extern "system" fn WaitForSingleObjectEx(handle: HANDLE, timeout_ms: u32, alertable: i32) -> u32 {
    wait_ex_with_spin(
        timeout_ms,
        wait_spin_us(),
        alertable,
        |timeout, alertable| unsafe { host_wait_for_single_object_ex(handle, timeout, alertable) },
    )
}

pub(crate) fn module() -> HleModule {
    let mut exports = vec![hle_export!(Sleep)];
    // Do not install wait hooks at all unless explicitly enabled. The default
    // path therefore adds no per-wait branch or atomic read.
    if wait_spin_us() != 0 {
        exports.push(hle_export!(WaitForSingleObject));
        exports.push(hle_export!(WaitForSingleObjectEx));
    }

    HleModule {
        name: "waits",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, ReleaseMutex, SetEvent,
    };

    #[test]
    fn sleep_config_is_off_by_default() {
        let off = SleepConfig { precise: false, log: false, scale_pct: 100 };
        assert_eq!(parse_sleep_config(None, None), off);
        assert_eq!(parse_sleep_config(Some("0"), Some("100")), off);
        assert_eq!(parse_sleep_config(Some("1"), None), SleepConfig { precise: true, log: true, scale_pct: 100 });
        assert_eq!(parse_sleep_config(Some("log"), None), SleepConfig { precise: false, log: true, scale_pct: 100 });
        assert_eq!(parse_sleep_config(None, Some("50")), SleepConfig { precise: false, log: true, scale_pct: 50 });
        assert_eq!(parse_sleep_config(None, Some("0")), off);
        assert_eq!(parse_sleep_config(None, Some("250")), off);
        assert_eq!(parse_sleep_config(None, Some("x")), off);
    }

    #[test]
    fn sleep_units_scale() {
        assert_eq!(sleep_units(1, 100), 10_000);
        assert_eq!(sleep_units(2, 50), 10_000);
        assert_eq!(sleep_units(1, 25), 2_500);
    }

    #[test]
    fn precise_sleep_lasts_about_the_time_asked() {
        let start = Instant::now();
        for _ in 0..20 {
            assert!(precise_sleep(sleep_units(1, 100)));
        }
        let mean = start.elapsed().as_secs_f64() * 1e3 / 20.0;
        // At least the time asked; loose upper bound for a busy test machine.
        assert!((0.99..1.9).contains(&mean), "mean {mean} ms");
    }

    #[test]
    fn sleep_log_keeps_first_values_and_places() {
        let mut log = SleepLog::default();
        for i in 0..4095u32 {
            assert!(!log.note(0x100 + (i % 3) as usize, 1 + i % 2, Duration::from_millis(1)));
        }
        assert!(log.note(0x100, 1, Duration::from_millis(1)));
        let (by_ms, places) = log.lines();
        assert!(by_ms.starts_with("1ms x2049 (mean 1.00 ms), 2ms x2047"), "{by_ms}");
        assert!(places.contains("0x100:1ms x"), "{places}");
        for ms in 0..100 {
            log.note(0, ms, Duration::ZERO);
        }
        assert_eq!(log.by_ms.len(), LOGGED_MS);
        assert_eq!(log.places.len(), LOGGED_PLACES);
    }

    #[test]
    fn spin_setting_is_off_by_default_and_bounded() {
        assert_eq!(parse_wait_spin_us(None), 0);
        assert_eq!(parse_wait_spin_us(Some("0")), 0);
        assert_eq!(parse_wait_spin_us(Some(" 50 ")), 50);
        assert_eq!(parse_wait_spin_us(Some("200")), 200);
        assert_eq!(parse_wait_spin_us(Some("201")), MAX_WAIT_SPIN_US);
        assert_eq!(parse_wait_spin_us(Some("not-a-number")), 0);
    }

    #[test]
    fn signaled_poll_result_is_returned_without_a_second_wait() {
        let mut calls = Vec::new();
        let result = wait_with_spin(100, 50, |timeout| {
            calls.push(timeout);
            WAIT_OBJECT_0
        });

        assert_eq!(result, WAIT_OBJECT_0);
        assert_eq!(calls, [0]);
    }

    #[test]
    fn zero_timeout_is_not_extended_by_the_spin_window() {
        let mut calls = Vec::new();
        let result = wait_with_spin(0, 50, |timeout| {
            calls.push(timeout);
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [0]);
    }

    #[test]
    fn disabled_spin_uses_the_original_timeout_once() {
        let mut calls = Vec::new();
        let result = wait_with_spin(17, 0, |timeout| {
            calls.push(timeout);
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [17]);
    }

    #[test]
    fn final_wait_keeps_the_callers_original_timeout() {
        for original_timeout in [17, u32::MAX] {
            let mut calls = Vec::new();
            let result = wait_with_spin(original_timeout, 1, |timeout| {
                calls.push(timeout);
                if timeout == 0 {
                    WAIT_TIMEOUT
                } else {
                    WAIT_OBJECT_0
                }
            });

            assert_eq!(result, WAIT_OBJECT_0);
            assert_eq!(calls.first(), Some(&0));
            assert_eq!(calls.last(), Some(&original_timeout));
        }
    }

    #[test]
    fn non_timeout_statuses_are_returned_without_retrying() {
        for status in [0x80, u32::MAX] {
            let mut calls = 0;
            let result = wait_with_spin(17, 50, |_| {
                calls += 1;
                status
            });

            assert_eq!(result, status);
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn alertable_waits_bypass_polling() {
        let mut calls = Vec::new();
        let result = wait_ex_with_spin(17, 50, 1, |timeout, alertable| {
            calls.push((timeout, alertable));
            WAIT_TIMEOUT
        });

        assert_eq!(result, WAIT_TIMEOUT);
        assert_eq!(calls, [(17, 1)]);
    }

    #[test]
    fn auto_reset_event_poll_consumes_the_signal_exactly_once() {
        // SAFETY: create and close an event owned by this test.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());
        // SAFETY: event is valid and owned by this test.
        assert_ne!(unsafe { SetEvent(event) }, 0);

        let result = wait_ex_with_spin(u32::MAX, 50, 0, |timeout, alertable| unsafe {
            host_wait_for_single_object_ex(event, timeout, alertable)
        });
        assert_eq!(result, WAIT_OBJECT_0);

        // The successful poll was the caller's wait and consumed the auto-reset
        // signal; it must not be consumed a second time.
        // SAFETY: event remains valid until CloseHandle below.
        assert_eq!(
            unsafe { host_wait_for_single_object(event, 0) },
            WAIT_TIMEOUT
        );
        // SAFETY: close the handle created above.
        assert_ne!(unsafe { CloseHandle(event) }, 0);
    }

    #[test]
    fn abandoned_mutex_result_is_returned_and_ownership_is_granted_once() {
        // SAFETY: create and close a mutex owned by this test.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, std::ptr::null()) };
        assert!(!mutex.is_null());

        let mutex_handle = mutex as usize;
        let owner = std::thread::spawn(move || {
            // SAFETY: the parent keeps the mutex handle open until this thread joins.
            assert_eq!(
                unsafe { host_wait_for_single_object(mutex_handle as HANDLE, u32::MAX) },
                WAIT_OBJECT_0
            );
            // Exiting while owning the mutex deliberately makes it abandoned.
        });
        owner.join().expect("mutex owner thread");

        let mut calls = Vec::new();
        let result = wait_ex_with_spin(1_000, 50, 0, |timeout, alertable| {
            calls.push(timeout);
            // SAFETY: the mutex remains valid and is not owned by another thread.
            unsafe { host_wait_for_single_object_ex(mutex, timeout, alertable) }
        });

        assert_eq!(result, 0x80); // WAIT_ABANDONED_0
        assert_eq!(calls, [0]);
        // SAFETY: WAIT_ABANDONED granted ownership to this thread.
        assert_ne!(unsafe { ReleaseMutex(mutex) }, 0);
        // SAFETY: close the mutex created above.
        assert_ne!(unsafe { CloseHandle(mutex) }, 0);
    }

    #[test]
    fn signal_after_the_spin_window_is_seen_by_the_final_wait() {
        // SAFETY: create an event shared with the signaling test thread.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());

        let signal_handle = event as usize;
        let signaler = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            // SAFETY: the parent keeps the event alive until this thread joins.
            assert_ne!(unsafe { SetEvent(signal_handle as HANDLE) }, 0);
        });

        let result = wait_ex_with_spin(1_000, 50, 0, |timeout, alertable| unsafe {
            host_wait_for_single_object_ex(event, timeout, alertable)
        });
        assert_eq!(result, WAIT_OBJECT_0);
        signaler.join().expect("event signaler thread");

        // SAFETY: close the handle created above after the signaler has joined.
        assert_ne!(unsafe { CloseHandle(event) }, 0);
    }
}
