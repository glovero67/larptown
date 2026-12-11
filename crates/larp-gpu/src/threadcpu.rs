//! Which threads use the processor (`LARP_THREAD_CPU=<seconds>`; unset or
//! 0: off, and nothing here runs but one load of a `OnceLock`).
//!
//! Every so many seconds the thread that watches for stalls
//! (`crate::stall::start`) reads every thread's processor time
//! (`GetThreadTimes`) and says one `thread cpu:` line: the heaviest
//! [`TOP`] threads of the time since the line before, each as a percentage
//! of one core, with the share of it in the kernel. Nothing runs on the
//! frame's threads but [`role`], once per thread and role.
//!
//! The title's threads have no names of their own: they are told by what
//! they call ([`role`]). A thread at 90 % or more of a core is at its
//! limit. `GetThreadTimes` counts in clock ticks (about 15.6 ms), which is
//! fine over seconds and nothing for one frame (`crate::slowframe` reads
//! cycles there).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Threads named in a line at most; the others are summed.
const TOP: usize = 8;

/// `LARP_THREAD_CPU`'s value in seconds; 0 (off) when unset or not a
/// number. Trimmed like the other env numbers.
fn parse_s(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn window_s() -> u32 {
    static S: OnceLock<u32> = OnceLock::new();
    *S.get_or_init(|| parse_s(std::env::var("LARP_THREAD_CPU").ok().as_deref()))
}

/// Whether the threads' processor time is said (`LARP_THREAD_CPU` above 0).
pub(crate) fn on() -> bool {
    window_s() != 0
}

/// What a title thread does in the layer ([`role`]); a thread may have
/// several.
pub(crate) const PRESENTS: u8 = 1;
pub(crate) const SUBMITS: u8 = 2;
pub(crate) const FRAME_EVENTS: u8 = 4;
pub(crate) const RECORDS: u8 = 8;

/// The title's threads by id, with their roles.
static ROLES: Mutex<Vec<(u32, u8)>> = Mutex::new(Vec::new());

thread_local! {
    /// The roles this thread has in [`ROLES`].
    static NOTED: Cell<u8> = const { Cell::new(0) };
}

/// This title thread does `what` (one of the roles above): kept the first
/// time, for the line's name of the thread.
pub(crate) fn role(what: u8) {
    if !on() || NOTED.try_with(|n| n.replace(n.get() | what) & what != 0).unwrap_or(true) {
        return;
    }
    // SAFETY: a plain query.
    let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let mut roles = ROLES.lock().unwrap_or_else(|e| e.into_inner());
    match roles.iter_mut().find(|r| r.0 == thread) {
        Some(known) => known.1 |= what,
        None => roles.push((thread, what)),
    }
}

/// The name of a title thread with `roles`: `title:presents+submits`.
fn role_name(roles: u8) -> String {
    const WORDS: [(u8, &str); 4] =
        [(PRESENTS, "presents"), (SUBMITS, "submits"), (FRAME_EVENTS, "events"), (RECORDS, "records")];
    let words: Vec<&str> = WORDS.iter().filter(|w| roles & w.0 != 0).map(|w| w.1).collect();
    format!("title:{}", words.join("+"))
}

/// The line's name of a thread: its role in the layer if it has one, else
/// the name it was given (spaces made `_`: a name is one field), else
/// `unnamed`.
fn thread_name(roles: u8, given: &str) -> String {
    if roles != 0 {
        role_name(roles)
    } else if given.trim().is_empty() {
        "unnamed".to_owned()
    } else {
        given.trim().replace(char::is_whitespace, "_")
    }
}

/// A thread's processor time in a window: user and kernel microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Used {
    thread: u32,
    user: u64,
    kernel: u64,
}

impl Used {
    fn all(&self) -> u64 {
        self.user + self.kernel
    }
}

