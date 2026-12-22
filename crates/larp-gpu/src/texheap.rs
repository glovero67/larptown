//! Host textures for the textures the title places, cut from heaps that
//! stay.
//!
//! A committed texture is an allocation of the graphics kernel's on
//! Microsoft's runtime, and the title places textures by the thousand a
//! second while it streams: a capture of a drive had 171,774 of them in
//! 150 s at 0.31 ms each on the title's render thread, 72% of the time of
//! its long frames. A texture placed in a heap that
//! is there already asks the kernel for nothing.
//!
//! The heaps and their pieces are D3D12 Memory Allocator's (`d3d12ma/`,
//! built by `build.rs`), behind the functions here: heaps of [`BLOCK`]
//! bytes in two pools of the layer's, by what they may hold
//! (`d3d12ma/shim.cpp` has why the pools are the layer's and their heaps of
//! one size), and a piece taken back when the host destroys the texture
//! placed in it (the piece is the texture's private data).
//!
//! Whether a heap may be made for a texture is the budget's word
//! (`crate::cardmem::may_grow`): while the card's use with one more heap is
//! at or under the target, it may; from there a texture takes free space of
//! the heaps there are, which `crate::mips` holds free by dropping kept
//! textures. A texture that finds no room there has a heap made all the
//! same, counted: it is one the title shows. A texture larger than a heap
//! has a heap of its own, counted.
//!
//! A texture that takes 128 KiB or less at the default 64 KiB is placed
//! on 4 KiB instead where the host allows it and it then takes less
//! (`d3d12ma/shim.cpp` `on_4k`): the title streams tens of thousands of
//! textures smaller than 64 KiB, and at the default each takes that. They
//! have heaps of their own, so that their coming and going leaves the
//! larger textures' heaps whole spaces.
//! Counted with the budget's line (`crate::cardmem`).
//!
//! The layer lets a texture go only once the submissions that name
//! it have finished, so a piece is not taken again while the card may use
//! it. A piece holds what the texture before it held: the levels a
//! placement shows are uploaded before they are read
//! (`crate::texevents`).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_STATES, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};
use windows::Win32::Foundation::S_OK;
use windows::core::{HRESULT, Interface};

unsafe extern "C" {
    fn larp_d3d12ma_create(
        device: *mut c_void,
        adapter: *mut c_void,
        block: u64,
        flags: u32,
        heaps: *mut *mut c_void,
    ) -> HRESULT;
    fn larp_d3d12ma_info_bytes(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        bytes: *mut u64,
    ) -> HRESULT;
    #[cfg(test)]
    fn larp_d3d12ma_info_key_equal(a: *const D3D12_RESOURCE_DESC, b: *const D3D12_RESOURCE_DESC) -> i32;
    #[cfg(test)]
    fn larp_d3d12ma_search_same(seed: u32, steps: u32, strategy: u32, failed: *mut u64) -> i32;
    fn larp_d3d12ma_texture(
        heaps: *mut c_void,
        device: *mut c_void,
        desc: *const D3D12_RESOURCE_DESC,
        state: i32,
        grow: i32,
        texture: *mut *mut c_void,
        bytes: *mut u64,
        how: *mut u32,
        saved: *mut u64,
        alloc_ns: *mut u64,
    ) -> HRESULT;
    fn larp_d3d12ma_spare(heaps: *mut c_void, pool: u32) -> HRESULT;
    fn larp_d3d12ma_drop_spares(heaps: *mut c_void);
    fn larp_d3d12ma_keep_empty(heaps: *mut c_void, keep: i32);
    fn larp_d3d12ma_spares(heaps: *mut c_void, has: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64);
    fn larp_d3d12ma_best_fit(heaps: *mut c_void, on: i32);
    fn larp_d3d12ma_drop_empty(heaps: *mut c_void);
}

/// `larp_d3d12ma_create`'s flags (`d3d12ma/shim.cpp`).
const INFO_CACHE: u32 = 1;
const NARROW_SEARCH: u32 = 2;

/// `LARP_TEXTURE_ALLOC_INFO_CACHE=1` (default off): what the device answers
/// for a description (`GetResourceAllocationInfo`) is asked once and kept,
/// for a texture's placing and for its bytes ([`allocation_bytes`]).
fn info_cache() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_TEXTURE_ALLOC_INFO_CACHE");
        if on {
            tracing::info!(
                "placed textures (LARP_TEXTURE_ALLOC_INFO_CACHE=1): the size the device answers for a \
                 description is asked once and kept"
            );
        }
        on
    })
}

