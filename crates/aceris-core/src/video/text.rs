//! Fractional-size typography for the console-style launcher.
//!
//! The older [`super::font`] API sizes text in whole multiples of 10 px,
//! which is too coarse for a polished interface. This module draws at any
//! pixel size with real font weights. Nunito (SIL OFL 1.1, bundled as four
//! static weights) is the default family; Inter and Atkinson Hyperlegible
//! follow the user's typeface preference, and "Aceris Pixel" falls back to
//! Nunito here because the bitmap face has no fractional sizes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use fontdue::{Font, FontSettings, Metrics};

use super::font::{self, Typeface};

/// Font weight for launcher text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Weight {
    #[default]
    Regular,
    Semibold,
    Bold,
    ExtraBold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Face {
    NunitoRegular,
    NunitoSemibold,
    NunitoBold,
    NunitoExtraBold,
    Inter,
    Atkinson,
}

impl Face {
    fn for_weight(weight: Weight) -> (Self, f32) {
        // The second value is a synthetic emboldening offset (in em) used
        // only by the single-instance variable fonts.
        match font::active_typeface() {
            Typeface::Inter => (Self::Inter, synthetic_bold(weight)),
            Typeface::AtkinsonHyperlegible => (Self::Atkinson, synthetic_bold(weight)),
            Typeface::Nunito | Typeface::AcerisPixel => (
                match weight {
                    Weight::Regular => Self::NunitoRegular,
                    Weight::Semibold => Self::NunitoSemibold,
                    Weight::Bold => Self::NunitoBold,
                    Weight::ExtraBold => Self::NunitoExtraBold,
                },
                0.0,
            ),
        }
    }

    fn font(self) -> Option<&'static Font> {
        static FONTS: OnceLock<HashMap<Face, Font>> = OnceLock::new();
        FONTS
            .get_or_init(|| {
                let sources: [(Face, &'static [u8]); 6] = [
                    (
                        Face::NunitoRegular,
                        include_bytes!("../../assets/fonts/Nunito-Regular.ttf"),
                    ),
                    (
                        Face::NunitoSemibold,
                        include_bytes!("../../assets/fonts/Nunito-SemiBold.ttf"),
                    ),
                    (
                        Face::NunitoBold,
                        include_bytes!("../../assets/fonts/Nunito-Bold.ttf"),
                    ),
                    (
                        Face::NunitoExtraBold,
                        include_bytes!("../../assets/fonts/Nunito-ExtraBold.ttf"),
                    ),
                    (
                        Face::Inter,
                        include_bytes!("../../assets/fonts/InterVariable.ttf"),
                    ),
                    (
                        Face::Atkinson,
                        include_bytes!("../../assets/fonts/AtkinsonHyperlegibleNext[wght].ttf"),
                    ),
                ];
                sources
                    .into_iter()
                    .filter_map(|(face, bytes)| {
                        Font::from_bytes(bytes, FontSettings::default())
                            .ok()
                            .map(|font| (face, font))
                    })
                    .collect()
            })
            .get(&self)
    }
}

fn synthetic_bold(weight: Weight) -> f32 {
    match weight {
        Weight::Regular => 0.0,
        Weight::Semibold => 0.025,
        Weight::Bold => 0.04,
        Weight::ExtraBold => 0.055,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: Face,
    character: char,
    /// Pixel size in quarter pixels.
    quarter_pixels: u32,
}

struct Glyph {
    metrics: Metrics,
    coverage: Vec<u8>,
}

fn glyph(face: Face, font: &Font, character: char, px: f32) -> Arc<Glyph> {
    static CACHE: OnceLock<Mutex<HashMap<GlyphKey, Arc<Glyph>>>> = OnceLock::new();
    let key = GlyphKey {
        face,
        character,
        quarter_pixels: (px * 4.0).round() as u32,
    };
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(found) = cache.lock().ok().and_then(|map| map.get(&key).cloned()) {
        return found;
    }
    let (metrics, coverage) = font.rasterize(character, key.quarter_pixels as f32 / 4.0);
    let made = Arc::new(Glyph { metrics, coverage });
    if let Ok(mut map) = cache.lock() {
        if map.len() > 12_000 {
            map.clear();
        }
        map.insert(key, Arc::clone(&made));
    }
    made
}

/// Vertical metrics for a size, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineMetrics {
    pub ascent: f32,
    pub descent: f32,
    /// Height of capital letters (used to centre labels optically).
    pub cap_height: f32,
}

