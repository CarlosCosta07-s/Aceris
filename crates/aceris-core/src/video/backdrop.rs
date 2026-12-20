//! Procedural animated backgrounds for the launcher.
//!
//! Every style is generated from a handful of sine waves and soft discs, so
//! nothing is shipped as an asset. Frames are computed at a quarter of the
//! output resolution and upsampled bilinearly; the shapes are all low
//! frequency, so no detail is lost and a 2400x1080 phone screen stays cheap.

/// Selectable background styles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackdropStyle {
    /// Vertical theme gradient with a slowly drifting glow.
    #[default]
    Gradient,
    /// Soft flowing light ribbons.
    Aurora,
    /// Layered rolling waves rising from the bottom edge.
    Waves,
    /// Translucent discs floating upward.
    Bubbles,
    /// A twinkling night sky.
    Stars,
    /// A user-supplied picture or animation (drawn by the caller).
    Wallpaper,
    /// A flat surface with no decoration.
    Plain,
}

impl BackdropStyle {
    pub const ALL: [Self; 7] = [
        Self::Gradient,
        Self::Aurora,
        Self::Waves,
        Self::Bubbles,
        Self::Stars,
        Self::Wallpaper,
        Self::Plain,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Gradient => "gradient",
            Self::Aurora => "aurora",
            Self::Waves => "waves",
            Self::Bubbles => "bubbles",
            Self::Stars => "stars",
            Self::Wallpaper => "wallpaper",
            Self::Plain => "plain",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|style| style.id() == id)
    }

    pub fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|style| *style == self)
            .unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Whether the style changes over time.
    pub const fn is_animated(self) -> bool {
        matches!(
            self,
            Self::Gradient | Self::Aurora | Self::Waves | Self::Bubbles | Self::Stars
        )
    }
}

/// Colours a style is painted with, as 0..255 floats.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub top: [f32; 3],
    pub bottom: [f32; 3],
    pub accent: [f32; 3],
    pub highlight: [f32; 3],
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn add(c: &mut [f32; 3], with: [f32; 3], amount: f32) {
    for channel in 0..3 {
        c[channel] += (with[channel] - c[channel]) * amount.clamp(0.0, 1.0);
    }
}

fn hash(n: u32) -> f32 {
    let mut x = n.wrapping_mul(0x9E37_79B1) ^ 0x85EB_CA6B;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    x = x.wrapping_mul(0x297A_2D39);
    x ^= x >> 15;
    (x & 0xFFFF) as f32 / 65_535.0
}

fn base(palette: &Palette, v: f32) -> [f32; 3] {
    mix(palette.top, palette.bottom, v.clamp(0.0, 1.0))
}

fn gradient_pixel(palette: &Palette, u: f32, v: f32, t: f32) -> [f32; 3] {
    let mut c = base(palette, v);
    let (gx, gy) = (
        0.5 + 0.28 * (t * 0.21).sin(),
        0.28 + 0.12 * (t * 0.17).cos(),
    );
    let d = ((u - gx) * 1.6).powi(2) + (v - gy).powi(2);
    add(&mut c, palette.accent, (-d * 5.0).exp() * 0.22);
    c
}

fn aurora_pixel(palette: &Palette, u: f32, v: f32, t: f32) -> [f32; 3] {
    let mut c = base(palette, v);
    for band in 0..3 {
        let b = band as f32;
        let centre = 0.30 + b * 0.17 + 0.06 * (t * (0.23 + b * 0.07) + b * 2.1).sin();
        let warp = 0.09 * (u * (4.0 + b) + t * (0.31 + b * 0.09) + b).sin()
            + 0.04 * (u * 9.0 - t * 0.4).sin();
        let d = (v - centre - warp) / (0.11 + 0.02 * b);
        let colour = if band == 1 {
            palette.highlight
        } else {
            palette.accent
        };
        add(&mut c, colour, (-d * d).exp() * (0.30 - b * 0.05));
    }
    c
}