/// `LARP_TEXHEAP_FAST_SEARCH=1` (default off): the allocator's last search
/// of a heap for a piece looks only in the free lists a piece of that size
/// can be in, not at every free block of the heap (`d3d12ma/`, larp's
/// patch). The piece found is the same.
fn narrow_search() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_TEXHEAP_FAST_SEARCH");
        if on {
            tracing::info!(
                "placed textures (LARP_TEXHEAP_FAST_SEARCH=1): a heap with no room is searched only where a \
                 piece of the size could be"
            );
        }
        on
    })
}

fn allocator_flags() -> u32 {
    u32::from(info_cache()) * INFO_CACHE | u32::from(narrow_search()) * NARROW_SEARCH
}

/// The size of a heap of the pools': textures of up to this are cut from
/// such heaps (the allocator's own default size for its heaps).
const BLOCK: u64 = 64 << 20;

/// The size of a heap of the pools ([`BLOCK`]), or `LARP_TEXHEAP_BLOCK_MB`
/// from 16 MB to 256 MB. Smaller heaps empty sooner, so less free space is
/// stranded in partly used heaps, for more heap creations; a texture larger
/// than a heap has one of its own.
pub(crate) fn block() -> u64 {
    static LEN: OnceLock<u64> = OnceLock::new();
    *LEN.get_or_init(|| parse_block(std::env::var("LARP_TEXHEAP_BLOCK_MB").ok().as_deref()))
}

/// `LARP_TEXHEAP_BLOCK_MB`'s value in bytes, between 16 MB and 256 MB;
/// [`BLOCK`] when unset or not a number.
fn parse_block(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(BLOCK, |mb| (mb.min(1 << 10) << 20).clamp(16 << 20, 256 << 20))
}

/// `LARP_HEAP_TRIM` (`crate::cardmem::heap_trim`): the pools' empty
/// heaps released and their heaps sorted fullest first, past the target,
/// at most this often, at a texture's placing.
const TRIM_EVERY: Duration = Duration::from_secs(1);

/// When the pools were last trimmed, in ms from [`TRIM_START`]; their trims.
static TRIMMED_AT: AtomicU64 = AtomicU64::new(0);
static TRIMS: AtomicU64 = AtomicU64::new(0);
static TRIM_START: OnceLock<std::time::Instant> = OnceLock::new();

/// `LARP_HEAP_TRIM`, past the target: the pools' empty heaps released,
/// their heaps sorted fullest first, at most every [`TRIM_EVERY`].
fn trim(allocator: &Allocator) {
    if !crate::cardmem::trim_now() {
        return;
    }
    let now = TRIM_START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + TRIM_EVERY.as_millis() as u64;
    let last = TRIMMED_AT.load(Ordering::Relaxed);
    if now < last + TRIM_EVERY.as_millis() as u64
        || TRIMMED_AT.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }
    // SAFETY: the allocator is live for the run.
    unsafe { larp_d3d12ma_drop_empty(allocator.0) };
    TRIMS.fetch_add(1, Ordering::Relaxed);
}

/// `LARP_HEAP_TRIM`'s trims of the pools so far.
pub(crate) fn trims() -> u64 {
    TRIMS.load(Ordering::Relaxed)
}

/// The allocator and its pools (the shim's `Heaps`), kept for the run.
struct Allocator(*mut c_void);
// SAFETY: D3D12 Memory Allocator's allocator is made for use from any
// thread (its own locks).
unsafe impl Send for Allocator {}
// SAFETY: as above.
unsafe impl Sync for Allocator {}

static ALLOCATOR: OnceLock<Option<Allocator>> = OnceLock::new();

