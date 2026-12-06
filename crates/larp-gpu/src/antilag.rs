//! AMD Radeon Anti-Lag 2 (`LARP_ANTILAG2=1`, off by default): asks the AMD
//! driver (`amdxc64.dll`, `AmdExtD3DCreateInterface`) to pace each frame's
//! game tick right before the title reads input.
//!
//! Ported from `eikkapine/jaxe` snapshot `amd` `09023980`, via RedHex
//! `9ef8e0d3`.
//!
//! The SDK asks for its `Update` immediately before the application reads
//! the frame's input, which for this title is the start of a game tick on
//! its update thread (`apps/larp` `hooks::ingame_ticking`, before
//! `reflex::tick_begin`). The submit thread runs the frame a tick or two
//! after the update that read the input, so a call there would pace the
//! wrong frame; the update thread is where Reflex sleeps for the same
//! reason ([`crate::reflex`]). Outside the game (menus, the loading screen)
//! no tick runs and the driver is not called: the last mode it was given
//! stands until the next tick.
//!
//! - Off by default: nothing is looked for, loaded or called unless
//!   `LARP_ANTILAG2=1`.
//! - Automatically off while frame generation runs (Anti-Lag 2 and
//!   generated frames both pace the queue): the driver is told off once as
//!   soon as [`crate::dlssfg`] or Streamline's DLSS-G generates, and on
//!   again once it stops.
//! - A silent no-op, logged once, when the AMD driver extension is
//!   unavailable: a card of another make (`amdxc64.dll` not loaded) or a
//!   driver that does not export `AmdExtD3DCreateInterface`/refuses the
//!   interface. The tick path then costs one atomically-loaded flag.
//!
//! Windows only; on other targets the module is empty (the caller is the
//! Windows-only title hook in `apps/larp`).

#![cfg(windows)]

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::core::{GUID, HRESULT, Interface};

/// `IAmdExtAntiLagApi` (`44085fbe-e839-40c5-bf38-0ebc5ab4d0a6`).
const IID_ANTI_LAG: GUID = GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// SDK `APIData_v1`: 32 bytes.
#[repr(C)]
struct ApiDataV1 {
    size: u32,
    version: u32,
    /// [`MODE_ON`] or [`MODE_OFF`].
    mode: u32,
    control: *const u8,
    control_len: u32,
    max_fps: u32,
}
const _: () = assert!(std::mem::size_of::<ApiDataV1>() == 32);

/// The SDK's modes (`ffx_antilag2_dx12.h`: 0 quiet, 1 on, 2 off).
const MODE_ON: u32 = 1;
const MODE_OFF: u32 = 2;

impl ApiDataV1 {
    fn mode(mode: u32) -> ApiDataV1 {
        ApiDataV1 { size: 32, version: 1, mode, control: std::ptr::null(), control_len: 0, max_fps: 0 }
    }
}

/// `IUnknown` + `Update`.
#[repr(C)]
struct Vtbl {
    _query: usize,
    _add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    update: unsafe extern "system" fn(this: *mut c_void, data: *mut c_void) -> HRESULT,
}

struct Api(*mut c_void);
// SAFETY: driver interface is invoked serially at tick_start(), matching SDK rules.
unsafe impl Send for Api {}
// SAFETY: synchronized via OnceLock and single-frame-origin serialization.
unsafe impl Sync for Api {}

impl Api {
    /// The SDK's `Update`: the mode (and no frame cap), once per frame.
    fn update(&self, mode: u32) -> HRESULT {
        let mut data = ApiDataV1::mode(mode);
        // SAFETY: live interface returned by AmdExtD3DCreateInterface; first word is its vtable;
        // `data` lives through the call.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).update)(self.0, (&raw mut data).cast())
        }
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        // SAFETY: `Api` owns the one reference AmdExtD3DCreateInterface handed
        // out; releasing it once here frees an interface `create()` refused.
        unsafe {
            let vtbl = *(self.0 as *const *const Vtbl);
            ((*vtbl).release)(self.0);
        }
    }
}

pub(crate) fn parse_wanted(setting: Option<&str>) -> bool {
    setting.is_some_and(|v| v.trim() == "1")
}

pub(crate) fn should_run(wanted: bool, fg_enabled: bool) -> bool {
    wanted && !fg_enabled
}

fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_wanted(std::env::var("LARP_ANTILAG2").ok().as_deref()))
}

/// Whether frames are being generated: the same condition `crate::dlssfg`
/// takes its generation gate by, so Anti-Lag yields exactly while a
/// generated frame is pacing the queue.
///
/// - larp's own NGX/FSR path: a count was taken at a present
///   (`generated_each() != 0`);
/// - Streamline's DLSS-G: it owns the frame generation and a count is asked
///   for (`slfg::live() && dlssfg::asked_count() != 0`), since that backend
///   generates at each present without a count of ours.
fn fg_enabled() -> bool {
    crate::dlssfg::generated_each() != 0
        || (crate::slfg::live() && crate::dlssfg::asked_count() != 0)
}

/// Created once on the host device, at the first frame without frame
/// generation; `None` when the driver lacks support.
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let device = crate::host::host().map(|h| h.device.clone())?;
        let made = create(&device);
        match &made {
            Ok(_) => tracing::info!("Anti-Lag 2 active (LARP_ANTILAG2=1)"),
            Err(why) => tracing::info!("Anti-Lag 2 requested but unavailable: {why}"),
        }
        made.ok()
    })
    .as_ref()
}

fn create(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> Result<Api, String> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::s;
    type Create = unsafe extern "system" fn(
        outer: *mut c_void,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: queries already-loaded AMD D3D12 user-mode driver DLL.
    let module = unsafe { GetModuleHandleA(s!("amdxc64.dll")) }
        .map_err(|_| "amdxc64.dll not loaded".to_owned())?;
    // SAFETY: resolves documented AMD extension factory export.
    let proc = unsafe { GetProcAddress(module, s!("AmdExtD3DCreateInterface")) }
        .ok_or_else(|| "driver does not export AmdExtD3DCreateInterface".to_owned())?;
    // SAFETY: matches AMD Anti-Lag 2 SDK factory signature.
    let create_fn: Create = unsafe { std::mem::transmute(proc) };
    let mut out = std::ptr::null_mut();
    // SAFETY: host D3D12 device passed as outer IUnknown; out is local stack storage.
    let hr = unsafe { create_fn(device.as_raw(), &IID_ANTI_LAG, &mut out) };
    if hr.is_err() || out.is_null() {
        return Err(format!("driver returned no IAmdExtAntiLagApi ({hr:?})"));
    }
    let api = Api(out);
    let hr = api.update(MODE_ON);
    if hr.is_err() {
        return Err(format!("driver refused Anti-Lag 2 initialization ({hr:?})"));
    }
    Ok(api)
}

/// Whether the driver was last told on, under the lock that keeps the
/// updates serial (the SDK's calls are not to overlap).
static ON: Mutex<bool> = Mutex::new(false);

/// One game tick's start, on the title's update thread, before the tick
/// reads the pad: on while no frame is generated, told off once when
/// generation starts. The mode is given at every tick, as the SDK asks.
///
/// Outside the game there is no tick, so the driver is not called there;
/// the last mode it was given stands. Turning the mode off (the menu) is
/// given at the next tick.
pub fn tick_start() {
    if !wanted() {
        return;
    }
    let run = should_run(true, fg_enabled());
    let mut on = ON.lock().unwrap_or_else(|e| e.into_inner());
    if !run && !*on {
        return;
    }
    let Some(api) = api() else {
        return;
    };
    let hr = api.update(if run { MODE_ON } else { MODE_OFF });
    if hr.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(?hr, run, "Anti-Lag 2: the driver refused a frame's update (said once)"));
    } else if run != *on {
        tracing::info!(on = run, "Anti-Lag 2: frame generation {}", if run { "stopped, on again" } else { "started, off" });
    }
    *on = run;
}

#[cfg(test)]
mod tests {
    use super::{parse_wanted, should_run};

    #[test]
    fn antilag2_gating_defaults_off_and_yields_to_framegen() {
        assert!(!parse_wanted(None));
        assert!(!parse_wanted(Some("0")));
        assert!(!parse_wanted(Some("true")));
        assert!(parse_wanted(Some("1")));

        assert!(!should_run(false, false));
        assert!(!should_run(false, true));
        assert!(should_run(true, false));
        assert!(!should_run(true, true));
    }
}
