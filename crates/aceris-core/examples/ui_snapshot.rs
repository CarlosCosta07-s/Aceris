//! Development tool: renders launcher pages and intro frames to PNG files.
//! Usage: cargo run -p aceris-core --example ui_snapshot -- <OUT_DIR>
use aceris_core::video::{console_ui, intro, library, png};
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
        "Pokemon Ultra Sun (USA) (En,Ja,Fr,De,Es,It,Ko,Zh).cia",
    ] {
        let _ = std::fs::write(games.join(name), b"x");
    }
    for name in ["Demo A.3dsx", "Demo B.3dsx"] {
        let _ = std::fs::write(games.join("Homebrew").join(name), b"x");
    }
    let lib = library::Library::from_scan_settings(&games.join(".aceris"), &games);
    for (w, h) in [(1280u32, 720u32), (2400, 1080), (1604, 720)] {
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
    for (name, method, w, h) in [
        (
            "home_touch_2400x1080.png",
            console_ui::InputMethod::Touch,
            2400u32,
            1080u32,
        ),
        (
            "home_touch_portrait_1080x2400.png",
            console_ui::InputMethod::Touch,
            1080,
            2400,
        ),
        (
            "home_gamepad_1280x720.png",
            console_ui::InputMethod::Gamepad,
            1280,
            720,
        ),
        (
            "home_keyboard_1280x720.png",
            console_ui::InputMethod::Keyboard,
            1280,
            720,
        ),
    ] {
        lib.set_input_method(method);
        let f = lib.render_responsive(w, h);
        save(&dir, name, w as usize, h as usize, &f);
    }
    lib.set_input_method(console_ui::InputMethod::Gamepad);
    let _ = lib.render_responsive(1280, 720);
    for _ in 0..3 {
        lib.move_selection_horizontal_responsive(1, 1280, 720);
    }
    let _ = lib.render_responsive(1280, 720);
    std::thread::sleep(std::time::Duration::from_millis(45));
    save(
        &dir,
        "home_glide_mid.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    lib.set_input_method(console_ui::InputMethod::Gamepad);
    for (name, page) in [
        ("games", library::LibraryPage::Games),
        ("favorites", library::LibraryPage::Favorites),
        ("recent", library::LibraryPage::Recent),
        ("homebrew", library::LibraryPage::Homebrew),
    ] {
        lib.select_page(page);
        save(
            &dir,
            &format!("page_{name}.png"),
            1280,
            720,
            &lib.render_responsive(1280, 720),
        );
    }
    lib.select_page(library::LibraryPage::Games);
    for (w, h) in [(800u32, 480u32), (1604, 720)] {
        save(
            &dir,
            &format!("page_games_{w}x{h}.png"),
            w as usize,
            h as usize,
            &lib.render_responsive(w, h),
        );
    }
    lib.set_input_method(console_ui::InputMethod::Touch);
    save(
        &dir,
        "page_games_touch_1604x720.png",
        1604,
        720,
        &lib.render_responsive(1604, 720),
    );
    lib.set_input_method(console_ui::InputMethod::Gamepad);
    lib.toggle_view_mode();
    save(
        &dir,
        "page_games_list.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    lib.set_input_method(console_ui::InputMethod::Touch);
    for (name, page) in [
        ("home", library::LibraryPage::Home),
        ("games", library::LibraryPage::Games),
        ("settings", library::LibraryPage::Settings),
    ] {
        lib.select_page(page);
        std::thread::sleep(std::time::Duration::from_millis(500));
        save(
            &dir,
            &format!("phone_{name}.png"),
            2400,
            1080,
            &lib.render_responsive(2400, 1080),
        );
    }
    lib.select_page(library::LibraryPage::Home);
    lib.set_input_method(console_ui::InputMethod::Keyboard);
    lib.select_page(library::LibraryPage::Settings);
    save(
        &dir,
        "settings_library.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    for (name, y) in [("performance", 247), ("controls", 329), ("audio", 411)] {
        lib.click_responsive(270, y, 1280, 720);
        std::thread::sleep(std::time::Duration::from_millis(700));
        save(
            &dir,
            &format!("settings_{name}.png"),
            1280,
            720,
            &lib.render_responsive(1280, 720),
        );
    }
    lib.request_custom_wallpaper_picker();
    save(
        &dir,
        "settings_personal.png",
        1280,
        720,
        &lib.render_responsive(1280, 720),
    );
    // In-app folder browser (PC and phone aspect).
    {
        use aceris_core::video::folder_browser::Location;
        let browse_root = dir.join("games");
        lib.set_in_app_folder_browser(
            vec![
                Location {
                    label: "Início".into(),
                    path: browse_root.clone(),
                },
                Location {
                    label: "Downloads".into(),
                    path: browse_root.clone(),
                },
                Location {
                    label: "Raiz".into(),
                    path: dir.clone(),
                },
            ],
            dir.clone(),
        );
        lib.request_folder_picker();
        save(
            &dir,
            "folder_browser_pc.png",
            1280,
            720,
            &lib.render_responsive(1280, 720),
        );
        save(
            &dir,
            "folder_browser_phone.png",
            2400,
            1080,
            &lib.render_responsive(2400, 1080),
        );
        lib.cancel_folder_browser();
    }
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
    // Other in-game overlays, over a game-like frame.
    {
        use aceris_core::video::quick_menu as qm;
        let fmt = qm::PixelFormat::Rgba8;
        let gradient = |w: usize, h: usize| {
            let mut frame = vec![0u8; w * h * 4];
            for (i, px) in frame.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i % w, i / w);
                px.copy_from_slice(&[(40 + x * 60 / w) as u8, (70 + y * 60 / h) as u8, 120, 255]);
            }
            frame
        };
        for (w, h) in [(800usize, 480usize), (400, 800)] {
            let mut f = gradient(w, h);
            qm::render_confirmation_overlay(
                &mut f,
                w as u32,
                h as u32,
                fmt,
                qm::ConfirmationAction::Restart,
                1,
            );
            save(&dir, &format!("confirm_{w}x{h}.png"), w, h, &f);
            let mut f = gradient(w, h);
            qm::render_prompt_overlay(
                &mut f,
                w as u32,
                h as u32,
                fmt,
                "ACESSO AOS ARQUIVOS",
                ["Libere o acesso", "para achar jogos."],
                ["DEPOIS", "PERMITIR"],
                1,
            );
            save(&dir, &format!("prompt_{w}x{h}.png"), w, h, &f);
            let mut f = gradient(w, h);
            qm::render_diagnostics_overlay(
                &mut f,
                w as u32,
                h as u32,
                fmt,
                0x0010_2A40,
                3,
                Some("srv:ac cmd 0x0005"),
                Some("60 FPS  12.1 ms"),
                None,
                None,
            );
            save(&dir, &format!("diag_{w}x{h}.png"), w, h, &f);
            let mut f = gradient(w, h);
            qm::render_control_editor_hint(&mut f, w as u32, h as u32, fmt);
            save(&dir, &format!("editor_hint_{w}x{h}.png"), w, h, &f);
        }
    }
    // Gamepad editors.
    {
        use aceris_core::input_mapping::{GamepadAxisSettings, GamepadMapping};
        use aceris_core::video::quick_menu as qm;
        let fmt = qm::PixelFormat::Rgba8;
        for (w, h) in [(800usize, 480usize), (400, 800)] {
            let bg = |w: usize, h: usize| {
                let mut f = vec![0u8; w * h * 4];
                for px in f.chunks_exact_mut(4) {
                    px.copy_from_slice(&[50, 80, 120, 255]);
                }
                f
            };
            let mut f = bg(w, h);
            qm::render_gamepad_mapping_editor(
                &mut f,
                w as u32,
                h as u32,
                fmt,
                &GamepadMapping::default(),
                2,
                "PADRÃO GLOBAL",
                false,
            );
            save(&dir, &format!("map_{w}x{h}.png"), w, h, &f);
            let mut f = bg(w, h);
            qm::render_gamepad_axis_editor(
                &mut f,
                w as u32,
                h as u32,
                fmt,
                &GamepadAxisSettings::default(),
                15,
                "PADRÃO GLOBAL",
            );
            save(&dir, &format!("axis_{w}x{h}.png"), w, h, &f);
        }
    }
}
