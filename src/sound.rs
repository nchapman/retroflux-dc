//! Shared AICA/ARM7 clock and memory bus. Reference: Flycast
//! 6c97987589022eb883dcdc02c02ed69f1c44d247, flyinghead and contributors,
//! derived from Reicast (GPL v2). See core/hw/aica/{aica,aica_if}.cpp,
//! core/hw/arm7/{arm7.cpp,arm_mem.h} and docs/arm7.md for notices.

mod deferred;
#[cfg(test)]
mod tests;
mod wave;

use crate::aica::Aica;
use crate::arm7::{Arm7, Bus};
use crate::snapshot::{invalid, record};
pub(crate) use deferred::Deferred;
use wave::Wave;
pub(crate) use wave::WaveRam;

// Flycast schedules a fixed AICA_TICK, not a fractional 200 MHz / 44.1 kHz.
const SAMPLE_CLOCKS: u32 = 4535;
const ARM_CLOCKS: u32 = 512;
const WAVE_SIZE: usize = 2 << 20;

#[derive(Clone)]
pub(crate) struct Sound {
    pub(crate) wave: Wave,
    aica: Aica,
    arm: Arm7,
    phase: u32,
    #[cfg(feature = "timing-controls")]
    pub(crate) arm_budget: u32,
    overshoot: u32,
}

// One final block can overrun even at zero credit. At most 32 words,
// each bounded by the 41 clocks of LDM with every register including PC.
const MAX_DEBT: u32 = 32 * 41;
record!(Sound { wave, aica, arm, phase, overshoot } skip { #[cfg(feature = "timing-controls")] arm_budget }
    check |s| s.phase <= SAMPLE_CLOCKS && s.overshoot <= MAX_DEBT => invalid("sound clock phase or ARM overshoot")
);

impl Default for Sound {
    fn default() -> Self {
        Self {
            wave: Wave::new(WAVE_SIZE),
            aica: Aica::default(),
            arm: Arm7::default(),
            phase: 0,
            #[cfg(feature = "timing-controls")]
            arm_budget: ARM_CLOCKS,
            overshoot: 0,
        }
    }
}

/// The sound hardware at some tick, to return to. Wave RAM and queued audio
/// are described by how much was added to them since. Small, for lists of them
/// are moved around.
#[derive(Default)]
struct Mark {
    aica: Box<Aica>,
    arm: Box<Arm7>,
    overshoot: u32,
    queued: usize,
    stores: usize,
}

impl Sound {
    /// Only while the wave journal is on.
    fn mark(&self, mark: &mut Mark) {
        mark.aica.copy_state(&self.aica);
        mark.arm.copy_state(&self.arm);
        mark.overshoot = self.overshoot;
        mark.queued = self.aica.queued();
        mark.stores = self.wave.stores();
    }

    /// Go back to the mark, with this many frames of audio left in the queue.
    fn rewind(&mut self, mark: &Mark, queued: usize) {
        self.aica.copy_state(&mark.aica);
        self.arm.copy_state(&mark.arm);
        self.overshoot = mark.overshoot;
        self.aica.keep_queued(queued);
        self.wave.undo(mark.stores);
    }

    /// Like a copy that is then rewound, without copying the journal.
    fn before(&self, mark: &Mark, queued: usize) -> Self {
        let mut aica = self.aica.clone();
        aica.copy_state(&mark.aica);
        aica.keep_queued(queued);
        let mut arm = self.arm.clone();
        arm.copy_state(&mark.arm);
        Self {
            wave: self.wave.before(mark.stores),
            aica,
            arm,
            phase: self.phase,
            #[cfg(feature = "timing-controls")]
            arm_budget: self.arm_budget,
            overshoot: mark.overshoot,
        }
    }

    pub(crate) fn read(&mut self, addr: u32, size: usize) -> u32 {
        self.aica.read(addr, size)
    }

    pub(crate) fn write(&mut self, addr: u32, size: usize, value: u32) {
        self.write_mode::<true>(addr, size, value);
    }

    fn write_mode<const BLOCK: bool>(&mut self, addr: u32, size: usize, value: u32) {
        let held = self.aica.arm_reset();
        self.aica.write(addr, size, value, &mut self.wave);
        if held && !self.aica.arm_reset() {
            // CYCL_CNT is in the register file, unlike arm7ClockTicks.
            if BLOCK {
                self.overshoot = 0;
            }
            self.arm = Arm7::default();
        }
    }

    pub(crate) fn irq(&self) -> bool {
        self.aica.irq()
    }

    #[cfg(test)]
    pub(crate) fn cycles_to_sample(&self) -> u32 {
        SAMPLE_CLOCKS - self.phase
    }

    #[cfg(test)]
    pub(crate) fn advance_scheduled(
        &mut self,
        cycles: u32,
        dispatch: bool,
        external: impl FnMut() -> [i16; 2],
    ) {
        if dispatch {
            self.advance(cycles, external);
        } else {
            self.phase += cycles;
        }
    }

    #[cfg(test)]
    pub(crate) fn advance(&mut self, cycles: u32, external: impl FnMut() -> [i16; 2]) {
        self.advance_mode::<true>(cycles, external);
    }

    #[cfg(test)]
    fn advance_mode<const BLOCK: bool>(
        &mut self,
        cycles: u32,
        mut external: impl FnMut() -> [i16; 2],
    ) {
        let total = u64::from(self.phase) + u64::from(cycles);
        self.phase = (total % u64::from(SAMPLE_CLOCKS)) as u32;
        for _ in 0..total / u64::from(SAMPLE_CLOCKS) {
            self.tick::<BLOCK>(external());
        }
    }

    fn tick<const BLOCK: bool>(&mut self, external: [i16; 2]) {
        if !self.aica.arm_reset() {
            self.run_arm::<BLOCK>();
        }
        self.aica.sample(external, &mut self.wave);
    }

    fn run_arm<const BLOCK: bool>(&mut self) {
        let mut bus = ArmBus {
            wave: &mut self.wave,
            aica: &mut self.aica,
            signalled: false,
        };
        let mut elapsed = self.overshoot;
        #[cfg(feature = "timing-controls")]
        let clocks = self.arm_budget;
        #[cfg(not(feature = "timing-controls"))]
        let clocks = ARM_CLOCKS;
        let mut budget = clocks;
        while (elapsed < budget || (BLOCK && elapsed == budget)) && !bus.aica.arm_reset() {
            let fiq = bus.aica.fiq();
            let cost = if BLOCK {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::ArmBlocks, 1);
                self.arm.run_block(&mut bus, fiq)
            } else {
                self.arm.step(&mut bus, fiq)
            };
            if bus.signalled && elapsed < clocks {
                // Flycast's avoidRaceCondition leaves 50 clocks at the IRQ
                // write. Compiled code already charged the block on entry;
                // the interpreter charged only the six base clocks.
                // Bound the extension so a signalling loop cannot stall audio.
                budget = budget.max(elapsed + if BLOCK { cost } else { 6 } + 50);
                bus.signalled = false;
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::ArmCycles, cost.into());
            elapsed += cost;
        }
        self.overshoot = elapsed.saturating_sub(budget);
    }

    #[cfg(test)]
    pub(crate) fn drain_audio(&mut self, count: usize) -> impl Iterator<Item = [i16; 2]> + '_ {
        self.aica.drain_audio(count)
    }
}

