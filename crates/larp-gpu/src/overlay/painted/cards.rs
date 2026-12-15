//! Rich RGBA telemetry card modes for `F9`:
//! - [`paint_normal`]: modern single-column obsidian telemetry card with 2px top accent bar,
//!   large KPI header, filled-area frame-time graph, 2-column pacing grid, and segmented VRAM bar.
//! - [`paint_dev`]: compact, wide horizontal top/bottom docked engineering strip with 4
//!   left-to-right bands: KPI/FG, compact area graph + lows, pacing/system counters, and
//!   VRAM budget + top D3D12MA pool mini-bars.

use super::super::panels;
use super::super::perf::{PanelInput, PanelOpts, VramInfo};
use super::canvas::{Align, Canvas, Face};
use super::paint::{
    O_AMBER, O_DIM, O_FG, O_HITCH, O_LABEL, O_TEXT, O_WHITE, fg_chip_text, fit_text, gb,
    glass_alpha, paint_glass_backdrop, size_label, stripe_alpha, ui_scale,
};

const POOL_FREE: [u8; 3] = [112, 132, 162];
const POOL_OTHER: [u8; 3] = [136, 140, 150];
const POOL_UNNAMED: [u8; 3] = [84, 92, 110];
const POOL_ROW_MIN_BYTES: u64 = 64 << 20;
const MAX_DEV_STRIP_POOLS: usize = 6;

fn fmt_low(ms: Option<f32>) -> (String, String) {
    match ms {
        Some(v) if v > 0.0 => {
            let fps = format!("{:.0} fps", 1000.0 / v.max(0.001));
            let ms_s = if v < 99.95 { format!("{v:.1} ms") } else { format!("{v:.0} ms") };
            (fps, ms_s)
        }
        _ => ("--".into(), String::new()),
    }
}

fn fmt_rate_and_time(ms: f32) -> String {
    let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
    format!("{:.0} fps · {time} ms", 1000.0 / ms.max(0.001))
}

/// Draws the KPI header (large FPS, optional `(Shown)`, right-aligned frame time, and optional FG chip).
/// Returns the height consumed.
#[allow(clippy::too_many_arguments)]
fn draw_kpi_header(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    k: f32,
    opts: PanelOpts,
    input: &PanelInput,
    theme: panels::Theme,
    strong_shadow: bool,
) -> f32 {
    let fps_str = input
        .title_fps
        .map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
    let ms_str = input
        .title_ms
        .map_or_else(|| "--.- ms".to_owned(), |v| format!("{v:.1} ms"));

    let fps_sz = 30.0 * k;
    let (_, fps_h) = Canvas::measure(Face::Mono, fps_sz, 700, &fps_str);
    let mut cx = x;
    cx += c.text(
        Face::Mono,
        cx,
        y,
        fps_sz,
        700,
        O_WHITE,
        1.0,
        Align::Left,
        strong_shadow,
        &fps_str,
    );

    if input.fg_each > 1
        && let Some(shown) = input.shown_fps
    {
        let shown_s = format!("({shown:.0})");
        let sz = 14.5 * k;
        let (_, sh) = Canvas::measure(Face::Mono, sz, 600, &shown_s);
        cx += 5.0 * k;
        cx += c.text(
            Face::Mono,
            cx,
            y + fps_h - sh - 4.0 * k,
            sz,
            600,
            O_FG,
            1.0,
            Align::Left,
            strong_shadow,
            &shown_s,
        );
    }

    let unit_sz = 11.5 * k;
    let (_, unit_h) = Canvas::measure(Face::Ui, unit_sz, 600, "FPS");
    c.text(
        Face::Ui,
        cx + 5.0 * k,
        y + fps_h - unit_h - 4.5 * k,
        unit_sz,
        600,
        O_LABEL,
        1.0,
        Align::Left,
        strong_shadow,
        "FPS",
    );

    // Right side: frame time + optional compact FG chip.
    let ms_sz = 15.0 * k;
    let (_, ms_h) = Canvas::measure(Face::Mono, ms_sz, 600, &ms_str);
    c.text(
        Face::Mono,
        x + w,
        y + 2.0 * k,
        ms_sz,
        600,
        theme.accent,
        1.0,
        Align::Right,
        strong_shadow,
        &ms_str,
    );

    let mut right_bottom = y + 2.0 * k + ms_h;
    if opts.fg
        && let Some(chip) = fg_chip_text(input.fg_each, input.fg_backend, false)
    {
        let chip_sz = 10.5 * k;
        let (tw, th) = Canvas::measure(Face::Ui, chip_sz, 700, &chip);
        let cw = tw + 12.0 * k;
        let ch = th + 4.0 * k;
        let chip_x = (x + w - cw).max(x);
        let chip_y = y + 2.0 * k + ms_h + 3.0 * k;
        let cr = ch * 0.45;
        c.fill_rounded_rect(chip_x, chip_y, cw, ch, cr, O_FG, 0.18);
        c.stroke_rounded_rect(chip_x, chip_y, cw, ch, cr, 1.0, O_FG, 0.55);
        c.text(
            Face::Ui,
            chip_x + 6.0 * k,
            chip_y + (ch - th) * 0.5,
            chip_sz,
            700,
            O_FG,
            1.0,
            Align::Left,
            strong_shadow,
            &chip,
        );
        right_bottom = chip_y + ch;
    }

    (y + fps_h).max(right_bottom) - y
}

