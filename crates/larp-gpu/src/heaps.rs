//! Host buffers cut from heaps of ours, for the buffers a frame makes and
//! lets go.
//!
//! A committed buffer is an allocation of the graphics kernel's on
//! Microsoft's runtime (`crate::made`): made and freed every frame by the
//! hundred, they keep the card at paging work. A placed buffer is a piece of
//! a heap that stays: making one maps nothing, and letting it go gives its
//! piece back for the next. vkd3d-proton cuts its buffers so by itself.
//!
//! A piece is whole multiples of 64 KiB, the alignment D3D12 places a
//! buffer on; it is given back when the host destroys the buffer, by a
//! private-data object of the buffer's that the host releases then (as
//! `crate::host`'s `Gone`). The layer lets a buffer go only once the
//! submissions that name it have finished (`crate::host::retire`, a list's
//! reset), so a piece is never taken again while the card may use it.
//!
//! What a piece holds when it is taken again is what the buffer before it
//! held: a committed buffer starts zeroed, a placed one does not. So only
//! buffers whose taker writes every byte it reads later are cut here: upload
//! memory the CPU fills, read-back buffers a copy fills, ray tracing's
//! structures, scratch, decoded inputs, instance arrays and compacted sizes
//! (zeroed by their maker), and a list's indirect arguments. Host copies of
//! title memory, which are read where nothing was written, stay committed
//! (the fed graphics heap's is placed over a heap of its own, new and
//! zeroed: `Host::uav_buffer_in_heap`).
//!
//! A piece may also be taken with no buffer in it ([`Tiles`]): the memory
//! that tiles of a reserved buffer are mapped to, ray tracing's structure
//! memory and positions' pool (`crate::sparse`), whose takers write every
//! byte before it is read too.
//!
//! **Heaps go back.** A piece is taken from the fullest heap that has room
//! for it, so that pieces gather in few heaps and the others empty. A heap
//! with every piece free is released, but for one spare of each kind kept
//! empty for the next buffers: made and let go every frame, they would
//! otherwise make and release a heap at the boundary, also while the card's
//! use is past the layer's target, where it stays on a small card. So
//! memory the reserved buffers give back is the card's again, but for one
//! heap. A heap's number stays its own while it lives (pieces name it); a released
//! one's number is taken by the next heap made. Releasing is safe once every
//! piece is free: a buffer's piece is given back when the host destroys the
//! buffer, and a [`Tiles`] only once no tile is mapped to it and no
//! submission may use it. Heaps of the card's memory the CPU maps (unless
//! `LARP_HEAP_HOLD=0`), and with
//! `LARP_HEAP_HOLD=1` those of the PC's memory, are never released
//! ([`held`]).
//!
//! **`LARP_HEAP_KEEP=1`** (off by default) changes that for the heaps in
//! the PC's memory (upload, read-back, shared) and the card's memory the CPU
//! maps (`LARP_MAPPED_PLACED=1`'s): a thread of the layer's
//! makes the next ones ahead and touches their pages, woken as soon as a
//! take uses a spare, keeping more spares of a kind whose takes outran it,
//! and an empty one stays for a minute at least ([`start_keeper`]): no title
//! or submitting thread makes such a heap or faults in its fresh pages.
//! Three of the four frames of 300 ms or more in a 2.8 h session fell where
//! such a heap was made.
//!
//! **The lock.** `POOLS` protects the table of heaps and their free pieces.
//! The driver call that makes a heap is made with no lock held; the heap is
//! installed under the lock afterwards, its number looked for again there
//! ([`take`]). A heap is released after the lock is let go ([`put_back`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's size, and the largest buffer cut from one (larger ones are
/// committed, as before).
const HEAP: u64 = 128 << 20;
const MOST: u64 = 32 << 20;

/// The size of a heap of `kind`: [`HEAP`], but for the card's own memory
/// with `LARP_CARD_HEAP_MB` ([`card_heap`]).
fn heap_len(kind: Kind) -> u64 {
    if kind == Kind::Card { card_heap() } else { HEAP }
}

/// `LARP_CARD_HEAP_MB=<n>`: the size of a heap of [`Kind::Card`] (ray
/// tracing's pieces, geometry and structure tiles, indirect arguments), in
/// MB, from [`MOST`] to 1 GB; [`HEAP`] when unset. Smaller heaps leave less
/// free space stranded in partly used heaps as ray tracing and geometry
/// churn while driving, for more heap creations.
fn card_heap() -> u64 {
    static LEN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LEN.get_or_init(|| {
        let len = parse_card_heap(std::env::var("LARP_CARD_HEAP_MB").ok().as_deref());
        if len != HEAP {
            tracing::info!(mb = len >> 20, "heaps of placed buffers on the card: this size each (LARP_CARD_HEAP_MB)");
        }
        len
    })
}

/// `LARP_CARD_HEAP_MB`'s value in bytes, between [`MOST`] and 1 GB;
/// [`HEAP`] when unset or not a number.
fn parse_card_heap(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(HEAP, |mb| (mb.min(1 << 10) << 20).clamp(MOST, 1 << 30))
}

/// `LARP_HEAP_TRIM`: heaps of the card's own memory released past the
/// card's target with no spare kept, so far ([`put_back`]).
static TRIMMED: AtomicU64 = AtomicU64::new(0);

/// The card's own heaps of placed buffers: count, bytes, free bytes in
/// them, and heaps [`TRIMMED`]; for the memory line (`crate::hostmem`).
pub(crate) fn card_heaps() -> [u64; 4] {
    let pools = pools();
    let pool = &pools[Kind::Card as usize];
    let (mut count, mut bytes, mut free) = (0u64, 0u64, 0u64);
    for h in pool.heaps.iter().flatten() {
        count += 1;
        bytes += h.len;
        free += h.free.bytes;
    }
    [count, bytes, free, TRIMMED.load(Ordering::Relaxed)]
}

