//! Cheat codes: a parser for the community Gateway-style text format and an
//! interpreter that runs enabled codes against guest memory once per frame.
//!
//! Original Aceris implementation written from the publicly documented code
//! format. Supported opcodes: `0` / `1` / `2` (32/16/8-bit writes), `3`–`6`
//! (32-bit greater/less/equal/not-equal conditions), `7` (16-bit masked
//! equality), `8`-style `B` (load offset), `D3` (set offset), `C` (repeat),
//! `D0` (end conditional), `D1` (end repeat), `D2` (end all), `D4`/`D5`
//! (add/set data register), `D6`/`D7`/`D8`/`D9` (store/load via the offset)
//! and `DC` (offset add).

use std::fmt;

/// Guest memory as seen by cheats.
pub trait CheatMemory {
    fn read8(&mut self, address: u32) -> Option<u8>;
    fn write8(&mut self, address: u32, value: u8) -> bool;

    fn read16(&mut self, address: u32) -> Option<u16> {
        Some(u16::from_le_bytes([
            self.read8(address)?,
            self.read8(address.wrapping_add(1))?,
        ]))
    }
    fn read32(&mut self, address: u32) -> Option<u32> {
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8(address.wrapping_add(index as u32))?;
        }
        Some(u32::from_le_bytes(bytes))
    }
    fn write16(&mut self, address: u32, value: u16) -> bool {
        value
            .to_le_bytes()
            .into_iter()
            .enumerate()
            .all(|(i, b)| self.write8(address.wrapping_add(i as u32), b))
    }
    fn write32(&mut self, address: u32, value: u32) -> bool {
        value
            .to_le_bytes()
            .into_iter()
            .enumerate()
            .all(|(i, b)| self.write8(address.wrapping_add(i as u32), b))
    }
}

/// One two-word instruction of a cheat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub a: u32,
    pub b: u32,
}

/// A named cheat made of instructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cheat {
    pub name: String,
    pub comment: String,
    pub enabled: bool,
    pub lines: Vec<Line>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    BadLine { line: usize, text: String },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLine { line, text } => write!(f, "invalid cheat line {line}: {text}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Errors while associating local cheat definitions with the active game.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigurationError {
    /// No image has been loaded into the system.
    NoImageLoaded,
    /// The image has no validated, non-zero Title ID.
    TitleIdentityUnavailable,
    /// The supplied cheat text is malformed.
    Parse(ParseError),
}

impl fmt::Display for ConfigurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoImageLoaded => f.write_str("no game image has been loaded"),
            Self::TitleIdentityUnavailable => {
                f.write_str("the active game has no validated Title ID")
            }
            Self::Parse(error) => write!(f, "invalid cheat configuration: {error}"),
        }
    }
}

impl std::error::Error for ConfigurationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ParseError> for ConfigurationError {
    fn from(error: ParseError) -> Self {
        Self::Parse(error)
    }
}

/// Parses cheat text. Format: `[Name]` starts a cheat (a leading `*` marks it
/// enabled), `#` lines are comments, other lines are `XXXXXXXX YYYYYYYY`.
pub fn parse(text: &str) -> Result<Vec<Cheat>, ParseError> {
    let mut cheats: Vec<Cheat> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            if let Some(cheat) = cheats.last_mut() {
                if !cheat.comment.is_empty() {
                    cheat.comment.push(' ');
                }
                cheat.comment.push_str(comment.trim());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            let (enabled, name) = match rest.strip_prefix('*') {
                Some(name) => (true, name),
                None => (false, rest),
            };
            cheats.push(Cheat {
                name: name.trim().to_string(),
                comment: String::new(),
                enabled,
                lines: Vec::new(),
            });
            continue;
        }
        let bad = || ParseError::BadLine {
            line: index + 1,
            text: line.to_string(),
        };
        let mut parts = line.split_whitespace();
        let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(bad());
        };
        let a = u32::from_str_radix(a, 16).map_err(|_| bad())?;
        let b = u32::from_str_radix(b, 16).map_err(|_| bad())?;
        cheats.last_mut().ok_or_else(bad)?.lines.push(Line { a, b });
    }
    Ok(cheats)
}

