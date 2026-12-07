//! In-world 3D phone screen blitter & shared state for the custom YouTube phone app.
//!
//! When the custom YouTube app is open on the in-game phone, WebView2 captures
//! frames of `m.youtube.com` on a background thread and submits them here via
//! [`submit_frame`]. Whenever the game finishes rendering into the 3D phone's
//! render target (on `OMSetRenderTargets` switch, command-list `Close`,
//! resource barrier, or `draw::readable`), [`maybe_blit`] / [`maybe_blit_after_rt`]
//! copies the latest frame (plus virtual cursor) straight into that guest render
//! target via `CopyTextureRegion` — preserving all pipeline state and working
//! even when the 3D phone mesh samples the texture via bindless descriptors.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::{HostList, host};
use crate::object::This;

/// Whether the in-game phone UI app (`CELLPHONE`) is currently open.
static PHONE_OPEN: AtomicBool = AtomicBool::new(false);

/// Whether `poll_phone_open()` has ever observed the phone open in this session.
static PHONE_SEEN_OPEN: AtomicBool = AtomicBool::new(false);

/// Which custom web app is currently active on the 3D phone screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PhoneApp {
    None = 0,
    YouTube = 1,
    DuckDuckGo = 2,
}

impl PhoneApp {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::YouTube,
            2 => Self::DuckDuckGo,
            _ => Self::None,
        }
    }
}

/// Active custom web app on the 3D phone screen (`PhoneApp as u8`).
static ACTIVE_APP: AtomicU8 = AtomicU8::new(PhoneApp::None as u8);

/// Whether YouTube was toggled open manually via `F7` (so polling doesn't
/// immediately force-close it if the game's UIApp manager layout differs).
static OPENED_VIA_F7: AtomicBool = AtomicBool::new(false);

/// Whether the phone YouTube feature has been enabled for this run.
static FEATURE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Generation counter incremented whenever a new WebView2 frame is submitted.
static FRAME_GEN: AtomicU64 = AtomicU64::new(0);

/// Virtual cursor position in normalized phone-screen coordinates (`0.0..=1.0`),
/// stored as `f32::to_bits()`.
static CURSOR_X: AtomicU32 = AtomicU32::new(0x3f00_0000); // 0.5
static CURSOR_Y: AtomicU32 = AtomicU32::new(0x3f00_0000); // 0.5
static CURSOR_VISIBLE: AtomicBool = AtomicBool::new(false);

/// Latest matched 3D phone render target dimensions (packed `(w << 16) | h`)
/// for diagnostics / logging.
static MATCHED_RT_DIMS: AtomicU32 = AtomicU32::new(0);

/// Monotonic start instant for diagnostic timestamps and F7 debouncing.
static START_TIME: OnceLock<Instant> = OnceLock::new();
static LAST_F7_MS: AtomicU64 = AtomicU64::new(0);
/// Timestamp (`ms` since `START_TIME`) when the current custom phone app opened,
/// driving the brief animated splash + loading spinner (~850ms) on app launch.
static APP_OPENED_MS: AtomicU64 = AtomicU64::new(0);
const SPLASH_MIN_MS: u64 = 850;

/// Persistent diagnostic log file (`%TEMP%\victory-phone-yt.log`) so runtime
/// diagnostics are always inspectable even when launched from the GUI launcher.
static DIAG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

fn start_time() -> Instant {
    *START_TIME.get_or_init(Instant::now)
}

pub fn diag_log_path() -> PathBuf {
    std::env::temp_dir().join("victory-phone-yt.log")
}

/// Appends one timestamped diagnostic line to `%TEMP%\victory-phone-yt.log`.
pub fn diag_log(msg: &str) {
    let elapsed_ms = start_time().elapsed().as_millis();
    let lock = DIAG_FILE.get_or_init(|| {
        let path = diag_log_path();
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok();
        Mutex::new(file)
    });
    if let Ok(mut guard) = lock.lock()
        && let Some(ref mut f) = *guard
    {
        let _ = writeln!(f, "[{elapsed_ms:>8}ms] {msg}");
        let _ = f.flush();
    }
}

/// Input events forwarded from the game window / gamepad to the WebView2 host.
#[derive(Clone, Debug)]
pub enum PhoneInput {
    MouseMove { nx: f32, ny: f32 },
    MouseButton { nx: f32, ny: f32, down: bool, right: bool },
    MouseWheel { delta_y: i32 },
    Key { vk: u16, down: bool },
    Char(char),
    PadClick(bool),
    PadScroll(i32),
    PadBack,
    PadSearch,
    PadPlayPause,
}

