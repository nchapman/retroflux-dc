use super::{snapshot::encode, *};
use crate::snapshot::Field;
use retroflux_state::Reader;

const RTT: usize = 0x40000;
const SOURCE: usize = 0x50000;
const ALPHA: u32 = 4 << 29 | 5 << 26 | 2 << 22 | 1 << 20;

fn pattern(p: &mut Pvr, v: &mut [u8]) {
    init(p, v);
    // RGB565, 64x32 logical, padded to a 96-texel stride on the wide bus.
    regs(p, v, &[(0x60, 0x1000000 | RTT as u32), (0x4c, 24)]);
    for y in 0..32u16 {
        for x in 0..64u16 {
            let i = SOURCE + (y * 64 + x) as usize * 2;
            let c = (y << 11) | (x << 5) | ((3 * x + y) & 31);
            v[i..i + 2].copy_from_slice(&c.to_le_bytes());
        }
    }
    strip(p, v, [0x80000008, 4 << 29, REPLACE | 26, 0xc00a000], 0, 2.);
    // A later, farther strip must not overwrite the texture.
    strip(p, v, [0x80000000, 4 << 29, REPLACE, 0], 0xffffffff, 1.);
}

fn feedback(p: &mut Pvr, v: &mut [u8], presort: u32) {
    init(p, v);
    // Narrow 32-bit display, two padding words per row, 64 active pixels.
    regs(
        p,
        v,
        &[
            (0x98, presort),
            (0x48, 6),
            (0x44, 13),
            (0x4c, 33),
            (0x5c, 3 << 20 | 31 << 10 | 63),
            (0xe4, 3),
        ],
    );
    strip(p, v, [0x80000008, 7 << 29, REPLACE | 26, 0xe008000], 0, 1.);
    strip(p, v, [0x84000000, 7 << 29, REPLACE, 0], 0x80ffffff, 8.);
    // Only the right tile receives translucent strips, nearer submitted first.
    send(p, v, [1 << 29, 0, 0, 0, 1, 0, 1, 0]);
    for (color, z) in [(0x80ff0000, 4.), (0x800000ff, 2.)] {
        strip(p, v, [0x82020000, 7 << 29 | 1 << 26, ALPHA, 0], color, z);
    }
}

fn compare_bytes(a: &[u8], b: &[u8]) {
    assert_eq!(a.len(), b.len());
    if a != b {
        let i = a.iter().zip(b).position(|(x, y)| x != y).unwrap();
        panic!("byte {i:#x}: GPU {:02x}, software {:02x}", a[i], b[i]);
    }
}

struct Pair {
    gpu: Pvr,
    cpu: Pvr,
    v: Vec<u8>,
    oracle: Vec<u8>,
}
impl Pair {
    fn new() -> Self {
        let (mut gpu, v) = setup();
        gpu.enable_hardware().unwrap();
        Self {
            gpu,
            cpu: Pvr::default(),
            oracle: v.clone(),
            v,
        }
    }
    fn draw(&mut self, scene: impl Fn(&mut Pvr, &mut [u8]), hardware: bool) -> Vec<u32> {
        let before = self.gpu.hardware_draws();
        for (p, v) in [
            (&mut self.gpu, &mut self.v),
            (&mut self.cpu, &mut self.oracle),
        ] {
            scene(p, v);
            p.write(0x14, 1, v);
            assert_eq!(p.advance(p.remaining.unwrap() - 1, v) & 7, 0);
        }
        assert_eq!(self.gpu.hardware_draws(), before + u64::from(hardware));
        assert_eq!(self.cpu.hardware_draws(), 0);
        // Includes every pending pixel (even uncommitted alpha and clipped tiles).
        compare_bytes(&encode(&self.gpu), &encode(&self.cpu));
        compare_bytes(&self.v, &self.oracle);
        assert_eq!(self.gpu.advance(1, &mut self.v) & 7, 7);
        assert_eq!(self.cpu.advance(1, &mut self.oracle) & 7, 7);
        compare_bytes(&self.v, &self.oracle);
        let got = self.gpu.scanout(&self.v);
        let want = self.cpu.scanout(&self.oracle);
        assert_eq!((got.width, got.height), (want.width, want.height));
        assert_eq!(got.pixels, want.pixels);
        assert_eq!(self.gpu.scanout(&self.v).pixels, want.pixels);
        got.pixels
    }
}

