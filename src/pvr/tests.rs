use super::*;

fn setup() -> (Pvr, Vram) {
    Default::default()
}
fn send(p: &mut Pvr, v: &mut Vram, w: [u32; 8]) -> u32 {
    p.ta(0x10000000, &w.map(u32::to_le_bytes).concat(), v)
}
fn regs(p: &mut Pvr, v: &mut Vram, writes: &[(u32, u32)]) {
    for &(a, d) in writes {
        p.write(a, d, v);
    }
}

/// Draw a texture alone. The first pixel samples `uv`, and later ones move
/// right in U and down in V by `step`.
fn textured(p: &Pvr, v: &Vram, tsp: u32, tcw: u32, uv: [f32; 2], step: [f32; 2]) -> Surface {
    let mut p = p.clone();
    regs(
        &mut p,
        &mut Vram::default(),
        &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16)],
    );
    let mut t = ta::Triangle::default();
    t.m.pcw = 8;
    t.m.isp = 7 << 29;
    t.m.tsp[0] = REPLACE | tsp;
    t.m.tcw[0] = tcw;
    for (v, (x, y)) in t.v.iter_mut().zip([(0f32, 0f32), (128., 0.), (0., 128.)]) {
        (v.x, v.y, v.z) = (x, y, 1.);
        v.attr[0].uv = [uv[0] + (x - 0.5) * step[0], uv[1] + (y - 0.5) * step[1]];
    }
    let mut pass = ta::Pass::default();
    pass.triangles.push(t);
    p.draw_now(&mut v.clone(), &[pass])
}
fn texel(p: &Pvr, v: &Vram, tsp: u32, tcw: u32, uv: [f32; 2]) -> u32 {
    textured(p, v, tsp, tcw, uv, [0.; 2]).pixels[0]
}
/// Sample one mip level of a square texture, which takes linear filtering.
fn mip(p: &Pvr, v: &Vram, tcw: u32, level: i32, uv: [f32; 2]) -> u32 {
    let step = 2f32.powi(level) / 8.;
    textured(p, v, 1 << 13, tcw, uv, [step; 2]).pixels[0]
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
/// The rate that the host is told once a picture of another size is drawn.
fn told(p: &mut Pvr, toward_zero: bool) -> f64 {
    p.update_rate(toward_zero);
    p.refresh.resize(320, 240);
    p.refresh.resize(640, 480);
    p.refresh_rate()
}

const INTERLACED: [(u32, u32); 2] = [(0xd8, 0x20c0359), (0xd0, 0x150)];

#[test]
fn refresh_rates_match_those_flycast_reported_in_each_rounding_mode() {
    const NONE: (u32, u32) = (0xd8, 0x1060359);
    for (timing, toward_zero, rate) in [
        ([NONE, (0xd0, 0x140)], false, 59.82662841352046_f64),
        ([NONE, (0xd0, 0x140)], true, 59.82662841352045),
        (INTERLACED, false, 59.945299913828634),
        (INTERLACED, true, 59.94529991382863),
    ] {
        let (mut p, mut v) = setup();
        // Rates too close to the last are not reported.
        regs(&mut p, &mut v, &[(0xd8, 0x1380359)]);
        told(&mut p, false);
        regs(&mut p, &mut v, &timing);
        assert_eq!(told(&mut p, toward_zero).to_bits(), rate.to_bits());
    }
}

#[test]
fn the_host_hears_of_a_refresh_rate_only_with_another_size_or_a_pal_signal() {
    let (mut p, mut v) = setup();
    let first = told(&mut p, false);
    regs(&mut p, &mut v, &INTERLACED);
    p.update_rate(false);
    p.refresh.resize(640, 480);
    p.refresh.resize(2, 2);
    p.check_signal();
    assert_eq!(p.refresh_rate(), first);
    p.refresh.resize(640, 240);
    let second = p.refresh_rate();
    assert!(second > first);
    regs(&mut p, &mut v, &[(0xd8, 0x270035f), (0xd0, 0x190)]);
    p.update_rate(false);
    p.check_signal();
    assert!((p.refresh_rate() - 50.).abs() < 0.1);
}

#[test]
fn an_impossible_refresh_rate_is_ignored() {
    let (mut p, mut v) = setup();
    let first = told(&mut p, false);
    regs(&mut p, &mut v, &[(0xd8, 0)]);
    assert_eq!(told(&mut p, false), first);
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
fn init(p: &mut Pvr, v: &mut Vram) {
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
fn strip(p: &mut Pvr, v: &mut Vram, control: [u32; 4], color: u32, z: f32) {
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
fn render(p: &mut Pvr, v: &mut Vram) {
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
    assert_eq!(*p.scanout(&v).pixels, vec![0xff0000f8; 2048]);
}

/// Flycast's converter fills the low bits of a packed channel by repeating its
/// high ones. A sampler divides by the channel's maximum instead, as uploading
/// the packed texel does.
fn repeat_bits(format: u32, texel: u32) -> u32 {
    let widths = match format {
        0 => [8, 5, 5, 5],
        1 => [8, 5, 6, 5],
        _ => return texel,
    };
    let mut channels = texel.to_be_bytes();
    for (c, width) in channels.iter_mut().zip(widths) {
        let max = (1u32 << width) - 1;
        let n = (u32::from(*c) * max + 127) / 255;
        *c = (n << (8 - width) | n >> (2 * width - 8)) as u8;
    }
    u32::from_be_bytes(channels)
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
        let mut pixels = vec![0; frame.width * frame.height];
        pixels[..4].copy_from_slice(&colors[..4]);
        pixels[32..36].copy_from_slice(&colors[4..]);
        frame.pixels = pixels.into();
        frame.commit(&mut v);
        let out = p.scanout(&v);
        writeln!(
            trace,
            "frame {mode} {} {} {:08x} {:08x}",
            out.width,
            out.height,
            word(&v, 0x400000),
            out.pixels.iter().copied().fold(0, hash)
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
        let step = [1. / 16., 1. / 8.];
        let drawn = textured(&p, &v, 8, tcw, step.map(|n| n / 2.), step);
        let rows = drawn.pixels.chunks(drawn.width).take(8);
        let sum = rows.flat_map(|row| &row[..16]).copied();
        let sum = sum.map(|c| repeat_bits(i % 4, c)).fold(0, hash);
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

fn word(v: &[u8], addr: usize) -> u32 {
    v.word(addr)
}
fn write_word(v: &mut Vram, addr: usize, value: u32) {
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
    assert!(copy[..] == v[..]);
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

/// Rush 2049 cuts off the top and bottom like this.
#[test]
fn the_picture_shows_only_what_the_framebuffer_clip_lets_through() {
    let shown = |writes: &[(u32, u32)]| {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        // Centered, so that the picture does not move.
        regs(
            &mut p,
            &mut v,
            &[(0x40, 0xabcdef), (0xec, 0xa4), (0xf0, 0x11)],
        );
        regs(&mut p, &mut v, writes);
        for z in [1., 2.] {
            strip(
                &mut p,
                &mut v,
                [0x80000000, 7 << 29, REPLACE, 0],
                0xffff0000,
                z,
            );
        }
        render(&mut p, &mut v);
        let picture = p.image().unwrap().clone();
        move |x: usize, y: usize| picture.pixels[y * picture.width + x] & 0xff_ffff
    };
    const BORDER: u32 = 0xabcdef;
    let at = shown(&[(0x68, 9 << 16 | 2), (0x6c, 7 << 16 | 3)]);
    assert_eq!([at(1, 3), at(2, 2), at(10, 3), at(2, 8)], [BORDER; 4]);
    for (x, y) in [(2, 3), (9, 3), (2, 7), (9, 7)] {
        assert_ne!(at(x, y), BORDER, "{x}, {y}");
    }
    // The clip comes after scaling, so here it stands for twice as much.
    let at = shown(&[(0x68, 9 << 16 | 2), (0x6c, 7 << 16 | 3), (0xf4, 0x1_0800)]);
    assert_eq!([at(3, 6), at(4, 5), at(20, 6), at(4, 16)], [BORDER; 4]);
    for (x, y) in [(4, 6), (19, 6), (4, 15), (19, 15)] {
        assert_ne!(at(x, y), BORDER, "{x}, {y}");
    }
}

/// So do the cars of Rush 2049, for four lines.
#[test]
fn what_has_a_clip_of_its_own_ignores_that_of_the_framebuffer() {
    const RED: u32 = 0xff_0000;
    const GREEN: u32 = 0x00_ff00;
    let shown = |corner: [u32; 2], mode: u32| {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(
            &mut p,
            &mut v,
            &[(0xec, 0xa4), (0xf0, 0x11), (0x6c, 7 << 16 | 3)],
        );
        let plain = [0x8000_0000, 7 << 29, REPLACE, 0];
        strip(&mut p, &mut v, plain, 0xff00_0000 | RED, 1.);
        let [right, bottom] = corner;
        send(&mut p, &mut v, [1 << 29, 0, 0, 0, 0, 0, right, bottom]);
        let own = [0x8000_0000 | mode << 16, 7 << 29, REPLACE, 0];
        strip(&mut p, &mut v, own, 0xff00_0000 | GREEN, 2.);
        render(&mut p, &mut v);
        let picture = p.image().unwrap().clone();
        [(5, 5), (5, 20), (40, 5), (40, 20)]
            .map(|(x, y)| picture.pixels[y * picture.width + x] & 0xff_ffff)
    };
    assert_eq!(shown([0, 0], 2), [GREEN, GREEN, RED, 0]);
    // One that covers everything counts as none, and so does one that only
    // says what to leave out.
    assert_eq!(shown([1, 0], 2), [GREEN, 0, GREEN, 0]);
    assert_eq!(shown([0, 0], 3), [RED, 0, GREEN, 0]);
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
    assert_eq!(*p.scanout(&v).pixels, colors);
    p.write(0x54, 8, &mut v);
    assert_eq!(*p.scanout(&v).pixels, [colors[0], colors[2]]);
    p.advance(p.line_cycles() * 263, &mut v);
    assert_eq!(*p.scanout(&v).pixels, [colors[2], 0xff000000]);
    regs(&mut p, &mut v, &[(0x40, 0x123456), (0xe8, 8)]);
    assert_eq!(*p.scanout(&v).pixels, [0xff123456; 2]);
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
    let pixel = |v: &Vram, tsp: u32, tcw: u32| texel(&p, v, tsp, tcw, [9. / 16., 0.]);
    assert_eq!(pixel(&v, 8, 5 << 27 | 0x25 << 21), 0xff112233);
    assert_eq!(pixel(&v, 8, 6 << 27 | 3 << 25), 0xff445566);
    v[128..130].copy_from_slice(&0xf800u16.to_le_bytes());
    assert_eq!(texel(&p, &v, 0, 1 << 27 | 3 << 25, [0., 0.125]), 0xffff0000);
    v[2048 + 6] = 7;
    v[7 * 8 + 4..7 * 8 + 6].copy_from_slice(&0x7e0u16.to_le_bytes());
    assert_eq!(texel(&p, &v, 0, 0xc8000000, [0.125, 0.]), 0xff00ff00);
    v[16..18].copy_from_slice(&0x1fu16.to_le_bytes());
    assert_eq!(mip(&p, &v, 0x88000000, 1, [0.125, 0.125]), 0xff0000ff);
}

/// A corner of the screen showing nothing but a texture, from `uv` in steps of
/// `step` for each pixel.
fn textured_corner(tsp: u32, tcw: u32, uv: [f32; 2], step: [f32; 2]) -> ta::Triangle {
    let mut t = ta::Triangle::default();
    t.m.pcw = 8;
    t.m.isp = 7 << 29;
    t.m.tsp[0] = REPLACE | tsp;
    t.m.tcw[0] = tcw;
    for (v, (x, y)) in t.v.iter_mut().zip([(0f32, 0f32), (128., 0.), (0., 128.)]) {
        (v.x, v.y, v.z) = (x, y, 1.);
        v.attr[0].uv = [uv[0] + (x - 0.5) * step[0], uv[1] + (y - 0.5) * step[1]];
    }
    t
}

fn noisy_vram() -> Vram {
    let mut vram = Vram::default();
    for (i, b) in vram.iter_mut().enumerate() {
        *b = ((i as u32).wrapping_mul(0x9e37_79b9) >> 24) as u8;
    }
    vram
}

/// The filter and the steps that reach every texel, or every mip level.
fn sweep(size: u32, tcw: u32) -> (u32, [f32; 2], [f32; 2]) {
    let texel = [size >> 3, size & 7].map(|n| 1. / (8u32 << n) as f32);
    // The first pixel is the last texel, and the rest go around.
    let uv = texel.map(|n| 1. - n / 2.);
    // Only a linear filter reads the smaller levels.
    if tcw >> 31 == 0 {
        (0, uv, [1. / 64., 1. / 32.])
    } else {
        (1 << 13, uv, [texel[0] * 5., texel[1] * 5.])
    }
}

#[test]
fn every_byte_a_texture_reads_reaches_the_gpu() {
    let mut p = Pvr::default();
    p.open_gpu().unwrap();
    regs(
        &mut p,
        &mut Vram::default(),
        &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16), (0xe4, 31)],
    );
    // Drawing these first uploads all of memory.
    let everything = [0, 2, 4, 6].map(|mib: u32| {
        let tcw = 1 << 27 | 1 << 26 | mib << 17;
        textured_corner(7 << 3 | 7, tcw, [0.; 2], [0.; 2])
    });
    let mut vram = noisy_vram();
    let mut distinct = std::collections::BTreeSet::new();
    for format in [1, 3, 5, 6] {
        for flags in 0..16u32 {
            for size in [7 << 3, 7, 5 << 3 | 5] {
                // Mipmaps, VQ, planar, stride. The last page wraps to the first.
                let tcw = flags >> 2 << 30 | format << 27 | (flags & 3) << 25 | 0x1f_fe01;
                let (filter, uv, step) = sweep(size, tcw);
                let t = textured_corner(size | filter, tcw, uv, step);
                let mut draw = |triangles: Vec<ta::Triangle>| {
                    let mut pass = ta::Pass::default();
                    pass.triangles = triangles.into();
                    // A new mirror starts with nothing on the GPU.
                    p.clone().draw_now(&mut vram, &[pass]).pixels.into_vec()
                };
                let partial = draw(vec![t.clone()]);
                let whole = draw([&everything[..], &[t]].concat());
                assert!(partial == whole, "tcw {tcw:08x} size {size:02x}");
                distinct.extend(partial);
            }
        }
    }
    assert!(distinct.len() > 1000, "{}", distinct.len());
}

#[test]
fn paletted_texels_pick_their_entry_of_the_selected_palette() {
    // The first two texels down are the first bytes, or halves of one.
    for (format, bank, stored, entries) in [
        (6u32, 0x20u32, [0xc5, 0x3a], [0x2c5, 0x23a]),
        (5, 0x2b, [0xc5, 0], [0x2b5, 0x2bc]),
    ] {
        let mut p = Pvr::default();
        let mut vram = Vram::default();
        regs(
            &mut p,
            &mut vram,
            &[(0x13c, 1), (0x68, 31 << 16), (0x6c, 31 << 16), (0x108, 3)],
        );
        for entry in 0..1024 {
            p.write(0x1000 + entry * 4, 0xff00_0000 | entry, &mut vram);
        }
        vram[0x40000..0x40002].copy_from_slice(&stored);
        let tcw = format << 27 | bank << 21 | 0x8000;
        let t = textured_corner(0, tcw, [1. / 16.; 2], [1. / 8.; 2]);
        let mut pass = ta::Pass::default();
        pass.triangles = vec![t].into();
        let picture = p.draw_now(&mut vram, &[pass]);
        let down = [0, picture.width].map(|at| picture.pixels[at] & 0xff_ffff);
        assert_eq!(down, entries);
    }
}

/// GPUs may turn a byte into a fraction in more than one way, which shows
/// where filtering lands halfway between two results.
#[cfg(target_vendor = "apple")]
#[test]
fn filtered_argb8888_palette_colors_round_like_unpacked_bytes() {
    let mut p = Pvr::default();
    let mut vram = Vram::default();
    regs(
        &mut p,
        &mut vram,
        &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16), (0x108, 3)],
    );
    // Columns of the texture alternate between two entries.
    for (i, index) in vram[0x40000..0x40040].iter_mut().enumerate() {
        *index = (i >> 1 & 1) as u8;
    }
    // These land on 137.5, 162.5 and so on.
    for (entries, pixels) in [
        ([0, 200], [(44, 137), (52, 162), (60, 187)]),
        ([15, 31], [(6, 16), (10, 17), (14, 18)]),
    ] {
        for (at, entry) in [0x1000, 0x1004].into_iter().zip(entries) {
            p.write(at, 0xff00_0000 | entry, &mut vram);
        }
        // From one column to the next in 64 pixels.
        let step = [1. / 512., 1. / 2048.];
        let t = textured_corner(1 << 13, 6 << 27 | 0x8000, [1. / 16.; 2], step);
        let mut pass = ta::Pass::default();
        pass.triangles = vec![t].into();
        let picture = p.draw_now(&mut vram, &[pass]).pixels.into_vec();
        for (x, expected) in pixels {
            assert_eq!(picture[x] & 255, expected, "{entries:?} at {x}");
        }
    }
}

/// Every way that a texture can be laid out, on one level at a time so that it
/// does not matter how a device filters.
#[cfg(target_os = "linux")]
#[test]
fn opengl_es_decodes_what_vulkan_does() {
    use retroflux_dc_gpu::Api;
    let compare = |format: u32| {
        let mut p = Pvr::default();
        let mut vram = noisy_vram();
        regs(
            &mut p,
            &mut vram,
            &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16), (0xe4, 31)],
        );
        for entry in 0..1024u32 {
            let color = entry.wrapping_mul(0x9e37_79b9);
            p.write(0x1000 + entry * 4, color, &mut vram);
        }
        let mut machines = [Api::Vulkan, Api::Gles].map(|api| {
            let mut p = p.clone();
            p.set_gpu(Gpu::spawn_with(Some(api)).unwrap());
            (p, vram.clone())
        });
        let mut distinct = std::collections::BTreeSet::<u32>::new();
        for case in 0..16 * 3 {
            let (flags, size) = (case % 16, [6 << 3, 4, 5 << 3 | 5][case as usize / 16]);
            let paletted = matches!(format, 5 | 6);
            let bank = if paletted { case * 5 % 64 } else { 0 };
            let tcw = flags >> 2 << 30 | format << 27 | (flags & 3) << 25 | bank << 21 | 0x1000;
            let width = 8u32 << (size >> 3);
            let mipped = tcw >> 31 != 0 && (paletted || flags & 2 == 0 || flags & 4 != 0);
            for level in 0..=if mipped { width.ilog2() } else { 0 } {
                let texel = [width, if mipped { width } else { 8 << (size & 7) }]
                    .map(|n| 1. / (n >> level) as f32);
                let filter = if mipped { 1 << 13 } else { 0 };
                let t = textured_corner(size | filter, tcw, texel.map(|n| n / 2.), texel);
                // As it was, with another palette, then with new memory.
                for change in 0..3u32 {
                    let [vulkan, gles] = machines.each_mut().map(|(p, vram)| {
                        if change == 2 {
                            for b in &mut vram.written(0x8000, 0x700)[0x8000..0x8700] {
                                *b ^= case as u8 | 1;
                            }
                        }
                        let mut pass = ta::Pass::default();
                        pass.triangles = vec![t.clone()].into();
                        p.write(0x108, (case + change.min(1)) % 4, vram);
                        p.draw_now(vram, &[pass]).pixels.into_vec()
                    });
                    for (i, (a, b)) in vulkan.iter().zip(&gles).enumerate() {
                        // Drivers widen narrow channels in more than one way.
                        assert!(
                            alike(*a, *b, 1),
                            "{a:08x} {b:08x} tcw {tcw:08x} size {size:02x} level {level} change {change} at {i}"
                        );
                    }
                    distinct.extend(gles);
                }
            }
        }
        // Bump maps are not colors.
        assert!(distinct.len() > 100 || format == 4, "{}", distinct.len());
    };
    std::thread::scope(|scope| {
        for format in 0..8 {
            scope.spawn(move || compare(format));
        }
    });
}

/// Textures whose colors are looked up and filtered while drawing, over every
/// edge and with two palettes in one scene.
#[cfg(target_os = "linux")]
#[test]
fn opengl_es_filters_palettes_as_vulkan_does() {
    use retroflux_dc_gpu::Api;
    let mut p = Pvr::default();
    let mut vram = noisy_vram();
    regs(
        &mut p,
        &mut vram,
        &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16), (0x108, 3)],
    );
    for entry in 0..1024u32 {
        p.write(
            0x1000 + entry * 4,
            entry.wrapping_mul(0x9e37_79b9),
            &mut vram,
        );
    }
    let mut machines = [Api::Vulkan, Api::Gles].map(|api| {
        let mut p = p.clone();
        p.set_gpu(Gpu::spawn_with(Some(api)).unwrap());
        (p, vram.clone())
    });
    for format in [5, 6] {
        for size in [0, 1 << 3, 1] {
            // Clamp and mirror each axis, or neither.
            for edges in 0..16 {
                let tsp = 1 << 13 | edges << 15 | size;
                let texel = [size >> 3, size & 7].map(|n| 1. / (8u32 << n) as f32);
                // From well before the texture to well after it.
                let step = texel.map(|n| n * 0.37);
                let uv = texel.map(|n| n * -1.45);
                let banks = [17, 38].map(|bank| format << 27 | bank << 21 | 0x1000);
                let mut both = banks.map(|tcw| textured_corner(tsp, tcw, uv, step));
                // The second covers less.
                (both[1].v[1].x, both[1].v[2].y) = (32., 32.);
                for v in &mut both[1].v {
                    v.z = 2.;
                }
                let [vulkan, gles] = machines.each_mut().map(|(p, vram)| {
                    let mut pass = ta::Pass::default();
                    pass.triangles = both.to_vec().into();
                    p.draw_now(vram, &[pass]).pixels.into_vec()
                });
                for (i, (a, b)) in vulkan.iter().zip(&gles).enumerate() {
                    assert!(
                        alike(*a, *b, 2),
                        "{a:08x} {b:08x} format {format} size {size:o} edges {edges:04b} at {i}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_scene_of_very_many_textures_is_drawn() {
    let (mut p, _) = setup();
    regs(
        &mut p,
        &mut Vram::default(),
        &[(0x13c, 1), (0x68, 63 << 16), (0x6c, 31 << 16)],
    );
    let mut vram = Vram::default();
    vram.written(0, 0x80_0000).fill(0xff);
    let mut pass = ta::Pass::default();
    // Eight by eight mipmaps, each decoded in four parts.
    pass.triangles = (0..1 << 14)
        .map(|n| textured_corner(1 << 13, 1 << 31 | 1 << 27 | (n * 16), [0.; 2], [0.01; 2]))
        .collect::<Vec<_>>()
        .into();
    assert_eq!(p.draw_now(&mut vram, &[pass]).pixels[0], 0xffff_ffff);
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
    // packed upload samples 24/31, not the converter's 198/255. Only twiddled
    // textures are uploaded packed.
    strip(
        &mut p,
        &mut v,
        [0x82000008, 7 << 29, 0x949020c0, 0x08008000],
        0x7fffffff,
        2.,
    );
    render(&mut p, &mut v);
    let pixel = p.image().unwrap().pixels[0];
    let tolerance = u8::from(!samples_like_apple(&mut p));
    assert!(alike(pixel, 0xffe28900, tolerance), "{pixel:08x}");
}

/// Whether this draws with OpenGL ES, which looks palettes up and orders depths
/// in its own way.
fn filters_itself(p: &mut Pvr) -> bool {
    p.gpu().api() == retroflux_dc_gpu::Api::Gles
}

/// Whether each channel of two colors differs by no more than this.
fn alike(a: u32, b: u32, tolerance: u8) -> bool {
    let mut pairs = a.to_le_bytes().into_iter().zip(b.to_le_bytes());
    pairs.all(|(a, b)| a.abs_diff(b) <= tolerance)
}

/// GPUs may round differently where a value is halfway between two results.
/// Expect what the reference does on the Mac only from the same GPUs.
const BREAKS_TIES_LIKE_APPLE: bool = cfg!(target_vendor = "apple");

/// Whether textures are sampled as they were where the reference was measured.
/// Drivers widen packed colors, choose levels and spread samples in their own
/// ways.
fn samples_like_apple(p: &mut Pvr) -> bool {
    BREAKS_TIES_LIKE_APPLE && !filters_itself(p)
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
        if BREAKS_TIES_LIKE_APPLE {
            assert_eq!(row, expected, "left={left}");
        } else {
            // Each pixel lies between two texels.
            let near = (0..8).all(|i| [i, (i + 7) % 8].contains(&row[i as usize]));
            assert!(near, "left={left}: {row:?}");
        }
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
        v.attr[0].color = ta::Color([254; 4]);
    }
    let mut pass = ta::Pass::default();
    pass.triangles.push(t);
    let surface = p.draw_now(&mut vram, &[pass]);
    let shades = [6, 64].map(|i| surface.pixels[i] & 255);
    if BREAKS_TIES_LIKE_APPLE {
        assert_eq!(shades, [63, 64]);
    } else {
        assert!(shades.iter().all(|s| [63, 64].contains(s)), "{shades:?}");
    }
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
    let pixel = p.image().unwrap().pixels[0];
    // Exactly 212.5.
    let tolerance = u8::from(!BREAKS_TIES_LIKE_APPLE || filters_itself(&mut p));
    assert!(alike(pixel, 0xffd5d5d5, tolerance), "{pixel:08x}");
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
        let red = p.image().unwrap().pixels[0] >> 16 & 255;
        // Without the second tap, a wide footprint has the level for its width.
        if samples_like_apple(&mut p) {
            assert_eq!(red, expected, "du={du}, dv={dv}, bias={bias}");
        } else if du == dv {
            assert!(red.abs_diff(expected) <= 4, "{red}: du={du}, bias={bias}");
        }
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
        let drawn = p.image().unwrap().pixels[0] >> 16 & 255;
        if width == 1. || samples_like_apple(&mut p) {
            assert_eq!(drawn, red, "width={width}");
        }
    }
}

#[test]
fn linear_minification_follows_the_diagonal_of_a_slanted_footprint() {
    // GL 4.1, 2x anisotropy: red columns on both sides of a black one. A step
    // right is 1.5 texels, and a step down is one right and one down. The taps
    // are 94/256 of a texel to the sides, and not 48/256 as along the longer.
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    if !samples_like_apple(&mut p) {
        return;
    }
    regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
    for row in 0..8 {
        for column in [0, 2] {
            let at = 0x40000 + 2 * (row * 128 + column);
            v[at..at + 2].copy_from_slice(&0xf800u16.to_le_bytes());
        }
    }
    let header = [
        0x80000008,
        7 << 29,
        REPLACE | 0x2020,
        0x0c008000,
        0,
        0,
        0,
        0,
    ];
    send(&mut p, &mut v, header);
    for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
        let u = (1.5 + (x - 0.5) * 1.5 + (y - 0.5)) / 128.;
        let vertex = [
            if y == 0. { 0xe0000000 } else { 0xf0000000 },
            x.to_bits(),
            y.to_bits(),
            1f32.to_bits(),
            u.to_bits(),
            (y / 8.).to_bits(),
            0xffffffff,
            0,
        ];
        send(&mut p, &mut v, vertex);
    }
    send(&mut p, &mut v, [0; 8]);
    render(&mut p, &mut v);
    let red = p.image().unwrap().pixels[0] >> 16 & 255;
    assert!(red.abs_diff(94) <= 1, "{red}");
}

#[test]
fn punch_through_alpha_halfway_to_the_reference_rounds_like_flycast() {
    // GL 4.1: the filter returns an alpha of 254.5 / 255 here. Flycast's test
    // against 255 lets that through at a depth of 1, but not of 0.01, where
    // dividing by the depth loses the last bit. From an arrow in Rush 2049.
    for (z, drawn) in [(1f32, true), (0.01, false)] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11), (0x11c, 255)]);
        for texel in 0..32 * 32 {
            let opaque = texel % 32 != 27;
            let at = 0x40000 + 2 * texel;
            v[at..at + 2].copy_from_slice(&(if opaque { 0xffffu16 } else { 0x7fff }).to_le_bytes());
        }
        // Only one of the two rows that are filtered has the clear texel.
        let at = 0x40000 + 2 * (11 * 32 + 27);
        v[at..at + 2].copy_from_slice(&0xffffu16.to_le_bytes());
        let header = [
            0x8400000a,
            7 << 29,
            0x2010_0000 | 2 << 22 | 0x2000 | 3 << 6 | 2 << 3 | 2,
            0x04008000,
            0,
            0,
            0,
            0,
        ];
        send(&mut p, &mut v, header);
        for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
            let vertex = [
                if y == 0. { 0xe0000000 } else { 0xf0000000 },
                x.to_bits(),
                y.to_bits(),
                z.to_bits(),
                0x3f540859,
                0x3ec082e7,
                0xffffffff,
                0,
            ];
            send(&mut p, &mut v, vertex);
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        let pixel = p.image().unwrap().pixels[0] & 0xffffff;
        if samples_like_apple(&mut p) {
            assert_eq!(pixel != 0, drawn, "{pixel:06x} at {z}");
        }
    }
}

