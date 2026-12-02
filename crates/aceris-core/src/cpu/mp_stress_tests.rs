//! Randomised two-core stress of the exclusive monitor and WFE/SEV latch.

use super::{Arm11Core, StepEvent};
use crate::memory::{Bus, FlatMemory};

const CODE: u32 = 0x1000;
const COUNTER: u32 = 0x2000;
const DONE_PC: u32 = CODE + 7 * 4;

/// LDREX/ADD/STREX retry loop run `r4` times, then park at `DONE_PC`.
const PROGRAM: [u32; 8] = [
    0xE190_1F9F, // LDREX r1,[r0]
    0xE281_1001, // ADD   r1,r1,#1
    0xE180_2F91, // STREX r2,r1,[r0]
    0xE352_0000, // CMP   r2,#0
    0x1AFF_FFFA, // BNE   LDREX
    0xE254_4001, // SUBS  r4,r4,#1
    0x1AFF_FFF8, // BNE   LDREX
    0xEAFF_FFFE, // B     .
];

fn machine() -> FlatMemory {
    let mut memory = FlatMemory::new(CODE, 0x2000 + 64);
    for (index, word) in PROGRAM.iter().enumerate() {
        memory.write32(CODE + index as u32 * 4, *word).unwrap();
    }
    memory.write32(COUNTER, 0).unwrap();
    memory
}

fn core(iterations: u32) -> Arm11Core {
    let mut cpu = Arm11Core::new();
    cpu.regs[0] = COUNTER;
    cpu.regs[4] = iterations;
    cpu.regs[15] = CODE;
    cpu
}

fn run_interleaved(seed: u64, iterations: u32) -> u32 {
    let mut memory = machine();
    let mut cores = [core(iterations), core(iterations)];
    let mut state = seed | 1;
    let mut guard = 0u64;
    while cores.iter().any(|cpu| cpu.pc() != DONE_PC) {
        guard += 1;
        assert!(
            guard < 5_000_000,
            "stress run did not converge (seed {seed})"
        );
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let pick = ((state >> 33) & 1) as usize;
        // Bursts of 1..=4 instructions make reservations interleave at every
        // point of the LDREX..STREX window.
        for _ in 0..=((state >> 40) & 3) {
            if cores[pick].pc() == DONE_PC {
                break;
            }
            assert_eq!(cores[pick].step(&mut memory).unwrap(), StepEvent::Executed);
        }
    }
    memory.read32(COUNTER).unwrap()
}

#[test]
fn exclusive_increments_from_two_cores_never_lose_an_update() {
    for seed in 1..=64u64 {
        assert_eq!(
            run_interleaved(seed, 50),
            100,
            "lost update with interleaving seed {seed}"
        );
    }
}

#[test]
fn a_plain_store_between_ldrex_and_strex_fails_the_exchange() {
    let mut memory = machine();
    let mut a = core(1);
    // LDREX, ADD.
    a.step(&mut memory).unwrap();
    a.step(&mut memory).unwrap();
    // Another agent stores to the same word.
    memory.write32(COUNTER, 41).unwrap();
    // STREX must report failure (r2 = 1) and leave the stored value alone.
    a.step(&mut memory).unwrap();
    assert_eq!(a.regs[2], 1);
    assert_eq!(memory.read32(COUNTER).unwrap(), 41);
}
