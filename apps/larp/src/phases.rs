//! The title's render-phase tasks: timed (`LARP_PHASE_TIMES=1`), and taken
//! by the recording threads longest first (`LARP_PHASE_ORDER=longest`, or
//! `check`). Both off unless asked for, and then nothing here is placed.
//!
//! `frame_run_render_phases` walks the frame's phases on the render thread.
//! A parallel phase becomes a task: a record (128 of them, numbered from 0
//! again after each wait) that is filled and pushed to a ring of 128
//! pointers under a lock. The recording threads pop from the ring first in,
//! first out, and each runs the task it took from start to end: one task is
//! one command list of the title's. At a phase that must run alone the
//! render thread pushes a null pointer for each recording thread (a thread
//! that pops one stands by), waits for the tasks in the order it made them,
//! and for every thread to stand by, before it goes on. So the ring never
//! holds tasks of two such batches, and null pointers lie behind every task.
//!
//! Timed: a task's kind (the function that records its phase, and the
//! phase's class) and the time it is made are kept by the record's number
//! at the call that fills the record; the call that runs a task is ours,
//! with the clock read before and after. Every five seconds the log says
//! what a run of the phases took, by batch and by kind, where the longest
//! task stood, and what the batches would have taken with the tasks taken
//! first in, first out and longest first by as many threads ([`replay`]).
//!
//! Longest first: where a recording thread steps the ring's index, under
//! the title's lock, the queued task whose kind has run longest so far is
//! moved to the queue's front, the ones it passes each one place back
//! ([`bring_longest`]); then the index is stepped as the title does and the
//! title's own code takes that pointer. Only tasks ahead of the first null
//! pointer are looked at, so the null pointers stay behind every task. What
//! does not change: which tasks run and that each runs once, on one thread;
//! the order the render thread waits for them and the order their lists are
//! submitted in (both by record); a record's fields, its page budget among
//! them (set when it is made, by its number). What changes is which task
//! starts first, which differs from frame to frame as it is.
//!
//! One thing the title needs of the order, and the pop keeps ([`may_pass`]):
//! the first task not yet done, by record, is being run whenever a thread
//! is there to run it. A task that is out of command-buffer pages (its
//! budget and the spare ones) waits, in the title's page call, until the
//! render thread waits for it: only then may its list be sent in part and
//! its pages come back. First in, first out that task is always one already
//! taken. Were every recording thread to take a later task and each run out
//! of pages, the one the render thread waits for would stay queued with no
//! thread left to take it, and the frame would stand still (the title's
//! watchdog then ends the run, at title+0x23cf683). So a pop takes a task
//! from behind the queue's first only while a task made before that first
//! one is still with a thread; otherwise it takes the first.

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use larp_game::subrender::PhaseQueue;

/// The ring's pointers, and the tasks' records.
const RING: usize = 128;
/// The kinds told apart; every one after them is the last.
const KINDS: usize = 128;
/// How often the log says the times.
const EVERY_S: u64 = 5;

/// A kind's learned run time (microseconds, 0 while unknown) after a run of
/// `run` microseconds: the first run, then an eighth of the way to each.
fn learned(old: u32, run: u32) -> u32 {
    if old == 0 {
        return run.max(1);
    }
    (i64::from(old) + (i64::from(run) - i64::from(old)) / 8).max(1) as u32
}

/// Which of the queued tasks to take: the first of those with the highest
/// cost, in the queue's order. The first one while no cost is known.
fn longest(costs: impl Iterator<Item = u32>) -> usize {
    let mut best = (0, 0);
    for (place, cost) in costs.enumerate() {
        if cost > best.1 {
            best = (place, cost);
        }
    }
    best.0
}

/// The ring's element `place` places behind the one popped last.
fn slot(popped: usize, place: usize) -> usize {
    (popped + 1 + place) % RING
}

/// Moves the task to take ([`longest`] by `cost`) to the front of the
/// ring's queue (`queued` pointers behind index `popped`) and the tasks it
/// passes one place back each. Only the tasks ahead of the first null
/// pointer are looked at. Says the place it was at and how many were looked
/// at.
fn bring_longest(ring: &mut [usize], popped: usize, queued: usize, cost: impl Fn(usize) -> u32) -> (usize, usize) {
    let ahead = (0..queued.min(RING)).take_while(|&place| ring[slot(popped, place)] != 0).count();
    let place = longest((0..ahead).map(|place| cost(ring[slot(popped, place)])));
    if place > 0 {
        let task = ring[slot(popped, place)];
        for passed in (0..place).rev() {
            ring[slot(popped, passed + 1)] = ring[slot(popped, passed)];
        }
        ring[slot(popped, 0)] = task;
    }
    (place, ahead)
}

/// Whether a pop may take a task from behind the queue's first, the task of
/// record `first`: only while a task of an earlier record is with a thread
/// (`taken`). Then the first task not yet done is not this one and is being
/// run. With none, this is the task the render thread waits for first, and
/// it must not be left queued (the module's text says why).
fn may_pass(first: Option<usize>, taken: impl Fn(usize) -> bool) -> bool {
    first.is_some_and(|first| (0..first.min(RING)).any(taken))
}

/// Whether the ring `after` [`bring_longest`] is `before` with the task at
/// `place` moved to the front and nothing else changed, the queue was not
/// empty, every pointer ahead of the first null one is a task (`is_task`)
/// and none behind it is.
fn sound(
    before: &[usize],
    after: &[usize],
    popped: usize,
    queued: usize,
    place: usize,
    ahead: usize,
    is_task: impl Fn(usize) -> bool,
) -> bool {
    if queued == 0 || queued > RING || place >= ahead.max(1) || ahead > queued {
        return false;
    }
    let mut expected = before.to_vec();
    for passed in 0..place {
        expected[slot(popped, passed + 1)] = before[slot(popped, passed)];
    }
    expected[slot(popped, 0)] = before[slot(popped, place)];
    expected == after
        && (0..ahead).all(|at| is_task(before[slot(popped, at)]))
        && (ahead..queued).all(|at| before[slot(popped, at)] == 0)
}

