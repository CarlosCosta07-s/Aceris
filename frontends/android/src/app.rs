//! Platform-neutral application logic for the Android host (and any other
//! touch host): start-up animation, game library, running a game, virtual
//! gamepad and touch-screen mapping. It owns no Android API, so it is unit
//! tested on every platform; `native_activity` feeds it events and blits the
//! RGBA frames it produces.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use aceris_common::brand;
#[cfg(target_os = "android")]
use aceris_graphics::PicaVertexComputeExecutor;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aceris_core::azahar_options::AzaharCoreOptionsStore;
use aceris_core::cheat_store::CheatStore;
use aceris_core::input::{pad, pad_from_frontend_buttons, touch_from_surface_point};
use aceris_core::input_mapping::{GamepadAxisSettings, GamepadControl, GamepadMapping};
use aceris_core::launcher_nav::{
    self, LauncherNavigator, NAV_CANCEL, NAV_CONFIRM, NAV_DOWN, NAV_LEFT, NAV_RIGHT, NAV_UP,
    NavigationOutcome,
};
use aceris_core::loader::{crypto_config::UserCryptoConfig, source::PathImageSource};
use aceris_core::video::console_ui::{self, Canvas};
use aceris_core::video::font;
#[cfg(test)]
use aceris_core::video::frontend::compute_screen_layout;
use aceris_core::video::frontend::{
    self, ORIENTATION_AUTO, ScreenLayout, ScreenLayoutMode, ScreenRect,
    compute_screen_layout_for_mode,
};
use aceris_core::video::layout_preferences::{ScreenLayoutPreferences, ScreenLayoutProfile};
use aceris_core::video::library::{
    self, ClickResult, Library, LibraryScanConfig, LibraryScanResult, VirtualControlEditScope,
};
use aceris_core::video::text;
use aceris_core::video::vector_font::Weight;
use aceris_core::video::wallpaper;
use aceris_core::video::{
    DualScreenDisplay, ScreenSurface, intro,
    quick_menu::{self, PixelFormat as MenuPixelFormat},
};
use aceris_core::{System, loaded_image::LoadedImageIdentity};

/// Reads the opt-in setting used by the Android PICA compute experiment.
/// Missing or malformed values always keep the CPU vertex path enabled.
pub(crate) fn pica_vertex_compute_enabled_from_config(contents: &str) -> bool {
    contents.lines().any(|line| {
        let line = line.split('#').next().unwrap_or_default().trim();
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case("enabled") && value.trim().eq_ignore_ascii_case("true")
    })
}

const MAX_FOLDER_PICKER_DIRECTORIES: usize = 1024;
const MAX_FOLDER_PICKER_ENTRIES: usize = 8192;

/// Minimum finger travel, expressed in surface pixels, before a tap becomes a drag.
/// The logical launcher width is 400 units in portrait and 1000 in landscape.
/// Width in surface pixels of one shelf card step, so a finger drag moves the
/// shelf exactly as far as the finger travels.
/// Launcher navigation bit for a guest-order pad button. Confirm and cancel
/// only apply to the library; the folder picker keeps its own button actions.
fn launcher_key_bit(pad_bit: u32, library: bool) -> Option<u8> {
    match pad_bit {
        pad::UP => Some(NAV_UP),
        pad::DOWN => Some(NAV_DOWN),
        pad::LEFT => Some(NAV_LEFT),
        pad::RIGHT => Some(NAV_RIGHT),
        pad::A | pad::START if library => Some(NAV_CONFIRM),
        pad::B if library => Some(NAV_CANCEL),
        pad::L if library => Some(launcher_nav::NAV_SECTION_PREV),
        pad::R if library => Some(launcher_nav::NAV_SECTION_NEXT),
        _ => None,
    }
}

fn shelf_card_pixels(width: u32) -> f32 {
    (width as f32 / 1000.0 * aceris_core::video::console_ui::geometry::CARD_STEP).max(1.0)
}

fn touch_drag_slop(width: u32, height: u32) -> i32 {
    let logical_width = if height >= width { 400.0 } else { 1000.0 };
    (width as f32 / logical_width * 8.0).round().max(12.0) as i32
}

/// Which part of the application is on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Intro {
        frame: u32,
    },
    Library,
    Game,
    GameMenu,
    CoreOptions,
    GameMenuConfirm {
        action: quick_menu::ConfirmationAction,
    },
    /// Asks for shared-storage access over the library.
    StorageAccess,
    /// Browses local directories available to the Android app.
    FolderPicker,
}

/// Whether the app may read shared storage, as reported by the Android host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageAccess {
    /// Not checked yet (the host checks after the first frame).
    Unknown,
    Granted,
    Missing,
}

/// Local directory browser for filesystem paths the Android app can access.
/// It is not an Android Storage Access Framework (SAF) tree provider.
#[derive(Clone, Debug)]
struct FolderPickerState {
    root: PathBuf,
    current: PathBuf,
    directories: Vec<PathBuf>,
    selected: usize,
    first_visible: usize,
    notice: Option<String>,
}

#[derive(Debug)]
struct FolderPickerScanResult {
    current: PathBuf,
    directories: Vec<PathBuf>,
    truncated: bool,
}

/// Enumerates one directory without following symlinks. This function is run
/// by the folder-picker worker, never by the Android frame loop.
fn scan_folder_picker_directory(
    root: &Path,
    requested: &Path,
    cancelled: Option<&AtomicBool>,
) -> io::Result<FolderPickerScanResult> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "folder scan superseded",
        ));
    }
    let root = fs::canonicalize(root)?;
    let current = fs::canonicalize(requested)?;
    if !current.starts_with(&root) || !current.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a navegação não pode sair da pasta inicial",
        ));
    }

    let mut directories = Vec::new();
    let mut entries_examined = 0usize;
    let mut truncated = false;
    for entry in fs::read_dir(&current)? {
        if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "folder scan superseded",
            ));
        }
        if entries_examined >= MAX_FOLDER_PICKER_ENTRIES {
            truncated = true;
            break;
        }
        entries_examined += 1;
        let Ok(entry) = entry else { continue };
        // file_type does not follow symbolic links.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        // current is canonical and contained by root, so its direct children
        // remain within the selected tree. Avoid per-entry canonicalize/stat.
        let path = entry.path();
        if path.starts_with(&root) {
            if directories.len() == MAX_FOLDER_PICKER_DIRECTORIES {
                truncated = true;
                break;
            }
            directories.push(path);
        }
    }

    directories.sort_by_cached_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    Ok(FolderPickerScanResult {
        current,
        directories,
        truncated,
    })
}

impl FolderPickerState {
    fn open_deferred(root: PathBuf) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "pasta inicial indisponível",
            ));
        }
        Ok(Self {
            current: root.clone(),
            root,
            directories: Vec::new(),
            selected: 0,
            first_visible: 0,
            notice: Some("LENDO SUBPASTAS...".to_string()),
        })
    }

    /// Synchronous constructor retained for deterministic unit tests.
    #[cfg(test)]
    fn open(root: PathBuf) -> io::Result<Self> {
        let mut picker = Self::open_deferred(root)?;
        picker.refresh()?;
        Ok(picker)
    }

    #[cfg(test)]
    fn refresh(&mut self) -> io::Result<()> {
        let scan = scan_folder_picker_directory(&self.root, &self.current, None)?;
        self.apply_scan(scan);
        Ok(())
    }

    fn begin_scan(&mut self, target: PathBuf) {
        self.current = target;
        self.directories.clear();
        self.selected = 0;
        self.first_visible = 0;
        self.notice = Some("LENDO SUBPASTAS...".to_string());
    }

    fn apply_scan(&mut self, scan: FolderPickerScanResult) {
        self.current = scan.current;
        self.directories = scan.directories;
        self.selected = self.selected.min(self.directories.len().saturating_sub(1));
        self.first_visible = 0;
        self.notice = scan.truncated.then(|| {
            format!(
                "LISTA LIMITADA — ATÉ {MAX_FOLDER_PICKER_DIRECTORIES} PASTAS E {MAX_FOLDER_PICKER_ENTRIES} ITENS"
            )
        });
    }

    fn selected_directory(&self) -> Option<PathBuf> {
        self.directories.get(self.selected).cloned()
    }

    fn parent_directory(&self) -> Option<PathBuf> {
        if !self.can_go_parent() {
            return None;
        }
        self.current.parent().map(Path::to_path_buf)
    }

    fn current_path(&self) -> &Path {
        &self.current
    }

    fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    fn first_visible(&self) -> usize {
        self.first_visible
    }

    fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    fn is_scanning(&self) -> bool {
        self.notice.as_deref() == Some("LENDO SUBPASTAS...")
    }

    fn set_notice(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
    }

    fn can_go_parent(&self) -> bool {
        self.current != self.root
            && self
                .current
                .parent()
                .is_some_and(|parent| parent.starts_with(&self.root))
    }

    #[cfg(test)]
    fn go_parent(&mut self) -> io::Result<bool> {
        let Some(parent) = self.parent_directory() else {
            return Ok(false);
        };
        let previous = self.current.clone();
        self.begin_scan(parent);
        match self.refresh() {
            Ok(()) => Ok(true),
            Err(error) => {
                self.current = previous;
                self.notice = Some(format!("NÃO FOI POSSÍVEL ABRIR: {error}"));
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn enter_selected(&mut self) -> io::Result<bool> {
        let Some(next) = self.selected_directory() else {
            self.notice = Some("NENHUMA SUBPASTA DISPONÍVEL".to_string());
            return Ok(false);
        };
        let previous = self.current.clone();
        self.begin_scan(next);
        match self.refresh() {
            Ok(()) => Ok(true),
            Err(error) => {
                self.current = previous;
                self.notice = Some(format!("NÃO FOI POSSÍVEL ABRIR: {error}"));
                Err(error)
            }
        }
    }

    fn select(&mut self, index: usize) {
        if index < self.directories.len() {
            self.selected = index;
        }
    }

    fn move_selection(&mut self, delta: i32, visible_rows: usize) {
        if self.directories.is_empty() || delta == 0 {
            return;
        }
        let last = self.directories.len().saturating_sub(1) as i64;
        self.selected = (self.selected as i64 + i64::from(delta)).clamp(0, last) as usize;
        let visible_rows = visible_rows.max(1);
        if self.selected < self.first_visible {
            self.first_visible = self.selected;
        } else if self.selected >= self.first_visible + visible_rows {
            self.first_visible = self.selected + 1 - visible_rows;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FolderPickerPurpose {
    #[default]
    Library,
    Wallpaper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderPickerShortcut {
    Root,
    Downloads,
    Primary,
}

fn folder_picker_shortcut_target(
    root: &Path,
    purpose: FolderPickerPurpose,
    shortcut: FolderPickerShortcut,
) -> PathBuf {
    match shortcut {
        FolderPickerShortcut::Root => root.to_path_buf(),
        FolderPickerShortcut::Downloads => root.join("Download"),
        FolderPickerShortcut::Primary => match purpose {
            FolderPickerPurpose::Library => root.join("Aceris").join("games"),
            FolderPickerPurpose::Wallpaper => root.join("Pictures"),
        },
    }
}

/// A user-selected static frame or looping RGBA wallpaper for the Android Home.
struct AndroidWallpaper {
    frames: Vec<Vec<u8>>,
    fps: u32,
}

impl AndroidWallpaper {
    const MAX_FRAMES: usize = 60;
    const FPS: u32 = 24;

    fn load(directory: &Path, fps: u32) -> Result<Self, String> {
        Self::load_with_cancellation(directory, fps, None)
    }

    fn load_with_cancellation(
        directory: &Path,
        fps: u32,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("carregamento de papel de parede cancelado".to_string());
        }
        if !(1..=60).contains(&fps) {
            return Err(format!(
                "taxa de quadros inválida para papel de parede: {fps}"
            ));
        }
        const MAX_DIRECTORY_ENTRIES: usize = 8192;
        let entries = fs::read_dir(directory)
            .map_err(|error| format!("não foi possível ler {}: {error}", directory.display()))?;
        let mut paths = Vec::new();
        let mut entries_examined = 0usize;
        for entry in entries {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("carregamento de papel de parede cancelado".to_string());
            }
            entries_examined += 1;
            if entries_examined > MAX_DIRECTORY_ENTRIES {
                return Err(format!(
                    "a pasta excede o limite de {MAX_DIRECTORY_ENTRIES} itens para papel de parede"
                ));
            }
            let Ok(entry) = entry else { continue };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let supported = path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    ["rgba", "png", "jpg", "jpeg", "webp"]
                        .iter()
                        .any(|value| extension.eq_ignore_ascii_case(value))
                });
            if !supported {
                continue;
            }
            if paths.len() == Self::MAX_FRAMES {
                return Err(format!(
                    "o limite no Android é de {} quadros por papel de parede",
                    Self::MAX_FRAMES
                ));
            }
            paths.push(path);
        }
        paths.sort_by_key(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        });
        if paths.is_empty() {
            return Err(
                "a pasta precisa conter imagens PNG/JPEG/WebP ou quadros .rgba 400×480".to_string(),
            );
        }
        let expected_bytes = library::WIDTH * library::HEIGHT * 4;
        let mut frames = Vec::with_capacity(paths.len());
        for path in paths {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("carregamento de papel de parede cancelado".to_string());
            }
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            let frame = if extension.eq_ignore_ascii_case("rgba") {
                let metadata = fs::metadata(&path).map_err(|error| {
                    format!("não foi possível inspecionar {}: {error}", path.display())
                })?;
                if metadata.len() != expected_bytes as u64 {
                    return Err(format!(
                        "{} tem {} bytes; um quadro RGBA 400×480 precisa ter {}",
                        path.display(),
                        metadata.len(),
                        expected_bytes
                    ));
                }
                fs::read(&path)
                    .map_err(|error| format!("não foi possível ler {}: {error}", path.display()))?
            } else {
                wallpaper::load_image_frame(&path)?
            };
            if frame.len() != expected_bytes {
                return Err(format!(
                    "{} decodificou {} bytes; um quadro RGBA 400×480 precisa ter {}",
                    path.display(),
                    frame.len(),
                    expected_bytes
                ));
            }
            frames.push(frame);
        }
        Ok(Self { frames, fps })
    }

    fn frame_at(&self, host_frame: u64) -> Option<&[u8]> {
        if self.frames.is_empty() {
            return None;
        }
        let source_frame = host_frame.saturating_mul(u64::from(self.fps)) / 60;
        let index = (source_frame % self.frames.len() as u64) as usize;
        self.frames.get(index).map(Vec::as_slice)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderPickerHit {
    Parent,
    Shortcut(FolderPickerShortcut),
    Directory(usize),
    UseCurrent,
    Cancel,
}

#[derive(Clone, Copy)]
struct FolderPickerRect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl FolderPickerRect {
    fn contains(self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 {
            return false;
        }
        let (x, y) = (x as usize, y as usize);
        x >= self.x
            && x < self.x.saturating_add(self.width)
            && y >= self.y
            && y < self.y.saturating_add(self.height)
    }
}

#[derive(Clone, Copy)]
struct FolderPickerLayout {
    panel: FolderPickerRect,
    parent: FolderPickerRect,
    shortcut_root: FolderPickerRect,
    shortcut_downloads: FolderPickerRect,
    shortcut_primary: FolderPickerRect,
    use_current: FolderPickerRect,
    cancel: FolderPickerRect,
    list_top: usize,
    row_height: usize,
    row_gap: usize,
    visible_rows: usize,
    scale: usize,
    title_scale: usize,
    title_y: usize,
    title_band: usize,
    path_y: usize,
    hint_y: usize,
    hint_height: usize,
    /// Wide surfaces use a two-column console layout: locations on the left,
    /// the current path and folder list on the right, actions on the title row.
    landscape: bool,
    list_x: usize,
    list_width: usize,
    /// Location bar (landscape only; stacked layouts reuse `parent`'s row).
    path_x: usize,
    path_width: usize,
}

fn folder_picker_layout(width: u32, height: u32) -> Option<FolderPickerLayout> {
    if width as f32 >= height as f32 * 1.25 {
        if let Some(layout) = folder_picker_landscape_layout(width, height) {
            return Some(layout);
        }
    }
    folder_picker_stacked_layout(width, height)
}

fn folder_picker_landscape_layout(width: u32, height: u32) -> Option<FolderPickerLayout> {
    if width < 480 || height < 300 || width > 4096 || height > 4096 {
        return None;
    }
    let (width, height) = (width as usize, height as usize);
    let scale = (height / 300).clamp(1, 4);
    let margin = 10 * scale;
    let panel = FolderPickerRect {
        x: margin,
        y: margin,
        width: width.saturating_sub(margin * 2),
        height: height.saturating_sub(margin * 2),
    };
    let inset = 16 * scale;
    let control = 44 * scale;
    let title_band = 52 * scale;
    let title_y = panel.y + 4 * scale;
    let content_top = panel.y + title_band + 8 * scale;
    // Left column: locations as stacked cards, "Up" last.
    let column_width = (panel.width * 28 / 100).clamp(150 * scale, 260 * scale);
    let left_x = panel.x + inset;
    let gap = 6 * scale;
    let card = |index: usize| FolderPickerRect {
        x: left_x,
        y: content_top + index * (control + gap),
        width: column_width,
        height: control,
    };
    let (shortcut_root, shortcut_downloads, shortcut_primary, parent) =
        (card(0), card(1), card(2), card(3));
    // Actions live on the title row, right-aligned.
    let action_height = 40 * scale;
    let action_y = panel.y + (title_band + 4 * scale).saturating_sub(action_height) / 2;
    let cancel_width = 112 * scale;
    let use_width = 188 * scale;
    let cancel = FolderPickerRect {
        x: panel.x + panel.width - inset - cancel_width,
        y: action_y,
        width: cancel_width,
        height: action_height,
    };
    let use_current = FolderPickerRect {
        x: cancel.x - 10 * scale - use_width,
        y: action_y,
        width: use_width,
        height: action_height,
    };
    // Right column: location bar, then the folder list down to the hint line.
    let list_x = left_x + column_width + 14 * scale;
    let list_width = (panel.x + panel.width).saturating_sub(inset + list_x);
    let path_y = content_top;
    let path_height = 36 * scale;
    let list_top = path_y + path_height + 8 * scale;
    let hint_height = 16 * scale;
    let hint_y = panel.y + panel.height - 8 * scale - hint_height;
    let row_height = 40 * scale;
    let row_gap = 4 * scale;
    let visible_rows =
        ((hint_y.saturating_sub(8 * scale + list_top) + row_gap) / (row_height + row_gap)).max(1);
    Some(FolderPickerLayout {
        panel,
        parent,
        shortcut_root,
        shortcut_downloads,
        shortcut_primary,
        use_current,
        cancel,
        list_top,
        row_height,
        row_gap,
        visible_rows,
        scale,
        title_scale: 3 * scale,
        title_y,
        title_band,
        path_y,
        hint_y,
        hint_height,
        landscape: true,
        list_x,
        list_width,
        path_x: list_x,
        path_width: list_width,
    })
}

fn folder_picker_stacked_layout(width: u32, height: u32) -> Option<FolderPickerLayout> {
    if width < 220 || height < 150 || width > 4096 || height > 4096 {
        return None;
    }
    let (width, height) = (width as usize, height as usize);
    let scale = (width.min(height) / 360).clamp(1, 4);
    let margin = 8 * scale;
    let panel_width = (900 * scale).min(width.saturating_sub(margin * 2));
    let panel_height = (640 * scale).min(height.saturating_sub(margin * 2));
    if panel_width < 190 * scale || panel_height < 285 * scale {
        return None;
    }
    let panel = FolderPickerRect {
        x: (width - panel_width) / 2,
        y: (height - panel_height) / 2,
        width: panel_width,
        height: panel_height,
    };
    // Stack from the top and anchor the footer to the bottom edge; the list
    // takes whatever is left. This keeps every control inside the panel on
    // short landscape phones as well as tall portrait screens.
    let inset = 14 * scale;
    let control_height = 48 * scale;
    let compact = panel.height < 420 * scale;
    let title_scale = if compact { 2 * scale } else { 3 * scale };
    let title_y = panel.y + 8 * scale;
    let title_band = if compact { 28 * scale } else { 36 * scale };
    let path_y = title_y + title_band + 2 * scale;
    let parent = FolderPickerRect {
        x: panel.x + panel.width.saturating_sub(inset + 96 * scale),
        y: path_y,
        width: 96 * scale,
        height: control_height,
    };
    let shortcut_side = inset;
    let shortcut_gap = 8 * scale;
    let shortcut_width = panel
        .width
        .saturating_sub(shortcut_side * 2 + shortcut_gap * 2)
        / 3;
    let shortcut_y = path_y + control_height + 6 * scale;
    let shortcut_root = FolderPickerRect {
        x: panel.x + shortcut_side,
        y: shortcut_y,
        width: shortcut_width,
        height: control_height,
    };
    let shortcut_downloads = FolderPickerRect {
        x: shortcut_root.x + shortcut_width + shortcut_gap,
        ..shortcut_root
    };
    let shortcut_primary = FolderPickerRect {
        x: shortcut_downloads.x + shortcut_width + shortcut_gap,
        ..shortcut_root
    };
    let list_top = shortcut_y + control_height + 8 * scale;
    let button_y = panel.y + panel.height.saturating_sub(inset / 2 + control_height);
    let hint_height = 16 * scale;
    let hint_y = button_y.saturating_sub(8 * scale + hint_height);
    let footer_top = hint_y;
    // Rows stay tall enough for reliable touch selection.
    let row_height = 48 * scale;
    let row_gap = 4 * scale;
    let visible_rows =
        ((footer_top.saturating_sub(list_top) + row_gap) / (row_height + row_gap)).max(1);
    let side = inset;
    let gap = 12 * scale;
    let button_width = panel.width.saturating_sub(side * 2 + gap) / 2;
    let use_current = FolderPickerRect {
        x: panel.x + side,
        y: button_y,
        width: button_width,
        height: control_height,
    };
    let cancel = FolderPickerRect {
        x: use_current.x + button_width + gap,
        ..use_current
    };
    Some(FolderPickerLayout {
        panel,
        parent,
        shortcut_root,
        shortcut_downloads,
        shortcut_primary,
        use_current,
        cancel,
        list_top,
        row_height,
        row_gap,
        visible_rows,
        scale,
        title_scale,
        title_y,
        title_band,
        path_y,
        hint_y,
        hint_height,
        landscape: false,
        list_x: panel.x + 16 * scale,
        list_width: panel.width.saturating_sub(32 * scale),
        path_x: panel.x + 18 * scale,
        path_width: panel.width.saturating_sub(36 * scale),
    })
}

fn folder_picker_visible_rows(width: u32, height: u32) -> usize {
    folder_picker_layout(width, height).map_or(1, |layout| layout.visible_rows)
}

fn folder_picker_hit_test(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    picker: &FolderPickerState,
) -> Option<FolderPickerHit> {
    let layout = folder_picker_layout(width, height)?;
    for (rect, shortcut) in [
        (layout.shortcut_root, FolderPickerShortcut::Root),
        (layout.shortcut_downloads, FolderPickerShortcut::Downloads),
        (layout.shortcut_primary, FolderPickerShortcut::Primary),
    ] {
        if rect.contains(x, y) {
            return Some(FolderPickerHit::Shortcut(shortcut));
        }
    }
    if layout.parent.contains(x, y) && picker.can_go_parent() {
        return Some(FolderPickerHit::Parent);
    }
    if layout.use_current.contains(x, y) {
        return Some(FolderPickerHit::UseCurrent);
    }
    if layout.cancel.contains(x, y) {
        return Some(FolderPickerHit::Cancel);
    }
    for visible in 0..layout.visible_rows {
        let index = picker.first_visible() + visible;
        if index >= picker.directories().len() {
            break;
        }
        let row = FolderPickerRect {
            x: layout.list_x,
            y: layout.list_top + visible * (layout.row_height + layout.row_gap),
            width: layout.list_width,
            height: layout.row_height,
        };
        if row.contains(x, y) {
            return Some(FolderPickerHit::Directory(index));
        }
    }
    None
}

fn folder_picker_blend(
    frame: &mut [u8],
    width: usize,
    height: usize,
    rect: FolderPickerRect,
    color: [u8; 3],
    alpha: u8,
) {
    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);
    if left >= right || top >= bottom {
        return;
    }
    let alpha = u32::from(alpha);
    let inverse = 255 - alpha;
    for y in top..bottom {
        for x in left..right {
            let offset = (y * width + x) * 4;
            for (channel, source) in color.iter().copied().enumerate() {
                let destination = u32::from(frame[offset + channel]);
                frame[offset + channel] =
                    ((u32::from(source) * alpha + destination * inverse + 127) / 255) as u8;
            }
            frame[offset + 3] = 255;
        }
    }
}

/// Launcher palette resolved through the active theme and accent.
#[derive(Clone, Copy)]
struct FolderPickerPalette {
    panel: u32,
    card: u32,
    selected: u32,
    button: u32,
    border: u32,
    accent: u32,
    /// Touch hides controller-button hints and explains gestures instead.
    touch: bool,
}

fn folder_picker_display_case(text: &str) -> String {
    font::display_case(text)
}

/// Largest font size from `base` down to `base * 0.75` whose text fits.
fn folder_picker_font_size(text: &str, weight: Weight, max_width: f32, base: f32) -> f32 {
    let mut size = base;
    while size > base * 0.75 && Canvas::measure(size, weight, text) > max_width {
        size -= 0.5;
    }
    size
}

#[allow(clippy::too_many_arguments)]
fn folder_picker_text_in(
    canvas: &mut Canvas,
    rect: FolderPickerRect,
    x: f32,
    max_width: f32,
    base: f32,
    weight: Weight,
    color: u32,
    text: &str,
    tail: bool,
) {
    let size = folder_picker_font_size(text, weight, max_width, base);
    let raster_weight = match weight {
        Weight::Bold => text::Weight::Bold,
        Weight::Medium | Weight::Semibold => text::Weight::Semibold,
        Weight::Light | Weight::Regular => text::Weight::Regular,
    };
    let shown = if tail {
        console_ui::tail_ellipsize(text, size, weight, max_width)
    } else {
        text::ellipsize(
            text,
            size * canvas.scale,
            raster_weight,
            max_width * canvas.scale,
        )
    };
    let cap_height =
        text::line_metrics(size * canvas.scale, raster_weight).cap_height / canvas.scale;
    let top = rect.y as f32 / canvas.scale + (rect.height as f32 / canvas.scale - cap_height) / 2.0;
    canvas.text(x, top, size, weight, color, 1.0, &shown);
}

fn folder_picker_pill(
    canvas: &mut Canvas,
    rect: FolderPickerRect,
    palette: FolderPickerPalette,
    label: &str,
    emphasized: bool,
    fill_alpha: f32,
) {
    let s = canvas.scale;
    let (x, y, w, h) = (
        rect.x as f32 / s,
        rect.y as f32 / s,
        rect.width as f32 / s,
        rect.height as f32 / s,
    );
    canvas.rect(
        x,
        y,
        w,
        h,
        h / 2.0,
        if emphasized {
            palette.selected
        } else {
            palette.button
        },
        fill_alpha,
    );
    canvas.ring(
        x,
        y,
        w,
        h,
        h / 2.0,
        if emphasized { 1.6 } else { 1.0 },
        if emphasized {
            palette.accent
        } else {
            palette.border
        },
        if emphasized { 1.0 } else { 0.8 },
    );
    let size = folder_picker_font_size(label, Weight::Semibold, w - 24.0, 15.0);
    let text_w = Canvas::measure(size, Weight::Semibold, label);
    let probe = FolderPickerRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    };
    folder_picker_text_in(
        canvas,
        probe,
        x + (w - text_w) / 2.0,
        w - 24.0,
        size,
        Weight::Semibold,
        brand::TEXT,
        label,
        false,
    );
}

