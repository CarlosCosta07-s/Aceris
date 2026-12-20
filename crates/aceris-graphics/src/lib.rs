//! Native GPU presentation backends shared by the Aceris frontends.
//!
//! This crate deliberately stays outside aceris-core: operating-system
//! windows, GPU instances, surfaces, swapchains and host API objects are not
//! guest PICA state. The first GPU path uploads completed LCD frames to a host
//! texture and presents them through Direct3D 12, Vulkan, or OpenGL/OpenGL ES. Android RGBA
//! frames and desktop BGRX frames are uploaded in their native byte order; the
//! BGRX path avoids a per-frame CPU channel-conversion pass. The software PICA
//! renderer remains the compatibility reference and fallback.
//!
//! The raw-surface constructor is unsafe because the caller owns the native
//! display/window lifetime. The presenter must be dropped before those native
//! objects are destroyed.

mod pica_compute_session;
mod pica_vertex_compute;

pub use pica_compute_session::{PicaVertexComputeExecutor, PicaVertexComputeExecutorStats};
pub use pica_vertex_compute::{
    PICA_VERTEX_COMPUTE_PIPELINE_CACHE_CAPACITY, PICA_VERTEX_COMPUTE_WORKGROUP_SIZE,
    PicaVertexComputeError, PicaVertexComputePipeline, PicaVertexComputePipelineCache,
    PicaVertexComputeReadback, PicaVertexComputeVertex, build_pica_vertex_compute_wgsl,
};

use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PRESENT_SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vertex_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    var coordinates = array<vec2<f32>, 3>(
        vec2<f32>(0.0,  1.0),
        vec2<f32>(2.0,  1.0),
        vec2<f32>(0.0, -1.0),
    );

    var output: VertexOutput;
    output.position = vec4<f32>(positions[index], 0.0, 1.0);
    output.uv = coordinates[index];
    return output;
}

@group(0) @binding(0)
var frame_texture: texture_2d<f32>;

fn sample_frame(input: VertexOutput) -> vec4<f32> {
    let dimensions = textureDimensions(frame_texture);
    let upper = vec2<i32>(dimensions) - vec2<i32>(1, 1);
    let coordinates = clamp(
        vec2<i32>(input.uv * vec2<f32>(dimensions)),
        vec2<i32>(0, 0),
        upper,
    );
    return textureLoad(frame_texture, coordinates, 0);
}

@fragment
fn fragment_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return sample_frame(input);
}

// Desktop frames use BGRX: the final byte is padding, not alpha.
@fragment
fn fragment_bgrx_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let sampled = sample_frame(input);
    return vec4<f32>(sampled.rgb, 1.0);
}
"#;

/// Pixel byte layout of an uploaded host frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameUploadFormat {
    Rgba,
    Bgrx,
}

impl FrameUploadFormat {
    fn texture_format(self, srgb: bool) -> wgpu::TextureFormat {
        match (self, srgb) {
            (Self::Rgba, false) => wgpu::TextureFormat::Rgba8Unorm,
            (Self::Rgba, true) => wgpu::TextureFormat::Rgba8UnormSrgb,
            (Self::Bgrx, false) => wgpu::TextureFormat::Bgra8Unorm,
            (Self::Bgrx, true) => wgpu::TextureFormat::Bgra8UnormSrgb,
        }
    }
}

/// Selects which native host API wgpu should initialize.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsBackend {
    /// Enable available native APIs: DX12/Vulkan/GL on Windows, Vulkan/GL on
    /// Linux and Android, and Metal on macOS.
    Auto,
    /// Native OpenGL on desktop or OpenGL ES through EGL on Android.
    OpenGl,
    /// Vulkan through the platform Vulkan loader and surface extensions.
    Vulkan,
    /// Direct3D 12 through wgpu's native Windows backend.
    DirectX12,
    /// Disable host GPU presentation and keep the software window path.
    Software,
}

/// Host presentation policy, separate from the emulated 3DS LCD resolution.
///
/// The latency value is a hint to wgpu's surface implementation, not a
/// guarantee that the host compositor or driver will queue exactly that many frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentationOptions {
    pub mode: PresentationMode,
    /// Desired maximum number of presentation frames queued ahead (1..=3).
    pub max_frame_latency: u32,
}

/// Controls synchronization and latency when presenting completed LCD frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PresentationMode {
    /// Synchronize to the display refresh rate (the safe default).
    #[default]
    VSync,
    /// Prefer a non-tearing mailbox queue where available; otherwise retain VSync.
    LowLatency,
    /// Prefer an immediate/non-synchronized present mode; may tear.
    Immediate,
}

