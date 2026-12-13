//! One line per slow frame (`LARP_SLOW_FRAMES=<ms>`; unset or 0: off, and
//! every hook here is one load of a `OnceLock`).
//!
//! A frame is the time from one swap chain present's return to the next
//! ([`presented`], where the frame meter counts it). When it took the
//! threshold or more, one `slow frame:` line says where the time went:
//!
//! - the present's own parts on the presenting thread ([`Span`], timed by a
//!   [`Lap`] through `Host::present`);
//! - what our threads waited for ([`waited`], from every `crate::stall::doing`
//!   note), the presenting thread's apart from the others';
//! - the title's calls into the layer ([`called`], from
//!   `crate::framewaits::call`), and what is left of the frame outside them
//!   on the presenting thread: the title's own code and waits;
//! - the presenting thread's processor time against the wall time (thread
//!   cycles, so exact for one frame, unlike `GetThreadTimes`' ticks), the
//!   whole process's, and the page faults of the frame;
//! - the probe of the title's `ExecuteCommandLists` (`z_`, `mk_`, ...): the
//!   stages of the layer's submissions ([`stage`], from
//!   `crate::submitzones`), what was made or mapped ([`timed`]), the page
//!   faults inside the calls, the card's memory at the frame's end and the
//!   adapter's paging in the frame ([`paging`]).
//!
//! The sums are since the frame before, so the meter's time (which runs
//! after the present returned) is the one of the present before. Waits
//! overlap the spans they happen in, and a wait noted inside another counts
//! in both. At most [`LINES_A_SECOND`] lines a second; what was left out is
//! counted in the next line's `skipped`.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::framewaits::Call;
use crate::stall::Doing;

/// Lines said in one second at most.
const LINES_A_SECOND: u32 = 20;

/// `LARP_SLOW_FRAMES`' value in milliseconds; 0 (off) when unset or not a
/// number. Trimmed like the other env numbers.
fn parse_ms(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn threshold_ms() -> u32 {
    static MS: OnceLock<u32> = OnceLock::new();
    *MS.get_or_init(|| parse_ms(std::env::var("LARP_SLOW_FRAMES").ok().as_deref()))
}

/// Whether slow frames are said (`LARP_SLOW_FRAMES` above 0).
pub(crate) fn on() -> bool {
    threshold_ms() != 0
}

/// A part of the present on the presenting thread.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Span {
    /// What the queues still held, run at the present.
    Held,
    /// `Host::present` before it takes the presenter's lock.
    Pre,
    /// Taking the presenter's lock.
    Lock,
    /// The swap chain made or resized (with the settle before it).
    Remake,
    /// Our frame generation's present (it shows the frame itself).
    Fg,
    /// Recording the copy into the back buffer (planes, overlay, capture).
    Copy,
    /// Sending that list.
    Send,
    /// After the send: the overlay's panel retired, a captured frame saved.
    Save,
    /// Streamline's calls around the swap chain's present.
    Slfg,
    /// The swap chain's `Present`.
    Swap,
    /// The frame meter after the present (the present before's).
    Meter,
}

const SPANS: usize = 11;
const SPAN_KEYS: [&str; SPANS] =
    ["held", "pre", "lock", "remake", "fg", "copy", "send", "save", "slfg", "swap", "meter"];

/// Nanoseconds per [`Span`] since the last frame.
static SPAN_NS: [AtomicU64; SPANS] = [const { AtomicU64::new(0) }; SPANS];

/// A clock that gives the time since its last mark to a [`Span`].
pub(crate) struct Lap(Option<Instant>);

/// Starts a [`Lap`] (one that does nothing when slow frames are off).
pub(crate) fn lap() -> Lap {
    Lap(on().then(Instant::now))
}

impl Lap {
    /// The time since the start or the last mark was `span`'s.
    pub(crate) fn mark(&mut self, span: Span) {
        if let Some(at) = &mut self.0 {
            let now = Instant::now();
            SPAN_NS[span as usize].fetch_add(now.duration_since(*at).as_nanos() as u64, Relaxed);
            *at = now;
        }
    }
}

/// The [`Doing`]s that are timed: all but `Nothing` and `Idle`.
const WAITS: usize = 10;
const WAIT_KEYS: [&str; WAITS] =
    ["guards", "journal", "read", "change", "handler", "card", "line", "wide", "pipewait", "pipemake"];

