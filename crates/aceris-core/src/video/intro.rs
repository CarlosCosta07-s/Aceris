//! Animated start-up sequence ("abertura") shown before a game boots.
//!
//! The animation is original and fully procedural: the acerola from the icon
//! drops in, bounces with squash and stretch, glints, and the wordmark pops up
//! letter by letter before the picture fades out. Frames are produced by a
//! pure function of the frame number, so every frontend (desktop window,
//! Android surface, PNG dumps) renders exactly the same sequence.

use aceris_common::brand;

/// Frames per second the sequence is designed for.
pub const FPS: u32 = 60;
/// Total number of frames (3 seconds at 60 Hz).
///
/// The original Aceris mark, isometric prism and wordmark have room to arrive,
/// settle and remain readable before the hand-off to the library.
pub const FRAME_COUNT: u32 = 180;

/// Frame with the finished logo, held before the final fade.
pub const LOGO_FRAME: u32 = 144;

/// Last frame of the animation timeline the constants below are written for.
const SOURCE_LAST_FRAME: f32 = 179.0;

const DROP_END: f32 = 34.0;
const BOUNCE_1_END: f32 = 52.0;
const BOUNCE_2_END: f32 = 64.0;
const SHINE_START: f32 = 70.0;
const SHINE_END: f32 = 96.0;
const WORD_START: f32 = 84.0;
const FADE_START: f32 = 158.0;

/// Widest layout relative to the height (see [`render_frame_into`]).
const LAYOUT_ASPECT_LIMIT: f32 = 1.15;
/// Distance from the ground line to the leaf tip, in fruit units.
const FRUIT_TOP_UNITS: f32 = 770.0;
/// Gap between the ground line and the top of the wordmark, in fruit units.
const WORD_GAP_UNITS: f32 = 90.0;

/// Frame of the sequence that should be on screen after `elapsed_micros`.
///
/// Frontends whose render loop may run slower than [`FPS`] (phones, debug
/// builds) use this so the animation keeps its real-time duration instead of
/// slowing down; it never returns a frame past the end.
pub fn frame_for_elapsed_micros(elapsed_micros: u64) -> u32 {
    let frame = elapsed_micros.saturating_mul(u64::from(FPS)) / 1_000_000;
    u32::try_from(frame).unwrap_or(u32::MAX).min(FRAME_COUNT)
}

type V2 = (f32, f32);

fn rgb(color: u32) -> [f32; 3] {
    [
        ((color >> 16) & 0xFF) as f32,
        ((color >> 8) & 0xFF) as f32,
        (color & 0xFF) as f32,
    ]
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Blends `color` over `pixel` with the given coverage/alpha.
fn over(pixel: &mut [f32; 3], color: [f32; 3], alpha: f32) {
    *pixel = mix(*pixel, color, alpha);
}

/// Anti-aliased coverage from a signed distance in pixels.
fn coverage(distance: f32) -> f32 {
    (0.5 - distance).clamp(0.0, 1.0)
}

fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0) - 1.0;
    1.0 + 2.70158 * t * t * t + 1.70158 * t * t
}

fn length(v: V2) -> f32 {
    (v.0 * v.0 + v.1 * v.1).sqrt()
}

fn circle(p: V2, center: V2, radius: f32) -> f32 {
    length((p.0 - center.0, p.1 - center.1)) - radius
}

/// Approximate signed distance to a rotated ellipse.
fn ellipse(p: V2, center: V2, radii: V2, angle: f32) -> f32 {
    let (s, c) = angle.sin_cos();
    let d = (p.0 - center.0, p.1 - center.1);
    let q = (d.0 * c + d.1 * s, -d.0 * s + d.1 * c);
    (length((q.0 / radii.0, q.1 / radii.1)) - 1.0) * radii.0.min(radii.1)
}

