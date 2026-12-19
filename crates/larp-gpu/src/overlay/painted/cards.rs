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
    O_DIM, O_FG, O_HITCH, O_LABEL, O_MS, O_TEXT, O_WHITE, commit_label, draw_fg_pill,
    draw_graph_scale_pill, dxgi_ratio_label, fg_chip_text, fg_dev_output_text, fg_output_text,
    fit_text, glass_alpha, paint_glass_backdrop, size_label, stripe_alpha, ui_scale,
    vram_bar_color, vram_pressure, vram_pressure_badge, vram_pressure_color,
};
use crate::hostmem::Pool;

const POOL_FREE: [u8; 3] = [112, 132, 162];
const POOL_OTHER: [u8; 3] = [136, 140, 150];
const POOL_UNNAMED: [u8; 3] = [84, 92, 110];
const POOL_ROW_MIN_BYTES: u64 = 64 << 20;
const MAX_DEV_STRIP_POOLS: usize = 6;

pub(super) fn pool_hud_name(pool: Pool) -> &'static str {
    let (key, fallback) = match pool {
        Pool::Streamed => ("perf.pool.streamed", "Streamed tex"),
        Pool::Textures => ("perf.pool.textures", "Tex + targets"),
        Pool::Copies => ("perf.pool.copies", "Mirrored"),
        Pool::FedHeap => ("perf.pool.fed_heap", "Game heap"),
        Pool::Geometry => ("perf.pool.geometry", "Geometry buffers"),
        Pool::RayTracing => ("perf.pool.ray_tracing", "RT data + scratch"),
        Pool::Bind => ("perf.pool.bind", "Temp/bind"),
        Pool::FrameGen => ("perf.pool.frame_gen", "FG textures"),
        Pool::Sharpen => ("perf.pool.sharpen", "Sharpen copy"),
        Pool::Upload => ("perf.pool.upload", "Upload staging"),
        Pool::ReadBack => ("perf.pool.read_back", "Readback"),
        Pool::Diagnostics => ("perf.pool.diagnostics", "Timing + capture"),
        Pool::AliasPool => ("perf.pool.alias_pool", "Aliased"),
    };
    larp_core::i18n::lookup(key).unwrap_or(fallback)
}

fn fmt_fps_from_ms(ms: Option<f32>) -> String {
    match ms {
        Some(v) if v > 0.0 => format!("{:.0}", 1000.0 / v.max(0.001)),
        _ => "--".into(),
    }
}

fn fmt_ms(ms: Option<f32>) -> String {
    match ms {
        Some(v) if v > 0.0 => {
            if v < 99.95 {
                format!("{v:.1} ms")
            } else {
                format!("{v:.0} ms")
            }
        }
        _ => "--".into(),
    }
}

fn graph_cap_label(samples: &[f32]) -> Option<String> {
    let max_ms = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .max_by(f32::total_cmp)?;
    if max_ms > 200.0 {
        Some("\u{2264}200 ms \u{25B2}".to_owned())
    } else {
        let cap = max_ms.max(33.3).min(200.0);
        Some(format!("\u{2264}{cap:.0} ms"))
    }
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
    let lbl_sz = 11.0 * k;
    let val_sz = 11.5 * k;
    let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, value);
    let max_lbl_w = (w - vw - 6.0 * k).max(20.0 * k);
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

/// Draws a compact inline pill badge and returns its width.
#[allow(clippy::too_many_arguments)]
fn draw_inline_badge(
    c: &mut Canvas,
    x: f32,
    y_center: f32,
    k: f32,
    text: &str,
    color: [u8; 3],
    strong_shadow: bool,
) -> f32 {
    let sz = 10.0 * k;
    let (tw, th) = Canvas::measure(Face::Ui, sz, 700, text);
    let bw = tw + 10.0 * k;
    let bh = th + 3.0 * k;
    let by = y_center - bh * 0.5;
    let br = bh * 0.45;
    c.fill_rounded_rect(x, by, bw, bh, br, color, 0.18);
    c.stroke_rounded_rect(x, by, bw, bh, br, 1.0, color, 0.55);
    c.text(
        Face::Ui,
        x + 5.0 * k,
        by + (bh - th) * 0.5,
        sz,
        700,
        color,
        1.0,
        Align::Left,
        strong_shadow,
        text,
    );
    bw
}

