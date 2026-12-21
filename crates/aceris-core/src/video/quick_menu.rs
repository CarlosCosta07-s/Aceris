//! Shared, host-independent rendering and hit testing for the in-game quick menu.

use super::font;
use crate::input_mapping::{GamepadAxisSettings, GamepadControl, GamepadMapping, PadButton};
use aceris_common::brand;
use std::time::{Duration, Instant};

pub const ACTION_COUNT: usize = 14;
/// Stable index for the Android-only virtual control editor action.
pub const ACTION_EDIT_CONTROLS: usize = 8;
/// Stable index for the screenshot action shared by desktop and Android.
pub const ACTION_CAPTURE_SCREENSHOT: usize = 9;
/// Stable index for the Android diagnostics action.
pub const ACTION_DIAGNOSTICS: usize = 10;
/// Opens the physical gamepad mapping editor on desktop and Android.
pub const ACTION_EDIT_GAMEPAD_MAPPING: usize = 11;
/// Android turbo (alternate speed) action; its label shows the current speed.
pub const ACTION_TURBO: usize = 12;
/// Opens the settings advertised by the active native emulation backend.
pub const ACTION_CORE_OPTIONS: usize = 13;
/// Stable index for native core settings in the desktop quick menu.
pub const DESKTOP_ACTION_CORE_OPTIONS: usize = 9;
/// Number of actions exposed by the desktop quick menu.
pub const DESKTOP_ACTION_COUNT: usize = 10;
/// Maximum number of native core options visible at once.
pub const CORE_OPTIONS_VISIBLE_ROWS: usize = 7;

/// A destructive action that must be confirmed before leaving the game session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmationAction {
    Restart,
    BackToLibrary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba8,
    Bgrx8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Rect {
    const EMPTY: Rect = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };
}

#[derive(Clone, Copy)]
struct Geometry {
    panel: Rect,
    rows: [Rect; ACTION_COUNT],
    action_count: usize,
    scale: usize,
    /// Grouped containers behind the rows (landscape layout only).
    groups: [Rect; 3],
    group_count: usize,
    /// Left information card (landscape layout only).
    info: Option<Rect>,
}

/// Columns of the classic centred panel, still used by the confirmation
/// dialog and the editors that share `geometry`.
fn classic_columns(width: u32, height: u32) -> usize {
    if width >= 560 && width > height { 2 } else { 1 }
}

/// True when the main menu uses the landscape console layout: an information
/// card on the left and grouped actions in a single column on the right.
fn is_landscape_layout(width: u32, height: u32) -> bool {
    width >= 560 && width > height
}

/// Moves the highlighted action through the same grid used by rendering and touch.
///
/// Vertical movement preserves the column; horizontal movement stays within the
/// current row. Missing cells on the final row do not wrap into another column.
pub fn move_selection(
    _width: u32,
    _height: u32,
    selected: usize,
    horizontal: i32,
    vertical: i32,
    action_count: usize,
) -> usize {
    if action_count == 0 {
        return 0;
    }
    let selected = selected.min(action_count - 1);
    // Both layouts navigate a single column of actions.
    let columns = 1;
    let row = selected / columns;
    let column = selected % columns;

    if vertical < 0 {
        return if row == 0 {
            selected
        } else {
            (row - 1) * columns + column
        };
    }
    if vertical > 0 {
        let next = (row + 1) * columns + column;
        return if next < action_count { next } else { selected };
    }
    if horizontal < 0 {
        return if column == 0 { selected } else { selected - 1 };
    }
    if horizontal > 0 {
        let next = selected + 1;
        return if column + 1 < columns && next < action_count {
            next
        } else {
            selected
        };
    }
    selected
}

fn geometry(width: u32, height: u32, action_count: usize) -> Option<Geometry> {
    if width < 120
        || height < 100
        || width > 4096
        || height > 4096
        || action_count == 0
        || action_count > ACTION_COUNT
    {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let scale = (width.min(height) / 240).clamp(1, 8);
    let columns = classic_columns(width as u32, height as u32);
    let row_count = action_count.div_ceil(columns);
    let margin = 8 * scale;
    let base_panel_width = if columns == 2 { 520 } else { 420 };
    let base_panel_height = if columns == 2 { 300 } else { 288 };
    let panel_width = (base_panel_width * scale).min(width.saturating_sub(margin * 2));
    let panel_height = (base_panel_height * scale).min(height.saturating_sub(margin * 2));
    if panel_width < 180 * scale || panel_height < 150 * scale {
        return None;
    }

    let panel = Rect {
        x: (width - panel_width) / 2,
        y: (height - panel_height) / 2,
        width: panel_width,
        height: panel_height,
    };
    let horizontal_padding = 12 * scale;
    let column_gap = if columns == 2 { 8 * scale } else { 0 };
    let row_top = panel.y + 42 * scale;
    let row_gap = if columns == 2 { 6 * scale } else { 2 * scale };
    let bottom_padding = 10 * scale;
    let row_space = panel.height.saturating_sub(42 * scale + bottom_padding);
    let row_height = row_space
        .saturating_sub(row_gap * row_count.saturating_sub(1))
        .checked_div(row_count)?
        .min(34 * scale);
    let total_column_gap = column_gap * columns.saturating_sub(1);
    let row_width = panel
        .width
        .saturating_sub(horizontal_padding * 2 + total_column_gap)
        .checked_div(columns)?;
    let rows = std::array::from_fn(|index| {
        if index >= action_count {
            return Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
        }
        let row = index / columns;
        let column = index % columns;
        Rect {
            x: panel.x + horizontal_padding + column * (row_width + column_gap),
            y: row_top + row * (row_height + row_gap),
            width: row_width,
            height: row_height,
        }
    });
    Some(Geometry {
        panel,
        rows,
        action_count,
        scale,
        groups: [Rect::EMPTY; 3],
        group_count: 0,
        info: None,
    })
}

/// Layout of the main quick menu. Landscape surfaces get the console layout
/// (information card plus grouped single column); portrait keeps the classic
/// centred panel. Action indices and their order are identical in both.
fn menu_layout(width: u32, height: u32, action_count: usize) -> Option<Geometry> {
    let classic = geometry(width, height, action_count)?;
    if !is_landscape_layout(width, height) {
        return Some(classic);
    }
    let scale = classic.scale;
    let (w, h) = (width as usize, height as usize);
    let margin = 10 * scale;
    let column_width = (w * 46 / 100).min(w.saturating_sub(margin * 2));
    let column_x = w - margin - column_width;
    let area_h = h.saturating_sub(margin * 2);
    let info_width = column_x.saturating_sub(margin * 2);
    if info_width < 80 * scale {
        return Some(classic);
    }
    // Continue / session actions / settings, in index order.
    let first = 1.min(action_count);
    let second = 3.min(action_count);
    let bounds = [(0, first), (first, second), (second, action_count)];
    let groups_used: Vec<(usize, usize)> = bounds.into_iter().filter(|(a, b)| b > a).collect();
    let group_count = groups_used.len();
    let pad = 4 * scale;
    let gap = 6 * scale;
    let chrome = group_count * 2 * pad + group_count.saturating_sub(1) * gap;
    let row_height = area_h
        .saturating_sub(chrome)
        .checked_div(action_count)?
        .min(32 * scale);
    if row_height < 9 * scale {
        return Some(classic);
    }
    let used = row_height * action_count + chrome;
    let mut y = margin + area_h.saturating_sub(used) / 2;
    let mut rows = [Rect::EMPTY; ACTION_COUNT];
    let mut groups = [Rect::EMPTY; 3];
    for (slot, (from, to)) in groups_used.iter().enumerate() {
        let top = y;
        y += pad;
        for index in *from..*to {
            rows[index] = Rect {
                x: column_x + pad,
                y,
                width: column_width.saturating_sub(pad * 2),
                height: row_height,
            };
            y += row_height;
        }
        y += pad;
        groups[slot] = Rect {
            x: column_x,
            y: top,
            width: column_width,
            height: y - top,
        };
        y += gap;
    }
    Some(Geometry {
        panel: Rect {
            x: margin,
            y: margin,
            width: w - margin * 2,
            height: area_h,
        },
        rows,
        action_count,
        scale,
        groups,
        group_count,
        info: Some(Rect {
            x: margin,
            y: margin,
            width: info_width,
            height: area_h,
        }),
    })
}

#[derive(Clone, Copy)]
struct ConfirmationGeometry {
    panel: Rect,
    rows: [Rect; 2],
    scale: usize,
}

fn confirmation_geometry(width: u32, height: u32) -> Option<ConfirmationGeometry> {
    let base = geometry(width, height, ACTION_COUNT)?;
    let scale = base.scale;
    let horizontal_padding = 12 * scale;
    // Roomier (touch-friendly) buttons when the panel can hold them next to
    // the title and two body lines.
    let roomy = base.panel.height >= (2 * 36 + 6 + 12 + 84) * scale;
    let row_height = if roomy { 36 * scale } else { 28 * scale };
    let row_gap = if roomy { 6 * scale } else { 4 * scale };
    let total_rows_height = row_height * 2 + row_gap;
    let bottom_padding = if roomy { 12 * scale } else { 10 * scale };
    if total_rows_height + bottom_padding >= base.panel.height {
        return None;
    }
    let row_top = base.panel.y + base.panel.height - total_rows_height - bottom_padding;
    let row_width = base.panel.width.saturating_sub(horizontal_padding * 2);
    let rows = std::array::from_fn(|index| Rect {
        x: base.panel.x + horizontal_padding,
        y: row_top + index * (row_height + row_gap),
        width: row_width,
        height: row_height,
    });
    Some(ConfirmationGeometry {
        panel: base.panel,
        rows,
        scale,
    })
}

fn menu_button_rect(width: u32, height: u32) -> Option<(Rect, usize)> {
    let layout = geometry(width, height, ACTION_COUNT)?;
    let scale = layout.scale;
    let button = Rect {
        x: (width as usize).saturating_sub(76 * scale),
        y: 8 * scale,
        width: 66 * scale,
        height: 26 * scale,
    };
    Some((button, scale))
}

/// Expands the shortcut's touch target without changing its rendered bounds.
fn menu_button_hit_rect(width: u32, height: u32) -> Option<Rect> {
    let (button, scale) = menu_button_rect(width, height)?;
    let surface_height = height as usize;
    let hit_height = (48 * scale).min(surface_height);
    let center_y = button.y + button.height / 2;
    let y = center_y
        .saturating_sub(hit_height / 2)
        .min(surface_height.saturating_sub(hit_height));
    Some(Rect {
        x: button.x,
        y,
        width: button.width,
        height: hit_height,
    })
}

/// Returns true when a point is inside the Android in-game menu touch target.
pub fn hit_test_menu_button(width: u32, height: u32, x: i32, y: i32) -> bool {
    let Some(hit) = menu_button_hit_rect(width, height) else {
        return false;
    };
    x >= hit.x as i32
        && x < (hit.x + hit.width) as i32
        && y >= hit.y as i32
        && y < (hit.y + hit.height) as i32
}

/// Draws the small in-game menu shortcut used by touch-first frontends.
pub fn render_menu_button(frame: &mut [u8], width: u32, height: u32, format: PixelFormat) -> bool {
    let Some((button, scale)) = menu_button_rect(width, height) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }
    blend_rounded_rect(
        frame,
        width as usize,
        button,
        brand::rgb(brand::SURFACE_BUTTON),
        232,
        7 * scale,
        format,
    );
    draw_border(frame, width as usize, button, scale.max(1), format);
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        button.x + (button.width.saturating_sub(23 * scale * 2)) / 2,
        button.y + (button.height.saturating_sub(7 * scale * 2)) / 2,
        scale * 2,
        "MENU",
        brand::rgb(brand::TEXT),
        format,
    );
    true
}