impl PresentationMode {
    pub const fn id(self) -> &'static str {
        match self {
            Self::VSync => "vsync",
            Self::LowLatency => "low-latency",
            Self::Immediate => "immediate",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vsync" | "fifo" => Ok(Self::VSync),
            "low-latency" | "low_latency" | "mailbox" => Ok(Self::LowLatency),
            "immediate" | "no-vsync" | "no_vsync" => Ok(Self::Immediate),
            _ => Err(format!(
                "unknown presentation mode {value:?}; use vsync, low-latency or immediate"
            )),
        }
    }
}

impl Default for PresentationOptions {
    fn default() -> Self {
        Self {
            mode: PresentationMode::VSync,
            max_frame_latency: 2,
        }
    }
}

impl PresentationOptions {
    pub fn new(mode: PresentationMode, max_frame_latency: u32) -> Result<Self, String> {
        let options = Self {
            mode,
            max_frame_latency,
        };
        options.validate()?;
        Ok(options)
    }

    fn validate(self) -> Result<(), String> {
        if !(1..=3).contains(&self.max_frame_latency) {
            return Err(format!(
                "ACERIS_MAX_FRAME_LATENCY must be between 1 and 3, got {}",
                self.max_frame_latency
            ));
        }
        Ok(())
    }

    /// Reads ACERIS_PRESENT_MODE and ACERIS_MAX_FRAME_LATENCY.
    /// Unset variables keep the safe VSync/two-frame defaults.
    pub fn from_env() -> Result<Self, String> {
        let mode = match env::var("ACERIS_PRESENT_MODE") {
            Ok(value) => PresentationMode::parse(&value)
                .map_err(|error| format!("invalid ACERIS_PRESENT_MODE: {error}"))?,
            Err(env::VarError::NotPresent) => PresentationMode::VSync,
            Err(error) => {
                return Err(format!("could not read ACERIS_PRESENT_MODE: {error}"));
            }
        };
        let max_frame_latency = match env::var("ACERIS_MAX_FRAME_LATENCY") {
            Ok(value) => value.parse::<u32>().map_err(|_| {
                format!("ACERIS_MAX_FRAME_LATENCY must be an integer, got {value:?}")
            })?,
            Err(env::VarError::NotPresent) => 2,
            Err(error) => {
                return Err(format!("could not read ACERIS_MAX_FRAME_LATENCY: {error}"));
            }
        };
        Self::new(mode, max_frame_latency)
    }

    /// Loads a global presentation config and applies environment overrides.
    /// Environment variables take precedence over values stored in the file.
    pub fn from_env_or_file(path: &Path) -> Result<Self, String> {
        let mut options = match fs::read_to_string(path) {
            Ok(contents) => Self::parse_config(&contents),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                return Err(format!(
                    "could not read presentation settings {}: {error}",
                    path.display()
                ));
            }
        };

        match env::var("ACERIS_PRESENT_MODE") {
            Ok(value) => {
                options.mode = PresentationMode::parse(&value)
                    .map_err(|error| format!("invalid ACERIS_PRESENT_MODE: {error}"))?;
            }
            Err(env::VarError::NotPresent) => {}
            Err(error) => {
                return Err(format!("could not read ACERIS_PRESENT_MODE: {error}"));
            }
        }

        match env::var("ACERIS_MAX_FRAME_LATENCY") {
            Ok(value) => {
                options.max_frame_latency = value.parse::<u32>().map_err(|_| {
                    format!("ACERIS_MAX_FRAME_LATENCY must be an integer, got {value:?}")
                })?;
            }
            Err(env::VarError::NotPresent) => {}
            Err(error) => {
                return Err(format!("could not read ACERIS_MAX_FRAME_LATENCY: {error}"));
            }
        }

        options.validate()?;
        Ok(options)
    }

    /// Parses the user-editable global `key=value` presentation file.
    /// Unknown keys and invalid values keep their safe defaults.
    pub fn parse_config(contents: &str) -> Self {
        let mut options = Self::default();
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
                    if let Ok(mode) = PresentationMode::parse(value) {
                        options.mode = mode;
                    }
                }
                "max_frame_latency" => {
                    if let Ok(value) = value.trim().parse::<u32>() {
                        if (1..=3).contains(&value) {
                            options.max_frame_latency = value;
                        }
                    }
                }
                _ => {}
            }
        }
        options
    }

    /// Serializes this policy as a portable UTF-8 `key=value` config.
    pub fn serialize_config(self) -> String {
        format!(
            "# Aceris global host presentation settings\nmode={}\nmax_frame_latency={}\n",
            self.mode.id(),
            self.max_frame_latency
        )
    }
}

