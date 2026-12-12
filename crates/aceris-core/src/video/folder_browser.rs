//! In-app folder browser used where the host has no folder picker of its own
//! (the desktop frontend). It is drawn in the same console style as the rest
//! of the launcher and is driven by the shared navigation bits, the mouse and
//! the keyboard, so every device behaves the same way.
//!
//! Layout (landscape, logical units): locations and "Up" as stacked cards on
//! the left; the location bar and folder list on the right; the actions on the
//! title row. Directories are listed without following symlinks and capped,
//! so a huge folder can never stall the frame loop.

use super::console_ui::{self, Canvas, Icon};
use super::vector_font::Weight;
use aceris_common::brand;
use std::fs;
use std::path::{Path, PathBuf};

/// Directories listed per location.
pub const MAX_LISTED_DIRECTORIES: usize = 4096;

/// A named jump target shown as a location card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub label: String,
    pub path: PathBuf,
}

/// What the user chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserOutcome {
    /// Keep browsing.
    Open,
    /// "Use this folder".
    Chosen(PathBuf),
    /// Closed without choosing.
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserHit {
    Location(usize),
    Up,
    Use,
    Cancel,
    Row(usize),
}

/// Colours resolved through the active theme and accent.
#[derive(Clone, Copy, Debug)]
pub struct BrowserPalette {
    pub panel: u32,
    pub card: u32,
    pub selected: u32,
    pub button: u32,
    pub border: u32,
    pub accent: u32,
    /// Controller/keyboard focus ring is hidden for touch and mouse.
    pub show_focus: bool,
}

/// Labels, already localized by the caller.
#[derive(Clone, Debug)]
pub struct BrowserText {
    pub title: String,
    pub use_label: String,
    pub cancel_label: String,
    pub up_label: String,
    pub path_label: String,
    pub empty_label: String,
    pub hint: String,
}

#[derive(Clone, Debug)]
pub struct FolderBrowser {
    current: PathBuf,
    directories: Vec<PathBuf>,
    selected: usize,
    first_visible: usize,
    locations: Vec<Location>,
    notice: Option<String>,
    truncated: bool,
}

/// Rectangles in logical units: `(x, y, w, h)`.
type Rect = (f32, f32, f32, f32);

#[derive(Clone, Copy, Debug)]
pub struct BrowserGeometry {
    pub panel: Rect,
    pub title_y: f32,
    pub cards: [Rect; 4],
    pub use_button: Rect,
    pub cancel_button: Rect,
    pub path_bar: Rect,
    pub list_x: f32,
    pub list_w: f32,
    pub list_top: f32,
    pub hint_y: f32,
    pub row_h: f32,
    pub row_gap: f32,
    pub visible_rows: usize,
}

/// Geometry for a logical surface; `None` when it is too small to use.
pub fn geometry(lw: f32, lh: f32) -> Option<BrowserGeometry> {
    if lw < 480.0 || lh < 300.0 {
        return None;
    }
    let panel = (12.0, 12.0, lw - 24.0, lh - 24.0);
    let inset = 18.0;
    let left_x = panel.0 + inset;
    let col_w = (panel.2 * 0.28).clamp(150.0, 260.0);
    let content_top = panel.1 + 64.0;
    let card = |i: usize| (left_x, content_top + i as f32 * 50.0, col_w, 44.0);
    let cards = [card(0), card(1), card(2), card(3)];
    let right = panel.0 + panel.2 - inset;
    let cancel_button = (right - 112.0, panel.1 + 10.0, 112.0, 40.0);
    let use_button = (cancel_button.0 - 10.0 - 188.0, cancel_button.1, 188.0, 40.0);
    let list_x = left_x + col_w + 16.0;
    let list_w = right - list_x;
    let path_bar = (list_x, content_top, list_w, 36.0);
    let list_top = content_top + 36.0 + 8.0;
    let hint_y = panel.1 + panel.3 - 28.0;
    let (row_h, row_gap) = (44.0, 4.0);
    let available = hint_y - 8.0 - list_top;
    let visible_rows = (((available + row_gap) / (row_h + row_gap)).floor() as usize).max(1);
    Some(BrowserGeometry {
        panel,
        title_y: panel.1 + 14.0,
        cards,
        use_button,
        cancel_button,
        path_bar,
        list_x,
        list_w,
        list_top,
        hint_y,
        row_h,
        row_gap,
        visible_rows,
    })
}

fn contains(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect.0 && x < rect.0 + rect.2 && y >= rect.1 && y < rect.1 + rect.3
}