/// What a batch of tasks, each (pushed at, runs for) in one unit of time,
/// takes from its first push to its last end when `workers` threads take
/// them as they come free: the one pushed first (`longest_first` false), or
/// the longest of those pushed by then, as the pop takes it: only while a
/// task pushed before the first one queued is still run ([`may_pass`]).
fn replay(tasks: &[(u64, u64)], workers: usize, longest_first: bool) -> u64 {
    let mut left = tasks.to_vec();
    left.sort_by_key(|task| task.0);
    let mut left: Vec<(usize, u64, u64)> = left.into_iter().enumerate().map(|(number, (pushed, run))| (number, pushed, run)).collect();
    let Some(&(_, first, _)) = left.first() else { return 0 };
    let mut free = vec![first; workers.max(1)];
    // The task each thread took last, by its number in the order pushed.
    let mut runs = vec![usize::MAX; free.len()];
    let mut end = first;
    while !left.is_empty() {
        let worker = (0..free.len()).min_by_key(|&worker| free[worker]).unwrap_or(0);
        let now = free[worker].max(left[0].1);
        let pushed = left.iter().take_while(|task| task.1 <= now).count();
        let pass = longest_first && may_pass(Some(left[0].0), |number| (0..free.len()).any(|other| other != worker && free[other] > now && runs[other] == number));
        let take = if pass { longest(left[..pushed].iter().map(|task| task.2.min(u64::from(u32::MAX) - 1) as u32 + 1)) } else { 0 };
        let (number, _, run) = left.remove(take);
        free[worker] = now + run;
        runs[worker] = number;
        end = end.max(now + run);
    }
    end - first
}

/// The kinds of task seen: each one's key and its learned run time; and
/// our names for the classes.
struct Kinds {
    keys: [AtomicU64; KINDS],
    us: [AtomicU32; KINDS],
    classes: OnceLock<&'static [(u32, &'static str)]>,
}

impl Kinds {
    const fn new() -> Self {
        Self { keys: [const { AtomicU64::new(0) }; KINDS], us: [const { AtomicU32::new(0) }; KINDS], classes: OnceLock::new() }
    }

    /// The number of the kind with this function (its offset in the image)
    /// and class, in the order they are first seen.
    fn of(&self, function: usize, class: u32) -> u8 {
        let key = (function as u64 & 0xFFFF_FFFF_FFFF) | u64::from(class & 0x7FFF) << 48 | 1 << 63;
        for kind in 0..KINDS - 1 {
            match self.keys[kind].compare_exchange(0, key, Relaxed, Relaxed) {
                Ok(_) => return kind as u8,
                Err(found) if found == key => return kind as u8,
                Err(_) => {}
            }
        }
        (KINDS - 1) as u8
    }

    fn learn(&self, kind: u8, run_us: u32) {
        let us = &self.us[kind as usize % KINDS];
        us.store(learned(us.load(Relaxed), run_us), Relaxed);
    }

    fn cost(&self, kind: u8) -> u32 {
        self.us[kind as usize % KINDS].load(Relaxed)
    }

    fn name(&self, kind: u8) -> String {
        match self.keys[kind as usize % KINDS].load(Relaxed) {
            0 => "the other kinds".to_owned(),
            key => {
                let class = (key >> 48 & 0x7FFF) as u32;
                let named = self.classes.get().and_then(|names| names.iter().find(|name| name.0 == class));
                format!("fn+{:#x}/c{class}{}", key & 0xFFFF_FFFF_FFFF, named.map_or(String::new(), |name| format!(" {}", name.1)))
            }
        }
    }
}

/// A task that ran: its kind, the batch it was made in (counted from the
/// start), the thread that ran it and when it was made, begun and done
/// (nanoseconds).
#[derive(Debug, Clone, Copy)]
struct Span {
    kind: u8,
    batch: u32,
    thread: u8,
    pushed: u64,
    started: u64,
    ended: u64,
}

/// A batch of one run of the phases: its tasks, from its first push to its
/// last end, their run times together, the longest, and [`replay`]ed first
/// in first out and longest first.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Batch {
    tasks: u64,
    wall: u64,
    run: u64,
    longest: u64,
    fifo: u64,
    lpt: u64,
}

/// The task of a run that ran longest: when it was pushed and started
/// (from the first push of the run) and ended (before the last end of the
/// run), and whether it was the last to end.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Longest {
    kind: u8,
    run: u64,
    pushed: u64,
    started: u64,
    before_end: u64,
    last: bool,
}

/// One run of the phases: from the first push to the last end.
#[derive(Debug, PartialEq)]
struct Run {
    burst: u64,
    batches: Vec<Batch>,
    longest: Longest,
}

/// What `spans`, the tasks of one run of the phases, say of it.
fn run_of(spans: &[Span], workers: usize) -> Option<Run> {
    let first = spans.iter().map(|span| span.pushed).min()?;
    let end = spans.iter().map(|span| span.ended).max()?;
    let long = spans.iter().max_by_key(|span| span.ended.saturating_sub(span.started))?;
    let mut numbers: Vec<u32> = spans.iter().map(|span| span.batch).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let batches = numbers
        .iter()
        .map(|&number| {
            let of: Vec<&Span> = spans.iter().filter(|span| span.batch == number).collect();
            let tasks: Vec<(u64, u64)> = of.iter().map(|span| (span.pushed, span.ended.saturating_sub(span.started))).collect();
            let pushed = tasks.iter().map(|task| task.0).min().unwrap_or(0);
            Batch {
                tasks: tasks.len() as u64,
                wall: of.iter().map(|span| span.ended).max().unwrap_or(0).saturating_sub(pushed),
                run: tasks.iter().map(|task| task.1).sum(),
                longest: tasks.iter().map(|task| task.1).max().unwrap_or(0),
                fifo: replay(&tasks, workers, false),
                lpt: replay(&tasks, workers, true),
            }
        })
        .collect();
    Some(Run {
        burst: end - first,
        batches,
        longest: Longest {
            kind: long.kind,
            run: long.ended.saturating_sub(long.started),
            pushed: long.pushed - first,
            started: long.started.saturating_sub(first),
            before_end: end - long.ended,
            last: long.ended == end,
        },
    })
}

/// A kind's tasks over the runs said together: how many, their run times
/// (and the longest), the time each stood queued, and the threads that ran
/// the kind in a run.
#[derive(Default, Clone, Copy)]
struct KindSum {
    tasks: u64,
    run: u64,
    run_max: u64,
    queued: u64,
    threads: u64,
}

/// The runs in which a kind's task was the longest.
#[derive(Default, Clone, Copy)]
struct LongestSum {
    runs: u64,
    run: u64,
    run_max: u64,
    pushed: u64,
    started: u64,
    before_end: u64,
    last: u64,
}

/// The runs of the phases since the log last said them.
#[derive(Default)]
struct Window {
    since: Option<Instant>,
    runs: u64,
    empty: u64,
    phases: u64,
    burst: u64,
    unfinished: u64,
    late: u64,
    workers: usize,
    /// By the batch's number in its run: the runs that had it, and its sums.
    batches: Vec<(u64, Batch)>,
    kinds: HashMap<u8, KindSum>,
    longest: HashMap<u8, LongestSum>,
}

fn ms(ns: u64, of: u64) -> f64 {
    ns as f64 / 1e6 / of.max(1) as f64
}

