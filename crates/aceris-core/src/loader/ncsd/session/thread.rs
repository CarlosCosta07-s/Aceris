//! ARM11 application-thread contexts and cooperative scheduling primitives.
//!
//! The scheduler keeps a separate CPU register context for every thread and
//! models the 3DS priority ordering. Process-session SVC handlers validate
//! guest memory and process ResourceLimit policy before creating threads or
//! changing their priorities.

use std::fmt;

use crate::cpu::Arm11Core;
use crate::cpu::state::{CpuStateError, StateReader, StateWriter};

const THREAD_STATE_MAGIC: &[u8; 8] = b"ACTHREAD";
const MAX_SAVE_STATE_THREADS: usize = 512;
const MAX_THREAD_CORE_STATE_BYTES: usize = 64 * 1024;

/// Highest schedulable ARM11 thread priority.
pub const HIGHEST_THREAD_PRIORITY: u8 = 0;

/// Lowest schedulable ARM11 thread priority.
pub const LOWEST_THREAD_PRIORITY: u8 = 0x3F;

/// Processor ID used by the current single-application-core implementation.
pub const APPLICATION_PROCESSOR_ID: i32 = 0;

/// Processor ID allowing the thread to run on any available processor.
/// The current single-core scheduler resolves this to its only emulated core.
pub const ALL_PROCESSORS_ID: i32 = -1;

/// Processor ID meaning the process default core.
pub const DEFAULT_PROCESSOR_ID: i32 = -2;

/// The Old 3DS system core. Applications may create threads there (commonly
/// after APT SetAppCpuTimeLimit); they are time-sliced on the emulated core.
pub const SYSTEM_PROCESSOR_ID: i32 = 1;

/// Internal identifier used by the bootstrap thread.
pub const MAIN_THREAD_ID: ThreadId = ThreadId(1);

/// Internal thread identifier. It is not yet a guest-visible kernel handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadId(u32);

impl ThreadId {
    /// Returns the numeric value of this internal thread identifier.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Rebuilds a thread ID from a validated save-state field.
    pub(crate) const fn from_raw(value: u32) -> Self {
        Self(value)
    }
}

/// Current lifecycle state of an application thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    /// Eligible to be selected by the scheduler. The 3DS CreateThread SVC
    /// makes a newly-created thread Ready immediately.
    Ready,
    /// Currently owns the emulated application CPU.
    Running,
    /// Waiting for a virtual-clock deadline.
    Sleeping { wake_deadline_ns: u64 },
    /// Blocked until a future synchronization object wakes it.
    Waiting,
    /// Thread has permanently exited.
    Exited,
}

/// Public, copyable view of a managed thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadInfo {
    pub id: ThreadId,
    pub entrypoint: u32,
    pub argument: u32,
    pub stack_top: u32,
    pub priority: u8,
    pub processor_id: i32,
    pub state: ThreadState,
}

/// Failures produced by thread creation and scheduling operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadSchedulerError {
    InvalidPriority(i32),
    UnsupportedProcessorId(i32),
    UnalignedArmEntrypoint(u32),
    InvalidStackPointer(u32),
    ThreadIdExhausted,
    UnknownThread(ThreadId),
    InvalidState {
        thread_id: ThreadId,
        state: ThreadState,
        operation: &'static str,
    },
    NoCurrentThread,
    InvalidSleepDuration(i64),
}

impl fmt::Display for ThreadSchedulerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPriority(priority) => write!(
                formatter,
                "thread priority {priority} is outside the supported range 0..=0x3F"
            ),
            Self::UnsupportedProcessorId(processor_id) => write!(
                formatter,
                "processor ID {processor_id} is unavailable in the single-core scheduler"
            ),
            Self::UnalignedArmEntrypoint(address) => write!(
                formatter,
                "ARM thread entrypoint {address:#010x} is not word-aligned"
            ),
            Self::InvalidStackPointer(address) => write!(
                formatter,
                "thread stack top {address:#010x} must be nonzero and 8-byte aligned"
            ),
            Self::ThreadIdExhausted => formatter.write_str("thread identifier space exhausted"),
            Self::UnknownThread(thread_id) => {
                write!(formatter, "unknown thread identifier {}", thread_id.raw())
            }
            Self::InvalidState {
                thread_id,
                state,
                operation,
            } => write!(
                formatter,
                "cannot {operation} thread {} while it is {state:?}",
                thread_id.raw()
            ),
            Self::NoCurrentThread => formatter.write_str("there is no currently running thread"),
            Self::InvalidSleepDuration(duration) => {
                write!(formatter, "unsupported thread sleep duration {duration}")
            }
        }
    }
}

impl std::error::Error for ThreadSchedulerError {}

#[derive(Debug)]
struct ThreadControlBlock {
    info: ThreadInfo,
    core: Arm11Core,
    ready_order: Option<u64>,
}

/// Single-application-core, priority-based cooperative thread scheduler.
///
/// Lower numeric priorities run first. Threads at the same priority are
/// selected in FIFO ready order. Time is virtual and advances only when the
/// caller invokes [\`advance_time\`](Self::advance_time).
#[derive(Debug)]
pub struct Arm11ThreadScheduler {
    /// Monotonic thread IDs map directly to dense slots for fast hot-path lookup.
    threads: Vec<Option<ThreadControlBlock>>,
    current: Option<ThreadId>,
    next_thread_id: u32,
    next_ready_order: u64,
    virtual_time_ns: u64,
}