#[test]
fn a_texture_without_smaller_levels_is_sampled_without_bias() {
    // GL 4.1, 2x anisotropy: red columns on both sides of a black one, which has
    // 0.8907 of the weight when a step right is 2.13 texels, and one down 1.6.
    // Flycast sets a bias only for textures that have smaller levels.
    for bias in 0..4 {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        regs(&mut p, &mut v, &[(0xec, 0xa4), (0xf0, 0x11)]);
        for row in 0..8 {
            for column in [0, 2] {
                let at = 0x40000 + 2 * (row * 128 + column);
                v[at..at + 2].copy_from_slice(&0xf800u16.to_le_bytes());
            }
        }
        let header = [
            0x80000008,
            7 << 29,
            REPLACE | 0x2020 | bias << 8,
            0x0c008000,
            0,
            0,
            0,
            0,
        ];
        send(&mut p, &mut v, header);
        for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.)] {
            let vertex = [
                if y == 0. { 0xe0000000 } else { 0xf0000000 },
                x.to_bits(),
                y.to_bits(),
                1f32.to_bits(),
                ((1.5 + (x - 0.5) * 2.13) / 128.).to_bits(),
                ((4. + (y - 0.5) * 1.6) / 8.).to_bits(),
                0xffffffff,
                0,
            ];
            send(&mut p, &mut v, vertex);
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        let red = p.image().unwrap().pixels[0] >> 16 & 255;
        if samples_like_apple(&mut p) {
            assert!(red.abs_diff(28) <= 1, "{red}: bias={bias}");
        }
    }
}