/// Returns the action row under a surface-space point.
pub fn hit_test(width: u32, height: u32, x: i32, y: i32) -> Option<usize> {
    hit_test_with_action_count(width, height, x, y, ACTION_COUNT)
}

/// Returns the action row under a point for the desktop-only menu.
pub fn hit_test_desktop(width: u32, height: u32, x: i32, y: i32) -> Option<usize> {
    hit_test_with_action_count(width, height, x, y, DESKTOP_ACTION_COUNT)
}

fn hit_test_with_action_count(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    action_count: usize,
) -> Option<usize> {
    let geometry = menu_layout(width, height, action_count)?;
    if x < 0 || y < 0 {
        return None;
    }
    geometry.rows.iter().take(action_count).position(|row| {
        let x = x as usize;
        let y = y as usize;
        x >= row.x && x < row.x + row.width && y >= row.y && y < row.y + row.height
    })
}

/// Draws concise controls-editor instructions over the paused game frame.
pub fn render_control_editor_hint(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
) -> bool {
    if width < 160 || height < 100 || width > 4096 || height > 4096 {
        return false;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }
    let scale = (width.min(height) / 240).clamp(1, 4) as usize;
    let panel = Rect {
        x: 8 * scale,
        y: (height as usize * 42 / 100).saturating_sub(29 * scale),
        width: (width as usize - 116 * scale).min(230 * scale),
        height: 58 * scale,
    };
    draw_panel_chrome(frame, width as usize, panel, scale, format);
    let lines = [
        ("Arraste: mover", brand::TEXT),
        ("Pinça: tamanho", brand::TEXT),
        ("Voltar: salvar", brand::ACCENT_RED_LIGHT),
    ];
    let top = panel.y + 8 * scale;
    let pitch = (panel.height - 12 * scale) / 3;
    for (index, (line, color)) in lines.iter().enumerate() {
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            panel.x + 12 * scale,
            font::centered_text_y(top + index * pitch, pitch, scale),
            scale,
            line,
            brand::rgb(*color),
            format,
        );
    }
    true
}

/// Draws dashed vertical and horizontal guides through the selected control center.
pub fn render_control_editor_guides(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    center: (i32, i32),
) -> bool {
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return false;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = (width.min(height) / 240).clamp(1, 4) as usize;
    let x = (center.0.clamp(0, width as i32 - 1)) as usize;
    let y = (center.1.clamp(0, height as i32 - 1)) as usize;
    let thickness = scale.max(1);
    let dash = 5 * scale;
    let period = dash * 2;

    for top in (0..height as usize).step_by(period) {
        blend_rect(
            frame,
            width as usize,
            Rect {
                x: x.saturating_sub(thickness / 2),
                y: top,
                width: thickness,
                height: dash.min(height as usize - top),
            },
            brand::rgb(brand::ACCENT_RED_LIGHT),
            184,
            format,
        );
    }
    for left in (0..width as usize).step_by(period) {
        blend_rect(
            frame,
            width as usize,
            Rect {
                x: left,
                y: y.saturating_sub(thickness / 2),
                width: dash.min(width as usize - left),
                height: thickness,
            },
            brand::rgb(brand::ACCENT_RED_LIGHT),
            184,
            format,
        );
    }

    let marker_size = (3 * scale).max(2);
    blend_rect(
        frame,
        width as usize,
        Rect {
            x: x.saturating_sub(marker_size / 2),
            y: y.saturating_sub(marker_size / 2),
            width: marker_size.min(width as usize),
            height: marker_size.min(height as usize),
        },
        brand::rgb(brand::TEXT),
        235,
        format,
    );
    true
}

/// Counts frames actually presented by the host display.
///
/// FPS and average presentation interval are refreshed twice per second.
/// Missed or deliberately skipped frames are not counted. Long gaps (such as
/// an app being backgrounded) are excluded from the frame-time average.
#[derive(Debug)]
pub struct FpsCounter {
    interval_started: Instant,
    presented_frames: u32,
    value: u32,
    last_presented_at: Option<Instant>,
    frame_interval_total_ns: u128,
    frame_interval_samples: u32,
    frame_time_ms_tenths: Option<u32>,
}

impl Default for FpsCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl FpsCounter {
    const UPDATE_INTERVAL: Duration = Duration::from_millis(500);
    const MAX_FRAME_INTERVAL: Duration = Duration::from_secs(2);

    pub fn new() -> Self {
        Self {
            interval_started: Instant::now(),
            presented_frames: 0,
            value: 0,
            last_presented_at: None,
            frame_interval_total_ns: 0,
            frame_interval_samples: 0,
            frame_time_ms_tenths: None,
        }
    }

    pub const fn value(&self) -> u32 {
        self.value
    }

    /// Average interval between successful host presentations, in 0.1 ms.
    pub const fn frame_time_ms_tenths(&self) -> Option<u32> {
        self.frame_time_ms_tenths
    }

    /// Records one host-loop tick and returns the latest presented FPS value.
    pub fn record_frame(&mut self, presented: bool) -> u32 {
        self.record_frame_at(presented, Instant::now())
    }

    fn record_frame_at(&mut self, presented: bool, now: Instant) -> u32 {
        if presented {
            self.presented_frames = self.presented_frames.saturating_add(1);
            if let Some(previous) = self.last_presented_at {
                let interval = now.saturating_duration_since(previous);
                if !interval.is_zero() && interval <= Self::MAX_FRAME_INTERVAL {
                    self.frame_interval_total_ns = self
                        .frame_interval_total_ns
                        .saturating_add(interval.as_nanos());
                    self.frame_interval_samples = self.frame_interval_samples.saturating_add(1);
                }
            }
            self.last_presented_at = Some(now);
        }

        let elapsed = now.saturating_duration_since(self.interval_started);
        if elapsed >= Self::UPDATE_INTERVAL {
            self.value = (f64::from(self.presented_frames) / elapsed.as_secs_f64())
                .round()
                .clamp(0.0, f64::from(u32::MAX)) as u32;
            self.frame_time_ms_tenths = (self.frame_interval_samples > 0).then(|| {
                (self.frame_interval_total_ns / u128::from(self.frame_interval_samples) / 100_000)
                    .min(u128::from(u32::MAX)) as u32
            });
            self.presented_frames = 0;
            self.frame_interval_total_ns = 0;
            self.frame_interval_samples = 0;
            self.interval_started = now;
        }
        self.value
    }
}

/// Draws the host FPS and average presentation interval over a composed frame.
///
/// The interval is a host-side metric, not guest emulation time.
pub fn render_fps_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    fps: u32,
    frame_time_ms_tenths: Option<u32>,
) -> bool {
    if width < 96 || height < 64 || width > 4096 || height > 4096 {
        return false;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = (width.min(height) / 480).clamp(1, 3) as usize;
    let margin = 8 * scale;
    let fps_label = if fps == 0 {
        "FPS --".to_string()
    } else {
        format!("FPS {fps}")
    };
    let label = match frame_time_ms_tenths {
        Some(frame_time) => format!("{fps_label}  FT {}.{}ms", frame_time / 10, frame_time % 10),
        None => format!("{fps_label}  FT --"),
    };
    let text_width = font::measure_text_with_weight(&label, scale, font::TextWeight::Semibold);
    let padding = 8 * scale;
    let panel = Rect {
        x: (width as usize).saturating_sub(margin + text_width + padding * 2),
        y: margin,
        width: text_width + padding * 2,
        height: 22 * scale,
    };
    blend_rounded_rect(
        frame,
        width as usize,
        panel,
        brand::rgb(brand::SURFACE_BASE),
        224,
        5 * scale,
        format,
    );
    draw_colored_border(
        frame,
        width as usize,
        panel,
        scale,
        brand::rgb(brand::BORDER),
        format,
    );
    blend_rect(
        frame,
        width as usize,
        Rect {
            x: panel.x,
            y: panel.y,
            width: (3 * scale).min(panel.width),
            height: panel.height,
        },
        brand::rgb(brand::ACCENT_GREEN_LIGHT),
        255,
        format,
    );
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        panel.x + padding + scale,
        panel.y + 5 * scale,
        scale,
        &label,
        brand::rgb(brand::TEXT),
        format,
    );
    true
}

/// Draws a compact developer overlay over a composed RGBA8 or BGRX8 gameplay frame.
///
/// FPS and timing data are explicitly supplied by the host monitor. The guest PC
/// and unhandled IPC count are read from the emulated system and are not inferred
/// from host presentation timing.
pub fn render_diagnostics_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    guest_pc: u32,
    unhandled_requests: usize,
    first_unhandled: Option<&str>,
    host_performance: Option<&str>,
    host_audio: Option<&str>,
    pica_texture_cache: Option<crate::gpu::PicaTextureCacheStats>,
) -> bool {
    if width < 160 || height < 100 || width > 4096 || height > 4096 {
        return false;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = (width.min(height) / 480).clamp(1, 3) as usize;
    let margin = 8 * scale;
    let panel_width = (width as usize).saturating_sub(margin * 2).min(480 * scale);
    let max_chars = panel_width
        .saturating_sub(20 * scale)
        .checked_div(6 * scale)
        .unwrap_or(1)
        .max(1);
    let mut lines = Vec::with_capacity(8);
    lines.push(format!("ARM11 PC: 0x{guest_pc:08X}"));
    lines.push(format!("IPC PENDENTE: {unhandled_requests}"));
    if let Some(request) = first_unhandled {
        lines.push(format!("ULTIMO IPC: {}", truncate_text(request, max_chars)));
    }
    lines.push(format!(
        "HOST: {}",
        host_performance
            .map(|summary| truncate_text(summary, max_chars.saturating_sub(6)))
            .unwrap_or_else(|| "METRICAS DESLIGADAS".to_owned())
    ));
    if let Some(audio) = host_audio {
        lines.push(format!(
            "AUDIO: {}",
            truncate_text(audio, max_chars.saturating_sub(7))
        ));
    }
    lines.extend(
        pica_texture_cache_diagnostic_lines(pica_texture_cache)
            .into_iter()
            .map(|line| truncate_text(&line, max_chars)),
    );

    let panel_height = (24 + lines.len() * 11) * scale;
    let panel = Rect {
        x: margin,
        y: margin,
        width: panel_width,
        height: panel_height.min(height as usize - margin),
    };
    blend_rounded_rect(
        frame,
        width as usize,
        panel,
        brand::rgb(brand::SURFACE_BASE),
        236,
        8 * scale,
        format,
    );
    draw_colored_border(
        frame,
        width as usize,
        panel,
        scale,
        brand::rgb(brand::BORDER),
        format,
    );
    let accent = Rect {
        height: (3 * scale).min(panel.height),
        ..panel
    };
    blend_rect(
        frame,
        width as usize,
        accent,
        brand::rgb(brand::ACCENT_RED),
        255,
        format,
    );
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        panel.x + 10 * scale,
        panel.y + 3 * scale,
        scale,
        "ACERIS | DIAGNOSTICO",
        brand::rgb(brand::TEXT),
        format,
    );
    for (index, line) in lines.iter().enumerate() {
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            panel.x + 10 * scale,
            panel.y + (14 + index * 11) * scale,
            scale,
            line,
            brand::rgb(brand::ACCENT_GREEN_LIGHT),
            format,
        );
    }
    true
}