/// Lists the real child directories of `path`, sorted case-insensitively,
/// hiding dot-folders. Returns whether the list was cut at the cap.
pub fn list_directories(path: &Path) -> std::io::Result<(Vec<PathBuf>, bool)> {
    let mut directories = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(path)? {
        let Ok(entry) = entry else { continue };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // `file_type` does not follow symlinks, so links never appear as folders.
        if !file_type.is_dir() {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if directories.len() >= MAX_LISTED_DIRECTORIES {
            truncated = true;
            break;
        }
        directories.push(entry.path());
    }
    directories.sort_by_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    Ok((directories, truncated))
}

impl FolderBrowser {
    /// Opens the browser at `start` (falling back to the first location).
    pub fn open(start: PathBuf, locations: Vec<Location>) -> Self {
        let mut browser = Self {
            current: start.clone(),
            directories: Vec::new(),
            selected: 0,
            first_visible: 0,
            locations,
            notice: None,
            truncated: false,
        };
        if !browser.go_to(start) {
            let fallback = browser
                .locations
                .iter()
                .map(|location| location.path.clone())
                .find(|path| path.is_dir());
            if let Some(path) = fallback {
                browser.go_to(path);
            }
        }
        browser
    }

    pub fn current(&self) -> &Path {
        &self.current
    }

    pub fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn can_go_up(&self) -> bool {
        self.current.parent().is_some()
    }

    fn go_to(&mut self, path: PathBuf) -> bool {
        match list_directories(&path) {
            Ok((directories, truncated)) => {
                self.current = path;
                self.directories = directories;
                self.truncated = truncated;
                self.selected = 0;
                self.first_visible = 0;
                self.notice = None;
                true
            }
            Err(error) => {
                self.notice = Some(format!("NÃO FOI POSSÍVEL ABRIR A PASTA: {error}"));
                false
            }
        }
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.current.parent().map(Path::to_path_buf) {
            let came_from = self.current.clone();
            if self.go_to(parent) {
                if let Some(index) = self.directories.iter().position(|d| *d == came_from) {
                    self.selected = index;
                }
            }
        }
    }

    pub fn enter_selected(&mut self) {
        if let Some(path) = self.directories.get(self.selected).cloned() {
            self.go_to(path);
        }
    }

    pub fn go_to_location(&mut self, index: usize) {
        if let Some(path) = self
            .locations
            .get(index)
            .map(|location| location.path.clone())
        {
            self.go_to(path);
        }
    }

    /// Moves the selection, clamped to the list.
    pub fn move_selection(&mut self, delta: i32) {
        if self.directories.is_empty() {
            return;
        }
        let last = self.directories.len() as i64 - 1;
        self.selected = (self.selected as i64 + i64::from(delta)).clamp(0, last) as usize;
    }

    /// Keeps the selection inside the window of `visible` rows.
    pub fn follow_selection(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.selected < self.first_visible {
            self.first_visible = self.selected;
        } else if self.selected >= self.first_visible + visible {
            self.first_visible = self.selected + 1 - visible;
        }
        self.first_visible = self
            .first_visible
            .min(self.directories.len().saturating_sub(visible));
    }

    pub fn first_visible(&self) -> usize {
        self.first_visible
    }

    pub fn use_current(&self) -> BrowserOutcome {
        BrowserOutcome::Chosen(self.current.clone())
    }

    /// Hit-test in logical coordinates.
    pub fn hit_test(&self, geometry: &BrowserGeometry, x: f32, y: f32) -> Option<BrowserHit> {
        for index in 0..3.min(self.locations.len()) {
            if contains(geometry.cards[index], x, y) {
                return Some(BrowserHit::Location(index));
            }
        }
        if contains(geometry.cards[3], x, y) && self.can_go_up() {
            return Some(BrowserHit::Up);
        }
        if contains(geometry.use_button, x, y) {
            return Some(BrowserHit::Use);
        }
        if contains(geometry.cancel_button, x, y) {
            return Some(BrowserHit::Cancel);
        }
        for slot in 0..geometry.visible_rows {
            let index = self.first_visible + slot;
            if index >= self.directories.len() {
                break;
            }
            let top = geometry.list_top + slot as f32 * (geometry.row_h + geometry.row_gap);
            if contains(
                (geometry.list_x, top, geometry.list_w, geometry.row_h),
                x,
                y,
            ) {
                return Some(BrowserHit::Row(index));
            }
        }
        None
    }

    /// Applies a hit as a click. Rows are opened; the rest map to actions.
    pub fn click(&mut self, hit: BrowserHit) -> BrowserOutcome {
        match hit {
            BrowserHit::Location(index) => self.go_to_location(index),
            BrowserHit::Up => self.go_up(),
            BrowserHit::Use => return self.use_current(),
            BrowserHit::Cancel => return BrowserOutcome::Cancelled,
            BrowserHit::Row(index) => {
                self.selected = index;
                self.enter_selected();
            }
        }
        BrowserOutcome::Open
    }

    /// Draws the browser over an already rendered launcher frame.
    pub fn render(
        &self,
        canvas: &mut Canvas,
        geometry: &BrowserGeometry,
        palette: BrowserPalette,
        text: &BrowserText,
    ) {
        let (px, py, pw, ph) = geometry.panel;
        canvas.rect(0.0, 0.0, 4096.0, 4096.0, 0.0, brand::SURFACE_BASE, 0.74);
        canvas.shadow(px, py, pw, ph, 18.0, 24.0, 8.0, 0.55);
        canvas.rect(px, py, pw, ph, 18.0, palette.panel, 0.97);
        canvas.ring(px, py, pw, ph, 18.0, 1.0, palette.border, 0.6);

        // Title with the accent folder chip.
        let chip_cx = px + 18.0 + 15.0;
        let chip_cy = geometry.use_button.1 + geometry.use_button.3 / 2.0;
        canvas.circle(chip_cx, chip_cy, 15.0, palette.accent, 1.0);
        console_ui::draw_icon(
            canvas,
            Icon::Folder,
            chip_cx,
            chip_cy,
            17.0,
            brand::TEXT,
            1.0,
        );
        let title_room = geometry.use_button.0 - (chip_cx + 26.0) - 12.0;
        let title = super::text::ellipsize(
            &text.title,
            22.0 * canvas.scale,
            super::text::Weight::Bold,
            title_room * canvas.scale,
        );
        canvas.text(
            chip_cx + 26.0,
            chip_cy - 11.0,
            22.0,
            Weight::Bold,
            brand::TEXT,
            1.0,
            &title,
        );

        draw_pill(canvas, geometry.use_button, palette, &text.use_label, true);
        draw_pill(
            canvas,
            geometry.cancel_button,
            palette,
            &text.cancel_label,
            false,
        );

        // Location cards (first three) and Up.
        for (index, location) in self.locations.iter().take(3).enumerate() {
            let rect = geometry.cards[index];
            draw_card(canvas, rect, palette, 0.92);
            canvas.circle(
                rect.0 + 24.0,
                rect.1 + rect.3 / 2.0,
                10.0,
                palette.selected,
                1.0,
            );
            console_ui::draw_icon(
                canvas,
                Icon::Folder,
                rect.0 + 24.0,
                rect.1 + rect.3 / 2.0,
                13.0,
                brand::TEXT,
                1.0,
            );
            let label = super::text::ellipsize(
                &location.label,
                15.0 * canvas.scale,
                super::text::Weight::Semibold,
                (rect.2 - 56.0) * canvas.scale,
            );
            canvas.text(
                rect.0 + 44.0,
                rect.1 + rect.3 / 2.0 - 8.0,
                15.0,
                Weight::Semibold,
                brand::TEXT,
                1.0,
                &label,
            );
        }
        let up = geometry.cards[3];
        let up_alpha = if self.can_go_up() { 0.92 } else { 0.4 };
        draw_card(canvas, up, palette, up_alpha);
        console_ui::draw_icon(
            canvas,
            Icon::Up,
            up.0 + 24.0,
            up.1 + up.3 / 2.0,
            18.0,
            brand::TEXT,
            up_alpha,
        );
        canvas.text(
            up.0 + 44.0,
            up.1 + up.3 / 2.0 - 8.0,
            15.0,
            Weight::Semibold,
            brand::TEXT,
            up_alpha,
            &text.up_label,
        );

        // Location bar.
        let (bx, by, bw, bh) = geometry.path_bar;
        canvas.rect(bx, by, bw, bh, 12.0, palette.card, 0.7);
        canvas.ring(bx, by, bw, bh, 12.0, 1.0, palette.border, 0.55);
        console_ui::draw_icon(
            canvas,
            Icon::Folder,
            bx + 20.0,
            by + bh / 2.0,
            17.0,
            palette.accent,
            1.0,
        );
        let path = self.current.display().to_string();
        let shown = console_ui::tail_ellipsize(&path, 14.0, Weight::Regular, bw - 52.0);
        canvas.text(
            bx + 38.0,
            by + bh / 2.0 - 7.0,
            14.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            1.0,
            &shown,
        );

        // Folder rows.
        for slot in 0..geometry.visible_rows {
            let index = self.first_visible + slot;
            let Some(directory) = self.directories.get(index) else {
                break;
            };
            let top = geometry.list_top + slot as f32 * (geometry.row_h + geometry.row_gap);
            let (x, w, h) = (geometry.list_x, geometry.list_w, geometry.row_h);
            let selected = palette.show_focus && index == self.selected;
            canvas.rect(
                x,
                top,
                w,
                h,
                14.0,
                if selected {
                    palette.selected
                } else {
                    palette.card
                },
                if selected { 0.95 } else { 0.8 },
            );
            if selected {
                canvas.ring(
                    x - 1.0,
                    top - 1.0,
                    w + 2.0,
                    h + 2.0,
                    15.0,
                    2.2,
                    palette.accent,
                    1.0,
                );
            } else {
                canvas.ring(x, top, w, h, 14.0, 1.0, palette.border, 0.45);
            }
            console_ui::draw_icon(
                canvas,
                Icon::Folder,
                x + 24.0,
                top + h / 2.0,
                20.0,
                if selected {
                    palette.accent
                } else {
                    brand::TEXT_MUTED
                },
                1.0,
            );
            let name = directory
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| directory.display().to_string());
            let name = super::text::ellipsize(
                &name,
                16.0 * canvas.scale,
                super::text::Weight::Semibold,
                (w - 76.0) * canvas.scale,
            );
            canvas.text(
                x + 44.0,
                top + h / 2.0 - 8.0,
                16.0,
                Weight::Semibold,
                brand::TEXT,
                1.0,
                &name,
            );
            let (cx, cy) = (x + w - 22.0, top + h / 2.0);
            canvas.polyline(
                &[(cx - 3.0, cy - 6.0), (cx + 3.0, cy), (cx - 3.0, cy + 6.0)],
                2.0,
                brand::TEXT_SUBTLE,
                1.0,
            );
        }
        if self.directories.len() > geometry.visible_rows {
            let track_h = geometry.visible_rows as f32 * (geometry.row_h + geometry.row_gap)
                - geometry.row_gap;
            let thumb_h =
                (track_h * geometry.visible_rows as f32 / self.directories.len() as f32).max(24.0);
            let max_first = (self.directories.len() - geometry.visible_rows) as f32;
            let thumb_y = geometry.list_top
                + (track_h - thumb_h) * (self.first_visible as f32 / max_first).clamp(0.0, 1.0);
            let track_x = geometry.list_x + geometry.list_w - 4.0;
            canvas.rect(
                track_x,
                geometry.list_top,
                3.0,
                track_h,
                1.5,
                brand::TEXT,
                0.08,
            );
            canvas.rect(track_x, thumb_y, 3.0, thumb_h, 1.5, brand::TEXT, 0.4);
        }
        if self.directories.is_empty() {
            canvas.text(
                geometry.list_x + 8.0,
                geometry.list_top + 14.0,
                15.0,
                Weight::Regular,
                brand::TEXT_MUTED,
                1.0,
                &text.empty_label,
            );
        }

        let (hint, colour) = match &self.notice {
            Some(notice) => (notice.as_str(), brand::ACCENT_RED_LIGHT),
            None => (text.hint.as_str(), brand::TEXT_SUBTLE),
        };
        canvas.text(
            px + 18.0,
            geometry.hint_y,
            13.0,
            Weight::Regular,
            colour,
            1.0,
            hint,
        );
    }
}