/// Line metrics of the active family at `px`.
pub fn line_metrics(px: f32, weight: Weight) -> LineMetrics {
    let (face, _) = Face::for_weight(weight);
    let Some(font) = face.font() else {
        return LineMetrics {
            ascent: px * 0.8,
            descent: px * 0.2,
            cap_height: px * 0.7,
        };
    };
    let line = font.horizontal_line_metrics(px);
    let cap = font.metrics('H', px);
    LineMetrics {
        ascent: line.map(|m| m.ascent).unwrap_or(px * 0.8),
        descent: line.map(|m| -m.descent).unwrap_or(px * 0.2),
        cap_height: (cap.height as f32).max(px * 0.5),
    }
}

/// Width of `text` at `px` pixels.
pub fn measure(text: &str, px: f32, weight: Weight) -> f32 {
    let (face, bold) = Face::for_weight(weight);
    let Some(font) = face.font() else {
        return text.chars().count() as f32 * px * 0.55;
    };
    let mut width = 0.0;
    let mut previous = None;
    for character in text.chars() {
        if let Some(left) = previous {
            width += font.horizontal_kern(left, character, px).unwrap_or(0.0);
        }
        width += font.metrics(character, px).advance_width + bold * px;
        previous = Some(character);
    }
    width
}

/// Shortens `text` with an ellipsis so it fits `max_width`.
pub fn ellipsize(text: &str, px: f32, weight: Weight, max_width: f32) -> String {
    if measure(text, px, weight) <= max_width {
        return text.to_string();
    }
    let characters: Vec<char> = text.chars().collect();
    let mut keep = characters.len();
    while keep > 0 {
        keep -= 1;
        let candidate: String = characters[..keep].iter().collect::<String>();
        let candidate = format!("{}…", candidate.trim_end());
        if measure(&candidate, px, weight) <= max_width {
            return candidate;
        }
    }
    "…".to_string()
}

/// Splits `text` into at most `max_lines` lines no wider than `max_width`;
/// the last line is ellipsized when text remains.
pub fn wrap(text: &str, px: f32, weight: Weight, max_width: f32, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if measure(&candidate, px, weight) <= max_width || current.is_empty() {
            current = candidate;
            index += 1;
        } else {
            lines.push(std::mem::take(&mut current));
            if lines.len() == max_lines {
                break;
            }
        }
    }
    if lines.len() < max_lines && !current.is_empty() {
        lines.push(current);
    } else if index < words.len() || lines.len() > max_lines {
        lines.truncate(max_lines);
    }
    if index < words.len() {
        if let Some(last) = lines.last_mut() {
            let rest = words[index..].join(" ");
            *last = ellipsize(&format!("{last} {rest}"), px, weight, max_width);
        }
    }
    for line in &mut lines {
        if measure(line, px, weight) > max_width {
            *line = ellipsize(line, px, weight, max_width);
        }
    }
    lines
}

/// Optional clip rectangle in physical pixels: (x0, y0, x1, y1).
pub type Clip = Option<(f32, f32, f32, f32)>;