/// Formats cumulative counters for the CPU-side PICA software texture cache.
fn pica_texture_cache_diagnostic_lines(
    stats: Option<crate::gpu::PicaTextureCacheStats>,
) -> Vec<String> {
    let Some(stats) = stats else {
        return vec!["PICA SW CACHE: INATIVA".to_owned()];
    };

    let requests = stats.hits.saturating_add(stats.misses);
    let hit_rate = if requests == 0 {
        0
    } else {
        ((stats.hits as f64 / requests as f64) * 100.0).round() as u64
    };

    vec![
        format!(
            "PICA SW H:{} M:{} HIT:{}%",
            compact_metric_count(stats.hits),
            compact_metric_count(stats.misses),
            hit_rate,
        ),
        format!(
            "PICA SW TILE:{}/1024 D:{} E:{} I:{}",
            stats.resident_tiles,
            compact_metric_count(stats.decoded_tiles),
            compact_metric_count(stats.evicted_tiles),
            compact_metric_count(stats.invalidations),
        ),
        format!(
            "PICA SW SRC: {}",
            compact_source_bytes(stats.physical_bytes_read)
        ),
    ]
}

fn compact_metric_count(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.1}G", value as f64 / 1_000_000_000.0)
    } else if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn compact_source_bytes(value: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if value >= MIB {
        format!("{:.1} MiB", value as f64 / MIB as f64)
    } else if value >= KIB {
        format!("{:.1} KiB", value as f64 / KIB as f64)
    } else {
        format!("{value} B")
    }
}

/// Portuguese names for physical controller inputs.
fn gamepad_control_label_pt(control: GamepadControl) -> &'static str {
    match control {
        GamepadControl::South => "Botão sul",
        GamepadControl::East => "Botão leste",
        GamepadControl::North => "Botão norte",
        GamepadControl::West => "Botão oeste",
        GamepadControl::DPadUp => "Direcional cima",
        GamepadControl::DPadDown => "Direcional baixo",
        GamepadControl::DPadLeft => "Direcional esquerda",
        GamepadControl::DPadRight => "Direcional direita",
        GamepadControl::LeftShoulder => "Ombro esquerdo",
        GamepadControl::RightShoulder => "Ombro direito",
        GamepadControl::LeftTrigger => "Gatilho esquerdo",
        GamepadControl::RightTrigger => "Gatilho direito",
        GamepadControl::Start => "Start",
        GamepadControl::Select => "Select",
    }
}

fn pad_button_label_pt(button: PadButton) -> &'static str {
    match button {
        PadButton::Up => "Cima",
        PadButton::Down => "Baixo",
        PadButton::Left => "Esquerda",
        PadButton::Right => "Direita",
        PadButton::Start => "Start",
        PadButton::Select => "Select",
        other => other.label(),
    }
}

fn truncate_text(text: &str, maximum_chars: usize) -> String {
    text.chars().take(maximum_chars).collect()
}

/// Returns the confirmation button under a surface-space point.
pub fn hit_test_confirmation(width: u32, height: u32, x: i32, y: i32) -> Option<usize> {
    let geometry = confirmation_geometry(width, height)?;
    if x < 0 || y < 0 {
        return None;
    }
    geometry.rows.iter().position(|row| {
        let x = x as usize;
        let y = y as usize;
        x >= row.x && x < row.x + row.width && y >= row.y && y < row.y + row.height
    })
}

/// Draws the options advertised by the active native emulation core.
pub fn render_core_options_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    options: &[(String, String, Vec<String>)],
    selected: usize,
    first_visible: usize,
) -> bool {
    let visible_count = options
        .len()
        .min(CORE_OPTIONS_VISIBLE_ROWS)
        .max(1);
    let Some(geometry) = geometry(width, height, visible_count) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = geometry.scale;
    blend_rect(
        frame,
        width as usize,
        Rect {
            x: 0,
            y: 0,
            width: width as usize,
            height: height as usize,
        },
        brand::rgb(brand::SURFACE_BASE),
        176,
        format,
    );
    draw_panel_chrome(frame, width as usize, geometry.panel, scale, format);
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        geometry.panel.x + 18 * scale,
        geometry.panel.y + 12 * scale,
        scale * 2,
        "OPÇÕES DO NÚCLEO",
        brand::rgb(brand::TEXT),
        format,
    );

    if options.is_empty() {
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            geometry.panel.x + 18 * scale,
            geometry.panel.y + 62 * scale,
            scale,
            "O NÚCLEO NÃO ANUNCIOU OPÇÕES CONFIGURÁVEIS",
            brand::rgb(brand::TEXT_MUTED),
            format,
        );
        return true;
    }

    let count = visible_count.min(options.len());
    let start = first_visible.min(options.len().saturating_sub(count));
    for (slot, row) in geometry.rows.iter().take(count).enumerate() {
        let index = start + slot;
        let (key, value, choices) = &options[index];
        let is_selected = index == selected;
        if is_selected {
            blend_rounded_rect(
                frame,
                width as usize,
                *row,
                brand::rgb(brand::TEXT),
                255,
                row.height / 2,
                format,
            );
        } else {
            blend_rounded_rect(
                frame,
                width as usize,
                *row,
                brand::rgb(brand::SURFACE_CARD),
                230,
                row.height / 2,
                format,
            );
        }

        let key_label = key.replace('_', " ").replace('-', " ").to_uppercase();
        let choice_index = choices.iter().position(|choice| choice == value);
        let value_label = choice_index.map_or_else(
            || value.clone(),
            |choice| format!("{value}  {}/{}", choice + 1, choices.len()),
        );
        let mut label = format!("{key_label}: {value_label}");
        let text_scale = (row.height / 9).clamp(1, scale * 2);
        let available_width = row.width.saturating_sub(24 * scale);
        while label.chars().count() > 4
            && font::measure_text_with_weight(&label, text_scale, font::TextWeight::Semibold)
                > available_width
        {
            label.pop();
        }
        if label.len() < key_label.len() + value_label.len() + 2 {
            while font::measure_text_with_weight(
                &label,
                text_scale,
                font::TextWeight::Semibold,
            ) > available_width
                && label.chars().count() > 4
            {
                label.pop();
            }
            if !label.ends_with('…') {
                label.push('…');
            }
        }
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            row.x + 12 * scale,
            font::centered_text_y(row.y, row.height, text_scale),
            text_scale,
            &label,
            if is_selected {
                brand::rgb(brand::SURFACE_BASE)
            } else {
                brand::rgb(brand::TEXT)
            },
            format,
        );
    }
    true
}

/// Returns the native option index under a touch point in the visible list.
pub fn hit_test_core_option(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    option_count: usize,
    first_visible: usize,
) -> Option<usize> {
    if option_count == 0 || x < 0 || y < 0 {
        return None;
    }
    let visible_count = option_count.min(CORE_OPTIONS_VISIBLE_ROWS);
    let start = first_visible.min(option_count.saturating_sub(visible_count));
    let geometry = geometry(width, height, visible_count)?;
    geometry
        .rows
        .iter()
        .take(visible_count)
        .position(|row| {
            let x = x as usize;
            let y = y as usize;
            x >= row.x && x < row.x + row.width && y >= row.y && y < row.y + row.height
        })
        .map(|slot| start + slot)
}

/// Draws a confirmation panel for Restart or Back to Library without allocating.
pub fn render_confirmation_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    action: ConfirmationAction,
    selected: usize,
) -> bool {
    let title = match action {
        ConfirmationAction::Restart => "REINICIAR JOGO?",
        ConfirmationAction::BackToLibrary => "VOLTAR À BIBLIOTECA?",
    };
    render_prompt_overlay(
        frame,
        width,
        height,
        format,
        title,
        ["Progresso não salvo", "pode ser perdido."],
        ["CANCELAR", "CONFIRMAR"],
        selected,
    )
}

/// Draws a two-choice prompt with the confirmation panel's geometry, so
/// [`hit_test_confirmation`] also maps touches for it (row 0 is the first
/// label, row 1 the second).
#[allow(clippy::too_many_arguments)]
pub fn render_prompt_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    title: &str,
    lines: [&str; 2],
    labels: [&str; 2],
    selected: usize,
) -> bool {
    let Some(geometry) = confirmation_geometry(width, height) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = geometry.scale;
    let text_scale = scale * 2;
    let canvas = Rect {
        x: 0,
        y: 0,
        width: width as usize,
        height: height as usize,
    };
    blend_rect(
        frame,
        width as usize,
        canvas,
        brand::rgb(brand::SURFACE_BASE),
        176,
        format,
    );
    draw_panel_chrome(frame, width as usize, geometry.panel, scale, format);

    let text_x = geometry.panel.x + 18 * scale;
    let title = font::display_case(title);
    let body_scale = (scale * 3 / 2).max(2);
    let title_y = font::centered_text_y(geometry.panel.y + 9 * scale, 30 * scale, text_scale);
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        text_x,
        title_y,
        text_scale,
        &title,
        brand::rgb(brand::TEXT),
        format,
    );
    // Body lines sit below the title with a line pitch that clears descenders.
    let (body_ink_top, _) = font::capital_ink_extent(body_scale);
    for (index, line) in lines.iter().enumerate() {
        let ink_top = geometry.panel.y + 44 * scale + index * 12 * body_scale;
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            text_x,
            ink_top.saturating_sub(body_ink_top),
            body_scale,
            line,
            brand::rgb(brand::TEXT_MUTED),
            format,
        );
    }

    for (index, row) in geometry.rows.iter().enumerate() {
        let is_selected = index == selected.min(1);
        blend_rounded_rect(
            frame,
            width as usize,
            *row,
            if is_selected {
                brand::rgb(brand::TEXT)
            } else {
                brand::rgb(brand::SURFACE_CARD)
            },
            if is_selected { 255 } else { 230 },
            row.height / 2,
            format,
        );
        let label = font::display_case(labels[index]);
        let label_width = font::measure_text(&label, text_scale);
        let text_x = row.x + row.width.saturating_sub(label_width) / 2;
        let text_y = font::centered_text_y(row.y, row.height, text_scale);
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            text_x,
            text_y,
            text_scale,
            &label,
            if is_selected {
                brand::rgb(brand::SURFACE_BASE)
            } else {
                brand::rgb(brand::TEXT)
            },
            format,
        );
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamepadMappingEditorHit {
    Scope,
    Control(usize),
    Target(usize),
    Reset,
    Capture,
    Axes,
    Close,
}

#[derive(Clone, Copy)]
struct GamepadMappingEditorGeometry {
    panel: Rect,
    rows: [Rect; GamepadControl::COUNT],
    scope: Rect,
    reset: Rect,
    capture: Rect,
    axes: Rect,
    close: Rect,
    scale: usize,
}