#[test]
#[ignore = "requires a physical GPU"]
fn tile_readback() {
    let mut pair = Pair::new();
    pair.draw(pattern, true);
    for y in 0..32 {
        compare_bytes(
            &pair.v[RTT + y * 192..][..128],
            &pair.v[SOURCE + y * 128..][..128],
        );
    }
    let sorted = pair.draw(|p, v| feedback(p, v, 0), true);
    assert_eq!(sorted[0], 0xff000000);
    assert_eq!(sorted[31 * 64], 0xffff00ff);
    assert_eq!(sorted[32], 0xff802040);
    // CPU edits of the old RTT must reach the next texture upload.
    for v in [&mut pair.v, &mut pair.oracle] {
        v[RTT..RTT + 2].copy_from_slice(&0x07e0u16.to_le_bytes());
    }
    let presorted = pair.draw(|p, v| feedback(p, v, 1), true);
    assert_eq!(presorted[0], 0xff00ff00);
    assert_eq!(presorted[32], 0xff402080);
    for size in [32, 96, 64] {
        let pixels = pair.draw(
            |p, v| {
                init(p, v);
                regs(
                    p,
                    v,
                    &[
                        (0x13c, size / 32 - 1),
                        (0x5c, 1 << 20 | 31 << 10 | (size / 2 - 1)),
                        (0x4c, size / 4),
                        (0x68, (size - 1) << 16),
                    ],
                );
                strip(p, v, [0x80000000, 7 << 29, REPLACE, 0], 0xff112233, 1.);
            },
            true,
        );
        assert_eq!(pixels.len(), size as usize * 32);
    }
    // One unsupported filtered texture forces software for the entire pass.
    pair.draw(
        |p, v| {
            pattern(p, v);
            strip(
                p,
                v,
                [0x80000008, 7 << 29, REPLACE | 26 | 1 << 13, 0xc00a000],
                0,
                1.,
            );
        },
        false,
    );
    pair.draw(pattern, true);
}

#[test]
#[ignore = "requires a physical GPU"]
fn pending_restore_clone_and_hard_reset() {
    let mut pair = Pair::new();
    pattern(&mut pair.gpu, &mut pair.v);
    pair.gpu.write(0x14, 1, &mut pair.v);
    let saved = encode(&pair.gpu);
    let mut twin = pair.gpu.clone();
    let mut other = pair.v.clone();
    assert_eq!(twin.hardware_draws(), 0);
    assert_eq!(pair.gpu.hardware_draws(), 1);
    // Restore over a live context after replacing its pending image.
    feedback(&mut pair.gpu, &mut pair.v, 0);
    pair.gpu.write(0x14, 1, &mut pair.v);
    let mut reader = Reader::new(&saved[..]);
    pair.gpu.load(&mut reader).unwrap();
    reader.finish().unwrap();
    assert_eq!(pair.gpu.hardware_draws(), 0);
    compare_bytes(&saved, &encode(&twin));
    compare_bytes(&saved, &encode(&pair.gpu));
    for (p, v) in [(&mut pair.gpu, &mut pair.v), (&mut twin, &mut other)] {
        p.advance(p.remaining.unwrap(), v);
        feedback(p, v, 0);
        render(p, v);
        assert_eq!(p.hardware_draws(), 1);
    }
    compare_bytes(&pair.v, &other);
    let pixels = twin.scanout(&other).pixels;
    drop(twin);
    let mut reset = Pvr::default();
    reset.inherit_renderer(&pair.gpu);
    assert_eq!(reset.hardware_draws(), 0);
    pair.gpu = reset;
    pair.v.fill(0);
    pair.draw(pattern, true);
    assert_eq!(pair.draw(|p, v| feedback(p, v, 0), true), pixels);
    pair.gpu.enable_hardware().unwrap();
    assert_eq!(pair.gpu.hardware_draws(), 0);
    assert_eq!(pair.draw(|p, v| feedback(p, v, 0), true), pixels);
}

