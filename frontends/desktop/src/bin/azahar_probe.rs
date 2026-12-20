use aceris_azahar_bridge::AzaharRuntime;
use std::{
    env,
    fs,
    path::Path,
    process::ExitCode,
};

fn usage() {
    eprintln!("USAGE: aceris-azahar-probe <CORE_LIBRARY> <GAME> <SYSTEM_DIR> <SAVE_DIR> [FRAMES]");
    eprintln!("Loads the pinned Azahar-RF Libretro core in-process and reports video/audio callbacks.");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if !(4..=5).contains(&args.len()) {
        usage();
        return ExitCode::from(2);
    }
    let frame_count = match args.get(4) {
        Some(value) => match value.parse::<u32>() {
            Ok(value) if (1..=100_000).contains(&value) => value,
            _ => {
                eprintln!("error: FRAMES must be between 1 and 100000");
                return ExitCode::from(2);
            }
        },
        None => 120,
    };
    let save_dir = Path::new(&args[3]);
    if let Err(error) = fs::create_dir_all(save_dir) {
        eprintln!("error: could not create save directory: {error}");
        return ExitCode::FAILURE;
    }

    let mut runtime = match AzaharRuntime::load(&args[0], Path::new(&args[2]), save_dir) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let av = match runtime.load_game(Path::new(&args[1])) {
        Ok(av) => av,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "Azahar-RF loaded: {}x{} (max {}x{}), {:.3} FPS, {:.0} Hz audio",
        av.width, av.height, av.max_width, av.max_height,
        av.frames_per_second, av.audio_sample_rate
    );

    let mut video_frames = 0u32;
    let mut last_size = None;
    let mut audio_samples = 0usize;
    let mut calls_done = 0u32;
    for _ in 0..frame_count {
        match runtime.run_frame() {
            Ok(Some(frame)) => {
                video_frames += 1;
                last_size = Some((frame.width, frame.height, frame.pixels.len()));
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("error while running Azahar: {error}");
                return ExitCode::FAILURE;
            }
        }
        calls_done += 1;
        audio_samples = audio_samples.saturating_add(runtime.take_audio_samples().len());
        if let Some(message) = runtime.take_message() {
            eprintln!("Azahar: {message}");
        }
        if runtime.shutdown_requested() {
            break;
        }
    }
    println!(
        "Frame calls: {}; video callbacks: {}; last video: {:?}; stereo audio samples: {}",
        calls_done, video_frames, last_size, audio_samples
    );
    if video_frames == 0 {
        eprintln!("warning: no software-rendered video frame was received during this probe");
    }
    ExitCode::SUCCESS
}
