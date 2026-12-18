//! The title's barrier groups and the layer's own waits on host lists.
//!
//! The title records its orderings as barrier groups only (`BarrierX`,
//! `crate::list` `barrier_groups`): PC `D3D12_BARRIER_GROUP`s of buffer and
//! texture barriers, the values PC sync, access and layout constants.
//! Each call goes to the host as one `Barrier` call: its buffer
//! entries as global barriers, one per entry with its four values
//! unchanged (those that order nothing on the host, SyncBefore or
//! SyncAfter NONE, are dropped), and its texture entries as texture
//! barriers on the host textures ([`Read::texture`]). A buffer barrier's
//! resource has no host counterpart: a title buffer's bytes are served by
//! whichever host buffer holds their address (its host copy,
//! `crate::shadow`; the graphics heap's one buffer, `crate::heapfeed`; a
//! piece's buffer, `crate::pieces`), so no one host
//! resource stands for it. The layer's own waits become global barriers
//! that name what follows them ([`Wait`]).
//!
//! # Textures
//!
//! A title texture's host texture is in the layout the title's records
//! state, subresource by subresource, at every point of the order in which
//! the lists are submitted. The title makes that true by itself: it creates
//! the texture with its initial layout (the host texture is made in it,
//! `crate::resource` `hosted`, at its first use or at the first barrier
//! that names it, so that none is recorded without it), records a barrier
//! wherever a use needs another layout, and states a list's first use of a
//! texture in a list of its own that it submits ahead.
//! The layer changes no title texture's
//! layout for a use that mirrors a title command (a draw's targets, a
//! table's views, a copy, a clear, a resolve): the title recorded the
//! layout each needs. A host texture named by enhanced barriers is named by
//! no legacy `ResourceBarrier` (the specification allows the two on one
//! texture only through the common state): a legacy transition of the
//! title's is recorded as the texture barrier it stands for
//! ([`title_transition`]), its other legacy barriers of a texture name no
//! resource (`crate::list` `host_barrier`). The layer's own textures (a
//! depth texture's twins, an object at a loaded handle,
//! `crate::resource::HostTexture::rest`) keep legacy states, and an entry
//! of the title's that names one is not passed.
//!
//! An entry is translated by itself, so the layout before one entry is the
//! layout after the entry before it without the layer keeping any
//! ([`side`]):
//! - SHADER_RESOURCE becomes GENERIC_READ, and an access SHADER_RESOURCE
//!   in a read layout also has COPY_SOURCE, its sync COPY: a texture the
//!   title's shaders read is one the layer's copies read too (frame
//!   generation's copies of the upscaler's inputs, a cast view's copy),
//!   with no barrier of the layer's. A list cannot bracket such a read: it
//!   does not know the layout a texture has at its start.
//!   With `LARP_KEEP_SR_LAYOUT=1` ([`keep_sr_layout`]; opt-in, upstream PR
//!   #5502) the three read layouts are the title's as they are, so that
//!   the card keeps a texture in SHADER_RESOURCE compressed (DCC, HTILE),
//!   and a copy that reads a title texture inside a title list is
//!   bracketed to COPY_SOURCE and back ([`bracket_in_list`]) from the
//!   layout the list's own entries state, the title states at an upscaler
//!   dispatch, or, for want of either, the lists submitted so far left
//!   (checked when the list is submitted, `HostList::layouts_submitted`).
//! - Layout 31, the back buffer handed to the display (state 22), becomes
//!   the common layout with any access: the layer reads the frame from it
//!   there (`crate::host` `present`).
//! - UNORDERED_ACCESS on a depth texture becomes the common layout with
//!   any access. The host gives a depth texture no unordered access: the
//!   shaders write its colour twin (`crate::resource::Twin`), and the
//!   common layout holds the reads and writes of the copies between the
//!   two, which stand at these entries: behind one that enters the layout
//!   the depth texture is copied to the twin, ahead of one that leaves it
//!   the twin to the depth texture ([`Read::twins`]). The entry's sync
//!   and access are also passed as a global barrier, which orders the
//!   twin's writes and reads: the texture barrier does not name the twin.
//! - Everything else, the subresource range and the flags, is the title's.
//!
//! What the layer records of its own on a title texture outside these: at
//! a submission, ahead of or behind its lists (uploads, the copy back of
//! written textures, the capture, the present), bracketed from and to the
//! layout each subresource has there ([`bracket`]), which each list's
//! entries are applied to when the list is submitted
//! (`crate::host::HostList::layouts_submitted`).
//!
//! An indirect record is ordered before its fetch by the title's barriers
//! alone, passed through, wherever they stand on the one host queue, and by
//! its waits for memory values, which need no barrier: the write a queue
//! waits for ends its `ExecuteCommandLists` call
//! (`crate::host::Host::send_groups`), the waiter's list is sent after it,
//! and D3D12 finishes and flushes a call's work at its completion
//! (DirectX-Specs `D3D12EnhancedBarriers.md`). The layer orders only what it
//! writes itself, the clamp's scratch ([`Wait::ClampAfter`]).
//!
//! With diagnostics each call and each wait of the layer's own is a line of
//! the frame dump's ops file, and the diagnostics report counts them.

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0, D3D12_BARRIER_TYPE_GLOBAL, D3D12_BARRIER_TYPE_TEXTURE,
    D3D12_GLOBAL_BARRIER, D3D12_TEXTURE_BARRIER, ID3D12GraphicsCommandList, ID3D12GraphicsCommandList7, ID3D12Resource,
};
use windows::core::Interface;

use crate::host::HostList;

// D3D12_BARRIER_SYNC bits.
pub(crate) const SYNC_NONE: u32 = 0;
pub(crate) const SYNC_ALL: u32 = 0x1;
const SYNC_INDEX_INPUT: u32 = 0x4;
const SYNC_DEPTH_STENCIL: u32 = 0x20;
const SYNC_COMPUTE_SHADING: u32 = 0x80;
const SYNC_RAYTRACING: u32 = 0x100;
pub(crate) const SYNC_COPY: u32 = 0x200;
pub(crate) const SYNC_EXECUTE_INDIRECT: u32 = 0x800;
const SYNC_PREDICATION: u32 = 0x800; // SDK aliases PREDICATION with EXECUTE_INDIRECT
pub(crate) const SYNC_ALL_SHADING: u32 = 0x1000;
const SYNC_CLEAR_UAV: u32 = 0x8000;
const SYNC_BUILD_RTAS: u32 = 0x80_0000;
const SYNC_COPY_RTAS: u32 = 0x100_0000;
// D3D12_BARRIER_ACCESS bits.
pub(crate) const ACCESS_COMMON: u32 = 0;
const ACCESS_VERTEX_BUFFER: u32 = 0x1;
const ACCESS_CONSTANT_BUFFER: u32 = 0x2;
const ACCESS_INDEX_BUFFER: u32 = 0x4;
pub(crate) const ACCESS_UNORDERED_ACCESS: u32 = 0x10;
const ACCESS_DEPTH_STENCIL_WRITE: u32 = 0x20;
pub(crate) const ACCESS_SHADER_RESOURCE: u32 = 0x80;
pub(crate) const ACCESS_INDIRECT_ARGUMENT: u32 = 0x200;
const ACCESS_PREDICATION: u32 = 0x200; // SDK aliases PREDICATION with INDIRECT_ARGUMENT
pub(crate) const ACCESS_COPY_DEST: u32 = 0x400;
pub(crate) const ACCESS_COPY_SOURCE: u32 = 0x800;
const ACCESS_RTAS_READ: u32 = 0x4000;
const ACCESS_RTAS_WRITE: u32 = 0x8000;
const ACCESS_NO_ACCESS: u32 = 0x8000_0000;

const _: () = {
    use windows::Win32::Graphics::Direct3D12::*;
    assert!(SYNC_INDEX_INPUT == D3D12_BARRIER_SYNC_INDEX_INPUT.0 as u32);
    assert!(SYNC_COMPUTE_SHADING == D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32);
    assert!(SYNC_RAYTRACING == D3D12_BARRIER_SYNC_RAYTRACING.0 as u32);
    assert!(SYNC_COPY == D3D12_BARRIER_SYNC_COPY.0 as u32);
    assert!(SYNC_EXECUTE_INDIRECT == D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0 as u32);
    assert!(SYNC_PREDICATION == D3D12_BARRIER_SYNC_PREDICATION.0 as u32);
    assert!(SYNC_ALL_SHADING == D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32);
    assert!(SYNC_CLEAR_UAV == D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0 as u32);
    assert!(SYNC_BUILD_RTAS == D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32);
    assert!(SYNC_COPY_RTAS == D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32);
    assert!(ACCESS_VERTEX_BUFFER == D3D12_BARRIER_ACCESS_VERTEX_BUFFER.0 as u32);
    assert!(ACCESS_CONSTANT_BUFFER == D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0 as u32);
    assert!(ACCESS_INDEX_BUFFER == D3D12_BARRIER_ACCESS_INDEX_BUFFER.0 as u32);
    assert!(ACCESS_UNORDERED_ACCESS == D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32);
    assert!(ACCESS_SHADER_RESOURCE == D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32);
    assert!(ACCESS_INDIRECT_ARGUMENT == D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0 as u32);
    assert!(ACCESS_PREDICATION == D3D12_BARRIER_ACCESS_PREDICATION.0 as u32);
    assert!(ACCESS_COPY_DEST == D3D12_BARRIER_ACCESS_COPY_DEST.0 as u32);
    assert!(ACCESS_COPY_SOURCE == D3D12_BARRIER_ACCESS_COPY_SOURCE.0 as u32);
    assert!(ACCESS_RTAS_READ == D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0 as u32);
    assert!(ACCESS_RTAS_WRITE == D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0 as u32);
};
// D3D12_BARRIER_LAYOUT values; 31 is the console's for a back buffer handed
// to the display.
pub(crate) const LAYOUT_UNDEFINED: u32 = u32::MAX;
pub(crate) const LAYOUT_COMMON: u32 = 0;
const LAYOUT_GENERIC_READ: u32 = 1;
const LAYOUT_RENDER_TARGET: u32 = 2;
pub(crate) const LAYOUT_UNORDERED_ACCESS: u32 = 3;
const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;
const LAYOUT_DEPTH_STENCIL_READ: u32 = 5;
pub(crate) const LAYOUT_SHADER_RESOURCE: u32 = 6;
pub(crate) const LAYOUT_COPY_SOURCE: u32 = 7;
pub(crate) const LAYOUT_COPY_DEST: u32 = 8;
const LAYOUT_RESOLVE_SOURCE: u32 = 9;
const LAYOUT_RESOLVE_DEST: u32 = 10;
const LAYOUT_SHADING_RATE_SOURCE: u32 = 11;
const LAYOUT_DIRECT_GENERIC_READ: u32 = 19;
const LAYOUT_DISPLAYED: u32 = 31;

/// The sync bits the title's sync mapping gives (`gctx_state_code_to_barrier_sync`
/// 0x144E3A780; the title's global barrier ORs pending ones): ALL,
/// INDEX_INPUT, VERTEX_SHADING, PIXEL_SHADING, DEPTH_STENCIL, RENDER_TARGET,
/// COMPUTE_SHADING, COPY, RESOLVE, EXECUTE_INDIRECT, ALL_SHADING.
const SYNC_IMAGE: u32 = 0x1 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x200 | 0x400 | 0x800 | 0x1000;
/// The access bits its access mapping gives (`gctx_state_code_to_barrier_access`
/// 0x144E3A820); NO_ACCESS only alone.
const ACCESS_IMAGE: u32 =
    0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x200 | 0x400 | 0x800 | 0x1000 | 0x2000 | 0x10000;

/// The accesses each texture layout allows, for the layouts no other
/// contains (the specification's "Layout Access Compatibility", a direct
/// queue's): COMMON (SHADER_RESOURCE, COPY_DEST, COPY_SOURCE,
/// UNORDERED_ACCESS), GENERIC_READ (SHADER_RESOURCE, COPY_SOURCE,
/// DEPTH_STENCIL_READ, RESOLVE_SOURCE, SHADING_RATE_SOURCE), RENDER_TARGET,
/// DEPTH_STENCIL_WRITE (with DEPTH_STENCIL_READ), RESOLVE_DEST. The other
/// access bits are a buffer's, which has no layout.
const LAYOUTS: [u32; 5] = [0x80 | 0x400 | 0x800 | 0x10, 0x80 | 0x800 | 0x40 | 0x2000 | 0x10000, 0x8, 0x20 | 0x40, 0x1000];

/// The most groups a title call has (its batch holds 256), and records of
/// one kind (1,024).
const MOST_GROUPS: u32 = 256;
const MOST_RECORDS: u32 = 1024;

const GROUP_TEXTURE: u32 = 1;
const GROUP_BUFFER: u32 = 2;

/// `D3D12_BARRIER_GROUP` as the title builds it.
#[repr(C)]
struct Group {
    kind: u32,
    count: u32,
    records: *const u8,
}

/// `D3D12_BUFFER_BARRIER`.
#[repr(C)]
struct BufferRecord {
    sync: [u32; 2],
    access: [u32; 2],
    resource: usize,
    offset: u64,
    size: u64,
}

/// `D3D12_TEXTURE_BARRIER`, with its `D3D12_BARRIER_SUBRESOURCE_RANGE`
/// (first mip, mips, first slice, slices, first plane, planes).
#[repr(C)]
struct TextureRecord {
    sync: [u32; 2],
    access: [u32; 2],
    layout: [u32; 2],
    resource: usize,
    sub: [u32; 6],
    flags: u32,
    _pad: u32,
}
/// A texture barrier's first mip level when it names every subresource.
const ALL_SUBRESOURCES: u32 = u32::MAX;
const _: () = assert!(size_of::<Group>() == 16);
const _: () = assert!(size_of::<BufferRecord>() == 40);
const _: () = assert!(size_of::<TextureRecord>() == 64);
const _: () = assert!(size_of::<Global>() == size_of::<D3D12_GLOBAL_BARRIER>());
const _: () = assert!(size_of::<Texture>() == size_of::<D3D12_TEXTURE_BARRIER>());
const _: () = assert!(size_of::<Texture>() == size_of::<TextureRecord>());

/// A texture barrier on a host texture (`D3D12_TEXTURE_BARRIER`'s layout):
/// sync, access and layout before and after, the texture (borrowed: whoever
/// records the barrier holds it), the subresource range (an index with no
/// mip count, all of them for `u32::MAX`; or first mip, mips, first slice,
/// slices, first plane, planes) and the flags (1: discard).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Texture {
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
    pub(crate) layout: [u32; 2],
    resource: *mut core::ffi::c_void,
    pub(crate) sub: [u32; 6],
    flags: u32,
}

/// Every subresource of a texture, as a barrier's range.
pub(crate) const WHOLE: [u32; 6] = [ALL_SUBRESOURCES, 0, 0, 0, 0, 0];

/// The title layouts in which the title writes a texture (target,
/// unordered access, depth write, copy and resolve destination, the direct
/// queue's of these): a list whose entry takes a texture to one names it
/// as written for the order between the host queues
/// (`crate::host::HostList::stated`).
fn written_layout(layout: u32) -> bool {
    matches!(layout, 2 | 3 | 4 | 8 | 10 | 20 | 23)
}

/// `LARP_KEEP_SR_LAYOUT=1` (opt-in, default off; upstream PR #5502): a
/// title texture's SHADER_RESOURCE, GENERIC_READ and DIRECT_GENERIC_READ
/// layouts are the host's as the title states them ([`side`]), and the
/// copies that read a title texture inside a title list bracket it
/// ([`bracket_in_list`]). Read once.
pub(crate) fn keep_sr_layout() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_KEEP_SR_LAYOUT").is_ok_and(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true")
        });
        if on {
            tracing::info!(
                "title barriers: shader-resource layouts kept as the title states them (LARP_KEEP_SR_LAYOUT=1); \
                 copies inside title lists bracket their sources"
            );
        }
        on
    })
}

