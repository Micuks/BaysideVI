//! AMD Radeon Anti-Lag 2 DX12 integration (`VICTORY_ANTILAG2=1`, off by default).
//!
//! Direct FFI matching AMD's MIT-licensed `ffx_antilag2_dx12.h` against `amdxc64.dll`
//! (`AmdExtD3DCreateInterface` -> `IAmdExtAntiLagApi`), plus `IID_IFfxAntiLag2Data`
//! swapchain private data so AMD FidelityFX FSR Frame Generation coordinates real vs
//! interpolated frame types automatically.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::core::{GUID, Interface};

/// `{44085fbe-e839-40c5-bf38-0ebc5ab4d0a6}` (`IAmdExtAntiLagApi`).
const IID_AMD_EXT_ANTILAG_API: GUID = GUID::from_values(
    0x4408_5fbe,
    0xe839,
    0x40c5,
    [0xbf, 0x38, 0x0e, 0xbc, 0x5a, 0xb4, 0xd0, 0xa6],
);

/// `{5083ae5b-8070-4fca-8ee5-3582dd367d13}` (`IID_IFfxAntiLag2Data`).
const IID_FFX_ANTILAG2_DATA: GUID = GUID::from_values(
    0x5083_ae5b,
    0x8070,
    0x4fca,
    [0x8e, 0xe5, 0x35, 0x82, 0xdd, 0x36, 0x7d, 0x13],
);

#[repr(C)]
struct AmdExtAntiLagApiVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    update_antilag_state: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
}

#[repr(C)]
struct AmdExtAntiLagApi {
    vtbl: *const AmdExtAntiLagApiVtbl,
}

/// Matches `AMD::AntiLag2DX12::Context` layout in `ffx_antilag2_dx12.h`.
#[repr(C)]
struct Context {
    api: *mut AmdExtAntiLagApi,
    enabled: bool,
    max_fps: u32,
}

#[repr(C)]
struct ApiDataV1 {
    ui_size: u32,
    ui_version: u32,
    e_mode: u32,
    s_control_str: *const i8,
    ui_control_str_length: u32,
    max_fps: u32,
}

const _: () = assert!(std::mem::size_of::<ApiDataV1>() == 32);

#[repr(C)]
struct ApiDataV2 {
    ui_size: u32,
    ui_version: u32,
    flags: u32,
    ii_frame_idx: u64,
    uii_reserved: [u64; 19],
}

const _: () = assert!(std::mem::size_of::<ApiDataV2>() == 176);

#[repr(C)]
struct FfxAntiLag2Data {
    context: *mut Context,
    enabled: bool,
}

type PfnAmdExtD3DCreateInterface =
    unsafe extern "C" fn(outer: *mut c_void, riid: *const GUID, out: *mut *mut c_void) -> i32;

struct Live {
    /// Stable heap allocation so `FfxAntiLag2Data.context` never moves.
    /// Mutated only under `INIT_OR_ENABLE` during initial setup or enable retry.
    ctx: *mut Context,
    api: *mut AmdExtAntiLagApi,
    max_fps: u32,
    enabled: AtomicBool,
}

// SAFETY: `ctx` and `api` live for the process lifetime; setup/enable mutations
// are serialized by `INIT_OR_ENABLE`, while `Update(nullptr)` and
// `MarkEndOfFrameRendering` are designed by AMD's Anti-Lag 2 SDK to run on
// separate game and present threads without mutually blocking each other.
unsafe impl Send for Live {}
unsafe impl Sync for Live {}

static INIT_OR_ENABLE: Mutex<()> = Mutex::new(());
static LIVE: OnceLock<Live> = OnceLock::new();
/// Swapchain COM raw pointer most recently attached with `IID_IFfxAntiLag2Data`.
static ATTACHED_SWAPCHAIN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ANTILAG2").is_some_and(|v| v == "1"))
}