/// Serialises cheats back to text (`parse(serialize(x)) == x`).
pub fn serialize(cheats: &[Cheat]) -> String {
    let mut out = String::new();
    for cheat in cheats {
        out.push_str(&format!(
            "[{}{}]\n",
            if cheat.enabled { "*" } else { "" },
            cheat.name
        ));
        if !cheat.comment.is_empty() {
            out.push_str(&format!("# {}\n", cheat.comment));
        }
        for line in &cheat.lines {
            out.push_str(&format!("{:08X} {:08X}\n", line.a, line.b));
        }
        out.push('\n');
    }
    out
}

#[derive(Clone, Copy)]
enum Frame {
    /// Inside a conditional; `active` says whether its body runs.
    If { parent_active: bool },
    /// Inside a repeat block starting at `start`, `remaining` more passes.
    Loop { start: usize, remaining: u32 },
}

/// Runs every enabled cheat once. Call after each emulated frame.
pub fn run_frame(cheats: &[Cheat], memory: &mut dyn CheatMemory) {
    for cheat in cheats.iter().filter(|cheat| cheat.enabled) {
        run_cheat(&cheat.lines, memory);
    }
}

fn run_cheat(lines: &[Line], memory: &mut dyn CheatMemory) {
    let mut offset: u32 = 0;
    let mut data: [u32; 2] = [0; 2];
    let mut active = true;
    let mut stack: Vec<Frame> = Vec::new();
    let mut pc = 0usize;
    let mut steps = 0usize;
    while pc < lines.len() {
        steps += 1;
        if steps > 100_000 {
            return;
        }
        let Line { a, b } = lines[pc];
        let opcode = a >> 28;
        let sub = (a >> 24) & 0xF;
        let address = (a & 0x0FFF_FFFF).wrapping_add(offset);
        pc += 1;

        // Structural opcodes are processed even when inactive.
        match (opcode, sub) {
            (0xD, 0x0) => {
                if let Some(Frame::If { parent_active }) = stack.pop() {
                    active = parent_active;
                }
                continue;
            }
            (0xD, 0x1) => {
                match stack.pop() {
                    Some(Frame::Loop { start, remaining }) if remaining > 0 && active => {
                        stack.push(Frame::Loop {
                            start,
                            remaining: remaining - 1,
                        });
                        pc = start;
                    }
                    Some(other @ Frame::If { .. }) => stack.push(other),
                    _ => {}
                }
                continue;
            }
            (0xD, 0x2) => return,
            (0x3..=0x7, _) | (0xC, _) if !active => {
                // Nested blocks still need matching ends.
                if opcode != 0xC {
                    stack.push(Frame::If {
                        parent_active: false,
                    });
                } else {
                    stack.push(Frame::Loop {
                        start: pc,
                        remaining: 0,
                    });
                }
                continue;
            }
            _ => {}
        }
        if !active {
            continue;
        }
        let cond = |memory: &mut dyn CheatMemory, test: fn(u32, u32) -> bool| {
            memory.read32(a & 0x0FFF_FFFF).is_some_and(|v| test(b, v))
        };
        match opcode {
            0x0 => {
                memory.write32(address, b);
            }
            0x1 => {
                memory.write16(address, b as u16);
            }
            0x2 => {
                memory.write8(address, b as u8);
            }
            0x3 | 0x4 | 0x5 | 0x6 => {
                let result = match opcode {
                    0x3 => cond(memory, |imm, v| imm > v),
                    0x4 => cond(memory, |imm, v| imm < v),
                    0x5 => cond(memory, |imm, v| imm == v),
                    _ => cond(memory, |imm, v| imm != v),
                };
                stack.push(Frame::If {
                    parent_active: active,
                });
                active = result;
            }
            0x7 => {
                let mask = (b >> 16) as u16;
                let imm = b as u16;
                let result = memory
                    .read16(a & 0x0FFF_FFFF)
                    .is_some_and(|v| (!mask & v) == imm);
                stack.push(Frame::If {
                    parent_active: active,
                });
                active = result;
            }
            0xB => {
                if let Some(v) = memory.read32(a & 0x0FFF_FFFF) {
                    offset = v;
                }
            }
            0xC => {
                stack.push(Frame::Loop {
                    start: pc,
                    remaining: b.min(10_000),
                });
            }
            0xD => match sub {
                0x3 => offset = b,
                0x4 => data[0] = data[0].wrapping_add(b),
                0x5 => data[0] = b,
                0x6 => {
                    memory.write32(b.wrapping_add(offset), data[0]);
                    data[1] = data[1].wrapping_add(4);
                }
                0x7 => {
                    memory.write16(b.wrapping_add(offset), data[0] as u16);
                }
                0x8 => {
                    if let Some(v) = memory.read32(b.wrapping_add(offset)) {
                        data[0] = v;
                    }
                }
                0x9 => {
                    if let Some(v) = memory.read16(b.wrapping_add(offset)) {
                        data[0] = u32::from(v);
                    }
                }
                0xC => offset = offset.wrapping_add(b),
                _ => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Ram(HashMap<u32, u8>);
    impl CheatMemory for Ram {
        fn read8(&mut self, address: u32) -> Option<u8> {
            Some(*self.0.get(&address).unwrap_or(&0))
        }
        fn write8(&mut self, address: u32, value: u8) -> bool {
            self.0.insert(address, value);
            true
        }
    }

    fn one(text: &str) -> Vec<Cheat> {
        parse(text).unwrap()
    }

    #[test]
    fn parses_names_comments_enabled_flag_and_round_trips() {
        let text = "[*Infinite HP]\n# keeps health full\n00100000 000003E7\n\n[Other]\n20100004 00000001\n";
        let cheats = one(text);
        assert_eq!(cheats.len(), 2);
        assert!(cheats[0].enabled && !cheats[1].enabled);
        assert_eq!(cheats[0].comment, "keeps health full");
        assert_eq!(parse(&serialize(&cheats)).unwrap(), cheats);
        assert!(parse("[x]\nZZZZ 1\n").is_err());
        assert!(parse("00000000 00000000\n").is_err());
    }

    #[test]
    fn writes_of_each_width_honour_the_enabled_flag() {
        let mut ram = Ram::default();
        let cheats =
            one("[*a]\n00100000 11223344\n10100010 0000BEEF\n20100020 000000AB\n[b]\n00100030 1\n");
        run_frame(&cheats, &mut ram);
        assert_eq!(ram.read32(0x100000), Some(0x11223344));
        assert_eq!(ram.read16(0x100010), Some(0xBEEF));
        assert_eq!(ram.read8(0x100020), Some(0xAB));
        assert_eq!(ram.read32(0x100030), Some(0));
    }

    #[test]
    fn conditionals_gate_their_body_and_nest() {
        let mut ram = Ram::default();
        ram.write32(0x200000, 5);
        let cheats = one("[*eq]\n50200000 00000005\n00300000 1\nD0000000 0\n\
             50200000 00000006\n00300004 1\nD0000000 0\n\
             30200000 00000009\n50200000 00000005\n00300008 1\nD0000000 0\nD0000000 0\n0030000C 1\n");
        run_frame(&cheats, &mut ram);
        assert_eq!(ram.read32(0x300000), Some(1));
        assert_eq!(ram.read32(0x300004), Some(0));
        assert_eq!(ram.read32(0x300008), Some(1));
        assert_eq!(ram.read32(0x30000C), Some(1));
    }

    #[test]
    fn offset_register_and_pointer_loads_redirect_writes() {
        let mut ram = Ram::default();
        ram.write32(0x400000, 0x500000);
        let cheats = one("[*ptr]\nB0400000 0\n00000010 CAFEBABE\nD3000000 0\n00600000 7\n");
        run_frame(&cheats, &mut ram);
        assert_eq!(ram.read32(0x500010), Some(0xCAFEBABE));
        assert_eq!(ram.read32(0x600000), Some(7));
    }

    #[test]
    fn repeat_blocks_run_the_requested_extra_passes() {
        let mut ram = Ram::default();
        let cheats =
            one("[*loop]\nC0000000 00000003\nD4000000 00000002\nD6000000 00700000\nD1000000 0\n");
        run_frame(&cheats, &mut ram);
        assert_eq!(ram.read32(0x700000), Some(8));
    }

    #[test]
    fn end_all_stops_the_cheat_and_runaway_loops_are_bounded() {
        let mut ram = Ram::default();
        let cheats = one("[*stop]\n00800000 1\nD2000000 0\n00800004 1\n");
        run_frame(&cheats, &mut ram);
        assert_eq!(ram.read32(0x800004), Some(0));
        let looping = one("[*big]\nC0000000 FFFFFFFF\nD1000000 0\n");
        run_frame(&looping, &mut ram);
    }
}