/// Whether a texture in host layout `layout` is only read there (or in a
/// common layout): what a list may take the layouts of the lists submitted
/// so far for, where it has no entry of its own ([`Start::Guess`]).
pub(crate) fn is_read_layout(layout: u32) -> bool {
    matches!(
        layout,
        LAYOUT_COMMON
            | LAYOUT_GENERIC_READ
            | LAYOUT_DEPTH_STENCIL_READ
            | LAYOUT_SHADER_RESOURCE
            | LAYOUT_COPY_SOURCE
            | LAYOUT_RESOLVE_SOURCE
            | LAYOUT_SHADING_RATE_SOURCE
            | 18
            | LAYOUT_DIRECT_GENERIC_READ
            | 21
            | 22
    )
}

/// One side of a title texture entry on the host: the layout, access and
/// sync of the title's `(layout, access, sync)` (the module's notes say why
/// each). `depth_unordered`: the texture is a depth texture the title also
/// asks unordered access for.
fn side(layout: u32, access: u32, sync: u32, depth_unordered: bool) -> (u32, u32, u32) {
    side_for(layout, access, sync, depth_unordered, keep_sr_layout())
}

/// [`side`], with `keep` for [`keep_sr_layout`].
fn side_for(layout: u32, access: u32, sync: u32, depth_unordered: bool, keep: bool) -> (u32, u32, u32) {
    // (ALL names every stage: no other bit goes with it. NONE goes with no
    // access.)
    let with_copy = |sync: u32| if sync & SYNC_ALL != 0 || sync == SYNC_NONE { sync } else { sync | SYNC_COPY };
    let (layout, access, sync) = match layout {
        LAYOUT_DISPLAYED => (LAYOUT_COMMON, ACCESS_COMMON, SYNC_ALL),
        LAYOUT_UNORDERED_ACCESS if depth_unordered => {
            if access == ACCESS_NO_ACCESS {
                (LAYOUT_COMMON, access, sync)
            } else {
                (LAYOUT_COMMON, ACCESS_COMMON, with_copy(sync))
            }
        }
        LAYOUT_SHADER_RESOURCE | LAYOUT_GENERIC_READ | LAYOUT_DIRECT_GENERIC_READ if !keep => {
            let layout = if layout == LAYOUT_SHADER_RESOURCE { LAYOUT_GENERIC_READ } else { layout };
            if access != ACCESS_NO_ACCESS && access & ACCESS_SHADER_RESOURCE != 0 {
                (layout, access | ACCESS_COPY_SOURCE, with_copy(sync))
            } else {
                (layout, access, sync)
            }
        }
        _ => (layout, access, sync),
    };
    // The enhanced-barrier spec requires NONE to pair with NO_ACCESS and
    // ALL to stand alone. Widen malformed title scopes conservatively.
    let sync = if sync & SYNC_ALL != 0 {
        SYNC_ALL
    } else if sync == SYNC_NONE && access != ACCESS_NO_ACCESS {
        SYNC_ALL
    } else {
        sync
    };
    (layout, access, sync)
}

/// The layout a title texture's host texture is made in for the layout the
/// title creates it with ([`side`]'s; a texture the title creates in no
/// layout, a member of its alias pool, in the common one: the first
/// barrier that names it leaves UNDEFINED, which any layout may be left
/// as).
pub(crate) fn made_in(layout: u32, depth_unordered: bool) -> u32 {
    match side(layout, ACCESS_COMMON, SYNC_ALL, depth_unordered).0 {
        LAYOUT_UNDEFINED => LAYOUT_COMMON,
        layout => layout,
    }
}

/// A legacy resource state the title creates a texture in, as the layout
/// the enhanced barriers specification gives a texture created in it.
pub(crate) fn state_layout(state: u32) -> u32 {
    match crate::host::texture_state(state) {
        0 => LAYOUT_COMMON,
        0x4 => LAYOUT_RENDER_TARGET,
        0x8 => LAYOUT_UNORDERED_ACCESS,
        0x10 => LAYOUT_DEPTH_STENCIL_WRITE,
        0x20 => LAYOUT_DEPTH_STENCIL_READ,
        0x40 | 0x80 | 0xc0 => LAYOUT_SHADER_RESOURCE,
        0x400 => LAYOUT_COPY_DEST,
        0x800 => LAYOUT_COPY_SOURCE,
        0x1000 => LAYOUT_RESOLVE_DEST,
        0x2000 => LAYOUT_RESOLVE_SOURCE,
        0x100_0000 => LAYOUT_SHADING_RATE_SOURCE,
        // Several read states together: with the depth read, the direct
        // queue's (every host queue is one), which holds it.
        state if state & 0x20 != 0 => LAYOUT_DIRECT_GENERIC_READ,
        _ => LAYOUT_GENERIC_READ,
    }
}

/// Whether a texture in host layout `layout` may be used with `access`
/// (one of COPY_SOURCE, COPY_DEST, SHADER_RESOURCE) with no change of
/// layout, by the specification's table of the accesses each layout is
/// compatible with.
pub(crate) fn holds(layout: u32, access: u32) -> bool {
    match access {
        ACCESS_SHADER_RESOURCE => matches!(layout, 0 | 1 | 6 | 18 | 19 | 21),
        ACCESS_COPY_SOURCE => matches!(layout, 0 | 1 | 7 | 18 | 19 | 22),
        ACCESS_COPY_DEST => matches!(layout, 0 | 8 | 18 | 23),
        _ => false,
    }
}

/// The texture barriers that take host texture `texture` of a title
/// texture, at a submission (ahead of or behind its lists: the layouts it
/// has are those of the lists submitted, `HostTexture::layouts`), to a
/// layout in which a list of the layer's may use it with `access`
/// ([`ACCESS_COPY_SOURCE`], [`ACCESS_COPY_DEST`] or, for a shader of the
/// layer's that reads it, [`ACCESS_SHADER_RESOURCE`]), and those that take
/// it back: none for a subresource whose layout holds the access. One in
/// no layout (the title's last barrier left it UNDEFINED) is taken from
/// and back to UNDEFINED with no access, as the specification asks.
pub(crate) fn bracket(texture: &crate::resource::HostTexture, access: u32) -> (Vec<Texture>, Vec<Texture>) {
    let mut there = Vec::new();
    let mut back = Vec::new();
    for (sub, layout) in texture.layouts() {
        if holds(layout, access) {
            continue;
        }
        let [to, from] = around(&texture.texture, sub, layout, access);
        there.push(to);
        back.push(from);
    }
    #[cfg(feature = "diagnostics")]
    stats::add(stats::BRACKETS, there.len() as u64);
    (there, back)
}

/// Where [`bracket_in_list`] takes the layout of a subresource no entry of
/// the list's own has named yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Start {
    /// This host layout: the title states it where the copy stands (an
    /// upscaler dispatch's resource state), or the copy is the title's own,
    /// which the title has in a layout that holds it.
    Known(u32),
    /// Not known to the list: the layout the lists submitted so far left
    /// where that is a read layout ([`is_read_layout`]), else this one. A
    /// list submitted between the recording and this list's submission may
    /// have left another: checked, counted and said when this list is
    /// submitted (`HostList::layouts_submitted`).
    Guess(u32),
}

/// With [`keep_sr_layout`], the texture barriers around a copy that reads
/// title texture `texture` inside title list `list` where the list's
/// recording stands: to a layout that holds `access`
/// ([`ACCESS_COPY_SOURCE`]) and back, for each subresource whose layout
/// there (`HostList::layouts_for_read_copy`) does not. None without the
/// switch, where a shader-read layout holds the copy's read ([`side`]),
/// nor for a texture of the layer's own, whose uses move it. The list
/// notes the layout change as the layer's own, for the order between the
/// host queues (`HostList::bracketed`).
pub(crate) fn bracket_in_list(
    list: &HostList,
    texture: &std::sync::Arc<crate::resource::HostTexture>,
    start: Start,
    access: u32,
) -> (Vec<Texture>, Vec<Texture>) {
    let mut there = Vec::new();
    let mut back = Vec::new();
    if !keep_sr_layout() || texture.rest().is_some() {
        return (there, back);
    }
    for (sub, layout) in list.layouts_for_read_copy(texture, start, access) {
        if holds(layout, access) {
            continue;
        }
        let [to, from] = around(&texture.texture, sub, layout, access);
        there.push(to);
        back.push(from);
    }
    if !there.is_empty() {
        list.bracketed(texture);
    }
    #[cfg(feature = "diagnostics")]
    stats::add(stats::BRACKETS, there.len() as u64);
    (there, back)
}

/// [`bracket_in_list`] of title texture `resource`'s host copy: none
/// without the switch (no look for the copy either) or the copy.
pub(crate) fn bracket_read_copy(list: &HostList, resource: crate::object::This, start: Start, access: u32) -> (Vec<Texture>, Vec<Texture>) {
    if !keep_sr_layout() {
        return (Vec::new(), Vec::new());
    }
    match crate::resource::host_side(resource) {
        Some((copy, _)) => bracket_in_list(list, &copy, start, access),
        None => (Vec::new(), Vec::new()),
    }
}

/// [`bracket_in_list`] for a copy command of the title's own that reads
/// title texture `resource`: the title has the texture in a layout it
/// copies from, so only a subresource an entry of the list's own left in
/// SHADER_RESOURCE, which held the read before [`keep_sr_layout`], is
/// taken to the copy source layout and back.
pub(crate) fn bracket_title_copy(list: &HostList, resource: crate::object::This) -> (Vec<Texture>, Vec<Texture>) {
    if !keep_sr_layout() {
        return (Vec::new(), Vec::new());
    }
    let Some((copy, _)) = crate::resource::host_side(resource) else {
        return (Vec::new(), Vec::new());
    };
    if copy.rest().is_some() {
        return (Vec::new(), Vec::new());
    }
    let mut there = Vec::new();
    let mut back = Vec::new();
    for (sub, layout) in list.layouts_for_read_copy(&copy, Start::Known(LAYOUT_COPY_SOURCE), ACCESS_COPY_SOURCE) {
        if layout == LAYOUT_SHADER_RESOURCE {
            let [to, from] = around(&copy.texture, sub, layout, ACCESS_COPY_SOURCE);
            there.push(to);
            back.push(from);
        }
    }
    if !there.is_empty() {
        list.bracketed(&copy);
    }
    #[cfg(feature = "diagnostics")]
    stats::add(stats::BRACKETS, there.len() as u64);
    (there, back)
}

/// The two barriers that take the subresources `sub` of `texture` from
/// `layout` to the layout of `access` ([`ACCESS_COPY_SOURCE`],
/// [`ACCESS_COPY_DEST`] or [`ACCESS_SHADER_RESOURCE`]) and back.
pub(crate) fn around(texture: &ID3D12Resource, sub: [u32; 6], layout: u32, access: u32) -> [Texture; 2] {
    use windows::core::Interface;
    let (to, used) = match access {
        ACCESS_COPY_DEST => (LAYOUT_COPY_DEST, SYNC_COPY),
        ACCESS_SHADER_RESOURCE => (LAYOUT_SHADER_RESOURCE, SYNC_ALL_SHADING),
        _ => (LAYOUT_COPY_SOURCE, SYNC_COPY),
    };
    let resource = texture.as_raw();
    // (UNDEFINED holds no access, and is left and entered with no sync.)
    let (sync, held) = if layout == LAYOUT_UNDEFINED { (SYNC_NONE, ACCESS_NO_ACCESS) } else { (SYNC_ALL, ACCESS_COMMON) };
    [
        Texture { sync: [sync, used], access: [held, access], layout: [layout, to], resource, sub, flags: 0 },
        Texture { sync: [used, sync], access: [access, held], layout: [to, layout], resource, sub, flags: 0 },
    ]
}

/// Diagnostics (the pass recorder's and the capture's copies inside a
/// title list): the two barriers around a copy out of the first
/// subresource of title texture `texture` where a command of the title's
/// in the list just used it with legacy state `last`
/// (`crate::host::HostList::last_use`), by the layout that use needs: a
/// target's, an unordered access view's, a written depth plane's. None
/// where the layout holds the copy's read: any use that reads the texture
/// through a shader's view ([`side`]), and unordered access to a depth
/// texture, which is its twin's. (Not told apart: a depth view that
/// writes the stencil plane alone, which has the depth plane in a read
/// layout; a depth view that writes no plane and is not sampled, whose
/// layout, DEPTH_STENCIL_READ, does not hold the copy's read.)
#[cfg(feature = "diagnostics")]
pub(crate) fn read_first(texture: &ID3D12Resource, last: u32, depth: bool) -> Option<[Texture; 2]> {
    let layout = match last {
        0x4 => LAYOUT_RENDER_TARGET,
        0x8 if !depth => LAYOUT_UNORDERED_ACCESS,
        0x10 => LAYOUT_DEPTH_STENCIL_WRITE,
        // (With the switch a shader's read may stand in SHADER_RESOURCE,
        // which does not hold the copy's.)
        0x40 | 0x80 | 0xc0 if keep_sr_layout() => LAYOUT_SHADER_RESOURCE,
        _ => return None,
    };
    Some(around(texture, [0, 0, 0, 0, 0, 0], layout, ACCESS_COPY_SOURCE))
}

/// One `Barrier` call of the texture barriers `barriers` into `list`, a
/// list of the layer's own (nothing for none).
pub(crate) fn record_textures(list: &ID3D12GraphicsCommandList, barriers: &[Texture]) {
    if barriers.is_empty() {
        return;
    }
    match list.cast::<ID3D12GraphicsCommandList7>() {
        Ok(list7) => record(&list7, &[], barriers),
        Err(e) => crate::host::fail(format_args!("a host list is no ID3D12GraphicsCommandList7 ({e})")),
    }
}

/// The barriers that take the whole of a depth texture from the common
/// layout to DEPTH_STENCIL_WRITE and back: around the pass that draws a
/// depth plane's twin into the plane (`crate::host::HostList::twin_out`),
/// where an entry takes the whole texture out of UNORDERED_ACCESS.
pub(crate) fn depth_written(texture: &crate::resource::HostTexture) -> [Texture; 2] {
    use windows::core::Interface;
    let resource = texture.texture.as_raw();
    let (common, write) = (LAYOUT_COMMON, LAYOUT_DEPTH_STENCIL_WRITE);
    [
        Texture {
            sync: [SYNC_ALL, SYNC_DEPTH_STENCIL],
            access: [ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE],
            layout: [common, write],
            resource,
            sub: WHOLE,
            flags: 0,
        },
        Texture {
            sync: [SYNC_DEPTH_STENCIL, SYNC_ALL],
            access: [ACCESS_DEPTH_STENCIL_WRITE, ACCESS_COMMON],
            layout: [write, common],
            resource,
            sub: WHOLE,
            flags: 0,
        },
    ]
}

/// `LARP_TWIN_FAST=1` (opt-in, runtime only): the pass that draws a depth
/// plane's twin into the plane leaves the texture in DEPTH_STENCIL_WRITE
/// and the title's entry that takes it out of UNORDERED_ACCESS starts from
/// there ([`twin_fused_entry`], [`fuse_back`]): one whole-texture layout
/// change (DEPTH_STENCIL_WRITE -> COMMON, the depth expand) less per such
/// entry. Where that cannot be shown to equal the two barriers, the pass
/// takes the texture back to COMMON as without the switch (counted,
/// `crate::resource::TWIN_FAST`).
pub(crate) fn twin_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_TWIN_FAST"))
}