fn max_fps() -> u32 {
    static MAX: OnceLock<u32> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("VICTORY_ANTILAG2_MAX_FPS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    })
}

unsafe fn call_update_state(api: *mut AmdExtAntiLagApi, data: *mut c_void) -> i32 {
    // SAFETY: `api` is a valid COM interface returned by `AmdExtD3DCreateInterface`.
    unsafe { ((*(*api).vtbl).update_antilag_state)(api.cast(), data) }
}

/// Initializes AMD Radeon Anti-Lag 2 against `device` when `VICTORY_ANTILAG2=1`.
pub(crate) fn init(device: &ID3D12Device) {
    if !on() || LIVE.get().is_some() {
        return;
    }
    let _guard = INIT_OR_ENABLE.lock().unwrap_or_else(|e| e.into_inner());
    if LIVE.get().is_some() {
        return;
    }
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    // SAFETY: querying already-loaded AMD DX12 driver DLL in-process.
    let module = unsafe { GetModuleHandleA(c"amdxc64.dll".as_ptr().cast()) };
    if module.is_null() {
        tracing::warn!("AMD Anti-Lag 2: amdxc64.dll not loaded (non-AMD GPU or driver); disabled");
        return;
    }
    let Some(proc) = (unsafe { GetProcAddress(module, c"AmdExtD3DCreateInterface".as_ptr().cast()) }) else {
        tracing::warn!("AMD Anti-Lag 2: AmdExtD3DCreateInterface not exported by amdxc64.dll; disabled");
        return;
    };
    let create: PfnAmdExtD3DCreateInterface = unsafe { std::mem::transmute(proc) };
    let mut raw: *mut c_void = null_mut();
    let hr = unsafe { create(device.as_raw(), &IID_AMD_EXT_ANTILAG_API, &mut raw) };
    if hr != 0 || raw.is_null() {
        tracing::warn!(hr = format_args!("{hr:#x}"), "AMD Anti-Lag 2: AmdExtD3DCreateInterface failed");
        return;
    }
    let api = raw.cast::<AmdExtAntiLagApi>();
    let mut init_data = ApiDataV1 {
        ui_size: std::mem::size_of::<ApiDataV1>() as u32,
        ui_version: 1,
        e_mode: 2, // disabled during init, per SDK
        s_control_str: null(),
        ui_control_str_length: 0,
        max_fps: 0,
    };
    let hr = unsafe { call_update_state(api, (&raw mut init_data).cast()) };
    if hr != 0 {
        unsafe { ((*(*api).vtbl).release)(api.cast()) };
        tracing::warn!(hr = format_args!("{hr:#x}"), "AMD Anti-Lag 2: initial UpdateAntiLagState failed");
        return;
    }
    let limit = max_fps();
    let mut ctx = Box::new(Context {
        api,
        enabled: false,
        max_fps: 0,
    });
    // Enable immediately so swapchain attachment sees `enabled = true` when supported.
    let mut en_data = ApiDataV1 {
        ui_size: std::mem::size_of::<ApiDataV1>() as u32,
        ui_version: 1,
        e_mode: 1,
        s_control_str: null(),
        ui_control_str_length: 0,
        max_fps: limit,
    };
    let hr = unsafe { call_update_state(ctx.api, (&raw mut en_data).cast()) };
    let enabled = hr == 0;
    if enabled {
        ctx.enabled = true;
        ctx.max_fps = limit;
    }
    tracing::info!(
        max_fps = limit,
        enabled,
        hr = format_args!("{hr:#x}"),
        "AMD Radeon Anti-Lag 2 initialized via amdxc64.dll (VICTORY_ANTILAG2=1)"
    );
    let ctx_ptr = Box::into_raw(ctx);
    let _ = LIVE.set(Live {
        ctx: ctx_ptr,
        api,
        max_fps: limit,
        enabled: AtomicBool::new(enabled),
    });
}

fn ensure_enabled(live: &Live) -> bool {
    if live.enabled.load(Ordering::Acquire) {
        return true;
    }
    let _guard = INIT_OR_ENABLE.lock().unwrap_or_else(|e| e.into_inner());
    if live.enabled.load(Ordering::Acquire) {
        return true;
    }
    let mut data = ApiDataV1 {
        ui_size: std::mem::size_of::<ApiDataV1>() as u32,
        ui_version: 1,
        e_mode: 1,
        s_control_str: null(),
        ui_control_str_length: 0,
        max_fps: live.max_fps,
    };
    let hr = unsafe { call_update_state(live.api, (&raw mut data).cast()) };
    if hr == 0 {
        // SAFETY: serialized by `INIT_OR_ENABLE`; `ctx` lives for process lifetime.
        unsafe {
            (*live.ctx).enabled = true;
            (*live.ctx).max_fps = live.max_fps;
        }
        live.enabled.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

/// Attaches `IID_IFfxAntiLag2Data` to `swap_chain` so FSR Frame Generation coordinates
/// real vs interpolated frames with Anti-Lag 2.
pub(crate) fn attach_swapchain(swap_chain: &IDXGISwapChain3) {
    if !on() {
        return;
    }
    let Some(live) = LIVE.get() else {
        return;
    };
    let enabled = ensure_enabled(live);
    if !enabled {
        tracing::warn!("AMD Anti-Lag 2: driver refused activation; skipping swapchain attachment");
        return;
    }
    let data = FfxAntiLag2Data {
        context: live.ctx,
        enabled,
    };
    // SAFETY: `live.ctx` lives in a leaked `Box` for the process lifetime.
    let res = unsafe {
        swap_chain.SetPrivateData(
            &IID_FFX_ANTILAG2_DATA,
            std::mem::size_of::<FfxAntiLag2Data>() as u32,
            (&raw const data).cast(),
        )
    };
    match res {
        Ok(()) => {
            ATTACHED_SWAPCHAIN.store(swap_chain.as_raw() as usize, Ordering::Release);
            tracing::info!("AMD Radeon Anti-Lag 2 attached to swapchain (IID_IFfxAntiLag2Data)");
        }
        Err(e) => tracing::warn!(error = %e, "AMD Anti-Lag 2: SetPrivateData(IID_IFfxAntiLag2Data) failed"),
    }
}

/// Ensures `swap_chain` has `IID_IFfxAntiLag2Data` attached if Anti-Lag 2
/// activation succeeded on a later frame after initial swapchain creation.
pub(crate) fn ensure_attached(swap_chain: &IDXGISwapChain3) {
    if !on() {
        return;
    }
    let raw = swap_chain.as_raw() as usize;
    if ATTACHED_SWAPCHAIN.load(Ordering::Acquire) == raw {
        return;
    }
    if LIVE.get().is_some_and(|l| l.enabled.load(Ordering::Acquire)) {
        attach_swapchain(swap_chain);
    }
}

/// Called once per frame right as the title begins a new frame (before input polling).
pub(crate) fn update() {
    if !on() {
        return;
    }
    let Some(live) = LIVE.get() else {
        return;
    };
    if !ensure_enabled(live) {
        return;
    }
    // Insert Anti-Lag 2 latency-reducing pacing delay WITHOUT holding any mutex,
    // so the async submit worker can call `mark_end_of_frame()` right before Present.
    unsafe { call_update_state(live.api, null_mut()) };
}

/// Called right before `Present` to mark the end of main rendering workload for FG.
pub(crate) fn mark_end_of_frame() {
    if !on() {
        return;
    }
    let Some(live) = LIVE.get() else {
        return;
    };
    if !live.enabled.load(Ordering::Acquire) {
        return;
    }
    let mut data = ApiDataV2 {
        ui_size: std::mem::size_of::<ApiDataV2>() as u32,
        ui_version: 2,
        flags: 1 << 5, // signalEndOfFrameIdx
        ii_frame_idx: 0,
        uii_reserved: [0; 19],
    };
    unsafe { call_update_state(live.api, (&raw mut data).cast()) };
}
