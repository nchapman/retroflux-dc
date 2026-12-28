//! The registers. Marks of the sound worker copy them many times in a field,
//! while hardly any change.
use crate::snapshot::Field;
use retroflux_state::{Reader, Result, Writer};
use std::ops::{Deref, Index, IndexMut};
use std::slice::SliceIndex;
use std::sync::atomic::{AtomicU64, Ordering};

const LENGTH: usize = 0x4000;
const BLOCK: usize = 256;

#[derive(Debug)]
pub(super) struct Regs {
    words: Box<[u16]>,
    /// The same block holds the same wherever it has the same version.
    versions: [u64; LENGTH / BLOCK],
    /// The version of blocks that are written now. No other copy has it: once
    /// one is taken, this is another.
    next: AtomicU64,
}

fn unused() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Regs {
    /// Copy the blocks that differ.
    pub fn copy_from(&mut self, from: &Self) {
        for (i, version) in self.versions.iter_mut().enumerate() {
            if *version != from.versions[i] {
                let block = i * BLOCK..(i + 1) * BLOCK;
                self.words[block.clone()].copy_from_slice(&from.words[block]);
                *version = from.versions[i];
            }
        }
        debug_assert!(self.words == from.words, "a write that has no version");
        from.next.store(unused(), Ordering::Relaxed);
    }

    /// All of them, for a change to the block that has this one, and no other.
    #[inline(always)]
    pub fn change(&mut self, index: usize) -> &mut [u16] {
        self.versions[index / BLOCK] = *self.next.get_mut();
        &mut self.words
    }
}

impl Default for Regs {
    fn default() -> Self {
        Self {
            words: vec![0; LENGTH].into(),
            versions: [0; _],
            next: unused().into(),
        }
    }
}

impl Clone for Regs {
    fn clone(&self) -> Self {
        let mut copy = Self::default();
        copy.copy_from(self);
        copy
    }
}

impl PartialEq for Regs {
    fn eq(&self, other: &Self) -> bool {
        self.words == other.words
    }
}

impl Deref for Regs {
    type Target = [u16];
    #[inline(always)]
    fn deref(&self) -> &[u16] {
        &self.words
    }
}

impl<I: SliceIndex<[u16]>> Index<I> for Regs {
    type Output = I::Output;
    #[inline(always)]
    fn index(&self, index: I) -> &I::Output {
        &self.words[index]
    }
}

impl IndexMut<usize> for Regs {
    #[inline(always)]
    fn index_mut(&mut self, index: usize) -> &mut u16 {
        &mut self.change(index)[index]
    }
}

impl Field for Regs {
    fn size(&self) -> usize {
        self.words.size()
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.words.save(w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        // Even if that fails halfway.
        self.versions = [*self.next.get_mut(); _];
        self.words.load(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_hold_the_same_whatever_was_written_between_them() {
        let mut regs = Regs::default();
        let mut copies: [Regs; 3] = Default::default();
        let mut random = 1_u32;
        let mut next = |below: usize| {
            random = random.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
            (random >> 8) as usize % below
        };
        for round in 0..2000 {
            for _ in 0..next(4) {
                regs[next(LENGTH)] = next(3) as u16;
            }
            let i = next(copies.len());
            match next(4) {
                // Go back.
                0 => regs.copy_from(&copies[i]),
                // Copies change too.
                1 => copies[i][next(LENGTH)] = next(3) as u16,
                2 => copies[i] = regs.clone(),
                _ => {
                    copies[i].copy_from(&regs);
                    assert!(copies[i] == regs, "{round}");
                }
            }
        }
    }
}
