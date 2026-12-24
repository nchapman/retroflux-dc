//! Image layout and sector conversion (Flycast core/imgread; see docs/gdrom.md).
use chd::{
    Chd,
    header::Header,
    map::{CompressionTypeLegacy, CompressionTypeV5, MapEntry},
    metadata::MetadataTag,
};
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::{Mutex, mpsc},
    thread,
};

const FRAME: usize = 2448;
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
    Chd(Box<Cache>),
}
/// The hunk being read, and the one after it already on its way. Hunks take
/// long enough to decompress to delay a frame, and most reads are sequential.
struct Cache {
    hunks: u32,
    index: Option<u32>,
    data: Vec<u8>,
    ahead: Option<u32>,
    spare: Vec<u8>,
    // Closing this ends the reader.
    requests: Option<mpsc::Sender<(u32, Vec<u8>)>>,
    replies: mpsc::Receiver<(io::Result<()>, Vec<u8>)>,
    reader: Option<thread::JoinHandle<()>>,
}
/// Decompresses hunks on its own thread.
struct Decoder {
    chd: Chd<BufReader<File>>,
    compressed: Vec<u8>,
}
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

impl Decoder {
    // The decoder follows self-references recursively. Resolve aliases here to
    // bound malformed chains and reuse the cache for deduplicated hunks.
    fn resolve(&self, mut index: u32) -> io::Result<u32> {
        for _ in 0..64 {
            let entry = self
                .chd
                .map()
                .get_entry(index as usize)
                .ok_or_else(|| invalid("CHD hunk outside map"))?;
            let target = match entry {
                MapEntry::LegacyEntry(e)
                    if matches!(
                        e.hunk_type().map_err(invalid)?,
                        CompressionTypeLegacy::SelfHunk
                    ) =>
                {
                    e.block_offset()
                }
                MapEntry::V5Compressed(e)
                    if matches!(
                        e.hunk_type().map_err(invalid)?,
                        CompressionTypeV5::CompressionSelf
                    ) =>
                {
                    e.block_offset()
                }
                _ => return Ok(index),
            };
            index = u32::try_from(target).map_err(invalid)?;
        }
        Err(invalid("cyclic or excessively deep CHD hunk reference"))
    }

    fn decode(&mut self, index: u32, data: &mut [u8]) -> io::Result<()> {
        let index = self.resolve(index)?;
        let written = self
            .chd
            .hunk(index)
            .map_err(invalid)?
            .read_hunk_in(&mut self.compressed, data)
            .map_err(invalid)?;
        if written != data.len() {
            return Err(invalid("short CHD hunk"));
        }
        Ok(())
    }
}

