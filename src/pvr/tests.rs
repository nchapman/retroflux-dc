use super::*;

fn setup() -> (Pvr, Vec<u8>) {
    (Pvr::default(), vec![0; 8 << 20])
}
fn send(p: &mut Pvr, v: &mut [u8], w: [u32; 8]) -> u32 {
    p.ta(0x10000000, &w.map(u32::to_le_bytes).concat(), v)
}
fn regs(p: &mut Pvr, v: &mut [u8], writes: &[(u32, u32)]) {
    for &(a, d) in writes {
        p.write(a, d, v);
    }
}

#[test]
fn reset_masks_and_command_ports() {
    let (mut p, mut v) = setup();
    assert_eq!(p.read(0x5f8000), 0x17fd11db);
    regs(
        &mut p,
        &mut v,
        &[
            (4, 0),
            (8, 1),
            (0x60, u32::MAX),
            (0x50, u32::MAX),
            (0x148, u32::MAX),
            (0xc8, u32::MAX),
            (0x150, 1),
            (0x164, 42),
            (0x128, 99),
            (0x144, 1 << 31),
        ],
    );
    for (a, d) in [
        (4, 17),
        (8, 7),
        (0x60, 0x1fffffc),
        (0x50, 0xfffffc),
        (0x148, 0xfffff8),
        (0xc8, 0x3ff33ff),
        (0x150, 0),
        (0x134, 42),
        (0x138, 99),
        (0x144, 0),
    ] {
        assert_eq!(p.read(a), d);
    }
}
#[test]
fn ntsc_field_rates_match_libretro_av_reports() {
    let (mut p, mut v) = setup();
    assert_eq!(p.field_rate().to_bits(), 59.82662841352046_f64.to_bits());
    regs(&mut p, &mut v, &[(0xd8, 0x20c0359), (0xd0, 0x150)]);
    assert_eq!(p.field_rate().to_bits(), 59.94529991382863_f64.to_bits());
}

#[test]
fn scanline_status_latches_only_at_scheduled_spg_callbacks() {
    let (mut p, mut v) = setup();
    let line = p.line_cycles();
    p.advance(line, &mut v);
    assert_eq!(p.read(0x10c), 1);
    p.advance(19 * line, &mut v);
    assert_eq!(p.read(0x10c), 1);
    assert_eq!(p.advance(line, &mut v), 16);
    assert_eq!(p.read(0x10c), 21);
    p.write(0xc8, 0x2000, &mut v);
    assert_eq!(p.advance(line, &mut v), 32);
    assert_eq!(p.read(0x10c), 22);
}

#[test]
fn hblank_reprogramming_replaces_the_pending_callback_deadline() {
    let (mut p, mut v) = setup();
    let period = p.line_cycles();
    p.advance(5 * period + 777, &mut v);
    assert_eq!(p.read(0x10c), 1);
    // An unchanged write must not disrupt the old timebase.
    p.write(0xc8, p.read(0xc8), &mut v);
    assert_eq!(p.cycles_to_field_end(), 258 * period - 777);
    // The new line-3 comparison starts at the write, from latched line 1.
    p.write(0xc8, 3, &mut v);
    assert_eq!(p.advance(2 * period - 1, &mut v), 0);
    assert_eq!(p.advance(1, &mut v), 32);
    assert_eq!(p.read(0x10c), 3);
}

