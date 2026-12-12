//! Opt-in checks of the indirect draw records the title's own passes write,
//! for the rare device hang at an indirect draw (`LARP_ARGS_CHECK`). Off,
//! nothing here runs: every entry point returns at its first switch read.
//!
//! `LARP_ARGS_CHECK=<hash,hash,... | all>`: before each indirect draw or
//! mesh dispatch of a listed program (any of its stages' hashes, or a
//! prefix of eight digits or more), one group reads the title's records
//! and count (`crate::indirect::record_check_draws`; with the clamp below
//! on, the execution reads clamped ones, so the check sees what it would
//! read without it) and writes eight words into a ring of the list's own,
//! in memory the CPU maps. Once the list has run (its landing,
//! `crate::host` `read_backs`), each entry is read: a WARN for a record
//! over the bounds (instances over `LARP_ARGS_CHECK_INST`, 65,536 by
//! default; vertices times instances over `LARP_ARGS_CHECK_PRIMS`, 2^26 by
//! default; a count over `max`, all ones included), at most
//! [`WARNS_A_MINUTE`] lines a minute, and once a minute an INFO line of the
//! largest values seen per program. A list the card stopped in never
//! lands: the device-removed report gives its last entries ([`OnList::near`]).
//!
//! `LARP_DRAW_CLAMP=<hash,hash,... | all>` changes what runs: a listed
//! program's draw and mesh records are clamped on the card into the list's
//! scratch buffer before they run (`crate::indirect::bound_records`):
//! instances at most `LARP_DRAW_CLAMP_INST` (262,144 by default), an
//! all-ones instance count or a vertex count of 2^23 or more runs empty,
//! vertices times instances at most 2^26, records past the count up to
//! `max` zeroed, and a per-list budget of the guard's own (not the split
//! dispatches'). Executions of more than [`CLAMP_MOST_RECORDS`] records or
//! [`CLAMP_MOST_BYTES`] of them run as made (counted). The records changed
//! are an INFO line, and once a minute the totals and the scratch's
//! high-water mark ([`clamp_landed`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::pipeline::host::HostPipeline;

/// The programs a switch names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Programs {
    Off,
    All,
    /// Hashes or their prefixes, lowercase.
    Listed(Vec<String>),
}

impl Programs {
    /// A switch's value: unset, empty or an off word is off; `all` is all;
    /// else comma-separated hashes.
    pub(crate) fn parse(value: Option<&str>) -> Programs {
        let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            return Programs::Off;
        };
        let lower = v.to_ascii_lowercase();
        match lower.as_str() {
            "all" => return Programs::All,
            "0" | "off" | "no" | "false" => return Programs::Off,
            _ => {}
        }
        let hashes: Vec<String> = lower
            .split(',')
            .map(|h| h.trim().trim_start_matches("0x").to_owned())
            .filter(|h| h.len() >= 8 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect();
        if hashes.is_empty() { Programs::Off } else { Programs::Listed(hashes) }
    }

    pub(crate) fn on(&self) -> bool {
        *self != Programs::Off
    }

    /// Whether a program of these stage hashes is named.
    pub(crate) fn names<'a>(&self, mut hashes: impl Iterator<Item = &'a str>) -> bool {
        match self {
            Programs::Off => false,
            Programs::All => true,
            Programs::Listed(listed) => {
                hashes.any(|h| listed.iter().any(|l| h.len() >= l.len() && h[..l.len()].eq_ignore_ascii_case(l)))
            }
        }
    }

    fn named(&self, p: &HostPipeline) -> bool {
        self.names(p.stages.iter().map(|s| s.shader.hash.as_str()))
    }
}

/// A number switch: its value, or `default` when unset or unreadable.
pub(crate) fn number(value: Option<&str>, default: u64) -> u64 {
    value.and_then(|v| {
        let v = v.trim();
        match v.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        }
    })
    .unwrap_or(default)
}

/// The bounds a checked record is warned over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) instances: u64,
    pub(crate) prims: u64,
}

struct Config {
    programs: Programs,
    limits: Limits,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        let programs = Programs::parse(var("LARP_ARGS_CHECK").as_deref());
        let limits = Limits {
            instances: number(var("LARP_ARGS_CHECK_INST").as_deref(), 65_536),
            prims: number(var("LARP_ARGS_CHECK_PRIMS").as_deref(), 1 << 26),
        };
        if programs.on() {
            tracing::info!(
                programs = ?programs,
                instances = limits.instances,
                prims = limits.prims,
                "LARP_ARGS_CHECK: indirect draw records of these programs are read on the card before each execution"
            );
        }
        Config { programs, limits }
    })
}