impl Window {
    /// A run of the phases that took `phases` nanoseconds on the render
    /// thread, with `spans` its tasks that are done (`unfinished` are not;
    /// `late` came from an earlier run).
    fn add(&mut self, spans: &[Span], phases: u64, workers: usize, unfinished: u64, late: u64) {
        self.late += late;
        let Some(run) = run_of(spans, workers) else {
            self.empty += 1;
            return;
        };
        self.runs += 1;
        self.phases += phases;
        self.burst += run.burst;
        self.unfinished += unfinished;
        self.workers = workers;
        for (number, batch) in run.batches.iter().enumerate() {
            if self.batches.len() <= number {
                self.batches.push(Default::default());
            }
            let (runs, sum) = &mut self.batches[number];
            *runs += 1;
            sum.tasks += batch.tasks;
            sum.wall += batch.wall;
            sum.run += batch.run;
            sum.longest += batch.longest;
            sum.fifo += batch.fifo;
            sum.lpt += batch.lpt;
        }
        let mut threads: HashMap<u8, u64> = HashMap::new();
        for span in spans {
            let sum = self.kinds.entry(span.kind).or_default();
            let ran = span.ended.saturating_sub(span.started);
            sum.tasks += 1;
            sum.run += ran;
            sum.run_max = sum.run_max.max(ran);
            sum.queued += span.started.saturating_sub(span.pushed);
            *threads.entry(span.kind).or_default() |= 1 << (span.thread % 64);
        }
        for (kind, mask) in threads {
            self.kinds.entry(kind).or_default().threads += u64::from(mask.count_ones());
        }
        let long = self.longest.entry(run.longest.kind).or_default();
        long.runs += 1;
        long.run += run.longest.run;
        long.run_max = long.run_max.max(run.longest.run);
        long.pushed += run.longest.pushed;
        long.started += run.longest.started;
        long.before_end += run.longest.before_end;
        long.last += u64::from(run.longest.last);
    }

    /// The lines the log gets for these runs over `seconds`.
    fn lines(&self, seconds: f64, kinds: &Kinds) -> Vec<String> {
        let runs = self.runs;
        if runs == 0 {
            return vec![format!("phase times: no run of the phases with tasks in {seconds:.1} s ({} without)", self.empty)];
        }
        let sum = |of: fn(&Batch) -> u64| self.batches.iter().map(|(_, batch)| of(batch)).sum::<u64>();
        let (walls, fifo, lpt) = (sum(|b| b.wall), sum(|b| b.fifo), sum(|b| b.lpt));
        let mut lines = vec![format!(
            "phase times: {runs} runs in {seconds:.1} s ({} more without tasks): phases {:.2} ms, burst {:.2} ms (first push to last end), \
             {:.1} tasks in {:.1} batches, run {:.2} ms; the batches' walls {:.2} ms, replayed with {} threads first in first out {:.2} ms, \
             longest first {:.2} ms: LPT wall {:.2} ms, LPT gain {:.2} ms; {:.2} tasks not done at the phases' end, {} late",
            self.empty,
            ms(self.phases, runs),
            ms(self.burst, runs),
            sum(|b| b.tasks) as f64 / runs as f64,
            self.batches.iter().map(|(had, _)| had).sum::<u64>() as f64 / runs as f64,
            ms(sum(|b| b.run), runs),
            ms(walls, runs),
            self.workers,
            ms(fifo, runs),
            ms(lpt, runs),
            ms((self.burst + lpt).saturating_sub(walls), runs),
            ms(walls.saturating_sub(lpt), runs),
            self.unfinished as f64 / runs as f64,
            self.late,
        )];
        if let Some((&kind, long)) = self.longest.iter().max_by_key(|(_, long)| long.runs) {
            lines.push(format!(
                "phase times: the longest task is {} in {:.0}% of the runs: {:.2} ms (max {:.2}), pushed {:.2} ms into the burst, started {:.2} \
                 (queued {:.2}), ended {:.2} ms before the burst's end, the last to end in {:.0}%; learned {:.2} ms",
                kinds.name(kind),
                100.0 * long.runs as f64 / runs as f64,
                ms(long.run, long.runs),
                ms(long.run_max, 1),
                ms(long.pushed, long.runs),
                ms(long.started, long.runs),
                ms(long.started.saturating_sub(long.pushed), long.runs),
                ms(long.before_end, long.runs),
                100.0 * long.last as f64 / long.runs as f64,
                f64::from(kinds.cost(kind)) / 1e3,
            ));
        }
        for (number, (had, batch)) in self.batches.iter().enumerate().take(8) {
            lines.push(format!(
                "phase times: batch {} (in {:.0}% of the runs): {:.1} tasks, wall {:.2} ms, run {:.2} ms, longest {:.2} ms, replayed first in \
                 first out {:.2} ms, longest first {:.2} ms",
                number + 1,
                100.0 * *had as f64 / runs as f64,
                batch.tasks as f64 / *had as f64,
                ms(batch.wall, *had),
                ms(batch.run, *had),
                ms(batch.longest, *had),
                ms(batch.fifo, *had),
                ms(batch.lpt, *had),
            ));
        }
        let mut by_run: Vec<(&u8, &KindSum)> = self.kinds.iter().collect();
        by_run.sort_by_key(|(kind, sum)| (std::cmp::Reverse(sum.run), **kind));
        let said: Vec<String> = by_run
            .iter()
            .take(12)
            .map(|(kind, sum)| {
                format!(
                    "{} x{:.1} {:.2} ms (max {:.2}) queued {:.2} on {:.1} threads",
                    kinds.name(**kind),
                    sum.tasks as f64 / runs as f64,
                    ms(sum.run, sum.tasks),
                    ms(sum.run_max, 1),
                    ms(sum.queued, sum.tasks),
                    sum.threads as f64 / runs as f64,
                )
            })
            .collect();
        let rest: u64 = by_run.iter().skip(12).map(|(_, sum)| sum.run).sum();
        lines.push(format!(
            "phase times: kinds by run time a run (tasks, each one's mean): {}; {} more kinds {:.2} ms",
            said.join("; "),
            by_run.len().saturating_sub(12),
            ms(rest, runs)
        ));
        lines
    }
}

/// What `LARP_PHASE_ORDER` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    Fifo,
    Longest,
    Check,
}

fn order_of(text: Option<&str>) -> Result<Order, ()> {
    match text.map(str::trim) {
        None | Some("" | "0" | "fifo") => Ok(Order::Fifo),
        Some("longest") => Ok(Order::Longest),
        Some("check") => Ok(Order::Check),
        Some(_) => Err(()),
    }
}

struct Live {
    queue: &'static PhaseQueue,
    base: usize,
    /// Whether the tasks' times are kept for the log.
    times: bool,
    check: bool,
}

impl Live {
    /// The number of the record at `task`, if it is one.
    fn record(&self, task: usize) -> Option<usize> {
        let from = task.checked_sub(self.base + self.queue.records)?;
        (from % self.queue.record == 0 && from / self.queue.record < RING).then_some(from / self.queue.record)
    }
}

