//! "Aceris Round": the original, embedded vector interface typeface.
//!
//! Every glyph is described as centre-line strokes (straight segments and
//! elliptical arcs) on a 1000-unit em, then rasterised as round-capped,
//! anti-aliased strokes. The result is a clean geometric sans with soft,
//! rounded terminals that scales smoothly from small captions to the large
//! wordmark of the start-up animation. The design, outlines and metrics were
//! drawn specifically for Aceris; no system font or third-party font data is
//! used, so desktop and Android render identical text.
//!
//! Coordinates inside this module use a y-up em space with the baseline at
//! 0, the cap height at [`CAP_HEIGHT`] and the x-height at [`X_HEIGHT`].

use std::collections::HashMap;
use std::sync::OnceLock;

/// Display name of the vector typeface.
pub const FAMILY_NAME: &str = "Aceris Round";

/// Units per em.
pub const UNITS_PER_EM: f32 = 1000.0;
/// Height of capital letters and figures, in em units.
pub const CAP_HEIGHT: f32 = 700.0;
/// Height of lowercase letters without ascenders, in em units.
pub const X_HEIGHT: f32 = 520.0;
/// Height of ascenders (b, d, h, k, l), in em units.
pub const ASCENDER: f32 = 740.0;
/// Depth of descenders (g, j, p, q, y), in em units (negative: below baseline).
pub const DESCENDER: f32 = -210.0;

/// Stroke weight. Heavier weights widen the strokes and the spacing together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Weight {
    Light,
    #[default]
    Regular,
    Medium,
    Semibold,
    Bold,
}

impl Weight {
    /// Stroke width in em units.
    pub const fn stroke(self) -> f32 {
        match self {
            Self::Light => 64.0,
            Self::Regular => 80.0,
            Self::Medium => 94.0,
            Self::Semibold => 108.0,
            Self::Bold => 126.0,
        }
    }

    /// Extra advance per glyph so heavier strokes do not crowd each other.
    const fn tracking(self) -> f32 {
        12.0 + (self.stroke() - 80.0) * 0.55
    }
}

type P = (f32, f32);

#[derive(Clone, Copy, Debug)]
struct Seg {
    a: P,
    b: P,
    /// Multiplier applied to the stroke radius (dots are drawn larger).
    radius: f32,
}

#[derive(Clone, Debug)]
struct Glyph {
    advance: f32,
    segs: Vec<Seg>,
}

/// Small builder used by the glyph table below.
struct G {
    advance: f32,
    segs: Vec<Seg>,
}

impl G {
    fn new(advance: f32) -> Self {
        Self {
            advance,
            segs: Vec::new(),
        }
    }

    fn line(mut self, points: &[P]) -> Self {
        for pair in points.windows(2) {
            self.segs.push(Seg {
                a: pair[0],
                b: pair[1],
                radius: 1.0,
            });
        }
        if points.len() == 1 {
            self.segs.push(Seg {
                a: points[0],
                b: points[0],
                radius: 1.0,
            });
        }
        self
    }

    /// Elliptical arc from `from` to `to` degrees (counter-clockwise when
    /// `to > from`, clockwise otherwise), centred on `c`.
    fn arc(mut self, c: P, rx: f32, ry: f32, from: f32, to: f32) -> Self {
        let sweep = (to - from).abs();
        let steps = ((sweep / 7.5).ceil() as usize).max(2);
        let mut previous = None;
        for i in 0..=steps {
            let t = from + (to - from) * i as f32 / steps as f32;
            let r = t.to_radians();
            let p = (c.0 + rx * r.cos(), c.1 + ry * r.sin());
            if let Some(q) = previous {
                self.segs.push(Seg {
                    a: q,
                    b: p,
                    radius: 1.0,
                });
            }
            previous = Some(p);
        }
        self
    }

    fn ellipse(self, c: P, rx: f32, ry: f32) -> Self {
        self.arc(c, rx, ry, 0.0, 360.0)
    }

    /// Round dot whose diameter is `scale` times the stroke width.
    fn dot(mut self, p: P, scale: f32) -> Self {
        self.segs.push(Seg {
            a: p,
            b: p,
            radius: scale,
        });
        self
    }

    fn shifted(mut self, dx: f32, dy: f32) -> Self {
        for seg in &mut self.segs {
            seg.a = (seg.a.0 + dx, seg.a.1 + dy);
            seg.b = (seg.b.0 + dx, seg.b.1 + dy);
        }
        self
    }

    fn with(mut self, other: G) -> Self {
        self.segs.extend(other.segs);
        self
    }

    fn done(self) -> Glyph {
        Glyph {
            advance: self.advance,
            segs: self.segs,
        }
    }
}

#[derive(Clone, Copy)]
enum Mark {
    Acute,
    Grave,
    Circumflex,
    Tilde,
    Diaeresis,
    Ring,
    Cedilla,
}