fn allocator(host: &crate::host::Host) -> Option<&'static Allocator> {
    ALLOCATOR
        .get_or_init(|| {
            // SAFETY: plain queries and object creation; the allocator
            // holds the device and the adapter it is given.
            let made = unsafe {
                (|| -> windows::core::Result<Allocator> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?
                        .EnumAdapterByLuid(host.device.GetAdapterLuid())?;
                    let mut allocator = std::ptr::null_mut();
                    larp_d3d12ma_create(
                        host.device.as_raw(),
                        adapter.as_raw(),
                        block(),
                        allocator_flags(),
                        &mut allocator,
                    )
                    .ok()?;
                    Ok(Allocator(allocator))
                })()
            };
            match made {
                Ok(allocator) => {
                    if larp_core::switch::on("LARP_TEXHEAP_HOLD") {
                        // SAFETY: the allocator was just made.
                        unsafe { larp_d3d12ma_keep_empty(allocator.0, 1) };
                        tracing::info!("LARP_TEXHEAP_HOLD: the streamed textures' empty heaps are kept, not released");
                    }
                    if crate::cardmem::heap_trim() {
                        // SAFETY: the allocator was just made, no texture placed yet.
                        unsafe { larp_d3d12ma_best_fit(allocator.0, 1) };
                        tracing::info!("LARP_HEAP_TRIM: streamed textures placed best-fit; empty heaps released past the target");
                    }
                    tracing::info!(
                        "placed textures: host textures cut from D3D12 Memory Allocator's heaps of {} MB in the \
                         layer's pools, a heap made while the card's budget allows",
                        block() >> 20
                    );
                    Some(allocator)
                }
                Err(e) => {
                    tracing::error!(error = %e, "placed textures: no allocator for their host textures: none is made");
                    None
                }
            }
        })
        .as_ref()
}

/// A host texture of `desc` (the host's layout) in `state`, placed in a
/// piece of a heap of the allocator's (module comment: whether one may be
/// made for it). `None`, said once, if the allocator or the host refuses
/// it.
#[track_caller]
pub(crate) fn texture(
    host: &crate::host::Host,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let allocator = allocator(host)?;
    start_ahead(allocator);
    let mut texture = std::ptr::null_mut();
    let (mut bytes, mut how, mut saved, mut alloc_ns) = (0u64, 0u32, 0u64, 0u64);
    let grow = crate::cardmem::may_grow(block());
    if !grow {
        trim(allocator);
    }
    // For the slow frames' line: the time, and the heaps' bytes it made.
    let probe =
        crate::slowframe::on().then(|| (std::time::Instant::now(), self::bytes().map_or(0, |[heaps, _]| heaps)));
    // SAFETY: the allocator and the device are live; `desc` is a whole
    // description the caller holds; the out pointers are ours.
    let made = unsafe {
        larp_d3d12ma_texture(
            allocator.0,
            host.device.as_raw(),
            desc,
            state.0,
            grow.into(),
            &mut texture,
            &mut bytes,
            &mut how,
            &mut saved,
            &mut alloc_ns,
        )
    };
    if let Some((at, heaps)) = probe {
        let grown = self::bytes().map_or(0, |[now, _]| now.saturating_sub(heaps));
        let spent = at.elapsed();
        crate::slowframe::made(crate::slowframe::Made::Texture, grown, spent);
        // The allocator's part: its pool's lock and any heap it made.
        crate::slowframe::made(crate::slowframe::Made::TextureAlloc, grown, Duration::from_nanos(alloc_ns));
        // On the send path: a drain or a slot made for one.
        if crate::submitzones::submitting() {
            crate::slowframe::made(crate::slowframe::Made::TextureInSubmission, grown, spent);
        }
    }
    if made.is_err() || texture.is_null() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                error = %windows::core::Error::from(made),
                bytes,
                "placed textures: a host texture could not be placed in a heap: none is made (said once)"
            );
        });
        return None;
    }
    match how & 3 {
        1 => crate::cardmem::add(crate::cardmem::PAST_TARGET, 1),
        2 => crate::cardmem::add(crate::cardmem::OWN_HEAP, 1),
        _ => {}
    }
    crate::cardmem::add(crate::cardmem::PLACED, 1);
    if how & 4 != 0 {
        crate::cardmem::add(crate::cardmem::PLACED_SMALL, 1);
        crate::cardmem::add(crate::cardmem::PLACED_SMALL_SAVED, saved);
    }
    crate::made::at("texture placed in a heap", bytes);
    // SAFETY: a reference the call gave us.
    let texture = unsafe { ID3D12Resource::from_raw(texture) };
    // Held once here: what `crate::texreuse` measures a texture held by
    // one alone against.
    crate::texreuse::fresh(&texture);
    Some(texture)
}