static LIVE: OnceLock<Live> = OnceLock::new();
/// Whether runs of the phases are timed ([`run`]).
static ON: AtomicBool = AtomicBool::new(false);
/// Whether the pop is ours.
static ORDERED: AtomicBool = AtomicBool::new(false);
static KIND: Kinds = Kinds::new();
/// By the record's number: its task's kind, batch and the time it was made.
static RECORD_KIND: [AtomicU8; RING] = [const { AtomicU8::new(0) }; RING];
static RECORD_BATCH: [AtomicU32; RING] = [const { AtomicU32::new(0) }; RING];
static RECORD_PUSHED: [AtomicU64; RING] = [const { AtomicU64::new(0) }; RING];
/// By the record's number: whether a recording thread has its task, from
/// the pop that took it (under the title's lock) to the task's end.
static RECORD_TAKEN: [AtomicBool; RING] = [const { AtomicBool::new(false) }; RING];
/// The batches made so far, and the tasks made in this run of the phases.
static BATCH: AtomicU32 = AtomicU32::new(0);
static MADE: AtomicU32 = AtomicU32::new(0);
static SPANS: Mutex<Vec<Span>> = Mutex::new(Vec::new());
static WINDOW: Mutex<Option<Window>> = Mutex::new(None);
/// The title's function that runs a task, as the recording threads call it.
static RUN_TASK: AtomicUsize = AtomicUsize::new(0);
/// `frame_run_render_phases` as it was, where the detour is this file's.
static RUN_PHASES: AtomicUsize = AtomicUsize::new(0);
/// Pops, those that took a task from behind the first, the places those
/// were at, and the checks that failed; and the last two by kind. And the
/// pops of a task that took the first because no earlier task was with a
/// thread ([`may_pass`]).
static POPS: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
static AHEAD: AtomicU64 = AtomicU64::new(0);
static PLACES: AtomicU64 = AtomicU64::new(0);
static UNSOUND: AtomicU64 = AtomicU64::new(0);
static KIND_AHEAD: [AtomicU32; KINDS] = [const { AtomicU32::new(0) }; KINDS];
static KIND_PLACES: [AtomicU32; KINDS] = [const { AtomicU32::new(0) }; KINDS];

fn now() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// This thread's number among those that ran a task.
fn thread() -> u8 {
    static NEXT: AtomicU8 = AtomicU8::new(0);
    thread_local! {
        static NUMBER: u8 = NEXT.fetch_add(1, Relaxed);
    }
    NUMBER.with(|number| *number)
}

/// After the title filled the record `record` of a task it is about to
/// push: the task's kind and the time, by the record's number.
fn made(record: usize, _: usize) {
    let Some(live) = LIVE.get() else { return };
    let Some(number) = live.record(record) else { return };
    let q = live.queue;
    // SAFETY: a record the title just filled, with the phase it read the
    // class from; a phase holds the function that records it.
    let (function, class) = unsafe {
        let phase = ((record + q.phase_at) as *const usize).read();
        (((phase + q.function_at) as *const usize).read(), ((record + q.class_at) as *const u32).read())
    };
    // The records are numbered from 0 again after each wait.
    let batch = if number == 0 { BATCH.fetch_add(1, Relaxed) + 1 } else { BATCH.load(Relaxed) };
    RECORD_KIND[number].store(KIND.of(function.wrapping_sub(live.base), class), Relaxed);
    RECORD_BATCH[number].store(batch, Relaxed);
    RECORD_PUSHED[number].store(now(), Relaxed);
    MADE.fetch_add(1, Relaxed);
}

/// In place of the title's function that runs a task, where a recording
/// thread calls it: the function, timed.
extern "system" fn run_task(task: usize, b: usize, c: usize, d: usize) -> u64 {
    // SAFETY: the function the title's call named, stored before the call
    // was aimed here.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { std::mem::transmute(RUN_TASK.load(Relaxed)) };
    let Some((live, number)) = LIVE.get().and_then(|live| Some((live, live.record(task)?))) else {
        return original(task, b, c, d);
    };
    // Before the task runs: the render thread makes the record's next task
    // only after this one is done.
    let (kind, batch, pushed) = (RECORD_KIND[number].load(Relaxed), RECORD_BATCH[number].load(Relaxed), RECORD_PUSHED[number].load(Relaxed));
    let started = now();
    let result = original(task, b, c, d);
    // Before this thread pops again: a pop that still reads the task as
    // taken is another thread's, and this one has yet to pop.
    RECORD_TAKEN[number].store(false, Relaxed);
    let ended = now();
    KIND.learn(kind, ((ended - started) / 1000).min(u64::from(u32::MAX)) as u32);
    if live.times {
        SPANS.lock().unwrap_or_else(|e| e.into_inner()).push(Span { kind, batch, thread: thread(), pushed, started, ended });
    }
    result
}

/// In place of the step of the ring's index in a recording thread's pop,
/// with the title's lock held: the longest task queued is brought to the
/// front, if the first one may be passed ([`may_pass`]), then the index is
/// stepped as the title does; its new value goes back in eax, where the
/// title's code that follows has it.
extern "C" fn pop_longest() -> u32 {
    // Set before the pop was aimed here, and never taken back.
    let Some(live) = LIVE.get() else { std::process::abort() };
    let q = live.queue;
    // SAFETY: the title's ring, its index and its count, which the lock
    // this thread holds guards.
    unsafe {
        let index = (live.base + q.popped) as *mut u32;
        let popped = index.read() as usize;
        let queued = ((live.base + q.queued) as *const i32).read().max(0) as usize;
        let ring = std::slice::from_raw_parts_mut((live.base + q.ring) as *mut usize, RING);
        let before = live.check.then(|| ring.to_vec());
        // The queue is in the records' order: pushed so, and a pop only
        // takes one out.
        let first = if queued > 0 { live.record(ring[slot(popped, 0)]) } else { None };
        let pass = may_pass(first, |number| RECORD_TAKEN[number].load(Relaxed));
        // No task costs more than the first where it may not be passed.
        let cost = |task: usize| if pass { live.record(task).map_or(0, |number| KIND.cost(RECORD_KIND[number].load(Relaxed))) } else { 0 };
        let (place, ahead) = bring_longest(ring, popped, queued, cost);
        POPS.fetch_add(1, Relaxed);
        if first.is_some() && !pass {
            HELD.fetch_add(1, Relaxed);
        }
        // The pointer the title takes next: with this thread until its end.
        if let Some(number) = live.record(ring[slot(popped, 0)]) {
            RECORD_TAKEN[number].store(true, Relaxed);
        }
        if place > 0 {
            AHEAD.fetch_add(1, Relaxed);
            PLACES.fetch_add(place as u64, Relaxed);
            if let Some(number) = live.record(ring[slot(popped, 0)]) {
                let kind = RECORD_KIND[number].load(Relaxed) as usize % KINDS;
                KIND_AHEAD[kind].fetch_add(1, Relaxed);
                KIND_PLACES[kind].fetch_add(place as u32, Relaxed);
            }
        }
        if let Some(before) = before
            && !sound(&before, ring, popped, queued, place, ahead, |task| live.record(task).is_some())
        {
            UNSOUND.fetch_add(1, Relaxed);
        }
        let next = index.read().wrapping_add(1);
        index.write(next);
        next
    }
}