/// Draws `text` with its baseline at `baseline` (physical pixels) and
/// returns the advance. `alpha` scales the coverage.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    baseline: f32,
    text: &str,
    px: f32,
    weight: Weight,
    color: [u8; 3],
    alpha: f32,
    clip: Clip,
) -> f32 {
    if frame.len() < width * height * 4 || px <= 0.5 || alpha <= 0.0 {
        return 0.0;
    }
    let (face, bold) = Face::for_weight(weight);
    let Some(font) = face.font() else {
        return 0.0;
    };
    let (cx0, cy0, cx1, cy1) = clip.unwrap_or((0.0, 0.0, width as f32, height as f32));
    let (cx0, cy0) = (cx0.max(0.0) as i32, cy0.max(0.0) as i32);
    let (cx1, cy1) = (
        (cx1.min(width as f32)) as i32,
        (cy1.min(height as f32)) as i32,
    );
    let extra = (bold * px).max(0.0);
    let passes = if extra > 0.05 { 2 } else { 1 };
    let alpha = alpha.min(1.0);
    let mut cursor = x;
    let mut previous = None;
    for character in text.chars() {
        if let Some(left) = previous {
            cursor += font.horizontal_kern(left, character, px).unwrap_or(0.0);
        }
        let glyph = glyph(face, font, character, px);
        let metrics = glyph.metrics;
        if metrics.width > 0 {
            let top = (baseline - metrics.ymin as f32 - metrics.height as f32).round() as i32;
            for pass in 0..passes {
                let left = (cursor + metrics.xmin as f32 + pass as f32 * extra).round() as i32;
                for row in 0..metrics.height {
                    let py = top + row as i32;
                    if py < cy0 || py >= cy1 {
                        continue;
                    }
                    for column in 0..metrics.width {
                        let px_x = left + column as i32;
                        if px_x < cx0 || px_x >= cx1 {
                            continue;
                        }
                        let coverage = glyph.coverage[row * metrics.width + column];
                        if coverage == 0 {
                            continue;
                        }
                        let a = f32::from(coverage) / 255.0 * alpha;
                        let at = (py as usize * width + px_x as usize) * 4;
                        for channel in 0..3 {
                            let dst = f32::from(frame[at + channel]);
                            frame[at + channel] =
                                (dst + (f32::from(color[channel]) - dst) * a).round() as u8;
                        }
                        frame[at + 3] = 255;
                    }
                }
            }
        }
        cursor += metrics.advance_width + extra;
        previous = Some(character);
    }
    cursor - x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nunito_weights_are_bundled_and_heavier_weights_are_wider() {
        for face in [
            Face::NunitoRegular,
            Face::NunitoSemibold,
            Face::NunitoBold,
            Face::NunitoExtraBold,
            Face::Inter,
            Face::Atkinson,
        ] {
            assert!(face.font().is_some(), "{face:?} should parse");
        }
        let regular = Face::NunitoRegular.font().unwrap();
        for character in ['A', 'ç', 'ã', 'é', 'ñ', '¿', '•', '…'] {
            assert!(regular.has_glyph(character), "Nunito lacks {character:?}");
        }
        assert!(
            Face::NunitoExtraBold
                .font()
                .unwrap()
                .metrics('m', 40.0)
                .advance_width
                > regular.metrics('m', 40.0).advance_width
        );
    }

    #[test]
    fn fractional_sizes_measure_monotonically() {
        let a = measure("Pokémon Ultra Sun", 17.0, Weight::Bold);
        let b = measure("Pokémon Ultra Sun", 17.5, Weight::Bold);
        let c = measure("Pokémon Ultra Sun", 18.0, Weight::Bold);
        assert!(a < b && b < c, "{a} {b} {c}");
    }

    #[test]
    fn draw_respects_clip_and_returns_advance() {
        let (w, h) = (120usize, 40usize);
        let mut frame = vec![0u8; w * h * 4];
        let advance = draw(
            &mut frame,
            w,
            h,
            4.0,
            30.0,
            "Aceris",
            24.0,
            Weight::Bold,
            [255, 255, 255],
            1.0,
            Some((0.0, 0.0, 40.0, 40.0)),
        );
        assert!((advance - measure("Aceris", 24.0, Weight::Bold)).abs() < 0.5);
        let lit_outside = (0..h).any(|y| (40..w).any(|x| frame[(y * w + x) * 4] > 0));
        assert!(!lit_outside);
        let lit_inside = (0..h).any(|y| (0..40).any(|x| frame[(y * w + x) * 4] > 0));
        assert!(lit_inside);
    }

    #[test]
    fn wrap_and_ellipsize_fit_the_width() {
        let lines = wrap(
            "The Legend of a Very Long Adventure Title Edition",
            20.0,
            Weight::Bold,
            160.0,
            2,
        );
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|line| measure(line, 20.0, Weight::Bold) <= 160.0)
        );
        assert!(lines[1].ends_with('…'));
        assert_eq!(ellipsize("Short", 20.0, Weight::Regular, 500.0), "Short");
    }
}
