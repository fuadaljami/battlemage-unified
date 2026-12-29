//! Compact RGBA `F9` HUD pills, top-edge horizontal `Bar`, and live `Bench` pill:
//! - [`paint_minimal`]: `220×28` (or `260×28` with FG, `154×28` without SmallDetail), radius `8`.
//! - [`paint_bar`]: `694×30` top-edge strip (`738×30` with FG), radius `7`, progressive simplification before fit floor.
//! - [`paint_bench_pill`]: `480×30` (or `256×30` compact) bottom-center benchmark pill using `panels::colour()`.

use super::super::bench::{
    BenchHudPhase, BenchHudSnapshot, format_fps_label, format_phase_label, format_zone_index,
    progress_fraction,
};
use super::super::panels;
use super::super::perf::{PanelInput, PanelOpts};
use super::canvas::{Align, Canvas, Face};
use super::paint::{
    EM_DASH, O_AMBER, O_FG, O_LABEL, O_MS, O_TEXT, O_WHITE, compute_fit, draw_bar_bottom_rule,
    draw_chip, draw_dot, draw_fps_hero_cell, draw_kv_cell, draw_text_mid, draw_v_rule,
    draw_value_unit_cell, fg_shown_fps_int, fit_text, gib, glass_alpha, paint_glass_backdrop,
    stripe_alpha, vram_bar_color, vram_pressure, vram_pressure_color,
};

fn fmt_fps_int(v: Option<f64>) -> String {
    v.filter(|x| x.is_finite() && *x > 0.0)
        .map_or_else(|| EM_DASH.to_owned(), |x| format!("{x:.0}"))
}

fn fmt_ms_1(v: Option<f64>) -> String {
    v.filter(|x| x.is_finite() && *x > 0.0)
        .map_or_else(|| EM_DASH.to_owned(), |x| format!("{x:.1}"))
}

fn fmt_low_fps(low_ms: Option<f32>) -> String {
    low_ms
        .filter(|x| x.is_finite() && *x > 0.0)
        .map_or_else(|| EM_DASH.to_owned(), |ms| format!("{:.0}", 1000.0 / f64::from(ms)))
}

/// FPS-only `94×26` emergency fallback pill when Minimal cannot fit at `k >= 0.60`.
pub(super) fn paint_fps_only(input: &PanelInput, output: (u32, u32), margin: u32) -> Canvas {
    let Some(fit) = compute_fit(94.0, 26.0, output, margin, false, false) else {
        return Canvas::new(0, 0);
    };
    if fit.below_geom_floor() {
        return Canvas::new(0, 0);
    }
    let k = fit.k;
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;
    let mut c = Canvas::new(fit.px_w, fit.px_h);
    let (wf, hf) = (fit.px_w as f32, fit.px_h as f32);
    paint_glass_backdrop(&mut c, wf, hf, (13.0 * k).min(hf * 0.5), theme, opacity);
    let fps_s = fmt_fps_int(input.title_fps);
    draw_value_unit_cell(
        &mut c,
        10.0 * k,
        0.0,
        74.0 * k,
        hf,
        k,
        &fps_s,
        None,
        "FPS",
        16.0,
        700,
        O_WHITE,
        strong_shadow,
    );
    c
}

/// Draws a compact inline `label + value` pair (`1%` + amber value) so label and value sit tightly together.
#[allow(clippy::too_many_arguments)]
fn draw_tight_kv_cell(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    k: f32,
    label: &str,
    val: &str,
    val_color: [u8; 3],
    strong_shadow: bool,
) {
    let gap = 4.0 * k;
    let lbl_sz = 11.0 * k;
    let lbl_w = Canvas::measure(Face::Ui, lbl_sz, 600, label).0;
    let mut val_sz = 13.0 * k;
    let avail = (w - lbl_w - gap).max(8.0 * k);
    if Canvas::measure(Face::Mono, val_sz, 600, val).0 > avail {
        val_sz = 11.0 * k;
    }
    if Canvas::measure(Face::Mono, val_sz, 600, val).0 > avail {
        val_sz = 9.5 * k;
    }
    let val_w = Canvas::measure(Face::Mono, val_sz, 600, val).0;
    let total_w = (lbl_w + gap + val_w).min(w);
    let start_x = x + ((w - total_w) * 0.5).max(0.0);
    let adv = draw_text_mid(
        c,
        Face::Ui,
        start_x,
        y,
        h,
        lbl_sz,
        600,
        O_LABEL,
        1.0,
        Align::Left,
        strong_shadow,
        label,
    );
    draw_text_mid(
        c,
        Face::Mono,
        start_x + adv + gap,
        y,
        h,
        val_sz,
        600,
        val_color,
        1.0,
        Align::Left,
        strong_shadow,
        val,
    );
}