fn gamepad_mapping_editor_geometry(
    width: u32,
    height: u32,
) -> Option<GamepadMappingEditorGeometry> {
    if width < 220 || height < 180 || width > 4096 || height > 4096 {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let scale = (width.min(height) / 480).clamp(1, 3);
    let margin = 6 * scale;
    let panel = Rect {
        x: margin,
        y: margin,
        width: width.saturating_sub(margin * 2),
        height: height.saturating_sub(margin * 2),
    };
    let horizontal_padding = 10 * scale;
    let row_top = panel.y + 48 * scale;
    let footer_y = panel.y + panel.height.saturating_sub(40 * scale);
    let row_gap = scale;
    let available = footer_y.saturating_sub(row_top);
    let row_height = available
        .saturating_sub(row_gap * (GamepadControl::COUNT - 1))
        .checked_div(GamepadControl::COUNT)?
        .min(48 * scale);
    if row_height < 7 * scale {
        return None;
    }
    let row_width = panel.width.saturating_sub(horizontal_padding * 2);
    let rows = std::array::from_fn(|index| Rect {
        x: panel.x + horizontal_padding,
        y: row_top + index * (row_height + row_gap),
        width: row_width,
        height: row_height,
    });
    let header_button_width = (160 * scale).min(panel.width / 2);
    let scope = Rect {
        x: panel.x
            + panel
                .width
                .saturating_sub(header_button_width + horizontal_padding),
        y: panel.y + 6 * scale,
        width: header_button_width,
        height: 30 * scale,
    };
    let footer_gap = 3 * scale;
    let footer_available = panel
        .width
        .saturating_sub(horizontal_padding * 2 + footer_gap * 3);
    let footer_button_width = (92 * scale).min(footer_available / 4);
    let footer_button_height = (32 * scale).min(panel.height.saturating_sub(2 * scale));
    let reset = Rect {
        x: panel.x + horizontal_padding,
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    let capture = Rect {
        x: reset.x + footer_button_width + footer_gap,
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    let axes = Rect {
        x: capture.x + footer_button_width + footer_gap,
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    let close = Rect {
        x: panel.x
            + panel
                .width
                .saturating_sub(horizontal_padding + footer_button_width),
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    Some(GamepadMappingEditorGeometry {
        panel,
        rows,
        scope,
        reset,
        capture,
        axes,
        close,
        scale,
    })
}

/// Identifies the editor element at a point, using the same geometry as rendering.
pub fn hit_test_gamepad_mapping_editor(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
) -> Option<GamepadMappingEditorHit> {
    let geometry = gamepad_mapping_editor_geometry(width, height)?;
    if x < 0 || y < 0 {
        return None;
    }
    let x = x as usize;
    let y = y as usize;
    let inside = |rect: Rect| {
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
    };
    if inside(geometry.scope) {
        return Some(GamepadMappingEditorHit::Scope);
    }
    if inside(geometry.reset) {
        return Some(GamepadMappingEditorHit::Reset);
    }
    if inside(geometry.capture) {
        return Some(GamepadMappingEditorHit::Capture);
    }
    if inside(geometry.axes) {
        return Some(GamepadMappingEditorHit::Axes);
    }
    if inside(geometry.close) {
        return Some(GamepadMappingEditorHit::Close);
    }
    geometry.rows.iter().enumerate().find_map(|(index, row)| {
        if !inside(*row) {
            return None;
        }
        let split = row.x + row.width * 52 / 100;
        Some(if x >= split {
            GamepadMappingEditorHit::Target(index)
        } else {
            GamepadMappingEditorHit::Control(index)
        })
    })
}

/// Draws a full-screen physical-gamepad mapping editor over a paused game frame.
pub fn render_gamepad_mapping_editor(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    mapping: &GamepadMapping,
    selected: usize,
    scope_label: &str,
    capturing: bool,
) -> bool {
    let Some(geometry) = gamepad_mapping_editor_geometry(width, height) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = geometry.scale;
    let text_scale = if height >= 520 || geometry.rows[0].height >= 22 * scale {
        scale * 2
    } else {
        scale
    };
    let canvas = Rect {
        x: 0,
        y: 0,
        width: width as usize,
        height: height as usize,
    };
    blend_rect(
        frame,
        width as usize,
        canvas,
        brand::rgb(brand::SURFACE_BASE),
        205,
        format,
    );
    draw_panel_chrome(frame, width as usize, geometry.panel, scale, format);
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        geometry.panel.x + 12 * scale,
        font::centered_text_y(geometry.panel.y + 4 * scale, 36 * scale, text_scale),
        text_scale,
        if capturing {
            "Aguardando botão"
        } else {
            "Mapeamento físico"
        },
        brand::rgb(brand::TEXT),
        format,
    );
    let scope_text = font::display_case(scope_label);
    let scope_scale =
        if font::measure_text(&scope_text, text_scale) + 16 * scale <= geometry.scope.width {
            text_scale
        } else {
            scale
        };
    blend_rounded_rect(
        frame,
        width as usize,
        geometry.scope,
        brand::rgb(brand::SURFACE_RAISED),
        248,
        6 * scale,
        format,
    );
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        geometry.scope.x + 8 * scale,
        font::centered_text_y(geometry.scope.y, geometry.scope.height, scope_scale),
        scope_scale,
        &scope_text,
        brand::rgb(brand::ACCENT_GREEN_LIGHT),
        format,
    );

    for (index, row) in geometry.rows.iter().enumerate() {
        let is_selected = index == selected.min(GamepadControl::COUNT - 1);
        blend_rounded_rect(
            frame,
            width as usize,
            *row,
            if is_selected {
                brand::rgb(brand::TEXT)
            } else {
                brand::rgb(brand::SURFACE_CARD)
            },
            if is_selected { 255 } else { 232 },
            row.height / 2,
            format,
        );
        let ink = if is_selected {
            brand::rgb(brand::SURFACE_BASE)
        } else {
            brand::rgb(brand::TEXT)
        };
        let value_ink = if is_selected {
            brand::rgb(brand::SURFACE_BASE)
        } else {
            brand::rgb(brand::ACCENT_GREEN_LIGHT)
        };
        let split = row.x + row.width * 52 / 100;
        blend_rect(
            frame,
            width as usize,
            Rect {
                x: split,
                y: row.y + 2 * scale,
                width: scale,
                height: row.height.saturating_sub(4 * scale),
            },
            brand::rgb(brand::BORDER),
            180,
            format,
        );
        let text_y = font::centered_text_y(row.y, row.height, text_scale);
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            row.x + 8 * scale,
            text_y,
            text_scale,
            gamepad_control_label_pt(GamepadControl::ALL[index]),
            ink,
            format,
        );
        let target_label = mapping
            .target(GamepadControl::ALL[index])
            .map(pad_button_label_pt)
            .unwrap_or("Desligado");
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            split + 8 * scale,
            text_y,
            text_scale,
            target_label,
            value_ink,
            format,
        );
    }

    for (rect, label) in [
        (geometry.reset, "Padrão"),
        (
            geometry.capture,
            if capturing { "Cancelar" } else { "Capturar" },
        ),
        (geometry.axes, "Eixos"),
        (geometry.close, "Voltar"),
    ] {
        blend_rounded_rect(
            frame,
            width as usize,
            rect,
            brand::rgb(brand::SURFACE_RAISED),
            248,
            6 * scale,
            format,
        );
        let button_scale = if font::measure_text(label, text_scale) + 8 * scale <= rect.width {
            text_scale
        } else {
            scale
        };
        let label_width = font::measure_text(label, button_scale);
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            rect.x + rect.width.saturating_sub(label_width) / 2,
            font::centered_text_y(rect.y, rect.height, button_scale),
            button_scale,
            label,
            brand::rgb(brand::TEXT),
            format,
        );
    }
    true
}

/// Interactive targets for the physical analog-stick settings screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamepadAxisEditorHit {
    Scope,
    InvertX,
    InvertY,
    SensitivityDown,
    SensitivityUp,
    DeadzoneDown,
    DeadzoneUp,
    DeadzoneInherit,
    Reset,
    Back,
}

#[derive(Clone, Copy)]
struct GamepadAxisEditorGeometry {
    panel: Rect,
    rows: [Rect; 4],
    scope: Rect,
    reset: Rect,
    back: Rect,
    scale: usize,
}

