//! Compact, versioned, little-endian state for the whole board. No host handles,
//! paths or media are serialized. Frontends can pad outside this envelope.
use super::{Dreamcast, SLICE};
use crate::snapshot::{Field, invalid, record};
use retroflux_state::{Reader, Result, Writer};

const MAGIC: &[u8; 4] = b"RFDC";
const VERSION: u16 = 5;
const HEADER: usize = 4 + 2 + 32;
const DIGEST: usize = 32;

record!(Dreamcast {requested,ticks,next_slice,cpu,board} skip {program,content_id}
    check |d| d.ticks>=d.requested && d.ticks-d.requested<SLICE && d.next_slice.is_multiple_of(SLICE)
        && d.next_slice>d.ticks && d.next_slice-d.ticks<=SLICE => invalid("invalid scheduler phase"));

impl Dreamcast {
    /// Capture a state for the currently loaded program or disc.
    ///
    /// # Errors
    /// Reports an inconsistent device layout or a state too large for the SDK.
    pub fn save_state(&self) -> Result<Vec<u8>> {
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
        r.finish()?;
        *self = candidate;
        Ok(())
    }
}
