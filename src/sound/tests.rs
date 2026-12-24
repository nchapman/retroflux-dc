mod differential;

use super::Sound;
use crate::snapshot::Field;

const TICK: u32 = 4535;

fn program(words: &[u32]) -> Sound {
    let mut sound = Sound::default();
    for (dst, op) in sound.wave.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&op.to_le_bytes());
    }
    sound
}

fn counter() -> Sound {
    program(&[
        0xe280_0001, // add r0, r0, #1
        0xe581_0100, // str r0, [r1, #0x100]
        0xeaff_fffc, // b 0
    ])
}

#[test]
fn block_dispatch_finishes_branches_and_runs_at_zero_credit() {
    let mut s = counter();
    s.write(0x2c00, 1, 0);
    // 24 clocks per block, including the final branch. Three ticks pay
    // exactly 64 blocks, so the arm64 dispatcher starts a 65th at zero.
    for expected in [(22, 16), (43, 8), (65, 24)] {
        s.advance(TICK, || [0; 2]);
        assert_eq!((s.wave[0x100], s.overshoot), expected);
    }
    s.write(0x2c00, 1, 1);
    s.write(0x2c00, 1, 0);
    s.advance(TICK, || [0; 2]);
    assert_eq!((s.wave[0x100], s.overshoot), (22, 16));
}

#[test]
fn reset_gates_only_arm_and_release_restarts_it() {
    let mut s = counter();
    s.write_mode::<false>(0x702c01, 1, 0xab);
    s.advance_mode::<false>(TICK - 1, || panic!("early sample"));
    s.advance_mode::<false>(1, || [0; 2]);
    assert_eq!(s.read(0x2890, 2), 1);
    assert_eq!(s.wave[0x100], 0);
    s.write_mode::<false>(0x702c00, 1, 0);
    assert_eq!(s.read(0x2c00, 4), 0xab00);
    // (RAM counter, ARM clock debt) from pinned Flycast run(1), TARGET_NO_REC.
    for expected in [
        (22, 7),
        (43, 8),
        (64, 0),
        (86, 7),
        (107, 8),
        (128, 0),
        (150, 7),
    ] {
        s.write_mode::<false>(0x2c00, 1, 0);
        s.advance_mode::<false>(TICK, || [0; 2]);
        assert_eq!((s.wave[0x100], s.overshoot), expected);
    }
    s.write_mode::<false>(0x2c00, 2, 1);
    s.advance_mode::<false>(2 * TICK, || [0; 2]);
    assert_eq!((s.wave[0x100], s.overshoot), (150, 7));
    s.write_mode::<false>(0x2c00, 2, 0);
    s.advance_mode::<false>(TICK, || [0; 2]);
    assert_eq!((s.wave[0x100], s.overshoot), (21, 5));
    assert_eq!(s.drain_audio(usize::MAX).count(), 11);
}

#[test]
fn arm_mirrors_ram_and_programs_the_mixer_before_render() {
    let mut s = program(&[
        0xe59f_0020, // ldr r0, [pc, #32] (RAM mirror)
        0xe590_1001, // ldr r1, [r0, #1] (rotate once)
        0xe580_1004, // str r1, [r0, #4]
        0xe5d0_2001, // ldrb r2, [r0, #1]
        0xe59f_3014, // ldr r3, [pc, #20] (MMIO mirror)
        0xe583_1000, // str r1, [r3]
        0xe593_4000, // ldr r4, [r3]
        0xe580_4008, // str r4, [r0, #8]
        0xe5c3_2004, // strb r2, [r3, #4]
        0xeaff_fffe, // b .
        0x0360_0100,
        0xffff_a800,
    ]);
    assert_eq!(s.wave.len(), 2 << 20);
    s.wave[0x100..0x104].copy_from_slice(&[0xaa, 15, 0, 0xbb]);
    s.write(0x2040, 4, 0xf1f);
    s.write(0x2044, 4, 0xf0f);
    s.write(0x2c00, 1, 0);
    let mut n = 0;
    s.advance(3 * TICK, || {
        n += 1;
        [n, -n]
    });
    assert_eq!(&s.wave[0x104..0x10c], &[15, 0, 0xbb, 0xaa, 15, 0, 0, 0]);
    assert_eq!(s.read(0x2804, 1), 15);
    assert_eq!(n, 3);
    assert_eq!(
        s.drain_audio(usize::MAX).collect::<Vec<_>>(),
        [[1, -1], [2, -2], [3, -3]]
    );
}

#[test]
fn late_arm_interrupt_write_leaves_time_to_finish_the_message() {
    let mut words = [0xe1a0_0000; 88]; // mov r0, r0
    words[0] = 0xe59f_0154; // ldr r0, [pc, #340]
    words[1] = 0xe3a0_1020; // mov r1, #32
    words[84] = 0xe580_1000; // str r1, [r0] at ARM clock 508
    words[85] = 0xe582_1100; // str r1, [r2, #0x100]
    words[86] = 0xeaff_fffc; // b back to the signal (must not stall the sample)
    words[87] = 0x0080_28b8;
    let mut s = program(&words);
    s.write(0x28b4, 2, 32);
    s.write(0x2c00, 1, 0);
    s.advance(TICK, || [0; 2]);
    assert!(s.irq());
    assert_eq!(s.wave[0x100], 32);
    assert_eq!(s.drain_audio(usize::MAX).count(), 1);
}