/// The bytes a texture of `desc` takes, from the answers kept
/// (`LARP_TEXTURE_ALLOC_INFO_CACHE`): `None` without them, and the caller
/// asks the device.
pub(crate) fn allocation_bytes(host: &crate::host::Host, desc: &D3D12_RESOURCE_DESC) -> Option<u64> {
    if !info_cache() {
        return None;
    }
    let allocator = allocator(host)?;
    let mut bytes = 0u64;
    // SAFETY: the allocator and the device are live; `desc` is a whole
    // description; the out pointer is ours.
    let asked = unsafe { larp_d3d12ma_info_bytes(allocator.0, host.device.as_raw(), desc, &mut bytes) };
    (asked == S_OK).then_some(bytes)
}

/// Called by the allocator (`d3d12ma/`, larp's patch) for each heap one of
/// its pools makes or releases: said, so that the address of a page fault
/// in a released heap (a device-removal report names it by its pool's name)
/// can be laid beside the heaps' times. A few a minute while textures stream.
///
/// # Safety
///
/// `pool` is null or a string ending in 0.
#[unsafe(no_mangle)]
unsafe extern "C" fn larp_texheap_heap_event(made: i32, heap: *mut c_void, size: u64, pool: *const u16) {
    // SAFETY: as the function says.
    let pool = if pool.is_null() { String::new() } else { unsafe { windows::core::PCWSTR(pool).to_string() }.unwrap_or_default() };
    if made != 0 {
        tracing::info!(heap = ?heap, mb = size >> 20, pool, "textures' heap made");
    } else {
        tracing::info!(heap = ?heap, mb = size >> 20, pool, "textures' heap released");
    }
}

/// `LARP_TEXHEAP_AHEAD=1` (opt-in): each pool a texture was placed in keeps
/// a spare heap made ahead by the thread larp-texheap (`d3d12ma/shim.cpp`;
/// the pool's lock is not held while it is made). A texture that finds no
/// room in the pool's other heaps is placed in the spare, and the thread
/// makes the next: no heap is made on a texture's thread. Such a creation
/// took 100 to 123 ms at times in a drive at 11.5-12 GB of the card's
/// memory, a frame of 177 to 209 ms each. Spares are made while the budget
/// allows one more heap (`crate::cardmem::may_grow`) and released when the
/// use is past the target, so at most three heaps of [`BLOCK`] are held so.
/// A spare holds no piece: the pieces taken (`bytes`) do not count it.
fn ahead_wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_TEXHEAP_AHEAD"))
}

/// `LARP_TEXHEAP_AHEAD`: spares made, and spares released past the target.
static AHEAD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn start_ahead(allocator: &'static Allocator) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if !ahead_wanted() {
        return;
    }
    STARTED.call_once(|| {
        let started = std::thread::Builder::new().name("larp-texheap".into()).spawn(move || {
            let mut said = false;
            loop {
                let mut wait = Duration::from_millis(100);
                if !crate::cardmem::may_grow(0) {
                    let (mut has, mut taken) = (0u64, 0u64);
                    // SAFETY: the allocator is live for the run; the out
                    // pointers are ours.
                    unsafe { larp_d3d12ma_spares(allocator.0, &mut has, &mut taken) };
                    if has > 0 {
                        // SAFETY: as above.
                        unsafe { larp_d3d12ma_drop_spares(allocator.0) };
                        AHEAD[1].fetch_add(has, Ordering::Relaxed);
                    }
                } else {
                    for pool in 0..3 {
                        // (Under the target with one more heap: no release follows the making.)
                        if !crate::cardmem::may_grow(block()) {
                            break;
                        }
                        // SAFETY: the allocator is live for the run.
                        let made = unsafe { larp_d3d12ma_spare(allocator.0, pool) };
                        if made == S_OK {
                            AHEAD[0].fetch_add(1, Ordering::Relaxed);
                        } else if made.is_err() {
                            if !said {
                                said = true;
                                tracing::warn!(error = %windows::core::Error::from(made), "LARP_TEXHEAP_AHEAD: no heap made ahead (said once); tried again each second");
                            }
                            wait = Duration::from_secs(1);
                        }
                    }
                }
                std::thread::park_timeout(wait);
            }
        });
        match started {
            Ok(_) => tracing::info!(
                "LARP_TEXHEAP_AHEAD: a spare heap of {} MB made ahead by larp-texheap for each pool of textures while the budget allows one, released past the target",
                block() >> 20
            ),
            Err(e) => tracing::warn!(error = %e, "LARP_TEXHEAP_AHEAD: no thread: heaps are made where textures need them"),
        }
    });
}

