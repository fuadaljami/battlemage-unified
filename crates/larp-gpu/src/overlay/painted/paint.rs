//! Shared palette, glass styling, and formatting helpers for the 32-bit RGBA `F9` HUD.

use super::super::panels;
use super::super::perf::{PanelInput, PanelOpts, Size, VramInfo};
use super::canvas::Canvas;

// Palette (sRGB 0..255), matching Battlemage Unified obsidian + dynamic theme accent.
pub(super) const O_WHITE: [u8; 3] = [248, 250, 252];
pub(super) const O_TEXT: [u8; 3] = [226, 232, 240];
pub(super) const O_LABEL: [u8; 3] = [148, 163, 184];
pub(super) const O_DIM: [u8; 3] = [100, 116, 139];
pub(super) const O_FG: [u8; 3] = [52, 211, 153];
pub(super) const O_AMBER: [u8; 3] = [251, 191, 36];
pub(super) const O_HITCH: [u8; 3] = [244, 63, 94];

/// Complete snapshot sent from `perf` to the background HUD painting thread.
#[derive(Clone, Debug)]
pub(crate) struct HudFrame {
    pub(crate) mode: Size,
    pub(crate) opts: PanelOpts,
    pub(crate) input: PanelInput,
    pub(crate) output: (u32, u32),
}

/// Reference height: at 1080p with 100% user scale, `k == 1.0`.
const REF_H: f32 = 1080.0;

/// Effective UI scale factor for output height and live `panels::scale()`.
pub(super) fn ui_scale(output_h: u32) -> f32 {
    (output_h as f32 / REF_H).clamp(0.65, 3.0) * panels::scale()
}

/// Obsidian glass fill opacity mapped smoothly from `panels::opacity()` (`0.0..=1.0`).
pub(super) fn glass_alpha(opacity: f32) -> f32 {
    if opacity <= 0.001 {
        0.0
    } else {
        (0.42 + 0.52 * opacity).clamp(0.42, 0.94)
    }
}

/// Subtle accent-tinted 1px border alpha for glass cards and pills.
pub(super) fn border_alpha(opacity: f32) -> f32 {
    if opacity <= 0.001 {
        0.0
    } else {
        (0.24 + 0.24 * opacity).clamp(0.22, 0.48)
    }
}

/// Accent stripe / top bar alpha.
pub(super) fn stripe_alpha(opacity: f32) -> f32 {
    if opacity <= 0.001 {
        0.0
    } else {
        (0.78 + 0.20 * opacity).clamp(0.75, 0.98)
    }
}

/// Draws the rounded obsidian glass backdrop + 1px accent-tinted border.
pub(super) fn paint_glass_backdrop(
    c: &mut Canvas,
    w: f32,
    h: f32,
    radius: f32,
    theme: panels::Theme,
    opacity: f32,
) {
    let bg_a = glass_alpha(opacity);
    if bg_a <= 0.0 {
        return;
    }
    c.fill_glass_card(0.0, 0.0, w, h, radius, theme.background, bg_a);
    c.stroke_rounded_rect(0.0, 0.0, w, h, radius, 1.0, theme.accent, border_alpha(opacity));
}

pub(super) fn gib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 30)
}

/// Formats bytes as binary `X.X GiB` from 1 GiB up, else `XXX MiB` (never `0 MiB` for nonzero tails).
pub(super) fn size_label(bytes: u64) -> String {
    if bytes == 0 {
        "0 MiB".to_owned()
    } else if bytes >= 1 << 30 {
        format!("{:.1} GiB", gib(bytes))
    } else {
        let mib = (bytes as f64 / f64::from(1u32 << 20)).round().max(1.0) as u64;
        format!("{mib} MiB")
    }
}

/// Formats DXGI `used/budget GiB`, or `--` when budget is zero/unavailable.
pub(super) fn dxgi_ratio_label(used: u64, budget: u64) -> String {
    if budget == 0 {
        "--".to_owned()
    } else {
        format!("{:.1}/{:.1} GiB", gib(used), gib(budget))
    }
}