/// Paints the `Standard` (formerly `Normal`) compact corner telemetry card:
/// 288k wide × max 126k tall, 272×28 plot, `1% / 0.1% / Hitches N/Ws`, `Queue busy` + inline pressure,
/// and `DXGI X/Y GiB` + 4px usage rail alongside. Hidden rows and their gaps collapse.
pub(super) fn paint_normal(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    let mut k = ui_scale(output.1);
    let max_w = (output.0 as f32 * 0.94).max(240.0);
    let base_w = 288.0;
    if base_w * k > max_w {
        k = (max_w / base_w).clamp(0.45, 3.0);
    }

    let pad_x = 8.0 * k;
    let pad_y = 6.0 * k;
    let row_gap = 3.0 * k;
    let inner_w = base_w * k - 2.0 * pad_x;

    let pressure = if opts.vram {
        vram_pressure(input.vram.as_ref())
    } else {
        super::paint::VramPressure::Unavailable
    };
    let pressure_badge = vram_pressure_badge(pressure);
    let fg_badge = fg_chip_text(opts, input.fg_each, input.fg_backend);
    let fg_out = fg_output_text(opts, input);

    let show_busy_row = opts.vram && (input.gpu_busy.is_some() || pressure_badge.is_some());
    let show_dxgi_row = opts.vram && input.vram.is_some();

    let row1_h = 22.0 * k;
    let row2_h = if opts.graph { 38.0 * k } else { 0.0 };
    let row3_h = 18.0 * k;
    let row4_h = if show_busy_row { 16.0 * k } else { 0.0 };
    let row5_h = if show_dxgi_row { 16.0 * k } else { 0.0 };

    let mut total_h = pad_y + 2.0 * k + row1_h;
    if opts.graph {
        total_h += row_gap + row2_h;
    }
    total_h += row_gap + row3_h;
    if show_busy_row {
        total_h += row_gap + row4_h;
    }
    if show_dxgi_row {
        total_h += row_gap + row5_h;
    }
    total_h += pad_y;

    let w = (base_w * k).ceil().min(output.0.max(1) as f32) as u32;
    let h = total_h.ceil().min(output.1.max(1) as f32) as u32;
    let (wf, hf) = (w as f32, h as f32);
    let radius = 8.0 * k;

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let sa = stripe_alpha(opacity);
    if sa > 0.0 {
        c.fill_top_accent_bar(0.0, 0.0, wf, hf, radius, (2.0 * k).max(1.5), theme.accent, sa);
    }

    let mut y = pad_y + 2.0 * k;

    // Row 1: 60 FPS  ~120  16.7 ms  [XeFG ×2]
    {
        let fps_str = input
            .title_fps
            .map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
        let ms_str = input
            .title_ms
            .map_or_else(|| "--.- ms".to_owned(), |v| format!("{v:.1} ms"));

        let mut cx = pad_x;
        let fps_sz = 18.0 * k;
        let (_, fh) = Canvas::measure(Face::Mono, fps_sz, 700, &fps_str);
        cx += c.text(
            Face::Mono,
            cx,
            y + (row1_h - fh) * 0.5,
            fps_sz,
            700,
            O_WHITE,
            1.0,
            Align::Left,
            strong_shadow,
            &fps_str,
        );
        let unit_sz = 11.0 * k;
        let (_, uh) = Canvas::measure(Face::Ui, unit_sz, 600, "FPS");
        cx += 3.5 * k;
        cx += c.text(
            Face::Ui,
            cx,
            y + (row1_h - uh) * 0.5 + 1.0 * k,
            unit_sz,
            600,
            O_LABEL,
            1.0,
            Align::Left,
            strong_shadow,
            "FPS",
        );

        let val_sz = 13.0 * k;
        if let Some(out_s) = &fg_out {
            cx += 6.0 * k;
            cx += draw_fg_pill(&mut c, cx, y + row1_h * 0.5, 11.0 * k, k, out_s, strong_shadow);
        }

        let (_, mh) = Canvas::measure(Face::Mono, val_sz, 600, &ms_str);
        cx += 6.0 * k;
        c.text(
            Face::Mono,
            cx,
            y + (row1_h - mh) * 0.5,
            val_sz,
            600,
            O_MS,
            1.0,
            Align::Left,
            strong_shadow,
            &ms_str,
        );

        if let Some(chip) = &fg_badge {
            let sz = 10.0 * k;
            let (tw, _) = Canvas::measure(Face::Ui, sz, 700, chip);
            let bw = tw + 10.0 * k;
            let bx = (pad_x + inner_w - bw).max(pad_x);
            draw_inline_badge(&mut c, bx, y + row1_h * 0.5, k, chip, O_FG, strong_shadow);
        }
        y += row1_h;
    }

    // Row 2: 272×28 plot
    if opts.graph {
        y += row_gap;
        let hitch_thresh = input.stats.hitch_threshold_ms.map(|t| t as f32);
        c.draw_area_graph(
            pad_x,
            y,
            inner_w,
            row2_h,
            &input.times,
            hitch_thresh,
            theme.accent,
            O_HITCH,
            false,
        );
        if let Some(cap) = graph_cap_label(&input.times) {
            draw_graph_scale_pill(&mut c, pad_x + inner_w - 3.0 * k, y + 2.0 * k, k, 9.0 * k, &cap, strong_shadow);
        }
        y += row2_h;
    }

    // Row 3: 1% 48   0.1% 35   Hitches 2/60s
    {
        y += row_gap;
        let lbl_sz = 11.0 * k;
        let val_sz = 12.0 * k;
        let low1 = fmt_fps_from_ms(input.stats.low_1_ms());
        let low01 = fmt_fps_from_ms(input.stats.low_01_ms());
        let win_s = input.stats.window_seconds();
        let hitch_val = if win_s > 0 {
            format!("{}/{}s", input.stats.hitches, win_s)
        } else {
            "--".to_owned()
        };
        let hitch_col = if input.stats.hitches > 0 { O_HITCH } else { O_DIM };

        let mut cx = pad_x;
        let lbl_1 = larp_core::i18n::text("perf.1pct_low");
        let lbl_01 = larp_core::i18n::text("perf.01pct_low");
        let (_, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, lbl_1);
        let (_, vh) = Canvas::measure(Face::Mono, val_sz, 600, &low1);

        cx += c.text(Face::Ui, cx, y + (row3_h - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, lbl_1);
        cx += 3.0 * k;
        cx += c.text(Face::Mono, cx, y + (row3_h - vh) * 0.5, val_sz, 600, O_WHITE, 1.0, Align::Left, strong_shadow, &low1);

        cx += 10.0 * k;
        cx += c.text(Face::Ui, cx, y + (row3_h - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, lbl_01);
        cx += 3.0 * k;
        c.text(Face::Mono, cx, y + (row3_h - vh) * 0.5, val_sz, 600, O_WHITE, 1.0, Align::Left, strong_shadow, &low01);

        let (hvw, hvh) = Canvas::measure(Face::Mono, val_sz, 600, &hitch_val);
        c.text(
            Face::Mono,
            pad_x + inner_w,
            y + (row3_h - hvh) * 0.5,
            val_sz,
            600,
            hitch_col,
            1.0,
            Align::Right,
            strong_shadow,
            &hitch_val,
        );
        let h_lbl = fit_text(Face::Ui, lbl_sz, 600, larp_core::i18n::text("perf.hitches"), 72.0 * k);
        let (hlw, hlh) = Canvas::measure(Face::Ui, lbl_sz, 600, &h_lbl);
        c.text(
            Face::Ui,
            pad_x + inner_w - hvw - 4.0 * k - hlw,
            y + (row3_h - hlh) * 0.5,
            lbl_sz,
            600,
            O_LABEL,
            1.0,
            Align::Left,
            strong_shadow,
            &h_lbl,
        );
        y += row3_h;
    }

    // Row 4: Queue busy 84% + inline pressure text (collapsed when absent)
    if show_busy_row {
        y += row_gap;
        let lbl_sz = 11.0 * k;
        let val_sz = 12.0 * k;
        if let Some(busy) = input.gpu_busy {
            let busy_lbl = fit_text(Face::Ui, lbl_sz, 600, larp_core::i18n::text("perf.queue_busy"), 120.0 * k);
            let (lw, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, &busy_lbl);
            let busy_val = format!("{busy:.0}%");
            let (_, vh) = Canvas::measure(Face::Mono, val_sz, 600, &busy_val);
            c.text(Face::Ui, pad_x, y + (row4_h - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, &busy_lbl);
            c.text(
                Face::Mono,
                pad_x + lw + 5.0 * k,
                y + (row4_h - vh) * 0.5,
                val_sz,
                600,
                O_WHITE,
                1.0,
                Align::Left,
                strong_shadow,
                &busy_val,
            );
        }
        if let Some((badge_text, badge_col)) = pressure_badge {
            let sz = 10.0 * k;
            let (tw, _) = Canvas::measure(Face::Ui, sz, 700, badge_text);
            let bw = tw + 10.0 * k;
            let bx = (pad_x + inner_w - bw).max(pad_x);
            draw_inline_badge(&mut c, bx, y + row4_h * 0.5, k, badge_text, badge_col, strong_shadow);
        }
        y += row4_h;
    }

    // Row 5: VRAM X/Y GiB + semantic 4px usage rail alongside
    if show_dxgi_row && let Some(vram) = &input.vram {
        y += row_gap;
        let lbl_sz = 11.0 * k;
        let val_sz = 12.0 * k;
        let vram_lbl = larp_core::i18n::text("perf.local_budget");
        let (lw, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, vram_lbl);
        let ratio_s = dxgi_ratio_label(vram.used, vram.budget);
        let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, &ratio_s);
        let vram_col = vram_pressure_color(pressure);

        c.text(Face::Ui, pad_x, y + (row5_h - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, vram_lbl);
        let val_x = pad_x + lw + 4.0 * k;
        c.text(Face::Mono, val_x, y + (row5_h - vh) * 0.5, val_sz, 600, vram_col, 1.0, Align::Left, strong_shadow, &ratio_s);

        let rail_x = val_x + vw + 8.0 * k;
        let rail_w = (pad_x + inner_w - rail_x).max(0.0);
        if rail_w >= 24.0 * k && vram.budget > 0 {
            let scale_bytes = vram.budget.max(vram.used).max(1);
            let frac = (vram.used as f64 / scale_bytes as f64) as f32;
            let target_mark = (vram.target > 0 && vram.target < scale_bytes)
                .then_some((vram.target as f64 / scale_bytes as f64) as f32);
            let bar_col = vram_bar_color(pressure);
            let bar_h = (4.0 * k).max(4.0);
            c.draw_progress_bar(rail_x, y + (row5_h - bar_h) * 0.5, rail_w, bar_h, frac, bar_col, target_mark, false);
        }
    }

    c
}

/// Prepares the grouped pool breakdown rows and stacked bar segments from ONE unified list.
/// Only purpose pools fold into `Other pools ({0})`; `Heap slack` and `DXGI gap` stay independent.
/// Zero categories are omitted and their slots reclaimed.
pub(super) fn collect_pool_rows(vram: &VramInfo) -> (Vec<(String, u64, [u8; 3])>, Vec<(f32, [u8; 3])>, u64, u64) {
    let mut purpose: Vec<(Pool, u64, [u8; 3])> = vram
        .pools
        .iter()
        .copied()
        .filter(|&(_, bytes, _)| bytes > 0)
        .collect();
    purpose.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| (a.0 as usize).cmp(&(b.0 as usize))));

    let gap = vram.used.saturating_sub(vram.named_total);
    let tracked_excess = vram.named_total.saturating_sub(vram.used);
    let indep_count = usize::from(vram.heaps_free > 0) + usize::from(gap > 0);
    let max_purpose_slots = MAX_DEV_STRIP_POOLS.saturating_sub(indep_count).max(1);

    let mut large: Vec<(Pool, u64, [u8; 3])> = Vec::new();
    let mut other_bytes = 0u64;
    let mut other_count = 0usize;
    for item in purpose {
        if item.1 >= POOL_ROW_MIN_BYTES {
            large.push(item);
        } else {
            other_bytes += item.1;
            other_count += 1;
        }
    }

    if large.len() + usize::from(other_count > 0) > max_purpose_slots {
        let keep = max_purpose_slots.saturating_sub(1);
        for item in large.drain(keep..) {
            other_bytes += item.1;
            other_count += 1;
        }
    }

    // Build ONE grouped list for both labels and stacked bar.
    let mut rows: Vec<(String, u64, [u8; 3])> = large
        .into_iter()
        .map(|(pool, bytes, col)| (pool_hud_name(pool).to_owned(), bytes, col))
        .collect();

    if other_count > 0 && other_bytes > 0 {
        rows.push((
            larp_core::i18n::format("perf.other_pools", &[&other_count]),
            other_bytes,
            POOL_OTHER,
        ));
    }
    if vram.heaps_free > 0 {
        rows.push((
            larp_core::i18n::text("perf.heaps_free").to_owned(),
            vram.heaps_free,
            POOL_FREE,
        ));
    }
    if gap > 0 {
        rows.push((
            larp_core::i18n::text("perf.unnamed_vram").to_owned(),
            gap,
            POOL_UNNAMED,
        ));
    }

    let scale = vram.budget.max(vram.used).max(vram.named_total).max(1);
    let stacked: Vec<(f32, [u8; 3])> = rows
        .iter()
        .map(|(_, bytes, col)| ((*bytes as f64 / scale as f64) as f32, *col))
        .collect();

    (rows, stacked, scale, tracked_excess)
}

/// Paints the `Dev` compact 3-column strip:
/// 960k × 104k (244 pacing / 306 engineering / 374 memory), reflowing memory below on narrow
/// screens before shrinking; when `panel_vram` is off (or VRAM query unavailable), drops the
/// memory column and its gap (576k wide).
pub(super) fn paint_dev(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;

    let mut k = ui_scale(output.1);
    let max_w = (output.0 as f32 * 0.94).max(360.0);
    let max_h = (output.1 as f32 * 0.30).max(96.0);

    let pools_data = if opts.vram {
        input.vram.as_ref().map(collect_pool_rows)
    } else {
        None
    };
    let has_mem_col = opts.vram && input.vram.is_some();

    let pad_x_base = 8.0;
    let pad_y_base = 6.0;
    let col_gap_base = 10.0;
    let c1_base = 252.0;
    let c2_base = 312.0;
    let c3_base = 374.0;

    let wide_base_w = if has_mem_col {
        2.0 * pad_x_base + c1_base + col_gap_base + c2_base + col_gap_base + c3_base // 974
    } else {
        2.0 * pad_x_base + c1_base + col_gap_base + c2_base // 590
    };
    let reflow_base_w = 2.0 * pad_x_base + c1_base + col_gap_base + c2_base; // 590

    let reflow_mem = has_mem_col && wide_base_w * k > max_w;
    let active_base_w = if reflow_mem { reflow_base_w } else { wide_base_w };
    if active_base_w * k > max_w {
        k = (max_w / active_base_w).clamp(0.45, 3.0);
    }

    let fg_dev_out = fg_dev_output_text(opts, input);
    let show_c1_line2 = fg_dev_out.is_some() || (opts.vram && input.gpu_busy.is_some());

    let compute_height = |k: f32| -> (f32, f32, f32, f32) {
        let pad_y = pad_y_base * k;
        let c1_h = 20.0 * k
            + if show_c1_line2 { 18.0 * k } else { 0.0 }
            + if opts.graph { 36.0 * k + 3.0 * k } else { 0.0 }
            + 16.0 * k
            + 16.0 * k;
        // 4 symmetric rows of 19k (16k + 3k gap) + 1px divider & 6k pad + 17k footer row = 99k
        let c2_h = 4.0 * (19.0 * k) + 6.0 * k + 17.0 * k;
        // 18 + 16 + 4 + 6 + 4 + 3*15.5 = ~94.5k
        let mem_rows = pools_data
            .as_ref()
            .map_or(1, |(rows, _, _, _)| rows.len().div_ceil(2).max(1));
        let c3_h = if has_mem_col {
            18.0 * k + 16.0 * k + 4.0 * k + (6.0 * k).max(4.0) + 4.0 * k + mem_rows as f32 * (15.5 * k)
        } else {
            0.0
        };
        let top_h = c1_h.max(c2_h);
        let body_h = if reflow_mem {
            top_h + 8.0 * k + c3_h
        } else {
            top_h.max(c3_h)
        };
        (pad_y + 2.0 * k + body_h + pad_y, c1_h, c2_h, c3_h)
    };

    let (mut hf, mut c1_h, mut c2_h, mut c3_h) = compute_height(k);
    if hf > max_h {
        k *= (max_h / hf).clamp(0.45, 1.0);
        (hf, c1_h, c2_h, c3_h) = compute_height(k);
    }

    let w = (active_base_w * k).ceil().min(output.0.max(1) as f32) as u32;
    let h = hf.ceil().min(output.1.max(1) as f32) as u32;
    let (wf, hf) = (w as f32, h as f32);
    let pad_x = pad_x_base * k;
    let pad_y = pad_y_base * k;
    let col_gap = col_gap_base * k;
    let c1_w = c1_base * k;
    let c2_w = c2_base * k;
    let c3_w = if reflow_mem { c1_w + col_gap + c2_w } else { c3_base * k };
    let radius = 8.0 * k;
    let content_top = pad_y + 2.0 * k;

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let sa = stripe_alpha(opacity);
    if sa > 0.0 {
        c.fill_top_accent_bar(0.0, 0.0, wf, hf, radius, (2.0 * k).max(1.5), theme.accent, sa);
    }

    let x1 = pad_x;
    let x2 = x1 + c1_w + col_gap;
    let top_h = c1_h.max(c2_h).max(if reflow_mem { 0.0 } else { c3_h });

    // Vertical divider(s)
    let div_h = (top_h - 4.0 * k).max(1.0);
    c.fill_rect(x1 + c1_w + col_gap * 0.5, content_top + 2.0 * k, 1.0, div_h, [225, 226, 237], 0.10);
    if has_mem_col && !reflow_mem {
        c.fill_rect(x2 + c2_w + col_gap * 0.5, content_top + 2.0 * k, 1.0, div_h, [225, 226, 237], 0.10);
    }

    // ==================== COLUMN 1 (252k): PACING ====================
    {
        let mut y1 = content_top;
        // Line 1 (20k): #FFFFFF bold FPS left-aligned | #B4C5FF ms right-aligned
        let fps_str = input.title_fps.map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
        let ms_str = input.title_ms.map_or_else(|| "--.- ms".to_owned(), |v| format!("{v:.1} ms"));
        let mut cx = x1;
        let fps_sz = 16.0 * k;
        let (_, fh) = Canvas::measure(Face::Mono, fps_sz, 700, &fps_str);
        cx += c.text(Face::Mono, cx, y1 + (20.0 * k - fh) * 0.5, fps_sz, 700, O_WHITE, 1.0, Align::Left, strong_shadow, &fps_str);
        let unit_sz = 10.5 * k;
        let (_, uh) = Canvas::measure(Face::Ui, unit_sz, 600, "FPS");
        cx += 3.0 * k;
        c.text(Face::Ui, cx, y1 + (20.0 * k - uh) * 0.5 + 1.0 * k, unit_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, "FPS");
        let (_, mh) = Canvas::measure(Face::Mono, 12.0 * k, 600, &ms_str);
        c.text(Face::Mono, x1 + c1_w, y1 + (20.0 * k - mh) * 0.5, 12.0 * k, 600, O_MS, 1.0, Align::Right, strong_shadow, &ms_str);
        y1 += 20.0 * k;

        // Line 2 (18k): GPU busy left-aligned | cobalt FG pill right-aligned (zero dead space)
        if show_c1_line2 {
            if opts.vram && let Some(busy) = input.gpu_busy {
                let b_lbl = fit_text(Face::Ui, 10.5 * k, 600, larp_core::i18n::text("perf.queue_busy"), 82.0 * k);
                let (lw, lh) = Canvas::measure(Face::Ui, 10.5 * k, 600, &b_lbl);
                let b_val = format!("{busy:.0}%");
                let (_, vh) = Canvas::measure(Face::Mono, 11.5 * k, 600, &b_val);
                let mut bx = x1;
                bx += c.text(Face::Ui, bx, y1 + (18.0 * k - lh) * 0.5, 10.5 * k, 600, O_LABEL, 1.0, Align::Left, strong_shadow, &b_lbl);
                let _ = lw;
                c.text(Face::Mono, bx + 4.0 * k, y1 + (18.0 * k - vh) * 0.5, 11.5 * k, 600, O_WHITE, 1.0, Align::Left, strong_shadow, &b_val);
            }
            if let Some(fg_s) = &fg_dev_out {
                let sz = 10.5 * k;
                let pw = super::paint::fg_pill_width(sz, k, fg_s);
                let px = (x1 + c1_w - pw).max(x1);
                draw_fg_pill(&mut c, px, y1 + 9.0 * k, sz, k, fg_s, strong_shadow);
            }
            y1 += 18.0 * k;
        }

        // Plot (36k)
        if opts.graph {
            let gh = 36.0 * k;
            let hitch_thresh = input.stats.hitch_threshold_ms.map(|t| t as f32);
            c.draw_area_graph(x1, y1, c1_w, gh, &input.times, hitch_thresh, theme.accent, O_HITCH, false);
            if let Some(cap) = graph_cap_label(&input.times) {
                draw_graph_scale_pill(&mut c, x1 + c1_w - 3.0 * k, y1 + 2.0 * k, k, 8.5 * k, &cap, strong_shadow);
            }
            y1 += gh + 3.0 * k;
        }

        // Lows (16k): 1%L XX  |  0.1%L XX
        {
            let lbl_sz = 11.0 * k;
            let val_sz = 12.0 * k;
            let lbl_1 = larp_core::i18n::text("perf.1pct_low");
            let lbl_01 = larp_core::i18n::text("perf.01pct_low");
            let low1 = fmt_fps_from_ms(input.stats.low_1_ms());
            let low01 = fmt_fps_from_ms(input.stats.low_01_ms());
            let (_, lh) = Canvas::measure(Face::Ui, lbl_sz, 600, lbl_1);
            let (_, vh) = Canvas::measure(Face::Mono, val_sz, 600, &low1);
            let mut lx = x1;
            lx += c.text(Face::Ui, lx, y1 + (16.0 * k - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, lbl_1);
            lx += 4.0 * k;
            c.text(Face::Mono, lx, y1 + (16.0 * k - vh) * 0.5, val_sz, 600, O_WHITE, 1.0, Align::Left, strong_shadow, &low1);

            let rx = x1 + c1_w * 0.5;
            let mut cx2 = rx;
            cx2 += c.text(Face::Ui, cx2, y1 + (16.0 * k - lh) * 0.5, lbl_sz, 600, O_LABEL, 1.0, Align::Left, strong_shadow, lbl_01);
            cx2 += 4.0 * k;
            c.text(Face::Mono, cx2, y1 + (16.0 * k - vh) * 0.5, val_sz, 600, O_WHITE, 1.0, Align::Left, strong_shadow, &low01);
            y1 += 16.0 * k;
        }

        // Stutters (16k)
        let win_s = input.stats.window_seconds();
        let hitch_val = if win_s > 0 {
            format!("{}/{}s", input.stats.hitches, win_s)
        } else {
            "--".to_owned()
        };
        let hitch_col = if input.stats.hitches > 0 { O_HITCH } else { O_DIM };
        draw_kv_row(&mut c, x1, y1, c1_w, k, larp_core::i18n::text("perf.hitches"), &hitch_val, hitch_col, strong_shadow);
    }

    // ==================== COLUMN 2 (312k): SYMMETRIC 2-COL GRID ====================
    {
        let mut y2 = content_top;
        let row_step = 19.0 * k; // 16k + 3k gap
        let sub_gap = 12.0 * k;
        let sub_w = (c2_w - sub_gap) * 0.5;
        let rx2 = x2 + sub_w + sub_gap;

        // Row 1: Max frame | Skip draws
        let worst_s = fmt_ms(input.stats.worst_ms());
        draw_kv_row(&mut c, x2, y2, sub_w, k, larp_core::i18n::text("perf.longest"), &worst_s, O_TEXT, strong_shadow);
        let drop_col = if input.dropped > 0 { O_HITCH } else { O_DIM };
        draw_kv_row(&mut c, rx2, y2, sub_w, k, larp_core::i18n::text("perf.dropped"), &format!("{}", input.dropped), drop_col, strong_shadow);
        y2 += row_step;

        // Row 2: ≥30 FPS | ≥60 FPS
        let p30_s = input.stats.held_30_pct.map_or_else(|| "--".to_owned(), |p| format!("{p:.0}%"));
        let p60_s = input.stats.held_60_pct.map_or_else(|| "--".to_owned(), |p| format!("{p:.0}%"));
        let p30_col = if input.stats.held_30_pct.is_some_and(|p| p > 0.0) { O_TEXT } else { O_DIM };
        let p60_col = if input.stats.held_60_pct.is_some_and(|p| p > 0.0) { O_MS } else { O_DIM };
        draw_kv_row(&mut c, x2, y2, sub_w, k, larp_core::i18n::text("perf.pace_30"), &p30_s, p30_col, strong_shadow);
        draw_kv_row(&mut c, rx2, y2, sub_w, k, larp_core::i18n::text("perf.pace_60"), &p60_s, p60_col, strong_shadow);
        y2 += row_step;

        // Row 3: RAM commit | GPU copy
        draw_kv_row(
            &mut c,
            x2,
            y2,
            sub_w,
            k,
            larp_core::i18n::text("perf.process_commit"),
            &commit_label(input.commit_bytes),
            if input.commit_bytes > 0 { O_WHITE } else { O_DIM },
            strong_shadow,
        );
        let copy_s = if opts.vram {
            input
                .copied_mb
                .map_or_else(|| "--".to_owned(), |mb| format!("{mb:.1} MB/f"))
        } else {
            "--".to_owned()
        };
        let copy_col = if opts.vram && input.copied_mb.is_some_and(|mb| mb > 0.0) { O_TEXT } else { O_DIM };
        draw_kv_row(&mut c, rx2, y2, sub_w, k, larp_core::i18n::text("perf.copy_per_frame"), &copy_s, copy_col, strong_shadow);
        y2 += row_step;

        // Row 4: Shaders | Compiling
        let [made, loaded, making, waiting] = input.pipelines;
        draw_kv_row(&mut c, x2, y2, sub_w, k, larp_core::i18n::text("perf.pipelines"), &format!("{}", made + loaded), O_WHITE, strong_shadow);
        let queued = waiting.saturating_sub(making);
        let comp_s = larp_core::i18n::format("perf.compiling_detail", &[&making, &queued]);
        let comp_col = if waiting > 0 { super::paint::O_AMBER } else { O_DIM };
        draw_kv_row(&mut c, rx2, y2, sub_w, k, larp_core::i18n::text("perf.compiling"), &comp_s, comp_col, strong_shadow);
        y2 += row_step;

        // Row 5: Shared RAM full-width footer beneath 1px rgba(225,226,237,0.08) divider rule
        if opts.vram {
            c.fill_rect(x2, y2 + 1.0 * k, c2_w, 1.0, [225, 226, 237], 0.08);
            y2 += 6.0 * k;
            if let Some(vram) = &input.vram {
                let sh_col = if vram.shared_budget > 0 && vram.shared_used > vram.shared_budget {
                    super::paint::O_AMBER
                } else {
                    O_TEXT
                };
                draw_kv_row(
                    &mut c,
                    x2,
                    y2,
                    c2_w,
                    k,
                    larp_core::i18n::text("perf.shared"),
                    &dxgi_ratio_label(vram.shared_used, vram.shared_budget),
                    sh_col,
                    strong_shadow,
                );
            } else {
                draw_kv_row(&mut c, x2, y2, c2_w, k, larp_core::i18n::text("perf.shared"), "--", O_DIM, strong_shadow);
            }
        }
    }

    // ==================== COLUMN 3 (374k): MEMORY (when panel_vram on & query valid) ====================
    if has_mem_col
        && let (Some(vram), Some((rows, stacked, scale, tracked_excess))) = (&input.vram, &pools_data)
    {
        let x3 = if reflow_mem { x1 } else { x2 + c2_w + col_gap };
        let mut y3 = if reflow_mem {
            c.fill_rect(x1, content_top + c1_h.max(c2_h) + 3.5 * k, c3_w, 1.0, [225, 226, 237], 0.10);
            content_top + c1_h.max(c2_h) + 8.0 * k
        } else {
            content_top
        };

        let pressure = vram_pressure(Some(vram));
        let vram_col = vram_pressure_color(pressure);

        // Line 1 (18k): VRAM + pressure badge + ratio
        let vram_lbl = larp_core::i18n::text("perf.local_budget");
        let (dlw, dlh) = Canvas::measure(Face::Ui, 10.5 * k, 700, vram_lbl);
        c.text(Face::Ui, x3, y3 + (18.0 * k - dlh) * 0.5, 10.5 * k, 700, O_MS, 1.0, Align::Left, strong_shadow, vram_lbl);
        if let Some((badge_text, badge_col)) = vram_pressure_badge(pressure) {
            draw_inline_badge(&mut c, x3 + dlw + 6.0 * k, y3 + 9.0 * k, k, badge_text, badge_col, strong_shadow);
        }
        let ratio_s = dxgi_ratio_label(vram.used, vram.budget);
        let (_, dvh) = Canvas::measure(Face::Mono, 11.5 * k, 600, &ratio_s);
        c.text(Face::Mono, x3 + c3_w, y3 + (18.0 * k - dvh) * 0.5, 11.5 * k, 600, vram_col, 1.0, Align::Right, strong_shadow, &ratio_s);
        y3 += 18.0 * k;

        // Line 2 (16k): Target + optional Tracked +Δ
        let target_s = if vram.target > 0 {
            format!("{} {}", larp_core::i18n::text("perf.target"), size_label(vram.target))
        } else {
            format!("{} --", larp_core::i18n::text("perf.target"))
        };
        let (_, tlh) = Canvas::measure(Face::Ui, 10.5 * k, 400, &target_s);
        c.text(Face::Ui, x3, y3 + (16.0 * k - tlh) * 0.5, 10.5 * k, 400, O_LABEL, 1.0, Align::Left, strong_shadow, &target_s);
        if *tracked_excess > 0 {
            let ex_s = larp_core::i18n::format("perf.tracked_excess", &[&size_label(*tracked_excess)]);
            let (_, exh) = Canvas::measure(Face::Mono, 10.5 * k, 600, &ex_s);
            c.text(Face::Mono, x3 + c3_w, y3 + (16.0 * k - exh) * 0.5, 10.5 * k, 600, O_LABEL, 1.0, Align::Right, strong_shadow, &ex_s);
        }
        y3 += 16.0 * k + 4.0 * k;

        // Stacked bar (6k tall, 4k gap) with 2px white Target tick mark & budget tick mark
        let stacked_h = (6.0 * k).max(4.0);
        let target_mark = (vram.target > 0 && vram.target < *scale)
            .then_some((vram.target as f64 / *scale as f64) as f32);
        let budget_mark = (vram.budget > 0 && vram.budget < *scale)
            .then_some((vram.budget as f64 / *scale as f64) as f32);
        c.draw_stacked_bar(x3, y3, c3_w, stacked_h, stacked, target_mark, budget_mark);
        y3 += stacked_h + 4.0 * k;

        // 3 lines × 2 cells
        let cell_gap = 8.0 * k;
        let cell_w = (c3_w - cell_gap) * 0.5;
        let name_sz = 10.5 * k;
        let val_sz = 10.5 * k;
        let dot_r = (2.5 * k).max(2.0);
        let row_h = 15.5 * k;

        for row_pair in rows.chunks(2) {
            for (col_idx, (name, bytes, col)) in row_pair.iter().enumerate() {
                let cx = x3 + col_idx as f32 * (cell_w + cell_gap);
                let val = size_label(*bytes);
                let (vw, vh) = Canvas::measure(Face::Mono, val_sz, 600, &val);
                let max_name_w = (cell_w - vw - dot_r * 2.0 - 8.0 * k).max(18.0 * k);
                let label = fit_text(Face::Ui, name_sz, 400, name, max_name_w);
                let (_, nh) = Canvas::measure(Face::Ui, name_sz, 400, &label);

                c.fill_circle(cx + dot_r, y3 + row_h * 0.5, dot_r, *col, 0.96);
                let text_col = if *col == POOL_UNNAMED { O_LABEL } else { O_TEXT };
                c.text(Face::Ui, cx + dot_r * 2.0 + 4.0 * k, y3 + (row_h - nh) * 0.5, name_sz, 400, text_col, 1.0, Align::Left, strong_shadow, &label);
                c.text(Face::Mono, cx + cell_w, y3 + (row_h - vh) * 0.5, val_sz, 600, O_WHITE, 1.0, Align::Right, strong_shadow, &val);
            }
            y3 += row_h;
        }
    }

    let _ = c3_h;
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostmem::POOLS;

    fn mk_vram(pools: Vec<(Pool, u64, [u8; 3])>, heaps_free: u64, used: u64, named_total: u64, budget: u64) -> VramInfo {
        VramInfo {
            used,
            target: budget,
            budget,
            over_target: false,
            shared_used: 0,
            shared_budget: 0,
            pools,
            heaps_free,
            named_total,
        }
    }

    #[test]
    fn collect_pool_rows_conserves_purposes_and_keeps_slack_and_gap_independent() {
        // Audit §2 example: six 100 MiB purposes + 40 MiB slack + 20 MiB gap ->
        // 3 named + Other pools (3) 300 MiB + Heap slack 40 MiB + DXGI gap 20 MiB.
        let m = 1u64 << 20;
        let pools = vec![
            (Pool::Streamed, 100 * m, [1, 1, 1]),
            (Pool::Textures, 100 * m, [2, 2, 2]),
            (Pool::Copies, 100 * m, [3, 3, 3]),
            (Pool::FedHeap, 100 * m, [4, 4, 4]),
            (Pool::Geometry, 100 * m, [5, 5, 5]),
            (Pool::RayTracing, 100 * m, [6, 6, 6]),
        ];
        let named_total = 640 * m;
        let used = 660 * m; // +20 MiB DXGI gap
        let vram = mk_vram(pools, 40 * m, used, named_total, 1000 * m);
        let (rows, stacked, _scale, excess) = collect_pool_rows(&vram);

        assert_eq!(excess, 0);
        assert_eq!(rows.len(), 6);
        assert_eq!(stacked.len(), rows.len());
        // Tie-break by Pool order: Streamed, Textures, Copies kept first.
        assert_eq!(rows[0].0, pool_hud_name(Pool::Streamed));
        assert_eq!(rows[1].0, pool_hud_name(Pool::Textures));
        assert_eq!(rows[2].0, pool_hud_name(Pool::Copies));
        assert_eq!(rows[3].1, 300 * m);
        assert!(rows[3].0.contains("(3)"), "got {}", rows[3].0);
        assert_eq!(rows[4].1, 40 * m);
        assert_eq!(rows[4].2, POOL_FREE);
        assert_eq!(rows[5].1, 20 * m);
        assert_eq!(rows[5].2, POOL_UNNAMED);

        // Exact byte conservation and color parity between rows and stacked bar.
        let total_bytes: u64 = rows.iter().map(|r| r.1).sum();
        assert_eq!(total_bytes, used);
        for (r, s) in rows.iter().zip(&stacked) {
            assert_eq!(r.2, s.1);
        }
    }

    #[test]
    fn collect_pool_rows_handles_empty_all_13_64mib_boundary_and_tracked_excess() {
        let m = 1u64 << 20;
        // Empty account with zero used.
        let empty = mk_vram(Vec::new(), 0, 0, 0, 0);
        let (rows, stacked, _scale, excess) = collect_pool_rows(&empty);
        assert!(rows.is_empty());
        assert!(stacked.is_empty());
        assert_eq!(excess, 0);

        // All 13 pools with 64 MiB +/- 1 byte and tracked_excess > 0.
        let mut all13 = Vec::new();
        for (i, &p) in POOLS.iter().enumerate() {
            let bytes = if i < 2 { 64 * m } else { 64 * m - 1 };
            all13.push((p, bytes, [i as u8 + 10, 100, 150]));
        }
        let named_total: u64 = all13.iter().map(|p| p.1).sum();
        let used = named_total - 10 * m; // Negative reconciliation -> Tracked +10 MiB, gap = 0.
        let vram = mk_vram(all13, 0, used, named_total, 2000 * m);
        let (rows, stacked, _, excess) = collect_pool_rows(&vram);
        assert_eq!(excess, 10 * m);
        assert_eq!(rows.len(), 3); // 2 >= 64 MiB + Other pools (11)
        assert_eq!(stacked.len(), 3);
        assert!(rows[2].0.contains("(11)"), "got {}", rows[2].0);
        let sum: u64 = rows.iter().map(|r| r.1).sum();
        assert_eq!(sum, named_total);
    }
}
