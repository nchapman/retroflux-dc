//! Trusted, local benchmark windows. Never use these as acceptance cases.
use super::{Core, Frame, NativeSession, Path, Result, Value, fs, json};
use retroflux_recording::FRAME_BYTES;
use std::io::Read;

const MAGIC: &[u8] = b"dc.window.1";
const MAX_FRAMES: usize = 4096;

pub(super) struct Window {
    state: Vec<u8>,
    card: Vec<u8>,
    pub frames: Vec<Frame>,
    pub case: Value,
}

impl Window {
    pub fn load(path: &Path, session: &NativeSession<Core>) -> Result<Self> {
        let mut file = fs::File::open(path)?;
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err("invalid benchmark window".into());
        }
        let mut id = [0; 32];
        file.read_exact(&mut id)?;
        let mut first = [0; 8];
        file.read_exact(&mut first)?;
        let mut state = vec![0; session.state_bytes()];
        let mut card = vec![0; session.battery().len()];
        file.read_exact(&mut state)?;
        file.read_exact(&mut card)?;
        let mut bytes = Vec::new();
        file.take((MAX_FRAMES * FRAME_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        let (chunks, tail) = bytes.as_chunks::<FRAME_BYTES>();
        if !tail.is_empty() || chunks.is_empty() || u64::from_le_bytes(first) == 0 {
            return Err("invalid window range".into());
        }
        let frames = chunks.iter().copied().map(Frame).collect();
        let mut hash = blake3::Hasher::new();
        hash.update(MAGIC)
            .update(&id)
            .update(&first)
            .update(&state)
            .update(&card)
            .update(&bytes);
        let case = json!({"name":"diagnostic/window", "content_id":blake3::Hash::from(id).to_string(),"recording_checksum":hash.finalize().to_string(),"first":u64::from_le_bytes(first)});
        Ok(Self {
            state,
            card,
            frames,
            case,
        })
    }

    pub fn restore(&self, session: &mut NativeSession<Core>) -> Result<()> {
        // The machine rejects a different CHD or snapshot version. A1 is
        // separate SDK storage and overwrites the device at the next step.
        session.unserialize(&self.state)?;
        for (cell, &byte) in session.battery().iter().zip(&self.card) {
            cell.set(byte);
        }
        Ok(())
    }
}

#[cfg(not(feature = "profile"))]
pub(super) fn prepare(
    disc: &Path,
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<()> {
    use std::io::Write;
    let source = args.next().ok_or("expected RFR or --neutral")?;
    let number = |v: Option<std::ffi::OsString>| -> Result<usize> {
        Ok(v.and_then(|v| v.into_string().ok())
            .ok_or("expected window number")?
            .parse()?)
    };
    let first = number(args.next())?;
    let count = number(args.next())?;
    let windows = number(args.next())?;
    let output = args.next().ok_or("expected new checkpoint path")?;
    if first == 0 || !(1..=MAX_FRAMES).contains(&count) || windows == 0 || args.next().is_some() {
        return Err("expected FIRST COUNT WINDOWS OUTPUT".into());
    }
    let n = windows
        .checked_mul(count)
        .and_then(|n| n.checked_add(first - 1))
        .filter(|&n| n <= 100_000)
        .ok_or("window exceeds 100000 frames")?;
    let output = Path::new(&output);
    if output.try_exists()? {
        return Err("choose a new window file".into());
    }
    let mut file =
        tempfile::NamedTempFile::new_in(output.parent().ok_or("missing output directory")?)?;
    let frames = if source == "--neutral" {
        vec![Frame::default(); n]
    } else {
        super::inputs(disc, Path::new(&source))?.0
    };
    let selected = frames.get(first - 1..n).ok_or("window exceeds recording")?;
    let id = retroflux_recording::content_id(Some(fs::File::open(disc)?))?;
    let mut session = NativeSession::load_path(disc, &[], &[])?;
    super::profile_window(&mut session, &frames[..first - 1])?;
    let mut best = 0;
    let mut chosen = None;
    let mut state = vec![0; session.state_bytes()];
    for (i, chunk) in selected.chunks_exact(count).enumerate() {
        session.serialize(&mut state)?;
        let card: Vec<u8> = session.battery().iter().map(std::cell::Cell::get).collect();
        let times = super::profile_window(&mut session, chunk)?;
        let total = times.iter().sum::<u64>();
        let begin = first + i * count;
        eprintln!("{begin}: {:.2} ms/frame", total as f64 / count as f64 / 1e6);
        if total > best {
            best = total;
            chosen = Some((begin, state.clone(), card, chunk));
        }
    }
    let (begin, state, card, chunk) = chosen.ok_or("empty scan")?;
    file.write_all(MAGIC)?;
    file.write_all(&id)?;
    file.write_all(&(begin as u64).to_le_bytes())?;
    file.write_all(&state)?;
    file.write_all(&card)?;
    for frame in chunk {
        file.write_all(&frame.0)?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(output)?;
    eprintln!("saved {count} frames starting at {begin}");
    Ok(())
}
