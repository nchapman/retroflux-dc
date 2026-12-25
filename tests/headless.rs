use native_retroflux_dc::{Core, REVERSE};
use retroflux_sdk::Content;
use retroflux_test_host::TestHost;

#[test]
fn input_and_reset_drive_the_bar_at_sixty_hertz() {
    let mut host = TestHost::<Core>::load(Content::None).unwrap();
    host.input.push([((0, REVERSE), 1)].into());
    host.run_frames(2).unwrap();
    let frame = host.video.last_frame().unwrap();
    assert_eq!((frame.width, frame.height), (16, 8));
    assert_eq!(&frame.data[60..64], &0x00ff00_u32.to_ne_bytes());
    host.reset().unwrap();
    host.run_frames(1).unwrap();
    let frame = host.video.last_frame().unwrap();
    assert_eq!(&frame.data[..4], &0x00ff00_u32.to_ne_bytes());
    host.run_frames(57).unwrap();
    assert_eq!(host.video.presentations(), 60);
    assert_eq!(host.audio.samples().len(), 48_000);
}

#[test]
fn checkpoint_replays_the_same_column_and_rejects_invalid_positions() {
    let mut host = TestHost::<Core>::load(Content::None).unwrap();
    host.run_frames(3).unwrap();
    let checkpoint = host.capture_state().unwrap();
    assert_eq!(checkpoint, [3]);
    host.run_frames(1).unwrap();
    let expected = host.video.last_frame().unwrap().data.to_vec();
    host.restore_state(&checkpoint).unwrap();
    host.run_frames(1).unwrap();
    assert_eq!(host.video.last_frame().unwrap().data, expected);
    assert!(host.restore_state(&[16]).is_err());
}