/// Whether `LARP_ARGS_CHECK` names the program of `p`.
pub(crate) fn checks(p: &HostPipeline) -> bool {
    let c = config();
    c.programs.on() && c.programs.named(p)
}

/// Whether `LARP_ARGS_CHECK` is on at all.
pub(crate) fn on() -> bool {
    config().programs.on()
}

/// `LARP_DRAW_CLAMP=<hash,hash,... | all>`: the programs whose indirect
/// draw and mesh records are clamped on the card before they run
/// (`crate::indirect::bound_records`), and `LARP_DRAW_CLAMP_INST`, the
/// most instances a record keeps (262,144 by default).
struct Clamp {
    programs: Programs,
    instances: u32,
}

fn clamp_config() -> &'static Clamp {
    static CLAMP: OnceLock<Clamp> = OnceLock::new();
    CLAMP.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        let programs = Programs::parse(var("LARP_DRAW_CLAMP").as_deref());
        let instances = number(var("LARP_DRAW_CLAMP_INST").as_deref(), 1 << 18).clamp(1, u64::from(u32::MAX - 1)) as u32;
        if programs.on() {
            tracing::info!(
                programs = ?programs,
                instances,
                "LARP_DRAW_CLAMP: indirect draw records of these programs are clamped on the card before they run"
            );
        }
        Clamp { programs, instances }
    })
}

/// Whether `LARP_DRAW_CLAMP` names the program of `p`.
pub(crate) fn clamps(p: &HostPipeline) -> bool {
    let c = clamp_config();
    c.programs.on() && c.programs.named(p)
}

/// Whether `LARP_DRAW_CLAMP` is on at all.
pub(crate) fn clamp_on() -> bool {
    clamp_config().programs.on()
}

/// The most instances a clamped record keeps.
pub(crate) fn clamp_instances() -> u32 {
    clamp_config().instances
}

/// A program's tag for the clamp's budget word 11: the first six digits of
/// its first stage's hash. The program is kept by tag for the report.
pub(crate) fn clamp_tag(p: &HostPipeline) -> u32 {
    let tag = tag_of(p.stages.first().map_or("", |s| s.shader.hash.as_str()));
    let mut tags = TAGS.lock().unwrap_or_else(|e| e.into_inner());
    tags.get_or_insert_with(HashMap::new).entry(tag).or_insert_with(|| p.name.clone());
    tag
}

/// The first six hex digits of `hash`, as a number (0 if they are not).
pub(crate) fn tag_of(hash: &str) -> u32 {
    hash.get(..6).and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(0)
}

/// The most records, and record bytes, a clamped execution may have: more
/// are executed as made ([`clamp_refuses`]).
pub(crate) const CLAMP_MOST_RECORDS: u32 = 65_535 * 64;
pub(crate) const CLAMP_MOST_BYTES: u64 = 1 << 20;

/// Whether an execution of `max` records of `stride` bytes is too big to
/// clamp (one dispatch of 64-thread groups; the list's scratch): counted.
pub(crate) fn clamp_refuses(stride: u32, max: u32) -> bool {
    let refused = refuses(stride, max);
    if refused {
        CLAMP_REFUSED.fetch_add(1, Ordering::Relaxed);
    }
    refused
}

fn refuses(stride: u32, max: u32) -> bool {
    max > CLAMP_MOST_RECORDS || u64::from(stride) * u64::from(max) > CLAMP_MOST_BYTES
}

/// A clamp was recorded; its list's scratch buffer is used up to `used`
/// bytes now.
pub(crate) fn clamp_recorded(used: u64) {
    CLAMP_RECORDED.fetch_add(1, Ordering::Relaxed);
    CLAMP_SCRATCH.fetch_max(used, Ordering::Relaxed);
}

static CLAMP_REFUSED: AtomicU64 = AtomicU64::new(0);
static CLAMP_RECORDED: AtomicU64 = AtomicU64::new(0);
static CLAMP_SCRATCH: AtomicU64 = AtomicU64::new(0);
static CLAMP_MINUTE: Mutex<Option<Instant>> = Mutex::new(None);

static TAGS: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);

/// Records the clamp changed since the start, and the reports of them.
static CLAMPED: AtomicU64 = AtomicU64::new(0);
static CLAMP_LINES: Mutex<RateLimit> = Mutex::new(RateLimit::new(WARNS_A_MINUTE, Duration::from_secs(60)));