static INPUT_QUEUE: Mutex<Vec<PhoneInput>> = Mutex::new(Vec::new());

struct LatestFrame {
    width: u32,
    height: u32,
    /// Top-down BGRA8 pixels (`width * height * 4`).
    bgra: Vec<u8>,
    generation: u64,
}

static LATEST_FRAME: Mutex<LatestFrame> = Mutex::new(LatestFrame {
    width: 0,
    height: 0,
    bgra: Vec::new(),
    generation: 0,
});

/// Mark the phone YouTube feature enabled (called when hooks install).
pub fn set_feature_enabled(enabled: bool) {
    FEATURE_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn feature_enabled() -> bool {
    FEATURE_ENABLED.load(Ordering::Relaxed)
}

pub fn set_phone_open(open: bool) {
    if open {
        PHONE_SEEN_OPEN.store(true, Ordering::Relaxed);
    }
    let was = PHONE_OPEN.swap(open, Ordering::Relaxed);
    if was != open {
        diag_log(&format!("phone_open changed: {was} -> {open}"));
    }
    if was && !open && PHONE_SEEN_OPEN.load(Ordering::Relaxed) && !OPENED_VIA_F7.load(Ordering::Relaxed) {
        // Putting the phone away automatically closes the YouTube app.
        set_youtube_open(false);
    }
}

pub fn is_phone_open() -> bool {
    PHONE_OPEN.load(Ordering::Relaxed)
}

pub fn active_app() -> PhoneApp {
    PhoneApp::from_u8(ACTIVE_APP.load(Ordering::Acquire))
}

pub fn open_app(app: PhoneApp) {
    if app == PhoneApp::None {
        OPENED_VIA_F7.store(false, Ordering::Relaxed);
    }
    let prev = PhoneApp::from_u8(ACTIVE_APP.swap(app as u8, Ordering::AcqRel));
    if prev != app {
        let open = app != PhoneApp::None;
        tracing::info!(?prev, ?app, "phone-yt: custom phone app changed");
        diag_log(&format!(
            "phone_app changed: {prev:?} -> {app:?} (via_f7={})",
            OPENED_VIA_F7.load(Ordering::Relaxed)
        ));
        // Clear any stale frame from a different app so the newly opened app
        // immediately shows its own loading splash until WebView2 submits a frame.
        {
            let generation = FRAME_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let mut guard = LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
            guard.width = 0;
            guard.height = 0;
            guard.bgra.clear();
            guard.generation = generation;
        }
        if open {
            let now_ms = start_time().elapsed().as_millis() as u64;
            APP_OPENED_MS.store(now_ms, Ordering::Release);
            set_cursor_norm(0.5, 0.5, true);
        } else {
            CURSOR_VISIBLE.store(false, Ordering::Relaxed);
        }
    }
}

pub fn set_youtube_open(open: bool) {
    open_app(if open { PhoneApp::YouTube } else { PhoneApp::None });
}

/// Debounced F7 toggle callable from either `WM_KEYDOWN` or background polling
/// without double-toggling.
pub fn toggle_youtube_via_f7(source: &str) -> bool {
    let now_ms = start_time().elapsed().as_millis() as u64;
    let prev_ms = LAST_F7_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev_ms) < 300 {
        return false;
    }
    if LAST_F7_MS
        .compare_exchange(prev_ms, now_ms, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    let next = !is_youtube_open();
    OPENED_VIA_F7.store(next, Ordering::Relaxed);
    diag_log(&format!("F7 pressed ({source}) -> next youtube_open={next}"));
    set_youtube_open(next);
    true
}

pub fn is_youtube_open() -> bool {
    active_app() != PhoneApp::None
}

/// True when YouTube is open on the phone and the F1 menu is not covering it,
/// so keyboard/gamepad controls should drive YouTube instead of game actions.
pub fn is_capturing_input() -> bool {
    is_youtube_open() && !crate::overlay::feed::menu_open()
}

pub fn set_cursor_norm(nx: f32, ny: f32, visible: bool) {
    let x = nx.clamp(0.0, 1.0);
    let y = ny.clamp(0.0, 1.0);
    CURSOR_X.store(x.to_bits(), Ordering::Relaxed);
    CURSOR_Y.store(y.to_bits(), Ordering::Relaxed);
    CURSOR_VISIBLE.store(visible, Ordering::Relaxed);
}

pub fn move_cursor_delta(dx: f32, dy: f32) -> (f32, f32) {
    let x = (f32::from_bits(CURSOR_X.load(Ordering::Relaxed)) + dx).clamp(0.0, 1.0);
    let y = (f32::from_bits(CURSOR_Y.load(Ordering::Relaxed)) + dy).clamp(0.0, 1.0);
    CURSOR_X.store(x.to_bits(), Ordering::Relaxed);
    CURSOR_Y.store(y.to_bits(), Ordering::Relaxed);
    CURSOR_VISIBLE.store(true, Ordering::Relaxed);
    (x, y)
}

pub fn cursor_norm() -> (f32, f32, bool) {
    (
        f32::from_bits(CURSOR_X.load(Ordering::Relaxed)),
        f32::from_bits(CURSOR_Y.load(Ordering::Relaxed)),
        CURSOR_VISIBLE.load(Ordering::Relaxed),
    )
}

/// Submit a captured top-down BGRA8 frame from WebView2.
pub fn submit_frame(width: u32, height: u32, bgra: &[u8]) {
    if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
        return;
    }
    let generation = FRAME_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let mut guard = LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    guard.width = width;
    guard.height = height;
    guard.bgra.clear();
    guard.bgra.extend_from_slice(&bgra[..(width as usize) * (height as usize) * 4]);
    guard.generation = generation;
    if generation == 1 || generation == 30 {
        diag_log(&format!("WebView2 submitted frame #{generation} ({width}x{height})"));
    }
}