/// [`twin_fast`]: the one entry of `textures` the pass's barrier back
/// (`depth_written`'s second) may be folded into, for an entry taking the
/// range `sub` of the depth texture `resource` out of UNORDERED_ACCESS.
/// Only where the two barriers in a row (back, then the entry) equal the
/// entry from DEPTH_STENCIL_WRITE: the range and the entry's are the whole
/// texture, as the barrier back's is; the entry starts in COMMON (the
/// barrier back's end); no other entry of the call names the texture (one
/// pass, nothing between); no flags (a discard's meaning depends on the
/// layout before).
pub(crate) fn twin_fused_entry(textures: &[Texture], resource: *mut core::ffi::c_void, sub: [u32; 6]) -> Option<usize> {
    if sub != WHOLE {
        return None;
    }
    let mut naming = textures.iter().enumerate().filter(|(_, t)| t.resource == resource);
    let (at, t) = naming.next()?;
    if naming.next().is_some() || t.sub != WHOLE || t.layout[0] != LAYOUT_COMMON || t.flags != 0 {
        return None;
    }
    Some(at)
}

/// [`twin_fast`]: entry `t` from where the pass left the texture (the
/// barrier back's start, `back`) instead of COMMON; its after side stays.
pub(crate) fn fuse_back(t: &mut Texture, back: &Texture) {
    t.sync[0] = back.sync[0];
    t.access[0] = back.access[0];
    t.layout[0] = back.layout[0];
}

/// A global barrier: sync before and after, access before and after
/// (`D3D12_GLOBAL_BARRIER`'s layout).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Global {
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
}

/// What a group of an unknown type or an entry with a value outside the
/// title's mappings becomes: everything before, everything after.
pub(crate) const FULL: Global = Global { sync: [SYNC_ALL, SYNC_ALL], access: [ACCESS_COMMON, ACCESS_COMMON] };

impl Global {
    /// Whether what follows it reads indirect arguments behind it: SyncAfter
    /// covers execute-indirect and AccessAfter names indirect arguments or
    /// any access (the test vkd3d-proton makes,
    /// `d3d12_barrier_invalidates_indirect_arguments`).
    pub(crate) fn orders_indirect(&self) -> bool {
        self.sync[1] & (SYNC_ALL | SYNC_EXECUTE_INDIRECT) != 0
            && (self.access[1] == ACCESS_COMMON || self.access[1] & ACCESS_INDIRECT_ARGUMENT != 0)
    }

    /// Whether D3D12 takes its access pair in a global barrier. A global
    /// barrier changes no texture's layout, so it "may not be used in
    /// transitions that otherwise would require a layout change"
    /// (Microsoft's D3D12EnhancedBarriers.md, "Global Barriers"; the debug
    /// layer's id 1331, and the list does not close): the accesses a
    /// texture can be given, before and after together, must be ones a
    /// single layout allows ([`LAYOUTS`]; that this is the runtime's test
    /// is read from its two refusals, DEPTH_STENCIL_WRITE to
    /// SHADER_RESOURCE and the rule for COMMON, not from the
    /// specification). Any access before (COMMON) goes with any after
    /// alone, and NO_ACCESS is no global barrier's.
    fn global_takes(&self) -> bool {
        let [before, after] = self.access;
        if before == ACCESS_COMMON || after == ACCESS_COMMON {
            return after == ACCESS_COMMON && before != ACCESS_NO_ACCESS;
        }
        if before == ACCESS_NO_ACCESS || after == ACCESS_NO_ACCESS {
            return false;
        }
        let textures = (before | after) & LAYOUTS.iter().fold(0, |all, l| all | l);
        LAYOUTS.iter().any(|layout| textures & !layout == 0)
    }

    /// Whether its values are in the image of the title's mappings.
    fn known(&self) -> bool {
        let access = |a: u32| a == ACCESS_NO_ACCESS || a & !ACCESS_IMAGE == 0;
        self.sync.iter().all(|&s| s & !SYNC_IMAGE == 0) && self.access.iter().all(|&a| access(a))
    }

    #[cfg(feature = "diagnostics")]
    pub(crate) fn text(&self) -> String {
        format!(
            "sync {}>{} access {}>{}",
            sync_name(self.sync[0]),
            sync_name(self.sync[1]),
            access_name(self.access[0]),
            access_name(self.access[1])
        )
    }
}

#[cfg(feature = "diagnostics")]
const SYNC_NAMES: [(u32, &str); 19] = [
    (0x1, "ALL"),
    (0x2, "DRAW"),
    (0x4, "INDEX_INPUT"),
    (0x8, "VERTEX_SHADING"),
    (0x10, "PIXEL_SHADING"),
    (0x20, "DEPTH_STENCIL"),
    (0x40, "RENDER_TARGET"),
    (0x80, "COMPUTE_SHADING"),
    (0x100, "RAYTRACING"),
    (0x200, "COPY"),
    (0x400, "RESOLVE"),
    (0x800, "EXECUTE_INDIRECT"),
    (0x1000, "ALL_SHADING"),
    (0x2000, "NON_PIXEL_SHADING"),
    (0x4000, "EMIT_RTAS_POSTBUILD_INFO"),
    (0x8000, "CLEAR_UAV"),
    (0x80_0000, "BUILD_RTAS"),
    (0x100_0000, "COPY_RTAS"),
    (0x8000_0000, "SPLIT"),
];

#[cfg(feature = "diagnostics")]
const ACCESS_NAMES: [(u32, &str); 18] = [
    (0x1, "VERTEX_BUFFER"),
    (0x2, "CONSTANT_BUFFER"),
    (0x4, "INDEX_BUFFER"),
    (0x8, "RENDER_TARGET"),
    (0x10, "UNORDERED_ACCESS"),
    (0x20, "DEPTH_STENCIL_WRITE"),
    (0x40, "DEPTH_STENCIL_READ"),
    (0x80, "SHADER_RESOURCE"),
    (0x100, "STREAM_OUTPUT"),
    (0x200, "INDIRECT_ARGUMENT"),
    (0x400, "COPY_DEST"),
    (0x800, "COPY_SOURCE"),
    (0x1000, "RESOLVE_DEST"),
    (0x2000, "RESOLVE_SOURCE"),
    (0x4000, "RTAS_READ"),
    (0x8000, "RTAS_WRITE"),
    (0x1_0000, "SHADING_RATE_SOURCE"),
    (0x8000_0000, "NO_ACCESS"),
];

/// The names of the bits of `value`, joined by `|`; bits without a name in
/// hex; `zero` for none.
#[cfg(feature = "diagnostics")]
fn bit_names(value: u32, names: &[(u32, &str)], zero: &str) -> String {
    if value == 0 {
        return zero.to_owned();
    }
    let mut text = String::new();
    let mut left = value;
    for &(bit, name) in names {
        if value & bit != 0 {
            if !text.is_empty() {
                text.push('|');
            }
            text.push_str(name);
            left &= !bit;
        }
    }
    if left != 0 {
        if !text.is_empty() {
            text.push('|');
        }
        text.push_str(&format!("{left:#x}"));
    }
    text
}

#[cfg(feature = "diagnostics")]
fn sync_name(sync: u32) -> String {
    bit_names(sync, &SYNC_NAMES, "NONE")
}

#[cfg(feature = "diagnostics")]
fn access_name(access: u32) -> String {
    bit_names(access, &ACCESS_NAMES, "COMMON")
}

#[cfg(feature = "diagnostics")]
fn layout_name(layout: u32) -> String {
    if layout == u32::MAX { "UNDEFINED".to_owned() } else { layout.to_string() }
}

/// What a title call states, read.
#[derive(Default)]
pub(crate) struct Read {
    /// Entries kept, as global barriers, in the title's order.
    pub(crate) kept: Vec<Global>,
    /// Entries dropped: SyncBefore NONE; SyncAfter NONE (SyncBefore not).
    pub(crate) dropped: [u32; 2],
    /// Whether a kept entry orders execute-indirect after it
    /// ([`Global::orders_indirect`]).
    pub(crate) orders_indirect: bool,
    /// Kept entries given the clamp's read ([`Read::widen`]).
    widened: u32,
    /// Kept entries given any access ([`Read::host_access`]).
    any_access: u32,
    /// The call's texture entries as barriers on the host textures, in the
    /// title's order ([`Read::texture`]), and the host textures they
    /// borrow.
    textures: Vec<Texture>,
    copies: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    /// What each of `textures` says of its texture to the list
    /// (`crate::host::HostList::stated`): its place in `copies`, and
    /// whether the entry goes to a layout the title writes it in.
    says: Vec<(usize, bool)>,
    /// The entries that take a depth texture with a colour twin into
    /// UNORDERED_ACCESS (true) or out of it: the texture's place in
    /// `copies`, its twin and the entry's subresource range. The twin is
    /// given what the depth texture holds behind the first kind, the depth
    /// texture what the twin holds ahead of the second (not where the
    /// other layout is UNDEFINED: nothing is held).
    twins: Vec<(bool, usize, std::sync::Arc<crate::resource::Twin>, [u32; 6])>,
    /// Texture entries whose texture has no host texture (the host refused
    /// it): not passed.
    refused: u32,
    /// The places in `textures` of the entries [`zeroes`] picked: each
    /// is recorded first as a barrier to RENDER_TARGET, its subresources
    /// cleared to zero, then taken on to the layout the title named
    /// ([`title_groups`]).
    zeroed: Vec<usize>,
    /// The call is on a direct list, the only kind a target can be cleared
    /// on ([`zeroes`]).
    direct: bool,
    /// Diagnostics: what the call's texture entries that name a whole
    /// texture state of its layout, one entry a texture in the title's
    /// order: the resource and the layout its last entry goes to; and the
    /// textures of the entries that name a range ([`stated`]).
    #[cfg(feature = "diagnostics")]
    told: Vec<(usize, u32)>,
    #[cfg(feature = "diagnostics")]
    ranged_named: Vec<usize>,
}

/// The groups of a title call `(count, groups)`, read into `read` (emptied
/// first). A group of an unknown type or with a record count outside
/// 1..=1024, a call of more than 256 groups, and an entry with a value
/// outside the title's mappings, become [`FULL`] (counted).
pub(crate) fn read(count: u32, groups: *const u8, read: &mut Read) {
    read.kept.clear();
    read.dropped = [0; 2];
    read.orders_indirect = false;
    read.widened = 0;
    read.any_access = 0;
    read.textures.clear();
    read.copies.clear();
    read.says.clear();
    read.twins.clear();
    read.refused = 0;
    read.zeroed.clear();
    #[cfg(feature = "diagnostics")]
    {
        read.told.clear();
        read.ranged_named.clear();
    }
    if groups.is_null() || count > MOST_GROUPS {
        #[cfg(feature = "diagnostics")]
        stats::add(stats::UNKNOWN_GROUPS, 1);
        read.keep(FULL);
    } else {
        // SAFETY: the title passes `count` groups.
        let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
        #[cfg(feature = "diagnostics")]
        let mut pairs = stats::PAIRS.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "diagnostics")]
        let pairs = pairs.get_or_insert_with(Default::default);
        #[cfg(feature = "diagnostics")]
        let mut objects = stats::OBJECTS.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "diagnostics")]
        let objects = objects.get_or_insert_with(Default::default);
        for group in groups {
            if group.records.is_null() || group.count == 0 || group.count > MOST_RECORDS {
                #[cfg(feature = "diagnostics")]
                stats::add(stats::UNKNOWN_GROUPS, 1);
                read.keep(FULL);
                continue;
            }
            match group.kind {
                GROUP_BUFFER => {
                    // SAFETY: the group holds `count` buffer barriers.
                    let records = unsafe {
                        std::slice::from_raw_parts(group.records.cast::<BufferRecord>(), group.count as usize)
                    };
                    #[cfg(feature = "diagnostics")]
                    stats::add(stats::BUFFER_ENTRIES, u64::from(group.count));
                    for r in records {
                        let g = Global { sync: r.sync, access: r.access };
                        #[cfg(feature = "diagnostics")]
                        {
                            *pairs.entry(g).or_insert(0) += 1;
                            *objects.entry(r.resource).or_insert(0) += 1;
                        }
                        read.take(g);
                    }
                }
                GROUP_TEXTURE => {
                    // SAFETY: the group holds `count` texture barriers.
                    let records = unsafe {
                        std::slice::from_raw_parts(group.records.cast::<TextureRecord>(), group.count as usize)
                    };
                    #[cfg(feature = "diagnostics")]
                    stats::add(stats::TEXTURE_ENTRIES, u64::from(group.count));
                    for r in records {
                        #[cfg(feature = "diagnostics")]
                        {
                            *pairs.entry(Global { sync: r.sync, access: r.access }).or_insert(0) += 1;
                            if r.sub[1] != 0 || r.sub[0] != ALL_SUBRESOURCES {
                                read.ranged_named.push(r.resource);
                            } else if let Some(t) = read.told.iter_mut().find(|t| t.0 == r.resource) {
                                t.1 = r.layout[1];
                            } else {
                                read.told.push((r.resource, r.layout[1]));
                            }
                        }
                        read.texture(r);
                    }
                }
                _ => {
                    #[cfg(feature = "diagnostics")]
                    stats::add(stats::UNKNOWN_GROUPS, 1);
                    read.keep(FULL);
                }
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    {
        stats::add(stats::PASSED, read.kept.len() as u64);
        stats::add(stats::DROPPED_BEFORE, u64::from(read.dropped[0]));
        stats::add(stats::DROPPED_AFTER, u64::from(read.dropped[1]));
        stats::add(stats::CALLS, 1);
        stats::add(stats::TEXTURES_PASSED, read.textures.len() as u64);
        stats::add(stats::TEXTURES_REFUSED, u64::from(read.refused));
        if read.kept.is_empty() && read.textures.is_empty() {
            stats::add(stats::EMPTY_CALLS, 1);
        }
        if read.orders_indirect {
            stats::add(stats::CALLS_ORDERING_INDIRECT, 1);
        }
    }
}

impl Read {
    /// The kept entries that order execute-indirect after them also order
    /// the clamp's read of the record, a compute shader's (`crate::indirect`)
    /// that stands between them and the fetch: SyncAfter EXECUTE_INDIRECT gets
    /// COMPUTE_SHADING, AccessAfter INDIRECT_ARGUMENT gets SHADER_RESOURCE.
    /// (vkd3d-proton's mapping of the two has both already; D3D12 does not
    /// promise it.)
    fn widen(&mut self) {
        for g in &mut self.kept {
            let before = *g;
            if g.sync[1] & SYNC_EXECUTE_INDIRECT != 0 {
                g.sync[1] |= SYNC_COMPUTE_SHADING;
            }
            if g.access[1] & ACCESS_INDIRECT_ARGUMENT != 0 {
                g.access[1] |= ACCESS_SHADER_RESOURCE;
            }
            self.widened += u32::from(*g != before);
        }
    }

    /// The kept entries whose access pair D3D12 refuses in a global barrier
    /// ([`Global::global_takes`]: the title states them of one buffer)
    /// keep their syncs, which order, and name any access before and
    /// after.
    fn host_access(&mut self) {
        for g in &mut self.kept {
            if !g.global_takes() {
                g.access = [ACCESS_COMMON, ACCESS_COMMON];
                self.any_access += 1;
            }
        }
        #[cfg(feature = "diagnostics")]
        stats::add(stats::ANY_ACCESS, u64::from(self.any_access));
    }

    /// One texture entry of a group, as a barrier on the texture's host
    /// texture (made now if it is not: the module's notes), with what it
    /// says to the list and to the texture's twin.
    fn texture(&mut self, r: &TextureRecord) {
        use windows::core::Interface;
        let resource = r.resource as crate::object::This;
        let Some((copy, twin)) = (!resource.is_null()).then(|| crate::resource::host_side(resource)).flatten() else {
            self.refused += 1;
            return;
        };
        // A texture of the layer's own (an object at a loaded handle,
        // `crate::resource::HostTexture::rest`): its uses move it.
        if copy.rest().is_some() {
            return;
        }
        let depth_unordered = crate::resource::depth_and_unordered(resource);
        let [before, after] = [0, 1].map(|i| side(r.layout[i], r.access[i], r.sync[i], depth_unordered));
        let at = match self.copies.iter().position(|c| std::sync::Arc::ptr_eq(c, &copy)) {
            Some(at) => at,
            None => {
                self.copies.push(copy.clone());
                self.copies.len() - 1
            }
        };
        if let Some(twin) = twin {
            // The shaders' unordered access is the twin's, a texture the
            // entry does not name: its sync and access also as a global
            // barrier, which orders the twin's writes and reads as the
            // entry orders the depth texture's.
            self.take(Global { sync: r.sync, access: r.access });
            let [from, to] = r.layout;
            if to == LAYOUT_UNORDERED_ACCESS && !matches!(from, LAYOUT_UNORDERED_ACCESS | LAYOUT_UNDEFINED) {
                self.twins.push((true, at, twin, r.sub));
            } else if from == LAYOUT_UNORDERED_ACCESS && !matches!(to, LAYOUT_UNORDERED_ACCESS | LAYOUT_UNDEFINED) {
                self.twins.push((false, at, twin, r.sub));
            }
        }
        if self.direct && zeroes(r, &copy.texture) {
            self.zeroed.push(self.textures.len());
        }
        self.textures.push(Texture {
            sync: [before.2, after.2],
            access: [before.1, after.1],
            layout: [before.0, after.0],
            resource: copy.texture.as_raw(),
            sub: r.sub,
            flags: r.flags,
        });
        self.says.push((at, written_layout(r.layout[1])));
    }

    fn keep(&mut self, g: Global) {
        self.orders_indirect |= g.orders_indirect();
        self.kept.push(g);
    }

    /// One entry of a group: kept, dropped, or made [`FULL`].
    fn take(&mut self, g: Global) {
        if !g.known() {
            #[cfg(feature = "diagnostics")]
            stats::add(stats::UNKNOWN_VALUES, 1);
            self.keep(FULL);
        } else if g.sync[0] == SYNC_NONE {
            self.dropped[0] += 1;
        } else if g.sync[1] == SYNC_NONE {
            self.dropped[1] += 1;
        } else {
            self.keep(g);
        }
    }
}

/// The ops line of a title call `(count, groups)` that [`read`] read into
/// `read`: each entry in the title's order, then what was kept, and what the
/// host was given (`recorded`).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe(count: u32, groups: *const u8, read: &Read, recorded: &str) -> String {
    let mut text = String::from("title barriers:");
    if groups.is_null() || count > MOST_GROUPS {
        text.push_str(&format!(" {count} groups at {groups:?}: not read"));
    } else {
        // SAFETY: as in `read`.
        let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
        let mut first = true;
        for group in groups {
            let mut entry = |s: String| {
                text.push_str(if first { " " } else { "; " });
                text.push_str(&s);
                first = false;
            };
            match group.kind {
                _ if group.records.is_null() || group.count == 0 || group.count > MOST_RECORDS => {
                    entry(format!("group of type {} with {} records: not read", group.kind, group.count))
                }
                GROUP_BUFFER => {
                    // SAFETY: as in `read`.
                    let records = unsafe {
                        std::slice::from_raw_parts(group.records.cast::<BufferRecord>(), group.count as usize)
                    };
                    for r in records {
                        let range = if (r.offset, r.size) == (0, u64::MAX) {
                            String::new()
                        } else {
                            format!(" range {:#x}+{:#x}", r.offset, r.size)
                        };
                        entry(format!(
                            "buffer {:#x}{range} {}",
                            r.resource,
                            Global { sync: r.sync, access: r.access }.text()
                        ));
                    }
                }
                GROUP_TEXTURE => {
                    // SAFETY: as in `read`.
                    let records = unsafe {
                        std::slice::from_raw_parts(group.records.cast::<TextureRecord>(), group.count as usize)
                    };
                    for r in records {
                        let s = r.sub;
                        entry(format!(
                            "texture {:#x} sub {}+{} {}+{} plane {}+{} {} layout {}>{} flags {:#x}",
                            r.resource,
                            s[0],
                            s[1],
                            s[2],
                            s[3],
                            s[4],
                            s[5],
                            Global { sync: r.sync, access: r.access }.text(),
                            layout_name(r.layout[0]),
                            layout_name(r.layout[1]),
                            r.flags
                        ));
                    }
                }
                kind => entry(format!("group of unknown type {kind} with {} records", group.count)),
            }
        }
    }
    let widened = if read.widened > 0 {
        format!(" ({} given COMPUTE_SHADING / SHADER_RESOURCE for the clamp's read)", read.widened)
    } else {
        String::new()
    };
    let widened = if read.any_access > 0 {
        format!("{widened} ({} given any access: pairs no global barrier takes)", read.any_access)
    } else {
        widened
    };
    text.push_str(&format!(
        " -> {} global{widened}, {} dropped (SyncBefore NONE {}, SyncAfter NONE {}){}; {recorded}",
        read.kept.len(),
        read.dropped[0] + read.dropped[1],
        read.dropped[0],
        read.dropped[1],
        if read.orders_indirect { ", orders execute-indirect" } else { "" },
    ));
    text
}