fn waves_pixel(palette: &Palette, u: f32, v: f32, t: f32) -> [f32; 3] {
    let mut c = base(palette, v * 0.8);
    for layer in 0..3 {
        let l = layer as f32;
        let level = 0.62 + l * 0.12;
        let surface = level
            + 0.035 * (u * (5.0 - l) * std::f32::consts::PI + t * (0.5 + l * 0.2) + l * 1.7).sin()
            + 0.015 * (u * 11.0 + t * 0.8 + l).sin();
        if v > surface {
            let depth = ((v - surface) * 6.0).min(1.0);
            let colour = if layer == 1 {
                palette.highlight
            } else {
                palette.accent
            };
            add(&mut c, colour, (0.20 - l * 0.04) * (0.55 + 0.45 * depth));
        }
        // A thin bright crest on every wave.
        let crest = (-((v - surface) / 0.006).powi(2)).exp();
        add(&mut c, [255.0; 3], crest * 0.16);
    }
    c
}

fn bubbles_pixel(palette: &Palette, u: f32, v: f32, t: f32, aspect: f32) -> [f32; 3] {
    let mut c = base(palette, v);
    for index in 0..14u32 {
        let seed = |salt: u32| hash(index * 7 + salt);
        let radius = 0.04 + seed(1) * 0.10;
        let speed = 0.012 + seed(2) * 0.03;
        let progress = (t * speed + seed(3)).fract();
        let cy = 1.15 - progress * (1.3 + radius);
        let cx = seed(4) + 0.03 * (t * 0.4 + index as f32).sin();
        let d = (((u - cx) * aspect).powi(2) + (v - cy).powi(2)).sqrt();
        let edge = (radius - d) / 0.006;
        if edge > -1.0 {
            let colour = if index % 3 == 0 {
                palette.highlight
            } else {
                palette.accent
            };
            let fill = edge.clamp(0.0, 1.0) * 0.10;
            let rim = (-((d - radius) / 0.008).powi(2)).exp() * 0.12;
            add(&mut c, colour, fill + rim);
        }
    }
    c
}

fn stars_pixel(palette: &Palette, u: f32, v: f32, t: f32, aspect: f32) -> [f32; 3] {
    let mut c = base(palette, v);
    add(&mut c, palette.accent, (1.0 - v).powi(3) * 0.05);
    // 120 stars on a hashed grid: each cell holds at most one.
    let (cols, rows) = (16.0, 9.0);
    let (gx, gy) = (u * cols, v * rows);
    let (cell_x, cell_y) = (gx.floor(), gy.floor());
    for dy in -1..=1 {
        for dx in -1..=1 {
            let (cx, cy) = (cell_x + dx as f32, cell_y + dy as f32);
            let id = (cx as i32 * 73 + cy as i32 * 151) as u32;
            if hash(id) < 0.35 {
                continue;
            }
            let (sx, sy) = (cx + hash(id + 1), cy + hash(id + 2));
            let d = (((gx - sx) / cols * aspect).powi(2) + ((gy - sy) / rows).powi(2)).sqrt();
            let twinkle = 0.55
                + 0.45
                    * (t * (0.8 + hash(id + 3) * 1.6) + hash(id + 4) * std::f32::consts::TAU).sin();
            let size = 0.0035 + hash(id + 5) * 0.004;
            add(
                &mut c,
                [255.0; 3],
                (-(d / size).powi(2)).exp() * twinkle * 0.9,
            );
        }
    }
    c
}