fn gamepad_axis_editor_geometry(width: u32, height: u32) -> Option<GamepadAxisEditorGeometry> {
    if width < 220 || height < 180 || width > 4096 || height > 4096 {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let scale = (width.min(height) / 480).clamp(1, 3);
    let margin = 6 * scale;
    let panel = Rect {
        x: margin,
        y: margin,
        width: width.saturating_sub(margin * 2),
        height: height.saturating_sub(margin * 2),
    };
    let horizontal_padding = 12 * scale;
    let row_top = panel.y + 46 * scale;
    let footer_y = panel.y + panel.height.saturating_sub(42 * scale);
    let row_gap = 4 * scale;
    let available = footer_y.saturating_sub(row_top);
    let row_height = available
        .saturating_sub(row_gap * 3)
        .checked_div(4)?
        .min(48 * scale);
    if row_height < 10 * scale {
        return None;
    }
    let rows = std::array::from_fn(|index| Rect {
        x: panel.x + horizontal_padding,
        y: row_top + index * (row_height + row_gap),
        width: panel.width.saturating_sub(horizontal_padding * 2),
        height: row_height,
    });
    let scope_width = (156 * scale).min(panel.width / 2);
    let scope = Rect {
        x: panel.x + panel.width.saturating_sub(scope_width + horizontal_padding),
        y: panel.y + 6 * scale,
        width: scope_width,
        height: 30 * scale,
    };
    let footer_gap = 8 * scale;
    let footer_button_width = (104 * scale).min(
        panel
            .width
            .saturating_sub(horizontal_padding * 2 + footer_gap)
            / 2,
    );
    let footer_button_height = (34 * scale).min(panel.height.saturating_sub(2 * scale));
    let reset = Rect {
        x: panel.x + horizontal_padding,
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    let back = Rect {
        x: panel.x
            + panel
                .width
                .saturating_sub(horizontal_padding + footer_button_width),
        y: footer_y + 2 * scale,
        width: footer_button_width,
        height: footer_button_height,
    };
    Some(GamepadAxisEditorGeometry {
        panel,
        rows,
        scope,
        reset,
        back,
        scale,
    })
}

/// Hit-tests the analog-settings view using the same geometry as its renderer.
pub fn hit_test_gamepad_axis_editor(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
) -> Option<GamepadAxisEditorHit> {
    let geometry = gamepad_axis_editor_geometry(width, height)?;
    if x < 0 || y < 0 {
        return None;
    }
    let x = x as usize;
    let y = y as usize;
    let inside = |rect: Rect| {
        x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
    };
    if inside(geometry.scope) {
        return Some(GamepadAxisEditorHit::Scope);
    }
    if inside(geometry.reset) {
        return Some(GamepadAxisEditorHit::Reset);
    }
    if inside(geometry.back) {
        return Some(GamepadAxisEditorHit::Back);
    }
    geometry.rows.iter().enumerate().find_map(|(index, row)| {
        if !inside(*row) {
            return None;
        }
        match index {
            0 => Some(GamepadAxisEditorHit::InvertX),
            1 => Some(GamepadAxisEditorHit::InvertY),
            2 if x < row.x + row.width * 45 / 100 => None,
            2 if x < row.x + row.width * 65 / 100 => Some(GamepadAxisEditorHit::SensitivityDown),
            2 if x < row.x + row.width * 85 / 100 => None,
            2 => Some(GamepadAxisEditorHit::SensitivityUp),
            3 if x < row.x + row.width * 45 / 100 => None,
            3 if x < row.x + row.width * 65 / 100 => Some(GamepadAxisEditorHit::DeadzoneDown),
            3 if x < row.x + row.width * 85 / 100 => Some(GamepadAxisEditorHit::DeadzoneInherit),
            3 => Some(GamepadAxisEditorHit::DeadzoneUp),
            _ => None,
        }
    })
}

/// Renders inversion and sensitivity controls for RGBA8 or BGRX8 frames.
pub fn render_gamepad_axis_editor(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    settings: &GamepadAxisSettings,
    inherited_deadzone_percent: u8,
    scope_label: &str,
) -> bool {
    let Some(geometry) = gamepad_axis_editor_geometry(width, height) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = geometry.scale;
    let text_scale = if height >= 520 || geometry.rows[0].height >= 22 * scale {
        scale * 2
    } else {
        scale
    };
    let canvas = Rect {
        x: 0,
        y: 0,
        width: width as usize,
        height: height as usize,
    };
    blend_rect(
        frame,
        width as usize,
        canvas,
        brand::rgb(brand::SURFACE_BASE),
        205,
        format,
    );
    draw_panel_chrome(frame, width as usize, geometry.panel, scale, format);
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        geometry.panel.x + 12 * scale,
        font::centered_text_y(geometry.panel.y + 4 * scale, 36 * scale, text_scale),
        text_scale,
        "Analógico",
        brand::rgb(brand::TEXT),
        format,
    );
    let scope_text = font::display_case(scope_label);
    let scope_scale =
        if font::measure_text(&scope_text, text_scale) + 16 * scale <= geometry.scope.width {
            text_scale
        } else {
            scale
        };
    blend_rounded_rect(
        frame,
        width as usize,
        geometry.scope,
        brand::rgb(brand::SURFACE_RAISED),
        248,
        6 * scale,
        format,
    );
    draw_text_for_format(
        frame,
        width as usize,
        height as usize,
        geometry.scope.x + 8 * scale,
        font::centered_text_y(geometry.scope.y, geometry.scope.height, scope_scale),
        scope_scale,
        &scope_text,
        brand::rgb(brand::ACCENT_GREEN_LIGHT),
        format,
    );

    for (index, row) in geometry.rows.iter().enumerate() {
        blend_rounded_rect(
            frame,
            width as usize,
            *row,
            brand::rgb(brand::SURFACE_CARD),
            232,
            6 * scale,
            format,
        );
        let label = match index {
            0 => "Inverter eixo X",
            1 => "Inverter eixo Y",
            2 => "Sensibilidade",
            _ => "Zona morta",
        };
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            row.x + 9 * scale,
            font::centered_text_y(row.y, row.height, text_scale),
            text_scale,
            label,
            brand::rgb(brand::TEXT),
            format,
        );
        let value = match index {
            0 => {
                if settings.invert_x() {
                    "Sim"
                } else {
                    "Não"
                }
            }
            1 => {
                if settings.invert_y() {
                    "Sim"
                } else {
                    "Não"
                }
            }
            _ => "",
        };
        if index < 2 {
            draw_text_for_format(
                frame,
                width as usize,
                height as usize,
                row.x
                    + row
                        .width
                        .saturating_sub(font::measure_text(value, text_scale))
                    - 9 * scale,
                font::centered_text_y(row.y, row.height, text_scale),
                text_scale,
                value,
                brand::rgb(brand::ACCENT_GREEN_LIGHT),
                format,
            );
        } else {
            draw_text_for_format(
                frame,
                width as usize,
                height as usize,
                row.x + row.width * 58 / 100 - font::measure_text("-", text_scale) / 2,
                font::centered_text_y(row.y, row.height, text_scale),
                text_scale,
                "-",
                brand::rgb(brand::ACCENT_GREEN_LIGHT),
                format,
            );
            let center_value = if index == 2 {
                format!("{}%", settings.sensitivity_percent())
            } else {
                settings
                    .deadzone_override_percent()
                    .map(|value| format!("{value}%"))
                    .unwrap_or_else(|| format!("Auto {inherited_deadzone_percent}%"))
            };
            let center_x =
                row.x + row.width * 77 / 100 - font::measure_text(&center_value, text_scale) / 2;
            draw_text_for_format(
                frame,
                width as usize,
                height as usize,
                center_x,
                font::centered_text_y(row.y, row.height, text_scale),
                text_scale,
                &center_value,
                brand::rgb(brand::ACCENT_GREEN_LIGHT),
                format,
            );
            draw_text_for_format(
                frame,
                width as usize,
                height as usize,
                row.x + row.width * 94 / 100 - font::measure_text("+", text_scale) / 2,
                font::centered_text_y(row.y, row.height, text_scale),
                text_scale,
                "+",
                brand::rgb(brand::ACCENT_GREEN_LIGHT),
                format,
            );
        }
    }

    for (rect, label) in [(geometry.reset, "Padrão"), (geometry.back, "Voltar")] {
        blend_rounded_rect(
            frame,
            width as usize,
            rect,
            brand::rgb(brand::SURFACE_RAISED),
            248,
            6 * scale,
            format,
        );
        let button_scale = if font::measure_text(label, text_scale) + 8 * scale <= rect.width {
            text_scale
        } else {
            scale
        };
        let label_width = font::measure_text(label, button_scale);
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            rect.x + rect.width.saturating_sub(label_width) / 2,
            font::centered_text_y(rect.y, rect.height, button_scale),
            button_scale,
            label,
            brand::rgb(brand::TEXT),
            format,
        );
    }
    true
}

/// Draws a dimmed, nine-action quick menu over an existing RGBA8 or BGRX8 frame.
///
/// The function does not allocate and leaves the frame unchanged when its
/// dimensions or byte length are invalid.
pub fn render_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
) -> bool {
    render_overlay_with_profile(frame, width, height, format, selected, "PADRÃO GLOBAL")
}

/// Draws the desktop quick menu without Android-only virtual-touch actions.
pub fn render_desktop_overlay_with_profile(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
    profile_label: &str,
) -> bool {
    render_overlay_with_action_count(
        frame,
        width,
        height,
        format,
        selected,
        profile_label,
        DESKTOP_ACTION_COUNT,
        "CAPTURAR TELA",
        "DIAGNÓSTICO",
        "TURBO",
    )
}

/// Draws the quick menu and identifies whether the active layout uses global or
/// title-specific preferences.
pub fn render_overlay_with_profile(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
    profile_label: &str,
) -> bool {
    render_overlay_with_control_profiles(
        frame,
        width,
        height,
        format,
        selected,
        profile_label,
        "RESTAURAR CONTROLES",
        "ESCOPO DOS CONTROLES",
    )
}

/// Draws the Android menu with scope-aware control reset and profile actions.
pub fn render_overlay_with_control_profiles(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
    profile_label: &str,
    control_reset_label: &str,
    control_scope_label: &str,
) -> bool {
    render_overlay_with_control_profiles_and_turbo(
        frame,
        width,
        height,
        format,
        selected,
        profile_label,
        control_reset_label,
        control_scope_label,
        "TURBO",
    )
}

/// Android menu including the turbo row, whose label shows the current speed
/// (for example `TURBO: 200%`).
#[allow(clippy::too_many_arguments)]
pub fn render_overlay_with_control_profiles_and_turbo(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
    profile_label: &str,
    control_reset_label: &str,
    control_scope_label: &str,
    turbo_label: &str,
) -> bool {
    render_overlay_with_action_count(
        frame,
        width,
        height,
        format,
        selected,
        profile_label,
        ACTION_COUNT,
        control_reset_label,
        control_scope_label,
        turbo_label,
    )
}

fn render_overlay_with_action_count(
    frame: &mut [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    selected: usize,
    profile_label: &str,
    action_count: usize,
    control_reset_label: &str,
    control_scope_label: &str,
    turbo_label: &str,
) -> bool {
    let Some(geometry) = menu_layout(width, height, action_count) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }

    let scale = geometry.scale;
    let title_text_scale = scale * 2;
    let labels = [
        "CONTINUAR",
        "REINICIAR",
        "VOLTAR À BIBLIOTECA",
        "ALTERAR LAYOUT",
        "TROCAR TELAS",
        "PADRÃO GLOBAL",
        "RESTAURAR CONTROLES",
        "ESCOPO DOS CONTROLES",
        "EDITAR CONTROLES",
        "CAPTURAR TELA",
        "DIAGNÓSTICO",
        "MAPEAR CONTROLE",
        turbo_label,
        "OPÇÕES DO NÚCLEO",
    ];
    let row_text_scale = menu_row_text_scale(
        &geometry,
        action_count,
        scale,
        &labels,
        control_reset_label,
        control_scope_label,
    );
    let canvas = Rect {
        x: 0,
        y: 0,
        width: width as usize,
        height: height as usize,
    };
    blend_rect(
        frame,
        width as usize,
        canvas,
        brand::rgb(brand::SURFACE_BASE),
        164,
        format,
    );
    if let Some(info) = geometry.info {
        draw_landscape_info_card(
            frame,
            width as usize,
            height as usize,
            info,
            scale,
            profile_label,
            format,
        );
        for group in geometry.groups.iter().take(geometry.group_count) {
            let outer = Rect {
                x: group.x.saturating_sub(scale),
                y: group.y.saturating_sub(scale),
                width: group.width + 2 * scale,
                height: group.height + 2 * scale,
            };
            blend_rounded_rect(
                frame,
                width as usize,
                outer,
                brand::rgb(brand::BORDER),
                200,
                15 * scale,
                format,
            );
            blend_rounded_rect(
                frame,
                width as usize,
                *group,
                brand::rgb(brand::SURFACE_PANEL),
                245,
                14 * scale,
                format,
            );
        }
    } else {
        draw_panel_chrome(frame, width as usize, geometry.panel, scale, format);

        let title_x = geometry.panel.x + 18 * scale;
        let title_y = geometry.panel.y + 12 * scale;
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            title_x,
            title_y,
            title_text_scale,
            "MENU DO JOGO",
            brand::rgb(brand::TEXT),
            format,
        );
        // The profile label sits on the title row, right-aligned, so the two never
        // overlap; on very narrow panels it falls back to the line below.
        let title_width = font::measure_text_with_weight(
            "MENU DO JOGO",
            title_text_scale,
            font::TextWeight::Semibold,
        );
        let label_width =
            font::measure_text_with_weight(profile_label, scale, font::TextWeight::Regular);
        let panel_right = geometry.panel.x + geometry.panel.width;
        let right_aligned_x = panel_right.saturating_sub(18 * scale + label_width);
        let (label_x, label_y) = if right_aligned_x >= title_x + title_width + 12 * scale {
            (right_aligned_x, title_y + 10 * scale)
        } else {
            (title_x, geometry.panel.y + 28 * scale)
        };
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            label_x,
            label_y,
            scale,
            profile_label,
            brand::rgb(brand::ACCENT_GREEN_LIGHT),
            format,
        );
    }
    for (index, row) in geometry.rows.iter().take(geometry.action_count).enumerate() {
        let is_selected = index == selected.min(action_count - 1);
        // Light pill with dark text for the focused row; the rest stay flat on
        // the group container, like a console system menu.
        if is_selected {
            blend_rounded_rect(
                frame,
                width as usize,
                *row,
                brand::rgb(brand::TEXT),
                255,
                row.height / 2,
                format,
            );
        } else if geometry.info.is_none() {
            blend_rounded_rect(
                frame,
                width as usize,
                *row,
                brand::rgb(brand::SURFACE_CARD),
                230,
                row.height / 2,
                format,
            );
        }
        let text_y = font::centered_text_y(row.y, row.height, row_text_scale);
        let label = match index {
            6 => control_reset_label,
            7 => control_scope_label,
            8 if action_count == DESKTOP_ACTION_COUNT => "MAPEAR CONTROLE",
            9 if action_count == DESKTOP_ACTION_COUNT => "OPÇÕES DO NÚCLEO",
            _ => labels[index],
        };
        draw_text_for_format(
            frame,
            width as usize,
            height as usize,
            row.x + 12 * scale,
            text_y,
            row_text_scale,
            label,
            if is_selected {
                brand::rgb(brand::SURFACE_BASE)
            } else {
                brand::rgb(brand::TEXT)
            },
            format,
        );
    }
    true
}