/// A wait of the layer's own: what follows it, and why.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// After the clamp's dispatch, before the executions read its scratch
    /// (`crate::indirect`).
    ClampAfter,
    /// Before a buffer-only copy on the card (`crate::list` `copy_owned` and
    /// `owned_footprint_source`): may use a scoped barrier that does not drain
    /// `RENDER_TARGET` or `DEPTH_STENCIL` pipelines (`LARP_SCOPED_COPY_BARRIER`).
    BufferCopyBefore,
    /// Between the two copies through a list buffer of `copy_owned`.
    CopyBetween,
    /// After a buffer-only copy on the card (`crate::list` `copy_owned` and
    /// `crate::passrec` constant copies).
    BufferCopyAfter,
    /// Before a texture-involved copy on the card (`crate::list` `read_back`
    /// `CopyTextureRegion`): always keeps full `SYNC_ALL` because the source
    /// texture may have just been written by `RENDER_TARGET`/`DEPTH_STENCIL`.
    TextureCopyBefore,
    /// After a texture-involved copy on the card (`crate::list` `read_back`
    /// `CopyTextureRegion`): always keeps full `SYNC_ALL` to guard both buffer
    /// consumers and subsequent RT/DS writes to the source texture (WAR).
    TextureCopyAfter,
    /// Before the byte dump's copies (`LARP_DUMP_DRAW_BYTES`).
    #[cfg(feature = "diagnostics")]
    Dump,
}

fn parse_scoped_copy_barriers(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

/// Whether buffer-only copy waits (`Wait::BufferCopyBefore` / `Wait::BufferCopyAfter`)
/// narrow `SYNC_ALL` to buffer/shader/copy/RT stages so active `RENDER_TARGET` and
/// `DEPTH_STENCIL` work is not drained (`LARP_SCOPED_COPY_BARRIER=1`, opt-in / default off).
/// Leaving `LARP_SCOPED_COPY_BARRIER` unset (or `0`/`off`/`false`/`no`) preserves legacy
/// full `SYNC_ALL` waits.
pub(crate) fn scoped_copy_barriers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_scoped_copy_barriers(std::env::var("LARP_SCOPED_COPY_BARRIER").ok().as_deref());
        if on {
            tracing::info!("barriers: LARP_SCOPED_COPY_BARRIER=1, using scoped buffer copy waits");
        }
        on
    })
}

impl Wait {
    /// Pure helper for [`Wait::global`], parameterized by `scoped` and
    /// `raytracing` so unit tests can assert every mask bit deterministically.
    fn global_for(self, scoped: bool, raytracing: bool) -> Global {
        let buffer_sync = || {
            let mut sync = SYNC_ALL_SHADING
                | SYNC_COMPUTE_SHADING
                | SYNC_COPY
                | SYNC_INDEX_INPUT
                | SYNC_EXECUTE_INDIRECT
                | SYNC_PREDICATION
                | SYNC_CLEAR_UAV;
            if raytracing {
                sync |= SYNC_RAYTRACING | SYNC_BUILD_RTAS | SYNC_COPY_RTAS;
            }
            sync
        };
        let buffer_access = || {
            let mut access = ACCESS_VERTEX_BUFFER
                | ACCESS_CONSTANT_BUFFER
                | ACCESS_INDEX_BUFFER
                | ACCESS_UNORDERED_ACCESS
                | ACCESS_SHADER_RESOURCE
                | ACCESS_INDIRECT_ARGUMENT
                | ACCESS_PREDICATION
                | ACCESS_COPY_DEST
                | ACCESS_COPY_SOURCE;
            if raytracing {
                access |= ACCESS_RTAS_READ | ACCESS_RTAS_WRITE;
            }
            access
        };
        match self {
            Wait::ClampAfter => Global {
                sync: [SYNC_COMPUTE_SHADING, SYNC_EXECUTE_INDIRECT],
                access: [ACCESS_UNORDERED_ACCESS, ACCESS_INDIRECT_ARGUMENT],
            },
            Wait::BufferCopyBefore if scoped => Global {
                sync: [buffer_sync(), SYNC_COPY],
                access: [buffer_access(), ACCESS_COPY_SOURCE | ACCESS_COPY_DEST],
            },
            Wait::BufferCopyBefore | Wait::TextureCopyBefore => {
                Global { sync: [SYNC_ALL, SYNC_COPY], access: [ACCESS_COMMON, ACCESS_COMMON] }
            }
            Wait::CopyBetween => Global { sync: [SYNC_COPY, SYNC_COPY], access: [ACCESS_COPY_SOURCE, ACCESS_COPY_DEST] },
            Wait::BufferCopyAfter if scoped => Global {
                sync: [SYNC_COPY, buffer_sync()],
                access: [ACCESS_COPY_SOURCE | ACCESS_COPY_DEST, buffer_access()],
            },
            Wait::BufferCopyAfter | Wait::TextureCopyAfter => {
                Global { sync: [SYNC_COPY, SYNC_ALL], access: [ACCESS_COPY_SOURCE | ACCESS_COPY_DEST, ACCESS_COMMON] }
            }
            #[cfg(feature = "diagnostics")]
            Wait::Dump => Global { sync: [SYNC_ALL, SYNC_COPY], access: [ACCESS_COMMON, ACCESS_COMMON] },
        }
    }

    /// The global barrier it is: from the accesses that may have written
    /// what follows reads, to the access that follows.
    /// - After the clamp: its compute writes before; the fetch after.
    /// - Before a buffer copy: buffer-producing stages (never draining
    ///   `RENDER_TARGET`/`DEPTH_STENCIL` when `LARP_SCOPED_COPY_BARRIER=1`);
    ///   the copy after.
    /// - Before a texture copy: full `SYNC_ALL` before; the copy after.
    /// - Between the two copies through a list buffer: the first copy's
    ///   read of a range the second writes.
    /// - After a buffer copy: copy reads and writes before (preserving WAR);
    ///   buffer-consuming/producing stages after.
    /// - After a texture copy: copy reads and writes before; anything after.
    /// - Before the dump's copies: anything before; the copies after.
    ///
    /// A global barrier whose access before is any (COMMON) has any after:
    /// D3D12 refuses another (the list does not close; vkd3d-proton takes
    /// it), so such a wait names what follows by its sync.
    fn global(self) -> Global {
        let scoped = scoped_copy_barriers();
        self.global_for(scoped, scoped && crate::rt::active())
    }

    #[cfg(feature = "diagnostics")]
    fn name(self) -> &'static str {
        match self {
            Wait::ClampAfter => "after a clamp",
            Wait::BufferCopyBefore => "before a buffer copy on the card",
            Wait::CopyBetween => "between the copies through a list buffer",
            Wait::BufferCopyAfter => "after a buffer copy on the card",
            Wait::TextureCopyBefore => "before a texture copy on the card",
            Wait::TextureCopyAfter => "after a texture copy on the card",
            Wait::Dump => "before the dump's copies of the draw above",
        }
    }

    #[cfg(feature = "diagnostics")]
    fn site(self) -> usize {
        match self {
            Wait::ClampAfter => stats::SITE_CLAMP_AFTER,
            Wait::BufferCopyBefore | Wait::TextureCopyBefore => stats::SITE_COPY_BEFORE,
            Wait::CopyBetween => stats::SITE_COPY_BETWEEN,
            Wait::BufferCopyAfter | Wait::TextureCopyAfter => stats::SITE_COPY_AFTER,
            Wait::Dump => stats::SITE_DUMP,
        }
    }
}

/// Records the wait `wait` of the layer's own into `list`: its global
/// barrier ([`Wait::global`]).
pub(crate) fn wait(list: &HostList, wait: Wait) {
    list.noted_barrier();
    #[cfg(feature = "diagnostics")]
    {
        let line = || format!("wait (ours, {}): global {}", wait.name(), wait.global().text());
        if wait == Wait::Dump {
            // (Not the dump's draw's number for what follows.)
            crate::capture::keep_last_op(|| list.note_op(line));
        } else {
            list.note_op(line);
        }
        recorded(list, wait.site());
    }
    #[cfg(feature = "diagnostics")]
    crate::passes::by(wait.site());
    record(&list.list7, &[wait.global()], &[]);
}

/// The sync bits a compute list's barriers take: every stage but the
/// graphics ones (draw, index input, vertex and pixel shading, depth,
/// targets, resolve), the clear of an unordered view and video. (These
/// sets and [`compute_layout`] are what the D3D12 runtime takes in a
/// compute list: with any other bit or layout the list does not close,
/// tried bit by bit on the software adapter.)
const COMPUTE_SYNC: u32 = SYNC_ALL
    | SYNC_COMPUTE_SHADING
    | SYNC_RAYTRACING
    | SYNC_COPY
    | SYNC_EXECUTE_INDIRECT
    | SYNC_ALL_SHADING
    | SYNC_NON_PIXEL_SHADING
    | SYNC_EMIT_RTAS_INFO
    | SYNC_BUILD_RTAS
    | SYNC_COPY_RTAS;
const SYNC_NON_PIXEL_SHADING: u32 = 0x2000;
const SYNC_EMIT_RTAS_INFO: u32 = 0x4000;
/// The access bits they take: what a compute shader, a copy or an
/// acceleration structure's build reads and writes.
const COMPUTE_ACCESS: u32 = ACCESS_CONSTANT_BUFFER
    | ACCESS_UNORDERED_ACCESS
    | ACCESS_SHADER_RESOURCE
    | ACCESS_INDIRECT_ARGUMENT
    | ACCESS_COPY_DEST
    | ACCESS_COPY_SOURCE
    | ACCESS_RTAS_READ
    | ACCESS_RTAS_WRITE;

/// Whether a compute list's barriers name texture layout `layout`: the
/// layouts of no queue's own that a compute shader or a copy uses, and the
/// compute queue's own (24 to 29). Not a target's, a depth target's, a
/// resolve's, a shading-rate image's or the direct queue's own.
fn compute_layout(layout: u32) -> bool {
    matches!(
        layout,
        LAYOUT_UNDEFINED
            | LAYOUT_COMMON
            | LAYOUT_GENERIC_READ
            | LAYOUT_UNORDERED_ACCESS
            | LAYOUT_SHADER_RESOURCE
            | LAYOUT_COPY_SOURCE
            | LAYOUT_COPY_DEST
            | 24..=29
    )
}

/// One side of a barrier, `(sync, access)`, as a compute list takes it
/// (`None`: as it is). A sync that names a graphics stage becomes ALL,
/// which waits for at least as much; the access loses the bits of the
/// graphics stages, which nothing a compute list runs has (none left:
/// any access).
fn compute_side(sync: u32, access: u32) -> Option<(u32, u32)> {
    let narrowed = if access == ACCESS_NO_ACCESS { access } else { access & COMPUTE_ACCESS };
    // (Any access goes with every stage.)
    let widened = if sync & !COMPUTE_SYNC != 0 || (narrowed == ACCESS_COMMON && access != ACCESS_COMMON) { SYNC_ALL } else { sync };
    ((narrowed, widened) != (access, sync)).then_some((widened, narrowed))
}