/// Nanoseconds per timed [`Doing`] since the last frame: row 0 the
/// presenting thread's, row 1 every other thread's.
static WAIT_NS: [[AtomicU64; WAITS]; 2] = [const { [const { AtomicU64::new(0) }; WAITS] }; 2];

/// Whether `what` is timed, and its place in [`WAIT_KEYS`].
fn wait_index(what: Doing) -> Option<usize> {
    (what as usize).checked_sub(2).filter(|&i| i < WAITS)
}

/// The time a `crate::stall::doing` note of `what` begins at, if timed.
pub(crate) fn wait_begins(what: Doing) -> Option<Instant> {
    (on() && wait_index(what).is_some()).then(Instant::now)
}

thread_local! {
    /// Whether this thread has made a present.
    static PRESENTER: Cell<bool> = const { Cell::new(false) };
    /// When this thread's present began, and its cycles then.
    static BEGUN: Cell<Option<(Instant, u64)>> = const { Cell::new(None) };
}

fn presenter() -> bool {
    PRESENTER.try_with(Cell::get).unwrap_or(false)
}

/// A note of `what` that began at `since` ends now.
pub(crate) fn waited(what: Doing, since: Instant) {
    if let Some(i) = wait_index(what) {
        WAIT_NS[usize::from(!presenter())][i].fetch_add(since.elapsed().as_nanos() as u64, Relaxed);
    }
}

const CALLS: usize = 6;
const CALL_KEYS: [&str; CALLS] = ["exec", "signal", "qwait", "present", "evpoll", "evwait"];

/// Per [`Call`] since the last frame, all threads: calls, nanoseconds,
/// the longest one's.
static CALL_NS: [[AtomicU64; 3]; CALLS] = [const { [const { AtomicU64::new(0) }; 3] }; CALLS];
/// Nanoseconds of those on the presenting thread.
static PRESENTER_CALL_NS: AtomicU64 = AtomicU64::new(0);

/// The title's call `what` took `spent`. Not the present: it has its own
/// time ([`present_begins`] to [`presented`]), and returns after the frame
/// was counted.
pub(crate) fn called(what: Call, spent: Duration) {
    if !on() || matches!(what, Call::Present) {
        return;
    }
    let ns = spent.as_nanos() as u64;
    let sum = &CALL_NS[what as usize];
    sum[0].fetch_add(1, Relaxed);
    sum[1].fetch_add(ns, Relaxed);
    sum[2].fetch_max(ns, Relaxed);
    if presenter() {
        PRESENTER_CALL_NS.fetch_add(ns, Relaxed);
    }
}

/// The stages of `Host::submit`: `crate::submitzones::Place` up to `Sync`,
/// in its order.
const STAGES: usize = 18;
const STAGE_KEYS: [&str; STAGES] = [
    "lock", "plan", "blocked", "sweep", "begin", "ask", "steps", "preludes", "flush", "snap", "pieces", "texsend",
    "smallsend", "sparse", "cardbefore", "execute", "after", "sync",
];

/// Nanoseconds per submit stage since the last frame, all threads.
static STAGE_NS: [AtomicU64; STAGES] = [const { AtomicU64::new(0) }; STAGES];
/// Submissions ended since the last frame, and the longest one's
/// nanoseconds.
static SUBMITS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Nanoseconds of the layer's own host calls (`crate::submitzones::host`:
/// list opens and closes, `ExecuteCommandLists`, `UpdateTileMappings`,
/// signals) since the last frame, all threads.
static HOST_NS: AtomicU64 = AtomicU64::new(0);
/// Page faults of the process while a title `ExecuteCommandLists` ran
/// (any thread's faults in that time; calls that overlap count twice).
static EXEC_FAULTS: AtomicU64 = AtomicU64::new(0);

/// A stage (`crate::submitzones::Place as usize`) of a submission took
/// `spent`; places past the submission's are not counted.
pub(crate) fn stage(place: usize, spent: Duration) {
    if let Some(sum) = STAGE_NS.get(place) {
        sum.fetch_add(spent.as_nanos() as u64, Relaxed);
    }
}

/// A submission (`Host::submit`) took `spent`, whole.
pub(crate) fn submitted(spent: Duration) {
    SUBMITS[0].fetch_add(1, Relaxed);
    SUBMITS[1].fetch_max(spent.as_nanos() as u64, Relaxed);
}