#[test]
fn linear_filter_weighs_unquantized_channels() {
    let (mut p, mut v) = setup();
    let tolerance = u8::from(!samples_like_apple(&mut p));
    let near = |a, b| assert!(alike(a, b, tolerance), "{a:08x} is not {b:08x}");
    let at = |v: &Vram, x: f32| texel(&p, v, 1 << 13, 0x0c000000, [x / 8., 0.0625]);
    v[..4].copy_from_slice(&[0, 0, 255, 255]);
    near(at(&v, 1.), 0xff808080);
    near(at(&v, 0.75), 0xff404040);
    let at = |v: &Vram, x: f32| texel(&p, v, 1 << 13, 0x14000000, [x / 8., 0.0625]);
    v[..4].copy_from_slice(&[0x00, 0xf4, 0x00, 0xf6]);
    near(at(&v, 1.) >> 16, 0xff55);
}

#[test]
fn a_filtered_texel_next_to_a_tie_rounds_as_in_flycast() {
    // Flycast's fragment shader with GL 4.1 on an M4 Max, blending 0 and 255:
    // 132 of 256 steps are 131.484, and give 131.
    let (mut p, mut v) = setup();
    if !samples_like_apple(&mut p) {
        return;
    }
    v[..4].copy_from_slice(&[0, 0, 255, 255]);
    let at = (0.5 + 132. / 256.) / 8.;
    let got = texel(&p, &v, 1 << 13, 0x1400_0000, [at, 0.0625]);
    assert_eq!(got & 255, 131, "{got:08x}");
}