/// A texture barrier of a compute list's that names a layout of the
/// graphics stages ([`compute_layout`]), which a compute list cannot
/// record: kept for a list of the graphics queue's
/// (`crate::host::Host::moved_send`), ahead of the submission where the
/// texture leaves such a layout (the compute list finds it in the layout
/// it uses), behind it where it only enters one. The texture is held by
/// the list that recorded the barrier until its reset, which also forgets
/// the barrier if the list was not submitted ([`forget_moved`]).
struct Moved {
    list: usize,
    ahead: bool,
    barrier: Texture,
}

// SAFETY: the barrier's borrowed texture is held by the host list it was
// recorded for until that list is reset, on whichever thread.
unsafe impl Send for Moved {}

static MOVED: std::sync::Mutex<Vec<Moved>> = std::sync::Mutex::new(Vec::new());
/// How many [`MOVED`] holds (not to lock it for nothing), and how many
/// were ever moved, for the warning.
static MOVED_HELD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static MOVED_EVER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The barriers moved off the compute list at `list` (its raw pointer)
/// since they were last taken or forgotten: those for ahead of its
/// submission and those for behind it, each in recorded order.
pub(crate) fn take_moved(list: usize) -> Option<[Vec<Texture>; 2]> {
    use std::sync::atomic::Ordering::Relaxed;
    if MOVED_HELD.load(Relaxed) == 0 {
        return None;
    }
    let mut moved = MOVED.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = [Vec::new(), Vec::new()];
    moved.retain(|m| {
        if m.list == list {
            out[usize::from(!m.ahead)].push(m.barrier);
        }
        m.list != list
    });
    MOVED_HELD.store(moved.len(), Relaxed);
    (!(out[0].is_empty() && out[1].is_empty())).then_some(out)
}

/// The compute list at `list` is recorded anew: what was moved off its
/// last recording and not taken goes with it.
pub(crate) fn forget_moved(list: usize) {
    let _ = take_moved(list);
}

/// One `Barrier` call of the global barriers `globals` and the texture
/// barriers `textures` (not both empty), a group of each kind there is.
/// Into a compute list (`crate::queues::real_compute`) as such a list
/// takes them: a global barrier that names a graphics stage becomes the
/// full one ([`FULL`]); a texture barrier's sides are narrowed
/// ([`compute_side`]); one between layouts a compute list does not name
/// is not recorded here but moved to the graphics queue ([`Moved`]).
fn record(list7: &ID3D12GraphicsCommandList7, globals: &[Global], textures: &[Texture]) {
    if crate::queues::compute_list(list7) {
        record_compute(list7, globals, textures);
    } else {
        record_plain(list7, globals, textures);
    }
}

/// [`record`] into a compute list.
fn record_compute(list7: &ID3D12GraphicsCommandList7, globals: &[Global], textures: &[Texture]) {
    let globals: Vec<Global> = globals
        .iter()
        .map(|g| {
            let changed = (0..2).any(|side| compute_side(g.sync[side], g.access[side]).is_some());
            if changed { FULL } else { *g }
        })
        .collect();
    let mut here: Vec<Texture> = Vec::with_capacity(textures.len());
    for t in textures {
        if compute_layout(t.layout[0]) && compute_layout(t.layout[1]) {
            let mut t = *t;
            for side in 0..2 {
                if let Some((sync, access)) = compute_side(t.sync[side], t.access[side]) {
                    (t.sync[side], t.access[side]) = (sync, access);
                }
            }
            here.push(t);
            continue;
        }
        use std::sync::atomic::Ordering::Relaxed;
        let ahead = !compute_layout(t.layout[0]);
        let ever = MOVED_EVER.fetch_add(1, Relaxed) + 1;
        if ever.is_power_of_two() {
            tracing::warn!(
                from = t.layout[0],
                to = t.layout[1],
                ahead,
                count = ever,
                "compute queue (LARP_COMPUTE_QUEUE=compute): a texture barrier of a compute list names a layout of the \
                 graphics stages; it is moved to the graphics queue, ahead of the list's submission or behind it"
            );
        }
        let mut moved = MOVED.lock().unwrap_or_else(|e| e.into_inner());
        moved.push(Moved { list: list7.as_raw() as usize, ahead, barrier: *t });
        MOVED_HELD.store(moved.len(), Relaxed);
    }
    if !(globals.is_empty() && here.is_empty()) {
        record_plain(list7, &globals, &here);
    }
}

/// `LARP_FOLD_LISTS` (`crate::host::fold_lists`): title barriers a direct
/// list of barriers alone recorded ([`record`] took them as they are),
/// recorded again at the end of the direct list before it.
pub(crate) fn record_folded(list7: &ID3D12GraphicsCommandList7, globals: &[Global], textures: &[Texture]) {
    record_plain(list7, globals, textures);
}

/// [`record`], the barriers as they are.
fn record_plain(list7: &ID3D12GraphicsCommandList7, globals: &[Global], textures: &[Texture]) {
    let mut groups = [D3D12_BARRIER_GROUP::default(), D3D12_BARRIER_GROUP::default()];
    let mut count = 0;
    if !globals.is_empty() {
        groups[count] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: globals.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: globals.as_ptr().cast() },
        };
        count += 1;
    }
    if !textures.is_empty() {
        groups[count] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: textures.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: textures.as_ptr().cast() },
        };
        count += 1;
    }
    // SAFETY: an open list; `Global` has `D3D12_GLOBAL_BARRIER`'s layout
    // and `Texture` `D3D12_TEXTURE_BARRIER`'s, the barriers outlive the
    // call, and the textures they borrow are held by the caller.
    unsafe { list7.Barrier(&groups[..count]) };
}

/// A title call `(count, groups)` on `list`: read, and recorded as one
/// `Barrier` call of its buffer entries as global barriers (those
/// ordering execute-indirect widened for the clamp's read,
/// [`Read::widen`]) and its texture entries as texture barriers (nothing
/// when no entry is left), with the copies of depth textures' twins ahead
/// of and behind it ([`Read::twins`]). The list is told what the entries
/// say of each texture (`HostList::stated`). Whether an entry orders
/// execute-indirect after it.
pub(crate) fn title_groups(list: &HostList, count: u32, groups: *const u8) -> bool {
    thread_local! {
        static READ: std::cell::RefCell<Read> = Default::default();
    }
    READ.with_borrow_mut(|read| {
        // SAFETY: a plain query on a live list.
        read.direct = unsafe { list.list7.GetType() } == windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT;
        self::read(count, groups, read);
        read.widen();
        read.host_access();
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            let recorded = if read.kept.is_empty() && read.textures.is_empty() {
                "nothing recorded".to_owned()
            } else {
                format!(
                    "one Barrier call of {} global and {} texture barriers ({} twins given their depth textures, {} depth textures their twins)",
                    read.kept.len(),
                    read.textures.len(),
                    read.twins.iter().filter(|t| t.0).count(),
                    read.twins.iter().filter(|t| !t.0).count(),
                )
            };
            describe(count, groups, read, &recorded)
        });
        #[cfg(feature = "diagnostics")]
        stated(list, read);
        for (texture, &(at, says)) in read.textures.iter().zip(&read.says) {
            list.stated(&read.copies[at], texture.sub, texture.layout[1], says);
        }
        // `LARP_FOLD_LISTS` (`crate::host::fold_lists`): the barriers kept
        // as recorded; a call that records copies of twins or clears too
        // keeps its list from being folded.
        if !read.twins.is_empty() {
            list.fold_spoil();
        }
        let fast = twin_fast() && read.zeroed.is_empty();
        for (_, at, twin, sub) in read.twins.iter().filter(|t| !t.0) {
            use windows::core::Interface;
            let depth = &read.copies[*at];
            let fused = if fast { twin_fused_entry(&read.textures, depth.texture.as_raw(), *sub) } else { None };
            match (list.twin_out(depth, twin, *sub, fused.is_some()), fused) {
                (Some(true), Some(entry)) => {
                    fuse_back(&mut read.textures[entry], &depth_written(depth)[1]);
                    crate::resource::TWIN_FAST[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                (Some(_), _) if fast => {
                    crate::resource::TWIN_FAST[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
        }
        if !(read.kept.is_empty() && read.textures.is_empty()) {
            if !read.kept.is_empty() {
                list.noted_barrier();
            }
            #[cfg(feature = "diagnostics")]
            crate::passes::by(stats::SITE_TITLE);
            if read.zeroed.is_empty() {
                record(&list.list7, &read.kept, &read.textures);
                list.fold_groups(&read.kept, &read.textures);
            } else {
                list.fold_spoil();
                zero_textures(list, read);
            }
            #[cfg(feature = "diagnostics")]
            recorded(list, stats::SITE_TITLE);
        }
        for (_, at, twin, sub) in read.twins.iter().filter(|t| t.0) {
            list.twin_in(&read.copies[*at], twin, *sub);
        }
        // (The list holds the textures from here: `HostList::stated`.)
        read.textures.clear();
        read.copies.clear();
        read.twins.clear();
        read.orders_indirect
    })
}

const SYNC_RENDER_TARGET: u32 = 0x40;
const ACCESS_RENDER_TARGET: u32 = 0x8;

/// Whether title entry `r` on host texture `texture` takes it out of the
/// undefined layout with the discard flag straight into a layout the title
/// only reads it in, on a render target placed in an alias pool's heap
/// (`crate::poolheap::pooled`). The title does this to textures it then
/// reads without having written them (the Series S profile's focus view
/// samples two 1920x1080 targets so every frame):
/// the console's discard of a compressed target leaves its metadata
/// saying cleared, and the reads give zero. The host's discard leaves the
/// memory as it is, here other members' last writes: the focus view drew
/// them as green and yellow blocks over the top of the picture. A texture
/// of memory of its own came out right only because its memory was new.
/// So such a texture is cleared to zero on the host instead (typed render
/// targets; a typeless one is left as it was).
fn zeroes(r: &TextureRecord, texture: &ID3D12Resource) -> bool {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    if !discarded_into_read(r.layout, r.flags) {
        return false;
    }
    // SAFETY: a plain query on a live resource.
    let desc = unsafe { texture.GetDesc() };
    desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        && desc.SampleDesc.Count <= 1
        && !typeless(desc.Format.0 as u32)
        && crate::poolheap::pooled(texture)
}

/// An entry from the undefined layout, with the discard flag, into a
/// layout the title only reads a texture in ([`zeroes`]).
fn discarded_into_read(layout: [u32; 2], flags: u32) -> bool {
    layout[0] == LAYOUT_UNDEFINED && flags & 1 != 0 && layout[1] != LAYOUT_UNDEFINED && !written_layout(layout[1])
}

/// A typeless format (`DXGI_FORMAT_*_TYPELESS`), which a render target view
/// cannot be made in.
fn typeless(format: u32) -> bool {
    matches!(format, 1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 44 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 90 | 92 | 94 | 97)
}

/// Records the call's barriers with the entries [`zeroes`] picked sent to
/// RENDER_TARGET, clears what those name to zero, and takes them on to the
/// layout the title named.
fn zero_textures(list: &HostList, read: &Read) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static CLEARED: AtomicU64 = AtomicU64::new(0);
    let mut first = read.textures.clone();
    let mut then = Vec::with_capacity(read.zeroed.len());
    for &i in &read.zeroed {
        let t = read.textures[i];
        first[i].layout[1] = LAYOUT_RENDER_TARGET;
        first[i].access[1] = ACCESS_RENDER_TARGET;
        first[i].sync[1] = SYNC_RENDER_TARGET;
        then.push(Texture {
            sync: [SYNC_RENDER_TARGET, t.sync[1]],
            access: [ACCESS_RENDER_TARGET, t.access[1]],
            layout: [LAYOUT_RENDER_TARGET, t.layout[1]],
            resource: t.resource,
            sub: t.sub,
            flags: 0,
        });
    }
    record(&list.list7, &read.kept, &first);
    for &i in &read.zeroed {
        let t = &read.textures[i];
        // SAFETY: the texture is borrowed from `read.copies`, live for the call.
        let Some(texture) = (unsafe { ID3D12Resource::from_raw_borrowed(&t.resource) }) else { continue };
        clear_range(&list.list7, texture, t.sub);
    }
    record(&list.list7, &[], &then);
    if CLEARED.fetch_add(read.zeroed.len() as u64, Relaxed) == 0 {
        tracing::info!(
            "alias pool: a render target the title takes to a read layout with discard is cleared to zero, as the console's \
             discard leaves it (said once)"
        );
    }
}

/// Clears subresource range `sub` (a [`Texture::sub`]) of render target
/// `texture`, in RENDER_TARGET, to zero.
fn clear_range(list: &ID3D12GraphicsCommandList7, texture: &ID3D12Resource, sub: [u32; 6]) {
    use windows::Win32::Graphics::Direct3D12::*;
    thread_local! {
        static VIEW: std::cell::OnceCell<Option<ID3D12DescriptorHeap>> = const { std::cell::OnceCell::new() };
    }
    // SAFETY: a plain query on a live resource.
    let desc = unsafe { texture.GetDesc() };
    let mips = u32::from(desc.MipLevels).max(1);
    let slices = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize).max(1) };
    let (mip_range, slice_range) = if sub[0] == ALL_SUBRESOURCES {
        (0..mips, 0..slices)
    } else if sub[1] == 0 {
        let (mip, slice) = (sub[0] % mips, (sub[0] / mips) % slices);
        (mip..mip + 1, slice..slice + 1)
    } else {
        (sub[0]..(sub[0] + sub[1]).min(mips), sub[2]..(sub[2] + sub[3].max(1)).min(slices))
    };
    VIEW.with(|view| {
        let Some(heap) = view.get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: a plain creation on our device.
            unsafe {
                host.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
            }
            .ok()
        }) else {
            return;
        };
        let Some(host) = crate::host::host() else { return };
        // SAFETY: a plain query of a live heap.
        let handle = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        for mip in mip_range {
            for slice in slice_range.clone() {
                let mut view = D3D12_RENDER_TARGET_VIEW_DESC { Format: desc.Format, ..Default::default() };
                match desc.Dimension {
                    D3D12_RESOURCE_DIMENSION_TEXTURE3D => {
                        view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE3D;
                        view.Anonymous.Texture3D = D3D12_TEX3D_RTV { MipSlice: mip, FirstWSlice: 0, WSize: u32::MAX };
                    }
                    D3D12_RESOURCE_DIMENSION_TEXTURE2D if desc.DepthOrArraySize > 1 => {
                        view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
                        view.Anonymous.Texture2DArray =
                            D3D12_TEX2D_ARRAY_RTV { MipSlice: mip, FirstArraySlice: slice, ArraySize: 1, PlaneSlice: 0 };
                    }
                    D3D12_RESOURCE_DIMENSION_TEXTURE2D => {
                        view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
                        view.Anonymous.Texture2D = D3D12_TEX2D_RTV { MipSlice: mip, PlaneSlice: 0 };
                    }
                    _ => return,
                }
                // SAFETY: our heap's one slot, a live resource and a view
                // of a subresource it has; the clear reads the view now.
                unsafe {
                    host.device.CreateRenderTargetView(texture, Some(&view), handle);
                    list.ClearRenderTargetView(handle, &[0.0; 4], None);
                }
            }
        }
    });
}

/// A legacy transition of the title's (`ResourceBarrier`) of title texture
/// `resource` from state `before` to `after`, of one subresource or all
/// (`u32::MAX`): the texture barrier between the layouts the specification
/// gives the two states, with every access either holds, recorded as a
/// title entry is ([`title_groups`]). A title texture is driven by
/// enhanced barriers alone.
pub(crate) fn title_transition(list: &HostList, resource: usize, subresource: u32, before: u32, after: u32) {
    let record = TextureRecord {
        sync: [SYNC_ALL, SYNC_ALL],
        access: [ACCESS_COMMON, ACCESS_COMMON],
        layout: [state_layout(before), state_layout(after)],
        resource,
        sub: [subresource, 0, 0, 0, 0, 0],
        flags: 0,
        _pad: 0,
    };
    let group = Group { kind: GROUP_TEXTURE, count: 1, records: std::ptr::from_ref(&record).cast() };
    title_groups(list, 1, std::ptr::from_ref(&group).cast());
}

