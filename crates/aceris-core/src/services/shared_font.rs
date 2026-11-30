//! System shared font served by `APT:GetSharedFont`.
//!
//! Aceris never ships Nintendo's font. The user supplies one of:
//! - `cbf_std.bcfnt.lz`: the LZ11-compressed font from the system archive;
//! - `cbf_std.bcfnt`: the same font, decompressed;
//! - `shared_font.bin`: a dump of the whole shared-memory block, taken on a
//!   console where the block was mapped at [`SHARED_FONT_ADDRESS`].
//!
//! The block layout (0x80-byte header followed by the font with absolute
//! pointers, magic `CFNU`) and the BCFNT section layout come from the public
//! 3dbrew pages "APT:GetSharedFont" and "BCFNT". The LZ11 decoder follows the
//! widely documented GBA/DS BIOS LZ77 type-0x11 format. Not hardware-verified.

/// Size of the shared-font memory block.
pub const SHARED_FONT_SIZE: usize = 0x33_2000;
/// Guest address the block is mapped at (start of the system region on Old 3DS).
pub const SHARED_FONT_ADDRESS: u32 = 0x1800_0000;
/// Size of the block header that precedes the font.
pub const SHARED_FONT_HEADER_SIZE: usize = 0x80;
/// Header status word meaning "font loaded".
const STATUS_LOADED: u32 = 2;

/// File names searched for a user-supplied font, in order of preference.
pub const SHARED_FONT_FILE_NAMES: &[&str] =
    &["shared_font.bin", "cbf_std.bcfnt.lz", "cbf_std.bcfnt"];

/// Why a font could not be prepared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharedFontError {
    /// LZ11 data is truncated or refers to bytes before the output start.
    BadCompression,
    /// The data is not a BCFNT font nor a shared-font dump.
    UnknownFormat,
    /// A section pointer falls outside the font.
    BadPointer,
    /// The font does not fit in the shared block.
    TooLarge,
}

impl std::fmt::Display for SharedFontError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::BadCompression => "LZ11 data is corrupt",
            Self::UnknownFormat => "not a BCFNT font or shared-font dump",
            Self::BadPointer => "BCFNT section pointer is out of range",
            Self::TooLarge => "font is larger than the shared-font block",
        };
        formatter.write_str(text)
    }
}