impl Arm11ThreadScheduler {
    /// Creates a scheduler with the already-running main thread.
    pub fn new(
        main_core: Arm11Core,
        main_priority: i32,
    ) -> std::result::Result<Self, ThreadSchedulerError> {
        let priority = validate_priority(main_priority)?;
        let main_info = ThreadInfo {
            id: MAIN_THREAD_ID,
            entrypoint: main_core.pc(),
            argument: main_core.regs[0],
            stack_top: main_core.regs[13],
            priority,
            processor_id: APPLICATION_PROCESSOR_ID,
            state: ThreadState::Running,
        };
        let main_thread = ThreadControlBlock {
            info: main_info,
            core: main_core,
            ready_order: None,
        };
        let threads = vec![None, Some(main_thread)];

        Ok(Self {
            threads,
            current: Some(MAIN_THREAD_ID),
            next_thread_id: MAIN_THREAD_ID.raw() + 1,
            next_ready_order: 0,
            virtual_time_ns: 0,
        })
    }

    /// Version of the multi-thread ARM11 scheduler snapshot.
    pub const SAVE_STATE_VERSION: u16 = 1;

    /// Serializes every retained thread context plus deterministic scheduler state.
    ///
    /// Process address-space bytes, kernel objects, service queues and GPU/audio
    /// state live outside this component and must be stored in their own sections.
    pub fn encode_save_state(&self) -> std::result::Result<Vec<u8>, CpuStateError> {
        self.validate_save_state_metadata()?;
        let slot_count = u32::try_from(self.threads.len())
            .map_err(|_| CpuStateError::TooManyThreads(u32::MAX))?;
        let mut writer = StateWriter::with_capacity(1024)?;
        writer.write_bytes(THREAD_STATE_MAGIC)?;
        writer.write_u16(Self::SAVE_STATE_VERSION)?;
        writer.write_u32(slot_count)?;
        writer.write_bool(self.current.is_some())?;
        if let Some(current) = self.current {
            writer.write_u32(current.raw())?;
        }
        writer.write_u32(self.next_thread_id)?;
        writer.write_u64(self.next_ready_order)?;
        writer.write_u64(self.virtual_time_ns)?;

        for slot in &self.threads {
            let Some(thread) = slot else {
                writer.write_bool(false)?;
                continue;
            };
            writer.write_bool(true)?;
            writer.write_u32(thread.info.id.raw())?;
            writer.write_u32(thread.info.entrypoint)?;
            writer.write_u32(thread.info.argument)?;
            writer.write_u32(thread.info.stack_top)?;
            writer.write_u8(thread.info.priority)?;
            writer.write_bytes(&thread.info.processor_id.to_le_bytes())?;
            match thread.info.state {
                ThreadState::Ready => writer.write_u8(0)?,
                ThreadState::Running => writer.write_u8(1)?,
                ThreadState::Sleeping { wake_deadline_ns } => {
                    writer.write_u8(2)?;
                    writer.write_u64(wake_deadline_ns)?;
                }
                ThreadState::Waiting => writer.write_u8(3)?,
                ThreadState::Exited => writer.write_u8(4)?,
            }
            writer.write_bool(thread.ready_order.is_some())?;
            if let Some(order) = thread.ready_order {
                writer.write_u64(order)?;
            }

            let core_state = thread.core.encode_save_state()?;
            if core_state.len() > MAX_THREAD_CORE_STATE_BYTES {
                return Err(CpuStateError::InvalidThreadMetadata);
            }
            let core_state_len = u32::try_from(core_state.len())
                .map_err(|_| CpuStateError::InvalidThreadMetadata)?;
            writer.write_u32(core_state_len)?;
            writer.write_bytes(&core_state)?;
        }
        Ok(writer.into_bytes())
    }