fn select_present_mode(
    supported: &[wgpu::PresentMode],
    preference: PresentationMode,
) -> Option<wgpu::PresentMode> {
    let choices: &[wgpu::PresentMode] = match preference {
        PresentationMode::VSync => &[wgpu::PresentMode::Fifo, wgpu::PresentMode::AutoVsync],
        PresentationMode::LowLatency => &[
            wgpu::PresentMode::Mailbox,
            wgpu::PresentMode::Fifo,
            wgpu::PresentMode::AutoVsync,
        ],
        PresentationMode::Immediate => &[
            wgpu::PresentMode::Immediate,
            wgpu::PresentMode::AutoNoVsync,
            wgpu::PresentMode::Mailbox,
            wgpu::PresentMode::Fifo,
        ],
    };
    choices
        .iter()
        .copied()
        .find(|choice| supported.contains(choice))
}

impl GraphicsBackend {
    /// Reads ACERIS_GRAPHICS_BACKEND (auto, opengl, vulkan, dx12, software).
    /// An unset variable selects auto.
    pub fn from_env() -> Result<Self, String> {
        match env::var("ACERIS_GRAPHICS_BACKEND") {
            Ok(value) => Self::parse(&value),
            Err(env::VarError::NotPresent) => Ok(Self::Auto),
            Err(error) => Err(format!("could not read ACERIS_GRAPHICS_BACKEND: {error}")),
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "gl" | "opengl" | "gles" | "opengles" => Ok(Self::OpenGl),
            "vk" | "vulkan" => Ok(Self::Vulkan),
            "dx12" | "d3d12" | "directx12" | "direct3d12" => Ok(Self::DirectX12),
            "software" | "cpu" | "off" | "none" => Ok(Self::Software),
            _ => Err(format!(
                "unknown ACERIS_GRAPHICS_BACKEND value {value:?}; use auto, opengl, vulkan, dx12 or software"
            )),
        }
    }

    fn enabled_backends(self) -> Result<wgpu::Backends, String> {
        match self {
            Self::Auto => {
                #[cfg(target_os = "macos")]
                {
                    Ok(wgpu::Backends::METAL)
                }
                #[cfg(target_os = "windows")]
                {
                    Ok(wgpu::Backends::DX12 | wgpu::Backends::VULKAN | wgpu::Backends::GL)
                }
                #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
                {
                    Ok(wgpu::Backends::VULKAN | wgpu::Backends::GL)
                }
            }
            Self::OpenGl => Ok(wgpu::Backends::GL),
            Self::Vulkan => {
                #[cfg(target_os = "macos")]
                {
                    Err("Vulkan is not enabled on macOS; use auto (Metal) or software".to_string())
                }
                #[cfg(not(target_os = "macos"))]
                {
                    Ok(wgpu::Backends::VULKAN)
                }
            }
            Self::DirectX12 => {
                #[cfg(target_os = "windows")]
                {
                    Ok(wgpu::Backends::DX12)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Err(
                        "Direct3D 12 is only available on Windows; use Vulkan or OpenGL"
                            .to_string(),
                    )
                }
            }
            Self::Software => {
                Err("software presentation does not create a GPU presenter".to_string())
            }
        }
    }
}

fn create_present_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    surface_format: wgpu::TextureFormat,
    fragment_entry: &'static str,
    label: &'static str,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let color_targets = [Some(wgpu::ColorTargetState {
        format: surface_format,
        blend: None,
        write_mask: wgpu::ColorWrites::ALL,
    })];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vertex_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            compilation_options: Default::default(),
            targets: &color_targets,
        }),
        multiview_mask: None,
        cache,
    })
}

/// Describes the GPU actually selected by the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphicsAdapterInfo {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub backend: String,
    pub device_type: String,
}

const MAX_PERSISTED_PIPELINE_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const PIPELINE_CACHE_FILE_MAGIC: &[u8] = b"ACERIS_WGPU_PIPELINE_CACHE_V1\n";

/// Loads only small, non-empty cache payloads written by this Aceris cache
/// wrapper. Invalid, stale or truncated files are treated as cache misses.
fn load_pipeline_cache(path: &Path) -> Option<Vec<u8>> {
    let maximum_file_size =
        MAX_PERSISTED_PIPELINE_CACHE_BYTES + PIPELINE_CACHE_FILE_MAGIC.len() as u64;
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() <= PIPELINE_CACHE_FILE_MAGIC.len() as u64
        || metadata.len() > maximum_file_size
    {
        return None;
    }
    let contents = fs::read(path).ok()?;
    if contents.len() as u64 > maximum_file_size
        || contents.len() <= PIPELINE_CACHE_FILE_MAGIC.len()
        || !contents.starts_with(PIPELINE_CACHE_FILE_MAGIC)
    {
        return None;
    }
    let payload = &contents[PIPELINE_CACHE_FILE_MAGIC.len()..];
    if payload.is_empty() || payload.len() as u64 > MAX_PERSISTED_PIPELINE_CACHE_BYTES {
        return None;
    }
    Some(payload.to_vec())
}