/// Minimal pill (`220×28`, `260×28` with FG, `154×28` without `SmallDetail`, radius `8`).
/// Falls back to `94×26` FPS-only, then hides when geometry pushes `k < 0.60`.
pub(super) fn paint_minimal(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    paint_minimal_with_margin(opts, input, output, panels::painted_margin(output.1))
}

pub(super) fn paint_minimal_with_margin(
    opts: PanelOpts,
    input: &PanelInput,
    output: (u32, u32),
    margin: u32,
) -> Canvas {
    let base_w: f32 = if opts.small_detail { 220.0 } else { 154.0 };
    let show_fg = opts.fg && input.fg_each > 1;
    let fps_extra = if show_fg { 40.0 } else { 0.0 };
    let nom_w = base_w + fps_extra;
    let nom_h = 28.0;

    let Some(fit) = compute_fit(nom_w, nom_h, output, margin, false, false) else {
        return Canvas::new(0, 0);
    };
    if fit.below_geom_floor() {
        return paint_fps_only(input, output, margin);
    }

    let k = fit.k;
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;
    let mut c = Canvas::new(fit.px_w, fit.px_h);
    let (wf, hf) = (fit.px_w as f32, fit.px_h as f32);
    paint_glass_backdrop(&mut c, wf, hf, (8.0 * k).min(hf * 0.5), theme, opacity);

    // Crisp vertical 3dp left theme accent pill (inset x=6, y=6, h=16)
    let accent_a = stripe_alpha(opacity);
    if accent_a > 0.0 {
        c.fill_rounded_rect(
            6.0 * k,
            6.0 * k,
            (3.0 * k).max(1.5),
            16.0 * k,
            1.5 * k,
            theme.accent,
            accent_a,
        );
    }

    let div_h = 14.0 * k;
    let div_y = (hf - div_h) * 0.5;

    let fps_s = fmt_fps_int(input.title_fps);
    let fg_fps = fg_shown_fps_int(opts, input);
    let ms_s = fmt_ms_1(input.title_ms);

    // x=15..(83+fps_extra): title FPS (or `{real} → {fg} FPS` when FG active)
    draw_fps_hero_cell(
        &mut c,
        15.0 * k,
        0.0,
        (68.0 + fps_extra) * k,
        hf,
        k,
        &fps_s,
        fg_fps.as_deref(),
        &[16.0, 14.0, 12.5, 11.0, 9.5],
        0.0,
        strong_shadow,
    );

    // pipe x=87+fps_extra
    draw_v_rule(&mut c, (87.0 + fps_extra) * k, div_y, div_h, 0.18);

    // x=(92+fps_extra)..(148+fps_extra): ms + ms unit
    draw_value_unit_cell(
        &mut c,
        (92.0 + fps_extra) * k,
        0.0,
        56.0 * k,
        hf,
        k,
        &ms_s,
        None,
        "ms",
        13.0,
        600,
        O_MS,
        strong_shadow,
    );

    if opts.small_detail {
        // pipe x=153+fps_extra
        draw_v_rule(&mut c, (153.0 + fps_extra) * k, div_y, div_h, 0.18);
        // x=(158+fps_extra)..(214+fps_extra): tight 1% label + amber low FPS value
        let low_s = fmt_low_fps(input.stats.low_1_ms());
        draw_tight_kv_cell(
            &mut c,
            (158.0 + fps_extra) * k,
            0.0,
            56.0 * k,
            hf,
            k,
            "1%",
            &low_s,
            O_AMBER,
            strong_shadow,
        );
    }

    c
}

/// Planned Bar column visibility and nominal width (pure geometry, testable without GDI).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BarPlan {
    pub(super) show_graph: bool,
    pub(super) show_vram: bool,
    pub(super) show_ram: bool,
    pub(super) show_fg: bool,
    pub(super) nom_w: f32,
    pub(super) nom_h: f32,
}