    /// Restores all threads and scheduler metadata atomically.
    ///
    /// Every ARM11 core is decoded into a temporary scheduler. This scheduler is
    /// replaced only after all thread contexts and cross-thread invariants pass.
    pub fn restore_save_state(&mut self, encoded: &[u8]) -> std::result::Result<(), CpuStateError> {
        let mut reader = StateReader::new(encoded);
        if reader.read_bytes(8)? != THREAD_STATE_MAGIC {
            return Err(CpuStateError::InvalidMagic);
        }
        let version = reader.read_u16()?;
        if version != Self::SAVE_STATE_VERSION {
            return Err(CpuStateError::UnsupportedVersion(version));
        }

        let slot_count = reader.read_u32()?;
        if slot_count < 2 {
            return Err(CpuStateError::InvalidThreadMetadata);
        }
        if slot_count as usize > MAX_SAVE_STATE_THREADS + 1 {
            return Err(CpuStateError::TooManyThreads(slot_count - 1));
        }
        let current = if reader.read_bool()? {
            Some(ThreadId(reader.read_u32()?))
        } else {
            None
        };
        let next_thread_id = reader.read_u32()?;
        let next_ready_order = reader.read_u64()?;
        let virtual_time_ns = reader.read_u64()?;

        let mut threads = Vec::new();
        threads
            .try_reserve_exact(slot_count as usize)
            .map_err(|_| CpuStateError::AllocationFailed)?;
        threads.resize_with(slot_count as usize, || None);

        for (slot_index, slot) in threads.iter_mut().enumerate() {
            if !reader.read_bool()? {
                continue;
            }
            let id = ThreadId(reader.read_u32()?);
            let entrypoint = reader.read_u32()?;
            let argument = reader.read_u32()?;
            let stack_top = reader.read_u32()?;
            let priority = reader.read_u8()?;
            let processor_bytes = reader.read_bytes(4)?;
            let processor_id = i32::from_le_bytes([
                processor_bytes[0],
                processor_bytes[1],
                processor_bytes[2],
                processor_bytes[3],
            ]);
            let state_tag = reader.read_u8()?;
            let state = match state_tag {
                0 => ThreadState::Ready,
                1 => ThreadState::Running,
                2 => ThreadState::Sleeping {
                    wake_deadline_ns: reader.read_u64()?,
                },
                3 => ThreadState::Waiting,
                4 => ThreadState::Exited,
                value => return Err(CpuStateError::InvalidThreadState(value)),
            };
            let ready_order = if reader.read_bool()? {
                Some(reader.read_u64()?)
            } else {
                None
            };

            let core_state_len = reader.read_u32()? as usize;
            if core_state_len > MAX_THREAD_CORE_STATE_BYTES {
                return Err(CpuStateError::InvalidThreadMetadata);
            }
            let core_state = reader.read_bytes(core_state_len)?;
            let mut core = Arm11Core::new();
            core.restore_save_state(core_state)?;

            *slot = Some(ThreadControlBlock {
                info: ThreadInfo {
                    id,
                    entrypoint,
                    argument,
                    stack_top,
                    priority,
                    processor_id,
                    state,
                },
                core,
                ready_order,
            });

            if id.raw() as usize != slot_index {
                return Err(CpuStateError::InvalidThreadMetadata);
            }
        }

        reader.finish()?;
        let restored = Self {
            threads,
            current,
            next_thread_id,
            next_ready_order,
            virtual_time_ns,
        };
        restored.validate_save_state_metadata()?;
        *self = restored;
        Ok(())
    }

    fn validate_save_state_metadata(&self) -> std::result::Result<(), CpuStateError> {
        if self.threads.len() < 2
            || self.threads.len() > MAX_SAVE_STATE_THREADS + 1
            || self.threads[0].is_some()
            || self.threads[MAIN_THREAD_ID.raw() as usize].is_none()
            || self.next_thread_id < self.threads.len() as u32
            || self.next_thread_id <= MAIN_THREAD_ID.raw()
        {
            return Err(CpuStateError::InvalidThreadMetadata);
        }

        let mut running_count = 0usize;
        let mut ready_count = 0usize;
        for (slot_index, slot) in self.threads.iter().enumerate().skip(1) {
            let Some(thread) = slot else {
                continue;
            };
            let info = thread.info;
            if info.id.raw() as usize != slot_index
                || info.priority > LOWEST_THREAD_PRIORITY
                || info.processor_id != APPLICATION_PROCESSOR_ID
                || info.stack_top == 0
                || info.stack_top & 7 != 0
                || (!thread.core.cpsr.thumb() && info.entrypoint & 3 != 0)
                || (thread.core.cpsr.thumb() && info.entrypoint & 1 != 0)
            {
                return Err(CpuStateError::InvalidThreadMetadata);
            }

            match (info.state, thread.ready_order) {
                (ThreadState::Ready, Some(order)) => {
                    ready_count += 1;
                    if order > self.next_ready_order {
                        return Err(CpuStateError::InvalidThreadMetadata);
                    }
                }
                (ThreadState::Running, None) => {
                    running_count += 1;
                    if self.current != Some(info.id) {
                        return Err(CpuStateError::InvalidThreadMetadata);
                    }
                }
                (
                    ThreadState::Sleeping { .. } | ThreadState::Waiting | ThreadState::Exited,
                    None,
                ) => {}
                _ => return Err(CpuStateError::InvalidThreadMetadata),
            }
        }

        match self.current {
            Some(current) => {
                if running_count != 1
                    || self
                        .threads
                        .get(current.raw() as usize)
                        .and_then(Option::as_ref)
                        .is_none_or(|thread| thread.info.state != ThreadState::Running)
                {
                    return Err(CpuStateError::InvalidThreadMetadata);
                }
            }
            None if running_count != 0 || ready_count != 0 => {
                return Err(CpuStateError::InvalidThreadMetadata);
            }
            None => {}
        }
        Ok(())
    }