#[test]
fn fog_that_replaces_a_gouraud_color_is_what_the_texture_modulates() {
    let (mut p, mut v) = setup();
    init(&mut p, &mut v);
    // Red for table fog, and a picture without a border.
    let red = (0xb0, 0x00ff_0000);
    regs(&mut p, &mut v, &[red, (0xec, 0xa4), (0xf0, 0x11)]);
    v[0x40000..0x40800].fill(0xff);
    strip(
        &mut p,
        &mut v,
        [0x8000000a, 7 << 29, 1 << 29 | 3 << 22 | 1 << 6, 0x04008000],
        0xff00_ff00,
        0.1,
    );
    render(&mut p, &mut v);
    let pixel = p.image().unwrap().pixels[0];
    assert_eq!(pixel & 0xff_ffff, 0xff_0000, "{pixel:08x}");
}

#[test]
fn plain_palettes_filter_with_one_tap_and_whole_weights() {
    // Flycast looks palettes up in its shader, after nearest sampling, unless
    // the texture is mipmapped, compressed or takes two passes to filter.
    let (mut p, mut v) = setup();
    if filters_itself(&mut p) {
        return;
    }
    regs(&mut p, &mut v, &[(0x108, 3), (0x1004, 0xffff_ffff)]);
    // 8 bits a texel, and columns two apart are two bits apart in the index.
    let tcw = 6 << 27;
    for y in [0, 1] {
        for x in [1, 3, 5, 7] {
            let spread = |n: usize| n & 1 | (n & 2) << 1 | (n & 4) << 2;
            v[spread(x) << 1 | spread(y)] = 1;
        }
    }
    // A sampler would take 131 or 132 of 256 steps.
    let at = (0.5 + 131.5 / 256.) / 8.;
    let got = texel(&p, &v, 1 << 13, tcw, [at, 0.125]);
    assert_eq!(got & 255, 131, "{got:08x}");
    // Two taps, a texel apart, would average to gray.
    let drawn = textured(&p, &v, 1 << 13, tcw, [1.5 / 8., 0.125], [0.25, 0.]);
    assert_eq!(drawn.pixels[0] & 255, 255, "{:08x}", drawn.pixels[0]);
}