pub fn push_input(ev: PhoneInput) {
    let mut q = INPUT_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() < 256 {
        q.push(ev);
    }
}

pub fn take_inputs() -> Vec<PhoneInput> {
    std::mem::take(&mut *INPUT_QUEUE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Optional explicit render target size override via `VICTORY_PHONE_RT=WxH`.
fn forced_rt_size() -> Option<(u32, u32)> {
    static OVERRIDE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        let val = std::env::var("VICTORY_PHONE_RT").ok()?;
        let (w, h) = val.trim().split_once('x').or_else(|| val.trim().split_once('X'))?;
        Some((w.parse().ok()?, h.parse().ok()?))
    })
}

/// Returns whether a 2D guest render target matches the 3D in-game phone screen.
fn matches_phone_rt(desc: &D3D12_RESOURCE_DESC) -> bool {
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.DepthOrArraySize != 1
        || desc.SampleDesc.Count != 1
    {
        return false;
    }
    let w = desc.Width as u32;
    let h = desc.Height;
    if let Some((fw, fh)) = forced_rt_size() {
        return w == fw && h == fh;
    }
    // Exact native MV_Phone resolution from phone_host.xml (864x1536), or any
    // portrait 9:16-ish render target (height > width, 200..=1400 wide).
    if w == 864 && h == 1536 {
        return true;
    }
    if h > w && (200..=1400).contains(&w) && (360..=2400).contains(&h) {
        let aspect = w as f32 / h as f32;
        return (0.40..=0.72).contains(&aspect);
    }
    false
}

