//! Development tool: renders launcher pages and intro frames to PNG files.
//! Usage: cargo run -p aceris-core --example ui_snapshot -- <OUT_DIR>
use aceris_core::video::{intro, library, png};
use std::path::PathBuf;

fn save(dir: &std::path::Path, name: &str, w: usize, h: usize, rgba: &[u8]) {
    let bytes = png::encode_rgba8(w, h, rgba).expect("png");
    std::fs::write(dir.join(name), bytes).expect("write");
}

fn main() {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "ui_snapshot".into()),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let games = dir.join("games");
    std::fs::create_dir_all(games.join("Homebrew")).unwrap();
    for name in [
        "Aventura da Acerola.cia",
        "Cookie Clicker.3dsx",
        "Corrida Turbo.3ds",
        "Puzzle Celeste.cci",
        "Mundo Azul.cia",
    ] {
        let _ = std::fs::write(games.join(name), b"x");
    }
    for name in ["Demo A.3dsx", "Demo B.3dsx"] {
        let _ = std::fs::write(games.join("Homebrew").join(name), b"x");
    }
    let lib = library::Library::from_scan_settings(&games.join(".aceris"), &games);
    for (w, h) in [(1280u32, 720u32), (2400, 1080)] {
        let f = lib.render_responsive(w, h);
        save(
            &dir,
            &format!("home_{w}x{h}.png"),
            w as usize,
            h as usize,
            &f,
        );
    }
    let mut lib = lib;
    lib.select_page(library::LibraryPage::Settings);
    save(
        &dir,
        "settings_library.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    lib.request_custom_wallpaper_picker();
    save(
        &dir,
        "settings_personal.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    for frame in [10u32, 40, 70, 95, 110, 120, 140] {
        let f = intro::render_frame(frame, 1280, 720);
        save(&dir, &format!("intro_{frame:03}.png"), 1280, 720, &f);
    }
    // In-game quick menu over a neutral frame.
    for (w, h) in [(800usize, 480usize), (400, 480)] {
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px.copy_from_slice(&[40, 60, 90, 255]);
        }
        aceris_core::video::quick_menu::render_desktop_overlay_with_profile(
            &mut frame,
            w as u32,
            h as u32,
            aceris_core::video::quick_menu::PixelFormat::Rgba8,
            1,
            "PADRÃO GLOBAL",
        );
        save(&dir, &format!("quick_menu_{w}x{h}.png"), w, h, &frame);
    }
}