fn mark(kind: Mark, cx: f32, base: f32) -> G {
    let g = G::new(0.0);
    match kind {
        Mark::Acute => g.line(&[(cx - 45.0, base), (cx + 55.0, base + 105.0)]),
        Mark::Grave => g.line(&[(cx + 45.0, base), (cx - 55.0, base + 105.0)]),
        Mark::Circumflex => g.line(&[(cx - 95.0, base), (cx, base + 95.0), (cx + 95.0, base)]),
        Mark::Tilde => g.line(&[
            (cx - 110.0, base + 20.0),
            (cx - 70.0, base + 75.0),
            (cx - 25.0, base + 70.0),
            (cx + 25.0, base + 30.0),
            (cx + 70.0, base + 25.0),
            (cx + 110.0, base + 80.0),
        ]),
        Mark::Diaeresis => g
            .dot((cx - 85.0, base + 45.0), 1.15)
            .dot((cx + 85.0, base + 45.0), 1.15),
        Mark::Ring => g.ellipse((cx, base + 60.0), 55.0, 55.0),
        Mark::Cedilla => g.line(&[
            (cx, 0.0),
            (cx, -55.0),
            (cx + 55.0, -95.0),
            (cx + 20.0, -150.0),
            (cx - 50.0, -150.0),
        ]),
    }
}