/// A list's last run with `LARP_DRAW_CLAMP` on (its budget words read): its
/// clamp changed `changed` records (budget word 10), one of them of the
/// program tagged `tag` (word 11). An INFO line when it changed any, at
/// most [`WARNS_A_MINUTE`] a minute, and once a minute one of the totals.
pub(crate) fn clamp_landed(changed: u32, tag: u32) {
    let now = Instant::now();
    {
        let mut minute = CLAMP_MINUTE.lock().unwrap_or_else(|e| e.into_inner());
        if minute.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60)) {
            let started = minute.is_some();
            *minute = Some(now);
            if started {
                tracing::info!(
                    "draw clamp: {} executions clamped, {} records changed, {} executions too big to clamp (run as \
                     made), list scratch high-water {} bytes, since the start",
                    CLAMP_RECORDED.load(Ordering::Relaxed),
                    CLAMPED.load(Ordering::Relaxed),
                    CLAMP_REFUSED.load(Ordering::Relaxed),
                    CLAMP_SCRATCH.load(Ordering::Relaxed),
                );
            }
        }
    }
    if changed == 0 {
        return;
    }
    let total = CLAMPED.fetch_add(u64::from(changed), Ordering::Relaxed) + u64::from(changed);
    let Some(held) = CLAMP_LINES.lock().unwrap_or_else(|e| e.into_inner()).allow(now) else {
        return;
    };
    let program = TAGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|t| t.get(&tag).cloned())
        .unwrap_or_else(|| "?".to_owned());
    tracing::info!(
        "draw clamp: {changed} records changed in one list (one of program tag {tag:06x} {program}); {total} since the \
         start{}",
        if held > 0 { format!(" ({held} lines held back before this one)") } else { String::new() },
    );
}

/// Words of one entry of the ring (`crate::indirect::CHECK_SOURCE`).
pub(crate) const ENTRY_WORDS: usize = 8;
/// Entries of a list's ring: checks past them in one recording are not
/// made (counted).
pub(crate) const RING_ENTRIES: usize = 2048;

/// What one checked execution was, on the CPU side.
struct Checked {
    program: String,
    kind: u32,
    stride: u32,
    /// The execution has a count buffer (a count of all ones is a count).
    counted: bool,
    /// The list's notes before it (`crate::host` `HostList::notes_len`):
    /// with device-removed data on, where it stands among the commands.
    note: u32,
}

/// A list's ring and the executions it checked since its reset.
#[derive(Default)]
pub(crate) struct OnList {
    /// The ring, in memory the CPU maps, and its mapping.
    ring: Option<(ID3D12Resource, usize)>,
    checked: Vec<Checked>,
}

// SAFETY: the mapping is of a buffer the list holds; it is read only once
// the list has run, under the list's lock.
unsafe impl Send for OnList {}

/// Checks not made: the ring of their list was full, or the check could not
/// be recorded.
static NOT_MADE: AtomicU64 = AtomicU64::new(0);