/// Draws a sleek 2-column metric grid cell (muted `Open Sans` label above, tabular value + optional sub-value).
#[allow(clippy::too_many_arguments)]
fn draw_metric_cell(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    k: f32,
    label: &str,
    value: &str,
    sub: &str,
    val_color: [u8; 3],
    strong_shadow: bool,
) -> f32 {
    let lbl_sz = 10.5 * k;
    let val_sz = 13.5 * k;
    let sub_sz = 10.5 * k;
    let lbl = fit_text(Face::Ui, lbl_sz, 600, label, w);
    let (_, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, &lbl);
    c.text(Face::Ui, x, y, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, &lbl);

    let vy = y + lh + 1.5 * k;
    let (_, vh) = Canvas::measure(Face::Mono, val_sz, 600, value);
    let vw = c.text(Face::Mono, x, vy, val_sz, 600, val_color, 1.0, Align::Left, strong_shadow, value);
    if !sub.is_empty() && vw + 6.0 * k < w {
        let (_, sh) = Canvas::measure(Face::Mono, sub_sz, 400, sub);
        c.text(
            Face::Mono,
            x + vw + 5.0 * k,
            vy + vh - sh - 1.0 * k,
            sub_sz,
            400,
            O_DIM,
            1.0,
            Align::Left,
            strong_shadow,
            sub,
        );
    }
    lh + 1.5 * k + vh
}

/// Draws a single key-value telemetry row (`Open Sans` muted label left, `JetBrains Mono` value right).
#[allow(clippy::too_many_arguments)]
fn draw_kv_row(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    k: f32,
    label: &str,
    value: &str,
    val_color: [u8; 3],
    strong_shadow: bool,
) -> f32 {
    let lbl_sz = 11.5 * k;
    let val_sz = 12.0 * k;
    let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, value);
    let max_lbl_w = (w - vw - 8.0 * k).max(24.0 * k);
    let lbl = fit_text(Face::Ui, lbl_sz, 400, label, max_lbl_w);
    let (_, lh) = Canvas::measure(Face::Ui, lbl_sz, 400, &lbl);
    let row_h = lh.max(vh);
    c.text(
        Face::Ui,
        x,
        y + (row_h - lh) * 0.5,
        lbl_sz,
        400,
        O_LABEL,
        1.0,
        Align::Left,
        strong_shadow,
        &lbl,
    );
    c.text(
        Face::Mono,
        x + w,
        y + (row_h - vh) * 0.5,
        val_sz,
        600,
        val_color,
        1.0,
        Align::Right,
        strong_shadow,
        value,
    );
    row_h
}

