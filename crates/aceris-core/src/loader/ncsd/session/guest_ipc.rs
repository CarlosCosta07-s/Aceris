//! Guest-to-guest IPC: SendSyncRequest on guest-created sessions and
//! ReplyAndReceive on their server endpoints.
//!
//! The model is single-process, so client and server share one address space:
//! command buffers are copied word for word, handle/static-buffer/mapped-buffer
//! descriptors keep their values, and only the calling-PID descriptor is
//! rewritten. Not modelled: close notifications for blocked peers, timeouts,
//! and saving blocked IPC state in save states.

use std::collections::{BTreeMap, VecDeque};

use super::kernel::SessionRole;
use crate::memory::Bus;

use super::thread::ThreadId;
use super::{
    Arm11ProcessSession, RESULT_INVALID_ADDRESS, RESULT_INVALID_HANDLE, RESULT_INVALID_POINTER,
    RESULT_OUT_OF_RANGE, SvcRunDisposition,
};

const COMMAND_BUFFER_OFFSET: u32 = 0x80;
const COMMAND_BUFFER_WORDS: usize = 64;

/// Kernel result: the other end of the session was closed.
pub const RESULT_SESSION_CLOSED: u32 = 0xC920_181A;
/// Result the kernel returns when asked to neither reply nor wait on anything.
const RESULT_NOTHING_TO_DO: u32 = 0xE7E3_FFFF;
/// Command id marking a command buffer that carries no reply.
const NO_REPLY_COMMAND_ID: u32 = 0xFFFF;

/// Pending guest-IPC bookkeeping (keys are kernel object identities).
#[derive(Debug, Default)]
pub(super) struct GuestIpcState {
    /// Requests queued per server endpoint: (client thread, command words).
    pending: BTreeMap<u32, VecDeque<(ThreadId, Vec<u32>)>>,
    /// Server threads blocked in ReplyAndReceive and the identities they wait on.
    receivers: BTreeMap<ThreadId, Vec<u32>>,
    /// The client thread each server endpoint is currently serving.
    serving: BTreeMap<u32, ThreadId>,
}

/// Rewrites the calling-PID descriptor and walks the translate parameters so
/// malformed descriptors cannot run past the buffer.
pub(super) fn translate_command_words(words: &mut [u32], process_id: u32) {
    let header = words[0];
    let normal = (header & 0x3F) as usize;
    let translate = ((header >> 6) & 0x3F) as usize;
    let mut index = 1 + normal;
    let end = (index + translate).min(words.len());
    while index < end {
        let descriptor = words[index];
        if descriptor & 0xF == 0 {
            // Handle descriptor: copy, move or calling PID.
            let count = (descriptor >> 26) as usize + 1;
            if descriptor & 0x30 == 0x20 && index + 1 < words.len() {
                words[index + 1] = process_id;
            }
            index += 1 + count;
        } else {
            // Static, mapped and PXI buffer descriptors carry one address word.
            index += 2;
        }
    }
}

impl Arm11ProcessSession {
    fn command_buffer_address(&self, thread: ThreadId) -> Option<u32> {
        self.scheduler
            .core(thread)
            .map(|core| core.cp15().tpidruro())
            .filter(|address| *address != 0)
            .and_then(|tls| tls.checked_add(COMMAND_BUFFER_OFFSET))
    }

    fn read_command_buffer(&mut self, thread: ThreadId) -> Option<Vec<u32>> {
        let base = self.command_buffer_address(thread)?;
        (0..COMMAND_BUFFER_WORDS as u32)
            .map(|index| self.address_space.read32(base + index * 4).ok())
            .collect()
    }

    fn write_command_buffer(&mut self, thread: ThreadId, words: &[u32]) -> bool {
        let Some(base) = self.command_buffer_address(thread) else {
            return false;
        };
        words.iter().enumerate().all(|(index, word)| {
            self.address_space
                .write32(base + index as u32 * 4, *word)
                .is_ok()
        })
    }

    fn set_regs(&mut self, thread: ThreadId, result: u32, index: u32) {
        if let Some(core) = self.scheduler.core_mut(thread) {
            core.regs[0] = result;
            core.regs[1] = index;
        }
    }

