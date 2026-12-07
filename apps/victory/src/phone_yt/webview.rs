//! Offscreen Edge WebView2 host for the in-world 3D phone YouTube app.
//!
//! Dynamically loads `EmbeddedBrowserWebView.dll` from the system's installed
//! Microsoft Edge WebView2 Runtime (zero extra DLLs or crates), opens
//! `https://m.youtube.com` with a mobile User-Agent at portrait 9:16
//! (`432x768`, scaled cleanly onto the 3D phone's `864x1536` render target),
//! captures live frames via `PrintWindow(PW_RENDERFULLCONTENT)` only while the
//! YouTube app is open, pauses video automatically on close, and forwards mouse,
//! keyboard, and gamepad controls via Chrome DevTools Protocol (`Input.*`).

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use victory_gpu::phone_screen::{self, PhoneApp, PhoneInput};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, HBITMAP, HDC, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemAlloc, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_F7};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetWindowThreadProcessId, HWND_BOTTOM, LWA_ALPHA, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetLayeredWindowAttributes, SetWindowPos, TranslateMessage, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows_sys::core::{BOOL, GUID};

/// Capture dimensions: exact 9:16 portrait (half-res of `864x1536`, super crisp
/// and fast to capture & upload at 30 FPS).
const VIEW_W: i32 = 432;
const VIEW_H: i32 = 768;

/// `PW_RENDERFULLCONTENT` (captures DirectComposition / Chromium WebView2 content).
const PW_RENDERFULLCONTENT: u32 = 2;

const YOUTUBE_URL: &str = "https://m.youtube.com";
const DUCKDUCKGO_URL: &str = "https://duckduckgo.com";
const MOBILE_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36";

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_ICOREWEBVIEW2_ENVIRONMENT_OPTIONS: GUID = GUID {
    data1: 0x2fde08a8,
    data2: 0x1e9a,
    data3: 0x4766,
    data4: [0x8c, 0x05, 0x95, 0xa9, 0xce, 0xb9, 0xd1, 0xc5],
};

const IID_ICOREWEBVIEW2_SETTINGS2: GUID = GUID {
    data1: 0xee9a0f68,
    data2: 0xf46c,
    data3: 0x4e32,
    data4: [0xac, 0x23, 0xef, 0x8c, 0xac, 0x22, 0x4d, 0x2a],
};

const BROWSER_ARGS: &str = concat!(
    "--disable-features=CalculateNativeWinOcclusion ",
    "--disable-backgrounding-occluded-windows ",
    "--disable-renderer-backgrounding ",
    "--disable-background-timer-throttling ",
    "--autoplay-policy=no-user-gesture-required"
);

