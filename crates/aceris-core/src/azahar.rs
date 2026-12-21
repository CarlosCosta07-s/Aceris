//! In-process bridge to the Azahar-RF Libretro core.
//!
//! The C++ core is built separately from vendor/azahar-rf as azahar_libretro.
//! This crate talks only through the Libretro C ABI and does not expose Azahar
//! internal C++ types. A Libretro core is process-global, so only one
//! AzaharRuntime may be active per process.

use libloading::Library;
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    fmt,
    path::{Path, PathBuf},
    ptr, slice,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

const RETRO_API_VERSION: u32 = 1;
const RETRO_PIXEL_FORMAT_XRGB8888: u32 = 1;
const RETRO_ENVIRONMENT_GET_CAN_DUPE: u32 = 3;
const RETRO_ENVIRONMENT_SET_MESSAGE: u32 = 6;
const RETRO_ENVIRONMENT_SHUTDOWN: u32 = 7;
const RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY: u32 = 9;
const RETRO_ENVIRONMENT_SET_PIXEL_FORMAT: u32 = 10;
const RETRO_ENVIRONMENT_SET_INPUT_DESCRIPTORS: u32 = 11;
const RETRO_ENVIRONMENT_GET_VARIABLE: u32 = 15;
const RETRO_ENVIRONMENT_SET_VARIABLES: u32 = 16;
const RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE: u32 = 17;
const RETRO_ENVIRONMENT_SET_FRAME_TIME_CALLBACK: u32 = 21;
const RETRO_ENVIRONMENT_SET_AUDIO_CALLBACK: u32 = 22;
const RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY: u32 = 31;
const RETRO_ENVIRONMENT_SET_SYSTEM_AV_INFO: u32 = 32;
const RETRO_ENVIRONMENT_SET_CONTROLLER_INFO: u32 = 35;
const RETRO_ENVIRONMENT_SET_GEOMETRY: u32 = 37;
const RETRO_ENVIRONMENT_GET_CURRENT_SOFTWARE_FRAMEBUFFER: u32 = 40;
const RETRO_ENVIRONMENT_SET_SERIALIZATION_QUIRKS: u32 = 44;
const RETRO_ENVIRONMENT_GET_INPUT_BITMASKS: u32 = 51;
const RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION: u32 = 52;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS: u32 = 53;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL: u32 = 54;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2: u32 = 67;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2_INTL: u32 = 68;

const RETRO_DEVICE_JOYPAD: u32 = 1;
const RETRO_DEVICE_MOUSE: u32 = 2;
const RETRO_DEVICE_ANALOG: u32 = 5;
const RETRO_DEVICE_POINTER: u32 = 6;
const RETRO_DEVICE_ID_JOYPAD_MASK: u32 = 256;

const MAX_FRAME_DIMENSION: u32 = 8192;
const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
const MAX_AUDIO_SAMPLES: usize = 4 * 1024 * 1024;
const MAX_CORE_VARIABLES: usize = 512;
const MAX_CORE_OPTION_KEY_BYTES: usize = 256;
const MAX_CORE_OPTION_VALUE_BYTES: usize = 4096;

type EnvironmentCallback = unsafe extern "C" fn(u32, *mut c_void) -> bool;
type VideoRefreshCallback = unsafe extern "C" fn(*const c_void, u32, u32, usize);
type AudioSampleCallback = unsafe extern "C" fn(i16, i16);
type AudioSampleBatchCallback = unsafe extern "C" fn(*const i16, usize) -> usize;
type InputPollCallback = unsafe extern "C" fn();
type InputStateCallback = unsafe extern "C" fn(u32, u32, u32, u32) -> i16;

type SetEnvironmentFn = unsafe extern "C" fn(Option<EnvironmentCallback>);
type SetVideoRefreshFn = unsafe extern "C" fn(Option<VideoRefreshCallback>);
type SetAudioSampleFn = unsafe extern "C" fn(Option<AudioSampleCallback>);
type SetAudioSampleBatchFn = unsafe extern "C" fn(Option<AudioSampleBatchCallback>);
type SetInputPollFn = unsafe extern "C" fn(Option<InputPollCallback>);
type SetInputStateFn = unsafe extern "C" fn(Option<InputStateCallback>);
type ApiVersionFn = unsafe extern "C" fn() -> u32;
type InitFn = unsafe extern "C" fn();
type DeinitFn = unsafe extern "C" fn();
type LoadGameFn = unsafe extern "C" fn(*const RetroGameInfo) -> bool;
type UnloadGameFn = unsafe extern "C" fn();
type RunFn = unsafe extern "C" fn();
type GetSystemAvInfoFn = unsafe extern "C" fn(*mut RetroSystemAvInfo);