/// The piece a buffer of `size` bytes takes (whole 64 KiB steps); `None`
/// where it is larger than [`MOST`] (the caller commits it).
fn piece_len(size: u64) -> Option<u64> {
    let len = size.max(1).next_multiple_of(STEP);
    (len <= MOST).then_some(len)
}
/// What a buffer is placed on (`D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`).
const STEP: u64 = 64 << 10;

/// Where a buffer's memory is and how it is reached.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Kind {
    /// The card's memory; shaders may write it.
    Card = 0,
    /// Upload memory, mapped for writing.
    Upload = 1,
    /// Read-back memory.
    ReadBack = 2,
    /// System memory the CPU maps (write-back) and shaders read and write
    /// (`Host::shared_buffer`'s).
    Shared = 3,
    /// The card's memory the CPU maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`,
    /// write-combined) and shaders read and write
    /// (`Host::card_mapped_buffer_as`'s, `LARP_MAPPED_PLACED=1`).
    Mapped = 4,
}

/// The kinds.
const KINDS: usize = 5;

impl Kind {
    /// Where its heaps lie, for `crate::hostmem`.
    fn place(self) -> crate::hostmem::Place {
        if self.on_card() { crate::hostmem::Place::Card } else { crate::hostmem::Place::Pc }
    }

    /// Its heaps are in the card's memory.
    fn on_card(self) -> bool {
        matches!(self, Kind::Card | Kind::Mapped)
    }
}

struct Heap {
    heap: ID3D12Heap,
    /// Its size ([`heap_len`]).
    len: u64,
    free: Free,
    /// `LARP_HEAP_KEEP`: since when every piece is free.
    empty_since: Option<Instant>,
    /// The GPU address of its start (0 where unknown): said at its release.
    va: u64,
}

impl Heap {
    fn empty(&self) -> bool {
        self.free.empty(self.len)
    }
}

/// A heap's free pieces, apart from the heap (no device needed to test them).
struct Free {
    /// Offset to length, none touching another.
    pieces: BTreeMap<u64, u64>,
    /// Their bytes.
    bytes: u64,
}

impl Free {
    /// A new heap of `size` bytes, every piece free.
    fn all(size: u64) -> Free {
        Free {
            pieces: BTreeMap::from([(0, size)]),
            bytes: size,
        }
    }

    /// A new heap of `size` bytes whose first piece, `len` bytes at 0, is taken.
    fn first_taken(size: u64, len: u64) -> Free {
        let mut pieces = BTreeMap::new();
        if size > len {
            pieces.insert(len, size - len);
        }
        Free {
            pieces,
            bytes: size - len,
        }
    }

    /// The first free piece at least `len` long: its offset and length.
    fn fit(&self, len: u64) -> Option<(u64, u64)> {
        self.pieces
            .iter()
            .find(|&(_, &n)| n >= len)
            .map(|(&at, &n)| (at, n))
    }

    /// `len` bytes taken from the front of the free piece of `n` at `at` ([`Free::fit`]'s).
    fn take(&mut self, at: u64, n: u64, len: u64) {
        self.pieces.remove(&at);
        if n > len {
            self.pieces.insert(at + len, n - len);
        }
        self.bytes -= len;
    }

    /// A piece free again: joined with the free pieces beside it.
    fn give_back(&mut self, mut at: u64, mut len: u64) {
        self.bytes += len;
        if let Some((&before, &n)) = self.pieces.range(..at).next_back()
            && before + n == at
        {
            self.pieces.remove(&before);
            at = before;
            len += n;
        }
        if let Some(&n) = self.pieces.get(&(at + len)) {
            self.pieces.remove(&(at + len));
            len += n;
        }
        self.pieces.insert(at, len);
    }

    /// Every piece of a heap of `size` bytes is free.
    fn empty(&self, size: u64) -> bool {
        self.bytes == size
    }
}

#[derive(Default)]
struct Pool {
    /// By number; `None`: released, the number free for the next heap made.
    heaps: Vec<Option<Heap>>,
    /// Said once: no more heaps of this kind can be made.
    refused: bool,
}
// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Pool {}

static POOLS: Mutex<[Pool; KINDS]> = Mutex::new([
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
]);

/// Buffers placed, buffers given back, pieces lost (a buffer that took no
/// private data), heaps released.
static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn pools() -> std::sync::MutexGuard<'static, [Pool; KINDS]> {
    POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A piece of `len` bytes of a heap of `kind`: the heap, its number and the