/// Uppercase and lowercase base shapes, figures and punctuation.
fn base_glyph(ch: char) -> Option<G> {
    Some(match ch {
        ' ' => G::new(270.0),
        '\u{a0}' => G::new(270.0),
        // ---------------------------------------------------------- capitals
        'A' => G::new(650.0)
            .line(&[(75.0, 0.0), (325.0, 700.0), (575.0, 0.0)])
            .line(&[(165.0, 235.0), (485.0, 235.0)]),
        'B' => G::new(610.0)
            .line(&[(330.0, 700.0), (95.0, 700.0), (95.0, 0.0), (350.0, 0.0)])
            .arc((330.0, 530.0), 170.0, 170.0, 90.0, -90.0)
            .line(&[(95.0, 360.0), (350.0, 360.0)])
            .arc((350.0, 180.0), 180.0, 180.0, 90.0, -90.0),
        'C' => G::new(670.0).arc((375.0, 350.0), 290.0, 350.0, 42.0, 318.0),
        'D' => G::new(690.0)
            .line(&[(280.0, 700.0), (95.0, 700.0), (95.0, 0.0), (280.0, 0.0)])
            .arc((280.0, 350.0), 315.0, 350.0, 90.0, -90.0),
        'E' => G::new(570.0)
            .line(&[(495.0, 700.0), (95.0, 700.0), (95.0, 0.0), (495.0, 0.0)])
            .line(&[(95.0, 360.0), (445.0, 360.0)]),
        'F' => G::new(540.0)
            .line(&[(485.0, 700.0), (95.0, 700.0), (95.0, 0.0)])
            .line(&[(95.0, 360.0), (425.0, 360.0)]),
        'G' => G::new(730.0)
            .arc((380.0, 350.0), 290.0, 350.0, 42.0, 360.0)
            .line(&[(440.0, 350.0), (670.0, 350.0)]),
        'H' => G::new(660.0)
            .line(&[(95.0, 0.0), (95.0, 700.0)])
            .line(&[(565.0, 0.0), (565.0, 700.0)])
            .line(&[(95.0, 360.0), (565.0, 360.0)]),
        'I' => G::new(200.0).line(&[(100.0, 0.0), (100.0, 700.0)]),
        'J' => G::new(520.0).line(&[(430.0, 700.0), (430.0, 210.0)]).arc(
            (255.0, 210.0),
            175.0,
            210.0,
            0.0,
            -165.0,
        ),
        'K' => G::new(600.0)
            .line(&[(95.0, 0.0), (95.0, 700.0)])
            .line(&[(530.0, 700.0), (95.0, 250.0)])
            .line(&[(255.0, 415.0), (550.0, 0.0)]),
        'L' => G::new(520.0).line(&[(95.0, 700.0), (95.0, 0.0), (475.0, 0.0)]),
        'M' => G::new(780.0).line(&[
            (95.0, 0.0),
            (95.0, 700.0),
            (390.0, 170.0),
            (685.0, 700.0),
            (685.0, 0.0),
        ]),
        'N' => G::new(670.0).line(&[(95.0, 0.0), (95.0, 700.0), (575.0, 0.0), (575.0, 700.0)]),
        'O' => G::new(760.0).ellipse((380.0, 350.0), 295.0, 350.0),
        'P' => G::new(590.0)
            .line(&[(95.0, 0.0), (95.0, 700.0), (315.0, 700.0)])
            .arc((315.0, 505.0), 195.0, 195.0, 90.0, -90.0)
            .line(&[(315.0, 310.0), (95.0, 310.0)]),
        'Q' => G::new(760.0)
            .ellipse((380.0, 350.0), 295.0, 350.0)
            .line(&[(450.0, 160.0), (660.0, -30.0)]),
        'R' => G::new(610.0)
            .line(&[(95.0, 0.0), (95.0, 700.0), (315.0, 700.0)])
            .arc((315.0, 515.0), 185.0, 185.0, 90.0, -90.0)
            .line(&[(315.0, 330.0), (95.0, 330.0)])
            .line(&[(310.0, 330.0), (530.0, 0.0)]),
        'S' => G::new(610.0)
            .arc((300.0, 528.0), 205.0, 172.0, 22.0, 270.0)
            .line(&[(300.0, 356.0), (310.0, 352.0)])
            .arc((310.0, 178.0), 220.0, 174.0, 90.0, -158.0),
        'T' => G::new(600.0)
            .line(&[(60.0, 700.0), (540.0, 700.0)])
            .line(&[(300.0, 700.0), (300.0, 0.0)]),
        'U' => G::new(660.0)
            .line(&[(95.0, 700.0), (95.0, 245.0)])
            .arc((330.0, 245.0), 235.0, 245.0, 180.0, 360.0)
            .line(&[(565.0, 245.0), (565.0, 700.0)]),
        'V' => G::new(630.0).line(&[(65.0, 700.0), (315.0, 0.0), (565.0, 700.0)]),
        'W' => G::new(860.0).line(&[
            (55.0, 700.0),
            (235.0, 0.0),
            (430.0, 560.0),
            (625.0, 0.0),
            (805.0, 700.0),
        ]),
        'X' => G::new(630.0)
            .line(&[(85.0, 700.0), (545.0, 0.0)])
            .line(&[(545.0, 700.0), (85.0, 0.0)]),
        'Y' => G::new(630.0)
            .line(&[(70.0, 700.0), (315.0, 355.0), (560.0, 700.0)])
            .line(&[(315.0, 355.0), (315.0, 0.0)]),
        'Z' => G::new(620.0).line(&[(95.0, 700.0), (530.0, 700.0), (85.0, 0.0), (540.0, 0.0)]),
        // ---------------------------------------------------------- lowercase
        'a' => G::new(600.0)
            .ellipse((290.0, 260.0), 205.0, 260.0)
            .line(&[(495.0, 520.0), (495.0, 0.0)]),
        'b' => G::new(610.0).line(&[(100.0, 740.0), (100.0, 0.0)]).ellipse(
            (315.0, 260.0),
            215.0,
            260.0,
        ),
        'c' => G::new(560.0).arc((305.0, 260.0), 220.0, 260.0, 45.0, 315.0),
        'd' => G::new(610.0)
            .ellipse((295.0, 260.0), 215.0, 260.0)
            .line(&[(510.0, 740.0), (510.0, 0.0)]),
        'e' => G::new(600.0).line(&[(85.0, 265.0), (520.0, 265.0)]).arc(
            (302.0, 260.0),
            218.0,
            260.0,
            1.0,
            318.0,
        ),
        'f' => G::new(370.0)
            .arc((280.0, 610.0), 130.0, 130.0, 55.0, 180.0)
            .line(&[(150.0, 610.0), (150.0, 0.0)])
            .line(&[(45.0, 500.0), (335.0, 500.0)]),
        'g' => G::new(610.0)
            .ellipse((295.0, 270.0), 215.0, 250.0)
            .line(&[(510.0, 520.0), (510.0, -30.0)])
            .arc((305.0, -30.0), 205.0, 170.0, 0.0, -155.0),
        'h' => G::new(590.0)
            .line(&[(100.0, 740.0), (100.0, 0.0)])
            .arc((295.0, 325.0), 195.0, 195.0, 180.0, 0.0)
            .line(&[(490.0, 325.0), (490.0, 0.0)]),
        'i' => G::new(210.0)
            .line(&[(105.0, 520.0), (105.0, 0.0)])
            .dot((105.0, 705.0), 1.2),
        'j' => G::new(240.0)
            .line(&[(140.0, 520.0), (140.0, -70.0)])
            .arc((15.0, -70.0), 125.0, 140.0, 0.0, -90.0)
            .dot((140.0, 705.0), 1.2),
        'k' => G::new(530.0)
            .line(&[(100.0, 740.0), (100.0, 0.0)])
            .line(&[(450.0, 520.0), (100.0, 195.0)])
            .line(&[(230.0, 315.0), (470.0, 0.0)]),
        'l' => G::new(210.0).line(&[(105.0, 740.0), (105.0, 0.0)]),
        'm' => G::new(800.0)
            .line(&[(95.0, 520.0), (95.0, 0.0)])
            .arc((247.0, 355.0), 152.0, 165.0, 180.0, 0.0)
            .line(&[(399.0, 355.0), (399.0, 0.0)])
            .arc((551.0, 355.0), 152.0, 165.0, 180.0, 0.0)
            .line(&[(703.0, 355.0), (703.0, 0.0)]),
        'n' => G::new(590.0)
            .line(&[(100.0, 520.0), (100.0, 0.0)])
            .arc((295.0, 325.0), 195.0, 195.0, 180.0, 0.0)
            .line(&[(490.0, 325.0), (490.0, 0.0)]),
        'o' => G::new(610.0).ellipse((305.0, 260.0), 222.0, 260.0),
        'p' => G::new(610.0)
            .line(&[(100.0, 520.0), (100.0, -210.0)])
            .ellipse((315.0, 260.0), 215.0, 260.0),
        'q' => G::new(610.0)
            .ellipse((295.0, 260.0), 215.0, 260.0)
            .line(&[(510.0, 520.0), (510.0, -210.0)]),
        'r' => G::new(400.0).line(&[(100.0, 520.0), (100.0, 0.0)]).arc(
            (285.0, 325.0),
            185.0,
            195.0,
            180.0,
            68.0,
        ),
        's' => G::new(520.0)
            .arc((262.0, 392.0), 165.0, 128.0, 25.0, 270.0)
            .line(&[(262.0, 264.0), (270.0, 262.0)])
            .arc((270.0, 131.0), 178.0, 131.0, 90.0, -155.0),
        't' => G::new(390.0)
            .line(&[(175.0, 700.0), (175.0, 125.0)])
            .arc((295.0, 125.0), 120.0, 125.0, 180.0, 300.0)
            .line(&[(55.0, 520.0), (345.0, 520.0)]),
        'u' => G::new(590.0)
            .line(&[(100.0, 520.0), (100.0, 195.0)])
            .arc((295.0, 195.0), 195.0, 195.0, 180.0, 360.0)
            .line(&[(490.0, 520.0), (490.0, 0.0)]),
        'v' => G::new(550.0).line(&[(65.0, 520.0), (275.0, 0.0), (485.0, 520.0)]),
        'w' => G::new(750.0).line(&[
            (55.0, 520.0),
            (210.0, 0.0),
            (375.0, 430.0),
            (540.0, 0.0),
            (695.0, 520.0),
        ]),
        'x' => G::new(550.0)
            .line(&[(85.0, 520.0), (465.0, 0.0)])
            .line(&[(465.0, 520.0), (85.0, 0.0)]),
        'y' => G::new(560.0)
            .line(&[(65.0, 520.0), (290.0, 5.0)])
            .line(&[(495.0, 520.0), (225.0, -210.0)]),
        'z' => G::new(550.0).line(&[(95.0, 520.0), (455.0, 520.0), (85.0, 0.0), (465.0, 0.0)]),
        // ---------------------------------------------------------- figures
        '0' => G::new(600.0).ellipse((300.0, 350.0), 215.0, 350.0),
        '1' => G::new(600.0).line(&[(150.0, 545.0), (330.0, 700.0), (330.0, 0.0)]),
        '2' => G::new(600.0)
            .arc((298.0, 500.0), 200.0, 200.0, 158.0, -32.0)
            .line(&[(468.0, 394.0), (95.0, 0.0), (515.0, 0.0)]),
        '3' => G::new(600.0)
            .arc((292.0, 530.0), 182.0, 170.0, 158.0, -90.0)
            .line(&[(292.0, 360.0), (270.0, 360.0)])
            .arc((292.0, 190.0), 215.0, 190.0, 90.0, -160.0),
        '4' => G::new(600.0).line(&[(430.0, 0.0), (430.0, 700.0), (75.0, 205.0), (545.0, 205.0)]),
        '5' => G::new(600.0)
            .line(&[(495.0, 700.0), (150.0, 700.0), (128.0, 390.0)])
            .arc((298.0, 232.0), 212.0, 232.0, 137.0, -150.0),
        '6' => G::new(600.0)
            .ellipse((300.0, 232.0), 212.0, 232.0)
            .line(&[(440.0, 700.0), (122.0, 330.0)]),
        '7' => G::new(600.0).line(&[(85.0, 700.0), (520.0, 700.0), (225.0, 0.0)]),
        '8' => G::new(600.0).ellipse((300.0, 532.0), 178.0, 168.0).ellipse(
            (300.0, 190.0),
            215.0,
            190.0,
        ),
        '9' => G::new(600.0)
            .ellipse((300.0, 468.0), 212.0, 232.0)
            .line(&[(478.0, 370.0), (160.0, 0.0)]),
        // ---------------------------------------------------------- punctuation
        '.' => G::new(230.0).dot((115.0, 0.0), 1.25),
        ',' => G::new(230.0).line(&[(125.0, 10.0), (85.0, -115.0)]),
        ':' => G::new(230.0)
            .dot((115.0, 0.0), 1.25)
            .dot((115.0, 440.0), 1.25),
        ';' => G::new(230.0)
            .line(&[(125.0, 10.0), (85.0, -115.0)])
            .dot((120.0, 440.0), 1.25),
        '!' => G::new(230.0)
            .line(&[(115.0, 700.0), (115.0, 215.0)])
            .dot((115.0, 0.0), 1.25),
        '?' => G::new(540.0)
            .arc((270.0, 515.0), 185.0, 185.0, 158.0, -55.0)
            .line(&[(376.0, 363.0), (275.0, 270.0), (275.0, 210.0)])
            .dot((275.0, 0.0), 1.25),
        '\'' => G::new(200.0).line(&[(100.0, 720.0), (100.0, 520.0)]),
        '"' => G::new(330.0)
            .line(&[(100.0, 720.0), (100.0, 520.0)])
            .line(&[(230.0, 720.0), (230.0, 520.0)]),
        '^' => G::new(500.0).line(&[(90.0, 430.0), (250.0, 700.0), (410.0, 430.0)]),
        '~' => G::new(560.0).line(&[
            (80.0, 280.0),
            (150.0, 360.0),
            (230.0, 350.0),
            (330.0, 290.0),
            (410.0, 280.0),
            (480.0, 360.0),
        ]),
        '{' => G::new(360.0).line(&[
            (270.0, 750.0),
            (190.0, 720.0),
            (190.0, 370.0),
            (110.0, 300.0),
            (190.0, 230.0),
            (190.0, -120.0),
            (270.0, -150.0),
        ]),
        '}' => G::new(360.0).line(&[
            (90.0, 750.0),
            (170.0, 720.0),
            (170.0, 370.0),
            (250.0, 300.0),
            (170.0, 230.0),
            (170.0, -120.0),
            (90.0, -150.0),
        ]),
        '`' => G::new(300.0).line(&[(110.0, 720.0), (190.0, 610.0)]),
        '-' => G::new(400.0).line(&[(80.0, 290.0), (320.0, 290.0)]),
        '–' => G::new(560.0).line(&[(70.0, 290.0), (490.0, 290.0)]),
        '—' => G::new(860.0).line(&[(70.0, 290.0), (790.0, 290.0)]),
        '−' => G::new(560.0).line(&[(90.0, 320.0), (470.0, 320.0)]),
        '_' => G::new(560.0).line(&[(40.0, -120.0), (520.0, -120.0)]),
        '+' => G::new(560.0)
            .line(&[(90.0, 320.0), (470.0, 320.0)])
            .line(&[(280.0, 130.0), (280.0, 510.0)]),
        '=' => G::new(560.0)
            .line(&[(90.0, 410.0), (470.0, 410.0)])
            .line(&[(90.0, 230.0), (470.0, 230.0)]),
        '×' => G::new(560.0)
            .line(&[(130.0, 170.0), (430.0, 470.0)])
            .line(&[(430.0, 170.0), (130.0, 470.0)]),
        '<' => G::new(560.0).line(&[(450.0, 520.0), (110.0, 320.0), (450.0, 120.0)]),
        '>' => G::new(560.0).line(&[(110.0, 520.0), (450.0, 320.0), (110.0, 120.0)]),
        '/' => G::new(440.0).line(&[(70.0, -60.0), (370.0, 760.0)]),
        '\\' => G::new(440.0).line(&[(70.0, 760.0), (370.0, -60.0)]),
        '|' => G::new(240.0).line(&[(120.0, 760.0), (120.0, -150.0)]),
        '(' => G::new(330.0).arc((360.0, 290.0), 230.0, 470.0, 118.0, 242.0),
        ')' => G::new(330.0).arc((-30.0, 290.0), 230.0, 470.0, 62.0, -62.0),
        '[' => G::new(330.0).line(&[
            (250.0, 750.0),
            (110.0, 750.0),
            (110.0, -150.0),
            (250.0, -150.0),
        ]),
        ']' => G::new(330.0).line(&[
            (80.0, 750.0),
            (220.0, 750.0),
            (220.0, -150.0),
            (80.0, -150.0),
        ]),
        '*' => G::new(460.0)
            .line(&[(230.0, 720.0), (230.0, 440.0)])
            .line(&[(105.0, 650.0), (355.0, 510.0)])
            .line(&[(355.0, 650.0), (105.0, 510.0)]),
        '#' => G::new(640.0)
            .line(&[(250.0, 0.0), (290.0, 700.0)])
            .line(&[(390.0, 0.0), (430.0, 700.0)])
            .line(&[(100.0, 460.0), (560.0, 460.0)])
            .line(&[(85.0, 240.0), (545.0, 240.0)]),
        '%' => G::new(760.0)
            .ellipse((200.0, 560.0), 105.0, 140.0)
            .ellipse((560.0, 140.0), 105.0, 140.0)
            .line(&[(590.0, 700.0), (170.0, 0.0)]),
        '&' => G::new(680.0)
            .arc((290.0, 560.0), 130.0, 140.0, -20.0, 225.0)
            .line(&[(198.0, 461.0), (620.0, 0.0)])
            .arc((290.0, 200.0), 200.0, 200.0, 125.0, 330.0)
            .line(&[(463.0, 100.0), (560.0, 280.0)]),
        '@' => G::new(860.0)
            .ellipse((430.0, 290.0), 130.0, 160.0)
            .line(&[(560.0, 450.0), (560.0, 200.0)])
            .arc((430.0, 290.0), 340.0, 380.0, -20.0, 335.0),
        '$' => base_glyph('S')?.line(&[(305.0, 790.0), (305.0, -90.0)]),
        '°' => G::new(360.0).ellipse((180.0, 600.0), 90.0, 90.0),
        '·' => G::new(260.0).dot((130.0, 330.0), 1.3),
        '•' => G::new(320.0).dot((160.0, 320.0), 2.2),
        '…' => G::new(720.0)
            .dot((120.0, 0.0), 1.25)
            .dot((360.0, 0.0), 1.25)
            .dot((600.0, 0.0), 1.25),
        '→' => G::new(700.0).line(&[(80.0, 320.0), (610.0, 320.0)]).line(&[
            (420.0, 510.0),
            (610.0, 320.0),
            (420.0, 130.0),
        ]),
        '←' => G::new(700.0).line(&[(90.0, 320.0), (620.0, 320.0)]).line(&[
            (280.0, 510.0),
            (90.0, 320.0),
            (280.0, 130.0),
        ]),
        '↑' => G::new(560.0).line(&[(280.0, 30.0), (280.0, 690.0)]).line(&[
            (90.0, 500.0),
            (280.0, 690.0),
            (470.0, 500.0),
        ]),
        '↓' => G::new(560.0).line(&[(280.0, 690.0), (280.0, 30.0)]).line(&[
            (90.0, 220.0),
            (280.0, 30.0),
            (470.0, 220.0),
        ]),
        '▸' | '►' | '▶' => G::new(480.0)
            .line(&[
                (130.0, 560.0),
                (130.0, 80.0),
                (380.0, 320.0),
                (130.0, 560.0),
            ])
            .line(&[
                (170.0, 420.0),
                (170.0, 220.0),
                (270.0, 320.0),
                (170.0, 420.0),
            ]),
        '◂' | '◄' | '◀' => G::new(480.0)
            .line(&[
                (350.0, 560.0),
                (350.0, 80.0),
                (100.0, 320.0),
                (350.0, 560.0),
            ])
            .line(&[
                (310.0, 420.0),
                (310.0, 220.0),
                (210.0, 320.0),
                (310.0, 420.0),
            ]),
        '✓' => G::new(620.0).line(&[(80.0, 330.0), (240.0, 140.0), (540.0, 560.0)]),
        '★' => {
            let mut points = Vec::new();
            for i in 0..=10 {
                let r = if i % 2 == 0 { 340.0 } else { 140.0 };
                let a = (90.0 + i as f32 * 36.0).to_radians();
                points.push((360.0 + r * a.cos(), 330.0 + r * a.sin()));
            }
            G::new(720.0).line(&points)
        }
        _ => return None,
    })
}

