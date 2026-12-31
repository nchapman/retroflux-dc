//! Dreamcast board execution, independent of host clocks and presentation.
#[cfg(feature = "timing-controls")]
pub(crate) mod controls;
mod state;
#[cfg(test)]
mod tests;
use crate::board::{Board, Horizon};
use crate::sh4::{Bus, Cpu, Fault, Lap, Recompiler, Standstill};
use crate::timeline::{Span, span};

// Flycast 6c97987, core/hw/sh4/sh4_sched.h and interpr/sh4_interpreter.cpp.
// Interrupts are sampled where the first block starts beyond this boundary.
const SLICE: u64 = 448;
const ENTRY: u32 = 0x8c01_0000;

/// When to look for a loop to pass over: less and less often where there has
/// been none. This only saves time, as it makes no difference to the guest.
#[derive(Clone)]
struct Probes {
    all: Box<[Probe; 1024]>,
    /// Doublings of the wait after each miss.
    step: u8,
    /// How often code has read a timer since the last look at whether it only
    /// waits for time, and how often it takes for the next.
    timed: u32,
    patience: u32,
    looks: u32,
    /// An interrupt came before the code could see what time it is.
    interrupted: bool,
    /// What it was found in last.
    waits: Option<Standstill>,
}

#[derive(Clone, Copy, Default)]
struct Probe {
    /// How many more times not to look.
    wait: u16,
    misses: u8,
}

/// How often code reads a timer before it could be waiting for that.
const TIMED: u32 = 16;
/// How often to look in one field. Each time can take a millisecond.
const LOOKS: u32 = 4;

impl Default for Probes {
    fn default() -> Self {
        Self {
            all: Box::new([Probe::default(); 1024]),
            step: 1,
            timed: 0,
            patience: TIMED,
            looks: LOOKS,
            interrupted: false,
            waits: None,
        }
    }
}

impl Probes {
    /// Forget where there were loops, but be slow to look for them again:
    /// that is for one field, and most addresses come up once in it.
    fn restart(&mut self) {
        self.all.fill(Probe { wait: 7, misses: 0 });
        self.step = 4;
        self.timed = 0;
        self.patience = TIMED;
        self.looks = LOOKS;
        self.interrupted = false;
        self.waits = None;
    }

    fn at(&mut self, pc: u32) -> &mut Probe {
        &mut self.all[(pc >> 1 ^ pc >> 11) as usize % 1024]
    }

    fn due(&mut self, pc: u32) -> bool {
        let probe = self.at(pc);
        let due = probe.wait == 0;
        probe.wait = probe.wait.saturating_sub(1);
        due
    }

    fn note(&mut self, pc: u32, found: bool) {
        let step = self.step;
        let probe = self.at(pc);
        // Looking costs about as much as a short wait does, so it pauses for
        // up to 255 of the stops at which this address could be looked at.
        probe.misses = if found {
            0
        } else {
            (probe.misses + step).min(8)
        };
        probe.wait = (1 << probe.misses) - 1;
    }
}

/// What runs the SH-4.
#[derive(Default)]
enum Engine {
    /// With exact timing.
    #[default]
    Interpreter,
    /// Made when it is first needed.
    Recompiler(Option<Box<Recompiler>>),
}

impl Clone for Engine {
    /// Code stays with the memory it came from.
    fn clone(&self) -> Self {
        match self {
            Self::Interpreter => Self::Interpreter,
            Self::Recompiler(_) => Self::Recompiler(None),
        }
    }
}

/// A running Dreamcast. Cloning captures a private in-memory checkpoint,
/// including RAM, inactive register banks and partial scheduling budgets.
#[derive(Clone)]
pub struct Dreamcast {
    program: std::sync::Arc<[u8]>,
    content_id: [u8; 32],
    cpu: Cpu,
    board: Board,
    requested: u64,
    ticks: u64,
    next_slice: u64,
    #[cfg_attr(
        feature = "profile",
        allow(dead_code, reason = "profile builds step via step_decoded")
    )]
    blocks: crate::sh4::BlockCache,
    /// Whether `blocks` ran last although code is generated.
    decodes: bool,
    engine: Engine,
    #[cfg(feature = "timing-controls")]
    sh4_cost: controls::Clock,
    probes: Probes,
    /// A panic interrupted execution, so devices may be half way through
    /// something. Only a reset is safe.
    failed: bool,
}