/// What the pops did since this was last asked, in a line.
fn order_line() -> String {
    let (pops, ahead, places, held) = (POPS.swap(0, Relaxed), AHEAD.swap(0, Relaxed), PLACES.swap(0, Relaxed), HELD.swap(0, Relaxed));
    let mut by_kind: Vec<(u32, u32, u8)> = (0..KINDS)
        .map(|kind| (KIND_AHEAD[kind].swap(0, Relaxed), KIND_PLACES[kind].swap(0, Relaxed), kind as u8))
        .filter(|of| of.0 > 0)
        .collect();
    by_kind.sort_by_key(|of| std::cmp::Reverse(of.0));
    let said: Vec<String> = by_kind
        .iter()
        .take(6)
        .map(|&(times, places, kind)| {
            format!("{} x{times} from place {:.1} (learned {:.2} ms)", KIND.name(kind), f64::from(places) / f64::from(times) + 1.0, f64::from(KIND.cost(kind)) / 1e3)
        })
        .collect();
    format!(
        "phase order: {pops} pops, {ahead} took a task from behind the queue's first ({:.1} places behind on average), {held} took the first with no earlier task being run: {}; {} checks failed{}",
        places as f64 / ahead.max(1) as f64,
        if said.is_empty() { "none".to_owned() } else { said.join("; ") },
        UNSOUND.load(Relaxed),
        if LIVE.get().is_some_and(|live| live.check) { "" } else { " (unchecked: LARP_PHASE_ORDER=check checks every pop)" },
    )
}

/// A run of `frame_run_render_phases` (`phases`), timed if anything here is
/// placed.
pub fn run<R>(phases: impl FnOnce() -> R) -> R {
    if !ON.load(Relaxed) {
        return phases();
    }
    let from = BATCH.load(Relaxed);
    MADE.store(0, Relaxed);
    let started = now();
    let result = phases();
    let took = now() - started;
    let Some(live) = LIVE.get() else { return result };
    let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let window = window.get_or_insert_with(Default::default);
    let since = *window.since.get_or_insert_with(Instant::now);
    if live.times {
        let mut spans = std::mem::take(&mut *SPANS.lock().unwrap_or_else(|e| e.into_inner()));
        let all = spans.len();
        // A task of an earlier run that ended after its run did.
        spans.retain(|span| span.batch > from);
        for span in &mut spans {
            span.batch -= from;
        }
        // SAFETY: the title's count of its recording threads.
        let workers = unsafe { ((live.base + live.queue.threads) as *const u32).read() }.clamp(1, 64) as usize;
        let unfinished = u64::from(MADE.load(Relaxed)).saturating_sub(spans.len() as u64);
        window.add(&spans, took, workers, unfinished, (all - spans.len()) as u64);
    }
    if since.elapsed().as_secs() >= EVERY_S {
        let seconds = since.elapsed().as_secs_f64();
        if live.times {
            for line in window.lines(seconds, &KIND) {
                tracing::info!("{line}");
            }
        }
        if ORDERED.load(Relaxed) {
            let line = order_line();
            if live.times || live.check {
                tracing::info!("{line}");
            } else {
                tracing::debug!("{line}");
            }
        }
        *window = Window::default();
    }
    result
}

/// In place of `frame_run_render_phases(list)` where nothing else is.
extern "system" fn run_phases(list: usize, b: usize, c: usize, d: usize) -> u64 {
    // SAFETY: the address the detour stored, of the function's moved start.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { std::mem::transmute(RUN_PHASES.load(Relaxed)) };
    run(|| original(list, b, c, d))
}

