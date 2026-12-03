//! ARM11 supervisor-call identifiers and process state.
//!
//! SVC argument registers are dispatched by Arm11ProcessSession, which has
//! access to the address space and scheduler needed to validate operations.

/// Connects to a kernel-visible service-manager port.
pub const SVC_CONNECT_TO_PORT: u32 = 0x2D;

/// Replies to a server session request and waits for the next one.
pub const SVC_REPLY_AND_RECEIVE: u32 = 0x4F;

/// Lists live process IDs.
pub const SVC_GET_PROCESS_LIST: u32 = 0x65;

/// Terminates a process through its handle.
pub const SVC_TERMINATE_PROCESS: u32 = 0x76;

/// Sets resource-limit maxima.
pub const SVC_SET_RESOURCE_LIMIT_LIMIT_VALUES: u32 = 0x79;

/// Privileged kernel state changes.
pub const SVC_KERNEL_SET_STATE: u32 = 0x7C;

/// Converts a virtual address to its physical address.
pub const SVC_CONVERT_VA_TO_PA: u32 = 0x90;

/// Creates a server/client port pair.
pub const SVC_CREATE_PORT: u32 = 0x47;

/// Creates a client session on a client port.
pub const SVC_CREATE_SESSION_TO_PORT: u32 = 0x48;

/// Creates a connected anonymous server/client session pair.
pub const SVC_CREATE_SESSION: u32 = 0x49;

/// Accepts the oldest pending client connection from a server port.
pub const SVC_ACCEPT_SESSION: u32 = 0x4A;

/// Invalidates a process data-cache range.
pub const SVC_INVALIDATE_PROCESS_DATA_CACHE: u32 = 0x52;

/// Writes back a process data-cache range to its backing memory.
pub const SVC_STORE_PROCESS_DATA_CACHE: u32 = 0x53;

/// Writes back and invalidates a process data-cache range.
pub const SVC_FLUSH_PROCESS_DATA_CACHE: u32 = 0x54;

/// Binds an event or semaphore handle to an ARM11 interrupt.
pub const SVC_BIND_INTERRUPT: u32 = 0x50;

/// Removes an event or semaphore binding from an ARM11 interrupt.
pub const SVC_UNBIND_INTERRUPT: u32 = 0x51;

/// Sends the IPC command buffer through a client session handle.
pub const SVC_SEND_SYNC_REQUEST: u32 = 0x32;

/// Control process memory mappings (allocation and release).
pub const SVC_CONTROL_MEMORY: u32 = 0x01;

/// Query process virtual-memory mappings.
pub const SVC_QUERY_MEMORY: u32 = 0x02;

/// Exit the current process.
pub const SVC_EXIT_PROCESS: u32 = 0x03;

/// Create a new thread in the current process.
pub const SVC_CREATE_THREAD: u32 = 0x08;

/// Exit the current thread.
pub const SVC_EXIT_THREAD: u32 = 0x09;

/// Yield or sleep the current thread.
pub const SVC_SLEEP_THREAD: u32 = 0x0A;

/// Get the priority of a thread.
pub const SVC_GET_THREAD_PRIORITY: u32 = 0x0B;

/// Set the priority of a thread.
pub const SVC_SET_THREAD_PRIORITY: u32 = 0x0C;

/// Return the current application processor ID.
pub const SVC_GET_PROCESSOR_ID: u32 = 0x11;

/// Create a process-local mutex synchronization object.
pub const SVC_CREATE_MUTEX: u32 = 0x13;

/// Release a mutex owned by the calling thread.
pub const SVC_RELEASE_MUTEX: u32 = 0x14;

/// Create a process-local semaphore synchronization object.
pub const SVC_CREATE_SEMAPHORE: u32 = 0x15;

/// Release semaphore units and report the number of awakened threads.
pub const SVC_RELEASE_SEMAPHORE: u32 = 0x16;

/// Create a process-local timer synchronization object.
pub const SVC_CREATE_TIMER: u32 = 0x1A;

/// Arm or re-arm a process-local timer.
pub const SVC_SET_TIMER: u32 = 0x1B;

/// Stop future timer expirations.
pub const SVC_CANCEL_TIMER: u32 = 0x1C;

/// Clear a timer's signaled state.
pub const SVC_CLEAR_TIMER: u32 = 0x1D;

/// Create an anonymous process-local shared-memory block.
pub const SVC_CREATE_MEMORY_BLOCK: u32 = 0x1E;

/// Map a process-local shared-memory block into the current address space.
pub const SVC_MAP_MEMORY_BLOCK: u32 = 0x1F;

/// Unmap a previously mapped shared-memory block.
pub const SVC_UNMAP_MEMORY_BLOCK: u32 = 0x20;