fn composed_glyph(ch: char) -> Option<G> {
    use Mark::*;
    let (base, kind) = match ch {
        'á' => ('a', Acute),
        'à' => ('a', Grave),
        'â' => ('a', Circumflex),
        'ã' => ('a', Tilde),
        'ä' => ('a', Diaeresis),
        'å' => ('a', Ring),
        'é' => ('e', Acute),
        'è' => ('e', Grave),
        'ê' => ('e', Circumflex),
        'ë' => ('e', Diaeresis),
        'í' => ('ı', Acute),
        'ì' => ('ı', Grave),
        'î' => ('ı', Circumflex),
        'ï' => ('ı', Diaeresis),
        'ó' => ('o', Acute),
        'ò' => ('o', Grave),
        'ô' => ('o', Circumflex),
        'õ' => ('o', Tilde),
        'ö' => ('o', Diaeresis),
        'ú' => ('u', Acute),
        'ù' => ('u', Grave),
        'û' => ('u', Circumflex),
        'ü' => ('u', Diaeresis),
        'ñ' => ('n', Tilde),
        'ÿ' => ('y', Diaeresis),
        'ç' => ('c', Cedilla),
        'Á' => ('A', Acute),
        'À' => ('A', Grave),
        'Â' => ('A', Circumflex),
        'Ã' => ('A', Tilde),
        'Ä' => ('A', Diaeresis),
        'Å' => ('A', Ring),
        'É' => ('E', Acute),
        'È' => ('E', Grave),
        'Ê' => ('E', Circumflex),
        'Ë' => ('E', Diaeresis),
        'Í' => ('I', Acute),
        'Ì' => ('I', Grave),
        'Î' => ('I', Circumflex),
        'Ï' => ('I', Diaeresis),
        'Ó' => ('O', Acute),
        'Ò' => ('O', Grave),
        'Ô' => ('O', Circumflex),
        'Õ' => ('O', Tilde),
        'Ö' => ('O', Diaeresis),
        'Ú' => ('U', Acute),
        'Ù' => ('U', Grave),
        'Û' => ('U', Circumflex),
        'Ü' => ('U', Diaeresis),
        'Ñ' => ('N', Tilde),
        'Ç' => ('C', Cedilla),
        _ => return None,
    };
    let glyph = if base == 'ı' {
        G::new(210.0).line(&[(105.0, 520.0), (105.0, 0.0)])
    } else {
        base_glyph(base)?
    };
    let upper = base.is_uppercase();
    let mark_base = if upper { 790.0 } else { 610.0 };
    // Optical centre: the bowl of a/g sits left of the stem.
    let cx = match base {
        'a' | 'd' | 'q' | 'g' => 290.0,
        'C' => 390.0,
        'c' => 305.0,
        _ => glyph.advance * 0.5,
    };
    Some(glyph.with(mark(kind, cx, mark_base)))
}