/// Times the title's render-phase tasks (`LARP_PHASE_TIMES=1`) and has the
/// recording threads take them longest first (`LARP_PHASE_ORDER=longest`,
/// or `check`, which also checks every pop), in the image at `base`, if it
/// is a build we have the table for. With neither asked for, or with any
/// of the title's code another than the table says, the title is left as it
/// is. Call after [`crate::subrender::recording_threads`] and before the
/// title runs.
pub fn phase_queue(blake3_hex: &str, base: usize) {
    let times = std::env::var("LARP_PHASE_TIMES").is_ok_and(|text| text.trim() == "1");
    let asked = std::env::var("LARP_PHASE_ORDER").ok();
    let mut order = order_of(asked.as_deref()).unwrap_or_else(|()| {
        tracing::warn!("phase order: LARP_PHASE_ORDER={} is not longest, check or fifo; the tasks are taken first in, first out", asked.as_deref().unwrap_or(""));
        Order::Fifo
    });
    if !times && order == Order::Fifo {
        tracing::info!("phase times: off (LARP_PHASE_TIMES=1, LARP_PHASE_ORDER=longest); nothing placed in the title's phase queue");
        return;
    }
    let Some(s) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.subrender) else {
        tracing::warn!("hook: none for this build (phase tasks); they are neither timed nor reordered");
        return;
    };
    let q = &s.phases;
    // The async contexts' tasks have not been looked at for this: with the
    // build's own recording threads async compute stays on.
    if order != Order::Fifo && !crate::subrender::async_compute_off() {
        tracing::warn!("phase order: not with async compute on (the title's own recording threads); the tasks are taken first in, first out");
        order = Order::Fifo;
        if !times {
            return;
        }
    }
    // Every byte first: nothing is written where any of it is other code.
    let pop = &q.pop;
    let sites: [(&str, usize, &[u8]); 3] =
        [("the call that fills a task", q.made.rva, &q.made.bytes), ("the call that runs a task", q.run.rva, &q.run.bytes), ("the pop", pop.rva, pop.old)];
    for (what, rva, old) in sites {
        // SAFETY: the table is for this exact image (its hash), mapped at `base`.
        let found = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, old.len()) };
        if found != old {
            tracing::warn!(
                "phase tasks: the bytes differ at title+{rva:#x} ({what}): {found:02x?}, not {old:02x?}; nothing placed, the title is left as it is"
            );
            return;
        }
    }
    if q.step < 5 || q.step > pop.old.len() || q.record == 0 {
        tracing::warn!("phase tasks: the table's pop is not one to place; the title is left as it is");
        return;
    }
    let rel = i32::from_le_bytes([q.run.bytes[1], q.run.bytes[2], q.run.bytes[3], q.run.bytes[4]]);
    RUN_TASK.store((base + q.run.rva + 5).wrapping_add_signed(rel as isize), Relaxed);
    if let Some(phases) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.render_phases) {
        let _ = KIND.classes.set(phases.names);
    }
    let live = LIVE.get_or_init(|| Live { queue: q, base, times, check: order == Order::Check });

    // SAFETY (every call below): the table is for this exact image, mapped
    // at `base`; the bytes each replaces were compared above and are
    // compared again by each; no title code runs yet.
    if !crate::subrender::run_phases_placed() {
        let placed = unsafe {
            match larp_loader::function_ends(base, &[s.run_phases as u32])[0] {
                Some(end) => larp_loader::detour_found(base + s.run_phases, base + end as usize, run_phases as *const () as usize, &RUN_PHASES)
                    .map_err(|e| e.to_string()),
                None => Err("no function of the image".to_owned()),
            }
        };
        if let Err(e) = placed {
            tracing::warn!("phase tasks: frame_run_render_phases not detoured: {e}; nothing placed, the title is left as it is");
            return;
        }
    }
    if let Err(e) = unsafe { larp_loader::call_after(base + q.made.rva, &q.made.bytes, made, 0) } {
        tracing::warn!("phase tasks: the call at title+{:#x} not replaced: {e}; the tasks are neither timed nor reordered", q.made.rva);
        return;
    }
    if let Err(e) = unsafe { larp_loader::call_site(base + q.run.rva, &q.run.bytes, run_task as *const () as usize) } {
        tracing::warn!("phase tasks: the call at title+{:#x} not replaced: {e}; the tasks are neither timed nor reordered", q.run.rva);
        return;
    }
    if order != Order::Fifo {
        // `jmp [rip]` and the routine's address: the title's call of the
        // stub goes on into `pop_longest`, which returns to the title.
        let mut stub = vec![0xFF, 0x25, 0, 0, 0, 0];
        stub.extend((pop_longest as *const () as usize as u64).to_le_bytes());
        match unsafe { larp_loader::call_stub(base + pop.rva, &pop.old[..q.step], &stub) } {
            Ok(()) => ORDERED.store(true, Relaxed),
            Err(e) => tracing::warn!("phase order: the pop at title+{:#x} not patched: {e}; the tasks are taken first in, first out", pop.rva),
        }
    }
    ON.store(true, Relaxed);
    tracing::info!(
        "phase tasks: timed (title+{:#x} where one is made, title+{:#x} where one is run; {} bytes compared){}; {}",
        q.made.rva,
        q.run.rva,
        q.made.bytes.len() + q.run.bytes.len() + pop.old.len(),
        if live.times { format!(", said every {EVERY_S} s") } else { ", for the order only (LARP_PHASE_TIMES=1 says them)".to_owned() },
        match (ORDERED.load(Relaxed), live.check) {
            (false, _) => "taken first in, first out, as the title does".to_owned(),
            (true, false) => format!("taken longest first by learned run time (the pop at title+{:#x})", pop.rva),
            (true, true) => format!("taken longest first by learned run time (the pop at title+{:#x}), every pop checked", pop.rva),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kinds_time_is_its_first_run_then_an_eighth_of_the_way_to_each() {
        assert_eq!(learned(0, 4000), 4000);
        assert_eq!(learned(4000, 12000), 5000);
        assert_eq!(learned(4000, 0), 3500);
        // Known stays known, and a run of no time is not "unknown".
        assert_eq!(learned(0, 0), 1);
        assert_eq!(learned(1, 0), 1);
        let mut us = 0;
        for _ in 0..60 {
            us = learned(us, 11_700);
        }
        assert_eq!(us, 11_700);
        let mut us = 2000;
        for _ in 0..60 {
            us = learned(us, 11_700);
        }
        assert!((11_600..=11_700).contains(&us), "{us}");
    }

    #[test]
    fn the_longest_is_the_first_of_the_highest_and_the_first_while_none_is_known() {
        assert_eq!(longest([].into_iter()), 0);
        assert_eq!(longest([0, 0, 0].into_iter()), 0);
        assert_eq!(longest([5, 9, 2].into_iter()), 1);
        assert_eq!(longest([3, 7, 7, 1].into_iter()), 1);
        assert_eq!(longest([0, 0, 4].into_iter()), 2);
        assert_eq!(longest([9, 9].into_iter()), 0);
    }

    /// A ring with `queue` behind index `popped`.
    fn ring_with(popped: usize, queue: &[usize]) -> Vec<usize> {
        let mut ring = vec![0xDEAD; RING];
        for (place, &task) in queue.iter().enumerate() {
            ring[slot(popped, place)] = task;
        }
        ring
    }

    fn queue_of(ring: &[usize], popped: usize, queued: usize) -> Vec<usize> {
        (0..queued).map(|place| ring[slot(popped, place)]).collect()
    }

    #[test]
    fn the_longest_task_comes_to_the_front_and_the_others_keep_their_order() {
        let cost = |task: usize| [0, 10, 30, 20, 90, 5][task];
        // Over the ring's end too.
        for popped in [0, 7, 124, 125, 126, 127] {
            let mut ring = ring_with(popped, &[1, 2, 3, 4, 5]);
            let before = ring.clone();
            assert_eq!(bring_longest(&mut ring, popped, 5, cost), (3, 5));
            assert_eq!(queue_of(&ring, popped, 5), [4, 1, 2, 3, 5]);
            assert!(sound(&before, &ring, popped, 5, 3, 5, |task| task < 6));
            // Nothing outside the queue is written.
            assert_eq!(ring.iter().filter(|&&task| task == 0xDEAD).count(), RING - 5);
            // The next pops: 2 (30), then 3, then 1, then 5.
            let mut order = vec![];
            let (mut at, mut left) = (popped, 5);
            while left > 0 {
                bring_longest(&mut ring, at, left, cost);
                at = slot(at, 0);
                order.push(ring[at]);
                left -= 1;
            }
            assert_eq!(order, [4, 2, 3, 1, 5]);
        }
    }

    #[test]
    fn unknown_kinds_are_taken_first_in_first_out() {
        let mut ring = ring_with(3, &[1, 2, 3]);
        let before = ring.clone();
        assert_eq!(bring_longest(&mut ring, 3, 3, |_| 0), (0, 3));
        assert_eq!(ring, before);
        // Equal ones too.
        assert_eq!(bring_longest(&mut ring, 3, 3, |_| 7), (0, 3));
        assert_eq!(ring, before);
    }

    #[test]
    fn stand_by_tokens_stay_behind_every_task() {
        let cost = |task: usize| task as u32;
        // Two tasks, then a null pointer for each of three threads.
        let mut ring = ring_with(126, &[1, 9, 0, 0, 0]);
        assert_eq!(bring_longest(&mut ring, 126, 5, cost), (1, 2));
        assert_eq!(queue_of(&ring, 126, 5), [9, 1, 0, 0, 0]);
        // A null pointer at the front is taken as it is, whatever is behind it.
        let mut ring = ring_with(10, &[0, 0, 5]);
        let before = ring.clone();
        assert_eq!(bring_longest(&mut ring, 10, 3, cost), (0, 0));
        assert_eq!(ring, before);
        // Nothing queued, or a count out of range: nothing is moved.
        assert_eq!(bring_longest(&mut ring, 10, 0, cost), (0, 0));
        assert_eq!(ring, before);
        let mut full = vec![7usize; RING];
        full[slot(0, 50)] = 8;
        assert_eq!(bring_longest(&mut full, 0, 100_000, cost), (50, RING));
        assert_eq!(full[slot(0, 0)], 8);
        assert_eq!(full.iter().filter(|&&task| task == 7).count(), RING - 1);
    }

    #[test]
    fn a_pop_that_is_not_the_one_asked_for_is_not_sound() {
        let is_task = |task: usize| (1..100).contains(&task);
        let before = ring_with(126, &[1, 2, 3, 0, 0]);
        let mut after = before.clone();
        assert_eq!(bring_longest(&mut after, 126, 5, |task| task as u32), (2, 3));
        assert!(sound(&before, &after, 126, 5, 2, 3, is_task));
        // Another task moved, a task lost, a write outside the queue.
        assert!(!sound(&before, &after, 126, 5, 1, 3, is_task));
        let mut lost = after.clone();
        lost[slot(126, 1)] = 2;
        assert!(!sound(&before, &lost, 126, 5, 2, 3, is_task));
        let mut outside = after.clone();
        outside[slot(126, 9)] = 1;
        assert!(!sound(&before, &outside, 126, 5, 2, 3, is_task));
        // Nothing queued; a pointer that is no record; a task behind a null pointer.
        assert!(!sound(&before, &before, 126, 0, 0, 0, is_task));
        assert!(!sound(&before, &after, 126, 5, 2, 3, |task| task == 1));
        let behind = ring_with(0, &[1, 0, 2]);
        assert!(!sound(&behind, &behind, 0, 3, 0, 1, is_task));
        // A null pointer at the front, taken as it is.
        let tokens = ring_with(0, &[0, 0]);
        assert!(sound(&tokens, &tokens, 0, 2, 0, 0, is_task));
    }

    #[test]
    fn the_first_task_is_passed_only_while_an_earlier_one_is_with_a_thread() {
        // Nothing queued, or the first record of all: never.
        assert!(!may_pass(None, |_| true));
        assert!(!may_pass(Some(0), |_| true));
        // Record 5 first: only a task of records 0 to 4.
        assert!(!may_pass(Some(5), |_| false));
        assert!(!may_pass(Some(5), |number| number == 5 || number == 9));
        assert!(may_pass(Some(5), |number| number == 4));
        assert!(may_pass(Some(5), |number| number == 0));
        assert!(may_pass(Some(RING - 1), |number| number == RING - 2));
        assert!(!may_pass(Some(usize::MAX), |number| number >= RING));
    }

    /// The records in the order `threads` pops take them, of tasks that
    /// cost `costs` (by record, all queued), where the tasks of the records
    /// `done` end before the next pop and no other task ends.
    fn taken_by(costs: &[u32], threads: usize, done: &[usize]) -> Vec<usize> {
        let queue: Vec<usize> = (1..=costs.len()).collect();
        let mut ring = ring_with(0, &queue);
        let mut taken = vec![false; costs.len()];
        let (mut at, mut left, mut order) = (0, costs.len(), vec![]);
        for _ in 0..threads.min(costs.len()) {
            let first = Some(ring[slot(at, 0)] - 1);
            let pass = may_pass(first, |number| taken[number] && !done.contains(&number));
            bring_longest(&mut ring, at, left, |task| if pass { costs[task - 1] } else { 0 });
            at = slot(at, 0);
            taken[ring[at] - 1] = true;
            order.push(ring[at] - 1);
            left -= 1;
        }
        order
    }

    #[test]
    fn the_first_task_not_done_is_always_with_a_thread() {
        // Record 0 first, whatever it costs; then the longest ones.
        assert_eq!(taken_by(&[1, 5, 9, 7, 3], 4, &[]), [0, 2, 3, 1]);
        // Record 0 done before the second pop: record 1 is the one the
        // render thread waits for next, and is taken before any longer one.
        assert_eq!(taken_by(&[1, 5, 9, 7, 3], 4, &[0]), [0, 1, 2, 3]);
        // Records 0 and 1 done: 2 is next, then the longest behind it.
        assert_eq!(taken_by(&[1, 5, 2, 7, 3, 9], 4, &[0, 1]), [0, 1, 2, 5]);
        // Every thread with a task, each of which may wait for pages: the
        // first record not done is among them, however long the others.
        let costs: Vec<u32> = (1..=57).collect();
        for threads in 1..=8 {
            assert!(taken_by(&costs, threads, &[]).contains(&0), "{threads}");
            assert!(taken_by(&costs, threads + 2, &[0, 1]).contains(&2), "{threads}");
        }
    }

    #[test]
    fn a_long_task_pushed_last_ends_the_batch_late_first_in_first_out_only() {
        // Eight short tasks, then the long one, all pushed at once, on two
        // threads: four short ones each, then the long one; or the long one
        // on one thread, five short ones on the other, and the last three.
        let mut tasks = vec![(0, 2); 8];
        tasks.push((0, 10));
        assert_eq!(replay(&tasks, 2, false), 18);
        assert_eq!(replay(&tasks, 2, true), 14);
        assert_eq!(replay(&tasks, 8, false), 12);
        assert_eq!(replay(&tasks, 8, true), 10);
        // The first task is taken first, then the longest while it runs:
        // 1 and then 2 and 8 on one thread, 9 on the other; first in, first
        // out 1 and 8, 2 and 9.
        assert_eq!(replay(&[(0, 1), (0, 2), (0, 8), (0, 9)], 2, true), 11);
        assert_eq!(replay(&[(0, 1), (0, 2), (0, 8), (0, 9)], 2, false), 11);
        // One thread: the sum, either way; none: as one.
        assert_eq!(replay(&tasks, 1, false), 26);
        assert_eq!(replay(&tasks, 1, true), 26);
        assert_eq!(replay(&tasks, 0, true), 26);
        assert_eq!(replay(&[], 8, true), 0);
    }

    #[test]
    fn a_replayed_task_does_not_start_before_it_is_pushed() {
        // The long one is pushed at 5: longest first takes it only from then.
        let tasks = [(100, 4), (100, 4), (100, 4), (105, 10)];
        // One thread, first in first out: 4 + 4 + 4, then 10.
        assert_eq!(replay(&tasks, 1, false), 22);
        // Longest first: 4, 4 (the long one is not pushed at 4), then 10, then 4.
        assert_eq!(replay(&tasks, 1, true), 22);
        // Two threads: both take a short one at 0; at 4 one takes the third;
        // the long one starts at 5 on the other and ends at 15, either way.
        assert_eq!(replay(&tasks, 2, false), 15);
        assert_eq!(replay(&tasks, 2, true), 15);
        // A thread that is free waits for the push.
        assert_eq!(replay(&[(0, 1), (50, 3)], 4, true), 53);
        // In any order given.
        assert_eq!(replay(&[(105, 10), (100, 4), (100, 4), (100, 4)], 2, false), 15);
    }

    #[test]
    fn kinds_are_numbered_as_they_are_first_seen_and_the_last_takes_the_rest() {
        let kinds = Kinds::new();
        assert_eq!(kinds.of(0x15B_4AB0, 12), 0);
        assert_eq!(kinds.of(0x125_8AE0, 3), 1);
        assert_eq!(kinds.of(0x15B_4AB0, 12), 0);
        assert_eq!(kinds.of(0x15B_4AB0, 13), 2);
        assert_eq!(kinds.of(0, 0), 3);
        assert_eq!(kinds.name(0), "fn+0x15b4ab0/c12");
        assert_eq!(kinds.name(3), "fn+0x0/c0");
        assert_eq!(kinds.cost(0), 0);
        kinds.learn(0, 8000);
        kinds.learn(0, 16000);
        assert_eq!(kinds.cost(0), 9000);
        for function in 4..400 {
            kinds.of(function, 0);
        }
        assert_eq!(kinds.of(399, 0), (KINDS - 1) as u8);
        assert_eq!(kinds.of(4, 0), 4);
        assert_eq!(kinds.name((KINDS - 1) as u8), "the other kinds");
        kinds.classes.set(&[(12, "g-buffer")]).unwrap();
        assert_eq!(kinds.name(0), "fn+0x15b4ab0/c12 g-buffer");
        assert_eq!(kinds.name(1), "fn+0x1258ae0/c3");
    }

    fn span(kind: u8, batch: u32, thread: u8, pushed: u64, started: u64, ended: u64) -> Span {
        Span { kind, batch, thread, pushed, started, ended }
    }

    #[test]
    fn a_run_is_said_by_batch_with_its_longest_task() {
        // Batch 1: three tasks pushed at 100, 101 and 102, the last one long
        // and begun late; batch 2: one task.
        let spans = [
            span(0, 1, 0, 100, 100, 104),
            span(1, 1, 1, 101, 101, 103),
            span(2, 1, 0, 102, 104, 124),
            span(0, 2, 1, 130, 131, 135),
        ];
        let run = run_of(&spans, 2).unwrap();
        assert_eq!(run.burst, 35);
        assert_eq!(run.longest, Longest { kind: 2, run: 20, pushed: 2, started: 4, before_end: 11, last: false });
        assert_eq!(
            run.batches,
            [
                // Replayed with two threads: the long one starts at 103, on the thread free first.
                Batch { tasks: 3, wall: 24, run: 26, longest: 20, fifo: 23, lpt: 23 },
                Batch { tasks: 1, wall: 5, run: 4, longest: 4, fifo: 4, lpt: 4 },
            ]
        );
        // One thread: the sum from the first push, in either order.
        let one = run_of(&spans, 1).unwrap();
        assert_eq!((one.batches[0].fifo, one.batches[0].lpt), (26, 26));
        assert!(run_of(&[], 8).is_none());
    }

    #[test]
    fn the_runs_are_said_as_means() {
        let kinds = Kinds::new();
        kinds.of(0x15B_4AB0, 12);
        kinds.of(0x125_8AE0, 3);
        kinds.learn(0, 11_000);
        let mut window = Window::default();
        let ms = 1_000_000;
        // Two threads: four short tasks and a long one pushed behind them,
        // which starts when the short ones are done.
        for _ in 0..2 {
            let spans = [
                span(1, 1, 0, 0, 0, 2 * ms),
                span(1, 1, 1, 0, 0, 2 * ms),
                span(1, 1, 0, 0, 2 * ms, 4 * ms),
                span(1, 1, 1, 0, 2 * ms, 4 * ms),
                span(0, 1, 0, 0, 4 * ms, 16 * ms),
            ];
            window.add(&spans, 18 * ms, 2, 1, 0);
        }
        window.add(&[], ms, 2, 0, 3);
        let lines = window.lines(5.0, &kinds);
        assert_eq!(lines.len(), 4, "{lines:#?}");
        assert!(lines[0].starts_with("phase times: 2 runs in 5.0 s (1 more without tasks): phases 18.00 ms, burst 16.00 ms"), "{}", lines[0]);
        assert!(lines[0].contains("5.0 tasks in 1.0 batches, run 20.00 ms; the batches' walls 16.00 ms, replayed with 2 threads"), "{}", lines[0]);
        // Longest first the long task starts at its push: 12 ms.
        assert!(
            lines[0].contains("first in first out 16.00 ms, longest first 12.00 ms: LPT wall 12.00 ms, LPT gain 4.00 ms; 1.00 tasks not done"),
            "{}",
            lines[0]
        );
        assert!(lines[0].ends_with("3 late"), "{}", lines[0]);
        assert!(
            lines[1].contains(
                "the longest task is fn+0x15b4ab0/c12 in 100% of the runs: 12.00 ms (max 12.00), pushed 0.00 ms into the burst, started 4.00 \
                 (queued 4.00), ended 0.00 ms before the burst's end, the last to end in 100%; learned 11.00 ms"
            ),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("batch 1 (in 100% of the runs): 5.0 tasks, wall 16.00 ms, run 20.00 ms, longest 12.00 ms"), "{}", lines[2]);
        assert!(
            lines[3].contains(
                "fn+0x15b4ab0/c12 x1.0 12.00 ms (max 12.00) queued 4.00 on 1.0 threads; fn+0x1258ae0/c3 x4.0 2.00 ms (max 2.00) queued 1.00 on \
                 2.0 threads; 0 more kinds"
            ),
            "{}",
            lines[3]
        );
        assert!(Window::default().lines(5.0, &kinds)[0].contains("no run of the phases with tasks"));
    }

    #[test]
    fn the_order_asked_for_is_longest_check_or_as_the_title_does() {
        assert_eq!(order_of(None), Ok(Order::Fifo));
        assert_eq!(order_of(Some("")), Ok(Order::Fifo));
        assert_eq!(order_of(Some("0")), Ok(Order::Fifo));
        assert_eq!(order_of(Some("fifo")), Ok(Order::Fifo));
        assert_eq!(order_of(Some(" longest ")), Ok(Order::Longest));
        assert_eq!(order_of(Some("check")), Ok(Order::Check));
        assert_eq!(order_of(Some("shortest")), Err(()));
    }
}