#[test]
fn fractional_lines_and_field_polarity_survive_clone() {
    let (mut p, mut v) = setup();
    regs(
        &mut p,
        &mut v,
        &[
            (0xd8, 0x3001a),
            (0xcc, 0x20001),
            (0xdc, 0x30001),
            (0xc8, 0x2000),
            (0xd0, 16),
        ],
    );
    assert_eq!(p.advance(199, &mut v), 0);
    let mut q = p.clone();
    assert_eq!(q.advance(1, &mut v), 0x28);
    assert_eq!(q.read(0x10c), 0x2001);
    assert_eq!(q.advance(600, &mut v), 0x30);
    assert_eq!(q.read(0x10c), 0x400);
    assert_eq!(p.advance(601, &mut v), 0x38);
    assert_eq!(p.read(0x10c), 0x400);
}
#[test]
fn transfer_boundaries_and_list_latch() {
    let (mut p, mut v) = setup();
    assert_eq!(send(&mut p, &mut v, [0; 8]), 0);
    p.write(0x144, 1 << 31, &mut v);
    for (list, irq) in [7, 8, 9, 10, 21].into_iter().enumerate() {
        let mut header = [0; 8];
        header[0] = 0x80000018 | (list as u32) << 24;
        send(&mut p, &mut v, header);
        send(&mut p, &mut v, [0xe0000000, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(send(&mut p, &mut v, [0; 8]), 0);
        assert_eq!(send(&mut p, &mut v, [0; 8]), 1 << irq);
    }
}
#[test]
fn macroblock_assembly_and_counter() {
    let (mut p, mut v) = setup();
    p.write(0x14c, 1, &mut v);
    let mut block = [123; 384];
    block[0] = 8;
    block[64] = 9;
    block[192] = 5;
    assert_eq!(p.ta(0x10800000, &block[..64], &mut v), 0);
    assert_eq!(p.ta(0x10800000, &block[64..], &mut v), 0);
    assert_eq!(p.read(0x150), 1);
    assert_eq!(&v[..4], &[8, 123, 9, 123]);
    assert_eq!(v[17], 5);
    assert_eq!(p.ta(0x10800000, &block, &mut v), 64);
    assert_eq!(p.read(0x150), 2);
    assert_eq!(v[32], 8);
}
fn init(p: &mut Pvr, v: &mut [u8]) {
    regs(
        p,
        v,
        &[
            (0x13c, 1),
            (0x68, 63 << 16),
            (0x6c, 31 << 16),
            (0x48, 1),
            (0x4c, 16),
            (0x60, 0x10000),
            (0x44, 5),
            (0x50, 0x10000),
            (0x5c, 1 << 20 | 31 << 10 | 31),
            (0xe8, 0),
            (0x144, 1 << 31),
        ],
    );
}
const REPLACE: u32 = 1 << 29 | 2 << 22 | 1 << 20;
fn strip(p: &mut Pvr, v: &mut [u8], control: [u32; 4], color: u32, z: f32) {
    let mut header = [0; 8];
    header[..4].copy_from_slice(&control);
    send(p, v, header);
    for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.), (64., 32.)] {
        send(
            p,
            v,
            [
                if x + y == 96. { 0xf0000000 } else { 0xe0000000 },
                x.to_bits(),
                y.to_bits(),
                z.to_bits(),
                (x / 64.).to_bits(),
                (y / 32.).to_bits(),
                color,
                0,
            ],
        );
    }
    send(p, v, [0; 8]);
}
fn render(p: &mut Pvr, v: &mut [u8]) {
    p.write(0x14, 1, v);
    assert_eq!(p.advance(1500000, v) & 7, 7);
}
#[test]
fn depth_tile_clip_and_scanout_are_distinct_from_vram() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 4 << 29, REPLACE, 0],
        0xffff0000,
        2.,
    );
    strip(
        &mut p,
        &mut v,
        [0x80000000, 4 << 29, REPLACE, 0],
        0xff0000ff,
        1.,
    );
    send(&mut p, &mut v, [1 << 29, 0, 0, 0, 1, 0, 1, 0]);
    strip(
        &mut p,
        &mut v,
        [0x80020000, 4 << 29, REPLACE, 0],
        0xff00ff00,
        3.,
    );
    render(&mut p, &mut v);
    assert_eq!(&v[0x20000..0x20004], &[0, 248, 0, 248]);
    let frame = p.scanout(&v);
    assert_eq!((frame.width, frame.height), (64, 32));
    for row in frame.pixels.chunks(64) {
        assert_eq!(&row[..32], &[0xfff80000; 32]);
        assert_eq!(&row[32..], &[0xff00fc00; 32]);
    }
}
#[test]
fn rtt_becomes_stride_texture_and_punch_rejects_low_alpha() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    p.write(0x60, 0x1040000, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xff0000ff,
        1.,
    );
    render(&mut p, &mut v);
    assert_eq!(&v[0x40000..0x40004], &[31, 0, 31, 0]);
    init(&mut p, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000008, 7 << 29, REPLACE | 26, 0xc008000],
        0,
        1.,
    );
    strip(
        &mut p,
        &mut v,
        [0x84000000, 7 << 29, REPLACE, 0],
        0x80ff0000,
        2.,
    );
    render(&mut p, &mut v);
    assert_eq!(p.scanout(&v).pixels, vec![0xff0000f8; 2048]);
}