/// Writes cache data through a temporary file so an interrupted shutdown does
/// not leave a partially written pipeline cache at the active path. Unix-like
/// platforms replace the destination atomically; Windows removes an old optional
/// cache first because std::fs::rename does not replace an existing file there.
fn store_pipeline_cache(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if data.is_empty() || data.len() as u64 > MAX_PERSISTED_PIPELINE_CACHE_BYTES {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("pipeline cache path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = fs::File::create(&temporary)?;
    if let Err(error) = file
        .write_all(PIPELINE_CACHE_FILE_MAGIC)
        .and_then(|()| file.write_all(data))
    {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Presents an already-composed RGBA8 frame through the selected host GPU.
///
/// The guest emulation core and its software PICA renderer are not bypassed by
/// this first presenter. It accelerates host texture upload/composition and
/// display submission; it is not yet a PICA draw-call rasterizer.
pub struct GraphicsPresenter {
    _instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bgrx_pipeline: wgpu::RenderPipeline,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipeline_cache_path: Option<PathBuf>,
    frame_layout: wgpu::BindGroupLayout,
    frame_texture: Option<wgpu::Texture>,
    frame_bind_group: Option<wgpu::BindGroup>,
    frame_dimensions: (u32, u32),
    frame_upload_format: Option<FrameUploadFormat>,
    adapter_info: GraphicsAdapterInfo,
    supported_present_modes: Vec<wgpu::PresentMode>,
    presentation_options: PresentationOptions,
}

impl GraphicsPresenter {
    /// Creates a GPU surface from already-owned native display/window handles.
    ///
    /// # Safety
    ///
    /// The caller must keep the native display and window alive until this
    /// presenter has been dropped. The presenter must be dropped before either
    /// native object is released or destroyed. On Android, retain an additional
    /// ANativeWindow reference for the full presenter lifetime.
    pub unsafe fn new(
        display_handle: Option<RawDisplayHandle>,
        window_handle: RawWindowHandle,
        width: u32,
        height: u32,
        backend: GraphicsBackend,
    ) -> Result<Self, String> {
        // Environment settings are useful for desktop launchers and Android
        // packaging; callers with a settings UI can use new_with_options.
        let options = PresentationOptions::from_env()?;
        // SAFETY: the caller's guarantees for the native handles are forwarded unchanged.
        unsafe {
            Self::new_with_options(
                display_handle,
                window_handle,
                width,
                height,
                backend,
                options,
            )
        }
    }

    /// Creates a presenter with an explicit host presentation policy.
    ///
    /// # Safety
    ///
    /// The caller must keep the native display and window alive until this
    /// presenter has been dropped. The presenter must be dropped before either
    /// native object is released or destroyed. On Android, retain an additional
    /// ANativeWindow reference for the full presenter lifetime.
    pub unsafe fn new_with_options(
        display_handle: Option<RawDisplayHandle>,
        window_handle: RawWindowHandle,
        width: u32,
        height: u32,
        backend: GraphicsBackend,
        options: PresentationOptions,
    ) -> Result<Self, String> {
        let cache_directory = env::var_os("ACERIS_GPU_CACHE_DIR").map(PathBuf::from);
        // SAFETY: the caller's guarantees for the native handles are forwarded unchanged.
        unsafe {
            Self::new_with_cache_directory_and_options(
                display_handle,
                window_handle,
                width,
                height,
                backend,
                cache_directory.as_deref(),
                options,
            )
        }
    }

    /// Creates a presenter with the default VSync/two-frame policy while
    /// optionally persisting the selected adapter's wgpu pipeline cache.
    ///
    /// The on-disk cache contains host GPU pipeline data only; it is not a
    /// PICA guest shader cache and is currently available through wgpu on Vulkan.
    ///
    /// # Safety
    ///
    /// The caller must keep the native display and window alive until this
    /// presenter has been dropped. The presenter must be dropped before either
    /// native object is released or destroyed. On Android, retain an additional
    /// ANativeWindow reference for the full presenter lifetime.
    pub unsafe fn new_with_cache_directory(
        display_handle: Option<RawDisplayHandle>,
        window_handle: RawWindowHandle,
        width: u32,
        height: u32,
        backend: GraphicsBackend,
        cache_directory: Option<&Path>,
    ) -> Result<Self, String> {
        let options = PresentationOptions::from_env()?;
        // SAFETY: this wrapper forwards the raw-handle lifetime contract unchanged.
        unsafe {
            Self::new_with_cache_directory_and_options(
                display_handle,
                window_handle,
                width,
                height,
                backend,
                cache_directory,
                options,
            )
        }
    }

    /// Creates a presenter with an explicit cache directory and presentation policy.
    ///
    /// # Safety
    ///
    /// The caller must keep the native display and window alive until this
    /// presenter has been dropped. The presenter must be dropped before either
    /// native object is released or destroyed.
    pub unsafe fn new_with_cache_directory_and_options(
        display_handle: Option<RawDisplayHandle>,
        window_handle: RawWindowHandle,
        width: u32,
        height: u32,
        backend: GraphicsBackend,
        cache_directory: Option<&Path>,
        options: PresentationOptions,
    ) -> Result<Self, String> {
        options.validate()?;
        if width == 0 || height == 0 {
            return Err("GPU surface dimensions must be non-zero".to_string());
        }
        let backends = backend.enabled_backends()?;
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        let instance = wgpu::Instance::new(descriptor);

        // SAFETY: the caller guarantees that both raw handles remain valid
        // until this presenter (and its surface) has been dropped.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: display_handle,
                raw_window_handle: window_handle,
            })
        }
        .map_err(|error| format!("could not create GPU surface: {error}"))?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|error| format!("no compatible {:?} GPU adapter: {error}", backend))?;

        let info = adapter.get_info();
        let pipeline_cache_key = wgpu::util::pipeline_cache_key(&info);
        let pipeline_cache_supported = pipeline_cache_key.is_some()
            && adapter.features().contains(wgpu::Features::PIPELINE_CACHE);
        let required_features = if pipeline_cache_supported {
            wgpu::Features::PIPELINE_CACHE
        } else {
            wgpu::Features::empty()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Aceris host presentation device"),
            required_features,
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .map_err(|error| format!("could not create GPU device: {error}"))?;

        let pipeline_cache_path = match (pipeline_cache_key, cache_directory) {
            (Some(key), Some(directory)) if pipeline_cache_supported => {
                Some(directory.join(format!("{key}.bin")))
            }
            _ => None,
        };
        let pipeline_cache_data = pipeline_cache_path.as_deref().and_then(load_pipeline_cache);
        let pipeline_cache = if pipeline_cache_supported {
            let descriptor = wgpu::PipelineCacheDescriptor {
                label: Some("Aceris persistent host pipeline cache"),
                data: pipeline_cache_data.as_deref(),
                fallback: true,
            };
            // SAFETY: cache bytes are loaded only from the path associated with
            // wgpu's adapter-specific pipeline cache key and were previously
            // returned by PipelineCache::get_data in this application.
            Some(unsafe { device.create_pipeline_cache(&descriptor) })
        } else {
            None
        };

        let mut surface_config = surface
            .get_default_config(&adapter, width, height)
            .ok_or_else(|| "the selected GPU cannot present to this surface".to_string())?;
        let supported_present_modes = surface.get_capabilities(&adapter).present_modes;
        let selected_mode = select_present_mode(&supported_present_modes, options.mode)
            .unwrap_or(surface_config.present_mode);
        surface_config.present_mode = selected_mode;
        surface_config.desired_maximum_frame_latency = options.max_frame_latency;
        surface.configure(&device, &surface_config);

        let frame_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Aceris frame texture layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Aceris host presentation pipeline layout"),
            bind_group_layouts: &[Some(&frame_layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Aceris original frame presentation shader"),
            source: wgpu::ShaderSource::Wgsl(PRESENT_SHADER.into()),
        });
        let pipeline = create_present_pipeline(
            &device,
            &pipeline_layout,
            &shader,
            surface_config.format,
            "fragment_main",
            "Aceris RGBA host presentation pipeline",
            pipeline_cache.as_ref(),
        );
        let bgrx_pipeline = create_present_pipeline(
            &device,
            &pipeline_layout,
            &shader,
            surface_config.format,
            "fragment_bgrx_main",
            "Aceris BGRX host presentation pipeline",
            pipeline_cache.as_ref(),
        );

        let adapter_info = GraphicsAdapterInfo {
            name: info.name.clone(),
            vendor: info.vendor,
            device: info.device,
            backend: format!("{:?}", info.backend),
            device_type: format!("{:?}", info.device_type),
        };

        Ok(Self {
            _instance: instance,
            surface,
            device,
            queue,
            surface_config,
            pipeline,
            bgrx_pipeline,
            pipeline_cache,
            pipeline_cache_path,
            frame_layout,
            frame_texture: None,
            frame_bind_group: None,
            frame_dimensions: (0, 0),
            frame_upload_format: None,
            adapter_info,
            supported_present_modes,
            presentation_options: options,
        })
    }

    pub fn adapter_info(&self) -> &GraphicsAdapterInfo {
        &self.adapter_info
    }

    /// Clones the device handle so emulation compute work can share this adapter.
    pub fn device_handle(&self) -> wgpu::Device {
        self.device.clone()
    }

    /// Clones the queue handle shared by presentation and guest compute work.
    pub fn queue_handle(&self) -> wgpu::Queue {
        self.queue.clone()
    }

    /// Reconfigures the swapchain after a native window resize.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err("GPU surface dimensions must be non-zero".to_string());
        }
        if self.surface_config.width == width && self.surface_config.height == height {
            return Ok(());
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
        Ok(())
    }

    /// Returns the requested presentation policy currently applied to this surface.
    pub fn presentation_options(&self) -> PresentationOptions {
        self.presentation_options
    }

    /// Returns the concrete mode chosen from this surface's supported capabilities.
    pub fn active_present_mode(&self) -> wgpu::PresentMode {
        self.surface_config.present_mode
    }

    /// Changes VSync/latency at runtime without recreating the GPU device.
    ///
    /// Low-latency mode prefers Mailbox (no tearing) and falls back to FIFO.
    /// Immediate mode may tear and is only selected when the surface advertises it.
    pub fn set_presentation_options(&mut self, options: PresentationOptions) -> Result<(), String> {
        options.validate()?;
        let mode = select_present_mode(&self.supported_present_modes, options.mode)
            .ok_or_else(|| "the selected surface exposes no present modes".to_string())?;
        self.surface_config.present_mode = mode;
        self.surface_config.desired_maximum_frame_latency = options.max_frame_latency;
        self.surface.configure(&self.device, &self.surface_config);
        self.presentation_options = options;
        Ok(())
    }

    /// Uploads an RGBA8 frame. Transient surface timeouts/occlusion are non-fatal.
    ///
    /// Use [`Self::present_rgba_with_status`] when the caller must distinguish a
    /// submitted frame from one skipped because the surface was unavailable.
    pub fn present_rgba(&mut self, rgba: &[u8], width: u32, height: u32) -> Result<(), String> {
        self.present_rgba_with_status(rgba, width, height)
            .map(|_| ())
    }

    /// Uploads RGBA8 and reports whether the frame was submitted for presentation.
    ///
    /// Returns `Ok(false)` for a transient surface timeout or an occluded surface;
    /// these conditions are not device-loss errors and should be retried next frame.
    pub fn present_rgba_with_status(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) -> Result<bool, String> {
        let byte_len = frame_byte_len(width, height)?;
        if rgba.len() != byte_len {
            return Err(format!(
                "RGBA frame has {} bytes; {} were required for {width}x{height}",
                rgba.len(),
                byte_len
            ));
        }
        self.present_pixels(rgba, width, height, FrameUploadFormat::Rgba)
    }

    /// Uploads tightly packed BGRX8 bytes directly as a BGRA texture.
    /// The shader ignores the padding byte and forces alpha to fully opaque.
    pub fn present_bgrx(&mut self, bgrx: &[u8], width: u32, height: u32) -> Result<(), String> {
        self.present_bgrx_with_status(bgrx, width, height)
            .map(|_| ())
    }

    /// Uploads BGRX8 and reports whether the frame was submitted for presentation.
    ///
    /// Returns `Ok(false)` for a transient surface timeout or an occluded surface.
    pub fn present_bgrx_with_status(
        &mut self,
        bgrx: &[u8],
        width: u32,
        height: u32,
    ) -> Result<bool, String> {
        let byte_len = frame_byte_len(width, height)?;
        if bgrx.len() != byte_len {
            return Err(format!(
                "BGRX frame has {} bytes; {} were required for {width}x{height}",
                bgrx.len(),
                byte_len
            ));
        }
        self.present_pixels(bgrx, width, height, FrameUploadFormat::Bgrx)
    }

    fn present_pixels(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        upload_format: FrameUploadFormat,
    ) -> Result<bool, String> {
        if width != self.surface_config.width || height != self.surface_config.height {
            self.resize(width, height)?;
        }
        let mut configure_after_present = false;
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                configure_after_present = true;
                frame
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.surface_config);
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(frame) => frame,
                    wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                        configure_after_present = true;
                        frame
                    }
                    wgpu::CurrentSurfaceTexture::Timeout
                    | wgpu::CurrentSurfaceTexture::Occluded => return Ok(false),
                    wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                        return Err(
                            "GPU surface remained outdated or lost after reconfiguration"
                                .to_string(),
                        );
                    }
                    wgpu::CurrentSurfaceTexture::Validation => {
                        return Err("GPU surface acquisition failed validation".to_string());
                    }
                }
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err("GPU surface acquisition failed validation".to_string());
            }
        };
        // Acquire a presentable swapchain image before uploading the full
        // frame. Timeout/occlusion returns above without allocating or
        // transferring a texture that cannot be displayed this iteration.
        self.ensure_frame_texture(width, height, upload_format);
        let texture = self
            .frame_texture
            .as_ref()
            .ok_or_else(|| "GPU frame texture was not allocated".to_string())?;
        let bytes_per_row = width
            .checked_mul(4)
            .ok_or_else(|| "GPU frame row is too wide".to_string())?;
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Aceris frame presentation commands"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Aceris host presentation pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(match upload_format {
                FrameUploadFormat::Rgba => &self.pipeline,
                FrameUploadFormat::Bgrx => &self.bgrx_pipeline,
            });
            pass.set_bind_group(
                0,
                self.frame_bind_group
                    .as_ref()
                    .ok_or_else(|| "GPU frame bind group was not created".to_string())?,
                &[],
            );
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        if configure_after_present {
            self.surface.configure(&self.device, &self.surface_config);
        }
        Ok(true)
    }

    fn ensure_frame_texture(&mut self, width: u32, height: u32, upload_format: FrameUploadFormat) {
        if self.frame_dimensions == (width, height)
            && self.frame_upload_format == Some(upload_format)
        {
            return;
        }
        let format = upload_format.texture_format(self.surface_config.format.is_srgb());
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Aceris completed frame texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Aceris completed frame bind group"),
            layout: &self.frame_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        self.frame_texture = Some(texture);
        self.frame_bind_group = Some(bind_group);
        self.frame_dimensions = (width, height);
        self.frame_upload_format = Some(upload_format);
    }
}

