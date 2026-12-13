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
    fn larp_d3d12ma_create(device: *mut c_void, adapter: *mut c_void, block: u64, heaps: *mut *mut c_void) -> HRESULT;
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
    ) -> HRESULT;
    fn larp_d3d12ma_reserve(heaps: *mut c_void, pool: u32) -> HRESULT;
    fn larp_d3d12ma_bytes(heaps: *mut c_void, all: *mut u64, taken: *mut u64);
    fn larp_d3d12ma_blocks(heaps: *mut c_void, count: *mut u64, bytes: *mut u64);
}

/// The size of a heap of the pools': textures of up to this are cut from
/// such heaps (the allocator's own default size for its heaps).
pub(crate) const BLOCK: u64 = 64 << 20;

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
                    larp_d3d12ma_create(host.device.as_raw(), adapter.as_raw(), BLOCK, &mut allocator).ok()?;
                    Ok(Allocator(allocator))
                })()
            };
            match made {
                Ok(allocator) => {
                    tracing::info!(
                        "placed textures: host textures cut from D3D12 Memory Allocator's heaps of {} MB in the \
                         layer's pools, a heap made while the card's budget allows",
                        BLOCK >> 20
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
    let (mut bytes, mut how, mut saved) = (0u64, 0u32, 0u64);
    let grow = crate::cardmem::may_grow(BLOCK);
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
        )
    };
    if let Some((at, heaps)) = probe {
        let grown = self::bytes().map_or(0, |[now, _]| now.saturating_sub(heaps));
        let spent = at.elapsed();
        crate::slowframe::made(crate::slowframe::Made::Texture, grown, spent);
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
    if how & 8 != 0 {
        AHEAD[1].fetch_add(1, Ordering::Relaxed);
        if let Some(ahead) = AHEAD_THREAD.get() {
            ahead.unpark();
        }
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

/// `LARP_TEXHEAP_AHEAD=1` (opt-in): each pool a texture was placed in keeps
/// a heap made ahead by the thread larp-texheap, held whole as a reserve
/// (`d3d12ma/shim.cpp`). A texture that finds no room in the pool's heaps
/// is placed in the reserve's heap, and the thread makes the next: no heap
/// is made on a texture's thread. Such a creation took 100 to 123 ms at
/// times in a drive at 11.5-12 GB of the card's memory, a frame of 177 to
/// 209 ms each. A reserve is made while the budget allows a heap
/// (`crate::cardmem::may_grow`), so at most three heaps of [`BLOCK`] are
/// held so.
fn ahead_wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_TEXHEAP_AHEAD"))
}

/// `LARP_TEXHEAP_AHEAD`: reserves made, and let go for a texture.
static AHEAD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The thread that makes the reserves, woken when one is let go.
static AHEAD_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();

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
                for pool in 0..3 {
                    if !crate::cardmem::may_grow(BLOCK) {
                        break;
                    }
                    // SAFETY: the allocator is live for the run.
                    let made = unsafe { larp_d3d12ma_reserve(allocator.0, pool) };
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
                std::thread::park_timeout(wait);
            }
        });
        match started {
            Ok(handle) => {
                let _ = AHEAD_THREAD.set(handle.thread().clone());
                tracing::info!(
                    "LARP_TEXHEAP_AHEAD: a heap of {} MB made ahead by larp-texheap for each pool of textures, while the budget allows one",
                    BLOCK >> 20
                );
            }
            Err(e) => tracing::warn!(error = %e, "LARP_TEXHEAP_AHEAD: no thread: heaps are made where textures need them"),
        }
    });
}

/// `LARP_TEXHEAP_AHEAD`: the reserves made and let go so far; `None` when off.
pub(crate) fn ahead() -> Option<[u64; 2]> {
    ahead_wanted().then(|| AHEAD.each_ref().map(|n| n.load(Ordering::Relaxed)))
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
