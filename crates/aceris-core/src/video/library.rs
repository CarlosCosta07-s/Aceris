//! Game library screen: the list shown after the intro, where a game is chosen.
//!
//! This module only holds state and draws RGBA frames; frontends feed it
//! keyboard, mouse or touch input and decide what "launch" means.

use super::font;
use super::frontend::{VirtualControlPositions, VirtualControlPreset};
use crate::game_identity::GameIdentity;
use crate::loader::cia::{CiaArchiveReader, tmd::CONTENT_TYPE_ENCRYPTED};
use crate::loader::ncsd::NcsdImageReader;
use crate::loader::smdh::{SMDH_FILE_SIZE, Smdh, SmdhApplicationTitle, SmdhIcon};
use crate::loader::threedsx::ThreeDsxImage;
use aceris_common::{brand, ui};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Draws legacy library text with the same hierarchy used by responsive screens.
/// Headings and selected-size labels use the shared semibold weight; compact
/// metadata remains regular so dense screens keep their original fit.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    canvas: &mut [u8],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    scale: usize,
    text: &str,
    color: [u8; 3],
) {
    let weight = if scale >= 2 {
        font::TextWeight::Semibold
    } else {
        font::TextWeight::Regular
    };
    font::draw_text_with_weight(canvas, width, height, x, y, scale, text, color, weight);
}

/// Canvas size the layout is designed for.
pub const WIDTH: usize = 400;
/// Canvas height the layout is designed for.
pub const HEIGHT: usize = 480;

const HEADER_HEIGHT: i32 = 56;
const ROW_HEIGHT: i32 = 28;
const LIST_TOP: i32 = HEADER_HEIGHT + 8;
const FOOTER_TOP: i32 = 452;
/// Rows visible at once.
pub const VISIBLE_ROWS: usize = ((FOOTER_TOP - 22 - LIST_TOP) / ROW_HEIGHT) as usize;
const TEXT_SCALE: usize = 2;
const MARGIN: i32 = 20;
const VISIBLE_SCAN_DIRECTORIES: usize = 3;

/// One game in the library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub title: String,
    pub path: PathBuf,
}

/// Completed result of a library scan. The heavy directory traversal and
/// metadata/artwork loading can run on a worker thread; the frontend applies
/// this value on its normal UI thread once the worker finishes.
pub struct LibraryScanResult {
    entries: Vec<Entry>,
    cover_images: HashMap<PathBuf, CoverImage>,
    smdh_titles: HashMap<PathBuf, SmdhApplicationTitle>,
    inaccessible_roots: usize,
    inaccessible_subdirectories: usize,
    directory_entry_errors: usize,
}

#[derive(Default)]
struct DirectoryScanReport {
    entries: Vec<Entry>,
    inaccessible_roots: usize,
    inaccessible_subdirectories: usize,
    directory_entry_errors: usize,
}

/// Cached artwork used by the game library. Embedded SMDH icons and user
/// supplied cover images share the same renderer and are loaded off the frame path.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverImage {
    width: u16,
    height: u16,
    pixels_rgba8: Vec<u8>,
    is_custom_art: bool,
}

impl From<SmdhIcon> for CoverImage {
    fn from(icon: SmdhIcon) -> Self {
        Self {
            width: icon.width,
            height: icon.height,
            pixels_rgba8: icon.pixels_rgba8,
            is_custom_art: false,
        }
    }
}

/// Which launcher page is currently visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryPage {
    #[default]
    Home,
    Games,
    Favorites,
    Recent,
    Homebrew,
    Settings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LibraryViewMode {
    #[default]
    Grid,
    List,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LibraryPreferences {
    sort_descending: bool,
    view_mode: LibraryViewMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HomeFocus {
    #[default]
    Games,
    Actions,
    Navigation,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SettingsSection {
    #[default]
    Library,
    Performance,
    Controls,
    Audio,
    Personalization,
}

impl SettingsSection {
    const ALL: [Self; 5] = [
        Self::Library,
        Self::Performance,
        Self::Controls,
        Self::Audio,
        Self::Personalization,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Library => "BIBLIOTECA",
            Self::Performance => "DESEMPENHO",
            Self::Controls => "CONTROLES",
            Self::Audio => "ÁUDIO",
            Self::Personalization => "PERSONALIZAÇÃO",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Library => "Pastas monitoradas, importação e organização da coleção",
            Self::Performance => "Ajustes de execução, controle físico e áudio",
            Self::Controls => "Visibilidade e aparência dos controles de toque",
            Self::Audio => "Volume e saída de som da emulação",
            Self::Personalization => "Idioma, tema e movimento da interface",
        }
    }

    fn move_by(self, delta: i32) -> Self {
        let current = Self::ALL
            .iter()
            .position(|section| *section == self)
            .unwrap_or(0);
        let next = (current as i32 + delta.signum()).clamp(0, Self::ALL.len() as i32 - 1);
        Self::ALL[next as usize]
    }
}

/// Host presentation mode. This is separate from guest PICA200 rendering settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HostPresentationMode {
    /// Synchronized presentation with the safest default behavior.
    #[default]
    VSync,
    /// Prefer a low-latency, non-tearing swapchain mode when available.
    LowLatency,
    /// Prefer unsynchronized presentation; some displays may show tearing.
    Immediate,
}

impl HostPresentationMode {
    const fn id(self) -> &'static str {
        match self {
            Self::VSync => "vsync",
            Self::LowLatency => "low-latency",
            Self::Immediate => "immediate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vsync" => Some(Self::VSync),
            "low-latency" => Some(Self::LowLatency),
            "immediate" => Some(Self::Immediate),
            _ => None,
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::VSync => Self::LowLatency,
            Self::LowLatency => Self::Immediate,
            Self::Immediate => Self::VSync,
        }
    }

    fn label(self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (Self::VSync, _) => "VSync",
            (Self::LowLatency, UiLanguage::PortugueseBr) => "Baixa latência",
            (Self::LowLatency, UiLanguage::English) => "Low latency",
            (Self::LowLatency, UiLanguage::Spanish) => "Baja latencia",
            (Self::Immediate, UiLanguage::PortugueseBr) => "Imediato",
            (Self::Immediate, UiLanguage::English) => "Immediate",
            (Self::Immediate, UiLanguage::Spanish) => "Inmediato",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostPresentationSettings {
    mode: HostPresentationMode,
    max_frame_latency: u8,
}

impl Default for HostPresentationSettings {
    fn default() -> Self {
        Self {
            mode: HostPresentationMode::VSync,
            max_frame_latency: 2,
        }
    }
}

impl HostPresentationSettings {
    fn parse(contents: &str) -> Self {
        let mut settings = Self::default();
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "mode" => {
                    if let Some(mode) = HostPresentationMode::parse(value) {
                        settings.mode = mode;
                    }
                }
                "max_frame_latency" => {
                    if let Ok(value) = value.trim().parse::<u8>() {
                        if (1..=3).contains(&value) {
                            settings.max_frame_latency = value;
                        }
                    }
                }
                _ => {}
            }
        }
        settings
    }

    fn serialize(self) -> String {
        format!(
            "# Aceris global host presentation settings\nmode={}\nmax_frame_latency={}\n",
            self.mode.id(),
            self.max_frame_latency
        )
    }
}

/// Identifies a row of the settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingId {
    AddFolder,
    Refresh,
    Recursive,
    ViewMode,
    SortOrder,
    RemoveFolder(usize),
    PerformanceMode,
    ShowFpsCounter,
    PresentationMode,
    PresentationLatency,
    Deadzone,
    SpeedLimit,
    Volume,
    Mute,
    SimulateHeadphones,
    VirtualControls,
    VirtualOpacity,
    VirtualSize,
    VirtualLayout,
    Language,
    Theme,
    Accent,
    Backdrop,
    WallpaperFolder,
    Dim,
    Motion,
    MotionSpeed,
    StatusBar,
    Hints,
    Typeface,
}

struct SettingRow {
    id: SettingId,
    label: String,
    detail: String,
    value: super::console_ui::SettingsValue,
    enabled: bool,
}

/// Frame-rate independent shelf motion: the camera position and the focus
/// position chase their targets with an exponential ease, so scrolling stays
/// smooth at 30, 60 or 120 fps and while a finger is dragging.
#[derive(Clone, Copy, Debug, Default)]
struct ShelfAnimation {
    position: f32,
    focus: f32,
    last_update: Option<Instant>,
}

/// Seconds-to-settle tuning for shelf motion (larger is snappier).
const SHELF_CAMERA_RATE: f32 = 13.0;
const SHELF_FOCUS_RATE: f32 = 18.0;
const SHELF_MAX_FRAME_DT: f32 = 0.05;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiLanguage {
    #[default]
    PortugueseBr,
    English,
    Spanish,
}
impl UiLanguage {
    const fn next(self) -> Self {
        match self {
            Self::PortugueseBr => Self::English,
            Self::English => Self::Spanish,
            Self::Spanish => Self::PortugueseBr,
        }
    }
    const fn id(self) -> &'static str {
        match self {
            Self::PortugueseBr => "pt-BR",
            Self::English => "en",
            Self::Spanish => "es",
        }
    }
    const fn label(self) -> &'static str {
        match self {
            Self::PortugueseBr => "Português (Brasil)",
            Self::English => "English",
            Self::Spanish => "Español",
        }
    }
}

impl super::console_ui::BackdropLanguage for UiLanguage {
    fn pick(self, pt: &'static str, en: &'static str, es: &'static str) -> &'static str {
        match self {
            Self::PortugueseBr => pt,
            Self::English => en,
            Self::Spanish => es,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiTheme {
    #[default]
    Aceris,
    Midnight,
    Ocean,
    Forest,
    Graphite,
    Sunset,
    Aurora,
    Oled,
    Indigo,
    Glacier,
    Ember,
    Mint,
}
impl UiTheme {
    const fn next(self) -> Self {
        match self {
            Self::Aceris => Self::Midnight,
            Self::Midnight => Self::Ocean,
            Self::Ocean => Self::Forest,
            Self::Forest => Self::Graphite,
            Self::Graphite => Self::Sunset,
            Self::Sunset => Self::Aurora,
            Self::Aurora => Self::Oled,
            Self::Oled => Self::Indigo,
            Self::Indigo => Self::Glacier,
            Self::Glacier => Self::Ember,
            Self::Ember => Self::Mint,
            Self::Mint => Self::Aceris,
        }
    }
    const fn id(self) -> &'static str {
        match self {
            Self::Aceris => "aceris",
            Self::Midnight => "midnight",
            Self::Ocean => "ocean",
            Self::Forest => "forest",
            Self::Graphite => "graphite",
            Self::Sunset => "sunset",
            Self::Aurora => "aurora",
            Self::Oled => "oled",
            Self::Indigo => "indigo",
            Self::Glacier => "glacier",
            Self::Ember => "ember",
            Self::Mint => "mint",
        }
    }
    const fn label(self) -> &'static str {
        match self {
            Self::Aceris => "Aceris Original",
            Self::Midnight => "Aceris Midnight",
            Self::Ocean => "Aceris Ocean",
            Self::Forest => "Aceris Forest",
            Self::Graphite => "Aceris Graphite",
            Self::Sunset => "Aceris Sunset",
            Self::Aurora => "Aceris Aurora",
            Self::Oled => "Aceris OLED",
            Self::Indigo => "Aceris Indigo",
            Self::Glacier => "Aceris Glacier",
            Self::Ember => "Aceris Ember",
            Self::Mint => "Aceris Mint",
        }
    }
}

/// Highlight colour used for focus rings and selection markers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiAccent {
    /// The red of the Aceris brand.
    #[default]
    Cherry,
    Leaf,
    Sky,
    Gold,
    Orchid,
    Aqua,
}
impl UiAccent {
    const ALL: [Self; 6] = [
        Self::Cherry,
        Self::Leaf,
        Self::Sky,
        Self::Gold,
        Self::Orchid,
        Self::Aqua,
    ];
    fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|accent| *accent == self)
            .unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
    const fn id(self) -> &'static str {
        match self {
            Self::Cherry => "cherry",
            Self::Leaf => "leaf",
            Self::Sky => "sky",
            Self::Gold => "gold",
            Self::Orchid => "orchid",
            Self::Aqua => "aqua",
        }
    }
    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|accent| accent.id() == id)
    }
    fn label(self, language: UiLanguage) -> &'static str {
        let (pt, en, es) = match self {
            Self::Cherry => ("Cereja", "Cherry", "Cereza"),
            Self::Leaf => ("Folha", "Leaf", "Hoja"),
            Self::Sky => ("Céu", "Sky", "Cielo"),
            Self::Gold => ("Ouro", "Gold", "Oro"),
            Self::Orchid => ("Orquídea", "Orchid", "Orquídea"),
            Self::Aqua => ("Água", "Aqua", "Agua"),
        };
        match language {
            UiLanguage::PortugueseBr => pt,
            UiLanguage::English => en,
            UiLanguage::Spanish => es,
        }
    }
    const fn rgb(self) -> u32 {
        match self {
            Self::Cherry => 0xF2536F,
            Self::Leaf => 0x6FCB6F,
            Self::Sky => 0x4BA3F2,
            Self::Gold => 0xF2B93B,
            Self::Orchid => 0xC07BEA,
            Self::Aqua => 0x3FD0C9,
        }
    }
}

/// How quickly launcher motion (shelf scrolling, focus growth) settles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MotionSpeed {
    Relaxed,
    #[default]
    Normal,
    Quick,
}

impl MotionSpeed {
    const ALL: [Self; 3] = [Self::Relaxed, Self::Normal, Self::Quick];
    fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|speed| *speed == self)
            .unwrap_or(1);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
    const fn id(self) -> &'static str {
        match self {
            Self::Relaxed => "relaxed",
            Self::Normal => "normal",
            Self::Quick => "quick",
        }
    }
    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|speed| speed.id() == id)
    }
    /// Multiplier applied to the shelf easing rates.
    const fn rate_scale(self) -> f32 {
        match self {
            Self::Relaxed => 0.6,
            Self::Normal => 1.0,
            Self::Quick => 1.7,
        }
    }
    fn label(self, language: UiLanguage) -> &'static str {
        let (pt, en, es) = match self {
            Self::Relaxed => ("Suave", "Relaxed", "Suave"),
            Self::Normal => ("Normal", "Normal", "Normal"),
            Self::Quick => ("Rápida", "Quick", "Rápida"),
        };
        match language {
            UiLanguage::PortugueseBr => pt,
            UiLanguage::English => en,
            UiLanguage::Spanish => es,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiPreferences {
    motion_speed: MotionSpeed,
    language: UiLanguage,
    theme: UiTheme,
    motion_enabled: bool,
    wallpaper_enabled: bool,
    typeface: font::Typeface,
    backdrop: super::backdrop::BackdropStyle,
    accent: UiAccent,
    /// Darkening laid over the background, in percent (0..=60).
    dim_percent: u8,
    status_bar_visible: bool,
    hints_visible: bool,
}
impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            language: UiLanguage::PortugueseBr,
            theme: UiTheme::Aceris,
            motion_enabled: true,
            motion_speed: MotionSpeed::Normal,
            wallpaper_enabled: true,
            typeface: font::Typeface::default(),
            backdrop: super::backdrop::BackdropStyle::Gradient,
            accent: UiAccent::default(),
            dim_percent: 0,
            status_bar_visible: true,
            hints_visible: true,
        }
    }
}

const UI_PREFERENCES_FILE: &str = "ui_preferences_v1.txt";
const UI_PREFERENCES_MAGIC: &str = "ACERIS_UI_PREFERENCES_V1";
const CUSTOM_WALLPAPER_DIRECTORY_FILE: &str = "custom_wallpaper_directory_v1.txt";
const CUSTOM_WALLPAPER_DIRECTORY_MAGIC: &str = "ACERIS_CUSTOM_WALLPAPER_DIRECTORY_V1";

fn load_custom_wallpaper_directory(settings_directory: &Path) -> Option<PathBuf> {
    let contents =
        fs::read_to_string(settings_directory.join(CUSTOM_WALLPAPER_DIRECTORY_FILE)).ok()?;
    let mut lines = contents.lines();
    if lines.next() != Some(CUSTOM_WALLPAPER_DIRECTORY_MAGIC) {
        return None;
    }
    let path = PathBuf::from(lines.next()?);
    if lines.next().is_some() || path.as_os_str().is_empty() {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    path.is_dir().then_some(path)
}

fn save_custom_wallpaper_directory(
    settings_directory: &Path,
    directory: Option<&Path>,
) -> std::io::Result<()> {
    fs::create_dir_all(settings_directory)?;
    let file = settings_directory.join(CUSTOM_WALLPAPER_DIRECTORY_FILE);
    match directory {
        Some(directory) => {
            let directory = fs::canonicalize(directory)?;
            if !directory.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "custom wallpaper path is not a directory",
                ));
            }
            let path = directory.to_str().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "custom wallpaper path is not valid UTF-8",
                )
            })?;
            if path.contains('\n') || path.contains('\r') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "custom wallpaper path contains a line break",
                ));
            }
            fs::write(
                file,
                format!("{CUSTOM_WALLPAPER_DIRECTORY_MAGIC}\n{path}\n"),
            )
        }
        None => match fs::remove_file(file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn load_ui_preferences(directory: &Path) -> UiPreferences {
    let Ok(contents) = fs::read_to_string(directory.join(UI_PREFERENCES_FILE)) else {
        return UiPreferences::default();
    };
    let mut lines = contents.lines();
    if lines.next() != Some(UI_PREFERENCES_MAGIC) {
        return UiPreferences::default();
    }

    let mut language = None;
    let mut theme = None;
    let mut motion_enabled = None;
    let mut motion_speed = None;
    let mut wallpaper_enabled = None;
    let mut typeface = None;
    let mut backdrop = None;
    let mut accent = None;
    let mut dim_percent = None;
    let mut status_bar_visible = None;
    let mut hints_visible = None;
    for line in lines {
        let Some((key, value)) = line.split_once('=') else {
            return UiPreferences::default();
        };
        match (key, value) {
            ("language", "pt-BR") if language.is_none() => {
                language = Some(UiLanguage::PortugueseBr)
            }
            ("language", "en") if language.is_none() => language = Some(UiLanguage::English),
            ("language", "es") if language.is_none() => language = Some(UiLanguage::Spanish),
            ("theme", "aceris") if theme.is_none() => theme = Some(UiTheme::Aceris),
            ("theme", "midnight") if theme.is_none() => theme = Some(UiTheme::Midnight),
            ("theme", "ocean") if theme.is_none() => theme = Some(UiTheme::Ocean),
            ("theme", "forest") if theme.is_none() => theme = Some(UiTheme::Forest),
            ("theme", "graphite") if theme.is_none() => theme = Some(UiTheme::Graphite),
            ("theme", "sunset") if theme.is_none() => theme = Some(UiTheme::Sunset),
            ("theme", "aurora") if theme.is_none() => theme = Some(UiTheme::Aurora),
            ("theme", "oled") if theme.is_none() => theme = Some(UiTheme::Oled),
            ("theme", "indigo") if theme.is_none() => theme = Some(UiTheme::Indigo),
            ("theme", "glacier") if theme.is_none() => theme = Some(UiTheme::Glacier),
            ("theme", "ember") if theme.is_none() => theme = Some(UiTheme::Ember),
            ("theme", "mint") if theme.is_none() => theme = Some(UiTheme::Mint),
            ("motion", "true") if motion_enabled.is_none() => motion_enabled = Some(true),
            ("motion", "false") if motion_enabled.is_none() => motion_enabled = Some(false),
            ("motion_speed", id) if motion_speed.is_none() => match MotionSpeed::from_id(id) {
                Some(value) => motion_speed = Some(value),
                None => return UiPreferences::default(),
            },
            ("wallpaper", "true") if wallpaper_enabled.is_none() => wallpaper_enabled = Some(true),
            ("wallpaper", "false") if wallpaper_enabled.is_none() => {
                wallpaper_enabled = Some(false)
            }
            ("font", "nunito") if typeface.is_none() => typeface = Some(font::Typeface::Nunito),
            ("backdrop", id) if backdrop.is_none() => {
                match super::backdrop::BackdropStyle::from_id(id) {
                    Some(style) => backdrop = Some(style),
                    None => return UiPreferences::default(),
                }
            }
            ("accent", id) if accent.is_none() => match UiAccent::from_id(id) {
                Some(value) => accent = Some(value),
                None => return UiPreferences::default(),
            },
            ("dim", value) if dim_percent.is_none() => match value.parse::<u8>() {
                Ok(value) if value <= 60 => dim_percent = Some(value),
                _ => return UiPreferences::default(),
            },
            ("status_bar", "true") if status_bar_visible.is_none() => {
                status_bar_visible = Some(true)
            }
            ("status_bar", "false") if status_bar_visible.is_none() => {
                status_bar_visible = Some(false)
            }
            ("hints", "true") if hints_visible.is_none() => hints_visible = Some(true),
            ("hints", "false") if hints_visible.is_none() => hints_visible = Some(false),
            ("font", "inter") if typeface.is_none() => typeface = Some(font::Typeface::Inter),
            ("font", "atkinson-hyperlegible") if typeface.is_none() => {
                typeface = Some(font::Typeface::AtkinsonHyperlegible)
            }
            ("font", "aceris-pixel") if typeface.is_none() => {
                typeface = Some(font::Typeface::AcerisPixel)
            }
            _ => return UiPreferences::default(),
        }
    }

    match (language, theme, motion_enabled) {
        (Some(language), Some(theme), Some(motion_enabled)) => UiPreferences {
            language,
            theme,
            motion_enabled,
            motion_speed: motion_speed.unwrap_or_default(),
            wallpaper_enabled: wallpaper_enabled.unwrap_or(true),
            typeface: typeface.unwrap_or_default(),
            // Files from before animated backgrounds: "wallpaper=false" meant
            // a flat surface.
            backdrop: backdrop.unwrap_or(if wallpaper_enabled == Some(false) {
                super::backdrop::BackdropStyle::Plain
            } else {
                super::backdrop::BackdropStyle::Gradient
            }),
            accent: accent.unwrap_or_default(),
            dim_percent: dim_percent.unwrap_or(0),
            status_bar_visible: status_bar_visible.unwrap_or(true),
            hints_visible: hints_visible.unwrap_or(true),
        },
        _ => UiPreferences::default(),
    }
}

fn save_ui_preferences(directory: &Path, preferences: UiPreferences) -> std::io::Result<()> {
    fs::create_dir_all(directory)?;
    let contents = format!(
        "{UI_PREFERENCES_MAGIC}\nlanguage={}\ntheme={}\nmotion={}\nmotion_speed={}\nwallpaper={}\nfont={}\nbackdrop={}\naccent={}\ndim={}\nstatus_bar={}\nhints={}\n",
        preferences.language.id(),
        preferences.theme.id(),
        preferences.motion_enabled,
        preferences.motion_speed.id(),
        preferences.wallpaper_enabled,
        preferences.typeface.id(),
        preferences.backdrop.id(),
        preferences.accent.id(),
        preferences.dim_percent,
        preferences.status_bar_visible,
        preferences.hints_visible,
    );
    fs::write(directory.join(UI_PREFERENCES_FILE), contents)
}

/// File-name extension filter for the game collection.
///
/// This describes the container extension only; it does not imply that every
/// file can be installed or that its contents are supported by the loader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryFormatFilter {
    #[default]
    All,
    ThreeDs,
    Cci,
    Cia,
    ThreeDsX,
}

impl LibraryFormatFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::ThreeDs,
            Self::ThreeDs => Self::Cci,
            Self::Cci => Self::Cia,
            Self::Cia => Self::ThreeDsX,
            Self::ThreeDsX => Self::All,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::All => "TODOS",
            Self::ThreeDs => ".3DS",
            Self::Cci => ".CCI",
            Self::Cia => ".CIA",
            Self::ThreeDsX => ".3DSX",
        }
    }

    fn matches_path(self, path: &Path) -> bool {
        let extension = path.extension().and_then(|value| value.to_str());
        match self {
            Self::All => true,
            Self::ThreeDs => extension.is_some_and(|value| value.eq_ignore_ascii_case("3ds")),
            Self::Cci => extension.is_some_and(|value| value.eq_ignore_ascii_case("cci")),
            Self::Cia => extension.is_some_and(|value| value.eq_ignore_ascii_case("cia")),
            Self::ThreeDsX => extension.is_some_and(|value| value.eq_ignore_ascii_case("3dsx")),
        }
    }
}

/// What a click did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickResult {
    /// The click hit nothing.
    Ignored,
    /// A row was selected.
    Selected,
    /// The already selected row was clicked again: launch it.
    Activated,
}

/// The profile scope used when the Android virtual-control editor changes a layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VirtualControlEditScope {
    /// Changes the shared layout inherited by games without a title override.
    #[default]
    Global,
    /// Changes only the currently loaded, validated title ID.
    Game,
}

/// Library state.
#[derive(Clone, Debug)]
pub struct Library {
    entries: Vec<Entry>,
    cover_images: HashMap<PathBuf, CoverImage>,
    /// Localized SMDH title metadata, loaded alongside icons and never during rendering.
    smdh_titles: HashMap<PathBuf, SmdhApplicationTitle>,
    selected: usize,
    first_visible: usize,
    directory_label: String,
    scan_config: LibraryScanConfig,
    scan_directory_offset: usize,
    scan_settings_directory: PathBuf,
    status: Option<String>,
    page: LibraryPage,
    settings_section: SettingsSection,
    ui_preferences: UiPreferences,
    animation_frame: Cell<u64>,
    shelf_animation: Cell<ShelfAnimation>,
    page_entered: Cell<Option<Instant>>,
    section_entered: Cell<Option<Instant>>,
    shelf_drag_cards: Cell<f32>,
    settings_controls_focused: bool,
    settings_control_selected: usize,
    home_focus: HomeFocus,
    home_action_selected: usize,
    home_navigation_selected: usize,
    favorites: std::collections::HashSet<String>,
    recent: Vec<String>,
    sort_descending: bool,
    view_mode: LibraryViewMode,
    format_filter: LibraryFormatFilter,
    search_query: String,
    search_focused: bool,
    input_method: super::console_ui::InputMethod,
    /// Last desktop pointer location in logical launcher coordinates.
    mouse_position: Option<(i32, i32)>,
    scan_path_input_focused: bool,
    folder_picker_requested: bool,
    /// In-app folder browser (hosts without a picker of their own).
    folder_browser: Option<super::folder_browser::FolderBrowser>,
    folder_browser_hosting: Option<(Vec<super::folder_browser::Location>, PathBuf)>,
    custom_wallpaper_directory: Option<PathBuf>,
    custom_wallpaper_picker_available: bool,
    custom_wallpaper_picker_requested: bool,
    touch_keyboard_enabled: bool,
    touch_keyboard_open: bool,
    virtual_controls_visible: bool,
    virtual_controls_opacity: u8,
    virtual_controls_size_percent: u8,
    virtual_controls_preset: VirtualControlPreset,
    /// Effective layout displayed by the currently loaded title.
    virtual_control_positions: VirtualControlPositions,
    /// Shared fallback layout inherited by titles without an override.
    global_virtual_control_positions: VirtualControlPositions,
    active_game_identity: Option<GameIdentity>,
    active_game_control_override: bool,
    virtual_control_edit_scope: VirtualControlEditScope,
    external_media_playing: bool,
    external_media_detection_available: bool,
    performance_mode: bool,
    show_fps_counter: bool,
    presentation_settings: HostPresentationSettings,
    simulate_headphones_plugged: bool,
    speed_limit_percent: u16,
    speed_limit_supported: bool,
    audio_volume_percent: u8,
    audio_muted: bool,
    gamepad_deadzone_percent: u8,
}

/// File in the settings folder that persists the opt-in performance mode.
const PERFORMANCE_MODE_FILE: &str = "performance_mode.txt";
const SHOW_FPS_COUNTER_FILE: &str = "show_fps_counter_v1.txt";
const PRESENTATION_SETTINGS_FILE: &str = "presentation.cfg";
const SPEED_LIMIT_FILE: &str = "speed_limit_v1.txt";
const SPEED_LIMIT_MAGIC: &str = "ACERIS_SPEED_LIMIT_V1";
/// Selectable emulation speed limits in percent; 0 removes the limiter.
const SPEED_LIMIT_STEPS: [u16; 6] = [100, 50, 75, 150, 200, 0];
const AUDIO_FILE: &str = "audio_v1.txt";
const AUDIO_MAGIC: &str = "ACERIS_AUDIO_V1";
/// Selectable output volumes in percent.
const AUDIO_VOLUME_STEPS: [u8; 6] = [100, 80, 60, 40, 20, 10];
const SIMULATE_HEADPHONES_FILE: &str = "simulate_headphones_plugged_v1.txt";
const SIMULATE_HEADPHONES_MAGIC: &str = "ACERIS_SIMULATE_HEADPHONES_V1";
const GAMEPAD_SETTINGS_FILE: &str = "gamepad_settings_v1.txt";
const GAMEPAD_SETTINGS_MAGIC: &str = "ACERIS_GAMEPAD_SETTINGS_V1";
const GAMEPAD_DEADZONE_STEPS: [u8; 5] = [8, 12, 16, 20, 24];
const VIRTUAL_CONTROLS_FILE: &str = "virtual_controls_v1.txt";
const VIRTUAL_CONTROLS_MAGIC: &str = "ACERIS_VIRTUAL_CONTROLS_V1";
const VIRTUAL_CONTROLS_OPACITY_FILE: &str = "virtual_controls_opacity_v1.txt";
const VIRTUAL_CONTROLS_OPACITY_MAGIC: &str = "ACERIS_VIRTUAL_CONTROLS_OPACITY_V1";
const VIRTUAL_CONTROLS_OPACITY_STEPS: [u8; 4] = [255, 204, 153, 102];
const VIRTUAL_CONTROLS_SIZE_FILE: &str = "virtual_controls_size_v1.txt";
const VIRTUAL_CONTROLS_SIZE_MAGIC: &str = "ACERIS_VIRTUAL_CONTROLS_SIZE_V1";
const VIRTUAL_CONTROLS_SIZE_STEPS: [u8; 3] = [80, 100, 120];
const VIRTUAL_CONTROLS_PRESET_FILE: &str = "virtual_controls_preset_v1.txt";
const VIRTUAL_CONTROLS_PRESET_MAGIC: &str = "ACERIS_VIRTUAL_CONTROLS_PRESET_V1";
const VIRTUAL_CONTROL_LAYOUT_FILE: &str = "virtual_control_layout_v2.txt";
const LEGACY_VIRTUAL_CONTROL_POSITIONS_FILE: &str = "virtual_control_positions_v1.txt";

/// Missing or malformed settings preserve the default visible-controls state.
fn load_virtual_controls_visible(settings_directory: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(settings_directory.join(VIRTUAL_CONTROLS_FILE)) else {
        return true;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(VIRTUAL_CONTROLS_MAGIC) {
        return true;
    }
    match (lines.next(), lines.next()) {
        (Some("visible=1"), None) => true,
        (Some("visible=0"), None) => false,
        _ => true,
    }
}

fn load_virtual_controls_opacity(settings_directory: &Path) -> u8 {
    let Ok(contents) = fs::read_to_string(settings_directory.join(VIRTUAL_CONTROLS_OPACITY_FILE))
    else {
        return 255;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(VIRTUAL_CONTROLS_OPACITY_MAGIC) {
        return 255;
    }
    let Some(value) = lines.next().and_then(|line| line.strip_prefix("opacity=")) else {
        return 255;
    };
    if lines.next().is_some() {
        return 255;
    }
    value.parse::<u8>().unwrap_or(255)
}

fn load_virtual_controls_size_percent(settings_directory: &Path) -> u8 {
    let Ok(contents) = fs::read_to_string(settings_directory.join(VIRTUAL_CONTROLS_SIZE_FILE))
    else {
        return 100;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(VIRTUAL_CONTROLS_SIZE_MAGIC) {
        return 100;
    }
    let Some(value) = lines
        .next()
        .and_then(|line| line.strip_prefix("size_percent="))
    else {
        return 100;
    };
    if lines.next().is_some() {
        return 100;
    }
    match value.parse::<u8>() {
        Ok(size) if VIRTUAL_CONTROLS_SIZE_STEPS.contains(&size) => size,
        _ => 100,
    }
}

fn load_virtual_controls_preset(settings_directory: &Path) -> VirtualControlPreset {
    let Ok(contents) = fs::read_to_string(settings_directory.join(VIRTUAL_CONTROLS_PRESET_FILE))
    else {
        return VirtualControlPreset::Standard;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(VIRTUAL_CONTROLS_PRESET_MAGIC) {
        return VirtualControlPreset::Standard;
    }
    let Some(value) = lines.next().and_then(|line| line.strip_prefix("preset=")) else {
        return VirtualControlPreset::Standard;
    };
    if lines.next().is_some() {
        return VirtualControlPreset::Standard;
    }
    VirtualControlPreset::from_config_value(value).unwrap_or_default()
}

fn load_virtual_control_positions(settings_directory: &Path) -> VirtualControlPositions {
    let current = fs::read_to_string(settings_directory.join(VIRTUAL_CONTROL_LAYOUT_FILE))
        .ok()
        .and_then(|contents| VirtualControlPositions::from_config_str(&contents));
    if let Some(positions) = current {
        return positions;
    }

    // Read the previous position-only file so existing custom layouts survive
    // the upgrade. Its V1 encoding defaults each individual button to 100%.
    fs::read_to_string(settings_directory.join(LEGACY_VIRTUAL_CONTROL_POSITIONS_FILE))
        .ok()
        .and_then(|contents| VirtualControlPositions::from_config_str(&contents))
        .unwrap_or_default()
}

/// Per-title layouts use only a validated 64-bit Title ID. Hexadecimal filenames
/// are line-safe and portable across Windows, Android, and desktop filesystems.
fn game_virtual_control_layout_path(settings_directory: &Path, identity: GameIdentity) -> PathBuf {
    settings_directory
        .join("virtual_control_profiles")
        .join(format!("{:016x}.v2", identity.title_id()))
}

fn load_game_virtual_control_positions(
    settings_directory: &Path,
    identity: GameIdentity,
) -> Option<VirtualControlPositions> {
    let contents = fs::read_to_string(game_virtual_control_layout_path(
        settings_directory,
        identity,
    ))
    .ok()?;
    VirtualControlPositions::from_config_str(&contents)
}

fn load_audio_settings(settings_directory: &Path) -> (u8, bool) {
    let mut volume = 100;
    let mut muted = false;
    let Ok(contents) = fs::read_to_string(settings_directory.join(AUDIO_FILE)) else {
        return (volume, muted);
    };
    let mut lines = contents.lines();
    if lines.next() != Some(AUDIO_MAGIC) {
        return (volume, muted);
    }
    for line in lines {
        match line.split_once('=') {
            Some(("volume", value)) => {
                if let Some(value) = value
                    .parse::<u8>()
                    .ok()
                    .filter(|v| AUDIO_VOLUME_STEPS.contains(v))
                {
                    volume = value;
                }
            }
            Some(("muted", value)) => muted = value == "true",
            _ => {}
        }
    }
    (volume, muted)
}

fn load_speed_limit(settings_directory: &Path) -> u16 {
    let Ok(contents) = fs::read_to_string(settings_directory.join(SPEED_LIMIT_FILE)) else {
        return 100;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(SPEED_LIMIT_MAGIC) {
        return 100;
    }
    lines
        .next()
        .and_then(|line| line.strip_prefix("percent="))
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|value| SPEED_LIMIT_STEPS.contains(value))
        .unwrap_or(100)
}

fn load_performance_mode(settings_directory: &Path) -> bool {
    fs::read_to_string(settings_directory.join(PERFORMANCE_MODE_FILE))
        .is_ok_and(|contents| contents.trim() == "1")
}

fn load_show_fps_counter(settings_directory: &Path) -> bool {
    fs::read_to_string(settings_directory.join(SHOW_FPS_COUNTER_FILE))
        .is_ok_and(|contents| contents.trim() == "1")
}

fn load_host_presentation_settings(settings_directory: &Path) -> HostPresentationSettings {
    fs::read_to_string(settings_directory.join(PRESENTATION_SETTINGS_FILE))
        .map(|contents| HostPresentationSettings::parse(&contents))
        .unwrap_or_default()
}

fn load_simulate_headphones_plugged(settings_directory: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(settings_directory.join(SIMULATE_HEADPHONES_FILE)) else {
        return false;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(SIMULATE_HEADPHONES_MAGIC) {
        return false;
    }
    matches!((lines.next(), lines.next()), (Some("enabled=1"), None))
}

fn load_gamepad_deadzone_percent(settings_directory: &Path) -> u8 {
    let Ok(contents) = fs::read_to_string(settings_directory.join(GAMEPAD_SETTINGS_FILE)) else {
        return 16;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(GAMEPAD_SETTINGS_MAGIC) {
        return 16;
    }
    let Some(value) = lines
        .next()
        .and_then(|line| line.strip_prefix("deadzone_percent="))
    else {
        return 16;
    };
    if lines.next().is_some() {
        return 16;
    }
    match value.parse::<u8>() {
        Ok(percent) if GAMEPAD_DEADZONE_STEPS.contains(&percent) => percent,
        _ => 16,
    }
}

/// Versioned prefix for full-path identifiers stored in Favorites and Recent.
const LIBRARY_PATH_ID_PREFIX: &str = "path-v1:";

/// Produces a line-safe identifier from the UTF-8 path used by a library entry.
/// Hex encoding preserves path bytes without introducing separators or newlines.
fn library_path_id(path: &Path) -> Option<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::from(LIBRARY_PATH_ID_PREFIX);
    for byte in path.to_str()?.as_bytes() {
        id.push(HEX[(*byte >> 4) as usize] as char);
        id.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    Some(id)
}

fn is_valid_library_id(value: &str) -> bool {
    if let Some(encoded) = value.strip_prefix(LIBRARY_PATH_ID_PREFIX) {
        return !encoded.is_empty()
            && encoded.len().is_multiple_of(2)
            && encoded.bytes().all(|byte| byte.is_ascii_hexdigit());
    }

    // Older versions stored only a filename. Continue accepting that format
    // long enough to migrate it relative to the original single game folder.
    Path::new(value).file_name().and_then(|name| name.to_str()) == Some(value)
}

/// Reads path identifiers and legacy file names from the Aceris settings folder.
fn load_library_ids(path: &Path) -> Vec<String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .map(str::trim)
        .filter(|value| !value.is_empty() && is_valid_library_id(value))
        .map(str::to_string)
        .collect()
}

/// Converts old filename-only entries into paths under the original game folder.
/// Existing path identifiers are retained and duplicate identifiers are removed.
fn migrate_library_ids(ids: Vec<String>, legacy_directory: &Path) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    ids.into_iter()
        .filter_map(|value| {
            let id = if value.starts_with(LIBRARY_PATH_ID_PREFIX) {
                value
            } else {
                library_path_id(&legacy_directory.join(value))?
            };
            seen.insert(id.clone()).then_some(id)
        })
        .collect()
}

fn write_library_ids(
    settings_directory: &Path,
    file_name: &str,
    values: impl IntoIterator<Item = String>,
) {
    if fs::create_dir_all(settings_directory).is_err() {
        return;
    }
    let content = values.into_iter().collect::<Vec<_>>().join("\n");
    let _ = fs::write(settings_directory.join(file_name), content);
}

/// Options controlling how the library scanner traverses user-selected folders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// Recursively inspect child directories. Disabled by default.
    pub recursive: bool,
}

/// Persistent configuration for the library scanner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryScanConfig {
    /// User-selected filesystem roots, kept in their configured order.
    pub directories: Vec<PathBuf>,
    /// Scanner traversal options.
    pub options: ScanOptions,
}

impl LibraryScanConfig {
    /// Creates a configuration containing one folder and the safe defaults.
    pub fn single_directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            directories: vec![normalize_scan_directory(&directory.into())],
            options: ScanOptions::default(),
        }
    }

    /// Adds a folder unless the same directory is already configured.
    ///
    /// Paths are normalized to absolute paths; existing folders are
    /// canonicalized so aliases do not create duplicate roots.
    pub fn add_directory(&mut self, directory: impl Into<PathBuf>) -> bool {
        let directory = directory.into();
        if directory.as_os_str().is_empty() {
            return false;
        }
        let directory = normalize_scan_directory(&directory);
        let identity = scan_path_identity(&directory);
        if self
            .directories
            .iter()
            .any(|existing| scan_path_identity(existing) == identity)
        {
            return false;
        }
        self.directories.push(directory);
        true
    }

    /// Removes a configured folder, but never permits an empty root list.
    pub fn remove_directory(&mut self, directory: &Path) -> bool {
        if self.directories.len() <= 1 {
            return false;
        }
        let identity = scan_path_identity(&normalize_scan_directory(directory));
        let Some(index) = self
            .directories
            .iter()
            .position(|existing| scan_path_identity(existing) == identity)
        else {
            return false;
        };
        self.directories.remove(index);
        true
    }
}

const LIBRARY_SCAN_CONFIG_FILE: &str = "library_scan_v1.txt";
const LIBRARY_SCAN_CONFIG_MAGIC: &str = "ACERIS_LIBRARY_SCAN_V1";
const LIBRARY_PREFERENCES_FILE: &str = "library_preferences_v1.txt";
const LIBRARY_PREFERENCES_MAGIC: &str = "ACERIS_LIBRARY_PREFERENCES_V1";

fn load_library_preferences(settings_directory: &Path) -> LibraryPreferences {
    let Ok(contents) = fs::read_to_string(settings_directory.join(LIBRARY_PREFERENCES_FILE)) else {
        return LibraryPreferences::default();
    };
    let mut lines = contents.lines();
    if lines.next() != Some(LIBRARY_PREFERENCES_MAGIC) {
        return LibraryPreferences::default();
    }

    let mut view_mode = None;
    let mut sort_descending = None;
    for line in lines {
        let Some((key, value)) = line.split_once('=') else {
            return LibraryPreferences::default();
        };
        match (key, value) {
            ("view", "grid") if view_mode.is_none() => {
                view_mode = Some(LibraryViewMode::Grid);
            }
            ("view", "list") if view_mode.is_none() => {
                view_mode = Some(LibraryViewMode::List);
            }
            ("sort", "az") if sort_descending.is_none() => {
                sort_descending = Some(false);
            }
            ("sort", "za") if sort_descending.is_none() => {
                sort_descending = Some(true);
            }
            _ => return LibraryPreferences::default(),
        }
    }

    match (view_mode, sort_descending) {
        (Some(view_mode), Some(sort_descending)) => LibraryPreferences {
            sort_descending,
            view_mode,
        },
        _ => LibraryPreferences::default(),
    }
}

fn save_library_preferences(
    settings_directory: &Path,
    preferences: LibraryPreferences,
) -> std::io::Result<()> {
    fs::create_dir_all(settings_directory)?;
    let view_mode = match preferences.view_mode {
        LibraryViewMode::Grid => "grid",
        LibraryViewMode::List => "list",
    };
    let sort_order = if preferences.sort_descending {
        "za"
    } else {
        "az"
    };
    let contents = format!("{LIBRARY_PREFERENCES_MAGIC}\nview={view_mode}\nsort={sort_order}\n");
    fs::write(settings_directory.join(LIBRARY_PREFERENCES_FILE), contents)
}

fn normalize_scan_directory(directory: &Path) -> PathBuf {
    let absolute = if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(directory))
            .unwrap_or_else(|_| directory.to_path_buf())
    };
    fs::canonicalize(&absolute).unwrap_or(absolute)
}

fn deduplicate_scan_directories(directories: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::new();
    for directory in directories {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let directory = normalize_scan_directory(directory);
        let identity = scan_path_identity(&directory);
        if seen.insert(identity) {
            unique.push(directory);
        }
    }
    unique
}

fn encode_scan_directory(directory: &Path) -> std::io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let directory = normalize_scan_directory(directory);
    let value = directory.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "library folder path is not valid UTF-8",
        )
    })?;
    if !directory.is_absolute() || value.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "library folder path must be absolute",
        ));
    }
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        encoded.push(HEX[(*byte >> 4) as usize] as char);
        encoded.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    Ok(encoded)
}

fn decode_scan_directory(encoded: &str) -> Option<PathBuf> {
    if encoded.is_empty() || !encoded.len().is_multiple_of(2) {
        return None;
    }
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        decoded.push(((high << 4) | low) as u8);
    }
    let value = String::from_utf8(decoded).ok()?;
    let directory = PathBuf::from(value);
    (directory.is_absolute() && !directory.as_os_str().is_empty()).then_some(directory)
}

/// Loads a saved multi-folder configuration.
///
/// Invalid or missing configuration falls back to the original game folder
/// with recursion disabled. Callers choose the settings directory so desktop
/// and mobile hosts can keep this file in their own writable app-data area.
pub fn load_library_scan_config(
    settings_directory: &Path,
    fallback_directory: &Path,
) -> LibraryScanConfig {
    let fallback = LibraryScanConfig::single_directory(fallback_directory.to_path_buf());
    let Ok(contents) = fs::read_to_string(settings_directory.join(LIBRARY_SCAN_CONFIG_FILE)) else {
        return fallback;
    };
    let mut lines = contents.lines();
    if lines.next() != Some(LIBRARY_SCAN_CONFIG_MAGIC) {
        return fallback;
    }

    let mut recursive = None;
    let mut directories = Vec::new();
    for line in lines {
        if let Some(value) = line.strip_prefix("recursive=") {
            if recursive.is_some() {
                return fallback;
            }
            recursive = match value {
                "true" => Some(true),
                "false" => Some(false),
                _ => return fallback,
            };
        } else if let Some(value) = line.strip_prefix("folder=") {
            let Some(directory) = decode_scan_directory(value) else {
                return fallback;
            };
            directories.push(directory);
        } else {
            return fallback;
        }
    }

    let Some(recursive) = recursive else {
        return fallback;
    };
    let directories = deduplicate_scan_directories(&directories);
    if directories.is_empty() {
        return fallback;
    }

    LibraryScanConfig {
        directories,
        options: ScanOptions { recursive },
    }
}

/// Persists a scanner configuration using a versioned, line-safe text format.
///
/// Paths are stored as UTF-8 bytes encoded in hexadecimal. A non-UTF-8 path
/// returns InvalidInput instead of being truncated or stored ambiguously.
pub fn save_library_scan_config(
    settings_directory: &Path,
    config: &LibraryScanConfig,
) -> std::io::Result<()> {
    let directories = deduplicate_scan_directories(&config.directories);
    if directories.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "at least one library folder must be configured",
        ));
    }

    let mut contents = String::from(LIBRARY_SCAN_CONFIG_MAGIC);
    contents.push_str("\nrecursive=");
    contents.push_str(if config.options.recursive {
        "true"
    } else {
        "false"
    });
    contents.push('\n');
    for directory in directories {
        contents.push_str("folder=");
        contents.push_str(&encode_scan_directory(&directory)?);
        contents.push('\n');
    }

    fs::create_dir_all(settings_directory)?;
    fs::write(settings_directory.join(LIBRARY_SCAN_CONFIG_FILE), contents)
}

/// Scans every configured folder using the saved traversal options.
pub fn scan_games_from_config(config: &LibraryScanConfig) -> Vec<Entry> {
    scan_games_from_directories(&config.directories, config.options)
}

const MAX_SCAN_DEPTH: usize = 64;

/// Lists candidate executable images (`.3ds`, `.cci`, `.cia`, `.3dsx`) directly
/// inside `directory`, preserving the original non-recursive behavior.
pub fn scan_games(directory: &Path) -> Vec<Entry> {
    scan_games_from_directories(&[directory.to_path_buf()], ScanOptions::default())
}

/// Scans one or more user-selected directories.
///
/// Overlapping roots and repeated paths do not duplicate entries. When
/// `options.recursive` is enabled, child directories are traversed up to
/// `MAX_SCAN_DEPTH`; symbolic links encountered below a root are not followed.
/// Missing, non-directory, or unreadable roots are skipped independently so
/// one unavailable folder does not hide games in the remaining folders.
pub fn scan_games_from_directories(directories: &[PathBuf], options: ScanOptions) -> Vec<Entry> {
    scan_games_from_directories_with_report(directories, options).entries
}

/// Performs the traversal once and retains filesystem errors for user-facing diagnostics.
fn scan_games_from_directories_with_report(
    directories: &[PathBuf],
    options: ScanOptions,
) -> DirectoryScanReport {
    let mut pending = Vec::new();
    let mut visited_directories = std::collections::HashSet::new();
    let mut seen_files = std::collections::HashSet::new();
    let mut report = DirectoryScanReport::default();

    for directory in directories {
        let identity = scan_path_identity(directory);
        if visited_directories.insert(identity) {
            pending.push((directory.clone(), 0usize));
        }
    }

    while let Some((directory, depth)) = pending.pop() {
        let read = match fs::read_dir(&directory) {
            Ok(read) => read,
            Err(_) => {
                if depth == 0 {
                    report.inaccessible_roots += 1;
                } else {
                    report.inaccessible_subdirectories += 1;
                }
                continue;
            }
        };

        for item in read {
            let item = match item {
                Ok(item) => item,
                Err(_) => {
                    report.directory_entry_errors += 1;
                    continue;
                }
            };
            let path = item.path();
            let file_type = item.file_type();
            let is_directory = match file_type.as_ref() {
                Ok(kind) => kind.is_dir(),
                Err(_) => item.metadata().is_ok_and(|metadata| metadata.is_dir()),
            };
            let is_regular_file = match file_type {
                Ok(kind) if kind.is_file() => true,
                Ok(kind) if kind.is_symlink() => {
                    // Follow file links only. Directory links are never traversed,
                    // preventing scans from escaping the selected root or cycling.
                    fs::metadata(&path).is_ok_and(|metadata| metadata.is_file())
                }
                Err(_) => fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()),
                _ => false,
            };
            // Hidden dot entries are metadata/configuration, not game-library
            // content. An explicitly selected hidden root is still scanned.
            if is_hidden_dot_entry(&path) {
                continue;
            }

            if is_directory {
                if options.recursive && depth < MAX_SCAN_DEPTH {
                    let identity = scan_path_identity(&path);
                    if visited_directories.insert(identity) {
                        pending.push((path, depth + 1));
                    }
                }
                continue;
            }

            if !is_regular_file || !is_supported_game_image(&path) {
                continue;
            }

            let identity = scan_path_identity(&path);
            if !seen_files.insert(identity) {
                continue;
            }

            report.entries.push(Entry {
                title: path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path,
            });
        }
    }

    report.entries.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then_with(|| {
                left.path
                    .to_string_lossy()
                    .to_lowercase()
                    .cmp(&right.path.to_string_lossy().to_lowercase())
            })
    });
    report
}

fn is_hidden_dot_entry(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
}

fn is_supported_game_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("3ds")
                || ext.eq_ignore_ascii_case("cci")
                || ext.eq_ignore_ascii_case("3dsx")
                || ext.eq_ignore_ascii_case("cia")
        })
}

fn scan_path_identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Loads embedded metadata and optional user-supplied cover art once when the library is
/// built or refreshed. Rendering never performs disk I/O.
fn load_game_art_cache(
    entries: &[Entry],
) -> (
    HashMap<PathBuf, CoverImage>,
    HashMap<PathBuf, SmdhApplicationTitle>,
) {
    let mut images = HashMap::new();
    let mut titles = HashMap::new();
    for entry in entries {
        let extension = entry
            .path
            .extension()
            .and_then(|extension| extension.to_str());
        let metadata = match extension {
            Some(extension) if extension.eq_ignore_ascii_case("3dsx") => {
                load_3dsx_smdh(&entry.path)
            }
            Some(extension)
                if extension.eq_ignore_ascii_case("3ds")
                    || extension.eq_ignore_ascii_case("cci") =>
            {
                load_ncsd_smdh(&entry.path)
            }
            Some(extension) if extension.eq_ignore_ascii_case("cia") => load_cia_smdh(&entry.path),
            _ => None,
        };
        if let Some(metadata) = metadata {
            if let Some(title) = metadata.first_available_title() {
                titles.insert(entry.path.clone(), title.clone());
            }
            images.insert(entry.path.clone(), CoverImage::from(metadata.large_icon));
        }
        if let Some(cover) = load_user_cover_image(&entry.path) {
            images.insert(entry.path.clone(), cover);
        }
    }
    (images, titles)
}

/// Replaces file-name labels with the game's embedded short title when available.
/// Titles without SMDH metadata keep their original file name.
fn apply_smdh_titles(entries: &mut [Entry], titles: &HashMap<PathBuf, SmdhApplicationTitle>) {
    for entry in entries.iter_mut() {
        if let Some(title) = titles
            .get(&entry.path)
            .map(|metadata| metadata.short_description.trim())
            .filter(|title| !title.is_empty())
        {
            entry.title = title.to_owned();
        }
    }
    entries.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then_with(|| {
                left.path
                    .to_string_lossy()
                    .to_lowercase()
                    .cmp(&right.path.to_string_lossy().to_lowercase())
            })
    });
}

const MAX_COVER_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_COVER_DIMENSION: usize = 2048;
const MAX_COVER_PIXELS: usize = 4_194_304;

/// Looks for custom cover art beside a game or in its adjacent covers directory.
/// Supported sidecar formats are BMP, PNG, JPEG and WebP.
fn load_user_cover_image(game_path: &Path) -> Option<CoverImage> {
    let extensions = [
        "bmp", "BMP", "png", "PNG", "jpg", "JPG", "jpeg", "JPEG", "webp", "WEBP",
    ];
    let mut candidates = Vec::with_capacity(extensions.len() * 2);
    for extension in extensions {
        candidates.push(game_path.with_extension(format!("cover.{extension}")));
        if let (Some(parent), Some(stem)) = (game_path.parent(), game_path.file_stem()) {
            candidates.push(parent.join("covers").join(format!(
                "{}.{}",
                stem.to_string_lossy(),
                extension
            )));
        }
    }

    for candidate in candidates {
        let extension = candidate
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if extension.eq_ignore_ascii_case("bmp") {
            let Ok(metadata) = fs::metadata(&candidate) else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_COVER_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&candidate) else {
                continue;
            };
            if let Some(image) = parse_bmp_cover(&bytes) {
                return Some(image);
            }
        } else if let Some((width, height, pixels_rgba8)) =
            super::wallpaper::load_cover_art(&candidate)
        {
            return Some(CoverImage {
                width,
                height,
                pixels_rgba8,
                is_custom_art: true,
            });
        }
    }
    None
}

fn read_bmp_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    Some(u16::from_le_bytes(bytes.get(offset..end)?.try_into().ok()?))
}

fn read_bmp_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(offset..end)?.try_into().ok()?))
}

/// Decodes bounded, uncompressed 24-bit or 32-bit BMP artwork into RGBA8.
fn parse_bmp_cover(bytes: &[u8]) -> Option<CoverImage> {
    if bytes.get(..2)? != b"BM" {
        return None;
    }
    let pixel_offset = usize::try_from(read_bmp_u32(bytes, 10)?).ok()?;
    let dib_size = usize::try_from(read_bmp_u32(bytes, 14)?).ok()?;
    if dib_size < 40 {
        return None;
    }
    let header_end = 14usize.checked_add(dib_size)?;
    if header_end > bytes.len() || pixel_offset < header_end {
        return None;
    }

    let width = i32::from_le_bytes(bytes.get(18..22)?.try_into().ok()?);
    let signed_height = i32::from_le_bytes(bytes.get(22..26)?.try_into().ok()?);
    let planes = read_bmp_u16(bytes, 26)?;
    let bits_per_pixel = read_bmp_u16(bytes, 28)?;
    let compression = read_bmp_u32(bytes, 30)?;
    if width <= 0 || signed_height == 0 || planes != 1 || compression != 0 {
        return None;
    }
    if !matches!(bits_per_pixel, 24 | 32) {
        return None;
    }

    let width = width as usize;
    let height = signed_height.checked_abs()? as usize;
    if width > MAX_COVER_DIMENSION || height > MAX_COVER_DIMENSION {
        return None;
    }
    let pixel_count = width.checked_mul(height)?;
    if pixel_count == 0 || pixel_count > MAX_COVER_PIXELS {
        return None;
    }

    let bytes_per_pixel = usize::from(bits_per_pixel / 8);
    let row_bytes = width.checked_mul(bytes_per_pixel)?;
    let row_stride = row_bytes.checked_add(3)? & !3;
    let pixel_data_length = row_stride.checked_mul(height)?;
    let pixel_data_end = pixel_offset.checked_add(pixel_data_length)?;
    if pixel_data_end > bytes.len() {
        return None;
    }

    let mut pixels_rgba8 = vec![0; pixel_count.checked_mul(4)?];
    let top_down = signed_height < 0;
    for y in 0..height {
        let source_y = if top_down { y } else { height - 1 - y };
        let source_row = pixel_offset + source_y * row_stride;
        for x in 0..width {
            let source = source_row + x * bytes_per_pixel;
            let target = (y * width + x) * 4;
            pixels_rgba8[target] = bytes[source + 2];
            pixels_rgba8[target + 1] = bytes[source + 1];
            pixels_rgba8[target + 2] = bytes[source];
            pixels_rgba8[target + 3] = 255;
        }
    }

    Some(CoverImage {
        width: u16::try_from(width).ok()?,
        height: u16::try_from(height).ok()?,
        pixels_rgba8,
        is_custom_art: true,
    })
}

/// Extracts and validates SMDH from the standard ExeFS icon of a cleartext
/// NCCH program. Encrypted images are intentionally skipped.
fn load_ncsd_smdh(path: &Path) -> Option<Smdh> {
    let image = NcsdImageReader::open(File::open(path).ok()?).ok()?;
    let program = image.open_primary_ncch().ok()?;
    if !program.header().declares_no_crypto() {
        return None;
    }

    let mut icon_file = program.open_verified_exefs_file_reader("icon").ok()??;
    let mut bytes = vec![0; SMDH_FILE_SIZE];
    icon_file.read_exact(&mut bytes).ok()?;
    Smdh::parse(&bytes).ok()
}

/// Reads the boot content's SMDH from an unencrypted CIA program entry.
/// The CIA TMD and content hash, NCCH NoCrypto flag, and ExeFS hashes are
/// validated before the icon bytes are accepted. Encrypted CIA content is
/// intentionally skipped because this metadata path has no caller-supplied keys.
fn load_cia_smdh(path: &Path) -> Option<Smdh> {
    let mut archive = CiaArchiveReader::open(File::open(path).ok()?).ok()?;
    let boot_content_index = archive.title_metadata().boot_content_index;
    let location = archive.content_location(boot_content_index)?;
    if location.content_type & CONTENT_TYPE_ENCRYPTED != 0 {
        return None;
    }

    let mut program = archive
        .open_verified_ncch_content_reader(boot_content_index)
        .ok()??;
    let header = program.header().clone();
    if !header.declares_no_crypto() {
        return None;
    }

    let mut icon_file = header
        .open_verified_exefs_file_reader(program.reader_mut(), "icon")
        .ok()??;
    let mut bytes = vec![0; SMDH_FILE_SIZE];
    icon_file.read_exact(&mut bytes).ok()?;
    Smdh::parse(&bytes).ok()
}

fn load_3dsx_smdh(path: &Path) -> Option<Smdh> {
    for extension in ["smdh", "SMDH"] {
        let sidecar = path.with_extension(extension);
        let Ok(mut file) = File::open(sidecar) else {
            continue;
        };
        let mut bytes = vec![0; SMDH_FILE_SIZE];
        if file.read_exact(&mut bytes).is_ok() {
            if let Ok(metadata) = Smdh::parse(&bytes) {
                return Some(metadata);
            }
        }
    }

    let mut file = File::open(path).ok()?;
    let image = ThreeDsxImage::parse_reader(&mut file).ok()?;
    image.read_smdh(&mut file).ok().flatten()
}

impl Library {
    pub fn new(mut entries: Vec<Entry>, directory_label: String) -> Self {
        let directory = PathBuf::from(&directory_label);
        let settings_directory = directory.join(".aceris");
        let scan_config = LibraryScanConfig::single_directory(directory.clone());
        let legacy_favorites = load_library_ids(&settings_directory.join("favorites.txt"));
        let legacy_recent = load_library_ids(&settings_directory.join("recent.txt"));
        let favorite_ids = migrate_library_ids(legacy_favorites.clone(), &directory);
        let recent = migrate_library_ids(legacy_recent.clone(), &directory);

        // Rewrite legacy filename-only records once so later multi-folder scans
        // cannot accidentally attach them to a different file with the same name.
        if favorite_ids != legacy_favorites {
            write_library_ids(&settings_directory, "favorites.txt", favorite_ids.clone());
        }
        if recent != legacy_recent {
            write_library_ids(&settings_directory, "recent.txt", recent.clone());
        }

        let favorites = favorite_ids.into_iter().collect();
        let (cover_images, smdh_titles) = load_game_art_cache(&entries);
        apply_smdh_titles(&mut entries, &smdh_titles);
        let performance_mode = load_performance_mode(&settings_directory);
        let show_fps_counter = load_show_fps_counter(&settings_directory);
        let presentation_settings = load_host_presentation_settings(&settings_directory);
        let simulate_headphones_plugged = load_simulate_headphones_plugged(&settings_directory);
        let speed_limit_percent = load_speed_limit(&settings_directory);
        let audio = load_audio_settings(&settings_directory);
        let gamepad_deadzone_percent = load_gamepad_deadzone_percent(&settings_directory);
        let virtual_controls_visible = load_virtual_controls_visible(&settings_directory);
        let virtual_controls_opacity = load_virtual_controls_opacity(&settings_directory);
        let virtual_controls_size_percent = load_virtual_controls_size_percent(&settings_directory);
        let virtual_controls_preset = load_virtual_controls_preset(&settings_directory);
        let global_virtual_control_positions = load_virtual_control_positions(&settings_directory);
        let virtual_control_positions = global_virtual_control_positions;
        let preferences = load_library_preferences(&settings_directory);
        let ui_preferences = load_ui_preferences(&settings_directory);
        let custom_wallpaper_directory = load_custom_wallpaper_directory(&settings_directory);
        font::set_typeface(ui_preferences.typeface);
        Self {
            entries,
            cover_images,
            smdh_titles,
            selected: 0,
            first_visible: 0,
            directory_label,
            scan_config,
            scan_directory_offset: 0,
            scan_settings_directory: settings_directory,
            status: None,
            page: LibraryPage::Home,
            settings_section: SettingsSection::Library,
            ui_preferences,
            animation_frame: Cell::new(0),
            shelf_animation: Cell::new(ShelfAnimation::default()),
            page_entered: Cell::new(None),
            section_entered: Cell::new(None),
            shelf_drag_cards: Cell::new(0.0),
            settings_controls_focused: false,
            settings_control_selected: 0,
            home_focus: HomeFocus::Games,
            home_action_selected: 0,
            home_navigation_selected: 0,
            favorites,
            recent,
            sort_descending: preferences.sort_descending,
            view_mode: preferences.view_mode,
            format_filter: LibraryFormatFilter::All,
            search_query: String::new(),
            search_focused: false,
            #[cfg(target_os = "android")]
            input_method: super::console_ui::InputMethod::Touch,
            #[cfg(not(target_os = "android"))]
            input_method: super::console_ui::InputMethod::Keyboard,
            mouse_position: None,
            scan_path_input_focused: false,
            folder_picker_requested: false,
            folder_browser: None,
            folder_browser_hosting: None,
            custom_wallpaper_directory,
            custom_wallpaper_picker_available: false,
            custom_wallpaper_picker_requested: false,
            touch_keyboard_enabled: false,
            touch_keyboard_open: false,
            virtual_controls_visible,
            virtual_controls_opacity,
            virtual_controls_size_percent,
            virtual_controls_preset,
            virtual_control_positions,
            global_virtual_control_positions,
            active_game_identity: None,
            active_game_control_override: false,
            virtual_control_edit_scope: VirtualControlEditScope::Global,
            external_media_playing: false,
            external_media_detection_available: false,
            performance_mode,
            show_fps_counter,
            presentation_settings,
            simulate_headphones_plugged,
            speed_limit_percent,
            speed_limit_supported: false,
            audio_volume_percent: audio.0,
            audio_muted: audio.1,
            gamepad_deadzone_percent,
        }
    }

    /// Loads persisted folder configuration and scans it before creating the library.
    ///
    /// `settings_directory` must be writable by the host for later changes.
    /// `fallback_directory` preserves compatibility when no valid config exists.
    pub fn from_scan_settings(settings_directory: &Path, fallback_directory: &Path) -> Self {
        let scan_config = load_library_scan_config(settings_directory, fallback_directory);
        let entries = scan_games_from_config(&scan_config);
        let mut library = Self::new(entries, fallback_directory.display().to_string());
        library.scan_config = scan_config;
        library.scan_settings_directory = settings_directory.to_path_buf();
        library.custom_wallpaper_directory = load_custom_wallpaper_directory(settings_directory);
        library.performance_mode = load_performance_mode(settings_directory);
        library.show_fps_counter = load_show_fps_counter(settings_directory);
        library.presentation_settings = load_host_presentation_settings(settings_directory);
        library.simulate_headphones_plugged = load_simulate_headphones_plugged(settings_directory);
        library.speed_limit_percent = load_speed_limit(settings_directory);
        (library.audio_volume_percent, library.audio_muted) =
            load_audio_settings(settings_directory);
        library.gamepad_deadzone_percent = load_gamepad_deadzone_percent(settings_directory);
        library.virtual_controls_visible = load_virtual_controls_visible(settings_directory);
        library.virtual_controls_opacity = load_virtual_controls_opacity(settings_directory);
        library.virtual_controls_size_percent =
            load_virtual_controls_size_percent(settings_directory);
        library.virtual_controls_preset = load_virtual_controls_preset(settings_directory);
        let global_virtual_control_positions = load_virtual_control_positions(settings_directory);
        library.global_virtual_control_positions = global_virtual_control_positions;
        library.virtual_control_positions = global_virtual_control_positions;
        let preferences = load_library_preferences(settings_directory);
        library.sort_descending = preferences.sort_descending;
        library.view_mode = preferences.view_mode;
        library
    }

    /// Creates the persistent library model without walking any game folders.
    ///
    /// Returns the saved scan configuration separately so a mobile host can
    /// enumerate files and load game metadata on a worker thread. The library
    /// is immediately usable and displays an empty/loading state until the
    /// frontend applies the returned scan result.
    pub fn from_scan_settings_deferred(
        settings_directory: &Path,
        fallback_directory: &Path,
    ) -> (Self, LibraryScanConfig) {
        let scan_config = load_library_scan_config(settings_directory, fallback_directory);
        let mut library = Self::new(Vec::new(), fallback_directory.display().to_string());
        library.scan_config = scan_config.clone();
        library.scan_settings_directory = settings_directory.to_path_buf();
        library.custom_wallpaper_directory = load_custom_wallpaper_directory(settings_directory);
        library.performance_mode = load_performance_mode(settings_directory);
        library.show_fps_counter = load_show_fps_counter(settings_directory);
        library.presentation_settings = load_host_presentation_settings(settings_directory);
        library.gamepad_deadzone_percent = load_gamepad_deadzone_percent(settings_directory);
        library.virtual_controls_visible = load_virtual_controls_visible(settings_directory);
        library.virtual_controls_opacity = load_virtual_controls_opacity(settings_directory);
        library.virtual_controls_size_percent =
            load_virtual_controls_size_percent(settings_directory);
        library.virtual_controls_preset = load_virtual_controls_preset(settings_directory);
        let global_virtual_control_positions = load_virtual_control_positions(settings_directory);
        library.global_virtual_control_positions = global_virtual_control_positions;
        library.virtual_control_positions = global_virtual_control_positions;
        let preferences = load_library_preferences(settings_directory);
        library.sort_descending = preferences.sort_descending;
        library.view_mode = preferences.view_mode;
        (library, scan_config)
    }

    /// Builds a complete scan result without mutating a live library.
    ///
    /// This function is safe to run on a dedicated worker thread.
    pub fn scan_library_config(config: &LibraryScanConfig) -> LibraryScanResult {
        // Use the traversal's own error report instead of probing only roots
        // before scanning. This also catches unreadable nested folders and
        // directory-iterator failures without reading each root twice.
        let mut report =
            scan_games_from_directories_with_report(&config.directories, config.options);
        let (cover_images, smdh_titles) = load_game_art_cache(&report.entries);
        apply_smdh_titles(&mut report.entries, &smdh_titles);
        LibraryScanResult {
            entries: report.entries,
            cover_images,
            smdh_titles,
            inaccessible_roots: report.inaccessible_roots,
            inaccessible_subdirectories: report.inaccessible_subdirectories,
            directory_entry_errors: report.directory_entry_errors,
        }
    }

    /// Applies a worker-produced scan result on the library's owning thread.
    pub fn apply_scan_result(&mut self, result: LibraryScanResult) {
        self.entries = result.entries;
        self.cover_images = result.cover_images;
        self.smdh_titles = result.smdh_titles;
        self.selected = 0;
        self.first_visible = 0;
        let inaccessible_directories =
            result.inaccessible_roots + result.inaccessible_subdirectories;
        let scan_issues = inaccessible_directories + result.directory_entry_errors;
        self.status = Some(if self.entries.is_empty() && scan_issues > 0 {
            format!(
                "NENHUM JOGO ENCONTRADO — {} PASTA(S) INACESSÍVEL(IS), {} ERRO(S) DE LEITURA",
                inaccessible_directories, result.directory_entry_errors
            )
        } else if scan_issues > 0 {
            format!(
                "BIBLIOTECA: {} JOGO(S) — {} PASTA(S) INACESSÍVEL(IS), {} ERRO(S) DE LEITURA",
                self.entries.len(),
                inaccessible_directories,
                result.directory_entry_errors
            )
        } else {
            format!("BIBLIOTECA ATUALIZADA: {} JOGO(S)", self.entries.len())
        });
    }

    /// Whether the opt-in "Desempenho" mode (fast memory without the precise
    /// D-cache model) is selected. Hosts apply it with `System::set_fast_memory`
    /// before loading a game. It is never enabled by default.
    pub fn performance_mode(&self) -> bool {
        self.performance_mode
    }

    /// Whether the compact host-presented FPS badge is enabled.
    pub fn show_fps_counter(&self) -> bool {
        self.show_fps_counter
    }

    /// Selects whether the host-presented FPS badge is visible.
    pub fn set_show_fps_counter(&mut self, enabled: bool) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(SHOW_FPS_COUNTER_FILE),
            if enabled { "1\n" } else { "0\n" },
        )?;
        self.show_fps_counter = enabled;
        self.status = Some(if enabled {
            "CONTADOR DE FPS ATIVADO".to_string()
        } else {
            "CONTADOR DE FPS DESATIVADO".to_string()
        });
        Ok(())
    }

    fn toggle_show_fps_counter_from_settings(&mut self) {
        if let Err(error) = self.set_show_fps_counter(!self.show_fps_counter) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Selects the performance mode and persists it in the settings folder.
    pub fn set_performance_mode(&mut self, enabled: bool) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(PERFORMANCE_MODE_FILE),
            if enabled { "1\n" } else { "0\n" },
        )?;
        self.performance_mode = enabled;
        self.status = Some(if enabled {
            "MODO DESEMPENHO ATIVADO (VALE NO PRÓXIMO JOGO)".to_string()
        } else {
            "MODO DESEMPENHO DESATIVADO".to_string()
        });
        Ok(())
    }

    fn toggle_performance_mode_from_settings(&mut self) {
        if let Err(error) = self.set_performance_mode(!self.performance_mode) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    fn save_host_presentation_settings(
        &mut self,
        settings: HostPresentationSettings,
    ) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory
                .join(PRESENTATION_SETTINGS_FILE),
            settings.serialize(),
        )?;
        self.presentation_settings = settings;
        self.status = Some("APRESENTAÇÃO SALVA (VALE AO ABRIR O PRÓXIMO JOGO)".to_string());
        Ok(())
    }

    fn cycle_presentation_mode_from_settings(&mut self) {
        let mut next = self.presentation_settings;
        next.mode = next.mode.next();
        if let Err(error) = self.save_host_presentation_settings(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    fn cycle_presentation_latency_from_settings(&mut self) {
        let mut next = self.presentation_settings;
        next.max_frame_latency = if next.max_frame_latency >= 3 {
            1
        } else {
            next.max_frame_latency + 1
        };
        if let Err(error) = self.save_host_presentation_settings(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Whether games should be told that headphones are connected to the console.
    /// Linear gain applied to emulated audio: 0.0 when muted, else the volume.
    pub fn audio_gain(&self) -> f32 {
        if self.audio_muted {
            0.0
        } else {
            f32::from(self.audio_volume_percent) / 100.0
        }
    }

    pub fn audio_volume_percent(&self) -> u8 {
        self.audio_volume_percent
    }

    pub fn audio_muted(&self) -> bool {
        self.audio_muted
    }

    pub fn set_audio(&mut self, volume_percent: u8, muted: bool) -> std::io::Result<()> {
        if !AUDIO_VOLUME_STEPS.contains(&volume_percent) {
            return Ok(());
        }
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(AUDIO_FILE),
            format!("{AUDIO_MAGIC}\nvolume={volume_percent}\nmuted={muted}\n"),
        )?;
        self.audio_volume_percent = volume_percent;
        self.audio_muted = muted;
        Ok(())
    }

    fn cycle_volume_from_settings(&mut self) {
        let index = AUDIO_VOLUME_STEPS
            .iter()
            .position(|step| *step == self.audio_volume_percent)
            .unwrap_or(0);
        let next = AUDIO_VOLUME_STEPS[(index + 1) % AUDIO_VOLUME_STEPS.len()];
        if let Err(error) = self.set_audio(next, self.audio_muted) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    fn toggle_mute_from_settings(&mut self) {
        if let Err(error) = self.set_audio(self.audio_volume_percent, !self.audio_muted) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Emulation speed as a percentage of full speed; 0 means unlimited.
    pub fn speed_limit_percent(&self) -> u16 {
        self.speed_limit_percent
    }

    /// Hosts that pace their own frame loop opt in so the row is only shown
    /// where the limiter really takes effect.
    pub fn set_speed_limit_supported(&mut self, supported: bool) {
        self.speed_limit_supported = supported;
    }

    /// Wall-clock time one 60 Hz guest frame should take, or `None` when the
    /// limiter is off.
    pub fn frame_budget(&self) -> Option<std::time::Duration> {
        (self.speed_limit_percent != 0).then(|| {
            std::time::Duration::from_nanos(
                16_666_667u64 * 100 / u64::from(self.speed_limit_percent),
            )
        })
    }

    pub fn set_speed_limit_percent(&mut self, percent: u16) -> std::io::Result<()> {
        if !SPEED_LIMIT_STEPS.contains(&percent) {
            return Ok(());
        }
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(SPEED_LIMIT_FILE),
            format!("{SPEED_LIMIT_MAGIC}\npercent={percent}\n"),
        )?;
        self.speed_limit_percent = percent;
        Ok(())
    }

    fn cycle_speed_limit_from_settings(&mut self) {
        let index = SPEED_LIMIT_STEPS
            .iter()
            .position(|step| *step == self.speed_limit_percent)
            .unwrap_or(0);
        let next = SPEED_LIMIT_STEPS[(index + 1) % SPEED_LIMIT_STEPS.len()];
        if let Err(error) = self.set_speed_limit_percent(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    pub fn simulate_headphones_plugged(&self) -> bool {
        self.simulate_headphones_plugged
    }

    /// Persists the emulated console's headphone insertion state.
    pub fn set_simulate_headphones_plugged(&mut self, enabled: bool) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        let contents = format!(
            "{SIMULATE_HEADPHONES_MAGIC}\nenabled={}\n",
            u8::from(enabled)
        );
        fs::write(
            self.scan_settings_directory.join(SIMULATE_HEADPHONES_FILE),
            contents,
        )?;
        self.simulate_headphones_plugged = enabled;
        self.status = Some(if enabled {
            "SIMULAÇÃO DE FONES CONECTADOS ATIVADA".to_string()
        } else {
            "SIMULAÇÃO DE FONES CONECTADOS DESATIVADA".to_string()
        });
        Ok(())
    }

    fn toggle_simulate_headphones_from_settings(&mut self) {
        if let Err(error) = self.set_simulate_headphones_plugged(!self.simulate_headphones_plugged)
        {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Current deadzone for physical controller sticks, as an integer percentage.
    pub fn gamepad_deadzone_percent(&self) -> u8 {
        self.gamepad_deadzone_percent
    }

    /// Persists a supported deadzone percentage for physical controller sticks.
    pub fn set_gamepad_deadzone_percent(&mut self, percent: u8) -> std::io::Result<()> {
        if !GAMEPAD_DEADZONE_STEPS.contains(&percent) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsupported gamepad deadzone percentage",
            ));
        }
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(GAMEPAD_SETTINGS_FILE),
            format!("{GAMEPAD_SETTINGS_MAGIC}\ndeadzone_percent={percent}\n"),
        )?;
        self.gamepad_deadzone_percent = percent;
        self.status = Some(format!("ZONA MORTA DO ANALÓGICO: {percent}%"));
        Ok(())
    }

    fn cycle_gamepad_deadzone_from_settings(&mut self) {
        let index = GAMEPAD_DEADZONE_STEPS
            .iter()
            .position(|value| *value == self.gamepad_deadzone_percent)
            .unwrap_or(2);
        let next = GAMEPAD_DEADZONE_STEPS[(index + 1) % GAMEPAD_DEADZONE_STEPS.len()];
        if let Err(error) = self.set_gamepad_deadzone_percent(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Whether the Android virtual gamepad should be rendered and receive touch input.
    pub fn virtual_controls_visible(&self) -> bool {
        self.virtual_controls_visible
    }

    /// Persists whether the Android virtual gamepad is visible.
    pub fn set_virtual_controls_visible(&mut self, visible: bool) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory.join(VIRTUAL_CONTROLS_FILE),
            format!("{VIRTUAL_CONTROLS_MAGIC}\nvisible={}\n", u8::from(visible)),
        )?;
        self.virtual_controls_visible = visible;
        self.status = Some(if visible {
            "CONTROLES DE TOQUE ATIVADOS".to_string()
        } else {
            "CONTROLES DE TOQUE OCULTOS".to_string()
        });
        Ok(())
    }

    fn toggle_virtual_controls_from_settings(&mut self) {
        if let Err(error) = self.set_virtual_controls_visible(!self.virtual_controls_visible) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Current overall opacity of the Android virtual gamepad.
    pub fn virtual_controls_opacity(&self) -> u8 {
        self.virtual_controls_opacity
    }

    /// Opacity formatted as an integer percentage for the settings UI.
    pub fn virtual_controls_opacity_percent(&self) -> u8 {
        ((u32::from(self.virtual_controls_opacity) * 100 + 127) / 255) as u8
    }

    /// Persists the overall virtual-control opacity without changing hit geometry.
    pub fn set_virtual_controls_opacity(&mut self, opacity: u8) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory
                .join(VIRTUAL_CONTROLS_OPACITY_FILE),
            format!("{VIRTUAL_CONTROLS_OPACITY_MAGIC}\nopacity={opacity}\n"),
        )?;
        self.virtual_controls_opacity = opacity;
        self.status = Some(format!(
            "OPACIDADE DOS CONTROLES: {}%",
            self.virtual_controls_opacity_percent()
        ));
        Ok(())
    }

    fn cycle_virtual_controls_opacity_from_settings(&mut self) {
        let current = self.virtual_controls_opacity;
        let index = VIRTUAL_CONTROLS_OPACITY_STEPS
            .iter()
            .position(|value| *value == current)
            .unwrap_or(0);
        let next =
            VIRTUAL_CONTROLS_OPACITY_STEPS[(index + 1) % VIRTUAL_CONTROLS_OPACITY_STEPS.len()];
        if let Err(error) = self.set_virtual_controls_opacity(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Current overall size of the Android virtual gamepad, as a percentage.
    pub fn virtual_controls_size_percent(&self) -> u8 {
        self.virtual_controls_size_percent
    }

    /// Persists a supported virtual-control size percentage.
    pub fn set_virtual_controls_size_percent(&mut self, size_percent: u8) -> std::io::Result<()> {
        if !VIRTUAL_CONTROLS_SIZE_STEPS.contains(&size_percent) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsupported virtual-control size",
            ));
        }
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory
                .join(VIRTUAL_CONTROLS_SIZE_FILE),
            format!("{VIRTUAL_CONTROLS_SIZE_MAGIC}\nsize_percent={size_percent}\n"),
        )?;
        self.virtual_controls_size_percent = size_percent;
        self.status = Some(format!("TAMANHO DOS CONTROLES: {size_percent}%"));
        Ok(())
    }

    fn cycle_virtual_controls_size_from_settings(&mut self) {
        let current = self.virtual_controls_size_percent;
        let index = VIRTUAL_CONTROLS_SIZE_STEPS
            .iter()
            .position(|value| *value == current)
            .unwrap_or(1);
        let next = VIRTUAL_CONTROLS_SIZE_STEPS[(index + 1) % VIRTUAL_CONTROLS_SIZE_STEPS.len()];
        if let Err(error) = self.set_virtual_controls_size_percent(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Selected global layout preset for the Android virtual gamepad.
    pub fn virtual_controls_preset(&self) -> VirtualControlPreset {
        self.virtual_controls_preset
    }

    /// Persists a global virtual-control layout preset.
    pub fn set_virtual_controls_preset(
        &mut self,
        preset: VirtualControlPreset,
    ) -> std::io::Result<()> {
        fs::create_dir_all(&self.scan_settings_directory)?;
        fs::write(
            self.scan_settings_directory
                .join(VIRTUAL_CONTROLS_PRESET_FILE),
            format!(
                "{VIRTUAL_CONTROLS_PRESET_MAGIC}\npreset={}\n",
                preset.config_value()
            ),
        )?;
        self.virtual_controls_preset = preset;
        self.status = Some(format!("PRESET DE CONTROLES: {}", preset.label()));
        Ok(())
    }

    fn cycle_virtual_controls_preset_from_settings(&mut self) {
        let index = VirtualControlPreset::ALL
            .iter()
            .position(|preset| *preset == self.virtual_controls_preset)
            .unwrap_or(0);
        let next = VirtualControlPreset::ALL[(index + 1) % VirtualControlPreset::ALL.len()];
        if let Err(error) = self.set_virtual_controls_preset(next) {
            self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"));
        }
    }

    /// Selects the active title and loads its saved control override, if one exists.
    ///
    /// Titles without a validated identity always inherit the global layout. Changing
    /// the active title does not write a profile; the first edit materializes an override.
    pub fn set_active_game_identity(&mut self, identity: Option<GameIdentity>) {
        if self.active_game_identity == identity {
            return;
        }
        self.active_game_identity = identity;
        self.virtual_control_edit_scope = if identity.is_some() {
            VirtualControlEditScope::Game
        } else {
            VirtualControlEditScope::Global
        };

        if let Some(identity) = identity {
            if let Some(positions) =
                load_game_virtual_control_positions(&self.scan_settings_directory, identity)
            {
                self.virtual_control_positions = positions;
                self.active_game_control_override = true;
            } else {
                self.virtual_control_positions = self.global_virtual_control_positions;
                self.active_game_control_override = false;
            }
        } else {
            self.virtual_control_positions = self.global_virtual_control_positions;
            self.active_game_control_override = false;
        }
    }

    /// Returns the validated identity of the currently active title, if available.
    pub fn active_game_identity(&self) -> Option<GameIdentity> {
        self.active_game_identity
    }

    /// Returns whether the active title has a persisted or pending control override.
    pub fn game_has_control_override(&self) -> bool {
        self.active_game_control_override
    }

    /// Current scope chosen for edits made by the virtual-control editor.
    pub fn virtual_control_edit_scope(&self) -> VirtualControlEditScope {
        self.virtual_control_edit_scope
    }

    /// Switches between global and per-title editing. Games without a validated
    /// title ID cannot enter per-title mode and remain on the global profile.
    pub fn toggle_virtual_control_edit_scope(&mut self) -> bool {
        if self.active_game_identity.is_none() {
            self.virtual_control_edit_scope = VirtualControlEditScope::Global;
            self.status =
                Some("ESTE JOGO NÃO TEM TITLE ID VALIDADO; PERFIL GLOBAL EM USO".to_string());
            return false;
        }
        self.virtual_control_edit_scope = match self.virtual_control_edit_scope {
            VirtualControlEditScope::Global => VirtualControlEditScope::Game,
            VirtualControlEditScope::Game => VirtualControlEditScope::Global,
        };
        self.status = Some(match self.virtual_control_edit_scope {
            VirtualControlEditScope::Global => "EDIÇÃO DE CONTROLES: PERFIL GLOBAL".to_string(),
            VirtualControlEditScope::Game => "EDIÇÃO DE CONTROLES: PERFIL DESTE JOGO".to_string(),
        });
        true
    }

    /// Returns the effective layout used while the game is running.
    pub fn virtual_control_positions(&self) -> &VirtualControlPositions {
        &self.virtual_control_positions
    }

    /// Returns the layout currently shown by the editor. This may be the global
    /// layout even while the running game has its own independent override.
    pub fn virtual_control_editor_positions(&self) -> &VirtualControlPositions {
        match self.virtual_control_edit_scope {
            VirtualControlEditScope::Global => &self.global_virtual_control_positions,
            VirtualControlEditScope::Game => &self.virtual_control_positions,
        }
    }

    /// Applies a transient drag delta in hundredths of a percent.
    ///
    /// The first per-title change copies the global profile, preserving inheritance
    /// until the user actually edits that game. Persist once after drag release.
    pub fn move_virtual_control(
        &mut self,
        orientation: u32,
        button: u32,
        delta_x: i16,
        delta_y: i16,
    ) -> bool {
        match self.virtual_control_edit_scope {
            VirtualControlEditScope::Game if self.active_game_identity.is_some() => {
                if self.active_game_control_override {
                    self.virtual_control_positions
                        .adjust(orientation, button, delta_x, delta_y)
                } else {
                    let mut positions = self.global_virtual_control_positions;
                    let previous = positions.offset(orientation, button);
                    let accepted = positions.adjust(orientation, button, delta_x, delta_y);
                    if accepted && positions.offset(orientation, button) != previous {
                        self.virtual_control_positions = positions;
                        self.active_game_control_override = true;
                    }
                    accepted
                }
            }
            _ => {
                let changed = self.global_virtual_control_positions.adjust(
                    orientation,
                    button,
                    delta_x,
                    delta_y,
                );
                if !self.active_game_control_override {
                    self.virtual_control_positions = self.global_virtual_control_positions;
                }
                changed
            }
        }
    }

    /// Updates one button's scale during the editor gesture; the host saves on release.
    pub fn resize_virtual_control(
        &mut self,
        orientation: u32,
        button: u32,
        size_percent: u8,
    ) -> bool {
        match self.virtual_control_edit_scope {
            VirtualControlEditScope::Game if self.active_game_identity.is_some() => {
                if self.active_game_control_override {
                    self.virtual_control_positions.set_size_percent(
                        orientation,
                        button,
                        size_percent,
                    )
                } else {
                    let mut positions = self.global_virtual_control_positions;
                    let previous = positions.size_percent(orientation, button);
                    let accepted = positions.set_size_percent(orientation, button, size_percent);
                    if accepted && positions.size_percent(orientation, button) != previous {
                        self.virtual_control_positions = positions;
                        self.active_game_control_override = true;
                    }
                    accepted
                }
            }
            _ => {
                let changed = self.global_virtual_control_positions.set_size_percent(
                    orientation,
                    button,
                    size_percent,
                );
                if !self.active_game_control_override {
                    self.virtual_control_positions = self.global_virtual_control_positions;
                }
                changed
            }
        }
    }

    /// Saves the selected scope without overwriting the other profile.
    pub fn save_virtual_control_positions(&mut self) -> std::io::Result<()> {
        if self.virtual_control_edit_scope == VirtualControlEditScope::Game
            && self.active_game_identity.is_some()
            && !self.active_game_control_override
        {
            self.status = Some("PERFIL DO JOGO CONTINUA HERDANDO O PADRÃO GLOBAL".to_string());
            return Ok(());
        }

        let destination = match (self.virtual_control_edit_scope, self.active_game_identity) {
            (VirtualControlEditScope::Game, Some(identity)) => {
                game_virtual_control_layout_path(&self.scan_settings_directory, identity)
            }
            _ => self
                .scan_settings_directory
                .join(VIRTUAL_CONTROL_LAYOUT_FILE),
        };
        fs::create_dir_all(
            destination
                .parent()
                .expect("control profile paths always have a parent directory"),
        )?;
        let positions = match self.virtual_control_edit_scope {
            VirtualControlEditScope::Game if self.active_game_identity.is_some() => {
                &self.virtual_control_positions
            }
            _ => &self.global_virtual_control_positions,
        };
        fs::write(destination, positions.to_config_string())?;
        if self.virtual_control_edit_scope == VirtualControlEditScope::Game
            && self.active_game_identity.is_some()
        {
            self.active_game_control_override = true;
        } else if !self.active_game_control_override {
            self.virtual_control_positions = self.global_virtual_control_positions;
        }
        self.status = Some("LAYOUT DOS CONTROLES SALVO".to_string());
        Ok(())
    }

    /// Restores the selected orientation to the default layout in the chosen scope.
    pub fn reset_virtual_control_positions(&mut self, orientation: u32) -> std::io::Result<()> {
        match self.virtual_control_edit_scope {
            VirtualControlEditScope::Game if self.active_game_identity.is_some() => {
                if self.active_game_control_override {
                    self.virtual_control_positions
                        .reset_orientation(orientation);
                } else {
                    let mut positions = self.global_virtual_control_positions;
                    positions.reset_orientation(orientation);
                    if positions != self.global_virtual_control_positions {
                        self.virtual_control_positions = positions;
                        self.active_game_control_override = true;
                    }
                }
            }
            _ => {
                self.global_virtual_control_positions
                    .reset_orientation(orientation);
                if !self.active_game_control_override {
                    self.virtual_control_positions = self.global_virtual_control_positions;
                }
            }
        }
        self.save_virtual_control_positions()
    }

    /// Removes the active title's entire override and returns it to global inheritance.
    pub fn reset_game_virtual_control_profile(&mut self) -> std::io::Result<bool> {
        let Some(identity) = self.active_game_identity else {
            return Ok(false);
        };
        let path = game_virtual_control_layout_path(&self.scan_settings_directory, identity);
        let removed_file = match fs::remove_file(path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let had_override = self.active_game_control_override;
        self.active_game_control_override = false;
        self.virtual_control_positions = self.global_virtual_control_positions;
        self.status = Some(if had_override || removed_file {
            "PERFIL DE CONTROLES DO JOGO RESTAURADO".to_string()
        } else {
            "O JOGO JÁ USA O PADRÃO GLOBAL".to_string()
        });
        Ok(had_override || removed_file)
    }

    /// Current persisted roots and scanner options.
    pub fn scan_config(&self) -> &LibraryScanConfig {
        &self.scan_config
    }

    fn normalize_scan_directory_offset(&mut self) {
        let last_page_start = self.scan_config.directories.len().saturating_sub(1)
            / VISIBLE_SCAN_DIRECTORIES
            * VISIBLE_SCAN_DIRECTORIES;
        self.scan_directory_offset = self.scan_directory_offset.min(last_page_start);
    }

    fn scan_directory_page_button_label(&self) -> Option<String> {
        let total = self.scan_config.directories.len();
        if total <= VISIBLE_SCAN_DIRECTORIES {
            return None;
        }

        let next_start = if self.scan_directory_offset + VISIBLE_SCAN_DIRECTORIES >= total {
            0
        } else {
            self.scan_directory_offset + VISIBLE_SCAN_DIRECTORIES
        };
        let next_end = (next_start + VISIBLE_SCAN_DIRECTORIES).min(total);
        if next_start == 0 {
            Some(format!(
                "VOLTAR ÀS PRIMEIRAS PASTAS 1-{next_end} DE {total}  <"
            ))
        } else {
            Some(format!(
                "VER PRÓXIMAS PASTAS {}-{next_end} DE {total}  >",
                next_start + 1
            ))
        }
    }

    fn advance_scan_directory_page(&mut self) {
        let total = self.scan_config.directories.len();
        if total <= VISIBLE_SCAN_DIRECTORIES {
            return;
        }
        self.scan_directory_offset =
            if self.scan_directory_offset + VISIBLE_SCAN_DIRECTORIES >= total {
                0
            } else {
                self.scan_directory_offset + VISIBLE_SCAN_DIRECTORIES
            };
        let first = self.scan_directory_offset + 1;
        let last = (self.scan_directory_offset + VISIBLE_SCAN_DIRECTORIES).min(total);
        self.status = Some(format!("EXIBINDO PASTAS {first}-{last} DE {total}"));
    }

    /// Persists a new game folder without scanning it immediately.
    ///
    /// Mobile frontends should use this method and run
    /// `scan_library_config` on a worker thread. Returns `Ok(None)` when the
    /// folder is already configured.
    pub fn add_scan_directory_deferred(
        &mut self,
        directory: impl Into<PathBuf>,
    ) -> std::io::Result<Option<LibraryScanConfig>> {
        let mut updated = self.scan_config.clone();
        if !updated.add_directory(directory) {
            return Ok(None);
        }
        save_library_scan_config(&self.scan_settings_directory, &updated)?;
        self.scan_config = updated;
        self.scan_directory_offset = self.scan_config.directories.len().saturating_sub(1)
            / VISIBLE_SCAN_DIRECTORIES
            * VISIBLE_SCAN_DIRECTORIES;
        self.status = Some("PASTA ADICIONADA — PREPARANDO A BIBLIOTECA".to_string());
        Ok(Some(self.scan_config.clone()))
    }

    /// Adds a mobile-selected folder and enables recursive discovery.
    ///
    /// Android users commonly select a parent folder containing a per-game
    /// subfolder. Re-selecting an existing root also upgrades older
    /// non-recursive configurations so its nested games become discoverable.
    pub fn add_scan_directory_recursive_deferred(
        &mut self,
        directory: impl Into<PathBuf>,
    ) -> std::io::Result<Option<LibraryScanConfig>> {
        let mut updated = self.scan_config.clone();
        let added = updated.add_directory(directory);
        let recursion_changed = !updated.options.recursive;
        updated.options.recursive = true;
        if !added && !recursion_changed {
            return Ok(None);
        }
        save_library_scan_config(&self.scan_settings_directory, &updated)?;
        self.scan_config = updated;
        self.scan_directory_offset = self.scan_config.directories.len().saturating_sub(1)
            / VISIBLE_SCAN_DIRECTORIES
            * VISIBLE_SCAN_DIRECTORIES;
        self.status = Some("PASTA ADICIONADA — PREPARANDO A BIBLIOTECA".to_string());
        Ok(Some(self.scan_config.clone()))
    }

    /// Adds a game folder and immediately persists and rescans the library.
    ///
    /// Desktop callers retain the synchronous convenience API; mobile frontends
    /// should use `add_scan_directory_deferred` to keep file access off the UI thread.
    pub fn add_scan_directory(&mut self, directory: impl Into<PathBuf>) -> std::io::Result<bool> {
        let Some(config) = self.add_scan_directory_deferred(directory)? else {
            return Ok(false);
        };
        let result = Self::scan_library_config(&config);
        self.apply_scan_result(result);
        self.status = Some("PASTA ADICIONADA À BIBLIOTECA".to_string());
        Ok(true)
    }

    /// Removes a configured folder and immediately persists and rescans.
    ///
    /// Returns `Ok(false)` if the folder is unknown or it is the last root.
    pub fn remove_scan_directory(&mut self, directory: &Path) -> std::io::Result<bool> {
        let mut updated = self.scan_config.clone();
        if !updated.remove_directory(directory) {
            return Ok(false);
        }
        save_library_scan_config(&self.scan_settings_directory, &updated)?;
        self.scan_config = updated;
        self.normalize_scan_directory_offset();
        self.reload();
        self.status = Some("PASTA REMOVIDA DA BIBLIOTECA".to_string());
        Ok(true)
    }

    /// Enables or disables recursive scanning and immediately persists and rescans.
    ///
    /// Returns `Ok(false)` when the requested value is already active.
    pub fn set_recursive_scan(&mut self, recursive: bool) -> std::io::Result<bool> {
        if self.scan_config.options.recursive == recursive {
            return Ok(false);
        }
        let mut updated = self.scan_config.clone();
        updated.options.recursive = recursive;
        save_library_scan_config(&self.scan_settings_directory, &updated)?;
        self.scan_config = updated;
        self.reload();
        self.status = Some(if recursive {
            "BUSCA RECURSIVA ATIVADA".to_string()
        } else {
            "BUSCA RECURSIVA DESATIVADA".to_string()
        });
        Ok(true)
    }

    fn toggle_recursive_from_settings(&mut self) {
        match self.set_recursive_scan(!self.scan_config.options.recursive) {
            Ok(true) | Ok(false) => {}
            Err(error) => {
                self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A CONFIGURAÇÃO: {error}"))
            }
        }
    }

    fn remove_scan_directory_from_settings(&mut self, index: usize) {
        let Some(directory) = self.scan_config.directories.get(index).cloned() else {
            return;
        };
        match self.remove_scan_directory(&directory) {
            Ok(true) => {}
            Ok(false) => {
                self.status = Some("MANTENHA AO MENOS UMA PASTA NA BIBLIOTECA".to_string())
            }
            Err(error) => self.status = Some(format!("NÃO FOI POSSÍVEL REMOVER A PASTA: {error}")),
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        if self.page == LibraryPage::Home {
            let home_entries = self.home_entries();
            return home_entries
                .get(self.selected)
                .or_else(|| home_entries.first())
                .copied();
        }
        self.filtered_entries().get(self.selected).copied()
    }

    /// Returns the games shown on the Home carousel.
    ///
    /// Recent launches take priority. Before the first launch, the Home page
    /// uses the library itself so newly imported games are immediately visible.
    pub fn home_entries(&self) -> Vec<&Entry> {
        let mut ordered = self.recent_entries();
        for entry in &self.entries {
            let already_recent = ordered
                .iter()
                .any(|recent| recent.path.as_path() == entry.path.as_path());
            if !already_recent {
                ordered.push(entry);
            }
        }
        ordered
    }

    /// Returns valid recent entries in most-recently-launched order.
    pub fn recent_entries(&self) -> Vec<&Entry> {
        self.recent
            .iter()
            .filter_map(|id| {
                self.entries
                    .iter()
                    .find(|entry| library_path_id(&entry.path).as_deref() == Some(id.as_str()))
            })
            .collect()
    }

    /// Number of entries shown by the current library section.
    pub fn visible_entry_count(&self) -> usize {
        self.filtered_entries().len()
    }

    /// True when an entry has a successful launch in the persistent Recent list.
    pub fn is_recent(&self, entry: &Entry) -> bool {
        library_path_id(&entry.path)
            .is_some_and(|id| self.recent.iter().any(|recent| recent == &id))
    }

    /// True when an entry is in the user's persistent favorites collection.
    pub fn is_favorite(&self, entry: &Entry) -> bool {
        library_path_id(&entry.path).is_some_and(|id| self.favorites.contains(&id))
    }

    /// Adds or removes the currently selected item from Favorites.
    pub fn toggle_selected_favorite(&mut self) -> bool {
        let Some(entry) = self.selected_entry() else {
            return false;
        };
        let Some(id) = library_path_id(&entry.path) else {
            return false;
        };
        if !self.favorites.remove(&id) {
            self.favorites.insert(id);
        }
        self.persist_library_ids("favorites.txt", self.favorites.iter().cloned());
        self.status = Some("Favoritos atualizados".to_string());
        true
    }

    /// Records a successfully launched game at the front of the persistent Recent list.
    pub fn mark_launched(&mut self, path: &Path) {
        let Some(id) = library_path_id(path) else {
            return;
        };
        self.recent.retain(|item| item != &id);
        self.recent.insert(0, id);
        self.recent.truncate(24);
        self.selected = 0;
        self.first_visible = 0;
        self.persist_library_ids("recent.txt", self.recent.iter().cloned());
        self.status = None;
    }

    /// Number of existing game entries currently saved in Favorites.
    pub fn favorite_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| self.is_favorite(entry))
            .count()
    }

    /// Number of valid game entries kept in Recent.
    pub fn recent_count(&self) -> usize {
        self.recent_entries().len()
    }

    fn persist_view_preferences(&mut self) {
        let preferences = LibraryPreferences {
            sort_descending: self.sort_descending,
            view_mode: self.view_mode,
        };
        if let Err(error) = save_library_preferences(&self.scan_settings_directory, preferences) {
            self.status = Some(format!(
                "NÃO FOI POSSÍVEL SALVAR AS PREFERÊNCIAS DA BIBLIOTECA: {error}"
            ));
        }
    }

    /// Switches between A–Z and Z–A; the Recent section keeps its time order.
    pub fn toggle_sort_order(&mut self) {
        self.sort_descending = !self.sort_descending;
        self.selected = 0;
        self.first_visible = 0;
        self.status = Some(
            if self.sort_descending {
                "Ordem: Z–A"
            } else {
                "Ordem: A–Z"
            }
            .to_string(),
        );
        self.persist_view_preferences();
    }

    /// Advances the file-extension filter and resets the visible selection.
    pub fn cycle_format_filter(&mut self) {
        self.format_filter = self.format_filter.next();
        self.selected = 0;
        self.first_visible = 0;
        self.status = Some(format!("Filtro de formato: {}", self.format_filter.label()));
    }

    /// Updates the input mode shown by shared launcher command hints.
    ///
    /// Hosts call this when keyboard, gamepad, mouse or touch input becomes
    /// active. It is transient and is never written to user settings.
    pub fn set_input_method(&mut self, input_method: super::console_ui::InputMethod) {
        self.input_method = input_method;
    }

    pub fn input_method(&self) -> super::console_ui::InputMethod {
        self.input_method
    }

    /// Tracks desktop pointer movement without changing keyboard/gamepad selection.
    pub fn set_mouse_position(&mut self, position: Option<(i32, i32)>) {
        self.mouse_position = position.filter(|(x, y)| *x >= 0 && *y >= 0);
    }

    /// Current extension filter applied to collection pages.
    pub fn format_filter(&self) -> LibraryFormatFilter {
        self.format_filter
    }

    /// Switches the landscape collection between a compact grid and a readable list.
    pub fn toggle_view_mode(&mut self) {
        self.view_mode = match self.view_mode {
            LibraryViewMode::Grid => LibraryViewMode::List,
            LibraryViewMode::List => LibraryViewMode::Grid,
        };
        self.selected = 0;
        self.first_visible = 0;
        self.status = Some(
            match self.view_mode {
                LibraryViewMode::Grid => "Visualização: grade",
                LibraryViewMode::List => "Visualização: lista",
            }
            .to_string(),
        );
        self.persist_view_preferences();
    }

    /// True when the responsive landscape collection is displayed as a list.
    pub fn is_list_view(&self) -> bool {
        self.view_mode == LibraryViewMode::List
    }

    /// Enables a touch-operated on-screen keyboard for hosts without a system text field.
    pub fn set_touch_keyboard_enabled(&mut self, enabled: bool) {
        self.touch_keyboard_enabled = enabled;
        if !enabled {
            self.touch_keyboard_open = false;
        }
    }

    /// Current search text, shared by the desktop and Android library.
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// True while keyboard text should be sent to the search or folder-path field.
    pub fn search_is_focused(&self) -> bool {
        self.search_focused || self.scan_path_input_focused
    }

    /// True while the built-in touch keyboard is visible.
    pub fn touch_keyboard_is_open(&self) -> bool {
        self.touch_keyboard_open
    }

    /// Gives the search field focus; touch hosts also open the built-in keyboard.
    pub fn focus_search(&mut self) {
        self.scan_path_input_focused = false;
        self.search_focused = true;
        self.touch_keyboard_open = self.touch_keyboard_enabled;
        self.status = None;
    }

    /// Opens the folder-path field in Settings. Confirming adds the directory if it exists.
    pub fn focus_scan_path(&mut self) {
        if self.page != LibraryPage::Settings {
            return;
        }
        self.search_focused = false;
        self.scan_path_input_focused = true;
        self.search_query.clear();
        self.touch_keyboard_open = self.touch_keyboard_enabled;
        self.status = Some("DIGITE O CAMINHO DA PASTA E CONFIRME".to_string());
    }

    /// Queues a host-native directory chooser request from a user action.
    ///
    /// Desktop resolves this through the operating-system folder dialog.
    /// The Rust-only Android NativeActivity handles it with its in-app,
    /// path-based directory browser; Android SAF tree-URI support is separate
    /// and is not implied by this request.
    pub fn request_folder_picker(&mut self) {
        self.select_page(LibraryPage::Settings);
        self.search_focused = false;
        self.scan_path_input_focused = false;
        self.search_query.clear();
        self.touch_keyboard_open = false;
        if let Some((locations, start)) = self.folder_browser_hosting.clone() {
            self.folder_browser =
                Some(super::folder_browser::FolderBrowser::open(start, locations));
            self.status = None;
            return;
        }
        self.folder_picker_requested = true;
        self.status = Some("SELECIONE UMA PASTA PARA ADICIONAR".to_string());
    }

    /// Makes "Import folder" open the in-app browser instead of a host
    /// request. `locations` are the quick-jump cards; `start` the first folder.
    pub fn set_in_app_folder_browser(
        &mut self,
        locations: Vec<super::folder_browser::Location>,
        start: PathBuf,
    ) {
        self.folder_browser_hosting = Some((locations, start));
    }

    pub fn folder_browser_is_open(&self) -> bool {
        self.folder_browser.is_some()
    }

    /// Closes the in-app browser without choosing; true if it was open.
    pub fn cancel_folder_browser(&mut self) -> bool {
        if self.folder_browser.take().is_some() {
            self.status = Some("IMPORTAÇÃO DE PASTA CANCELADA".to_string());
            true
        } else {
            false
        }
    }

    fn finish_folder_browser(&mut self, outcome: super::folder_browser::BrowserOutcome) {
        use super::folder_browser::BrowserOutcome;
        match outcome {
            BrowserOutcome::Open => {}
            BrowserOutcome::Cancelled => {
                self.cancel_folder_browser();
            }
            BrowserOutcome::Chosen(path) => {
                self.folder_browser = None;
                match self.add_scan_directory(path) {
                    Ok(true) => {}
                    Ok(false) => self.status = Some("ESSA PASTA JÁ ESTÁ NA BIBLIOTECA".to_string()),
                    Err(error) => {
                        self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A PASTA: {error}"));
                    }
                }
            }
        }
    }

    fn folder_browser_geometry(
        &self,
        width: u32,
        height: u32,
    ) -> Option<super::folder_browser::BrowserGeometry> {
        let (_, _, lw, lh) = responsive_metrics(width, height)?;
        super::folder_browser::geometry(lw, lh)
    }

    /// Keyboard/controller direction while the browser is open: vertical moves
    /// the selection, horizontal opens (`+`) or goes up (`-`).
    fn folder_browser_move(&mut self, vertical: bool, delta: i32, width: u32, height: u32) {
        let rows = self
            .folder_browser_geometry(width, height)
            .map_or(1, |geometry| geometry.visible_rows);
        let Some(browser) = self.folder_browser.as_mut() else {
            return;
        };
        if vertical {
            browser.move_selection(delta);
        } else if delta > 0 {
            browser.enter_selected();
        } else {
            browser.go_up();
        }
        browser.follow_selection(rows);
    }

    fn click_folder_browser(&mut self, x: f32, y: f32, width: u32, height: u32) -> ClickResult {
        let Some(geometry) = self.folder_browser_geometry(width, height) else {
            return ClickResult::Ignored;
        };
        let rows = geometry.visible_rows;
        let outcome = {
            let Some(browser) = self.folder_browser.as_mut() else {
                return ClickResult::Ignored;
            };
            let Some(hit) = browser.hit_test(&geometry, x, y) else {
                return ClickResult::Ignored;
            };
            let outcome = browser.click(hit);
            browser.follow_selection(rows);
            outcome
        };
        self.finish_folder_browser(outcome);
        ClickResult::Ignored
    }

    fn draw_folder_browser(&self, frame: &mut [u8], width: u32, height: u32) {
        use super::console_ui::InputMethod;
        use super::folder_browser::{BrowserPalette, BrowserText};
        let (Some(browser), Some((_, scale, lw, lh))) = (
            self.folder_browser.as_ref(),
            responsive_metrics(width, height),
        ) else {
            return;
        };
        let Some(geometry) = super::folder_browser::geometry(lw, lh) else {
            return;
        };
        let t = |pt: &'static str, en: &'static str, es: &'static str| {
            self.ui_text(pt, en, es).to_string()
        };
        let text = BrowserText {
            title: t("Importar pasta", "Add folder", "Importar carpeta"),
            use_label: t("Usar esta pasta", "Use this folder", "Usar esta carpeta"),
            cancel_label: t("Cancelar", "Cancel", "Cancelar"),
            up_label: t("Subir", "Up", "Subir"),
            path_label: t("Local", "Location", "Ruta"),
            empty_label: t(
                "Nenhuma subpasta neste local",
                "No subfolders in this location",
                "No hay subcarpetas en esta ubicación",
            ),
            hint: t(
                "Setas navegar  ·  Direita abrir  ·  Esquerda subir  ·  R usar pasta  ·  Esc cancelar",
                "Arrows move  ·  Right open  ·  Left up  ·  R use folder  ·  Esc cancel",
                "Flechas mover  ·  Derecha abrir  ·  Izquierda subir  ·  R usar carpeta  ·  Esc cancelar",
            ),
        };
        let palette = BrowserPalette {
            panel: self.theme_color(brand::SURFACE_PANEL),
            card: self.theme_color(brand::SURFACE_CARD),
            selected: self.theme_color(brand::SURFACE_SELECTED),
            button: self.theme_color(brand::SURFACE_BUTTON),
            border: self.theme_color(brand::BORDER),
            accent: self.ui_accent_color(),
            show_focus: matches!(
                self.input_method,
                InputMethod::Keyboard | InputMethod::Gamepad
            ),
        };
        let mut canvas =
            super::console_ui::Canvas::new(frame, width as usize, height as usize, scale);
        canvas.accent = palette.accent;
        browser.render(&mut canvas, &geometry, palette, &text);
    }

    /// Returns and clears a pending native folder-picker request.
    pub fn take_folder_picker_request(&mut self) -> bool {
        std::mem::take(&mut self.folder_picker_requested)
    }

    /// Enables the custom-wallpaper directory picker supplied by the frontend.
    pub fn set_custom_wallpaper_picker_available(&mut self, available: bool) {
        self.custom_wallpaper_picker_available = available;
    }

    /// Requests a folder containing one static RGBA frame or a loopable frame sequence.
    pub fn request_custom_wallpaper_picker(&mut self) {
        self.select_page(LibraryPage::Settings);
        self.settings_section = SettingsSection::Personalization;
        self.settings_controls_focused = false;
        self.search_focused = false;
        self.scan_path_input_focused = false;
        self.touch_keyboard_open = false;
        if self.custom_wallpaper_picker_available {
            self.custom_wallpaper_picker_requested = true;
            self.status = Some(
                self.ui_text(
                    "SELECIONE UMA PASTA COM IMAGENS PNG/JPG/WEBP OU QUADROS RGBA",
                    "SELECT A FOLDER WITH PNG/JPG/WEBP IMAGES OR RAW RGBA FRAMES",
                    "SELECCIONA UNA CARPETA CON IMÁGENES PNG/JPG/WEBP O FOTOGRAMAS RGBA",
                )
                .to_string(),
            );
        } else {
            self.status = Some(
                "A SELEÇÃO DE PAPEL DE PAREDE PERSONALIZADO AINDA NÃO ESTÁ DISPONÍVEL NESTA PLATAFORMA"
                    .to_string(),
            );
        }
    }

    /// Returns and clears a pending custom-wallpaper directory request.
    pub fn take_custom_wallpaper_picker_request(&mut self) -> bool {
        std::mem::take(&mut self.custom_wallpaper_picker_requested)
    }

    /// Returns the saved custom-wallpaper frame directory, if any.
    pub fn custom_wallpaper_directory(&self) -> Option<&Path> {
        self.custom_wallpaper_directory.as_deref()
    }

    /// Saves the custom wallpaper directory selected by the host.
    pub fn set_custom_wallpaper_directory(
        &mut self,
        directory: Option<PathBuf>,
    ) -> std::io::Result<()> {
        let directory = match directory {
            Some(directory) => {
                let directory = fs::canonicalize(directory)?;
                if !directory.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "custom wallpaper path is not a directory",
                    ));
                }
                Some(directory)
            }
            None => None,
        };
        save_custom_wallpaper_directory(&self.scan_settings_directory, directory.as_deref())?;
        self.custom_wallpaper_directory = directory;
        if self.custom_wallpaper_directory.is_some() && !self.ui_preferences.wallpaper_enabled {
            let mut preferences = self.ui_preferences;
            preferences.wallpaper_enabled = true;
            preferences.backdrop = super::backdrop::BackdropStyle::Wallpaper;
            self.update_ui_preferences(preferences);
        }
        Ok(())
    }

    /// Opens the folder settings and focuses the Rust path-entry fallback.
    pub fn begin_add_folder_path(&mut self) {
        self.select_page(LibraryPage::Settings);
        self.focus_scan_path();
    }

    /// Appends printable text from a physical/system keyboard or folder-path field.
    pub fn input_search_char(&mut self, character: char) -> bool {
        let limit = if self.scan_path_input_focused {
            1024
        } else {
            96
        };
        if (!self.search_focused && !self.scan_path_input_focused)
            || character.is_control()
            || self.search_query.chars().count() >= limit
        {
            return false;
        }
        self.search_query.push(character);
        if !self.scan_path_input_focused {
            self.reset_search_selection();
        }
        true
    }

    /// Removes one Unicode scalar from the current search.
    pub fn backspace_search(&mut self) -> bool {
        if (!self.search_focused && !self.scan_path_input_focused)
            || self.search_query.pop().is_none()
        {
            return false;
        }
        if !self.scan_path_input_focused {
            self.reset_search_selection();
        }
        true
    }

    /// Clears the active search query or folder path without closing text entry.
    pub fn clear_search(&mut self) {
        if !self.search_query.is_empty() {
            self.search_query.clear();
            if !self.scan_path_input_focused {
                self.reset_search_selection();
            }
        }
    }

    /// Cancels the active text field without adding a pending folder path.
    pub fn cancel_text_entry(&mut self) {
        if self.scan_path_input_focused {
            self.scan_path_input_focused = false;
            self.search_query.clear();
            self.status = Some("ADIÇÃO DE PASTA CANCELADA".to_string());
        } else {
            self.search_focused = false;
        }
        self.touch_keyboard_open = false;
    }

    /// Closes text entry. A confirmed folder path is added only when it names an
    /// existing directory; an invalid path leaves the active library intact.
    pub fn finish_search(&mut self) {
        if self.scan_path_input_focused {
            self.scan_path_input_focused = false;
            self.touch_keyboard_open = false;
            let value = std::mem::take(&mut self.search_query);
            let value = value.trim();
            if value.is_empty() {
                self.status = Some("NENHUM CAMINHO INFORMADO".to_string());
                return;
            }
            let directory = PathBuf::from(value);
            if !directory.is_dir() {
                self.status = Some("PASTA NÃO ENCONTRADA OU SEM ACESSO".to_string());
                return;
            }
            match self.add_scan_directory(directory) {
                Ok(true) => {}
                Ok(false) => self.status = Some("ESSA PASTA JÁ ESTÁ NA BIBLIOTECA".to_string()),
                Err(error) => {
                    self.status = Some(format!("NÃO FOI POSSÍVEL SALVAR A PASTA: {error}"))
                }
            }
            return;
        }
        self.search_focused = false;
        self.touch_keyboard_open = false;
    }

    fn reset_search_selection(&mut self) {
        self.selected = 0;
        self.first_visible = 0;
        self.status = None;
    }

    /// Updates the external-media indicator shown on the home screen.
    pub fn set_external_media_playing(&mut self, playing: bool) {
        self.external_media_playing = playing;
    }

    pub fn external_media_playing(&self) -> bool {
        self.external_media_playing
    }

    /// Indicates whether the Android host can reliably detect external media.
    pub fn set_external_media_detection_available(&mut self, available: bool) {
        self.external_media_detection_available = available;
        if !available {
            self.external_media_playing = false;
        }
    }

    pub fn external_media_detection_available(&self) -> bool {
        self.external_media_detection_available
    }

    fn persist_library_ids(&self, file_name: &str, values: impl IntoIterator<Item = String>) {
        let directory = Path::new(&self.directory_label).join(".aceris");
        write_library_ids(&directory, file_name, values);
    }

    fn select_settings_section(&mut self, section: SettingsSection) {
        if self.scan_path_input_focused {
            self.cancel_text_entry();
        }
        if self.settings_section != section {
            self.settings_section = section;
            self.status = None;
            self.section_entered.set(Some(Instant::now()));
        }
        self.settings_controls_focused = false;
        self.settings_control_selected = 0;
    }

    fn ui_text(
        &self,
        portuguese: &'static str,
        english: &'static str,
        spanish: &'static str,
    ) -> &'static str {
        match self.ui_preferences.language {
            UiLanguage::PortugueseBr => portuguese,
            UiLanguage::English => english,
            UiLanguage::Spanish => spanish,
        }
    }

    /// Palette colour mapped through the active theme, for overlays drawn by
    /// frontends so they match the launcher.
    pub fn themed_color(&self, color: u32) -> u32 {
        self.theme_color(color)
    }

    /// Accent colour (0xRRGGBB) chosen in Personalization.
    pub fn ui_accent_color(&self) -> u32 {
        self.ui_preferences.accent.rgb()
    }

    pub fn ui_language(&self) -> &'static str {
        self.ui_preferences.language.id()
    }

    pub fn ui_theme(&self) -> &'static str {
        self.ui_preferences.theme.id()
    }

    fn theme_color(&self, color: u32) -> u32 {
        match self.ui_preferences.theme {
            UiTheme::Aceris => color,
            UiTheme::Midnight => match color {
                brand::PURPLE_LIGHT => 0x35394D,
                brand::SURFACE_BASE => 0x11131E,
                brand::SURFACE_HEADER => 0x1A1D2B,
                brand::SURFACE_PANEL => 0x222638,
                brand::SURFACE_CARD => 0x2A3043,
                brand::SURFACE_RAISED => 0x353B50,
                brand::SURFACE_BUTTON => 0x30364A,
                brand::BORDER => 0x505974,
                _ => color,
            },
            UiTheme::Ocean => match color {
                brand::PURPLE_LIGHT => 0x24536B,
                brand::SURFACE_BASE => 0x0A1D2C,
                brand::SURFACE_HEADER => 0x10283A,
                brand::SURFACE_PANEL => 0x143348,
                brand::SURFACE_CARD => 0x1A3C54,
                brand::SURFACE_RAISED => 0x24516A,
                brand::SURFACE_BUTTON => 0x1C455D,
                brand::BORDER => 0x376780,
                _ => color,
            },
            UiTheme::Forest => match color {
                brand::PURPLE_LIGHT => 0x31543F,
                brand::SURFACE_BASE => 0x101F18,
                brand::SURFACE_HEADER => 0x172A20,
                brand::SURFACE_PANEL => 0x203729,
                brand::SURFACE_CARD => 0x294632,
                brand::SURFACE_RAISED => 0x355A40,
                brand::SURFACE_BUTTON => 0x2E4D37,
                brand::BORDER => 0x4C7151,
                _ => color,
            },
            UiTheme::Graphite => match color {
                brand::PURPLE_LIGHT => 0x3D4251,
                brand::SURFACE_BASE => 0x11151B,
                brand::SURFACE_HEADER => 0x1A2029,
                brand::SURFACE_PANEL => 0x232C38,
                brand::SURFACE_CARD => 0x2B3542,
                brand::SURFACE_RAISED => 0x364354,
                brand::SURFACE_BUTTON => 0x33404F,
                brand::BORDER => 0x4B5D70,
                _ => color,
            },
            UiTheme::Sunset => match color {
                brand::PURPLE_LIGHT => 0x714454,
                brand::SURFACE_BASE => 0x201723,
                brand::SURFACE_HEADER => 0x2C1D30,
                brand::SURFACE_PANEL => 0x3A263B,
                brand::SURFACE_CARD => 0x4A3045,
                brand::SURFACE_RAISED => 0x5D3A52,
                brand::SURFACE_BUTTON => 0x57354A,
                brand::BORDER => 0x86556C,
                _ => color,
            },
            UiTheme::Aurora => match color {
                brand::PURPLE_LIGHT => 0x24485B,
                brand::SURFACE_BASE => 0x091923,
                brand::SURFACE_HEADER => 0x102632,
                brand::SURFACE_PANEL => 0x173543,
                brand::SURFACE_CARD => 0x1D4251,
                brand::SURFACE_RAISED => 0x295566,
                brand::SURFACE_BUTTON => 0x234A5A,
                brand::BORDER => 0x3D7180,
                _ => color,
            },
            UiTheme::Oled => match color {
                brand::PURPLE_LIGHT => 0x252630,
                brand::SURFACE_BASE => 0x06070A,
                brand::SURFACE_HEADER => 0x0D0E13,
                brand::SURFACE_PANEL => 0x13151B,
                brand::SURFACE_CARD => 0x1A1C23,
                brand::SURFACE_RAISED => 0x252832,
                brand::SURFACE_BUTTON => 0x20232B,
                brand::BORDER => 0x404653,
                _ => color,
            },
            // A deep violet palette with a restrained glow, echoing Aceris's
            // GameCube-inspired visual roots without borrowing console artwork.
            UiTheme::Indigo => match color {
                brand::PURPLE_LIGHT => 0x34305D,
                brand::SURFACE_BASE => 0x101020,
                brand::SURFACE_HEADER => 0x17172C,
                brand::SURFACE_PANEL => 0x20203A,
                brand::SURFACE_CARD => 0x292950,
                brand::SURFACE_RAISED => 0x393967,
                brand::SURFACE_BUTTON => 0x30305A,
                brand::BORDER => 0x54518A,
                _ => color,
            },
            // Cool blue surfaces designed for a calm, high-contrast library.
            UiTheme::Glacier => match color {
                brand::PURPLE_LIGHT => 0x254A62,
                brand::SURFACE_BASE => 0x0B1722,
                brand::SURFACE_HEADER => 0x112433,
                brand::SURFACE_PANEL => 0x173346,
                brand::SURFACE_CARD => 0x1C4054,
                brand::SURFACE_RAISED => 0x285770,
                brand::SURFACE_BUTTON => 0x244A60,
                brand::BORDER => 0x477B91,
                _ => color,
            },
            // Warm red-brown surfaces keep the selected tile legible.
            UiTheme::Ember => match color {
                brand::PURPLE_LIGHT => 0x653A35,
                brand::SURFACE_BASE => 0x1D1112,
                brand::SURFACE_HEADER => 0x291618,
                brand::SURFACE_PANEL => 0x3A1F22,
                brand::SURFACE_CARD => 0x4B282B,
                brand::SURFACE_RAISED => 0x613438,
                brand::SURFACE_BUTTON => 0x582E31,
                brand::BORDER => 0x895355,
                _ => color,
            },
            // Muted green surfaces for a softer, natural accent.
            UiTheme::Mint => match color {
                brand::PURPLE_LIGHT => 0x2C5A4D,
                brand::SURFACE_BASE => 0x0D1B19,
                brand::SURFACE_HEADER => 0x132823,
                brand::SURFACE_PANEL => 0x1C372F,
                brand::SURFACE_CARD => 0x24483B,
                brand::SURFACE_RAISED => 0x30604D,
                brand::SURFACE_BUTTON => 0x2A5143,
                brand::BORDER => 0x4C816D,
                _ => color,
            },
        }
    }

    fn update_ui_preferences(&mut self, preferences: UiPreferences) {
        match save_ui_preferences(&self.scan_settings_directory, preferences) {
            Ok(()) => {
                self.ui_preferences = preferences;
                font::set_typeface(preferences.typeface);
                self.status = None;
            }
            Err(error) => {
                self.status = Some(format!("Não foi possível salvar as preferências: {error}"));
            }
        }
    }

    fn cycle_ui_language(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.language = preferences.language.next();
        self.update_ui_preferences(preferences);
    }

    fn cycle_ui_theme(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.theme = preferences.theme.next();
        self.update_ui_preferences(preferences);
    }

    fn toggle_ui_motion(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.motion_enabled = !preferences.motion_enabled;
        self.update_ui_preferences(preferences);
    }

    fn toggle_ui_wallpaper(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.wallpaper_enabled = !preferences.wallpaper_enabled;
        preferences.backdrop = if preferences.wallpaper_enabled {
            super::backdrop::BackdropStyle::Gradient
        } else {
            super::backdrop::BackdropStyle::Plain
        };
        self.update_ui_preferences(preferences);
    }

    /// Steps through the background styles; "no wallpaper" is `Plain`.
    fn cycle_ui_backdrop(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.backdrop = preferences.backdrop.next();
        preferences.wallpaper_enabled =
            preferences.backdrop != super::backdrop::BackdropStyle::Plain;
        self.update_ui_preferences(preferences);
    }

    fn cycle_ui_accent(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.accent = preferences.accent.next();
        self.update_ui_preferences(preferences);
    }

    /// Cycles the background dimming through 0, 15, 30, 45 and 60 percent.
    fn cycle_ui_dim(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.dim_percent = if preferences.dim_percent >= 60 {
            0
        } else {
            preferences.dim_percent + 15
        };
        self.update_ui_preferences(preferences);
    }

    fn cycle_ui_motion_speed(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.motion_speed = preferences.motion_speed.next();
        self.update_ui_preferences(preferences);
    }

    fn toggle_ui_status_bar(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.status_bar_visible = !preferences.status_bar_visible;
        self.update_ui_preferences(preferences);
    }

    fn toggle_ui_hints(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.hints_visible = !preferences.hints_visible;
        self.update_ui_preferences(preferences);
    }

    fn cycle_ui_typeface(&mut self) {
        let mut preferences = self.ui_preferences;
        preferences.typeface = preferences.typeface.next();
        self.update_ui_preferences(preferences);
    }

    #[allow(dead_code)]
    fn render_ambient_background(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
    ) {
        if !self.ui_preferences.motion_enabled {
            return;
        }
        let phase = (self.animation_frame.get() % 720) as f32 / 720.0;
        for particle in 0..5 {
            let offset = (phase + particle as f32 * 0.197).fract();
            let x = 120.0 + offset * 840.0;
            let available_height = (logical_height - 112.0).max(1.0);
            let y = 92.0 + ((particle as f32 * 113.0 + offset * 74.0) % available_height);
            let radius = 1.4 + (particle % 2) as f32 * 0.5;
            responsive_circle_outline(
                frame,
                width,
                height,
                x,
                y,
                radius,
                0.75,
                scale,
                self.theme_color(brand::TEXT_SUBTLE),
            );
        }
    }

    fn render_console_background(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        use super::backdrop::{self, BackdropStyle};
        let style = self.ui_preferences.backdrop;
        let rgb_f = |color: u32| {
            let [r, g, b] = brand::rgb(self.theme_color(color));
            [f32::from(r), f32::from(g), f32::from(b)]
        };
        let accent = brand::rgb(self.ui_preferences.accent.rgb());
        let palette = backdrop::Palette {
            top: rgb_f(brand::PURPLE_LIGHT),
            bottom: rgb_f(brand::SURFACE_BASE),
            accent: [
                f32::from(accent[0]),
                f32::from(accent[1]),
                f32::from(accent[2]),
            ],
            highlight: rgb_f(brand::ACCENT_GREEN),
        };
        // Reduced motion freezes animated styles on one pleasant frame.
        let seconds = if self.ui_preferences.motion_enabled {
            self.animation_frame.get() as f32 / 60.0
        } else {
            12.0
        };
        backdrop::render(
            frame,
            width as usize,
            height as usize,
            style,
            &palette,
            seconds,
        );
        if style == BackdropStyle::Wallpaper {
            if let Some(background) = background {
                responsive_blend_background(frame, width, height, background);
            }
        }
        let dim = u32::from(self.ui_preferences.dim_percent.min(60));
        if dim > 0 {
            let keep = 100 - dim;
            for pixel in frame.chunks_exact_mut(4) {
                for channel in &mut pixel[..3] {
                    *channel = (u32::from(*channel) * keep / 100) as u8;
                }
            }
        }
        let _ = (scale, logical_height);
    }

    /// Returns focus to the Settings category row when a controller presses Back.
    pub fn return_settings_focus_to_tabs(&mut self) -> bool {
        if self.page == LibraryPage::Settings && self.settings_controls_focused {
            self.settings_controls_focused = false;
            return true;
        }
        false
    }

    /// Rows of the active settings section, in display order.
    fn settings_rows(&self) -> Vec<SettingRow> {
        use super::console_ui::SettingsValue as V;
        let language = self.ui_preferences.language;
        let text = |pt: &str, en: &str, es: &str| -> String {
            match language {
                UiLanguage::PortugueseBr => pt.to_string(),
                UiLanguage::English => en.to_string(),
                UiLanguage::Spanish => es.to_string(),
            }
        };
        let row = |id: SettingId, label: String, detail: String, value: V| SettingRow {
            id,
            label,
            detail,
            value,
            enabled: true,
        };
        let on_off = |on: bool| {
            if on {
                text("Ativado", "On", "Activado")
            } else {
                text("Desativado", "Off", "Desactivado")
            }
        };
        let mut rows = Vec::new();
        match self.settings_section {
            SettingsSection::Library => {
                rows.push(row(
                    SettingId::AddFolder,
                    text("Adicionar pasta", "Add folder", "Añadir carpeta"),
                    text(
                        "Escolha uma pasta com seus jogos",
                        "Choose a folder with your games",
                        "Elige una carpeta con tus juegos",
                    ),
                    V::Action(text("Escolher", "Choose", "Elegir")),
                ));
                rows.push(row(
                    SettingId::Refresh,
                    text(
                        "Atualizar biblioteca",
                        "Refresh library",
                        "Actualizar biblioteca",
                    ),
                    text(
                        "Procura jogos novos nas pastas",
                        "Look for new games in your folders",
                        "Busca juegos nuevos en las carpetas",
                    ),
                    V::Action(text("Atualizar", "Refresh", "Actualizar")),
                ));
                rows.push(row(
                    SettingId::Recursive,
                    text(
                        "Incluir subpastas",
                        "Include subfolders",
                        "Incluir subcarpetas",
                    ),
                    text(
                        "Lê também as pastas dentro das pastas",
                        "Also read folders inside your folders",
                        "También lee las carpetas dentro de las carpetas",
                    ),
                    V::Toggle(self.scan_config.options.recursive),
                ));
                rows.push(row(
                    SettingId::ViewMode,
                    text("Visualização", "View", "Vista"),
                    text(
                        "Grade ou lista de jogos",
                        "Grid or list of games",
                        "Cuadrícula o lista de juegos",
                    ),
                    V::Choice(match self.view_mode {
                        LibraryViewMode::Grid => text("Grade", "Grid", "Cuadrícula"),
                        LibraryViewMode::List => text("Lista", "List", "Lista"),
                    }),
                ));
                rows.push(row(
                    SettingId::SortOrder,
                    text("Ordenação", "Sort order", "Orden"),
                    text(
                        "Ordem dos títulos na biblioteca",
                        "Order of titles in the library",
                        "Orden de los títulos en la biblioteca",
                    ),
                    V::Choice(
                        if self.sort_descending {
                            "Z–A"
                        } else {
                            "A–Z"
                        }
                        .to_string(),
                    ),
                ));
                for (index, directory) in self.scan_config.directories.iter().enumerate() {
                    rows.push(row(
                        SettingId::RemoveFolder(index),
                        tail(&directory.to_string_lossy(), 44),
                        text("Pasta monitorada", "Scanned folder", "Carpeta supervisada"),
                        V::Action(text("Remover", "Remove", "Quitar")),
                    ));
                }
            }
            SettingsSection::Performance => {
                rows.push(row(
                    SettingId::PerformanceMode,
                    text("Modo desempenho", "Performance mode", "Modo de rendimiento"),
                    text(
                        "Aplica o perfil ao iniciar o próximo jogo",
                        "Applies the profile when the next game starts",
                        "Aplica el perfil al iniciar el siguiente juego",
                    ),
                    V::Toggle(self.performance_mode),
                ));
                rows.push(row(
                    SettingId::ShowFpsCounter,
                    text("Mostrar FPS", "Show FPS", "Mostrar FPS"),
                    text(
                        "Exibe FPS e intervalo médio entre quadros apresentados",
                        "Shows FPS and average interval between presented frames",
                        "Muestra FPS e intervalo medio entre fotogramas presentados",
                    ),
                    V::Toggle(self.show_fps_counter),
                ));
                if self.speed_limit_supported {
                    let value = match self.speed_limit_percent {
                        0 => text("Sem limite", "Unlimited", "Sin límite"),
                        100 => text("Normal", "Normal", "Normal"),
                        other => format!("{other}%"),
                    };
                    rows.push(row(
                        SettingId::SpeedLimit,
                        text("Limite de velocidade", "Speed limit", "Límite de velocidad"),
                        text(
                            "Velocidade da emulação em relação ao console real",
                            "Emulation speed relative to the real console",
                            "Velocidad de emulación respecto a la consola real",
                        ),
                        V::Choice(value),
                    ));
                }
                rows.push(row(
                    SettingId::SimulateHeadphones,
                    text(
                        "Simular fones conectados",
                        "Simulate connected headphones",
                        "Simular auriculares conectados",
                    ),
                    text(
                        "Informa ao jogo que há fones conectados ao console",
                        "Reports connected headphones to the emulated console",
                        "Informa al juego que hay auriculares conectados a la consola",
                    ),
                    V::Toggle(self.simulate_headphones_plugged),
                ));
                rows.push(row(
                    SettingId::PresentationMode,
                    text(
                        "Modo de apresentação",
                        "Presentation mode",
                        "Modo de presentación",
                    ),
                    text(
                        "Define a sincronização dos quadros no monitor",
                        "Controls frame synchronization to the display",
                        "Controla la sincronización de fotogramas",
                    ),
                    V::Choice(self.presentation_settings.mode.label(language).to_string()),
                ));
                let latency = match self.presentation_settings.max_frame_latency {
                    1 => text("1 quadro", "1 frame", "1 fotograma"),
                    2 => text("2 quadros", "2 frames", "2 fotogramas"),
                    _ => text("3 quadros", "3 frames", "3 fotogramas"),
                };
                rows.push(row(
                    SettingId::PresentationLatency,
                    text(
                        "Latência de apresentação",
                        "Presentation queue",
                        "Cola de presentación",
                    ),
                    text(
                        "Limite de quadros na fila; valores menores podem reduzir o atraso",
                        "Maximum queued frames; lower values may reduce display latency",
                        "Máximo de fotogramas en cola; menos puede reducir la latencia",
                    ),
                    V::Choice(latency.to_string()),
                ));
            }
            SettingsSection::Audio => {
                rows.push(row(
                    SettingId::Volume,
                    text("Volume", "Volume", "Volumen"),
                    text(
                        "Nível de saída do som emulado",
                        "Output level of the emulated sound",
                        "Nivel de salida del sonido emulado",
                    ),
                    V::Choice(format!("{}%", self.audio_volume_percent)),
                ));
                rows.push(row(
                    SettingId::Mute,
                    text("Silenciar", "Mute", "Silenciar"),
                    text(
                        "Desliga o som sem perder o volume escolhido",
                        "Silences the sound and keeps the chosen volume",
                        "Silencia el sonido y conserva el volumen elegido",
                    ),
                    V::Toggle(self.audio_muted),
                ));
            }
            SettingsSection::Controls => {
                let available = self.touch_keyboard_enabled;
                let unavailable = text("Indisponível", "Unavailable", "No disponible");
                let mut controls = vec![
                    row(
                        SettingId::VirtualControls,
                        text(
                            "Controles virtuais",
                            "Virtual controls",
                            "Controles virtuales",
                        ),
                        text(
                            "Mostra os botões na tela durante o jogo",
                            "Show on-screen buttons while playing",
                            "Muestra los botones en pantalla durante el juego",
                        ),
                        if available {
                            V::Toggle(self.virtual_controls_visible())
                        } else {
                            V::Choice(unavailable.clone())
                        },
                    ),
                    row(
                        SettingId::VirtualOpacity,
                        text("Opacidade", "Opacity", "Opacidad"),
                        text(
                            "Intensidade visual dos controles na tela",
                            "Visual intensity of on-screen controls",
                            "Intensidad visual de los controles en pantalla",
                        ),
                        V::Choice(if available {
                            format!("{}%", self.virtual_controls_opacity_percent())
                        } else {
                            unavailable.clone()
                        }),
                    ),
                    row(
                        SettingId::VirtualSize,
                        text("Tamanho", "Size", "Tamaño"),
                        text(
                            "Escala dos botões virtuais",
                            "Virtual button scale",
                            "Escala de los botones virtuales",
                        ),
                        V::Choice(if available {
                            format!("{}%", self.virtual_controls_size_percent())
                        } else {
                            unavailable.clone()
                        }),
                    ),
                    row(
                        SettingId::VirtualLayout,
                        text("Distribuição", "Layout", "Distribución"),
                        text(
                            "Posição dos controles virtuais",
                            "Virtual control placement",
                            "Posición de los controles virtuales",
                        ),
                        V::Choice(if available {
                            self.virtual_controls_preset().label().to_string()
                        } else {
                            unavailable.clone()
                        }),
                    ),
                ];
                if available {
                    rows.extend(controls);
                } else {
                    // Without touch these four rows would all read "Unavailable":
                    // show one explanatory row instead of a wall of disabled ones.
                    let mut note = controls.remove(0);
                    note.label = text(
                        "Controles na tela",
                        "On-screen controls",
                        "Controles en pantalla",
                    )
                    .to_string();
                    note.detail = text(
                        "Usados em dispositivos com tela de toque; no PC use teclado ou controle",
                        "Used on touch devices; on PC use keyboard or gamepad",
                        "Para pantallas táctiles; en PC usa teclado o mando",
                    )
                    .to_string();
                    note.value =
                        V::Choice(text("Só com toque", "Touch only", "Solo táctil").to_string());
                    note.enabled = false;
                    rows.push(note);
                }
                rows.push(row(
                    SettingId::Deadzone,
                    text(
                        "Zona morta do analógico",
                        "Analog dead zone",
                        "Zona muerta del analógico",
                    ),
                    text(
                        "Sensibilidade mínima do controle físico",
                        "Minimum physical controller sensitivity",
                        "Sensibilidad mínima del mando físico",
                    ),
                    V::Choice(format!("{}%", self.gamepad_deadzone_percent())),
                ));
            }
            SettingsSection::Personalization => {
                let prefs = self.ui_preferences;
                rows.push(row(
                    SettingId::Language,
                    text("Idioma", "Language", "Idioma"),
                    text(
                        "Idioma dos menus e avisos do Aceris",
                        "Language used in Aceris menus and messages",
                        "Idioma de los menús y mensajes de Aceris",
                    ),
                    V::Choice(prefs.language.label().to_string()),
                ));
                rows.push(row(
                    SettingId::Theme,
                    text("Tema", "Theme", "Tema"),
                    text(
                        "Paleta de cores do launcher",
                        "Launcher color palette",
                        "Paleta de colores del launcher",
                    ),
                    V::Choice(prefs.theme.label().to_string()),
                ));
                rows.push(row(
                    SettingId::Accent,
                    text("Cor de destaque", "Accent color", "Color de acento"),
                    text(
                        "Anel de seleção, chaves e marcadores",
                        "Selection ring, switches and markers",
                        "Anillo de selección, interruptores y marcadores",
                    ),
                    V::Choice(prefs.accent.label(language).to_string()),
                ));
                rows.push(row(
                    SettingId::Backdrop,
                    text("Plano de fundo", "Background", "Fondo"),
                    text(
                        "Degradê, animações, papel de parede ou nenhum",
                        "Gradient, animations, wallpaper or none",
                        "Degradado, animaciones, fondo de pantalla o ninguno",
                    ),
                    V::Choice(
                        super::console_ui::backdrop_label(prefs.backdrop, language).to_string(),
                    ),
                ));
                rows.push(row(
                    SettingId::WallpaperFolder,
                    text("Papel de parede", "Wallpaper", "Fondo de pantalla"),
                    text(
                        "Pasta com imagens PNG/JPG/WebP ou quadros animados",
                        "Folder with PNG/JPG/WebP images or animated frames",
                        "Carpeta con imágenes PNG/JPG/WebP o fotogramas animados",
                    ),
                    if self.custom_wallpaper_picker_available {
                        V::Action(if self.custom_wallpaper_directory.is_some() {
                            text("Trocar", "Change", "Cambiar")
                        } else {
                            text("Escolher", "Choose", "Elegir")
                        })
                    } else {
                        V::Choice(text("Somente desktop", "Desktop only", "Solo escritorio"))
                    },
                ));
                rows.push(row(
                    SettingId::Dim,
                    text("Escurecer fundo", "Dim background", "Oscurecer fondo"),
                    text(
                        "Melhora a leitura sobre imagens claras",
                        "Improves legibility over bright images",
                        "Mejora la lectura sobre imágenes claras",
                    ),
                    V::Choice(format!("{}%", prefs.dim_percent)),
                ));
                rows.push(row(
                    SettingId::Motion,
                    text("Animações", "Animations", "Animaciones"),
                    text(
                        "Fundos e efeitos em movimento",
                        "Moving backgrounds and effects",
                        "Fondos y efectos en movimiento",
                    ),
                    V::Toggle(prefs.motion_enabled),
                ));
                let mut speed_row = row(
                    SettingId::MotionSpeed,
                    text(
                        "Velocidade do movimento",
                        "Motion speed",
                        "Velocidad del movimiento",
                    ),
                    text(
                        "Rolagem e foco dos cards",
                        "Shelf scrolling and card focus",
                        "Desplazamiento y foco de las tarjetas",
                    ),
                    V::Choice(prefs.motion_speed.label(prefs.language).to_string()),
                );
                speed_row.enabled = prefs.motion_enabled;
                rows.push(speed_row);
                rows.push(row(
                    SettingId::StatusBar,
                    text("Barra de status", "Status bar", "Barra de estado"),
                    text(
                        "Relógio, bateria e tipo de entrada",
                        "Clock, battery and input type",
                        "Reloj, batería y tipo de entrada",
                    ),
                    V::Toggle(prefs.status_bar_visible),
                ));
                rows.push(row(
                    SettingId::Hints,
                    text("Dicas de botões", "Button hints", "Ayudas de botones"),
                    text(
                        "Mostra os botões da parte inferior",
                        "Show the buttons along the bottom",
                        "Muestra los botones de la parte inferior",
                    ),
                    V::Toggle(prefs.hints_visible),
                ));
                rows.push(row(
                    SettingId::Typeface,
                    text("Fonte", "Typeface", "Tipografía"),
                    text(
                        "Fonte dos menus e do launcher",
                        "Font used by the menus and launcher",
                        "Fuente usada en los menús y el launcher",
                    ),
                    V::Choice(prefs.typeface.label().to_string()),
                ));
                let _ = on_off;
            }
        }
        rows
    }

    fn settings_control_last_index(&self) -> usize {
        self.settings_rows().len().saturating_sub(1)
    }

    /// Up/Down: moves through the vertical category list, or through the
    /// options once focus has entered them (Up from the first option returns
    /// to the list).
    fn move_settings_control_vertical(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        if !self.settings_controls_focused {
            self.select_settings_section(self.settings_section.move_by(delta));
            return;
        }
        if delta < 0 {
            if self.settings_control_selected == 0 {
                self.settings_controls_focused = false;
            } else {
                self.settings_control_selected -= 1;
            }
        } else {
            self.settings_control_selected =
                (self.settings_control_selected + 1).min(self.settings_control_last_index());
        }
    }

    /// Right enters the options (or changes the focused one); Left walks back
    /// to the category list.
    fn move_settings_control_horizontal(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        if !self.settings_controls_focused {
            if delta > 0 {
                self.settings_controls_focused = true;
                self.settings_control_selected = 0;
            }
        } else if delta > 0 {
            self.apply_settings_row(self.settings_control_selected);
        } else {
            self.settings_controls_focused = false;
        }
    }

    /// Runs the action of the row at `index` in the active section.
    fn apply_settings_row(&mut self, index: usize) {
        let rows = self.settings_rows();
        let Some(row) = rows.get(index) else {
            return;
        };
        if !row.enabled {
            return;
        }
        match row.id {
            SettingId::AddFolder => self.request_folder_picker(),
            SettingId::Refresh => self.reload(),
            SettingId::Recursive => self.toggle_recursive_from_settings(),
            SettingId::ViewMode => self.toggle_view_mode(),
            SettingId::SortOrder => self.toggle_sort_order(),
            SettingId::RemoveFolder(directory) => {
                self.remove_scan_directory_from_settings(directory)
            }
            SettingId::PerformanceMode => self.toggle_performance_mode_from_settings(),
            SettingId::ShowFpsCounter => self.toggle_show_fps_counter_from_settings(),
            SettingId::PresentationMode => self.cycle_presentation_mode_from_settings(),
            SettingId::PresentationLatency => self.cycle_presentation_latency_from_settings(),
            SettingId::Deadzone => self.cycle_gamepad_deadzone_from_settings(),
            SettingId::SpeedLimit => self.cycle_speed_limit_from_settings(),
            SettingId::Volume => self.cycle_volume_from_settings(),
            SettingId::Mute => self.toggle_mute_from_settings(),
            SettingId::SimulateHeadphones => self.toggle_simulate_headphones_from_settings(),
            SettingId::VirtualControls => self.toggle_virtual_controls_from_settings(),
            SettingId::VirtualOpacity => self.cycle_virtual_controls_opacity_from_settings(),
            SettingId::VirtualSize => self.cycle_virtual_controls_size_from_settings(),
            SettingId::VirtualLayout => self.cycle_virtual_controls_preset_from_settings(),
            SettingId::Language => self.cycle_ui_language(),
            SettingId::Theme => self.cycle_ui_theme(),
            SettingId::Accent => self.cycle_ui_accent(),
            SettingId::Backdrop => self.cycle_ui_backdrop(),
            SettingId::WallpaperFolder => self.request_custom_wallpaper_picker(),
            SettingId::Dim => self.cycle_ui_dim(),
            SettingId::Motion => self.toggle_ui_motion(),
            SettingId::MotionSpeed => self.cycle_ui_motion_speed(),
            SettingId::StatusBar => self.toggle_ui_status_bar(),
            SettingId::Hints => self.toggle_ui_hints(),
            SettingId::Typeface => self.cycle_ui_typeface(),
        }
        // Removing a folder shortens the list.
        let last = self.settings_control_last_index();
        self.settings_control_selected = self.settings_control_selected.min(last);
    }

    /// Activates the focused Settings category or its currently focused option.
    pub fn activate_settings_selection(&mut self, width: u32, height: u32) -> ClickResult {
        if self.folder_browser.is_some() {
            self.folder_browser_move(false, 1, width, height);
            return ClickResult::Ignored;
        }
        if self.page != LibraryPage::Settings {
            return ClickResult::Ignored;
        }
        if !self.settings_controls_focused {
            self.settings_controls_focused = true;
            self.settings_control_selected = 0;
            return ClickResult::Ignored;
        }
        self.apply_settings_row(self.settings_control_selected);
        ClickResult::Ignored
    }

    /// Changes the library section and resets its independent selection.
    pub fn select_page(&mut self, page: LibraryPage) {
        if self.page != page {
            if self.scan_path_input_focused {
                self.cancel_text_entry();
            }
            self.page = page;
            self.page_entered.set(Some(Instant::now()));
            self.section_entered.set(Some(Instant::now()));
            self.selected = 0;
            self.first_visible = 0;
            if page == LibraryPage::Settings {
                self.settings_controls_focused = false;
                self.settings_control_selected = 0;
            }
            self.home_focus = HomeFocus::Games;
            self.home_action_selected = 0;
            self.home_navigation_selected = 0;
            self.status = None;
        }
    }

    fn is_console_collection_page(&self) -> bool {
        matches!(
            self.page,
            LibraryPage::Games
                | LibraryPage::Favorites
                | LibraryPage::Recent
                | LibraryPage::Homebrew
        )
    }

    fn console_navigation_slot_for_page(page: LibraryPage) -> usize {
        match page {
            LibraryPage::Home => 0,
            LibraryPage::Games | LibraryPage::Recent | LibraryPage::Homebrew => 1,
            LibraryPage::Favorites => 3,
            LibraryPage::Settings => 4,
        }
    }

    fn move_console_collection_vertical(&mut self, delta: i32, logical_height: f32) {
        if delta == 0 {
            return;
        }
        let direction = delta.signum();
        match self.home_focus {
            HomeFocus::Navigation => {
                self.home_navigation_selected = (self.home_navigation_selected as i64
                    + i64::from(direction))
                .clamp(0, ui::home::SIDEBAR_ITEM_COUNT as i64 - 1)
                    as usize;
            }
            HomeFocus::Actions if direction < 0 => self.home_focus = HomeFocus::Games,
            HomeFocus::Actions => {}
            HomeFocus::Games => {
                let count = self.visible_entry_count();
                if count == 0 {
                    if direction < 0 {
                        self.home_focus = HomeFocus::Navigation;
                        self.home_navigation_selected =
                            Self::console_navigation_slot_for_page(self.page);
                    }
                    return;
                }
                if self.view_mode == LibraryViewMode::Grid {
                    let columns = ui::library::GRID_COLUMNS;
                    let rows = landscape_grid_visible_rows(logical_height);
                    let visible_items = rows * columns;
                    let first_visible = self.console_collection_first_visible(visible_items);
                    if direction < 0 && first_visible == 0 && self.selected < columns {
                        self.home_focus = HomeFocus::Navigation;
                        self.home_navigation_selected =
                            Self::console_navigation_slot_for_page(self.page);
                    } else if direction > 0 && self.selected + columns >= count {
                        self.home_focus = HomeFocus::Actions;
                        self.home_action_selected = 0;
                    } else {
                        self.move_grid_selection(direction * columns as i32, visible_items);
                    }
                } else {
                    let visible_rows = ((logical_height - 174.0) / 54.0).floor().max(1.0) as usize;
                    if direction < 0 && self.first_visible == 0 && self.selected == 0 {
                        self.home_focus = HomeFocus::Navigation;
                        self.home_navigation_selected =
                            Self::console_navigation_slot_for_page(self.page);
                    } else if direction > 0 && self.selected + 1 >= count {
                        self.home_focus = HomeFocus::Actions;
                        self.home_action_selected = 0;
                    } else {
                        self.move_selection_with_visible(direction, visible_rows);
                    }
                }
            }
        }
        self.status = None;
    }

    fn move_console_collection_horizontal(&mut self, delta: i32, logical_height: f32) {
        if delta == 0 {
            return;
        }
        let direction = delta.signum();
        match self.home_focus {
            HomeFocus::Navigation => {
                if direction > 0 {
                    self.home_focus = HomeFocus::Games;
                }
            }
            HomeFocus::Actions => {
                self.home_action_selected =
                    (self.home_action_selected as i64 + i64::from(direction)).clamp(0, 3) as usize;
            }
            HomeFocus::Games => {
                if direction < 0 && self.selected == 0 {
                    self.home_focus = HomeFocus::Navigation;
                    self.home_navigation_selected =
                        Self::console_navigation_slot_for_page(self.page);
                } else if self.view_mode == LibraryViewMode::Grid {
                    let rows = landscape_grid_visible_rows(logical_height);
                    self.move_grid_selection(direction, rows * ui::library::GRID_COLUMNS);
                }
            }
        }
        self.status = None;
    }

    fn entry_matches_search(&self, entry: &Entry) -> bool {
        let query = fold_search_text(&self.search_query);
        query.is_empty()
            || fold_search_text(&entry.title).contains(&query)
            || fold_search_text(&entry.path.to_string_lossy()).contains(&query)
    }

    fn entry_matches_page(&self, entry: &Entry) -> bool {
        let is_homebrew = entry
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("3dsx"));
        match self.page {
            LibraryPage::Home => false,
            LibraryPage::Games => !is_homebrew,
            LibraryPage::Favorites => self.is_favorite(entry),
            LibraryPage::Recent => self
                .recent
                .iter()
                .any(|id| library_path_id(&entry.path).as_deref() == Some(id.as_str())),
            LibraryPage::Homebrew => is_homebrew,
            LibraryPage::Settings => false,
        }
    }

    fn filtered_entries(&self) -> Vec<&Entry> {
        if self.page == LibraryPage::Recent {
            let entries: Vec<&Entry> = self
                .recent
                .iter()
                .filter_map(|id| {
                    self.entries
                        .iter()
                        .find(|entry| library_path_id(&entry.path).as_deref() == Some(id.as_str()))
                })
                .filter(|entry| {
                    self.entry_matches_search(entry) && self.format_filter.matches_path(&entry.path)
                })
                .collect();
            return entries;
        }
        let mut entries: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|entry| {
                self.entry_matches_page(entry)
                    && self.entry_matches_search(entry)
                    && self.format_filter.matches_path(&entry.path)
            })
            .collect();
        if self.sort_descending {
            entries.reverse();
        }
        entries
    }

    /// Shows a message (for example a load error) above the footer.
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    /// Current user-visible library status or loading diagnostic, if any.
    pub fn status_message(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// Moves the selection by `delta` rows, clamped to the list.
    pub fn move_selection(&mut self, delta: i32) {
        let count = self.visible_entry_count();
        if count == 0 {
            return;
        }
        let last = count as i64 - 1;
        self.selected = (self.selected as i64 + i64::from(delta)).clamp(0, last) as usize;
        self.status = None;
        if self.selected < self.first_visible {
            self.first_visible = self.selected;
        } else if self.selected >= self.first_visible + VISIBLE_ROWS {
            self.first_visible = self.selected + 1 - VISIBLE_ROWS;
        }
    }

    /// Handles a click or tap at canvas coordinates.
    pub fn click(&mut self, x: i32, y: i32) -> ClickResult {
        if x < MARGIN - 8 || x >= WIDTH as i32 - MARGIN + 8 || y < LIST_TOP {
            return ClickResult::Ignored;
        }
        let row = ((y - LIST_TOP) / ROW_HEIGHT) as usize;
        let index = self.first_visible + row;
        if row >= VISIBLE_ROWS || index >= self.entries.len() {
            return ClickResult::Ignored;
        }
        if index == self.selected {
            ClickResult::Activated
        } else {
            self.move_selection(index as i32 - self.selected as i32);
            ClickResult::Selected
        }
    }

    /// Current launcher page.
    pub fn page(&self) -> LibraryPage {
        self.page
    }

    /// Re-scans every configured game folder without restarting the application.
    pub fn reload(&mut self) {
        let result = Self::scan_library_config(&self.scan_config);
        self.apply_scan_result(result);
    }

    /// Moves selection using the number of rows actually visible on this surface.
    pub fn move_selection_responsive(&mut self, delta: i32, width: u32, height: u32) {
        let Some((portrait, _scale, _, logical_height)) = responsive_metrics(width, height) else {
            return;
        };
        if self.page == LibraryPage::Home {
            self.move_home_focus_vertical(delta, portrait);
            return;
        }
        if self.folder_browser.is_some() {
            self.folder_browser_move(true, delta, width, height);
            return;
        }
        if self.page == LibraryPage::Settings {
            self.move_settings_control_vertical(delta);
            return;
        }
        if self.is_console_collection_page() && !portrait {
            self.move_console_collection_vertical(delta, logical_height);
            return;
        }
        if portrait {
            let visible = ((logical_height - 350.0).max(58.0) / 58.0).floor().max(1.0) as usize;
            self.move_selection_with_visible(delta, visible);
        } else if self.view_mode == LibraryViewMode::List {
            let visible_rows = ((logical_height - 174.0) / 54.0).floor().max(1.0) as usize;
            self.move_selection_with_visible(delta, visible_rows);
        } else {
            let visible_rows = landscape_grid_visible_rows(logical_height);
            let visible_items = visible_rows * ui::library::GRID_COLUMNS;
            let delta = if delta.abs() == 1 {
                delta * ui::library::GRID_COLUMNS as i32
            } else {
                delta
            };
            self.move_grid_selection(delta, visible_items);
        }
    }

    fn move_home_focus_vertical(&mut self, delta: i32, portrait: bool) {
        if delta == 0 {
            return;
        }
        let direction = delta.signum();
        if !portrait {
            match self.home_focus {
                HomeFocus::Navigation => {
                    self.home_navigation_selected = (self.home_navigation_selected as i64
                        + i64::from(direction))
                    .clamp(0, ui::home::SIDEBAR_ITEM_COUNT as i64 - 1)
                        as usize;
                }
                HomeFocus::Games if direction < 0 => {
                    self.home_focus = HomeFocus::Navigation;
                    self.home_navigation_selected = 0;
                }
                HomeFocus::Games if direction > 0 => {
                    self.home_focus = HomeFocus::Actions;
                    self.home_action_selected = 0;
                }
                HomeFocus::Actions if direction < 0 => {
                    self.home_focus = HomeFocus::Games;
                }
                HomeFocus::Actions => {}
                HomeFocus::Games => {}
            }
            self.status = None;
            return;
        }

        let next = match (self.home_focus, direction) {
            (HomeFocus::Actions, 1) => HomeFocus::Games,
            (HomeFocus::Games, -1) => HomeFocus::Actions,
            (HomeFocus::Games, 1) => HomeFocus::Navigation,
            (HomeFocus::Navigation, -1) => HomeFocus::Games,
            _ => self.home_focus,
        };
        if next != self.home_focus {
            self.home_focus = next;
            self.status = None;
        }
    }

    /// Activates the item currently focused on the Home screen.
    ///
    /// Game tiles return Activated so the host can launch the selected entry.
    /// Other actions are handled here and return Ignored.
    pub fn activate_home_selection(&mut self, width: u32, height: u32) -> ClickResult {
        let Some((portrait, _, _, _)) = responsive_metrics(width, height) else {
            return ClickResult::Ignored;
        };
        if self.page != LibraryPage::Home {
            return ClickResult::Ignored;
        }

        match self.home_focus {
            HomeFocus::Games => ClickResult::Activated,
            HomeFocus::Actions if portrait => {
                if self.home_entries().is_empty() {
                    self.request_folder_picker();
                    ClickResult::Ignored
                } else {
                    ClickResult::Activated
                }
            }
            HomeFocus::Actions => match self.home_action_selected {
                0 if self.selected_entry().is_some() => ClickResult::Activated,
                0 => {
                    self.request_folder_picker();
                    ClickResult::Ignored
                }
                1 => {
                    self.toggle_selected_favorite();
                    ClickResult::Ignored
                }
                2 => {
                    self.select_page(LibraryPage::Settings);
                    ClickResult::Ignored
                }
                3 => {
                    self.select_page(LibraryPage::Games);
                    self.toggle_view_mode();
                    ClickResult::Ignored
                }
                _ => ClickResult::Ignored,
            },
            HomeFocus::Navigation if portrait => match self.home_navigation_selected {
                0 => {
                    self.select_page(LibraryPage::Recent);
                    ClickResult::Ignored
                }
                1 => {
                    self.select_page(LibraryPage::Favorites);
                    ClickResult::Ignored
                }
                2 => {
                    self.request_folder_picker();
                    ClickResult::Ignored
                }
                3 => {
                    self.reload();
                    ClickResult::Ignored
                }
                _ => ClickResult::Ignored,
            },
            HomeFocus::Navigation => {
                match self.home_navigation_selected {
                    0 => self.select_page(LibraryPage::Home),
                    1 => self.select_page(LibraryPage::Games),
                    2 => self.request_folder_picker(),
                    3 => self.select_page(LibraryPage::Favorites),
                    4 => self.select_page(LibraryPage::Settings),
                    _ => {}
                }
                ClickResult::Ignored
            }
        }
    }

    /// Activates one of the Home shortcuts shown in the keyboard hint strip.
    ///
    /// Returns None when the character is not a Home shortcut or when text
    /// entry has focus, allowing the desktop host to pass it to the search
    /// field instead.
    pub fn activate_home_keyboard_shortcut(
        &mut self,
        character: char,
        width: u32,
        height: u32,
    ) -> Option<ClickResult> {
        if self.page != LibraryPage::Home || self.search_focused {
            return None;
        }
        let shortcuts = [
            super::console_ui::HintAction::Confirm,
            super::console_ui::HintAction::Favorite,
            super::console_ui::HintAction::Options,
            super::console_ui::HintAction::View,
        ];
        let selected = shortcuts.iter().position(|action| {
            action
                .keyboard_char()
                .is_some_and(|shortcut| shortcut.eq_ignore_ascii_case(&character))
        })?;
        self.home_focus = HomeFocus::Actions;
        self.home_action_selected = selected;
        Some(self.activate_home_selection(width, height))
    }

    /// L/R: previous or next section of the current page.
    fn step_section(&mut self, delta: i32) {
        match self.page {
            LibraryPage::Settings => {
                self.select_settings_section(self.settings_section.move_by(delta));
            }
            LibraryPage::Games | LibraryPage::Recent | LibraryPage::Homebrew => {
                const TABS: [LibraryPage; 3] = [
                    LibraryPage::Games,
                    LibraryPage::Recent,
                    LibraryPage::Homebrew,
                ];
                let current = TABS.iter().position(|page| *page == self.page).unwrap_or(0);
                let next = (current as i32 + delta.signum()).clamp(0, 2) as usize;
                self.select_page(TABS[next]);
                self.home_focus = HomeFocus::Games;
            }
            LibraryPage::Home | LibraryPage::Favorites => {}
        }
    }

    /// Applies one batch of launcher navigation bits (see `launcher_nav`).
    ///
    /// Both frontends call this with the same mask semantics, so a gamepad
    /// behaves identically on desktop and Android.
    pub fn apply_navigation(
        &mut self,
        mask: u8,
        width: u32,
        height: u32,
    ) -> crate::launcher_nav::NavigationOutcome {
        use crate::launcher_nav::{
            NAV_CANCEL, NAV_CONFIRM, NAV_DOWN, NAV_LEFT, NAV_RIGHT, NAV_SECTION_NEXT,
            NAV_SECTION_PREV, NAV_UP, NavigationOutcome,
        };
        if mask == 0 {
            return NavigationOutcome::Handled;
        }
        self.set_input_method(super::console_ui::InputMethod::Gamepad);
        if mask & NAV_UP != 0 {
            self.move_selection_responsive(-1, width, height);
        }
        if mask & NAV_DOWN != 0 {
            self.move_selection_responsive(1, width, height);
        }
        if mask & NAV_LEFT != 0 {
            self.move_selection_horizontal_responsive(-1, width, height);
        }
        if mask & NAV_RIGHT != 0 {
            self.move_selection_horizontal_responsive(1, width, height);
        }
        let section_step =
            i32::from(mask & NAV_SECTION_NEXT != 0) - i32::from(mask & NAV_SECTION_PREV != 0);
        if section_step != 0 && self.folder_browser.is_none() {
            self.step_section(section_step);
        }
        if self.folder_browser.is_some() {
            if section_step > 0 {
                if let Some(browser) = self.folder_browser.as_ref() {
                    let outcome = browser.use_current();
                    self.finish_folder_browser(outcome);
                }
            } else if mask & NAV_CANCEL != 0 {
                self.cancel_folder_browser();
            } else if mask & NAV_CONFIRM != 0 {
                self.folder_browser_move(false, 1, width, height);
            }
            return NavigationOutcome::Handled;
        }
        if mask & NAV_CANCEL != 0 {
            if self.page == LibraryPage::Settings && self.return_settings_focus_to_tabs() {
                // Keep the library open and return focus to the category row.
            } else if self.page != LibraryPage::Home {
                self.select_page(LibraryPage::Home);
            }
        }
        if mask & NAV_CONFIRM != 0 {
            let activated = match self.page {
                LibraryPage::Home => {
                    self.activate_home_selection(width, height) == ClickResult::Activated
                }
                LibraryPage::Settings => {
                    self.activate_settings_selection(width, height);
                    false
                }
                LibraryPage::Games
                | LibraryPage::Favorites
                | LibraryPage::Recent
                | LibraryPage::Homebrew => {
                    self.activate_console_collection_selection() == ClickResult::Activated
                }
            };
            if activated && self.selected_entry().is_some() {
                return NavigationOutcome::Launch;
            }
        }
        NavigationOutcome::Handled
    }

    /// Live finger-follow for the Home shelf: positive values move the shelf
    /// toward later cards. Call with 0.0 (or `end_shelf_drag`) when released.
    pub fn set_shelf_drag(&self, cards: f32) {
        self.shelf_drag_cards.set(if cards.is_finite() {
            cards.clamp(-8.0, 8.0)
        } else {
            0.0
        });
    }

    /// Releases a drag, folding the dragged distance into the animated
    /// position so the shelf glides from where the finger left it.
    pub fn end_shelf_drag(&self) {
        let drag = self.shelf_drag_cards.replace(0.0);
        let mut animation = self.shelf_animation.get();
        animation.position += drag;
        self.shelf_animation.set(animation);
    }

    /// Progress 0..1 of an entrance that started at `started` (1 when settled
    /// or when motion is reduced).
    fn entrance_progress(&self, started: Option<Instant>, seconds: f32) -> f32 {
        match started {
            Some(at) if self.ui_preferences.motion_enabled => {
                let speed = self.ui_preferences.motion_speed.rate_scale();
                (at.elapsed().as_secs_f32() * speed / seconds).clamp(0.0, 1.0)
            }
            _ => 1.0,
        }
    }

    fn page_entrance(&self) -> f32 {
        self.entrance_progress(self.page_entered.get(), 0.26)
    }

    fn section_entrance(&self) -> f32 {
        self.entrance_progress(self.section_entered.get(), 0.42)
    }

    /// True while the shelf is still travelling toward its target.
    pub fn is_animating(&self) -> bool {
        if self.page_entrance() < 1.0 || self.section_entrance() < 1.0 {
            return true;
        }
        let animation = self.shelf_animation.get();
        let entries = self.home_entries().len();
        let target = self.home_first_visible_for_count(entries, ui::home::VISIBLE_GAME_CARDS);
        self.shelf_drag_cards.get() != 0.0
            || (animation.position - target as f32).abs() > 0.005
            || (animation.focus - self.selected as f32).abs() > 0.005
    }

    /// Advances the shelf animation toward the given targets and returns the
    /// camera position (including any live drag) and the focus position.
    fn step_shelf_animation(&self, target_position: f32, target_focus: f32) -> (f32, f32) {
        let mut animation = self.shelf_animation.get();
        let now = Instant::now();
        let dt = animation.last_update.map(|last| {
            now.duration_since(last)
                .as_secs_f32()
                .min(SHELF_MAX_FRAME_DT)
        });
        animation.last_update = Some(now);
        let snap = match dt {
            None => true,
            Some(_) if !self.ui_preferences.motion_enabled => true,
            Some(_) => {
                (animation.position - target_position).abs() > 8.0
                    || (animation.focus - target_focus).abs() > 8.0
            }
        };
        if snap {
            animation.position = target_position;
            animation.focus = target_focus;
        } else if let Some(dt) = dt {
            let speed = self.ui_preferences.motion_speed.rate_scale();
            let camera = 1.0 - (-dt * SHELF_CAMERA_RATE * speed).exp();
            let focus = 1.0 - (-dt * SHELF_FOCUS_RATE * speed).exp();
            animation.position += (target_position - animation.position) * camera;
            animation.focus += (target_focus - animation.focus) * focus;
            if (animation.position - target_position).abs() < 0.005 {
                animation.position = target_position;
            }
            if (animation.focus - target_focus).abs() < 0.005 {
                animation.focus = target_focus;
            }
        }
        self.shelf_animation.set(animation);
        (
            animation.position + self.shelf_drag_cards.get(),
            animation.focus,
        )
    }

    fn home_first_visible(&self, visible_cards: usize) -> usize {
        self.home_first_visible_for_count(self.home_entries().len(), visible_cards)
    }

    fn home_first_visible_for_count(&self, count: usize, visible_cards: usize) -> usize {
        if count <= visible_cards {
            return 0;
        }
        let visible_cards = visible_cards.max(1);
        let mut first_visible = self.first_visible.min(count - visible_cards);
        if self.selected < first_visible {
            first_visible = self.selected;
        } else if self.selected >= first_visible + visible_cards {
            first_visible = self.selected + 1 - visible_cards;
        }
        first_visible.min(count - visible_cards)
    }

    fn move_home_selection(&mut self, delta: i32, visible_cards: usize) {
        let count = self.home_entries().len();
        if count == 0 {
            return;
        }

        let visible_cards = visible_cards.max(1);
        self.selected =
            (self.selected as i64 + i64::from(delta.signum())).clamp(0, count as i64 - 1) as usize;
        if self.selected < self.first_visible {
            self.first_visible = self.selected;
        } else if self.selected >= self.first_visible + visible_cards {
            self.first_visible = self.selected + 1 - visible_cards;
        }
        self.first_visible = self.first_visible.min(count.saturating_sub(visible_cards));
        self.status = None;
    }

    fn move_grid_selection(&mut self, delta: i32, visible_items: usize) {
        let count = self.visible_entry_count();
        if count == 0 {
            return;
        }
        self.selected =
            (self.selected as i64 + i64::from(delta)).clamp(0, count as i64 - 1) as usize;
        self.status = None;
        let columns = ui::library::GRID_COLUMNS;
        let visible_items = visible_items.max(columns);
        if self.selected < self.first_visible {
            self.first_visible = (self.selected / columns) * columns;
        } else if self.selected >= self.first_visible + visible_items {
            let needed = self.selected + 1 - visible_items;
            self.first_visible = needed.div_ceil(columns) * columns;
        }
    }

    fn move_selection_with_visible(&mut self, delta: i32, visible_rows: usize) {
        let count = self.visible_entry_count();
        if count == 0 {
            return;
        }
        let last = count as i64 - 1;
        self.selected = (self.selected as i64 + i64::from(delta)).clamp(0, last) as usize;
        self.status = None;
        let visible_rows = visible_rows.max(1);
        if self.selected < self.first_visible {
            self.first_visible = self.selected;
        } else if self.selected >= self.first_visible + visible_rows {
            self.first_visible = self.selected + 1 - visible_rows;
        }
    }

    /// Moves one card horizontally in the landscape collection grid.
    pub fn move_selection_horizontal_responsive(&mut self, delta: i32, width: u32, height: u32) {
        let Some((portrait, _, _, logical_height)) = responsive_metrics(width, height) else {
            return;
        };
        if self.folder_browser.is_some() {
            self.folder_browser_move(false, delta, width, height);
            return;
        }
        if self.page == LibraryPage::Settings {
            self.move_settings_control_horizontal(delta);
            return;
        }
        if self.is_console_collection_page() && !portrait {
            self.move_console_collection_horizontal(delta, logical_height);
            return;
        }
        if self.page == LibraryPage::Home {
            match self.home_focus {
                HomeFocus::Games => self.move_home_selection(
                    delta,
                    if portrait {
                        3
                    } else {
                        ui::home::VISIBLE_GAME_CARDS
                    },
                ),
                HomeFocus::Actions => {
                    let count = if portrait { 1 } else { 4 };
                    self.home_action_selected = (self.home_action_selected as i64
                        + i64::from(delta.signum()))
                    .clamp(0, count - 1) as usize;
                }
                HomeFocus::Navigation => {
                    if !portrait && delta > 0 {
                        self.home_focus = HomeFocus::Games;
                    } else if portrait {
                        self.home_navigation_selected =
                            (self.home_navigation_selected as i64 + i64::from(delta.signum()))
                                .clamp(0, 3) as usize;
                    }
                }
            }
            return;
        }
        if portrait {
            let visible = ((logical_height - 350.0).max(58.0) / 58.0).floor().max(1.0) as usize;
            self.move_selection_with_visible(delta, visible);
        } else if self.view_mode == LibraryViewMode::Grid {
            let visible_rows = landscape_grid_visible_rows(logical_height);
            self.move_grid_selection(delta, visible_rows * ui::library::GRID_COLUMNS);
        }
    }

    fn click_console_collection(
        &mut self,
        x: f32,
        y: f32,
        width: u32,
        height: u32,
        logical_height: f32,
    ) -> ClickResult {
        if x < ui::home::SIDEBAR_WIDTH {
            if let Some(slot) = super::console_ui::geometry::rail_item_at(y, logical_height)
                .filter(|slot| *slot < ui::home::SIDEBAR_ITEM_COUNT)
            {
                match slot {
                    0 => self.select_page(LibraryPage::Home),
                    1 => self.select_page(LibraryPage::Games),
                    2 => self.request_folder_picker(),
                    3 => self.select_page(LibraryPage::Favorites),
                    4 => self.select_page(LibraryPage::Settings),
                    _ => {}
                }
                self.home_focus = HomeFocus::Navigation;
                self.home_navigation_selected = slot;
            }
            return ClickResult::Ignored;
        }

        let command_top = ui::home::command_bar_top(logical_height);
        let hints = self.collection_hints();
        let hint = if self.ui_preferences.hints_visible {
            super::console_ui::hint_at(&hints, self.input_method, logical_height, x, y)
        } else {
            None
        };
        if hint.is_some() || y >= command_top {
            if let Some(action) = hint {
                self.home_focus = HomeFocus::Actions;
                self.home_action_selected = action;
                match action {
                    0 if self.selected_entry().is_some() => return ClickResult::Activated,
                    0 => self.request_folder_picker(),
                    1 => {
                        self.toggle_selected_favorite();
                    }
                    2 => self.select_page(LibraryPage::Settings),
                    3 => self.toggle_view_mode(),
                    _ => {}
                }
            }
            return ClickResult::Ignored;
        }

        if (78.0..116.0).contains(&y) {
            if (96.0..182.0).contains(&x) {
                self.select_page(LibraryPage::Games);
                self.home_focus = HomeFocus::Games;
            } else if (188.0..288.0).contains(&x) {
                self.select_page(LibraryPage::Recent);
                self.home_focus = HomeFocus::Games;
            } else if (296.0..408.0).contains(&x) {
                self.select_page(LibraryPage::Homebrew);
                self.home_focus = HomeFocus::Games;
            } else if (420.0..620.0).contains(&x) {
                self.focus_search();
            } else if (620.0..650.0).contains(&x) {
                self.clear_search();
                self.focus_search();
            } else if (654.0..766.0).contains(&x) {
                self.cycle_format_filter();
            } else if (768.0..866.0).contains(&x) {
                self.toggle_view_mode();
            } else if (870.0..980.0).contains(&x) {
                self.toggle_sort_order();
            }
            return ClickResult::Ignored;
        }

        if logical_height >= 520.0
            && (ui::library::DETAILS_HINT_HIT_LEFT..ui::library::DETAILS_HINT_HIT_RIGHT)
                .contains(&x)
        {
            let play_top = ui::library::DETAILS_PLAY_HINT_TOP - ui::library::DETAILS_HINT_HIT_INSET;
            let favorite_top =
                ui::library::DETAILS_FAVORITE_HINT_TOP - ui::library::DETAILS_HINT_HIT_INSET;
            if (play_top..play_top + ui::library::DETAILS_HINT_HIT_HEIGHT).contains(&y) {
                return if self.selected_entry().is_some() {
                    ClickResult::Activated
                } else {
                    ClickResult::Ignored
                };
            }
            if (favorite_top..favorite_top + ui::library::DETAILS_HINT_HIT_HEIGHT).contains(&y) {
                if self.selected_entry().is_some() {
                    self.toggle_selected_favorite();
                }
                return ClickResult::Ignored;
            }
        }

        let entries = self.filtered_entries();
        if self.view_mode == LibraryViewMode::Grid {
            let column = ((x - ui::library::GRID_ORIGIN_X) / ui::library::GRID_STEP_X)
                .floor()
                .max(0.0) as usize;
            let row = ((y - ui::library::GRID_TOP) / ui::library::GRID_STEP_Y)
                .floor()
                .max(0.0) as usize;
            if column < ui::library::GRID_COLUMNS
                && x < ui::library::GRID_ORIGIN_X
                    + column as f32 * ui::library::GRID_STEP_X
                    + ui::library::GRID_CARD_WIDTH
                && y >= ui::library::GRID_TOP
                && y < ui::library::GRID_TOP
                    + row as f32 * ui::library::GRID_STEP_Y
                    + ui::library::GRID_CARD_HEIGHT
                && y < command_top
            {
                let visible_rows = ((command_top - ui::library::GRID_TOP + ui::library::GRID_GAP_Y)
                    / ui::library::GRID_STEP_Y)
                    .floor()
                    .max(1.0) as usize;
                let first_visible =
                    self.console_collection_first_visible(visible_rows * ui::library::GRID_COLUMNS);
                let index = first_visible + row * ui::library::GRID_COLUMNS + column;
                if index < entries.len() {
                    self.home_focus = HomeFocus::Games;
                    if index == self.selected {
                        return ClickResult::Activated;
                    }
                    self.selected = index;
                    self.status = None;
                    return ClickResult::Selected;
                }
            }
        } else if (96.0..646.0).contains(&x) && y >= ui::library::GRID_TOP && y < command_top {
            let row = ((y - ui::library::GRID_TOP) / 54.0).floor().max(0.0) as usize;
            let index = self.first_visible + row;
            if index < entries.len() {
                self.home_focus = HomeFocus::Games;
                if index == self.selected {
                    return ClickResult::Activated;
                }
                self.selected = index;
                self.status = None;
                return ClickResult::Selected;
            }
        }
        let _ = (width, height);
        ClickResult::Ignored
    }

    /// Handles the rail, shelf and command strip of the console-style Home.
    fn click_console_home(
        &mut self,
        x: f32,
        y: f32,
        width: u32,
        height: u32,
        logical_height: f32,
    ) -> ClickResult {
        use super::console_ui::geometry;

        // The rail shares its geometry with the renderer. Slot 2 is Import;
        // the final power glyph is intentionally decorative until a host
        // shutdown/restart action exists.
        if x < geometry::RAIL_WIDTH {
            let Some(slot) = geometry::rail_item_at(y, logical_height) else {
                return ClickResult::Ignored;
            };
            if slot >= geometry::RAIL_ITEMS {
                return ClickResult::Ignored;
            }
            self.home_focus = HomeFocus::Navigation;
            self.home_navigation_selected = slot;
            return self.activate_home_selection(width, height);
        }

        let input = self.input_method;
        let hints = self.home_hint_set();
        if let Some(index) = super::console_ui::hint_at(&hints, input, logical_height, x, y) {
            self.home_focus = HomeFocus::Actions;
            self.home_action_selected = index;
            return self.activate_home_selection(width, height);
        }

        if let Some(slot) = geometry::shelf_slot_at(x, y, logical_height) {
            let entries = self.home_entries();
            if entries.is_empty() {
                self.request_folder_picker();
                return ClickResult::Ignored;
            }
            let index = self.home_first_visible(geometry::VISIBLE_CARDS) + slot;
            if index >= entries.len() {
                return ClickResult::Ignored;
            }
            self.home_focus = HomeFocus::Games;
            if index == self.selected {
                return ClickResult::Activated;
            }
            self.selected = index;
            self.status = None;
            return ClickResult::Selected;
        }

        // The title/header area is also a direct launch target.
        let shelf_top = geometry::card_rect(0, logical_height).1;
        if y < shelf_top && self.selected_entry().is_some() {
            self.home_focus = HomeFocus::Games;
            return ClickResult::Activated;
        }
        ClickResult::Ignored
    }

    /// Handles navigation, refresh and game selection in the responsive launcher.
    /// Coordinates are supplied in physical surface pixels.
    /// Touch-specific hit testing with larger targets on compact surfaces.
    ///
    /// Mouse and stylus input keep the exact desktop hit boxes; Android touch
    /// can use the padded regions without changing visual layout or focus.
    pub fn click_responsive_touch(
        &mut self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> ClickResult {
        let Some((portrait, scale, _, logical_height)) = responsive_metrics(width, height) else {
            return ClickResult::Ignored;
        };
        let (logical_x, logical_y) = (x as f32 / scale, y as f32 / scale);
        if self.folder_browser.is_some() {
            return self.click_folder_browser(logical_x, logical_y, width, height);
        }
        let mut target = None;

        if portrait {
            // Give the portrait navigation tabs a minimum 60-unit
            // vertical touch area while retaining their existing visual bounds.
            if (90.0..160.0).contains(&logical_y) && (0.0..400.0).contains(&logical_x) {
                let center_x = if logical_x < 99.0 {
                    54.0
                } else if logical_x < 193.0 {
                    147.0
                } else if logical_x < 300.0 {
                    245.0
                } else {
                    346.0
                };
                target = Some((center_x, 125.0));
            } else if self.page == LibraryPage::Settings && (222.0..286.0).contains(&logical_y) {
                // Five equal 80-unit zones, mapped to the section centres the
                // shared handler distinguishes.
                let center_x = if logical_x < 80.0 {
                    55.0
                } else if logical_x < 160.0 {
                    151.0
                } else if logical_x < 240.0 {
                    247.0
                } else if logical_x < 320.0 {
                    344.0
                } else {
                    440.0
                };
                target = Some((center_x, 254.0));
            }
        } else if self.page == LibraryPage::Home {
            use super::console_ui::geometry;
            if logical_x < geometry::RAIL_WIDTH + 12.0 {
                if let Some(slot) = (0..=geometry::RAIL_ITEMS).find(|slot| {
                    let center = geometry::rail_item_center_y(*slot, logical_height);
                    (center - 31.0..center + 31.0).contains(&logical_y)
                }) {
                    target = Some((
                        geometry::RAIL_CENTER_X,
                        geometry::rail_item_center_y(slot, logical_height),
                    ));
                }
            }
        } else if matches!(
            self.page,
            LibraryPage::Games
                | LibraryPage::Favorites
                | LibraryPage::Recent
                | LibraryPage::Homebrew
        ) {
            use super::console_ui::geometry;
            if logical_x < geometry::RAIL_WIDTH + 12.0 {
                if let Some(slot) = (0..=geometry::RAIL_ITEMS).find(|slot| {
                    let center = geometry::rail_item_center_y(*slot, logical_height);
                    (center - 31.0..center + 31.0).contains(&logical_y)
                }) {
                    target = Some((
                        geometry::RAIL_CENTER_X,
                        geometry::rail_item_center_y(slot, logical_height),
                    ));
                }
            }
            if target.is_none() && (66.0..128.0).contains(&logical_y) {
                let toolbar_targets = [
                    (90.0, 188.0, 139.0),
                    (182.0, 294.0, 238.0),
                    (288.0, 416.0, 352.0),
                    (412.0, 616.0, 520.0),
                    (612.0, 652.0, 635.0),
                    (646.0, 774.0, 710.0),
                    (760.0, 874.0, 817.0),
                    (862.0, 990.0, 925.0),
                ];
                target = toolbar_targets
                    .iter()
                    .filter(|(left, right, _)| (*left..*right).contains(&logical_x))
                    .min_by(|a, b| (logical_x - a.2).abs().total_cmp(&(logical_x - b.2).abs()))
                    .map(|(_, _, center_x)| (*center_x, 97.0));
            }
        } else if self.page == LibraryPage::Settings {
            use super::console_ui::{geometry, settings_geometry as g};
            if logical_x < geometry::RAIL_WIDTH + 12.0 {
                if let Some(slot) = (0..=geometry::RAIL_ITEMS).find(|slot| {
                    let center = geometry::rail_item_center_y(*slot, logical_height);
                    (center - 31.0..center + 31.0).contains(&logical_y)
                }) {
                    target = Some((
                        geometry::RAIL_CENTER_X,
                        geometry::rail_item_center_y(slot, logical_height),
                    ));
                }
            }
            if target.is_none() {
                for index in 0..SettingsSection::ALL.len() {
                    let (tx, ty, tw, th) = g::tab_rect(index);
                    if (tx - 8.0..tx + tw + 8.0).contains(&logical_x)
                        && (ty - 4.0..ty + th + 4.0).contains(&logical_y)
                    {
                        target = Some((tx + tw * 0.5, ty + th * 0.5));
                        break;
                    }
                }
            }
            if target.is_none() {
                // Settings rows keep their desktop-sized visuals, but Android
                // touch hit areas must remain at least 48 surface pixels tall.
                // Convert the minimum to logical units so the target scales with
                // the actual Android viewport instead of depending on its density.
                let row_touch_padding = (24.0 / scale).max(5.0);
                for slot in self.settings_row_slots(logical_height) {
                    let (rx, ry, rw, rh) = slot.rect;
                    if (rx - 8.0..rx + rw + 8.0).contains(&logical_x)
                        && (ry - row_touch_padding..ry + rh + row_touch_padding)
                            .contains(&logical_y)
                    {
                        target = Some((rx + rw * 0.5, ry + rh * 0.5));
                        break;
                    }
                }
            }
        }

        if let Some((target_x, target_y)) = target {
            self.click_responsive(
                (target_x * scale).round() as i32,
                (target_y * scale).round() as i32,
                width,
                height,
            )
        } else {
            self.click_responsive(x, y, width, height)
        }
    }

    pub fn click_responsive(&mut self, x: i32, y: i32, width: u32, height: u32) -> ClickResult {
        let Some((portrait, scale, _, logical_height)) = responsive_metrics(width, height) else {
            return ClickResult::Ignored;
        };
        let (x, y) = (x as f32 / scale, y as f32 / scale);

        if self.folder_browser.is_some() {
            return self.click_folder_browser(x, y, width, height);
        }
        if self.touch_keyboard_open {
            if self.handle_touch_keyboard_tap(x, y, logical_height) {
                return ClickResult::Ignored;
            }
            self.finish_search();
        }

        if !portrait && self.page == LibraryPage::Home {
            return self.click_console_home(x, y, width, height, logical_height);
        }
        if !portrait
            && matches!(
                self.page,
                LibraryPage::Games
                    | LibraryPage::Favorites
                    | LibraryPage::Recent
                    | LibraryPage::Homebrew
            )
        {
            return self.click_console_collection(x, y, width, height, logical_height);
        }

        if !portrait && self.page == LibraryPage::Settings {
            return self.click_console_settings(x, y, logical_height);
        }

        if !portrait
            && matches!(
                self.page,
                LibraryPage::Games
                    | LibraryPage::Favorites
                    | LibraryPage::Recent
                    | LibraryPage::Homebrew
            )
            && (88.0..124.0).contains(&y)
            && (128.0..970.0).contains(&x)
        {
            if x >= 760.0 {
                self.cycle_format_filter();
            } else if x >= 710.0 {
                self.clear_search();
                self.focus_search();
            } else {
                self.focus_search();
            }
            return ClickResult::Ignored;
        }

        if portrait {
            // Portrait rendering remains a fallback for non-Android hosts.
            if (100.0..150.0).contains(&y) {
                let page = if x < 96.0 {
                    LibraryPage::Home
                } else if x < 192.0 {
                    LibraryPage::Games
                } else if x < 298.0 {
                    LibraryPage::Homebrew
                } else {
                    LibraryPage::Settings
                };
                self.select_page(page);
                return ClickResult::Ignored;
            }
            if self.page == LibraryPage::Home {
                if (250.0..420.0).contains(&y) && (20.0..380.0).contains(&x) {
                    self.home_focus = HomeFocus::Actions;
                    self.home_action_selected = 0;
                    return self.activate_home_selection(width, height);
                } else if (476.0..652.0).contains(&y) {
                    let index = if (20.0..132.0).contains(&x) {
                        Some(0)
                    } else if (142.0..254.0).contains(&x) {
                        Some(1)
                    } else if (264.0..376.0).contains(&x) {
                        Some(2)
                    } else {
                        None
                    };
                    if let Some(slot) = index {
                        let index = self.home_first_visible(3) + slot;
                        if index < self.home_entries().len() {
                            self.home_focus = HomeFocus::Games;
                            if index == self.selected {
                                return ClickResult::Activated;
                            }
                            self.selected = index;
                            self.status = None;
                            return ClickResult::Selected;
                        }
                    }
                } else if (676.0..720.0).contains(&y) {
                    let slot = if (12.0..100.0).contains(&x) {
                        Some(0)
                    } else if (108.0..196.0).contains(&x) {
                        Some(1)
                    } else if (204.0..292.0).contains(&x) {
                        Some(2)
                    } else if (300.0..388.0).contains(&x) {
                        Some(3)
                    } else {
                        None
                    };
                    if let Some(slot) = slot {
                        self.home_focus = HomeFocus::Navigation;
                        self.home_navigation_selected = slot;
                        let _ = self.activate_home_selection(width, height);
                    }
                }
                return ClickResult::Ignored;
            }
            if self.page == LibraryPage::Settings && (232.0..276.0).contains(&y) {
                let section = if x < 104.0 {
                    SettingsSection::Library
                } else if x < 200.0 {
                    SettingsSection::Performance
                } else if x < 296.0 {
                    SettingsSection::Controls
                } else if x < 392.0 {
                    SettingsSection::Audio
                } else {
                    SettingsSection::Personalization
                };
                self.select_settings_section(section);
                return ClickResult::Ignored;
            }
            if self.page == LibraryPage::Settings {
                match self.settings_section {
                    SettingsSection::Library => {
                        let visible_count = self
                            .scan_config
                            .directories
                            .len()
                            .saturating_sub(self.scan_directory_offset)
                            .min(VISIBLE_SCAN_DIRECTORIES);
                        for visible_index in 0..visible_count {
                            let index = self.scan_directory_offset + visible_index;
                            let row_top = 332.0 + visible_index as f32 * 32.0;
                            if (row_top..row_top + 28.0).contains(&y) && (334.0..374.0).contains(&x)
                            {
                                self.remove_scan_directory_from_settings(index);
                                return ClickResult::Ignored;
                            }
                        }
                        if self.scan_config.directories.len() > VISIBLE_SCAN_DIRECTORIES
                            && (426.0..456.0).contains(&y)
                            && (34.0..374.0).contains(&x)
                        {
                            self.advance_scan_directory_page();
                        }
                        if (460.0..504.0).contains(&y) && (38.0..362.0).contains(&x) {
                            self.toggle_recursive_from_settings();
                        } else if (510.0..554.0).contains(&y) && (38.0..362.0).contains(&x) {
                            self.request_folder_picker();
                        } else if (574.0..616.0).contains(&y) && (38.0..198.0).contains(&x) {
                            self.toggle_view_mode();
                        } else if (574.0..616.0).contains(&y) && (202.0..362.0).contains(&x) {
                            self.toggle_sort_order();
                        }
                    }
                    SettingsSection::Performance => {
                        if (342.0..406.0).contains(&y) && (38.0..362.0).contains(&x) {
                            self.toggle_performance_mode_from_settings();
                        } else if (450.0..514.0).contains(&y) && (38.0..362.0).contains(&x) {
                            self.cycle_gamepad_deadzone_from_settings();
                        } else if (558.0..622.0).contains(&y) && (38.0..362.0).contains(&x) {
                            self.toggle_simulate_headphones_from_settings();
                        }
                    }
                    SettingsSection::Controls => {
                        if (342.0..398.0).contains(&y)
                            && (38.0..362.0).contains(&x)
                            && self.touch_keyboard_enabled
                        {
                            self.toggle_virtual_controls_from_settings();
                        } else if self.touch_keyboard_enabled && (410.0..464.0).contains(&y) {
                            if (38.0..142.0).contains(&x) {
                                self.cycle_virtual_controls_opacity_from_settings();
                            } else if (148.0..252.0).contains(&x) {
                                self.cycle_virtual_controls_size_from_settings();
                            } else if (258.0..362.0).contains(&x) {
                                self.cycle_virtual_controls_preset_from_settings();
                            }
                        }
                    }

                    _ => {}
                }
                return ClickResult::Ignored;
            }
            // The large "Atualizar biblioteca" button exists only on the empty
            // card; with games listed the same band holds game rows, which
            // must open the game rather than rescan the folder.
            let (refresh_top, refresh_bottom) = empty_library_refresh_band(logical_height);
            if ((168.0..222.0).contains(&y) && x >= 304.0)
                || (self.visible_entry_count() == 0
                    && (refresh_top..refresh_bottom).contains(&y)
                    && (38.0..362.0).contains(&x))
            {
                self.reload();
                return ClickResult::Ignored;
            }
            if (222.0..248.0).contains(&y)
                && (20.0..380.0).contains(&x)
                && matches!(
                    self.page,
                    LibraryPage::Games
                        | LibraryPage::Favorites
                        | LibraryPage::Recent
                        | LibraryPage::Homebrew
                )
            {
                self.cycle_format_filter();
                return ClickResult::Ignored;
            }
            if y < 250.0 {
                return ClickResult::Ignored;
            }
            let row_height = 58.0;
            let visible = ((logical_height - 350.0).max(row_height) / row_height)
                .floor()
                .max(1.0) as usize;
            let index = self.first_visible + ((y - 250.0) / row_height).floor().max(0.0) as usize;
            if index >= self.first_visible + visible || index >= self.visible_entry_count() {
                return ClickResult::Ignored;
            }
            return self.select_or_activate(index);
        }

        // Top-bar hitboxes mirror the geometry in aceris-common::ui::chrome.
        if y < ui::chrome::HEADER_HEIGHT {
            let page = if (ui::chrome::BRAND_X..ui::chrome::BRAND_X + ui::chrome::BRAND_WIDTH)
                .contains(&x)
                || (ui::chrome::HOME_X..ui::chrome::HOME_X + ui::chrome::HOME_WIDTH).contains(&x)
            {
                Some(LibraryPage::Home)
            } else if (ui::chrome::RECENT_X..ui::chrome::RECENT_X + ui::chrome::RECENT_WIDTH)
                .contains(&x)
            {
                Some(LibraryPage::Recent)
            } else if (ui::chrome::GAMES_X..ui::chrome::GAMES_X + ui::chrome::GAMES_WIDTH)
                .contains(&x)
            {
                Some(LibraryPage::Games)
            } else if (ui::chrome::FAVORITES_X
                ..ui::chrome::FAVORITES_X + ui::chrome::FAVORITES_WIDTH)
                .contains(&x)
            {
                Some(LibraryPage::Favorites)
            } else if (ui::chrome::HOMEBREW_X..ui::chrome::HOMEBREW_X + ui::chrome::HOMEBREW_WIDTH)
                .contains(&x)
            {
                Some(LibraryPage::Homebrew)
            } else if (ui::chrome::SETTINGS_X..ui::chrome::SETTINGS_X + ui::chrome::SETTINGS_WIDTH)
                .contains(&x)
            {
                Some(LibraryPage::Settings)
            } else {
                None
            };
            if let Some(page) = page {
                self.select_page(page);
            } else if (ui::chrome::IMPORT_X..ui::chrome::IMPORT_X + ui::chrome::IMPORT_WIDTH)
                .contains(&x)
            {
                self.request_folder_picker();
            }
            return ClickResult::Ignored;
        }

        if self.page == LibraryPage::Settings {
            if let Some(section_index) = ui::settings::section_index_at(x, y) {
                if let Some(section) = SettingsSection::ALL.get(section_index).copied() {
                    self.select_settings_section(section);
                }
                return ClickResult::Ignored;
            }
        }

        // The selected-game actions remain available regardless of the current tab.
        if self.page == LibraryPage::Settings && (760.0..980.0).contains(&x) {
            if self.settings_section == SettingsSection::Library && (384.0..426.0).contains(&y) {
                self.reload();
            }
            return ClickResult::Ignored;
        }
        if self.page != LibraryPage::Home
            && self.page != LibraryPage::Settings
            && (ui::library::DETAILS_PANEL_X..980.0).contains(&x)
        {
            let button_height = ui::library::details_button_height(logical_height);
            for action in 0..4 {
                let top = ui::library::details_button_top(action, logical_height);
                if (top..top + button_height).contains(&y) {
                    match action {
                        0 if self.selected_entry().is_some() => return ClickResult::Activated,
                        0 => return ClickResult::Ignored,
                        1 => {
                            if self.selected_entry().is_some() {
                                self.toggle_selected_favorite();
                            }
                            return ClickResult::Ignored;
                        }
                        2 => {
                            self.request_folder_picker();
                            return ClickResult::Ignored;
                        }
                        3 => {
                            self.reload();
                            return ClickResult::Ignored;
                        }
                        _ => return ClickResult::Ignored,
                    }
                }
            }
        }

        match self.page {
            LibraryPage::Home => {
                if (88.0..204.0).contains(&y) && (28.0..972.0).contains(&x) {
                    if self.selected_entry().is_some() {
                        self.home_focus = HomeFocus::Games;
                        return ClickResult::Activated;
                    }
                } else if (216.0..264.0).contains(&y) {
                    let action = if (220.0..376.0).contains(&x) {
                        Some(0)
                    } else if (388.0..544.0).contains(&x) {
                        Some(1)
                    } else if (556.0..736.0).contains(&x) {
                        Some(2)
                    } else if (748.0..916.0).contains(&x) {
                        Some(3)
                    } else {
                        None
                    };
                    if let Some(action) = action {
                        self.home_focus = HomeFocus::Actions;
                        self.home_action_selected = action;
                        return self.activate_home_selection(width, height);
                    }
                } else if (ui::home::carousel_top(logical_height)
                    ..ui::home::carousel_top(logical_height)
                        + ui::home::game_card_height(logical_height))
                    .contains(&y)
                {
                    let home_entries = self.home_entries();
                    if home_entries.is_empty() && (28.0..972.0).contains(&x) {
                        self.home_focus = HomeFocus::Actions;
                        self.home_action_selected = 2;
                        self.request_folder_picker();
                        return ClickResult::Ignored;
                    }
                    let offset = x - ui::home::CAROUSEL_X;
                    if offset >= 0.0 {
                        let slot = (offset / ui::home::GAME_CARD_STEP).floor() as usize;
                        let card_x = ui::home::CAROUSEL_X + slot as f32 * ui::home::GAME_CARD_STEP;
                        if slot < ui::home::VISIBLE_GAME_CARDS
                            && x < card_x + ui::home::GAME_CARD_WIDTH
                        {
                            let index =
                                self.home_first_visible(ui::home::VISIBLE_GAME_CARDS) + slot;
                            if index < home_entries.len() {
                                self.home_focus = HomeFocus::Games;
                                if index == self.selected {
                                    return ClickResult::Activated;
                                }
                                self.selected = index;
                                self.status = None;
                                return ClickResult::Selected;
                            }
                        }
                    }
                }
                ClickResult::Ignored
            }
            LibraryPage::Settings => {
                match self.settings_section {
                    SettingsSection::Library => {
                        let visible_count = self
                            .scan_config
                            .directories
                            .len()
                            .saturating_sub(self.scan_directory_offset)
                            .min(VISIBLE_SCAN_DIRECTORIES);
                        for visible_index in 0..visible_count {
                            let index = self.scan_directory_offset + visible_index;
                            let row_top = 226.0 + visible_index as f32 * 28.0;
                            if (row_top..row_top + 25.0).contains(&y) && (670.0..724.0).contains(&x)
                            {
                                self.remove_scan_directory_from_settings(index);
                                return ClickResult::Ignored;
                            }
                        }
                        if self.scan_config.directories.len() > VISIBLE_SCAN_DIRECTORIES
                            && (310.0..336.0).contains(&y)
                            && (44.0..664.0).contains(&x)
                        {
                            self.advance_scan_directory_page();
                        }
                        if (344.0..388.0).contains(&y) {
                            if (44.0..366.0).contains(&x) {
                                self.request_folder_picker();
                            } else if (382.0..704.0).contains(&x) {
                                self.toggle_recursive_from_settings();
                            }
                        } else if (420.0..464.0).contains(&y) {
                            if (44.0..366.0).contains(&x) {
                                self.toggle_view_mode();
                            } else if (382.0..704.0).contains(&x) {
                                self.toggle_sort_order();
                            }
                        }
                    }
                    SettingsSection::Performance => {
                        if (242.0..350.0).contains(&y) {
                            if (48.0..354.0).contains(&x) {
                                self.toggle_performance_mode_from_settings();
                            } else if (390.0..696.0).contains(&x) {
                                self.cycle_gamepad_deadzone_from_settings();
                            }
                        }
                    }
                    SettingsSection::Audio => {
                        if (242.0..350.0).contains(&y) {
                            if (48.0..354.0).contains(&x) {
                                self.cycle_volume_from_settings();
                            } else if (390.0..696.0).contains(&x) {
                                self.toggle_mute_from_settings();
                            }
                        }
                    }
                    SettingsSection::Controls => {
                        if self.touch_keyboard_enabled
                            && (246.0..324.0).contains(&y)
                            && (48.0..696.0).contains(&x)
                        {
                            self.toggle_virtual_controls_from_settings();
                        } else if self.touch_keyboard_enabled && (338.0..430.0).contains(&y) {
                            if (48.0..258.0).contains(&x) {
                                self.cycle_virtual_controls_opacity_from_settings();
                            } else if (270.0..480.0).contains(&x) {
                                self.cycle_virtual_controls_size_from_settings();
                            } else if (492.0..704.0).contains(&x) {
                                self.cycle_virtual_controls_preset_from_settings();
                            }
                        }
                    }
                    SettingsSection::Personalization => {
                        let column = if (48.0..362.0).contains(&x) {
                            Some(0)
                        } else if (378.0..692.0).contains(&x) {
                            Some(1)
                        } else {
                            None
                        };
                        let row = if (220.0..296.0).contains(&y) {
                            Some(0)
                        } else if (310.0..386.0).contains(&y) {
                            Some(1)
                        } else if (400.0..476.0).contains(&y) {
                            Some(2)
                        } else {
                            None
                        };
                        if let (Some(column), Some(row)) = (column, row) {
                            let index = row * 2 + column;
                            self.settings_control_selected = index;
                            match index {
                                0 => self.cycle_ui_language(),
                                1 => self.cycle_ui_theme(),
                                2 => self.toggle_ui_motion(),
                                3 => self.toggle_ui_wallpaper(),
                                4 => self.request_custom_wallpaper_picker(),
                                5 => self.cycle_ui_typeface(),
                                _ => {}
                            }
                        }
                    }
                }
                ClickResult::Ignored
            }
            LibraryPage::Games
            | LibraryPage::Favorites
            | LibraryPage::Recent
            | LibraryPage::Homebrew => {
                if self.visible_entry_count() == 0
                    && (500.0..692.0).contains(&x)
                    && (315.0..357.0).contains(&y)
                {
                    self.request_folder_picker();
                    return ClickResult::Ignored;
                }

                if (126.0..158.0).contains(&y) {
                    if (36.0..365.0).contains(&x) {
                        self.focus_search();
                    } else if (368.0..402.0).contains(&x) {
                        self.clear_search();
                    } else if (410.0..518.0).contains(&x) {
                        self.cycle_format_filter();
                    } else if (526.0..622.0).contains(&x) {
                        self.toggle_view_mode();
                    } else if (630.0..722.0).contains(&x) {
                        self.toggle_sort_order();
                    }
                    return ClickResult::Ignored;
                }

                if self.view_mode == LibraryViewMode::List {
                    let list_top = 170.0;
                    let row_step = 54.0;
                    let row_height = 48.0;
                    let visible_rows = ((logical_height - 18.0 - list_top - row_height) / row_step)
                        .floor()
                        .max(0.0) as usize
                        + 1;
                    if !(28.0..730.0).contains(&x) || y < list_top {
                        return ClickResult::Ignored;
                    }
                    let row = ((y - list_top) / row_step).floor().max(0.0) as usize;
                    let row_y = list_top + row as f32 * row_step;
                    let index = self.first_visible + row;
                    if row >= visible_rows
                        || y >= row_y + row_height
                        || index >= self.visible_entry_count()
                    {
                        return ClickResult::Ignored;
                    }
                    if (680.0..722.0).contains(&x) && (row_y + 8.0..row_y + 40.0).contains(&y) {
                        self.selected = index;
                        self.toggle_selected_favorite();
                        return ClickResult::Ignored;
                    }
                    return self.select_or_activate(index);
                }

                let columns = ui::library::GRID_COLUMNS;
                let card_top = ui::library::GRID_TOP;
                let card_height = ui::library::GRID_CARD_HEIGHT;
                let row_step = ui::library::GRID_STEP_Y;
                let card_width = ui::library::GRID_CARD_WIDTH;
                let column_step = ui::library::GRID_STEP_X;
                let grid_right = ui::library::GRID_ORIGIN_X
                    + columns as f32 * card_width
                    + (columns - 1) as f32 * ui::library::GRID_GAP_X;
                if y < card_top || !(ui::library::GRID_ORIGIN_X..grid_right).contains(&x) {
                    return ClickResult::Ignored;
                }
                let row = ((y - card_top) / row_step).floor().max(0.0) as usize;
                let column = ((x - ui::library::GRID_ORIGIN_X) / column_step)
                    .floor()
                    .max(0.0) as usize;
                if column >= columns {
                    return ClickResult::Ignored;
                }
                let card_x = ui::library::GRID_ORIGIN_X + column as f32 * column_step;
                let card_y = card_top + row as f32 * row_step;
                if x < card_x || x >= card_x + card_width || y >= card_y + card_height {
                    return ClickResult::Ignored;
                }
                let visible_rows = landscape_grid_visible_rows(logical_height);
                let index = self.first_visible + row * columns + column;
                if row >= visible_rows || index >= self.visible_entry_count() {
                    return ClickResult::Ignored;
                }
                if x >= card_x + card_width - 30.0 && y <= card_y + 28.0 {
                    self.selected = index;
                    self.toggle_selected_favorite();
                    return ClickResult::Ignored;
                }
                self.select_or_activate(index)
            }
        }
    }

    fn select_or_activate(&mut self, index: usize) -> ClickResult {
        if index == self.selected {
            ClickResult::Activated
        } else {
            self.selected = index;
            self.status = None;
            ClickResult::Selected
        }
    }

    /// Renders the launcher directly at the physical surface size.
    pub fn render_responsive(&self, width: u32, height: u32) -> Vec<u8> {
        self.render_responsive_with_background(width, height, None)
    }

    /// Renders the responsive launcher with an optional user-provided background frame.
    pub fn render_responsive_with_background(
        &self,
        width: u32,
        height: u32,
        background: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut frame = Vec::new();
        self.render_responsive_into_with_background(width, height, &mut frame, background);
        frame
    }

    /// Renders into a caller-owned RGBA buffer, retaining its allocation.
    pub fn render_responsive_into(&self, width: u32, height: u32, frame: &mut Vec<u8>) -> bool {
        self.render_responsive_into_with_background(width, height, frame, None)
    }

    /// Renders into a reusable frame and optionally composites a 400x480 user background.
    pub fn render_responsive_into_with_background(
        &self,
        width: u32,
        height: u32,
        frame: &mut Vec<u8>,
        background: Option<&[u8]>,
    ) -> bool {
        let Some((portrait, scale, logical_width, logical_height)) =
            responsive_metrics(width, height)
        else {
            frame.clear();
            return false;
        };
        let Some(byte_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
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
        frame.resize(byte_len, 255);
        self.animation_frame
            .set(self.animation_frame.get().wrapping_add(1));
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            0.0,
            logical_width,
            logical_height,
            scale,
            brand::SURFACE_BASE,
        );
        if let Some(background) = background {
            responsive_blend_background(frame, width, height, background);
        }
        if portrait {
            self.render_portrait(frame, width, height, scale, logical_height);
        } else {
            self.render_landscape(frame, width, height, scale, logical_height, background);
        }
        // Hover is visual-only: it never changes keyboard/gamepad focus or
        // activates a control. Hit areas are shared with the click handlers.
        if !portrait {
            if let Some((mouse_x, mouse_y)) = self.mouse_position {
                let (x, y) = (mouse_x as f32, mouse_y as f32);
                let color = brand::ACCENT_RED;
                let mut outline = |rect: (f32, f32, f32, f32)| {
                    let (rx, ry, rw, rh) = rect;
                    let t = 2.0;
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        rx,
                        ry,
                        rw,
                        t,
                        scale,
                        color,
                    );
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        rx,
                        ry + rh - t,
                        rw,
                        t,
                        scale,
                        color,
                    );
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        rx,
                        ry,
                        t,
                        rh,
                        scale,
                        color,
                    );
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        rx + rw - t,
                        ry,
                        t,
                        rh,
                        scale,
                        color,
                    );
                };

                match self.page {
                    LibraryPage::Home => {
                        let entries = self.home_entries();
                        if let Some(slot) =
                            super::console_ui::geometry::shelf_slot_at(x, y, logical_height)
                        {
                            let index = self
                                .home_first_visible(super::console_ui::geometry::VISIBLE_CARDS)
                                + slot;
                            if index < entries.len() {
                                outline(super::console_ui::geometry::focused_card_rect(
                                    slot,
                                    logical_height,
                                ));
                            }
                        }
                    }
                    LibraryPage::Games
                    | LibraryPage::Favorites
                    | LibraryPage::Recent
                    | LibraryPage::Homebrew => {
                        if x < ui::home::SIDEBAR_WIDTH {
                            if let Some(slot) =
                                super::console_ui::geometry::rail_item_at(y, logical_height)
                                    .filter(|slot| *slot < ui::home::SIDEBAR_ITEM_COUNT)
                            {
                                let cy = super::console_ui::geometry::rail_item_center_y(
                                    slot,
                                    logical_height,
                                );
                                outline((10.0, cy - 22.0, 56.0, 44.0));
                            }
                        } else if (78.0..116.0).contains(&y) {
                            let target = [
                                (96.0, 78.0, 86.0, 34.0),
                                (188.0, 78.0, 100.0, 34.0),
                                (296.0, 78.0, 112.0, 34.0),
                                (420.0, 78.0, 230.0, 34.0),
                                (620.0, 82.0, 26.0, 26.0),
                                (654.0, 78.0, 112.0, 34.0),
                                (768.0, 78.0, 96.0, 34.0),
                                (870.0, 78.0, 110.0, 34.0),
                            ]
                            .into_iter()
                            .find(|(rx, ry, rw, rh)| {
                                x >= *rx && x < *rx + *rw && y >= *ry && y < *ry + *rh
                            });
                            if let Some((rx, ry, rw, rh)) = target {
                                outline((rx, ry, rw, rh));
                            }
                        } else {
                            let command_top = ui::home::command_bar_top(logical_height);
                            if y >= ui::library::GRID_TOP && y < command_top {
                                let entries = self.filtered_entries();
                                if self.view_mode == LibraryViewMode::Grid {
                                    let column = ((x - ui::library::GRID_ORIGIN_X)
                                        / ui::library::GRID_STEP_X)
                                        .floor()
                                        .max(0.0)
                                        as usize;
                                    let row = ((y - ui::library::GRID_TOP)
                                        / ui::library::GRID_STEP_Y)
                                        .floor()
                                        .max(0.0)
                                        as usize;
                                    let visible_rows = ((command_top - ui::library::GRID_TOP
                                        + ui::library::GRID_GAP_Y)
                                        / ui::library::GRID_STEP_Y)
                                        .floor()
                                        .max(1.0)
                                        as usize;
                                    let first = self.console_collection_first_visible(
                                        visible_rows * ui::library::GRID_COLUMNS,
                                    );
                                    let index = first + row * ui::library::GRID_COLUMNS + column;
                                    let rx = ui::library::GRID_ORIGIN_X
                                        + column as f32 * ui::library::GRID_STEP_X;
                                    let ry = ui::library::GRID_TOP
                                        + row as f32 * ui::library::GRID_STEP_Y;
                                    if column < ui::library::GRID_COLUMNS
                                        && x >= rx
                                        && x < rx + ui::library::GRID_CARD_WIDTH
                                        && y >= ry
                                        && y < ry + ui::library::GRID_CARD_HEIGHT
                                        && index < entries.len()
                                    {
                                        outline((
                                            rx,
                                            ry,
                                            ui::library::GRID_CARD_WIDTH,
                                            ui::library::GRID_CARD_HEIGHT,
                                        ));
                                    }
                                } else if (96.0..646.0).contains(&x) {
                                    let row = ((y - ui::library::GRID_TOP) / 54.0).floor().max(0.0)
                                        as usize;
                                    let index = self.first_visible + row;
                                    if index < entries.len() {
                                        outline((
                                            96.0,
                                            ui::library::GRID_TOP + row as f32 * 54.0,
                                            550.0,
                                            48.0,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    LibraryPage::Settings => {
                        use super::console_ui::settings_geometry as g;
                        if x < ui::home::SIDEBAR_WIDTH {
                            if let Some(slot) =
                                super::console_ui::geometry::rail_item_at(y, logical_height)
                                    .filter(|slot| *slot < ui::home::SIDEBAR_ITEM_COUNT)
                            {
                                let cy = super::console_ui::geometry::rail_item_center_y(
                                    slot,
                                    logical_height,
                                );
                                outline((10.0, cy - 22.0, 56.0, 44.0));
                            }
                        } else if let Some(index) = g::tab_at(x, y, SettingsSection::ALL.len()) {
                            outline(g::tab_rect(index));
                        } else {
                            let hit =
                                self.settings_row_slots(logical_height)
                                    .into_iter()
                                    .find(|slot| {
                                        let (rx, ry, rw, rh) = slot.rect;
                                        x >= rx && x < rx + rw && y >= ry && y < ry + rh
                                    });
                            if let Some(slot) = hit {
                                outline(slot.rect);
                            }
                        }
                    }
                }
            }
        }
        if self.folder_browser.is_some() {
            self.draw_folder_browser(frame, width, height);
        }
        true
    }

    fn render_portrait(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
    ) {
        let font_scale = ui::typography_scale(ui::TypographyRole::Display, scale);
        let body_scale = ui::typography_scale(ui::TypographyRole::Body, scale);
        let small_scale = ui::typography_scale(ui::TypographyRole::Caption, scale);
        let home_entries = self.home_entries();

        // Brand header.
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            0.0,
            400.0,
            84.0,
            scale,
            brand::SURFACE_HEADER,
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            82.0,
            400.0,
            3.0,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text(
            frame,
            width,
            height,
            22.0,
            14.0,
            font_scale,
            "ACERIS",
            brand::TEXT,
        );
        responsive_text(
            frame,
            width,
            height,
            24.0,
            54.0,
            small_scale,
            "Emulador de Nintendo 3DS",
            brand::TEXT_MUTED,
        );

        // Four compact destinations keep Home reachable on narrow phone screens.
        let tabs = [
            (10.0, 86.0, LibraryPage::Home, "INÍCIO"),
            (102.0, 86.0, LibraryPage::Games, "JOGOS"),
            (194.0, 102.0, LibraryPage::Homebrew, "HOMEBREW"),
            (302.0, 88.0, LibraryPage::Settings, "CONFIG."),
        ];
        for (x, tab_width, page, label) in tabs {
            let selected = self.page == page;
            responsive_text_centered(
                frame,
                width,
                height,
                x + tab_width * 0.5,
                116.0,
                small_scale,
                label,
                if selected {
                    brand::TEXT
                } else {
                    brand::TEXT_MUTED
                },
            );
            if selected {
                responsive_fill(
                    frame,
                    width as usize,
                    height as usize,
                    x + tab_width * 0.2,
                    140.0,
                    tab_width * 0.6,
                    2.0,
                    scale,
                    brand::ACCENT_RED,
                );
            }
        }

        let page_title = match self.page {
            LibraryPage::Home => "Início",
            LibraryPage::Games => "Biblioteca",
            LibraryPage::Favorites => "Favoritos",
            LibraryPage::Recent => "Recentes",
            LibraryPage::Homebrew => "Homebrew e demos",
            LibraryPage::Settings => "Configurações",
        };
        responsive_text(
            frame,
            width,
            height,
            22.0,
            174.0,
            font_scale,
            page_title,
            brand::TEXT,
        );

        if self.page == LibraryPage::Home {
            responsive_text(
                frame,
                width,
                height,
                22.0,
                212.0,
                small_scale,
                "Sua coleção pessoal de Nintendo 3DS",
                brand::TEXT_MUTED,
            );
            responsive_panel(
                frame,
                width,
                height,
                20.0,
                250.0,
                360.0,
                184.0,
                scale,
                brand::SURFACE_PANEL,
            );
            if self.home_focus == HomeFocus::Actions {
                responsive_panel(
                    frame,
                    width,
                    height,
                    32.0,
                    374.0,
                    336.0,
                    50.0,
                    scale,
                    brand::ACCENT_RED_LIGHT,
                );
            }
            if let Some(entry) = home_entries
                .get(self.selected)
                .or_else(|| home_entries.first())
                .copied()
            {
                render_cover_art(
                    frame,
                    width,
                    height,
                    scale,
                    36.0,
                    270.0,
                    88.0,
                    100.0,
                    entry,
                    self.cover_images.get(&entry.path),
                    small_scale,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    138.0,
                    284.0,
                    body_scale,
                    &truncate(&entry.title, 26),
                    brand::TEXT,
                );
                let extension = entry
                    .path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("3ds");
                responsive_text(
                    frame,
                    width,
                    height,
                    140.0,
                    312.0,
                    small_scale,
                    &format!(".{}", extension.to_ascii_uppercase()),
                    brand::ACCENT_GREEN_LIGHT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    140.0,
                    337.0,
                    small_scale,
                    if self.recent_count() > 0 {
                        "PRONTO PARA CONTINUAR"
                    } else {
                        "PRONTO PARA INICIAR"
                    },
                    brand::TEXT_MUTED,
                );
                responsive_panel(
                    frame,
                    width,
                    height,
                    36.0,
                    378.0,
                    328.0,
                    42.0,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    391.0,
                    body_scale,
                    if self.recent_count() > 0 {
                        "CONTINUAR JOGANDO"
                    } else {
                        "INICIAR JOGO"
                    },
                    brand::TEXT,
                );
            } else {
                responsive_folder_icon(frame, width, height, 94.0, 320.0, scale);
                responsive_text(
                    frame,
                    width,
                    height,
                    170.0,
                    300.0,
                    small_scale,
                    if self.entries.is_empty() {
                        "Sua coleção começa aqui"
                    } else {
                        "Sua biblioteca está pronta"
                    },
                    brand::TEXT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    172.0,
                    328.0,
                    small_scale,
                    if self.entries.is_empty() {
                        "Importe a pasta dos seus jogos."
                    } else {
                        "Explore os jogos disponíveis."
                    },
                    brand::TEXT_MUTED,
                );
                responsive_panel(
                    frame,
                    width,
                    height,
                    36.0,
                    378.0,
                    328.0,
                    42.0,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    391.0,
                    body_scale,
                    if self.entries.is_empty() {
                        "IMPORTAR PASTA"
                    } else {
                        "VER BIBLIOTECA"
                    },
                    brand::TEXT,
                );
            }

            responsive_text(
                frame,
                width,
                height,
                22.0,
                462.0,
                small_scale,
                if self.recent_count() > 0 {
                    "JOGADOS RECENTEMENTE"
                } else {
                    "SUA COLEÇÃO"
                },
                brand::ACCENT_RED_LIGHT,
            );
            if home_entries.is_empty() {
                responsive_panel(
                    frame,
                    width,
                    height,
                    20.0,
                    482.0,
                    360.0,
                    142.0,
                    scale,
                    brand::SURFACE_CARD,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    542.0,
                    small_scale,
                    "Importe uma pasta para começar",
                    brand::TEXT_MUTED,
                );
            } else {
                let first_visible = self.home_first_visible(3);
                for (slot, entry) in home_entries.iter().skip(first_visible).take(3).enumerate() {
                    let index = first_visible + slot;
                    let card_x = 20.0 + slot as f32 * 122.0;
                    render_home_game_tile(
                        frame,
                        width,
                        height,
                        scale,
                        card_x,
                        476.0,
                        112.0,
                        164.0,
                        entry,
                        self.cover_images.get(&entry.path),
                        index == self.selected && self.home_focus == HomeFocus::Games,
                        self.is_favorite(entry),
                        self.is_recent(entry),
                        small_scale,
                        small_scale,
                    );
                }
            }
            if !home_entries.is_empty() {
                let position = self.selected.saturating_add(1).min(home_entries.len());
                responsive_text(
                    frame,
                    width,
                    height,
                    338.0,
                    462.0,
                    small_scale,
                    &format!("{position}/{}", home_entries.len()),
                    brand::ACCENT_GREEN_LIGHT,
                );
            }
            responsive_fill(
                frame,
                width as usize,
                height as usize,
                0.0,
                672.0,
                400.0,
                54.0,
                scale,
                brand::SURFACE_HEADER,
            );
            let dock_actions = ["RECENTES", "FAVORITOS", "IMPORTAR", "ATUALIZAR"];
            for (slot, label) in dock_actions.into_iter().enumerate() {
                let x = 12.0 + slot as f32 * 96.0;
                let focused = self.home_focus == HomeFocus::Navigation
                    && self.home_navigation_selected == slot;
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    x + 44.0,
                    694.0,
                    small_scale,
                    label,
                    if focused {
                        brand::TEXT
                    } else {
                        brand::TEXT_MUTED
                    },
                );
                if focused {
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        x + 14.0,
                        714.0,
                        60.0,
                        2.0,
                        scale,
                        brand::ACCENT_RED_LIGHT,
                    );
                }
            }
        } else if self.page == LibraryPage::Settings {
            responsive_text(
                frame,
                width,
                height,
                22.0,
                212.0,
                small_scale,
                self.settings_section.description(),
                brand::TEXT_MUTED,
            );

            let settings_tabs = [
                (8.0, 94.0, SettingsSection::Library),
                (104.0, 94.0, SettingsSection::Performance),
                (200.0, 94.0, SettingsSection::Controls),
                (296.0, 96.0, SettingsSection::Personalization),
            ];
            for (x, tab_width, section) in settings_tabs {
                let selected = self.settings_section == section;
                let label = match section {
                    SettingsSection::Library => "BIBLIOTECA",
                    SettingsSection::Performance => "DESEMP.",
                    SettingsSection::Controls => "CONTROLES",
                    SettingsSection::Audio => "ÁUDIO",
                    SettingsSection::Personalization => "PESSOAL",
                };
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    x + tab_width * 0.5,
                    246.0,
                    small_scale,
                    label,
                    if selected {
                        brand::TEXT
                    } else {
                        brand::TEXT_MUTED
                    },
                );
                if selected {
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        x + tab_width * 0.2,
                        270.0,
                        tab_width * 0.6,
                        2.0,
                        scale,
                        brand::ACCENT_RED,
                    );
                }
            }

            responsive_panel(
                frame,
                width,
                height,
                20.0,
                284.0,
                360.0,
                (logical_height - 300.0).max(360.0),
                scale,
                brand::SURFACE_PANEL,
            );

            match self.settings_section {
                SettingsSection::Library => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        38.0,
                        310.0,
                        small_scale,
                        &format!(
                            "PASTAS MONITORADAS ({})",
                            self.scan_config.directories.len()
                        ),
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    for (index, directory) in self
                        .scan_config
                        .directories
                        .iter()
                        .skip(self.scan_directory_offset)
                        .take(VISIBLE_SCAN_DIRECTORIES)
                        .enumerate()
                    {
                        let row_y = 332.0 + index as f32 * 32.0;
                        responsive_panel(
                            frame,
                            width,
                            height,
                            34.0,
                            row_y,
                            340.0,
                            28.0,
                            scale,
                            brand::SURFACE_RAISED,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            42.0,
                            row_y + 8.0,
                            small_scale,
                            &tail(&directory.to_string_lossy(), 34),
                            brand::TEXT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            334.0,
                            row_y + 2.0,
                            36.0,
                            24.0,
                            scale,
                            brand::SURFACE_SELECTED,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            352.0,
                            row_y + 7.0,
                            small_scale,
                            "X",
                            brand::TEXT,
                        );
                    }
                    if let Some(label) = self.scan_directory_page_button_label() {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            34.0,
                            426.0,
                            340.0,
                            28.0,
                            scale,
                            brand::SURFACE_CARD,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            42.0,
                            434.0,
                            small_scale,
                            &label,
                            brand::TEXT_MUTED,
                        );
                    }
                    responsive_panel(
                        frame,
                        width,
                        height,
                        38.0,
                        460.0,
                        324.0,
                        44.0,
                        scale,
                        if self.settings_controls_focused && self.settings_control_selected == 1 {
                            brand::SURFACE_SELECTED
                        } else if self.scan_config.options.recursive {
                            brand::SUCCESS_SURFACE
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_settings_focus_marker(
                        frame,
                        width,
                        height,
                        382.0,
                        344.0,
                        322.0,
                        scale,
                        self.settings_controls_focused && self.settings_control_selected == 1,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        200.0,
                        474.0,
                        small_scale,
                        if self.scan_config.options.recursive {
                            "BUSCA EM SUBPASTAS: ATIVADA"
                        } else {
                            "BUSCA EM SUBPASTAS: DESATIVADA"
                        },
                        brand::TEXT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        38.0,
                        510.0,
                        324.0,
                        44.0,
                        scale,
                        if self.scan_path_input_focused {
                            brand::ACCENT_RED
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        200.0,
                        524.0,
                        small_scale,
                        "IMPORTAR PASTA",
                        brand::TEXT,
                    );
                    if self.scan_path_input_focused {
                        responsive_text(
                            frame,
                            width,
                            height,
                            38.0,
                            562.0,
                            small_scale,
                            &truncate(&self.search_query, 42),
                            brand::ACCENT_GREEN_LIGHT,
                        );
                    } else {
                        responsive_text(
                            frame,
                            width,
                            height,
                            38.0,
                            570.0,
                            small_scale,
                            "VISUALIZAÇÃO E ORDEM",
                            brand::ACCENT_GREEN_LIGHT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            38.0,
                            590.0,
                            156.0,
                            40.0,
                            scale,
                            brand::SURFACE_CARD,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            116.0,
                            603.0,
                            small_scale,
                            if self.view_mode == LibraryViewMode::Grid {
                                "GRADE"
                            } else {
                                "LISTA"
                            },
                            brand::TEXT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            204.0,
                            590.0,
                            158.0,
                            40.0,
                            scale,
                            brand::SURFACE_CARD,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            283.0,
                            603.0,
                            small_scale,
                            if self.sort_descending {
                                "ORDEM: Z–A"
                            } else {
                                "ORDEM: A–Z"
                            },
                            brand::TEXT,
                        );
                    }
                }
                SettingsSection::Performance => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        38.0,
                        310.0,
                        small_scale,
                        "MODO DE EXECUÇÃO",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        38.0,
                        342.0,
                        324.0,
                        64.0,
                        scale,
                        if self.performance_mode {
                            brand::SUCCESS_SURFACE
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        354.0,
                        small_scale,
                        if self.performance_mode {
                            "MODO DESEMPENHO: ATIVO"
                        } else {
                            "MODO DESEMPENHO: DESATIVADO"
                        },
                        brand::TEXT,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        380.0,
                        small_scale,
                        "Aplicado ao iniciar o próximo jogo",
                        brand::TEXT_MUTED,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        38.0,
                        426.0,
                        small_scale,
                        "CONTROLE FÍSICO",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        38.0,
                        450.0,
                        324.0,
                        64.0,
                        scale,
                        brand::SURFACE_CARD,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        462.0,
                        small_scale,
                        "ZONA MORTA DO ANALÓGICO",
                        brand::TEXT,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        488.0,
                        small_scale,
                        &format!("{}%  ·  toque para alterar", self.gamepad_deadzone_percent),
                        brand::TEXT_MUTED,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        38.0,
                        534.0,
                        small_scale,
                        "ÁUDIO",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        38.0,
                        558.0,
                        324.0,
                        64.0,
                        scale,
                        if self.simulate_headphones_plugged {
                            brand::SUCCESS_SURFACE
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        570.0,
                        small_scale,
                        if self.simulate_headphones_plugged {
                            "FONES SIMULADOS: CONECTADOS"
                        } else {
                            "FONES SIMULADOS: DESCONECTADOS"
                        },
                        brand::TEXT,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        52.0,
                        596.0,
                        small_scale,
                        "Informa o estado ao jogo",
                        brand::TEXT_MUTED,
                    );
                }
                SettingsSection::Audio => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        48.0,
                        246.0,
                        small_scale,
                        &format!(
                            "VOLUME {}%{}",
                            self.audio_volume_percent,
                            if self.audio_muted {
                                " (SILENCIADO)"
                            } else {
                                ""
                            }
                        ),
                        brand::TEXT,
                    );
                }
                SettingsSection::Controls => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        38.0,
                        310.0,
                        small_scale,
                        "CONTROLES VIRTUAIS",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    if self.touch_keyboard_enabled {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            38.0,
                            342.0,
                            324.0,
                            56.0,
                            scale,
                            if self.settings_controls_focused && self.settings_control_selected == 0
                            {
                                brand::SURFACE_SELECTED
                            } else if self.virtual_controls_visible {
                                brand::SUCCESS_SURFACE
                            } else {
                                brand::SURFACE_CARD
                            },
                        );
                        responsive_settings_focus_marker(
                            frame,
                            width,
                            height,
                            48.0,
                            244.0,
                            644.0,
                            scale,
                            self.settings_controls_focused && self.settings_control_selected == 0,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            200.0,
                            360.0,
                            small_scale,
                            if self.virtual_controls_visible {
                                "CONTROLES DE TOQUE: ATIVOS"
                            } else {
                                "CONTROLES DE TOQUE: OCULTOS"
                            },
                            brand::TEXT,
                        );
                        let control_options = [
                            (
                                38.0,
                                "OPACIDADE",
                                format!("{}%", self.virtual_controls_opacity_percent()),
                            ),
                            (
                                148.0,
                                "TAMANHO",
                                format!("{}%", self.virtual_controls_size_percent()),
                            ),
                            (
                                258.0,
                                "LAYOUT",
                                self.virtual_controls_preset.label().to_string(),
                            ),
                        ];
                        for (x, label, value) in control_options {
                            responsive_panel(
                                frame,
                                width,
                                height,
                                x,
                                424.0,
                                104.0,
                                64.0,
                                scale,
                                brand::SURFACE_CARD,
                            );
                            responsive_text_centered(
                                frame,
                                width,
                                height,
                                x + 52.0,
                                438.0,
                                small_scale,
                                label,
                                brand::TEXT_MUTED,
                            );
                            responsive_text_centered(
                                frame,
                                width,
                                height,
                                x + 52.0,
                                462.0,
                                small_scale,
                                &value,
                                brand::TEXT,
                            );
                        }
                    } else {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            38.0,
                            342.0,
                            324.0,
                            100.0,
                            scale,
                            brand::SURFACE_CARD,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            52.0,
                            364.0,
                            small_scale,
                            "Os controles de toque são disponibilizados",
                            brand::TEXT,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            52.0,
                            390.0,
                            small_scale,
                            "pelos frontends com suporte a tela sensível ao toque.",
                            brand::TEXT_MUTED,
                        );
                    }
                }

                _ => {}
            }
        } else {
            let count = self.visible_entry_count();
            let count_text = match (self.page, count) {
                (LibraryPage::Homebrew, 1) => "1 homebrew disponível".to_string(),
                (LibraryPage::Homebrew, _) => format!("{count} homebrews disponíveis"),
                (_, 1) => "1 jogo disponível".to_string(),
                _ => format!("{count} jogos disponíveis"),
            };
            responsive_text(
                frame,
                width,
                height,
                22.0,
                212.0,
                body_scale,
                &count_text,
                brand::TEXT_MUTED,
            );
            if matches!(
                self.page,
                LibraryPage::Games
                    | LibraryPage::Favorites
                    | LibraryPage::Recent
                    | LibraryPage::Homebrew
            ) {
                responsive_panel(
                    frame,
                    width,
                    height,
                    20.0,
                    222.0,
                    360.0,
                    26.0,
                    scale,
                    brand::SURFACE_CARD,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    230.0,
                    small_scale,
                    &format!("FORMATO: {}", self.format_filter.label()),
                    brand::ACCENT_GREEN_LIGHT,
                );
            }
            responsive_panel(
                frame,
                width,
                height,
                306.0,
                170.0,
                78.0,
                44.0,
                scale,
                brand::SURFACE_CARD,
            );
            responsive_text(
                frame,
                width,
                height,
                311.0,
                188.0,
                small_scale,
                "Atualizar",
                brand::ACCENT_GREEN_LIGHT,
            );

            if count == 0 {
                let compact = logical_height < 720.0;
                let card_top = 250.0;
                let card_height = (logical_height - 298.0).clamp(290.0, 430.0);
                responsive_panel(
                    frame,
                    width,
                    height,
                    20.0,
                    card_top,
                    360.0,
                    card_height,
                    scale,
                    brand::SURFACE_PANEL,
                );
                // Rows keep at least one text line of clearance: the "Pasta de
                // jogos" label sits 22 units above `path_y`, and it used to
                // overlap the second description line. Compact cards must
                // also end inside their minimum 290-unit height.
                let (icon_y, title_y, line_one_y, line_two_y, path_y, button_y, formats_y) =
                    if compact {
                        (
                            card_top + 38.0,
                            card_top + 90.0,
                            card_top + 114.0,
                            card_top + 132.0,
                            card_top + 170.0,
                            card_top + 226.0,
                            card_top + 278.0,
                        )
                    } else {
                        (
                            card_top + 58.0,
                            card_top + 130.0,
                            card_top + 166.0,
                            card_top + 190.0,
                            card_top + 246.0,
                            card_top + 308.0,
                            card_top + 374.0,
                        )
                    };
                let button_height = if compact { 44.0 } else { 52.0 };
                debug_assert_eq!(
                    empty_library_refresh_band(logical_height),
                    (button_y, button_y + button_height)
                );
                responsive_folder_icon(frame, width, height, 200.0, icon_y, scale);
                let (empty_title, first_line, second_line, formats) =
                    if !self.search_query.is_empty() {
                        (
                            "Nenhum resultado encontrado",
                            "Tente outro termo ou limpe a busca.",
                            "",
                            "Pesquisa sem resultados",
                        )
                    } else if self.format_filter != LibraryFormatFilter::All {
                        (
                            "Nenhum arquivo neste formato",
                            "Não há arquivos com a extensão escolhida.",
                            "Troque o filtro para ver outros formatos.",
                            "Filtro de formato ativo",
                        )
                    } else if self.page == LibraryPage::Homebrew {
                        (
                            "Nenhum homebrew encontrado",
                            "Adicione arquivos .3dsx à pasta",
                            "de jogos configurada no Aceris.",
                            "Formato: .3dsx",
                        )
                    } else {
                        (
                            "Sua biblioteca está vazia",
                            "Adicione seus arquivos de jogos à pasta",
                            "do Aceris para começar a jogar.",
                            "Formatos: .3ds / .cci / .cia / .3dsx",
                        )
                    };
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    title_y,
                    small_scale,
                    empty_title,
                    brand::TEXT,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    line_one_y,
                    small_scale,
                    first_line,
                    brand::TEXT_MUTED,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    line_two_y,
                    small_scale,
                    second_line,
                    brand::TEXT_MUTED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    38.0,
                    path_y - 22.0,
                    small_scale,
                    "Pasta de jogos",
                    brand::ACCENT_GREEN_LIGHT,
                );
                responsive_panel(
                    frame,
                    width,
                    height,
                    38.0,
                    path_y,
                    324.0,
                    48.0,
                    scale,
                    brand::SURFACE_CARD,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    48.0,
                    path_y + 16.0,
                    small_scale,
                    &tail(&self.directory_label, 42),
                    brand::TEXT,
                );
                responsive_panel(
                    frame,
                    width,
                    height,
                    38.0,
                    button_y,
                    324.0,
                    button_height,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    button_y + (button_height - 16.0) / 2.0,
                    small_scale,
                    "Atualizar biblioteca",
                    brand::TEXT,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    200.0,
                    formats_y,
                    small_scale,
                    formats,
                    brand::TEXT_MUTED,
                );
            } else {
                let row_height = 58.0;
                let visible = ((logical_height - 350.0).max(row_height) / row_height)
                    .floor()
                    .max(1.0) as usize;
                for (row, entry) in self
                    .filtered_entries()
                    .into_iter()
                    .enumerate()
                    .skip(self.first_visible)
                    .take(visible)
                {
                    let y = 250.0 + (row - self.first_visible) as f32 * row_height;
                    responsive_panel(
                        frame,
                        width,
                        height,
                        20.0,
                        y,
                        360.0,
                        50.0,
                        scale,
                        if row == self.selected {
                            brand::SURFACE_SELECTED
                        } else {
                            brand::SURFACE_PANEL
                        },
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        30.0,
                        y + 7.0,
                        46.0,
                        36.0,
                        scale,
                        brand::SURFACE_CARD,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        36.0,
                        y + 19.0,
                        small_scale,
                        "3DS",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        88.0,
                        y + 17.0,
                        small_scale,
                        &truncate(&entry.title, 30),
                        brand::TEXT,
                    );
                    let extension = entry
                        .path
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("3ds");
                    responsive_text(
                        frame,
                        width,
                        height,
                        330.0,
                        y + 18.0,
                        small_scale,
                        &extension.to_ascii_lowercase(),
                        brand::ACCENT_GREEN_LIGHT,
                    );
                }
            }
        }

        if let Some(status) = &self.status {
            responsive_text(
                frame,
                width,
                height,
                22.0,
                (logical_height - 62.0).max(0.0),
                small_scale,
                &truncate(status, 52),
                brand::ACCENT_RED_LIGHT,
            );
        }
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            (logical_height - 36.0).max(0.0),
            400.0,
            36.0,
            scale,
            brand::SURFACE_HEADER,
        );
        responsive_text(
            frame,
            width,
            height,
            22.0,
            (logical_height - 22.0).max(0.0),
            small_scale,
            "Aceris  |  Rust  |  Seus arquivos, suas regras",
            brand::TEXT_MUTED,
        );
    }

    fn handle_touch_keyboard_tap(&mut self, x: f32, y: f32, logical_height: f32) -> bool {
        let top = search_keyboard_top(logical_height);
        if !(128.0..970.0).contains(&x) || y < top || y >= top + 174.0 {
            return false;
        }

        let rows = [
            ("qwertyuiop", 222.0),
            ("asdfghjkl", 255.0),
            (
                if self.scan_path_input_focused {
                    "zxcvbnm/."
                } else {
                    "zxcvbnm"
                },
                324.0,
            ),
        ];
        for (row, (keys, start_x)) in rows.iter().enumerate() {
            let row_top = top + 8.0 + row as f32 * 40.0;
            if (row_top..row_top + 34.0).contains(&y) && x >= *start_x {
                let offset = x - *start_x;
                let column = (offset / 66.0).floor() as usize;
                if offset - column as f32 * 66.0 < 58.0 {
                    if let Some(character) = keys.chars().nth(column) {
                        self.input_search_char(character);
                    }
                    return true;
                }
            }
        }

        let action_top = top + 128.0;
        if (action_top..action_top + 34.0).contains(&y) {
            if (152.0..332.0).contains(&x) {
                self.input_search_char(' ');
            } else if (340.0..480.0).contains(&x) {
                self.backspace_search();
            } else if (488.0..628.0).contains(&x) {
                self.clear_search();
            } else if (636.0..776.0).contains(&x) {
                self.finish_search();
            }
        }
        true
    }

    fn render_touch_keyboard(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        text_scale: usize,
    ) {
        let top = search_keyboard_top(logical_height);
        responsive_panel(
            frame,
            width,
            height,
            128.0,
            top,
            842.0,
            174.0,
            scale,
            brand::SURFACE_PANEL,
        );
        if self.scan_path_input_focused {
            responsive_text(
                frame,
                width,
                height,
                145.0,
                top - 22.0,
                text_scale,
                &truncate(&self.search_query, 90),
                brand::ACCENT_GREEN_LIGHT,
            );
        }
        let rows = [
            ("qwertyuiop", 222.0),
            ("asdfghjkl", 255.0),
            (
                if self.scan_path_input_focused {
                    "zxcvbnm/."
                } else {
                    "zxcvbnm"
                },
                324.0,
            ),
        ];
        for (row, (keys, start_x)) in rows.iter().enumerate() {
            let y = top + 8.0 + row as f32 * 40.0;
            for (column, character) in keys.chars().enumerate() {
                let x = *start_x + column as f32 * 66.0;
                responsive_panel(
                    frame,
                    width,
                    height,
                    x,
                    y,
                    58.0,
                    34.0,
                    scale,
                    brand::SURFACE_RAISED,
                );
                let label = character.to_ascii_uppercase().to_string();
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    x + 29.0,
                    y + 9.0,
                    text_scale,
                    &label,
                    brand::TEXT,
                );
            }
        }
        for (x, key_width, label) in [
            (152.0, 180.0, "ESPAÇO"),
            (340.0, 140.0, "APAGAR"),
            (488.0, 140.0, "LIMPAR"),
            (636.0, 140.0, "OK"),
        ] {
            responsive_panel(
                frame,
                width,
                height,
                x,
                top + 128.0,
                key_width,
                34.0,
                scale,
                brand::SURFACE_SELECTED,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                x + key_width * 0.5,
                top + 137.0,
                text_scale,
                label,
                brand::TEXT,
            );
        }
    }

    /// Home dashboard following the supplied console concept: fixed vertical rail,
    /// centered selected-title identity, portrait covers and a compact command strip.
    /// Composes the shared console-style Home from the live library model.
    ///
    /// Cover bytes are borrowed from the cache, so rendering does not allocate
    /// or clone image data on the frame path. Desktop and Android use this
    /// same renderer through Library::render_responsive_into_with_background.
    fn render_console_ui_home(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        self.render_console_background(frame, width, height, scale, logical_height, background);

        let entries = self.home_entries();
        let visible_cards = super::console_ui::geometry::VISIBLE_CARDS;
        let target_first = self.home_first_visible_for_count(entries.len(), visible_cards);
        let max_first = entries.len().saturating_sub(visible_cards) as f32;
        let (camera, focus_position) =
            self.step_shelf_animation(target_first as f32, self.selected as f32);
        // Soft overscroll so a drag past either end resists instead of stopping dead.
        let camera = camera.clamp(-0.3, max_first + 0.3);
        let window_start = (camera.floor().max(0.0) as usize).saturating_sub(1);
        let first_visible = window_start;
        let visible_entries = entries.iter().skip(window_start).take(visible_cards + 3);
        let mut cards = Vec::with_capacity(visible_entries.len().max(1));
        for entry in visible_entries {
            let extension = entry
                .path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("3ds")
                .to_ascii_uppercase();
            let icon =
                self.cover_images
                    .get(&entry.path)
                    .map(|cover| super::console_ui::CardImage {
                        width: cover.width,
                        height: cover.height,
                        pixels_rgba8: &cover.pixels_rgba8,
                    });
            cards.push(super::console_ui::CardContent::Game {
                title: &entry.title,
                extension,
                icon,
                favorite: self.is_favorite(entry),
            });
        }
        if cards.is_empty() {
            cards.push(super::console_ui::CardContent::Import);
        }

        let selected_entry = entries.get(self.selected).copied();
        let selected_card = self.selected.saturating_sub(first_visible);
        let header_meta = selected_entry.map_or_else(String::new, |entry| {
            let extension = entry
                .path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("3ds")
                .to_ascii_uppercase();
            if self.is_recent(entry) {
                format!(
                    ".{extension}  •  {}",
                    self.ui_text(
                        "JOGADO RECENTEMENTE",
                        "RECENTLY PLAYED",
                        "JUGADO RECIENTEMENTE"
                    )
                )
            } else if self.is_favorite(entry) {
                format!(
                    ".{extension}  •  {}",
                    self.ui_text("FAVORITO", "FAVORITE", "FAVORITO")
                )
            } else {
                format!(".{extension}")
            }
        });

        let rail_active = Self::console_navigation_slot_for_page(self.page);
        let rail = super::console_ui::RailState {
            active: Some(rail_active),
            focused: (self.home_focus == HomeFocus::Navigation)
                .then_some(self.home_navigation_selected),
        };
        let input = self.input_method;
        let hints = self.home_hint_set();
        let status = super::console_ui::SystemStatus {
            clock: None,
            battery: None,
        };
        let selected_visible = selected_entry.is_some() && selected_card < cards.len();
        let view = super::console_ui::HomeView {
            cards,
            first_visible: 0,
            focused_card: (self.home_focus == HomeFocus::Games && selected_visible)
                .then_some(selected_card),
            header_card: selected_visible.then_some(selected_card),
            header_meta,
            rail,
            hints,
            focused_hint: (self.home_focus == HomeFocus::Actions)
                .then_some(self.home_action_selected.min(3)),
            input,
            status: &status,
            message: self.status.as_deref(),
            show_status_bar: self.ui_preferences.status_bar_visible,
            show_hints: self.ui_preferences.hints_visible,
            scroll: Some(camera - first_visible as f32),
            focus_position: focus_position - first_visible as f32,
            entrance: self.page_entrance(),
        };
        let mut canvas =
            super::console_ui::Canvas::new(frame, width as usize, height as usize, scale);
        canvas.accent = self.ui_preferences.accent.rgb();
        super::console_ui::render_home_on_background(&mut canvas, &view);
    }

    #[allow(dead_code)]
    fn render_console_home(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        let title_scale = ui::typography_scale(ui::TypographyRole::Display, scale).min(4);
        let body_scale = ui::typography_scale(ui::TypographyRole::Body, scale);
        let label_scale = ui::typography_scale(ui::TypographyRole::Caption, scale);
        let home_entries = self.home_entries();
        let center_x = (ui::home::SIDEBAR_WIDTH + 1000.0) * 0.5;

        self.render_console_background(frame, width, height, scale, logical_height, background);
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            0.0,
            ui::home::SIDEBAR_WIDTH,
            logical_height,
            scale,
            self.theme_color(brand::SURFACE_HEADER),
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            ui::home::SIDEBAR_WIDTH - 1.0,
            0.0,
            1.0,
            logical_height,
            scale,
            self.theme_color(brand::BORDER),
        );

        // Aceris mark at the top of the rail.
        responsive_rounded_fill(
            frame,
            width as usize,
            height as usize,
            ui::home::SIDEBAR_BRAND_CENTER_X - 23.0,
            ui::home::SIDEBAR_BRAND_CENTER_Y - 23.0,
            46.0,
            46.0,
            scale,
            23.0,
            brand::ACCENT_RED,
        );
        render_console_nav_icon(
            frame,
            width,
            height,
            scale,
            ui::home::SIDEBAR_BRAND_CENTER_X,
            ui::home::SIDEBAR_BRAND_CENTER_Y,
            8,
            brand::TEXT,
        );

        let nav_pages = [
            Some(LibraryPage::Home),
            Some(LibraryPage::Games),
            None,
            Some(LibraryPage::Favorites),
            Some(LibraryPage::Settings),
        ];
        for (slot, page) in nav_pages.into_iter().enumerate() {
            let center_y = ui::home::sidebar_item_center_y(slot, logical_height);
            let selected = page == Some(self.page);
            let focused =
                self.home_focus == HomeFocus::Navigation && self.home_navigation_selected == slot;
            if selected || focused {
                responsive_rounded_fill(
                    frame,
                    width as usize,
                    height as usize,
                    ui::home::SIDEBAR_BRAND_CENTER_X - 22.0,
                    center_y - 22.0,
                    44.0,
                    44.0,
                    scale,
                    22.0,
                    if selected {
                        brand::ACCENT_RED
                    } else {
                        brand::SURFACE_SELECTED
                    },
                );
                if focused && !selected {
                    responsive_rounded_fill(
                        frame,
                        width as usize,
                        height as usize,
                        ui::home::SIDEBAR_BRAND_CENTER_X - 24.0,
                        center_y - 24.0,
                        48.0,
                        48.0,
                        scale,
                        24.0,
                        brand::ACCENT_RED_LIGHT,
                    );
                    responsive_rounded_fill(
                        frame,
                        width as usize,
                        height as usize,
                        ui::home::SIDEBAR_BRAND_CENTER_X - 21.0,
                        center_y - 21.0,
                        42.0,
                        42.0,
                        scale,
                        21.0,
                        brand::SURFACE_SELECTED,
                    );
                }
                if focused && selected {
                    responsive_circle_outline(
                        frame,
                        width,
                        height,
                        ui::home::SIDEBAR_BRAND_CENTER_X,
                        center_y,
                        25.0,
                        2.2,
                        scale,
                        brand::ACCENT_RED_LIGHT,
                    );
                }
            } else {
                responsive_rounded_fill(
                    frame,
                    width as usize,
                    height as usize,
                    ui::home::SIDEBAR_BRAND_CENTER_X - 21.0,
                    center_y - 21.0,
                    42.0,
                    42.0,
                    scale,
                    21.0,
                    self.theme_color(brand::SURFACE_RAISED),
                );
            }
            render_console_nav_icon(
                frame,
                width,
                height,
                scale,
                ui::home::SIDEBAR_BRAND_CENTER_X,
                center_y,
                slot,
                if selected || focused {
                    brand::TEXT
                } else {
                    brand::TEXT_MUTED
                },
            );
        }

        // The power glyph is a host hint, not an invented process action.
        let power_y = ui::home::sidebar_power_center_y(logical_height);
        responsive_rounded_fill(
            frame,
            width as usize,
            height as usize,
            ui::home::SIDEBAR_BRAND_CENTER_X - 21.0,
            power_y - 21.0,
            42.0,
            42.0,
            scale,
            21.0,
            self.theme_color(brand::SURFACE_RAISED),
        );
        render_console_nav_icon(
            frame,
            width,
            height,
            scale,
            ui::home::SIDEBAR_BRAND_CENTER_X,
            power_y,
            7,
            brand::TEXT_MUTED,
        );

        if let Some(entry) = self.selected_entry() {
            // The selected game gets a dedicated identity panel, with its
            // original title wrapped rather than silently shortened.
            let hero_x = ui::home::SIDEBAR_WIDTH + 20.0;
            let hero_width = 176.0;
            let hero_height = 148.0;
            let details_x = hero_x + hero_width + 20.0;
            let details_width = (1000.0 - details_x - 24.0).max(1.0);
            let info_center_x = details_x + details_width * 0.5;
            responsive_panel(
                frame,
                width,
                height,
                details_x,
                18.0,
                details_width,
                148.0,
                scale,
                self.theme_color(brand::SURFACE_PANEL),
            );
            responsive_fill(
                frame,
                width as usize,
                height as usize,
                details_x,
                30.0,
                3.0,
                124.0,
                scale,
                brand::ACCENT_RED_LIGHT,
            );
            render_cover_art(
                frame,
                width,
                height,
                scale,
                hero_x,
                18.0,
                hero_width,
                hero_height,
                entry,
                self.cover_images.get(&entry.path),
                label_scale,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                info_center_x,
                42.0,
                label_scale,
                self.ui_text("JOGO SELECIONADO", "SELECTED GAME", "JUEGO SELECCIONADO"),
                brand::TEXT_MUTED,
            );
            responsive_text_wrapped_centered(
                frame,
                width,
                height,
                info_center_x,
                67.0,
                title_scale.min(3),
                &entry.title,
                (details_width - 44.0).max(1.0),
                2,
                29.0,
                brand::TEXT,
            );
            let extension = entry
                .path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("3ds");
            let state = if self.is_recent(entry) {
                self.ui_text("CONTINUAR JOGANDO", "CONTINUE PLAYING", "SEGUIR JUGANDO")
            } else if self.is_favorite(entry) {
                self.ui_text("FAVORITO", "FAVORITE", "FAVORITO")
            } else {
                self.ui_text("NA BIBLIOTECA", "IN LIBRARY", "EN LA BIBLIOTECA")
            };
            responsive_text_centered(
                frame,
                width,
                height,
                info_center_x,
                140.0,
                label_scale,
                &format!("3DS  ·  .{}  ·  {}", extension.to_ascii_uppercase(), state),
                brand::TEXT_MUTED,
            );
        } else {
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                center_x - 28.0,
                22.0,
                56.0,
                56.0,
                scale,
                28.0,
                brand::SURFACE_SELECTED,
            );
            render_console_nav_icon(frame, width, height, scale, center_x, 50.0, 8, brand::TEXT);
            responsive_text_centered(
                frame,
                width,
                height,
                center_x,
                105.0,
                title_scale,
                self.ui_text("SUA BIBLIOTECA", "YOUR LIBRARY", "TU BIBLIOTECA"),
                brand::TEXT,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                center_x,
                137.0,
                body_scale,
                self.ui_text(
                    "Importe uma pasta para começar",
                    "Add a folder to get started",
                    "Añade una carpeta para comenzar",
                ),
                brand::TEXT_MUTED,
            );
        }

        let carousel_top = ui::home::carousel_top(logical_height);
        let card_height = ui::home::game_card_height(logical_height);
        if home_entries.is_empty() {
            render_console_empty_card(
                frame,
                width,
                height,
                scale,
                ui::home::CAROUSEL_X,
                carousel_top,
                ui::home::GAME_CARD_WIDTH,
                card_height,
                label_scale,
            );
        } else {
            let first_visible = self.home_first_visible(ui::home::VISIBLE_GAME_CARDS);
            for (slot, entry) in home_entries
                .iter()
                .skip(first_visible)
                .take(ui::home::VISIBLE_GAME_CARDS)
                .enumerate()
            {
                let index = first_visible + slot;
                let card_x = ui::home::CAROUSEL_X + slot as f32 * ui::home::GAME_CARD_STEP;
                render_console_game_card(
                    frame,
                    width,
                    height,
                    scale,
                    card_x,
                    carousel_top,
                    ui::home::GAME_CARD_WIDTH,
                    card_height,
                    entry,
                    self.cover_images.get(&entry.path),
                    index == self.selected && self.home_focus == HomeFocus::Games,
                    self.is_favorite(entry),
                    self.is_recent(entry),
                    title_scale,
                    label_scale,
                );
            }
        }

        let command_y = ui::home::command_bar_top(logical_height) + 13.0;
        let command_items = [
            (
                500.0,
                "A",
                if home_entries.is_empty() {
                    self.ui_text("IMPORTAR", "IMPORT", "IMPORTAR")
                } else if self
                    .selected_entry()
                    .is_some_and(|entry| self.is_recent(entry))
                {
                    self.ui_text("CONTINUAR", "CONTINUE", "CONTINUAR")
                } else {
                    self.ui_text("JOGAR", "PLAY", "JUGAR")
                },
                0usize,
                118.0,
            ),
            (
                640.0,
                "X",
                if self
                    .selected_entry()
                    .is_some_and(|entry| self.is_favorite(entry))
                {
                    self.ui_text("DESFAVORITAR", "REMOVE FAVORITE", "QUITAR FAVORITO")
                } else {
                    self.ui_text("FAVORITO", "FAVORITE", "FAVORITO")
                },
                1usize,
                132.0,
            ),
            (
                788.0,
                "+",
                self.ui_text("OPÇÕES", "OPTIONS", "OPCIONES"),
                2usize,
                112.0,
            ),
            (
                914.0,
                "−",
                if self.view_mode == LibraryViewMode::Grid {
                    self.ui_text("LISTA", "LIST", "LISTA")
                } else {
                    self.ui_text("GRADE", "GRID", "CUADRÍCULA")
                },
                3usize,
                96.0,
            ),
        ];
        for (x, key, label, slot, group_width) in command_items {
            render_console_hint(
                frame,
                width,
                height,
                scale,
                x,
                command_y,
                key,
                label,
                group_width,
                self.home_focus == HomeFocus::Actions && self.home_action_selected == slot,
                label_scale,
            );
        }
    }

    /// Activates the current console collection focus (rail, game or command).
    pub fn activate_console_collection_selection(&mut self) -> ClickResult {
        if !self.is_console_collection_page() {
            return ClickResult::Ignored;
        }
        match self.home_focus {
            HomeFocus::Games => {
                if self.selected_entry().is_some() {
                    ClickResult::Activated
                } else {
                    ClickResult::Ignored
                }
            }
            HomeFocus::Navigation => {
                match self.home_navigation_selected {
                    0 => self.select_page(LibraryPage::Home),
                    1 => self.select_page(LibraryPage::Games),
                    2 => self.request_folder_picker(),
                    3 => self.select_page(LibraryPage::Favorites),
                    4 => self.select_page(LibraryPage::Settings),
                    _ => {}
                }
                ClickResult::Ignored
            }
            HomeFocus::Actions => match self.home_action_selected {
                0 if self.selected_entry().is_some() => ClickResult::Activated,
                0 => {
                    self.request_folder_picker();
                    ClickResult::Ignored
                }
                1 => {
                    self.toggle_selected_favorite();
                    ClickResult::Ignored
                }
                2 => {
                    self.select_page(LibraryPage::Settings);
                    ClickResult::Ignored
                }
                3 => {
                    self.toggle_view_mode();
                    ClickResult::Ignored
                }
                _ => ClickResult::Ignored,
            },
        }
    }

    fn console_collection_first_visible(&self, visible_items: usize) -> usize {
        let count = self.filtered_entries().len();
        if count <= visible_items {
            return 0;
        }

        let visible_items = visible_items.max(ui::library::GRID_COLUMNS);
        let mut first_visible = self.first_visible.min(count - visible_items);
        if self.selected < first_visible {
            first_visible = (self.selected / ui::library::GRID_COLUMNS) * ui::library::GRID_COLUMNS;
        } else if self.selected >= first_visible + visible_items {
            let needed = self.selected + 1 - visible_items;
            first_visible = needed.div_ceil(ui::library::GRID_COLUMNS) * ui::library::GRID_COLUMNS;
        }
        first_visible.min(count - visible_items)
    }

    /// Shared console collection view for Games, Favorites, Recent and Homebrew.
    /// Bottom action hints shared by the Home and the collection pages, so
    /// rendering and hit-testing always agree on labels (and therefore widths).
    fn console_action_hints(
        &self,
        can_play: bool,
        recent: bool,
        favorite: bool,
    ) -> Vec<super::console_ui::Hint> {
        use super::console_ui::{Hint, HintAction};
        vec![
            Hint::new(
                HintAction::Confirm,
                if !can_play {
                    self.ui_text("Importar", "Import", "Importar")
                } else if recent {
                    self.ui_text("Continuar", "Continue", "Continuar")
                } else {
                    self.ui_text("Jogar", "Play", "Jugar")
                },
            ),
            Hint::new(
                HintAction::Favorite,
                if favorite {
                    self.ui_text("Desfavoritar", "Unfavorite", "Quitar favorito")
                } else {
                    self.ui_text("Favorito", "Favorite", "Favorito")
                },
            ),
            Hint::new(
                HintAction::Options,
                self.ui_text("Ajustes", "Settings", "Ajustes"),
            ),
            Hint::new(
                HintAction::View,
                if self.view_mode == LibraryViewMode::Grid {
                    self.ui_text("Lista", "List", "Lista")
                } else {
                    self.ui_text("Grade", "Grid", "Cuadrícula")
                },
            ),
        ]
    }

    fn home_hint_set(&self) -> Vec<super::console_ui::Hint> {
        use super::console_ui::{Hint, HintAction};
        vec![
            Hint::new(HintAction::Confirm, self.ui_text("Jogar", "Play", "Jugar")),
            Hint::new(
                HintAction::Favorite,
                self.ui_text("Favorito", "Favorite", "Favorito"),
            ),
            Hint::new(
                HintAction::Options,
                self.ui_text("Configurações", "Settings", "Ajustes"),
            ),
            Hint::new(
                HintAction::View,
                self.ui_text("Visualizar", "View", "Vista"),
            ),
        ]
    }

    fn collection_hints(&self) -> Vec<super::console_ui::Hint> {
        let entries = self.filtered_entries();
        let selected = entries.get(self.selected).copied();
        self.console_action_hints(
            selected.is_some(),
            selected.is_some_and(|entry| self.is_recent(entry)),
            selected.is_some_and(|entry| self.is_favorite(entry)),
        )
    }

    fn collection_item<'a>(&'a self, entry: &'a Entry) -> super::console_ui::CollectionItem<'a> {
        use super::console_ui as cui;
        let extension = entry
            .path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("3ds")
            .to_ascii_uppercase();
        cui::CollectionItem {
            title: &entry.title,
            extension,
            icon: self
                .cover_images
                .get(&entry.path)
                .map(|cover| cui::CardImage {
                    width: cover.width,
                    height: cover.height,
                    pixels_rgba8: &cover.pixels_rgba8,
                }),
            favorite: self.is_favorite(entry),
            recent: self.is_recent(entry),
        }
    }

    fn render_console_collection(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        use super::console_ui as cui;
        let entries = self.filtered_entries();
        let selected_entry = entries.get(self.selected).copied();
        let command_top = ui::home::command_bar_top(logical_height);
        let visible_rows = ((command_top - ui::library::GRID_TOP + ui::library::GRID_GAP_Y)
            / ui::library::GRID_STEP_Y)
            .floor()
            .max(1.0) as usize;
        let visible_items = visible_rows * ui::library::GRID_COLUMNS;
        let grid_mode = self.view_mode == LibraryViewMode::Grid;

        self.render_console_background(frame, width, height, scale, logical_height, background);

        let (page_title, page_subtitle) = match self.page {
            LibraryPage::Games => (
                self.ui_text("Jogos", "Games", "Juegos"),
                self.ui_text(
                    "Sua coleção completa",
                    "Your full collection",
                    "Tu colección completa",
                ),
            ),
            LibraryPage::Favorites => (
                self.ui_text("Favoritos", "Favorites", "Favoritos"),
                self.ui_text(
                    "Seus jogos favoritos",
                    "Your favorite games",
                    "Tus juegos favoritos",
                ),
            ),
            LibraryPage::Recent => (
                self.ui_text("Recentes", "Recent", "Recientes"),
                self.ui_text(
                    "Continue de onde parou",
                    "Pick up where you left off",
                    "Continúa donde lo dejaste",
                ),
            ),
            LibraryPage::Homebrew => (
                self.ui_text("Homebrew", "Homebrew", "Homebrew"),
                self.ui_text(
                    "Aplicativos e criações da comunidade",
                    "Community apps and creations",
                    "Aplicaciones y creaciones de la comunidad",
                ),
            ),
            LibraryPage::Home | LibraryPage::Settings => (
                self.ui_text("Biblioteca", "Library", "Biblioteca"),
                self.ui_text("Sua coleção", "Your collection", "Tu colección"),
            ),
        };

        let (first_index, window) = if grid_mode {
            (
                self.console_collection_first_visible(visible_items),
                visible_items,
            )
        } else {
            let row_step = 54.0;
            let row_height = 48.0;
            let rows = ((command_top - ui::library::GRID_TOP - row_height + 8.0) / row_step)
                .floor()
                .max(1.0) as usize;
            (
                self.first_visible.min(entries.len().saturating_sub(1)),
                rows,
            )
        };
        let items: Vec<_> = entries
            .iter()
            .skip(first_index)
            .take(window)
            .map(|entry| self.collection_item(entry))
            .collect();
        let selected_slot = self
            .selected
            .checked_sub(first_index)
            .filter(|slot| *slot < items.len() && !entries.is_empty());

        let empty = entries.is_empty().then(|| {
            let (title, subtitle) = match self.page {
                LibraryPage::Favorites => (
                    self.ui_text(
                        "Ainda não há favoritos",
                        "No favorites yet",
                        "Aún no hay favoritos",
                    ),
                    self.ui_text(
                        "Use X em um jogo para adicioná-lo aos favoritos.",
                        "Press X on a game to add it to favorites.",
                        "Pulsa X en un juego para añadirlo a favoritos.",
                    ),
                ),
                LibraryPage::Recent => (
                    self.ui_text(
                        "Nenhum jogo recente",
                        "No recent games",
                        "No hay juegos recientes",
                    ),
                    self.ui_text(
                        "Os jogos iniciados aparecerão aqui.",
                        "Games you launch will appear here.",
                        "Los juegos que inicies aparecerán aquí.",
                    ),
                ),
                LibraryPage::Homebrew => (
                    self.ui_text(
                        "Nenhum homebrew encontrado",
                        "No homebrew found",
                        "No se encontró homebrew",
                    ),
                    self.ui_text(
                        "Adicione arquivos .3dsx à biblioteca.",
                        "Add .3dsx files to your library.",
                        "Añade archivos .3dsx a tu biblioteca.",
                    ),
                ),
                _ if !self.search_query.is_empty() => (
                    self.ui_text(
                        "Nenhum resultado encontrado",
                        "No results found",
                        "No se encontraron resultados",
                    ),
                    self.ui_text(
                        "Altere a busca ou limpe os filtros.",
                        "Change your search or clear the filters.",
                        "Cambia la búsqueda o borra los filtros.",
                    ),
                ),
                _ => (
                    self.ui_text(
                        "Sua biblioteca está vazia",
                        "Your library is empty",
                        "Tu biblioteca está vacía",
                    ),
                    self.ui_text(
                        "Importe uma pasta para adicionar seus jogos.",
                        "Add a folder to import your games.",
                        "Añade una carpeta para importar tus juegos.",
                    ),
                ),
            };
            let action =
                (self.page == LibraryPage::Games && self.search_query.is_empty()).then(|| {
                    self.ui_text("Importar pasta", "Add folder", "Importar carpeta")
                        .to_string()
                });
            (title.to_string(), subtitle.to_string(), action)
        });

        let detail = selected_entry.map(|entry| {
            let item = self.collection_item(entry);
            let status = if self.is_recent(entry) {
                self.ui_text(
                    "Jogado recentemente",
                    "Played recently",
                    "Jugado recientemente",
                )
            } else if self.is_favorite(entry) {
                self.ui_text("Nos favoritos", "In favorites", "En favoritos")
            } else {
                self.ui_text("Na sua biblioteca", "In your library", "En tu biblioteca")
            };
            cui::CollectionDetail {
                meta: format!(".{}  ·  Nintendo 3DS", item.extension),
                status: status.to_string(),
                play_label: if self.is_recent(entry) {
                    self.ui_text("Continuar", "Continue", "Continuar")
                } else {
                    self.ui_text("Iniciar jogo", "Start game", "Iniciar juego")
                }
                .to_string(),
                favorite_label: if self.is_favorite(entry) {
                    self.ui_text("Remover favorito", "Remove favorite", "Quitar favorito")
                } else {
                    self.ui_text(
                        "Adicionar aos favoritos",
                        "Add to favorites",
                        "Añadir a favoritos",
                    )
                }
                .to_string(),
                item,
            }
        });

        let tab = |page: LibraryPage, label: &str| (label.to_string(), self.page == page);
        let status = cui::SystemStatus {
            clock: None,
            battery: None,
        };
        let hints = self.collection_hints();
        let view = cui::CollectionView {
            title: page_title.to_string(),
            subtitle: page_subtitle.to_string(),
            count_label: format!(
                "{} {}",
                entries.len(),
                self.ui_text("títulos", "titles", "títulos")
            ),
            tabs: vec![
                tab(LibraryPage::Games, self.ui_text("Jogos", "Games", "Juegos")),
                tab(
                    LibraryPage::Recent,
                    self.ui_text("Recentes", "Recent", "Recientes"),
                ),
                tab(LibraryPage::Homebrew, "Homebrew"),
            ],
            search_label: if self.search_query.is_empty() {
                self.ui_text("Buscar jogo", "Search games", "Buscar juegos")
                    .to_string()
            } else {
                self.search_query.clone()
            },
            search_focused: self.search_focused,
            search_has_text: !self.search_query.is_empty(),
            filter_label: sentence_case(self.format_filter.label()),
            view_label: if grid_mode {
                self.ui_text("Grade", "Grid", "Cuadrícula")
            } else {
                self.ui_text("Lista", "List", "Lista")
            }
            .to_string(),
            sort_label: if self.sort_descending {
                "Z–A"
            } else {
                "A–Z"
            }
            .to_string(),
            grid_mode,
            items,
            first_index,
            selected: selected_slot,
            empty,
            detail,
            detail_placeholder: self
                .ui_text("Selecione um jogo", "Select a game", "Selecciona un juego")
                .to_string(),
            rail: cui::RailState {
                active: Some(Self::console_navigation_slot_for_page(self.page)),
                focused: (self.home_focus == HomeFocus::Navigation)
                    .then_some(self.home_navigation_selected),
            },
            hints,
            focused_hint: (self.home_focus == HomeFocus::Actions)
                .then_some(self.home_action_selected.min(3)),
            input: self.input_method,
            status: &status,
            message: self.status.as_deref(),
            show_status_bar: self.ui_preferences.status_bar_visible,
            show_hints: self.ui_preferences.hints_visible,
            entrance: self.page_entrance(),
        };
        let mut canvas = cui::Canvas::new(frame, width as usize, height as usize, scale);
        canvas.accent = self.ui_preferences.accent.rgb();
        cui::render_collection_on_background(&mut canvas, &view);
    }

    fn render_console_settings(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        use super::console_ui::{self as cu, Icon, SettingsRow as Row, SettingsTab as Tab};
        self.render_console_background(frame, width, height, scale, logical_height, background);

        let t = |pt: &'static str, en: &'static str, es: &'static str| {
            self.ui_text(pt, en, es).to_string()
        };
        let tabs = vec![
            Tab {
                icon: Icon::Games,
                label: t("Biblioteca", "Library", "Biblioteca"),
                detail: t("Pastas e jogos", "Folders and games", "Carpetas y juegos"),
            },
            Tab {
                icon: Icon::Gauge,
                label: t("Desempenho", "Performance", "Rendimiento"),
                detail: t(
                    "Execução e resposta",
                    "Runtime and response",
                    "Ejecución y respuesta",
                ),
            },
            Tab {
                icon: Icon::Gamepad,
                label: t("Controles", "Controls", "Controles"),
                detail: t("Entradas e toque", "Input and touch", "Entrada y táctil"),
            },
            Tab {
                icon: Icon::Speaker,
                label: t("Áudio", "Audio", "Audio"),
                detail: t("Volume e som", "Volume and sound", "Volumen y sonido"),
            },
            Tab {
                icon: Icon::Palette,
                label: t("Personalização", "Personalization", "Personalización"),
                detail: t(
                    "Idioma, tema e fundo",
                    "Language, theme and background",
                    "Idioma, tema y fondo",
                ),
            },
        ];
        let active_tab = SettingsSection::ALL
            .iter()
            .position(|section| *section == self.settings_section)
            .unwrap_or(0);
        let rows: Vec<Row> = self
            .settings_rows()
            .into_iter()
            .map(|row| Row {
                group: Self::setting_group_caption(row.id).map(|(pt, en, es)| t(pt, en, es)),
                label: row.label,
                detail: row.detail,
                value: row.value,
                enabled: row.enabled,
            })
            .collect();
        let (section_title, section_detail) = (
            tabs[active_tab].label.clone(),
            tabs[active_tab].detail.clone(),
        );
        let rail = cu::RailState {
            active: Some(Self::console_navigation_slot_for_page(self.page)),
            focused: None,
        };
        let hints = vec![
            cu::Hint::new(
                cu::HintAction::Confirm,
                t("Selecionar", "Select", "Seleccionar"),
            ),
            cu::Hint::new(cu::HintAction::Back, t("Voltar", "Back", "Volver")),
        ];
        let status = cu::SystemStatus {
            clock: None,
            battery: None,
        };
        let view = cu::SettingsView {
            title: t("Ajustes", "Settings", "Ajustes"),
            tabs,
            active_tab,
            tabs_focused: !self.settings_controls_focused,
            section_title,
            section_detail,
            rows,
            selected_row: self.settings_control_selected,
            footer: self.status.clone(),
            rail,
            hints,
            input: self.input_method,
            status: &status,
            show_status_bar: self.ui_preferences.status_bar_visible,
            show_hints: self.ui_preferences.hints_visible,
            entrance: self.page_entrance(),
            section_entrance: self.section_entrance(),
        };
        let mut canvas = cu::Canvas::new(frame, width as usize, height as usize, scale);
        canvas.accent = self.ui_preferences.accent.rgb();
        cu::render_settings_on_background(&mut canvas, &view);
    }

    /// Visible settings rows (index plus rectangle) for the current selection.
    fn settings_row_slots(
        &self,
        logical_height: f32,
    ) -> Vec<super::console_ui::settings_geometry::RowSlot> {
        let headers: Vec<bool> = self
            .settings_rows()
            .iter()
            .map(|row| Self::setting_group_caption(row.id).is_some())
            .collect();
        super::console_ui::settings_geometry::layout(
            logical_height,
            &headers,
            self.settings_control_selected,
        )
    }

    /// Caption shown above the first row of each settings group, in the
    /// grouped-list manner of classic emulator option pages.
    fn setting_group_caption(id: SettingId) -> Option<(&'static str, &'static str, &'static str)> {
        Some(match id {
            SettingId::AddFolder => ("Pastas", "Folders", "Carpetas"),
            SettingId::ViewMode => ("Exibição", "Display", "Visualización"),
            SettingId::PerformanceMode => ("Execução", "Runtime", "Ejecución"),
            SettingId::SimulateHeadphones => {
                ("Som do console", "Console sound", "Sonido de la consola")
            }
            SettingId::VirtualControls => ("Toque", "Touch", "Táctil"),
            SettingId::Deadzone => ("Controle físico", "Physical controller", "Mando físico"),
            SettingId::Volume => ("Saída de som", "Sound output", "Salida de sonido"),
            SettingId::Language => ("Idioma", "Language", "Idioma"),
            SettingId::Theme => ("Aparência", "Appearance", "Apariencia"),
            SettingId::Motion => ("Movimento", "Motion", "Movimiento"),
            SettingId::StatusBar => ("Interface", "Interface", "Interfaz"),
            _ => return None,
        })
    }

    fn click_console_settings(&mut self, x: f32, y: f32, logical_height: f32) -> ClickResult {
        use super::console_ui::settings_geometry as g;
        if x < ui::home::SIDEBAR_WIDTH {
            if let Some(slot) = super::console_ui::geometry::rail_item_at(y, logical_height)
                .filter(|slot| *slot < ui::home::SIDEBAR_ITEM_COUNT)
            {
                match slot {
                    0 => self.select_page(LibraryPage::Home),
                    1 => self.select_page(LibraryPage::Games),
                    2 => self.request_folder_picker(),
                    3 => self.select_page(LibraryPage::Favorites),
                    4 => self.select_page(LibraryPage::Settings),
                    _ => {}
                }
            }
            return ClickResult::Ignored;
        }
        if let Some(index) = g::tab_at(x, y, SettingsSection::ALL.len()) {
            self.select_settings_section(SettingsSection::ALL[index]);
            return ClickResult::Ignored;
        }
        let hit = self
            .settings_row_slots(logical_height)
            .into_iter()
            .find(|slot| {
                let (rx, ry, rw, rh) = slot.rect;
                x >= rx && x < rx + rw && y >= ry && y < ry + rh
            });
        if let Some(slot) = hit {
            self.settings_controls_focused = true;
            self.settings_control_selected = slot.index;
            self.apply_settings_row(slot.index);
        }
        ClickResult::Ignored
    }

    fn render_landscape(
        &self,
        frame: &mut [u8],
        width: u32,
        height: u32,
        scale: f32,
        logical_height: f32,
        background: Option<&[u8]>,
    ) {
        let title_scale = ui::typography_scale(ui::TypographyRole::Display, scale);
        let text_scale = ui::typography_scale(ui::TypographyRole::Body, scale);
        let small_scale = ui::typography_scale(ui::TypographyRole::Caption, scale);
        let bottom = (logical_height - 18.0).max(400.0);
        let homebrew_count = self
            .entries
            .iter()
            .filter(|entry| {
                entry
                    .path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("3dsx"))
            })
            .count();
        let game_count = self.entries.len().saturating_sub(homebrew_count);
        let selected_entry = self.selected_entry();
        let home_entries = self.home_entries();

        if self.page == LibraryPage::Home {
            self.render_console_ui_home(frame, width, height, scale, logical_height, background);
            return;
        }
        if matches!(
            self.page,
            LibraryPage::Games
                | LibraryPage::Favorites
                | LibraryPage::Recent
                | LibraryPage::Homebrew
        ) {
            self.render_console_collection(frame, width, height, scale, logical_height, background);
            return;
        }
        if self.page == LibraryPage::Settings {
            self.render_console_settings(frame, width, height, scale, logical_height, background);
            return;
        }

        // Unified console-style top bar. Brand colours are consumed only from
        // aceris-common::brand; active and controller-focused states stay explicit.
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            0.0,
            1000.0,
            ui::chrome::HEADER_HEIGHT,
            scale,
            brand::SURFACE_HEADER,
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            ui::chrome::HEADER_HEIGHT - 2.0,
            1000.0,
            2.0,
            scale,
            brand::ACCENT_RED,
        );

        responsive_panel(
            frame,
            width,
            height,
            ui::chrome::BRAND_X,
            ui::chrome::HEADER_BUTTON_Y,
            ui::chrome::BRAND_WIDTH,
            ui::chrome::HEADER_BUTTON_HEIGHT,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            ui::chrome::BRAND_X + ui::chrome::BRAND_WIDTH * 0.5,
            26.0,
            title_scale,
            "ACERIS",
            brand::TEXT,
        );

        responsive_panel(
            frame,
            width,
            height,
            ui::chrome::HOME_X,
            ui::chrome::HEADER_BUTTON_Y,
            ui::chrome::HOME_WIDTH,
            ui::chrome::HEADER_BUTTON_HEIGHT,
            scale,
            if self.page == LibraryPage::Home {
                brand::SURFACE_SELECTED
            } else {
                brand::SURFACE_CARD
            },
        );
        responsive_text_centered(
            frame,
            width,
            height,
            ui::chrome::HOME_X + ui::chrome::HOME_WIDTH * 0.5,
            29.0,
            text_scale,
            "INÍCIO",
            brand::TEXT,
        );

        let navigation_items = [
            (
                LibraryPage::Recent,
                "RECENTES",
                ui::chrome::RECENT_X,
                ui::chrome::RECENT_WIDTH,
                0usize,
            ),
            (
                LibraryPage::Games,
                "JOGOS",
                ui::chrome::GAMES_X,
                ui::chrome::GAMES_WIDTH,
                1usize,
            ),
            (
                LibraryPage::Favorites,
                "FAVORITOS",
                ui::chrome::FAVORITES_X,
                ui::chrome::FAVORITES_WIDTH,
                2usize,
            ),
            (
                LibraryPage::Homebrew,
                "HOMEBREW",
                ui::chrome::HOMEBREW_X,
                ui::chrome::HOMEBREW_WIDTH,
                3usize,
            ),
            (
                LibraryPage::Settings,
                "AJUSTES",
                ui::chrome::SETTINGS_X,
                ui::chrome::SETTINGS_WIDTH,
                4usize,
            ),
        ];
        for (page, label, x, button_width, focus_slot) in navigation_items {
            let selected = self.page == page;
            let focused = self.page == LibraryPage::Home
                && self.home_focus == HomeFocus::Navigation
                && self.home_navigation_selected == focus_slot;
            let surface = if focused {
                brand::ACCENT_RED
            } else if selected {
                brand::SURFACE_SELECTED
            } else {
                brand::SURFACE_CARD
            };
            responsive_panel(
                frame,
                width,
                height,
                x,
                ui::chrome::HEADER_BUTTON_Y,
                button_width,
                ui::chrome::HEADER_BUTTON_HEIGHT,
                scale,
                surface,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                x + button_width * 0.5,
                29.0,
                text_scale,
                label,
                brand::TEXT,
            );
        }

        responsive_panel(
            frame,
            width,
            height,
            ui::chrome::IMPORT_X,
            ui::chrome::HEADER_BUTTON_Y,
            ui::chrome::IMPORT_WIDTH,
            ui::chrome::HEADER_BUTTON_HEIGHT,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            ui::chrome::IMPORT_X + ui::chrome::IMPORT_WIDTH * 0.5,
            29.0,
            text_scale,
            "IMPORTAR",
            brand::TEXT,
        );

        if self.page == LibraryPage::Home {
            // The featured panel is the primary action surface, like a console
            // dashboard: one clear game identity, concise metadata and actions.
            responsive_panel(
                frame,
                width,
                height,
                28.0,
                88.0,
                944.0,
                190.0,
                scale,
                brand::SURFACE_CARD,
            );
            if let Some(entry) = selected_entry {
                render_cover_art(
                    frame,
                    width,
                    height,
                    scale,
                    44.0,
                    100.0,
                    156.0,
                    156.0,
                    entry,
                    self.cover_images.get(&entry.path),
                    small_scale,
                );
                responsive_fill(
                    frame,
                    width as usize,
                    height as usize,
                    218.0,
                    104.0,
                    2.0,
                    148.0,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    242.0,
                    112.0,
                    small_scale,
                    if self.is_recent(entry) {
                        "CONTINUAR JOGANDO"
                    } else {
                        "JOGO EM DESTAQUE"
                    },
                    brand::ACCENT_GREEN_LIGHT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    242.0,
                    144.0,
                    title_scale,
                    &truncate(&entry.title, 44),
                    brand::TEXT,
                );
                let extension = entry
                    .path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("3ds");
                responsive_text(
                    frame,
                    width,
                    height,
                    244.0,
                    178.0,
                    small_scale,
                    &format!(
                        "NINTENDO 3DS  ·  .{}  ·  {}",
                        extension.to_ascii_uppercase(),
                        if self.is_favorite(entry) {
                            "FAVORITO"
                        } else {
                            "NA SUA BIBLIOTECA"
                        }
                    ),
                    brand::TEXT_MUTED,
                );
            } else {
                responsive_folder_icon(frame, width, height, 92.0, 142.0, scale);
                responsive_fill(
                    frame,
                    width as usize,
                    height as usize,
                    218.0,
                    104.0,
                    2.0,
                    148.0,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    242.0,
                    144.0,
                    title_scale,
                    "Sua biblioteca começa aqui",
                    brand::TEXT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    244.0,
                    178.0,
                    text_scale,
                    "Adicione uma pasta com seus jogos para começar.",
                    brand::TEXT_MUTED,
                );
            }

            let favorite_label = if selected_entry.is_some_and(|entry| self.is_favorite(entry)) {
                "REMOVER FAVORITO"
            } else {
                "ADICIONAR FAVORITO"
            };
            let play_label = if selected_entry.is_some_and(|entry| self.is_recent(entry)) {
                "CONTINUAR"
            } else {
                "JOGAR AGORA"
            };
            let home_actions = [
                (
                    220.0,
                    156.0,
                    if selected_entry.is_some() {
                        play_label
                    } else {
                        "IMPORTAR PASTA"
                    },
                    if selected_entry.is_some() {
                        brand::ACCENT_RED
                    } else {
                        brand::SURFACE_BUTTON
                    },
                ),
                (
                    388.0,
                    156.0,
                    favorite_label,
                    if selected_entry.is_some() {
                        brand::SURFACE_SELECTED
                    } else {
                        brand::SURFACE_BUTTON
                    },
                ),
                (556.0, 180.0, "ADICIONAR PASTA", brand::SURFACE_BUTTON),
                (748.0, 168.0, "ATUALIZAR", brand::SURFACE_BUTTON),
            ];
            for (slot, (x, button_width, label, color)) in home_actions.into_iter().enumerate() {
                if self.home_focus == HomeFocus::Actions && self.home_action_selected == slot {
                    responsive_panel(
                        frame,
                        width,
                        height,
                        x - 4.0,
                        216.0,
                        button_width + 8.0,
                        48.0,
                        scale,
                        brand::ACCENT_RED_LIGHT,
                    );
                }
                responsive_panel(
                    frame,
                    width,
                    height,
                    x,
                    220.0,
                    button_width,
                    40.0,
                    scale,
                    color,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    x + button_width * 0.5,
                    233.0,
                    small_scale,
                    label,
                    brand::TEXT,
                );
            }

            responsive_text(
                frame,
                width,
                height,
                28.0,
                294.0,
                text_scale,
                if self.recent_count() > 0 {
                    "JOGADOS RECENTEMENTE"
                } else {
                    "SUA COLEÇÃO"
                },
                brand::TEXT,
            );
            responsive_text(
                frame,
                width,
                height,
                846.0,
                295.0,
                small_scale,
                &format!("{} TÍTULO(S)", home_entries.len()),
                brand::TEXT_MUTED,
            );

            if home_entries.is_empty() {
                let carousel_top = ui::home::carousel_top(logical_height);
                let card_height = ui::home::game_card_height(logical_height);
                responsive_panel(
                    frame,
                    width,
                    height,
                    ui::home::CAROUSEL_X,
                    carousel_top,
                    944.0,
                    card_height,
                    scale,
                    brand::SURFACE_PANEL,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    500.0,
                    carousel_top + card_height * 0.5,
                    text_scale,
                    "Nenhum jogo adicionado. Importe uma pasta para começar.",
                    brand::TEXT_MUTED,
                );
            } else {
                let first_visible = self.home_first_visible(ui::home::VISIBLE_GAME_CARDS);
                let carousel_top = ui::home::carousel_top(logical_height);
                let card_height = ui::home::game_card_height(logical_height);
                for (slot, entry) in home_entries
                    .iter()
                    .skip(first_visible)
                    .take(ui::home::VISIBLE_GAME_CARDS)
                    .enumerate()
                {
                    let index = first_visible + slot;
                    let card_x = ui::home::CAROUSEL_X + slot as f32 * ui::home::GAME_CARD_STEP;
                    render_home_game_tile(
                        frame,
                        width,
                        height,
                        scale,
                        card_x,
                        carousel_top,
                        ui::home::GAME_CARD_WIDTH,
                        card_height,
                        entry,
                        self.cover_images.get(&entry.path),
                        index == self.selected && self.home_focus == HomeFocus::Games,
                        self.is_favorite(entry),
                        self.is_recent(entry),
                        text_scale,
                        small_scale,
                    );
                }
            }

            if ui::home::summary_visible(logical_height) {
                // Taller landscape displays keep the collection summary; ultrawide
                // phones prioritize the complete five-cover shelf instead.
                responsive_panel(
                    frame,
                    width,
                    height,
                    28.0,
                    ui::home::SUMMARY_TOP,
                    944.0,
                    ui::home::SUMMARY_HEIGHT,
                    scale,
                    brand::SURFACE_HEADER,
                );
                let collection_summary = [
                    ("JOGOS", game_count),
                    ("HOMEBREW", homebrew_count),
                    ("FAVORITOS", self.favorite_count()),
                    ("RECENTES", self.recent_count()),
                ];
                for (slot, (label, count)) in collection_summary.into_iter().enumerate() {
                    let x = 36.0 + slot as f32 * 234.0;
                    responsive_panel(
                        frame,
                        width,
                        height,
                        x,
                        ui::home::SUMMARY_TOP + 8.0,
                        220.0,
                        48.0,
                        scale,
                        brand::SURFACE_CARD,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        x + 14.0,
                        ui::home::SUMMARY_TOP + 15.0,
                        small_scale,
                        label,
                        brand::TEXT_MUTED,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        x + 14.0,
                        ui::home::SUMMARY_TOP + 33.0,
                        text_scale,
                        &count.to_string(),
                        brand::TEXT,
                    );
                }
            }
        } else if self.page == LibraryPage::Settings {
            responsive_text(
                frame,
                width,
                height,
                28.0,
                84.0,
                title_scale,
                "CONFIGURAÇÕES",
                brand::TEXT,
            );
            responsive_text(
                frame,
                width,
                height,
                30.0,
                109.0,
                text_scale,
                self.settings_section.description(),
                brand::TEXT_MUTED,
            );

            for (index, section) in SettingsSection::ALL.into_iter().enumerate() {
                let x = ui::settings::tab_x(index);
                let selected = self.settings_section == section;
                let tab_text_scale = if section == SettingsSection::Personalization {
                    small_scale
                } else {
                    text_scale
                };
                responsive_panel(
                    frame,
                    width,
                    height,
                    x,
                    ui::settings::TAB_TOP,
                    ui::settings::TAB_WIDTH,
                    ui::settings::TAB_HEIGHT,
                    scale,
                    if selected {
                        brand::SURFACE_SELECTED
                    } else {
                        brand::SURFACE_CARD
                    },
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    x + ui::settings::TAB_WIDTH * 0.5,
                    ui::settings::TAB_TEXT_Y,
                    tab_text_scale,
                    section.label(),
                    if selected {
                        brand::TEXT
                    } else {
                        brand::TEXT_MUTED
                    },
                );
                if selected {
                    responsive_fill(
                        frame,
                        width as usize,
                        height as usize,
                        x + ui::settings::TAB_WIDTH * 0.22,
                        ui::settings::TAB_MARKER_TOP,
                        ui::settings::TAB_WIDTH * 0.56,
                        2.0,
                        scale,
                        brand::ACCENT_RED,
                    );
                }
            }
            responsive_panel(
                frame,
                width,
                height,
                28.0,
                184.0,
                702.0,
                (bottom - 184.0).max(270.0),
                scale,
                brand::SURFACE_PANEL,
            );

            match self.settings_section {
                SettingsSection::Library => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        48.0,
                        204.0,
                        text_scale,
                        &format!(
                            "PASTAS MONITORADAS ({})",
                            self.scan_config.directories.len()
                        ),
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    for (index, directory) in self
                        .scan_config
                        .directories
                        .iter()
                        .skip(self.scan_directory_offset)
                        .take(VISIBLE_SCAN_DIRECTORIES)
                        .enumerate()
                    {
                        let row_y = 226.0 + index as f32 * 28.0;
                        responsive_panel(
                            frame,
                            width,
                            height,
                            44.0,
                            row_y,
                            620.0,
                            24.0,
                            scale,
                            brand::SURFACE_RAISED,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            54.0,
                            row_y + 7.0,
                            small_scale,
                            &tail(&directory.to_string_lossy(), 76),
                            brand::TEXT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            670.0,
                            row_y + 1.0,
                            48.0,
                            22.0,
                            scale,
                            brand::SURFACE_SELECTED,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            694.0,
                            row_y + 6.0,
                            small_scale,
                            "REM",
                            brand::TEXT,
                        );
                    }
                    if let Some(label) = self.scan_directory_page_button_label() {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            44.0,
                            310.0,
                            620.0,
                            26.0,
                            scale,
                            brand::SURFACE_CARD,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            54.0,
                            318.0,
                            small_scale,
                            &label,
                            brand::TEXT_MUTED,
                        );
                    }
                    responsive_panel(
                        frame,
                        width,
                        height,
                        44.0,
                        344.0,
                        322.0,
                        44.0,
                        scale,
                        if self.settings_controls_focused && self.settings_control_selected == 0 {
                            brand::SURFACE_SELECTED
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_settings_focus_marker(
                        frame,
                        width,
                        height,
                        44.0,
                        344.0,
                        322.0,
                        scale,
                        self.settings_controls_focused && self.settings_control_selected == 0,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        205.0,
                        358.0,
                        small_scale,
                        "IMPORTAR PASTA",
                        brand::TEXT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        382.0,
                        344.0,
                        322.0,
                        44.0,
                        scale,
                        if self.scan_config.options.recursive {
                            brand::SUCCESS_SURFACE
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        543.0,
                        358.0,
                        small_scale,
                        if self.scan_config.options.recursive {
                            "BUSCA EM SUBPASTAS: ATIVA"
                        } else {
                            "BUSCA EM SUBPASTAS: INATIVA"
                        },
                        brand::TEXT,
                    );
                    if self.scan_path_input_focused {
                        responsive_text(
                            frame,
                            width,
                            height,
                            48.0,
                            402.0,
                            small_scale,
                            &truncate(&self.search_query, 100),
                            brand::ACCENT_GREEN_LIGHT,
                        );
                        responsive_text(
                            frame,
                            width,
                            height,
                            48.0,
                            426.0,
                            small_scale,
                            "Digite o caminho completo e pressione Enter/OK.",
                            brand::TEXT_MUTED,
                        );
                    } else {
                        responsive_text(
                            frame,
                            width,
                            height,
                            48.0,
                            402.0,
                            small_scale,
                            "PREFERÊNCIAS DA BIBLIOTECA",
                            brand::ACCENT_GREEN_LIGHT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            44.0,
                            420.0,
                            322.0,
                            42.0,
                            scale,
                            if self.settings_controls_focused && self.settings_control_selected == 2
                            {
                                brand::SURFACE_SELECTED
                            } else {
                                brand::SURFACE_CARD
                            },
                        );
                        responsive_settings_focus_marker(
                            frame,
                            width,
                            height,
                            44.0,
                            420.0,
                            322.0,
                            scale,
                            self.settings_controls_focused && self.settings_control_selected == 2,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            205.0,
                            434.0,
                            small_scale,
                            if self.view_mode == LibraryViewMode::Grid {
                                "VISUALIZAÇÃO: GRADE"
                            } else {
                                "VISUALIZAÇÃO: LISTA"
                            },
                            brand::TEXT,
                        );
                        responsive_panel(
                            frame,
                            width,
                            height,
                            382.0,
                            420.0,
                            322.0,
                            42.0,
                            scale,
                            if self.settings_controls_focused && self.settings_control_selected == 3
                            {
                                brand::SURFACE_SELECTED
                            } else {
                                brand::SURFACE_CARD
                            },
                        );
                        responsive_settings_focus_marker(
                            frame,
                            width,
                            height,
                            382.0,
                            420.0,
                            322.0,
                            scale,
                            self.settings_controls_focused && self.settings_control_selected == 3,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            543.0,
                            434.0,
                            small_scale,
                            if self.sort_descending {
                                "ORDEM: Z–A"
                            } else {
                                "ORDEM: A–Z"
                            },
                            brand::TEXT,
                        );
                    }
                }
                SettingsSection::Performance => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        48.0,
                        210.0,
                        text_scale,
                        "MODO DE EXECUÇÃO",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        48.0,
                        244.0,
                        306.0,
                        118.0,
                        scale,
                        if self.settings_controls_focused && self.settings_control_selected == 0 {
                            brand::SURFACE_SELECTED
                        } else if self.performance_mode {
                            brand::SUCCESS_SURFACE
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_settings_focus_marker(
                        frame,
                        width,
                        height,
                        48.0,
                        244.0,
                        306.0,
                        scale,
                        self.settings_controls_focused && self.settings_control_selected == 0,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        201.0,
                        270.0,
                        text_scale,
                        if self.performance_mode {
                            "DESEMPENHO ATIVO"
                        } else {
                            "DESEMPENHO DESATIVADO"
                        },
                        brand::TEXT,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        201.0,
                        306.0,
                        small_scale,
                        "Aplicado ao iniciar o próximo jogo",
                        brand::TEXT_MUTED,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        390.0,
                        210.0,
                        text_scale,
                        "CONTROLE FÍSICO",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_panel(
                        frame,
                        width,
                        height,
                        390.0,
                        244.0,
                        306.0,
                        118.0,
                        scale,
                        if self.settings_controls_focused && self.settings_control_selected == 1 {
                            brand::SURFACE_SELECTED
                        } else {
                            brand::SURFACE_CARD
                        },
                    );
                    responsive_settings_focus_marker(
                        frame,
                        width,
                        height,
                        390.0,
                        244.0,
                        306.0,
                        scale,
                        self.settings_controls_focused && self.settings_control_selected == 1,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        543.0,
                        270.0,
                        text_scale,
                        "ZONA MORTA DO ANALÓGICO",
                        brand::TEXT,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        543.0,
                        306.0,
                        text_scale,
                        &format!("{}%", self.gamepad_deadzone_percent),
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        543.0,
                        336.0,
                        small_scale,
                        "Toque para alterar o nível",
                        brand::TEXT_MUTED,
                    );
                }
                SettingsSection::Audio => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        48.0,
                        246.0,
                        small_scale,
                        &format!(
                            "VOLUME {}%{}",
                            self.audio_volume_percent,
                            if self.audio_muted {
                                " (SILENCIADO)"
                            } else {
                                ""
                            }
                        ),
                        brand::TEXT,
                    );
                }
                SettingsSection::Controls => {
                    responsive_text(
                        frame,
                        width,
                        height,
                        48.0,
                        210.0,
                        text_scale,
                        "CONTROLES VIRTUAIS",
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    if self.touch_keyboard_enabled {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            48.0,
                            244.0,
                            644.0,
                            72.0,
                            scale,
                            if self.virtual_controls_visible {
                                brand::SUCCESS_SURFACE
                            } else {
                                brand::SURFACE_CARD
                            },
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            370.0,
                            272.0,
                            text_scale,
                            if self.virtual_controls_visible {
                                "CONTROLES DE TOQUE: ATIVOS"
                            } else {
                                "CONTROLES DE TOQUE: OCULTOS"
                            },
                            brand::TEXT,
                        );
                        let control_options = [
                            (
                                48.0,
                                "OPACIDADE",
                                format!("{}%", self.virtual_controls_opacity_percent()),
                            ),
                            (
                                270.0,
                                "TAMANHO",
                                format!("{}%", self.virtual_controls_size_percent()),
                            ),
                            (
                                492.0,
                                "LAYOUT",
                                self.virtual_controls_preset.label().to_string(),
                            ),
                        ];
                        for (slot, (x, label, value)) in control_options.into_iter().enumerate() {
                            let control_index = slot + 1;
                            responsive_panel(
                                frame,
                                width,
                                height,
                                x,
                                338.0,
                                210.0,
                                92.0,
                                scale,
                                if self.settings_controls_focused
                                    && self.settings_control_selected == control_index
                                {
                                    brand::SURFACE_SELECTED
                                } else {
                                    brand::SURFACE_CARD
                                },
                            );
                            responsive_settings_focus_marker(
                                frame,
                                width,
                                height,
                                x,
                                338.0,
                                210.0,
                                scale,
                                self.settings_controls_focused
                                    && self.settings_control_selected == control_index,
                            );
                            responsive_text_centered(
                                frame,
                                width,
                                height,
                                x + 105.0,
                                360.0,
                                small_scale,
                                label,
                                brand::TEXT_MUTED,
                            );
                            responsive_text_centered(
                                frame,
                                width,
                                height,
                                x + 105.0,
                                394.0,
                                text_scale,
                                &value,
                                brand::TEXT,
                            );
                        }
                    } else {
                        responsive_panel(
                            frame,
                            width,
                            height,
                            48.0,
                            244.0,
                            644.0,
                            112.0,
                            scale,
                            if self.settings_controls_focused && self.settings_control_selected == 0
                            {
                                brand::SURFACE_SELECTED
                            } else {
                                brand::SURFACE_CARD
                            },
                        );
                        responsive_settings_focus_marker(
                            frame,
                            width,
                            height,
                            48.0,
                            244.0,
                            644.0,
                            scale,
                            self.settings_controls_focused && self.settings_control_selected == 0,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            370.0,
                            278.0,
                            text_scale,
                            "CONTROLES DE TOQUE NÃO ESTÃO ATIVOS NESTE FRONTEND",
                            brand::TEXT,
                        );
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            370.0,
                            312.0,
                            small_scale,
                            "As opções aparecem nos frontends com suporte a toque.",
                            brand::TEXT_MUTED,
                        );
                    }
                }
                SettingsSection::Personalization => {
                    let options = [
                        (
                            0,
                            48.0,
                            220.0,
                            self.ui_text("IDIOMA", "LANGUAGE", "IDIOMA"),
                            self.ui_text(
                                "Idioma dos menus e avisos",
                                "Menus and messages",
                                "Idioma de menús y mensajes",
                            ),
                            self.ui_preferences.language.label().to_string(),
                        ),
                        (
                            1,
                            378.0,
                            220.0,
                            self.ui_text("TEMA", "THEME", "TEMA"),
                            self.ui_text(
                                "Paleta de cores do launcher",
                                "Launcher color palette",
                                "Paleta de colores del launcher",
                            ),
                            self.ui_preferences.theme.label().to_string(),
                        ),
                        (
                            2,
                            48.0,
                            310.0,
                            self.ui_text("MOVIMENTO", "MOTION", "MOVIMIENTO"),
                            self.ui_text(
                                "Animações suaves do fundo",
                                "Subtle background animation",
                                "Animación sutil del fondo",
                            ),
                            if self.ui_preferences.motion_enabled {
                                self.ui_text("ATIVADO", "ON", "ACTIVADO")
                            } else {
                                self.ui_text("DESATIVADO", "OFF", "DESACTIVADO")
                            }
                            .to_string(),
                        ),
                        (
                            3,
                            378.0,
                            310.0,
                            self.ui_text("PAPEL DE PAREDE", "WALLPAPER", "FONDO DE PANTALLA"),
                            self.ui_text(
                                "Degradê ou fundo personalizado",
                                "Gradient or custom background",
                                "Degradado o fondo personalizado",
                            ),
                            if self.ui_preferences.wallpaper_enabled {
                                self.ui_text("ATIVO", "ON", "ACTIVO")
                            } else {
                                self.ui_text("DESATIVADO", "OFF", "DESACTIVADO")
                            }
                            .to_string(),
                        ),
                        (
                            4,
                            48.0,
                            400.0,
                            self.ui_text(
                                "FUNDO PERSONALIZADO",
                                "CUSTOM BACKGROUND",
                                "FONDO PERSONALIZADO",
                            ),
                            self.ui_text(
                                "Imagens e quadros RGBA",
                                "Images and RGBA frames",
                                "Imágenes y fotogramas RGBA",
                            ),
                            if self.custom_wallpaper_directory.is_some() {
                                self.ui_text("PERSONALIZADO", "CUSTOM", "PERSONALIZADO")
                            } else if self.custom_wallpaper_picker_available {
                                self.ui_text("ESCOLHER", "SELECT", "SELECCIONAR")
                            } else {
                                self.ui_text("INDISPONÍVEL", "UNAVAILABLE", "NO DISPONIBLE")
                            }
                            .to_string(),
                        ),
                        (
                            5,
                            378.0,
                            400.0,
                            self.ui_text("TIPOGRAFIA", "TYPEFACE", "TIPOGRAFÍA"),
                            self.ui_text(
                                "Fonte dos menus e textos",
                                "Menu and interface font",
                                "Fuente de menús e interfaz",
                            ),
                            self.ui_preferences.typeface.label().to_string(),
                        ),
                    ];
                    for (index, x, y, title, description, value) in options {
                        render_console_setting_option(
                            frame,
                            width,
                            height,
                            scale,
                            x,
                            y,
                            314.0,
                            76.0,
                            title,
                            description,
                            &value,
                            self.settings_controls_focused
                                && self.settings_control_selected == index,
                            text_scale.min(2),
                            small_scale,
                            1.0,
                        );
                    }
                }
            }
        } else {
            let page_title = match self.page {
                LibraryPage::Games => "JOGOS",
                LibraryPage::Favorites => "FAVORITOS",
                LibraryPage::Recent => "RECENTES",
                LibraryPage::Homebrew => "HOMEBREW & DEMOS",
                LibraryPage::Home | LibraryPage::Settings => "BIBLIOTECA",
            };
            responsive_text(
                frame,
                width,
                height,
                28.0,
                84.0,
                title_scale,
                page_title,
                brand::TEXT,
            );
            responsive_text(
                frame,
                width,
                height,
                30.0,
                109.0,
                text_scale,
                &format!("{} item(ns) disponíveis", self.visible_entry_count()),
                brand::TEXT_MUTED,
            );
            responsive_panel(
                frame,
                width,
                height,
                28.0,
                126.0,
                702.0,
                32.0,
                scale,
                brand::SURFACE_PANEL,
            );
            responsive_panel(
                frame,
                width,
                height,
                36.0,
                130.0,
                329.0,
                24.0,
                scale,
                if self.search_focused {
                    brand::SURFACE_SELECTED
                } else {
                    brand::SURFACE_RAISED
                },
            );
            let search_label = if self.search_query.is_empty() {
                "BUSCAR POR NOME OU CAMINHO".to_string()
            } else {
                format!("BUSCAR: {}", truncate(&self.search_query, 42))
            };
            responsive_text(
                frame,
                width,
                height,
                46.0,
                138.0,
                small_scale,
                &search_label,
                if self.search_focused {
                    brand::ACCENT_GREEN_LIGHT
                } else {
                    brand::TEXT_MUTED
                },
            );
            responsive_panel(
                frame,
                width,
                height,
                368.0,
                130.0,
                34.0,
                24.0,
                scale,
                brand::SURFACE_SELECTED,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                385.0,
                137.0,
                small_scale,
                "X",
                brand::TEXT,
            );
            responsive_panel(
                frame,
                width,
                height,
                410.0,
                130.0,
                108.0,
                24.0,
                scale,
                brand::SURFACE_CARD,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                464.0,
                137.0,
                small_scale,
                self.format_filter.label(),
                brand::ACCENT_GREEN_LIGHT,
            );
            responsive_panel(
                frame,
                width,
                height,
                526.0,
                130.0,
                96.0,
                24.0,
                scale,
                if self.view_mode == LibraryViewMode::List {
                    brand::ACCENT_RED
                } else {
                    brand::SURFACE_CARD
                },
            );
            responsive_text_centered(
                frame,
                width,
                height,
                574.0,
                137.0,
                small_scale,
                if self.view_mode == LibraryViewMode::List {
                    "LISTA"
                } else {
                    "GRADE"
                },
                brand::TEXT,
            );
            responsive_panel(
                frame,
                width,
                height,
                630.0,
                130.0,
                92.0,
                24.0,
                scale,
                brand::SURFACE_CARD,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                676.0,
                137.0,
                small_scale,
                if self.sort_descending {
                    "Z–A"
                } else {
                    "A–Z"
                },
                brand::TEXT,
            );

            let entries = self.filtered_entries();
            if entries.is_empty() {
                responsive_panel(
                    frame,
                    width,
                    height,
                    28.0,
                    170.0,
                    702.0,
                    (bottom - 190.0).max(190.0),
                    scale,
                    brand::SURFACE_PANEL,
                );
                responsive_folder_icon(frame, width, height, 140.0, 270.0, scale);
                let (empty_title, first_line) = if self.page == LibraryPage::Homebrew {
                    (
                        "Nenhum homebrew encontrado",
                        "Adicione arquivos .3dsx à biblioteca.",
                    )
                } else if !self.search_query.is_empty() {
                    (
                        "Nenhum resultado encontrado",
                        "Tente outro termo ou limpe a busca.",
                    )
                } else {
                    (
                        "Sua biblioteca está vazia",
                        "Adicione uma pasta com seus jogos para começar.",
                    )
                };
                responsive_text(
                    frame,
                    width,
                    height,
                    230.0,
                    235.0,
                    title_scale,
                    empty_title,
                    brand::TEXT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    232.0,
                    270.0,
                    text_scale,
                    first_line,
                    brand::TEXT_MUTED,
                );
                responsive_panel(
                    frame,
                    width,
                    height,
                    500.0,
                    315.0,
                    192.0,
                    42.0,
                    scale,
                    brand::ACCENT_RED,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    596.0,
                    329.0,
                    small_scale,
                    "IMPORTAR PASTA",
                    brand::TEXT,
                );
            } else if self.view_mode == LibraryViewMode::List {
                let list_top = 170.0;
                let row_step = 54.0;
                let row_height = 48.0;
                let visible_rows = ((bottom - list_top - row_height) / row_step)
                    .floor()
                    .max(0.0) as usize
                    + 1;
                for (row, entry) in entries
                    .iter()
                    .enumerate()
                    .skip(self.first_visible)
                    .take(visible_rows)
                {
                    let y = list_top + (row - self.first_visible) as f32 * row_step;
                    responsive_panel(
                        frame,
                        width,
                        height,
                        28.0,
                        y,
                        702.0,
                        row_height,
                        scale,
                        if row == self.selected {
                            brand::SURFACE_SELECTED
                        } else {
                            brand::SURFACE_PANEL
                        },
                    );
                    render_cover_art(
                        frame,
                        width,
                        height,
                        scale,
                        38.0,
                        y + 5.0,
                        54.0,
                        38.0,
                        entry,
                        self.cover_images.get(&entry.path),
                        small_scale,
                    );
                    responsive_text(
                        frame,
                        width,
                        height,
                        108.0,
                        y + 17.0,
                        text_scale,
                        &truncate(&entry.title, 64),
                        brand::TEXT,
                    );
                    let extension = entry
                        .path
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("3ds");
                    responsive_text(
                        frame,
                        width,
                        height,
                        650.0,
                        y + 17.0,
                        small_scale,
                        &extension.to_ascii_uppercase(),
                        brand::ACCENT_GREEN_LIGHT,
                    );
                    if self.is_favorite(entry) {
                        responsive_text(
                            frame,
                            width,
                            height,
                            694.0,
                            y + 17.0,
                            small_scale,
                            "F",
                            brand::ACCENT_GREEN_LIGHT,
                        );
                    }
                }
            } else {
                let columns = ui::library::GRID_COLUMNS;
                let card_top = ui::library::GRID_TOP;
                let card_width = ui::library::GRID_CARD_WIDTH;
                let card_height = ui::library::GRID_CARD_HEIGHT;
                let column_step = ui::library::GRID_STEP_X;
                let row_step = ui::library::GRID_STEP_Y;
                let visible_rows = landscape_grid_visible_rows(logical_height);
                for (index, entry) in entries
                    .iter()
                    .enumerate()
                    .skip(self.first_visible)
                    .take(visible_rows * columns)
                {
                    let local = index - self.first_visible;
                    let column = local % columns;
                    let row = local / columns;
                    let x = ui::library::GRID_ORIGIN_X + column as f32 * column_step;
                    let y = card_top + row as f32 * row_step;
                    render_library_tile(
                        frame,
                        width,
                        height,
                        scale,
                        x,
                        y,
                        card_width,
                        card_height,
                        entry,
                        self.cover_images.get(&entry.path),
                        index == self.selected,
                        self.is_favorite(entry),
                        text_scale,
                        small_scale,
                    );
                }
            }
        }

        // The right rail summarizes the active Settings category without
        // duplicating its interactive controls.
        if self.page != LibraryPage::Home {
            if self.page == LibraryPage::Settings {
                let (
                    first_label,
                    first_value,
                    second_label,
                    second_value,
                    third_label,
                    third_value,
                    footer,
                ) = match self.settings_section {
                    SettingsSection::Library => (
                        "PASTAS MONITORADAS",
                        self.scan_config.directories.len().to_string(),
                        "JOGOS / HOMEBREW",
                        format!("{} / {}", game_count, homebrew_count),
                        "VISUALIZAÇÃO / ORDEM",
                        format!(
                            "{} · {}",
                            if self.view_mode == LibraryViewMode::Grid {
                                "GRADE"
                            } else {
                                "LISTA"
                            },
                            if self.sort_descending {
                                "Z–A"
                            } else {
                                "A–Z"
                            }
                        ),
                        "PASTAS E JOGOS LOCAIS",
                    ),
                    SettingsSection::Performance => (
                        "MODO DE DESEMPENHO",
                        if self.performance_mode {
                            "ATIVO"
                        } else {
                            "DESATIVADO"
                        }
                        .to_string(),
                        "ZONA MORTA DO ANALÓGICO",
                        format!("{}%", self.gamepad_deadzone_percent),
                        "SIMULAÇÃO DE FONES",
                        if self.simulate_headphones_plugged {
                            "CONECTADOS"
                        } else {
                            "DESCONECTADOS"
                        }
                        .to_string(),
                        "PERFIL DE EXECUÇÃO E ÁUDIO PERSISTENTE",
                    ),
                    SettingsSection::Controls if self.touch_keyboard_enabled => (
                        "CONTROLES DE TOQUE",
                        if self.virtual_controls_visible {
                            "ATIVOS"
                        } else {
                            "OCULTOS"
                        }
                        .to_string(),
                        "OPACIDADE / TAMANHO",
                        format!(
                            "{}% / {}%",
                            self.virtual_controls_opacity_percent(),
                            self.virtual_controls_size_percent()
                        ),
                        "LAYOUT ATUAL",
                        self.virtual_controls_preset.label().to_string(),
                        "PERSONALIZAÇÃO DE TOQUE",
                    ),
                    SettingsSection::Controls => (
                        "SUPORTE A TOQUE",
                        "NÃO DISPONÍVEL".to_string(),
                        "PLATAFORMA",
                        "ANDROID".to_string(),
                        "CATEGORIA",
                        "CONTROLES".to_string(),
                        "OPÇÕES DE TOQUE NO ANDROID",
                    ),
                    SettingsSection::Audio => (
                        "VOLUME",
                        format!("{}%", self.audio_volume_percent),
                        "SILENCIAR",
                        if self.audio_muted { "SIM" } else { "NÃO" }.to_string(),
                        "CATEGORIA",
                        "ÁUDIO".to_string(),
                        "SAÍDA DE SOM DA EMULAÇÃO",
                    ),
                    SettingsSection::Personalization => (
                        "IDIOMA",
                        self.ui_preferences.language.label().to_string(),
                        "TEMA",
                        self.ui_preferences.theme.label().to_string(),
                        "MOVIMENTO",
                        if self.ui_preferences.motion_enabled {
                            "ATIVO"
                        } else {
                            "DESATIVADO"
                        }
                        .to_string(),
                        "PREFERÊNCIAS VISUAIS",
                    ),
                };
                let rail_height = (bottom - 160.0).max(250.0);
                responsive_panel(
                    frame,
                    width,
                    height,
                    752.0,
                    160.0,
                    224.0,
                    rail_height,
                    scale,
                    brand::SURFACE_PANEL,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    174.0,
                    small_scale,
                    "RESUMO DA SEÇÃO",
                    brand::ACCENT_GREEN_LIGHT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    205.0,
                    small_scale,
                    first_label,
                    brand::TEXT_MUTED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    226.0,
                    text_scale,
                    &first_value,
                    brand::TEXT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    266.0,
                    small_scale,
                    second_label,
                    brand::TEXT_MUTED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    288.0,
                    text_scale,
                    &second_value,
                    brand::TEXT,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    330.0,
                    small_scale,
                    third_label,
                    brand::TEXT_MUTED,
                );
                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    351.0,
                    small_scale,
                    &third_value,
                    brand::TEXT,
                );
                if self.settings_section == SettingsSection::Library {
                    responsive_panel(
                        frame,
                        width,
                        height,
                        776.0,
                        384.0,
                        188.0,
                        42.0,
                        scale,
                        brand::SURFACE_SELECTED,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        870.0,
                        398.0,
                        small_scale,
                        "ATUALIZAR BIBLIOTECA",
                        brand::TEXT,
                    );
                }
                if self.settings_section != SettingsSection::Library || logical_height >= 520.0 {
                    responsive_text(
                        frame,
                        width,
                        height,
                        780.0,
                        (bottom - 34.0).max(0.0),
                        small_scale,
                        footer,
                        brand::TEXT_MUTED,
                    );
                }
            } else {
                responsive_panel(
                    frame,
                    width,
                    height,
                    ui::library::DETAILS_PANEL_X,
                    ui::library::DETAILS_PANEL_TOP,
                    ui::library::DETAILS_PANEL_WIDTH,
                    ui::library::details_panel_height(logical_height),
                    scale,
                    brand::SURFACE_PANEL,
                );
                responsive_text_centered(
                    frame,
                    width,
                    height,
                    ui::library::DETAILS_CENTER_X,
                    174.0,
                    small_scale,
                    "DETALHES DO JOGO",
                    brand::ACCENT_GREEN_LIGHT,
                );
                if let Some(entry) = selected_entry {
                    render_cover_art(
                        frame,
                        width,
                        height,
                        scale,
                        ui::library::DETAILS_CENTER_X
                            - ui::library::details_art_size(logical_height) * 0.5,
                        ui::library::details_art_top(logical_height),
                        ui::library::details_art_size(logical_height),
                        ui::library::details_art_size(logical_height),
                        entry,
                        self.cover_images.get(&entry.path),
                        small_scale,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X,
                        ui::library::details_title_y(logical_height),
                        text_scale,
                        &truncate(
                            self.smdh_titles
                                .get(&entry.path)
                                .map(|metadata| metadata.short_description.as_str())
                                .filter(|title| !title.is_empty())
                                .unwrap_or(&entry.title),
                            24,
                        ),
                        brand::TEXT,
                    );
                    let extension = entry
                        .path
                        .extension()
                        .and_then(|value| value.to_str())
                        .unwrap_or("3ds");
                    let state = if self.is_favorite(entry) {
                        "FAVORITO"
                    } else if self.is_recent(entry) {
                        "RECENTE"
                    } else {
                        "NA BIBLIOTECA"
                    };
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X,
                        ui::library::details_metadata_y(logical_height),
                        small_scale,
                        &format!(".{}  ·  {state}", extension.to_ascii_uppercase()),
                        if self.is_favorite(entry) {
                            brand::ACCENT_RED_LIGHT
                        } else if self.is_recent(entry) {
                            brand::ACCENT_GREEN_LIGHT
                        } else {
                            brand::TEXT_MUTED
                        },
                    );

                    if let Some(publisher) = self
                        .smdh_titles
                        .get(&entry.path)
                        .map(|metadata| metadata.publisher.trim())
                        .filter(|publisher| !publisher.is_empty())
                    {
                        responsive_text_centered(
                            frame,
                            width,
                            height,
                            ui::library::DETAILS_CENTER_X,
                            ui::library::details_metadata_y(logical_height) + 11.0,
                            small_scale,
                            &truncate(&format!("EDITORA · {publisher}"), 34),
                            brand::TEXT_MUTED,
                        );
                    }
                } else {
                    responsive_folder_icon(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X
                            - ui::library::details_art_size(logical_height) * 0.5
                            + 12.0,
                        ui::library::details_art_top(logical_height) + 10.0,
                        scale,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X,
                        ui::library::details_title_y(logical_height),
                        text_scale,
                        "Selecione um jogo",
                        brand::TEXT,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X,
                        ui::library::details_metadata_y(logical_height),
                        small_scale,
                        &format!("{} jogo(s) · {} homebrew(s)", game_count, homebrew_count),
                        brand::TEXT_MUTED,
                    );
                }

                let detail_actions = [
                    (
                        if selected_entry.is_some() {
                            "INICIAR JOGO"
                        } else {
                            "NENHUM JOGO SELECIONADO"
                        },
                        if selected_entry.is_some() {
                            brand::ACCENT_RED
                        } else {
                            brand::SURFACE_CARD
                        },
                    ),
                    (
                        if selected_entry.is_some_and(|entry| self.is_favorite(entry)) {
                            "REMOVER FAVORITO"
                        } else {
                            "ADICIONAR FAVORITO"
                        },
                        brand::SURFACE_SELECTED,
                    ),
                    ("IMPORTAR PASTA", brand::SURFACE_CARD),
                    ("ATUALIZAR", brand::SURFACE_CARD),
                ];
                let button_height = ui::library::details_button_height(logical_height);
                for (index, (label, color)) in detail_actions.into_iter().enumerate() {
                    let y = ui::library::details_button_top(index, logical_height);
                    responsive_panel(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_BUTTON_X,
                        y,
                        ui::library::DETAILS_BUTTON_WIDTH,
                        button_height,
                        scale,
                        color,
                    );
                    responsive_text_centered(
                        frame,
                        width,
                        height,
                        ui::library::DETAILS_CENTER_X,
                        y + (button_height - 12.0) * 0.5,
                        small_scale,
                        label,
                        brand::TEXT,
                    );
                }

                responsive_text(
                    frame,
                    width,
                    height,
                    780.0,
                    (bottom - 34.0).max(0.0),
                    small_scale,
                    &format!(
                        "{} PASTA(S) MONITORADA(S)",
                        self.scan_config.directories.len()
                    ),
                    brand::TEXT_MUTED,
                );
            }
        }
        if let Some(status) = &self.status {
            responsive_text(
                frame,
                width,
                height,
                28.0,
                (bottom - 32.0).max(0.0),
                small_scale,
                &truncate(status, 86),
                brand::ACCENT_RED_LIGHT,
            );
        }
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            0.0,
            (logical_height - 18.0).max(0.0),
            1000.0,
            18.0,
            scale,
            brand::SURFACE_HEADER,
        );
        responsive_text(
            frame,
            width,
            height,
            22.0,
            (logical_height - 13.0).max(0.0),
            small_scale,
            "ACERIS  |  RUST  |  SEUS ARQUIVOS, SUAS REGRAS",
            brand::TEXT_MUTED,
        );

        if self.touch_keyboard_open {
            self.render_touch_keyboard(frame, width, height, scale, logical_height, text_scale);
        }
    }

    /// Draws the library as a 400x480 RGBA frame.
    pub fn render(&self) -> Vec<u8> {
        self.render_animated(0, None)
    }

    pub fn render_animated(&self, frame_index: u64, background_frame: Option<&[u8]>) -> Vec<u8> {
        let (w, h) = (WIDTH, HEIGHT);
        let mut out = vec![255u8; w * h * 4];
        let top = rgb(brand::PURPLE_LIGHT);
        let bottom = rgb(brand::PURPLE_DARK);
        for y in 0..h {
            let t = y as f32 / h as f32;
            let color = [0, 1, 2].map(|i| (top[i] as f32 * (1.0 - t) + bottom[i] as f32 * t) as u8);
            for x in 0..w {
                let at = (y * w + x) * 4;
                out[at..at + 3].copy_from_slice(&color);
            }
        }
        if let Some(background) = background_frame.filter(|frame| frame.len() == w * h * 4) {
            for (destination, source) in out.chunks_exact_mut(4).zip(background.chunks_exact(4)) {
                let alpha = (source[3] as f32 / 255.0 * 0.38).clamp(0.0, 0.38);
                for channel in 0..3 {
                    destination[channel] = (source[channel] as f32 * alpha
                        + destination[channel] as f32 * (1.0 - alpha))
                        as u8;
                }
            }
        }

        // Slow, low-contrast glints give the home screen movement without
        // changing the Aceris palette or competing with selected game rows.
        let animation = (frame_index % 1_000_000) as usize;
        let sweep = animation as i32 % 520 - 80;
        for y in (HEADER_HEIGHT + 4)..FOOTER_TOP {
            let x = (sweep + y / 5).rem_euclid(w as i32);
            blend_pixel(&mut out, x, y, rgb(brand::ACCENT_RED_LIGHT), 0.055);
        }
        let ambient_height = (FOOTER_TOP - HEADER_HEIGHT - 16) as usize;
        for particle in 0..7usize {
            let x = ((animation * (particle + 1) * 3 + particle * 47) % w) as i32;
            let y = HEADER_HEIGHT
                + 8
                + ((particle * 53 + animation * (particle + 1) / 9) % ambient_height) as i32;
            blend_pixel(&mut out, x, y, rgb(brand::ACCENT_GREEN_LIGHT), 0.11);
            blend_pixel(&mut out, x + 1, y, rgb(brand::ACCENT_RED_LIGHT), 0.07);
        }

        let text = rgb(brand::TEXT);
        let red = rgb(brand::ACCENT_RED);

        fill(
            &mut out,
            0,
            0,
            w as i32,
            HEADER_HEIGHT,
            rgb(brand::PURPLE_DARK),
        );
        fill(&mut out, 0, HEADER_HEIGHT - 3, w as i32, 3, red);
        draw_text(&mut out, w, h, MARGIN, 14, 4, "ACERIS", text);
        let count = format!("{} JOGOS", self.entries.len());
        let count_x = w as i32 - MARGIN - font::measure_text(&count, 1) as i32;
        draw_text(
            &mut out,
            w,
            h,
            count_x,
            22,
            1,
            &count,
            rgb(brand::ACCENT_RED_LIGHT),
        );

        if self.entries.is_empty() {
            self.draw_empty(&mut out);
        }
        let max_chars = (w as i32 - 2 * MARGIN - 16) as usize / (font::ADVANCE * TEXT_SCALE);
        for (row, entry) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.first_visible)
            .take(VISIBLE_ROWS)
        {
            let y = LIST_TOP + (row - self.first_visible) as i32 * ROW_HEIGHT;
            let selected = row == self.selected;
            if selected {
                fill(
                    &mut out,
                    MARGIN - 8,
                    y,
                    w as i32 - 2 * (MARGIN - 8),
                    ROW_HEIGHT - 4,
                    red,
                );
            }
            let title = truncate(&entry.title, max_chars);
            let color = if selected { [255, 255, 255] } else { text };
            draw_text(&mut out, w, h, MARGIN, y + 5, TEXT_SCALE, &title, color);
        }
        if self.entries.len() > VISIBLE_ROWS {
            let track = (FOOTER_TOP - 22 - LIST_TOP) as f32;
            let thumb = (track * VISIBLE_ROWS as f32 / self.entries.len() as f32).max(12.0);
            let offset = (track - thumb) * self.first_visible as f32
                / (self.entries.len() - VISIBLE_ROWS) as f32;
            fill(
                &mut out,
                w as i32 - 6,
                LIST_TOP + offset as i32,
                3,
                thumb as i32,
                rgb(brand::ACCENT_GREEN),
            );
        }

        if let Some(status) = &self.status {
            let message = truncate(status, (w - 2 * MARGIN as usize) / font::ADVANCE);
            draw_text(
                &mut out,
                w,
                h,
                MARGIN,
                FOOTER_TOP - 16,
                1,
                &message,
                rgb(brand::ACCENT_RED_LIGHT),
            );
        }
        fill(
            &mut out,
            0,
            FOOTER_TOP,
            w as i32,
            h as i32 - FOOTER_TOP,
            rgb(brand::PURPLE_DARK),
        );
        draw_text(
            &mut out,
            w,
            h,
            MARGIN,
            FOOTER_TOP + 14,
            1,
            "SETAS: ESCOLHER   ENTER: JOGAR   ESC: SAIR",
            text,
        );
        out
    }

    fn draw_empty(&self, out: &mut [u8]) {
        let text = rgb(brand::TEXT);
        let lines = [
            "NENHUM JOGO ENCONTRADO".to_string(),
            "COLOQUE .3DS, .CCI OU .3DSX EM:".to_string(),
        ];
        for (i, line) in lines.iter().enumerate() {
            draw_text(
                out,
                WIDTH,
                HEIGHT,
                MARGIN,
                LIST_TOP + 20 + i as i32 * 24,
                1,
                line,
                text,
            );
        }
        let path = tail(
            &self.directory_label,
            (WIDTH - 2 * MARGIN as usize) / font::ADVANCE,
        );
        draw_text(
            out,
            WIDTH,
            HEIGHT,
            MARGIN,
            LIST_TOP + 68,
            1,
            &path,
            rgb(brand::ACCENT_GREEN_LIGHT),
        );
    }
}

fn landscape_grid_visible_rows(logical_height: f32) -> usize {
    let last_content_y = (logical_height - 18.0).max(400.0);
    (((last_content_y - ui::library::GRID_TOP - ui::library::GRID_CARD_HEIGHT)
        / ui::library::GRID_STEP_Y)
        .floor() as i32
        + 1)
    .max(1) as usize
}

fn cover_palette(title: &str) -> (u32, u32, u32) {
    // Placeholder artwork stays inside the Aceris identity instead of
    // introducing unrelated accent hues into the game library.
    const PALETTES: [(u32, u32, u32); 6] = [
        (
            brand::BACKGROUND,
            brand::ACCENT_RED_DARK,
            brand::ACCENT_RED_LIGHT,
        ),
        (brand::SURFACE_BASE, brand::PURPLE_LIGHT, brand::ACCENT_RED),
        (
            brand::SURFACE_PANEL,
            brand::ACCENT_GREEN,
            brand::ACCENT_GREEN_LIGHT,
        ),
        (brand::SURFACE_HEADER, brand::ACCENT_RED, brand::TEXT),
        (brand::PURPLE_DARK, brand::PURPLE_LIGHT, brand::TEXT_MUTED),
        (brand::SURFACE_CARD, brand::ACCENT_GREEN, brand::TEXT),
    ];
    let mut hash = 2_166_136_261u32;
    for byte in title.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(16_777_619);
    }
    PALETTES[(hash as usize) % PALETTES.len()]
}

#[allow(clippy::too_many_arguments)]
/// "TODOS" -> "Todos", but keeps file-format names such as ".CIA" intact.
fn sentence_case(label: &str) -> String {
    if label.starts_with('.') || label.chars().any(|c| c.is_ascii_digit()) {
        return label.to_string();
    }
    let mut chars = label.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn render_cover_art(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    cover_width: f32,
    cover_height: f32,
    entry: &Entry,
    cover_image: Option<&CoverImage>,
    text_scale: usize,
) {
    let (base, accent, highlight) = cover_palette(&entry.title);
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        cover_width,
        cover_height,
        scale,
        base,
    );
    responsive_vertical_gradient(
        frame,
        width as usize,
        height as usize,
        x + 1.0,
        y + 1.0,
        (cover_width - 2.0).max(0.0),
        (cover_height - 2.0).max(0.0),
        scale,
        accent,
        base,
    );

    if let Some(image) = cover_image {
        if image.is_custom_art {
            draw_cover_image(
                frame,
                width,
                height,
                scale,
                x + 1.0,
                y + 1.0,
                (cover_width - 2.0).max(0.0),
                (cover_height - 2.0).max(0.0),
                image,
            );
        } else {
            let icon_size = cover_width.min(cover_height) * 0.72;
            let icon_x = x + (cover_width - icon_size) * 0.5;
            let icon_y = y + (cover_height - icon_size) * 0.5;
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                icon_x - 5.0,
                icon_y - 5.0,
                icon_size + 10.0,
                icon_size + 10.0,
                scale,
                10.0,
                brand::SURFACE_RAISED,
            );
            draw_cover_image(
                frame, width, height, scale, icon_x, icon_y, icon_size, icon_size, image,
            );
        }
        return;
    }

    // A restrained, original geometric composition stands in for missing
    // cover metadata. It uses the game's stable title hash to vary the layout,
    // never downloaded or console-branded artwork.
    let minimum = cover_width.min(cover_height);
    let center_x = x + cover_width * 0.5;
    let center_y = y + cover_height * 0.43;
    let ring_radius = minimum * 0.27;
    responsive_circle_outline(
        frame,
        width,
        height,
        center_x,
        center_y,
        ring_radius,
        2.0,
        scale,
        highlight,
    );
    responsive_circle_outline(
        frame,
        width,
        height,
        center_x,
        center_y,
        ring_radius * 0.66,
        1.4,
        scale,
        brand::TEXT_MUTED,
    );

    let mut hash = 2_166_136_261u32;
    for byte in entry.title.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(16_777_619);
    }
    let direction = if hash & 1 == 0 { 1.0 } else { -1.0 };
    let band_y = y + cover_height * (0.18 + (hash % 9) as f32 * 0.012);
    // Decorative bands are clipped to the cover so thick strokes and round
    // caps never spill over the neighbouring card or its title.
    let inset = (minimum * 0.04).max(2.0);
    let clip_x = |x0: f32, y0: f32, x1: f32, y1: f32| {
        let (left, right) = (x + inset, x + cover_width - inset);
        let t = |px: f32| ((px - x0) / (x1 - x0)).clamp(0.0, 1.0);
        let (ta, tb) = (t(left), t(right));
        (
            x0 + (x1 - x0) * ta,
            y0 + (y1 - y0) * ta,
            x0 + (x1 - x0) * tb,
            y0 + (y1 - y0) * tb,
        )
    };
    let (ax, ay, bx, by) = clip_x(
        x - 8.0,
        band_y,
        x + cover_width + 8.0,
        band_y + cover_height * 0.22 * direction,
    );
    responsive_line(
        frame,
        width,
        height,
        ax,
        ay,
        bx,
        by,
        minimum * 0.055,
        scale,
        accent,
    );
    let (ax, ay, bx, by) = clip_x(
        x - 6.0,
        y + cover_height * 0.82,
        x + cover_width + 6.0,
        y + cover_height * 0.58,
    );
    responsive_line(
        frame,
        width,
        height,
        ax,
        ay,
        bx,
        by,
        minimum * 0.018,
        scale,
        highlight,
    );

    let monogram = entry
        .title
        .chars()
        .find(|character| character.is_alphanumeric())
        .map(|character| character.to_uppercase().to_string())
        .unwrap_or_else(|| "A".to_string());
    let monogram_scale = text_scale.saturating_mul(4).clamp(4, 10);
    responsive_text_centered(
        frame,
        width,
        height,
        center_x,
        center_y - (monogram_scale as f32 * 1.8),
        monogram_scale,
        &monogram,
        brand::TEXT,
    );
    if cover_width >= 58.0 && cover_height >= 50.0 {
        responsive_panel(
            frame,
            width,
            height,
            x + 8.0,
            y + cover_height - 28.0,
            42.0,
            18.0,
            scale,
            brand::SURFACE_HEADER,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + 29.0,
            y + cover_height - 23.0,
            text_scale.max(1),
            "3DS",
            brand::TEXT,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_home_game_tile(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    card_width: f32,
    card_height: f32,
    entry: &Entry,
    cover_image: Option<&CoverImage>,
    selected: bool,
    favorite: bool,
    recent: bool,
    title_scale: usize,
    small_scale: usize,
) {
    // Tall portrait cards in the modern Home reuse the wrapped-title renderer
    // from the console grid, keeping long game names readable without changing
    // the compact legacy Home tiles.
    if card_width >= 180.0 && card_height >= 200.0 {
        render_console_game_card(
            frame,
            width,
            height,
            scale,
            x,
            y,
            card_width,
            card_height,
            entry,
            cover_image,
            selected,
            favorite,
            recent,
            title_scale,
            small_scale,
        );
        return;
    }

    // Landscape Home uses Switch-inspired square-cover cards: artwork gets
    // priority, with title and container metadata on a stable footer.
    if (160.0..180.0).contains(&card_width) && card_height >= 140.0 {
        if selected {
            responsive_panel(
                frame,
                width,
                height,
                x - 3.0,
                y - 3.0,
                card_width + 6.0,
                card_height + 6.0,
                scale,
                brand::ACCENT_RED_LIGHT,
            );
        }
        responsive_panel(
            frame,
            width,
            height,
            x,
            y,
            card_width,
            card_height,
            scale,
            if selected {
                brand::SURFACE_SELECTED
            } else {
                brand::SURFACE_CARD
            },
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x + 8.0,
            y + 4.0,
            card_width - 16.0,
            2.0,
            scale,
            if selected {
                brand::ACCENT_RED_LIGHT
            } else {
                brand::BORDER
            },
        );
        let compact = card_height < 150.0;
        let cover_size = if compact { 92.0 } else { 108.0 };
        let cover_x = x + (card_width - cover_size) * 0.5;
        let cover_y = y + if compact { 6.0 } else { 12.0 };
        render_cover_art(
            frame,
            width,
            height,
            scale,
            cover_x,
            cover_y,
            cover_size,
            cover_size,
            entry,
            cover_image,
            small_scale,
        );
        if recent {
            responsive_panel(
                frame,
                width,
                height,
                x + 6.0,
                y + 7.0,
                42.0,
                16.0,
                scale,
                brand::SUCCESS_SURFACE,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                x + 27.0,
                y + 11.0,
                small_scale,
                "REC",
                brand::TEXT,
            );
        }
        if favorite {
            responsive_panel(
                frame,
                width,
                height,
                x + card_width - 42.0,
                y + 7.0,
                36.0,
                16.0,
                scale,
                brand::ACCENT_RED,
            );
            responsive_text_centered(
                frame,
                width,
                height,
                x + card_width - 24.0,
                y + 11.0,
                small_scale,
                "FAV",
                brand::TEXT,
            );
        }
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x + 10.0,
            y + if compact { 106.0 } else { 124.0 },
            card_width - 20.0,
            1.0,
            scale,
            brand::BORDER,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + card_width * 0.5,
            y + if compact { 112.0 } else { 132.0 },
            title_scale,
            &truncate(&entry.title, 18),
            brand::TEXT,
        );
        let extension = entry
            .path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("3ds");
        responsive_text_centered(
            frame,
            width,
            height,
            x + card_width * 0.5,
            y + if compact { 128.0 } else { 150.0 },
            small_scale,
            &format!(".{}", extension.to_ascii_uppercase()),
            if selected {
                brand::ACCENT_RED_LIGHT
            } else {
                brand::TEXT_MUTED
            },
        );
        return;
    }

    // The wide-card treatment remains available to legacy landscape call sites.
    if card_width >= 180.0 && card_height <= 130.0 {
        if selected {
            responsive_panel(
                frame,
                width,
                height,
                x - 3.0,
                y - 3.0,
                card_width + 6.0,
                card_height + 6.0,
                scale,
                brand::ACCENT_RED_LIGHT,
            );
        }
        responsive_panel(
            frame,
            width,
            height,
            x,
            y,
            card_width,
            card_height,
            scale,
            if selected {
                brand::SURFACE_SELECTED
            } else {
                brand::SURFACE_CARD
            },
        );
        render_cover_art(
            frame,
            width,
            height,
            scale,
            x + 11.0,
            y + 14.0,
            76.0,
            76.0,
            entry,
            cover_image,
            small_scale,
        );

        let info_x = x + 99.0;
        let info_scale = title_scale.max(small_scale).min(2);
        responsive_text(
            frame,
            width,
            height,
            info_x,
            y + 28.0,
            info_scale,
            &truncate(&entry.title, 18),
            brand::TEXT,
        );
        let extension = entry
            .path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("3ds");
        responsive_text(
            frame,
            width,
            height,
            info_x,
            y + 49.0,
            small_scale,
            &format!("NINTENDO 3DS  ·  .{}", extension.to_ascii_uppercase()),
            brand::TEXT_MUTED,
        );
        if recent || favorite {
            responsive_text(
                frame,
                width,
                height,
                info_x,
                y + 70.0,
                small_scale,
                if recent {
                    "JOGADO RECENTEMENTE"
                } else {
                    "NOS FAVORITOS"
                },
                if recent {
                    brand::ACCENT_GREEN_LIGHT
                } else {
                    brand::ACCENT_RED_LIGHT
                },
            );
        } else if selected {
            responsive_fill(
                frame,
                width as usize,
                height as usize,
                x + card_width - 12.0,
                y + 14.0,
                3.0,
                card_height - 28.0,
                scale,
                brand::ACCENT_RED_LIGHT,
            );
        }
        return;
    }

    if selected {
        responsive_panel(
            frame,
            width,
            height,
            x - 3.0,
            y - 3.0,
            card_width + 6.0,
            card_height + 6.0,
            scale,
            brand::ACCENT_RED_LIGHT,
        );
    }
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        card_width,
        card_height,
        scale,
        if selected {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
    );
    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x + 3.0,
        y + 3.0,
        card_width - 6.0,
        if selected { 3.0 } else { 1.0 },
        scale,
        if selected {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::BORDER
        },
    );
    let cover_height = (card_height - 52.0).max(70.0);
    render_cover_art(
        frame,
        width,
        height,
        scale,
        x + 9.0,
        y + 8.0,
        card_width - 18.0,
        cover_height,
        entry,
        cover_image,
        small_scale,
    );
    let compact_badges = card_width < 150.0;
    if selected {
        let badge_width = if compact_badges { 38.0 } else { 58.0 };
        responsive_panel(
            frame,
            width,
            height,
            x + 8.0,
            y + 8.0,
            badge_width,
            18.0,
            scale,
            brand::SURFACE_SELECTED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + 8.0 + badge_width * 0.5,
            y + 13.0,
            small_scale,
            if compact_badges { "FOCO" } else { "EM FOCO" },
            brand::TEXT,
        );
    }
    if recent && !selected {
        let badge_width = if compact_badges { 38.0 } else { 64.0 };
        responsive_panel(
            frame,
            width,
            height,
            x + 8.0,
            y + 8.0,
            badge_width,
            18.0,
            scale,
            brand::SUCCESS_SURFACE,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + 8.0 + badge_width * 0.5,
            y + 13.0,
            small_scale,
            if compact_badges { "REC." } else { "RECENTE" },
            brand::TEXT,
        );
    }
    if favorite {
        let badge_width = if compact_badges { 32.0 } else { 38.0 };
        responsive_panel(
            frame,
            width,
            height,
            x + card_width - badge_width - 8.0,
            y + 8.0,
            badge_width,
            18.0,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + card_width - badge_width * 0.5 - 8.0,
            y + 13.0,
            small_scale,
            "FAV",
            brand::TEXT,
        );
    }
    responsive_text(
        frame,
        width,
        height,
        x + 8.0,
        y + card_height - 35.0,
        title_scale,
        &truncate(&entry.title, if card_width < 120.0 { 17 } else { 22 }),
        brand::TEXT,
    );
    let extension = entry
        .path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("3ds");
    responsive_text(
        frame,
        width,
        height,
        x + 8.0,
        y + card_height - 17.0,
        small_scale,
        &format!(".{}", extension.to_ascii_uppercase()),
        if selected {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT_MUTED
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_library_tile(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    card_width: f32,
    card_height: f32,
    entry: &Entry,
    cover_image: Option<&CoverImage>,
    selected: bool,
    favorite: bool,
    text_scale: usize,
    small_scale: usize,
) {
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        card_width,
        card_height,
        scale,
        if selected {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
    );

    // A restrained red line communicates focus without making the whole card
    // glow. Square SMDH artwork is kept proportional and centered; title and
    // format metadata share a consistent footer across the three-column grid.
    if selected {
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x + 7.0,
            y + 4.0,
            card_width - 14.0,
            2.0,
            scale,
            brand::ACCENT_RED_LIGHT,
        );
    }

    const COVER_SIZE: f32 = 108.0;
    let cover_x = x + (card_width - COVER_SIZE) * 0.5;
    let cover_y = y + 8.0;
    if let Some(icon) = cover_image {
        draw_cover_image(
            frame, width, height, scale, cover_x, cover_y, COVER_SIZE, COVER_SIZE, icon,
        );
    } else {
        let (base, accent, highlight) = cover_palette(&entry.title);
        responsive_panel(
            frame, width, height, cover_x, cover_y, COVER_SIZE, COVER_SIZE, scale, base,
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            cover_x + 12.0,
            cover_y + 23.0,
            COVER_SIZE - 24.0,
            4.0,
            scale,
            accent,
        );
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            cover_x + 24.0,
            cover_y + 50.0,
            COVER_SIZE - 48.0,
            4.0,
            scale,
            highlight,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            cover_x + COVER_SIZE * 0.5,
            cover_y + 80.0,
            text_scale,
            "3DS",
            brand::TEXT,
        );
    }

    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x + 12.0,
        y + 119.0,
        card_width - 24.0,
        1.0,
        scale,
        brand::BORDER,
    );

    if favorite {
        responsive_panel(
            frame,
            width,
            height,
            x + card_width - 47.0,
            y + 8.0,
            38.0,
            18.0,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + card_width - 28.0,
            y + 12.0,
            small_scale,
            "FAV",
            brand::TEXT,
        );
    }

    responsive_text(
        frame,
        width,
        height,
        x + 12.0,
        y + 125.0,
        text_scale,
        &truncate(&entry.title, 25),
        brand::TEXT,
    );
    let extension = entry
        .path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("3ds");
    responsive_text(
        frame,
        width,
        height,
        x + 12.0,
        y + 146.0,
        small_scale,
        &format!("NINTENDO 3DS  ·  .{}", extension.to_ascii_uppercase()),
        if selected {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT_MUTED
        },
    );
}

fn search_keyboard_top(logical_height: f32) -> f32 {
    (logical_height - 210.0).max(150.0)
}

fn fold_search_text(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|character| match character {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'ç' => 'c',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            other => other,
        })
        .collect()
}

fn responsive_metrics(width: u32, height: u32) -> Option<(bool, f32, f32, f32)> {
    let viewport = ui::Viewport::from_size(width, height)?;
    Some((
        viewport.is_portrait,
        viewport.scale,
        viewport.logical_width,
        viewport.logical_height,
    ))
}

/// Cover-crops a user 400x480 RGBA background and blends it below launcher controls.
fn responsive_blend_background(frame: &mut [u8], width: u32, height: u32, background: &[u8]) {
    const SOURCE_WIDTH: u32 = WIDTH as u32;
    const SOURCE_HEIGHT: u32 = HEIGHT as u32;
    if width == 0
        || height == 0
        || background.len() != SOURCE_WIDTH as usize * SOURCE_HEIGHT as usize * 4
        || frame.len() != width as usize * height as usize * 4
    {
        return;
    }

    let target_w = width as f64;
    let target_h = height as f64;
    let source_w = SOURCE_WIDTH as f64;
    let source_h = SOURCE_HEIGHT as f64;
    let scale = (target_w / source_w).max(target_h / source_h);
    let scaled_w = source_w * scale;
    let scaled_h = source_h * scale;
    let crop_x = (scaled_w - target_w) * 0.5;
    let crop_y = (scaled_h - target_h) * 0.5;

    for y in 0..height {
        let source_y =
            (((y as f64 + 0.5 + crop_y) / scale).floor() as u32).min(SOURCE_HEIGHT - 1) as usize;
        for x in 0..width {
            let source_x =
                (((x as f64 + 0.5 + crop_x) / scale).floor() as u32).min(SOURCE_WIDTH - 1) as usize;
            let source_at = (source_y * SOURCE_WIDTH as usize + source_x) * 4;
            let target_at = (y as usize * width as usize + x as usize) * 4;
            let alpha = u32::from(background[source_at + 3]) * 38 / 100;
            let inverse = 255 - alpha;
            for channel in 0..3 {
                frame[target_at + channel] = ((u32::from(background[source_at + channel]) * alpha
                    + u32::from(frame[target_at + channel]) * inverse)
                    / 255) as u8;
            }
        }
    }
}

/// Draws a cached, square SMDH icon into a logical rectangle without stretching it.
#[allow(clippy::too_many_arguments)]
fn draw_cover_image(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    target_width: f32,
    target_height: f32,
    icon: &CoverImage,
) {
    let source_width = usize::from(icon.width);
    let source_height = usize::from(icon.height);
    let Some(source_bytes) = source_width
        .checked_mul(source_height)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return;
    };
    let Some(frame_bytes) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return;
    };
    if source_width == 0
        || source_height == 0
        || icon.pixels_rgba8.len() < source_bytes
        || frame.len() != frame_bytes
        || !scale.is_finite()
        || scale <= 0.0
        || !target_width.is_finite()
        || !target_height.is_finite()
        || target_width <= 0.0
        || target_height <= 0.0
    {
        return;
    }

    let fit = (target_width / source_width as f32).min(target_height / source_height as f32);
    let draw_width = source_width as f32 * fit;
    let draw_height = source_height as f32 * fit;
    let draw_x = x + (target_width - draw_width) * 0.5;
    let draw_y = y + (target_height - draw_height) * 0.5;

    let left = (draw_x * scale).floor().max(0.0) as usize;
    let top = (draw_y * scale).floor().max(0.0) as usize;
    let right = ((draw_x + draw_width) * scale).ceil().min(width as f32) as usize;
    let bottom = ((draw_y + draw_height) * scale).ceil().min(height as f32) as usize;
    if left >= right || top >= bottom {
        return;
    }

    for destination_y in top..bottom {
        let logical_y = (destination_y as f32 + 0.5) / scale;
        let source_y = (((logical_y - draw_y) / draw_height) * source_height as f32)
            .floor()
            .clamp(0.0, (source_height - 1) as f32) as usize;
        for destination_x in left..right {
            let logical_x = (destination_x as f32 + 0.5) / scale;
            let source_x = (((logical_x - draw_x) / draw_width) * source_width as f32)
                .floor()
                .clamp(0.0, (source_width - 1) as f32) as usize;
            let source_offset = (source_y * source_width + source_x) * 4;
            let target_offset = (destination_y * width as usize + destination_x) * 4;
            let alpha = u32::from(icon.pixels_rgba8[source_offset + 3]);
            if alpha == 255 {
                frame[target_offset..target_offset + 4]
                    .copy_from_slice(&icon.pixels_rgba8[source_offset..source_offset + 4]);
            } else if alpha > 0 {
                let inverse = 255 - alpha;
                for channel in 0..3 {
                    frame[target_offset + channel] =
                        ((u32::from(icon.pixels_rgba8[source_offset + channel]) * alpha
                            + u32::from(frame[target_offset + channel]) * inverse
                            + 127)
                            / 255) as u8;
                }
                frame[target_offset + 3] = 255;
            }
        }
    }
}

// These low-level draw primitives intentionally accept a full rectangle and target buffer.
/// Draws a line using the same responsive logical coordinate system as the UI.
#[allow(clippy::too_many_arguments)]
fn responsive_line(
    frame: &mut [u8],
    width: u32,
    height: u32,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    thickness: f32,
    scale: f32,
    color: u32,
) {
    let distance = (x2 - x1).abs().max((y2 - y1).abs());
    let steps = (distance * scale).ceil().max(1.0) as usize;
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        let x = x1 + (x2 - x1) * t;
        let y = y1 + (y2 - y1) * t;
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x - thickness * 0.5,
            y - thickness * 0.5,
            thickness,
            thickness,
            scale,
            color,
        );
    }
}

fn responsive_circle_outline(
    frame: &mut [u8],
    width: u32,
    height: u32,
    center_x: f32,
    center_y: f32,
    radius: f32,
    thickness: f32,
    scale: f32,
    color: u32,
) {
    let segments = 40usize;
    let mut previous = (center_x + radius, center_y);
    for segment in 1..=segments {
        let angle = std::f32::consts::TAU * segment as f32 / segments as f32;
        let next = (
            center_x + angle.cos() * radius,
            center_y + angle.sin() * radius,
        );
        responsive_line(
            frame, width, height, previous.0, previous.1, next.0, next.1, thickness, scale, color,
        );
        previous = next;
    }
}

/// Original geometric Aceris navigation glyphs; no third-party icon assets are used.
fn render_console_nav_icon(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    center_x: f32,
    center_y: f32,
    kind: usize,
    color: u32,
) {
    let line = |frame: &mut [u8], x1: f32, y1: f32, x2: f32, y2: f32| {
        responsive_line(frame, width, height, x1, y1, x2, y2, 2.4, scale, color);
    };

    match kind {
        // Home.
        0 => {
            line(
                frame,
                center_x - 13.0,
                center_y - 1.0,
                center_x,
                center_y - 12.0,
            );
            line(
                frame,
                center_x,
                center_y - 12.0,
                center_x + 13.0,
                center_y - 1.0,
            );
            line(
                frame,
                center_x - 9.0,
                center_y - 3.0,
                center_x - 9.0,
                center_y + 12.0,
            );
            line(
                frame,
                center_x + 9.0,
                center_y - 3.0,
                center_x + 9.0,
                center_y + 12.0,
            );
            line(
                frame,
                center_x - 9.0,
                center_y + 12.0,
                center_x + 9.0,
                center_y + 12.0,
            );
            line(
                frame,
                center_x - 2.0,
                center_y + 12.0,
                center_x - 2.0,
                center_y + 3.0,
            );
            line(
                frame,
                center_x + 3.0,
                center_y + 12.0,
                center_x + 3.0,
                center_y + 3.0,
            );
        }
        // Game library / cartridge.
        1 => {
            line(
                frame,
                center_x - 13.0,
                center_y - 8.0,
                center_x + 13.0,
                center_y - 8.0,
            );
            line(
                frame,
                center_x + 13.0,
                center_y - 8.0,
                center_x + 13.0,
                center_y + 8.0,
            );
            line(
                frame,
                center_x + 13.0,
                center_y + 8.0,
                center_x - 13.0,
                center_y + 8.0,
            );
            line(
                frame,
                center_x - 13.0,
                center_y + 8.0,
                center_x - 13.0,
                center_y - 8.0,
            );
            line(
                frame,
                center_x - 8.0,
                center_y - 2.0,
                center_x - 8.0,
                center_y + 4.0,
            );
            line(
                frame,
                center_x - 11.0,
                center_y + 1.0,
                center_x - 5.0,
                center_y + 1.0,
            );
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                center_x + 4.0,
                center_y - 4.0,
                4.0,
                4.0,
                scale,
                2.0,
                color,
            );
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                center_x + 8.0,
                center_y + 2.0,
                4.0,
                4.0,
                scale,
                2.0,
                color,
            );
        }
        // Import folder.
        2 => {
            line(
                frame,
                center_x - 12.0,
                center_y + 5.0,
                center_x + 12.0,
                center_y + 5.0,
            );
            line(
                frame,
                center_x - 12.0,
                center_y + 5.0,
                center_x - 12.0,
                center_y + 10.0,
            );
            line(
                frame,
                center_x + 12.0,
                center_y + 5.0,
                center_x + 12.0,
                center_y + 10.0,
            );
            line(
                frame,
                center_x - 12.0,
                center_y + 10.0,
                center_x + 12.0,
                center_y + 10.0,
            );
            line(frame, center_x, center_y - 12.0, center_x, center_y + 1.0);
            line(
                frame,
                center_x - 6.0,
                center_y - 5.0,
                center_x,
                center_y + 1.0,
            );
            line(
                frame,
                center_x + 6.0,
                center_y - 5.0,
                center_x,
                center_y + 1.0,
            );
        }
        // Favorites.
        3 => {
            let mut points = [(0.0f32, 0.0f32); 10];
            for index in 0..10 {
                let radius = if index % 2 == 0 { 14.0 } else { 6.5 };
                let angle =
                    -std::f32::consts::FRAC_PI_2 + index as f32 * std::f32::consts::PI / 5.0;
                points[index] = (
                    center_x + angle.cos() * radius,
                    center_y + angle.sin() * radius,
                );
            }
            for index in 0..10 {
                let next = (index + 1) % 10;
                line(
                    frame,
                    points[index].0,
                    points[index].1,
                    points[next].0,
                    points[next].1,
                );
            }
        }
        // Recent activity.
        4 => {
            responsive_circle_outline(
                frame, width, height, center_x, center_y, 13.0, 2.4, scale, color,
            );
            line(frame, center_x, center_y, center_x, center_y - 8.0);
            line(frame, center_x, center_y, center_x + 7.0, center_y + 4.0);
        }
        // Homebrew.
        5 => {
            line(
                frame,
                center_x - 4.0,
                center_y - 13.0,
                center_x + 4.0,
                center_y - 13.0,
            );
            line(
                frame,
                center_x - 2.0,
                center_y - 13.0,
                center_x - 2.0,
                center_y - 5.0,
            );
            line(
                frame,
                center_x + 2.0,
                center_y - 13.0,
                center_x + 2.0,
                center_y - 5.0,
            );
            line(
                frame,
                center_x - 2.0,
                center_y - 5.0,
                center_x - 11.0,
                center_y + 10.0,
            );
            line(
                frame,
                center_x + 2.0,
                center_y - 5.0,
                center_x + 11.0,
                center_y + 10.0,
            );
            line(
                frame,
                center_x - 11.0,
                center_y + 10.0,
                center_x + 11.0,
                center_y + 10.0,
            );
            line(
                frame,
                center_x - 7.0,
                center_y + 3.0,
                center_x + 7.0,
                center_y + 3.0,
            );
        }
        // Settings.
        6 => {
            responsive_circle_outline(
                frame, width, height, center_x, center_y, 11.0, 2.2, scale, color,
            );
            responsive_circle_outline(
                frame, width, height, center_x, center_y, 4.0, 2.2, scale, color,
            );
            for index in 0..8 {
                let angle = index as f32 * std::f32::consts::PI / 4.0;
                line(
                    frame,
                    center_x + angle.cos() * 12.0,
                    center_y + angle.sin() * 12.0,
                    center_x + angle.cos() * 16.0,
                    center_y + angle.sin() * 16.0,
                );
            }
        }
        // Power.
        7 => {
            responsive_circle_outline(
                frame,
                width,
                height,
                center_x,
                center_y + 2.0,
                12.0,
                2.4,
                scale,
                color,
            );
            line(frame, center_x, center_y - 15.0, center_x, center_y - 1.0);
        }
        // Aceris fruit mark.
        _ => {
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                center_x - 10.0,
                center_y - 4.0,
                13.0,
                13.0,
                scale,
                6.5,
                brand::ACCENT_RED_LIGHT,
            );
            responsive_rounded_fill(
                frame,
                width as usize,
                height as usize,
                center_x - 1.0,
                center_y - 3.0,
                13.0,
                13.0,
                scale,
                6.5,
                brand::ACCENT_RED,
            );
            responsive_line(
                frame,
                width,
                height,
                center_x - 1.0,
                center_y - 9.0,
                center_x + 6.0,
                center_y - 14.0,
                2.6,
                scale,
                brand::ACCENT_GREEN_LIGHT,
            );
            responsive_line(
                frame,
                width,
                height,
                center_x + 1.0,
                center_y - 9.0,
                center_x + 11.0,
                center_y - 9.0,
                2.6,
                scale,
                brand::ACCENT_GREEN_LIGHT,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_console_hint(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    key: &str,
    label: &str,
    group_width: f32,
    focused: bool,
    text_scale: usize,
) {
    if focused {
        responsive_panel(
            frame,
            width,
            height,
            x - 8.0,
            y - 5.0,
            group_width,
            34.0,
            scale,
            brand::SURFACE_SELECTED,
        );
    }
    responsive_circle_outline(
        frame,
        width,
        height,
        x + 12.0,
        y + 12.0,
        10.5,
        1.8,
        scale,
        if focused {
            brand::TEXT
        } else {
            brand::TEXT_MUTED
        },
    );
    responsive_text_centered(
        frame,
        width,
        height,
        x + 12.0,
        y + 6.0,
        text_scale.max(1),
        key,
        brand::TEXT,
    );
    responsive_text(
        frame,
        width,
        height,
        x + 32.0,
        y + 7.0,
        text_scale,
        label,
        brand::TEXT_MUTED,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_console_setting_option(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    card_width: f32,
    card_height: f32,
    title: &str,
    description: &str,
    value: &str,
    focused: bool,
    body_scale: usize,
    label_scale: usize,
    vertical_scale: f32,
) {
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        card_width,
        card_height,
        scale,
        if focused {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
    );
    if focused {
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x,
            y + 8.0 * vertical_scale,
            3.0,
            (card_height - 16.0 * vertical_scale).max(4.0),
            scale,
            brand::ACCENT_RED_LIGHT,
        );
    }
    responsive_text(
        frame,
        width,
        height,
        x + 14.0,
        y + 20.0 * vertical_scale,
        body_scale,
        title,
        brand::TEXT,
    );
    responsive_text(
        frame,
        width,
        height,
        x + 14.0,
        y + card_height - 14.0 * vertical_scale,
        label_scale,
        description,
        brand::TEXT_MUTED,
    );
    responsive_text_centered(
        frame,
        width,
        height,
        x + card_width - 66.0,
        y + card_height * 0.5 - 4.0 * vertical_scale,
        label_scale.max(1),
        value,
        if focused {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT
        },
    );
}

fn render_console_game_card(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    card_width: f32,
    card_height: f32,
    entry: &Entry,
    cover_image: Option<&CoverImage>,
    selected: bool,
    favorite: bool,
    recent: bool,
    title_scale: usize,
    small_scale: usize,
) {
    if selected {
        responsive_panel(
            frame,
            width,
            height,
            x - 4.0,
            y - 4.0,
            card_width + 8.0,
            card_height + 8.0,
            scale,
            brand::ACCENT_RED_LIGHT,
        );
    }
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        card_width,
        card_height,
        scale,
        if selected {
            brand::SURFACE_SELECTED
        } else {
            brand::SURFACE_CARD
        },
    );
    render_cover_art(
        frame,
        width,
        height,
        scale,
        x + 5.0,
        y + 5.0,
        card_width - 10.0,
        (card_height - 72.0).max(100.0),
        entry,
        cover_image,
        small_scale,
    );

    if recent {
        responsive_panel(
            frame,
            width,
            height,
            x + 8.0,
            y + 8.0,
            36.0,
            17.0,
            scale,
            brand::SUCCESS_SURFACE,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + 26.0,
            y + 12.0,
            small_scale,
            "REC",
            brand::TEXT,
        );
    }
    if favorite {
        responsive_panel(
            frame,
            width,
            height,
            x + card_width - 44.0,
            y + 8.0,
            36.0,
            17.0,
            scale,
            brand::ACCENT_RED,
        );
        responsive_text_centered(
            frame,
            width,
            height,
            x + card_width - 26.0,
            y + 12.0,
            small_scale,
            "FAV",
            brand::TEXT,
        );
    }

    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x + 8.0,
        y + card_height - 66.0,
        card_width - 16.0,
        1.0,
        scale,
        brand::BORDER,
    );
    responsive_text_wrapped_centered(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height - 59.0,
        title_scale.max(small_scale).min(2),
        &entry.title,
        card_width - 24.0,
        2,
        15.0,
        brand::TEXT,
    );
    let extension = entry
        .path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("3ds");
    responsive_text_centered(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height - 17.0,
        small_scale,
        &format!(".{}", extension.to_ascii_uppercase()),
        if selected {
            brand::ACCENT_RED_LIGHT
        } else {
            brand::TEXT_MUTED
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn render_console_empty_card(
    frame: &mut [u8],
    width: u32,
    height: u32,
    scale: f32,
    x: f32,
    y: f32,
    card_width: f32,
    card_height: f32,
    small_scale: usize,
) {
    responsive_panel(
        frame,
        width,
        height,
        x,
        y,
        card_width,
        card_height,
        scale,
        brand::SURFACE_CARD,
    );
    responsive_circle_outline(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height * 0.38,
        22.0,
        2.4,
        scale,
        brand::ACCENT_GREEN_LIGHT,
    );
    responsive_line(
        frame,
        width,
        height,
        x + card_width * 0.5 - 9.0,
        y + card_height * 0.38,
        x + card_width * 0.5 + 9.0,
        y + card_height * 0.38,
        2.4,
        scale,
        brand::ACCENT_GREEN_LIGHT,
    );
    responsive_line(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height * 0.38 - 9.0,
        x + card_width * 0.5,
        y + card_height * 0.38 + 9.0,
        2.4,
        scale,
        brand::ACCENT_GREEN_LIGHT,
    );
    responsive_text_centered(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height * 0.70,
        small_scale,
        "IMPORTAR JOGOS",
        brand::TEXT,
    );
    responsive_text_centered(
        frame,
        width,
        height,
        x + card_width * 0.5,
        y + card_height * 0.78,
        small_scale,
        "SELECIONAR PASTA",
        brand::TEXT_MUTED,
    );
}

fn responsive_fill(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
    rect_width: f32,
    rect_height: f32,
    scale: f32,
    color: u32,
) {
    let left = (x * scale).floor().max(0.0) as usize;
    let top = (y * scale).floor().max(0.0) as usize;
    let right = ((x + rect_width) * scale).ceil().min(width as f32) as usize;
    let bottom = ((y + rect_height) * scale).ceil().min(height as f32) as usize;
    let pixel = [(color >> 16) as u8, (color >> 8) as u8, color as u8, 255];
    if left >= right
        || top >= bottom
        || frame.len() != width.saturating_mul(height).saturating_mul(4)
    {
        return;
    }
    for row in top..bottom {
        let start = (row * width + left) * 4;
        let end = (row * width + right) * 4;
        for rgba in frame[start..end].chunks_exact_mut(4) {
            rgba.copy_from_slice(&pixel);
        }
    }
}

/// Fills a responsive vertical gradient using only the Aceris semantic palette.
#[allow(clippy::too_many_arguments)]
fn responsive_vertical_gradient(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
    rect_width: f32,
    rect_height: f32,
    scale: f32,
    top_color: u32,
    bottom_color: u32,
) {
    if width == 0
        || height == 0
        || !scale.is_finite()
        || scale <= 0.0
        || !x.is_finite()
        || !y.is_finite()
        || !rect_width.is_finite()
        || !rect_height.is_finite()
        || rect_width <= 0.0
        || rect_height <= 0.0
        || frame.len() != width.saturating_mul(height).saturating_mul(4)
    {
        return;
    }

    let left = (x * scale).floor().max(0.0) as usize;
    let top = (y * scale).floor().max(0.0) as usize;
    let right = ((x + rect_width) * scale).ceil().min(width as f32) as usize;
    let bottom = ((y + rect_height) * scale).ceil().min(height as f32) as usize;
    if left >= right || top >= bottom {
        return;
    }

    let rows = bottom - top;
    for row in top..bottom {
        let progress = if rows <= 1 {
            0.0
        } else {
            (row - top) as f32 / (rows - 1) as f32
        };
        let channel = |shift: u32| {
            let start = ((top_color >> shift) & 0xff) as f32;
            let end = ((bottom_color >> shift) & 0xff) as f32;
            (start + (end - start) * progress).round().clamp(0.0, 255.0) as u8
        };
        let pixel = [channel(16), channel(8), channel(0), 255];
        let start = (row * width + left) * 4;
        let end = (row * width + right) * 4;
        for rgba in frame[start..end].chunks_exact_mut(4) {
            rgba.copy_from_slice(&pixel);
        }
    }
}

/// Fills a rounded RGBA rectangle using row spans, keeping card rendering
/// inexpensive on the shared PC and Android UI path.
#[allow(clippy::too_many_arguments)]
fn responsive_rounded_fill(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
    rect_width: f32,
    rect_height: f32,
    scale: f32,
    radius: f32,
    color: u32,
) {
    if width == 0
        || height == 0
        || !scale.is_finite()
        || scale <= 0.0
        || frame.len() != width.saturating_mul(height).saturating_mul(4)
    {
        return;
    }
    let left = (x * scale).floor().max(0.0) as usize;
    let top = (y * scale).floor().max(0.0) as usize;
    let right = ((x + rect_width) * scale).ceil().min(width as f32) as usize;
    let bottom = ((y + rect_height) * scale).ceil().min(height as f32) as usize;
    if left >= right || top >= bottom {
        return;
    }
    let rect_w = (right - left) as f32;
    let rect_h = (bottom - top) as f32;
    let corner = (radius * scale)
        .max(0.0)
        .min(rect_w * 0.5)
        .min(rect_h * 0.5);
    let red = (color >> 16) as u8;
    let green = (color >> 8) as u8;
    let blue = color as u8;
    for row in top..bottom {
        let local_y = (row - top) as f32 + 0.5;
        let distance = if local_y < corner {
            corner - local_y
        } else if local_y > rect_h - corner {
            local_y - (rect_h - corner)
        } else {
            0.0
        };
        let inset = if distance > 0.0 && corner > 0.0 {
            (corner - (corner * corner - distance * distance).max(0.0).sqrt()).ceil() as usize
        } else {
            0
        };
        let row_left = left.saturating_add(inset).min(right);
        let row_right = right.saturating_sub(inset).max(row_left);
        let start = (row * width + row_left) * 4;
        let end = (row * width + row_right) * 4;
        for pixel in frame[start..end].chunks_exact_mut(4) {
            pixel.copy_from_slice(&[red, green, blue, 255]);
        }
    }
}

// Panels share the target geometry directly to avoid transient layout allocations.
#[allow(clippy::too_many_arguments)]
fn responsive_panel(
    frame: &mut [u8],
    width: u32,
    height: u32,
    x: f32,
    y: f32,
    rect_width: f32,
    rect_height: f32,
    scale: f32,
    color: u32,
) {
    // Shared shape tokens keep cards, settings panels and controls visually
    // consistent while allowing the design system to evolve in one place.
    responsive_rounded_fill(
        frame,
        width as usize,
        height as usize,
        x + ui::shape::PANEL_SHADOW_X,
        y + ui::shape::PANEL_SHADOW_Y,
        rect_width,
        rect_height,
        scale,
        ui::shape::PANEL_RADIUS,
        brand::SURFACE_SHADOW,
    );
    responsive_rounded_fill(
        frame,
        width as usize,
        height as usize,
        x,
        y,
        rect_width,
        rect_height,
        scale,
        ui::shape::PANEL_BORDER_RADIUS,
        brand::BORDER,
    );
    responsive_rounded_fill(
        frame,
        width as usize,
        height as usize,
        x + ui::shape::PANEL_CONTENT_INSET,
        y + ui::shape::PANEL_CONTENT_INSET,
        rect_width - ui::shape::PANEL_CONTENT_INSET * 2.0,
        rect_height - ui::shape::PANEL_CONTENT_INSET * 2.0,
        scale,
        ui::shape::PANEL_CONTENT_RADIUS,
        color,
    );
}

fn responsive_settings_focus_marker(
    frame: &mut [u8],
    width: u32,
    height: u32,
    x: f32,
    y: f32,
    rect_width: f32,
    scale: f32,
    focused: bool,
) {
    if focused {
        responsive_fill(
            frame,
            width as usize,
            height as usize,
            x + 8.0,
            y + 2.0,
            (rect_width - 16.0).max(0.0),
            2.0,
            scale,
            brand::ACCENT_RED_LIGHT,
        );
    }
}

// Text coordinates and scale are explicit so all frontend layouts use the same renderer.
#[allow(clippy::too_many_arguments)]
fn responsive_text(
    frame: &mut [u8],
    width: u32,
    height: u32,
    x: f32,
    y: f32,
    text_scale: usize,
    text: &str,
    color: u32,
) {
    let Some((_, ui_scale, _, _)) = responsive_metrics(width, height) else {
        return;
    };
    let text_scale = text_scale.max(1);
    let weight = if text_scale >= 2 {
        font::TextWeight::Semibold
    } else {
        font::TextWeight::Regular
    };
    font::draw_text_with_weight(
        frame,
        width as usize,
        height as usize,
        (x * ui_scale).round() as i32,
        (y * ui_scale).round() as i32,
        text_scale,
        text,
        brand::rgb(color),
        weight,
    );
}

/// Fits text into a small number of lines using the active font's real metrics.
fn wrap_text_to_width(
    text: &str,
    max_width: usize,
    text_scale: usize,
    weight: font::TextWeight,
    max_lines: usize,
) -> Vec<String> {
    let max_width = max_width.max(1);
    let max_lines = max_lines.max(1);
    let measure = |value: &str| font::measure_text_with_weight(value, text_scale, weight);
    let mut lines = Vec::with_capacity(max_lines);
    let mut current = String::new();
    let mut overflow = false;

    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if measure(&candidate) <= max_width {
            current = candidate;
            continue;
        }

        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            if lines.len() >= max_lines {
                overflow = true;
                break;
            }
        }

        if measure(word) <= max_width {
            current = word.to_owned();
        } else {
            current = truncate_text_to_width(word, max_width, text_scale, weight);
            overflow = true;
            break;
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    if overflow {
        if let Some(last) = lines.last_mut() {
            *last = truncate_text_to_width(last, max_width, text_scale, weight);
        }
    }
    lines
}

/// Truncates at a glyph boundary and keeps an ellipsis inside the measured width.
fn truncate_text_to_width(
    text: &str,
    max_width: usize,
    text_scale: usize,
    weight: font::TextWeight,
) -> String {
    let max_width = max_width.max(1);
    if text.ends_with('…') && font::measure_text_with_weight(text, text_scale, weight) <= max_width
    {
        return text.to_owned();
    }
    let mut fitted = String::new();
    for character in text.chars() {
        let candidate = format!("{fitted}{character}…");
        if font::measure_text_with_weight(&candidate, text_scale, weight) > max_width {
            break;
        }
        fitted.push(character);
    }
    format!("{fitted}…")
}

/// Draws text centred on a logical X coordinate in up to a fixed number of lines.
#[allow(clippy::too_many_arguments)]
fn responsive_text_wrapped_centered(
    frame: &mut [u8],
    width: u32,
    height: u32,
    center_x: f32,
    y: f32,
    text_scale: usize,
    text: &str,
    max_logical_width: f32,
    max_lines: usize,
    line_step: f32,
    color: u32,
) -> usize {
    let Some((_, ui_scale, _, _)) = responsive_metrics(width, height) else {
        return 0;
    };
    let text_scale = text_scale.max(1);
    let weight = if text_scale >= 2 {
        font::TextWeight::Semibold
    } else {
        font::TextWeight::Regular
    };
    let max_width = (max_logical_width * ui_scale).floor().max(1.0) as usize;
    let lines = wrap_text_to_width(text, max_width, text_scale, weight, max_lines);
    for (index, line) in lines.iter().enumerate() {
        responsive_text_centered(
            frame,
            width,
            height,
            center_x,
            y + index as f32 * line_step,
            text_scale,
            line,
            color,
        );
    }
    lines.len()
}

/// Draws text centred on a logical X coordinate, accounting for the UI scale.
#[allow(clippy::too_many_arguments)]
fn responsive_text_centered(
    frame: &mut [u8],
    width: u32,
    height: u32,
    center_x: f32,
    y: f32,
    text_scale: usize,
    text: &str,
    color: u32,
) {
    let Some((_, ui_scale, logical_width, _)) = responsive_metrics(width, height) else {
        return;
    };
    let text_scale = text_scale.max(1);
    let weight = if text_scale >= 2 {
        font::TextWeight::Semibold
    } else {
        font::TextWeight::Regular
    };
    let glyph_width = font::measure_text_with_weight(text, text_scale, weight) as f32;
    let logical_text_width = glyph_width / ui_scale;
    let x = (center_x - logical_text_width * 0.5).clamp(0.0, logical_width);
    responsive_text(frame, width, height, x, y, text_scale, text, color);
}

/// Vertical span (logical units) of the portrait empty-library refresh button;
/// shared by drawing and hit-testing so the two cannot drift apart again.
fn empty_library_refresh_band(logical_height: f32) -> (f32, f32) {
    const CARD_TOP: f32 = 250.0;
    if logical_height < 720.0 {
        (CARD_TOP + 226.0, CARD_TOP + 226.0 + 44.0)
    } else {
        (CARD_TOP + 308.0, CARD_TOP + 308.0 + 52.0)
    }
}

fn responsive_folder_icon(frame: &mut [u8], width: u32, height: u32, x: f32, y: f32, scale: f32) {
    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x - 36.0,
        y - 12.0,
        72.0,
        48.0,
        scale,
        brand::ACCENT_GREEN_LIGHT,
    );
    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x - 29.0,
        y - 21.0,
        34.0,
        14.0,
        scale,
        brand::ACCENT_GREEN_LIGHT,
    );
    responsive_fill(
        frame,
        width as usize,
        height as usize,
        x - 31.0,
        y - 7.0,
        62.0,
        38.0,
        scale,
        brand::SURFACE_CARD,
    );
}

fn blend_pixel(canvas: &mut [u8], x: i32, y: i32, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
        return;
    }
    let at = (y as usize * WIDTH + x as usize) * 4;
    for channel in 0..3 {
        canvas[at + channel] =
            (color[channel] as f32 * alpha + canvas[at + channel] as f32 * (1.0 - alpha)) as u8;
    }
}

fn rgb(color: u32) -> [u8; 3] {
    [(color >> 16) as u8, (color >> 8) as u8, color as u8]
}

fn fill(canvas: &mut [u8], x: i32, y: i32, width: i32, height: i32, color: [u8; 3]) {
    for py in y.max(0)..(y + height).min(HEIGHT as i32) {
        for px in x.max(0)..(x + width).min(WIDTH as i32) {
            let at = (py as usize * WIDTH + px as usize) * 4;
            canvas[at..at + 3].copy_from_slice(&color);
        }
    }
}

/// Shortens `text` to `max` characters, ending in `...` when cut.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(3);
    text.chars().take(keep).collect::<String>() + "..."
}

/// Keeps the last `max` characters, starting with `...` when cut.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(3);
    "...".to_string() + &text.chars().skip(count - keep).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::super::frontend::{self, ORIENTATION_PORTRAIT, VirtualControlOffset};
    use super::*;

    /// Gives each test library its own persisted settings directory.
    ///
    /// Library view preferences are intentionally persisted by production code;
    /// sharing a fixed `/games/.aceris` path made parallel tests race on Windows.
    fn test_settings_directory() -> String {
        static NEXT_DIRECTORY: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let test_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let safe_test_name = test_name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let directory = std::env::temp_dir().join(format!(
            "aceris-test-{safe_test_name}-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&directory);
        directory.display().to_string()
    }

    fn tiny_bmp_cover() -> Vec<u8> {
        let mut bytes = vec![0u8; 70];
        bytes[..2].copy_from_slice(b"BM");
        let file_size = bytes.len() as u32;
        bytes[2..6].copy_from_slice(&file_size.to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&2i32.to_le_bytes());
        bytes[22..26].copy_from_slice(&2i32.to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
        bytes[30..34].copy_from_slice(&0u32.to_le_bytes());
        bytes[34..38].copy_from_slice(&16u32.to_le_bytes());
        bytes[54..70]
            .copy_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0]);
        bytes
    }

    #[test]
    fn decodes_local_bmp_cover_art_with_correct_row_order_and_colors() {
        let image = parse_bmp_cover(&tiny_bmp_cover()).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert!(image.is_custom_art);
        assert_eq!(&image.pixels_rgba8[0..4], &[255, 0, 0, 255]);
        assert_eq!(&image.pixels_rgba8[4..8], &[0, 255, 0, 255]);
        assert_eq!(&image.pixels_rgba8[8..12], &[0, 0, 255, 255]);
        assert_eq!(&image.pixels_rgba8[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn rejects_unsupported_or_truncated_bmp_cover_art() {
        let mut unsupported = tiny_bmp_cover();
        unsupported[28..30].copy_from_slice(&8u16.to_le_bytes());
        assert!(parse_bmp_cover(&unsupported).is_none());

        let mut truncated = tiny_bmp_cover();
        truncated.truncate(60);
        assert!(parse_bmp_cover(&truncated).is_none());
    }

    #[test]
    fn library_uses_custom_bmp_sidecar_artwork() {
        let dir = std::env::temp_dir().join(format!("aceris-cover-sidecar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let game_path = dir.join("Pokemon Ultra Sun.3ds");
        fs::write(&game_path, b"fixture").unwrap();
        fs::write(game_path.with_extension("cover.bmp"), tiny_bmp_cover()).unwrap();

        let library = Library::new(
            vec![Entry {
                title: "Pokemon Ultra Sun".into(),
                path: game_path.clone(),
            }],
            dir.display().to_string(),
        );
        let cover = library.cover_images.get(&game_path).unwrap();
        assert!(cover.is_custom_art);
        assert_eq!((cover.width, cover.height), (2, 2));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_uses_custom_png_cover_from_covers_directory() {
        let dir = std::env::temp_dir().join(format!("aceris-cover-png-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("covers")).unwrap();
        let game_path = dir.join("Pokemon Ultra Sun.3ds");
        fs::write(&game_path, b"fixture").unwrap();

        let rgba = [
            240, 30, 40, 255, 240, 30, 40, 255, 240, 30, 40, 255, 240, 30, 40, 255,
        ];
        let png = super::super::png::encode_rgba8(2, 2, &rgba).unwrap();
        fs::write(dir.join("covers").join("Pokemon Ultra Sun.png"), png).unwrap();

        let library = Library::new(
            vec![Entry {
                title: "Pokemon Ultra Sun".into(),
                path: game_path.clone(),
            }],
            dir.display().to_string(),
        );
        let cover = library.cover_images.get(&game_path).unwrap();
        assert!(cover.is_custom_art);
        assert_eq!((cover.width, cover.height), (2, 2));
        assert_eq!(&cover.pixels_rgba8[..4], &[240, 30, 40, 255]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cover_image_renderer_scales_rgba_pixels_without_distorting_aspect_ratio() {
        let icon = CoverImage {
            width: 2,
            height: 2,
            pixels_rgba8: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
            is_custom_art: false,
        };
        let (width, height) = (4u32, 4u32);
        let mut frame = vec![0u8; width as usize * height as usize * 4];

        draw_cover_image(&mut frame, width, height, 1.0, 0.0, 0.0, 4.0, 4.0, &icon);

        let pixel = |x: usize, y: usize| {
            let offset = (y * width as usize + x) * 4;
            &frame[offset..offset + 4]
        };
        assert_eq!(pixel(0, 0), &[255, 0, 0, 255]);
        assert_eq!(pixel(3, 0), &[0, 255, 0, 255]);
        assert_eq!(pixel(0, 3), &[0, 0, 255, 255]);
        assert_eq!(pixel(3, 3), &[255, 255, 255, 255]);
    }

    #[test]
    fn library_reload_caches_smdh_sidecar_for_3dsx_homebrew() {
        let dir = std::env::temp_dir().join(format!("aceris-smdh-sidecar-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let game_path = dir.join("homebrew.3dsx");
        fs::write(&game_path, b"fixture").unwrap();
        let mut library = Library::new(
            vec![Entry {
                title: "Homebrew".into(),
                path: game_path.clone(),
            }],
            dir.display().to_string(),
        );
        assert!(!library.cover_images.contains_key(&game_path));

        let mut smdh = vec![0u8; SMDH_FILE_SIZE];
        smdh[..4].copy_from_slice(b"SMDH");
        for (index, unit) in "Aceris Homebrew".encode_utf16().enumerate() {
            let offset = 0x08 + index * 2;
            smdh[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        }
        for (index, unit) in "OpenAI Test Studio".encode_utf16().enumerate() {
            let offset = 0x08 + 0x180 + index * 2;
            smdh[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        }
        smdh[0x24C0..0x24C2].copy_from_slice(&0xF800u16.to_le_bytes());
        fs::write(dir.join("homebrew.smdh"), smdh).unwrap();

        library.reload();
        assert_eq!(library.cover_images.len(), 1);
        assert_eq!(library.smdh_titles.len(), 1);
        let scanned_game_path = &library.entries.first().unwrap().path;
        let icon = library.cover_images.get(scanned_game_path).unwrap();
        assert_eq!((icon.width, icon.height), (48, 48));
        assert_eq!(&icon.pixels_rgba8[..4], &[255, 0, 0, 255]);
        assert!(!icon.is_custom_art);
        assert_eq!(library.entries[0].title, "Aceris Homebrew");
        let title = library.smdh_titles.get(scanned_game_path).unwrap();
        assert_eq!(title.short_description, "Aceris Homebrew");
        assert_eq!(title.publisher, "OpenAI Test Studio");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_skips_malformed_ncsd_images_when_caching_icons() {
        let dir =
            std::env::temp_dir().join(format!("aceris-ncsd-icon-invalid-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let three_ds = dir.join("invalid.3ds");
        let cci = dir.join("invalid.cci");
        fs::write(&three_ds, b"not an NCSD image").unwrap();
        fs::write(&cci, b"not an NCSD image").unwrap();

        let library = Library::new(
            vec![
                Entry {
                    title: "Invalid cartridge image".into(),
                    path: three_ds,
                },
                Entry {
                    title: "Invalid CCI image".into(),
                    path: cci,
                },
            ],
            dir.display().to_string(),
        );

        assert!(library.cover_images.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn responsive_panels_render_shadow_outline_and_surface() {
        let (width, height) = (100, 60);
        let mut frame = vec![0u8; width * height * 4];
        responsive_panel(
            &mut frame,
            width as u32,
            height as u32,
            10.0,
            10.0,
            40.0,
            24.0,
            1.0,
            brand::SURFACE_PANEL,
        );

        let pixel = |x: usize, y: usize| {
            let offset = (y * width + x) * 4;
            [frame[offset], frame[offset + 1], frame[offset + 2]]
        };
        assert_eq!(pixel(50, 20), brand::rgb(brand::SURFACE_SHADOW));
        assert_eq!(pixel(51, 20), [0, 0, 0]);
        assert_eq!(pixel(10, 10), [0, 0, 0]);
        assert_eq!(pixel(10, 20), brand::rgb(brand::BORDER));
        assert_eq!(pixel(15, 15), brand::rgb(brand::SURFACE_PANEL));
        assert_eq!(pixel(18, 12), brand::rgb(brand::SURFACE_PANEL));
        assert_eq!(pixel(18, 32), brand::rgb(brand::SURFACE_PANEL));
    }

    #[test]
    fn responsive_text_coordinates_follow_the_surface_scale() {
        let (width, height) = (800, 1200);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        responsive_text(&mut frame, width, height, 10.0, 10.0, 2, "A", 0xE5173F);

        // Compare against the same font renderer at the expected 2x physical
        // coordinates. This validates the responsive transform without
        // assuming a particular glyph edge or whichever typeface is selected.
        let mut expected = vec![0u8; width as usize * height as usize * 4];
        font::draw_text_with_weight(
            &mut expected,
            width as usize,
            height as usize,
            20,
            20,
            2,
            "A",
            [0xE5, 0x17, 0x3F],
            font::TextWeight::Semibold,
        );
        assert_eq!(frame, expected);

        let mut unscaled = vec![0u8; width as usize * height as usize * 4];
        font::draw_text_with_weight(
            &mut unscaled,
            width as usize,
            height as usize,
            10,
            10,
            2,
            "A",
            [0xE5, 0x17, 0x3F],
            font::TextWeight::Semibold,
        );
        assert_ne!(frame, unscaled);
    }

    #[test]
    fn responsive_centered_text_uses_measured_bitmap_width() {
        let (width, height) = (800, 1200);
        let mut frame = vec![0u8; width as usize * height as usize * 4];
        responsive_text_centered(&mut frame, width, height, 200.0, 40.0, 2, "OK", 0xF5EEF8);
        assert!(
            frame
                .chunks_exact(4)
                .any(|pixel| pixel[..3] == [0xF5, 0xEE, 0xF8])
        );
    }

    #[test]
    fn responsive_background_is_cover_cropped_and_invalid_frames_are_ignored() {
        let library = Library::new(Vec::new(), test_settings_directory());
        let (width, height) = (800, 1200);
        let plain = library.render_responsive(width, height);
        let background = vec![240u8; WIDTH * HEIGHT * 4];
        let with_background =
            library.render_responsive_with_background(width, height, Some(&background));
        assert_ne!(plain, with_background);
        assert_eq!(with_background.len(), plain.len());

        let invalid = library.render_responsive_with_background(width, height, Some(&[255; 16]));
        assert_eq!(invalid, plain);
    }

    #[test]
    fn responsive_launcher_fills_phone_and_desktop_surfaces() {
        let library = Library::new(Vec::new(), test_settings_directory());
        for (width, height) in [(689, 1536), (960, 600), (1920, 1080)] {
            let frame = library.render_responsive(width, height);
            assert_eq!(frame.len(), width as usize * height as usize * 4);
            assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
        }
    }

    #[test]
    fn responsive_navigation_filters_games_and_homebrew_and_refreshes_settings() {
        let dir = std::env::temp_dir().join(format!("aceris-responsive-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sample.3dsx"), b"fixture").unwrap();
        fs::write(dir.join("retail.3ds"), b"fixture").unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Games);

        // Refresh from the library header while the Games section is selected.
        assert_eq!(
            library.click_responsive(680, 384, 800, 1200),
            ClickResult::Ignored
        );
        assert_eq!(library.entries().len(), 2);
        assert_eq!(library.visible_entry_count(), 1);
        assert_eq!(
            library.selected_entry().unwrap().path.extension().unwrap(),
            "3ds"
        );

        // Switch to Homebrew and verify the .3dsx-only filter.
        assert_eq!(
            library.click_responsive(400, 250, 800, 1200),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Homebrew);
        assert_eq!(library.visible_entry_count(), 1);
        assert_eq!(
            library.selected_entry().unwrap().path.extension().unwrap(),
            "3dsx"
        );

        // Settings exposes the same real refresh action.
        assert_eq!(
            library.click_responsive(700, 250, 800, 1200),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Settings);
        assert_eq!(
            library.click_responsive(400, 1_040, 800, 1200),
            ClickResult::Ignored
        );
        assert!(library.status.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn favorites_and_recent_are_restored_after_reopening_the_library() {
        let dir =
            std::env::temp_dir().join(format!("aceris-library-persistence-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let alpha = dir.join("alpha.3ds");
        let beta = dir.join("beta.3ds");
        fs::write(&alpha, b"fixture").unwrap();
        fs::write(&beta, b"fixture").unwrap();

        {
            let mut library = Library::new(scan_games(&dir), dir.display().to_string());
            library.select_page(LibraryPage::Games);
            assert!(library.toggle_selected_favorite());
            library.mark_launched(&beta);
        }

        let reopened = Library::new(scan_games(&dir), dir.display().to_string());
        assert_eq!(reopened.favorite_count(), 1);
        assert_eq!(reopened.recent_count(), 1);
        assert_eq!(
            fs::read_to_string(dir.join(".aceris").join("favorites.txt")).unwrap(),
            library_path_id(&alpha).unwrap()
        );
        assert_eq!(
            fs::read_to_string(dir.join(".aceris").join("recent.txt")).unwrap(),
            library_path_id(&beta).unwrap()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_view_and_sort_preferences_survive_reopening() {
        let dir =
            std::env::temp_dir().join(format!("aceris-library-preferences-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let games = vec![
            Entry {
                title: "Alpha".to_string(),
                path: dir.join("alpha.3ds"),
            },
            Entry {
                title: "Beta".to_string(),
                path: dir.join("beta.3ds"),
            },
        ];

        {
            let mut library = Library::new(games.clone(), dir.display().to_string());
            library.select_page(LibraryPage::Games);
            assert!(!library.is_list_view());
            assert!(!library.sort_descending);
            library.toggle_view_mode();
            library.toggle_sort_order();
            assert!(library.is_list_view());
            assert!(library.sort_descending);
        }

        let reopened = Library::new(games, dir.display().to_string());
        assert!(reopened.is_list_view());
        assert!(reopened.sort_descending);
        assert_eq!(
            fs::read_to_string(dir.join(".aceris").join(LIBRARY_PREFERENCES_FILE)).unwrap(),
            format!("{LIBRARY_PREFERENCES_MAGIC}\nview=list\nsort=za\n")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_library_preferences_fall_back_to_safe_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "aceris-library-preferences-invalid-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(LIBRARY_PREFERENCES_FILE),
            format!("{LIBRARY_PREFERENCES_MAGIC}\nview=unknown\nsort=za\n"),
        )
        .unwrap();
        let preferences = load_library_preferences(&dir);
        assert_eq!(preferences, LibraryPreferences::default());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn favorites_and_recent_distinguish_same_filename_in_different_roots() {
        let root =
            std::env::temp_dir().join(format!("aceris-duplicate-names-{}", std::process::id()));
        let secondary = root.join("secondary");
        fs::create_dir_all(&secondary).unwrap();
        let primary_game = root.join("shared.3ds");
        let secondary_game = secondary.join("shared.3ds");
        fs::write(&primary_game, b"primary").unwrap();
        fs::write(&secondary_game, b"secondary").unwrap();

        let entries = vec![
            Entry {
                title: "Primary".into(),
                path: primary_game.clone(),
            },
            Entry {
                title: "Secondary".into(),
                path: secondary_game.clone(),
            },
        ];
        let mut library = Library::new(entries.clone(), root.display().to_string());
        library.select_page(LibraryPage::Games);
        library.move_selection(1);
        assert_eq!(library.selected_entry().unwrap().path, secondary_game);
        assert!(library.toggle_selected_favorite());
        assert!(library.is_favorite(&entries[1]));
        assert!(!library.is_favorite(&entries[0]));

        library.mark_launched(&primary_game);
        library.mark_launched(&secondary_game);
        assert_eq!(library.recent_count(), 2);
        library.select_page(LibraryPage::Recent);
        assert_eq!(library.selected_entry().unwrap().path, secondary_game);
        library.select_page(LibraryPage::Home);
        assert_eq!(library.selected_entry().unwrap().path, secondary_game);

        let reopened = Library::new(entries, root.display().to_string());
        assert!(reopened.is_favorite(&reopened.entries()[1]));
        assert!(!reopened.is_favorite(&reopened.entries()[0]));
        assert_eq!(reopened.recent_count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_filename_ids_migrate_to_the_original_games_folder() {
        let root =
            std::env::temp_dir().join(format!("aceris-legacy-library-ids-{}", std::process::id()));
        let secondary = root.join("secondary");
        let settings = root.join(".aceris");
        fs::create_dir_all(&secondary).unwrap();
        fs::create_dir_all(&settings).unwrap();
        let primary_game = root.join("legacy.3ds");
        let secondary_game = secondary.join("legacy.3ds");
        fs::write(&primary_game, b"primary").unwrap();
        fs::write(&secondary_game, b"secondary").unwrap();
        fs::write(settings.join("favorites.txt"), "legacy.3ds").unwrap();
        fs::write(settings.join("recent.txt"), "legacy.3ds").unwrap();

        let entries = vec![
            Entry {
                title: "Primary".into(),
                path: primary_game.clone(),
            },
            Entry {
                title: "Secondary".into(),
                path: secondary_game.clone(),
            },
        ];
        let mut library = Library::new(entries.clone(), root.display().to_string());
        assert!(library.is_favorite(&entries[0]));
        assert!(!library.is_favorite(&entries[1]));
        library.select_page(LibraryPage::Recent);
        assert_eq!(library.selected_entry().unwrap().path, primary_game);
        assert_eq!(
            fs::read_to_string(settings.join("favorites.txt")).unwrap(),
            library_path_id(&primary_game).unwrap()
        );
        assert_eq!(
            fs::read_to_string(settings.join("recent.txt")).unwrap(),
            library_path_id(&primary_game).unwrap()
        );

        // A newly favourited file with the same basename remains independent.
        library.select_page(LibraryPage::Games);
        library.move_selection(1);
        assert!(library.toggle_selected_favorite());
        assert!(library.is_favorite(&entries[0]));
        assert!(library.is_favorite(&entries[1]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn favorite_count_ignores_files_missing_from_the_game_folder() {
        let dir =
            std::env::temp_dir().join(format!("aceris-favorite-count-{}", std::process::id()));
        fs::create_dir_all(dir.join(".aceris")).unwrap();
        fs::write(dir.join("alpha.3ds"), b"fixture").unwrap();
        fs::write(
            dir.join(".aceris").join("favorites.txt"),
            "alpha.3ds\nremoved.3ds",
        )
        .unwrap();

        let library = Library::new(scan_games(&dir), dir.display().to_string());
        assert_eq!(library.favorite_count(), 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn landscape_settings_toolbar_refresh_matches_its_visible_bounds() {
        let dir =
            std::env::temp_dir().join(format!("aceris-landscape-settings-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sample.3ds"), b"fixture").unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);

        // The Library Settings panel exposes a compact refresh action beside its title.
        assert_eq!(
            library.click_responsive(700, 267, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.entries().len(), 1);
        assert!(library.status_message().is_some());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_continue_uses_the_most_recent_game() {
        let dir = std::env::temp_dir().join(format!("aceris-home-recent-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("latest.3ds");
        fs::write(&path, b"fixture").unwrap();
        let entry = Entry {
            title: "Latest game".into(),
            path: path.clone(),
        };
        let mut library = Library::new(vec![entry], dir.display().to_string());
        assert_eq!(library.page(), LibraryPage::Home);
        assert_eq!(library.selected_entry().unwrap().title, "Latest game");
        library.mark_launched(&path);
        assert_eq!(library.selected_entry().unwrap().title, "Latest game");
        assert_eq!(
            library.click_responsive(100, 200, 1000, 600),
            ClickResult::Activated
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_exposes_imported_games_before_first_launch() {
        let dir =
            std::env::temp_dir().join(format!("aceris-home-first-launch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ready.3ds");
        fs::write(&path, b"fixture").unwrap();
        let entry = Entry {
            title: "Ready game".into(),
            path: path.clone(),
        };
        let mut library = Library::new(vec![entry], dir.display().to_string());

        assert_eq!(library.home_entries().len(), 1);
        assert_eq!(library.selected_entry().unwrap().title, "Ready game");
        assert_eq!(
            library.click_responsive(100, 200, 1000, 600),
            ClickResult::Activated
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn motion_speed_persists_cycles_and_scales_the_shelf_easing() {
        let dir = std::env::temp_dir().join(format!("aceris-motion-speed-{}", std::process::id()));
        let settings = dir.join(".aceris");
        fs::create_dir_all(&settings).unwrap();
        let mut library = Library::from_scan_settings(&settings, &dir);
        assert_eq!(library.ui_preferences.motion_speed, MotionSpeed::Normal);
        library.cycle_ui_motion_speed();
        assert_eq!(library.ui_preferences.motion_speed, MotionSpeed::Quick);
        library.cycle_ui_motion_speed();
        assert_eq!(library.ui_preferences.motion_speed, MotionSpeed::Relaxed);
        let reloaded = load_ui_preferences(&settings);
        assert_eq!(reloaded.motion_speed, MotionSpeed::Relaxed);
        assert!(MotionSpeed::Quick.rate_scale() > MotionSpeed::Normal.rate_scale());
        assert!(MotionSpeed::Normal.rate_scale() > MotionSpeed::Relaxed.rate_scale());
        // Files written before the option existed still load with the default.
        fs::write(
            settings.join(UI_PREFERENCES_FILE),
            "ACERIS_UI_PREFERENCES_V1\nlanguage=pt-BR\ntheme=aceris\nmotion=true\n",
        )
        .unwrap();
        assert_eq!(
            load_ui_preferences(&settings).motion_speed,
            MotionSpeed::Normal
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn shoulder_buttons_switch_sections_on_settings_and_collections() {
        use crate::launcher_nav::{NAV_SECTION_NEXT, NAV_SECTION_PREV};
        let dir = std::env::temp_dir().join(format!("aceris-shoulder-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Games);
        library.apply_navigation(NAV_SECTION_NEXT, 1000, 600);
        assert_eq!(library.page(), LibraryPage::Recent);
        library.apply_navigation(NAV_SECTION_NEXT, 1000, 600);
        assert_eq!(library.page(), LibraryPage::Homebrew);
        library.apply_navigation(NAV_SECTION_NEXT, 1000, 600);
        assert_eq!(
            library.page(),
            LibraryPage::Homebrew,
            "stops at the last tab"
        );
        library.apply_navigation(NAV_SECTION_PREV, 1000, 600);
        assert_eq!(library.page(), LibraryPage::Recent);
        library.select_page(LibraryPage::Settings);
        library.apply_navigation(NAV_SECTION_NEXT, 1000, 600);
        assert_eq!(library.settings_section, SettingsSection::Performance);
        library.apply_navigation(NAV_SECTION_PREV, 1000, 600);
        assert_eq!(library.settings_section, SettingsSection::Library);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn page_and_section_changes_play_an_entrance_that_reduced_motion_skips() {
        let dir = std::env::temp_dir().join(format!("aceris-entrance-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        let _ = library.render_responsive(1000, 600);
        assert_eq!(library.page_entrance(), 1.0, "first paint is not animated");
        library.select_page(LibraryPage::Settings);
        assert!(library.page_entrance() < 1.0);
        assert!(library.section_entrance() < 1.0);
        assert!(library.is_animating());
        let first = library.render_responsive(1000, 600).to_vec();
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!(library.page_entrance(), 1.0);
        assert_eq!(library.section_entrance(), 1.0);
        let settled = library.render_responsive(1000, 600).to_vec();
        assert_ne!(first, settled, "mid-entrance frames are faded");
        library.select_settings_section(SettingsSection::Controls);
        assert!(library.section_entrance() < 1.0);
        library.toggle_ui_motion();
        assert_eq!(library.section_entrance(), 1.0);
        assert_eq!(library.page_entrance(), 1.0);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn home_shelf_glides_between_frames_and_settles_on_the_target() {
        let dir = std::env::temp_dir().join(format!("aceris-shelf-glide-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for index in 0..9 {
            let path = dir.join(format!("game-{index}.3ds"));
            fs::write(&path, b"fixture").unwrap();
            entries.push(Entry {
                title: format!("Game {index}"),
                path,
            });
        }
        let mut library = Library::new(entries, dir.display().to_string());
        let _ = library.render_responsive(1000, 600);
        assert!(!library.is_animating());

        for _ in 0..7 {
            library.move_selection_horizontal_responsive(1, 1000, 600);
        }
        assert!(library.is_animating(), "a jump must animate, not snap");
        let target = library.home_first_visible(ui::home::VISIBLE_GAME_CARDS) as f32;
        let _ = library.render_responsive(1000, 600);
        let mid = library.shelf_animation.get().position;
        assert!(mid < target, "first frame stays short of the target");
        // Finger drag shifts the camera without touching the selection.
        library.set_shelf_drag(0.5);
        let _ = library.render_responsive(1000, 600);
        library.end_shelf_drag();
        assert_eq!(library.shelf_drag_cards.get(), 0.0);
        // Settling: simulate frames spaced in real time.
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let _ = library.render_responsive(1000, 600);
            if !library.is_animating() {
                break;
            }
        }
        assert!(!library.is_animating());
        assert_eq!(library.shelf_animation.get().position, target);

        // Reduced motion jumps straight to the target.
        library.toggle_ui_motion();
        assert!(!library.ui_preferences.motion_enabled);
        library.move_selection_horizontal_responsive(-1, 1000, 600);
        library.move_selection_horizontal_responsive(-1, 1000, 600);
        let _ = library.render_responsive(1000, 600);
        assert!(!library.is_animating());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_carousel_scrolls_beyond_the_first_visible_cards() {
        let dir = std::env::temp_dir().join(format!("aceris-home-scroll-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut entries = Vec::new();
        for index in 0..6 {
            let path = dir.join(format!("game-{index}.3ds"));
            fs::write(&path, b"fixture").unwrap();
            entries.push(Entry {
                title: format!("Game {index}"),
                path,
            });
        }
        let mut library = Library::new(entries, dir.display().to_string());

        for _ in 0..5 {
            library.move_selection_horizontal_responsive(1, 1000, 600);
        }
        assert_eq!(library.selected_entry().unwrap().title, "Game 5");
        assert_eq!(library.first_visible, 1);
        assert_eq!(library.home_first_visible(ui::home::VISIBLE_GAME_CARDS), 1);
        assert_eq!(
            library.click_responsive(100, 350, 1000, 600),
            ClickResult::Selected
        );
        assert_eq!(library.selected_entry().unwrap().title, "Game 1");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_right_rail_summary_changes_with_active_category() {
        let dir =
            std::env::temp_dir().join(format!("aceris-settings-summary-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);
        library.set_touch_keyboard_enabled(true);

        let region = |frame: &[u8]| {
            let mut pixels = Vec::new();
            for y in 160..432usize {
                let start = (y * 1000 + 752) * 4;
                let end = (y * 1000 + 976) * 4;
                pixels.extend_from_slice(&frame[start..end]);
            }
            pixels
        };

        let library_summary = region(&library.render_responsive(1000, 450));
        library.select_settings_section(SettingsSection::Performance);
        let performance_summary = region(&library.render_responsive(1000, 450));
        library.select_settings_section(SettingsSection::Controls);
        let controls_summary = region(&library.render_responsive(1000, 450));

        assert_ne!(library_summary, performance_summary);
        assert_ne!(performance_summary, controls_summary);
        assert_ne!(library_summary, controls_summary);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audio_section_cycles_volume_mutes_and_persists() {
        let dir = std::env::temp_dir().join(format!("aceris-audio-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::from_scan_settings(&dir.join(".aceris"), &dir);
        library.select_settings_section(SettingsSection::Audio);
        let ids: Vec<_> = library.settings_rows().iter().map(|row| row.id).collect();
        assert_eq!(ids, [SettingId::Volume, SettingId::Mute]);
        assert_eq!(library.audio_gain(), 1.0);

        library.apply_settings_row(0);
        assert_eq!(library.audio_volume_percent(), 80);
        assert!((library.audio_gain() - 0.8).abs() < 1e-6);
        library.apply_settings_row(1);
        assert_eq!(library.audio_gain(), 0.0);
        // Muting keeps the chosen volume for when sound returns.
        assert_eq!(library.audio_volume_percent(), 80);
        library.set_audio(33, true).unwrap();
        assert_eq!(
            library.audio_volume_percent(),
            80,
            "unknown steps are ignored"
        );

        let reloaded = Library::from_scan_settings(&dir.join(".aceris"), &dir);
        assert_eq!(
            (reloaded.audio_volume_percent(), reloaded.audio_muted()),
            (80, true)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn in_app_folder_browser_replaces_the_host_request_and_adds_the_chosen_folder() {
        use super::super::folder_browser::Location;
        use crate::launcher_nav::{NAV_CANCEL, NAV_DOWN, NAV_RIGHT, NAV_SECTION_NEXT};

        let root = std::env::temp_dir().join(format!("aceris-browser-flow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("games").join("inner")).unwrap();
        fs::create_dir_all(root.join("zzz")).unwrap();
        let mut library = Library::new(Vec::new(), root.join("scan").display().to_string());
        // Without a hosted browser the request still goes to the host.
        library.request_folder_picker();
        assert!(library.take_folder_picker_request());

        library.set_in_app_folder_browser(
            vec![Location {
                label: "Raiz".into(),
                path: root.clone(),
            }],
            root.clone(),
        );
        library.request_folder_picker();
        assert!(library.folder_browser_is_open());
        assert!(!library.take_folder_picker_request());
        let frame = library.render_responsive(1000, 562);
        assert_eq!(frame.len(), 1000 * 562 * 4);

        // Down to "zzz", back up, then into "games" and choose it with R.
        library.apply_navigation(NAV_DOWN, 1000, 562);
        library.apply_navigation(NAV_DOWN, 1000, 562);
        assert_eq!(library.folder_browser.as_ref().unwrap().selected(), 1);
        library.apply_navigation(NAV_CANCEL, 1000, 562);
        assert!(!library.folder_browser_is_open(), "B cancels");

        library.request_folder_picker();
        library.apply_navigation(NAV_RIGHT, 1000, 562);
        assert!(
            library
                .folder_browser
                .as_ref()
                .unwrap()
                .current()
                .ends_with("games")
        );
        library.apply_navigation(NAV_SECTION_NEXT, 1000, 562);
        assert!(!library.folder_browser_is_open());
        assert!(
            library
                .scan_config()
                .directories
                .iter()
                .any(|directory| directory.ends_with("games"))
        );

        // Clicking Cancel closes it too.
        library.request_folder_picker();
        let geometry = library.folder_browser_geometry(1000, 562).unwrap();
        let (x, y, w, h) = geometry.cancel_button;
        library.click_responsive((x + w / 2.0) as i32, (y + h / 2.0) as i32, 1000, 562);
        assert!(!library.folder_browser_is_open());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn speed_limit_row_is_host_gated_persisted_and_sets_the_frame_budget() {
        let dir = std::env::temp_dir().join(format!("aceris-speed-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::from_scan_settings(&dir.join(".aceris"), &dir);
        library.select_settings_section(SettingsSection::Performance);
        let has_row = |library: &Library| {
            library
                .settings_rows()
                .iter()
                .any(|row| row.id == SettingId::SpeedLimit)
        };
        assert!(!has_row(&library), "hidden on hosts without a limiter");
        library.set_speed_limit_supported(true);
        assert!(has_row(&library));

        let nominal = library.frame_budget().unwrap();
        assert!((16_600_000..16_700_000).contains(&(nominal.as_nanos() as u64)));
        library.set_speed_limit_percent(50).unwrap();
        assert_eq!(library.frame_budget().unwrap(), nominal * 2);
        library.set_speed_limit_percent(0).unwrap();
        assert_eq!(library.frame_budget(), None);
        // Unknown steps are ignored rather than stored.
        library.set_speed_limit_percent(137).unwrap();
        assert_eq!(library.speed_limit_percent(), 0);

        let reloaded = Library::from_scan_settings(&dir.join(".aceris"), &dir);
        assert_eq!(reloaded.speed_limit_percent(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_controller_focus_navigates_and_activates_options() {
        let dir =
            std::env::temp_dir().join(format!("aceris-settings-focus-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);

        // Enter Library settings and walk down to the recursive toggle.
        library.move_selection_horizontal_responsive(1, 1000, 600);
        assert!(library.settings_controls_focused);
        library.move_selection_responsive(1, 1000, 600);
        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_control_selected, 2);
        library.activate_settings_selection(1000, 600);
        assert!(library.scan_config.options.recursive);

        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_control_selected, 3);
        library.move_selection_horizontal_responsive(1, 1000, 600);
        assert_eq!(library.view_mode, LibraryViewMode::List);

        // Return to the category list, enter Performance and activate the
        // headphone simulation option.
        assert!(library.return_settings_focus_to_tabs());
        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_section, SettingsSection::Performance);
        assert!(
            !library.settings_controls_focused,
            "Down walks the category list"
        );
        library.move_selection_horizontal_responsive(1, 1000, 600);
        // Performance rows: profile, FPS counter, then headphones.
        library.move_selection_responsive(1, 1000, 600);
        library.move_selection_responsive(1, 1000, 600);
        let previous_headphones = library.simulate_headphones_plugged;
        library.activate_settings_selection(1000, 600);
        assert_ne!(library.simulate_headphones_plugged, previous_headphones);

        // Controls settings expose the main toggle and three more options.
        assert!(library.return_settings_focus_to_tabs());
        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_section, SettingsSection::Controls);
        library.touch_keyboard_enabled = true;
        library.move_selection_horizontal_responsive(1, 1000, 600);
        // Left walks back to the list without changing anything.
        library.move_selection_horizontal_responsive(-1, 1000, 600);
        assert!(!library.settings_controls_focused);
        library.move_selection_horizontal_responsive(1, 1000, 600);
        let previous_visible = library.virtual_controls_visible;
        library.activate_settings_selection(1000, 600);
        assert_ne!(library.virtual_controls_visible, previous_visible);
        library.move_selection_responsive(1, 1000, 600);
        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_control_selected, 2);
        let previous_size = library.virtual_controls_size_percent;
        library.activate_settings_selection(1000, 600);
        assert_ne!(library.virtual_controls_size_percent, previous_size);

        // The analog dead zone lives with the controller options.
        library.move_selection_responsive(1, 1000, 600);
        library.move_selection_responsive(1, 1000, 600);
        assert_eq!(library.settings_control_selected, 4);
        let previous_deadzone = library.gamepad_deadzone_percent;
        library.activate_settings_selection(1000, 600);
        assert_ne!(library.gamepad_deadzone_percent, previous_deadzone);

        fs::remove_dir_all(&dir).unwrap();
        assert!(scan_games(&dir).is_empty());
    }

    #[test]
    fn legacy_virtual_control_positions_migrate_to_v2_on_save() {
        let root = std::env::temp_dir().join(format!(
            "aceris-virtual-control-migration-{}",
            std::process::id()
        ));
        let games = root.join("games");
        let settings = root.join("settings");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(&settings).unwrap();

        let mut old_positions = VirtualControlPositions::default();
        assert!(old_positions.adjust(ORIENTATION_PORTRAIT, frontend::buttons::A, 450, -250));
        let mut legacy = String::from("ACERIS_VIRTUAL_CONTROL_POSITIONS_V1\n");
        for line in old_positions.to_config_string().lines().skip(1) {
            let (key, values) = line.split_once('=').unwrap();
            let (position, _size) = values.rsplit_once(',').unwrap();
            legacy.push_str(&format!("{key}={position}\n"));
        }
        fs::write(settings.join(LEGACY_VIRTUAL_CONTROL_POSITIONS_FILE), legacy).unwrap();

        let mut library = Library::from_scan_settings(&settings, &games);
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, frontend::buttons::A),
            VirtualControlOffset { x: 450, y: -250 }
        );
        assert_eq!(
            library
                .virtual_control_positions()
                .size_percent(ORIENTATION_PORTRAIT, frontend::buttons::A),
            100
        );
        assert!(library.resize_virtual_control(ORIENTATION_PORTRAIT, frontend::buttons::A, 135));
        library.save_virtual_control_positions().unwrap();

        let migrated = fs::read_to_string(settings.join(VIRTUAL_CONTROL_LAYOUT_FILE)).unwrap();
        assert!(migrated.starts_with("ACERIS_VIRTUAL_CONTROL_LAYOUT_V2\n"));
        let reopened = Library::from_scan_settings(&settings, &games);
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, frontend::buttons::A),
            VirtualControlOffset { x: 450, y: -250 }
        );
        assert_eq!(
            reopened
                .virtual_control_positions()
                .size_percent(ORIENTATION_PORTRAIT, frontend::buttons::A),
            135
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn library_model_loads_and_manages_persisted_scan_roots() {
        let root =
            std::env::temp_dir().join(format!("aceris-library-scan-model-{}", std::process::id()));
        let primary = root.join("primary");
        let secondary = root.join("secondary");
        let third = root.join("third");
        let settings = root.join("app-settings");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(secondary.join("nested")).unwrap();
        fs::create_dir_all(&third).unwrap();
        fs::write(primary.join("base.3ds"), b"x").unwrap();
        fs::write(secondary.join("nested").join("extra.3ds"), b"x").unwrap();
        fs::write(third.join("third.cia"), b"x").unwrap();

        let mut config = LibraryScanConfig::single_directory(primary.clone());
        assert!(config.add_directory(secondary.clone()));
        config.options.recursive = true;
        save_library_scan_config(&settings, &config).unwrap();

        let mut library = Library::from_scan_settings(&settings, &primary);
        assert_eq!(library.entries().len(), 2);
        assert!(library.scan_config().options.recursive);
        assert_eq!(library.scan_config().directories.len(), 2);

        assert!(library.set_recursive_scan(false).unwrap());
        assert_eq!(library.entries().len(), 1);
        assert!(!library.set_recursive_scan(false).unwrap());

        assert!(library.add_scan_directory(third.clone()).unwrap());
        assert_eq!(library.entries().len(), 2);
        assert!(!library.add_scan_directory(third.clone()).unwrap());

        assert!(library.remove_scan_directory(&secondary).unwrap());
        assert_eq!(library.entries().len(), 2);
        assert!(!library.remove_scan_directory(&secondary).unwrap());
        assert!(library.remove_scan_directory(&primary).unwrap());
        assert_eq!(library.scan_config().directories.len(), 1);
        assert!(!library.remove_scan_directory(&third).unwrap());

        let reopened = Library::from_scan_settings(&settings, &primary);
        assert_eq!(reopened.entries().len(), 1);
        assert_eq!(reopened.scan_config().directories.len(), 1);
        assert_eq!(
            reopened
                .entries()
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["third"]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_library_scan_config_write_does_not_change_live_library_state() {
        let root = std::env::temp_dir().join(format!(
            "aceris-library-scan-write-fail-{}",
            std::process::id()
        ));
        let games = root.join("games");
        let blocked_settings = root.join("not-a-directory");
        fs::create_dir_all(&games).unwrap();
        fs::write(games.join("base.3ds"), b"x").unwrap();
        fs::write(&blocked_settings, b"block").unwrap();

        let mut library = Library::from_scan_settings(&blocked_settings, &games);
        let original_config = library.scan_config().clone();
        let additional = root.join("additional");
        fs::create_dir_all(&additional).unwrap();

        assert!(library.add_scan_directory(additional).is_err());
        assert_eq!(library.scan_config(), &original_config);
        assert_eq!(library.entries().len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn library_scan_config_round_trips_multiple_folders_and_recursion() {
        let root = std::env::temp_dir().join(format!(
            "aceris-scan-config-roundtrip-{}",
            std::process::id()
        ));
        let primary = root.join("primary");
        let secondary = root.join("external").join("games");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(secondary.join("nested")).unwrap();
        fs::write(primary.join("base.3ds"), b"x").unwrap();
        fs::write(secondary.join("nested").join("nested.CCI"), b"x").unwrap();
        let settings = root.join("settings");

        let mut config = LibraryScanConfig::single_directory(primary.clone());
        assert!(config.add_directory(secondary.clone()));
        config.options.recursive = true;
        save_library_scan_config(&settings, &config).unwrap();

        let loaded = load_library_scan_config(&settings, &primary);
        assert!(loaded.options.recursive);
        assert_eq!(
            loaded.directories,
            vec![
                fs::canonicalize(&primary).unwrap(),
                fs::canonicalize(&secondary).unwrap()
            ]
        );
        let titles = scan_games_from_config(&loaded)
            .into_iter()
            .map(|entry| entry.title)
            .collect::<Vec<_>>();
        assert_eq!(titles, ["base", "nested"]);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mobile_folder_selection_enables_recursive_scan_even_for_existing_root() {
        let root = std::env::temp_dir().join(format!(
            "aceris-mobile-recursive-folder-{}",
            std::process::id()
        ));
        let fallback = root.join("default-games");
        let selected = root.join("selected-games");
        let nested = selected.join("pokemon");
        let settings = root.join("settings");
        fs::create_dir_all(&fallback).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("game.3ds"), b"game").unwrap();

        let mut saved = LibraryScanConfig::single_directory(fallback.clone());
        assert!(saved.add_directory(selected.clone()));
        save_library_scan_config(&settings, &saved).unwrap();

        let mut library = Library::from_scan_settings(&settings, &fallback);
        assert!(!library.scan_config().options.recursive);
        let config = library
            .add_scan_directory_recursive_deferred(selected.clone())
            .unwrap()
            .expect("reselecting the folder must enable recursive discovery");

        assert!(config.options.recursive);
        let result = Library::scan_library_config(&config);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].title, "game");
        assert!(
            library
                .add_scan_directory_recursive_deferred(selected)
                .unwrap()
                .is_none()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn library_scan_config_deduplicates_aliases_and_keeps_one_root() {
        let root =
            std::env::temp_dir().join(format!("aceris-scan-config-dedup-{}", std::process::id()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        let mut config = LibraryScanConfig::single_directory(first.clone());
        assert!(!config.add_directory(first.clone()));
        assert!(config.add_directory(second.clone()));
        assert_eq!(config.directories.len(), 2);
        assert!(config.remove_directory(&first));
        assert_eq!(config.directories, vec![fs::canonicalize(&second).unwrap()]);
        assert!(!config.remove_directory(&second));
        assert_eq!(config.directories.len(), 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_library_scan_config_falls_back_to_the_original_folder() {
        let root =
            std::env::temp_dir().join(format!("aceris-scan-config-invalid-{}", std::process::id()));
        let settings = root.join("settings");
        let fallback = root.join("original-games");
        fs::create_dir_all(&settings).unwrap();
        fs::write(
            settings.join(LIBRARY_SCAN_CONFIG_FILE),
            "ACERIS_LIBRARY_SCAN_V1\nrecursive=not-a-boolean\nfolder=zz",
        )
        .unwrap();

        let config = load_library_scan_config(&settings, &fallback);
        assert_eq!(
            config.directories,
            vec![normalize_scan_directory(&fallback)]
        );
        assert!(!config.options.recursive);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saving_library_scan_config_rejects_an_empty_folder_list() {
        let root =
            std::env::temp_dir().join(format!("aceris-scan-config-empty-{}", std::process::id()));
        let config = LibraryScanConfig {
            directories: Vec::new(),
            options: ScanOptions::default(),
        };
        let error = save_library_scan_config(&root, &config).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!root.exists());
    }

    #[test]
    fn scan_recursion_is_opt_in() {
        let dir = std::env::temp_dir().join(format!("aceris-lib-recursive-{}", std::process::id()));
        let nested = dir.join("updates").join("demos");
        fs::create_dir_all(&nested).unwrap();
        fs::write(dir.join("base.3ds"), b"x").unwrap();
        fs::write(nested.join("nested.CCI"), b"x").unwrap();

        let direct = scan_games(&dir);
        assert_eq!(
            direct
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["base"]
        );

        let recursive = scan_games_from_directories(
            std::slice::from_ref(&dir),
            ScanOptions { recursive: true },
        );
        assert_eq!(
            recursive
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["base", "nested"]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_skips_hidden_dotfiles_and_subfolders_but_keeps_explicit_hidden_roots() {
        let dir = std::env::temp_dir().join(format!("aceris-lib-hidden-{}", std::process::id()));
        let explicit_hidden_root = dir.join(".selected-games");
        let hidden_subfolder = dir.join(".private");
        fs::create_dir_all(&explicit_hidden_root).unwrap();
        fs::create_dir_all(&hidden_subfolder).unwrap();
        fs::write(dir.join("visible.3ds"), b"x").unwrap();
        fs::write(dir.join(".hidden.3ds"), b"x").unwrap();
        fs::write(hidden_subfolder.join("private.cia"), b"x").unwrap();
        fs::write(explicit_hidden_root.join("chosen.3dsx"), b"x").unwrap();

        let entries = scan_games_from_directories(
            std::slice::from_ref(&dir),
            ScanOptions { recursive: true },
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["visible"]
        );

        let explicitly_selected = scan_games_from_directories(
            std::slice::from_ref(&explicit_hidden_root),
            ScanOptions { recursive: true },
        );
        assert_eq!(
            explicitly_selected
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["chosen"]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_multiple_directories_deduplicates_overlapping_roots() {
        let dir = std::env::temp_dir().join(format!("aceris-lib-roots-{}", std::process::id()));
        let first = dir.join("first");
        let nested = first.join("nested");
        let second = dir.join("second");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("alpha.3ds"), b"x").unwrap();
        fs::write(nested.join("shared.3dsx"), b"x").unwrap();
        fs::write(second.join("beta.cia"), b"x").unwrap();

        let entries = scan_games_from_directories(
            &[first.clone(), second.clone(), nested.clone(), first.clone()],
            ScanOptions { recursive: true },
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "beta", "shared"]
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.path == nested.join("shared.3dsx"))
                .count(),
            1
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_skips_missing_roots_without_discarding_available_folders() {
        let dir = std::env::temp_dir().join(format!("aceris-lib-missing-{}", std::process::id()));
        let available = dir.join("available");
        let missing = dir.join("missing");
        fs::create_dir_all(&available).unwrap();
        fs::write(available.join("working.3ds"), b"x").unwrap();

        let entries = scan_games_from_directories(&[missing, available], ScanOptions::default());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "working");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn library_scan_reports_missing_roots_while_preserving_available_games() {
        let dir =
            std::env::temp_dir().join(format!("aceris-lib-scan-report-{}", std::process::id()));
        let available = dir.join("available");
        let missing = dir.join("missing");
        fs::create_dir_all(&available).unwrap();
        fs::write(available.join("working.3ds"), b"x").unwrap();

        let config = LibraryScanConfig {
            directories: vec![missing, available],
            options: ScanOptions::default(),
        };
        let result = Library::scan_library_config(&config);

        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].title, "working");
        assert_eq!(result.inaccessible_roots, 1);
        assert_eq!(result.inaccessible_subdirectories, 0);
        assert_eq!(result.directory_entry_errors, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_page_adds_removes_and_toggles_persisted_scan_roots() {
        let dir =
            std::env::temp_dir().join(format!("aceris-settings-scan-ui-{}", std::process::id()));
        let primary = dir.join("primary");
        let secondary = dir.join("secondary");
        let nested = secondary.join("nested");
        let settings = dir.join("settings");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(primary.join("base.3ds"), b"x").unwrap();
        fs::write(nested.join("extra.cci"), b"x").unwrap();

        let config = LibraryScanConfig::single_directory(primary.clone());
        save_library_scan_config(&settings, &config).unwrap();
        let mut library = Library::from_scan_settings(&settings, &primary);
        library.select_page(LibraryPage::Settings);
        assert_eq!(library.entries().len(), 1);

        library.click_responsive(700, 321, 1000, 600);
        assert!(library.scan_config().options.recursive);

        library.click_responsive(700, 213, 1000, 600);
        assert!(library.take_folder_picker_request());
        library.begin_add_folder_path();
        assert!(library.search_is_focused());
        for character in secondary.to_string_lossy().chars() {
            assert!(library.input_search_char(character));
        }
        library.finish_search();

        assert_eq!(library.scan_config().directories.len(), 2);
        assert_eq!(library.entries().len(), 2);
        assert!(!library.search_is_focused());

        library.apply_settings_row(6);
        assert_eq!(library.scan_config().directories.len(), 1);
        assert_eq!(library.entries().len(), 1);

        library.apply_settings_row(5);
        assert_eq!(library.scan_config().directories.len(), 1);
        assert_eq!(
            library.status_message(),
            Some("MANTENHA AO MENOS UMA PASTA NA BIBLIOTECA")
        );

        let reopened = Library::from_scan_settings(&settings, &primary);
        assert_eq!(reopened.scan_config().directories.len(), 1);
        assert!(reopened.scan_config().options.recursive);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_can_page_through_and_remove_every_monitored_folder() {
        let root = std::env::temp_dir().join(format!(
            "aceris-settings-folder-pages-{}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();

        let mut library = Library::new(Vec::new(), root.display().to_string());
        let mut folders = vec![normalize_scan_directory(&root)];
        for index in 1..7 {
            let folder = root.join(format!("games-{index}"));
            fs::create_dir_all(&folder).unwrap();
            library.add_scan_directory(folder.clone()).unwrap();
            folders.push(normalize_scan_directory(&folder));
        }
        assert_eq!(library.scan_config().directories.len(), 7);

        // Every monitored root gets its own removable row after the five
        // fixed Library options.
        library.select_page(LibraryPage::Settings);
        let rows = library.settings_rows();
        assert_eq!(rows.len(), 5 + 7);
        library.apply_settings_row(5 + 5);
        assert!(!library.scan_config().directories.contains(&folders[5]));
        assert_eq!(library.scan_config().directories.len(), 6);
        library.apply_settings_row(5 + 4);
        assert!(!library.scan_config().directories.contains(&folders[4]));
        assert_eq!(library.scan_config().directories.len(), 5);
        assert_eq!(library.settings_rows().len(), 5 + 5);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn console_home_add_folder_action_requests_host_picker() {
        let dir =
            std::env::temp_dir().join(format!("aceris-console-add-folder-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.set_touch_keyboard_enabled(true);

        assert_eq!(
            library.click_responsive(600, 400, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Settings);
        assert!(!library.search_is_focused());
        assert!(!library.touch_keyboard_is_open());
        assert!(library.take_folder_picker_request());
        assert!(!library.take_folder_picker_request());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelling_folder_path_input_does_not_add_a_root() {
        let dir = std::env::temp_dir().join(format!(
            "aceris-settings-cancel-path-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);
        library.click_responsive(700, 213, 1000, 600);
        assert!(library.take_folder_picker_request());
        library.begin_add_folder_path();
        for character in "/path/that/does/not/exist".chars() {
            library.input_search_char(character);
        }
        library.cancel_text_entry();

        assert_eq!(library.scan_config().directories.len(), 1);
        assert_eq!(library.search_query(), "");
        assert!(!library.search_is_focused());
        assert_eq!(library.status_message(), Some("ADIÇÃO DE PASTA CANCELADA"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_path_touch_keyboard_inserts_slash_and_dot() {
        let dir =
            std::env::temp_dir().join(format!("aceris-settings-touch-path-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);
        library.set_touch_keyboard_enabled(true);

        // The organized Library category exposes its folder picker in this row.
        library.click_responsive(700, 213, 1000, 600);
        assert!(library.take_folder_picker_request());
        library.begin_add_folder_path();
        assert!(library.touch_keyboard_is_open());

        let keyboard_top = search_keyboard_top(600.0);
        library.click_responsive(815, (keyboard_top + 105.0) as i32, 1000, 600);
        library.click_responsive(881, (keyboard_top + 105.0) as i32, 1000, 600);
        assert_eq!(library.search_query(), "/.");

        library.clear_search();
        assert_eq!(library.search_query(), "");
        library.finish_search();
        assert_eq!(library.scan_config().directories.len(), 1);
        assert_eq!(library.status_message(), Some("NENHUM CAMINHO INFORMADO"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_format_filter_cycles_and_matches_extensions_case_insensitively() {
        let dir = std::env::temp_dir().join(format!("aceris-format-filter-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "alpha.3ds",
            "beta.CCI",
            "gamma.cia",
            "demo.3dsx",
            "notes.txt",
        ] {
            fs::write(dir.join(name), b"fixture").unwrap();
        }

        let mut library = Library::new(scan_games(&dir), dir.display().to_string());
        library.select_page(LibraryPage::Games);
        assert_eq!(library.visible_entry_count(), 3);

        for (filter, expected_title) in [
            (LibraryFormatFilter::ThreeDs, Some("alpha")),
            (LibraryFormatFilter::Cci, Some("beta")),
            (LibraryFormatFilter::Cia, Some("gamma")),
            (LibraryFormatFilter::ThreeDsX, None),
        ] {
            library.cycle_format_filter();
            assert_eq!(library.format_filter(), filter);
            let expected_count = if expected_title.is_some() { 1 } else { 0 };
            assert_eq!(library.visible_entry_count(), expected_count);
            if let Some(title) = expected_title {
                assert_eq!(library.selected_entry().unwrap().title, title);
            }
        }

        library.select_page(LibraryPage::Homebrew);
        assert_eq!(library.visible_entry_count(), 1);
        assert_eq!(library.selected_entry().unwrap().title, "demo");
        library.cycle_format_filter();
        assert_eq!(library.format_filter(), LibraryFormatFilter::All);
        assert_eq!(library.visible_entry_count(), 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn responsive_format_filter_control_works_in_portrait_and_landscape() {
        let dir =
            std::env::temp_dir().join(format!("aceris-format-filter-ui-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("alpha.3ds"), b"fixture").unwrap();
        fs::write(dir.join("beta.cci"), b"fixture").unwrap();

        let mut library = Library::new(scan_games(&dir), dir.display().to_string());
        library.select_page(LibraryPage::Games);

        assert_eq!(
            library.click_responsive(200, 234, 400, 800),
            ClickResult::Ignored
        );
        assert_eq!(library.format_filter(), LibraryFormatFilter::ThreeDs);
        assert_eq!(library.visible_entry_count(), 1);

        assert_eq!(
            library.click_responsive(710, 96, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.format_filter(), LibraryFormatFilter::Cci);
        assert_eq!(library.visible_entry_count(), 1);
        assert_eq!(library.selected_entry().unwrap().title, "beta");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn simulated_headphone_setting_persists_and_can_be_toggled_in_portrait_settings() {
        let directory = test_settings_directory();
        let mut library = Library::new(Vec::new(), directory.clone());
        assert!(!library.simulate_headphones_plugged());

        library.select_page(LibraryPage::Settings);
        // Performance is the second settings tab in the compact portrait layout.
        library.click_responsive(151, 253, 400, 800);
        library.click_responsive(200, 590, 400, 800);
        assert!(library.simulate_headphones_plugged());

        let reopened = Library::new(Vec::new(), directory.clone());
        assert!(reopened.simulate_headphones_plugged());

        let mut reopened = reopened;
        reopened.set_simulate_headphones_plugged(false).unwrap();
        assert!(!Library::new(Vec::new(), directory.clone()).simulate_headphones_plugged());

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn virtual_touch_control_visibility_persists_and_settings_toggle_works_on_both_orientations() {
        let dir = std::env::temp_dir().join(format!(
            "aceris-touch-controls-settings-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut library = Library::new(Vec::new(), dir.display().to_string());
        library.select_page(LibraryPage::Settings);
        library.set_touch_keyboard_enabled(true);
        assert!(library.virtual_controls_visible());

        // The third portrait tab is Controls; its center is x=247.
        library.click_responsive(245, 253, 400, 800);
        library.click_responsive(200, 370, 400, 800);
        assert!(!library.virtual_controls_visible());

        let reopened = Library::new(Vec::new(), dir.display().to_string());
        assert!(!reopened.virtual_controls_visible());

        let mut library = reopened;
        library.select_page(LibraryPage::Settings);
        library.set_touch_keyboard_enabled(true);
        library.set_virtual_controls_visible(true).unwrap();
        library.click_responsive(230, 256, 1000, 600);
        library.click_responsive(700, 213, 1000, 600);
        assert!(!library.virtual_controls_visible());

        // Opacity, size and preset occupy separate cards in the Controls category.
        assert_eq!(library.virtual_controls_size_percent(), 100);
        assert_eq!(
            library.virtual_controls_preset(),
            VirtualControlPreset::Standard
        );
        library.click_responsive(700, 267, 1000, 600);
        assert_eq!(library.virtual_controls_opacity(), 204);
        library.click_responsive(700, 321, 1000, 600);
        assert_eq!(library.virtual_controls_size_percent(), 120);
        library.click_responsive(700, 375, 1000, 600);
        assert_eq!(
            library.virtual_controls_preset(),
            VirtualControlPreset::Compact
        );
        library.click_responsive(700, 375, 1000, 600);
        assert_eq!(
            library.virtual_controls_preset(),
            VirtualControlPreset::LeftHanded
        );
        let reopened = Library::new(Vec::new(), dir.display().to_string());
        assert!(!reopened.virtual_controls_visible());
        assert_eq!(reopened.virtual_controls_opacity(), 204);
        assert_eq!(reopened.virtual_controls_size_percent(), 120);
        assert_eq!(
            reopened.virtual_controls_preset(),
            VirtualControlPreset::LeftHanded
        );

        // Portrait exposes all three controls with the same independent persistence.
        let mut portrait = reopened;
        portrait.select_page(LibraryPage::Settings);
        portrait.set_touch_keyboard_enabled(true);
        portrait.click_responsive(245, 253, 400, 800);
        portrait.click_responsive(90, 440, 400, 800);
        assert_eq!(portrait.virtual_controls_opacity(), 153);
        portrait.click_responsive(200, 440, 400, 800);
        assert_eq!(portrait.virtual_controls_size_percent(), 80);
        portrait.click_responsive(310, 440, 400, 800);
        assert_eq!(
            portrait.virtual_controls_preset(),
            VirtualControlPreset::RightHanded
        );
        let reopened = Library::new(Vec::new(), dir.display().to_string());
        assert_eq!(reopened.virtual_controls_opacity(), 153);
        assert_eq!(reopened.virtual_controls_size_percent(), 80);
        assert_eq!(
            reopened.virtual_controls_preset(),
            VirtualControlPreset::RightHanded
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recursive_scan_includes_symbolic_links_to_game_files() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("aceris-lib-file-link-{}", std::process::id()));
        let root = dir.join("root");
        let external = dir.join("external");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("Pokemon.3ds"), b"x").unwrap();
        symlink(external.join("Pokemon.3ds"), root.join("Pokemon.3ds")).unwrap();

        let entries = scan_games_from_directories(
            std::slice::from_ref(&root),
            ScanOptions { recursive: true },
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Pokemon");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recursive_scan_does_not_follow_symbolic_directory_links() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("aceris-lib-symlink-{}", std::process::id()));
        let root = dir.join("root");
        let external = dir.join("external");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("outside.3ds"), b"x").unwrap();
        symlink(&external, root.join("linked")).unwrap();

        let entries = scan_games_from_directories(
            std::slice::from_ref(&root),
            ScanOptions { recursive: true },
        );
        assert!(entries.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod virtual_control_profile_tests {
    use super::super::frontend::{
        ORIENTATION_LANDSCAPE, ORIENTATION_PORTRAIT, VirtualControlOffset, VirtualControlPositions,
        buttons,
    };
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    /// Uses an isolated persistence directory so launcher tests can run in parallel.
    fn test_settings_directory() -> String {
        static NEXT_DIRECTORY: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "aceris-ui-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&directory);
        directory.display().to_string()
    }

    fn library(count: usize) -> Library {
        let entries = (0..count)
            .map(|index| Entry {
                title: format!("Game {index}"),
                path: PathBuf::from(format!("game-{index}.3ds")),
            })
            .collect();
        Library::new(entries, test_settings_directory())
    }

    fn temporary_directory() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "aceris-control-profiles-{}-{nonce}",
            std::process::id()
        ))
    }

    fn identity(title_id: u64) -> GameIdentity {
        GameIdentity::from_title_id(title_id).unwrap()
    }

    #[test]
    fn title_profiles_inherit_global_then_materialize_and_persist_independently() {
        let directory = temporary_directory();
        let mut library = Library::new(Vec::new(), directory.display().to_string());
        assert!(library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 250, -150));
        assert!(library.resize_virtual_control(ORIENTATION_LANDSCAPE, buttons::A, 115));
        library.save_virtual_control_positions().unwrap();

        let first = identity(0x0004_0000_1234_5600);
        let second = identity(0x0004_0000_1234_5601);
        library.set_active_game_identity(Some(first));
        assert!(!library.game_has_control_override());
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 250, y: -150 }
        );
        assert_eq!(
            library
                .virtual_control_positions()
                .size_percent(ORIENTATION_LANDSCAPE, buttons::A),
            115
        );

        assert!(library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 500, 300));
        assert!(library.resize_virtual_control(ORIENTATION_LANDSCAPE, buttons::A, 135));
        assert!(library.game_has_control_override());
        library.save_virtual_control_positions().unwrap();

        let first_path = game_virtual_control_layout_path(&directory.join(".aceris"), first);
        assert!(first_path.is_file());
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 750, y: 150 }
        );

        library.set_active_game_identity(Some(second));
        assert!(!library.game_has_control_override());
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 250, y: -150 }
        );
        assert_eq!(
            library
                .virtual_control_positions()
                .size_percent(ORIENTATION_LANDSCAPE, buttons::A),
            115
        );

        let mut reopened = Library::new(Vec::new(), directory.display().to_string());
        reopened.set_active_game_identity(Some(first));
        assert!(reopened.game_has_control_override());
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 750, y: 150 }
        );
        assert_eq!(
            reopened
                .virtual_control_positions()
                .size_percent(ORIENTATION_LANDSCAPE, buttons::A),
            135
        );
        reopened.set_active_game_identity(Some(second));
        assert!(!reopened.game_has_control_override());
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 250, y: -150 }
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn editing_global_does_not_overwrite_an_active_game_override() {
        let directory = temporary_directory();
        let mut library = Library::new(Vec::new(), directory.display().to_string());
        let title = identity(0x0004_0000_1234_5602);
        library.set_active_game_identity(Some(title));
        library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 700, 0);
        library.save_virtual_control_positions().unwrap();
        let game_layout = *library.virtual_control_positions();

        assert!(library.toggle_virtual_control_edit_scope());
        assert_eq!(
            library.virtual_control_edit_scope(),
            VirtualControlEditScope::Global
        );
        library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 200, 100);
        library.save_virtual_control_positions().unwrap();

        assert_eq!(*library.virtual_control_positions(), game_layout);
        assert_eq!(
            library
                .virtual_control_editor_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 200, y: 100 }
        );

        let mut reopened = Library::new(Vec::new(), directory.display().to_string());
        reopened.set_active_game_identity(Some(title));
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 700, y: 0 }
        );
        reopened.set_active_game_identity(None);
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 200, y: 100 }
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn resetting_game_profile_removes_only_its_override_and_restores_inheritance() {
        let directory = temporary_directory();
        let mut library = Library::new(Vec::new(), directory.display().to_string());
        library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 300, 0);
        library.save_virtual_control_positions().unwrap();

        let first = identity(0x0004_0000_1234_5603);
        let second = identity(0x0004_0000_1234_5604);
        library.set_active_game_identity(Some(first));
        library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 700, 0);
        library.save_virtual_control_positions().unwrap();
        library.set_active_game_identity(Some(second));
        library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, -200, 0);
        library.save_virtual_control_positions().unwrap();

        library.set_active_game_identity(Some(first));
        assert!(library.reset_game_virtual_control_profile().unwrap());
        assert!(!library.game_has_control_override());
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 300, y: 0 }
        );
        assert!(!game_virtual_control_layout_path(&directory.join(".aceris"), first).exists());
        assert!(game_virtual_control_layout_path(&directory.join(".aceris"), second).exists());

        let mut reopened = Library::new(Vec::new(), directory.display().to_string());
        reopened.set_active_game_identity(Some(first));
        assert!(!reopened.game_has_control_override());
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 300, y: 0 }
        );
        reopened.set_active_game_identity(Some(second));
        assert!(reopened.game_has_control_override());
        assert_eq!(
            reopened
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            VirtualControlOffset { x: 100, y: 0 }
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn unidentified_homebrew_stays_on_global_scope() {
        let directory = temporary_directory();
        let mut library = Library::new(Vec::new(), directory.display().to_string());
        assert!(!library.toggle_virtual_control_edit_scope());
        assert_eq!(
            library.virtual_control_edit_scope(),
            VirtualControlEditScope::Global
        );
        library.set_active_game_identity(None);
        assert!(library.move_virtual_control(ORIENTATION_LANDSCAPE, buttons::B, -400, 250));
        library.save_virtual_control_positions().unwrap();
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_LANDSCAPE, buttons::B),
            VirtualControlOffset { x: -400, y: 250 }
        );

        fs::remove_dir_all(directory).ok();
    }
    #[test]
    fn configured_settings_directory_supplies_global_control_profile() {
        let root = temporary_directory();
        let fallback = root.join("fallback");
        let settings = root.join("settings");
        let fallback_settings = fallback.join(".aceris");
        fs::create_dir_all(&fallback_settings).unwrap();
        fs::create_dir_all(&settings).unwrap();

        // Deliberately make the fallback and configured settings disagree. The
        // editor and newly launched titles must both use the configured profile.
        let mut fallback_layout = VirtualControlPositions::default();
        fallback_layout.adjust(ORIENTATION_PORTRAIT, buttons::A, 900, 0);
        fs::write(
            fallback_settings.join(VIRTUAL_CONTROL_LAYOUT_FILE),
            fallback_layout.to_config_string(),
        )
        .unwrap();

        let mut configured_layout = VirtualControlPositions::default();
        configured_layout.adjust(ORIENTATION_PORTRAIT, buttons::A, -250, 375);
        fs::write(
            settings.join(VIRTUAL_CONTROL_LAYOUT_FILE),
            configured_layout.to_config_string(),
        )
        .unwrap();

        let mut library = Library::from_scan_settings(&settings, &fallback);
        let expected = VirtualControlOffset { x: -250, y: 375 };
        assert_eq!(
            library
                .virtual_control_editor_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            expected
        );

        library.set_active_game_identity(Some(identity(0x0004_0000_1234_56ff)));
        assert_eq!(
            library
                .virtual_control_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            expected
        );
        assert!(library.toggle_virtual_control_edit_scope());
        assert_eq!(
            library
                .virtual_control_editor_positions()
                .offset(ORIENTATION_PORTRAIT, buttons::A),
            expected
        );

        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn untouched_game_editor_does_not_create_a_profile_override() {
        let directory = temporary_directory();
        let mut library = Library::new(Vec::new(), directory.display().to_string());
        let title = identity(0x0004_0000_1234_56fe);
        library.set_active_game_identity(Some(title));
        assert!(!library.game_has_control_override());

        // A tap/release in the editor can reach save without changing geometry.
        assert!(library.move_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 0, 0));
        assert!(library.resize_virtual_control(ORIENTATION_PORTRAIT, buttons::A, 100));
        library.save_virtual_control_positions().unwrap();

        assert!(!library.game_has_control_override());
        assert!(!game_virtual_control_layout_path(&directory.join(".aceris"), title).exists());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn launcher_hint_input_mode_tracks_the_active_frontend_device() {
        let mut library = library(1);
        #[cfg(target_os = "android")]
        assert_eq!(
            library.input_method(),
            super::super::console_ui::InputMethod::Touch
        );
        #[cfg(not(target_os = "android"))]
        assert_eq!(
            library.input_method(),
            super::super::console_ui::InputMethod::Keyboard
        );

        for mode in [
            super::super::console_ui::InputMethod::Gamepad,
            super::super::console_ui::InputMethod::Mouse,
            super::super::console_ui::InputMethod::Touch,
            super::super::console_ui::InputMethod::Keyboard,
        ] {
            library.set_input_method(mode);
            assert_eq!(library.input_method(), mode);
        }
    }

    #[test]
    fn desktop_mouse_position_is_transient_and_rejects_negative_coordinates() {
        let mut library = library(1);

        assert_eq!(library.mouse_position, None);

        library.set_mouse_position(Some((120, 240)));
        assert_eq!(library.mouse_position, Some((120, 240)));

        library.set_mouse_position(Some((-1, 240)));
        assert_eq!(library.mouse_position, None);

        library.set_mouse_position(Some((120, -1)));
        assert_eq!(library.mouse_position, None);

        library.set_mouse_position(None);
        assert_eq!(library.mouse_position, None);
    }

    #[test]
    fn home_card_hover_changes_render_without_changing_game_selection() {
        let mut library = library(2);
        library.select_page(LibraryPage::Home);
        let before = library.render_responsive(1000, 562);
        let selected_before = library.selected;

        let (x, y, width, height) = super::super::console_ui::geometry::focused_card_rect(1, 562.0);
        library.set_mouse_position(Some(((x + width * 0.5) as i32, (y + height * 0.5) as i32)));
        let hovered = library.render_responsive(1000, 562);

        assert_ne!(before, hovered);
        assert_eq!(library.selected, selected_before);
    }

    #[test]
    fn collection_card_hover_is_visual_only() {
        let mut library = library(2);
        library.select_page(LibraryPage::Games);
        let before = library.render_responsive(1000, 562);
        let selected_before = library.selected;
        let x = (ui::library::GRID_ORIGIN_X + ui::library::GRID_CARD_WIDTH * 0.5) as i32;
        let y = (ui::library::GRID_TOP + ui::library::GRID_CARD_HEIGHT * 0.5) as i32;

        library.set_mouse_position(Some((x, y)));
        let hovered = library.render_responsive(1000, 562);

        assert_ne!(before, hovered);
        assert_eq!(library.selected, selected_before);
    }

    #[test]
    fn collection_keyboard_focus_remains_independent_from_mouse_hover() {
        let mut library = library(4);
        library.select_page(LibraryPage::Games);
        library.home_focus = HomeFocus::Games;
        library.set_mouse_position(Some((240, 180)));

        library.move_console_collection_horizontal(-1, 562.0);
        assert_eq!(library.home_focus, HomeFocus::Navigation);
        assert_eq!(library.home_navigation_selected, 1);
        assert_eq!(library.selected, 0);
        assert_eq!(library.mouse_position, Some((240, 180)));

        library.move_console_collection_vertical(1, 562.0);
        assert_eq!(library.home_navigation_selected, 2);
        assert_eq!(library.selected, 0);
        assert_eq!(library.mouse_position, Some((240, 180)));
    }

    #[test]
    fn touch_hit_slop_expands_landscape_settings_rows_without_changing_mouse_hits() {
        let viewport = ui::Viewport::from_size(1000, 600).unwrap();
        let mut probe = library(1);
        probe.select_page(LibraryPage::Settings);
        let (row_x, row_y, row_width, row_height) =
            probe.settings_row_slots(viewport.logical_height)[0].rect;
        let x = ((row_x + row_width * 0.5) * viewport.scale).round() as i32;
        // This point is outside the visual row but inside the Android touch
        // padding for the actual scale of a 1000x600 surface.
        let y = ((row_y + row_height + 12.0) * viewport.scale).round() as i32;

        let mut touch = library(1);
        touch.select_page(LibraryPage::Settings);
        assert_eq!(
            touch.click_responsive_touch(x, y, 1000, 600),
            ClickResult::Ignored
        );
        assert!(touch.take_folder_picker_request());

        let mut mouse = library(1);
        mouse.select_page(LibraryPage::Settings);
        assert_eq!(
            mouse.click_responsive(x, y, 1000, 600),
            ClickResult::Ignored
        );
        assert!(!mouse.take_folder_picker_request());
    }

    #[test]
    fn touch_hit_slop_expands_landscape_settings_tabs_without_changing_mouse_hits() {
        let mut library = library(2);
        library.select_page(LibraryPage::Settings);

        assert_eq!(
            library.click_responsive_touch(95, 162, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.settings_section, SettingsSection::Performance);

        library.select_settings_section(SettingsSection::Library);
        assert_eq!(
            library.click_responsive(95, 162, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.settings_section, SettingsSection::Library);
    }

    #[test]
    fn portrait_touch_navigation_exposes_personalization_settings() {
        let mut library = library(2);
        library.select_page(LibraryPage::Settings);

        assert_eq!(
            library.click_responsive_touch(344, 225, 400, 800),
            ClickResult::Ignored
        );
        assert_eq!(library.settings_section, SettingsSection::Personalization);
    }

    #[test]
    fn touch_hit_slop_expands_landscape_collection_toolbar_vertically() {
        let mut library = library(2);
        library.select_page(LibraryPage::Games);

        assert_eq!(
            library.click_responsive_touch(238, 73, 1000, 600),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Recent);
    }

    #[test]
    fn touch_hit_slop_expands_portrait_navigation_tab_vertically() {
        let mut library = library(2);
        library.select_page(LibraryPage::Home);

        assert_eq!(
            library.click_responsive_touch(150, 95, 400, 800),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Games);
    }

    #[test]
    fn settings_keyboard_focus_remains_independent_from_mouse_hover() {
        let mut library = library(2);
        library.select_page(LibraryPage::Settings);
        library.set_mouse_position(Some((340, 180)));

        library.move_settings_control_horizontal(1);
        assert!(library.settings_controls_focused);
        assert_eq!(library.settings_control_selected, 0);

        library.move_settings_control_vertical(1);
        assert_eq!(library.settings_control_selected, 1);
        assert_eq!(library.mouse_position, Some((340, 180)));

        library.move_settings_control_vertical(-1);
        assert_eq!(library.settings_control_selected, 0);
        assert_eq!(library.mouse_position, Some((340, 180)));
    }

    #[test]
    fn console_home_adapter_renders_and_uses_the_same_shelf_geometry_for_input() {
        let mut library = library(6);
        library.select_page(LibraryPage::Home);

        let (width, height) = (1000, 562);
        let frame = library.render_responsive(width, height);
        assert_eq!(frame.len(), width as usize * height as usize * 4);
        assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
        let distinct = frame
            .chunks_exact(4)
            .map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect::<std::collections::HashSet<_>>();
        assert!(
            distinct.len() > 500,
            "Home must render the console UI, not a blank surface"
        );

        let (x, y, card_width, card_height) =
            super::super::console_ui::geometry::card_rect(1, height as f32);
        let tap_x = (x + card_width * 0.5) as i32;
        let tap_y = (y + card_height * 0.5) as i32;
        assert_eq!(
            library.click_responsive(tap_x, tap_y, width, height),
            ClickResult::Selected
        );
        assert_eq!(library.selected_index(), 1);
        assert_eq!(
            library.click_responsive(tap_x, tap_y, width, height),
            ClickResult::Activated
        );
    }

    #[test]
    fn console_home_renders_the_selected_card_when_the_shelf_scrolls() {
        let mut library = library(6);
        library.select_page(LibraryPage::Home);
        for _ in 0..5 {
            library.move_selection_horizontal_responsive(1, 1000, 562);
        }
        assert_eq!(library.selected_index(), 5);

        let frame = library.render_responsive(1000, 562);
        assert_eq!(frame.len(), 1000 * 562 * 4);

        let (x, y, card_width, card_height) =
            super::super::console_ui::geometry::card_rect(4, 562.0);
        assert_eq!(
            library.click_responsive(
                (x + card_width * 0.5) as i32,
                (y + card_height * 0.5) as i32,
                1000,
                562,
            ),
            ClickResult::Activated
        );
        assert_eq!(library.selected_index(), 5);
    }

    #[test]
    fn console_home_hint_actions_toggle_favorites_and_open_settings() {
        let mut library = library(1);
        library.select_page(LibraryPage::Home);
        let hints = [
            super::super::console_ui::Hint::new(
                super::super::console_ui::HintAction::Confirm,
                "Jogar",
            ),
            super::super::console_ui::Hint::new(
                super::super::console_ui::HintAction::Favorite,
                "Favorito",
            ),
            super::super::console_ui::Hint::new(
                super::super::console_ui::HintAction::Options,
                "Configurações",
            ),
            super::super::console_ui::Hint::new(
                super::super::console_ui::HintAction::View,
                "Visualizar",
            ),
        ];
        let rects = super::super::console_ui::hint_rects(
            &hints,
            super::super::console_ui::InputMethod::Keyboard,
            562.0,
        );

        let (x, y, w, h) = rects[1];
        assert_eq!(
            library.click_responsive((x + w * 0.5) as i32, (y + h * 0.5) as i32, 1000, 562,),
            ClickResult::Ignored
        );
        assert!(library.is_favorite(library.selected_entry().unwrap()));

        let (x, y, w, h) = rects[2];
        assert_eq!(
            library.click_responsive((x + w * 0.5) as i32, (y + h * 0.5) as i32, 1000, 562,),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Settings);
    }

    #[test]
    fn console_home_keyboard_shortcuts_execute_the_visible_actions() {
        let mut library = library(1);
        library.select_page(LibraryPage::Home);
        let width = 1000;
        let height = 562;

        assert_eq!(
            library.activate_home_keyboard_shortcut('f', width, height),
            Some(ClickResult::Ignored)
        );
        assert!(library.is_favorite(library.selected_entry().unwrap()));

        assert_eq!(
            library.activate_home_keyboard_shortcut('O', width, height),
            Some(ClickResult::Ignored)
        );
        assert_eq!(library.page(), LibraryPage::Settings);
    }

    #[test]
    fn console_home_view_shortcut_opens_the_collection_in_list_mode() {
        let mut library = library(1);
        library.select_page(LibraryPage::Home);
        assert!(!library.is_list_view());

        assert_eq!(
            library.activate_home_keyboard_shortcut('v', 1000, 562),
            Some(ClickResult::Ignored)
        );
        assert_eq!(library.page(), LibraryPage::Games);
        assert!(library.is_list_view());
    }

    #[test]
    fn console_home_keyboard_shortcuts_yield_to_search_when_search_is_focused() {
        let mut library = library(1);
        library.select_page(LibraryPage::Games);
        library.focus_search();
        library.select_page(LibraryPage::Home);
        assert!(library.search_is_focused());
        assert_eq!(
            library.activate_home_keyboard_shortcut('f', 1000, 562),
            None
        );
    }

    #[test]
    fn empty_console_home_exposes_the_folder_import_action() {
        let mut library = Library::new(Vec::new(), test_settings_directory());
        library.select_page(LibraryPage::Home);
        let frame = library.render_responsive(1000, 562);
        assert_eq!(frame.len(), 1000 * 562 * 4);

        let y = super::super::console_ui::geometry::rail_item_center_y(2, 562.0) as i32;
        assert_eq!(
            library.click_responsive(38, y, 1000, 562),
            ClickResult::Ignored
        );
        assert!(library.take_folder_picker_request());
    }

    #[test]
    fn collection_and_settings_pages_share_the_home_rail_hit_areas() {
        let mut library = library(1);
        library.select_page(LibraryPage::Games);

        let settings_y = super::super::console_ui::geometry::rail_item_center_y(4, 562.0) as i32;
        assert_eq!(
            library.click_responsive(38, settings_y, 1000, 562),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Settings);

        let games_y = super::super::console_ui::geometry::rail_item_center_y(1, 562.0) as i32;
        assert_eq!(
            library.click_responsive(38, games_y, 1000, 562),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Games);
    }

    #[test]
    fn console_home_rail_uses_the_shared_settings_destination_geometry() {
        let mut library = library(1);
        library.select_page(LibraryPage::Home);
        let y = super::super::console_ui::geometry::rail_item_center_y(4, 562.0) as i32;

        assert_eq!(
            library.click_responsive(38, y, 1000, 562),
            ClickResult::Ignored
        );
        assert_eq!(library.page(), LibraryPage::Settings);
    }
    #[test]
    fn host_presentation_settings_round_trip_and_keep_safe_defaults_for_invalid_values() {
        let settings = HostPresentationSettings {
            mode: HostPresentationMode::LowLatency,
            max_frame_latency: 1,
        };
        assert_eq!(
            HostPresentationSettings::parse(&settings.serialize()),
            settings
        );

        let parsed = HostPresentationSettings::parse(
            "# comments are ignored\nmode=immediate\nmax_frame_latency=9\nunknown=value\n",
        );
        assert_eq!(parsed.mode, HostPresentationMode::Immediate);
        assert_eq!(parsed.max_frame_latency, 2);

        let invalid = HostPresentationSettings::parse("mode=unsupported\nmax_frame_latency=0\n");
        assert_eq!(invalid, HostPresentationSettings::default());
    }

    #[test]
    fn show_fps_counter_setting_persists_across_library_reload() {
        let directory = test_settings_directory();
        let mut library = Library::new(Vec::new(), directory.clone());
        assert!(!library.show_fps_counter());

        library.set_show_fps_counter(true).unwrap();
        let mut reloaded = Library::new(Vec::new(), directory.clone());
        assert!(reloaded.show_fps_counter());

        reloaded.set_show_fps_counter(false).unwrap();
        let reloaded = Library::new(Vec::new(), directory.clone());
        assert!(!reloaded.show_fps_counter());

        let _ = fs::remove_dir_all(directory);
    }
}