impl OnList {
    /// The GPU address of the next entry for an execution of `p`, taken.
    pub(crate) fn take(&mut self, p: &HostPipeline, (kind, stride): (u32, u32), counted: bool, note: u32) -> Option<u64> {
        if self.checked.len() >= RING_ENTRIES {
            NOT_MADE.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if self.ring.is_none() {
            let bytes = (RING_ENTRIES * ENTRY_WORDS * 4) as u64;
            let (buffer, data) = crate::host::host()?.shared_buffer(crate::hostmem::Pool::Bind, bytes)?;
            self.ring = Some((buffer, data as usize));
        }
        let (buffer, _) = self.ring.as_ref()?;
        // SAFETY: a live buffer.
        let base = unsafe { buffer.GetGPUVirtualAddress() };
        let at = base + (self.checked.len() * ENTRY_WORDS * 4) as u64;
        self.checked.push(Checked { program: p.name.clone(), kind, stride, counted, note });
        Some(at)
    }

    /// The last entry taken was not recorded after all.
    pub(crate) fn untake(&mut self) {
        self.checked.pop();
        NOT_MADE.fetch_add(1, Ordering::Relaxed);
    }

    /// The list has run: its entries are read and reported.
    pub(crate) fn landed(&mut self) {
        if self.checked.is_empty() {
            return;
        }
        let Some((_, data)) = self.ring else {
            self.checked.clear();
            return;
        };
        let mut seen = Vec::with_capacity(self.checked.len());
        for (i, c) in self.checked.drain(..).enumerate() {
            let e = entry_at(data, i, c.counted);
            seen.push((c, e));
        }
        report(seen);
    }

    /// For the device-removed report of a list that stopped: the last
    /// [`NEAR`] entries of executions before its `before`-th note (the
    /// stopped command's and the ones before it: the check runs ahead of
    /// its execution). The card may not have finished writing them.
    pub(crate) fn near(&self, before: u32) -> String {
        let Some((_, data)) = self.ring else { return String::new() };
        let at: Vec<usize> = (0..self.checked.len()).filter(|&i| self.checked[i].note < before).collect();
        let mut text = String::new();
        for &i in at.iter().rev().take(NEAR).rev() {
            let c = &self.checked[i];
            let e = entry_at(data, i, c.counted);
            text.push_str(&format!(
                "; args check entry {i} (may be partial) {} kind {} stride {}: {}",
                c.program,
                c.kind,
                c.stride,
                e.text()
            ));
        }
        text
    }

    /// The list is reset: nothing it checked is read any more.
    pub(crate) fn clear(&mut self) {
        self.checked.clear();
    }
}

/// The entries of a stopped list the device-removed report gives.
const NEAR: usize = 2;

/// The `i`-th entry of the ring mapped at `data`.
fn entry_at(data: usize, i: usize, counted: bool) -> Entry {
    let mut words = [0u32; ENTRY_WORDS];
    for (k, w) in words.iter_mut().enumerate() {
        // SAFETY: the ring holds RING_ENTRIES entries, `i` among them; it
        // stays mapped while the list holds it. The card writes it at most
        // (each word read is one it held at some moment).
        *w = unsafe { (data as *const u32).add(i * ENTRY_WORDS + k).read_volatile() };
    }
    Entry::from_words(words, counted)
}

/// One checked execution's entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) vertices: u32,
    pub(crate) instances: u32,
    pub(crate) product: u32,
    /// All ones without a count buffer.
    pub(crate) count: u32,
    pub(crate) max: u32,
    pub(crate) read: u32,
    pub(crate) all_ones: u32,
    pub(crate) live: u32,
    /// There was a count buffer (`count` is its value, all ones included).
    pub(crate) counted: bool,
}

impl Entry {
    fn from_words(w: [u32; ENTRY_WORDS], counted: bool) -> Entry {
        Entry {
            vertices: w[0],
            instances: w[1],
            product: w[2],
            count: w[3],
            max: w[4],
            read: w[5],
            all_ones: w[6],
            live: w[7],
            counted,
        }
    }

    fn has_count(&self) -> bool {
        self.counted
    }

    /// Its values, as the WARN line gives them.
    fn text(&self) -> String {
        format!(
            "count {} max {} read {}, largest vertices {} instances {} vertices x instances {}, all-ones records {}, \
             drawing records {}",
            if self.has_count() { self.count.to_string() } else { "none".to_owned() },
            self.max,
            self.read,
            self.vertices,
            self.instances,
            self.product,
            self.all_ones,
            self.live
        )
    }

    /// Why the entry is over `limits`, if it is.
    pub(crate) fn over(&self, limits: Limits) -> Vec<&'static str> {
        let mut why = Vec::new();
        if u64::from(self.instances) > limits.instances {
            why.push("instances");
        }
        if u64::from(self.product) > limits.prims {
            why.push("vertices x instances");
        }
        if self.has_count() && self.count > self.max {
            why.push("count over max");
        }
        if self.all_ones > 0 {
            why.push("all-ones record");
        }
        why
    }
}

/// At most `most` events a `window`; the events refused since the last
/// one let through are counted.
#[derive(Debug)]
pub(crate) struct RateLimit {
    most: u32,
    window: Duration,
    started: Option<Instant>,
    in_window: u32,
    refused: u64,
}

impl RateLimit {
    pub(crate) const fn new(most: u32, window: Duration) -> RateLimit {
        RateLimit { most, window, started: None, in_window: 0, refused: 0 }
    }

    /// Whether an event at `now` is let through, with the events refused
    /// before it (since the last one let through).
    pub(crate) fn allow(&mut self, now: Instant) -> Option<u64> {
        match self.started {
            Some(s) if now.saturating_duration_since(s) < self.window => {}
            _ => {
                self.started = Some(now);
                self.in_window = 0;
            }
        }
        if self.in_window < self.most {
            self.in_window += 1;
            Some(std::mem::take(&mut self.refused))
        } else {
            self.refused += 1;
            None
        }
    }
}