/// Injected into every document before YouTube's scripts run so offscreen/occluded
/// WebView2 never triggers mobile YouTube's background-play auto-pause, and so
/// timeline seeks recover smoothly instead of stalling on an infinite buffer.
const ANTI_PAUSE_SCRIPT: &str = r#"(function(){
  try {
    Object.defineProperty(document, 'hidden', { get: function(){ return false; }, configurable: true });
    Object.defineProperty(document, 'webkitHidden', { get: function(){ return false; }, configurable: true });
    Object.defineProperty(document, 'visibilityState', { get: function(){ return 'visible'; }, configurable: true });
    Object.defineProperty(document, 'webkitVisibilityState', { get: function(){ return 'visible'; }, configurable: true });
    document.hasFocus = function(){ return true; };
    // Match `window.screen` & `window.outer*` to our 432x768 phone viewport:
    // mobile YouTube checks `(outerWidth*outerHeight)/(screen.width*screen.height) < 0.33`
    // and treats a 432x768 window on a desktop monitor as unauthorized PiP,
    // calling `pauseVideo()` on every `timeupdate` (~250ms)!
    var vw = function(){ return window.innerWidth || 432; };
    var vh = function(){ return window.innerHeight || 768; };
    Object.defineProperty(window.screen, 'width', { get: vw, configurable: true });
    Object.defineProperty(window.screen, 'height', { get: vh, configurable: true });
    Object.defineProperty(window.screen, 'availWidth', { get: vw, configurable: true });
    Object.defineProperty(window.screen, 'availHeight', { get: vh, configurable: true });
    Object.defineProperty(window, 'outerWidth', { get: vw, configurable: true });
    Object.defineProperty(window, 'outerHeight', { get: vh, configurable: true });
    var stop = function(e){ e.stopImmediatePropagation(); };
    document.addEventListener('visibilitychange', stop, true);
    document.addEventListener('webkitvisibilitychange', stop, true);
    window.addEventListener('blur', stop, true);
    window.addEventListener('pagehide', stop, true);
    window.addEventListener('freeze', stop, true);

    // Cap YouTube media volume to 50% so it blends nicely with GTA VI audio.
    try {
      var volDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'volume');
      if (volDesc && volDesc.get && volDesc.set) {
        Object.defineProperty(HTMLMediaElement.prototype, 'volume', {
          configurable: true,
          get: function() { return Math.min(1, volDesc.get.call(this) * 2); },
          set: function(val) {
            var n = Number(val);
            if (!isFinite(n)) n = 1;
            volDesc.set.call(this, Math.max(0, Math.min(1, n)) * 0.5);
          }
        });
      }
      var enforceVol = function(el) {
        if (el && volDesc && volDesc.get && volDesc.set && volDesc.get.call(el) > 0.51) {
          volDesc.set.call(el, 0.5);
        }
      };
      document.addEventListener('play', function(e) { enforceVol(e.target); }, true);
      document.addEventListener('loadedmetadata', function(e) { enforceVol(e.target); }, true);
    } catch (_) {}

    function activeVideo() {
      var vids = document.querySelectorAll('video');
      if (!vids.length) return null;
      if (vids.length === 1) return vids[0];
      var cy = window.innerHeight * 0.5;
      var best = null;
      var bestDist = 1e9;
      for (var i = 0; i < vids.length; i++) {
        var r = vids[i].getBoundingClientRect();
        if (r.width < 40 || r.height < 40) continue;
        var mid = (r.top + r.bottom) * 0.5;
        var d = Math.abs(mid - cy);
        if (d < bestDist) { bestDist = d; best = vids[i]; }
      }
      return best || vids[0];
    }

    window.__ytAppClosed = false;

    // Direct click-to-seek on mobile YouTube's timeline bar so tapping any
    // point on the scrubber jumps cleanly without mobile-touch-drag stalls.
    function findScrubber(x, y) {
      var sels = [
        '.progress-bar-line',
        '.ytProgressBarLineProgressBarLine',
        'ytm-progress-bar',
        '.ytp-progress-bar',
        '.player-controls-bottom [role="slider"]',
        '[role="slider"]'
      ];
      for (var i = 0; i < sels.length; i++) {
        var els = document.querySelectorAll(sels[i]);
        for (var j = 0; j < els.length; j++) {
          var r = els[j].getBoundingClientRect();
          if (r.width >= 80 && x >= r.left - 8 && x <= r.right + 8 && y >= r.top - 18 && y <= r.bottom + 18) {
            return r;
          }
        }
      }
      return null;
    }
    function seekVideoTo(v, target) {
      if (!v || !v.duration || !isFinite(v.duration)) return;
      var clamped = Math.max(0, Math.min(v.duration - 0.5, target));
      var wasPaused = v.paused;
      try { v.currentTime = clamped; } catch (_) {}
      if (!wasPaused) {
        var p = v.play();
        if (p && p.catch) p.catch(function(){});
      }
    }
    var swallowClick = false;
    window.addEventListener('mousedown', function(e) {
      var v = activeVideo();
      if (!v || !v.duration || !isFinite(v.duration)) return;
      var r = findScrubber(e.clientX, e.clientY);
      if (!r) return;
      var ratio = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
      seekVideoTo(v, ratio * v.duration);
      swallowClick = true;
      e.stopImmediatePropagation();
      e.preventDefault();
    }, true);
    window.addEventListener('mouseup', function(e) {
      if (swallowClick) {
        e.stopImmediatePropagation();
        e.preventDefault();
      }
    }, true);
    window.addEventListener('click', function(e) {
      if (swallowClick) {
        swallowClick = false;
        e.stopImmediatePropagation();
        e.preventDefault();
      }
    }, true);
    window.addEventListener('keydown', function(e) {
      var tag = (document.activeElement && document.activeElement.tagName || '').toLowerCase();
      if (tag === 'input' || tag === 'textarea') return;
      if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
        var v = activeVideo();
        if (v && v.duration && isFinite(v.duration)) {
          seekVideoTo(v, v.currentTime + (e.key === 'ArrowRight' ? 10 : -10));
          e.stopImmediatePropagation();
          e.preventDefault();
        }
      }
    }, true);

    // Enable scrolling between YouTube Shorts on m.youtube.com/shorts using
    // mouse wheel / right stick / D-Pad Up & Down (throttled to 1 Short/flick).
    var lastShortStep = 0;
    window.addEventListener('wheel', function(e) {
      if (!location.pathname || location.pathname.indexOf('/shorts') !== 0) return;
      if (Math.abs(e.deltaY) < 4) return;
      var now = Date.now();
      if (now - lastShortStep < 420) {
        e.preventDefault();
        return;
      }
      lastShortStep = now;
      window.__ytUserPaused = false;
      var dir = e.deltaY > 0 ? 1 : -1;
      var btn = document.querySelector(
        dir > 0
          ? '#navigation-button-down button, button[aria-label*="Next video" i], button[aria-label="Next" i]'
          : '#navigation-button-up button, button[aria-label*="Previous video" i], button[aria-label="Previous" i]'
      );
      if (btn) {
        btn.click();
        e.preventDefault();
        return;
      }
      // Find the vertical scroll-snap container hosting the Shorts reel.
      var best = null;
      var els = document.querySelectorAll('#shorts-container, .reel-video-in-sequence, .reel-video-in-sequence-new, ytm-shorts, [role="main"], div');
      for (var i = 0; i < els.length; i++) {
        var el = els[i];
        if (el.clientHeight >= 250 && el.scrollHeight > el.clientHeight + 80) {
          var st = getComputedStyle(el);
          if (st.overflowY === 'auto' || st.overflowY === 'scroll' || st.scrollSnapType !== 'none') {
            best = el;
            break;
          }
        }
      }
      if (best) {
        best.scrollBy({ top: dir * best.clientHeight, behavior: 'smooth' });
      } else {
        window.scrollBy({ top: dir * window.innerHeight, behavior: 'smooth' });
      }
      // Once the reel settles on the newly centered Short, pause off-screen
      // reels and ensure the new active Short starts playing.
      setTimeout(function() {
        if (window.__ytAppClosed) return;
        var cur = activeVideo();
        var all = document.querySelectorAll('video');
        for (var k = 0; k < all.length; k++) {
          if (all[k] !== cur) {
            try { all[k].pause(); } catch (_) {}
          }
        }
        if (cur && cur.paused) {
          var p = cur.play();
          if (p && p.catch) p.catch(function(){});
        }
      }, 280);
      e.preventDefault();
    }, { passive: false, capture: true });

    // Watchdog for offscreen MSE seek stalls on normal (non-Shorts) videos.
    var lastTime = -1;
    var stallTicks = 0;
    var lastNudge = 0;
    setInterval(function(){
      if (window.__ytAppClosed) return;
      if (location.pathname && location.pathname.indexOf('/shorts') === 0) {
        stallTicks = 0;
        return;
      }
      var v = activeVideo();
      if (!v || v.ended || !v.duration || !isFinite(v.duration)) { stallTicks = 0; return; }
      var stuckSeeking = v.seeking || (!v.paused && v.readyState < 3 && Math.abs(v.currentTime - lastTime) < 0.01);
      lastTime = v.currentTime;
      if (stuckSeeking) {
        stallTicks++;
        var now = Date.now();
        if (stallTicks >= 4 && now - lastNudge > 3000) {
          lastNudge = now;
          stallTicks = 0;
          try {
            var t = v.currentTime;
            v.currentTime = Math.min(v.duration - 0.5, t + 0.05);
            var p = v.play();
            if (p && p.catch) p.catch(function(){});
          } catch (_) {}
        }
      } else {
        stallTicks = 0;
      }
    }, 550);
  } catch (_) {}
})();"#;

