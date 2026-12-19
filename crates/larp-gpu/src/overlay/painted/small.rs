//! Compact RGBA `F9` HUD modes:
//! - [`paint_minimal`]: sleek rounded obsidian glass pill with 3px left accent stripe.
//! - [`paint_bar`]: MangoHud / Steam-Deck style horizontal telemetry strip docked centered at top
//!   or bottom, width-aware so it never clips at 1080p, 1440p, 4K, or 21:9 ultrawide.

use super::super::panels;
use super::super::perf::{PanelInput, PanelOpts};
use super::canvas::{Align, Canvas, Face};
use super::paint::{
    O_FG, O_HITCH, O_LABEL, O_WHITE, dxgi_ratio_label, fg_chip_text, fg_output_text,
    glass_alpha, paint_glass_backdrop, stripe_alpha, ui_scale, vram_pressure,
    vram_pressure_badge, vram_pressure_color,
};

struct Token {
    text: String,
    face: Face,
    size: f32,
    weight: i32,
    color: [u8; 3],
    gap_before: f32,
}

/// Paints the `Minimal` obsidian glass pill:
/// bold colored `FPS`, optional FG output (`~120` / `P 118/s`), `XX.X ms`, optional `1% XX`.
pub(super) fn paint_minimal(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;
    let max_w = (output.0 as f32 * 0.94).max(160.0);

    let mut k = ui_scale(output.1);
    let build_tokens = |k: f32| -> Vec<Token> {
        let fps_str = input
            .title_fps
            .map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
        let ms_str = input
            .title_ms
            .map_or_else(|| "--.-".to_owned(), |v| format!("{v:.1}"));

        let mut tokens = vec![
            Token {
                text: fps_str,
                face: Face::Mono,
                size: 15.0 * k,
                weight: 700,
                color: theme.accent,
                gap_before: 0.0,
            },
            Token {
                text: "FPS".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 600,
                color: O_LABEL,
                gap_before: 3.5 * k,
            },
        ];
        if let Some(fg_out) = fg_output_text(opts, input) {
            tokens.push(Token {
                text: fg_out,
                face: Face::Mono,
                size: 12.0 * k,
                weight: 600,
                color: O_FG,
                gap_before: 6.0 * k,
            });
        }
        tokens.push(Token {
            text: ms_str,
            face: Face::Mono,
            size: 12.0 * k,
            weight: 600,
            color: O_WHITE,
            gap_before: 6.0 * k,
        });
        tokens.push(Token {
            text: "ms".into(),
            face: Face::Ui,
            size: 11.0 * k,
            weight: 400,
            color: O_LABEL,
            gap_before: 2.5 * k,
        });
        if opts.small_detail {
            let low1_str = input
                .stats
                .low_1_ms()
                .map_or_else(|| "--".to_owned(), |one| format!("{:.0}", 1000.0 / one.max(0.001)));
            tokens.push(Token {
                text: "1%".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 600,
                color: O_LABEL,
                gap_before: 6.0 * k,
            });
            tokens.push(Token {
                text: low1_str,
                face: Face::Mono,
                size: 12.0 * k,
                weight: 600,
                color: O_WHITE,
                gap_before: 3.5 * k,
            });
        }
        tokens
    };

    let measure_total = |tokens: &[Token], k: f32| -> (f32, Vec<(f32, f32)>) {
        let mut dims = Vec::with_capacity(tokens.len());
        let mut content_w = 0.0f32;
        for t in tokens {
            let d = Canvas::measure(t.face, t.size, t.weight, &t.text);
            content_w += t.gap_before + d.0;
            dims.push(d);
        }
        let pad_l = 10.0 * k;
        let pad_r = 7.0 * k;
        (pad_l + content_w + pad_r, dims)
    };

    let mut tokens = build_tokens(k);
    let (mut total_w, mut dims) = measure_total(&tokens, k);
    if total_w > max_w {
        k *= (max_w / total_w).clamp(0.45, 1.0);
        tokens = build_tokens(k);
        (total_w, dims) = measure_total(&tokens, k);
    }

    let w = total_w.ceil().min(output.0.max(1) as f32) as u32;
    let h = (26.0 * k).ceil().max(18.0) as u32;
    let wf = w as f32;
    let hf = h as f32;
    let radius = (7.0 * k).min(hf * 0.45);

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let stripe_a = stripe_alpha(opacity);
    if stripe_a > 0.0 {
        c.fill_left_accent_stripe(0.0, 0.0, wf, hf, radius, (3.0 * k).max(2.5), theme.accent, stripe_a);
    }

    let mut x = 10.0 * k;
    for (t, &(_tw, th)) in tokens.iter().zip(&dims) {
        x += t.gap_before;
        let y = (hf - th) * 0.5;
        x += c.text(t.face, x, y, t.size, t.weight, t.color, 1.0, Align::Left, strong_shadow, &t.text);
    }
    c
}