fn segment(p: V2, a: V2, b: V2, width: f32) -> f32 {
    let pa = (p.0 - a.0, p.1 - a.1);
    let ba = (b.0 - a.0, b.1 - a.1);
    let h = ((pa.0 * ba.0 + pa.1 * ba.1) / (ba.0 * ba.0 + ba.1 * ba.1)).clamp(0.0, 1.0);
    length((pa.0 - ba.0 * h, pa.1 - ba.1 * h)) - width / 2.0
}

const WORDMARK: &str = "ACERIS";

/// Rasterises the wordmark (Nunito, SIL OFL) into a one-channel coverage mask
/// covering the whole frame width, `rows` tall, letter by letter so each
/// letter can rise and fade in on its own schedule.
fn wordmark_mask(f: f32, width: usize, rows: usize, px: f32, left: f32, rise_px: f32) -> Vec<u8> {
    use super::text::{self, Weight};
    let mut buffer = vec![0u8; width * rows * 4];
    for pixel in buffer.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    let tracking = px * 0.06;
    let mut x = left;
    for (slot, letter) in WORDMARK.chars().enumerate() {
        let text_letter = letter.to_string();
        let t = ((f - WORD_START - slot as f32 * 4.0) / 14.0).clamp(0.0, 1.0);
        let advance = text::measure(&text_letter, px, Weight::ExtraBold) + tracking;
        if t > 0.0 {
            let rise = (1.0 - ease_out_back(t)) * rise_px;
            text::draw(
                &mut buffer,
                width,
                rows,
                x,
                px * 1.05 + rise,
                &text_letter,
                px,
                Weight::ExtraBold,
                [255, 255, 255],
                t,
                None,
            );
        }
        x += advance;
    }
    buffer.chunks_exact(4).map(|pixel| pixel[0]).collect()
}

/// Height of the fruit's vertical motion and squash for `frame`.
/// Returns (vertical offset in fruit units, squash amount 0..1).
fn motion(frame: f32) -> (f32, f32) {
    const DROP_HEIGHT: f32 = 1100.0;
    const BOUNCE_1: f32 = 230.0;
    const BOUNCE_2: f32 = 70.0;
    let arc = |t: f32, height: f32| -height * (1.0 - (2.0 * t - 1.0).powi(2));
    let offset = if frame < DROP_END {
        let t = frame / DROP_END;
        -DROP_HEIGHT * (1.0 - t * t)
    } else if frame < BOUNCE_1_END {
        arc((frame - DROP_END) / (BOUNCE_1_END - DROP_END), BOUNCE_1)
    } else if frame < BOUNCE_2_END {
        arc(
            (frame - BOUNCE_1_END) / (BOUNCE_2_END - BOUNCE_1_END),
            BOUNCE_2,
        )
    } else {
        0.0
    };
    let impact = |at: f32, span: f32| (1.0 - (frame - at).abs() / span).max(0.0);
    let squash = (0.20 * impact(DROP_END, 5.0))
        .max(0.10 * impact(BOUNCE_1_END, 4.0))
        .max(0.04 * impact(BOUNCE_2_END, 3.0));
    (offset, squash)
}

/// Renders one frame as tightly packed RGBA8 (alpha always 255).
///
/// `frame` is clamped to the last frame. Any size works: the fruit and the
/// wordmark are sized from the smaller of the width and a height-derived
/// limit, so they fit both portrait phones and wide landscape windows, and
/// the group is centred vertically.
pub fn render_frame(frame: u32, width: usize, height: usize) -> Vec<u8> {
    let mut output = Vec::new();
    let _ = render_frame_into(frame, width, height, &mut output);
    output
}

