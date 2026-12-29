use super::{
    Attr, BTreeMap, Color, Material, Parser, Pass, Ta, Tracker, Triangle, U8_TO_F32, Vertex,
};
use crate::pvr::state::{load_vec, save_vec};
use crate::snapshot::{Field, invalid, record};
use retroflux_state::{Reader, Result, Writer};
use std::borrow::Cow;

fn valid_clip([x, y, u, v]: [u32; 4]) -> bool {
    x < 64 && y < 32 && u < 64 && v < 32
}

// Coordinates and UVs are raw guest floats, including possible NaN payloads.
record!(Attr { uv, color, offset });
record!(Vertex { x, y, z, attr });
record!(Material { pcw, isp, tsp, tcw, list, clip }
    check |m| m.list <= 4 && matches!(m.pcw >> 29, 4 | 5) && valid_clip(m.clip) => invalid("TA material"));
record!(Triangle {
    m,
    v,
    continues_strip
});

/// States hold fractions.
impl Field for Color {
    fn size(&self) -> usize {
        [0f32; 4].size()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.0.map(|n| U8_TO_F32[usize::from(n)]).save(w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let mut channels = [0f32; 4];
        channels.load(r)?;
        if !channels.iter().all(|v| (0.0..=1.0).contains(v)) {
            return Err(invalid("TA color"));
        }
        self.0 = channels.map(|n| (n * 255. + 0.5) as u8);
        Ok(())
    }
}

/// States hold geometry, whether or not it has been made.
impl Field for Ta {
    fn size(&self) -> usize {
        let ta = self.parsed();
        ta.contexts.size() + ta.current.size() + ta.pass.size() + ta.parser.size()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let ta = self.parsed();
        ta.contexts.save(w)?;
        ta.current.save(w)?;
        ta.pass.save(w)?;
        ta.parser.save(w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        *self = Self::default();
        self.contexts.load(r)?;
        self.current.load(r)?;
        self.pass.load(r)?;
        self.parser.load(r)?;
        self.tracker = Tracker::of(&self.parser);
        let unused = self.contexts.is_empty() && self.pass == 0;
        if self.pass >= (u32::MAX / 24) as usize || (self.current.is_none() && !unused) {
            return Err(invalid("TA context"));
        }
        Ok(())
    }
}

impl Ta {
    fn parsed(&self) -> Cow<'_, Self> {
        if self.is_parsed() {
            return Cow::Borrowed(self);
        }
        let mut ta = self.clone();
        ta.parse();
        Cow::Owned(ta)
    }
}

// Bound snapshot metadata to one context per 32-byte block of VRAM.
const MAX_CONTEXTS: usize = (8 << 20) / 32;
impl Field for BTreeMap<u32, Pass> {
    fn size(&self) -> usize {
        4 + self.values().map(|p| 4 + p.size()).sum::<usize>()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        if self.len() > MAX_CONTEXTS {
            return Err(invalid("TA context count"));
        }
        w.write(&(self.len() as u32))?;
        for (key, pass) in self {
            key.save(w)?;
            pass.save(w)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let count = r.read::<u32>()? as usize;
        if count > MAX_CONTEXTS {
            return Err(invalid("TA context count"));
        }
        self.clear();
        for _ in 0..count {
            let key = r.read::<u32>()?;
            if self.last_key_value().is_some_and(|(&last, _)| last >= key) {
                return Err(invalid("TA context order"));
            }
            let mut pass = Pass::default();
            pass.load(r)?;
            self.insert(key, pass);
        }
        Ok(())
    }
}

impl Field for Pass {
    fn size(&self) -> usize {
        self.bytes.size()
            + self.rewound.size()
            + self.autosort.size()
            + self.keep_z.size()
            + self.shared.size()
            + 4
            + self.triangles.len() * Triangle::default().size()
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let Self {
            bytes,
            rewound,
            autosort,
            keep_z,
            shared,
            triangles,
            raw: _, // Parsed by then.
            ahead: _,
            parser: _,
            lent: _,
        } = self;
        bytes.save(w)?;
        rewound.save(w)?;
        autosort.save(w)?;
        keep_z.save(w)?;
        shared.save(w)?;
        save_vec(triangles, w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.bytes.load(r)?;
        self.rewound.load(r)?;
        self.autosort.load(r)?;
        self.keep_z.load(r)?;
        self.shared.load(r)?;
        if self.bytes > 8 << 20 {
            return Err(invalid("TA pass bytes"));
        }
        // Each 32-byte vertex can emit one triangle; 64-byte sprites emit two.
        let mut triangles = Vec::new();
        load_vec(&mut triangles, 0..=self.bytes / 32, r)?;
        self.triangles = triangles.into();
        Ok(())
    }
}

impl Field for Parser {
    fn size(&self) -> usize {
        self.list.size()
            + self.header.size()
            + self.face.size()
            + self.odd.size()
            + self.continues_strip.size()
            + self.clip.size()
            + 4
            + self.partial.len()
            + 4
            + Vertex::slice_size(&self.strip)
    }

    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        let Self {
            list,
            header,
            face,
            odd,
            continues_strip,
            clip,
            partial,
            strip,
        } = self;
        list.save(w)?;
        header.save(w)?;
        face.save(w)?;
        odd.save(w)?;
        continues_strip.save(w)?;
        clip.save(w)?;
        save_vec(partial, w)?;
        save_vec(strip, w)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.list.load(r)?;
        self.header.load(r)?;
        self.face.load(r)?;
        self.odd.load(r)?;
        self.continues_strip.load(r)?;
        self.clip.load(r)?;
        load_vec(&mut self.partial, 0..=63, r)?;
        load_vec(&mut self.strip, 0..=2, r)?;
        if !valid_clip(self.clip)
            || (self.continues_strip
                && self.strip.len() != 2
                && self.header.is_none_or(|m| m.list & 1 == 0))
            || self.list.is_some_and(|n| n > 7)
            || self.header.map(|m| m.list) != self.list.filter(|&n| n <= 4)
            || (!self.strip.is_empty()
                && !self
                    .header
                    .is_some_and(|m| m.list & 1 == 0 && m.pcw >> 29 == 4))
        {
            return Err(invalid("TA strip"));
        }
        if self.partial.len() >= 32
            && let Some(&word) = self.partial.first_chunk()
            && !self.needs_more(u32::from_le_bytes(word))
        {
            return Err(invalid("TA packet length"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(value: &impl Field) -> Vec<u8> {
        let mut bytes = vec![0; value.size()];
        let mut writer = Writer::new(&mut bytes[..]);
        value.save(&mut writer).unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn rejects_duplicate_or_oversized_contexts() {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        for _ in 0..2 {
            bytes.extend(1u32.to_le_bytes());
            bytes.extend(encode(&Pass::default()));
        }
        let mut contexts = BTreeMap::<u32, Pass>::new();
        assert!(contexts.load(&mut Reader::new(&bytes[..])).is_err());
        assert!(
            contexts
                .load(&mut Reader::new(&u32::MAX.to_le_bytes()[..]))
                .is_err()
        );
    }

    #[test]
    fn rejects_truncated_geometry_before_allocating_and_impossible_partial_packets() {
        let mut bytes = encode(&Pass {
            bytes: 8 << 20,
            ..Pass::default()
        });
        let offset = bytes.len() - 4;
        bytes[offset..].copy_from_slice(&(1u32 << 18).to_le_bytes());
        let mut pass = Pass::default();
        assert!(pass.load(&mut Reader::new(&bytes[..])).is_err());
        assert_eq!(pass.triangles.capacity(), 0);
        for len in [32, 64] {
            let bytes = encode(&Parser {
                partial: vec![0; len],
                ..Parser::default()
            });
            assert!(
                Parser::default()
                    .load(&mut Reader::new(&bytes[..]))
                    .is_err()
            );
        }
    }
}
