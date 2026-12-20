//! End-to-end regressions for immediate-mode PICA200 draws through the fragment backend.

use aceris_core::gpu::{
    ClipDepthRange, FCRAM_BASE, GpuPhysicalMemory, IMMEDIATE_ATTRIBUTE_INDEX, Pica200,
    PicaFragmentRenderSession, PicaRenderSettings, PicaRenderTargetConfig,
    REG_ATTRIBBUFFER0_OFFSET, REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW,
    REG_ATTRIBBUFFERS_LOC, REG_COLOR_OPERATION, REG_COLORBUFFER_FORMAT, REG_COLORBUFFER_LOC,
    REG_COLORBUFFER_WRITE, REG_DEPTH_COLOR_MASK, REG_DEPTHMAP_ENABLE, REG_DEPTHMAP_OFFSET,
    REG_DEPTHMAP_SCALE, REG_FIXEDATTRIB_DATA0, REG_FIXEDATTRIB_INDEX, REG_FRAMEBUFFER_BLOCK32,
    REG_FRAMEBUFFER_DIM, REG_LOGIC_OP, REG_MAX_INPUT_ATTRIB_INDEX, REG_SH_OUTMAP_O0,
    REG_SH_OUTMAP_TOTAL, REG_TEXUNIT_CONFIG, REG_VSH_ATTRIBUTES_PERMUTATION_HIGH,
    REG_VSH_ATTRIBUTES_PERMUTATION_LOW, REG_VSH_CODETRANSFER_DATA0, REG_VSH_CODETRANSFER_INDEX,
    REG_VSH_ENTRYPOINT, REG_VSH_FLOATUNIFORM_DATA0, REG_VSH_FLOATUNIFORM_INDEX,
    REG_VSH_INPUTBUFFER_CONFIG, REG_VSH_OPDESCS_DATA0, REG_VSH_OPDESCS_INDEX, REG_VSH_OUTMAP_MASK,
    TEXENV_STAGE_SOURCE_REGISTERS,
};

const VERTEX_BASE: u32 = FCRAM_BASE + 0x1000;
const COLOR_TARGET: u32 = FCRAM_BASE + 0x4000;
const TARGET_WIDTH: u32 = 8;
const TARGET_HEIGHT: u32 = 8;

fn identity_descriptor(destination_mask: u32) -> u32 {
    destination_mask | (0x1B << 5) | (0x1B << 14) | (0x1B << 23)
}

fn dphi(uniform: u32, descriptor: u32) -> u32 {
    (0x18 << 26) | ((0x20 + uniform) << 7) | descriptor
}

/// Programs a guest vertex shader that transforms byte XY positions into clip space.
fn configure_vertex_stage(gpu: &mut Pica200) {
    for (register, value) in [
        (REG_ATTRIBBUFFERS_LOC, VERTEX_BASE >> 3),
        (REG_ATTRIBBUFFERS_FORMAT_LOW, 1),
        (REG_ATTRIBBUFFERS_FORMAT_HIGH, 0),
        (REG_ATTRIBBUFFER0_OFFSET, 0),
        (REG_ATTRIBBUFFER0_OFFSET + 1, 0),
        (REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28)),
        (REG_VSH_INPUTBUFFER_CONFIG, 0),
        (REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0),
        (REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0),
        (REG_VSH_ENTRYPOINT, 0),
    ] {
        gpu.write_register(register, value).unwrap();
    }

    gpu.write_register(REG_VSH_OPDESCS_INDEX, 0).unwrap();
    for lane in 0..4 {
        gpu.write_register(REG_VSH_OPDESCS_DATA0, identity_descriptor(1 << (3 - lane)))
            .unwrap();
    }

    gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
    for uniform in 0..4 {
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, dphi(uniform, uniform))
            .unwrap();
    }
    gpu.write_register(REG_VSH_CODETRANSFER_DATA0, 0x22 << 26)
        .unwrap();

    // The four DPHI instructions multiply v0 by a guest-uploaded matrix.
    gpu.write_register(REG_VSH_FLOATUNIFORM_INDEX, 0x8000_0000)
        .unwrap();
    for vector in [
        [0.25f32, 0.0, 0.0, -1.0],
        [0.0, 0.25, 0.0, -1.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ] {
        for component in vector.into_iter().rev() {
            gpu.write_register(REG_VSH_FLOATUNIFORM_DATA0, component.to_bits())
                .unwrap();
        }
    }

    for index in 0..7u16 {
        gpu.write_register(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F)
            .unwrap();
    }
    gpu.write_register(REG_SH_OUTMAP_O0, 0x0302_0100).unwrap();
    gpu.write_register(REG_SH_OUTMAP_TOTAL, 1).unwrap();
    gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();
}

fn configure_fragment_stage(gpu: &mut Pica200) {
    for (stage, &base) in TEXENV_STAGE_SOURCE_REGISTERS.iter().enumerate() {
        let source = if stage == 0 { 0 } else { 15 };
        gpu.write_register(base, source | (source << 16)).unwrap();
        gpu.write_register(base + 1, 0).unwrap();
        gpu.write_register(base + 2, 0).unwrap();
        gpu.write_register(base + 3, 0).unwrap();
        gpu.write_register(base + 4, 0).unwrap();
    }

    for (register, value) in [
        (REG_TEXUNIT_CONFIG, 0),
        (REG_COLOR_OPERATION, 0),
        (REG_LOGIC_OP, 3),
        (REG_COLORBUFFER_LOC, COLOR_TARGET >> 3),
        (REG_COLORBUFFER_FORMAT, 2),
        (REG_COLORBUFFER_WRITE, 0xF),
        (REG_DEPTH_COLOR_MASK, 0xF00),
        (REG_FRAMEBUFFER_BLOCK32, 0),
        (
            REG_FRAMEBUFFER_DIM,
            ((TARGET_HEIGHT - 1) << 12) | TARGET_WIDTH | (1 << 24),
        ),
        (REG_DEPTHMAP_SCALE, 0x003E_0000),
        (REG_DEPTHMAP_OFFSET, 0x003E_0000),
        (REG_DEPTHMAP_ENABLE, 1),
    ] {
        gpu.write_register(register, value).unwrap();
    }

    // A 4-pixel half-size viewport maps the 8x8 surface.
    gpu.write_register(0x041, 0x0041_0000).unwrap();
    gpu.write_register(0x043, 0x0041_0000).unwrap();
    gpu.write_register(0x068, 0).unwrap();
}