/// Formats process private commit bytes, or `--` when unavailable (zero).
pub(super) fn commit_label(bytes: u64) -> String {
    if bytes == 0 {
        "--".to_owned()
    } else {
        size_label(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VramPressure {
    Normal,
    OverTarget,
    OverBudget,
    Unavailable,
}

/// Unified VRAM pressure classification evaluated on raw bytes before formatting.
pub(super) fn vram_pressure(vram: Option<&VramInfo>) -> VramPressure {
    let Some(v) = vram else {
        return VramPressure::Unavailable;
    };
    if v.budget == 0 {
        return VramPressure::Unavailable;
    }
    if v.used > v.budget {
        VramPressure::OverBudget
    } else if v.over_target {
        VramPressure::OverTarget
    } else {
        VramPressure::Normal
    }
}

pub(super) fn vram_pressure_color(pressure: VramPressure) -> [u8; 3] {
    match pressure {
        VramPressure::OverBudget => O_HITCH,
        VramPressure::OverTarget => O_AMBER,
        VramPressure::Normal | VramPressure::Unavailable => O_WHITE,
    }
}

pub(super) fn vram_pressure_badge(pressure: VramPressure) -> Option<(&'static str, [u8; 3])> {
    match pressure {
        VramPressure::OverBudget => Some((larp_core::i18n::text("perf.over_budget"), O_HITCH)),
        VramPressure::OverTarget => Some((larp_core::i18n::text("perf.vram_over_target"), O_AMBER)),
        VramPressure::Normal | VramPressure::Unavailable => None,
    }
}

/// Formats an honest FG generator identity badge (`XeFG ×2`, `DLSS FG ×2`, `FSR FG ×2`,
/// `MVFG ×2`, `DittoSR FG ×2`, or fallback `FG ×2`). Returns `None` when `panel_fg` is off or FG inactive.
pub(super) fn fg_chip_text(opts: PanelOpts, fg_each: u32, fg_backend: &str) -> Option<String> {
    if !opts.fg || fg_each <= 1 {
        return None;
    }
    let prefix = match fg_backend {
        "XeSS" => "XeFG",
        "DLSS" => "DLSS FG",
        "FSR" => "FSR FG",
        "MVFG" => "MVFG",
        "DittoSR" => "DittoSR FG",
        _ => "FG",
    };
    Some(format!("{prefix} \u{00D7}{fg_each}"))
}

/// Formats the FG output readout (`~120` for proxy estimate, `P 118/s` for measured Present rate,
/// or `~--` / `P --/s` during warm-up). Returns `None` when `panel_fg` is off or FG inactive.
pub(super) fn fg_output_text(opts: PanelOpts, input: &PanelInput) -> Option<String> {
    if !opts.fg || input.fg_each <= 1 {
        return None;
    }
    if input.fg_proxy {
        Some(
            input
                .shown_fps
                .map_or_else(|| "~--".to_owned(), |fps| format!("~{fps:.0}")),
        )
    } else {
        Some(
            input
                .shown_fps
                .map_or_else(|| "P --/s".to_owned(), |fps| format!("P {fps:.0}/s")),
        )
    }
}

/// Truncates a label with `…` so it fits within `max_w` pixels.
pub(super) fn fit_text(
    face: super::canvas::Face,
    size: f32,
    weight: i32,
    text: &str,
    max_w: f32,
) -> String {
    if max_w <= 4.0 {
        return String::new();
    }
    if Canvas::measure(face, size, weight, text).0 <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (1..chars.len()).rev() {
        let mut s: String = chars[..n].iter().collect();
        while s.ends_with(' ') {
            s.pop();
        }
        s.push('…');
        if Canvas::measure(face, size, weight, &s).0 <= max_w {
            return s;
        }
    }
    "…".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(fg: bool) -> PanelOpts {
        PanelOpts { small_detail: true, graph: true, vram: true, fg }
    }

    #[test]
    fn fg_badges_and_output_honestly_format_and_respect_panel_fg() {
        let on = opts(true);
        let off = opts(false);
        assert_eq!(fg_chip_text(on, 2, "XeSS").as_deref(), Some("XeFG \u{00D7}2"));
        assert_eq!(fg_chip_text(on, 2, "DLSS").as_deref(), Some("DLSS FG \u{00D7}2"));
        assert_eq!(fg_chip_text(on, 2, "FSR").as_deref(), Some("FSR FG \u{00D7}2"));
        assert_eq!(fg_chip_text(on, 3, "MVFG").as_deref(), Some("MVFG \u{00D7}3"));
        assert_eq!(fg_chip_text(on, 2, "DittoSR").as_deref(), Some("DittoSR FG \u{00D7}2"));
        assert_eq!(fg_chip_text(on, 2, "").as_deref(), Some("FG \u{00D7}2"));
        assert_eq!(fg_chip_text(on, 1, "XeSS"), None);
        assert_eq!(fg_chip_text(off, 2, "XeSS"), None);

        let mut input = PanelInput {
            title_fps: Some(60.0),
            title_ms: Some(16.7),
            shown_fps: Some(120.0),
            fg_each: 2,
            fg_backend: "XeSS",
            fg_proxy: true,
            times: Vec::new(),
            stats: crate::overlay::perf::compute_ring_stats(std::iter::empty()),
            dropped: 0,
            gpu_busy: None,
            copied_mb: None,
            commit_bytes: 0,
            vram: None,
            pipelines: [0; 4],
        };
        assert_eq!(fg_output_text(on, &input).as_deref(), Some("~120"));
        assert_eq!(fg_output_text(off, &input), None);
        input.shown_fps = None;
        assert_eq!(fg_output_text(on, &input).as_deref(), Some("~--"));
        input.fg_proxy = false;
        assert_eq!(fg_output_text(on, &input).as_deref(), Some("P --/s"));
        input.shown_fps = Some(118.0);
        assert_eq!(fg_output_text(on, &input).as_deref(), Some("P 118/s"));
    }

    #[test]
    fn binary_units_and_unified_vram_pressure_precedence() {
        assert_eq!(size_label(0), "0 MiB");
        assert_eq!(size_label(1024), "1 MiB"); // Positive tail never rounds to 0 MiB.
        assert_eq!(size_label(512 << 20), "512 MiB");
        assert_eq!(size_label(2 << 30), "2.0 GiB");
        assert_eq!(dxgi_ratio_label(6 << 30, 0), "--");
        assert_eq!(dxgi_ratio_label(6 << 30, 8 << 30), "6.0/8.0 GiB");
        assert_eq!(commit_label(0), "--");
        assert_eq!(commit_label(512 << 20), "512 MiB");

        let mk = |used, target, budget, over_target| VramInfo {
            used,
            target,
            budget,
            over_target,
            shared_used: 0,
            shared_budget: 0,
            pools: Vec::new(),
            heaps_free: 0,
            named_total: 0,
        };
        assert_eq!(vram_pressure(None), VramPressure::Unavailable);
        assert_eq!(vram_pressure(Some(&mk(100, 50, 0, true))), VramPressure::Unavailable);
        // Equality is safe.
        assert_eq!(vram_pressure(Some(&mk(100, 100, 100, false))), VramPressure::Normal);
        // Over target only -> OverTarget.
        assert_eq!(vram_pressure(Some(&mk(90, 80, 100, true))), VramPressure::OverTarget);
        // Over budget takes precedence over over_target.
        assert_eq!(vram_pressure(Some(&mk(110, 80, 100, true))), VramPressure::OverBudget);
        assert_eq!(vram_pressure(Some(&mk(110, 80, 100, false))), VramPressure::OverBudget);
    }
}