/// Map typeless formats to concrete copy-compatible DXGI formats.
fn concrete_format(fmt: DXGI_FORMAT) -> Option<(DXGI_FORMAT, u32)> {
    match fmt {
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        | DXGI_FORMAT_R8G8B8A8_TYPELESS => Some((DXGI_FORMAT_R8G8B8A8_UNORM, 4)),
        DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        | DXGI_FORMAT_B8G8R8A8_TYPELESS => Some((DXGI_FORMAT_B8G8R8A8_UNORM, 4)),
        DXGI_FORMAT_R10G10B10A2_UNORM | DXGI_FORMAT_R10G10B10A2_TYPELESS => {
            Some((DXGI_FORMAT_R10G10B10A2_UNORM, 4))
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => {
            Some((DXGI_FORMAT_R16G16B16A16_FLOAT, 8))
        }
        _ => None,
    }
}

const UPLOAD_RING: usize = 4;

struct UploadSlot {
    resource: ID3D12Resource,
    mapped: *mut u8,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    row_pitch: u32,
}

// SAFETY: Upload buffers are only accessed under `BLITTER`'s Mutex.
unsafe impl Send for UploadSlot {}

struct Blitter {
    slots: [Option<UploadSlot>; UPLOAD_RING],
    next_slot: usize,
    last_uploaded_gen: u64,
    last_cursor_key: u64,
    last_slot_used: usize,
    last_blitted_frame: u64,
    last_blitted_res: usize,
    blit_count: u64,
}

static BLITTER: Mutex<Blitter> = Mutex::new(Blitter {
    slots: [None, None, None, None],
    next_slot: 0,
    last_uploaded_gen: u64::MAX,
    last_cursor_key: u64::MAX,
    last_slot_used: 0,
    last_blitted_frame: u64::MAX,
    last_blitted_res: 0,
    blit_count: 0,
});

/// Unique render-target descriptors observed while YouTube is open, logged once
/// each to `%TEMP%\victory-phone-yt.log` to guarantee exact RT identification.
static SEEN_RTS: Mutex<Vec<(u32, u32, i32, u16, u32, &'static str)>> = Mutex::new(Vec::new());

fn note_rt_seen(desc: &D3D12_RESOURCE_DESC, copy_flags: u32, matched: bool, tag: &'static str) {
    let key = (
        desc.Width as u32,
        desc.Height,
        desc.Format.0,
        desc.MipLevels,
        desc.SampleDesc.Count,
        tag,
    );
    let mut seen = SEEN_RTS.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 96 && !seen.contains(&key) {
        seen.push(key);
        diag_log(&format!(
            "RT seen [{tag}]: {}x{} fmt={} mips={} samples={} array={} flags={:#x} matched={matched}",
            desc.Width,
            desc.Height,
            desc.Format.0,
            desc.MipLevels,
            desc.SampleDesc.Count,
            desc.DepthOrArraySize,
            copy_flags,
        ));
    }
}

fn ensure_slot<'a>(
    device: &ID3D12Device,
    slot: &'a mut Option<UploadSlot>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bpp: u32,
) -> Option<&'a mut UploadSlot> {
    let row_pitch = (width * bpp).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let needs_alloc = match slot {
        Some(s) => s.width != width || s.height != height || s.format != format,
        None => true,
    };
    if needs_alloc {
        let total_bytes = (row_pitch as u64) * (height as u64);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total_bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: valid device, upload heap, buffer desc.
        let res = unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut resource,
            )
        };
        if let Err(e) = res {
            tracing::warn!(%e, width, height, "phone-yt: failed to allocate upload buffer");
            diag_log(&format!("upload alloc failed {width}x{height}: {e}"));
            return None;
        }
        let resource = resource?;
        let mut mapped = std::ptr::null_mut();
        let read_range = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: persistently mapping upload buffer for CPU writes.
        if let Err(e) = unsafe { resource.Map(0, Some(&read_range), Some(&mut mapped)) } {
            tracing::warn!(%e, "phone-yt: failed to map upload buffer");
            return None;
        }
        *slot = Some(UploadSlot {
            resource,
            mapped: mapped.cast::<u8>(),
            width,
            height,
            format,
            row_pitch,
        });
    }
    slot.as_mut()
}

/// Convert sRGB byte `0..=255` to linear IEEE-754 half-float (`u16`).
#[inline]
fn srgb_u8_to_f16(v: u8) -> u16 {
    let c = (v as f32) * (1.0 / 255.0);
    let lin = if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    };
    f32_to_f16(lin)
}

#[inline]
fn f32_to_f16(f: f32) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        sign
    } else if exp >= 31 {
        sign | 0x7c00
    } else {
        sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
    }
}