impl Drop for GraphicsPresenter {
    fn drop(&mut self) {
        let (Some(cache), Some(path)) = (&self.pipeline_cache, &self.pipeline_cache_path) else {
            return;
        };
        let Some(data) = cache.get_data() else {
            return;
        };
        if let Err(error) = store_pipeline_cache(path, &data) {
            eprintln!("could not persist Aceris GPU pipeline cache: {error}");
        }
    }
}

fn frame_byte_len(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("frame dimensions must be non-zero".to_string());
    }
    let width = usize::try_from(width).map_err(|_| "frame width is too large")?;
    let height = usize::try_from(height).map_err(|_| "frame height is too large")?;
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "frame dimensions overflow".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_cache_storage_round_trips_and_uses_atomic_temp_file() {
        let directory =
            std::env::temp_dir().join(format!("aceris-gpu-pipeline-cache-{}", std::process::id()));
        let path = directory.join("adapter.bin");
        let data = [0x41, 0x43, 0x45, 0x52, 0x49, 0x53];

        store_pipeline_cache(&path, &data).unwrap();
        assert_eq!(load_pipeline_cache(&path).as_deref(), Some(&data[..]));
        assert!(
            !path
                .with_extension(format!("tmp-{}", std::process::id()))
                .exists()
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn pipeline_cache_storage_rejects_empty_and_oversized_files() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-gpu-pipeline-cache-limit-{}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let empty_path = directory.join("empty.bin");
        store_pipeline_cache(&empty_path, &[]).unwrap();
        assert!(!empty_path.exists());
        assert!(load_pipeline_cache(&empty_path).is_none());

        let oversized_path = directory.join("oversized.bin");
        let file = fs::File::create(&oversized_path).unwrap();
        file.set_len(
            MAX_PERSISTED_PIPELINE_CACHE_BYTES + PIPELINE_CACHE_FILE_MAGIC.len() as u64 + 1,
        )
        .unwrap();
        assert!(load_pipeline_cache(&oversized_path).is_none());

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn pipeline_cache_storage_rejects_unknown_file_versions() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-gpu-pipeline-cache-version-{}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("adapter.bin");
        fs::write(&path, b"not an Aceris cache").unwrap();
        assert!(load_pipeline_cache(&path).is_none());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn backend_names_are_parsed_case_insensitively() {
        assert_eq!(
            GraphicsBackend::parse("OpenGL").unwrap(),
            GraphicsBackend::OpenGl
        );
        assert_eq!(
            GraphicsBackend::parse("VK").unwrap(),
            GraphicsBackend::Vulkan
        );
        assert_eq!(
            GraphicsBackend::parse("D3D12").unwrap(),
            GraphicsBackend::DirectX12
        );
        assert_eq!(
            GraphicsBackend::parse("DirectX12").unwrap(),
            GraphicsBackend::DirectX12
        );
        assert_eq!(
            GraphicsBackend::parse("SOFTWARE").unwrap(),
            GraphicsBackend::Software
        );
        assert_eq!(
            GraphicsBackend::parse("auto").unwrap(),
            GraphicsBackend::Auto
        );
    }

    #[test]
    fn native_backend_selection_matches_the_host_platform() {
        let automatic = GraphicsBackend::Auto.enabled_backends().unwrap();

        #[cfg(target_os = "windows")]
        {
            assert!(automatic.contains(wgpu::Backends::DX12));
            assert!(automatic.contains(wgpu::Backends::VULKAN));
            assert!(automatic.contains(wgpu::Backends::GL));
            assert_eq!(
                GraphicsBackend::DirectX12.enabled_backends().unwrap(),
                wgpu::Backends::DX12
            );
        }

        #[cfg(target_os = "macos")]
        assert_eq!(automatic, wgpu::Backends::METAL);

        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            assert!(automatic.contains(wgpu::Backends::VULKAN));
            assert!(automatic.contains(wgpu::Backends::GL));
            assert!(GraphicsBackend::DirectX12.enabled_backends().is_err());
        }
    }

    #[test]
    fn unsupported_backend_names_return_a_useful_error() {
        assert!(
            GraphicsBackend::parse("directx")
                .unwrap_err()
                .contains("ACERIS_GRAPHICS_BACKEND")
        );
    }

    #[test]
    fn presentation_mode_ids_and_parser_are_stable() {
        assert_eq!(PresentationMode::VSync.id(), "vsync");
        assert_eq!(PresentationMode::LowLatency.id(), "low-latency");
        assert_eq!(PresentationMode::Immediate.id(), "immediate");
        assert_eq!(
            PresentationMode::parse("MAILBOX").unwrap(),
            PresentationMode::LowLatency
        );
        assert!(PresentationMode::parse("adaptive").is_err());
    }

    #[test]
    fn presentation_options_default_to_vsync_and_two_queued_frames() {
        assert_eq!(
            PresentationOptions::default(),
            PresentationOptions {
                mode: PresentationMode::VSync,
                max_frame_latency: 2,
            }
        );
    }

    #[test]
    fn presentation_options_config_round_trips_and_ignores_invalid_values() {
        let options = PresentationOptions::new(PresentationMode::LowLatency, 1).unwrap();
        assert_eq!(
            PresentationOptions::parse_config(&options.serialize_config()),
            options
        );

        let parsed = PresentationOptions::parse_config(
            "# comment\nmode=immediate\nmax_frame_latency=9\nunknown=value\n",
        );
        assert_eq!(parsed.mode, PresentationMode::Immediate);
        assert_eq!(parsed.max_frame_latency, 2);
    }

    #[test]
    fn presentation_options_reject_invalid_latency_values() {
        assert!(PresentationOptions::new(PresentationMode::VSync, 0).is_err());
        assert!(PresentationOptions::new(PresentationMode::VSync, 4).is_err());
        assert!(PresentationOptions::new(PresentationMode::LowLatency, 1).is_ok());
    }

    #[test]
    fn present_mode_selection_prefers_vsync_mailbox_and_immediate_correctly() {
        use wgpu::PresentMode as P;

        assert_eq!(
            select_present_mode(
                &[P::Immediate, P::Fifo, P::Mailbox],
                PresentationMode::VSync
            ),
            Some(P::Fifo)
        );
        assert_eq!(
            select_present_mode(&[P::Fifo, P::Mailbox], PresentationMode::LowLatency),
            Some(P::Mailbox)
        );
        assert_eq!(
            select_present_mode(&[P::Fifo], PresentationMode::LowLatency),
            Some(P::Fifo),
            "low-latency mode falls back to the safe VSync path"
        );
        assert_eq!(
            select_present_mode(&[P::Fifo, P::Immediate], PresentationMode::Immediate),
            Some(P::Immediate)
        );
    }

    #[test]
    fn frame_dimensions_are_checked_before_allocation() {
        assert_eq!(frame_byte_len(320, 240).unwrap(), 320 * 240 * 4);
        assert!(frame_byte_len(0, 240).is_err());
        assert!(frame_byte_len(u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn rgba_and_bgrx_uploads_select_native_texture_formats() {
        assert_eq!(
            FrameUploadFormat::Rgba.texture_format(false),
            wgpu::TextureFormat::Rgba8Unorm
        );
        assert_eq!(
            FrameUploadFormat::Rgba.texture_format(true),
            wgpu::TextureFormat::Rgba8UnormSrgb
        );
        assert_eq!(
            FrameUploadFormat::Bgrx.texture_format(false),
            wgpu::TextureFormat::Bgra8Unorm
        );
        assert_eq!(
            FrameUploadFormat::Bgrx.texture_format(true),
            wgpu::TextureFormat::Bgra8UnormSrgb
        );
    }

    #[test]
    fn presentation_shaders_validate_as_wgsl_without_a_gpu() {
        let module = naga::front::wgsl::parse_str(PRESENT_SHADER)
            .expect("Aceris presentation WGSL should parse");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("Aceris presentation WGSL should validate");
    }

    #[test]
    fn bgrx_shader_ignores_the_padding_byte() {
        assert!(PRESENT_SHADER.contains("return vec4<f32>(sampled.rgb, 1.0);"));
    }
}