#[test]
#[ignore = "requires a physical GPU"]
fn diagonal_and_transfer() {
    use std::time::{Duration, Instant};
    let mut pair = Pair::new();
    pair.draw(pattern, true);
    for (p, v) in [
        (&mut pair.gpu, &mut pair.v),
        (&mut pair.cpu, &mut pair.oracle),
    ] {
        init(p, v);
        regs(
            p,
            v,
            &[
                (0x13c, 14 << 16 | 19),
                (0x68, 639 << 16),
                (0x6c, 479 << 16),
                (0x44, 1 << 23 | 5),
                (0x4c, 160),
                (0x5c, 1 << 20 | 479 << 10 | 319),
                (0xe4, 3),
            ],
        );
        // One triangle with exactly-on-edge samples, mirrored U and increasing V.
        send(
            p,
            v,
            [0x80000008, 4 << 29, REPLACE | 26, 0xe008000, 0, 0, 0, 0],
        );
        for (x, y, u, t) in [
            (0f32, 0f32, 1f32, 0f32),
            (0., 256., 1., 1.),
            (256., 0., 0., 0.),
        ] {
            send(
                p,
                v,
                [
                    if x == 256. { 0xf0000000 } else { 0xe0000000 },
                    x.to_bits(),
                    y.to_bits(),
                    2f32.to_bits(),
                    u.to_bits(),
                    t.to_bits(),
                    0,
                    0,
                ],
            );
        }
        send(p, v, [0; 8]);
        p.write(0x14, 1, v);
    }
    assert_eq!(pair.gpu.hardware_draws(), 2);
    compare_bytes(&encode(&pair.gpu), &encode(&pair.cpu));
    let expected = &pair.cpu.pending.as_ref().unwrap().pixels;
    assert_ne!(expected[254], 0);
    assert_eq!(expected[255], 0);
    let mut target = Surface::new(&pair.gpu);
    let mut elapsed = Duration::ZERO;
    for _ in 0..10 {
        target.pixels.fill(0xdeadbeef);
        let start = Instant::now();
        pair.gpu.repeat_readback(&mut target);
        elapsed += start.elapsed();
        assert_eq!(target.pixels, *expected);
    }
    eprintln!("640x480 mean transfer (10 repeats): {:?}", elapsed / 10);
    pair.gpu.advance(1500000, &mut pair.v);
    pair.cpu.advance(1500000, &mut pair.oracle);
    compare_bytes(&pair.v, &pair.oracle);
    let frame = pair.gpu.scanout(&pair.v);
    assert_eq!((frame.width, frame.height), (640, 480));
    assert_eq!(frame.pixels, pair.cpu.scanout(&pair.oracle).pixels);
}

#[test]
#[ignore = "requires a physical GPU"]
fn reciprocal_depth_modes() {
    let mut pair = Pair::new();
    for mode in 0..8 {
        for (z, bit) in [(1., 1), (2., 2), (3., 4)] {
            let frame = pair.draw(
                |p, v| {
                    init(p, v);
                    strip(p, v, [0x80000000, 7 << 29, REPLACE, 0], 0xffff0000, 2.);
                    strip(p, v, [0x80000000, mode << 29, REPLACE, 0], 0xff0000ff, z);
                },
                true,
            );
            assert_eq!(
                frame[0],
                if mode & bit != 0 {
                    0xff0000f8
                } else {
                    0xfff80000
                }
            );
        }
    }
}