/// The title's wait for earlier work (pipeline sync 0x420) on `list`: a
/// global barrier ALL / COMMON to ALL / COMMON.
pub(crate) fn sync_wait(list: &HostList) {
    list.noted_barrier();
    #[cfg(feature = "diagnostics")]
    crate::passes::by(stats::SITE_SYNC);
    record(&list.list7, &[FULL], &[]);
    list.fold_groups(&[FULL], &[]);
    #[cfg(feature = "diagnostics")]
    recorded(list, stats::SITE_SYNC);
}

/// The title's wait for earlier work as [`sync_wait`] records it, into
/// `list`, a list of ours; the error of its cast to
/// `ID3D12GraphicsCommandList7` if that fails (the host device's lists
/// have the interface, `crate::host` `enhanced_barriers`).
pub(crate) fn sync_on(list: &ID3D12GraphicsCommandList) -> windows::core::Result<()> {
    record(&list.cast()?, &[FULL], &[]);
    Ok(())
}

/// What `crate::barriers` keeps of a host list's draws and barrier calls
/// (`crate::host::HostList::barrier_marks`), for the list numbered `id`
/// ([`HostList::id`]): taken anew when the number is not the list's now.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct Marks {
    id: u64,
    /// A key of the target set of the list's last draw, and the barrier
    /// calls recorded since ([`drawn`]).
    targets: u64,
    since_draw: u32,
    /// Barrier calls of any kind recorded into the list ([`recorded`],
    /// [`other_barrier`]).
    calls: u64,
    /// The title's barrier calls ordering execute-indirect after them, and
    /// its syncs 0x420 ([`title_ordered_indirect`]).
    ordering: u64,
    /// The layout the title's barriers in this list last stated of each
    /// texture they named ([`stated`]): of the whole texture, or none where
    /// its last entry named a range of subresources.
    stated: std::collections::HashMap<usize, Option<u32>>,
    /// The uses in this list of textures no barrier of the list had named,
    /// each its texture, the host state the use needs and the use's place
    /// in the code: counted when the list is submitted ([`submitted`]).
    pending: Vec<(usize, u32, (&'static str, u32))>,
}

#[cfg(feature = "diagnostics")]
fn marks(list: &HostList) -> std::sync::MutexGuard<'_, Marks> {
    let mut marks = list.barrier_marks();
    let id = list.id();
    if marks.id != id {
        *marks = Marks { id, ..Default::default() };
    }
    marks
}

/// Diagnostics: the layouts a title call states of its textures are kept
/// for the list ([`Marks::stated`]), for [`used`] and
/// [`submitted`]. (A texture a call names both whole and by a range counts
/// as named by the range: the call's order between the two is not kept.)
#[cfg(feature = "diagnostics")]
fn stated(list: &HostList, read: &Read) {
    if read.told.is_empty() && read.ranged_named.is_empty() {
        return;
    }
    let mut marks = marks(list);
    for &(resource, after) in &read.told {
        marks.stated.insert(resource, Some(after));
    }
    for &resource in &read.ranged_named {
        marks.stated.insert(resource, None);
    }
}

/// The host states a texture in layout `layout` (a `D3D12_BARRIER_LAYOUT`)
/// may be used in, by the enhanced barriers specification's table of the
/// accesses each layout is compatible with: shader reads 0x40 | 0x80, depth
/// read 0x20 and write 0x10, render target 0x4, unordered access 0x8, copy
/// destination 0x400 and source 0x800, resolve destination 0x1000 and
/// source 0x2000; as the host has the title's layout ([`side`]). A layout
/// not in the table holds none.
#[cfg(feature = "diagnostics")]
fn layout_holds(layout: u32) -> u32 {
    const SHADER: u32 = 0x40 | 0x80;
    match layout {
        // COMMON; GENERIC_READ.
        0 => SHADER | 0x400 | 0x800,
        1 => SHADER | 0x800,
        // RENDER_TARGET, UNORDERED_ACCESS, DEPTH_STENCIL_WRITE and _READ,
        // SHADER_RESOURCE, COPY_SOURCE, COPY_DEST, RESOLVE_SOURCE and _DEST.
        2 => 0x4,
        3 => 0x8,
        4 => 0x10 | 0x20,
        5 => 0x20,
        // (GENERIC_READ on the host, [`side`]; itself with
        // [`keep_sr_layout`].)
        6 if keep_sr_layout() => SHADER,
        6 => SHADER | 0x800,
        7 => 0x800,
        8 => 0x400,
        9 => 0x2000,
        10 => 0x1000,
        // The back buffer handed to the display: the common layout on the
        // host ([`side`]).
        31 => SHADER | 0x400 | 0x800,
        // The direct queue's COMMON, GENERIC_READ, UNORDERED_ACCESS,
        // SHADER_RESOURCE, COPY_SOURCE, COPY_DEST.
        18 => SHADER | 0x400 | 0x800 | 0x8,
        19 => SHADER | 0x800 | 0x20 | 0x2000,
        20 => 0x8,
        21 => SHADER,
        22 => 0x800,
        23 => 0x400,
        _ => 0,
    }
}

/// Diagnostics: a command of the title's in `list` uses title texture
/// `resource` in a way that needs host state `wanted` (the legacy state of
/// the use: a target, a depth target read or written, a shader's read or
/// unordered access, a copy's or resolve's side), at `at` in the code.
/// Counted by what the title's own barriers said of the texture
/// ([`stats::Moved`]): the layer records no layout change for the use, so
/// the layout the title states must hold it. With a barrier of the texture
/// in the list already, by that; else when the list is submitted
/// ([`submitted`]), by the barriers of the lists submitted before it: the
/// title states a list's first use of a texture in a list of its own,
/// recorded when the lists are submitted and submitted ahead of them
/// (`gctx_barrier_record_transition`'s first uses).
#[cfg(feature = "diagnostics")]
pub(crate) fn used(list: &HostList, resource: usize, wanted: u32, at: &'static std::panic::Location<'static>) {
    use stats::Moved;
    let site = (at.file(), at.line());
    let said = {
        let mut marks = marks(list);
        let Some(&said) = marks.stated.get(&resource) else {
            marks.pending.push((resource, wanted, site));
            return;
        };
        said
    };
    count_move(said, wanted, site, [Moved::Stated, Moved::Other, Moved::Ranged]);
}

/// Diagnostics: `list` is submitted, in the title's order. Its uses of
/// textures no barrier of its own had named ([`used`]) are counted
/// by what the lists submitted before it said, and what its own barriers
/// say is kept for the lists after it ([`stats::NAMED`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn submitted(list: &HostList) {
    use stats::Moved;
    let (pending, stated) = {
        let mut marks = marks(list);
        let stated: Vec<(usize, Option<u32>)> = marks.stated.iter().map(|(&r, &s)| (r, s)).collect();
        (std::mem::take(&mut marks.pending), stated)
    };
    if pending.is_empty() && stated.is_empty() {
        return;
    }
    let said: Vec<Option<Option<u32>>> = {
        let mut named = stats::NAMED.lock().unwrap_or_else(|e| e.into_inner());
        let named = named.get_or_insert_with(Default::default);
        let said = pending.iter().map(|p| named.get(&p.0).copied()).collect();
        named.extend(stated);
        said
    };
    for (&(_, wanted, site), said) in pending.iter().zip(said) {
        match said {
            Some(said) => count_move(said, wanted, site, [Moved::EarlierStated, Moved::EarlierOther, Moved::EarlierRanged]),
            None => count_move(None, wanted, site, [Moved::Never; 3]),
        }
    }
}