#[test]
fn flycast_trace() {
    use std::fmt::Write;
    let (mut p, mut v) = setup();
    let mut trace = format!(
        "reset {:08x} {:08x} {}\n",
        p.read(0),
        p.read(0xd8),
        p.line_cycles()
    );
    for a in [4, 8, 0x50, 0x60, 0xc8, 0x148, 0x150] {
        p.write(a, u32::MAX, &mut v);
        writeln!(trace, "{a:04x} {:08x}", p.read(a)).unwrap();
    }
    regs(
        &mut p,
        &mut v,
        &[
            (0xd8, 0x3001a),
            (0xcc, 0x20001),
            (0xdc, 0x30001),
            (0xc8, 0x2000),
            (0xd0, 16),
        ],
    );
    for cycles in [199, 1, 600, 200, 600] {
        let irq = p.advance(cycles, &mut v);
        writeln!(trace, "cycles {cycles} {:04x} {irq:02x}", p.read(0x10c)).unwrap();
    }
    regs(
        &mut p,
        &mut v,
        &[
            (0xd0, 0),
            (0x50, 0x400000),
            (0x60, 0x400000),
            (0xe8, 0),
            (0x4c, 2),
            (0x68, 3 << 16),
            (0x6c, 1 << 16),
        ],
    );
    let colors = [
        0xff466888, 0x00ff9933, 0x77248ace, 0xff9531cc, 0xff0000ff, 0x8800ff00, 0x22ff0000,
        0x11223344,
    ];
    let hash = |acc: u32, n: u32| acc.wrapping_mul(31).wrapping_add(n);
    for (mode, format) in [0, 1, 0, 0, 2, 3, 3].into_iter().enumerate() {
        let words = [2, 2, 3, 4][format];
        regs(
            &mut p,
            &mut v,
            &[
                (0x48, 0x80aa00 | mode as u32),
                (0x44, 0x51 | (format as u32) << 2),
                (0x5c, ((5 - words) << 20) | 1024 | (words - 1)),
            ],
        );
        let mut frame = Surface::new(&p);
        frame.pixels[..4].copy_from_slice(&colors[..4]);
        frame.pixels[32..36].copy_from_slice(&colors[4..]);
        frame.commit(&mut v);
        let out = p.scanout(&v);
        writeln!(
            trace,
            "frame {mode} {} {} {:08x} {:08x}",
            out.width,
            out.height,
            word(&v, 0x400000),
            out.pixels.into_iter().fold(0, hash)
        )
        .unwrap();
    }
    v[..1024].fill(0);
    regs(&mut p, &mut v, &[(0x148, 0), (0x14c, 1)]);
    let data: Vec<_> = (0..768).map(|i| (i * 13 + 1) as u8).collect();
    for chunk in [&data[..64], &data[64..384], &data[384..]] {
        let irq = p.ta(0x10800000, chunk, &mut v);
        writeln!(
            trace,
            "yuv {} {:08x} {irq:02x}",
            p.read(0x150),
            v[..1024].iter().map(|&b| b as u32).fold(0, hash)
        )
        .unwrap();
    }
    for (i, b) in v[..4096].iter_mut().enumerate() {
        *b = (i * 13 + 1) as u8;
    }
    for i in 0..12 {
        let tcw = (i % 4) << 27 | [0, 1 << 26, 1 << 30][i as usize / 4];
        let mut sum = 0;
        for y in 0..8 {
            for x in 0..16 {
                let uv = [x as f32 / 16., y as f32 / 8.];
                sum = hash(sum, ta::pack(p.sample_as::<false>(&v, 8, tcw, uv, 0.)));
            }
        }
        writeln!(trace, "texture {i} {sum:08x}").unwrap();
    }
    p.write(0x144, 1 << 31, &mut v);
    for i in 0..5 {
        let mut data = [0; 96];
        data[..4].copy_from_slice(&(0x80000018u32 | i << 24).to_le_bytes());
        data[35] = 0xe0;
        let before = p.ta(0x10000000, &data, &mut v);
        let after = before | send(&mut p, &mut v, [0; 8]);
        writeln!(trace, "list {i} {before:08x} {after:08x}").unwrap();
    }
    assert_eq!(trace, include_str!("trace.txt"));
}

fn write_word(v: &mut [u8], addr: usize, value: u32) {
    for (i, b) in value.to_le_bytes().into_iter().enumerate() {
        v[narrow(addr + i)] = b;
    }
}

#[test]
fn render_deadline_latches_target_and_restore() {
    let (mut p, mut v) = setup();
    p.write(0x14, 1, &mut v);
    assert_eq!(p.advance(4095, &mut v) & 7, 0);
    assert_eq!(p.advance(1, &mut v), 7);
    init(&mut p, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xff00ff00,
        1.,
    );
    regs(
        &mut p,
        &mut v,
        &[(0x14, 1), (0x60, 0x30000), (0x48, 4), (0x68, 0)],
    );
    assert_eq!(p.advance(450000 + 6 * 32 * 100 - 1, &mut v) & 7, 0);
    assert_eq!(word(&v, 0x10000), 0);
    let (mut q, mut copy) = (p.clone(), v.clone());
    assert_eq!(p.advance(1, &mut v), 7);
    assert_eq!(q.advance(1, &mut copy), 7);
    assert_eq!(word(&v, 0x10000), 0x07e007e0);
    assert_eq!(word(&v, 0x30000), 0);
    assert_eq!(copy, v);
    assert_eq!(p.advance(1, &mut v), 0);
}

#[test]
fn video_origin_shifts_the_picture_without_wrapping_or_mutating_vram() {
    let (mut p, mut v) = setup();
    // NTSC composite, 4x4 C888, shift left one and down two.
    regs(
        &mut p,
        &mut v,
        &[
            (0x44, 13),
            (0xe8, 0),
            (0x40, 0xabcdef),
            (0xec, 0xa3),
            (0xf0, 0x13),
            (0x5c, 0x100c03),
        ],
    );
    for i in 0..16 {
        write_word(&mut v, i * 4, i as u32 + 1);
    }
    p.framebuffer_write(0);
    p.advance(p.cycles_to_field_end(), &mut v);
    let picture = p.image().unwrap();
    assert_eq!(
        &picture.pixels[8..12],
        &[0xff000002, 0xff000003, 0xff000004, 0xffabcdef]
    );
    assert_eq!(picture.pixels[0], 0xffabcdef);
    assert_eq!(word(&v, 0), 1);
}

