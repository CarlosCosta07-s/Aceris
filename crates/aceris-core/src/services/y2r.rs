//! HLE `y2r:u`: the hardware YUV -> RGB converter.
//!
//! Games feed decoded video frames (Mobiclip and similar) through this unit.
//! The command IDs, parameter layouts, standard coefficient table and the
//! fixed-point conversion formula come from the public 3dbrew "Y2R Services"
//! and "Y2R Registers" pages; the implementation is Aceris' own and has not
//! been compared against hardware output bit for bit.
//!
//! A conversion happens synchronously on `StartConversion`: the configured
//! input transfers are gathered from guest memory, converted and scattered to
//! the receiving transfer, and the transfer-end event is signalled.

/// Input layouts (`SetInputFormat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputFormat {
    /// Separate Y, U and V planes; chroma at half width.
    #[default]
    Yuv422Individual8,
    /// Separate planes; chroma at half width and half height.
    Yuv420Individual8,
    /// As `Yuv422Individual8` with 16-bit samples (high byte used).
    Yuv422Individual16,
    /// As `Yuv420Individual8` with 16-bit samples (high byte used).
    Yuv420Individual16,
    /// Interleaved Y0 U Y1 V.
    Yuv422Batch,
}

impl InputFormat {
    pub fn from_raw(raw: u8) -> Option<Self> {
        Some(match raw {
            0 => Self::Yuv422Individual8,
            1 => Self::Yuv420Individual8,
            2 => Self::Yuv422Individual16,
            3 => Self::Yuv420Individual16,
            4 => Self::Yuv422Batch,
            _ => return None,
        })
    }

    pub fn raw(self) -> u8 {
        self as u8
    }

    fn sample_bytes(self) -> usize {
        match self {
            Self::Yuv422Individual16 | Self::Yuv420Individual16 => 2,
            _ => 1,
        }
    }

    fn chroma_half_height(self) -> bool {
        matches!(self, Self::Yuv420Individual8 | Self::Yuv420Individual16)
    }
}

/// Output pixel formats (`SetOutputFormat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// 32 bits per pixel, bytes A, B, G, R (the GPU's RGBA8 texture layout).
    #[default]
    Rgba8,
    /// 24 bits per pixel, bytes B, G, R.
    Rgb8,
    /// 16-bit RGB5A1.
    Rgb5A1,
    /// 16-bit RGB565.
    Rgb565,
}

impl OutputFormat {
    pub fn from_raw(raw: u8) -> Option<Self> {
        Some(match raw {
            0 => Self::Rgba8,
            1 => Self::Rgb8,
            2 => Self::Rgb5A1,
            3 => Self::Rgb565,
            _ => return None,
        })
    }

    pub fn raw(self) -> u8 {
        self as u8
    }

    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8 => 4,
            Self::Rgb8 => 3,
            Self::Rgb5A1 | Self::Rgb565 => 2,
        }
    }
}

/// Eight conversion coefficients: Y gain, R from V, G from V, G from U,
/// B from U, then the R, G and B offsets.
pub type Coefficients = [i16; 8];

/// 3dbrew's standard coefficient table: BT.601, BT.709, and both with
/// studio-range (16-235) scaling.
pub const STANDARD_COEFFICIENTS: [Coefficients; 4] = [
    [0x100, 0x166, 0xB6, 0x58, 0x1C5, -0x166F, 0x10EE, -0x1C5B],
    [0x100, 0x193, 0x77, 0x2F, 0x1DB, -0x1933, 0xA7C, -0x1D51],
    [0x12A, 0x198, 0xD0, 0x64, 0x204, -0x1BDE, 0x10F2, -0x229B],
    [0x12A, 0x1CA, 0x88, 0x36, 0x21C, -0x1F04, 0x99C, -0x2421],
];

/// One DMA-style transfer: `size` bytes starting at `address`, read or
/// written in runs of `unit` bytes separated by `gap` skipped bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transfer {
    pub address: u32,
    pub size: u32,
    pub unit: u32,
    pub gap: u32,
}