/// Print a debug string (r0 = pointer, r1 = length); retail kernels ignore it.
pub const SVC_OUTPUT_DEBUG_STRING: u32 = 0x3D;

/// Create a process-local event synchronization object.
pub const SVC_CREATE_EVENT: u32 = 0x17;

/// Set an event synchronization object to the signaled state.
pub const SVC_SIGNAL_EVENT: u32 = 0x18;

/// Clear an event synchronization object's signaled state.
pub const SVC_CLEAR_EVENT: u32 = 0x19;

/// Create a process-local address-arbiter synchronization object.
pub const SVC_CREATE_ADDRESS_ARBITER: u32 = 0x21;

/// Arbitrate on an address using a process-local address arbiter.
pub const SVC_ARBITRATE_ADDRESS: u32 = 0x22;

/// Close a process-local kernel object handle.
pub const SVC_CLOSE_HANDLE: u32 = 0x23;

/// Duplicate a process-local kernel object handle.
pub const SVC_DUPLICATE_HANDLE: u32 = 0x27;

/// Return the 64-bit virtualized ARM11 system tick count.
pub const SVC_GET_SYSTEM_TICK: u32 = 0x28;

/// Query information about a process-local kernel object handle.
pub const SVC_GET_HANDLE_INFO: u32 = 0x29;

/// Query a documented kernel/system information value.
pub const SVC_GET_SYSTEM_INFO: u32 = 0x2A;

/// Query resource information about a process.
pub const SVC_GET_PROCESS_INFO: u32 = 0x2B;

/// Open a handle to a process by PID.
pub const SVC_OPEN_PROCESS: u32 = 0x33;

/// Open a handle to a thread by ID within a process.
pub const SVC_OPEN_THREAD: u32 = 0x34;

/// Query a memory region of a process.
pub const SVC_QUERY_PROCESS_MEMORY: u32 = 0x7D;

/// Resolve the PID for a process handle.
pub const SVC_GET_PROCESS_ID: u32 = 0x35;

/// Obtain the current process resource-limit handle.
pub const SVC_GET_RESOURCE_LIMIT: u32 = 0x38;

/// Query maximum values from a resource-limit handle.
pub const SVC_GET_RESOURCE_LIMIT_LIMIT_VALUES: u32 = 0x39;

/// Query current values from a resource-limit handle.
pub const SVC_GET_RESOURCE_LIMIT_CURRENT_VALUES: u32 = 0x3A;

/// Resolve a guest-visible thread ID from a thread handle.
pub const SVC_GET_THREAD_ID: u32 = 0x37;

/// Raise a guest break/debug stop.
pub const SVC_BREAK: u32 = 0x3C;

/// Resolve the PID for a thread handle.
pub const SVC_GET_PROCESS_ID_OF_THREAD: u32 = 0x36;

/// Query information about a thread.
pub const SVC_GET_THREAD_INFO: u32 = 0x2C;

/// Wait for one synchronization object.
pub const SVC_WAIT_SYNCHRONIZATION1: u32 = 0x24;

/// Wait for any of several synchronization objects, or atomically wait for all.
pub const SVC_WAIT_SYNCHRONIZATION_N: u32 = 0x25;

/// Result of dispatching a process-scoped SVC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm11SvcDisposition {
    /// The service completed synchronously and execution may continue.
    Resume,
    /// The process has exited and must no longer execute instructions.
    ProcessExited,
    /// No handler exists for this service number.
    Unhandled { number: u32 },
}

/// Process-scoped state shared by the ARM11 SVC dispatcher.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arm11SvcDispatcher {
    process_exited: bool,
}

impl Arm11SvcDispatcher {
    /// Returns whether the process has already exited.
    pub const fn process_exited(&self) -> bool {
        self.process_exited
    }