#[test]
fn planar_colors_repeat_their_bits_and_twiddled_ones_are_divided() {
    // Flycast converts planar textures to 8 bits a channel by repeating bits.
    // It uploads twiddled ones packed, where 3/31 and 7/31 are 25 and 58, and
    // 11/63 is 45, of 255.
    let (mut p, mut v) = setup();
    // Drivers of OpenGL ES widen packed colors in their own way.
    let tolerance = u8::from(!samples_like_apple(&mut p));
    const PLANAR: u32 = 1 << 26;
    for (format, stored, planar, twiddled) in [
        (0, 0x8000 | 3 << 10 | 7 << 5 | 3, 0xff18_3918, 0xff19_3a19),
        (1, 3 << 11 | 11 << 5 | 7, 0xff18_2c39, 0xff19_2d3a),
        (2, 0xf37a, 0xff33_77aa, 0xff33_77aa),
    ] {
        for texel in v[..128].as_chunks_mut::<2>().0 {
            *texel = u16::to_le_bytes(stored);
        }
        for (order, expected) in [(PLANAR, planar), (0, twiddled)] {
            for filter in [0, 1 << 13] {
                let got = texel(&p, &v, filter, format << 27 | order, [0.5; 2]);
                let near = alike(got, expected, tolerance);
                assert!(near, "{format} {order:x} {filter:x}: {got:08x}");
            }
        }
    }
}