fn draw_card(canvas: &mut Canvas, rect: Rect, palette: BrowserPalette, alpha: f32) {
    canvas.rect(rect.0, rect.1, rect.2, rect.3, 14.0, palette.card, alpha);
    canvas.ring(
        rect.0,
        rect.1,
        rect.2,
        rect.3,
        14.0,
        1.0,
        palette.border,
        0.7 * alpha,
    );
}

fn draw_pill(canvas: &mut Canvas, rect: Rect, palette: BrowserPalette, label: &str, primary: bool) {
    let (x, y, w, h) = rect;
    canvas.rect(
        x,
        y,
        w,
        h,
        h / 2.0,
        if primary {
            palette.selected
        } else {
            palette.button
        },
        0.95,
    );
    canvas.ring(
        x,
        y,
        w,
        h,
        h / 2.0,
        if primary { 1.6 } else { 1.0 },
        if primary {
            palette.accent
        } else {
            palette.border
        },
        if primary { 1.0 } else { 0.8 },
    );
    let size = 15.0;
    let shown = super::text::ellipsize(
        label,
        size * canvas.scale,
        super::text::Weight::Semibold,
        (w - 24.0) * canvas.scale,
    );
    let tw = Canvas::measure(size, Weight::Semibold, &shown);
    canvas.text(
        x + (w - tw) / 2.0,
        y + h / 2.0 - 8.0,
        size,
        Weight::Semibold,
        brand::TEXT,
        1.0,
        &shown,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "aceris-folder-browser-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in ["Beta", "alpha", "Gamma/inner", ".hidden"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("file.txt"), b"x").unwrap();
        root
    }

    fn browser(root: &Path) -> FolderBrowser {
        FolderBrowser::open(
            root.to_path_buf(),
            vec![Location {
                label: "Início".into(),
                path: root.to_path_buf(),
            }],
        )
    }

    #[test]
    fn lists_only_visible_directories_sorted_case_insensitively() {
        let root = temp_tree("list");
        let browser = browser(&root);
        let names: Vec<_> = browser
            .directories()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["alpha", "Beta", "Gamma"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_are_not_listed() {
        let root = temp_tree("symlink");
        std::os::unix::fs::symlink(root.join("alpha"), root.join("link")).unwrap();
        let browser = browser(&root);
        assert!(
            browser
                .directories()
                .iter()
                .all(|path| !path.ends_with("link"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn entering_and_going_up_restores_the_previous_selection() {
        let root = temp_tree("nav");
        let mut browser = browser(&root);
        browser.move_selection(2);
        assert!(browser.directories()[browser.selected()].ends_with("Gamma"));
        browser.enter_selected();
        assert!(browser.current().ends_with("Gamma"));
        assert_eq!(browser.directories().len(), 1);
        browser.go_up();
        assert_eq!(browser.current(), root);
        assert_eq!(
            browser.selected(),
            2,
            "the folder we left is selected again"
        );
        browser.move_selection(10);
        assert_eq!(browser.selected(), 2, "selection clamps at the end");
        browser.move_selection(-10);
        assert_eq!(browser.selected(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_target_keeps_the_current_folder_and_reports_a_notice() {
        let root = temp_tree("missing");
        let mut browser = browser(&root);
        assert!(!browser.go_to(root.join("does-not-exist")));
        assert_eq!(browser.current(), root);
        assert!(browser.notice().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn follow_selection_scrolls_and_hit_testing_matches_the_geometry() {
        let root = temp_tree("scroll");
        for index in 0..30 {
            fs::create_dir_all(root.join(format!("dir{index:02}"))).unwrap();
        }
        let mut browser = browser(&root);
        let geometry = geometry(1000.0, 562.5).unwrap();
        browser.move_selection(20);
        browser.follow_selection(geometry.visible_rows);
        assert!(browser.first_visible() > 0);
        assert!(browser.selected() < browser.first_visible() + geometry.visible_rows);

        let top = geometry.list_top + 5.0;
        let hit = browser.hit_test(&geometry, geometry.list_x + 10.0, top);
        assert_eq!(hit, Some(BrowserHit::Row(browser.first_visible())));
        let center = |r: Rect| (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0);
        let (ux, uy) = center(geometry.use_button);
        assert_eq!(browser.hit_test(&geometry, ux, uy), Some(BrowserHit::Use));
        let (cx, cy) = center(geometry.cancel_button);
        assert_eq!(browser.click(BrowserHit::Cancel), BrowserOutcome::Cancelled);
        assert_eq!(
            browser.hit_test(&geometry, cx, cy),
            Some(BrowserHit::Cancel)
        );
        let (lx, ly) = center(geometry.cards[0]);
        assert_eq!(
            browser.hit_test(&geometry, lx, ly),
            Some(BrowserHit::Location(0))
        );
        assert_eq!(browser.use_current(), BrowserOutcome::Chosen(root.clone()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn geometry_keeps_controls_apart_and_inside_the_panel() {
        for (w, h) in [
            (1000.0, 562.5),
            (800.0, 480.0),
            (1280.0, 720.0),
            (640.0, 360.0),
        ] {
            let g = geometry(w, h).unwrap();
            let (px, py, pw, ph) = g.panel;
            assert!(
                g.use_button.0 + g.use_button.2 <= g.cancel_button.0,
                "{w}x{h}"
            );
            assert!(g.cancel_button.0 + g.cancel_button.2 <= px + pw, "{w}x{h}");
            assert!(g.cards[3].1 + g.cards[3].3 <= g.hint_y, "{w}x{h}");
            let rows_bottom =
                g.list_top + g.visible_rows as f32 * (g.row_h + g.row_gap) - g.row_gap;
            assert!(rows_bottom <= g.hint_y, "{w}x{h}");
            assert!(g.hint_y + 16.0 <= py + ph, "{w}x{h}");
            assert!(g.visible_rows >= 3, "{w}x{h}");
        }
        assert!(geometry(300.0, 200.0).is_none());
    }
}