// (The Win32 spelling, kept for the signatures that mirror the COM API.)
#[allow(clippy::upper_case_acronyms)]
type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_NOINTERFACE: HRESULT = -2147467262;
const E_POINTER: HRESULT = -2147467261;

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// Allocates a null-terminated UTF-16 string with `CoTaskMemAlloc` for COM getters.
unsafe fn alloc_com_wstr(s: &str) -> *mut u16 {
    let w = wide(s);
    let bytes = w.len() * std::mem::size_of::<u16>();
    let ptr = unsafe { CoTaskMemAlloc(bytes) }.cast::<u16>();
    if !ptr.is_null() {
        unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), ptr, w.len()) };
    }
    ptr
}

/// Minimal `ICoreWebView2EnvironmentOptions` COM object so we can disable Chromium's
/// native Win32 occlusion tracker and background video throttling.
#[repr(C)]
struct EnvOptions {
    vtable: *const EnvOptionsVtbl,
    refs: AtomicU32,
    target_version: String,
}

#[repr(C)]
struct EnvOptionsVtbl {
    qi: unsafe extern "system" fn(*mut EnvOptions, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut EnvOptions) -> u32,
    release: unsafe extern "system" fn(*mut EnvOptions) -> u32,
    get_additional_args: unsafe extern "system" fn(*mut EnvOptions, *mut *mut u16) -> HRESULT,
    put_additional_args: unsafe extern "system" fn(*mut EnvOptions, *const u16) -> HRESULT,
    get_language: unsafe extern "system" fn(*mut EnvOptions, *mut *mut u16) -> HRESULT,
    put_language: unsafe extern "system" fn(*mut EnvOptions, *const u16) -> HRESULT,
    get_target_ver: unsafe extern "system" fn(*mut EnvOptions, *mut *mut u16) -> HRESULT,
    put_target_ver: unsafe extern "system" fn(*mut EnvOptions, *const u16) -> HRESULT,
    get_sso: unsafe extern "system" fn(*mut EnvOptions, *mut BOOL) -> HRESULT,
    put_sso: unsafe extern "system" fn(*mut EnvOptions, BOOL) -> HRESULT,
}

unsafe extern "system" fn opt_qi(
    this: *mut EnvOptions,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe {
        if !iid.is_null()
            && (guid_eq(&*iid, &IID_IUNKNOWN)
                || guid_eq(&*iid, &IID_ICOREWEBVIEW2_ENVIRONMENT_OPTIONS))
        {
            (*this).refs.fetch_add(1, Ordering::Relaxed);
            *out = this.cast();
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn opt_add_ref(this: *mut EnvOptions) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn opt_release(this: *mut EnvOptions) -> u32 {
    let prev = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) };
    if prev == 1 {
        unsafe { drop(Box::from_raw(this)) };
    }
    prev - 1
}

unsafe extern "system" fn opt_get_additional_args(
    _this: *mut EnvOptions,
    out: *mut *mut u16,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = alloc_com_wstr(BROWSER_ARGS) };
    S_OK
}

unsafe extern "system" fn opt_put_str(_this: *mut EnvOptions, _val: *const u16) -> HRESULT {
    S_OK
}

unsafe extern "system" fn opt_get_null_str(_this: *mut EnvOptions, out: *mut *mut u16) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    S_OK
}

unsafe extern "system" fn opt_get_target_ver(
    this: *mut EnvOptions,
    out: *mut *mut u16,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = alloc_com_wstr(&(*this).target_version) };
    S_OK
}

unsafe extern "system" fn opt_get_sso(_this: *mut EnvOptions, out: *mut BOOL) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn opt_put_sso(_this: *mut EnvOptions, _val: BOOL) -> HRESULT {
    S_OK
}

static ENV_OPTIONS_VTBL: EnvOptionsVtbl = EnvOptionsVtbl {
    qi: opt_qi,
    add_ref: opt_add_ref,
    release: opt_release,
    get_additional_args: opt_get_additional_args,
    put_additional_args: opt_put_str,
    get_language: opt_get_null_str,
    put_language: opt_put_str,
    get_target_ver: opt_get_target_ver,
    put_target_ver: opt_put_str,
    get_sso: opt_get_sso,
    put_sso: opt_put_sso,
};

impl EnvOptions {
    fn create(target_version: String) -> *mut c_void {
        Box::into_raw(Box::new(EnvOptions {
            vtable: &ENV_OPTIONS_VTBL,
            refs: AtomicU32::new(1),
            target_version,
        }))
        .cast()
    }
}

