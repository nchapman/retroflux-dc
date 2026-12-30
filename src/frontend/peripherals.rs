//! ROM-free Maple transactions through the SDK adapter.
use super::Core;
use retroflux_sdk::{AvInfo, Load, NativeSession, RumbleMotor, host::AvSink};
use retroflux_test_host::{AudioCount, TestHost, VideoCount};

#[path = "../../tests/probes/chd.rs"]
mod chd;

#[derive(Default)]
struct Motor {
    requests: Vec<u16>,
    reject_next: bool,
}

impl AvSink for Motor {
    fn configure(&mut self, _: AvInfo) -> bool {
        true
    }

    fn supports_rumble(&self) -> bool {
        true
    }

    fn set_rumble(&mut self, port: u32, motor: RumbleMotor, strength: u16) -> bool {
        assert_eq!((port, motor), (0, RumbleMotor::Strong));
        self.requests.push(strength);
        !std::mem::take(&mut self.reject_next)
    }
}

fn maple(command: &[u32], repeat: bool) -> TestHost<Core, VideoCount, AudioCount, Motor> {
    let mut image = chd::disc();
    let ip = &mut image[3 * 4 * 2448..];
    // Set MDSTAR, enable DMA, start it, then sleep or poll MDST and restart.
    let code: [u16; 13] = [
        0xd107,
        0xd208,
        0x2122,
        0x7110,
        0xe201,
        0x2122,
        0x7104,
        0x2122,
        if repeat { 0x6012 } else { 0x001b },
        0x2008,
        0x8bfc,
        0xaffa,
        9,
    ];
    ip[0x300..0x31a].copy_from_slice(&code.map(u16::to_le_bytes).concat());
    ip[0x320..0x324].copy_from_slice(&0xa05f6c04u32.to_le_bytes());
    ip[0x324..0x328].copy_from_slice(&0x0c008500u32.to_le_bytes());
    for (dst, word) in ip[0x500..].as_chunks_mut::<4>().0.iter_mut().zip(command) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("maple.chd");
    std::fs::write(&path, image).unwrap();
    TestHost::from_session(
        NativeSession::load(Load::path(&path)).unwrap(),
        VideoCount::default(),
        AudioCount::default(),
        Motor::default(),
    )
}

#[test]
fn guest_write_preserves_host_edits_from_the_same_field() {
    let mut host = maple(
        &[
            0x80000003, 0x0c008600, 0x0300010c, 0x02000000, 0x80000000, 42,
        ],
        true,
    );
    host.run_frames(1).unwrap();
    let mut card = host.save_ram().unwrap();
    assert_eq!(card[128 * 512], 42);
    card[128 * 512] = 0;
    *card.last_mut().unwrap() ^= 1;
    host.restore_save_ram(&card).unwrap();
    host.run_frames(1).unwrap();
    card[128 * 512] = 42;
    assert!(host.save_ram().unwrap() == card);
    assert!(host.av.requests.is_empty());
}

// A single 100 ms, full-strength pulse.
const PULSE: &[u32] = &[0x80000002, 0x0c008600, 0x0200020e, 0x10000, 0x000a0700];

#[test]
fn retry_rejected_start_and_stop_until_accepted() {
    let mut host = maple(PULSE, false);
    host.av.reject_next = true;
    host.run_frames(3).unwrap();
    assert_eq!(host.av.requests, [65535, 65535]);
    host.av.reject_next = true;
    host.run_frames(8).unwrap();
    assert_eq!(host.av.requests, [65535, 65535, 0, 0]);
}

#[test]
fn reset_and_restore_resubmit_even_unchanged_strength() {
    let mut host = maple(PULSE, false);
    host.run_frames(1).unwrap();
    let active = host.capture_state().unwrap();
    host.reset().unwrap();
    host.run_frames(1).unwrap();
    host.restore_state(&active).unwrap();
    host.run_frames(1).unwrap();
    assert_eq!(host.av.requests, [65535; 3]);
    host.run_frames(8).unwrap();
    let stopped = host.capture_state().unwrap();
    host.restore_state(&stopped).unwrap();
    host.run_frames(2).unwrap();
    assert_eq!(host.av.requests, [65535, 65535, 65535, 0, 0]);
}
