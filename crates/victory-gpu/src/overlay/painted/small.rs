//! Paints both VIctory-MA Telemetry cards (`!mode_medium` Compact card with
//! live FPS sparkline, and `mode_medium` Full Studio Telemetry card with
//! 4 stacked 2-minute area-filled sparklines).
//!
//! Palette: Obsidian Charcoal + Victory Green (`#9BF06A`) + Vice Coral (`#FF5D4D`)
//! with crisp MA-style pixel numerals. Always displays Frame-Gen presented FPS
//! as the large hero number and real/base FPS small right beside it.

use super::super::panels::{self, Part};
use super::canvas::{Align, Canvas, Face};
use super::paint::{
    O_AMBER, O_BACKDROP, O_BORDER_SOFT, O_CORAL, O_DIVIDER, O_GRAPH_BG, O_GRAPH_GRID, O_GREEN,
    O_GREEN_BG, O_LABEL, O_MUTED, O_PISTACHIO, O_SURFACE, O_SURFACE_ALT, O_WELL, O_WHITE,
    Snapshot, blend_rgb, mix_rgb,
};

const REF_H: f32 = 941.0;
const HISTORY: usize = 190;

pub(super) fn scale(height: u32) -> f32 {
    (height as f32 / REF_H).max(0.5)
}

fn px(v: f32, k: f32) -> u32 {
    (v * k).round() as u32
}

/// Blends the hero/accent color smoothly from Vice Coral (dip) through
/// Victory Green (steady) to bright MA Pistachio (rising).
fn fps_trend_color(trend: f32) -> [u8; 3] {
    if trend < 0.0 {
        mix_rgb(O_GREEN, O_CORAL, (-trend).clamp(0.0, 1.0))
    } else {
        mix_rgb(O_GREEN, O_PISTACHIO, (trend * 0.78).clamp(0.0, 1.0))
    }
}

fn quantize_mix(a: [u8; 3], b: [u8; 3], t: f32, steps: u32) -> [u8; 3] {
    let s = steps.max(1) as f32;
    let q = (t.clamp(0.0, 1.0) * s).round() / s;
    mix_rgb(a, b, q)
}