type CreateEnvInternalFn = unsafe extern "system" fn(
    check_running_instance: i32,
    runtime_type: i32,
    user_data_folder: *const u16,
    environment_options: *mut c_void,
    handler: *mut c_void,
) -> HRESULT;

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Finds `EmbeddedBrowserWebView.dll` and its version folder inside the installed
/// Edge WebView2 Runtime.
fn find_webview2_dll() -> Option<(String, PathBuf)> {
    let roots = [
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application"),
        PathBuf::from(r"C:\Program Files\Microsoft\EdgeWebView\Application"),
    ];
    let mut best: Option<(String, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                continue;
            }
            let dll = entry
                .path()
                .join("EBWebView")
                .join("x64")
                .join("EmbeddedBrowserWebView.dll");
            if dll.is_file() && best.as_ref().is_none_or(|(b, _)| name > *b) {
                best = Some((name, dll));
            }
        }
    }
    best
}

// --- Minimal COM vtable wrappers for WebView2 ---

#[inline]
unsafe fn com_slot(obj: *mut c_void, idx: usize) -> *const c_void {
    // SAFETY: `obj` is a valid COM interface pointer whose first field is its vtable*.
    let vtbl = unsafe { *(obj as *const *const *const c_void) };
    unsafe { *vtbl.add(idx) }
}

unsafe fn com_add_ref(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(com_slot(obj, 1)) };
        unsafe { f(obj) };
    }
}

unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(com_slot(obj, 2)) };
        unsafe { f(obj) };
    }
}

unsafe fn com_qi(obj: *mut c_void, iid: &GUID) -> *mut c_void {
    let mut out = std::ptr::null_mut();
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(com_slot(obj, 0)) };
    let hr = unsafe { f(obj, iid, &mut out) };
    if hr >= 0 { out } else { std::ptr::null_mut() }
}

/// Generic COM completion handler (`IUnknown` + `Invoke(HRESULT, *mut c_void)`).
#[repr(C)]
struct ComCallback {
    vtable: *const ComCallbackVtbl,
    refs: AtomicU32,
    tx: Option<mpsc::Sender<(HRESULT, *mut c_void)>>,
}

#[repr(C)]
struct ComCallbackVtbl {
    qi: unsafe extern "system" fn(*mut ComCallback, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut ComCallback) -> u32,
    release: unsafe extern "system" fn(*mut ComCallback) -> u32,
    invoke: unsafe extern "system" fn(*mut ComCallback, HRESULT, *mut c_void) -> HRESULT,
}

unsafe extern "system" fn cb_qi(
    this: *mut ComCallback,
    _iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return -2147467261; // E_POINTER
    }
    unsafe {
        (*this).refs.fetch_add(1, Ordering::Relaxed);
        *out = this.cast();
    }
    S_OK
}

unsafe extern "system" fn cb_add_ref(this: *mut ComCallback) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn cb_release(this: *mut ComCallback) -> u32 {
    let prev = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) };
    if prev == 1 {
        // SAFETY: last COM ref; reclaim the Box allocated in `ComCallback::new`.
        unsafe { drop(Box::from_raw(this)) };
    }
    prev - 1
}

unsafe extern "system" fn cb_invoke(
    this: *mut ComCallback,
    hr: HRESULT,
    result_obj: *mut c_void,
) -> HRESULT {
    unsafe {
        if !result_obj.is_null() {
            com_add_ref(result_obj);
        }
        if let Some(tx) = (*this).tx.take() {
            let _ = tx.send((hr, result_obj));
        }
    }
    S_OK
}

static CB_VTBL: ComCallbackVtbl = ComCallbackVtbl {
    qi: cb_qi,
    add_ref: cb_add_ref,
    release: cb_release,
    invoke: cb_invoke,
};

impl ComCallback {
    fn create() -> (*mut c_void, mpsc::Receiver<(HRESULT, *mut c_void)>) {
        let (tx, rx) = mpsc::channel();
        let boxed = Box::new(ComCallback {
            vtable: &CB_VTBL,
            refs: AtomicU32::new(1),
            tx: Some(tx),
        });
        (Box::into_raw(boxed).cast(), rx)
    }
}

