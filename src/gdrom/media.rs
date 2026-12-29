//! Image layout and sector conversion (Flycast core/imgread; see docs/gdrom.md).
use retroflux_disc::Chd;
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::Mutex,
};

const GD_END: u32 = 549300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Track {
    pub(crate) number: u8,
    pub(crate) start_fad: u32,
    pub(crate) end_fad: u32,
    pub(crate) ctrl: u8,
    pub(crate) sector_size: usize,
    // Bytes for raw files, padded physical frames for CHD.
    offset: u64,
    swap: bool,
}
impl Track {
    pub(crate) fn is_data(self) -> bool {
        self.ctrl & 4 != 0
    }
}

pub(super) struct Disc {
    pub tracks: Vec<Track>,
    pub format: u8,
    pub lead_out: u32,
    second: Option<u8>,
    pub chd_id: Option<[u8; 32]>,
    source: Mutex<Source>,
}
enum Source {
    Raw(Vec<File>),
    Chd(Box<Chd<BufReader<File>>>),
}
/// Hunks to read ahead. Games fetch long streams a few sectors at a time, and
/// the BIOS copies several hunks at once: more than one is needed at a time.
const AHEAD: u32 = 8;

fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}
fn number(text: &str) -> io::Result<u32> {
    text.parse()
        .map_err(|_| invalid("invalid disc layout number"))
}
fn add(a: u32, b: u32) -> io::Result<u32> {
    a.checked_add(b)
        .filter(|&n| n <= 0xff_ffff)
        .ok_or_else(|| invalid("disc address outside FAD range"))
}