/// Decompresses LZ77 type 0x11 data.
pub fn lz11_decompress(input: &[u8]) -> Result<Vec<u8>, SharedFontError> {
    let byte = |index: usize| {
        input
            .get(index)
            .copied()
            .ok_or(SharedFontError::BadCompression)
    };
    if byte(0)? != 0x11 {
        return Err(SharedFontError::BadCompression);
    }
    let mut size = u32::from_le_bytes([byte(1)?, byte(2)?, byte(3)?, 0]) as usize;
    let mut position = 4;
    if size == 0 {
        size = u32::from_le_bytes([byte(4)?, byte(5)?, byte(6)?, byte(7)?]) as usize;
        position = 8;
    }
    if size > 64 * 1024 * 1024 {
        return Err(SharedFontError::TooLarge);
    }
    let mut output = Vec::with_capacity(size);
    while output.len() < size {
        let flags = byte(position)?;
        position += 1;
        for bit in (0..8).rev() {
            if output.len() >= size {
                break;
            }
            if flags & (1 << bit) == 0 {
                output.push(byte(position)?);
                position += 1;
                continue;
            }
            let b0 = byte(position)?;
            let (length, displacement, used) = match b0 >> 4 {
                0 => {
                    let (b1, b2) = (byte(position + 1)?, byte(position + 2)?);
                    let length = ((usize::from(b0 & 0xF) << 4) | usize::from(b1 >> 4)) + 0x11;
                    let displacement = ((usize::from(b1 & 0xF) << 8) | usize::from(b2)) + 1;
                    (length, displacement, 3)
                }
                1 => {
                    let (b1, b2, b3) = (
                        byte(position + 1)?,
                        byte(position + 2)?,
                        byte(position + 3)?,
                    );
                    let length = ((usize::from(b0 & 0xF) << 12)
                        | (usize::from(b1) << 4)
                        | usize::from(b2 >> 4))
                        + 0x111;
                    let displacement = ((usize::from(b2 & 0xF) << 8) | usize::from(b3)) + 1;
                    (length, displacement, 4)
                }
                high => {
                    let b1 = byte(position + 1)?;
                    let length = usize::from(high) + 1;
                    let displacement = ((usize::from(b0 & 0xF) << 8) | usize::from(b1)) + 1;
                    (length, displacement, 2)
                }
            };
            position += used;
            if displacement > output.len() {
                return Err(SharedFontError::BadCompression);
            }
            for _ in 0..length.min(size - output.len()) {
                output.push(output[output.len() - displacement]);
            }
        }
    }
    Ok(output)
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, SharedFontError> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or(SharedFontError::BadPointer)
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) -> Result<(), SharedFontError> {
    data.get_mut(offset..offset + 4)
        .ok_or(SharedFontError::BadPointer)?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Rebases every absolute pointer of a BCFNT font from `old_base` to
/// `new_base` and marks it `CFNU`.
///
/// `old_base` is the address the font's pointers currently assume for its
/// first byte: 0 for a font file (pointers are file offsets).
pub fn relocate_bcfnt(
    font: &mut [u8],
    old_base: u32,
    new_base: u32,
) -> Result<(), SharedFontError> {
    if font.len() < 0x14 || !matches!(&font[..4], b"CFNT" | b"CFNU") {
        return Err(SharedFontError::UnknownFormat);
    }
    let delta = new_base.wrapping_sub(old_base);
    // Converts a pointer to a section's data (8 bytes past its magic) into the
    // section's offset in `font`.
    let section = |pointer: u32| -> Result<usize, SharedFontError> {
        let offset = pointer
            .checked_sub(old_base)
            .and_then(|offset| offset.checked_sub(8))
            .ok_or(SharedFontError::BadPointer)? as usize;
        if offset + 8 > font.len() {
            return Err(SharedFontError::BadPointer);
        }
        Ok(offset)
    };
    let header_size = usize::from(u16::from_le_bytes([font[6], font[7]]));
    if font.get(header_size..header_size + 4) != Some(b"FINF") {
        return Err(SharedFontError::UnknownFormat);
    }
    let finf = header_size;
    let tglp = read_u32(font, finf + 0x10)?;
    let cwdh = read_u32(font, finf + 0x14)?;
    let cmap = read_u32(font, finf + 0x18)?;

    let mut patches = Vec::new();
    for (offset, pointer) in [
        (finf + 0x10, tglp),
        (finf + 0x14, cwdh),
        (finf + 0x18, cmap),
    ] {
        if pointer != 0 {
            patches.push(offset);
        }
    }
    if tglp != 0 {
        let section = section(tglp)?;
        patches.push(section + 0x1C); // sheet data
    }
    // CWDH and CMAP sections form linked lists through their "next" pointers.
    for (mut pointer, next_field) in [(cwdh, 0x0C), (cmap, 0x10)] {
        let mut guard = 0;
        while pointer != 0 {
            guard += 1;
            if guard > 4096 {
                return Err(SharedFontError::BadPointer);
            }
            let section = section(pointer)?;
            pointer = read_u32(font, section + next_field)?;
            if pointer != 0 {
                patches.push(section + next_field);
            }
        }
    }
    for offset in patches {
        let value = read_u32(font, offset)?;
        write_u32(font, offset, value.wrapping_add(delta))?;
    }
    font[..4].copy_from_slice(b"CFNU");
    Ok(())
}

/// Builds the full shared-memory block (header + relocated font) from a
/// user-supplied file in any of the supported formats.
pub fn build_shared_font_block(file: &[u8], region: u32) -> Result<Vec<u8>, SharedFontError> {
    // A dump of the block: header, then a font already based at the mapping.
    if file.len() > SHARED_FONT_HEADER_SIZE + 4
        && &file[SHARED_FONT_HEADER_SIZE..SHARED_FONT_HEADER_SIZE + 4] == b"CFNU"
    {
        if file.len() > SHARED_FONT_SIZE {
            return Err(SharedFontError::TooLarge);
        }
        let mut block = vec![0; SHARED_FONT_SIZE];
        block[..file.len()].copy_from_slice(file);
        return Ok(block);
    }
    let mut font = match file.first() {
        Some(0x11) => lz11_decompress(file)?,
        _ => file.to_vec(),
    };
    if font.len() + SHARED_FONT_HEADER_SIZE > SHARED_FONT_SIZE {
        return Err(SharedFontError::TooLarge);
    }
    relocate_bcfnt(
        &mut font,
        0,
        SHARED_FONT_ADDRESS + SHARED_FONT_HEADER_SIZE as u32,
    )?;
    let mut block = vec![0; SHARED_FONT_SIZE];
    block[0..4].copy_from_slice(&STATUS_LOADED.to_le_bytes());
    block[4..8].copy_from_slice(&region.to_le_bytes());
    block[8..12].copy_from_slice(&(font.len() as u32).to_le_bytes());
    block[SHARED_FONT_HEADER_SIZE..SHARED_FONT_HEADER_SIZE + font.len()].copy_from_slice(&font);
    Ok(block)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal BCFNT: header, FINF, TGLP, two chained CWDH, one CMAP and a
    /// 16-byte sheet. Pointers are file offsets to section data.
    pub(crate) fn synthetic_bcfnt() -> Vec<u8> {
        let mut font = vec![0u8; 0x100];
        font[..4].copy_from_slice(b"CFNT");
        font[4..6].copy_from_slice(&0xFEFFu16.to_le_bytes());
        font[6..8].copy_from_slice(&0x14u16.to_le_bytes());
        font[0xC..0x10].copy_from_slice(&0x100u32.to_le_bytes());
        let put = |font: &mut Vec<u8>, offset: usize, value: u32| {
            font[offset..offset + 4].copy_from_slice(&value.to_le_bytes())
        };
        // FINF at 0x14.
        font[0x14..0x18].copy_from_slice(b"FINF");
        put(&mut font, 0x14 + 0x10, 0x40 + 8); // TGLP
        put(&mut font, 0x14 + 0x14, 0x60 + 8); // CWDH #1
        put(&mut font, 0x14 + 0x18, 0xA0 + 8); // CMAP
        // TGLP at 0x40, sheet data at 0xE0.
        font[0x40..0x44].copy_from_slice(b"TGLP");
        put(&mut font, 0x40 + 0x1C, 0xE0);
        // CWDH #1 at 0x60 -> CWDH #2 at 0x80 -> end.
        font[0x60..0x64].copy_from_slice(b"CWDH");
        put(&mut font, 0x60 + 0x0C, 0x80 + 8);
        font[0x80..0x84].copy_from_slice(b"CWDH");
        // CMAP at 0xA0, no next.
        font[0xA0..0xA4].copy_from_slice(b"CMAP");
        font[0xE0..0xF0].copy_from_slice(&[0xAB; 16]);
        font
    }

    /// LZ11 "compressor" emitting literals plus one back-reference, enough to
    /// exercise the decoder.
    pub(crate) fn lz11_literals(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x11];
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()[..3]);
        for chunk in data.chunks(8) {
            out.push(0);
            out.extend_from_slice(chunk);
        }
        out
    }

    fn u32_at(data: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn lz11_decodes_literals_and_every_back_reference_form() {
        let data: Vec<u8> = (0..40u8).collect();
        assert_eq!(lz11_decompress(&lz11_literals(&data)).unwrap(), data);

        // "ab" then: short ref (len 4, disp 2), 3-byte ref (len 0x11, disp 2),
        // 4-byte ref (len 0x111, disp 2).
        let stream = [
            0x11,
            0x17,
            0x01,
            0x00, // size 0x117 = 2 + 4 + 0x11 + 0x100... trimmed below
            0b0011_1000,
            b'a',
            b'b',
            0x30,
            0x01,
            0x00,
            0x00,
            0x01,
            0x10,
            0x00,
            0x00,
            0x01,
        ];
        let output = lz11_decompress(&stream).unwrap();
        assert_eq!(output.len(), 0x117);
        assert!(
            output
                .chunks(2)
                .all(|pair| pair[0] == b'a' && pair.get(1).map_or(true, |b| *b == b'b'))
        );

        assert_eq!(
            lz11_decompress(&[0x11, 4, 0, 0, 0x80, 0x00, 0x00]),
            Err(SharedFontError::BadCompression)
        );
        assert_eq!(
            lz11_decompress(&[0x10, 0, 0, 0]),
            Err(SharedFontError::BadCompression)
        );
    }

    #[test]
    fn relocation_rebases_finf_tglp_and_both_chains() {
        let mut font = synthetic_bcfnt();
        relocate_bcfnt(&mut font, 0, 0x1800_0080).unwrap();
        assert_eq!(&font[..4], b"CFNU");
        assert_eq!(u32_at(&font, 0x14 + 0x10), 0x1800_0080 + 0x48);
        assert_eq!(u32_at(&font, 0x14 + 0x14), 0x1800_0080 + 0x68);
        assert_eq!(u32_at(&font, 0x14 + 0x18), 0x1800_0080 + 0xA8);
        assert_eq!(u32_at(&font, 0x40 + 0x1C), 0x1800_0080 + 0xE0);
        assert_eq!(u32_at(&font, 0x60 + 0x0C), 0x1800_0080 + 0x88);
        assert_eq!(u32_at(&font, 0x80 + 0x0C), 0, "chain end stays null");
        // Relocating again from the new base is consistent.
        relocate_bcfnt(&mut font, 0x1800_0080, 0x80).unwrap();
        assert_eq!(u32_at(&font, 0x60 + 0x0C), 0x80 + 0x88);
    }

    #[test]
    fn blocks_are_built_from_files_compressed_files_and_dumps() {
        let font = synthetic_bcfnt();
        let block = build_shared_font_block(&font, 1).unwrap();
        assert_eq!(block.len(), SHARED_FONT_SIZE);
        assert_eq!(&block[..12], &[2, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!(&block[0x80..0x84], b"CFNU");
        assert_eq!(
            u32_at(&block, 0x80 + 0x14 + 0x10),
            SHARED_FONT_ADDRESS + 0x80 + 0x48
        );

        assert_eq!(
            build_shared_font_block(&lz11_literals(&font), 1).unwrap(),
            block
        );
        // A dump is taken verbatim.
        assert_eq!(
            build_shared_font_block(&block[..0x200], 1).unwrap()[..0x200],
            block[..0x200]
        );
        assert_eq!(
            build_shared_font_block(b"not a font at all", 1),
            Err(SharedFontError::UnknownFormat)
        );
    }
}
