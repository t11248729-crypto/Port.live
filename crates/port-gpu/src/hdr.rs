//! HDR10 presentation (`PORT_HDR=auto|1|0`, default `auto`): queries the host
//! display's HDR luminance via `IDXGIOutput6::GetDesc1` (matching the window's
//! monitor when known) for `XDisplayTryEnableHdrMode` and configures the swap
//! chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! Ported from Darner (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HdrMode {
    Auto,
    On,
    Off,
}

fn parse_hdr_mode(value: Option<&str>) -> HdrMode {
    let normalized = value.map(str::trim).unwrap_or_default().to_ascii_lowercase();
    match normalized.as_str() {
        "0" | "off" | "false" | "no" => HdrMode::Off,
        "1" | "on" | "true" | "yes" => HdrMode::On,
        "" | "auto" => HdrMode::Auto,
        _ => HdrMode::Auto,
    }
}

fn hdr_mode() -> HdrMode {
    static MODE: OnceLock<HdrMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = std::env::var("PORT_HDR")
            .or_else(|_| std::env::var("DARNER_HDR"))
            .ok();
        parse_hdr_mode(raw.as_deref())
    })
}

/// Whether HDR10 presentation is allowed (`PORT_HDR` is `auto` or `1`).
pub fn hdr_enabled() -> bool {
    hdr_mode() != HdrMode::Off
}

/// Flags that the window's monitor or display configuration changed so the swap
/// chain re-evaluates HDR state before the next present.
pub(crate) fn mark_display_changed() {
    if hdr_enabled() {
        DISPLAY_CHANGED.store(true, Ordering::Release);
    }
}

/// Returns true once if a display or monitor change was flagged.
pub(crate) fn take_display_changed() -> bool {
    DISPLAY_CHANGED.swap(false, Ordering::AcqRel)
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// SDR UI paper white brightness in nits on an HDR10 output (`PORT_HDR_PAPER_WHITE`, 80..=500, default 150).
pub fn paper_white() -> f32 {
    static NITS: OnceLock<f32> = OnceLock::new();
    *NITS.get_or_init(|| {
        std::env::var("PORT_HDR_PAPER_WHITE")
            .or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE"))
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(150.0)
            .clamp(80.0, 500.0)
    })
}

fn output_name(desc: &DXGI_OUTPUT_DESC1) -> String {
    let end = desc
        .DeviceName
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(desc.DeviceName.len());
    String::from_utf16_lossy(&desc.DeviceName[..end])
}

fn window_monitor_rect() -> Option<RECT> {
    let raw = crate::host::shown_hwnd();
    if raw == 0 {
        return None;
    }
    let hwnd = HWND(raw as *mut _);
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain GDI monitor query for the active window.
    unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() }.then_some(mi.rcMonitor)
}

fn rect_matches(a: RECT, b: RECT) -> bool {
    (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
}

/// Host output HDR should follow: the output matching the active window's
/// monitor when known, else the HDR/highest-luminance output across adapters.
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    let target_rect = window_monitor_rect();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        let mut best: Option<DXGI_OUTPUT_DESC1> = None;
        let mut adapter_index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            let mut output_index = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                if let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) {
                    if target_rect.is_some_and(|r| rect_matches(desc.DesktopCoordinates, r)) {
                        return Some(desc);
                    }
                    let hdr = desc.ColorSpace == pq;
                    let replace = match &best {
                        None => true,
                        Some(cur) => {
                            let cur_hdr = cur.ColorSpace == pq;
                            (hdr && !cur_hdr)
                                || (hdr == cur_hdr && desc.MaxLuminance > cur.MaxLuminance)
                        }
                    };
                    if replace {
                        best = Some(desc);
                    }
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
        best
    }
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `PORT_HDR` is `auto` or `1` and the active display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    if !hdr_enabled() {
        return None;
    }
    let Some(d) = output_desc() else {
        tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
        return None;
    };
    static LOGGED: std::sync::Mutex<Option<(String, i32)>> = std::sync::Mutex::new(None);
    let key = (output_name(&d), d.ColorSpace.0);
    if LOGGED.lock().unwrap_or_else(|e| e.into_inner()).as_ref() != Some(&key) {
        tracing::info!(
            device = %key.0,
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            mode = ?hdr_mode(),
            "HDR display output queried via DXGI"
        );
        *LOGGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
    }
    if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
        if hdr_mode() == HdrMode::On {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: Windows display is not in HDR mode; falling back to SDR"
            );
        }
        return None;
    }
    let override_max = std::env::var("PORT_HDR_MAX_NITS")
        .or_else(|_| std::env::var("DARNER_HDR_MAX_NITS"))
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map(|n| n.clamp(200.0, 10_000.0));
    let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
        d.MinLuminance
    } else {
        0.001
    };
    let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
        d.MaxLuminance
    } else {
        1000.0
    };
    let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
        d.MaxFullFrameLuminance
    } else {
        max
    };
    if let Some(m) = override_max {
        max = m;
        max_full = max_full.min(m);
    }
    Some([min, max, max_full])
}

/// Configures the swap chain color space for HDR10 when HDR is active on the
/// display and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    let want_hdr = display_info().is_some() && format == DXGI_FORMAT_R10G10B10A2_UNORM;
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    let prev = HDR_ACTIVE.swap(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok && !prev {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else if !ok {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    } else if prev {
        tracing::info!("swap chain: switched back to SDR (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)");
    }
}

#[cfg(test)]
mod tests {
    use super::{HdrMode, parse_hdr_mode};

    #[test]
    fn hdr_mode_defaults_to_auto_and_parses_overrides() {
        assert_eq!(parse_hdr_mode(None), HdrMode::Auto);
        assert_eq!(parse_hdr_mode(Some("")), HdrMode::Auto);
        assert_eq!(parse_hdr_mode(Some("auto")), HdrMode::Auto);
        assert_eq!(parse_hdr_mode(Some("1")), HdrMode::On);
        assert_eq!(parse_hdr_mode(Some("on")), HdrMode::On);
        assert_eq!(parse_hdr_mode(Some("0")), HdrMode::Off);
        assert_eq!(parse_hdr_mode(Some("off")), HdrMode::Off);
    }
}