    /// Creates a separate ARM/Thumb CPU context in the Created state.
    ///
    /// Processor ID 0 selects the currently modelled application core.
    /// Processor ID -1 allows any processor; with one emulated core it resolves
    /// to core 0. Processor ID -2 resolves to the process default (currently
    /// core 0). Processor ID 1 (the Old 3DS system core) is accepted and its
    /// thread is time-sliced on core 0, as long-standing HLE emulators do, so
    /// titles that move work to the system core keep running. New 3DS cores
    /// 2 and 3 are rejected because no New 3DS profile is emulated.
    ///
    /// The caller must validate that the entrypoint is executable and that the
    /// supplied stack range is mapped writable before starting this thread.
    pub fn create_thread(
        &mut self,
        entrypoint: u32,
        argument: u32,
        stack_top: u32,
        priority: i32,
        processor_id: i32,
    ) -> std::result::Result<ThreadId, ThreadSchedulerError> {
        let priority = validate_priority(priority)?;
        let resolved_processor_id = match processor_id {
            APPLICATION_PROCESSOR_ID
            | SYSTEM_PROCESSOR_ID
            | ALL_PROCESSORS_ID
            | DEFAULT_PROCESSOR_ID => APPLICATION_PROCESSOR_ID,
            other => return Err(ThreadSchedulerError::UnsupportedProcessorId(other)),
        };

        if stack_top == 0 || stack_top & 7 != 0 {
            return Err(ThreadSchedulerError::InvalidStackPointer(stack_top));
        }

        let thumb = entrypoint & 1 != 0;
        let instruction_address = entrypoint & !1;
        if !thumb && instruction_address & 3 != 0 {
            return Err(ThreadSchedulerError::UnalignedArmEntrypoint(
                instruction_address,
            ));
        }

        let id = ThreadId(self.next_thread_id);
        self.next_thread_id = self
            .next_thread_id
            .checked_add(1)
            .ok_or(ThreadSchedulerError::ThreadIdExhausted)?;

        let mut core = Arm11Core::new();
        // The HLE kernel hands user threads a VFP the way the real kernel does.
        core.enable_vfp();
        core.set_pc(instruction_address);
        core.regs[0] = argument;
        core.regs[13] = stack_top;
        core.cpsr.set_thumb(thumb);

        let order = self.allocate_ready_order();
        let info = ThreadInfo {
            id,
            entrypoint: instruction_address,
            argument,
            stack_top,
            priority,
            processor_id: resolved_processor_id,
            state: ThreadState::Ready,
        };
        self.insert_thread(
            id,
            ThreadControlBlock {
                info,
                core,
                ready_order: Some(order),
            },
        );
        self.reschedule_if_needed();
        Ok(id)
    }

    /// Returns a thread's current priority.
    pub fn priority(&self, id: ThreadId) -> std::result::Result<u8, ThreadSchedulerError> {
        self.thread(id)
            .map(|thread| thread.info.priority)
            .ok_or(ThreadSchedulerError::UnknownThread(id))
    }