impl Transfer {
    /// Guest address of every byte of the transfer, in order.
    fn addresses(self) -> impl Iterator<Item = u32> {
        let unit = if self.unit == 0 {
            self.size.max(1)
        } else {
            self.unit
        };
        (0..self.size).map(move |index| {
            let run = index / unit;
            self.address
                .wrapping_add(index)
                .wrapping_add(run.wrapping_mul(self.gap))
        })
    }
}

/// Converter state configured through `y2r:u`.
#[derive(Clone, Debug)]
pub struct Y2r {
    pub input_format: InputFormat,
    pub output_format: OutputFormat,
    pub rotation: u8,
    /// 0 = linear lines, 1 = 8x8 tiles (GPU texture order).
    pub block_alignment: u8,
    pub input_line_width: u16,
    pub input_lines: u16,
    pub coefficients: Coefficients,
    pub standard_coefficient: u8,
    pub alpha: u16,
    pub spacial_dithering: u8,
    pub temporal_dithering: u8,
    pub transfer_end_interrupt: u8,
    pub dithering_weights: [u32; 8],
    pub send_y: Transfer,
    pub send_u: Transfer,
    pub send_v: Transfer,
    pub send_yuyv: Transfer,
    pub receive: Transfer,
    /// Event signalled when a conversion completes (created on first request).
    pub transfer_end_event: Option<u32>,
    /// Conversions performed (diagnostics).
    pub conversions: u64,
}

impl Default for Y2r {
    fn default() -> Self {
        Self {
            input_format: InputFormat::default(),
            output_format: OutputFormat::default(),
            rotation: 0,
            block_alignment: 0,
            input_line_width: 0,
            input_lines: 0,
            coefficients: STANDARD_COEFFICIENTS[0],
            standard_coefficient: 0,
            alpha: 0xFF,
            spacial_dithering: 0,
            temporal_dithering: 0,
            transfer_end_interrupt: 0,
            dithering_weights: [0; 8],
            send_y: Transfer::default(),
            send_u: Transfer::default(),
            send_v: Transfer::default(),
            send_yuyv: Transfer::default(),
            receive: Transfer::default(),
            transfer_end_event: None,
            conversions: 0,
        }
    }
}

/// Why a conversion could not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// Width or line count is zero, or the width is not a multiple of 8.
    InvalidDimensions,
    /// Guest memory could not be read or written.
    Memory,
}

/// Converts one YUV sample triple to RGB with the 3dbrew fixed-point formula.
pub fn yuv_to_rgb(coefficients: &Coefficients, y: u8, u: u8, v: u8) -> [u8; 3] {
    let [a, r_v, g_v, g_u, b_u, r_offset, g_offset, b_offset] = coefficients.map(i32::from);
    let (y, u, v) = (i32::from(y), i32::from(u), i32::from(v));
    let base = a * y;
    let channel = |sum: i32, offset: i32| {
        // The hardware keeps 3 fractional bits, adds the offset plus a
        // rounding term, then drops 5 more bits.
        (((sum >> 3) + offset + 0x18) >> 5).clamp(0, 255) as u8
    };
    [
        channel(base + r_v * v, r_offset),
        channel(base - g_v * v - g_u * u, g_offset),
        channel(base + b_u * u, b_offset),
    ]
}

impl Y2r {
    /// Selects one of [`STANDARD_COEFFICIENTS`].
    pub fn set_standard_coefficient(&mut self, index: u8) -> bool {
        match STANDARD_COEFFICIENTS.get(usize::from(index)) {
            Some(coefficients) => {
                self.standard_coefficient = index;
                self.coefficients = *coefficients;
                true
            }
            None => false,
        }
    }

    /// Parses the 12-byte `SetPackageParameter` block.
    pub fn set_package(&mut self, bytes: &[u8; 12]) {
        if let Some(format) = InputFormat::from_raw(bytes[0]) {
            self.input_format = format;
        }
        if let Some(format) = OutputFormat::from_raw(bytes[1]) {
            self.output_format = format;
        }
        self.rotation = bytes[2];
        self.block_alignment = bytes[3];
        self.input_line_width = u16::from_le_bytes([bytes[4], bytes[5]]);
        self.input_lines = u16::from_le_bytes([bytes[6], bytes[7]]);
        self.set_standard_coefficient(bytes[8]);
        self.alpha = u16::from_le_bytes([bytes[10], bytes[11]]);
    }