impl Dreamcast {
    /// Power on at the reset vector with a mounted retail GD-ROM CHD.
    ///
    /// # Errors
    /// Returns an I/O error for unreadable media, a non-GD image or a host
    /// without a usable GPU.
    pub fn from_chd(path: impl AsRef<std::path::Path>) -> std::io::Result<Self> {
        let path = path.as_ref();
        if !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("chd"))
        {
            return Err(std::io::Error::other("expected a CHD"));
        }
        let mut dc = Self::mounted_chd(crate::gdrom::Drive::open(path)?)?;
        dc.open_gpu().map_err(std::io::Error::other)?;
        Ok(dc)
    }

    /// Draw on a device of ours, and find out now whether there is one.
    pub(crate) fn open_gpu(&mut self) -> Result<(), String> {
        self.board.pvr.open_gpu()
    }

    /// Draw on a device that someone else has.
    pub(crate) fn set_gpu(&mut self, gpu: crate::pvr::Gpu) {
        self.board.pvr.set_gpu(gpu);
    }

    /// The caller chooses where to draw before running it.
    pub(crate) fn from_chd_file(file: std::fs::File) -> std::io::Result<Self> {
        Self::mounted_chd(crate::gdrom::Drive::from_chd_file(file)?)
    }

    fn mounted_chd(drive: crate::gdrom::Drive) -> std::io::Result<Self> {
        if drive.disc_type() != 0x80
            || drive.base_fad() != 45150
            || !drive
                .tracks()
                .iter()
                .any(|t| t.start_fad == 45150 && t.is_data())
        {
            return Err(std::io::Error::other("expected a retail GD"));
        }
        let id = drive
            .chd_id()
            .ok_or_else(|| std::io::Error::other("missing CHD identity"))?;
        Ok(Self::power_on(drive, id))
    }

    fn power_on(drive: crate::gdrom::Drive, content_id: [u8; 32]) -> Self {
        Self {
            content_id,
            program: std::sync::Arc::default(),
            cpu: Cpu::default(),
            board: Board::retail(drive),
            requested: 0,
            ticks: 0,
            next_slice: SLICE,
            blocks: crate::sh4::BlockCache::default(),
            decodes: false,
            engine: Engine::default(),
            #[cfg(feature = "timing-controls")]
            sh4_cost: controls::Clock::default(),
            probes: Probes::default(),
            failed: false,
        }
    }

    /// Start an original, little-endian SH-4 program in main RAM. This entry
    /// point bypasses disc boot and is not a retail image loader.
    ///
    /// # Errors
    /// Rejects empty or incomplete words and programs extending beyond RAM.
    pub fn from_program(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(2) || bytes.len() > 0xff0000 {
            return Err("invalid SH-4 RAM program size");
        }
        let mut board = Board::default();
        for (index, &pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            board
                .write16(ENTRY + index as u32 * 2, u16::from_le_bytes(pair))
                .map_err(|_| "SH-4 program outside RAM")?;
        }
        let mut cpu = Cpu::default();
        cpu.pc = ENTRY;
        Ok(Self {
            program: bytes.into(),
            content_id: *blake3::hash(bytes).as_bytes(),
            cpu,
            board,
            requested: 0,
            ticks: 0,
            next_slice: SLICE,
            blocks: crate::sh4::BlockCache::default(),
            decodes: false,
            engine: Engine::default(),
            #[cfg(feature = "timing-controls")]
            sh4_cost: controls::Clock::default(),
            probes: Probes::default(),
            failed: false,
        })
    }

    /// Run an additional budget of ratio-one SH-4 cycles. A delayed branch
    /// retires with its slot; excess cycles count against the next request.
    ///
    /// # Errors
    /// Reports an unhandled device or blocked CPU exception at its issuing PC,
    /// or an exhausted guest clock.
    ///
    /// # Panics
    /// If a render finds no usable GPU, or loses one and cannot replace it.
    pub fn run_cycles(&mut self, cycles: u32) -> Result<(), String> {
        self.run_budget(cycles, false)
    }

    /// Run through the first scheduler slice containing SPG line zero.
    /// Returns whether a display image is available.
    ///
    /// # Errors
    /// Reports CPU faults or a guest repeatedly restarting the video clock
    /// without completing a field within the audio staging window.
    ///
    /// # Panics
    /// If a render finds no usable GPU, or loses one and cannot replace it.
    pub fn run_field(&mut self) -> Result<bool, String> {
        // No background work may outlive the public execution call,
        // even on a guest fault or an unwinding host callback.
        struct Field<'a>(&'a mut Dreamcast);
        impl Drop for Field<'_> {
            fn drop(&mut self) {
                // Finishing the field may panic too.
                let failed = std::mem::replace(&mut self.0.failed, true);
                self.0.board.end_field();
                self.0.failed = failed;
            }
        }
        let _span = span(Span::HostField);
        self.board.begin_field();
        Field(self).0.run_budget(18_000_000, true)?;
        self.board.pvr.check_signal();
        Ok(self.board.pvr.image().is_some())
    }

    /// Last displayed image, including video-origin offset and border.
    /// Unlike raw scanout it persists across fields without presentation.
    pub fn displayed_frame(&self) -> Option<(usize, usize, &[u32], f64)> {
        let image = self.board.pvr.image()?;
        Some((
            image.width,
            image.height,
            &image.pixels,
            self.board.pvr.refresh_rate(),
        ))
    }

    /// The same image, for someone to show without copying it.
    pub(crate) fn picture(&self) -> Option<(retroflux_dc_gpu::Picture, f64)> {
        let image = self.board.pvr.image()?;
        let picture = retroflux_dc_gpu::Picture {
            width: image.width as u32,
            height: image.height as u32,
            pixels: image.pixels.clone(),
        };
        Some((picture, self.board.pvr.refresh_rate()))
    }

    /// Whether to run generated code from now on, which is much faster but loose
    /// about time. Returns whether this host can do as asked.
    pub fn recompile(&mut self, on: bool) -> bool {
        if on == matches!(self.engine, Engine::Recompiler(_)) {
            return true;
        }
        self.engine = Engine::Interpreter;
        self.board.forget_code();
        if on {
            // Generated code counts no work.
            if cfg!(feature = "profile") {
                return false;
            }
            let Some(recompiler) = Recompiler::new() else {
                return false;
            };
            self.engine = Engine::Recompiler(Some(Box::new(recompiler)));
        }
        true
    }

    /// Whether rendered screens go to video memory, as on the console, or only
    /// to the display, which is what Flycast does unless told otherwise.
    pub fn copy_screens(&mut self, on: bool) {
        self.board.pvr.copy_screens(on);
    }

    fn run_budget(&mut self, cycles: u32, stop_at_field: bool) -> Result<(), String> {
        if self.failed {
            return Err("execution panicked earlier; reset the machine".into());
        }
        // Stays set if this unwinds.
        self.failed = true;
        let result = self.run_slices(cycles, stop_at_field);
        self.failed = false;
        result
    }

    fn run_slices(&mut self, cycles: u32, stop_at_field: bool) -> Result<(), String> {
        self.board.refresh_direct_ram();
        self.requested = self
            .requested
            .checked_add(u64::from(cycles))
            .ok_or("guest clock exhausted")?;
        if let Engine::Recompiler(recompiler) = &mut self.engine {
            // Passing over a loop takes another time than running it does. So
            // where that happens must not depend on what came before.
            self.probes.restart();
            if recompiler.is_none() {
                *recompiler = Recompiler::new().map(Box::new);
                self.board.forget_code();
            }
        }
        let mut quiet = self.quiet_slices();
        while self.goes_on() {
            // Nothing observes the clock between device deadlines, nor at
            // those where devices only count down. Keep issue costs local
            // until the next one that matters, including the overshoot of the
            // final block, and publish on faults as well.
            let horizon = self
                .next_slice
                .saturating_add(u64::from(quiet) * SLICE)
                .min(self.requested);
            if !self.cpu.sleeping {
                let run = match self.run_engine(&mut quiet, horizon) {
                    Some(run) => run,
                    None => self.run_steps(horizon),
                };
                let (Ok(cost) | Err((_, cost))) = run;
                self.ticks = self
                    .ticks
                    .checked_add(u64::from(cost))
                    .ok_or("guest clock exhausted")?;
                if let Err((fault, _)) = run {
                    let pc = self.cpu.pc;
                    self.catch_up(quiet)?;
                    return Err(format!("SH-4 {fault:?} at {pc:08x}, tick {}", self.ticks));
                }
            }
            if self.cpu.sleeping && self.ticks < horizon {
                #[cfg(feature = "profile")]
                crate::profile::add(
                    crate::profile::Counter::CpuSleepCycles,
                    horizon - self.ticks,
                );
                self.ticks = horizon;
            }
            self.catch_up(quiet)?;
            quiet = 0;
            if self.passed_at() > self.next_slice {
                // SPG_LOAD, SPG_CONTROL and the pixel divider can restart
                // the field mid-step. Observe the final mode of each slice.
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::SystemSlices, 1);
                if self.cross_deadline(stop_at_field)? {
                    return Ok(());
                }
                quiet = self.quiet_slices();
                // Devices and interrupts may have changed anything. Look again
                // from the new CPU state for this stretch alone.
                let left = self
                    .next_slice
                    .saturating_add(u64::from(quiet) * SLICE)
                    .min(self.requested)
                    .saturating_sub(self.ticks);
                // An interrupt has to be able to end a standstill.
                if self.probes.timed >= self.probes.patience && self.cpu.takes_interrupts() {
                    if self.stand_still(stop_at_field)? {
                        return Ok(());
                    }
                    quiet = self.quiet_slices();
                    if let Some(waits) = &self.probes.waits {
                        // Come back once it has seen what time it is.
                        quiet = quiet.min((waits.lap / SLICE) as u32 + 1);
                    }
                } else if left >= SLICE / 2 {
                    let pc = self.cpu.pc;
                    if self.probes.due(pc) {
                        let start = self.ticks;
                        let lap = self.find_loop();
                        if let Some(lap) = &lap
                            && self.pass_loop(lap, left, stop_at_field)?
                        {
                            return Ok(());
                        }
                        let skipped = self.ticks - start;
                        #[cfg(test)]
                        crate::board::ahead::note_carried(skipped);
                        self.probes
                            .note(pc, lap.is_some_and(|lap| lap.pays(skipped)));
                        if skipped > 0 {
                            quiet = self.quiet_slices();
                        }
                    }
                }
            }
        }
        if stop_at_field {
            return Err("SPG did not complete a field before the audio deadline".into());
        }
        Ok(())
    }

    /// Whether there is more to do. The CPU only stops between blocks, and
    /// starts another with no cycles left.
    fn goes_on(&self) -> bool {
        self.ticks < self.requested
            || !self.cpu.sleeping && (self.ticks == self.requested || self.cpu.in_block() > 0)
    }

    /// The CPU passes the deadlines before this. It does so where a block
    /// starts, and only once it is late, but at once while it sleeps.
    fn passed_at(&self) -> u64 {
        if self.cpu.sleeping {
            self.ticks + 1
        } else {
            // A loaded state can claim that the block started before time did.
            self.ticks.saturating_sub(self.cpu.in_block().into())
        }
    }

    /// The cycles since the last update of the devices.
    fn since_update(&self) -> u64 {
        self.ticks + SLICE - self.next_slice
    }

    /// Run single instructions until a block starts after `horizon`.
    fn run_steps(&mut self, horizon: u64) -> Result<u32, (Fault, u32)> {
        let mut elapsed = 0u32;
        self.board.set_clock(false, self.since_update() as u32);
        while !self.cpu.sleeping
            && (self.ticks + u64::from(elapsed) <= horizon || self.cpu.in_block() > 0)
        {
            self.board.note_step(&self.cpu, -(elapsed as i32));
            let pc = self.cpu.pc;
            match self.cpu.step_decoded(&mut self.board) {
                Ok(cost) => {
                    #[cfg(feature = "timing-controls")]
                    let cost = self.sh4_cost.advance(cost);
                    elapsed += cost;
                }
                Err(fault) => {
                    self.board.stop_clock();
                    self.cpu.pc = pc;
                    return Err((fault, elapsed));
                }
            }
        }
        self.board.stop_clock();
        Ok(elapsed)
    }

    /// Have decoded blocks run what cannot be generated: code that translates
    /// addresses or has no privilege. Neither notices all that the other
    /// stores, so both start over when it is their turn.
    fn choose_engine(&mut self) {
        let Engine::Recompiler(Some(recompiler)) = &mut self.engine else {
            return;
        };
        let decodes =
            !cfg!(feature = "profile") && !recompiler.is_followed() && !self.board.runs_directly();
        if decodes == self.decodes {
            return;
        }
        self.decodes = decodes;
        if decodes {
            self.board.forget_decoded();
        } else {
            recompiler.clear(&mut self.board);
        }
    }

    /// Run the CPU until about `horizon`, past `quiet` deadlines. Returns the
    /// cycles that took, also with a fault. Devices may have caught up with
    /// some of them. `None` if it has to be stepped, to count its work.
    fn run_engine(&mut self, quiet: &mut u32, horizon: u64) -> Option<Result<u32, (Fault, u32)>> {
        self.choose_engine();
        if let Engine::Recompiler(Some(recompiler)) = &mut self.engine
            && !self.decodes
        {
            let mut ahead = Horizon {
                next: self.next_slice,
                quiet: *quiet,
                slice: SLICE as u32,
                timed: 0,
            };
            let (now, result) = recompiler.run(
                &mut self.cpu,
                &mut self.board,
                &mut ahead,
                self.ticks,
                horizon + 1,
            );
            (self.next_slice, *quiet) = (ahead.next, ahead.quiet);
            self.probes.timed += ahead.timed;
            let elapsed = (now - self.ticks) as u32;
            return Some(result.map(|()| elapsed).map_err(|fault| (fault, elapsed)));
        }
        // The threaded interpreter and idle-loop proofs assume one issue
        // cycle per board tick. Charge individual retirements instead.
        #[cfg(feature = "timing-controls")]
        if self.sh4_cost.adjusted() {
            return None;
        }
        #[cfg(feature = "profile")]
        return None;
        #[cfg(not(feature = "profile"))]
        {
            let start = self.since_update() as u32;
            self.board.set_clock(*quiet > 0, start);
            let budget = (horizon + 1).saturating_sub(self.ticks) as u32;
            let run = self.blocks.run(&mut self.cpu, &mut self.board, budget);
            self.board.stop_clock();
            Some(run)
        }
    }

    /// Update the devices at a deadline the CPU has reached, then let it take
    /// an interrupt. Returns whether the request ended there with the field.
    fn cross_deadline(&mut self, stop_at_field: bool) -> Result<bool, String> {
        let ended = self.reach_deadline(stop_at_field)?;
        self.poll_interrupt(ended);
        Ok(ended)
    }

    /// Let the CPU take an interrupt at the deadline that the devices have just
    /// reached. If the field ended there, Flycast leaves its code. What it had
    /// issued beyond the deadline is dropped then, or if it does not come back
    /// to the same block by itself, all of the next slice.
    fn poll_interrupt(&mut self, ended: bool) {
        let pc = self.cpu.pc;
        self.cpu.poll_interrupt(&mut self.board);
        if ended {
            let whole = self.cpu.pc != pc || self.board.drops_slice_at(pc);
            self.ticks = self.next_slice - if whole { 0 } else { SLICE };
        }
    }

    /// The same without the interrupt.
    fn reach_deadline(&mut self, stop_at_field: bool) -> Result<bool, String> {
        self.board.pvr.update_rate(self.cpu.chop());
        let dispatch = self.board.dispatches(SLICE as u32);
        let overshoot = self.ticks.saturating_sub(self.next_slice);
        self.board.set_overshoot(overshoot as u32);
        let field_end = self.board.advance_slice(SLICE as u32);
        self.board
            .clock_bios(SLICE as u32, dispatch)
            .map_err(|fault| format!("REIOS DMA {fault:?} at tick {}", self.ticks))?;
        let deadline = self.next_slice;
        self.next_slice = deadline.checked_add(SLICE).ok_or("guest clock exhausted")?;
        if stop_at_field && field_end {
            self.requested = deadline;
        }
        Ok(stop_at_field && field_end)
    }

    /// How many of the coming slices the CPU can pass without looking at a
    /// device. Generated code can take an interrupt from the sound hardware a
    /// sample late, which halves how often it has to stop.
    fn quiet_slices(&mut self) -> u32 {
        #[cfg(feature = "timing-controls")]
        if self.sh4_cost.adjusted() {
            return 0;
        }
        let samples = match self.engine {
            Engine::Recompiler(Some(_)) if self.board.runs_directly() => 2,
            _ => 1,
        };
        self.board.quiet_slices(SLICE as u32, samples)
    }

    /// The loop that the CPU is in, if it only waits or counts.
    fn find_loop(&mut self) -> Option<Lap> {
        #[cfg(feature = "timing-controls")]
        if self.sh4_cost.adjusted() {
            return None;
        }
        let since = self.since_update();
        self.board.lap_with_sound(&self.cpu, since)
    }

    /// Carry the CPU over in a loop that only waits or counts, past as
    /// many deadlines as leave it unaffected: it takes no interrupt and what
    /// it reads stays the same. Then pass over whole laps before the next,
    /// or, where deadlines are not to be passed, in the `left` cycles there.
    /// Returns whether the request ended with the field.
    fn pass_loop(&mut self, lap: &Lap, left: u64, stop_at_field: bool) -> Result<bool, String> {
        let held = !cfg!(feature = "profile");
        #[cfg(test)]
        let held = held && !crate::board::ahead::LOCKSTEP.get();
        if !held {
            self.ticks += self.board.turn(&mut self.cpu, lap, left);
            return Ok(false);
        }
        let start = self.ticks;
        let updated = self.next_slice;
        // How far the loop has got, if not even the CPU has been told yet.
        let mut reached = None;
        loop {
            let quiet = self.quiet_slices();
            let deadline = self.next_slice + u64::from(quiet) * SLICE;
            // Where a device looks at memory every slice, running is faster
            // than to work out what a wait leaves there each time.
            let used = self.board.uses_memory((quiet + 1) * SLICE as u32);
            let goes = !used || lap.settles_within(deadline.saturating_sub(self.ticks));
            let next = (goes && deadline <= self.requested)
                .then(|| lap.after(deadline - start))
                .flatten();
            let Some(place) = next else {
                let whole = lap.whole(deadline.min(self.requested).saturating_sub(start));
                if whole > 0 && start + lap.elapsed((whole, 0)) > self.ticks {
                    reached = Some((whole, 0));
                }
                if let Some(place) = reached {
                    self.board.arrive(&mut self.cpu, lap, place);
                    self.ticks = start + lap.elapsed(place);
                }
                return Ok(false);
            };
            self.ticks = start + lap.elapsed(place);
            // Nothing sees what the loop has done before a device looks at
            // memory or the CPU takes an interrupt. Unless `lets_go_on` looks
            // after that, its status register is the same throughout, save for
            // the results of comparisons.
            let stored = used.then(|| self.board.arrive(&mut self.cpu, lap, place));
            let ended = self
                .catch_up(quiet)
                .and_then(|()| self.reach_deadline(stop_at_field));
            let goes_on = ended == Ok(false)
                && self.cpu.accepted(&self.board).is_none()
                && self.board.lets_go_on(lap)
                && self.board.undisturbed(lap, self.next_slice - updated)
                && stored
                    .as_deref()
                    .is_none_or(|stored| self.board.untouched(lap, stored))
                && self.board.shows_the_same(lap);
            if !goes_on {
                if stored.is_none() {
                    self.board.arrive(&mut self.cpu, lap, place);
                }
                if let Ok(ended) = ended {
                    self.poll_interrupt(ended);
                }
                return ended;
            }
            reached = stored.is_none().then_some(place);
            #[cfg(test)]
            crate::board::ahead::HELD.set(crate::board::ahead::HELD.get() + 1);
        }
    }

    /// Let a while pass if the CPU does nothing but wait for that. Returns
    /// whether the request ended with the field.
    fn stand_still(&mut self, stop_at_field: bool) -> Result<bool, String> {
        self.probes.timed = 0;
        let known = &self.probes.waits;
        if !known
            .as_ref()
            .is_some_and(|waits| waits.is_back(&self.cpu, &self.board))
        {
            let looks = self.probes.looks > 0;
            self.probes.looks -= u32::from(looks);
            self.probes.waits = looks
                .then(|| Standstill::find(&self.cpu, &self.board))
                .flatten();
        } else if std::mem::take(&mut self.probes.interrupted) {
            // Only the handler may have read a timer. This is the code again.
            return Ok(false);
        }
        let Some(waits) = &self.probes.waits else {
            self.probes.patience = self.probes.patience.saturating_mul(16);
            return Ok(false);
        };
        // It has to come around once before the next time.
        self.probes.patience = waits.timed.max(1);
        let until = self.requested.min(self.ticks + waits.span);
        #[cfg(test)]
        crate::board::ahead::STOOD.set(crate::board::ahead::STOOD.get() + 1);
        loop {
            let quiet = self.quiet_slices();
            let deadline = self.next_slice + u64::from(quiet) * SLICE;
            if deadline > until {
                self.ticks = self.ticks.max(until);
                self.catch_up(quiet)?;
                return Ok(false);
            }
            self.ticks = self.ticks.max(deadline);
            self.catch_up(quiet)?;
            let ended = self.reach_deadline(stop_at_field)?;
            let interrupted = self.cpu.accepted(&self.board).is_some();
            self.poll_interrupt(ended);
            if ended || interrupted {
                self.probes.interrupted = interrupted;
                return Ok(ended);
            }
        }
    }

    /// Bring the devices up to the CPU, over at most `quiet` slices.
    fn catch_up(&mut self, quiet: u32) -> Result<(), String> {
        let passed = self.passed_at().saturating_sub(self.next_slice);
        if quiet == 0 || passed == 0 {
            return Ok(());
        }
        let passed = passed.div_ceil(SLICE);
        let cycles = passed.min(u64::from(quiet)) * SLICE;
        self.next_slice += cycles;
        self.board
            .advance_quiet(cycles as u32)
            .map_err(|fault| format!("REIOS DMA {fault:?} at tick {}", self.ticks))
    }

    /// Power-cycle with the same RAM program and persisted A1 image.
    pub fn reset(&mut self) {
        let mut fresh = if self.program.is_empty() {
            Self::power_on(self.board.drive.clone(), self.content_id)
        } else {
            Self::from_program(&self.program).expect("validated program")
        };
        fresh.board.pvr.inherit_host(&self.board.pvr);
        fresh.load_vmu(self.vmu());
        fresh.engine = self.engine.clone();
        #[cfg(feature = "timing-controls")]
        fresh.inherit_clocks(self);
        *self = fresh;
    }

    /// Update port A using active-high Dreamcast button bits and full-range axes.
    pub fn set_input(&mut self, pressed: u16, x: i16, y: i16, left: u16, right: u16) {
        self.board.maple.set_input(pressed, x, y, left, right);
    }

    /// Persistent 128 KiB A1 card. This excludes the screen and alarm.
    pub fn vmu(&self) -> &[u8] {
        self.board.maple.vmu()
    }

    /// Port A strong motor level, with the A2 timer driven by guest cycles.
    pub fn rumble(&self) -> u16 {
        self.board.maple.rumble()
    }

    /// Import a full A1 image. Wrong-size input leaves the card unchanged.
    pub fn load_vmu(&mut self, bytes: &[u8]) -> bool {
        self.board.maple.load_vmu(bytes)
    }

    /// Whether the card may have changed since it was imported, or since the
    /// last call.
    pub(crate) fn take_saved(&mut self) -> bool {
        self.board.maple.take_saved()
    }

    /// Decoded 48 by 32 grayscale VMU screen.
    pub fn lcd(&self) -> &[u8] {
        self.board.maple.lcd()
    }

    /// VMU alarm width and duty registers.
    pub fn alarm(&self) -> [u8; 2] {
        self.board.maple.beep()
    }

    /// Resolve current display registers and guest VRAM into width, height and pixels.
    pub fn scanout(&self) -> (usize, usize, Vec<u32>) {
        let frame = self.board.scanout();
        (frame.width, frame.height, frame.pixels.to_vec())
    }

    /// Consume completed AICA samples in guest order, left then right.
    pub fn drain_audio(&mut self) -> impl Iterator<Item = [i16; 2]> + '_ {
        self.board.sound.drain_audio()
    }

    /// Address of the next instruction.
    pub fn pc(&self) -> u32 {
        self.cpu.pc
    }
    /// Guest cycles elapsed, including any instruction overshoot.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }
    /// Physical main RAM in byte order.
    pub fn ram(&self) -> &[u8] {
        self.board.ram()
    }
    /// Physical video RAM in the wide bus layout.
    pub fn vram(&self) -> &[u8] {
        self.board.vram()
    }
}