/// offset. Taken from the fullest heap with a free piece that long (module
/// comment, "Heaps go back"), first fit within it; a heap is made when none
/// has room.
///
/// `POOLS` protects the table only: the heap is made with no lock held, so
/// that a creation (a driver call of 128 MiB) never holds up the buffers the
/// host gives back ([`put_back`]) or another take that finds room. The made
/// heap is then installed under the lock, in a free number looked for again
/// (one may have been released meanwhile), with its first piece cut from it.
/// A heap is in `POOLS` only once installed, so nothing cuts from it or
/// releases it before. Two takes short of room at once make a heap each; one
/// that empties goes by the rule for empty heaps, as any other.
///
/// `LARP_HEAP_KEEP`: a take short of room while a heap of the kind is being
/// made (by the keeper or another take, [`MAKING`]) waits for it, up to
/// [`HEAP_WAIT`], and looks again, instead of making one more: 17 of the
/// title's threads short of upload memory at once made 17 heaps of 128 MB in
/// one frame (2.2 GB, 13.8 s of creations together, 1.7 s of frame).
#[track_caller]
fn take(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    let kept = kind != Kind::Card && keep();
    if kept {
        static KEEPER: std::sync::Once = std::sync::Once::new();
        KEEPER.call_once(|| start_keeper(device));
    }
    let mut waits = 0;
    let (behind, making) = loop {
        let mut pools = pools();
        if kept && waits < WAITS_MOST && MAKING[kind as usize].load(Ordering::Relaxed) > 0 && !fits(&pools[kind as usize], len) {
            waits += 1;
            let at = crate::slowframe::on().then(Instant::now);
            let waited = MADE
                .wait_timeout_while(pools, HEAP_WAIT, |p| {
                    MAKING[kind as usize].load(Ordering::Relaxed) > 0 && !fits(&p[kind as usize], len)
                })
                .unwrap_or_else(|e| e.into_inner());
            drop(waited);
            if let Some(at) = at {
                crate::slowframe::made_many(crate::slowframe::Made::HeapWait, 1, 0, at.elapsed());
            }
            continue;
        }
        let pool = &mut pools[kind as usize];
        let fullest = pool
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let h = h.as_ref()?;
                let (at, n) = h.free.fit(len)?;
                Some((h.free.bytes, i, at, n))
            })
            .min_by_key(|&(free, ..)| free);
        if let Some((_, i, at, n)) = fullest
            && let Some(h) = pool.heaps[i].as_mut()
        {
            h.free.take(at, n, len);
            let heap = h.heap.clone();
            // `LARP_HEAP_KEEP`: a spare taken into use is made again now,
            // not at the keeper's next look.
            if kept && !FAILED[kind as usize].load(Ordering::Relaxed) {
                let empty = empty_heaps(pool);
                if near_miss(empty, spares(kind)) {
                    RAISED_AT.lock().unwrap_or_else(|e| e.into_inner())[kind as usize] = Some(Instant::now());
                }
                if wants_spare(empty, spares(kind)) {
                    wake_keeper();
                }
            }
            return Some((heap, i, at));
        }
        if pool.refused {
            return None;
        }
        // (The first heap of a kind is made here: the keeper makes heaps
        // only of kinds taken from.)
        let behind = kept && !FAILED[kind as usize].load(Ordering::Relaxed) && pool.heaps.iter().flatten().next().is_some();
        break (behind, kept.then(|| Making::start(kind)));
    };
    if kept {
        USED[kind as usize].store(true, Ordering::Relaxed);
    }
    if behind {
        // The keeper is behind: the heaps it keeps empty did not last until
        // its next one. It keeps one more of the kind from now on.
        keeper_behind(kind);
    }
    let mut heap: Option<ID3D12Heap> = None;
    let made = crate::slowframe::timed(
        if kind.on_card() { crate::slowframe::Made::Heap } else { crate::slowframe::Made::PcHeap },
        heap_len(kind),
        // SAFETY: plain creation.
        || unsafe { device.CreateHeap(&heap_desc(kind), &mut heap) },
    );
    let Some(heap) = made.ok().and(heap) else {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        if !pool.refused {
            pool.refused = true;
            tracing::warn!(kind = kind as usize, "no heap for placed buffers: buffers of this kind are committed from now on");
        }
        return None;
    };
    let va = made_heap(device, kind, &heap);
    let made = Heap {
        heap: heap.clone(),
        len: heap_len(kind),
        free: Free::first_taken(heap_len(kind), len),
        empty_since: None,
        va,
    };
    let number = install(kind, made);
    // (Its waiters look again now.)
    drop(making);
    Some((heap, number, 0))
}

/// Heaps of each kind being made (by a take or the keeper), changed under
/// `POOLS`'s lock; [`MADE`] tells the takes waiting for one.
static MAKING: [AtomicU32; KINDS] = [const { AtomicU32::new(0) }; KINDS];

/// Told when a heap of any kind was made (or could not be).
static MADE: std::sync::Condvar = std::sync::Condvar::new();

/// The longest a take waits for a heap another is making: one was seen to
/// take 1.5 s with 17 made at once.
const HEAP_WAIT: Duration = Duration::from_secs(2);

/// The most waits of one take before it makes a heap itself.
const WAITS_MOST: u32 = 4;

/// A heap of a kind being made, counted in [`MAKING`] until dropped (with
/// `POOLS`'s lock not held: it takes it).
struct Making(Kind);

impl Making {
    /// Counted; called with `POOLS`'s lock held.
    fn start(kind: Kind) -> Making {
        MAKING[kind as usize].fetch_add(1, Ordering::Relaxed);
        Making(kind)
    }
}

impl Drop for Making {
    fn drop(&mut self) {
        let pools = pools();
        MAKING[self.0 as usize].fetch_sub(1, Ordering::Relaxed);
        drop(pools);
        MADE.notify_all();
    }
}

/// Whether some heap of `pool` has a free piece of `len` bytes.
fn fits(pool: &Pool, len: u64) -> bool {
    pool.heaps.iter().flatten().any(|h| h.free.fit(len).is_some())
}