/// Pumps Win32 messages on this STA thread until `rx` delivers a result or times out.
fn pump_until(
    rx: &mpsc::Receiver<(HRESULT, *mut c_void)>,
    timeout: Duration,
) -> Option<(HRESULT, *mut c_void)> {
    let deadline = Instant::now() + timeout;
    let mut msg = MSG::default();
    while Instant::now() < deadline {
        if let Ok(val) = rx.try_recv() {
            return Some(val);
        }
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    None
}

struct WebViewHandle {
    controller: *mut c_void,
    webview: *mut c_void,
}

impl WebViewHandle {
    unsafe fn navigate(&self, url: &str) {
        let w = wide(url);
        // ICoreWebView2::Navigate = vtable slot 5
        let f: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 5)) };
        let _ = unsafe { f(self.webview, w.as_ptr()) };
    }

    unsafe fn add_script_on_document_created(&self, js: &str) {
        let w = wide(js);
        // ICoreWebView2::AddScriptToExecuteOnDocumentCreated = vtable slot 27
        let f: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 27)) };
        let _ = unsafe { f(self.webview, w.as_ptr(), std::ptr::null_mut()) };
    }

    unsafe fn execute_script(&self, js: &str) {
        let w = wide(js);
        // ICoreWebView2::ExecuteScript = vtable slot 29
        let f: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 29)) };
        let _ = unsafe { f(self.webview, w.as_ptr(), std::ptr::null_mut()) };
    }

    unsafe fn call_cdp(&self, method: &str, params_json: &str) {
        let m = wide(method);
        let p = wide(params_json);
        // ICoreWebView2::CallDevToolsProtocolMethod = vtable slot 36
        let f: unsafe extern "system" fn(*mut c_void, *const u16, *const u16, *mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 36)) };
        let _ = unsafe { f(self.webview, m.as_ptr(), p.as_ptr(), std::ptr::null_mut()) };
    }

    unsafe fn can_go_back(&self) -> bool {
        // ICoreWebView2::get_CanGoBack = vtable slot 38
        let f: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 38)) };
        let mut can: BOOL = 0;
        let hr = unsafe { f(self.webview, &mut can) };
        hr >= 0 && can != 0
    }

    unsafe fn go_back(&self) {
        // ICoreWebView2::GoBack = vtable slot 40
        let f: unsafe extern "system" fn(*mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 40)) };
        let _ = unsafe { f(self.webview) };
    }

    unsafe fn set_mobile_ua(&self) {
        // ICoreWebView2::get_Settings = vtable slot 3
        let get_settings: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.webview, 3)) };
        let mut settings = std::ptr::null_mut();
        if unsafe { get_settings(self.webview, &mut settings) } >= 0 && !settings.is_null() {
            let settings2 = unsafe { com_qi(settings, &IID_ICOREWEBVIEW2_SETTINGS2) };
            if !settings2.is_null() {
                let ua = wide(MOBILE_USER_AGENT);
                // ICoreWebView2Settings2::put_UserAgent = vtable slot 22
                let put_ua: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT =
                    unsafe { std::mem::transmute(com_slot(settings2, 22)) };
                let _ = unsafe { put_ua(settings2, ua.as_ptr()) };
                unsafe { com_release(settings2) };
            }
            unsafe { com_release(settings) };
        }
    }

    #[cfg(test)]
    unsafe fn close(self) {
        drop(self);
    }
}

impl Drop for WebViewHandle {
    fn drop(&mut self) {
        // ICoreWebView2Controller::Close = vtable slot 24
        let close_fn: unsafe extern "system" fn(*mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(com_slot(self.controller, 24)) };
        let _ = unsafe { close_fn(self.controller) };
        unsafe {
            com_release(self.webview);
            com_release(self.controller);
        }
    }
}

struct CaptureSurface {
    dc: HDC,
    bmp: HBITMAP,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl CaptureSurface {
    fn new(width: i32, height: i32) -> Option<Self> {
        // SAFETY: standard GDI offscreen top-down 32bpp DIBSection creation.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // negative height = top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            SelectObject(dc, bmp);
            Some(Self {
                dc,
                bmp,
                bits: bits.cast::<u8>(),
                width,
                height,
            })
        }
    }

    fn capture(&self, hwnd: HWND) -> bool {
        // SAFETY: `self.dc` holds our `VIEW_W x VIEW_H` DIBSection; `hwnd` is alive.
        let ok = unsafe { PrintWindow(hwnd, self.dc, PW_RENDERFULLCONTENT) };
        if ok != 0 {
            let len = (self.width as usize) * (self.height as usize) * 4;
            // SAFETY: `self.bits` points to `len` bytes of top-down BGRA pixels.
            let slice = unsafe { std::slice::from_raw_parts(self.bits, len) };
            phone_screen::submit_frame(self.width as u32, self.height as u32, slice);
            true
        } else {
            false
        }
    }
}

impl Drop for CaptureSurface {
    fn drop(&mut self) {
        // SAFETY: releasing GDI handles owned by this struct.
        unsafe {
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_host_window() -> Option<HWND> {
    let class_name = wide("VictoryPhoneYouTubeHost");
    let title = wide("VictoryPhoneYouTube");
    // SAFETY: creating an invisible (alpha=1), click-through, non-activating
    // popup window so Chromium's compositor stays active without stealing focus.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(host_wndproc),
            hInstance: hinst,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            VIEW_W,
            VIEW_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return None;
        }
        // Alpha = 1/255: invisible to user, yet visible to DWM so PrintWindow
        // captures crisp full-opacity WebView2 frames at 30+ FPS!
        SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
        SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        );
        Some(hwnd)
    }
}