/// Renders one frame into a reusable RGBA8 buffer without allocating after its
/// capacity has reached the requested surface size.
pub fn render_frame_into(frame: u32, width: usize, height: usize, output: &mut Vec<u8>) -> bool {
    let Some(byte_len) = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        output.clear();
        return false;
    };
    if output.capacity() < byte_len {
        let additional = byte_len.saturating_sub(output.len());
        if output.try_reserve_exact(additional).is_err() {
            output.clear();
            return false;
        }
    }
    output.resize(byte_len, 255);
    output.fill(255);
    if width == 0 || height == 0 {
        return true;
    }
    let source_frame = frame.min(FRAME_COUNT - 1);
    let f = source_frame as f32 * SOURCE_LAST_FRAME / (FRAME_COUNT - 1) as f32;
    let out = output.as_mut_slice();
    let (w, h) = (width as f32, height as f32);
    // Layout width: on wide surfaces the picture is limited by the height so
    // the fruit is never cut at the top and the wordmark never leaves the
    // bottom of the screen.
    let lw = w.min(h * LAYOUT_ASPECT_LIMIT);
    let k = lw * 0.40 / 630.0; // pixels per fruit unit
    let word_px_target = lw * 0.16;
    let word_natural =
        super::text::measure(WORDMARK, word_px_target, super::text::Weight::ExtraBold)
            + word_px_target * 0.06 * (WORDMARK.len() as f32 - 1.0);
    let word_px = word_px_target * (lw * 0.74 / word_natural).min(1.0);
    let word_width = word_natural * word_px / word_px_target;
    let word_rows = (word_px * 1.5).ceil() as usize;
    // Centre the whole group (leaf tip to the bottom of the wordmark).
    let group_above_ground = FRUIT_TOP_UNITS * k;
    let group_below_ground = WORD_GAP_UNITS * k + word_px * 1.05;
    let cx = w * 0.5;
    let ground = h * 0.5 + (group_above_ground - group_below_ground) * 0.5;
    let (offset, squash) = motion(f);
    let (sx, sy) = (1.0 + 0.55 * squash, 1.0 - squash);

    let bg_top = rgb(brand::PURPLE_LIGHT);
    let bg_bottom = rgb(brand::PURPLE_DARK);
    let red_light = rgb(brand::ACCENT_RED_LIGHT);
    let red = rgb(brand::ACCENT_RED);
    let red_dark = rgb(brand::ACCENT_RED_DARK);
    let green = rgb(brand::ACCENT_GREEN);
    let green_light = rgb(brand::ACCENT_GREEN_LIGHT);
    let text = rgb(brand::TEXT);

    let fade_in = (f / 12.0).clamp(0.0, 1.0);
    let fade_out = 1.0 - ((f - FADE_START) / (SOURCE_LAST_FRAME - FADE_START)).clamp(0.0, 1.0);
    // Only the fade-in dims the whole picture; the fade-out dissolves the
    // foreground into the same purple backdrop the library uses, so the
    // hand-off never dips to black.
    let brightness = fade_in;

    // Word-mark layout: 6 glyphs of 5 cells with one cell between them.
    let word_left = (w - word_width) / 2.0;
    let word_top = ground + WORD_GAP_UNITS * k;
    let word_top_row = word_top.round() as i64;
    let word_mask = wordmark_mask(f, width, word_rows, word_px, word_left, word_px * 0.35);

    // Light sweeping across the fruit.
    let shine_t = ((f - SHINE_START) / (SHINE_END - SHINE_START)).clamp(0.0, 1.0);
    let shine_active = (SHINE_START..=SHINE_END).contains(&f);
    let shine_pos = -420.0 + shine_t * 840.0;

    // Original isometric prism framing the Aceris fruit: a restrained nod to
    // the tactile, geometric language of classic and modern consoles without
    // reproducing any console logo or proprietary silhouette.
    let prism_center = (cx, ground - 340.0 * k);
    let prism_spin = (f * 0.022).sin();
    let prism_width = 270.0 * k;
    let prism_height = 285.0 * k;
    let prism_sway = prism_spin * 38.0 * k;
    let prism_top = (cx + prism_sway, prism_center.1 - prism_height);
    let prism_upper_left = (cx - prism_width, prism_center.1 - prism_height * 0.5);
    let prism_upper_right = (cx + prism_width, prism_center.1 - prism_height * 0.5);
    let prism_center_vertex = (cx - prism_sway * 0.25, prism_center.1);
    let prism_lower_left = (cx - prism_width, prism_center.1 + prism_height * 0.5);
    let prism_lower_right = (cx + prism_width, prism_center.1 + prism_height * 0.5);
    let prism_bottom = (cx - prism_sway, prism_center.1 + prism_height);
    let prism_reveal = (f / 48.0).clamp(0.0, 1.0) * fade_out;

    for y in 0..height {
        for x in 0..width {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            // Background gradient with a soft vignette.
            let gy = y as f32 / h;
            let mut px = mix(bg_top, bg_bottom, gy * 0.9 + 0.1 * (x as f32 / w));
            let vignette =
                1.0 - 0.35 * (length(((p.0 - cx) / w, (p.1 - h * 0.5) / h)) * 1.6).powi(2);
            px = mix([0.0; 3], px, vignette.clamp(0.0, 1.0));
            let backdrop = px;

            // A restrained circular boot halo gives the mark a console-like
            // presence without borrowing another platform's logo or artwork.
            let halo_distance = (length((p.0 - cx, p.1 - (ground - 340.0 * k))) - 420.0 * k).abs()
                - (2.0 * k).max(1.0);
            let halo_reveal = (f / 58.0).clamp(0.0, 1.0) * fade_out;
            over(&mut px, text, coverage(halo_distance) * halo_reveal * 0.075);

            // Fine isometric edges rotate slowly behind the fruit and wordmark.
            // Keeping their luminance low preserves the logo as the focal point.
            let prism_width_px = (2.0 * k).max(0.8);
            let within_prism_bounds = prism_reveal > 0.001
                && (p.0 - cx).abs() <= prism_width + prism_width_px
                && (p.1 - prism_center.1).abs() <= prism_height + prism_width_px;
            if within_prism_bounds {
                let prism_edge = segment(p, prism_top, prism_upper_left, prism_width_px)
                    .min(segment(p, prism_top, prism_upper_right, prism_width_px))
                    .min(segment(
                        p,
                        prism_upper_left,
                        prism_lower_left,
                        prism_width_px,
                    ))
                    .min(segment(
                        p,
                        prism_upper_right,
                        prism_lower_right,
                        prism_width_px,
                    ))
                    .min(segment(p, prism_lower_left, prism_bottom, prism_width_px))
                    .min(segment(p, prism_lower_right, prism_bottom, prism_width_px))
                    .min(segment(p, prism_top, prism_center_vertex, prism_width_px))
                    .min(segment(
                        p,
                        prism_upper_left,
                        prism_center_vertex,
                        prism_width_px,
                    ))
                    .min(segment(
                        p,
                        prism_upper_right,
                        prism_center_vertex,
                        prism_width_px,
                    ))
                    .min(segment(
                        p,
                        prism_center_vertex,
                        prism_bottom,
                        prism_width_px,
                    ));
                let prism_color = mix(green_light, text, 0.52);
                over(
                    &mut px,
                    prism_color,
                    coverage(prism_edge) * prism_reveal * 0.14,
                );
            }

            // The fruit's landing sends out two soft ripples. Their timing is
            // tied to the squash-and-stretch impacts so the logo feels like a
            // deliberate start-up animation rather than a static splash.
            let ripples = [
                (DROP_END, 42.0, 155.0, 405.0, green_light, 0.18),
                (BOUNCE_1_END, 30.0, 85.0, 255.0, red_light, 0.12),
            ];
            for (start, duration, initial_radius, travel, color, strength) in ripples {
                if f >= start && f <= start + duration {
                    let progress = (f - start) / duration;
                    let eased = 1.0 - (1.0 - progress).powi(2);
                    let radius = (initial_radius + travel * eased) * k;
                    let distance = (length((p.0 - cx, p.1 - (ground + 3.0 * k))) - radius).abs();
                    let stroke = coverage(distance - (2.2 * k).max(0.8));
                    let opacity = (1.0 - progress).powi(2) * strength;
                    over(&mut px, color, stroke * opacity);
                }
            }

            // Landing bloom: a brief warm flash as the fruit first hits the ground.
            if (DROP_END..DROP_END + 14.0).contains(&f) {
                let progress = (f - DROP_END) / 14.0;
                let reach = lw * (0.18 + 0.30 * progress);
                let bloom = (1.0 - length((p.0 - cx, p.1 - (ground - 120.0 * k))) / reach).max(0.0);
                over(
                    &mut px,
                    mix(red_light, text, 0.55),
                    bloom * bloom * (1.0 - progress) * 0.20,
                );
            }

            // Glow behind the fruit.
            let glow =
                (1.0 - length((p.0 - cx, p.1 - (ground - 300.0 * k))) / (lw * 0.55)).max(0.0);
            over(&mut px, red, glow * glow * 0.22);

            // Ground shadow shrinks as the fruit rises.
            let lift = (-offset / 1100.0).clamp(0.0, 1.0);
            let shadow_scale = 1.0 - 0.6 * lift;
            let shadow = ellipse(
                p,
                (cx, ground + 6.0 * k),
                (240.0 * k * shadow_scale, 30.0 * k * shadow_scale),
                0.0,
            );
            over(
                &mut px,
                [0.0; 3],
                coverage(shadow) * 0.30 * (1.0 - 0.7 * lift),
            );

            // Fruit, in local units: origin at the fruit's centre, y down.
            let contact = ground;
            let fx = (p.0 - cx) / (k * sx);
            let fy = (p.1 - contact) / (k * sy) + 340.0 - offset;
            let lp = (fx, fy);
            let body = circle(lp, (-76.0, 0.0), 240.0)
                .min(circle(lp, (76.0, 0.0), 240.0))
                .min(circle(lp, (0.0, 100.0), 240.0));
            let sway = (f * 0.18).sin() * 0.06 * (f / 60.0).min(1.0);
            let stem = segment(lp, (0.0, -215.0), (70.0 + sway * 200.0, -380.0), 26.0);
            let leaf_c = (190.0 + sway * 300.0, -385.0);
            let leaf = ellipse(lp, leaf_c, (140.0, 48.0), -0.28 + sway);
            over(
                &mut px,
                mix(green, green_light, 0.2),
                coverage(stem * k * sx.min(sy)),
            );
            let leaf_shade = ((lp.0 - leaf_c.0) / 280.0 + 0.5).clamp(0.0, 1.0);
            over(
                &mut px,
                mix(green, green_light, leaf_shade),
                coverage(leaf * k * sx.min(sy)),
            );

            let body_cov = coverage(body * k * sx.min(sy));
            if body_cov > 0.0 {
                let d = length((lp.0 + 90.0, lp.1 + 110.0)) / 520.0;
                let mut c = if d < 0.45 {
                    mix(red_light, red, d / 0.45)
                } else {
                    mix(red, red_dark, (d - 0.45) / 0.55)
                };
                let gloss = ellipse(lp, (-140.0, -75.0), (76.0, 125.0), 0.49);
                c = mix(c, [255.0; 3], coverage(gloss * k) * 0.36);
                if shine_active {
                    let band = ((lp.0 + lp.1 * 0.6) - shine_pos).abs();
                    c = mix(c, [255.0; 3], (1.0 - band / 70.0).max(0.0) * 0.55);
                }
                over(&mut px, c, body_cov);
            }

            // Wordmark, letter by letter.
            let mask_row = y as i64 - word_top_row;
            if (0..word_rows as i64).contains(&mask_row) {
                let coverage = f32::from(word_mask[mask_row as usize * width + x]) / 255.0;
                if coverage > 0.0 {
                    over(&mut px, text, coverage);
                }
            }

            let px = mix(backdrop, px, fade_out);
            let at = (y * width + x) * 4;
            for (i, channel) in px.iter().enumerate() {
                out[at + i] = (channel * brightness).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    true
}

/// Blits an RGBA frame into BGRX, enlarged by an integer `scale`.
pub fn rgba_to_scaled_bgrx(rgba: &[u8], width: usize, scale: usize) -> Vec<u8> {
    let mut output = Vec::new();
    let _ = rgba_to_scaled_bgrx_into(rgba, width, scale, &mut output);
    output
}

/// Converts/scales into a caller-owned buffer to reuse allocation between frames.
pub fn rgba_to_scaled_bgrx_into(
    rgba: &[u8],
    width: usize,
    scale: usize,
    output: &mut Vec<u8>,
) -> bool {
    let scale = scale.max(1);
    let Some(row_bytes) = width.checked_mul(4).filter(|value| *value > 0) else {
        output.clear();
        return false;
    };
    if !rgba.len().is_multiple_of(row_bytes) {
        output.clear();
        return false;
    }
    let Some(line_width) = row_bytes.checked_mul(scale) else {
        output.clear();
        return false;
    };
    let Some(byte_len) = rgba
        .len()
        .checked_mul(scale)
        .and_then(|value| value.checked_mul(scale))
    else {
        output.clear();
        return false;
    };
    if output.capacity() < byte_len {
        let additional = byte_len.saturating_sub(output.len());
        if output.try_reserve_exact(additional).is_err() {
            output.clear();
            return false;
        }
    }
    output.resize(byte_len, 0xFF);
    for (source_row_index, row) in rgba.chunks_exact(row_bytes).enumerate() {
        for y_repeat in 0..scale {
            let destination_row = (source_row_index * scale + y_repeat) * line_width;
            for (source_x, pixel) in row.chunks_exact(4).enumerate() {
                let destination_x = source_x * scale * 4;
                for x_repeat in 0..scale {
                    let destination = destination_row + destination_x + x_repeat * 4;
                    output[destination..destination + 4]
                        .copy_from_slice(&[pixel[2], pixel[1], pixel[0], 0xFF]);
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 200;
    const H: usize = 240;

    fn at(frame: &[u8], x: usize, y: usize) -> [u8; 3] {
        let i = (y * W + x) * 4;
        [frame[i], frame[i + 1], frame[i + 2]]
    }

    fn lit(frame: &[u8]) -> usize {
        frame
            .chunks_exact(4)
            .filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 30)
            .count()
    }

    #[test]
    fn frames_have_the_requested_size_and_are_opaque() {
        let frame = render_frame(60, W, H);
        assert_eq!(frame.len(), W * H * 4);
        assert!(frame.chunks_exact(4).all(|p| p[3] == 255));
        assert_eq!(render_frame(0, 0, 0).len(), 0);
    }

    #[test]
    fn rendering_is_deterministic_and_clamps_past_the_end() {
        assert_eq!(render_frame(77, W, H), render_frame(77, W, H));
        assert_eq!(
            render_frame(FRAME_COUNT + 50, W, H),
            render_frame(FRAME_COUNT - 1, W, H)
        );
    }

    #[test]
    fn sequence_starts_dark_and_ends_on_the_empty_backdrop() {
        assert_eq!(lit(&render_frame(0, W, H)), 0);
        // The last frame keeps the purple backdrop (no fade to black) but
        // none of the foreground: no red fruit, no white wordmark.
        let last = render_frame(FRAME_COUNT - 1, W, H);
        assert!(lit(&last) > 0, "the hand-off frame is the library backdrop");
        let fruit = |p: [u8; 3]| p[0] > 150 && p[1] < 90;
        let word = |p: [u8; 3]| p[0] > 200 && p[1] > 200;
        assert!(!(0..H).any(|y| (0..W).any(|x| fruit(at(&last, x, y)) || word(at(&last, x, y)))));
    }

    #[test]
    fn fruit_is_off_screen_while_dropping_and_red_once_landed() {
        let early = render_frame(4, W, H);
        let landed = render_frame(70, W, H);
        let red = |p: [u8; 3]| p[0] > 150 && p[1] < 90;
        assert!(!(0..H).any(|y| red(at(&early, W / 2, y))));
        assert!((0..H).any(|y| red(at(&landed, W / 2, y))));
    }

    #[test]
    fn wordmark_appears_after_the_fruit_lands() {
        let before = render_frame(45, W, H);
        let after = render_frame(LOGO_FRAME, W, H);
        let bright = |frame: &[u8]| {
            frame
                .chunks_exact(4)
                .filter(|p| p[0] > 220 && p[1] > 210 && p[2] > 220)
                .count()
        };
        assert!(bright(&after) > bright(&before) + 50);
    }

    #[test]
    fn reusable_render_and_scaling_buffers_keep_their_allocations() {
        let mut rgba = Vec::new();
        assert!(render_frame_into(0, W, H, &mut rgba));
        let rgba_ptr = rgba.as_ptr();
        let rgba_capacity = rgba.capacity();
        for frame in 1..FRAME_COUNT {
            assert!(render_frame_into(frame, W, H, &mut rgba));
        }
        assert_eq!(rgba.as_ptr(), rgba_ptr);
        assert_eq!(rgba.capacity(), rgba_capacity);
        assert_eq!(rgba.len(), W * H * 4);

        let mut bgrx = Vec::new();
        assert!(rgba_to_scaled_bgrx_into(&rgba, W, 2, &mut bgrx));
        let bgrx_ptr = bgrx.as_ptr();
        let bgrx_capacity = bgrx.capacity();
        assert!(rgba_to_scaled_bgrx_into(&rgba, W, 2, &mut bgrx));
        assert_eq!(bgrx.as_ptr(), bgrx_ptr);
        assert_eq!(bgrx.capacity(), bgrx_capacity);
    }

    #[test]
    fn invalid_and_overflowing_surface_sizes_fail_without_panicking() {
        let mut frame = vec![1, 2, 3];
        assert!(!render_frame_into(0, usize::MAX, 2, &mut frame));
        assert!(frame.is_empty());
        assert!(render_frame_into(0, 0, 0, &mut frame));
        assert!(frame.is_empty());
        assert!(!rgba_to_scaled_bgrx_into(&[], 0, 2, &mut frame));
    }

    fn red_rows(frame: &[u8], width: usize, height: usize) -> Vec<usize> {
        (0..height)
            .filter(|&y| {
                (0..width).any(|x| {
                    let i = (y * width + x) * 4;
                    frame[i] > 150 && frame[i + 1] < 90
                })
            })
            .collect()
    }

    #[test]
    fn landscape_layout_keeps_fruit_and_wordmark_inside_the_frame() {
        let (w, h) = (480, 216);
        let frame = render_frame(LOGO_FRAME, w, h);
        let rows = red_rows(&frame, w, h);
        assert!(!rows.is_empty());
        // The fruit must not touch the top edge.
        assert!(rows[0] > 0, "fruit is cut at the top");
        // Bright wordmark pixels must exist and end above the bottom edge.
        let bright: Vec<usize> = (0..h)
            .filter(|&y| {
                (0..w).any(|x| {
                    let i = (y * w + x) * 4;
                    frame[i] > 220 && frame[i + 1] > 210 && frame[i + 2] > 220
                })
            })
            .collect();
        assert!(!bright.is_empty(), "wordmark missing in landscape");
        assert!(*bright.last().unwrap() < h - 1, "wordmark leaves the frame");
    }

    #[test]
    fn logo_is_fully_visible_while_held() {
        let frame = render_frame(LOGO_FRAME, W, H);
        assert!(lit(&frame) > W * H / 2);
    }

    #[test]
    fn elapsed_time_maps_to_frames_and_stops_at_the_end() {
        assert_eq!(frame_for_elapsed_micros(0), 0);
        assert_eq!(frame_for_elapsed_micros(1_000_000), FPS);
        assert_eq!(frame_for_elapsed_micros(u64::MAX), FRAME_COUNT);
    }

    #[test]
    fn scaling_swaps_to_bgrx_and_repeats_pixels() {
        let rgba = [1, 2, 3, 255, 4, 5, 6, 255];
        let out = rgba_to_scaled_bgrx(&rgba, 2, 2);
        assert_eq!(out.len(), 2 * 2 * 2 * 4);
        assert_eq!(&out[0..8], &[3, 2, 1, 255, 3, 2, 1, 255]);
        assert_eq!(&out[16..20], &out[0..4]);
    }
}
