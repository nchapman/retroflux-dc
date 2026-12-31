//! Compact, versioned, little-endian state for the whole board. No host handles,
//! paths or media are serialized. Frontends can pad outside this envelope.
use super::{Dreamcast, SLICE};
use crate::snapshot::{Field, invalid, record};
use retroflux_state::{Reader, Result, Writer};

#[test]
fn restore_replaces_decoded_code() {
    use crate::sh4::Bus;
    // MOVA +20,R0; ADD #1,R1; MOV.L R1,@R0; BRA to the ADD; NOP.
    let words = [0xc704u16, 0x7101, 0x2012, 0xaffc, 9];
    let program: Vec<u8> = words.iter().flat_map(|op| op.to_le_bytes()).collect();
    let mut dc = Dreamcast::from_program(&program).unwrap();
    let count = |dc: &mut Dreamcast| {
        dc.run_cycles(1000).unwrap();
        dc.board.read32(super::ENTRY + 20).unwrap()
    };
    let state = dc.save_state().unwrap();
    dc.board.write16(super::ENTRY + 2, 0x7102).unwrap();
    let doubled = count(&mut dc);
    dc.restore_state(&state).unwrap();
    let restored = count(&mut dc);
    assert!(restored > 100);
    assert_eq!(restored * 2, doubled);
}

#[test]
fn restore_drains_caches_that_an_older_version_saved() {
    let mut dc = Dreamcast::from_program(&[9, 0]).unwrap();
    dc.board.set_cache_line(0, 0x0c10_0003, [7; 32]);
    let state = dc.save_state().unwrap();
    assert_eq!(dc.ram()[0x10_0000], 0);
    let mut restored = Dreamcast::from_program(&[9, 0]).unwrap();
    restored.restore_state(&state).unwrap();
    assert_eq!(restored.ram()[0x10_0000..0x10_0020], [7; 32]);
    // A second trip must not write the same line again.
    let again = restored.save_state().unwrap();
    assert_eq!(again.len(), state.len());
    use crate::sh4::Bus;
    restored.board.write32(0x8c10_0000, 1).unwrap();
    let state = restored.save_state().unwrap();
    restored.restore_state(&state).unwrap();
    assert_eq!(restored.ram()[0x10_0000], 1);
}

const MAGIC: &[u8; 4] = b"RFDC";
const VERSION: u16 = 12;
const HEADER: usize = 4 + 2 + 32;
const DIGEST: usize = 32;

record!(Dreamcast {requested,ticks,next_slice,cpu,board} skip {program,content_id,blocks,decodes,engine,probes,failed, #[cfg(feature = "timing-controls")] sh4_cost}
    check |d| d.ticks>=d.requested && d.ticks-d.requested<=SLICE && d.next_slice.is_multiple_of(SLICE)
        && (SLICE..=u64::MAX / 2).contains(&d.next_slice)
        && d.next_slice>=d.ticks && d.next_slice-d.ticks<=SLICE => invalid("invalid scheduler phase"));

impl Dreamcast {
    /// Use the one that `other` has, without its code.
    fn keep_compiler(&mut self, other: &mut Self) {
        self.engine = std::mem::take(&mut other.engine);
        if let super::Engine::Recompiler(Some(recompiler)) = &mut self.engine {
            recompiler.clear(&mut self.board);
        }
    }

    fn check_usable(&self) -> Result<()> {
        if self.failed {
            return Err(invalid("execution panicked earlier; reset the machine"));
        }
        Ok(())
    }

    /// Capture a state for the currently loaded program or disc.
    ///
    /// # Errors
    /// Reports an inconsistent device layout or a state too large for the SDK.
    pub fn save_state(&self) -> Result<Vec<u8>> {
        self.check_usable()?;
        let size = HEADER + self.size() + DIGEST;
        if size > 64 * 1024 * 1024 {
            return Err(invalid("state exceeds SDK limit"));
        }
        let mut bytes = vec![0; size];
        let (payload, digest) = bytes.split_at_mut(size - DIGEST);
        let mut w = Writer::new(&mut *payload);
        w.bytes(MAGIC)?;
        w.version(VERSION)?;
        w.bytes(&self.content_id)?;
        self.save(&mut w)?;
        w.finish()?;
        digest.copy_from_slice(blake3::hash(payload).as_bytes());
        Ok(bytes)
    }

    /// Restore a complete checkpoint, leaving this machine untouched on error.
    ///
    /// # Errors
    /// Rejects damage, a different content identity or version, and invalid fields.
    pub fn restore_state(&mut self, bytes: &[u8]) -> Result<()> {
        self.check_usable()?;
        if !(HEADER + DIGEST..=64 * 1024 * 1024).contains(&bytes.len()) {
            return Err(invalid("invalid state length"));
        }
        let (payload, digest) = bytes.split_at(bytes.len() - DIGEST);
        let mut r = Reader::new(payload);
        if r.bytes(4)? != MAGIC {
            return Err(invalid("not a Dreamcast state"));
        }
        r.version(VERSION)?;
        if r.bytes(32)? != self.content_id {
            return Err(invalid("different content"));
        }
        if digest != blake3::hash(payload).as_bytes() {
            return Err(invalid("corrupt checkpoint"));
        }
        let mut candidate = self.clone();
        candidate.load(&mut r)?;
        candidate.board.drain_restored_caches();
        r.finish()?;
        #[cfg(feature = "timing-controls")]
        candidate.inherit_clocks(self);
        candidate.keep_compiler(self);
        *self = candidate;
        Ok(())
    }
}
