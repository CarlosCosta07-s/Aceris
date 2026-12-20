//! Console-style launcher surfaces: the Home shelf and the folder browser.
//!
//! Everything here is drawn procedurally in Rust with anti-aliased signed
//! distance shapes and the original Aceris Round typeface. Colours come only
//! from `aceris_common::brand`. The module owns rendering and geometry; state,
//! persistence and filesystem access stay in [`super::library`].
//!
//! Coordinates are logical units of the shared responsive viewport (1000
//! units across in landscape); [`Canvas`] converts them to physical pixels.

use aceris_common::brand;

use super::vector_font::Weight;

/// Maps the layout weights used by this module onto the bundled Nunito faces.
fn ui_weight(weight: Weight) -> super::text::Weight {
    match weight {
        Weight::Light | Weight::Regular => super::text::Weight::Regular,
        Weight::Medium | Weight::Semibold => super::text::Weight::Semibold,
        Weight::Bold => super::text::Weight::Bold,
    }
}

/// The device the person is currently using, which decides how command hints
/// are drawn: controller face buttons, keyboard keys or tappable buttons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMethod {
    #[default]
    Keyboard,
    Gamepad,
    /// A desktop pointer or mouse click. Uses the same action pills as touch.
    Mouse,
    Touch,
}

/// A command that can be shown in the bottom hint strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintAction {
    /// Primary action (launch, open folder, select).
    Confirm,
    /// Back / parent folder.
    Back,
    /// Toggle favourite.
    Favorite,
    /// Pin or unpin the current folder.
    Pin,
    /// Open options / settings.
    Options,
    /// Toggle grid and list presentation.
    View,
}

impl HintAction {
    /// Glyph label for a controller face button.
    pub const fn gamepad_label(self) -> &'static str {
        match self {
            Self::Confirm => "A",
            Self::Back => "B",
            Self::Favorite => "X",
            Self::Pin => "Y",
            Self::Options => "+",
            Self::View => "−",
        }
    }

    /// Key cap label for the desktop keyboard binding.
    pub const fn keyboard_label(self) -> &'static str {
        match self {
            Self::Confirm => "Enter",
            Self::Back => "Esc",
            Self::Favorite => "F",
            Self::Pin => "P",
            Self::Options => "O",
            Self::View => "V",
        }
    }

    /// Keyboard character that triggers this action (besides Enter/Esc).
    pub const fn keyboard_char(self) -> Option<char> {
        match self {
            Self::Favorite => Some('f'),
            Self::Pin => Some('p'),
            Self::Options => Some('o'),
            Self::View => Some('v'),
            Self::Confirm | Self::Back => None,
        }
    }
}

/// One entry of the hint strip.
#[derive(Clone, Debug, PartialEq)]
pub struct Hint {
    pub action: HintAction,
    pub label: String,
}

impl Hint {
    pub fn new(action: HintAction, label: impl Into<String>) -> Self {
        Self {
            action,
            label: label.into(),
        }
    }
}

/// Clock and battery information supplied by the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemStatus {
    /// Pre-formatted local time, such as `"20:33"`.
    pub clock: Option<String>,
    /// Battery charge in percent and whether it is charging.
    pub battery: Option<(u8, bool)>,
}

// ---------------------------------------------------------------------------
// Geometry shared by rendering and hit-testing
// ---------------------------------------------------------------------------

/// Landscape Home and browser geometry, transcribed from the approved concept.
pub mod geometry {
    use aceris_common::ui;

    /// Width of the left navigation rail.
    pub const RAIL_WIDTH: f32 = 76.0;
    pub const RAIL_CENTER_X: f32 = RAIL_WIDTH * 0.5;
    pub const AVATAR_CENTER_Y: f32 = 37.0;
    pub const AVATAR_RADIUS: f32 = 21.0;
    pub const RAIL_ICON_RADIUS: f32 = 19.5;
    /// Number of rail destinations below the avatar (power excluded).
    pub const RAIL_ITEMS: usize = 5;

    /// Centre of rail item `index` (`RAIL_ITEMS` is the power button).
    pub fn rail_item_center_y(index: usize, logical_height: f32) -> f32 {
        if index == RAIL_ITEMS {
            ui::home::sidebar_power_center_y(logical_height)
        } else {
            ui::home::sidebar_item_center_y(index, logical_height)
        }
    }

    pub fn rail_item_at(y: f32, logical_height: f32) -> Option<usize> {
        (0..=RAIL_ITEMS).find(|index| {
            let center = rail_item_center_y(*index, logical_height);
            (center - 25.0..center + 25.0).contains(&y)
        })
    }

    pub const SHELF_X: f32 = 106.0;
    pub const CARD_WIDTH: f32 = 180.0;
    pub const CARD_GAP: f32 = 16.0;
    pub const CARD_STEP: f32 = CARD_WIDTH + CARD_GAP;
    /// Focused cards grow by this factor, as in the concept.
    pub const FOCUS_GROWTH: f32 = 1.095;
    pub const VISIBLE_CARDS: usize = 5;

    pub fn card_height(logical_height: f32) -> f32 {
        (logical_height * 0.472).clamp(170.0, 300.0)
    }

    pub fn shelf_center_y(logical_height: f32) -> f32 {
        if logical_height < 480.0 {
            logical_height * 0.58
        } else {
            logical_height * 0.598
        }
    }

    /// Unfocused card rectangle for visible slot `slot`.
    pub fn card_rect(slot: usize, logical_height: f32) -> (f32, f32, f32, f32) {
        let h = card_height(logical_height);
        (
            SHELF_X + slot as f32 * CARD_STEP,
            shelf_center_y(logical_height) - h * 0.5,
            CARD_WIDTH,
            h,
        )
    }

    pub fn focused_card_rect(slot: usize, logical_height: f32) -> (f32, f32, f32, f32) {
        let (x, y, w, h) = card_rect(slot, logical_height);
        let (fw, fh) = (w * FOCUS_GROWTH, h * FOCUS_GROWTH);
        (x - (fw - w) * 0.5, y - (fh - h) * 0.5, fw, fh)
    }

    pub fn shelf_slot_at(x: f32, y: f32, logical_height: f32) -> Option<usize> {
        (0..VISIBLE_CARDS).find(|slot| {
            let (cx, cy, w, h) = focused_card_rect(*slot, logical_height);
            (cx..cx + w).contains(&x) && (cy..cy + h).contains(&y)
        })
    }

    pub fn title_center_y(logical_height: f32) -> f32 {
        if logical_height < 480.0 { 62.0 } else { 86.0 }
    }

    pub fn hint_baseline_y(logical_height: f32) -> f32 {
        logical_height - 38.0
    }

    /// Browser toolbar (path bar and buttons).
    pub const TOOLBAR_TOP: f32 = 62.0;
    pub const TOOLBAR_HEIGHT: f32 = 40.0;
    pub const BROWSER_LEFT: f32 = 98.0;
    pub const BROWSER_RIGHT: f32 = 978.0;
    pub const GRID_TOP: f32 = 120.0;
    pub const GRID_COLUMNS: usize = 5;
    pub const GRID_GAP: f32 = 14.0;
    pub const LIST_ROW_HEIGHT: f32 = 50.0;

    pub fn grid_tile_width() -> f32 {
        (BROWSER_RIGHT - BROWSER_LEFT - GRID_GAP * (GRID_COLUMNS as f32 - 1.0))
            / GRID_COLUMNS as f32
    }

    pub fn grid_tile_height(logical_height: f32) -> f32 {
        let available = hint_baseline_y(logical_height) - 30.0 - GRID_TOP;
        ((available - GRID_GAP) * 0.5).clamp(120.0, 200.0)
    }

    pub fn grid_visible_rows(logical_height: f32) -> usize {
        let available = hint_baseline_y(logical_height) - 24.0 - GRID_TOP;
        ((available + GRID_GAP) / (grid_tile_height(logical_height) + GRID_GAP))
            .floor()
            .max(1.0) as usize
    }

    pub fn list_visible_rows(logical_height: f32) -> usize {
        let available = hint_baseline_y(logical_height) - 24.0 - GRID_TOP;
        (available / LIST_ROW_HEIGHT).floor().max(1.0) as usize
    }

    pub fn grid_tile_rect(visible_index: usize, logical_height: f32) -> (f32, f32, f32, f32) {
        let (w, h) = (grid_tile_width(), grid_tile_height(logical_height));
        let column = visible_index % GRID_COLUMNS;
        let row = visible_index / GRID_COLUMNS;
        (
            BROWSER_LEFT + column as f32 * (w + GRID_GAP),
            GRID_TOP + row as f32 * (h + GRID_GAP),
            w,
            h,
        )
    }

    pub fn list_row_rect(visible_index: usize) -> (f32, f32, f32, f32) {
        (
            BROWSER_LEFT,
            GRID_TOP + visible_index as f32 * LIST_ROW_HEIGHT,
            BROWSER_RIGHT - BROWSER_LEFT,
            LIST_ROW_HEIGHT - 6.0,
        )
    }
}

/// Toolbar buttons of the folder browser, in focus order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserButton {
    Home,
    Up,
    Pin,
    Browse,
}

impl BrowserButton {
    pub const ALL: [Self; 4] = [Self::Home, Self::Up, Self::Pin, Self::Browse];

    fn label(self, pinned: bool) -> &'static str {
        match self {
            Self::Home => "Início",
            Self::Up => "Acima",
            Self::Pin if pinned => "Desafixar",
            Self::Pin => "Fixar pasta",
            Self::Browse => "Procurar…",
        }
    }
}

const TOOLBAR_BUTTON_HEIGHT: f32 = 32.0;
const TOOLBAR_FONT: f32 = 14.0;

/// Rectangles of the toolbar buttons, right-aligned in the path bar.
pub fn browser_button_rects(pinned: bool) -> Vec<(BrowserButton, (f32, f32, f32, f32))> {
    let mut right = geometry::BROWSER_RIGHT - 4.0;
    let y = geometry::TOOLBAR_TOP + (geometry::TOOLBAR_HEIGHT - TOOLBAR_BUTTON_HEIGHT) * 0.5;
    let mut rects = Vec::new();
    for button in BrowserButton::ALL.iter().rev() {
        let text = Canvas::measure(TOOLBAR_FONT, Weight::Medium, button.label(pinned));
        let w = text + 44.0;
        right -= w;
        rects.push((*button, (right, y, w, TOOLBAR_BUTTON_HEIGHT)));
        right -= 6.0;
    }
    rects.reverse();
    rects
}

/// Layout of the hint strip: one rectangle (x, y, w, h) per hint.
pub fn hint_rects(
    hints: &[Hint],
    input: InputMethod,
    logical_height: f32,
) -> Vec<(f32, f32, f32, f32)> {
    const FONT: f32 = 15.0;
    let baseline = geometry::hint_baseline_y(logical_height);
    let mut right = 980.0;
    let mut rects = vec![(0.0, 0.0, 0.0, 0.0); hints.len()];
    for (index, hint) in hints.iter().enumerate().rev() {
        let label = Canvas::measure(FONT, Weight::Regular, &hint.label);
        let w = match input {
            InputMethod::Gamepad => 22.0 + label,
            InputMethod::Keyboard => key_cap_width(hint.action.keyboard_label()) + 8.0 + label,
            InputMethod::Mouse | InputMethod::Touch => label + 36.0,
        };
        let pointer_hints = matches!(input, InputMethod::Mouse | InputMethod::Touch);
        let h = if pointer_hints { 38.0 } else { 26.0 };
        right -= w;
        rects[index] = (right, baseline - h * 0.5 - 5.0, w, h);
        right -= if pointer_hints { 10.0 } else { 26.0 };
    }
    rects
}

fn key_cap_width(label: &str) -> f32 {
    (Canvas::measure(11.5, Weight::Semibold, label) + 12.0).max(22.0)
}

pub fn hint_at(
    hints: &[Hint],
    input: InputMethod,
    logical_height: f32,
    x: f32,
    y: f32,
) -> Option<usize> {
    hint_rects(hints, input, logical_height)
        .iter()
        .position(|&(rx, ry, w, h)| {
            (rx - 6.0..rx + w + 6.0).contains(&x) && (ry - 6.0..ry + h + 6.0).contains(&y)
        })
}

// ---------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------

type Rgb = [f32; 3];