impl BarPlan {
    pub(super) fn nominal_width(
        show_graph: bool,
        show_vram: bool,
        show_ram: bool,
        show_fg: bool,
    ) -> f32 {
        // 14 left + (68 or 112) FPS + 66 ms + 58 1% + 64 CPU + 10 right = 280 (+44 with FG)
        let mut w = 14.0 + 68.0 + 66.0 + 58.0 + 64.0 + 10.0;
        if show_fg {
            w += 44.0;
        }
        if show_graph {
            w += 108.0;
        }
        if show_vram {
            w += 210.0; // GPU 64 + dot 10 + VRAM 136
        }
        if show_ram {
            w += 96.0; // dot 10 + RAM 86
        }
        w
    }

    pub(super) fn build(
        opts: PanelOpts,
        has_fg: bool,
        output: (u32, u32),
    ) -> Option<(Self, super::paint::FitResult)> {
        let mut show_graph = opts.graph;
        let mut show_vram = opts.vram;
        let mut show_ram = true;
        let show_fg = opts.fg && has_fg;

        loop {
            let nom_w = Self::nominal_width(show_graph, show_vram, show_ram, show_fg);
            let fit = compute_fit(nom_w, 30.0, output, 0, false, true)?;
            if !fit.below_geom_floor() {
                return Some((
                    Self {
                        show_graph,
                        show_vram,
                        show_ram,
                        show_fg,
                        nom_w,
                        nom_h: 30.0,
                    },
                    fit,
                ));
            }
            // Constrained-width simplification order: RAM -> graph -> VRAM.
            if show_ram {
                show_ram = false;
            } else if show_graph {
                show_graph = false;
            } else if show_vram {
                show_vram = false;
            } else {
                return None;
            }
        }
    }
}