#[test]
fn a_rendered_565_texture_stays_packed_as_flycast_keeps_it() {
    let drawn = |copies: bool| {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        p.copy_screens(copies);
        regs(&mut p, &mut v, &[(0x48, 1), (0x60, 0x100_0000 | 0x20000)]);
        strip(
            &mut p,
            &mut v,
            [0x80000000, 7 << 29, REPLACE, 0],
            0xffc7_0000,
            1.,
        );
        render(&mut p, &mut v);
        assert_eq!(v[0x20003] >> 3, 24);
        // Read it back through a screen, which is not dithered.
        p.write(0x60, 0x10000, &mut v);
        // The second texel of 64 by 32, then as part of a larger texture.
        let tcw = 1 << 27 | 1 << 26 | 0x20000 >> 3;
        [(3 << 3 | 2, 32.), (3 << 3 | 3, 64.)]
            .map(|(size, rows)| texel(&p, &v, size, tcw, [1.5 / 64., 0.5 / rows]))
    };
    let (packed, widened) = (0xffc5_0000, 0xffc6_0000);
    assert_eq!(drawn(true), [widened; 2]);
    let (mut p, _) = setup();
    if samples_like_apple(&mut p) {
        assert_eq!(drawn(false), [packed, widened]);
    }
}

#[test]
fn palettes_repeat_their_bits_only_where_flycast_looks_them_up_in_its_shader() {
    let (mut p, v) = setup();
    // With OpenGL ES the shader also looks up those of the first two kinds.
    let tolerance = u8::from(!samples_like_apple(&mut p));
    for (kind, stored, shader, packed) in [
        (0, 0x8000 | 3 << 10 | 7 << 5 | 3, 0xff18_3918, 0xff19_3a19),
        (1, 3 << 11 | 11 << 5 | 7, 0xff18_2c39, 0xff19_2d3a),
        (2, 0xf37a, 0xff33_77aa, 0xff33_77aa),
    ] {
        regs(
            &mut p,
            &mut Vram::default(),
            &[(0x108, kind), (0x1000, stored)],
        );
        for (filter, layout, expected) in [
            (0, 0, shader),
            (1 << 13, 0, shader),
            // Two passes, compressed, and with mip levels.
            (2 << 13, 0, packed),
            (1 << 13, 1 << 30, packed),
            (1 << 13, 1 << 31, packed),
        ] {
            let got = texel(&p, &v, filter, 6 << 27 | layout, [0.5; 2]);
            let near = alike(got, expected, tolerance);
            assert!(near, "{kind} {filter:x} {layout:x}: {got:08x}");
        }
    }
}

#[test]
fn linear_filter_clamp_flip_and_yuv_chroma() {
    let (mut p, mut v) = setup();
    let tolerance = u8::from(!samples_like_apple(&mut p));
    v[..4].copy_from_slice(&[0, 248, 31, 0]);
    v[14..16].copy_from_slice(&[224, 7]);
    let sample = |mode, u| texel(&p, &v, mode, 0xc000000, [u, 0.0625]);
    let purple = sample(1 << 13, 0.125);
    assert!(alike(purple, 0xff800080, tolerance), "{purple:08x}");
    assert_eq!(sample(1 << 16, -0.01), 0xffff0000);
    assert_eq!(sample(0, -0.01), 0xff00ff00);
    assert_eq!(sample(1 << 18, 1.01), 0xff00ff00);
    v[..4].copy_from_slice(&[128, 64, 128, 160]);
    for (x, color) in [(0., 0xff404040), (0.125, 0xffa0a0a0)] {
        assert_eq!(texel(&p, &v, 0, 0x1c000000, [x, 0.]), color);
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
fn volumes_close_with_their_last_header() {
    const OPEN: u32 = 0x81000000;
    const LAST: u32 = 0x81000040;
    const CONTINUE: u32 = 0;
    const INCLUDE: u32 = 1 << 29;
    const EXCLUDE: u32 = 2 << 29;
    let (near, far) = (2f32, 0.5f32);
    for (name, headers, shadowed) in [
        (
            "one face in front",
            &[(LAST, INCLUDE, &[near][..])][..],
            true,
        ),
        (
            "small face with small culling",
            &[(LAST, INCLUDE | 1 << 27, &[near])],
            true,
        ),
        (
            "both faces in front",
            &[(LAST, INCLUDE, &[near, near])],
            false,
        ),
        ("straddling", &[(LAST, INCLUDE, &[near, far])], true),
        ("open volume", &[(OPEN, INCLUDE, &[near, near])], true),
        ("never closed", &[(OPEN, CONTINUE, &[near])], false),
        (
            "faces under two headers",
            &[(OPEN, CONTINUE, &[near]), (LAST, INCLUDE, &[near])],
            false,
        ),
        (
            "two volumes",
            &[(LAST, INCLUDE, &[near]), (LAST, INCLUDE, &[near])],
            true,
        ),
        (
            "excluded again",
            &[(LAST, INCLUDE, &[near]), (LAST, EXCLUDE, &[near])],
            false,
        ),
    ] {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        p.write(0x74, 128, &mut v);
        // Losing a small face would leave the volume open.
        p.write(0x78, 1e9f32.to_bits(), &mut v);
        let receiver = [0x80000080, 7 << 29, REPLACE, 0];
        strip(&mut p, &mut v, receiver, 0xffffffff, 1.);
        for &(control, mode, faces) in headers {
            send(&mut p, &mut v, [control, mode, 0, 0, 0, 0, 0, 0]);
            for &z in faces {
                let [w, h, z] = [64f32, 32., z].map(f32::to_bits);
                send(&mut p, &mut v, [0xe0000000, 0, 0, z, w, 0, z, 0]);
                send(&mut p, &mut v, [h, z, 0, 0, 0, 0, 0, 0]);
            }
        }
        send(&mut p, &mut v, [0; 8]);
        render(&mut p, &mut v);
        let out = p.scanout(&v).pixels;
        assert_eq!(
            out[0],
            if shadowed { 0xff808080 } else { 0xfff8fcf8 },
            "{name}"
        );
        assert_eq!(out[2047], 0xfff8fcf8, "{name}");
    }
}

const ONE_ZERO: u32 = 1 << 29 | 2 << 22 | 1 << 20;
const ONE_ONE: u32 = ONE_ZERO | 1 << 26;
const FROM_SECONDARY: u32 = 1 << 25;
const TO_SECONDARY: u32 = 1 << 24;

/// A flat, always visible triangle over the top left of the target.
fn flat(list: u32, tsp: u32, gray: f32, side: f32) -> ta::Triangle {
    let mut t = ta::Triangle::default();
    t.m.list = list;
    t.m.isp = 7 << 29;
    t.m.tsp = [tsp; 2];
    for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (side, 0.), (0., side)]) {
        (v.x, v.y, v.z) = (x, y, 1.);
        for attr in &mut v.attr {
            let gray = (gray * 255. + 0.5) as u8;
            attr.color = ta::Color([gray, gray, gray, 255]);
        }
    }
    t
}