/// Draws the bottom GPU% + VRAM segmented progress bar section (with target-budget tick mark).
#[allow(clippy::too_many_arguments)]
fn draw_vram_section(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    k: f32,
    input: &PanelInput,
    theme: panels::Theme,
    dev: bool,
    strong_shadow: bool,
) -> f32 {
    let mut cy = y;
    c.fill_rect(x, cy, w, 1.0, [255, 255, 255], 0.10);
    cy += 8.0 * k;

    let lbl_sz = 11.5 * k;
    let val_sz = 12.5 * k;

    // Header row: GPU XX% (left) + VRAM X.X / XX.X GB (right)
    let mut header_h = 0.0f32;
    if let Some(busy) = input.gpu_busy {
        let gpu_val = if dev && let Some(copied) = input.copied_mb {
            format!("{busy:.0}% · {copied:.0} MB/f")
        } else {
            format!("{busy:.0}%")
        };
        let (lw, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, "GPU");
        let (_, vh) = Canvas::measure(Face::Mono, val_sz, 600, &gpu_val);
        header_h = header_h.max(lh.max(vh));
        c.text(Face::Ui, x, cy + (header_h - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, "GPU");
        c.text(
            Face::Mono,
            x + lw + 5.0 * k,
            cy + (header_h - vh) * 0.5,
            val_sz,
            600,
            O_WHITE,
            1.0,
            Align::Left,
            strong_shadow,
            &gpu_val,
        );
    }

    if let Some(vram) = &input.vram {
        let vram_col = if vram.used > vram.budget {
            O_HITCH
        } else if vram.over_target {
            O_AMBER
        } else {
            O_WHITE
        };
        let vram_val = format!("{:.1} / {:.1} GB", gb(vram.used), gb(vram.budget));
        let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, &vram_val);
        let (lw, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, "VRAM");
        header_h = header_h.max(lh.max(vh));
        c.text(
            Face::Mono,
            x + w,
            cy + (header_h - vh) * 0.5,
            val_sz,
            600,
            vram_col,
            1.0,
            Align::Right,
            strong_shadow,
            &vram_val,
        );
        c.text(
            Face::Ui,
            x + w - vw - 5.0 * k - lw,
            cy + (header_h - lh) * 0.5,
            lbl_sz,
            600,
            O_LABEL,
            1.0,
            Align::Left,
            strong_shadow,
            "VRAM",
        );
    }
    if header_h > 0.0 {
        cy += header_h + 6.0 * k;
    }

    if let Some(vram) = &input.vram {
        let scale_bytes = vram.budget.max(vram.used).max(1);
        let frac = (vram.used as f64 / scale_bytes as f64) as f32;
        let target_mark = (vram.target > 0 && vram.target < scale_bytes)
            .then_some((vram.target as f64 / scale_bytes as f64) as f32);
        let bar_col = if vram.used > vram.budget {
            O_HITCH
        } else if vram.over_target {
            O_AMBER
        } else {
            theme.accent
        };
        let bar_h = (7.0 * k).max(4.0);
        c.draw_progress_bar(x, cy, w, bar_h, frac, bar_col, target_mark, true);
        cy += bar_h;

        if vram.over_target {
            cy += 5.0 * k;
            let warn = fit_text(Face::Ui, 10.5 * k, 600, larp_core::i18n::text("perf.vram_over_target"), w - 10.0 * k);
            let (_, wh) = Canvas::measure(Face::Ui, 10.5 * k, 600, &warn);
            let bh = wh + 4.0 * k;
            c.fill_rounded_rect(x, cy, w, bh, 4.0 * k, O_AMBER, 0.14);
            c.stroke_rounded_rect(x, cy, w, bh, 4.0 * k, 1.0, O_AMBER, 0.42);
            c.text(
                Face::Ui,
                x + 6.0 * k,
                cy + (bh - wh) * 0.5,
                10.5 * k,
                600,
                O_AMBER,
                1.0,
                Align::Left,
                strong_shadow,
                &warn,
            );
            cy += bh;
        }
    }

    cy - y
}

/// Paints the `Normal` modern obsidian telemetry card.
pub(super) fn paint_normal(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    let mut k = ui_scale(output.1);
    let max_w = (output.0 as f32 * 0.94).max(240.0);
    let base_w = 336.0;
    if base_w * k > max_w {
        k = (max_w / base_w).clamp(0.45, 3.0);
    }

    let pad = 14.0 * k;
    let inner_w = base_w * k - 2.0 * pad;
    let has_vram = opts.vram && (input.gpu_busy.is_some() || input.vram.is_some());

    // Measure exact height cleanly via a tiny dry-run pass of section heights.
    let (_, fps_h) = Canvas::measure(Face::Mono, 30.0 * k, 700, "144");
    let (_, ms_h) = Canvas::measure(Face::Mono, 15.0 * k, 600, "16.7 ms");
    let fg_h = if opts.fg && input.fg_each > 1 {
        let (_, ch) = Canvas::measure(Face::Ui, 10.5 * k, 700, "Real");
        ms_h + 2.0 * k + 3.0 * k + ch + 4.0 * k
    } else {
        ms_h + 2.0 * k
    };
    let kpi_h = fps_h.max(fg_h);

    let mut total_h = pad + 2.0 * k + kpi_h;
    if opts.graph {
        total_h += 10.0 * k + 52.0 * k;
    }
    // 2-column metric grid (1% Low / 0.1% Low) + Hitches row
    let (_, lbl_h) = Canvas::measure(Face::Ui, 10.5 * k, 600, "1% Low");
    let (_, val_h) = Canvas::measure(Face::Mono, 13.5 * k, 600, "60 fps");
    let (_, kv_h) = Canvas::measure(Face::Mono, 12.0 * k, 600, "0");
    total_h += 10.0 * k + (lbl_h + 1.5 * k + val_h) + 7.0 * k + kv_h;

    if has_vram {
        let (_, v_hdr_h) = Canvas::measure(Face::Mono, 12.5 * k, 600, "8.0 / 11.0 GB");
        total_h += 10.0 * k + 1.0 + 8.0 * k + v_hdr_h;
        if let Some(vram) = &input.vram {
            total_h += 6.0 * k + (7.0 * k).max(4.0);
            if vram.over_target {
                let (_, wh) = Canvas::measure(Face::Ui, 10.5 * k, 600, "VRAM");
                total_h += 5.0 * k + wh + 4.0 * k;
            }
        }
    }
    total_h += pad;

    let w = (base_w * k).ceil().min(output.0.max(1) as f32) as u32;
    let h = total_h.ceil().min(output.1.max(1) as f32) as u32;
    let (wf, hf) = (w as f32, h as f32);
    let radius = 10.0 * k;

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let sa = stripe_alpha(opacity);
    if sa > 0.0 {
        c.fill_top_accent_bar(0.0, 0.0, wf, hf, radius, (2.5 * k).max(2.0), theme.accent, sa);
    }

    let mut y = pad + 2.0 * k;
    let used_kpi = draw_kpi_header(&mut c, pad, y, inner_w, k, opts, input, theme, strong_shadow);
    y += used_kpi;

    if opts.graph {
        y += 10.0 * k;
        let gh = 52.0 * k;
        c.draw_area_graph(pad, y, inner_w, gh, &input.times, theme.accent, O_HITCH, false);
        if let Some(&max_ms) = input.times.iter().max_by(|a, b| a.total_cmp(b)) {
            let cap = format!("{:.0} ms", max_ms.max(33.3).min(200.0));
            c.text(
                Face::Mono,
                pad + inner_w - 5.0 * k,
                y + 3.0 * k,
                9.5 * k,
                400,
                O_DIM,
                0.85,
                Align::Right,
                strong_shadow,
                &cap,
            );
        }
        y += gh;
    }

    // Compact 2-column metric grid: 1% Low | 0.1% Low, then Hitches
    y += 10.0 * k;
    let col_gap = 10.0 * k;
    let col_w = (inner_w - col_gap) * 0.5;
    let (low1_v, low1_s) = fmt_low(input.stats.lows.map(|l| l[0]));
    let (low01_v, low01_s) = fmt_low(input.stats.lows.map(|l| l[1]));
    let c1_h = draw_metric_cell(
        &mut c,
        pad,
        y,
        col_w,
        k,
        larp_core::i18n::text("perf.1pct_low"),
        &low1_v,
        &low1_s,
        O_WHITE,
        strong_shadow,
    );
    let c2_h = draw_metric_cell(
        &mut c,
        pad + col_w + col_gap,
        y,
        col_w,
        k,
        larp_core::i18n::text("perf.01pct_low"),
        &low01_v,
        &low01_s,
        O_WHITE,
        strong_shadow,
    );
    y += c1_h.max(c2_h) + 7.0 * k;

    let hitch_col = if input.stats.hitches > 0 { O_HITCH } else { O_DIM };
    y += draw_kv_row(
        &mut c,
        pad,
        y,
        inner_w,
        k,
        larp_core::i18n::text("perf.hitches"),
        &format!("{}", input.stats.hitches),
        hitch_col,
        strong_shadow,
    );

    if has_vram {
        y += 10.0 * k;
        draw_vram_section(&mut c, pad, y, inner_w, k, input, theme, false, strong_shadow);
    }

    c
}