fn render_folder_picker_overlay(
    frame: &mut [u8],
    width: u32,
    height: u32,
    picker: &FolderPickerState,
    purpose: FolderPickerPurpose,
    language: &str,
    palette: FolderPickerPalette,
) -> bool {
    let Some(layout) = folder_picker_layout(width, height) else {
        return false;
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(frame.len()) {
        return false;
    }
    let (w, h) = (width as usize, height as usize);
    folder_picker_blend(
        frame,
        w,
        h,
        FolderPickerRect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        },
        brand::rgb(brand::SURFACE_BASE),
        190,
    );

    let english = language == "en";
    let spanish = language == "es";
    let (title, footer, action_label) = match (purpose, english, spanish) {
        (FolderPickerPurpose::Library, true, _) => (
            "Add folder",
            "D-pad move  ·  A open  ·  Start use  ·  B back",
            "Use this folder",
        ),
        (FolderPickerPurpose::Library, false, true) => (
            "Importar carpeta",
            "D-pad mover  ·  A abrir  ·  Start usar  ·  B volver",
            "Usar esta carpeta",
        ),
        (FolderPickerPurpose::Library, false, false) => (
            "Importar pasta",
            "D-pad navegar  ·  A abrir  ·  Start usar  ·  B voltar",
            "Usar esta pasta",
        ),
        (FolderPickerPurpose::Wallpaper, true, _) => (
            "Wallpaper",
            "D-pad move  ·  A open  ·  Start apply  ·  B back",
            "Apply wallpaper",
        ),
        (FolderPickerPurpose::Wallpaper, false, true) => (
            "Fondo de pantalla",
            "D-pad mover  ·  A abrir  ·  Start aplicar  ·  B volver",
            "Aplicar fondo",
        ),
        (FolderPickerPurpose::Wallpaper, false, false) => (
            "Papel de parede",
            "D-pad navegar  ·  A abrir  ·  Start aplicar  ·  B voltar",
            "Aplicar papel de parede",
        ),
    };
    let footer = if palette.touch {
        if english {
            "Tap a folder to open it  ·  Drag to scroll"
        } else if spanish {
            "Toque una carpeta para abrirla  ·  Arrastre para desplazar"
        } else {
            "Toque numa pasta para abrir  ·  Arraste para rolar"
        }
    } else {
        footer
    };
    let (local_label, parent_label, cancel_label) = if english {
        ("Location", "Up", "Cancel")
    } else if spanish {
        ("Ruta", "Subir", "Cancelar")
    } else {
        ("Local", "Subir", "Cancelar")
    };
    let (shortcuts, badge_letters) = if english {
        (
            [
                "Root",
                "Downloads",
                if purpose == FolderPickerPurpose::Library {
                    "Games"
                } else {
                    "Pictures"
                },
            ],
            ["X", "R", "Y"],
        )
    } else if spanish {
        (
            [
                "Raíz",
                "Descargas",
                if purpose == FolderPickerPurpose::Library {
                    "Juegos"
                } else {
                    "Imágenes"
                },
            ],
            ["X", "R", "Y"],
        )
    } else {
        (
            [
                "Raiz",
                "Baixados",
                if purpose == FolderPickerPurpose::Library {
                    "Jogos"
                } else {
                    "Imagens"
                },
            ],
            ["X", "R", "Y"],
        )
    };
    let empty_label = if english {
        "No subfolders in this location"
    } else if spanish {
        "No hay subcarpetas en esta ubicación"
    } else {
        "Nenhuma subpasta neste local"
    };
    let loading_label = if english {
        "Reading subfolders…"
    } else if spanish {
        "Leyendo subcarpetas…"
    } else {
        "Lendo subpastas…"
    };

    let scale = layout.scale as f32;
    let mut canvas = Canvas::new(frame, w, h, scale);
    canvas.accent = palette.accent;
    let logical = |value: usize| value as f32 / scale;
    let panel = layout.panel;
    canvas.shadow(
        logical(panel.x),
        logical(panel.y),
        logical(panel.width),
        logical(panel.height),
        18.0,
        24.0,
        8.0,
        0.55,
    );
    canvas.rect(
        logical(panel.x),
        logical(panel.y),
        logical(panel.width),
        logical(panel.height),
        18.0,
        palette.panel,
        0.97,
    );
    canvas.ring(
        logical(panel.x),
        logical(panel.y),
        logical(panel.width),
        logical(panel.height),
        18.0,
        1.0,
        palette.border,
        0.6,
    );

    let content_x = logical(panel.x) + 18.0;
    let content_width = logical(panel.width) - 36.0;
    let title_rect = FolderPickerRect {
        x: panel.x,
        y: layout.title_y,
        width: panel.width,
        height: layout.title_band,
    };
    // Title row: accent folder chip, then the heading.
    let chip = if layout.title_band as f32 / scale < 32.0 {
        22.0
    } else {
        26.0
    };
    let chip_cy = logical(layout.title_y + layout.title_band / 2);
    canvas.circle(
        content_x + chip / 2.0,
        chip_cy,
        chip / 2.0,
        palette.accent,
        1.0,
    );
    console_ui::draw_icon(
        &mut canvas,
        console_ui::Icon::Folder,
        content_x + chip / 2.0,
        chip_cy,
        chip * 0.6,
        brand::TEXT,
        1.0,
    );
    folder_picker_text_in(
        &mut canvas,
        title_rect,
        content_x + chip + 10.0,
        if layout.landscape {
            logical(layout.use_current.x) - (content_x + chip + 10.0) - 12.0
        } else {
            content_width - chip - 10.0
        },
        if layout.title_scale > 2 * layout.scale {
            22.0
        } else {
            19.0
        },
        Weight::Bold,
        brand::TEXT,
        title,
        false,
    );

    // Location row.
    let path = format!("{local_label}  {}", picker.current_path().display());
    if layout.landscape {
        // Location bar spanning the list column, with the folder glyph.
        let (bx, by, bw, bh) = (
            logical(layout.path_x),
            logical(layout.path_y),
            logical(layout.path_width),
            36.0,
        );
        canvas.rect(bx, by, bw, bh, 12.0, palette.card, 0.7);
        canvas.ring(bx, by, bw, bh, 12.0, 1.0, palette.border, 0.55);
        console_ui::draw_icon(
            &mut canvas,
            console_ui::Icon::Folder,
            bx + 20.0,
            by + bh / 2.0,
            17.0,
            palette.accent,
            1.0,
        );
        let bar = FolderPickerRect {
            x: layout.path_x,
            y: layout.path_y,
            width: layout.path_width,
            height: (bh * scale) as usize,
        };
        folder_picker_text_in(
            &mut canvas,
            bar,
            bx + 38.0,
            bw - 52.0,
            14.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            &path,
            true,
        );
        // "Up" is the fourth location card; dimmed at the storage root.
        let up_alpha = if picker.can_go_parent() { 0.92 } else { 0.4 };
        let (ux, uy, uw, uh) = (
            logical(layout.parent.x),
            logical(layout.parent.y),
            logical(layout.parent.width),
            logical(layout.parent.height),
        );
        canvas.rect(ux, uy, uw, uh, 14.0, palette.card, up_alpha);
        canvas.ring(ux, uy, uw, uh, 14.0, 1.0, palette.border, 0.7 * up_alpha);
        console_ui::draw_icon(
            &mut canvas,
            console_ui::Icon::Up,
            ux + 24.0,
            uy + uh / 2.0,
            18.0,
            brand::TEXT,
            up_alpha,
        );
        folder_picker_text_in(
            &mut canvas,
            layout.parent,
            ux + 46.0,
            uw - 56.0,
            15.0,
            Weight::Semibold,
            brand::TEXT,
            parent_label,
            false,
        );
    } else {
        let path_rect = layout.parent;
        let path_width = if picker.can_go_parent() {
            logical(layout.parent.x) - content_x - 8.0
        } else {
            content_width
        };
        folder_picker_text_in(
            &mut canvas,
            path_rect,
            content_x,
            path_width,
            14.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            &path,
            true,
        );
        if picker.can_go_parent() {
            folder_picker_pill(
                &mut canvas,
                layout.parent,
                palette,
                parent_label,
                false,
                0.9,
            );
        }
    }

    // Shortcut chips with a key badge.
    for ((rect, label), letter) in [
        layout.shortcut_root,
        layout.shortcut_downloads,
        layout.shortcut_primary,
    ]
    .into_iter()
    .zip(shortcuts)
    .zip(badge_letters)
    {
        let (x, y, bw, bh) = (
            logical(rect.x),
            logical(rect.y),
            logical(rect.width),
            logical(rect.height),
        );
        canvas.rect(x, y, bw, bh, 14.0, palette.card, 0.92);
        canvas.ring(x, y, bw, bh, 14.0, 1.0, palette.border, 0.7);
        let mut text_x = x + 14.0;
        if palette.touch {
            // Controller key badges mean nothing on a touch screen.
        } else {
            let badge_r = 10.0;
            let badge_cx = x + 12.0 + badge_r;
            canvas.circle(badge_cx, y + bh / 2.0, badge_r, palette.selected, 1.0);
            let badge_size = 12.0;
            let badge_w = Canvas::measure(badge_size, Weight::Bold, letter);
            folder_picker_text_in(
                &mut canvas,
                rect,
                badge_cx - badge_w / 2.0,
                badge_r * 2.0,
                badge_size,
                Weight::Bold,
                brand::TEXT,
                letter,
                false,
            );
            text_x = badge_cx + badge_r + 8.0;
        }
        folder_picker_text_in(
            &mut canvas,
            rect,
            text_x,
            x + bw - text_x - 10.0,
            15.0,
            Weight::Semibold,
            brand::TEXT,
            label,
            false,
        );
    }

    // Directory rows.
    for visible in 0..layout.visible_rows {
        let index = picker.first_visible() + visible;
        let Some(directory) = picker.directories().get(index) else {
            break;
        };
        let row = FolderPickerRect {
            x: layout.list_x,
            y: layout.list_top + visible * (layout.row_height + layout.row_gap),
            width: layout.list_width,
            height: layout.row_height,
        };
        // Touch has no cursor: only controller/keyboard show the focus ring.
        let selected = index == picker.selected && !palette.touch;
        let (x, y, rw, rh) = (
            logical(row.x),
            logical(row.y),
            logical(row.width),
            logical(row.height),
        );
        canvas.rect(
            x,
            y,
            rw,
            rh,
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
                y - 1.0,
                rw + 2.0,
                rh + 2.0,
                15.0,
                2.2,
                palette.accent,
                1.0,
            );
        } else {
            canvas.ring(x, y, rw, rh, 14.0, 1.0, palette.border, 0.45);
        }
        console_ui::draw_icon(
            &mut canvas,
            console_ui::Icon::Folder,
            x + 24.0,
            y + rh / 2.0,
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
        folder_picker_text_in(
            &mut canvas,
            row,
            x + 44.0,
            rw - 60.0,
            16.0,
            Weight::Semibold,
            brand::TEXT,
            &name,
            false,
        );
        let (chevron_x, chevron_y) = (x + rw - 20.0, y + rh / 2.0);
        canvas.polyline(
            &[
                (chevron_x - 3.0, chevron_y - 6.0),
                (chevron_x + 3.0, chevron_y),
                (chevron_x - 3.0, chevron_y + 6.0),
            ],
            2.0,
            brand::TEXT_SUBTLE,
            1.0,
        );
    }

    let total_rows = picker.directories().len();
    if total_rows > layout.visible_rows {
        let track_y = logical(layout.list_top);
        let track_h = logical(
            layout.visible_rows * layout.row_height
                + layout.visible_rows.saturating_sub(1) * layout.row_gap,
        );
        let thumb_h = (track_h * layout.visible_rows as f32 / total_rows as f32).max(24.0);
        let max_first = (total_rows - layout.visible_rows) as f32;
        let thumb_y = track_y
            + (track_h - thumb_h) * (picker.first_visible() as f32 / max_first).clamp(0.0, 1.0);
        let track_x = logical(layout.list_x + layout.list_width) - 4.0;
        canvas.rect(track_x, track_y, 3.0, track_h, 1.5, brand::TEXT, 0.08);
        canvas.rect(track_x, thumb_y, 3.0, thumb_h, 1.5, brand::TEXT, 0.4);
    }

    if picker.directories().is_empty() {
        let rect = FolderPickerRect {
            x: layout.list_x,
            y: layout.list_top,
            width: layout.list_width,
            height: layout.row_height,
        };
        folder_picker_text_in(
            &mut canvas,
            rect,
            logical(layout.list_x) + 8.0,
            logical(layout.list_width) - 16.0,
            15.0,
            Weight::Regular,
            brand::TEXT_MUTED,
            if picker.is_scanning() {
                loading_label
            } else {
                empty_label
            },
            false,
        );
    }

    let notice = picker.notice().map(folder_picker_display_case);
    let hint_rect = FolderPickerRect {
        x: panel.x,
        y: layout.hint_y,
        width: panel.width,
        height: layout.hint_height,
    };
    folder_picker_text_in(
        &mut canvas,
        hint_rect,
        content_x,
        content_width,
        13.0,
        Weight::Regular,
        if notice.is_some() {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT_SUBTLE
        },
        notice.as_deref().unwrap_or(footer),
        false,
    );
    folder_picker_pill(
        &mut canvas,
        layout.use_current,
        palette,
        action_label,
        true,
        0.95,
    );
    folder_picker_pill(
        &mut canvas,
        layout.cancel,
        palette,
        cancel_label,
        false,
        0.9,
    );
    true
}

/// Persisted answers for the storage prompt (`key=1` lines).
const STORAGE_ACCESS_FILE: &str = "android_storage_access_v1.txt";
/// Turbo speeds offered by the in-game menu, cycled in order (0 = off).
const TURBO_STEPS: [u16; 4] = [0, 200, 300, 400];
/// Time a tick may spend on extra turbo frames before presenting.
const TURBO_FRAME_BUDGET: std::time::Duration = std::time::Duration::from_millis(12);
const STORAGE_PROMPT_DISMISSED_KEY: &str = "prompt_dismissed";
const SHARED_GAMES_FOLDER_ADDED_KEY: &str = "shared_folder_added";

fn app_log_info(message: &str) {
    #[cfg(any(target_os = "android", aceris_typecheck_native))]
    crate::native_activity::android_log_info(message);
    #[cfg(not(any(target_os = "android", aceris_typecheck_native)))]
    eprintln!("[Aceris] {message}");
}

/// One active touch pointer in surface pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    pub id: i32,
    pub x: f32,
    pub y: f32,
}

/// The whole application state machine.
pub struct App {
    /// Folder scanned for games; save data lives in `<games_dir>/saves/<game file name>`.
    games_dir: PathBuf,
    screen: Screen,
    library: Library,
    /// Completed scans are applied on the UI thread; disk traversal and game
    /// metadata reads are performed by the dedicated worker.
    library_scan_receiver: Option<Receiver<(u64, LibraryScanResult)>>,
    library_scan_generation: u64,
    library_scan_pending: bool,
    folder_picker: Option<FolderPickerState>,
    folder_picker_scan_receiver: Option<Receiver<(u64, io::Result<FolderPickerScanResult>)>>,
    folder_picker_scan_cancel: Option<Arc<AtomicBool>>,
    folder_picker_scan_generation: u64,
    folder_picker_tap: Option<(i32, i32)>,
    folder_picker_purpose: FolderPickerPurpose,
    wallpaper: Option<AndroidWallpaper>,
    wallpaper_load_receiver: Option<Receiver<Result<AndroidWallpaper, String>>>,
    wallpaper_picker_load_receiver:
        Option<Receiver<(u64, PathBuf, Result<AndroidWallpaper, String>)>>,
    wallpaper_picker_load_cancel: Option<Arc<AtomicBool>>,
    wallpaper_picker_load_generation: u64,
    wallpaper_frame: u64,
    system: Option<System>,
    /// Template cloned into each Android game System when experimental PICA compute is enabled.
    #[cfg(target_os = "android")]
    pica_vertex_compute_template: Option<PicaVertexComputeExecutor>,
    current_game_path: Option<PathBuf>,
    active_image_identity: Option<LoadedImageIdentity>,
    quick_menu_selected: usize,
    core_option_selected: usize,
    core_option_first_visible: usize,
    confirmation_selected: usize,
    controls_editor: bool,
    gamepad_mapping_editor: bool,
    gamepad_axis_editor: bool,
    gamepad_mapping_capture: bool,
    gamepad_mapping_selected: usize,
    gamepad_mapping_game_scope: bool,
    diagnostics_visible: bool,
    performance_summary: Option<String>,
    audio_summary: Option<String>,
    fps_counter_value: u32,
    fps_frame_time_ms_tenths: Option<u32>,
    quick_menu_notice: Option<&'static str>,
    control_drag: Option<(i32, u32)>,
    control_resize: Option<(i32, i32, u32, f32, u8, u32)>,
    layout_preferences: ScreenLayoutPreferences,
    menu_tap: Option<(i32, i32)>,
    menu_button_pointer: Option<i32>,
    width: u32,
    height: u32,
    pointers: BTreeMap<i32, (f32, f32)>,
    /// Buttons held through keyboard keys and the virtual touchscreen overlay.
    key_mask: u32,
    /// Digital physical gamepad controls currently held.
    gamepad_button_mask: u16,
    /// Physical controls already mapped independently by the Android host.
    profiled_gamepad_button_mask: u32,
    /// L2/R2 state derived from Android's analog trigger axes.
    gamepad_trigger_axis_mask: u16,
    /// Last analog direction used for edge-triggered Home navigation.
    /// Held launcher direction from a physical stick.
    nav_stick: u8,
    /// Held launcher buttons from D-pad/confirm/cancel key events.
    nav_keys: u8,
    launcher_nav: LauncherNavigator,
    /// Next repeat deadline for held folder-picker analog navigation.
    /// Effective global/per-title physical gamepad mapping.
    gamepad_mapping: GamepadMapping,
    /// Effective global/per-title analog-stick settings.
    gamepad_axis_settings: GamepadAxisSettings,
    /// Library tap that was pressed and awaits release (taps act on release).
    library_tap: Option<(i32, i32)>,
    /// Becomes true once a library touch crosses drag slop, even if it returns.
    library_touch_moved: bool,
    /// Becomes true once a folder-picker touch crosses drag slop.
    folder_picker_touch_moved: bool,
    /// Interleaved stereo samples (32728 Hz) mixed since the last [`App::take_audio`].
    audio: Vec<i16>,
    /// Reused half-resolution intro frame to avoid one allocation per animation tick.
    intro_buffer: Vec<u8>,
    /// When the first opening frame was drawn; keeps the animation in real time.
    intro_started: Option<Instant>,
    /// Shared-storage permission state reported by the host.
    storage_access: StorageAccess,
    /// Root of shared storage (`/storage/emulated/0` on most phones).
    storage_root: Option<PathBuf>,
    /// Set when the user chose "Permitir"; the host opens the system screen.
    storage_request_pending: bool,
    /// The user answered "Depois"; the prompt is not shown automatically.
    storage_prompt_dismissed: bool,
    /// Open the folder entry once access is granted (the user asked to import).
    storage_then_add_folder: bool,
    storage_then_set_wallpaper: bool,
    storage_prompt_selected: usize,
    /// Fast-forward speed in percent; 0 means off. Reset on every launch.
    turbo_percent: u16,
    /// Emits one diagnostic pair around the first ARM11 guest frame after launch.
    first_guest_frame_pending: bool,
    /// Chooses the per-frame instruction budget from measured host speed.
    governor: aceris_core::governor::PerformanceGovernor,
    /// Frames until the host temperature/battery hints are read again.
    host_hints_countdown: u32,
}

impl App {
    /// Creates the app with the library loaded synchronously. Tests and
    /// non-Android harnesses use this deterministic constructor.
    pub fn new(games_dir: &Path) -> Self {
        let settings_directory = games_dir.join(".aceris");
        let library = Library::from_scan_settings(&settings_directory, games_dir);
        Self::with_library(games_dir, library, false)
    }

    /// Creates the production Android app without scanning shared storage on
    /// the NativeActivity frame thread. Wallpaper decoding also runs off-thread.
    pub fn new_background(games_dir: &Path) -> Self {
        let settings_directory = games_dir.join(".aceris");
        let (library, scan_config) =
            Library::from_scan_settings_deferred(&settings_directory, games_dir);
        let mut app = Self::with_library(games_dir, library, true);
        app.request_library_scan_with(scan_config);
        app
    }

    /// Stores the optional Android GPU executor template and updates the active game.
    ///
    /// The template retains cheap wgpu device/queue handles so restarts can create a
    /// fresh executor and pipeline cache without depending on the old System.
    #[cfg(target_os = "android")]
    pub fn set_pica_vertex_compute_template(
        &mut self,
        template: Option<PicaVertexComputeExecutor>,
    ) {
        self.pica_vertex_compute_template = template;
        let executor = self.pica_vertex_compute_template.as_ref().map(|template| {
            Box::new(template.clone()) as Box<dyn aceris_core::gpu::PicaVertexShaderExecutor>
        });
        if let Some(system) = self.system.as_mut() {
            system.set_pica_vertex_shader_executor(executor);
        }
    }

    /// Installs a fresh executor for a newly created or restarted game System.
    #[cfg(target_os = "android")]
    fn install_pica_vertex_compute_template(&self, system: &mut System) {
        let executor = self.pica_vertex_compute_template.as_ref().map(|template| {
            Box::new(template.clone()) as Box<dyn aceris_core::gpu::PicaVertexShaderExecutor>
        });
        system.set_pica_vertex_shader_executor(executor);
    }

    fn with_library(
        games_dir: &Path,
        mut library: Library,
        load_wallpaper_in_background: bool,
    ) -> Self {
        let games_dir_owned = games_dir.to_path_buf();
        let settings_directory = games_dir.join(".aceris");
        let layout_preferences = ScreenLayoutPreferences::load(&settings_directory);
        library.set_touch_keyboard_enabled(true);
        library.set_custom_wallpaper_picker_available(true);
        let saved_wallpaper_directory = library.custom_wallpaper_directory().map(Path::to_path_buf);
        let wallpaper = if load_wallpaper_in_background {
            None
        } else {
            match saved_wallpaper_directory.as_deref() {
                Some(directory) => match AndroidWallpaper::load(directory, AndroidWallpaper::FPS) {
                    Ok(wallpaper) => Some(wallpaper),
                    Err(error) => {
                        library.set_status(format!(
                            "PAPEL DE PAREDE SALVO INDISPONÍVEL; USANDO O TEMA ATUAL: {error}"
                        ));
                        None
                    }
                },
                None => None,
            }
        };
        let gamepad_axis_settings =
            GamepadAxisSettings::load_for_context(&settings_directory, None, None);
        let mut app = Self {
            games_dir: games_dir_owned,
            screen: Screen::Intro { frame: 0 },
            library,
            library_scan_receiver: None,
            library_scan_generation: 0,
            library_scan_pending: false,
            folder_picker: None,
            folder_picker_scan_receiver: None,
            folder_picker_scan_cancel: None,
            folder_picker_scan_generation: 0,
            folder_picker_tap: None,
            folder_picker_purpose: FolderPickerPurpose::Library,
            wallpaper,
            wallpaper_load_receiver: None,
            wallpaper_picker_load_receiver: None,
            wallpaper_picker_load_cancel: None,
            wallpaper_picker_load_generation: 0,
            wallpaper_frame: 0,
            system: None,
            #[cfg(target_os = "android")]
            pica_vertex_compute_template: None,
            current_game_path: None,
            active_image_identity: None,
            quick_menu_selected: 0,
            core_option_selected: 0,
            core_option_first_visible: 0,
            confirmation_selected: 0,
            controls_editor: false,
            gamepad_mapping_editor: false,
            gamepad_axis_editor: false,
            gamepad_mapping_capture: false,
            gamepad_mapping_selected: 0,
            gamepad_mapping_game_scope: false,
            diagnostics_visible: false,
            performance_summary: None,
            audio_summary: None,
            fps_counter_value: 0,
            fps_frame_time_ms_tenths: None,
            quick_menu_notice: None,
            control_drag: None,
            control_resize: None,
            layout_preferences,
            menu_tap: None,
            menu_button_pointer: None,
            width: 0,
            height: 0,
            pointers: BTreeMap::new(),
            key_mask: 0,
            gamepad_button_mask: 0,
            profiled_gamepad_button_mask: 0,
            gamepad_trigger_axis_mask: 0,
            nav_stick: 0,
            nav_keys: 0,
            launcher_nav: LauncherNavigator::default(),
            gamepad_mapping: GamepadMapping::default(),
            gamepad_axis_settings,
            library_tap: None,
            library_touch_moved: false,
            folder_picker_touch_moved: false,
            audio: Vec::new(),
            intro_buffer: Vec::new(),
            intro_started: None,
            storage_access: StorageAccess::Unknown,
            storage_root: None,
            storage_request_pending: false,
            storage_prompt_dismissed: storage_flag(games_dir, STORAGE_PROMPT_DISMISSED_KEY),
            storage_then_add_folder: false,
            storage_then_set_wallpaper: false,
            storage_prompt_selected: 1,
            turbo_percent: 0,
            first_guest_frame_pending: false,
            governor: aceris_core::governor::PerformanceGovernor::new(),
            host_hints_countdown: 0,
        };
        if load_wallpaper_in_background {
            if let Some(directory) = saved_wallpaper_directory {
                app.request_saved_wallpaper_load(directory);
            }
        }
        app
    }

    /// Decodes the saved wallpaper away from the Android frame thread.
    fn request_saved_wallpaper_load(&mut self, directory: PathBuf) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawn = std::thread::Builder::new()
            .name("aceris-wallpaper-load".to_string())
            .spawn(move || {
                let result = AndroidWallpaper::load(&directory, AndroidWallpaper::FPS);
                let _ = sender.send(result);
            });