/// A face that puts everything behind it, up to `side`, in shadow.
fn face(side: f32) -> ta::Triangle {
    let mut t = flat(1, 0, 0., side);
    t.m.isp = 1 << 29;
    for v in &mut t.v {
        v.z = 2.;
    }
    t
}

fn draw(p: &mut Pvr, triangles: Vec<ta::Triangle>) -> Surface {
    let mut pass = ta::Pass::default();
    pass.triangles = triangles.into();
    p.draw_now(&mut Vram::default(), &[pass])
}

/// Like `draw`, in a second pass, where opaque polygons do blend.
fn draw_later(p: &mut Pvr, triangles: Vec<ta::Triangle>) -> Surface {
    let mut pass = ta::Pass::default();
    pass.triangles = triangles.into();
    p.draw_now(&mut Vram::default(), &[ta::Pass::default(), pass])
}

fn sized(tiles: [u32; 2]) -> Pvr {
    let mut p = Pvr::default();
    let clip = tiles.map(|n| (n * 32 - 1) << 16);
    regs(
        &mut p,
        &mut Vram::default(),
        &[
            (0x13c, (tiles[1] - 1) << 16 | (tiles[0] - 1)),
            (0x68, clip[0]),
            (0x6c, clip[1]),
            (0x74, 128),
        ],
    );
    p
}

/// Painters may draw what has the same texture together, but nobody can tell.
#[test]
fn what_is_drawn_last_stays_on_top_however_textures_alternate() {
    let mut vram = Vram::default();
    for (n, color) in [0xf800u16, 0x07e0, 0x001f, 0xffff].iter().enumerate() {
        for texel in vram.written(n * 0x100, 0x80)[n * 0x100..][..0x80]
            .as_chunks_mut::<2>()
            .0
        {
            *texel = color.to_le_bytes();
        }
    }
    let mut p = sized([2, 2]);
    let mut colors = std::collections::BTreeSet::new();
    for case in 0..20u32 {
        let triangles: Vec<_> = (0..80u32)
            .map(|n| {
                let noise = (case * 80 + n + 1).wrapping_mul(0x9e37_79b9);
                let mut t =
                    textured_corner(0, (1 << 27) | ((noise >> 30) * 0x20), [0.; 2], [0.; 2]);
                let side = (2 + case) as f32;
                let [x, y] = [noise >> 8 & 63, noise >> 16 & 63].map(|at| at as f32);
                for (v, (right, down)) in t.v.iter_mut().zip([(0., 0.), (side, 0.), (0., side)]) {
                    (v.x, v.y) = (x + right, y + down);
                }
                t
            })
            .collect();
        // Nothing can move from one pass to another.
        let apart: Vec<_> = triangles
            .iter()
            .map(|t| {
                let mut pass = ta::Pass::default();
                pass.triangles.push(t.clone());
                pass
            })
            .collect();
        let mut together = ta::Pass::default();
        together.triangles = triangles.into();
        let expected = p.draw_now(&mut vram, &apart).pixels.to_vec();
        assert!(
            p.draw_now(&mut vram, &[together]).pixels[..] == expected,
            "{case}"
        );
        colors.extend(expected);
    }
    assert!(colors.len() >= 4);
}

#[test]
fn each_triangle_reads_what_the_last_one_left_in_the_secondary_buffer() {
    let doubled = ONE_ONE | FROM_SECONDARY | TO_SECONDARY;
    let triangles = vec![
        flat(0, ONE_ZERO | TO_SECONDARY, 32. / 255., 60.),
        flat(0, doubled, 1., 60.),
        flat(0, doubled, 1., 60.),
        flat(0, ONE_ZERO | FROM_SECONDARY, 1., 60.),
    ];
    let surface = draw_later(&mut sized([2, 2]), triangles);
    assert_eq!(surface.pixels[0] & 0xff_ffff, 0x80_8080);
}

#[test]
fn a_two_volume_polygon_blends_each_side_its_own_way() {
    let ground = flat(0, ONE_ZERO, 32. / 255., 64.);
    let mut receiver = flat(0, ONE_ZERO, 64. / 255., 64.);
    receiver.m.pcw = 0xc0;
    receiver.m.tsp[1] = ONE_ONE;
    for v in &mut receiver.v {
        v.attr[1].color = ta::Color([16; 4]);
    }
    // The volume ends inside a tile, and its box covers more than it does.
    let surface = draw_later(&mut sized([2, 2]), vec![ground, receiver, face(40.)]);
    let at = |x: usize, y: usize| surface.pixels[y * 64 + x] & 0xff;
    assert_eq!([at(0, 0), at(34, 2), at(2, 34)], [0x30; 3]);
    assert_eq!([at(42, 2), at(20, 30), at(2, 42)], [0x40; 3]);
}

#[test]
fn a_flood_of_volume_faces_is_drawn_within_the_limits_of_a_gpu() {
    let mut receiver = flat(0, ONE_ZERO, 1., 4096.);
    receiver.m.pcw = 0x80;
    let mut triangles = vec![receiver];
    triangles.resize_with(40_000, || face(4096.));
    let surface = draw(&mut sized([64, 16]), triangles);
    assert_eq!(surface.pixels[0] & 0xff_ffff, 0x80_8080);
}