/// Top-edge horizontal `Bar` (`694×30` default, `738×30` with FG, radius `7`, bottom accent rule).
/// Simplifies RAM -> graph -> VRAM before falling back to Minimal (top-edge) -> FPS-only -> hide.
pub(super) fn paint_bar(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let has_fg = input.fg_each > 1;
    let Some((plan, fit)) = BarPlan::build(opts, has_fg, output) else {
        return paint_minimal_with_margin(opts, input, output, 0);
    };

    let k = fit.k;
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;
    let mut c = Canvas::new(fit.px_w, fit.px_h);
    let (wf, hf) = (fit.px_w as f32, fit.px_h as f32);
    paint_glass_backdrop(&mut c, wf, hf, (7.0 * k).min(hf * 0.45), theme, opacity);
    draw_bar_bottom_rule(&mut c, wf, hf, k, theme, opacity);

    // Left 3dp theme accent bar (x=7, y=7, h=16)
    let accent_a = stripe_alpha(opacity);
    if accent_a > 0.0 {
        c.fill_rounded_rect(
            7.0 * k,
            7.0 * k,
            (3.0 * k).max(1.5),
            16.0 * k,
            1.5 * k,
            theme.accent,
            accent_a,
        );
    }

    let div_h = 14.0 * k;
    let div_y = (hf - div_h) * 0.5;
    let mut x = 14.0 * k;
    let mut first = true;
    let mut draw_sep = |c: &mut Canvas, at_x: f32| {
        if !first {
            draw_v_rule(c, at_x, div_y, div_h, 0.18);
        }
        first = false;
    };

    // 1. FPS (w=68 without FG, w=112 with FG for `{real} → {fg} FPS`)
    draw_sep(&mut c, x);
    let fps_sec_w = if plan.show_fg { 112.0 } else { 68.0 };
    let fps_s = fmt_fps_int(input.title_fps);
    let fg_fps = fg_shown_fps_int(opts, input);
    draw_fps_hero_cell(
        &mut c,
        x + 4.0 * k,
        0.0,
        (fps_sec_w - 8.0) * k,
        hf,
        k,
        &fps_s,
        fg_fps.as_deref(),
        &[16.0, 14.0, 12.5, 11.0, 9.5],
        0.0,
        strong_shadow,
    );
    x += fps_sec_w * k;

    // 2. title ms (w=66)
    draw_sep(&mut c, x);
    let ms_s = fmt_ms_1(input.title_ms);
    draw_value_unit_cell(
        &mut c,
        x + 4.0 * k,
        0.0,
        58.0 * k,
        hf,
        k,
        &ms_s,
        None,
        "ms",
        13.0,
        600,
        O_MS,
        strong_shadow,
    );
    x += 66.0 * k;

    // 3. 1% low FPS in O_AMBER (w=58)
    draw_sep(&mut c, x);
    let low_s = fmt_low_fps(input.stats.low_1_ms());
    draw_tight_kv_cell(
        &mut c,
        x + 4.0 * k,
        0.0,
        50.0 * k,
        hf,
        k,
        "1%",
        &low_s,
        O_AMBER,
        strong_shadow,
    );
    x += 58.0 * k;

    // 4. Sparkline (w=108, inner 100×18 at y=6)
    if plan.show_graph {
        draw_sep(&mut c, x);
        let hitch_thresh = input.stats.hitch_threshold_ms.map(|t| t as f32);
        c.draw_area_graph(
            x + 4.0 * k,
            6.0 * k,
            100.0 * k,
            18.0 * k,
            &input.times,
            hitch_thresh,
            None,
            k,
            true,
        );
        x += 108.0 * k;
    }

    // 5. GPU · VRAM paired group (w=210: GPU 64 + dot 10 + VRAM 136)
    if plan.show_vram {
        draw_sep(&mut c, x);
        let gpu_s = input
            .gpu_busy
            .filter(|v| v.is_finite())
            .map_or_else(|| EM_DASH.to_owned(), |v| format!("{v:.0}%"));
        draw_kv_cell(
            &mut c,
            x + 4.0 * k,
            0.0,
            56.0 * k,
            hf,
            k,
            "GPU",
            &gpu_s,
            None,
            true,
            O_TEXT,
            strong_shadow,
        );
        x += 64.0 * k;

        // Subtle paired dot between GPU and VRAM
        draw_dot(&mut c, x + 5.0 * k, hf * 0.5, k);
        x += 10.0 * k;

        let pressure = vram_pressure(input.vram.as_ref());
        let vx = x + 4.0 * k;
        let vw = 128.0 * k;
        match &input.vram {
            Some(v) if v.budget > 0 => {
                let vram_s = format!("{:.1}/{:.1} GiB", gib(v.used), gib(v.budget));
                let vram_short = format!("{:.1}/{:.1}G", gib(v.used), gib(v.budget));
                draw_kv_cell(
                    &mut c,
                    vx,
                    2.0 * k,
                    vw,
                    19.0 * k,
                    k,
                    "VRAM",
                    &vram_s,
                    Some(&vram_short),
                    true,
                    vram_pressure_color(pressure),
                    strong_shadow,
                );
                let valid_target = if v.target_known { v.target } else { 0 };
                let den = v.used.max(v.budget).max(valid_target).max(1);
                let frac = (v.used as f64 / den as f64) as f32;
                c.draw_progress_bar(
                    vx,
                    23.0 * k,
                    vw,
                    (2.5 * k).max(2.0),
                    frac,
                    vram_bar_color(pressure),
                    None,
                    false,
                );
            }
            _ => {
                draw_kv_cell(
                    &mut c,
                    vx,
                    0.0,
                    vw,
                    hf,
                    k,
                    "VRAM",
                    EM_DASH,
                    None,
                    true,
                    vram_pressure_color(pressure),
                    strong_shadow,
                );
            }
        }
        x += 136.0 * k;
    }

    // 6. CPU (w=64) · RAM (dot 10 + RAM 86) paired group
    draw_sep(&mut c, x);
    let cpu_s = input
        .sys
        .proc_cpu_pct
        .filter(|v| v.is_finite())
        .map_or_else(|| EM_DASH.to_owned(), |v| format!("{v:.0}%"));
    draw_kv_cell(
        &mut c,
        x + 4.0 * k,
        0.0,
        56.0 * k,
        hf,
        k,
        "CPU",
        &cpu_s,
        None,
        true,
        O_MS,
        strong_shadow,
    );
    x += 64.0 * k;

    if plan.show_ram {
        draw_dot(&mut c, x + 5.0 * k, hf * 0.5, k);
        x += 10.0 * k;

        let (ram_s, ram_short) = if input.sys.ram_ws_bytes > 0 {
            (
                format!("{:.1} GiB", gib(input.sys.ram_ws_bytes)),
                Some(format!("{:.1}G", gib(input.sys.ram_ws_bytes))),
            )
        } else {
            (EM_DASH.to_owned(), None)
        };
        draw_kv_cell(
            &mut c,
            x + 4.0 * k,
            0.0,
            78.0 * k,
            hf,
            k,
            "RAM",
            &ram_s,
            ram_short.as_deref(),
            true,
            O_TEXT,
            strong_shadow,
        );
    }

    c
}