        match spawn {
            Ok(_) => self.wallpaper_load_receiver = Some(receiver),
            Err(error) => self.library.set_status(format!(
                "NÃO FOI POSSÍVEL INICIAR O CARREGAMENTO DO PAPEL DE PAREDE: {error}"
            )),
        }
    }

    fn poll_wallpaper_load(&mut self) {
        match self
            .wallpaper_load_receiver
            .as_ref()
            .map(Receiver::try_recv)
        {
            Some(Ok(Ok(wallpaper))) => {
                self.wallpaper_load_receiver = None;
                self.wallpaper = Some(wallpaper);
                self.wallpaper_frame = 0;
            }
            Some(Ok(Err(error))) => {
                self.wallpaper_load_receiver = None;
                self.library.set_status(format!(
                    "PAPEL DE PAREDE SALVO INDISPONÍVEL; USANDO O TEMA ATUAL: {error}"
                ));
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.wallpaper_load_receiver = None;
                self.library.set_status(
                    "O CARREGAMENTO DO PAPEL DE PAREDE FOI INTERROMPIDO; USANDO O TEMA ATUAL",
                );
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
    }

    fn cancel_folder_wallpaper_load(&mut self) {
        if let Some(cancellation) = self.wallpaper_picker_load_cancel.take() {
            cancellation.store(true, Ordering::Relaxed);
        }
        self.wallpaper_picker_load_receiver = None;
        self.wallpaper_picker_load_generation =
            self.wallpaper_picker_load_generation.wrapping_add(1);
    }

    fn request_folder_wallpaper_load(&mut self, directory: PathBuf) {
        if self.wallpaper_picker_load_receiver.is_some() {
            if let Some(picker) = self.folder_picker.as_mut() {
                picker.set_notice("AGUARDE O CARREGAMENTO ATUAL TERMINAR");
            }
            return;
        }

        self.wallpaper_picker_load_generation =
            self.wallpaper_picker_load_generation.wrapping_add(1);
        let generation = self.wallpaper_picker_load_generation;
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancellation);
        let worker_directory = directory.clone();
        let spawn = std::thread::Builder::new()
            .name("aceris-wallpaper-picker".to_string())
            .spawn(move || {
                let result = AndroidWallpaper::load_with_cancellation(
                    &worker_directory,
                    AndroidWallpaper::FPS,
                    Some(&worker_cancellation),
                );
                let _ = sender.send((generation, worker_directory, result));
            });

        match spawn {
            Ok(_) => {
                self.wallpaper_picker_load_cancel = Some(cancellation);
                self.wallpaper_picker_load_receiver = Some(receiver);
                if let Some(picker) = self.folder_picker.as_mut() {
                    picker.set_notice("CARREGANDO PAPEL DE PAREDE...");
                }
            }
            Err(error) => {
                self.wallpaper_picker_load_cancel = None;
                if let Some(picker) = self.folder_picker.as_mut() {
                    picker.set_notice(format!("NÃO FOI POSSÍVEL INICIAR O CARREGAMENTO: {error}"));
                }
            }
        }
    }

    fn poll_folder_wallpaper_load(&mut self) {
        match self
            .wallpaper_picker_load_receiver
            .as_ref()
            .map(Receiver::try_recv)
        {
            Some(Ok((generation, directory, result))) => {
                self.wallpaper_picker_load_receiver = None;
                self.wallpaper_picker_load_cancel = None;
                if generation != self.wallpaper_picker_load_generation
                    || !matches!(self.screen, Screen::FolderPicker)
                    || self.folder_picker_purpose != FolderPickerPurpose::Wallpaper
                {
                    return;
                }

                match result {
                    Ok(wallpaper) => {
                        match self.library.set_custom_wallpaper_directory(Some(directory)) {
                            Ok(()) => {
                                // A wallpaper chosen by the user supersedes any
                                // still-pending startup load of the previous one.
                                self.wallpaper_load_receiver = None;
                                self.wallpaper = Some(wallpaper);
                                self.wallpaper_frame = 0;
                                self.close_folder_browser();
                                self.library
                                    .set_status("PAPEL DE PAREDE PERSONALIZADO APLICADO");
                            }
                            Err(error) => {
                                if let Some(picker) = self.folder_picker.as_mut() {
                                    picker.set_notice(format!(
                                        "NÃO FOI POSSÍVEL SALVAR O PAPEL: {error}"
                                    ));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(picker) = self.folder_picker.as_mut() {
                            picker.set_notice(format!("PAPEL DE PAREDE INVÁLIDO: {error}"));
                        }
                    }
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.wallpaper_picker_load_receiver = None;
                self.wallpaper_picker_load_cancel = None;
                if matches!(self.screen, Screen::FolderPicker)
                    && self.folder_picker_purpose == FolderPickerPurpose::Wallpaper
                    && let Some(picker) = self.folder_picker.as_mut()
                {
                    picker.set_notice("O CARREGAMENTO FOI INTERROMPIDO. TENTE NOVAMENTE.");
                }
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
    }

    fn request_library_scan_with(&mut self, config: LibraryScanConfig) {
        if self.library_scan_receiver.is_some() {
            // The active scan may finish, but its result is stale when a newer
            // folder selection arrives. Start one replacement scan afterwards.
            self.library_scan_pending = true;
            self.library
                .set_status("AGUARDANDO A LEITURA ATUAL TERMINAR...");
            return;
        }

        self.library_scan_generation = self.library_scan_generation.wrapping_add(1);
        let generation = self.library_scan_generation;
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawn = std::thread::Builder::new()
            .name("aceris-library-scan".to_string())
            .spawn(move || {
                let result = Library::scan_library_config(&config);
                let _ = sender.send((generation, result));
            });

        match spawn {
            Ok(_) => {
                self.library_scan_receiver = Some(receiver);
                self.library
                    .set_status("LENDO A BIBLIOTECA EM SEGUNDO PLANO...");
            }
            Err(error) => {
                self.library.set_status(format!(
                    "NÃO FOI POSSÍVEL INICIAR A LEITURA DA BIBLIOTECA: {error}"
                ));
            }
        }
    }

    fn request_library_scan(&mut self) {
        self.request_library_scan_with(self.library.scan_config().clone());
    }

    fn poll_library_scan(&mut self) {
        let result = self.library_scan_receiver.as_ref().map(Receiver::try_recv);
        match result {
            Some(Ok((generation, scan))) => {
                self.library_scan_receiver = None;
                if self.library_scan_pending {
                    self.library_scan_pending = false;
                    self.request_library_scan();
                } else if generation == self.library_scan_generation {
                    self.library.apply_scan_result(scan);
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.library_scan_receiver = None;
                if self.library_scan_pending {
                    self.library_scan_pending = false;
                    self.request_library_scan();
                } else {
                    self.library
                        .set_status("A LEITURA DA BIBLIOTECA FOI INTERROMPIDA. TENTE ATUALIZAR.");
                }
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
    }

    /// Starts one directory listing on a worker and invalidates any older
    /// result. The render thread only swaps the completed vector into the UI.
    fn request_folder_picker_scan(&mut self, target: PathBuf) {
        self.cancel_folder_wallpaper_load();
        let Some(root) = self
            .folder_picker
            .as_ref()
            .map(|picker| picker.root.clone())
        else {
            return;
        };
        if let Some(previous) = self.folder_picker_scan_cancel.take() {
            previous.store(true, Ordering::Relaxed);
        }
        self.folder_picker_scan_generation = self.folder_picker_scan_generation.wrapping_add(1);
        let generation = self.folder_picker_scan_generation;
        if let Some(picker) = self.folder_picker.as_mut() {
            picker.begin_scan(target.clone());
        }

        let (sender, receiver) = mpsc::sync_channel(1);
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancellation);
        let spawn = std::thread::Builder::new()
            .name("aceris-folder-picker".to_string())
            .spawn(move || {
                let result =
                    scan_folder_picker_directory(&root, &target, Some(&worker_cancellation));
                let _ = sender.send((generation, result));
            });

        match spawn {
            Ok(_) => {
                self.folder_picker_scan_cancel = Some(cancellation);
                self.folder_picker_scan_receiver = Some(receiver);
            }
            Err(error) => {
                self.folder_picker_scan_cancel = None;
                self.folder_picker_scan_receiver = None;
                if let Some(picker) = self.folder_picker.as_mut() {
                    picker.set_notice(format!("NÃO FOI POSSÍVEL LER A PASTA: {error}"));
                }
            }
        }
    }

    fn poll_folder_picker_scan(&mut self) {
        let result = self
            .folder_picker_scan_receiver
            .as_ref()
            .map(Receiver::try_recv);
        match result {
            Some(Ok((generation, scan))) => {
                self.folder_picker_scan_receiver = None;
                self.folder_picker_scan_cancel = None;
                if generation != self.folder_picker_scan_generation
                    || !matches!(self.screen, Screen::FolderPicker)
                {
                    return;
                }
                if let Some(picker) = self.folder_picker.as_mut() {
                    match scan {
                        Ok(scan) => picker.apply_scan(scan),
                        Err(error) => {
                            picker.set_notice(format!("NÃO FOI POSSÍVEL LER A PASTA: {error}"));
                        }
                    }
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.folder_picker_scan_receiver = None;
                self.folder_picker_scan_cancel = None;
                if matches!(self.screen, Screen::FolderPicker)
                    && let Some(picker) = self.folder_picker.as_mut()
                {
                    picker.set_notice("A LEITURA DA PASTA FOI INTERROMPIDA. TENTE NOVAMENTE.");
                }
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
    }

    /// Updates the system-level indicator for external media playback.
    ///
    /// The Android native activity calls this when media-session state changes.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn set_external_media_playing(&mut self, playing: bool) {
        self.library.set_external_media_playing(playing);
    }

    /// Updates the Android host capability shown in the media settings.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn set_external_media_detection_available(&mut self, available: bool) {
        self.library
            .set_external_media_detection_available(available);
    }

    /// Updates the latest host-side timing summary displayed by the optional diagnostics overlay.
    ///
    /// This is not guest FPS or emulated-clock time.
    pub fn set_performance_summary(&mut self, summary: String) {
        self.performance_summary = Some(summary);
    }

    /// Updates AAudio write counters shown by the Android diagnostics overlay.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn set_audio_summary(&mut self, summary: String) {
        self.audio_summary = Some(summary);
    }

    /// Updates the latest count of successfully presented host frames per second.
    pub fn set_fps_counter_value(&mut self, fps: u32) {
        self.fps_counter_value = fps;
    }

    /// Updates the host average presentation interval shown beside FPS.
    pub fn set_fps_frame_time(&mut self, frame_time_ms_tenths: Option<u32>) {
        self.fps_frame_time_ms_tenths = frame_time_ms_tenths;
    }

    /// Takes the audio the DSP mixed since the previous call (interleaved stereo
    /// `i16` at `System::audio_sample_rate()`).
    pub fn take_audio(&mut self) -> Vec<i16> {
        let mut samples = std::mem::take(&mut self.audio);
        aceris_core::audio_gain::apply_gain(&mut samples, self.library.audio_gain());
        samples
    }

    /// Reclaims the audio buffer after the host output has consumed its samples.
    ///
    /// Clearing retains the allocation so the next frame can mix into the same
    /// storage instead of allocating a new sample vector.
    pub fn recycle_audio_buffer(&mut self, mut samples: Vec<i16>) {
        samples.clear();
        self.audio = samples;
    }

    /// True while the quick menu is open and guest audio must not reach the host.
    pub fn is_game_menu_open(&self) -> bool {
        self.gamepad_mapping_editor
            || matches!(
                self.screen(),
                Screen::GameMenu | Screen::GameMenuConfirm { .. }
            )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    /// Identity of the exact executable currently loaded, when available.
    ///
    /// Android defers the full-container SHA-256 fingerprint until save-state
    /// identity is consumed by a real snapshot feature. It is not needed to boot
    /// an executable and must not add a multi-gigabyte read to the launch path.
    pub fn active_image_identity(&self) -> Option<LoadedImageIdentity> {
        self.active_image_identity
    }

    /// Sets the surface size in pixels; call on creation and resize.
    pub fn resize(&mut self, width: u32, height: u32) {
        if (self.width != 0 || self.height != 0)
            && (self.width != width || self.height != height)
            && !self.pointers.is_empty()
        {
            // A rotation or surface resize invalidates coordinates from the
            // previous orientation. Never complete that stale gesture as a tap.
            self.cancel_pointers();
        }
        self.width = width;
        self.height = height;
    }

    /// Clears transient input when Android backgrounds the NativeActivity.
    /// The game, library selection and scan state remain alive in memory.
    pub fn on_pause(&mut self) {
        self.pointers.clear();
        self.library_tap = None;
        self.folder_picker_tap = None;
        self.library_touch_moved = false;
        self.folder_picker_touch_moved = false;
        self.menu_tap = None;
        self.menu_button_pointer = None;
        self.control_drag = None;
        self.control_resize = None;
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.profiled_gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.reset_navigation();
        if let Some(system) = self.system.as_mut() {
            system.input_mut().set_circle_pad(0, 0);
        }
        self.apply_game_input();
    }

    /// Releases physical-controller state after Android cancels its joystick
    /// motion stream, without disturbing keyboard or touchscreen input.
    pub fn release_gamepad_inputs(&mut self) {
        self.gamepad_button_mask = 0;
        self.profiled_gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.nav_stick = 0;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().set_circle_pad(0, 0);
        }
        self.apply_game_input();
    }

    fn reset_navigation(&mut self) {
        self.nav_stick = 0;
        self.nav_keys = 0;
        self.launcher_nav.reset();
    }

    /// Runs held stick/D-pad state through the shared launcher navigator and
    /// applies any due presses or repeats. Called on every key event, stick
    /// event and 60 Hz tick so held directions repeat like on desktop.
    fn pump_launcher_navigation(&mut self) {
        if !matches!(self.screen, Screen::Library | Screen::FolderPicker) {
            self.reset_navigation();
            return;
        }
        let due = self.launcher_nav.update(self.nav_keys | self.nav_stick);
        if due == 0 {
            return;
        }
        match self.screen {
            Screen::Library => {
                if self.library.apply_navigation(due, self.width, self.height)
                    == NavigationOutcome::Launch
                {
                    self.launch_selected();
                }
                self.service_library_picker_requests();
            }
            Screen::FolderPicker => {
                if due & NAV_UP != 0 {
                    self.move_folder_picker_selection(-1);
                } else if due & NAV_DOWN != 0 {
                    self.move_folder_picker_selection(1);
                } else if due & NAV_LEFT != 0 {
                    self.go_folder_picker_parent();
                } else if due & NAV_RIGHT != 0 {
                    self.enter_folder_picker_selection();
                }
            }
            _ => {}
        }
    }

    /// Applies the primary physical gamepad stick to the emulated Circle Pad.
    ///
    /// Android reports positive Y when the physical stick moves down; the 3DS
    /// host input convention uses positive Y for up.
    pub fn set_gamepad_axes(&mut self, x: f32, y: f32) -> bool {
        self.set_gamepad_axes_with_settings(x, y, self.gamepad_axis_settings)
    }

    /// Applies a physical stick using the settings selected for that controller.
    pub fn set_profiled_gamepad_axes(
        &mut self,
        x: f32,
        y: f32,
        settings: GamepadAxisSettings,
    ) -> bool {
        self.set_gamepad_axes_with_settings(x, y, settings)
    }

    fn set_gamepad_axes_with_settings(
        &mut self,
        x: f32,
        y: f32,
        axis_settings: GamepadAxisSettings,
    ) -> bool {
        if self.gamepad_mapping_editor || self.controls_editor {
            self.nav_stick = 0;
            return false;
        }

        if matches!(self.screen, Screen::FolderPicker | Screen::Library) {
            // Launcher screens: the stick is a direction pad with the same
            // threshold, repeat and dispatch as D-pad keys and desktop.
            self.nav_stick = launcher_nav::stick_navigation_mask(x, -y);
            self.pump_launcher_navigation();
            return true;
        }

        self.nav_stick = 0;
        let deadzone_percent = self.library.gamepad_deadzone_percent();
        let Some(system) = self.system.as_mut() else {
            return false;
        };
        let (circle_x, circle_y) = axis_settings.apply_to_circle_pad(x, -y, deadzone_percent);
        system
            .input_mut()
            .set_circle_pad(i32::from(circle_x), i32::from(circle_y));
        true
    }

    /// Applies the secondary stick (AXIS_Z/AXIS_RZ) to the New 3DS C-stick.
    /// Only meaningful in game; launcher screens ignore it.
    pub fn set_c_stick_axes(&mut self, x: f32, y: f32) {
        if !matches!(self.screen, Screen::Game) {
            return;
        }
        let deadzone_percent = self.library.gamepad_deadzone_percent();
        let (cx, cy) = aceris_core::input::gamepad_axes_to_circle_pad(x, -y, deadzone_percent);
        if let Some(system) = self.system.as_mut() {
            system.input_mut().set_c_stick(i32::from(cx), i32::from(cy));
        }
    }

    /// Applies analog triggers through the currently selected physical-button mapping.
    pub fn set_gamepad_triggers(&mut self, left: f32, right: f32) -> bool {
        if matches!(self.screen, Screen::Game)
            && self.gamepad_mapping_editor
            && self.gamepad_mapping_capture
        {
            let left_pressed = gamepad_trigger_control_mask(left, 0.0) != 0;
            let right_pressed = gamepad_trigger_control_mask(0.0, right) != 0;
            if left_pressed || right_pressed {
                let control = if left_pressed && right_pressed && right > left {
                    GamepadControl::RightTrigger
                } else if left_pressed {
                    GamepadControl::LeftTrigger
                } else {
                    GamepadControl::RightTrigger
                };
                self.capture_gamepad_mapping_control(control);
            }
            return true;
        }
        if !matches!(self.screen, Screen::Game)
            || self.controls_editor
            || self.gamepad_mapping_editor
        {
            return false;
        }
        self.gamepad_trigger_axis_mask = gamepad_trigger_control_mask(left, right);
        self.apply_game_input();
        true
    }

    /// Identity of the currently loaded title, used to resolve controller profiles.
    pub fn gamepad_profile_identity(&self) -> Option<aceris_core::GameIdentity> {
        self.system.as_ref().and_then(System::game_identity)
    }

    /// Replaces the Android host's already-mapped physical button mask.
    /// Returns false outside gameplay so launcher navigation and mapping capture
    /// continue through the standard Android key path.
    pub fn set_profiled_gamepad_button_mask(&mut self, mask: u32) -> bool {
        if !matches!(self.screen, Screen::Game)
            || self.controls_editor
            || self.gamepad_mapping_editor
        {
            return false;
        }
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.profiled_gamepad_button_mask = mask;
        self.apply_game_input();
        true
    }

    /// Handles a key event whose Android input source is a physical gamepad.
    /// Menu navigation retains standard Android button meanings; gameplay uses profiles.
    pub fn gamepad_key(&mut self, android_keycode: i32, pressed: bool) -> bool {
        if matches!(self.screen, Screen::Game)
            && self.gamepad_mapping_editor
            && self.gamepad_mapping_capture
        {
            if pressed {
                if let Some(control) = gamepad_control_from_android_keycode(android_keycode) {
                    self.capture_gamepad_mapping_control(control);
                }
            }
            return true;
        }
        if !matches!(self.screen, Screen::Game)
            || self.controls_editor
            || self.gamepad_mapping_editor
        {
            let consumed = self.key(android_keycode, pressed);
            if matches!(self.screen, Screen::Library) {
                self.library
                    .set_input_method(aceris_core::video::console_ui::InputMethod::Gamepad);
            }
            return consumed;
        }
        let Some(control) = gamepad_control_from_android_keycode(android_keycode) else {
            return false;
        };
        if pressed {
            self.gamepad_button_mask |= control.bit();
        } else {
            self.gamepad_button_mask &= !control.bit();
        }
        self.apply_game_input();
        true
    }

    /// Cancels the active pointer stream without interpreting it as a tap.
    ///
    /// Android sends ACTION_CANCEL when the system interrupts a gesture (for
    /// example, when a system overlay takes ownership of the touch stream).
    /// Releasing through set_pointers([]) would otherwise complete a pending
    /// launcher tap. Gameplay still receives the normal touch-end transition.
    pub fn cancel_pointers(&mut self) {
        self.library_tap = None;
        self.folder_picker_tap = None;
        self.menu_tap = None;
        self.menu_button_pointer = None;
        self.library_touch_moved = false;
        self.folder_picker_touch_moved = false;
        self.set_pointers(&[]);
    }

    /// Replaces the set of touching pointers (multi-touch aware).
    pub fn set_pointers(&mut self, pointers: &[Pointer]) {
        // Launcher taps are completed on release. If a second finger joins,
        // cancel the pending tap so a pinch/multi-touch gesture cannot launch
        // a game or activate a folder-picker row when the final finger lifts.
        // Gameplay keeps its multi-touch pointers for the emulated touchscreen.
        if pointers.len() > 1 {
            match self.screen {
                Screen::Library => {
                    self.library_tap = None;
                    self.library_touch_moved = true;
                }
                Screen::FolderPicker => {
                    self.folder_picker_tap = None;
                    self.folder_picker_touch_moved = true;
                }
                // Quick-menu, confirmation and storage-prompt actions are single-touch.
                // Keep the pointer stream itself so gameplay and control-editor pinch remain usable.
                _ => {
                    self.menu_tap = None;
                    self.menu_button_pointer = None;
                }
            }
        }
        // Once a finger has crossed the drag slop, the gesture must never
        // become a tap again, even if it returns to its original position.
        let slop_squared = touch_drag_slop(self.width, self.height).pow(2) as f32;
        if !self.pointers.is_empty() {
            if let Some((start_x, start_y)) = self.library_tap {
                if pointers.iter().any(|pointer| {
                    (pointer.x - start_x as f32).powi(2) + (pointer.y - start_y as f32).powi(2)
                        >= slop_squared
                }) {
                    self.library_touch_moved = true;
                }
            }
            if let Some((start_x, start_y)) = self.folder_picker_tap {
                if pointers.iter().any(|pointer| {
                    (pointer.x - start_x as f32).powi(2) + (pointer.y - start_y as f32).powi(2)
                        >= slop_squared
                }) {
                    self.folder_picker_touch_moved = true;
                }
            }
        }
        let previous = std::mem::take(&mut self.pointers);
        self.pointers = pointers.iter().map(|p| (p.id, (p.x, p.y))).collect();
        match self.screen {
            Screen::Intro { .. } => {
                // Any touch skips the intro.
                if !self.pointers.is_empty() && previous.is_empty() {
                    self.finish_intro();
                }
            }
            Screen::Library => {
                if !self.pointers.is_empty() || !previous.is_empty() {
                    self.library
                        .set_input_method(aceris_core::video::console_ui::InputMethod::Touch);
                }
                self.update_library_touch(&previous);
            }
            Screen::Game => self.update_game_touch(&previous),
            Screen::GameMenu => self.update_game_menu_touch(&previous),
            Screen::CoreOptions => self.update_core_options_touch(&previous),
            Screen::GameMenuConfirm { action } => {
                self.update_game_menu_confirmation_touch(&previous, action)
            }
            Screen::StorageAccess => self.update_storage_prompt_touch(&previous),
            Screen::FolderPicker => self.update_folder_picker_touch(&previous),
        }
    }

    /// Handles a hardware key; returns true when the key was consumed.
    pub fn key(&mut self, android_keycode: i32, pressed: bool) -> bool {
        // Android's system Back action belongs to the touch-first host
        // navigation model; it must not switch shared command hints to desktop
        // keyboard labels. Escape on a connected physical keyboard remains
        // keyboard input.
        if matches!(self.screen, Screen::Library) && android_keycode != AKEYCODE_BACK {
            self.library
                .set_input_method(aceris_core::video::console_ui::InputMethod::Keyboard);
        }
        if matches!(android_keycode, AKEYCODE_BACK | AKEYCODE_ESCAPE) {
            if pressed {
                match self.screen {
                    Screen::Library if self.library.search_is_focused() => {
                        self.library.cancel_text_entry();
                    }
                    Screen::Library
                        if self.library.page() == library::LibraryPage::Settings
                            && self.library.return_settings_focus_to_tabs() => {}
                    Screen::Library if self.library.page() != library::LibraryPage::Home => {
                        self.library.select_page(library::LibraryPage::Home);
                    }
                    Screen::Library => return false,
                    Screen::Game if self.gamepad_mapping_editor && self.gamepad_mapping_capture => {
                        self.cancel_gamepad_mapping_capture();
                    }
                    Screen::Game if self.gamepad_mapping_editor && self.gamepad_axis_editor => {
                        self.gamepad_axis_editor = false;
                    }
                    Screen::Game if self.gamepad_mapping_editor => {
                        self.finish_gamepad_mapping_editor()
                    }
                    Screen::Game if self.controls_editor => self.finish_control_editor(),
                    Screen::Game => self.open_game_menu(),
                    Screen::GameMenu => self.resume_game(),
                    Screen::CoreOptions => self.screen = Screen::GameMenu,
                    Screen::GameMenuConfirm { .. } => self.cancel_game_menu_confirmation(),
                    // Back during the opening skips to the library instead of
                    // letting NativeActivity finish (close) the app.
                    Screen::Intro { .. } => self.finish_intro(),
                    Screen::StorageAccess => self.answer_storage_prompt(false),
                    Screen::FolderPicker => self.go_folder_picker_parent(),
                }
            }
            return true;
        }
        if pressed && matches!(self.screen, Screen::Library) && self.library.search_is_focused() {
            match android_keycode {
                AKEYCODE_DEL => {
                    self.library.backspace_search();
                    return true;
                }
                AKEYCODE_ENTER => {
                    self.library.finish_search();
                    return true;
                }
                _ => {}
            }
        }
        let Some(bit) = pad_from_android_keycode(android_keycode) else {
            return false;
        };
        // The host key map returns frontend button bits for key_mask and the
        // on-screen overlay. Menu navigation uses the guest's hardware-order
        // bits, so convert before comparing against input::pad constants.
        let pad_bit = pad_from_frontend_buttons(bit);
        if let Some(nav) = launcher_key_bit(pad_bit, matches!(self.screen, Screen::Library)) {
            if matches!(self.screen, Screen::Library | Screen::FolderPicker) {
                if pressed {
                    self.nav_keys |= nav;
                } else {
                    self.nav_keys &= !nav;
                }
                self.pump_launcher_navigation();
                return true;
            }
        }
        match self.screen {
            Screen::Game if self.gamepad_mapping_editor && self.gamepad_axis_editor && pressed => {
                match pad_bit {
                    pad::UP => self.toggle_gamepad_axis_invert_x(),
                    pad::DOWN => self.toggle_gamepad_axis_invert_y(),
                    pad::LEFT => self.adjust_gamepad_axis_sensitivity(-10),
                    pad::RIGHT | pad::A | pad::START => self.adjust_gamepad_axis_sensitivity(10),
                    pad::L => self.adjust_gamepad_axis_deadzone(-1),
                    pad::R => self.adjust_gamepad_axis_deadzone(1),
                    pad::X => {
                        self.toggle_gamepad_mapping_scope();
                        self.library.set_status("ESCOPO DO PERFIL ALTERADO");
                    }
                    pad::Y => self.reset_gamepad_axis_settings_editor(),
                    pad::B => self.gamepad_axis_editor = false,
                    _ => {}
                }
            }
            Screen::Game if self.gamepad_mapping_editor && pressed => match pad_bit {
                pad::UP => {
                    self.gamepad_mapping_selected = self.gamepad_mapping_selected.saturating_sub(1);
                }
                pad::DOWN => {
                    self.gamepad_mapping_selected =
                        (self.gamepad_mapping_selected + 1).min(GamepadControl::COUNT - 1);
                }
                pad::LEFT => self.cycle_gamepad_mapping_target(-1),
                pad::RIGHT | pad::A | pad::START => self.cycle_gamepad_mapping_target(1),
                pad::X => self.toggle_gamepad_mapping_scope(),
                pad::Y => self.start_gamepad_mapping_capture(),
                pad::B => self.finish_gamepad_mapping_editor(),
                _ => {}
            },
            Screen::Game if self.gamepad_mapping_editor => {}
            Screen::Game if self.controls_editor && pressed && pad_bit == pad::B => {
                self.finish_control_editor();
            }
            Screen::Game => {
                if pressed {
                    self.key_mask |= bit;
                } else {
                    self.key_mask &= !bit;
                }
                self.apply_game_input();
            }
            Screen::GameMenu if pressed => match pad_bit {
                pad::UP => {
                    self.quick_menu_selected = quick_menu::move_selection(
                        self.width,
                        self.height,
                        self.quick_menu_selected,
                        0,
                        -1,
                        quick_menu::ACTION_COUNT,
                    );
                }
                pad::DOWN => {
                    self.quick_menu_selected = quick_menu::move_selection(
                        self.width,
                        self.height,
                        self.quick_menu_selected,
                        0,
                        1,
                        quick_menu::ACTION_COUNT,
                    );
                }
                pad::LEFT => {
                    self.quick_menu_selected = quick_menu::move_selection(
                        self.width,
                        self.height,
                        self.quick_menu_selected,
                        -1,
                        0,
                        quick_menu::ACTION_COUNT,
                    );
                }
                pad::RIGHT => {
                    self.quick_menu_selected = quick_menu::move_selection(
                        self.width,
                        self.height,
                        self.quick_menu_selected,
                        1,
                        0,
                        quick_menu::ACTION_COUNT,
                    );
                }
                pad::A | pad::START => self.activate_game_menu_action(),
                pad::B => self.resume_game(),
                _ => {}
            },
            Screen::GameMenuConfirm { action } if pressed => match pad_bit {
                pad::UP => {
                    self.confirmation_selected = self.confirmation_selected.saturating_sub(1);
                }
                pad::DOWN => {
                    self.confirmation_selected = (self.confirmation_selected + 1).min(1);
                }
                pad::A | pad::START => self.activate_game_menu_confirmation(action),
                pad::B => self.cancel_game_menu_confirmation(),
                _ => {}
            },
            Screen::GameMenuConfirm { .. } => {}
            Screen::CoreOptions if pressed => match pad_bit {
                pad::UP => self.move_core_option_selection(-1),
                pad::DOWN => self.move_core_option_selection(1),
                pad::LEFT => self.change_selected_core_option(-1),
                pad::RIGHT | pad::A | pad::START => self.change_selected_core_option(1),
                pad::B => self.screen = Screen::GameMenu,
                _ => {}
            },
            Screen::CoreOptions => {}
            Screen::GameMenu => {}
            Screen::Library if pressed => match pad_bit {
                pad::UP => self
                    .library
                    .move_selection_responsive(-1, self.width, self.height),
                pad::DOWN => self
                    .library
                    .move_selection_responsive(1, self.width, self.height),
                pad::LEFT => {
                    self.library
                        .move_selection_horizontal_responsive(-1, self.width, self.height)
                }
                pad::RIGHT => {
                    self.library
                        .move_selection_horizontal_responsive(1, self.width, self.height)
                }
                pad::A | pad::START => match self.library.page() {
                    library::LibraryPage::Home => {
                        if self
                            .library
                            .activate_home_selection(self.width, self.height)
                            == ClickResult::Activated
                        {
                            self.launch_selected();
                        }
                    }
                    library::LibraryPage::Settings => {
                        self.library
                            .activate_settings_selection(self.width, self.height);
                    }
                    library::LibraryPage::Games
                    | library::LibraryPage::Favorites
                    | library::LibraryPage::Recent
                    | library::LibraryPage::Homebrew => {
                        if self.library.activate_console_collection_selection()
                            == ClickResult::Activated
                        {
                            self.launch_selected();
                        }
                    }
                },
                pad::B
                    if self.library.page() == library::LibraryPage::Settings
                        && self.library.return_settings_focus_to_tabs() => {}
                pad::B if self.library.page() != library::LibraryPage::Home => {
                    self.library.select_page(library::LibraryPage::Home);
                }
                _ => {}
            },
            Screen::FolderPicker if pressed => match pad_bit {
                pad::UP => self.move_folder_picker_selection(-1),
                pad::DOWN => self.move_folder_picker_selection(1),
                pad::LEFT | pad::B => self.go_folder_picker_parent(),
                pad::RIGHT | pad::A => self.enter_folder_picker_selection(),
                pad::START => self.add_current_folder_to_library(),
                pad::X => self.activate_folder_picker_shortcut(FolderPickerShortcut::Root),
                pad::R => self.activate_folder_picker_shortcut(FolderPickerShortcut::Downloads),
                pad::Y => self.activate_folder_picker_shortcut(FolderPickerShortcut::Primary),
                _ => {}
            },
            Screen::FolderPicker => {}
            Screen::Intro { .. } if pressed => self.finish_intro(),
            Screen::StorageAccess if pressed => match pad_bit {
                pad::UP | pad::LEFT => self.storage_prompt_selected = 0,
                pad::DOWN | pad::RIGHT => self.storage_prompt_selected = 1,
                pad::A | pad::START => {
                    self.answer_storage_prompt(self.storage_prompt_selected == 1);
                }
                pad::B => self.answer_storage_prompt(false),
                _ => {}
            },
            _ => {}
        }
        self.service_library_picker_requests();
        true
    }

    /// Sends a printable character from a physical/system keyboard to the focused search.
    pub fn text_input(&mut self, character: char) -> bool {
        matches!(self.screen, Screen::Library) && self.library.input_search_char(character)
    }

    /// Advances one 60 Hz tick and returns an owned RGBA8 frame.
    ///
    /// Hosts that present every frame should use step_into to retain the
    /// output allocation between ticks.
    pub fn step(&mut self) -> Vec<u8> {
        let mut frame = Vec::new();
        self.step_into(&mut frame);
        frame
    }

    /// Renders the shared library shell with its currently selected wallpaper.
    fn render_library_into(&mut self, output: &mut Vec<u8>) {
        let background = self
            .wallpaper
            .as_ref()
            .and_then(|wallpaper| wallpaper.frame_at(self.wallpaper_frame));
        let _ = self.library.render_responsive_into_with_background(
            self.width,
            self.height,
            output,
            background,
        );
        self.wallpaper_frame = self.wallpaper_frame.wrapping_add(1);
    }

    /// Advances one tick and writes into a caller-owned RGBA8 frame buffer.
    ///
    /// The buffer keeps its capacity between calls and is cleared when the
    /// surface has no usable dimensions.
    pub fn step_into(&mut self, output: &mut Vec<u8>) {
        // Held D-pad/stick directions auto-repeat on the same schedule as desktop.
        self.pump_launcher_navigation();
        self.poll_library_scan();
        self.poll_folder_picker_scan();
        self.poll_wallpaper_load();
        self.poll_folder_wallpaper_load();
        if self.width == 0 || self.height == 0 {
            output.clear();
            return;
        }
        match self.screen {
            Screen::Intro { frame } => {
                // Advance by at least one frame per tick, and further when the
                // device renders slower than 60 Hz, so the opening keeps its
                // real duration instead of crawling on slow phones.
                let started = *self.intro_started.get_or_insert_with(Instant::now);
                let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                let next = (frame + 1).max(intro::frame_for_elapsed_micros(elapsed));
                if next >= intro::FRAME_COUNT {
                    self.finish_intro();
                } else {
                    self.screen = Screen::Intro { frame: next };
                }
                // The procedural opening is rendered on a smaller sample grid
                // with a fixed pixel budget, then scaled to the whole surface.
                // The budget is split by area (not by a landscape-only box), so
                // a portrait phone no longer gets a blurry ~160x360 image.
                let pixels = self.width as f32 * self.height as f32;
                let intro_scale = (pixels / INTRO_PIXEL_BUDGET).sqrt().max(1.0);
                let intro_width = ((self.width as f32 / intro_scale).round() as u32).max(1);
                let intro_height = ((self.height as f32 / intro_scale).round() as u32).max(1);
                let rendered = intro::render_frame_into(
                    frame,
                    intro_width as usize,
                    intro_height as usize,
                    &mut self.intro_buffer,
                );
                if rendered && reset_black_frame(output, self.width, self.height) {
                    blit_scaled(
                        output,
                        self.width,
                        &self.intro_buffer,
                        intro_width,
                        intro_height,
                        ScreenRect {
                            x: 0,
                            y: 0,
                            width: self.width,
                            height: self.height,
                        },
                    );
                }
            }
            Screen::Library => self.render_library_into(output),
            Screen::Game => self.step_game_into(output),
            Screen::GameMenu => self.step_game_menu_into(output),
            Screen::CoreOptions => self.step_core_options_into(output),
            Screen::GameMenuConfirm { action } => {
                self.step_game_menu_confirmation_into(output, action)
            }
            Screen::FolderPicker => {
                self.render_library_into(output);
                if let Some(picker) = self.folder_picker.as_ref() {
                    let _ = render_folder_picker_overlay(
                        output,
                        self.width,
                        self.height,
                        picker,
                        self.folder_picker_purpose,
                        self.library.ui_language(),
                        FolderPickerPalette {
                            panel: self.library.themed_color(brand::SURFACE_PANEL),
                            card: self.library.themed_color(brand::SURFACE_CARD),
                            selected: self.library.themed_color(brand::SURFACE_SELECTED),
                            button: self.library.themed_color(brand::SURFACE_BUTTON),
                            border: self.library.themed_color(brand::BORDER),
                            accent: self.library.ui_accent_color(),
                            touch: self.library.input_method()
                                == aceris_core::video::console_ui::InputMethod::Touch,
                        },
                    );
                }
            }
            Screen::StorageAccess => {
                self.render_library_into(output);
                let _ = quick_menu::render_prompt_overlay(
                    output,
                    self.width,
                    self.height,
                    MenuPixelFormat::Rgba8,
                    "ACESSO AOS ARQUIVOS",
                    ["Libere o acesso", "para achar jogos."],
                    ["DEPOIS", "PERMITIR"],
                    self.storage_prompt_selected,
                );
            }
        }
    }

    fn step_game_menu_into(&mut self, output: &mut Vec<u8>) {
        let Some(system) = self.system.as_ref() else {
            self.screen = Screen::Library;
            let _ = self
                .library
                .render_responsive_into(self.width, self.height, output);
            return;
        };
        let layout = self.game_layout();
        if !compose_game_into(system.display(), &layout, self.width, self.height, output) {
            return;
        }
        let screen_override = self.layout_preferences.game_has_override_for_surface(
            system.game_identity(),
            self.width,
            self.height,
        );
        let control_override = self.library.game_has_control_override();
        let inherited_profile_label = match (screen_override, control_override) {
            (true, true) => "TELAS: JOGO | CONTROLES: JOGO",
            (true, false) => "TELAS: JOGO | CONTROLES: GLOBAL",
            (false, true) => "TELAS: GLOBAL | CONTROLES: JOGO",
            (false, false) => "TELAS: GLOBAL | CONTROLES: GLOBAL",
        };
        let profile_label = self.quick_menu_notice.unwrap_or(inherited_profile_label);
        let restore_label =
            if self.library.virtual_control_edit_scope() == VirtualControlEditScope::Game {
                "RESTAURAR PERFIL"
            } else {
                "RESTAURAR CONTROLES"
            };
        let scope_label = match (
            self.library.active_game_identity().is_some(),
            self.library.virtual_control_edit_scope(),
        ) {
            (true, VirtualControlEditScope::Global) => "PERFIL DESTE JOGO",
            (true, VirtualControlEditScope::Game) => "PADRÃO GLOBAL",
            (false, _) => "GLOBAL (SEM ID)",
        };
        let turbo_label = self.turbo_label();
        let _ = quick_menu::render_overlay_with_control_profiles_and_turbo(
            output,
            self.width,
            self.height,
            MenuPixelFormat::Rgba8,
            self.quick_menu_selected,
            profile_label,
            restore_label,
            scope_label,
            &turbo_label,
        );
    }

    fn step_core_options_into(&mut self, output: &mut Vec<u8>) {
        let Some(system) = self.system.as_ref() else {
            self.screen = Screen::Library;
            self.render_library_into(output);
            return;
        };
        let layout = self.game_layout();
        if !compose_game_into(system.display(), &layout, self.width, self.height, output) {
            return;
        }
        let options = system.azahar_core_options().unwrap_or_default();
        let _ = quick_menu::render_core_options_overlay(
            output,
            self.width,
            self.height,
            MenuPixelFormat::Rgba8,
            &options,
            self.core_option_selected,
            self.core_option_first_visible,
        );
    }

    fn open_core_options(&mut self) {
        self.core_option_selected = 0;
        self.core_option_first_visible = 0;
        self.menu_tap = None;
        self.screen = Screen::CoreOptions;
    }

    fn move_core_option_selection(&mut self, delta: i32) {
        let count = self
            .system
            .as_ref()
            .and_then(System::azahar_core_options)
            .map_or(0, |options| options.len());
        if count == 0 || delta == 0 {
            return;
        }
        self.core_option_selected =
            (self.core_option_selected as i64 + i64::from(delta.signum()))
                .clamp(0, count.saturating_sub(1) as i64) as usize;
        let visible = quick_menu::CORE_OPTIONS_VISIBLE_ROWS;
        if self.core_option_selected < self.core_option_first_visible {
            self.core_option_first_visible = self.core_option_selected;
        } else if self.core_option_selected >= self.core_option_first_visible + visible {
            self.core_option_first_visible = self.core_option_selected + 1 - visible;
        }
    }

    fn change_selected_core_option(&mut self, delta: i32) {
        let Some(system) = self.system.as_mut() else {
            return;
        };
        let Some(options) = system.azahar_core_options() else {
            return;
        };
        let Some((key, current, choices)) = options.get(self.core_option_selected).cloned() else {
            return;
        };
        if choices.len() < 2 || delta == 0 {
            return;
        }
        let current_index = choices.iter().position(|choice| choice == &current).unwrap_or(0);
        let next_index = (current_index as i64 + i64::from(delta.signum()))
            .rem_euclid(choices.len() as i64) as usize;
        let value = &choices[next_index];
        if let Err(error) = system.set_azahar_core_option(&key, value) {
            self.library
                .set_status(format!("NÃO FOI POSSÍVEL ALTERAR {key}: {error}"));
            return;
        }
        if let Some(identity) = system.game_identity() {
            let settings_directory = self.games_dir.join(".aceris");
            let mut store = AzaharCoreOptionsStore::load(&settings_directory, identity);
            if store.set(&key, value) {
                if let Err(error) = store.save(&settings_directory, identity) {
                    self.library.set_status(format!(
                        "OPÇÃO ALTERADA, MAS NÃO FOI POSSÍVEL SALVAR: {error}"
                    ));
                }
            }
        }
    }

    fn update_core_options_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.menu_tap = Some((x.round() as i32, y.round() as i32));
            }
            return;
        }
        if self.pointers.is_empty() {
            let last = previous.values().next().copied();
            if let (Some(_start), Some((x, y))) = (self.menu_tap.take(), last) {
                let option_count = self
                    .system
                    .as_ref()
                    .and_then(System::azahar_core_options)
                    .map_or(0, |options| options.len());
                if let Some(index) = quick_menu::hit_test_core_option(
                    self.width,
                    self.height,
                    x.round() as i32,
                    y.round() as i32,
                    option_count,
                    self.core_option_first_visible,
                ) {
                    self.core_option_selected = index;
                    self.change_selected_core_option(1);
                }
            }
        }
    }

    fn step_game_menu_confirmation_into(
        &mut self,
        output: &mut Vec<u8>,
        action: quick_menu::ConfirmationAction,
    ) {
        let Some(system) = self.system.as_ref() else {
            self.screen = Screen::Library;
            let _ = self
                .library
                .render_responsive_into(self.width, self.height, output);
            return;
        };
        let layout = self.game_layout();
        if !compose_game_into(system.display(), &layout, self.width, self.height, output) {
            return;
        }
        let _ = quick_menu::render_confirmation_overlay(
            output,
            self.width,
            self.height,
            MenuPixelFormat::Rgba8,
            action,
            self.confirmation_selected,
        );
    }

    fn step_game_into(&mut self, output: &mut Vec<u8>) {
        if self.gamepad_mapping_editor {
            let Some(system) = self.system.as_ref() else {
                self.screen = Screen::Library;
                let _ = self
                    .library
                    .render_responsive_into(self.width, self.height, output);
                return;
            };
            if compose_game_into(
                system.display(),
                &self.game_layout(),
                self.width,
                self.height,
                output,
            ) {
                let scope_label = if self.gamepad_mapping_game_scope {
                    "ESCOPO: JOGO"
                } else {
                    "ESCOPO: GLOBAL"
                };
                if self.gamepad_axis_editor {
                    let _ = quick_menu::render_gamepad_axis_editor(
                        output,
                        self.width,
                        self.height,
                        MenuPixelFormat::Rgba8,
                        &self.gamepad_axis_settings,
                        self.library.gamepad_deadzone_percent(),
                        scope_label,
                    );
                } else {
                    let _ = quick_menu::render_gamepad_mapping_editor(
                        output,
                        self.width,
                        self.height,
                        MenuPixelFormat::Rgba8,
                        &self.gamepad_mapping,
                        self.gamepad_mapping_selected,
                        scope_label,
                        self.gamepad_mapping_capture,
                    );
                }
            }
            return;
        }
        if self.controls_editor {
            let Some(system) = self.system.as_ref() else {
                self.screen = Screen::Library;
                let _ = self
                    .library
                    .render_responsive_into(self.width, self.height, output);
                return;
            };
            if compose_game_into(
                system.display(),
                &self.game_layout(),
                self.width,
                self.height,
                output,
            ) {
                self.render_virtual_controls_overlay(output, 0);
                if self.control_resize.is_none() {
                    if let Some((_, button)) = self.control_drag {
                        if let Some(center) = frontend::virtual_control_center_with_positions(
                            self.width,
                            self.height,
                            ORIENTATION_AUTO,
                            self.library.virtual_controls_size_percent(),
                            self.library.virtual_controls_preset(),
                            self.displayed_virtual_control_positions(),
                            button,
                        ) {
                            let _ = quick_menu::render_control_editor_guides(
                                output,
                                self.width,
                                self.height,
                                MenuPixelFormat::Rgba8,
                                center,
                            );
                        }
                    }
                }
                let _ = quick_menu::render_control_editor_hint(
                    output,
                    self.width,
                    self.height,
                    MenuPixelFormat::Rgba8,
                );
            }
            return;
        }
        let Some(system) = self.system.as_mut() else {
            self.screen = Screen::Library;
            let _ = self
                .library
                .render_responsive_into(self.width, self.height, output);
            return;
        };
        let tick_started = Instant::now();
        let frames = turbo_frame_count(self.turbo_percent);
        let mut failure = None;
        for frame in 0..frames {
            // Extra turbo frames only run while the tick still has budget, so
            // a core slower than real time never makes the UI less responsive.
            if frame > 0 && tick_started.elapsed() >= TURBO_FRAME_BUDGET {
                break;
            }
            let is_first_guest_frame = self.first_guest_frame_pending;
            let guest_frame_started = Instant::now();
            if is_first_guest_frame {
                app_log_info("GAME_BOOT_FIRST_GUEST_FRAME_BEGIN");
            }
            // A panic inside the emulator must not take the whole app down:
            // it becomes a normal "execution stopped" message instead.
            if self.host_hints_countdown == 0 {
                // Best effort: Android may deny these files, which just leaves the hints at normal.
                self.governor
                    .set_hints(aceris_core::governor::host_hints_from_sysfs(
                        std::path::Path::new("/sys/class"),
                    ));
                self.host_hints_countdown = 300;
            }
            self.host_hints_countdown -= 1;
            let budget = self.governor.budget();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                system.run_frame_with_budget(budget)
            }));
            let outcome = match outcome {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(payload) => Err(format!(
                    "erro interno do emulador ({})",
                    panic_message(payload.as_ref())
                )),
            };
            if !system.azahar_is_active()
                && let Ok(report) = &outcome
            {
                self.governor.finish_frame(
                    aceris_core::governor::FrameObservation {
                        emulation_nanos: guest_frame_started.elapsed().as_nanos() as u64,
                        instructions: report.instructions_executed,
                        guest_idle: !matches!(
                            report.cpu_stop_reason,
                            aceris_core::loader::ncsd::Arm11RunStopReason::InstructionBudgetExhausted
                        ),
                    },
                    tick_started.elapsed().as_nanos() as u64,
                );
            }
            if let Err(error) = outcome {
                if is_first_guest_frame {
                    app_log_info(&format!("GAME_BOOT_FIRST_GUEST_FRAME_FAILED error={error}"));
                }
                failure = Some(error);
                break;
            }
            if is_first_guest_frame {
                self.first_guest_frame_pending = false;
                app_log_info(&format!(
                    "GAME_BOOT_FIRST_GUEST_FRAME_READY elapsed_ms={} backend={} pc={:#010X}",
                    guest_frame_started.elapsed().as_millis(),
                    if system.azahar_is_active() { "Azahar" } else { "Aceris-Rust" },
                    system.cpu().pc()
                ));
            }
            let keep = self.audio.len();
            system.take_audio_samples(&mut self.audio);
            if frame > 0 {
                // Audio from fast-forwarded frames is dropped so latency
                // does not build up while turbo is on.
                self.audio.truncate(keep);
            }
        }
        if let Some(error) = failure {
            let message = format!("Execução interrompida: {error}");
            let diagnostic = self.game_diagnostic();
            self.leave_game();
            let message = diagnostic
                .map(|detail| format!("{message} — HLE: {detail}"))
                .unwrap_or(message);
            self.library.set_status(message);
            let _ = self
                .library
                .render_responsive_into(self.width, self.height, output);
            return;
        }
        let system = self.system.as_ref().expect("system exists while in game");
        let layout = self.game_layout();
        if !compose_game_into(system.display(), &layout, self.width, self.height, output) {
            return;
        }
        let pressed_mask = self.held_mask();
        self.render_virtual_controls_overlay(output, pressed_mask);
        if self.diagnostics_visible {
            if let Some(system) = self.system.as_ref() {
                let unhandled = system.unhandled_requests();
                let _ = quick_menu::render_diagnostics_overlay(
                    output,
                    self.width,
                    self.height,
                    MenuPixelFormat::Rgba8,
                    system.cpu().pc(),
                    unhandled.len(),
                    unhandled.first().map(String::as_str),
                    self.performance_summary.as_deref(),
                    self.audio_summary.as_deref(),
                    system.pica_texture_cache_stats(),
                );
            }
        }
        if self.turbo_percent > 0 {
            self.render_turbo_indicator(output);
        }
        let _ =
            quick_menu::render_menu_button(output, self.width, self.height, MenuPixelFormat::Rgba8);
        if self.library.show_fps_counter() {
            let _ = quick_menu::render_fps_overlay(
                output,
                self.width,
                self.height,
                MenuPixelFormat::Rgba8,
                self.fps_counter_value,
                self.fps_frame_time_ms_tenths,
            );
        }
    }

    fn render_turbo_indicator(&self, output: &mut [u8]) {
        let (width, height) = (self.width as usize, self.height as usize);
        if output.len() != width * height * 4 {
            return;
        }
        let scale = (width.min(height) / 360).max(1);
        let text = format!("TURBO {}%", self.turbo_percent);
        aceris_core::video::font::draw_text(
            output,
            width,
            height,
            (10 * scale) as i32,
            (10 * scale) as i32,
            scale,
            &text,
            [255, 214, 92],
        );
    }

    fn cycle_turbo(&mut self) {
        self.turbo_percent = next_turbo_percent(self.turbo_percent);
        self.resume_game();
    }

    fn turbo_label(&self) -> String {
        if self.turbo_percent == 0 {
            "TURBO: DESLIGADO".to_owned()
        } else {
            format!("TURBO: {}%", self.turbo_percent)
        }
    }

    fn held_mask(&self) -> u32 {
        let touch_mask = self
            .pointers
            .values()
            .fold(0, |mask, &(x, y)| mask | self.hit_virtual_button(x, y));
        self.key_mask | touch_mask
    }

    fn displayed_virtual_control_positions(&self) -> &frontend::VirtualControlPositions {
        if self.controls_editor {
            self.library.virtual_control_editor_positions()
        } else {
            self.library.virtual_control_positions()
        }
    }

    fn hit_virtual_button(&self, x: f32, y: f32) -> u32 {
        if !self.library.virtual_controls_visible() && !self.controls_editor {
            return 0;
        }
        frontend::hit_test_virtual_control_with_positions(
            self.width,
            self.height,
            x as i32,
            y as i32,
            ORIENTATION_AUTO,
            self.library.virtual_controls_size_percent(),
            self.library.virtual_controls_preset(),
            self.displayed_virtual_control_positions(),
        )
    }

    fn render_virtual_controls_overlay(&self, frame: &mut [u8], pressed_mask: u32) {
        if self.library.virtual_controls_visible() || self.controls_editor {
            frontend::blend_virtual_pad_overlay_into_with_positions(
                frame,
                self.width,
                self.height,
                ORIENTATION_AUTO,
                pressed_mask,
                self.library.virtual_controls_opacity(),
                self.library.virtual_controls_size_percent(),
                self.library.virtual_controls_preset(),
                self.displayed_virtual_control_positions(),
            );
        }
    }

    fn active_layout_profile(&self) -> ScreenLayoutProfile {
        let identity = self.system.as_ref().and_then(System::game_identity);
        self.layout_preferences
            .profile_for_game(identity, self.width, self.height)
    }

    fn game_layout(&self) -> ScreenLayout {
        let profile = self.active_layout_profile();
        compute_screen_layout_for_mode(self.width, self.height, profile.mode, profile.swap_screens)
    }

    fn save_layout_preferences(&self) {
        let settings_directory = self.games_dir.join(".aceris");
        if let Err(error) = self.layout_preferences.save(&settings_directory) {
            eprintln!("could not save screen layout preferences: {error}");
        }
    }

    fn cycle_screen_layout(&mut self) {
        let mut profile = self.active_layout_profile();
        profile.mode = match profile.mode {
            ScreenLayoutMode::Auto if self.width >= self.height => ScreenLayoutMode::Vertical,
            ScreenLayoutMode::Auto => ScreenLayoutMode::SideBySide,
            mode => mode.next(),
        };
        let identity = self.system.as_ref().and_then(System::game_identity);
        self.layout_preferences
            .set_profile_for_game(identity, self.width, self.height, profile);
        self.save_layout_preferences();
    }

    fn toggle_screen_swap(&mut self) {
        let mut profile = self.active_layout_profile();
        profile.swap_screens = !profile.swap_screens;
        let identity = self.system.as_ref().and_then(System::game_identity);
        self.layout_preferences
            .set_profile_for_game(identity, self.width, self.height, profile);
        self.save_layout_preferences();
    }

    fn reset_game_layout(&mut self) {
        if let Some(identity) = self.system.as_ref().and_then(System::game_identity) {
            self.layout_preferences.reset_game_overrides(identity);
            self.save_layout_preferences();
        }
    }

    fn reset_virtual_controls_layout(&mut self) {
        if self.library.virtual_control_edit_scope() == VirtualControlEditScope::Game {
            match self.library.reset_game_virtual_control_profile() {
                Ok(_) => {}
                Err(error) => self.library.set_status(format!(
                    "NÃO FOI POSSÍVEL RESTAURAR O PERFIL DO JOGO: {error}"
                )),
            }
            return;
        }

        let orientation = self.virtual_control_orientation();
        match self.library.reset_virtual_control_positions(orientation) {
            Ok(()) => self.library.set_status(match orientation {
                frontend::ORIENTATION_LANDSCAPE => "CONTROLES RESTAURADOS PARA PAISAGEM",
                _ => "CONTROLES RESTAURADOS PARA RETRATO",
            }),
            Err(error) => self
                .library
                .set_status(format!("NÃO FOI POSSÍVEL RESTAURAR OS CONTROLES: {error}")),
        }
    }

    fn toggle_virtual_control_edit_scope(&mut self) {
        self.library.toggle_virtual_control_edit_scope();
    }

    fn apply_game_input(&mut self) {
        let layout = self.game_layout();
        let mask = self.held_mask();
        let touch = self.pointers.iter().find_map(|(id, &(x, y))| {
            // Menu-shortcut and virtual-control touches must not reach the guest stylus.
            if self.menu_button_pointer == Some(*id) || self.hit_virtual_button(x, y) != 0 {
                return None;
            }
            touch_from_surface_point(&layout, x as i32, y as i32)
        });
        let Some(system) = self.system.as_mut() else {
            return;
        };
        let physical_mask = self.profiled_gamepad_button_mask
            | self
                .gamepad_mapping
                .mask_for_held_controls(self.gamepad_button_mask | self.gamepad_trigger_axis_mask);
        let input = system.input_mut();
        input.set_buttons(aceris_core::input::pad_from_frontend_buttons(mask) | physical_mask);
        match touch {
            Some((x, y)) => input.touch(i32::from(x), i32::from(y)),
            None => input.touch_end(),
        }
    }

    fn update_game_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if self.gamepad_mapping_editor {
            self.update_gamepad_mapping_editor_touch(previous);
            return;
        }
        if self.controls_editor {
            self.update_control_editor_touch(previous);
            return;
        }
        if self.menu_button_pointer.is_none() {
            for (&id, &(x, y)) in &self.pointers {
                if !previous.contains_key(&id)
                    && quick_menu::hit_test_menu_button(
                        self.width,
                        self.height,
                        x.round() as i32,
                        y.round() as i32,
                    )
                {
                    self.menu_button_pointer = Some(id);
                    break;
                }
            }
        }
        if let Some(pointer_id) = self.menu_button_pointer {
            if !self.pointers.contains_key(&pointer_id) {
                let opened = previous.get(&pointer_id).is_some_and(|&(x, y)| {
                    quick_menu::hit_test_menu_button(
                        self.width,
                        self.height,
                        x.round() as i32,
                        y.round() as i32,
                    )
                });
                self.menu_button_pointer = None;
                if opened {
                    self.open_game_menu();
                    return;
                }
            }
        }
        self.apply_game_input();
    }

    fn update_control_editor_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if self.control_drag.is_none() {
            for (&id, &(x, y)) in &self.pointers {
                if previous.contains_key(&id) {
                    continue;
                }
                let button = self.hit_virtual_button(x, y);
                if button != 0 {
                    self.control_drag = Some((id, button));
                    break;
                }
            }
        }

        let Some((pointer_id, button)) = self.control_drag else {
            return;
        };
        let orientation = self.virtual_control_orientation();

        // A second finger on the selected button switches from moving to pinch-resize.
        if self.control_resize.is_none() {
            if let (Some(&(first_x, first_y)), Some((&second_id, &(second_x, second_y)))) = (
                self.pointers.get(&pointer_id),
                self.pointers.iter().find(|(id, _)| **id != pointer_id),
            ) {
                if self.hit_virtual_button(second_x, second_y) == button {
                    let start_distance = (second_x - first_x).hypot(second_y - first_y);
                    if start_distance >= 6.0 {
                        let initial_size = self
                            .displayed_virtual_control_positions()
                            .size_percent(orientation, button);
                        self.control_resize = Some((
                            pointer_id,
                            second_id,
                            button,
                            start_distance,
                            initial_size,
                            orientation,
                        ));
                    }
                }
            }
        }

        if let Some((
            first_id,
            second_id,
            resize_button,
            start_distance,
            initial_size,
            resize_orientation,
        )) = self.control_resize
        {
            match (self.pointers.get(&first_id), self.pointers.get(&second_id)) {
                (Some(&(first_x, first_y)), Some(&(second_x, second_y))) => {
                    let current_distance = (second_x - first_x).hypot(second_y - first_y);
                    let scaled =
                        (f32::from(initial_size) * current_distance / start_distance).round();
                    let size_percent = (scaled as i16).clamp(60, 150) as u8;
                    self.library.resize_virtual_control(
                        resize_orientation,
                        resize_button,
                        size_percent,
                    );
                    return;
                }
                _ => {
                    self.control_resize = None;
                    self.control_drag = None;
                    if let Err(error) = self.library.save_virtual_control_positions() {
                        self.library
                            .set_status(format!("NÃO FOI POSSÍVEL SALVAR O LAYOUT: {error}"));
                    }
                    return;
                }
            }
        }

        match (previous.get(&pointer_id), self.pointers.get(&pointer_id)) {
            (Some(&(old_x, old_y)), Some(&(new_x, new_y))) => {
                let delta_x = new_x - old_x;
                let delta_y = new_y - old_y;
                if delta_x != 0.0 || delta_y != 0.0 {
                    let width = self.width.max(1) as f32;
                    let height = self.height.max(1) as f32;
                    let normalized_x = (delta_x * 10_000.0 / width).round() as i16;
                    let normalized_y = (delta_y * 10_000.0 / height).round() as i16;
                    self.library.move_virtual_control(
                        orientation,
                        button,
                        normalized_x,
                        normalized_y,
                    );
                }
            }
            (Some(_), None) => {
                self.control_drag = None;
                if let Err(error) = self.library.save_virtual_control_positions() {
                    self.library
                        .set_status(format!("NÃO FOI POSSÍVEL SALVAR AS POSIÇÕES: {error}"));
                }
            }
            _ => {}
        }
    }

    fn virtual_control_orientation(&self) -> u32 {
        if self.width >= self.height {
            frontend::ORIENTATION_LANDSCAPE
        } else {
            frontend::ORIENTATION_PORTRAIT
        }
    }

    fn begin_control_editor(&mut self) {
        self.gamepad_mapping_editor = false;
        self.controls_editor = true;
        self.control_drag = None;
        self.control_resize = None;
        self.pointers.clear();
        self.menu_tap = None;
        self.menu_button_pointer = None;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
        self.screen = Screen::Game;
    }

    fn finish_control_editor(&mut self) {
        if self.control_drag.take().is_some() || self.control_resize.take().is_some() {
            if let Err(error) = self.library.save_virtual_control_positions() {
                self.library
                    .set_status(format!("NÃO FOI POSSÍVEL SALVAR O LAYOUT: {error}"));
            }
        }
        self.control_resize = None;
        self.controls_editor = false;
        self.pointers.clear();
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
    }

    fn begin_gamepad_mapping_editor(&mut self) {
        self.controls_editor = false;
        self.control_drag = None;
        self.control_resize = None;
        self.gamepad_mapping_capture = false;
        self.gamepad_axis_editor = false;
        self.gamepad_mapping_selected = 0;
        self.gamepad_mapping_game_scope = self
            .system
            .as_ref()
            .and_then(System::game_identity)
            .is_some();
        self.load_gamepad_mapping_editor_scope();
        self.gamepad_mapping_editor = true;
        self.pointers.clear();
        self.menu_tap = None;
        self.menu_button_pointer = None;
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
        self.screen = Screen::Game;
    }

    fn start_gamepad_mapping_capture(&mut self) {
        let selected_control = GamepadControl::ALL[self.gamepad_mapping_selected];
        if self.gamepad_mapping.target(selected_control).is_none() {
            self.library
                .set_status("SELECIONE UM DESTINO 3DS ANTES DE CAPTURAR");
            return;
        }
        self.gamepad_mapping_capture = true;
        self.library.set_status("PRESSIONE UM BOTAO NO CONTROLE");
    }

    fn cancel_gamepad_mapping_capture(&mut self) {
        self.gamepad_mapping_capture = false;
        self.library.set_status("CAPTURA CANCELADA");
    }

    fn capture_gamepad_mapping_control(&mut self, captured_control: GamepadControl) {
        let selected_control = GamepadControl::ALL[self.gamepad_mapping_selected];
        let Some(target) = self.gamepad_mapping.target(selected_control) else {
            self.cancel_gamepad_mapping_capture();
            self.library
                .set_status("SELECIONE UM DESTINO 3DS ANTES DE CAPTURAR");
            return;
        };
        self.gamepad_mapping
            .assign_target_uniquely(captured_control, Some(target));
        self.gamepad_mapping_selected = captured_control as usize;
        self.gamepad_mapping_capture = false;
        self.save_gamepad_mapping_editor();
    }

    fn load_gamepad_mapping_editor_scope(&mut self) {
        let settings_directory = self.games_dir.join(".aceris");
        self.gamepad_mapping = if self.gamepad_mapping_game_scope {
            self.system
                .as_ref()
                .and_then(System::game_identity)
                .map(|identity| {
                    GamepadMapping::load_for_game_or_global(&settings_directory, identity)
                })
                .unwrap_or_else(|| GamepadMapping::load_global(&settings_directory))
        } else {
            GamepadMapping::load_global(&settings_directory)
        };
        self.load_gamepad_axis_settings_editor_scope();
    }

    fn load_gamepad_axis_settings_editor_scope(&mut self) {
        let settings_directory = self.games_dir.join(".aceris");
        self.gamepad_axis_settings = if self.gamepad_mapping_game_scope {
            self.system
                .as_ref()
                .and_then(System::game_identity)
                .map(|identity| {
                    GamepadAxisSettings::load_for_game_or_global(&settings_directory, identity)
                })
                .unwrap_or_else(|| GamepadAxisSettings::load_global(&settings_directory))
        } else {
            GamepadAxisSettings::load_global(&settings_directory)
        };
    }

    fn save_gamepad_axis_settings_editor(&mut self, settings: GamepadAxisSettings) {
        let settings_directory = self.games_dir.join(".aceris");
        let result = if self.gamepad_mapping_game_scope {
            self.system
                .as_ref()
                .and_then(System::game_identity)
                .map(|identity| settings.save_for_game(&settings_directory, identity))
                .unwrap_or_else(|| settings.save_global(&settings_directory))
        } else {
            settings.save_global(&settings_directory)
        };
        if let Err(error) = result {
            self.library
                .set_status(format!("NÃO FOI POSSÍVEL SALVAR AJUSTES: {error}"));
        } else {
            self.gamepad_axis_settings = settings;
            self.library.set_status(if self.gamepad_mapping_game_scope {
                "AJUSTES DO ANALÓGICO SALVOS PARA O JOGO"
            } else {
                "AJUSTES GLOBAIS DO ANALÓGICO SALVOS"
            });
        }
    }

    fn toggle_gamepad_axis_invert_x(&mut self) {
        let mut settings = self.gamepad_axis_settings;
        settings.set_invert_x(!settings.invert_x());
        self.save_gamepad_axis_settings_editor(settings);
    }

    fn toggle_gamepad_axis_invert_y(&mut self) {
        let mut settings = self.gamepad_axis_settings;
        settings.set_invert_y(!settings.invert_y());
        self.save_gamepad_axis_settings_editor(settings);
    }

    fn adjust_gamepad_axis_sensitivity(&mut self, delta: i8) {
        let mut settings = self.gamepad_axis_settings;
        let next = if delta < 0 {
            settings
                .sensitivity_percent()
                .saturating_sub(delta.unsigned_abs())
        } else {
            settings.sensitivity_percent().saturating_add(delta as u8)
        };
        settings.set_sensitivity_percent(next);
        self.save_gamepad_axis_settings_editor(settings);
    }

    fn reset_gamepad_axis_settings_editor(&mut self) {
        self.save_gamepad_axis_settings_editor(GamepadAxisSettings::default());
    }

    fn adjust_gamepad_axis_deadzone(&mut self, direction: i8) {
        let mut settings = self.gamepad_axis_settings;
        settings.adjust_deadzone_override(self.library.gamepad_deadzone_percent(), direction);
        self.save_gamepad_axis_settings_editor(settings);
    }

    fn inherit_gamepad_axis_deadzone(&mut self) {
        let mut settings = self.gamepad_axis_settings;
        settings.set_deadzone_override_percent(None);
        self.save_gamepad_axis_settings_editor(settings);
    }

    fn save_gamepad_mapping_editor(&mut self) {
        let settings_directory = self.games_dir.join(".aceris");
        let result = if self.gamepad_mapping_game_scope {
            self.system
                .as_ref()
                .and_then(System::game_identity)
                .map(|identity| {
                    self.gamepad_mapping
                        .save_for_game(&settings_directory, identity)
                })
                .unwrap_or_else(|| self.gamepad_mapping.save_global(&settings_directory))
        } else {
            self.gamepad_mapping.save_global(&settings_directory)
        };
        if let Err(error) = result {
            self.library
                .set_status(format!("NÃO FOI POSSÍVEL SALVAR O MAPEAMENTO: {error}"));
        } else {
            self.library.set_status(if self.gamepad_mapping_game_scope {
                "MAPEAMENTO DO JOGO SALVO"
            } else {
                "MAPEAMENTO GLOBAL SALVO"
            });
        }
    }

    fn cycle_gamepad_mapping_target(&mut self, direction: i8) {
        let Some(control) = GamepadControl::ALL
            .get(self.gamepad_mapping_selected)
            .copied()
        else {
            return;
        };
        self.gamepad_mapping.cycle_target(control, direction);
        self.save_gamepad_mapping_editor();
    }

    fn toggle_gamepad_mapping_scope(&mut self) {
        let has_game_identity = self
            .system
            .as_ref()
            .and_then(System::game_identity)
            .is_some();
        if !has_game_identity {
            self.gamepad_mapping_game_scope = false;
            self.load_gamepad_mapping_editor_scope();
            return;
        }
        self.gamepad_mapping_game_scope = !self.gamepad_mapping_game_scope;
        self.load_gamepad_mapping_editor_scope();
    }

    fn reset_gamepad_mapping_editor(&mut self) {
        self.gamepad_mapping = GamepadMapping::default();
        self.save_gamepad_mapping_editor();
    }

    fn finish_gamepad_mapping_editor(&mut self) {
        self.gamepad_mapping_editor = false;
        self.gamepad_axis_editor = false;
        self.gamepad_mapping_capture = false;
        self.gamepad_mapping = GamepadMapping::load_for_context(
            &self.games_dir.join(".aceris"),
            None,
            self.system.as_ref().and_then(System::game_identity),
        );
        self.gamepad_axis_settings = GamepadAxisSettings::load_for_context(
            &self.games_dir.join(".aceris"),
            None,
            self.system.as_ref().and_then(System::game_identity),
        );
        self.pointers.clear();
        self.menu_tap = None;
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
    }

    fn update_gamepad_mapping_editor_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.menu_tap = Some((x.round() as i32, y.round() as i32));
            }
            return;
        }
        if !self.pointers.is_empty() {
            return;
        }
        let Some((_, (x, y))) = previous.iter().next() else {
            self.menu_tap = None;
            return;
        };
        if self.menu_tap.take().is_none() {
            return;
        }
        if self.gamepad_axis_editor {
            match quick_menu::hit_test_gamepad_axis_editor(
                self.width,
                self.height,
                x.round() as i32,
                y.round() as i32,
            ) {
                Some(quick_menu::GamepadAxisEditorHit::Scope) => {
                    self.toggle_gamepad_mapping_scope();
                }
                Some(quick_menu::GamepadAxisEditorHit::InvertX) => {
                    self.toggle_gamepad_axis_invert_x();
                }
                Some(quick_menu::GamepadAxisEditorHit::InvertY) => {
                    self.toggle_gamepad_axis_invert_y();
                }
                Some(quick_menu::GamepadAxisEditorHit::SensitivityDown) => {
                    self.adjust_gamepad_axis_sensitivity(-10);
                }
                Some(quick_menu::GamepadAxisEditorHit::SensitivityUp) => {
                    self.adjust_gamepad_axis_sensitivity(10);
                }
                Some(quick_menu::GamepadAxisEditorHit::DeadzoneDown) => {
                    self.adjust_gamepad_axis_deadzone(-1);
                }
                Some(quick_menu::GamepadAxisEditorHit::DeadzoneUp) => {
                    self.adjust_gamepad_axis_deadzone(1);
                }
                Some(quick_menu::GamepadAxisEditorHit::DeadzoneInherit) => {
                    self.inherit_gamepad_axis_deadzone();
                }
                Some(quick_menu::GamepadAxisEditorHit::Reset) => {
                    self.reset_gamepad_axis_settings_editor();
                }
                Some(quick_menu::GamepadAxisEditorHit::Back) => {
                    self.gamepad_axis_editor = false;
                }
                None => {}
            }
            return;
        }
        match quick_menu::hit_test_gamepad_mapping_editor(
            self.width,
            self.height,
            x.round() as i32,
            y.round() as i32,
        ) {
            Some(quick_menu::GamepadMappingEditorHit::Scope) => {
                self.cancel_gamepad_mapping_capture();
                self.toggle_gamepad_mapping_scope();
            }
            Some(quick_menu::GamepadMappingEditorHit::Control(index)) => {
                self.gamepad_mapping_selected = index;
            }
            Some(quick_menu::GamepadMappingEditorHit::Target(index)) => {
                self.gamepad_mapping_selected = index;
                self.cycle_gamepad_mapping_target(1);
            }
            Some(quick_menu::GamepadMappingEditorHit::Reset) => {
                self.cancel_gamepad_mapping_capture();
                self.reset_gamepad_mapping_editor();
            }
            Some(quick_menu::GamepadMappingEditorHit::Axes) => {
                self.cancel_gamepad_mapping_capture();
                self.gamepad_axis_editor = true;
                self.load_gamepad_axis_settings_editor_scope();
            }
            Some(quick_menu::GamepadMappingEditorHit::Capture) => {
                if self.gamepad_mapping_capture {
                    self.cancel_gamepad_mapping_capture();
                } else {
                    self.start_gamepad_mapping_capture();
                }
            }
            Some(quick_menu::GamepadMappingEditorHit::Close) => {
                self.finish_gamepad_mapping_editor();
            }
            None => {}
        }
    }

    fn update_game_menu_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.menu_tap = Some((x.round() as i32, y.round() as i32));
            }
            return;
        }
        if self.pointers.is_empty() {
            let last = previous.values().next().copied();
            if let (Some(_start), Some((x, y))) = (self.menu_tap.take(), last) {
                if let Some(index) = quick_menu::hit_test(
                    self.width,
                    self.height,
                    x.round() as i32,
                    y.round() as i32,
                ) {
                    self.quick_menu_selected = index;
                    self.activate_game_menu_action();
                }
            }
        }
    }

    fn update_game_menu_confirmation_touch(
        &mut self,
        previous: &BTreeMap<i32, (f32, f32)>,
        action: quick_menu::ConfirmationAction,
    ) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.menu_tap = Some((x.round() as i32, y.round() as i32));
            }
            return;
        }
        if self.pointers.is_empty() {
            let last = previous.values().next().copied();
            if let (Some(_start), Some((x, y))) = (self.menu_tap.take(), last) {
                if let Some(index) = quick_menu::hit_test_confirmation(
                    self.width,
                    self.height,
                    x.round() as i32,
                    y.round() as i32,
                ) {
                    self.confirmation_selected = index;
                    self.activate_game_menu_confirmation(action);
                }
            }
        }
    }

    /// Opens the menu at a frame boundary. The app thread keeps processing input
    /// and drawing the last LCD scanout while no guest frame is executed.
    fn open_game_menu(&mut self) {
        if self.system.is_none() {
            return;
        }
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.controls_editor = false;
        self.gamepad_mapping_editor = false;
        self.control_drag = None;
        self.control_resize = None;
        self.pointers.clear();
        self.menu_tap = None;
        self.menu_button_pointer = None;
        self.audio.clear();
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
        self.quick_menu_selected = 0;
        self.confirmation_selected = 0;
        self.quick_menu_notice = None;
        self.screen = Screen::GameMenu;
    }

    fn resume_game(&mut self) {
        if self.system.is_none() {
            self.leave_game();
            return;
        }
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.controls_editor = false;
        self.gamepad_mapping_editor = false;
        self.control_drag = None;
        self.control_resize = None;
        self.pointers.clear();
        self.menu_tap = None;
        self.menu_button_pointer = None;
        if let Some(system) = self.system.as_mut() {
            system.input_mut().reset();
        }
        self.screen = Screen::Game;
    }

    fn activate_game_menu_action(&mut self) {
        match self.quick_menu_selected {
            0 => self.resume_game(),
            1 => self.request_game_menu_confirmation(quick_menu::ConfirmationAction::Restart),
            2 => self.request_game_menu_confirmation(quick_menu::ConfirmationAction::BackToLibrary),
            3 => self.cycle_screen_layout(),
            4 => self.toggle_screen_swap(),
            5 => self.reset_game_layout(),
            6 => self.reset_virtual_controls_layout(),
            7 => self.toggle_virtual_control_edit_scope(),
            quick_menu::ACTION_EDIT_CONTROLS => self.begin_control_editor(),
            quick_menu::ACTION_CAPTURE_SCREENSHOT => self.capture_screenshot(),
            quick_menu::ACTION_EDIT_GAMEPAD_MAPPING => self.begin_gamepad_mapping_editor(),
            quick_menu::ACTION_TURBO => self.cycle_turbo(),
            quick_menu::ACTION_CORE_OPTIONS => self.open_core_options(),
            quick_menu::ACTION_DIAGNOSTICS => {
                self.diagnostics_visible = !self.diagnostics_visible;
                self.resume_game();
            }
            _ => {}
        }
    }

    fn capture_screenshot(&mut self) {
        let frame = {
            let Some(system) = self.system.as_ref() else {
                self.library.set_status("NÃO HÁ JOGO ATIVO PARA CAPTURAR.");
                return;
            };
            let layout = self.game_layout();
            let mut rgba = Vec::new();
            if !compose_game_into(
                system.display(),
                &layout,
                self.width,
                self.height,
                &mut rgba,
            ) {
                self.library
                    .set_status("NÃO FOI POSSÍVEL COMPOR A CAPTURA DE TELA.");
                return;
            }
            rgba
        };

        let directory = self.games_dir.join(".aceris").join("screenshots");
        match write_screenshot_rgba8(&directory, self.width, self.height, &frame) {
            Ok(path) => {
                self.quick_menu_notice = Some("CAPTURA SALVA");
                self.library
                    .set_status(format!("CAPTURA SALVA: {}", path.display()));
            }
            Err(error) => {
                self.quick_menu_notice = Some("ERRO AO CAPTURAR");
                self.library
                    .set_status(format!("NÃO FOI POSSÍVEL SALVAR A CAPTURA: {error}"));
            }
        }
    }

    fn request_game_menu_confirmation(&mut self, action: quick_menu::ConfirmationAction) {
        self.confirmation_selected = 0;
        self.menu_tap = None;
        self.screen = Screen::GameMenuConfirm { action };
    }

    fn cancel_game_menu_confirmation(&mut self) {
        self.confirmation_selected = 0;
        self.menu_tap = None;
        self.pointers.clear();
        self.screen = Screen::GameMenu;
    }

    fn activate_game_menu_confirmation(&mut self, action: quick_menu::ConfirmationAction) {
        if self.confirmation_selected == 0 {
            self.cancel_game_menu_confirmation();
            return;
        }
        match action {
            quick_menu::ConfirmationAction::Restart => self.restart_current_game(),
            quick_menu::ConfirmationAction::BackToLibrary => self.leave_game(),
        }
    }

    fn restart_current_game(&mut self) {
        let Some(path) = self.current_game_path.clone() else {
            self.leave_game();
            return;
        };
        // Release the previous process-global Libretro instance before restart.
        self.system = None;
        let mut system = System::new();
        #[cfg(target_os = "android")]
        self.install_pica_vertex_compute_template(&mut system);
        system.enable_guest_gpu_rendering();
        system.set_lenient_unimplemented_commands(true);
        system.set_simulate_headphones_plugged(self.library.simulate_headphones_plugged());
        if self.library.performance_mode() {
            if let Err(error) = system.set_fast_memory(true) {
                self.library
                    .set_status(format!("Modo desempenho indisponível: {error}"));
            }
        }
        let save_name = path.file_name().unwrap_or_default().to_os_string();
        let save_directory = self.games_dir.join("saves").join(save_name);
        if let Err(error) = fs::create_dir_all(&save_directory) {
            self.leave_game();
            self.library.set_status(format!("Não foi possível criar os dados do jogo: {error}"));
            return;
        }
        system.set_storage_root(save_directory.clone());
        if self.storage_access == StorageAccess::Granted {
            if let Some(sdmc_folder) = self.shared_sdmc_folder() {
                let _ = system.set_sdmc_root(sdmc_folder);
            }
        }
        let settings_directory = self.games_dir.join(".aceris");
        let crypto = match UserCryptoConfig::load_from_user_directory(&settings_directory) {
            Ok(crypto) => crypto,
            Err(error) => {
                self.leave_game();
                self.library.set_status(format!(
                    "Não foi possível ler as chaves do usuário: {error}"
                ));
                return;
            }
        };
        match system
            .load_executable_source_with_crypto_config(&PathImageSource::new(&path), &crypto)
        {
            Ok(_) => {
                #[cfg(target_os = "android")]
                let stored_core_options = system
                    .game_identity()
                    .map(|identity| AzaharCoreOptionsStore::load(&settings_directory, identity))
                    .unwrap_or_default();
                if let Err(error) = system.load_azahar_game_default_with_options(
                    &path,
                    &settings_directory,
                    &save_directory,
                    Some(&stored_core_options),
                ) {
                    app_log_info(&format!("AZAHAR_LOAD_FAILED error={error}"));
                    self.leave_game();
                    self.library.set_status(format!(
                        "Não foi possível iniciar o núcleo Azahar: {error}"
                    ));
                    return;
                }
                #[cfg(target_os = "android")]
                app_log_info("AZAHAR_CORE_ACTIVE");
                let restored = stored_core_options.apply_to_system(&system);
                if restored > 0 {
                    app_log_info(&format!("AZAHAR_OPTIONS_RESTORED count={restored}"));
                }

                let cheat_store = CheatStore::new(&settings_directory);
                match system.load_cheats_for_current_game(&cheat_store) {
                    Ok(count) if count > 0 => {
                        app_log_info(&format!("GAME_CHEATS_LOADED count={count}"));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        app_log_info(&format!("GAME_CHEATS_LOAD_FAILED error={error}"));
                        self.library.set_status(format!(
                            "Não foi possível carregar os cheats locais: {error}"
                        ));
                    }
                }
                let game_identity = system.game_identity();
                self.gamepad_mapping =
                    GamepadMapping::load_for_context(&settings_directory, None, game_identity);
                self.gamepad_axis_settings =
                    GamepadAxisSettings::load_for_context(&settings_directory, None, game_identity);
                self.library.set_active_game_identity(game_identity);
                self.system = Some(system);
                self.key_mask = 0;
                self.gamepad_button_mask = 0;
                self.gamepad_trigger_axis_mask = 0;
                self.pointers.clear();
                self.menu_tap = None;
                self.menu_button_pointer = None;
                self.quick_menu_selected = 0;
                self.first_guest_frame_pending = true;
                self.screen = Screen::Game;
            }
            Err(error) => {
                self.leave_game();
                self.library
                    .set_status(format!("Não foi possível reiniciar: {error}"));
            }
        }
    }

    /// Library taps act on release so a scroll gesture does not launch a game.
    fn update_library_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.library_tap = Some((x.round() as i32, y.round() as i32));
                self.library_touch_moved = false;
            }
            return;
        }
        // The Home shelf follows the finger while it drags sideways.
        if let (Some((down_x, down_y)), Some((_, &(x, y)))) =
            (self.library_tap, self.pointers.iter().next())
        {
            let (dx, dy) = (x - down_x as f32, y - down_y as f32);
            if self.library_touch_moved
                && dx.abs() > dy.abs()
                && self.width > self.height
                && self.library.page() == library::LibraryPage::Home
            {
                self.library
                    .set_shelf_drag(-dx / shelf_card_pixels(self.width));
            }
        }
        if self.pointers.is_empty() {
            self.library.end_shelf_drag();
            let (_, &(last_x, last_y)) = previous.iter().next().expect("previous not empty");
            let moved_during_gesture = std::mem::replace(&mut self.library_touch_moved, false);
            if let Some((down_x, down_y)) = self.library_tap.take() {
                let up_x = last_x.round() as i32;
                let up_y = last_y.round() as i32;
                let dragged = up_y - down_y;
                // A mostly horizontal swipe scrolls shelves and grids sideways
                // instead of counting as a tap on the card under the finger.
                let horizontal = up_x - down_x;
                let slop = touch_drag_slop(self.width, self.height);
                if horizontal.abs() >= slop && horizontal.abs() > dragged.abs() {
                    let card_step = (shelf_card_pixels(self.width) as i32).max(1);
                    let mut steps = -((horizontal as f32 / card_step as f32).round() as i32);
                    if steps == 0 {
                        steps = -horizontal.signum();
                    }
                    self.library.move_selection_horizontal_responsive(
                        steps,
                        self.width,
                        self.height,
                    );
                    self.service_library_picker_requests();
                    return;
                }
                let portrait = self.height >= self.width;
                // Settings rows use the compact console-settings geometry
                // (54 logical units), not the taller game-library row height.
                // Keep the existing portrait/list gestures unchanged.
                let logical_row_height = if portrait {
                    58.0
                } else if self.library.page() == library::LibraryPage::Settings {
                    54.0
                } else {
                    94.0
                };
                let logical_width = if portrait { 400.0 } else { 1000.0 };
                let row_height = (self.width as f32 / logical_width * logical_row_height)
                    .round()
                    .max(12.0) as i32;
                if dragged.abs() >= slop {
                    let mut rows = -(dragged as f32 / row_height as f32).round() as i32;
                    if rows == 0 {
                        rows = -dragged.signum();
                    }
                    self.library
                        .move_selection_responsive(rows, self.width, self.height);
                } else if !moved_during_gesture {
                    match self
                        .library
                        .click_responsive_touch(up_x, up_y, self.width, self.height)
                    {
                        // On touch devices, one deliberate tap should launch a game.
                        // Desktop keeps the familiar select-then-Enter/double-click flow.
                        ClickResult::Activated | ClickResult::Selected => self.launch_selected(),
                        ClickResult::Ignored => {}
                    }
                }
            }
        }
        self.service_library_picker_requests();
    }

    /// Handles the two distinct picker requests raised by the shared Settings UI.
    fn service_library_picker_requests(&mut self) {
        if !matches!(self.screen, Screen::Library) {
            return;
        }
        if self.library.take_folder_picker_request() {
            self.open_folder_entry();
        } else if self.library.take_custom_wallpaper_picker_request() {
            self.open_wallpaper_folder_entry();
        }
    }

    /// Leaves the opening for the storage prompt or the library.
    fn finish_intro(&mut self) {
        self.screen =
            if self.storage_access == StorageAccess::Missing && !self.storage_prompt_dismissed {
                Screen::StorageAccess
            } else {
                Screen::Library
            };
    }

    /// Import Folder opens the local Rust directory browser after shared
    /// storage access is granted; path entry remains the compatibility fallback.
    fn open_folder_entry(&mut self) {
        match self.storage_access {
            StorageAccess::Missing => {
                self.storage_then_add_folder = true;
                self.storage_then_set_wallpaper = false;
                self.storage_prompt_selected = 1;
                self.screen = Screen::StorageAccess;
            }
            StorageAccess::Granted => self.open_folder_browser_for(FolderPickerPurpose::Library),
            StorageAccess::Unknown => self.library.begin_add_folder_path(),
        }
    }

    fn open_wallpaper_folder_entry(&mut self) {
        match self.storage_access {
            StorageAccess::Missing => {
                self.storage_then_add_folder = false;
                self.storage_then_set_wallpaper = true;
                self.storage_prompt_selected = 1;
                self.screen = Screen::StorageAccess;
                self.library
                    .set_status("LIBERE O ACESSO AOS ARQUIVOS PARA ESCOLHER UM PAPEL DE PAREDE");
            }
            StorageAccess::Granted | StorageAccess::Unknown => {
                self.open_folder_browser_for(FolderPickerPurpose::Wallpaper);
            }
        }
    }

    fn open_folder_browser_for(&mut self, purpose: FolderPickerPurpose) {
        let root = self
            .storage_root
            .clone()
            .unwrap_or_else(|| self.games_dir.clone());
        match FolderPickerState::open_deferred(root) {
            Ok(picker) => {
                let initial_directory = picker.current_path().to_path_buf();
                self.folder_picker = Some(picker);
                self.folder_picker_tap = None;
                self.folder_picker_purpose = purpose;
                self.reset_navigation();
                self.screen = Screen::FolderPicker;
                self.request_folder_picker_scan(initial_directory);
            }
            Err(error) => {
                if purpose == FolderPickerPurpose::Library {
                    self.library.begin_add_folder_path();
                    self.library.set_status(format!(
                        "NÃO FOI POSSÍVEL ABRIR O SELETOR: {error}. INFORME O CAMINHO."
                    ));
                } else {
                    self.library.set_status(format!(
                        "NÃO FOI POSSÍVEL ABRIR O SELETOR DE PAPEL DE PAREDE: {error}"
                    ));
                }
            }
        }
    }

    fn close_folder_browser(&mut self) {
        self.cancel_folder_wallpaper_load();
        self.folder_picker = None;
        if let Some(cancellation) = self.folder_picker_scan_cancel.take() {
            cancellation.store(true, Ordering::Relaxed);
        }
        self.folder_picker_scan_generation = self.folder_picker_scan_generation.wrapping_add(1);
        self.folder_picker_tap = None;
        self.folder_picker_purpose = FolderPickerPurpose::Library;
        self.reset_navigation();
        self.screen = Screen::Library;
    }

    fn move_folder_picker_selection(&mut self, delta: i32) {
        if let Some(picker) = self.folder_picker.as_mut() {
            picker.move_selection(delta, folder_picker_visible_rows(self.width, self.height));
        }
    }

    fn enter_folder_picker_selection(&mut self) {
        let target = self
            .folder_picker
            .as_ref()
            .and_then(FolderPickerState::selected_directory);
        if let Some(target) = target {
            self.request_folder_picker_scan(target);
        } else if let Some(picker) = self.folder_picker.as_mut() {
            picker.set_notice("NENHUMA SUBPASTA DISPONÍVEL");
        }
    }

    fn go_folder_picker_parent(&mut self) {
        let parent = self
            .folder_picker
            .as_ref()
            .and_then(FolderPickerState::parent_directory);
        match parent {
            Some(parent) => self.request_folder_picker_scan(parent),
            None => self.close_folder_browser(),
        }
    }

    fn activate_folder_picker_shortcut(&mut self, shortcut: FolderPickerShortcut) {
        let target = self.folder_picker.as_ref().map(|picker| {
            folder_picker_shortcut_target(&picker.root, self.folder_picker_purpose, shortcut)
        });
        if let Some(target) = target {
            self.request_folder_picker_scan(target);
        }
    }

    fn add_current_folder_to_library(&mut self) {
        let Some(path) = self
            .folder_picker
            .as_ref()
            .map(|picker| picker.current_path().to_path_buf())
        else {
            self.close_folder_browser();
            return;
        };

        if self.folder_picker_purpose == FolderPickerPurpose::Wallpaper {
            self.request_folder_wallpaper_load(path);
            return;
        }

        match self
            .library
            .add_scan_directory_recursive_deferred(path.clone())
        {
            Ok(Some(_config)) => {
                self.close_folder_browser();
                self.request_library_scan();
                self.library.set_status(format!(
                    "PASTA ADICIONADA: {} — LENDO EM SEGUNDO PLANO",
                    path.display()
                ));
            }
            Ok(None) => {
                // A folder can already be registered even when its previous scan
                // found no games (for example, before storage access was granted).
                // Selecting it again must retry discovery instead of trapping the
                // user in the picker with no way to refresh that root.
                self.close_folder_browser();
                self.request_library_scan();
                self.library.set_status(format!(
                    "PASTA JÁ CADASTRADA: {} — ATUALIZANDO A BIBLIOTECA",
                    path.display()
                ));
            }
            Err(error) => {
                if let Some(picker) = self.folder_picker.as_mut() {
                    picker.set_notice(format!("NÃO FOI POSSÍVEL SALVAR A PASTA: {error}"));
                }
            }
        }
    }

    fn update_folder_picker_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.folder_picker_tap = Some((x.round() as i32, y.round() as i32));
                self.folder_picker_touch_moved = false;
            }
            return;
        }
        if self.pointers.is_empty() {
            let moved_during_gesture =
                std::mem::replace(&mut self.folder_picker_touch_moved, false);
            let Some((end_x, end_y)) = previous.values().next().copied() else {
                self.folder_picker_tap = None;
                return;
            };
            let Some((start_x, start_y)) = self.folder_picker_tap.take() else {
                return;
            };
            let end_x = end_x.round() as i32;
            let end_y = end_y.round() as i32;
            let dragged_x = end_x - start_x;
            let dragged_y = end_y - start_y;
            let drag_threshold = touch_drag_slop(self.width, self.height);
            if dragged_x.abs() >= drag_threshold && dragged_x.abs() > dragged_y.abs() {
                // The directory list is vertical. A horizontal swipe is still a
                // gesture, not a tap on the row underneath the finger.
                return;
            }
            if dragged_y.abs() >= drag_threshold {
                let row_height = folder_picker_layout(self.width, self.height)
                    .map_or(28, |layout| layout.row_height) as f32;
                let mut rows = (-(dragged_y as f32) / row_height).round() as i32;
                if rows == 0 {
                    rows = -dragged_y.signum();
                }
                self.move_folder_picker_selection(rows);
                return;
            }

            if moved_during_gesture {
                return;
            }

            let hit = self.folder_picker.as_ref().and_then(|picker| {
                folder_picker_hit_test(self.width, self.height, end_x, end_y, picker)
            });
            match hit {
                Some(FolderPickerHit::Parent) => self.go_folder_picker_parent(),
                Some(FolderPickerHit::Shortcut(shortcut)) => {
                    self.activate_folder_picker_shortcut(shortcut);
                }
                Some(FolderPickerHit::Directory(index)) => {
                    if let Some(picker) = self.folder_picker.as_mut() {
                        picker.select(index);
                    }
                    self.enter_folder_picker_selection();
                }
                Some(FolderPickerHit::UseCurrent) => self.add_current_folder_to_library(),
                Some(FolderPickerHit::Cancel) => self.close_folder_browser(),
                None => {}
            }
        }
    }

    fn answer_storage_prompt(&mut self, allow: bool) {
        if allow {
            self.storage_request_pending = true;
            self.library
                .set_status("ATIVE O ACESSO A TODOS OS ARQUIVOS PARA O ACERIS");
            return;
        }
        self.storage_then_add_folder = false;
        self.storage_then_set_wallpaper = false;
        if !self.storage_prompt_dismissed {
            self.storage_prompt_dismissed = true;
            let _ = set_storage_flag(&self.games_dir, STORAGE_PROMPT_DISMISSED_KEY);
        }
        self.screen = Screen::Library;
        self.library
            .set_status("SEM ACESSO: USANDO SÓ A PASTA DO APLICATIVO");
    }

    fn update_storage_prompt_touch(&mut self, previous: &BTreeMap<i32, (f32, f32)>) {
        if previous.is_empty() {
            if let Some((&_id, &(x, y))) = self.pointers.iter().next() {
                self.menu_tap = Some((x.round() as i32, y.round() as i32));
            }
            return;
        }
        if self.pointers.is_empty() {
            let last = previous.values().next().copied();
            if let (Some(_start), Some((x, y))) = (self.menu_tap.take(), last)
                && let Some(index) = quick_menu::hit_test_confirmation(
                    self.width,
                    self.height,
                    x.round() as i32,
                    y.round() as i32,
                )
            {
                self.storage_prompt_selected = index;
                self.answer_storage_prompt(index == 1);
            }
        }
    }

    /// Records the host's shared-storage permission check.
    ///
    /// On the first grant the public `Aceris/games` folder is created and
    /// added to the library once; later removals by the user are respected.
    pub fn set_storage_access(&mut self, granted: bool, root: Option<PathBuf>) {
        let previous = self.storage_access;
        if root.is_some() {
            self.storage_root = root;
        }
        self.storage_access = if granted {
            StorageAccess::Granted
        } else {
            StorageAccess::Missing
        };
        if granted && previous != StorageAccess::Granted {
            self.adopt_shared_games_folder();
            if matches!(self.screen, Screen::StorageAccess) {
                self.screen = Screen::Library;
            }
            let set_wallpaper = std::mem::take(&mut self.storage_then_set_wallpaper);
            let add_folder = std::mem::take(&mut self.storage_then_add_folder);
            if set_wallpaper {
                self.open_folder_browser_for(FolderPickerPurpose::Wallpaper);
            } else if add_folder {
                self.open_folder_browser_for(FolderPickerPurpose::Library);
            }
        } else if !granted
            && previous == StorageAccess::Unknown
            && !self.storage_prompt_dismissed
            && matches!(self.screen, Screen::Library)
        {
            self.storage_prompt_selected = 1;
            self.screen = Screen::StorageAccess;
        }
    }

    /// True once after the user chose "Permitir"; the host then opens the
    /// Android permission screen.
    pub fn take_storage_access_request(&mut self) -> bool {
        std::mem::take(&mut self.storage_request_pending)
    }

    /// The public games folder, `<shared storage>/Aceris/games`.
    pub fn shared_games_folder(&self) -> Option<PathBuf> {
        self.storage_root
            .as_ref()
            .map(|root| root.join("Aceris").join("games"))
    }

    /// The guest-visible SDMC root, `<shared storage>/Aceris/sdmc`.
    pub fn shared_sdmc_folder(&self) -> Option<PathBuf> {
        self.storage_root
            .as_ref()
            .map(|root| root.join("Aceris").join("sdmc"))
    }

    fn adopt_shared_games_folder(&mut self) {
        let Some(folder) = self.shared_games_folder() else {
            return;
        };
        if let Some(sdmc_folder) = self.shared_sdmc_folder() {
            if fs::create_dir_all(sdmc_folder.join("3ds")).is_err() {
                self.library
                    .set_status("NÃO FOI POSSÍVEL CRIAR A PASTA ACERIS/SDMC/3DS");
            }
        }
        if storage_flag(&self.games_dir, SHARED_GAMES_FOLDER_ADDED_KEY) {
            // Access may have been regranted; refresh without blocking the UI.
            self.request_library_scan();
            return;
        }
        if fs::create_dir_all(&folder).is_err() {
            self.library
                .set_status("NÃO FOI POSSÍVEL CRIAR A PASTA ACERIS/GAMES");
            return;
        }
        match self.library.add_scan_directory_deferred(&folder) {
            Ok(_) => {
                let _ = set_storage_flag(&self.games_dir, SHARED_GAMES_FOLDER_ADDED_KEY);
                self.request_library_scan();
                self.library.set_status(format!(
                    "JOGOS EM {} — ATUALIZANDO A BIBLIOTECA",
                    folder.display()
                ));
            }
            Err(_) => self
                .library
                .set_status("NÃO FOI POSSÍVEL ADICIONAR A PASTA ACERIS/GAMES"),
        }
    }

    fn launch_selected(&mut self) {
        if self.library.page() == library::LibraryPage::Settings {
            self.request_library_scan();
            return;
        }
        let Some(entry) = self.library.selected_entry() else {
            self.library.set_status("Nenhum jogo na pasta.");
            return;
        };
        let path = entry.path.clone();
        let file_size = fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("unknown");
        app_log_info(&format!(
            "GAME_LOAD_BEGIN format={extension} bytes={file_size}"
        ));

        let system_started = Instant::now();
        app_log_info("GAME_LOAD_SYSTEM_BEGIN");
        let mut system = System::new();
        #[cfg(target_os = "android")]
        self.install_pica_vertex_compute_template(&mut system);
        app_log_info(&format!(
            "GAME_LOAD_SYSTEM_READY elapsed_ms={}",
            system_started.elapsed().as_millis()
        ));
        system.enable_guest_gpu_rendering();
        system.set_lenient_unimplemented_commands(true);
        system.set_simulate_headphones_plugged(self.library.simulate_headphones_plugged());
        if self.library.performance_mode() {
            // Opt-in "Desempenho" mode chosen in Settings; never a default.
            if let Err(error) = system.set_fast_memory(true) {
                self.library
                    .set_status(format!("Modo desempenho indisponível: {error}"));
            }
        }
        let save_name = path.file_name().unwrap_or_default().to_os_string();
        let save_directory = self.games_dir.join("saves").join(save_name);
        if let Err(error) = fs::create_dir_all(&save_directory) {
            self.library.set_status(format!("Não foi possível criar os dados do jogo: {error}"));
            return;
        }
        system.set_storage_root(save_directory.clone());
        if self.storage_access == StorageAccess::Granted {
            if let Some(sdmc_folder) = self.shared_sdmc_folder() {
                let _ = system.set_sdmc_root(sdmc_folder);
            }
        }
        self.active_image_identity = None;

        let load_started = Instant::now();
        app_log_info("GAME_LOAD_EXECUTABLE_BEGIN");
        let settings_directory = self.games_dir.join(".aceris");
        let crypto = match UserCryptoConfig::load_from_user_directory(&settings_directory) {
            Ok(crypto) => crypto,
            Err(error) => {
                app_log_info(&format!(
                    "GAME_LOAD_FAILED stage=crypto_config error={error}"
                ));
                self.library.set_status(format!(
                    "Não foi possível ler as chaves do usuário: {error}"
                ));
                return;
            }
        };
        match system
            .load_executable_source_with_crypto_config(&PathImageSource::new(&path), &crypto)
        {
            Ok(format) => {
                #[cfg(target_os = "android")]
                let stored_core_options = system
                    .game_identity()
                    .map(|identity| AzaharCoreOptionsStore::load(&settings_directory, identity))
                    .unwrap_or_default();
                if let Err(error) = system.load_azahar_game_default_with_options(
                    &path,
                    &settings_directory,
                    &save_directory,
                    Some(&stored_core_options),
                ) {
                    app_log_info(&format!("AZAHAR_LOAD_FAILED error={error}"));
                    self.library.set_status(format!(
                        "Não foi possível iniciar o núcleo Azahar: {error}"
                    ));
                    return;
                }
                #[cfg(target_os = "android")]
                app_log_info("AZAHAR_CORE_ACTIVE");
                let restored = stored_core_options.apply_to_system(&system);
                if restored > 0 {
                    app_log_info(&format!("AZAHAR_OPTIONS_RESTORED count={restored}"));
                }

                let cheat_store = CheatStore::new(&settings_directory);
                match system.load_cheats_for_current_game(&cheat_store) {
                    Ok(count) if count > 0 => {
                        app_log_info(&format!("GAME_CHEATS_LOADED count={count}"));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        app_log_info(&format!("GAME_CHEATS_LOAD_FAILED error={error}"));
                        self.library.set_status(format!(
                            "Não foi possível carregar os cheats locais: {error}"
                        ));
                    }
                }
                let game_identity = system.game_identity();
                app_log_info(&format!(
                    "GAME_LOAD_EXECUTABLE_READY format={format:?} title_id={game_identity:?} elapsed_ms={}",
                    load_started.elapsed().as_millis()
                ));
                self.gamepad_mapping =
                    GamepadMapping::load_for_context(&settings_directory, None, game_identity);
                self.gamepad_axis_settings =
                    GamepadAxisSettings::load_for_context(&settings_directory, None, game_identity);
                self.library.set_active_game_identity(game_identity);
                self.library.mark_launched(&path);
                // Full-file SHA-256 is save-state metadata, not a boot requirement.
                // Avoid reading every byte of a large CIA/CCI on the render/input thread.
                self.active_image_identity = None;
                self.system = Some(system);
                self.current_game_path = Some(path);
                self.key_mask = 0;
                self.gamepad_button_mask = 0;
                self.gamepad_trigger_axis_mask = 0;
                self.quick_menu_selected = 0;
                self.turbo_percent = 0;
                self.first_guest_frame_pending = true;
                self.screen = Screen::Game;
                app_log_info("GAME_LOAD_SESSION_ACTIVE");
                self.apply_game_input();
            }
            Err(error) => {
                app_log_info(&format!(
                    "GAME_LOAD_FAILED stage=executable elapsed_ms={} error={error}",
                    load_started.elapsed().as_millis()
                ));
                self.library
                    .set_status(format!("Não foi possível carregar: {error}"));
            }
        }
    }

    fn game_diagnostic(&self) -> Option<String> {
        let system = self.system.as_ref()?;
        if let Some(message) = system.azahar_message() {
            return Some(message.to_owned());
        }
        let requests = system.unhandled_requests();
        requests
            .iter()
            .find(|request| request.starts_with("srv:GetServiceHandle"))
            .or_else(|| requests.first())
            .cloned()
    }

    fn leave_game(&mut self) {
        let diagnostic = self.game_diagnostic();
        self.system = None;
        self.active_image_identity = None;
        self.library.set_active_game_identity(None);
        self.current_game_path = None;
        self.first_guest_frame_pending = false;
        self.audio.clear();
        self.key_mask = 0;
        self.gamepad_button_mask = 0;
        self.gamepad_trigger_axis_mask = 0;
        self.pointers.clear();
        self.menu_tap = None;
        self.menu_button_pointer = None;
        self.quick_menu_selected = 0;
        self.confirmation_selected = 0;
        self.screen = Screen::Library;
        if let Some(diagnostic) = diagnostic {
            self.library
                .set_status(format!("Diagnóstico HLE: {diagnostic}"));
        }
    }
}

