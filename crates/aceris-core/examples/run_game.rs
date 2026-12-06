//! Headless runner: `run_game <file> [frames] [out_dir]`.
//!
//! Loads a game image, runs the requested number of frames and writes the LCD
//! surfaces as PNG files. Prints the service requests the game made that the
//! HLE layer does not implement.

use std::path::PathBuf;

use aceris_core::System;
use aceris_core::loaded_image::load_executable_file_with_identity;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(game) = args.next().map(PathBuf::from) else {
        eprintln!("usage: run_game <file> [frames] [out_dir]");
        std::process::exit(2);
    };
    let frames: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(60);
    let out_dir = args.next().map(PathBuf::from);
    // Remaining arguments: scripted taps as X,Y@FRAME (held for ACERIS_TAP_HOLD frames, default 3).
    let hold: u32 = std::env::var("ACERIS_TAP_HOLD")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3);
    // Button presses as NAME@FRAME with NAME one of A, B, START, SELECT, X, Y.
    let args: Vec<String> = args.collect();
    let buttons: Vec<(u32, u32)> = args
        .iter()
        .filter_map(|arg| {
            let (name, frame) = arg.split_once('@')?;
            let mask = match name {
                "A" => aceris_core::input::pad::A,
                "B" => aceris_core::input::pad::B,
                "START" => aceris_core::input::pad::START,
                "SELECT" => aceris_core::input::pad::SELECT,
                "X" => aceris_core::input::pad::X,
                "Y" => aceris_core::input::pad::Y,
                _ => return None,
            };
            Some((mask, frame.parse().ok()?))
        })
        .collect();
    let taps: Vec<(i32, i32, u32)> = args
        .into_iter()
        .filter_map(|tap| {
            let (point, frame) = tap.split_once('@')?;
            let (x, y) = point.split_once(',')?;
            Some((x.parse().ok()?, y.parse().ok()?, frame.parse().ok()?))
        })
        .collect();

    let mut system = System::new();
    system.set_lenient_unimplemented_commands(std::env::var_os("ACERIS_STRICT_HLE").is_none());
    system.enable_guest_gpu_rendering();
    if let Some(dir) = &out_dir {
        system.set_storage_root(dir.join("storage"));
    }
    match load_executable_file_with_identity(&mut system, &game) {
        Ok(identity) => println!("loaded {identity:?}"),
        Err(error) => {
            eprintln!("load failed: {error}");
            std::process::exit(1);
        }
    }
    if std::env::var_os("ACERIS_FAST_MEMORY").is_some() {
        system.set_fast_memory(true).expect("fast memory");
    }
    let mut audio_scratch: Vec<i16> = Vec::new();
    let (mut audio_total, mut audio_peak) = (0u64, 0u16);
    for frame in 0..frames {
        for &(mask, at) in &buttons {
            if frame == at {
                system.input_mut().press(mask);
            } else if frame == at + hold {
                system.input_mut().release(mask);
            }
        }
        for &(x, y, at) in &taps {
            if frame == at {
                system.input_mut().touch(x, y);
            } else if frame == at + hold {
                system.input_mut().touch_end();
            }
        }
        let result =
            system.run_frame_with_budget(aceris_core::DEFAULT_FRAME_INSTRUCTION_BUDGET * 10);
        if let Ok(report) = &result {
            if frame % 30 == 0 || report.gpu_command_lists_submitted > 0 {
                println!(
                    "frame {frame}: instr={} stop={:?} gpu_lists={} lcd={} pc={:#010X}",
                    report.instructions_executed,
                    report.cpu_stop_reason,
                    report.gpu_command_lists_submitted,
                    report.lcd_screens_scanned_out,
                    system.cpu().pc()
                );
            }
        }
        system.take_audio_samples(&mut audio_scratch);
        audio_total += audio_scratch.len() as u64;
        audio_peak = audio_peak.max(
            audio_scratch
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0),
        );
        audio_scratch.clear();
        if let Err(error) = result {
            let cpu = system.cpu();
            eprintln!(
                "frame {frame}: emulation stopped: {error} (pc={:#010X} lr={:#010X} r0-r7={:x?})",
                cpu.pc(),
                cpu.regs[14],
                &cpu.regs[0..8]
            );
            break;
        }
    }
    println!(
        "pc={:#010X} frame={}",
        system.cpu().pc(),
        system.display().frame_number()
    );
    println!("audio: {audio_total} samples drained, peak amplitude {audio_peak}");
    println!("a32 blocks: {:?}", system.cpu().block_cache_stats());
    println!("thumb blocks: {:?}", system.cpu().thumb_block_cache_stats());
    for entry in system.unhandled_requests() {
        println!("unhandled: {entry}");
    }
    if let Some(dir) = out_dir {
        std::fs::create_dir_all(&dir).unwrap();
        let display = system.display();
        for (name, surface) in [
            ("top_left.png", display.top_left()),
            ("bottom.png", display.bottom()),
        ] {
            std::fs::write(dir.join(name), surface.to_png()).unwrap();
        }
        println!("wrote LCD PNGs to {}", dir.display());
    }
}