    /// Blocks `caller`, wakes `wake` afterwards and reports the disposition.
    fn block_current_and_wake(&mut self, caller: ThreadId, wake: &[ThreadId]) -> SvcRunDisposition {
        let waited = self.scheduler.wait_current();
        for thread in wake {
            let _ = self.scheduler.wake_thread(*thread);
        }
        match waited {
            Ok(_) if self.scheduler.current_thread_id().is_some() => SvcRunDisposition::Resume,
            Ok(_) => SvcRunDisposition::NoRunnableThread,
            Err(_) => self.write_svc_result(caller, RESULT_INVALID_HANDLE),
        }
    }

    /// Hands a request to a receiver blocked on `identity`, if any.
    /// Returns the receiver to wake once the sender has blocked.
    fn deliver_to_blocked_receiver(
        &mut self,
        identity: u32,
        client: ThreadId,
        words: &[u32],
    ) -> Option<ThreadId> {
        let (receiver, index) = self.guest_ipc.receivers.iter().find_map(|(thread, ids)| {
            ids.iter()
                .position(|candidate| *candidate == identity)
                .map(|index| (*thread, index))
        })?;
        if !self.write_command_buffer(receiver, words) {
            return None;
        }
        self.guest_ipc.receivers.remove(&receiver);
        self.guest_ipc.serving.insert(identity, client);
        self.set_regs(receiver, 0, index as u32);
        Some(receiver)
    }

    /// SendSyncRequest on a guest-created client session.
    pub(super) fn guest_send_request(
        &mut self,
        caller: ThreadId,
        client_handle: u32,
    ) -> SvcRunDisposition {
        let Some((server, closed)) = self.kernel_objects.session_peer(client_handle) else {
            return self.write_svc_result(caller, RESULT_INVALID_HANDLE);
        };
        if closed {
            return self.write_svc_result(caller, RESULT_SESSION_CLOSED);
        }
        let Some(mut words) = self.read_command_buffer(caller) else {
            return self.write_svc_result(caller, RESULT_INVALID_ADDRESS);
        };
        translate_command_words(&mut words, self.process_id);
        // The reply later overwrites r0 with the kernel result.
        self.set_regs(caller, 0, 0);
        let wake = match self.deliver_to_blocked_receiver(server, caller, &words) {
            Some(receiver) => vec![receiver],
            None => {
                self.guest_ipc
                    .pending
                    .entry(server)
                    .or_default()
                    .push_back((caller, words));
                Vec::new()
            }
        };
        self.block_current_and_wake(caller, &wake)
    }

    /// Wakes a receiver blocked on a port that just got a pending session.
    pub(super) fn guest_ipc_notify_port(&mut self, port_handle: u32) {
        let Some(identity) = self.kernel_objects.object_identity(port_handle) else {
            return;
        };
        let Some((receiver, index)) = self.guest_ipc.receivers.iter().find_map(|(thread, ids)| {
            ids.iter()
                .position(|candidate| *candidate == identity)
                .map(|index| (*thread, index))
        }) else {
            return;
        };
        self.guest_ipc.receivers.remove(&receiver);
        self.set_regs(receiver, 0, index as u32);
        let _ = self.scheduler.wake_thread(receiver);
    }