/// Keeps action labels inside their rows on compact or narrow host surfaces.
fn menu_row_text_scale(
    geometry: &Geometry,
    action_count: usize,
    base_scale: usize,
    labels: &[&str; ACTION_COUNT],
    control_reset_label: &str,
    control_scope_label: &str,
) -> usize {
    let widest_label = (0..action_count)
        .map(|index| match index {
            6 => control_reset_label,
            7 => control_scope_label,
            8 if action_count == DESKTOP_ACTION_COUNT => "MAPEAR CONTROLE",
            9 if action_count == DESKTOP_ACTION_COUNT => "OPÇÕES DO NÚCLEO",
            _ => labels[index],
        })
        .max_by_key(|label| font::measure_text_with_weight(label, 1, font::TextWeight::Semibold))
        .unwrap_or("MENU");

    let row_height = geometry.rows[0].height;
    let vertical_scale = (row_height / 7).max(1);
    let available_width = geometry.rows[0].width.saturating_sub(24 * base_scale);
    let glyph_width =
        font::measure_text_with_weight(widest_label, 1, font::TextWeight::Semibold).max(1);
    let horizontal_scale = (available_width / glyph_width).max(1);
    (base_scale * 2)
        .min(vertical_scale)
        .min(horizontal_scale)
        .max(1)
}

fn draw_panel_chrome(
    frame: &mut [u8],
    width: usize,
    panel: Rect,
    scale: usize,
    format: PixelFormat,
) {
    let shadow = Rect {
        x: panel.x.saturating_add(3 * scale),
        y: panel.y.saturating_add(4 * scale),
        ..panel
    };
    blend_rounded_rect(frame, width, shadow, [0, 0, 0], 112, 16 * scale, format);
    let near_shadow = Rect {
        x: panel.x.saturating_add(scale),
        y: panel.y.saturating_add(2 * scale),
        ..panel
    };
    blend_rounded_rect(
        frame,
        width,
        near_shadow,
        brand::rgb(brand::SURFACE_BASE),
        150,
        15 * scale,
        format,
    );
    blend_rounded_rect(
        frame,
        width,
        panel,
        brand::rgb(brand::BORDER),
        255,
        15 * scale,
        format,
    );
    let inner = Rect {
        x: panel.x.saturating_add(scale),
        y: panel.y.saturating_add(scale),
        width: panel.width.saturating_sub(2 * scale),
        height: panel.height.saturating_sub(2 * scale),
    };
    blend_rounded_rect(
        frame,
        width,
        inner,
        brand::rgb(brand::SURFACE_PANEL),
        250,
        14 * scale,
        format,
    );
}

/// Blends a rounded rectangle by drawing clipped row spans. The hit-test
/// geometry remains rectangular, so touch and pointer targets do not change.
fn blend_rounded_rect(
    frame: &mut [u8],
    width: usize,
    rect: Rect,
    color: [u8; 3],
    alpha: u8,
    radius: usize,
    format: PixelFormat,
) {
    if width == 0 || !frame.len().is_multiple_of(width.saturating_mul(4)) {
        return;
    }
    let height = frame.len() / 4 / width;
    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);
    if left >= right || top >= bottom {
        return;
    }
    let corner = radius.min((right - left) / 2).min((bottom - top) / 2);
    let rect_height = (bottom - top) as f32;
    for row in top..bottom {
        let local_y = (row - top) as f32 + 0.5;
        let distance = if local_y < corner as f32 {
            corner as f32 - local_y
        } else if local_y > rect_height - corner as f32 {
            local_y - (rect_height - corner as f32)
        } else {
            0.0
        };
        let inset = if distance > 0.0 && corner > 0 {
            (corner as f32
                - (corner as f32 * corner as f32 - distance * distance)
                    .max(0.0)
                    .sqrt())
            .ceil() as usize
        } else {
            0
        };
        let row_rect = Rect {
            x: left.saturating_add(inset).min(right),
            y: row,
            width: (right - left).saturating_sub(inset.saturating_mul(2)),
            height: 1,
        };
        blend_rect(frame, width, row_rect, color, alpha, format);
    }
}

fn draw_colored_border(
    frame: &mut [u8],
    width: usize,
    rect: Rect,
    thickness: usize,
    color: [u8; 3],
    format: PixelFormat,
) {
    blend_rect(
        frame,
        width,
        Rect {
            height: thickness,
            ..rect
        },
        color,
        255,
        format,
    );
    blend_rect(
        frame,
        width,
        Rect {
            y: rect.y + rect.height.saturating_sub(thickness),
            height: thickness,
            ..rect
        },
        color,
        255,
        format,
    );
    blend_rect(
        frame,
        width,
        Rect {
            width: thickness,
            ..rect
        },
        color,
        255,
        format,
    );
    blend_rect(
        frame,
        width,
        Rect {
            x: rect.x + rect.width.saturating_sub(thickness),
            width: thickness,
            ..rect
        },
        color,
        255,
        format,
    );
}

fn draw_border(frame: &mut [u8], width: usize, rect: Rect, thickness: usize, format: PixelFormat) {
    draw_colored_border(
        frame,
        width,
        rect,
        thickness,
        brand::rgb(brand::BORDER),
        format,
    );
}

fn blend_rect(
    frame: &mut [u8],
    width: usize,
    rect: Rect,
    color: [u8; 3],
    alpha: u8,
    format: PixelFormat,
) {
    let height = frame.len() / 4 / width;
    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);
    let inverse = 255u32 - u32::from(alpha);
    let source = channel_order(color, format);
    for y in top..bottom {
        for x in left..right {
            let at = (y * width + x) * 4;
            for channel in 0..3 {
                let destination = u32::from(frame[at + channel]);
                frame[at + channel] =
                    ((u32::from(source[channel]) * u32::from(alpha) + destination * inverse + 127)
                        / 255) as u8;
            }
            if format == PixelFormat::Rgba8 {
                frame[at + 3] = 255;
            }
        }
    }
}

fn channel_order(color: [u8; 3], format: PixelFormat) -> [u8; 3] {
    match format {
        PixelFormat::Rgba8 => color,
        PixelFormat::Bgrx8 => [color[2], color[1], color[0]],
    }
}