/// The description of a heap of `kind`.
fn heap_desc(kind: Kind) -> D3D12_HEAP_DESC {
    D3D12_HEAP_DESC {
        SizeInBytes: heap_len(kind),
        Properties: match kind {
            Kind::Card => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Kind::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            Kind::ReadBack => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            Kind::Mapped => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
            Kind::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    }
}

/// A heap of `kind` just made: counted, its residency and name set, and
/// said with its GPU addresses (once a heap: a page fault's address then
/// has an owner). Its address (0 where unknown).
#[track_caller]
fn made_heap(device: &ID3D12Device, kind: Kind, heap: &ID3D12Heap) -> u64 {
    crate::made::at("heap of placed buffers", heap_len(kind));
    crate::hostmem::heap_of_pieces(kind.place(), heap_len(kind));
    crate::residency::set_heap(
        device,
        heap,
        match kind {
            Kind::Card => crate::residency::Priority::Critical,
            // As `Host::card_mapped_buffer_as`'s committed buffers.
            Kind::Mapped => crate::residency::Priority::Elevated,
            _ => crate::residency::Priority::Low,
        },
    );
    let va = heap_va(device, kind, heap).unwrap_or(0);
    crate::host::name(heap, || format!("a heap of placed buffers, kind {} at {va:#x}", kind as usize));
    tracing::info!(kind = kind as usize, "heap of placed buffers made: {va:#x}..{:#x}", va + heap_len(kind));
    va
}

/// The GPU address of `heap`'s start: that of a buffer placed at 0 for it
/// and let go.
fn heap_va(device: &ID3D12Device, kind: Kind, heap: &ID3D12Heap) -> Option<u64> {
    let state = match kind {
        Kind::Upload => D3D12_RESOURCE_STATE_GENERIC_READ,
        Kind::ReadBack => D3D12_RESOURCE_STATE_COPY_DEST,
        Kind::Card | Kind::Shared | Kind::Mapped => D3D12_RESOURCE_STATE_COMMON,
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: STEP,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a buffer at the start of a heap of ours, queried and dropped.
    unsafe {
        device.CreatePlacedResource(heap, 0, &desc, state, None, &mut buffer).ok()?;
        Some(buffer?.GetGPUVirtualAddress())
    }
}

/// `made` in its kind's table, in the first free number: the number.
fn install(kind: Kind, made: Heap) -> usize {
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    match pool.heaps.iter().position(Option::is_none) {
        Some(i) => {
            pool.heaps[i] = Some(made);
            i
        }
        None => {
            pool.heaps.push(Some(made));
            pool.heaps.len() - 1
        }
    }
}

/// `LARP_HEAP_KEEP=1`: heaps of the PC's memory (upload, read-back, shared)
/// and of the card's memory the CPU maps (`LARP_MAPPED_PLACED`'s) are made
/// ahead by a thread of their own, their pages touched there, and kept once
/// empty ([`start_keeper`]). Off by default.
fn keep() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| std::env::var("LARP_HEAP_KEEP").is_ok_and(|v| v.trim() == "1"))
}

/// Whether empty heaps of `kind` stay for the run, never released: those of
/// the card's memory the CPU maps (`LARP_MAPPED_PLACED`), and with
/// `LARP_HEAP_HOLD=1` (opt-in) those of the PC's memory too;
/// `LARP_HEAP_HOLD=0` holds none, as before (for a probe). A heap released
/// whole leaves 128 MB unmapped, where a late read of an address in it
/// faults; a piece of a heap that stays, taken again, only holds other
/// bytes. Their creations are what placing saves (the card-mapped copies of
/// a world load: 2,844 committed buffers in one 1.7 s frame), and holding
/// them costs the heaps of the largest use, no more.
fn held(kind: usize) -> bool {
    static HOLD: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    let hold = *HOLD.get_or_init(|| {
        let hold = match std::env::var("LARP_HEAP_HOLD").as_deref().map(str::trim) {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        };
        match hold {
            Some(true) => tracing::info!("LARP_HEAP_HOLD=1: empty heaps of placed buffers in the PC's memory stay for the run"),
            Some(false) => tracing::info!("LARP_HEAP_HOLD=0: empty heaps of the card's memory the CPU maps are released as before"),
            None => {}
        }
        hold
    });
    held_by(hold, kind)
}

/// [`held`] for the switch's word `hold` (`None` where it is not given).
fn held_by(hold: Option<bool>, kind: usize) -> bool {
    match hold {
        Some(true) => kind != Kind::Card as usize,
        Some(false) => false,
        None => kind == Kind::Mapped as usize,
    }
}

/// How long an empty heap of a kept kind is kept with `LARP_HEAP_KEEP`
/// before it goes, when another empty one stays.
const KEPT_EMPTY: Duration = Duration::from_secs(60);

/// How often the keeper looks at the heaps when no take wakes it.
const KEEPER_LOOKS: Duration = Duration::from_millis(100);

/// The PC-memory kinds the keeper looks after.
const KEPT_KINDS: [Kind; 4] = [Kind::Upload, Kind::ReadBack, Kind::Shared, Kind::Mapped];

/// The most empty heaps the keeper keeps of one kind ([`keeper_behind`]).
const SPARES_MOST: u32 = 3;

/// `LARP_HEAP_KEEP`: the empty heaps the keeper keeps per kind: one at
/// first, one more each time a take of the kind found none
/// ([`keeper_behind`]), up to [`SPARES_MOST`].
static SPARES: [AtomicU32; KINDS] = [const { AtomicU32::new(1) }; KINDS];

/// When each kind's spares were last raised ([`keeper_behind`]): after
/// [`QUIET`] with no raise they are one again ([`decayed`]), and the empty
/// heaps past it go by the rule for idle ones ([`release_idle`]).
static RAISED_AT: Mutex<[Option<Instant>; KINDS]> = Mutex::new([None; KINDS]);

/// How long a kind's spares stay raised with no take outrunning them or
/// coming near to ([`near_miss`]). A take of upload memory that found no
/// spare made its 128 MB heap on the submitting thread in 190 ms; a minute
/// after, the raised spare had gone again. At 300 s the raise of a 40-minute
/// drive went 5 min after it was made, and 6 and 26 min later a take waited
/// 116 and 619 ms (three takes) for the one spare being made again: an hour.
/// An extra spare is 128 MB of the PC's memory.
const QUIET: Duration = Duration::from_secs(3600);

/// Whether a take that left `empty` empty heaps of a kind with `spares`
/// used one of the spares raised past the first: the raise was needed, and
/// stays ([`decay`] counts from now).
fn near_miss(empty: usize, spares: usize) -> bool {
    spares > 1 && empty + 1 < spares
}

/// The spares of a kind last raised `since` ago.
fn decayed(spares: u32, since: Duration) -> u32 {
    if since >= QUIET { 1 } else { spares }
}