    /// Dispatches SVCs that do not require thread or memory manager access.
    pub fn dispatch(&mut self, number: u32, registers: &mut [u32; 16]) -> Arm11SvcDisposition {
        if self.process_exited {
            return Arm11SvcDisposition::ProcessExited;
        }

        match number {
            SVC_EXIT_PROCESS => {
                self.process_exited = true;
                Arm11SvcDisposition::ProcessExited
            }
            SVC_GET_PROCESSOR_ID => {
                registers[0] = 0;
                Arm11SvcDisposition::Resume
            }
            _ => Arm11SvcDisposition::Unhandled { number },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_id_is_returned_in_r0() {
        let mut dispatcher = Arm11SvcDispatcher::default();
        let mut registers = [0xA5A5_A5A5; 16];

        assert_eq!(
            dispatcher.dispatch(SVC_GET_PROCESSOR_ID, &mut registers),
            Arm11SvcDisposition::Resume
        );
        assert_eq!(registers[0], 0);
        assert_eq!(registers[1], 0xA5A5_A5A5);
        assert!(!dispatcher.process_exited());
    }

    #[test]
    fn exit_process_is_terminal_for_the_dispatcher() {
        let mut dispatcher = Arm11SvcDispatcher::default();
        let mut registers = [0; 16];

        assert_eq!(
            dispatcher.dispatch(SVC_EXIT_PROCESS, &mut registers),
            Arm11SvcDisposition::ProcessExited
        );
        assert!(dispatcher.process_exited());
        assert_eq!(
            dispatcher.dispatch(SVC_GET_PROCESSOR_ID, &mut registers),
            Arm11SvcDisposition::ProcessExited
        );
    }

    #[test]
    fn thread_services_are_deferred_to_the_session_dispatcher() {
        let mut dispatcher = Arm11SvcDispatcher::default();
        let mut registers = [0; 16];

        for number in [
            SVC_CONTROL_MEMORY,
            SVC_CREATE_MEMORY_BLOCK,
            SVC_CREATE_THREAD,
            SVC_EXIT_THREAD,
            SVC_SLEEP_THREAD,
            SVC_GET_THREAD_PRIORITY,
            SVC_SET_THREAD_PRIORITY,
            SVC_CREATE_MUTEX,
            SVC_RELEASE_MUTEX,
            SVC_CREATE_SEMAPHORE,
            SVC_RELEASE_SEMAPHORE,
            SVC_WAIT_SYNCHRONIZATION1,
            SVC_CREATE_EVENT,
            SVC_CREATE_TIMER,
            SVC_SET_TIMER,
            SVC_CANCEL_TIMER,
            SVC_CLEAR_TIMER,
            SVC_SIGNAL_EVENT,
            SVC_CLEAR_EVENT,
            SVC_CLOSE_HANDLE,
            SVC_DUPLICATE_HANDLE,
            SVC_CREATE_ADDRESS_ARBITER,
            SVC_ARBITRATE_ADDRESS,
            SVC_GET_SYSTEM_INFO,
            SVC_INVALIDATE_PROCESS_DATA_CACHE,
            SVC_STORE_PROCESS_DATA_CACHE,
            SVC_FLUSH_PROCESS_DATA_CACHE,
            SVC_BIND_INTERRUPT,
            SVC_UNBIND_INTERRUPT,
            SVC_GET_SYSTEM_TICK,
            SVC_GET_HANDLE_INFO,
            SVC_OPEN_PROCESS,
            SVC_REPLY_AND_RECEIVE,
            SVC_GET_PROCESS_LIST,
            SVC_TERMINATE_PROCESS,
            SVC_SET_RESOURCE_LIMIT_LIMIT_VALUES,
            SVC_KERNEL_SET_STATE,
            SVC_CONVERT_VA_TO_PA,
            SVC_CREATE_PORT,
            SVC_CREATE_SESSION_TO_PORT,
            SVC_CREATE_SESSION,
            SVC_QUERY_PROCESS_MEMORY,
            SVC_OPEN_THREAD,
            SVC_GET_PROCESS_ID,
            SVC_GET_PROCESS_ID_OF_THREAD,
            SVC_GET_THREAD_ID,
            SVC_GET_PROCESS_INFO,
            SVC_GET_THREAD_INFO,
            SVC_GET_RESOURCE_LIMIT,
            SVC_GET_RESOURCE_LIMIT_LIMIT_VALUES,
            SVC_GET_RESOURCE_LIMIT_CURRENT_VALUES,
            SVC_BREAK,
        ] {
            assert_eq!(
                dispatcher.dispatch(number, &mut registers),
                Arm11SvcDisposition::Unhandled { number }
            );
        }
    }

    #[test]
    fn additional_session_svc_identifiers_match_the_public_3ds_table() {
        assert_eq!(SVC_CREATE_ADDRESS_ARBITER, 0x21);
        assert_eq!(SVC_ARBITRATE_ADDRESS, 0x22);
        assert_eq!(SVC_GET_SYSTEM_INFO, 0x2A);
        assert_eq!(SVC_INVALIDATE_PROCESS_DATA_CACHE, 0x52);
        assert_eq!(SVC_STORE_PROCESS_DATA_CACHE, 0x53);
        assert_eq!(SVC_FLUSH_PROCESS_DATA_CACHE, 0x54);
    }

    #[test]
    fn unknown_services_are_not_reported_as_successful() {
        let mut dispatcher = Arm11SvcDispatcher::default();
        let mut registers = [0; 16];

        assert_eq!(
            dispatcher.dispatch(0x42, &mut registers),
            Arm11SvcDisposition::Unhandled { number: 0x42 }
        );
    }
}