unsafe fn init_webview2(hwnd: HWND, start_url: &str) -> Option<WebViewHandle> {
    let (runtime_ver, dll_path) = find_webview2_dll()?;
    tracing::info!(version = %runtime_ver, path = %dll_path.display(), "phone-yt: loading Edge WebView2 runtime");
    let dll_w = wide(&dll_path.to_string_lossy());
    let hmod = unsafe { LoadLibraryW(dll_w.as_ptr()) };
    if hmod.is_null() {
        tracing::warn!("phone-yt: LoadLibraryW failed for EmbeddedBrowserWebView.dll");
        return None;
    }
    let proc = unsafe {
        GetProcAddress(
            hmod,
            c"CreateWebViewEnvironmentWithOptionsInternal".as_ptr().cast(),
        )
    }?;
    let create_env: CreateEnvInternalFn = unsafe { std::mem::transmute(proc) };

    let profile_dir = if cfg!(test) {
        "victory-phone-youtube-profile-test"
    } else {
        "victory-phone-youtube-profile"
    };
    let user_data = std::env::temp_dir().join(profile_dir);
    let _ = std::fs::create_dir_all(&user_data);
    let user_data_w = wide(&user_data.to_string_lossy());

    let (env_cb, env_rx) = ComCallback::create();
    let env_opts = EnvOptions::create(runtime_ver);
    let hr = unsafe {
        create_env(
            1, // checkRunningInstance = TRUE
            0, // Evergreen WebView2 Runtime
            user_data_w.as_ptr(),
            env_opts,
            env_cb,
        )
    };
    unsafe { com_release(env_opts) };
    unsafe { com_release(env_cb) };
    if hr < 0 {
        phone_screen::diag_log(&format!("CreateWebViewEnvironment failed: hr={hr:#x}"));
        tracing::warn!(hr = format_args!("{hr:#x}"), "phone-yt: CreateWebViewEnvironment failed");
        return None;
    }
    let (env_hr, env_ptr) = pump_until(&env_rx, Duration::from_secs(15))?;
    if env_hr < 0 || env_ptr.is_null() {
        phone_screen::diag_log(&format!("WebView2 env callback failed: hr={env_hr:#x}"));
        tracing::warn!(
            hr = format_args!("{env_hr:#x}"),
            "phone-yt: WebView2 environment callback failed"
        );
        return None;
    }

    // ICoreWebView2Environment::CreateCoreWebView2Controller = vtable slot 3
    let create_ctrl: unsafe extern "system" fn(*mut c_void, HWND, *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(com_slot(env_ptr, 3)) };
    let (ctrl_cb, ctrl_rx) = ComCallback::create();
    let hr = unsafe { create_ctrl(env_ptr, hwnd, ctrl_cb) };
    unsafe { com_release(ctrl_cb) };
    unsafe { com_release(env_ptr) };
    if hr < 0 {
        tracing::warn!(hr = format_args!("{hr:#x}"), "phone-yt: CreateCoreWebView2Controller failed");
        return None;
    }
    let (ctrl_hr, ctrl_ptr) = pump_until(&ctrl_rx, Duration::from_secs(15))?;
    if ctrl_hr < 0 || ctrl_ptr.is_null() {
        tracing::warn!(
            hr = format_args!("{ctrl_hr:#x}"),
            "phone-yt: WebView2 controller callback failed"
        );
        return None;
    }

    // Set controller bounds & visibility.
    // Note: on Windows x64 ABI, 16-byte `RECT` by value is passed by pointer in RDX.
    let bounds = RECT {
        left: 0,
        top: 0,
        right: VIEW_W,
        bottom: VIEW_H,
    };
    // ICoreWebView2Controller::put_Bounds = vtable slot 6
    let put_bounds: unsafe extern "system" fn(*mut c_void, *const RECT) -> HRESULT =
        unsafe { std::mem::transmute(com_slot(ctrl_ptr, 6)) };
    let _ = unsafe { put_bounds(ctrl_ptr, &bounds) };

    // ICoreWebView2Controller::put_IsVisible = vtable slot 4
    let put_visible: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT =
        unsafe { std::mem::transmute(com_slot(ctrl_ptr, 4)) };
    let _ = unsafe { put_visible(ctrl_ptr, 1) };

    // ICoreWebView2Controller::get_CoreWebView2 = vtable slot 25
    let get_wv: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(com_slot(ctrl_ptr, 25)) };
    let mut wv_ptr = std::ptr::null_mut();
    let hr = unsafe { get_wv(ctrl_ptr, &mut wv_ptr) };
    if hr < 0 || wv_ptr.is_null() {
        tracing::warn!(hr = format_args!("{hr:#x}"), "phone-yt: get_CoreWebView2 failed");
        unsafe { com_release(ctrl_ptr) };
        return None;
    }

    let handle = WebViewHandle {
        controller: ctrl_ptr,
        webview: wv_ptr,
    };
    unsafe {
        handle.set_mobile_ua();
        handle.add_script_on_document_created(ANTI_PAUSE_SCRIPT);
        handle.call_cdp("Emulation.setFocusEmulationEnabled", r#"{"enabled":true}"#);
        handle.call_cdp("Page.setWebLifecycleState", r#"{"state":"active"}"#);
        handle.navigate(start_url);
    }
    tracing::info!(url = start_url, "phone-yt: Edge WebView2 ready!");
    Some(handle)
}

fn dispatch_input(wv: &WebViewHandle, ev: PhoneInput, left_held: &mut bool) {
    let to_px = |nx: f32, ny: f32| -> (i32, i32) {
        (
            (nx.clamp(0.0, 1.0) * VIEW_W as f32) as i32,
            (ny.clamp(0.0, 1.0) * VIEW_H as f32) as i32,
        )
    };
    unsafe {
        match ev {
            PhoneInput::MouseMove { nx, ny } => {
                let (x, y) = to_px(nx, ny);
                let buttons = if *left_held { 1 } else { 0 };
                let json = format!(r#"{{"type":"mouseMoved","x":{x},"y":{y},"buttons":{buttons}}}"#);
                wv.call_cdp("Input.dispatchMouseEvent", &json);
            }
            PhoneInput::MouseButton {
                nx,
                ny,
                down,
                right,
            } => {
                if !right {
                    *left_held = down;
                }
                let (x, y) = to_px(nx, ny);
                let ty = if down { "mousePressed" } else { "mouseReleased" };
                let btn = if right { "right" } else { "left" };
                let buttons = if down { if right { 2 } else { 1 } } else { 0 };
                let json = format!(
                    r#"{{"type":"{ty}","x":{x},"y":{y},"button":"{btn}","buttons":{buttons},"clickCount":1}}"#
                );
                wv.call_cdp("Input.dispatchMouseEvent", &json);
            }
            PhoneInput::PadClick(down) => {
                *left_held = down;
                let (nx, ny, _) = phone_screen::cursor_norm();
                let (x, y) = to_px(nx, ny);
                let ty = if down { "mousePressed" } else { "mouseReleased" };
                let buttons = if down { 1 } else { 0 };
                let json = format!(
                    r#"{{"type":"{ty}","x":{x},"y":{y},"button":"left","buttons":{buttons},"clickCount":1}}"#
                );
                wv.call_cdp("Input.dispatchMouseEvent", &json);
            }
            PhoneInput::MouseWheel { delta_y } | PhoneInput::PadScroll(delta_y) => {
                let (nx, ny, _) = phone_screen::cursor_norm();
                let (x, y) = to_px(nx, ny);
                // CDP deltaY > 0 scrolls down; Win32 wheel delta > 0 scrolls up.
                let dy = -delta_y;
                let json = format!(
                    r#"{{"type":"mouseWheel","x":{x},"y":{y},"deltaX":0,"deltaY":{dy}}}"#
                );
                wv.call_cdp("Input.dispatchMouseEvent", &json);
            }
            PhoneInput::Key { vk, down } => {
                let ty = if down { "rawKeyDown" } else { "keyUp" };
                let key_name = match vk {
                    0x08 => "Backspace",
                    0x09 => "Tab",
                    0x0D => "Enter",
                    0x20 => " ",
                    0x25 => "ArrowLeft",
                    0x26 => "ArrowUp",
                    0x27 => "ArrowRight",
                    0x28 => "ArrowDown",
                    _ => "",
                };
                let json = if !key_name.is_empty() {
                    format!(
                        r#"{{"type":"{ty}","windowsVirtualKeyCode":{vk},"key":"{key_name}"}}"#
                    )
                } else {
                    format!(r#"{{"type":"{ty}","windowsVirtualKeyCode":{vk}}}"#)
                };
                wv.call_cdp("Input.dispatchKeyEvent", &json);
            }
            PhoneInput::Char(ch) => {
                let escaped = ch.escape_default().to_string();
                let json = format!(r#"{{"type":"char","text":"{escaped}"}}"#);
                wv.call_cdp("Input.dispatchKeyEvent", &json);
            }
            PhoneInput::PadBack => {
                if wv.can_go_back() {
                    wv.go_back();
                } else {
                    phone_screen::set_youtube_open(false);
                }
            }
            PhoneInput::PadSearch => {
                wv.execute_script(
                    r#"(function(){
                        const ddg = document.querySelector('#searchbox_input, #search_form_input_homepage, input[name="q"]');
                        if (ddg) { ddg.focus(); ddg.click(); return; }
                        const btn = document.querySelector('button[aria-label*="Search"], .icon-button.topbar-menu-button-avatar-button, ytm-searchbox button');
                        if (btn) btn.click();
                        setTimeout(() => {
                            const inp = document.querySelector('input[type="search"], input[name="search_query"]');
                            if (inp) { inp.focus(); inp.click(); }
                        }, 150);
                    })();"#,
                );
            }
            PhoneInput::PadPlayPause => {
                wv.execute_script(
                    r#"(function(){
                        const vids = Array.from(document.querySelectorAll('video'));
                        const cy = window.innerHeight * 0.5;
                        vids.sort((a, b) => {
                            const ra = a.getBoundingClientRect(), rb = b.getBoundingClientRect();
                            return Math.abs((ra.top + ra.bottom) * 0.5 - cy) - Math.abs((rb.top + rb.bottom) * 0.5 - cy);
                        });
                        const v = vids[0];
                        if (v) {
                            if (v.paused) { v.play(); } else { v.pause(); }
                        }
                    })();"#,
                );
            }
        }
    }
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Spawns the dedicated STA background thread hosting Edge WebView2.
pub(super) fn start_background_thread() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("victory-phone-yt".into())
        .spawn(run_thread);
}