#[test]
fn scanout_weaves_fields_or_picks_the_current_field_and_honors_blank() {
    let (mut p, mut v) = setup();
    for (i, c) in [1, 2, 3, 4].into_iter().enumerate() {
        write_word(&mut v, i * 4, c);
    }
    regs(
        &mut p,
        &mut v,
        &[
            (0xd0, 16),
            (0x44, 13),
            (0x50, 0),
            (0x54, 4),
            (0x5c, 2 << 20 | 1 << 10),
            (0xe8, 0),
        ],
    );
    let colors = [1, 2, 3, 4].map(|c| 0xff000000 | c);
    assert_eq!(p.scanout(&v).pixels, colors);
    p.write(0x54, 8, &mut v);
    assert_eq!(p.scanout(&v).pixels, [colors[0], colors[2]]);
    p.advance(p.line_cycles() * 263, &mut v);
    assert_eq!(p.scanout(&v).pixels, [colors[2], 0xff000000]);
    regs(&mut p, &mut v, &[(0x40, 0x123456), (0xe8, 8)]);
    assert_eq!(p.scanout(&v).pixels, [0xff123456; 2]);
}

#[test]
fn rectangular_twiddle_palette_banks_stride_vq_and_mips() {
    let (mut p, mut v) = setup();
    regs(
        &mut p,
        &mut v,
        &[
            (0x108, 3),
            (0x1000 + 4 * 0x252, 0xff112233),
            (0x1000 + 4 * 0x355, 0xff445566),
            (0xe4, 2),
        ],
    );
    v[33] = 2;
    v[66] = 0x55;
    let pixel = |v: &[u8], tsp: u32, tcw: u32| ta::pack(p.sample(v, tsp, tcw, [9. / 16., 0.], 0.));
    assert_eq!(pixel(&v, 8, 5 << 27 | 0x25 << 21), 0xff112233);
    assert_eq!(pixel(&v, 8, 6 << 27 | 3 << 25), 0xff445566);
    v[128..130].copy_from_slice(&0xf800u16.to_le_bytes());
    assert_eq!(
        ta::pack(p.sample(&v, 0, 1 << 27 | 3 << 25, [0., 0.125], 0.)),
        0xffff0000
    );
    v[2048 + 6] = 7;
    v[7 * 8 + 4..7 * 8 + 6].copy_from_slice(&0x7e0u16.to_le_bytes());
    assert_eq!(
        ta::pack(p.sample(&v, 0, 0xc8000000, [0.125, 0.], 0.)),
        0xff00ff00
    );
    v[16..18].copy_from_slice(&0x1fu16.to_le_bytes());
    assert_eq!(
        ta::pack(p.sample(&v, 0, 0x88000000, [0., 0.], 1.)),
        0xff0000ff
    );
}

#[test]
fn packed_rgb565_reaches_blending_before_byte_conversion() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
    for texel in v[0x40000..0x40080].as_chunks_mut::<2>().0 {
        texel.copy_from_slice(&((24u16 << 11) | (19 << 5)).to_le_bytes());
    }
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xffffc500,
        1.,
    );
    // Source alpha / inverse source alpha over an opaque tile. The Mac GL
    // packed upload samples 24/31, not the converter's 198/255.
    strip(
        &mut p,
        &mut v,
        [0x82000008, 7 << 29, 0x949020c0, 0x0c008000],
        0x7fffffff,
        2.,
    );
    render(&mut p, &mut v);
    assert_eq!(p.image().unwrap().pixels[0], 0xffe28900);
}

#[test]
fn nearest_projection_at_texel_boundaries_depends_on_tile_origin() {
    // GL 4.1 textureProj probe: ramp, eight-pixel quad, half-pixel X.
    for (left, expected) in [
        (4.5, [7, 0, 1, 2, 3, 4, 5, 6]),
        (19.5, [0, 1, 2, 3, 4, 5, 6, 7]),
        (36.5, [7, 0, 1, 2, 3, 4, 5, 6]),
    ] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for (i, texel) in v[0x40000..0x40080]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .enumerate()
        {
            *texel = ((i as u16 & 7) << 11).to_le_bytes();
        }
        send(
            &mut p,
            &mut v,
            [0x80000008, 7 << 29, REPLACE, 0x0c008000, 0, 0, 0, 0],
        );
        for (u, t) in [(0f32, 0f32), (1., 0.), (0., 1.), (1., 1.)] {
            send(
                &mut p,
                &mut v,
                [
                    if u + t == 2. { 0xf0000000 } else { 0xe0000000 },
                    (left + 8. * u).to_bits(),
                    (8. * t).to_bits(),
                    1.923077f32.to_bits(),
                    u.to_bits(),
                    t.to_bits(),
                    0xffffffff,
                    0,
                ],
            );
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        let frame = p.image().unwrap();
        let row = std::array::from_fn::<_, 8, _>(|i| frame.pixels[left as usize + i] >> 19 & 31);
        assert_eq!(row, expected, "left={left}");
    }
}