fn rgbf(color: u32) -> Rgb {
    [
        ((color >> 16) & 0xFF) as f32,
        ((color >> 8) & 0xFF) as f32,
        (color & 0xFF) as f32,
    ]
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn to_u8(c: Rgb) -> [u8; 3] {
    [
        c[0].round().clamp(0.0, 255.0) as u8,
        c[1].round().clamp(0.0, 255.0) as u8,
        c[2].round().clamp(0.0, 255.0) as u8,
    ]
}

fn rounded_box_sdf(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.min(hw).min(hh).max(0.0);
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

fn segment_sdf(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (bax, bay) = (b.0 - a.0, b.1 - a.1);
    let (pax, pay) = (px - a.0, py - a.1);
    let len = bax * bax + bay * bay;
    let h = if len > 0.0 {
        ((pax * bax + pay * bay) / len).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((pax - bax * h).powi(2) + (pay - bay * h).powi(2)).sqrt()
}

/// Physical RGBA8 surface addressed in logical units.
pub struct Canvas<'a> {
    pub frame: &'a mut [u8],
    pub width: usize,
    pub height: usize,
    /// Physical pixels per logical unit.
    pub scale: f32,
    /// Optional clip rectangle in physical pixels (x0, y0, x1, y1).
    clip: Option<(f32, f32, f32, f32)>,
    /// Highlight colour for focus rings and selection markers.
    pub accent: u32,
    /// Global opacity multiplier for page entrance fades (1.0 = untouched).
    pub alpha_scale: f32,
}

impl<'a> Canvas<'a> {
    pub fn new(frame: &'a mut [u8], width: usize, height: usize, scale: f32) -> Self {
        Self {
            frame,
            width,
            height,
            scale,
            clip: None,
            accent: brand::ACCENT_RED_LIGHT,
            alpha_scale: 1.0,
        }
    }

    pub fn logical_height(&self) -> f32 {
        self.height as f32 / self.scale
    }

    fn bounds(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> (usize, usize, usize, usize) {
        let (mut x0, mut y0, mut x1, mut y1) = (x0, y0, x1, y1);
        if let Some((cx0, cy0, cx1, cy1)) = self.clip {
            x0 = x0.max(cx0);
            y0 = y0.max(cy0);
            x1 = x1.min(cx1);
            y1 = y1.min(cy1);
        }
        let xa = x0.floor().max(0.0) as usize;
        let ya = y0.floor().max(0.0) as usize;
        let xb = (x1.ceil().max(0.0) as usize).min(self.width);
        let yb = (y1.ceil().max(0.0) as usize).min(self.height);
        (xa, ya, xb, yb)
    }

    #[inline]
    fn blend(&mut self, x: usize, y: usize, color: Rgb, alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let at = (y * self.width + x) * 4;
        let a = (alpha * self.alpha_scale).min(1.0);
        for c in 0..3 {
            let dst = self.frame[at + c] as f32;
            self.frame[at + c] = (dst + (color[c] - dst) * a).round().clamp(0.0, 255.0) as u8;
        }
        self.frame[at + 3] = 255;
    }

    /// Generic shape fill: `shade(px, py) -> Option<(color, coverage)>` over a
    /// logical bounding box.
    fn shade(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        mut shader: impl FnMut(f32, f32) -> Option<(Rgb, f32)>,
    ) {
        let s = self.scale;
        let (xa, ya, xb, yb) = self.bounds(
            x * s - 1.0,
            y * s - 1.0,
            (x + w) * s + 1.0,
            (y + h) * s + 1.0,
        );
        for py in ya..yb {
            for px in xa..xb {
                if let Some((color, alpha)) = shader(px as f32 + 0.5, py as f32 + 0.5) {
                    self.blend(px, py, color, alpha);
                }
            }
        }
    }

    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, color: u32, alpha: f32) {
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let c = rgbf(color);
        self.shade(x, y, w, h, |px, py| {
            let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            (cov > 0.0).then_some((c, cov * alpha))
        });
    }

    /// Rounded rectangle with a vertical gradient.
    #[allow(clippy::too_many_arguments)]
    pub fn rect_vgradient(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        top: Rgb,
        bottom: Rgb,
        alpha: f32,
    ) {
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let (y0, y1) = (y * s, (y + h) * s);
        self.shade(x, y, w, h, |px, py| {
            let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            (cov > 0.0).then(|| {
                (
                    mix(top, bottom, (py - y0) / (y1 - y0).max(1.0)),
                    cov * alpha,
                )
            })
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ring(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        thickness: f32,
        color: u32,
        alpha: f32,
    ) {
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let half = thickness * s * 0.5;
        let c = rgbf(color);
        let pad = thickness;
        self.shade(x - pad, y - pad, w + pad * 2.0, h + pad * 2.0, |px, py| {
            let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r).abs() - half;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            (cov > 0.0).then_some((c, cov * alpha))
        });
    }

    /// Soft drop shadow below a rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    pub fn shadow(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        blur: f32,
        offset_y: f32,
        alpha: f32,
    ) {
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5 + offset_y) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let b = (blur * s).max(1.0);
        let c = rgbf(brand::SURFACE_SHADOW);
        self.shade(
            x - blur,
            y - blur + offset_y,
            w + blur * 2.0,
            h + blur * 2.0,
            |px, py| {
                let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r);
                let t = (1.0 - (d / b + 0.35)).clamp(0.0, 1.0);
                let a = t * t * (3.0 - 2.0 * t) * alpha;
                (a > 0.0).then_some((c, a))
            },
        );
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, color: u32, alpha: f32) {
        self.rect(cx - r, cy - r, r * 2.0, r * 2.0, r, color, alpha);
    }

    pub fn circle_rgb(&mut self, cx: f32, cy: f32, r: f32, color: Rgb, alpha: f32) {
        let s = self.scale;
        let (pcx, pcy, pr) = (cx * s, cy * s, r * s);
        self.shade(cx - r, cy - r, r * 2.0, r * 2.0, |px, py| {
            let d = ((px - pcx).powi(2) + (py - pcy).powi(2)).sqrt() - pr;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            (cov > 0.0).then_some((color, cov * alpha))
        });
    }

    /// Round-capped polyline stroke.
    pub fn polyline(&mut self, points: &[(f32, f32)], width: f32, color: u32, alpha: f32) {
        if points.is_empty() {
            return;
        }
        let s = self.scale;
        let pts: Vec<(f32, f32)> = points.iter().map(|p| (p.0 * s, p.1 * s)).collect();
        let half = (width * s * 0.5).max(0.55);
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in points {
            x0 = x0.min(p.0);
            y0 = y0.min(p.1);
            x1 = x1.max(p.0);
            y1 = y1.max(p.1);
        }
        let c = rgbf(color);
        let pad = width;
        let segs: Vec<((f32, f32), (f32, f32))> = if pts.len() == 1 {
            vec![(pts[0], pts[0])]
        } else {
            pts.windows(2).map(|w| (w[0], w[1])).collect()
        };
        self.shade(
            x0 - pad,
            y0 - pad,
            x1 - x0 + pad * 2.0,
            y1 - y0 + pad * 2.0,
            |px, py| {
                let mut d = f32::MAX;
                for &(a, b) in &segs {
                    d = d.min(segment_sdf(px, py, a, b));
                }
                let cov = (0.5 - (d - half)).clamp(0.0, 1.0);
                (cov > 0.0).then_some((c, cov * alpha))
            },
        );
    }

    pub fn arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        from_deg: f32,
        to_deg: f32,
        width: f32,
        color: u32,
        alpha: f32,
    ) {
        let steps = (((to_deg - from_deg).abs() / 8.0).ceil() as usize).max(2);
        let points: Vec<(f32, f32)> = (0..=steps)
            .map(|i| {
                let a = (from_deg + (to_deg - from_deg) * i as f32 / steps as f32).to_radians();
                (cx + r * a.cos(), cy - r * a.sin())
            })
            .collect();
        self.polyline(&points, width, color, alpha);
    }

    /// Draws text whose capitals start at logical `top`; returns its width.
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        x: f32,
        top: f32,
        size: f32,
        weight: Weight,
        color: u32,
        alpha: f32,
        text: &str,
    ) -> f32 {
        let s = self.scale;
        let px = size * s;
        let weight = ui_weight(weight);
        let cap = super::text::line_metrics(px, weight).cap_height;
        super::text::draw(
            self.frame,
            self.width,
            self.height,
            x * s,
            top * s + cap,
            text,
            px,
            weight,
            brand::rgb(color),
            alpha * self.alpha_scale,
            self.clip,
        ) / s
    }

    pub fn measure(size: f32, weight: Weight, text: &str) -> f32 {
        super::text::measure(text, size, ui_weight(weight))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_centered(
        &mut self,
        center_x: f32,
        top: f32,
        size: f32,
        weight: Weight,
        color: u32,
        alpha: f32,
        text: &str,
    ) {
        let w = Self::measure(size, weight, text);
        self.text(center_x - w * 0.5, top, size, weight, color, alpha, text);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_right(
        &mut self,
        right: f32,
        top: f32,
        size: f32,
        weight: Weight,
        color: u32,
        alpha: f32,
        text: &str,
    ) {
        let w = Self::measure(size, weight, text);
        self.text(right - w, top, size, weight, color, alpha, text);
    }

    /// Draws an icon bitmap stretched into a rounded rectangle (bilinear).
    #[allow(clippy::too_many_arguments)]
    pub fn image(
        &mut self,
        icon: &CardImage<'_>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        alpha: f32,
    ) {
        let (iw, ih) = (icon.width as usize, icon.height as usize);
        if iw == 0 || ih == 0 || icon.pixels_rgba8.len() < iw * ih * 4 {
            return;
        }
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let (x0, y0, pw, ph) = (x * s, y * s, w * s, h * s);
        let pixels = &icon.pixels_rgba8;
        self.shade(x, y, w, h, |px, py| {
            let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                return None;
            }
            let u = ((px - x0) / pw * iw as f32 - 0.5).clamp(0.0, iw as f32 - 1.0);
            let v = ((py - y0) / ph * ih as f32 - 0.5).clamp(0.0, ih as f32 - 1.0);
            Some((bilinear(pixels, iw, ih, u, v), cov * alpha))
        });
    }

    /// Fills a rounded rectangle with a heavily blurred, darkened enlargement
    /// of `icon`, used as procedural cover art behind the crisp icon.
    #[allow(clippy::too_many_arguments)]
    pub fn image_backdrop(
        &mut self,
        icon: &CardImage<'_>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
    ) {
        const GRID: usize = 4;
        let (iw, ih) = (icon.width as usize, icon.height as usize);
        if iw < GRID || ih < GRID || icon.pixels_rgba8.len() < iw * ih * 4 {
            return;
        }
        // Average colour per cell of a coarse grid gives a smooth blur.
        let mut cells = [[0.0f32; 3]; GRID * GRID];
        for gy in 0..GRID {
            for gx in 0..GRID {
                let mut sum = [0.0f32; 3];
                let mut n: f32 = 0.0;
                for yy in gy * ih / GRID..(gy + 1) * ih / GRID {
                    for xx in gx * iw / GRID..(gx + 1) * iw / GRID {
                        let i = (yy * iw + xx) * 4;
                        for c in 0..3 {
                            sum[c] += icon.pixels_rgba8[i + c] as f32;
                        }
                        n += 1.0;
                    }
                }
                cells[gy * GRID + gx] = sum.map(|v| v / n.max(1.0));
            }
        }
        let s = self.scale;
        let (cx, cy, hw, hh, r) = (
            (x + w * 0.5) * s,
            (y + h * 0.5) * s,
            w * 0.5 * s,
            h * 0.5 * s,
            radius * s,
        );
        let (x0, y0, pw, ph) = (x * s, y * s, w * s, h * s);
        let base = rgbf(brand::SURFACE_SHADOW);
        self.shade(x, y, w, h, |px, py| {
            let d = rounded_box_sdf(px, py, cx, cy, hw, hh, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                return None;
            }
            let u = ((px - x0) / pw * GRID as f32 - 0.5).clamp(0.0, GRID as f32 - 1.0);
            let v = ((py - y0) / ph * GRID as f32 - 0.5).clamp(0.0, GRID as f32 - 1.0);
            let (ux, vy) = (u.floor() as usize, v.floor() as usize);
            let (fx, fy) = (u - ux as f32, v - vy as f32);
            let (ux1, vy1) = ((ux + 1).min(GRID - 1), (vy + 1).min(GRID - 1));
            let top = mix(cells[vy * GRID + ux], cells[vy * GRID + ux1], fx);
            let bottom = mix(cells[vy1 * GRID + ux], cells[vy1 * GRID + ux1], fx);
            let color = mix(top, bottom, fy);
            let vertical = (py - y0) / ph;
            Some((mix(color, base, 0.30 + 0.45 * vertical), cov))
        });
    }

    /// Restricts later shape drawing to a logical rectangle.
    pub fn set_clip(&mut self, clip: Option<(f32, f32, f32, f32)>) {
        let s = self.scale;
        self.clip = clip.map(|(x, y, w, h)| (x * s, y * s, (x + w) * s, (y + h) * s));
    }
}

fn bilinear(pixels: &[u8], w: usize, h: usize, u: f32, v: f32) -> Rgb {
    let (x0, y0) = (u.floor() as usize, v.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (u - x0 as f32, v - y0 as f32);
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 4;
        [pixels[i] as f32, pixels[i + 1] as f32, pixels[i + 2] as f32]
    };
    mix(
        mix(px(x0, y0), px(x1, y0), fx),
        mix(px(x0, y1), px(x1, y1), fx),
        fy,
    )
}

// ---------------------------------------------------------------------------
// Icons (original line glyphs on a 24-unit grid centred on (cx, cy))
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Home,
    Games,
    Import,
    Star,
    Gear,
    Power,
    Folder,
    Up,
    Pin,
    Search,
    Gamepad,
    Keyboard,
    Mouse,
    Touch,
    Gauge,
    Palette,
    Speaker,
}

pub fn draw_icon(
    canvas: &mut Canvas,
    icon: Icon,
    cx: f32,
    cy: f32,
    size: f32,
    color: u32,
    alpha: f32,
) {
    let k = size / 24.0;
    let p = |x: f32, y: f32| (cx + (x - 12.0) * k, cy + (y - 12.0) * k);
    let stroke = 2.1 * k;
    match icon {
        Icon::Home => {
            canvas.polyline(
                &[p(3.5, 11.0), p(12.0, 4.0), p(20.5, 11.0)],
                stroke,
                color,
                alpha,
            );
            canvas.polyline(
                &[p(6.0, 9.5), p(6.0, 19.5), p(18.0, 19.5), p(18.0, 9.5)],
                stroke,
                color,
                alpha,
            );
            canvas.polyline(
                &[p(10.0, 19.5), p(10.0, 14.5), p(14.0, 14.5), p(14.0, 19.5)],
                stroke,
                color,
                alpha,
            );
        }
        Icon::Games => {
            let (a, b) = (4.5, 13.5);
            for (x, y) in [(a, a), (b, a), (a, b), (b, b)] {
                let (x0, y0) = p(x, y);
                canvas.ring(
                    x0,
                    y0,
                    6.0 * k,
                    6.0 * k,
                    1.8 * k,
                    stroke * 0.95,
                    color,
                    alpha,
                );
            }
        }
        Icon::Import => {
            canvas.polyline(&[p(12.0, 3.5), p(12.0, 14.0)], stroke, color, alpha);
            canvas.polyline(
                &[p(7.5, 9.5), p(12.0, 14.0), p(16.5, 9.5)],
                stroke,
                color,
                alpha,
            );
            canvas.polyline(
                &[p(4.0, 14.0), p(4.0, 19.5), p(20.0, 19.5), p(20.0, 14.0)],
                stroke,
                color,
                alpha,
            );
        }
        Icon::Star => {
            let mut points = Vec::new();
            for i in 0..=10 {
                let r = if i % 2 == 0 { 9.0 } else { 3.9 };
                let a = (90.0 + i as f32 * 36.0f32).to_radians();
                points.push(p(12.0 + r * a.cos(), 12.6 - r * a.sin()));
            }
            canvas.polyline(&points, stroke, color, alpha);
        }
        Icon::Gear => {
            let (gx, gy) = p(12.0, 12.0);
            canvas.arc(gx, gy, 5.6 * k, 0.0, 360.0, stroke, color, alpha);
            canvas.arc(gx, gy, 2.0 * k, 0.0, 360.0, stroke * 0.9, color, alpha);
            for i in 0..8 {
                let a = (i as f32 * 45.0f32).to_radians();
                canvas.polyline(
                    &[
                        (gx + 6.6 * k * a.cos(), gy + 6.6 * k * a.sin()),
                        (gx + 9.0 * k * a.cos(), gy + 9.0 * k * a.sin()),
                    ],
                    stroke * 1.1,
                    color,
                    alpha,
                );
            }
        }
        Icon::Power => {
            let (gx, gy) = p(12.0, 13.0);
            canvas.arc(gx, gy, 7.5 * k, 125.0, 415.0, stroke, color, alpha);
            canvas.polyline(&[p(12.0, 3.5), p(12.0, 11.5)], stroke, color, alpha);
        }
        Icon::Folder => {
            canvas.polyline(
                &[
                    p(3.5, 18.5),
                    p(3.5, 5.5),
                    p(9.5, 5.5),
                    p(11.5, 8.0),
                    p(20.5, 8.0),
                    p(20.5, 18.5),
                    p(3.5, 18.5),
                ],
                stroke,
                color,
                alpha,
            );
        }
        Icon::Up => {
            canvas.polyline(&[p(12.0, 20.0), p(12.0, 5.0)], stroke, color, alpha);
            canvas.polyline(
                &[p(6.0, 11.0), p(12.0, 5.0), p(18.0, 11.0)],
                stroke,
                color,
                alpha,
            );
        }
        Icon::Pin => {
            canvas.polyline(&[p(9.0, 4.0), p(15.0, 4.0)], stroke, color, alpha);
            canvas.polyline(
                &[
                    p(10.0, 4.0),
                    p(9.0, 11.0),
                    p(6.5, 14.0),
                    p(17.5, 14.0),
                    p(15.0, 11.0),
                    p(14.0, 4.0),
                ],
                stroke,
                color,
                alpha,
            );
            canvas.polyline(&[p(12.0, 14.0), p(12.0, 20.5)], stroke, color, alpha);
        }
        Icon::Search => {
            let (gx, gy) = p(10.5, 10.5);
            canvas.arc(gx, gy, 6.0 * k, 0.0, 360.0, stroke, color, alpha);
            canvas.polyline(&[p(15.0, 15.0), p(20.0, 20.0)], stroke, color, alpha);
        }
        Icon::Gamepad => {
            let (x0, y0) = p(2.5, 7.0);
            canvas.ring(x0, y0, 19.0 * k, 11.0 * k, 5.5 * k, stroke, color, alpha);
            canvas.polyline(&[p(6.5, 12.5), p(10.5, 12.5)], stroke, color, alpha);
            canvas.polyline(&[p(8.5, 10.5), p(8.5, 14.5)], stroke, color, alpha);
            let (bx, by) = p(15.5, 11.5);
            canvas.circle(bx, by, 1.2 * k, color, alpha);
            let (bx, by) = p(17.5, 13.8);
            canvas.circle(bx, by, 1.2 * k, color, alpha);
        }
        Icon::Keyboard => {
            let (x0, y0) = p(2.5, 6.5);
            canvas.ring(x0, y0, 19.0 * k, 11.5 * k, 2.2 * k, stroke, color, alpha);
            for (x, y) in [(6.5, 10.5), (10.0, 10.5), (13.5, 10.5), (17.0, 10.5)] {
                let (dx, dy) = p(x, y);
                canvas.circle(dx, dy, 0.9 * k, color, alpha);
            }
            canvas.polyline(&[p(8.0, 14.5), p(16.0, 14.5)], stroke, color, alpha);
        }
        Icon::Mouse => {
            canvas.ring(
                cx - 7.0 * k,
                cy - 10.0 * k,
                14.0 * k,
                20.0 * k,
                7.0 * k,
                stroke,
                color,
                alpha,
            );
            canvas.polyline(&[p(12.0, 4.0), p(12.0, 10.0)], stroke, color, alpha);
            canvas.polyline(&[p(7.5, 10.0), p(16.5, 10.0)], stroke * 0.8, color, alpha);
        }
        Icon::Gauge => {
            let (cx0, cy0) = p(12.0, 14.0);
            canvas.arc(cx0, cy0, 8.5 * k, 0.0, 180.0, stroke, color, alpha);
            canvas.polyline(&[p(3.5, 14.0), p(5.0, 14.0)], stroke, color, alpha);
            canvas.polyline(&[p(19.0, 14.0), p(20.5, 14.0)], stroke, color, alpha);
            canvas.polyline(&[p(12.0, 14.0), p(16.0, 8.5)], stroke * 1.1, color, alpha);
            canvas.circle(cx0, cy0, 1.7 * k, color, alpha);
        }
        Icon::Speaker => {
            // Cone speaker with two sound waves.
            canvas.polyline(
                &[
                    p(4.0, 9.5),
                    p(8.0, 9.5),
                    p(13.0, 5.5),
                    p(13.0, 18.5),
                    p(8.0, 14.5),
                    p(4.0, 14.5),
                    p(4.0, 9.5),
                ],
                stroke,
                color,
                alpha,
            );
            let (cx0, cy0) = p(13.0, 12.0);
            canvas.arc(cx0, cy0, 4.5 * k, -45.0, 45.0, stroke * 0.9, color, alpha);
            canvas.arc(
                cx0,
                cy0,
                8.0 * k,
                -45.0,
                45.0,
                stroke * 0.8,
                color,
                alpha * 0.7,
            );
        }
        Icon::Palette => {
            let (cx0, cy0) = p(12.0, 12.0);
            canvas.arc(cx0, cy0, 8.5 * k, 20.0, 380.0, stroke, color, alpha);
            for (x, y) in [(8.0, 10.5), (12.0, 7.5), (16.0, 10.5)] {
                let (dx, dy) = p(x, y);
                canvas.circle(dx, dy, 1.4 * k, color, alpha);
            }
        }
        Icon::Touch => {
            // Tap target: a fingertip dot with two ripples around it.
            let (cx0, cy0) = p(12.0, 12.0);
            canvas.circle(cx0, cy0, 2.6 * k, color, alpha);
            canvas.arc(
                cx0,
                cy0,
                6.2 * k,
                0.0,
                360.0,
                stroke * 0.85,
                color,
                alpha * 0.85,
            );
            canvas.arc(
                cx0,
                cy0,
                9.6 * k,
                215.0,
                325.0,
                stroke * 0.8,
                color,
                alpha * 0.6,
            );
            canvas.arc(
                cx0,
                cy0,
                9.6 * k,
                35.0,
                145.0,
                stroke * 0.8,
                color,
                alpha * 0.6,
            );
        }
    }
}

