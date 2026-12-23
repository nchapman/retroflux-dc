//! Optional per-thread work counts, separate from machine state and timing.
//! See docs/profiling.md for units and distribution boundaries.

use std::cell::Cell;

macro_rules! counters {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Counter { $($variant,)+ }
        const NAMES: &[&str] = &[$($name,)+];
    };
}

counters! {
    BarForward => "dist.bar.direction.forward",
    BarReverse => "dist.bar.direction.reverse",
    Frames => "dc.frames",
    CpuCycles => "dc.sh4.cycles",
    AudioSamples => "dc.aica.samples",
    SystemSlices => "dc.system.slices",
    CpuInstructions => "dc.sh4.instructions",
    DispatchAlu => "dist.sh4.dispatch.alu",
    DispatchControl => "dist.sh4.dispatch.control",
    DispatchTransfer => "dist.sh4.dispatch.transfer",
    DispatchFpu => "dist.sh4.dispatch.fpu",
    FpDouble => "dist.sh4.fp_mode.double",
    FpSingleChop => "dist.sh4.fp_mode.single_chop",
    FpSingleNearest => "dist.sh4.fp_mode.single_nearest",
    FpAddSub => "dist.sh4.fp_op.add_sub",
    FpMultiply => "dist.sh4.fp_op.multiply",
    FpDivide => "dist.sh4.fp_op.divide",
    FpCompare => "dist.sh4.fp_op.compare",
    FpMemory => "dist.sh4.fp_op.memory",
    FpMove => "dist.sh4.fp_op.move",
    FpMac => "dist.sh4.fp_op.mac",
    FpInnerProduct => "dist.sh4.fp_op.inner_product",
    FpTransform => "dist.sh4.fp_op.transform",
    FpTruncate => "dist.sh4.fp_op.truncate",
    FpOther => "dist.sh4.fp_op.other",
    ProbeInstructions => "dc.sh4.probe_instructions",
    PollProbes => "dc.sh4.poll_probes",
    PollTurns => "dc.sh4.poll_turns",
    PollCycles => "dc.sh4.poll_cycles",
    CpuSleepCycles => "dc.sh4.sleep_cycles",
    BiosTraps => "dc.reios.traps",
    TimerUnderflows => "dc.tmu.underflows",
    UtlbLookups => "dc.mmu.utlb_lookups",
    ItlbFills => "dc.mmu.itlb_fills",
    BusReads => "dc.bus.reads",
    BusWrites => "dc.bus.writes",
    DmaManualBytes => "dist.dma.bytes.manual",
    DmaChannel2Bytes => "dist.dma.bytes.channel2",
    DmaSortBytes => "dist.dma.bytes.sort",
    DmaPvrBytes => "dist.dma.bytes.pvr",
    DmaSoundBytes => "dist.dma.bytes.sound",
    DmaAicaBytes => "dist.dma.bytes.aica_internal",
    DmaGdromBytes => "dist.dma.bytes.gdrom",
    DmaMapleBytes => "dist.dma.bytes.maple_reply",
    MapleDescriptors => "dc.maple.descriptors",
    MapleCommands => "dc.maple.commands",
    MapleTimeouts => "dc.maple.timeouts",
    GdromAtaCommands => "dc.gdrom.ata_commands",
    GdromPackets => "dc.gdrom.packets",
    GdromPioWords => "dc.gdrom.pio_words",
    GdromCddaSectors => "dc.gdrom.cdda_sectors",
    MediaSectorsRead => "dc.media.sectors_read",
    MediaHunksDecoded => "dc.media.hunks_decoded",
    ArmBlocks => "dc.arm7.blocks",
    ArmCycles => "dc.arm7.cycles",
    AicaMixes => "dc.aica.mixes",
    AicaVoiceSteps => "dc.aica.voice_steps",
    AicaAdpcmDecodes => "dc.aica.adpcm_decodes",
    AicaDspSteps => "dc.aica.dsp_steps",
    PvrTriangles => "dc.pvr.triangles",
    PvrPixels => "dc.pvr.pixels",
    PvrSamples => "dc.pvr.samples",
}

const N: usize = NAMES.len();
thread_local! {
    static COUNTS: [Cell<u64>; N] = const { [const { Cell::new(0) }; N] };
}

#[inline]
pub(crate) fn add(counter: Counter, amount: u64) {
    COUNTS.with(|counts| {
        let slot = &counts[counter as usize];
        slot.set(slot.get().wrapping_add(amount));
    });
}

pub(crate) type Work = [u64; N];

pub(crate) fn take_work() -> Work {
    COUNTS.with(|counts| std::array::from_fn(|i| counts[i].replace(0)))
}

pub(crate) fn merge(work: Work) {
    COUNTS.with(|counts| {
        for (slot, value) in counts.iter().zip(work) {
            slot.set(slot.get().wrapping_add(value));
        }
    });
}

pub(crate) fn bar_step(reverse: bool) {
    let direction = if reverse {
        Counter::BarReverse
    } else {
        Counter::BarForward
    };
    add(direction, 1);
}

pub(crate) fn console_frame(cycles: u32, samples: usize) {
    add(Counter::Frames, 1);
    add(Counter::CpuCycles, cycles.into());
    add(Counter::AudioSamples, samples as u64);
}

/// Drain counts for the current thread, including zeroes for idle buckets.
pub fn take() -> [(&'static str, u64); N] {
    let work = take_work();
    std::array::from_fn(|i| (NAMES[i], work[i]))
}