/// Formats the zone label for Bench pill while ellipsizing ONLY the zone name
/// so the `{index}/{count}` prefix (or route fallback) stays intact.
fn fit_bench_zone(snap: &BenchHudSnapshot, max_w: f32, size: f32) -> String {
    if snap.zone_count > 0 && snap.zone_index > 0 {
        let prefix = format!("{}/{}", snap.zone_index, snap.zone_count);
        if snap.zone_name.is_empty() {
            return prefix;
        }
        let full = format!("{prefix} {}", snap.zone_name);
        if Canvas::measure(Face::Ui, size, 600, &full).0 <= max_w {
            return full;
        }
        let pref_sp = format!("{prefix} ");
        let pref_w = Canvas::measure(Face::Ui, size, 600, &pref_sp).0;
        let rem = max_w - pref_w;
        if rem <= 10.0 {
            return prefix;
        }
        let fitted_name = fit_text(Face::Ui, size, 600, &snap.zone_name, rem);
        format!("{pref_sp}{fitted_name}")
    } else if !snap.route_name.is_empty() {
        fit_text(Face::Ui, size, 600, &snap.route_name, max_w)
    } else {
        "route".to_owned()
    }
}

/// Live bottom-center Benchmark pill (`480×30`, radius `15`) using `panels::colour()`
/// and `panels::opacity()`. Compact fallback `256×30`, then scales or hides rather than clipping.
pub(super) fn paint_bench_pill(snap: &BenchHudSnapshot, output: (u32, u32)) -> Canvas {
    let margin = panels::bench_margin(output.1);
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    // Pick full (480x30) if geom_cap >= 0.60, else compact (256x30).
    let (compact_mode, fit) = match compute_fit(480.0, 30.0, output, margin, false, false) {
        Some(f) if !f.below_geom_floor() => (false, f),
        _ => match compute_fit(256.0, 30.0, output, margin, false, false) {
            Some(f) if f.k >= 0.35 => (true, f),
            _ => return Canvas::new(0, 0),
        },
    };

    let k = fit.k;
    let mut c = Canvas::new(fit.px_w, fit.px_h);
    let (wf, hf) = (fit.px_w as f32, fit.px_h as f32);
    paint_glass_backdrop(&mut c, wf, hf, (15.0 * k).min(hf * 0.5), theme, opacity);

    let (phase_text_col, rail_col) = match snap.phase {
        BenchHudPhase::WaitFadeIn | BenchHudPhase::Settle | BenchHudPhase::Warmup => {
            (O_AMBER, O_AMBER)
        }
        BenchHudPhase::Sampling => (O_WHITE, theme.accent),
        BenchHudPhase::Done => (O_FG, O_FG),
    };

    let phase_s = format_phase_label(snap);
    let fps_full_s = format!("AVG {} FPS", format_fps_label(snap.running_fps));
    let fps_compact_s = format!("AVG {}", format_fps_label(snap.running_fps));
    let row_y = 5.0 * k;
    let row_h = 18.0 * k;

    if !compact_mode {
        // B BENCH x=12..60
        draw_chip(
            &mut c,
            12.0 * k,
            row_y,
            48.0 * k,
            row_h,
            k,
            theme.accent,
            O_WHITE,
            opacity,
            "BENCH",
        );
        // L zone x=66..230 (w=164)
        let zone_s = fit_bench_zone(snap, 164.0 * k, 11.0 * k);
        draw_text_mid(
            &mut c,
            Face::Ui,
            66.0 * k,
            row_y,
            row_h,
            11.0 * k,
            600,
            O_TEXT,
            1.0,
            Align::Left,
            strong_shadow,
            &zone_s,
        );
        // Subtle pipe between zone and phase
        draw_v_rule(&mut c, 235.0 * k, 7.0 * k, 14.0 * k, 0.18);
        // S phase x=241..351 (w=110)
        let phase_fit = fit_text(Face::Ui, 12.0 * k, 700, &phase_s, 110.0 * k);
        draw_text_mid(
            &mut c,
            Face::Ui,
            241.0 * k,
            row_y,
            row_h,
            12.0 * k,
            700,
            phase_text_col,
            1.0,
            Align::Left,
            strong_shadow,
            &phase_fit,
        );
        // Subtle pipe between phase and AVG FPS
        draw_v_rule(&mut c, 357.0 * k, 7.0 * k, 14.0 * k, 0.18);
        // M running AVG FPS x=363..468 right
        draw_text_mid(
            &mut c,
            Face::Mono,
            468.0 * k,
            row_y,
            row_h,
            11.0 * k,
            600,
            O_WHITE,
            1.0,
            Align::Right,
            strong_shadow,
            &fps_full_s,
        );
        // Phase progress rail (18, 25, 444, 2)
        if let Some(frac) = progress_fraction(snap) {
            c.draw_progress_bar(18.0 * k, 25.0 * k, 444.0 * k, (2.0 * k).max(1.0), frac, rail_col, None, false);
        }
    } else {
        // Compact 256×30: zone index 12..68, phase 72..172, AVG FPS 176..244, rail w=220
        let idx_s = fit_text(Face::Ui, 11.0 * k, 600, &format_zone_index(snap), 56.0 * k);
        draw_text_mid(
            &mut c,
            Face::Ui,
            12.0 * k,
            row_y,
            row_h,
            11.0 * k,
            600,
            O_TEXT,
            1.0,
            Align::Left,
            strong_shadow,
            &idx_s,
        );
        let phase_fit = fit_text(Face::Ui, 11.0 * k, 700, &phase_s, 100.0 * k);
        draw_text_mid(
            &mut c,
            Face::Ui,
            72.0 * k,
            row_y,
            row_h,
            11.0 * k,
            700,
            phase_text_col,
            1.0,
            Align::Left,
            strong_shadow,
            &phase_fit,
        );
        draw_text_mid(
            &mut c,
            Face::Mono,
            244.0 * k,
            row_y,
            row_h,
            10.5 * k,
            600,
            O_WHITE,
            1.0,
            Align::Right,
            strong_shadow,
            &fps_compact_s,
        );
        if let Some(frac) = progress_fraction(snap) {
            c.draw_progress_bar(18.0 * k, 25.0 * k, 220.0 * k, (2.0 * k).max(1.0), frac, rail_col, None, false);
        }
    }

    c
}