fn draw_acerola_mark(canvas: &mut Canvas, cx: f32, cy: f32, r: f32) {
    // Disc in the brand red with the acerola silhouette from the app icon.
    canvas.circle(cx, cy, r, brand::ACCENT_RED, 1.0);
    let fruit = r * 0.42;
    let light = rgbf(brand::ACCENT_RED_LIGHT);
    let white = rgbf(brand::TEXT);
    canvas.circle_rgb(cx - fruit * 0.42, cy + r * 0.12, fruit, white, 1.0);
    canvas.circle_rgb(cx + fruit * 0.42, cy + r * 0.12, fruit, white, 1.0);
    canvas.circle_rgb(cx - fruit * 0.55, cy - r * 0.02, fruit * 0.28, light, 0.9);
    canvas.polyline(
        &[
            (cx, cy - fruit * 0.55),
            (cx + fruit * 0.35, cy - fruit * 1.35),
        ],
        r * 0.1,
        brand::ACCENT_GREEN_LIGHT,
        1.0,
    );
    canvas.polyline(
        &[
            (cx + fruit * 0.35, cy - fruit * 1.30),
            (cx + fruit * 1.15, cy - fruit * 1.55),
        ],
        r * 0.16,
        brand::ACCENT_GREEN_LIGHT,
        1.0,
    );
}

// ---------------------------------------------------------------------------
// Shared chrome: background, rail, status bar, hints
// ---------------------------------------------------------------------------

pub fn draw_background(canvas: &mut Canvas) {
    let (w, h) = (canvas.width, canvas.height);
    let top_left = rgbf(brand::SURFACE_BASE);
    let bottom_right = rgbf(brand::PURPLE_LIGHT);
    let glow = rgbf(brand::SURFACE_RAISED);
    let (fw, fh) = (w as f32, h as f32);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x as f32 / fw, y as f32 / fh);
            let diagonal = (u * 0.55 + v * 0.45).clamp(0.0, 1.0);
            let mut c = mix(top_left, bottom_right, diagonal * 0.85);
            // A soft light pool behind the featured title.
            let d = ((u - 0.55).powi(2) * 1.6 + (v - 0.12).powi(2) * 3.0).sqrt();
            c = mix(c, glow, (1.0 - d * 1.8).max(0.0) * 0.35);
            // Gentle vignette at the bottom edge.
            c = mix(c, top_left, ((v - 0.75) * 1.4).max(0.0) * 0.45);
            let at = (y * w + x) * 4;
            canvas.frame[at..at + 3].copy_from_slice(&to_u8(c));
            canvas.frame[at + 3] = 255;
        }
    }
}

/// State of the left rail.
#[derive(Clone, Copy, Debug, Default)]
pub struct RailState {
    /// Index of the destination for the visible page.
    pub active: Option<usize>,
    /// Index focused by controller/keyboard navigation.
    pub focused: Option<usize>,
}

const RAIL_ICONS: [(Icon, u32); 6] = [
    (Icon::Home, brand::ACCENT_RED),
    (Icon::Games, brand::ACCENT_GREEN),
    (Icon::Import, brand::PURPLE_LIGHT),
    (Icon::Star, brand::ACCENT_RED_DARK),
    (Icon::Gear, brand::SURFACE_BUTTON),
    (Icon::Power, brand::SURFACE_BUTTON),
];

pub fn draw_rail(canvas: &mut Canvas, rail: RailState) {
    use geometry::*;
    let lh = canvas.logical_height();
    // Floating capsule that holds the avatar and the destinations, instead of
    // a full-height bar; hit-testing geometry is unchanged.
    let top = AVATAR_CENTER_Y - AVATAR_RADIUS - 14.0;
    let bottom = rail_item_center_y(RAIL_ICONS.len() - 1, lh) + RAIL_ICON_RADIUS + 14.0;
    let (px, pw) = (8.0, RAIL_WIDTH - 16.0);
    canvas.shadow(px, top, pw, bottom - top, pw * 0.5, 16.0, 6.0, 0.45);
    canvas.rect(
        px,
        top,
        pw,
        bottom - top,
        pw * 0.5,
        brand::SURFACE_SHADOW,
        0.62,
    );
    canvas.ring(px, top, pw, bottom - top, pw * 0.5, 1.0, brand::BORDER, 0.5);
    draw_acerola_mark(canvas, RAIL_CENTER_X, AVATAR_CENTER_Y, AVATAR_RADIUS);
    for (index, (icon, _tint)) in RAIL_ICONS.iter().enumerate() {
        let cy = rail_item_center_y(index, lh);
        let active = rail.active == Some(index);
        let focused = rail.focused == Some(index);
        let r = RAIL_ICON_RADIUS;
        if active {
            // Monochrome: the current destination is a filled white disc.
            canvas.circle(RAIL_CENTER_X, cy, r, brand::TEXT, 1.0);
        } else if focused {
            canvas.circle(RAIL_CENTER_X, cy, r, brand::TEXT, 0.14);
        }
        let glyph = if active {
            brand::SURFACE_BASE
        } else if focused {
            brand::TEXT
        } else {
            brand::TEXT_MUTED
        };
        draw_icon(canvas, *icon, RAIL_CENTER_X, cy, r * 1.08, glyph, 1.0);
        if focused {
            let g = r + 4.0;
            canvas.ring(
                RAIL_CENTER_X - g,
                cy - g,
                g * 2.0,
                g * 2.0,
                g,
                2.4,
                brand::TEXT,
                1.0,
            );
        }
    }
}

pub fn draw_status_bar(canvas: &mut Canvas, status: &SystemStatus, input: InputMethod) {
    let top = 18.0;
    // Translucent capsule behind the indicators.
    if status.battery.is_some() || status.clock.is_some() {
        let mut width = 56.0;
        if status.battery.is_some() {
            width += 70.0;
        }
        if let Some(clock) = &status.clock {
            width += Canvas::measure(14.0, Weight::Medium, clock);
        }
        canvas.rect(
            982.0 - width,
            top - 8.0,
            width,
            28.0,
            14.0,
            brand::SURFACE_SHADOW,
            0.5,
        );
    }
    let mut right = 978.0;
    if let Some((percent, charging)) = status.battery {
        // Battery outline with fill proportional to the charge.
        let (bw, bh) = (24.0, 12.0);
        let x = right - bw - 3.0;
        canvas.ring(x, top, bw, bh, 3.0, 1.6, brand::TEXT, 0.9);
        canvas.rect(x + bw + 1.0, top + 3.5, 2.5, 5.0, 1.0, brand::TEXT, 0.9);
        let fill = (bw - 5.0) * (percent.min(100) as f32 / 100.0);
        let color = if percent <= 15 && !charging {
            canvas.accent
        } else {
            brand::TEXT
        };
        canvas.rect(x + 2.5, top + 2.5, fill.max(1.0), bh - 5.0, 1.5, color, 1.0);
        right = x - 7.0;
        let label = format!("{percent}%");
        canvas.text_right(
            right,
            top + 1.0,
            14.0,
            Weight::Regular,
            brand::TEXT,
            0.95,
            &label,
        );
        right -= Canvas::measure(14.0, Weight::Regular, &label) + 14.0;
    }
    // Current input device, so the person sees why the hints look as they do.
    let icon = match input {
        InputMethod::Gamepad => Icon::Gamepad,
        InputMethod::Keyboard => Icon::Keyboard,
        InputMethod::Mouse => Icon::Mouse,
        InputMethod::Touch => Icon::Touch,
    };
    draw_icon(
        canvas,
        icon,
        right - 11.0,
        top + 6.0,
        20.0,
        brand::TEXT_MUTED,
        0.95,
    );
    right -= 34.0;
    if let Some(clock) = &status.clock {
        canvas.text_right(
            right,
            top + 1.0,
            14.0,
            Weight::Medium,
            brand::TEXT,
            0.95,
            clock,
        );
    }
}

/// Draws the hint strip. `focused` highlights a hint reached by controller.
pub fn draw_hints(canvas: &mut Canvas, hints: &[Hint], input: InputMethod, focused: Option<usize>) {
    const FONT: f32 = 15.0;
    let lh = canvas.logical_height();
    let rects = hint_rects(hints, input, lh);
    for (index, (hint, &(x, y, w, h))) in hints.iter().zip(rects.iter()).enumerate() {
        let is_focused = focused == Some(index);
        let text_top = y + (h - FONT * 0.7) * 0.5;
        match input {
            InputMethod::Gamepad => {
                let r = 9.5;
                let cx = x + r;
                let cy = y + h * 0.5;
                if is_focused {
                    canvas.rect(
                        x - 8.0,
                        y - 4.0,
                        w + 16.0,
                        h + 8.0,
                        (h + 8.0) * 0.5,
                        brand::SURFACE_SELECTED,
                        0.9,
                    );
                }
                canvas.circle(cx, cy, r, brand::TEXT, 0.95);
                let label = hint.action.gamepad_label();
                let size = if label == "A" || label == "B" || label == "X" || label == "Y" {
                    13.0
                } else {
                    15.0
                };
                canvas.text_centered(
                    cx,
                    cy - size * 0.35,
                    size,
                    Weight::Bold,
                    brand::SURFACE_BASE,
                    1.0,
                    label,
                );
                canvas.text(
                    x + 22.0,
                    text_top,
                    FONT,
                    Weight::Regular,
                    brand::TEXT,
                    0.95,
                    &hint.label,
                );
            }
            InputMethod::Keyboard => {
                let key = hint.action.keyboard_label();
                let kw = key_cap_width(key);
                let (kx, ky, kh) = (x, y + 2.0, h - 4.0);
                if is_focused {
                    canvas.rect(
                        x - 8.0,
                        y - 4.0,
                        w + 16.0,
                        h + 8.0,
                        8.0,
                        brand::SURFACE_SELECTED,
                        0.9,
                    );
                }
                canvas.rect(kx, ky + 1.5, kw, kh, 5.0, brand::SURFACE_SHADOW, 0.6);
                canvas.rect(kx, ky, kw, kh, 5.0, brand::TEXT, 0.92);
                canvas.text_centered(
                    kx + kw * 0.5,
                    ky + (kh - 11.5 * 0.7) * 0.5,
                    11.5,
                    Weight::Semibold,
                    brand::SURFACE_BASE,
                    1.0,
                    key,
                );
                canvas.text(
                    x + kw + 8.0,
                    text_top,
                    FONT,
                    Weight::Regular,
                    brand::TEXT,
                    0.95,
                    &hint.label,
                );
            }
            InputMethod::Mouse | InputMethod::Touch => {
                canvas.shadow(x, y, w, h, h * 0.5, 6.0, 2.0, 0.35);
                canvas.rect(
                    x,
                    y,
                    w,
                    h,
                    h * 0.5,
                    if is_focused {
                        brand::SURFACE_SELECTED
                    } else {
                        brand::SURFACE_RAISED
                    },
                    0.92,
                );
                canvas.ring(x, y, w, h, h * 0.5, 1.0, brand::BORDER, 0.8);
                canvas.text_centered(
                    x + w * 0.5,
                    text_top,
                    FONT,
                    Weight::Medium,
                    brand::TEXT,
                    1.0,
                    &hint.label,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------

/// Borrowed, decoded cover artwork. Keeping the pixels borrowed avoids copying
/// every game's SMDH icon on every launcher frame.
#[derive(Clone, Copy, Debug)]
pub struct CardImage<'a> {
    pub width: u16,
    pub height: u16,
    pub pixels_rgba8: &'a [u8],
}

/// What a shelf or grid card shows.
#[derive(Clone, Debug)]
pub enum CardContent<'a> {
    Game {
        title: &'a str,
        extension: String,
        icon: Option<CardImage<'a>>,
        favorite: bool,
    },
    Folder {
        name: &'a str,
        detail: String,
    },
    ParentFolder,
    Import,
}

fn title_palette(title: &str) -> (Rgb, Rgb) {
    let hash = title.bytes().fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    });
    let options = [
        (brand::ACCENT_RED, brand::ACCENT_RED_DARK),
        (brand::ACCENT_GREEN, brand::SURFACE_BASE),
        (brand::PURPLE_LIGHT, brand::SURFACE_BASE),
        (brand::ACCENT_RED_LIGHT, brand::ACCENT_RED_DARK),
        (brand::SURFACE_RAISED, brand::SURFACE_SHADOW),
    ];
    let (a, b) = options[(hash % options.len() as u32) as usize];
    (rgbf(a), rgbf(b))
}

fn initial(title: &str) -> String {
    title
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_string())
}

