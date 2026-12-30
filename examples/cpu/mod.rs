use native_retroflux_dc::Dreamcast;

// Load, increment and store the same VRAM word in the branch slot.
pub const MEMORY: [u16; 8] = [0xd102, 0x6212, 0x7201, 0xaffc, 0x2122, 0x0009, 0, 0xa400];

pub fn program(words: &[u16]) -> Vec<u8> {
    words.iter().flat_map(|op| op.to_le_bytes()).collect()
}

pub fn store(dc: &Dreamcast) -> u32 {
    u32::from_le_bytes(dc.vram()[..4].try_into().unwrap())
}

pub fn check(dc: &Dreamcast, witness: &Dreamcast) {
    assert_eq!(dc.ticks(), witness.ticks());
    assert_eq!(dc.pc(), witness.pc());
    assert_eq!(dc.ram(), witness.ram());
    assert_eq!(dc.vram(), witness.vram());
}