#[test]
fn timer_fiq_runs_next_slice_and_arm_ack_does_not_clear_main_irq() {
    let mut s = program(&[
        0xe59f_0004, // ldr r0, [pc, #4]
        0xe321_f013, // msr cpsr_c, #0x13 (unmask FIQ)
        0xeaff_fffe, // b .
        0x0080_2800,
        0,
        0,
        0,
        0xe590_3500, // 1c: ldr r3, [r0, #0x500] (L)
        0xe5c1_3100, // strb r3, [r1, #0x100]
        0xe282_2001, // add r2, r2, #1
        0xe581_2104, // str r2, [r1, #0x104]
        0xe3a0_3040, // mov r3, #64
        0xe580_30a4, // str r3, [r0, #0xa4] (SCIRE)
        0xe3a0_3001, // mov r3, #1
        0xe580_3504, // str r3, [r0, #0x504] (M)
        0xe25e_f004, // subs pc, lr, #4
    ]);
    for reg in [0x28a8, 0x28b0, 0x289c, 0x28b4] {
        s.write(reg, 2, 64);
    }
    s.write(0x2890, 2, 255);
    s.write(0x2c00, 1, 0);
    s.advance(TICK, || [0; 2]);
    assert!(s.irq());
    assert_eq!(s.wave[0x104], 0);
    s.advance(2 * TICK, || [0; 2]);
    assert_eq!((s.wave[0x100], s.wave[0x104]), (5, 1));
    assert_eq!(s.read(0x28a0, 2) & 64, 0);
    assert!(s.irq());
    s.write(0x28bc, 2, 64);
    assert!(!s.irq());
}

#[test]
fn restore_keeps_partial_tick_instruction_debt_voice_and_queued_pcm() {
    let mut s = counter();
    s.wave[0x200..0x204].copy_from_slice(&[0, 2, 0xfc, 0xff]);
    for (addr, value) in [
        (0x2800, 15),
        (4, 0x200),
        (12, 2),
        (0x18, 15 << 11),
        (0x24, 0xf00),
        (0x28, 0x60),
        (0, 0xc200),
        (0x2c00, 0),
    ] {
        s.write(addr, 4, value);
    }
    s.advance(2 * TICK - 1, || [0; 2]);
    let checkpoint = s.clone();
    let mut bytes = vec![0; checkpoint.size()];
    let mut writer = retroflux_state::Writer::new(&mut bytes);
    checkpoint.save(&mut writer).unwrap();
    writer.finish().unwrap();
    s.advance(5 * TICK + 1, || [0; 2]);
    let expected = s.drain_audio(usize::MAX).collect::<Vec<_>>();
    assert_eq!(
        expected,
        [
            [512; 2], [254; 2], [-4; 2], [254; 2], [512; 2], [254; 2], [-4; 2]
        ]
    );
    let mut restored = Sound::default();
    let mut reader = retroflux_state::Reader::new(&bytes);
    restored.load(&mut reader).unwrap();
    reader.finish().unwrap();
    assert_eq!(restored.wave[0x100], 22);
    restored.advance(1, || [0; 2]);
    for _ in 0..5 {
        restored.advance(TICK, || [0; 2]);
    }
    assert_eq!(
        restored.drain_audio(usize::MAX).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(restored.wave, s.wave);
}

#[test]
fn restore_at_an_undispatched_sample_deadline_preserves_the_tick() {
    let mut sound = Sound::default();
    sound.advance_scheduled(TICK, false, || panic!("early sample"));
    assert_eq!(sound.cycles_to_sample(), 0);
    let mut bytes = vec![0; sound.size()];
    sound
        .save(&mut retroflux_state::Writer::new(&mut bytes))
        .unwrap();
    let mut restored = Sound::default();
    restored
        .load(&mut retroflux_state::Reader::new(&bytes))
        .unwrap();
    restored.advance_scheduled(448, true, || [0; 2]);
    assert_eq!(restored.drain_audio(usize::MAX).count(), 1);
    assert_eq!(restored.cycles_to_sample(), TICK - 448);
}

#[test]
fn restore_rejects_impossible_clock_state() {
    let mut s = Sound::default();
    let mut bytes = vec![0; s.size()];
    for (phase, overshoot) in [(TICK + 1, 0), (0, super::MAX_DEBT + 1)] {
        s.phase = phase;
        s.overshoot = overshoot;
        s.save(&mut retroflux_state::Writer::new(&mut bytes))
            .unwrap();
        assert!(
            Sound::default()
                .load(&mut retroflux_state::Reader::new(&bytes))
                .is_err()
        );
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_executed_arm_blocks_including_overshoot() {
    let mut s = counter();
    s.write(0x2c00, 1, 0);
    crate::profile::take();
    s.advance(TICK * 3, || [0; 2]);
    let counts = std::collections::BTreeMap::from(crate::profile::take());
    assert_eq!(counts["dc.arm7.blocks"], 65);
    assert_eq!(counts["dc.arm7.cycles"], 65 * 24);
    assert_eq!(counts["dc.aica.mixes"], 3);
}