/// Prepares the sorted pool breakdown rows matching `perf`'s exact accounting.
fn collect_pool_rows(vram: &VramInfo) -> (Vec<(String, u64, [u8; 3])>, Vec<(f32, [u8; 3])>, u64) {
    let mut parts: Vec<(String, u64, [u8; 3])> = vram
        .pools
        .iter()
        .map(|&(name, bytes, col)| (name.to_owned(), bytes, col))
        .collect();
    if vram.heaps_free > 0 {
        parts.push((
            larp_core::i18n::text("perf.heaps_free").to_owned(),
            vram.heaps_free,
            POOL_FREE,
        ));
    }
    parts.sort_by_key(|p| std::cmp::Reverse(p.1));
    let named = vram.named_total;
    let unnamed = vram.used.saturating_sub(named);
    let scale = vram.budget.max(vram.used).max(named).max(1);

    let stacked: Vec<(f32, [u8; 3])> = parts
        .iter()
        .map(|p| ((p.1 as f64 / scale as f64) as f32, p.2))
        .chain((unnamed > 0).then_some(((unnamed as f64 / scale as f64) as f32, POOL_UNNAMED)))
        .collect();

    if unnamed > 0 {
        let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
        parts.insert(
            at,
            (
                larp_core::i18n::text("perf.unnamed_vram").to_owned(),
                unnamed,
                POOL_UNNAMED,
            ),
        );
    }

    let small: u64 = parts
        .iter()
        .filter(|p| p.1 < POOL_ROW_MIN_BYTES)
        .map(|p| p.1)
        .sum();
    parts.retain(|p| p.1 >= POOL_ROW_MIN_BYTES);
    if small > 0 {
        parts.push((
            larp_core::i18n::text("perf.smaller_pools").to_owned(),
            small,
            POOL_OTHER,
        ));
    }
    if parts.len() > MAX_DEV_STRIP_POOLS {
        let extra: u64 = parts.drain(MAX_DEV_STRIP_POOLS - 1..).map(|p| p.1).sum();
        parts.push((
            larp_core::i18n::text("perf.smaller_pools").to_owned(),
            extra,
            POOL_OTHER,
        ));
    }
    (parts, stacked, scale)
}