#[repr(C)]
struct RetroGameInfo {
    path: *const c_char,
    data: *const c_void,
    size: usize,
    meta: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RetroGeometry {
    base_width: u32,
    base_height: u32,
    max_width: u32,
    max_height: u32,
    aspect_ratio: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RetroTiming {
    fps: f64,
    sample_rate: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RetroSystemAvInfo {
    geometry: RetroGeometry,
    timing: RetroTiming,
}

#[repr(C)]
struct RetroMessage {
    msg: *const c_char,
    frames: u32,
}

/// Legacy Libretro option descriptor (RETRO_ENVIRONMENT_SET_VARIABLES).
#[repr(C)]
struct RetroVariable {
    key: *const c_char,
    value: *const c_char,
}

#[derive(Debug)]
pub enum Error {
    LibraryLoad(String),
    MissingSymbol { name: &'static str, detail: String },
    UnsupportedApiVersion(u32),
    AnotherInstanceActive,
    PathNotUtf8,
    PathContainsNul,
    CoreRejectedGame,
    GameNotLoaded,
    UnknownCoreOption(String),
    InvalidCoreOptionValue { key: String, value: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryLoad(detail) => {
                write!(f, "could not load Azahar Libretro library: {detail}")
            }
            Self::MissingSymbol { name, detail } => {
                write!(f, "missing Libretro symbol {name}: {detail}")
            }
            Self::UnsupportedApiVersion(version) => {
                write!(f, "unsupported Libretro API version {version}")
            }
            Self::AnotherInstanceActive => {
                write!(f, "another Azahar Libretro instance is already active")
            }
            Self::PathNotUtf8 => write!(f, "Libretro paths must be valid UTF-8"),
            Self::PathContainsNul => write!(f, "path contains an interior NUL byte"),
            Self::CoreRejectedGame => write!(f, "Azahar rejected the game file"),
            Self::GameNotLoaded => write!(f, "no game is currently loaded in Azahar"),
            Self::UnknownCoreOption(key) => write!(f, "Azahar did not register core option {key}"),
            Self::InvalidCoreOptionValue { key, value } => {
                write!(f, "Azahar core option {key} does not allow value {value}")
            }
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AvInfo {
    pub width: u32,
    pub height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub aspect_ratio: f32,
    pub frames_per_second: f64,
    pub audio_sample_rate: f64,
}

/// XRGB8888 video data. On little-endian hosts the byte order is B, G, R, X.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputState {
    buttons: u16,
    analog: [[i16; 2]; 2],
    mouse_x: i16,
    mouse_y: i16,
    mouse_buttons: u8,
    pointer_x: i16,
    pointer_y: i16,
    pointer_pressed: bool,
}

impl InputState {
    /// Libretro joypad IDs are 0 through 15.
    pub fn set_button(&mut self, id: u8, pressed: bool) {
        if id >= 16 {
            return;
        }
        let mask = 1u16 << id;
        if pressed {
            self.buttons |= mask;
        } else {
            self.buttons &= !mask;
        }
    }

    /// Stick 0 is left, 1 is right. Axes are signed 16-bit values.
    pub fn set_analog(&mut self, stick: usize, x: i16, y: i16) {
        if let Some(axes) = self.analog.get_mut(stick) {
            *axes = [x, y];
        }
    }

    /// Mouse coordinates are relative deltas. Button bit 0 is left, bit 1 right.
    pub fn set_mouse(&mut self, x: i16, y: i16, buttons: u8) {
        self.mouse_x = x;
        self.mouse_y = y;
        self.mouse_buttons = buttons;
    }

    /// Pointer coordinates use Libretro's signed normalized range.
    pub fn set_pointer(&mut self, x: i16, y: i16, pressed: bool) {
        self.pointer_x = x;
        self.pointer_y = y;
        self.pointer_pressed = pressed;
    }
}

#[derive(Clone, Copy)]
struct RetroApi {
    api_version: ApiVersionFn,
    set_environment: SetEnvironmentFn,
    set_video_refresh: SetVideoRefreshFn,
    set_audio_sample: SetAudioSampleFn,
    set_audio_sample_batch: SetAudioSampleBatchFn,
    set_input_poll: SetInputPollFn,
    set_input_state: SetInputStateFn,
    init: InitFn,
    deinit: DeinitFn,
    load_game: LoadGameFn,
    unload_game: UnloadGameFn,
    run: RunFn,
    get_system_av_info: GetSystemAvInfoFn,
}

struct CoreOption {
    value: CString,
    choices: Vec<String>,
}

struct FrontendState {
    system_dir: CString,
    save_dir: CString,
    input: InputState,
    frame: Option<VideoFrame>,
    audio_samples: Vec<i16>,
    last_message: Option<String>,
    shutdown_requested: bool,
    /// Host-owned values and allowed choices advertised through SET_VARIABLES.
    /// Keeping CString allocations here keeps GET_VARIABLE pointers valid.
    variables: HashMap<String, CoreOption>,
    /// Saved values for this title, available before the native game is loaded.
    preferred_options: HashMap<String, String>,
    /// Retains old allocations so Libretro pointers returned by GET_VARIABLE
    /// remain valid even when the frontend changes an option concurrently.
    retired_option_values: Vec<CString>,
    variable_update: bool,
}

impl FrontendState {
    fn new(system_dir: &Path, save_dir: &Path) -> Result<Self, Error> {
        Ok(Self {
            system_dir: path_to_cstring(system_dir)?,
            save_dir: path_to_cstring(save_dir)?,
            input: InputState::default(),
            frame: None,
            audio_samples: Vec::new(),
            last_message: None,
            shutdown_requested: false,
            variables: HashMap::new(),
            preferred_options: HashMap::new(),
            retired_option_values: Vec::new(),
            variable_update: false,
        })
    }
}

static ACTIVE_STATE: OnceLock<Mutex<Option<Arc<Mutex<FrontendState>>>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Option<Arc<Mutex<FrontendState>>>> {
    ACTIVE_STATE.get_or_init(|| Mutex::new(None))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn active_state() -> Option<Arc<Mutex<FrontendState>>> {
    lock(active_slot()).as_ref().cloned()
}

fn path_to_cstring(path: &Path) -> Result<CString, Error> {
    let value = path.to_str().ok_or(Error::PathNotUtf8)?;
    CString::new(value).map_err(|_| Error::PathContainsNul)
}

fn checked_frame_layout(width: u32, height: u32, pitch: usize) -> Option<(usize, usize)> {
    if width == 0 || height == 0 || width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION {
        return None;
    }
    let row_bytes = (width as usize).checked_mul(4)?;
    if pitch < row_bytes {
        return None;
    }
    let total_bytes = row_bytes.checked_mul(height as usize)?;
    let source_bytes = pitch.checked_mul(height as usize)?;
    if total_bytes > MAX_FRAME_BYTES || source_bytes > MAX_FRAME_BYTES {
        return None;
    }
    Some((row_bytes, total_bytes))
}

fn legacy_option_choices(value: &str) -> Vec<String> {
    let choices = value
        .split_once(';')
        .map(|(_, choices)| choices)
        .unwrap_or(value);
    choices
        .split('|')
        .map(str::trim)
        .filter(|choice| !choice.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Copies a null-terminated Libretro V0 option array into host-owned storage.
unsafe fn register_legacy_variables(state: &mut FrontendState, data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }

    let variables = data.cast::<RetroVariable>();
    for index in 0..MAX_CORE_VARIABLES {
        let variable = unsafe { &*variables.add(index) };
        if variable.key.is_null() {
            return true;
        }
        if variable.value.is_null() {
            continue;
        }

        let key = unsafe { CStr::from_ptr(variable.key) }
            .to_string_lossy()
            .into_owned();
        let raw_value = unsafe { CStr::from_ptr(variable.value) }.to_string_lossy();
        let choices = legacy_option_choices(&raw_value);
        let Some(default_value) = choices.first() else {
            return false;
        };
        let selected_value = state
            .preferred_options
            .get(&key)
            .filter(|preferred| choices.iter().any(|choice| choice == *preferred))
            .cloned()
            .unwrap_or_else(|| default_value.clone());
        let Ok(value) = CString::new(selected_value.as_str()) else {
            return false;
        };
        if let Some(previous) = state.variables.insert(key, CoreOption { value, choices }) {
            state.retired_option_values.push(previous.value);
        }
    }

    // No terminator was found within the defensive option-count limit.
    false
}

fn bool_i16(value: bool) -> i16 {
    if value { 1 } else { 0 }
}

fn input_value(input: &InputState, device: u32, index: u32, id: u32) -> i16 {
    match device {
        RETRO_DEVICE_JOYPAD => {
            if id == RETRO_DEVICE_ID_JOYPAD_MASK {
                input.buttons as i16
            } else if id < 16 {
                bool_i16((input.buttons & (1u16 << id)) != 0)
            } else {
                0
            }
        }
        RETRO_DEVICE_ANALOG => input
            .analog
            .get(index as usize)
            .and_then(|axes| axes.get(id as usize))
            .copied()
            .unwrap_or(0),
        RETRO_DEVICE_MOUSE => match id {
            0 => input.mouse_x,
            1 => input.mouse_y,
            2 => bool_i16(input.mouse_buttons & 1 != 0),
            3 => bool_i16(input.mouse_buttons & 2 != 0),
            _ => 0,
        },
        RETRO_DEVICE_POINTER => match id {
            0 => input.pointer_x,
            1 => input.pointer_y,
            2 | 3 => bool_i16(input.pointer_pressed),
            _ => 0,
        },
        _ => 0,
    }
}

unsafe extern "C" fn environment_callback(command: u32, data: *mut c_void) -> bool {
    let Some(shared) = active_state() else {
        return false;
    };
    let mut state = lock(&shared);

    match command {
        RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<*mut c_char>() = state.system_dir.as_ptr() as *mut c_char;
            }
            true
        }
        RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<*mut c_char>() = state.save_dir.as_ptr() as *mut c_char;
            }
            true
        }
        RETRO_ENVIRONMENT_SET_PIXEL_FORMAT => {
            !data.is_null() && unsafe { *data.cast::<u32>() == RETRO_PIXEL_FORMAT_XRGB8888 }
        }
        RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<bool>() = std::mem::take(&mut state.variable_update);
            }
            true
        }
        // We implement Libretro's V0 option contract below. Reporting version 0
        // makes Azahar register its legacy variables instead of assuming V1/V2
        // option storage that this bridge does not implement.
        RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<u32>() = 0;
            }
            true
        }
        RETRO_ENVIRONMENT_GET_VARIABLE => {
            if data.is_null() {
                return false;
            }
            let variable = unsafe { &mut *data.cast::<RetroVariable>() };
            variable.value = ptr::null();
            if variable.key.is_null() {
                return false;
            }
            let key = unsafe { CStr::from_ptr(variable.key) }.to_string_lossy();
            match state.variables.get(key.as_ref()) {
                Some(option) => {
                    variable.value = option.value.as_ptr();
                    true
                }
                None => false,
            }
        }
        RETRO_ENVIRONMENT_SET_VARIABLES => unsafe { register_legacy_variables(&mut state, data) },
        RETRO_ENVIRONMENT_GET_CAN_DUPE => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<bool>() = false;
            }
            true
        }
        RETRO_ENVIRONMENT_GET_INPUT_BITMASKS => {
            if data.is_null() {
                return false;
            }
            unsafe {
                *data.cast::<bool>() = true;
            }
            true
        }
        RETRO_ENVIRONMENT_SET_MESSAGE => {
            if data.is_null() {
                return false;
            }
            let message = unsafe { &*data.cast::<RetroMessage>() };
            if !message.msg.is_null() {
                state.last_message = Some(
                    unsafe { CStr::from_ptr(message.msg) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            true
        }
        RETRO_ENVIRONMENT_SHUTDOWN => {
            state.shutdown_requested = true;
            true
        }
        RETRO_ENVIRONMENT_SET_INPUT_DESCRIPTORS
        | RETRO_ENVIRONMENT_SET_CONTROLLER_INFO
        | RETRO_ENVIRONMENT_SET_SYSTEM_AV_INFO
        | RETRO_ENVIRONMENT_SET_GEOMETRY
        | RETRO_ENVIRONMENT_SET_SERIALIZATION_QUIRKS
        | RETRO_ENVIRONMENT_SET_AUDIO_CALLBACK
        | RETRO_ENVIRONMENT_SET_FRAME_TIME_CALLBACK
        | RETRO_ENVIRONMENT_SET_CORE_OPTIONS
        | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL
        | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2
        | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2_INTL => false,
        RETRO_ENVIRONMENT_GET_CURRENT_SOFTWARE_FRAMEBUFFER => false,
        _ => false,
    }
}

unsafe extern "C" fn video_refresh_callback(
    data: *const c_void,
    width: u32,
    height: u32,
    pitch: usize,
) {
    if data.is_null() || data as usize <= 4096 || data as usize == usize::MAX {
        return;
    }
    let Some((row_bytes, total_bytes)) = checked_frame_layout(width, height, pitch) else {
        return;
    };

    let mut pixels = vec![0u8; total_bytes];
    let source = data.cast::<u8>();
    for row in 0..height as usize {
        unsafe {
            ptr::copy_nonoverlapping(
                source.add(row * pitch),
                pixels.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }

    if let Some(shared) = active_state() {
        lock(&shared).frame = Some(VideoFrame {
            width,
            height,
            pitch: row_bytes,
            pixels,
        });
    }
}

unsafe extern "C" fn audio_sample_callback(left: i16, right: i16) {
    if let Some(shared) = active_state() {
        let mut state = lock(&shared);
        if state.audio_samples.len().saturating_add(2) <= MAX_AUDIO_SAMPLES {
            state.audio_samples.extend_from_slice(&[left, right]);
        }
    }
}

unsafe extern "C" fn audio_sample_batch_callback(data: *const i16, frames: usize) -> usize {
    if data.is_null() || frames == 0 {
        return 0;
    }
    let Some(sample_count) = frames.checked_mul(2) else {
        return 0;
    };
    if sample_count > MAX_AUDIO_SAMPLES {
        return 0;
    }

    let samples = unsafe { slice::from_raw_parts(data, sample_count) };
    if let Some(shared) = active_state() {
        let mut state = lock(&shared);
        if state.audio_samples.len().saturating_add(sample_count) <= MAX_AUDIO_SAMPLES {
            state.audio_samples.extend_from_slice(samples);
        }
    }
    frames
}

unsafe extern "C" fn input_poll_callback() {}

unsafe extern "C" fn input_state_callback(_port: u32, device: u32, index: u32, id: u32) -> i16 {
    active_state()
        .map(|shared| input_value(&lock(&shared).input, device, index, id))
        .unwrap_or(0)
}

macro_rules! load_symbol {
    ($library:expr, $name:literal, $kind:ty) => {{
        unsafe {
            *$library
                .get::<$kind>(concat!($name, "\0").as_bytes())
                .map_err(|error| Error::MissingSymbol {
                    name: $name,
                    detail: error.to_string(),
                })?
        }
    }};
}

fn load_api(library: &Library) -> Result<RetroApi, Error> {
    Ok(RetroApi {
        api_version: load_symbol!(library, "retro_api_version", ApiVersionFn),
        set_environment: load_symbol!(library, "retro_set_environment", SetEnvironmentFn),
        set_video_refresh: load_symbol!(library, "retro_set_video_refresh", SetVideoRefreshFn),
        set_audio_sample: load_symbol!(library, "retro_set_audio_sample", SetAudioSampleFn),
        set_audio_sample_batch: load_symbol!(
            library,
            "retro_set_audio_sample_batch",
            SetAudioSampleBatchFn
        ),
        set_input_poll: load_symbol!(library, "retro_set_input_poll", SetInputPollFn),
        set_input_state: load_symbol!(library, "retro_set_input_state", SetInputStateFn),
        init: load_symbol!(library, "retro_init", InitFn),
        deinit: load_symbol!(library, "retro_deinit", DeinitFn),
        load_game: load_symbol!(library, "retro_load_game", LoadGameFn),
        unload_game: load_symbol!(library, "retro_unload_game", UnloadGameFn),
        run: load_symbol!(library, "retro_run", RunFn),
        get_system_av_info: load_symbol!(library, "retro_get_system_av_info", GetSystemAvInfoFn),
    })
}

/// Owns one Azahar-RF Libretro instance.
pub struct AzaharRuntime {
    api: RetroApi,
    _library: Library,
    shared: Arc<Mutex<FrontendState>>,
    initialized: bool,
    game_loaded: bool,
    _game_path: Option<CString>,
}

impl AzaharRuntime {
    /// Resolve the native core from an explicit override or standard install locations.
    pub fn default_library_path() -> Result<PathBuf, Error> {
        if let Some(path) = std::env::var_os("ACERIS_AZAHAR_LIBRARY") {
            let path = PathBuf::from(path);
            if !path.as_os_str().is_empty() {
                return Ok(path);
            }
        }

        #[cfg(target_os = "android")]
        let library_name = "libazahar_libretro.so";
        #[cfg(target_os = "android")]
        {
            // Android packages this shared object beside libaceris_android.so.
            return Ok(PathBuf::from(library_name));
        }

        #[cfg(target_os = "windows")]
        let library_name = "azahar_libretro.dll";
        #[cfg(target_os = "macos")]
        let library_name = "azahar_libretro.dylib";
        #[cfg(all(
            not(target_os = "windows"),
            not(target_os = "macos"),
            not(target_os = "android")
        ))]
        let library_name = "azahar_libretro.so";

        let executable_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut candidates = Vec::new();
        if let Some(directory) = executable_dir {
            candidates.push(directory.join(library_name));
            candidates.push(directory.join("lib").join(library_name));
            candidates.push(directory.join("native").join(library_name));
        }
        candidates.push(
            workspace_root
                .join("build/azahar-rf-libretro-host/bin")
                .join(library_name),
        );
        candidates.push(
            workspace_root
                .join("build/azahar-rf-libretro-host/bin/Release")
                .join(library_name),
        );

        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| {
                Error::LibraryLoad(format!(
                    "native Azahar library not found; build it with tools/build-azahar-rf-libretro.sh or set ACERIS_AZAHAR_LIBRARY (expected {library_name})"
                ))
            })
    }

    /// Load the native core from the standard Aceris installation/build paths.
    pub fn load_default(
        system_dir: impl AsRef<Path>,
        save_dir: impl AsRef<Path>,
    ) -> Result<Self, Error> {
        let library_path = Self::default_library_path()?;
        Self::load(library_path, system_dir, save_dir)
    }

    /// Load the native shared library and initialize Libretro callbacks.
    pub fn load(
        library_path: impl AsRef<Path>,
        system_dir: impl AsRef<Path>,
        save_dir: impl AsRef<Path>,
    ) -> Result<Self, Error> {
        Self::load_with_option_preferences(library_path, system_dir, save_dir, &[])
    }

    /// Initializes the native core with saved per-title preferences already present.
    ///
    /// Settings read during retro_load_game (for example Graphics API) must be
    /// supplied before Libretro initialization and game loading.
    pub fn load_with_option_preferences(
        library_path: impl AsRef<Path>,
        system_dir: impl AsRef<Path>,
        save_dir: impl AsRef<Path>,
        preferences: &[(String, String)],
    ) -> Result<Self, Error> {
        let library = unsafe { Library::new(library_path.as_ref()) }
            .map_err(|error| Error::LibraryLoad(error.to_string()))?;
        let api = load_api(&library)?;
        let version = unsafe { (api.api_version)() };
        if version != RETRO_API_VERSION {
            return Err(Error::UnsupportedApiVersion(version));
        }

        let mut frontend_state = FrontendState::new(system_dir.as_ref(), save_dir.as_ref())?;
        for (key, value) in preferences {
            if !key.is_empty()
                && key.len() <= MAX_CORE_OPTION_KEY_BYTES
                && value.len() <= MAX_CORE_OPTION_VALUE_BYTES
                && !key.as_bytes().contains(&0)
                && !value.as_bytes().contains(&0)
            {
                frontend_state
                    .preferred_options
                    .insert(key.clone(), value.clone());
            }
        }
        let shared = Arc::new(Mutex::new(frontend_state));
        {
            let mut active = lock(active_slot());
            if active.is_some() {
                return Err(Error::AnotherInstanceActive);
            }
            *active = Some(shared.clone());
        }

        unsafe {
            (api.set_environment)(Some(environment_callback));
            (api.set_video_refresh)(Some(video_refresh_callback));
            (api.set_audio_sample)(Some(audio_sample_callback));
            (api.set_audio_sample_batch)(Some(audio_sample_batch_callback));
            (api.set_input_poll)(Some(input_poll_callback));
            (api.set_input_state)(Some(input_state_callback));
            (api.init)();
        }

        Ok(Self {
            api,
            _library: library,
            shared,
            initialized: true,
            game_loaded: false,
            _game_path: None,
        })
    }

    /// Load a user-owned game image through Azahar's native loader.
    pub fn load_game(&mut self, game_path: impl AsRef<Path>) -> Result<AvInfo, Error> {
        if self.game_loaded {
            unsafe { (self.api.unload_game)() };
            self.game_loaded = false;
            self._game_path = None;
        }
        let path = path_to_cstring(game_path.as_ref())?;
        let info = RetroGameInfo {
            path: path.as_ptr(),
            data: ptr::null(),
            size: 0,
            meta: ptr::null(),
        };
        if !unsafe { (self.api.load_game)(&info) } {
            return Err(Error::CoreRejectedGame);
        }
        self._game_path = Some(path);
        self.game_loaded = true;

        let mut av_info = RetroSystemAvInfo::default();
        unsafe { (self.api.get_system_av_info)(&mut av_info) };
        Ok(AvInfo {
            width: av_info.geometry.base_width,
            height: av_info.geometry.base_height,
            max_width: av_info.geometry.max_width,
            max_height: av_info.geometry.max_height,
            aspect_ratio: av_info.geometry.aspect_ratio,
            frames_per_second: av_info.timing.fps,
            audio_sample_rate: av_info.timing.sample_rate,
        })
    }

    /// Advance the C++ core by one Libretro frame and return its latest video frame.
    pub fn run_frame(&mut self) -> Result<Option<VideoFrame>, Error> {
        if !self.game_loaded {
            return Err(Error::GameNotLoaded);
        }
        lock(&self.shared).frame = None;
        unsafe { (self.api.run)() };
        Ok(lock(&self.shared).frame.take())
    }

    /// Replace one core option with a value advertised by Azahar.
    ///
    /// Values not present in the option's original choice list are rejected so
    /// malformed strings cannot reach C++ settings parsers.
    pub fn set_option(&self, key: &str, value: &str) -> Result<(), Error> {
        let mut state = lock(&self.shared);
        let previous = {
            let Some(option) = state.variables.get_mut(key) else {
                return Err(Error::UnknownCoreOption(key.to_owned()));
            };
            if !option.choices.iter().any(|choice| choice == value) {
                return Err(Error::InvalidCoreOptionValue {
                    key: key.to_owned(),
                    value: value.to_owned(),
                });
            }
            let replacement = CString::new(value).map_err(|_| Error::PathContainsNul)?;
            std::mem::replace(&mut option.value, replacement)
        };
        state.retired_option_values.push(previous);
        state.variable_update = true;
        Ok(())
    }

    /// Return the core options registered by Azahar with their current and valid values.
    pub fn core_options(&self) -> Vec<(String, String, Vec<String>)> {
        let state = lock(&self.shared);
        let mut options: Vec<_> = state
            .variables
            .iter()
            .map(|(key, option)| {
                (
                    key.clone(),
                    option.value.to_string_lossy().into_owned(),
                    option.choices.clone(),
                )
            })
            .collect();
        options.sort_by(|left, right| left.0.cmp(&right.0));
        options
    }

    /// Replace the host input snapshot consumed by the next frame.
    pub fn set_input(&self, input: InputState) {
        lock(&self.shared).input = input;
    }

    /// Return and clear interleaved stereo i16 samples produced since last read.
    pub fn take_audio_samples(&self) -> Vec<i16> {
        std::mem::take(&mut lock(&self.shared).audio_samples)
    }

    pub fn take_message(&self) -> Option<String> {
        lock(&self.shared).last_message.take()
    }

    pub fn shutdown_requested(&self) -> bool {
        lock(&self.shared).shutdown_requested
    }
}