    /// The 12-byte package block (`GetPackageParameter`).
    pub fn package(&self) -> [u8; 12] {
        let mut bytes = [0u8; 12];
        bytes[0] = self.input_format.raw();
        bytes[1] = self.output_format.raw();
        bytes[2] = self.rotation;
        bytes[3] = self.block_alignment;
        bytes[4..6].copy_from_slice(&self.input_line_width.to_le_bytes());
        bytes[6..8].copy_from_slice(&self.input_lines.to_le_bytes());
        bytes[8] = self.standard_coefficient;
        bytes[10..12].copy_from_slice(&self.alpha.to_le_bytes());
        bytes
    }

    /// Runs one conversion, reading input bytes with `read` and storing the
    /// output with `write` (both take a guest address).
    pub fn convert(
        &mut self,
        mut read: impl FnMut(u32) -> Option<u8>,
        mut write: impl FnMut(u32, u8) -> Option<()>,
    ) -> Result<(), ConversionError> {
        let width = usize::from(self.input_line_width);
        let lines = usize::from(self.input_lines);
        if width == 0 || lines == 0 || width % 8 != 0 {
            return Err(ConversionError::InvalidDimensions);
        }
        let mut gather = |transfer: Transfer| -> Result<Vec<u8>, ConversionError> {
            transfer
                .addresses()
                .map(|address| read(address).ok_or(ConversionError::Memory))
                .collect()
        };

        // Expand every input layout to full-resolution Y, U and V planes.
        let pixels = width * lines;
        let (y_plane, u_plane, v_plane) = if self.input_format == InputFormat::Yuv422Batch {
            let packed = gather(self.send_yuyv)?;
            let mut y = vec![0u8; pixels];
            let mut u = vec![128u8; pixels];
            let mut v = vec![128u8; pixels];
            for pair in 0..pixels / 2 {
                let base = pair * 4;
                if base + 3 >= packed.len() {
                    break;
                }
                y[pair * 2] = packed[base];
                y[pair * 2 + 1] = packed[base + 2];
                u[pair * 2] = packed[base + 1];
                u[pair * 2 + 1] = packed[base + 1];
                v[pair * 2] = packed[base + 3];
                v[pair * 2 + 1] = packed[base + 3];
            }
            (y, u, v)
        } else {
            let step = self.input_format.sample_bytes();
            // 16-bit samples keep their value in the high byte.
            let sample = |data: &[u8], index: usize| -> u8 {
                data.get(index * step + step - 1).copied().unwrap_or(128)
            };
            let y_data = gather(self.send_y)?;
            let u_data = gather(self.send_u)?;
            let v_data = gather(self.send_v)?;
            let chroma_width = width / 2;
            let half_height = self.input_format.chroma_half_height();
            let mut y = vec![0u8; pixels];
            let mut u = vec![0u8; pixels];
            let mut v = vec![0u8; pixels];
            for row in 0..lines {
                let chroma_row = if half_height { row / 2 } else { row };
                for column in 0..width {
                    let index = row * width + column;
                    let chroma = chroma_row * chroma_width + column / 2;
                    y[index] = sample(&y_data, index);
                    u[index] = sample(&u_data, chroma);
                    v[index] = sample(&v_data, chroma);
                }
            }
            (y, u, v)
        };

        let bpp = self.output_format.bytes_per_pixel();
        let alpha = self.alpha as u8;
        let mut output = vec![0u8; pixels * bpp];
        for row in 0..lines {
            for column in 0..width {
                let index = row * width + column;
                let [r, g, b] = yuv_to_rgb(
                    &self.coefficients,
                    y_plane[index],
                    u_plane[index],
                    v_plane[index],
                );
                let destination = self.output_offset(row, column, width) * bpp;
                let pixel = &mut output[destination..destination + bpp];
                match self.output_format {
                    OutputFormat::Rgba8 => pixel.copy_from_slice(&[alpha, b, g, r]),
                    OutputFormat::Rgb8 => pixel.copy_from_slice(&[b, g, r]),
                    OutputFormat::Rgb5A1 => {
                        let value = (u16::from(r >> 3) << 11)
                            | (u16::from(g >> 3) << 6)
                            | (u16::from(b >> 3) << 1)
                            | u16::from(alpha >> 7);
                        pixel.copy_from_slice(&value.to_le_bytes());
                    }
                    OutputFormat::Rgb565 => {
                        let value = (u16::from(r >> 3) << 11)
                            | (u16::from(g >> 2) << 5)
                            | u16::from(b >> 3);
                        pixel.copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
        }

        for (address, byte) in self.receive.addresses().zip(output) {
            write(address, byte).ok_or(ConversionError::Memory)?;
        }
        self.conversions += 1;
        Ok(())
    }

    /// Pixel index in the output for (row, column), after rotation and
    /// block alignment.
    fn output_offset(&self, row: usize, column: usize, width: usize) -> usize {
        let lines = usize::from(self.input_lines);
        // Rotation maps the source pixel to its place in the rotated image.
        let (row, column, out_width) = match self.rotation & 3 {
            1 => (column, lines - 1 - row, lines), // 90° clockwise
            2 => (lines - 1 - row, width - 1 - column, width), // 180°
            3 => (width - 1 - column, row, lines), // 90° counter-clockwise
            _ => (row, column, width),
        };
        if self.block_alignment == 0 {
            return row * out_width + column;
        }
        // 8x8 tiles laid out left to right per 8-line strip; inside a tile
        // pixels follow the GPU's Morton (Z) order.
        let strip = row / 8;
        let tile = column / 8;
        let (x, y) = (column % 8, row % 8);
        let morton = (x & 1)
            | ((y & 1) << 1)
            | ((x & 2) << 1)
            | ((y & 2) << 2)
            | ((x & 4) << 2)
            | ((y & 4) << 3);
        strip * out_width * 8 + tile * 64 + morton
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn reference(y: u8, u: u8, v: u8) -> [f64; 3] {
        // BT.601 full range, floating point.
        let (y, u, v) = (f64::from(y), f64::from(u) - 128.0, f64::from(v) - 128.0);
        [
            y + 1.402 * v,
            y - 0.344_136 * u - 0.714_136 * v,
            y + 1.772 * u,
        ]
    }

    #[test]
    fn bt601_matches_a_floating_point_reference_within_two_steps() {
        for &(y, u, v) in &[
            (0u8, 128u8, 128u8),
            (255, 128, 128),
            (128, 128, 128),
            (81, 90, 240),
            (145, 54, 34),
            (41, 240, 110),
            (200, 100, 150),
        ] {
            let got = yuv_to_rgb(&STANDARD_COEFFICIENTS[0], y, u, v);
            let expected = reference(y, u, v);
            for channel in 0..3 {
                let want = expected[channel].clamp(0.0, 255.0);
                assert!(
                    (f64::from(got[channel]) - want).abs() <= 2.0,
                    "yuv ({y},{u},{v}) channel {channel}: got {}, want {want:.1}",
                    got[channel]
                );
            }
        }
    }

    fn memory_with(chunks: &[(u32, Vec<u8>)]) -> HashMap<u32, u8> {
        let mut memory = HashMap::new();
        for (base, bytes) in chunks {
            for (offset, byte) in bytes.iter().enumerate() {
                memory.insert(base + offset as u32, *byte);
            }
        }
        memory
    }

    fn run(y2r: &mut Y2r, memory: &mut HashMap<u32, u8>) {
        let input = memory.clone();
        y2r.convert(
            |address| input.get(&address).copied(),
            |address, byte| {
                memory.insert(address, byte);
                Some(())
            },
        )
        .unwrap();
    }

    #[test]
    fn planar_420_converts_to_linear_rgba_with_transfer_gaps() {
        let mut y2r = Y2r {
            input_format: InputFormat::Yuv420Individual8,
            output_format: OutputFormat::Rgba8,
            input_line_width: 8,
            input_lines: 2,
            alpha: 0x80,
            ..Y2r::default()
        };
        // Row 0 white, row 1 black; neutral chroma.
        let mut y = vec![255u8; 8];
        y.extend([0u8; 8]);
        y2r.send_y = Transfer {
            address: 0x1000,
            size: 16,
            unit: 16,
            gap: 0,
        };
        y2r.send_u = Transfer {
            address: 0x2000,
            size: 4,
            unit: 4,
            gap: 0,
        };
        y2r.send_v = Transfer {
            address: 0x3000,
            size: 4,
            unit: 4,
            gap: 0,
        };
        // Output rows of 32 bytes written with a 32-byte gap between them.
        y2r.receive = Transfer {
            address: 0x8000,
            size: 64,
            unit: 32,
            gap: 32,
        };
        let mut memory =
            memory_with(&[(0x1000, y), (0x2000, vec![128; 4]), (0x3000, vec![128; 4])]);
        run(&mut y2r, &mut memory);
        assert_eq!(
            [0, 1, 2, 3].map(|i| memory[&(0x8000 + i)]),
            [0x80, 255, 255, 255]
        );
        // The gap is skipped: row 1 starts 64 bytes in.
        assert!(!memory.contains_key(&0x8020));
        // Black comes out within one step of zero (the hardware rounding term).
        assert!([1, 2, 3].iter().all(|i| memory[&(0x8040 + i)] <= 1));
        assert_eq!(y2r.conversions, 1);
    }

    #[test]
    fn batch_yuyv_converts_to_rgb565_in_8x8_tiles() {
        let mut y2r = Y2r {
            input_format: InputFormat::Yuv422Batch,
            output_format: OutputFormat::Rgb565,
            block_alignment: 1,
            input_line_width: 16,
            input_lines: 8,
            ..Y2r::default()
        };
        // Left tile black, right tile white.
        let mut packed = Vec::new();
        for _row in 0..8 {
            for pair in 0..8 {
                let luma = if pair < 4 { 0 } else { 255 };
                packed.extend([luma, 128, luma, 128]);
            }
        }
        y2r.send_yuyv = Transfer {
            address: 0x1000,
            size: packed.len() as u32,
            unit: 0,
            gap: 0,
        };
        y2r.receive = Transfer {
            address: 0x8000,
            size: 16 * 8 * 2,
            unit: 0,
            gap: 0,
        };
        let mut memory = memory_with(&[(0x1000, packed)]);
        run(&mut y2r, &mut memory);
        let pixel = |index: u32| {
            u16::from_le_bytes([
                memory[&(0x8000 + index * 2)],
                memory[&(0x8000 + index * 2 + 1)],
            ])
        };
        // Pixels 0..63 form the first (black) tile, 64..127 the white one.
        assert!((0..64).all(|i| pixel(i) == 0));
        assert!((64..128).all(|i| pixel(i) == 0xFFFF));
    }

    #[test]
    fn invalid_widths_are_rejected_and_package_round_trips() {
        let mut y2r = Y2r {
            input_line_width: 6,
            input_lines: 2,
            ..Y2r::default()
        };
        assert_eq!(
            y2r.convert(|_| Some(0), |_, _| Some(())),
            Err(ConversionError::InvalidDimensions)
        );
        let package = [1, 3, 2, 1, 0x40, 0x01, 0xF0, 0x00, 2, 0, 0x7F, 0x00];
        y2r.set_package(&package);
        assert_eq!(y2r.input_format, InputFormat::Yuv420Individual8);
        assert_eq!(y2r.output_format, OutputFormat::Rgb565);
        assert_eq!(y2r.input_line_width, 320);
        assert_eq!(y2r.coefficients, STANDARD_COEFFICIENTS[2]);
        assert_eq!(y2r.package(), package);
    }

    #[test]
    fn rotation_180_reverses_pixel_order() {
        let mut y2r = Y2r {
            input_format: InputFormat::Yuv422Batch,
            output_format: OutputFormat::Rgb8,
            rotation: 2,
            input_line_width: 8,
            input_lines: 1,
            ..Y2r::default()
        };
        let mut packed = Vec::new();
        for pair in 0..4u8 {
            packed.extend([pair * 60, 128, pair * 60 + 30, 128]);
        }
        y2r.send_yuyv = Transfer {
            address: 0,
            size: 16,
            unit: 0,
            gap: 0,
        };
        y2r.receive = Transfer {
            address: 0x100,
            size: 24,
            unit: 0,
            gap: 0,
        };
        let mut memory = memory_with(&[(0, packed)]);
        run(&mut y2r, &mut memory);
        // The last input pixel (brightest) lands first.
        assert!(memory[&0x100] > memory[&(0x100 + 21)]);
    }
}