impl Disc {
    pub fn open(path: &Path) -> io::Result<Self> {
        let extension = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        match extension.to_ascii_lowercase().as_str() {
            "chd" => Self::chd(File::open(path)?),
            "gdi" => Self::gdi(path),
            "iso" => {
                let file = File::open(path)?;
                let count = raw_frames(&file, 0, 2048)?;
                let lead_out = add(150, count)?;
                Ok(Self {
                    tracks: vec![Track {
                        number: 1,
                        start_fad: 150,
                        end_fad: lead_out - 1,
                        sector_size: 2048,
                        ctrl: 4,
                        offset: 0,
                        swap: false,
                    }],
                    format: 0x10,
                    lead_out,
                    second: None,
                    chd_id: None,
                    source: Mutex::new(Source::Raw(vec![file])),
                })
            }
            _ => Err(invalid("expected a CHD, GDI or ISO image")),
        }
    }
    fn gdi(path: &Path) -> io::Result<Self> {
        let base = path
            .canonicalize()?
            .parent()
            .ok_or_else(|| invalid("no GDI parent"))?
            .to_owned();
        let mut text = String::new();
        File::open(path)?.take(16384).read_to_string(&mut text)?;
        if text.len() == 16384 {
            return Err(invalid("oversized GDI"));
        }
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let count = number(lines.next().unwrap_or_default())?;
        if !(3..=99).contains(&count) {
            return Err(invalid("invalid GDI track count"));
        }
        let mut tracks = Vec::new();
        let mut files = Vec::new();
        for index in 1..=count {
            let mut fields = lines.next().unwrap_or_default();
            let mut next = || {
                let (word, rest) = fields
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| invalid("short GDI track"))?;
                fields = rest.trim_start();
                number(word)
            };
            let id = next()?;
            let start_fad = add(next()?, 150)?;
            let ctrl = next()?;
            let sector_size = next()? as usize;
            if id != index
                || !matches!(ctrl, 0 | 4)
                || !matches!(sector_size, 2048 | 2352)
                || (id <= 3 && ctrl != if id == 2 { 0 } else { 4 })
                || (id == 3 && start_fad != 45150)
                || tracks
                    .last()
                    .is_some_and(|t: &Track| t.start_fad >= start_fad)
            {
                return Err(invalid("invalid GDI track layout"));
            }
            let (name, off) = fields
                .rsplit_once(char::is_whitespace)
                .ok_or_else(|| invalid("missing GDI file offset"))?;
            let name = name.trim().trim_matches('"');
            let offset = u64::from(number(off)?);
            let file_path = base.join(name).canonicalize()?;
            if !file_path.starts_with(&base) {
                return Err(invalid("GDI track outside image directory"));
            }
            let file = File::open(file_path)?;
            let end_fad = add(start_fad, raw_frames(&file, offset, sector_size)?)? - 1;
            tracks.push(Track {
                number: id as u8,
                start_fad,
                end_fad,
                ctrl: ctrl as u8,
                sector_size,
                offset,
                swap: false,
            });
            files.push(file);
        }
        if lines.next().is_some() {
            return Err(invalid("extra GDI tracks"));
        }
        Ok(Self {
            tracks,
            format: 0x80,
            lead_out: GD_END,
            second: Some(3),
            chd_id: None,
            source: Mutex::new(Source::Raw(files)),
        })
    }
    pub(super) fn chd(file: File) -> io::Result<Self> {
        let chd = Chd::from_reader(BufReader::new(file))?;
        let last_record = chd
            .tracks()
            .last()
            .ok_or_else(|| invalid("missing CHD tracks"))?;
        // Require the final four-frame alignment as well as playable data.
        if last_record.next_offset() > chd.header().frames {
            return Err(invalid("CHD tracks exceed image size"));
        }
        let mut gd = chd.header().version < 5;
        let mut tracks = Vec::with_capacity(chd.tracks().len());
        let mut cursor = 150;
        for track in chd.tracks() {
            gd |= matches!(&track.tag, b"CHGD" | b"CHGT");
            let sector_size = match track.kind.as_str() {
                "MODE1" | "MODE1/2048" => 2048,
                "MODE2" | "MODE2/2336" => 2336,
                "AUDIO" | "MODE1_RAW" | "MODE1/2352" | "MODE2_RAW" | "MODE2/2352" | "CDI/2352" => {
                    2352
                }
                _ => return Err(invalid("unsupported CHD track encoding")),
            };
            // Both kinds of pregap advance the FAD. PAD is hidden but
            // advances the next track; POSTGAP and stored subcode are ignored.
            let start_fad = add(cursor, track.pregap.frames)?;
            let end = add(start_fad, track.sectors())?;
            cursor = add(end, track.pad)?;
            let audio = track.kind == "AUDIO";
            tracks.push(Track {
                number: track.number,
                start_fad,
                end_fad: end - 1,
                ctrl: if audio { 0 } else { 4 },
                sector_size,
                offset: u64::from(track.data_start()),
                swap: audio && &track.tag != b"CHGT",
            });
        }
        if gd && tracks.len() < 3 {
            return Err(invalid("missing CHD tracks"));
        }
        let (format, second, lead_out) = if gd {
            (0x80, Some(3), GD_END)
        } else if tracks.len() > 1 && tracks.last().unwrap().is_data() {
            // MIL-CDs have no explicit session marker in the image.
            let gap = 11400 - last_record.pregap.frames.min(150);
            let last = tracks.last_mut().unwrap();
            last.start_fad = add(last.start_fad, gap)?;
            last.end_fad = add(last.end_fad, gap)?;
            (0x20, Some(last.number), add(cursor, gap)?)
        } else if tracks.len() > 1 && tracks.iter().any(|t| t.is_data()) {
            (0x20, None, cursor)
        } else {
            (0x10, None, cursor)
        };
        Ok(Self {
            tracks,
            format,
            second,
            lead_out,
            // State keys predate the shared sampled disc identity.
            chd_id: Some(*blake3::hash(&chd.header().prefix).as_bytes()),
            source: Mutex::new(Source::Chd(Box::new(chd))),
        })
    }
    /// Let the reader get ahead of the guest until `end_field`. Machines that
    /// share the disc may stop each other early, which costs only time.
    pub fn begin_field(&self) {
        if let Ok(mut source) = self.source.lock()
            && let Source::Chd(cache) = &mut *source
        {
            // If the reader is gone, the next read of the guest finds out.
            let _ = cache.read_ahead(AHEAD);
        }
    }
    /// Leave nothing running.
    pub fn end_field(&self) {
        if let Ok(mut source) = self.source.lock()
            && let Source::Chd(cache) = &mut *source
        {
            let _ = cache.rest();
            #[cfg(feature = "timeline")]
            crate::timeline::disc_wait(cache.take_wait());
        }
    }
    pub fn session(&self, index: u8) -> (u8, u32) {
        let number = match index {
            0 => return (1 + u8::from(self.second.is_some()), self.lead_out),
            1 => 1,
            2 => self.second.unwrap_or(0),
            _ => 0,
        };
        if number == 0 {
            (0, 0)
        } else {
            (number, self.tracks[number as usize - 1].start_fad)
        }
    }
    pub fn toc(&self, high: bool) -> [u8; 408] {
        let mut toc = [0xff; 408];
        let gd = self.format == 0x80;
        if high && !gd {
            return toc;
        }
        let first = if high { 2 } else { 0 };
        let last = if gd && !high {
            1
        } else {
            self.tracks.len() - 1
        };
        let mut put = |slot: usize, ctrl: u8, value: u32| {
            let mut bytes = value.to_be_bytes();
            bytes[0] = ctrl << 4 | 1;
            toc[slot * 4..slot * 4 + 4].copy_from_slice(&bytes);
        };
        for track in &self.tracks[first..=last] {
            put(track.number as usize - 1, track.ctrl, track.start_fad);
        }
        for (slot, i) in [(99, first), (100, last)] {
            put(slot, self.tracks[i].ctrl, ((i + 1) as u32) << 16);
        }
        let end = if gd && !high {
            self.tracks[1].end_fad + 1
        } else {
            self.lead_out
        };
        put(101, if gd { 4 } else { 0 }, end);
        toc
    }
    pub fn track(&self, fad: u32) -> Option<Track> {
        self.tracks
            .iter()
            .rev()
            .find(|t| (t.start_fad..=t.end_fad).contains(&fad))
            .copied()
    }
    pub fn sector(&self, fad: u32, out: &mut [u8]) -> io::Result<()> {
        let t = self
            .track(fad)
            .ok_or_else(|| invalid(format!("unmapped FAD {fad}")))?;
        self.track_sector(t, fad, out)
    }
    pub fn track_sector(&self, t: Track, fad: u32, out: &mut [u8]) -> io::Result<()> {
        let delta = u64::from(fad - t.start_fad);
        let mut storage = [0; 2352];
        let raw = &mut storage[..t.sector_size];
        match &mut *self
            .source
            .lock()
            .map_err(|_| invalid("disc lock poisoned"))?
        {
            Source::Raw(files) => {
                let file = &mut files[t.number as usize - 1];
                file.seek(SeekFrom::Start(t.offset + delta * t.sector_size as u64))?;
                file.read_exact(raw)?;
            }
            Source::Chd(cache) => {
                let frame = u32::try_from(t.offset + delta).map_err(invalid)?;
                #[cfg(feature = "profile")]
                let before = cache.fills();
                let result = cache
                    .frame(frame)
                    .map(|bytes| raw.copy_from_slice(&bytes[..t.sector_size]));
                #[cfg(feature = "timeline")]
                crate::timeline::disc_wait(cache.take_wait());
                result?;
                #[cfg(feature = "profile")]
                if cache.fills() != before {
                    crate::profile::add(crate::profile::Counter::MediaHunksDecoded, 1);
                }
            }
        }
        if t.swap {
            for pair in raw.as_chunks_mut::<2>().0 {
                pair.swap(0, 1);
            }
        }
        let start = match (raw.len(), out.len()) {
            (a, b) if a == b => 0,
            (2352, 2048) => {
                if raw[15] == 1 {
                    16
                } else {
                    24
                }
            }
            (2336, 2048) => 8,
            (2352, 2340 | 2336 | 2328) => 2352 - out.len(),
            (2048, 2352) => 0,
            _ => return Err(invalid("unsupported sector conversion")),
        };
        out.copy_from_slice(&storage[start..start + out.len()]);
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::MediaSectorsRead, 1);
        Ok(())
    }
}
fn raw_frames(file: &File, offset: u64, size: usize) -> io::Result<u32> {
    let info = file.metadata()?;
    let bytes = info.len().saturating_sub(offset);
    if !info.is_file() || bytes == 0 || !bytes.is_multiple_of(size as u64) {
        return Err(invalid("empty or partial raw track"));
    }
    u32::try_from(bytes / size as u64).map_err(invalid)
}