enum BarItem {
    Dot,
    Tokens(Vec<Token>),
    Sparkline { width: f32 },
    Badge { text: String, bg: [u8; 3], fg: [u8; 3] },
}

/// Paints the `Bar` MangoHud / Steam-Deck horizontal strip, width-aware across 1080p / 1440p /
/// 4K / 21:9 ultrawide so it never clips.
pub(super) fn paint_bar(opts: PanelOpts, input: &PanelInput, output: (u32, u32)) -> Canvas {
    let theme = panels::colour();
    let opacity = panels::opacity();
    let strong_shadow = glass_alpha(opacity) <= 0.0;
    let max_w = (output.0 as f32 * 0.92).max(260.0);

    let build_items = |k: f32, spark_w: f32| -> Vec<Vec<BarItem>> {
        let fps_str = input
            .title_fps
            .map_or_else(|| "--".to_owned(), |v| format!("{v:.0}"));
        let ms_str = input
            .title_ms
            .map_or_else(|| "--.-".to_owned(), |v| format!("{v:.1}"));
        let low1_str = input
            .stats
            .low_1_ms()
            .map_or_else(|| "--".to_owned(), |one| format!("{:.0}", 1000.0 / one.max(0.001)));

        let mut sections: Vec<Vec<BarItem>> = Vec::new();

        // Section 1: [Accent Dot] FPS FPS [~120 | P 118/s]
        let mut fps_tokens = vec![
            Token {
                text: fps_str,
                face: Face::Mono,
                size: 14.0 * k,
                weight: 700,
                color: theme.accent,
                gap_before: 0.0,
            },
            Token {
                text: "FPS".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 600,
                color: O_LABEL,
                gap_before: 3.5 * k,
            },
        ];
        if let Some(fg_out) = fg_output_text(opts, input) {
            fps_tokens.push(Token {
                text: fg_out,
                face: Face::Mono,
                size: 12.0 * k,
                weight: 600,
                color: O_FG,
                gap_before: 5.0 * k,
            });
        }
        sections.push(vec![BarItem::Dot, BarItem::Tokens(fps_tokens)]);

        // Section 2: 1% XX
        sections.push(vec![BarItem::Tokens(vec![
            Token {
                text: "1%".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 600,
                color: O_LABEL,
                gap_before: 0.0,
            },
            Token {
                text: low1_str,
                face: Face::Mono,
                size: 12.0 * k,
                weight: 600,
                color: O_WHITE,
                gap_before: 3.5 * k,
            },
        ])]);

        // Section 3: XX.X ms
        sections.push(vec![BarItem::Tokens(vec![
            Token {
                text: ms_str,
                face: Face::Mono,
                size: 12.0 * k,
                weight: 600,
                color: O_WHITE,
                gap_before: 0.0,
            },
            Token {
                text: "ms".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 400,
                color: O_LABEL,
                gap_before: 3.0 * k,
            },
        ])]);

        // Section 4: Compact sparkline (gated by panel_graph)
        if opts.graph && spark_w > 0.0 {
            sections.push(vec![BarItem::Sparkline { width: spark_w * k }]);
        }

        // Section 5: Queue busy XX% (gated by panel_vram; omitted when unknown)
        if opts.vram
            && let Some(busy) = input.gpu_busy
        {
            sections.push(vec![BarItem::Tokens(vec![
                Token {
                    text: larp_core::i18n::text("perf.queue_busy").into(),
                    face: Face::Ui,
                    size: 11.0 * k,
                    weight: 600,
                    color: O_LABEL,
                    gap_before: 0.0,
                },
                Token {
                    text: format!("{busy:.0}%"),
                    face: Face::Mono,
                    size: 12.0 * k,
                    weight: 600,
                    color: O_WHITE,
                    gap_before: 4.0 * k,
                },
            ])]);
        }

        // Section 6: DXGI X.X/Y.Y GiB [inline pressure badge] (gated by panel_vram)
        if opts.vram
            && let Some(vram) = &input.vram
        {
            let pressure = vram_pressure(Some(vram));
            let mut vram_section = vec![BarItem::Tokens(vec![
                Token {
                    text: "DXGI".into(),
                    face: Face::Ui,
                    size: 11.0 * k,
                    weight: 600,
                    color: O_LABEL,
                    gap_before: 0.0,
                },
                Token {
                    text: dxgi_ratio_label(vram.used, vram.budget),
                    face: Face::Mono,
                    size: 12.0 * k,
                    weight: 600,
                    color: vram_pressure_color(pressure),
                    gap_before: 4.0 * k,
                },
            ])];
            if let Some((badge_text, badge_col)) = vram_pressure_badge(pressure) {
                vram_section.push(BarItem::Badge {
                    text: badge_text.into(),
                    bg: badge_col,
                    fg: badge_col,
                });
            }
            sections.push(vram_section);
        }

        // Section 7: FG generator badge (gated by panel_fg)
        if let Some(fg_text) = fg_chip_text(opts, input.fg_each, input.fg_backend) {
            sections.push(vec![BarItem::Badge {
                text: fg_text,
                bg: O_FG,
                fg: O_FG,
            }]);
        }

        sections
    };

    let measure_sections = |sections: &[Vec<BarItem>], k: f32| -> f32 {
        let pad_x = 8.0 * k;
        let sep_gap = 6.0 * k;
        let mut total = pad_x * 2.0;
        for (si, sec) in sections.iter().enumerate() {
            if si > 0 {
                total += sep_gap * 2.0 + 1.0;
            }
            for (ii, item) in sec.iter().enumerate() {
                if ii > 0 {
                    total += 5.0 * k;
                }
                match item {
                    BarItem::Dot => total += 7.0 * k,
                    BarItem::Tokens(toks) => {
                        for t in toks {
                            total += t.gap_before + Canvas::measure(t.face, t.size, t.weight, &t.text).0;
                        }
                    }
                    BarItem::Sparkline { width } => total += *width,
                    BarItem::Badge { text, .. } => {
                        let tw = Canvas::measure(Face::Ui, 10.5 * k, 700, text).0;
                        total += tw + 10.0 * k;
                    }
                }
            }
        }
        total
    };

    // Progressive width-aware fitting: drop sparkline first if tight, then scale down.
    let mut k = ui_scale(output.1);
    let mut spark_w = 56.0f32;
    let mut sections = build_items(k, spark_w);
    let mut total_w = measure_sections(&sections, k);

    if total_w > max_w && opts.graph {
        spark_w = 0.0;
        sections = build_items(k, spark_w);
        total_w = measure_sections(&sections, k);
    }
    if total_w > max_w {
        k *= (max_w / total_w).clamp(0.45, 1.0);
        sections = build_items(k, spark_w);
        total_w = measure_sections(&sections, k);
    }

    let w = total_w.ceil().min(output.0.max(1) as f32) as u32;
    let h = (28.0 * k).ceil().max(20.0) as u32;
    let wf = w as f32;
    let hf = h as f32;
    let radius = (7.5 * k).min(hf * 0.48);

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, theme, opacity);
    let sa = stripe_alpha(opacity);
    if sa > 0.0 {
        c.fill_top_accent_bar(0.0, 0.0, wf, hf, radius, (1.5 * k).max(1.0), theme.accent, sa * 0.72);
    }

    let sep_gap = 6.0 * k;
    let mut x = 8.0 * k;
    let hitch_thresh = input.stats.hitch_threshold_ms.map(|t| t as f32);
    for (si, sec) in sections.iter().enumerate() {
        if si > 0 {
            x += sep_gap;
            let div_h = hf * 0.50;
            c.fill_rect(x, (hf - div_h) * 0.5, 1.0, div_h, [255, 255, 255], 0.14);
            x += 1.0 + sep_gap;
        }
        for (ii, item) in sec.iter().enumerate() {
            if ii > 0 {
                x += 5.0 * k;
            }
            match item {
                BarItem::Dot => {
                    let r = (3.0 * k).max(2.0);
                    c.fill_circle(x + r, hf * 0.5, r, theme.accent, 0.96);
                    x += 7.0 * k;
                }
                BarItem::Tokens(toks) => {
                    for t in toks {
                        x += t.gap_before;
                        let (_, th) = Canvas::measure(t.face, t.size, t.weight, &t.text);
                        let y = (hf - th) * 0.5;
                        x += c.text(
                            t.face,
                            x,
                            y,
                            t.size,
                            t.weight,
                            t.color,
                            1.0,
                            Align::Left,
                            strong_shadow,
                            &t.text,
                        );
                    }
                }
                BarItem::Sparkline { width } => {
                    let sh = (16.0 * k).min(hf - 8.0 * k).max(10.0);
                    let sy = (hf - sh) * 0.5;
                    c.draw_area_graph(x, sy, *width, sh, &input.times, hitch_thresh, theme.accent, O_HITCH, true);
                    x += *width;
                }
                BarItem::Badge { text, bg, fg } => {
                    let font_sz = 10.5 * k;
                    let (tw, th) = Canvas::measure(Face::Ui, font_sz, 700, text);
                    let bw = tw + 10.0 * k;
                    let bh = (th + 4.0 * k).min(hf - 6.0 * k).max(th + 2.0);
                    let by = (hf - bh) * 0.5;
                    let br = bh * 0.45;
                    c.fill_rounded_rect(x, by, bw, bh, br, *bg, 0.20);
                    c.stroke_rounded_rect(x, by, bw, bh, br, 1.0, *bg, 0.55);
                    c.text(
                        Face::Ui,
                        x + 5.0 * k,
                        by + (bh - th) * 0.5,
                        font_sz,
                        700,
                        *fg,
                        1.0,
                        Align::Left,
                        strong_shadow,
                        text,
                    );
                    x += bw;
                }
            }
        }
    }

    c
}

