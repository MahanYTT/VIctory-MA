//! Paints both VIctory-MA Telemetry cards (`!mode_medium` Compact card with
//! live FPS sparkline, and `mode_medium` Full Studio Telemetry card with
//! 4 stacked 2-minute area-filled sparklines).

use super::super::panels::{self, Part};
use super::canvas::{Align, Canvas, Face};
use super::paint::{
    O_AMBER, O_BORDER, O_BORDER_SOFT, O_CORAL, O_CYAN, O_DIVIDER, O_GRAPH_BG, O_GRAPH_GRID,
    O_LABEL, O_MINT, O_MINT_BG, O_MUTED, O_PINK, O_SURFACE, O_SURFACE_ALT, O_WELL, O_WHITE,
    Snapshot, blend_rgb,
};

const REF_H: f32 = 941.0;
const HISTORY: usize = 190;

pub(super) fn scale(height: u32) -> f32 {
    (height as f32 / REF_H).max(0.5)
}

fn px(v: f32, k: f32) -> u32 {
    (v * k).round() as u32
}

fn draw_chrome(c: &mut Canvas, bar_h: u32, stripe_color: Option<[u8; 3]>) {
    if c.w == 0 || c.h == 0 {
        return;
    }
    let border = (1.0 * c.k).round().max(1.0) as u32;
    let top_h = bar_h.max(2).min(c.h);
    c.stroke_rect(0, 0, c.w, c.h, border, O_BORDER, 1.0);
    if let Some(accent) = stripe_color
        && c.h > top_h + border
        && c.w > border * 2
    {
        let stripe_w = (3.0 * c.k).round().max(2.0) as u32;
        c.fill_rect(
            border,
            top_h,
            (border + stripe_w).min(c.w.saturating_sub(border)),
            c.h.saturating_sub(border),
            accent,
            1.0,
        );
    }
    c.fill_gradient_h(0, 0, c.w, top_h, O_PINK, O_CYAN, 1.0);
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

    let fill_col = blend_rgb(O_GRAPH_BG, accent, 42, 100);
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
    let ref_h = if s.mode_medium { 450.0 } else { 118.0 };
    let max_k = ((height as f32 * 0.92) / ref_h).max(0.5);
    let k = (scale(height) * panels::scale()).min(max_k);
    if s.mode_medium {
        paint_medium(s, k)
    } else {
        paint_compact(s, k)
    }
}

