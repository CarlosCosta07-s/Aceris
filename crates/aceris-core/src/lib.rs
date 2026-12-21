//! Emulation core of Aceris.
//!
//! This crate is front-end agnostic: it contains no windowing, audio output or
//! UI code, so it can be shared by the desktop and Android front-ends.

pub mod audio_gain;
pub mod azahar;
pub mod azahar_options;
pub mod cheat_store;
pub mod cheats;
pub mod cpu;
pub mod csnd;
pub mod dsp;
pub mod dsp_aac;
pub mod fs;
pub mod game_identity;
pub mod game_settings;
pub mod governor;
pub mod gpu;
pub mod hid;
pub mod input;
pub mod input_mapping;
pub mod ir_rst;
pub mod launcher_nav;
pub mod loaded_image;
pub mod loader;
pub mod memory;
pub mod save_state;
pub mod save_state_identity;
pub mod save_state_store;
pub mod selftest;
pub mod services;
pub mod storage;
pub mod system;
pub mod video;

pub use aceris_common::{Error, Result};
pub use game_identity::GameIdentity;
pub use system::{DEFAULT_FRAME_INSTRUCTION_BUDGET, System};