fn unknown_glyph() -> G {
    G::new(560.0).line(&[
        (90.0, 0.0),
        (90.0, 700.0),
        (470.0, 700.0),
        (470.0, 0.0),
        (90.0, 0.0),
    ])
}

fn table() -> &'static HashMap<char, Glyph> {
    static TABLE: OnceLock<HashMap<char, Glyph>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        let mut chars: Vec<char> = (' '..='~').collect();
        chars.extend(
            "\u{a0}áàâãäåéèêëíìîïóòôõöúùûüñÿçÁÀÂÃÄÅÉÈÊËÍÌÎÏÓÒÔÕÖÚÙÛÜÑÇ–—−×·•…→←↑↓▸►▶◂◄◀✓★°".chars(),
        );
        for ch in chars {
            if let Some(g) = base_glyph(ch).or_else(|| composed_glyph(ch)) {
                map.insert(ch, g.done());
            }
        }
        // Ligature-free fallbacks for a few typographic forms.
        for (ch, alias) in [
            ('æ', 'e'),
            ('œ', 'o'),
            ('ø', 'o'),
            ('ß', 'B'),
            ('Ø', 'O'),
            ('Æ', 'E'),
            ('Œ', 'O'),
        ] {
            if let Some(g) = map.get(&alias).cloned() {
                map.insert(ch, g);
            }
        }
        map.insert('\u{fffd}', unknown_glyph().done());
        map
    })
}