/// The kinds a take of `LARP_HEAP_KEEP` asked for: the keeper makes heaps
/// ahead only of those, not of kinds the run never uses.
static USED: [AtomicBool; KINDS] = [const { AtomicBool::new(false) }; KINDS];

/// The kinds of which the keeper could not make a heap: it makes no more of
/// them, and takes no longer raise their spares or wake it for them.
static FAILED: [AtomicBool; KINDS] = [const { AtomicBool::new(false) }; KINDS];

/// The keeper's look at `kind`'s spares: back to one after [`QUIET`].
fn decay(kind: Kind, now: Instant) {
    let mut raised = RAISED_AT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(at) = raised[kind as usize] else { return };
    let was = SPARES[kind as usize].load(Ordering::Relaxed);
    let now_spares = decayed(was, now.saturating_duration_since(at));
    if now_spares != was {
        SPARES[kind as usize].store(now_spares, Ordering::Relaxed);
        raised[kind as usize] = None;
        tracing::info!(
            kind = kind as usize,
            "LARP_HEAP_KEEP: no take outran the keeper for {} s: one empty heap of the kind is kept again",
            QUIET.as_secs()
        );
    }
}

fn spares(kind: Kind) -> usize {
    SPARES[kind as usize].load(Ordering::Relaxed) as usize
}

/// The spares after one more was found missing.
fn raised(spares: u32) -> u32 {
    (spares + 1).min(SPARES_MOST)
}

/// Whether a kind with `empty` empty heaps needs another made to have
/// `spares`.
fn wants_spare(empty: usize, spares: usize) -> bool {
    empty < spares
}

/// The empty heaps of `pool`.
fn empty_heaps(pool: &Pool) -> usize {
    pool.heaps.iter().flatten().filter(|h| h.empty()).count()
}

/// The keeper's thread, for [`wake_keeper`].
static KEEPER_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

/// Has the keeper look now (its spare was taken into use).
fn wake_keeper() {
    if let Some(keeper) = KEEPER_THREAD.get() {
        keeper.unpark();
    }
}

/// A take of `kind` found no room and makes a heap itself: the keeper keeps
/// one more empty heap of the kind from now on (said when that changes), and
/// looks now. Not of the card's memory the CPU maps: its spare is the card's
/// memory, near its budget at 4K, so one stays the most.
fn keeper_behind(kind: Kind) {
    if kind == Kind::Mapped {
        wake_keeper();
        return;
    }
    RAISED_AT.lock().unwrap_or_else(|e| e.into_inner())[kind as usize] = Some(Instant::now());
    let was = SPARES[kind as usize].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |s| Some(raised(s))).unwrap_or(1);
    if raised(was) != was {
        tracing::info!(
            kind = kind as usize,
            spares = raised(was),
            "LARP_HEAP_KEEP: a take made its own heap (the keeper was behind): more empty heaps of the kind are kept"
        );
    }
    wake_keeper();
}

/// The device, for the keeper's thread.
struct Device(ID3D12Device);
// SAFETY: D3D12 devices are free-threaded.
unsafe impl Send for Device {}

/// Starts the keeper of `LARP_HEAP_KEEP` (once, at the first heap of a
/// kept kind asked for): a thread that, every [`KEEPER_LOOKS`] and
/// whenever a take wakes it ([`wake_keeper`]: a spare was taken into use, or
/// a take found none), for each kind,
/// - makes heaps ahead until the kind has its spares empty ([`SPARES`],
///   back to one after [`QUIET`]; only of kinds taken from, [`USED`], and
///   none more of a kind it failed to make one of, [`FAILED`]), touches their pages
///   (one write per 4 KiB through a buffer over the whole heap, let go
///   after: [`touch`]) and installs them empty: the next heaps the buffers need are
///   there, made and faulted in, so the threads that take pieces (the
///   title's, the texture threads, the submitting one) make none and touch
///   no fresh page;
/// - releases empty heaps that have been empty for [`KEPT_EMPTY`] but for
///   the kind's spares, the most recently emptied.
///
/// [`put_back`] releases no heap of these kinds then. A heap a take still
/// has to make itself (the keeper behind) is made as before, and has the
/// keeper keep one more empty heap of the kind ([`keeper_behind`]): with one
/// spare looked at every 100 ms, a burst of texture uploads took the spare
/// and the next 128 MB heap was made on the submitting thread (107 ms).
fn start_keeper(device: &ID3D12Device) {
    let device = Device(device.clone());
    let started = std::thread::Builder::new().name("larp-heaps".into()).spawn(move || {
        let device = device;
        loop {
            for kind in KEPT_KINDS {
                decay(kind, Instant::now());
                // (Bounded: each heap made counts as empty until taken.)
                while needs_spare(kind) {
                    if !make_ahead(&device.0, kind) {
                        FAILED[kind as usize].store(true, Ordering::Relaxed);
                    }
                }
                release_idle(kind);
            }
            std::thread::park_timeout(KEEPER_LOOKS);
        }
    });
    match started {
        Ok(handle) => {
            let _ = KEEPER_THREAD.set(handle.thread().clone());
            tracing::info!(
                "LARP_HEAP_KEEP: heaps of placed buffers in the PC's memory (and the card's memory the CPU maps, \
                 LARP_MAPPED_PLACED) made ahead and touched by larp-heaps, one spare kept of each kind taken from \
                 (up to {SPARES_MOST} where takes outrun it, one again after {} s without; one at most of the \
                 card's), woken when a spare is taken, empty ones kept {} s",
                QUIET.as_secs(),
                KEPT_EMPTY.as_secs()
            );
        }
        Err(e) => tracing::warn!(error = %e, "LARP_HEAP_KEEP: no keeper thread: heaps are made and released as before"),
    }
}