    /// ReplyAndReceive: r0 = handles pointer, r1 = count, r2 = reply target.
    /// Returns the result in r0 and the signaled index in r1.
    pub(super) fn svc_reply_and_receive(&mut self, caller: ThreadId) -> SvcRunDisposition {
        let registers = self
            .scheduler
            .core(caller)
            .expect("caller context exists")
            .regs;
        let (handles_address, count, reply_target) =
            (registers[0], registers[1] as i32, registers[2]);
        self.set_regs(caller, 0, u32::MAX);

        if handles_address == 0 {
            return self.write_svc_result(caller, RESULT_INVALID_POINTER);
        }
        if count < 0 {
            return self.write_svc_result(caller, RESULT_OUT_OF_RANGE);
        }
        let mut identities = Vec::with_capacity(count as usize);
        for index in 0..count as u32 {
            let Ok(handle) = self
                .address_space
                .read32(handles_address.wrapping_add(index * 4))
            else {
                return self.write_svc_result(caller, RESULT_INVALID_ADDRESS);
            };
            let valid = self.kernel_objects.session_role(handle) == Some(SessionRole::Server)
                || self
                    .kernel_objects
                    .port_has_pending_session(handle)
                    .is_some();
            let Some(identity) = self
                .kernel_objects
                .object_identity(handle)
                .filter(|_| valid)
            else {
                return self.write_svc_result(caller, RESULT_INVALID_HANDLE);
            };
            identities.push((handle, identity));
        }

        // Reply first, unless the command buffer is marked "no reply".
        let mut replied = false;
        let mut wake = Vec::new();
        if reply_target != 0 {
            let Some(words) = self.read_command_buffer(caller) else {
                return self.write_svc_result(caller, RESULT_INVALID_ADDRESS);
            };
            if (words[0] >> 16) != NO_REPLY_COMMAND_ID {
                if self.kernel_objects.session_role(reply_target) != Some(SessionRole::Server) {
                    return self.write_svc_result(caller, RESULT_INVALID_HANDLE);
                }
                let identity = self.kernel_objects.object_identity(reply_target);
                let client = identity.and_then(|id| self.guest_ipc.serving.remove(&id));
                let peer_closed = self
                    .kernel_objects
                    .session_peer(reply_target)
                    .is_none_or(|(_, closed)| closed);
                let Some(client) = client.filter(|_| !peer_closed) else {
                    return self.write_svc_result(caller, RESULT_SESSION_CLOSED);
                };
                let mut words = words;
                translate_command_words(&mut words, self.process_id);
                if self.write_command_buffer(client, &words) {
                    self.set_regs(client, 0, 0);
                    wake.push(client);
                }
                replied = true;
            }
        }

        if identities.is_empty() {
            let result = if replied { 0 } else { RESULT_NOTHING_TO_DO };
            self.set_regs(caller, result, 0);
            for thread in wake {
                let _ = self.scheduler.wake_thread(thread);
            }
            return SvcRunDisposition::Resume;
        }

        // Take the first ready server session or port.
        for (position, (handle, identity)) in identities.iter().enumerate() {
            if let Some(queue) = self.guest_ipc.pending.get_mut(identity) {
                if let Some((client, words)) = queue.pop_front() {
                    if queue.is_empty() {
                        self.guest_ipc.pending.remove(identity);
                    }
                    let _ = handle;
                    self.write_command_buffer(caller, &words);
                    self.guest_ipc.serving.insert(*identity, client);
                    self.set_regs(caller, 0, position as u32);
                    for thread in wake {
                        let _ = self.scheduler.wake_thread(thread);
                    }
                    return SvcRunDisposition::Resume;
                }
            }
            if self.kernel_objects.port_has_pending_session(*handle) == Some(true) {
                self.set_regs(caller, 0, position as u32);
                for thread in wake {
                    let _ = self.scheduler.wake_thread(thread);
                }
                return SvcRunDisposition::Resume;
            }
        }

        // Nothing ready: block until a request or session arrives.
        self.guest_ipc
            .receivers
            .insert(caller, identities.iter().map(|(_, id)| *id).collect());
        self.block_current_and_wake(caller, &wake)
    }
}

#[cfg(test)]
mod tests {
    use super::translate_command_words;

    #[test]
    fn calling_pid_descriptor_is_filled_and_other_descriptors_are_skipped() {
        // Header: command 1, two normal words, four translate words.
        let mut words = [0u32; 16];
        words[0] = 0x0001_0000 | 2 | (4 << 6);
        words[3] = 0x0000_0020; // calling PID descriptor
        words[4] = 0;
        words[5] = 0x0000_0002 | (0x100 << 14); // static buffer descriptor
        words[6] = 0x0800_0000;
        words[7] = 0xAAAA; // outside the translate area
        translate_command_words(&mut words, 0x1234);
        assert_eq!(words[4], 0x1234);
        assert_eq!(words[6], 0x0800_0000);
        assert_eq!(words[7], 0xAAAA);

        // A truncated descriptor list never reads past the buffer.
        let mut short = [0u32; 4];
        short[0] = 0x0001_0000 | (63 << 6);
        short[1] = 0xFC00_0000; // handle descriptor claiming 64 handles
        translate_command_words(&mut short, 1);
    }
}