fn paint_compact(s: &Snapshot, k: f32) -> Canvas {
    let w = px(252.0, k).max(180);
    let h = px(118.0, k).max(86);
    let mut c = Canvas::new(w, h);
    c.k = k;
    c.fill_backdrop(panels::background(), card_alpha());

    let border = k.round().max(1.0) as u32;
    let bar_h = px(3.0, k).max(2);
    let hdr_h = px(22.0, k).max(16);
    let pad_x = 11.0 * k;
    let right_x = w.saturating_sub(px(10.0, k));
    let div_y0 = bar_h + hdr_h;

    draw_header(&mut c, "VICTORY-MA", (bar_h, hdr_h), pad_x, right_x, border, k);

    let mut x = pad_x;
    let fps_str = if s.fps >= 0.5 { format!("{:.0}", s.fps) } else { "--".to_owned() };
    let hero_size = 21.0 * k;
    let (_, hero_h) = c.measure_face(Face::Mono, hero_size, 700, &fps_str);
    let hero_top = (div_y0 + border) as f32 + (39.0 * k - hero_h) * 0.5 - 1.0 * k;
    x += c.text_face(
        Face::Mono,
        x,
        hero_top,
        hero_size,
        700,
        O_CYAN,
        1.0,
        Align::Left,
        true,
        &fps_str,
    );
    x += 4.0 * k;
    let (_, unit_h) = c.measure_face(Face::Ui, 9.5 * k, 600, "FPS");
    x += c.text_face(
        Face::Ui,
        x,
        hero_top + (hero_h - unit_h) * 0.72,
        9.5 * k,
        600,
        O_MUTED,
        1.0,
        Align::Left,
        true,
        "FPS",
    );

    if s.fg_active {
        x += 6.0 * k;
        let badge_text = s.fg_label;
        let b_size = 9.5 * k;
        let (btw, bth) = c.measure_face(Face::Ui, b_size, 700, badge_text);
        let pad_pill = (4.0 * k).round().max(3.0);
        let pill_w = (btw + 2.0 * pad_pill).round() as u32;
        let pill_h = px(16.0, k).max(12);
        let bx0 = x.round() as u32;
        let bx1 = bx0 + pill_w;
        let by0 = (div_y0 + border) + (px(39.0, k).saturating_sub(pill_h)) / 2;
        let rim = blend_rgb(O_MINT_BG, O_MINT, 55, 100);
        c.fill_pill(bx0, by0, bx1, by0 + pill_h, border, O_MINT_BG, rim, 1.0);
        c.text_face(
            Face::Ui,
            bx0 as f32 + (pill_w as f32 - btw) * 0.5,
            by0 as f32 + (pill_h as f32 - bth) * 0.5,
            b_size,
            700,
            O_MINT,
            1.0,
            Align::Left,
            false,
            badge_text,
        );
        let scr_str = if s.screen_fps >= 0.5 { format!("{:.0}", s.screen_fps) } else { "--".to_owned() };
        let scr_size = 14.5 * k;
        let (_, scr_h) = c.measure_face(Face::Mono, scr_size, 700, &scr_str);
        c.text_face(
            Face::Mono,
            bx1 as f32 + 4.5 * k,
            by0 as f32 + (pill_h as f32 - scr_h) * 0.5,
            scr_size,
            700,
            O_MINT,
            1.0,
            Align::Left,
            true,
            &scr_str,
        );
    }

    if panels::shows(Part::SmallDetail) {
        let ms_str = if s.fps >= 0.5 { format!("{:.1} ms", s.frame_ms) } else { "-- ms".to_owned() };
        let low_str = if s.counted { format!("1% {:.0}", s.low1_fps) } else { "1% --".to_owned() };
        let r_top = (div_y0 + border) as f32 + 5.0 * k;
        c.text_face(
            Face::Mono,
            right_x as f32,
            r_top,
            11.0 * k,
            600,
            O_WHITE,
            1.0,
            Align::Right,
            true,
            &ms_str,
        );
        c.text_face(
            Face::Mono,
            right_x as f32,
            r_top + 15.0 * k,
            10.0 * k,
            400,
            O_LABEL,
            1.0,
            Align::Right,
            true,
            &low_str,
        );
    }

    let hw_top = div_y0 + border + px(39.0, k);
    c.fill_rect(px(8.0, k), hw_top, w.saturating_sub(px(8.0, k)), hw_top + border, O_DIVIDER, 1.0);
    let hw_y0 = hw_top + border + px(1.0, k);
    let hw_h = px(18.0, k);
    c.fill_rect(px(6.0, k), hw_y0, w.saturating_sub(px(6.0, k)), hw_y0 + hw_h, O_SURFACE_ALT, 0.78);

    let hw_size = 10.0 * k;
    let (_, hw_th) = c.measure_face(Face::Mono, hw_size, 600, "GPU");
    let hw_ty = hw_y0 as f32 + (hw_h as f32 - hw_th) * 0.5;
    let gpu_str = if s.gpu_busy_pct.is_nan() { "GPU --".to_owned() } else { format!("GPU {:.0}%", s.gpu_busy_pct) };
    let vram_str = if s.vram_budget_gb > 0.0 {
        format!("VRAM {:.1}/{:.0}G", s.vram_used_gb, s.vram_budget_gb)
    } else {
        "VRAM --".to_owned()
    };
    let vram_col = if s.vram_budget_gb > 0.0 && (s.vram_used_gb / s.vram_budget_gb) > 0.85 {
        O_CORAL
    } else {
        O_WHITE
    };
    let ram_str = format!("RAM {:.1}G", s.ram_gb);
    c.text_face(Face::Mono, pad_x, hw_ty, hw_size, 600, O_WHITE, 1.0, Align::Left, true, &gpu_str);
    c.text_face(Face::Mono, 74.0 * k, hw_ty, hw_size, 600, vram_col, 1.0, Align::Left, true, &vram_str);
    c.text_face(Face::Mono, right_x as f32, hw_ty, hw_size, 600, O_WHITE, 1.0, Align::Right, true, &ram_str);

    let gy = (hw_y0 + hw_h + px(4.0, k)).min(h.saturating_sub(px(22.0, k)));
    let gh = h.saturating_sub(border + px(6.0, k) + gy).max(px(16.0, k));
    draw_sparkline(
        &mut c,
        px(10.0, k),
        gy,
        right_x,
        gh,
        border,
        O_CYAN,
        "FPS",
        &s.history[0],
        k,
    );

    let stripe = if s.fg_active { O_MINT } else { O_CYAN };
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
    let w = px(256.0, k).max(196);
    let h = px(450.0, k).max(340);
    let mut c = Canvas::new(w, h);
    c.k = k;
    c.fill_backdrop(panels::background(), card_alpha());

    let border = k.round().max(1.0) as u32;
    let bar_h = px(3.0, k).max(2);
    let hdr_h = px(22.0, k).max(16);
    let pad_x = 10.0 * k;
    let right_x = w.saturating_sub(px(10.0, k));

    draw_header(&mut c, "VICTORY-MA TELEMETRY", (bar_h, hdr_h), pad_x, right_x, border, k);

    let fps_val = if s.fps >= 0.5 { format!("{:.1}", s.fps) } else { "--".to_owned() };
    let frame_val = if s.fps >= 0.5 { format!("{:.1} ms", s.frame_ms) } else { "--".to_owned() };
    let low_val = if s.counted { format!("{:.1} FPS", s.low1_fps) } else { "--".to_owned() };
    let worst_val = if s.worst_ms > 0.0 { format!("{:.0} ms", s.worst_ms) } else { "--".to_owned() };
    let gpu_val = if s.gpu_busy_pct.is_nan() { "--".to_owned() } else { format!("{:.0}%", s.gpu_busy_pct) };
    let vram_col = if s.vram_budget_gb > 0.0 && (s.vram_used_gb / s.vram_budget_gb) > 0.85 {
        O_CORAL
    } else {
        O_WHITE
    };
    let drop_col = if s.dropped >= 1.0 { O_CORAL } else { O_MINT };
    let free_col = if s.total_ram_gb > 0.0 && s.free_ram_gb < 3.0 { O_AMBER } else { O_WHITE };
    let (rt_val, rt_col, rt_bold) = if s.rt_active {
        ("HARDWARE (DXR)".to_owned(), O_PINK, true)
    } else {
        ("OFF".to_owned(), O_MUTED, false)
    };

    let rows = [
        MediumRow::Metric { label: "FPS", value: fps_val, color: O_CYAN, bold: true },
        MediumRow::Metric { label: "FRAME", value: frame_val, color: O_WHITE, bold: false },
        MediumRow::Metric { label: "1% LOW", value: low_val, color: O_WHITE, bold: false },
        MediumRow::Metric { label: "LONGEST", value: worst_val, color: O_MUTED, bold: false },
        MediumRow::Metric {
            label: s.fg_label,
            value: s.fg_value.clone(),
            color: if s.fg_active { O_MINT } else { O_MUTED },
            bold: s.fg_active,
        },
        MediumRow::Metric { label: s.upscaler_label, value: s.upscaler_value.clone(), color: O_CYAN, bold: false },
        MediumRow::Metric {
            label: "LATENCY",
            value: s.latency_value.clone(),
            color: if s.latency_active { O_MINT } else { O_MUTED },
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
        MediumRow::Metric { label: "RAM", value: format!("{:.1} GB", s.ram_gb), color: O_WHITE, bold: false },
        MediumRow::Metric { label: "FREE RAM", value: format!("{:.1}/{:.0}G", s.free_ram_gb, s.total_ram_gb), color: free_col, bold: false },
        MediumRow::Metric { label: "VRAM", value: format!("{:.1}/{:.1}G", s.vram_used_gb, s.vram_budget_gb), color: vram_col, bold: false },
        MediumRow::Metric { label: "SHARED", value: format!("{:.1} GB", s.shared_gb), color: O_MUTED, bold: false },
        MediumRow::Metric { label: "CPU", value: format!("{:.0}% / {:.0}%", s.cpu_game_pct, s.cpu_pc_pct), color: O_WHITE, bold: false },
    ];

    let f_main = 11.5 * k;
    let row_step = 15.0 * k;
    let div_step = 7.0 * k;
    let mut y = (bar_h + hdr_h) as f32 + 5.0 * k;
    let mut stripe = 0usize;

    for (idx, row) in rows.iter().enumerate() {
        match row {
            MediumRow::Metric { label, value, color, bold } => {
                let ry0 = ((y - 1.0 * k).round().max(0.0)) as u32;
                let ry1 = ((y + row_step - 2.0 * k).round().max(0.0)) as u32;
                if idx == 0 {
                    c.fill_rect(px(6.0, k), ry0, w.saturating_sub(px(6.0, k)), ry1, O_SURFACE, 0.90);
                    c.fill_rect(
                        px(6.0, k),
                        ry0,
                        px(8.0, k).max(px(6.0, k) + border),
                        ry1,
                        O_CYAN,
                        1.0,
                    );
                } else if stripe % 2 == 1 {
                    c.fill_rect(px(6.0, k), ry0, w.saturating_sub(px(6.0, k)), ry1, O_SURFACE_ALT, 0.72);
                }
                stripe += 1;
                let lcol = if idx == 0 { O_WHITE } else { O_LABEL };
                c.text_face(
                    Face::Mono,
                    pad_x,
                    y,
                    f_main,
                    if idx == 0 { 700 } else { 400 },
                    lcol,
                    1.0,
                    Align::Left,
                    true,
                    label,
                );
                c.text_face(
                    Face::Mono,
                    right_x as f32,
                    y,
                    f_main,
                    if *bold { 700 } else { 400 },
                    *color,
                    1.0,
                    Align::Right,
                    true,
                    value,
                );
                y += row_step;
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
    let g_cols = [O_CYAN, O_PINK, O_AMBER, O_MINT];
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
    fn compact_and_medium_cards_paint_victory_ma_chrome_badges_and_sparklines() {
        let plain_snap = Snapshot {
            mode_medium: false,
            fg_label: "FG",
            fg_value: "OFF".to_owned(),
            fg_active: false,
            ..Snapshot::default()
        };
        let fg_snap = Snapshot {
            fg_label: "FG 2X",
            fg_value: "120.0 FPS".to_owned(),
            fg_active: true,
            screen_fps: 120.0,
            ..plain_snap.clone()
        };
        let medium_snap = Snapshot {
            mode_medium: true,
            rt_active: true,
            ..fg_snap.clone()
        };

        let plain = paint(&plain_snap, 941);
        let fg = paint(&fg_snap, 941);
        let medium = paint(&medium_snap, 941);

        // Top gradient bar spans Pink (#FF4FA3) -> Cyan (#5CEBFF).
        for card in [&plain, &fg, &medium] {
            assert_eq!(pixel(card, 0, 0), [O_PINK[0], O_PINK[1], O_PINK[2], 255]);
            assert_eq!(pixel(card, card.w - 1, 0), [O_CYAN[0], O_CYAN[1], O_CYAN[2], 255]);
            let mid_y = card.h / 2;
            assert_eq!(pixel(card, 0, mid_y), [O_BORDER[0], O_BORDER[1], O_BORDER[2], 255]);
            assert_eq!(pixel(card, card.w - 1, mid_y), [O_BORDER[0], O_BORDER[1], O_BORDER[2], 255]);
            assert_eq!(pixel(card, card.w / 2, card.h - 1), [O_BORDER[0], O_BORDER[1], O_BORDER[2], 255]);
            assert!(has_rgb(card, O_DIVIDER));
            assert!(has_rgb(card, O_GRAPH_BG));
            assert!(has_rgb(card, O_GRAPH_GRID));
            assert!(has_rgb(card, O_CYAN));
        }

        // Compact card switches left status stripe from Cyan (FG off) to Mint (FG active) and includes Mint FG well.
        let mid_y = plain.h / 2;
        for dx in 1..=3 {
            assert_eq!(pixel(&plain, dx, mid_y), [O_CYAN[0], O_CYAN[1], O_CYAN[2], 255]);
            assert_eq!(pixel(&fg, dx, mid_y), [O_MINT[0], O_MINT[1], O_MINT[2], 255]);
        }
        assert!(has_rgb(&fg, O_MINT_BG), "FG compact card should include #0F2E26 badge well");
        assert!(!has_rgb(&plain, O_MINT_BG), "non-FG compact card should not paint FG badge well");

        // Medium card renders full height (~450) and all 4 sparkline accent colors (Cyan, Pink, Amber, Mint).
        assert!(medium.h > plain.h * 3);
        assert!(has_rgb(&medium, O_PINK));
        assert!(has_rgb(&medium, O_AMBER));
        assert!(has_rgb(&medium, O_MINT));
    }
}