/// Draws a portrait cover card into (x, y, w, h).
#[allow(clippy::too_many_arguments)]
pub fn draw_card(
    canvas: &mut Canvas,
    content: &CardContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    focused: bool,
) {
    let radius = 14.0;
    if focused {
        canvas.shadow(x, y, w, h, radius, 26.0, 10.0, 0.7);
    } else {
        canvas.shadow(x, y, w, h, radius, 14.0, 6.0, 0.4);
    }
    match content {
        CardContent::Game {
            title,
            extension,
            icon,
            favorite,
        } => {
            draw_game_cover(
                canvas, title, extension, *icon, *favorite, x, y, w, h, radius,
            );
        }
        CardContent::Folder { name, detail } => {
            draw_folder_card(canvas, name, detail, x, y, w, h, radius)
        }
        CardContent::ParentFolder => {
            canvas.rect(x, y, w, h, radius, brand::TEXT, 0.07);
            canvas.ring(x, y, w, h, radius, 1.2, brand::TEXT, 0.22);
            draw_icon(
                canvas,
                Icon::Up,
                x + w * 0.5,
                y + h * 0.42,
                w * 0.32,
                brand::TEXT,
                0.9,
            );
            canvas.text_centered(
                x + w * 0.5,
                y + h * 0.66,
                16.0,
                Weight::Semibold,
                brand::TEXT,
                1.0,
                "..",
            );
            canvas.text_centered(
                x + w * 0.5,
                y + h * 0.66 + 22.0,
                12.5,
                Weight::Regular,
                brand::TEXT_MUTED,
                1.0,
                "Pasta acima",
            );
        }
        CardContent::Import => {
            canvas.rect(x, y, w, h, radius, brand::TEXT, 0.06);
            canvas.ring(x, y, w, h, radius, 1.5, brand::TEXT, 0.25);
            draw_icon(
                canvas,
                Icon::Import,
                x + w * 0.5,
                y + h * 0.40,
                w * 0.30,
                brand::TEXT,
                0.95,
            );
            canvas.text_centered(
                x + w * 0.5,
                y + h * 0.62,
                16.0,
                Weight::Semibold,
                brand::TEXT,
                1.0,
                "Importar pasta",
            );
            canvas.text_centered(
                x + w * 0.5,
                y + h * 0.62 + 22.0,
                12.0,
                Weight::Regular,
                brand::TEXT_MUTED,
                1.0,
                "Adicione seus jogos",
            );
        }
    }
    if focused {
        // Crisp white focus frame with a small gap, in the console-launcher
        // tradition; the accent colour stays as a thin inner glow.
        let gap = 5.0;
        canvas.ring(
            x - gap,
            y - gap,
            w + gap * 2.0,
            h + gap * 2.0,
            radius + gap,
            3.4,
            brand::TEXT,
            1.0,
        );
        canvas.ring(x, y, w, h, radius, 1.2, canvas.accent, 0.55);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_game_cover(
    canvas: &mut Canvas,
    title: &str,
    extension: &str,
    icon: Option<CardImage<'_>>,
    favorite: bool,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
) {
    // Everything on the cover, including the decorative shapes, stays inside it.
    canvas.set_clip(Some((x, y, w, h)));
    match icon {
        Some(icon) => {
            canvas.image_backdrop(&icon, x, y, w, h, radius);
            let size = (w * 0.56).min(h * 0.46);
            let (ix, iy) = (x + (w - size) * 0.5, y + h * 0.36 - size * 0.5);
            canvas.shadow(ix, iy, size, size, size * 0.16, 10.0, 4.0, 0.6);
            canvas.image(&icon, ix, iy, size, size, size * 0.16, 1.0);
        }
        None => {
            let (light, dark) = title_palette(title);
            canvas.rect_vgradient(x, y, w, h, radius, light, dark, 1.0);
            // Original geometric artwork: concentric arcs and a large initial.
            let (cx, cy) = (x + w * 0.5, y + h * 0.37);
            canvas.circle_rgb(
                cx + w * 0.30,
                y + h * 0.12,
                w * 0.42,
                mix(light, [255.0; 3], 0.12),
                0.35,
            );
            canvas.circle_rgb(cx - w * 0.36, y + h * 0.62, w * 0.30, dark, 0.35);
            canvas.circle(cx, cy, w * 0.27, brand::SURFACE_SHADOW, 0.25);
            canvas.arc(cx, cy, w * 0.27, 0.0, 360.0, 2.0, brand::TEXT, 0.55);
            let letter = initial(title);
            let size = w * 0.36;
            canvas.text_centered(
                cx,
                cy - size * 0.35,
                size,
                Weight::Bold,
                brand::TEXT,
                0.95,
                &letter,
            );
        }
    }
    // Bottom scrim with the title, as on a printed cover.
    let scrim_top = y + h * 0.62;
    canvas.set_clip(Some((x, y, w, h)));
    canvas.rect_vgradient(
        x,
        scrim_top,
        w,
        y + h - scrim_top,
        radius,
        mix(
            rgbf(brand::SURFACE_SHADOW),
            rgbf(brand::SURFACE_SHADOW),
            0.0,
        ),
        rgbf(brand::SURFACE_SHADOW),
        0.0,
    );
    canvas.set_clip(None);
    let s = canvas.scale;
    let shade_from = scrim_top;
    let shade = rgbf(brand::SURFACE_SHADOW);
    let (cxp, cyp, hw, hh, rp) = (
        (x + w * 0.5) * s,
        (y + h * 0.5) * s,
        w * 0.5 * s,
        h * 0.5 * s,
        radius * s,
    );
    canvas.shade(x, shade_from, w, y + h - shade_from, |px, py| {
        let d = rounded_box_sdf(px, py, cxp, cyp, hw, hh, rp);
        let cov = (0.5 - d).clamp(0.0, 1.0);
        let t = ((py / s - shade_from) / (y + h - shade_from)).clamp(0.0, 1.0);
        (cov > 0.0).then_some((shade, cov * t * 0.85))
    });
    let title_size = (w * 0.085).clamp(12.0, 17.0);
    let lines = wrap_two_lines(title, title_size, Weight::Semibold, w - 24.0);
    let mut top =
        y + h - 16.0 - title_size * 0.7 - (lines.len() as f32 - 1.0) * title_size * 1.25 - 16.0;
    for line in &lines {
        canvas.text(
            x + 12.0,
            top,
            title_size,
            Weight::Semibold,
            brand::TEXT,
            1.0,
            line,
        );
        top += title_size * 1.25;
    }
    let tag = extension.to_ascii_uppercase();
    canvas.text(
        x + 12.0,
        y + h - 18.0,
        10.5,
        Weight::Medium,
        brand::TEXT_MUTED,
        0.95,
        &tag,
    );
    if favorite {
        let (sx, sy) = (x + w - 20.0, y + 20.0);
        canvas.circle(sx, sy, 12.0, brand::SURFACE_SHADOW, 0.55);
        draw_icon(canvas, Icon::Star, sx, sy, 15.0, canvas.accent, 1.0);
    }
}

fn wrap_two_lines(text: &str, size: f32, weight: Weight, max_width: f32) -> Vec<String> {
    if Canvas::measure(size, weight, text) <= max_width {
        return vec![text.to_string()];
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut first = String::new();
    let mut rest_index = words.len();
    for (index, word) in words.iter().enumerate() {
        let candidate = if first.is_empty() {
            word.to_string()
        } else {
            format!("{first} {word}")
        };
        if Canvas::measure(size, weight, &candidate) > max_width {
            rest_index = index;
            break;
        }
        first = candidate;
    }
    if first.is_empty() {
        return vec![super::text::ellipsize(
            text,
            size,
            ui_weight(weight),
            max_width,
        )];
    }
    let rest = words[rest_index.min(words.len())..].join(" ");
    if rest.is_empty() {
        return vec![first];
    }
    vec![
        first,
        super::text::ellipsize(&rest, size, ui_weight(weight), max_width),
    ]
}

#[allow(clippy::too_many_arguments)]
fn draw_folder_card(
    canvas: &mut Canvas,
    name: &str,
    detail: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
) {
    // Translucent sleeve with a tab on the upper right, as in the concept.
    let tab_w = w * 0.46;
    let tab_h = 12.0;
    let body_y = y + tab_h;
    canvas.rect(
        x + w - tab_w,
        y,
        tab_w,
        tab_h + radius * 2.0,
        radius,
        brand::TEXT,
        0.10,
    );
    canvas.rect(x, body_y, w, h - tab_h, radius, brand::TEXT, 0.10);
    canvas.ring(x, body_y, w, h - tab_h, radius, 1.2, brand::TEXT, 0.20);
    canvas.polyline(
        &[
            (x + w - tab_w + 2.0, body_y + 0.6),
            (x + w - tab_w + 8.0, y + 1.0),
            (x + w - radius, y + 1.0),
        ],
        1.2,
        brand::TEXT,
        0.20,
    );
    let size = (w * 0.105).clamp(13.0, 20.0);
    let max = w - 28.0;
    let lines = wrap_two_lines(name, size, Weight::Medium, max);
    let mut top = y + h * 0.46 - (lines.len() as f32 - 1.0) * size * 0.62;
    for line in &lines {
        canvas.text(x + 14.0, top, size, Weight::Medium, brand::TEXT, 1.0, line);
        top += size * 1.25;
    }
    canvas.text(
        x + 14.0,
        top + 4.0,
        size * 0.74,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        detail,
    );
    draw_icon(
        canvas,
        Icon::Folder,
        x + 26.0,
        y + h - 28.0,
        20.0,
        brand::TEXT,
        0.55,
    );
}

// ---------------------------------------------------------------------------
// Home
// ---------------------------------------------------------------------------

/// Everything the Home renderer needs, prepared by the library.
pub struct HomeView<'a> {
    pub cards: Vec<CardContent<'a>>,
    pub first_visible: usize,
    /// Card index that has focus (only when the shelf has focus).
    pub focused_card: Option<usize>,
    /// Index whose identity is shown in the header.
    pub header_card: Option<usize>,
    pub header_meta: String,
    pub rail: RailState,
    pub hints: Vec<Hint>,
    pub focused_hint: Option<usize>,
    pub input: InputMethod,
    pub status: &'a SystemStatus,
    pub message: Option<&'a str>,
    pub show_status_bar: bool,
    pub show_hints: bool,
    /// Fractional scroll position of the shelf in cards, relative to `cards[0]`.
    /// `None` keeps the classic slot layout driven by `first_visible`.
    pub scroll: Option<f32>,
    /// Animated focus position in cards, relative to `cards[0]`.
    pub focus_position: f32,
    /// Page entrance progress, 0..1 (1 when settled).
    pub entrance: f32,
}

pub fn render_home(canvas: &mut Canvas, view: &HomeView) {
    render_home_with_background(canvas, view, true);
}

/// Draws the Home on a background already prepared by the shared launcher.
///
/// This variant preserves per-user wallpapers and theme gradients rendered by
/// the library before the console-style foreground is composed.
pub fn render_home_on_background(canvas: &mut Canvas, view: &HomeView) {
    render_home_with_background(canvas, view, false);
}

fn render_home_with_background(canvas: &mut Canvas, view: &HomeView, paint_background: bool) {
    let lh = canvas.logical_height();
    if paint_background {
        draw_background(canvas);
    }
    draw_rail(canvas, view.rail);
    if view.show_status_bar {
        draw_status_bar(canvas, view.status, view.input);
    }

    canvas.alpha_scale = entrance_alpha(view.entrance);
    // Header: the selected title set large where the concept shows a logo.
    let center_x = (geometry::RAIL_WIDTH + 1000.0) * 0.5;
    let title_y = geometry::title_center_y(lh);
    let header = view.header_card.and_then(|i| view.cards.get(i));
    let (title, meta): (String, String) = match header {
        Some(CardContent::Game { title, .. }) => (title.to_string(), view.header_meta.clone()),
        Some(CardContent::Folder { name, detail }) => {
            (name.to_string(), format!("Pasta  •  {detail}"))
        }
        Some(CardContent::Import) | None => (
            "Sua biblioteca".to_string(),
            "Importe uma pasta com jogos para começar".to_string(),
        ),
        Some(CardContent::ParentFolder) => ("..".to_string(), String::new()),
    };
    let title_size = if lh < 480.0 { 34.0 } else { 46.0 };
    let title = super::text::ellipsize(&title, title_size, ui_weight(Weight::Bold), 700.0);
    // While focus travels toward the new card, its title fades in.
    let header_alpha = match (view.scroll, view.header_card) {
        (Some(_), Some(card)) => {
            smoothstep(1.35 - (card as f32 - view.focus_position).abs() * 1.35)
        }
        _ => 1.0,
    };
    canvas.text_centered(
        center_x,
        title_y - title_size * 0.42,
        title_size,
        Weight::Bold,
        brand::TEXT,
        header_alpha,
        &title,
    );
    if !meta.is_empty() {
        canvas.text_centered(
            center_x,
            title_y + title_size * 0.62,
            15.5,
            Weight::Regular,
            brand::TEXT_MUTED,
            header_alpha,
            &meta,
        );
    }

    if let Some(scroll) = view.scroll {
        draw_animated_shelf(canvas, view, scroll, lh);
    } else {
        // Shelf: unfocused cards first so the enlarged focus card sits on top.
        let focused_slot = view
            .focused_card
            .and_then(|index| index.checked_sub(view.first_visible))
            .filter(|slot| *slot < geometry::VISIBLE_CARDS);
        for slot in 0..geometry::VISIBLE_CARDS {
            let index = view.first_visible + slot;
            let Some(card) = view.cards.get(index) else {
                break;
            };
            if Some(slot) == focused_slot {
                continue;
            }
            let (x, y, w, h) = geometry::card_rect(slot, lh);
            draw_card(canvas, card, x, y, w, h, false);
        }
        if let Some(slot) = focused_slot {
            let (x, y, w, h) = geometry::focused_card_rect(slot, lh);
            draw_card(
                canvas,
                &view.cards[view.first_visible + slot],
                x,
                y,
                w,
                h,
                true,
            );
        }
        // Scroll affordances when more cards exist off-screen.
        if view.first_visible > 0 {
            let cy = geometry::shelf_center_y(lh);
            canvas.polyline(
                &[(92.0, cy - 10.0), (84.0, cy), (92.0, cy + 10.0)],
                2.5,
                brand::TEXT,
                0.6,
            );
        }
    }
    canvas.alpha_scale = 1.0;
    if let Some(message) = view.message {
        draw_toast(canvas, message);
    }
    if view.show_hints {
        draw_hints(canvas, &view.hints, view.input, view.focused_hint);
    }
}

/// Smooth-step easing used by shelf focus growth and header fades.
fn smoothstep(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Entrance progress (0..1) mapped to the opacity of a page's content.
pub fn entrance_alpha(progress: f32) -> f32 {
    smoothstep(progress)
}

/// Staggered progress for the `index`-th item of a list that is entering:
/// items start slightly later one after another.
pub fn staggered_progress(progress: f32, index: usize) -> f32 {
    smoothstep((progress * 1.6 - index as f32 * 0.09).clamp(0.0, 1.0))
}

/// Draws the shelf with a fractional scroll position. Cards grow in
/// proportion to how close they are to the animated focus, so focus travels
/// with the camera instead of jumping between slots.
fn draw_animated_shelf(canvas: &mut Canvas, view: &HomeView, scroll: f32, lh: f32) {
    let logical_width = canvas.width as f32 / canvas.scale;
    // Cards slide under the rail edge without painting over it.
    canvas.set_clip(Some((
        geometry::RAIL_WIDTH,
        0.0,
        (logical_width - geometry::RAIL_WIDTH).max(1.0),
        lh,
    )));
    let shelf_focused = view.focused_card.is_some();
    let mut order: Vec<usize> = (0..view.cards.len()).collect();
    order.sort_by(|a, b| {
        let da = (*a as f32 - view.focus_position).abs();
        let db = (*b as f32 - view.focus_position).abs();
        db.partial_cmp(&da).unwrap_or(std::cmp::Ordering::Equal)
    });
    for index in order {
        let (_, y, w, h) = geometry::card_rect(0, lh);
        let x = geometry::SHELF_X + (index as f32 - scroll) * geometry::CARD_STEP;
        if x + w * geometry::FOCUS_GROWTH < geometry::RAIL_WIDTH || x > logical_width {
            continue;
        }
        let closeness = if shelf_focused {
            smoothstep(1.0 - (index as f32 - view.focus_position).abs())
        } else {
            0.0
        };
        let growth = 1.0 + (geometry::FOCUS_GROWTH - 1.0) * closeness;
        let (gw, gh) = (w * growth, h * growth);
        draw_card(
            canvas,
            &view.cards[index],
            x - (gw - w) * 0.5,
            y - (gh - h) * 0.5,
            gw,
            gh,
            closeness > 0.5 && view.focused_card == Some(index),
        );
    }
    canvas.set_clip(None);
    if scroll > 0.05 {
        let cy = geometry::shelf_center_y(lh);
        canvas.polyline(
            &[(92.0, cy - 10.0), (84.0, cy), (92.0, cy + 10.0)],
            2.5,
            brand::TEXT,
            0.6,
        );
    }
}

fn draw_toast(canvas: &mut Canvas, message: &str) {
    let lh = canvas.logical_height();
    let size = 14.0;
    let text = super::text::ellipsize(message, size, ui_weight(Weight::Regular), 520.0);
    let w = Canvas::measure(size, Weight::Regular, &text) + 36.0;
    let (x, y, h) = (98.0, geometry::hint_baseline_y(lh) - 22.0, 34.0);
    canvas.shadow(x, y, w, h, h * 0.5, 8.0, 2.0, 0.4);
    canvas.rect(x, y, w, h, h * 0.5, brand::SURFACE_PANEL, 0.96);
    canvas.ring(x, y, w, h, h * 0.5, 1.0, brand::BORDER, 0.9);
    canvas.text(
        x + 18.0,
        y + (h - size * 0.7) * 0.5,
        size,
        Weight::Regular,
        brand::TEXT,
        1.0,
        &text,
    );
}

// ---------------------------------------------------------------------------
// Collection pages (Games, Favorites, Recent, Homebrew)
// ---------------------------------------------------------------------------

/// One game in a collection page.
pub struct CollectionItem<'a> {
    pub title: &'a str,
    pub extension: String,
    pub icon: Option<CardImage<'a>>,
    pub favorite: bool,
    pub recent: bool,
}

/// Selected-title panel (the Steam-style details rail).
pub struct CollectionDetail<'a> {
    pub item: CollectionItem<'a>,
    pub meta: String,
    pub status: String,
    pub play_label: String,
    pub favorite_label: String,
}

/// Everything a collection page needs, prepared by the library.
pub struct CollectionView<'a> {
    pub title: String,
    pub subtitle: String,
    pub count_label: String,
    /// Games / Recent / Homebrew tabs with the active one flagged.
    pub tabs: Vec<(String, bool)>,
    pub search_label: String,
    pub search_focused: bool,
    pub search_has_text: bool,
    pub filter_label: String,
    pub view_label: String,
    pub sort_label: String,
    pub grid_mode: bool,
    /// Visible window of items, starting at `first_index` in the full list.
    pub items: Vec<CollectionItem<'a>>,
    pub first_index: usize,
    pub selected: Option<usize>,
    pub empty: Option<(String, String, Option<String>)>,
    pub detail: Option<CollectionDetail<'a>>,
    pub detail_placeholder: String,
    pub rail: RailState,
    pub hints: Vec<Hint>,
    pub focused_hint: Option<usize>,
    pub input: InputMethod,
    pub status: &'a SystemStatus,
    pub message: Option<&'a str>,
    pub show_status_bar: bool,
    pub show_hints: bool,
    /// Page entrance progress, 0..1 (1 when settled).
    pub entrance: f32,
}

