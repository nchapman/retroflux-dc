//! An original SH-4 program uploads a planar asymmetric texture, flushes
//! TA packets via SQ0 and renders two triangles into a display buffer.
use super::{Result, buttons, chd, start};
use native_retroflux_dc::Dreamcast;
use retroflux_compare::Channel;
use retroflux_libretro::{LibretroSession, MemoryRegion};
use std::{fs, path::Path};

fn disc() -> Vec<u8> {
    let mut image = chd::disc();
    let ip = &mut image[3 * 4 * 2448..];
    let mut code = vec![];
    let mut literal = 0x480;
    let mut load = |code: &mut Vec<u16>, reg: u16, value: u32| {
        let pc = (0x304 + 2 * code.len()) & !3;
        code.push(0xd000 | reg << 8 | ((literal - pc) / 4) as u16);
        ip[literal..literal + 4].copy_from_slice(&value.to_le_bytes());
        literal += 4;
    };
    for (addr, value) in [
        (0xff000038, 0x10),
        (0xa05f813c, 1),
        (0xa05f8068, 63 << 16),
        (0xa05f806c, 31 << 16),
        (0xa05f8048, 1),
        (0xa05f804c, 16),
        (0xa05f8060, 0x10000),
        (0xa05f8044, 5),
        (0xa05f8050, 0x10000),
        (0xa05f805c, 1 << 20 | 31 << 10 | 31),
        (0xa05f80e8, 0),
        // Center the entire tile in the reset NTSC 240p viewport.
        (0xa05f80ec, 0xa4),
        (0xa05f80f0, 0x11),
        (0xa05f8144, 1 << 31),
    ] {
        load(&mut code, 1, addr);
        load(&mut code, 2, value);
        code.push(0x2122);
    }
    load(&mut code, 1, 0xac008500);
    load(&mut code, 2, 0xa4050000);
    // mov.l @r1+,r0; mov.l r0,@r2; add #4,r2; dt r3; bf loop
    code.extend([0xe320, 0x6016, 0x2202, 0x7204, 0x4310, 0x8bfa]);
    load(&mut code, 2, 0xe0000000);
    for _ in 0..6 {
        for i in 0..8 {
            code.extend([0x6016, 0x1200 | i]);
        }
        code.push(0x0283); // pref @r2
    }
    load(&mut code, 1, 0xa05f8014);
    code.extend([0xe201, 0x2122, 0x001b]);
    assert!(literal <= 0x500 && code.len() * 2 < 0x180);
    let bytes = code.len() * 2;
    ip[0x300..0x300 + bytes].copy_from_slice(
        &code
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    for y in 0..8u16 {
        for x in 0..8u16 {
            let off = 0x500 + (8 * y + x) as usize * 2;
            let texel = ((4 * y) << 11) | ((8 * x) << 5) | (x + y);
            ip[off..off + 2].copy_from_slice(&texel.to_le_bytes());
        }
    }
    let mut packets = vec![[0x80000008, 4 << 29, 0x20900000, 0x0c00a000, 0, 0, 0, 0]];
    for (x, y) in [(0f32, 0f32), (64., 0.), (0., 32.), (64., 32.)] {
        packets.push([
            if x + y == 96. { 0xf0000000 } else { 0xe0000000 },
            x.to_bits(),
            y.to_bits(),
            1f32.to_bits(),
            (x / 64.).to_bits(),
            (y / 32.).to_bits(),
            0,
            0,
        ]);
    }
    packets.push([0; 8]);
    for (dst, word) in ip[0x580..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(packets.into_iter().flatten())
    {
        *dst = word.to_le_bytes();
    }
    image
}

pub fn compare(root: &Path) -> Result<()> {
    let path = root.join("tile.chd");
    fs::write(&path, disc())?;
    let mut direct = Dreamcast::from_chd(&path)?;
    direct.enable_hardware()?;
    for _ in 0..2 {
        direct.run_cycles(3_333_333)?;
        assert_eq!(direct.hardware_draws(), 1);
        let (w, h, pixels) = direct.scanout();
        assert_eq!((w, h), (64, 32));
        assert_eq!(pixels[0], 0xff000000);
        assert_eq!(pixels[31 * 64 + 63], 0xffe0e070);
        // The final texel is RGB565 (28,56,14). Texture expansion repeats
        // high bits; only guest readback drops the resulting low bits.
        let (_, _, image, _) = direct.displayed_frame().unwrap();
        assert_eq!(image[31 * 64 + 63], 0xffe7e373);
        direct.reset();
    }
    let mut pair = start(&path, root, true)?;
    let initial = pair.checkpoint()?;
    for i in 0..3 {
        if i == 1 {
            pair.reset(LibretroSession::reset)?;
        }
        if i == 2 {
            pair.restore(&initial)?;
        }
        let first = pair.step(buttons(&[]))?.screen.to_vec();
        assert_eq!(first.len(), 12 + 64 * 32 * 4);
        assert_eq!(&first[first.len() - 4..], &[231, 227, 115, 255]);
        assert_eq!(pair.step(buttons(&[]))?.screen, first);
        pair.memory(Channel::Vram, |s, h| {
            s.read_memory(h, MemoryRegion::VideoRam)
        })?;
        pair.checkpoint()?;
    }
    pair.close(LibretroSession::close)?;
    println!(
        "SH-4 SQ texture: SDK software/export compute matched video, repeats, VRAM and state across reset and restore"
    );
    Ok(())
}