/// Paints the live benchmark HUD pill in obsidian/cobalt restraint:
/// `BENCH  3/6 coast  ·  SAMPLING 62%  ·  61.4 FPS`
pub(super) fn paint_bench_pill(
    snap: &super::super::bench::BenchHudSnapshot,
    output: (u32, u32),
) -> Canvas {
    use super::super::bench::{
        BenchHudPhase, format_fps_label, format_phase_label, format_zone_label,
    };
    use super::paint::O_AMBER;

    // Fixed obsidian/cobalt restraint matching the project theme regardless of vendor auto-tint.
    let cobalt_theme = panels::Theme {
        key: panels::COLOURS[0].0,
        background: panels::COLOURS[0].1,
        accent: panels::ACCENTS[0].1,
    };
    let phase_color = match snap.phase {
        BenchHudPhase::WaitFadeIn | BenchHudPhase::Settle | BenchHudPhase::Warmup => O_AMBER,
        BenchHudPhase::Sampling => cobalt_theme.accent,
        BenchHudPhase::Done => O_FG,
    };
    let zone_text = format_zone_label(snap);
    let phase_text = format_phase_label(snap);
    let fps_text = format_fps_label(snap.running_fps);
    let max_w = (output.0 as f32 * 0.92).max(200.0);

    let mut k = ui_scale(output.1);
    let build_tokens = |k: f32| -> Vec<Token> {
        vec![
            Token {
                text: "BENCH".into(),
                face: Face::Ui,
                size: 11.0 * k,
                weight: 700,
                color: cobalt_theme.accent,
                gap_before: 0.0,
            },
            Token {
                text: zone_text.clone(),
                face: Face::Ui,
                size: 12.0 * k,
                weight: 600,
                color: O_WHITE,
                gap_before: 9.0 * k,
            },
            Token {
                text: "\u{00b7}".into(),
                face: Face::Ui,
                size: 12.0 * k,
                weight: 700,
                color: O_LABEL,
                gap_before: 8.0 * k,
            },
            Token {
                text: phase_text.clone(),
                face: Face::Mono,
                size: 11.5 * k,
                weight: 700,
                color: phase_color,
                gap_before: 8.0 * k,
            },
            Token {
                text: "\u{00b7}".into(),
                face: Face::Ui,
                size: 12.0 * k,
                weight: 700,
                color: O_LABEL,
                gap_before: 8.0 * k,
            },
            Token {
                text: fps_text.clone(),
                face: Face::Mono,
                size: 13.0 * k,
                weight: 700,
                color: O_WHITE,
                gap_before: 8.0 * k,
            },
            Token {
                text: "FPS".into(),
                face: Face::Ui,
                size: 10.5 * k,
                weight: 600,
                color: O_LABEL,
                gap_before: 3.5 * k,
            },
        ]
    };

    let measure_total = |tokens: &[Token], k: f32| -> (f32, Vec<(f32, f32)>) {
        let mut dims = Vec::with_capacity(tokens.len());
        let mut content_w = 0.0f32;
        for t in tokens {
            let d = Canvas::measure(t.face, t.size, t.weight, &t.text);
            content_w += t.gap_before + d.0;
            dims.push(d);
        }
        (12.0 * k + content_w + 11.0 * k, dims)
    };

    let mut tokens = build_tokens(k);
    let (mut total_w, mut dims) = measure_total(&tokens, k);
    if total_w > max_w {
        k *= (max_w / total_w).clamp(0.45, 1.0);
        tokens = build_tokens(k);
        (total_w, dims) = measure_total(&tokens, k);
    }

    let w = total_w.ceil().min(output.0.max(1) as f32) as u32;
    let h = (28.0 * k).ceil().max(20.0) as u32;
    let wf = w as f32;
    let hf = h as f32;
    let radius = (8.0 * k).min(hf * 0.45);

    let mut c = Canvas::new(w, h);
    paint_glass_backdrop(&mut c, wf, hf, radius, cobalt_theme, 0.88);
    c.fill_left_accent_stripe(0.0, 0.0, wf, hf, radius, (3.0 * k).max(2.5), phase_color, 0.94);

    let mut x = 12.0 * k;
    for (t, &(_tw, th)) in tokens.iter().zip(&dims) {
        x += t.gap_before;
        let y = (hf - th) * 0.5;
        x += c.text(t.face, x, y, t.size, t.weight, t.color, 1.0, Align::Left, false, &t.text);
    }
    c
}