fn glyph_for(ch: char) -> &'static Glyph {
    let table = table();
    table
        .get(&ch)
        .or_else(|| {
            // Fold unsupported letters to their uppercase/lowercase partner.
            let upper: Vec<char> = ch.to_uppercase().collect();
            (upper.len() == 1).then(|| table.get(&upper[0])).flatten()
        })
        .unwrap_or_else(|| &table[&'\u{fffd}'])
}

fn pair_kerning(left: char, right: char) -> f32 {
    match (left, right) {
        ('T', 'a' | 'c' | 'e' | 'o' | 's' | 'u' | 'r' | 'y' | 'á' | 'é' | 'ó') => -70.0,
        ('T', 'A') | ('A', 'T') => -60.0,
        ('V', 'a' | 'e' | 'o') | ('Y', 'a' | 'e' | 'o') => -60.0,
        ('A', 'V' | 'Y' | 'W') | ('V' | 'Y' | 'W', 'A') => -70.0,
        ('L', 'T' | 'V' | 'Y') => -60.0,
        ('r', '.' | ',') => -50.0,
        ('f', 'o' | 'e' | 'a') => -20.0,
        _ => 0.0,
    }
}

/// Width of `text` in pixels at `size` pixels per em.
pub fn measure(text: &str, size: f32, weight: Weight) -> f32 {
    let scale = size / UNITS_PER_EM;
    let mut width = 0.0;
    let mut previous = None;
    for ch in text.chars() {
        if let Some(left) = previous {
            width += pair_kerning(left, ch);
        }
        width += glyph_for(ch).advance + weight.tracking();
        previous = Some(ch);
    }
    width * scale
}