fn draw_chrome(c: &mut Canvas, bar_h: u32, stripe_color: Option<[u8; 3]>) {
    if c.w == 0 || c.h == 0 {
        return;
    }
    // Crisp pixel grid unit matching the card's dot-matrix hero numerals and chamfered pills.
    let u = (1.8 * c.k).round().max(2.0) as u32;
    let top_h = bar_h.max(u).min(c.h);
    let left_top = stripe_color.unwrap_or(O_GREEN);
    let bot_l = mix_rgb(O_SURFACE, left_top, 0.65);
    let bot_r = mix_rgb(O_SURFACE, O_CORAL, 0.65);
    let gap = 1u32;
    let top_pitch = top_h.max(3);
    let top_lit = top_pitch.saturating_sub(gap).max(2);
    let side_pitch = (u * 2).max(4);
    let side_lit = side_pitch.saturating_sub(gap).max(2);

    // Solid O_WELL backing behind pixel brick seams keeps the border legible over bright game scenes.
    let left_w = match stripe_color {
        Some(_) => (3.2 * c.k).round().max(u as f32) as u32,
        None => u,
    }
    .min(c.w);
    let rx0 = c.w.saturating_sub(u);
    let by0 = c.h.saturating_sub(u);

    if c.w > u * 2 && c.h > u * 2 {
        c.fill_rect(u, 0, c.w - u, top_h, O_WELL, 1.0);
        c.fill_rect(0, u, left_w, c.h - u, O_WELL, 1.0);
        c.fill_rect(rx0, u, c.w, c.h - u, O_WELL, 1.0);
        c.fill_rect(u, by0, c.w - u, c.h, O_WELL, 1.0);

        // Top signature pixel bar: quantized Victory Green -> Vice Coral bricks.
        let top_end = c.w - u;
        let top_span = top_end.saturating_sub(u).max(1);
        let mut x = u;
        while x < top_end {
            let x1 = if top_end - x < top_pitch + 2 { top_end } else { (x + top_lit).min(top_end) };
            let t = (x - u) as f32 / (top_span.saturating_sub(top_lit).max(1) as f32);
            let col = quantize_mix(O_GREEN, O_CORAL, t, 10);
            c.fill_rect(x, 0, x1, top_h, col, 1.0);
            if x1 == top_end {
                break;
            }
            x += top_pitch;
        }

        // Left pixel edge: Victory Green / live trend color stepping down into bot_l.
        let side_y1 = c.h - u;
        let side_span = side_y1.saturating_sub(u).max(1);
        let mut y = u;
        while y < side_y1 {
            let y1 = if side_y1 - y < side_pitch + 2 { side_y1 } else { (y + side_lit).min(side_y1) };
            let t = (y - u) as f32 / (side_span.saturating_sub(side_lit).max(1) as f32);
            let col = quantize_mix(left_top, bot_l, t, 6);
            c.fill_rect(0, y, left_w, y1, col, 1.0);
            if y1 == side_y1 {
                break;
            }
            y += side_pitch;
        }

        // Right pixel edge: Vice Coral stepping down into bot_r.
        let mut y = u;
        while y < side_y1 {
            let y1 = if side_y1 - y < side_pitch + 2 { side_y1 } else { (y + side_lit).min(side_y1) };
            let t = (y - u) as f32 / (side_span.saturating_sub(side_lit).max(1) as f32);
            let col = quantize_mix(O_CORAL, bot_r, t, 6);
            c.fill_rect(rx0, y, c.w, y1, col, 1.0);
            if y1 == side_y1 {
                break;
            }
            y += side_pitch;
        }

        // Bottom pixel edge: bot_l -> bot_r bricks matching the top bar cadence.
        let mut x = u;
        while x < top_end {
            let x1 = if top_end - x < top_pitch + 2 { top_end } else { (x + top_lit).min(top_end) };
            let t = (x - u) as f32 / (top_span.saturating_sub(top_lit).max(1) as f32);
            let col = quantize_mix(bot_l, bot_r, t, 10);
            c.fill_rect(x, by0, x1, c.h, col, 1.0);
            if x1 == top_end {
                break;
            }
            x += top_pitch;
        }
    }

    // Cut out all 4 outer corner squares for a crisp notched pixel-art frame.
    c.clear_rect(0, 0, u, u);
    c.clear_rect(rx0, 0, c.w, u);
    c.clear_rect(0, by0, u, c.h);
    c.clear_rect(rx0, by0, c.w, c.h);
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkline(
    c: &mut Canvas,
    gx0: u32,
    gy: u32,
    gx1: u32,
    gh: u32,
    border: u32,
    accent: [u8; 3],
    label: &str,
    samples: &[f32],
    k: f32,
) {
    if gx1 <= gx0 + border * 2 || gh <= border * 2 {
        return;
    }
    c.fill_rect(gx0, gy, gx1, gy + gh, O_GRAPH_BG, 1.0);
    let mid_y = gy + gh / 2;
    c.fill_rect(
        gx0 + border,
        mid_y,
        gx1.saturating_sub(border),
        (mid_y + 1).min(gy + gh - border),
        O_GRAPH_GRID,
        1.0,
    );

    let fill_col = blend_rgb(O_GRAPH_BG, accent, 46, 100);
    let gw = gx1.saturating_sub(gx0).saturating_sub(border * 2);
    let inner_h = gh.saturating_sub(border * 2).max(1);
    let cap_h = (2.0 * k).round().max(1.0) as u32;
    if !samples.is_empty() && gw > 0 {
        let cols = gw.min(HISTORY as u32);
        let n = samples.len();
        for dx in 0..cols {
            let back = (cols - 1 - dx) as usize;
            if let Some(&val) = n.checked_sub(1 + back).and_then(|idx| samples.get(idx)) {
                let bh = (val.clamp(0.0, 1.0) * inner_h as f32).round() as u32;
                if bh > 0 {
                    let x = gx1 - border - cols + dx;
                    let bot = gy + gh - border;
                    let top = bot.saturating_sub(bh);
                    c.fill_rect(x, top, x + 1, bot, fill_col, 1.0);
                    c.fill_rect(x, top, x + 1, (top + cap_h).min(bot), accent, 1.0);
                }
            }
        }
    }
    c.stroke_rect(gx0, gy, gx1, gy + gh, border, O_BORDER_SOFT, 1.0);

    let f_lbl = 9.0 * k;
    let (tw, th) = c.measure_face(Face::Mono, f_lbl, 700, label);
    let badge_stripe = (2.0 * k).round().max(1.0) as u32;
    let pad_l = (4.0 * k).round().max(2.0) as u32;
    let pad_r = (5.0 * k).round().max(3.0) as u32;
    let lbl_w = (badge_stripe + pad_l + tw.ceil() as u32 + pad_r).min(gx1 - gx0 - border * 2);
    c.fill_rect(
        gx0 + border,
        gy + border,
        gx0 + border + lbl_w,
        gy + gh - border,
        O_WELL,
        0.92,
    );
    c.fill_rect(
        gx0 + border,
        gy + border,
        gx0 + border + badge_stripe,
        gy + gh - border,
        accent,
        1.0,
    );
    let ty = gy as f32 + (gh as f32 - th) * 0.5;
    c.text_face(
        Face::Mono,
        (gx0 + border + badge_stripe + pad_l) as f32,
        ty,
        f_lbl,
        700,
        O_WHITE,
        1.0,
        Align::Left,
        false,
        label,
    );
}

fn draw_header(
    c: &mut Canvas,
    title: &str,
    (bar_h, hdr_h): (u32, u32),
    pad_x: f32,
    right_x: u32,
    border: u32,
    k: f32,
) {
    c.fill_rect(
        border,
        bar_h,
        c.w.saturating_sub(border),
        (bar_h + hdr_h).min(c.h),
        O_SURFACE,
        0.92,
    );
    c.fill_rect(
        border,
        (bar_h + hdr_h).min(c.h),
        c.w.saturating_sub(border),
        (bar_h + hdr_h + border).min(c.h),
        O_DIVIDER,
        1.0,
    );
    let f_title = 10.5 * k;
    let (_, th) = c.measure_face(Face::Ui, f_title, 700, title);
    let ty = bar_h as f32 + (hdr_h as f32 - th) * 0.5;
    c.text_face(
        Face::Ui,
        pad_x,
        ty,
        f_title,
        700,
        O_WHITE,
        1.0,
        Align::Left,
        true,
        title,
    );

    let badge_w = px(24.0, k).max(16);
    let badge_h = px(13.0, k).max(10);
    let bx1 = right_x;
    let bx0 = bx1.saturating_sub(badge_w);
    let by0 = bar_h + hdr_h.saturating_sub(badge_h) / 2;
    c.fill_pill(bx0, by0, bx1, by0 + badge_h, border, O_WELL, O_BORDER_SOFT, 1.0);
    let f_key = 9.0 * k;
    let (_, kh) = c.measure_face(Face::Mono, f_key, 700, "F3");
    c.text_face(
        Face::Mono,
        (bx0 + bx1) as f32 * 0.5,
        by0 as f32 + (badge_h as f32 - kh) * 0.5,
        f_key,
        700,
        O_MUTED,
        1.0,
        Align::Center,
        false,
        "F3",
    );
}

fn card_alpha() -> f32 {
    (0.28 + 0.68 * panels::opacity()).clamp(0.28, 0.96)
}

pub(super) fn paint(s: &Snapshot, height: u32) -> Canvas {
    let ref_h = if s.mode_medium { 468.0 } else { 122.0 };
    let max_k = ((height as f32 * 0.92) / ref_h).max(0.5);
    let k = (scale(height) * panels::scale()).min(max_k);
    if s.mode_medium {
        paint_medium(s, k)
    } else {
        paint_compact(s, k)
    }
}

fn paint_compact(s: &Snapshot, k: f32) -> Canvas {
    let w = px(284.0, k).max(204);
    let h = px(122.0, k).max(88);
    let mut c = Canvas::new(w, h);
    c.k = k;
    c.fill_backdrop(O_BACKDROP, card_alpha());

    let border = k.round().max(1.0) as u32;
    let bar_h = px(3.0, k).max(2);
    let hdr_h = px(22.0, k).max(16);
    let pad_x = 11.0 * k;
    let right_x = w.saturating_sub(px(10.0, k));
    let div_y0 = bar_h + hdr_h;

    draw_header(&mut c, "VICTORY-MA", (bar_h, hdr_h), pad_x, right_x, border, k);

    let hero_col = fps_trend_color(s.trend);

    // ALWAYS show Frame-Gen presented FPS as the BIG pixel hero number,
    // and real/base FPS small right next to it!
    let big_fps = if s.fg_active { s.screen_fps } else { s.fps };
    let big_str = if big_fps >= 0.5 { format!("{:.0}", big_fps) } else { "--".to_owned() };
    let hero_cell = (3.4 * k).round().max(2.0);
    let (_, hero_h) = c.measure_pixel(&big_str, hero_cell);
    let hero_band_h = 42.0 * k;
    let hero_top = (div_y0 + border) as f32 + (hero_band_h - hero_h) * 0.5;
    let mut x = pad_x;

    x += c.text_pixel(x, hero_top, hero_cell, hero_col, 1.0, Align::Left, true, &big_str);

    // Crisp trend indicator arrow smoothly fading in when FPS climbs or dips.
    if s.trend.abs() > 0.22 {
        let up = s.trend > 0.0;
        let arr_col = if up { O_PISTACHIO } else { O_CORAL };
        let arr_a = ((s.trend.abs() - 0.15) * 1.4).clamp(0.0, 1.0);
        let arrow_sz = (4.0 * k).round().max(3.0) as i32;
        c.draw_arrow((x + 4.5 * k).round() as i32, (hero_top + 2.0 * k).round() as i32, arrow_sz, up, arr_col, arr_a);
    }

    x += 5.0 * k;
    let (_, unit_h) = c.measure_face(Face::Ui, 9.0 * k, 700, "FPS");
    x += c.text_face(
        Face::Ui,
        x,
        hero_top + (hero_h - unit_h) * 0.92,
        9.0 * k,
        700,
        O_MUTED,
        1.0,
        Align::Left,
        true,
        "FPS",
    );

    if s.fg_active {
        x += 7.0 * k;
        let badge_text = s.fg_label;
        let b_size = 9.0 * k;
        let (btw, bth) = c.measure_face(Face::Ui, b_size, 700, badge_text);
        let pad_pill = (4.0 * k).round().max(3.0);
        let pill_w = (btw + 2.0 * pad_pill).round() as u32;
        let pill_h = px(15.0, k).max(11);
        let bx0 = x.round() as u32;
        let bx1 = bx0 + pill_w;
        let by0 = (div_y0 + border) + (px(hero_band_h, 1.0).saturating_sub(pill_h)) / 2;
        let rim = blend_rgb(O_GREEN_BG, O_GREEN, 60, 100);
        c.fill_pill(bx0, by0, bx1, by0 + pill_h, border, O_GREEN_BG, rim, 1.0);
        c.text_face(
            Face::Ui,
            bx0 as f32 + (pill_w as f32 - btw) * 0.5,
            by0 as f32 + (pill_h as f32 - bth) * 0.5,
            b_size,
            700,
            O_GREEN,
            1.0,
            Align::Left,
            false,
            badge_text,
        );

        // Small REAL/base FPS in crisp pixel digits right next to the FG badge.
        let real_str = if s.fps >= 0.5 { format!("{:.0}", s.fps) } else { "--".to_owned() };
        let real_cell = (1.7 * k).round().max(1.0);
        let (_, real_h) = c.measure_pixel(&real_str, real_cell);
        let rx = bx1 as f32 + 5.0 * k;
        let ry = by0 as f32 + (pill_h as f32 - real_h) * 0.5 - 3.5 * k;
        c.text_pixel(rx, ry, real_cell, O_PISTACHIO, 0.96, Align::Left, true, &real_str);
        c.text_face(
            Face::Ui,
            rx,
            ry + real_h + 1.5 * k,
            7.2 * k,
            600,
            O_MUTED,
            0.95,
            Align::Left,
            false,
            "REAL",
        );
    }

    if panels::shows(Part::SmallDetail) {
        let ms_str = if big_fps >= 0.5 {
            format!("{:.1} ms", 1000.0 / big_fps)
        } else {
            "-- ms".to_owned()
        };
        let low_str = if s.counted { format!("{:.0}", s.low1_fps) } else { "--".to_owned() };
        let r_top = (div_y0 + border) as f32 + 7.0 * k;
        let small_cell = (1.3 * k).round().max(1.0);
        c.text_pixel(right_x as f32, r_top, small_cell, O_WHITE, 1.0, Align::Right, true, &ms_str);
        let (lw, lh) = c.measure_pixel(&low_str, small_cell);
        c.text_pixel(right_x as f32, r_top + 15.0 * k, small_cell, O_LABEL, 1.0, Align::Right, true, &low_str);
        c.text_face(
            Face::Ui,
            right_x as f32 - lw - 4.0 * k,
            r_top + 15.0 * k + (lh - 8.5 * k) * 0.5,
            8.0 * k,
            600,
            O_MUTED,
            1.0,
            Align::Right,
            false,
            "1%",
        );
    }

    let hw_top = div_y0 + border + px(hero_band_h, 1.0);
    c.fill_rect(px(8.0, k), hw_top, w.saturating_sub(px(8.0, k)), hw_top + border, O_DIVIDER, 1.0);
    let hw_y0 = hw_top + border + px(1.0, k);
    let hw_h = px(18.0, k);
    c.fill_rect(px(6.0, k), hw_y0, w.saturating_sub(px(6.0, k)), hw_y0 + hw_h, O_SURFACE_ALT, 0.80);

    let lbl_size = 8.5 * k;
    let num_cell = (1.25 * k).round().max(1.0);
    let (_, lbl_th) = c.measure_face(Face::Mono, lbl_size, 700, "GPU");
    let (_, num_th) = c.measure_pixel("0", num_cell);
    let lbl_ty = hw_y0 as f32 + (hw_h as f32 - lbl_th) * 0.5;
    let num_ty = hw_y0 as f32 + (hw_h as f32 - num_th) * 0.5;

    let gpu_num = if s.gpu_busy_pct.is_nan() { "--".to_owned() } else { format!("{:.0}%", s.gpu_busy_pct) };
    let vram_num = if s.vram_budget_gb > 0.0 {
        format!("{:.1}/{:.0}G", s.vram_used_gb, s.vram_budget_gb)
    } else {
        "--".to_owned()
    };
    let vram_col = if s.vram_budget_gb > 0.0 && (s.vram_used_gb / s.vram_budget_gb) > 0.85 {
        O_CORAL
    } else {
        O_WHITE
    };
    let ram_num = format!("{:.1}G", s.ram_gb);

    let g_lbl_w = c.text_face(Face::Mono, pad_x, lbl_ty, lbl_size, 700, O_MUTED, 1.0, Align::Left, false, "GPU");
    c.text_pixel(pad_x + g_lbl_w + 4.0 * k, num_ty, num_cell, O_WHITE, 1.0, Align::Left, true, &gpu_num);

    let vx = 82.0 * k;
    let v_lbl_w = c.text_face(Face::Mono, vx, lbl_ty, lbl_size, 700, O_MUTED, 1.0, Align::Left, false, "VRAM");
    c.text_pixel(vx + v_lbl_w + 4.0 * k, num_ty, num_cell, vram_col, 1.0, Align::Left, true, &vram_num);

    let rw = c.text_pixel(right_x as f32, num_ty, num_cell, O_WHITE, 1.0, Align::Right, true, &ram_num);
    c.text_face(Face::Mono, right_x as f32 - rw - 4.0 * k, lbl_ty, lbl_size, 700, O_MUTED, 1.0, Align::Right, false, "RAM");

    let gy = (hw_y0 + hw_h + px(4.0, k)).min(h.saturating_sub(px(22.0, k)));
    let gh = h.saturating_sub(border + px(6.0, k) + gy).max(px(16.0, k));
    draw_sparkline(
        &mut c,
        px(10.0, k),
        gy,
        right_x,
        gh,
        border,
        hero_col,
        "FPS",
        &s.history[0],
        k,
    );

    let stripe = fps_trend_color(s.trend);
    draw_chrome(&mut c, bar_h, Some(stripe));
    c
}

enum MediumRow<'a> {
    Metric {
        label: &'a str,
        value: String,
        color: [u8; 3],
        bold: bool,
    },
    Divider,
}