/// Paints `style` over the whole `frame` (RGBA8, `width` x `height`) at time `t`
/// in seconds. `Wallpaper` and `Plain` paint the base surface only.
pub fn render(
    frame: &mut [u8],
    width: usize,
    height: usize,
    style: BackdropStyle,
    palette: &Palette,
    t: f32,
) {
    if width == 0 || height == 0 || frame.len() < width * height * 4 {
        return;
    }
    let lw = (width / 4).clamp(16, 640);
    let lh = (height / 4).clamp(9, 360);
    let aspect = width as f32 / height as f32;
    let mut low = vec![[0f32; 3]; lw * lh];
    for y in 0..lh {
        let v = (y as f32 + 0.5) / lh as f32;
        for x in 0..lw {
            let u = (x as f32 + 0.5) / lw as f32;
            low[y * lw + x] = match style {
                BackdropStyle::Gradient => gradient_pixel(palette, u, v, t),
                BackdropStyle::Aurora => aurora_pixel(palette, u, v, t),
                BackdropStyle::Waves => waves_pixel(palette, u, v, t),
                BackdropStyle::Bubbles => bubbles_pixel(palette, u, v, t, aspect),
                BackdropStyle::Stars => stars_pixel(palette, u, v, t, aspect),
                BackdropStyle::Wallpaper => base(palette, v),
                BackdropStyle::Plain => palette.bottom,
            };
        }
    }
    // Bilinear upsample; the gradient is smooth, so this is exact enough.
    let sx = lw as f32 / width as f32;
    let sy = lh as f32 / height as f32;
    for y in 0..height {
        let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (lh - 1) as f32);
        let (y0, ty) = (fy.floor() as usize, fy.fract());
        let y1 = (y0 + 1).min(lh - 1);
        for x in 0..width {
            let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (lw - 1) as f32);
            let (x0, tx) = (fx.floor() as usize, fx.fract());
            let x1 = (x0 + 1).min(lw - 1);
            let at = (y * width + x) * 4;
            for channel in 0..3 {
                let top = low[y0 * lw + x0][channel] * (1.0 - tx) + low[y0 * lw + x1][channel] * tx;
                let bottom =
                    low[y1 * lw + x0][channel] * (1.0 - tx) + low[y1 * lw + x1][channel] * tx;
                frame[at + channel] =
                    (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
            }
            frame[at + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PALETTE: Palette = Palette {
        top: [74.0, 28.0, 94.0],
        bottom: [20.0, 8.0, 36.0],
        accent: [229.0, 23.0, 63.0],
        highlight: [76.0, 175.0, 80.0],
    };

    fn frame(style: BackdropStyle, t: f32) -> Vec<u8> {
        let mut buffer = vec![0u8; 160 * 90 * 4];
        render(&mut buffer, 160, 90, style, &PALETTE, t);
        buffer
    }

    #[test]
    fn style_ids_round_trip_and_cycle_through_all_styles() {
        let mut style = BackdropStyle::Gradient;
        for _ in 0..BackdropStyle::ALL.len() {
            assert_eq!(BackdropStyle::from_id(style.id()), Some(style));
            style = style.next();
        }
        assert_eq!(style, BackdropStyle::Gradient);
        assert_eq!(BackdropStyle::from_id("nope"), None);
    }

    #[test]
    fn every_style_paints_an_opaque_frame() {
        for style in BackdropStyle::ALL {
            let buffer = frame(style, 1.0);
            assert!(
                buffer.chunks_exact(4).all(|pixel| pixel[3] == 255),
                "{style:?}"
            );
            assert!(buffer.iter().any(|value| *value != 0), "{style:?}");
        }
    }

    #[test]
    fn animated_styles_change_over_time_and_static_ones_do_not() {
        for style in BackdropStyle::ALL {
            let (early, late) = (frame(style, 0.0), frame(style, 7.0));
            assert_eq!(early != late, style.is_animated(), "{style:?}");
        }
    }

    #[test]
    fn plain_is_a_single_flat_colour() {
        let buffer = frame(BackdropStyle::Plain, 0.0);
        assert!(
            buffer
                .chunks_exact(4)
                .all(|pixel| pixel[..3] == buffer[..3])
        );
    }

    #[test]
    fn rendering_tolerates_tiny_and_empty_buffers() {
        let mut tiny = vec![0u8; 4 * 4 * 4];
        render(&mut tiny, 4, 4, BackdropStyle::Aurora, &PALETTE, 0.5);
        render(&mut [], 0, 0, BackdropStyle::Stars, &PALETTE, 0.5);
    }
}