/// Paints the `Dev` compact horizontal docked engineering strip (4 left-to-right bands).
pub(super) fn paint_dev(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    let mut k = ui_scale(output.1);
    let max_w = (output.0 as f32 * 0.94).max(360.0);
    let max_h = (output.1 as f32 * 0.30).max(96.0);

    let pad_x_base = 14.0;
    let pad_y_base = 10.0;
    let band_gap_base = 18.0;
    let b1_base = 200.0;
    let b2_base = if opts.graph { 290.0 } else { 220.0 };
    let b3_base = 360.0;
    let b4_base = 400.0;
    let base_w = 2.0 * pad_x_base + b1_base + b2_base + b3_base + b4_base + 3.0 * band_gap_base;
    if base_w * k > max_w {
        k = (max_w / base_w).clamp(0.45, 3.0);
    }

    let pools_data = input.vram.as_ref().map(collect_pool_rows);
    let fg_chip = if opts.fg {
        fg_chip_text(input.fg_each, input.fg_backend, false)
    } else {
        None
    };

    let compute_dims = |k: f32| -> (f32, f32, f32, f32, f32, f32, f32) {
        let pad_y = pad_y_base * k;

        // Band 1: FPS / Frame-ms / optional FG chip / optional GPU busy.
        let (_, fps_h) = Canvas::measure(Face::Mono, 28.0 * k, 700, "144");
        let (_, ms_h) = Canvas::measure(Face::Mono, 14.5 * k, 600, "16.7 ms");
        let mut b1_h = fps_h + 3.0 * k + ms_h;
        if fg_chip.is_some() {
            let (_, ch) = Canvas::measure(Face::Ui, 10.0 * k, 700, "Real");
            b1_h += 4.0 * k + ch + 4.0 * k;
        }
        if opts.vram && input.gpu_busy.is_some() {
            let (_, gh) = Canvas::measure(Face::Mono, 11.0 * k, 600, "99%");
            b1_h += 4.0 * k + gh;
        }

        // Band 2: Compact Area Graph + 1% / 0.1% Lows.
        let (_, lbl_h) = Canvas::measure(Face::Ui, 10.5 * k, 600, "1% Low");
        let (_, val_h) = Canvas::measure(Face::Mono, 13.5 * k, 600, "60 fps");
        let lows_h = lbl_h + 1.5 * k + val_h;
        let b2_h = if opts.graph {
            46.0 * k + 6.0 * k + lows_h
        } else {
            lows_h
        };

        // Band 3: 2-subcolumn engineering counters (up to 4 rows each).
        let (_, kv_h) = Canvas::measure(Face::Mono, 12.0 * k, 600, "60.0%");
        let b3_rows = 4usize;
        let b3_h = b3_rows as f32 * kv_h + (b3_rows - 1) as f32 * 3.5 * k;

        // Band 4: VRAM Budget + Stacked Bar + 2-column Top D3D12MA Pool Mini-Bars.
        let (_, hdr_h) = Canvas::measure(Face::Mono, 11.5 * k, 600, "8.0 / 11.0 GB");
        let stacked_h = (6.0 * k).max(4.0);
        let (_, pool_row_h) = Canvas::measure(Face::Mono, 10.5 * k, 600, "4.0 GB");
        let mini_bar_h = (3.0 * k).max(2.0);
        let pool_grid_rows = pools_data
            .as_ref()
            .map_or(1, |(rows, _, _)| rows.len().div_ceil(2).max(1));
        let b4_h = hdr_h
            + 4.0 * k
            + stacked_h
            + 6.0 * k
            + pool_grid_rows as f32 * (pool_row_h + 2.0 * k + mini_bar_h)
            + pool_grid_rows.saturating_sub(1) as f32 * 4.5 * k;

        let inner_h = b1_h.max(b2_h).max(b3_h).max(b4_h);
        let total_h = pad_y + 2.0 * k + inner_h + pad_y;
        (base_w * k, total_h, inner_h, b1_h, b2_h, b3_h, b4_h)
    };

    let (mut wf, mut hf, mut inner_h, mut b1_h, mut b2_h, mut b3_h, mut b4_h) = compute_dims(k);
    if hf > max_h {
        k *= (max_h / hf).clamp(0.45, 1.0);
        (wf, hf, inner_h, b1_h, b2_h, b3_h, b4_h) = compute_dims(k);
    }

    let w = wf.ceil().min(output.0.max(1) as f32) as u32;
    let h = hf.ceil().min(output.1.max(1) as f32) as u32;
    let (wf, hf) = (w as f32, h as f32);
    let pad_x = pad_x_base * k;
    let pad_y = pad_y_base * k;
    let band_gap = band_gap_base * k;
    let b1_w = b1_base * k;
    let b2_w = b2_base * k;
    let b3_w = b3_base * k;
    let b4_w = b4_base * k;
    let radius = 10.0 * k;
    let content_top = pad_y + 2.0 * k;

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let sa = stripe_alpha(opacity);
    if sa > 0.0 {
        c.fill_top_accent_bar(0.0, 0.0, wf, hf, radius, (2.5 * k).max(2.0), theme.accent, sa);
    }

    let x1 = pad_x;
    let x2 = x1 + b1_w + band_gap;
    let x3 = x2 + b2_w + band_gap;
    let x4 = x3 + b3_w + band_gap;

    // Subtle vertical dividers separating the 4 horizontal bands.
    let div_y = pad_y + 3.0 * k;
    let div_h = (hf - 2.0 * pad_y - 6.0 * k).max(1.0);
    for div_x in [
        x1 + b1_w + band_gap * 0.5,
        x2 + b2_w + band_gap * 0.5,
        x3 + b3_w + band_gap * 0.5,
    ] {
        c.fill_rect(div_x, div_y, 1.0, div_h, [255, 255, 255], 0.10);
    }

    // ==================== BAND 1: FPS / FRAME-MS / FG CHIP ====================
    let mut y1 = content_top + (inner_h - b1_h).max(0.0) * 0.5;
    let fps_str = input
        .title_fps
        .map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
    let ms_str = input
        .title_ms
        .map_or_else(|| "--.- ms".to_owned(), |v| format!("{v:.1} ms"));

    let fps_sz = 28.0 * k;
    let (_, fps_h) = Canvas::measure(Face::Mono, fps_sz, 700, &fps_str);
    let mut cx = x1;
    cx += c.text(
        Face::Mono,
        cx,
        y1,
        fps_sz,
        700,
        O_WHITE,
        1.0,
        Align::Left,
        strong_shadow,
        &fps_str,
    );
    if input.fg_each > 1
        && let Some(shown) = input.shown_fps
    {
        let shown_s = format!("({shown:.0})");
        let sz = 13.0 * k;
        let (_, sh) = Canvas::measure(Face::Mono, sz, 600, &shown_s);
        cx += 4.0 * k;
        cx += c.text(
            Face::Mono,
            cx,
            y1 + fps_h - sh - 3.5 * k,
            sz,
            600,
            O_FG,
            1.0,
            Align::Left,
            strong_shadow,
            &shown_s,
        );
    }
    let unit_sz = 10.5 * k;
    let (_, unit_h) = Canvas::measure(Face::Ui, unit_sz, 600, "FPS");
    c.text(
        Face::Ui,
        cx + 4.0 * k,
        y1 + fps_h - unit_h - 4.0 * k,
        unit_sz,
        600,
        O_LABEL,
        1.0,
        Align::Left,
        strong_shadow,
        "FPS",
    );
    y1 += fps_h + 3.0 * k;

    let ms_sz = 14.5 * k;
    let (_, ms_h) = Canvas::measure(Face::Mono, ms_sz, 600, &ms_str);
    c.text(
        Face::Mono,
        x1,
        y1,
        ms_sz,
        600,
        theme.accent,
        1.0,
        Align::Left,
        strong_shadow,
        &ms_str,
    );
    y1 += ms_h;

    if let Some(chip) = &fg_chip {
        let chip_sz = 10.0 * k;
        let (tw, th) = Canvas::measure(Face::Ui, chip_sz, 700, chip);
        let cw = (tw + 12.0 * k).min(b1_w);
        let ch = th + 4.0 * k;
        let chip_y = y1 + 4.0 * k;
        let cr = ch * 0.45;
        c.fill_rounded_rect(x1, chip_y, cw, ch, cr, O_FG, 0.18);
        c.stroke_rounded_rect(x1, chip_y, cw, ch, cr, 1.0, O_FG, 0.55);
        c.text(
            Face::Ui,
            x1 + 6.0 * k,
            chip_y + (ch - th) * 0.5,
            chip_sz,
            700,
            O_FG,
            1.0,
            Align::Left,
            strong_shadow,
            chip,
        );
        y1 = chip_y + ch;
    }

    if opts.vram
        && let Some(busy) = input.gpu_busy
    {
        y1 += 4.0 * k;
        let gpu_val = if let Some(copied) = input.copied_mb {
            format!("{busy:.0}% · {copied:.0} MB/f")
        } else {
            format!("{busy:.0}%")
        };
        let gl_sz = 10.5 * k;
        let gv_sz = 11.0 * k;
        let (lw, lh) = Canvas::measure(Face::Ui, gl_sz, 600, "GPU");
        let (_, vh) = Canvas::measure(Face::Mono, gv_sz, 600, &gpu_val);
        let gh = lh.max(vh);
        c.text(
            Face::Ui,
            x1,
            y1 + (gh - lh) * 0.5,
            gl_sz,
            600,
            O_LABEL,
            1.0,
            Align::Left,
            strong_shadow,
            "GPU",
        );
        c.text(
            Face::Mono,
            x1 + lw + 5.0 * k,
            y1 + (gh - vh) * 0.5,
            gv_sz,
            600,
            O_WHITE,
            1.0,
            Align::Left,
            strong_shadow,
            &gpu_val,
        );
    }

    // ==================== BAND 2: COMPACT AREA GRAPH + 1% / 0.1% LOWS ====================
    let mut y2 = content_top + (inner_h - b2_h).max(0.0) * 0.5;
    if opts.graph {
        let gh = 46.0 * k;
        c.draw_area_graph(x2, y2, b2_w, gh, &input.times, theme.accent, O_HITCH, false);
        if let Some(&max_ms) = input.times.iter().max_by(|a, b| a.total_cmp(b)) {
            let cap = format!("{:.0} ms", max_ms.max(33.3).min(200.0));
            c.text(
                Face::Mono,
                x2 + b2_w - 5.0 * k,
                y2 + 3.0 * k,
                9.5 * k,
                400,
                O_DIM,
                0.85,
                Align::Right,
                strong_shadow,
                &cap,
            );
        }
        y2 += gh + 6.0 * k;
    }

    let col_gap = 10.0 * k;
    let half_w = (b2_w - col_gap) * 0.5;
    let (low1_v, low1_s) = fmt_low(input.stats.lows.map(|l| l[0]));
    let (low01_v, low01_s) = fmt_low(input.stats.lows.map(|l| l[1]));
    draw_metric_cell(
        &mut c,
        x2,
        y2,
        half_w,
        k,
        larp_core::i18n::text("perf.1pct_low"),
        &low1_v,
        &low1_s,
        O_WHITE,
        strong_shadow,
    );
    draw_metric_cell(
        &mut c,
        x2 + half_w + col_gap,
        y2,
        half_w,
        k,
        larp_core::i18n::text("perf.01pct_low"),
        &low01_v,
        &low01_s,
        O_WHITE,
        strong_shadow,
    );

    // ==================== BAND 3: HITCHES / DROPPED / COMMIT / PIPELINES ====================
    let y3 = content_top + (inner_h - b3_h).max(0.0) * 0.5;
    let sub_gap = 14.0 * k;
    let sub_w = (b3_w - sub_gap) * 0.5;
    let row_gap = 3.5 * k;

    // Left sub-column: Hitches, Dropped, Longest, Target Held.
    let mut ly = y3;
    let hitch_col = if input.stats.hitches > 0 { O_HITCH } else { O_DIM };
    ly += draw_kv_row(
        &mut c,
        x3,
        ly,
        sub_w,
        k,
        larp_core::i18n::text("perf.hitches"),
        &format!("{}", input.stats.hitches),
        hitch_col,
        strong_shadow,
    ) + row_gap;

    let drop_col = if input.dropped > 0 { O_AMBER } else { O_DIM };
    ly += draw_kv_row(
        &mut c,
        x3,
        ly,
        sub_w,
        k,
        larp_core::i18n::text("perf.dropped"),
        &format!("{}", input.dropped),
        drop_col,
        strong_shadow,
    ) + row_gap;

    let longest_s = input
        .stats
        .lows
        .map_or_else(|| "--".to_owned(), |[_, _, longest]| fmt_rate_and_time(longest));
    ly += draw_kv_row(
        &mut c,
        x3,
        ly,
        sub_w,
        k,
        larp_core::i18n::text("perf.longest"),
        &longest_s,
        O_TEXT,
        strong_shadow,
    ) + row_gap;

    let held_s = match (input.stats.held_30_pct, input.stats.held_60_pct) {
        (Some(p30), Some(p60)) => format!("30:{p30:.0}% 60:{p60:.0}%"),
        _ => "--".to_owned(),
    };
    draw_kv_row(
        &mut c,
        x3,
        ly,
        sub_w,
        k,
        larp_core::i18n::text("perf.target_held"),
        &held_s,
        theme.accent,
        strong_shadow,
    );

    // Right sub-column: Commit, Pipelines, Shared VRAM, Compiling.
    let rx3 = x3 + sub_w + sub_gap;
    let mut ry = y3;
    ry += draw_kv_row(
        &mut c,
        rx3,
        ry,
        sub_w,
        k,
        "Commit",
        &format!("{:.1} GB", gb(input.commit_bytes)),
        O_WHITE,
        strong_shadow,
    ) + row_gap;

    let [made, loaded, making, waiting] = input.pipelines;
    ry += draw_kv_row(
        &mut c,
        rx3,
        ry,
        sub_w,
        k,
        larp_core::i18n::text("perf.pipelines"),
        &format!("{}", made + loaded),
        O_WHITE,
        strong_shadow,
    ) + row_gap;

    if let Some(vram) = &input.vram {
        let sh_col = if vram.shared_used > vram.shared_budget { O_AMBER } else { O_TEXT };
        ry += draw_kv_row(
            &mut c,
            rx3,
            ry,
            sub_w,
            k,
            larp_core::i18n::text("perf.shared"),
            &format!("{:.1}/{:.1} GB", gb(vram.shared_used), gb(vram.shared_budget)),
            sh_col,
            strong_shadow,
        ) + row_gap;
    }

    if waiting > 0 {
        let queued = waiting.saturating_sub(making);
        let detail = larp_core::i18n::format("perf.compiling_detail", &[&making, &queued]);
        draw_kv_row(
            &mut c,
            rx3,
            ry,
            sub_w,
            k,
            larp_core::i18n::text("perf.compiling"),
            &detail,
            O_AMBER,
            strong_shadow,
        );
    }

    // ==================== BAND 4: VRAM BUDGET + TOP D3D12MA POOL MINI-BARS ====================
    let mut y4 = content_top + (inner_h - b4_h).max(0.0) * 0.5;
    let hdr_lbl_sz = 10.5 * k;
    let hdr_val_sz = 11.5 * k;
    let (vram_lbl_w, hdr_lh) = Canvas::measure(Face::Ui, hdr_lbl_sz, 700, "VRAM");
    let (_, hdr_vh) = Canvas::measure(Face::Mono, hdr_val_sz, 600, "8.0 / 11.0 GB");
    let hdr_h = hdr_lh.max(hdr_vh);
    c.text(
        Face::Ui,
        x4,
        y4 + (hdr_h - hdr_lh) * 0.5,
        hdr_lbl_sz,
        700,
        theme.accent,
        1.0,
        Align::Left,
        strong_shadow,
        "VRAM",
    );
    if let Some(vram) = &input.vram {
        let vram_col = if vram.used > vram.budget {
            O_HITCH
        } else if vram.over_target {
            O_AMBER
        } else {
            O_WHITE
        };
        if vram.over_target {
            let warn_col = if vram.used > vram.budget { O_HITCH } else { O_AMBER };
            let badge_sz = 9.0 * k;
            let (bw, bh) = Canvas::measure(Face::Ui, badge_sz, 700, "OVER");
            let px = x4 + vram_lbl_w + 6.0 * k;
            let pw = bw + 8.0 * k;
            let ph = bh + 2.0 * k;
            let py = y4 + (hdr_h - ph) * 0.5;
            c.fill_rounded_rect(px, py, pw, ph, ph * 0.45, warn_col, 0.20);
            c.text(
                Face::Ui,
                px + 4.0 * k,
                py + (ph - bh) * 0.5,
                badge_sz,
                700,
                warn_col,
                1.0,
                Align::Left,
                strong_shadow,
                "OVER",
            );
        }
        let tot = format!("{:.1} / {:.1} GB", gb(vram.used), gb(vram.budget));
        c.text(
            Face::Mono,
            x4 + b4_w,
            y4 + (hdr_h - hdr_vh) * 0.5,
            hdr_val_sz,
            600,
            vram_col,
            1.0,
            Align::Right,
            strong_shadow,
            &tot,
        );
    }
    y4 += hdr_h + 4.0 * k;

    if let (Some(vram), Some((rows, stacked, scale))) = (&input.vram, &pools_data) {
        let stacked_h = (6.0 * k).max(4.0);
        let budget_mark = (vram.budget > 0 && vram.budget <= *scale)
            .then_some((vram.budget as f64 / *scale as f64) as f32);
        c.draw_stacked_bar(x4, y4, b4_w, stacked_h, stacked, budget_mark);
        y4 += stacked_h + 6.0 * k;

        let cell_gap = 12.0 * k;
        let cell_w = (b4_w - cell_gap) * 0.5;
        let name_sz = 10.5 * k;
        let val_sz = 10.5 * k;
        let bar_h = (3.0 * k).max(2.0);
        let dot_r = (2.5 * k).max(2.0);

        for row_pair in rows.chunks(2) {
            let mut row_step = 0.0f32;
            for (col_idx, (name, bytes, col)) in row_pair.iter().enumerate() {
                let cx = x4 + col_idx as f32 * (cell_w + cell_gap);
                let val = size_label(*bytes);
                let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, &val);
                let max_name_w = (cell_w - vw - dot_r * 2.0 - 10.0 * k).max(20.0 * k);
                let label = fit_text(Face::Ui, name_sz, 400, name, max_name_w);
                let (_, nh) = Canvas::measure(Face::Ui, name_sz, 400, &label);
                let text_h = nh.max(vh);

                c.fill_circle(cx + dot_r, y4 + text_h * 0.5, dot_r, *col, 0.96);
                let text_col = if *col == POOL_UNNAMED { O_LABEL } else { O_TEXT };
                c.text(
                    Face::Ui,
                    cx + dot_r * 2.0 + 4.0 * k,
                    y4 + (text_h - nh) * 0.5,
                    name_sz,
                    400,
                    text_col,
                    1.0,
                    Align::Left,
                    strong_shadow,
                    &label,
                );
                c.text(
                    Face::Mono,
                    cx + cell_w,
                    y4 + (text_h - vh) * 0.5,
                    val_sz,
                    600,
                    O_WHITE,
                    1.0,
                    Align::Right,
                    strong_shadow,
                    &val,
                );

                let frac = (*bytes as f64 / (*scale).max(1) as f64) as f32;
                c.draw_progress_bar(cx, y4 + text_h + 2.0 * k, cell_w, bar_h, frac, *col, None, false);
                row_step = row_step.max(text_h + 2.0 * k + bar_h);
            }
            y4 += row_step + 4.5 * k;
        }
    } else {
        c.text(
            Face::Ui,
            x4,
            y4 + 4.0 * k,
            11.0 * k,
            400,
            O_DIM,
            1.0,
            Align::Left,
            strong_shadow,
            "--",
        );
    }

    c
}
