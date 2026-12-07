//! Custom in-world 3D phone YouTube app (`VICTORY_PHONE_YOUTUBE`).
//!
//! Injects a clickable "YouTube" app tile into GTA VI's in-game phone home
//! screen (`UiHomeScreenApp._homeScreenDynamicAppList`), intercepts its launch
//! on the `CELLPHONE` UI event channel, hosts real mobile YouTube via Windows'
//! built-in Edge WebView2 runtime, and blits live frames onto the 3D phone
//! screen's render target in `victory-gpu`.

#[cfg(windows)]
mod detour;
#[cfg(windows)]
mod hooks;
#[cfg(windows)]
mod icon;
#[cfg(windows)]
mod webview;

/// Installs the in-game phone YouTube hooks and starts the lazy WebView2 host
/// thread when explicitly enabled (`VICTORY_PHONE_YOUTUBE=1`, off by default).
///
/// # Safety
/// `image_base` must be the mapped title executable base before execution begins.
#[cfg(windows)]
pub unsafe fn install_if_enabled(image_base: usize, build_hash: &str) {
    use victory_gpu::phone_screen;

    let enabled = match std::env::var("VICTORY_PHONE_YOUTUBE") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    };
    if !enabled {
        return;
    }
    phone_screen::diag_log(&format!(
        "install_if_enabled: enabled=true image_base={image_base:#x} build_hash={build_hash}"
    ));
    if build_hash != hooks::SUPPORTED_BUILD {
        phone_screen::diag_log(&format!(
            "build_hash mismatch! expected={} got={build_hash}",
            hooks::SUPPORTED_BUILD
        ));
        tracing::warn!(
            build = %build_hash,
            "phone-yt: unavailable for this title build"
        );
        return;
    }
    // SAFETY: build hash verified; image has not started executing yet.
    match unsafe { hooks::install(image_base) } {
        Ok(()) => {
            phone_screen::set_feature_enabled(true);
            webview::start_background_thread();
            phone_screen::diag_log("hooks installed & background thread started (feature_enabled=true)");
            tracing::info!(
                "phone-yt: enabled! Open the in-game phone to launch YouTube (or press F7 while holding phone)"
            );
        }
        Err(err) => {
            phone_screen::diag_log(&format!("hooks::install FAILED: {err:#}"));
            tracing::warn!(%err, "phone-yt: failed to install phone hooks");
        }
    }
}