#[test]
fn repeated_branches_leave_the_chosen_continuation_unchanged() {
    use retroflux_sdk::{Step, StereoSample};

    fn step(host: &mut TestHost<Core>, reverse: i16) -> &[StereoSample] {
        let frames = host.video.presentations();
        let start = host.audio.samples().len();
        host.input.push([((0, REVERSE), reverse)].into());
        assert_eq!(host.run_frames(1).unwrap(), Step::Continue);
        assert_eq!(host.video.presentations(), frames + 1);
        let samples = &host.audio.samples()[start..];
        assert_eq!(samples.len(), 800);
        samples
    }

    for prefix in [0, 5] {
        let mut host = TestHost::<Core>::load(Content::None).unwrap();
        let mut witness = TestHost::<Core>::load(Content::None).unwrap();
        host.run_frames(prefix).unwrap();
        witness.run_frames(prefix).unwrap();
        let checkpoint = host.capture_state().unwrap();
        let mode = witness.session().av_info();

        // End both probes moving forward so color alone cannot distinguish them.
        step(&mut host, 0);
        step(&mut host, 0);
        step(&mut host, 0);
        let forward = host.video.last_frame().unwrap().data.to_vec();
        let forward_state = host.capture_state().unwrap();
        host.restore_state(&checkpoint).unwrap();
        assert_eq!(host.capture_state().unwrap(), checkpoint);
        step(&mut host, 1);
        step(&mut host, 1);
        step(&mut host, 0);
        assert_ne!(host.video.last_frame().unwrap().data, forward);
        assert_ne!(host.capture_state().unwrap(), forward_state);
        host.restore_state(&checkpoint).unwrap();
        assert_eq!(host.capture_state().unwrap(), checkpoint);

        // Restore reannounces the mode; it does not rewind host recordings.
        for reverse in [1, 0, 0, 1, 1, 1, 0] {
            assert_eq!(step(&mut host, reverse), step(&mut witness, reverse));
            assert_eq!(host.video.last_frame(), witness.video.last_frame());
            assert_eq!(host.av.changes(), &[mode; 3]);
            assert_eq!(witness.av.changes(), &[mode]);
            assert_eq!(
                host.capture_state().unwrap(),
                witness.capture_state().unwrap()
            );
        }
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_reverse_steps_and_drains_to_zero() {
    use native_retroflux_dc::profile;

    let mut host = TestHost::<Core>::load_counting(Content::None).unwrap();
    profile::take();
    host.input.push([((0, REVERSE), 1)].into());
    host.run_frames(2).unwrap();
    let counts = profile::take();
    assert_eq!(counts[0], ("dist.bar.direction.forward", 1));
    assert_eq!(counts[1], ("dist.bar.direction.reverse", 1));
    assert!(profile::take().iter().all(|(_, count)| *count == 0));
}

#[cfg(feature = "diagnostics")]
#[test]
fn observed_step_reports_the_display_store_without_changing_output() {
    use retroflux_core::Host;
    use retroflux_sdk::{Location, NativeSession};
    use retroflux_trace::watch::Watch;

    let mut observed = NativeSession::<Core>::load(Content::None).unwrap();
    let mut sinks = TestHost::<Core>::load(Content::None).unwrap();
    let mut watch = Watch::new(Location {
        region: "display",
        offset: 0,
    });
    let mut host = Host {
        input: &mut sinks.input,
        video: &mut sinks.video,
        audio: &mut sinks.audio,
        av: &mut sinks.av,
    };
    observed.step_observed(&mut host, &mut watch).unwrap();
    let store = watch.last_change().unwrap();
    assert_eq!((store.frame, store.before, store.after), (1, 0, 1));
    let pixels = sinks.video.last_frame().unwrap().data.to_vec();
    sinks.run_frames(1).unwrap();
    assert_eq!(sinks.video.last_frame().unwrap().data, pixels);
}

#[test]
fn synthetic_core_rejects_files() {
    assert!(TestHost::<Core>::load(Content::Bytes(&[0])).is_err());
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_machine_work_on_the_executing_thread() {
    use native_retroflux_dc::{Dreamcast, profile};

    let mut dc = Dreamcast::from_program(&0x001b_u16.to_le_bytes()).unwrap(); // SLEEP
    profile::take();
    dc.run_cycles(448 * 32).unwrap();
    std::thread::spawn(|| assert!(profile::take().iter().all(|(_, n)| *n == 0)))
        .join()
        .unwrap();
    let rows = profile::take();
    let counts: std::collections::BTreeMap<_, _> = rows.into_iter().collect();
    assert_eq!(counts.len(), rows.len());
    assert_eq!(counts["dc.system.slices"], 32);
    assert_eq!(counts["dc.sh4.instructions"], 1);
    assert_eq!(counts["dc.bus.reads"], 0); // Instruction fetch isn't a data read.
    assert_eq!(counts["dc.bus.writes"], 0);
    assert!(counts["dc.sh4.sleep_cycles"] > 0);
    assert_eq!(counts["dc.aica.mixes"], 3);
    assert_eq!(counts["dc.aica.mixes"], dc.drain_audio().count() as u64);
    assert_eq!(counts["dc.aica.voice_steps"], 0);
    assert_eq!(counts["dc.arm7.blocks"], 0);
    assert_eq!(counts["dc.frames"], 0); // No SDK frame was submitted.
    assert!(profile::take().iter().all(|(_, n)| *n == 0));
}

#[cfg(feature = "profile")]
#[test]
fn profile_partitions_instruction_dispatches_including_slots_but_not_poll_probes() {
    use native_retroflux_dc::{Dreamcast, profile};

    // FLDI1; FADD; FIPR; FTRV; MOV.W @(0,PC),R1; BRA; ADD #1,R0 (slot); SLEEP.
    let words: [u16; 8] = [
        0xf09d, 0xf000, 0xf0ed, 0xf1fd, 0x9100, 0xa000, 0x7001, 0x001b,
    ];
    let mut dc = Dreamcast::from_program(&words.map(u16::to_le_bytes).concat()).unwrap();
    profile::take();
    dc.run_cycles(448).unwrap();
    let counts = std::collections::BTreeMap::from(profile::take());
    assert_eq!(counts["dc.sh4.instructions"], 8);
    assert_eq!(counts["dist.sh4.dispatch.alu"], 1);
    assert_eq!(counts["dist.sh4.dispatch.transfer"], 1);
    assert_eq!(counts["dist.sh4.dispatch.control"], 2);
    assert_eq!(counts["dist.sh4.dispatch.fpu"], 4);
    assert_eq!(counts["dist.sh4.fp_mode.single_chop"], 4);
    assert_eq!(counts["dist.sh4.fp_op.add_sub"], 1);
    assert_eq!(counts["dist.sh4.fp_op.inner_product"], 1);
    assert_eq!(counts["dist.sh4.fp_op.transform"], 1);
    assert_eq!(counts["dist.sh4.fp_op.other"], 1);

    // BRA to itself with a floating-point delay slot.
    let mut dc = Dreamcast::from_program(&[0xfe, 0xaf, 0x8d, 0xf0]).unwrap();
    profile::take();
    dc.run_cycles(448 * 3).unwrap();
    let counts = std::collections::BTreeMap::from(profile::take());
    assert!(counts["dc.sh4.probe_instructions"] > 0);
    assert_eq!(
        counts["dc.sh4.instructions"],
        counts["dist.sh4.dispatch.fpu"] * 2
    );
    assert_eq!(
        counts["dist.sh4.fp_op.other"],
        counts["dist.sh4.dispatch.fpu"]
    );
}

#[cfg(feature = "profile")]
#[path = "probes/chd.rs"]
mod chd;

#[cfg(feature = "profile")]
#[test]
fn profile_sdk_frame_includes_boot_media_and_delivered_audio() {
    use native_retroflux_dc::profile;
    use retroflux_sdk::NativeSession;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("boot.chd");
    std::fs::write(&path, chd::disc()).unwrap();
    let session = NativeSession::<Core>::load_path(&path, &[], &[]).unwrap();
    let mut host = TestHost::<Core>::from_session(
        session,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    profile::take();
    host.run_frames(1).unwrap();
    let counts = std::collections::BTreeMap::from(profile::take());
    assert_eq!(counts["dc.frames"], 1);
    assert_eq!(counts["dc.sh4.cycles"], 3_343_424);
    assert_eq!(counts["dc.aica.samples"], host.audio.samples().len() as u64);
    assert_eq!(counts["dc.aica.mixes"], counts["dc.aica.samples"]);
    assert!(counts["dc.bus.reads"] > 0);
    assert!(counts["dc.bus.writes"] > 0);
    assert!(counts["dc.reios.traps"] > 0);
    assert!(counts["dc.media.sectors_read"] > counts["dc.media.hunks_decoded"]);
    assert!(counts["dc.media.hunks_decoded"] > 0);
    host.run_frames(1).unwrap();
    let counts = std::collections::BTreeMap::from(profile::take());
    assert_eq!(counts["dc.frames"], 1);
    assert_eq!(counts["dc.media.sectors_read"], 0);
}
