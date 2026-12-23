//! Top-level emulated system.

use crate::azahar::{
    AvInfo as AzaharAvInfo, AzaharRuntime, InputState as AzaharInputState,
    VideoFrame as AzaharVideoFrame,
};
use crate::azahar_options::AzaharCoreOptionsStore;
use crate::cpu::{Arm11Core, MpcoreScu};
use crate::game_identity::GameIdentity;
use crate::gpu::{
    DisplayTransferRequest, GSP_GX_COMMAND_DISPLAY_TRANSFER, GSP_GX_COMMAND_FLUSH_CACHE_REGIONS,
    GSP_GX_COMMAND_MEMORY_FILL, GSP_GX_COMMAND_PROCESS_COMMAND_LIST, GSP_GX_COMMAND_QUEUE_SIZE,
    GSP_GX_COMMAND_REQUEST_DMA, GSP_GX_COMMAND_TEXTURE_COPY, GSP_INTERRUPT_QUEUE_SIZE,
    GSP_INVALID_ADDRESS_RESULT, GpuDmaAddressSpace, GpuPhysicalMemory, GspDisplayTransfer,
    GspDmaRequest, GspFlushCacheRegions, GspGxCommandQueue, GspGxCommandQueueError, GspInterruptId,
    GspInterruptQueuePushResult, GspInterruptRelayQueue, GspMemoryFill, GspMemoryFillBuffer,
    GspProcessCommandList, GspTextureCopy, MAX_GSP_DMA_BYTES, Pica200, PicaDrawRequest,
    PicaFragmentRenderSession, PicaRenderReport, PicaRenderSession, PicaRenderSettings,
    PicaTextureCacheStats, PicaVertexShaderExecutor, REG_ATTRIBBUFFERS_LOC, TextureCopyError,
    TextureCopyRequest, VRAM_BASE, VRAM_SIZE, display_transfer_buffer_sizes,
    display_transfer_signals_ppf, execute_display_transfer, execute_texture_copy,
};
use crate::hid::{
    HID_EVENT_COUNT, HID_SHARED_MEMORY_BLOCK_SIZE, HidSharedMemory, event as hid_event,
};
use crate::input::{InputSnapshot, InputState, pad};
use crate::loader::cia::{
    Aes128CbcReader, CiaArchiveReader, CiaContentLocation, TicketCommonKeyStore, cia_content_iv,
    tmd::CONTENT_TYPE_ENCRYPTED,
};
use crate::loader::crypto_config::UserCryptoConfig;
use crate::loader::ncsd::ncch::{self, crypto::AES_BLOCK_SIZE};
#[cfg(test)]
use crate::loader::ncsd::process::{SharedMemoryBackingCatalog, SharedMemoryStateError};
use crate::loader::ncsd::session::gsp_service::{
    GSP_SHARED_MEMORY_BASE, GSP_SHARED_MEMORY_SIZE, GspClientUnregistration,
    GspInterruptDispatchReport, GspIpcRequest, GspIpcResultResponse,
    GspRegisterInterruptRelayQueueResponse, GspRenderingRightAcquireOutcome,
    GspRenderingRightHandoff, GspServiceError, GspServiceRegistry, decode_gsp_ipc_request,
};
use crate::loader::ncsd::session::ipc::{IpcCommandHeader, IpcMessage};
use crate::loader::ncsd::session::kernel::{KernelHandleError, ServiceSessionKind};
use crate::loader::ncsd::session::{Arm11RunStopReason, ThreadId};
use crate::loader::ncsd::session::{
    RESULT_INVALID_ADDRESS, RESULT_INVALID_ENUM, RESULT_INVALID_HANDLE, RESULT_OUT_OF_MEMORY,
};
use crate::loader::ncsd::{Arm11ProcessSession, Arm11RunReport, NcsdHeader, NcsdImageReader};
use crate::loader::threedsx::ThreeDsxImage;
use crate::loader::{self, ImageFormat};
#[cfg(test)]
use crate::save_state::{SaveStateError, SaveStatePayload, SaveStateSection, section_id};
use crate::video::{
    DualScreenDisplay, LcdController, LcdPanel, PDC_CONTROL, PDC_CONTROL_ENABLED,
    PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_A_SECOND, PDC_FRAMEBUFFER_B_FIRST,
    PDC_FRAMEBUFFER_B_SECOND, PDC_FRAMEBUFFER_FORMAT, PDC_FRAMEBUFFER_SELECT,
    PDC_FRAMEBUFFER_STRIDE, ScreenTarget,
};
use aceris_common::{Error, Result};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingGspAcquire {
    client_id: u8,
    thread_id: ThreadId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingDspPipeRead {
    thread_id: ThreadId,
    pipe: u32,
    command: u32,
    size: usize,
    destination: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingGspVramSysAreaRequest {
    thread_id: ThreadId,
    command: u32,
}

const GSP_PERF_INTERRUPT_COUNT: usize = 7;
const GSP_PERF_VBLANK_NANOS: u32 = 16_713_680; // 4,481,136 ARM11 ticks at 268,111,856 Hz.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GspPerformanceEntry {
    delta_time: u32,
    sum_time: u32,
}

#[derive(Clone, Debug, Default)]
struct GspPerformanceRecorder {
    enabled: bool,
    entries: [GspPerformanceEntry; GSP_PERF_INTERRUPT_COUNT],
}

impl GspPerformanceRecorder {
    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.entries.fill(GspPerformanceEntry::default());
        }
    }

    fn record_interrupt(&mut self, interrupt: GspInterruptId, elapsed_nanos: u32) {
        if !self.enabled {
            return;
        }
        let entry = &mut self.entries[interrupt.raw() as usize];
        entry.delta_time = elapsed_nanos;
        entry.sum_time = entry.sum_time.wrapping_add(elapsed_nanos);
    }

    /// GSP GetPerfLog has a success word followed by delta/sum pairs for
    /// PSC0, PSC1, PDC0, PDC1, PPF, P3D and DMA.
    fn response_words(&self) -> [u32; 15] {
        let mut words = [0; 15];
        for (index, entry) in self.entries.iter().enumerate() {
            words[1 + index * 2] = entry.delta_time;
            words[2 + index * 2] = entry.sum_time;
        }
        words
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingServiceLookup {
    thread_id: ThreadId,
    service_manager_handle: u32,
    service_name: [u8; 8],
}

/// Cheat access uses the same virtual address space and permission checks as
/// guest ARM11 loads/stores. The multi-byte overrides prevent partial writes
/// when a code crosses an unmapped or read-only boundary.
struct ProcessSessionCheatMemory<'a>(&'a mut Arm11ProcessSession);

impl crate::cheats::CheatMemory for ProcessSessionCheatMemory<'_> {
    fn read8(&mut self, address: u32) -> Option<u8> {
        let mut bytes = [0u8; 1];
        self.0.read_memory_bytes(address, &mut bytes).ok()?;
        Some(bytes[0])
    }

    fn write8(&mut self, address: u32, value: u8) -> bool {
        self.0.write_memory_bytes(address, &[value]).is_ok()
    }

    fn read16(&mut self, address: u32) -> Option<u16> {
        let mut bytes = [0u8; 2];
        self.0.read_memory_bytes(address, &mut bytes).ok()?;
        Some(u16::from_le_bytes(bytes))
    }

    fn read32(&mut self, address: u32) -> Option<u32> {
        let mut bytes = [0u8; 4];
        self.0.read_memory_bytes(address, &mut bytes).ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    fn write16(&mut self, address: u32, value: u16) -> bool {
        self.0
            .write_memory_bytes(address, &value.to_le_bytes())
            .is_ok()
    }

    fn write32(&mut self, address: u32, value: u32) -> bool {
        self.0
            .write_memory_bytes(address, &value.to_le_bytes())
            .is_ok()
    }
}

/// Reads the primary NCCH title ID and restores the reader to offset zero.
///
/// The NCCH parser validates the declared container ranges. This metadata is
/// used only as a stable per-title settings key, not as a claim of signature
/// authenticity. A zero/missing title ID is represented as no identity.
fn inspect_ncsd_game_identity<R: Read + Seek>(reader: &mut R) -> Result<Option<GameIdentity>> {
    let identity = {
        let ncch = NcsdImageReader::open(&mut *reader)
            .and_then(|image| image.open_primary_ncch())
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not inspect NCSD title identity: {error}"),
                ))
            })?;
        GameIdentity::from_title_id(ncch.header().program_id)
    };

    let position = reader.seek(SeekFrom::Start(0))?;
    if position != 0 {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "reader did not rewind after NCSD identity inspection",
        )));
    }
    Ok(identity)
}

/// DSP RegisterInterruptEvents: all six kernel event slots are occupied.
const RESULT_DSP_TOO_MANY_EVENTS: u32 = (25 << 27) | (3 << 21) | (41 << 10) | 1023;

const GSP_BUSY_MEMORY_FILL: u8 = 1 << 0;
const GSP_BUSY_DISPLAY_TRANSFER: u8 = 1 << 1;
const GSP_BUSY_TEXTURE_COPY: u8 = 1 << 2;
const GSP_BUSY_FLUSH_CACHE_REGIONS: u8 = 1 << 3;

/// Maps the public GSP relay event identifiers to their ARM11 hardware IRQs.
/// The DMA relay entry is intentionally not mapped until its hardware source is
/// unambiguous in the documented Aceris execution path.
const fn gsp_hardware_interrupt_id(interrupt: GspInterruptId) -> Option<u32> {
    match interrupt {
        GspInterruptId::Psc0 => Some(0x28),
        GspInterruptId::Psc1 => Some(0x29),
        GspInterruptId::Pdc0 => Some(0x2A),
        GspInterruptId::Pdc1 => Some(0x2B),
        GspInterruptId::Ppf => Some(0x2C),
        GspInterruptId::P3d => Some(0x2D),
        GspInterruptId::Dma => None,
    }
}

/// Relative GX busy flags retained until their matching completion path runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GspBusyState {
    command_mask: u8,
}

impl GspBusyState {
    const fn flag_for_command(command_id: u8) -> u8 {
        match command_id {
            GSP_GX_COMMAND_MEMORY_FILL => GSP_BUSY_MEMORY_FILL,
            GSP_GX_COMMAND_DISPLAY_TRANSFER => GSP_BUSY_DISPLAY_TRANSFER,
            GSP_GX_COMMAND_TEXTURE_COPY => GSP_BUSY_TEXTURE_COPY,
            GSP_GX_COMMAND_FLUSH_CACHE_REGIONS => GSP_BUSY_FLUSH_CACHE_REGIONS,
            _ => 0,
        }
    }

    const fn rejects(self, command_id: u8, fail_if_busy: bool) -> bool {
        if fail_if_busy {
            self.command_mask != 0
        } else {
            let flag = Self::flag_for_command(command_id);
            flag != 0 && self.command_mask & flag != 0
        }
    }

    fn begin(&mut self, command_id: u8) {
        self.command_mask |= Self::flag_for_command(command_id);
    }

    fn complete(&mut self, command_id: u8) {
        self.command_mask &= !Self::flag_for_command(command_id);
    }

    #[cfg(test)]
    const fn is_busy(self, command_id: u8) -> bool {
        self.command_mask & Self::flag_for_command(command_id) != 0
    }
}

const GSP_TOP_FRAMEBUFFER_INFO_OFFSET: u32 = 0x200;
const GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET: u32 = 0x240;
const GSP_FRAMEBUFFER_INFO_CLIENT_STRIDE: u32 = 0x80;
const GSP_FRAMEBUFFER_INFO_HEADER_SIZE: u32 = 4;
const GSP_FRAMEBUFFER_INFO_ENTRY_SIZE: u32 = 0x1C;
const GSP_FRAMEBUFFER_INFO_NEW_DATA: u8 = 1;
const GSP_RELAY_QUEUE_ALLOW_SAVE_VRAM_SYS_AREA: u32 = 1;
const GSP_VRAM_BACKUP_BANK_SIZE: usize = 0x80000;
const GSP_VRAM_BACKUP_BANK_COUNT: usize = VRAM_SIZE as usize / GSP_VRAM_BACKUP_BANK_SIZE;
const GSP_VRAM_BACKUP_BANK_MASKS: [u8; GSP_VRAM_BACKUP_BANK_COUNT] =
    [1, 1, 1, 3, 3, 3, 1, 5, 5, 3, 3, 3];
const GSP_VRAM_SAVE_AREA_TOP_LEFT: u32 = VRAM_BASE + 0x273000;
const GSP_VRAM_SAVE_AREA_TOP_RIGHT: u32 = VRAM_BASE + 0x2B9800;
const GSP_VRAM_SAVE_AREA_BOTTOM: u32 = VRAM_BASE + 0x4C7800;

/// Returns the HLE endpoint class exposed by the current single-process system.
///
/// gsp::Gpu is handled separately because it carries per-client rendering state.
fn hle_service_kind(service_name: &[u8]) -> Option<ServiceSessionKind> {
    match service_name {
        b"hid:USER" | b"hid:SPVR" => Some(ServiceSessionKind::Hid),
        b"cfg:u" | b"cfg:i" | b"cfg:s" => Some(ServiceSessionKind::Cfg),
        b"APT:U" | b"APT:S" | b"APT:A" | b"apt:U" => Some(ServiceSessionKind::Apt),
        b"fs:USER" => Some(ServiceSessionKind::Fs),
        b"ptm:u" => Some(ServiceSessionKind::Ptm),
        b"ptm:play" => Some(ServiceSessionKind::PtmPlay),
        b"ptm:gets" => Some(ServiceSessionKind::PtmGets),
        b"mcu::HWC" => Some(ServiceSessionKind::McuHwc),
        b"dsp::DSP" => Some(ServiceSessionKind::Dsp),
        b"csnd:SND" => Some(ServiceSessionKind::Csnd),
        name => STUB_SERVICES
            .iter()
            .position(|(stub, _)| stub.as_bytes() == name)
            .map(|index| ServiceSessionKind::Stub(index as u8)),
    }
}

fn hle_service_is_registered(service_name: &[u8]) -> bool {
    service_name == b"gsp::Gpu" || hle_service_kind(service_name).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingGspFramebufferInfo {
    panel: LcdPanel,
    flags_address: u32,
    cleared_flags: u8,
    active_buffer: u32,
    left_address: u32,
    right_address: u32,
    stride: u32,
    format: u32,
    status: u32,
}

/// GSP's cached display-capture metadata for one LCD panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GspDisplayCaptureInfo {
    active_buffer: u32,
    address_left: u32,
    address_right: u32,
    format: u32,
    stride: u32,
    status: u32,
}

/// Errors while saving or restoring the two-stage GSP VRAM system area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GspVramSysAreaBackupError {
    Allocation,
    PhysicalMemory,
}

/// Bank-granular VRAM snapshot matching Azahar's two-stage state machine.
/// State 0 is idle, state 1 has stage 0 saved, state 2 has both stages saved.
#[derive(Debug)]
struct GspVramSysAreaBackup {
    state: u8,
    banks: [Option<Vec<u8>>; GSP_VRAM_BACKUP_BANK_COUNT],
}

impl Default for GspVramSysAreaBackup {
    fn default() -> Self {
        Self {
            state: 0,
            banks: std::array::from_fn(|_| None),
        }
    }
}

impl GspVramSysAreaBackup {
    fn save_with_state(
        &mut self,
        requested_state: u8,
        memory: &GpuPhysicalMemory,
    ) -> std::result::Result<(), GspVramSysAreaBackupError> {
        let (mask, next_state) = match (requested_state, self.state) {
            (0, 0) => (1 << 1, 1),
            (1, 1) => (1 << 2, 2),
            _ => return Ok(()),
        };

        let mut pending = Vec::new();
        pending
            .try_reserve_exact(GSP_VRAM_BACKUP_BANK_COUNT)
            .map_err(|_| GspVramSysAreaBackupError::Allocation)?;
        for (bank, bank_mask) in GSP_VRAM_BACKUP_BANK_MASKS.iter().copied().enumerate() {
            if bank_mask & mask == 0 {
                continue;
            }
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(GSP_VRAM_BACKUP_BANK_SIZE)
                .map_err(|_| GspVramSysAreaBackupError::Allocation)?;
            bytes.resize(GSP_VRAM_BACKUP_BANK_SIZE, 0);
            let address = VRAM_BASE + (bank * GSP_VRAM_BACKUP_BANK_SIZE) as u32;
            memory
                .read(address, &mut bytes)
                .map_err(|_| GspVramSysAreaBackupError::PhysicalMemory)?;
            pending.push((bank, bytes));
        }

        for (bank, bytes) in pending {
            self.banks[bank] = Some(bytes);
        }
        self.state = next_state;
        Ok(())
    }

    fn restore_with_state(
        &mut self,
        requested_state: u8,
        memory: &mut GpuPhysicalMemory,
    ) -> std::result::Result<(), GspVramSysAreaBackupError> {
        let (mask, next_state) = match (requested_state, self.state) {
            (1, 2) => (1 << 2, 1),
            (0, 1) => (1 << 1, 0),
            _ => return Ok(()),
        };

        // Validate all selected banks before writing any of them.
        for (bank, bank_mask) in GSP_VRAM_BACKUP_BANK_MASKS.iter().copied().enumerate() {
            if bank_mask & mask == 0 {
                continue;
            }
            let address = VRAM_BASE + (bank * GSP_VRAM_BACKUP_BANK_SIZE) as u32;
            memory
                .validate_range(address, GSP_VRAM_BACKUP_BANK_SIZE)
                .map_err(|_| GspVramSysAreaBackupError::PhysicalMemory)?;
            let bytes = self.banks[bank]
                .as_deref()
                .ok_or(GspVramSysAreaBackupError::PhysicalMemory)?;
            if bytes.len() != GSP_VRAM_BACKUP_BANK_SIZE {
                return Err(GspVramSysAreaBackupError::PhysicalMemory);
            }
        }

        // The backup slices are already staged in fixed bank slots; write them
        // directly without cloning multi-megabyte buffers.
        for (bank, bank_mask) in GSP_VRAM_BACKUP_BANK_MASKS.iter().copied().enumerate() {
            if bank_mask & mask == 0 {
                continue;
            }
            let address = VRAM_BASE + (bank * GSP_VRAM_BACKUP_BANK_SIZE) as u32;
            let bytes = self.banks[bank]
                .as_deref()
                .ok_or(GspVramSysAreaBackupError::PhysicalMemory)?;
            memory
                .write(address, bytes)
                .map_err(|_| GspVramSysAreaBackupError::PhysicalMemory)?;
        }
        self.state = next_state;
        Ok(())
    }

    fn is_saved(&self) -> bool {
        self.state == 2
    }
}

/// One dirty capture-info entry read from the active client's shared memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingGspDisplayCaptureInfo {
    info: GspDisplayCaptureInfo,
    flags_address: u32,
    cleared_flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedGspFramebufferInfo {
    info: PendingGspFramebufferInfo,
    left_physical_address: u32,
    right_physical_address: u32,
}

/// Failures while assembling the currently supported ARM11 save-state sections.
#[cfg(test)]
#[derive(Debug)]
pub(crate) enum SystemSaveStateError {
    ActiveProcessUnavailable,
    AllocationFailed,
    Section(SaveStateError),
    SharedMemory(SharedMemoryStateError),
    Cpu(crate::cpu::CpuStateError),
    Kernel(crate::loader::ncsd::session::kernel::save_state::KernelStateError),
    GpuPhysicalMemory(String),
}

#[cfg(test)]
impl std::fmt::Display for SystemSaveStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ActiveProcessUnavailable => {
                formatter.write_str("there is no active ARM11 process to snapshot")
            }
            Self::AllocationFailed => {
                formatter.write_str("could not allocate System save-state metadata")
            }
            Self::Section(error) => write!(formatter, "save-state section table failed: {error}"),
            Self::SharedMemory(error) => {
                write!(formatter, "shared-memory snapshot failed: {error}")
            }
            Self::Cpu(error) => write!(formatter, "ARM11 CPU snapshot failed: {error}"),
            Self::Kernel(error) => write!(formatter, "ARM11 kernel snapshot failed: {error}"),
            Self::GpuPhysicalMemory(error) => {
                write!(formatter, "GPU physical-memory snapshot failed: {error}")
            }
        }
    }
}

#[cfg(test)]
impl std::error::Error for SystemSaveStateError {}

#[cfg(test)]
impl From<SaveStateError> for SystemSaveStateError {
    fn from(error: SaveStateError) -> Self {
        Self::Section(error)
    }
}

#[cfg(test)]
impl From<SharedMemoryStateError> for SystemSaveStateError {
    fn from(error: SharedMemoryStateError) -> Self {
        Self::SharedMemory(error)
    }
}

#[cfg(test)]
impl From<crate::cpu::CpuStateError> for SystemSaveStateError {
    fn from(error: crate::cpu::CpuStateError) -> Self {
        Self::Cpu(error)
    }
}

#[cfg(test)]
impl From<crate::loader::ncsd::session::kernel::save_state::KernelStateError>
    for SystemSaveStateError
{
    fn from(error: crate::loader::ncsd::session::kernel::save_state::KernelStateError) -> Self {
        Self::Kernel(error)
    }
}

/// Minimal deterministic state for the local NDM service.
///
/// Network daemons are modeled as offline; the service still tracks exclusive
/// state, per-daemon suspension nesting, and configuration values.
#[derive(Debug)]
struct NdmService {
    daemon_mask: u32,
    default_daemon_mask: u32,
    daemon_status: [u32; 4],
    daemon_suspend_count: [u32; 4],
    exclusive_state: u32,
    scan_interval: u32,
    retry_interval: u32,
    daemon_lock_enabled: bool,
}

impl Default for NdmService {
    fn default() -> Self {
        Self {
            daemon_mask: 0x09,
            default_daemon_mask: 0x09,
            // NDM daemon status: Busy=0, Idle=1, Suspending=2, Suspended=3.
            daemon_status: [1; 4],
            daemon_suspend_count: [0; 4],
            exclusive_state: 0,
            scan_interval: 30,
            retry_interval: 10,
            daemon_lock_enabled: false,
        }
    }
}

/// NDM::ResumeDaemons reports InvalidState when a daemon was not suspended.
const RESULT_NDM_INVALID_STATE: u32 = 0xC8A0_680D;
/// IR::SendIrNop reports InvalidState while no infrared peripheral is connected.
const RESULT_IR_INVALID_STATE: u32 = 0xC8A1_0C0D;
/// IR::ReleaseReceivedData reports NoData when the receive queue is empty.
const RESULT_IR_NO_DATA: u32 = 0xC881_0FEF;

/// The emulated console. Front-ends create one of these, load a game and then
/// drive it one frame at a time.
#[derive(Debug, Default)]
pub struct System {
    cpu: Arm11Core,
    /// Host-fed controller and touch state, published to the guest through
    /// `hid:USER` once the guest has requested its IPC handles.
    input: InputState,
    hid: Option<HidService>,
    apt: Option<AptService>,
    romfs: Option<crate::fs::RomFsRegion>,
    /// Host directory serving save data, extdata and the SD card (set by the frontend).
    storage: Option<crate::storage::Storage>,
    fs_state: FsState,
    ndm: NdmService,
    /// Services and commands the guest asked for that are not implemented.
    unhandled: std::collections::BTreeSet<String>,
    /// Answer unimplemented commands with success (see `unimplemented_command`).
    lenient_unimplemented: bool,
    /// srv: notification semaphore, subscriptions and pending notification IDs.
    srv_notifications: SrvNotifications,
    /// GPU I/O registers written through GSP WriteHWRegs*, keyed by the byte
    /// offset from 0x1EB00000 (physical 0x10400000 block).
    gsp_hw_regs: std::collections::BTreeMap<u32, u32>,
    /// Last capture metadata returned by GSP ImportDisplayCaptureInfo (top, bottom).
    gsp_display_capture_info: [GspDisplayCaptureInfo; 2],
    /// Panels whose imported metadata must be applied at the next VBlank.
    gsp_force_buffer_swap: [bool; 2],
    /// GSP SetLcdForceBlack state applied at the shared LCD output boundary.
    gsp_lcd_force_black: bool,
    /// Two-stage sparse VRAM backup for gsp::Gpu Save/RestoreVramSysArea.
    gsp_vram_sys_area_backup: GspVramSysAreaBackup,
    /// GSP performance log: guest-visible delta/sum time for its seven IRQ IDs.
    gsp_performance: GspPerformanceRecorder,
    /// Framebuffer metadata replaced by SaveVramSysArea and restored later.
    gsp_vram_saved_display_capture_info: Option<[GspDisplayCaptureInfo; 2]>,
    /// `y2r:u` YUV->RGB converter state.
    y2r: crate::services::y2r::Y2r,
    /// `ldr:ro` loaded-module state.
    ldr: crate::services::ldr::LdrState,
    /// `nfc:u` (communication mode, device state); no tag is ever present.
    nfc: (u32, u32),
    /// `soc:U` initialized flag (no network is ever reachable).
    soc_initialized: bool,
    /// `boss:U` opt-out flag.
    boss_optout: u8,
    /// `ir:rst` shared-memory block (C-stick/ZL/ZR pad ring, always idle).
    ir_rst_memory: Option<u32>,
    /// Pad ring published through the `ir:rst` block once the guest initializes it.
    ir_rst: Option<IrRstState>,
    ir_user_backing: Option<crate::loader::ncsd::process::SharedMemoryBacking>,
    /// `cam:u` camera-less capture state.
    cam: crate::services::cam::Cam,
    /// Events handed out by offline stub services, keyed by service/purpose.
    stub_events: std::collections::BTreeMap<&'static str, u32>,
    /// State of the deterministic `ps:ps` random generator.
    ps_random_state: u64,
    /// Configuration savegame served by cfg:u/cfg:s/cfg:i. It survives game
    /// loads, like the console's system save data.
    config_savegame: crate::services::cfg::ConfigSavegame,
    /// Memory-block handle of the shared font once APT GetSharedFont mapped it.
    shared_font_handle: Option<u32>,
    /// Explicit shared-font file chosen by the frontend (overrides the search).
    shared_font_path: Option<std::path::PathBuf>,
    /// Kernel shared page (0x1FF81000) refreshed every frame.
    shared_page: Option<crate::loader::ncsd::process::SharedMemoryBacking>,
    /// Wall-clock time (ms since 1900-01-01) when the game was loaded.
    shared_page_base_ms: u64,
    /// Number of shared-page date/time refreshes (selects the slot).
    shared_page_updates: u64,
    /// 3D slider position reported on the shared page (0.0 - 1.0).
    slider_3d: f32,
    /// Deterministic MCU RTC state for the guest notification LED.
    mcu_rtc: crate::services::mcu::McuRtc,
    /// Battery/adapter state published through the shared page and PTM.
    battery_state: crate::services::mcu::BatteryState,
    /// Host-configured headphone insertion simulation exposed by `dsp::DSP`.
    simulate_headphones_plugged: bool,
    dsp: DspService,
    csnd: CsndService,
    csnd_audio: CsndAudio,
    /// Fast direct memory instead of the precise D-cache/write-buffer model.
    /// Off by default (see `docs/PERFORMANCE_LOW_END_PLAN.md`).
    fast_memory: bool,
    image: Option<ImageFormat>,
    /// Validated title-level identity for the active executable, when available.
    game_identity: Option<GameIdentity>,
    /// Local cheat definitions keyed by validated Title ID. Definitions for one
    /// title are never executed while a different or unidentified title is active.
    cheats: std::collections::BTreeMap<GameIdentity, Vec<crate::cheats::Cheat>>,
    ncsd_session: Option<Arm11ProcessSession>,
    gsp_service: GspServiceRegistry,
    /// Device-wide GX busy flags; completion interrupts release asynchronous kinds.
    gsp_busy_state: GspBusyState,
    pending_gsp_acquires: Vec<PendingGspAcquire>,
    /// DSP ReadPipe calls waiting until the complete requested payload is available.
    pending_dsp_pipe_reads: Vec<PendingDspPipeRead>,
    /// GSP Save/RestoreVramSysArea calls waiting for the next LCD VBlank.
    pending_gsp_vram_sys_area: Vec<PendingGspVramSysAreaRequest>,
    /// Guest GetServiceHandle calls suspended until their named service is registered
    /// or a previously-full service port releases a session slot.
    pending_service_lookups: Vec<PendingServiceLookup>,
    /// `gsp::Gpu` sessions that called AcquireRight before registering a client
    /// (libctru does so); the right is granted when the client is registered.
    gsp_early_acquires: Vec<u32>,
    /// Shared MPCore SCU state visible to the running ARM11 process.
    mpcore_scu: MpcoreScu,
    gpu: Pica200,
    /// When set, submitted command lists are rendered, not only parsed.
    pica_render_settings: Option<PicaRenderSettings>,
    /// Persistent state for the legacy geometry-only reference renderer.
    pica_render_session: Option<PicaRenderSession>,
    /// Persistent state for the PICA fixed-function fragment renderer.
    pica_fragment_render_settings: Option<PicaRenderSettings>,
    pica_fragment_render_session: Option<PicaFragmentRenderSession>,
    /// Optional host vertex executor injected by a frontend; the core stays API-neutral.
    pica_vertex_shader_executor: Option<Box<dyn PicaVertexShaderExecutor>>,
    last_pica_render_report: Option<PicaRenderReport>,
    physical_memory: GpuPhysicalMemory,
    gpu_address_space: GpuDmaAddressSpace,
    lcd: LcdController,
    display: DualScreenDisplay,
    /// Native Azahar runtime used by desktop and Android game sessions.
    azahar: Option<AzaharRuntime>,
    /// Interleaved stereo samples collected from the native Azahar callback.
    azahar_audio_samples: Vec<i16>,
    /// Last user-facing message emitted by the native core.
    azahar_message: Option<String>,
    azahar_shutdown_requested: bool,
}

/// Nominal 60 Hz development-frame duration in nanoseconds.
pub const NOMINAL_FRAME_DURATION_NS: u64 = 16_666_667;

/// Deterministic instruction cap used by System::run_frame.
pub const DEFAULT_FRAME_INSTRUCTION_BUDGET: usize = 100_000;

/// Maximum guest PICA200 command-list size accepted by one submission.
pub const MAX_PICA_COMMAND_WORDS: usize = 0x1_0000;

/// Result returned by GSP when another client currently owns rendering rights.
/// FS result codes below come from public tables, not hardware: unverified.
const RESULT_FS_NOT_FOUND: u32 = 0xC880_4478;
const FS_RESULT_ALREADY_EXISTS: u32 = 0xC820_44BE;
const FS_RESULT_INVALID_PATH: u32 = 0xC8E0_4702;
const FS_RESULT_NOT_EMPTY: u32 = 0xC820_44B1;
const FS_RESULT_WRITE_FAILED: u32 = 0xC860_478A;
/// FS result when save data has not been formatted yet (public error table:
/// description 340, summary InvalidState, level Status).
const FS_RESULT_NOT_FORMATTED: u32 = 0xC8A0_4554;

fn fs_storage_result(error: &crate::storage::StorageError) -> u32 {
    use crate::storage::StorageError;
    match error {
        StorageError::NotFound => RESULT_FS_NOT_FOUND,
        StorageError::AlreadyExists => FS_RESULT_ALREADY_EXISTS,
        StorageError::InvalidPath => FS_RESULT_INVALID_PATH,
        StorageError::NotEmpty => FS_RESULT_NOT_EMPTY,
        StorageError::Io(_) => FS_RESULT_WRITE_FAILED,
    }
}

/// srv result when a service name has an invalid length (public error table).
const RESULT_SRV_INVALID_STRING_LENGTH: u32 = 0xD8E0_6405;
/// srv result when a service name's byte length does not match its contents.
const RESULT_SRV_STRING_SIZE_MISMATCH: u32 = 0xD8E0_6407;
/// srv result when the process ACL does not grant the requested service.
const RESULT_SRV_SERVICE_ACCESS_DENIED: u32 = 0xD8E0_6406;
/// Result for a command a stub service does not implement (public tables; unverified).
const RESULT_INVALID_COMMAND: u32 = 0xD900_182F;
/// Pending notification IDs a process may hold before publishing fails.
const SRV_MAX_PENDING_NOTIFICATIONS: usize = 16;

/// srv: notification state of the single emulated application process
/// (EnableNotification / Subscribe / PublishToSubscriber / ReceiveNotification).
#[derive(Clone, Debug, Default)]
struct SrvNotifications {
    semaphore: Option<u32>,
    subscribed: std::collections::BTreeSet<u32>,
    pending: std::collections::VecDeque<u32>,
}

/// Result when a non-blocking `srv:GetServiceHandle` names a service that is
/// not registered yet (public srv error tables; not hardware-verified).
/// APT: the shared font is not available (no user-supplied font file).
const RESULT_APT_SHARED_FONT_MISSING: u32 = 0xD880_CFF8;
/// APT: applet id not registered.
const RESULT_APT_APPLET_NOT_FOUND: u32 = 0xC880_CFFA;
/// Generic "invalid size" result (permanent, wrong argument, size).
const RESULT_INVALID_SIZE: u32 = 0xE0E0_1BEC;
const RESULT_SRV_SERVICE_NOT_REGISTERED: u32 = 0xD040_6401;
/// Minimal HLE services: name and the command policy used by each endpoint.
///
/// Besides the modelled stubs, this lists the system services that retail
/// titles open during start-up (cross-checked against the service modules a
/// mature HLE emulator registers). Opening them must succeed: an unknown name
/// would otherwise park the requesting thread forever in GetServiceHandle.
const STUB_SERVICES: [(&str, StubKind); 40] = [
    ("gsp::Lcd", StubKind::Unsupported),
    ("ndm:u", StubKind::Ndm),
    ("ptm:sysm", StubKind::PtmSysm),
    ("ac:u", StubKind::Ac),
    ("frd:u", StubKind::Frd),
    ("am:u", StubKind::Am),
    ("ac:i", StubKind::Ac),
    ("frd:a", StubKind::Frd),
    ("am:net", StubKind::Am),
    ("am:app", StubKind::Am),
    ("ir:rst", StubKind::IrRst),
    ("ir:u", StubKind::Unsupported),
    ("ir:USER", StubKind::IrUser),
    ("y2r:u", StubKind::Y2r),
    ("ldr:ro", StubKind::Ldr),
    ("cecd:u", StubKind::Cecd),
    ("boss:U", StubKind::Boss),
    ("boss:P", StubKind::Boss),
    ("act:u", StubKind::Act),
    ("mic:u", StubKind::Mic),
    ("news:u", StubKind::News),
    ("nim:aoc", StubKind::Unsupported),
    ("nim:u", StubKind::Nim),
    ("cam:u", StubKind::Cam),
    ("nfc:u", StubKind::Nfc),
    ("soc:U", StubKind::Soc),
    ("ssl:C", StubKind::Unsupported),
    ("http:C", StubKind::Unsupported),
    ("nwm::UDS", StubKind::Unsupported),
    ("dlp:SRVR", StubKind::Unsupported),
    ("dlp:CLNT", StubKind::Unsupported),
    ("dlp:FKCL", StubKind::Unsupported),
    ("qtm:u", StubKind::Unsupported),
    ("ps:ps", StubKind::Ps),
    ("ptm:play", StubKind::Unsupported),
    ("ptm:gets", StubKind::Unsupported),
    ("ptm:sets", StubKind::Unsupported),
    ("mvd:STD", StubKind::Unsupported),
    ("pxi:dev", StubKind::Unsupported),
    ("err:f", StubKind::ErrF),
];

#[derive(Clone, Copy, Debug)]
enum StubKind {
    /// A service endpoint exists, but no command on it is implemented.
    Unsupported,
    /// `ndm:u`: local daemon/exclusive-state bookkeeping; networking stays offline.
    Ndm,
    /// `ptm:sysm`: read-only system status queries with deterministic device defaults.
    PtmSysm,
    /// `ac:u`: client version and "not connected" Wi-Fi status.
    Ac,
    /// `frd:u`: not logged in, offline.
    Frd,
    /// `y2r:u`: YUV->RGB conversion for video playback.
    Y2r,
    /// `ldr:ro`: CRO module loader.
    Ldr,
    /// `nfc:u`: an NFC reader that never sees a tag.
    Nfc,
    /// `cam:u`: cameras that capture a black frame.
    Cam,
    /// `soc:U`: BSD sockets with no reachable network.
    Soc,
    /// `boss:U` / `boss:P`: SpotPass with no tasks and no content.
    Boss,
    /// `ir:rst`: ZL/ZR/C-stick input of the New 3DS, always at rest.
    IrRst,
    /// `act:u`: account service without a signed-in Nintendo Network ID.
    Act,
    /// `news:u`: notifications are accepted and discarded.
    News,
    /// `ir:USER`: infrared link with no peripheral ever connecting.
    IrUser,
    /// `nim:u`: network installation manager with nothing to update or download.
    Nim,
    /// `cecd:u`: StreetPass box; no messages, change event never fires.
    Cecd,
    /// `mic:u`: sampling accepted; the shared buffer stays silent.
    Mic,
    /// `ps:ps`: random bytes and device identifiers.
    Ps,
    /// `err:f`: fatal error reports are recorded in the unhandled log.
    ErrF,
    /// `am:u`: the session opens (libctru `amInit`), but no title-management
    /// command is modelled; real requests are recorded as unimplemented.
    Am,
}

const RESULT_GSP_RENDERING_RIGHT_BUSY: u32 = 0xC840_2BF0;

/// Normal words (result included) in a lenient reply to an unimplemented command.
const LENIENT_REPLY_WORDS: u32 = 8;

/// Result returned by ac GetConnectResult while Aceris stays offline
/// (summary "not supported", module AC; the exact code a console returns
/// without a network is not verified).
const RESULT_AC_NOT_CONNECTED: u32 = 0xE0A0_9D2E;
/// Result returned by GX commands that require rendering rights.
const RESULT_GSP_NO_RIGHT: u32 = 0xD820_2A06;
/// GSP Save/RestoreVramSysArea permission error (GX NoPermission).
const RESULT_GSP_NO_SAVE_VRAM_SYS_AREA_PERMISSION: u32 = 0xD820_2A06;

/// Maximum number of 32-bit words in the ARM11 TLS IPC command buffer.
const ARM11_IPC_BUFFER_WORDS: usize = 0x40;
/// Offset of the IPC command buffer within each ARM11 TLS page.
const ARM11_TLS_IPC_BUFFER_OFFSET: u32 = 0x80;

/// Result of processing one GSP GX shared-memory queue snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GspGxCommandQueueReport {
    /// Number of entries consumed from the ring, including a failing entry.
    pub commands_consumed: u8,
    /// Number of ProcessCommandList entries submitted to the PICA200 parser.
    pub command_lists_submitted: u8,
    /// Number of MemoryFill buffer operations completed.
    pub memory_fills_completed: u8,
    /// Number of RequestDMA commands completed by the synchronous software backend.
    pub dma_requests_completed: u8,
    /// Whether a guest RequestDMA requested source writeback before DMA reads.
    pub flush_source_requested: bool,
    /// Number of DisplayTransfer commands completed by the synchronous software backend.
    pub display_transfers_completed: u8,
    /// Number of TextureCopy commands completed by the synchronous backend.
    pub texture_copies_completed: u8,
    /// Non-empty FlushCacheRegions spans validated and processed in order.
    pub cache_regions_validated: u8,
    /// Number of entries still pending after this dispatch.
    pub pending_commands: u8,
    /// Requests observed but not independently emulated by this GSP layer.
    pub cache_flush_requested: bool,
    pub gas_blend_update_requested: bool,
    pub busy_check_requested: bool,
    /// Number of commands rejected by the GX relative busy flags.
    pub busy_commands_rejected: u8,
    pub halted: bool,
    pub status: u8,
    pub last_result: u32,
    pub error: Option<GspGxCommandQueueError>,
}

/// Result of enqueueing one GSP interrupt into a client's relay queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspInterruptRelayReport {
    pub client_id: u8,
    pub interrupt: GspInterruptId,
    pub push_result: GspInterruptQueuePushResult,
    /// The service layer must signal the client's registered event when true.
    pub event_signal_required: bool,
    pub pending_interrupts: u8,
    pub missed_pdc0: u32,
    pub missed_pdc1: u32,
    pub error_code: u8,
}

fn message_words(message: IpcMessage<'_>) -> Vec<u32> {
    let word_count = message.header().expected_word_count();
    let mut words = Vec::with_capacity(word_count);
    words.push(message.header().raw());
    words.extend_from_slice(message.normal_parameters());
    words.extend_from_slice(message.translation_words());
    words
}

fn gsp_service_result_code(error: GspServiceError) -> u32 {
    match error {
        GspServiceError::NoFreeClientSlots => RESULT_OUT_OF_MEMORY,
        GspServiceError::MisalignedSharedMemoryBase { .. }
        | GspServiceError::SharedMemoryUnavailable { .. }
        | GspServiceError::AddressOverflow { .. } => RESULT_INVALID_ADDRESS,
        GspServiceError::InvalidEventHandle { .. }
        | GspServiceError::InvalidClientId { .. }
        | GspServiceError::ClientNotRegistered { .. }
        | GspServiceError::ClientAlreadyRegistered { .. }
        | GspServiceError::RenderingRightRequired { .. }
        | GspServiceError::RenderingRightNotOwned { .. }
        | GspServiceError::DuplicateClientSession { .. }
        | GspServiceError::ClientSessionUnavailable { .. }
        | GspServiceError::ProcessSessionUnavailable
        | GspServiceError::InvalidRelayQueue { .. }
        | GspServiceError::EventSignalFailed { .. } => RESULT_INVALID_HANDLE,
    }
}

/// HLE `ir:rst` state: the pad ring, its shared block and update event.
#[derive(Debug)]
struct IrRstState {
    memory: crate::ir_rst::IrRstMemory,
    backing: crate::loader::ncsd::process::SharedMemoryBacking,
    event: u32,
    running: bool,
}

/// HLE `hid:USER` state: the published shared memory and its events.
#[derive(Debug)]
struct HidService {
    memory: HidSharedMemory,
    backing: crate::loader::ncsd::process::SharedMemoryBacking,
    memory_handle: u32,
    events: [u32; HID_EVENT_COUNT],
}

/// HLE `apt:U` state: lock mutex and the two applet events.
#[derive(Debug)]
struct AptService {
    lock_handle: u32,
    notification_event: u32,
    resume_event: u32,
    initialized: bool,
    enabled: bool,
    /// Parameter delivered by the HOME-menu side (first: a Wakeup signal).
    pending_parameter: Option<AptParameter>,
    cpu_time_limit: u32,
    /// Argument stored by SendDeliverArg: (parameter bytes, HMAC bytes).
    deliver_arg: Option<(Vec<u8>, Vec<u8>)>,
    /// Screen-capture buffer info stored by SendCaptureBufferInfo.
    capture_buffer: Vec<u8>,
}

/// One APT parameter transfer as seen by `ReceiveParameter`/`GlanceParameter`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AptParameter {
    sender_app_id: u32,
    command: u32,
    data: Vec<u8>,
}

/// Open archives, files and directories of the HLE `fs:USER` service.
#[derive(Debug, Default)]
struct FsState {
    archives: std::collections::HashMap<u64, crate::storage::ArchiveKind>,
    next_archive: u64,
    files: std::collections::HashMap<u32, (std::fs::File, crate::storage::ArchiveKind)>,
    directories: std::collections::HashMap<u32, (Vec<crate::storage::DirEntry>, usize)>,
    /// Value stored by SetPriority and returned by GetPriority.
    priority: u32,
}

/// HLE `dsp::DSP` state: component/semaphore/interrupt handshake plus the
/// [`crate::dsp::Dsp`] engine (pipes, DSP RAM, voices) created on first use.
#[derive(Debug, Default)]
struct DspService {
    component_loaded: bool,
    semaphore_event: Option<u32>,
    semaphore_mask: u32,
    /// Registered (interrupt, channel, event handle) triples.
    interrupt_events: Vec<(u32, u32, u32)>,
    engine: Option<crate::dsp::Dsp>,
}

/// Session state of the `csnd:SND` HLE service: the shared command block and
/// the offsets the client registered. Channels live in [`CsndAudio`] because
/// they keep playing after Shutdown, as on hardware.
#[derive(Debug, Default)]
struct CsndService {
    memory_handle: Option<u32>,
    mutex_handle: Option<u32>,
    backing: Option<crate::loader::ncsd::process::SharedMemoryBacking>,
    layout: crate::csnd::CsndClientLayout,
    capture_units_in_use: [bool; crate::csnd::CAPTURE_UNIT_COUNT],
}

/// CSND sound unit and its output queue (interleaved stereo at the DSP rate).
#[derive(Debug, Default)]
struct CsndAudio {
    unit: crate::csnd::SoundUnit,
    /// Virtual time not yet converted into whole output samples.
    pending_ns: u64,
    /// CSND samples waiting to be mixed into the next DSP output frame.
    output: std::collections::VecDeque<i16>,
    /// Frames already mixed (DSP + CSND) and ready for the host audio sink.
    mixed_output: std::collections::VecDeque<i16>,
    /// DSP sample frames produced since the last CSND audio callback.
    dsp_samples_since_csnd_frame: usize,
    /// Number of CSND callback frames seen without an intervening DSP frame.
    csnd_frames_without_dsp: u32,
    /// Partial CSND audio callback accumulated toward one 160-sample frame.
    csnd_callback_pending_frames: usize,
}

/// Longest mixed host-output backlog kept when the frontend stops draining.
const AUDIO_MAX_QUEUED_SAMPLES: usize = 32_768;
/// Azahar holds at most four 160-sample CSND frames while the DSP may still mix them.
const CSND_MAX_PENDING_SAMPLES: usize = 4 * crate::dsp::SAMPLES_PER_FRAME * 2;

/// Rounds the guest-requested CSND shared-memory size to a page boundary.
/// Returns None rather than overflowing when the guest supplies an invalid size.
fn csnd_shared_memory_size(requested: u32) -> Option<u32> {
    requested
        .max(0x1000)
        .checked_add(0x0FFF)
        .map(|size| size & !0x0FFF)
}

/// `APT` signal value asking the application to start running (libctru `APTCMD_WAKEUP`).
const APT_COMMAND_WAKEUP: u32 = 1;
/// App ID of the HOME menu, the sender of the first Wakeup.
const APT_APP_ID_HOME_MENU: u32 = 0x101;
/// APT applet id of the running application.
const APT_APP_ID_APPLICATION: u32 = 0x300;
/// Signal a library applet sends back when it was cancelled.
const APT_COMMAND_WAKEUP_BY_CANCEL: u32 = 12;

/// Converts Aceris' hardware-order input snapshot into the Libretro input model.
fn azahar_input_from_snapshot(snapshot: InputSnapshot) -> AzaharInputState {
    let mut output = AzaharInputState::default();
    const BUTTONS: [(u32, u8); 14] = [
        (pad::B, 0),
        (pad::Y, 1),
        (pad::SELECT, 2),
        (pad::START, 3),
        (pad::UP, 4),
        (pad::DOWN, 5),
        (pad::LEFT, 6),
        (pad::RIGHT, 7),
        (pad::A, 8),
        (pad::X, 9),
        (pad::L, 10),
        (pad::R, 11),
        (pad::ZL, 12),
        (pad::ZR, 13),
    ];
    for (mask, id) in BUTTONS {
        output.set_button(id, snapshot.held & mask != 0);
    }

    let axis = |value: i16| -> i16 { (i32::from(value) * i32::from(i16::MAX) / 156) as i16 };
    output.set_analog(0, axis(snapshot.circle_pad.0), -axis(snapshot.circle_pad.1));
    output.set_analog(1, axis(snapshot.c_stick.0), -axis(snapshot.c_stick.1));

    if let Some((x, y)) = snapshot.touch {
        let normalize = |value: u16, extent: u16| -> i16 {
            ((i64::from(value) * 65_535 / i64::from(extent - 1) - 32_768).clamp(-32_768, 32_767))
                as i16
        };
        output.set_pointer(
            normalize(x, crate::input::TOUCH_WIDTH),
            normalize(y, crate::input::TOUCH_HEIGHT),
            true,
        );
    } else {
        output.set_pointer(0, 0, false);
    }
    output
}

/// Converts Azahar's XRGB8888 composite (B,G,R,X on little-endian hosts) into
/// Aceris' independent top-left, top-right and bottom RGBA surfaces.
fn copy_azahar_frame(frame: &AzaharVideoFrame, display: &mut DualScreenDisplay) -> Result<()> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| Error::Backend("Azahar video width overflowed".to_owned()))?;
    let required = frame
        .pitch
        .checked_mul(height)
        .ok_or_else(|| Error::Backend("Azahar video buffer size overflowed".to_owned()))?;
    if width == 0 || height == 0 || frame.pitch < row_bytes || frame.pixels.len() < required {
        return Err(Error::Backend(
            "Azahar returned an invalid video frame".to_owned(),
        ));
    }

    const TOP_WIDTH: usize = crate::video::TOP_SCREEN_WIDTH;
    const TOP_HEIGHT: usize = crate::video::TOP_SCREEN_HEIGHT;
    const BOTTOM_WIDTH: usize = crate::video::BOTTOM_SCREEN_WIDTH;
    const BOTTOM_HEIGHT: usize = crate::video::BOTTOM_SCREEN_HEIGHT;

    let mut top = vec![0u8; TOP_WIDTH * TOP_HEIGHT * 4];
    let mut bottom = vec![0u8; BOTTOM_WIDTH * BOTTOM_HEIGHT * 4];
    for pixel in top.chunks_exact_mut(4).chain(bottom.chunks_exact_mut(4)) {
        pixel[3] = 255;
    }

    // The default Azahar Libretro layout is vertical: the upper LCD fills the
    // first half, while the narrower lower LCD is centered in the second half.
    if height >= TOP_HEIGHT * 2 && width >= TOP_WIDTH {
        let top_source_height = height / 2;
        let bottom_source_height = height - top_source_height;
        let bottom_source_width = width * 4 / 5;
        let bottom_source_x = (width - bottom_source_width) / 2;
        for y in 0..TOP_HEIGHT {
            let source_y = y * top_source_height / TOP_HEIGHT;
            for x in 0..TOP_WIDTH {
                let source_x = x * width / TOP_WIDTH;
                let source = source_y * frame.pitch + source_x * 4;
                let destination = (y * TOP_WIDTH + x) * 4;
                top[destination..destination + 4].copy_from_slice(&[
                    frame.pixels[source + 2],
                    frame.pixels[source + 1],
                    frame.pixels[source],
                    255,
                ]);
            }
        }
        for y in 0..BOTTOM_HEIGHT {
            let source_y = top_source_height + y * bottom_source_height / BOTTOM_HEIGHT;
            for x in 0..BOTTOM_WIDTH {
                let source_x = bottom_source_x + x * bottom_source_width / BOTTOM_WIDTH;
                let source = source_y * frame.pitch + source_x * 4;
                let destination = (y * BOTTOM_WIDTH + x) * 4;
                bottom[destination..destination + 4].copy_from_slice(&[
                    frame.pixels[source + 2],
                    frame.pixels[source + 1],
                    frame.pixels[source],
                    255,
                ]);
            }
        }
    } else if width >= TOP_WIDTH && height >= TOP_HEIGHT {
        // A single-screen core layout is displayed on the top LCD rather than
        // stretching it across both panels.
        for y in 0..TOP_HEIGHT {
            let source_y = y * height / TOP_HEIGHT;
            for x in 0..TOP_WIDTH {
                let source_x = x * width / TOP_WIDTH;
                let source = source_y * frame.pitch + source_x * 4;
                let destination = (y * TOP_WIDTH + x) * 4;
                top[destination..destination + 4].copy_from_slice(&[
                    frame.pixels[source + 2],
                    frame.pixels[source + 1],
                    frame.pixels[source],
                    255,
                ]);
            }
        }
    }

    display
        .surface_mut(ScreenTarget::TopLeft)
        .copy_from_rgba8(&top)
        .map_err(|error| Error::Backend(error.to_string()))?;
    display
        .surface_mut(ScreenTarget::TopRight)
        .copy_from_rgba8(&top)
        .map_err(|error| Error::Backend(error.to_string()))?;
    display
        .surface_mut(ScreenTarget::Bottom)
        .copy_from_rgba8(&bottom)
        .map_err(|error| Error::Backend(error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod azahar_adapter_tests {
    use super::*;

    #[test]
    fn native_vertical_frame_is_split_into_the_three_aceris_lcd_surfaces() {
        let width = 400usize;
        let height = 480usize;
        let mut pixels = vec![0u8; width * height * 4];

        for pixel in pixels[..width * 240 * 4].chunks_exact_mut(4) {
            pixel.copy_from_slice(&[10, 20, 30, 0]);
        }
        for y in 240..height {
            for x in 40..360 {
                let offset = (y * width + x) * 4;
                pixels[offset..offset + 4].copy_from_slice(&[1, 2, 3, 0]);
            }
        }

        let frame = AzaharVideoFrame {
            width: width as u32,
            height: height as u32,
            pitch: width * 4,
            pixels,
        };
        let mut display = DualScreenDisplay::new().unwrap();
        copy_azahar_frame(&frame, &mut display).unwrap();

        assert_eq!(&display.top_left().pixels()[..4], &[30, 20, 10, 255]);
        assert_eq!(&display.top_right().pixels()[..4], &[30, 20, 10, 255]);
        assert_eq!(&display.bottom().pixels()[..4], &[3, 2, 1, 255]);
    }

    #[test]
    fn native_video_rejects_a_truncated_or_invalid_frame() {
        let frame = AzaharVideoFrame {
            width: 400,
            height: 480,
            pitch: 1599,
            pixels: vec![0; 400 * 480 * 4],
        };
        let mut display = DualScreenDisplay::new().unwrap();
        assert!(copy_azahar_frame(&frame, &mut display).is_err());
    }
}

/// Result of one completed development frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemFrameReport {
    pub frame_number: u64,
    pub instructions_executed: u64,
    pub cpu_stop_reason: Arm11RunStopReason,
    pub gpu_command_lists_submitted: u64,
    pub lcd_screens_scanned_out: u8,
    pub elapsed_virtual_time_ns: u64,
    /// Number of client relay-queue deliveries across this frame's PDC0/PDC1 events.
    pub gsp_interrupt_deliveries: u8,
}

impl System {
    /// Host-fed controller and touch state.
    pub fn input(&self) -> &InputState {
        &self.input
    }

    /// Mutable access for frontends that translate their own events.
    pub fn input_mut(&mut self) -> &mut InputState {
        &mut self.input
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Loads a game through the native Azahar core while preserving Aceris'
    /// public System, input, display, storage and audio interfaces.
    pub fn load_azahar_game(
        &mut self,
        library_path: impl AsRef<Path>,
        game_path: impl AsRef<Path>,
        system_directory: impl AsRef<Path>,
        save_directory: impl AsRef<Path>,
    ) -> Result<AzaharAvInfo> {
        self.load_azahar_game_with_options(
            library_path,
            game_path,
            system_directory,
            save_directory,
            None,
        )
    }

    /// Loads per-title settings before Azahar initializes and loads the game.
    pub fn load_azahar_game_with_options(
        &mut self,
        library_path: impl AsRef<Path>,
        game_path: impl AsRef<Path>,
        system_directory: impl AsRef<Path>,
        save_directory: impl AsRef<Path>,
        options: Option<&AzaharCoreOptionsStore>,
    ) -> Result<AzaharAvInfo> {
        self.azahar.take();
        self.gsp_display_capture_info = [GspDisplayCaptureInfo::default(); 2];
        self.gsp_force_buffer_swap = [false; 2];
        self.gsp_lcd_force_black = false;
        let preferences = options.map_or_else(Vec::new, AzaharCoreOptionsStore::entries);
        let mut runtime = AzaharRuntime::load_with_option_preferences(
            library_path,
            system_directory,
            save_directory,
            &preferences,
        )
        .map_err(|error| Error::Backend(error.to_string()))?;
        let av_info = runtime
            .load_game(game_path)
            .map_err(|error| Error::Backend(error.to_string()))?;
        self.azahar_audio_samples.clear();
        self.azahar_message = None;
        self.azahar_shutdown_requested = false;
        self.azahar = Some(runtime);
        Ok(av_info)
    }

    /// Loads a game with the Azahar library found in the packaged app or the
    /// standard desktop build locations.
    pub fn load_azahar_game_default(
        &mut self,
        game_path: impl AsRef<Path>,
        system_directory: impl AsRef<Path>,
        save_directory: impl AsRef<Path>,
    ) -> Result<AzaharAvInfo> {
        self.load_azahar_game_default_with_options(
            game_path,
            system_directory,
            save_directory,
            None,
        )
    }

    /// Loads per-title settings before the default native core initializes the game.
    pub fn load_azahar_game_default_with_options(
        &mut self,
        game_path: impl AsRef<Path>,
        system_directory: impl AsRef<Path>,
        save_directory: impl AsRef<Path>,
        options: Option<&AzaharCoreOptionsStore>,
    ) -> Result<AzaharAvInfo> {
        let library_path = AzaharRuntime::default_library_path()
            .map_err(|error| Error::Backend(error.to_string()))?;
        self.load_azahar_game_with_options(
            library_path,
            game_path,
            system_directory,
            save_directory,
            options,
        )
    }

    pub fn azahar_is_active(&self) -> bool {
        self.azahar.is_some()
    }

    /// Returns the settings registered by the active native Azahar core.
    ///
    /// The returned values include each setting's current value and its valid
    /// choices. None means no native game session is currently active.
    pub fn azahar_core_options(&self) -> Option<Vec<(String, String, Vec<String>)>> {
        self.azahar.as_ref().map(AzaharRuntime::core_options)
    }

    /// Updates one setting advertised by the active native Azahar core.
    ///
    /// The native backend validates the value against the choices advertised
    /// by the core and applies it on the next emulation frame.
    pub fn set_azahar_core_option(&self, key: &str, value: &str) -> Result<()> {
        let runtime = self
            .azahar
            .as_ref()
            .ok_or_else(|| Error::Backend("native Azahar core is not active".to_owned()))?;
        runtime
            .set_option(key, value)
            .map_err(|error| Error::Backend(error.to_string()))
    }

    pub fn take_azahar_message(&mut self) -> Option<String> {
        self.azahar_message.take()
    }

    pub fn azahar_message(&self) -> Option<&str> {
        self.azahar_message.as_deref()
    }

    pub const fn azahar_shutdown_requested(&self) -> bool {
        self.azahar_shutdown_requested
    }

    /// Collects every shared-memory root reachable from the active process and
    /// HLE services. The catalog deduplicates views/clones by their shared ID.
    #[cfg(test)]
    pub(crate) fn collect_shared_backing_catalog(
        &self,
    ) -> std::result::Result<SharedMemoryBackingCatalog, SharedMemoryStateError> {
        let mut catalog = SharedMemoryBackingCatalog::new();
        if let Some(session) = &self.ncsd_session {
            session.collect_shared_backings(&mut catalog)?;
        }
        if let Some(hid) = &self.hid {
            catalog.register(&hid.backing)?;
        }
        if let Some(backing) = &self.csnd.backing {
            catalog.register(backing)?;
        }
        Ok(catalog)
    }

    /// Builds the currently supported ARM11/process-memory portion of an ACRPAYLD payload.
    ///
    /// The insertion order is intentional: shared roots and physical memory are
    /// emitted before process mappings and kernel handles that refer to them.
    /// This is not yet a complete 3DS machine snapshot: PICA200 registers,
    /// GSP/LCD queues, DSP/CSND state, filesystem state and host-output
    /// reconstruction still require their own sections and a coordinated
    /// safe-point protocol.
    #[cfg(test)]
    pub(crate) fn encode_arm11_session_sections(
        &self,
    ) -> std::result::Result<SaveStatePayload, SystemSaveStateError> {
        let session = self
            .ncsd_session
            .as_ref()
            .ok_or(SystemSaveStateError::ActiveProcessUnavailable)?;
        let catalog = self.collect_shared_backing_catalog()?;

        let mut metadata = Vec::new();
        metadata
            .try_reserve_exact(28)
            .map_err(|_| SystemSaveStateError::AllocationFailed)?;
        metadata.extend_from_slice(b"ACSYSINF");
        metadata.extend_from_slice(&1u16.to_le_bytes());
        metadata.extend_from_slice(&0u16.to_le_bytes());
        metadata.extend_from_slice(&self.display.frame_number().to_le_bytes());
        metadata.extend_from_slice(&session.virtual_time_ns().to_le_bytes());

        let mut payload = SaveStatePayload::new();
        payload.insert(SaveStateSection::new(
            section_id::SYSTEM_METADATA,
            1,
            metadata,
        )?)?;
        payload.insert(catalog.encode_section()?)?;
        payload.insert(
            self.physical_memory
                .encode_save_state_section()
                .map_err(|error| SystemSaveStateError::GpuPhysicalMemory(error.to_string()))?,
        )?;
        payload.insert(session.encode_process_memory_section(&catalog)?)?;
        payload.insert(session.encode_cpu_thread_section()?)?;
        payload.insert(session.encode_kernel_section(&catalog)?)?;
        payload.insert(session.encode_runtime_state_section()?)?;
        Ok(payload)
    }

    /// Identifies a game image at `path` and records its validated container format.
    ///
    /// This does not prepare a CPU process. To prepare an
    /// encrypted NCSD cartridge for CPU execution, use
    /// [load_ncsd_file_with_keys] with caller-supplied NCCH keys.
    pub fn load(&mut self, path: &Path) -> Result<ImageFormat> {
        self.azahar.take();
        self.azahar_audio_samples.clear();
        self.azahar_message = None;
        self.azahar_shutdown_requested = false;
        let format = loader::identify_file(path)?;
        self.reset_gpu_linear_memory();
        self.image = Some(format);
        self.game_identity = None;
        self.ncsd_session = None;
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.ir_rst_memory = None;
        self.ir_rst = None;
        self.ir_user_backing = None;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        self.cpu = Arm11Core::new();
        Ok(format)
    }

    /// Loads a 3DSX homebrew executable into the shared ARM11 process runtime.
    ///
    /// The 3DSX parser chooses the conservative built-in memory profile,
    /// applies relocations, and prepares all segments before the current
    /// process is replaced. A malformed image therefore leaves the old
    /// session intact.
    pub fn load_3dsx_reader<R: Read + Seek>(&mut self, mut reader: R) -> Result<ImageFormat> {
        let image = ThreeDsxImage::parse_reader(&mut reader)?;
        let request = image.conventional_process_request()?;
        let prepared = image.load_and_prepare_process(&mut reader, request)?;
        let mut session = Arm11ProcessSession::from_3dsx_prepared(prepared).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not map 3DSX image into ARM11 memory: {error}"),
            ))
        })?;

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::ThreeDsx);
        self.game_identity = None;
        self.shared_page = Some(map_kernel_shared_pages(&mut session)?);
        self.shared_page_base_ms = host_milliseconds_since_1900();
        self.shared_page_updates = 0;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        Ok(ImageFormat::ThreeDsx)
    }

    /// Opens and prepares a 3DSX homebrew executable.
    pub fn load_3dsx_file(&mut self, path: &Path) -> Result<ImageFormat> {
        self.load_3dsx_reader(File::open(path)?)
    }

    /// Loads an executable from a reopenable source with caller-owned key material.
    ///
    /// NCSD/CCI and CIA images use the same ticket/NCCH key stores as the path
    /// loader. Every reader is independently opened by the source, allowing
    /// filesystem, document-provider and future cached sources to share this
    /// execution path without converting their identity to a local path.
    pub fn load_executable_source_with_crypto_config<S>(
        &mut self,
        source: &S,
        crypto: &UserCryptoConfig,
    ) -> Result<ImageFormat>
    where
        S: loader::source::GameImageSource + ?Sized,
    {
        match loader::identify_source(source)? {
            ImageFormat::Ncsd => {
                // Acquire both readers before replacing the current process.
                let boot_reader = source.open_reader()?;
                let romfs_reader = source.open_reader()?;
                let format = self.load_ncsd_with_key_store(boot_reader, crypto.ncch_keys())?;
                self.attach_ncsd_romfs_with_key_store(romfs_reader, crypto.ncch_keys())?;
                Ok(format)
            }
            ImageFormat::Cia => self.load_cia_with_key_stores(
                source.open_reader()?,
                crypto.ticket_keys(),
                crypto.ncch_keys(),
            ),
            ImageFormat::ThreeDsx => self.load_3dsx_reader(source.open_reader()?),
            _ => Err(Error::Unimplemented(
                "execution loading is not implemented for this image format",
            )),
        }
    }

    /// Loads an executable with caller-owned NCCH, ticket and SEEDDB material.
    ///
    /// This local-filesystem compatibility entry point delegates to the
    /// reopenable-source loader. Keys are read-only inputs and are not persisted.
    pub fn load_executable_file_with_crypto_config(
        &mut self,
        path: &Path,
        crypto: &UserCryptoConfig,
    ) -> Result<ImageFormat> {
        let source = loader::source::PathImageSource::new(path);
        self.load_executable_source_with_crypto_config(&source, crypto)
    }

    /// Loads an executable using empty caller-owned key stores.
    ///
    /// NoCrypto NCSD/CIA content and standard 3DSX homebrew continue to work.
    /// Encrypted content reports which user-provided key material is missing.
    pub fn load_executable_file(&mut self, path: &Path) -> Result<ImageFormat> {
        self.load_executable_file_with_crypto_config(path, &UserCryptoConfig::default())
    }

    /// Identifies and loads an executable through a reopenable source.
    ///
    /// This keyless path supports clear NCSD/CCI and CIA images plus standard
    /// 3DSX homebrew. Encrypted NCCH/CIA content must use the key-store APIs.
    pub fn load_executable_source<S>(&mut self, source: &S) -> Result<ImageFormat>
    where
        S: loader::source::GameImageSource + ?Sized,
    {
        match loader::identify_source(source)? {
            ImageFormat::Ncsd => self.load_ncsd_no_crypto_source(source),
            ImageFormat::Cia => self.load_cia_no_crypto_source(source),
            ImageFormat::ThreeDsx => self.load_3dsx_reader(source.open_reader()?),
            _ => Err(Error::Unimplemented(
                "execution loading is not implemented for this image format",
            )),
        }
    }

    /// Loads a clear CIA from a local filesystem path.
    ///
    /// This compatibility entry point delegates to the reopenable-source loader.
    pub fn load_cia_no_crypto_file(&mut self, path: &Path) -> Result<ImageFormat> {
        let source = loader::source::PathImageSource::new(path);
        self.load_cia_no_crypto_source(&source)
    }

    /// Loads the boot NCCH from a CIA when both the outer content and NCCH are clear.
    ///
    /// The selected TMD content hash, NCCH extended-header hash, ExeFS
    /// superblock and .code digest are verified before replacing the active
    /// process. Ticket/TMD signatures and encrypted CIA/NCCH content are not
    /// supported by this bootstrap path; no title is persistently installed.
    ///
    /// Each pass opens an independent reader. This lets non-filesystem sources
    /// provide seekable content while the RomFS remains available after launch.
    pub fn load_cia_no_crypto_source<S>(&mut self, source: &S) -> Result<ImageFormat>
    where
        S: loader::source::GameImageSource + ?Sized,
    {
        let mut archive = CiaArchiveReader::open(source.open_reader()?).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not open CIA archive: {error}"),
            ))
        })?;
        let title_id = archive.title_metadata().title_id;
        let game_identity = GameIdentity::from_title_id(title_id);
        let boot_content_index = archive.title_metadata().boot_content_index;

        // Match the current decrypted-image-only launch policy: fail clearly
        // before trying to parse the outer AES-CBC ciphertext as an NCCH.
        let boot_content = archive
            .content_location(boot_content_index)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;
        if boot_content.content_type & CONTENT_TYPE_ENCRYPTED != 0 {
            return Err(Error::Unimplemented(
                "Este jogo está criptografado. O Aceris aceita apenas cópias descriptografadas de .3DS, .CCI e .CIA.",
            ));
        }

        let ncch = archive
            .open_verified_ncch_content_reader(boot_content_index)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not verify CIA boot content: {error}"),
                ))
            })?
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;

        if ncch.header().program_id != title_id {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CIA TMD title ID {title_id:#018x} does not match NCCH program ID {:#018x}",
                    ncch.header().program_id
                ),
            )));
        }
        if !ncch.header().declares_no_crypto() {
            return Err(Error::Unimplemented(
                "Este jogo está criptografado. O Aceris aceita apenas cópias descriptografadas de .3DS, .CCI e .CIA.",
            ));
        }

        // Absolute file offset and size of the (cleartext) RomFS region.
        let romfs_bytes = ncch.header().romfs.map(|region| {
            (
                ncch.location().offset_bytes + region.offset_bytes,
                region.size_bytes,
            )
        });
        let address_space = ncch
            .load_arm11_address_space([0; AES_BLOCK_SIZE], [0; AES_BLOCK_SIZE])
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not prepare ARM11 process from CIA: {error}"),
                ))
            })?;
        let mut session = Arm11ProcessSession::from_address_space(address_space);

        // Prepare the optional RomFS before replacing the active process. The
        // owned reader can outlive the source and is bounded to this CIA range.
        let romfs = if let Some((offset, size)) = romfs_bytes {
            let reader = source.open_reader()?;
            match ncch::romfs::RomFsRangeReader::new(reader, offset, size) {
                Ok(region) => Some(level3_romfs_region(region, size)),
                Err(_) => None,
            }
        } else {
            None
        };

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Cia);
        self.shared_page = Some(map_kernel_shared_pages(&mut session)?);
        self.shared_page_base_ms = host_milliseconds_since_1900();
        self.shared_page_updates = 0;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        self.romfs = romfs;
        self.game_identity = game_identity;
        Ok(ImageFormat::Cia)
    }

    /// Loads a CIA whose outer content is clear but whose NCCH regions may be encrypted.
    ///
    /// The CIA content is verified against its TMD before the NCCH is opened.
    /// The caller supplies the NCCH menu-info and content keys; no ticket
    /// common key or title-key decryption is needed when the TMD marks the
    /// content as clear. Encrypted outer CIA content must use
    /// `load_cia_with_keys` instead.
    ///
    /// The active process is replaced only after all content and executable
    /// checks succeed.
    pub fn load_cia_with_ncch_keys<R: Read + Seek>(
        &mut self,
        reader: R,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        let mut archive = CiaArchiveReader::open(reader).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not open CIA archive: {error}"),
            ))
        })?;
        let title_id = archive.title_metadata().title_id;
        let game_identity = GameIdentity::from_title_id(title_id);
        let boot_content_index = archive.title_metadata().boot_content_index;
        let location = archive
            .content_location(boot_content_index)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;

        if location.content_type & CONTENT_TYPE_ENCRYPTED != 0 {
            return Err(Error::Unimplemented(
                "CIA boot content uses outer AES-CBC encryption; use load_cia_with_keys with caller-supplied ticket keys",
            ));
        }

        let ncch = archive
            .open_verified_ncch_content_reader(boot_content_index)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not verify CIA boot content: {error}"),
                ))
            })?
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;

        if ncch.header().program_id != title_id {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CIA TMD title ID {title_id:#018x} does not match NCCH program ID {:#018x}",
                    ncch.header().program_id
                ),
            )));
        }

        let address_space = ncch
            .load_arm11_address_space(menu_info_key, content_key)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not prepare ARM11 process from CIA NCCH: {error}"),
                ))
            })?;
        let mut session = Arm11ProcessSession::from_address_space(address_space);

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Cia);
        self.shared_page = Some(map_kernel_shared_pages(&mut session)?);
        self.shared_page_base_ms = host_milliseconds_since_1900();
        self.shared_page_updates = 0;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        self.game_identity = game_identity;
        Ok(ImageFormat::Cia)
    }

    /// Opens and launches a clear-content CIA using caller-supplied NCCH keys.
    pub fn load_cia_file_with_ncch_keys(
        &mut self,
        path: &Path,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        if loader::identify_file(path)? != ImageFormat::Cia {
            return Err(Error::UnsupportedFormat);
        }

        self.load_cia_with_ncch_keys(File::open(path)?, menu_info_key, content_key)
    }

    /// Loads the boot NCCH from an encrypted CIA using caller-supplied keys.
    ///
    /// The ticket title key is decrypted through `key_store`, then the CIA
    /// AES-CBC content hash is verified before the NCCH is opened. The shared
    /// NCCH preparation path validates the executable and uses the supplied
    /// menu-info/content keys for encrypted NCCH regions. Ticket/TMD signatures
    /// are not verified; Aceris never discovers or persists key material.
    ///
    /// The active process is replaced only after all content and executable
    /// checks succeed.
    pub fn load_cia_with_keys<R: Read + Seek>(
        &mut self,
        reader: R,
        key_store: &TicketCommonKeyStore,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        let mut archive = CiaArchiveReader::open(reader).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not open CIA archive: {error}"),
            ))
        })?;
        let title_id = archive.title_metadata().title_id;
        let game_identity = GameIdentity::from_title_id(title_id);
        let boot_content_index = archive.title_metadata().boot_content_index;

        let ticket = archive.ticket().ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "encrypted CIA launch requires a ticket",
            ))
        })?;
        let title_key = key_store
            .decrypt_ticket_title_key(ticket)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("could not resolve caller-supplied CIA ticket keys: {error}"),
                ))
            })?;

        let ncch = archive
            .open_verified_decrypted_ncch_content_reader(boot_content_index, &title_key)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not decrypt and verify CIA boot content: {error}"),
                ))
            })?
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;

        if ncch.header().program_id != title_id {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CIA TMD title ID {title_id:#018x} does not match NCCH program ID {:#018x}",
                    ncch.header().program_id
                ),
            )));
        }

        let address_space = ncch
            .load_arm11_address_space(menu_info_key, content_key)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not prepare ARM11 process from encrypted CIA: {error}"),
                ))
            })?;
        let mut session = Arm11ProcessSession::from_address_space(address_space);

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Cia);
        self.shared_page = Some(map_kernel_shared_pages(&mut session)?);
        self.shared_page_base_ms = host_milliseconds_since_1900();
        self.shared_page_updates = 0;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        self.game_identity = game_identity;
        Ok(ImageFormat::Cia)
    }

    /// Opens and launches an encrypted CIA from a file with caller-supplied keys.
    pub fn load_cia_file_with_keys(
        &mut self,
        path: &Path,
        key_store: &TicketCommonKeyStore,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        if loader::identify_file(path)? != ImageFormat::Cia {
            return Err(Error::UnsupportedFormat);
        }

        self.load_cia_with_keys(File::open(path)?, key_store, menu_info_key, content_key)
    }

    /// Loads CIA boot content with separate caller-owned ticket and NCCH key stores.
    ///
    /// If the TMD marks the outer CIA content encrypted, the ticket key store
    /// supplies the common-key material for AES-CBC and the TMD hash is checked.
    /// NCCH AES-CTR keys are then derived from the NCCH key store, including
    /// a title seed when the header requires Seed Crypto.
    /// Ticket, TMD and NCCH RSA signatures are not verified by this method.
    pub fn load_cia_with_key_stores<R: Read + Seek + 'static>(
        &mut self,
        reader: R,
        ticket_key_store: &TicketCommonKeyStore,
        ncch_key_store: &ncch::key_store::NcchKeyStore,
    ) -> Result<ImageFormat> {
        let mut archive = CiaArchiveReader::open(reader).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not open CIA archive: {error}"),
            ))
        })?;
        let title_id = archive.title_metadata().title_id;
        let game_identity = GameIdentity::from_title_id(title_id);
        let boot_content_index = archive.title_metadata().boot_content_index;
        let location = archive
            .content_location(boot_content_index)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CIA boot content is not selected by its content-index bitmap",
                ))
            })?;

        let (address_space, ncch_header, title_key, content_key) = if location.content_type
            & CONTENT_TYPE_ENCRYPTED
            != 0
        {
            let ticket = archive.ticket().ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "encrypted CIA launch requires a ticket",
                ))
            })?;
            let title_key = ticket_key_store
                .decrypt_ticket_title_key(ticket)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("could not resolve caller-supplied CIA ticket keys: {error}"),
                    ))
                })?;
            let title_key_bytes = *title_key.as_bytes();
            let ncch = archive
                .open_verified_decrypted_ncch_content_reader(boot_content_index, &title_key)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not decrypt and verify CIA boot content: {error}"),
                    ))
                })?
                .ok_or_else(|| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CIA boot content is not selected by its content-index bitmap",
                    ))
                })?;
            if ncch.header().program_id != title_id {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "CIA TMD title ID {title_id:#018x} does not match NCCH program ID {:#018x}",
                        ncch.header().program_id
                    ),
                )));
            }
            let header = ncch.header().clone();
            let keys = if header.declares_no_crypto() {
                ncch::crypto::NcchKeys {
                    menu_info: [0; AES_BLOCK_SIZE],
                    content: [0; AES_BLOCK_SIZE],
                }
            } else {
                ncch_key_store.derive_keys(&header).map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("could not derive NCCH keys for CIA boot content: {error}"),
                    ))
                })?
            };
            let address_space = ncch
                .load_arm11_address_space(keys.menu_info, keys.content)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not prepare ARM11 process from encrypted CIA: {error}"),
                    ))
                })?;
            (address_space, header, Some(title_key_bytes), keys.content)
        } else {
            let ncch = archive
                .open_verified_ncch_content_reader(boot_content_index)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not verify CIA boot content: {error}"),
                    ))
                })?
                .ok_or_else(|| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CIA boot content is not selected by its content-index bitmap",
                    ))
                })?;
            if ncch.header().program_id != title_id {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "CIA TMD title ID {title_id:#018x} does not match NCCH program ID {:#018x}",
                        ncch.header().program_id
                    ),
                )));
            }
            let header = ncch.header().clone();
            let keys = if header.declares_no_crypto() {
                ncch::crypto::NcchKeys {
                    menu_info: [0; AES_BLOCK_SIZE],
                    content: [0; AES_BLOCK_SIZE],
                }
            } else {
                ncch_key_store.derive_keys(&header).map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("could not derive NCCH keys for CIA boot content: {error}"),
                    ))
                })?
            };
            let address_space = ncch
                .load_arm11_address_space(keys.menu_info, keys.content)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not prepare ARM11 process from CIA NCCH: {error}"),
                    ))
                })?;
            (address_space, header, None, keys.content)
        };

        let mut session = Arm11ProcessSession::from_address_space(address_space);
        map_kernel_shared_pages(&mut session)?;
        let archive_source = archive.into_reader();
        let romfs = prepare_cia_romfs_region(
            archive_source,
            location,
            &ncch_header,
            title_key,
            content_key,
        )?;

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Cia);
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.romfs = romfs;
        self.fs_state = FsState::default();
        self.unhandled.clear();
        self.hid = None;
        self.apt = None;
        self.dsp = DspService::default();
        self.csnd = CsndService::default();
        self.csnd_audio = CsndAudio::default();
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.gsp_early_acquires.clear();
        self.game_identity = game_identity;
        Ok(ImageFormat::Cia)
    }

    /// Opens and launches a CIA using caller-owned ticket and NCCH key stores.
    pub fn load_cia_file_with_key_stores(
        &mut self,
        path: &Path,
        ticket_key_store: &TicketCommonKeyStore,
        ncch_key_store: &ncch::key_store::NcchKeyStore,
    ) -> Result<ImageFormat> {
        if loader::identify_file(path)? != ImageFormat::Cia {
            return Err(Error::UnsupportedFormat);
        }

        self.load_cia_with_key_stores(File::open(path)?, ticket_key_store, ncch_key_store)
    }
    /// Inspects and returns the validated public header of an NCSD cartridge.
    ///
    /// This accepts cartridge files commonly named `.3ds` and `.cci`; the
    /// NCSD magic and partition ranges are validated from file contents, not
    /// inferred from the extension. Inspection does not verify signatures,
    /// decrypt partitions, or prepare an executable process.
    pub fn inspect_ncsd_file(path: &Path) -> Result<NcsdHeader> {
        let image = NcsdImageReader::open(File::open(path)?).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not inspect NCSD cartridge: {error}"),
            ))
        })?;

        Ok(image.header().clone())
    }

    /// Opens an NCSD cartridge image and initializes its ARM11 process session.
    ///
    /// This is the execution-loading path for NCSD cartridge images, including
    /// files conventionally named `.3ds` and `.cci`. The format is validated
    /// from its NCSD header rather than trusting the filename extension.
    ///
    /// The caller supplies menu-info and content keys. For NoCrypto NCCH
    /// partitions these values are unused; encrypted partitions require the
    /// correct keys. Aceris does not discover, embed, or persist them.
    pub fn load_ncsd_with_keys<R: Read + Seek>(
        &mut self,
        mut reader: R,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        let game_identity = inspect_ncsd_game_identity(&mut reader)?;
        let mut session =
            Arm11ProcessSession::load_primary_ncsd(reader, menu_info_key, content_key).map_err(
                |error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not prepare the primary NCSD program: {error}"),
                    ))
                },
            )?;

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Ncsd);
        self.shared_page = Some(map_kernel_shared_pages(&mut session)?);
        self.shared_page_base_ms = host_milliseconds_since_1900();
        self.shared_page_updates = 0;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.romfs = None;
        self.fs_state = FsState::default();
        self.unhandled.clear();
        self.hid = None;
        self.apt = None;
        self.dsp = DspService::default();
        self.csnd = CsndService::default();
        self.csnd_audio = CsndAudio::default();
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.srv_notifications = SrvNotifications::default();
        self.gsp_hw_regs.clear();
        self.y2r = Default::default();
        self.ldr = Default::default();
        self.nfc = (0, 0);
        self.soc_initialized = false;
        self.boss_optout = 0;
        self.cam = Default::default();
        self.stub_events.clear();
        self.shared_font_handle = None;
        self.gsp_early_acquires.clear();
        self.game_identity = game_identity;
        Ok(ImageFormat::Ncsd)
    }

    /// Loads an NCSD cartridge using caller-owned KeyX values and optional SEEDDB.
    ///
    /// The key store is used only in memory. No key or seed is discovered,
    /// downloaded, embedded or persisted by this method.
    pub fn load_ncsd_with_key_store<R: Read + Seek>(
        &mut self,
        mut reader: R,
        key_store: &ncch::key_store::NcchKeyStore,
    ) -> Result<ImageFormat> {
        let game_identity = inspect_ncsd_game_identity(&mut reader)?;
        let image = NcsdImageReader::open(reader).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not open the NCSD image: {error}"),
            ))
        })?;
        let address_space = image
            .load_primary_arm11_address_space_with_key_store(key_store)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not prepare the primary NCSD program: {error}"),
                ))
            })?;
        let mut session = Arm11ProcessSession::from_address_space(address_space);

        self.reset_gpu_linear_memory();
        session.attach_gpu_services(self.physical_memory.clone(), self.gpu_address_space.clone());
        session.attach_mpcore_scu(self.mpcore_scu.clone());
        self.cpu = session.core().clone();
        self.image = Some(ImageFormat::Ncsd);
        map_kernel_shared_pages(&mut session)?;
        self.ncsd_session = Some(session);
        self.apply_memory_mode()?;
        self.romfs = None;
        self.fs_state = FsState::default();
        self.unhandled.clear();
        self.hid = None;
        self.apt = None;
        self.dsp = DspService::default();
        self.csnd = CsndService::default();
        self.csnd_audio = CsndAudio::default();
        self.gsp_service = GspServiceRegistry::new();
        self.gsp_busy_state = GspBusyState::default();
        self.pending_gsp_acquires.clear();
        self.pending_dsp_pipe_reads.clear();
        self.pending_service_lookups.clear();
        self.gsp_early_acquires.clear();
        self.game_identity = game_identity;
        Ok(ImageFormat::Ncsd)
    }

    /// Opens an .3ds or .cci file using a caller-owned NCCH key store.
    ///
    /// The primary executable and, when present, the RomFS are both decrypted
    /// with the same validated key/seed lookup. A title without RomFS is valid.
    pub fn load_ncsd_file_with_key_store(
        &mut self,
        path: &Path,
        key_store: &ncch::key_store::NcchKeyStore,
    ) -> Result<ImageFormat> {
        if loader::identify_file(path)? != ImageFormat::Ncsd {
            return Err(Error::UnsupportedFormat);
        }

        let format = self.load_ncsd_with_key_store(File::open(path)?, key_store)?;
        self.attach_ncsd_romfs_with_key_store(File::open(path)?, key_store)?;
        Ok(format)
    }
    /// Opens an `.3ds` or `.cci` file and prepares its primary ARM11 program.
    ///
    /// The extension is descriptive only: identify_file checks the NCSD magic
    /// and validates the declared partition ranges before loading.
    pub fn load_ncsd_file_with_keys(
        &mut self,
        path: &Path,
        menu_info_key: [u8; AES_BLOCK_SIZE],
        content_key: [u8; AES_BLOCK_SIZE],
    ) -> Result<ImageFormat> {
        if loader::identify_file(path)? != ImageFormat::Ncsd {
            return Err(Error::UnsupportedFormat);
        }

        let format = self.load_ncsd_with_keys(File::open(path)?, menu_info_key, content_key)?;
        // The RomFS is optional and must be cleartext; a cartridge without one
        // (or with encrypted content) still boots, and the guest sees no RomFS.
        let _ = self.attach_ncsd_romfs(File::open(path)?);
        Ok(format)
    }

    /// Serves the primary NCSD partition's RomFS region to the guest through `fs:USER`.
    ///
    /// Returns whether a RomFS region was found. Encrypted RomFS content is not
    /// decrypted, so retail images need a decrypted dump.
    pub fn attach_ncsd_romfs<R: Read + Seek + 'static>(&mut self, reader: R) -> Result<bool> {
        let invalid =
            |message: String| Error::Io(io::Error::new(io::ErrorKind::InvalidData, message));
        let ncch = crate::loader::ncsd::NcsdImageReader::open(reader)
            .and_then(|image| image.open_primary_ncch())
            .map_err(|error| invalid(format!("could not open the primary NCCH: {error}")))?;
        match ncch.into_romfs_region_reader()? {
            Some((region, size)) => {
                self.romfs = Some(level3_romfs_region(region, size));
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Serves NCSD RomFS after applying the same caller-owned NCCH key material.
    ///
    /// Clear NoCrypto content is passed through; encrypted RomFS is exposed
    /// through a bounded AES-CTR reader before IVFC/Level-3 parsing.
    pub fn attach_ncsd_romfs_with_key_store<R: Read + Seek + 'static>(
        &mut self,
        reader: R,
        key_store: &ncch::key_store::NcchKeyStore,
    ) -> Result<bool> {
        let invalid =
            |message: String| Error::Io(io::Error::new(io::ErrorKind::InvalidData, message));
        let ncch = NcsdImageReader::open(reader)
            .and_then(|image| image.open_primary_ncch())
            .map_err(|error| invalid(format!("could not open the primary NCCH: {error}")))?;
        if ncch.header().declares_no_crypto() {
            return match ncch.into_romfs_region_reader()? {
                Some((region, size)) => {
                    self.romfs = Some(level3_romfs_region(region, size));
                    Ok(true)
                }
                None => Ok(false),
            };
        }

        let keys = key_store.derive_keys(ncch.header()).map_err(|error| {
            invalid(format!("could not derive NCCH keys for the RomFS: {error}"))
        })?;
        match ncch
            .into_decrypted_romfs_region_reader(keys.content)
            .map_err(|error| invalid(format!("could not decrypt NCCH RomFS: {error}")))?
        {
            Some((region, size)) => {
                self.romfs = Some(level3_romfs_region(region, size));
                Ok(true)
            }
            None => Ok(false),
        }
    }
    /// Chooses the host directory that backs save data, extdata and the SD card.
    ///
    /// Without it those archives fail to open, as on a console without them.
    pub fn set_storage_root(&mut self, root: impl Into<std::path::PathBuf>) {
        self.storage = Some(crate::storage::Storage::new(root));
    }

    /// Mounts a separate host directory as the guest-visible SDMC archive.
    ///
    /// Call this after `set_storage_root`. Returns false when no primary
    /// storage root has been configured; save data remains on the primary root.
    pub fn set_sdmc_root(&mut self, root: impl Into<std::path::PathBuf>) -> bool {
        let Some(storage) = self.storage.as_mut() else {
            return false;
        };
        storage.set_sdmc_root(root);
        true
    }

    /// Serves an already-prepared RomFS region to the guest through `fs:USER`.
    pub fn attach_romfs(&mut self, region: crate::fs::RomFsRegion) {
        self.romfs = Some(region);
    }

    /// Loads a NoCrypto NCSD cartridge from one seekable reader.
    ///
    /// NCSD and primary NCCH headers are structurally validated on this same
    /// reader before the reader is rewound and passed to the ARM11 loader.
    /// Encrypted cartridges are rejected without changing the current system;
    /// use [load_ncsd_with_keys] with caller-supplied keys for those images.
    pub fn load_ncsd_no_crypto_reader<R: Read + Seek>(
        &mut self,
        mut reader: R,
    ) -> Result<ImageFormat> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        let start = reader.seek(SeekFrom::Start(0))?;
        if start != 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "reader did not seek to the beginning of the NCSD image",
            )));
        }

        let mut ncsd_header_bytes = [0; crate::loader::ncsd::HEADER_SIZE];
        reader.read_exact(&mut ncsd_header_bytes)?;
        let ncsd_header = NcsdHeader::parse(&ncsd_header_bytes, file_len)?;
        let primary_partition =
            *ncsd_header
                .primary_partition()
                .ok_or(Error::InvalidNcsdPartition {
                    index: 0,
                    reason: "primary partition is missing",
                })?;

        let partition_position = reader.seek(SeekFrom::Start(primary_partition.offset_bytes))?;
        if partition_position != primary_partition.offset_bytes {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "reader did not seek to the primary NCSD partition",
            )));
        }

        let mut ncch_header_bytes = [0; ncch::HEADER_SIZE];
        reader.read_exact(&mut ncch_header_bytes)?;
        let ncch_header = ncch::NcchHeader::parse(&ncch_header_bytes, primary_partition.size_bytes)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid primary NCCH header: {error}"),
                ))
            })?;

        if !ncch_header.declares_no_crypto() {
            return Err(Error::Unimplemented(
                "Este jogo está criptografado. O Aceris aceita apenas cópias descriptografadas de .3DS, .CCI e .CIA.",
            ));
        }

        let start = reader.seek(SeekFrom::Start(0))?;
        if start != 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "reader did not rewind before ARM11 loading",
            )));
        }

        self.load_ncsd_with_keys(reader, [0; AES_BLOCK_SIZE], [0; AES_BLOCK_SIZE])
    }

    /// Loads a NoCrypto NCSD image from a reopenable source.
    ///
    /// One reader prepares the ARM11 process and another remains available for
    /// the optional RomFS. Both readers are acquired before the active process
    /// is replaced, and the RomFS reader owns its backing resources.
    pub fn load_ncsd_no_crypto_source<S>(&mut self, source: &S) -> Result<ImageFormat>
    where
        S: loader::source::GameImageSource + ?Sized,
    {
        let boot_reader = source.open_reader()?;
        let romfs_reader = source.open_reader()?;
        let format = self.load_ncsd_no_crypto_reader(boot_reader)?;
        // A missing or unsupported RomFS must not prevent an otherwise valid
        // cartridge from booting, matching the existing keyed NCSD file path.
        let _ = self.attach_ncsd_romfs(romfs_reader);
        Ok(format)
    }

    /// Opens a NoCrypto `.3ds` or `.cci` cartridge without asking for AES keys.
    ///
    /// This local-filesystem adapter delegates to the reopenable-source path.
    pub fn load_ncsd_no_crypto_file(&mut self, path: &Path) -> Result<ImageFormat> {
        let source = loader::source::PathImageSource::new(path);
        self.load_ncsd_no_crypto_source(&source)
    }

    pub fn image(&self) -> Option<ImageFormat> {
        self.image
    }

    /// Returns the validated title identity for the active executable, if known.
    ///
    /// Retail NCSD/CCI and CIA titles expose a title ID in their container
    /// metadata. Homebrew without a validated title ID deliberately returns None.
    pub const fn game_identity(&self) -> Option<GameIdentity> {
        self.game_identity
    }

    /// Returns the active ARM11 core, or the empty core before a process loads.
    pub fn cpu(&self) -> &Arm11Core {
        self.ncsd_session
            .as_ref()
            .map_or(&self.cpu, Arm11ProcessSession::core)
    }

    /// Returns the currently loaded NCSD process session, when available.
    pub const fn ncsd_session(&self) -> Option<&Arm11ProcessSession> {
        self.ncsd_session.as_ref()
    }

    /// Returns mutable access to the active NCSD process session.
    pub fn ncsd_session_mut(&mut self) -> Option<&mut Arm11ProcessSession> {
        self.ncsd_session.as_mut()
    }

    /// Replaces the local cheat definitions for the currently loaded title.
    ///
    /// Codes are parsed before the stored set is changed, so a malformed import
    /// leaves the previous configuration intact. A validated Title ID is
    /// required to prevent one game's codes from being applied to another.
    pub fn set_cheats_for_current_game(
        &mut self,
        text: &str,
    ) -> std::result::Result<usize, crate::cheats::ConfigurationError> {
        if self.image.is_none() {
            return Err(crate::cheats::ConfigurationError::NoImageLoaded);
        }
        let identity = self
            .game_identity
            .ok_or(crate::cheats::ConfigurationError::TitleIdentityUnavailable)?;
        let parsed = crate::cheats::parse(text)?;
        let count = parsed.len();
        self.cheats.insert(identity, parsed);
        Ok(count)
    }

    /// Returns the cheat definitions for the active title, or an empty slice.
    pub fn cheats_for_current_game(&self) -> &[crate::cheats::Cheat] {
        self.game_identity
            .and_then(|identity| self.cheats.get(&identity))
            .map_or(&[], Vec::as_slice)
    }

    /// Loads the active title's saved cheat set from a local, versioned store.
    ///
    /// Missing files are treated as an empty configuration. Malformed files
    /// return an error and never replace the in-memory configuration.
    pub fn load_cheats_for_current_game(
        &mut self,
        store: &crate::cheat_store::CheatStore,
    ) -> std::result::Result<usize, crate::cheat_store::CheatStoreError> {
        let identity = self
            .game_identity
            .filter(|_| self.image.is_some())
            .ok_or(crate::cheat_store::CheatStoreError::TitleIdentityUnavailable)?;
        let loaded = store.load(identity)?;
        let count = loaded.len();
        self.cheats.insert(identity, loaded);
        Ok(count)
    }

    /// Saves the active title's in-memory cheat set to its local versioned file.
    pub fn save_cheats_for_current_game(
        &self,
        store: &crate::cheat_store::CheatStore,
    ) -> std::result::Result<(), crate::cheat_store::CheatStoreError> {
        let identity = self
            .game_identity
            .filter(|_| self.image.is_some())
            .ok_or(crate::cheat_store::CheatStoreError::TitleIdentityUnavailable)?;
        store.save(identity, self.cheats_for_current_game())
    }

    /// Deletes the active title's persisted cheat file and clears its in-memory set.
    pub fn delete_cheats_for_current_game(
        &mut self,
        store: &crate::cheat_store::CheatStore,
    ) -> std::result::Result<bool, crate::cheat_store::CheatStoreError> {
        let identity = self
            .game_identity
            .filter(|_| self.image.is_some())
            .ok_or(crate::cheat_store::CheatStoreError::TitleIdentityUnavailable)?;
        self.cheats.remove(&identity);
        store.delete(identity)
    }

    /// Enables or disables one cheat in the active title's local configuration.
    /// Returns false when the title has no identity, no cheat set, or no such index.
    pub fn set_current_game_cheat_enabled(&mut self, index: usize, enabled: bool) -> bool {
        let Some(identity) = self.game_identity else {
            return false;
        };
        let Some(cheat) = self
            .cheats
            .get_mut(&identity)
            .and_then(|entries| entries.get_mut(index))
        else {
            return false;
        };
        cheat.enabled = enabled;
        true
    }

    /// Removes the in-memory cheat set for the active title.
    /// Returns false when the active title has no stored configuration.
    pub fn clear_cheats_for_current_game(&mut self) -> bool {
        self.game_identity
            .and_then(|identity| self.cheats.remove(&identity))
            .is_some()
    }

    /// Returns read-only access to the GSP service registry.
    pub const fn gsp_service_registry(&self) -> &GspServiceRegistry {
        &self.gsp_service
    }

    /// Registers a GSP client using the flags supplied by RegisterInterruptRelayQueue.
    pub fn register_gsp_client_with_flags(
        &mut self,
        client_id: u8,
        shared_memory_base: u32,
        event_handle: u32,
        flags: u32,
    ) -> std::result::Result<(), GspServiceError> {
        let session = self
            .ncsd_session
            .as_mut()
            .ok_or(GspServiceError::ProcessSessionUnavailable)?;
        self.gsp_service.register_client_with_flags(
            session,
            client_id,
            shared_memory_base,
            event_handle,
            flags,
        )
    }

    /// Registers a GSP client with default flags.
    pub fn register_gsp_client(
        &mut self,
        client_id: u8,
        shared_memory_base: u32,
        event_handle: u32,
    ) -> std::result::Result<(), GspServiceError> {
        self.register_gsp_client_with_flags(client_id, shared_memory_base, event_handle, 0)
    }

    /// Registers the process in the first free GSP client slot.
    pub fn register_next_gsp_client(
        &mut self,
        shared_memory_base: u32,
        event_handle: u32,
    ) -> std::result::Result<u8, GspServiceError> {
        self.register_next_gsp_client_with_flags(shared_memory_base, event_handle, 0)
    }

    /// Registers the process in the first free GSP client slot.
    pub fn register_next_gsp_client_with_flags(
        &mut self,
        shared_memory_base: u32,
        event_handle: u32,
        flags: u32,
    ) -> std::result::Result<u8, GspServiceError> {
        let session = self
            .ncsd_session
            .as_mut()
            .ok_or(GspServiceError::ProcessSessionUnavailable)?;
        self.gsp_service.register_next_available_client_with_flags(
            session,
            shared_memory_base,
            event_handle,
            flags,
        )
    }

    /// Removes a GSP client and reports any pending rendering-right handoff.
    pub fn unregister_gsp_client(
        &mut self,
        client_id: u8,
    ) -> std::result::Result<GspClientUnregistration, GspServiceError> {
        let unregistration = self.gsp_service.unregister_client_with_handoff(client_id)?;
        if unregistration.rendering_right_wait_cancelled {
            self.wake_pending_gsp_acquire(client_id, RESULT_INVALID_HANDLE)
                .map_err(|_| GspServiceError::ClientSessionUnavailable { client_id })?;
        }
        if let Some(next_owner) = unregistration
            .rendering_right_handoff
            .and_then(|handoff| handoff.next_owner)
        {
            self.wake_pending_gsp_acquire(next_owner, 0).map_err(|_| {
                GspServiceError::ClientSessionUnavailable {
                    client_id: next_owner,
                }
            })?;
        }
        Ok(unregistration)
    }

    /// Attempts to acquire rendering rights without joining the wait queue.
    pub fn try_acquire_gsp_rendering_right(
        &mut self,
        client_id: u8,
    ) -> std::result::Result<bool, GspServiceError> {
        self.gsp_service.try_acquire_rendering_right(client_id)
    }

    /// Queues an AcquireRight request in FIFO order.
    ///
    /// Guest IPC calls that return Waiting suspend their ARM11 thread and are
    /// resumed by the system dispatcher after a rendering-right handoff.
    pub fn acquire_gsp_rendering_right(
        &mut self,
        client_id: u8,
    ) -> std::result::Result<GspRenderingRightAcquireOutcome, GspServiceError> {
        self.gsp_service.acquire_rendering_right(client_id)
    }

    /// Releases rendering rights and reports the next FIFO owner to wake.
    pub fn release_gsp_rendering_right(
        &mut self,
        client_id: u8,
    ) -> std::result::Result<GspRenderingRightHandoff, GspServiceError> {
        let handoff = self
            .gsp_service
            .release_rendering_right_with_handoff(client_id)?;
        if let Some(next_owner) = handoff.next_owner {
            self.wake_pending_gsp_acquire(next_owner, 0).map_err(|_| {
                GspServiceError::ClientSessionUnavailable {
                    client_id: next_owner,
                }
            })?;
        }
        Ok(handoff)
    }

    /// Routes one GPU interrupt through registered relay queues and event handles.
    pub fn dispatch_gsp_interrupt(
        &mut self,
        interrupt: GspInterruptId,
    ) -> std::result::Result<GspInterruptDispatchReport, GspServiceError> {
        let session = self
            .ncsd_session
            .as_mut()
            .ok_or(GspServiceError::ProcessSessionUnavailable)?;
        let relay_result = self
            .gsp_service
            .deliver_interrupt_to_session(session, interrupt);
        let elapsed_nanos = if interrupt.is_pdc() {
            GSP_PERF_VBLANK_NANOS
        } else {
            // Other GSP IRQs are delivered synchronously but their modeled
            // hardware completion latency is not yet available in Aceris.
            0
        };
        self.gsp_performance
            .record_interrupt(interrupt, elapsed_nanos);

        if let Some(hardware_irq) = gsp_hardware_interrupt_id(interrupt) {
            let _delivery = session.raise_interrupt(hardware_irq);
        }

        relay_result
    }

    /// Executes up to `instruction_budget` instructions in the loaded ARM11 session.
    ///
    /// The report identifies budget exhaustion, unimplemented SVCs, process exit,
    /// and scheduler states without claiming that one instruction budget equals
    /// one video frame.
    pub fn run_instructions(&mut self, instruction_budget: usize) -> Result<Arm11RunReport> {
        // Closing a client or server endpoint can free a session slot. Retry
        // queued SRV lookups before scheduling more guest instructions.
        self.wake_registered_service_lookups()?;
        let mut instructions_executed = 0u64;
        let mut stop_reason = Arm11RunStopReason::InstructionBudgetExhausted;

        loop {
            let already_executed = usize::try_from(instructions_executed).unwrap_or(usize::MAX);
            let remaining = instruction_budget.saturating_sub(already_executed);
            if remaining == 0 {
                break;
            }

            let report = self
                .ncsd_session
                .as_mut()
                .ok_or(Error::Unimplemented(
                    "an ARM11 process session has not been prepared",
                ))?
                .run_instructions(remaining)?;
            self.prune_pending_dsp_pipe_reads();
            instructions_executed =
                instructions_executed.saturating_add(report.instructions_executed);
            stop_reason = report.stop_reason;

            if stop_reason != Arm11RunStopReason::IpcRequest {
                break;
            }

            if self.dispatch_pending_ipc_request()? {
                stop_reason = Arm11RunStopReason::InstructionBudgetExhausted;
                continue;
            }
            stop_reason = Arm11RunStopReason::InstructionBudgetExhausted;
        }

        self.wake_registered_service_lookups()?;
        let session = self.ncsd_session.as_ref().ok_or(Error::Unimplemented(
            "an NCSD ARM11 process session has not been prepared",
        ))?;
        self.cpu = session.core().clone();
        Ok(Arm11RunReport {
            instructions_executed,
            stop_reason,
        })
    }

    /// Dispatches one guest SendSyncRequest against the HLE service registry.
    ///
    /// Requests and replies use the current thread's TLS command buffer. A
    /// service call is handled synchronously before ARM11 execution resumes.
    fn dispatch_pending_ipc_request(&mut self) -> Result<bool> {
        let (request_thread, service_handle, tls_address, request_words, service_kind) = {
            let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "an NCSD ARM11 process session has not been prepared",
            ))?;
            let request_thread = session.current_thread_id().ok_or(Error::Unimplemented(
                "IPC request has no selected ARM11 thread",
            ))?;
            let registers = session.current_registers().ok_or(Error::Unimplemented(
                "IPC request has no running ARM11 thread",
            ))?;
            let tls_address = session.current_tls_address().ok_or(Error::Unimplemented(
                "IPC request thread has no TLS mapping",
            ))?;
            let request_address = tls_address
                .checked_add(ARM11_TLS_IPC_BUFFER_OFFSET)
                .ok_or(Error::InvalidAccess { addr: tls_address })?;
            let header = session.read_memory_u32(request_address)?;
            let expected_words = IpcCommandHeader::decode(header).expected_word_count();
            if expected_words > ARM11_IPC_BUFFER_WORDS {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "ARM11 IPC message declares {expected_words} words; TLS buffer holds {ARM11_IPC_BUFFER_WORDS}"
                    ),
                )));
            }

            let mut request_words = Vec::with_capacity(expected_words);
            for index in 0..expected_words {
                let offset =
                    u32::try_from(index.saturating_mul(4)).map_err(|_| Error::InvalidAccess {
                        addr: request_address,
                    })?;
                let address = request_address
                    .checked_add(offset)
                    .ok_or(Error::InvalidAccess {
                        addr: request_address,
                    })?;
                request_words.push(session.read_memory_u32(address)?);
            }
            session
                .translate_ipc_request_handles(&mut request_words)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid ARM11 IPC handle translation: {error:?}"),
                    ))
                })?;
            let service_handle = registers[0];
            let service_kind = session
                .service_session_kind(service_handle)
                .ok_or(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("SVC SendSyncRequest used non-service handle 0x{service_handle:08X}"),
                )))?;
            if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                eprintln!(
                    "  ipc service={service_kind:?} handle={service_handle:#x} request={request_words:x?}"
                );
            }
            (
                request_thread,
                service_handle,
                tls_address,
                request_words,
                service_kind,
            )
        };

        let message = IpcMessage::decode(&request_words).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid ARM11 IPC request: {error:?}"),
            ))
        })?;
        let pending_before = self.pending_gsp_acquires.len();
        let pending_dsp_before = self.pending_dsp_pipe_reads.len();
        let pending_gsp_vram_before = self.pending_gsp_vram_sys_area.len();
        let pending_service_before = self.pending_service_lookups.len();
        let response_words = match service_kind {
            ServiceSessionKind::ServiceManager { .. } => {
                self.dispatch_service_manager_request(request_thread, service_handle, message)?
            }
            ServiceSessionKind::Hid => self.dispatch_hid_request(message)?,
            ServiceSessionKind::Cfg => self.dispatch_cfg_request(message)?,
            ServiceSessionKind::Apt => self.dispatch_apt_request(message)?,
            ServiceSessionKind::Fs => self.dispatch_fs_request(message)?,
            ServiceSessionKind::Ptm => self.dispatch_ptm_request("ptm:u", false, message),
            ServiceSessionKind::PtmPlay => self.dispatch_ptm_request("ptm:play", false, message),
            ServiceSessionKind::PtmGets => self.dispatch_ptm_request("ptm:gets", true, message),
            ServiceSessionKind::McuHwc => self.dispatch_mcu_hwc_request(message),
            ServiceSessionKind::Dsp => self.dispatch_dsp_request(request_thread, message)?,
            ServiceSessionKind::Csnd => self.dispatch_csnd_request(message)?,
            ServiceSessionKind::FsRomFsFile => self.dispatch_fs_file_request(message)?,
            ServiceSessionKind::FsHostFile => {
                self.dispatch_fs_host_file_request(service_handle, message)?
            }
            ServiceSessionKind::Stub(index) => self.dispatch_stub_request(index, message),
            ServiceSessionKind::FsDirectory => {
                self.dispatch_fs_directory_request(service_handle, message)?
            }
            ServiceSessionKind::GspGpu {
                client_id,
                shared_memory_handle,
                event_handle,
                flags,
            } => self.dispatch_gsp_request(
                request_thread,
                service_handle,
                client_id,
                shared_memory_handle,
                event_handle,
                flags,
                message,
            )?,
        };
        if response_words.len() == 2 && response_words[1] == RESULT_INVALID_ENUM {
            let label = format!("{service_kind:?}");
            let label = label.split(['{', '(']).next().unwrap_or("").trim();
            self.unhandled.insert(format!(
                "{label} command 0x{:08X} answered with an error (unimplemented or bad arguments)",
                request_words[0]
            ));
        }
        if self.pending_gsp_acquires.len() > pending_before
            || self.pending_dsp_pipe_reads.len() > pending_dsp_before
            || self.pending_gsp_vram_sys_area.len() > pending_gsp_vram_before
            || self.pending_service_lookups.len() > pending_service_before
        {
            return Ok(true);
        }

        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            eprintln!(
                "  ipc service={service_kind:?} handle={service_handle:#x} response={response_words:x?}"
            );
        }

        if response_words.len() > ARM11_IPC_BUFFER_WORDS {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "ARM11 IPC response exceeds the TLS command buffer",
            )));
        }
        let request_address = tls_address
            .checked_add(ARM11_TLS_IPC_BUFFER_OFFSET)
            .ok_or(Error::InvalidAccess { addr: tls_address })?;
        let mut response_bytes = Vec::with_capacity(response_words.len() * 4);
        for word in response_words {
            response_bytes.extend_from_slice(&word.to_le_bytes());
        }
        let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
            "ARM11 process session was removed during IPC dispatch",
        ))?;
        session.write_memory_bytes(request_address, &response_bytes)?;
        if !session.set_thread_register(request_thread, 0, 0) {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "ARM11 IPC response thread disappeared during service dispatch",
            )));
        }
        Ok(false)
    }

    /// Completes FIFO GetServiceHandle waiters when a named service port appears
    /// or regains capacity. Replies are written before threads become Ready.
    fn wake_pending_service_lookups(
        &mut self,
        service_name: [u8; 8],
        port_handle: u32,
    ) -> Result<bool> {
        let mut woke_any = false;
        while let Some(index) = self
            .pending_service_lookups
            .iter()
            .position(|pending| pending.service_name == service_name)
        {
            let pending = self.pending_service_lookups[index];
            let manager_registered = self
                .ncsd_session
                .as_ref()
                .and_then(|session| {
                    session.service_manager_client_registered(pending.service_manager_handle)
                })
                .unwrap_or(false);

            let response = if !manager_registered {
                vec![0x0005_0040, RESULT_INVALID_HANDLE]
            } else {
                let created = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session unavailable"))?
                    .create_session_to_port(port_handle);
                match created {
                    Ok(client_session) => vec![0x0005_0042, 0, 0, client_session],
                    Err(KernelHandleError::SessionLimitReached) => {
                        // Preserve FIFO ordering for this service. A later run
                        // retries when a session endpoint is closed.
                        break;
                    }
                    Err(_) => vec![0x0005_0040, RESULT_OUT_OF_MEMORY],
                }
            };

            let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "ARM11 process session unavailable while waking GetServiceHandle",
            ))?;
            session.write_ipc_response_to_thread(pending.thread_id, &response)?;
            session
                .wake_thread_for_ipc(pending.thread_id)
                .map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
            self.pending_service_lookups.remove(index);
            woke_any = true;
        }
        Ok(woke_any)
    }

    /// Re-checks service ports that have pending lookups. This also releases
    /// requests queued behind a full port after either endpoint closes.
    fn wake_registered_service_lookups(&mut self) -> Result<bool> {
        let mut names = Vec::new();
        for pending in &self.pending_service_lookups {
            if !names.contains(&pending.service_name) {
                names.push(pending.service_name);
            }
        }
        let mut woke_any = false;
        for name in names {
            let port = self
                .ncsd_session
                .as_ref()
                .and_then(|session| session.service_port_handle(&name));
            if let Some(port_handle) = port {
                woke_any |= self.wake_pending_service_lookups(name, port_handle)?;
            }
        }
        Ok(woke_any)
    }

    /// Completes every queued IPC request belonging to a GSP rendering-right owner.
    ///
    /// The GSP wait queue is per registered client, while more than one ARM11
    /// thread in that client may be waiting on the same AcquireRight operation.
    fn wake_pending_gsp_acquire(&mut self, client_id: u8, result_code: u32) -> Result<bool> {
        let response = GspIpcResultResponse::for_request(
            GspIpcRequest::AcquireRight {
                flags: 0,
                process_handle: 0,
            },
            result_code,
        )
        .expect("AcquireRight has a simple reply")
        .encode();

        let mut woke_any = false;
        while let Some(index) = self
            .pending_gsp_acquires
            .iter()
            .position(|pending| pending.client_id == client_id)
        {
            let pending = self.pending_gsp_acquires[index];
            let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "ARM11 process session is unavailable while completing GSP AcquireRight",
            ))?;
            session.write_ipc_response_to_thread(pending.thread_id, &response)?;
            session
                .wake_thread_for_ipc(pending.thread_id)
                .map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
            self.pending_gsp_acquires.remove(index);
            woke_any = true;
        }
        Ok(woke_any)
    }

    fn dispatch_service_manager_request(
        &mut self,
        request_thread: ThreadId,
        service_handle: u32,
        message: IpcMessage<'_>,
    ) -> Result<Vec<u32>> {
        const SRV_REGISTER_CLIENT_HEADER: u32 = 0x0001_0002;
        const SRV_REGISTER_SERVICE_HEADER: u32 = 0x0003_0100;
        const SRV_UNREGISTER_SERVICE_HEADER: u32 = 0x0004_00C0;
        const SRV_GET_SERVICE_HANDLE_HEADER: u32 = 0x0005_0100;
        const SRV_IS_SERVICE_REGISTERED_HEADER: u32 = 0x000E_00C0;
        const SRV_ENABLE_NOTIFICATION_HEADER: u32 = 0x0002_0000;
        const SRV_SUBSCRIBE_HEADER: u32 = 0x0009_0040;
        const SRV_UNSUBSCRIBE_HEADER: u32 = 0x000A_0040;
        const SRV_RECEIVE_NOTIFICATION_HEADER: u32 = 0x000B_0000;
        const SRV_PUBLISH_TO_SUBSCRIBER_HEADER: u32 = 0x000C_0080;

        let raw_header = message.header().raw();
        match raw_header {
            SRV_REGISTER_CLIENT_HEADER => {
                let translation = message.translation_words();
                let process_id = self
                    .ncsd_session
                    .as_ref()
                    .map(Arm11ProcessSession::process_id)
                    .unwrap_or(0);
                if translation.len() != 2 || translation[0] != 0x20 || translation[1] != process_id
                {
                    return Ok(vec![0x0001_0040, RESULT_INVALID_ENUM]);
                }
                // The IPC kernel translator supplies this process' PID before
                // the service manager records the client session.
                let result = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                    .register_service_manager_client(service_handle)
                    .map(|()| 0)
                    .unwrap_or(RESULT_INVALID_HANDLE);
                Ok(vec![0x0001_0040, result])
            }
            SRV_REGISTER_SERVICE_HEADER => {
                let registered = self
                    .ncsd_session
                    .as_ref()
                    .and_then(|session| session.service_manager_client_registered(service_handle))
                    .unwrap_or(false);
                if !registered {
                    return Ok(vec![0x0003_0040, RESULT_INVALID_HANDLE]);
                }
                let parameters = message.normal_parameters();
                if parameters.len() != 4 || !message.translation_words().is_empty() {
                    self.unhandled
                        .insert("srv:RegisterService malformed request".to_string());
                    return Ok(vec![0x0003_0040, RESULT_INVALID_ENUM]);
                }
                let mut requested_name = [0u8; 8];
                requested_name[..4].copy_from_slice(&parameters[0].to_le_bytes());
                requested_name[4..].copy_from_slice(&parameters[1].to_le_bytes());
                let name_length = usize::try_from(parameters[2]).unwrap_or(usize::MAX);
                if !(1..=8).contains(&name_length) {
                    return Ok(vec![0x0003_0040, RESULT_SRV_INVALID_STRING_LENGTH]);
                }
                if requested_name[..name_length]
                    .iter()
                    .any(|byte| !(0x21..=0x7E).contains(byte))
                {
                    return Ok(vec![0x0003_0040, RESULT_SRV_STRING_SIZE_MISMATCH]);
                }
                requested_name[name_length..].fill(0);
                let max_sessions = match u16::try_from(parameters[3]) {
                    Ok(value) if value != 0 => value,
                    _ => return Ok(vec![0x0003_0040, RESULT_INVALID_ENUM]),
                };
                let port_handle = match self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                    .register_service_port(requested_name, max_sessions)
                {
                    Ok(handle) => handle,
                    Err(KernelHandleError::AlreadyRegistered) => {
                        return Ok(vec![0x0003_0040, RESULT_INVALID_ENUM]);
                    }
                    Err(_) => return Ok(vec![0x0003_0040, RESULT_OUT_OF_MEMORY]),
                };
                self.wake_pending_service_lookups(requested_name, port_handle)?;
                // MOVE_HANDLE descriptor (bit 4) transfers the server port to
                // the service provider; the registry only retains its name.
                Ok(vec![0x0003_0042, 0, 0x10, port_handle])
            }
            SRV_UNREGISTER_SERVICE_HEADER => {
                let registered = self
                    .ncsd_session
                    .as_ref()
                    .and_then(|session| session.service_manager_client_registered(service_handle))
                    .unwrap_or(false);
                if !registered {
                    return Ok(vec![0x0004_0040, RESULT_INVALID_HANDLE]);
                }
                let parameters = message.normal_parameters();
                if parameters.len() != 3 || !message.translation_words().is_empty() {
                    return Ok(vec![0x0004_0040, RESULT_INVALID_ENUM]);
                }
                let mut requested_name = [0u8; 8];
                requested_name[..4].copy_from_slice(&parameters[0].to_le_bytes());
                requested_name[4..].copy_from_slice(&parameters[1].to_le_bytes());
                let name_length = usize::try_from(parameters[2]).unwrap_or(usize::MAX);
                if !(1..=8).contains(&name_length) {
                    return Ok(vec![0x0004_0040, RESULT_SRV_INVALID_STRING_LENGTH]);
                }
                if requested_name[..name_length]
                    .iter()
                    .any(|byte| !(0x21..=0x7E).contains(byte))
                {
                    return Ok(vec![0x0004_0040, RESULT_SRV_STRING_SIZE_MISMATCH]);
                }
                requested_name[name_length..].fill(0);
                let removed = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                    .unregister_service_port(&requested_name)
                    .is_some();
                Ok(vec![
                    0x0004_0040,
                    if removed { 0 } else { RESULT_INVALID_HANDLE },
                ])
            }
            SRV_GET_SERVICE_HANDLE_HEADER => {
                let registered = self
                    .ncsd_session
                    .as_ref()
                    .and_then(|session| session.service_manager_client_registered(service_handle))
                    .unwrap_or(false);
                if !registered {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle rejected before RegisterClient on session {service_handle:#010x}"
                    ));
                    return Ok(vec![0x0005_0040, RESULT_INVALID_HANDLE]);
                }
                let parameters = message.normal_parameters();
                if parameters.len() != 4 || !message.translation_words().is_empty() {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle malformed request: {} normal parameters, {} translation words",
                        parameters.len(),
                        message.translation_words().len()
                    ));
                    return Ok(vec![0x0005_0040, RESULT_INVALID_ENUM]);
                }
                let mut requested_name = [0u8; 8];
                requested_name[0..4].copy_from_slice(&parameters[0].to_le_bytes());
                requested_name[4..8].copy_from_slice(&parameters[1].to_le_bytes());
                let name_length = usize::try_from(parameters[2]).unwrap_or(usize::MAX);
                if !(1..=requested_name.len()).contains(&name_length) {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle rejected service-name length {name_length}"
                    ));
                    return Ok(vec![0x0005_0040, RESULT_SRV_INVALID_STRING_LENGTH]);
                }
                requested_name[name_length..].fill(0);
                let Some(service_name) = requested_name.get(..name_length) else {
                    return Ok(vec![0x0005_0040, RESULT_INVALID_ENUM]);
                };
                if service_name
                    .iter()
                    .any(|byte| !(0x21..=0x7E).contains(byte))
                {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle rejected non-printable service name bytes: {:02X?}",
                        service_name
                    ));
                    return Ok(vec![0x0005_0040, RESULT_SRV_STRING_SIZE_MISMATCH]);
                }
                let access_allowed = self
                    .ncsd_session
                    .as_ref()
                    .is_some_and(|session| session.allows_service_access(service_name));
                if !access_allowed {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle({}) denied by NCCH service ACL",
                        String::from_utf8_lossy(service_name)
                    ));
                    return Ok(vec![0x0005_0040, RESULT_SRV_SERVICE_ACCESS_DENIED]);
                }
                let hle_kind = hle_service_kind(service_name);
                if let Some(kind) = hle_kind {
                    let hle_handle = match self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                        .create_hle_session(kind)
                    {
                        Ok(handle) => handle,
                        Err(_) => {
                            self.unhandled.insert(format!(
                                "srv:GetServiceHandle({}) failed: could not allocate HLE session handle",
                                String::from_utf8_lossy(service_name)
                            ));
                            return Ok(vec![0x0005_0040, RESULT_OUT_OF_MEMORY]);
                        }
                    };
                    return Ok(vec![0x0005_0042, 0, 0, hle_handle]);
                }
                // gsp::Gpu is a native Aceris HLE endpoint, not an externally
                // registered service port. Preserve its existing client path.
                if &requested_name == b"gsp::Gpu" {
                    let gpu_session = match self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                        .create_gsp_gpu_session()
                    {
                        Ok(handle) => handle,
                        Err(_) => return Ok(vec![0x0005_0040, RESULT_OUT_OF_MEMORY]),
                    };
                    return Ok(vec![0x0005_0042, 0, 0, gpu_session]);
                }

                let port_handle = self
                    .ncsd_session
                    .as_ref()
                    .and_then(|session| session.service_port_handle(&requested_name));
                if let Some(port_handle) = port_handle {
                    let result = self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                        .create_session_to_port(port_handle);
                    match result {
                        Ok(client_session) => {
                            return Ok(vec![0x0005_0042, 0, 0, client_session]);
                        }
                        Err(KernelHandleError::SessionLimitReached) => {
                            // The name is registered, but its port is currently
                            // full. This is still a pending GetServiceHandle.
                        }
                        Err(_) => return Ok(vec![0x0005_0040, RESULT_OUT_OF_MEMORY]),
                    }
                }

                // Flags bit 0 asks for an immediate answer instead of waiting
                // for the service to be registered.
                if parameters[3] & 1 != 0 {
                    self.unhandled.insert(format!(
                        "srv:GetServiceHandle({}) not registered (non-blocking request)",
                        String::from_utf8_lossy(service_name)
                    ));
                    return Ok(vec![0x0005_0040, RESULT_SRV_SERVICE_NOT_REGISTERED]);
                }
                let wait_result = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                    .wait_current_thread_for_ipc();
                if wait_result.is_err() {
                    return Ok(vec![0x0005_0040, RESULT_INVALID_HANDLE]);
                }
                self.pending_service_lookups.push(PendingServiceLookup {
                    thread_id: request_thread,
                    service_manager_handle: service_handle,
                    service_name: requested_name,
                });
                Ok(Vec::new())
            }
            SRV_ENABLE_NOTIFICATION_HEADER => {
                let semaphore = match self.srv_notifications.semaphore {
                    Some(handle) => handle,
                    None => {
                        let created = self
                            .ncsd_session
                            .as_mut()
                            .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                            .create_semaphore_handle(0, SRV_MAX_PENDING_NOTIFICATIONS as i32);
                        match created {
                            Ok(handle) => {
                                self.srv_notifications.semaphore = Some(handle);
                                handle
                            }
                            Err(_) => return Ok(vec![0x0002_0040, RESULT_OUT_OF_MEMORY]),
                        }
                    }
                };
                Ok(vec![0x0002_0042, 0, 0, semaphore])
            }
            SRV_SUBSCRIBE_HEADER | SRV_UNSUBSCRIBE_HEADER => {
                let id = message.normal_parameters().first().copied().unwrap_or(0);
                if raw_header == SRV_SUBSCRIBE_HEADER {
                    self.srv_notifications.subscribed.insert(id);
                } else {
                    self.srv_notifications.subscribed.remove(&id);
                    self.srv_notifications
                        .pending
                        .retain(|pending| *pending != id);
                }
                Ok(vec![raw_header & 0xFFFF_0000 | 0x40, 0])
            }
            SRV_RECEIVE_NOTIFICATION_HEADER => {
                let id = self.srv_notifications.pending.pop_front().unwrap_or(0);
                Ok(vec![0x000B_0080, 0, id])
            }
            SRV_PUBLISH_TO_SUBSCRIBER_HEADER => {
                let id = message.normal_parameters().first().copied().unwrap_or(0);
                self.publish_srv_notification(id);
                Ok(vec![0x000C_0040, 0])
            }
            SRV_IS_SERVICE_REGISTERED_HEADER => {
                let registered = self
                    .ncsd_session
                    .as_ref()
                    .and_then(|session| session.service_manager_client_registered(service_handle))
                    .unwrap_or(false);
                if !registered {
                    self.unhandled.insert(format!(
                        "srv:IsServiceRegistered rejected before RegisterClient on session {service_handle:#010x}"
                    ));
                    return Ok(vec![0x000E_0040, RESULT_INVALID_HANDLE]);
                }

                let parameters = message.normal_parameters();
                if parameters.len() != 3 || !message.translation_words().is_empty() {
                    self.unhandled.insert(format!(
                        "srv:IsServiceRegistered malformed request: {} normal parameters, {} translation words",
                        parameters.len(),
                        message.translation_words().len()
                    ));
                    return Ok(vec![0x000E_0040, RESULT_INVALID_ENUM]);
                }

                let mut requested_name = [0u8; 8];
                requested_name[..4].copy_from_slice(&parameters[0].to_le_bytes());
                requested_name[4..].copy_from_slice(&parameters[1].to_le_bytes());
                let name_length = usize::try_from(parameters[2]).unwrap_or(usize::MAX);
                if !(1..=requested_name.len()).contains(&name_length) {
                    return Ok(vec![0x000E_0040, RESULT_SRV_INVALID_STRING_LENGTH]);
                }
                requested_name[name_length..].fill(0);
                let service_name = &requested_name[..name_length];
                if service_name
                    .iter()
                    .any(|byte| !(0x21..=0x7E).contains(byte))
                {
                    return Ok(vec![0x000E_0040, RESULT_SRV_STRING_SIZE_MISMATCH]);
                }

                let access_allowed = self
                    .ncsd_session
                    .as_ref()
                    .is_some_and(|session| session.allows_service_access(service_name));
                if !access_allowed {
                    self.unhandled.insert(format!(
                        "srv:IsServiceRegistered({}) denied by NCCH service ACL",
                        String::from_utf8_lossy(service_name)
                    ));
                    return Ok(vec![0x000E_0040, RESULT_SRV_SERVICE_ACCESS_DENIED]);
                }

                // Registered HLE endpoints and srv:RegisterService ports are
                // both visible. ACL authorization alone does not imply registration.
                let service_name_key = requested_name;
                let registered_port = self
                    .ncsd_session
                    .as_ref()
                    .is_some_and(|session| session.service_port_is_registered(&service_name_key));
                let is_registered = registered_port || hle_service_is_registered(service_name);
                Ok(vec![0x000E_0080, 0, u32::from(is_registered)])
            }
            _ => {
                Ok(self.unimplemented_command("srv:", message.header().raw(), RESULT_INVALID_ENUM))
            }
        }
    }

    /// Handles `fs:USER` requests; only the application RomFS archive (ID 3) exists.
    ///
    /// Command IDs, archive IDs and path types follow public 3dbrew/libctru
    /// Handles `fs:USER` requests (public 3dbrew command IDs; not hardware-verified).
    ///
    /// The application RomFS (archive 3) is served read-only; save data, extdata,
    /// system save data and the SD card are host directories (see
    /// [`crate::storage`]) when the frontend called [`System::set_storage_root`].
    fn dispatch_fs_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        use crate::storage::{ArchiveKind, StorageError};
        const INITIALIZE: u32 = 0x0801_0002;
        const INITIALIZE_WITH_SDK_VERSION: u32 = 0x0861_0042;
        const OPEN_FILE: u32 = 0x0802_01C2;
        const OPEN_FILE_DIRECTLY: u32 = 0x0803_0204;
        const DELETE_FILE: u32 = 0x0804_0142;
        const RENAME_FILE: u32 = 0x0805_0244;
        const DELETE_DIRECTORY: u32 = 0x0806_0142;
        const DELETE_DIRECTORY_RECURSIVELY: u32 = 0x0807_0142;
        const CREATE_FILE: u32 = 0x0808_0202;
        const CREATE_DIRECTORY: u32 = 0x0809_0182;
        const RENAME_DIRECTORY: u32 = 0x080A_0244;
        const OPEN_DIRECTORY: u32 = 0x080B_0102;
        const OPEN_ARCHIVE: u32 = 0x080C_00C2;
        const CONTROL_ARCHIVE: u32 = 0x080D_0144;
        const CLOSE_ARCHIVE: u32 = 0x080E_0080;
        const IS_SDMC_DETECTED: u32 = 0x0817_0000;
        const IS_SDMC_WRITABLE: u32 = 0x0818_0000;
        const FORMAT_SAVE_DATA: u32 = 0x084C_0242;
        const CREATE_EXT_SAVE_DATA: u32 = 0x0851_0242;
        const DELETE_EXT_SAVE_DATA: u32 = 0x0852_0100;
        const GET_FORMAT_INFO: u32 = 0x0845_00C2;
        const GET_SDMC_ARCHIVE_RESOURCE: u32 = 0x0814_0000;
        const GET_NAND_ARCHIVE_RESOURCE: u32 = 0x0815_0000;
        const GET_ARCHIVE_RESOURCE: u32 = 0x0849_0040;
        const CREATE_SYSTEM_SAVE_DATA: u32 = 0x0856_0240;
        const DELETE_SYSTEM_SAVE_DATA: u32 = 0x0857_0080;
        const ARCHIVE_ROMFS: u32 = 3;
        const PATH_EMPTY: u32 = 1;
        // libctru opens the application RomFS with a 12-byte binary file path.
        const PATH_BINARY: u32 = 2;
        const ROMFS_ARCHIVE_HANDLE: u64 = 0x0000_0001_0000_0003;
        const OPEN_READ: u32 = 0x1;
        const OPEN_WRITE: u32 = 0x2;
        const OPEN_CREATE: u32 = 0x4;

        let raw_header = message.header().raw();
        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            eprintln!(
                "  fs:USER {raw_header:#010x} params={:x?}",
                message.normal_parameters()
            );
        }
        let command = raw_header & 0xFFFF_0000;
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        let handle_at =
            |index: usize| u64::from(param(index)) | (u64::from(param(index + 1)) << 32);
        let reply_error = |code: u32| vec![command | 0x40, code];
        let ok = vec![command | 0x40, 0];
        let storage_error = |error: StorageError| reply_error(fs_storage_result(&error));
        match raw_header {
            INITIALIZE | INITIALIZE_WITH_SDK_VERSION => Ok(ok),
            // ControlArchive(handle: u64, action, input size, output size, input
            // buffer, output buffer). Actions follow libctru's public enum:
            // 0 commit save data, 1 get timestamp, 2 unknown. Host files are
            // written immediately, so commit has nothing to flush; the
            // timestamp is reported as zero (not modelled).
            CONTROL_ARCHIVE => {
                let action = param(2);
                if action == 1 {
                    let output = message.translation_parameters().ok().and_then(|translations| {
                        translations.iter().rev().find_map(|parameter| match parameter {
                            crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                                size_bytes,
                                source_address,
                                ..
                            } => Some((*size_bytes as usize, *source_address)),
                            _ => None,
                        })
                    });
                    if let Some((size, address)) = output {
                        let zeros = vec![0u8; size.min(8)];
                        if let Some(session) = self.ncsd_session.as_mut() {
                            if !zeros.is_empty()
                                && session.write_memory_bytes(address, &zeros).is_err()
                            {
                                return Ok(reply_error(RESULT_INVALID_ADDRESS));
                            }
                        }
                    }
                }
                Ok(vec![command | 0x40, 0])
            }
            // FormatThisUserSaveData(block count, directories, files,
            // directory buckets, file buckets, duplicate data).
            0x080F_0180 => {
                let info = crate::storage::FormatInfo {
                    total_size: param(0).saturating_mul(512),
                    directories: param(1),
                    files: param(2),
                    duplicate_data: param(5) & 0xFF != 0,
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                Ok(storage
                    .format_archive(ArchiveKind::SaveData, info)
                    .map_or_else(storage_error, |()| ok))
            }
            // GetFreeBytes(archive handle) -> u64 (192 MiB free).
            0x0812_0080 => Ok(vec![0x0812_00C0, 0, 0x0C00_0000, 0]),
            // GetCardType: 0 = CTR card.
            0x0813_0000 => Ok(vec![0x0813_0080, 0, 0]),
            // CardSlotIsInserted.
            0x0821_0000 => Ok(vec![0x0821_0080, 0, 1]),
            // GetProductInfo(process id): product code[0x10], company code,
            // remaster version. Aceris has no product code to report.
            0x082E_0040 => Ok(vec![0x082E_0180, 0, 0, 0, 0, 0]),
            // GetProgramLaunchInfo(process id): title id, media type (2 = game card).
            0x082F_0040 => {
                let title_id = self
                    .game_identity
                    .map(|identity| identity.title_id())
                    .unwrap_or(0);
                Ok(vec![
                    0x082F_0140,
                    0,
                    title_id as u32,
                    (title_id >> 32) as u32,
                    2,
                    0,
                ])
            }
            // SetPriority / GetPriority.
            0x0862_0040 => {
                self.fs_state.priority = param(0);
                Ok(ok)
            }
            0x0863_0000 => Ok(vec![0x0863_0080, 0, self.fs_state.priority]),
            // Save-data secure values (anti-rollback). Setting is accepted;
            // getting reports "no value stored".
            0x0865_0140 | 0x086E_00C0 | 0x0875_0180 => Ok(ok),
            0x0866_00C0 => Ok(vec![0x0866_0100, 0, 0, 0, 0]),
            0x086F_0040 => Ok(vec![0x086F_0140, 0, 0, 0, 0, 0]),
            0x0876_0180 => Ok(vec![0x0876_0140, 0, 0, 0, 0, 0]),
            IS_SDMC_DETECTED | IS_SDMC_WRITABLE => {
                Ok(vec![command | 0x80, 0, u32::from(self.storage.is_some())])
            }
            // FormatSaveData(archive id, path, blocks, directories, files,
            // directory buckets, file buckets, duplicate data).
            FORMAT_SAVE_DATA => {
                let info = crate::storage::FormatInfo {
                    total_size: param(3).saturating_mul(512),
                    directories: param(4),
                    files: param(5),
                    duplicate_data: param(8) & 0xFF != 0,
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                Ok(storage
                    .format_archive(ArchiveKind::SaveData, info)
                    .map_or_else(storage_error, |()| ok))
            }
            // CreateExtSaveData(ExtSaveDataInfo[4 words], directories, files,
            // size limit u64, SMDH size, SMDH buffer). NAND media holds shared
            // extdata; any other media is the title's extdata.
            CREATE_EXT_SAVE_DATA | DELETE_EXT_SAVE_DATA => {
                let media = (param(0) & 0xFF) as u8;
                let id = u64::from(param(1)) | (u64::from(param(2)) << 32);
                let kind = if media == 0 {
                    ArchiveKind::SharedExtSaveData { id }
                } else {
                    ArchiveKind::ExtSaveData { media, id }
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                let result = if raw_header == CREATE_EXT_SAVE_DATA {
                    storage.create_archive(
                        kind,
                        crate::storage::FormatInfo {
                            total_size: param(6),
                            directories: param(4),
                            files: param(5),
                            duplicate_data: false,
                        },
                    )
                } else {
                    storage.delete_archive(kind)
                };
                Ok(result.map_or_else(storage_error, |()| ok))
            }
            CREATE_SYSTEM_SAVE_DATA | DELETE_SYSTEM_SAVE_DATA => Ok(ok),
            // GetFormatInfo(archive id, path) -> total size, directories,
            // files, duplicate data.
            GET_FORMAT_INFO => {
                let Some(kind) = self.fs_archive_kind(&message, param(0), param(1), 0) else {
                    return Ok(vec![0x0845_0140, RESULT_FS_NOT_FOUND, 0, 0, 0, 0]);
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(vec![0x0845_0140, RESULT_FS_NOT_FOUND, 0, 0, 0, 0]);
                };
                match storage.format_info(kind) {
                    Ok(info) => Ok(vec![
                        0x0845_0140,
                        0,
                        info.total_size,
                        info.directories,
                        info.files,
                        u32::from(info.duplicate_data),
                    ]),
                    Err(error) => {
                        let code = match (error, kind) {
                            (StorageError::NotFound, ArchiveKind::SaveData) => {
                                FS_RESULT_NOT_FORMATTED
                            }
                            (error, _) => fs_storage_result(&error),
                        };
                        Ok(vec![0x0845_0140, code, 0, 0, 0, 0])
                    }
                }
            }
            // Sector size, cluster size, capacity and free space in clusters
            // (a roomy 1 GiB card with 768 MiB free).
            GET_SDMC_ARCHIVE_RESOURCE | GET_NAND_ARCHIVE_RESOURCE | GET_ARCHIVE_RESOURCE => {
                Ok(vec![command | 0x140, 0, 0x200, 0x8000, 0x8000, 0x6000])
            }
            OPEN_ARCHIVE => {
                let archive_id = param(0);
                if archive_id == ARCHIVE_ROMFS {
                    return Ok(vec![
                        0x080C_00C0,
                        0,
                        ROMFS_ARCHIVE_HANDLE as u32,
                        (ROMFS_ARCHIVE_HANDLE >> 32) as u32,
                    ]);
                }
                let kind = self.fs_archive_kind(&message, archive_id, param(1), 0);
                let (Some(kind), Some(storage)) = (kind, self.storage.as_ref()) else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                if let Err(code) = Self::fs_prepare_archive(storage, kind) {
                    return Ok(reply_error(code));
                }
                self.fs_state.next_archive += 1;
                let handle = 0x0000_0002_0000_0000 | self.fs_state.next_archive;
                self.fs_state.archives.insert(handle, kind);
                Ok(vec![0x080C_00C0, 0, handle as u32, (handle >> 32) as u32])
            }
            CLOSE_ARCHIVE => {
                let handle = handle_at(0);
                if handle == ROMFS_ARCHIVE_HANDLE
                    || self.fs_state.archives.remove(&handle).is_some()
                {
                    Ok(vec![0x080E_0040, 0])
                } else {
                    Ok(reply_error(RESULT_INVALID_HANDLE))
                }
            }
            OPEN_FILE | OPEN_FILE_DIRECTLY => {
                let direct = raw_header == OPEN_FILE_DIRECTLY;
                let (archive, path_type, flags) = if direct {
                    // transaction, archive ID, archive path type/size, file path type/size, flags
                    let archive = if param(1) == ARCHIVE_ROMFS {
                        Some(None)
                    } else {
                        let kind = self.fs_archive_kind(&message, param(1), param(2), 0);
                        if let (Some(kind), Some(storage)) = (kind, self.storage.as_ref()) {
                            if let Err(code) = Self::fs_prepare_archive(storage, kind) {
                                return Ok(vec![0x0803_0040, code]);
                            }
                        }
                        kind.map(Some)
                    };
                    (archive, param(4), param(6))
                } else {
                    // transaction, archive handle lo/hi, file path type/size, flags
                    let handle = handle_at(1);
                    let archive = if handle == ROMFS_ARCHIVE_HANDLE {
                        Some(None)
                    } else {
                        self.fs_state.archives.get(&handle).copied().map(Some)
                    };
                    (archive, param(3), param(5))
                };
                let response_header = if direct { 0x0803_0042 } else { 0x0802_0042 };
                match archive {
                    None => Ok(reply_error(RESULT_FS_NOT_FOUND)),
                    Some(None) => {
                        // The RomFS is read-only; an empty or binary path selects the whole region.
                        if self.romfs.is_none()
                            || flags & (OPEN_WRITE | OPEN_CREATE) != 0
                            || !matches!(path_type, PATH_EMPTY | PATH_BINARY)
                        {
                            return Ok(reply_error(RESULT_FS_NOT_FOUND));
                        }
                        let session = self
                            .ncsd_session
                            .as_mut()
                            .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                        match session.create_hle_session(ServiceSessionKind::FsRomFsFile) {
                            Ok(file) => Ok(vec![response_header, 0, 0x0000_0010, file]),
                            Err(_) => Ok(reply_error(RESULT_OUT_OF_MEMORY)),
                        }
                    }
                    Some(Some(kind)) => {
                        let Some(path) = self.fs_guest_path(&message, path_type, true) else {
                            let translation = message
                                .translation_parameters()
                                .map(|items| format!("{items:?}"))
                                .unwrap_or_else(|error| {
                                    format!("invalid translation section: {error:?}")
                                });
                            self.unhandled.insert(format!(
                                "fs:USER {} could not decode guest path (path_type={path_type}, translation={translation})",
                                if direct { "OpenFileDirectly" } else { "OpenFile" }
                            ));
                            return Ok(reply_error(FS_RESULT_INVALID_PATH));
                        };
                        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                            eprintln!(
                                "  fs open {} archive={kind:?} path={path:?} flags={flags:#x}",
                                if direct { "direct" } else { "by-handle" }
                            );
                        }
                        let open_result = self.storage.as_ref().map(|storage| {
                            storage.open_file(
                                kind,
                                &path,
                                flags & OPEN_READ != 0,
                                flags & OPEN_WRITE != 0,
                                flags & OPEN_CREATE != 0,
                            )
                        });
                        let file = match open_result {
                            Some(Ok(file)) => file,
                            Some(Err(error)) => {
                                let result = fs_storage_result(&error);
                                self.unhandled.insert(format!(
                                    "fs:USER {} archive={kind:?} path={path:?} failed: {error:?} (result {result:#010X})",
                                    if direct { "OpenFileDirectly" } else { "OpenFile" }
                                ));
                                if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                                    eprintln!(
                                        "  fs open failed archive={kind:?} path={path:?}: {error:?} ({result:#010X})"
                                    );
                                }
                                return Ok(reply_error(result));
                            }
                            None => {
                                self.unhandled.insert(format!(
                                    "fs:USER {} archive={kind:?} path={path:?} failed: storage root is not configured",
                                    if direct { "OpenFileDirectly" } else { "OpenFile" }
                                ));
                                return Ok(reply_error(RESULT_FS_NOT_FOUND));
                            }
                        };
                        let session = self
                            .ncsd_session
                            .as_mut()
                            .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                        match session.create_hle_session(ServiceSessionKind::FsHostFile) {
                            Ok(handle) => {
                                self.fs_state.files.insert(handle, (file, kind));
                                Ok(vec![response_header, 0, 0x0000_0010, handle])
                            }
                            Err(_) => Ok(reply_error(RESULT_OUT_OF_MEMORY)),
                        }
                    }
                }
            }
            CREATE_FILE
            | DELETE_FILE
            | CREATE_DIRECTORY
            | DELETE_DIRECTORY
            | DELETE_DIRECTORY_RECURSIVELY => {
                let Some(kind) = self.fs_state.archives.get(&handle_at(1)).copied() else {
                    return Ok(reply_error(RESULT_INVALID_HANDLE));
                };
                let Some(path) = self.fs_guest_path(&message, param(3), true) else {
                    return Ok(reply_error(FS_RESULT_INVALID_PATH));
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                let result = match raw_header {
                    CREATE_FILE => {
                        let size = u64::from(param(6)) | (u64::from(param(7)) << 32);
                        storage.create_file(kind, &path, size)
                    }
                    DELETE_FILE => storage.delete_file(kind, &path),
                    CREATE_DIRECTORY => storage.create_directory(kind, &path),
                    DELETE_DIRECTORY => storage.delete_directory(kind, &path, false),
                    _ => storage.delete_directory(kind, &path, true),
                };
                Ok(result.map_or_else(storage_error, |()| ok))
            }
            RENAME_FILE | RENAME_DIRECTORY => {
                let (Some(source), Some(destination)) = (
                    self.fs_state.archives.get(&handle_at(1)).copied(),
                    self.fs_state.archives.get(&handle_at(5)).copied(),
                ) else {
                    return Ok(reply_error(RESULT_INVALID_HANDLE));
                };
                if source != destination {
                    return Ok(reply_error(FS_RESULT_INVALID_PATH));
                }
                let (Some(from), Some(to)) = (
                    self.fs_guest_path_at(&message, param(3), 0),
                    self.fs_guest_path_at(&message, param(7), 1),
                ) else {
                    return Ok(reply_error(FS_RESULT_INVALID_PATH));
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                Ok(storage
                    .rename(source, &from, &to)
                    .map_or_else(storage_error, |()| ok))
            }
            OPEN_DIRECTORY => {
                let Some(kind) = self.fs_state.archives.get(&handle_at(0)).copied() else {
                    return Ok(reply_error(RESULT_INVALID_HANDLE));
                };
                let Some(path) = self.fs_guest_path(&message, param(2), true) else {
                    return Ok(reply_error(FS_RESULT_INVALID_PATH));
                };
                let Some(storage) = self.storage.as_ref() else {
                    return Ok(reply_error(RESULT_FS_NOT_FOUND));
                };
                let entries = match storage.read_directory(kind, &path) {
                    Ok(entries) => entries,
                    Err(error) => return Ok(storage_error(error)),
                };
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                match session.create_hle_session(ServiceSessionKind::FsDirectory) {
                    Ok(handle) => {
                        self.fs_state.directories.insert(handle, (entries, 0));
                        Ok(vec![0x080B_0042, 0, 0x0000_0010, handle])
                    }
                    Err(_) => Ok(reply_error(RESULT_OUT_OF_MEMORY)),
                }
            }
            _ => Ok(self.unimplemented_command(
                "fs:USER",
                message.header().raw(),
                RESULT_INVALID_ENUM,
            )),
        }
    }

    /// Resolves an archive ID and its (binary) archive path, read from the
    /// `buffer_index`-th static buffer, to a host archive.
    fn fs_archive_kind(
        &mut self,
        message: &IpcMessage<'_>,
        archive_id: u32,
        path_type: u32,
        buffer_index: usize,
    ) -> Option<crate::storage::ArchiveKind> {
        use crate::storage::ArchiveKind;
        if !ArchiveKind::is_extdata_id(archive_id) {
            return ArchiveKind::from_id(archive_id);
        }
        if path_type != 2 {
            return None;
        }
        let bytes = self.fs_static_buffer_bytes(message, buffer_index)?;
        ArchiveKind::from_id_and_path(archive_id, &bytes)
    }

    /// Opens an archive's host directory: save data and extdata must have been
    /// formatted/created first, other archives are created on demand.
    fn fs_prepare_archive(
        storage: &crate::storage::Storage,
        kind: crate::storage::ArchiveKind,
    ) -> std::result::Result<(), u32> {
        use crate::storage::ArchiveKind;
        if kind.requires_creation() && !storage.archive_exists(kind) {
            return Err(if kind == ArchiveKind::SaveData {
                FS_RESULT_NOT_FORMATTED
            } else {
                RESULT_FS_NOT_FOUND
            });
        }
        storage
            .ensure_archive(kind)
            .map_err(|error| fs_storage_result(&error))
    }

    /// The (size, address) of the first mapped buffer in a request.
    fn first_mapped_buffer(message: &IpcMessage<'_>) -> Option<(u32, u32)> {
        message
            .translation_parameters()
            .ok()?
            .iter()
            .find_map(|parameter| match parameter {
                crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                    size_bytes,
                    source_address,
                    ..
                } => Some((*size_bytes, *source_address)),
                _ => None,
            })
    }

    /// Raw bytes of the `index`-th static buffer of a request (`usize::MAX` =
    /// the last one), capped at 0x400 bytes.
    fn fs_static_buffer_bytes(
        &mut self,
        message: &IpcMessage<'_>,
        index: usize,
    ) -> Option<Vec<u8>> {
        let translations = message.translation_parameters().ok()?;
        let buffers: Vec<(u32, u32)> = translations
            .iter()
            .filter_map(|item| match item {
                crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                    size_bytes,
                    source_address,
                    ..
                } => Some((*size_bytes, *source_address)),
                _ => None,
            })
            .collect();
        let (size, address) = if index == usize::MAX {
            *buffers.last()?
        } else {
            *buffers.get(index)?
        };
        if size == 0 || size > 0x400 {
            return None;
        }
        let mut bytes = vec![0u8; size as usize];
        self.ncsd_session
            .as_mut()?
            .read_memory_bytes(address, &mut bytes)
            .ok()?;
        Some(bytes)
    }

    /// Reads the (last) path static buffer of a request and decodes it.
    fn fs_guest_path(
        &mut self,
        message: &IpcMessage<'_>,
        path_type: u32,
        last: bool,
    ) -> Option<String> {
        self.fs_guest_path_at(message, path_type, if last { usize::MAX } else { 0 })
    }

    /// Decodes the `index`-th path static buffer (`usize::MAX` = the last one).
    fn fs_guest_path_at(
        &mut self,
        message: &IpcMessage<'_>,
        path_type: u32,
        index: usize,
    ) -> Option<String> {
        if path_type == 1 {
            return Some(String::new());
        }
        let bytes = self.fs_static_buffer_bytes(message, index)?;
        match path_type {
            3 => {
                let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                String::from_utf8(bytes[..end].to_vec()).ok()
            }
            4 => {
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .take_while(|unit| *unit != 0)
                    .collect();
                String::from_utf16(&units).ok()
            }
            _ => None,
        }
    }

    /// Handles commands on an opened host file (Read, Write, GetSize, SetSize, Close, ...).
    fn dispatch_fs_host_file_request(
        &mut self,
        handle: u32,
        message: IpcMessage<'_>,
    ) -> Result<Vec<u32>> {
        use std::io::{Read as _, Seek as _, Write as _};
        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let ok = vec![command | 0x40, 0];
        let reply_error = |code: u32| vec![command | 0x40, code];
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        let offset = u64::from(param(0)) | (u64::from(param(1)) << 32);
        let mapped = |message: &IpcMessage<'_>| {
            message.translation_parameters().ok().and_then(|items| {
                items.iter().find_map(|item| match item {
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                        size_bytes,
                        source_address,
                        ..
                    } => Some((*size_bytes as usize, *source_address)),
                    _ => None,
                })
            })
        };
        let Some((file, _)) = self.fs_state.files.get_mut(&handle) else {
            return Ok(reply_error(RESULT_INVALID_HANDLE));
        };
        match raw_header {
            0x0802_00C2 => {
                // Read(offset, size, buffer)
                let Some((capacity, address)) = mapped(&message) else {
                    return Ok(reply_error(RESULT_INVALID_ENUM));
                };
                let mut bytes = vec![0u8; (param(2) as usize).min(capacity)];
                let count = file
                    .seek(std::io::SeekFrom::Start(offset))
                    .and_then(|_| {
                        let mut total = 0;
                        while total < bytes.len() {
                            let n = file.read(&mut bytes[total..])?;
                            if n == 0 {
                                break;
                            }
                            total += n;
                        }
                        Ok(total)
                    })
                    .unwrap_or(0);
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if count > 0
                    && session
                        .write_memory_bytes(address, &bytes[..count])
                        .is_err()
                {
                    return Ok(reply_error(RESULT_INVALID_ADDRESS));
                }
                let mut response = vec![0x0802_0082, 0, count as u32];
                response.extend_from_slice(message.translation_words());
                Ok(response)
            }
            0x0803_0102 => {
                // Write(offset, size, flush option, buffer)
                let Some((capacity, address)) = mapped(&message) else {
                    return Ok(reply_error(RESULT_INVALID_ENUM));
                };
                let mut bytes = vec![0u8; (param(2) as usize).min(capacity)];
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if session.read_memory_bytes(address, &mut bytes).is_err() {
                    return Ok(reply_error(RESULT_INVALID_ADDRESS));
                }
                let written = file
                    .seek(std::io::SeekFrom::Start(offset))
                    .and_then(|_| file.write_all(&bytes))
                    .map(|()| bytes.len());
                match written {
                    Ok(count) => {
                        let mut response = vec![0x0803_0082, 0, count as u32];
                        response.extend_from_slice(message.translation_words());
                        Ok(response)
                    }
                    Err(_) => Ok(reply_error(FS_RESULT_WRITE_FAILED)),
                }
            }
            0x0804_0000 => {
                let size = file.metadata().map(|m| m.len()).unwrap_or(0);
                Ok(vec![0x0804_0102, 0, size as u32, (size >> 32) as u32])
            }
            0x0805_0080 => Ok(file
                .set_len(offset)
                .map_or_else(|_| reply_error(FS_RESULT_WRITE_FAILED), |()| ok)),
            0x0806_0000 => Ok(vec![0x0806_0080, 0, 0]),
            0x0807_0040 | 0x080A_0040 => Ok(ok),
            0x080B_0000 => Ok(vec![0x080B_0080, 0, 0]),
            0x0809_0000 => Ok(file
                .flush()
                .map_or_else(|_| reply_error(FS_RESULT_WRITE_FAILED), |()| ok)),
            0x0808_0000 => {
                self.fs_state.files.remove(&handle);
                Ok(ok)
            }
            _ => Ok(self.unimplemented_command(
                "fs:USER file",
                message.header().raw(),
                RESULT_INVALID_ENUM,
            )),
        }
    }

    /// Handles commands on an opened directory (Read, Close).
    fn dispatch_fs_directory_request(
        &mut self,
        handle: u32,
        message: IpcMessage<'_>,
    ) -> Result<Vec<u32>> {
        const ENTRY_SIZE: usize = 0x228;
        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let reply_error = |code: u32| vec![command | 0x40, code];
        let Some((entries, position)) = self.fs_state.directories.get_mut(&handle) else {
            return Ok(reply_error(RESULT_INVALID_HANDLE));
        };
        match raw_header {
            0x0801_0042 => {
                let requested = message.normal_parameters().first().copied().unwrap_or(0) as usize;
                let Some((capacity, address)) =
                    message.translation_parameters().ok().and_then(|items| {
                        items.iter().find_map(|item| match item {
                            crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                                size_bytes,
                                source_address,
                                ..
                            } => Some((*size_bytes as usize, *source_address)),
                            _ => None,
                        })
                    })
                else {
                    return Ok(reply_error(RESULT_INVALID_ENUM));
                };
                let count = requested
                    .min(capacity / ENTRY_SIZE)
                    .min(entries.len() - *position);
                let mut bytes = vec![0u8; count * ENTRY_SIZE];
                for (slot, entry) in entries[*position..*position + count].iter().enumerate() {
                    let base = slot * ENTRY_SIZE;
                    for (i, unit) in entry.name.encode_utf16().take(0x105).enumerate() {
                        bytes[base + i * 2..base + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
                    }
                    bytes[base + 0x21B] = u8::from(entry.is_directory);
                    bytes[base + 0x220..base + 0x228].copy_from_slice(&entry.size.to_le_bytes());
                }
                *position += count;
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if !bytes.is_empty() && session.write_memory_bytes(address, &bytes).is_err() {
                    return Ok(reply_error(RESULT_INVALID_ADDRESS));
                }
                let mut response = vec![0x0801_0082, 0, count as u32];
                response.extend_from_slice(message.translation_words());
                Ok(response)
            }
            0x0802_0000 => {
                self.fs_state.directories.remove(&handle);
                Ok(vec![0x0802_0040, 0])
            }
            _ => Ok(self.unimplemented_command(
                "fs:USER directory",
                message.header().raw(),
                RESULT_INVALID_ENUM,
            )),
        }
    }

    /// Handles the stateful local subset of `ndm:u`.
    ///
    /// Daemon networking is intentionally not simulated. The status APIs,
    /// suspend nesting, exclusive mode, lock state and scan/retry intervals
    /// are deterministic and observable by the guest.
    fn dispatch_ndm_request(&mut self, message: IpcMessage<'_>) -> Option<Vec<u32>> {
        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let parameters = message.normal_parameters();
        let first = parameters.first().copied();
        let result_only = || vec![command | 0x40, 0];
        let invalid_enum = || vec![command | 0x40, RESULT_INVALID_ENUM];

        match raw_header {
            0x0001_0042 => match first {
                Some(state) if state <= 4 => {
                    self.ndm.exclusive_state = state;
                    Some(result_only())
                }
                _ => Some(invalid_enum()),
            },
            0x0002_0002 => {
                self.ndm.exclusive_state = 0;
                Some(result_only())
            }
            0x0003_0000 => Some(vec![command | 0x80, 0, self.ndm.exclusive_state]),
            0x0004_0002 => {
                self.ndm.daemon_lock_enabled = true;
                Some(result_only())
            }
            0x0005_0002 => {
                self.ndm.daemon_lock_enabled = false;
                Some(result_only())
            }
            0x0006_0040 => {
                let Some(value) = first else {
                    return Some(invalid_enum());
                };
                let mask = value & 0x0F;
                self.ndm.daemon_mask &= !mask;
                for index in 0..4 {
                    if mask & (1 << index) != 0 {
                        let count = &mut self.ndm.daemon_suspend_count[index];
                        if *count == 0 {
                            self.ndm.daemon_status[index] = 3;
                        }
                        *count = count.saturating_add(1);
                    }
                }
                Some(result_only())
            }
            0x0007_0040 => {
                let Some(value) = first else {
                    return Some(invalid_enum());
                };
                let mask = value & 0x0F;
                if (0..4).any(|index| {
                    mask & (1 << index) != 0 && self.ndm.daemon_suspend_count[index] == 0
                }) {
                    return Some(vec![command | 0x40, RESULT_NDM_INVALID_STATE]);
                }
                for index in 0..4 {
                    if mask & (1 << index) != 0 {
                        let count = &mut self.ndm.daemon_suspend_count[index];
                        *count -= 1;
                        if *count == 0 {
                            self.ndm.daemon_status[index] = 1;
                            self.ndm.daemon_mask |= self.ndm.default_daemon_mask & (1 << index);
                        }
                    }
                }
                Some(result_only())
            }
            0x0008_0040 | 0x0009_0000 => Some(result_only()),
            0x000D_0040 => {
                let Some(status) = first
                    .and_then(|value| usize::try_from(value).ok())
                    .and_then(|index| self.ndm.daemon_status.get(index).copied())
                else {
                    return Some(invalid_enum());
                };
                Some(vec![command | 0x80, 0, status])
            }
            0x000E_0040 => {
                let Some(count) = first
                    .and_then(|value| usize::try_from(value).ok())
                    .and_then(|index| self.ndm.daemon_suspend_count.get(index).copied())
                else {
                    return Some(invalid_enum());
                };
                Some(vec![command | 0xC0, 0, count, count])
            }
            0x000F_0000 => Some(vec![command | 0xC0, 0, 0, 0]),
            0x0010_0040 => {
                let Some(interval) = first else {
                    return Some(invalid_enum());
                };
                self.ndm.scan_interval = interval;
                Some(result_only())
            }
            0x0011_0000 => Some(vec![command | 0x80, 0, self.ndm.scan_interval]),
            0x0012_0040 => {
                let Some(interval) = first else {
                    return Some(invalid_enum());
                };
                self.ndm.retry_interval = interval;
                Some(result_only())
            }
            0x0013_0000 => Some(vec![command | 0x80, 0, self.ndm.retry_interval]),
            0x0014_0040 => {
                let Some(value) = first else {
                    return Some(invalid_enum());
                };
                let mask = value & 0x0F;
                self.ndm.default_daemon_mask = mask;
                self.ndm.daemon_mask = mask;
                for index in 0..4 {
                    if mask & (1 << index) != 0 {
                        self.ndm.daemon_status[index] = 1;
                        self.ndm.daemon_suspend_count[index] = 0;
                    }
                }
                Some(result_only())
            }
            0x0015_0000 => {
                self.ndm.default_daemon_mask = 0x09;
                self.ndm.daemon_mask = 0x09;
                for index in [0usize, 3] {
                    self.ndm.daemon_status[index] = 1;
                    self.ndm.daemon_suspend_count[index] = 0;
                }
                Some(result_only())
            }
            0x0016_0000 => Some(vec![command | 0x80, 0, self.ndm.default_daemon_mask]),
            0x0017_0000 => Some(result_only()),
            _ => None,
        }
    }

    /// Handles read-only `ptm:sysm` queries whose values are represented by
    /// this deterministic O3DS/offline device profile.
    fn dispatch_ptm_sysm_request(&mut self, message: IpcMessage<'_>) -> Option<Vec<u32>> {
        use crate::services::mcu::{InfoLedPattern, InfoLedPatternHeader};

        let command = message.header().raw() >> 16;
        let parameters = message.normal_parameters();
        match command {
            0x0005 | 0x0008 => {
                let value = self.battery_state.charging as u32;
                Some(vec![(command << 16) | 0x80, 0, value])
            }
            0x0006 | 0x0811 => Some(vec![(command << 16) | 0x80, 0, 1]),
            0x0007 => Some(vec![
                (command << 16) | 0x80,
                0,
                u32::from(self.battery_state.charge_level),
            ]),
            0x000C => Some(vec![(command << 16) | 0x80, 0, 0]),
            0x040A => Some(vec![(command << 16) | 0x80, 0, 0]),
            0x080F => Some(vec![(command << 16) | 0x80, 0, 0]),
            // PTM calls the internal MCU::RTC handler in Azahar. Aceris keeps
            // the same deterministic RTC state in its machine core.
            0x0801 => {
                let mut bytes = Vec::with_capacity(parameters.len() * 4);
                for word in parameters {
                    bytes.extend_from_slice(&word.to_le_bytes());
                }
                let result = if let Some(pattern) = InfoLedPattern::from_bytes(&bytes) {
                    self.mcu_rtc.set_pattern(pattern);
                    0
                } else {
                    RESULT_INVALID_ENUM
                };
                Some(vec![(command << 16) | 0x40, result])
            }
            0x0802 => {
                let result = if let Some(word) = parameters.first() {
                    let bytes = word.to_le_bytes();
                    let header = InfoLedPatternHeader {
                        ticks_per_index: bytes[0],
                        ticks_to_progress: bytes[1],
                        last_index_repeat_times: bytes[2],
                        padding: bytes[3],
                    };
                    self.mcu_rtc.set_header(header);
                    0
                } else {
                    RESULT_INVALID_ENUM
                };
                Some(vec![(command << 16) | 0x40, result])
            }
            0x0803 => Some(vec![
                (command << 16) | 0x80,
                0,
                self.mcu_rtc.status_finished() as u32,
            ]),
            0x0804 => {
                let result = if let Some(pattern) = parameters.first().copied() {
                    self.mcu_rtc.set_empty_battery_pattern(pattern);
                    0
                } else {
                    RESULT_INVALID_ENUM
                };
                Some(vec![(command << 16) | 0x40, result])
            }
            _ => None,
        }
    }

    /// `cam:u`: see [`crate::services::cam`].
    fn dispatch_cam_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        use crate::services::cam::{CamReply, RECEIVE_EVENTS};
        let command = message.header().raw() >> 16;
        let parameters = message.normal_parameters().to_vec();
        Some(match self.cam.handle(command, &parameters)? {
            CamReply::Words(words) => words,
            CamReply::Event(key) => {
                let event = self.stub_event(key)?;
                vec![(command << 16) | 0x42, 0, 0, event]
            }
            CamReply::Receive { port, dest, size } => {
                let frame = self.cam.black_frame(size);
                let event = self.stub_event(RECEIVE_EVENTS[port])?;
                let session = self.ncsd_session.as_mut()?;
                let result = if session.write_memory_bytes(dest, &frame).is_ok() {
                    self.cam.finish_receive(port);
                    let _ = session.signal_event_handle(event);
                    0
                } else {
                    0xE0E0_53ED
                };
                vec![(command << 16) | 0x42, result, 0, event]
            }
        })
    }

    /// `soc:U` for an offline console: the lifecycle works, no socket can be created.
    fn dispatch_soc_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        const NOT_INITIALIZED: u32 = 0xD8E0_7006;
        const ALREADY_INITIALIZED: u32 = 0xC8A0_700B;
        const ENETDOWN: u32 = (-38i32) as u32;
        const EBADF: u32 = (-8i32) as u32;
        let command = message.header().raw() >> 16;
        let with_value = |result, value| vec![(command << 16) | 0x80, result, value];
        if command != 0x01 && !self.soc_initialized {
            // ShutdownSockets reports the missing initialization with a bare result.
            return match command {
                0x19 | 0x21 => Some(vec![(command << 16) | 0x40, NOT_INITIALIZED]),
                0x02..=0x14 | 0x16..=0x18 | 0x20 => Some(with_value(NOT_INITIALIZED, 0)),
                _ => None,
            };
        }
        Some(match command {
            0x01 => {
                let result = if self.soc_initialized {
                    ALREADY_INITIALIZED
                } else {
                    0
                };
                self.soc_initialized = true;
                vec![0x0001_0040, result]
            }
            0x19 => {
                self.soc_initialized = false;
                self.boss_optout = 0;
                vec![0x0019_0040, 0]
            }
            // Socket: the network is down.
            0x02 => with_value(0, ENETDOWN),
            // Listen, Accept, Bind, Connect, Close, Shutdown, Fcntl: no such descriptor.
            0x03..=0x06 | 0x0B | 0x0C | 0x13 => with_value(0, EBADF),
            // GetHostId: no address.
            0x16 => with_value(0, 0),
            _ => return None,
        })
    }

    /// `boss`: SpotPass without any registered task or downloaded content.
    ///
    /// Reply shapes follow the public service descriptions; commands that take
    /// a mapped buffer echo its translation descriptor back like the real service.
    fn dispatch_boss_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        let first = message.normal_parameters().first().copied().unwrap_or(0);
        // Only mapped buffers are handed back; handle and PID descriptors are not.
        let mapped = message.translation_parameters().is_ok_and(|items| {
            items.iter().any(|item| {
                matches!(
                    item,
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer { .. }
                )
            })
        });
        let echo = |normal: u32, values: &[u32]| {
            let translation: &[u32] = if mapped {
                message.translation_words()
            } else {
                &[]
            };
            let mut reply = vec![(command << 16) | (normal << 6) | translation.len() as u32];
            reply.push(0);
            reply.extend_from_slice(values);
            reply.extend_from_slice(translation);
            reply
        };
        Some(match command {
            // InitializeSession, SetStorageInfo, UnregisterStorage, private
            // certificates, RegisterNewArrivalEvent, GetTaskIdList: accepted.
            0x01..=0x03 | 0x05 | 0x06 | 0x08 | 0x0E => echo(1, &[]),
            0x04 | 0x2E => echo(2, &[0]),
            // GetNewArrivalFlag: nothing new.
            0x07 => echo(2, &[0]),
            0x09 => {
                self.boss_optout = first as u8;
                echo(1, &[])
            }
            0x0A => echo(2, &[u32::from(self.boss_optout)]),
            // RegisterTask, UnregisterTask, StartTask: accepted, buffer echoed.
            0x0B | 0x0C | 0x1C => echo(1, &[]),
            // GetTaskServiceStatus.
            0x1B => echo(2, &[1]),
            // GetTaskState / GetTaskResult: idle task, zero values.
            0x20 | 0x21 => echo(4, &[0, 0, 0]),
            _ => return None,
        })
    }

    /// `ir:rst`: the pad ring stays zeroed (no ZL/ZR/C-stick input is attached).
    /// `act:u`: Initialize and GetAccountInfo are accepted without touching the
    /// output buffer (no account is modelled); every other command is reported
    /// as unimplemented.
    fn dispatch_act_request(message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        match command {
            0x01 | 0x06 => Some(vec![(command << 16) | 0x40, 0]),
            // GetErrorCode(result): the code the system displays for it.
            0x02 => {
                let result = *message.normal_parameters().first()?;
                Some(vec![
                    0x0002_0080,
                    0,
                    crate::services::act::error_code(result),
                ])
            }
            _ => None,
        }
    }

    /// `nim:u`: no system update, no tasks and no automatic downloads. The two
    /// background events are created on demand and never signalled.
    fn dispatch_nim_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        Some(match command {
            // Cancel, CommitSystemTitles, FormatSaveData: accepted.
            0x03 | 0x04 | 0x07 => vec![(command << 16) | 0x40, 0],
            // GetBackgroundEventForMenu / ForNews.
            0x05 | 0x06 => {
                let key = if command == 0x05 {
                    "nim:menu"
                } else {
                    "nim:news"
                };
                let event = self.stub_event(key)?;
                vec![(command << 16) | 0x42, 0, 0, event]
            }
            // GetCustomerSupportCode, IsCommittableAllSystemTitles,
            // IsPendingAutoTitleDownloadTasks, GetNumAutoTitleDownloadTasks: zero.
            0x08 | 0x09 | 0x15 | 0x16 => vec![(command << 16) | 0x80, 0, 0],
            // GetProgress: an all-zero progress record.
            0x02 => {
                let mut reply = vec![0x0002_0340, 0];
                reply.extend([0; 12]);
                reply
            }
            _ => return None,
        })
    }

    /// `ir:USER`: the shared-memory header lives at offset 0 (`connection_status`
    /// at 8, `trying_to_connect_status` at 9, `connected` at 12, `initialized`
    /// at 14). No infrared peripheral is modelled, so connection attempts fail.
    fn dispatch_ir_user_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        Some(match command {
            // InitializeIrNopShared: keep the block and mark its header initialized.
            0x18 => {
                let handle = *Self::request_handles(message).first()?;
                let backing = self
                    .ncsd_session
                    .as_ref()?
                    .memory_block_backing(handle)
                    .ok()?;
                let mut header = [0u8; 16];
                header[14] = 1;
                if !backing.write_bytes(0, &header) {
                    return Some(vec![0x0018_0040, RESULT_INVALID_ENUM]);
                }
                self.ir_user_backing = Some(backing);
                vec![0x0018_0040, 0]
            }
            // FinalizeIrNop.
            0x02 => {
                self.ir_user_backing = None;
                vec![0x0002_0040, 0]
            }
            // RequireConnection: the device is unknown, so it never connects.
            0x06 => {
                if let Some(backing) = &self.ir_user_backing {
                    backing.write_bytes(8, &[1, 2]);
                }
                vec![0x0006_0040, 0]
            }
            // Disconnect.
            0x09 => {
                if let Some(backing) = &self.ir_user_backing {
                    backing.write_bytes(8, &[0]);
                    backing.write_bytes(12, &[0]);
                }
                vec![0x0009_0040, 0]
            }
            // SendIrNop: consume and validate the guest's static buffer, then
            // report the real offline state because Aceris has no IR peripheral.
            0x0D => {
                let Some(size) = message.normal_parameters().first().copied() else {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ENUM]);
                };
                if size >= 0x4000 {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ENUM]);
                }
                let translations = message.translation_parameters().ok()?;
                let Some((buffer_size, source_address)) = translations.iter().find_map(|item| {
                    match item {
                        crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                            size_bytes,
                            source_address,
                            ..
                        } => Some((*size_bytes, *source_address)),
                        _ => None,
                    }
                }) else {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ENUM]);
                };
                if size != buffer_size {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ENUM]);
                }
                let mut payload = vec![0u8; size as usize];
                let read_ok = self
                    .ncsd_session
                    .as_mut()
                    .is_some_and(|session| session.read_memory_bytes(source_address, &mut payload).is_ok());
                if !read_ok {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ADDRESS]);
                }
                vec![0x000D_0040, RESULT_IR_INVALID_STATE]
            }
            // ReleaseReceivedData: there is no receive queue without a connected
            // peripheral. Releasing zero packets is a valid no-op.
            0x19 => {
                let count = message.normal_parameters().first().copied()?;
                if self.ir_user_backing.is_none() {
                    vec![0x0019_0040, RESULT_INVALID_HANDLE]
                } else if count == 0 {
                    vec![0x0019_0040, 0]
                } else {
                    vec![0x0019_0040, RESULT_IR_NO_DATA]
                }
            }
            // GetReceiveEvent, GetSendEvent, GetConnectionStatusEvent.
            0x0A..=0x0C => {
                let key = match command {
                    0x0A => "ir:USER:receive",
                    0x0B => "ir:USER:send",
                    _ => "ir:USER:connection",
                };
                let event = self.stub_event(key)?;
                vec![(command << 16) | 0x42, 0, 0, event]
            }
            _ => return None,
        })
    }

    /// `news:u`: AddNotification (0x01) succeeds without storing anything, since
    /// there is no notification database to show it in.
    fn dispatch_news_request(message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        match message.header().raw() >> 16 {
            0x01 => Some(vec![0x0001_0040, 0]),
            _ => None,
        }
    }

    fn dispatch_ir_rst_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        match command {
            // GetHandles: shared memory and update event, available before Initialize.
            0x01 => {
                let event = self.stub_event("ir:rst:update")?;
                let memory = match self.ir_rst_memory {
                    Some(handle) => handle,
                    None => {
                        let handle = self
                            .ncsd_session
                            .as_mut()?
                            .create_memory_block(0x1000, 3, 1)
                            .ok()?;
                        self.ir_rst_memory = Some(handle);
                        let backing = self
                            .ncsd_session
                            .as_mut()?
                            .memory_block_backing(handle)
                            .ok()?;
                        self.ir_rst = Some(IrRstState {
                            memory: crate::ir_rst::IrRstMemory::default(),
                            backing,
                            event,
                            running: false,
                        });
                        handle
                    }
                };
                Some(vec![0x0001_0043, 0, 0x0400_0000, memory, event])
            }
            // Initialize(update period, raw C-stick), Shutdown.
            0x02 | 0x03 => {
                if let Some(state) = self.ir_rst.as_mut() {
                    state.running = command == 0x02;
                    if state.running {
                        state.memory.restart();
                    }
                }
                Some(vec![(command << 16) | 0x40, 0])
            }
            _ => None,
        }
    }

    /// `nfc:u` without a tag: the lifecycle works, tag operations report an invalid state.
    fn dispatch_nfc_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        const INVALID_OPERATION: u32 = 0xC8A1_7600;
        const INVALID_ARGUMENT_VALUE: u32 = 0xC8E1_7450;
        let command = message.header().raw() >> 16;
        let mode = message.normal_parameters().first().copied().unwrap_or(0);
        let ok = vec![(command << 16) | 0x40, 0];
        let error = |code| vec![(command << 16) | 0x40, code];
        Some(match command {
            0x01 => {
                if self.nfc.0 != 0 {
                    error(INVALID_OPERATION)
                } else if !(1..=3).contains(&mode) {
                    error(INVALID_ARGUMENT_VALUE)
                } else {
                    self.nfc = (mode, 1);
                    ok
                }
            }
            0x02 => {
                if self.nfc.0 != mode {
                    error(INVALID_OPERATION)
                } else {
                    self.nfc = (0, 0);
                    self.soc_initialized = false;
                    self.boss_optout = 0;
                    self.cam = Default::default();
                    ok
                }
            }
            0x03 | 0x04 => {
                if self.nfc.1 == 0 {
                    error(INVALID_OPERATION)
                } else {
                    ok
                }
            }
            0x05 => {
                if self.nfc.0 == 0 {
                    error(INVALID_ARGUMENT_VALUE)
                } else {
                    self.nfc.1 = 2;
                    ok
                }
            }
            0x06 => {
                if self.nfc.0 == 0 {
                    error(INVALID_OPERATION)
                } else {
                    self.nfc.1 = 1;
                    ok
                }
            }
            0x0B | 0x0C => {
                let key = if command == 0x0B {
                    "nfc:activate"
                } else {
                    "nfc:deactivate"
                };
                self.stub_event(key)
                    .map(|event| vec![(command << 16) | 0x42, 0, 0, event])
                    .unwrap_or_else(|| error(INVALID_OPERATION))
            }
            0x0D => vec![0x000D_0080, 0, self.nfc.1],
            0x0F => vec![0x000F_0080, 0, 0],
            0x12 => vec![0x0012_0080, 0, 0],
            // GetTagInfo2 / GetTagInfo: 12 result words; no tag is present.
            0x10 | 0x11 => {
                let mut reply = vec![(command << 16) | 0x300, INVALID_OPERATION];
                reply.resize(12, 0);
                reply
            }
            // Mount, Unmount, Flush and the application-area / register-info
            // commands all require a mounted tag.
            0x07..=0x09 | 0x13..=0x1B => error(INVALID_OPERATION),
            _ => return None,
        })
    }

    /// Implements AM:U queries whose result follows from the emulator's current
    /// state. Aceris has no installed-title, ticket, or import-context database,
    /// so these queries report empty/idle state instead of fabricating entries.
    fn dispatch_am_request(name: &str, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        if name != "am:u" || !message.translation_words().is_empty() {
            return None;
        }

        let command = message.header().raw() & 0xFFFF_0000;
        let parameters = message.normal_parameters();
        match (command, parameters.len()) {
            // GetNumTickets: no ticket database is modelled yet.
            (0x0008_0000, 0) => Some(vec![command | 0x80, 0, 0]),
            // NeedsCleanup(media_type): there are no pending AM import contexts.
            (0x0013_0000, 1) => Some(vec![command | 0x80, 0, 0]),
            // QueryAvailableTitleDatabase(media_type): Azahar reports the database available.
            (0x0019_0000, 1) => Some(vec![command | 0x80, 0, 1]),
            _ => None,
        }
    }

    /// Answers a stub service from [`STUB_SERVICES`]; unknown commands are recorded.
    fn dispatch_stub_request(&mut self, index: u8, message: IpcMessage<'_>) -> Vec<u32> {
        let (name, kind) = STUB_SERVICES[usize::from(index)];
        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let ok = vec![command | 0x40, 0];
        let reply = match kind {
            StubKind::Unsupported => None,
            StubKind::Ndm => self.dispatch_ndm_request(message),
            StubKind::PtmSysm => self.dispatch_ptm_sysm_request(message),
            StubKind::Ac => self.dispatch_ac_request(&message),
            StubKind::Am => Self::dispatch_am_request(name, &message),
            StubKind::Cecd => match command >> 16 {
                // GetCecStateAbbreviated: idle.
                0x0E => Some(vec![command | 0x80, 0, 1]),
                // GetCecInfoEventHandle / GetChangeStateEventHandle.
                0x0F | 0x10 => self
                    .stub_event(if command >> 16 == 0x0F {
                        "cecd:info"
                    } else {
                        "cecd:state"
                    })
                    .map(|event| vec![command | 0x42, 0, 0, event]),
                // Open/Read/Write message box files: the box does not exist.
                0x01..=0x0D => Some(vec![command | 0x40, RESULT_FS_NOT_FOUND]),
                _ => None,
            },
            StubKind::Mic => match command >> 16 {
                // MapSharedMem, UnmapSharedMem, StartSampling, AdjustSampling,
                // StopSampling, SetGain, SetPower, SetIirFilter, SetClamp,
                // SetAllowShellClosed, SetClientVersion.
                0x01..=0x05 | 0x08 | 0x0A | 0x0C | 0x0D | 0x0E | 0x10 => {
                    if command >> 16 == 0x08 {
                        Some(vec![command | 0x80, 0, 0]) // IsSampling: no
                    } else {
                        Some(ok)
                    }
                }
                0x06 => self
                    .stub_event("mic:buffer_full")
                    .map(|event| vec![0x0006_0042, 0, 0, event]),
                0x09 => Some(vec![command | 0x80, 0, 0x27]), // GetGain
                0x0B => Some(vec![command | 0x80, 0, 1]),    // GetPower
                0x0F => Some(vec![command | 0x80, 0, 0]),    // GetClamp
                _ => None,
            },
            StubKind::Ps => self.dispatch_ps_request(&message),
            StubKind::ErrF => {
                // ThrowFatalError(FatalErrorInfo): type, revision, result code, ...
                let parameters = message.normal_parameters();
                let word = |index: usize| parameters.get(index).copied().unwrap_or(0);
                self.unhandled.insert(format!(
                    "err:f fatal error reported: type {} result {:#010X} pc {:#010X}",
                    word(0) & 0xFF,
                    word(1),
                    word(2)
                ));
                Some(ok)
            }
            StubKind::Y2r => self.dispatch_y2r_request(&message),
            StubKind::Nfc => self.dispatch_nfc_request(&message),
            StubKind::Cam => self.dispatch_cam_request(&message),
            StubKind::Soc => self.dispatch_soc_request(&message),
            StubKind::Boss => self.dispatch_boss_request(&message),
            StubKind::IrRst => self.dispatch_ir_rst_request(&message),
            StubKind::Act => Self::dispatch_act_request(&message),
            StubKind::News => Self::dispatch_news_request(&message),
            StubKind::IrUser => self.dispatch_ir_user_request(&message),
            StubKind::Nim => self.dispatch_nim_request(&message),
            StubKind::Ldr => {
                let parameters = message.normal_parameters().to_vec();
                match self.ncsd_session.as_mut() {
                    Some(session) => self.ldr.handle(session, command >> 16, &parameters),
                    None => None,
                }
            }
            StubKind::Frd => self.dispatch_frd_request(&message),
        };
        reply
            .unwrap_or_else(|| self.unimplemented_command(name, raw_header, RESULT_INVALID_COMMAND))
    }

    /// An event owned by a stub service, created on first use.
    fn stub_event(&mut self, key: &'static str) -> Option<u32> {
        if let Some(event) = self.stub_events.get(key) {
            return Some(*event);
        }
        let event = self
            .ncsd_session
            .as_mut()?
            .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
            .ok()?;
        self.stub_events.insert(key, event);
        Some(event)
    }

    /// Handles passed in a request's translation section.
    fn request_handles(message: &IpcMessage<'_>) -> Vec<u32> {
        message
            .translation_parameters()
            .map(|items| {
                items
                    .iter()
                    .flat_map(|item| match item {
                        crate::loader::ncsd::session::ipc::IpcTranslationParameter::Handles {
                            handles,
                            requests_process_id: false,
                            ..
                        } => handles.to_vec(),
                        _ => Vec::new(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Signals every event passed in the request (ac's async completions).
    fn signal_request_events(&mut self, message: &IpcMessage<'_>) {
        let handles = Self::request_handles(message);
        if let Some(session) = self.ncsd_session.as_mut() {
            for handle in handles {
                let _ = session.signal_event_handle(handle);
            }
        }
    }

    /// Writes `bytes` into the caller's receiving static buffer `index` and
    /// returns the (descriptor, address) pair for the reply.
    fn reply_static_buffer(&mut self, index: u32, bytes: &[u8]) -> Option<(u32, u32)> {
        let session = self.ncsd_session.as_mut()?;
        let tls = session.current_tls_address()?;
        let descriptor = session.read_memory_u32(tls + 0x180 + index * 8).ok()?;
        let address = session.read_memory_u32(tls + 0x184 + index * 8).ok()?;
        let capacity = (descriptor >> 14) as usize;
        let size = bytes.len().min(capacity);
        session.write_memory_bytes(address, &bytes[..size]).ok()?;
        Some((((size as u32) << 14) | (index << 10) | 2, address))
    }

    /// `ac:u`/`ac:i`: the console has no network connection. Asynchronous
    /// connects complete immediately (their event is signalled) and report
    /// failure, so games show their offline path instead of waiting.
    fn dispatch_ac_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        let ok = vec![(command << 16) | 0x40, 0];
        let value = |value: u32| vec![(command << 16) | 0x80, 0, value];
        Some(match command {
            // CreateDefaultConfig / SetRequestEulaVersion return a 0x200-byte config.
            0x01 | 0x2D => {
                let (descriptor, address) = self.reply_static_buffer(0, &[0u8; 0x200])?;
                vec![(command << 16) | 0x42, 0, descriptor, address]
            }
            // ConnectAsync / CloseAsync: complete now.
            0x04 | 0x08 => {
                self.signal_request_events(message);
                ok
            }
            0x05 => vec![0x0005_0040, RESULT_AC_NOT_CONNECTED], // GetConnectResult
            0x09 => ok,                                         // GetCloseResult
            0x0A => value(0),                                   // GetLastErrorCode
            0x0C => value(0),                                   // GetStatus: disconnected
            0x0D => value(0),                                   // GetWifiStatus: none
            0x27 => value(0),                                   // GetInfraPriority
            0x30 | 0x40 => ok, // RegisterDisconnectEvent / SetClientVersion
            0x3E => value(0),  // IsConnected: no
            _ => return None,
        })
    }

    /// `frd:u`/`frd:a`: a local account that is never logged in.
    fn dispatch_frd_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        let ok = vec![(command << 16) | 0x40, 0];
        let value = |value: u32| vec![(command << 16) | 0x80, 0, value];
        Some(match command {
            0x01 | 0x02 => value(0), // HasLoggedIn / IsOnline
            // GetMyFriendKey: principal id, padding, local friend code (none).
            0x05 => vec![0x0005_0140, 0, 0, 0, 0, 0],
            // GetMyPreference: public mode, show game name, show history.
            0x06 => vec![0x0006_0100, 0, 0, 0, 0],
            // GetMyProfile: region, country, area, language, platform.
            0x07 => {
                let profile = [
                    crate::services::CFG_REGION_USA,
                    self.config_savegame.country(),
                    0,
                    self.config_savegame.language(),
                    2,
                    0,
                    0,
                    0,
                ];
                vec![
                    0x0007_00C0,
                    0,
                    u32::from_le_bytes(profile[..4].try_into().unwrap()),
                    u32::from_le_bytes(profile[4..].try_into().unwrap()),
                ]
            }
            // GetMyPresence: 0x12C bytes, all empty.
            0x08 => {
                let (descriptor, address) = self.reply_static_buffer(0, &[0u8; 0x12C])?;
                vec![0x0008_0042, 0, descriptor, address]
            }
            // GetMyScreenName: the console user name, 11 UTF-16 units.
            0x09 => {
                let mut bytes = [0u8; 0x18];
                for (index, unit) in self
                    .config_savegame
                    .username()
                    .encode_utf16()
                    .take(10)
                    .enumerate()
                {
                    bytes[index * 2..index * 2 + 2].copy_from_slice(&unit.to_le_bytes());
                }
                let mut reply = vec![0x0009_01C0, 0];
                reply.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
                );
                reply
            }
            0x0B => value(1), // GetMyLocalAccountId
            // GetFriendKeyList(offset, max): no friends.
            0x11 => {
                let (descriptor, address) = self.reply_static_buffer(0, &[])?;
                vec![0x0011_0082, 0, 0, descriptor, address]
            }
            // Login(event): completes immediately, offline.
            0x03 => {
                self.signal_request_events(message);
                ok
            }
            0x32 => ok, // SetClientSdkVersion
            _ => return None,
        })
    }

    /// `ps:ps`: random bytes and fixed device identifiers.
    fn dispatch_ps_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        let command = message.header().raw() >> 16;
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        Some(match command {
            // GenerateRandomBytes(size, mapped buffer).
            0x0D => {
                let (size, address) = Self::first_mapped_buffer(message)?;
                let size = param(0).min(size).min(0x1_0000) as usize;
                if self.ps_random_state == 0 {
                    self.ps_random_state = 0x9E37_79B9_7F4A_7C15;
                }
                let mut bytes = Vec::with_capacity(size);
                while bytes.len() < size {
                    // xorshift64*
                    let mut x = self.ps_random_state;
                    x ^= x >> 12;
                    x ^= x << 25;
                    x ^= x >> 27;
                    self.ps_random_state = x;
                    bytes.extend(x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
                }
                bytes.truncate(size);
                let session = self.ncsd_session.as_mut()?;
                if session.write_memory_bytes(address, &bytes).is_err() {
                    return Some(vec![0x000D_0040, RESULT_INVALID_ADDRESS]);
                }
                vec![0x000D_0040, 0]
            }
            // GetLocalFriendCodeSeed: u64.
            0x0A => vec![0x000A_00C0, 0, 0xACE1_5000, 0x0000_0001],
            // GetDeviceId.
            0x0B => vec![0x000B_0080, 0, 0xACE1_5001],
            _ => return None,
        })
    }

    /// Handles `y2r:u` (command IDs from 3dbrew "Y2R Services").
    fn dispatch_y2r_request(&mut self, message: &IpcMessage<'_>) -> Option<Vec<u32>> {
        use crate::services::y2r::{InputFormat, OutputFormat, Transfer};
        let raw_header = message.header().raw();
        let command = raw_header >> 16;
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        let ok = vec![(command << 16) | 0x40, 0];
        let value = |value: u32| vec![(command << 16) | 0x80, 0, value];
        let y2r = &mut self.y2r;
        let transfer = || Transfer {
            address: param(0),
            size: param(1),
            unit: param(2),
            gap: param(3),
        };
        Some(match command {
            0x01 => {
                y2r.input_format = InputFormat::from_raw(param(0) as u8)?;
                ok
            }
            0x02 => value(u32::from(y2r.input_format.raw())),
            0x03 => {
                y2r.output_format = OutputFormat::from_raw(param(0) as u8)?;
                ok
            }
            0x04 => value(u32::from(y2r.output_format.raw())),
            0x05 => {
                y2r.rotation = param(0) as u8;
                ok
            }
            0x06 => value(u32::from(y2r.rotation)),
            0x07 => {
                y2r.block_alignment = param(0) as u8;
                ok
            }
            0x08 => value(u32::from(y2r.block_alignment)),
            0x09 => {
                y2r.spacial_dithering = param(0) as u8;
                ok
            }
            0x0A => value(u32::from(y2r.spacial_dithering)),
            0x0B => {
                y2r.temporal_dithering = param(0) as u8;
                ok
            }
            0x0C => value(u32::from(y2r.temporal_dithering)),
            0x0D => {
                y2r.transfer_end_interrupt = param(0) as u8;
                ok
            }
            0x0E => value(u32::from(y2r.transfer_end_interrupt)),
            // GetTransferEndEvent: copy-handle descriptor + event.
            0x0F => {
                let event = match y2r.transfer_end_event {
                    Some(event) => event,
                    None => {
                        let session = self.ncsd_session.as_mut()?;
                        let event = session
                            .create_event_handle(
                                crate::loader::ncsd::session::kernel::EventResetType::OneShot,
                            )
                            .ok()?;
                        self.y2r.transfer_end_event = Some(event);
                        event
                    }
                };
                vec![0x000F_0042, 0, 0, event]
            }
            0x10 => {
                y2r.send_y = transfer();
                ok
            }
            0x11 => {
                y2r.send_u = transfer();
                ok
            }
            0x12 => {
                y2r.send_v = transfer();
                ok
            }
            0x13 => {
                y2r.send_yuyv = transfer();
                ok
            }
            // IsFinishedSending{Yuv,Y,U,V} / IsFinishedReceiving: conversions
            // complete synchronously.
            0x14..=0x17 | 0x19 => value(1),
            0x18 => {
                y2r.receive = transfer();
                ok
            }
            0x1A => {
                y2r.input_line_width = param(0) as u16;
                ok
            }
            0x1B => value(u32::from(y2r.input_line_width)),
            0x1C => {
                y2r.input_lines = param(0) as u16;
                ok
            }
            0x1D => value(u32::from(y2r.input_lines)),
            0x1E => {
                for index in 0..4 {
                    let word = param(index);
                    y2r.coefficients[index * 2] = word as u16 as i16;
                    y2r.coefficients[index * 2 + 1] = (word >> 16) as u16 as i16;
                }
                ok
            }
            0x1F | 0x21 => {
                let coefficients = if command == 0x1F {
                    y2r.coefficients
                } else {
                    *crate::services::y2r::STANDARD_COEFFICIENTS.get(param(0) as usize)?
                };
                let mut reply = vec![(command << 16) | 0x140, 0];
                for pair in coefficients.chunks_exact(2) {
                    reply.push(u32::from(pair[0] as u16) | (u32::from(pair[1] as u16) << 16));
                }
                reply
            }
            0x20 => {
                if !y2r.set_standard_coefficient(param(0) as u8) {
                    return Some(vec![0x0020_0040, RESULT_INVALID_ENUM]);
                }
                ok
            }
            0x22 => {
                y2r.alpha = param(0) as u16;
                ok
            }
            0x23 => value(u32::from(y2r.alpha)),
            0x24 => {
                for (index, weight) in y2r.dithering_weights.iter_mut().enumerate() {
                    *weight = param(index);
                }
                ok
            }
            0x25 => {
                let mut reply = vec![0x0025_0240, 0];
                reply.extend(y2r.dithering_weights);
                reply
            }
            0x26 => {
                self.run_y2r_conversion();
                ok
            }
            0x27 | 0x2B | 0x2C => ok,
            // IsBusyConversion / PingProcess.
            0x28 | 0x2A => value(0),
            0x29 => {
                let mut bytes = [0u8; 12];
                for index in 0..3 {
                    bytes[index * 4..index * 4 + 4].copy_from_slice(&param(index).to_le_bytes());
                }
                y2r.set_package(&bytes);
                ok
            }
            0x2D => {
                let bytes = y2r.package();
                let mut reply = vec![0x002D_0100, 0];
                reply.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
                );
                reply
            }
            _ => return None,
        })
    }

    /// Runs a y2r conversion against guest memory and signals completion.
    fn run_y2r_conversion(&mut self) {
        const PAGE: u32 = 0x1000;
        let Some(session) = self.ncsd_session.as_mut() else {
            return;
        };
        // Page-granular read cache and ordered write buffer keep a frame to a
        // few hundred memory calls instead of one per byte.
        let mut pages: std::collections::HashMap<u32, Option<Box<[u8]>>> =
            std::collections::HashMap::new();
        let mut writes: Vec<(u32, u8)> = Vec::new();
        let result = {
            let mut read = |address: u32| -> Option<u8> {
                let base = address & !(PAGE - 1);
                let page = pages.entry(base).or_insert_with(|| {
                    let mut buffer = vec![0u8; PAGE as usize].into_boxed_slice();
                    session
                        .read_memory_bytes(base, &mut buffer)
                        .ok()
                        .map(|()| buffer)
                });
                page.as_ref().map(|page| page[(address - base) as usize])
            };
            self.y2r.convert(&mut read, |address, byte| {
                writes.push((address, byte));
                Some(())
            })
        };
        let mut failed = result.is_err();
        let mut start = 0;
        while start < writes.len() && !failed {
            let mut end = start + 1;
            while end < writes.len()
                && writes[end].0 == writes[end - 1].0.wrapping_add(1)
                && end - start < 0x1_0000
            {
                end += 1;
            }
            let bytes: Vec<u8> = writes[start..end].iter().map(|(_, byte)| *byte).collect();
            failed = session.write_memory_bytes(writes[start].0, &bytes).is_err();
            start = end;
        }
        if let Err(error) = result {
            self.unhandled
                .insert(format!("y2r:u conversion failed ({error:?})"));
        } else if failed {
            self.unhandled
                .insert("y2r:u conversion failed (output memory)".to_string());
        }
        if let Some(event) = self.y2r.transfer_end_event {
            let _ = session.signal_event_handle(event);
        }
    }

    /// Queues a srv: notification for the process if it subscribed to `id`
    /// and signals its notification semaphore. Returns whether it was queued.
    pub fn publish_srv_notification(&mut self, id: u32) -> bool {
        if !self.srv_notifications.subscribed.contains(&id)
            || self.srv_notifications.pending.len() >= SRV_MAX_PENDING_NOTIFICATIONS
        {
            return false;
        }
        let Some(semaphore) = self.srv_notifications.semaphore else {
            return false;
        };
        self.srv_notifications.pending.push_back(id);
        if let Some(session) = self.ncsd_session.as_mut() {
            if session.release_semaphore_handle(semaphore, 1).is_err() {
                self.srv_notifications.pending.pop_back();
                return false;
            }
        }
        true
    }

    /// Reply for a command this HLE does not implement.
    ///
    /// The request is always recorded in [`Self::unhandled_requests`]. In the
    /// strict default the guest receives `strict_code`; in lenient mode (what
    /// frontends enable for retail titles) it receives success with no output
    /// words, matching the behaviour of mature HLE emulators: the retail SDK
    /// tends to treat an unexpected error as fatal, while a quiet success lets
    /// start-up continue.
    fn unimplemented_command(
        &mut self,
        service: &str,
        raw_header: u32,
        strict_code: u32,
    ) -> Vec<u32> {
        let command = raw_header & 0xFFFF_0000;
        if self.lenient_unimplemented {
            self.unhandled.insert(format!(
                "{service} command 0x{raw_header:08X} (answered success)"
            ));
            // Success plus zeroed output words, so callers that read fields
            // after the result see zeros instead of their own request words.
            let mut reply = vec![command | (LENIENT_REPLY_WORDS << 6), 0];
            reply.resize(1 + LENIENT_REPLY_WORDS as usize, 0);
            reply
        } else {
            self.unhandled
                .insert(format!("{service} command 0x{raw_header:08X}"));
            vec![command | 0x40, strict_code]
        }
    }

    /// Answers unimplemented service commands with success instead of an error
    /// (they are still listed in [`Self::unhandled_requests`]). Frontends enable
    /// this for retail titles; tests keep the strict default.
    pub fn set_lenient_unimplemented_commands(&mut self, lenient: bool) {
        self.lenient_unimplemented = lenient;
    }

    /// Whether unimplemented commands are answered with success.
    pub fn lenient_unimplemented_commands(&self) -> bool {
        self.lenient_unimplemented
    }

    /// Service lookups and commands the guest could not complete or that this HLE does not implement.
    ///
    /// Run a game, then print this list to identify missing services, denied access,
    /// invalid requests, allocation failures, and unsupported commands.
    pub fn unhandled_requests(&self) -> Vec<String> {
        self.unhandled.iter().cloned().collect()
    }

    /// Handles commands on an opened RomFS file session (Read, GetSize, Close).
    fn dispatch_fs_file_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        const READ: u32 = 0x0802_00C2;
        const CLOSE: u32 = 0x0808_0000;
        const GET_SIZE: u32 = 0x0804_0000;

        let raw_header = message.header().raw();
        let reply_error = |code: u32| vec![(raw_header & 0xFFFF_0000) | 0x40, code];
        let Some(romfs) = self.romfs.as_mut() else {
            return Ok(reply_error(RESULT_INVALID_HANDLE));
        };
        match raw_header {
            GET_SIZE => {
                let size = romfs.size();
                Ok(vec![0x0804_0102, 0, size as u32, (size >> 32) as u32])
            }
            CLOSE => Ok(vec![0x0808_0040, 0]),
            READ => {
                let parameters = message.normal_parameters();
                let offset = u64::from(parameters.first().copied().unwrap_or(0))
                    | (u64::from(parameters.get(1).copied().unwrap_or(0)) << 32);
                let requested = parameters.get(2).copied().unwrap_or(0) as usize;
                let translations = match message.translation_parameters() {
                    Ok(translations) => translations,
                    Err(error) => {
                        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                            eprintln!(
                                "  romfs read: bad translation {error:?} words={:x?}",
                                message_words(message)
                            );
                        }
                        return Ok(reply_error(RESULT_INVALID_ENUM));
                    }
                };
                let destination = translations.iter().find_map(|parameter| match parameter {
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                        size_bytes,
                        source_address,
                        ..
                    } => Some((*size_bytes as usize, *source_address)),
                    _ => None,
                });
                if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                    eprintln!(
                        "  romfs read offset={offset:#x} requested={requested:#x} dest={destination:x?} tr={translations:x?}"
                    );
                }
                let Some((capacity, address)) = destination else {
                    return Ok(reply_error(RESULT_INVALID_ENUM));
                };
                let bytes = match romfs.read_at(offset, requested.min(capacity)) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                            eprintln!("  romfs read failed: {error}");
                        }
                        return Ok(reply_error(RESULT_INVALID_ADDRESS));
                    }
                };
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if !bytes.is_empty() && session.write_memory_bytes(address, &bytes).is_err() {
                    return Ok(reply_error(RESULT_INVALID_ADDRESS));
                }
                Ok(vec![0x0802_0082, 0, bytes.len() as u32])
            }
            _ => Ok(self.unimplemented_command(
                "fs:USER RomFS file",
                message.header().raw(),
                RESULT_INVALID_ENUM,
            )),
        }
    }

    /// Uses this file as the system shared font instead of searching the
    /// storage directory (`sysdata/` or its root) for one.
    pub fn set_shared_font_path(&mut self, path: Option<std::path::PathBuf>) {
        self.shared_font_path = path;
    }

    /// Where a user-supplied shared font was found, if anywhere.
    pub fn shared_font_file(&self) -> Option<std::path::PathBuf> {
        if let Some(path) = &self.shared_font_path {
            return path.is_file().then(|| path.clone());
        }
        let root = self.storage.as_ref()?.root().to_path_buf();
        crate::services::shared_font::SHARED_FONT_FILE_NAMES
            .iter()
            .flat_map(|name| [root.join("sysdata").join(name), root.join(name)])
            .find(|path| path.is_file())
    }

    /// Loads the user's font, builds the shared block and maps it read-only at
    /// [`crate::services::shared_font::SHARED_FONT_ADDRESS`]. Returns the
    /// memory-block handle (the same one on later calls).
    fn map_shared_font(&mut self) -> std::result::Result<u32, String> {
        use crate::services::shared_font;
        if let Some(handle) = self.shared_font_handle {
            return Ok(handle);
        }
        let path = self.shared_font_file().ok_or_else(|| {
            "no shared font; place shared_font.bin or cbf_std.bcfnt(.lz) in sysdata/".to_string()
        })?;
        let file = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let region = u32::from(crate::services::CFG_REGION_USA);
        let block = shared_font::build_shared_font_block(&file, region)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let session = self
            .ncsd_session
            .as_mut()
            .ok_or_else(|| "ARM11 process session is unavailable".to_string())?;
        let handle = session
            .create_memory_block(shared_font::SHARED_FONT_SIZE as u32, 1, 1)
            .map_err(|error| format!("memory block: {error:?}"))?;
        let backing = session
            .memory_block_backing(handle)
            .map_err(|error| format!("memory block: {error:?}"))?;
        if !backing.write_bytes(0, &block) {
            return Err("shared font block could not be filled".to_string());
        }
        session
            .map_hle_shared_backing(shared_font::SHARED_FONT_ADDRESS, backing, 1)
            .map_err(|error| format!("mapping: {error:?}"))?;
        self.shared_font_handle = Some(handle);
        Ok(handle)
    }

    /// The configuration savegame games read through `cfg`.
    pub fn config_savegame(&self) -> &crate::services::cfg::ConfigSavegame {
        &self.config_savegame
    }

    /// Mutable access, e.g. for a frontend language or user-name setting.
    pub fn config_savegame_mut(&mut self) -> &mut crate::services::cfg::ConfigSavegame {
        &mut self.config_savegame
    }

    /// Handles `cfg:u`, `cfg:s` and `cfg:i` requests (public 3dbrew command
    /// IDs; not hardware-verified). The system-only 0x04xx/0x08xx commands are
    /// accepted on every cfg session because the session kind does not record
    /// which of the three ports was opened.
    fn dispatch_cfg_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        use crate::services::cfg::{self, CfgError};

        let raw_header = message.header().raw();
        let command = raw_header >> 16;
        let parameters = message.normal_parameters();
        let parameter = |index: usize| parameters.get(index).copied().unwrap_or(0);
        let error_code = |error: CfgError| match error {
            CfgError::NotFound | CfgError::AccessDenied => RESULT_INVALID_ENUM,
            CfgError::InvalidSize => RESULT_INVALID_SIZE,
        };
        let mapped_buffer = |message: &IpcMessage<'_>| {
            message
                .translation_parameters()
                .ok()
                .and_then(|translations| {
                    translations.iter().find_map(|parameter| {
                        match parameter {
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                        size_bytes,
                        source_address,
                        ..
                    } => Some((*size_bytes, *source_address)),
                    _ => None,
                }
                    })
                })
        };

        match raw_header {
            // GetConfigInfoBlk2 (cfg:u) and GetConfigInfoBlk8 (cfg:s / cfg:i).
            0x0001_0082 | 0x0401_0082 | 0x0801_0082 => {
                let reply_header = (command << 16) | 0x40;
                let system_access = command != 0x0001;
                let (size, block_id) = (parameter(0) as usize, parameter(1));
                let Some((buffer_size, address)) = mapped_buffer(&message) else {
                    return Ok(vec![reply_header, RESULT_INVALID_ENUM]);
                };
                let data = match self.config_savegame.read(block_id, size, system_access) {
                    Ok(data) => data.to_vec(),
                    Err(error) => return Ok(vec![reply_header, error_code(error)]),
                };
                if (buffer_size as usize) < size {
                    return Ok(vec![reply_header, RESULT_INVALID_SIZE]);
                }
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if session.write_memory_bytes(address, &data).is_err() {
                    return Ok(vec![reply_header, RESULT_INVALID_ADDRESS]);
                }
                Ok(vec![reply_header, 0])
            }
            // SetConfigInfoBlk4 (cfg:s / cfg:i): the block arrives in a read buffer.
            0x0402_0082 | 0x0802_0082 => {
                let reply_header = (command << 16) | 0x40;
                let (size, block_id) = (parameter(0) as usize, parameter(1));
                let Some((buffer_size, address)) = mapped_buffer(&message) else {
                    return Ok(vec![reply_header, RESULT_INVALID_ENUM]);
                };
                if (buffer_size as usize) < size {
                    return Ok(vec![reply_header, RESULT_INVALID_SIZE]);
                }
                let mut data = vec![0; size];
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if session.read_memory_bytes(address, &mut data).is_err() {
                    return Ok(vec![reply_header, RESULT_INVALID_ADDRESS]);
                }
                let result = match self.config_savegame.write(block_id, &data) {
                    Ok(()) => 0,
                    Err(error) => error_code(error),
                };
                Ok(vec![reply_header, result])
            }
            // UpdateConfigNANDSavegame: the store is already authoritative.
            0x0403_0000 | 0x0803_0000 => Ok(vec![(command << 16) | 0x40, 0]),
            // FormatConfig (cfg:i).
            0x0806_0000 => {
                self.config_savegame = cfg::ConfigSavegame::formatted();
                Ok(vec![0x0806_0040, 0])
            }
            // SecureInfoGetRegion: cfg:u 0x0002, cfg:s 0x0406, cfg:i 0x0816.
            0x0002_0000 | 0x0406_0000 | 0x0816_0000 => Ok(vec![
                (command << 16) | 0x80,
                0,
                u32::from(crate::services::CFG_REGION_USA),
            ]),
            // GenHashConsoleUnique(salt) -> u64.
            0x0003_0040 => {
                let hash = self.config_savegame.console_unique_hash(parameter(0));
                Ok(vec![0x0003_00C0, 0, hash as u32, (hash >> 32) as u32])
            }
            // GetRegionCanadaUSA: 1 when the region is USA and the country is
            // Canada or the United States.
            0x0004_0000 => {
                let country = self.config_savegame.country();
                let canada_usa = crate::services::CFG_REGION_USA == 1 && matches!(country, 18 | 49);
                Ok(vec![0x0004_0080, 0, u32::from(canada_usa)])
            }
            // GetSystemModel.
            0x0005_0000 => Ok(vec![
                0x0005_0080,
                0,
                u32::from(self.config_savegame.system_model()),
            ]),
            // GetModelNintendo2DS: 0 on a 2DS, 1 otherwise.
            0x0006_0000 => Ok(vec![
                0x0006_0080,
                0,
                u32::from(self.config_savegame.system_model() != cfg::MODEL_2DS),
            ]),
            // TranslateCountryInfo(info, direction): no state remapping is modelled.
            0x0008_0080 => Ok(vec![0x0008_0080, 0, parameter(0)]),
            // GetCountryCodeString(id).
            0x0009_0040 => match cfg::country_code_string(parameter(0) as u16) {
                Some(string) => Ok(vec![0x0009_0080, 0, string]),
                None => Ok(vec![0x0009_0080, RESULT_INVALID_ENUM, 0]),
            },
            // GetCountryCodeID(string).
            0x000A_0040 => match cfg::country_code_id(parameter(0) as u16) {
                Some(id) => Ok(vec![0x000A_0080, 0, u32::from(id)]),
                None => Ok(vec![0x000A_0080, RESULT_INVALID_ENUM, 0]),
            },
            // IsFangateSupported.
            0x000B_0000 => Ok(vec![0x000B_0080, 0, 1]),
            // SecureInfoGetByte101 (cfg:s 0x0407, cfg:i 0x0817).
            0x0407_0000 | 0x0817_0000 => Ok(vec![(command << 16) | 0x80, 0, 0]),
            _ => Ok(self.unimplemented_command("cfg", raw_header, RESULT_INVALID_ENUM)),
        }
    }

    /// Creates the DSP engine and maps its RAM at `0x1FF00000` on first use.
    fn ensure_dsp_engine(&mut self) -> Result<()> {
        if self.dsp.engine.is_none() {
            let engine = crate::dsp::Dsp::new().map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "DSP RAM allocation failed: {error}"
                )))
            })?;
            let session = self
                .ncsd_session
                .as_mut()
                .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
            session
                .map_hle_shared_backing(crate::dsp::DSP_RAM_GUEST_BASE, engine.ram().clone(), 3)
                .map_err(|error| {
                    Error::Io(io::Error::other(format!(
                        "DSP RAM mapping failed: {error:?}"
                    )))
                })?;
            self.dsp.engine = Some(engine);
        }
        Ok(())
    }

    /// Signals one DSP pipe event registered by the guest.
    fn signal_dsp_pipe_event(&mut self, pipe: u32) -> Result<()> {
        let handles: Vec<u32> = self
            .dsp
            .interrupt_events
            .iter()
            .filter(|(interrupt, channel, _)| {
                (*interrupt, *channel) == (crate::dsp::INTERRUPT_PIPE, pipe)
            })
            .map(|(_, _, handle)| *handle)
            .collect();
        let Some(session) = self.ncsd_session.as_mut() else {
            return Ok(());
        };
        for handle in handles {
            session.signal_event_handle(handle).map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "DSP pipe {pipe} event signal failed: {error:?}"
                )))
            })?;
        }
        Ok(())
    }

    /// Signals the DSP's shared interrupt-type-Zero event (pipe argument is ignored).
    fn signal_dsp_zero_event(&mut self) -> Result<()> {
        let handles: Vec<u32> = self
            .dsp
            .interrupt_events
            .iter()
            .filter(|(interrupt, _, _)| *interrupt == 0)
            .map(|(_, _, handle)| *handle)
            .collect();
        let Some(session) = self.ncsd_session.as_mut() else {
            return Ok(());
        };
        for handle in handles {
            session.signal_event_handle(handle).map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "DSP interrupt-zero event signal failed: {error:?}"
                )))
            })?;
        }
        Ok(())
    }

    /// Drops DSP pipe reads whose waiting ARM11 thread has already exited.
    ///
    /// A guest can terminate a thread while it is blocked in another kernel
    /// wait. Keep this cleanup on the instruction path so stale reads do not
    /// accumulate when the corresponding DSP pipe receives no further data.
    fn prune_pending_dsp_pipe_reads(&mut self) {
        if self.pending_dsp_pipe_reads.is_empty() {
            return;
        }
        let Some(session) = self.ncsd_session.as_ref() else {
            self.pending_dsp_pipe_reads.clear();
            return;
        };
        self.pending_dsp_pipe_reads.retain(|pending| {
            session
                .thread_info(pending.thread_id)
                .is_some_and(|info| info.state != crate::loader::ncsd::session::ThreadState::Exited)
        });
    }

    /// Completes queued ReadPipe calls only after their full payload is readable.
    /// The destination is written before the pipe is consumed or the thread awakened.
    fn wake_pending_dsp_pipe_reads(&mut self, pipe: u32) -> Result<bool> {
        let mut woke_any = false;
        while let Some(index) = self
            .pending_dsp_pipe_reads
            .iter()
            .position(|pending| pending.pipe == pipe)
        {
            let pending = self.pending_dsp_pipe_reads[index];
            let thread_is_alive = self.ncsd_session.as_ref().is_some_and(|session| {
                session.thread_info(pending.thread_id).is_some_and(|info| {
                    info.state != crate::loader::ncsd::session::ThreadState::Exited
                })
            });
            if !thread_is_alive {
                self.pending_dsp_pipe_reads.remove(index);
                continue;
            }
            let readable = self
                .dsp
                .engine
                .as_ref()
                .map_or(0, |engine| engine.pipe_readable(pipe));
            if readable < pending.size {
                break;
            }
            let data = self
                .dsp
                .engine
                .as_ref()
                .map(|engine| engine.peek_pipe(pipe, pending.size))
                .unwrap_or_default();
            if data.len() != pending.size {
                break;
            }

            let write_result = self
                .ncsd_session
                .as_mut()
                .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                .write_memory_bytes(pending.destination, &data);
            let response = if write_result.is_ok() {
                self.dsp
                    .engine
                    .as_mut()
                    .expect("DSP engine remains available while completing a pipe read")
                    .consume_pipe(pipe, pending.size);
                vec![pending.command | 0x80, 0, pending.size as u32]
            } else {
                vec![pending.command | 0x40, RESULT_INVALID_ADDRESS]
            };
            let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "ARM11 process session unavailable while completing DSP ReadPipe",
            ))?;
            session.write_ipc_response_to_thread(pending.thread_id, &response)?;
            session
                .wake_thread_for_ipc(pending.thread_id)
                .map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
            self.pending_dsp_pipe_reads.remove(index);
            woke_any = true;
        }
        Ok(woke_any)
    }

    /// Advances one HLE DSP tick, commits shared-memory writes, mixes if on,
    /// and emits the audio-pipe or delayed sleep-completion interrupt.
    fn run_dsp_frame(&mut self) -> Result<()> {
        if self.dsp.engine.is_none() {
            return Ok(());
        }
        if let Some(session) = self.ncsd_session.as_mut() {
            // Guest-written DSP banks are cached by ARM11. Commit before the
            // DSP tick, including the deferred Sleep transition.
            for bank in [0x1FF5_0000u32, 0x1FF7_0000] {
                session.flush_process_data_cache(bank, 0x8000)?;
            }
            session.drain_write_buffer()?;
        }
        let events = self
            .dsp
            .engine
            .as_mut()
            .expect("DSP engine checked above")
            .process_frame(&self.physical_memory);
        if events.audio_pipe {
            let engine = self.dsp.engine.as_ref().expect("DSP engine retained");
            if let Some(session) = self.ncsd_session.as_mut() {
                session.invalidate_shared_backing_cache(engine.ram())?;
            }
            self.signal_dsp_pipe_event(crate::dsp::AUDIO_PIPE)?;
            self.wake_pending_dsp_pipe_reads(crate::dsp::AUDIO_PIPE)?;
        }
        if events.zero {
            self.signal_dsp_zero_event()?;
        }
        self.flush_dsp_audio_samples();
        Ok(())
    }

    /// Sends one completed DSP frame to the host queue, mixing CSND samples
    /// that were produced before this DSP output frame.
    fn flush_dsp_audio_samples(&mut self) {
        let mut samples = Vec::new();
        if let Some(engine) = self.dsp.engine.as_mut() {
            engine.take_samples(&mut samples);
        }
        if samples.is_empty() {
            return;
        }

        let audio = &mut self.csnd_audio;
        audio.dsp_samples_since_csnd_frame = audio
            .dsp_samples_since_csnd_frame
            .saturating_add(samples.len() / 2);
        for frame in samples.chunks_exact_mut(2) {
            if audio.output.len() < 2 {
                break;
            }
            frame[0] = frame[0].saturating_add(audio.output.pop_front().unwrap_or(0));
            frame[1] = frame[1].saturating_add(audio.output.pop_front().unwrap_or(0));
        }
        audio.mixed_output.extend(samples);
        let excess = audio
            .mixed_output
            .len()
            .saturating_sub(AUDIO_MAX_QUEUED_SAMPLES);
        audio.mixed_output.drain(..excess & !1);
    }

    /// Queues samples from one CSND rendering slice and advances the CSND
    /// callback counter at each complete 160-sample audio frame.
    fn queue_csnd_samples(&mut self, samples: Vec<i16>, sample_frames: u64) {
        let audio = &mut self.csnd_audio;
        audio.output.extend(samples);
        let excess = audio.output.len().saturating_sub(CSND_MAX_PENDING_SAMPLES);
        audio.output.drain(..excess & !1);

        audio.csnd_callback_pending_frames = audio
            .csnd_callback_pending_frames
            .saturating_add(usize::try_from(sample_frames).unwrap_or(usize::MAX));
        let callbacks = audio.csnd_callback_pending_frames / crate::dsp::SAMPLES_PER_FRAME;
        audio.csnd_callback_pending_frames %= crate::dsp::SAMPLES_PER_FRAME;

        for _ in 0..callbacks {
            if audio.dsp_samples_since_csnd_frame == 0 {
                audio.csnd_frames_without_dsp = audio.csnd_frames_without_dsp.saturating_add(1);
            } else {
                audio.csnd_frames_without_dsp = 0;
            }
            audio.dsp_samples_since_csnd_frame = 0;

            // Match Azahar's two-CSND-frame grace period before CSND becomes
            // the only output line while DSP is idle.
            if audio.csnd_frames_without_dsp >= 2 {
                audio.mixed_output.extend(audio.output.drain(..));
                let excess = audio
                    .mixed_output
                    .len()
                    .saturating_sub(AUDIO_MAX_QUEUED_SAMPLES);
                audio.mixed_output.drain(..excess & !1);
            }
        }
    }

    /// Moves queued interleaved stereo `i16` samples (about 32728 Hz) into `out`.
    ///
    /// Frontends call this after each frame and feed their audio device.
    pub fn take_audio_samples(&mut self, out: &mut Vec<i16>) {
        if self.azahar.is_some() {
            out.extend(self.azahar_audio_samples.drain(..));
        } else {
            out.extend(self.csnd_audio.mixed_output.drain(..));
        }
    }

    /// Output sample rate of [`System::take_audio_samples`] in Hz.
    pub const fn audio_sample_rate() -> u32 {
        32_728
    }

    /// Handles `dsp::DSP` requests.
    ///
    /// Command IDs and request/response words follow the DSP service contract.
    /// LoadComponent accepts an opaque caller-supplied component, matching the
    /// upstream HLE: firmware is not parsed, executed, authenticated or mapped
    /// into DSP RAM. Mapped-buffer bounds remain enforced by this service.
    fn dispatch_dsp_request(
        &mut self,
        request_thread: ThreadId,
        message: IpcMessage<'_>,
    ) -> Result<Vec<u32>> {
        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let ok = vec![command | 0x40, 0];
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        let mapped_buffer = |message: &IpcMessage<'_>| {
            message.translation_parameters().ok().and_then(|items| {
                items.iter().find_map(|item| match item {
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::MappedBuffer {
                        size_bytes,
                        source_address,
                        ..
                    } => Some((*size_bytes as usize, *source_address)),
                    _ => None,
                })
            })
        };
        let static_buffer = |message: &IpcMessage<'_>, buffer_index: u8| {
            message.translation_parameters().ok().and_then(|items| {
                items.iter().find_map(|item| match item {
                    crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                        buffer_index: actual_index,
                        size_bytes,
                        source_address,
                        ..
                    } if *actual_index == buffer_index => {
                        Some((*size_bytes as usize, *source_address))
                    }
                    _ => None,
                })
            })
        };
        match command >> 16 {
            0x01 => {
                self.ensure_dsp_engine()?;
                let value = self
                    .dsp
                    .engine
                    .as_ref()
                    .and_then(|engine| engine.recv_data(param(0)));
                match value {
                    Some(value) => Ok(vec![0x0001_0080, 0, u32::from(value)]),
                    None => Ok(vec![0x0001_0040, RESULT_INVALID_ENUM]),
                }
            }
            0x02 => {
                self.ensure_dsp_engine()?;
                let ready = self
                    .dsp
                    .engine
                    .as_ref()
                    .and_then(|engine| engine.recv_data_is_ready(param(0)));
                match ready {
                    Some(ready) => Ok(vec![0x0002_0080, 0, u32::from(ready)]),
                    None => Ok(vec![0x0002_0040, RESULT_INVALID_ENUM]),
                }
            }
            0x03 => Ok(ok),                      // SendData
            0x04 => Ok(vec![0x0004_0080, 0, 1]), // SendDataIsEmpty
            0x07 => Ok(ok), // HLE DSP SendSemaphore is a no-op; LLE owns firmware semaphore behavior.
            0x0C => {
                self.ensure_dsp_engine()?;
                Ok(vec![
                    0x000C_0080,
                    0,
                    crate::dsp::convert_dsp_address(param(0)),
                ])
            }
            0x0D => {
                self.ensure_dsp_engine()?;
                let pipe = param(0);
                // Azahar forwards the complete type-1 static buffer. The
                // request's size word is diagnostic metadata and does not
                // truncate the buffer passed to the DSP.
                let Some((size, address)) = static_buffer(&message, 1) else {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ENUM]);
                };
                let mut data = Vec::new();
                if data.try_reserve_exact(size).is_err() {
                    return Ok(vec![command | 0x40, RESULT_OUT_OF_MEMORY]);
                }
                data.resize(size, 0);
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if session.read_memory_bytes(address, &mut data).is_err() {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ADDRESS]);
                }
                // Azahar's public HLE contract normalizes reserved words in the
                // local IPC static-buffer copy before forwarding it to the audio engine.
                match pipe {
                    crate::dsp::AUDIO_PIPE => {
                        if data.len() < 4 {
                            return Ok(vec![command | 0x40, RESULT_INVALID_ENUM]);
                        }
                        data[2] = 0;
                        data[3] = 0;
                    }
                    crate::dsp::BINARY_PIPE => {
                        if data.len() < 8 {
                            return Ok(vec![command | 0x40, RESULT_INVALID_ENUM]);
                        }
                        data[4..8].copy_from_slice(&[1, 0, 0, 0]);
                    }
                    _ => {}
                }
                // Azahar normalizes a local copy of the IPC static buffer before
                // forwarding it to the DSP. Do not write those reserved-byte
                // changes back into the guest process's original buffer.
                let mut guest_memory = self.physical_memory.clone();
                let signal = self.dsp.engine.as_mut().is_some_and(|engine| {
                    if pipe == crate::dsp::BINARY_PIPE {
                        engine.write_binary_pipe(&data, &mut guest_memory)
                    } else {
                        engine.write_pipe(pipe, &data)
                    }
                });
                if signal {
                    self.signal_dsp_pipe_event(pipe)?;
                    self.wake_pending_dsp_pipe_reads(pipe)?;
                }
                Ok(ok)
            }
            0x0E | 0x10 => {
                self.ensure_dsp_engine()?;
                // The service parser reads this field as u16 (Azahar's
                // rp.Pop<u16>()), even though IPC words are 32 bits.
                let (pipe, size) = (param(0), param(2) as u16 as usize);
                // ReadPipe/ReadPipeIfPossible use caller TLS static-buffer slot 0.
                let Some((capacity, address)) = self
                    .ncsd_session
                    .as_mut()
                    .and_then(|session| session.current_thread_static_buffer(0))
                else {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ENUM]);
                };
                if size > capacity as usize {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ADDRESS]);
                }
                // Peek first: the guest destination must accept the entire
                // transfer before bytes are removed from the DSP pipe.
                let readable = self
                    .dsp
                    .engine
                    .as_ref()
                    .map_or(0, |engine| engine.pipe_readable(pipe));
                // Azahar's ReadPipeIfPossible is all-or-nothing: if fewer
                // bytes are available than requested, it returns an empty
                // static buffer and leaves the pipe untouched.
                if command >> 16 == 0x10 && readable < size {
                    return Ok(vec![command | 0x80, 0, 0]);
                }
                if command >> 16 == 0x0E && readable < size {
                    let session = self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                    if session.current_thread_id() != Some(request_thread) {
                        return Ok(vec![command | 0x40, RESULT_INVALID_HANDLE]);
                    }
                    if session.wait_current_thread_for_ipc().is_err() {
                        return Ok(vec![command | 0x40, RESULT_INVALID_HANDLE]);
                    }
                    self.pending_dsp_pipe_reads.push(PendingDspPipeRead {
                        thread_id: request_thread,
                        pipe,
                        command,
                        size,
                        destination: address,
                    });
                    return Ok(Vec::new());
                }
                let data = self
                    .dsp
                    .engine
                    .as_ref()
                    .map(|engine| engine.peek_pipe(pipe, size))
                    .unwrap_or_default();
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if !data.is_empty() && session.write_memory_bytes(address, &data).is_err() {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ADDRESS]);
                }
                if let Some(engine) = self.dsp.engine.as_mut() {
                    engine.consume_pipe(pipe, data.len());
                }
                // The static buffer lives in the caller's TLS; it is not echoed
                // as an IPC translation descriptor in the response.
                Ok(vec![command | 0x80, 0, data.len() as u32])
            }
            0x0F => {
                self.ensure_dsp_engine()?;
                let readable = self
                    .dsp
                    .engine
                    .as_ref()
                    .map_or(0, |engine| engine.pipe_readable(param(0)));
                Ok(vec![0x000F_0080, 0, readable as u32])
            }
            0x11 => {
                const MAX_DSP_FIRMWARE_SIZE_BYTES: usize = 4 * 1024 * 1024;
                let size = param(0) as usize;
                let Some((capacity, address)) = mapped_buffer(&message) else {
                    return Ok(vec![0x0011_0082, RESULT_INVALID_ENUM, 0]);
                };
                if size > MAX_DSP_FIRMWARE_SIZE_BYTES || size > capacity {
                    let result = if size > capacity {
                        RESULT_INVALID_ADDRESS
                    } else {
                        RESULT_INVALID_ENUM
                    };
                    let mut response =
                        vec![0x0011_0082, result, u32::from(self.dsp.component_loaded)];
                    response.extend_from_slice(message.translation_words());
                    return Ok(response);
                }
                let mut firmware = Vec::new();
                if firmware.try_reserve_exact(size).is_err() {
                    return Ok(vec![0x0011_0082, RESULT_OUT_OF_MEMORY, 0]);
                }
                firmware.resize(size, 0);
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                if session.read_memory_bytes(address, &mut firmware).is_err() {
                    let mut response = vec![
                        0x0011_0082,
                        RESULT_INVALID_ADDRESS,
                        u32::from(self.dsp.component_loaded),
                    ];
                    response.extend_from_slice(message.translation_words());
                    return Ok(response);
                }

                self.ensure_dsp_engine()?;
                self.dsp
                    .engine
                    .as_mut()
                    .ok_or(Error::Unimplemented("DSP engine is unavailable"))?
                    .load_component(&firmware, param(1) as u16, param(2) as u16);

                self.dsp.component_loaded = true;
                let mut response = vec![0x0011_0082, 0, 1];
                // Echo the component buffer's translation words.
                response.extend_from_slice(message.translation_words());
                Ok(response)
            }
            0x12 => {
                self.dsp.component_loaded = false;
                if let Some(engine) = self.dsp.engine.as_mut() {
                    engine.unload_component();
                }
                Ok(ok)
            }
            0x13 => {
                // FlushDataCache(address, size, process handle): commit guest writes
                // so the DSP reads current sample data from FCRAM.
                if let Some(session) = self.ncsd_session.as_mut() {
                    let _ = session.flush_process_data_cache(param(0), param(1));
                    session.drain_write_buffer()?;
                }
                Ok(ok)
            }
            0x14 => Ok(ok), // InvalidateDataCache: the DSP never writes FCRAM here
            0x15 => {
                let handle = message.translation_words().get(1).copied().unwrap_or(0);
                let (interrupt, channel) = (param(0), param(1));
                // Azahar's DSP service has three interrupt kinds, eight pipe
                // indices, and six event slots shared by all registrations.
                if interrupt >= 3 || channel >= 8 {
                    return Ok(vec![command | 0x40, RESULT_INVALID_ENUM]);
                }
                if handle != 0 && self.dsp.interrupt_events.len() >= 6 {
                    return Ok(vec![command | 0x40, RESULT_DSP_TOO_MANY_EVENTS]);
                }
                // Interrupt Zero/One each have one shared event handle in
                // Azahar; only Pipe has one independent handle per channel.
                let stored_channel = if interrupt == crate::dsp::INTERRUPT_PIPE {
                    channel
                } else {
                    0
                };
                self.dsp
                    .interrupt_events
                    .retain(|(i, c, _)| *i != interrupt || *c != stored_channel);
                if handle != 0 {
                    self.dsp
                        .interrupt_events
                        .push((interrupt, stored_channel, handle));
                }
                Ok(ok)
            }
            0x16 => {
                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                let event = match self.dsp.semaphore_event {
                    Some(event) => event,
                    None => {
                        let Ok(event) = session.create_event_handle(
                            crate::loader::ncsd::session::kernel::EventResetType::OneShot,
                        ) else {
                            return Ok(vec![command | 0x40, RESULT_OUT_OF_MEMORY]);
                        };
                        self.dsp.semaphore_event = Some(event);
                        event
                    }
                };
                Ok(vec![0x0016_0042, 0, 0, event])
            }
            0x17 => {
                self.dsp.semaphore_mask = param(0);
                Ok(ok)
            }
            0x1F => Ok(vec![
                0x001F_0080,
                0,
                u32::from(self.simulate_headphones_plugged),
            ]), // GetHeadphoneStatus
            0x20 => Ok(ok), // ForceHeadphoneOut is intentionally stubbed by Azahar's HLE.
            _ => Ok(self.unimplemented_command(
                "dsp::DSP",
                message.header().raw(),
                RESULT_INVALID_ENUM,
            )),
        }
    }

    /// Handles only commands registered on each PTM endpoint in Azahar.
    /// Battery/touch state is shared, while GetSystemTime belongs to ptm:gets
    /// and is deliberately rejected on ptm:u / ptm:play.
    fn dispatch_ptm_request(
        &mut self,
        service_name: &'static str,
        allow_get_system_time: bool,
        message: IpcMessage<'_>,
    ) -> Vec<u32> {
        let raw_header = message.header().raw();
        let parameters = message.normal_parameters();
        let value = match raw_header {
            0x0005_0000 => Some(self.battery_state.charging as u32), // GetAdapterState
            0x0006_0000 => Some(1), // GetShellState: open
            0x0007_0000 => Some(u32::from(self.battery_state.charge_level)), // GetBatteryLevel
            0x0008_0000 => Some(self.battery_state.charging as u32), // GetBatteryChargeState
            0x000C_0000 => Some(0), // GetTotalStepCount
            _ => None,
        };

        // GetSystemTime is registered on ptm:gets, not the other two endpoints.
        if raw_header == 0x0401_0000 && allow_get_system_time {
            const MS_1900_TO_2000: u64 = 3_155_673_600_000;
            let elapsed_ms = self
                .ncsd_session
                .as_ref()
                .map_or(0, |session| session.system_tick())
                / (ARM11_TICKS_PER_SECOND / 1000);
            let now = (self.shared_page_base_ms + elapsed_ms).saturating_sub(MS_1900_TO_2000);
            return vec![0x0401_00C0, 0, now as u32, (now >> 32) as u32];
        }

        match raw_header {
            // GetStepHistory(hours, start time, out buffer): no steps walked.
            0x000B_00C2 => {
                let parameters_valid = parameters.len() >= 3;
                if parameters_valid {
                    if let Some((size, address)) = Self::first_mapped_buffer(&message) {
                        if let Some(session) = self.ncsd_session.as_mut() {
                            if session
                                .write_memory_bytes(address, &vec![0; size.min(0x1_0000) as usize])
                                .is_err()
                            {
                                return self.unimplemented_command(service_name, raw_header, RESULT_INVALID_ADDRESS);
                            }
                        }
                    }
                } else {
                    return self.unimplemented_command(service_name, raw_header, RESULT_INVALID_ENUM);
                }
                return vec![0x000B_0040, 0];
            }
            _ => {}
        }

        match value {
            Some(value) => vec![raw_header | 0x80, 0, value],
            None => self.unimplemented_command(service_name, raw_header, RESULT_INVALID_ENUM),
        }
    }

    /// Handles the active MCU::HWC commands from Azahar's table:
    /// battery voltage, battery level and information LED pattern.
    fn dispatch_mcu_hwc_request(&mut self, message: IpcMessage<'_>) -> Vec<u32> {
        use crate::services::mcu::InfoLedPattern;

        let raw_header = message.header().raw();
        match raw_header {
            // Azahar extrapolates voltage from the coarse 5-level battery state:
            // 3.4V + (level / 5 * 0.5V) + 0.2V while charging, scaled by Vref=5V.
            0x0004_0000 => {
                let millivolts = 3_400u32
                    .saturating_add(u32::from(self.battery_state.charge_level) * 100)
                    .saturating_add(if self.battery_state.charging { 200 } else { 0 });
                let value = (millivolts * 256 / 5_000).min(u32::from(u8::MAX));
                vec![0x0004_0080, 0, value]
            }
            // HWC returns a percentage. Aceris currently models the PTM
            // charge-level buckets, mapped to Azahar's fixed-level profile.
            0x0005_0000 => {
                const LEVEL_PERCENT: [u32; 5] = [5, 10, 25, 50, 100];
                let index = usize::from(self.battery_state.charge_level.saturating_sub(1).min(4));
                vec![0x0005_0080, 0, LEVEL_PERCENT[index]]
            }
            // The HWC setter shares the same emulated MCU RTC engine as PTM.
            0x000A_0640 => {
                let parameters = message.normal_parameters();
                let mut bytes = Vec::with_capacity(parameters.len() * 4);
                for word in parameters {
                    bytes.extend_from_slice(&word.to_le_bytes());
                }
                if let Some(pattern) = InfoLedPattern::from_bytes(&bytes) {
                    self.mcu_rtc.set_pattern(pattern);
                    vec![0x000A_0040, 0]
                } else {
                    vec![0x000A_0040, RESULT_INVALID_ENUM]
                }
            }
            _ => self.unimplemented_command("mcu::HWC", raw_header, RESULT_INVALID_ENUM),
        }
    }

    /// Reads the contents of every static-buffer translate parameter of a request.
    fn apt_static_buffers(&mut self, message: &IpcMessage<'_>) -> Vec<Vec<u8>> {
        let Ok(translations) = message.translation_parameters() else {
            return Vec::new();
        };
        let mut buffers = Vec::new();
        for parameter in translations {
            if let crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                size_bytes,
                source_address,
                ..
            } = parameter
            {
                let mut data = vec![0u8; size_bytes.min(0x1000) as usize];
                if let Some(session) = self.ncsd_session.as_mut() {
                    let _ = session.read_memory_bytes(source_address, &mut data);
                }
                buffers.push(data);
            }
        }
        buffers
    }

    /// Handles `apt:U` requests: initialization, lock, notification, parameters.
    ///
    /// ReceiveParameter/GlanceParameter, sleep queries and applet switching are
    /// not implemented and answer with an error.
    fn dispatch_apt_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        const GET_LOCK_HANDLE: u32 = 0x0001_0040;
        const INITIALIZE: u32 = 0x0002_0080;
        const ENABLE: u32 = 0x0003_0040;
        const FINALIZE: u32 = 0x0004_0040;
        const IS_REGISTERED: u32 = 0x0009_0040;
        const INQUIRE_NOTIFICATION: u32 = 0x000B_0040;
        const RECEIVE_PARAMETER: u32 = 0x000D_0080;
        const GLANCE_PARAMETER: u32 = 0x000E_0080;
        const NOTIFY_TO_WAIT: u32 = 0x0043_0040;
        const APPLET_UTILITY: u32 = 0x004B_00C2;
        const CHECK_NEW_3DS: u32 = 0x0102_0000;
        const SET_APPLICATION_CPU_TIME_LIMIT: u32 = 0x004F_0080;
        const GET_APPLICATION_CPU_TIME_LIMIT: u32 = 0x0050_0040;

        let raw_header = message.header().raw();
        if self.apt.is_none() && matches!(raw_header, GET_LOCK_HANDLE | INITIALIZE) {
            let session = self
                .ncsd_session
                .as_mut()
                .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
            let created = (
                session.create_service_mutex(),
                session.create_event_handle(
                    crate::loader::ncsd::session::kernel::EventResetType::OneShot,
                ),
                session.create_event_handle(
                    crate::loader::ncsd::session::kernel::EventResetType::OneShot,
                ),
            );
            let (Ok(lock_handle), Ok(notification_event), Ok(resume_event)) = created else {
                return Ok(vec![
                    (raw_header & 0xFFFF_0000) | 0x40,
                    RESULT_OUT_OF_MEMORY,
                ]);
            };
            self.apt = Some(AptService {
                lock_handle,
                notification_event,
                resume_event,
                initialized: false,
                enabled: false,
                pending_parameter: None,
                deliver_arg: None,
                capture_buffer: Vec::new(),
                cpu_time_limit: 0,
            });
        }
        match raw_header {
            GET_LOCK_HANDLE => {
                let apt = self.apt.as_ref().expect("apt state exists");
                // result, applet attributes, APT state, handle descriptor, lock.
                Ok(vec![0x0001_00C2, 0, 0, 0, 0, apt.lock_handle])
            }
            INITIALIZE => {
                let apt = self.apt.as_mut().expect("apt state exists");
                apt.initialized = true;
                Ok(vec![
                    0x0002_0043,
                    0,
                    0x0400_0000,
                    apt.notification_event,
                    apt.resume_event,
                ])
            }
            ENABLE | FINALIZE => {
                let Some(apt) = self.apt.as_mut().filter(|apt| apt.initialized) else {
                    return Ok(vec![
                        (raw_header & 0xFFFF_0000) | 0x40,
                        RESULT_INVALID_HANDLE,
                    ]);
                };
                let enabling = raw_header == ENABLE && !apt.enabled;
                apt.enabled = raw_header == ENABLE;
                if enabling {
                    // The HOME menu side wakes the application with a first Wakeup signal.
                    apt.pending_parameter = Some(AptParameter {
                        sender_app_id: APT_APP_ID_HOME_MENU,
                        command: APT_COMMAND_WAKEUP,
                        data: Vec::new(),
                    });
                    let resume = apt.resume_event;
                    self.ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?
                        .signal_event_handle(resume)
                        .map_err(|error| {
                            Error::Io(io::Error::other(format!(
                                "APT resume signal failed: {error:?}"
                            )))
                        })?;
                }
                Ok(vec![(raw_header & 0xFFFF_0000) | 0x40, 0])
            }
            RECEIVE_PARAMETER | GLANCE_PARAMETER => {
                let Some(apt) = self.apt.as_mut().filter(|apt| apt.initialized) else {
                    return Ok(vec![
                        (raw_header & 0xFFFF_0000) | 0x40,
                        RESULT_INVALID_HANDLE,
                    ]);
                };
                let capacity = message
                    .normal_parameters()
                    .get(1)
                    .copied()
                    .unwrap_or(0)
                    .min(0x1000);
                // No parameter pending answers with the "None" signal and no data.
                let parameter = apt.pending_parameter.clone().unwrap_or(AptParameter {
                    sender_app_id: 0,
                    command: 0,
                    data: Vec::new(),
                });
                if raw_header == RECEIVE_PARAMETER {
                    apt.pending_parameter = None;
                }
                let size = parameter.data.len().min(capacity as usize);
                if size > 0 {
                    let session = self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                    // The guest's static-buffer descriptor sits 0x100 bytes into the
                    // command buffer: its second word is the output pointer.
                    let tls = session.current_tls_address().unwrap_or(0);
                    let pointer = session
                        .read_memory_u32(tls + ARM11_TLS_IPC_BUFFER_OFFSET + 0x104)
                        .unwrap_or(0);
                    if pointer == 0
                        || session
                            .write_memory_bytes(pointer, &parameter.data[..size])
                            .is_err()
                    {
                        return Ok(vec![
                            (raw_header & 0xFFFF_0000) | 0x40,
                            RESULT_INVALID_ADDRESS,
                        ]);
                    }
                }
                let handle_descriptor = if raw_header == RECEIVE_PARAMETER {
                    0x10
                } else {
                    0
                };
                Ok(vec![
                    (raw_header & 0xFFFF_0000) | 0x104,
                    0,
                    parameter.sender_app_id,
                    parameter.command,
                    size as u32,
                    handle_descriptor,
                    0,
                    ((size as u32) << 14) | 2,
                    0,
                ])
            }
            NOTIFY_TO_WAIT => Ok(vec![0x0043_0040, 0]),
            // AppletUtility(utility id, input size, output size, input buffer):
            // the utility ids are not documented well enough to model, so the
            // call succeeds and the output buffer is left untouched.
            // AppletUtility(command, input size, output size, input buffer):
            // returns the kernel result, the utility result and an output
            // buffer. Command 6 (TryLockTransition) reports success.
            APPLET_UTILITY => {
                let parameters = message.normal_parameters();
                let command = parameters.first().copied().unwrap_or(0);
                let output_size = parameters.get(2).copied().unwrap_or(0).min(0x1000) as usize;
                let mut out = vec![0u8; output_size];
                if command == 6 && output_size > 0 {
                    out[0] = 1;
                }
                match self.reply_static_buffer(0, &out) {
                    Some((descriptor, address)) => Ok(vec![0x004B_0082, 0, 0, descriptor, address]),
                    None => Ok(vec![0x004B_0040, 0]),
                }
            }
            // CheckNew3DS: this HLE presents an Old 3DS (see config memory).
            CHECK_NEW_3DS => Ok(vec![0x0102_0080, 0, 0]),
            SET_APPLICATION_CPU_TIME_LIMIT => {
                let apt = self.apt.as_mut().expect("apt state exists");
                apt.cpu_time_limit = message.normal_parameters().get(1).copied().unwrap_or(0);
                Ok(vec![0x004F_0040, 0])
            }
            GET_APPLICATION_CPU_TIME_LIMIT => {
                let apt = self.apt.as_ref().expect("apt state exists");
                Ok(vec![0x0050_0080, 0, apt.cpu_time_limit])
            }
            IS_REGISTERED => Ok(vec![0x0009_0080, 0, 1]),
            INQUIRE_NOTIFICATION => Ok(vec![0x000B_0080, 0, 0]),
            // GetAppletManInfo(position): position, requested applet, HOME menu,
            // active applet.
            0x0005_0040 => Ok(vec![
                0x0005_0140,
                0,
                message.normal_parameters().first().copied().unwrap_or(0) & 0xFF,
                APT_APP_ID_APPLICATION,
                APT_APP_ID_HOME_MENU,
                APT_APP_ID_APPLICATION,
            ]),
            // GetAppletInfo(app id): title id, media type, registered, loaded,
            // attributes. Only the application and HOME menu exist.
            0x0006_0040 => {
                let app_id = message.normal_parameters().first().copied().unwrap_or(0);
                let title_id = match app_id {
                    APT_APP_ID_APPLICATION => self
                        .game_identity
                        .map(|identity| identity.title_id())
                        .unwrap_or(0),
                    APT_APP_ID_HOME_MENU => 0x0004_0030_0000_8202,
                    _ => return Ok(vec![0x0006_0040, RESULT_APT_APPLET_NOT_FOUND]),
                };
                Ok(vec![
                    0x0006_01C0,
                    0,
                    title_id as u32,
                    (title_id >> 32) as u32,
                    u32::from(app_id == APT_APP_ID_APPLICATION) * 2, // game card / NAND
                    1,
                    1,
                    0,
                ])
            }
            // SendParameter: there are no other applets to receive it.
            0x000C_0104 => Ok(vec![0x000C_0040, 0]),
            // CancelParameter(check sender, sender, check receiver, receiver).
            0x000F_0100 => {
                let cancelled = self
                    .apt
                    .as_mut()
                    .and_then(|apt| apt.pending_parameter.take())
                    .is_some();
                Ok(vec![0x000F_0080, 0, u32::from(cancelled)])
            }
            // PreloadLibraryApplet / PrepareToStartLibraryApplet /
            // FinishPreloadingLibraryApplet / PrepareToStartSystemApplet.
            0x0016_0040 | 0x0017_0040 | 0x0018_0040 | 0x0019_0040 => {
                Ok(vec![(raw_header & 0xFFFF_0000) | 0x40, 0])
            }
            // StartLibraryApplet(app id, size, handle, input buffer). Library
            // applets (keyboard, Mii selector, error display) are not emulated:
            // the applet is reported as cancelled right away and its input is
            // echoed back, so callers resume instead of waiting forever.
            0x001E_0084 => {
                let parameters = message.normal_parameters();
                let app_id = parameters.first().copied().unwrap_or(0);
                let size = parameters.get(1).copied().unwrap_or(0).min(0x1000) as usize;
                let mut data = vec![0; size];
                if size > 0 {
                    let address = match message.translation_parameters() {
                        Ok(translations) => translations.iter().find_map(|parameter| match parameter {
                            crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                                source_address,
                                ..
                            } => Some(*source_address),
                            _ => None,
                        }),
                        Err(_) => None,
                    };
                    if let (Some(address), Some(session)) = (address, self.ncsd_session.as_mut()) {
                        let _ = session.read_memory_bytes(address, &mut data);
                    }
                }
                self.unhandled
                    .insert(format!("APT library applet {app_id:#05X} (cancelled)"));
                let Some(apt) = self.apt.as_mut() else {
                    return Ok(vec![0x001E_0040, RESULT_INVALID_HANDLE]);
                };
                apt.pending_parameter = Some(AptParameter {
                    sender_app_id: app_id,
                    command: APT_COMMAND_WAKEUP_BY_CANCEL,
                    data,
                });
                let resume = apt.resume_event;
                if let Some(session) = self.ncsd_session.as_mut() {
                    let _ = session.signal_event_handle(resume);
                }
                Ok(vec![0x001E_0040, 0])
            }
            // PrepareToJumpToHomeMenu / JumpToHomeMenu: stay in the application.
            0x002B_0000 => Ok(vec![0x002B_0040, 0]),
            0x002C_0044 => Ok(vec![0x002C_0040, 0]),
            // ReplySleepQuery(app id, reply) / ReplySleepNotificationComplete.
            0x003E_0080 => Ok(vec![0x003E_0040, 0]),
            0x003F_0040 => Ok(vec![0x003F_0040, 0]),
            // GetStartupArgument(size, type): no argument was passed.
            0x0051_0080 => Ok(vec![0x0051_0042, 0, 0, 2, 0]),
            // CountRegisteredApplet: no other applet is registered.
            _ if raw_header >> 16 == 0x08 => Ok(vec![0x0008_0080, 0, 0]),
            // SendDspSleep / SendDspWakeUp (sleep-mode DSP handshake): accepted.
            _ if matches!(raw_header >> 16, 0x3C | 0x3D) => {
                Ok(vec![raw_header & 0xFFFF_0000 | 0x40, 0])
            }
            // CancelLibraryApplet: nothing to cancel.
            _ if raw_header >> 16 == 0x3B => Ok(vec![0x003B_0080, 0, 0]),
            // LoadSysMenuArg / StoreSysMenuArg, PrepareToDoApplicationJump,
            // DoApplicationJump, Reboot: accepted; no title switch is performed.
            _ if matches!(raw_header >> 16, 0x36 | 0x37 | 0x31 | 0x32 | 0x49) => {
                Ok(vec![raw_header & 0xFFFF_0000 | 0x40, 0])
            }
            // Set/GetScreenCapPostPermission.
            0x0055_0040 => Ok(vec![0x0055_0040, 0]),
            0x0056_0000 => Ok(vec![0x0056_0080, 0, 0]),
            // GetProgramID(process handle).
            0x0058_0002 => {
                let title_id = self
                    .game_identity
                    .map(|identity| identity.title_id())
                    .unwrap_or(0);
                Ok(vec![
                    0x0058_00C0,
                    0,
                    title_id as u32,
                    (title_id >> 32) as u32,
                ])
            }
            // GetSharedFont: (address, copy-handle descriptor, memory block).
            0x0044_0000 => match self.map_shared_font() {
                Ok(handle) => Ok(vec![
                    0x0044_00C2,
                    0,
                    crate::services::shared_font::SHARED_FONT_ADDRESS,
                    0,
                    handle,
                ]),
                Err(reason) => {
                    self.unhandled
                        .insert(format!("APT GetSharedFont: {reason}"));
                    Ok(vec![0x0044_0040, RESULT_APT_SHARED_FONT_MISSING])
                }
            },
            // GetTargetPlatform: 0 = Old 3DS.
            0x0101_0000 => Ok(vec![0x0101_0080, 0, 0]),
            // GetApplicationRunningMode: Old 3DS memory layout.
            0x0103_0000 => Ok(vec![0x0103_0080, 0, 0]),
            // IsStandardMemoryLayout.
            0x0104_0000 => Ok(vec![0x0104_0080, 0, 1]),
            // CancelApplication / OrderToCloseApplication /
            // PrepareToCloseApplication / CloseApplication: acknowledged; the
            // frontend ends the session when the user quits.
            0x001D_0000 | 0x0021_0000 | 0x0022_0040 => {
                Ok(vec![(raw_header & 0xFFFF_0000) | 0x40, 0])
            }
            _ if raw_header >> 16 == 0x0027 => Ok(vec![0x0027_0040, 0]),
            // PrepareToDoApplicationJump / DoApplicationJump: there is no other
            // title to start, so the request is accepted and ignored.
            _ if matches!(raw_header >> 16, 0x0031 | 0x0032) => {
                Ok(vec![(raw_header & 0xFFFF_0000) | 0x40, 0])
            }
            // GetProgramIdOnApplicationJump: current title, media, next title, media.
            0x0033_0000 => {
                let title_id = self
                    .game_identity
                    .map(|identity| identity.title_id())
                    .unwrap_or(0);
                Ok(vec![
                    0x0033_01C0,
                    0,
                    title_id as u32,
                    (title_id >> 32) as u32,
                    2,
                    0,
                    0,
                    0,
                ])
            }
            // SendDeliverArg(param size, hmac size, param buffer, hmac buffer).
            _ if raw_header >> 16 == 0x0034 => {
                let buffers = self.apt_static_buffers(&message);
                if let Some(apt) = self.apt.as_mut() {
                    let mut buffers = buffers.into_iter();
                    apt.deliver_arg = Some((
                        buffers.next().unwrap_or_default(),
                        buffers.next().unwrap_or_default(),
                    ));
                }
                Ok(vec![0x0034_0040, 0])
            }
            // ReceiveDeliverArg(param size, hmac size): source program id, flag, buffers.
            0x0035_0080 => {
                let parameters = message.normal_parameters();
                let param_size = parameters.first().copied().unwrap_or(0).min(0x1000) as usize;
                let hmac_size = parameters.get(1).copied().unwrap_or(0).min(0x20) as usize;
                let (mut param, mut hmac) = self
                    .apt
                    .as_mut()
                    .and_then(|apt| apt.deliver_arg.take())
                    .unwrap_or_default();
                param.resize(param_size, 0);
                hmac.resize(hmac_size, 0);
                let first = self.reply_static_buffer(0, &param);
                let second = self.reply_static_buffer(1, &hmac);
                match (first, second) {
                    (Some((d0, a0)), Some((d1, a1))) => {
                        Ok(vec![0x0035_0104, 0, 0, 0, 1, d0, a0, d1, a1])
                    }
                    _ => Ok(vec![0x0035_0040, RESULT_INVALID_HANDLE]),
                }
            }
            // SendCaptureBufferInfo(size, buffer).
            _ if raw_header >> 16 == 0x0040 => {
                let buffers = self.apt_static_buffers(&message);
                if let Some(apt) = self.apt.as_mut() {
                    apt.capture_buffer = buffers.into_iter().next().unwrap_or_default();
                }
                Ok(vec![0x0040_0040, 0])
            }
            // ReceiveCaptureBufferInfo(size) / GetCaptureInfo(size): real size + buffer.
            _ if matches!(raw_header >> 16, 0x0041 | 0x004A) => {
                let size = message
                    .normal_parameters()
                    .first()
                    .copied()
                    .unwrap_or(0)
                    .min(0x1000);
                let mut data = self
                    .apt
                    .as_ref()
                    .map(|apt| apt.capture_buffer.clone())
                    .unwrap_or_default();
                let real = (data.len() as u32).min(size);
                data.resize(size as usize, 0);
                let command = raw_header & 0xFFFF_0000;
                match self.reply_static_buffer(0, &data) {
                    Some((descriptor, address)) => {
                        Ok(vec![command | 0x82, 0, real, descriptor, address])
                    }
                    None => Ok(vec![command | 0x40, RESULT_INVALID_HANDLE]),
                }
            }
            // IsTitleAllowed(title id, media type): everything is allowed.
            _ if raw_header >> 16 == 0x0105 => Ok(vec![0x0105_0080, 0, 1]),
            _ => Ok(self.unimplemented_command("APT", message.header().raw(), RESULT_INVALID_ENUM)),
        }
    }

    /// Handles `csnd:SND` requests.
    ///
    /// Command IDs and word layouts follow 3dbrew "CSND Services" and libctru's
    /// `csnd.c`; the command block itself is interpreted by [`crate::csnd`].
    /// Not verified on hardware.
    fn dispatch_csnd_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        /// 0xC8A0B7FF: CSND, invalid state.
        const RESULT_CSND_INVALID_STATE: u32 = 0xC8A0_B7FF;
        /// 0xE0E3FFF6: common, invalid pointer.
        const RESULT_CSND_INVALID_ADDRESS: u32 = 0xE0E3_FFF6;

        let raw_header = message.header().raw();
        let command = raw_header & 0xFFFF_0000;
        let ok = vec![command | 0x40, 0];
        let parameters = message.normal_parameters();
        let param = |index: usize| parameters.get(index).copied().unwrap_or(0);
        match command {
            0x0001_0000 => {
                // Initialize(size, master, channel, capture, direct-sound offsets).
                if self.csnd.memory_handle.is_none() {
                    let Some(size) = csnd_shared_memory_size(param(0)) else {
                        return Ok(vec![0x0001_0040, RESULT_OUT_OF_MEMORY]);
                    };
                    let session = self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                    let Ok(memory) = session.create_memory_block(size, 3, 3) else {
                        return Ok(vec![0x0001_0040, RESULT_OUT_OF_MEMORY]);
                    };
                    let Ok(mutex) = session.create_service_mutex() else {
                        return Ok(vec![0x0001_0040, RESULT_OUT_OF_MEMORY]);
                    };
                    self.csnd.backing = session.memory_block_backing(memory).ok();
                    self.csnd.memory_handle = Some(memory);
                    self.csnd.mutex_handle = Some(mutex);
                }
                let layout = &mut self.csnd.layout;
                layout.master_state_offset = param(1);
                layout.channel_state_offset = param(2);
                layout.capture_state_offset = param(3);
                layout.direct_sound_offset = param(4);
                let (mutex, memory) = (
                    self.csnd.mutex_handle.unwrap_or(0),
                    self.csnd.memory_handle.unwrap_or(0),
                );
                Ok(vec![0x0001_0042, 0, 0x0400_0000, mutex, memory])
            }
            0x0002_0000 => {
                // Shutdown: the guest closes the handles it was given, so the
                // next Initialize must create fresh ones. Channels keep playing
                // and stay acquired.
                let layout = self.csnd.layout;
                let captures = self.csnd.capture_units_in_use;
                self.csnd = CsndService::default();
                self.csnd.layout.channel_mask = layout.channel_mask;
                self.csnd.layout.capture_mask = layout.capture_mask;
                self.csnd.capture_units_in_use = captures;
                Ok(ok)
            }
            0x0003_0000 => {
                let Some(backing) = self.csnd.backing.clone() else {
                    return Ok(vec![0x0003_0040, RESULT_CSND_INVALID_STATE]);
                };
                self.execute_csnd_commands(&backing, param(0))?;
                Ok(ok)
            }
            0x0005_0000 => {
                self.csnd.layout.channel_mask = crate::csnd::APPLICATION_CHANNEL_MASK;
                Ok(vec![0x0005_0080, 0, crate::csnd::APPLICATION_CHANNEL_MASK])
            }
            0x0006_0000 => {
                self.csnd.layout.channel_mask = 0;
                Ok(ok)
            }
            0x0007_0000 => {
                let Some(unit) = self.csnd.capture_units_in_use.iter().position(|used| !used)
                else {
                    return Ok(vec![0x0007_0080, RESULT_CSND_INVALID_STATE, u32::MAX]);
                };
                self.csnd.capture_units_in_use[unit] = true;
                self.csnd.layout.capture_mask |= 1 << unit;
                Ok(vec![0x0007_0080, 0, unit as u32])
            }
            0x0008_0000 => {
                let unit = param(0) as usize;
                if unit >= crate::csnd::CAPTURE_UNIT_COUNT
                    || self.csnd.layout.capture_mask & (1 << unit) == 0
                {
                    return Ok(vec![0x0008_0040, RESULT_CSND_INVALID_STATE]);
                }
                self.csnd.capture_units_in_use[unit] = false;
                self.csnd.layout.capture_mask &= !(1 << unit);
                Ok(ok)
            }
            0x0009_0000..=0x000B_0000 => {
                // Flush / Store / Invalidate data cache over a sample buffer.
                let (address, size) = (param(0), param(1));
                let end = u64::from(address) + u64::from(size);
                let within = |low: u64, high: u64| low <= u64::from(address) && end <= high;
                if !(within(0x1400_0000, 0x1C00_0000) || within(0x3000_0000, 0x4000_0000)) {
                    return Ok(vec![command | 0x40, RESULT_CSND_INVALID_ADDRESS]);
                }
                if let Some(session) = self.ncsd_session.as_mut() {
                    let _ = match command {
                        0x0009_0000 => session.flush_process_data_cache(address, size),
                        0x000A_0000 => session.store_process_data_cache(address, size),
                        _ => session.invalidate_process_data_cache(address, size),
                    };
                    let _ = session.drain_write_buffer();
                }
                Ok(ok)
            }
            0x000C_0000 => {
                self.csnd_audio.unit.reset_channels();
                Ok(ok)
            }
            _ => Ok(self.unimplemented_command(
                "csnd:SND",
                message.header().raw(),
                RESULT_INVALID_COMMAND,
            )),
        }
    }

    /// Runs one CSND command list from the shared block: commits the guest's
    /// cached writes, interprets the list and publishes the results back.
    fn execute_csnd_commands(
        &mut self,
        backing: &crate::loader::ncsd::process::SharedMemoryBacking,
        first_offset: u32,
    ) -> Result<()> {
        let Some(length) = backing.len() else {
            return Ok(());
        };
        if let Some(session) = self.ncsd_session.as_mut() {
            let _ = session.flush_shared_backing_cache(backing);
            let _ = session.drain_write_buffer();
        }
        let mut block = vec![0u8; length];
        if !backing.read_bytes(0, &mut block) {
            return Ok(());
        }
        // Sample data written just before the commands must be visible to the
        // channels' DMA; libctru expects the application to flush it, but the
        // write buffer is drained here as the hardware DMA would observe it.
        self.csnd_audio
            .unit
            .execute_command_list(&mut block, first_offset, &self.csnd.layout);
        backing.write_bytes(0, &block);
        if let Some(session) = self.ncsd_session.as_mut() {
            let _ = session.invalidate_shared_backing_cache(backing);
        }
        Ok(())
    }

    /// Selects fast direct memory (`true`) or the precise ARM11 D-cache and
    /// write-buffer model (`false`, the default). Fast memory is how
    /// Citra/Azahar and PPSSPP treat guest RAM; it is an opt-in performance
    /// option because cache-incoherent behaviour is no longer modelled.
    pub fn set_fast_memory(&mut self, enabled: bool) -> Result<()> {
        self.fast_memory = enabled;
        self.apply_memory_mode()
    }

    /// Whether fast direct memory is selected.
    pub fn fast_memory(&self) -> bool {
        self.fast_memory
    }

    /// Selects the precise cache model; shorthand for `set_fast_memory(!precise)`.
    pub fn set_precise_memory(&mut self, precise: bool) -> Result<()> {
        self.set_fast_memory(!precise)
    }

    fn apply_memory_mode(&mut self) -> Result<()> {
        let fast = self.fast_memory;
        if let Some(session) = self.ncsd_session.as_mut() {
            session.set_fast_memory(fast)?;
        }
        Ok(())
    }

    /// Renders CSND output for `elapsed_ns` of virtual time.
    fn run_csnd(&mut self, elapsed_ns: u64) {
        let rendered = {
            let audio = &mut self.csnd_audio;
            if !audio.unit.is_active() {
                audio.pending_ns = 0;
                return;
            }
            audio.pending_ns = audio.pending_ns.saturating_add(elapsed_ns);
            let frames = (audio.pending_ns as f64 * crate::dsp::SAMPLE_RATE_HZ / 1e9) as u64;
            if frames == 0 {
                return;
            }
            audio.pending_ns -= (frames as f64 * 1e9 / crate::dsp::SAMPLE_RATE_HZ) as u64;
            let mut samples = vec![0i16; frames as usize * 2];
            audio.unit.render(&self.physical_memory, &mut samples);
            (samples, frames)
        };
        self.queue_csnd_samples(rendered.0, rendered.1);
    }

    /// Handles `hid:USER` requests (public 3dbrew command IDs; not hardware-verified).
    fn dispatch_hid_request(&mut self, message: IpcMessage<'_>) -> Result<Vec<u32>> {
        const GET_IPC_HANDLES: u32 = 0x000A_0000;
        const ENABLE_ACCELEROMETER: u32 = 0x0011_0000;
        const DISABLE_ACCELEROMETER: u32 = 0x0012_0000;
        const ENABLE_GYROSCOPE: u32 = 0x0013_0000;
        const DISABLE_GYROSCOPE: u32 = 0x0014_0000;
        const GET_GYROSCOPE_RAW_TO_DPS: u32 = 0x0015_0000;

        let raw_header = message.header().raw();
        match raw_header {
            GET_IPC_HANDLES => {
                if self.hid.is_none() {
                    let session = self
                        .ncsd_session
                        .as_mut()
                        .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                    let memory_handle =
                        match session.create_memory_block(HID_SHARED_MEMORY_BLOCK_SIZE, 3, 1) {
                            Ok(handle) => handle,
                            Err(_) => return Ok(vec![0x000A_0040, RESULT_OUT_OF_MEMORY]),
                        };
                    let backing = match session.memory_block_backing(memory_handle) {
                        Ok(backing) => backing,
                        Err(_) => return Ok(vec![0x000A_0040, RESULT_INVALID_HANDLE]),
                    };
                    let mut events = [0u32; HID_EVENT_COUNT];
                    for slot in &mut events {
                        *slot = match session.create_event_handle(
                            crate::loader::ncsd::session::kernel::EventResetType::OneShot,
                        ) {
                            Ok(handle) => handle,
                            Err(_) => return Ok(vec![0x000A_0040, RESULT_OUT_OF_MEMORY]),
                        };
                    }
                    self.hid = Some(HidService {
                        memory: HidSharedMemory::new(),
                        backing,
                        memory_handle,
                        events,
                    });
                    // Publish a first sample so the guest never reads an empty ring.
                    self.update_hid(false)?;
                }
                let hid = self.hid.as_ref().expect("hid state was just created");
                let mut response = vec![0x000A_0047, 0, 0x1400_0000, hid.memory_handle];
                response.extend_from_slice(&hid.events);
                Ok(response)
            }
            ENABLE_ACCELEROMETER | DISABLE_ACCELEROMETER | ENABLE_GYROSCOPE | DISABLE_GYROSCOPE => {
                Ok(vec![(raw_header & 0xFFFF_0000) | 0x40, 0])
            }
            GET_GYROSCOPE_RAW_TO_DPS => Ok(vec![0x0015_0080, 0, 14.375f32.to_bits()]),
            // GetGyroscopeLowCalibrateParam: per axis {zero, +scale, -scale} as s16.
            0x0016_0000 => {
                let mut bytes = Vec::with_capacity(20);
                for _ in 0..3 {
                    for value in [0i16, 6700, -6700] {
                        bytes.extend_from_slice(&value.to_le_bytes());
                    }
                }
                bytes.resize(20, 0);
                let mut reply = vec![0x0016_0180, 0];
                reply.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
                );
                Ok(reply)
            }
            // GetSoundVolume: volume slider at maximum (0x3F).
            0x0017_0000 => Ok(vec![0x0017_0080, 0, 0x3F]),
            _ => Ok(self.unimplemented_command("hid", message.header().raw(), RESULT_INVALID_ENUM)),
        }
    }

    /// Appends one ZL/ZR/C-stick entry to the `ir:rst` ring and signals its
    /// update event, once the guest has initialized the service.
    fn update_ir_rst(&mut self) -> Result<()> {
        let (Some(state), Some(session)) = (self.ir_rst.as_mut(), self.ncsd_session.as_mut())
        else {
            return Ok(());
        };
        if !state.running {
            return Ok(());
        }
        let held = self.input.snapshot_held();
        state
            .memory
            .update(held, self.input.c_stick(), session.system_tick());
        if state.backing.write_bytes(0, state.memory.image()) {
            session.invalidate_shared_backing_cache(&state.backing)?;
            // A guest that closed its event copy simply stops being notified.
            let _ = session.signal_event_handle(state.event);
        }
        Ok(())
    }

    /// Samples host input into the HID shared memory and optionally signals
    /// the pad events. Does nothing until the guest has requested the handles.
    fn update_hid(&mut self, signal: bool) -> Result<()> {
        let (Some(hid), Some(session)) = (self.hid.as_mut(), self.ncsd_session.as_mut()) else {
            return Ok(());
        };
        let snapshot = self.input.snapshot();
        hid.memory.update(&snapshot, session.system_tick());
        if !hid.backing.write_bytes(0, hid.memory.image()) {
            return Err(Error::Io(io::Error::other(
                "HID shared memory could not be updated",
            )));
        }
        session.invalidate_shared_backing_cache(&hid.backing)?;
        if signal {
            for index in [hid_event::PAD0, hid_event::PAD1] {
                match session.signal_event_handle(hid.events[index]) {
                    Ok(()) => {}
                    // The guest closed its copy of the event (for example in
                    // hidExit); the service has nothing left to signal.
                    Err(KernelHandleError::InvalidHandle) => {}
                    Err(error) => {
                        return Err(Error::Io(io::Error::other(format!(
                            "HID event signal failed: {error:?}"
                        ))));
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// Applies a SetBufferSwap request: `[screen, active, left, right, stride,
    /// format, select, unused]`. Returns the IPC result code.
    fn gsp_set_buffer_swap(&mut self, words: &[u32]) -> u32 {
        let [screen, active, left, right, stride, format, select, ..] = *words else {
            eprintln!("SetBufferSwap short words={words:x?}");
            return RESULT_INVALID_ENUM;
        };
        let panel = match screen {
            0 => LcdPanel::Top,
            1 => LcdPanel::Bottom,
            _ => return RESULT_INVALID_ENUM,
        };
        if active > 1 || (format & 0x7) > 4 {
            return RESULT_INVALID_ENUM;
        }
        let info = PendingGspFramebufferInfo {
            panel,
            flags_address: 0,
            cleared_flags: 0,
            active_buffer: active,
            left_address: left,
            right_address: right,
            stride,
            format,
            status: select,
        };
        match self
            .resolve_gsp_framebuffer_info(info)
            .and_then(|resolved| self.apply_gsp_framebuffer_info(resolved))
        {
            Ok(()) => {
                if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                    eprintln!("SetBufferSwap ok words={words:x?}");
                }
                0
            }
            Err(error) => {
                eprintln!("SetBufferSwap rejected: {error:?} words={words:x?}");
                RESULT_INVALID_ENUM
            }
        }
    }

    /// Reads and caches the framebuffer metadata selected by the active GSP
    /// client's two-entry shared-memory update rings.
    ///
    /// This follows Azahar's GetFrameBufferInfo cache behavior: a panel's cache
    /// changes only when its is_dirty bit is set, and only that bit is cleared.
    /// Framebuffer guest addresses are returned verbatim; physical translation
    /// is reserved for the LCD scanout path.
    fn import_gsp_display_capture_info(
        &mut self,
    ) -> std::result::Result<[GspDisplayCaptureInfo; 2], GspGxCommandQueueError> {
        let Some(client_id) = self.gsp_service.rendering_right_owner() else {
            return Ok(self.gsp_display_capture_info);
        };
        let Some(registration) = self.gsp_service.client_registration(client_id) else {
            return Ok(self.gsp_display_capture_info);
        };
        let shared_memory_base = registration.shared_memory_base();

        let top = self.read_gsp_display_capture_info_for_panel(
            shared_memory_base,
            client_id,
            LcdPanel::Top,
        )?;
        let bottom = self.read_gsp_display_capture_info_for_panel(
            shared_memory_base,
            client_id,
            LcdPanel::Bottom,
        )?;

        // Read both panels before clearing either dirty bit, so a bad second
        // panel cannot partially advance the cached capture metadata.
        for pending in [top, bottom].into_iter().flatten() {
            self.ncsd_session
                .as_mut()
                .ok_or_else(|| Self::framebuffer_info_error("ARM11 process session is unavailable"))?
                .write_memory_bytes(pending.flags_address, &[pending.cleared_flags])
                .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        }

        if let Some(pending) = top {
            self.gsp_display_capture_info[0] = pending.info;
            self.gsp_force_buffer_swap[0] = true;
        }
        if let Some(pending) = bottom {
            self.gsp_display_capture_info[1] = pending.info;
            self.gsp_force_buffer_swap[1] = true;
        }
        Ok(self.gsp_display_capture_info)
    }

    /// Applies one imported framebuffer descriptor at its next VBlank boundary.
    fn apply_gsp_capture_info_swap(
        &mut self,
        panel: LcdPanel,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let index = match panel {
            LcdPanel::Top => 0,
            LcdPanel::Bottom => 1,
        };
        if !self.gsp_force_buffer_swap[index] {
            return Ok(());
        }
        let capture = self.gsp_display_capture_info[index];
        let pending = PendingGspFramebufferInfo {
            panel,
            flags_address: 0,
            cleared_flags: 0,
            active_buffer: capture.active_buffer,
            left_address: capture.address_left,
            right_address: capture.address_right,
            stride: capture.stride,
            format: capture.format,
            status: capture.status,
        };
        let resolved = self.resolve_gsp_framebuffer_info(pending)?;
        self.apply_gsp_framebuffer_info(resolved)?;
        self.gsp_force_buffer_swap[index] = false;
        Ok(())
    }

    /// Reads the active metadata entry without imposing scanout-specific format
    /// or address constraints. ImportDisplayCaptureInfo reports guest metadata;
    /// the actual LCD path performs physical-range and format validation later.
    fn read_gsp_display_capture_info_for_panel(
        &mut self,
        shared_memory_base: u32,
        client_id: u8,
        panel: LcdPanel,
    ) -> std::result::Result<Option<PendingGspDisplayCaptureInfo>, GspGxCommandQueueError> {
        if client_id >= crate::gpu::GSP_INTERRUPT_QUEUE_CLIENT_COUNT {
            return Err(Self::framebuffer_info_error(format!(
                "invalid client slot {client_id}"
            )));
        }
        let panel_offset = match panel {
            LcdPanel::Top => GSP_TOP_FRAMEBUFFER_INFO_OFFSET,
            LcdPanel::Bottom => GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET,
        };
        let client_offset = u32::from(client_id)
            .checked_mul(GSP_FRAMEBUFFER_INFO_CLIENT_STRIDE)
            .ok_or_else(|| Self::framebuffer_info_error("client offset overflowed"))?;
        let info_address = shared_memory_base
            .checked_add(panel_offset)
            .and_then(|address| address.checked_add(client_offset))
            .ok_or_else(|| Self::framebuffer_info_error("header address overflowed"))?;

        let mut header = [0u8; GSP_FRAMEBUFFER_INFO_HEADER_SIZE as usize];
        self.ncsd_session
            .as_mut()
            .ok_or_else(|| Self::framebuffer_info_error("ARM11 process session is unavailable"))?
            .read_memory_bytes(info_address, &mut header)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        if header[1] & GSP_FRAMEBUFFER_INFO_NEW_DATA == 0 {
            return Ok(None);
        }

        // Azahar selects the active slot with index & 1 rather than rejecting
        // other high bits in the byte.
        let entry_index = u32::from(header[0] & 1);
        let entry_offset = GSP_FRAMEBUFFER_INFO_HEADER_SIZE
            .checked_add(entry_index * GSP_FRAMEBUFFER_INFO_ENTRY_SIZE)
            .ok_or_else(|| Self::framebuffer_info_error("entry offset overflowed"))?;
        let entry_address = info_address
            .checked_add(entry_offset)
            .ok_or_else(|| Self::framebuffer_info_error("entry address overflowed"))?;
        let mut entry = [0u8; GSP_FRAMEBUFFER_INFO_ENTRY_SIZE as usize];
        self.ncsd_session
            .as_mut()
            .ok_or_else(|| Self::framebuffer_info_error("ARM11 process session is unavailable"))?
            .read_memory_bytes(entry_address, &mut entry)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;

        let word = |index: usize| {
            u32::from_le_bytes(
                entry[index * 4..index * 4 + 4]
                    .try_into()
                    .expect("capture-info entry contains complete u32 words"),
            )
        };
        let flags_address = info_address
            .checked_add(1)
            .ok_or_else(|| Self::framebuffer_info_error("flags address overflowed"))?;
        Ok(Some(PendingGspDisplayCaptureInfo {
            info: GspDisplayCaptureInfo {
                active_buffer: word(0),
                address_left: word(1),
                address_right: word(2),
                format: word(4),
                stride: word(3),
                status: word(5),
            },
            flags_address,
            cleared_flags: header[1] & !GSP_FRAMEBUFFER_INFO_NEW_DATA,
        }))
    }

    /// GSP register and configuration commands that are not part of the GX
    /// queue: WriteHWRegs (0x0001), WriteHWRegsWithMask (0x0002),
    /// WriteHWRegRepeat (0x0003), ReadHWRegs (0x0004) and accepted settings
    /// (0x0010, 0x0018, 0x0019, 0x001A, 0x001C, 0x001E, 0x001F). Command IDs
    /// and error codes follow public 3dbrew tables; register writes are stored
    /// and read back but do not yet drive LCD/transfer side effects.
    fn dispatch_gsp_register_request(
        &mut self,
        request_thread: ThreadId,
        client_id: Option<u8>,
        flags: u32,
        message: IpcMessage<'_>,
    ) -> Result<Option<Vec<u32>>> {
        const ERR_REGS_OUT_OF_RANGE_OR_MISALIGNED: u32 = 0xE0E0_2A01;
        const ERR_REGS_MISALIGNED: u32 = 0xE0E0_2BF2;
        const ERR_REGS_INVALID_SIZE: u32 = 0xE0E0_2BEC;
        const REGISTER_SPACE: u32 = 0x0042_0000;
        const MAX_TRANSFER: u32 = 0x80;

        let header = message.header().raw();
        let command = header >> 16;
        let reply = |code: u32| vec![(header & 0xFFFF_0000) | 0x40, code];
        let validate = |offset: u32, size: u32| -> std::result::Result<(), u32> {
            if offset & 3 != 0 || size & 3 != 0 {
                return Err(ERR_REGS_MISALIGNED);
            }
            if size == 0 || size > MAX_TRANSFER {
                return Err(ERR_REGS_INVALID_SIZE);
            }
            if offset >= REGISTER_SPACE || offset + size > REGISTER_SPACE {
                return Err(ERR_REGS_OUT_OF_RANGE_OR_MISALIGNED);
            }
            Ok(())
        };
        match command {
            0x0001..=0x0003 => {
                let parameters = message.normal_parameters();
                let (Some(&offset), Some(&size)) = (parameters.first(), parameters.get(1)) else {
                    return Ok(Some(reply(RESULT_INVALID_ENUM)));
                };
                if let Err(code) = validate(offset, size) {
                    return Ok(Some(reply(code)));
                }
                let buffers: Vec<u32> = match message.translation_parameters() {
                    Ok(translations) => translations
                        .iter()
                        .filter_map(|parameter| match parameter {
                            crate::loader::ncsd::session::ipc::IpcTranslationParameter::StaticBuffer {
                                source_address,
                                ..
                            } => Some(*source_address),
                            _ => None,
                        })
                        .collect(),
                    Err(_) => return Ok(Some(reply(RESULT_INVALID_ENUM))),
                };
                let needed = if command == 0x0002 { 2 } else { 1 };
                if buffers.len() < needed {
                    return Ok(Some(reply(RESULT_INVALID_ENUM)));
                }
                let Some(session) = self.ncsd_session.as_mut() else {
                    return Ok(Some(reply(RESULT_INVALID_HANDLE)));
                };
                let words = (size / 4) as usize;
                let mut data = vec![0u32; words];
                let mut mask = vec![u32::MAX; words];
                for (index, word) in data.iter_mut().enumerate() {
                    match session.read_memory_u32(buffers[0] + index as u32 * 4) {
                        Ok(value) => *word = value,
                        Err(_) => return Ok(Some(reply(RESULT_INVALID_ADDRESS))),
                    }
                }
                if command == 0x0002 {
                    for (index, word) in mask.iter_mut().enumerate() {
                        match session.read_memory_u32(buffers[1] + index as u32 * 4) {
                            Ok(value) => *word = value,
                            Err(_) => return Ok(Some(reply(RESULT_INVALID_ADDRESS))),
                        }
                    }
                }
                for (index, (value, mask)) in data.iter().zip(mask.iter()).enumerate() {
                    // WriteHWRegRepeat writes every word to the same register.
                    let register = if command == 0x0003 {
                        offset
                    } else {
                        offset + index as u32 * 4
                    };
                    let old = self.gsp_hw_regs.get(&register).copied().unwrap_or(0);
                    self.gsp_hw_regs
                        .insert(register, (old & !mask) | (value & mask));
                }
                Ok(Some(reply(0)))
            }
            0x0004 => {
                let parameters = message.normal_parameters();
                let (Some(&offset), Some(&size)) = (parameters.first(), parameters.get(1)) else {
                    return Ok(Some(reply(RESULT_INVALID_ENUM)));
                };
                if let Err(code) = validate(offset, size) {
                    return Ok(Some(reply(code)));
                }
                let Some(session) = self.ncsd_session.as_mut() else {
                    return Ok(Some(reply(RESULT_INVALID_HANDLE)));
                };
                // The receiving static buffer 0 lives in the caller's TLS.
                let Some(tls) = session.current_tls_address() else {
                    return Ok(Some(reply(RESULT_INVALID_HANDLE)));
                };
                let (Ok(descriptor), Ok(address)) = (
                    session.read_memory_u32(tls + 0x180),
                    session.read_memory_u32(tls + 0x184),
                ) else {
                    return Ok(Some(reply(RESULT_INVALID_ADDRESS)));
                };
                if descriptor & 0xF != 2 || (descriptor >> 14) < size {
                    return Ok(Some(reply(ERR_REGS_INVALID_SIZE)));
                }
                for index in 0..size / 4 {
                    let value = self
                        .gsp_hw_regs
                        .get(&(offset + index * 4))
                        .copied()
                        .unwrap_or(0);
                    if session
                        .write_memory_u32(address + index * 4, value)
                        .is_err()
                    {
                        return Ok(Some(reply(RESULT_INVALID_ADDRESS)));
                    }
                }
                Ok(Some(vec![0x0004_0042, 0, (size << 14) | 2, address]))
            }
            // ImportDisplayCaptureInfo: top and bottom x (left, right, format, stride).
            0x0018 => {
                let capture_info = match self.import_gsp_display_capture_info() {
                    Ok(info) => info,
                    Err(error) => {
                        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                            eprintln!("GSP ImportDisplayCaptureInfo failed: {error}");
                        }
                        return Ok(Some(reply(RESULT_INVALID_ADDRESS)));
                    }
                };
                let mut words = Vec::with_capacity(10);
                words.extend([0x0018_0240, 0]);
                for info in capture_info {
                    words.extend([
                        info.address_left,
                        info.address_right,
                        info.format,
                        info.stride,
                    ]);
                }
                Ok(Some(words))
            }
            // SetAxiConfigQoSMode, SetLedForceOff, SetInternalPriorities and
            // StoreDataCache are no-ops in this memory model.
            0x0010 | 0x001C | 0x001E | 0x001F => Ok(Some(reply(0))),
            // SetPerfLogMode clears the recorder when enabling and freezes it
            // when disabling, matching the guest-visible Azahar contract.
            0x0011 => {
                let Some(enabled) = message.normal_parameters().first().copied() else {
                    return Ok(Some(reply(RESULT_INVALID_ENUM)));
                };
                self.gsp_performance.set_enabled(enabled != 0);
                Ok(Some(reply(0)))
            }
            // GetPerfLog returns ResultSuccess plus 7 (delta,sum) pairs.
            // Non-PDC timings remain zero until the corresponding device
            // completion latency is modeled by the Aceris scheduler.
            0x0012 => {
                let mut words = Vec::with_capacity(16);
                words.push(0x0012_03C0);
                words.extend(self.gsp_performance.response_words());
                Ok(Some(words))
            }
            // SaveVramSysArea requires relay-queue flag bit 0.
            0x0019 => {
                let result = if flags & GSP_RELAY_QUEUE_ALLOW_SAVE_VRAM_SYS_AREA == 0 {
                    RESULT_GSP_NO_SAVE_VRAM_SYS_AREA_PERMISSION
                } else {
                    self.save_gsp_vram_sys_area()
                };
                if result == 0 && self.suspend_gsp_vram_sys_area_ipc(request_thread, command) {
                    Ok(Some(Vec::new()))
                } else {
                    Ok(Some(reply(if result == 0 { RESULT_INVALID_HANDLE } else { result })))
                }
            }
            // RestoreVramSysArea uses the same permission and reverses the two
            // bank snapshots in the same order as the reference implementation.
            0x001A => {
                let result = if flags & GSP_RELAY_QUEUE_ALLOW_SAVE_VRAM_SYS_AREA == 0 {
                    RESULT_GSP_NO_SAVE_VRAM_SYS_AREA_PERMISSION
                } else {
                    self.restore_gsp_vram_sys_area()
                };
                if result == 0 && self.suspend_gsp_vram_sys_area_ipc(request_thread, command) {
                    Ok(Some(Vec::new()))
                } else {
                    Ok(Some(reply(if result == 0 { RESULT_INVALID_HANDLE } else { result })))
                }
            }
            // ResetGpuCore requires ownership of the rendering right. The
            // reference implementation leaves low-level PICA reset as a TODO;
            // its observable reset path enables LCD black and reapplies buffers.
            0x001B => {
                let result = if client_id
                    .is_some_and(|id| self.gsp_service.owns_rendering_right(id))
                {
                    self.reset_gsp_gpu_core();
                    0
                } else {
                    RESULT_GSP_NO_RIGHT
                };
                Ok(Some(reply(result)))
            }
            _ => Ok(None),
        }
    }

    fn dispatch_gsp_request(
        &mut self,
        request_thread: ThreadId,
        service_handle: u32,
        client_id: Option<u8>,
        shared_memory_handle: Option<u32>,
        _event_handle: Option<u32>,
        flags: u32,
        message: IpcMessage<'_>,
    ) -> Result<Vec<u32>> {
        // SetLcdForceBlack (0x000B0040): the guest supplies one boolean word.
        if message.header().raw() == 0x000B_0040 {
            let result = match message.normal_parameters() {
                [enabled] => {
                    self.set_gsp_lcd_force_black(*enabled != 0);
                    0
                }
                _ => RESULT_INVALID_ENUM,
            };
            return Ok(vec![(0x000B_0040 & 0xFFFF_0000) | 0x40, result]);
        }
        // SetBufferSwap (0x00050200): screen id plus a seven-word framebuffer
        // info block, the IPC alternative to the shared-memory GX path.
        if message.header().raw() == 0x0005_0200 {
            return Ok(vec![
                0x0005_0040,
                self.gsp_set_buffer_swap(message.normal_parameters()),
            ]);
        }
        // FlushDataCache (0x00080082) / InvalidateDataCache (0x00090082):
        // normal words are address and size, followed by a process handle.
        if matches!(message.header().raw(), 0x0008_0082 | 0x0009_0082) {
            let header = message.header().raw();
            let parameters = message.normal_parameters();
            let result = match (parameters, self.ncsd_session.as_mut()) {
                ([address, size, ..], Some(session)) => {
                    let outcome = if header == 0x0008_0082 {
                        session.flush_process_data_cache(*address, *size)
                    } else {
                        session.invalidate_process_data_cache(*address, *size)
                    };
                    if outcome.is_ok() {
                        0
                    } else {
                        RESULT_INVALID_ENUM
                    }
                }
                _ => RESULT_INVALID_ENUM,
            };
            return Ok(vec![(header & 0xFFFF_0000) | 0x40, result]);
        }
        if let Some(reply) =
            self.dispatch_gsp_register_request(request_thread, client_id, flags, message)?
        {
            return Ok(reply);
        }
        let request = match decode_gsp_ipc_request(&message_words(message)) {
            Ok(request) => request,
            Err(_) => {
                return Ok(self.unimplemented_command(
                    "gsp::Gpu",
                    message.header().raw(),
                    RESULT_INVALID_ENUM,
                ));
            }
        };

        match request {
            GspIpcRequest::RegisterInterruptRelayQueue {
                flags: requested_flags,
                event_handle: requested_event,
            } => {
                if client_id.is_some() {
                    return Ok(GspRegisterInterruptRelayQueueResponse::error(
                        RESULT_INVALID_HANDLE,
                    )
                    .encode()
                    .to_vec());
                }

                let session = self
                    .ncsd_session
                    .as_mut()
                    .ok_or(Error::Unimplemented("ARM11 process session is unavailable"))?;
                let memory_handle =
                    match session.create_memory_block(GSP_SHARED_MEMORY_SIZE as u32, 3, 3) {
                        Ok(handle) => handle,
                        Err(_) => {
                            return Ok(GspRegisterInterruptRelayQueueResponse::error(
                                RESULT_OUT_OF_MEMORY,
                            )
                            .encode()
                            .to_vec());
                        }
                    };
                if session
                    .map_memory_block(memory_handle, GSP_SHARED_MEMORY_BASE, 3, 0x1000_0000)
                    .is_err()
                {
                    let _ = session.close_handle(memory_handle);
                    return Ok(GspRegisterInterruptRelayQueueResponse::error(
                        RESULT_INVALID_ADDRESS,
                    )
                    .encode()
                    .to_vec());
                }

                let registration = self.gsp_service.register_next_available_client_with_flags(
                    session,
                    GSP_SHARED_MEMORY_BASE,
                    requested_event,
                    requested_flags,
                );
                let assigned_client_id = match registration {
                    Ok(client_id) => client_id,
                    Err(error) => {
                        let _ = session.unmap_memory_block(memory_handle, GSP_SHARED_MEMORY_BASE);
                        let _ = session.close_handle(memory_handle);
                        return Ok(GspRegisterInterruptRelayQueueResponse::error(
                            gsp_service_result_code(error),
                        )
                        .encode()
                        .to_vec());
                    }
                };
                if session
                    .set_gsp_session_registration(
                        service_handle,
                        Some(assigned_client_id),
                        Some(memory_handle),
                        Some(requested_event),
                        requested_flags,
                    )
                    .is_err()
                {
                    let _ = self.gsp_service.unregister_client(assigned_client_id);
                    let _ = session.unmap_memory_block(memory_handle, GSP_SHARED_MEMORY_BASE);
                    let _ = session.close_handle(memory_handle);
                    return Ok(GspRegisterInterruptRelayQueueResponse::error(
                        RESULT_INVALID_HANDLE,
                    )
                    .encode()
                    .to_vec());
                }

                if let Some(position) = self
                    .gsp_early_acquires
                    .iter()
                    .position(|handle| *handle == service_handle)
                {
                    self.gsp_early_acquires.swap_remove(position);
                    if let Ok(GspRenderingRightAcquireOutcome::Waiting { .. }) =
                        self.gsp_service.acquire_rendering_right(assigned_client_id)
                    {
                        // Another client owns the right; do not block the guest.
                        let _ = self
                            .gsp_service
                            .cancel_rendering_right_wait(assigned_client_id);
                    }
                }

                Ok(GspRegisterInterruptRelayQueueResponse::new(
                    0,
                    assigned_client_id,
                    memory_handle,
                )
                .encode()
                .to_vec())
            }
            GspIpcRequest::TriggerCmdReqQueue => {
                let result = match client_id {
                    Some(client_id) => match self.trigger_gsp_cmd_req_queue(client_id) {
                        Ok(report) => {
                            if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                                eprintln!("  gsp gx queue report: {report:?}");
                            }
                            0
                        }
                        Err(error) => {
                            if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                                eprintln!("  gsp gx queue error: {error}");
                            }
                            RESULT_INVALID_ADDRESS
                        }
                    },
                    None => RESULT_INVALID_HANDLE,
                };
                Ok(GspIpcResultResponse::for_request(request, result)
                    .expect("TriggerCmdReqQueue has a simple reply")
                    .encode()
                    .to_vec())
            }
            GspIpcRequest::UnregisterInterruptRelayQueue => {
                let result = match (client_id, shared_memory_handle) {
                    (Some(client_id), Some(memory_handle)) => {
                        match self.gsp_service.unregister_client_with_handoff(client_id) {
                            Ok(unregistration) => {
                                if unregistration.rendering_right_wait_cancelled {
                                    self.wake_pending_gsp_acquire(
                                        client_id,
                                        RESULT_INVALID_HANDLE,
                                    )?;
                                }
                                if let Some(next_owner) = unregistration
                                    .rendering_right_handoff
                                    .and_then(|handoff| handoff.next_owner)
                                {
                                    self.wake_pending_gsp_acquire(next_owner, 0)?;
                                }
                                if let Some(session) = self.ncsd_session.as_mut() {
                                    let _ = session
                                        .unmap_memory_block(memory_handle, GSP_SHARED_MEMORY_BASE);
                                    let _ = session.close_handle(memory_handle);
                                    let _ = session.set_gsp_session_registration(
                                        service_handle,
                                        None,
                                        None,
                                        None,
                                        flags,
                                    );
                                }
                                0
                            }
                            Err(error) => gsp_service_result_code(error),
                        }
                    }
                    _ => RESULT_INVALID_HANDLE,
                };
                Ok(GspIpcResultResponse::for_request(request, result)
                    .expect("UnregisterInterruptRelayQueue has a simple reply")
                    .encode()
                    .to_vec())
            }
            GspIpcRequest::TryAcquireRight { process_handle: _ } => {
                let result = match client_id {
                    Some(client_id) => {
                        match self.gsp_service.try_acquire_rendering_right(client_id) {
                            Ok(true) => 0,
                            Ok(false) => RESULT_GSP_RENDERING_RIGHT_BUSY,
                            Err(error) => gsp_service_result_code(error),
                        }
                    }
                    None => RESULT_INVALID_HANDLE,
                };
                Ok(GspIpcResultResponse::for_request(request, result)
                    .expect("TryAcquireRight has a simple reply")
                    .encode()
                    .to_vec())
            }
            GspIpcRequest::AcquireRight {
                flags: _,
                process_handle: _,
            } => {
                let result = match client_id {
                    Some(client_id) => {
                        let acquire = self.gsp_service.acquire_rendering_right(client_id);
                        match acquire {
                            Ok(GspRenderingRightAcquireOutcome::Acquired) => 0,
                            Ok(
                                GspRenderingRightAcquireOutcome::Waiting { .. }
                                | GspRenderingRightAcquireOutcome::AlreadyWaiting { .. },
                            ) => {
                                let session = self.ncsd_session.as_mut().ok_or(
                                    Error::Unimplemented("ARM11 process session is unavailable"),
                                )?;
                                let Some(thread_id) = session.current_thread_id() else {
                                    if matches!(
                                        acquire,
                                        Ok(GspRenderingRightAcquireOutcome::Waiting { .. })
                                    ) {
                                        let _ =
                                            self.gsp_service.cancel_rendering_right_wait(client_id);
                                    }
                                    return Ok(GspIpcResultResponse::for_request(
                                        request,
                                        RESULT_INVALID_HANDLE,
                                    )
                                    .expect("AcquireRight has a simple reply")
                                    .encode()
                                    .to_vec());
                                };
                                match session.wait_current_thread_for_ipc() {
                                    Ok(_) => {
                                        self.pending_gsp_acquires.push(PendingGspAcquire {
                                            client_id,
                                            thread_id,
                                        });
                                        return Ok(Vec::new());
                                    }
                                    Err(_) => {
                                        if matches!(
                                            acquire,
                                            Ok(GspRenderingRightAcquireOutcome::Waiting { .. })
                                        ) && !self
                                            .pending_gsp_acquires
                                            .iter()
                                            .any(|pending| pending.client_id == client_id)
                                        {
                                            let _ = self
                                                .gsp_service
                                                .cancel_rendering_right_wait(client_id);
                                        }
                                        RESULT_INVALID_HANDLE
                                    }
                                }
                            }
                            Err(error) => gsp_service_result_code(error),
                        }
                    }
                    None => {
                        if !self.gsp_early_acquires.contains(&service_handle) {
                            self.gsp_early_acquires.push(service_handle);
                        }
                        0
                    }
                };
                Ok(GspIpcResultResponse::for_request(request, result)
                    .expect("AcquireRight has a simple reply")
                    .encode()
                    .to_vec())
            }
            GspIpcRequest::ReleaseRight => {
                let result = match client_id {
                    Some(client_id) => match self
                        .gsp_service
                        .release_rendering_right_with_handoff(client_id)
                    {
                        Ok(handoff) => {
                            if let Some(next_owner) = handoff.next_owner {
                                self.wake_pending_gsp_acquire(next_owner, 0)?;
                            }
                            0
                        }
                        Err(error) => gsp_service_result_code(error),
                    },
                    None => RESULT_INVALID_HANDLE,
                };
                Ok(GspIpcResultResponse::for_request(request, result)
                    .expect("ReleaseRight has a simple reply")
                    .encode()
                    .to_vec())
            }
        }
    }

    /// Returns the PICA200 command processor.
    /// Returns read-only access to the sparse ARM11 physical-memory backing.
    pub const fn physical_memory(&self) -> &GpuPhysicalMemory {
        &self.physical_memory
    }

    /// Returns the system-wide ARM11 MPCore Snoop Control Unit.
    pub const fn mpcore_scu(&self) -> &MpcoreScu {
        &self.mpcore_scu
    }

    /// Returns mutable access to physical memory for loader, DMA and display setup.
    pub fn physical_memory_mut(&mut self) -> &mut GpuPhysicalMemory {
        &mut self.physical_memory
    }

    /// Releases all linear FCRAM allocations and clears the DMA alias table.
    ///
    /// This is used when replacing the active process so stale process mappings
    /// cannot be reused by the next title.
    fn reset_gpu_linear_memory(&mut self) {
        self.gsp_display_capture_info = [GspDisplayCaptureInfo::default(); 2];
        self.gsp_force_buffer_swap = [false; 2];
        self.gsp_lcd_force_black = false;
        // A process replacement must not inherit the previous title's active
        // color/depth target or the last draw's diagnostics.
        self.pica_render_session = self.pica_render_settings.map(PicaRenderSession::new);
        self.pica_fragment_render_session = self
            .pica_fragment_render_settings
            .map(PicaFragmentRenderSession::new);
        self.last_pica_render_report = None;

        let mappings = self.gpu_address_space.mappings();
        for mapping in mappings {
            let _ = self
                .gpu_address_space
                .unmap_linear_region(mapping.virtual_base(), mapping.size());
            if self
                .physical_memory
                .has_linear_fcram_allocation(mapping.physical_base(), mapping.size())
            {
                let _ = self
                    .physical_memory
                    .free_linear_fcram(mapping.physical_base(), mapping.size());
            }
        }
    }

    /// Signals an external ARMv6K CPU event to the active process core.
    ///
    /// Multi-core orchestration can call this for each target core after a guest SEV.
    pub fn signal_cpu_event(&mut self) -> Result<()> {
        let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
            "an NCSD ARM11 process session has not been prepared",
        ))?;
        session.signal_cpu_event()?;
        self.cpu = session.core().clone();
        Ok(())
    }

    /// Returns the explicitly registered process-linear to GPU-physical mappings.
    pub const fn gpu_address_space(&self) -> &GpuDmaAddressSpace {
        &self.gpu_address_space
    }

    /// Returns mutable access to the GPU DMA mapping table.
    ///
    /// Register only ranges whose guest linear-memory allocation has already
    /// succeeded. This API does not allocate guest memory on its own.
    pub fn gpu_address_space_mut(&mut self) -> &mut GpuDmaAddressSpace {
        &mut self.gpu_address_space
    }

    /// Registers a confirmed original-model 3DS linear-memory allocation.
    pub fn map_gpu_linear_region(
        &mut self,
        virtual_base: u32,
        size: u32,
    ) -> Result<crate::gpu::GpuLinearMapping> {
        self.gpu_address_space
            .map_linear_region(virtual_base, size)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })
    }

    /// Removes a previously registered linear-memory DMA mapping.
    pub fn unmap_gpu_linear_region(&mut self, virtual_base: u32, size: u32) -> Result<()> {
        self.gpu_address_space
            .unmap_linear_region(virtual_base, size)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })
    }

    pub const fn gpu(&self) -> &Pica200 {
        &self.gpu
    }

    /// Returns mutable access to the PICA200 command processor.
    pub fn gpu_mut(&mut self) -> &mut Pica200 {
        &mut self.gpu
    }

    /// Returns read-only access to the physical LCD controller registers.
    pub const fn lcd_controller(&self) -> &LcdController {
        &self.lcd
    }

    /// Returns mutable access to the physical LCD controller registers.
    pub fn lcd_controller_mut(&mut self) -> &mut LcdController {
        &mut self.lcd
    }

    /// Returns the current dual-screen output surfaces.
    pub const fn display(&self) -> &DualScreenDisplay {
        &self.display
    }

    /// Returns mutable access to the dual-screen output surfaces.
    pub fn display_mut(&mut self) -> &mut DualScreenDisplay {
        &mut self.display
    }

    // ResetGpuCore parity — low-level PICA reset remains a TODO upstream.
    fn suspend_gsp_vram_sys_area_ipc(&mut self, thread_id: ThreadId, command: u32) -> bool {
        let Some(session) = self.ncsd_session.as_mut() else {
            return false;
        };
        if session.current_thread_id() != Some(thread_id)
            || session.wait_current_thread_for_ipc().is_err()
        {
            return false;
        }
        self.pending_gsp_vram_sys_area
            .push(PendingGspVramSysAreaRequest { thread_id, command });
        true
    }

    /// Completes Save/RestoreVramSysArea waiters after both LCD panels have
    /// applied their pending framebuffer swap at the VBlank boundary.
    fn wake_pending_gsp_vram_sys_area_requests(&mut self) -> Result<bool> {
        let mut woke_any = false;
        while let Some(pending) = self.pending_gsp_vram_sys_area.first().copied() {
            let alive = self.ncsd_session.as_ref().is_some_and(|session| {
                session.thread_info(pending.thread_id).is_some_and(|info| {
                    info.state != crate::loader::ncsd::session::ThreadState::Exited
                })
            });
            if !alive {
                self.pending_gsp_vram_sys_area.remove(0);
                continue;
            }
            let response = [pending.command | 0x40, 0];
            let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "ARM11 process session unavailable while completing GSP VRAM system-area request",
            ))?;
            session.write_ipc_response_to_thread(pending.thread_id, &response)?;
            session
                .wake_thread_for_ipc(pending.thread_id)
                .map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
            self.pending_gsp_vram_sys_area.remove(0);
            woke_any = true;
        }
        Ok(woke_any)
    }

    fn reset_gsp_gpu_core(&mut self) {
        self.set_gsp_lcd_force_black(true);
        self.gsp_force_buffer_swap = [true, true];
    }

    fn copy_gsp_framebuffer_to_save_area(
        &mut self,
        source_address: u32,
        source_stride: u32,
        bytes_per_pixel: u32,
        height: u32,
        destination_address: u32,
    ) -> bool {
        const FRAMEBUFFER_WIDTH: u32 = 240;
        let row_bytes = FRAMEBUFFER_WIDTH.saturating_mul(bytes_per_pixel);
        if row_bytes == 0 {
            return true;
        }
        let destination_length = match usize::try_from(row_bytes.saturating_mul(height)) {
            Ok(length) => length,
            Err(_) => return false,
        };
        if self.physical_memory.validate_range(destination_address, destination_length).is_err() {
            return false;
        }

        let mut row = Vec::new();
        if row.try_reserve_exact(row_bytes as usize).is_err() {
            return false;
        }
        row.resize(row_bytes as usize, 0);

        // The upstream GSP clears RGBA8 (4 BPP), invalid formats and missing
        // framebuffer addresses instead of copying them to the save area.
        let source_physical = if bytes_per_pixel != 4 && source_address != 0 {
            let stride = if source_stride == 0 { row_bytes } else { source_stride };
            if stride < row_bytes {
                return false;
            }
            let source_length = u64::from(height.saturating_sub(1))
                .saturating_mul(u64::from(stride))
                .saturating_add(u64::from(row_bytes));
            let Ok(source_length) = usize::try_from(source_length) else {
                return false;
            };
            match self.resolve_gsp_physical_range(source_address, source_length) {
                Ok(address) => Some((address, stride)),
                Err(_) => return false,
            }
        } else {
            None
        };

        for line in 0..height {
            if let Some((source, stride)) = source_physical {
                let Some(line_address) = source.checked_add(line.saturating_mul(stride)) else {
                    return false;
                };
                if self.physical_memory.read(line_address, &mut row).is_err() {
                    return false;
                }
            } else {
                row.fill(0);
            }
            let Some(destination_line) =
                destination_address.checked_add(line.saturating_mul(row_bytes))
            else {
                return false;
            };
            if self.physical_memory.write(destination_line, &row).is_err() {
                return false;
            }
        }
        true
    }

    fn save_gsp_vram_sys_area(&mut self) -> u32 {
        if self.gsp_vram_sys_area_backup.is_saved() {
            return 0;
        }
        if self
            .gsp_vram_sys_area_backup
            .save_with_state(0, &self.physical_memory)
            .is_err()
        {
            return RESULT_OUT_OF_MEMORY;
        }

        let original = match self.import_gsp_display_capture_info() {
            Ok(info) => info,
            Err(_) => {
                let _ = self
                    .gsp_vram_sys_area_backup
                    .restore_with_state(0, &mut self.physical_memory);
                return RESULT_INVALID_ADDRESS;
            }
        };
        let mut saved = original;

        let top_has_framebuffer =
            original[0].address_left != 0 || original[0].address_right != 0;
        if top_has_framebuffer {
            let bytes_per_pixel = match original[0].format & 0x7 {
                0 => 4,
                1 => 3,
                2..=4 => 2,
                _ => 0,
            };
            let top = original[0];
            let copied = self.copy_gsp_framebuffer_to_save_area(
                top.address_left,
                top.stride,
                bytes_per_pixel,
                400,
                GSP_VRAM_SAVE_AREA_TOP_LEFT,
            ) && self.copy_gsp_framebuffer_to_save_area(
                top.address_right,
                top.stride,
                bytes_per_pixel,
                400,
                GSP_VRAM_SAVE_AREA_TOP_RIGHT,
            );
            if !copied {
                let _ = self
                    .gsp_vram_sys_area_backup
                    .restore_with_state(0, &mut self.physical_memory);
                return RESULT_INVALID_ADDRESS;
            }
            saved[0].address_left = GSP_VRAM_SAVE_AREA_TOP_LEFT;
            saved[0].address_right = GSP_VRAM_SAVE_AREA_TOP_RIGHT;
            saved[0].stride = 240 * bytes_per_pixel;
            self.gsp_force_buffer_swap[0] = true;
        }

        let bottom_has_framebuffer = original[1].address_left != 0;
        if bottom_has_framebuffer {
            let bytes_per_pixel = match original[1].format & 0x7 {
                0 => 4,
                1 => 3,
                2..=4 => 2,
                _ => 0,
            };
            let bottom = original[1];
            if !self.copy_gsp_framebuffer_to_save_area(
                bottom.address_left,
                bottom.stride,
                bytes_per_pixel,
                320,
                GSP_VRAM_SAVE_AREA_BOTTOM,
            ) {
                let _ = self
                    .gsp_vram_sys_area_backup
                    .restore_with_state(0, &mut self.physical_memory);
                return RESULT_INVALID_ADDRESS;
            }
            saved[1].address_left = GSP_VRAM_SAVE_AREA_BOTTOM;
            saved[1].stride = 240 * bytes_per_pixel;
            self.gsp_force_buffer_swap[1] = true;
        }

        if self
            .gsp_vram_sys_area_backup
            .save_with_state(1, &self.physical_memory)
            .is_err()
        {
            let _ = self
                .gsp_vram_sys_area_backup
                .restore_with_state(0, &mut self.physical_memory);
            return RESULT_OUT_OF_MEMORY;
        }

        self.gsp_vram_saved_display_capture_info = Some(original);
        self.gsp_display_capture_info = saved;
        0
    }

    fn restore_gsp_vram_sys_area(&mut self) -> u32 {
        if !self.gsp_vram_sys_area_backup.is_saved() {
            return 0;
        }
        if self
            .gsp_vram_sys_area_backup
            .restore_with_state(1, &mut self.physical_memory)
            .is_err()
        {
            return RESULT_INVALID_ADDRESS;
        }
        if self
            .gsp_vram_sys_area_backup
            .restore_with_state(0, &mut self.physical_memory)
            .is_err()
        {
            return RESULT_INVALID_ADDRESS;
        }

        if let Some(original) = self.gsp_vram_saved_display_capture_info.take() {
            self.gsp_display_capture_info = original;
            self.gsp_force_buffer_swap = [
                original[0].address_left != 0 || original[0].address_right != 0,
                original[1].address_left != 0,
            ];
        }
        0
    }

    // Copyright 2014-2026 Citra Emulator Project / Azahar Emulator Project
    // DERIVED FROM AZAHAR
    // Upstream: https://github.com/rfandango/azahar-rf/blob/c6b535df8e9e157a91fa0f82ff7ab5872749cd73/src/core/hle/service/gsp/gsp_gpu.cpp
    // Upstream commit: c6b535df8e9e157a91fa0f82ff7ab5872749cd73
    // Upstream file license: GPL-3.0-or-later
    // Ported on: 2026-12-23
    // Aceris changes: operates on its sparse physical VRAM backing; framebuffer swaps
    //                 are applied at the next Aceris VBlank rather than suspending IPC.
    /// Changes the GSP force-black state and updates the currently visible frame.
    fn set_gsp_lcd_force_black(&mut self, enabled: bool) {
        self.gsp_lcd_force_black = enabled;
        self.apply_gsp_lcd_force_black();
    }

    /// Applies the active force-black state after every backend has produced a frame.
    fn apply_gsp_lcd_force_black(&mut self) {
        if !self.gsp_lcd_force_black {
            return;
        }
        for target in [
            ScreenTarget::TopLeft,
            ScreenTarget::TopRight,
            ScreenTarget::Bottom,
        ] {
            self.display.surface_mut(target).clear([0, 0, 0, 255]);
        }
    }

    /// Performs one physical LCD scanout from committed GPU-visible memory.
    ///
    /// This is a device read boundary: it does not snoop ARM11 D-cache lines or
    /// complete pending CPU writebacks. The guest must clean the framebuffer
    /// and execute the appropriate DMB/DSB before scanout.
    pub fn scanout_lcd(&mut self) -> Result<u8> {
        let report = self
            .lcd
            .scanout(&self.physical_memory, &mut self.display)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    error.to_string(),
                ))
            })?;
        self.apply_gsp_lcd_force_black();
        Ok(report.screens_updated)
    }

    /// Reads and submits a PICA200 command list from physical FCRAM/VRAM.
    ///
    /// The guest address must be four-byte aligned and the requested size is
    /// bounded to prevent an untrusted process from forcing an unbounded host
    /// allocation. All words are read before the GPU parser is invoked, so an
    /// invalid guest range cannot partially modify PICA200 registers.
    /// Compatibility wrapper for the original physical-memory submission API.
    ///
    /// Despite the legacy name, `address` is a physical byte address, not a
    /// process virtual address. Use `submit_pica_command_list_from_linear_memory`
    /// for a registered linear-memory virtual range.
    pub fn submit_pica_command_list_from_memory(
        &mut self,
        address: u32,
        word_count: usize,
    ) -> Result<crate::gpu::PicaCommandListReport> {
        self.submit_pica_command_list_from_physical_memory(address, word_count)
    }

    /// Routes P3D requests raised by PICA command execution through the guest GSP queues.
    fn dispatch_pending_pica_interrupts(&mut self) -> Result<()> {
        let pending = self.gpu.take_pending_p3d_interrupts();
        for _ in 0..pending {
            self.dispatch_gsp_interrupt(GspInterruptId::P3d)
                .map_err(|error| {
                    Error::Io(io::Error::other(format!(
                        "PICA200 P3D interrupt delivery failed: {error}"
                    )))
                })?;
        }
        Ok(())
    }

    /// Reads a PICA200 command list from an already translated physical address.
    pub fn submit_pica_command_list_from_physical_memory(
        &mut self,
        address: u32,
        word_count: usize,
    ) -> Result<crate::gpu::PicaCommandListReport> {
        if address & 3 != 0 || word_count > MAX_PICA_COMMAND_WORDS {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PICA200 command list has an unaligned address or exceeds the word limit",
            )));
        }

        let byte_count = word_count.checked_mul(4).ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PICA200 command-list byte count overflowed",
            ))
        })?;
        let end_address = u64::from(address) + byte_count as u64;
        if end_address > 0x1_0000_0000 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PICA200 command list crosses the 32-bit address-space boundary",
            )));
        }

        if self.ncsd_session.is_none() {
            return Err(Error::Unimplemented(
                "a prepared ARM11 process session is required for guest GPU commands",
            ));
        }
        self.physical_memory
            .validate_range(address, byte_count)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })?;

        // Read the command list in one contiguous transaction. The previous
        // per-word path acquired the shared physical-memory lock for every u32.
        let mut command_bytes = Vec::new();
        command_bytes
            .try_reserve_exact(byte_count)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "could not allocate PICA200 command byte buffer: {error}"
                )))
            })?;
        command_bytes.resize(byte_count, 0);
        self.physical_memory
            .read(address, &mut command_bytes)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    error.to_string(),
                ))
            })?;

        let mut words = Vec::new();
        words.try_reserve_exact(word_count).map_err(|error| {
            Error::Io(io::Error::other(format!(
                "could not allocate PICA200 command buffer: {error}"
            )))
        })?;
        words.extend(
            command_bytes
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])),
        );
        debug_assert_eq!(words.len(), word_count);

        if let Some(settings) = self.pica_fragment_render_settings {
            // Use the same command parser and draw-trigger callback as the
            // reference renderer, but publish pixels from the PICA fragment
            // pipeline before returning to GSP. This makes an immediately
            // following DisplayTransfer observe the completed color target.
            let skip_failed_draws = self.lenient_unimplemented;
            let (result, flushed, skipped, vertex_backend_failures) = {
                let executor = self.pica_vertex_shader_executor.as_deref_mut();
                let session = self
                    .pica_fragment_render_session
                    .get_or_insert_with(|| PicaFragmentRenderSession::new(settings));
                session.set_skip_failed_draws(skip_failed_draws);
                let mut resolve_vertex_base = |pica: &Pica200, _: &PicaDrawRequest| {
                    pica.register(REG_ATTRIBBUFFERS_LOC)
                        .map(|raw| (raw & 0x0FFF_FFFF) << 3)
                };
                let result = match executor {
                    Some(executor) => session.execute_command_list_with_vertex_shader_executor(
                        &mut self.gpu,
                        &words,
                        &mut self.physical_memory,
                        &mut resolve_vertex_base,
                        executor,
                    ),
                    None => session.execute_command_list(
                        &mut self.gpu,
                        &words,
                        &mut self.physical_memory,
                        &mut resolve_vertex_base,
                    ),
                };
                let flushed = session.flush(&mut self.physical_memory);
                (
                    result,
                    flushed,
                    session.take_skipped_reasons(),
                    session.take_vertex_backend_failure_reasons(),
                )
            };
            self.dispatch_pending_pica_interrupts()?;
            for reason in skipped {
                self.unhandled
                    .insert(format!("PICA200 draw skipped: {reason}"));
            }
            for reason in vertex_backend_failures {
                self.unhandled
                    .insert(format!("PICA vertex compute fallback: {reason}"));
            }

            let (report, render) = result.map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("PICA200 fragment command-list rendering failed: {error}"),
                ))
            })?;
            flushed.map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("PICA200 fragment render-target flush failed: {error}"),
                ))
            })?;
            if std::env::var_os("ACERIS_TRACE_GPU").is_some() {
                eprintln!(
                    "gpu list: {report:?} render: {render:?} texture_cache: {:?} vertex_compute: {:?}",
                    self.pica_texture_cache_stats(),
                    self.pica_vertex_backend_stats()
                );
            }
            self.last_pica_render_report = Some(render);
            return Ok(report);
        }

        if let Some(settings) = self.pica_render_settings {
            // GPUREG_ATTRIBBUFFERS_LOC holds the physical base address >> 3
            // (28 bits); this is the documented hardware encoding, applied here
            // without independent validation against hardware. Keep one render
            // session across GSP submissions so color/depth state survives.
            let (result, flushed) = {
                let session = self
                    .pica_render_session
                    .get_or_insert_with(|| PicaRenderSession::new(settings));
                let result = session.execute_command_list(
                    &mut self.gpu,
                    &words,
                    &mut self.physical_memory,
                    |pica, _| {
                        pica.register(REG_ATTRIBBUFFERS_LOC)
                            .map(|raw| (raw & 0x0FFF_FFFF) << 3)
                    },
                );
                // GSP may submit DisplayTransfer immediately after this
                // command. Make the render target visible in physical memory
                // before returning, while retaining the in-memory depth state.
                let flushed = session.flush(&mut self.physical_memory);
                (result, flushed)
            };
            self.dispatch_pending_pica_interrupts()?;

            let (report, render) = result.map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("PICA200 command list rendering failed: {error}"),
                ))
            })?;
            flushed.map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("PICA200 render-target flush failed: {error}"),
                ))
            })?;
            self.last_pica_render_report = Some(render);
            return Ok(report);
        }

        let result = self.gpu.execute_command_list(&words);
        self.dispatch_pending_pica_interrupts()?;
        result.map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid PICA200 command list: {error}"),
            ))
        })
    }

    /// Enables (or disables with `None`) rendering of submitted command lists.
    ///
    /// Disabled by default, which keeps the parser-only behavior. When enabled,
    /// each draw is rendered into the live tiled render target at trigger time.
    pub fn set_pica_rendering(&mut self, settings: Option<PicaRenderSettings>) {
        self.pica_render_settings = settings;
        self.pica_render_session = settings.map(PicaRenderSession::new);
        self.pica_fragment_render_settings = None;
        self.pica_fragment_render_session = None;
        self.last_pica_render_report = None;
    }

    /// Enables the PICA fixed-function fragment pipeline for guest GSP draws.
    ///
    /// This backend runs vertex shading, output mapping, PICA clip/raster,
    /// texture/TEV, alpha test, depth and color operations before the command
    /// list returns to GSP. Calling this setter disables the legacy
    /// color-only renderer; passing None disables both software renderers.
    pub fn set_pica_fragment_rendering(&mut self, settings: Option<PicaRenderSettings>) {
        self.pica_fragment_render_settings = settings;
        self.pica_fragment_render_session = settings.map(PicaFragmentRenderSession::new);
        self.pica_render_settings = None;
        self.pica_render_session = None;
        self.last_pica_render_report = None;
    }

    /// Installs or removes a host vertex-shader executor.
    ///
    /// The executor is called only by the guest PICA fragment renderer. When
    /// absent, the existing CPU vertex interpreter remains the active path.
    pub fn set_pica_vertex_shader_executor(
        &mut self,
        executor: Option<Box<dyn PicaVertexShaderExecutor>>,
    ) {
        self.pica_vertex_shader_executor = executor;
    }

    /// Turns on guest-driven GPU rendering with the defaults a frontend needs.
    ///
    /// Without this, GSP ProcessCommandList only parses command lists and draws
    /// never reach the framebuffer. Uses the fragment pipeline; the clip-depth
    /// convention is the library default and has not been validated against
    /// hardware.
    pub fn enable_guest_gpu_rendering(&mut self) {
        self.set_pica_fragment_rendering(Some(PicaRenderSettings {
            clip_depth_range: crate::gpu::ClipDepthRange::default(),
            default_color: [255, 255, 255, 255],
        }));
    }

    /// Whether the PICA fixed-function fragment backend is enabled.
    pub const fn pica_fragment_rendering_enabled(&self) -> bool {
        self.pica_fragment_render_settings.is_some()
    }

    /// Totals of the most recent rendered command list, if rendering is enabled.
    pub const fn last_pica_render_report(&self) -> Option<PicaRenderReport> {
        self.last_pica_render_report
    }

    /// Cumulative texture-cache metrics for the active PICA fragment-render session.
    ///
    /// `physical_bytes_read` counts source bytes requested by successful tile
    /// decodes. It is not total GPU traffic and does not measure elapsed time.
    pub fn pica_texture_cache_stats(&self) -> Option<PicaTextureCacheStats> {
        self.pica_fragment_render_session
            .as_ref()
            .map(PicaFragmentRenderSession::texture_cache_stats)
    }

    /// Per-session counts of guest draws processed by an injected vertex backend.
    /// The second value counts CPU fallbacks, including geometry-shader draws.
    pub fn pica_vertex_backend_stats(&self) -> Option<(u64, u64)> {
        self.pica_fragment_render_session.as_ref().map(|session| {
            (
                session.vertex_backend_draws(),
                session.vertex_backend_fallbacks(),
            )
        })
    }

    /// Resolves a process-linear command-list address through the registered DMA map.
    ///
    /// The complete byte range must be inside one mapping. The translated
    /// physical address is then submitted through the same bounded parser path.
    pub fn submit_pica_command_list_from_linear_memory(
        &mut self,
        linear_virtual_address: u32,
        word_count: usize,
    ) -> Result<crate::gpu::PicaCommandListReport> {
        let byte_count = word_count.checked_mul(4).ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PICA200 command-list byte count overflowed",
            ))
        })?;
        let resolved = self
            .gpu_address_space
            .resolve_physical_range(&self.physical_memory, linear_virtual_address, byte_count)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })?;
        self.submit_pica_command_list_from_physical_memory(resolved.physical_address, word_count)
    }

    /// Processes PICA200 command buffers triggered through internal registers.
    ///
    /// The descriptor contains a physical address; command words are fetched
    /// from the sparse FCRAM/VRAM backing. Process virtual-to-physical mapping
    /// for linear memory remains a separate responsibility.
    pub fn process_pending_pica_command_buffers(&mut self) -> Result<u64> {
        let mut pending = Vec::with_capacity(2);
        for channel in 0..=1 {
            let descriptor = self
                .gpu
                .command_buffer_descriptor(channel)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        error.to_string(),
                    ))
                })?;
            if let Some(descriptor) = descriptor {
                if descriptor.word_count() > MAX_PICA_COMMAND_WORDS {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "PICA200 command buffer exceeds the configured word limit",
                    )));
                }
                pending.push(descriptor);
            }
        }

        let mut submitted = 0u64;
        for descriptor in pending {
            self.submit_pica_command_list_from_physical_memory(
                descriptor.address,
                descriptor.word_count(),
            )?;
            self.gpu
                .acknowledge_command_buffer(descriptor)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        error.to_string(),
                    ))
                })?;
            submitted = submitted.saturating_add(1);
        }
        Ok(submitted)
    }

    /// Reads, dispatches and writes back one client's GSP GX shared-memory queue.
    ///
    /// The caller supplies the registered 0x1000-byte shared-memory base and
    /// the client slot (0..4). Each trigger clears the queue halt latch before
    /// processing. The supported synchronous subset includes RequestDMA,
    /// ProcessCommandList, MemoryFill, DisplayTransfer, TextureCopy and
    /// FlushCacheRegions. FlushCacheRegions currently validates guest ranges only;
    /// the process D-cache performs writeback/invalidation for mapped FCRAM
    /// ranges. Relative busy flags follow their completion paths; device timing
    /// remains synchronous.
    pub fn process_gsp_gx_command_queue(
        &mut self,
        shared_memory_base: u32,
        client_id: u8,
    ) -> Result<GspGxCommandQueueReport> {
        let queue_offset = GspGxCommandQueue::client_queue_offset(client_id).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                error.to_string(),
            ))
        })?;
        let queue_address = shared_memory_base
            .checked_add(queue_offset)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "GSP GX queue address overflowed the process address space",
                ))
            })?;

        let mut bytes = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        self.ncsd_session
            .as_mut()
            .ok_or(Error::Unimplemented(
                "a prepared ARM11 process session is required for GSP shared memory",
            ))?
            .read_memory_bytes(queue_address, &mut bytes)?;

        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            eprintln!(
                "  gx queue @ {queue_address:#010x}: header={:02x?}",
                &bytes[..0x20]
            );
            for slot in 0..4 {
                let at = 0x20 + slot * 0x20;
                eprintln!("    slot {slot}: {:02x?}", &bytes[at..at + 0x20]);
            }
        }
        let mut queue = GspGxCommandQueue::parse(&bytes).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid GSP GX command queue: {error}"),
            ))
        })?;
        queue.reset_halt_for_trigger();
        let client_has_rendering_right = self.gsp_service.owns_rendering_right(client_id);
        let report = self.dispatch_gsp_gx_command_queue_with_client(
            &mut queue,
            client_has_rendering_right,
            Some((shared_memory_base, client_id)),
        );

        self.ncsd_session
            .as_mut()
            .ok_or(Error::Unimplemented(
                "ARM11 process session was removed during GSP queue dispatch",
            ))?
            .write_memory_bytes(queue_address, &queue.encode_header())?;

        Ok(report)
    }

    /// Handles TriggerCmdReqQueue for a previously registered GSP client.
    ///
    /// TriggerCmdReqQueue itself does not require rendering rights. Individual
    /// queue commands apply their own rights requirements during dispatch.
    pub fn trigger_gsp_cmd_req_queue(&mut self, client_id: u8) -> Result<GspGxCommandQueueReport> {
        let registration = self
            .gsp_service
            .client_registration(client_id)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("GSP client {client_id} is not registered"),
                ))
            })?;
        self.process_gsp_gx_command_queue(registration.shared_memory_base(), client_id)
    }

    /// Legacy low-level helper that updates one relay queue without signaling
    /// the registered event handle. Prefer dispatch_gsp_interrupt for normal
    /// service delivery, which routes recipients and signals their process-local
    /// event objects after successfully queuing the interrupt.
    ///
    /// shared_memory_base is the guest virtual address of the 0x1000-byte GSP
    /// shared-memory block. The queue is located at client_id * 0x40.
    pub fn enqueue_gsp_interrupt_for_client(
        &mut self,
        shared_memory_base: u32,
        client_id: u8,
        interrupt: GspInterruptId,
    ) -> Result<GspInterruptRelayReport> {
        let queue_offset =
            GspInterruptRelayQueue::client_queue_offset(client_id).map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })?;
        let queue_address = shared_memory_base
            .checked_add(queue_offset)
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "GSP interrupt relay queue address overflowed the process address space",
                ))
            })?;

        let session = self.ncsd_session.as_mut().ok_or(Error::Unimplemented(
            "a prepared ARM11 process session is required for GSP interrupt delivery",
        ))?;
        let mut bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        session.read_memory_bytes(queue_address, &mut bytes)?;
        let mut queue = GspInterruptRelayQueue::parse(&bytes).map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid GSP interrupt relay queue: {error}"),
            ))
        })?;

        let push_result = queue.push(interrupt);
        let event_signal_required =
            matches!(push_result, GspInterruptQueuePushResult::Queued { .. });
        let report = GspInterruptRelayReport {
            client_id,
            interrupt,
            push_result,
            event_signal_required,
            pending_interrupts: queue.number_interrupts(),
            missed_pdc0: queue.missed_pdc0(),
            missed_pdc1: queue.missed_pdc1(),
            error_code: queue.error_code(),
        };

        session.write_memory_bytes(queue_address, &queue.encode())?;
        Ok(report)
    }

    #[cfg(test)]
    fn dispatch_gsp_gx_command_queue_with_right(
        &mut self,
        queue: &mut GspGxCommandQueue,
        client_has_rendering_right: bool,
    ) -> GspGxCommandQueueReport {
        self.dispatch_gsp_gx_command_queue_with_client(queue, client_has_rendering_right, None)
    }

    fn dispatch_gsp_gx_command_queue_with_client(
        &mut self,
        queue: &mut GspGxCommandQueue,
        client_has_rendering_right: bool,
        client_context: Option<(u32, u8)>,
    ) -> GspGxCommandQueueReport {
        let mut report = GspGxCommandQueueReport {
            commands_consumed: 0,
            command_lists_submitted: 0,
            memory_fills_completed: 0,
            dma_requests_completed: 0,
            flush_source_requested: false,
            display_transfers_completed: 0,
            texture_copies_completed: 0,
            cache_regions_validated: 0,
            pending_commands: queue.command_count(),
            cache_flush_requested: false,
            gas_blend_update_requested: false,
            busy_check_requested: false,
            busy_commands_rejected: 0,
            halted: queue.is_halted(),
            status: queue.status(),
            last_result: queue.last_result(),
            error: None,
        };

        if !queue.is_halted() {
            while let Some(command) = queue.consume_next() {
                report.commands_consumed = report.commands_consumed.saturating_add(1);
                report.busy_check_requested |= command.fail_if_busy;
                if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
                    eprintln!(
                        "  gx command id={:#x} args={:x?} rendering_right={client_has_rendering_right}",
                        command.command_id, command.arguments
                    );
                }

                if client_has_rendering_right
                    && self
                        .gsp_busy_state
                        .rejects(command.command_id, command.fail_if_busy)
                {
                    report.busy_commands_rejected = report.busy_commands_rejected.saturating_add(1);
                    let error = GspGxCommandQueueError::CommandBusy {
                        command_id: command.command_id,
                        busy_commands_mask: self.gsp_busy_state.command_mask,
                        fail_if_busy: command.fail_if_busy,
                    };
                    queue.mark_error(None);
                    queue.halt();
                    report.error = Some(error);
                    break;
                }

                if client_has_rendering_right {
                    self.gsp_busy_state.begin(command.command_id);
                }

                let dispatch_result = match command.command_id {
                    GSP_GX_COMMAND_REQUEST_DMA => {
                        let arguments = command
                            .request_dma()
                            .expect("command ID was checked immediately above");
                        report.flush_source_requested |= arguments.flush_source;
                        if client_has_rendering_right {
                            self.dispatch_gsp_dma_request(arguments).and_then(|()| {
                                report.dma_requests_completed =
                                    report.dma_requests_completed.saturating_add(1);
                                self.dispatch_gsp_interrupt(GspInterruptId::Dma)
                                    .map(|_| ())
                                    .map_err(|error| {
                                        GspGxCommandQueueError::ProcessMemory(error.to_string())
                                    })
                            })
                        } else {
                            Ok(())
                        }
                    }
                    GSP_GX_COMMAND_PROCESS_COMMAND_LIST => {
                        let arguments = command
                            .process_command_list()
                            .expect("command ID was checked immediately above");
                        report.cache_flush_requested |= arguments.flush_buffer;
                        report.gas_blend_update_requested |= arguments.update_gas_blend;
                        if client_has_rendering_right {
                            self.dispatch_gsp_process_command_list(arguments).map(|()| {
                                report.command_lists_submitted =
                                    report.command_lists_submitted.saturating_add(1);
                            })
                        } else {
                            Ok(())
                        }
                    }
                    GSP_GX_COMMAND_MEMORY_FILL => {
                        let arguments = command
                            .memory_fill()
                            .expect("command ID was checked immediately above");
                        if client_has_rendering_right {
                            self.dispatch_gsp_memory_fill(arguments)
                                .and_then(|completed_mask| {
                                    report.memory_fills_completed = report
                                        .memory_fills_completed
                                        .saturating_add(completed_mask.count_ones() as u8);
                                    let completion_interrupt = if completed_mask & 1 != 0 {
                                        Some(GspInterruptId::Psc0)
                                    } else if completed_mask & 2 != 0 {
                                        Some(GspInterruptId::Psc1)
                                    } else {
                                        None
                                    };
                                    if let Some(interrupt) = completion_interrupt {
                                        let dispatch = self
                                            .dispatch_gsp_interrupt(interrupt)
                                            .map_err(|error| {
                                                GspGxCommandQueueError::ProcessMemory(
                                                    error.to_string(),
                                                )
                                            })?;
                                        if dispatch.deliveries.iter().any(|delivery| {
                                            matches!(
                                                delivery.push_result,
                                                GspInterruptQueuePushResult::Queued { .. }
                                            )
                                        }) {
                                            self.gsp_busy_state
                                                .complete(GSP_GX_COMMAND_MEMORY_FILL);
                                        }
                                        Ok(())
                                    } else {
                                        Ok(())
                                    }
                                })
                        } else {
                            Ok(())
                        }
                    }
                    GSP_GX_COMMAND_DISPLAY_TRANSFER => {
                        let arguments = command
                            .display_transfer()
                            .expect("command ID was checked immediately above");
                        if client_has_rendering_right {
                            self.dispatch_gsp_display_transfer(arguments)
                                .and_then(|signals_ppf| {
                                    if let Some((shared_memory_base, client_id)) = client_context {
                                        self.update_lcd_from_gsp_shared_memory(
                                            shared_memory_base,
                                            client_id,
                                        )?;
                                    }
                                    report.display_transfers_completed =
                                        report.display_transfers_completed.saturating_add(1);
                                    if signals_ppf {
                                        let dispatch = self
                                            .dispatch_gsp_interrupt(GspInterruptId::Ppf)
                                            .map_err(|error| {
                                                GspGxCommandQueueError::DisplayTransfer(
                                                    error.to_string(),
                                                )
                                            })?;
                                        if dispatch.deliveries.iter().any(|delivery| {
                                            matches!(
                                                delivery.push_result,
                                                GspInterruptQueuePushResult::Queued { .. }
                                            )
                                        }) {
                                            self.gsp_busy_state
                                                .complete(GSP_GX_COMMAND_DISPLAY_TRANSFER);
                                        }
                                        Ok(())
                                    } else {
                                        Ok(())
                                    }
                                })
                        } else {
                            Ok(())
                        }
                    }
                    GSP_GX_COMMAND_FLUSH_CACHE_REGIONS => {
                        let arguments = command
                            .flush_cache_regions()
                            .expect("command ID was checked immediately above");
                        report.cache_flush_requested = true;
                        if client_has_rendering_right {
                            self.validate_gsp_cache_regions(arguments, &mut report)
                                .map(|()| {
                                    self.gsp_busy_state
                                        .complete(GSP_GX_COMMAND_FLUSH_CACHE_REGIONS);
                                })
                        } else {
                            Err(GspGxCommandQueueError::RenderingRightRequired)
                        }
                    }
                    GSP_GX_COMMAND_TEXTURE_COPY => {
                        let arguments = command
                            .texture_copy()
                            .expect("command ID was checked immediately above");
                        if client_has_rendering_right {
                            self.dispatch_gsp_texture_copy(arguments).and_then(|()| {
                                report.texture_copies_completed =
                                    report.texture_copies_completed.saturating_add(1);
                                let dispatch = self
                                    .dispatch_gsp_interrupt(GspInterruptId::Ppf)
                                    .map_err(|error| {
                                        GspGxCommandQueueError::TextureCopy(error.to_string())
                                    })?;
                                if dispatch.deliveries.iter().any(|delivery| {
                                    matches!(
                                        delivery.push_result,
                                        GspInterruptQueuePushResult::Queued { .. }
                                    )
                                }) {
                                    self.gsp_busy_state.complete(GSP_GX_COMMAND_TEXTURE_COPY);
                                }
                                Ok(())
                            })
                        } else {
                            Ok(())
                        }
                    }
                    command_id => Err(GspGxCommandQueueError::UnsupportedCommand { command_id }),
                };

                if let Err(error) = dispatch_result {
                    let result = match &error {
                        GspGxCommandQueueError::RenderingRightRequired => Some(RESULT_GSP_NO_RIGHT),
                        GspGxCommandQueueError::InvalidCacheRegionRange { .. }
                        | GspGxCommandQueueError::InvalidCommandListAddress { .. }
                        | GspGxCommandQueueError::InvalidCommandListSize { .. }
                        | GspGxCommandQueueError::InvalidMemoryFillRange { .. }
                        | GspGxCommandQueueError::InvalidDisplayTransferAddress { .. }
                        | GspGxCommandQueueError::InvalidDmaRange { .. }
                        | GspGxCommandQueueError::InvalidTextureCopyAddress { .. } => {
                            Some(GSP_INVALID_ADDRESS_RESULT)
                        }
                        _ => None,
                    };
                    queue.mark_error(result);
                    queue.halt();
                    report.error = Some(error);
                    break;
                }

                if command.stop_after {
                    queue.halt();
                    break;
                }
            }
        }

        report.pending_commands = queue.command_count();
        report.halted = queue.is_halted();
        report.status = queue.status();
        report.last_result = queue.last_result();
        report
    }

    fn framebuffer_info_error(reason: impl Into<String>) -> GspGxCommandQueueError {
        GspGxCommandQueueError::DisplayTransfer(format!("GSP framebuffer info: {}", reason.into()))
    }

    fn read_gsp_framebuffer_info(
        &mut self,
        shared_memory_base: u32,
        client_id: u8,
        panel: LcdPanel,
    ) -> std::result::Result<Option<PendingGspFramebufferInfo>, GspGxCommandQueueError> {
        if client_id >= crate::gpu::GSP_INTERRUPT_QUEUE_CLIENT_COUNT {
            return Err(Self::framebuffer_info_error(format!(
                "invalid client slot {client_id}"
            )));
        }
        let panel_offset = match panel {
            LcdPanel::Top => GSP_TOP_FRAMEBUFFER_INFO_OFFSET,
            LcdPanel::Bottom => GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET,
        };
        let client_offset = u32::from(client_id)
            .checked_mul(GSP_FRAMEBUFFER_INFO_CLIENT_STRIDE)
            .ok_or_else(|| Self::framebuffer_info_error("client offset overflowed"))?;
        let info_address = shared_memory_base
            .checked_add(panel_offset)
            .and_then(|address| address.checked_add(client_offset))
            .ok_or_else(|| Self::framebuffer_info_error("header address overflowed"))?;

        let mut header = [0u8; GSP_FRAMEBUFFER_INFO_HEADER_SIZE as usize];
        self.ncsd_session
            .as_mut()
            .ok_or_else(|| Self::framebuffer_info_error("ARM11 process session is unavailable"))?
            .read_memory_bytes(info_address, &mut header)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        if header[1] & GSP_FRAMEBUFFER_INFO_NEW_DATA == 0 {
            return Ok(None);
        }

        let index = header[0];
        if index > 1 {
            return Err(Self::framebuffer_info_error(format!(
                "entry index {index} is outside the two-entry ring"
            )));
        }
        let entry_offset = GSP_FRAMEBUFFER_INFO_HEADER_SIZE
            .checked_add(u32::from(index) * GSP_FRAMEBUFFER_INFO_ENTRY_SIZE)
            .ok_or_else(|| Self::framebuffer_info_error("entry offset overflowed"))?;
        let entry_address = info_address
            .checked_add(entry_offset)
            .ok_or_else(|| Self::framebuffer_info_error("entry address overflowed"))?;
        let mut entry = [0u8; GSP_FRAMEBUFFER_INFO_ENTRY_SIZE as usize];
        self.ncsd_session
            .as_mut()
            .ok_or_else(|| Self::framebuffer_info_error("ARM11 process session is unavailable"))?
            .read_memory_bytes(entry_address, &mut entry)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;

        let word = |index: usize| {
            u32::from_le_bytes(
                entry[index * 4..index * 4 + 4]
                    .try_into()
                    .expect("framebuffer-info entry contains seven complete words"),
            )
        };
        let active_buffer = word(0);
        if active_buffer > 1 {
            return Err(Self::framebuffer_info_error(format!(
                "active framebuffer index {active_buffer} is invalid"
            )));
        }
        let format = word(4);
        let format_id = format & 0x7;
        if format_id > 4 {
            return Err(Self::framebuffer_info_error(format!(
                "pixel format {format_id} is unsupported"
            )));
        }
        let interlace = (format >> 4) & 0x3;
        if interlace != 0 {
            return Err(Self::framebuffer_info_error(format!(
                "interlace mode {interlace} is not implemented"
            )));
        }

        Ok(Some(PendingGspFramebufferInfo {
            panel,
            flags_address: info_address + 1,
            cleared_flags: header[1] & !GSP_FRAMEBUFFER_INFO_NEW_DATA,
            active_buffer,
            left_address: word(1),
            right_address: word(2),
            stride: word(3),
            format,
            status: word(5),
        }))
    }

    fn resolve_gsp_framebuffer_info(
        &self,
        info: PendingGspFramebufferInfo,
    ) -> std::result::Result<ResolvedGspFramebufferInfo, GspGxCommandQueueError> {
        let (width, height) = match info.panel {
            LcdPanel::Top => (
                crate::video::TOP_SCREEN_WIDTH,
                crate::video::TOP_SCREEN_HEIGHT,
            ),
            LcdPanel::Bottom => (
                crate::video::BOTTOM_SCREEN_WIDTH,
                crate::video::BOTTOM_SCREEN_HEIGHT,
            ),
        };
        let bytes_per_pixel = match info.format & 0x7 {
            0 => 4usize,
            1 => 3,
            2..=4 => 2,
            _ => unreachable!("pixel format was validated while parsing"),
        };
        let row_bytes = width
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| Self::framebuffer_info_error("framebuffer row size overflowed"))?;
        // A stride that fits one 240-pixel column but not a full row selects the
        // native column-major layout (see `video::lcd`).
        let column_bytes = height * bytes_per_pixel;
        let column_major = info.stride != 0
            && (info.stride as usize) < row_bytes
            && (info.stride as usize) >= column_bytes;
        if info.stride & 0x8000_0000 != 0
            || (info.stride != 0
                && (info.stride & 0x7 != 0
                    || ((info.stride as usize) < row_bytes && !column_major)))
        {
            return Err(Self::framebuffer_info_error(format!(
                "invalid {:?} stride {:#010x} for a {row_bytes}-byte row",
                info.panel, info.stride
            )));
        }
        let source_length = if info.stride == 0 {
            row_bytes
        } else if column_major {
            (width - 1)
                .checked_mul(info.stride as usize)
                .and_then(|offset| offset.checked_add(column_bytes))
                .ok_or_else(|| Self::framebuffer_info_error("framebuffer range overflowed"))?
        } else {
            (height - 1)
                .checked_mul(info.stride as usize)
                .and_then(|offset| offset.checked_add(row_bytes))
                .ok_or_else(|| Self::framebuffer_info_error("framebuffer range overflowed"))?
        };
        let left_physical_address =
            self.resolve_gsp_physical_range(info.left_address, source_length)?;
        let right_physical_address = if info.panel == LcdPanel::Top {
            if info.right_address == 0 {
                left_physical_address
            } else {
                self.resolve_gsp_physical_range(info.right_address, source_length)?
            }
        } else {
            0
        };
        Ok(ResolvedGspFramebufferInfo {
            info,
            left_physical_address,
            right_physical_address,
        })
    }

    fn apply_gsp_framebuffer_info(
        &mut self,
        resolved: ResolvedGspFramebufferInfo,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let panel = resolved.info.panel;
        let (left_register, right_register) = match resolved.info.active_buffer {
            0 => (PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_B_FIRST),
            1 => (PDC_FRAMEBUFFER_A_SECOND, PDC_FRAMEBUFFER_B_SECOND),
            _ => unreachable!("active framebuffer was validated while parsing"),
        };
        self.lcd
            .write_register(panel, left_register, resolved.left_physical_address)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        if panel == LcdPanel::Top {
            self.lcd
                .write_register(panel, right_register, resolved.right_physical_address)
                .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        }
        // The inactive buffer may still hold address 0 (never published); the
        // controller reads it until the next vblank toggles buffers, so mirror
        // the new framebuffer there instead of letting scanout fault.
        let (other_left, other_right) = match resolved.info.active_buffer {
            0 => (PDC_FRAMEBUFFER_A_SECOND, PDC_FRAMEBUFFER_B_SECOND),
            _ => (PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_B_FIRST),
        };
        for (register, address) in [
            (other_left, resolved.left_physical_address),
            (other_right, resolved.right_physical_address),
        ] {
            if panel == LcdPanel::Bottom && register == other_right {
                continue;
            }
            let current = self
                .lcd
                .read_register(panel, register)
                .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
            if current == 0 {
                self.lcd
                    .write_register(panel, register, address)
                    .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
            }
        }
        for (register, value) in [
            (PDC_FRAMEBUFFER_FORMAT, resolved.info.format),
            (PDC_FRAMEBUFFER_STRIDE, resolved.info.stride),
            (PDC_FRAMEBUFFER_SELECT, resolved.info.status),
        ] {
            self.lcd
                .write_register(panel, register, value)
                .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        }
        // The GSP system module owns the display controllers: a panel is
        // turned on once an application has published a framebuffer for it.
        // Panels without a published framebuffer stay off.
        let control = self
            .lcd
            .read_register(panel, PDC_CONTROL)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        self.lcd
            .write_register(panel, PDC_CONTROL, control | PDC_CONTROL_ENABLED)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        Ok(())
    }

    fn toggle_lcd_framebuffer(
        &mut self,
        panel: LcdPanel,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let status = self
            .lcd
            .read_register(panel, PDC_FRAMEBUFFER_SELECT)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        self.lcd
            .write_register(panel, PDC_FRAMEBUFFER_SELECT, status ^ 1)
            .map_err(|error| Self::framebuffer_info_error(error.to_string()))
    }

    /// Applies newly published GSP framebuffer metadata after DisplayTransfer.
    ///
    /// The guest publishes two alternating metadata entries per panel. All
    /// selected framebuffer spans are translated and validated before either
    /// LCD controller is modified. A panel without new metadata toggles its
    /// next-buffer selector, matching the GSP's automatic buffer-swap behavior.
    fn update_lcd_from_gsp_shared_memory(
        &mut self,
        shared_memory_base: u32,
        client_id: u8,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let top = self.read_gsp_framebuffer_info(shared_memory_base, client_id, LcdPanel::Top)?;
        let bottom =
            self.read_gsp_framebuffer_info(shared_memory_base, client_id, LcdPanel::Bottom)?;
        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            let mut raw = [0u8; 0x100];
            if let Some(session) = self.ncsd_session.as_mut() {
                let _ = session.read_memory_bytes(shared_memory_base + 0x200, &mut raw);
            }
            for row in raw.chunks(0x20) {
                eprintln!("  gsp shm +0x200: {row:02x?}");
            }
        }
        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            eprintln!(
                "  gsp framebuffer info: top={:?} bottom={:?}",
                top.map(|i| (
                    i.active_buffer,
                    i.left_address,
                    i.right_address,
                    i.stride,
                    i.format
                )),
                bottom.map(|i| (
                    i.active_buffer,
                    i.left_address,
                    i.right_address,
                    i.stride,
                    i.format
                ))
            );
        }
        let resolved_top = top
            .map(|info| self.resolve_gsp_framebuffer_info(info))
            .transpose()?;
        let resolved_bottom = bottom
            .map(|info| self.resolve_gsp_framebuffer_info(info))
            .transpose()?;

        if let Some(info) = resolved_top {
            self.apply_gsp_framebuffer_info(info)?;
        } else {
            self.toggle_lcd_framebuffer(LcdPanel::Top)?;
        }
        if let Some(info) = resolved_bottom {
            self.apply_gsp_framebuffer_info(info)?;
        } else {
            self.toggle_lcd_framebuffer(LcdPanel::Bottom)?;
        }

        for info in [top, bottom].into_iter().flatten() {
            self.ncsd_session
                .as_mut()
                .ok_or_else(|| {
                    Self::framebuffer_info_error("ARM11 process session is unavailable")
                })?
                .write_memory_bytes(info.flags_address, &[info.cleared_flags])
                .map_err(|error| Self::framebuffer_info_error(error.to_string()))?;
        }
        if let Some(info) = top {
            self.gsp_display_capture_info[0] = GspDisplayCaptureInfo {
                active_buffer: info.active_buffer,
                address_left: info.left_address,
                address_right: info.right_address,
                format: info.format,
                stride: info.stride,
                status: info.status,
            };
            self.gsp_force_buffer_swap[0] = false;
        }
        if let Some(info) = bottom {
            self.gsp_display_capture_info[1] = GspDisplayCaptureInfo {
                active_buffer: info.active_buffer,
                address_left: info.left_address,
                address_right: info.right_address,
                format: info.format,
                stride: info.stride,
                status: info.status,
            };
            self.gsp_force_buffer_swap[1] = false;
        }
        Ok(())
    }

    /// Resolves one GSP-visible virtual address to the physical memory backing.
    ///
    /// VRAM is available at its physical address and at the legacy application
    /// alias. All other process addresses go through the DMA map populated by
    /// ControlMemory.
    fn resolve_gsp_physical_range(
        &self,
        address: u32,
        length: usize,
    ) -> std::result::Result<u32, GspGxCommandQueueError> {
        const GSP_VRAM_ALIAS: u32 = 0x1F00_0000;
        let end = u64::from(address)
            .checked_add(length as u64)
            .ok_or(GspGxCommandQueueError::InvalidDisplayTransferAddress { address })?;
        let start = u64::from(address);
        let physical_vram_end = u64::from(VRAM_BASE) + u64::from(VRAM_SIZE);
        let alias_vram_end = u64::from(GSP_VRAM_ALIAS) + u64::from(VRAM_SIZE);

        let physical_address = if start >= u64::from(VRAM_BASE) && end <= physical_vram_end {
            address
        } else if start >= u64::from(GSP_VRAM_ALIAS) && end <= alias_vram_end {
            VRAM_BASE + (address - GSP_VRAM_ALIAS)
        } else {
            self.gpu_address_space
                .resolve_physical_range(&self.physical_memory, address, length)
                .map_err(|_| GspGxCommandQueueError::InvalidDisplayTransferAddress { address })?
                .physical_address
        };
        self.physical_memory
            .validate_range(physical_address, length)
            .map_err(|_| GspGxCommandQueueError::InvalidDisplayTransferAddress { address })?;
        Ok(physical_address)
    }

    /// Executes one bounded GX RequestDMA operation.
    ///
    /// Both complete ranges are translated and validated before any memory is
    /// changed. Staging the source gives overlapping copies deterministic
    /// memmove semantics. When requested, the ARM11 source range is cleaned and
    /// invalidated before the DMA backend reads shared physical memory.
    fn dispatch_gsp_dma_request(
        &mut self,
        command: GspDmaRequest,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        if command.size_bytes == 0 {
            return Err(GspGxCommandQueueError::InvalidDmaRange {
                source_address: command.source_address,
                destination_address: command.destination_address,
                size_bytes: command.size_bytes,
            });
        }
        let size_bytes = command.size_bytes as usize;
        if size_bytes > MAX_GSP_DMA_BYTES {
            return Err(GspGxCommandQueueError::DmaTooLarge {
                size_bytes: command.size_bytes,
                maximum_bytes: MAX_GSP_DMA_BYTES,
            });
        }

        let source_physical = self
            .resolve_gsp_physical_range(command.source_address, size_bytes)
            .map_err(|_| GspGxCommandQueueError::InvalidDmaRange {
                source_address: command.source_address,
                destination_address: command.destination_address,
                size_bytes: command.size_bytes,
            })?;
        let destination_physical = self
            .resolve_gsp_physical_range(command.destination_address, size_bytes)
            .map_err(|_| GspGxCommandQueueError::InvalidDmaRange {
                source_address: command.source_address,
                destination_address: command.destination_address,
                size_bytes: command.size_bytes,
            })?;

        let source_is_vram = source_physical >= VRAM_BASE
            && u64::from(source_physical) < u64::from(VRAM_BASE) + u64::from(VRAM_SIZE);
        if command.flush_source && !source_is_vram {
            if let Some(session) = self.ncsd_session.as_mut() {
                session
                    .flush_process_data_cache(command.source_address, command.size_bytes)
                    .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
                // DMA is an external observer: finish the CPU writeback queue
                // before staging the source bytes from physical memory.
                session
                    .drain_write_buffer()
                    .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
            }
        }

        let mut staged = Vec::new();
        staged
            .try_reserve_exact(size_bytes)
            .map_err(|_| GspGxCommandQueueError::DmaAllocationFailed { size_bytes })?;
        staged.resize(size_bytes, 0);
        self.physical_memory
            .read(source_physical, &mut staged)
            .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
        self.physical_memory
            .write(destination_physical, &staged)
            .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))
    }

    /// Executes one DisplayTransfer operation and reports whether the format
    /// pair triggers a PPF completion interrupt.
    ///
    /// Destination bytes are committed synchronously before returning; event
    /// delivery is kept separate from transfer completion.
    fn dispatch_gsp_display_transfer(
        &mut self,
        command: GspDisplayTransfer,
    ) -> std::result::Result<bool, GspGxCommandQueueError> {
        if command.input_address & 7 != 0 {
            return Err(GspGxCommandQueueError::InvalidDisplayTransferAddress {
                address: command.input_address,
            });
        }
        if command.output_address & 7 != 0 {
            return Err(GspGxCommandQueueError::InvalidDisplayTransferAddress {
                address: command.output_address,
            });
        }

        let mut request = DisplayTransferRequest {
            input_address: command.input_address,
            output_address: command.output_address,
            input_width: command.input_width(),
            input_height: command.input_height(),
            output_width: command.output_width(),
            output_height: command.output_height(),
            flags: command.flags,
        };
        let (source_length, destination_length) = display_transfer_buffer_sizes(request)
            .map_err(|error| GspGxCommandQueueError::DisplayTransfer(error.to_string()))?;
        request.input_address =
            self.resolve_gsp_physical_range(command.input_address, source_length)?;
        request.output_address =
            self.resolve_gsp_physical_range(command.output_address, destination_length)?;

        let report = execute_display_transfer(&mut self.physical_memory, request)
            .map_err(|error| GspGxCommandQueueError::DisplayTransfer(error.to_string()))?;
        Ok(display_transfer_signals_ppf(
            command.flags,
            report.source_format,
            report.destination_format,
        ))
    }

    /// Validates the non-empty address ranges supplied to GX FlushCacheRegions.
    ///
    /// FCRAM spans are cleaned and invalidated through the owning ARM11 process.
    /// VRAM spans are validated only because this model does not cache device memory.
    fn validate_gsp_cache_regions(
        &mut self,
        command: GspFlushCacheRegions,
        report: &mut GspGxCommandQueueReport,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        for region in command.regions {
            if region.size_bytes == 0 {
                break;
            }
            let physical = self
                .resolve_gsp_physical_range(region.address, region.size_bytes as usize)
                .map_err(|_| GspGxCommandQueueError::InvalidCacheRegionRange {
                    address: region.address,
                    size_bytes: region.size_bytes,
                })?;
            let is_vram = physical >= VRAM_BASE
                && u64::from(physical) < u64::from(VRAM_BASE) + u64::from(VRAM_SIZE);
            if !is_vram {
                if let Some(session) = self.ncsd_session.as_mut() {
                    session
                        .flush_process_data_cache(region.address, region.size_bytes)
                        .map_err(|error| {
                            GspGxCommandQueueError::ProcessMemory(error.to_string())
                        })?;
                    session.drain_write_buffer().map_err(|error| {
                        GspGxCommandQueueError::ProcessMemory(error.to_string())
                    })?;
                }
            }
            report.cache_regions_validated = report.cache_regions_validated.saturating_add(1);
        }
        Ok(())
    }

    /// Executes one raw GSP TextureCopy operation.
    ///
    /// The transfer engine copies bytes without format conversion. Gap mode
    /// is limited to equal per-row copy widths; unsupported or unmapped spans
    /// fail before destination memory is modified.
    fn dispatch_gsp_texture_copy(
        &mut self,
        command: GspTextureCopy,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let request = TextureCopyRequest {
            source_address: command.source_address,
            destination_address: command.destination_address,
            size_bytes: command.size_bytes,
            source_line_width_and_gap: command.source_line_width_and_gap,
            destination_line_width_and_gap: command.destination_line_width_and_gap,
            flags: command.flags,
        };
        execute_texture_copy(&mut self.physical_memory, &self.gpu_address_space, request)
            .map(|_| ())
            .map_err(|error| match error {
                TextureCopyError::InvalidAddress { address }
                | TextureCopyError::MisalignedAddress { address } => {
                    GspGxCommandQueueError::InvalidTextureCopyAddress { address }
                }
                TextureCopyError::AddressOverflow { base, .. } => {
                    GspGxCommandQueueError::InvalidTextureCopyAddress { address: base }
                }
                other => GspGxCommandQueueError::TextureCopy(other.to_string()),
            })
    }

    /// Executes the two optional buffers of one GX MemoryFill command.
    ///
    /// The original 3DS exposes the fill units over VRAM. Both ranges are
    /// validated and prepared before either buffer is modified, preventing a
    /// malformed second buffer from leaving a partially completed command.
    fn dispatch_gsp_memory_fill(
        &mut self,
        fill: GspMemoryFill,
    ) -> std::result::Result<u8, GspGxCommandQueueError> {
        let first = self.prepare_gsp_memory_fill_buffer(fill.buffers[0])?;
        let second = self.prepare_gsp_memory_fill_buffer(fill.buffers[1])?;

        let mut completed_mask = 0u8;
        for (index, prepared) in [first, second].into_iter().enumerate() {
            if let Some((physical_address, bytes)) = prepared {
                self.physical_memory
                    .write(physical_address, &bytes)
                    .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
                completed_mask |= 1 << index;
            }
        }
        Ok(completed_mask)
    }

    fn prepare_gsp_memory_fill_buffer(
        &self,
        buffer: GspMemoryFillBuffer,
    ) -> std::result::Result<Option<(u32, Vec<u8>)>, GspGxCommandQueueError> {
        if buffer.start_address == 0 || !buffer.is_triggered() {
            return Ok(None);
        }
        if buffer.start_address & 7 != 0
            || buffer.end_address & 7 != 0
            || buffer.start_address >= buffer.end_address
        {
            return Err(GspGxCommandQueueError::InvalidMemoryFillRange {
                start_address: buffer.start_address,
                end_address: buffer.end_address,
            });
        }

        let guest_vram_base = 0x1F00_0000u32;
        let guest_vram_end = u64::from(guest_vram_base) + u64::from(VRAM_SIZE);
        let physical_vram_end = u64::from(VRAM_BASE) + u64::from(VRAM_SIZE);
        let start = u64::from(buffer.start_address);
        let end = u64::from(buffer.end_address);
        let physical_address = if start >= u64::from(VRAM_BASE) && end <= physical_vram_end {
            buffer.start_address
        } else if start >= u64::from(guest_vram_base) && end <= guest_vram_end {
            VRAM_BASE + (buffer.start_address - guest_vram_base)
        } else {
            return Err(GspGxCommandQueueError::InvalidMemoryFillRange {
                start_address: buffer.start_address,
                end_address: buffer.end_address,
            });
        };

        let length = usize::try_from(end - start).map_err(|_| {
            GspGxCommandQueueError::InvalidMemoryFillRange {
                start_address: buffer.start_address,
                end_address: buffer.end_address,
            }
        })?;
        self.physical_memory
            .validate_range(physical_address, length)
            .map_err(|_| GspGxCommandQueueError::InvalidMemoryFillRange {
                start_address: buffer.start_address,
                end_address: buffer.end_address,
            })?;

        let element_width = buffer.element_width_bytes().ok_or(
            GspGxCommandQueueError::UnsupportedMemoryFillWidth {
                control: buffer.control,
            },
        )?;
        let pattern = buffer.fill_value.to_le_bytes();
        let mut bytes = vec![0u8; length];
        for chunk in bytes.chunks_mut(element_width) {
            chunk.copy_from_slice(&pattern[..chunk.len()]);
        }
        Ok(Some((physical_address, bytes)))
    }

    fn dispatch_gsp_process_command_list(
        &mut self,
        command: GspProcessCommandList,
    ) -> std::result::Result<(), GspGxCommandQueueError> {
        let address = command.buffer_address;
        let size_bytes = command.buffer_size_bytes;
        if address & 7 != 0 {
            return Err(GspGxCommandQueueError::InvalidCommandListAddress {
                address,
                size_bytes,
            });
        }
        if size_bytes == 0 || size_bytes & 7 != 0 {
            return Err(GspGxCommandQueueError::InvalidCommandListSize { size_bytes });
        }
        let maximum_bytes = MAX_PICA_COMMAND_WORDS * 4;
        if u64::from(size_bytes) > maximum_bytes as u64 {
            return Err(GspGxCommandQueueError::CommandListTooLarge {
                size_bytes,
                maximum_bytes,
            });
        }
        let end = u64::from(address) + u64::from(size_bytes);
        if end > 0x1_0000_0000 {
            return Err(GspGxCommandQueueError::AddressOverflow {
                base: address,
                offset: u64::from(size_bytes),
            });
        }

        let word_count = usize::try_from(size_bytes / 4).map_err(|_| {
            GspGxCommandQueueError::CommandListTooLarge {
                size_bytes,
                maximum_bytes,
            }
        })?;

        let physical_address =
            if address >= VRAM_BASE && end <= u64::from(VRAM_BASE) + u64::from(VRAM_SIZE) {
                self.physical_memory
                    .validate_range(address, size_bytes as usize)
                    .map_err(|_| GspGxCommandQueueError::InvalidCommandListAddress {
                        address,
                        size_bytes,
                    })?;
                address
            } else {
                self.gpu_address_space
                    .resolve_physical_range(&self.physical_memory, address, size_bytes as usize)
                    .map_err(|_| GspGxCommandQueueError::InvalidCommandListAddress {
                        address,
                        size_bytes,
                    })?
                    .physical_address
            };

        let command_list_is_vram = physical_address >= VRAM_BASE
            && u64::from(physical_address) < u64::from(VRAM_BASE) + u64::from(VRAM_SIZE);
        if command.flush_buffer && !command_list_is_vram {
            if let Some(session) = self.ncsd_session.as_mut() {
                session
                    .flush_process_data_cache(address, size_bytes)
                    .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
                session
                    .drain_write_buffer()
                    .map_err(|error| GspGxCommandQueueError::ProcessMemory(error.to_string()))?;
            }
        }

        if std::env::var_os("ACERIS_TRACE_SVC").is_some() {
            let mut raw = vec![0u8; size_bytes as usize];
            if self
                .physical_memory
                .read(physical_address, &mut raw)
                .is_ok()
            {
                let words: Vec<String> = raw
                    .chunks_exact(4)
                    .map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
                    .collect();
                eprintln!("  pica list @ {address:#x}: {}", words.join(" "));
            }
        }
        self.submit_pica_command_list_from_physical_memory(physical_address, word_count)
            .map_err(|error| GspGxCommandQueueError::CommandListSubmission {
                reason: error.to_string(),
            })?;
        Ok(())
    }

    /// Executes the current title's enabled codes after the guest CPU phase.
    fn apply_active_cheats(&mut self) {
        let Some(identity) = self.game_identity else {
            return;
        };
        let Some(definitions) = self.cheats.get(&identity) else {
            return;
        };
        if definitions.is_empty() {
            return;
        }
        let Some(session) = self.ncsd_session.as_mut() else {
            return;
        };
        let mut memory = ProcessSessionCheatMemory(session);
        crate::cheats::run_frame(definitions, &mut memory);
    }

    /// Advances one frame using a caller-supplied ARM11 instruction budget.
    ///
    /// The budget is deterministic but not cycle-accurate. The development
    /// display currently provides RGBA8 output surfaces; rendering commands
    /// must be connected to those surfaces by later PICA200 pipeline stages.
    pub fn run_frame_with_budget(
        &mut self,
        instruction_budget: usize,
    ) -> Result<SystemFrameReport> {
        if self.azahar.is_some() {
            return self.run_azahar_frame();
        }
        if self.image.is_none() {
            return Err(Error::NoImageLoaded);
        }

        self.update_hid(true)?;
        self.update_ir_rst()?;
        // While the DSP runs, the frame is cut into slices at DSP-frame
        // boundaries so the guest audio thread can answer each pipe interrupt.
        let dsp_frames = self
            .dsp
            .engine
            .as_mut()
            .map_or(0, |engine| engine.frames_due(NOMINAL_FRAME_DURATION_NS));
        let slices = u64::from(dsp_frames.max(1));
        let mut instructions_executed = 0u64;
        let mut stop_reason = Arm11RunStopReason::InstructionBudgetExhausted;
        for slice in 0..slices {
            let share = instruction_budget / slices as usize
                + if slice + 1 == slices {
                    instruction_budget % slices as usize
                } else {
                    0
                };
            let slice_ns = NOMINAL_FRAME_DURATION_NS / slices
                + if slice + 1 == slices {
                    NOMINAL_FRAME_DURATION_NS % slices
                } else {
                    0
                };
            let report = self.run_timed_slice(share, slice_ns)?;
            instructions_executed =
                instructions_executed.saturating_add(report.instructions_executed);
            stop_reason = report.stop_reason;
            if dsp_frames > 0 {
                self.run_dsp_frame()?;
            }
            self.run_csnd(
                NOMINAL_FRAME_DURATION_NS / slices
                    + if slice + 1 == slices {
                        NOMINAL_FRAME_DURATION_NS % slices
                    } else {
                        0
                    },
            );
        }
        let cpu_report = Arm11RunReport {
            instructions_executed,
            stop_reason,
        };

        self.apply_active_cheats();

        // The MCU LED controller runs at 512 Hz while the machine clock
        // advances in deterministic frame-sized intervals.
        self.mcu_rtc
            .advance_time(NOMINAL_FRAME_DURATION_NS, self.battery_state.is_critical());

        let gpu_command_lists_submitted = self.process_pending_pica_command_buffers()?;
        let lcd_screens_scanned_out = self.scanout_lcd()?;
        let frame_number = self.display.present();
        self.lcd.advance_vblank();
        let gsp_interrupt_deliveries = self.dispatch_frame_vblank_interrupts()?;
        self.update_shared_page();
        Ok(SystemFrameReport {
            frame_number,
            instructions_executed: cpu_report.instructions_executed,
            cpu_stop_reason: cpu_report.stop_reason,
            gpu_command_lists_submitted,
            lcd_screens_scanned_out,
            elapsed_virtual_time_ns: NOMINAL_FRAME_DURATION_NS,
            gsp_interrupt_deliveries,
        })
    }

    fn run_azahar_frame(&mut self) -> Result<SystemFrameReport> {
        let input = azahar_input_from_snapshot(self.input.snapshot());
        let (frame, audio, message, shutdown) = {
            let runtime = self.azahar.as_mut().ok_or(Error::NoImageLoaded)?;
            runtime.set_input(input);
            let frame = runtime
                .run_frame()
                .map_err(|error| Error::Backend(error.to_string()))?;
            (
                frame,
                runtime.take_audio_samples(),
                runtime.take_message(),
                runtime.shutdown_requested(),
            )
        };

        if let Some(frame) = frame {
            copy_azahar_frame(&frame, &mut self.display)?;
            self.apply_gsp_lcd_force_black();
        }
        self.azahar_audio_samples.extend(audio);
        if message.is_some() {
            self.azahar_message = message;
        }
        if shutdown {
            self.azahar_shutdown_requested = true;
            return Err(Error::Backend(
                self.azahar_message
                    .clone()
                    .unwrap_or_else(|| "Azahar requested shutdown".to_owned()),
            ));
        }

        let frame_number = self.display.present();
        Ok(SystemFrameReport {
            frame_number,
            instructions_executed: 0,
            cpu_stop_reason: Arm11RunStopReason::InstructionBudgetExhausted,
            gpu_command_lists_submitted: 0,
            lcd_screens_scanned_out: 0,
            elapsed_virtual_time_ns: NOMINAL_FRAME_DURATION_NS,
            gsp_interrupt_deliveries: 0,
        })
    }

    /// Runs up to `budget` instructions inside a `slice_ns` window of virtual
    /// time, then leaves the clock exactly `slice_ns` later.
    ///
    /// Virtual time follows the work done (one instruction is charged as one
    /// 268 MHz cycle). When every thread is blocked, the clock jumps to the
    /// next sleep/timer/timeout deadline inside the window and execution
    /// continues, so a thread sleeping 1 ms runs about 16 times per frame
    /// rather than once. This approximates cycle-driven timing; it is not
    /// cycle-accurate.
    fn run_timed_slice(&mut self, budget: usize, slice_ns: u64) -> Result<Arm11RunReport> {
        let now = |system: &Self| {
            system
                .ncsd_session
                .as_ref()
                .map_or(0, |session| session.virtual_time_ns())
        };
        let advance = |system: &mut Self, nanoseconds: u64| -> Result<()> {
            let session = system.ncsd_session.as_mut().ok_or(Error::Unimplemented(
                "a prepared ARM11 process session is required for frame execution",
            ))?;
            if nanoseconds > 0 {
                session.advance_time(nanoseconds);
            }
            system.cpu = session.core().clone();
            Ok(())
        };
        let end = now(self).saturating_add(slice_ns);
        if let Some(session) = self.ncsd_session.as_mut() {
            session.begin_time_slice(Some(end));
        }
        let mut executed = 0u64;
        let mut stop_reason = Arm11RunStopReason::InstructionBudgetExhausted;
        loop {
            let remaining = budget.saturating_sub(usize::try_from(executed).unwrap_or(usize::MAX));
            if remaining == 0 {
                break;
            }
            let report = self.run_instructions(remaining)?;
            executed = executed.saturating_add(report.instructions_executed);
            stop_reason = report.stop_reason;
            let charged = (u128::from(report.instructions_executed) * 1_000_000_000
                / u128::from(ARM11_TICKS_PER_SECOND)) as u64;
            let current = now(self);
            advance(self, charged.min(end.saturating_sub(current)))?;
            if stop_reason != Arm11RunStopReason::NoRunnableThread {
                if report.instructions_executed == 0
                    || stop_reason != Arm11RunStopReason::InstructionBudgetExhausted
                {
                    break;
                }
                continue;
            }
            let current = now(self);
            let deadline = self
                .ncsd_session
                .as_ref()
                .and_then(|session| session.next_deadline_ns());
            match deadline {
                Some(deadline) if deadline < end => {
                    // At least 1 ns so the clock always moves toward `end`.
                    advance(self, deadline.saturating_sub(current).max(1))?;
                }
                _ => break,
            }
        }
        let current = now(self);
        advance(self, end.saturating_sub(current))?;
        if let Some(session) = self.ncsd_session.as_mut() {
            session.begin_time_slice(None);
        }
        Ok(Arm11RunReport {
            instructions_executed: executed,
            stop_reason,
        })
    }

    fn dispatch_frame_vblank_interrupts(&mut self) -> Result<u8> {
        self.apply_gsp_capture_info_swap(LcdPanel::Top)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "GSP top capture framebuffer update failed: {error}"
                )))
            })?;
        self.apply_gsp_capture_info_swap(LcdPanel::Bottom)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "GSP bottom capture framebuffer update failed: {error}"
                )))
            })?;

        let top = self
            .dispatch_gsp_interrupt(GspInterruptId::Pdc0)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "GSP PDC0 interrupt delivery failed: {error}"
                )))
            })?;
        let bottom = self
            .dispatch_gsp_interrupt(GspInterruptId::Pdc1)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "GSP PDC1 interrupt delivery failed: {error}"
                )))
            })?;

        // Save/RestoreVramSysArea complete only after the framebuffer state
        // has reached this VBlank boundary, matching the upstream callback path.
        self.wake_pending_gsp_vram_sys_area_requests()?;
        let deliveries = top.deliveries.len().saturating_add(bottom.deliveries.len());
        Ok(u8::try_from(deliveries).unwrap_or(u8::MAX))
    }

    /// Sets whether the emulated console reports headphones as connected.
    ///
    /// Mirrors Azahar's `simulate_headphones_plugged` audio setting. The
    /// frontend owns persistence and should apply its configured value here.
    pub fn set_simulate_headphones_plugged(&mut self, enabled: bool) {
        self.simulate_headphones_plugged = enabled;
    }

    /// Sets the 3D slider position games read from the shared page.
    pub fn set_3d_slider(&mut self, value: f32) {
        self.slider_3d = value.clamp(0.0, 1.0);
    }

    /// Applies a host-reported battery state; 1 is critical and 5 is full.
    pub fn set_battery_state(&mut self, mut state: crate::services::mcu::BatteryState) {
        state.charge_level = state.charge_level.clamp(1, 5);
        self.battery_state = state;
        self.update_shared_page();
    }

    pub const fn battery_state(&self) -> crate::services::mcu::BatteryState {
        self.battery_state
    }

    /// Current MCU notification LED duty-cycle color (RGB, 0..255 per channel).
    pub const fn info_led_color(&self) -> [u8; 3] {
        self.mcu_rtc.color()
    }

    /// Refreshes the shared page: date/time (written to the inactive slot,
    /// then published by flipping the selector), 3D slider/LED and battery.
    ///
    /// Layout from 3dbrew "Configuration Memory" (shared page section);
    /// not hardware-verified.
    fn update_shared_page(&mut self) {
        let (Some(page), Some(session)) = (self.shared_page.as_ref(), self.ncsd_session.as_ref())
        else {
            return;
        };
        let tick = session.system_tick();
        let elapsed_ms = tick / (ARM11_TICKS_PER_SECOND / 1000);
        let slot = (self.shared_page_updates + 1) % 2;
        let base = 0x20 + slot as usize * 0x20;
        let mut datetime = [0u8; 0x20];
        datetime[0..8].copy_from_slice(&(self.shared_page_base_ms + elapsed_ms).to_le_bytes());
        datetime[8..16].copy_from_slice(&tick.to_le_bytes());
        datetime[16..24].copy_from_slice(&ARM11_TICKS_PER_SECOND.to_le_bytes());
        page.write_bytes(base, &datetime);
        page.write_bytes(0x00, &(slot as u32).to_le_bytes());
        self.shared_page_updates += 1;

        page.write_bytes(0x80, &self.slider_3d.to_le_bytes());
        page.write_bytes(0x84, &[u8::from(self.slider_3d > 0.0)]);
        page.write_bytes(0x85, &[self.battery_state.shared_page_byte()]);
        let page = page.clone();
        if let Some(session) = self.ncsd_session.as_mut() {
            let _ = session.invalidate_shared_backing_cache(&page);
        }
    }

    /// Runs one development frame using the default instruction budget.
    ///
    /// This is not a claim of hardware-cycle-accurate frame timing.
    pub fn run_frame(&mut self) -> Result<()> {
        self.run_frame_with_budget(DEFAULT_FRAME_INSTRUCTION_BUDGET)?;
        Ok(())
    }
}

/// ARM11 system tick rate.
const ARM11_TICKS_PER_SECOND: u64 = 268_111_856;

/// Host wall-clock time in milliseconds since 1900-01-01 (the shared page's
/// date/time epoch), in UTC.
fn host_milliseconds_since_1900() -> u64 {
    const SECONDS_1900_TO_1970: u64 = 2_208_988_800;
    let since_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    SECONDS_1900_TO_1970 * 1000 + since_unix
}

/// Guest address of the kernel configuration page (read-only for user mode).
const CONFIG_MEMORY_BASE: u32 = 0x1FF8_0000;
/// Guest address of the kernel shared page (time and system state).
const SHARED_PAGE_BASE: u32 = 0x1FF8_1000;

/// Maps the read-only configuration memory and shared page every 3DS process sees.
///
/// libctru reads these during start-up (`osGetMemRegionSize`, kernel version),
/// so a process that touches them must not fault. Layout from 3dbrew
/// "Configuration Memory"; the values describe a retail Old 3DS with the
/// 64 MiB application memory type and are not verified against hardware.
/// The shared page is mapped zeroed: clock fields are not emulated yet.
fn map_kernel_shared_pages(
    session: &mut Arm11ProcessSession,
) -> Result<crate::loader::ncsd::process::SharedMemoryBacking> {
    use crate::loader::ncsd::process::SharedMemoryBacking;
    let io_error = |what: &str, error: String| {
        Error::Io(io::Error::other(format!(
            "{what} allocation failed: {error}"
        )))
    };
    let config = SharedMemoryBacking::zeroed(0x1000).map_err(|e| io_error("config memory", e))?;
    let put = |offset: usize, bytes: &[u8]| {
        config.write_bytes(offset, bytes);
    };
    // Kernel and FIRM version 2.58-0 with system core version 2.
    put(0x01, &[0x00, 0x3A, 0x02]); // KERNEL_VERSIONREVISION/MINOR/MAJOR
    put(0x08, &0x0004_0130_0000_8002u64.to_le_bytes()); // NS title id
    put(0x10, &2u32.to_le_bytes()); // SYSCOREVER
    put(0x14, &1u32.to_le_bytes()); // ENVINFO: retail
    put(0x18, &0x0000_F297u32.to_le_bytes()); // KERNEL_CTRSDKVERSION
    put(0x61, &[0x00, 0x3A, 0x02]); // FIRM_VERSIONREVISION/MINOR/MAJOR
    put(0x64, &2u32.to_le_bytes()); // FIRM_SYSCOREVER
    put(0x68, &0x0000_F297u32.to_le_bytes()); // FIRM_CTRSDKVERSION
    put(0x30, &2u32.to_le_bytes()); // APP_MEMTYPE: 64 MiB application
    put(0x40, &0x0400_0000u32.to_le_bytes()); // application region size
    put(0x44, &0x02C0_0000u32.to_le_bytes()); // system region size
    put(0x48, &0x0140_0000u32.to_le_bytes()); // base region size
    let shared = SharedMemoryBacking::zeroed(0x1000).map_err(|e| io_error("shared page", e))?;
    shared.write_bytes(0x04, &[1]); // RUNNING_HW: retail unit
    shared.write_bytes(0x60, &[0x40, 0xF4, 0x07, 0xAC, 0xE1, 0x50]); // Wi-Fi MAC
    shared.write_bytes(0x66, &[0, 7]); // link level 0, network state: disconnected
    // BATTERY_STATE: full charge by default, no adapter or charging.
    shared.write_bytes(
        0x85,
        &[crate::services::mcu::BatteryState::default().shared_page_byte()],
    );
    for (address, backing) in [
        (CONFIG_MEMORY_BASE, config),
        (SHARED_PAGE_BASE, shared.clone()),
    ] {
        session
            .map_hle_shared_backing(address, backing, 1)
            .map_err(|error| {
                Error::Io(io::Error::other(format!(
                    "kernel page mapping at {address:#010X} failed: {error:?}"
                )))
            })?;
    }
    Ok(shared)
}

/// Converts a verified Level 3 reader into the guest-visible RomFS backing.
fn boxed_romfs_level3_reader<R: Read + Seek + 'static>(
    reader: Option<ncch::romfs::RomFsLevel3Reader<R>>,
) -> Option<crate::fs::RomFsRegion> {
    reader.map(|reader| {
        let size = reader.len();
        crate::fs::RomFsRegion::new(Box::new(reader), size)
    })
}

/// Reopens the CIA's selected NCCH content as an owned, bounded RomFS stream.
///
/// The boot reader has already verified the TMD content digest and NCCH
/// executable. This second source remains independent of the archive borrow,
/// removes the outer CIA AES-CBC layer when present, then verifies NCCH
/// RomFS-superblock and IVFC hashes before exposing Level 3 to fs:USER.
fn prepare_cia_romfs_region<R: Read + Seek + 'static>(
    source: R,
    location: CiaContentLocation,
    header: &ncch::NcchHeader,
    title_key: Option<[u8; AES_BLOCK_SIZE]>,
    content_key: [u8; AES_BLOCK_SIZE],
) -> Result<Option<crate::fs::RomFsRegion>> {
    if header.romfs.is_none() {
        return Ok(None);
    }

    let content =
        ncch::romfs::RomFsRangeReader::new(source, location.offset_bytes, location.size_bytes)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not open bounded CIA content for RomFS: {error}"),
                ))
            })?;

    let outer_encrypted = location.content_type & CONTENT_TYPE_ENCRYPTED != 0;
    if outer_encrypted {
        let title_key = title_key.ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encrypted CIA RomFS has no resolved title key",
            ))
        })?;
        let clear_content = Aes128CbcReader::new_seekable(
            content,
            title_key,
            cia_content_iv(location.content_index),
            location.size_bytes,
        )
        .map_err(|error| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("could not decrypt CIA content for RomFS: {error}"),
            ))
        })?;

        if header.declares_no_crypto() {
            let level3 = header
                .open_verified_romfs_level3_reader(clear_content)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not verify CIA RomFS: {error}"),
                    ))
                })?;
            Ok(boxed_romfs_level3_reader(level3))
        } else {
            let level3 = header
                .open_decrypted_verified_romfs_level3_reader(clear_content, content_key)
                .map_err(|error| {
                    Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("could not decrypt and verify NCCH RomFS: {error}"),
                    ))
                })?;
            Ok(boxed_romfs_level3_reader(level3))
        }
    } else if header.declares_no_crypto() {
        let level3 = header
            .open_verified_romfs_level3_reader(content)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not verify CIA RomFS: {error}"),
                ))
            })?;
        Ok(boxed_romfs_level3_reader(level3))
    } else {
        let level3 = header
            .open_decrypted_verified_romfs_level3_reader(content, content_key)
            .map_err(|error| {
                Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("could not decrypt and verify NCCH RomFS: {error}"),
                ))
            })?;
        Ok(boxed_romfs_level3_reader(level3))
    }
}

/// Builds the file `fs:USER` serves for the application RomFS.
///
/// The guest (libctru and Lua Player Plus alike) expects the IVFC wrapper to be
/// gone: byte 0 is the Level 3 header (`0x28`, then the table offsets). When
/// `region` starts with a valid IVFC header the Level 3 range is exposed;
/// anything else is served unchanged so hand-built regions keep working.
fn level3_romfs_region<R>(mut region: R, size: u64) -> crate::fs::RomFsRegion
where
    R: Read + Seek + 'static,
{
    use ncch::romfs::{IvfcHeader, RomFsRangeReader};
    let level3 = region
        .seek(SeekFrom::Start(0))
        .ok()
        .and_then(|_| IvfcHeader::parse_reader(&mut region, size).ok())
        .and_then(|header| header.level3_region(size).ok())
        .filter(|level3| {
            level3.size_bytes != 0 && level3.end_offset_bytes().is_some_and(|end| end <= size)
        });
    if let Some(level3) = level3 {
        return match RomFsRangeReader::new(region, level3.offset_bytes, level3.size_bytes) {
            Ok(range) => crate::fs::RomFsRegion::new(Box::new(range), level3.size_bytes),
            Err(_) => crate::fs::RomFsRegion::new(Box::new(io::Cursor::new(Vec::new())), 0),
        };
    }
    crate::fs::RomFsRegion::new(Box::new(region), size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{
        FCRAM_BASE, GSP_GX_COMMAND_FIRST_ENTRY_OFFSET, GSP_GX_COMMAND_QUEUE_HEADER_SIZE,
        GSP_INTERRUPT_QUEUE_CLIENT_STRIDE, GSP_INTERRUPT_QUEUE_IGNORE_PDC,
        REG_COMMAND_BUFFER_ADDRESS_0, REG_COMMAND_BUFFER_JUMP_0, REG_COMMAND_BUFFER_SIZE_0,
    };
    use crate::loader::ncsd::session::Arm11RunStopReason;
    use crate::video::{
        BOTTOM_SCREEN_WIDTH, LcdPanel, LcdPixelFormat, PDC_CONTROL, PDC_FRAMEBUFFER_A_FIRST,
        PDC_FRAMEBUFFER_A_SECOND, PDC_FRAMEBUFFER_B_FIRST, PDC_FRAMEBUFFER_B_SECOND,
        PDC_FRAMEBUFFER_FORMAT, PDC_FRAMEBUFFER_SELECT, PDC_FRAMEBUFFER_STRIDE, TOP_SCREEN_WIDTH,
    };

    #[test]
    fn azahar_options_api_is_unavailable_without_a_native_session() {
        let system = System::new();

        assert!(!system.azahar_is_active());
        assert!(system.azahar_core_options().is_none());
        assert!(
            system
                .set_azahar_core_option("video_renderer", "vulkan")
                .is_err()
        );
    }

    #[test]
    fn gsp_busy_arbitration_distinguishes_same_kind_and_global_checks() {
        let mut system = System::new();
        system.gsp_busy_state.begin(GSP_GX_COMMAND_DISPLAY_TRANSFER);

        let mut same_kind = test_gsp_command_queue(GSP_GX_COMMAND_DISPLAY_TRANSFER, false, [0; 7]);
        let same_kind_report =
            system.dispatch_gsp_gx_command_queue_with_right(&mut same_kind, true);
        assert_eq!(same_kind_report.busy_commands_rejected, 1);
        assert!(matches!(
            same_kind_report.error,
            Some(GspGxCommandQueueError::CommandBusy {
                command_id: GSP_GX_COMMAND_DISPLAY_TRANSFER,
                busy_commands_mask: GSP_BUSY_DISPLAY_TRANSFER,
                fail_if_busy: false,
            })
        ));
        assert!(
            system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER)
        );

        // A different command kind may proceed when fail-if-busy is clear.
        // Empty FlushCacheRegions is a synchronous no-op and releases only its
        // own relative flag, not the already-busy DisplayTransfer flag.
        let mut different_kind =
            test_gsp_command_queue(GSP_GX_COMMAND_FLUSH_CACHE_REGIONS, false, [0; 7]);
        let different_kind_report =
            system.dispatch_gsp_gx_command_queue_with_right(&mut different_kind, true);
        assert!(different_kind_report.error.is_none());
        assert_eq!(different_kind_report.busy_commands_rejected, 0);
        assert!(
            system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER)
        );
        assert!(
            !system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_FLUSH_CACHE_REGIONS)
        );

        // With fail-if-busy set, any outstanding relative flag blocks the
        // command, even when its command ID differs.
        let mut global_check =
            test_gsp_command_queue(GSP_GX_COMMAND_FLUSH_CACHE_REGIONS, true, [0; 7]);
        let global_report =
            system.dispatch_gsp_gx_command_queue_with_right(&mut global_check, true);
        assert_eq!(global_report.busy_commands_rejected, 1);
        assert!(matches!(
            global_report.error,
            Some(GspGxCommandQueueError::CommandBusy {
                command_id: GSP_GX_COMMAND_FLUSH_CACHE_REGIONS,
                busy_commands_mask: GSP_BUSY_DISPLAY_TRANSFER,
                fail_if_busy: true,
            })
        ));
        assert!(
            system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER)
        );
    }

    #[test]
    fn failed_display_transfer_keeps_its_busy_flag_until_a_completion_interrupt() {
        let mut system = System::new();
        let dimensions = (64u32 << 16) | 64;
        let mut invalid_transfer = test_gsp_command_queue(
            GSP_GX_COMMAND_DISPLAY_TRANSFER,
            false,
            [
                VRAM_BASE + 1,
                VRAM_BASE + 0x1000,
                dimensions,
                dimensions,
                0,
                0,
                0,
            ],
        );
        let failed_report =
            system.dispatch_gsp_gx_command_queue_with_right(&mut invalid_transfer, true);
        assert!(matches!(
            failed_report.error,
            Some(GspGxCommandQueueError::InvalidDisplayTransferAddress { .. })
        ));
        assert!(
            system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER)
        );

        // No PPF was produced by the invalid transfer, so the relative busy
        // flag remains set and blocks a later command with fail-if-busy.
        let mut later_command = test_gsp_command_queue(GSP_GX_COMMAND_TEXTURE_COPY, true, [0; 7]);
        let blocked_report =
            system.dispatch_gsp_gx_command_queue_with_right(&mut later_command, true);
        assert_eq!(blocked_report.busy_commands_rejected, 1);
        assert!(matches!(
            blocked_report.error,
            Some(GspGxCommandQueueError::CommandBusy {
                command_id: GSP_GX_COMMAND_TEXTURE_COPY,
                fail_if_busy: true,
                ..
            })
        ));
    }

    #[test]
    fn running_without_an_image_fails() {
        let mut system = System::new();
        assert!(matches!(system.run_frame(), Err(Error::NoImageLoaded)));
    }

    fn ipc_program_ncsd_cartridge_fixture(instructions: &[u32]) -> Vec<u8> {
        const NCSD_PARTITION_OFFSET: usize = 0x4000;
        const EXEFS_OFFSET: usize = 0x2000;
        const EXEFS_HEADER_SIZE: usize = 0x200;
        const CODE_SIZE: usize = 0x3000;
        let mut image = clear_ncsd_cartridge_fixture();
        let exefs_start = NCSD_PARTITION_OFFSET + EXEFS_OFFSET;
        let code_start = exefs_start + EXEFS_HEADER_SIZE;
        for (index, instruction) in instructions.iter().copied().enumerate() {
            let offset = code_start + index * 4;
            image[offset..offset + 4].copy_from_slice(&instruction.to_le_bytes());
        }

        // Rebuild the .code digest and the NCCH digest of the ExeFS header
        // after modifying the synthetic executable instructions.
        let code_hash = sha256_digest(&image[code_start..code_start + CODE_SIZE]);
        image[exefs_start + 0x1E0..exefs_start + 0x200].copy_from_slice(&code_hash);
        let exefs_header_hash = sha256_digest(&image[exefs_start..exefs_start + EXEFS_HEADER_SIZE]);
        let ncch = NCSD_PARTITION_OFFSET;
        image[ncch + 0x1C0..ncch + 0x1E0].copy_from_slice(&exefs_header_hash);

        // Give synthetic NCCH fixtures an explicit, broad SVC mask. Tests that
        // need restricted access overwrite the relevant table and rehash ACI.
        const EXTENDED_HEADER_OFFSET: usize = 0x200;
        const ACI_OFFSET: usize = 0x200;
        const KERNEL_CAPABILITIES_OFFSET: usize = 0x170;
        let aci = NCSD_PARTITION_OFFSET + EXTENDED_HEADER_OFFSET + ACI_OFFSET;
        for table_index in 0..8u32 {
            let descriptor = 0xF000_0000 | (table_index << 24) | 0x00FF_FFFF;
            let offset = aci + KERNEL_CAPABILITIES_OFFSET + table_index as usize * 4;
            image[offset..offset + 4].copy_from_slice(&descriptor.to_le_bytes());
        }
        let handle_table = 0xFE00_0200u32;
        let flags = 0xFF00_0100u32;
        let handle_offset = aci + KERNEL_CAPABILITIES_OFFSET + 8 * 4;
        let flags_offset = aci + KERNEL_CAPABILITIES_OFFSET + 9 * 4;
        image[handle_offset..handle_offset + 4].copy_from_slice(&handle_table.to_le_bytes());
        image[flags_offset..flags_offset + 4].copy_from_slice(&flags.to_le_bytes());

        let extended_header_start = NCSD_PARTITION_OFFSET + EXTENDED_HEADER_OFFSET;
        let extended_header_hash =
            sha256_digest(&image[extended_header_start..extended_header_start + 0x400]);
        image[ncch + 0x160..ncch + 0x180].copy_from_slice(&extended_header_hash);
        image
    }

    fn ipc_program_ncsd_cartridge_fixture_with_services(
        instructions: &[u32],
        allowed_services: &[&[u8]],
    ) -> Vec<u8> {
        const NCSD_PARTITION_OFFSET: usize = 0x4000;
        const NCCH_EXTENDED_HEADER_OFFSET: usize = 0x200;
        const NCCH_EXTENDED_HEADER_SIZE: usize = 0x400;
        const ACI_OFFSET_IN_EXTENDED_HEADER: usize = 0x200;
        const SERVICE_ACCESS_OFFSET_IN_ACI: usize = 0x50;
        const SERVICE_NAME_SIZE: usize = 8;

        let mut image = ipc_program_ncsd_cartridge_fixture(instructions);
        let access_control =
            NCSD_PARTITION_OFFSET + NCCH_EXTENDED_HEADER_OFFSET + ACI_OFFSET_IN_EXTENDED_HEADER;
        for (index, name) in allowed_services.iter().enumerate() {
            assert!(name.len() <= SERVICE_NAME_SIZE);
            let start = access_control + SERVICE_ACCESS_OFFSET_IN_ACI + index * SERVICE_NAME_SIZE;
            image[start..start + name.len()].copy_from_slice(name);
        }

        // The ACI is part of the 0x400-byte exheader whose digest is stored in
        // the NCCH header. Refresh it after populating this fixture's service ACL.
        let extended_header_start = NCSD_PARTITION_OFFSET + NCCH_EXTENDED_HEADER_OFFSET;
        let extended_header_end = extended_header_start + NCCH_EXTENDED_HEADER_SIZE;
        let extended_header_hash =
            sha256_digest(&image[extended_header_start..extended_header_end]);
        let ncch = NCSD_PARTITION_OFFSET;
        image[ncch + 0x160..ncch + 0x180].copy_from_slice(&extended_header_hash);
        image
    }

    fn ipc_svc_ncsd_cartridge_fixture(svc_count: usize) -> Vec<u8> {
        const ALLOWED_SERVICES: &[&[u8]] = &[
            b"gsp::Gpu",
            b"hid:USER",
            b"cfg:u",
            b"cfg:i",
            b"cfg:s",
            b"APT:U",
            b"APT:S",
            b"APT:A",
            b"apt:U",
            b"fs:USER",
            b"ptm:u",
            b"ptm:gets",
            b"ptm:play",
            b"dsp::DSP",
            b"csnd:SND",
            b"am:u",
            b"gsp::Lcd",
            b"ndm:u",
            b"ptm:sysm",
            b"ac:u",
            b"frd:u",
            b"xtst:S",
            b"ir:rst",
            b"y2r:u",
            b"ps:ps",
            b"err:f",
            b"mic:u",
            b"nfc:u",
            b"cam:u",
            b"soc:U",
            b"boss:U",
            b"act:u",
            b"nim:u",
            b"ir:USER",
        ];
        // Leave a deterministic stop instruction after the final service call.
        // Some tests advance one extra frame after their last IPC transaction.
        let mut instructions = vec![0xEF00_0032; svc_count];
        instructions.push(0xE120_0070); // BKPT #0
        ipc_program_ncsd_cartridge_fixture_with_services(&instructions, ALLOWED_SERVICES)
    }

    fn run_one_ipc_svc(system: &mut System) {
        let report = system.run_instructions(1).unwrap();
        assert_eq!(report.instructions_executed, 1);
        assert_eq!(
            report.stop_reason,
            Arm11RunStopReason::InstructionBudgetExhausted
        );
    }

    #[test]
    fn ncch_process_cannot_invoke_an_svc_missing_from_its_kernel_mask() {
        const PARTITION_OFFSET: usize = 0x4000;
        const EXTENDED_HEADER_OFFSET: usize = 0x200;
        const ACI_OFFSET: usize = 0x200;
        const KERNEL_CAPABILITIES_OFFSET: usize = 0x170;
        const SVC_NUMBER: u32 = 0x7C;
        const SVC_TABLE_INDEX: u32 = SVC_NUMBER / 24;
        const SVC_TABLE_BIT: u32 = SVC_NUMBER % 24;

        let mut image = ipc_program_ncsd_cartridge_fixture(&[0xEF00_007C]);
        let aci = PARTITION_OFFSET + EXTENDED_HEADER_OFFSET + ACI_OFFSET;
        let descriptor_offset = aci + KERNEL_CAPABILITIES_OFFSET + SVC_TABLE_INDEX as usize * 4;
        let restricted_mask = 0x00FF_FFFF & !(1 << SVC_TABLE_BIT);
        let descriptor = 0xF000_0000 | (SVC_TABLE_INDEX << 24) | restricted_mask;
        image[descriptor_offset..descriptor_offset + 4].copy_from_slice(&descriptor.to_le_bytes());

        let extended_header_start = PARTITION_OFFSET + EXTENDED_HEADER_OFFSET;
        let extended_header_hash =
            sha256_digest(&image[extended_header_start..extended_header_start + 0x400]);
        image[PARTITION_OFFSET + 0x160..PARTITION_OFFSET + 0x180]
            .copy_from_slice(&extended_header_hash);

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(image),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let report = system.run_instructions(1).unwrap();
        assert_eq!(
            report.stop_reason,
            Arm11RunStopReason::KernelServiceError {
                number: SVC_NUMBER,
                result: crate::loader::ncsd::session::RESULT_NOT_AUTHORIZED,
            }
        );
    }

    fn test_gsp_command_queue(
        command_id: u8,
        fail_if_busy: bool,
        arguments: [u32; 7],
    ) -> GspGxCommandQueue {
        let mut bytes = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        bytes[1] = 1;
        let entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        bytes[entry] = command_id;
        bytes[entry + 2] = 1;
        bytes[entry + 3] = u8::from(fail_if_busy);
        for (index, argument) in arguments.into_iter().enumerate() {
            let offset = entry + 4 + index * 4;
            bytes[offset..offset + 4].copy_from_slice(&argument.to_le_bytes());
        }
        GspGxCommandQueue::parse(&bytes).unwrap()
    }

    fn write_tls_ipc_request(system: &mut System, session_handle: u32, words: &[u32]) -> u32 {
        let session = system
            .ncsd_session
            .as_mut()
            .expect("test process is loaded");
        let tls = session.current_tls_address().expect("main thread has TLS");
        let buffer = tls + ARM11_TLS_IPC_BUFFER_OFFSET;
        for (index, word) in words.iter().copied().enumerate() {
            session
                .write_memory_u32(buffer + u32::try_from(index * 4).unwrap(), word)
                .unwrap();
        }
        assert!(session.set_current_register(0, session_handle));
        buffer
    }

    /// Mirrors libctru's getThreadStaticBuffers() pair at TLS + 0x180.
    fn write_tls_static_buffer(system: &mut System, index: u8, size: u32, address: u32) {
        let session = system
            .ncsd_session
            .as_mut()
            .expect("test process is loaded");
        let tls = session.current_tls_address().expect("main thread has TLS");
        let entry = tls + 0x180 + u32::from(index) * 8;
        let descriptor = (size << 14) | (u32::from(index) << 10) | 2;
        session.write_memory_u32(entry, descriptor).unwrap();
        session.write_memory_u32(entry + 4, address).unwrap();
    }

    /// Lets the synthetic ARM11 guest author a one-word GSP IPC request
    /// and place the service handle in r0 before executing SendSyncRequest.
    fn run_guest_gsp_ipc_request(
        system: &mut System,
        service_handle: u32,
        command_header: u32,
    ) -> u32 {
        let buffer = {
            let session = system
                .ncsd_session
                .as_mut()
                .expect("test process is loaded");
            let tls = session.current_tls_address().expect("main thread has TLS");
            let buffer = tls + ARM11_TLS_IPC_BUFFER_OFFSET;
            assert!(session.set_current_register(4, buffer));
            assert!(session.set_current_register(5, command_header));
            assert!(session.set_current_register(12, service_handle));
            // Guest instructions: STR r5,[r4]; MOV r0,r12.
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(session.read_memory_u32(buffer).unwrap(), command_header);
            assert_eq!(session.current_registers().unwrap()[0], service_handle);
            buffer
        };
        run_one_ipc_svc(system);
        buffer
    }

    fn read_tls_ipc_response(system: &mut System, buffer: u32, word_count: usize) -> Vec<u32> {
        let session = system
            .ncsd_session
            .as_mut()
            .expect("test process is loaded");
        (0..word_count)
            .map(|index| {
                session
                    .read_memory_u32(buffer + u32::try_from(index * 4).unwrap())
                    .unwrap()
            })
            .collect()
    }

    /// Reserves real FCRAM backing and maps the matching CPU and GSP aliases.
    fn map_test_linear_fcram(system: &mut System, size: u32) -> (u32, u32) {
        let physical_base = system
            .physical_memory_mut()
            .allocate_linear_fcram(size)
            .unwrap();
        let virtual_base = 0x1400_0000 + (physical_base - FCRAM_BASE);
        system
            .gpu_address_space_mut()
            .map_linear_region(virtual_base, size)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .map_linear_memory_region(virtual_base, physical_base, size)
            .unwrap();
        (virtual_base, physical_base)
    }

    #[test]
    fn gsp_completion_interrupt_wakes_waiting_arm11_thread() {
        let instructions = [
            0xEF00_0008, // SVC CreateThread (main)
            0xEAFF_FFFE, // B . (main stays runnable while the child waits)
            0xE1A0_0000, // NOP
            0xE1A0_0000, // NOP
            0xE1A0_0000, // NOP
            0xE1A0_0000, // NOP
            0xE1A0_0000, // NOP
            0xE1A0_0000, // NOP
            0xE3E0_2000, // MVN r2, #0 (infinite wait timeout, low word)
            0xE3E0_3000, // MVN r3, #0 (infinite wait timeout, high word)
            0xEF00_0024, // SVC WaitSynchronization1 (r0 is event handle)
            0xE3A0_105A, // MOV r1, #0x5A (proof that the child resumed)
            0xEF00_0009, // SVC ExitThread
        ];
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture(&instructions)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (event_handle, shared_memory_handle) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let shared_memory_handle = session.create_memory_block(0x1000, 3, 3).unwrap();
            session
                .map_memory_block(shared_memory_handle, GSP_SHARED_MEMORY_BASE, 3, 0x1000_0000)
                .unwrap();
            session
                .write_memory_bytes(
                    GSP_SHARED_MEMORY_BASE,
                    &GspInterruptRelayQueue::new().encode(),
                )
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (event_handle, shared_memory_handle)
        };
        system
            .register_gsp_client(0, GSP_SHARED_MEMORY_BASE, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        // Queue a real GX MemoryFill operation. Its PSC0 completion signal
        // will be delivered through this client's relay queue and event.
        let fill_start = VRAM_BASE + 0x2000;
        let fill_end = fill_start + 0x10;
        let mut gx_queue = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        gx_queue[1] = 1;
        let gx_entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        gx_queue[gx_entry] = GSP_GX_COMMAND_MEMORY_FILL;
        for (index, value) in [fill_start, 0xAABB_CCDD, fill_end, 0, 0, 0, 0x0000_0201]
            .into_iter()
            .enumerate()
        {
            let offset = gx_entry + 4 + index * 4;
            gx_queue[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let gx_queue_address =
            GSP_SHARED_MEMORY_BASE + GspGxCommandQueue::client_queue_offset(0).unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(gx_queue_address, &gx_queue)
            .unwrap();

        // The main thread creates a higher-priority child and passes the
        // process-local GSP completion event as its argument (child r0).
        {
            let session = system.ncsd_session.as_mut().unwrap();
            assert!(session.set_current_register(0, 0x18));
            assert!(session.set_current_register(1, 0x0010_0020));
            assert!(session.set_current_register(2, event_handle));
            let stack_top = session.address_space().layout().initial_stack_pointer;
            assert!(session.set_current_register(3, stack_top));
            assert!(session.set_current_register(4, 0));
        }
        let create_report = system.run_instructions(1).unwrap();
        assert_eq!(create_report.instructions_executed, 1);
        let child_id = system.ncsd_session().unwrap().current_thread_id().unwrap();

        // Verify the child has the expected event handle and builds the
        // infinite timeout in guest registers before entering WaitSynchronization1.
        assert_eq!(
            system.ncsd_session().unwrap().current_core().unwrap().regs[0],
            event_handle
        );
        let low_timeout = system.run_instructions(1).unwrap();
        assert_eq!(low_timeout.instructions_executed, 1);
        assert_eq!(
            system.ncsd_session().unwrap().current_core().unwrap().regs[2],
            u32::MAX
        );
        let high_timeout = system.run_instructions(1).unwrap();
        assert_eq!(high_timeout.instructions_executed, 1);
        assert_eq!(
            system.ncsd_session().unwrap().current_core().unwrap().regs[3],
            u32::MAX
        );

        // The child blocks in the real ARM11 WaitSynchronization1 SVC.
        let wait_report = system.run_instructions(1).unwrap();
        assert_eq!(wait_report.instructions_executed, 1);
        let child_state = system
            .ncsd_session()
            .unwrap()
            .thread_info(child_id)
            .unwrap()
            .state;
        assert_eq!(
            child_state,
            crate::loader::ncsd::session::ThreadState::Waiting
        );
        assert_eq!(
            system.ncsd_session().unwrap().current_thread_id(),
            Some(crate::loader::ncsd::session::MAIN_THREAD_ID)
        );

        // Trigger the GX queue. Completing MemoryFill inserts PSC0 in the
        // registered relay queue and hands the one-shot event to the waiter.
        let completion = system.trigger_gsp_cmd_req_queue(0).unwrap();
        assert_eq!(completion.commands_consumed, 1);
        assert_eq!(completion.memory_fills_completed, 1);
        assert_eq!(completion.pending_commands, 0);
        assert!(completion.error.is_none());
        let child_state = system
            .ncsd_session()
            .unwrap()
            .thread_info(child_id)
            .unwrap()
            .state;
        assert_eq!(
            child_state,
            crate::loader::ncsd::session::ThreadState::Running
        );
        assert_eq!(
            system.ncsd_session().unwrap().current_thread_id(),
            Some(child_id)
        );
        assert_eq!(
            system.ncsd_session().unwrap().current_core().unwrap().regs[0],
            0
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(false)
        );

        let mut relay_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(GSP_SHARED_MEMORY_BASE, &mut relay_bytes)
            .unwrap();
        let relay_queue = GspInterruptRelayQueue::parse(&relay_bytes).unwrap();
        assert_eq!(
            relay_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Psc0]
        );
        let mut filled = [0u8; 16];
        system
            .physical_memory()
            .read(fill_start, &mut filled)
            .unwrap();
        assert_eq!(
            filled,
            [
                0xDD, 0xCC, 0xBB, 0xAA, 0xDD, 0xCC, 0xBB, 0xAA, 0xDD, 0xCC, 0xBB, 0xAA, 0xDD, 0xCC,
                0xBB, 0xAA,
            ]
        );

        // The first post-wakeup guest instruction executes, proving the
        // scheduler returned control to the blocked child rather than merely
        // setting the event object's host-side signaled bit.
        let resumed = system.run_instructions(1).unwrap();
        assert_eq!(resumed.instructions_executed, 1);
        assert_eq!(
            system.ncsd_session().unwrap().current_core().unwrap().regs[1],
            0x5A
        );
        assert_ne!(shared_memory_handle, 0);
    }

    #[test]
    fn acquire_right_blocks_and_resumes_after_rendering_handoff() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (memory_handle, event_zero, event_one, gsp_handle) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let memory_handle = session.create_memory_block(0x1000, 3, 3).unwrap();
            session
                .map_memory_block(memory_handle, GSP_SHARED_MEMORY_BASE, 3, 0x1000_0000)
                .unwrap();
            let event_zero = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            let event_one = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            let gsp_handle = session.create_gsp_gpu_session().unwrap();
            (memory_handle, event_zero, event_one, gsp_handle)
        };

        // Two synthetic clients share the same process-mapped GSP block.
        system
            .register_gsp_client(0, GSP_SHARED_MEMORY_BASE, event_zero)
            .unwrap();
        system
            .register_gsp_client(1, GSP_SHARED_MEMORY_BASE, event_one)
            .unwrap();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .set_gsp_session_registration(
                gsp_handle,
                Some(1),
                Some(memory_handle),
                Some(event_one),
                0,
            )
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        // Client 1 issues AcquireRight while client 0 owns the rendering token.
        let request_buffer =
            write_tls_ipc_request(&mut system, gsp_handle, &[0x0016_0042, 0, 0, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(system.ncsd_session().unwrap().current_thread_id(), None);
        assert_eq!(
            system.pending_gsp_acquires,
            vec![PendingGspAcquire {
                client_id: 1,
                thread_id: crate::loader::ncsd::session::MAIN_THREAD_ID,
            }]
        );

        // Releasing client 0 transfers ownership and completes the saved TLS reply.
        let handoff = system.release_gsp_rendering_right(0).unwrap();
        assert_eq!(handoff.next_owner, Some(1));
        let session = system.ncsd_session.as_ref().unwrap();
        assert_eq!(
            session.current_thread_id(),
            Some(crate::loader::ncsd::session::MAIN_THREAD_ID)
        );
        assert_eq!(session.core().regs[0], 0);
        assert!(system.gsp_service_registry().owns_rendering_right(1));
        assert_eq!(
            read_tls_ipc_response(&mut system, request_buffer, 2),
            vec![0x0016_0040, 0]
        );
        assert!(system.pending_gsp_acquires.is_empty());

        system.release_gsp_rendering_right(1).unwrap();
    }
    #[test]
    fn service_manager_enforces_the_ncch_service_access_list() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(2)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        // gsp::Gpu is listed by the synthetic exheader and can be requested.
        let mut allowed_name = [0u8; 8];
        allowed_name[..8].copy_from_slice(b"gsp::Gpu");
        let reply = write_tls_ipc_request(
            &mut system,
            service_manager,
            &[
                0x0005_0100,
                u32::from_le_bytes(allowed_name[..4].try_into().unwrap()),
                u32::from_le_bytes(allowed_name[4..].try_into().unwrap()),
                8,
                0,
            ],
        );
        run_one_ipc_svc(&mut system);
        let allowed_response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&allowed_response[..3], &[0x0005_0042, 0, 0]);
        assert_ne!(allowed_response[3], 0);

        // ssl:C is deliberately absent from the same exheader ACL.
        let mut denied_name = [0u8; 8];
        denied_name[..5].copy_from_slice(b"ssl:C");
        let reply = write_tls_ipc_request(
            &mut system,
            service_manager,
            &[
                0x0005_0100,
                u32::from_le_bytes(denied_name[..4].try_into().unwrap()),
                u32::from_le_bytes(denied_name[4..].try_into().unwrap()),
                5,
                0,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0005_0040, RESULT_SRV_SERVICE_ACCESS_DENIED]
        );
        assert_eq!(
            system.unhandled_requests(),
            vec!["srv:GetServiceHandle(ssl:C) denied by NCCH service ACL".to_string()]
        );
    }

    #[test]
    fn service_manager_reports_registered_and_unregistered_allowed_services() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(3)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        let query = |name: &[u8]| {
            let mut padded = [0u8; 8];
            padded[..name.len()].copy_from_slice(name);
            vec![
                0x000E_00C0,
                u32::from_le_bytes(padded[..4].try_into().unwrap()),
                u32::from_le_bytes(padded[4..].try_into().unwrap()),
                name.len() as u32,
            ]
        };

        let reply = write_tls_ipc_request(&mut system, service_manager, &query(b"gsp::Gpu"));
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000E_0080, 0, 1]
        );

        // xtst:S is authorized by this fixture but has no HLE endpoint.
        let reply = write_tls_ipc_request(&mut system, service_manager, &query(b"xtst:S"));
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000E_0080, 0, 0]
        );

        // ACL enforcement also applies to registration queries.
        let reply = write_tls_ipc_request(&mut system, service_manager, &query(b"ssl:C"));
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x000E_0040, RESULT_SRV_SERVICE_ACCESS_DENIED]
        );
    }

    #[test]
    fn service_manager_gets_dsp_handle_and_dispatches_first_request() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(14)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        // Obtain dsp::DSP through the same srv:GetServiceHandle route used by
        // guest applications, with the DSP name present in the synthetic ACI.
        let mut name = [0u8; 8];
        name.copy_from_slice(b"dsp::DSP");
        let reply = write_tls_ipc_request(
            &mut system,
            service_manager,
            &[
                0x0005_0100,
                u32::from_le_bytes(name[..4].try_into().unwrap()),
                u32::from_le_bytes(name[4..].try_into().unwrap()),
                8,
                0,
            ],
        );
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&response[..3], &[0x0005_0042, 0, 0]);
        let dsp = response[3];
        assert_ne!(dsp, 0);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .service_session_kind(dsp),
            Some(ServiceSessionKind::Dsp)
        );

        // The returned handle must reach the DSP endpoint, not merely exist.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0016_0000]);
        run_one_ipc_svc(&mut system);
        let semaphore = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&semaphore[..3], &[0x0016_0042, 0, 0]);
        assert_ne!(semaphore[3], 0);
        assert!(system.unhandled_requests().is_empty());
    }

    fn srv_test_system() -> (System, u32, ThreadId) {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(2)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };
        let thread = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_thread_id()
            .unwrap();
        (system, service_manager, thread)
    }

    fn srv_get_service_handle_words(name: &[u8], flags: u32) -> [u32; 5] {
        let mut padded = [0u8; 8];
        padded[..name.len()].copy_from_slice(name);
        [
            0x0005_0100,
            u32::from_le_bytes(padded[..4].try_into().unwrap()),
            u32::from_le_bytes(padded[4..].try_into().unwrap()),
            name.len() as u32,
            flags,
        ]
    }

    #[test]
    fn non_blocking_get_service_handle_reports_unregistered_services_immediately() {
        let (mut system, srv, thread) = srv_test_system();
        let words = srv_get_service_handle_words(b"xtst:S", 1);
        let reply = system
            .dispatch_service_manager_request(thread, srv, IpcMessage::decode(&words).unwrap())
            .unwrap();
        assert_eq!(reply, vec![0x0005_0040, RESULT_SRV_SERVICE_NOT_REGISTERED]);
        assert!(system.pending_service_lookups.is_empty());
        assert!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .current_thread_id()
                .is_some()
        );
    }

    #[test]
    fn retail_boot_services_open_instead_of_parking_the_thread() {
        let (mut system, srv, thread) = srv_test_system();
        let words = srv_get_service_handle_words(b"ir:rst", 0);
        let reply = system
            .dispatch_service_manager_request(thread, srv, IpcMessage::decode(&words).unwrap())
            .unwrap();
        assert_eq!(&reply[..3], &[0x0005_0042, 0, 0]);
        assert!(system.pending_service_lookups.is_empty());
        for name in [
            "ir:rst", "y2r:u", "ldr:ro", "cecd:u", "boss:U", "act:u", "mic:u", "news:u", "nim:aoc",
            "cam:u", "nfc:u", "soc:U", "ssl:C", "http:C", "qtm:u", "ps:ps", "mvd:STD", "err:f",
        ] {
            assert!(
                hle_service_is_registered(name.as_bytes()),
                "{name} has an endpoint"
            );
        }
        assert_eq!(hle_service_kind(b"hid:SPVR"), Some(ServiceSessionKind::Hid));
    }

    #[test]
    fn unimplemented_commands_are_strict_by_default_and_succeed_in_lenient_mode() {
        let mut system = System::new();
        let index = STUB_SERVICES
            .iter()
            .position(|(name, _)| *name == "y2r:u")
            .unwrap() as u8;
        let words = [0x0001_0040u32, 7];
        let message = IpcMessage::decode(&words).unwrap();
        assert_eq!(
            system.dispatch_stub_request(index, message),
            vec![0x0001_0040, RESULT_INVALID_COMMAND]
        );
        system.set_lenient_unimplemented_commands(true);
        assert_eq!(
            system.dispatch_stub_request(index, message),
            vec![0x0001_0200, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(
            system
                .unhandled_requests()
                .iter()
                .any(|entry| entry.contains("y2r:u") && entry.contains("answered success"))
        );
    }

    #[test]
    fn srv_notifications_deliver_published_ids_to_subscribers() {
        let (mut system, srv, thread) = srv_test_system();
        let call = |system: &mut System, words: &[u32]| {
            system
                .dispatch_service_manager_request(thread, srv, IpcMessage::decode(words).unwrap())
                .unwrap()
        };
        let enabled = call(&mut system, &[0x0002_0000]);
        assert_eq!(&enabled[..3], &[0x0002_0042, 0, 0]);
        let semaphore = enabled[3];
        assert_ne!(semaphore, 0);
        // A second EnableNotification returns the same semaphore.
        assert_eq!(call(&mut system, &[0x0002_0000])[3], semaphore);

        assert!(
            !system.publish_srv_notification(0x100),
            "not subscribed yet"
        );
        assert_eq!(
            call(&mut system, &[0x0009_0040, 0x100]),
            vec![0x0009_0040, 0]
        );
        assert_eq!(
            call(&mut system, &[0x000C_0080, 0x100, 0]),
            vec![0x000C_0040, 0]
        );
        assert_eq!(
            call(&mut system, &[0x000B_0000]),
            vec![0x000B_0080, 0, 0x100]
        );
        assert_eq!(call(&mut system, &[0x000B_0000]), vec![0x000B_0080, 0, 0]);
        assert_eq!(
            call(&mut system, &[0x000A_0040, 0x100]),
            vec![0x000A_0040, 0]
        );
        assert!(!system.publish_srv_notification(0x100));
    }

    #[test]
    fn gsp_hw_register_commands_write_mask_repeat_and_read_back() {
        let (mut system, _, _) = srv_test_system();
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();
        let (data, mask, out) = (tls + 0x200, tls + 0x240, tls + 0x280);
        let write = |system: &mut System, address: u32, words: &[u32]| {
            for (index, word) in words.iter().enumerate() {
                system
                    .ncsd_session
                    .as_mut()
                    .unwrap()
                    .write_memory_u32(address + index as u32 * 4, *word)
                    .unwrap();
            }
        };
        let call = |system: &mut System, words: &[u32]| {
            let request_thread = system
                .ncsd_session
                .as_ref()
                .unwrap()
                .current_thread_id()
                .unwrap();
            system
                .dispatch_gsp_register_request(
                    request_thread,
                    None,
                    0,
                    IpcMessage::decode(words).unwrap(),
                )
                .unwrap()
                .unwrap()
        };
        // WriteHWRegs: two words at offset 0x400468 (framebuffer registers).
        write(&mut system, data, &[0x1111_1111, 0x2222_2222]);
        assert_eq!(
            call(
                &mut system,
                &[0x0001_0082, 0x0040_0468, 8, (8 << 14) | 0x402, data]
            ),
            vec![0x0001_0040, 0]
        );
        // WriteHWRegsWithMask changes only the masked nibbles.
        write(&mut system, data, &[0xABCD_EF01]);
        write(&mut system, mask, &[0x0000_FFFF]);
        assert_eq!(
            call(
                &mut system,
                &[
                    0x0002_0084,
                    0x0040_0468,
                    4,
                    (4 << 14) | 0x402,
                    data,
                    (4 << 14) | 0x802,
                    mask
                ]
            ),
            vec![0x0002_0040, 0]
        );
        // WriteHWRegRepeat leaves the last word in the register.
        write(&mut system, data, &[1, 2, 3]);
        assert_eq!(
            call(
                &mut system,
                &[0x0003_0082, 0x0040_0470, 12, (12 << 14) | 0x402, data]
            ),
            vec![0x0003_0040, 0]
        );
        // ReadHWRegs returns the values through receive static buffer 0.
        write(&mut system, tls + 0x180, &[(0x80 << 14) | 2, out]);
        assert_eq!(
            call(&mut system, &[0x0004_0080, 0x0040_0468, 12]),
            vec![0x0004_0042, 0, (12 << 14) | 2, out]
        );
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(session.read_memory_u32(out).unwrap(), 0x1111_EF01);
        assert_eq!(session.read_memory_u32(out + 4).unwrap(), 0x2222_2222);
        assert_eq!(session.read_memory_u32(out + 8).unwrap(), 3);
        // Misaligned and oversized requests are rejected.
        assert_eq!(
            call(&mut system, &[0x0004_0080, 0x0040_0469, 4])[1],
            0xE0E0_2BF2
        );
        assert_eq!(
            call(&mut system, &[0x0004_0080, 0x0040_0468, 0x100])[1],
            0xE0E0_2BEC
        );
        assert_eq!(
            call(&mut system, &[0x001E_0080, 0, 0]),
            vec![0x001E_0040, 0]
        );
    }

    #[test]
    fn service_manager_registers_ports_wakes_pending_lookups_and_releases_slots() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(2)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        let mut padded_name = [0u8; 8];
        padded_name[..6].copy_from_slice(b"xtst:S");
        let words = [
            0x0005_0100,
            u32::from_le_bytes(padded_name[..4].try_into().unwrap()),
            u32::from_le_bytes(padded_name[4..].try_into().unwrap()),
            6,
            0,
        ];
        let request_buffer = write_tls_ipc_request(&mut system, service_manager, &words);
        let request_thread = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_thread_id()
            .unwrap();
        let request = IpcMessage::decode(&words).unwrap();

        // xtst:S is ACL-authorized in this fixture but is not yet registered.
        // GetServiceHandle must suspend the guest thread rather than return an
        // immediate "not registered" error.
        let deferred = system
            .dispatch_service_manager_request(request_thread, service_manager, request)
            .unwrap();
        assert!(deferred.is_empty());
        assert_eq!(system.pending_service_lookups.len(), 1);
        assert_eq!(
            system.ncsd_session.as_ref().unwrap().current_thread_id(),
            None
        );

        // RegisterService creates a server port and wakes the suspended lookup.
        let register_words = [
            0x0003_0100,
            u32::from_le_bytes(padded_name[..4].try_into().unwrap()),
            u32::from_le_bytes(padded_name[4..].try_into().unwrap()),
            6,
            1,
        ];
        let register = IpcMessage::decode(&register_words).unwrap();
        let register_reply = system
            .dispatch_service_manager_request(request_thread, service_manager, register)
            .unwrap();
        assert_eq!(register_reply.len(), 4);
        assert_eq!(register_reply[..3], [0x0003_0042, 0, 0x10]);
        let port_handle = register_reply[3];
        assert!(system.pending_service_lookups.is_empty());
        assert_eq!(
            read_tls_ipc_response(&mut system, request_buffer, 4)[..3],
            [0x0005_0042, 0, 0]
        );
        let first_client = read_tls_ipc_response(&mut system, request_buffer, 4)[3];
        assert_ne!(first_client, 0);
        let first_server = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .accept_service_session(port_handle)
            .unwrap();

        // A max-session count of one makes the next lookup wait. Closing the
        // client endpoint frees the slot; the retry loop then replies and wakes it.
        let second_buffer = write_tls_ipc_request(&mut system, service_manager, &words);
        let second_thread = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_thread_id()
            .unwrap();
        let second_request = IpcMessage::decode(&words).unwrap();
        assert!(
            system
                .dispatch_service_manager_request(second_thread, service_manager, second_request)
                .unwrap()
                .is_empty()
        );
        assert_eq!(system.pending_service_lookups.len(), 1);
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .close_handle(first_client)
            .unwrap();
        assert!(system.wake_registered_service_lookups().unwrap());
        assert!(system.pending_service_lookups.is_empty());
        let second_response = read_tls_ipc_response(&mut system, second_buffer, 4);
        assert_eq!(&second_response[..3], &[0x0005_0042, 0, 0]);
        assert_ne!(second_response[3], 0);
        let second_server = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .accept_service_session(port_handle)
            .unwrap();

        // The old server endpoint observes the peer close; both ends can then
        // be closed without consuming a second session slot.
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .close_handle(first_server)
            .unwrap();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .close_handle(second_response[3])
            .unwrap();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .close_handle(second_server)
            .unwrap();
    }

    #[test]
    fn service_manager_register_service_returns_server_port_and_unregisters_name() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(2)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        let mut name = [0u8; 8];
        name[..6].copy_from_slice(b"xtst:S");
        let word0 = u32::from_le_bytes(name[..4].try_into().unwrap());
        let word1 = u32::from_le_bytes(name[4..].try_into().unwrap());
        let request_thread = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_thread_id()
            .unwrap();

        let register_words = [0x0003_0100, word0, word1, 6, 2];
        let register = IpcMessage::decode(&register_words).unwrap();
        let reply = system
            .dispatch_service_manager_request(request_thread, service_manager, register)
            .unwrap();
        assert_eq!(&reply[..3], &[0x0003_0042, 0, 0x10]);
        let port = reply[3];
        assert!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .service_port_is_registered(&name)
        );

        let query_words = [0x000E_00C0, word0, word1, 6];
        let query = IpcMessage::decode(&query_words).unwrap();
        assert_eq!(
            system
                .dispatch_service_manager_request(request_thread, service_manager, query)
                .unwrap(),
            [0x000E_0080, 0, 1]
        );

        let unregister_words = [0x0004_00C0, word0, word1, 6];
        let unregister = IpcMessage::decode(&unregister_words).unwrap();
        assert_eq!(
            system
                .dispatch_service_manager_request(request_thread, service_manager, unregister)
                .unwrap(),
            [0x0004_0040, 0]
        );
        assert!(
            !system
                .ncsd_session
                .as_ref()
                .unwrap()
                .service_port_is_registered(&name)
        );
        // Unregister removes the name, not the already-issued server endpoint.
        assert_eq!(
            system
                .ncsd_session
                .as_mut()
                .unwrap()
                .accept_service_session(port),
            Err(KernelHandleError::NoPendingSessions)
        );
    }

    #[test]
    fn service_manager_rejects_lookup_before_client_registration() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_service_manager_session()
            .unwrap();

        let response_buffer = write_tls_ipc_request(
            &mut system,
            service_manager,
            &[0x0005_0100, 0x3A70_7367, 0x7570_473A, 8, 0],
        );
        run_one_ipc_svc(&mut system);

        assert_eq!(
            read_tls_ipc_response(&mut system, response_buffer, 2),
            vec![0x0005_0040, RESULT_INVALID_HANDLE]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .service_manager_client_registered(service_manager),
            Some(false)
        );
        assert_eq!(
            system.unhandled_requests(),
            vec![format!(
                "srv:GetServiceHandle rejected before RegisterClient on session {service_manager:#010x}"
            )]
        );
    }

    #[test]
    fn service_manager_connects_gsp_and_registers_shared_relay_memory() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture_with_services(
                    &[
                        0xE1A0_0007, // MOV r0, r7 (CreateEvent output pointer)
                        0xE3A0_1000, // MOV r1, #0 (one-shot reset type)
                        0xEF00_0017, // SVC CreateEvent
                        0xE584_5000, // STR r5, [r4] (guest writes "srv:")
                        0xE1A0_0006, // MOV r0, r6 (ConnectToPort output pointer)
                        0xE1A0_1004, // MOV r1, r4 (ConnectToPort service-name pointer)
                        0xEF00_002D, // SVC ConnectToPort
                        // Guest-authored srv:RegisterClient request.
                        0xE584_5000, // STR r5, [r4] (IPC header)
                        0xE584_6004, // STR r6, [r4, #4] (PID translation descriptor)
                        0xE584_7008, // STR r7, [r4, #8] (PID value)
                        0xE1A0_000C, // MOV r0, r12 (srv: session handle)
                        0xEF00_0032, // srv:RegisterClient
                        // Guest-authored srv:GetServiceHandle("gsp::Gpu", 8, 0).
                        0xE584_5000, // STR r5, [r4] (IPC header)
                        0xE584_6004, // STR r6, [r4, #4] (service name word 0)
                        0xE584_7008, // STR r7, [r4, #8] (service name word 1)
                        0xE584_800C, // STR r8, [r4, #12] (service name length)
                        0xE584_9010, // STR r9, [r4, #16] (flags)
                        0xE1A0_000C, // MOV r0, r12 (srv: session handle)
                        0xEF00_0032, // srv:GetServiceHandle
                        0xE514_8004, // LDR r8, [r4, #-4] (guest-created event handle)
                        // Guest-authored RegisterInterruptRelayQueue message.
                        0xE584_5000, // STR r5, [r4] (IPC header)
                        0xE584_6004, // STR r6, [r4, #4] (flags)
                        0xE584_7008, // STR r7, [r4, #8] (COPY_HANDLE descriptor)
                        0xE584_800C, // STR r8, [r4, #12] (event handle)
                        0xE1A0_000C, // MOV r0, r12 (GSP service handle)
                        0xEF00_0032, // GSP RegisterInterruptRelayQueue
                        // Guest maps the returned Shared Memory handle via SVC 0x1F.
                        0xE594_5010, // LDR r5, [r4, #16] (shared memory handle from reply)
                        0xE1A0_0005, // MOV r0, r5 (memory-block handle)
                        0xE1A0_1006, // MOV r1, r6 (shared-memory base)
                        0xE1A0_2007, // MOV r2, r7 (read/write permissions)
                        0xE1A0_3008, // MOV r3, r8 (peer permissions: DONTCARE)
                        0xEF00_001F, // SVC MapMemoryBlock
                        // Guest-authored TryAcquireRight IPC header and two parameters.
                        0xE584_5000, // STR r5, [r4] (IPC header)
                        0xE584_6004, // STR r6, [r4, #4] (normal parameter 0)
                        0xE584_7008, // STR r7, [r4, #8] (normal parameter 1)
                        0xE1A0_000C, // MOV r0, r12 (GSP service handle)
                        0xEF00_0032, // GSP TryAcquireRight
                        // The guest writes the two-entry GX ring header and entries.
                        0xE584_5000, // STR r5, [r4] (queue command count = 2)
                        0xE584_6020, // STR r6, [r4, #32] (entry 0: ProcessCommandList + halt)
                        0xE584_7024, // STR r7, [r4, #36] (entry 0: command-list address)
                        0xE584_8028, // STR r8, [r4, #40] (entry 0: command-list size)
                        0xE584_9040, // STR r9, [r4, #64] (entry 1: ProcessCommandList)
                        0xE584_A044, // STR r10, [r4, #68] (entry 1: command-list address)
                        0xE584_B048, // STR r11, [r4, #72] (entry 1: command-list size)
                        0xE584_C03C, // STR r12, [r4, #60] (entry 0: flush command-list cache)
                        0xE584_C05C, // STR r12, [r4, #92] (entry 1: flush command-list cache)
                        0xE584_5000, // STR r5, [r4] (first FCRAM command word)
                        0xE584_6004, // STR r6, [r4, #4] (first command header)
                        0xE584_7010, // STR r7, [r4, #16] (second VRAM command word)
                        0xE584_8014, // STR r8, [r4, #20] (second command header)
                        0xEE07_0FBA, // MCR p15, 0, r0, c7, c10, 5 (DMB)
                        0xEE07_0F9A, // MCR p15, 0, r0, c7, c10, 4 (DSB)
                        0xE584_5000, // STR r5, [r4] (guest TriggerCmdReqQueue header)
                        0xE1A0_000C, // MOV r0, r12 (guest service handle)
                        0xEF00_0032, // GSP TriggerCmdReqQueue (first batch)
                        0xE584_5000, // STR r5, [r4] (guest TriggerCmdReqQueue header)
                        0xE1A0_000C, // MOV r0, r12
                        0xEF00_0032, // GSP TriggerCmdReqQueue (resume halted queue)
                        0xE584_5000, // STR r5, [r4] (guest TriggerCmdReqQueue header)
                        0xE1A0_000C, // MOV r0, r12
                        0xEF00_0032, // GSP TriggerCmdReqQueue (MemoryFill, both buffers)
                        0xE584_5000, // STR r5, [r4] (guest TriggerCmdReqQueue header)
                        0xE1A0_000C, // MOV r0, r12
                        0xEF00_0032, // GSP TriggerCmdReqQueue (buffer 1 only / PSC1)
                        0xE584_5000, // STR r5, [r4] (guest ReleaseRight header)
                        0xE1A0_000C, // MOV r0, r12
                        0xEF00_0032, // GSP ReleaseRight
                        0xE584_5000, // STR r5, [r4] (guest Unregister header)
                        0xE1A0_000C, // MOV r0, r12
                        0xEF00_0032, // GSP UnregisterInterruptRelayQueue
                    ],
                    &[b"gsp::Gpu"],
                )),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        // The guest creates its own one-shot event handle through SVC CreateEvent.
        let event_output_address = {
            let session = system.ncsd_session.as_mut().unwrap();
            let address = session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET - 4;
            assert!(session.set_current_register(4, 0x0010_2000));
            assert!(session.set_current_register(5, 0x3A76_7273));
            assert!(session.set_current_register(6, 0x0010_2010));
            assert!(session.set_current_register(7, address));
            for _ in 0..2 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            address
        };
        run_one_ipc_svc(&mut system);
        let event_handle = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_u32(event_output_address)
            .unwrap();
        assert_ne!(event_handle, 0);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(false)
        );

        // The guest writes "srv:", supplies both ConnectToPort pointers
        // through ordinary ARM11 instructions and executes the SVC itself.
        {
            let session = system.ncsd_session.as_mut().unwrap();
            assert!(session.set_current_register(4, 0x0010_2000));
            assert!(session.set_current_register(5, 0x3A76_7273));
            assert!(session.set_current_register(6, 0x0010_2010));
            for _ in 0..3 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.read_memory_u32(0x0010_2000).unwrap(), 0x3A76_7273);
            assert_eq!(session.current_registers().unwrap()[0], 0x0010_2010);
            assert_eq!(session.current_registers().unwrap()[1], 0x0010_2000);
        }
        run_one_ipc_svc(&mut system);
        let service_manager = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_u32(0x0010_2010)
            .unwrap();
        assert!(matches!(
            system
                .ncsd_session()
                .unwrap()
                .service_session_kind(service_manager),
            Some(ServiceSessionKind::ServiceManager {
                client_registered: false,
            })
        ));

        // srv:RegisterClient is written by the guest to its actual TLS:
        // header, PID translation descriptor/value and service handle in r0.
        let register_client_buffer = {
            let session = system.ncsd_session.as_mut().unwrap();
            let buffer = session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET;
            assert!(session.set_current_register(4, buffer));
            assert!(session.set_current_register(5, 0x0001_0002));
            assert!(session.set_current_register(6, 0x20));
            assert!(session.set_current_register(7, 0));
            assert!(session.set_current_register(12, service_manager));
            for _ in 0..4 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.read_memory_u32(buffer).unwrap(), 0x0001_0002);
            assert_eq!(session.read_memory_u32(buffer + 4).unwrap(), 0x20);
            assert_eq!(session.read_memory_u32(buffer + 8).unwrap(), 0);
            assert_eq!(session.current_registers().unwrap()[0], service_manager);
            buffer
        };
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, register_client_buffer, 2),
            vec![0x0001_0040, 0]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .service_manager_client_registered(service_manager),
            Some(true)
        );

        // srv:GetServiceHandle is also authored by guest STR/MOV instructions.
        let srv_buffer = {
            let session = system.ncsd_session.as_mut().unwrap();
            let buffer = session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET;
            assert!(session.set_current_register(4, buffer));
            assert!(session.set_current_register(5, 0x0005_0100));
            assert!(session.set_current_register(6, 0x3A70_7367));
            assert!(session.set_current_register(7, 0x7570_473A));
            assert!(session.set_current_register(8, 8));
            assert!(session.set_current_register(9, 0));
            assert!(session.set_current_register(12, service_manager));
            for _ in 0..6 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.read_memory_u32(buffer).unwrap(), 0x0005_0100);
            assert_eq!(session.read_memory_u32(buffer + 4).unwrap(), 0x3A70_7367);
            assert_eq!(session.read_memory_u32(buffer + 8).unwrap(), 0x7570_473A);
            assert_eq!(session.read_memory_u32(buffer + 12).unwrap(), 8);
            assert_eq!(session.read_memory_u32(buffer + 16).unwrap(), 0);
            assert_eq!(session.current_registers().unwrap()[0], service_manager);
            buffer
        };
        run_one_ipc_svc(&mut system);
        let srv_response = read_tls_ipc_response(&mut system, srv_buffer, 4);
        assert_eq!(srv_response[0], 0x0005_0042);
        assert_eq!(srv_response[1], 0);
        assert_eq!(srv_response[2], 0); // COPY_HANDLE descriptor
        let gsp_handle = srv_response[3];
        assert_ne!(gsp_handle, 0);
        assert!(matches!(
            system
                .ncsd_session()
                .unwrap()
                .service_session_kind(gsp_handle),
            Some(ServiceSessionKind::GspGpu {
                client_id: None,
                ..
            })
        ));

        // Now that GetServiceHandle has completed, the next guest LDR reads
        // the CreateEvent result from TLS-1 word without host-side injection.
        {
            let session = system.ncsd_session.as_mut().unwrap();
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(session.current_registers().unwrap()[8], event_handle);
        }

        // gsp::Gpu:RegisterInterruptRelayQueue is assembled entirely by
        // guest STR instructions; the guest also places the GSP handle in r0.
        let register_buffer = {
            let session = system.ncsd_session.as_mut().unwrap();
            let buffer = session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET;
            assert!(session.set_current_register(4, buffer));
            assert!(session.set_current_register(5, 0x0013_0042));
            assert!(session.set_current_register(6, 0));
            assert!(session.set_current_register(7, 0));
            assert!(session.set_current_register(12, gsp_handle));
            for _ in 0..5 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.read_memory_u32(buffer).unwrap(), 0x0013_0042);
            assert_eq!(session.read_memory_u32(buffer + 4).unwrap(), 0);
            assert_eq!(session.read_memory_u32(buffer + 8).unwrap(), 0);
            assert_eq!(session.read_memory_u32(buffer + 12).unwrap(), event_handle);
            assert_eq!(session.current_registers().unwrap()[0], gsp_handle);
            buffer
        };
        run_one_ipc_svc(&mut system);
        let register_response = read_tls_ipc_response(&mut system, register_buffer, 5);
        assert_eq!(register_response[0], 0x0013_0082);
        assert_eq!(register_response[1], 0);
        assert_eq!(register_response[2], 0); // First free GSP client slot
        assert_eq!(register_response[3], 0); // COPY_HANDLE descriptor
        let shared_memory_handle = register_response[4];
        assert_ne!(shared_memory_handle, 0);
        assert_eq!(system.gsp_service_registry().registered_client_count(), 1);

        // The guest loads the returned handle from its TLS IPC response,
        // prepares SVC MapMemoryBlock arguments and invokes the real ARM11 SVC.
        {
            let session = system.ncsd_session.as_mut().unwrap();
            assert!(session.set_current_register(6, GSP_SHARED_MEMORY_BASE));
            assert!(session.set_current_register(7, 3));
            assert!(session.set_current_register(8, 0x1000_0000));
            for _ in 0..5 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            let registers = session.current_registers().unwrap();
            assert_eq!(registers[0], shared_memory_handle);
            assert_eq!(registers[1], GSP_SHARED_MEMORY_BASE);
            assert_eq!(registers[2], 3);
            assert_eq!(registers[3], 0x1000_0000);
        }
        run_one_ipc_svc(&mut system);
        assert_eq!(
            system.ncsd_session().unwrap().core().regs[0],
            0,
            "guest MapMemoryBlock must succeed"
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .query_memory(GSP_SHARED_MEMORY_BASE)
                .state,
            crate::loader::ncsd::process::Arm11MemoryState::Shared
        );

        // The guest writes the complete TryAcquireRight IPC message and
        // moves the session handle into r0 before executing SendSyncRequest.
        let acquire_buffer = {
            let session = system.ncsd_session.as_mut().unwrap();
            let buffer = session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET;
            assert!(session.set_current_register(4, buffer));
            assert!(session.set_current_register(5, 0x0015_0002));
            assert!(session.set_current_register(6, 0));
            assert!(session.set_current_register(7, 0));
            assert!(session.set_current_register(12, gsp_handle));
            for _ in 0..4 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.read_memory_u32(buffer).unwrap(), 0x0015_0002);
            assert_eq!(session.read_memory_u32(buffer + 4).unwrap(), 0);
            assert_eq!(session.read_memory_u32(buffer + 8).unwrap(), 0);
            assert_eq!(session.current_registers().unwrap()[0], gsp_handle);
            buffer
        };
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, acquire_buffer, 2),
            vec![0x0015_0040, 0]
        );
        assert!(system.gsp_service_registry().owns_rendering_right(0));

        // Two commands are queued. The first halts after execution; the second
        // must remain pending until a second TriggerCmdReqQueue IPC arrives.
        // The guest command lists live in mapped linear FCRAM: this is CPU-
        // writable and shares the same physical backing with the GSP DMA view.
        let (command_lists_virtual_base, _) = map_test_linear_fcram(&mut system, 0x1000);
        let first_command_address = command_lists_virtual_base + 0x100;
        let second_command_address = command_lists_virtual_base + 0x110;
        let queue_address =
            GSP_SHARED_MEMORY_BASE + GspGxCommandQueue::client_queue_offset(0).unwrap();
        // The ARM11, not the test host, authors the queue header and both
        // ProcessCommandList entries through its normal write-back cache.
        // The first entry sets stop-after; the second must survive one trigger.
        {
            let session = system.ncsd_session.as_mut().unwrap();
            assert!(session.set_current_register(4, queue_address));
            assert!(session.set_current_register(5, 0x0000_0200));
            assert!(session.set_current_register(6, 0x0001_0001));
            assert!(session.set_current_register(7, first_command_address));
            assert!(session.set_current_register(8, 8));
            assert!(session.set_current_register(9, 0x0000_0001));
            assert!(session.set_current_register(10, second_command_address));
            assert!(session.set_current_register(11, 8));
            assert!(session.set_current_register(12, 1));

            for _ in 0..9 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }

            // The guest writes both command lists into FCRAM using ARM11 STRs.
            assert!(session.set_current_register(4, first_command_address));
            // The first guest command list writes a value matching IRQ_COMPARE's
            // low byte (0x78). IRQ_AUTOSTOP must generate P3D for this client.
            assert!(session.set_current_register(5, 0x0000_0078));
            assert!(session.set_current_register(6, 0x000F_0010));
            assert!(session.set_current_register(7, 0xCAFE_BABE));
            assert!(session.set_current_register(8, 0x000F_0101));
            for _ in 0..4 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            // Publish guest-written queue and command-list data before GSP reads it.
            for _ in 0..2 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }

            for (offset, expected) in [
                (0, 0x0000_0200),
                (0x20, 0x0001_0001),
                (0x24, first_command_address),
                (0x28, 8),
                (0x40, 1),
                (0x44, second_command_address),
                (0x48, 8),
                (0x3C, 1),
                (0x5C, 1),
            ] {
                assert_eq!(
                    session.read_memory_u32(queue_address + offset).unwrap(),
                    expected
                );
            }
        }

        // Both the TLS command word and service handle are prepared by guest
        // STR/MOV instructions before the actual GSP SendSyncRequest SVC.
        let trigger_buffer = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x000C_0000);
        assert_eq!(
            read_tls_ipc_response(&mut system, trigger_buffer, 2),
            vec![0x000C_0040, 0]
        );
        assert_eq!(system.gpu().register(0x010), Some(0x0000_0078));
        let mut queue_header = [0u8; GSP_GX_COMMAND_QUEUE_HEADER_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(queue_address, &mut queue_header)
            .unwrap();
        assert_eq!(queue_header[0], 1);
        assert_eq!(queue_header[1], 1);
        assert_ne!(queue_header[2] & 0x01, 0);
        assert_ne!(queue_header[3] & 0x01, 0);

        // Second trigger clears the halt latch and submits the remaining command.
        let trigger_buffer = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x000C_0000);
        assert_eq!(
            read_tls_ipc_response(&mut system, trigger_buffer, 2),
            vec![0x000C_0040, 0]
        );
        assert_eq!(system.gpu().register(0x101), Some(0xCAFE_BABE));
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(queue_address, &mut queue_header)
            .unwrap();
        assert_eq!(queue_header[0], 2);
        assert_eq!(queue_header[1], 0);
        assert_eq!(queue_header[2] & 0x01, 0);
        assert_eq!(queue_header[3] & 0x01, 0);

        // GX MemoryFill writes both VRAM buffers through TriggerCmdReqQueue.
        let fill_start_0 = VRAM_BASE + 0x2000;
        let fill_end_0 = fill_start_0 + 0x10;
        let fill_start_1 = 0x1F00_2020;
        let fill_end_1 = fill_start_1 + 0x18;
        let mut fill_queue = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        fill_queue[0] = 2;
        fill_queue[1] = 1;
        let fill_entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET + 2 * 0x20;
        fill_queue[fill_entry] = GSP_GX_COMMAND_MEMORY_FILL;
        for (index, value) in [
            fill_start_0,
            0x1122_3344,
            fill_end_0,
            fill_start_1,
            0x00A1_B2C3,
            fill_end_1,
            0x0101_0201,
        ]
        .into_iter()
        .enumerate()
        {
            let offset = fill_entry + 4 + index * 4;
            fill_queue[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &fill_queue)
            .unwrap();

        let fill_trigger_buffer = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x000C_0000);
        assert_eq!(
            read_tls_ipc_response(&mut system, fill_trigger_buffer, 2),
            vec![0x000C_0040, 0]
        );
        let mut fill_0_bytes = [0u8; 16];
        system
            .physical_memory()
            .read(fill_start_0, &mut fill_0_bytes)
            .unwrap();
        assert_eq!(
            fill_0_bytes,
            [
                0x44, 0x33, 0x22, 0x11, 0x44, 0x33, 0x22, 0x11, 0x44, 0x33, 0x22, 0x11, 0x44, 0x33,
                0x22, 0x11,
            ]
        );
        let mut fill_1_bytes = [0u8; 24];
        system
            .physical_memory()
            .read(VRAM_BASE + 0x2020, &mut fill_1_bytes)
            .unwrap();
        assert_eq!(
            fill_1_bytes,
            [
                0xC3, 0xB2, 0xA1, 0xC3, 0xB2, 0xA1, 0xC3, 0xB2, 0xA1, 0xC3, 0xB2, 0xA1, 0xC3, 0xB2,
                0xA1, 0xC3, 0xB2, 0xA1, 0xC3, 0xB2, 0xA1, 0xC3, 0xB2, 0xA1,
            ]
        );
        let mut relay_queue_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(GSP_SHARED_MEMORY_BASE, &mut relay_queue_bytes)
            .unwrap();
        let relay_queue = GspInterruptRelayQueue::parse(&relay_queue_bytes).unwrap();
        assert_eq!(
            relay_queue.pending_interrupts().unwrap(),
            // The first command list explicitly writes a matching IRQ_REQUEST,
            // which raises P3D; MemoryFill raises PSC0. The second list has no
            // matching request and must not produce another P3D event.
            vec![GspInterruptId::P3d, GspInterruptId::Psc0]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );

        // Buffer 1 alone uses the PSC1 fill unit and the 16-bit fill mode.
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .clear_event_handle(event_handle)
            .unwrap();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(
                GSP_SHARED_MEMORY_BASE,
                &GspInterruptRelayQueue::new().encode(),
            )
            .unwrap();
        let fill_start_1_only = 0x1F00_2040;
        let fill_end_1_only = fill_start_1_only + 0x10;
        let mut fill_queue_1_only = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        fill_queue_1_only[0] = 3;
        fill_queue_1_only[1] = 1;
        let fill_entry_1_only = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET + 3 * 0x20;
        fill_queue_1_only[fill_entry_1_only] = GSP_GX_COMMAND_MEMORY_FILL;
        for (index, value) in [
            0u32,
            0,
            0,
            fill_start_1_only,
            0x0000_ABCD,
            fill_end_1_only,
            0x0001_0000,
        ]
        .into_iter()
        .enumerate()
        {
            let offset = fill_entry_1_only + 4 + index * 4;
            fill_queue_1_only[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &fill_queue_1_only)
            .unwrap();

        let fill_1_only_trigger = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x000C_0000);
        assert_eq!(
            read_tls_ipc_response(&mut system, fill_1_only_trigger, 2),
            vec![0x000C_0040, 0]
        );
        let mut fill_1_only_bytes = [0u8; 16];
        system
            .physical_memory()
            .read(VRAM_BASE + 0x2040, &mut fill_1_only_bytes)
            .unwrap();
        assert_eq!(
            fill_1_only_bytes,
            [
                0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB, 0xCD, 0xAB,
                0xCD, 0xAB,
            ]
        );
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(GSP_SHARED_MEMORY_BASE, &mut relay_queue_bytes)
            .unwrap();
        let relay_queue_1_only = GspInterruptRelayQueue::parse(&relay_queue_bytes).unwrap();
        assert_eq!(
            relay_queue_1_only.pending_interrupts().unwrap(),
            vec![GspInterruptId::Psc1]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );

        // ReleaseRight must travel through the same guest IPC path.
        let release_buffer = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x0017_0000);
        assert_eq!(
            read_tls_ipc_response(&mut system, release_buffer, 2),
            vec![0x0017_0040, 0]
        );
        assert_eq!(system.gsp_service_registry().rendering_right_owner(), None);

        // Unregister releases the queue mapping and memory handle.
        let unregister_buffer = run_guest_gsp_ipc_request(&mut system, gsp_handle, 0x0014_0000);
        let unregister_response = read_tls_ipc_response(&mut system, unregister_buffer, 2);
        assert_eq!(unregister_response, vec![0x0014_0040, 0]);
        assert_eq!(system.gsp_service_registry().registered_client_count(), 0);
        assert!(matches!(
            system
                .ncsd_session()
                .unwrap()
                .service_session_kind(gsp_handle),
            Some(ServiceSessionKind::GspGpu {
                client_id: None,
                shared_memory_handle: None,
                event_handle: None,
                ..
            })
        ));
    }

    #[test]
    fn submits_pica_commands_from_guest_memory_into_register_file() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        system
            .physical_memory_mut()
            .write_u32(FCRAM_BASE + 0x2000, 0xDEAD_BEEF)
            .unwrap();
        system
            .physical_memory_mut()
            .write_u32(FCRAM_BASE + 0x2004, 0x000F_0100)
            .unwrap();

        let report = system
            .submit_pica_command_list_from_memory(FCRAM_BASE + 0x2000, 2)
            .unwrap();
        assert_eq!(report.commands, 1);
        assert_eq!(report.register_writes, 1);
        assert_eq!(system.gpu().register(0x100), Some(0xDEAD_BEEF));
    }

    #[test]
    fn submits_pica_command_list_across_physical_page_boundary() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let address = FCRAM_BASE + 0x2FFC;
        let mut command_bytes = [0u8; 8];
        command_bytes[..4].copy_from_slice(&0xA55A_1234u32.to_le_bytes());
        command_bytes[4..].copy_from_slice(&0x000F_0100u32.to_le_bytes());
        system
            .physical_memory_mut()
            .write(address, &command_bytes)
            .unwrap();

        let report = system
            .submit_pica_command_list_from_memory(address, 2)
            .unwrap();
        assert_eq!(report.commands, 1);
        assert_eq!(report.register_writes, 1);
        assert_eq!(system.gpu().register(0x100), Some(0xA55A_1234));
    }

    #[test]
    fn submits_pica_commands_from_registered_linear_memory() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        system.map_gpu_linear_region(0x1400_2000, 0x1000).unwrap();
        system
            .physical_memory_mut()
            .write_u32(FCRAM_BASE + 0x2000, 0xCAFE_BABE)
            .unwrap();
        system
            .physical_memory_mut()
            .write_u32(FCRAM_BASE + 0x2004, 0x000F_0100)
            .unwrap();

        let report = system
            .submit_pica_command_list_from_linear_memory(0x1400_2000, 2)
            .unwrap();
        assert_eq!(report.register_writes, 1);
        assert_eq!(system.gpu().register(0x100), Some(0xCAFE_BABE));
    }

    #[test]
    fn linear_command_submission_rejects_unregistered_virtual_addresses() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        assert!(
            system
                .submit_pica_command_list_from_linear_memory(0x1400_2000, 2)
                .is_err()
        );
        assert_eq!(system.gpu().register(0x100), Some(0));
    }

    #[test]
    fn invalid_guest_gpu_command_range_does_not_change_registers() {
        let mut system = System::new();
        assert!(matches!(
            system.submit_pica_command_list_from_memory(0x0010_2000, 2),
            Err(Error::Unimplemented(_))
        ));
    }

    #[test]
    fn gsp_interrupt_delivery_updates_client_shared_memory_and_requests_event_signal() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (shared_memory_base, queue_address) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let stack = session.address_space().layout().stack;
            let shared_block = [0u8; GSP_INTERRUPT_QUEUE_CLIENT_STRIDE as usize
                * crate::gpu::GSP_INTERRUPT_QUEUE_CLIENT_COUNT as usize];
            assert!(stack.mapped_size_bytes as usize >= shared_block.len());
            session
                .write_memory_bytes(stack.address, &shared_block)
                .unwrap();
            (
                stack.address,
                stack.address + GSP_INTERRUPT_QUEUE_CLIENT_STRIDE * 2,
            )
        };

        let report = system
            .enqueue_gsp_interrupt_for_client(shared_memory_base, 2, GspInterruptId::P3d)
            .unwrap();
        assert_eq!(report.client_id, 2);
        assert_eq!(report.interrupt, GspInterruptId::P3d);
        assert_eq!(
            report.push_result,
            GspInterruptQueuePushResult::Queued { slot: 0 }
        );
        assert!(report.event_signal_required);
        assert_eq!(report.pending_interrupts, 1);
        assert_eq!(report.error_code, 0);

        let mut bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(queue_address, &mut bytes)
            .unwrap();
        let queue = GspInterruptRelayQueue::parse(&bytes).unwrap();
        assert_eq!(queue.pending_interrupts().unwrap(), [GspInterruptId::P3d]);
    }

    #[test]
    fn gsp_interrupt_delivery_respects_guest_ignore_pdc_flag() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (shared_memory_base, queue_address) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let stack = session.address_space().layout().stack;
            let mut shared_block = [0u8; GSP_INTERRUPT_QUEUE_CLIENT_STRIDE as usize
                * crate::gpu::GSP_INTERRUPT_QUEUE_CLIENT_COUNT as usize];
            shared_block[GSP_INTERRUPT_QUEUE_CLIENT_STRIDE as usize + 3] =
                GSP_INTERRUPT_QUEUE_IGNORE_PDC;
            session
                .write_memory_bytes(stack.address, &shared_block)
                .unwrap();
            (
                stack.address,
                stack.address + GSP_INTERRUPT_QUEUE_CLIENT_STRIDE,
            )
        };

        let report = system
            .enqueue_gsp_interrupt_for_client(shared_memory_base, 1, GspInterruptId::Pdc0)
            .unwrap();
        assert_eq!(report.push_result, GspInterruptQueuePushResult::IgnoredPdc);
        assert!(!report.event_signal_required);
        assert_eq!(report.pending_interrupts, 0);
        assert_eq!(report.missed_pdc0, 0);

        let mut bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(queue_address, &mut bytes)
            .unwrap();
        let queue = GspInterruptRelayQueue::parse(&bytes).unwrap();
        assert!(queue.ignores_pdc());
        assert!(queue.pending_interrupts().unwrap().is_empty());
    }

    #[test]
    fn gsp_gx_request_dma_copies_linear_memory_to_vram_and_signals_dma() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        // RequestDMA accepts byte-granular spans. The legacy linear alias maps
        // to the same FCRAM backing used by the ARM11 process and GPU.
        let (linear_virtual_base, _linear_physical_base) =
            map_test_linear_fcram(&mut system, 0x1000);
        let source_virtual = linear_virtual_base + 0x11;
        let destination_virtual: u32 = VRAM_BASE + 0x20_003;
        let expected = [
            0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x17, 0x28, 0x39, 0x4A, 0x5B, 0x6C, 0x7D,
        ];
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(source_virtual, &expected)
            .unwrap();
        // The source bytes are dirty in the ARM11 cache; RequestDMA's flush flag
        // must write them back before the GPU/DMA engine reads physical memory.

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            assert_eq!(stack.address & 0xFFF, 0);
            assert!(stack.mapped_size_bytes as usize >= GSP_SHARED_MEMORY_SIZE);
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_REQUEST_DMA;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_virtual.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination_virtual.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&(expected.len() as u32).to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.dma_requests_completed, 1);
        assert!(report.flush_source_requested);
        assert_eq!(report.pending_commands, 0);
        assert!(report.halted);
        assert!(report.error.is_none());

        let mut actual = [0u8; 13];
        system
            .physical_memory()
            .read(destination_virtual, &mut actual)
            .unwrap();
        assert_eq!(actual, expected);

        // DMA is signaled only after the staged destination write completes.
        let interrupt_queue_address =
            shared_memory_base + GspInterruptRelayQueue::client_queue_offset(0).unwrap();
        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Dma]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );
    }

    #[test]
    fn cpu_dsb_dma_and_lcd_scanout_share_one_physical_framebuffer() {
        use crate::video::{
            LcdPanel, PDC_CONTROL, PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_A_SECOND,
            PDC_FRAMEBUFFER_B_FIRST, PDC_FRAMEBUFFER_B_SECOND, PDC_FRAMEBUFFER_FORMAT,
            PDC_FRAMEBUFFER_STRIDE, TOP_SCREEN_HEIGHT, TOP_SCREEN_WIDTH,
        };

        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture(&[
                    0xE580_1000, // STR r1, [r0]
                    0xEE07_0FBA, // MCR p15, 0, r0, c7, c10, 5 (DMB)
                    0xE580_3004, // STR r3, [r0, #4]
                    0xEE07_0F9A, // MCR p15, 0, r0, c7, c10, 4 (DSB)
                ])),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (source_virtual, source_physical) = map_test_linear_fcram(&mut system, 0x1000);
        let framebuffer_size = (TOP_SCREEN_WIDTH * TOP_SCREEN_HEIGHT * 4) as u32;
        let framebuffer_allocation_size = (framebuffer_size + 0xFFF) & !0xFFF;
        let (framebuffer_virtual, framebuffer_physical) =
            map_test_linear_fcram(&mut system, framebuffer_allocation_size);

        // Execute real guest ARM instructions. STR leaves the source dirty in
        // the CPU D-cache; FlushProcessDataCache queues its writeback, and the
        // guest DMB instruction must drain that write before DMA can observe it.
        let source_pixels = [
            0x44, 0x33, 0x22, 0x11, // first RGBA8 source pixel
            0x88, 0x77, 0x66, 0x55, // second RGBA8 source pixel
        ];
        {
            let session = system.ncsd_session_mut().unwrap();
            assert!(session.set_current_register(0, source_virtual));
            assert!(session.set_current_register(
                1,
                u32::from_le_bytes([
                    source_pixels[0],
                    source_pixels[1],
                    source_pixels[2],
                    source_pixels[3],
                ])
            ));
            assert!(session.set_current_register(
                3,
                u32::from_le_bytes([
                    source_pixels[4],
                    source_pixels[5],
                    source_pixels[6],
                    source_pixels[7],
                ])
            ));

            // STR r1, [r0]
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(
                session.flush_process_data_cache(source_virtual, 4).unwrap(),
                1
            );
            assert_eq!(session.pending_write_buffer_entries(), 1);
        }

        let mut physical_before_dmb = [0u8; 8];
        system
            .physical_memory()
            .read(source_physical, &mut physical_before_dmb)
            .unwrap();
        assert_eq!(physical_before_dmb, [0; 8]);

        {
            let session = system.ncsd_session_mut().unwrap();
            // MCR p15, 0, r0, c7, c10, 5 (DMB)
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(session.pending_write_buffer_entries(), 0);
        }

        let mut physical_after_dmb = [0u8; 4];
        system
            .physical_memory()
            .read(source_physical, &mut physical_after_dmb)
            .unwrap();
        assert_eq!(&physical_after_dmb, &source_pixels[..4]);

        {
            let session = system.ncsd_session_mut().unwrap();
            // STR r3, [r0, #4], followed by an explicit cache clean.
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(
                session
                    .flush_process_data_cache(source_virtual + 4, 4)
                    .unwrap(),
                1
            );
            assert_eq!(session.pending_write_buffer_entries(), 1);

            // MCR p15, 0, r0, c7, c10, 4 (DSB)
            assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            assert_eq!(session.pending_write_buffer_entries(), 0);
        }

        let mut physical_after_dsb = [0u8; 8];
        system
            .physical_memory()
            .read(source_physical, &mut physical_after_dsb)
            .unwrap();
        assert_eq!(physical_after_dsb, source_pixels);

        // Queue a synchronous GSP RequestDMA from the committed source into
        // the physical framebuffer that will be scanned out by the LCD.
        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_REQUEST_DMA;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_virtual.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&framebuffer_virtual.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&8u32.to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let dma_report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(dma_report.dma_requests_completed, 1);
        assert!(dma_report.flush_source_requested);
        assert!(dma_report.error.is_none());

        let mut dma_destination = [0u8; 8];
        system
            .physical_memory()
            .read(framebuffer_physical, &mut dma_destination)
            .unwrap();
        assert_eq!(dma_destination, source_pixels);

        // Configure both top LCD eyes to scan the same linear framebuffer.
        for (register, value) in [
            (PDC_FRAMEBUFFER_A_FIRST, framebuffer_physical),
            (PDC_FRAMEBUFFER_A_SECOND, framebuffer_physical),
            (PDC_FRAMEBUFFER_B_FIRST, framebuffer_physical),
            (PDC_FRAMEBUFFER_B_SECOND, framebuffer_physical),
            (PDC_FRAMEBUFFER_FORMAT, 0),
            (PDC_FRAMEBUFFER_STRIDE, (TOP_SCREEN_WIDTH * 4) as u32),
            (PDC_CONTROL, 0x0001_0001),
        ] {
            system
                .lcd_controller_mut()
                .write_register(LcdPanel::Top, register, value)
                .unwrap();
        }

        // The normal frame path invokes the same explicit physical scanout.
        let frame = system.run_frame_with_budget(0).unwrap();
        assert_eq!(frame.lcd_screens_scanned_out, 2);
        assert_eq!(
            &system.display().top_left().pixels()[..4],
            &[0x11, 0x22, 0x33, 0x44]
        );
        assert_eq!(
            &system.display().top_left().pixels()[..8],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(
            &system.display().top_right().pixels()[..8],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
    }

    #[test]
    fn gsp_gx_request_dma_requires_cpu_invalidation_after_device_write() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (source_virtual, source_physical) = map_test_linear_fcram(&mut system, 0x1000);
        let (destination_virtual, destination_physical) =
            map_test_linear_fcram(&mut system, 0x1000);
        let source_address = source_virtual + 0x100;
        let destination_address = destination_virtual + 0x100;
        let expected = 0xA1B2_C3D4u32;

        {
            let session = system.ncsd_session_mut().unwrap();
            session.write_memory_u32(source_address, expected).unwrap();
            // Prime a clean CPU cache line for the DMA destination before the
            // device writes it. The line must remain stale until invalidated.
            assert_eq!(session.read_memory_u32(destination_address).unwrap(), 0);
        }

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            assert_eq!(stack.address & 0xFFF, 0);
            assert!(stack.mapped_size_bytes as usize >= GSP_SHARED_MEMORY_SIZE);
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_REQUEST_DMA;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_address.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination_address.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&4u32.to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.dma_requests_completed, 1);
        assert!(report.flush_source_requested);
        assert!(report.error.is_none());

        // The source flush makes the CPU's dirty bytes visible to DMA.
        assert_eq!(
            system
                .physical_memory()
                .read_u32(source_physical + 0x100)
                .unwrap(),
            expected
        );
        // DMA commits the destination to shared physical memory.
        assert_eq!(
            system
                .physical_memory()
                .read_u32(destination_physical + 0x100)
                .unwrap(),
            expected
        );

        let session = system.ncsd_session_mut().unwrap();
        // Device writes do not snoop or silently invalidate the CPU's clean line.
        assert_eq!(session.read_memory_u32(destination_address).unwrap(), 0);
        assert_eq!(
            session
                .invalidate_process_data_cache(destination_address, 4)
                .unwrap(),
            1
        );
        assert_eq!(
            session.read_memory_u32(destination_address).unwrap(),
            expected
        );
    }

    #[test]
    fn gsp_gx_request_dma_cache_coherence_uses_physical_identity_across_aliases() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (old_virtual_base, physical_base) = map_test_linear_fcram(&mut system, 0x1000);
        let new_virtual_base = 0x3000_0000 + (physical_base - FCRAM_BASE);
        system
            .ncsd_session_mut()
            .unwrap()
            .map_linear_memory_region(new_virtual_base, physical_base, 0x1000)
            .unwrap();

        let source_address = old_virtual_base + 0x100;
        let destination_old_alias = old_virtual_base + 0x200;
        let destination_new_alias = new_virtual_base + 0x200;
        let expected = 0x5A6B_7C8Du32;

        {
            let session = system.ncsd_session_mut().unwrap();
            let baseline_cache_lines = session.address_space().data_cache_line_count();
            session.write_memory_u32(source_address, expected).unwrap();
            // Prime the destination through the new alias. Both aliases must
            // resolve to one physical cache line in the ARM11 data cache.
            assert_eq!(session.read_memory_u32(destination_new_alias).unwrap(), 0);
            assert_eq!(
                session.address_space().data_cache_line_count(),
                baseline_cache_lines + 2
            );
        }

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());
        let cache_lines_before_dma = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_REQUEST_DMA;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_address.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination_old_alias.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&4u32.to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.dma_requests_completed, 1);
        assert!(report.flush_source_requested);
        assert!(report.error.is_none());

        assert_eq!(
            system
                .physical_memory()
                .read_u32(physical_base + 0x100)
                .unwrap(),
            expected
        );
        assert_eq!(
            system
                .physical_memory()
                .read_u32(physical_base + 0x200)
                .unwrap(),
            expected
        );

        let session = system.ncsd_session_mut().unwrap();
        // RequestDMA's flush_source writes back and removes the dirty source
        // line. The unrelated destination line remains resident and clean.
        assert_eq!(
            session.address_space().data_cache_line_count(),
            cache_lines_before_dma - 1
        );
        // The DMA write is visible through physical backing, but the clean
        // destination line remains stale regardless of which alias reads it.
        assert_eq!(session.read_memory_u32(destination_old_alias).unwrap(), 0);
        assert_eq!(session.read_memory_u32(destination_new_alias).unwrap(), 0);
        assert_eq!(
            session
                .invalidate_process_data_cache(destination_new_alias, 4)
                .unwrap(),
            1
        );
        assert_eq!(
            session.address_space().data_cache_line_count(),
            cache_lines_before_dma - 2
        );
        // Invalidating through one alias exposes the DMA write through both.
        assert_eq!(
            session.read_memory_u32(destination_old_alias).unwrap(),
            expected
        );
        assert_eq!(
            session.read_memory_u32(destination_new_alias).unwrap(),
            expected
        );
        assert_eq!(
            session.address_space().data_cache_line_count(),
            cache_lines_before_dma - 1
        );
    }

    #[test]
    fn gsp_gx_request_dma_is_consumed_without_rendering_rights() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let destination = VRAM_BASE + 0x20_000;
        let before = [0xCC; 8];
        system
            .physical_memory_mut()
            .write(destination, &before)
            .unwrap();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_REQUEST_DMA;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&0x1400_0000u32.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&8u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, false);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.dma_requests_completed, 0);
        assert!(report.error.is_none());

        let mut after = [0u8; 8];
        system
            .physical_memory()
            .read(destination, &mut after)
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn gsp_gx_display_transfer_executes_tiled_to_linear_and_reports_completion() {
        use crate::gpu::{DisplayTransferRequest, execute_display_transfer};

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let stack = session.address_space().layout().stack;
            assert_eq!(stack.address & 0xFFF, 0);
            assert!(stack.mapped_size_bytes as usize >= GSP_SHARED_MEMORY_SIZE);
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        let top_left_framebuffer = VRAM_BASE + 0x100_000;
        let top_right_framebuffer = VRAM_BASE + 0x180_000;
        let bottom_framebuffer = VRAM_BASE + 0x200_000;
        fn encode_framebuffer_info(
            active_buffer: u32,
            left: u32,
            right: u32,
            stride: u32,
            format: u32,
            status: u32,
        ) -> [u8; GSP_FRAMEBUFFER_INFO_ENTRY_SIZE as usize] {
            let words = [active_buffer, left, right, stride, format, status, 0];
            let mut bytes = [0u8; GSP_FRAMEBUFFER_INFO_ENTRY_SIZE as usize];
            for (index, word) in words.into_iter().enumerate() {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            bytes
        }
        {
            let session = system.ncsd_session.as_mut().unwrap();
            let top_info = shared_memory_base + GSP_TOP_FRAMEBUFFER_INFO_OFFSET;
            let top_entry =
                top_info + GSP_FRAMEBUFFER_INFO_HEADER_SIZE + GSP_FRAMEBUFFER_INFO_ENTRY_SIZE;
            session
                .write_memory_bytes(
                    top_entry,
                    &encode_framebuffer_info(
                        1,
                        top_left_framebuffer,
                        top_right_framebuffer,
                        (TOP_SCREEN_WIDTH * 4) as u32,
                        0,
                        1,
                    ),
                )
                .unwrap();
            session.write_memory_bytes(top_info, &[1, 1, 0, 0]).unwrap();

            let bottom_info = shared_memory_base + GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET;
            let bottom_entry = bottom_info + GSP_FRAMEBUFFER_INFO_HEADER_SIZE;
            session
                .write_memory_bytes(
                    bottom_entry,
                    &encode_framebuffer_info(
                        0,
                        bottom_framebuffer,
                        0,
                        (BOTTOM_SCREEN_WIDTH * 4) as u32,
                        0,
                        0,
                    ),
                )
                .unwrap();
            session
                .write_memory_bytes(bottom_info, &[0, 1, 0, 0])
                .unwrap();
        }

        let linear_source = VRAM_BASE + 0x20_000;
        let tiled_source = VRAM_BASE + 0x40_000;
        let linear_output = VRAM_BASE + 0x60_000;
        let mut expected = vec![0u8; 64 * 64 * 4];
        for y in 0..64usize {
            for x in 0..64usize {
                let offset = (y * 64 + x) * 4;
                expected[offset..offset + 4].copy_from_slice(&[
                    x as u8,
                    y as u8,
                    (x ^ y) as u8,
                    255,
                ]);
            }
        }
        system
            .physical_memory_mut()
            .write(linear_source, &expected)
            .unwrap();
        execute_display_transfer(
            system.physical_memory_mut(),
            DisplayTransferRequest {
                input_address: linear_source,
                output_address: tiled_source,
                input_width: 64,
                input_height: 64,
                output_width: 64,
                output_height: 64,
                flags: crate::gpu::DISPLAY_TRANSFER_LINEAR_TO_TILED,
            },
        )
        .unwrap();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&tiled_source.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&linear_output.to_le_bytes());
        let dimensions = (64u32 << 16) | 64;
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&dimensions.to_le_bytes());
        queue_bytes[entry + 16..entry + 20].copy_from_slice(&dimensions.to_le_bytes());

        let queue_address = shared_memory_base + GspGxCommandQueue::client_queue_offset(0).unwrap();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &queue_bytes)
            .unwrap();
        let report = system
            .process_gsp_gx_command_queue(shared_memory_base, 0)
            .unwrap();

        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.display_transfers_completed, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.halted);
        assert!(report.error.is_none());
        assert!(
            !system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER)
        );

        // The selected GSP framebuffers are physically resolved and applied
        // to the two LCD PDCs before the completion interrupt is delivered.
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_A_SECOND)
                .unwrap(),
            top_left_framebuffer
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_B_SECOND)
                .unwrap(),
            top_right_framebuffer
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_STRIDE)
                .unwrap(),
            (TOP_SCREEN_WIDTH * 4) as u32
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_SELECT)
                .unwrap(),
            1
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Bottom, PDC_FRAMEBUFFER_A_FIRST)
                .unwrap(),
            bottom_framebuffer
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Bottom, PDC_FRAMEBUFFER_SELECT)
                .unwrap(),
            0
        );
        let mut top_header = [0u8; 4];
        let mut bottom_header = [0u8; 4];
        {
            let session = system.ncsd_session.as_mut().unwrap();
            session
                .read_memory_bytes(
                    shared_memory_base + GSP_TOP_FRAMEBUFFER_INFO_OFFSET,
                    &mut top_header,
                )
                .unwrap();
            session
                .read_memory_bytes(
                    shared_memory_base + GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET,
                    &mut bottom_header,
                )
                .unwrap();
        }
        assert_eq!(top_header[1] & GSP_FRAMEBUFFER_INFO_NEW_DATA, 0);
        assert_eq!(bottom_header[1] & GSP_FRAMEBUFFER_INFO_NEW_DATA, 0);

        // With no new metadata, GSP toggles each panel's next-buffer selector.
        system
            .update_lcd_from_gsp_shared_memory(shared_memory_base, 0)
            .unwrap();
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_SELECT)
                .unwrap(),
            0
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Bottom, PDC_FRAMEBUFFER_SELECT)
                .unwrap(),
            1
        );

        // DisplayTransfer completion must enqueue PPF for the rights owner
        // and signal that client's registered process-local event.
        let interrupt_queue_address =
            shared_memory_base + GspInterruptRelayQueue::client_queue_offset(0).unwrap();
        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );

        let mut actual = vec![0u8; expected.len()];
        system
            .physical_memory()
            .read(linear_output, &mut actual)
            .unwrap();
        assert_eq!(actual, expected);

        // Exercise the tiled-to-linear 2x1 box filter through the GSP GX
        // queue. Register dimensions remain equal; the physical output width
        // is reduced by the transfer engine.
        let scaled_linear_source = VRAM_BASE + 0xD0_000;
        let scaled_tiled_source = VRAM_BASE + 0xE0_000;
        let scaled_linear_output = VRAM_BASE + 0xF0_000;
        let input_width = 128usize;
        let input_height = 64usize;
        let mut scaled_input = vec![0u8; input_width * input_height * 4];
        let mut expected_scaled = vec![0u8; (input_width / 2) * input_height * 4];
        for y in 0..input_height {
            for x in 0..input_width {
                let pair_x = x / 2;
                let sample_x = x % 2;
                let offset = (y * input_width + x) * 4;
                let red = (pair_x * 3 + sample_x * 2) as u8;
                let green = (y * 2) as u8;
                let blue = (pair_x * 4 + sample_x * 2) as u8;
                // RGBA8 memory order is A, B, G, R.
                scaled_input[offset..offset + 4].copy_from_slice(&[255, blue, green, red]);
            }
        }
        for y in 0..input_height {
            for x in 0..(input_width / 2) {
                let offset = (y * (input_width / 2) + x) * 4;
                expected_scaled[offset..offset + 4].copy_from_slice(&[
                    255,
                    (x * 4 + 1) as u8,
                    (y * 2) as u8,
                    (x * 3 + 1) as u8,
                ]);
            }
        }
        system
            .physical_memory_mut()
            .write(scaled_linear_source, &scaled_input)
            .unwrap();
        execute_display_transfer(
            system.physical_memory_mut(),
            DisplayTransferRequest {
                input_address: scaled_linear_source,
                output_address: scaled_tiled_source,
                input_width: input_width as u16,
                input_height: input_height as u16,
                output_width: input_width as u16,
                output_height: input_height as u16,
                flags: crate::gpu::DISPLAY_TRANSFER_LINEAR_TO_TILED,
            },
        )
        .unwrap();

        let mut scaled_queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        scaled_queue_bytes[1] = 1;
        let scaled_entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        scaled_queue_bytes[scaled_entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        scaled_queue_bytes[scaled_entry + 2] = 1;
        scaled_queue_bytes[scaled_entry + 4..scaled_entry + 8]
            .copy_from_slice(&scaled_tiled_source.to_le_bytes());
        scaled_queue_bytes[scaled_entry + 8..scaled_entry + 12]
            .copy_from_slice(&scaled_linear_output.to_le_bytes());
        let scaled_dimensions = ((input_height as u32) << 16) | input_width as u32;
        scaled_queue_bytes[scaled_entry + 12..scaled_entry + 16]
            .copy_from_slice(&scaled_dimensions.to_le_bytes());
        scaled_queue_bytes[scaled_entry + 16..scaled_entry + 20]
            .copy_from_slice(&scaled_dimensions.to_le_bytes());
        scaled_queue_bytes[scaled_entry + 20..scaled_entry + 24]
            .copy_from_slice(&crate::gpu::DISPLAY_TRANSFER_SCALE_X.to_le_bytes());

        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &scaled_queue_bytes)
            .unwrap();
        let scaled_report = system
            .process_gsp_gx_command_queue(shared_memory_base, 0)
            .unwrap();
        assert_eq!(scaled_report.commands_consumed, 1);
        assert_eq!(scaled_report.display_transfers_completed, 1);
        assert!(scaled_report.error.is_none());

        let mut actual_scaled = vec![0u8; expected_scaled.len()];
        system
            .physical_memory()
            .read(scaled_linear_output, &mut actual_scaled)
            .unwrap();
        assert_eq!(actual_scaled, expected_scaled);

        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf, GspInterruptId::Ppf],
            "successful 2x1 tiled-to-linear transfer must enqueue PPF"
        );

        // Exercise the 32x32 render-block untile path through the GSP GX queue.
        let block32_linear_source = VRAM_BASE + 0x11_0000;
        let block32_tiled_source = VRAM_BASE + 0x12_0000;
        let block32_linear_output = VRAM_BASE + 0x13_0000;
        let block32_expected = expected.clone();
        system
            .physical_memory_mut()
            .write(block32_linear_source, &block32_expected)
            .unwrap();
        execute_display_transfer(
            system.physical_memory_mut(),
            DisplayTransferRequest {
                input_address: block32_linear_source,
                output_address: block32_tiled_source,
                input_width: 64,
                input_height: 64,
                output_width: 64,
                output_height: 64,
                flags: crate::gpu::DISPLAY_TRANSFER_LINEAR_TO_TILED
                    | crate::gpu::DISPLAY_TRANSFER_BLOCKS_32X32,
            },
        )
        .unwrap();

        let mut block32_queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        block32_queue_bytes[1] = 1;
        let block32_entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        block32_queue_bytes[block32_entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        block32_queue_bytes[block32_entry + 2] = 1;
        block32_queue_bytes[block32_entry + 4..block32_entry + 8]
            .copy_from_slice(&block32_tiled_source.to_le_bytes());
        block32_queue_bytes[block32_entry + 8..block32_entry + 12]
            .copy_from_slice(&block32_linear_output.to_le_bytes());
        block32_queue_bytes[block32_entry + 12..block32_entry + 16]
            .copy_from_slice(&dimensions.to_le_bytes());
        block32_queue_bytes[block32_entry + 16..block32_entry + 20]
            .copy_from_slice(&dimensions.to_le_bytes());
        block32_queue_bytes[block32_entry + 20..block32_entry + 24]
            .copy_from_slice(&crate::gpu::DISPLAY_TRANSFER_BLOCKS_32X32.to_le_bytes());

        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &block32_queue_bytes)
            .unwrap();
        let block32_report = system
            .process_gsp_gx_command_queue(shared_memory_base, 0)
            .unwrap();
        assert_eq!(block32_report.commands_consumed, 1);
        assert_eq!(block32_report.display_transfers_completed, 1);
        assert!(block32_report.error.is_none());

        let mut actual_block32 = vec![0u8; block32_expected.len()];
        system
            .physical_memory()
            .read(block32_linear_output, &mut actual_block32)
            .unwrap();
        assert_eq!(actual_block32, block32_expected);

        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [
                GspInterruptId::Ppf,
                GspInterruptId::Ppf,
                GspInterruptId::Ppf
            ],
            "32x32 tiled-to-linear transfer must enqueue PPF"
        );
        // A documented RGB8 -> RGBA8 tiled transfer completes its memory
        // operation without raising PPF. Preserve the already-pending PPF
        // event from the first RGBA8 -> RGBA8 transfer, but do not enqueue a
        // second one for this unsupported completion pair.
        let rgb8_linear_source = VRAM_BASE + 0x80_000;
        let rgb8_tiled_source = VRAM_BASE + 0xA0_000;
        let rgb8_rgba8_output = VRAM_BASE + 0xC0_000;
        let mut rgb8_source = vec![0u8; 64 * 64 * 3];
        let mut expected_rgba8 = vec![0u8; 64 * 64 * 4];
        for y in 0..64usize {
            for x in 0..64usize {
                let source_offset = (y * 64 + x) * 3;
                let output_offset = (y * 64 + x) * 4;
                let red = x as u8;
                let green = y as u8;
                let blue = (x ^ y) as u8;
                rgb8_source[source_offset..source_offset + 3].copy_from_slice(&[blue, green, red]);
                expected_rgba8[output_offset..output_offset + 4]
                    .copy_from_slice(&[255, blue, green, red]);
            }
        }
        system
            .physical_memory_mut()
            .write(rgb8_linear_source, &rgb8_source)
            .unwrap();
        execute_display_transfer(
            system.physical_memory_mut(),
            DisplayTransferRequest {
                input_address: rgb8_linear_source,
                output_address: rgb8_tiled_source,
                input_width: 64,
                input_height: 64,
                output_width: 64,
                output_height: 64,
                flags: crate::gpu::DISPLAY_TRANSFER_LINEAR_TO_TILED | (1 << 8) | (1 << 12),
            },
        )
        .unwrap();

        let mut second_queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        second_queue_bytes[1] = 1;
        let second_entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        second_queue_bytes[second_entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        second_queue_bytes[second_entry + 2] = 1;
        second_queue_bytes[second_entry + 4..second_entry + 8]
            .copy_from_slice(&rgb8_tiled_source.to_le_bytes());
        second_queue_bytes[second_entry + 8..second_entry + 12]
            .copy_from_slice(&rgb8_rgba8_output.to_le_bytes());
        second_queue_bytes[second_entry + 12..second_entry + 16]
            .copy_from_slice(&dimensions.to_le_bytes());
        second_queue_bytes[second_entry + 16..second_entry + 20]
            .copy_from_slice(&dimensions.to_le_bytes());
        second_queue_bytes[second_entry + 20..second_entry + 24]
            .copy_from_slice(&(1u32 << 8).to_le_bytes());

        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(queue_address, &second_queue_bytes)
            .unwrap();
        let second_report = system
            .process_gsp_gx_command_queue(shared_memory_base, 0)
            .unwrap();
        assert_eq!(second_report.commands_consumed, 1);
        assert_eq!(second_report.display_transfers_completed, 1);
        assert!(second_report.error.is_none());

        let mut actual_rgba8 = vec![0u8; expected_rgba8.len()];
        system
            .physical_memory()
            .read(rgb8_rgba8_output, &mut actual_rgba8)
            .unwrap();
        assert_eq!(actual_rgba8, expected_rgba8);

        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [
                GspInterruptId::Ppf,
                GspInterruptId::Ppf,
                GspInterruptId::Ppf
            ],
            "RGB8 -> RGBA8 must not enqueue an additional PPF"
        );

        assert!(
            system
                .gsp_busy_state
                .is_busy(GSP_GX_COMMAND_DISPLAY_TRANSFER),
            "a transfer without PPF keeps the relative DisplayTransfer busy flag"
        );
    }

    #[test]
    fn gsp_gx_display_transfer_to_fcram_requires_cpu_invalidation() {
        use crate::gpu::{DISPLAY_TRANSFER_LINEAR_TO_TILED, execute_display_transfer};

        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        const WIDTH: u16 = 64;
        const HEIGHT: u16 = 64;
        const BUFFER_SIZE: usize = WIDTH as usize * HEIGHT as usize * 4;
        let (output_virtual, output_physical) =
            map_test_linear_fcram(&mut system, BUFFER_SIZE as u32);

        // Prime a clean ARM11 cache copy of the destination before the
        // DisplayTransfer engine writes the shared physical backing.
        let zeros = vec![0u8; BUFFER_SIZE];
        system
            .physical_memory_mut()
            .write(output_physical, &zeros)
            .unwrap();
        {
            let session = system.ncsd_session_mut().unwrap();
            let mut cached = vec![0u8; BUFFER_SIZE];
            session
                .read_memory_bytes(output_virtual, &mut cached)
                .unwrap();
            assert_eq!(cached, zeros);
        }

        let mut expected = vec![0u8; BUFFER_SIZE];
        for y in 0..HEIGHT as usize {
            for x in 0..WIDTH as usize {
                let offset = (y * WIDTH as usize + x) * 4;
                expected[offset..offset + 4].copy_from_slice(&[
                    x as u8,
                    y as u8,
                    (x ^ y) as u8,
                    255,
                ]);
            }
        }

        let linear_source = VRAM_BASE + 0x20_000;
        let tiled_source = VRAM_BASE + 0x40_000;
        system
            .physical_memory_mut()
            .write(linear_source, &expected)
            .unwrap();
        execute_display_transfer(
            system.physical_memory_mut(),
            DisplayTransferRequest {
                input_address: linear_source,
                output_address: tiled_source,
                input_width: WIDTH,
                input_height: HEIGHT,
                output_width: WIDTH,
                output_height: HEIGHT,
                flags: DISPLAY_TRANSFER_LINEAR_TO_TILED,
            },
        )
        .unwrap();

        let mut queue_bytes = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&tiled_source.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&output_virtual.to_le_bytes());
        let dimensions = (u32::from(HEIGHT) << 16) | u32::from(WIDTH);
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&dimensions.to_le_bytes());
        queue_bytes[entry + 16..entry + 20].copy_from_slice(&dimensions.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.display_transfers_completed, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.error.is_none());

        // The transfer engine writes the shared backing, but it does not
        // snoop or silently evict the CPU's clean cache copy.
        let mut physical = vec![0u8; BUFFER_SIZE];
        system
            .physical_memory()
            .read(output_physical, &mut physical)
            .unwrap();
        assert_eq!(physical, expected);

        let session = system.ncsd_session_mut().unwrap();
        let mut stale = vec![0u8; BUFFER_SIZE];
        session
            .read_memory_bytes(output_virtual, &mut stale)
            .unwrap();
        assert_eq!(stale, zeros);

        assert!(
            session
                .invalidate_process_data_cache(output_virtual, BUFFER_SIZE as u32)
                .unwrap()
                > 0
        );
        let mut visible = vec![0u8; BUFFER_SIZE];
        session
            .read_memory_bytes(output_virtual, &mut visible)
            .unwrap();
        assert_eq!(visible, expected);
    }

    #[test]
    fn gsp_gx_display_transfer_is_consumed_without_rendering_rights() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&(VRAM_BASE + 0x20_000).to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&(VRAM_BASE + 0x40_000).to_le_bytes());
        let dimensions = (64u32 << 16) | 64;
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&dimensions.to_le_bytes());
        queue_bytes[entry + 16..entry + 20].copy_from_slice(&dimensions.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, false);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.display_transfers_completed, 0);
        assert!(report.error.is_none());
    }

    #[test]
    fn gsp_gx_process_command_list_flushes_cache_before_pica_submission() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (command_list_address, command_list_physical_base) =
            map_test_linear_fcram(&mut system, 0x1000);
        let baseline_cache_lines = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_u32(command_list_address, 0xDEAD_BEEF)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_u32(command_list_address + 4, 0x000F_0100)
            .unwrap();
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines + 1
        );

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[0] = 0;
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = crate::gpu::GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[entry + 2] = 1; // halt after this entry
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&command_list_address.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&8u32.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&1u32.to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);

        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.command_lists_submitted, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.cache_flush_requested);
        assert!(report.gas_blend_update_requested);
        assert!(report.halted);
        assert!(report.error.is_none());
        assert_eq!(system.gpu().register(0x100), Some(0xDEAD_BEEF));
        assert_eq!(&queue.encode_header()[0..4], &[1, 0, 1, 1]);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines
        );

        // The command-list flush invalidated the CPU line after writing it
        // back. A later device-side update must be visible on the next load.
        system
            .physical_memory_mut()
            .write(command_list_physical_base, &0xCAFE_BABEu32.to_le_bytes())
            .unwrap();
        assert_eq!(
            system
                .ncsd_session_mut()
                .unwrap()
                .read_memory_u32(command_list_address)
                .unwrap(),
            0xCAFE_BABE
        );
    }

    /// Guest-mapped buffers for a one-triangle draw through the GSP queue.
    struct RenderFixture {
        command_list_address: u32,
        vertex_address: u32,
        vertex_physical: u32,
        target_address: u32,
        target_physical: u32,
    }

    const RENDER_TARGET_REGISTERS: (u32, u32) = (2, (7 << 12) | 8);

    /// Register writes for a guest-side 4x4 clip transform implemented by four
    /// DPHI instructions. The four float32 constants are matrix rows:
    /// x' = 0.25*x - 1, y' = 0.25*y - 1, z' = z, w' = 1.
    fn guest_clip_transform_register_writes() -> Vec<(u16, u32)> {
        const OPDESC_DATA: u16 = crate::gpu::REG_VSH_OPDESCS_DATA0;
        const OPDESC_INDEX: u16 = crate::gpu::REG_VSH_OPDESCS_INDEX;
        const CODE_DATA: u16 = crate::gpu::REG_VSH_CODETRANSFER_DATA0;
        const CODE_INDEX: u16 = crate::gpu::REG_VSH_CODETRANSFER_INDEX;
        const UNIFORM_DATA: u16 = crate::gpu::REG_VSH_FLOATUNIFORM_DATA0;
        const UNIFORM_INDEX: u16 = crate::gpu::REG_VSH_FLOATUNIFORM_INDEX;
        const END: u32 = 0x22 << 26;

        let descriptor = |mask: u32| mask | (0x1B << 5) | (0x1B << 14) | (0x1B << 23);
        let dphi = |uniform: u32, descriptor_index: u32| {
            (0x18 << 26) | ((0x20 + uniform) << 7) | descriptor_index
        };

        let mut writes = Vec::with_capacity(2 + 4 + 2 + 5 + 1 + 16 + 1);
        // The guest enables depth testing (less), all RGBA write masks and
        // depth writes. Separate buffer permissions also allow RGBA/depth.
        writes.push((crate::gpu::REG_DEPTH_COLOR_MASK, 0x1F41));
        writes.push((crate::gpu::REG_COLORBUFFER_WRITE, 0xF));
        writes.push((crate::gpu::REG_DEPTHBUFFER_WRITE, 0x2));
        writes.push((OPDESC_INDEX, 0));
        for lane in 0..4 {
            writes.push((OPDESC_DATA, descriptor(1 << (3 - lane))));
        }
        writes.push((CODE_INDEX, 0));
        for uniform in 0..4 {
            writes.push((CODE_DATA, dphi(uniform, uniform)));
        }
        writes.push((CODE_DATA, END));
        writes.push((UNIFORM_INDEX, 0x8000_0000));
        for vector in [
            [0.25f32, 0.0, 0.0, -1.0],
            [0.0, 0.25, 0.0, -1.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ] {
            for component in vector.into_iter().rev() {
                writes.push((UNIFORM_DATA, component.to_bits()));
            }
        }
        writes
    }

    fn configure_guest_clip_transform(gpu: &mut crate::gpu::Pica200) {
        for (register, value) in guest_clip_transform_register_writes() {
            gpu.write_register(register, value).unwrap();
        }
    }

    /// Loads a process, maps linear FCRAM buffers and programs the GPU for a
    /// triangle covering the lower-left half of an 8x8 RGBA8 target.
    fn render_fixture(system: &mut System) -> RenderFixture {
        use crate::gpu::{
            ClipDepthRange, PicaRenderSettings, REG_ATTRIBBUFFER0_OFFSET,
            REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW, REG_COLORBUFFER_FORMAT,
            REG_COLORBUFFER_LOC, REG_DEPTHMAP_ENABLE, REG_DEPTHMAP_OFFSET, REG_DEPTHMAP_SCALE,
            REG_DEPTHMAP_TRANSFORM_ENABLE, REG_FRAMEBUFFER_BLOCK32, REG_FRAMEBUFFER_DIM,
            REG_NUMVERTICES, REG_SH_OUTMAP_O0, REG_SH_OUTMAP_TOTAL, REG_VIEWPORT_HEIGHT,
            REG_VIEWPORT_WIDTH, REG_VIEWPORT_XY, REG_VSH_ATTRIBUTES_PERMUTATION_HIGH,
            REG_VSH_ATTRIBUTES_PERMUTATION_LOW, REG_VSH_ENTRYPOINT, REG_VSH_INPUTBUFFER_CONFIG,
            REG_VSH_OUTMAP_MASK,
        };

        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let (command_list_address, _) = map_test_linear_fcram(system, 0x1000);
        let (vertex_address, vertex_physical) = map_test_linear_fcram(system, 0x1000);
        let (target_address, target_physical) = map_test_linear_fcram(system, 0x1000);

        let gpu = system.gpu_mut();
        for (register, value) in [
            (REG_ATTRIBBUFFERS_LOC, vertex_physical >> 3),
            (REG_ATTRIBBUFFERS_FORMAT_LOW, 0x1),
            (REG_ATTRIBBUFFERS_FORMAT_HIGH, 0),
            (REG_ATTRIBBUFFER0_OFFSET, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 1, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28)),
            (REG_VSH_INPUTBUFFER_CONFIG, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0),
            (REG_VSH_ENTRYPOINT, 0),
            (REG_NUMVERTICES, 3),
            (REG_COLORBUFFER_LOC, target_physical >> 3),
            (REG_COLORBUFFER_FORMAT, RENDER_TARGET_REGISTERS.0),
            (REG_FRAMEBUFFER_BLOCK32, 0),
            (REG_FRAMEBUFFER_DIM, RENDER_TARGET_REGISTERS.1),
            (REG_VIEWPORT_WIDTH, 0x0041_0000), // Float24 half-width: 4
            (REG_VIEWPORT_HEIGHT, 0x0041_0000), // Float24 half-height: 4
            (REG_VIEWPORT_XY, 0),
            (REG_DEPTHMAP_TRANSFORM_ENABLE, 1), // Enable scale/offset transform
            (REG_DEPTHMAP_SCALE, 0x003E_0000),  // Float24 0.5
            (REG_DEPTHMAP_OFFSET, 0x003E_0000), // Float24 0.5
            (REG_DEPTHMAP_ENABLE, 1),           // Z buffering
        ] {
            gpu.write_register(register, value).unwrap();
        }
        for index in 0..7u16 {
            gpu.write_register(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F)
                .unwrap();
        }
        configure_guest_clip_transform(gpu);
        gpu.write_register(REG_SH_OUTMAP_O0, 0x0302_0100).unwrap();
        gpu.write_register(REG_SH_OUTMAP_TOTAL, 1).unwrap();
        gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();

        system.set_pica_rendering(Some(PicaRenderSettings {
            clip_depth_range: ClipDepthRange::NegativeOneToOne,
            default_color: [200, 100, 50, 255],
        }));
        RenderFixture {
            command_list_address,
            vertex_address,
            vertex_physical,
            target_address,
            target_physical,
        }
    }

    /// Writes one DRAWARRAYS trigger from the CPU and runs it through the GX
    /// queue with a command-list flush. Returns the queue report.
    fn run_draw_through_gsp(
        system: &mut System,
        fixture: &RenderFixture,
    ) -> GspGxCommandQueueReport {
        let list = fixture.command_list_address;
        let session = system.ncsd_session_mut().unwrap();
        session.write_memory_u32(list, 1).unwrap();
        session.write_memory_u32(list + 4, 0x000F_022E).unwrap();
        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = crate::gpu::GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&list.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&8u32.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&1u32.to_le_bytes());
        queue_bytes[entry + 28..entry + 32].copy_from_slice(&1u32.to_le_bytes());
        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true)
    }

    fn rendered_pixel(system: &System, target_physical: u32, x: usize, y: usize) -> [u8; 4] {
        let config = crate::gpu::PicaRenderTargetConfig::from_registers(
            target_physical >> 3,
            RENDER_TARGET_REGISTERS.0,
            0,
            RENDER_TARGET_REGISTERS.1,
        )
        .unwrap();
        let pixels = config.read_rgba8(system.physical_memory()).unwrap();
        let offset = (y * 8 + x) * 4;
        [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ]
    }

    #[test]
    fn gsp_render_transfer_and_lcd_scanout_form_one_complete_frame() {
        use crate::gpu::{
            ClipDepthRange, GSP_GX_COMMAND_DISPLAY_TRANSFER, GSP_GX_COMMAND_ENTRY_SIZE,
            GSP_GX_COMMAND_FIRST_ENTRY_OFFSET, GSP_GX_COMMAND_MEMORY_FILL,
            GSP_GX_COMMAND_PROCESS_COMMAND_LIST, GSP_GX_COMMAND_QUEUE_SIZE, PicaDepthBufferConfig,
            PicaRenderSettings, REG_ATTRIBBUFFER0_OFFSET, REG_ATTRIBBUFFERS_FORMAT_HIGH,
            REG_ATTRIBBUFFERS_FORMAT_LOW, REG_ATTRIBBUFFERS_LOC, REG_COLORBUFFER_FORMAT,
            REG_COLORBUFFER_LOC, REG_DEPTHBUFFER_FORMAT, REG_DEPTHBUFFER_LOC, REG_DEPTHBUFFER_READ,
            REG_DEPTHBUFFER_WRITE, REG_DEPTHMAP_ENABLE, REG_DEPTHMAP_OFFSET, REG_DEPTHMAP_SCALE,
            REG_DEPTHMAP_TRANSFORM_ENABLE, REG_FRAMEBUFFER_BLOCK32, REG_FRAMEBUFFER_DIM,
            REG_LOGIC_OP, REG_NUMVERTICES, REG_SH_OUTMAP_O0, REG_SH_OUTMAP_TOTAL,
            REG_VIEWPORT_HEIGHT, REG_VIEWPORT_WIDTH, REG_VIEWPORT_XY,
            REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, REG_VSH_ATTRIBUTES_PERMUTATION_LOW,
            REG_VSH_ENTRYPOINT, REG_VSH_INPUTBUFFER_CONFIG, REG_VSH_OUTMAP_MASK, VRAM_BASE,
        };
        use crate::video::{
            LcdPanel, PDC_CONTROL, PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_A_SECOND,
            PDC_FRAMEBUFFER_B_FIRST, PDC_FRAMEBUFFER_B_SECOND, PDC_FRAMEBUFFER_FORMAT,
            PDC_FRAMEBUFFER_STRIDE, TOP_SCREEN_WIDTH,
        };

        const WIDTH: usize = 400;
        const HEIGHT: usize = 240;
        const COMMAND_LIST: u32 = VRAM_BASE + 0x10_000;
        const VERTICES: u32 = VRAM_BASE + 0x20_000;
        const TILED_TARGET: u32 = VRAM_BASE + 0x40_000;
        const LINEAR_FRAMEBUFFER: u32 = VRAM_BASE + 0xA0_000;
        const DEPTH_TARGET: u32 = VRAM_BASE + 0x10_0000;
        const DEPTH_BYTES: u32 = (WIDTH * HEIGHT * 3) as u32;
        const GUEST_VRAM_BASE: u32 = 0x1F00_0000;

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let gpu = system.gpu_mut();
        for (register, value) in [
            (REG_ATTRIBBUFFERS_LOC, VERTICES >> 3),
            (REG_ATTRIBBUFFERS_FORMAT_LOW, 0x1),
            (REG_ATTRIBBUFFERS_FORMAT_HIGH, 0),
            (REG_ATTRIBBUFFER0_OFFSET, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 1, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28)),
            (REG_VSH_INPUTBUFFER_CONFIG, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0),
            (REG_VSH_ENTRYPOINT, 0),
            (REG_NUMVERTICES, 3),
            (REG_COLORBUFFER_LOC, TILED_TARGET >> 3),
            (REG_COLORBUFFER_FORMAT, 2),
            (REG_DEPTHBUFFER_LOC, DEPTH_TARGET >> 3),
            (REG_DEPTHBUFFER_FORMAT, 2),
            (REG_DEPTHBUFFER_READ, 2),
            (REG_DEPTHBUFFER_WRITE, 2),
            (REG_FRAMEBUFFER_BLOCK32, 0),
            (
                REG_FRAMEBUFFER_DIM,
                (((HEIGHT as u32) - 1) << 12) | WIDTH as u32,
            ),
            (REG_VIEWPORT_WIDTH, 0x0046_9000), // Float24 half-width: 200
            (REG_VIEWPORT_HEIGHT, 0x0045_E000), // Float24 half-height: 120
            (REG_VIEWPORT_XY, 0),
            (REG_DEPTHMAP_TRANSFORM_ENABLE, 1), // Enable scale/offset transform
            (REG_DEPTHMAP_SCALE, 0x003E_0000),  // Float24 0.5
            (REG_DEPTHMAP_OFFSET, 0x003E_0000), // Float24 0.5
            (REG_DEPTHMAP_ENABLE, 1),           // Z buffering
            (REG_LOGIC_OP, 3),                  // Logic COPY for the fragment output
        ] {
            gpu.write_register(register, value).unwrap();
        }
        for index in 0..7u16 {
            gpu.write_register(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F)
                .unwrap();
        }
        configure_guest_clip_transform(gpu);
        gpu.write_register(REG_SH_OUTMAP_O0, 0x0302_0100).unwrap();
        gpu.write_register(REG_SH_OUTMAP_TOTAL, 1).unwrap();
        gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();

        system.set_pica_fragment_rendering(Some(PicaRenderSettings {
            clip_depth_range: ClipDepthRange::NegativeOneToOne,
            default_color: [200, 100, 50, 255],
        }));
        // Start the guest's D24 surface at the far plane. The GPU then reads,
        // tests and updates the same physical tiled depth buffer per draw.
        system
            .physical_memory_mut()
            .write(DEPTH_TARGET, &vec![0xFF; WIDTH * HEIGHT * 3])
            .unwrap();

        system
            .physical_memory_mut()
            .write(VERTICES, &[0, 0, 8, 0, 0, 8])
            .unwrap();
        system
            .physical_memory_mut()
            .write_u32(COMMAND_LIST, 1)
            .unwrap();
        system
            .physical_memory_mut()
            .write_u32(COMMAND_LIST + 4, 0x000F_022E)
            .unwrap();

        let mut queue_bytes = [0u8; GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 4;

        let command_entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[command_entry] = GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[command_entry + 4..command_entry + 8]
            .copy_from_slice(&COMMAND_LIST.to_le_bytes());
        queue_bytes[command_entry + 8..command_entry + 12].copy_from_slice(&8u32.to_le_bytes());

        // The guest-visible MemoryFill overwrites the physical D24 plane
        // between two command lists. The next list must reload that backing.
        let fill_entry = command_entry + GSP_GX_COMMAND_ENTRY_SIZE;
        queue_bytes[fill_entry] = GSP_GX_COMMAND_MEMORY_FILL;
        let depth_guest_address = GUEST_VRAM_BASE + (DEPTH_TARGET - VRAM_BASE);
        let depth_guest_end = depth_guest_address + DEPTH_BYTES;
        queue_bytes[fill_entry + 4..fill_entry + 8]
            .copy_from_slice(&depth_guest_address.to_le_bytes());
        // D24 little-endian 0xBFFFFF (~0.75): FF FF BF repeated per pixel.
        queue_bytes[fill_entry + 8..fill_entry + 12].copy_from_slice(&0x00BF_FFFFu32.to_le_bytes());
        queue_bytes[fill_entry + 12..fill_entry + 16]
            .copy_from_slice(&depth_guest_end.to_le_bytes());
        queue_bytes[fill_entry + 28..fill_entry + 32]
            .copy_from_slice(&(1u32 | (1 << 8)).to_le_bytes());

        let repeated_draw_entry = command_entry + 2 * GSP_GX_COMMAND_ENTRY_SIZE;
        queue_bytes[repeated_draw_entry] = GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[repeated_draw_entry + 4..repeated_draw_entry + 8]
            .copy_from_slice(&COMMAND_LIST.to_le_bytes());
        queue_bytes[repeated_draw_entry + 8..repeated_draw_entry + 12]
            .copy_from_slice(&8u32.to_le_bytes());

        let transfer_entry = command_entry + 3 * GSP_GX_COMMAND_ENTRY_SIZE;
        queue_bytes[transfer_entry] = GSP_GX_COMMAND_DISPLAY_TRANSFER;
        queue_bytes[transfer_entry + 4..transfer_entry + 8]
            .copy_from_slice(&TILED_TARGET.to_le_bytes());
        queue_bytes[transfer_entry + 8..transfer_entry + 12]
            .copy_from_slice(&LINEAR_FRAMEBUFFER.to_le_bytes());
        let dimensions = ((HEIGHT as u32) << 16) | WIDTH as u32;
        queue_bytes[transfer_entry + 12..transfer_entry + 16]
            .copy_from_slice(&dimensions.to_le_bytes());
        queue_bytes[transfer_entry + 16..transfer_entry + 20]
            .copy_from_slice(&dimensions.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(report.commands_consumed, 4);
        assert_eq!(report.command_lists_submitted, 2);
        assert_eq!(report.display_transfers_completed, 1);
        let render = system.last_pica_render_report().unwrap();
        assert_eq!(render.triangles_submitted, 1);
        assert!(render.pixels_written > 0);
        assert_eq!(render.depth_rejected_pixels, 0);
        let depth_config =
            PicaDepthBufferConfig::from_pica(system.gpu_mut(), WIDTH as u32, HEIGHT as u32)
                .unwrap()
                .unwrap();
        let depth_values = depth_config
            .read_depth_values(system.physical_memory(), 1.0)
            .unwrap();
        assert!((depth_values[180 * WIDTH + 40] - 0.5).abs() < 1.0e-3);

        let lcd = system.lcd_controller_mut();
        for (register, value) in [
            (PDC_FRAMEBUFFER_A_FIRST, LINEAR_FRAMEBUFFER),
            (PDC_FRAMEBUFFER_A_SECOND, LINEAR_FRAMEBUFFER),
            (PDC_FRAMEBUFFER_B_FIRST, LINEAR_FRAMEBUFFER),
            (PDC_FRAMEBUFFER_B_SECOND, LINEAR_FRAMEBUFFER),
            (PDC_FRAMEBUFFER_FORMAT, 0),
            (PDC_FRAMEBUFFER_STRIDE, (TOP_SCREEN_WIDTH * 4) as u32),
            (PDC_CONTROL, 0x1_0001),
        ] {
            lcd.write_register(LcdPanel::Top, register, value).unwrap();
        }

        let frame = system.run_frame_with_budget(0).unwrap();
        assert_eq!(frame.lcd_screens_scanned_out, 2);
        let sample = (180 * WIDTH + 40) * 4;
        assert_eq!(
            &system.display().top_left().pixels()[sample..sample + 4],
            &[200, 100, 50, 255]
        );
        assert_eq!(
            &system.display().top_right().pixels()[sample..sample + 4],
            &[200, 100, 50, 255]
        );
    }

    #[test]
    fn arm11_cpu_gsp_render_transfer_and_lcd_scanout_share_published_fcram() {
        use crate::gpu::{
            ClipDepthRange, GSP_GX_COMMAND_DISPLAY_TRANSFER, GSP_GX_COMMAND_FLUSH_CACHE_REGIONS,
            GSP_GX_COMMAND_PROCESS_COMMAND_LIST, PicaRenderSettings, REG_ATTRIBBUFFER0_OFFSET,
            REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW, REG_ATTRIBBUFFERS_LOC,
            REG_COLORBUFFER_FORMAT, REG_COLORBUFFER_LOC, REG_DEPTHMAP_ENABLE, REG_DEPTHMAP_OFFSET,
            REG_DEPTHMAP_SCALE, REG_DEPTHMAP_TRANSFORM_ENABLE, REG_FRAMEBUFFER_BLOCK32,
            REG_FRAMEBUFFER_DIM, REG_NUMVERTICES, REG_SH_OUTMAP_O0, REG_SH_OUTMAP_TOTAL,
            REG_VIEWPORT_HEIGHT, REG_VIEWPORT_WIDTH, REG_VIEWPORT_XY,
            REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, REG_VSH_ATTRIBUTES_PERMUTATION_LOW,
            REG_VSH_ENTRYPOINT, REG_VSH_INPUTBUFFER_CONFIG, REG_VSH_OUTMAP_MASK,
        };
        use crate::video::{
            LcdPanel, PDC_CONTROL, PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_A_SECOND,
            PDC_FRAMEBUFFER_B_FIRST, PDC_FRAMEBUFFER_B_SECOND, PDC_FRAMEBUFFER_FORMAT,
            PDC_FRAMEBUFFER_STRIDE, TOP_SCREEN_WIDTH,
        };

        const WIDTH: usize = 400;
        const HEIGHT: usize = 240;
        const FRAME_BYTES: u32 = (WIDTH * HEIGHT * 4) as u32;
        const FRAME_ALLOCATION: u32 = (FRAME_BYTES + 0xFFF) & !0xFFF;

        // The ARM11 writes vertex data, the PICA command list and all three
        // GX queue entries. Two DMB/DSB pairs order the stores; device-facing
        // cache maintenance remains an explicit GSP command.
        let guest_program = [
            0xE584_5000, // STR r5, [r4] (vertex word 0)
            0xE584_6004, // STR r6, [r4, #4] (vertex word 1)
            0xE580_1000, // STR r1, [r0] (PICA command data)
            0xE580_2004, // STR r2, [r0, #4] (PICA command header)
            0xEE07_0FBA, // DMB
            0xEE07_0F9A, // DSB
            0xE587_8000, // STR r8, [r7] (GX queue header: three commands)
            0xE587_9020, // STR r9, [r7, #0x20] (FlushCacheRegions)
            0xE587_4024, // STR r4, [r7, #0x24] (vertex address)
            0xE587_E028, // STR r14, [r7, #0x28] (vertex size)
            0xE587_A040, // STR r10, [r7, #0x40] (ProcessCommandList)
            0xE587_0044, // STR r0, [r7, #0x44] (command-list address)
            0xE587_E048, // STR r14, [r7, #0x48] (command-list size)
            0xE587_105C, // STR r1, [r7, #0x5c] (flush command-list cache)
            0xE587_3060, // STR r3, [r7, #0x60] (DisplayTransfer)
            0xE587_B064, // STR r11, [r7, #0x64] (PICA target address)
            0xE587_C068, // STR r12, [r7, #0x68] (linear framebuffer address)
            0xE587_D06C, // STR r13, [r7, #0x6c] (input dimensions)
            0xE587_D070, // STR r13, [r7, #0x70] (output dimensions)
            0xEE07_0FBA, // DMB
            0xEE07_0F9A, // DSB
            0xE584_5000, // STR r5, [r4] (guest TLS TriggerCmdReqQueue header)
            0xE1A0_000C, // MOV r0, r12 (guest GSP service handle)
            0xEF00_0032, // SVC SendSyncRequest
        ];
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture(&guest_program)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (command_list_address, command_list_physical) =
            map_test_linear_fcram(&mut system, 0x1000);
        let (vertex_address, vertex_physical) = map_test_linear_fcram(&mut system, 0x1000);
        let (tiled_target_address, tiled_target_physical) =
            map_test_linear_fcram(&mut system, FRAME_ALLOCATION);
        let (linear_framebuffer_address, linear_framebuffer_physical) =
            map_test_linear_fcram(&mut system, FRAME_ALLOCATION);
        let (event_handle, shared_memory_handle, gsp_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let shared_memory_handle = session.create_memory_block(0x1000, 3, 3).unwrap();
            session
                .map_memory_block(shared_memory_handle, GSP_SHARED_MEMORY_BASE, 3, 0x1000_0000)
                .unwrap();
            session
                .write_memory_bytes(
                    GSP_SHARED_MEMORY_BASE,
                    &GspInterruptRelayQueue::new().encode(),
                )
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            let gsp_handle = session.create_gsp_gpu_session().unwrap();
            (event_handle, shared_memory_handle, gsp_handle)
        };
        system
            .register_gsp_client(0, GSP_SHARED_MEMORY_BASE, event_handle)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .set_gsp_session_registration(
                gsp_handle,
                Some(0),
                Some(shared_memory_handle),
                Some(event_handle),
                0,
            )
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());
        let queue_address =
            GSP_SHARED_MEMORY_BASE + GspGxCommandQueue::client_queue_offset(0).unwrap();
        let dimensions = ((HEIGHT as u32) << 16) | WIDTH as u32;

        {
            let session = system.ncsd_session_mut().unwrap();
            assert!(session.set_current_register(0, command_list_address));
            assert!(session.set_current_register(1, 1));
            assert!(session.set_current_register(2, 0x000F_022E));
            assert!(session.set_current_register(3, GSP_GX_COMMAND_DISPLAY_TRANSFER as u32));
            assert!(session.set_current_register(4, vertex_address));
            assert!(session.set_current_register(5, 0x0008_0000));
            assert!(session.set_current_register(6, 0x0000_0800));
            assert!(session.set_current_register(7, queue_address));
            assert!(session.set_current_register(8, 0x0000_0300));
            assert!(session.set_current_register(9, GSP_GX_COMMAND_FLUSH_CACHE_REGIONS as u32));
            assert!(session.set_current_register(10, GSP_GX_COMMAND_PROCESS_COMMAND_LIST as u32));
            assert!(session.set_current_register(11, tiled_target_address));
            assert!(session.set_current_register(12, linear_framebuffer_address));
            assert!(session.set_current_register(13, dimensions));
            assert!(session.set_current_register(14, 8));

            // Leave the trailing guest TLS write, MOV r0,r12 and
            // SendSyncRequest for after the PICA setup below.
            for _ in 0..guest_program.len() - 3 {
                assert_eq!(session.step().unwrap(), crate::cpu::StepEvent::Executed);
            }
            assert_eq!(session.pending_write_buffer_entries(), 0);
            assert!(session.address_space().data_cache_line_count() >= 2);
        }

        // Barriers alone must not publish dirty write-back lines to FCRAM.
        let mut unpublished_vertices = [0xFF; 8];
        system
            .physical_memory()
            .read(vertex_physical, &mut unpublished_vertices)
            .unwrap();
        assert_eq!(unpublished_vertices, [0; 8]);
        let mut unpublished_command_list = [0xFF; 8];
        system
            .physical_memory()
            .read(command_list_physical, &mut unpublished_command_list)
            .unwrap();
        assert_eq!(unpublished_command_list, [0; 8]);

        // Configure the already-modelled PICA state. Vertex and command-list
        // contents themselves must arrive exclusively through the guest CPU.
        let gpu = system.gpu_mut();
        for (register, value) in [
            (REG_ATTRIBBUFFERS_LOC, vertex_physical >> 3),
            (REG_ATTRIBBUFFERS_FORMAT_LOW, 0x1),
            (REG_ATTRIBBUFFERS_FORMAT_HIGH, 0),
            (REG_ATTRIBBUFFER0_OFFSET, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 1, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28)),
            (REG_VSH_INPUTBUFFER_CONFIG, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0),
            (REG_VSH_ENTRYPOINT, 0),
            (REG_NUMVERTICES, 3),
            (REG_COLORBUFFER_LOC, tiled_target_physical >> 3),
            (REG_COLORBUFFER_FORMAT, 2),
            (REG_FRAMEBUFFER_BLOCK32, 0),
            (
                REG_FRAMEBUFFER_DIM,
                (((HEIGHT as u32) - 1) << 12) | WIDTH as u32,
            ),
            (REG_VIEWPORT_WIDTH, 0x0046_9000), // Float24 half-width: 200
            (REG_VIEWPORT_HEIGHT, 0x0045_E000), // Float24 half-height: 120
            (REG_VIEWPORT_XY, 0),
            (REG_DEPTHMAP_TRANSFORM_ENABLE, 1), // Enable scale/offset transform
            (REG_DEPTHMAP_SCALE, 0x003E_0000),  // Float24 0.5
            (REG_DEPTHMAP_OFFSET, 0x003E_0000), // Float24 0.5
            (REG_DEPTHMAP_ENABLE, 1),           // Z buffering
        ] {
            gpu.write_register(register, value).unwrap();
        }
        for index in 0..7u16 {
            gpu.write_register(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F)
                .unwrap();
        }
        configure_guest_clip_transform(gpu);
        gpu.write_register(REG_SH_OUTMAP_O0, 0x0302_0100).unwrap();
        gpu.write_register(REG_SH_OUTMAP_TOTAL, 1).unwrap();
        gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();

        system.set_pica_rendering(Some(PicaRenderSettings {
            clip_depth_range: ClipDepthRange::NegativeOneToOne,
            default_color: [200, 100, 50, 255],
        }));

        // The command ring is not constructed by the test host: its header
        // and all command words were written by guest ARM11 STR instructions.
        // Triggering the registered GSP client now performs cache maintenance,
        // PICA submission, DisplayTransfer and the PPF completion notification.
        for (offset, expected) in [
            (0, 0x0000_0300),
            (0x20, GSP_GX_COMMAND_FLUSH_CACHE_REGIONS as u32),
            (0x24, vertex_address),
            (0x28, 8),
            (0x40, GSP_GX_COMMAND_PROCESS_COMMAND_LIST as u32),
            (0x44, command_list_address),
            (0x60, GSP_GX_COMMAND_DISPLAY_TRANSFER as u32),
        ] {
            assert_eq!(
                system
                    .ncsd_session_mut()
                    .unwrap()
                    .read_memory_u32(queue_address + offset as u32)
                    .unwrap(),
                expected
            );
        }
        // Supply only the guest's TLS pointer, command word and GSP handle;
        // the ARM11 instructions write the IPC request and execute the SVC.
        {
            let session = system.ncsd_session_mut().unwrap();
            let tls = session.current_tls_address().unwrap();
            assert!(session.set_current_register(4, tls + ARM11_TLS_IPC_BUFFER_OFFSET));
            assert!(session.set_current_register(5, 0x000C_0000));
            assert!(session.set_current_register(12, gsp_handle));
        }
        let trigger = system.run_instructions(3).unwrap();
        assert_eq!(trigger.instructions_executed, 3);
        let trigger_buffer = system
            .ncsd_session()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + ARM11_TLS_IPC_BUFFER_OFFSET;
        assert_eq!(
            read_tls_ipc_response(&mut system, trigger_buffer, 2),
            vec![0x000C_0040, 0]
        );
        let mut completed_queue_header = [0u8; GSP_GX_COMMAND_QUEUE_HEADER_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(queue_address, &mut completed_queue_header)
            .unwrap();
        assert_eq!(completed_queue_header[0], 3);
        assert_eq!(completed_queue_header[1], 0);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );
        let mut relay_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(GSP_SHARED_MEMORY_BASE, &mut relay_bytes)
            .unwrap();
        let relay_queue = GspInterruptRelayQueue::parse(&relay_bytes).unwrap();
        assert_eq!(
            relay_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf]
        );

        let mut published_vertices = [0u8; 8];
        system
            .physical_memory()
            .read(vertex_physical, &mut published_vertices)
            .unwrap();
        assert_eq!(published_vertices, [0, 0, 8, 0, 0, 8, 0, 0]);
        let mut published_command_list = [0u8; 8];
        system
            .physical_memory()
            .read(command_list_physical, &mut published_command_list)
            .unwrap();
        assert_eq!(published_command_list, [1, 0, 0, 0, 0x2E, 0x02, 0x0F, 0]);

        let render = system.last_pica_render_report().unwrap();
        assert_eq!(render.triangles_submitted, 1);
        assert!(render.pixels_written > 0);

        let lcd = system.lcd_controller_mut();
        for (register, value) in [
            (PDC_FRAMEBUFFER_A_FIRST, linear_framebuffer_physical),
            (PDC_FRAMEBUFFER_A_SECOND, linear_framebuffer_physical),
            (PDC_FRAMEBUFFER_B_FIRST, linear_framebuffer_physical),
            (PDC_FRAMEBUFFER_B_SECOND, linear_framebuffer_physical),
            (PDC_FRAMEBUFFER_FORMAT, 0),
            (PDC_FRAMEBUFFER_STRIDE, (TOP_SCREEN_WIDTH * 4) as u32),
            (PDC_CONTROL, 0x1_0001),
        ] {
            lcd.write_register(LcdPanel::Top, register, value).unwrap();
        }

        let frame = system.run_frame_with_budget(0).unwrap();
        assert_eq!(frame.lcd_screens_scanned_out, 2);
        let sample = (180 * WIDTH + 40) * 4;
        assert_eq!(
            &system.display().top_left().pixels()[sample..sample + 4],
            &[200, 100, 50, 255]
        );
        assert_eq!(
            &system.display().top_right().pixels()[sample..sample + 4],
            &[200, 100, 50, 255]
        );
        let mut linear_pixel = [0u8; 4];
        system
            .physical_memory()
            .read(
                linear_framebuffer_physical + sample as u32,
                &mut linear_pixel,
            )
            .unwrap();
        // PICA's RGBA8 render-target storage is A, B, G, R; LCD scanout
        // converts that native byte order back to the displayed RGBA order.
        assert_eq!(linear_pixel, [255, 50, 100, 200]);
    }

    /// ARM branch encodings for the hand-assembled guest images below.
    const fn guest_branch(condition: u32, from: i32, to: i32) -> u32 {
        (condition << 28) | 0x0A00_0000 | (((to - from - 2) as u32) & 0x00FF_FFFF)
    }

    const fn guest_call(from: i32, to: i32) -> u32 {
        0xEB00_0000 | (((to - from - 2) as u32) & 0x00FF_FFFF)
    }

    #[test]
    fn arm11_guest_runs_the_srv_gsp_pica_lcd_chain_in_one_continuous_run() {
        // libctru maps the GSP shared block at 0x10002000 in the guest; the HLE keeps
        // its own alias outside the guest-mappable window.
        const GUEST_SHARED_MEMORY_BASE: u32 = 0x1000_2000;
        use crate::gpu::{
            ClipDepthRange, GSP_GX_COMMAND_DISPLAY_TRANSFER, GSP_GX_COMMAND_FLUSH_CACHE_REGIONS,
            GSP_GX_COMMAND_PROCESS_COMMAND_LIST, PicaDepthBufferConfig, PicaRenderSettings,
            REG_ATTRIBBUFFER0_OFFSET, REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW,
            REG_ATTRIBBUFFERS_LOC, REG_COLORBUFFER_FORMAT, REG_COLORBUFFER_LOC,
            REG_DEPTHBUFFER_FORMAT, REG_DEPTHBUFFER_LOC, REG_DEPTHBUFFER_READ,
            REG_DEPTHBUFFER_WRITE, REG_DEPTHMAP_ENABLE, REG_DEPTHMAP_OFFSET, REG_DEPTHMAP_SCALE,
            REG_DEPTHMAP_TRANSFORM_ENABLE, REG_DRAWARRAYS, REG_FRAMEBUFFER_BLOCK32,
            REG_FRAMEBUFFER_DIM, REG_LOGIC_OP, REG_NUMVERTICES, REG_SH_OUTMAP_O0,
            REG_SH_OUTMAP_TOTAL, REG_STENCIL_OP, REG_STENCIL_TEST, REG_TEXUNIT_CONFIG,
            REG_VIEWPORT_HEIGHT, REG_VIEWPORT_WIDTH, REG_VIEWPORT_XY,
            REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, REG_VSH_ATTRIBUTES_PERMUTATION_LOW,
            REG_VSH_ENTRYPOINT, REG_VSH_INPUTBUFFER_CONFIG, REG_VSH_OUTMAP_MASK,
            TEXENV_STAGE_SOURCE_REGISTERS,
        };
        use crate::video::{
            PDC_FRAMEBUFFER_A_FIRST, PDC_FRAMEBUFFER_B_FIRST, PDC_FRAMEBUFFER_SELECT,
            PDC_FRAMEBUFFER_STRIDE, TOP_SCREEN_WIDTH,
        };

        const WIDTH: usize = 400;
        const HEIGHT: usize = 240;
        const TEXTURE_ADDRESS: u32 = VRAM_BASE + 0x10_0000;
        const DEPTH_BUFFER_ADDRESS: u32 = VRAM_BASE + 0x18_0000;
        const DEPTH_BUFFER_BYTES: usize = WIDTH * HEIGHT * 4;
        const FRAME_ALLOCATION: u32 = ((WIDTH * HEIGHT * 4) as u32 + 0xFFF) & !0xFFF;
        const MEMOP_ALLOC_LINEAR: u32 = 0x0001_0003;
        const PERMISSION_READ_WRITE: u32 = 3;
        // Linear buffers are allocated by the guest with ControlMemory at
        // fixed hints in the new linear window; the physical address is the
        // window offset from FCRAM_BASE, so no host mapping or probe is needed.
        let command_list_address = crate::gpu::NEW_LINEAR_BASE;
        let vertex_address = command_list_address + 0x1000;
        let tiled_target_address = vertex_address + 0x1000;
        let linear_framebuffer_address = tiled_target_address + FRAME_ALLOCATION;
        let to_physical = |address: u32| FCRAM_BASE + (address - crate::gpu::NEW_LINEAR_BASE);
        let vertex_physical = to_physical(vertex_address);
        let tiled_target_physical = to_physical(tiled_target_address);
        let linear_framebuffer_physical = to_physical(linear_framebuffer_address);
        let allocations = [
            (command_list_address, 0x1000u32),
            (vertex_address, 0x1000),
            (tiled_target_address, FRAME_ALLOCATION),
            (linear_framebuffer_address, FRAME_ALLOCATION),
        ];

        // One continuous ARM11 program: it allocates linear FCRAM with
        // ControlMemory, creates its event, connects to `srv:`, obtains
        // `gsp::Gpu`, registers the relay queue, maps the returned Shared
        // Memory, acquires the rendering right, loads its data image (command
        // list, vertices, GX ring, framebuffer metadata, IPC header) with an
        // LDR/STR table loader, publishes with DMB/DSB, triggers the GX queue
        // and waits on the completion event. The host only loads the image and
        // calls run_instructions.
        // Registers: r5 TLS, r8 event, r9 srv:, r10 gsp::Gpu, r11 shared memory.
        let mut code: Vec<u32> = Vec::new();
        let mut loader_calls: Vec<usize> = Vec::new();
        let mut call_loader = |code: &mut Vec<u32>| {
            loader_calls.push(code.len());
            code.push(0); // patched with BL once the loader address is known
        };
        code.push(0xEE1D_5F70); // MRC p15,0,r5,c13,c0,3 (TLS base)
        let table_pointer_slot = code.len();
        code.push(0); // ADD r12, pc, #offset (patched)
        call_loader(&mut code); // section 0: constants for the code below
        code.extend([
            0xE285_6060, // ADD r6, r5, #0x60 (allocation table)
            0xE3A0_7004, // MOV r7, #4
        ]);
        let allocation_loop = code.len() as i32;
        code.extend([
            0xE595_0054, // LDR r0, [r5, #0x54] (ALLOC | LINEAR)
            0xE496_1004, // LDR r1, [r6], #4 (address hint)
            0xE3A0_2000, // MOV r2, #0
            0xE496_3004, // LDR r3, [r6], #4 (size)
            0xE595_4058, // LDR r4, [r5, #0x58] (read/write)
            0xEF00_0001, // SVC ControlMemory
            0xE257_7001, // SUBS r7, r7, #1
        ]);
        let branch_at = code.len() as i32;
        code.push(guest_branch(0x1, branch_at, allocation_loop)); // BNE
        code.extend([
            0xE285_0040, // ADD r0, r5, #0x40 (CreateEvent output)
            0xE3A0_1000, // MOV r1, #0 (one-shot)
            0xEF00_0017, // SVC CreateEvent
            0xE595_8040, // LDR r8, [r5, #0x40]
            0xE285_0044, // ADD r0, r5, #0x44 (ConnectToPort output)
            0xE285_1020, // ADD r1, r5, #0x20 ("srv:")
            0xEF00_002D, // SVC ConnectToPort
            0xE595_9044, // LDR r9, [r5, #0x44]
        ]);
        call_loader(&mut code); // srv:RegisterClient
        code.extend([0xE1A0_0009, 0xEF00_0032]); // MOV r0,r9; SendSyncRequest
        call_loader(&mut code); // srv:GetServiceHandle
        code.extend([
            0xE1A0_0009, // MOV r0, r9
            0xEF00_0032, // SVC SendSyncRequest
            0xE595_A08C, // LDR r10, [r5, #0x8C] (GSP handle from reply)
        ]);
        call_loader(&mut code); // RegisterInterruptRelayQueue
        code.extend([
            0xE585_808C, // STR r8, [r5, #0x8C] (event handle parameter)
            0xE1A0_000A, // MOV r0, r10
            0xEF00_0032, // SVC SendSyncRequest
            0xE595_B090, // LDR r11, [r5, #0x90] (Shared Memory handle)
            0xE1A0_000B, // MOV r0, r11
            0xE595_1048, // LDR r1, [r5, #0x48] (base)
            0xE595_204C, // LDR r2, [r5, #0x4C] (permissions)
            0xE595_3050, // LDR r3, [r5, #0x50] (peer permissions)
            0xEF00_001F, // SVC MapMemoryBlock
        ]);
        call_loader(&mut code); // TryAcquireRight
        code.extend([0xE1A0_000A, 0xEF00_0032]); // MOV r0,r10; SendSyncRequest
        call_loader(&mut code); // data image + TriggerCmdReqQueue header
        code.extend([
            0xEE07_0FBA, // DMB
            0xEE07_0F9A, // DSB
            0xE1A0_000A, // MOV r0, r10
            0xEF00_0032, // SVC SendSyncRequest (TriggerCmdReqQueue)
            0xE1A0_0008, // MOV r0, r8
            0xE3E0_2000, // MVN r2, #0
            0xE3E0_3000, // MVN r3, #0
            0xEF00_0024, // SVC WaitSynchronization1
            0xE3A0_605A, // MOV r6, #0x5A
            0xEAFF_FFFE, // B .
        ]);
        // loader: copy (destination, count, words...) records until count 0.
        let loader = code.len() as i32;
        code.extend([
            0xE49C_2004, // LDR r2, [r12], #4
            0xE49C_3004, // LDR r3, [r12], #4
            0xE353_0000, // CMP r3, #0
            0x012F_FF1E, // BXEQ lr
            0xE49C_7004, // LDR r7, [r12], #4
            0xE482_7004, // STR r7, [r2], #4
            0xE253_3001, // SUBS r3, r3, #1
        ]);
        let copy_branch = code.len() as i32;
        code.push(guest_branch(0x1, copy_branch, loader + 4)); // BNE copy
        let next_branch = code.len() as i32;
        code.push(guest_branch(0xE, next_branch, loader)); // B next record
        let table_index = code.len() as i32;
        for position in loader_calls {
            code[position] = guest_call(position as i32, loader);
        }
        let table_offset = ((table_index - table_pointer_slot as i32) * 4 - 8) as u32;
        let encoded_offset = (0..16u32)
            .find_map(|rotation| {
                let imm8 = table_offset.rotate_left(rotation * 2);
                (imm8 <= 0xFF).then_some((rotation << 8) | imm8)
            })
            .expect("table offset must be an ARM immediate");
        code[table_pointer_slot] = 0xE28F_C000 | encoded_offset;
        let guest_code = code;

        // The TLS slot is only known after a process is loaded.
        let mut probe = System::new();
        probe
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture(&guest_code)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let tls_base = probe.ncsd_session().unwrap().current_tls_address().unwrap();
        let tls_request = tls_base + ARM11_TLS_IPC_BUFFER_OFFSET;
        drop(probe);

        let mut table: Vec<u32> = Vec::new();
        let record = |table: &mut Vec<u32>, destination: u32, words: &[u32]| {
            table.push(destination);
            table.push(words.len() as u32);
            table.extend_from_slice(words);
        };
        let end_section = |table: &mut Vec<u32>| table.extend_from_slice(&[0, 0]);

        // Section 0: the "srv:" name and MapMemoryBlock arguments.
        record(&mut table, tls_base + 0x20, &[0x3A76_7273]);
        record(
            &mut table,
            tls_base + 0x48,
            &[GUEST_SHARED_MEMORY_BASE, 3, 0x1000_0000],
        );
        record(
            &mut table,
            tls_base + 0x54,
            &[MEMOP_ALLOC_LINEAR, PERMISSION_READ_WRITE],
        );
        let allocation_words: Vec<u32> = allocations
            .iter()
            .flat_map(|(address, size)| [*address, *size])
            .collect();
        record(&mut table, tls_base + 0x60, &allocation_words);
        end_section(&mut table);
        // Sections 1-4: the IPC requests for srv: and gsp::Gpu.
        record(&mut table, tls_request, &[0x0001_0002, 0x20, 0]);
        end_section(&mut table);
        record(
            &mut table,
            tls_request,
            &[0x0005_0100, 0x3A70_7367, 0x7570_473A, 8, 0],
        );
        end_section(&mut table);
        record(&mut table, tls_request, &[0x0013_0042, 0, 0]);
        end_section(&mut table);
        record(&mut table, tls_request, &[0x0015_0002, 0, 0]);
        end_section(&mut table);

        // Section 5: command list, vertices, GX ring, framebuffer metadata.
        let write = |register: u16, value: u32| [value, 0x000F_0000 | u32::from(register)];
        let mut command_list: Vec<u32> = Vec::new();
        for (register, value) in [
            (REG_ATTRIBBUFFERS_LOC, vertex_physical >> 3),
            (REG_ATTRIBBUFFERS_FORMAT_LOW, 0x1),
            (REG_ATTRIBBUFFERS_FORMAT_HIGH, 0),
            (REG_ATTRIBBUFFER0_OFFSET, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 1, 0),
            (REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28)),
            (REG_VSH_INPUTBUFFER_CONFIG, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0),
            (REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0),
            (REG_VSH_ENTRYPOINT, 0),
            (REG_NUMVERTICES, 3),
            (REG_COLORBUFFER_LOC, tiled_target_physical >> 3),
            (REG_COLORBUFFER_FORMAT, 2),
            (REG_DEPTHBUFFER_LOC, DEPTH_BUFFER_ADDRESS >> 3),
            (REG_DEPTHBUFFER_FORMAT, 3),
            (REG_DEPTHBUFFER_READ, 3),
            (REG_DEPTHBUFFER_WRITE, 3),
            (
                REG_STENCIL_TEST,
                1 | (1 << 4) | (0xFF << 8) | (9 << 16) | (0xFF << 24),
            ),
            (REG_STENCIL_OP, 2 << 8), // depth-pass: replace stencil with reference
            (REG_FRAMEBUFFER_BLOCK32, 0),
            (
                REG_FRAMEBUFFER_DIM,
                (((HEIGHT as u32) - 1) << 12) | WIDTH as u32,
            ),
            (REG_VIEWPORT_WIDTH, 0x0046_9000), // Float24 half-width: 200
            (REG_VIEWPORT_HEIGHT, 0x0045_E000), // Float24 half-height: 120
            (REG_VIEWPORT_XY, 0),
            (REG_DEPTHMAP_TRANSFORM_ENABLE, 1), // Enable scale/offset transform
            (REG_DEPTHMAP_SCALE, 0x003E_0000),  // Float24 0.5
            (REG_DEPTHMAP_OFFSET, 0x003E_0000), // Float24 0.5
            (REG_DEPTHMAP_ENABLE, 1),           // Z buffering
            (REG_LOGIC_OP, 3),                  // Guest selects logic COPY for fragment output
        ] {
            command_list.extend(write(register, value));
        }
        for (register, value) in guest_clip_transform_register_writes() {
            command_list.extend(write(register, value));
        }
        // The shared clip-transform helper enables depth-only writes; the
        // guest restores stencil writes explicitly for its D24S8 surface.
        command_list.extend(write(REG_DEPTHBUFFER_WRITE, 3));

        // The guest binds texture0 and configures the six TEV stages. The
        // source image is placed in VRAM in native PICA ABGR byte order.
        for (register, value) in [
            (REG_TEXUNIT_CONFIG, 1),
            (0x081, 0),
            (0x082, (8 << 16) | 8),
            (0x083, 0),
            (0x085, TEXTURE_ADDRESS >> 3),
            (0x08E, 0),
        ] {
            command_list.extend(write(register, value));
        }
        for (stage, base) in TEXENV_STAGE_SOURCE_REGISTERS.iter().copied().enumerate() {
            let source = if stage == 0 {
                3 | (3 << 16) // Texture0 for RGB and alpha
            } else {
                15 | (15 << 16) // Previous combiner result
            };
            for (offset, value) in [(0, source), (1, 0), (2, 0), (3, 0), (4, 0)] {
                command_list.extend(write(base + offset, value));
            }
        }

        for index in 1..7u16 {
            command_list.extend(write(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F));
        }
        command_list.extend(write(REG_SH_OUTMAP_O0, 0x0302_0100));
        command_list.extend(write(REG_SH_OUTMAP_TOTAL, 1));
        command_list.extend(write(REG_VSH_OUTMAP_MASK, 1));
        command_list.extend(write(REG_DRAWARRAYS, 1));
        let command_list_bytes = (command_list.len() * 4) as u32;
        record(&mut table, command_list_address, &command_list);
        record(&mut table, vertex_address, &[0x0008_0000, 0x0000_0800]);

        let queue_address =
            GUEST_SHARED_MEMORY_BASE + GspGxCommandQueue::client_queue_offset(0).unwrap();
        let dimensions = ((HEIGHT as u32) << 16) | WIDTH as u32;
        let mut ring = [0u32; 30];
        ring[0] = 0x0000_0300;
        ring[8] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS as u32;
        ring[9] = vertex_address;
        ring[10] = 8;
        ring[16] = GSP_GX_COMMAND_PROCESS_COMMAND_LIST as u32;
        ring[17] = command_list_address;
        ring[18] = command_list_bytes;
        ring[23] = 1;
        ring[24] = GSP_GX_COMMAND_DISPLAY_TRANSFER as u32;
        ring[25] = tiled_target_address;
        ring[26] = linear_framebuffer_address;
        ring[27] = dimensions;
        ring[28] = dimensions;
        record(&mut table, queue_address, &ring);

        // Top-screen framebuffer metadata: new-data header, then the first
        // entry {active, left, right, stride, format, status, 0}.
        record(
            &mut table,
            GUEST_SHARED_MEMORY_BASE + GSP_TOP_FRAMEBUFFER_INFO_OFFSET,
            &[
                0x0000_0100,
                0,
                linear_framebuffer_address,
                linear_framebuffer_address,
                (TOP_SCREEN_WIDTH * 4) as u32,
                0,
                0,
                0,
            ],
        );
        record(&mut table, tls_request, &[0x000C_0000]);
        end_section(&mut table);

        let mut image_words = guest_code.clone();
        image_words.extend_from_slice(&table);

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture_with_services(
                    &image_words,
                    &[b"gsp::Gpu"],
                )),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .current_tls_address()
                .unwrap(),
            tls_base
        );

        // The guest command list supplies viewport, depth map and fragment
        // output mode. The host only selects the PICA fragment backend.
        system.set_pica_fragment_rendering(Some(PicaRenderSettings {
            clip_depth_range: ClipDepthRange::NegativeOneToOne,
            default_color: [200, 100, 50, 255],
        }));
        let mut texture_data = vec![0u8; 8 * 8 * 4];
        // Texture t=0 samples the bottom stored row; (x=0, y=7) is Morton index 42.
        texture_data[42 * 4..43 * 4].copy_from_slice(&[255, 56, 34, 12]);
        system
            .physical_memory_mut()
            .write(TEXTURE_ADDRESS, &texture_data)
            .unwrap();
        // The separate VRAM D24S8 surface starts at maximum depth/stencil.
        system
            .physical_memory_mut()
            .write(DEPTH_BUFFER_ADDRESS, &vec![0xFF; DEPTH_BUFFER_BYTES])
            .unwrap();

        // Nothing the guest will create exists yet: no client, no right, and
        // every PICA register is at its reset value.
        assert_eq!(system.gsp_service_registry().registered_client_count(), 0);
        assert_eq!(system.gpu_mut().register(REG_NUMVERTICES), Some(0));
        assert_eq!(system.gpu_mut().register(REG_COLORBUFFER_LOC), Some(0));

        let run = system.run_instructions(6000).unwrap();
        assert!(run.instructions_executed > 400, "{run:?}");

        for (address, size) in allocations {
            assert!(
                system
                    .physical_memory()
                    .has_linear_fcram_allocation(to_physical(address), size),
                "guest ControlMemory did not allocate {address:#x}"
            );
        }
        let registers = system.ncsd_session().unwrap().current_registers().unwrap();
        assert_eq!(registers[6], 0x5A, "guest did not pass the event wait");
        assert_eq!(system.gsp_service_registry().registered_client_count(), 1);
        assert!(system.gsp_service_registry().owns_rendering_right(0));
        assert_eq!(
            read_tls_ipc_response(&mut system, tls_request, 2),
            vec![0x000C_0040, 0]
        );

        // The guest-authored command list programmed the PICA200.
        assert_eq!(system.gpu_mut().register(REG_NUMVERTICES), Some(3));
        assert_eq!(
            system.gpu_mut().register(REG_COLORBUFFER_LOC),
            Some(tiled_target_physical >> 3)
        );
        assert_eq!(
            system.gpu_mut().register(REG_VIEWPORT_WIDTH),
            Some(0x0046_9000)
        );
        assert_eq!(
            system.gpu_mut().register(REG_VIEWPORT_HEIGHT),
            Some(0x0045_E000)
        );
        assert_eq!(system.gpu_mut().register(REG_VIEWPORT_XY), Some(0));
        assert_eq!(
            system.gpu_mut().register(REG_DEPTHMAP_SCALE),
            Some(0x003E_0000)
        );
        assert_eq!(
            system.gpu_mut().register(REG_DEPTHMAP_OFFSET),
            Some(0x003E_0000)
        );
        assert_eq!(system.gpu_mut().register(REG_DEPTHMAP_ENABLE), Some(1));
        assert_eq!(
            system.gpu_mut().register(REG_DEPTHMAP_TRANSFORM_ENABLE),
            Some(1)
        );
        assert_eq!(system.gpu_mut().register(REG_TEXUNIT_CONFIG), Some(1));
        assert_eq!(
            system.gpu_mut().register(REG_DEPTHBUFFER_LOC),
            Some(DEPTH_BUFFER_ADDRESS >> 3)
        );
        assert_eq!(system.gpu_mut().register(REG_DEPTHBUFFER_FORMAT), Some(3));
        assert_eq!(system.gpu_mut().register(REG_DEPTHBUFFER_READ), Some(3));
        assert_eq!(system.gpu_mut().register(REG_DEPTHBUFFER_WRITE), Some(3));
        assert_eq!(
            system.gpu_mut().register(REG_STENCIL_TEST),
            Some(1 | (1 << 4) | (0xFF << 8) | (9 << 16) | (0xFF << 24))
        );
        assert_eq!(system.gpu_mut().register(REG_STENCIL_OP), Some(2 << 8));
        let depth_config =
            PicaDepthBufferConfig::from_pica(system.gpu_mut(), WIDTH as u32, HEIGHT as u32)
                .unwrap()
                .unwrap();
        let depth_values = depth_config
            .read_depth_values(system.physical_memory(), 1.0)
            .unwrap();
        assert!((depth_values[180 * WIDTH + 40] - 0.5).abs() < 1.0e-3);
        assert_eq!(
            depth_config.format,
            crate::gpu::PicaDepthBufferFormat::D24S8
        );
        let stencil_values = depth_config
            .read_stencil_values(system.physical_memory())
            .unwrap()
            .unwrap();
        assert_eq!(stencil_values[180 * WIDTH + 40], 9);
        assert_eq!(
            system.gpu_mut().register(TEXENV_STAGE_SOURCE_REGISTERS[0]),
            Some(3 | (3 << 16))
        );
        assert_eq!(
            system.gpu_mut().vertex_shader_uniform(0),
            Some([0.25, 0.0, 0.0, -1.0])
        );
        assert_eq!(
            system.gpu_mut().vertex_shader_uniform(1),
            Some([0.0, 0.25, 0.0, -1.0])
        );
        assert_eq!(
            system.gpu_mut().vertex_shader_uniform(2),
            Some([0.0, 0.0, 1.0, 0.0])
        );
        assert_eq!(
            system.gpu_mut().vertex_shader_uniform(3),
            Some([0.0, 0.0, 0.0, 1.0])
        );
        let render = system.last_pica_render_report().unwrap();
        assert_eq!(render.triangles_submitted, 1);
        assert_eq!(render.alpha_rejected_pixels, 0);
        assert_eq!(render.stencil_rejected_pixels, 0);
        assert!(render.pixels_written > 0);

        // The guest-published metadata reached the LCD controller.
        let lcd = system.lcd_controller_mut();
        assert_eq!(
            lcd.read_register(LcdPanel::Top, PDC_FRAMEBUFFER_A_FIRST)
                .unwrap(),
            linear_framebuffer_physical
        );
        assert_eq!(
            lcd.read_register(LcdPanel::Top, PDC_FRAMEBUFFER_B_FIRST)
                .unwrap(),
            linear_framebuffer_physical
        );
        assert_eq!(
            lcd.read_register(LcdPanel::Top, PDC_FRAMEBUFFER_STRIDE)
                .unwrap(),
            (TOP_SCREEN_WIDTH * 4) as u32
        );
        assert_eq!(
            lcd.read_register(LcdPanel::Top, PDC_FRAMEBUFFER_SELECT)
                .unwrap(),
            0
        );
        // The HLE GSP turned the top panel on when the guest published its
        // framebuffer; the bottom panel has none and stays off. The host
        // writes no LCD register at all.
        assert_eq!(
            system
                .lcd_controller_mut()
                .read_register(LcdPanel::Top, PDC_CONTROL)
                .unwrap(),
            PDC_CONTROL_ENABLED
        );
        assert_eq!(
            system
                .lcd_controller_mut()
                .read_register(LcdPanel::Bottom, PDC_CONTROL)
                .unwrap(),
            0
        );

        let frame = system.run_frame_with_budget(0).unwrap();
        assert_eq!(frame.lcd_screens_scanned_out, 2);
        let sample = (180 * WIDTH + 40) * 4;
        let tiled_config = system.gpu().render_target_config().unwrap();
        let tiled_pixels = tiled_config.read_rgba8(system.physical_memory()).unwrap();
        assert_eq!(
            &tiled_pixels[sample..sample + 4],
            &[12, 34, 56, 255],
            "PICA must publish the expected shaded color to its tiled target"
        );
        let mut native_pixel = [0u8; 4];
        system
            .physical_memory()
            .read(
                linear_framebuffer_physical + sample as u32,
                &mut native_pixel,
            )
            .unwrap();
        assert_eq!(
            native_pixel,
            [255, 56, 34, 12],
            "GSP DisplayTransfer must write the PICA pixel to linear FCRAM"
        );
        assert_eq!(
            &system.display().top_left().pixels()[sample..sample + 4],
            &[12, 34, 56, 255],
            "LCD scanout must decode the guest-published linear framebuffer"
        );
    }

    #[test]
    fn gsp_process_command_list_renders_a_draw_into_the_tiled_target_when_enabled() {
        let mut system = System::new();
        let fixture = render_fixture(&mut system);
        system
            .physical_memory_mut()
            .write(fixture.vertex_physical, &[0, 0, 8, 0, 0, 8])
            .unwrap();

        let report = run_draw_through_gsp(&mut system, &fixture);

        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(report.command_lists_submitted, 1);
        let render = system.last_pica_render_report().unwrap();
        assert_eq!(render.triangles_submitted, 1);
        assert!(render.pixels_written >= 28);
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [200, 100, 50, 255]
        );
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 6, 1),
            [0; 4]
        );
    }

    #[test]
    fn consecutive_gsp_command_lists_share_the_pica_depth_buffer() {
        let mut system = System::new();
        let fixture = render_fixture(&mut system);
        system
            .physical_memory_mut()
            .write(fixture.vertex_physical, &[0, 0, 8, 0, 0, 8])
            .unwrap();

        let first_queue = run_draw_through_gsp(&mut system, &fixture);
        assert!(first_queue.error.is_none(), "{:?}", first_queue.error);
        let first_render = system.last_pica_render_report().unwrap();
        assert_eq!(first_render.triangles_submitted, 1);
        assert!(first_render.pixels_written > 0);

        // A second identical draw at the same depth must be rejected. This
        // proves System retained the render session between independent GSP
        // ProcessCommandList submissions rather than resetting depth to 1.0.
        let second_queue = run_draw_through_gsp(&mut system, &fixture);
        assert!(second_queue.error.is_none(), "{:?}", second_queue.error);
        let second_render = system.last_pica_render_report().unwrap();
        assert_eq!(second_render.triangles_submitted, 1);
        assert_eq!(second_render.pixels_written, 0);
        assert!(second_render.depth_rejected_pixels > 0);
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [200, 100, 50, 255]
        );
    }

    /// Reads every word of the 256-byte tiled target through the CPU alias.
    fn cpu_target_words(system: &mut System, fixture: &RenderFixture) -> Vec<u32> {
        let session = system.ncsd_session_mut().unwrap();
        (0..64)
            .map(|word| {
                session
                    .read_memory_u32(fixture.target_address + word * 4)
                    .unwrap()
            })
            .collect()
    }

    fn physical_target_words(system: &System, fixture: &RenderFixture) -> Vec<u32> {
        (0..64)
            .map(|word| {
                system
                    .physical_memory()
                    .read_u32(fixture.target_physical + word * 4)
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn gpu_render_into_fcram_is_not_snooped_by_a_clean_cpu_line() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        let fixture = render_fixture(&mut system);
        system
            .physical_memory_mut()
            .write(fixture.vertex_physical, &[0, 0, 8, 0, 0, 8])
            .unwrap();
        // Prime clean CPU lines over the whole (zeroed) target.
        assert!(
            cpu_target_words(&mut system, &fixture)
                .iter()
                .all(|w| *w == 0)
        );

        let report = run_draw_through_gsp(&mut system, &fixture);
        assert!(report.error.is_none(), "{:?}", report.error);

        let physical = physical_target_words(&system, &fixture);
        assert!(
            physical.iter().any(|word| *word != 0),
            "the draw must have written pixels"
        );
        // The CPU keeps seeing its stale lines until it invalidates them.
        assert!(
            cpu_target_words(&mut system, &fixture)
                .iter()
                .all(|w| *w == 0)
        );
        system
            .ncsd_session_mut()
            .unwrap()
            .invalidate_process_data_cache(fixture.target_address, 256)
            .unwrap();
        assert_eq!(cpu_target_words(&mut system, &fixture), physical);
    }

    #[test]
    fn a_dirty_cpu_line_flushed_after_the_draw_overwrites_the_gpu_pixels() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        let fixture = render_fixture(&mut system);
        system
            .physical_memory_mut()
            .write(fixture.vertex_physical, &[0, 0, 8, 0, 0, 8])
            .unwrap();
        // The CPU clears the target; the zeros stay dirty in the D-cache.
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(fixture.target_address, &[0u8; 256])
            .unwrap();

        let report = run_draw_through_gsp(&mut system, &fixture);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [200, 100, 50, 255]
        );

        // Writing the stale dirty lines back destroys the GPU output...
        system
            .ncsd_session_mut()
            .unwrap()
            .store_process_data_cache(fixture.target_address, 256)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .drain_write_buffer()
            .unwrap();
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [0; 4]
        );
    }

    #[test]
    fn invalidating_a_dirty_cpu_line_before_the_draw_preserves_the_gpu_pixels() {
        let mut system = System::new();
        let fixture = render_fixture(&mut system);
        system
            .physical_memory_mut()
            .write(fixture.vertex_physical, &[0, 0, 8, 0, 0, 8])
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(fixture.target_address, &[0u8; 256])
            .unwrap();
        // ...while discarding them first keeps it.
        system
            .ncsd_session_mut()
            .unwrap()
            .invalidate_process_data_cache(fixture.target_address, 256)
            .unwrap();

        let report = run_draw_through_gsp(&mut system, &fixture);
        assert!(report.error.is_none(), "{:?}", report.error);
        system
            .ncsd_session_mut()
            .unwrap()
            .store_process_data_cache(fixture.target_address, 256)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .drain_write_buffer()
            .unwrap();
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [200, 100, 50, 255]
        );
    }

    #[test]
    fn unflushed_cpu_vertex_data_is_not_seen_by_the_gpu_but_flushed_data_is() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        let fixture = render_fixture(&mut system);
        // The CPU writes the vertices; they sit dirty in the D-cache.
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(fixture.vertex_address, &[0, 0, 8, 0, 0, 8])
            .unwrap();
        assert_eq!(
            system
                .physical_memory()
                .read_u32(fixture.vertex_physical)
                .unwrap(),
            0
        );

        // Without a flush the GPU reads zeros: a degenerate triangle.
        let report = run_draw_through_gsp(&mut system, &fixture);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [0; 4]
        );

        // After an explicit flush the same draw sees the CPU's data.
        system
            .ncsd_session_mut()
            .unwrap()
            .flush_process_data_cache(fixture.vertex_address, 8)
            .unwrap();
        system
            .ncsd_session_mut()
            .unwrap()
            .drain_write_buffer()
            .unwrap();
        let report = run_draw_through_gsp(&mut system, &fixture);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(
            rendered_pixel(&system, fixture.target_physical, 1, 6),
            [200, 100, 50, 255]
        );
    }

    #[test]
    fn command_lists_are_only_parsed_when_rendering_is_not_enabled() {
        let system = System::new();
        assert!(system.last_pica_render_report().is_none());
    }

    #[test]
    fn arm11_session_payload_assembles_versioned_sections_in_restore_order() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let payload = system.encode_arm11_session_sections().unwrap();
        let section_ids = payload
            .sections()
            .iter()
            .map(SaveStateSection::id)
            .collect::<Vec<_>>();

        assert_eq!(
            section_ids,
            vec![
                section_id::SYSTEM_METADATA,
                section_id::SHARED_BACKINGS,
                section_id::GPU_PHYSICAL_MEMORY,
                section_id::PROCESS_MEMORY,
                section_id::ARM11_CPU,
                section_id::KERNEL,
                section_id::ARM11_PROCESS_RUNTIME,
            ]
        );
        let metadata = payload.section(section_id::SYSTEM_METADATA).unwrap();
        assert_eq!(metadata.payload().get(..8), Some(b"ACSYSINF".as_slice()));
        assert!(payload.encode().unwrap().len() > 16);
    }

    #[test]
    fn arm11_session_payload_requires_an_active_process() {
        let system = System::new();
        assert!(matches!(
            system.encode_arm11_session_sections(),
            Err(SystemSaveStateError::ActiveProcessUnavailable)
        ));
    }

    #[test]
    fn gsp_gx_queue_consumes_process_command_list_without_rendering_rights() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let command_list_address = VRAM_BASE + 0x1000;
        system
            .physical_memory_mut()
            .write_u32(command_list_address, 0xDEAD_BEEF)
            .unwrap();
        system
            .physical_memory_mut()
            .write_u32(command_list_address + 4, 0x000F_0100)
            .unwrap();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = crate::gpu::GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&command_list_address.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&8u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, false);

        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.command_lists_submitted, 0);
        assert_eq!(report.pending_commands, 0);
        assert!(report.error.is_none());
        assert_eq!(system.gpu().register(0x100), Some(0));
        assert_eq!(&queue.encode_header()[0..2], &[1, 0]);
    }

    #[test]
    fn gsp_gx_queue_rejects_unmapped_process_command_list_address() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = crate::gpu::GSP_GX_COMMAND_PROCESS_COMMAND_LIST;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&0x1400_4000u32.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&8u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);

        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.command_lists_submitted, 0);
        assert_eq!(report.pending_commands, 0);
        assert_eq!(report.status, 0x81);
        assert_eq!(report.last_result, GSP_INVALID_ADDRESS_RESULT);
        assert!(matches!(
            report.error,
            Some(GspGxCommandQueueError::InvalidCommandListAddress { .. })
        ));
        assert_eq!(system.gpu().register(0x100), Some(0));
    }

    #[test]
    fn frame_processes_pica_command_buffer_channels_before_display_presentation() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let command_list = [0xDEAD_BEEF, 0x000F_0100, 0x1234_5678, 0x000F_0101];
        for (index, word) in command_list.iter().copied().enumerate() {
            system
                .physical_memory_mut()
                .write_u32(FCRAM_BASE + 0x2000 + (index as u32 * 4), word)
                .unwrap();
        }

        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_SIZE_0, 2)
            .unwrap();
        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_ADDRESS_0, (FCRAM_BASE + 0x2000) >> 3)
            .unwrap();
        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_JUMP_0, 1)
            .unwrap();

        let report = system.run_frame_with_budget(0).unwrap();

        assert_eq!(report.gpu_command_lists_submitted, 1);
        assert_eq!(report.gsp_interrupt_deliveries, 0);
        assert_eq!(system.gpu().register(0x100), Some(0xDEAD_BEEF));
        assert_eq!(system.gpu().register(0x101), Some(0x1234_5678));
        assert_eq!(system.gpu().register(REG_COMMAND_BUFFER_JUMP_0), Some(0));
        assert_eq!(system.display().frame_number(), 1);
    }

    #[test]
    fn invalid_pica_command_buffer_stays_pending_for_diagnostics() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_SIZE_0, 1)
            .unwrap();
        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_ADDRESS_0, (FCRAM_BASE + 0x2000) >> 3)
            .unwrap();
        system
            .gpu_mut()
            .write_register(REG_COMMAND_BUFFER_JUMP_0, 1)
            .unwrap();

        assert!(system.run_frame_with_budget(0).is_err());
        assert_eq!(system.gpu().register(REG_COMMAND_BUFFER_JUMP_0), Some(1));
        assert_eq!(system.display().frame_number(), 0);
    }

    #[test]
    fn frame_scans_out_physical_top_stereo_and_bottom_framebuffers() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let top_left = FCRAM_BASE + 0x8000;
        let top_right = FCRAM_BASE + 0x9000;
        let bottom = FCRAM_BASE + 0xA000;
        system
            .physical_memory_mut()
            .write(top_left, &[0x44, 0x33, 0x22, 0x11])
            .unwrap();
        system
            .physical_memory_mut()
            .write(top_right, &[0x88, 0x77, 0x66, 0x55])
            .unwrap();
        system
            .physical_memory_mut()
            .write(bottom, &[0xCC, 0xBB, 0xAA, 0x99])
            .unwrap();

        for (panel, address_a, address_b, stride) in [
            (
                LcdPanel::Top,
                top_left,
                top_right,
                (TOP_SCREEN_WIDTH * 4) as u32,
            ),
            (
                LcdPanel::Bottom,
                bottom,
                0,
                (BOTTOM_SCREEN_WIDTH * 4) as u32,
            ),
        ] {
            for (offset, value) in [
                (PDC_FRAMEBUFFER_A_FIRST, address_a),
                (PDC_FRAMEBUFFER_A_SECOND, address_a),
                (PDC_FRAMEBUFFER_B_FIRST, address_b),
                (PDC_FRAMEBUFFER_B_SECOND, address_b),
                (PDC_FRAMEBUFFER_FORMAT, LcdPixelFormat::Rgba8 as u32),
                (PDC_FRAMEBUFFER_STRIDE, stride),
                (PDC_CONTROL, 0x0001_0001),
            ] {
                system
                    .lcd_controller_mut()
                    .write_register(panel, offset, value)
                    .unwrap();
            }
        }

        let report = system.run_frame_with_budget(0).unwrap();
        assert_eq!(report.lcd_screens_scanned_out, 3);
        assert_eq!(
            &system.display().top_left().pixels()[..4],
            &[0x11, 0x22, 0x33, 0x44]
        );
        assert_eq!(
            &system.display().top_right().pixels()[..4],
            &[0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(
            &system.display().bottom().pixels()[..4],
            &[0x99, 0xAA, 0xBB, 0xCC]
        );
        assert_eq!(
            system
                .lcd_controller()
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_SELECT),
            Ok(0)
        );
    }

    #[test]
    fn frame_requires_a_prepared_arm11_process() {
        let mut system = System::new();
        system.image = Some(ImageFormat::Ncsd);
        assert!(matches!(
            system.run_frame_with_budget(0),
            Err(Error::Unimplemented(_))
        ));
        assert_eq!(system.display().frame_number(), 0);
    }

    #[test]
    fn frame_executes_cpu_advances_virtual_time_and_presents_dual_screens() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let report = system.run_frame_with_budget(2).unwrap();
        assert_eq!(report.frame_number, 1);
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(
            report.cpu_stop_reason,
            Arm11RunStopReason::InstructionBudgetExhausted
        );
        assert_eq!(report.elapsed_virtual_time_ns, NOMINAL_FRAME_DURATION_NS);
        assert_eq!(report.lcd_screens_scanned_out, 0);
        assert_eq!(system.display().frame_number(), 1);
        assert_eq!(system.display().top_left().pixels().len(), 400 * 240 * 4);
        assert_eq!(system.display().top_right().pixels().len(), 400 * 240 * 4);
        assert_eq!(system.display().bottom().pixels().len(), 320 * 240 * 4);
    }

    #[test]
    fn cheats_run_once_per_frame_and_are_isolated_by_validated_title_id() {
        const FIRST_TITLE: u64 = 0x0004_0000_1234_5600;
        const SECOND_TITLE: u64 = 0x0004_0000_1234_5601;
        let make_image = |title_id: u64| {
            let mut image = clear_ncsd_cartridge_fixture();
            image[0x4000 + 0x118..0x4000 + 0x120].copy_from_slice(&title_id.to_le_bytes());
            image
        };

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(make_image(FIRST_TITLE)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert_eq!(
            system.game_identity(),
            GameIdentity::from_title_id(FIRST_TITLE)
        );

        assert_eq!(
            system
                .set_cheats_for_current_game("[*Writable data]\n00102000 DEADBEEF\n")
                .unwrap(),
            1
        );
        assert_eq!(system.cheats_for_current_game().len(), 1);
        system.run_frame_with_budget(0).unwrap();
        assert_eq!(
            system
                .ncsd_session_mut()
                .unwrap()
                .read_memory_u32(0x0010_2000)
                .unwrap(),
            0xDEAD_BEEF
        );

        assert!(system.set_current_game_cheat_enabled(0, false));
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_u32(0x0010_2000, 0x1122_3344)
            .unwrap();
        system.run_frame_with_budget(0).unwrap();
        assert_eq!(
            system
                .ncsd_session_mut()
                .unwrap()
                .read_memory_u32(0x0010_2000)
                .unwrap(),
            0x1122_3344
        );

        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(make_image(SECOND_TITLE)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert!(system.cheats_for_current_game().is_empty());
        system.run_frame_with_budget(0).unwrap();
        assert_eq!(
            system
                .ncsd_session_mut()
                .unwrap()
                .read_memory_u32(0x0010_2000)
                .unwrap(),
            0x3333_3333,
            "the first title's code must not execute on a different Title ID"
        );
    }

    #[test]
    fn cheat_sets_load_save_and_delete_per_validated_title() {
        const FIRST_TITLE: u64 = 0x0004_0000_1234_5600;
        const SECOND_TITLE: u64 = 0x0004_0000_1234_5601;
        let directory = std::env::temp_dir().join(format!(
            "aceris-system-cheats-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = crate::cheat_store::CheatStore::new(&directory);
        let make_image = |title_id: u64| {
            let mut image = clear_ncsd_cartridge_fixture();
            image[0x4000 + 0x118..0x4000 + 0x120].copy_from_slice(&title_id.to_le_bytes());
            image
        };

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(make_image(FIRST_TITLE)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system
            .set_cheats_for_current_game("[*First title]\n00102000 DEADBEEF\n")
            .unwrap();
        system.save_cheats_for_current_game(&store).unwrap();

        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(make_image(SECOND_TITLE)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert_eq!(system.load_cheats_for_current_game(&store).unwrap(), 0);
        assert!(system.cheats_for_current_game().is_empty());

        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(make_image(FIRST_TITLE)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert_eq!(system.load_cheats_for_current_game(&store).unwrap(), 1);
        assert_eq!(system.cheats_for_current_game()[0].name, "First title");
        assert!(system.delete_cheats_for_current_game(&store).unwrap());
        assert!(system.cheats_for_current_game().is_empty());
        assert_eq!(system.load_cheats_for_current_game(&store).unwrap(), 0);

        std::fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn cheats_require_a_validated_active_title_identity() {
        let mut system = System::new();
        assert!(matches!(
            system.set_cheats_for_current_game("[*test]\n00102000 1\n"),
            Err(crate::cheats::ConfigurationError::NoImageLoaded)
        ));

        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert!(matches!(
            system.set_cheats_for_current_game("[*test]\n00102000 1\n"),
            Err(crate::cheats::ConfigurationError::TitleIdentityUnavailable)
        ));
    }

    fn write_u32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn sha256_digest(data: &[u8]) -> [u8; 32] {
        let mut hasher = crate::loader::ncsd::ncch::romfs::sha256::Sha256::new();
        hasher.update(data).unwrap();
        hasher.finalize()
    }

    fn dsp_component_fixture() -> Vec<u8> {
        // HLE treats this buffer as opaque and does not parse a DSP1 header.
        b"opaque DSP component used by the HLE service fixture".to_vec()
    }

    fn clear_ncsd_cartridge_fixture() -> Vec<u8> {
        const PARTITION_OFFSET: usize = 0x4000;
        const PARTITION_SIZE: usize = 0x8000;
        const EXEFS_OFFSET: usize = 0x2000;
        const EXEFS_SIZE: usize = 0x4000;
        const SEGMENT_SIZE: usize = 0x1000;

        let mut image = vec![0u8; PARTITION_OFFSET + PARTITION_SIZE];
        image[0x100..0x104].copy_from_slice(b"NCSD");
        let media_size_units = (image.len() / 0x200) as u32;
        write_u32(&mut image, 0x104, media_size_units);
        write_u32(&mut image, 0x120, 0x20);
        write_u32(&mut image, 0x124, 0x40);

        let ncch = PARTITION_OFFSET;
        image[ncch + 0x100..ncch + 0x104].copy_from_slice(b"NCCH");
        write_u32(&mut image, ncch + 0x104, 0x40);
        image[ncch + 0x18F] = 0x04; // NCCH NoCrypto.
        write_u32(&mut image, ncch + 0x180, 0x400);
        write_u32(&mut image, ncch + 0x1A0, 0x10);
        write_u32(&mut image, ncch + 0x1A4, 0x20);
        write_u32(&mut image, ncch + 0x1A8, 1);

        let mut extended_header = vec![0u8; 0x400];
        extended_header[..8].copy_from_slice(b"ACERIS!!");
        write_u32(&mut extended_header, 0x10, 0x0010_0000);
        write_u32(&mut extended_header, 0x14, 1);
        write_u32(&mut extended_header, 0x18, SEGMENT_SIZE as u32);
        write_u32(&mut extended_header, 0x1C, 0x4000);
        write_u32(&mut extended_header, 0x20, 0x0010_1000);
        write_u32(&mut extended_header, 0x24, 1);
        write_u32(&mut extended_header, 0x28, SEGMENT_SIZE as u32);
        write_u32(&mut extended_header, 0x30, 0x0010_2000);
        write_u32(&mut extended_header, 0x34, 2);
        write_u32(&mut extended_header, 0x38, SEGMENT_SIZE as u32);
        write_u32(&mut extended_header, 0x3C, SEGMENT_SIZE as u32);
        image[ncch + 0x160..ncch + 0x180].copy_from_slice(&sha256_digest(&extended_header));
        image[ncch + 0x200..ncch + 0x600].copy_from_slice(&extended_header);

        let mut code = vec![0x11; SEGMENT_SIZE];
        code[..4].copy_from_slice(&0xE3A0_0007u32.to_le_bytes()); // MOV r0, #7
        code[4..8].copy_from_slice(&0xE3A0_1005u32.to_le_bytes()); // MOV r1, #5
        let code_size = code.len();
        code.resize(code_size + SEGMENT_SIZE, 0x22);
        let code_size = code.len();
        code.resize(code_size + SEGMENT_SIZE, 0x33);

        let mut exefs = vec![0u8; EXEFS_SIZE];
        exefs[..5].copy_from_slice(b".code");
        write_u32(&mut exefs, 12, code.len() as u32);
        exefs[0x1E0..0x200].copy_from_slice(&sha256_digest(&code));
        exefs[0x200..0x200 + code.len()].copy_from_slice(&code);
        image[ncch + 0x1C0..ncch + 0x1E0].copy_from_slice(&sha256_digest(&exefs[..0x200]));
        let exefs_start = ncch + EXEFS_OFFSET;
        image[exefs_start..exefs_start + EXEFS_SIZE].copy_from_slice(&exefs);

        image
    }

    fn clear_cia_archive_fixture() -> Vec<u8> {
        const CIA_HEADER_SIZE: usize = 0x2020;
        const TICKET_SIZE: usize = 0x350;
        const TMD_SIZE: usize = 0xB34;
        const CONTENT_SIZE: usize = 0x8000;
        const TITLE_ID: u64 = 0x0004_0000_0000_0001;

        let cartridge = clear_ncsd_cartridge_fixture();
        let mut content = cartridge[0x4000..0x4000 + CONTENT_SIZE].to_vec();
        content[0x118..0x120].copy_from_slice(&TITLE_ID.to_le_bytes());

        let ticket_offset = 0x2040usize;
        let tmd_offset = (ticket_offset + TICKET_SIZE + 0x3F) & !0x3F;
        let content_offset = (tmd_offset + TMD_SIZE + 0x3F) & !0x3F;
        let mut cia = vec![0u8; content_offset + content.len()];

        write_u32(&mut cia, 0x00, CIA_HEADER_SIZE as u32);
        cia[0x04..0x06].copy_from_slice(&0u16.to_le_bytes());
        cia[0x06..0x08].copy_from_slice(&0u16.to_le_bytes());
        write_u32(&mut cia, 0x08, 0);
        write_u32(&mut cia, 0x0C, TICKET_SIZE as u32);
        write_u32(&mut cia, 0x10, TMD_SIZE as u32);
        write_u32(&mut cia, 0x14, 0);
        cia[0x18..0x20].copy_from_slice(&(CONTENT_SIZE as u64).to_le_bytes());
        cia[0x20] = 0x80;

        cia[ticket_offset..ticket_offset + 4].copy_from_slice(&0x0001_0004u32.to_be_bytes());
        let ticket_body = ticket_offset + 0x140;
        cia[ticket_body + 0x9C..ticket_body + 0xA4].copy_from_slice(&TITLE_ID.to_be_bytes());

        cia[tmd_offset..tmd_offset + 4].copy_from_slice(&0x0001_0004u32.to_be_bytes());
        let tmd_body = tmd_offset + 0x140;
        cia[tmd_body + 0x4C..tmd_body + 0x54].copy_from_slice(&TITLE_ID.to_be_bytes());
        cia[tmd_body + 0x9E..tmd_body + 0xA0].copy_from_slice(&1u16.to_be_bytes());
        cia[tmd_body + 0xA0..tmd_body + 0xA2].copy_from_slice(&0u16.to_be_bytes());

        let info_table_start = tmd_body + 0xC4;
        let content_records_start = info_table_start + 64 * 0x24;
        let mut content_record = [0u8; 0x30];
        content_record[0x00..0x04].copy_from_slice(&1u32.to_be_bytes());
        content_record[0x04..0x06].copy_from_slice(&0u16.to_be_bytes());
        content_record[0x06..0x08].copy_from_slice(&0u16.to_be_bytes());
        content_record[0x08..0x10].copy_from_slice(&(CONTENT_SIZE as u64).to_be_bytes());
        content_record[0x10..0x30].copy_from_slice(&sha256_digest(&content));
        cia[content_records_start..content_records_start + content_record.len()]
            .copy_from_slice(&content_record);

        let mut info_record = [0u8; 0x24];
        info_record[0x00..0x02].copy_from_slice(&0u16.to_be_bytes());
        info_record[0x02..0x04].copy_from_slice(&1u16.to_be_bytes());
        info_record[0x04..0x24].copy_from_slice(&sha256_digest(&content_record));
        cia[info_table_start..info_table_start + info_record.len()].copy_from_slice(&info_record);
        let info_table = &cia[info_table_start..content_records_start];
        let info_table_hash = sha256_digest(info_table);
        cia[tmd_body + 0xA4..tmd_body + 0xC4].copy_from_slice(&info_table_hash);

        cia[content_offset..content_offset + content.len()].copy_from_slice(&content);
        cia
    }

    #[test]
    fn ncsd_identity_inspection_reads_primary_title_id_and_rewinds_reader() {
        const TITLE_ID: u64 = 0x0004_0000_1234_5600;
        let mut image = clear_ncsd_cartridge_fixture();
        image[0x4000 + 0x118..0x4000 + 0x120].copy_from_slice(&TITLE_ID.to_le_bytes());
        let mut reader = std::io::Cursor::new(image);

        assert_eq!(
            inspect_ncsd_game_identity(&mut reader).unwrap(),
            GameIdentity::from_title_id(TITLE_ID)
        );
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn ncsd_without_a_title_id_remains_unidentified() {
        let mut reader = std::io::Cursor::new(clear_ncsd_cartridge_fixture());
        assert_eq!(inspect_ncsd_game_identity(&mut reader).unwrap(), None);
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn loads_clear_no_crypto_cia_boot_content_into_arm11_session() {
        let path =
            std::env::temp_dir().join(format!("aceris-clear-cia-{}.cia", std::process::id()));
        std::fs::write(&path, clear_cia_archive_fixture()).unwrap();

        let mut system = System::new();
        let result = system.load_executable_file(&path);
        let _ = std::fs::remove_file(&path);

        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(
            system.game_identity(),
            GameIdentity::from_title_id(0x0004_0000_0000_0001)
        );
        assert_eq!(system.cpu().pc(), 0x0010_0000);

        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn loads_clear_no_crypto_cia_from_reopenable_source() {
        struct CountingSource {
            image: Vec<u8>,
            opens: std::sync::atomic::AtomicUsize,
        }

        impl crate::loader::source::GameImageSource for CountingSource {
            fn open_reader(&self) -> std::io::Result<Box<dyn crate::loader::source::ReadSeek>> {
                self.opens
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Box::new(std::io::Cursor::new(self.image.clone())))
            }
        }

        let source = CountingSource {
            image: clear_cia_archive_fixture(),
            opens: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut system = System::new();

        assert_eq!(
            system
                .load_executable_source_with_crypto_config(&source, &UserCryptoConfig::default())
                .unwrap(),
            ImageFormat::Cia
        );
        assert_eq!(source.opens.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(
            system.game_identity(),
            GameIdentity::from_title_id(0x0004_0000_0000_0001)
        );
        assert_eq!(system.cpu().pc(), 0x0010_0000);
    }

    fn test_key_x_for_normal_key(normal_key: [u8; 16], key_y: [u8; 16]) -> [u8; 16] {
        const SCRAMBLER: u128 = 0x1ff9_e9aa_c5fe_0408_0245_91dc_5d52_768a;
        let normal = u128::from_be_bytes(normal_key);
        let y = u128::from_be_bytes(key_y);
        let mixed = normal.rotate_left(41).wrapping_sub(SCRAMBLER);
        (mixed ^ y).rotate_right(2).to_be_bytes()
    }

    fn test_key_as_hex(key: [u8; 16]) -> String {
        key.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn encrypted_cia_archive_fixture(
        encrypt_ncch_regions: bool,
    ) -> (Vec<u8>, [u8; 16], [u8; 16], [u8; 16]) {
        const TICKET_OFFSET: usize = 0x2040;
        const TICKET_SIZE: usize = 0x350;
        const TMD_SIZE: usize = 0xB34;
        const CONTENT_SIZE: usize = 0x8000;
        const TITLE_ID: u64 = 0x0004_0000_0000_0001;
        const TITLE_KEY: [u8; 16] = [0x82; 16];
        const NORMAL_KEY: [u8; 16] = [0x71; 16];
        const MENU_INFO_KEY: [u8; 16] = [0x63; 16];
        const CONTENT_KEY: [u8; 16] = [0x64; 16];

        let mut cia = clear_cia_archive_fixture();
        let tmd_offset = (TICKET_OFFSET + TICKET_SIZE + 0x3F) & !0x3F;
        let content_offset = (tmd_offset + TMD_SIZE + 0x3F) & !0x3F;
        let tmd_body = tmd_offset + 0x140;
        let info_table_start = tmd_body + 0xC4;
        let content_records_start = info_table_start + 64 * 0x24;
        let mut clear_content = cia[content_offset..content_offset + CONTENT_SIZE].to_vec();

        if encrypt_ncch_regions {
            // Model the documented split between the menu-info slot 0x2C
            // and the content slot selected by NCCH crypto method 0x01 (0x25).
            // Remove NoCrypto and encrypt the extended header and .code.
            clear_content[0x18F] &= !0x04;
            clear_content[0x18B] = 0x01;
            let ncch_header = ncch::NcchHeader::parse(
                &clear_content[..ncch::HEADER_SIZE],
                clear_content.len() as u64,
            )
            .unwrap();

            let extended_header_counter = ncch_header
                .initial_ctr_for_region(ncch::crypto::NcchCtrRegion::ExtendedHeader)
                .unwrap();
            let mut extended_header = clear_content[0x200..0x600].to_vec();
            ncch::crypto::Aes128Ctr::new(MENU_INFO_KEY, extended_header_counter)
                .apply_keystream(&mut extended_header)
                .unwrap();
            clear_content[0x200..0x600].copy_from_slice(&extended_header);

            let exefs_region = ncch_header.exefs.unwrap();
            let exefs_start = usize::try_from(exefs_region.offset_bytes).unwrap();
            let exefs_size = usize::try_from(exefs_region.size_bytes).unwrap();
            let mut exefs = clear_content[exefs_start..exefs_start + exefs_size].to_vec();
            let code_size =
                usize::try_from(u32::from_le_bytes(exefs[12..16].try_into().unwrap())).unwrap();
            assert!(code_size <= exefs.len() - 0x200);

            let exefs_counter = ncch_header
                .initial_ctr_for_region(ncch::crypto::NcchCtrRegion::ExeFs)
                .unwrap();
            ncch::crypto::Aes128Ctr::new(MENU_INFO_KEY, exefs_counter)
                .apply_keystream(&mut exefs[..0x200])
                .unwrap();
            ncch::crypto::Aes128Ctr::apply_keystream_at_offset(
                CONTENT_KEY,
                exefs_counter,
                0x200,
                &mut exefs[0x200..0x200 + code_size],
            )
            .unwrap();
            clear_content[exefs_start..exefs_start + exefs_size].copy_from_slice(&exefs);
        }

        // Mark the boot content as outer-CIA encrypted and hash the exact
        // NCCH bytes stored after optional inner AES-CTR encryption.
        let mut content_record = [0u8; 0x30];
        content_record.copy_from_slice(&cia[content_records_start..content_records_start + 0x30]);
        content_record[0x06..0x08].copy_from_slice(&1u16.to_be_bytes());
        content_record[0x10..0x30].copy_from_slice(&sha256_digest(&clear_content));
        cia[content_records_start..content_records_start + content_record.len()]
            .copy_from_slice(&content_record);

        let mut info_table = cia[info_table_start..content_records_start].to_vec();
        info_table[0x04..0x24].copy_from_slice(&sha256_digest(&content_record));
        cia[info_table_start..content_records_start].copy_from_slice(&info_table);
        cia[tmd_body + 0xA4..tmd_body + 0xC4].copy_from_slice(&sha256_digest(&info_table));

        // Encrypt the ticket title key with the explicitly configured normal key.
        let mut title_key_iv = [0u8; 16];
        title_key_iv[..8].copy_from_slice(&TITLE_ID.to_be_bytes());
        let mut title_key_block = TITLE_KEY;
        for (byte, previous) in title_key_block.iter_mut().zip(title_key_iv) {
            *byte ^= previous;
        }
        let encrypted_title_key = crate::loader::ncsd::ncch::crypto::Aes128::new(NORMAL_KEY)
            .encrypt_block(title_key_block);
        let ticket_body = TICKET_OFFSET + 0x140;
        cia[ticket_body + 0x7F..ticket_body + 0x8F].copy_from_slice(&encrypted_title_key);

        // Encrypt the complete CIA content with the ticket title key.
        let cipher = crate::loader::ncsd::ncch::crypto::Aes128::new(TITLE_KEY);
        let mut previous = crate::loader::cia::cia_content_iv(0);
        let mut encrypted_content = Vec::with_capacity(CONTENT_SIZE);
        for chunk in clear_content.chunks_exact(16) {
            let mut block: [u8; 16] = chunk.try_into().unwrap();
            for (byte, prior) in block.iter_mut().zip(previous) {
                *byte ^= prior;
            }
            let ciphertext = cipher.encrypt_block(block);
            encrypted_content.extend_from_slice(&ciphertext);
            previous = ciphertext;
        }
        cia[content_offset..content_offset + CONTENT_SIZE].copy_from_slice(&encrypted_content);

        (cia, NORMAL_KEY, MENU_INFO_KEY, CONTENT_KEY)
    }

    fn clear_outer_encrypted_ncch_cia_fixture() -> (Vec<u8>, [u8; 16], [u8; 16]) {
        const TICKET_SIZE: usize = 0x350;
        const TMD_SIZE: usize = 0xB34;
        const CONTENT_SIZE: usize = 0x8000;

        // Reuse the fixture's internally encrypted NCCH, then remove only its
        // outer CIA AES-CBC layer to model a clear CIA containing encrypted NCCH.
        let (mut cia, _, menu_info_key, content_key) = encrypted_cia_archive_fixture(true);
        let tmd_offset = (0x2040 + TICKET_SIZE + 0x3F) & !0x3F;
        let content_offset = (tmd_offset + TMD_SIZE + 0x3F) & !0x3F;
        let tmd_body = tmd_offset + 0x140;
        let info_table_start = tmd_body + 0xC4;
        let content_records_start = info_table_start + 64 * 0x24;

        let encrypted_bytes = cia[content_offset..content_offset + CONTENT_SIZE].to_vec();
        let mut decrypted = crate::loader::cia::Aes128CbcReader::new_seekable(
            std::io::Cursor::new(encrypted_bytes),
            [0x82; AES_BLOCK_SIZE],
            crate::loader::cia::cia_content_iv(0),
            CONTENT_SIZE as u64,
        )
        .unwrap();
        let mut clear_content = Vec::new();
        decrypted.read_to_end(&mut clear_content).unwrap();
        assert_eq!(clear_content.len(), CONTENT_SIZE);
        cia[content_offset..content_offset + CONTENT_SIZE].copy_from_slice(&clear_content);

        // The content record's SHA-256 already describes this clear outer
        // content. Change its encryption flag and refresh the TMD table hashes.
        let mut content_record = [0u8; 0x30];
        content_record.copy_from_slice(&cia[content_records_start..content_records_start + 0x30]);
        content_record[0x06..0x08].copy_from_slice(&0u16.to_be_bytes());
        cia[content_records_start..content_records_start + content_record.len()]
            .copy_from_slice(&content_record);

        let mut info_table = cia[info_table_start..content_records_start].to_vec();
        info_table[0x04..0x24].copy_from_slice(&sha256_digest(&content_record));
        cia[info_table_start..content_records_start].copy_from_slice(&info_table);
        cia[tmd_body + 0xA4..tmd_body + 0xC4].copy_from_slice(&sha256_digest(&info_table));

        (cia, menu_info_key, content_key)
    }

    #[test]
    fn loads_clear_cia_with_encrypted_ncch_boot_content_using_ncch_keys() {
        let (cia, menu_info_key, content_key) = clear_outer_encrypted_ncch_cia_fixture();
        let mut system = System::new();

        let result =
            system.load_cia_with_ncch_keys(std::io::Cursor::new(cia), menu_info_key, content_key);

        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);

        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn clear_ncch_key_path_rejects_outer_encrypted_cia_without_replacing_process() {
        let (cia, _, _, _) = encrypted_cia_archive_fixture(false);
        let mut system = System::new();

        let error = system
            .load_cia_with_ncch_keys(
                std::io::Cursor::new(cia),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap_err();

        assert!(matches!(error, Error::Unimplemented(_)));
        assert_eq!(system.image(), None);
    }

    #[test]
    fn normal_launcher_reports_missing_ticket_key_for_outer_encrypted_cia() {
        let (cia, _, _, _) = encrypted_cia_archive_fixture(false);
        let path = std::env::temp_dir().join(format!(
            "aceris-encrypted-launch-{}.cia",
            std::process::id()
        ));
        std::fs::write(&path, cia).unwrap();

        let mut system = System::new();
        let error = system.load_executable_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);

        assert!(matches!(
            error,
            Error::Io(ref error)
                if error.kind() == io::ErrorKind::InvalidInput
                    && error.to_string().contains("ticket common-key material for index 0 is not configured")
        ));
        assert_eq!(system.image(), None);
        assert!(system.ncsd_session().is_none());
    }

    #[test]
    fn normal_launcher_reports_missing_ncch_key_for_clear_cia_with_encrypted_ncch() {
        let (cia, _, _) = clear_outer_encrypted_ncch_cia_fixture();
        let path = std::env::temp_dir().join(format!(
            "aceris-clear-outer-encrypted-ncch-{}.cia",
            std::process::id()
        ));
        std::fs::write(&path, cia).unwrap();

        let mut system = System::new();
        let error = system.load_executable_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);

        assert!(matches!(
            error,
            Error::Io(ref error)
                if error.kind() == io::ErrorKind::InvalidInput
                    && error.to_string().contains("caller-supplied KeyX for AES keyslot 0x2c is missing")
        ));
        assert_eq!(system.image(), None);
        assert!(system.ncsd_session().is_none());
    }

    #[test]
    fn loads_encrypted_cia_boot_content_with_caller_supplied_ticket_keys() {
        let (cia, normal_key, _, _) = encrypted_cia_archive_fixture(false);
        let mut keys = crate::loader::cia::TicketCommonKeyStore::default();
        keys.set_normal_key(0, normal_key).unwrap();

        let mut system = System::new();
        let result = system.load_cia_with_keys(
            std::io::Cursor::new(cia),
            &keys,
            [0; AES_BLOCK_SIZE],
            [0; AES_BLOCK_SIZE],
        );

        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);

        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn loads_encrypted_cia_with_outer_and_ncch_keys_from_user_stores() {
        let (cia, normal_key, menu_info_key, content_key) = encrypted_cia_archive_fixture(true);
        let mut ticket_keys = TicketCommonKeyStore::default();
        ticket_keys.set_normal_key(0, normal_key).unwrap();

        let mut cartridge = clear_ncsd_cartridge_fixture();
        cartridge[0x4000 + 0x18B] = 0x01;
        cartridge[0x4000 + 0x18F] &= !0x04;
        let header = ncch::NcchHeader::parse(&cartridge[0x4000..0x4200], 0x8000).unwrap();
        let mut ncch_keys = ncch::key_store::NcchKeyStore::default();
        ncch_keys
            .set_key_x(
                0x2C,
                test_key_x_for_normal_key(menu_info_key, header.signature_key_y),
            )
            .unwrap();
        ncch_keys
            .set_key_x(
                0x25,
                test_key_x_for_normal_key(content_key, header.signature_key_y),
            )
            .unwrap();

        let mut system = System::new();
        let result =
            system.load_cia_with_key_stores(std::io::Cursor::new(cia), &ticket_keys, &ncch_keys);
        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn loads_clear_outer_cia_with_encrypted_ncch_from_user_key_store() {
        let (cia, menu_info_key, content_key) = clear_outer_encrypted_ncch_cia_fixture();
        let mut cartridge = clear_ncsd_cartridge_fixture();
        cartridge[0x4000 + 0x18B] = 0x01;
        cartridge[0x4000 + 0x18F] &= !0x04;
        let header = ncch::NcchHeader::parse(&cartridge[0x4000..0x4200], 0x8000).unwrap();
        let mut ncch_keys = ncch::key_store::NcchKeyStore::default();
        ncch_keys
            .set_key_x(
                0x2C,
                test_key_x_for_normal_key(menu_info_key, header.signature_key_y),
            )
            .unwrap();
        ncch_keys
            .set_key_x(
                0x25,
                test_key_x_for_normal_key(content_key, header.signature_key_y),
            )
            .unwrap();

        let mut system = System::new();
        let result = system.load_cia_with_key_stores(
            std::io::Cursor::new(cia),
            &TicketCommonKeyStore::default(),
            &ncch_keys,
        );
        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn cia_romfs_reopens_and_decrypts_outer_and_ncch_layers_for_fs_user() {
        let (cia, title_key, romfs_key) =
            crate::loader::cia::archive::tests::encrypted_romfs_fixture_for_system();
        let mut archive = CiaArchiveReader::open(std::io::Cursor::new(cia)).unwrap();
        let location = archive.content_location(0x0311).unwrap();
        let header = {
            let ncch = archive
                .open_verified_decrypted_ncch_content_reader(
                    location.content_index,
                    &crate::loader::cia::TitleKey::new(title_key),
                )
                .unwrap()
                .unwrap();
            ncch.header().clone()
        };

        let mut region = prepare_cia_romfs_region(
            archive.into_reader(),
            location,
            &header,
            Some(title_key),
            romfs_key,
        )
        .unwrap()
        .unwrap();

        assert_eq!(region.size(), 0x80);
        assert_eq!(region.read_at(0x6E, 5).unwrap(), b"HELLO");
    }

    #[test]
    fn normal_ncsd_key_store_loads_encrypted_primary_partition() {
        let (cia, _, menu_info_key, content_key) = encrypted_cia_archive_fixture(true);
        let mut archive = CiaArchiveReader::open(std::io::Cursor::new(cia)).unwrap();
        let mut ncch = archive
            .open_verified_decrypted_ncch_content_reader(
                0,
                &crate::loader::cia::TitleKey::new([0x82; AES_BLOCK_SIZE]),
            )
            .unwrap()
            .unwrap();
        let mut encrypted_ncch = Vec::new();
        ncch.read_to_end(&mut encrypted_ncch).unwrap();
        assert_eq!(encrypted_ncch.len(), 0x8000);

        let mut image = clear_ncsd_cartridge_fixture();
        image[0x4000..0xC000].copy_from_slice(&encrypted_ncch);
        let header = ncch::NcchHeader::parse(&image[0x4000..0x4200], 0x8000).unwrap();
        let mut key_store = ncch::key_store::NcchKeyStore::default();
        key_store
            .set_key_x(
                0x2C,
                test_key_x_for_normal_key(menu_info_key, header.signature_key_y),
            )
            .unwrap();
        key_store
            .set_key_x(
                0x25,
                test_key_x_for_normal_key(content_key, header.signature_key_y),
            )
            .unwrap();

        let path =
            std::env::temp_dir().join(format!("aceris-encrypted-ncsd-{}.3ds", std::process::id()));
        std::fs::write(&path, image).unwrap();

        let mut system = System::new();
        let result = system.load_ncsd_file_with_key_store(&path, &key_store);
        let _ = std::fs::remove_file(&path);

        assert_eq!(result.unwrap(), ImageFormat::Ncsd);
        assert_eq!(system.image(), Some(ImageFormat::Ncsd));
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn normal_launcher_loads_encrypted_cia_from_user_crypto_config() {
        let (cia, ticket_normal_key, menu_info_key, content_key) =
            encrypted_cia_archive_fixture(true);
        let mut cartridge = clear_ncsd_cartridge_fixture();
        cartridge[0x4000 + 0x18B] = 0x01;
        cartridge[0x4000 + 0x18F] &= !0x04;
        let header = ncch::NcchHeader::parse(&cartridge[0x4000..0x4200], 0x8000).unwrap();

        let common_key_y = [0xA7; AES_BLOCK_SIZE];
        let ticket_key_x = test_key_x_for_normal_key(ticket_normal_key, common_key_y);
        let menu_info_key_x = test_key_x_for_normal_key(menu_info_key, header.signature_key_y);
        let content_key_x = test_key_x_for_normal_key(content_key, header.signature_key_y);
        let aes_keys = format!(
            "slot0x3DKeyX={}\ncommon0={}\nslot0x2CKeyX={}\nslot0x25KeyX={}\n",
            test_key_as_hex(ticket_key_x),
            test_key_as_hex(common_key_y),
            test_key_as_hex(menu_info_key_x),
            test_key_as_hex(content_key_x),
        );
        let crypto = UserCryptoConfig::parse(Some(aes_keys.as_bytes()), None).unwrap();

        let path = std::env::temp_dir().join(format!(
            "aceris-user-crypto-launch-{}.cia",
            std::process::id()
        ));
        std::fs::write(&path, cia).unwrap();

        let mut system = System::new();
        let source = crate::loader::source::PathImageSource::new(&path);
        let result = system.load_executable_source_with_crypto_config(&source, &crypto);
        let _ = std::fs::remove_file(&path);

        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn loads_encrypted_cia_and_encrypted_ncch_into_arm11_session() {
        let (cia, normal_key, menu_info_key, content_key) = encrypted_cia_archive_fixture(true);
        let mut keys = crate::loader::cia::TicketCommonKeyStore::default();
        keys.set_normal_key(0, normal_key).unwrap();

        let mut system = System::new();
        let result =
            system.load_cia_with_keys(std::io::Cursor::new(cia), &keys, menu_info_key, content_key);

        assert_eq!(result.unwrap(), ImageFormat::Cia);
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);

        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    #[ignore = "requires ACERIS_TEST_CIA to point to a local clear CIA file"]
    fn loads_external_cia_and_executes_one_arm11_instruction() {
        let path = std::path::PathBuf::from(
            std::env::var_os("ACERIS_TEST_CIA").expect("set ACERIS_TEST_CIA to the local CIA path"),
        );
        let mut system = System::new();

        assert_eq!(
            system.load_executable_file(&path).unwrap(),
            ImageFormat::Cia
        );
        assert_eq!(system.image(), Some(ImageFormat::Cia));
        assert_eq!(system.cpu().pc(), 0x0010_0000);

        let report = system.run_instructions(1).unwrap();
        assert_eq!(report.instructions_executed, 1);
        assert_eq!(
            report.stop_reason,
            Arm11RunStopReason::InstructionBudgetExhausted
        );
    }

    #[test]
    fn inspects_ncsd_partition_metadata_from_both_3ds_and_cci_paths() {
        for extension in ["3ds", "cci"] {
            let path = std::env::temp_dir()
                .join(format!("aceris-inspect-{}.{extension}", std::process::id()));
            let image = clear_ncsd_cartridge_fixture();
            std::fs::write(&path, &image).unwrap();

            let header = System::inspect_ncsd_file(&path).unwrap();
            let _ = std::fs::remove_file(&path);

            assert_eq!(header.image_size_bytes, image.len() as u64);
            assert_eq!(header.partitions.len(), 1);
            let primary = header.primary_partition().unwrap();
            assert_eq!(primary.index, 0);
            assert_eq!(primary.offset_bytes, 0x4000);
            assert_eq!(primary.size_bytes, 0x8000);
        }
    }

    #[test]
    fn loads_and_steps_ncsd_cartridges_from_both_3ds_and_cci_paths() {
        for extension in ["3ds", "cci"] {
            let path = std::env::temp_dir()
                .join(format!("aceris-system-{}.{extension}", std::process::id()));
            std::fs::write(&path, clear_ncsd_cartridge_fixture()).unwrap();

            let mut system = System::new();
            let result = system.load_ncsd_file_with_keys(&path, [0; 16], [0; 16]);
            let _ = std::fs::remove_file(&path);
            assert_eq!(result.unwrap(), ImageFormat::Ncsd);
            assert_eq!(system.cpu().pc(), 0x0010_0000);
            assert!(system.ncsd_session().is_some());

            let report = system.run_instructions(2).unwrap();
            assert_eq!(report.instructions_executed, 2);
            assert_eq!(
                report.stop_reason,
                Arm11RunStopReason::InstructionBudgetExhausted
            );
            assert_eq!(system.cpu().regs[0], 7);
            assert_eq!(system.cpu().regs[1], 5);
        }
    }

    #[test]
    fn loads_no_crypto_ncsd_without_caller_keys_from_both_3ds_and_cci_paths() {
        for extension in ["3ds", "cci"] {
            let path = std::env::temp_dir().join(format!(
                "aceris-no-crypto-{}.{extension}",
                std::process::id()
            ));
            std::fs::write(&path, clear_ncsd_cartridge_fixture()).unwrap();

            let mut system = System::new();
            let result = system.load_ncsd_no_crypto_file(&path);
            let _ = std::fs::remove_file(&path);

            assert_eq!(result.unwrap(), ImageFormat::Ncsd);
            assert_eq!(system.cpu().pc(), 0x0010_0000);
            assert!(system.ncsd_session().is_some());

            let report = system.run_instructions(2).unwrap();
            assert_eq!(report.instructions_executed, 2);
            assert_eq!(system.cpu().regs[0], 7);
            assert_eq!(system.cpu().regs[1], 5);
        }
    }

    #[test]
    fn loads_no_crypto_ncsd_from_a_seekable_reader() {
        let image = clear_ncsd_cartridge_fixture();
        let mut system = System::new();

        assert_eq!(
            system
                .load_ncsd_no_crypto_reader(std::io::Cursor::new(image))
                .unwrap(),
            ImageFormat::Ncsd
        );
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        assert!(system.ncsd_session().is_some());

        let report = system.run_instructions(2).unwrap();
        assert_eq!(report.instructions_executed, 2);
        assert_eq!(system.cpu().regs[0], 7);
        assert_eq!(system.cpu().regs[1], 5);
    }

    #[test]
    fn loads_no_crypto_ncsd_from_reopenable_source() {
        struct CountingSource {
            image: Vec<u8>,
            opens: std::sync::atomic::AtomicUsize,
        }

        impl crate::loader::source::GameImageSource for CountingSource {
            fn open_reader(&self) -> std::io::Result<Box<dyn crate::loader::source::ReadSeek>> {
                self.opens
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Box::new(std::io::Cursor::new(self.image.clone())))
            }
        }

        let source = CountingSource {
            image: clear_ncsd_cartridge_fixture(),
            opens: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut system = System::new();

        assert_eq!(
            system
                .load_executable_source_with_crypto_config(&source, &UserCryptoConfig::default())
                .unwrap(),
            ImageFormat::Ncsd
        );
        assert_eq!(source.opens.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(system.cpu().pc(), 0x0010_0000);
        assert!(system.ncsd_session().is_some());
    }

    #[test]
    fn no_crypto_loader_rejects_encrypted_primary_partition_without_replacing_session() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; 16],
                [0; 16],
            )
            .unwrap();
        let original_pc = system.cpu().pc();

        let path =
            std::env::temp_dir().join(format!("aceris-encrypted-{}.3ds", std::process::id()));
        let mut encrypted = clear_ncsd_cartridge_fixture();
        encrypted[0x4000 + 0x18F] &= !0x04;
        std::fs::write(&path, encrypted).unwrap();

        let error = system.load_executable_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);

        assert!(matches!(
            error,
            Error::Io(ref error)
                if error.kind() == io::ErrorKind::InvalidData
                    && error.to_string().contains("caller-supplied KeyX for AES keyslot 0x2c is missing")
        ));
        assert_eq!(system.image(), Some(ImageFormat::Ncsd));
        assert_eq!(system.cpu().pc(), original_pc);
        assert!(system.ncsd_session().is_some());
    }

    #[test]
    fn failed_ncsd_loading_does_not_replace_the_current_image() {
        let mut system = System::new();
        assert!(
            system
                .load_ncsd_with_keys(std::io::Cursor::new(vec![0; 0x200]), [0; 16], [0; 16])
                .is_err()
        );
        assert_eq!(system.image(), None);
        assert!(system.ncsd_session().is_none());
    }

    #[test]
    fn loading_a_missing_file_leaves_the_system_empty() {
        let mut system = System::new();
        assert!(system.load(Path::new("no/such/game.3ds")).is_err());
        assert_eq!(system.image(), None);
    }

    #[test]
    fn gsp_gx_texture_copy_copies_gapped_rows_and_signals_ppf() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let source_virtual: u32 = 0x1400_0200;
        let source_physical = crate::gpu::FCRAM_BASE + 0x200;
        let destination_physical = VRAM_BASE + 0x2000;
        let source_bytes: Vec<u8> = (0..272).map(|value| value as u8).collect();
        system
            .gpu_address_space_mut()
            .map_linear_region(0x1400_0000, 0x1000)
            .unwrap();
        system
            .physical_memory_mut()
            .write(source_physical, &source_bytes)
            .unwrap();
        system
            .physical_memory_mut()
            .write(destination_physical, &[0xCC; 384])
            .unwrap();

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            assert_eq!(stack.address & 0xFFF, 0);
            assert!(stack.mapped_size_bytes as usize >= GSP_SHARED_MEMORY_SIZE);
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_TEXTURE_COPY;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_virtual.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination_physical.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&192u32.to_le_bytes());
        queue_bytes[entry + 16..entry + 20].copy_from_slice(&0x0001_0002u32.to_le_bytes());
        queue_bytes[entry + 20..entry + 24].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        queue_bytes[entry + 24..entry + 28].copy_from_slice(&0x0Cu32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.texture_copies_completed, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.halted);
        assert!(report.error.is_none());

        let mut actual = [0u8; 384];
        system
            .physical_memory()
            .read(destination_physical, &mut actual)
            .unwrap();
        let mut stream = Vec::new();
        for row in 0..6 {
            let start = row * 48;
            stream.extend_from_slice(&source_bytes[start..start + 32]);
        }
        let mut expected = [0xCCu8; 384];
        for row in 0..12 {
            let source_start = row * 16;
            let destination_start = row * 32;
            expected[destination_start..destination_start + 16]
                .copy_from_slice(&stream[source_start..source_start + 16]);
        }
        assert_eq!(actual, expected);

        let interrupt_queue_address =
            shared_memory_base + GspInterruptRelayQueue::client_queue_offset(0).unwrap();
        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf]
        );
    }

    #[test]
    fn gsp_gx_texture_copy_to_fcram_requires_cpu_invalidation() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (old_virtual_base, physical_base) = map_test_linear_fcram(&mut system, 0x1000);
        let new_virtual_base = 0x3000_0000 + (physical_base - FCRAM_BASE);
        system
            .ncsd_session_mut()
            .unwrap()
            .map_linear_memory_region(new_virtual_base, physical_base, 0x1000)
            .unwrap();

        let source_address = VRAM_BASE + 0x3000;
        let destination_old_alias = old_virtual_base + 0x200;
        let destination_new_alias = new_virtual_base + 0x200;
        // The GPU DMA map resolves the registered old alias; the process
        // address space independently exposes both aliases to the CPU.
        let destination_address = destination_old_alias;
        let expected: [u8; 16] = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED,
            0xFE, 0x0F,
        ];
        system
            .physical_memory_mut()
            .write(source_address, &expected)
            .unwrap();

        let baseline_cache_lines = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();
        let mut cached_destination = [0xFF; 16];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(destination_new_alias, &mut cached_destination)
            .unwrap();
        assert_eq!(cached_destination, [0; 16]);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines + 1
        );

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());
        let cache_lines_before_dispatch = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_TEXTURE_COPY;
        queue_bytes[entry + 2] = 1;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&source_address.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&destination_address.to_le_bytes());
        queue_bytes[entry + 12..entry + 16].copy_from_slice(&(expected.len() as u32).to_le_bytes());
        queue_bytes[entry + 24..entry + 28].copy_from_slice(&0x08u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert_eq!(report.texture_copies_completed, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.halted);
        assert!(report.error.is_none());

        let mut physical_destination = [0u8; 16];
        system
            .physical_memory()
            .read(physical_base + 0x200, &mut physical_destination)
            .unwrap();
        assert_eq!(physical_destination, expected);

        // TextureCopy writes the physical FCRAM backing directly. The clean
        // CPU line remains stale through both virtual aliases until invalidated.
        let mut stale_destination = [0xFF; 16];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(destination_old_alias, &mut stale_destination)
            .unwrap();
        assert_eq!(stale_destination, [0; 16]);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            cache_lines_before_dispatch
        );

        assert_eq!(
            system
                .ncsd_session_mut()
                .unwrap()
                .invalidate_process_data_cache(destination_new_alias, expected.len() as u32)
                .unwrap(),
            1
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            cache_lines_before_dispatch - 1
        );
        let mut refreshed_destination = [0u8; 16];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(destination_old_alias, &mut refreshed_destination)
            .unwrap();
        assert_eq!(refreshed_destination, expected);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            cache_lines_before_dispatch
        );

        let interrupt_queue_address =
            shared_memory_base + GspInterruptRelayQueue::client_queue_offset(0).unwrap();
        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );
    }

    #[test]
    fn gsp_gx_flush_then_texture_copy_reads_dirty_cpu_fcram_data() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (linear_virtual_base, linear_physical_base) =
            map_test_linear_fcram(&mut system, 0x1000);
        let source_address = linear_virtual_base + 0x100;
        let destination_address = VRAM_BASE + 0x4000;
        let expected: [u8; 16] = [
            0x91, 0x82, 0x73, 0x64, 0x55, 0x46, 0x37, 0x28, 0x19, 0x0A, 0xFB, 0xEC, 0xDD, 0xCE,
            0xBF, 0xA0,
        ];
        system
            .physical_memory_mut()
            .write(linear_physical_base + 0x100, &[0; 16])
            .unwrap();

        let baseline_cache_lines = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(source_address, &expected)
            .unwrap();
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines + 1
        );
        let mut backing_before_flush = [0xFF; 16];
        system
            .physical_memory()
            .read(linear_physical_base + 0x100, &mut backing_before_flush)
            .unwrap();
        assert_eq!(backing_before_flush, [0; 16]);

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session_mut().unwrap();
            let stack = session.address_space().layout().stack;
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());
        let cache_lines_before_dispatch = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 2;
        let flush_entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[flush_entry] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS;
        for (index, value) in [source_address, expected.len() as u32, 0, 0, 0, 0, 0]
            .into_iter()
            .enumerate()
        {
            let offset = flush_entry + 4 + index * 4;
            queue_bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        let copy_entry = GSP_GX_COMMAND_FIRST_ENTRY_OFFSET + crate::gpu::GSP_GX_COMMAND_ENTRY_SIZE;
        queue_bytes[copy_entry] = GSP_GX_COMMAND_TEXTURE_COPY;
        queue_bytes[copy_entry + 2] = 1;
        queue_bytes[copy_entry + 4..copy_entry + 8].copy_from_slice(&source_address.to_le_bytes());
        queue_bytes[copy_entry + 8..copy_entry + 12]
            .copy_from_slice(&destination_address.to_le_bytes());
        queue_bytes[copy_entry + 12..copy_entry + 16]
            .copy_from_slice(&(expected.len() as u32).to_le_bytes());
        queue_bytes[copy_entry + 24..copy_entry + 28].copy_from_slice(&0x08u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 2);
        assert!(report.cache_flush_requested);
        assert_eq!(report.cache_regions_validated, 1);
        assert_eq!(report.texture_copies_completed, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.halted);
        assert!(report.error.is_none());
        assert_eq!(report.last_result, 0);

        let mut backing_source = [0u8; 16];
        system
            .physical_memory()
            .read(linear_physical_base + 0x100, &mut backing_source)
            .unwrap();
        assert_eq!(backing_source, expected);
        let mut copied_destination = [0u8; 16];
        system
            .physical_memory()
            .read(destination_address, &mut copied_destination)
            .unwrap();
        assert_eq!(copied_destination, expected);
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            cache_lines_before_dispatch - 1
        );

        let interrupt_queue_address =
            shared_memory_base + GspInterruptRelayQueue::client_queue_offset(0).unwrap();
        let mut interrupt_bytes = [0u8; GSP_INTERRUPT_QUEUE_SIZE];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(interrupt_queue_address, &mut interrupt_bytes)
            .unwrap();
        let interrupt_queue = GspInterruptRelayQueue::parse(&interrupt_bytes).unwrap();
        assert_eq!(
            interrupt_queue.pending_interrupts().unwrap(),
            [GspInterruptId::Ppf]
        );
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .event_handle_is_signaled(event_handle),
            Some(true)
        );
    }

    #[test]
    fn gsp_gx_flush_cache_regions_cleans_and_invalidates_fcram_ranges() {
        let mut system = System::new();
        // Exercises the precise D-cache model, not fast memory.
        system.set_precise_memory(true).unwrap();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let (linear_virtual_base, linear_physical_base) =
            map_test_linear_fcram(&mut system, 0x2000);
        let baseline_cache_lines = system
            .ncsd_session()
            .unwrap()
            .address_space()
            .data_cache_line_count();
        system
            .ncsd_session_mut()
            .unwrap()
            .write_memory_bytes(linear_virtual_base + 0x100, &[0xCA, 0xFE, 0xBA, 0xBE])
            .unwrap();
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines + 1
        );

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS;
        queue_bytes[entry + 2] = 1;
        let arguments = [
            linear_virtual_base + 0x100,
            0x20,
            linear_virtual_base + 0x800,
            0x10,
            linear_virtual_base + 0x1800,
            0x40,
            0,
        ];
        for (index, value) in arguments.into_iter().enumerate() {
            let offset = entry + 4 + index * 4;
            queue_bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.commands_consumed, 1);
        assert!(report.cache_flush_requested);
        assert_eq!(report.cache_regions_validated, 3);
        assert_eq!(report.pending_commands, 0);
        assert!(report.error.is_none());
        assert_eq!(report.last_result, 0);
        let mut flushed = [0u8; 4];
        system
            .physical_memory()
            .read(linear_physical_base + 0x100, &mut flushed)
            .unwrap();
        assert_eq!(flushed, [0xCA, 0xFE, 0xBA, 0xBE]);

        // FlushCacheRegions must remove the clean line as well as write back
        // its dirty bytes. A later device write must therefore be visible
        // to the next CPU load without a separate invalidate operation.
        assert_eq!(
            system
                .ncsd_session()
                .unwrap()
                .address_space()
                .data_cache_line_count(),
            baseline_cache_lines
        );
        system
            .physical_memory_mut()
            .write(linear_physical_base + 0x100, &[0x11, 0x22, 0x33, 0x44])
            .unwrap();
        let mut cpu_observed = [0u8; 4];
        system
            .ncsd_session_mut()
            .unwrap()
            .read_memory_bytes(linear_virtual_base + 0x100, &mut cpu_observed)
            .unwrap();
        assert_eq!(cpu_observed, [0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn gsp_gx_flush_cache_regions_zero_size_stops_later_regions() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let (linear_virtual_base, _linear_physical_base) =
            map_test_linear_fcram(&mut system, 0x2000);

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS;
        let arguments = [
            linear_virtual_base + 0x100,
            0x20,
            0xDEAD_BEEF,
            0,
            linear_virtual_base + 0x1800,
            0x40,
            0,
        ];
        for (index, value) in arguments.into_iter().enumerate() {
            let offset = entry + 4 + index * 4;
            queue_bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert!(report.cache_flush_requested);
        assert_eq!(report.cache_regions_validated, 1);
        assert_eq!(report.pending_commands, 0);
        assert!(report.error.is_none());
    }

    #[test]
    fn gsp_gx_flush_cache_regions_stops_at_first_invalid_range() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let (linear_virtual_base, _linear_physical_base) =
            map_test_linear_fcram(&mut system, 0x2000);

        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS;
        let arguments = [
            linear_virtual_base + 0x100,
            0x20,
            linear_virtual_base + 0x4000,
            0x20,
            linear_virtual_base + 0x1800,
            0x40,
            0,
        ];
        for (index, value) in arguments.into_iter().enumerate() {
            let offset = entry + 4 + index * 4;
            queue_bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, true);
        assert_eq!(report.cache_regions_validated, 1);
        assert_eq!(
            report.error,
            Some(GspGxCommandQueueError::InvalidCacheRegionRange {
                address: linear_virtual_base + 0x4000,
                size_bytes: 0x20,
            })
        );
        assert_eq!(report.last_result, GSP_INVALID_ADDRESS_RESULT);
        assert!(report.halted);
        assert!(report.status & 0x80 != 0);
    }

    #[test]
    fn gsp_gx_flush_cache_regions_requires_rendering_rights() {
        let mut system = System::new();
        let mut queue_bytes = [0u8; crate::gpu::GSP_GX_COMMAND_QUEUE_SIZE];
        queue_bytes[1] = 1;
        let entry = crate::gpu::GSP_GX_COMMAND_FIRST_ENTRY_OFFSET;
        queue_bytes[entry] = GSP_GX_COMMAND_FLUSH_CACHE_REGIONS;
        queue_bytes[entry + 4..entry + 8].copy_from_slice(&0x1500_0000u32.to_le_bytes());
        queue_bytes[entry + 8..entry + 12].copy_from_slice(&0x20u32.to_le_bytes());

        let mut queue = GspGxCommandQueue::parse(&queue_bytes).unwrap();
        let report = system.dispatch_gsp_gx_command_queue_with_right(&mut queue, false);
        assert!(report.cache_flush_requested);
        assert_eq!(report.cache_regions_validated, 0);
        assert_eq!(
            report.error,
            Some(GspGxCommandQueueError::RenderingRightRequired)
        );
        assert_eq!(report.last_result, RESULT_GSP_NO_RIGHT);
        assert!(report.halted);
    }

    #[test]
    fn hid_user_publishes_host_input_to_guest_mapped_shared_memory() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(2)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };

        // srv:GetServiceHandle("hid:USER", 8, 0)
        let reply = write_tls_ipc_request(
            &mut system,
            service_manager,
            &[0x0005_0100, 0x3A64_6968, 0x5245_5355, 8, 0],
        );
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&response[..3], &[0x0005_0042, 0, 0]);
        let hid_handle = response[3];

        // hid:USER GetIPCHandles
        let reply = write_tls_ipc_request(&mut system, hid_handle, &[0x000A_0000]);
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 10);
        assert_eq!(&response[..3], &[0x000A_0047, 0, 0x1400_0000]);
        let memory_handle = response[3];
        let events = &response[4..9];

        // The guest maps the block read-only and sees the first published sample.
        const HID_BASE: u32 = 0x1020_0000;
        let session = system.ncsd_session.as_mut().unwrap();
        session
            .map_memory_block(memory_handle, HID_BASE, 1, 0x1000_0000)
            .unwrap();
        assert_eq!(session.read_memory_u32(HID_BASE + 0x10).unwrap(), 0);
        assert_eq!(session.read_memory_u32(HID_BASE + 0x28).unwrap(), 0);

        // Host input becomes guest-visible on the next update and signals pad0.
        system
            .input_mut()
            .press(crate::input::pad::A | crate::input::pad::UP);
        system.input_mut().touch(33, 44);
        system.update_hid(true).unwrap();
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(
            session.event_handle_is_signaled(events[hid_event::PAD0]),
            Some(true)
        );
        assert_eq!(session.read_memory_u32(HID_BASE + 0x10).unwrap(), 1);
        assert_eq!(
            session.read_memory_u32(HID_BASE + 0x38).unwrap(),
            crate::input::pad::A | crate::input::pad::UP
        );
        assert_eq!(
            session.read_memory_u32(HID_BASE + 0x3C).unwrap(),
            crate::input::pad::A | crate::input::pad::UP
        );
        assert_eq!(session.read_memory_u32(HID_BASE + 0xB8).unwrap(), 1);
        let touch = session.read_memory_u32(HID_BASE + 0xC8 + 8).unwrap();
        assert_eq!(touch & 0xFFFF, 33);
        assert_eq!(touch >> 16, 44);

        // After the guest closes its event handles (hidExit) updates keep
        // working instead of stopping emulation.
        let session = system.ncsd_session.as_mut().unwrap();
        for event in events {
            session.close_handle(*event).unwrap();
        }
        system.update_hid(true).unwrap();
    }

    /// Opens an HLE service through srv:GetServiceHandle and returns its handle.
    fn open_hle_service(system: &mut System, name: &[u8]) -> u32 {
        let service_manager = {
            let session = system.ncsd_session.as_mut().unwrap();
            let handle = session.create_service_manager_session().unwrap();
            session.register_service_manager_client(handle).unwrap();
            handle
        };
        let mut padded = [0u8; 8];
        padded[..name.len()].copy_from_slice(name);
        let reply = write_tls_ipc_request(
            system,
            service_manager,
            &[
                0x0005_0100,
                u32::from_le_bytes(padded[..4].try_into().unwrap()),
                u32::from_le_bytes(padded[4..].try_into().unwrap()),
                name.len() as u32,
                0,
            ],
        );
        run_one_ipc_svc(system);
        let response = read_tls_ipc_response(system, reply, 4);
        assert_eq!(&response[..3], &[0x0005_0042, 0, 0]);
        response[3]
    }

    #[test]
    fn cfg_u_reports_region_model_and_writes_language_block_to_guest_buffer() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(5)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let cfg = open_hle_service(&mut system, b"cfg:u");

        let reply = write_tls_ipc_request(&mut system, cfg, &[0x0002_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0002_0080, 0, 1]
        );

        let reply = write_tls_ipc_request(&mut system, cfg, &[0x0005_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0005_0080, 0, 0]
        );

        let destination = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let reply = write_tls_ipc_request(
            &mut system,
            cfg,
            &[0x0001_0082, 1, 0x000A_0002, (1 << 4) | 12, destination],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, 0]
        );
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(session.read_memory_u32(destination).unwrap() & 0xFF, 1);

        // Unknown block and wrong size are rejected without writing.
        let reply = write_tls_ipc_request(
            &mut system,
            cfg,
            &[0x0001_0082, 4, 0xDEAD_BEEF, (4 << 4) | 12, destination],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, RESULT_INVALID_ENUM]
        );
    }

    #[test]
    fn cfg_savegame_enforces_access_round_trips_writes_and_maps_country_codes() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(12)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let buffer = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let cfg_u = open_hle_service(&mut system, b"cfg:u");
        let cfg_s = open_hle_service(&mut system, b"cfg:s");

        // The user name block is readable through cfg:u.
        let reply = write_tls_ipc_request(
            &mut system,
            cfg_u,
            &[0x0001_0082, 0x1C, 0x000A_0000, (0x1C << 4) | 12, buffer],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, 0]
        );
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(session.read_memory_u32(buffer).unwrap(), 0x0063_0041); // "Ac"

        // Console IDs are system-only: cfg:u is refused, GetConfigInfoBlk8 works.
        let reply = write_tls_ipc_request(
            &mut system,
            cfg_u,
            &[0x0001_0082, 8, 0x0009_0000, (8 << 4) | 12, buffer],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, RESULT_INVALID_ENUM]
        );
        let reply = write_tls_ipc_request(
            &mut system,
            cfg_s,
            &[0x0401_0082, 8, 0x0009_0000, (8 << 4) | 12, buffer],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0401_0040, 0]
        );

        // SetConfigInfoBlk4 changes the language that cfg:u then reports.
        let session = system.ncsd_session.as_mut().unwrap();
        session.write_memory_bytes(buffer, &[9]).unwrap();
        let reply = write_tls_ipc_request(
            &mut system,
            cfg_s,
            &[0x0402_0082, 1, 0x000A_0002, (1 << 4) | 10, buffer],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0402_0040, 0]
        );
        assert_eq!(system.config_savegame().language(), 9);

        // Country codes round-trip.
        let reply = write_tls_ipc_request(&mut system, cfg_u, &[0x0009_0040, 49]);
        run_one_ipc_svc(&mut system);
        let us = u32::from(u16::from_le_bytes(*b"US"));
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0009_0080, 0, us]
        );
        let reply = write_tls_ipc_request(&mut system, cfg_u, &[0x000A_0040, us]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000A_0080, 0, 49]
        );

        // Not a 2DS.
        let reply = write_tls_ipc_request(&mut system, cfg_u, &[0x0006_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0006_0080, 0, 1]
        );
    }

    #[test]
    fn cfg_variants_and_am_u_state_queries_are_handled_without_fabricated_titles() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(12)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        // cfg:i and cfg:s share the cfg:u command set (GetRegion = 0x00020000).
        for name in [&b"cfg:i"[..], &b"cfg:s"[..]] {
            let cfg = open_hle_service(&mut system, name);
            let reply = write_tls_ipc_request(&mut system, cfg, &[0x0002_0000]);
            run_one_ipc_svc(&mut system);
            let response = read_tls_ipc_response(&mut system, reply, 3);
            assert_eq!(response[1], 0, "{name:?} reports success");
        }
        let am = open_hle_service(&mut system, b"am:u");

        // GetNumTickets returns zero while the ticket database is not modelled.
        let reply = write_tls_ipc_request(&mut system, am, &[0x0008_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0008_0080, 0, 0]
        );

        // NeedsCleanup is false because Aceris has no pending AM import contexts.
        let reply = write_tls_ipc_request(&mut system, am, &[0x0013_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0013_0080, 0, 0]
        );

        // Azahar's QueryAvailableTitleDatabase implementation reports available.
        let reply = write_tls_ipc_request(&mut system, am, &[0x0019_0040, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0019_0080, 0, 1]
        );

        // Commands requiring the unimplemented installed-title catalogue remain explicit.
        let reply = write_tls_ipc_request(&mut system, am, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, RESULT_INVALID_COMMAND]
        );
        assert_eq!(
            system.unhandled_requests(),
            vec!["am:u command 0x00010040".to_string()]
        );
    }

    #[test]
    fn apt_answers_check_new_3ds_and_applet_utility_and_fs_control_archive_writes_timestamp() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"APT:U");
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(read_tls_ipc_response(&mut system, reply, 2)[1], 0);
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0102_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0102_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(
            &mut system,
            apt,
            &[0x004B_00C2, 7, 4, 1, (4 << 14) | 0x402, 0x0800_9410],
        );
        run_one_ipc_svc(&mut system);
        // The utility reply now carries the output static buffer as well.
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x004B_0082, 0]
        );

        // ControlArchive action 1 (timestamp) zero-fills the 8-byte output.
        let fs = open_hle_service(&mut system, b"fs:USER");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &[0xAA; 8])
            .unwrap();
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x080D_0144,
                3,
                1,
                1,
                0xC,
                8,
                (0xC << 4) | 10,
                scratch + 0x80,
                (8 << 4) | 12,
                scratch,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x080D_0040, 0]
        );
        let mut out = [0xFFu8; 8];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(scratch, &mut out)
            .unwrap();
        assert_eq!(out, [0; 8]);
    }

    #[test]
    fn apt_deliver_arg_capture_info_and_applet_utility_use_static_buffers() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"APT:U");
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        let _ = read_tls_ipc_response(&mut system, reply, 2);
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();
        let (input, receive0, receive1) = (tls + 0x400, tls + 0x500, tls + 0x600);
        fn session(system: &mut System) -> &mut crate::loader::ncsd::session::Arm11ProcessSession {
            system.ncsd_session.as_mut().unwrap()
        }
        session(&mut system)
            .write_memory_bytes(input, &[1, 2, 3, 4, 9, 9, 9, 9])
            .unwrap();
        write_tls_static_buffer(&mut system, 0, 0x100, receive0);
        write_tls_static_buffer(&mut system, 1, 0x100, receive1);

        // SendDeliverArg(param 4 bytes, hmac 4 bytes) then ReceiveDeliverArg.
        let reply = write_tls_ipc_request(
            &mut system,
            apt,
            &[
                0x0034_0084,
                4,
                4,
                (4 << 14) | 2,
                input,
                (4 << 14) | (1 << 10) | 2,
                input + 4,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0034_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0035_0080, 4, 4]);
        run_one_ipc_svc(&mut system);
        let words = read_tls_ipc_response(&mut system, reply, 9);
        assert_eq!((words[0], words[1], words[4]), (0x0035_0104, 0, 1));
        let mut out = [0u8; 4];
        session(&mut system)
            .read_memory_bytes(receive0, &mut out)
            .unwrap();
        assert_eq!(out, [1, 2, 3, 4]);
        session(&mut system)
            .read_memory_bytes(receive1, &mut out)
            .unwrap();
        assert_eq!(out, [9, 9, 9, 9]);

        // SendCaptureBufferInfo then ReceiveCaptureBufferInfo(size 8).
        let reply =
            write_tls_ipc_request(&mut system, apt, &[0x0040_0042, 4, (4 << 14) | 2, input]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0040_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0041_0040, 8]);
        run_one_ipc_svc(&mut system);
        let words = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!((words[0], words[1], words[2]), (0x0041_0082, 0, 4));

        // AppletUtility 6 (TryLockTransition) writes a true byte.
        session(&mut system)
            .write_memory_bytes(receive0, &[0; 4])
            .unwrap();
        let reply = write_tls_ipc_request(
            &mut system,
            apt,
            &[0x004B_00C2, 6, 4, 1, (4 << 14) | (1 << 10) | 2, input],
        );
        run_one_ipc_svc(&mut system);
        let words = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!((words[0], words[1], words[2]), (0x004B_0082, 0, 0));
        session(&mut system)
            .read_memory_bytes(receive0, &mut out)
            .unwrap();
        assert_eq!(out[0], 1);

        // IsTitleAllowed and the application-jump pair.
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0105_00C0, 0, 0, 2]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0105_0080, 0, 1]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0033_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(read_tls_ipc_response(&mut system, reply, 2)[1], 0);
    }

    #[test]
    fn apt_u_initializes_with_lock_and_events_and_gates_enable_on_initialize() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(7)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"apt:U");

        // Enable before Initialize is refused.
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0003_0040]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0003_0040, RESULT_INVALID_HANDLE]
        );

        let reply = write_tls_ipc_request(&mut system, apt, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        let lock = read_tls_ipc_response(&mut system, reply, 6);
        assert_eq!(&lock[..5], &[0x0001_00C2, 0, 0, 0, 0]);
        assert_ne!(lock[5], 0);

        let reply = write_tls_ipc_request(&mut system, apt, &[0x0002_0080, 0x300, 0]);
        run_one_ipc_svc(&mut system);
        let init = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(&init[..3], &[0x0002_0043, 0, 0x0400_0000]);
        assert_ne!(init[3], 0);
        assert_ne!(init[4], 0);
        assert_ne!(init[3], init[4]);

        let reply = write_tls_ipc_request(&mut system, apt, &[0x0003_0040]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0003_0040, 0]
        );

        let reply = write_tls_ipc_request(&mut system, apt, &[0x000B_0040]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000B_0080, 0, 0]
        );
    }

    #[test]
    fn fs_user_serves_the_application_romfs_region_through_file_sessions() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(8)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let region: Vec<u8> = (0u8..200).collect();
        system.attach_romfs(crate::fs::RomFsRegion::new(
            Box::new(std::io::Cursor::new(region)),
            200,
        ));
        let fs = open_hle_service(&mut system, b"fs:USER");
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();

        // FS:USER Initialize passes the current process pseudo-handle.
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x0801_0002,
                0,
                crate::loader::ncsd::session::kernel::CURRENT_PROCESS_HANDLE,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0801_0040, 0]
        );

        // OpenFileDirectly(RomFS, empty archive path, empty file path, read).
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x0803_0204,
                0,
                3,
                1,
                1,
                1,
                1,
                1,
                0,
                (1 << 14) | 0x802,
                tls + 0x300,
                (1 << 14) | 2,
                tls + 0x310,
            ],
        );
        run_one_ipc_svc(&mut system);
        let opened = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&opened[..3], &[0x0803_0042, 0, 0x10]);
        let file = opened[3];

        let reply = write_tls_ipc_request(&mut system, file, &[0x0804_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 4),
            [0x0804_0102, 0, 200, 0]
        );

        // Read 8 bytes at offset 10 into a guest buffer.
        let destination = tls + 0x400;
        let reply = write_tls_ipc_request(
            &mut system,
            file,
            &[0x0802_00C2, 10, 0, 8, (8 << 4) | 12, destination],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0802_0082, 0, 8]
        );
        let session = system.ncsd_session.as_mut().unwrap();
        let mut bytes = [0u8; 8];
        session.read_memory_bytes(destination, &mut bytes).unwrap();
        assert_eq!(bytes, [10, 11, 12, 13, 14, 15, 16, 17]);

        // A read crossing the end is truncated.
        let reply = write_tls_ipc_request(
            &mut system,
            file,
            &[0x0802_00C2, 196, 0, 16, (16 << 4) | 12, destination],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0802_0082, 0, 4]
        );
    }

    #[test]
    fn load_ncsd_with_key_store_keeps_nocrypto_boot_keyless() {
        let image = ipc_svc_ncsd_cartridge_fixture(1);
        let mut system = System::new();
        let key_store = ncch::key_store::NcchKeyStore::default();

        assert_eq!(
            system
                .load_ncsd_with_key_store(std::io::Cursor::new(image.clone()), &key_store,)
                .unwrap(),
            ImageFormat::Ncsd
        );
        assert!(system.ncsd_session.is_some());
        assert!(
            !system
                .attach_ncsd_romfs_with_key_store(std::io::Cursor::new(image), &key_store,)
                .unwrap()
        );
        assert!(system.romfs.is_none());
    }

    #[test]
    fn encrypted_ncsd_key_store_path_fails_clearly_when_key_x_is_missing() {
        let mut image = ipc_svc_ncsd_cartridge_fixture(1);
        // Clear NCCH flag byte 7's NoCrypto bit in partition zero.
        image[0x4000 + 0x18F] &= !0x04;
        let mut system = System::new();
        let error = system
            .load_ncsd_with_key_store(
                std::io::Cursor::new(image),
                &ncch::key_store::NcchKeyStore::default(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("KeyX"));
        assert!(system.ncsd_session.is_none());
    }

    #[test]
    fn attach_ncsd_romfs_reports_missing_region_without_serving_a_romfs() {
        let mut system = System::new();
        let image = ipc_svc_ncsd_cartridge_fixture(1);
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(image.clone()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        assert!(
            !system
                .attach_ncsd_romfs(std::io::Cursor::new(image))
                .unwrap()
        );
        assert!(system.romfs.is_none());
    }

    #[test]
    fn fs_user_rejects_other_archives_and_write_access() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(4)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system.attach_romfs(crate::fs::RomFsRegion::new(
            Box::new(std::io::Cursor::new(vec![0u8; 16])),
            16,
        ));
        let fs = open_hle_service(&mut system, b"fs:USER");
        let words = |archive: u32, flags: u32| {
            [
                0x0803_0204,
                0,
                archive,
                1,
                1,
                1,
                1,
                flags,
                0,
                0x802,
                0,
                2,
                0,
            ]
        };
        // SDMC archive (9) requires a configured host storage root.
        let reply = write_tls_ipc_request(&mut system, fs, &words(9, 1));
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0803_0040, 0xC880_4478]
        );
        // The RomFS is read-only.
        let reply = write_tls_ipc_request(&mut system, fs, &words(3, 3));
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0803_0040, 0xC880_4478]
        );
    }

    #[test]
    fn ldr_ro_initializes_loads_and_unloads_a_cro() {
        use crate::loader::ncsd::process::SharedMemoryBacking;
        use crate::services::cro::tests::{build_crs, build_lib};
        use crate::services::ldr::*;
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let System {
            ncsd_session, ldr, ..
        } = &mut system;
        let session = ncsd_session.as_mut().unwrap();
        let mut put = |address: u32, bytes: &[u8]| {
            let mut padded = bytes.to_vec();
            padded.resize(0x1000, 0);
            let backing = SharedMemoryBacking::zeroed(0x1000).unwrap();
            backing.write_bytes(0, &padded);
            session.map_hle_shared_backing(address, backing, 3).unwrap();
        };
        put(0x0800_0000, &build_crs());
        put(0x0800_1000, &build_lib());
        put(0x0800_2000, &[]);

        assert_eq!(
            ldr.handle(session, 4, &[0; 12]).unwrap()[1],
            ERROR_NOT_INITIALIZED
        );
        let init = [0x0800_0000, 0x1000, 0x0200_0000, 0x20, 0xFFFF_8001];
        assert_eq!(ldr.handle(session, 1, &init).unwrap(), [0x0001_0040, 0]);
        assert_eq!(
            ldr.handle(session, 1, &init).unwrap()[1],
            ERROR_ALREADY_INITIALIZED
        );

        let load = [
            0x0800_1000,
            0x0201_0000,
            0x1000,
            0x0800_2000,
            0,
            0x1000,
            0,
            0,
            1,
            0,
            0,
            0xFFFF_8001,
        ];
        assert_eq!(
            ldr.handle(session, 4, &load).unwrap(),
            [0x0004_0080, 0, 0x1000]
        );
        let code = 0x0201_0000 + 0x138;
        assert_eq!(session.read_memory_u32(code).unwrap(), code + 0x10);
        assert!(session.address_space().is_executable_address(code));
        // The caller's original buffer is not modified by the rebase.
        assert_eq!(session.read_memory_u32(0x0800_1000 + 0x138).unwrap(), 0);

        let mut bad = load;
        bad[1] = 0x0201_0010;
        assert_eq!(
            ldr.handle(session, 4, &bad).unwrap()[1],
            ERROR_MISALIGNED_ADDRESS
        );
        bad[1] = 0;
        assert_eq!(
            ldr.handle(session, 4, &bad).unwrap()[1],
            crate::services::cro::ERROR_ILLEGAL_ADDRESS
        );

        let unload = [0x0201_0000, 0, 0x0800_1000, 0x20, 0xFFFF_8001];
        assert_eq!(ldr.handle(session, 5, &unload).unwrap()[1], 0);
        assert!(!session.address_space().is_readable_range(0x0201_0000, 4));
        assert_eq!(
            ldr.handle(session, 5, &unload).unwrap()[1],
            ERROR_NOT_LOADED
        );
        assert_eq!(ldr.handle(session, 8, &[0x0800_0000]).unwrap()[1], 0);
    }

    #[test]
    fn nfc_u_runs_its_lifecycle_and_never_reports_a_tag() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let nfc = open_hle_service(&mut system, b"nfc:u");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, nfc, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(call(&mut system, &[0x000D_0000], 3), [0x000D_0080, 0, 0]);
        assert_eq!(call(&mut system, &[0x0001_0040, 1], 2), [0x0001_0040, 0]);
        assert_eq!(
            call(&mut system, &[0x0001_0040, 1], 2),
            [0x0001_0040, 0xC8A1_7600]
        );
        assert_eq!(call(&mut system, &[0x0005_0040, 0], 2), [0x0005_0040, 0]);
        assert_eq!(call(&mut system, &[0x000D_0000], 3), [0x000D_0080, 0, 2]);
        assert_eq!(
            call(&mut system, &[0x0011_0000], 2),
            [0x0011_0300, 0xC8A1_7600]
        );
        assert_eq!(call(&mut system, &[0x0002_0040, 1], 2), [0x0002_0040, 0]);
    }

    #[test]
    fn cam_u_delivers_a_black_frame_and_signals_the_receive_event() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let cam = open_hle_service(&mut system, b"cam:u");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, cam, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(call(&mut system, &[0x0039_0000], 2), [0x0039_0040, 0]);
        assert_eq!(
            call(&mut system, &[0x000D_0080, 640, 480], 3),
            [0x000D_0080, 0, 2560]
        );
        let reply = call(
            &mut system,
            &[0x0007_0102, scratch, 1, 16, 16, 0x20, 0xFFFF_8001],
            4,
        );
        assert_eq!(&reply[..3], &[0x0007_0042, 0, 0]);
        let mut frame = [0u8; 16];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(scratch, &mut frame)
            .unwrap();
        assert_eq!(
            frame,
            [
                16, 128, 16, 128, 16, 128, 16, 128, 16, 128, 16, 128, 16, 128, 16, 128
            ]
        );
        assert_eq!(call(&mut system, &[0x0008_0040, 1], 3), [0x0008_0080, 0, 1]);
    }

    #[test]
    fn soc_u_initializes_but_never_creates_sockets() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let soc = open_hle_service(&mut system, b"soc:U");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, soc, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(
            call(&mut system, &[0x0002_00C2, 2, 1, 0, 0x20, 0], 3),
            [0x0002_0080, 0xD8E0_7006, 0]
        );
        assert_eq!(
            call(&mut system, &[0x0001_0044, 0x1000, 0x20, 0, 0, 0], 2),
            [0x0001_0040, 0]
        );
        assert_eq!(
            call(&mut system, &[0x0002_00C2, 2, 1, 0, 0x20, 0], 3),
            [0x0002_0080, 0, (-38i32) as u32]
        );
        assert_eq!(call(&mut system, &[0x0019_0000], 2), [0x0019_0040, 0]);
    }

    #[test]
    fn boss_u_reports_no_new_content_and_keeps_the_optout_flag() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let boss = open_hle_service(&mut system, b"boss:U");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, boss, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(call(&mut system, &[0x0007_0000], 3), [0x0007_0080, 0, 0]);
        assert_eq!(call(&mut system, &[0x0009_0040, 1], 2), [0x0009_0040, 0]);
        assert_eq!(call(&mut system, &[0x000A_0000], 3), [0x000A_0080, 0, 1]);
    }

    #[test]
    fn act_u_accepts_initialize_and_account_info_queries() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let act = open_hle_service(&mut system, b"act:u");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, act, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(call(&mut system, &[0x0001_0040, 0], 2), [0x0001_0040, 0]);
        assert_eq!(call(&mut system, &[0x0006_0040, 0], 2), [0x0006_0040, 0]);
        assert_eq!(
            call(&mut system, &[0x0002_0040, (83 << 10) | 101], 3),
            [0x0002_0080, 0, 220_501]
        );
    }

    #[test]
    fn nim_u_reports_nothing_to_update_or_download() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let nim = open_hle_service(&mut system, b"nim:u");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, nim, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(call(&mut system, &[0x0004_0000], 2), [0x0004_0040, 0]);
        assert_eq!(call(&mut system, &[0x0009_0000], 3), [0x0009_0080, 0, 0]);
        assert_eq!(call(&mut system, &[0x0016_0000], 3), [0x0016_0080, 0, 0]);
        let progress = call(&mut system, &[0x0002_0000], 14);
        assert_eq!(progress[..2], [0x0002_0340, 0]);
        let menu = call(&mut system, &[0x0005_0000], 4);
        assert_eq!(menu[..3], [0x0005_0042, 0, 0]);
        assert_ne!(menu[3], 0);
    }

    #[test]
    fn ir_user_initializes_its_header_and_never_connects_a_device() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let memory = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_memory_block(0x1000, 3, 3)
            .unwrap();
        let backing = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .memory_block_backing(memory)
            .unwrap();
        let ir = open_hle_service(&mut system, b"ir:USER");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, ir, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(
            call(
                &mut system,
                &[0x0018_0182, 0x1000, 0x100, 1, 0x100, 1, 4, 0, memory],
                2
            ),
            [0x0018_0040, 0]
        );
        let mut header = [0u8; 16];
        assert!(backing.read_bytes(0, &mut header));
        assert_eq!(header[14], 1, "initialized flag");
        assert_eq!(call(&mut system, &[0x0006_0040, 1], 2), [0x0006_0040, 0]);
        assert!(backing.read_bytes(0, &mut header));
        assert_eq!((header[8], header[9], header[12]), (1, 2, 0));
        let event = call(&mut system, &[0x000C_0000], 4);
        assert_eq!(event[..3], [0x000C_0042, 0, 0]);
        assert_ne!(event[3], 0);

        // SendIrNop validates its static buffer but reports the disconnected
        // device state; it must not fabricate a successful transmission.
        assert_eq!(
            call(
                &mut system,
                &[0x000D_00C2, 0, 0, 0, 0x0000_0002, 0],
                2
            ),
            [0x000D_0040, RESULT_IR_INVALID_STATE]
        );
        // The offline receive queue contains no packets: zero is a no-op,
        // while a positive release count reports the upstream NoData result.
        assert_eq!(
            call(&mut system, &[0x0019_0040, 0], 2),
            [0x0019_0040, 0]
        );
        assert_eq!(
            call(&mut system, &[0x0019_0040, 1], 2),
            [0x0019_0040, RESULT_IR_NO_DATA]
        );
    }

    #[test]
    fn news_u_accepts_and_discards_notifications() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture_with_services(
                    &vec![0xEF00_0032; 30],
                    &[b"news:u"],
                )),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let news = open_hle_service(&mut system, b"news:u");
        let reply = write_tls_ipc_request(&mut system, news, &[0x0001_00C0, 0, 0, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, 0]
        );
    }

    #[test]
    fn ir_rst_hands_out_an_idle_shared_memory_block() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ir = open_hle_service(&mut system, b"ir:rst");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, ir, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        let first = call(&mut system, &[0x0001_0000], 5);
        assert_eq!(first[..3], [0x0001_0043, 0, 0x0400_0000]);
        assert_ne!(first[3], 0);
        assert_ne!(first[4], 0);
        let second = call(&mut system, &[0x0001_0000], 5);
        assert_eq!(first, second, "handles are stable across calls");
        assert_eq!(
            call(&mut system, &[0x0002_0080, 10, 0], 2),
            [0x0002_0040, 0]
        );
        assert_eq!(call(&mut system, &[0x0003_0000], 2), [0x0003_0040, 0]);
    }

    #[test]
    fn ir_rst_publishes_zl_zr_and_the_c_stick_after_initialize() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ir = open_hle_service(&mut system, b"ir:rst");
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, ir, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        call(&mut system, &[0x0001_0000], 5);
        system.input.press(crate::input::pad::ZL);
        system.input.set_c_stick(0, 200);
        // Before Initialize the ring stays untouched.
        system.update_ir_rst().unwrap();
        assert!(
            system
                .ir_rst
                .as_ref()
                .unwrap()
                .memory
                .image()
                .iter()
                .all(|b| *b == 0)
        );

        call(&mut system, &[0x0002_0080, 10, 0], 2);
        system.update_ir_rst().unwrap();
        let image = system.ir_rst.as_ref().unwrap().memory.image().to_vec();
        let state = u32::from_le_bytes(image[0x18..0x1C].try_into().unwrap());
        assert_eq!(state, (1 << 14) | (1 << 26), "ZL and C-stick up");
        assert_eq!(
            i16::from_le_bytes(image[0x26..0x28].try_into().unwrap()),
            0x9C
        );

        call(&mut system, &[0x0003_0000], 2);
        system.input.release(crate::input::pad::ZL);
        system.update_ir_rst().unwrap();
        let after = system.ir_rst.as_ref().unwrap().memory.image().to_vec();
        assert_eq!(after, image, "Shutdown stops further updates");
    }

    #[test]
    fn y2r_converts_a_guest_frame_and_signals_the_transfer_end_event() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(30)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let y2r = open_hle_service(&mut system, b"y2r:u");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        // 8x1 YUYV line: white pixels.
        let packed: Vec<u8> = (0..4).flat_map(|_| [255u8, 128, 255, 128]).collect();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &packed)
            .unwrap();
        let output = scratch + 0x40;
        let call = |system: &mut System, request: &[u32], words: usize| {
            let reply = write_tls_ipc_request(system, y2r, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        // Package: YUYV batch in, RGB565 out, linear, 8 x 1, BT.601, alpha 0xFF.
        assert_eq!(
            call(
                &mut system,
                &[
                    0x0029_01C0,
                    0x0000_0304,
                    0x0001_0008,
                    0x00FF_0000,
                    0,
                    0,
                    0,
                    0
                ],
                2
            ),
            [0x0029_0040, 0]
        );
        assert_eq!(call(&mut system, &[0x0004_0000], 3), [0x0004_0080, 0, 3]);
        let event = call(&mut system, &[0x000F_0000], 4);
        assert_eq!(&event[..3], &[0x000F_0042, 0, 0]);
        assert_eq!(
            call(
                &mut system,
                &[0x0013_0102, scratch, 16, 16, 0, 0, 0xFFFF_8001],
                2
            ),
            [0x0013_0040, 0]
        );
        assert_eq!(
            call(
                &mut system,
                &[0x0018_0102, output, 16, 16, 0, 0, 0xFFFF_8001],
                2
            ),
            [0x0018_0040, 0]
        );
        assert_eq!(call(&mut system, &[0x0026_0000], 2), [0x0026_0040, 0]);
        assert_eq!(call(&mut system, &[0x0019_0000], 3), [0x0019_0080, 0, 1]);
        let mut bytes = [0u8; 16];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(output, &mut bytes)
            .unwrap();
        assert!(bytes.iter().all(|byte| *byte == 0xFF), "{bytes:02X?}");
        assert_eq!(system.y2r.conversions, 1);
        assert!(
            system.unhandled_requests().is_empty(),
            "{:?}",
            system.unhandled_requests()
        );
    }

    #[test]
    fn offline_network_services_answer_coherently() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(40)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let ask = |system: &mut System, service: &[u8], request: &[u32], words: usize| {
            let handle = open_hle_service(system, service);
            let reply = write_tls_ipc_request(system, handle, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };

        // ac: ConnectAsync completes at once (event signalled) and fails.
        let event = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
            .unwrap();
        let connect = [
            0x0004_0006,
            0x20,
            0,
            0,
            event,
            (0x200 << 14) | (1 << 10) | 2,
            scratch,
        ];
        assert_eq!(ask(&mut system, b"ac:u", &connect, 2), [0x0004_0040, 0]);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(event),
            Some(true)
        );
        assert_eq!(
            ask(&mut system, b"ac:u", &[0x0005_0002, 0x20, 0], 2),
            [0x0005_0040, RESULT_AC_NOT_CONNECTED]
        );
        assert_eq!(
            ask(&mut system, b"ac:u", &[0x000C_0000], 3),
            [0x000C_0080, 0, 0]
        );

        // frd: offline account whose screen name is the console user name.
        assert_eq!(
            ask(&mut system, b"frd:u", &[0x0001_0000], 3),
            [0x0001_0080, 0, 0]
        );
        let name = ask(&mut system, b"frd:u", &[0x0009_0000], 8);
        assert_eq!(name[0], 0x0009_01C0);
        assert_eq!(name[2], u32::from(b'A') | (u32::from(b'c') << 16));

        // ps:ps: random bytes fill the mapped buffer.
        assert_eq!(
            ask(
                &mut system,
                b"ps:ps",
                &[0x000D_0042, 16, (16 << 4) | 12, scratch],
                2
            ),
            [0x000D_0040, 0]
        );
        let mut random = [0u8; 16];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(scratch, &mut random)
            .unwrap();
        assert!(random.iter().any(|byte| *byte != 0));

        // mic: sampling is accepted; err:f reports land in the log.
        assert_eq!(
            ask(&mut system, b"mic:u", &[0x0008_0000], 3),
            [0x0008_0080, 0, 0]
        );
        assert_eq!(
            ask(
                &mut system,
                b"err:f",
                &[
                    0x0001_0800,
                    3,
                    0xD900_1234,
                    0x0010_0000,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0
                ],
                2
            ),
            [0x0001_0040, 0]
        );
        let log = system.unhandled_requests();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("0xD9001234"));
    }

    #[test]
    fn fs_ptm_and_hid_answer_boot_time_queries() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(24)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ask = |system: &mut System, service: &[u8], request: &[u32], words: usize| {
            let handle = open_hle_service(system, service);
            let reply = write_tls_ipc_request(system, handle, request);
            run_one_ipc_svc(system);
            read_tls_ipc_response(system, reply, words)
        };
        assert_eq!(
            ask(&mut system, b"fs:USER", &[0x0813_0000], 3),
            [0x0813_0080, 0, 0]
        );
        assert_eq!(
            ask(&mut system, b"fs:USER", &[0x0821_0000], 3),
            [0x0821_0080, 0, 1]
        );
        assert_eq!(
            ask(&mut system, b"fs:USER", &[0x0862_0040, 7], 2),
            [0x0862_0040, 0]
        );
        assert_eq!(
            ask(&mut system, b"fs:USER", &[0x0863_0000], 3),
            [0x0863_0080, 0, 7]
        );
        assert_eq!(
            ask(&mut system, b"fs:USER", &[0x086F_0040, 0], 6),
            [0x086F_0140, 0, 0, 0, 0, 0]
        );
        let launch = ask(&mut system, b"fs:USER", &[0x082F_0040, 0], 6);
        assert_eq!(&launch[..2], &[0x082F_0140, 0]);
        assert_eq!(launch[4], 2, "launched from a game card");
        assert_eq!(
            ask(&mut system, b"ptm:u", &[0x000C_0000], 3),
            [0x000C_0080, 0, 0]
        );
        assert_eq!(
            ask(&mut system, b"ptm:u", &[0x0003_0000], 4),
            [0x0003_00C0, 0, 0, 0]
        );
        let time = ask(&mut system, b"ptm:gets", &[0x0401_0000], 4);
        assert_eq!(time[..2], [0x0401_00C0, 0]);
        let milliseconds = u64::from(time[2]) | u64::from(time[3]) << 32;
        // Any real clock is after 2020 (about 6.3e11 ms since 2000).
        assert!(milliseconds > 630_000_000_000, "{milliseconds}");
        for name in [&b"ptm:gets"[..], &b"ptm:play"[..]] {
            assert_eq!(
                ask(&mut system, name, &[0x0007_0000], 3),
                [0x0007_0080, 0, 5],
                "{name:?} reports a full battery"
            );
        }
        assert_eq!(
            ask(&mut system, b"hid:USER", &[0x0017_0000], 3),
            [0x0017_0080, 0, 0x3F]
        );
        assert!(
            system.unhandled_requests().is_empty(),
            "{:?}",
            system.unhandled_requests()
        );
    }

    #[test]
    fn fs_user_extdata_must_be_created_and_is_keyed_by_its_id() {
        let root = std::env::temp_dir().join(format!("aceris-extdata-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(17)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system.set_storage_root(&root);
        let fs = open_hle_service(&mut system, b"fs:USER");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        // Binary extdata path: media 1 (SD), extdata ID 0x0000_0000_0000_1234.
        let mut path = Vec::new();
        for word in [1u32, 0x1234, 0] {
            path.extend_from_slice(&word.to_le_bytes());
        }
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &path)
            .unwrap();
        let open_extdata = [0x080C_00C2, 6, 2, 12, (12 << 14) | 2, scratch];

        let reply = write_tls_ipc_request(&mut system, fs, &open_extdata);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x080C_0040, RESULT_FS_NOT_FOUND]
        );

        // CreateExtSaveData(info: media 1, id 0x1234; 2 dirs, 3 files, 0x10000 bytes).
        let create = [0x0851_0242, 1, 0x1234, 0, 0, 2, 3, 0x10000, 0, 0, 0, 0];
        let reply = write_tls_ipc_request(&mut system, fs, &create);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0851_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, fs, &create);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0851_0040, FS_RESULT_ALREADY_EXISTS]
        );

        let reply = write_tls_ipc_request(&mut system, fs, &open_extdata);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            &read_tls_ipc_response(&mut system, reply, 2),
            &[0x080C_00C0, 0]
        );
        assert!(root.join("extdata/01/00000000/00001234").is_dir());

        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[0x0845_00C2, 6, 2, 12, (12 << 14) | 2, scratch],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 6),
            [0x0845_0140, 0, 0x10000, 2, 3, 0]
        );

        let reply = write_tls_ipc_request(&mut system, fs, &[0x0814_0000]);
        run_one_ipc_svc(&mut system);
        let resource = read_tls_ipc_response(&mut system, reply, 6);
        assert_eq!(&resource[..3], &[0x0814_0140, 0, 0x200]);

        let reply = write_tls_ipc_request(&mut system, fs, &[0x0852_0100, 1, 0x1234, 0, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0852_0040, 0]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fs_user_save_data_files_round_trip_through_host_storage() {
        let root = std::env::temp_dir().join(format!("aceris-fs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(16)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system.set_storage_root(&root);
        let fs = open_hle_service(&mut system, b"fs:USER");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let path_descriptor = |size: u32| (size << 14) | 2;
        let put = |system: &mut System, address: u32, bytes: &[u8]| {
            system
                .ncsd_session
                .as_mut()
                .unwrap()
                .write_memory_bytes(address, bytes)
                .unwrap();
        };
        put(&mut system, scratch, b"/save.bin\0");
        put(&mut system, scratch + 0x100, b"ABCD");
        put(&mut system, scratch + 0x180, b"/\0");

        // Unformatted save data refuses to open, like a fresh cartridge.
        let open_save = [0x080C_00C2, 4, 1, 1, path_descriptor(1), scratch + 0x180];
        let reply = write_tls_ipc_request(&mut system, fs, &open_save);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x080C_0040, FS_RESULT_NOT_FORMATTED]
        );
        let get_format_info = [0x0845_00C2, 4, 1, 1, path_descriptor(1), scratch + 0x180];
        let reply = write_tls_ipc_request(&mut system, fs, &get_format_info);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2)[1],
            FS_RESULT_NOT_FORMATTED
        );

        // FormatSaveData(SaveData, empty path, 0x80 blocks, 4 dirs, 8 files,
        // buckets, duplicate data).
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x084C_0242,
                4,
                1,
                1,
                0x80,
                4,
                8,
                4,
                8,
                1,
                path_descriptor(1),
                scratch + 0x180,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x084C_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, fs, &get_format_info);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 6),
            [0x0845_0140, 0, 0x80 * 512, 4, 8, 1]
        );

        // OpenArchive(SaveData, empty path).
        let reply = write_tls_ipc_request(&mut system, fs, &open_save);
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&response[..2], &[0x080C_00C0, 0]);
        let (lo, hi) = (response[2], response[3]);

        // CreateFile(16 bytes) then OpenFile(read|write).
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x0808_0202,
                0,
                lo,
                hi,
                3,
                10,
                0,
                16,
                0,
                path_descriptor(10),
                scratch,
            ],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0808_0040, 0]
        );
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x0802_01C2,
                0,
                lo,
                hi,
                3,
                10,
                3,
                0,
                path_descriptor(10),
                scratch,
            ],
        );
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&response[..2], &[0x0802_0042, 0]);
        let file = response[3];

        // Write "ABCD" at offset 4, then read it back and check the size.
        let reply = write_tls_ipc_request(
            &mut system,
            file,
            &[0x0803_0102, 4, 0, 4, 0, (4 << 4) | 10, scratch + 0x100],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            &read_tls_ipc_response(&mut system, reply, 3)[..3],
            &[0x0803_0082, 0, 4]
        );
        let reply = write_tls_ipc_request(
            &mut system,
            file,
            &[0x0802_00C2, 4, 0, 4, (4 << 4) | 12, scratch + 0x140],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            &read_tls_ipc_response(&mut system, reply, 3)[..3],
            &[0x0802_0082, 0, 4]
        );
        let mut back = [0u8; 4];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(scratch + 0x140, &mut back)
            .unwrap();
        assert_eq!(&back, b"ABCD");
        let reply = write_tls_ipc_request(&mut system, file, &[0x0804_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 4),
            [0x0804_0102, 0, 16, 0]
        );
        let reply = write_tls_ipc_request(&mut system, file, &[0x0808_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0808_0040, 0]
        );
        assert_eq!(
            std::fs::read(root.join("savedata").join("save.bin")).unwrap()[4..8],
            *b"ABCD",
            "data reached the host file"
        );

        // OpenDirectory("/") lists the file with its size.
        let reply = write_tls_ipc_request(
            &mut system,
            fs,
            &[
                0x080B_0102,
                lo,
                hi,
                3,
                2,
                path_descriptor(2),
                scratch + 0x180,
            ],
        );
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&response[..2], &[0x080B_0042, 0]);
        let directory = response[3];
        let reply = write_tls_ipc_request(
            &mut system,
            directory,
            &[0x0801_0042, 4, ((0x228 * 4) << 4) | 12, scratch + 0x200],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            &read_tls_ipc_response(&mut system, reply, 3)[..3],
            &[0x0801_0082, 0, 1]
        );
        let mut entry = [0u8; 0x228];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(scratch + 0x200, &mut entry)
            .unwrap();
        let name: Vec<u16> = entry[..16]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(String::from_utf16(&name).unwrap(), "save.bin");
        assert_eq!(entry[0x21B], 0, "not a directory");
        assert_eq!(
            u64::from_le_bytes(entry[0x220..0x228].try_into().unwrap()),
            16
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stub_services_answer_and_unknown_requests_are_recorded() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(12)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ac = open_hle_service(&mut system, b"ac:u");
        let reply = write_tls_ipc_request(&mut system, ac, &[0x000D_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000D_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ac, &[0x0099_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0099_0040, RESULT_INVALID_COMMAND]
        );
        let lcd = open_hle_service(&mut system, b"gsp::Lcd");
        let reply = write_tls_ipc_request(&mut system, lcd, &[0x000B_0040, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x000B_0040, RESULT_INVALID_COMMAND]
        );

        let ptm = open_hle_service(&mut system, b"ptm:sysm");
        let reply = write_tls_ipc_request(&mut system, ptm, &[0x040A_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x040A_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ptm, &[0x0406_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0406_0040, RESULT_INVALID_COMMAND]
        );

        let unhandled = system.unhandled_requests();
        assert_eq!(
            unhandled,
            [
                "ac:u command 0x00990000".to_string(),
                "gsp::Lcd command 0x000B0040".to_string(),
                "ptm:sysm command 0x04060000".to_string(),
            ]
        );
    }

    #[test]
    fn ndm_u_tracks_exclusive_mode_daemon_suspension_and_intervals() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(32)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ndm = open_hle_service(&mut system, b"ndm:u");

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0003_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0003_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0004_0002]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0004_0040, 0]
        );
        assert!(system.ndm.daemon_lock_enabled);
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0005_0002]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0005_0040, 0]
        );
        assert!(!system.ndm.daemon_lock_enabled);

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0001_0042, 3]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0001_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0003_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0003_0080, 0, 3]
        );

        // Suspend daemons 0 and 3 (the default CEC/Friend daemons).
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0006_0040, 0x09]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0006_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x000D_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000D_0080, 0, 3]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x000E_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 4),
            [0x000E_00C0, 0, 1, 1]
        );

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0007_0040, 0x09]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0007_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x000D_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000D_0080, 0, 1]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0007_0040, 0x09]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0007_0040, RESULT_NDM_INVALID_STATE]
        );

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0010_0040, 7]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0010_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0011_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0011_0080, 0, 7]
        );

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0012_0040, 4]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0012_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0013_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0013_0080, 0, 4]
        );

        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0014_0040, 3]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0014_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0016_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0016_0080, 0, 3]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0015_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0016_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0016_0080, 0, 0x09]
        );

        // The ABI accepts a full-width mask and uses only its low four bits.
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0006_0040, u32::MAX]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0006_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x000D_0040, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000D_0080, 0, 3]
        );
        let reply = write_tls_ipc_request(&mut system, ndm, &[0x0007_0040, u32::MAX]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0007_0040, 0]
        );

        assert!(system.unhandled_requests().is_empty());
    }

    #[test]
    fn apt_library_applets_return_cancelled_and_boot_queries_answer() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(12)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"APT:U");
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0002_0080, 0x300, 0]);
        run_one_ipc_svc(&mut system);
        let resume = read_tls_ipc_response(&mut system, reply, 5)[4];
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();
        let (input, output) = (tls + 0x400, tls + 0x500);
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(input, &[9, 8, 7, 6])
            .unwrap();

        // StartLibraryApplet(software keyboard, 4 bytes, handle 0, input).
        let reply = write_tls_ipc_request(
            &mut system,
            apt,
            &[0x001E_0084, 0x401, 4, 0, 0, (4 << 14) | 2, input],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x001E_0040, 0]
        );
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(resume),
            Some(true)
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x000D_0080, 0x300, 4]);
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_u32(tls + 0x184, output)
            .unwrap();
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(response, [0x000D_0104, 0, 0x401, 12, 4]);
        let mut echoed = [0u8; 4];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(output, &mut echoed)
            .unwrap();
        assert_eq!(echoed, [9, 8, 7, 6]);
        assert!(
            system
                .unhandled_requests()
                .contains(&"APT library applet 0x401 (cancelled)".to_string())
        );

        let reply = write_tls_ipc_request(&mut system, apt, &[0x003E_0080, 0x300, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x003E_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0104_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0104_0080, 0, 1]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0006_0040, 0x999]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0006_0040, RESULT_APT_APPLET_NOT_FOUND]
        );
    }

    #[test]
    fn apt_get_shared_font_maps_the_user_font_or_reports_it_missing() {
        use crate::services::shared_font::{self, SHARED_FONT_ADDRESS};
        let root = std::env::temp_dir().join(format!("aceris-shared-font-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sysdata")).unwrap();

        let mut system = System::new();
        system.set_storage_root(&root);
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(12)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"APT:U");

        // No font yet: a clear error, recorded for the user.
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0044_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0044_0040, RESULT_APT_SHARED_FONT_MISSING]
        );
        assert!(
            system
                .unhandled_requests()
                .iter()
                .any(|entry| entry.starts_with("APT GetSharedFont: no shared font"))
        );

        // A compressed font in sysdata/ is decompressed, relocated and mapped.
        let font = shared_font::tests::synthetic_bcfnt();
        std::fs::write(
            root.join("sysdata/cbf_std.bcfnt.lz"),
            shared_font::tests::lz11_literals(&font),
        )
        .unwrap();
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0044_0000]);
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(&response[..4], &[0x0044_00C2, 0, SHARED_FONT_ADDRESS, 0]);
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(session.read_memory_u32(SHARED_FONT_ADDRESS).unwrap(), 2);
        let mut magic = [0u8; 4];
        session
            .read_memory_bytes(SHARED_FONT_ADDRESS + 0x80, &mut magic)
            .unwrap();
        assert_eq!(&magic, b"CFNU");
        assert_eq!(
            session
                .read_memory_u32(SHARED_FONT_ADDRESS + 0x80 + 0x14 + 0x10)
                .unwrap(),
            SHARED_FONT_ADDRESS + 0x80 + 0x48
        );
        // The guest maps the returned handle at the returned address.
        session
            .map_memory_block(response[4], SHARED_FONT_ADDRESS, 1, 0x1000_0000)
            .unwrap();
        // Later calls hand out the same block.
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0044_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(read_tls_ipc_response(&mut system, reply, 5)[4], response[4]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_memory_reports_firmware_and_shared_page_clock_alternates_slots() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(
            session.read_memory_u32(CONFIG_MEMORY_BASE).unwrap() >> 8,
            0x02_3A00
        );
        assert_eq!(
            session.read_memory_u32(CONFIG_MEMORY_BASE + 0x60).unwrap() >> 8,
            0x02_3A00
        );
        assert_eq!(
            session.read_memory_u32(SHARED_PAGE_BASE + 4).unwrap() & 0xFF,
            1
        );

        let read_clock = |system: &mut System| {
            let session = system.ncsd_session.as_mut().unwrap();
            let selector = session.read_memory_u32(SHARED_PAGE_BASE).unwrap();
            let slot = SHARED_PAGE_BASE + 0x20 + selector * 0x20;
            let low = session.read_memory_u32(slot).unwrap();
            let high = session.read_memory_u32(slot + 4).unwrap();
            (selector, u64::from(low) | (u64::from(high) << 32))
        };
        system.update_shared_page();
        let (first_slot, first_ms) = read_clock(&mut system);
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .advance_time(250_000_000);
        system.set_3d_slider(0.5);
        system.update_shared_page();
        let (second_slot, second_ms) = read_clock(&mut system);
        assert_ne!(first_slot, second_slot);
        assert!(second_ms >= first_ms + 249 && second_ms <= first_ms + 251);
        // After 2020-01-01 (3786825600 s since 1900).
        assert!(first_ms > 3_786_825_600_000);
        let session = system.ncsd_session.as_mut().unwrap();
        assert_eq!(
            f32::from_bits(session.read_memory_u32(SHARED_PAGE_BASE + 0x80).unwrap()),
            0.5
        );
    }

    #[test]
    fn frames_wake_sleeping_threads_at_their_deadlines_inside_the_frame() {
        // loop: r0:r1 = 0x100000 ns (~1.05 ms); r4 += 1; svcSleepThread; b loop
        let program = [
            0xE3A0_0601,
            0xE3A0_1000,
            0xE284_4001,
            0xEF00_000A,
            0xEAFF_FFFA,
        ];
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture_with_services(
                    &program,
                    &[],
                )),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let start_tick = system.ncsd_session.as_ref().unwrap().system_tick();
        let report = system.run_frame_with_budget(100_000).unwrap();
        // 16.67 ms / 1.05 ms per sleep = 15-16 loop iterations of 5 instructions.
        assert!(
            (70..=90).contains(&report.instructions_executed),
            "{} instructions",
            report.instructions_executed
        );
        // The frame still lasts exactly one nominal frame of virtual time.
        let ticks = system.ncsd_session.as_ref().unwrap().system_tick() - start_tick;
        let expected = ARM11_TICKS_PER_SECOND * NOMINAL_FRAME_DURATION_NS / 1_000_000_000;
        assert!(ticks.abs_diff(expected) <= 1, "{ticks} ticks");
    }

    #[test]
    fn apt_u_delivers_a_wakeup_then_parameters_and_ptm_reports_defaults() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(10)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let apt = open_hle_service(&mut system, b"apt:U");
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0002_0080, 0x300, 0]);
        run_one_ipc_svc(&mut system);
        let init = read_tls_ipc_response(&mut system, reply, 5);
        let resume = init[4];
        let reply = write_tls_ipc_request(&mut system, apt, &[0x0003_0040]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0003_0040, 0]
        );
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(resume),
            Some(true)
        );

        // Glance keeps the Wakeup pending; Receive consumes it.
        let reply = write_tls_ipc_request(&mut system, apt, &[0x000E_0080, 0x300, 0x100]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 9),
            [0x000E_0104, 0, 0x101, 1, 0, 0, 0, 2, 0]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x000D_0080, 0x300, 0x100]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 9),
            [0x000D_0104, 0, 0x101, 1, 0, 0x10, 0, 2, 0]
        );
        let reply = write_tls_ipc_request(&mut system, apt, &[0x000D_0080, 0x300, 0x100]);
        run_one_ipc_svc(&mut system);
        assert_eq!(read_tls_ipc_response(&mut system, reply, 5)[3], 0);

        // A parameter with data is written to the guest's static-buffer pointer.
        system.apt.as_mut().unwrap().pending_parameter = Some(AptParameter {
            sender_app_id: 0x101,
            command: 2,
            data: vec![1, 2, 3, 4],
        });
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();
        let destination = tls + 0x500;
        let reply = write_tls_ipc_request(&mut system, apt, &[0x000D_0080, 0x300, 0x100]);
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_u32(tls + 0x184, destination)
            .unwrap();
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 9);
        assert_eq!(&response[..5], &[0x000D_0104, 0, 0x101, 2, 4]);
        assert_eq!(response[7], (4 << 14) | 2);
        let mut bytes = [0u8; 4];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(destination, &mut bytes)
            .unwrap();
        assert_eq!(bytes, [1, 2, 3, 4]);

        let ptm = open_hle_service(&mut system, b"ptm:u");
        let reply = write_tls_ipc_request(&mut system, ptm, &[0x0005_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0005_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(&mut system, ptm, &[0x0007_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0007_0080, 0, 5]
        );
    }

    #[test]
    fn dsp_handshake_accepts_opaque_component_without_mapping_firmware_or_signaling_semaphore() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");
        assert!(system.unhandled_requests().is_empty());

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0016_0000]);
        run_one_ipc_svc(&mut system);
        let semaphore = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&semaphore[..3], &[0x0016_0042, 0, 0]);
        let event = semaphore[3];
        assert_ne!(event, 0);

        // The DSP is powered off before initialization, even before a component is loaded.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0001_0080, 0, 1]
        );

        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let firmware = dsp_component_fixture();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &firmware)
            .unwrap();
        let size = firmware.len() as u32;
        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x0011_00C2, size, 0xFF, 0xFF, (size << 4) | 10, scratch],
        );
        run_one_ipc_svc(&mut system);
        let loaded = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(&loaded[..3], &[0x0011_0082, 0, 1]);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(event),
            Some(false), // HLE LoadComponent does not execute DSP firmware or signal its semaphore.
        );
        assert!(system.dsp.component_loaded);

        // DSP HLE accepts the component but does not load firmware code into
        // DSP RAM. The backing remains untouched until guest audio structures
        // are written through the documented shared-memory protocol.
        let mut guest_program = [0xFFu8; 8];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(crate::dsp::DSP_RAM_GUEST_BASE + 0x40, &mut guest_program)
            .unwrap();
        assert_eq!(guest_program, [0; 8]);

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0001_0080, 0, 1]
        );

        // RegisterInterruptEvents(interrupt 2, channel 0, handle) is recorded.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, 0, 0, event]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, 0]
        );
        let transferred_event = system.dsp.interrupt_events[0].2;
        assert_ne!(transferred_event, event);
        assert_eq!(system.dsp.interrupt_events, vec![(2, 0, transferred_event)]);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(transferred_event),
            Some(false)
        );

        // Nothing was written to pipe 2 yet, so it is empty.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x000F_0080, 2, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000F_0080, 0, 0]
        );

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0012_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0012_0040, 0]
        );
        assert!(!system.dsp.component_loaded);

        // DSP word addresses convert to guest addresses inside DSP RAM.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x000C_0040, 0xBFFF]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000C_0080, 0, 0x1FF5_7FFE]
        );
    }

    #[test]
    fn dsp_interrupt_registration_enforces_hardware_event_slots_and_ranges() {
        use crate::loader::ncsd::session::kernel::EventResetType;

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");

        let mut handles = Vec::new();
        for channel in 0..6 {
            let handle = system
                .ncsd_session
                .as_mut()
                .unwrap()
                .create_event_handle(EventResetType::OneShot)
                .unwrap();
            handles.push(handle);
            let reply =
                write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, channel, 0, handle]);
            run_one_ipc_svc(&mut system);
            assert_eq!(
                read_tls_ipc_response(&mut system, reply, 2),
                [0x0015_0040, 0]
            );
        }
        assert_eq!(system.dsp.interrupt_events.len(), 6);

        let seventh = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_event_handle(EventResetType::OneShot)
            .unwrap();
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, 6, 0, seventh]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, RESULT_DSP_TOO_MANY_EVENTS]
        );
        assert_eq!(system.dsp.interrupt_events.len(), 6);

        // A null event unregisters a slot, after which another registration fits.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, 0, 0, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, 0]
        );
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, 6, 0, seventh]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, 0]
        );
        assert_eq!(system.dsp.interrupt_events.len(), 6);

        for (interrupt, channel) in [(3, 0), (2, 8)] {
            let reply =
                write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, interrupt, channel, 0, 0]);
            run_one_ipc_svc(&mut system);
            assert_eq!(
                read_tls_ipc_response(&mut system, reply, 2),
                [0x0015_0040, RESULT_INVALID_ENUM]
            );
        }
        assert_eq!(system.dsp.interrupt_events.len(), 6);
        assert_eq!(handles.len(), 6);
    }

    #[test]
    fn dsp_ipc_sleep_and_wakeup_signal_pipe_and_zero_interrupts() {
        use crate::loader::ncsd::session::kernel::EventResetType;

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let descriptor = (4 << 14) | (1 << 10) | 2;

        let register = |system: &mut System, interrupt, channel| {
            let event = system
                .ncsd_session
                .as_mut()
                .unwrap()
                .create_event_handle(EventResetType::OneShot)
                .unwrap();
            let reply =
                write_tls_ipc_request(system, dsp, &[0x0015_0082, interrupt, channel, 0, event]);
            run_one_ipc_svc(system);
            assert_eq!(read_tls_ipc_response(system, reply, 2), [0x0015_0040, 0]);
            event
        };

        let write_pipe = |system: &mut System, command: u8| {
            let original = [command, 0xA5, 0x5A, 0xC3];
            system
                .ncsd_session
                .as_mut()
                .unwrap()
                .write_memory_bytes(scratch, &original)
                .unwrap();
            // Azahar forwards the full static buffer even when this
            // diagnostic size parameter is smaller than its descriptor size.
            let reply =
                write_tls_ipc_request(system, dsp, &[0x000D_0082, 2, 1, descriptor, scratch]);
            run_one_ipc_svc(system);
            assert_eq!(read_tls_ipc_response(system, reply, 2), [0x000D_0040, 0]);
            let mut after = [0; 4];
            system
                .ncsd_session
                .as_mut()
                .unwrap()
                .read_memory_bytes(scratch, &mut after)
                .unwrap();
            assert_eq!(
                after, original,
                "DSP IPC normalization must not mutate guest memory"
            );
        };

        // Audio-pipe command 0 initializes HLE DSP and signals PIPE interrupt 2.
        let initial_pipe_event = register(&mut system, 2, 2);
        let zero_event = register(&mut system, 0, 0);
        write_pipe(&mut system, 0);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(initial_pipe_event),
            Some(true)
        );
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(zero_event),
            Some(false)
        );

        // Replace the one pipe slot, then request sleep. The pipe interrupt is
        // emitted when sleep takes effect; interrupt Zero follows two DSP ticks later.
        let sleep_pipe_event = register(&mut system, 2, 2);
        write_pipe(&mut system, 3);
        system.run_frame_with_budget(0).unwrap();
        let session = system.ncsd_session.as_ref().unwrap();
        assert_eq!(
            session.event_handle_is_signaled(sleep_pipe_event),
            Some(true)
        );
        assert_eq!(session.event_handle_is_signaled(zero_event), Some(true));
        assert!(!system.dsp.engine.as_ref().unwrap().is_running());

        // Command 2 restores the saved DSP state and signals the audio-pipe event.
        let wake_pipe_event = register(&mut system, 2, 2);
        write_pipe(&mut system, 2);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(wake_pipe_event),
            Some(true)
        );
        assert!(system.dsp.engine.as_ref().unwrap().is_running());
    }

    #[test]
    fn dsp_load_component_accepts_opaque_bytes_without_touching_dsp_ram() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(13)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");

        system.ensure_dsp_engine().unwrap();
        let engine = system.dsp.engine.as_ref().unwrap();
        assert!(engine.ram().write_bytes(0x40, &[0xA5; 8]));

        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let firmware = b"not a parsed DSP1 image".to_vec();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &firmware)
            .unwrap();
        let size = firmware.len() as u32;

        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x0011_00C2, size, 0xFF, 0xFF, (size << 4) | 10, scratch],
        );
        run_one_ipc_svc(&mut system);
        let response = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(&response[..3], &[0x0011_0082, 0, 1]);
        assert!(system.dsp.component_loaded);

        let engine = system.dsp.engine.as_ref().unwrap();
        let mut preserved = [0u8; 8];
        assert!(engine.ram().read_bytes(0x40, &mut preserved));
        assert_eq!(preserved, [0xA5; 8]);
        assert!(system.unhandled_requests().is_empty());
    }

    #[test]
    fn dsp_read_pipe_waits_for_complete_payload_and_preserves_data_on_bad_destination() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(15)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");
        let (thread_id, tls) = {
            let session = system.ncsd_session.as_ref().unwrap();
            (
                session.current_thread_id().unwrap(),
                session.current_tls_address().unwrap(),
            )
        };
        let destination = tls + 0x200;
        write_tls_static_buffer(&mut system, 0, 32, destination);
        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x000E_00C0, crate::dsp::AUDIO_PIPE, 0, 32],
        );
        run_one_ipc_svc(&mut system);

        assert_eq!(
            system.ncsd_session.as_ref().unwrap().current_thread_id(),
            None
        );
        assert!(
            !system
                .wake_pending_dsp_pipe_reads(crate::dsp::AUDIO_PIPE)
                .unwrap()
        );
        assert_eq!(system.pending_dsp_pipe_reads.len(), 1);

        // A WriteProcessPipe service request starts the DSP and publishes
        // the 32-byte ndsp address table while the original caller is asleep.
        let write_pipe_source = tls + 0x300;
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(write_pipe_source, &[0, 0, 0, 0])
            .unwrap();
        let write_pipe_descriptor = (4 << 14) | (1 << 10) | 2;
        let write_pipe_request = [
            0x000D_0082,
            crate::dsp::AUDIO_PIPE,
            4,
            write_pipe_descriptor,
            write_pipe_source,
        ];
        let write_pipe_message = IpcMessage::decode(&write_pipe_request).unwrap();
        assert_eq!(
            system
                .dispatch_dsp_request(thread_id, write_pipe_message)
                .unwrap(),
            [0x000D_0040, 0]
        );
        assert!(system.pending_dsp_pipe_reads.is_empty());
        assert_eq!(
            system.ncsd_session.as_ref().unwrap().current_thread_id(),
            Some(thread_id)
        );
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000E_0080, 0, 32]
        );
        assert_eq!(
            system
                .dsp
                .engine
                .as_ref()
                .unwrap()
                .pipe_readable(crate::dsp::AUDIO_PIPE),
            0
        );
        let mut received = [0u8; 32];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(destination, &mut received)
            .unwrap();
        assert_eq!(u16::from_le_bytes([received[0], received[1]]), 15);

        // A failed destination write returns an IPC error but does not consume
        // the complete payload from the DSP pipe.
        write_tls_static_buffer(&mut system, 0, 32, 0xF000_0000);
        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x000E_00C0, crate::dsp::AUDIO_PIPE, 0, 32],
        );
        run_one_ipc_svc(&mut system);
        let write_pipe_message = IpcMessage::decode(&write_pipe_request).unwrap();
        assert_eq!(
            system
                .dispatch_dsp_request(thread_id, write_pipe_message)
                .unwrap(),
            [0x000D_0040, 0]
        );
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x000E_0040, RESULT_INVALID_ADDRESS]
        );
        assert_eq!(
            system
                .dsp
                .engine
                .as_ref()
                .unwrap()
                .pipe_readable(crate::dsp::AUDIO_PIPE),
            32
        );
    }

    #[test]
    fn dsp_read_pipe_prunes_requests_for_missing_threads() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(15)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system.ensure_dsp_engine().unwrap();
        system.pending_dsp_pipe_reads.push(PendingDspPipeRead {
            thread_id: crate::loader::ncsd::session::ThreadId::from_raw(u32::MAX),
            pipe: crate::dsp::AUDIO_PIPE,
            command: 0x000E_0000,
            size: 32,
            destination: 0x1000,
        });

        system.prune_pending_dsp_pipe_reads();

        assert!(system.pending_dsp_pipe_reads.is_empty());
    }

    #[test]
    fn dsp_force_headphone_out_matches_azahar_stubbed_response() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(15)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0020_0040, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0020_0040, 0]
        );
        assert!(system.unhandled_requests().is_empty());
    }

    #[test]
    fn dsp_headphone_status_reports_configured_simulation() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(15)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x001F_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x001F_0080, 0, 0]
        );

        system.set_simulate_headphones_plugged(true);
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x001F_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x001F_0080, 0, 1]
        );
        assert!(system.unhandled_requests().is_empty());
    }

    #[test]
    fn dsp_ndsp_style_startup_maps_ram_and_mixes_a_guest_voice() {
        use crate::loader::ncsd::session::kernel::EventResetType;

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(17)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let dsp = open_hle_service(&mut system, b"dsp::DSP");
        let scratch = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap()
            + 0x200;
        let firmware = dsp_component_fixture();
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &firmware)
            .unwrap();
        let size = firmware.len() as u32;
        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x0011_00C2, size, 0xFF, 0xFF, (size << 4) | 10, scratch],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            &read_tls_ipc_response(&mut system, reply, 3)[..3],
            &[0x0011_0082, 0, 1]
        );

        // Match libctru ndspInitialize: create a sticky pipe event, register it,
        // obtain the semaphore event and set its mask before starting the DSP.
        let irq = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_event_handle(EventResetType::Sticky)
            .unwrap();
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0015_0082, 2, 2, 0, irq]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0015_0040, 0]
        );

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0016_0000]);
        run_one_ipc_svc(&mut system);
        let semaphore_response = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(&semaphore_response[..3], &[0x0016_0042, 0, 0]);
        let semaphore_event = semaphore_response[3];

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0017_0040, 0x2000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0017_0040, 0]
        );
        assert_eq!(system.dsp.semaphore_mask, 0x2000);

        // Pipe 2 write of command 0 (start) signals the pipe interrupt event.
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .write_memory_bytes(scratch, &[0, 0, 0, 0])
            .unwrap();
        let write_pipe_descriptor = (4 << 14) | (1 << 10) | 2;
        let reply = write_tls_ipc_request(
            &mut system,
            dsp,
            &[0x000D_0082, 2, 4, write_pipe_descriptor, scratch],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x000D_0040, 0]
        );

        // SetSemaphore is deliberately a no-op in the reference HLE backend.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0007_0040, 0x4000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0007_0040, 0]
        );
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(irq),
            Some(true)
        );

        // Match ndspWaitForIrq: the sticky event remains signaled until the
        // guest explicitly invokes ClearEvent after its wait completes.
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .clear_event_handle(irq)
            .unwrap();
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(irq),
            Some(false)
        );
        system.signal_dsp_pipe_event(2).unwrap();
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(irq),
            Some(true)
        );
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .clear_event_handle(irq)
            .unwrap();

        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0001_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0001_0080, 0, 0]
        );
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0002_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0002_0080, 0, 1]
        );

        // The reply is a u16 count followed by 15 u16 DSP addresses.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x000F_0080, 2, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x000F_0080, 0, 32]
        );
        let count_buffer = scratch + 0x40;
        // The static-buffer descriptor and pointer are stored in the caller's
        // TLS table; ReadPipeIfPossible itself carries no translation words.
        write_tls_static_buffer(&mut system, 0, 2, count_buffer);
        assert_eq!(
            system
                .ncsd_session
                .as_mut()
                .unwrap()
                .current_thread_static_buffer(0),
            Some((2, count_buffer))
        );
        // A too-small output buffer must not consume the pending pipe bytes.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0010_00C0, 2, 0, 30]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0010_0040, RESULT_INVALID_ADDRESS]
        );
        // A sufficiently large but unmapped output buffer must also preserve them.
        write_tls_static_buffer(&mut system, 0, 30, 0xF000_0000);
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0010_00C0, 2, 0, 30]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0010_0040, RESULT_INVALID_ADDRESS]
        );
        assert_eq!(system.dsp.engine.as_ref().unwrap().pipe_readable(2), 32);
        write_tls_static_buffer(&mut system, 0, 2, count_buffer);
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0010_00C0, 2, 0, 2]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0010_0080, 0, 2]
        );
        let address_buffer = scratch + 0x80;
        // After the two-byte count read, 30 bytes remain. A request for 31
        // must return an empty result and preserve all 30 bytes.
        write_tls_static_buffer(&mut system, 0, 31, address_buffer);
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0010_00C0, 2, 0, 31]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0010_0080, 0, 0]
        );
        assert_eq!(system.dsp.engine.as_ref().unwrap().pipe_readable(2), 30);
        write_tls_static_buffer(&mut system, 0, 30, address_buffer);
        // The service consumes the requested byte count as a u16, not u32.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0010_00C0, 2, 0, 0x0001_001E]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0010_0080, 0, 30]
        );
        let session = system.ncsd_session.as_mut().unwrap();
        let mut bytes = [0u8; 2];
        session.read_memory_bytes(count_buffer, &mut bytes).unwrap();
        assert_eq!(u16::from_le_bytes(bytes), 15);
        session
            .read_memory_bytes(address_buffer, &mut bytes)
            .unwrap();
        let counter_address = u32::from(u16::from_le_bytes(bytes));
        assert_eq!(counter_address, 0xBFFF);

        // libctru sets the semaphore again, then signals the event returned by
        // GetSemaphoreEventHandle through the process-local SignalEvent path.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x0007_0040, 0x4000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0007_0040, 0]
        );
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .signal_event_handle(semaphore_event)
            .unwrap();
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .event_handle_is_signaled(semaphore_event),
            Some(true)
        );

        // ConvertProcessAddressFromDspDram for both banks, as libctru does.
        let reply = write_tls_ipc_request(&mut system, dsp, &[0x000C_0040, counter_address]);
        run_one_ipc_svc(&mut system);
        let bank0 = read_tls_ipc_response(&mut system, reply, 3)[2];
        let reply =
            write_tls_ipc_request(&mut system, dsp, &[0x000C_0040, counter_address | 0x10000]);
        run_one_ipc_svc(&mut system);
        let bank1 = read_tls_ipc_response(&mut system, reply, 3)[2];
        assert_eq!((bank0, bank1), (0x1FF5_7FFE, 0x1FF7_7FFE));

        // The guest authors bank 0 through its cache: counter 4 + one PCM16 voice.
        let pcm: Vec<u8> = std::iter::repeat_n(1000i16, 480)
            .flat_map(i16::to_le_bytes)
            .collect();
        let buffer_address = system
            .physical_memory_mut()
            .allocate_linear_fcram(0x1000)
            .unwrap();
        system
            .physical_memory_mut()
            .write(buffer_address, &pcm)
            .unwrap();
        let config = 0x1FF5_0000 + 0x3D24;
        let dirty: u32 = 1 | (1 << 1) | (1 << 16) | (1 << 17) | (1 << 25) | (1 << 30);
        let session = system.ncsd_session.as_mut().unwrap();
        session
            .write_memory_bytes(0x1FF5_7FFE, &4u16.to_le_bytes())
            .unwrap();
        session
            .write_memory_bytes(config, &dirty.to_le_bytes())
            .unwrap();
        session
            .write_memory_bytes(config + 0x04, &1.0f32.to_bits().to_le_bytes())
            .unwrap();
        session
            .write_memory_bytes(config + 0x08, &1.0f32.to_bits().to_le_bytes())
            .unwrap();
        session.write_memory_bytes(config + 0xA0, &[1]).unwrap();
        session
            .write_memory_bytes(
                config + 0xAC,
                &crate::dsp::encode_u32_dsp(buffer_address).to_le_bytes(),
            )
            .unwrap();
        session
            .write_memory_bytes(
                config + 0xB0,
                &crate::dsp::encode_u32_dsp(480).to_le_bytes(),
            )
            .unwrap();
        session
            .write_memory_bytes(config + 0xB4, &(1u16 | (1 << 2)).to_le_bytes())
            .unwrap();
        // Isolate the gain-ramp contract from the separate polyphase filter.
        session.write_memory_bytes(config + 0x38, &[2]).unwrap();

        // One video frame without CPU budget still runs three DSP frames.
        system.run_frame_with_budget(0).unwrap();
        let engine = system.dsp.engine.as_ref().unwrap();
        assert_eq!(engine.frames_mixed(), 3);
        let mut samples = Vec::new();
        system.take_audio_samples(&mut samples);
        assert_eq!(samples.len(), 3 * 320);
        assert_eq!(
            &samples[..2],
            &[0, 0],
            "new voice starts at its previous gain"
        );
        assert!(
            samples[2..318]
                .iter()
                .any(|sample| (0..1000).contains(sample)),
            "the first DSP frame ramps up to the configured gain"
        );
        assert!(
            samples[318..].iter().all(|sample| *sample == 999),
            "the final sample of the ramp and the following DSP frames use target gain"
        );
        // The guest reads the published mix back through its (invalidated) cache.
        let session = system.ncsd_session.as_mut().unwrap();
        let mut final_mix = [0u8; 4];
        session
            .read_memory_bytes(0x1FF7_0000 + 0xA80, &mut final_mix)
            .unwrap();
        assert_eq!(i16::from_le_bytes([final_mix[0], final_mix[1]]), 999);
        let mut status = [0u8; 1];
        session
            .read_memory_bytes(0x1FF7_0000 + 0xD00, &mut status)
            .unwrap();
        assert_eq!(status[0], 0, "voice finished after its 480 samples");
    }

    /// Host throughput of the full session path on a load/store/ALU loop.
    /// Run with `cargo test --release -p aceris-core --lib session_loop_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore = "host performance probe"]
    fn session_loop_throughput() {
        let program = [
            0xE3A0_0000, // mov r0, #0
            0xE280_0001, // loop: add r0, r0, #1
            0xE50D_0004, // str r0, [sp, #-4]
            0xE51D_2004, // ldr r2, [sp, #-4]
            0xE082_3000, // add r3, r2, r0
            0xE350_0000, // cmp r0, #0
            0xEAFF_FFF9, // b loop
        ];
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_program_ncsd_cartridge_fixture_with_services(
                    &program,
                    &[],
                )),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        if std::env::var_os("ACERIS_PROBE_FAST_MEMORY").is_some() {
            system.set_fast_memory(true).unwrap();
        }
        let frames: u32 = std::env::var("ACERIS_PROBE_FRAMES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let start = std::time::Instant::now();
        let mut instructions = 0u64;
        for _ in 0..frames {
            instructions += system
                .run_frame_with_budget(4_000_000)
                .unwrap()
                .instructions_executed;
        }
        let seconds = start.elapsed().as_secs_f64();
        println!(
            "{frames} frames, {instructions} instructions, {seconds:.3} s, {:.1} M instr/s, {:.1} frames/s",
            instructions as f64 / seconds / 1e6,
            f64::from(frames) / seconds
        );
    }

    #[test]
    fn csnd_shared_memory_size_rounding_handles_guest_overflow() {
        assert_eq!(csnd_shared_memory_size(0), Some(0x1000));
        assert_eq!(csnd_shared_memory_size(0x1000), Some(0x1000));
        assert_eq!(csnd_shared_memory_size(0x1001), Some(0x2000));
        assert_eq!(
            csnd_shared_memory_size(u32::MAX - 0x0FFF),
            Some(0xFFFF_F000)
        );
        assert_eq!(csnd_shared_memory_size(u32::MAX - 0x0FFE), None);
        assert_eq!(csnd_shared_memory_size(u32::MAX), None);
    }

    #[test]
    fn csnd_executes_guest_command_lists_and_mixes_audio() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(8)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let csnd = open_hle_service(&mut system, b"csnd:SND");

        // libctru-style layout: commands at 0, master/channel/capture state after.
        let (master, channel_state, capture) = (0x2000u32, 0x2008u32, 0x2188u32);
        let reply = write_tls_ipc_request(
            &mut system,
            csnd,
            &[0x0001_0140, 0x3000, master, channel_state, capture, 0x2198],
        );
        run_one_ipc_svc(&mut system);
        let init = read_tls_ipc_response(&mut system, reply, 5);
        assert_eq!(&init[..3], &[0x0001_0042, 0, 0x0400_0000]);
        let memory = init[4];

        let reply = write_tls_ipc_request(&mut system, csnd, &[0x0005_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0005_0080, 0, 0xFFFF_FF00]
        );

        let block = 0x1000_2000u32;
        let session = system.ncsd_session.as_mut().unwrap();
        session
            .map_memory_block(memory, block, 3, 0x1000_0000)
            .unwrap();

        // A PCM16 tone in linear FCRAM, played one-shot at the output rate.
        let pcm: Vec<u8> = std::iter::repeat_n(1200i16, 400)
            .flat_map(i16::to_le_bytes)
            .collect();
        let sound = system
            .physical_memory_mut()
            .allocate_linear_fcram(0x1000)
            .unwrap();
        system.physical_memory_mut().write(sound, &pcm).unwrap();

        // ConfigureChannel(ch 8, PCM16, one-shot, play, period 2048) followed by
        // UpdateState, written through the guest's data cache.
        let flags: u32 = 8 | (2 << 10) | (1 << 12) | (1 << 14) | (2048 << 16);
        let mut commands = vec![0u8; 0x40];
        commands[0..2].copy_from_slice(&0x20u16.to_le_bytes());
        commands[2..4].copy_from_slice(&0x00Eu16.to_le_bytes());
        for (index, word) in [flags, 0x8000_8000, 0, sound, sound, 800]
            .iter()
            .enumerate()
        {
            commands[8 + index * 4..12 + index * 4].copy_from_slice(&word.to_le_bytes());
        }
        commands[0x20..0x22].copy_from_slice(&0xFFFFu16.to_le_bytes());
        commands[0x22..0x24].copy_from_slice(&0x300u16.to_le_bytes());
        let session = system.ncsd_session.as_mut().unwrap();
        session.write_memory_bytes(block, &commands).unwrap();

        let reply = write_tls_ipc_request(&mut system, csnd, &[0x0003_0040, 0]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0003_0040, 0]
        );

        // The guest observes completion and the channel state through its cache.
        let session = system.ncsd_session.as_mut().unwrap();
        let mut byte = [0u8; 1];
        session.read_memory_bytes(block + 4, &mut byte).unwrap();
        assert_eq!(byte[0], 1, "finished flag");
        session
            .read_memory_bytes(block + channel_state, &mut byte)
            .unwrap();
        assert_eq!(byte[0], 1, "channel 8 reports playing");

        system.run_frame_with_budget(0).unwrap();
        let mut samples = Vec::new();
        system.take_audio_samples(&mut samples);
        assert!(
            samples.len() >= 2 * 400,
            "one frame covers the 400-sample tone"
        );
        assert!(samples[..800].iter().all(|s| *s == 1200), "tone is audible");
        assert!(samples[800..].iter().all(|s| *s == 0), "one-shot ends");
        assert!(!system.csnd_audio.unit.channel(8).unwrap().is_playing());
    }

    #[test]
    fn csnd_waits_for_two_idle_audio_callbacks_before_standalone_output() {
        let mut system = System::new();
        system.queue_csnd_samples(vec![100; 320], 160);

        let mut output = Vec::new();
        system.take_audio_samples(&mut output);
        assert!(output.is_empty(), "one idle callback remains buffered");
        assert_eq!(system.csnd_audio.output.len(), 320);
        assert_eq!(system.csnd_audio.csnd_frames_without_dsp, 1);

        system.queue_csnd_samples(vec![200; 320], 160);
        system.take_audio_samples(&mut output);
        assert_eq!(output.len(), 640);
        assert!(output[..320].iter().all(|sample| *sample == 100));
        assert!(output[320..].iter().all(|sample| *sample == 200));
        assert!(system.csnd_audio.output.is_empty());
        assert_eq!(system.csnd_audio.csnd_frames_without_dsp, 2);
    }

    #[test]
    fn dsp_output_mixes_pending_csnd_even_after_dsp_shutdown() {
        let mut system = System::new();
        let mut dsp = crate::dsp::Dsp::new().unwrap();
        assert!(dsp.write_pipe(crate::dsp::AUDIO_PIPE, &[0, 0, 0, 0]));
        dsp.mix_frame(&system.physical_memory);
        assert!(!dsp.write_pipe(crate::dsp::AUDIO_PIPE, &[1, 0, 0, 0]));
        assert!(!dsp.is_running());
        system.dsp.engine = Some(dsp);

        system.queue_csnd_samples(vec![300; 320], 160);
        system.flush_dsp_audio_samples();

        let mut output = Vec::new();
        system.take_audio_samples(&mut output);
        assert_eq!(output.len(), 320);
        assert!(output.iter().all(|sample| *sample == 300));
        assert!(system.csnd_audio.output.is_empty());
        assert_eq!(system.csnd_audio.dsp_samples_since_csnd_frame, 160);
    }

    #[test]
    fn csnd_callback_waits_for_complete_160_sample_frames() {
        let mut system = System::new();
        system.queue_csnd_samples(vec![50; 158 * 2], 158);
        assert_eq!(system.csnd_audio.csnd_frames_without_dsp, 0);
        assert_eq!(system.csnd_audio.csnd_callback_pending_frames, 158);

        system.queue_csnd_samples(vec![50; 2 * 2], 2);
        assert_eq!(system.csnd_audio.csnd_frames_without_dsp, 1);
        assert_eq!(system.csnd_audio.csnd_callback_pending_frames, 0);
        assert_eq!(system.csnd_audio.output.len(), 320);
    }

    #[test]
    fn hid_user_rejects_unknown_commands() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let hid_handle = system
            .ncsd_session
            .as_mut()
            .unwrap()
            .create_hid_session()
            .unwrap();
        let reply = write_tls_ipc_request(&mut system, hid_handle, &[0x0099_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            vec![0x0099_0040, RESULT_INVALID_ENUM]
        );
    }

    #[test]
    fn system_keeps_host_fed_input_between_frames() {
        let mut system = System::new();
        system.input_mut().press(crate::input::pad::A);
        system.input_mut().touch(10, 20);
        let first = system.input_mut().snapshot();
        assert_eq!(first.held, crate::input::pad::A);
        assert_eq!(first.touch, Some((10, 20)));
        assert_eq!(system.input().snapshot_held(), crate::input::pad::A);
    }

    #[test]
    fn fs_user_opens_and_reads_dsp_firmware_from_sdmc() {
        let root =
            std::env::temp_dir().join(format!("aceris-sdmc-dspfirm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let firmware = b"independent DSP firmware fixture";
        let storage_root = root.join("per-game-storage");
        let sdmc_root = root.join("shared-sdmc");
        let firmware_path = sdmc_root.join("3ds").join("dspfirm.cdc");
        std::fs::create_dir_all(firmware_path.parent().unwrap()).unwrap();
        std::fs::write(&firmware_path, firmware).unwrap();

        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(8)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        system.set_storage_root(&storage_root);
        assert!(system.set_sdmc_root(&sdmc_root));
        let fs = open_hle_service(&mut system, b"fs:USER");
        let tls = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_tls_address()
            .unwrap();
        let archive_path_address = tls + 0x300;
        let file_path_address = tls + 0x320;
        let output_address = tls + 0x400;
        let file_path = b"/3ds/dspfirm.cdc\0";

        {
            let session = system.ncsd_session.as_mut().unwrap();
            session
                .write_memory_bytes(archive_path_address, &[0])
                .unwrap();
            session
                .write_memory_bytes(file_path_address, file_path)
                .unwrap();
        }
        write_tls_static_buffer(&mut system, 0, 1, archive_path_address);
        write_tls_static_buffer(
            &mut system,
            1,
            u32::try_from(file_path.len()).unwrap(),
            file_path_address,
        );

        let archive_path_descriptor = (1 << 14) | 2;
        let file_path_descriptor = (u32::try_from(file_path.len()).unwrap() << 14) | (1 << 10) | 2;
        let open = [
            0x0803_0204,
            0, // transaction
            9, // SDMC archive
            1, // empty binary archive path
            1,
            3, // UTF-8 file path
            u32::try_from(file_path.len()).unwrap(),
            1, // read-only
            0,
            archive_path_descriptor,
            archive_path_address,
            file_path_descriptor,
            file_path_address,
        ];
        let reply = write_tls_ipc_request(&mut system, fs, &open);
        run_one_ipc_svc(&mut system);
        let opened = read_tls_ipc_response(&mut system, reply, 4);
        assert_eq!(
            &opened[..3],
            &[0x0803_0042, 0, 0x10],
            "fs:USER diagnostics: {:?}",
            system.unhandled_requests()
        );
        let file = opened[3];

        // The Cookie Clicker initialization path queries the firmware size
        // immediately after OpenFileDirectly, before reading its contents.
        let reply = write_tls_ipc_request(&mut system, file, &[0x0804_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 4),
            [0x0804_0102, 0, u32::try_from(firmware.len()).unwrap(), 0,]
        );

        let read = [
            0x0802_00C2,
            0, // offset low
            0, // offset high
            u32::try_from(firmware.len()).unwrap(),
            (u32::try_from(firmware.len()).unwrap() << 4) | 12,
            output_address,
        ];
        let reply = write_tls_ipc_request(&mut system, file, &read);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 3),
            [0x0802_0082, 0, u32::try_from(firmware.len()).unwrap()]
        );

        let mut actual = vec![0; firmware.len()];
        system
            .ncsd_session
            .as_mut()
            .unwrap()
            .read_memory_bytes(output_address, &mut actual)
            .unwrap();
        assert_eq!(actual, firmware);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gsp_import_display_capture_info_returns_and_caches_active_owner_metadata() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(clear_ncsd_cartridge_fixture()),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();

        let (shared_memory_base, event_handle) = {
            let session = system.ncsd_session.as_mut().unwrap();
            let stack = session.address_space().layout().stack;
            assert_eq!(stack.address & 0xFFF, 0);
            assert!(stack.mapped_size_bytes as usize >= GSP_SHARED_MEMORY_SIZE);
            session
                .write_memory_bytes(stack.address, &vec![0u8; GSP_SHARED_MEMORY_SIZE])
                .unwrap();
            let event_handle = session
                .create_event_handle(crate::loader::ncsd::session::kernel::EventResetType::OneShot)
                .unwrap();
            (stack.address, event_handle)
        };
        system
            .register_gsp_client(0, shared_memory_base, event_handle)
            .unwrap();
        assert!(system.try_acquire_gsp_rendering_right(0).unwrap());

        fn encode_capture_entry(
            active_buffer: u32,
            left: u32,
            right: u32,
            stride: u32,
            format: u32,
            status: u32,
        ) -> [u8; 28] {
            let words = [active_buffer, left, right, stride, format, status, 0];
            let mut bytes = [0u8; 28];
            for (index, word) in words.into_iter().enumerate() {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            bytes
        }

        let top_info = shared_memory_base + GSP_TOP_FRAMEBUFFER_INFO_OFFSET;
        let bottom_info = shared_memory_base + GSP_BOTTOM_FRAMEBUFFER_INFO_OFFSET;
        {
            let session = system.ncsd_session.as_mut().unwrap();
            // Select entry 1 for the top panel and entry 0 for the bottom.
            session
                .write_memory_bytes(
                    top_info + GSP_FRAMEBUFFER_INFO_HEADER_SIZE + GSP_FRAMEBUFFER_INFO_ENTRY_SIZE,
                    &encode_capture_entry(
                        1,
                        VRAM_BASE + 0x100_000,
                        VRAM_BASE + 0x180_000,
                        1600,
                        3,
                        0,
                    ),
                )
                .unwrap();
            session
                .write_memory_bytes(top_info, &[1, 0x81, 0, 0])
                .unwrap();
            session
                .write_memory_bytes(
                    bottom_info + GSP_FRAMEBUFFER_INFO_HEADER_SIZE,
                    &encode_capture_entry(0, VRAM_BASE + 0x200_000, 0, 960, 2, 0),
                )
                .unwrap();
            session
                .write_memory_bytes(bottom_info, &[0, 0x41, 0, 0])
                .unwrap();
        }

        let request_words = [0x0018_0000];
        let request = IpcMessage::decode(&request_words).unwrap();
        let dispatch = |system: &mut System, request: IpcMessage<'_>| {
            let request_thread = system
                .ncsd_session
                .as_ref()
                .unwrap()
                .current_thread_id()
                .unwrap();
            system
                .dispatch_gsp_register_request(request_thread, None, 0, request)
                .unwrap()
                .unwrap()
        };
        let response = dispatch(&mut system, request);
        assert_eq!(
            response,
            [
                0x0018_0240,
                0,
                VRAM_BASE + 0x100_000,
                VRAM_BASE + 0x180_000,
                3,
                1600,
                VRAM_BASE + 0x200_000,
                0,
                2,
                960,
            ]
        );

        // Only the NEW_DATA bit is cleared; unrelated flag bits are retained.
        let mut top_header = [0u8; 4];
        let mut bottom_header = [0u8; 4];
        {
            let session = system.ncsd_session.as_mut().unwrap();
            session.read_memory_bytes(top_info, &mut top_header).unwrap();
            session
                .read_memory_bytes(bottom_info, &mut bottom_header)
                .unwrap();
        }
        assert_eq!(top_header[1], 0x80);
        assert_eq!(bottom_header[1], 0x40);

        // Without another dirty publication, the cached capture metadata is stable.
        let second = dispatch(&mut system, request);
        assert_eq!(second, response);

        // A later publication updates only its panel; the bottom cache survives.
        {
            let session = system.ncsd_session.as_mut().unwrap();
            session
                .write_memory_bytes(
                    top_info + GSP_FRAMEBUFFER_INFO_HEADER_SIZE,
                    &encode_capture_entry(
                        1,
                        VRAM_BASE + 0x300_000,
                        VRAM_BASE + 0x380_000,
                        1600,
                        1,
                        0,
                    ),
                )
                .unwrap();
            session.write_memory_bytes(top_info, &[0, 1, 0, 0]).unwrap();
        }
        let third = dispatch(&mut system, request);
        assert_eq!(
            third[2..6],
            [VRAM_BASE + 0x300_000, VRAM_BASE + 0x380_000, 1, 1600]
        );
        assert_eq!(third[6..10], response[6..10]);
        assert_eq!(system.gsp_force_buffer_swap, [true, false]);
        system.dispatch_frame_vblank_interrupts().unwrap();
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_A_SECOND)
                .unwrap(),
            VRAM_BASE + 0x300_000
        );
        assert_eq!(
            system
                .lcd
                .read_register(LcdPanel::Top, PDC_FRAMEBUFFER_B_SECOND)
                .unwrap(),
            VRAM_BASE + 0x380_000
        );
        assert_eq!(system.gsp_force_buffer_swap, [false, false]);

        system.release_gsp_rendering_right(0).unwrap();
        let ownerless = dispatch(&mut system, request);
        assert_eq!(ownerless, third);
    }

}

#[cfg(test)]
mod gsp_hardware_interrupt_tests {
    use super::gsp_hardware_interrupt_id;
    use crate::gpu::GspInterruptId;

    #[test]
    fn maps_gsp_display_and_render_interrupts_to_arm11_irq_ids() {
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Psc0), Some(0x28));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Psc1), Some(0x29));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Pdc0), Some(0x2A));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Pdc1), Some(0x2B));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Ppf), Some(0x2C));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::P3d), Some(0x2D));
        assert_eq!(gsp_hardware_interrupt_id(GspInterruptId::Dma), None);
    }
}

#[cfg(test)]
mod gsp_lcd_force_black_tests {
    use super::*;

    const TARGETS: [ScreenTarget; 3] = [
        ScreenTarget::TopLeft,
        ScreenTarget::TopRight,
        ScreenTarget::Bottom,
    ];

    fn pixels(system: &System, target: ScreenTarget) -> &[u8] {
        match target {
            ScreenTarget::TopLeft => system.display().top_left().pixels(),
            ScreenTarget::TopRight => system.display().top_right().pixels(),
            ScreenTarget::Bottom => system.display().bottom().pixels(),
        }
    }

    #[test]
    fn force_black_covers_all_three_lcd_surfaces_and_tracks_new_frames() {
        let mut system = System::new();
        for (index, target) in TARGETS.iter().enumerate() {
            system
                .display_mut()
                .surface_mut(*target)
                .clear([20 + index as u8, 40, 60, 255]);
        }

        system.set_gsp_lcd_force_black(true);
        for target in TARGETS {
            assert_eq!(&pixels(&system, target)[..4], &[0, 0, 0, 255]);
        }

        // A later scanout/copy is also blacked while the guest toggle is active.
        for target in TARGETS {
            system
                .display_mut()
                .surface_mut(target)
                .clear([90, 80, 70, 255]);
        }
        system.apply_gsp_lcd_force_black();
        for target in TARGETS {
            assert_eq!(&pixels(&system, target)[..4], &[0, 0, 0, 255]);
        }

        // Disabling force-black lets the next backend-produced frame show through.
        system.set_gsp_lcd_force_black(false);
        for (index, target) in TARGETS.iter().enumerate() {
            system
                .display_mut()
                .surface_mut(*target)
                .clear([100 + index as u8, 110, 120, 255]);
        }
        system.apply_gsp_lcd_force_black();
        for (index, target) in TARGETS.iter().enumerate() {
            assert_eq!(
                &pixels(&system, *target)[..4],
                &[100 + index as u8, 110, 120, 255]
            );
        }
    }
}

#[cfg(test)]
mod gsp_vram_sys_area_tests {
    use super::*;

    fn pattern(length: usize, seed: u8) -> Vec<u8> {
        (0..length)
            .map(|index| seed.wrapping_add((index as u8).wrapping_mul(17)))
            .collect()
    }

    fn read_physical(system: &System, address: u32, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        system.physical_memory.read(address, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn gsp_vram_backup_restores_the_two_bank_masks_in_reverse_order() {
        let mut memory = GpuPhysicalMemory::new();
        let bank_3 = VRAM_BASE + 3 * GSP_VRAM_BACKUP_BANK_SIZE as u32 + 0x100;
        let bank_7 = VRAM_BASE + 7 * GSP_VRAM_BACKUP_BANK_SIZE as u32 + 0x100;
        let bank_0 = VRAM_BASE + 0x100;
        let original_3 = [0x13, 0x23, 0x33, 0x43];
        let original_7 = [0x17, 0x27, 0x37, 0x47];
        let original_0 = [0x10, 0x20, 0x30, 0x40];

        memory.write(bank_3, &original_3).unwrap();
        memory.write(bank_7, &original_7).unwrap();
        memory.write(bank_0, &original_0).unwrap();

        let mut backup = GspVramSysAreaBackup::default();
        backup.save_with_state(0, &memory).unwrap();
        assert_eq!(backup.state, 1);

        memory.write(bank_3, &[0xA3; 4]).unwrap();
        backup.save_with_state(1, &memory).unwrap();
        assert_eq!(backup.state, 2);

        memory.write(bank_3, &[0xB3; 4]).unwrap();
        memory.write(bank_7, &[0xB7; 4]).unwrap();
        memory.write(bank_0, &[0xB0; 4]).unwrap();

        backup.restore_with_state(1, &mut memory).unwrap();
        assert_eq!(backup.state, 1);
        assert_eq!(read_memory(&memory, bank_7, 4), original_7);
        assert_eq!(read_memory(&memory, bank_3, 4), [0xB3; 4]);
        assert_eq!(read_memory(&memory, bank_0, 4), [0xB0; 4]);

        backup.restore_with_state(0, &mut memory).unwrap();
        assert_eq!(backup.state, 0);
        assert_eq!(read_memory(&memory, bank_3, 4), original_3);
        assert_eq!(read_memory(&memory, bank_7, 4), original_7);
        // MASK_0 banks are deliberately not part of either backup stage.
        assert_eq!(read_memory(&memory, bank_0, 4), [0xB0; 4]);
    }

    fn read_memory(memory: &GpuPhysicalMemory, address: u32, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        memory.read(address, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn save_and_restore_vram_system_area_copies_framebuffers_and_restores_banks() {
        const WIDTH: usize = 240;
        const BYTES_PER_PIXEL: usize = 3;
        const ROW_BYTES: usize = WIDTH * BYTES_PER_PIXEL;
        const TOP_HEIGHT: usize = 400;
        const BOTTOM_HEIGHT: usize = 320;
        const TOP_LEFT_SOURCE: u32 = VRAM_BASE + 0x10000;
        const TOP_RIGHT_SOURCE: u32 = VRAM_BASE + 0x60000;
        const BOTTOM_SOURCE: u32 = VRAM_BASE + 0xB0000;
        const TOP_LEFT_SAVE: u32 = GSP_VRAM_SAVE_AREA_TOP_LEFT;
        const TOP_RIGHT_SAVE: u32 = GSP_VRAM_SAVE_AREA_TOP_RIGHT;
        const BOTTOM_SAVE: u32 = GSP_VRAM_SAVE_AREA_BOTTOM;

        let top_left = pattern(ROW_BYTES * TOP_HEIGHT, 0x21);
        let top_right = pattern(ROW_BYTES * TOP_HEIGHT, 0x42);
        let bottom = pattern(ROW_BYTES * BOTTOM_HEIGHT, 0x63);
        let bank_3 = VRAM_BASE + 3 * GSP_VRAM_BACKUP_BANK_SIZE as u32 + 0x180;
        let bank_7 = VRAM_BASE + 7 * GSP_VRAM_BACKUP_BANK_SIZE as u32 + 0x280;
        let bank_3_original = [0x31, 0x32, 0x33, 0x34];
        let bank_7_original = [0x71, 0x72, 0x73, 0x74];
        let save_area_original = [0xD1, 0xD2, 0xD3, 0xD4];

        let mut system = System::new();
        system.physical_memory.write(TOP_LEFT_SOURCE, &top_left).unwrap();
        system.physical_memory.write(TOP_RIGHT_SOURCE, &top_right).unwrap();
        system.physical_memory.write(BOTTOM_SOURCE, &bottom).unwrap();
        system.physical_memory.write(bank_3, &bank_3_original).unwrap();
        system.physical_memory.write(bank_7, &bank_7_original).unwrap();
        system
            .physical_memory
            .write(TOP_LEFT_SAVE, &save_area_original)
            .unwrap();

        let original_capture = [
            GspDisplayCaptureInfo {
                active_buffer: 1,
                address_left: TOP_LEFT_SOURCE,
                address_right: TOP_RIGHT_SOURCE,
                format: 1,
                stride: ROW_BYTES as u32,
                status: 0x11,
            },
            GspDisplayCaptureInfo {
                active_buffer: 0,
                address_left: BOTTOM_SOURCE,
                address_right: 0,
                format: 1,
                stride: ROW_BYTES as u32,
                status: 0x22,
            },
        ];
        system.gsp_display_capture_info = original_capture;

        assert_eq!(system.save_gsp_vram_sys_area(), 0);
        assert!(system.gsp_vram_sys_area_backup.is_saved());
        assert_eq!(system.gsp_display_capture_info[0].address_left, TOP_LEFT_SAVE);
        assert_eq!(system.gsp_display_capture_info[0].address_right, TOP_RIGHT_SAVE);
        assert_eq!(system.gsp_display_capture_info[1].address_left, BOTTOM_SAVE);
        assert_eq!(system.gsp_display_capture_info[0].stride, ROW_BYTES as u32);
        assert_eq!(system.gsp_force_buffer_swap, [true, true]);

        assert_eq!(read_physical(&system, TOP_LEFT_SAVE, top_left.len()), top_left);
        assert_eq!(read_physical(&system, TOP_RIGHT_SAVE, top_right.len()), top_right);
        assert_eq!(read_physical(&system, BOTTOM_SAVE, bottom.len()), bottom);

        system.physical_memory.write(bank_3, &[0xA3; 4]).unwrap();
        system.physical_memory.write(bank_7, &[0xA7; 4]).unwrap();
        system
            .physical_memory
            .write(TOP_LEFT_SAVE, &[0xEE; 4])
            .unwrap();

        assert_eq!(system.restore_gsp_vram_sys_area(), 0);
        assert!(!system.gsp_vram_sys_area_backup.is_saved());
        assert_eq!(system.gsp_display_capture_info, original_capture);
        assert_eq!(system.gsp_force_buffer_swap, [true, true]);
        assert_eq!(read_physical(&system, bank_3, 4), bank_3_original);
        assert_eq!(read_physical(&system, bank_7, 4), bank_7_original);
        assert_eq!(read_physical(&system, TOP_LEFT_SAVE, 4), save_area_original);
    }

    #[test]
    fn gsp_save_restore_commands_enforce_relay_flag_and_reset_requires_rights() {
        let mut system = System::new();
        let no_thread = ThreadId::from_raw(u32::MAX);

        let save_without_permission = IpcMessage::decode(&[0x0019_0000]).unwrap();
        assert_eq!(
            system
                .dispatch_gsp_register_request(no_thread, None, 0, save_without_permission)
                .unwrap(),
            Some(vec![
                0x0019_0040,
                RESULT_GSP_NO_SAVE_VRAM_SYS_AREA_PERMISSION
            ])
        );

        let restore_without_permission = IpcMessage::decode(&[0x001A_0000]).unwrap();
        assert_eq!(
            system
                .dispatch_gsp_register_request(no_thread, None, 0, restore_without_permission)
                .unwrap(),
            Some(vec![
                0x001A_0040,
                RESULT_GSP_NO_SAVE_VRAM_SYS_AREA_PERMISSION
            ])
        );

        let reset_without_right = IpcMessage::decode(&[0x001B_0000]).unwrap();
        assert_eq!(
            system
                .dispatch_gsp_register_request(no_thread, None, 0, reset_without_right)
                .unwrap(),
            Some(vec![0x001B_0040, RESULT_GSP_NO_RIGHT])
        );
    }

    #[test]
    fn gsp_vram_save_and_restore_ipc_wake_only_after_vblank() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let (request_thread, tls_buffer) = {
            let session = system.ncsd_session.as_ref().unwrap();
            (
                session.current_thread_id().unwrap(),
                session.current_tls_address().unwrap() + ARM11_TLS_IPC_BUFFER_OFFSET,
            )
        };

        let save = IpcMessage::decode(&[0x0019_0000]).unwrap();
        let deferred = system
            .dispatch_gsp_request(
                request_thread,
                1,
                None,
                None,
                None,
                GSP_RELAY_QUEUE_ALLOW_SAVE_VRAM_SYS_AREA,
                save,
            )
            .unwrap();
        assert!(deferred.is_empty());
        assert_eq!(system.pending_gsp_vram_sys_area.len(), 1);
        assert_eq!(system.ncsd_session.as_ref().unwrap().current_thread_id(), None);
        assert_eq!(
            system
                .ncsd_session
                .as_ref()
                .unwrap()
                .thread_info(request_thread)
                .unwrap()
                .state,
            crate::loader::ncsd::session::ThreadState::Waiting
        );

        system.dispatch_frame_vblank_interrupts().unwrap();
        assert!(system.pending_gsp_vram_sys_area.is_empty());
        assert_eq!(
            read_tls_ipc_response(&mut system, tls_buffer, 2),
            [0x0019_0040, 0]
        );
        assert_eq!(
            system.ncsd_session.as_ref().unwrap().current_thread_id(),
            Some(request_thread)
        );

        let restore = IpcMessage::decode(&[0x001A_0000]).unwrap();
        let deferred = system
            .dispatch_gsp_request(
                request_thread,
                1,
                None,
                None,
                None,
                GSP_RELAY_QUEUE_ALLOW_SAVE_VRAM_SYS_AREA,
                restore,
            )
            .unwrap();
        assert!(deferred.is_empty());
        assert_eq!(system.pending_gsp_vram_sys_area.len(), 1);
        system.dispatch_frame_vblank_interrupts().unwrap();
        assert!(system.pending_gsp_vram_sys_area.is_empty());
        assert_eq!(
            read_tls_ipc_response(&mut system, tls_buffer, 2),
            [0x001A_0040, 0]
        );
        assert_eq!(
            system.ncsd_session.as_ref().unwrap().current_thread_id(),
            Some(request_thread)
        );
    }
}

#[cfg(test)]
mod ptm_sysm_mcu_rtc_ipc_tests {
    use super::*;

    #[test]
    fn ptm_sysm_led_commands_update_the_mcu_rtc_via_guest_ipc() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(8)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let ptm = open_hle_service(&mut system, b"ptm:sysm");

        // SetInfoLEDPattern carries the complete 0x64-byte RGB pattern.
        let mut pattern_request = vec![0u32; 1 + 0x64 / 4];
        pattern_request[0] = 0x0801_0640;
        pattern_request[1] = u32::from_le_bytes([4, 2, 0xFF, 0]);
        pattern_request[2] = u32::from_le_bytes([0, 200, 0, 0]);
        pattern_request[10] = u32::from_le_bytes([0, 100, 0, 0]);
        pattern_request[18] = u32::from_le_bytes([0, 50, 0, 0]);
        let reply = write_tls_ipc_request(&mut system, ptm, &pattern_request);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, reply, 2),
            [0x0801_0040, 0]
        );

        let set_header = write_tls_ipc_request(
            &mut system,
            ptm,
            &[0x0802_0040, u32::from_le_bytes([4, 2, 0xFF, 0])],
        );
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, set_header, 2),
            [0x0802_0040, 0]
        );

        let set_empty_pattern =
            write_tls_ipc_request(&mut system, ptm, &[0x0804_0040, 1]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, set_empty_pattern, 2),
            [0x0804_0040, 0]
        );

        // Status is an MCU state query, not a hard-coded ResultUnknown.
        let status = write_tls_ipc_request(&mut system, ptm, &[0x0803_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, status, 3),
            [0x0803_0080, 0, 0]
        );

        let software_closed = write_tls_ipc_request(&mut system, ptm, &[0x080F_0000]);
        run_one_ipc_svc(&mut system);
        assert_eq!(
            read_tls_ipc_response(&mut system, software_closed, 3),
            [0x080F_0080, 0, 0]
        );
        assert!(system.unhandled_requests().is_empty());
    }
}

#[cfg(test)]
mod gsp_performance_log_tests {
    use super::*;

    #[test]
    fn performance_recorder_tracks_only_enabled_gsp_interrupts_and_wraps_sums() {
        let mut recorder = GspPerformanceRecorder::default();
        recorder.record_interrupt(GspInterruptId::Pdc0, GSP_PERF_VBLANK_NANOS);
        assert_eq!(recorder.response_words()[5], 0);

        recorder.set_enabled(true);
        recorder.record_interrupt(GspInterruptId::Pdc0, GSP_PERF_VBLANK_NANOS);
        recorder.record_interrupt(GspInterruptId::Pdc0, GSP_PERF_VBLANK_NANOS);
        recorder.record_interrupt(GspInterruptId::P3d, 0);
        let words = recorder.response_words();
        assert_eq!(words[0], 0);
        assert_eq!(words[5], GSP_PERF_VBLANK_NANOS);
        assert_eq!(words[6], GSP_PERF_VBLANK_NANOS * 2);
        assert_eq!(words[11], 0);
        assert_eq!(words[12], 0);

        recorder.set_enabled(false);
        recorder.record_interrupt(GspInterruptId::Pdc0, GSP_PERF_VBLANK_NANOS);
        assert_eq!(recorder.response_words(), words);

        recorder.set_enabled(true);
        assert_eq!(recorder.response_words(), [0; 15]);
    }

    #[test]
    fn gsp_set_perf_log_mode_and_get_perf_log_use_the_reference_ipc_layout() {
        let mut system = System::new();
        system
            .load_ncsd_with_keys(
                std::io::Cursor::new(ipc_svc_ncsd_cartridge_fixture(1)),
                [0; AES_BLOCK_SIZE],
                [0; AES_BLOCK_SIZE],
            )
            .unwrap();
        let request_thread = system
            .ncsd_session
            .as_ref()
            .unwrap()
            .current_thread_id()
            .unwrap();

        let enable = IpcMessage::decode(&[0x0011_0040, 1]).unwrap();
        assert_eq!(
            system
                .dispatch_gsp_register_request(request_thread, None, 0, enable)
                .unwrap(),
            Some(vec![0x0011_0040, 0])
        );

        system.dispatch_gsp_interrupt(GspInterruptId::Pdc0).unwrap();
        system.dispatch_gsp_interrupt(GspInterruptId::Pdc1).unwrap();

        let get = IpcMessage::decode(&[0x0012_0000]).unwrap();
        let response = system
            .dispatch_gsp_register_request(request_thread, None, 0, get)
            .unwrap()
            .unwrap();
        assert_eq!(response.len(), 16);
        assert_eq!(response[0], 0x0012_03C0);
        assert_eq!(response[1], 0);
        assert_eq!(response[5], GSP_PERF_VBLANK_NANOS);
        assert_eq!(response[6], GSP_PERF_VBLANK_NANOS);
        assert_eq!(response[7], GSP_PERF_VBLANK_NANOS);
        assert_eq!(response[8], GSP_PERF_VBLANK_NANOS);

        let disable = IpcMessage::decode(&[0x0011_0040, 0]).unwrap();
        assert_eq!(
            system
                .dispatch_gsp_register_request(request_thread, None, 0, disable)
                .unwrap(),
            Some(vec![0x0011_0040, 0])
        );
    }
}

#[cfg(test)]
mod ptm_sysm_mcu_rtc_tests {
    use super::*;

    fn request(command: u32, parameters: &[u32]) -> IpcMessage<'static> {
        let mut words = vec![command];
        words.extend_from_slice(parameters);
        let words: &'static [u32] = Box::leak(words.into_boxed_slice());
        IpcMessage::decode(words).unwrap()
    }

    #[test]
    fn ptm_led_commands_update_mcu_rtc_pattern_and_status() {
        use crate::services::mcu::{BatteryState, MCU_TICK_PERIOD_NS};

        let mut system = System::new();
        let mut bytes = [0u8; crate::services::mcu::INFO_LED_PATTERN_SIZE];
        bytes[0] = 4; // Hold each index for four 512 Hz MCU ticks.
        bytes[1] = 2; // Interpolate each RGB channel over two MCU ticks.
        bytes[2] = 0xFF; // Repeat the last index indefinitely.
        bytes[4 + 1] = 200;
        bytes[36 + 1] = 100;
        bytes[68 + 1] = 50;
        let parameters: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|chunk| u32::from_le_bytes(chunk.try_into().unwrap()))
            .collect();

        let set_pattern = request(0x0801_0640, &parameters);
        assert_eq!(
            system.dispatch_ptm_sysm_request(set_pattern),
            Some(vec![0x0801_0040, 0])
        );
        let set_header = request(0x0802_0040, &[u32::from_le_bytes([4, 2, 0xFF, 0])]);
        assert_eq!(
            system.dispatch_ptm_sysm_request(set_header),
            Some(vec![0x0802_0040, 0])
        );
        let set_battery_pattern = request(0x0804_0040, &[1]);
        assert_eq!(
            system.dispatch_ptm_sysm_request(set_battery_pattern),
            Some(vec![0x0804_0040, 0])
        );

        let before = request(0x0803_0000, &[]);
        assert_eq!(
            system.dispatch_ptm_sysm_request(before),
            Some(vec![0x0803_0080, 0, 0])
        );

        system.mcu_rtc.advance_time(MCU_TICK_PERIOD_NS * 3, false);
        assert_eq!(system.info_led_color(), [200, 100, 50]);

        system.set_battery_state(BatteryState {
            charge_level: 1,
            adapter_connected: false,
            charging: false,
        });
        assert_eq!(system.battery_state().shared_page_byte(), 1 << 2);
        system
            .mcu_rtc
            .advance_time(MCU_TICK_PERIOD_NS * 64, system.battery_state().is_critical());
        assert_eq!(system.info_led_color(), [0, 0, 0]);

        system.set_battery_state(BatteryState::default());
        system.mcu_rtc.advance_time(MCU_TICK_PERIOD_NS, false);
        assert_ne!(system.info_led_color(), [0, 0, 0]);
    }

    #[test]
    fn ptm_battery_queries_reflect_the_published_device_state() {
        use crate::services::mcu::BatteryState;

        let mut system = System::new();
        system.set_battery_state(BatteryState {
            charge_level: 2,
            adapter_connected: true,
            charging: true,
        });
        assert_eq!(
            system.dispatch_ptm_sysm_request(request(0x0005_0000, &[])),
            Some(vec![0x0005_0080, 0, 1])
        );
        assert_eq!(
            system.dispatch_ptm_sysm_request(request(0x0007_0000, &[])),
            Some(vec![0x0007_0080, 0, 2])
        );
        assert_eq!(
            system.dispatch_ptm_sysm_request(request(0x0008_0000, &[])),
            Some(vec![0x0008_0080, 0, 1])
        );
    }
}

#[cfg(test)]
mod ptm_endpoint_registration_tests {
    use super::*;

    #[test]
    fn ptm_service_names_keep_their_own_registered_command_tables() {
        assert_eq!(hle_service_kind(b"ptm:u"), Some(ServiceSessionKind::Ptm));
        assert_eq!(hle_service_kind(b"ptm:play"), Some(ServiceSessionKind::PtmPlay));
        assert_eq!(hle_service_kind(b"ptm:gets"), Some(ServiceSessionKind::PtmGets));
        // ptm:sets has no active command in the Azahar table and remains an
        // openable offline stub rather than being merged into PTM common.
        assert!(hle_service_kind(b"ptm:sets").is_some());
    }

    #[test]
    fn get_system_time_is_only_available_on_ptm_gets() {
        let mut system = System::new();
        let request = IpcMessage::decode(&[0x0401_0000]).unwrap();
        let on_gets = system.dispatch_ptm_request("ptm:gets", true, request);
        assert_eq!(on_gets[0], 0x0401_00C0);
        assert_eq!(on_gets.len(), 4);

        let on_play = system.dispatch_ptm_request("ptm:play", false, request);
        assert_eq!(on_play, [0x0401_0040, RESULT_INVALID_ENUM]);
        assert!(system
            .unhandled_requests()
            .iter()
            .any(|entry| entry.contains("ptm:play command 0x04010000")));
    }

    #[test]
    fn PTM_alarm_and_pedometer_commands_are_not_falsely_acknowledged() {
        let mut system = System::new();
        for header in [0x0001_0002, 0x0002_0080, 0x0003_0000, 0x0004_0000, 0x0009_0000, 0x000D_0000] {
            let response = system.dispatch_ptm_request(
                "ptm:u",
                false,
                IpcMessage::decode(&[header, 0]).unwrap(),
            );
            assert_eq!(response, [header & 0xFFFF_0000 | 0x40, RESULT_INVALID_ENUM]);
        }
    }
} 

#[cfg(test)]
mod mcu_hwc_service_tests {
    use super::*;

    #[test]
    fn mcu_hwc_queries_follow_battery_state_and_set_the_same_led_pattern() {
        use crate::services::mcu::BatteryState;

        assert_eq!(hle_service_kind(b"mcu::HWC"), Some(ServiceSessionKind::McuHwc));
        let mut system = System::new();
        system.set_battery_state(BatteryState {
            charge_level: 2,
            adapter_connected: true,
            charging: true,
        });

        assert_eq!(
            system.dispatch_mcu_hwc_request(IpcMessage::decode(&[0x0005_0000]).unwrap()),
            [0x0005_0080, 0, 10]
        );
        // 3.4V + 0.2V at level 2 + 0.2V charging = 3.8V; 3.8/5*256 = 194.
        assert_eq!(
            system.dispatch_mcu_hwc_request(IpcMessage::decode(&[0x0004_0000]).unwrap()),
            [0x0004_0080, 0, 194]
        );

        let mut pattern_bytes = [0u8; crate::services::mcu::INFO_LED_PATTERN_SIZE];
        pattern_bytes[0] = 4;
        pattern_bytes[1] = 1;
        pattern_bytes[2] = 0xFF;
        pattern_bytes[4] = 200;
        let mut request_words = vec![0x000A_0640];
        request_words.extend(
            pattern_bytes
                .chunks_exact(4)
                .map(|chunk| u32::from_le_bytes(chunk.try_into().unwrap())),
        );
        assert_eq!(
            system.dispatch_mcu_hwc_request(IpcMessage::decode(&request_words).unwrap()),
            [0x000A_0040, 0]
        );
        system.mcu_rtc.advance_time(
            crate::services::mcu::MCU_TICK_PERIOD_NS * 3,
            false,
        );
        assert_eq!(system.info_led_color(), [200, 0, 0]);
    }
}