struct ArmBus<'a> {
    wave: &'a mut Wave,
    aica: &'a mut Aica,
    signalled: bool,
}

impl ArmBus<'_> {
    fn write_reg(&mut self, addr: u32, size: usize, value: u32) {
        self.aica.arm_write(addr, size, value, self.wave);
        let reg = addr & 0x7fff;
        if (reg == 0x28b4 || (reg == 0x28b8 && value & 32 != 0)) && self.aica.irq() {
            self.signalled = true;
        }
    }
}

// Only bit 23 selects registers. The CPU already aligns RAM words and
// rotates unaligned loads; AICA handles its own narrower register lanes.
impl Bus for ArmBus<'_> {
    fn read8(&mut self, addr: u32) -> u8 {
        if addr & 0x80_0000 == 0 {
            self.wave[addr as usize & (WAVE_SIZE - 1)]
        } else {
            self.aica.arm_read(addr, 1) as u8
        }
    }

    fn read32(&mut self, addr: u32) -> u32 {
        if addr & 0x80_0000 == 0 {
            let offset = addr as usize & (WAVE_SIZE - 4);
            u32::from_le_bytes(self.wave[offset..offset + 4].try_into().unwrap())
        } else {
            self.aica.arm_read(addr, 4)
        }
    }

    fn write8(&mut self, addr: u32, value: u8) {
        if addr & 0x80_0000 == 0 {
            self.wave.store(addr as usize & (WAVE_SIZE - 1), [value]);
        } else {
            self.write_reg(addr, 1, value.into());
        }
    }

    fn write32(&mut self, addr: u32, value: u32) {
        if addr & 0x80_0000 == 0 {
            let offset = addr as usize & (WAVE_SIZE - 4);
            self.wave.store(offset, value.to_le_bytes());
        } else {
            self.write_reg(addr, 4, value);
        }
    }
}