fn run_thread() {
    // SAFETY: STA COM initialization dedicated to this WebView2 UI thread.
    let com_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if com_hr < 0 {
        tracing::warn!(hr = format_args!("{com_hr:#x}"), "phone-yt: CoInitializeEx failed");
        return;
    }

    let Some(yt_hwnd) = create_host_window() else {
        tracing::warn!("phone-yt: failed to create offscreen WebView2 host window");
        unsafe { CoUninitialize() };
        return;
    };
    let Some(ddg_hwnd) = create_host_window() else {
        tracing::warn!("phone-yt: failed to create DuckDuckGo WebView2 host window");
        unsafe {
            DestroyWindow(yt_hwnd);
            CoUninitialize();
        }
        return;
    };
    let Some(surface) = CaptureSurface::new(VIEW_W, VIEW_H) else {
        tracing::warn!("phone-yt: failed to create DIBSection capture surface");
        unsafe {
            DestroyWindow(ddg_hwnd);
            DestroyWindow(yt_hwnd);
            CoUninitialize();
        }
        return;
    };

    // Lazy-initialize each app's WebView2 only when the user actually opens it,
    // keeping startup fast and idle memory near zero while preserving independent
    // history & state between YouTube and DuckDuckGo.
    let mut yt_wv: Option<WebViewHandle> = None;
    let mut yt_init_attempted = false;
    let mut ddg_wv: Option<WebViewHandle> = None;
    let mut ddg_init_attempted = false;
    let mut prev_app = PhoneApp::None;
    let mut left_held = false;
    let mut f7_was_down = false;
    let mut esc_was_down = false;
    let mut dumped_diag_on_f7 = false;
    let mut last_capture = Instant::now();
    let mut last_phone_poll = Instant::now();
    let mut msg = MSG::default();

    phone_screen::diag_log("webview background thread running (YouTube + DuckDuckGo)");

    let is_our_foreground = || -> bool {
        let mut pid = 0u32;
        // SAFETY: plain foreground window query.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() {
            return false;
        }
        unsafe { GetWindowThreadProcessId(fg, &mut pid) };
        pid == std::process::id()
    };

    loop {
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Reliable F7 & Esc polling (works even when the title window isn't
        // subclassed or raw input bypasses WM_KEYDOWN).
        let fg = is_our_foreground();
        let f7_down = fg && (unsafe { GetAsyncKeyState(i32::from(VK_F7)) } < 0);
        if f7_down && !f7_was_down {
            phone_screen::toggle_youtube_via_f7("async_poll");
            if !dumped_diag_on_f7 {
                dumped_diag_on_f7 = true;
                super::hooks::dump_diagnostics("f7_pressed");
            }
        }
        f7_was_down = f7_down;

        let esc_down = fg && (unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE)) } < 0);
        if esc_down && !esc_was_down && phone_screen::is_youtube_open() {
            phone_screen::diag_log("Esc pressed (async_poll) -> closing phone web app");
            phone_screen::open_app(PhoneApp::None);
        }
        esc_was_down = esc_down;

        // Poll `fwuiAppManager` every 100ms so putting the phone away closes active app.
        if last_phone_poll.elapsed() >= Duration::from_millis(100) {
            last_phone_poll = Instant::now();
            let phone_up = super::hooks::poll_phone_open();
            phone_screen::set_phone_open(phone_up);
        }

        let app = phone_screen::active_app();

        if app == PhoneApp::YouTube && !yt_init_attempted {
            yt_init_attempted = true;
            phone_screen::diag_log("starting Edge WebView2 initialization (YouTube)...");
            yt_wv = unsafe { init_webview2(yt_hwnd, YOUTUBE_URL) };
            if yt_wv.is_some() {
                phone_screen::diag_log("Edge WebView2 initialized successfully -> https://m.youtube.com");
            } else {
                phone_screen::diag_log("Edge WebView2 initialization FAILED (YouTube)");
            }
        }
        if app == PhoneApp::DuckDuckGo && !ddg_init_attempted {
            ddg_init_attempted = true;
            phone_screen::diag_log("starting Edge WebView2 initialization (DuckDuckGo)...");
            ddg_wv = unsafe { init_webview2(ddg_hwnd, DUCKDUCKGO_URL) };
            if ddg_wv.is_some() {
                phone_screen::diag_log("Edge WebView2 initialized successfully -> https://duckduckgo.com");
            } else {
                phone_screen::diag_log("Edge WebView2 initialization FAILED (DuckDuckGo)");
            }
        }

        if prev_app != app {
            left_held = false;
            if prev_app == PhoneApp::YouTube
                && let Some(ref handle) = yt_wv
            {
                unsafe {
                    handle.execute_script(
                        "window.__ytAppClosed = true; document.querySelectorAll('video').forEach(v => v.pause());",
                    );
                }
            }
            if prev_app == PhoneApp::DuckDuckGo
                && let Some(ref handle) = ddg_wv
            {
                unsafe {
                    handle.execute_script(
                        "window.__ytAppClosed = true; document.querySelectorAll('video,audio').forEach(v => v.pause());",
                    );
                }
            }
            let active_pair = match app {
                PhoneApp::YouTube => yt_wv.as_ref().map(|h| (h, yt_hwnd)),
                PhoneApp::DuckDuckGo => ddg_wv.as_ref().map(|h| (h, ddg_hwnd)),
                PhoneApp::None => None,
            };
            if let Some((handle, hwnd)) = active_pair {
                unsafe {
                    handle.call_cdp("Emulation.setFocusEmulationEnabled", r#"{"enabled":true}"#);
                    handle.call_cdp("Page.setWebLifecycleState", r#"{"state":"active"}"#);
                    handle.execute_script("window.__ytAppClosed = false;");
                }
                surface.capture(hwnd);
                last_capture = Instant::now();
            }
            prev_app = app;
        }

        let active_pair = match app {
            PhoneApp::YouTube => yt_wv.as_ref().map(|h| (h, yt_hwnd)),
            PhoneApp::DuckDuckGo => ddg_wv.as_ref().map(|h| (h, ddg_hwnd)),
            PhoneApp::None => None,
        };
        if let Some((handle, hwnd)) = active_pair {
            for ev in phone_screen::take_inputs() {
                dispatch_input(handle, ev, &mut left_held);
            }
            if last_capture.elapsed() >= Duration::from_millis(33) {
                last_capture = Instant::now();
                surface.capture(hwnd);
            }
            std::thread::sleep(Duration::from_millis(8));
        } else {
            // Drain stale input events while closed.
            let _ = phone_screen::take_inputs();
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "launches real Edge WebView2 to verify m.youtube.com offscreen capture"]
    fn webview2_live_youtube_capture() {
        unsafe {
            let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            assert!(hr >= 0, "CoInitializeEx failed: {hr:#x}");
            let hwnd = create_host_window().expect("host window");
            let surface = CaptureSurface::new(VIEW_W, VIEW_H).expect("capture surface");
            let wv = init_webview2(hwnd, YOUTUBE_URL).expect("init_webview2");

            // Pump messages for 5 seconds so m.youtube.com loads & renders.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut msg = MSG::default();
            while Instant::now() < deadline {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            assert!(surface.capture(hwnd), "PrintWindow failed");
            let len = (VIEW_W as usize) * (VIEW_H as usize) * 4;
            let pixels = std::slice::from_raw_parts(surface.bits, len);
            let non_zero = pixels.chunks_exact(4).filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0).count();
            let distinct = pixels
                .chunks_exact(4)
                .step_by(37)
                .map(|p| (p[0], p[1], p[2]))
                .collect::<std::collections::HashSet<_>>()
                .len();
            eprintln!("Captured {VIEW_W}x{VIEW_H}: non_zero={non_zero}, distinct_colors={distinct}");
            assert!(non_zero > 10_000, "captured frame looks blank (non_zero={non_zero})");
            assert!(distinct > 10, "captured frame looks solid color (distinct={distinct})");
            wv.close();
            DestroyWindow(hwnd);
            CoUninitialize();
        }
    }
}