#[test]
fn varying_depth_modulation_uses_tile_planes_at_half_byte_boundaries() {
    let (mut p, mut vram) = setup();
    init(&mut p, &mut vram);
    // GL 4.1: a quarter-intensity texture times 254/255 straddles
    // 63.5 as the color and reciprocal depth planes round separately.
    vram[0x40002..0x40004].copy_from_slice(&31u16.to_le_bytes());
    let mut t = ta::Triangle::default();
    t.m.pcw = 10;
    t.m.isp = 7 << 29;
    t.m.tsp[0] = REPLACE | 0x2040;
    t.m.tcw[0] = 0x0c008000;
    for (v, (x, y, z)) in
        t.v.iter_mut()
            .zip([(0., 0., 0.1), (64., 0., 0.2), (0., 64., 0.3)])
    {
        v.x = x;
        v.y = y;
        v.z = z;
        v.attr[0].uv = [0.75 / 8., 0.5 / 8.];
        v.attr[0].color = [254. / 255.; 4];
    }
    let mut pass = ta::Pass::default();
    pass.triangles.push(t);
    let surface = p.render(&vram, vec![pass]);
    assert_eq!(surface.pixels[6] & 255, 63);
    assert_eq!(surface.pixels[64] & 255, 64);
}

#[test]
fn gouraud_modulation_retains_projected_color_until_after_texture_product() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
    // A 128-wide planar texture on a 64-wide strip samples halfway between
    // adjacent texels. The Mac GL shader modulates before dividing by Z.
    for pair in v[0x40000..0x40800].as_chunks_mut::<4>().0 {
        *pair = [0xcc, 0xfc, 0xdd, 0xfd];
    }
    strip(
        &mut p,
        &mut v,
        [0x8000000a, 7 << 29, REPLACE | 0x20e0, 0x14008000],
        0xffffffff,
        0.1,
    );
    render(&mut p, &mut v);
    assert_eq!(p.image().unwrap().pixels[0], 0xffd5d5d5);
}

#[test]
fn mipmapped_linear_filter_uses_both_levels_and_the_footprint_aspect() {
    // GL 4.1: a 32x32 RGBA4444 mip chain with red increasing by 3/15
    // per level. Two taps can cover twice the width at the same LOD.
    for (du, dv, bias, expected) in [
        (1.25f32, 1.25f32, 4, 16),
        (2.5, 0., 4, 16),
        (2., 2., 4, 51),
        (2., 2., 3, 0),
    ] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for level in 0..=5 {
            let side = 32 >> level;
            let start = 0x40000 + 2 * (3 + (side * side - 1) / 3);
            let color = (0xf000u16 | ((3 * level) << 8)).to_le_bytes();
            v[start..start + 2 * side * side]
                .as_chunks_mut::<2>()
                .0
                .fill(color);
        }
        send(
            &mut p,
            &mut v,
            [
                0x80000008,
                7 << 29,
                REPLACE | 0x2012 | bias << 8,
                0x90008000,
                0,
                0,
                0,
                0,
            ],
        );
        for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
            send(
                &mut p,
                &mut v,
                [
                    if y == 0. { 0xe0000000 } else { 0xf0000000 },
                    x.to_bits(),
                    y.to_bits(),
                    1f32.to_bits(),
                    (x * du / 32.).to_bits(),
                    (y * dv / 32.).to_bits(),
                    0xffffffff,
                    0,
                ],
            );
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        assert_eq!(
            p.image().unwrap().pixels[0] >> 16 & 255,
            expected,
            "du={du}, dv={dv}, bias={bias}"
        );
    }
}

