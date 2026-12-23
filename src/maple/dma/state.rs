use super::{ADDRESS, Pending, RAM_SIZE};
use crate::snapshot::{Field, invalid};
use retroflux_state::{Reader, Result, Writer};

impl Field for Pending {
    fn size(&self) -> usize {
        8 + self.bytes.len() + self.writes.len() * (0u32, 0usize).size()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let Self { bytes, writes } = self;
        w.write(&(bytes.len() as u32))?;
        w.bytes(bytes)?;
        w.write(&(writes.len() as u32))?;
        for entry in writes {
            entry.save(w)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let len = r.read::<u32>()? as usize;
        if len > RAM_SIZE || !len.is_multiple_of(4) {
            return Err(invalid("Maple staged byte count"));
        }
        let bytes = r.bytes(len)?;
        let count = r.read::<u32>()? as usize;
        // Even a timeout stages one word. Do not reserve from an untrusted
        // count: grow the list only as complete entries pass validation.
        if count > len / 4 {
            return Err(invalid("Maple staged write count"));
        }
        self.writes.clear();
        let mut start = 0;
        for _ in 0..count {
            let mut entry = (0u32, 0usize);
            entry.load(r)?;
            let (addr, end) = entry;
            // Destinations outside RAM are legal: finish_dma reports overrun.
            if addr & !ADDRESS != 0
                || end <= start
                || end > len
                || !end.is_multiple_of(4)
                || end - start > 1024
            {
                return Err(invalid("Maple staged write range"));
            }
            self.writes.push(entry);
            start = end;
        }
        if start != len {
            return Err(invalid("unclaimed Maple reply bytes"));
        }
        self.bytes = bytes.to_vec();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_and_inconsistent_reply_lists() {
        for (addr, end) in [(0, 0), (0, 2), (0, 4), (0, 12), (1, 8), (0, usize::MAX)] {
            let pending = Pending {
                bytes: vec![0; 8],
                writes: vec![(addr, end)],
            };
            let mut bytes = vec![0; pending.size()];
            pending
                .save(&mut Writer::new(bytes.as_mut_slice()))
                .unwrap();
            assert!(
                Pending::default()
                    .load(&mut Reader::new(bytes.as_slice()))
                    .is_err()
            );
        }
        for words in [vec![u32::MAX], vec![0, u32::MAX], vec![4, 0, 1]] {
            let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            assert!(
                Pending::default()
                    .load(&mut Reader::new(bytes.as_slice()))
                    .is_err()
            );
        }
    }
}