#[inline]
fn sd_rounded_box(x: f32, y: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = x.abs() - hx + r;
    let qy = y.abs() - hy + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn point_in_triangle(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let d1 = (px - bx) * (ay - by) - (ax - bx) * (py - by);
    let d2 = (px - cx) * (by - cy) - (bx - cx) * (py - cy);
    let d3 = (px - ax) * (cy - ay) - (cx - ax) * (py - ay);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

#[inline]
fn in_ellipse(x: f32, y: f32, cx: f32, cy: f32, rx: f32, ry: f32) -> bool {
    let dx = (x - cx) / rx;
    let dy = (y - cy) / ry;
    dx * dx + dy * dy <= 1.0
}

#[inline]
fn lerp_rgb(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

#[inline]
fn rgb_to_bgra(c: (f32, f32, f32)) -> [u8; 4] {
    [
        (c.2.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        (c.1.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        (c.0.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        255,
    ]
}

/// Renders a polished dark splash screen + animated loading spinner for the
/// active phone web app during launch (~850ms) and while WebView2 initializes.
#[inline]
fn sample_splash_bgra(
    app: PhoneApp,
    spin_rad: f32,
    dx: u32,
    dy: u32,
    dst_w: u32,
    dst_h: u32,
) -> [u8; 4] {
    let scale = (dst_w.min(dst_h) as f32) / 512.0;
    let fx = (dx as f32 - dst_w as f32 * 0.5) / scale;
    let fy_raw = (dy as f32 - dst_h as f32 * 0.5) / scale;
    // Place the app mark slightly above center and the animated spinner below it.
    let fy = fy_raw + 48.0;
    let dist = (fx * fx + fy * fy).sqrt();

    let mut base_col = match app {
        PhoneApp::DuckDuckGo => {
            // Sleek dark slate background with a soft warm orange ambient glow.
            let glow = (1.0 - dist / 280.0).clamp(0.0, 1.0);
            let bg = lerp_rgb((0.082, 0.086, 0.098), (0.165, 0.115, 0.098), glow * glow * 0.7);

            let badge_r = 114.0_f32;
            let cov = (badge_r + 1.0 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                bg
            } else {
                let lx = fx * (122.0 / badge_r);
                let ly = fy * (122.0 / badge_r);
                let ldist = dist * (122.0 / badge_r);
                let t = ((ly + 122.0) / 244.0).clamp(0.0, 1.0);
                let mut col = (0.890 - 0.105 * t, 0.365 - 0.110 * t, 0.220 - 0.105 * t);

                let inner_r = 96.0_f32;
                if ldist >= inner_r - 4.0 && ldist <= inner_r + 3.0 {
                    col = (1.0, 1.0, 1.0);
                }
                if ldist <= inner_r - 2.0 {
                    let in_head = in_ellipse(lx, ly, -10.0, -24.0, 38.0, 36.0);
                    let in_tuft1 = in_ellipse(lx, ly, -18.0, -61.0, 16.0, 10.0);
                    let in_tuft2 = in_ellipse(lx, ly, -4.0, -63.0, 14.0, 9.0);
                    let in_neck = in_ellipse(lx, ly, -14.0, 34.0, 38.0, 56.0);
                    let in_chest = in_ellipse(lx, ly, -8.0, 74.0, 62.0, 44.0);
                    if in_head || in_tuft1 || in_tuft2 || in_neck || in_chest {
                        let sh = ((ly + 60.0) / 160.0).clamp(0.0, 1.0);
                        col = (1.0 - 0.04 * sh, 1.0 - 0.04 * sh, 1.0 - 0.03 * sh);
                    }
                    if in_ellipse(lx, ly, -24.0, -27.0, 8.5, 10.5)
                        || in_ellipse(lx, ly, 4.0, -28.0, 8.5, 10.5)
                    {
                        col = (0.11, 0.16, 0.24);
                    }
                    if in_ellipse(lx, ly, -21.5, -30.5, 2.8, 3.0)
                        || in_ellipse(lx, ly, 6.5, -31.5, 2.8, 3.0)
                    {
                        col = (1.0, 1.0, 1.0);
                    }
                    if in_ellipse(lx, ly, 26.0, -9.0, 33.0, 14.0)
                        || in_ellipse(lx, ly, 20.0, 3.0, 26.0, 11.0)
                    {
                        let bt = ((ly + 23.0) / 36.0).clamp(0.0, 1.0);
                        col = (1.0 - 0.05 * bt, 0.75 - 0.20 * bt, 0.06);
                        if ly > -2.0 && ly < 2.2 && lx > 8.0 && lx < 46.0 {
                            col = (0.78, 0.42, 0.02);
                        }
                    }
                    let bow_l = point_in_triangle(lx, ly, -44.0, 38.0, -44.0, 74.0, -6.0, 56.0);
                    let bow_r = point_in_triangle(lx, ly, 32.0, 38.0, 32.0, 74.0, -6.0, 56.0);
                    if bow_l || bow_r {
                        col = (0.365, 0.690, 0.243);
                    }
                    if in_ellipse(lx, ly, -6.0, 56.0, 11.0, 11.0) {
                        col = (0.255, 0.560, 0.165);
                    }
                }
                lerp_rgb(bg, col, cov)
            }
        }
        _ => {
            // Sleek YouTube mobile dark splash with soft red radial glow + crisp
            // anti-aliased rounded red pill + optically centered white play triangle.
            let glow = (1.0 - dist / 270.0).clamp(0.0, 1.0);
            let bg = lerp_rgb((0.047, 0.047, 0.051), (0.145, 0.048, 0.052), glow * glow * 0.75);

            let hx = 104.0_f32;
            let hy = 73.0_f32;
            let r = 34.0_f32;
            let sd = sd_rounded_box(fx, fy, hx, hy, r);
            let cov = (1.0 - sd).clamp(0.0, 1.0);
            if cov <= 0.0 {
                bg
            } else {
                let t = ((fy + hy) / (2.0 * hy)).clamp(0.0, 1.0);
                let pill = (1.0 - 0.16 * t, 0.06 * (1.0 - t), 0.06 * (1.0 - t));
                let col = if point_in_triangle(fx, fy, -26.0, -37.0, -26.0, 37.0, 40.0, 0.0) {
                    (1.0, 1.0, 1.0)
                } else {
                    pill
                };
                lerp_rgb(bg, col, cov)
            }
        }
    };

    // Animated circular loading spinner centered cleanly below the logo.
    let sy = fy_raw - 140.0;
    let sdist = (fx * fx + sy * sy).sqrt();
    let ring_r = 28.0_f32;
    let ring_half_w = 4.2_f32;
    let ring_cov = (ring_half_w + 1.0 - (sdist - ring_r).abs()).clamp(0.0, 1.0);
    if ring_cov > 0.0 {
        // Subtle track ring.
        let track = (0.24, 0.24, 0.27);
        base_col = lerp_rgb(base_col, track, ring_cov * 0.65);

        // Rotating bright arc (~115 deg sweep) with smooth tail fade.
        let mut a = sy.atan2(fx) - spin_rad;
        a = a.rem_euclid(std::f32::consts::TAU);
        let sweep = 2.0_f32; // ~115 deg
        if a <= sweep {
            let tail = (a / sweep).powf(0.6);
            let accent = match app {
                PhoneApp::DuckDuckGo => (0.95, 0.45, 0.25),
                _ => (0.96, 0.96, 0.98),
            };
            base_col = lerp_rgb(base_col, accent, ring_cov * tail);
        }
    }

    rgb_to_bgra(base_col)
}

/// Sample either the live WebView2 BGRA buffer or the active app's loading
/// splash + spinner while launching or waiting for WebView2.
#[allow(clippy::too_many_arguments)]
#[inline]
fn sample_source_bgra(
    src: &LatestFrame,
    app: PhoneApp,
    show_splash: bool,
    spin_rad: f32,
    dx: u32,
    dy: u32,
    dst_w: u32,
    dst_h: u32,
) -> [u8; 4] {
    if !show_splash && src.width > 0 && src.height > 0 && !src.bgra.is_empty() {
        let sx = ((dx as u64 * src.width as u64) / dst_w as u64).min(src.width as u64 - 1) as usize;
        let sy = ((dy as u64 * src.height as u64) / dst_h as u64).min(src.height as u64 - 1) as usize;
        let off = (sy * src.width as usize + sx) * 4;
        return [src.bgra[off], src.bgra[off + 1], src.bgra[off + 2], 255];
    }
    sample_splash_bgra(app, spin_rad, dx, dy, dst_w, dst_h)
}

/// Fill `slot.mapped` with the scaled/converted frame plus optional cursor dot.
fn fill_upload(
    slot: &mut UploadSlot,
    src: &LatestFrame,
    app: PhoneApp,
    show_splash: bool,
    spin_rad: f32,
    cursor: (f32, f32, bool),
    dst_srgb: bool,
) {
    let w = slot.width;
    let h = slot.height;
    let pitch = slot.row_pitch as usize;
    let cx = (cursor.0 * w as f32) as i32;
    let cy = (cursor.1 * h as f32) as i32;
    let show_cursor = cursor.2 && !show_splash;
    let cursor_r = ((w.min(h) as i32) / 48).max(6);
    let cursor_r2 = cursor_r * cursor_r;
    let cursor_inner2 = (cursor_r - 2).max(2).pow(2);
    let ring_bgra = match app {
        PhoneApp::DuckDuckGo => [51, 88, 222, 255], // #DE5833 in BGRA
        _ => [30, 30, 235, 255],                    // YouTube red in BGRA
    };

    for y in 0..h {
        // SAFETY: row `y` is within the allocated upload buffer (`height * row_pitch`).
        let row = unsafe { std::slice::from_raw_parts_mut(slot.mapped.add(y as usize * pitch), pitch) };
        let dy_c = y as i32 - cy;
        let dy_c2 = dy_c * dy_c;

        for x in 0..w {
            let mut bgra = sample_source_bgra(src, app, show_splash, spin_rad, x, y, w, h);

            if show_cursor && dy_c2 <= cursor_r2 {
                let dx_c = x as i32 - cx;
                let d2 = dx_c * dx_c + dy_c2;
                if d2 <= cursor_inner2 {
                    bgra = [255, 255, 255, 255];
                } else if d2 <= cursor_r2 {
                    bgra = ring_bgra;
                }
            }

            let (b, g, r, a) = (bgra[0], bgra[1], bgra[2], bgra[3]);
            match slot.format {
                DXGI_FORMAT_R8G8B8A8_UNORM => {
                    let o = (x as usize) * 4;
                    row[o] = r;
                    row[o + 1] = g;
                    row[o + 2] = b;
                    row[o + 3] = a;
                }
                DXGI_FORMAT_B8G8R8A8_UNORM => {
                    let o = (x as usize) * 4;
                    row[o] = b;
                    row[o + 1] = g;
                    row[o + 2] = r;
                    row[o + 3] = a;
                }
                DXGI_FORMAT_R10G10B10A2_UNORM => {
                    let r10 = ((r as u32) * 1023 / 255) & 0x3ff;
                    let g10 = ((g as u32) * 1023 / 255) & 0x3ff;
                    let b10 = ((b as u32) * 1023 / 255) & 0x3ff;
                    let packed = r10 | (g10 << 10) | (b10 << 20) | (3u32 << 30);
                    let o = (x as usize) * 4;
                    row[o..o + 4].copy_from_slice(&packed.to_le_bytes());
                }
                DXGI_FORMAT_R16G16B16A16_FLOAT => {
                    let rh = if dst_srgb { f32_to_f16(r as f32 / 255.0) } else { srgb_u8_to_f16(r) };
                    let gh = if dst_srgb { f32_to_f16(g as f32 / 255.0) } else { srgb_u8_to_f16(g) };
                    let bh = if dst_srgb { f32_to_f16(b as f32 / 255.0) } else { srgb_u8_to_f16(b) };
                    let ah = 0x3c00u16; // 1.0f16
                    let o = (x as usize) * 8;
                    row[o..o + 2].copy_from_slice(&rh.to_le_bytes());
                    row[o + 2..o + 4].copy_from_slice(&gh.to_le_bytes());
                    row[o + 4..o + 6].copy_from_slice(&bh.to_le_bytes());
                    row[o + 6..o + 8].copy_from_slice(&ah.to_le_bytes());
                }
                _ => {}
            }
        }
    }
}

fn blit_internal(
    list: &HostList,
    tracked: This,
    dedup_same_frame: bool,
    transition_to_srv: bool,
    tag: &'static str,
) {
    if !is_youtube_open() || tracked.is_null() {
        return;
    }
    // Fast check: only consider render-target textures (flag bit 0 = ALLOW_RENDER_TARGET).
    let Some((copy_flags, desc)) = crate::resource::host_copy_with(tracked, |copy| {
        let flags = copy.flags();
        // SAFETY: valid host ID3D12Resource held under resource lock.
        let desc = unsafe { copy.texture.GetDesc() };
        (flags, desc)
    }) else {
        return;
    };
    if (copy_flags & 0x1) == 0 {
        return;
    }
    let matched = matches_phone_rt(&desc);
    note_rt_seen(&desc, copy_flags, matched, tag);
    if !matched {
        return;
    }
    let Some((copy_fmt, bpp)) = concrete_format(desc.Format) else {
        return;
    };
    let Some(host_res) = crate::resource::host_resource(tracked) else {
        return;
    };
    let Some(h) = host() else {
        return;
    };

    let rt_w = desc.Width as u32;
    let rt_h = desc.Height;
    let packed_dims = (rt_w << 16) | (rt_h & 0xffff);
    if MATCHED_RT_DIMS.swap(packed_dims, Ordering::Relaxed) != packed_dims {
        tracing::info!(
            width = rt_w,
            height = rt_h,
            format = desc.Format.0,
            tag,
            "phone-yt: locked onto 3D phone screen render target"
        );
        diag_log(&format!(
            "LOCKED ONTO 3D phone screen RT [{tag}]: {rt_w}x{rt_h} fmt={} mips={}",
            desc.Format.0, desc.MipLevels
        ));
    }

    let frame_token = crate::frame::current();
    let res_key = tracked as usize;

    let mut blitter = BLITTER.lock().unwrap_or_else(|e| e.into_inner());
    if dedup_same_frame
        && blitter.last_blitted_frame == frame_token
        && blitter.last_blitted_res == res_key
    {
        return;
    }

    let cursor = cursor_norm();
    let now_ms = start_time().elapsed().as_millis() as u64;
    let elapsed_ms = now_ms.saturating_sub(APP_OPENED_MS.load(Ordering::Acquire));
    let app = active_app();
    let src_gen = FRAME_GEN.load(Ordering::Relaxed);
    let in_min_splash = elapsed_ms < SPLASH_MIN_MS;
    // Animate the spinner at ~30fps while the splash screen is active.
    let anim_tick = if in_min_splash || src_gen == 0 {
        (now_ms / 33) << 1
    } else {
        0
    };
    let cursor_key = (((cursor.0.to_bits() as u64) << 33)
        | ((cursor.1.to_bits() as u64) << 1)
        | (cursor.2 as u64))
        ^ anim_tick
        ^ ((app as u64) << 60);

    let needs_upload = blitter.last_uploaded_gen != src_gen
        || blitter.last_cursor_key != cursor_key
        || blitter.slots[blitter.last_slot_used]
            .as_ref()
            .is_none_or(|s| s.width != rt_w || s.height != rt_h || s.format != copy_fmt);

    let slot_idx = if needs_upload {
        let idx = blitter.next_slot % UPLOAD_RING;
        blitter.next_slot = blitter.next_slot.wrapping_add(1);
        let Some(slot) = ensure_slot(&h.device, &mut blitter.slots[idx], rt_w, rt_h, copy_fmt, bpp)
        else {
            return;
        };
        let src = LATEST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
        let show_splash = in_min_splash || src.width == 0 || src.height == 0 || src.bgra.is_empty();
        let spin_rad = (elapsed_ms as f32 * 0.0075).rem_euclid(std::f32::consts::TAU);
        let dst_srgb = matches!(
            desc.Format,
            DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        );
        fill_upload(slot, &src, app, show_splash, spin_rad, cursor, dst_srgb);
        blitter.last_uploaded_gen = src.generation;
        blitter.last_cursor_key = cursor_key;
        blitter.last_slot_used = idx;
        idx
    } else {
        blitter.last_slot_used
    };

    let Some(slot) = blitter.slots[slot_idx].as_ref() else {
        return;
    };

    const COPY_DEST: u32 = 0x400;
    const SHADER_READ: u32 = 0x40 | 0x80;
    crate::list::ensure_state(list, tracked, COPY_DEST);

    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(host_res) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
    };
    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(&slot.resource) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: slot.format,
                    Width: slot.width,
                    Height: slot.height,
                    Depth: 1,
                    RowPitch: slot.row_pitch,
                },
            },
        },
    };
    // SAFETY: open host command list, live dst texture in COPY_DEST and valid upload buffer.
    unsafe {
        list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
    }
    // (`D3D12_TEXTURE_COPY_LOCATION::pResource` is `ManuallyDrop<Option<ID3D12Resource>>`,
    // so letting the locations go here releases nothing of the borrowed COM pointers;
    // no explicit drop is needed.)

    if transition_to_srv {
        crate::list::ensure_state(list, tracked, SHADER_READ);
    }

    blitter.last_blitted_frame = frame_token;
    blitter.last_blitted_res = res_key;
    blitter.blit_count += 1;
    if blitter.blit_count == 1 || blitter.blit_count == 60 {
        diag_log(&format!(
            "blit #{} succeeded [{tag}] into {rt_w}x{rt_h} (src_gen={src_gen})",
            blitter.blit_count
        ));
    }
}

/// Called from `draw::readable` right before a guest texture transitions to
/// `SHADER_RESOURCE`.
pub(crate) fn maybe_blit(list: &HostList, tracked: This) {
    blit_internal(list, tracked, true, false, "readable");
}

/// Called right after the game finishes rendering into a render target (on
/// `OMSetRenderTargets` switch, command list `Close`, or RT->SRV barrier),
/// transitioning it to `SHADER_RESOURCE` so bindless 3D shaders see our pixels.
pub(crate) fn maybe_blit_after_rt(list: &HostList, tracked: This, tag: &'static str) {
    blit_internal(list, tracked, false, true, tag);
}