/// One use counted ([`stats::MOVED`]): `said`, the layout
/// the title's last barrier left the whole texture in (none: it named a
/// range), holds host state `wanted`, does not, or is none, as `classes`.
#[cfg(feature = "diagnostics")]
fn count_move(said: Option<u32>, wanted: u32, site: (&'static str, u32), classes: [stats::Moved; 3]) {
    // (The common state, no bit: held by the common layouts alone.)
    let holds = |layout: u32| {
        if wanted == 0 { matches!(layout, 0 | 18) } else { layout_holds(layout) & wanted == wanted }
    };
    let class = match said {
        Some(layout) if holds(layout) => classes[0],
        Some(layout) => {
            let mut other = stats::MOVED_OTHER.lock().unwrap_or_else(|e| e.into_inner());
            *other.get_or_insert_with(Default::default).entry((layout, wanted)).or_insert(0) += 1;
            classes[1]
        }
        None => classes[2],
    };
    let mut moved = stats::MOVED.lock().unwrap_or_else(|e| e.into_inner());
    moved.get_or_insert_with(Default::default).entry(site).or_insert([0; 7])[class as usize] += 1;
}

/// A host barrier call of site `site` was recorded into `list`.
#[cfg(feature = "diagnostics")]
pub(crate) fn recorded(list: &HostList, site: usize) {
    stats::add(site, 1);
    let mut marks = marks(list);
    marks.since_draw += 1;
    marks.calls += 1;
}

/// A barrier call of no site above was recorded into `list` (the title's
/// legacy barriers): for [`epochs`] only.
#[cfg(feature = "diagnostics")]
pub(crate) fn other_barrier(list: &HostList) {
    marks(list).calls += 1;
}

/// A title barrier call with an entry ordering execute-indirect after it,
/// or a sync 0x420, was recorded into `list`: for [`epochs`].
#[cfg(feature = "diagnostics")]
pub(crate) fn title_ordered_indirect(list: &HostList) {
    marks(list).ordering += 1;
}

/// The barrier calls of any kind recorded into `list` so far, and the
/// title's calls ordering execute-indirect ([`Marks`]): what
/// `crate::draw::State`'s count of unordered views compares.
#[cfg(feature = "diagnostics")]
pub(crate) fn epochs(list: &HostList) -> (u64, u64) {
    let marks = marks(list);
    (marks.calls, marks.ordering)
}

/// A draw into the target set `targets` (a key of its handles) is
/// recorded into `list`: the barrier calls recorded since the list's last
/// draw into the same set are counted (each may end a render pass that
/// the draws could have shared).
#[cfg(feature = "diagnostics")]
pub(crate) fn drawn(list: &HostList, targets: u64) {
    let mut marks = marks(list);
    if marks.targets == targets {
        stats::add(stats::BETWEEN_DRAWS, u64::from(marks.since_draw));
    }
    marks.targets = targets;
    marks.since_draw = 0;
}

/// What orders the record of an indirect execution of the title's own
/// record on the host (counted).
#[cfg(feature = "diagnostics")]
pub(crate) enum Execution {
    /// Unclamped, the record in an unordered access range bound earlier in
    /// its host list; whether a title barrier ordering execute-indirect
    /// stands after the last such bind.
    Bound(bool),
    /// Unclamped, the record bound as a UAV nowhere earlier in its host
    /// list (written in another list, or not by a shader).
    Elsewhere,
    /// Clamped (the clamp reads the record in a shader).
    Clamped,
}

/// An indirect execution of the title's record, `first` of its host list.
#[cfg(feature = "diagnostics")]
pub(crate) fn execution(e: Execution, first: bool) {
    stats::add(
        match e {
            Execution::Bound(true) => stats::INDIRECT_BOUND_ORDERED,
            Execution::Bound(false) => stats::INDIRECT_BOUND_OPEN,
            Execution::Elsewhere => stats::INDIRECT_ELSEWHERE,
            Execution::Clamped => stats::INDIRECT_CLAMPED,
        },
        1,
    );
    if first {
        stats::add(stats::INDIRECT_FIRST, 1);
    }
}

/// A command binding an unordered access view that a command which may
/// store bound earlier in its host list, with no barrier call between
/// (`indirect`: an indirect execution), counted.
#[cfg(feature = "diagnostics")]
pub(crate) fn unordered(indirect: bool) {
    stats::add(if indirect { stats::UNORDERED_INDIRECT } else { stats::UNORDERED_OTHER }, 1);
}

/// A pipeline sync of the title's: vt+0x418 (`cache`, a cache write-back
/// or invalidate) or vt+0x420 (a wait for earlier work), counted and noted.
#[cfg(feature = "diagnostics")]
pub(crate) fn sync_seen(list: &HostList, cache: bool, flags: u32, control: u32, recorded: &str) {
    stats::add(if cache { stats::SYNC_418 } else { stats::SYNC_420 }, 1);
    list.note_op(|| {
        format!(
            "pipeline sync {} flags {flags:#x} control {control:#x}: {recorded}",
            if cache { "0x418 (caches)" } else { "0x420 (wait for earlier work)" }
        )
    });
}

#[cfg(feature = "diagnostics")]
pub(crate) mod stats {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use super::Global;

    pub(crate) const CALLS: usize = 0;
    pub(crate) const BUFFER_ENTRIES: usize = 1;
    pub(crate) const TEXTURE_ENTRIES: usize = 2;
    pub(crate) const PASSED: usize = 3;
    pub(crate) const DROPPED_BEFORE: usize = 4;
    pub(crate) const DROPPED_AFTER: usize = 5;
    pub(crate) const EMPTY_CALLS: usize = 6;
    pub(crate) const UNKNOWN_GROUPS: usize = 7;
    pub(crate) const UNKNOWN_VALUES: usize = 8;
    pub(crate) const CALLS_ORDERING_INDIRECT: usize = 9;
    pub(crate) const INDIRECT_FIRST: usize = 10;
    pub(crate) const INDIRECT_BOUND_ORDERED: usize = 11;
    pub(crate) const INDIRECT_BOUND_OPEN: usize = 12;
    pub(crate) const INDIRECT_ELSEWHERE: usize = 13;
    pub(crate) const INDIRECT_CLAMPED: usize = 14;
    pub(crate) const SITE_TITLE: usize = 15;
    pub(crate) const SITE_COPY_BEFORE: usize = 16;
    pub(crate) const SITE_COPY_BETWEEN: usize = 17;
    pub(crate) const SITE_COPY_AFTER: usize = 18;
    pub(crate) const SITE_DUMP: usize = 19;
    pub(crate) const SITE_SYNC: usize = 20;
    pub(crate) const BETWEEN_DRAWS: usize = 21;
    pub(crate) const SYNC_418: usize = 22;
    pub(crate) const SYNC_420: usize = 23;
    pub(crate) const SITE_CLAMP_AFTER: usize = 24;
    pub(crate) const UNORDERED_INDIRECT: usize = 25;
    pub(crate) const UNORDERED_OTHER: usize = 26;
    pub(crate) const ANY_ACCESS: usize = 27;
    pub(crate) const TEXTURES_PASSED: usize = 28;
    pub(crate) const TEXTURES_REFUSED: usize = 29;
    pub(crate) const BRACKETS: usize = 30;
    pub(crate) const TWINS_IN: usize = 31;
    pub(crate) const TWINS_OUT: usize = 32;
    pub(crate) const TWINS_NOT: usize = 33;
    const COUNTERS: usize = 34;

    static COUNT: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];
    /// Entries by their four values (all read, kept or not).
    pub(crate) static PAIRS: Mutex<Option<HashMap<Global, u64>>> = Mutex::new(None);
    /// Buffer entries by the object they name.
    pub(crate) static OBJECTS: Mutex<Option<HashMap<usize, u64>>> = Mutex::new(None);

    pub(crate) fn add(c: usize, n: u64) {
        COUNT[c].fetch_add(n, Relaxed);
    }

    /// What the title's barriers said of a texture a command of the
    /// title's uses (`super::used`). The last one in the same list: left the
    /// whole texture in a layout that holds the use; in one that does not;
    /// named a range of its subresources. With none in the list yet, the
    /// last one of the lists submitted before it (`super::submitted`), the
    /// same three. Or no barrier of the title's in a list submitted before
    /// named the texture.
    #[derive(Clone, Copy)]
    pub(crate) enum Moved {
        Stated = 0,
        Other = 1,
        Ranged = 2,
        EarlierStated = 3,
        EarlierOther = 4,
        EarlierRanged = 5,
        Never = 6,
    }
    /// The uses by their place in the code and [`Moved`].
    pub(crate) static MOVED: Mutex<Option<HashMap<(&'static str, u32), [u64; 7]>>> = Mutex::new(None);
    /// Those of [`Moved::Other`] and [`Moved::EarlierOther`] by the
    /// title's layout and the host state the use needs.
    pub(crate) static MOVED_OTHER: Mutex<Option<HashMap<(u32, u32), u64>>> = Mutex::new(None);
    /// The textures a title barrier named in a list submitted so far, each
    /// with the layout the last one left the whole of it in (none: it named
    /// a range), in the order of submission. By the resource object's
    /// address: one made again at an address has what was said of the one
    /// before.
    pub(crate) static NAMED: Mutex<Option<HashMap<usize, Option<u32>>>> = Mutex::new(None);

    /// The barrier lines of the diagnostics report, per frame.
    pub(crate) fn report(frames: f64) {
        let c: Vec<f64> = COUNT.iter().map(|a| a.swap(0, Relaxed) as f64 / frames).collect();
        let pairs = PAIRS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let objects = OBJECTS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let mut objects: Vec<(usize, u64)> = objects.into_iter().collect();
        objects.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        let most = objects.first().map_or_else(
            || "none".to_owned(),
            |&(object, n)| {
                let size = crate::resource::buffer_bytes(object as crate::object::This)
                    .map_or_else(|| "not a title buffer now".to_owned(), |(_, size)| format!("{size:#x} bytes"));
                format!("{:.1} name the most-named object {object:#x} ({size})", n as f64 / frames)
            },
        );
        let others: u64 = objects.iter().skip(1).map(|&(_, n)| n).sum();
        tracing::debug!(
            "  title barriers per frame: {:.1} calls ({:.1} with nothing passed to the host, {:.1} with an entry \
             ordering execute-indirect after it); entries {:.1} buffer, {:.1} texture; of the buffer entries {:.1} \
             kept as global barriers ({:.1} of them given any access, their pair being none a global barrier takes), \
             dropped {:.1} with SyncBefore NONE and {:.1} with SyncAfter NONE; of the texture entries {:.1} passed as \
             texture barriers on their host textures and {:.1} not (the host refused the texture; must be 0); {:.1} \
             groups of an unknown type or count and {:.1} entries with a value outside the title's mappings, each \
             made a full barrier; of the buffer entries {most}, {:.1} name {} other objects",
            c[CALLS],
            c[EMPTY_CALLS],
            c[CALLS_ORDERING_INDIRECT],
            c[BUFFER_ENTRIES],
            c[TEXTURE_ENTRIES],
            c[PASSED],
            c[ANY_ACCESS],
            c[DROPPED_BEFORE],
            c[DROPPED_AFTER],
            c[TEXTURES_PASSED],
            c[TEXTURES_REFUSED],
            c[UNKNOWN_GROUPS],
            c[UNKNOWN_VALUES],
            others as f64 / frames,
            objects.len().saturating_sub(1),
        );
        tracing::debug!(
            "  the layer's own on title textures per frame: {:.1} subresource ranges taken to a copy layout and back at \
             a submission (uploads, the copy back, the capture, the present); at the title's barriers of depth \
             textures with a colour twin, {:.1} twins given what the depth texture holds (entering UNORDERED_ACCESS) \
             and {:.1} depth textures what the twin holds (leaving it), {:.1} not given (a range of a depth texture \
             with a stencil plane; must be 0)",
            c[BRACKETS],
            c[TWINS_IN],
            c[TWINS_OUT],
            c[TWINS_NOT],
        );
        {
            let moved = MOVED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
            let other = MOVED_OTHER.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
            let mut sites: Vec<((&'static str, u32), [u64; 7])> = moved.into_iter().collect();
            sites.sort_by_key(|(_, n)| std::cmp::Reverse(n.iter().sum::<u64>()));
            let mut all = [0u64; 7];
            for (_, n) in &sites {
                for (a, n) in all.iter_mut().zip(n) {
                    *a += n;
                }
            }
            let per = |n: u64| n as f64 / frames;
            let row = |n: &[u64; 7]| {
                let n: Vec<String> = n.iter().map(|&n| format!("{:.1}", per(n))).collect();
                n.join(" / ")
            };
            let by_site: Vec<String> = sites
                .iter()
                .take(16)
                .map(|((file, line), n)| format!("{}:{line} {}", file.rsplit(['/', '\\']).next().unwrap_or(file), row(n)))
                .collect();
            let mut other: Vec<((u32, u32), u64)> = other.into_iter().collect();
            other.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
            let other: Vec<String> = other
                .iter()
                .take(8)
                .map(|((layout, wanted), n)| {
                    format!("layout {} for state {wanted:#x} {:.1}", super::layout_name(*layout), per(*n))
                })
                .collect();
            tracing::debug!(
                "  uses of title textures by the title's commands per frame (once a list and texture and kind of use), by \
                 what the title's barriers said of the texture (its last one in the same list left the whole texture \
                 in a layout that holds the use / in one that does not / named a range of it / none in the list yet, \
                 and the last one of the lists submitted before it left it in a layout that holds the use / in one \
                 that does not / named a range of it / no title barrier submitted before named it: a texture the \
                 title does not track, in the common layout): {} in all; by the use's place in the code: {}; those \
                 in a layout that does not hold the use (must be none): {}",
                row(&all),
                by_site.join("; "),
                if other.is_empty() { "none".to_owned() } else { other.join(", ") },
            );
        }
        let mut pairs: Vec<(Global, u64)> = pairs.into_iter().collect();
        pairs.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        let all = pairs.len();
        let top: Vec<String> =
            pairs.iter().take(10).map(|(g, n)| format!("{} {:.1}", g.text(), *n as f64 / frames)).collect();
        tracing::debug!(
            "  title barrier entries per frame by their values, the ten most frequent of {all}: {}",
            top.join(", ")
        );
        tracing::debug!(
            "  indirect executions of the title's own record per frame, by what orders the record: {:.1} unclamped \
             with the record in a UAV range bound earlier in its host list, {:.1} of them with a title barrier \
             ordering execute-indirect after the last such bind and {:.1} with none; {:.1} unclamped with the record \
             bound as a UAV nowhere earlier in its host list (written in another list or not by a shader: the dump's \
             scan places them); {:.1} clamped; {:.1} the first of their host list",
            c[INDIRECT_BOUND_ORDERED] + c[INDIRECT_BOUND_OPEN],
            c[INDIRECT_BOUND_ORDERED],
            c[INDIRECT_BOUND_OPEN],
            c[INDIRECT_ELSEWHERE],
            c[INDIRECT_CLAMPED],
            c[INDIRECT_FIRST],
        );
        tracing::debug!(
            "  commands per frame binding an unordered access view that a command which may store bound earlier in \
             the same host list, with no barrier call between: {:.1} indirect executions, {:.1} draws and dispatches \
             (views: textures by resource, buffers by title range, root views by address and set size, a table \
             entry's first view; views a program picks from the heap by index are not seen)",
            c[UNORDERED_INDIRECT],
            c[UNORDERED_OTHER],
        );
        tracing::debug!(
            "  host barrier calls per frame by site: {:.1} for the title's groups, {:.1} before, {:.1} between and \
             {:.1} after copies on the card, {:.1} before the dump's copies, {:.1} for pipeline syncs, {:.1} after a \
             clamp; {:.1} of these between \
             two draws of one target set in a host list (an upper bound on the render passes they end); pipeline \
             syncs seen: {:.1} 0x420, {:.1} 0x418",
            c[SITE_TITLE],
            c[SITE_COPY_BEFORE],
            c[SITE_COPY_BETWEEN],
            c[SITE_COPY_AFTER],
            c[SITE_DUMP],
            c[SITE_SYNC],
            c[SITE_CLAMP_AFTER],
            c[BETWEEN_DRAWS],
            c[SYNC_420],
            c[SYNC_418],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(resource: usize, sub: [u32; 6], layout: [u32; 2], flags: u32) -> Texture {
        Texture {
            sync: [SYNC_ALL, SYNC_DEPTH_STENCIL],
            access: [ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE],
            layout,
            resource: resource as *mut core::ffi::c_void,
            sub,
            flags,
        }
    }

    /// LARP_TWIN_FAST folds the pass's barrier back only into the one
    /// whole, flagless entry of that texture that starts in COMMON.
    #[test]
    fn twin_fast_folds_only_the_one_whole_entry_from_common() {
        let d = 0x1000usize as *mut core::ffi::c_void;
        let out = [LAYOUT_COMMON, LAYOUT_DEPTH_STENCIL_WRITE];
        let other = entry(0x2000, WHOLE, out, 0);
        assert_eq!(twin_fused_entry(&[other, entry(0x1000, WHOLE, out, 0)], d, WHOLE), Some(1));
        // A range of the texture, in the twin's entry or the barrier's.
        let range = [0, 1, 0, 1, 0, 1];
        assert_eq!(twin_fused_entry(&[entry(0x1000, WHOLE, out, 0)], d, range), None);
        assert_eq!(twin_fused_entry(&[entry(0x1000, range, out, 0)], d, WHOLE), None);
        // Two entries of the texture, one not from COMMON, one with flags, none.
        assert_eq!(twin_fused_entry(&[entry(0x1000, WHOLE, out, 0), entry(0x1000, WHOLE, out, 0)], d, WHOLE), None);
        let generic = [LAYOUT_DIRECT_GENERIC_READ, LAYOUT_DEPTH_STENCIL_WRITE];
        assert_eq!(twin_fused_entry(&[entry(0x1000, WHOLE, generic, 0)], d, WHOLE), None);
        assert_eq!(twin_fused_entry(&[entry(0x1000, WHOLE, out, 1)], d, WHOLE), None);
        assert_eq!(twin_fused_entry(&[other], d, WHOLE), None);
    }

    /// The folded entry is the barrier back's before side and the title
    /// entry's after side, range and flags: what the two in a row did.
    #[test]
    fn twin_fast_fold_starts_where_the_pass_left() {
        let back = Texture {
            sync: [SYNC_DEPTH_STENCIL, SYNC_ALL],
            access: [ACCESS_DEPTH_STENCIL_WRITE, ACCESS_COMMON],
            layout: [LAYOUT_DEPTH_STENCIL_WRITE, LAYOUT_COMMON],
            resource: 0x1000usize as *mut core::ffi::c_void,
            sub: WHOLE,
            flags: 0,
        };
        let mut t = entry(0x1000, WHOLE, [LAYOUT_COMMON, LAYOUT_DIRECT_GENERIC_READ], 0);
        let title = t;
        fuse_back(&mut t, &back);
        assert_eq!((t.sync[0], t.access[0], t.layout[0]), (back.sync[0], back.access[0], back.layout[0]));
        assert_eq!((t.sync[1], t.access[1], t.layout[1]), (title.sync[1], title.access[1], title.layout[1]));
        assert_eq!((t.resource, t.sub, t.flags), (title.resource, title.sub, title.flags));
    }

    /// Only an entry that discards a texture straight
    /// into a layout it is read in is cleared; one into a layout it is then
    /// written in, or with no discard, or out of a defined layout is not.
    #[test]
    fn only_a_discard_into_a_read_layout_is_cleared() {
        let u = LAYOUT_UNDEFINED;
        assert!(discarded_into_read([u, LAYOUT_SHADER_RESOURCE], 1));
        assert!(discarded_into_read([u, LAYOUT_COPY_SOURCE], 1));
        assert!(discarded_into_read([u, LAYOUT_DIRECT_GENERIC_READ], 1));
        assert!(!discarded_into_read([u, LAYOUT_SHADER_RESOURCE], 0));
        for written in [LAYOUT_RENDER_TARGET, LAYOUT_UNORDERED_ACCESS, LAYOUT_DEPTH_STENCIL_WRITE, LAYOUT_COPY_DEST] {
            assert!(!discarded_into_read([u, written], 1));
        }
        assert!(!discarded_into_read([LAYOUT_RENDER_TARGET, LAYOUT_SHADER_RESOURCE], 1));
        assert!(!discarded_into_read([LAYOUT_SHADER_RESOURCE, u], 1));
        // The host's own constants for the clear's barriers (D3D12's).
        assert_eq!((SYNC_RENDER_TARGET, ACCESS_RENDER_TARGET), (0x40, 0x8));
    }

    #[test]
    fn sync_none_is_kept_only_with_no_access() {
        let cases = [
            (LAYOUT_SHADER_RESOURCE, ACCESS_SHADER_RESOURCE, false),
            (LAYOUT_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS, true),
            (LAYOUT_COPY_DEST, ACCESS_COPY_DEST, false),
            (LAYOUT_RENDER_TARGET, ACCESS_COMMON, false),
        ];
        for (layout, access, depth_unordered) in cases {
            let (_, actual_access, sync) = side_for(layout, access, SYNC_NONE, depth_unordered, false);
            assert_ne!(actual_access, ACCESS_NO_ACCESS);
            assert_eq!(sync, SYNC_ALL);
        }

        assert_eq!(
            side_for(LAYOUT_SHADER_RESOURCE, ACCESS_NO_ACCESS, SYNC_NONE, false, false),
            (LAYOUT_GENERIC_READ, ACCESS_NO_ACCESS, SYNC_NONE),
        );
        assert_eq!(
            side_for(LAYOUT_UNDEFINED, ACCESS_NO_ACCESS, SYNC_NONE, false, false),
            (LAYOUT_UNDEFINED, ACCESS_NO_ACCESS, SYNC_NONE),
        );
    }

    #[test]
    fn sync_all_is_never_combined_with_other_scopes() {
        let (_, _, sync) = side_for(
            LAYOUT_SHADER_RESOURCE,
            ACCESS_SHADER_RESOURCE,
            SYNC_ALL | SYNC_COPY,
            false,
            false,
        );
        assert_eq!(sync, SYNC_ALL);
    }

    #[test]
    fn read_layouts_are_widened_without_the_switch_and_kept_with_it() {
        const SYNC_PIXEL_SHADING: u32 = 0x10;
        // Off (the default): SHADER_RESOURCE is GENERIC_READ on the host,
        // and a shader's read is a copy's too.
        assert_eq!(
            side_for(LAYOUT_SHADER_RESOURCE, ACCESS_SHADER_RESOURCE, SYNC_PIXEL_SHADING, false, false),
            (LAYOUT_GENERIC_READ, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE, SYNC_PIXEL_SHADING | SYNC_COPY),
        );
        // On: the title's layout, access and sync as they are.
        for layout in [LAYOUT_SHADER_RESOURCE, LAYOUT_GENERIC_READ, LAYOUT_DIRECT_GENERIC_READ] {
            assert_eq!(
                side_for(layout, ACCESS_SHADER_RESOURCE, SYNC_PIXEL_SHADING, false, true),
                (layout, ACCESS_SHADER_RESOURCE, SYNC_PIXEL_SHADING),
            );
        }
        assert_eq!(
            side_for(LAYOUT_SHADER_RESOURCE, ACCESS_NO_ACCESS, SYNC_NONE, false, true),
            (LAYOUT_SHADER_RESOURCE, ACCESS_NO_ACCESS, SYNC_NONE),
        );
        // The other translations are the same either way.
        for keep in [false, true] {
            assert_eq!(
                side_for(LAYOUT_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS, SYNC_COMPUTE_SHADING, true, keep),
                (LAYOUT_COMMON, ACCESS_COMMON, SYNC_COMPUTE_SHADING | SYNC_COPY),
            );
            assert_eq!(side_for(LAYOUT_DISPLAYED, ACCESS_COMMON, SYNC_ALL, false, keep), (LAYOUT_COMMON, ACCESS_COMMON, SYNC_ALL));
            // (A malformed scope is widened either way.)
            assert_eq!(side_for(LAYOUT_SHADER_RESOURCE, ACCESS_SHADER_RESOURCE, SYNC_NONE, false, keep).2, SYNC_ALL);
        }
    }

    #[test]
    fn shader_resource_does_not_hold_a_copy() {
        assert!(!holds(LAYOUT_SHADER_RESOURCE, ACCESS_COPY_SOURCE));
        assert!(holds(LAYOUT_SHADER_RESOURCE, ACCESS_SHADER_RESOURCE));
        for layout in [LAYOUT_COMMON, LAYOUT_GENERIC_READ, LAYOUT_DIRECT_GENERIC_READ, LAYOUT_COPY_SOURCE] {
            assert!(holds(layout, ACCESS_COPY_SOURCE));
            assert!(is_read_layout(layout));
        }
        for layout in [LAYOUT_SHADER_RESOURCE, LAYOUT_DEPTH_STENCIL_READ, 21, 22] {
            assert!(is_read_layout(layout));
        }
        for layout in [
            LAYOUT_UNDEFINED,
            LAYOUT_RENDER_TARGET,
            LAYOUT_UNORDERED_ACCESS,
            LAYOUT_DEPTH_STENCIL_WRITE,
            LAYOUT_COPY_DEST,
            LAYOUT_RESOLVE_DEST,
            20,
            23,
        ] {
            assert!(!is_read_layout(layout));
        }
    }

    /// The bracket's two barriers, SHADER_RESOURCE to COPY_SOURCE and back,
    /// recorded into a list of the software adapter's: the list closes.
    #[test]
    fn warp_accepts_shader_resource_copy_bracket_round_trip() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};

        // SAFETY: a device and a list of the software adapter's.
        let setup = unsafe {
            (|| -> windows::core::Result<(ID3D12Device10, ID3D12CommandAllocator, ID3D12GraphicsCommandList7)> {
                let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?.EnumWarpAdapter()?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
                let device = device.expect("device").cast::<ID3D12Device10>()?;
                let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList7 = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
                Ok((device, alloc, list))
            })()
        };
        let (device, _alloc, list7) = match setup {
            Ok(s) => s,
            Err(e) => {
                eprintln!("no software adapter with enhanced barriers ({e}): skipped");
                return;
            }
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        // SAFETY: a texture of the live device's, made in SHADER_RESOURCE.
        unsafe {
            device
                .CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_BARRIER_LAYOUT_SHADER_RESOURCE, None, None, None, &mut tex)
                .expect("a texture in the shader-resource layout");
        }
        let tex = tex.expect("texture");
        let [to, back] = around(&tex, WHOLE, LAYOUT_SHADER_RESOURCE, ACCESS_COPY_SOURCE);
        assert_eq!(to.layout, [LAYOUT_SHADER_RESOURCE, LAYOUT_COPY_SOURCE]);
        assert_eq!(to.access, [ACCESS_COMMON, ACCESS_COPY_SOURCE]);
        assert_eq!(to.sync, [SYNC_ALL, SYNC_COPY]);
        assert_eq!(back.layout, [LAYOUT_COPY_SOURCE, LAYOUT_SHADER_RESOURCE]);
        record(&list7, &[], &[to]);
        record(&list7, &[], &[back]);
        // SAFETY: an open list.
        unsafe { list7.Close().expect("a list with the bracket closes") };
    }

    #[test]
    fn scoped_copy_barriers_env_defaults_off_and_honors_enable_values() {
        assert!(!parse_scoped_copy_barriers(None));
        assert!(!parse_scoped_copy_barriers(Some("")));
        assert!(!parse_scoped_copy_barriers(Some("0")));
        assert!(!parse_scoped_copy_barriers(Some("off")));
        assert!(!parse_scoped_copy_barriers(Some("FALSE")));
        assert!(!parse_scoped_copy_barriers(Some(" no ")));
        assert!(!parse_scoped_copy_barriers(Some("invalid")));
        assert!(parse_scoped_copy_barriers(Some("1")));
        assert!(parse_scoped_copy_barriers(Some("on")));
        assert!(parse_scoped_copy_barriers(Some("TRUE")));
        assert!(parse_scoped_copy_barriers(Some(" yes ")));
    }

    #[test]
    fn scoped_buffer_copy_barriers_exclude_rt_and_ds_while_texture_copy_stays_full() {
        use windows::Win32::Graphics::Direct3D12::*;
        let forbidden_sync = (D3D12_BARRIER_SYNC_ALL.0
            | D3D12_BARRIER_SYNC_DRAW.0
            | D3D12_BARRIER_SYNC_RENDER_TARGET.0
            | D3D12_BARRIER_SYNC_DEPTH_STENCIL.0
            | D3D12_BARRIER_SYNC_RESOLVE.0) as u32;
        let forbidden_access = (D3D12_BARRIER_ACCESS_RENDER_TARGET.0
            | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
            | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0
            | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0
            | D3D12_BARRIER_ACCESS_RESOLVE_SOURCE.0
            | D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE.0) as u32;
        let rt_sync = SYNC_RAYTRACING | SYNC_BUILD_RTAS | SYNC_COPY_RTAS;
        let rt_access = ACCESS_RTAS_READ | ACCESS_RTAS_WRITE;

        for raytracing in [false, true] {
            let before = Wait::BufferCopyBefore.global_for(true, raytracing);
            let after = Wait::BufferCopyAfter.global_for(true, raytracing);

            assert_eq!(before.sync[1], SYNC_COPY);
            assert_eq!(before.access[1], ACCESS_COPY_SOURCE | ACCESS_COPY_DEST);
            assert_eq!(after.sync[0], SYNC_COPY);
            // Preserves both RAW (COPY_DEST) and WAR (COPY_SOURCE) after buffer copies.
            assert_eq!(after.access[0], ACCESS_COPY_SOURCE | ACCESS_COPY_DEST);

            assert_eq!(before.sync[0], after.sync[1]);
            assert_eq!(before.access[0], after.access[1]);
            assert_eq!(before.sync[0] & forbidden_sync, 0);
            assert_eq!(before.access[0] & forbidden_access, 0);
            assert_ne!(before.sync[0] & SYNC_ALL_SHADING, 0);
            assert_ne!(before.sync[0] & SYNC_COMPUTE_SHADING, 0);
            assert_ne!(before.sync[0] & SYNC_COPY, 0);
            assert_ne!(before.sync[0] & SYNC_INDEX_INPUT, 0);
            assert_ne!(before.sync[0] & SYNC_EXECUTE_INDIRECT, 0);
            assert_ne!(before.sync[0] & (D3D12_BARRIER_SYNC_PREDICATION.0 as u32), 0);
            assert_ne!(before.sync[0] & SYNC_CLEAR_UAV, 0);
            assert_ne!(before.access[0] & (D3D12_BARRIER_ACCESS_PREDICATION.0 as u32), 0);

            if raytracing {
                assert_eq!(before.sync[0] & rt_sync, rt_sync);
                assert_eq!(before.access[0] & rt_access, rt_access);
            } else {
                assert_eq!(before.sync[0] & rt_sync, 0);
                assert_eq!(before.access[0] & rt_access, 0);
            }

            // Default off (LARP_SCOPED_COPY_BARRIER unset or 0) matches legacy full SYNC_ALL.
            let fb_before = Wait::BufferCopyBefore.global_for(false, raytracing);
            let fb_after = Wait::BufferCopyAfter.global_for(false, raytracing);
            assert_eq!(fb_before.sync, [SYNC_ALL, SYNC_COPY]);
            assert_eq!(fb_before.access, [ACCESS_COMMON, ACCESS_COMMON]);
            assert_eq!(fb_after.sync, [SYNC_COPY, SYNC_ALL]);
            assert_eq!(fb_after.access, [ACCESS_COPY_SOURCE | ACCESS_COPY_DEST, ACCESS_COMMON]);

            // Texture-involved copies always preserve full SYNC_ALL regardless of scoped toggle.
            for scoped in [false, true] {
                let tex_before = Wait::TextureCopyBefore.global_for(scoped, raytracing);
                let tex_after = Wait::TextureCopyAfter.global_for(scoped, raytracing);
                assert_eq!(tex_before.sync, [SYNC_ALL, SYNC_COPY]);
                assert_eq!(tex_before.access, [ACCESS_COMMON, ACCESS_COMMON]);
                assert_eq!(tex_after.sync, [SYNC_COPY, SYNC_ALL]);
                assert_eq!(tex_after.access, [ACCESS_COPY_SOURCE | ACCESS_COPY_DEST, ACCESS_COMMON]);
            }
        }
    }

    /// The scoped waits of `LARP_SCOPED_COPY_BARRIER`, with and without ray
    /// tracing, recorded as global barriers into a list of the software
    /// adapter's: the D3D12 runtime takes their sync and access sets (a
    /// list it refuses one in does not close).
    #[test]
    fn warp_accepts_scoped_buffer_copy_waits() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};

        for raytracing in [false, true] {
            // SAFETY: a device and a list of the software adapter's.
            let setup = unsafe {
                (|| -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList7)> {
                    let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?.EnumWarpAdapter()?;
                    let mut device: Option<ID3D12Device> = None;
                    D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
                    let device = device.expect("device").cast::<ID3D12Device10>()?;
                    let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList7 = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
                    Ok((alloc, list))
                })()
            };
            let (_alloc, list7) = match setup {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("no software adapter with enhanced barriers ({e}): skipped");
                    return;
                }
            };
            record(&list7, &[Wait::BufferCopyBefore.global_for(true, raytracing)], &[]);
            record(&list7, &[Wait::CopyBetween.global_for(true, raytracing)], &[]);
            record(&list7, &[Wait::BufferCopyAfter.global_for(true, raytracing)], &[]);
            // SAFETY: an open list.
            let closed = unsafe { list7.Close() };
            assert!(closed.is_ok(), "the list with the scoped waits (ray tracing {raytracing}) does not close: {closed:?}");
        }
    }

    #[test]
    fn a_compute_lists_barrier_sides_lose_the_graphics_stages() {
        // As they are: what a compute list takes.
        assert_eq!(compute_side(SYNC_COMPUTE_SHADING, ACCESS_UNORDERED_ACCESS), None);
        assert_eq!(compute_side(SYNC_ALL, ACCESS_COMMON), None);
        assert_eq!(compute_side(SYNC_NONE, ACCESS_NO_ACCESS), None);
        assert_eq!(compute_side(SYNC_ALL_SHADING | SYNC_COPY, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE), None);
        // A graphics stage in the sync: every stage.
        assert_eq!(compute_side(0x10 | SYNC_COMPUTE_SHADING, ACCESS_SHADER_RESOURCE), Some((SYNC_ALL, ACCESS_SHADER_RESOURCE)));
        assert_eq!(compute_side(SYNC_CLEAR_UAV, ACCESS_UNORDERED_ACCESS), Some((SYNC_ALL, ACCESS_UNORDERED_ACCESS)));
        // A graphics stage's access goes; with none left, any access of every stage.
        assert_eq!(
            compute_side(SYNC_ALL_SHADING, ACCESS_SHADER_RESOURCE | 0x40),
            Some((SYNC_ALL_SHADING, ACCESS_SHADER_RESOURCE))
        );
        assert_eq!(compute_side(SYNC_COMPUTE_SHADING, ACCESS_DEPTH_STENCIL_WRITE), Some((SYNC_ALL, ACCESS_COMMON)));
        for layout in [LAYOUT_UNDEFINED, 0, 1, 3, 6, 7, 8, 24, 25, 26, 27, 28, 29] {
            assert!(compute_layout(layout), "{layout}");
        }
        for layout in [2, 4, 5, 9, 10, 11, 18, 19, 20, 21, 22, 23, LAYOUT_DISPLAYED] {
            assert!(!compute_layout(layout), "{layout}");
        }
    }

    /// Barriers with the graphics stages' sync, access and layouts, and the
    /// legacy read states a compute list keeps, recorded as for a compute
    /// list into one of the software adapter's: the list closes (the D3D12
    /// runtime refuses a compute list any of what is taken out), and the
    /// barriers between layouts of the graphics stages are kept for the
    /// graphics queue.
    #[test]
    fn warp_closes_a_compute_list_with_the_barriers_as_recorded_for_it() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4};

        // SAFETY: a device and a compute list of the software adapter's.
        let setup = unsafe {
            (|| -> windows::core::Result<(ID3D12Device10, ID3D12CommandAllocator, ID3D12GraphicsCommandList7)> {
                let adapter: IDXGIAdapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))?.EnumWarpAdapter()?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
                let device = device.expect("device").cast::<ID3D12Device10>()?;
                let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
                let list: ID3D12GraphicsCommandList7 = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc, None)?;
                Ok((device, alloc, list))
            })()
        };
        let (device, _alloc, list7) = match setup {
            Ok(s) => s,
            Err(e) => {
                eprintln!("no software adapter with enhanced barriers ({e}): skipped");
                return;
            }
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let buffer_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 65536,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: a texture and a buffer of the live device's.
        unsafe {
            device
                .CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS, None, None, None, &mut tex)
                .expect("a texture in the unordered-access layout");
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
                .expect("a buffer");
        }
        let (tex, buffer) = (tex.expect("texture"), buffer.expect("buffer"));
        let texture = |sync: [u32; 2], access: [u32; 2], layout: [u32; 2]| Texture {
            sync,
            access,
            layout,
            resource: tex.as_raw(),
            sub: WHOLE,
            flags: 0,
        };
        let key = list7.as_raw() as usize;
        forget_moved(key);
        // Globals as the title's pending syncs give them (pixel shading,
        // targets, index input), and the layer's scoped copy wait.
        let globals = [
            Global { sync: [0x10 | 0x40 | SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING], access: [0x8 | ACCESS_SHADER_RESOURCE, ACCESS_UNORDERED_ACCESS] },
            Global { sync: [SYNC_INDEX_INPUT, SYNC_ALL], access: [ACCESS_INDEX_BUFFER, ACCESS_COMMON] },
            Wait::BufferCopyBefore.global_for(true, false),
            FULL,
        ];
        let textures = [
            // Unordered access to the read layout the layer gives a shader
            // read, with a depth read's access and pixel shading's sync.
            texture(
                [SYNC_COMPUTE_SHADING, SYNC_ALL_SHADING | 0x10 | SYNC_COPY],
                [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE | ACCESS_COPY_SOURCE | 0x40],
                [LAYOUT_UNORDERED_ACCESS, LAYOUT_GENERIC_READ],
            ),
            // Into a target's layout: behind the submission, on the graphics queue.
            texture([SYNC_ALL, 0x40], [ACCESS_COMMON, 0x8], [LAYOUT_GENERIC_READ, LAYOUT_RENDER_TARGET]),
            // Out of one: ahead of it.
            texture([0x40, SYNC_COMPUTE_SHADING], [0x8, ACCESS_UNORDERED_ACCESS], [LAYOUT_RENDER_TARGET, LAYOUT_UNORDERED_ACCESS]),
        ];
        record_compute(&list7, &globals, &textures);
        let read = D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_GENERIC_READ.0 & crate::host::COMPUTE_STATES);
        // SAFETY: an open list and a live buffer in the common state.
        let closed = unsafe {
            list7.ResourceBarrier(&[crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list7.ResourceBarrier(&[crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COPY_DEST, read)]);
            list7.ResourceBarrier(&[crate::host::transition(&buffer, read, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            list7.Close()
        };
        assert!(closed.is_ok(), "the compute list does not close: {closed:?}");
        let [ahead, behind] = take_moved(key).expect("the two barriers of a target's layout are moved");
        assert_eq!(ahead.iter().map(|t| t.layout).collect::<Vec<_>>(), [[LAYOUT_RENDER_TARGET, LAYOUT_UNORDERED_ACCESS]]);
        assert_eq!(behind.iter().map(|t| t.layout).collect::<Vec<_>>(), [[LAYOUT_GENERIC_READ, LAYOUT_RENDER_TARGET]]);
        assert_eq!((ahead[0].sync, ahead[0].access), ([0x40, SYNC_COMPUTE_SHADING], [0x8, ACCESS_UNORDERED_ACCESS]));
        assert!(take_moved(key).is_none());
    }
}