/// WARN lines a minute, at most.
pub(crate) const WARNS_A_MINUTE: u32 = 20;

/// The largest values seen of one program since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Most {
    pub(crate) executions: u64,
    pub(crate) vertices: u32,
    pub(crate) instances: u32,
    pub(crate) product: u32,
    /// The largest count a count buffer gave (0: none had one).
    pub(crate) count: u32,
    pub(crate) max: u32,
    pub(crate) all_ones: u64,
    pub(crate) over: u64,
}

impl Most {
    pub(crate) fn add(&mut self, e: &Entry, over: bool) {
        self.executions += 1;
        self.vertices = self.vertices.max(e.vertices);
        self.instances = self.instances.max(e.instances);
        self.product = self.product.max(e.product);
        if e.has_count() {
            self.count = self.count.max(e.count);
        }
        self.max = self.max.max(e.max);
        self.all_ones += u64::from(e.all_ones);
        self.over += u64::from(over);
    }
}

struct Report {
    warns: RateLimit,
    most: HashMap<String, Most>,
    last_info: Option<Instant>,
}

static REPORT: Mutex<Option<Report>> = Mutex::new(None);

fn report(seen: Vec<(Checked, Entry)>) {
    let limits = config().limits;
    let now = Instant::now();
    let mut guard = REPORT.lock().unwrap_or_else(|e| e.into_inner());
    let r = guard.get_or_insert_with(|| Report {
        warns: RateLimit::new(WARNS_A_MINUTE, Duration::from_secs(60)),
        most: HashMap::new(),
        last_info: Some(now),
    });
    for (c, e) in &seen {
        let why = e.over(limits);
        r.most.entry(c.program.clone()).or_default().add(e, !why.is_empty());
        if why.is_empty() {
            continue;
        }
        if let Some(refused) = r.warns.allow(now) {
            tracing::warn!(
                "args check: indirect {} kind {} stride {} over the bounds ({}): {}{}",
                c.program,
                c.kind,
                c.stride,
                why.join(", "),
                e.text(),
                if refused > 0 { format!(" ({refused} lines held back before this one)") } else { String::new() },
            );
        }
    }
    if r.last_info.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60)) {
        r.last_info = Some(now);
        tracing::info!("{}", minute_line(&r.most, NOT_MADE.load(Ordering::Relaxed)));
    }
}

