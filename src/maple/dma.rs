mod state;

use super::Maple;

const HZ: u64 = 200_000_000;
const RAM_SIZE: usize = 16 << 20;
const ADDRESS: u32 = 0x1fff_ffe0;

#[derive(Clone, Default)]
pub(super) struct Pending {
    pub(super) bytes: Vec<u8>,
    // (physical destination, exclusive end in bytes), in bus order.
    writes: Vec<(u32, usize)>,
}

fn offset(addr: u32) -> Option<usize> {
    (0x0c00_0000..0x1000_0000)
        .contains(&addr)
        .then_some(addr as usize & (RAM_SIZE - 1))
}

fn swap_words(data: &mut [u8]) {
    for word in data.as_chunks_mut::<4>().0 {
        word.reverse();
    }
}

fn word(ram: &[u8], addr: u32) -> Option<u32> {
    let start = offset(addr)?;
    Some(u32::from_le_bytes(
        ram.get(start..start + 4)?.try_into().ok()?,
    ))
}

impl Maple {
    /// Consume an MDSTAR table now, with MMSEL == 0 selecting word swap.
    /// Return SH-4 cycles until completion, or None to stop without an IRQ.
    pub(crate) fn start_dma(&mut self, ram: &[u8], addr: u32, swap: bool) -> Option<u32> {
        let cycles = self.parse(ram, addr & ADDRESS, swap);
        if cycles.is_none() {
            self.abort_dma();
        }
        cycles
    }

    fn parse(&mut self, ram: &[u8], mut addr: u32, swap: bool) -> Option<u32> {
        let mut sent = 0u64;
        let mut received = 0u64;
        let mut scratch = [0; 1024];
        // A list that runs for an entire RAM mirror cannot find a new terminator.
        let limit = addr + RAM_SIZE as u32;
        while addr < limit {
            let header = word(ram, addr)?;
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::MapleDescriptors, 1);
            addr += 4;
            let bus = (header >> 16) & 3;
            match (header >> 8) & 7 {
                0 => {
                    let dest = word(ram, addr)? & ADDRESS;
                    addr += 4;
                    // The DMA descriptor, not the embedded header, frames the payload.
                    let len = ((header & 255) + 1) as usize * 4;
                    let start = offset(addr)?;
                    let data = if swap || start + len > RAM_SIZE {
                        let buf = &mut scratch[..len];
                        for (i, w) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            w.copy_from_slice(&word(ram, addr + i as u32 * 4)?.to_le_bytes());
                        }
                        if swap {
                            swap_words(buf);
                        }
                        &buf[..]
                    } else {
                        ram.get(start..start + len)?
                    };
                    let before = self.pending.bytes.len();
                    if self.respond(bus, data) {
                        sent += len as u64 + 3;
                        received += (self.pending.bytes.len() - before) as u64 + 3;
                    }
                    if swap {
                        swap_words(&mut self.pending.bytes[before..]);
                    }
                    // Bound staging even on adversarial lists of repeated block reads.
                    if self.pending.bytes.len() > RAM_SIZE {
                        return None;
                    }
                    self.pending.writes.push((dest, self.pending.bytes.len()));
                    addr += len as u32;
                }
                2 if bus == 0 => sent += 1, // Occupy permission; no light gun on A.
                3 => sent += 1,
                _ => {} // cancel, NOP and reserved patterns
            }
            if header >> 31 != 0 {
                return Some((sent * HZ / 250_000 + received * HZ / 92_500).min(HZ) as u32);
            }
        }
        None
    }

    /// The physical address and length of each reply that `finish_dma` will
    /// publish.
    pub(crate) fn replies(&self) -> impl Iterator<Item = (u32, u32)> {
        let writes = &self.pending.writes;
        let starts = std::iter::once(0).chain(writes.iter().map(|w| w.1));
        writes
            .iter()
            .zip(starts)
            .map(|(&(addr, end), start)| (addr, (end - start) as u32))
    }

    /// Publish in order. True requests MAPLE_OVERRUN before the normal DMA IRQ.
    pub(crate) fn finish_dma(&mut self, ram: &mut [u8]) -> bool {
        let mut overrun = false;
        let mut start = 0;
        for &(addr, end) in &self.pending.writes {
            let data = &self.pending.bytes[start..end];
            start = end;
            let Some(pos) = offset(addr) else {
                overrun = true;
                continue;
            };
            let split = data.len().min(RAM_SIZE - pos);
            if pos + split > ram.len() {
                overrun = true;
                continue;
            }
            ram[pos..pos + split].copy_from_slice(&data[..split]);
            ram[..data.len() - split].copy_from_slice(&data[split..]);
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::DmaMapleBytes, data.len() as u64);
        }
        self.abort_dma();
        overrun
    }

    /// MDEN clear at the deadline, or board reset. Device writes already happened.
    pub(crate) fn abort_dma(&mut self) {
        self.pending.writes.clear();
        self.pending.bytes.clear();
    }
}