fn paint_medium(s: &Snapshot, k: f32) -> Canvas {
    let w = px(266.0, k).max(204);
    let h = px(468.0, k).max(352);
    let mut c = Canvas::new(w, h);
    c.k = k;
    c.fill_backdrop(O_BACKDROP, card_alpha());

    let border = k.round().max(1.0) as u32;
    let bar_h = px(3.0, k).max(2);
    let hdr_h = px(22.0, k).max(16);
    let pad_x = 10.0 * k;
    let right_x = w.saturating_sub(px(10.0, k));

    draw_header(&mut c, "VICTORY-MA TELEMETRY", (bar_h, hdr_h), pad_x, right_x, border, k);

    let hero_col = fps_trend_color(s.trend);
    let big_fps = if s.fg_active { s.screen_fps } else { s.fps };
    let fps_val = if big_fps >= 0.5 { format!("{:.1}", big_fps) } else { "--".to_owned() };
    let real_val = if s.fps >= 0.5 { format!("{:.1}", s.fps) } else { "--".to_owned() };
    let frame_val = if big_fps >= 0.5 { format!("{:.1} ms", 1000.0 / big_fps) } else { "--".to_owned() };
    let low_val = if s.counted { format!("{:.1}", s.low1_fps) } else { "--".to_owned() };
    let worst_val = if s.worst_ms > 0.0 { format!("{:.0} ms", s.worst_ms) } else { "--".to_owned() };
    let gpu_val = if s.gpu_busy_pct.is_nan() { "--".to_owned() } else { format!("{:.0}%", s.gpu_busy_pct) };
    let vram_col = if s.vram_budget_gb > 0.0 && (s.vram_used_gb / s.vram_budget_gb) > 0.85 {
        O_CORAL
    } else {
        O_WHITE
    };
    let drop_col = if s.dropped >= 1.0 { O_CORAL } else { O_GREEN };
    let free_col = if s.total_ram_gb > 0.0 && s.free_ram_gb < 3.0 { O_AMBER } else { O_WHITE };
    let (rt_val, rt_col, rt_bold) = if s.rt_active {
        ("HARDWARE (DXR)".to_owned(), O_CORAL, true)
    } else {
        ("OFF".to_owned(), O_MUTED, false)
    };

    let rows = [
        MediumRow::Metric { label: if s.fg_active { "FG FPS" } else { "FPS" }, value: fps_val, color: hero_col, bold: true },
        MediumRow::Metric { label: "REAL FPS", value: real_val, color: O_PISTACHIO, bold: false },
        MediumRow::Metric { label: "FRAME", value: frame_val, color: O_WHITE, bold: false },
        MediumRow::Metric { label: "1% LOW", value: low_val, color: O_WHITE, bold: false },
        MediumRow::Metric { label: "LONGEST", value: worst_val, color: O_MUTED, bold: false },
        MediumRow::Metric {
            label: s.fg_label,
            value: s.fg_value.clone(),
            color: if s.fg_active { O_GREEN } else { O_MUTED },
            bold: s.fg_active,
        },
        MediumRow::Metric { label: s.upscaler_label, value: s.upscaler_value.clone(), color: O_GREEN, bold: false },
        MediumRow::Metric {
            label: "LATENCY",
            value: s.latency_value.clone(),
            color: if s.latency_active { O_PISTACHIO } else { O_MUTED },
            bold: s.latency_active,
        },
        MediumRow::Metric { label: "RT", value: rt_val, color: rt_col, bold: rt_bold },
        MediumRow::Divider,
        MediumRow::Metric { label: "DRAWS", value: format!("{:.0}", s.draws), color: O_WHITE, bold: false },
        MediumRow::Metric { label: "DROPPED", value: format!("{:.0}", s.dropped), color: drop_col, bold: false },
        MediumRow::Metric { label: "PREPARE", value: format!("{:.1} ms", s.prepare_ms), color: O_WHITE, bold: false },
        MediumRow::Metric { label: "GPU BUSY", value: gpu_val, color: O_WHITE, bold: false },
        MediumRow::Metric { label: "COPY BACK", value: format!("{:.1} ms", s.copy_back_ms), color: O_MUTED, bold: false },
        MediumRow::Divider,
        MediumRow::Metric { label: "RAM", value: format!("{:.1}G", s.ram_gb), color: O_WHITE, bold: false },
        MediumRow::Metric { label: "FREE RAM", value: format!("{:.1}/{:.0}G", s.free_ram_gb, s.total_ram_gb), color: free_col, bold: false },
        MediumRow::Metric { label: "VRAM", value: format!("{:.1}/{:.1}G", s.vram_used_gb, s.vram_budget_gb), color: vram_col, bold: false },
        MediumRow::Metric { label: "SHARED", value: format!("{:.1}G", s.shared_gb), color: O_MUTED, bold: false },
        MediumRow::Metric { label: "CPU", value: format!("{:.0}% / {:.0}%", s.cpu_game_pct, s.cpu_pc_pct), color: O_WHITE, bold: false },
    ];

    let f_main = 11.0 * k;
    let num_cell = (1.35 * k).round().max(1.0);
    let row_step = 15.0 * k;
    let div_step = 7.0 * k;
    let mut y = (bar_h + hdr_h) as f32 + 5.0 * k;
    let mut stripe = 0usize;

    for (idx, row) in rows.iter().enumerate() {
        match row {
            MediumRow::Metric { label, value, color, bold } => {
                let step = if idx == 0 { row_step + 3.0 * k } else { row_step };
                let ry0 = ((y - 1.0 * k).round().max(0.0)) as u32;
                let ry1 = ((y + step - 2.0 * k).round().max(0.0)) as u32;
                let band_h = ry1.saturating_sub(ry0) as f32;
                if idx == 0 {
                    c.fill_rect(px(6.0, k), ry0, w.saturating_sub(px(6.0, k)), ry1, O_SURFACE, 0.90);
                    c.fill_rect(
                        px(6.0, k),
                        ry0,
                        px(8.0, k).max(px(6.0, k) + border),
                        ry1,
                        hero_col,
                        1.0,
                    );
                } else if stripe % 2 == 1 {
                    c.fill_rect(px(6.0, k), ry0, w.saturating_sub(px(6.0, k)), ry1, O_SURFACE_ALT, 0.72);
                }
                stripe += 1;
                let lcol = if idx == 0 { O_WHITE } else { O_LABEL };
                let lweight = if idx == 0 { 700 } else { 400 };
                let (_, lth) = c.measure_face(Face::Mono, f_main, lweight, label);
                c.text_face(
                    Face::Mono,
                    pad_x,
                    ry0 as f32 + (band_h - lth) * 0.5,
                    f_main,
                    lweight,
                    lcol,
                    1.0,
                    Align::Left,
                    true,
                    label,
                );
                let pure_numeric = value
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | '/' | '%' | 'G' | 'm' | 's' | ' '));
                if pure_numeric {
                    let cell = if idx == 0 { (1.65 * k).round().max(1.0) } else { num_cell };
                    let (_, ph) = c.measure_pixel(value, cell);
                    c.text_pixel(
                        right_x as f32,
                        ry0 as f32 + (band_h - ph) * 0.5,
                        cell,
                        *color,
                        1.0,
                        Align::Right,
                        true,
                        value,
                    );
                } else {
                    let weight = if *bold { 700 } else { 400 };
                    let (_, vth) = c.measure_face(Face::Mono, f_main, weight, value);
                    c.text_face(
                        Face::Mono,
                        right_x as f32,
                        ry0 as f32 + (band_h - vth) * 0.5,
                        f_main,
                        weight,
                        *color,
                        1.0,
                        Align::Right,
                        true,
                        value,
                    );
                }
                y += step;
            }
            MediumRow::Divider => {
                stripe = 0;
                let dy = (y + 2.0 * k).round().max(0.0) as u32;
                c.fill_rect(px(10.0, k), dy, right_x, dy + border, O_DIVIDER, 1.0);
                y += div_step;
            }
        }
    }

    let div_bottom = (y + 2.0 * k).round().max(0.0) as u32;
    c.fill_rect(px(10.0, k), div_bottom, right_x, div_bottom + border, O_DIVIDER, 1.0);
    let mut gy = div_bottom + border + px(6.0, k);
    let gh = px(24.0, k).max(16);
    let ggap = px(5.0, k).max(3);
    let g_cols = [hero_col, O_CORAL, O_AMBER, O_PISTACHIO];
    let g_lbls = ["FPS", "CPU", "RAM", "VRAM"];

    for i in 0..4 {
        if gy + gh > h.saturating_sub(border + px(4.0, k)) {
            break;
        }
        draw_sparkline(
            &mut c,
            px(10.0, k),
            gy,
            right_x,
            gh,
            border,
            g_cols[i],
            g_lbls[i],
            &s.history[i],
            k,
        );
        gy += gh + ggap;
    }

    draw_chrome(&mut c, bar_h, None);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * c.w + x) * 4) as usize;
        [c.px[i], c.px[i + 1], c.px[i + 2], c.px[i + 3]]
    }

    fn has_rgb(c: &Canvas, target: [u8; 3]) -> bool {
        c.px.chunks_exact(4).any(|p| [p[0], p[1], p[2]] == target && p[3] == 255)
    }

    #[test]
    fn compact_and_medium_cards_paint_green_coral_pixel_fg_hero() {
        let plain_snap = Snapshot {
            mode_medium: false,
            fps: 40.0,
            screen_fps: 40.0,
            fg_label: "FG",
            fg_value: "OFF".to_owned(),
            fg_active: false,
            ..Snapshot::default()
        };
        let fg_snap = Snapshot {
            fg_label: "FG 3X",
            fg_value: "120.0 FPS".to_owned(),
            fg_active: true,
            screen_fps: 120.0,
            trend: 0.8,
            ..plain_snap.clone()
        };
        let dip_snap = Snapshot {
            trend: -0.9,
            ..fg_snap.clone()
        };
        let medium_snap = Snapshot {
            mode_medium: true,
            rt_active: true,
            trend: 0.0,
            ..fg_snap.clone()
        };

        let plain = paint(&plain_snap, 941);
        let fg = paint(&fg_snap, 941);
        let dip = paint(&dip_snap, 941);
        let medium = paint(&medium_snap, 941);

        // Pixel-notched corners are cleared; top bar spans Victory Green -> Vice Coral pixel bricks
        // with O_WELL seams; side and bottom pixel edges follow the same scheme.
        let u = (1.8 * 1.0_f32).round().max(2.0) as u32;
        for card in [&plain, &fg, &dip, &medium] {
            assert_eq!(pixel(card, 0, 0), [0, 0, 0, 0], "top-left corner should be pixel-notched");
            assert_eq!(pixel(card, card.w - 1, 0), [0, 0, 0, 0], "top-right corner should be pixel-notched");
            assert_eq!(pixel(card, 0, card.h - 1), [0, 0, 0, 0], "bottom-left corner should be pixel-notched");
            assert_eq!(pixel(card, card.w - 1, card.h - 1), [0, 0, 0, 0], "bottom-right corner should be pixel-notched");
            assert_eq!(pixel(card, u, 0), [O_GREEN[0], O_GREEN[1], O_GREEN[2], 255]);
            assert_eq!(pixel(card, card.w - u - 1, 0), [O_CORAL[0], O_CORAL[1], O_CORAL[2], 255]);
            let mid_y = card.h / 2;
            let right_edge = pixel(card, card.w - 1, mid_y);
            assert!(
                right_edge[0] > right_edge[1] || [right_edge[0], right_edge[1], right_edge[2]] == O_WELL,
                "right edge should be Vice Coral bricks or O_WELL seam"
            );
            let bot_l = pixel(card, u, card.h - 1);
            let bot_r = pixel(card, card.w - u - 1, card.h - 1);
            assert_ne!(bot_l, bot_r, "bottom edge should step from Green to Coral");
            assert!(bot_r[0] > bot_r[1], "bottom-right corner brick should tint Vice Coral");
            assert!(has_rgb(card, O_DIVIDER));
            assert!(has_rgb(card, O_GRAPH_BG));
            assert!(has_rgb(card, O_GRAPH_GRID));
            assert!(has_rgb(card, O_WELL));
        }

        // Steady compact left edge is Victory Green bricks; dipping shifts toward Vice Coral.
        let mid_y = plain.h / 2;
        let steady_l = pixel(&plain, 0, mid_y);
        let dip_l = pixel(&dip, 0, mid_y);
        assert!(
            steady_l[1] > steady_l[0] || [steady_l[0], steady_l[1], steady_l[2]] == O_WELL,
            "steady left edge should be Victory Green bricks or O_WELL seam"
        );
        assert!(
            dip_l[0] >= steady_l[0],
            "dip left edge should warm toward Vice Coral"
        );
        let steady_bl = pixel(&plain, u, plain.h - 1);
        assert!(steady_bl[1] > steady_bl[0], "steady bottom-left brick should tint Victory Green");

        // FG badge well uses O_GREEN_BG only when FG is active.
        assert!(has_rgb(&fg, O_GREEN_BG), "FG compact card should include green badge well");
        assert!(!has_rgb(&plain, O_GREEN_BG), "non-FG compact card should not paint FG badge well");

        // Medium card renders full height and all 4 accent colors.
        assert!(medium.h > plain.h * 3);
        assert!(has_rgb(&medium, O_GREEN));
        assert!(has_rgb(&medium, O_CORAL));
        assert!(has_rgb(&medium, O_AMBER));
        assert!(has_rgb(&medium, O_PISTACHIO));
    }
}