#[test]
fn blended_strip_gradients_cross_only_shared_index_edges() {
    // Mac GL draws two triangles with a depth-writing shader. Moving the
    // fourth U by nine texels tilts only the second UV plane.
    // An independent triangle before the strip can block coalescing
    // when it covers a sample in the second triangle, away from (2,2).
    for (blend, split, prior_x, red) in [
        (true, false, None, 128),
        (true, true, None, 0),
        (false, false, None, 0),
        (true, false, Some(7f32), 128),
        (true, false, Some(4f32), 0),
    ] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for i in [0, 2] {
            v[0x40000 + i * 2..0x40002 + i * 2].copy_from_slice(&0xf800u16.to_le_bytes());
        }
        let tsp = if blend {
            (4 << 29) | (5 << 26) | (2 << 22) | (1 << 20)
        } else {
            REPLACE
        };
        send(
            &mut p,
            &mut v,
            [0x80000008, 7 << 29, tsp | 0x2020, 0x0c008000, 0, 0, 0, 0],
        );
        if let Some(x) = prior_x {
            for (dx, y, last) in [(0., 1f32, false), (1.5, 1., false), (0., 2.5, true)] {
                send(
                    &mut p,
                    &mut v,
                    [
                        if last { 0xf0000000 } else { 0xe0000000 },
                        (x + dx).to_bits(),
                        y.to_bits(),
                        1f32.to_bits(),
                        (1.5f32 / 128.).to_bits(),
                        0.0625f32.to_bits(),
                        0xffffffff,
                        0,
                    ],
                );
            }
        }
        let ids: &[u32] = if split {
            &[0, 1, 2, 2, 1, 3]
        } else {
            &[0, 1, 2, 3]
        };
        for (n, &id) in ids.iter().enumerate() {
            // Restore between primitives, before the parser knows whether
            // the next packet completes an adjacent triangle.
            if n == 3 {
                p = snapshot::restore(&p);
            }
            let last = id == 3 || (split && n == 2);
            let x = 0.1 + 5. * (id & 1) as f32;
            let y = 0.1 + 5. * (id >> 1) as f32;
            let u = if id == 3 { 10.5f32 } else { 1.5 };
            send(
                &mut p,
                &mut v,
                [
                    if last { 0xf0000000 } else { 0xe0000000 },
                    x.to_bits(),
                    y.to_bits(),
                    1f32.to_bits(),
                    (u / 128.).to_bits(),
                    0.0625f32.to_bits(),
                    0xffffffff,
                    0,
                ],
            );
        }
        send(&mut p, &mut v, [0; 8]);
        // The queued triangles must retain that decision independently.
        p = snapshot::restore(&p);
        render(&mut p, &mut v);
        let image = p.image().unwrap();
        assert_eq!(
            image.pixels[2 * image.width + 2] >> 16 & 255,
            red,
            "blend={blend} split={split} prior_x={prior_x:?}"
        );
    }
}

#[test]
fn linear_minification_spreads_two_samples_along_the_major_axis() {
    // GL 4.1, RGB565 red neighbors around black, 2x anisotropy. Place
    // pixel (0,0) at the center of the black texel for each footprint.
    for (width, red) in [(1., 0), (1.25, 20), (1.5, 48), (2., 128)] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for i in [0, 2] {
            v[0x40000 + i * 2..0x40002 + i * 2].copy_from_slice(&0xf800u16.to_le_bytes());
        }
        send(
            &mut p,
            &mut v,
            [
                0x80000008,
                7 << 29,
                REPLACE | 0x2020,
                0x0c008000,
                0,
                0,
                0,
                0,
            ],
        );
        for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
            let u = (1.5 + (x - 0.5) * width) / 128.;
            send(
                &mut p,
                &mut v,
                [
                    if y == 0. { 0xe0000000 } else { 0xf0000000 },
                    x.to_bits(),
                    y.to_bits(),
                    1f32.to_bits(),
                    u.to_bits(),
                    0.0625f32.to_bits(),
                    0xffffffff,
                    0,
                ],
            );
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        assert_eq!(
            p.image().unwrap().pixels[0] >> 16 & 255,
            red,
            "width={width}"
        );
    }
}

#[test]
fn packed_565_filter_uses_channel_specific_precision() {
    let (p, mut v) = setup();
    v[..4].copy_from_slice(&[0, 0, 255, 255]);
    let halfway = p.sample(&v, 1 << 13, 0x0c000000, [0.125, 0.0625], 0.);
    assert_eq!(halfway, [0.5, 2048. / 4095., 0.5, 1.]);
    let step = p.sample(&v, 1 << 13, 0x0c000000, [0.50390625 / 8., 0.0625], 0.);
    assert_eq!(step, [16. / 4092., 16. / 4095., 16. / 4092., 1.]);
}

#[test]
fn packed_4444_filter_uses_subtexel_weights_and_preserves_half_bytes() {
    let (p, mut v) = setup();
    v[..4].copy_from_slice(&[0x00, 0xf5, 0xf0, 0xf6]);
    let sample = |x: f32| p.sample(&v, 1 << 13, 0x14000000, [x / 8., 0.0625], 0.);
    assert_eq!(ta::pack(sample(1.0000038)), 0xff5e8000);
    assert_eq!(sample(0.5 + 1. / 256.)[1], 1. / 255.);
    assert_eq!(sample(0.5 + 15. / 256.)[1], 14.9375 / 255.);
    v[..4].copy_from_slice(&[0x00, 0xfd, 0x00, 0xfe]);
    let c = p.sample(&v, 1 << 13, 0x14000000, [0.125, 0.0625], 0.);
    assert_eq!(ta::pack(c), 0xffe50000);
}

