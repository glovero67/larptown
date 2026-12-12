//! Opt-in checks of the indirect draw records the title's own passes write,
//! for the rare device hang at an indirect draw (`LARP_ARGS_CHECK`). Off,
//! nothing here runs: every entry point returns at its first switch read.
//!
//! `LARP_ARGS_CHECK=<hash,hash,... | all>`: before each indirect draw or
//! mesh dispatch of a listed program (any of its stages' hashes, or a
//! prefix of eight digits or more), one group reads the records the
//! execution will read (`crate::indirect::record_check_draws`) and writes
//! eight words into a ring of the list's own, in memory the CPU maps. Once
//! the list has run (its landing, `crate::host` `read_backs`), each entry
//! is read: a WARN for a record over the bounds (instances over
//! `LARP_ARGS_CHECK_INST`, 65,536 by default; vertices times instances
//! over `LARP_ARGS_CHECK_PRIMS`, 2^26 by default; a count over `max`), at
//! most [`WARNS_A_MINUTE`] lines a minute, and once a minute an INFO line
//! of the largest values seen per program.
//!
//! `LARP_DRAW_CLAMP=<hash,hash,... | all>` changes what runs: a listed
//! program's draw and mesh records are clamped on the card into the list's
//! scratch buffer before they run (`crate::indirect::bound_records`):
//! instances at most `LARP_DRAW_CLAMP_INST` (262,144 by default), an
//! all-ones instance count or a vertex count of 2^23 or more runs empty,
//! vertices times instances at most 2^26, records past the count up to
//! `max` zeroed, and the list's budget. The records changed are an INFO
//! line ([`clamp_landed`]).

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

/// A program's tag for the clamp's budget word 11: the first four digits of
/// its first stage's hash. The program is kept by tag for the report.
pub(crate) fn clamp_tag(p: &HostPipeline) -> u32 {
    let tag = tag_of(p.stages.first().map_or("", |s| s.shader.hash.as_str()));
    let mut tags = TAGS.lock().unwrap_or_else(|e| e.into_inner());
    tags.get_or_insert_with(HashMap::new).entry(tag).or_insert_with(|| p.name.clone());
    tag
}

/// The first four hex digits of `hash`, as a number (0 if they are not).
pub(crate) fn tag_of(hash: &str) -> u32 {
    hash.get(..4).and_then(|h| u32::from_str_radix(h, 16).ok()).unwrap_or(0)
}

static TAGS: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);

/// Records the clamp changed since the start, and the reports of them.
static CLAMPED: AtomicU64 = AtomicU64::new(0);
static CLAMP_LINES: Mutex<RateLimit> = Mutex::new(RateLimit::new(WARNS_A_MINUTE, Duration::from_secs(60)));

/// A list's run of the clamp changed `changed` records (budget word 10),
/// one of them of the program tagged `tag` (word 11): an INFO line, at most
/// [`WARNS_A_MINUTE`] a minute.
pub(crate) fn clamp_landed(changed: u32, tag: u32) {
    if changed == 0 {
        return;
    }
    let total = CLAMPED.fetch_add(u64::from(changed), Ordering::Relaxed) + u64::from(changed);
    let Some(held) = CLAMP_LINES.lock().unwrap_or_else(|e| e.into_inner()).allow(Instant::now()) else {
        return;
    };
    let program = TAGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|t| t.get(&tag).cloned())
        .unwrap_or_else(|| "?".to_owned());
    tracing::info!(
        "draw clamp: {changed} records changed in one list (one of program tag {tag:04x} {program}); {total} since the \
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
    pub(crate) fn take(&mut self, p: &HostPipeline, kind: u32, stride: u32) -> Option<u64> {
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
        self.checked.push(Checked { program: p.name.clone(), kind, stride });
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
            let mut words = [0u32; ENTRY_WORDS];
            for (k, w) in words.iter_mut().enumerate() {
                // SAFETY: the ring holds RING_ENTRIES entries; the list that
                // wrote them has run.
                *w = unsafe { (data as *const u32).add(i * ENTRY_WORDS + k).read_volatile() };
            }
            seen.push((c, Entry::from_words(words)));
        }
        report(seen);
    }

    /// The list is reset: nothing it checked is read any more.
    pub(crate) fn clear(&mut self) {
        self.checked.clear();
    }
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
}

impl Entry {
    fn from_words(w: [u32; ENTRY_WORDS]) -> Entry {
        Entry {
            vertices: w[0],
            instances: w[1],
            product: w[2],
            count: w[3],
            max: w[4],
            read: w[5],
            all_ones: w[6],
            live: w[7],
        }
    }

    fn has_count(&self) -> bool {
        self.count != u32::MAX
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
                "args check: indirect {} kind {} stride {} over the bounds ({}): count {} max {} read {}, largest \
                 vertices {} instances {} vertices x instances {}, all-ones records {}, drawing records {}{}",
                c.program,
                c.kind,
                c.stride,
                why.join(", "),
                if e.has_count() { e.count.to_string() } else { "none".to_owned() },
                e.max,
                e.read,
                e.vertices,
                e.instances,
                e.product,
                e.all_ones,
                e.live,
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
        let fine = Entry { vertices: 6, instances: 300, product: 1800, count: 40, max: 4096, read: 40, all_ones: 0, live: 40 };
        assert!(fine.over(limits).is_empty());
        let no_count = Entry { count: u32::MAX, max: 1, ..fine };
        assert!(no_count.over(limits).is_empty(), "no count buffer is not a count over max");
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
        let a = Entry { vertices: 6, instances: 10, product: 60, count: 3, max: 64, read: 3, all_ones: 0, live: 3 };
        let b = Entry { vertices: 4, instances: 900, product: 3600, count: u32::MAX, max: 16, read: 16, all_ones: 2, live: 14 };
        m.add(&a, false);
        m.add(&b, true);
        assert_eq!(
            m,
            Most { executions: 2, vertices: 6, instances: 900, product: 3600, count: 3, max: 64, all_ones: 2, over: 1 }
        );
    }

    #[test]
    fn tags_are_the_first_four_digits() {
        assert_eq!(tag_of("b3ba0ef9ee352720"), 0xb3ba);
        assert_eq!(tag_of("0001ffff"), 1);
        assert_eq!(tag_of("zz"), 0);
        assert_eq!(tag_of(""), 0);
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