#[test]
fn a_lost_gpu_is_replaced_without_changing_the_picture() {
    let (mut p, mut vram) = (sized([2, 2]), Vram::default());
    vram[..2048].fill(0x55);
    p.set_gpu(Gpu::spawn().unwrap());
    let mut render = |p: &mut Pvr| {
        let mut t = flat(0, REPLACE, 0., 64.);
        t.m.pcw = 8;
        t.m.tcw[0] = 1 << 27;
        let mut pass = ta::Pass::default();
        pass.triangles = vec![t].into();
        p.draw_now(&mut vram, &[pass]).pixels.into_vec()
    };
    let before = render(&mut p);
    assert_ne!(before[0] & 0xff_ffff, 0);
    p.gpu().lose();
    assert!(render(&mut p) == before);
    // A panic may have left anything half updated.
    let panicked = p.gpu().start(|_| panic!("render failed")).recv();
    assert!(panicked.unwrap().is_err());
    assert!(render(&mut p) == before);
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
    for (i, c) in p.scanout(&v).pixels.iter().copied().enumerate() {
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
            (0x200, 0xfe00), // off the edge between two output levels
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
    assert_eq!(mip(&p, &v, 0xc8000000, 3, [0.5, 0.5]), 0xffff0000);
    v[6..8].copy_from_slice(&0x001fu16.to_le_bytes());
    assert_eq!(mip(&p, &v, 0x98000000, 3, [0.5, 0.5]), 0xff0000ff);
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

/// Flycast ignores the size that a face must have to be kept. Without its
/// slivers, a fan would show what is behind it.
#[test]
fn small_faces_are_drawn_whatever_the_culling_value() {
    for mode in 0..4 {
        let (mut p, mut v) = setup();
        init(&mut p, &mut v);
        p.write(0x78, 1e9f32.to_bits(), &mut v);
        let header = [0x80000000, 7 << 29 | mode << 27, REPLACE, 0];
        strip(&mut p, &mut v, header, 0xffff0000, 1.);
        render(&mut p, &mut v);
        let kept = p.scanout(&v).pixels[0] == 0xfff80000;
        // The strip faces one way, so one of the last two drops it.
        assert_eq!(kept, mode != 3, "mode {mode}");
    }
}

#[test]
fn table_fog_thickens_with_distance() {
    // Each table entry holds its own index, so a white fog shows which was read.
    for (z, index) in [(0.25, 0), (1., 0), (4., 32), (16., 64)] {
        let mut p = sized([2, 2]);
        let mut v = Vram::default();
        for i in 0..128 {
            p.write(0x200 + 4 * i, i << 8 | i, &mut v);
        }
        p.write(0xb0, 0xffffff, &mut v);
        p.write(0xb8, 0x8000, &mut v); // density 1.0
        let mut t = flat(0, 1 << 29, 0., 60.);
        for q in &mut t.v {
            q.z = z;
        }
        assert_eq!(draw(&mut p, vec![t]).pixels[0] & 255, index, "1/W {z}");
    }
}

#[test]
fn opaque_polygons_replace_the_picture_in_the_first_pass_only() {
    let pass = |gray| {
        let mut pass = ta::Pass::default();
        pass.triangles = vec![flat(0, 1 << 29 | 1 << 26 | 2 << 22, gray, 60.)].into();
        pass
    };
    let mut p = sized([2, 2]);
    let mut first = pass(0.5);
    first.triangles.extend(pass(0.25).triangles.iter().cloned());
    let mut v = Vram::default();
    let s = p.draw_now(&mut v, &[first]);
    assert_eq!(s.pixels[0] & 255, 0x40);
    let s = p.draw_now(&mut v, &[pass(0.5), pass(0.25)]);
    assert_eq!(s.pixels[0] & 255, 0xc0);
}

/// Some games put their 2D pictures there.
#[test]
fn what_is_nearer_than_the_depth_buffer_reaches_is_drawn_in_front() {
    let at = |z, gray| {
        let mut t = flat(0, REPLACE, gray, 60.);
        t.m.isp = 6 << 29;
        for v in &mut t.v {
            v.z = z;
        }
        t
    };
    let mut p = sized([2, 2]);
    let s = draw(&mut p, vec![at(3.3e17, 0.25), at(1e5, 0.5)]);
    assert_eq!(s.pixels[0] & 255, 0x40);
    // All of them are as near as can be, so the last one shows.
    let s = draw(&mut p, vec![at(3.3e17, 0.25), at(3.3e16, 0.5)]);
    assert_eq!(s.pixels[0] & 255, 0x80);
}

/// Two triangles of Marvel vs. Capcom 2 that cross next to this pixel, where the
/// second is nearer by 77 units in the last place.
#[test]
fn surfaces_that_nearly_touch_are_ordered_as_in_flycast() {
    let mut p = sized([20, 15]);
    if filters_itself(&mut p) || !BREAKS_TIES_LIKE_APPLE {
        return;
    }
    let at = |gray, corners: [[f32; 3]; 3]| {
        let mut t = flat(0, REPLACE, gray, 0.);
        t.m.isp = 4 << 29;
        for (v, [x, y, z]) in t.v.iter_mut().zip(corners) {
            (v.x, v.y, v.z) = (x, y, z);
        }
        t
    };
    let first = [
        [215.344_4, 261.886_38, 0.020_712_892],
        [190.427_78, 209.334_93, 0.023_434_903],
        [215.657_03, 218.365_17, 0.020_651_035],
    ];
    let second = [
        [266.812_07, 206.556_17, 0.022_957_677],
        [154.364_85, 287.020_48, 0.022_758_903],
        [155.149_63, 217.854_11, 0.022_651_069],
    ];
    let s = draw(&mut p, vec![at(0.25, first), at(0.5, second)]);
    let gray = |x: usize, y: usize| s.pixels[y * 640 + x] & 255;
    assert_eq!(
        [gray(196, 214), gray(196, 215), gray(196, 216)],
        [0x40, 0x40, 0x80]
    );
}

#[test]
fn compressed_mipmaps_are_twiddled_whatever_the_scan_order_bit_says() {
    let (p, mut v) = setup();
    for i in 0..4 {
        v[8 + i * 2..10 + i * 2].copy_from_slice(&0xf800u16.to_le_bytes());
        v[16 + i * 2..18 + i * 2].copy_from_slice(&0x001fu16.to_le_bytes());
    }
    v[2048..2054].fill(1); // the smaller levels
    v[2054..2070].fill(2);
    let tcw = 1 << 31 | 1 << 30 | 1 << 27;
    let twiddled = texel(&p, &v, 0, tcw, [0.01; 2]);
    assert_eq!(twiddled, 0xff0000ff);
    assert_eq!(texel(&p, &v, 0, tcw | 1 << 26, [0.01; 2]), twiddled);
}

#[test]
fn a_volume_shades_only_the_tiles_its_user_clip_allows() {
    for (mode, shaded) in [(0, [true, true]), (2, [true, false]), (3, [false, true])] {
        let mut receiver = flat(0, 1 << 29 | 2 << 22, 1., 200.);
        receiver.m.pcw = 0x80;
        let mut volume = face(200.);
        volume.m.pcw = mode << 16;
        volume.m.clip = [0; 4];
        let s = draw(&mut sized([2, 2]), vec![receiver, volume]);
        assert_eq!([0, 40].map(|x| s.pixels[x] & 255 != 255), shaded, "{mode}");
    }
}