/// Appends one PICA command (parameters, header, padding to 8 bytes).
fn command(words: &mut Vec<u32>, register: u32, parameters: &[u32]) {
    let extra = parameters.len() as u32 - 1;
    words.push(parameters[0]);
    words.push(register | (0xF << 16) | (extra << 20));
    words.extend_from_slice(&parameters[1..]);
    if !(2 + extra).is_multiple_of(2) {
        words.push(0);
    }
}

/// The three FIFO words of one float24 XYZW attribute.
fn packed_attribute(x: u32, y: u32, z: u32, w: u32) -> [u32; 3] {
    let data2 = x | ((y & 0xFF) << 24);
    let data1 = ((y >> 8) & 0xFFFF) | ((z & 0xFFFF) << 16);
    let data0 = ((z >> 16) & 0xFF) | (w << 8);
    [data0, data1, data2]
}

const F24_ZERO: u32 = 0;
const F24_ONE: u32 = 0x003F_0000;
const F24_EIGHT: u32 = 0x0042_0000;

/// Streams the upper-right triangle (8,8), (0,8), (8,0) as immediate vertices.
fn immediate_triangle_list(trailing_writes: &[(u32, u32)], vertex_count: usize) -> Vec<u32> {
    let corners = [
        (F24_EIGHT, F24_EIGHT),
        (F24_ZERO, F24_EIGHT),
        (F24_EIGHT, F24_ZERO),
    ];
    let mut stream = Vec::new();
    for &(x, y) in corners.iter().take(vertex_count) {
        stream.extend(packed_attribute(x, y, F24_ZERO, F24_ONE));
    }

    let mut words = Vec::new();
    command(&mut words, u32::from(REG_MAX_INPUT_ATTRIB_INDEX), &[0]);
    command(
        &mut words,
        u32::from(REG_FIXEDATTRIB_INDEX),
        &[u32::from(IMMEDIATE_ATTRIBUTE_INDEX)],
    );
    command(&mut words, u32::from(REG_FIXEDATTRIB_DATA0), &stream);
    for &(register, value) in trailing_writes {
        command(&mut words, register, &[value]);
    }
    words
}

struct Rendered {
    triangles_submitted: u64,
    pixels: Vec<u8>,
}

fn render(words: &[u32]) -> Rendered {
    let mut gpu = Pica200::new();
    configure_vertex_stage(&mut gpu);
    configure_fragment_stage(&mut gpu);
    let mut memory = GpuPhysicalMemory::new();
    let mut session = PicaFragmentRenderSession::new(PicaRenderSettings {
        clip_depth_range: ClipDepthRange::NegativeOneToOne,
        default_color: [200, 100, 50, 255],
    });
    let (_, render_report) = session
        .execute_command_list(&mut gpu, words, &mut memory, |_, _| Some(VERTEX_BASE))
        .unwrap();
    session.flush(&mut memory).unwrap();
    let target = PicaRenderTargetConfig::from_registers(
        COLOR_TARGET >> 3,
        2,
        0,
        ((TARGET_HEIGHT - 1) << 12) | TARGET_WIDTH | (1 << 24),
    )
    .unwrap();
    Rendered {
        triangles_submitted: render_report.triangles_submitted,
        pixels: target.read_rgba8(&memory).unwrap(),
    }
}

fn pixel_at(rendered: &Rendered, x: usize, y: usize) -> [u8; 4] {
    let offset = (y * TARGET_WIDTH as usize + x) * 4;
    rendered.pixels[offset..offset + 4].try_into().unwrap()
}

#[test]
fn immediate_vertices_run_the_guest_vertex_shader_and_fragment_pipeline() {
    let rendered = render(&immediate_triangle_list(&[], 3));

    assert_eq!(rendered.triangles_submitted, 1);
    assert_eq!(pixel_at(&rendered, 6, 1), [200, 100, 50, 255]);
    assert_eq!(pixel_at(&rendered, 1, 6), [0, 0, 0, 0]);
}

#[test]
fn immediate_batch_is_drawn_before_a_later_state_write_takes_effect() {
    // Disabling color writes right after the stream must not suppress the batch:
    // it is drawn when the first non-attribute register write arrives.
    let rendered = render(&immediate_triangle_list(
        &[(u32::from(REG_COLORBUFFER_WRITE), 0)],
        3,
    ));

    assert_eq!(rendered.triangles_submitted, 1);
    assert_eq!(pixel_at(&rendered, 6, 1), [200, 100, 50, 255]);
}

#[test]
fn immediate_batch_with_fewer_than_three_vertices_draws_nothing() {
    let rendered = render(&immediate_triangle_list(&[], 2));

    assert_eq!(rendered.triangles_submitted, 0);
    assert_eq!(pixel_at(&rendered, 6, 1), [0, 0, 0, 0]);
}
