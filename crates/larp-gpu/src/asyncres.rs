//! Residency of new read-only textures off the thread that makes them
//! (`LARP_ASYNC_RESIDENT=1`, default off).
//!
//! A committed texture is resident when its creation returns: the creation
//! waits for the system to page its memory in, on the thread that makes the
//! texture. With the switch, a committed texture the title only reads (no
//! target, depth or unordered-access flag) is created not resident
//! ([`heap_flag`]) and handed to the device's paging queue ([`enqueue`]),
//! which signals a fence once it is resident. Nothing may touch it on the
//! card before that:
//!
//! - every `ExecuteCommandLists` of a host queue goes through [`execute`],
//!   which first has the queue wait (on the card, not on this thread) for
//!   the fences still pending. A list that names the texture was recorded
//!   after its creation, so it is sent after its fence was pending;
//! - a view of the texture written into a descriptor slot may be read by a
//!   list already sent, so the writer waits on its own thread ([`settle`]).
//!
//! Textures placed in heaps (the streamed ones, the alias pool's) are as
//! resident as their heap and are not concerned. Where the device has no
//! paging queue, or refuses the creation or the hand-over, the texture is
//! made resident at its creation as without the switch.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

struct PagingFence {
    fence: ID3D12Fence,
    value: u64,
}

/// A texture whose residency is pending: held until its fence comes.
struct Pending {
    resource: ID3D12Resource,
    fence: ID3D12Fence,
    value: u64,
    /// The queues told to wait for it (a queue is told once).
    waited: Vec<usize>,
}

struct Paging {
    /// Fences whose last signal came, for the next hand-overs (one fence
    /// for each in flight: the paging queue need not finish them in order).
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
}

/// The device's paging interface; `None` with the switch off or without it.
static DEVICE: OnceLock<Option<ID3D12Device3>> = OnceLock::new();
static PAGING: Mutex<Paging> = Mutex::new(Paging { free: Vec::new(), pending: Vec::new() });

/// Entries in [`Paging::pending`]: with 0, [`execute`] and [`settle`] take
/// no lock.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Textures handed to the paging queue, hand-overs refused, views that
/// waited ([`settle`]), waits put on a queue ([`execute`]).
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

/// `LARP_ASYNC_RESIDENT=1` (default off).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_ASYNC_RESIDENT"))
}

/// Whether a texture of the description's `flags` is one the title only
/// reads: no target (`0x1`), depth (`0x2`) or unordered-access (`0x4`) flag.
pub(crate) const fn read_only(flags: u32) -> bool {
    flags & 0x7 == 0
}

/// The heap flag a committed read-only texture is created with: not
/// resident with the switch on a device with a paging queue (the texture is
/// then for [`enqueue`] before anything else sees it), none otherwise.
pub(crate) fn heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    if !wanted() {
        return D3D12_HEAP_FLAG_NONE;
    }
    let paging = DEVICE.get_or_init(|| match device.cast::<ID3D12Device3>() {
        Ok(device) => {
            tracing::info!(
                "host textures (LARP_ASYNC_RESIDENT=1): committed read-only textures are created not resident and \
                 made resident by the paging queue, the host queues waiting for it"
            );
            Some(device)
        }
        Err(e) => {
            tracing::info!(error = %e, "host textures (LARP_ASYNC_RESIDENT=1): the device has no paging queue; textures are resident at their creation");
            None
        }
    });
    if paging.is_some() { D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT } else { D3D12_HEAP_FLAG_NONE }
}

/// Hands `resource`, created not resident ([`heap_flag`]), to the paging
/// queue. `false` where that is refused: the caller lets the texture go and
/// creates it resident.
pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Some(Some(paging_device)) = DEVICE.get() else {
        return false;
    };
    // The creation and the hand-over are driver calls: outside the lock the
    // submissions take. Nothing else has the texture yet.
    let free = paging().free.pop();
    let mut f = match free {
        Some(f) => f,
        // SAFETY: a plain creation.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { fence, value: 0 },
            Err(_) => {
                COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    let value = f.value + 1;
    // SAFETY: a live pageable of the device and a fence of ours, used by
    // this hand-over alone; the paging queue signals `value` once the
    // texture is resident.
    let asked =
        unsafe { paging_device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], &f.fence, value) };
    let mut p = paging();
    if let Err(e) = asked {
        p.free.push(f);
        drop(p);
        COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(error = %e, "host textures (LARP_ASYNC_RESIDENT): the paging queue refused a texture; it is made resident at its creation (said once)");
        }
        return false;
    }
    f.value = value;
    p.pending.push(Pending { resource: resource.clone(), fence: f.fence, value, waited: Vec::new() });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// Takes the entries whose fence came out of the table (their textures
