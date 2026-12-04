//! HLE `cam:u` for a console without physical cameras.
//!
//! Command IDs, parameter layouts and the transfer-size formulas come from the
//! public 3dbrew "Camera Services" page and observed emulator behaviour; the
//! implementation is Aceris' own. Configuration is recorded but no image
//! sensor exists: a capture delivers a solid black frame in the configured
//! output format and signals the port's receive-complete event.

const INVALID_ENUM_VALUE: u32 = 0xE0E0_53ED;
const OUT_OF_RANGE: u32 = 0xE0E0_53FD;

#[derive(Clone, Copy, Debug, Default)]
struct Port {
    busy: bool,
    pending_receive: bool,
    trimming: bool,
    trim: [u16; 4],
    transfer_bytes: u32,
    dest: u32,
    dest_size: u32,
}

/// What the caller must do on behalf of a command.
#[derive(Debug, PartialEq, Eq)]
pub enum CamReply {
    /// A plain reply message.
    Words(Vec<u32>),
    /// Reply with an event handle for the named key (copy-handle translation).
    Event(&'static str),
    /// Reply with the receive event of `port` after delivering a black frame
    /// of `size` bytes to `dest`.
    Receive { port: usize, dest: u32, size: u32 },
}

#[derive(Debug, Default)]
pub struct Cam {
    ports: [Port; 2],
    /// Output format per camera context; 0 = YUV422, 1 = RGB565.
    pub output_format: u8,
    initialized: bool,
}

/// Port selection bits: 1 = port 1, 2 = port 2, 3 = both.
fn ports_of(select: u32) -> Option<Vec<usize>> {
    match select & 0xFF {
        1 => Some(vec![0]),
        2 => Some(vec![1]),
        3 => Some(vec![0, 1]),
        _ => None,
    }
}

fn single(select: u32) -> Option<usize> {
    match select & 0xFF {
        1 => Some(0),
        2 => Some(1),
        _ => None,
    }
}

/// Largest transfer unit that evenly divides the frame, per the documented algorithm.
fn max_bytes(width: u32, height: u32) -> Option<u32> {
    if (width * height * 2) % 256 != 0 {
        return None;
    }
    let mut bytes = 2560;
    while (width * height * 2) % bytes != 0 {
        bytes -= 256;
    }
    Some(bytes)
}

fn max_lines(width: u32, height: u32) -> Option<u32> {
    if width == 0 || height == 0 || (width * height * 2) % 256 != 0 {
        return None;
    }
    let mut lines = (2560 / width).min(height);
    while lines != 0 && (height % lines != 0 || (lines * width * 2) % 256 != 0) {
        lines -= 1;
    }
    (lines != 0).then_some(lines)
}

pub const RECEIVE_EVENTS: [&str; 2] = ["cam:receive1", "cam:receive2"];

impl Cam {
    /// Fills `buffer` with a black frame in the configured output format.
    pub fn black_frame(&self, size: u32) -> Vec<u8> {
        let mut frame = vec![0u8; size as usize];
        if self.output_format == 0 {
            // YUYV: Y = 16 and neutral chroma.
            for chunk in frame.chunks_mut(4) {
                for (i, byte) in chunk.iter_mut().enumerate() {
                    *byte = if i % 2 == 0 {
                        if i == 0 { 16 } else { 16 }
                    } else {
                        128
                    };
                }
            }
        }
        frame
    }

    /// Marks a receive as finished for `port`.
    pub fn finish_receive(&mut self, port: usize) {
        self.ports[port].pending_receive = false;
    }