/// Whether `kind` has fewer empty heaps than its spares (and may still make
/// heaps).
fn needs_spare(kind: Kind) -> bool {
    // (Not while a take makes one of the kind: that one may be the spare.)
    if !USED[kind as usize].load(Ordering::Relaxed)
        || FAILED[kind as usize].load(Ordering::Relaxed)
        || MAKING[kind as usize].load(Ordering::Relaxed) > 0
    {
        return false;
    }
    let pools = pools();
    let pool = &pools[kind as usize];
    !pool.refused && wants_spare(empty_heaps(pool), spares(kind))
}

/// A heap of `kind` made, touched and installed empty by the keeper;
/// `false` where none could be made (said once; the keeper makes no more of
/// the kind, takes still try).
fn make_ahead(device: &ID3D12Device, kind: Kind) -> bool {
    // Takes short of room meanwhile wait for it ([`take`]).
    let making = {
        let _pools = pools();
        Making::start(kind)
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { device.CreateHeap(&heap_desc(kind), &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        tracing::warn!(error = ?made.err(), kind = kind as usize, "LARP_HEAP_KEEP: no heap made ahead; takes make their own");
        return false;
    };
    let va = made_heap(device, kind, &heap);
    let _ = touch(device, kind, &heap);
    let len = heap_len(kind);
    install(kind, Heap { heap, len, free: Free::all(len), empty_since: Some(Instant::now()), va });
    drop(making);
    true
}

/// One write per 4 KiB page of `heap`, through a buffer over the whole of
/// it made for that and let go after: every page faulted in here, not where
/// a piece is first filled. Not kept: a live buffer over the heap would
/// contain every buffer placed in it, and the debug layer cannot tell which
/// of the two a shader's address is (its id 926, at each root view and
/// ray-tracing build of a shared buffer). Nothing where it cannot be placed
/// or mapped (the heap is kept untouched).
fn touch(device: &ID3D12Device, kind: Kind, heap: &ID3D12Heap) -> Option<()> {
    let state = match kind {
        Kind::Upload => D3D12_RESOURCE_STATE_GENERIC_READ,
        Kind::ReadBack => D3D12_RESOURCE_STATE_COPY_DEST,
        Kind::Card | Kind::Shared | Kind::Mapped => D3D12_RESOURCE_STATE_COMMON,
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: heap_len(kind),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data: *mut c_void = std::ptr::null_mut();
    // SAFETY: a buffer over a heap of ours that nothing else uses yet,
    // mapped whole; the writes are within its `heap_len(kind)` bytes.
    unsafe {
        device.CreatePlacedResource(heap, 0, &desc, state, None, &mut buffer).ok()?;
        let buffer = buffer?;
        buffer.Map(0, None, Some(&mut data)).ok()?;
        if data.is_null() {
            return None;
        }
        let bytes = data.cast::<u8>();
        for page in (0..heap_len(kind) as usize).step_by(4096) {
            bytes.add(page).write_volatile(0);
        }
        buffer.Unmap(0, None);
    }
    Some(())
}

/// Of the empty heaps `empty` (number, empty since), those to release at
/// `now`: empty for [`KEPT_EMPTY`], but for the `keep` emptied most
/// recently.
fn idle(empty: &[(usize, Instant)], keep: usize, now: Instant) -> Vec<usize> {
    let mut by_age = empty.to_vec();
    by_age.sort_by_key(|&(_, since)| std::cmp::Reverse(since));
    by_age
        .into_iter()
        .skip(keep)
        .filter(|&(_, since)| now.saturating_duration_since(since) >= KEPT_EMPTY)
        .map(|(i, _)| i)
        .collect()
}

/// `LARP_HEAP_KEEP`: the empty heaps of `kind` that have been empty for
/// [`KEPT_EMPTY`] go, but for the kind's spares, the most recently emptied.
fn release_idle(kind: Kind) {
    if held(kind as usize) {
        return;
    }
    let gone: Vec<Heap> = {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let now = Instant::now();
        let empty: Vec<(usize, Instant)> = pool
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, h)| h.as_ref().filter(|h| h.empty()).map(|h| (i, h.empty_since.unwrap_or(now))))
            .collect();
        idle(&empty, spares(kind).max(1), now).into_iter().filter_map(|i| pool.heaps[i].take()).collect()
    };
    // Dropped outside the lock: the host's release of the heaps.
    for h in gone {
        tracing::info!(kind = kind as usize, "heap of placed buffers released: {:#x}..{:#x}", h.va, h.va + h.len);
        crate::hostmem::heap_of_pieces_gone(kind.place(), h.len);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        drop(h);
    }
}

/// Gives a placed buffer's piece back ([`put_back`]), counted.
fn give(kind: usize, heap: usize, at: u64, len: u64) {
    put_back(kind, heap, at, len);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// A piece free again: joined with the free pieces beside it. A heap it
/// leaves empty is released unless it is its kind's spare (module comment,
/// "Heaps go back").
fn put_back(kind: usize, heap: usize, at: u64, len: u64) {
    // `LARP_HEAP_TRIM`: past the card's target no spare of the card's own
    // heaps is kept (asked before the lock: no lock of the budget's is
    // taken under it).
    let trim = kind == Kind::Card as usize && crate::cardmem::trim_now();
    let released: Vec<Heap> = {
        let mut pools = pools();
        let pool = &mut pools[kind];
        let Some(Some(h)) = pool.heaps.get_mut(heap) else { return };
        h.free.give_back(at, len);
        let emptied = h.empty();
        // `LARP_HEAP_KEEP`: a PC-memory heap stays; the keeper releases
        // those empty long enough ([`release_idle`]).
        // A held kind's heap stays whatever ([`held`]).
        if held(kind) || (kind != Kind::Card as usize && keep()) {
            if h.empty() {
                h.empty_since = Some(Instant::now());
            }
            return;
        }
        let other_empty = || pool.heaps.iter().enumerate().any(|(i, h)| i != heap && h.as_ref().is_some_and(Heap::empty));
        if trim && emptied {
            // Every empty heap of the kind goes, the spare too.
            pool.heaps.iter_mut().filter(|h| h.as_ref().is_some_and(Heap::empty)).filter_map(Option::take).collect()
        } else if emptied && other_empty() {
            pool.heaps[heap].take().into_iter().collect()
        } else {
            Vec::new()
        }
    };
    if trim && !released.is_empty() {
        TRIMMED.fetch_add(released.len() as u64, Ordering::Relaxed);
    }
    // Dropped outside the lock: the host's release of the heap.
    for h in released {
        let place = if kind == Kind::Card as usize || kind == Kind::Mapped as usize {
            crate::hostmem::Place::Card
        } else {
            crate::hostmem::Place::Pc
        };
        tracing::info!(kind, "heap of placed buffers released: {:#x}..{:#x}", h.va, h.va + h.len);
        crate::hostmem::heap_of_pieces_gone(place, h.len);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        drop(h);
    }
}

/// The piece a placed buffer lies in, given back when the host destroys the
/// buffer: private data of the buffer, a minimal COM object (its first
/// field the table of `IUnknown`'s three methods). Its bytes are counted in
/// `pool` (`crate::hostmem`) while it is taken.
#[repr(C)]
struct Piece {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: crate::hostmem::Pool,
    kind: Kind,
    heap: usize,
    at: u64,
    len: u64,
    /// Given back once every submission running when the host destroyed the
    /// buffer has finished (`crate::host::retire`), not at once: for takers
    /// that drop a buffer without retiring it ([`buffer_given_back_later`]).
    later: bool,
}

impl Piece {
    fn back(&self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        give(self.kind as usize, self.heap, self.at, self.len);
    }
}

/// A piece the host let go of, for `crate::host::retire`: given back when
/// dropped.
struct Later(Box<Piece>);

impl Drop for Later {
    fn drop(&mut self) {
        self.0.back();
    }
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Piece::query, add_ref: Piece::add_ref, release: Piece::release };

/// The key of a [`Piece`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x8f3a_2c51_6d0b_4e7a_9c14_5b2e_71d8_a6f3);

impl Piece {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Piece`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Piece::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        unsafe { &*this.cast::<Piece>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        let left = unsafe { &*this.cast::<Piece>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let piece = unsafe { Box::from_raw(this.cast::<Piece>()) };
            if piece.later {
                crate::host::retire(Later(piece));
            } else {
                piece.back();
            }
        }
        left
    }
}

/// A buffer of `size` bytes of `kind` for `pool`, placed in a heap of ours,
/// starting in `state` with `flags`; `None` where it is too large for one
/// or no heap can be made (the caller makes a committed one, as before).
/// Its bytes are not zeroed.
#[track_caller]
pub(crate) fn buffer(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    place(device, kind, pool, size, state, flags, false)
}

/// [`buffer`] for a taker that may drop the buffer while a running
/// submission still uses it, as a committed buffer may be dropped: its piece
/// is given back only once every submission running then has finished.
#[track_caller]
pub(crate) fn buffer_given_back_later(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    place(device, kind, pool, size, state, flags, true)
}

#[track_caller]
fn place(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
    later: bool,
) -> Option<ID3D12Resource> {
    let len = piece_len(size)?;
    let (heap, number, at) = take(device, kind, len)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a heap of ours and a piece of it nothing else lies in.
    let placed = crate::slowframe::timed(crate::slowframe::Made::Placed, len, || unsafe {
        device.CreatePlacedResource(&heap, at, &desc, state, None, &mut made)
    });
    let Some(buffer) = placed.as_ref().ok().and(made) else {
        give(kind as usize, number, at, len);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = ?placed.err(),
                size,
                kind = kind as usize,
                "a buffer could not be placed in a heap of ours: committed instead (said once)"
            );
        });
        return None;
    };
    let piece = Box::into_raw(Box::new(Piece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        kind,
        heap: number,
        at,
        len,
        later,
    }));
    // SAFETY: a COM object of ours, its first field its method table; the
    // `IUnknown` made here owns the reference it was made with.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: a plain call on a live buffer; the host takes a reference of
    // its own, and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // The piece is given back when `unknown` goes, right here: keep it
        // out of the heap instead, so that nothing else is placed in it
        // while this buffer lives.
        std::mem::forget(unknown);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    // Counted while taken; a lost piece stays counted, as it stays taken.
    crate::hostmem::piece(pool, kind.place(), len);
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// A piece of a heap of ours with no buffer placed in it: memory that tiles of a reserved
/// resource are mapped to (`crate::sparse`). Counted in its pool (`crate::hostmem`) while it is
/// held, and given back when it is dropped: its holder drops it only once no tile is mapped to
/// it and no submission that may use it is running, so a piece is never another buffer's while
/// the card may reach it through a mapping.
/// A piece that was one buffer's is another's only in a later submission: D3D12 needs no
/// aliasing barrier there ("the synchronization definition of ExecuteCommandLists is equivalent
/// to an aliasing barrier", `CreatePlacedResource`), and a buffer needs no initialization.
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    kind: Kind,
    pool: crate::hostmem::Pool,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on 64 KiB, a tile's size).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        put_back(self.kind as usize, self.number, self.at, self.len);
    }
}

/// A piece of `len` bytes (whole 64 KiB tiles, at most the largest piece a buffer is cut from)
/// of a heap of `kind` for `pool`, with no buffer in it; `None` where it is larger or no heap
/// has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(STEP) || len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    crate::hostmem::piece(pool, kind.place(), len);
    Some(Tiles { heap, number, at, len, kind, pool })
}

/// For the line of `crate::made`: buffers placed and given back since the
/// start, pieces lost, heaps held, heaps released since the start.
pub(crate) fn counts() -> [u64; 5] {
    let heaps = pools().iter().map(|p| p.heaps.iter().flatten().count() as u64).sum();
    [
        COUNT[0].load(Ordering::Relaxed),
        COUNT[1].load(Ordering::Relaxed),
        COUNT[2].load(Ordering::Relaxed),
        heaps,
        COUNT[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_heap_size_is_the_default_unless_a_number_and_stays_in_bounds() {
        assert_eq!(parse_card_heap(None), HEAP);
        assert_eq!(parse_card_heap(Some("off")), HEAP);
        assert_eq!(parse_card_heap(Some("-64")), HEAP);
        assert_eq!(parse_card_heap(Some(" 64 ")), 64 << 20);
        // Never under the largest piece, never over 1 GB.
        assert_eq!(parse_card_heap(Some("8")), MOST);
        assert_eq!(parse_card_heap(Some("0")), MOST);
        assert_eq!(parse_card_heap(Some("99999999999")), 1 << 30);
    }

    #[test]
    fn mapped_heaps_are_held_unless_the_switch_says_none() {
        let all = [Kind::Card, Kind::Upload, Kind::ReadBack, Kind::Shared, Kind::Mapped].map(|k| k as usize);
        assert_eq!(all.map(|k| held_by(None, k)), [false, false, false, false, true]);
        assert_eq!(all.map(|k| held_by(Some(true), k)), [false, true, true, true, true]);
        assert_eq!(all.map(|k| held_by(Some(false), k)), [false; 5]);
    }

    #[test]
    fn a_piece_is_whole_steps_up_to_the_largest() {
        assert_eq!(piece_len(0), Some(STEP));
        assert_eq!(piece_len(STEP + 1), Some(2 * STEP));
        assert_eq!(piece_len(MOST - 1), Some(MOST));
        assert_eq!(piece_len(MOST), Some(MOST));
        // Larger buffers are committed, not placed.
        assert_eq!(piece_len(MOST + 1), None);
    }

    /// A heap as large as its largest piece: that piece fills it and
    /// leaves no free piece behind.
    #[test]
    fn a_heap_filled_by_one_piece_is_empty_once_it_is_back() {
        let mut free = Free::first_taken(MOST, MOST);
        assert!(free.pieces.is_empty());
        assert!(!free.empty(MOST));
        assert_eq!(free.fit(STEP), None);
        free.give_back(0, MOST);
        assert!(free.empty(MOST));
        assert_eq!(free.pieces.iter().collect::<Vec<_>>(), [(&0, &MOST)]);
    }

    #[test]
    fn the_keeper_keeps_one_more_spare_each_time_it_was_behind_up_to_the_most() {
        assert_eq!(raised(1), 2);
        assert_eq!(raised(2), 3);
        assert_eq!(raised(SPARES_MOST), SPARES_MOST);
        // A kind with none empty: one is made ahead (once it was taken from).
        assert!(wants_spare(0, 1));
        assert!(!wants_spare(1, 1));
        assert!(wants_spare(1, 2));
        assert!(!wants_spare(3, 2));
    }

    #[test]
    fn a_take_into_a_raised_spare_keeps_the_raise() {
        // One spare: never a near miss.
        assert!(!near_miss(0, 1));
        // Two kept: the first taken into use leaves one empty, the raise
        // not touched yet; the second too leaves none.
        assert!(!near_miss(1, 2));
        assert!(near_miss(0, 2));
        assert!(near_miss(1, 3));
        assert!(!near_miss(2, 3));
    }

    #[test]
    fn raised_spares_are_one_again_after_a_quiet_spell() {
        assert_eq!(decayed(3, Duration::from_secs(10)), 3);
        assert_eq!(decayed(3, QUIET - Duration::from_millis(1)), 3);
        assert_eq!(decayed(3, QUIET), 1);
        assert_eq!(decayed(2, QUIET * 2), 1);
        assert_eq!(decayed(1, QUIET), 1);
    }

    #[test]
    fn idle_heaps_go_but_the_spares_most_recently_emptied() {
        let t0 = Instant::now();
        let t = |s: u64| t0 + Duration::from_secs(s);
        let empty = [(0, t(0)), (1, t(30)), (2, t(100)), (3, t(5))];
        let now = t(110);
        // One spare: the one emptied at 100 s stays; the rest have been
        // empty for 60 s or more and go.
        let mut gone = idle(&empty, 1, now);
        gone.sort_unstable();
        assert_eq!(gone, vec![0, 1, 3]);
        // At 80 s the one emptied at 30 s is not idle yet.
        let mut gone = idle(&empty, 1, t(80));
        gone.sort_unstable();
        assert_eq!(gone, vec![0, 3]);
        // Three spares: 100, 30 and 5 s stay; 0 s goes.
        assert_eq!(idle(&empty, 3, now), vec![0]);
        // None empty long enough.
        assert!(idle(&empty, 1, t(40)).is_empty());
        assert!(idle(&[], 1, now).is_empty());
    }

    #[test]
    fn a_heap_is_empty_only_after_its_last_piece_is_back() {
        let mut free = Free::first_taken(HEAP, STEP);
        let mut taken = vec![(0, STEP)];
        for len in [3 * STEP, 8 * STEP, 100 * STEP] {
            let (at, n) = free.fit(len).expect("room");
            free.take(at, n, len);
            taken.push((at, len));
        }
        // The rest of the heap, so that no byte is free.
        let (at, n) = free.fit(STEP).expect("room");
        free.take(at, n, n);
        taken.push((at, n));
        assert_eq!(free.bytes, 0);
        // Back out of order, the last one between two free pieces.
        for &i in &[0, 2, 4, 1] {
            let (at, len) = taken[i];
            free.give_back(at, len);
            assert!(!free.empty(HEAP));
        }
        let (at, len) = taken[3];
        free.give_back(at, len);
        assert!(free.empty(HEAP));
        assert_eq!(free.pieces.iter().collect::<Vec<_>>(), [(&0, &HEAP)]);
    }
}