    /// Changes a thread's priority and immediately checks for priority preemption.
    pub fn set_priority(
        &mut self,
        id: ThreadId,
        priority: i32,
    ) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let priority = validate_priority(priority)?;
        let thread = self
            .thread_mut(id)
            .ok_or(ThreadSchedulerError::UnknownThread(id))?;
        if thread.info.state == ThreadState::Exited {
            return Err(ThreadSchedulerError::InvalidState {
                thread_id: id,
                state: thread.info.state,
                operation: "change priority for",
            });
        }
        thread.info.priority = priority;
        self.reschedule_if_needed();
        Ok(self.current)
    }

    /// Yields the current thread and chooses the highest-priority Ready thread.
    ///
    /// Equal-priority threads rotate in FIFO order. If no other thread is
    /// ready, the yielding thread is selected again.
    pub fn yield_current(&mut self) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let id = self.current.ok_or(ThreadSchedulerError::NoCurrentThread)?;
        let order = self.allocate_ready_order();
        let current = self.thread_mut(id).expect("current thread must exist");
        current.info.state = ThreadState::Ready;
        current.ready_order = Some(order);
        self.current = None;
        self.schedule_next();
        Ok(self.current)
    }

    /// Terminates a thread from any scheduler state and selects another Ready
    /// thread when the terminated thread was current.
    pub fn terminate_thread(
        &mut self,
        id: ThreadId,
    ) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let thread = self
            .thread_mut(id)
            .ok_or(ThreadSchedulerError::UnknownThread(id))?;
        if thread.info.state == ThreadState::Exited {
            return Err(ThreadSchedulerError::InvalidState {
                thread_id: id,
                state: ThreadState::Exited,
                operation: "terminate",
            });
        }

        thread.info.state = ThreadState::Exited;
        thread.ready_order = None;
        if self.current == Some(id) {
            self.current = None;
            self.schedule_next();
        }
        Ok(self.current)
    }

    /// Exits the current thread and selects another Ready thread, if one exists.
    pub fn exit_current(&mut self) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let id = self.current.ok_or(ThreadSchedulerError::NoCurrentThread)?;
        self.terminate_thread(id)
    }

    /// Reclaims a terminated non-main thread after its last kernel handle closes.
    ///
    /// Thread identifiers are monotonically allocated and never reused, so
    /// removing this saved context cannot make a stale identifier alias a new
    /// thread. The main thread context remains available for process diagnostics.
    pub fn reap_exited_thread(&mut self, id: ThreadId) -> bool {
        if id == MAIN_THREAD_ID || self.current == Some(id) {
            return false;
        }
        if self
            .thread(id)
            .is_none_or(|thread| thread.info.state != ThreadState::Exited)
        {
            return false;
        }
        self.threads
            .get_mut(id.raw() as usize)
            .and_then(Option::take)
            .is_some()
    }

    /// Blocks the current thread until it is explicitly woken.
    pub fn wait_current(&mut self) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let id = self.current.ok_or(ThreadSchedulerError::NoCurrentThread)?;
        let current = self.thread_mut(id).expect("current thread must exist");
        current.info.state = ThreadState::Waiting;
        current.ready_order = None;
        self.current = None;
        self.schedule_next();
        Ok(self.current)
    }

    /// Wakes a thread that is in the Waiting state.
    pub fn wake_thread(
        &mut self,
        id: ThreadId,
    ) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        let state = self
            .thread(id)
            .ok_or(ThreadSchedulerError::UnknownThread(id))?
            .info
            .state;
        if state != ThreadState::Waiting {
            return Err(ThreadSchedulerError::InvalidState {
                thread_id: id,
                state,
                operation: "wake",
            });
        }

        let order = self.allocate_ready_order();
        let thread = self.thread_mut(id).expect("thread was checked above");
        thread.info.state = ThreadState::Ready;
        thread.ready_order = Some(order);
        self.reschedule_if_needed();
        Ok(self.current)
    }

    /// Sleeps the current thread for a virtual duration in nanoseconds.
    ///
    /// Values 0, -1 and -2 are the documented yield forms. On this single-core
    /// scheduler they all yield locally; migration semantics are not modelled.
    pub fn sleep_current(
        &mut self,
        nanoseconds: i64,
    ) -> std::result::Result<Option<ThreadId>, ThreadSchedulerError> {
        match nanoseconds {
            -2..=0 => self.yield_current(),
            value if value > 0 => {
                let id = self.current.ok_or(ThreadSchedulerError::NoCurrentThread)?;
                let deadline = self.virtual_time_ns.saturating_add(value as u64);
                let current = self.thread_mut(id).expect("current thread must exist");
                current.info.state = ThreadState::Sleeping {
                    wake_deadline_ns: deadline,
                };
                current.ready_order = None;
                self.current = None;
                self.schedule_next();
                Ok(self.current)
            }
            value => Err(ThreadSchedulerError::InvalidSleepDuration(value)),
        }
    }

    /// Earliest wake deadline of a sleeping thread.
    pub fn next_sleep_deadline(&self) -> Option<u64> {
        self.threads
            .iter()
            .flatten()
            .filter_map(|thread| match thread.info.state {
                ThreadState::Sleeping { wake_deadline_ns } => Some(wake_deadline_ns),
                _ => None,
            })
            .min()
    }

    /// Advances virtual time and wakes every thread whose sleep deadline passed.
    pub fn advance_time(&mut self, nanoseconds: u64) -> Option<ThreadId> {
        self.virtual_time_ns = self.virtual_time_ns.saturating_add(nanoseconds);
        let expired = self
            .threads
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let thread = slot.as_ref()?;
                match thread.info.state {
                    ThreadState::Sleeping { wake_deadline_ns }
                        if wake_deadline_ns <= self.virtual_time_ns =>
                    {
                        Some(ThreadId(index as u32))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();

        for id in expired {
            let order = self.allocate_ready_order();
            let thread = self.thread_mut(id).expect("expired thread must exist");
            thread.info.state = ThreadState::Ready;
            thread.ready_order = Some(order);
        }

        self.reschedule_if_needed();
        self.current
    }

    /// Returns immutable information about one thread.
    pub fn thread_info(&self, id: ThreadId) -> Option<ThreadInfo> {
        self.thread(id).map(|thread| thread.info)
    }

    /// Returns the currently selected thread identifier.
    pub const fn current_thread_id(&self) -> Option<ThreadId> {
        self.current
    }

    /// Returns the virtual scheduler clock in nanoseconds.
    pub const fn virtual_time_ns(&self) -> u64 {
        self.virtual_time_ns
    }

    /// Resolves a guest-visible handle to an internal thread identifier.
    ///
    /// This bootstrap implementation uses stable, monotonically allocated
    /// identifiers as opaque process-local handles. A randomized kernel
    /// handle table and handle closing semantics are not implemented yet.
    pub fn thread_id_for_handle(&self, handle: u32) -> Option<ThreadId> {
        let id = ThreadId(handle);
        self.thread(id).is_some().then_some(id)
    }

    /// Returns a thread's mutable saved CPU context.
    pub fn core_mut(&mut self, id: ThreadId) -> Option<&mut Arm11Core> {
        self.thread_mut(id).map(|thread| &mut thread.core)
    }

    /// Returns a thread's saved CPU context.
    pub fn core(&self, id: ThreadId) -> Option<&Arm11Core> {
        self.thread(id).map(|thread| &thread.core)
    }

    /// Returns the selected thread's CPU context, if a thread is running.
    pub fn current_core(&self) -> Option<&Arm11Core> {
        self.current.and_then(|id| self.core(id))
    }

    /// Returns the selected thread's mutable CPU context.
    pub fn current_core_mut(&mut self) -> Option<&mut Arm11Core> {
        let id = self.current?;
        self.thread_mut(id).map(|thread| &mut thread.core)
    }

    /// Returns the number of known threads, including exited threads.
    pub fn thread_count(&self) -> usize {
        self.threads.iter().filter(|slot| slot.is_some()).count()
    }

    /// Returns the number of threads which have not completed or been terminated.
    pub fn live_thread_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|slot| {
                slot.as_ref()
                    .is_some_and(|thread| thread.info.state != ThreadState::Exited)
            })
            .count()
    }

    /// Iterates the stable identifiers of every context still owned by this process.
    ///
    /// Exited contexts remain visible until their final kernel handle is closed.
    /// Process teardown uses this snapshot to terminate and then reap every
    /// remaining non-main context without relying on contiguous live IDs.
    pub fn thread_ids(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.threads
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|_| ThreadId(index as u32)))
    }

    #[inline]
    fn thread(&self, id: ThreadId) -> Option<&ThreadControlBlock> {
        self.threads.get(id.raw() as usize)?.as_ref()
    }

    #[inline]
    fn thread_mut(&mut self, id: ThreadId) -> Option<&mut ThreadControlBlock> {
        self.threads.get_mut(id.raw() as usize)?.as_mut()
    }

    fn insert_thread(&mut self, id: ThreadId, thread: ThreadControlBlock) {
        let index = id.raw() as usize;
        if index >= self.threads.len() {
            self.threads.resize_with(index + 1, || None);
        }
        debug_assert!(self.threads[index].is_none());
        self.threads[index] = Some(thread);
    }

    fn allocate_ready_order(&mut self) -> u64 {
        let order = self.next_ready_order;
        self.next_ready_order = self.next_ready_order.saturating_add(1);
        order
    }

    fn best_ready_thread(&self) -> Option<ThreadId> {
        self.threads
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let thread = slot.as_ref()?;
                (thread.info.state == ThreadState::Ready)
                    .then_some((ThreadId(index as u32), thread))
            })
            .min_by_key(|(_, thread)| {
                (thread.info.priority, thread.ready_order.unwrap_or(u64::MAX))
            })
            .map(|(id, _)| id)
    }

    fn schedule_next(&mut self) {
        if self.current.is_some() {
            return;
        }
        if let Some(id) = self.best_ready_thread() {
            let thread = self.thread_mut(id).expect("ready thread must exist");
            thread.info.state = ThreadState::Running;
            thread.ready_order = None;
            self.current = Some(id);
        }
    }

    fn reschedule_if_needed(&mut self) {
        let Some(current_id) = self.current else {
            self.schedule_next();
            return;
        };
        let current_priority = self
            .thread(current_id)
            .expect("current thread must exist")
            .info
            .priority;
        let Some(ready_id) = self.best_ready_thread() else {
            return;
        };
        let ready_priority = self
            .thread(ready_id)
            .expect("ready thread must exist")
            .info
            .priority;

        if ready_priority < current_priority {
            let order = self.allocate_ready_order();
            let current = self
                .thread_mut(current_id)
                .expect("current thread must exist");
            current.info.state = ThreadState::Ready;
            current.ready_order = Some(order);
            self.current = None;
            self.schedule_next();
        }
    }
}

