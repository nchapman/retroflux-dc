use native_retroflux_dc::Dreamcast;

fn pattern() -> Dreamcast {
    // Fetch the VRAM base and two RGB565 pixels from a PC-relative literal
    // pool. Write, swap the pixels in a delay slot and repeat.
    let words: [u16; 10] = [
        0xd102, 0xd203, 0x2122, 0x7104, 0xaffc, 0x6229, 0, 0xa400, 0xf800, 0x07e0,
    ];
    Dreamcast::from_program(&words.map(u16::to_le_bytes).concat()).unwrap()
}

#[test]
fn sh4_writes_a_framebuffer_through_the_real_bus() {
    let mut dc = pattern();
    dc.run_cycles(32).unwrap();
    assert_eq!(&dc.vram()[..8], &[0, 248, 224, 7, 224, 7, 0, 248]);
}

#[test]
fn fault_reports_the_clock_after_prior_issues_in_the_same_slice() {
    // Two paired NOPs, then a reserved word with exceptions blocked.
    let words = [0x0009u16, 0x0009, 0xffff];
    let mut dc = Dreamcast::from_program(&words.map(u16::to_le_bytes).concat()).unwrap();
    let error = dc.run_cycles(448).unwrap_err();
    assert_eq!(dc.ticks(), 1);
    assert_eq!(error, "SH-4 Illegal at 8c010004, tick 1");
}

#[test]
fn split_deadlines_and_restored_machine_follow_the_same_timeline() {
    let mut dc = pattern();
    dc.run_cycles(447).unwrap();
    let mut restored = dc.clone();
    dc.run_cycles(4096).unwrap();
    for _ in 0..4096 {
        restored.run_cycles(1).unwrap();
    }
    assert_eq!(dc.pc(), restored.pc());
    assert_eq!(dc.ticks(), restored.ticks());
    assert_eq!(dc.vram(), restored.vram());
    assert_eq!(dc.ram(), restored.ram());
}

#[test]
fn a1_image_survives_reset_and_fresh_session_without_volatile_state() {
    let mut first = pattern();
    let mut image = first.vmu().to_vec();
    assert_eq!(image.len(), 128 * 1024);
    image[..4].copy_from_slice(b"SAVE");
    assert!(first.load_vmu(&image));
    assert!(!first.load_vmu(&image[1..]));
    first.run_cycles(128).unwrap();
    first.reset();
    assert_eq!(first.vmu(), image);
    assert_eq!(first.ticks(), 0);
    assert_eq!(&first.vram()[..4], &[0; 4]);
    let mut second = pattern();
    assert_ne!(second.vmu(), first.vmu());
    assert!(second.load_vmu(first.vmu()));
    assert_eq!(second.vmu(), image);
    assert_eq!(second.lcd().len(), 48 * 32);
    second.run_cycles(128).unwrap();
    assert_eq!(&second.vram()[..4], &[0, 248, 224, 7]);
}

#[test]
fn portable_checkpoint_replays_partial_clock_audio_and_rejects_damage_atomically() {
    let mut dc = pattern();
    dc.run_cycles(61_243).unwrap();
    let mut state = dc.save_state().unwrap();
    let mut other = Dreamcast::from_program(&[9, 0]).unwrap();
    assert!(other.restore_state(&state).is_err());
    let mut copy = pattern();
    copy.restore_state(&state).unwrap();
    dc.run_cycles(33_333).unwrap();
    copy.run_cycles(33_333).unwrap();
    assert_eq!(dc.save_state().unwrap(), copy.save_state().unwrap());
    let before = copy.save_state().unwrap();
    // A v5 image lacks strip connectivity. Reject it before consuming
    // its payload, even when the envelope digest is valid.
    let mut legacy = state.clone();
    legacy[4..6].copy_from_slice(&5u16.to_le_bytes());
    let (payload, digest) = legacy.split_at_mut(state.len() - 32);
    digest.copy_from_slice(blake3::hash(payload).as_bytes());
    assert!(copy.restore_state(&legacy).is_err());
    state[1024] ^= 1;
    assert!(copy.restore_state(&state).is_err());
    assert!(copy.restore_state(&state[..10]).is_err());
    assert_eq!(copy.save_state().unwrap(), before);
    assert_eq!(copy.drain_audio().count(), 20);
}

#[test]
fn malformed_programs_never_start_execution() {
    assert!(Dreamcast::from_program(&[]).is_err());
    assert!(Dreamcast::from_program(&[1]).is_err());
}