fn draw_text_for_format(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    scale: usize,
    value: &str,
    color: [u8; 3],
    format: PixelFormat,
) {
    let color = channel_order(color, format);
    let weight = if scale >= 2 {
        font::TextWeight::Semibold
    } else {
        font::TextWeight::Regular
    };
    font::draw_text_with_weight(
        frame, width, height, x as i32, y as i32, scale, value, color, weight,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_testing_matches_the_drawn_action_rows_on_phone_and_desktop() {
        for (width, height) in [(736, 240), (2400, 1080), (800, 960), (400, 800), (320, 240)] {
            let geometry = menu_layout(width, height, ACTION_COUNT).unwrap();
            for (index, row) in geometry.rows.iter().take(geometry.action_count).enumerate() {
                let x = (row.x + row.width / 2) as i32;
                let y = (row.y + row.height / 2) as i32;
                assert_eq!(hit_test(width, height, x, y), Some(index));
                assert!(row.x + row.width <= width as usize);
                assert!(row.y + row.height <= height as usize);
            }
            assert_eq!(hit_test(width, height, 0, 0), None);
        }
    }

    #[test]
    fn mapping_editor_hit_testing_matches_rendered_rows_and_footer_actions() {
        for (width, height) in [(736u32, 240u32), (400, 800), (240, 320)] {
            let geometry = gamepad_mapping_editor_geometry(width, height).unwrap();
            let mut frame = vec![0; width as usize * height as usize * 4];
            assert!(render_gamepad_mapping_editor(
                &mut frame,
                width,
                height,
                PixelFormat::Rgba8,
                &GamepadMapping::default(),
                0,
                "ESCOPO: GLOBAL",
                false,
            ));
            let first = geometry.rows[0];
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (first.x + 2) as i32,
                    (first.y + first.height / 2) as i32,
                ),
                Some(GamepadMappingEditorHit::Control(0))
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (first.x + first.width * 3 / 4) as i32,
                    (first.y + first.height / 2) as i32,
                ),
                Some(GamepadMappingEditorHit::Target(0))
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (geometry.scope.x + 1) as i32,
                    (geometry.scope.y + 1) as i32,
                ),
                Some(GamepadMappingEditorHit::Scope)
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (geometry.reset.x + 1) as i32,
                    (geometry.reset.y + 1) as i32,
                ),
                Some(GamepadMappingEditorHit::Reset)
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (geometry.capture.x + 1) as i32,
                    (geometry.capture.y + 1) as i32,
                ),
                Some(GamepadMappingEditorHit::Capture)
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (geometry.axes.x + 1) as i32,
                    (geometry.axes.y + 1) as i32,
                ),
                Some(GamepadMappingEditorHit::Axes)
            );
            assert_eq!(
                hit_test_gamepad_mapping_editor(
                    width,
                    height,
                    (geometry.close.x + 1) as i32,
                    (geometry.close.y + 1) as i32,
                ),
                Some(GamepadMappingEditorHit::Close)
            );
        }
    }

    #[test]
    fn axis_editor_hit_testing_matches_rendered_controls_on_phone_and_desktop() {
        for (width, height) in [(736u32, 240u32), (400, 800), (320, 240)] {
            let geometry = gamepad_axis_editor_geometry(width, height).unwrap();
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
                assert!(render_gamepad_axis_editor(
                    &mut frame,
                    width,
                    height,
                    format,
                    &GamepadAxisSettings::default(),
                    16,
                    "ESCOPO: GLOBAL",
                ));
            }
            for (index, row) in geometry.rows.iter().enumerate() {
                let x = (row.x
                    + if index >= 2 {
                        row.width * 58 / 100
                    } else {
                        row.width / 4
                    }) as i32;
                let y = (row.y + row.height / 2) as i32;
                let expected = match index {
                    0 => GamepadAxisEditorHit::InvertX,
                    1 => GamepadAxisEditorHit::InvertY,
                    2 => GamepadAxisEditorHit::SensitivityDown,
                    _ => GamepadAxisEditorHit::DeadzoneDown,
                };
                assert_eq!(
                    hit_test_gamepad_axis_editor(width, height, x, y),
                    Some(expected)
                );
            }
            let sensitivity = geometry.rows[2];
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (sensitivity.x + sensitivity.width * 90 / 100) as i32,
                    (sensitivity.y + sensitivity.height / 2) as i32,
                ),
                Some(GamepadAxisEditorHit::SensitivityUp)
            );
            let deadzone = geometry.rows[3];
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (deadzone.x + deadzone.width * 90 / 100) as i32,
                    (deadzone.y + deadzone.height / 2) as i32,
                ),
                Some(GamepadAxisEditorHit::DeadzoneUp)
            );
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (deadzone.x + deadzone.width * 75 / 100) as i32,
                    (deadzone.y + deadzone.height / 2) as i32,
                ),
                Some(GamepadAxisEditorHit::DeadzoneInherit)
            );
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (geometry.scope.x + 1) as i32,
                    (geometry.scope.y + 1) as i32,
                ),
                Some(GamepadAxisEditorHit::Scope)
            );
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (geometry.reset.x + 1) as i32,
                    (geometry.reset.y + 1) as i32,
                ),
                Some(GamepadAxisEditorHit::Reset)
            );
            assert_eq!(
                hit_test_gamepad_axis_editor(
                    width,
                    height,
                    (geometry.back.x + 1) as i32,
                    (geometry.back.y + 1) as i32,
                ),
                Some(GamepadAxisEditorHit::Back)
            );
        }
    }

    #[test]
    fn axis_editor_rejects_invalid_frame_buffers() {
        let mut frame = vec![9u8; 16];
        let before = frame.clone();
        assert!(!render_gamepad_axis_editor(
            &mut frame,
            736,
            240,
            PixelFormat::Rgba8,
            &GamepadAxisSettings::default(),
            16,
            "ESCOPO: GLOBAL",
        ));
        assert_eq!(frame, before);
        assert_eq!(hit_test_gamepad_axis_editor(0, 0, 0, 0), None);
    }

    #[test]
    fn profile_label_renders_on_compact_phone_and_desktop_canvases() {
        for (width, height) in [(320u32, 240u32), (400, 800), (736, 240), (2400, 1080)] {
            for (label, format) in [
                ("PADRÃO GLOBAL", PixelFormat::Rgba8),
                ("PERFIL DESTE JOGO", PixelFormat::Bgrx8),
            ] {
                let mut frame = vec![0u8; width as usize * height as usize * 4];
                assert!(render_overlay_with_profile(
                    &mut frame, width, height, format, 0, label,
                ));
                assert_eq!(frame.len(), width as usize * height as usize * 4);
                assert!(frame.iter().any(|channel| *channel != 0));
            }
        }
    }

    #[test]
    fn ninth_action_renders_and_remains_reachable_on_compact_canvas() {
        let (width, height) = (320u32, 240u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_overlay(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            ACTION_COUNT - 1,
        ));
        let geometry = geometry(width, height, ACTION_COUNT).unwrap();
        let last = &geometry.rows[ACTION_COUNT - 1];
        assert!(last.y + last.height <= height as usize);
        assert_eq!(
            hit_test(
                width,
                height,
                (last.x + last.width / 2) as i32,
                (last.y + last.height / 2) as i32,
            ),
            Some(ACTION_COUNT - 1)
        );
    }

    #[test]
    fn desktop_menu_hides_android_touch_editor_actions() {
        let (width, height) = (400u32, 800u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_desktop_overlay_with_profile(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            DESKTOP_ACTION_COUNT - 1,
            "PADRÃO GLOBAL",
        ));
        let desktop_geometry = geometry(width, height, DESKTOP_ACTION_COUNT).unwrap();
        assert_eq!(desktop_geometry.action_count, DESKTOP_ACTION_COUNT);
        let last = &desktop_geometry.rows[DESKTOP_ACTION_COUNT - 1];
        assert_eq!(
            hit_test_desktop(
                width,
                height,
                (last.x + last.width / 2) as i32,
                (last.y + last.height / 2) as i32,
            ),
            Some(DESKTOP_ACTION_COUNT - 1)
        );
        let android_geometry = geometry(width, height, ACTION_COUNT).unwrap();
        for (index, row) in android_geometry
            .rows
            .iter()
            .enumerate()
            .skip(DESKTOP_ACTION_COUNT)
        {
            assert_eq!(
                hit_test(
                    width,
                    height,
                    (row.x + row.width / 2) as i32,
                    (row.y + row.height / 2) as i32,
                ),
                Some(index)
            );
        }
        for row in desktop_geometry.rows.iter().take(DESKTOP_ACTION_COUNT) {
            let action = hit_test_desktop(
                width,
                height,
                (row.x + row.width / 2) as i32,
                (row.y + row.height / 2) as i32,
            );
            assert!(action.is_some_and(|index| index < DESKTOP_ACTION_COUNT));
        }
    }

    #[test]
    fn control_editor_alignment_guides_follow_the_selected_center() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
            let (width, height) = (400u32, 800u32);
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            let original = frame.clone();
            assert!(render_control_editor_guides(
                &mut frame,
                width,
                height,
                format,
                (120, 360),
            ));
            let guide_pixel = (360usize * width as usize + 120) * 4;
            let outside_pixel = (10usize * width as usize + 10) * 4;
            assert_ne!(
                &frame[guide_pixel..guide_pixel + 3],
                &original[guide_pixel..guide_pixel + 3]
            );
            assert_eq!(
                &frame[outside_pixel..outside_pixel + 3],
                &original[outside_pixel..outside_pixel + 3]
            );
        }

        let mut invalid = vec![0u8; 4];
        assert!(!render_control_editor_guides(
            &mut invalid,
            0,
            1,
            PixelFormat::Rgba8,
            (0, 0),
        ));
    }

    #[test]
    fn android_menu_shortcut_has_a_matching_render_and_hit_target() {
        let (width, height) = (2400u32, 1080u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_menu_button(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8
        ));
        let mut target = None;
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                if hit_test_menu_button(width, height, x, y) {
                    target = Some((x, y));
                    break;
                }
            }
            if target.is_some() {
                break;
            }
        }
        let (x, y) = target.expect("visible menu button has a hit target");
        assert!(hit_test_menu_button(width, height, x, y));
        assert!(!hit_test_menu_button(width, height, 0, 0));
    }

    #[test]
    fn android_menu_shortcut_has_a_touch_target_at_least_48_scaled_pixels_tall() {
        for (width, height) in [(320u32, 240u32), (736, 240), (2400, 1080)] {
            let (visible, scale) = menu_button_rect(width, height).unwrap();
            let hit = menu_button_hit_rect(width, height).unwrap();
            let expected_height = (48 * scale).min(height as usize);
            assert_eq!(hit.height, expected_height);
            assert!(hit.height >= visible.height);
            assert!(hit.x <= visible.x);
            assert!(hit.x + hit.width >= visible.x + visible.width);
            assert!(hit.y <= visible.y);
            assert!(hit.y + hit.height >= visible.y + visible.height);

            let outside_visible_but_inside_hit = (visible.x + visible.width / 2) as i32;
            let y = hit.y as i32;
            assert!(hit_test_menu_button(
                width,
                height,
                outside_visible_but_inside_hit,
                y,
            ));
        }
    }

    #[test]
    fn confirmation_hit_testing_matches_cancel_and_confirm_rows() {
        for (width, height) in [(736, 240), (2400, 1080), (800, 960), (400, 800), (320, 240)] {
            let geometry = confirmation_geometry(width, height).unwrap();
            for (index, row) in geometry.rows.iter().enumerate() {
                let x = (row.x + row.width / 2) as i32;
                let y = (row.y + row.height / 2) as i32;
                assert_eq!(hit_test_confirmation(width, height, x, y), Some(index));
            }
            assert_eq!(hit_test_confirmation(width, height, 0, 0), None);
        }
    }

    #[test]
    fn confirmation_overlay_supports_both_pixel_formats_and_actions() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
            for action in [
                ConfirmationAction::Restart,
                ConfirmationAction::BackToLibrary,
            ] {
                let (width, height) = (736u32, 240u32);
                let mut frame = vec![40u8; width as usize * height as usize * 4];
                let length = frame.len();
                assert!(render_confirmation_overlay(
                    &mut frame, width, height, format, action, 1,
                ));
                assert_eq!(frame.len(), length);
                assert_ne!(frame, vec![40u8; length]);
                if format == PixelFormat::Rgba8 {
                    assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
                }
            }
        }
    }

    #[test]
    fn overlay_supports_rgba_and_bgrx_without_allocating_or_changing_frame_size() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
            let (width, height) = (736u32, 240u32);
            let mut frame = vec![40u8; width as usize * height as usize * 4];
            let length = frame.len();
            assert!(render_overlay(&mut frame, width, height, format, 1));
            assert_eq!(frame.len(), length);
            assert_ne!(frame, vec![40u8; length]);
            if format == PixelFormat::Rgba8 {
                assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
            }
        }
    }

    #[test]
    fn landscape_quick_menu_groups_actions_in_one_column_and_preserves_indices() {
        let (width, height) = (800u32, 480u32);
        let layout = menu_layout(width, height, ACTION_COUNT).unwrap();
        // Information card on the left, a single column of actions on the right.
        let info = layout.info.expect("landscape has an information card");
        assert!(info.x + info.width < layout.rows[0].x);
        assert_eq!(layout.group_count, 3);
        for index in 1..ACTION_COUNT {
            assert_eq!(layout.rows[index].x, layout.rows[0].x);
            assert!(layout.rows[index].y > layout.rows[index - 1].y);
        }
        // Every row sits inside its group container, and groups do not overlap.
        for (slot, window) in [(0usize, 0..1), (1, 1..3), (2, 3..ACTION_COUNT)] {
            let group = layout.groups[slot];
            for index in window {
                let row = layout.rows[index];
                assert!(row.x >= group.x && row.x + row.width <= group.x + group.width);
                assert!(row.y >= group.y && row.y + row.height <= group.y + group.height);
            }
        }
        assert!(layout.groups[0].y + layout.groups[0].height <= layout.groups[1].y);
        assert!(layout.groups[1].y + layout.groups[1].height <= layout.groups[2].y);

        for (index, row) in layout.rows.iter().take(ACTION_COUNT).enumerate() {
            assert_eq!(
                hit_test(
                    width,
                    height,
                    (row.x + row.width / 2) as i32,
                    (row.y + row.height / 2) as i32,
                ),
                Some(index),
                "action {index} must keep its existing hit-test index",
            );
        }
        // The info card is not an action.
        assert_eq!(
            hit_test(width, height, (info.x + 20) as i32, (info.y + 20) as i32),
            None
        );

        let portrait = menu_layout(400, 800, ACTION_COUNT).unwrap();
        assert!(portrait.info.is_none());
        assert_eq!(portrait.rows[0].x, portrait.rows[1].x);
        assert!(portrait.rows[1].y > portrait.rows[0].y);
    }

    #[test]
    fn quick_menu_directional_navigation_is_a_single_column_without_wrapping() {
        let (width, height) = (800u32, 480u32);
        assert_eq!(move_selection(width, height, 0, 0, 1, ACTION_COUNT), 1);
        assert_eq!(move_selection(width, height, 1, 0, 1, ACTION_COUNT), 2);
        assert_eq!(move_selection(width, height, 2, 0, -1, ACTION_COUNT), 1);
        assert_eq!(move_selection(width, height, 0, 0, -1, ACTION_COUNT), 0);
        assert_eq!(move_selection(width, height, 12, 0, 1, ACTION_COUNT), 12);
        assert_eq!(move_selection(width, height, 1, 1, 0, ACTION_COUNT), 1);
        assert_eq!(move_selection(width, height, 1, -1, 0, ACTION_COUNT), 1);
        assert_eq!(move_selection(width, height, 7, 0, 1, 9), 8);
        assert_eq!(move_selection(width, height, 8, 0, 1, 9), 8);

        assert_eq!(move_selection(400, 800, 0, 0, 1, ACTION_COUNT), 1);
        assert_eq!(move_selection(400, 800, 0, 1, 0, ACTION_COUNT), 0);
        assert_eq!(move_selection(400, 800, 12, 0, -1, ACTION_COUNT), 11);
        assert_eq!(move_selection(width, height, 99, 0, 0, ACTION_COUNT), 12);
        assert_eq!(move_selection(width, height, 99, 0, 0, 0), 0);
    }

    #[test]
    fn quick_menu_uses_aceris_panel_chrome_and_clear_selection_marker() {
        let width = 400u32;
        let height = 800u32;
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_overlay(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            0
        ));

        let layout = geometry(width, height, ACTION_COUNT).unwrap();
        // Selection is a filled pill at the row centre; no coloured edge bar
        // and no red strip on the panel top any more.
        let selected = layout.rows[0];
        let centre =
            ((selected.y + selected.height / 2) * width as usize + selected.x + selected.width / 8)
                * 4;
        // The focused row is a light pill with dark text.
        for (got, want) in frame[centre..centre + 3]
            .iter()
            .zip(brand::rgb(brand::TEXT))
        {
            assert!(
                got.abs_diff(want) <= 2,
                "selection pill colour {got} vs {want}"
            );
        }
        let top_mid = (((layout.panel.y + 2 * layout.scale) * width as usize)
            + layout.panel.x
            + layout.panel.width / 2)
            * 4;
        assert_ne!(&frame[top_mid..top_mid + 3], &brand::rgb(brand::ACCENT_RED));

        let border = ((layout.panel.y + 24 * layout.scale) * width as usize + layout.panel.x) * 4;
        assert_eq!(&frame[border..border + 3], &brand::rgb(brand::BORDER));
    }

    #[test]
    fn diagnostic_overlay_renders_for_both_host_pixel_formats() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
            let (width, height) = (400u32, 800u32);
            let mut frame = vec![0u8; width as usize * height as usize * 4];
            let original = frame.clone();
            assert!(render_diagnostics_overlay(
                &mut frame,
                width,
                height,
                format,
                0x0010_2030,
                2,
                Some("srv:GetServiceHandle(dsp::DSP)"),
                Some("presented_fps=58.5, frame_ms_p95=19.3"),
                Some("S4 W:4800/4800 D:0 P:0 E:0"),
                Some(crate::gpu::PicaTextureCacheStats {
                    hits: 100,
                    misses: 25,
                    decoded_tiles: 25,
                    evicted_tiles: 3,
                    invalidations: 2,
                    physical_bytes_read: 2048,
                    resident_tiles: 12,
                }),
            ));
            assert_ne!(frame, original);
            let outside = ((height as usize - 4) * width as usize + width as usize - 4) * 4;
            assert_eq!(
                &frame[outside..outside + 3],
                &original[outside..outside + 3]
            );
        }

        let mut invalid = vec![7u8; 8];
        let before = invalid.clone();
        assert!(!render_diagnostics_overlay(
            &mut invalid,
            400,
            800,
            PixelFormat::Rgba8,
            0,
            0,
            None,
            None,
            None,
            None,
        ));
        assert_eq!(invalid, before);
    }

    #[test]
    fn pica_texture_cache_diagnostic_lines_report_software_cache_counters() {
        let lines = pica_texture_cache_diagnostic_lines(Some(crate::gpu::PicaTextureCacheStats {
            hits: 100,
            misses: 25,
            decoded_tiles: 25,
            evicted_tiles: 3,
            invalidations: 2,
            physical_bytes_read: 2048,
            resident_tiles: 12,
        }));
        assert_eq!(
            lines,
            vec![
                "PICA SW H:100 M:25 HIT:80%".to_owned(),
                "PICA SW TILE:12/1024 D:25 E:3 I:2".to_owned(),
                "PICA SW SRC: 2.0 KiB".to_owned(),
            ],
        );
        assert_eq!(
            pica_texture_cache_diagnostic_lines(None),
            vec!["PICA SW CACHE: INATIVA".to_owned()],
        );
    }

    #[test]
    fn invalid_dimensions_or_buffer_lengths_leave_the_frame_unchanged() {
        let mut frame = vec![17u8; 16];
        let before = frame.clone();
        assert!(!render_overlay(&mut frame, 0, 0, PixelFormat::Rgba8, 0));
        assert!(!render_overlay(&mut frame, 736, 240, PixelFormat::Rgba8, 0));
        assert_eq!(frame, before);
        assert_eq!(hit_test(0, 0, 2, 2), None);
    }

    #[test]
    fn scope_and_reset_labels_render_on_compact_android_canvas() {
        let (width, height) = (320u32, 240u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_overlay_with_control_profiles(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            ACTION_COUNT - 1,
            "TELAS: GLOBAL | CONTROLES: JOGO",
            "RESTAURAR PERFIL",
            "PADRÃO GLOBAL",
        ));
        let geometry = geometry(width, height, ACTION_COUNT).unwrap();
        let last = geometry.rows[ACTION_COUNT - 1];
        assert_eq!(
            hit_test(
                width,
                height,
                (last.x + last.width / 2) as i32,
                (last.y + last.height / 2) as i32,
            ),
            Some(ACTION_COUNT - 1)
        );
    }

    #[test]
    fn android_menu_labels_scale_down_on_short_and_narrow_surfaces() {
        for (width, height) in [(320u32, 180u32), (240u32, 320u32)] {
            let layout = geometry(width, height, ACTION_COUNT).unwrap();
            let labels = [
                "CONTINUAR",
                "REINICIAR",
                "VOLTAR À BIBLIOTECA",
                "ALTERAR LAYOUT",
                "TROCAR TELAS",
                "PADRÃO GLOBAL",
                "RESTAURAR CONTROLES",
                "ESCOPO DOS CONTROLES",
                "EDITAR CONTROLES",
                "CAPTURAR TELA",
                "DIAGNÓSTICO",
                "MAPEAR CONTROLE",
                "TURBO: DESLIGADO",
                "OPÇÕES DO NÚCLEO",
            ];
            assert_eq!(
                menu_row_text_scale(
                    &layout,
                    ACTION_COUNT,
                    layout.scale,
                    &labels,
                    "RESTAURAR PERFIL",
                    "PADRÃO GLOBAL",
                ),
                1,
                "labels must fit at one-pixel font scale on {width}x{height}",
            );

            let mut frame = vec![0u8; width as usize * height as usize * 4];
            assert!(render_overlay_with_control_profiles(
                &mut frame,
                width,
                height,
                PixelFormat::Rgba8,
                ACTION_COUNT - 1,
                "TELAS: GLOBAL | CONTROLES: JOGO",
                "RESTAURAR PERFIL",
                "PADRÃO GLOBAL",
            ));
            for (index, row) in layout.rows.iter().take(ACTION_COUNT).enumerate() {
                assert_eq!(
                    hit_test(
                        width,
                        height,
                        (row.x + row.width / 2) as i32,
                        (row.y + row.height / 2) as i32,
                    ),
                    Some(index),
                );
            }
        }
    }
    #[test]
    fn core_options_overlay_renders_and_hit_tests_rows() {
        let options = vec![
            (
                "video_renderer".to_string(),
                "software".to_string(),
                vec!["software".to_string(), "vulkan".to_string()],
            ),
            (
                "resolution_factor".to_string(),
                "2x".to_string(),
                vec!["1x".to_string(), "2x".to_string(), "3x".to_string()],
            ),
        ];
        let (width, height) = (320u32, 240u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        assert!(render_core_options_overlay(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            &options,
            1,
            0,
        ));

        let layout = geometry(width, height, options.len()).unwrap();
        let row = layout.rows[1];
        assert_eq!(
            hit_test_core_option(
                width,
                height,
                (row.x + row.width / 2) as i32,
                (row.y + row.height / 2) as i32,
                options.len(),
                0,
            ),
            Some(1),
        );
        assert!(render_core_options_overlay(
            &mut frame,
            width,
            height,
            PixelFormat::Rgba8,
            &[],
            0,
            0,
        ));
        assert_eq!(hit_test_core_option(width, height, 20, 20, 0, 0), None);
    }

    #[test]
    fn fps_counter_uses_only_successfully_presented_frames() {
        let started = Instant::now();
        let mut counter = FpsCounter {
            interval_started: started,
            presented_frames: 0,
            value: 0,
            last_presented_at: None,
            frame_interval_total_ns: 0,
            frame_interval_samples: 0,
            frame_time_ms_tenths: None,
        };
        for frame in 0..20 {
            counter.record_frame_at(
                frame % 2 == 0,
                started + Duration::from_millis((frame + 1) * 25),
            );
        }
        assert_eq!(counter.value(), 20);
        assert_eq!(counter.frame_time_ms_tenths(), Some(500));
    }

    #[test]
    fn fps_counter_ignores_long_background_gaps_in_frame_time() {
        let started = Instant::now();
        let mut counter = FpsCounter {
            interval_started: started,
            presented_frames: 0,
            value: 0,
            last_presented_at: None,
            frame_interval_total_ns: 0,
            frame_interval_samples: 0,
            frame_time_ms_tenths: None,
        };
        counter.record_frame_at(true, started);
        counter.record_frame_at(true, started + Duration::from_millis(16));
        counter.record_frame_at(true, started + Duration::from_secs(3));
        counter.record_frame_at(false, started + Duration::from_millis(3200));
        assert_eq!(counter.frame_time_ms_tenths(), Some(160));
    }

    #[test]
    fn fps_overlay_renders_fps_and_frame_time_on_rgba_and_bgrx_surfaces() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgrx8] {
            let mut frame = vec![0u8; 320 * 240 * 4];
            assert!(render_fps_overlay(
                &mut frame,
                320,
                240,
                format,
                60,
                Some(167)
            ));
            assert!(frame.iter().any(|byte| *byte != 0));
            assert!(!render_fps_overlay(
                &mut frame[..16],
                320,
                240,
                format,
                60,
                Some(167)
            ));
        }
    }
}