/// Pixel size that gives capitals a height of `cap_pixels`.
pub fn size_for_cap_height(cap_pixels: f32) -> f32 {
    cap_pixels * UNITS_PER_EM / CAP_HEIGHT
}

/// Text appearance for [`draw`].
#[derive(Clone, Copy, Debug)]
pub struct Style {
    /// Pixels per em.
    pub size: f32,
    pub weight: Weight,
    pub color: [u8; 3],
    /// Overall opacity in `0.0..=1.0`.
    pub alpha: f32,
}

impl Style {
    pub fn new(size: f32, weight: Weight, color: [u8; 3]) -> Self {
        Self {
            size,
            weight,
            color,
            alpha: 1.0,
        }
    }
}

#[inline]
fn segment_distance(px: f32, py: f32, a: P, b: P) -> f32 {
    let (bax, bay) = (b.0 - a.0, b.1 - a.1);
    let (pax, pay) = (px - a.0, py - a.1);
    let len = bax * bax + bay * bay;
    let h = if len > 0.0 {
        ((pax * bax + pay * bay) / len).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (pax - bax * h, pay - bay * h);
    (dx * dx + dy * dy).sqrt()
}

/// Draws `text` with its baseline at pixel row `baseline` and its left edge at
/// `x`, blending into a tightly packed RGBA8 `frame`. Returns the advance.
pub fn draw(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    baseline: f32,
    text: &str,
    style: Style,
) -> f32 {
    draw_transformed(frame, width, height, x, baseline, text, style, &|_, _| {
        (0.0, 0.0, 1.0)
    })
}

/// Like [`draw`], but `per_glyph(index, glyph_count)` returns an
/// `(offset_x, offset_y, opacity)` triple applied to each character. The
/// start-up animation uses this to stagger individual letters.
#[allow(clippy::too_many_arguments)]
pub fn draw_transformed(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    baseline: f32,
    text: &str,
    style: Style,
    per_glyph: &dyn Fn(usize, usize) -> (f32, f32, f32),
) -> f32 {
    if width == 0 || height == 0 || style.size <= 0.0 || frame.len() < width * height * 4 {
        return 0.0;
    }
    let scale = style.size / UNITS_PER_EM;
    // Keep very small text legible: never thinner than ~1.05 px.
    let stroke = (style.weight.stroke() * scale).max(1.05);
    let half = stroke * 0.5;
    let count = text.chars().count();
    let mut pen = 0.0f32;
    let mut previous = None;
    let mut pixel_segs: Vec<(P, P, f32)> = Vec::with_capacity(64);
    for (index, ch) in text.chars().enumerate() {
        if let Some(left) = previous {
            pen += pair_kerning(left, ch);
        }
        previous = Some(ch);
        let glyph = glyph_for(ch);
        let (dx, dy, opacity) = per_glyph(index, count);
        let alpha = (style.alpha * opacity).clamp(0.0, 1.0);
        let origin_x = x + pen * scale + dx;
        let origin_y = baseline + dy;
        pen += glyph.advance + style.weight.tracking();
        if alpha <= 0.0 || glyph.segs.is_empty() {
            continue;
        }
        pixel_segs.clear();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for seg in &glyph.segs {
            let a = (origin_x + seg.a.0 * scale, origin_y - seg.a.1 * scale);
            let b = (origin_x + seg.b.0 * scale, origin_y - seg.b.1 * scale);
            let r = half * seg.radius;
            min_x = min_x.min(a.0.min(b.0) - r);
            max_x = max_x.max(a.0.max(b.0) + r);
            min_y = min_y.min(a.1.min(b.1) - r);
            max_y = max_y.max(a.1.max(b.1) + r);
            pixel_segs.push((a, b, r));
        }
        let x0 = (min_x - 1.0).floor().max(0.0) as usize;
        let y0 = (min_y - 1.0).floor().max(0.0) as usize;
        let x1 = ((max_x + 1.0).ceil().max(0.0) as usize).min(width);
        let y1 = ((max_y + 1.0).ceil().max(0.0) as usize).min(height);
        for py in y0..y1 {
            let cy = py as f32 + 0.5;
            let row = py * width;
            for px in x0..x1 {
                let cx = px as f32 + 0.5;
                let mut best = f32::MAX;
                for &(a, b, r) in &pixel_segs {
                    // Cheap reject using the segment's bounding box.
                    if cx < a.0.min(b.0) - r - 1.0
                        || cx > a.0.max(b.0) + r + 1.0
                        || cy < a.1.min(b.1) - r - 1.0
                        || cy > a.1.max(b.1) + r + 1.0
                    {
                        continue;
                    }
                    let d = segment_distance(cx, cy, a, b) - r;
                    if d < best {
                        best = d;
                        if best <= -0.5 {
                            break;
                        }
                    }
                }
                let coverage = (0.5 - best).clamp(0.0, 1.0) * alpha;
                if coverage <= 0.0 {
                    continue;
                }
                let i = (row + px) * 4;
                for c in 0..3 {
                    let dst = frame[i + c] as f32;
                    frame[i + c] = (dst + (style.color[c] as f32 - dst) * coverage).round() as u8;
                }
            }
        }
    }
    pen * scale
}

/// Convenience wrapper: draws text whose capitals start at pixel row `top`.
pub fn draw_top(
    frame: &mut [u8],
    width: usize,
    height: usize,
    x: f32,
    top: f32,
    text: &str,
    style: Style,
) -> f32 {
    let baseline = top + CAP_HEIGHT * style.size / UNITS_PER_EM;
    draw(frame, width, height, x, baseline, text, style)
}

/// Shortens `text` with an ellipsis so it fits in `max_width` pixels.
pub fn ellipsize(text: &str, size: f32, weight: Weight, max_width: f32) -> String {
    if measure(text, size, weight) <= max_width {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>().trim_end().to_string() + "…";
        if measure(&candidate, size, weight) <= max_width {
            return candidate;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: usize, h: usize) -> Vec<u8> {
        vec![0u8; w * h * 4]
    }

    #[test]
    fn every_printable_ascii_and_portuguese_letter_has_a_designed_glyph() {
        let unknown = &table()[&'\u{fffd}'] as *const Glyph;
        for ch in (' '..='~').chain("áàâãéêíóôõúçÁÀÂÃÉÊÍÓÔÕÚÇ·•…−".chars())
        {
            assert!(
                !std::ptr::eq(glyph_for(ch), unknown),
                "missing glyph for {ch:?}"
            );
        }
    }

    #[test]
    fn drawing_is_anti_aliased_and_clipped() {
        let (w, h) = (120, 40);
        let mut frame = canvas(w, h);
        draw_top(
            &mut frame,
            w,
            h,
            -5.0,
            6.0,
            "Aceris",
            Style::new(36.0, Weight::Semibold, [255, 255, 255]),
        );
        let values: Vec<u8> = frame.chunks(4).map(|p| p[0]).collect();
        assert!(values.iter().any(|&v| v == 255), "solid stroke interior");
        assert!(
            values.iter().any(|&v| v > 0 && v < 255),
            "partial coverage edges"
        );
    }

    #[test]
    fn heavier_weights_are_wider_and_darker() {
        let regular = measure("Jogar", 40.0, Weight::Regular);
        let bold = measure("Jogar", 40.0, Weight::Bold);
        assert!(bold > regular);
        let ink = |weight| {
            let (w, h) = (200, 60);
            let mut frame = canvas(w, h);
            draw_top(
                &mut frame,
                w,
                h,
                4.0,
                8.0,
                "Jogar",
                Style::new(40.0, weight, [255, 255, 255]),
            );
            frame.chunks(4).map(|p| p[0] as u32).sum::<u32>()
        };
        assert!(ink(Weight::Bold) > ink(Weight::Regular));
    }

    #[test]
    fn accents_sit_above_the_x_height() {
        let (w, h) = (60, 60);
        let mut plain = canvas(w, h);
        let mut accented = canvas(w, h);
        let style = Style::new(40.0, Weight::Regular, [255, 255, 255]);
        draw(&mut plain, w, h, 5.0, 45.0, "a", style);
        draw(&mut accented, w, h, 5.0, 45.0, "ã", style);
        let top_ink = |f: &Vec<u8>| f[..w * 4 * 18].chunks(4).map(|p| p[0] as u32).sum::<u32>();
        assert_eq!(top_ink(&plain), 0);
        assert!(top_ink(&accented) > 0);
    }

    #[test]
    fn ellipsize_respects_the_width_limit() {
        let text = "Uma aventura extremamente longa";
        let short = ellipsize(text, 20.0, Weight::Regular, 120.0);
        assert!(short.ends_with('…'));
        assert!(measure(&short, 20.0, Weight::Regular) <= 120.0);
        assert_eq!(ellipsize("Curto", 20.0, Weight::Regular, 500.0), "Curto");
    }
}