/// A host call of the layer's own took `spent`.
pub(crate) fn host_call(spent: Duration) {
    HOST_NS.fetch_add(spent.as_nanos() as u64, Relaxed);
}

/// The process had `faults` page faults during one title `ExecuteCommandLists`.
pub(crate) fn exec_faults(faults: u32) {
    EXEC_FAULTS.fetch_add(u64::from(faults), Relaxed);
}

/// What was made on any thread ([`timed`]): kernel allocations and
/// mappings.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Made {
    /// `CreateHeap`, other than `crate::heaps`' PC-memory heaps.
    Heap,
    /// `CreateHeap` of a `crate::heaps` heap in the PC's memory (upload,
    /// read-back, shared), made on the thread that needed it.
    PcHeap,
    /// `CreateCommittedResource`.
    Committed,
    /// `CreatePlacedResource`.
    Placed,
    /// `Map`.
    Map,
    /// A texture placed by D3D12 Memory Allocator (`crate::texheap`); its
    /// bytes are those of the heaps it made for it.
    Texture,
    /// Of those, the ones made on a thread inside a submission
    /// (`crate::submitzones::submitting`): on the send path.
    TextureInSubmission,
    /// A registry texture used again instead of made (`crate::texreuse`);
    /// its bytes are the texture's.
    TextureReused,
    /// Uploads of the texture events that a drain read and detiled itself
    /// (`crate::texevents::take`, on the send path): the texture threads
    /// had not reached them. The time includes waits for a read a thread
    /// was in; the bytes are 0.
    DrainRead,
    /// Waits of a take for a heap of ours another thread was making
    /// (`crate::heaps`, `LARP_HEAP_KEEP`), instead of making one more.
    HeapWait,
    /// A placed buffer zeroed by the CPU through its mapping, as a committed
    /// one is made (`Host::shared_buffer`, `Host::card_mapped_buffer_as`).
    Zero,
    /// Of [`Made::Texture`], the allocator's part: waits for its pool's lock
    /// and any heap it made (`crate::texheap`).
    TextureAlloc,
}

const MADES: usize = 12;
const MADE_KEYS: [&str; MADES] = [
    "heap", "pcheap", "commit", "placed", "map", "tex", "texsub", "texreuse", "texdrain", "heapwait", "zero", "texalloc",
];

/// Per [`Made`] since the last frame: calls, nanoseconds, bytes.
static MADE_SUM: [[AtomicU64; 3]; MADES] = [const { [const { AtomicU64::new(0) }; 3] }; MADES];
/// The longest of those calls since the last frame.
static MADE_MAX: AtomicU64 = AtomicU64::new(0);
/// What the longest was and where it was asked for (the caller of the
/// layer's function that made it, where that function passes its caller
/// on), for `mk_max_at`.
static MADE_MAX_AT: Mutex<Option<(Made, &'static std::panic::Location<'static>)>> = Mutex::new(None);

/// `what` of `bytes` took `spent`.
#[track_caller]
pub(crate) fn made(what: Made, bytes: u64, spent: Duration) {
    made_many(what, 1, bytes, spent);
}

/// `n` of `what`, of `bytes` in all, took `spent` together.
#[track_caller]
pub(crate) fn made_many(what: Made, n: u64, bytes: u64, spent: Duration) {
    let ns = spent.as_nanos() as u64;
    let sum = &MADE_SUM[what as usize];
    sum[0].fetch_add(n, Relaxed);
    sum[1].fetch_add(ns, Relaxed);
    sum[2].fetch_add(bytes, Relaxed);
    if MADE_MAX.fetch_max(ns, Relaxed) < ns {
        *MADE_MAX_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some((what, std::panic::Location::caller()));
    }
}

/// `mk_max_at`'s value: the longest creation's key and site, `-` for none.
fn max_at(at: Option<(Made, &std::panic::Location)>) -> String {
    match at {
        Some((what, at)) => {
            let file = at.file().rsplit(['/', '\\']).next().unwrap_or("?");
            format!("{}@{file}:{}", MADE_KEYS[what as usize], at.line())
        }
        None => "-".into(),
    }
}

/// `f`, a call that makes `what` of `bytes`, timed for the line when slow
/// frames are on.
#[track_caller]
pub(crate) fn timed<R>(what: Made, bytes: u64, f: impl FnOnce() -> R) -> R {
    if !on() {
        return f();
    }
    let at = Instant::now();
    let r = f();
    made(what, bytes, at.elapsed());
    r
}