/// What each thread of `now` used since `before` (thread id to user and
/// kernel microseconds so far), heaviest first, without those that used
/// nothing. A thread not in `before` began in the window: all its time is
/// the window's.
fn used(before: &HashMap<u32, (u64, u64)>, now: &HashMap<u32, (u64, u64)>) -> Vec<Used> {
    let mut all: Vec<Used> = now
        .iter()
        .map(|(&thread, &(user, kernel))| {
            let (user_before, kernel_before) = before.get(&thread).copied().unwrap_or((0, 0));
            Used { thread, user: user.saturating_sub(user_before), kernel: kernel.saturating_sub(kernel_before) }
        })
        .filter(|u| u.all() > 0)
        .collect();
    all.sort_by_key(|u| (std::cmp::Reverse(u.all()), u.thread));
    all
}

/// A window's figures ([`line`]).
struct Window<'a> {
    seconds: f64,
    frames: u64,
    draws: u64,
    /// Threads the process has, and the processors it may use.
    threads: usize,
    cores: usize,
    /// Heaviest first ([`used`]).
    used: &'a [Used],
}

/// The line of a window: `thread cpu:`, `key=value` fields, then the
/// heaviest threads between bars, each `name tid= cpu= k=` in percent of
/// one core (`k`: the part of `cpu` in the kernel), then the others summed.
fn line(w: &Window, name: impl Fn(u32) -> String) -> String {
    use std::fmt::Write;
    let percent = |us: u64| us as f64 / (w.seconds * 1e6).max(1.0) * 100.0;
    let process: u64 = w.used.iter().map(Used::all).sum();
    let mut s = format!(
        "thread cpu: s={:.1} fps={:.1} draws={:.0} threads={} cores={} proc={:.1}",
        w.seconds,
        w.frames as f64 / w.seconds.max(1e-3),
        w.draws as f64 / w.frames.max(1) as f64,
        w.threads,
        w.cores,
        percent(process),
    );
    let top = w.used.len().min(TOP);
    for u in &w.used[..top] {
        let _ = write!(s, " | {} tid={} cpu={:.1} k={:.1}", name(u.thread), u.thread, percent(u.all()), percent(u.kernel));
    }
    let rest = &w.used[top..];
    let _ = write!(s, " | rest n={} cpu={:.1}", rest.len(), percent(rest.iter().map(Used::all).sum()));
    s
}

fn micros(t: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) / 10
}

/// Every thread of the process: its id, and its user and kernel
/// microseconds so far.
fn threads() -> HashMap<u32, (u64, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadTimes, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let mut all = HashMap::new();
    // SAFETY: a snapshot opened and closed here, walked with an entry of
    // the size it is told; each thread's handle opened and closed here,
    // with four valid out pointers.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return all;
        }
        let process = GetCurrentProcessId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == process {
                let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.th32ThreadID);
                if !handle.is_null() {
                    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
                    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
                    if GetThreadTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0 {
                        all.insert(entry.th32ThreadID, (micros(user), micros(kernel)));
                    }
                    CloseHandle(handle);
                }
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    all
}

/// What the last line left: when it was said, and the counts then.
pub(crate) struct Sampler {
    at: Instant,
    frame: u64,
    drawn: u64,
    times: HashMap<u32, (u64, u64)>,
}