/// `LARP_TEXHEAP_AHEAD`: the spares made, there now, taken by a texture,
/// and released past the target, so far; `None` when off.
pub(crate) fn ahead() -> Option<[u64; 4]> {
    if !ahead_wanted() {
        return None;
    }
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut has, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_spares(allocator.0, &mut has, &mut taken) };
    Some([AHEAD[0].load(Ordering::Relaxed), has, taken, AHEAD[1].load(Ordering::Relaxed)])
}

/// The bytes of the heaps on the card and, of them, those in pieces taken
/// (the allocator's own counts); `None` before the first texture. A piece
/// given back is free space of its heap, for the next texture: the heap
/// itself goes back to the system only when it is empty, so letting
/// textures go lowers the second figure and, as a rule, not the card's
/// memory in use.
pub(crate) fn bytes() -> Option<[u64; 2]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut heaps, mut taken) = (0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe { larp_d3d12ma_bytes(allocator.0, &mut heaps, &mut taken) };
    Some([heaps, taken])
}

/// The pools' heaps, their count and bytes, and the bytes of all the
/// allocator's heaps (the rest are heaps of one texture); `None` before
/// the first texture. A pass over the heaps: for a line, not a frame.
pub(crate) fn blocks() -> Option<[u64; 3]> {
    let allocator = ALLOCATOR.get()?.as_ref()?;
    let (mut count, mut pooled, mut all, mut taken) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the allocator is live for the run; the out pointers are ours.
    unsafe {
        larp_d3d12ma_blocks(allocator.0, &mut count, &mut pooled);
        larp_d3d12ma_bytes(allocator.0, &mut all, &mut taken);
    }
    Some([count, pooled, all])
}

#[cfg(test)]
mod tests {
    use super::{BLOCK, parse_block};

    /// The narrow search (`LARP_TEXHEAP_FAST_SEARCH`) finds the piece the
    /// released search finds, or none where that finds none: the same takes
    /// and gives in two blocks, one searched each way, with each strategy
    /// the pools use (the default, and least memory for `LARP_HEAP_TRIM`).
    #[cfg(windows)]
    #[test]
    fn the_narrow_search_finds_what_the_whole_search_finds() {
        // The allocator's `ALLOCATION_FLAG_STRATEGY_MIN_MEMORY` and `_MIN_TIME`.
        for strategy in [0u32, 0x1_0000, 0x2_0000] {
            for seed in 1..=8u32 {
                let mut failed = 0u64;
                // SAFETY: blocks of the allocator's own, no device; the out pointer is ours.
                let differed = unsafe { super::larp_d3d12ma_search_same(seed, 20_000, strategy, &mut failed) };
                assert_eq!(differed, 0, "strategy {strategy:#x}, seed {seed}");
                assert!(failed > 0, "strategy {strategy:#x}, seed {seed}: no take ran out of room");
            }
        }
    }

    /// The cache's key holds every field of a description: two that differ
    /// in any one are two keys.
    #[cfg(windows)]
    #[test]
    fn every_field_of_a_description_is_in_its_key() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        let base = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 512,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 10,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let equal = |a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC| {
            // SAFETY: two whole descriptions.
            unsafe { super::larp_d3d12ma_info_key_equal(a, b) == 1 }
        };
        assert!(equal(&base, &base.clone()));
        let changes: [fn(&mut D3D12_RESOURCE_DESC); 11] = [
            |d| d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            |d| d.Alignment = 4096,
            |d| d.Width = 1024,
            |d| d.Height = 512,
            |d| d.DepthOrArraySize = 6,
            |d| d.MipLevels = 9,
            |d| d.Format = DXGI_FORMAT_R8G8B8A8_UNORM,
            |d| d.SampleDesc.Count = 4,
            |d| d.SampleDesc.Quality = 1,
            |d| d.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
            |d| d.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut other = base;
            change(&mut other);
            assert!(!equal(&base, &other), "field {i}");
        }
    }

    #[test]
    fn the_block_is_the_default_unless_a_number_and_stays_in_bounds() {
        assert_eq!(parse_block(None), BLOCK);
        assert_eq!(parse_block(Some("big")), BLOCK);
        assert_eq!(parse_block(Some(" 32 ")), 32 << 20);
        assert_eq!(parse_block(Some("1")), 16 << 20);
        assert_eq!(parse_block(Some("99999999999")), 256 << 20);
    }
}