/// The adapter's paging counters (`D3DKMTQueryStatistics`, the whole
/// adapter, every process): bytes evicted, bytes moved out of the card's
/// memory, bytes moved into it. `None` where the system gives none.
fn paging() -> Option<[u64; 3]> {
    use windows_sys::Wdk::Graphics::Direct3D::{
        D3DKMT_QUERYSTATISTICS, D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMTQueryStatistics,
    };
    static LUID: OnceLock<windows_sys::Win32::Foundation::LUID> = OnceLock::new();
    let luid = match LUID.get() {
        Some(&luid) => luid,
        None => {
            let host = crate::host::host_if_initialized()?;
            // SAFETY: a plain query of a live device.
            let luid = unsafe { host.device.GetAdapterLuid() };
            *LUID.get_or_init(|| windows_sys::Win32::Foundation::LUID { LowPart: luid.LowPart, HighPart: luid.HighPart })
        }
    };
    let mut query = D3DKMT_QUERYSTATISTICS { Type: D3DKMT_QUERYSTATISTICS_ADAPTER, AdapterLuid: luid, ..Default::default() };
    // SAFETY: a query structure of ours, of the adapter type; the result is
    // the union's adapter member.
    unsafe {
        if D3DKMTQueryStatistics((&raw mut query).cast_const()) < 0 {
            return None;
        }
        let info = &query.QueryResult.AdapterInformation;
        let t = &info.PagingTransfer;
        Some([
            info.PagingFault.Evictions.Bytes,
            t.BytesTransferredFromMemoryToMdl + t.BytesTransferredFromMemoryToAperture,
            t.BytesTransferredFromMdlToMemory + t.BytesTransferredFromApertureToMemory,
        ])
    }
}

/// The title's present begins on this thread.
pub(crate) fn present_begins() {
    if !on() {
        return;
    }
    let _ = PRESENTER.try_with(|p| p.set(true));
    let _ = BEGUN.try_with(|b| b.set(Some((Instant::now(), thread_cycles()))));
}

/// This thread's processor cycles so far.
fn thread_cycles() -> u64 {
    use windows_sys::Win32::System::Threading::GetCurrentThread;
    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let mut cycles = 0;
    // SAFETY: our own thread and a valid out pointer.
    unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
    cycles
}

/// The process's processor cycles so far, every thread.
fn process_cycles() -> u64 {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;
    let mut cycles = 0;
    // SAFETY: our own process and a valid out pointer.
    unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) };
    cycles
}

/// The processor's cycle counter, which the cycle times above count in.
fn cycles_now() -> u64 {
    // SAFETY: a plain read of the time stamp counter.
    #[allow(unused_unsafe)]
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
}

/// The process's page faults so far (soft and hard; the count wraps).
pub(crate) fn page_faults() -> u32 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data, zero is valid; our own process and a counters
    // structure of the size given.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        counters.cb = size;
        GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size);
        counters.PageFaultCount
    }
}

/// Which lines are said: [`LINES_A_SECOND`] in a second, the others counted.
#[derive(Default)]
struct Limit {
    second: u64,
    said: u32,
    skipped: u32,
}

impl Limit {
    /// Whether a line may be said in `second`; if so, how many were left
    /// out since the last one said.
    fn allow(&mut self, second: u64, most: u32) -> Option<u32> {
        if second != self.second {
            (self.second, self.said) = (second, 0);
        }
        if self.said < most {
            self.said += 1;
            Some(std::mem::take(&mut self.skipped))
        } else {
            self.skipped += 1;
            None
        }
    }
}

/// What the frame before left: when it was presented, and the counters
/// then.
struct Last {
    /// The first frame counted, and the cycle counter then: what cycles
    /// are turned into time by.
    first: (Instant, u64),
    at: Instant,
    thread_cycles: u64,
    process_cycles: u64,
    faults: u32,
    drawn: u64,
    /// The adapter's paging counters ([`paging`]).
    paging: Option<[u64; 3]>,
    limit: Limit,
}

static LAST: Mutex<Option<Last>> = Mutex::new(None);