#[test]
fn linear_filter_clamp_flip_and_yuv_chroma() {
    let (p, mut v) = setup();
    v[..4].copy_from_slice(&[0, 248, 31, 0]);
    v[14..16].copy_from_slice(&[224, 7]);
    let sample = |mode, u| ta::pack(p.sample(&v, mode, 0xc000000, [u, 0.0625], 0.));
    assert_eq!(sample(1 << 13, 0.125), 0xff800080);
    assert_eq!(sample(1 << 16, -0.01), 0xffff0000);
    assert_eq!(sample(0, -0.01), 0xff00ff00);
    assert_eq!(sample(1 << 18, 1.01), 0xff00ff00);
    v[..4].copy_from_slice(&[128, 64, 128, 160]);
    for (x, color) in [(0., 0xff404040), (0.125, 0xffa0a0a0)] {
        assert_eq!(ta::pack(p.sample(&v, 0, 0x1c000000, [x, 0.], 0.)), color);
    }
}

#[test]
fn autosort_blends_far_to_near_but_presort_keeps_submission_order() {
    for (cfg, want) in [(0, 0xff800040), (1, 0xff400080)] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        p.write(0x98, cfg, &mut v);
        let alpha = 4 << 29 | 5 << 26 | 2 << 22 | 1 << 20;
        for (c, z) in [(0x80ff0000, 2.), (0x800000ff, 1.)] {
            strip(
                &mut p,
                &mut v,
                [0x82000000, 7 << 29 | 1 << 26, alpha, 0],
                c,
                z,
            );
        }
        render(&mut p, &mut v);
        assert!(
            p.scanout(&v).pixels.iter().all(|&c| c == want),
            "{cfg} {:x}",
            p.scanout(&v).pixels[0]
        );
    }
}

#[test]
fn modifier_volume_scales_only_shadow_receivers() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    p.write(0x74, 128, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000080, 7 << 29, REPLACE, 0],
        0xffffffff,
        1.,
    );
    send(&mut p, &mut v, [0x81000000, 1 << 29, 0, 0, 0, 0, 0, 0]);
    send(
        &mut p,
        &mut v,
        [
            0xe0000000,
            0,
            0,
            2f32.to_bits(),
            64f32.to_bits(),
            0,
            2f32.to_bits(),
            0,
        ],
    );
    send(
        &mut p,
        &mut v,
        [32f32.to_bits(), 2f32.to_bits(), 0, 0, 0, 0, 0, 0],
    );
    assert_eq!(send(&mut p, &mut v, [0; 8]), 1 << 8);
    render(&mut p, &mut v);
    let out = p.scanout(&v);
    assert_eq!(out.pixels[0], 0xff808080);
    assert_eq!(out.pixels[2047], 0xfff8fcf8);
}

#[test]
fn sprite_and_split_float_vertices_reach_the_same_surface() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    let one = 1f32.to_bits();
    let side = 16f32.to_bits();
    send(
        &mut p,
        &mut v,
        [0xa0000000, 7 << 29, REPLACE, 0, 0xffff0000, 0, 0, 0],
    );
    send(&mut p, &mut v, [0xf0000000, 0, 0, one, side, 0, one, side]);
    send(&mut p, &mut v, [side, one, 0, side, 0, 0, 0, 0]);
    send(&mut p, &mut v, [0; 8]);
    v[0x40000..0x40002].fill(255);
    send(
        &mut p,
        &mut v,
        [0x80000019, 7 << 29, REPLACE | 3 << 6, 0xc008000, 0, 0, 0, 0],
    );
    for (x, y) in [(32f32, 0f32), (64., 0.), (32., 32.)] {
        send(
            &mut p,
            &mut v,
            [0xe0000000, x.to_bits(), y.to_bits(), one, 0, 0, 0, 0],
        );
        send(&mut p, &mut v, [one, 0, one, 0, 0, 0, 0, 0]);
    }
    send(&mut p, &mut v, [0; 8]);
    render(&mut p, &mut v);
    let out = p.scanout(&v);
    assert_eq!(out.pixels[0], 0xfff80000);
    assert_eq!(out.pixels[15 * 64 + 15], 0xfff80000);
    assert_eq!(out.pixels[16], 0xff000000);
    assert_eq!(out.pixels[32], 0xff00fc00);
}

#[test]
fn region_links_two_contexts_and_preserves_depth() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    for (a, d) in [
        (0x200, 0),
        (0x204, 0x1000),
        (0x214, 0xc0000000),
        (0x218, 0x2000),
    ] {
        write_word(&mut v, a, d);
    }
    regs(
        &mut p,
        &mut v,
        &[(0x2c, 0x200), (0x140, 1), (0x124, 0x1000), (0x144, 1 << 31)],
    );
    strip(
        &mut p,
        &mut v,
        [0x80000000, 4 << 29, REPLACE, 0],
        0xffff0000,
        2.,
    );
    regs(&mut p, &mut v, &[(0x124, 0x2000), (0x160, 1)]);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 4 << 29, REPLACE, 0],
        0xff0000ff,
        1.,
    );
    assert_eq!(word(&v, 0x1020), 0x1000);
    assert_eq!(word(&v, 0x2020), 0x2000);
    render(&mut p, &mut v);
    assert_eq!(p.scanout(&v).pixels[0], 0xfff80000);
}