fn validate_priority(priority: i32) -> std::result::Result<u8, ThreadSchedulerError> {
    if !(i32::from(HIGHEST_THREAD_PRIORITY)..=i32::from(LOWEST_THREAD_PRIORITY)).contains(&priority)
    {
        return Err(ThreadSchedulerError::InvalidPriority(priority));
    }
    Ok(priority as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_core() -> Arm11Core {
        let mut core = Arm11Core::new();
        core.set_pc(0x0010_0000);
        core.regs[13] = 0x1000_0000;
        core
    }

    fn scheduler_with_priority(priority: i32) -> Arm11ThreadScheduler {
        Arm11ThreadScheduler::new(main_core(), priority).unwrap()
    }

    fn scheduler() -> Arm11ThreadScheduler {
        scheduler_with_priority(0x30)
    }

    fn create(scheduler: &mut Arm11ThreadScheduler, entrypoint: u32, priority: i32) -> ThreadId {
        scheduler
            .create_thread(entrypoint, 0x1234, 0x2000_1000, priority, 0)
            .unwrap()
    }

    #[test]
    fn scheduler_save_state_round_trips_multiple_thread_contexts_and_wait_states() {
        let mut original = scheduler_with_priority(0x10);
        let ready_thread = create(&mut original, 0x0020_0000, 0x20);
        let waiting_thread = create(&mut original, 0x0030_0000, 0x30);
        original.core_mut(MAIN_THREAD_ID).unwrap().regs[4] = 0xAAAA_5555;
        original.core_mut(ready_thread).unwrap().regs[5] = 0x1234_5678;
        original.core_mut(waiting_thread).unwrap().regs[6] = 0x8765_4321;

        original.sleep_current(500).unwrap();
        assert_eq!(original.current_thread_id(), Some(ready_thread));
        original.wait_current().unwrap();
        assert_eq!(original.current_thread_id(), Some(waiting_thread));
        original.wait_current().unwrap();
        assert_eq!(original.current_thread_id(), None);
        original.wake_thread(ready_thread).unwrap();
        original.wake_thread(waiting_thread).unwrap();
        original.advance_time(100);

        let encoded = original.encode_save_state().unwrap();
        let mut restored = scheduler();
        restored.restore_save_state(&encoded).unwrap();

        assert_eq!(restored.current_thread_id(), original.current_thread_id());
        assert_eq!(restored.virtual_time_ns(), original.virtual_time_ns());
        assert_eq!(restored.thread_count(), original.thread_count());
        for id in original.thread_ids() {
            assert_eq!(restored.thread_info(id), original.thread_info(id));
            assert_eq!(
                restored.core(id).unwrap().encode_save_state().unwrap(),
                original.core(id).unwrap().encode_save_state().unwrap()
            );
        }
        assert_eq!(restored.encode_save_state().unwrap(), encoded);
    }

    #[test]
    fn malformed_scheduler_state_does_not_replace_the_active_scheduler() {
        let mut scheduler = scheduler();
        let extra = create(&mut scheduler, 0x0020_0000, 0x30);
        scheduler.core_mut(extra).unwrap().regs[7] = 0xDEAD_BEEF;
        let before = scheduler.encode_save_state().unwrap();

        assert!(
            scheduler
                .restore_save_state(&before[..before.len() - 1])
                .is_err()
        );
        assert_eq!(scheduler.encode_save_state().unwrap(), before);

        let mut bad_count = before.clone();
        bad_count[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(scheduler.restore_save_state(&bad_count).is_err());
        assert_eq!(scheduler.encode_save_state().unwrap(), before);

        let mut trailing = before.clone();
        trailing.push(0);
        assert!(scheduler.restore_save_state(&trailing).is_err());
        assert_eq!(scheduler.encode_save_state().unwrap(), before);
    }

    #[test]
    fn main_thread_starts_running_with_its_own_context() {
        let scheduler = scheduler();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
        assert_eq!(scheduler.current_core().unwrap().pc(), 0x0010_0000);
        assert_eq!(
            scheduler.thread_info(MAIN_THREAD_ID).unwrap().state,
            ThreadState::Running
        );
    }

    #[test]
    fn created_threads_have_the_vfp_enabled() {
        let mut scheduler = scheduler();
        let id = create(&mut scheduler, 0x0020_0000, 0x30);
        let core = scheduler.core(id).unwrap();
        assert!(core.vfp().enabled());
        assert!(core.cp15().vfp_access_enabled());
    }

    #[test]
    fn creates_an_independent_arm_thread_context() {
        let mut scheduler = scheduler();
        let id = create(&mut scheduler, 0x0020_0000, 0x30);
        let core = scheduler.core(id).unwrap();

        assert_eq!(core.pc(), 0x0020_0000);
        assert_eq!(core.regs[0], 0x1234);
        assert_eq!(core.regs[13], 0x2000_1000);
        assert!(!core.cpsr.thumb());
        assert_eq!(scheduler.thread_info(id).unwrap().state, ThreadState::Ready);
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
    }

    #[test]
    fn initializes_thumb_thread_context_from_entrypoint_bit_zero() {
        let mut scheduler = scheduler();
        let id = create(&mut scheduler, 0x0020_0001, 0x20);
        let core = scheduler.core(id).unwrap();

        assert_eq!(core.pc(), 0x0020_0000);
        assert!(core.cpsr.thumb());
    }

    #[test]
    fn default_processor_id_resolves_to_the_application_core() {
        let mut scheduler = scheduler();
        let id = scheduler
            .create_thread(0x0020_0000, 0, 0x2000_1000, 0x20, DEFAULT_PROCESSOR_ID)
            .unwrap();
        assert_eq!(
            scheduler.thread_info(id).unwrap().processor_id,
            APPLICATION_PROCESSOR_ID
        );
    }

    #[test]
    fn all_processor_id_resolves_to_the_only_emulated_core() {
        let mut scheduler = scheduler();
        let id = scheduler
            .create_thread(0x0020_0000, 0, 0x2000_1000, 0x20, ALL_PROCESSORS_ID)
            .unwrap();
        assert_eq!(
            scheduler.thread_info(id).unwrap().processor_id,
            APPLICATION_PROCESSOR_ID
        );
    }

    #[test]
    fn rejects_unavailable_processor_ids() {
        let mut scheduler = scheduler();
        assert_eq!(
            scheduler.create_thread(0x0020_0000, 0, 0x2000_1000, 0x20, 2),
            Err(ThreadSchedulerError::UnsupportedProcessorId(2))
        );
        assert_eq!(
            scheduler.create_thread(0x0020_0000, 0, 0x2000_1000, 0x20, 3),
            Err(ThreadSchedulerError::UnsupportedProcessorId(3))
        );
    }

    #[test]
    fn system_core_threads_are_time_sliced_on_the_application_core() {
        let mut scheduler = scheduler();
        let id = scheduler
            .create_thread(0x0020_0000, 0, 0x2000_1000, 0x20, SYSTEM_PROCESSOR_ID)
            .unwrap();
        assert_eq!(
            scheduler.thread_info(id).unwrap().processor_id,
            APPLICATION_PROCESSOR_ID
        );
    }

    #[test]
    fn rejects_invalid_priority_and_stack_alignment() {
        let mut scheduler = scheduler();
        assert_eq!(
            scheduler.create_thread(0x0020_0000, 0, 0x2000_1000, 0x40, 0),
            Err(ThreadSchedulerError::InvalidPriority(0x40))
        );
        assert_eq!(
            scheduler.create_thread(0x0020_0000, 0, 0x2000_1004, 0x20, 0),
            Err(ThreadSchedulerError::InvalidStackPointer(0x2000_1004))
        );
    }

    #[test]
    fn rejects_unaligned_arm_entrypoints_but_accepts_thumb_entrypoints() {
        let mut scheduler = scheduler();
        assert_eq!(
            scheduler.create_thread(0x0020_0002, 0, 0x2000_1000, 0x20, 0),
            Err(ThreadSchedulerError::UnalignedArmEntrypoint(0x0020_0002))
        );
        assert!(
            scheduler
                .create_thread(0x0020_0003, 0, 0x2000_1000, 0x20, 0)
                .is_ok()
        );
    }

    #[test]
    fn lower_numeric_priority_preempts_the_current_thread() {
        let mut scheduler = scheduler();
        let normal = create(&mut scheduler, 0x0020_0000, 0x30);
        let urgent = create(&mut scheduler, 0x0030_0000, 0x10);

        assert_eq!(scheduler.current_thread_id(), Some(urgent));
        assert_eq!(
            scheduler.thread_info(normal).unwrap().state,
            ThreadState::Ready
        );
        assert_eq!(
            scheduler.thread_info(MAIN_THREAD_ID).unwrap().state,
            ThreadState::Ready
        );
    }

    #[test]
    fn equal_priority_threads_are_selected_in_fifo_ready_order() {
        let mut scheduler = scheduler_with_priority(0x20);
        let first = create(&mut scheduler, 0x0020_0000, 0x20);
        let second = create(&mut scheduler, 0x0030_0000, 0x20);

        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));

        scheduler.yield_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(first));
        scheduler.yield_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(second));
        scheduler.yield_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
    }

    #[test]
    fn changing_a_ready_threads_priority_can_preempt() {
        let mut scheduler = scheduler();
        let other = create(&mut scheduler, 0x0020_0000, 0x30);
        scheduler.set_priority(other, 0x10).unwrap();

        assert_eq!(scheduler.current_thread_id(), Some(other));
        assert_eq!(scheduler.priority(other).unwrap(), 0x10);
    }

    #[test]
    fn exited_threads_are_not_returned_to_the_ready_queue() {
        let mut scheduler = scheduler();
        let other = create(&mut scheduler, 0x0020_0000, 0x20);

        assert_eq!(scheduler.current_thread_id(), Some(other));
        assert_eq!(scheduler.exit_current().unwrap(), Some(MAIN_THREAD_ID));

        assert_eq!(
            scheduler.thread_info(other).unwrap().state,
            ThreadState::Exited
        );
        assert_eq!(
            scheduler.set_priority(other, 0x10),
            Err(ThreadSchedulerError::InvalidState {
                thread_id: other,
                state: ThreadState::Exited,
                operation: "change priority for",
            })
        );
    }

    #[test]
    fn terminate_thread_removes_ready_and_waiting_threads_from_schedule() {
        let mut scheduler = scheduler_with_priority(0x30);
        let ready = create(&mut scheduler, 0x0020_0000, 0x30);
        scheduler.terminate_thread(ready).unwrap();
        assert_eq!(
            scheduler.thread_info(ready).unwrap().state,
            ThreadState::Exited
        );
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));

        let waiting = create(&mut scheduler, 0x0030_0000, 0x30);
        scheduler.yield_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(waiting));
        scheduler.wait_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
        assert_eq!(
            scheduler.thread_info(waiting).unwrap().state,
            ThreadState::Waiting
        );

        scheduler.terminate_thread(waiting).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
        assert_eq!(
            scheduler.thread_info(waiting).unwrap().state,
            ThreadState::Exited
        );
    }

    #[test]
    fn reaps_only_exited_non_main_threads() {
        let mut scheduler = scheduler();
        let id = create(&mut scheduler, 0x0020_0000, 0x30);

        assert!(!scheduler.reap_exited_thread(id));
        assert!(!scheduler.reap_exited_thread(MAIN_THREAD_ID));
        scheduler.terminate_thread(id).unwrap();
        assert!(scheduler.reap_exited_thread(id));
        assert!(scheduler.thread_info(id).is_none());
        assert_eq!(scheduler.thread_count(), 1);
        assert!(!scheduler.reap_exited_thread(id));
    }

    #[test]
    fn dense_thread_slots_keep_monotonic_ids_after_reaping() {
        let mut scheduler = scheduler();
        let first = create(&mut scheduler, 0x0020_0000, 0x30);

        assert_eq!(first.raw(), 2);
        scheduler.terminate_thread(first).unwrap();
        assert!(scheduler.reap_exited_thread(first));
        assert_eq!(scheduler.thread_count(), 1);
        assert_eq!(scheduler.thread_id_for_handle(first.raw()), None);

        let second = create(&mut scheduler, 0x0030_0000, 0x30);
        assert_eq!(second.raw(), 3);
        assert_eq!(
            scheduler.thread_info(second).unwrap().entrypoint,
            0x0030_0000
        );
        assert!(scheduler.core(second).is_some());
        assert_eq!(scheduler.thread_count(), 2);
    }

    #[test]
    fn sleeping_threads_wake_only_after_the_virtual_deadline() {
        let mut scheduler = scheduler_with_priority(0x10);
        let other = create(&mut scheduler, 0x0020_0000, 0x20);
        scheduler.sleep_current(100).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(other));
        assert!(matches!(
            scheduler.thread_info(MAIN_THREAD_ID).unwrap().state,
            ThreadState::Sleeping {
                wake_deadline_ns: 100
            }
        ));

        scheduler.advance_time(99);
        assert_eq!(scheduler.current_thread_id(), Some(other));
        scheduler.advance_time(1);
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
        assert_eq!(
            scheduler.thread_info(MAIN_THREAD_ID).unwrap().state,
            ThreadState::Running
        );
    }

    #[test]
    fn zero_and_documented_negative_sleep_values_yield() {
        let mut scheduler = scheduler();
        let other = create(&mut scheduler, 0x0020_0000, 0x30);
        scheduler.sleep_current(0).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(other));
        scheduler.sleep_current(-1).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
        scheduler.sleep_current(-2).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(other));
    }

    #[test]
    fn waiting_threads_resume_only_when_woken() {
        let mut scheduler = scheduler_with_priority(0x10);
        let other = create(&mut scheduler, 0x0020_0000, 0x20);
        scheduler.wait_current().unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(other));
        assert_eq!(
            scheduler.thread_info(MAIN_THREAD_ID).unwrap().state,
            ThreadState::Waiting
        );

        scheduler.wake_thread(MAIN_THREAD_ID).unwrap();
        assert_eq!(scheduler.current_thread_id(), Some(MAIN_THREAD_ID));
    }

    #[test]
    fn unsupported_sleep_values_are_rejected() {
        let mut scheduler = scheduler();
        assert_eq!(
            scheduler.sleep_current(-3),
            Err(ThreadSchedulerError::InvalidSleepDuration(-3))
        );
    }
}