/// A slow frame's figures ([`line`]). Times are nanoseconds unless named.
struct Frame {
    frame: u64,
    ms: f64,
    threshold: u32,
    draws: u64,
    /// The title's present call up to the swap chain present's return,
    /// and the presenting thread's processor time in it.
    present_ms: f64,
    present_cpu_ms: f64,
    /// The presenting thread's processor time in the whole frame, and the
    /// whole process's.
    thread_cpu_ms: f64,
    process_cpu_ms: f64,
    spans: [u64; SPANS],
    waits: [[u64; WAITS]; 2],
    calls: [[u64; 3]; CALLS],
    presenter_calls: u64,
    faults: u32,
    skipped: u32,
    /// Submit stages, the layer's host calls, submissions and the longest.
    stages: [u64; STAGES],
    host: u64,
    submits: [u64; 2],
    /// What was made ([`Made`]: calls, nanoseconds, bytes), the longest.
    made: [[u64; 3]; MADES],
    made_max: u64,
    /// The longest's key and site ([`max_at`]).
    made_max_at: String,
    exec_faults: u64,
    /// The card's memory at the frame's end (`Host::video_memory`).
    vram: Option<[u64; 4]>,
    /// The adapter's paging in the frame ([`paging`]'s difference).
    paging: Option<[u64; 3]>,
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

/// The line of a slow frame: `slow frame:` and `key=value` fields,
/// milliseconds with one decimal.
fn line(f: &Frame) -> String {
    use std::fmt::Write;
    let mut s = format!(
        "slow frame: n={} ms={:.1} min={} draws={} present={:.1} present_cpu={:.1}",
        f.frame, f.ms, f.threshold, f.draws, f.present_ms, f.present_cpu_ms
    );
    // What of the present no span has: the title's planes read, the
    // frame's bookkeeping in `crate::queue`.
    let meter = Span::Meter as usize;
    let spanned: u64 = f.spans.iter().enumerate().filter(|&(i, _)| i != meter).map(|(_, &ns)| ns).sum();
    let _ = write!(s, " other={:.1}", (f.present_ms - ms(spanned)).max(0.0));
    for (key, &ns) in SPAN_KEYS.iter().zip(&f.spans) {
        let _ = write!(s, " {key}={:.1}", ms(ns));
    }
    // Outside the layer on the presenting thread: the title's own code
    // and waits.
    let inside = f.present_ms + ms(f.spans[meter]) + ms(f.presenter_calls);
    let _ = write!(
        s,
        " | p_cpu={:.1} proc_cpu={:.1} p_calls={:.1} outside={:.1} |",
        f.thread_cpu_ms,
        f.process_cpu_ms,
        ms(f.presenter_calls),
        (f.ms - inside).max(0.0)
    );
    for (row, prefix) in ["p", "o"].iter().enumerate() {
        for (key, &ns) in WAIT_KEYS.iter().zip(&f.waits[row]) {
            let _ = write!(s, " {prefix}_{key}={:.1}", ms(ns));
        }
        s.push_str(" |");
    }
    for (i, (key, &[n, ns, longest])) in CALL_KEYS.iter().zip(&f.calls).enumerate() {
        if i == Call::Present as usize {
            continue;
        }
        let _ = write!(s, " {key}={:.1} {key}_n={n} {key}_max={:.1}", ms(ns), ms(longest));
    }
    let _ = write!(s, " | faults={} skipped={}", f.faults, f.skipped);
    // The probe of `exec`: where the submissions went, what was made, the
    // faults inside `exec`, the card's memory and the adapter's paging.
    s.push_str(" |");
    for (key, &ns) in STAGE_KEYS.iter().zip(&f.stages) {
        let _ = write!(s, " z_{key}={:.1}", ms(ns));
    }
    let _ = write!(s, " z_host={:.1} z_n={} z_max={:.1} |", ms(f.host), f.submits[0], ms(f.submits[1]));
    for (key, &[n, ns, bytes]) in MADE_KEYS.iter().zip(&f.made) {
        let _ = write!(s, " mk_{key}_n={n} mk_{key}_ms={:.1} mk_{key}_mb={}", ms(ns), bytes >> 20);
    }
    let _ = write!(s, " mk_max={:.1} mk_max_at={} | exec_faults={}", ms(f.made_max), f.made_max_at, f.exec_faults);
    let [budget, used, _, shared] = f.vram.unwrap_or_default();
    let _ = write!(s, " vram_used={} vram_budget={} shared_used={}", used >> 20, budget >> 20, shared >> 20);
    let [evicted, out, into] = f.paging.unwrap_or_default();
    let _ = write!(s, " vm_evict_mb={} vm_out_mb={} vm_in_mb={}", evicted >> 20, out >> 20, into >> 20);
    s
}

/// A frame was presented at `now` on this thread: takes the sums since the
/// frame before, and says the frame if it was slow.
pub(crate) fn presented(now: Instant) {
    if !on() {
        return;
    }
    let spans = SPAN_NS.each_ref().map(|c| c.swap(0, Relaxed));
    let waits = WAIT_NS.each_ref().map(|row| row.each_ref().map(|c| c.swap(0, Relaxed)));
    let calls = CALL_NS.each_ref().map(|sum| sum.each_ref().map(|c| c.swap(0, Relaxed)));
    let presenter_calls = PRESENTER_CALL_NS.swap(0, Relaxed);
    let stages = STAGE_NS.each_ref().map(|c| c.swap(0, Relaxed));
    let host = HOST_NS.swap(0, Relaxed);
    let submits = SUBMITS.each_ref().map(|c| c.swap(0, Relaxed));
    let made = MADE_SUM.each_ref().map(|sum| sum.each_ref().map(|c| c.swap(0, Relaxed)));
    let made_max = MADE_MAX.swap(0, Relaxed);
    let made_max_at = max_at(MADE_MAX_AT.lock().unwrap_or_else(|e| e.into_inner()).take());
    let exec_faults = EXEC_FAULTS.swap(0, Relaxed);
    let (thread_cycles, process_cycles, faults, drawn, paging) =
        (thread_cycles(), process_cycles(), page_faults(), crate::draw::drawn(), paging());
    let begun = BEGUN.try_with(Cell::take).ok().flatten();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(before) = last.as_mut() else {
        *last = Some(Last {
            first: (now, cycles_now()),
            at: now,
            thread_cycles,
            process_cycles,
            faults,
            drawn,
            paging,
            limit: Limit::default(),
        });
        return;
    };
    let took = now.saturating_duration_since(before.at);
    let since = (before.thread_cycles, before.process_cycles, before.faults, before.drawn);
    let paged = match (before.paging, paging) {
        (Some(then), Some(now)) => Some(std::array::from_fn(|i| now[i].saturating_sub(then[i]))),
        _ => None,
    };
    (before.at, before.thread_cycles, before.process_cycles, before.faults, before.drawn, before.paging) =
        (now, thread_cycles, process_cycles, faults, drawn, paging);
    if took < Duration::from_millis(u64::from(threshold_ms())) {
        return;
    }
    let run = now.saturating_duration_since(before.first.0);
    let Some(skipped) = before.limit.allow(run.as_secs(), LINES_A_SECOND) else {
        return;
    };
    // Cycles in a millisecond, by the counter since the first frame.
    let rate = cycles_now().saturating_sub(before.first.1) as f64 / (run.as_secs_f64() * 1e3).max(1.0);
    let cpu = |cycles: u64, then: u64| cycles.saturating_sub(then) as f64 / rate.max(1.0);
    let (present_ms, present_cpu_ms) = begun.map_or((0.0, 0.0), |(at, cycles)| {
        (now.saturating_duration_since(at).as_secs_f64() * 1e3, cpu(thread_cycles, cycles))
    });
    let said = line(&Frame {
        frame: crate::frame::current(),
        ms: took.as_secs_f64() * 1e3,
        threshold: threshold_ms(),
        draws: drawn.saturating_sub(since.3),
        present_ms,
        present_cpu_ms,
        thread_cpu_ms: cpu(thread_cycles, since.0),
        process_cpu_ms: cpu(process_cycles, since.1),
        spans,
        waits,
        calls,
        presenter_calls,
        faults: faults.wrapping_sub(since.2),
        skipped,
        stages,
        host,
        submits,
        made,
        made_max,
        made_max_at,
        exec_faults,
        vram: crate::host::host_if_initialized().and_then(|h| h.video_memory()),
        paging: paged,
    });
    drop(last);
    tracing::info!("{said}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ms_is_off_unless_a_number() {
        assert_eq!(parse_ms(None), 0);
        assert_eq!(parse_ms(Some("")), 0);
        assert_eq!(parse_ms(Some("60")), 60);
        assert_eq!(parse_ms(Some(" 60 ")), 60);
        assert_eq!(parse_ms(Some("0 ")), 0);
        assert_eq!(parse_ms(Some("-5")), 0);
        assert_eq!(parse_ms(Some("slow")), 0);
    }

    #[test]
    fn only_real_waits_are_timed_and_each_has_its_key() {
        assert_eq!(wait_index(Doing::Nothing), None);
        assert_eq!(wait_index(Doing::Idle), None);
        let key = |what| WAIT_KEYS[wait_index(what).unwrap()];
        assert_eq!(key(Doing::GuardsLock), "guards");
        assert_eq!(key(Doing::JournalLock), "journal");
        assert_eq!(key(Doing::ReadingWait), "read");
        assert_eq!(key(Doing::ChangeWait), "change");
        assert_eq!(key(Doing::Handler), "handler");
        assert_eq!(key(Doing::CardWait), "card");
        assert_eq!(key(Doing::LineWait), "line");
        assert_eq!(key(Doing::WideWait), "wide");
        assert_eq!(key(Doing::PipelineWait), "pipewait");
        assert_eq!(key(Doing::PipelineMake), "pipemake");
    }

    #[test]
    fn call_keys_follow_the_calls() {
        assert_eq!(CALL_KEYS[Call::Execute as usize], "exec");
        assert_eq!(CALL_KEYS[Call::Signal as usize], "signal");
        assert_eq!(CALL_KEYS[Call::Wait as usize], "qwait");
        assert_eq!(CALL_KEYS[Call::Present as usize], "present");
        assert_eq!(CALL_KEYS[Call::EventPoll as usize], "evpoll");
        assert_eq!(CALL_KEYS[Call::EventWait as usize], "evwait");
        assert_eq!(SPAN_KEYS[Span::Held as usize], "held");
        assert_eq!(SPAN_KEYS[Span::Swap as usize], "swap");
        assert_eq!(SPAN_KEYS[Span::Meter as usize], "meter");
    }

    #[test]
    fn stage_keys_follow_the_submissions_places() {
        use crate::submitzones::Place;
        let key = |place: Place| STAGE_KEYS[place as usize];
        assert_eq!(key(Place::Lock), "lock");
        assert_eq!(key(Place::AskOnce), "ask");
        assert_eq!(key(Place::Steps), "steps");
        assert_eq!(key(Place::Flush), "flush");
        assert_eq!(key(Place::TextureSend), "texsend");
        assert_eq!(key(Place::SmallSend), "smallsend");
        assert_eq!(key(Place::Sparse), "sparse");
        assert_eq!(key(Place::CardBefore), "cardbefore");
        assert_eq!(key(Place::Execute), "execute");
        assert_eq!(key(Place::Sync), "sync");
        // The places after the submission's are not stages of it.
        assert_eq!(Place::Queue as usize, STAGES);
        assert_eq!(MADE_KEYS[Made::Texture as usize], "tex");
        assert_eq!(MADE_KEYS[Made::TextureInSubmission as usize], "texsub");
        assert_eq!(MADE_KEYS[Made::TextureReused as usize], "texreuse");
        assert_eq!(MADE_KEYS[Made::DrainRead as usize], "texdrain");
    }

    #[test]
    fn the_limit_says_so_many_a_second_and_counts_the_rest() {
        let mut limit = Limit::default();
        for _ in 0..3 {
            assert_eq!(limit.allow(7, 3), Some(0));
        }
        assert_eq!(limit.allow(7, 3), None);
        assert_eq!(limit.allow(7, 3), None);
        // The next second's first line says what was left out, once.
        assert_eq!(limit.allow(8, 3), Some(2));
        assert_eq!(limit.allow(8, 3), Some(0));
    }

    #[test]
    fn the_line_has_every_field_once_with_one_decimal() {
        let mut spans = [0; SPANS];
        spans[Span::Held as usize] = 100_000;
        spans[Span::Copy as usize] = 300_000;
        spans[Span::Send as usize] = 400_000;
        spans[Span::Swap as usize] = 126_600_000;
        spans[Span::Meter as usize] = 200_000;
        let mut waits = [[0; WAITS]; 2];
        waits[1][wait_index(Doing::CardWait).unwrap()] = 40_200_000;
        waits[0][wait_index(Doing::LineWait).unwrap()] = 250_000;
        let mut calls = [[0; 3]; CALLS];
        calls[Call::Execute as usize] = [4, 12_000_000, 9_100_000];
        calls[Call::Present as usize] = [9, 9, 9];
        let said = line(&Frame {
            frame: 81234,
            ms: 128.74,
            threshold: 60,
            draws: 6102,
            present_ms: 127.8,
            present_cpu_ms: 2.14,
            thread_cpu_ms: 2.9,
            process_cpu_ms: 310.25,
            spans,
            waits,
            calls,
            presenter_calls: 300_000,
            faults: 3,
            skipped: 2,
            stages: {
                let mut stages = [0; STAGES];
                stages[crate::submitzones::Place::Steps as usize] = 1_100_000_000;
                stages[crate::submitzones::Place::Execute as usize] = 2_000_000;
                stages
            },
            host: 2_500_000,
            submits: [3, 1_103_000_000],
            made: {
                let mut made = [[0; 3]; MADES];
                made[Made::PcHeap as usize] = [1, 40_000_000, 128 << 20];
                made[Made::Map as usize] = [5, 100_000, 0];
                made[Made::TextureInSubmission as usize] = [700, 21_000_000, 0];
                made[Made::TextureReused as usize] = [1800, 900_000, 90 << 20];
                made
            },
            made_max: 40_000_000,
            made_max_at: max_at(Some((Made::PcHeap, std::panic::Location::caller()))),
            exec_faults: 576_975,
            vram: Some([13_769 << 20, 13_594 << 20, 16_000 << 20, 1_137 << 20]),
            paging: None,
        });
        assert!(said.starts_with(
            "slow frame: n=81234 ms=128.7 min=60 draws=6102 present=127.8 present_cpu=2.1 other=0.4 held=0.1 pre=0.0 \
             lock=0.0 remake=0.0 fg=0.0 copy=0.3 send=0.4 save=0.0 slfg=0.0 swap=126.6 meter=0.2 | p_cpu=2.9 \
             proc_cpu=310.2 p_calls=0.3 outside=0.4 | p_guards=0.0 "
        ), "{said}");
        assert!(said.contains(" p_line=0.2 ") || said.contains(" p_line=0.3 "), "{said}");
        assert!(said.contains(" o_card=40.2 "), "{said}");
        assert!(said.contains(" | exec=12.0 exec_n=4 exec_max=9.1 signal=0.0 signal_n=0 signal_max=0.0 "), "{said}");
        assert!(said.contains(" evwait=0.0 evwait_n=0 evwait_max=0.0 | faults=3 skipped=2 | z_lock=0.0 "), "{said}");
        assert!(said.contains(" z_steps=1100.0 "), "{said}");
        assert!(said.contains(" z_sparse=0.0 z_cardbefore=0.0 z_execute=2.0 "), "{said}");
        assert!(said.contains(" z_sync=0.0 z_host=2.5 z_n=3 z_max=1103.0 | mk_heap_n=0 "), "{said}");
        assert!(said.contains(" mk_pcheap_n=1 mk_pcheap_ms=40.0 mk_pcheap_mb=128 "), "{said}");
        assert!(said.contains(" mk_map_n=5 mk_map_ms=0.1 mk_map_mb=0 "), "{said}");
        assert!(said.contains(" mk_texsub_n=700 mk_texsub_ms=21.0 mk_texsub_mb=0 "), "{said}");
        assert!(said.contains(" mk_texreuse_n=1800 mk_texreuse_ms=0.9 mk_texreuse_mb=90 "), "{said}");
        assert!(said.contains(" mk_texdrain_n=0 mk_texdrain_ms=0.0 mk_texdrain_mb=0 mk_heapwait_n=0 "), "{said}");
        assert!(said.contains(" mk_heapwait_mb=0 mk_zero_n=0 mk_zero_ms=0.0 mk_zero_mb=0 mk_texalloc_n=0 mk_texalloc_ms=0.0 mk_texalloc_mb=0 mk_max="), "{said}");
        // The longest creation's key and the file and line it was asked at.
        assert!(said.contains(" mk_max=40.0 mk_max_at=pcheap@slowframe.rs:"), "{said}");
        assert!(said.ends_with(
            " | exec_faults=576975 vram_used=13594 vram_budget=13769 shared_used=1137 \
             vm_evict_mb=0 vm_out_mb=0 vm_in_mb=0"
        ), "{said}");
        assert_eq!(max_at(None), "-");
        assert!(!said.contains("present_n="), "{said}");
        assert!(!said.contains('\n'));
        // Each key once: a tally reads a field by its name.
        let mut keys: Vec<&str> = said.split(' ').filter_map(|field| field.split_once('=').map(|(key, _)| key)).collect();
        let fields = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), fields);
    }
}