#[test]
fn intensity_is_clipped_before_fixed_point_modulation() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(&mut p, &mut v, &[(0x48, 6), (0x4c, 32)]);
    let one = 1f32.to_bits();
    send(
        &mut p,
        &mut v,
        [0x80000020, 7 << 29, REPLACE, 0, one, one, one, 0],
    );
    for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
        send(
            &mut p,
            &mut v,
            [
                0xe0000000,
                x.to_bits(),
                y.to_bits(),
                one,
                0,
                0,
                2f32.to_bits(),
                0,
            ],
        );
    }
    send(&mut p, &mut v, [0; 8]);
    render(&mut p, &mut v);
    assert_eq!(word(&v, 0x10000), 0xfffefe00);
}

mod snapshot;

#[test]
fn region_bounds_and_framebuffer_clip_preserve_untouched_tiles() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    write_word(&mut v, 0x200, 0x80000004);
    regs(
        &mut p,
        &mut v,
        &[(0x2c, 0x200), (0x68, 48 << 16), (0x6c, 20 << 16 | 1)],
    );
    for a in (0x10000..0x11000).step_by(4) {
        write_word(&mut v, a, 0x001f001f);
    }
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xffff0000,
        1.,
    );
    render(&mut p, &mut v);
    for (i, c) in p.scanout(&v).pixels.into_iter().enumerate() {
        let touched = (32..=48).contains(&(i % 64)) && (1..=20).contains(&(i / 64));
        assert_eq!(
            c,
            if touched { 0xfff80000 } else { 0xff0000f8 },
            "pixel {i}"
        );
    }
}

#[test]
fn half_width_scaler_is_applied_to_display_writes_but_not_rtt() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    p.write(0xf4, 0x10400, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xffff0000,
        1.,
    );
    send(&mut p, &mut v, [1 << 29, 0, 0, 0, 1, 0, 1, 0]);
    strip(
        &mut p,
        &mut v,
        [0x80020000, 7 << 29, REPLACE, 0],
        0xff00ff00,
        2.,
    );
    render(&mut p, &mut v);
    let pixels = p.scanout(&v).pixels;
    assert_eq!(pixels[15], 0xfff80000);
    assert_eq!(pixels[16], 0xff00fc00);
    assert_eq!(pixels[32], 0xff000000);
    init(&mut p, &mut v);
    p.write(0x60, 0x1040000, &mut v);
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29, REPLACE, 0],
        0xffff0000,
        1.,
    );
    render(&mut p, &mut v);
    assert_eq!(&v[0x4007e..0x40080], &[0, 248]);
}

#[test]
fn background_tag_uses_narrow_bus_and_lut_fog_interpolates() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    regs(
        &mut p,
        &mut v,
        &[
            (0x8c, 1 << 24 | 0x400 << 1),
            (0x88, 1f32.to_bits()),
            (0xb0, 0x00ff00),
            (0xb8, 0x8400),
            (0x200, 0xff00),
        ],
    );
    write_word(&mut v, 0x404, REPLACE & !(3 << 22));
    for i in 0..3 {
        write_word(&mut v, 0x418 + 16 * i, 0xffff0000);
    }
    render(&mut p, &mut v);
    assert_eq!(p.scanout(&v).pixels[0], 0xff807c00);
}

#[test]
fn last_mip_uses_bottom_right_codebook_sample_and_yuv_switches_to_rgb() {
    let (p, mut v) = setup();
    v[2048] = 9;
    v[78..80].copy_from_slice(&0xf800u16.to_le_bytes());
    assert_eq!(
        ta::pack(p.sample(&v, 0, 0xc8000000, [0., 0.], 3.)),
        0xffff0000
    );
    v[6..8].copy_from_slice(&0x001fu16.to_le_bytes());
    assert_eq!(
        ta::pack(p.sample(&v, 0, 0x98000000, [0., 0.], 3.)),
        0xff0000ff
    );
}

#[test]
fn full_viewport_user_clip_is_disabled_and_culling_respects_strip_parity() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    send(&mut p, &mut v, [1 << 29, 0, 0, 0, 0, 0, 1, 0]);
    strip(
        &mut p,
        &mut v,
        [0x80030000, 7 << 29 | 2 << 27, REPLACE, 0],
        0xffff0000,
        1.,
    );
    strip(
        &mut p,
        &mut v,
        [0x80000000, 7 << 29 | 3 << 27, REPLACE, 0],
        0xff0000ff,
        1.,
    );
    render(&mut p, &mut v);
    assert!(p.scanout(&v).pixels.iter().all(|&c| c == 0xfff80000));
}

#[cfg(feature = "hardware")]
mod hardware;
