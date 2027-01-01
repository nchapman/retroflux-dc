//! Replays a recording with the exact CPU, then with others, each press on the
//! frame where the game is ready for it. Prints a line of JSON for each run.
//! A run named NAME@FRAME takes over from the exact CPU after that frame, which
//! shows where a difference starts. `tools/drift.py` runs this; see docs/quality.md.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use native_retroflux_dc::Core;
use retroflux_recording::{Frame, Replay};
use retroflux_sdk::host::{AvSink, VideoFrame, VideoSink};
use retroflux_sdk::{AvInfo, CoreError, Load, NativeSession, PathContent, Step};
use retroflux_test_host::{AudioCount, TestHost};
use serde_json::json;

#[path = "aligned/align.rs"]
mod align;
use align::{Input, Picture, Score, replay};

struct Arguments {
    flags: BTreeMap<String, String>,
    /// Name and options of each run.
    runs: Vec<(String, String)>,
}

impl Arguments {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, CoreError> {
        const FLAGS: [&str; 8] = [
            "--disc",
            "--recording",
            "--content-id",
            "--checksum",
            "--reference",
            "--log",
            "--pictures",
            // `skip` leaves out the runs that only judge the recording.
            "--controls",
        ];
        let (mut flags, mut runs) = (BTreeMap::new(), Vec::new());
        while let Some(flag) = args.next() {
            let value = args.next().ok_or("missing argument")?;
            if flag == "--run" {
                let (name, options) = value.split_once(':').ok_or("expected NAME:OPTIONS")?;
                runs.push((name.to_owned(), options.to_owned()));
            } else if !FLAGS.contains(&flag.as_str()) || flags.insert(flag, value).is_some() {
                return Err("unknown or repeated flag".into());
            }
        }
        Ok(Self { flags, runs })
    }

    fn get(&self, flag: &str) -> Result<&str, CoreError> {
        let value = self.flags.get(flag).map(String::as_str);
        value.ok_or_else(|| format!("missing {flag}").into())
    }
}

fn options(list: &str) -> Result<Vec<(&str, &str)>, CoreError> {
    list.split(',')
        .map(|pair| {
            pair.split_once('=')
                .ok_or_else(|| "expected key=value".into())
        })
        .collect()
}

/// The frame that a run starts after: zero is power-on.
fn start(name: &str) -> Result<usize, CoreError> {
    match name.split_once('@') {
        Some((_, frame)) => Ok(frame.parse()?),
        None => Ok(0),
    }
}

/// The last picture. A frame without a new one shows it again.
#[derive(Default)]
struct Screen {
    picture: Picture,
    /// The same as PPM, if asked for.
    full: Option<Vec<u8>>,
}

impl VideoSink for Screen {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        self.picture = Picture::new(&frame);
        if let Some(full) = &mut self.full {
            *full = format!("P6 {} {} 255\n", frame.width, frame.height).into_bytes();
            for line in frame.data.chunks(frame.pitch) {
                for [b, g, r, _] in &line.as_chunks().0[..frame.width as usize] {
                    full.extend([r, g, b]);
                }
            }
        }
    }
}

/// Frames to write as pictures, and the directory for them.
struct Shots<'a> {
    folder: Option<&'a Path>,
    frames: Vec<usize>,
}

impl Shots<'_> {
    fn take(&self, machine: &Machine, name: &str, frame: usize) -> Result<(), CoreError> {
        if let (Some(folder), Some(full)) = (self.folder, &machine.0.video.full)
            && self.frames.contains(&frame)
        {
            std::fs::write(folder.join(format!("{name}-{frame}.ppm")), full)?;
        }
        Ok(())
    }
}

/// The core tells the player if it cannot run as they chose. Then stop: never
/// report on anything else as if it were that.
#[derive(Default)]
struct Notices(Option<String>);

impl AvSink for Notices {
    fn configure(&mut self, _: AvInfo) -> bool {
        true
    }
    fn message(&mut self, text: &str, _: u32) -> bool {
        self.0 = Some(text.to_owned());
        true
    }
}

type Snapshot = (Vec<u8>, Vec<u8>);

struct Machine(TestHost<Core, Screen, AudioCount, Notices>);

impl Machine {
    fn boot(load: Load<'_>, choices: &str, shots: &Shots<'_>) -> Result<Self, CoreError> {
        let session = NativeSession::load(load.options(&options(choices)?))?;
        let screen = Screen {
            full: (!shots.frames.is_empty()).then(Vec::new),
            ..Screen::default()
        };
        Ok(Self(TestHost::from_session(
            session,
            screen,
            AudioCount::default(),
            Notices::default(),
        )))
    }