impl fmt::Debug for AzaharRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AzaharRuntime")
            .field("initialized", &self.initialized)
            .field("game_loaded", &self.game_loaded)
            .finish()
    }
}

impl Drop for AzaharRuntime {
    fn drop(&mut self) {
        unsafe {
            if self.game_loaded {
                (self.api.unload_game)();
                self.game_loaded = false;
            }
            if self.initialized {
                (self.api.deinit)();
                self.initialized = false;
            }
        }

        let mut active = lock(active_slot());
        if active
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.shared))
        {
            *active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joypad_buttons_and_bitmask_are_consistent() {
        let mut input = InputState::default();
        input.set_button(8, true);
        input.set_button(3, true);
        assert_eq!(input_value(&input, RETRO_DEVICE_JOYPAD, 0, 8), 1);
        assert_eq!(input_value(&input, RETRO_DEVICE_JOYPAD, 0, 3), 1);
        assert_eq!(
            input_value(&input, RETRO_DEVICE_JOYPAD, 0, RETRO_DEVICE_ID_JOYPAD_MASK),
            (1 << 8 | 1 << 3)
        );
        input.set_button(8, false);
        assert_eq!(input_value(&input, RETRO_DEVICE_JOYPAD, 0, 8), 0);
    }

    #[test]
    fn analog_pointer_and_mouse_inputs_preserve_signed_values() {
        let mut input = InputState::default();
        input.set_analog(0, -12_000, 23_000);
        input.set_mouse(-10, 20, 1);
        input.set_pointer(-30_000, 30_000, true);
        assert_eq!(input_value(&input, RETRO_DEVICE_ANALOG, 0, 0), -12_000);
        assert_eq!(input_value(&input, RETRO_DEVICE_ANALOG, 0, 1), 23_000);
        assert_eq!(input_value(&input, RETRO_DEVICE_MOUSE, 0, 0), -10);
        assert_eq!(input_value(&input, RETRO_DEVICE_MOUSE, 0, 2), 1);
        assert_eq!(input_value(&input, RETRO_DEVICE_POINTER, 0, 0), -30_000);
        assert_eq!(input_value(&input, RETRO_DEVICE_POINTER, 0, 2), 1);
    }

    #[test]
    fn frame_layout_rejects_bad_or_unbounded_surfaces() {
        assert_eq!(checked_frame_layout(400, 240, 1600), Some((1600, 384_000)));
        assert_eq!(checked_frame_layout(400, 240, 1599), None);
        assert_eq!(checked_frame_layout(0, 240, 1600), None);
        assert_eq!(checked_frame_layout(MAX_FRAME_DIMENSION + 1, 1, 1), None);
    }

    #[test]
    fn legacy_option_parser_preserves_default_and_allowed_choices() {
        assert_eq!(
            legacy_option_choices("CPU JIT; enabled|disabled"),
            vec!["enabled", "disabled"]
        );
        assert_eq!(
            legacy_option_choices("Graphics API; auto|Software|Vulkan"),
            vec!["auto", "Software", "Vulkan"]
        );
        assert_eq!(legacy_option_choices("Audio mode; hle"), vec!["hle"]);
        assert!(legacy_option_choices("Empty option; ").is_empty());
    }

    #[test]
    fn saved_core_option_is_used_before_game_load_only_when_still_advertised() {
        fn selected_graphics_api(preference: &str) -> String {
            let mut state =
                FrontendState::new(Path::new("system"), Path::new("save")).unwrap();
            state
                .preferred_options
                .insert("graphics_api".to_owned(), preference.to_owned());

            let key = CString::new("graphics_api").unwrap();
            let descriptor =
                CString::new("Graphics API; Auto|Software|Vulkan").unwrap();
            let mut variables = [
                RetroVariable {
                    key: key.as_ptr(),
                    value: descriptor.as_ptr(),
                },
                RetroVariable {
                    key: ptr::null(),
                    value: ptr::null(),
                },
            ];
            let registered = unsafe {
                register_legacy_variables(&mut state, variables.as_mut_ptr().cast())
            };
            assert!(registered);
            state
                .variables
                .get("graphics_api")
                .unwrap()
                .value
                .to_str()
                .unwrap()
                .to_owned()
        }

        assert_eq!(selected_graphics_api("Software"), "Software");
        assert_eq!(selected_graphics_api("Vulkan"), "Vulkan");
        assert_eq!(
            selected_graphics_api("OpenGL (removed by this build)"),
            "Auto"
        );
    }

    #[test]
    fn av_info_is_zero_initialized() {
        let info = RetroSystemAvInfo::default();
        assert_eq!(info.geometry.base_width, 0);
        assert_eq!(info.timing.sample_rate, 0.0);
    }
}
