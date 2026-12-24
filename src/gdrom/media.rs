//! Image layout and sector conversion (Flycast core/imgread; see docs/gdrom.md).
use crate::timeline::{Span, span};
use chd::{
    Chd,
    header::Header,
    map::{CompressionTypeLegacy, CompressionTypeV5, MapEntry},
    metadata::MetadataTag,
};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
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
/// Hunks to read ahead. Games fetch long streams a few sectors at a time, and
/// the BIOS copies several hunks at once: more than one is needed at a time.
const AHEAD: u32 = 8;

/// The hunk being read, and those after it, which a thread decompresses while
/// a field runs. The guest cannot tell which of them are ready.
struct Cache {
    hunks: u32,
    index: Option<u32>,
    data: Vec<u8>,
    /// Decompressed but not read yet, in order. Those `asked` for follow.
    ready: VecDeque<(u32, io::Result<()>, Vec<u8>)>,
    asked: VecDeque<u32>,
    spare: Vec<Vec<u8>>,
    /// Whether hunks may be asked for before the guest reads them.
    ahead: bool,
    /// Tells the reader to hand back what is left without decompressing it.
    skip: Arc<AtomicBool>,
    // Closing this ends the reader.
    requests: Option<mpsc::Sender<(u32, Vec<u8>)>>,
    replies: mpsc::Receiver<Reply>,
    reader: Option<thread::JoinHandle<()>>,
}
/// How it went, unless the hunk was skipped, and the buffer.
type Reply = (Option<io::Result<()>>, Vec<u8>);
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
    fn new(
        hunks: u32,
        hunk_size: usize,
        mut decode: impl FnMut(u32, &mut [u8]) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, inbox) = mpsc::channel::<(u32, Vec<u8>)>();
        let (outbox, replies) = mpsc::channel();
        let skip = Arc::new(AtomicBool::new(false));
        let skips = Arc::clone(&skip);
        let reader = thread::Builder::new()
            .name("dc-disc".into())
            .spawn(move || {
                for (index, mut data) in inbox {
                    let result = (!skips.load(Ordering::Relaxed)).then(|| {
                        let _span = span(Span::Disc);
                        // Every machine with this disc needs the thread, so a
                        // hunk that breaks the decoder is only unreadable.
                        catch_unwind(AssertUnwindSafe(|| decode(index, &mut data)))
                            .unwrap_or_else(|_| Err(invalid("CHD decoder panicked")))
                    });
                    if outbox.send((result, data)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            hunks,
            index: None,
            data: vec![0; hunk_size],
            ready: VecDeque::new(),
            asked: VecDeque::new(),
            spare: Vec::new(),
            ahead: false,
            skip,
            requests: Some(requests),
            replies,
            reader: Some(reader),
        })
    }

    fn ask(&mut self, index: u32) -> io::Result<()> {
        let size = self.data.len();
        let data = self.spare.pop().unwrap_or_else(|| vec![0; size]);
        self.requests
            .as_ref()
            .and_then(|requests| requests.send((index, data)).ok())
            .ok_or_else(|| invalid("disc reader stopped"))?;
        self.asked.push_back(index);
        Ok(())
    }

    /// Wait for the first hunk asked for to become `ready`, or `spare` if it
    /// was skipped.
    fn receive(&mut self) -> io::Result<()> {
        let Ok((result, data)) = self.replies.recv() else {
            self.asked.clear();
            return Err(invalid("disc reader stopped"));
        };
        let index = self.asked.pop_front().expect("one reply for each request");
        match result {
            Some(result) => self.ready.push_back((index, result, data)),
            None => self.spare.push(data),
        }
        Ok(())
    }

    /// Stop reading ahead. Waits for one hunk at most and keeps what is ready.
    fn rest(&mut self) {
        self.ahead = false;
        self.skip.store(true, Ordering::Relaxed);
        let _span = (!self.asked.is_empty()).then(|| span(Span::WaitDisc));
        while !self.asked.is_empty() && self.receive().is_ok() {}
        self.skip.store(false, Ordering::Relaxed);
    }

    /// Read ahead from here until told to `rest`.
    fn read_ahead(&mut self) -> io::Result<()> {
        self.ahead = true;
        let Some(index) = self.index else {
            return Ok(());
        };
        let last = self.ready.back().map(|(index, ..)| *index);
        let next = self.asked.back().copied().or(last).unwrap_or(index) + 1;
        for index in next..(index + 1 + AHEAD).min(self.hunks) {
            self.ask(index)?;
        }
        Ok(())
    }

    fn load(&mut self, index: u32) -> io::Result<()> {
        if !self.asked.contains(&index) && !self.ready.iter().any(|(i, ..)| *i == index) {
            let ahead = self.ahead;
            self.rest();
            self.ahead = ahead;
            let unread = self.ready.drain(..).map(|(.., data)| data);
            self.spare.extend(unread);
            self.ask(index)?;
        }
        loop {
            let Some((i, result, data)) = self.ready.pop_front() else {
                let _span = span(Span::WaitDisc);
                self.receive()?;
                continue;
            };
            if i != index {
                // Nobody read this hunk, so its failure is not an error.
                self.spare.push(data);
            } else if let Err(e) = result {
                self.spare.push(data);
                return Err(e);
            } else {
                self.spare.push(std::mem::replace(&mut self.data, data));
                break;
            }
        }
        self.index = Some(index);
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::MediaHunksDecoded, 1);
        if self.ahead {
            self.read_ahead()?;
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
        let hunks = chd.header().hunk_count();
        let mut decoder = Decoder {
            chd,
            compressed: Vec::new(),
        };
        let cache = Cache::new(hunks, size, move |index, data| decoder.decode(index, data))?;
        Ok(Self {
            tracks,
            format,
            second,
            lead_out,
            chd_id: Some(*blake3::hash(&identity).as_bytes()),
            source: Mutex::new(Source::Chd(Box::new(cache))),
        })
    }
    /// Let the reader get ahead of the guest until `end_field`. Machines that
    /// share the disc may stop each other early, which costs only time.
    pub fn begin_field(&self) {
        if let Ok(mut source) = self.source.lock()
            && let Source::Chd(cache) = &mut *source
        {
            // If the reader is gone, the next read of the guest finds out.
            let _ = cache.read_ahead();
        }
    }
    /// Leave nothing running.
    pub fn end_field(&self) {
        if let Ok(mut source) = self.source.lock()
            && let Source::Chd(cache) = &mut *source
        {
            cache.rest();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Eight bytes to a hunk, each its number. Counts those decoded.
    fn numbered(hunks: u32, broken: u32) -> (Cache, Arc<std::sync::atomic::AtomicU32>) {
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let decoded = Arc::clone(&count);
        let decode = move |index, data: &mut [u8]| {
            decoded.fetch_add(1, Ordering::Relaxed);
            assert_ne!(index, broken, "broken hunk");
            data.fill(index as u8);
            Ok(())
        };
        (Cache::new(hunks, 8, decode).unwrap(), count)
    }

    #[test]
    fn hunks_are_read_ahead_only_during_a_field() {
        let (mut cache, count) = numbered(100, u32::MAX);
        let decoded = || count.load(Ordering::Relaxed);
        cache.load(3).unwrap();
        assert!(cache.asked.is_empty());
        assert_eq!(decoded(), 1);

        cache.read_ahead().unwrap();
        assert_eq!(cache.asked, [4, 5, 6, 7, 8, 9, 10, 11]);
        cache.load(4).unwrap();
        assert_eq!(cache.asked.back(), Some(&12));
        cache.rest();
        assert!(cache.asked.is_empty());
        let before = decoded();
        assert_eq!(before as usize, 2 + cache.ready.len());

        // What was ready is still good, and only the rest is asked for again.
        for field in 0..20 {
            cache.read_ahead().unwrap();
            for index in 5 + field * 4..9 + field * 4 {
                cache.load(index).unwrap();
                assert_eq!(cache.data, [index as u8; 8]);
            }
            cache.rest();
            assert!(cache.asked.is_empty());
        }
        assert!(decoded() <= 85 - 3 + AHEAD);
    }

    #[test]
    fn resting_waits_for_the_hunk_in_progress_only() {
        let skip = Arc::new(std::sync::OnceLock::<Arc<AtomicBool>>::new());
        let told = Arc::clone(&skip);
        let decode = move |index, _: &mut [u8]| {
            // The first hunk read ahead takes until the end of the field.
            while index > 0 && !told.get().unwrap().load(Ordering::Relaxed) {
                thread::yield_now();
            }
            Ok(())
        };
        let mut cache = Cache::new(100, 8, decode).unwrap();
        skip.set(Arc::clone(&cache.skip)).unwrap();
        cache.read_ahead().unwrap();
        cache.load(0).unwrap();
        assert_eq!(cache.asked.len(), AHEAD as usize);
        cache.rest();
        assert!(cache.asked.is_empty());
        assert!(cache.ready.len() <= 1);
    }

    #[test]
    fn reads_out_of_order_and_at_the_end_find_the_right_hunk() {
        let (mut cache, _) = numbered(12, u32::MAX);
        cache.read_ahead().unwrap();
        for index in [0, 1, 5, 4, 4, 11, 10, 11, 0, 9, 2] {
            cache.load(index).unwrap();
            assert_eq!(cache.data, [index as u8; 8]);
            assert!(cache.asked.iter().all(|&i| i < 12));
        }
        // Buffers are used again.
        cache.rest();
        assert!(cache.spare.len() + cache.ready.len() <= AHEAD as usize + 1);
    }

    #[test]
    fn a_hunk_that_breaks_the_decoder_fails_alone() {
        let (mut cache, _) = numbered(12, 5);
        cache.read_ahead().unwrap();
        for index in [0, 4, 5, 6, 5, 3, 7] {
            assert_eq!(cache.load(index).is_ok(), index != 5, "hunk {index}");
        }
    }
}