/// Pill used by the toolbar: filled when active, ghost otherwise.
fn draw_pill(canvas: &mut Canvas, x: f32, y: f32, w: f32, h: f32, active: bool, accent: bool) {
    if accent {
        canvas.shadow(x, y, w, h, h * 0.5, 10.0, 3.0, 0.45);
        canvas.rect(x, y, w, h, h * 0.5, canvas.accent, 1.0);
    } else if active {
        canvas.rect(x, y, w, h, h * 0.5, brand::SURFACE_SELECTED, 0.95);
        canvas.ring(x, y, w, h, h * 0.5, 1.0, brand::BORDER, 0.9);
    } else {
        canvas.rect(x, y, w, h, h * 0.5, brand::SURFACE_CARD, 0.72);
        canvas.ring(x, y, w, h, h * 0.5, 1.0, brand::BORDER, 0.45);
    }
}

fn draw_pill_label(canvas: &mut Canvas, x: f32, y: f32, w: f32, h: f32, label: &str, bold: bool) {
    let size = 13.5;
    let weight = if bold { Weight::Bold } else { Weight::Medium };
    let label = super::text::ellipsize(label, size, ui_weight(weight), w - 18.0);
    canvas.text_centered(
        x + w * 0.5,
        y + (h - size * 0.7) * 0.5,
        size,
        weight,
        brand::TEXT,
        1.0,
        &label,
    );
}

/// Action button of the details panel: an accent primary or a ghost secondary.
#[allow(clippy::too_many_arguments)]
fn draw_action_button(
    canvas: &mut Canvas,
    rect: (f32, f32, f32, f32),
    label: &str,
    badge: Option<&str>,
    primary: bool,
) {
    let (x, y, w, h) = rect;
    draw_pill(canvas, x, y, w, h, false, primary);
    let size = 13.5;
    let mut text_x = x + 18.0;
    if let Some(badge) = badge {
        let r = h * 0.5 - 4.0;
        let (cx, cy) = (x + 10.0 + r, y + h * 0.5);
        canvas.circle(cx, cy, r, brand::TEXT, if primary { 0.95 } else { 0.85 });
        let key_size = if badge.chars().count() > 1 { 9.5 } else { 12.0 };
        canvas.text_centered(
            cx,
            cy - key_size * 0.35,
            key_size,
            Weight::Bold,
            brand::SURFACE_BASE,
            1.0,
            badge,
        );
        text_x = cx + r + 10.0;
    }
    let label = super::text::ellipsize(
        label,
        size,
        ui_weight(Weight::Semibold),
        x + w - 12.0 - text_x,
    );
    canvas.text(
        text_x,
        y + (h - size * 0.7) * 0.5,
        size,
        Weight::Semibold,
        brand::TEXT,
        1.0,
        &label,
    );
}

fn draw_collection_list_row(
    canvas: &mut Canvas,
    item: &CollectionItem,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    selected: bool,
) {
    if selected {
        canvas.shadow(x, y, w, h, 12.0, 14.0, 4.0, 0.5);
        canvas.rect(x, y, w, h, 12.0, brand::SURFACE_SELECTED, 0.98);
        canvas.ring(x, y, w, h, 12.0, 2.0, canvas.accent, 1.0);
    } else {
        canvas.rect(x, y, w, h, 12.0, brand::SURFACE_CARD, 0.7);
        canvas.ring(x, y, w, h, 12.0, 1.0, brand::BORDER, 0.35);
    }
    let art = h - 10.0;
    draw_cover_art(
        canvas,
        item.title,
        item.icon,
        x + 6.0,
        y + 5.0,
        art,
        art,
        8.0,
    );
    let text_x = x + 6.0 + art + 14.0;
    let title = super::text::ellipsize(
        item.title,
        15.5,
        ui_weight(Weight::Semibold),
        w - (text_x - x) - 110.0,
    );
    canvas.text(
        text_x,
        y + h * 0.5 - 15.0,
        15.5,
        Weight::Semibold,
        brand::TEXT,
        1.0,
        &title,
    );
    let sub = if item.favorite {
        format!(".{}  ·  ★", item.extension)
    } else {
        format!(".{}", item.extension)
    };
    canvas.text(
        text_x,
        y + h * 0.5 + 5.0,
        11.5,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        &sub,
    );
    let tag = item.extension.to_ascii_uppercase();
    let tw = Canvas::measure(11.0, Weight::Semibold, &tag) + 18.0;
    let tx = x + w - tw - 14.0;
    canvas.rect(
        tx,
        y + h * 0.5 - 10.0,
        tw,
        20.0,
        10.0,
        brand::SURFACE_BASE,
        0.5,
    );
    canvas.text_centered(
        tx + tw * 0.5,
        y + h * 0.5 - 4.0,
        11.0,
        Weight::Semibold,
        brand::TEXT_MUTED,
        1.0,
        &tag,
    );
}