/// Called by the thread that watches for stalls, every 100 ms: says the
/// line when the window has passed. The first call only reads the counts.
pub(crate) fn tick(sampler: &mut Option<Sampler>) {
    if !on() {
        return;
    }
    let Some(last) = sampler else {
        *sampler = Some(Sampler {
            at: Instant::now(),
            frame: crate::frame::current(),
            drawn: crate::draw::drawn(),
            times: threads(),
        });
        return;
    };
    let now = Instant::now();
    let passed = now.duration_since(last.at);
    if passed < Duration::from_secs(u64::from(window_s())) {
        return;
    }
    let (frame, drawn, times) = (crate::frame::current(), crate::draw::drawn(), threads());
    let used = used(&last.times, &times);
    let roles = ROLES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let said = line(
        &Window {
            seconds: passed.as_secs_f64(),
            frames: frame.saturating_sub(last.frame),
            draws: drawn.saturating_sub(last.drawn),
            threads: times.len(),
            cores: std::thread::available_parallelism().map_or(0, usize::from),
            used: &used,
        },
        |thread| {
            let roles = roles.iter().find(|r| r.0 == thread).map_or(0, |r| r.1);
            thread_name(roles, &crate::stall::name_of(thread))
        },
    );
    (last.at, last.frame, last.drawn, last.times) = (now, frame, drawn, times);
    tracing::info!("{said}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_s_is_off_unless_a_number() {
        assert_eq!(parse_s(None), 0);
        assert_eq!(parse_s(Some("5")), 5);
        assert_eq!(parse_s(Some(" 5 ")), 5);
        assert_eq!(parse_s(Some("0")), 0);
        assert_eq!(parse_s(Some("often")), 0);
    }

    #[test]
    fn a_title_thread_is_named_by_its_roles() {
        assert_eq!(role_name(RECORDS), "title:records");
        assert_eq!(role_name(PRESENTS | SUBMITS), "title:presents+submits");
        assert_eq!(role_name(PRESENTS | SUBMITS | FRAME_EVENTS | RECORDS), "title:presents+submits+events+records");
        // The role before a name it was given (the profiler names them too).
        assert_eq!(thread_name(SUBMITS, "title: submits"), "title:submits");
        assert_eq!(thread_name(0, "larp-relay"), "larp-relay");
        assert_eq!(thread_name(0, "XMA decoder"), "XMA_decoder");
        assert_eq!(thread_name(0, ""), "unnamed");
        assert_eq!(thread_name(0, " "), "unnamed");
    }

    #[test]
    fn used_is_the_difference_heaviest_first() {
        let before = HashMap::from([(1, (1_000, 500)), (2, (10, 10)), (3, (7, 7))]);
        // Thread 3 used nothing, 4 began in the window, 5 was not there before and is idle.
        let now = HashMap::from([(1, (2_000, 600)), (2, (5_010, 10)), (3, (7, 7)), (4, (300, 0)), (5, (0, 0))]);
        assert_eq!(
            used(&before, &now),
            [
                Used { thread: 2, user: 5_000, kernel: 0 },
                Used { thread: 1, user: 1_000, kernel: 100 },
                Used { thread: 4, user: 300, kernel: 0 },
            ]
        );
    }

    #[test]
    fn the_line_names_the_heaviest_and_sums_the_rest() {
        // Ten threads over 5 s: the first at 97 % of a core, 6 % of it in the kernel.
        let mut all = vec![Used { thread: 100, user: 4_550_000, kernel: 300_000 }];
        all.extend((1..10).map(|i| Used { thread: 100 + i, user: 500_000, kernel: 0 }));
        let said = line(
            &Window { seconds: 5.0, frames: 116, draws: 1_137_960, threads: 40, cores: 16, used: &all },
            |thread| if thread == 100 { "title:records".to_owned() } else { "unnamed".to_owned() },
        );
        assert!(
            said.starts_with(
                "thread cpu: s=5.0 fps=23.2 draws=9810 threads=40 cores=16 proc=187.0 | title:records tid=100 cpu=97.0 k=6.0 \
                 | unnamed tid=101 cpu=10.0 k=0.0 | "
            ),
            "{said}"
        );
        assert_eq!(said.matches(" tid=").count(), TOP);
        assert!(said.ends_with(" | unnamed tid=107 cpu=10.0 k=0.0 | rest n=2 cpu=20.0"), "{said}");
    }

    #[test]
    fn the_real_threads_are_read() {
        // This test's own thread is among the process's.
        // SAFETY: a plain query.
        let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        assert!(threads().contains_key(&me));
    }
}
