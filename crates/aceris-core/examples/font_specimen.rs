//! Development tool: renders an Aceris Round specimen to PNG.
use aceris_core::video::{png, vector_font as vf};
fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "specimen.png".into());
    let (w, h) = (1400usize, 900usize);
    let mut f = vec![0u8; w * h * 4];
    for p in f.chunks_mut(4) {
        p.copy_from_slice(&[26, 11, 46, 255]);
    }
    let lines = [
        ("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 64.0, vf::Weight::Semibold),
        ("abcdefghijklmnopqrstuvwxyz", 64.0, vf::Weight::Regular),
        (
            "0123456789 .,:;!?'\"-+=/()[]%&@#*",
            56.0,
            vf::Weight::Regular,
        ),
        (
            "Ação Configurações Câmera Início Pôr",
            56.0,
            vf::Weight::Medium,
        ),
        ("ÁÉÍÓÚ ÂÊÔ ÃÕ Ç à • · … → ★ ✓ −", 56.0, vf::Weight::Regular),
        ("Aventura da Acerola", 80.0, vf::Weight::Bold),
        (
            "127 horas jogadas • 2017 • Salvo no dispositivo",
            30.0,
            vf::Weight::Regular,
        ),
        (
            "Continuar   Fechar software   Opções   Grade",
            24.0,
            vf::Weight::Regular,
        ),
        ("Texto pequeno de legenda 0123", 14.0, vf::Weight::Regular),
    ];
    let mut y = 30.0;
    for (text, size, weight) in lines {
        vf::draw_top(
            &mut f,
            w,
            h,
            30.0,
            y,
            text,
            vf::Style::new(size, weight, [245, 238, 248]),
        );
        y += size * 1.25;
    }
    std::fs::write(out, png::encode_rgba8(w, h, &f).unwrap()).unwrap();
}