/// The minute line: per program, the largest values seen, those with the
/// largest product first, at most 24.
pub(crate) fn minute_line(most: &HashMap<String, Most>, not_made: u64) -> String {
    let mut all: Vec<(&String, &Most)> = most.iter().collect();
    all.sort_by(|a, b| b.1.product.cmp(&a.1.product).then_with(|| a.0.cmp(b.0)));
    let mut text = format!("args check: largest since the start, {} programs", all.len());
    if not_made > 0 {
        text.push_str(&format!(", {not_made} checks not made"));
    }
    for (program, m) in all.iter().take(24) {
        text.push_str(&format!(
            "; {program}: {} executions, vertices {} instances {} product {} count {} max {} all-ones {} over {}",
            m.executions, m.vertices, m.instances, m.product, m.count, m.max, m.all_ones, m.over
        ));
    }
    if all.len() > 24 {
        text.push_str(&format!("; and {} more", all.len() - 24));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_parse() {
        assert_eq!(Programs::parse(None), Programs::Off);
        assert_eq!(Programs::parse(Some(" ")), Programs::Off);
        assert_eq!(Programs::parse(Some("0")), Programs::Off);
        assert_eq!(Programs::parse(Some("ALL")), Programs::All);
        assert_eq!(
            Programs::parse(Some("B3BA0EF9EE352720, 7115e46a,xyz,12")),
            Programs::Listed(vec!["b3ba0ef9ee352720".to_owned(), "7115e46a".to_owned()])
        );
        assert_eq!(Programs::parse(Some("xyz")), Programs::Off);
    }

    #[test]
    fn programs_name_by_hash_or_prefix() {
        let p = Programs::parse(Some("b3ba0ef9ee352720,7115e46a"));
        assert!(p.names(["4e35b816f2f91d68", "7115e46a79c78f98"].into_iter()));
        assert!(p.names(["b3ba0ef9ee352720"].into_iter()));
        assert!(!p.names(["4e35b816f2f91d68", "659fe9cae59dbd88"].into_iter()));
        assert!(!p.names(["7115"].into_iter()));
        assert!(Programs::All.names(std::iter::empty()));
        assert!(!Programs::Off.names(["b3ba0ef9ee352720"].into_iter()));
    }

    #[test]
    fn number_reads_decimal_and_hex() {
        assert_eq!(number(None, 7), 7);
        assert_eq!(number(Some(" 65536 "), 7), 65_536);
        assert_eq!(number(Some("0x4000000"), 7), 1 << 26);
        assert_eq!(number(Some("lots"), 7), 7);
    }

    #[test]
    fn entries_over_the_limits() {
        let limits = Limits { instances: 65_536, prims: 1 << 26 };
        let fine = Entry {
            vertices: 6,
            instances: 300,
            product: 1800,
            count: 40,
            max: 4096,
            read: 40,
            all_ones: 0,
            live: 40,
            counted: true,
        };
        assert!(fine.over(limits).is_empty());
        let no_count = Entry { counted: false, count: u32::MAX, max: 1, ..fine };
        assert!(no_count.over(limits).is_empty(), "no count buffer is not a count over max");
        // A count buffer holding all ones is a count, over max.
        assert_eq!(Entry { count: u32::MAX, ..fine }.over(limits), ["count over max"]);
        assert_eq!(Entry { instances: 65_537, ..fine }.over(limits), ["instances"]);
        assert_eq!(Entry { product: (1 << 26) + 1, ..fine }.over(limits), ["vertices x instances"]);
        assert_eq!(Entry { count: 4097, ..fine }.over(limits), ["count over max"]);
        let ones = Entry { vertices: u32::MAX, instances: u32::MAX, product: u32::MAX, all_ones: 1, ..fine };
        assert_eq!(ones.over(limits), ["instances", "vertices x instances", "all-ones record"]);
    }

    #[test]
    fn rate_limit_lets_through_most_a_window_and_counts_the_rest() {
        let mut r = RateLimit::new(3, Duration::from_secs(60));
        let t = Instant::now();
        assert_eq!(r.allow(t), Some(0));
        assert_eq!(r.allow(t), Some(0));
        assert_eq!(r.allow(t + Duration::from_secs(10)), Some(0));
        assert_eq!(r.allow(t + Duration::from_secs(20)), None);
        assert_eq!(r.allow(t + Duration::from_secs(59)), None);
        // A new window: the two held back are said with the first.
        assert_eq!(r.allow(t + Duration::from_secs(60)), Some(2));
        assert_eq!(r.allow(t + Duration::from_secs(61)), Some(0));
    }

    #[test]
    fn most_keeps_the_largest_values() {
        let mut m = Most::default();
        let a = Entry {
            vertices: 6,
            instances: 10,
            product: 60,
            count: 3,
            max: 64,
            read: 3,
            all_ones: 0,
            live: 3,
            counted: true,
        };
        let b = Entry {
            vertices: 4,
            instances: 900,
            product: 3600,
            count: u32::MAX,
            max: 16,
            read: 16,
            all_ones: 2,
            live: 14,
            counted: false,
        };
        m.add(&a, false);
        m.add(&b, true);
        assert_eq!(
            m,
            Most { executions: 2, vertices: 6, instances: 900, product: 3600, count: 3, max: 64, all_ones: 2, over: 1 }
        );
    }

    #[test]
    fn tags_are_the_first_six_digits() {
        assert_eq!(tag_of("b3ba0ef9ee352720"), 0xb3ba0e);
        assert_eq!(tag_of("000001ff"), 1);
        assert_eq!(tag_of("zz"), 0);
        assert_eq!(tag_of(""), 0);
    }

    #[test]
    fn clamp_refuses_what_one_dispatch_or_the_scratch_cannot_take() {
        assert!(!refuses(20, 4096));
        assert!(!refuses(16, 65_536));
        assert!(refuses(20, 65_536), "1.25 MB of records");
        assert!(!refuses(12, 87_381));
        assert!(refuses(12, 87_382));
        assert!(refuses(4, CLAMP_MOST_RECORDS + 1));
        assert!(refuses(20, u32::MAX));
    }

    #[test]
    fn minute_line_puts_the_largest_first() {
        let mut most = HashMap::new();
        most.insert("[vertex a]".to_owned(), Most { executions: 1, product: 10, ..Default::default() });
        most.insert("[vertex b]".to_owned(), Most { executions: 2, product: 99, ..Default::default() });
        let line = minute_line(&most, 3);
        assert!(line.starts_with("args check: largest since the start, 2 programs, 3 checks not made; [vertex b]"), "{line}");
        assert!(line.find("[vertex b]") < line.find("[vertex a]"));
    }
}