pub fn render_collection_on_background(canvas: &mut Canvas, view: &CollectionView) {
    use aceris_common::ui::library as geo;
    let lh = canvas.logical_height();
    let left = geometry::RAIL_WIDTH + 20.0;
    draw_rail(canvas, view.rail);
    if view.show_status_bar {
        draw_status_bar(canvas, view.status, view.input);
    }

    canvas.alpha_scale = entrance_alpha(view.entrance);
    // Header: large title, quiet subtitle, count chip on the right.
    canvas.text(
        left,
        16.0,
        30.0,
        Weight::Bold,
        brand::TEXT,
        1.0,
        &view.title,
    );
    canvas.text(
        left + 1.0,
        54.0,
        13.0,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        &view.subtitle,
    );
    let chip_w = Canvas::measure(12.0, Weight::Semibold, &view.count_label) + 24.0;
    canvas.rect(
        980.0 - chip_w - 48.0,
        28.0,
        chip_w,
        24.0,
        12.0,
        brand::SURFACE_BASE,
        0.45,
    );
    canvas.text_centered(
        980.0 - chip_w * 0.5 - 48.0,
        34.5,
        12.0,
        Weight::Semibold,
        brand::TEXT_MUTED,
        1.0,
        &view.count_label,
    );

    // Toolbar (geometry matches the hit-testing in `click_console_collection`).
    let tab_boxes = [(96.0, 86.0), (188.0, 100.0), (296.0, 112.0)];
    for ((label, active), (x, w)) in view.tabs.iter().zip(tab_boxes) {
        draw_pill(canvas, x, 78.0, w, 34.0, false, *active);
        draw_pill_label(canvas, x, 78.0, w, 34.0, label, *active);
    }
    // Search field with a magnifier and a clear button.
    let (sx, sw) = (420.0, 196.0);
    canvas.rect(
        sx,
        78.0,
        sw,
        34.0,
        17.0,
        brand::SURFACE_RAISED,
        if view.search_focused { 1.0 } else { 0.8 },
    );
    canvas.ring(
        sx,
        78.0,
        sw,
        34.0,
        17.0,
        if view.search_focused { 2.0 } else { 1.0 },
        if view.search_focused {
            canvas.accent
        } else {
            brand::BORDER
        },
        if view.search_focused { 1.0 } else { 0.5 },
    );
    draw_icon(
        canvas,
        Icon::Search,
        sx + 20.0,
        95.0,
        16.0,
        brand::TEXT_MUTED,
        1.0,
    );
    let label = super::text::ellipsize(
        &view.search_label,
        13.5,
        ui_weight(Weight::Regular),
        sw - 52.0,
    );
    canvas.text(
        sx + 36.0,
        88.0,
        13.5,
        Weight::Regular,
        if view.search_focused || view.search_has_text {
            brand::TEXT
        } else {
            brand::TEXT_MUTED
        },
        1.0,
        &label,
    );
    canvas.circle(633.0, 95.0, 12.0, brand::SURFACE_CARD, 0.8);
    canvas.polyline(&[(628.5, 90.5), (637.5, 99.5)], 1.6, brand::TEXT_MUTED, 1.0);
    canvas.polyline(&[(637.5, 90.5), (628.5, 99.5)], 1.6, brand::TEXT_MUTED, 1.0);
    for (x, w, text, active) in [
        (654.0, 112.0, view.filter_label.as_str(), false),
        (768.0, 96.0, view.view_label.as_str(), view.grid_mode),
        (870.0, 110.0, view.sort_label.as_str(), false),
    ] {
        draw_pill(canvas, x, 78.0, w, 34.0, active, false);
        draw_pill_label(canvas, x, 78.0, w, 34.0, text, false);
    }

    let content_height = geo::details_panel_height(lh);

    // Items or empty state.
    if let Some((title, subtitle, action)) = &view.empty {
        let (px, py, pw) = (96.0, 142.0, 550.0);
        canvas.rect(px, py, pw, content_height, 18.0, brand::SURFACE_PANEL, 0.78);
        canvas.ring(px, py, pw, content_height, 18.0, 1.0, brand::BORDER, 0.55);
        let (cx, cy) = (px + pw * 0.5, py + content_height * 0.5 - 38.0);
        canvas.circle(cx, cy, 36.0, brand::SURFACE_BASE, 0.55);
        canvas.arc(cx, cy, 36.0, 0.0, 360.0, 1.6, canvas.accent, 0.8);
        draw_icon(canvas, Icon::Folder, cx, cy, 34.0, brand::TEXT, 0.95);
        canvas.text_centered(cx, cy + 52.0, 21.0, Weight::Bold, brand::TEXT, 1.0, title);
        let sub = super::text::ellipsize(subtitle, 14.0, ui_weight(Weight::Regular), pw - 48.0);
        canvas.text_centered(
            cx,
            cy + 82.0,
            14.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            1.0,
            &sub,
        );
        if let Some(action) = action {
            let bw = (Canvas::measure(13.5, Weight::Semibold, action) + 78.0).max(168.0);
            let badge = match view.input {
                InputMethod::Gamepad => Some(HintAction::Confirm.gamepad_label()),
                InputMethod::Keyboard => Some(HintAction::Confirm.keyboard_label()),
                _ => None,
            };
            draw_action_button(
                canvas,
                (cx - bw * 0.5, cy + 112.0, bw, 34.0),
                action,
                badge,
                true,
            );
        }
    } else if view.grid_mode {
        // Unselected tiles first so the focused one is drawn on top.
        let draw_tile = |canvas: &mut Canvas, slot: usize, item: &CollectionItem, focused: bool| {
            let column = slot % geo::GRID_COLUMNS;
            let row = slot / geo::GRID_COLUMNS;
            let x = geo::GRID_ORIGIN_X + column as f32 * geo::GRID_STEP_X;
            let y = geo::GRID_TOP + row as f32 * geo::GRID_STEP_Y;
            let content = CardContent::Game {
                title: item.title,
                extension: item.extension.clone(),
                icon: item.icon,
                favorite: item.favorite,
            };
            if focused {
                let grow = 5.0;
                let (fx, fy, fw, fh) = (
                    x - grow,
                    y - grow,
                    geo::GRID_CARD_WIDTH + grow * 2.0,
                    geo::GRID_CARD_HEIGHT + grow * 2.0,
                );
                draw_card(canvas, &content, fx, fy, fw, fh, true);
                canvas.ring(
                    fx - 2.0,
                    fy - 2.0,
                    fw + 4.0,
                    fh + 4.0,
                    11.0,
                    3.0,
                    canvas.accent,
                    1.0,
                );
            } else {
                draw_card(
                    canvas,
                    &content,
                    x,
                    y,
                    geo::GRID_CARD_WIDTH,
                    geo::GRID_CARD_HEIGHT,
                    false,
                );
            }
        };
        for (slot, item) in view.items.iter().enumerate() {
            if view.selected != Some(slot) {
                draw_tile(canvas, slot, item, false);
            }
        }
        if let Some(slot) = view.selected {
            if let Some(item) = view.items.get(slot) {
                draw_tile(canvas, slot, item, true);
            }
        }
    } else {
        for (slot, item) in view.items.iter().enumerate() {
            let y = geo::GRID_TOP - 3.0 + slot as f32 * 54.0;
            draw_collection_list_row(
                canvas,
                item,
                96.0,
                y,
                550.0,
                48.0,
                view.selected == Some(slot),
            );
        }
    }

    // Details rail.
    let panel_h = geo::details_panel_height(lh);
    let (dx, dy, dw) = (
        geo::DETAILS_PANEL_X,
        geo::DETAILS_PANEL_TOP,
        geo::DETAILS_PANEL_WIDTH,
    );
    canvas.shadow(dx, dy, dw, panel_h, 18.0, 22.0, 8.0, 0.5);
    canvas.rect(dx, dy, dw, panel_h, 18.0, brand::SURFACE_PANEL, 0.9);
    canvas.ring(dx, dy, dw, panel_h, 18.0, 1.0, brand::BORDER, 0.6);
    if let Some(detail) = &view.detail {
        let art = geo::details_art_size(lh);
        let art_x = geo::DETAILS_CENTER_X - art * 0.5;
        let art_y = geo::details_art_top(lh);
        canvas.shadow(art_x, art_y, art, art, 14.0, 18.0, 6.0, 0.6);
        draw_cover_art(
            canvas,
            detail.item.title,
            detail.item.icon,
            art_x,
            art_y,
            art,
            art,
            14.0,
        );
        let title =
            super::text::ellipsize(detail.item.title, 19.0, ui_weight(Weight::Bold), dw - 40.0);
        canvas.text_centered(
            geo::DETAILS_CENTER_X,
            geo::details_title_y(lh) - 8.0,
            19.0,
            Weight::Bold,
            brand::TEXT,
            1.0,
            &title,
        );
        canvas.text_centered(
            geo::DETAILS_CENTER_X,
            geo::details_metadata_y(lh) - 2.0,
            12.5,
            Weight::Regular,
            brand::TEXT_MUTED,
            1.0,
            &detail.meta,
        );
        let status_color = if detail.item.favorite {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT_MUTED
        };
        let sw = Canvas::measure(11.5, Weight::Semibold, &detail.status) + 22.0;
        let sy = geo::details_metadata_y(lh) + 20.0;
        canvas.rect(
            geo::DETAILS_CENTER_X - sw * 0.5,
            sy,
            sw,
            22.0,
            11.0,
            brand::SURFACE_BASE,
            0.45,
        );
        canvas.text_centered(
            geo::DETAILS_CENTER_X,
            sy + 5.5,
            11.5,
            Weight::Semibold,
            status_color,
            1.0,
            &detail.status,
        );
        if lh >= 520.0 {
            canvas.rect(
                dx + 24.0,
                dy + 232.0,
                dw - 48.0,
                1.0,
                0.0,
                brand::BORDER,
                0.6,
            );
            let (play_badge, fav_badge) = match view.input {
                InputMethod::Gamepad => (
                    Some(HintAction::Confirm.gamepad_label()),
                    Some(HintAction::Favorite.gamepad_label()),
                ),
                InputMethod::Keyboard => (
                    Some(HintAction::Confirm.keyboard_label()),
                    Some(HintAction::Favorite.keyboard_label()),
                ),
                _ => (None, None),
            };
            let bx = geo::DETAILS_HINT_HIT_LEFT;
            let bw = geo::DETAILS_HINT_HIT_RIGHT - geo::DETAILS_HINT_HIT_LEFT;
            let play_top = geo::DETAILS_PLAY_HINT_TOP - geo::DETAILS_HINT_HIT_INSET;
            let fav_top = geo::DETAILS_FAVORITE_HINT_TOP - geo::DETAILS_HINT_HIT_INSET;
            draw_action_button(
                canvas,
                (bx, play_top, bw, 28.0),
                &detail.play_label,
                play_badge,
                true,
            );
            draw_action_button(
                canvas,
                (bx, fav_top, bw, 28.0),
                &detail.favorite_label,
                fav_badge,
                false,
            );
        }
    } else {
        let (cx, cy) = (geo::DETAILS_CENTER_X, dy + panel_h * 0.4);
        canvas.circle(cx, cy, 34.0, brand::SURFACE_BASE, 0.5);
        draw_icon(canvas, Icon::Games, cx, cy, 30.0, brand::TEXT_MUTED, 0.9);
        canvas.text_centered(
            cx,
            cy + 52.0,
            13.5,
            Weight::Medium,
            brand::TEXT_MUTED,
            1.0,
            &view.detail_placeholder,
        );
    }

    canvas.alpha_scale = 1.0;
    if let Some(message) = view.message {
        draw_toast(canvas, message);
    }
    if view.show_hints {
        draw_hints(canvas, &view.hints, view.input, view.focused_hint);
    }
}

/// Cover artwork without the title scrim (details panel and list rows).
#[allow(clippy::too_many_arguments)]
pub fn draw_cover_art(
    canvas: &mut Canvas,
    title: &str,
    icon: Option<CardImage<'_>>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
) {
    canvas.set_clip(Some((x, y, w, h)));
    match icon {
        Some(icon) => canvas.image(&icon, x, y, w, h, radius, 1.0),
        None => {
            let (light, dark) = title_palette(title);
            canvas.rect_vgradient(x, y, w, h, radius, light, dark, 1.0);
            let (cx, cy) = (x + w * 0.5, y + h * 0.5);
            canvas.circle_rgb(
                x + w * 0.85,
                y + h * 0.1,
                w * 0.45,
                mix(light, [255.0; 3], 0.12),
                0.35,
            );
            canvas.circle_rgb(x + w * 0.12, y + h * 0.9, w * 0.32, dark, 0.35);
            canvas.circle(cx, cy, w * 0.30, brand::SURFACE_SHADOW, 0.25);
            canvas.arc(
                cx,
                cy,
                w * 0.30,
                0.0,
                360.0,
                (w * 0.02).max(1.2),
                brand::TEXT,
                0.55,
            );
            let size = w * 0.40;
            canvas.text_centered(
                cx,
                cy - size * 0.35,
                size,
                Weight::Bold,
                brand::TEXT,
                0.95,
                &initial(title),
            );
        }
    }
    canvas.set_clip(None);
}

// ---------------------------------------------------------------------------
// Folder browser
// ---------------------------------------------------------------------------

/// Focus zones of the browser page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserFocus {
    #[default]
    Items,
    Toolbar,
    Rail,
}

pub struct BrowserView<'a> {
    pub path_label: String,
    pub pinned: bool,
    pub pins: Vec<String>,
    pub items: Vec<CardContent<'a>>,
    pub first_visible: usize,
    pub selected: usize,
    pub focus: BrowserFocus,
    pub toolbar_selected: usize,
    pub list_view: bool,
    pub rail: RailState,
    pub hints: Vec<Hint>,
    pub focused_hint: Option<usize>,
    pub input: InputMethod,
    pub status: &'a SystemStatus,
    pub message: Option<&'a str>,
}

pub fn render_browser(canvas: &mut Canvas, view: &BrowserView) {
    use geometry::*;
    let lh = canvas.logical_height();
    draw_background(canvas);
    draw_rail(canvas, view.rail);
    draw_status_bar(canvas, view.status, view.input);
    canvas.text(
        BROWSER_LEFT,
        22.0,
        22.0,
        Weight::Bold,
        brand::TEXT,
        1.0,
        "Jogos",
    );

    // Path bar.
    let bar_w = BROWSER_RIGHT - BROWSER_LEFT;
    canvas.rect(
        BROWSER_LEFT,
        TOOLBAR_TOP,
        bar_w,
        TOOLBAR_HEIGHT,
        12.0,
        brand::SURFACE_SHADOW,
        0.45,
    );
    draw_icon(
        canvas,
        Icon::Folder,
        BROWSER_LEFT + 22.0,
        TOOLBAR_TOP + TOOLBAR_HEIGHT * 0.5,
        20.0,
        brand::TEXT_MUTED,
        1.0,
    );
    let buttons = browser_button_rects(view.pinned);
    let path_space = buttons.first().map_or(bar_w, |(_, r)| r.0) - BROWSER_LEFT - 50.0;
    let path = tail_ellipsize(&view.path_label, 15.0, Weight::Medium, path_space);
    canvas.text(
        BROWSER_LEFT + 40.0,
        TOOLBAR_TOP + (TOOLBAR_HEIGHT - 15.0 * 0.7) * 0.5,
        15.0,
        Weight::Medium,
        brand::TEXT,
        1.0,
        &path,
    );
    for (index, (button, (x, y, w, h))) in buttons.iter().enumerate() {
        let focused = view.focus == BrowserFocus::Toolbar && view.toolbar_selected == index;
        let active = *button == BrowserButton::Pin && view.pinned;
        canvas.rect(
            *x,
            *y,
            *w,
            *h,
            h * 0.5,
            if focused {
                brand::SURFACE_SELECTED
            } else {
                brand::SURFACE_RAISED
            },
            0.95,
        );
        if focused {
            canvas.ring(
                *x - 2.0,
                *y - 2.0,
                w + 4.0,
                h + 4.0,
                (h + 4.0) * 0.5,
                2.2,
                canvas.accent,
                1.0,
            );
        }
        let icon = match button {
            BrowserButton::Home => Icon::Home,
            BrowserButton::Up => Icon::Up,
            BrowserButton::Pin => Icon::Pin,
            BrowserButton::Browse => Icon::Search,
        };
        draw_icon(
            canvas,
            icon,
            x + 17.0,
            y + h * 0.5,
            16.0,
            if active { canvas.accent } else { brand::TEXT },
            1.0,
        );
        canvas.text(
            x + 30.0,
            y + (h - TOOLBAR_FONT * 0.7) * 0.5,
            TOOLBAR_FONT,
            Weight::Medium,
            brand::TEXT,
            1.0,
            button.label(view.pinned),
        );
    }

    // Pinned folders (PPSSPP keeps them as quick shortcuts above the grid).
    if !view.pins.is_empty() {
        let mut x = BROWSER_LEFT + 4.0;
        let y = TOOLBAR_TOP + TOOLBAR_HEIGHT + 2.0;
        let label = "Fixadas:";
        canvas.text(
            x,
            y + 2.0,
            11.5,
            Weight::Medium,
            brand::TEXT_SUBTLE,
            1.0,
            label,
        );
        x += Canvas::measure(11.5, Weight::Medium, label) + 8.0;
        for pin in view.pins.iter().take(6) {
            let text = super::text::ellipsize(pin, 11.5, ui_weight(Weight::Regular), 140.0);
            let w = canvas.text(
                x,
                y + 2.0,
                11.5,
                Weight::Regular,
                brand::TEXT_MUTED,
                1.0,
                &text,
            );
            x += w + 16.0;
            if x > BROWSER_RIGHT - 120.0 {
                break;
            }
        }
    }

    if view.items.is_empty() {
        let cy = GRID_TOP + 120.0;
        draw_icon(
            canvas,
            Icon::Folder,
            538.0,
            cy,
            48.0,
            brand::TEXT_MUTED,
            0.8,
        );
        canvas.text_centered(
            538.0,
            cy + 42.0,
            18.0,
            Weight::Semibold,
            brand::TEXT,
            1.0,
            "Nenhum jogo nesta pasta",
        );
        canvas.text_centered(
            538.0,
            cy + 70.0,
            14.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            1.0,
            "Use Procurar… para escolher outra pasta",
        );
    } else if view.list_view {
        let rows = list_visible_rows(lh);
        for (visible, item) in view
            .items
            .iter()
            .enumerate()
            .skip(view.first_visible)
            .take(rows)
        {
            let slot = visible - view.first_visible;
            let (x, y, w, h) = list_row_rect(slot);
            let focused = view.focus == BrowserFocus::Items && view.selected == visible;
            draw_list_row(canvas, item, x, y, w, h, focused);
        }
    } else {
        let per_page = grid_visible_rows(lh) * GRID_COLUMNS;
        let mut focused_rect = None;
        for (visible, item) in view
            .items
            .iter()
            .enumerate()
            .skip(view.first_visible)
            .take(per_page)
        {
            let slot = visible - view.first_visible;
            let (x, y, w, h) = grid_tile_rect(slot, lh);
            let focused = view.focus == BrowserFocus::Items && view.selected == visible;
            if focused {
                focused_rect = Some((item, (x, y, w, h)));
                continue;
            }
            draw_tile(canvas, item, x, y, w, h, false);
        }
        if let Some((item, (x, y, w, h))) = focused_rect {
            draw_tile(canvas, item, x, y, w, h, true);
        }
        let total_rows = view.items.len().div_ceil(GRID_COLUMNS);
        let first_row = view.first_visible / GRID_COLUMNS;
        draw_scrollbar(canvas, first_row, grid_visible_rows(lh), total_rows, lh);
    }

    if let Some(message) = view.message {
        draw_toast(canvas, message);
    }
    draw_hints(canvas, &view.hints, view.input, view.focused_hint);
}

fn draw_scrollbar(canvas: &mut Canvas, first: usize, visible: usize, total: usize, lh: f32) {
    if total <= visible {
        return;
    }
    let top = geometry::GRID_TOP;
    let height = geometry::hint_baseline_y(lh) - 30.0 - top;
    let x = geometry::BROWSER_RIGHT + 8.0;
    canvas.rect(x, top, 4.0, height, 2.0, brand::TEXT, 0.12);
    let thumb = (height * visible as f32 / total as f32).max(24.0);
    let max_first = (total - visible).max(1) as f32;
    let y = top + (height - thumb) * (first as f32 / max_first).min(1.0);
    canvas.rect(x, y, 4.0, thumb, 2.0, brand::TEXT, 0.6);
}