impl Cache {
    fn new(chd: Chd<BufReader<File>>, hunk_size: usize) -> io::Result<Self> {
        let hunks = chd.header().hunk_count();
        let mut decoder = Decoder {
            chd,
            compressed: Vec::new(),
        };
        let (requests, inbox) = mpsc::channel::<(u32, Vec<u8>)>();
        let (outbox, replies) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("dc-disc".into())
            .spawn(move || {
                for (index, mut data) in inbox {
                    let result = decoder.decode(index, &mut data);
                    if outbox.send((result, data)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            hunks,
            index: None,
            data: vec![0; hunk_size],
            ahead: None,
            spare: vec![0; hunk_size],
            requests: Some(requests),
            replies,
            reader: Some(reader),
        })
    }

    fn request(&mut self, index: u32) -> io::Result<()> {
        let data = std::mem::take(&mut self.spare);
        self.requests
            .as_ref()
            .and_then(|requests| requests.send((index, data)).ok())
            .ok_or_else(|| invalid("disc reader stopped"))?;
        self.ahead = Some(index);
        Ok(())
    }

    /// Wait for the requested hunk, leaving its bytes in `spare`.
    fn receive(&mut self) -> io::Result<()> {
        let Ok((result, data)) = self.replies.recv() else {
            if let Some(Err(panic)) = self.reader.take().map(thread::JoinHandle::join) {
                std::panic::resume_unwind(panic);
            }
            return Err(invalid("disc reader stopped"));
        };
        self.ahead = None;
        self.spare = data;
        result
    }

    fn load(&mut self, index: u32) -> io::Result<()> {
        if self.ahead.is_some_and(|ahead| ahead != index) {
            // Nobody asked for this hunk, so its failure is not an error yet.
            let _ = self.receive();
        }
        if self.ahead.is_none() {
            self.request(index)?;
        }
        self.receive()?;
        std::mem::swap(&mut self.data, &mut self.spare);
        self.index = Some(index);
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::MediaHunksDecoded, 1);
        if index + 1 < self.hunks {
            self.request(index + 1)?;
        }
        Ok(())
    }

    fn read(&mut self, frame: u64, out: &mut [u8]) -> io::Result<()> {
        let per_hunk = (self.data.len() / FRAME) as u64;
        let index = (frame / per_hunk) as u32;
        if self.index != Some(index) {
            self.load(index)?;
        }
        let offset = (frame % per_hunk) as usize * FRAME;
        out.copy_from_slice(&self.data[offset..offset + out.len()]);
        Ok(())
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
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
        // Bound geometry before allocating the hunk map and decoder workspaces.
        let mut reader = BufReader::new(file);
        // Include the image digest from the CHD header in the state identity.
        let mut identity = [0; 124];
        reader.read_exact(&mut identity)?;
        reader.rewind()?;
        let header = Header::try_read_header(&mut reader).map_err(invalid)?;
        let size = header.hunk_size() as usize;
        if size == 0
            || !size.is_multiple_of(FRAME)
            || size > 16 * 1024 * 1024
            || header.has_parent()
            || header.hunk_count() > 1_000_000
            || header.logical_bytes() > 2_000_000_000
        {
            return Err(invalid("unsupported CHD geometry or parent"));
        }
        reader.rewind()?;
        let mut chd = Chd::open(reader, None).map_err(invalid)?;
        let mut gd = (header.version() as u32) < 5;
        let mut tracks = Vec::new();
        let mut cursor = 150;
        let mut physical = 0;
        let mut last_pregap = 0;
        let refs = chd
            .metadata_refs()
            .take(257)
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)?;
        if refs.len() > 256 {
            return Err(invalid("too many CHD metadata entries"));
        }
        for entry in refs {
            let tag = entry.metatag().to_be_bytes();
            match &tag {
                b"CHGD" | b"CHGT" => gd = true,
                b"CHTR" | b"CHT2" => {}
                _ => continue,
            }
            let meta = entry.read(chd.inner()).map_err(invalid)?;
            let text = std::str::from_utf8(&meta.value)
                .map_err(invalid)?
                .trim_end_matches('\0');
            let field = |key: &str| {
                text.split_ascii_whitespace()
                    .find_map(|f| f.strip_prefix(key))
            };
            let id = number(field("TRACK:").unwrap_or_default())?;
            if id as usize != tracks.len() + 1 || id > 99 {
                return Err(invalid("unexpected CHD track number"));
            }
            let kind = field("TYPE:").unwrap_or_default();
            let sector_size = match kind {
                "MODE1" | "MODE1/2048" => 2048,
                "MODE2" | "MODE2/2336" => 2336,
                "AUDIO" | "MODE1_RAW" | "MODE1/2352" | "MODE2_RAW" | "MODE2/2352" | "CDI/2352" => {
                    2352
                }
                _ => return Err(invalid("unsupported CHD track encoding")),
            };
            let frames = number(field("FRAMES:").unwrap_or_default())?;
            let pad = number(field("PAD:").unwrap_or("0"))?;
            last_pregap = number(field("PREGAP:").unwrap_or("0"))?;
            let stored = if field("PGTYPE:").is_some_and(|s| s.starts_with('V')) {
                last_pregap
            } else {
                0
            };
            if stored >= frames || pad >= frames - stored {
                return Err(invalid("invalid CHD pregap or padding"));
            }
            let start_fad = add(cursor, last_pregap)?;
            cursor = add(start_fad, frames - stored)?;
            let offset = u64::from(add(physical, stored)?);
            physical = add(physical, frames.next_multiple_of(4))?;
            let audio = kind == "AUDIO";
            tracks.push(Track {
                number: id as u8,
                start_fad,
                end_fad: cursor - pad - 1,
                ctrl: if audio { 0 } else { 4 },
                sector_size,
                offset,
                swap: audio && &tag != b"CHGT",
            });
        }
        if tracks.is_empty() || (gd && tracks.len() < 3) {
            return Err(invalid("missing CHD tracks"));
        }
        if u64::from(physical) * FRAME as u64 > chd.header().logical_bytes() {
            return Err(invalid("CHD tracks exceed image size"));
        }
        let (format, second, lead_out) = if gd {
            (0x80, Some(3), GD_END)
        } else if tracks.len() > 1 && tracks.last().unwrap().is_data() {
            // MIL-CDs have no explicit session marker in the image.
            let gap = 11400 - last_pregap.min(150);
            let last = tracks.last_mut().unwrap();
            last.start_fad = add(last.start_fad, gap)?;
            last.end_fad = add(last.end_fad, gap)?;
            (0x20, Some(last.number), add(cursor, gap)?)
        } else if tracks.len() > 1 && tracks.iter().any(|t| t.is_data()) {
            (0x20, None, cursor)
        } else {
            (0x10, None, cursor)
        };
        let cache = Cache::new(chd, size)?;
        Ok(Self {
            tracks,
            format,
            second,
            lead_out,
            chd_id: Some(*blake3::hash(&identity).as_bytes()),
            source: Mutex::new(Source::Chd(Box::new(cache))),
        })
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
            Source::Chd(cache) => cache.read(t.offset + delta, raw)?,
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