    pub fn handle(&mut self, command: u32, p: &[u32]) -> Option<CamReply> {
        let word = |i: usize| p.get(i).copied().unwrap_or(0);
        let ok = || CamReply::Words(vec![(command << 16) | 0x40, 0]);
        let bad = |code| CamReply::Words(vec![(command << 16) | 0x40, code]);
        let value = |v: u32| CamReply::Words(vec![(command << 16) | 0x80, 0, v]);
        Some(match command {
            // StartCapture / StopCapture.
            0x01 | 0x02 => match ports_of(word(0)) {
                Some(ports) => {
                    for port in ports {
                        let state = &mut self.ports[port];
                        state.busy = command == 0x01;
                        if command == 0x02 {
                            state.pending_receive = false;
                        }
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            // IsBusy: all selected ports must be busy.
            0x03 => match ports_of(word(0)) {
                Some(ports) => value(u32::from(ports.iter().all(|&i| self.ports[i].busy))),
                None => CamReply::Words(vec![0x0003_0080, INVALID_ENUM_VALUE, 0]),
            },
            0x04 => ok(),
            // GetVsyncInterruptEvent / GetBufferErrorInterruptEvent.
            0x05 | 0x06 => match single(word(0)) {
                Some(0) => CamReply::Event(if command == 5 {
                    "cam:vsync1"
                } else {
                    "cam:error1"
                }),
                Some(_) => CamReply::Event(if command == 5 {
                    "cam:vsync2"
                } else {
                    "cam:error2"
                }),
                None => CamReply::Words(vec![(command << 16) | 0x42, INVALID_ENUM_VALUE, 0, 0]),
            },
            // SetReceiving(dest, port, size, unit, process).
            0x07 => match single(word(1)) {
                Some(port) => {
                    self.ports[port].dest = word(0);
                    self.ports[port].dest_size = word(2);
                    self.ports[port].pending_receive = true;
                    CamReply::Receive {
                        port,
                        dest: word(0),
                        size: word(2),
                    }
                }
                None => CamReply::Words(vec![0x0007_0042, INVALID_ENUM_VALUE, 0, 0]),
            },
            // IsFinishedReceiving.
            0x08 => match single(word(0)) {
                Some(port) => value(u32::from(!self.ports[port].pending_receive)),
                None => CamReply::Words(vec![0x0008_0080, INVALID_ENUM_VALUE, 0]),
            },
            // SetTransferLines(port, lines, width, height).
            0x09 => match ports_of(word(0)) {
                Some(ports) => {
                    for port in ports {
                        self.ports[port].transfer_bytes =
                            (word(1) & 0xFFFF) * (word(2) & 0xFFFF) * 2;
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            // GetMaxLines(width, height).
            0x0A => match max_lines(word(0) & 0xFFFF, word(1) & 0xFFFF) {
                Some(lines) => value(lines),
                None => CamReply::Words(vec![0x000A_0080, OUT_OF_RANGE, 0]),
            },
            // SetTransferBytes(port, bytes, width, height).
            0x0B => match ports_of(word(0)) {
                Some(ports) => {
                    for port in ports {
                        self.ports[port].transfer_bytes = word(1) & 0xFFFF;
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            0x0C => match single(word(0)) {
                Some(port) => value(self.ports[port].transfer_bytes),
                None => CamReply::Words(vec![0x000C_0080, INVALID_ENUM_VALUE, 0]),
            },
            0x0D => match max_bytes(word(0) & 0xFFFF, word(1) & 0xFFFF) {
                Some(bytes) => value(bytes),
                None => CamReply::Words(vec![0x000D_0080, OUT_OF_RANGE, 0]),
            },
            // SetTrimming(port, enable).
            0x0E => match ports_of(word(0)) {
                Some(ports) => {
                    for port in ports {
                        self.ports[port].trimming = word(1) & 0xFF != 0;
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            0x0F => match single(word(0)) {
                Some(port) => value(u32::from(self.ports[port].trimming)),
                None => CamReply::Words(vec![0x000F_0080, INVALID_ENUM_VALUE, 0]),
            },
            // SetTrimmingParams(port, x0, y0, x1, y1).
            0x10 => match ports_of(word(0)) {
                Some(ports) => {
                    for port in ports {
                        for i in 0..4 {
                            self.ports[port].trim[i] = word(i + 1) as u16;
                        }
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            0x11 => match single(word(0)) {
                Some(port) => {
                    let t = self.ports[port].trim;
                    CamReply::Words(vec![
                        0x0011_0140,
                        0,
                        u32::from(t[0]),
                        u32::from(t[1]),
                        u32::from(t[2]),
                        u32::from(t[3]),
                    ])
                }
                None => CamReply::Words(vec![0x0011_0140, INVALID_ENUM_VALUE, 0, 0, 0, 0]),
            },
            // SetTrimmingParamsCenter(port, trim_w, trim_h, cam_w, cam_h).
            0x12 => match ports_of(word(0)) {
                Some(ports) => {
                    let (tw, th, cw, ch) = (
                        word(1) & 0xFFFF,
                        word(2) & 0xFFFF,
                        word(3) & 0xFFFF,
                        word(4) & 0xFFFF,
                    );
                    let x0 = (cw.saturating_sub(tw)) / 2;
                    let y0 = (ch.saturating_sub(th)) / 2;
                    for port in ports {
                        self.ports[port].trim =
                            [x0 as u16, y0 as u16, (x0 + tw) as u16, (y0 + th) as u16];
                    }
                    ok()
                }
                None => bad(INVALID_ENUM_VALUE),
            },
            // SetOutputFormat(camera, format, context).
            0x25 => {
                self.output_format = (word(1) & 0xFF) as u8;
                ok()
            }
            // Activate, SwitchContext, FlipImage, SetDetailSize, SetSize,
            // SetFrameRate, SetEffect, SynchronizeVsyncTiming, package
            // parameters, shutter sound: accepted and ignored.
            0x13 | 0x14 | 0x1D | 0x1E | 0x1F | 0x20 | 0x22 | 0x29 | 0x33..=0x35 | 0x38 => ok(),
            // Exposure/white-balance/sharpness/lens/noise toggles.
            0x15..=0x19 | 0x1B | 0x21 | 0x23 | 0x24 | 0x26..=0x28 => ok(),
            0x1A | 0x1C => value(1),
            // DriverInitialize / DriverFinalize.
            0x39 => {
                self.initialized = true;
                self.ports = [Port::default(); 2];
                ok()
            }
            0x3A => {
                self.initialized = false;
                ok()
            }
            // GetSuitableY2rStandardCoefficient.
            0x36 => value(0),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(reply: Option<CamReply>) -> Vec<u32> {
        match reply {
            Some(CamReply::Words(w)) => w,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn transfer_size_queries_follow_the_documented_algorithm() {
        let mut cam = Cam::default();
        // 640x480: 2560-byte units; 480 lines in blocks of 4.
        assert_eq!(words(cam.handle(0x0D, &[640, 480])), [0x000D_0080, 0, 2560]);
        assert_eq!(words(cam.handle(0x0A, &[640, 480])), [0x000A_0080, 0, 4]);
        // A frame that is not a multiple of 256 bytes is rejected.
        assert_eq!(words(cam.handle(0x0D, &[3, 3]))[1], OUT_OF_RANGE);
    }

    #[test]
    fn capture_state_and_port_validation() {
        let mut cam = Cam::default();
        assert_eq!(words(cam.handle(0x03, &[1])), [0x0003_0080, 0, 0]);
        assert_eq!(words(cam.handle(0x01, &[1])), [0x0001_0040, 0]);
        assert_eq!(words(cam.handle(0x03, &[1])), [0x0003_0080, 0, 1]);
        assert_eq!(
            words(cam.handle(0x03, &[3]))[2],
            0,
            "both ports must be busy"
        );
        assert_eq!(words(cam.handle(0x01, &[4]))[1], INVALID_ENUM_VALUE);
        assert_eq!(
            cam.handle(0x07, &[0x0800_0000, 1, 0x100, 0x100, 0]),
            Some(CamReply::Receive {
                port: 0,
                dest: 0x0800_0000,
                size: 0x100
            })
        );
        assert_eq!(words(cam.handle(0x08, &[1]))[2], 0);
        cam.finish_receive(0);
        assert_eq!(words(cam.handle(0x08, &[1]))[2], 1);
    }

    #[test]
    fn black_frames_depend_on_the_output_format() {
        let mut cam = Cam::default();
        assert_eq!(cam.black_frame(4), [16, 128, 16, 128]);
        cam.handle(0x25, &[1, 1, 1]);
        assert_eq!(cam.black_frame(4), [0, 0, 0, 0]);
    }
}