/// Square grid tile: artwork area with the name underneath (browser style).
#[allow(clippy::too_many_arguments)]
fn draw_tile(
    canvas: &mut Canvas,
    item: &CardContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    focused: bool,
) {
    let radius = 10.0;
    canvas.shadow(
        x,
        y,
        w,
        h,
        radius,
        if focused { 16.0 } else { 8.0 },
        4.0,
        if focused { 0.7 } else { 0.45 },
    );
    canvas.rect(
        x,
        y,
        w,
        h,
        radius,
        if focused {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
        0.92,
    );
    let label_h = 40.0;
    let art = (h - label_h - 14.0).min(w - 20.0);
    let (ax, ay) = (x + (w - art) * 0.5, y + 10.0);
    let (name, detail): (String, String) = match item {
        CardContent::Game {
            title,
            extension,
            icon,
            favorite,
        } => {
            match icon {
                Some(icon) => {
                    canvas.shadow(ax, ay, art, art, art * 0.14, 6.0, 3.0, 0.5);
                    canvas.image(icon, ax, ay, art, art, art * 0.14, 1.0);
                }
                None => {
                    let (light, dark) = title_palette(title);
                    canvas.rect_vgradient(ax, ay, art, art, art * 0.14, light, dark, 1.0);
                    let size = art * 0.44;
                    canvas.text_centered(
                        ax + art * 0.5,
                        ay + art * 0.5 - size * 0.35,
                        size,
                        Weight::Bold,
                        brand::TEXT,
                        0.95,
                        &initial(title),
                    );
                }
            }
            if *favorite {
                draw_icon(
                    canvas,
                    Icon::Star,
                    ax + art - 12.0,
                    ay + 12.0,
                    14.0,
                    canvas.accent,
                    1.0,
                );
            }
            (title.to_string(), extension.to_ascii_uppercase())
        }
        CardContent::Folder { name, detail } => {
            canvas.rect(
                ax,
                ay + art * 0.12,
                art,
                art * 0.76,
                art * 0.1,
                brand::TEXT,
                0.10,
            );
            draw_icon(
                canvas,
                Icon::Folder,
                ax + art * 0.5,
                ay + art * 0.5,
                art * 0.62,
                brand::TEXT,
                0.92,
            );
            (name.to_string(), detail.clone())
        }
        CardContent::ParentFolder => {
            draw_icon(
                canvas,
                Icon::Up,
                ax + art * 0.5,
                ay + art * 0.5,
                art * 0.5,
                brand::TEXT,
                0.92,
            );
            ("..".to_string(), "Pasta acima".to_string())
        }
        CardContent::Import => {
            draw_icon(
                canvas,
                Icon::Import,
                ax + art * 0.5,
                ay + art * 0.5,
                art * 0.5,
                brand::TEXT,
                0.92,
            );
            ("Importar".to_string(), String::new())
        }
    };
    let name = super::text::ellipsize(&name, 13.5, ui_weight(Weight::Semibold), w - 16.0);
    canvas.text_centered(
        x + w * 0.5,
        y + h - label_h + 4.0,
        13.5,
        Weight::Semibold,
        brand::TEXT,
        1.0,
        &name,
    );
    canvas.text_centered(
        x + w * 0.5,
        y + h - label_h + 23.0,
        11.0,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        &detail,
    );
    if focused {
        canvas.ring(
            x - 3.0,
            y - 3.0,
            w + 6.0,
            h + 6.0,
            radius + 3.0,
            3.0,
            canvas.accent,
            1.0,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_list_row(
    canvas: &mut Canvas,
    item: &CardContent,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    focused: bool,
) {
    canvas.rect(
        x,
        y,
        w,
        h,
        10.0,
        if focused {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
        if focused { 0.95 } else { 0.7 },
    );
    if focused {
        canvas.ring(
            x - 2.0,
            y - 2.0,
            w + 4.0,
            h + 4.0,
            12.0,
            2.5,
            canvas.accent,
            1.0,
        );
    }
    let icon_size = h - 12.0;
    let (ix, iy) = (x + 8.0, y + 6.0);
    let (name, detail) = match item {
        CardContent::Game {
            title,
            extension,
            icon,
            favorite,
        } => {
            match icon {
                Some(icon) => canvas.image(icon, ix, iy, icon_size, icon_size, 6.0, 1.0),
                None => {
                    let (light, dark) = title_palette(title);
                    canvas.rect_vgradient(ix, iy, icon_size, icon_size, 6.0, light, dark, 1.0);
                    canvas.text_centered(
                        ix + icon_size * 0.5,
                        iy + icon_size * 0.5 - 6.0,
                        17.0,
                        Weight::Bold,
                        brand::TEXT,
                        1.0,
                        &initial(title),
                    );
                }
            }
            let detail = if *favorite {
                format!("{}  •  Favorito", extension.to_ascii_uppercase())
            } else {
                extension.to_ascii_uppercase()
            };
            (title.to_string(), detail)
        }
        CardContent::Folder { name, detail } => {
            draw_icon(
                canvas,
                Icon::Folder,
                ix + icon_size * 0.5,
                iy + icon_size * 0.5,
                icon_size * 0.8,
                brand::TEXT,
                0.9,
            );
            (name.to_string(), detail.clone())
        }
        CardContent::ParentFolder => {
            draw_icon(
                canvas,
                Icon::Up,
                ix + icon_size * 0.5,
                iy + icon_size * 0.5,
                icon_size * 0.7,
                brand::TEXT,
                0.9,
            );
            ("..".to_string(), "Pasta acima".to_string())
        }
        CardContent::Import => ("Importar".to_string(), String::new()),
    };
    let name = super::text::ellipsize(
        &name,
        15.0,
        ui_weight(Weight::Semibold),
        w - icon_size - 180.0,
    );
    canvas.text(
        ix + icon_size + 14.0,
        y + (h - 15.0 * 0.7) * 0.5,
        15.0,
        Weight::Semibold,
        brand::TEXT,
        1.0,
        &name,
    );
    canvas.text_right(
        x + w - 16.0,
        y + (h - 12.0 * 0.7) * 0.5,
        12.0,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        &detail,
    );
}

/// Ellipsizes from the start, keeping the end of a path visible.
pub fn tail_ellipsize(text: &str, size: f32, weight: Weight, max_width: f32) -> String {
    if Canvas::measure(size, weight, text) <= max_width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for start in 1..chars.len() {
        let candidate: String = std::iter::once('…')
            .chain(chars[start..].iter().copied())
            .collect();
        if Canvas::measure(size, weight, &candidate) <= max_width {
            return candidate;
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// System settings (landscape)
// ---------------------------------------------------------------------------

/// Layout of the settings page, shared by drawing and hit-testing.
pub mod settings_geometry {
    use super::geometry::RAIL_WIDTH;

    pub const TAB_X: f32 = RAIL_WIDTH + 24.0;
    pub const TAB_W: f32 = 226.0;
    pub const TAB_H: f32 = 56.0;
    pub const TAB_GAP: f32 = 8.0;
    pub const TAB_TOP: f32 = 100.0;
    pub const PANEL_X: f32 = TAB_X + TAB_W + 22.0;
    pub const PANEL_RIGHT: f32 = 976.0;
    pub const PANEL_TOP: f32 = 88.0;
    pub const ROW_H: f32 = 54.0;
    /// Space above the first row for the section title and description.
    pub const ROWS_OFFSET: f32 = 74.0;
    const BOTTOM_MARGIN: f32 = 74.0;

    pub fn tab_rect(index: usize) -> (f32, f32, f32, f32) {
        (
            TAB_X,
            TAB_TOP + index as f32 * (TAB_H + TAB_GAP),
            TAB_W,
            TAB_H,
        )
    }

    pub fn panel_rect(logical_height: f32) -> (f32, f32, f32, f32) {
        (
            PANEL_X,
            PANEL_TOP,
            PANEL_RIGHT - PANEL_X,
            (logical_height - PANEL_TOP - BOTTOM_MARGIN).max(120.0),
        )
    }

    /// How many rows fit in the panel.
    pub fn visible_rows(logical_height: f32) -> usize {
        let (_, _, _, h) = panel_rect(logical_height);
        (((h - ROWS_OFFSET - 10.0) / ROW_H).floor() as usize).max(1)
    }

    /// Rectangle of the `slot`-th visible row.
    pub fn row_rect(logical_height: f32, slot: usize) -> (f32, f32, f32, f32) {
        let (x, y, w, _) = panel_rect(logical_height);
        (
            x + 10.0,
            y + ROWS_OFFSET + slot as f32 * ROW_H,
            w - 20.0,
            ROW_H - 4.0,
        )
    }

    /// Height of a group header band drawn above the first row of a group.
    pub const HEADER_H: f32 = 26.0;

    /// One visible row with its optional group header.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct RowSlot {
        pub index: usize,
        pub rect: (f32, f32, f32, f32),
        /// Top of the header band when this row opens a group.
        pub header_y: Option<f32>,
    }

    /// Rows visible for a given selection, with group headers consuming
    /// their own height. Shared by drawing and hit-testing.
    pub fn layout(logical_height: f32, headers: &[bool], selected: usize) -> Vec<RowSlot> {
        let (px, py, pw, ph) = panel_rect(logical_height);
        let available = ph - ROWS_OFFSET - 10.0;
        let height_of = |index: usize| ROW_H + if headers[index] { HEADER_H } else { 0.0 };
        if headers.is_empty() {
            return Vec::new();
        }
        let selected = selected.min(headers.len() - 1);
        // Scroll just far enough to keep the selection (and its header) in view.
        let mut first = 0;
        while first < selected && (first..=selected).map(height_of).sum::<f32>() > available {
            first += 1;
        }
        let mut slots = Vec::new();
        let mut cursor = py + ROWS_OFFSET;
        let limit = py + ROWS_OFFSET + available;
        for (index, has_header) in headers.iter().copied().enumerate().skip(first) {
            let height = height_of(index);
            if cursor + height > limit + 0.5 && !slots.is_empty() {
                break;
            }
            let header_y = has_header.then_some(cursor);
            let top = cursor + if has_header { HEADER_H } else { 0.0 };
            slots.push(RowSlot {
                index,
                rect: (px + 10.0, top, pw - 20.0, ROW_H - 4.0),
                header_y,
            });
            cursor += height;
        }
        slots
    }

    /// First visible row such that `selected` stays in view.
    pub fn first_visible(total: usize, selected: usize, visible: usize) -> usize {
        if total <= visible {
            return 0;
        }
        selected.saturating_sub(visible - 1).min(total - visible)
    }

    pub fn tab_at(x: f32, y: f32, count: usize) -> Option<usize> {
        (0..count).find(|&index| {
            let (tx, ty, tw, th) = tab_rect(index);
            x >= tx && x < tx + tw && y >= ty && y < ty + th
        })
    }

    /// The visible slot under a point, if any (`count` = rows on screen).
    pub fn row_slot_at(logical_height: f32, x: f32, y: f32, count: usize) -> Option<usize> {
        (0..count).find(|&slot| {
            let (rx, ry, rw, rh) = row_rect(logical_height, slot);
            x >= rx && x < rx + rw && y >= ry && y < ry + rh
        })
    }
}

/// One category in the settings list.
#[derive(Clone, Debug)]
pub struct SettingsTab {
    pub icon: Icon,
    pub label: String,
    pub detail: String,
}

/// The value shown on the right of a setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsValue {
    /// A choice that cycles when activated.
    Choice(String),
    /// An on/off switch.
    Toggle(bool),
    /// Opens something (a picker, a folder) when activated.
    Action(String),
}

#[derive(Clone, Debug)]
pub struct SettingsRow {
    /// Caption drawn above the first row of a group.
    pub group: Option<String>,
    pub label: String,
    pub detail: String,
    pub value: SettingsValue,
    pub enabled: bool,
}

pub struct SettingsView<'a> {
    pub title: String,
    pub tabs: Vec<SettingsTab>,
    pub active_tab: usize,
    /// True while the category list (not the rows) has controller focus.
    pub tabs_focused: bool,
    pub section_title: String,
    pub section_detail: String,
    pub rows: Vec<SettingsRow>,
    pub selected_row: usize,
    pub footer: Option<String>,
    pub rail: RailState,
    pub hints: Vec<Hint>,
    pub input: InputMethod,
    pub status: &'a SystemStatus,
    pub show_status_bar: bool,
    pub show_hints: bool,
    /// Page entrance progress, 0..1 (1 when settled).
    pub entrance: f32,
    /// Progress of the current section switch, 0..1; rows rise in one by one.
    pub section_entrance: f32,
}

fn draw_toggle(canvas: &mut Canvas, right: f32, cy: f32, on: bool, enabled: bool, on_light: bool) {
    let (w, h) = (42.0, 24.0);
    let x = right - w;
    let y = cy - h * 0.5;
    let alpha = if enabled { 1.0 } else { 0.45 };
    if on {
        canvas.rect(x, y, w, h, h * 0.5, canvas.accent, alpha);
    } else {
        let track = if on_light {
            brand::SURFACE_BASE
        } else {
            brand::TEXT_MUTED
        };
        canvas.rect(x, y, w, h, h * 0.5, track, 0.35 * alpha);
    }
    let knob_x = if on { x + w - h * 0.5 } else { x + h * 0.5 };
    canvas.circle(
        knob_x,
        cy + 0.8,
        h * 0.5 - 2.0,
        brand::SURFACE_SHADOW,
        0.35 * alpha,
    );
    canvas.circle(knob_x, cy, h * 0.5 - 2.5, brand::TEXT, alpha);
}

/// Draws the System Settings page in the style of current console menus.
pub fn render_settings_on_background(canvas: &mut Canvas, view: &SettingsView) {
    use settings_geometry::*;
    let lh = canvas.logical_height();
    draw_rail(canvas, view.rail);
    if view.show_status_bar {
        draw_status_bar(canvas, view.status, view.input);
    }

    canvas.alpha_scale = entrance_alpha(view.entrance);
    // Header: round gear badge and page title.
    let (hx, hy) = (RAIL_X_AFTER + 14.0, 50.0);
    canvas.circle(hx, hy, 17.0, canvas.accent, 0.95);
    draw_icon(canvas, Icon::Gear, hx, hy, 19.0, brand::TEXT, 1.0);
    canvas.text(
        hx + 28.0,
        hy - 11.0,
        25.0,
        Weight::Bold,
        brand::TEXT,
        1.0,
        &view.title,
    );

    // Category list.
    for (index, tab) in view.tabs.iter().enumerate() {
        let (x, y, w, h) = tab_rect(index);
        let active = index == view.active_tab;
        let on_light = active && view.tabs_focused;
        if on_light {
            // Same focus language as the launcher and quick menu: a light pill.
            canvas.shadow(x, y, w, h, h * 0.5, 10.0, 4.0, 0.35);
            canvas.rect(x, y, w, h, h * 0.5, brand::TEXT, 1.0);
        } else if active {
            canvas.rect(x, y, w, h, h * 0.5, brand::TEXT, 0.13);
        }
        let badge_alpha = if active { 1.0 } else { 0.62 };
        if on_light {
            canvas.circle(x + 30.0, y + h * 0.5, 17.0, brand::SURFACE_BASE, 0.1);
        } else {
            canvas.circle(
                x + 30.0,
                y + h * 0.5,
                17.0,
                brand::SURFACE_BUTTON,
                badge_alpha,
            );
        }
        draw_icon(
            canvas,
            tab.icon,
            x + 30.0,
            y + h * 0.5,
            19.0,
            if on_light {
                brand::SURFACE_BASE
            } else if active {
                canvas.accent
            } else {
                brand::TEXT_MUTED
            },
            1.0,
        );
        let label = super::text::ellipsize(&tab.label, 15.0, ui_weight(Weight::Semibold), w - 74.0);
        let detail =
            super::text::ellipsize(&tab.detail, 11.0, ui_weight(Weight::Regular), w - 74.0);
        canvas.text(
            x + 58.0,
            y + 12.0,
            15.0,
            Weight::Semibold,
            if on_light {
                brand::SURFACE_BASE
            } else if active {
                brand::TEXT
            } else {
                brand::TEXT_MUTED
            },
            1.0,
            &label,
        );
        canvas.text(
            x + 58.0,
            y + 33.0,
            11.0,
            Weight::Regular,
            if on_light {
                brand::SURFACE_BASE
            } else {
                brand::TEXT_SUBTLE
            },
            1.0,
            &detail,
        );
    }

    // Right-hand panel.
    let (px, py, pw, ph) = panel_rect(lh);
    canvas.shadow(px, py, pw, ph, 22.0, 14.0, 6.0, 0.45);
    canvas.rect(px, py, pw, ph, 22.0, brand::SURFACE_SHADOW, 0.46);
    canvas.ring(px, py, pw, ph, 22.0, 1.0, brand::BORDER, 0.4);
    canvas.text(
        px + 24.0,
        py + 20.0,
        18.0,
        Weight::Bold,
        brand::TEXT,
        1.0,
        &view.section_title,
    );
    let description = super::text::ellipsize(
        &view.section_detail,
        12.0,
        ui_weight(Weight::Regular),
        pw - 48.0,
    );
    canvas.text(
        px + 24.0,
        py + 46.0,
        12.0,
        Weight::Regular,
        brand::TEXT_MUTED,
        1.0,
        &description,
    );

    let headers: Vec<bool> = view.rows.iter().map(|row| row.group.is_some()).collect();
    let slots = layout(lh, &headers, view.selected_row);
    let visible = slots.len();
    let first = slots.first().map_or(0, |slot| slot.index);
    for (slot_number, slot) in slots.iter().enumerate() {
        let index = slot.index;
        let row = &view.rows[index];
        let (x, y, w, h) = slot.rect;
        // Rows rise into place one after another when the section changes.
        let rise = staggered_progress(view.section_entrance, slot_number);
        canvas.alpha_scale = entrance_alpha(view.entrance) * rise;
        let y = y + (1.0 - rise) * 10.0;
        if let (Some(header_y), Some(group)) = (slot.header_y, &row.group) {
            let header_y = header_y + (1.0 - rise) * 10.0;
            let caption = group.to_uppercase();
            let caption_w = Canvas::measure(10.0, Weight::Bold, &caption);
            canvas.text(
                x + 8.0,
                header_y + 8.0,
                10.0,
                Weight::Bold,
                canvas.accent,
                0.95,
                &caption,
            );
            canvas.rect(
                x + 8.0 + caption_w + 12.0,
                header_y + 14.0,
                (w - caption_w - 28.0).max(0.0),
                1.0,
                0.5,
                brand::BORDER,
                0.45,
            );
        }
        let selected = !view.tabs_focused && index == view.selected_row;
        if selected {
            canvas.shadow(x, y, w, h, h * 0.5, 10.0, 4.0, 0.35);
            canvas.rect(x, y, w, h, h * 0.5, brand::TEXT, 1.0);
        } else if slot_number + 1 < visible && index + 1 < view.rows.len() && !headers[index + 1] {
            canvas.rect(
                x + 14.0,
                y + h + 1.5,
                w - 28.0,
                1.0,
                0.5,
                brand::BORDER,
                0.28,
            );
        }
        let alpha = if row.enabled { 1.0 } else { 0.45 };
        let value_room = match &row.value {
            SettingsValue::Toggle(_) => 70.0,
            SettingsValue::Choice(text) | SettingsValue::Action(text) => {
                (Canvas::measure(14.0, Weight::Semibold, text) + 52.0).min(w * 0.5)
            }
        };
        let label = super::text::ellipsize(
            &row.label,
            15.0,
            ui_weight(Weight::Semibold),
            w - value_room - 36.0,
        );
        let detail = super::text::ellipsize(
            &row.detail,
            11.5,
            ui_weight(Weight::Regular),
            w - value_room - 36.0,
        );
        canvas.text(
            x + 18.0,
            y + 9.0,
            15.0,
            Weight::Semibold,
            if selected {
                brand::SURFACE_BASE
            } else {
                brand::TEXT
            },
            alpha,
            &label,
        );
        canvas.text(
            x + 18.0,
            y + 30.0,
            11.5,
            Weight::Regular,
            if selected {
                brand::SURFACE_BASE
            } else {
                brand::TEXT_MUTED
            },
            if selected { alpha * 0.72 } else { alpha },
            &detail,
        );
        let cy = y + h * 0.5;
        let right = x + w - 18.0;
        match &row.value {
            SettingsValue::Toggle(on) => draw_toggle(canvas, right, cy, *on, row.enabled, selected),
            SettingsValue::Choice(text) => {
                let text =
                    super::text::ellipsize(text, 14.0, ui_weight(Weight::Semibold), w * 0.5 - 40.0);
                let width = Canvas::measure(14.0, Weight::Semibold, &text);
                let colour = if selected {
                    brand::SURFACE_BASE
                } else {
                    brand::TEXT_MUTED
                };
                if selected {
                    canvas.polyline(
                        &[
                            (right - width - 32.0, cy - 5.0),
                            (right - width - 37.0, cy),
                            (right - width - 32.0, cy + 5.0),
                        ],
                        2.0,
                        brand::SURFACE_BASE,
                        1.0,
                    );
                }
                canvas.text(
                    if row.enabled {
                        right - width - 14.0
                    } else {
                        right - width
                    },
                    cy - 5.0,
                    14.0,
                    Weight::Semibold,
                    colour,
                    alpha,
                    &text,
                );
                if row.enabled {
                    canvas.polyline(
                        &[
                            (right - 8.0, cy - 5.0),
                            (right - 3.0, cy),
                            (right - 8.0, cy + 5.0),
                        ],
                        2.0,
                        if selected {
                            brand::SURFACE_BASE
                        } else {
                            brand::TEXT_SUBTLE
                        },
                        alpha,
                    );
                }
            }
            SettingsValue::Action(text) => {
                let width = Canvas::measure(14.0, Weight::Semibold, text);
                canvas.text(
                    right - width - 14.0,
                    cy - 5.0,
                    14.0,
                    Weight::Semibold,
                    canvas.accent,
                    alpha,
                    text,
                );
                canvas.polyline(
                    &[
                        (right - 8.0, cy - 5.0),
                        (right - 3.0, cy),
                        (right - 8.0, cy + 5.0),
                    ],
                    2.0,
                    canvas.accent,
                    alpha,
                );
            }
        }
    }
    canvas.alpha_scale = entrance_alpha(view.entrance);
    if visible < view.rows.len() {
        let (_, ty, _, _) = settings_geometry::panel_rect(lh);
        let top = ty + ROWS_OFFSET;
        let track_h = (visible as f32 * ROW_H).min(panel_rect(lh).3 - ROWS_OFFSET - 10.0) - 8.0;
        let thumb_h = (track_h * visible as f32 / view.rows.len() as f32).max(24.0);
        let thumb_y = top + (track_h - thumb_h) * first as f32 / (view.rows.len() - visible) as f32;
        canvas.rect(px + pw - 8.0, top, 3.0, track_h, 1.5, brand::TEXT, 0.08);
        canvas.rect(px + pw - 8.0, thumb_y, 3.0, thumb_h, 1.5, brand::TEXT, 0.4);
    }
    if let Some(footer) = &view.footer {
        let footer = super::font::display_case(footer);
        let text = super::text::ellipsize(
            &footer,
            13.0,
            ui_weight(Weight::Regular),
            (pw - 48.0).max(120.0),
        );
        canvas.text(
            px + 24.0,
            68.0,
            13.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            1.0,
            &text,
        );
    }
    canvas.alpha_scale = 1.0;
    if view.show_hints {
        draw_hints(canvas, &view.hints, view.input, None);
    }
}

/// Display name of a background style in the interface language.
pub fn backdrop_label(
    style: super::backdrop::BackdropStyle,
    language: impl BackdropLanguage,
) -> &'static str {
    use super::backdrop::BackdropStyle as B;
    let (pt, en, es) = match style {
        B::Gradient => ("Degradê Aceris", "Aceris gradient", "Degradado Aceris"),
        B::Aurora => ("Aurora animada", "Animated aurora", "Aurora animada"),
        B::Waves => ("Ondas animadas", "Animated waves", "Olas animadas"),
        B::Bubbles => ("Bolhas animadas", "Animated bubbles", "Burbujas animadas"),
        B::Stars => ("Céu estrelado", "Starry sky", "Cielo estrellado"),
        B::Wallpaper => ("Papel de parede", "Wallpaper", "Fondo de pantalla"),
        B::Plain => (
            "Sem papel de parede",
            "No wallpaper",
            "Sin fondo de pantalla",
        ),
    };
    language.pick(pt, en, es)
}

/// Lets `backdrop_label` take the library's private language type.
pub trait BackdropLanguage {
    fn pick(self, pt: &'static str, en: &'static str, es: &'static str) -> &'static str;
}

/// Left edge of the content area (just right of the rail).
const RAIL_X_AFTER: f32 = geometry::RAIL_WIDTH + 24.0;

#[cfg(test)]
#[test]
fn settings_layout_reserves_header_bands_and_keeps_the_selection_visible() {
    use crate::video::console_ui::settings_geometry::{
        HEADER_H, ROW_H, ROWS_OFFSET, layout, panel_rect,
    };

    let lh = 720.0;
    let headers = [true, false, true, false, false];
    let slots = layout(lh, &headers, 0);
    assert_eq!(slots.len(), 5);
    let (_, py, _, _) = panel_rect(lh);
    assert_eq!(slots[0].header_y, Some(py + ROWS_OFFSET));
    assert_eq!(slots[0].rect.1, slots[0].header_y.unwrap() + HEADER_H);
    assert_eq!(slots[1].rect.1, slots[0].rect.1 + ROW_H);
    assert_eq!(slots[2].header_y, Some(slots[1].rect.1 + ROW_H));
    assert!(slots[1].header_y.is_none());

    // Many rows: the selected one is always inside the panel.
    let many = vec![true; 30];
    let (_, _, _, ph) = panel_rect(lh);
    for selected in [0, 7, 29] {
        let slots = layout(lh, &many, selected);
        assert!(slots.iter().any(|slot| slot.index == selected));
        let bottom = slots.last().unwrap().rect.1 + ROW_H;
        assert!(bottom <= py + ph + 0.5, "rows stay inside the panel");
    }
    assert!(layout(lh, &[], 0).is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas_buffer(w: usize, h: usize) -> Vec<u8> {
        vec![0u8; w * h * 4]
    }

    #[test]
    fn hints_change_with_the_input_device() {
        let hints = vec![
            Hint::new(HintAction::Confirm, "Jogar"),
            Hint::new(HintAction::View, "Grade"),
        ];
        let pad = hint_rects(&hints, InputMethod::Gamepad, 562.0);
        let keys = hint_rects(&hints, InputMethod::Keyboard, 562.0);
        let touch = hint_rects(&hints, InputMethod::Touch, 562.0);
        // Right-aligned strip; keyboard caps ("Enter") are wider than face buttons.
        assert!((pad[1].0 + pad[1].2 - 980.0).abs() < 0.01);
        assert!(keys[0].2 > pad[0].2);
        // Touch buttons are taller targets.
        assert!(touch[0].3 > pad[0].3);
        let (x, y, w, h) = touch[0];
        assert_eq!(
            hint_at(&hints, InputMethod::Touch, 562.0, x + w * 0.5, y + h * 0.5),
            Some(0)
        );
        assert_eq!(HintAction::Confirm.gamepad_label(), "A");
        assert_eq!(HintAction::Confirm.keyboard_label(), "Enter");
    }

    #[test]
    fn mouse_and_touch_share_pointer_sized_command_hints() {
        let hints = vec![Hint::new(HintAction::Confirm, "Jogar")];
        let mouse = hint_rects(&hints, InputMethod::Mouse, 562.0);
        let touch = hint_rects(&hints, InputMethod::Touch, 562.0);
        assert_eq!(mouse, touch);
    }

    #[test]
    fn power_action_stays_anchored_at_the_bottom_of_the_navigation_rail() {
        let height = 562.0;
        let settings = geometry::rail_item_center_y(geometry::RAIL_ITEMS - 1, height);
        let power = geometry::rail_item_center_y(geometry::RAIL_ITEMS, height);
        assert!(power > settings + 44.0);
        assert_eq!(
            power,
            aceris_common::ui::home::sidebar_power_center_y(height)
        );
        assert_eq!(
            geometry::rail_item_at(power, height),
            Some(geometry::RAIL_ITEMS)
        );
    }

    #[test]
    fn shelf_geometry_matches_the_concept_proportions() {
        let lh = 562.0;
        let (x0, _, w0, h0) = geometry::card_rect(0, lh);
        let (x1, ..) = geometry::card_rect(1, lh);
        assert!((x1 - x0 - geometry::CARD_STEP).abs() < 0.01);
        assert!(h0 / w0 > 1.4, "cards are portrait covers");
        let (fx, fy, fw, fh) = geometry::focused_card_rect(0, lh);
        assert!(fw > w0 && fh > h0 && fx < x0 && fy < geometry::card_rect(0, lh).1);
        assert_eq!(
            geometry::shelf_slot_at(x1 + 10.0, geometry::shelf_center_y(lh), lh),
            Some(1)
        );
        assert_eq!(
            geometry::rail_item_at(geometry::rail_item_center_y(3, lh), lh),
            Some(3)
        );
    }

    #[test]
    fn home_renders_cards_rail_and_hints() {
        let (w, h) = (960usize, 540usize);
        let mut frame = canvas_buffer(w, h);
        let status = SystemStatus {
            clock: Some("20:33".into()),
            battery: Some((93, false)),
        };
        let mut canvas = Canvas::new(&mut frame, w, h, w as f32 / 1000.0);
        let view = HomeView {
            cards: vec![
                CardContent::Game {
                    title: "Aventura",
                    extension: "cia".into(),
                    icon: None,
                    favorite: true,
                },
                CardContent::Folder {
                    name: "Homebrew",
                    detail: "2 jogos".into(),
                },
            ],
            first_visible: 0,
            focused_card: Some(0),
            header_card: Some(0),
            header_meta: ".CIA".into(),
            rail: RailState {
                active: Some(0),
                focused: None,
            },
            hints: vec![Hint::new(HintAction::Confirm, "Jogar")],
            focused_hint: None,
            input: InputMethod::Gamepad,
            status: &status,
            message: None,
            show_status_bar: true,
            show_hints: true,
            scroll: None,
            focus_position: 0.0,
            entrance: 1.0,
        };
        render_home(&mut canvas, &view);
        assert!(frame.chunks(4).all(|p| p[3] == 255));
        let distinct: std::collections::HashSet<[u8; 3]> =
            frame.chunks(4).map(|p| [p[0], p[1], p[2]]).collect();
        assert!(distinct.len() > 500, "anti-aliased, gradient-rich frame");
    }

    #[test]
    fn tail_ellipsize_keeps_the_end_of_a_path() {
        let text = "/storage/emulated/0/Jogos/Coleção/Homebrew";
        let short = tail_ellipsize(text, 15.0, Weight::Medium, 160.0);
        assert!(short.starts_with('…'));
        assert!(short.ends_with("Homebrew"));
    }
}