/// Left card of the landscape quick menu: title, active profile and the
/// controller hints, in the spirit of a console pause screen.
fn draw_landscape_info_card(
    frame: &mut [u8],
    width: usize,
    height: usize,
    info: Rect,
    scale: usize,
    profile_label: &str,
    format: PixelFormat,
) {
    let outer = Rect {
        x: info.x.saturating_sub(scale),
        y: info.y.saturating_sub(scale),
        width: info.width + 2 * scale,
        height: info.height + 2 * scale,
    };
    blend_rounded_rect(
        frame,
        width,
        outer,
        brand::rgb(brand::BORDER),
        200,
        17 * scale,
        format,
    );
    blend_rounded_rect(
        frame,
        width,
        info,
        brand::rgb(brand::SURFACE_PANEL),
        235,
        16 * scale,
        format,
    );
    let pad = 18 * scale;
    let title = "MENU DO JOGO";
    let mut title_scale = scale * 3;
    while title_scale > 1
        && font::measure_text_with_weight(title, title_scale, font::TextWeight::Semibold)
            > info.width.saturating_sub(pad * 2)
    {
        title_scale -= 1;
    }
    draw_text_for_format(
        frame,
        width,
        height,
        info.x + pad,
        info.y + pad,
        title_scale,
        title,
        brand::rgb(brand::TEXT),
        format,
    );
    let profile_y = info.y + pad + 7 * title_scale + 12 * scale;
    draw_text_for_format(
        frame,
        width,
        height,
        info.x + pad,
        profile_y,
        scale,
        "PERFIL DE CONTROLES",
        brand::rgb(brand::TEXT_MUTED),
        format,
    );
    // Profile chip.
    let chip_text_scale = scale;
    let chip_w =
        font::measure_text_with_weight(profile_label, chip_text_scale, font::TextWeight::Semibold)
            + 20 * scale;
    let chip = Rect {
        x: info.x + pad,
        y: profile_y + 12 * scale,
        width: chip_w.min(info.width.saturating_sub(pad * 2)),
        height: 18 * scale,
    };
    blend_rounded_rect(
        frame,
        width,
        chip,
        brand::rgb(brand::SURFACE_CARD),
        240,
        chip.height / 2,
        format,
    );
    draw_text_for_format(
        frame,
        width,
        height,
        chip.x + 10 * scale,
        font::centered_text_y(chip.y, chip.height, chip_text_scale),
        chip_text_scale,
        profile_label,
        brand::rgb(brand::ACCENT_GREEN_LIGHT),
        format,
    );
    // Controller hints at the bottom of the card.
    let hints = ["A  SELECIONAR", "B  CONTINUAR"];
    let line = 12 * scale;
    let mut y = (info.y + info.height).saturating_sub(pad + hints.len() * line);
    for hint in hints {
        draw_text_for_format(
            frame,
            width,
            height,
            info.x + pad,
            y,
            scale,
            hint,
            brand::rgb(brand::TEXT_MUTED),
            format,
        );
        y += line;
    }
}