/// into `retired`, to be let go after the lock), their fences back for the
/// next hand-overs.
fn prune(p: &mut Paging, retired: &mut Vec<ID3D12Resource>) {
    let mut i = 0;
    while i < p.pending.len() {
        // SAFETY: a plain query (`u64::MAX` once the device is removed).
        if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
            let done = p.pending.swap_remove(i);
            retired.push(done.resource);
            p.free.push(PagingFence { fence: done.fence, value: done.value });
        } else {
            i += 1;
        }
    }
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

/// `ExecuteCommandLists` of `lists` on `queue`, behind the residency still
/// pending: the queue waits for it before it runs them.
///
/// # Safety
///
/// As `ExecuteCommandLists`: closed lists of this queue's type, what they
/// name alive until the card has run them.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    gate(queue);
    // SAFETY: the caller's.
    unsafe { queue.ExecuteCommandLists(lists) };
}

fn gate(queue: &ID3D12CommandQueue) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = Vec::new();
    let key = queue.as_raw() as usize;
    let mut p = paging();
    prune(&mut p, &mut retired);
    let mut on_thread = Vec::new();
    for e in &mut p.pending {
        if e.waited.contains(&key) {
            continue;
        }
        // SAFETY: our queue and a fence of ours.
        match unsafe { queue.Wait(&e.fence, e.value) } {
            Ok(()) => {
                e.waited.push(key);
                COUNTS[3].fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                // The lists must not run before the texture is resident:
                // waited for here instead.
                on_thread.push((e.fence.clone(), e.value));
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %err, "host textures (LARP_ASYNC_RESIDENT): a queue could not be told to wait for a texture's residency; waited for on the thread (said once)");
                }
            }
        }
    }
    drop(p);
    drop(retired);
    for (fence, value) in on_thread {
        wait_for(&fence, value);
    }
}

/// Before a view of `resource` is written where a list already sent may
/// read it: waits, on this thread, until the resource is resident, if its
/// residency is still pending.
pub(crate) fn settle(resource: &ID3D12Resource) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = Vec::new();
    let key = resource.as_raw() as usize;
    let wait = {
        let mut p = paging();
        prune(&mut p, &mut retired);
        p.pending.iter().find(|e| e.resource.as_raw() as usize == key).map(|e| (e.fence.clone(), e.value))
    };
    drop(retired);
    if let Some((fence, value)) = wait {
        COUNTS[2].fetch_add(1, Ordering::Relaxed);
        let _zone = larp_tracy::zone!("host textures: a view waits for its texture's residency");
        wait_for(&fence, value);
    }
}

fn wait_for(fence: &ID3D12Fence, value: u64) {
    // SAFETY: with no event the call returns once the fence is at the
    // value; where it fails, the fence is asked until it is (`u64::MAX`
    // once the device is removed).
    unsafe {
        if fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default()).is_err() {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
}

/// Says the counts since the start, with the switch on: textures made
/// resident by the paging queue, hand-overs refused, views that waited,
/// waits put on a queue, and those pending now.
pub(crate) fn log() {
    if !wanted() {
        return;
    }
    let [paged, refused, views, waits] = COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed));
    tracing::debug!(
        "host textures made resident by the paging queue since the start: {paged} ({refused} refused and made resident \
         at their creation); views that waited for one: {views}; waits put on a queue: {waits}; pending now: {}",
        PENDING.load(Ordering::Relaxed)
    );
}

#[cfg(test)]
mod tests {
    use super::read_only;

    #[test]
    fn only_textures_the_title_only_reads_are_made_not_resident() {
        assert!(read_only(0));
        // (Another flag alone, here deny-shader-resource, does not make it written.)
        assert!(read_only(0x8));
        for flags in [0x1, 0x2, 0x4, 0x3, 0x5, 0x9, 0x24] {
            assert!(!read_only(flags), "{flags:#x}");
        }
    }
}