    fn step(&mut self, mut pad: Frame) -> Result<Picture, CoreError> {
        let (session, mut host) = self.0.parts_with_input(&mut pad);
        if session.step(&mut host)? != Step::Continue {
            return Err("unexpected shutdown".into());
        }
        if let Some(notice) = self.0.av.0.take() {
            return Err(notice.into());
        }
        Ok(self.0.video.picture.clone())
    }

    /// The machine and its memory card, which is not part of a state.
    fn save(&mut self) -> Result<Snapshot, CoreError> {
        Ok((self.0.capture_state()?, self.0.save_ram()?))
    }

    fn restore(&mut self, (state, card): &Snapshot) -> Result<(), CoreError> {
        self.0.restore_save_ram(card)?;
        self.0.restore_state(state)
    }
}

/// The pads of a recording that is the pinned one, made with the pinned disc.
fn script(args: &Arguments, disc: &Path) -> Result<Vec<Frame>, CoreError> {
    let mut replay = Replay::open(Path::new(args.get("--recording")?))?;
    let file = File::open(disc)?;
    let mut image = PathContent {
        size: file.metadata()?.len(),
        file,
        source: disc.to_owned(),
    };
    let id = image.content_id()?;
    replay.check_content(id)?;
    let hex = |digest| blake3::Hash::from_bytes(digest).to_string();
    if hex(id) != args.get("--content-id")? || hex(replay.checksum()) != args.get("--checksum")? {
        return Err("the disc or recording is not the pinned one".into());
    }
    (0..replay.frames())
        .map(|_| Ok(Frame(replay.read_frame()?)))
        .collect()
}

fn main() -> Result<(), CoreError> {
    let args = Arguments::parse(std::env::args().skip(1))?;
    let disc = PathBuf::from(args.get("--disc")?).canonicalize()?;
    let load = Load::path(&disc);
    let script = script(&args, &disc)?;

    let mut starts = BTreeMap::new();
    for (name, _) in &args.runs {
        let frame = start(name)?;
        if frame >= script.len() {
            return Err("a run starts after the recording".into());
        }
        starts.insert(frame, None);
    }
    let shots = Shots {
        folder: args.flags.get("--log").map(Path::new),
        frames: match args.flags.get("--pictures") {
            Some(list) => list.split(',').map(str::parse).collect::<Result<_, _>>()?,
            None => Vec::new(),
        },
    };

    let exact = args.get("--reference")?;
    let mut machine = Machine::boot(load, exact, &shots)?;
    let mut reference = Vec::with_capacity(script.len());
    for (i, pad) in script.iter().enumerate() {
        reference.push(machine.step(*pad)?);
        shots.take(&machine, "reference", i + 1)?;
        if let Some(state) = starts.get_mut(&(i + 1)) {
            *state = Some(machine.save()?);
        }
    }
    drop(machine);

    let run = |name: &str, choices: &str, input| -> Result<Score, CoreError> {
        let mut machine = Machine::boot(load, choices, &shots)?;
        let first = start(name)?;
        if let Some(Some(state)) = starts.get(&first) {
            machine.restore(state)?;
        }
        let mut log = match shots.folder {
            Some(folder) => {
                let path = folder.join(format!("{name}.jsonl"));
                Some(BufWriter::new(File::create(path)?))
            }
            None => None,
        };
        let mut frame = 0;
        let score = replay(
            &script,
            &reference,
            input,
            |pad| -> Result<Picture, CoreError> {
                frame += 1;
                if frame <= first {
                    return Ok(reference[frame - 1].clone());
                }
                let picture = machine.step(pad)?;
                shots.take(&machine, name, frame)?;
                Ok(picture)
            },
            |row| {
                if let Some(log) = &mut log {
                    writeln!(log, "{}", json!(row))?;
                }
                Ok(())
            },
        )?;
        if let Some(mut log) = log {
            log.flush()?;
        }
        println!("{}", json!({"run": name, "score": score}));
        Ok(score)
    };
    let controls = match args.flags.get("--controls").map(String::as_str) {
        None => true,
        Some("skip") => false,
        Some(_) => return Err("--controls can only be skip".into()),
    };
    if controls && !run("self", exact, Input::Follow)?.perfect() {
        return Err("the reference does not match itself".into());
    }
    for (name, choices) in &args.runs {
        run(name, choices, Input::Follow)?;
    }
    // Runs that take over only look for the start of a known difference.
    if controls && starts.keys().all(|&frame| frame == 0) {
        run("mute", exact, Input::Mute)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "aligned/tests.rs"]
mod tests;