fn write_screenshot_rgba8(
    directory: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<PathBuf, String> {
    let encoded = aceris_core::video::png::encode_rgba8(width as usize, height as usize, rgba)
        .ok_or_else(|| "dimensões ou buffer RGBA inválidos".to_string())?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = directory.join(format!("aceris-{timestamp}.png"));
    fs::write(&path, encoded).map_err(|error| error.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod screenshot_tests {
    use super::*;

    #[test]
    fn physical_gamepad_left_stick_navigates_home_rail_with_edge_triggering() {
        let directory =
            std::env::temp_dir().join(format!("aceris-home-stick-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let settings_directory = directory.join(".aceris");
        fs::create_dir_all(&settings_directory)
            .expect("temporary launcher settings directory should be creatable");
        fs::write(
            settings_directory.join("ui_preferences_v1.txt"),
            "ACERIS_UI_PREFERENCES_V1\nlanguage=pt-BR\ntheme=aceris\nmotion=false\nwallpaper=false\nfont=inter\n",
        )
        .expect("test launcher preferences should be writable");
        let mut app = App::new(&directory);
        app.resize(1000, 600);
        app.screen = Screen::Library;
        assert_eq!(app.library.page(), library::LibraryPage::Home);

        let initial = app.library.render_responsive(1000, 600);
        assert!(app.set_gamepad_axes(0.0, -0.8));
        // Send the held-state sample immediately. Rendering a full screenshot
        // between samples can exceed the 420 ms repeat delay on slower CI hosts.
        assert!(app.set_gamepad_axes(0.0, -0.8));
        let focused_rail = app.library.render_responsive(1000, 600);
        let held = app.library.render_responsive(1000, 600);
        assert_ne!(
            focused_rail, initial,
            "stick up should move focus from the game shelf to the navigation rail"
        );
        assert_eq!(
            held, focused_rail,
            "a held stick must not repeat before the configured repeat delay"
        );

        assert!(app.set_gamepad_axes(0.0, 0.0));
        assert!(app.set_gamepad_axes(0.0, 0.8));
        let next_rail_item = app.library.render_responsive(1000, 600);
        assert_ne!(
            next_rail_item, held,
            "a new stick press should move down to the next rail destination"
        );

        assert!(app.set_gamepad_axes(0.0, 0.0));
        assert!(app.set_gamepad_axes(0.8, 0.0));
        let focused_games = app.library.render_responsive(1000, 600);
        assert_ne!(
            focused_games, next_rail_item,
            "stick right should return focus to the game collection"
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn physical_gamepad_capture_moves_selected_destination_to_pressed_button() {
        let directory =
            std::env::temp_dir().join(format!("aceris-gamepad-capture-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let mut app = App::new(&directory);
        app.system = Some(System::new());
        app.begin_gamepad_mapping_editor();
        app.start_gamepad_mapping_capture();
        assert!(app.gamepad_mapping_capture);
        assert!(app.gamepad_key(97, true));
        assert!(!app.gamepad_mapping_capture);
        assert_eq!(app.gamepad_mapping_selected, GamepadControl::East as usize);
        assert_eq!(app.gamepad_mapping.target(GamepadControl::South), None);
        assert_eq!(
            app.gamepad_mapping.target(GamepadControl::East),
            Some(aceris_core::input_mapping::PadButton::A)
        );
        let saved = GamepadMapping::load_global(&directory.join(".aceris"));
        assert_eq!(
            saved.target(GamepadControl::East),
            Some(aceris_core::input_mapping::PadButton::A)
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn physical_gamepad_editor_saves_global_mapping_and_restores_effective_mapping() {
        let directory =
            std::env::temp_dir().join(format!("aceris-gamepad-editor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let mut app = App::new(&directory);
        app.system = Some(System::new());
        app.begin_gamepad_mapping_editor();
        assert!(app.gamepad_mapping_editor);
        app.cycle_gamepad_mapping_target(1);
        assert_eq!(
            app.gamepad_mapping.target(GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::B)
        );
        app.finish_gamepad_mapping_editor();
        assert!(!app.gamepad_mapping_editor);
        let saved = GamepadMapping::load_global(&directory.join(".aceris"));
        assert_eq!(
            saved.target(GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::B)
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn physical_gamepad_axis_editor_persists_global_inversion_and_sensitivity() {
        let directory =
            std::env::temp_dir().join(format!("aceris-axis-editor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let mut app = App::new(&directory);
        app.system = Some(System::new());
        app.begin_gamepad_mapping_editor();
        app.gamepad_axis_editor = true;
        app.toggle_gamepad_axis_invert_x();
        app.toggle_gamepad_axis_invert_y();
        app.adjust_gamepad_axis_sensitivity(20);

        let saved = GamepadAxisSettings::load_global(&directory.join(".aceris"));
        assert!(saved.invert_x());
        assert!(saved.invert_y());
        assert_eq!(saved.sensitivity_percent(), 120);

        app.finish_gamepad_mapping_editor();
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn screenshot_writer_creates_a_valid_png_in_the_requested_directory() {
        let directory =
            std::env::temp_dir().join(format!("aceris-app-screenshot-{}", std::process::id()));
        let rgba = [255, 0, 0, 255];
        let path = write_screenshot_rgba8(&directory, 1, 1, &rgba).unwrap();
        let encoded = fs::read(&path).unwrap();

        assert_eq!(
            &encoded[..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert_eq!(&encoded[16..24], &[0, 0, 0, 1, 0, 0, 0, 1]);
        fs::remove_dir_all(directory).unwrap();
    }
}

pub const AKEYCODE_BACK: i32 = 4;
const AKEYCODE_ESCAPE: i32 = 111;
const AKEYCODE_ENTER: i32 = 66;
const AKEYCODE_DEL: i32 = 67;
const AKEYCODE_BUTTON_L2: i32 = 104;
const AKEYCODE_BUTTON_R2: i32 = 105;

pub fn gamepad_control_from_android_keycode(code: i32) -> Option<GamepadControl> {
    Some(match code {
        19 => GamepadControl::DPadUp,
        20 => GamepadControl::DPadDown,
        21 => GamepadControl::DPadLeft,
        22 => GamepadControl::DPadRight,
        96 => GamepadControl::South,
        97 => GamepadControl::East,
        99 => GamepadControl::North,
        100 => GamepadControl::West,
        102 => GamepadControl::LeftShoulder,
        103 => GamepadControl::RightShoulder,
        AKEYCODE_BUTTON_L2 => GamepadControl::LeftTrigger,
        AKEYCODE_BUTTON_R2 => GamepadControl::RightTrigger,
        108 => GamepadControl::Start,
        109 => GamepadControl::Select,
        _ => return None,
    })
}

/// Maps an Android key code to a front-end button bit (`frontend::buttons`).
///
/// D-pad and gamepad buttons only; letters are left to the system.
pub fn pad_from_android_keycode(code: i32) -> Option<u32> {
    use frontend::buttons as bit;
    Some(match code {
        19 => bit::UP,
        20 => bit::DOWN,
        21 => bit::LEFT,
        22 => bit::RIGHT,
        96 => bit::A,  // BUTTON_A
        97 => bit::B,  // BUTTON_B
        99 => bit::X,  // BUTTON_X
        100 => bit::Y, // BUTTON_Y
        102 => bit::L, // BUTTON_L1
        103 => bit::R, // BUTTON_R1
        108 => bit::START,
        109 => bit::SELECT,
        _ => return None,
    })
}

fn gamepad_trigger_control_mask(left: f32, right: f32) -> u16 {
    let is_pressed = |value: f32| value.is_finite() && value.clamp(0.0, 1.0) >= 0.5;
    (if is_pressed(left) {
        GamepadControl::LeftTrigger.bit()
    } else {
        0
    }) | (if is_pressed(right) {
        GamepadControl::RightTrigger.bit()
    } else {
        0
    })
}

#[cfg(test)]
mod gamepad_axis_tests {
    use super::*;
    use aceris_core::input::gamepad_axes_to_circle_pad;

    #[test]
    fn android_gamepad_keycodes_map_to_standardized_controls() {
        assert_eq!(
            gamepad_control_from_android_keycode(96),
            Some(GamepadControl::South)
        );
        assert_eq!(
            gamepad_control_from_android_keycode(19),
            Some(GamepadControl::DPadUp)
        );
        assert_eq!(
            gamepad_control_from_android_keycode(102),
            Some(GamepadControl::LeftShoulder)
        );
        assert_eq!(
            gamepad_control_from_android_keycode(AKEYCODE_BUTTON_L2),
            Some(GamepadControl::LeftTrigger)
        );
        assert_eq!(
            gamepad_control_from_android_keycode(AKEYCODE_BUTTON_R2),
            Some(GamepadControl::RightTrigger)
        );
        assert_eq!(
            gamepad_control_from_android_keycode(AKEYCODE_BUTTON_R2 + 1),
            None
        );
    }

    #[test]
    fn analog_trigger_axes_use_a_safe_digital_threshold() {
        assert_eq!(gamepad_trigger_control_mask(0.0, 0.0), 0);
        assert_eq!(gamepad_trigger_control_mask(0.49, 0.49), 0);
        assert_eq!(
            gamepad_trigger_control_mask(0.5, 0.0),
            GamepadControl::LeftTrigger.bit()
        );
        assert_eq!(
            gamepad_trigger_control_mask(0.0, 0.5),
            GamepadControl::RightTrigger.bit()
        );
        assert_eq!(
            gamepad_trigger_control_mask(1.0, 1.0),
            GamepadControl::LeftTrigger.bit() | GamepadControl::RightTrigger.bit()
        );
        assert_eq!(gamepad_trigger_control_mask(f32::NAN, f32::INFINITY), 0);
        assert_eq!(gamepad_trigger_control_mask(-1.0, -0.5), 0);
    }

    #[test]
    fn android_stick_uses_the_shared_radial_deadzone_mapping() {
        assert_eq!(gamepad_axes_to_circle_pad(0.0, 0.0, 16), (0, 0));
        assert_eq!(gamepad_axes_to_circle_pad(0.15, 0.0, 16), (0, 0));
        assert_eq!(
            gamepad_axes_to_circle_pad(1.0, 0.0, 16),
            (aceris_core::input::CIRCLE_PAD_LIMIT, 0)
        );
        assert_eq!(
            gamepad_axes_to_circle_pad(0.0, 1.0, 16),
            (0, aceris_core::input::CIRCLE_PAD_LIMIT)
        );
        assert_ne!(gamepad_axes_to_circle_pad(0.12, 0.12, 16), (0, 0));
    }
}

fn next_turbo_percent(current: u16) -> u16 {
    let index = TURBO_STEPS
        .iter()
        .position(|&step| step == current)
        .unwrap_or(0);
    TURBO_STEPS[(index + 1) % TURBO_STEPS.len()]
}

/// Best-effort text of a caught panic payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "causa desconhecida".to_string())
}

fn turbo_frame_count(percent: u16) -> usize {
    usize::from(percent / 100).max(1)
}

fn storage_flag(games_dir: &Path, key: &str) -> bool {
    fs::read_to_string(games_dir.join(".aceris").join(STORAGE_ACCESS_FILE))
        .is_ok_and(|text| text.lines().any(|line| line.trim() == format!("{key}=1")))
}

fn set_storage_flag(games_dir: &Path, key: &str) -> std::io::Result<()> {
    if storage_flag(games_dir, key) {
        return Ok(());
    }
    let directory = games_dir.join(".aceris");
    fs::create_dir_all(&directory)?;
    let path = directory.join(STORAGE_ACCESS_FILE);
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(key);
    text.push_str("=1\n");
    fs::write(path, text)
}

/// Samples rendered per opening frame before scaling to the surface.
const INTRO_PIXEL_BUDGET: f32 = 400.0 * 400.0;

fn resize_rgba_frame(frame: &mut Vec<u8>, width: u32, height: u32) -> bool {
    let Some(byte_len) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixel_count| pixel_count.checked_mul(4))
    else {
        frame.clear();
        return false;
    };
    if frame.capacity() < byte_len {
        let additional = byte_len.saturating_sub(frame.len());
        if frame.try_reserve_exact(additional).is_err() {
            frame.clear();
            return false;
        }
    }
    frame.resize(byte_len, 0);
    true
}

fn fill_opaque_black(pixels: &mut [u8]) {
    const OPAQUE_BLACK: [u8; 4] = [0, 0, 0, 0xFF];
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.copy_from_slice(&OPAQUE_BLACK);
    }
}

fn reset_black_frame(frame: &mut Vec<u8>, width: u32, height: u32) -> bool {
    if !resize_rgba_frame(frame, width, height) {
        return false;
    }
    fill_opaque_black(frame);
    true
}

/// Clears only the parts of the host frame that are not overwritten by LCD blits.
///
/// The two screen rectangles are merged per row, so reused pixels cannot leak
/// through the gutter, letterboxing, or portrait/landscape margins.
fn reset_frame_background(
    frame: &mut Vec<u8>,
    width: u32,
    height: u32,
    screens: [ScreenRect; 2],
) -> bool {
    if !resize_rgba_frame(frame, width, height) {
        return false;
    }
    if width == 0 || height == 0 {
        return true;
    }

    let width_pixels = width as usize;
    let width_bound = i64::from(width);
    for row in 0..height as usize {
        let y = row as i64;
        let mut ranges = [(0usize, 0usize); 2];
        let mut range_count = 0usize;

        for screen in screens {
            let top = i64::from(screen.y);
            let bottom = top + i64::from(screen.height);
            if y < top || y >= bottom {
                continue;
            }

            let start = i64::from(screen.x).clamp(0, width_bound) as usize;
            let end =
                (i64::from(screen.x) + i64::from(screen.width)).clamp(0, width_bound) as usize;
            if start < end {
                ranges[range_count] = (start, end);
                range_count += 1;
            }
        }

        if range_count == 2 && ranges[1].0 < ranges[0].0 {
            ranges.swap(0, 1);
        }

        let row_start = row * width_pixels * 4;
        let mut covered_until = 0usize;
        for &(start, end) in &ranges[..range_count] {
            if start > covered_until {
                let clear_start = row_start + covered_until * 4;
                let clear_end = row_start + start * 4;
                fill_opaque_black(&mut frame[clear_start..clear_end]);
            }
            covered_until = covered_until.max(end);
        }
        if covered_until < width_pixels {
            let clear_start = row_start + covered_until * 4;
            fill_opaque_black(&mut frame[clear_start..row_start + width_pixels * 4]);
        }
    }
    true
}

/// Nearest-neighbour blit of an RGBA `source` into `rect` of an RGBA `target`.
fn blit_scaled(
    target: &mut [u8],
    target_width: u32,
    source: &[u8],
    source_width: u32,
    source_height: u32,
    rect: ScreenRect,
) {
    if rect.width == 0 || rect.height == 0 || source_width == 0 || source_height == 0 {
        return;
    }
    let target_height = (target.len() / 4) as u32 / target_width.max(1);
    // Compute the nearest-neighbour horizontal step once, then advance it
    // with integer error accumulation instead of dividing for every pixel.
    let source_step = source_width / rect.width;
    let source_remainder = source_width % rect.width;
    for row in 0..rect.height {
        let y = rect.y + row as i32;
        if y < 0 || y as u32 >= target_height {
            continue;
        }
        let source_y = (row * source_height / rect.height).min(source_height - 1) as usize;
        let mut source_x = 0u32;
        let mut source_error = 0u32;
        for column in 0..rect.width {
            let x = rect.x + column as i32;
            if x >= 0 && (x as u32) < target_width {
                let from = (source_y * source_width as usize
                    + source_x.min(source_width - 1) as usize)
                    * 4;
                let to = (y as usize * target_width as usize + x as usize) * 4;
                target[to..to + 4].copy_from_slice(&source[from..from + 4]);
            }

            source_x += source_step;
            source_error += source_remainder;
            if source_error >= rect.width {
                source_x += 1;
                source_error -= rect.width;
            }
        }
    }
}

/// Composes both LCDs into an RGBA frame of the surface size.
#[cfg(test)]
pub fn compose_game(display: &DualScreenDisplay, width: u32, height: u32) -> Vec<u8> {
    let mut frame = Vec::new();
    let layout = compute_screen_layout(width, height, ORIENTATION_AUTO);
    compose_game_into(display, &layout, width, height, &mut frame);
    frame
}

/// Composes both LCDs into a reusable RGBA frame buffer.
fn compose_game_into(
    display: &DualScreenDisplay,
    layout: &ScreenLayout,
    width: u32,
    height: u32,
    frame: &mut Vec<u8>,
) -> bool {
    if !reset_frame_background(frame, width, height, [layout.top, layout.bottom]) {
        return false;
    }
    let mut draw = |surface: &ScreenSurface, rect: ScreenRect| {
        blit_scaled(
            frame,
            width,
            surface.pixels(),
            surface.width() as u32,
            surface.height() as u32,
            rect,
        );
    };
    draw(display.top_left(), layout.top);
    draw(display.bottom(), layout.bottom);
    true
}

/// Alpha-blends the virtual gamepad overlay onto an RGBA frame.
#[cfg(test)]
fn overlay_virtual_pad(frame: &mut [u8], width: u32, height: u32, pressed_mask: u32) {
    frontend::blend_virtual_pad_overlay_into(frame, width, height, ORIENTATION_AUTO, pressed_mask);
}

#[cfg(test)]
mod tests {
    #[test]
    fn pica_vertex_compute_config_is_explicitly_opt_in() {
        assert!(!pica_vertex_compute_enabled_from_config(""));
        assert!(!pica_vertex_compute_enabled_from_config("enabled=false\n"));
        assert!(pica_vertex_compute_enabled_from_config(
            "# test\nenabled = true # experimental\n"
        ));
        assert!(!pica_vertex_compute_enabled_from_config(
            "enabled=trueish\n"
        ));
    }

    use super::*;
    use aceris_core::video::ScreenTarget;
    use std::fs;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("aceris-{prefix}-{}-{sequence}", std::process::id()))
    }

    #[test]
    fn touch_drag_slop_scales_with_portrait_and_landscape_surface_width() {
        assert_eq!(touch_drag_slop(400, 800), 12);
        assert_eq!(touch_drag_slop(1080, 2400), 22);
        assert_eq!(touch_drag_slop(1000, 562), 12);
        assert_eq!(touch_drag_slop(2400, 1080), 19);
    }

    #[test]
    fn cancelled_library_gesture_does_not_activate_pending_tap() {
        let (mut app, dir) = app_with_games(1);
        finish_intro_now(&mut app);

        app.set_pointers(&[Pointer {
            id: 0,
            x: 120.0,
            y: 180.0,
        }]);
        assert!(app.library_tap.is_some());
        app.cancel_pointers();

        assert!(app.library_tap.is_none());
        assert!(app.pointers.is_empty());
        assert_eq!(*app.screen(), Screen::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn surface_resize_cancels_pending_library_touch() {
        let (mut app, dir) = app_with_games(1);
        finish_intro_now(&mut app);
        app.resize(1000, 600);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 150.0,
            y: 350.0,
        }]);
        assert!(app.library_tap.is_some());

        app.resize(800, 400);

        assert!(app.library_tap.is_none());
        assert!(app.pointers.is_empty());
        assert_eq!(*app.screen(), Screen::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cancelled_folder_picker_gesture_does_not_activate_pending_tap() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::FolderPicker;

        app.set_pointers(&[Pointer {
            id: 0,
            x: 120.0,
            y: 180.0,
        }]);
        assert!(app.folder_picker_tap.is_some());
        app.cancel_pointers();

        assert!(app.folder_picker_tap.is_none());
        assert!(app.pointers.is_empty());
        assert_eq!(*app.screen(), Screen::FolderPicker);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn library_drag_returning_to_origin_does_not_launch_game() {
        let (mut app, dir) = app_with_games(1);
        finish_intro_now(&mut app);
        app.resize(1000, 600);

        app.set_pointers(&[Pointer {
            id: 0,
            x: 150.0,
            y: 350.0,
        }]);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 220.0,
            y: 350.0,
        }]);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 150.0,
            y: 350.0,
        }]);
        app.set_pointers(&[]);

        assert_eq!(*app.screen(), Screen::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn folder_picker_drag_returning_to_origin_does_not_activate_directory() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::FolderPicker;
        app.resize(400, 800);

        app.set_pointers(&[Pointer {
            id: 0,
            x: 160.0,
            y: 180.0,
        }]);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 160.0,
            y: 240.0,
        }]);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 160.0,
            y: 180.0,
        }]);
        app.set_pointers(&[]);

        assert_eq!(*app.screen(), Screen::FolderPicker);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn horizontal_folder_picker_swipe_does_not_activate_a_row() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::FolderPicker;
        app.resize(400, 800);

        app.set_pointers(&[Pointer {
            id: 0,
            x: 120.0,
            y: 180.0,
        }]);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 180.0,
            y: 182.0,
        }]);
        app.set_pointers(&[]);

        assert_eq!(*app.screen(), Screen::FolderPicker);
        assert!(app.folder_picker_tap.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_cancels_pending_library_tap() {
        let (mut app, dir) = app_with_games(1);
        finish_intro_now(&mut app);

        app.set_pointers(&[Pointer {
            id: 0,
            x: 120.0,
            y: 180.0,
        }]);
        assert!(app.library_tap.is_some());
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 120.0,
                y: 180.0,
            },
            Pointer {
                id: 1,
                x: 240.0,
                y: 180.0,
            },
        ]);
        assert!(app.library_tap.is_none());

        // Lifting the remaining finger must not turn the gesture into a tap.
        app.set_pointers(&[]);
        assert_eq!(*app.screen(), Screen::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn landscape_library_multitouch_stays_cancelled_after_one_finger_lifts() {
        let (mut app, dir) = app_with_games(2);
        app.resize(1000, 562);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);

        let (x, y, width, height) = aceris_core::video::console_ui::geometry::card_rect(1, 562.0);
        let start = (x + width * 0.5, y + height * 0.5);
        touch(&mut app, start.0, start.1);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: start.0,
                y: start.1,
            },
            Pointer {
                id: 1,
                x: start.0 + 80.0,
                y: start.1,
            },
        ]);
        assert!(app.library_tap.is_none());

        // One finger lifts; the remaining finger moves onto the card. This
        // must not synthesize a fresh tap from the old multi-touch gesture.
        app.set_pointers(&[Pointer {
            id: 1,
            x: start.0 + 20.0,
            y: start.1,
        }]);
        app.set_pointers(&[]);
        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 0);
        assert!(app.library.status_message().is_none());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_cancels_pending_folder_picker_tap() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::FolderPicker;

        app.set_pointers(&[Pointer {
            id: 0,
            x: 120.0,
            y: 180.0,
        }]);
        assert!(app.folder_picker_tap.is_some());
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 120.0,
                y: 180.0,
            },
            Pointer {
                id: 1,
                x: 240.0,
                y: 180.0,
            },
        ]);
        assert!(app.folder_picker_tap.is_none());

        app.set_pointers(&[]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn audio_buffer_starts_empty_and_is_drained_by_take_audio() {
        let (mut app, dir) = app_with_games(0);
        assert!(app.take_audio().is_empty());
        app.audio.extend([1, 2, 3, 4]);
        assert_eq!(app.take_audio(), vec![1, 2, 3, 4]);
        assert!(app.take_audio().is_empty());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn app_loads_persisted_multi_folder_recursive_scan_config() {
        let (_initial_app, root) = app_with_games(1);
        let secondary = root.join("secondary");
        let nested = secondary.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("extra.cci"), b"not a valid image").unwrap();

        let mut config = library::LibraryScanConfig::single_directory(root.clone());
        assert!(config.add_directory(secondary));
        config.options.recursive = true;
        library::save_library_scan_config(&root.join(".aceris"), &config).unwrap();

        let app = App::new(&root);
        assert_eq!(app.library.entries().len(), 2);
        assert_eq!(app.library.scan_config().directories.len(), 2);
        assert!(app.library.scan_config().options.recursive);

        fs::remove_dir_all(root).ok();
    }

    fn app_with_games(count: usize) -> (App, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("aceris-app-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for index in 0..count {
            // Not a valid image: loading must fail cleanly.
            fs::write(dir.join(format!("game{index}.3dsx")), b"not a 3dsx").unwrap();
        }
        let mut app = App::new(&dir);
        app.resize(800, 960);
        (app, dir)
    }

    fn finish_intro_now(app: &mut App) {
        app.screen = Screen::Intro { frame: 0 };
        let mut frame = Vec::new();
        for _ in 0..intro::FRAME_COUNT {
            app.step_into(&mut frame);
        }
    }

    fn wait_for_folder_picker_scan(app: &mut App) {
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.folder_picker_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_folder_picker_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_folder_picker_scan();
        assert!(
            app.folder_picker_scan_receiver.is_none(),
            "folder-picker worker should finish before the test continues"
        );
    }

    #[test]
    fn missing_storage_access_prompts_after_the_opening_and_allow_requests_it() {
        let (mut app, dir) = app_with_games(0);
        let root = dir.join("shared");
        app.set_storage_access(false, Some(root.clone()));
        finish_intro_now(&mut app);
        assert_eq!(*app.screen(), Screen::StorageAccess);

        assert!(app.key(96, true), "A chooses the selected Permitir");
        assert!(app.take_storage_access_request());
        assert!(!app.take_storage_access_request(), "request is one-shot");
        assert_eq!(*app.screen(), Screen::StorageAccess);

        app.set_storage_access(true, None);
        assert_eq!(*app.screen(), Screen::Library);
        let folder = root.join("Aceris").join("games");
        assert!(folder.is_dir(), "public games folder is created");
        let sdmc = root.join("Aceris").join("sdmc");
        assert!(
            sdmc.join("3ds").is_dir(),
            "shared SDMC firmware folder is created"
        );
        assert_eq!(app.shared_sdmc_folder().as_deref(), Some(sdmc.as_path()));
        assert!(
            app.library
                .scan_config()
                .directories
                .iter()
                .any(|path| path.ends_with("Aceris/games"))
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_storage_state_goes_straight_to_the_library() {
        let (mut app, dir) = app_with_games(0);
        finish_intro_now(&mut app);
        assert_eq!(*app.screen(), Screen::Library);
        // A late "missing" report still asks once while on the library.
        app.set_storage_access(false, None);
        assert_eq!(*app.screen(), Screen::StorageAccess);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn not_now_is_remembered_across_launches() {
        let (mut app, dir) = app_with_games(0);
        app.set_storage_access(false, None);
        app.screen = Screen::StorageAccess;
        assert!(app.key(AKEYCODE_BACK, true));
        assert_eq!(*app.screen(), Screen::Library);
        assert!(!app.take_storage_access_request());

        let mut reopened = App::new(&dir);
        reopened.resize(800, 960);
        reopened.set_storage_access(false, None);
        finish_intro_now(&mut reopened);
        assert_eq!(*reopened.screen(), Screen::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn shared_folder_is_added_only_on_the_first_grant() {
        let (mut app, dir) = app_with_games(0);
        let root = dir.join("shared");
        app.set_storage_access(true, Some(root.clone()));
        let folder = root.join("Aceris").join("games");
        let _ = app.library.remove_scan_directory(&folder);
        let configured = app.library.scan_config().directories.len();

        let mut reopened = App::new(&dir);
        reopened.set_storage_access(true, Some(root));
        assert_eq!(
            reopened.library.scan_config().directories.len(),
            configured,
            "a folder the user removed is not added back"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn import_folder_without_access_asks_first_then_opens_directory_browser() {
        let (mut app, dir) = app_with_games(0);
        let root = dir.join("shared");
        fs::create_dir_all(&root).unwrap();
        app.set_storage_access(false, Some(root.clone()));
        app.screen = Screen::Library;
        app.storage_prompt_dismissed = true;
        app.open_folder_entry();
        assert_eq!(*app.screen(), Screen::StorageAccess);
        app.set_storage_access(true, None);
        assert_eq!(*app.screen(), Screen::FolderPicker);
        let expected_root = fs::canonicalize(&root).unwrap();
        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            expected_root.as_path()
        );
        assert!(!app.library.search_is_focused(), "path entry stays closed");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn folder_picker_lists_only_real_child_directories_and_stays_inside_its_root() {
        let (_app, dir) = app_with_games(0);
        let root = dir.join("folder-picker-root");
        let games = root.join("Games");
        let documents = root.join("Documents");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(&documents).unwrap();
        fs::write(root.join("not-a-folder.3dsx"), b"placeholder").unwrap();

        let mut picker = FolderPickerState::open(root.clone()).unwrap();
        let names: Vec<String> = picker
            .directories()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Documents".to_string(), "Games".to_string()]);
        assert!(!picker.can_go_parent());

        picker.select(1);
        assert!(picker.enter_selected().unwrap());
        let expected_games = fs::canonicalize(&games).unwrap();
        assert_eq!(picker.current_path(), expected_games.as_path());
        assert!(picker.can_go_parent());
        assert!(picker.go_parent().unwrap());
        let expected_root = fs::canonicalize(&root).unwrap();
        assert_eq!(picker.current_path(), expected_root.as_path());
        assert!(!picker.go_parent().unwrap());

        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn folder_picker_does_not_follow_directory_symlinks_outside_root() {
        use std::os::unix::fs::symlink;

        let (_app, dir) = app_with_games(0);
        let root = dir.join("folder-picker-safe-root");
        let outside = dir.join("folder-picker-outside");
        fs::create_dir_all(root.join("Visible")).unwrap();
        fs::create_dir_all(outside.join("Private")).unwrap();
        symlink(&outside, root.join("outside-link")).unwrap();

        let picker = FolderPickerState::open(root).unwrap();
        let names: Vec<String> = picker
            .directories()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Visible".to_string()]);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_folder_browser_adds_the_current_directory_to_the_library() {
        let (mut app, dir) = app_with_games(0);
        let root = dir.join("storage");
        let selected = root.join("Nintendo").join("3DS");
        let nested_game_folder = selected.join("Downloaded");
        fs::create_dir_all(&nested_game_folder).unwrap();
        let game_path = nested_game_folder.join("Pokemon.3ds");
        fs::write(&game_path, b"test game image").unwrap();
        app.set_storage_access(true, Some(root.clone()));
        app.screen = Screen::Library;
        app.open_folder_entry();
        assert_eq!(*app.screen(), Screen::FolderPicker);
        wait_for_folder_picker_scan(&mut app);

        let picker = app.folder_picker.as_mut().unwrap();
        let index = picker
            .directories()
            .iter()
            .position(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy() == "Nintendo")
            })
            .unwrap();
        picker.select(index);
        app.enter_folder_picker_selection();
        wait_for_folder_picker_scan(&mut app);

        let picker = app.folder_picker.as_mut().unwrap();
        let index = picker
            .directories()
            .iter()
            .position(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy() == "3DS")
            })
            .unwrap();
        picker.select(index);
        app.enter_folder_picker_selection();
        wait_for_folder_picker_scan(&mut app);

        let expected_selected = fs::canonicalize(&selected).unwrap();
        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            expected_selected.as_path()
        );
        app.add_current_folder_to_library();
        assert_eq!(*app.screen(), Screen::Library);
        assert!(
            app.library
                .scan_config()
                .directories
                .iter()
                .any(|path| path == &expected_selected)
        );

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.library_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_library_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_library_scan();
        assert!(
            app.library_scan_receiver.is_none(),
            "the selected folder scan should finish in the background"
        );
        assert_eq!(
            app.library.entries().len(),
            1,
            "a supported game image in a nested selected folder must appear in the library"
        );
        assert_eq!(
            app.library.entries()[0].path,
            fs::canonicalize(game_path).unwrap()
        );

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_folder_browser_reselecting_a_registered_folder_restarts_the_library_scan() {
        let (mut app, dir) = app_with_games(0);
        let selected = dir.join("storage").join("Games");
        fs::create_dir_all(&selected).unwrap();
        fs::write(selected.join("Pokemon.3ds"), b"not a valid game image").unwrap();

        app.library
            .add_scan_directory_recursive_deferred(selected.clone())
            .unwrap()
            .expect("the initial folder registration should be new");
        app.folder_picker = Some(FolderPickerState::open(selected).unwrap());
        app.folder_picker_purpose = FolderPickerPurpose::Library;
        app.screen = Screen::FolderPicker;

        app.add_current_folder_to_library();

        assert_eq!(*app.screen(), Screen::Library);
        assert!(
            app.library_scan_receiver.is_some(),
            "reselecting an existing folder must start a fresh background scan"
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.library_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_library_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_library_scan();
        assert!(
            app.library_scan_receiver.is_none(),
            "the replacement scan should finish without blocking the app"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_picker_selection_scrolls_multiple_rows_and_clamps_at_the_edges() {
        let (_app, dir) = app_with_games(0);
        let root = dir.join("folder-picker-scroll");
        for index in 0..8 {
            fs::create_dir_all(root.join(format!("Folder-{index}"))).unwrap();
        }

        let mut picker = FolderPickerState::open(root).unwrap();
        picker.move_selection(6, 3);
        assert_eq!(picker.selected, 6);
        assert_eq!(picker.first_visible(), 4);

        picker.move_selection(-4, 3);
        assert_eq!(picker.selected, 2);
        assert_eq!(picker.first_visible(), 2);

        picker.move_selection(-20, 3);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.first_visible(), 0);

        picker.move_selection(20, 3);
        assert_eq!(picker.selected, 7);
        assert_eq!(picker.first_visible(), 5);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_folder_browser_renders_a_landscape_overlay() {
        let (mut app, dir) = app_with_games(0);
        let root = dir.join("storage");
        fs::create_dir_all(root.join("Games")).unwrap();
        app.set_storage_access(true, Some(root));
        app.screen = Screen::Library;
        app.open_folder_entry();
        app.resize(800, 360);

        let mut frame = Vec::new();
        app.step_into(&mut frame);
        assert_eq!(frame.len(), 800 * 360 * 4);
        assert_eq!(*app.screen(), Screen::FolderPicker);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn turbo_cycles_through_speeds_and_back_to_off() {
        assert_eq!(next_turbo_percent(0), 200);
        assert_eq!(next_turbo_percent(200), 300);
        assert_eq!(next_turbo_percent(300), 400);
        assert_eq!(next_turbo_percent(400), 0);
        assert_eq!(next_turbo_percent(150), 200);
        assert_eq!(turbo_frame_count(0), 1);
        assert_eq!(turbo_frame_count(200), 2);
        assert_eq!(turbo_frame_count(400), 4);
    }

    #[test]
    fn turbo_menu_item_updates_label_and_indicator() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        assert_eq!(app.turbo_label(), "TURBO: DESLIGADO");
        app.quick_menu_selected = quick_menu::ACTION_TURBO;
        app.activate_game_menu_action();
        assert_eq!(app.turbo_percent, 200);
        assert_eq!(app.turbo_label(), "TURBO: 200%");

        let original = [0u8, 0, 0, 255].repeat(400 * 800);
        let mut frame = original.clone();
        app.render_turbo_indicator(&mut frame);
        assert_ne!(frame, original);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn storage_prompt_renders_over_the_library() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::StorageAccess;
        let mut frame = Vec::new();
        app.step_into(&mut frame);
        assert_eq!(frame.len(), 800 * 960 * 4);
        fs::remove_dir_all(dir).ok();
    }

    fn touch_point_for_quick_menu_action(width: u32, height: u32, expected: usize) -> (i32, i32) {
        for y in (0..height as i32).step_by(4) {
            for x in (0..width as i32).step_by(4) {
                if quick_menu::hit_test(width, height, x, y) == Some(expected) {
                    return (x, y);
                }
            }
        }
        panic!("quick-menu action {expected} has no touch target");
    }

    fn touch_point_for_confirmation_action(width: u32, height: u32, expected: usize) -> (i32, i32) {
        for y in (0..height as i32).step_by(4) {
            for x in (0..width as i32).step_by(4) {
                if quick_menu::hit_test_confirmation(width, height, x, y) == Some(expected) {
                    return (x, y);
                }
            }
        }
        panic!("confirmation action {expected} has no touch target");
    }

    fn touch(app: &mut App, x: f32, y: f32) {
        app.set_pointers(&[Pointer { id: 0, x, y }]);
    }

    fn release(app: &mut App) {
        app.set_pointers(&[]);
    }

    #[test]
    fn recycled_audio_buffer_keeps_capacity_between_frames() {
        let (mut app, dir) = app_with_games(0);
        app.audio.reserve_exact(64);
        let capacity = app.audio.capacity();
        app.audio.extend([1, 2, 3, 4]);

        let samples = app.take_audio();
        assert_eq!(samples, [1, 2, 3, 4]);
        app.recycle_audio_buffer(samples);

        assert!(app.audio.is_empty());
        assert_eq!(app.audio.capacity(), capacity);
        app.audio.extend([5, 6]);
        let samples = app.take_audio();
        assert_eq!(samples, [5, 6]);
        app.recycle_audio_buffer(samples);
        assert_eq!(app.audio.capacity(), capacity);
        fs::remove_dir_all(dir).ok();
    }

    fn reference_blit_scaled(
        target: &mut [u8],
        target_width: u32,
        source: &[u8],
        source_width: u32,
        source_height: u32,
        rect: ScreenRect,
    ) {
        if rect.width == 0 || rect.height == 0 || source_width == 0 || source_height == 0 {
            return;
        }
        let target_height = (target.len() / 4) as u32 / target_width.max(1);
        for row in 0..rect.height {
            let y = rect.y + row as i32;
            if y < 0 || y as u32 >= target_height {
                continue;
            }
            let source_y = (row * source_height / rect.height).min(source_height - 1) as usize;
            for column in 0..rect.width {
                let x = rect.x + column as i32;
                if x < 0 || x as u32 >= target_width {
                    continue;
                }
                let source_x = (column * source_width / rect.width).min(source_width - 1) as usize;
                let from = (source_y * source_width as usize + source_x) * 4;
                let to = (y as usize * target_width as usize + x as usize) * 4;
                target[to..to + 4].copy_from_slice(&source[from..from + 4]);
            }
        }
    }

    #[test]
    fn incremental_blit_matches_the_reference_for_scaled_and_clipped_rectangles() {
        for (source_width, source_height) in [(2, 3), (3, 2), (5, 4)] {
            let source = (0..source_width as usize * source_height as usize)
                .flat_map(|index| {
                    let value = (index as u8).wrapping_mul(17);
                    [value, value.wrapping_add(1), value.wrapping_add(2), 255]
                })
                .collect::<Vec<_>>();
            for rect_width in [1, 2, 3, 4, 5, 6, 7] {
                for rect_height in [1, 2, 3, 5, 6] {
                    let rect = ScreenRect {
                        x: -2,
                        y: 1,
                        width: rect_width,
                        height: rect_height,
                    };
                    let mut expected = vec![0xA5; 9 * 7 * 4];
                    let mut actual = expected.clone();
                    reference_blit_scaled(
                        &mut expected,
                        9,
                        &source,
                        source_width,
                        source_height,
                        rect,
                    );
                    blit_scaled(&mut actual, 9, &source, source_width, source_height, rect);
                    assert_eq!(
                        actual, expected,
                        "source={source_width}x{source_height}, rect={rect_width}x{rect_height}"
                    );
                }
            }
        }
    }

    #[test]
    fn intro_plays_to_the_end_then_shows_the_library() {
        let (mut app, dir) = app_with_games(0);
        let first = app.step();
        assert_eq!(first.len(), 800 * 960 * 4);
        assert!(matches!(app.screen(), Screen::Intro { frame: 1 }));
        for _ in 1..intro::FRAME_COUNT {
            app.step();
        }
        assert!(matches!(app.screen(), Screen::Library));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn step_into_reuses_the_surface_frame_allocation() {
        let (mut app, dir) = app_with_games(0);
        let mut frame = Vec::new();
        app.step_into(&mut frame);
        let allocation = frame.as_ptr();
        let capacity = frame.capacity();
        for _ in 0..8 {
            app.step_into(&mut frame);
        }
        assert_eq!(frame.len(), 800 * 960 * 4);
        assert_eq!(frame.as_ptr(), allocation);
        assert_eq!(frame.capacity(), capacity);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn any_touch_or_pad_key_skips_the_intro() {
        let (mut app, dir) = app_with_games(0);
        touch(&mut app, 10.0, 10.0);
        assert!(matches!(app.screen(), Screen::Library));
        let (mut app, dir2) = app_with_games(0);
        assert!(app.key(96, true));
        assert!(matches!(app.screen(), Screen::Library));
        fs::remove_dir_all(dir).ok();
        fs::remove_dir_all(dir2).ok();
    }

    #[test]
    fn surface_without_size_produces_no_frame() {
        let dir = std::env::temp_dir();
        let mut app = App::new(&dir.join("aceris-no-such-games-dir"));
        assert!(app.step().is_empty());
    }

    #[test]
    fn one_library_tap_attempts_to_launch_the_selected_homebrew() {
        let (mut app, dir) = app_with_games(2);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Homebrew);

        // The responsive portrait layout starts cards at logical y=250.
        // A single tap on the second card must attempt to load it.
        touch(&mut app, 100.0, 328.0 * 2.0);
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 1);
        assert!(app.library.status_message().is_some());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn one_landscape_home_tap_attempts_to_launch_the_selected_homebrew() {
        let (mut app, dir) = app_with_games(2);
        app.resize(1000, 562);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);

        // Android remains landscape: tap the second visible home shelf card.
        let (x, y, width, height) = aceris_core::video::console_ui::geometry::card_rect(1, 562.0);
        touch(&mut app, x + width * 0.5, y + height * 0.5);
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 1);
        assert!(app.library.status_message().is_some());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn landscape_resize_cancels_a_pending_library_tap() {
        let (mut app, dir) = app_with_games(2);
        app.resize(1000, 562);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);

        let (x, y, width, height) = aceris_core::video::console_ui::geometry::card_rect(1, 562.0);
        touch(&mut app, x + width * 0.5, y + height * 0.5);
        assert!(app.library_tap.is_some());

        // A surface resize invalidates the original finger coordinates.
        app.resize(1001, 562);
        assert!(app.library_tap.is_none());
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 0);
        assert!(app.library.status_message().is_none());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn landscape_drag_that_returns_to_start_does_not_become_a_tap() {
        let (mut app, dir) = app_with_games(2);
        app.resize(1000, 562);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);

        let (x, y, width, height) = aceris_core::video::console_ui::geometry::card_rect(1, 562.0);
        let start = (x + width * 0.5, y + height * 0.5);
        touch(&mut app, start.0, start.1);
        touch(&mut app, start.0 + 16.0, start.1);
        assert!(app.library_touch_moved);

        // Returning to the original point must not turn a drag into a launch tap.
        touch(&mut app, start.0, start.1);
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 0);
        assert!(app.library.status_message().is_none());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn landscape_vertical_swipe_on_home_navigates_without_launching() {
        let (mut app, dir) = app_with_games(2);
        app.resize(1000, 562);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);

        let (x, y, width, height) = aceris_core::video::console_ui::geometry::card_rect(0, 562.0);
        let start = (x + width * 0.5, y + height * 0.5);
        touch(&mut app, start.0, start.1);
        // A deliberate upward swipe crosses the drag threshold. On the
        // landscape Home page this changes vertical focus, never activates
        // the game card beneath the starting point.
        touch(&mut app, start.0, start.1 - 120.0);
        assert!(app.library_touch_moved);
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert_eq!(app.library.selected_index(), 0);
        assert!(app.library.status_message().is_none());
        assert!(app.system.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn landscape_diagonal_swipe_uses_the_dominant_axis_for_grid_navigation() {
        // A diagonal gesture with a stronger horizontal component advances
        // one card horizontally instead of being interpreted as a row swipe.
        let (mut horizontal_app, horizontal_dir) = app_with_games(6);
        horizontal_app.resize(1000, 562);
        horizontal_app.screen = Screen::Library;
        horizontal_app
            .library
            .select_page(library::LibraryPage::Homebrew);
        touch(&mut horizontal_app, 600.0, 400.0);
        touch(&mut horizontal_app, 380.0, 310.0);
        release(&mut horizontal_app);

        assert_eq!(horizontal_app.library.selected_index(), 1);
        assert!(matches!(horizontal_app.screen(), Screen::Library));
        assert!(horizontal_app.system.is_none());
        assert!(horizontal_app.library.status_message().is_none());
        fs::remove_dir_all(horizontal_dir).ok();

        // Reversing the dominant axis must navigate by rows, not columns.
        let (mut vertical_app, vertical_dir) = app_with_games(6);
        vertical_app.resize(1000, 562);
        vertical_app.screen = Screen::Library;
        vertical_app
            .library
            .select_page(library::LibraryPage::Homebrew);
        touch(&mut vertical_app, 600.0, 400.0);
        touch(&mut vertical_app, 510.0, 180.0);
        release(&mut vertical_app);

        // A vertical swipe advances one landscape grid row (three cards).
        assert_eq!(vertical_app.library.selected_index(), 3);
        assert!(matches!(vertical_app.screen(), Screen::Library));
        assert!(vertical_app.system.is_none());
        assert!(vertical_app.library.status_message().is_none());
        fs::remove_dir_all(vertical_dir).ok();
    }

    #[test]
    fn horizontal_swipe_scrolls_the_library_instead_of_launching() {
        let (mut app, dir) = app_with_games(3);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Homebrew);
        let before = app.library.selected_index();

        touch(&mut app, 600.0, 400.0);
        touch(&mut app, 300.0, 404.0);
        release(&mut app);

        assert!(matches!(app.screen(), Screen::Library));
        assert!(app.system.is_none());
        assert!(app.library.status_message().is_none());
        assert_ne!(app.library.selected_index(), before);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn loading_an_invalid_image_reports_an_error_and_stays_in_the_library() {
        let (mut app, dir) = app_with_games(1);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Homebrew);
        assert!(app.key(96, true)); // A launches the selected entry
        assert!(matches!(app.screen(), Screen::Library));
        assert!(app.system.is_none());
        assert_eq!(app.library.recent_count(), 0);
        let frame = app.step();
        assert_eq!(frame.len(), 800 * 960 * 4);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn launching_with_no_games_shows_a_status_instead_of_crashing() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Library;
        assert!(app.key(96, true));
        assert!(matches!(app.screen(), Screen::Library));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn game_touches_feed_buttons_and_the_bottom_screen() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Game;
        app.system = Some({
            let mut system = System::new();
            system.enable_guest_gpu_rendering();
            system
        });
        let layout = app.game_layout();
        // Bottom-screen centre → touch (160, 120) when no virtual button is there.
        let cx = layout.bottom.x as f32 + layout.bottom.width as f32 / 2.0;
        let cy = layout.bottom.y as f32 + layout.bottom.height as f32 / 2.0;
        let on_button = app.hit_virtual_button(cx, cy) != 0;
        touch(&mut app, cx, cy);
        let snapshot = app.system.as_mut().unwrap().input_mut().snapshot();
        if !on_button {
            // Pixel centres round differently by one touch unit depending on the layout.
            let (x, y) = snapshot.touch.expect("bottom-screen touch is reported");
            assert!(
                (159..=161).contains(&x) && (119..=121).contains(&y),
                "{x},{y}"
            );
        }
        release(&mut app);
        assert_eq!(
            app.system.as_mut().unwrap().input_mut().snapshot().touch,
            None
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cancelled_physical_gamepad_stream_releases_only_gamepad_input() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Game;
        app.system = Some({
            let mut system = System::new();
            system.enable_guest_gpu_rendering();
            system
        });

        assert!(app.key(96, true)); // Keyboard A remains held after controller cancellation.
        assert!(app.gamepad_key(97, true));
        app.gamepad_trigger_axis_mask = u16::MAX;
        app.nav_stick = NAV_RIGHT;
        assert!(app.set_gamepad_axes(1.0, 0.0));
        assert!(app.set_profiled_gamepad_button_mask(pad::X));

        let before = app.system.as_mut().unwrap().input_mut().snapshot();
        assert_eq!(before.held & (pad::A | pad::X), pad::A | pad::X);
        assert_ne!(before.circle_pad, (0, 0));

        app.release_gamepad_inputs();

        assert_eq!(app.gamepad_button_mask, 0);
        assert_eq!(app.profiled_gamepad_button_mask, 0);
        assert_eq!(app.gamepad_trigger_axis_mask, 0);
        assert_eq!(app.nav_stick, 0);
        let after = app.system.as_mut().unwrap().input_mut().snapshot();
        assert_eq!(after.held, pad::A);
        assert_eq!(after.released & pad::X, pad::X);
        assert_eq!(after.circle_pad, (0, 0));

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn hardware_keys_set_pad_bits_and_back_opens_and_closes_the_quick_menu() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Game;
        app.system = Some({
            let mut system = System::new();
            system.enable_guest_gpu_rendering();
            system
        });
        assert!(app.key(96, true));
        assert_eq!(
            app.system.as_mut().unwrap().input_mut().snapshot().held,
            pad::A
        );
        assert!(app.key(96, false));
        assert_eq!(app.system.as_mut().unwrap().input_mut().snapshot().held, 0);
        assert!(app.key(AKEYCODE_BACK, true));
        assert!(matches!(app.screen(), Screen::GameMenu));
        assert!(app.is_game_menu_open());
        assert!(app.system.is_some());
        assert!(app.key(AKEYCODE_BACK, true));
        assert!(matches!(app.screen(), Screen::Game));
        assert!(!app.is_game_menu_open());
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn quick_menu_cycles_layout_and_swaps_physical_screens() {
        let (mut app, dir) = app_with_games(0);
        app.resize(1080, 2400);
        app.screen = Screen::GameMenu;
        app.system = Some(System::new());
        app.quick_menu_selected = 3;

        app.activate_game_menu_action();
        assert_eq!(
            app.active_layout_profile().mode,
            ScreenLayoutMode::TopEnlarged
        );
        assert!(matches!(app.screen(), Screen::GameMenu));

        app.quick_menu_selected = 4;
        app.activate_game_menu_action();
        assert!(app.active_layout_profile().swap_screens);
        assert!(matches!(app.screen(), Screen::GameMenu));

        let layout = app.game_layout();
        let normal = compute_screen_layout_for_mode(
            app.width,
            app.height,
            app.active_layout_profile().mode,
            false,
        );
        assert_eq!(layout.top, normal.bottom);
        assert_eq!(layout.bottom, normal.top);

        // Recreating App reloads the separate portrait/landscape global profiles.
        let mut reopened = App::new(&dir);
        reopened.resize(1080, 2400);
        assert_eq!(
            reopened.active_layout_profile(),
            ScreenLayoutProfile {
                mode: ScreenLayoutMode::TopEnlarged,
                swap_screens: true,
            }
        );
        reopened.resize(2400, 1080);
        assert_eq!(
            reopened.active_layout_profile(),
            ScreenLayoutProfile::landscape_default()
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn restart_requires_confirmation_and_back_cancels_without_leaving_the_game() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::GameMenu;
        app.system = Some(System::new());
        app.quick_menu_selected = 1;

        app.activate_game_menu_action();
        assert!(matches!(
            app.screen(),
            Screen::GameMenuConfirm {
                action: quick_menu::ConfirmationAction::Restart
            }
        ));
        assert!(app.is_game_menu_open());
        assert!(app.system.is_some());

        assert!(app.key(AKEYCODE_BACK, true));
        assert!(matches!(app.screen(), Screen::GameMenu));
        assert!(app.is_game_menu_open());
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn return_to_library_occurs_only_after_confirmation() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::GameMenu;
        app.system = Some(System::new());
        app.quick_menu_selected = 2;

        app.activate_game_menu_action();
        assert!(matches!(
            app.screen(),
            Screen::GameMenuConfirm {
                action: quick_menu::ConfirmationAction::BackToLibrary
            }
        ));
        assert!(app.system.is_some());

        assert!(app.key(20, true), "Android D-pad Down is consumed");
        assert_eq!(app.confirmation_selected, 1);
        assert!(app.key(96, true), "Android A confirms the selected action");
        assert!(matches!(app.screen(), Screen::Library));
        assert!(app.system.is_none());
        assert!(!app.is_game_menu_open());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn library_back_returns_home_before_leaving_the_app() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Games);

        assert!(app.key(AKEYCODE_BACK, true));
        assert_eq!(app.library.page(), library::LibraryPage::Home);
        assert!(!app.key(AKEYCODE_BACK, true));

        app.library.select_page(library::LibraryPage::Games);
        assert!(app.key(AKEYCODE_ESCAPE, true));
        assert_eq!(app.library.page(), library::LibraryPage::Home);

        app.library.select_page(library::LibraryPage::Games);
        assert!(app.key(97, true), "gamepad B returns to the library home");
        assert_eq!(app.library.page(), library::LibraryPage::Home);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn library_command_hints_follow_keyboard_gamepad_and_touch_input() {
        let (mut app, dir) = app_with_games(1);
        app.resize(1000, 600);
        app.screen = Screen::Library;

        assert!(app.gamepad_key(19, true));
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Gamepad
        );

        assert!(app.key(19, true));
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Keyboard
        );

        app.set_pointers(&[Pointer {
            id: 1,
            x: 12.0,
            y: 12.0,
        }]);
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Touch
        );
        app.set_pointers(&[]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_system_back_keeps_touch_navigation_hints_active() {
        let (mut app, dir) = app_with_games(1);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Settings);
        app.library.activate_settings_selection(1000, 562);
        app.library
            .set_input_method(aceris_core::video::console_ui::InputMethod::Touch);

        assert!(app.key(AKEYCODE_BACK, true));
        assert_eq!(
            app.library.page(),
            library::LibraryPage::Settings,
            "the first Back returns focus from settings controls to categories"
        );
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Touch,
            "Android system Back must not switch touch navigation to desktop keyboard hints"
        );

        assert!(app.key(AKEYCODE_BACK, true));
        assert_eq!(app.library.page(), library::LibraryPage::Home);
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Touch,
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_text_input_does_not_trigger_desktop_home_shortcuts() {
        let (mut app, dir) = app_with_games(1);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Home);
        app.library
            .set_input_method(aceris_core::video::console_ui::InputMethod::Touch);

        assert!(
            !app.text_input('f'),
            "Android text events must not invoke the desktop Favorite shortcut"
        );
        assert!(
            !app.library
                .is_favorite(app.library.selected_entry().unwrap())
        );
        assert_eq!(app.library.page(), library::LibraryPage::Home);
        assert_eq!(
            app.library.input_method(),
            aceris_core::video::console_ui::InputMethod::Touch
        );
        fs::remove_dir_all(dir).ok();
    }

    /// A physical key press followed by its release, as Android delivers it.
    fn tap_key(app: &mut App, keycode: i32) -> bool {
        let consumed = app.key(keycode, true);
        app.key(keycode, false);
        consumed
    }

    #[test]
    fn home_dpad_navigates_rail_and_activates_favorite_and_import() {
        let (mut app, dir) = app_with_games(1);
        app.resize(1000, 600);
        app.screen = Screen::Library;

        assert!(
            tap_key(&mut app, 19),
            "D-pad Up moves focus to the navigation rail"
        );
        assert!(
            tap_key(&mut app, 20),
            "D-pad Down selects the Games destination"
        );
        assert!(tap_key(&mut app, 22), "D-pad Right enters the game shelf");
        assert!(
            tap_key(&mut app, 20),
            "D-pad Down moves to the command strip"
        );
        assert!(tap_key(&mut app, 22), "D-pad Right focuses Add Favorite");
        assert!(
            tap_key(&mut app, 96),
            "A activates the focused favorite action"
        );
        assert_eq!(app.library.favorite_count(), 1);

        assert!(
            tap_key(&mut app, 19),
            "D-pad Up returns from the command strip to games"
        );
        assert!(
            tap_key(&mut app, 19),
            "D-pad Up returns to the navigation rail"
        );
        assert!(
            tap_key(&mut app, 20),
            "D-pad Down moves to the Games destination"
        );
        assert!(tap_key(&mut app, 20), "D-pad Down moves to Import");
        assert!(tap_key(&mut app, 96), "A opens the folder path fallback");
        assert_eq!(app.library.page(), library::LibraryPage::Settings);
        assert!(app.library.search_is_focused());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn collection_dpad_moves_through_console_rail_covers_and_actions() {
        let (mut app, dir) = app_with_games(6);
        app.resize(1000, 600);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Homebrew);

        assert!(
            tap_key(&mut app, 19),
            "D-pad Up focuses the current rail destination"
        );
        assert!(tap_key(&mut app, 20), "D-pad Down moves to Import");
        assert!(tap_key(&mut app, 22), "D-pad Right enters the cover grid");

        assert!(tap_key(&mut app, 22), "D-pad Right selects the next cover");
        assert_eq!(app.library.selected_entry().unwrap().title, "game1");
        assert!(
            tap_key(&mut app, 20),
            "D-pad Down selects the next grid row"
        );
        assert_eq!(app.library.selected_entry().unwrap().title, "game4");
        assert!(
            tap_key(&mut app, 20),
            "D-pad Down reaches the command strip"
        );
        assert!(tap_key(&mut app, 22), "D-pad Right focuses Favorite");
        assert!(
            tap_key(&mut app, 96),
            "A toggles the focused favorite command"
        );
        assert_eq!(app.library.favorite_count(), 1);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn focused_library_accepts_android_text_backspace_and_enter() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Library;
        app.library.select_page(library::LibraryPage::Games);
        app.library.focus_search();

        assert!(app.text_input('P'));
        assert!(app.text_input('o'));
        assert_eq!(app.library.search_query(), "Po");
        assert!(app.key(AKEYCODE_DEL, true));
        assert_eq!(app.library.search_query(), "P");
        assert!(app.key(AKEYCODE_ENTER, true));
        assert!(!app.library.search_is_focused());
        assert_eq!(app.library.search_query(), "P");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn tapping_the_visible_menu_shortcut_opens_the_quick_menu_without_guest_stylus_input() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.system = Some(System::new());
        app.screen = Screen::Game;
        let (x, y) = (app.width as i32 - 60, 40);
        assert!(quick_menu::hit_test_menu_button(
            app.width, app.height, x, y
        ));
        touch(&mut app, x as f32, y as f32);
        assert!(
            app.system
                .as_mut()
                .unwrap()
                .input_mut()
                .snapshot()
                .touch
                .is_none()
        );
        release(&mut app);
        assert!(matches!(app.screen(), Screen::GameMenu));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cancelled_quick_menu_touch_does_not_resume_game() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.screen = Screen::GameMenu;
        app.system = Some(System::new());

        let (x, y) = touch_point_for_quick_menu_action(app.width, app.height, 0);
        touch(&mut app, x as f32, y as f32);
        assert!(app.menu_tap.is_some());

        app.cancel_pointers();

        assert!(matches!(app.screen(), Screen::GameMenu));
        assert!(app.system.is_some());
        assert!(app.menu_tap.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_quick_menu_gesture_does_not_activate_pending_action() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.screen = Screen::GameMenu;
        app.system = Some(System::new());

        let (x, y) = touch_point_for_quick_menu_action(app.width, app.height, 0);
        touch(&mut app, x as f32, y as f32);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: x as f32,
                y: y as f32,
            },
            Pointer {
                id: 1,
                x: 20.0,
                y: 20.0,
            },
        ]);

        assert!(app.menu_tap.is_none());
        app.set_pointers(&[]);
        assert!(matches!(app.screen(), Screen::GameMenu));
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cancelled_confirmation_touch_does_not_restart_game() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.screen = Screen::GameMenuConfirm {
            action: quick_menu::ConfirmationAction::Restart,
        };
        app.system = Some(System::new());

        let (x, y) = touch_point_for_confirmation_action(app.width, app.height, 1);
        touch(&mut app, x as f32, y as f32);
        assert!(app.menu_tap.is_some());

        app.cancel_pointers();

        assert!(matches!(app.screen(), Screen::GameMenuConfirm { .. }));
        assert!(app.system.is_some());
        assert!(app.menu_tap.is_none());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_confirmation_gesture_does_not_restart_game() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.screen = Screen::GameMenuConfirm {
            action: quick_menu::ConfirmationAction::Restart,
        };
        app.system = Some(System::new());

        let (x, y) = touch_point_for_confirmation_action(app.width, app.height, 1);
        touch(&mut app, x as f32, y as f32);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: x as f32,
                y: y as f32,
            },
            Pointer {
                id: 1,
                x: 20.0,
                y: 20.0,
            },
        ]);

        assert!(app.menu_tap.is_none());
        app.set_pointers(&[]);
        assert!(matches!(app.screen(), Screen::GameMenuConfirm { .. }));
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn cancelled_menu_shortcut_touch_does_not_open_quick_menu() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.system = Some(System::new());
        app.screen = Screen::Game;

        let (x, y) = (app.width as i32 - 60, 40);
        assert!(quick_menu::hit_test_menu_button(
            app.width, app.height, x, y
        ));
        touch(&mut app, x as f32, y as f32);
        assert!(app.menu_button_pointer.is_some());

        app.cancel_pointers();

        assert!(matches!(app.screen(), Screen::Game));
        assert!(app.menu_button_pointer.is_none());
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_menu_shortcut_does_not_open_quick_menu() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.system = Some(System::new());
        app.screen = Screen::Game;

        let (x, y) = (app.width as i32 - 60, 40);
        touch(&mut app, x as f32, y as f32);
        assert!(app.menu_button_pointer.is_some());
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: x as f32,
                y: y as f32,
            },
            Pointer {
                id: 1,
                x: 20.0,
                y: 20.0,
            },
        ]);

        assert!(app.menu_button_pointer.is_none());
        app.set_pointers(&[]);
        assert!(matches!(app.screen(), Screen::Game));
        assert!(app.system.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn multi_touch_storage_prompt_does_not_request_permission() {
        let (mut app, dir) = app_with_games(0);
        app.resize(2400, 1080);
        app.screen = Screen::StorageAccess;

        let (x, y) = touch_point_for_confirmation_action(app.width, app.height, 1);
        touch(&mut app, x as f32, y as f32);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: x as f32,
                y: y as f32,
            },
            Pointer {
                id: 1,
                x: 20.0,
                y: 20.0,
            },
        ]);

        assert!(app.menu_tap.is_none());
        app.set_pointers(&[]);
        assert!(matches!(app.screen(), Screen::StorageAccess));
        assert!(!app.storage_request_pending);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn quick_menu_renders_without_advancing_the_guest_frame() {
        let (mut app, dir) = app_with_games(0);
        let mut system = System::new();
        system.enable_guest_gpu_rendering();
        let frame_before = system.display().frame_number();
        app.system = Some(system);
        app.current_game_path = Some(dir.join("placeholder.3dsx"));
        app.screen = Screen::Game;
        assert!(app.key(AKEYCODE_BACK, true));
        assert!(matches!(app.screen(), Screen::GameMenu));

        let mut frame = Vec::new();
        app.step_into(&mut frame);
        assert_eq!(frame.len(), app.width as usize * app.height as usize * 4);
        assert_eq!(
            app.system.as_ref().unwrap().display().frame_number(),
            frame_before,
            "opening and drawing the quick menu must not advance guest emulation"
        );

        assert!(app.key(AKEYCODE_BACK, true));
        assert!(matches!(app.screen(), Screen::Game));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_keys_are_not_consumed() {
        let (mut app, dir) = app_with_games(0);
        app.screen = Screen::Game;
        assert!(!app.key(29, true)); // KEYCODE_A letter
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn game_composition_places_both_lcds_in_the_layout() {
        let mut display = DualScreenDisplay::new().unwrap();
        display
            .surface_mut(ScreenTarget::TopLeft)
            .clear([255, 0, 0, 255]);
        display
            .surface_mut(ScreenTarget::Bottom)
            .clear([0, 0, 255, 255]);
        // Landscape surface: top LCD left, bottom LCD right.
        let (width, height) = (736, 240);
        let frame = compose_game(&display, width, height);
        let at = |x: usize, y: usize| {
            let i = (y * width as usize + x) * 4;
            [frame[i], frame[i + 1], frame[i + 2], frame[i + 3]]
        };
        assert_eq!(at(10, 10), [255, 0, 0, 255]);
        assert_eq!(at(700, 200), [0, 0, 255, 255]);
        // The gutter between the LCDs stays black.
        assert_eq!(at(408, 100), [0, 0, 0, 255]);
    }

    #[test]
    fn optimized_game_composition_matches_full_clear_for_reused_buffers() {
        let mut display = DualScreenDisplay::new().unwrap();
        display
            .surface_mut(ScreenTarget::TopLeft)
            .clear([17, 34, 51, 255]);
        display
            .surface_mut(ScreenTarget::Bottom)
            .clear([68, 85, 102, 255]);

        let mut actual = Vec::new();
        for (width, height) in [
            (736, 240),
            (1080, 2400),
            (2400, 1080),
            (853, 1281),
            (1280, 720),
            (0, 720),
            (1280, 0),
        ] {
            let byte_len = (width as usize) * (height as usize) * 4;
            actual.resize(byte_len, 0xA5);
            actual.fill(0xA5);

            let mut expected = vec![0xA5; byte_len];
            assert!(reset_black_frame(&mut expected, width, height));
            let layout = compute_screen_layout(width, height, ORIENTATION_AUTO);
            reference_blit_scaled(
                &mut expected,
                width,
                display.top_left().pixels(),
                display.top_left().width() as u32,
                display.top_left().height() as u32,
                layout.top,
            );
            reference_blit_scaled(
                &mut expected,
                width,
                display.bottom().pixels(),
                display.bottom().width() as u32,
                display.bottom().height() as u32,
                layout.bottom,
            );

            assert!(compose_game_into(
                &display,
                &layout,
                width,
                height,
                &mut actual
            ));
            assert_eq!(actual, expected, "composition differs at {width}x{height}");
        }
    }

    #[test]
    fn virtual_overlay_blends_without_touching_transparent_pixels() {
        let mut frame = [10u8, 20, 30, 255].repeat(400 * 800);
        overlay_virtual_pad(&mut frame, 400, 800, 0);
        // The very first pixel is far from every button and stays untouched.
        assert_eq!(&frame[..4], &[10, 20, 30, 255]);
        assert!(frame.chunks_exact(4).any(|p| p != [10, 20, 30, 255]));
        let before = frame.clone();
        overlay_virtual_pad(&mut frame, 400, 800, frontend::buttons::A);
        assert_ne!(frame, before);
    }

    #[test]
    fn hidden_virtual_controls_stop_rendering_and_touch_capture_but_keep_hardware_input() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        app.library.set_virtual_controls_visible(false).unwrap();
        assert!(!App::new(&dir).library.virtual_controls_visible());

        let mut frame = [10u8, 20, 30, 255].repeat(400 * 800);
        let unchanged = frame.clone();
        app.render_virtual_controls_overlay(&mut frame, 0);
        assert_eq!(frame, unchanged);

        // This point is the centre of the default on-screen A button.
        assert_eq!(app.hit_virtual_button(361.0, 608.0), 0);
        touch(&mut app, 361.0, 608.0);
        assert_eq!(app.held_mask(), 0);

        // Physical keys remain available when the touch overlay is hidden.
        app.key_mask = frontend::buttons::A;
        assert_eq!(app.held_mask(), frontend::buttons::A);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn virtual_control_opacity_setting_changes_android_overlay_strength() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        let original = [10u8, 20, 30, 255].repeat(400 * 800);

        app.library.set_virtual_controls_opacity(0).unwrap();
        let mut hidden_overlay = original.clone();
        app.render_virtual_controls_overlay(&mut hidden_overlay, 0);
        assert_eq!(hidden_overlay, original);

        app.library.set_virtual_controls_opacity(255).unwrap();
        let mut full_overlay = original.clone();
        app.render_virtual_controls_overlay(&mut full_overlay, 0);
        assert_ne!(full_overlay, original);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn virtual_control_size_setting_updates_android_hit_testing_and_overlay() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);

        // The point sits just outside the default A button but inside the 120% target.
        assert_eq!(app.hit_virtual_button(382.0, 608.0), 0);
        app.library.set_virtual_controls_size_percent(120).unwrap();
        assert_eq!(app.hit_virtual_button(382.0, 608.0), frontend::buttons::A);

        let original = [10u8, 20, 30, 255].repeat(400 * 800);
        app.library.set_virtual_controls_size_percent(80).unwrap();
        let mut compact = original.clone();
        app.render_virtual_controls_overlay(&mut compact, 0);
        app.library.set_virtual_controls_size_percent(120).unwrap();
        let mut enlarged = original;
        app.render_virtual_controls_overlay(&mut enlarged, 0);
        assert_ne!(compact, enlarged);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn virtual_control_preset_updates_android_hit_testing_and_rendering() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);

        // The D-pad moves to the right while its directional semantics stay intact.
        assert_eq!(app.hit_virtual_button(332.0, 576.0), frontend::buttons::X);
        app.library
            .set_virtual_controls_preset(frontend::VirtualControlPreset::LeftHanded)
            .unwrap();
        assert_eq!(app.hit_virtual_button(332.0, 576.0), frontend::buttons::UP);

        let original = [10u8, 20, 30, 255].repeat(400 * 800);
        app.library
            .set_virtual_controls_preset(frontend::VirtualControlPreset::Standard)
            .unwrap();
        let mut standard = original.clone();
        app.render_virtual_controls_overlay(&mut standard, 0);
        app.library
            .set_virtual_controls_preset(frontend::VirtualControlPreset::LeftHanded)
            .unwrap();
        let mut left_handed = original;
        app.render_virtual_controls_overlay(&mut left_handed, 0);
        assert_ne!(standard, left_handed);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn custom_virtual_control_drag_persists_independent_orientation_positions() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        app.system = Some(System::new());
        app.quick_menu_selected = quick_menu::ACTION_EDIT_CONTROLS;
        app.activate_game_menu_action();
        assert!(app.controls_editor);

        // Move A 20x40 pixels in portrait; settings use normalized coordinates.
        touch(&mut app, 361.0, 608.0);
        touch(&mut app, 381.0, 648.0);
        assert_eq!(app.hit_virtual_button(381.0, 648.0), frontend::buttons::A);
        app.set_pointers(&[]);
        assert_eq!(
            app.library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            frontend::VirtualControlOffset { x: 500, y: 500 }
        );

        // The landscape layout starts from its own defaults and stores its own delta.
        app.resize(800, 400);
        touch(&mut app, 745.0, 304.0);
        touch(&mut app, 740.0, 309.0);
        assert_eq!(app.hit_virtual_button(740.0, 309.0), frontend::buttons::A);
        app.set_pointers(&[]);
        assert_eq!(
            app.library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            frontend::VirtualControlOffset { x: -63, y: 125 }
        );
        assert_eq!(
            app.library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            frontend::VirtualControlOffset { x: 500, y: 500 }
        );

        app.key(AKEYCODE_BACK, true);
        assert!(!app.controls_editor);
        let reopened = App::new(&dir);
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            frontend::VirtualControlOffset { x: 500, y: 500 }
        );
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            frontend::VirtualControlOffset { x: -63, y: 125 }
        );

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn quick_menu_restores_only_the_active_orientation_control_layout() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        app.library
            .set_virtual_controls_preset(frontend::VirtualControlPreset::LeftHanded)
            .unwrap();
        app.library.set_virtual_controls_size_percent(120).unwrap();
        app.library.move_virtual_control(
            frontend::ORIENTATION_PORTRAIT,
            frontend::buttons::A,
            500,
            -250,
        );
        app.library.resize_virtual_control(
            frontend::ORIENTATION_PORTRAIT,
            frontend::buttons::A,
            140,
        );
        app.library.move_virtual_control(
            frontend::ORIENTATION_LANDSCAPE,
            frontend::buttons::A,
            -300,
            400,
        );
        app.library.resize_virtual_control(
            frontend::ORIENTATION_LANDSCAPE,
            frontend::buttons::A,
            130,
        );
        app.library.save_virtual_control_positions().unwrap();

        app.quick_menu_selected = 6;
        app.activate_game_menu_action();
        assert_eq!(
            app.library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            frontend::VirtualControlOffset::default()
        );
        assert_eq!(
            app.library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            100
        );
        assert_eq!(
            app.library
                .virtual_control_positions()
                .offset(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            frontend::VirtualControlOffset { x: -300, y: 400 }
        );
        assert_eq!(
            app.library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            130
        );
        assert_eq!(
            app.library.virtual_controls_preset(),
            frontend::VirtualControlPreset::LeftHanded
        );
        assert_eq!(app.library.virtual_controls_size_percent(), 120);
        assert_eq!(
            app.library.status_message(),
            Some("CONTROLES RESTAURADOS PARA RETRATO")
        );

        let reopened = App::new(&dir);
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            100
        );
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            130
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn custom_virtual_control_pinch_resizes_independently_and_persists() {
        let (mut app, dir) = app_with_games(0);
        app.resize(400, 800);
        app.system = Some(System::new());
        app.quick_menu_selected = quick_menu::ACTION_EDIT_CONTROLS;
        app.activate_game_menu_action();
        assert!(app.controls_editor);

        // Two touches on A spread apart to enlarge only the portrait button.
        app.set_pointers(&[Pointer {
            id: 0,
            x: 353.0,
            y: 608.0,
        }]);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 353.0,
                y: 608.0,
            },
            Pointer {
                id: 1,
                x: 369.0,
                y: 608.0,
            },
        ]);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 353.0,
                y: 608.0,
            },
            Pointer {
                id: 1,
                x: 377.0,
                y: 608.0,
            },
        ]);
        assert_eq!(
            app.library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            150
        );
        app.set_pointers(&[Pointer {
            id: 0,
            x: 353.0,
            y: 608.0,
        }]);
        app.set_pointers(&[]);

        // Pinching inward in landscape changes only that orientation's A button.
        app.resize(800, 400);
        app.set_pointers(&[Pointer {
            id: 0,
            x: 751.0,
            y: 304.0,
        }]);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 751.0,
                y: 304.0,
            },
            Pointer {
                id: 1,
                x: 739.0,
                y: 304.0,
            },
        ]);
        app.set_pointers(&[
            Pointer {
                id: 0,
                x: 751.0,
                y: 304.0,
            },
            Pointer {
                id: 1,
                x: 745.0,
                y: 304.0,
            },
        ]);
        assert_eq!(
            app.library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            60
        );
        assert_eq!(
            app.library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            150
        );

        app.set_pointers(&[]);
        app.key(AKEYCODE_BACK, true);
        assert!(!app.controls_editor);
        let reopened = App::new(&dir);
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_PORTRAIT, frontend::buttons::A),
            150
        );
        assert_eq!(
            reopened
                .library
                .virtual_control_positions()
                .size_percent(frontend::ORIENTATION_LANDSCAPE, frontend::buttons::A),
            60
        );

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn android_keycodes_map_dpad_and_gamepad_buttons() {
        assert_eq!(pad_from_android_keycode(19), Some(frontend::buttons::UP));
        assert_eq!(
            pad_from_android_keycode(109),
            Some(frontend::buttons::SELECT)
        );
        assert_eq!(pad_from_android_keycode(102), Some(frontend::buttons::L));
        assert_eq!(pad_from_android_keycode(103), Some(frontend::buttons::R));
        assert_eq!(pad_from_android_keycode(104), None);
        assert_eq!(pad_from_android_keycode(105), None);
        assert_eq!(pad_from_android_keycode(29), None);
    }
    #[test]
    fn background_app_decodes_saved_wallpaper_off_the_frame_thread() {
        let (mut initial_app, directory) = app_with_games(0);
        let wallpaper_directory = directory.join("saved-wallpaper");
        fs::create_dir_all(&wallpaper_directory).unwrap();
        let frame_bytes = library::WIDTH * library::HEIGHT * 4;
        fs::write(wallpaper_directory.join("01.rgba"), vec![42u8; frame_bytes]).unwrap();
        initial_app
            .library
            .set_custom_wallpaper_directory(Some(wallpaper_directory.clone()))
            .unwrap();
        drop(initial_app);

        let mut app = App::new_background(&directory);
        assert!(app.wallpaper.is_none());
        assert!(app.wallpaper_load_receiver.is_some());

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while (app.wallpaper_load_receiver.is_some() || app.library_scan_receiver.is_some())
            && Instant::now() < deadline
        {
            app.poll_wallpaper_load();
            app.poll_library_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_wallpaper_load();
        app.poll_library_scan();

        assert!(app.wallpaper_load_receiver.is_none());
        assert!(app.library_scan_receiver.is_none());
        assert_eq!(app.wallpaper.as_ref().unwrap().frame_at(0).unwrap()[0], 42);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_wallpaper_load_runs_off_the_frame_thread() {
        let (mut app, directory) = app_with_games(0);
        let wallpaper_directory = directory.join("picker-wallpaper");
        fs::create_dir_all(&wallpaper_directory).unwrap();
        let frame_bytes = library::WIDTH * library::HEIGHT * 4;
        fs::write(wallpaper_directory.join("01.rgba"), vec![73u8; frame_bytes]).unwrap();

        let (saved_sender, saved_receiver) = mpsc::sync_channel(1);
        let saved_wallpaper = AndroidWallpaper {
            frames: vec![vec![12u8; frame_bytes]],
            fps: AndroidWallpaper::FPS,
        };
        saved_sender.send(Ok(saved_wallpaper)).unwrap();
        app.wallpaper_load_receiver = Some(saved_receiver);

        app.folder_picker = Some(FolderPickerState::open(wallpaper_directory.clone()).unwrap());
        app.folder_picker_purpose = FolderPickerPurpose::Wallpaper;
        app.screen = Screen::FolderPicker;
        app.add_current_folder_to_library();

        assert!(app.wallpaper_picker_load_receiver.is_some());
        assert!(app.wallpaper.is_none());
        assert_eq!(
            app.folder_picker.as_ref().unwrap().notice(),
            Some("CARREGANDO PAPEL DE PAREDE...")
        );

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.wallpaper_picker_load_receiver.is_some() && Instant::now() < deadline {
            app.poll_folder_wallpaper_load();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_folder_wallpaper_load();

        assert!(app.wallpaper_picker_load_receiver.is_none());
        app.poll_wallpaper_load();
        assert_eq!(app.wallpaper.as_ref().unwrap().frame_at(0).unwrap()[0], 73);
        assert_eq!(
            app.library
                .custom_wallpaper_directory()
                .map(Path::to_path_buf),
            Some(fs::canonicalize(&wallpaper_directory).unwrap())
        );
        assert_eq!(*app.screen(), Screen::Library);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn closing_folder_picker_cancels_pending_wallpaper_load() {
        let (mut app, directory) = app_with_games(0);
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancellation = Arc::new(AtomicBool::new(false));
        app.wallpaper_picker_load_cancel = Some(Arc::clone(&cancellation));
        app.wallpaper_picker_load_receiver = Some(receiver);
        app.wallpaper_picker_load_generation = 7;

        app.close_folder_browser();

        assert!(cancellation.load(Ordering::Relaxed));
        assert!(app.wallpaper_picker_load_cancel.is_none());
        assert!(app.wallpaper_picker_load_receiver.is_none());
        assert_eq!(app.wallpaper_picker_load_generation, 8);
        drop(sender);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn stale_wallpaper_picker_results_are_ignored() {
        let (mut app, directory) = app_with_games(0);
        let wallpaper_directory = directory.join("stale-wallpaper");
        fs::create_dir_all(&wallpaper_directory).unwrap();

        let (sender, receiver) = mpsc::sync_channel(1);
        let wallpaper = AndroidWallpaper {
            frames: vec![vec![11u8; library::WIDTH * library::HEIGHT * 4]],
            fps: AndroidWallpaper::FPS,
        };
        sender
            .send((1, wallpaper_directory.clone(), Ok(wallpaper)))
            .unwrap();
        app.wallpaper_picker_load_generation = 2;
        app.wallpaper_picker_load_receiver = Some(receiver);
        app.folder_picker = Some(FolderPickerState::open(wallpaper_directory).unwrap());
        app.folder_picker_purpose = FolderPickerPurpose::Wallpaper;
        app.screen = Screen::FolderPicker;

        app.poll_folder_wallpaper_load();

        assert!(app.wallpaper.is_none());
        assert!(
            app.library.custom_wallpaper_directory().is_none(),
            "a stale worker must not replace the current wallpaper"
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn android_wallpaper_loader_honors_cancellation_before_directory_access() {
        let cancelled = AtomicBool::new(true);
        let result = AndroidWallpaper::load_with_cancellation(
            Path::new("directory-that-must-not-be-read"),
            AndroidWallpaper::FPS,
            Some(&cancelled),
        );
        assert!(matches!(
            result,
            Err(error) if error.contains("carregamento de papel de parede cancelado")
        ));
    }

    #[test]
    fn android_wallpaper_sequence_supports_static_and_animated_rgba_frames() {
        let directory =
            std::env::temp_dir().join(format!("aceris-android-wallpaper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let frame_bytes = library::WIDTH * library::HEIGHT * 4;
        fs::write(directory.join("01.rgba"), vec![24u8; frame_bytes]).unwrap();
        fs::write(directory.join("02.rgba"), vec![96u8; frame_bytes]).unwrap();

        let wallpaper = AndroidWallpaper::load(&directory, AndroidWallpaper::FPS).unwrap();
        assert_eq!(wallpaper.frame_at(0).unwrap()[0], 24);
        assert_eq!(wallpaper.frame_at(3).unwrap()[0], 96);
        assert_eq!(wallpaper.frame_at(6).unwrap()[0], 24);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn android_wallpaper_sequence_decodes_png_frames_for_static_or_animated_wallpapers() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-android-wallpaper-png-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        let first = [240, 30, 40, 255].repeat(4);
        let second = [20, 80, 230, 255].repeat(4);
        let first_png = aceris_core::video::png::encode_rgba8(2, 2, &first).unwrap();
        let second_png = aceris_core::video::png::encode_rgba8(2, 2, &second).unwrap();
        fs::write(directory.join("frame_000.png"), first_png).unwrap();
        fs::write(directory.join("frame_001.png"), second_png).unwrap();

        let wallpaper = AndroidWallpaper::load(&directory, AndroidWallpaper::FPS).unwrap();
        let first_frame = wallpaper.frame_at(0).unwrap();
        assert_eq!(first_frame.len(), library::WIDTH * library::HEIGHT * 4);
        assert_eq!(&first_frame[..4], &[240, 30, 40, 255]);
        assert_eq!(&wallpaper.frame_at(3).unwrap()[..4], &[20, 80, 230, 255]);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn android_wallpaper_rejects_frames_with_the_wrong_dimensions() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-android-wallpaper-invalid-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("invalid.rgba"), [0u8; 16]).unwrap();

        assert!(AndroidWallpaper::load(&directory, AndroidWallpaper::FPS).is_err());

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn background_library_scan_finishes_without_blocking_app_creation() {
        let (_initial_app, directory) = app_with_games(0);
        fs::write(directory.join("sample.3dsx"), b"not a valid executable").unwrap();

        let mut app = App::new_background(&directory);
        assert!(app.library_scan_receiver.is_some());

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.library_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_library_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_library_scan();

        assert!(app.library_scan_receiver.is_none());
        assert_eq!(app.library.entries().len(), 1);
        assert_eq!(app.library.entries()[0].title, "sample");

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_scan_honors_cancellation_before_reading_a_directory() {
        let (_app, directory) = app_with_games(0);
        let root = directory.join("folder-picker-cancel-root");
        fs::create_dir_all(&root).unwrap();
        let cancelled = AtomicBool::new(true);

        let error = scan_folder_picker_directory(&root, &root, Some(&cancelled)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_loading_state_clears_when_scan_result_is_applied() {
        let (_app, directory) = app_with_games(0);
        let root = directory.join("folder-picker-loading-state");
        fs::create_dir_all(&root).unwrap();

        let mut picker = FolderPickerState::open_deferred(root.clone()).unwrap();
        assert!(picker.is_scanning());

        let scan = scan_folder_picker_directory(&root, &root, None).unwrap();
        picker.apply_scan(scan);
        assert!(!picker.is_scanning());
        assert!(picker.directories().is_empty());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_initial_scan_runs_off_the_frame_thread() {
        let (mut app, directory) = app_with_games(0);
        let root = directory.join("folder-picker-async-root");
        fs::create_dir_all(root.join("Games")).unwrap();
        fs::create_dir_all(root.join("Documents")).unwrap();

        app.storage_access = StorageAccess::Granted;
        app.storage_root = Some(root.clone());
        app.screen = Screen::Library;
        app.open_folder_entry();

        assert!(app.folder_picker_scan_receiver.is_some());
        assert!(app.folder_picker.as_ref().unwrap().directories().is_empty());
        assert_eq!(
            app.folder_picker.as_ref().unwrap().notice(),
            Some("LENDO SUBPASTAS...")
        );

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.folder_picker_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_folder_picker_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_folder_picker_scan();

        let names: Vec<String> = app
            .folder_picker
            .as_ref()
            .unwrap()
            .directories()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Documents".to_string(), "Games".to_string()]);
        assert!(app.folder_picker_scan_receiver.is_none());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_shortcuts_target_common_android_locations() {
        let root = Path::new("/storage/emulated/0");
        assert_eq!(
            folder_picker_shortcut_target(
                root,
                FolderPickerPurpose::Library,
                FolderPickerShortcut::Downloads,
            ),
            root.join("Download")
        );
        assert_eq!(
            folder_picker_shortcut_target(
                root,
                FolderPickerPurpose::Library,
                FolderPickerShortcut::Primary,
            ),
            root.join("Aceris").join("games")
        );
        assert_eq!(
            folder_picker_shortcut_target(
                root,
                FolderPickerPurpose::Wallpaper,
                FolderPickerShortcut::Primary,
            ),
            root.join("Pictures")
        );
    }

    #[test]
    fn folder_picker_keeps_touch_targets_large_on_small_portrait_surfaces() {
        let layout = folder_picker_layout(320, 720).unwrap();
        assert!(layout.parent.height >= 48);
        assert!(layout.shortcut_root.height >= 48);
        assert!(layout.row_height >= 48);
        assert!(layout.use_current.height >= 48);
        assert!(layout.cancel.height >= 48);
    }

    #[test]
    fn caught_panics_become_readable_messages() {
        let payload = std::panic::catch_unwind(|| panic!("boom {}", 7)).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "boom 7");
        let payload = std::panic::catch_unwind(|| panic!("fixed")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "fixed");
        let payload = std::panic::catch_unwind(|| std::panic::panic_any(5u8)).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "causa desconhecida");
    }

    fn right_edge(layout: FolderPickerLayout) -> usize {
        layout.list_x + layout.list_width
    }

    /// Development aid: `ACERIS_PICKER_SNAPSHOT_DIR=<dir> cargo test -- --ignored picker_snapshots`.
    #[test]
    #[ignore]
    fn picker_snapshots() {
        let Some(out) = std::env::var_os("ACERIS_PICKER_SNAPSHOT_DIR").map(PathBuf::from) else {
            return;
        };
        fs::create_dir_all(&out).unwrap();
        let root = unique_temp_dir("picker-snapshot");
        for name in [
            "Android",
            "Download",
            "DCIM",
            "Documents",
            "Music",
            "Pictures",
            "Aceris",
            "Movies",
            "Podcasts",
        ] {
            fs::create_dir_all(root.join("emulated").join("0").join(name)).unwrap();
        }
        let mut picker = FolderPickerState::open(root.join("emulated").join("0")).unwrap();
        picker.selected = 1;
        for (width, height, touch, name) in [
            (2400u32, 1080u32, true, "picker_phone_touch.png"),
            (2400, 1080, false, "picker_phone_pad.png"),
            (1280, 720, false, "picker_pc.png"),
        ] {
            let mut frame = vec![30u8; (width * height * 4) as usize];
            let ok = render_folder_picker_overlay(
                &mut frame,
                width,
                height,
                &picker,
                FolderPickerPurpose::Library,
                "pt",
                FolderPickerPalette {
                    panel: brand::SURFACE_PANEL,
                    card: brand::SURFACE_CARD,
                    selected: brand::SURFACE_SELECTED,
                    button: brand::SURFACE_BUTTON,
                    border: brand::BORDER,
                    accent: 0xE8_44_6A,
                    touch,
                },
            );
            assert!(ok);
            let png =
                aceris_core::video::png::encode_rgba8(width as usize, height as usize, &frame)
                    .unwrap();
            fs::write(out.join(name), png).unwrap();
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn folder_picker_controls_never_overlap_and_stay_inside_the_panel() {
        // Short landscape phones, tall phones and a tablet.
        for (width, height) in [
            (2400, 1080),
            (1604, 720),
            (1080, 2400),
            (800, 480),
            (1920, 1200),
        ] {
            let layout = folder_picker_layout(width, height).unwrap();
            let bottom = |rect: FolderPickerRect| rect.y + rect.height;
            let panel_bottom = layout.panel.y + layout.panel.height;
            if layout.landscape {
                let right = |rect: FolderPickerRect| rect.x + rect.width;
                let panel_right = layout.panel.x + layout.panel.width;
                // Location cards stack in the left column above the hint line.
                let cards = [
                    layout.shortcut_root,
                    layout.shortcut_downloads,
                    layout.shortcut_primary,
                    layout.parent,
                ];
                for pair in cards.windows(2) {
                    assert!(bottom(pair[0]) <= pair[1].y, "{width}x{height}");
                }
                assert!(bottom(cards[3]) <= layout.hint_y, "{width}x{height}");
                assert!(right(cards[0]) <= layout.list_x, "{width}x{height}");
                // Actions sit on the title row without touching each other.
                assert!(
                    right(layout.use_current) <= layout.cancel.x,
                    "{width}x{height}"
                );
                assert!(right(layout.cancel) <= panel_right, "{width}x{height}");
                assert!(
                    bottom(layout.use_current) <= layout.path_y,
                    "{width}x{height}"
                );
                // The list ends above the hint and stays inside the panel.
                let rows_bottom = layout.list_top
                    + layout.visible_rows * layout.row_height
                    + (layout.visible_rows - 1) * layout.row_gap;
                assert!(rows_bottom <= layout.hint_y, "{width}x{height}");
                assert!(
                    layout.hint_y + layout.hint_height <= panel_bottom,
                    "{width}x{height}"
                );
                assert!(right_edge(layout) <= panel_right, "{width}x{height}");
                assert!(layout.visible_rows >= 3, "{width}x{height}");
                // Touch targets stay comfortable.
                assert!(layout.row_height >= 40 * layout.scale, "{width}x{height}");
                continue;
            }
            let rows_bottom = layout.list_top
                + layout.visible_rows * layout.row_height
                + (layout.visible_rows - 1) * layout.row_gap;
            assert!(
                bottom(layout.parent) <= layout.shortcut_root.y,
                "{width}x{height}"
            );
            assert!(
                bottom(layout.shortcut_root) <= layout.list_top,
                "{width}x{height}"
            );
            assert!(rows_bottom <= layout.hint_y, "{width}x{height}");
            assert!(
                layout.hint_y + layout.hint_height <= layout.use_current.y,
                "{width}x{height}"
            );
            assert!(
                bottom(layout.use_current) <= panel_bottom,
                "{width}x{height}"
            );
            assert!(bottom(layout.cancel) <= panel_bottom, "{width}x{height}");
            assert!(
                layout.title_y + layout.title_band <= layout.parent.y,
                "{width}x{height}"
            );
            assert!(layout.visible_rows >= 2, "{width}x{height}");
        }
    }

    #[test]
    fn folder_picker_shortcut_buttons_are_touch_targets() {
        let directory = unique_temp_dir("folder-picker-shortcut-hit-test");
        fs::create_dir_all(&directory).unwrap();
        let picker = FolderPickerState::open(directory.clone()).unwrap();
        let layout = folder_picker_layout(800, 1000).unwrap();
        let center = |rect: FolderPickerRect| {
            (
                (rect.x + rect.width / 2) as i32,
                (rect.y + rect.height / 2) as i32,
            )
        };

        for (rect, shortcut) in [
            (layout.shortcut_root, FolderPickerShortcut::Root),
            (layout.shortcut_downloads, FolderPickerShortcut::Downloads),
            (layout.shortcut_primary, FolderPickerShortcut::Primary),
        ] {
            let (x, y) = center(rect);
            assert_eq!(
                folder_picker_hit_test(800, 1000, x, y, &picker),
                Some(FolderPickerHit::Shortcut(shortcut))
            );
        }

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_shortcut_buttons_navigate_common_locations() {
        let (mut app, directory) = app_with_games(0);
        let root = directory.join("shared-storage");
        let games = root.join("Aceris").join("games");
        let downloads = root.join("Download");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(&downloads).unwrap();

        app.storage_access = StorageAccess::Granted;
        app.storage_root = Some(root.clone());
        app.screen = Screen::Library;
        app.open_folder_entry();
        wait_for_folder_picker_scan(&mut app);

        assert!(app.key(100, true), "Android Y opens the games shortcut");
        wait_for_folder_picker_scan(&mut app);
        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            fs::canonicalize(&games).unwrap()
        );

        assert!(app.key(103, true), "Android R opens Downloads");
        wait_for_folder_picker_scan(&mut app);
        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            fs::canonicalize(&downloads).unwrap()
        );

        assert!(app.key(99, true), "Android X returns to storage root");
        wait_for_folder_picker_scan(&mut app);
        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            fs::canonicalize(&root).unwrap()
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_navigation_scans_selected_directories_asynchronously() {
        let (mut app, directory) = app_with_games(0);
        let root = directory.join("folder-picker-async-navigation");
        let games = root.join("Games");
        fs::create_dir_all(games.join("Nested")).unwrap();
        fs::create_dir_all(root.join("Documents")).unwrap();

        app.storage_access = StorageAccess::Granted;
        app.storage_root = Some(root.clone());
        app.screen = Screen::Library;
        app.open_folder_entry();

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.folder_picker_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_folder_picker_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_folder_picker_scan();

        let games_index = app
            .folder_picker
            .as_ref()
            .unwrap()
            .directories()
            .iter()
            .position(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy() == "Games")
            })
            .unwrap();
        app.folder_picker.as_mut().unwrap().select(games_index);
        app.enter_folder_picker_selection();

        assert!(app.folder_picker_scan_receiver.is_some());
        assert!(app.folder_picker.as_ref().unwrap().directories().is_empty());

        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while app.folder_picker_scan_receiver.is_some() && Instant::now() < deadline {
            app.poll_folder_picker_scan();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.poll_folder_picker_scan();

        assert_eq!(
            app.folder_picker.as_ref().unwrap().current_path(),
            fs::canonicalize(&games).unwrap()
        );
        assert_eq!(
            app.folder_picker.as_ref().unwrap().directories()[0]
                .file_name()
                .unwrap()
                .to_string_lossy(),
            "Nested"
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn folder_picker_analog_navigation_repeats_while_the_stick_is_held() {
        let (_initial_app, directory) = app_with_games(0);
        let root = directory.join("storage");
        for name in ["Alpha", "Beta", "Gamma"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }

        let mut app = App::new(&directory);
        app.set_storage_access(true, Some(root));
        app.screen = Screen::Library;
        app.open_folder_entry();
        assert_eq!(*app.screen(), Screen::FolderPicker);
        wait_for_folder_picker_scan(&mut app);
        assert!(
            app.folder_picker
                .as_ref()
                .unwrap()
                .directories()
                .iter()
                .any(|path| path.file_name().is_some_and(|name| name == "Gamma"))
        );

        assert!(app.set_gamepad_axes(0.0, 1.0));
        assert_eq!(app.folder_picker.as_ref().unwrap().selected, 1);

        // Held direction repeats only after the shared repeat delay.
        assert!(app.set_gamepad_axes(0.0, 1.0));
        assert_eq!(app.folder_picker.as_ref().unwrap().selected, 1);
        std::thread::sleep(launcher_nav::REPEAT_DELAY + std::time::Duration::from_millis(40));
        assert!(app.set_gamepad_axes(0.0, 1.0));
        assert_eq!(app.folder_picker.as_ref().unwrap().selected, 2);

        app.set_gamepad_axes(0.0, 0.0);
        assert_eq!(app.nav_stick, 0);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn android_pause_clears_transient_input_without_discarding_the_app_state() {
        let (mut app, directory) = app_with_games(0);
        app.screen = Screen::Library;
        app.system = Some(System::new());
        {
            let input = app.system.as_mut().unwrap().input_mut();
            input.set_buttons(pad::A | pad::B);
            input.set_circle_pad(80, -60);
            input.touch(24, 32);
            let before_pause = input.snapshot();
            assert_eq!(before_pause.held, pad::A | pad::B);
            assert_eq!(before_pause.circle_pad, (80, -60));
            assert_eq!(before_pause.touch, Some((24, 32)));
        }
        app.key_mask = u32::MAX;
        app.gamepad_button_mask = u16::MAX;
        app.gamepad_trigger_axis_mask = u16::MAX;
        app.nav_stick = NAV_UP;
        app.nav_keys = NAV_DOWN;
        app.pointers.insert(0, (12.0, 34.0));
        app.library_tap = Some((12, 34));
        app.folder_picker_tap = Some((12, 34));
        app.library_touch_moved = true;
        app.folder_picker_touch_moved = true;
        app.menu_tap = Some((12, 34));
        app.menu_button_pointer = Some(0);
        app.control_drag = Some((0, 1));
        app.control_resize = Some((0, 1, 2, 0.5, 1, 3));

        app.on_pause();

        assert_eq!(app.key_mask, 0);
        assert_eq!(app.gamepad_button_mask, 0);
        assert_eq!(app.gamepad_trigger_axis_mask, 0);
        assert_eq!(app.nav_stick, 0);
        assert_eq!(app.nav_keys, 0);
        assert!(app.pointers.is_empty());
        assert!(app.library_tap.is_none());
        assert!(app.folder_picker_tap.is_none());
        assert!(!app.library_touch_moved);
        assert!(!app.folder_picker_touch_moved);
        assert!(app.menu_tap.is_none());
        assert!(app.menu_button_pointer.is_none());
        assert!(app.control_drag.is_none());
        assert!(app.control_resize.is_none());
        assert_eq!(*app.screen(), Screen::Library);
        assert!(app.system.is_some());
        let after_pause = app.system.as_mut().unwrap().input_mut().snapshot();
        assert_eq!(after_pause.held, 0);
        assert_eq!(after_pause.released, pad::A | pad::B);
        assert_eq!(after_pause.circle_pad, (0, 0));
        assert_eq!(after_pause.touch, None);

        fs::remove_dir_all(directory).ok();
    }
}