/// Clamps `made` to `of` and formats the `{made} / {of}  {pct}%` counter and fill fraction.
pub(crate) fn format_pipeline_progress(made: u64, of: u64) -> (u64, u64, String, f32) {
    let made = made.min(of);
    let pct = (u128::from(made) * 100)
        .checked_div(u128::from(of))
        .unwrap_or(0) as u64;
    let frac = if of > 0 {
        (made as f64 / of as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let count = format!("{made} / {of}  {pct}%");
    (made, pct, count, frac)
}

/// Sleek painted obsidian glass top-center pill for `"Loading cached pipelines"` /
/// `"Compiling pipelines"` progress (`Place::Top`).
///
/// Uses `paint_glass_backdrop`, a crisp 3dp left theme accent stripe, Open Sans (`Face::Ui`)
/// title, JetBrains Mono (`Face::Mono`) `{made} / {of}  {pct}%` counter, and a smooth
/// rounded progress bar in the active theme accent color.
pub(super) fn paint_pipeline_progress(
    made: u64,
    of: u64,
    loading_cache: bool,
    output: (u32, u32),
) -> Canvas {
    let margin = panels::painted_margin(output.1);
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    let key = if loading_cache {
        "overlay.loading_pipelines"
    } else {
        "overlay.compiling_pipelines"
    };
    let title = larp_core::i18n::text(key);
    let (_, _, count, frac) = format_pipeline_progress(made, of);

    let title_w_1x = Canvas::measure(Face::Ui, 12.0, 600, &title).0;
    let count_w_1x = Canvas::measure(Face::Mono, 11.5, 600, &count).0;
    let nom_w = (18.0 + title_w_1x + 18.0 + count_w_1x + 14.0).clamp(380.0, 560.0);
    let nom_h = 44.0;

    let fit = match compute_fit(nom_w, nom_h, output, margin, false, false) {
        Some(f) if !f.below_geom_floor() => f,
        _ => match compute_fit(280.0, 40.0, output, margin, false, false) {
            Some(f) if f.k >= 0.35 => f,
            _ => return Canvas::new(0, 0),
        },
    };

    let k = fit.k;
    let mut c = Canvas::new(fit.px_w, fit.px_h);
    let (wf, hf) = (fit.px_w as f32, fit.px_h as f32);
    paint_glass_backdrop(&mut c, wf, hf, (10.0 * k).min(hf * 0.5), theme, opacity);

    // Crisp vertical 3dp left theme accent stripe matching Minimal/Bar glass pills.
    let accent_a = stripe_alpha(opacity);
    if accent_a > 0.0 {
        let stripe_y = 8.0 * k;
        let stripe_h = (hf - 16.0 * k).max(4.0 * k);
        c.fill_rounded_rect(
            7.0 * k,
            stripe_y,
            (3.0 * k).max(1.5),
            stripe_h,
            1.5 * k,
            theme.accent,
            accent_a,
        );
    }

    let left_x = 17.0 * k;
    let right_x = wf - 14.0 * k;
    let row_y = 6.0 * k;
    let row_h = 18.0 * k;

    let count_sz = 11.5 * k;
    let count_w = Canvas::measure(Face::Mono, count_sz, 600, &count).0;
    let title_sz = 12.0 * k;
    let title_avail = (right_x - left_x - count_w - 12.0 * k).max(24.0 * k);
    let fitted_title = fit_text(Face::Ui, title_sz, 600, &title, title_avail);

    draw_text_mid(
        &mut c,
        Face::Ui,
        left_x,
        row_y,
        row_h,
        title_sz,
        600,
        O_TEXT,
        1.0,
        Align::Left,
        strong_shadow,
        &fitted_title,
    );
    draw_text_mid(
        &mut c,
        Face::Mono,
        right_x,
        row_y,
        row_h,
        count_sz,
        600,
        O_WHITE,
        1.0,
        Align::Right,
        strong_shadow,
        &count,
    );

    let bar_h = (5.0 * k).max(2.5);
    let bar_y = (hf - 9.0 * k - bar_h).max(row_y + row_h + 3.0 * k);
    let bar_w = (right_x - left_x).max(4.0);
    c.draw_progress_bar(left_x, bar_y, bar_w, bar_h, frac, theme.accent, None, false);

    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::painted::paint::has_fg_green_pixels;
    use crate::overlay::perf::{HudExtra, SystemMetrics, compute_ring_stats};

    fn fg_input(title_fps: f64, shown_fps: Option<f64>, fg_each: u32, fg_proxy: bool) -> PanelInput {
        PanelInput {
            title_fps: Some(title_fps),
            title_ms: Some(1000.0 / title_fps.max(1.0)),
            shown_fps,
            fg_each,
            fg_backend: "XeSS",
            fg_proxy,
            times: vec![35.7; 32],
            stats: compute_ring_stats(vec![35.7; 32]),
            dropped: 0,
            gpu_busy: Some(95.0),
            copied_mb: None,
            commit_bytes: 0,
            vram: None,
            pipelines: [0; 4],
            sys: SystemMetrics::default(),
            extra: HudExtra::default(),
        }
    }

    #[test]
    fn minimal_and_bar_render_generated_fps_in_hero_slot_without_overlap() {
        let _guard = super::super::PANEL_STYLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let all_on = PanelOpts { small_detail: true, graph: true, vram: true, fg: true };
        let fg_off = PanelOpts { fg: false, ..all_on };
        assert_eq!(BarPlan::nominal_width(true, true, true, false), 694.0);
        assert_eq!(BarPlan::nominal_width(true, true, true, true), 738.0);

        for (real, shown) in [(2.0, 4.0), (28.0, 56.0), (30.0, 60.0), (120.0, 240.0)] {
            let with_fps = fg_input(real, Some(shown), 2, true);
            let measured = fg_input(real, Some(shown), 2, false);
            let warmup = fg_input(real, None, 2, true);
            let off_in = fg_input(real, None, 0, false);

            let min_fps = paint_minimal(all_on, &with_fps, (1920, 1080));
            let min_meas = paint_minimal(all_on, &measured, (1920, 1080));
            let min_none = paint_minimal(all_on, &warmup, (1920, 1080));
            let min_off = paint_minimal(fg_off, &with_fps, (1920, 1080));
            let min_no_fg = paint_minimal(all_on, &off_in, (1920, 1080));
            assert_eq!((min_fps.w, min_fps.h), (260, 28));
            assert_eq!((min_fps.w, min_fps.h), (min_none.w, min_none.h));
            assert_eq!((min_off.w, min_off.h), (220, 28));
            assert_eq!(min_off.px, min_no_fg.px);
            assert_ne!(
                min_fps.px, min_meas.px,
                "Minimal hero pair must distinguish fg_proxy=true (`~`) from measured fg_proxy=false"
            );
            assert_ne!(min_fps.px, min_none.px, "Minimal must render shown_fps differently from warm-up");
            assert!(
                has_fg_green_pixels(&min_fps, 15, 0, 123, 28),
                "Minimal must draw O_FG pixels in hero FPS cell for {real} -> {shown}"
            );
            assert!(
                !has_fg_green_pixels(&min_fps, 127, 0, min_fps.w, 28),
                "Minimal must not leak O_FG pixels into ms/1% cells for {real} -> {shown}"
            );
            assert!(!has_fg_green_pixels(&min_none, 0, 0, min_none.w, 28));
            assert!(!has_fg_green_pixels(&min_off, 0, 0, min_off.w, 28));

            let bar_fps = paint_bar(all_on, &with_fps, (1920, 1080));
            let bar_meas = paint_bar(all_on, &measured, (1920, 1080));
            let bar_none = paint_bar(all_on, &warmup, (1920, 1080));
            let bar_off = paint_bar(fg_off, &with_fps, (1920, 1080));
            assert_eq!((bar_fps.w, bar_fps.h), (738, 30));
            assert_eq!((bar_fps.w, bar_fps.h), (bar_none.w, bar_none.h));
            assert_eq!((bar_off.w, bar_off.h), (694, 30));
            assert_ne!(
                bar_fps.px, bar_meas.px,
                "Bar hero pair must distinguish fg_proxy=true (`~`) from measured fg_proxy=false"
            );
            assert_ne!(bar_fps.px, bar_none.px, "Bar must render shown_fps differently from warm-up");
            assert!(
                has_fg_green_pixels(&bar_fps, 18, 0, 122, 30),
                "Bar must draw O_FG pixels in section 1 FPS cell for {real} -> {shown}"
            );
            assert!(
                !has_fg_green_pixels(&bar_fps, 126, 0, 192, 30),
                "Bar must not leak O_FG pixels into section 2 ms cell for {real} -> {shown}"
            );
            assert!(!has_fg_green_pixels(&bar_none, 18, 0, 122, 30));
            assert!(!has_fg_green_pixels(&bar_off, 18, 0, 122, 30));
        }
    }

    #[test]
    fn pipeline_progress_pill_renders_glass_output_and_distinguishes_progress() {
        let _guard = super::super::PANEL_STYLE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let zero = paint_pipeline_progress(0, 100, true, (1920, 1080));
        let half = paint_pipeline_progress(50, 100, true, (1920, 1080));
        let compiling = paint_pipeline_progress(50, 100, false, (1920, 1080));
        assert!(zero.w >= 380 && zero.h == 44);
        assert!(half.w >= 380 && half.h == 44);
        assert!(zero.px.chunks_exact(4).any(|p| p[3] > 0));
        assert_ne!(zero.px, half.px, "progress pill must visually reflect progress bar & count");
        assert_ne!(half.px, compiling.px, "loading vs compiling titles must render distinctly");

        let compact = paint_pipeline_progress(42, 100, true, (640, 360));
        assert!(compact.w > 0 && compact.h > 0);
        let empty = paint_pipeline_progress(1, 2, true, (0, 0));
        assert_eq!((empty.w, empty.h), (0, 0));
    }
}
