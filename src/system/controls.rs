//! Lab controls belong to a replay, not to the checkpoint it imports.
use super::Dreamcast;
use crate::frontend::CPU;
use retroflux_sdk::CoreOption;

pub(crate) const OPTION: CoreOption = CoreOption::new(
    "retroflux_dc_timing",
    "Lab timing control (interpreter only, reload required)",
    "exact",
    &[
        "exact",
        "sh4-cost-95",
        "sh4-cost-105",
        "sh4-cost-99",
        "sh4-cost-101",
        "render-95",
        "render-105",
        "arm-95",
        "arm-105",
        "aica-99",
        "aica-101",
    ],
)
.startup_only();

/// Scale work, retaining fractions across even one-cycle instructions. The
/// scheduler needs the inverse: when can this device next raise an interrupt?
#[derive(Clone, Copy)]
pub(crate) struct Clock {
    percent: u32,
    fraction: u32,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new(100)
    }
}

impl Clock {
    fn new(percent: u32) -> Self {
        Self {
            percent,
            fraction: 0,
        }
    }

    pub(super) fn adjusted(self) -> bool {
        self.percent != 100
    }

    pub(crate) fn advance(&mut self, cycles: u32) -> u32 {
        let work = u64::from(cycles) * u64::from(self.percent) + u64::from(self.fraction);
        self.fraction = (work % 100) as u32;
        (work / 100).min(u64::from(u32::MAX)) as u32
    }

    pub(crate) fn until(self, remaining: u32) -> u32 {
        (remaining * 100)
            .saturating_sub(self.fraction)
            .div_ceil(self.percent)
    }
}

impl Dreamcast {
    pub(crate) fn configure_timing(
        &mut self,
        options: &[(&str, &str)],
    ) -> Result<(), &'static str> {
        let Some(&(_, value)) = options.iter().find(|&&(key, _)| key == OPTION.key) else {
            return Ok(());
        };
        match value {
            "exact" => (),
            _ if !options.contains(&(CPU, "interpreter")) => {
                return Err("Lab timing controls require retroflux_dc_cpu=interpreter");
            }
            "sh4-cost-95" => self.sh4_cost = Clock::new(95),
            "sh4-cost-105" => self.sh4_cost = Clock::new(105),
            "sh4-cost-99" => self.sh4_cost = Clock::new(99),
            "sh4-cost-101" => self.sh4_cost = Clock::new(101),
            "render-95" => self.board.pvr.render_clock = Clock::new(95),
            "render-105" => self.board.pvr.render_clock = Clock::new(105),
            "arm-95" => self.board.sound.settle().arm_budget = 486,
            "arm-105" => self.board.sound.settle().arm_budget = 538,
            "aica-99" => self.board.sound.sample_clock = Clock::new(99),
            "aica-101" => self.board.sound.sample_clock = Clock::new(101),
            _ => return Err("unknown Lab timing control"),
        }
        Ok(())
    }

    // A new window starts without the previous window's rounding residue.
    pub(super) fn inherit_clocks(&mut self, old: &Self) {
        self.sh4_cost = Clock::new(old.sh4_cost.percent);
        self.board.pvr.render_clock = Clock::new(old.board.pvr.render_clock.percent);
        self.board.sound.sample_clock = Clock::new(old.board.sound.sample_clock.percent);
        self.board.sound.settle().arm_budget = old.board.sound.arm_budget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sh4::Bus;
    use crate::system::{ENTRY, tests::counter};

    #[test]
    fn controls_require_the_interpreter() {
        let mut dc = counter();
        dc.configure_timing(&[(CPU, "recompiler"), (OPTION.key, "exact")])
            .unwrap();
        assert!(
            dc.configure_timing(&[(CPU, "recompiler"), (OPTION.key, "render-95")])
                .is_err()
        );
    }

    #[test]
    fn fractional_work_and_deadlines_agree_across_slices() {
        for percent in [95, 99, 100, 101, 105] {
            let mut clock = Clock::new(percent);
            let mut total = 0;
            for cycles in 1..=448 {
                total += clock.advance(cycles);
                assert_eq!(total, (cycles * (cycles + 1) / 2) * percent / 100);
                let deadline = clock.until(4535);
                let mut split = clock;
                let before = split.advance(deadline - 1);
                assert!(before < 4535 && before + split.advance(1) >= 4535);
            }
        }
    }

    #[test]
    fn faster_sound_cannot_skip_an_interrupt_between_board_ticks() {
        let mut sound = crate::sound::Deferred::default();
        sound.advance_scheduled(92, false, || [0; 2]);
        sound.sample_clock = Clock::new(101);
        // 4443 sample clocks left. The 4400th board tick crosses from
        // 4442 to 4444, so only the first 4399 ticks are quiet.
        assert_eq!(sound.cycles_to_sample(), 4399);
        sound.advance_scheduled(4399, false, || panic!("early sample"));
        sound.advance_scheduled(1, true, || [0; 2]);
        assert_eq!(sound.drain_audio().count(), 1);
    }

    #[test]
    fn independent_clocks_after_exact_restore() {
        let mut source = counter();
        // ARM7: add one; store the count in wave RAM; loop.
        for (addr, word) in [
            (0x0080_0000, 0xe280_0001),
            (0x0080_0004, 0xe581_0100),
            (0x0080_0008, 0xeaff_fffc),
        ] {
            source.board.write32(addr, word).unwrap();
        }
        source.board.write8(0x0070_2c00, 0).unwrap();
        source.run_cycles(2000).unwrap();
        source.board.write32(0x005f_8014, 1).unwrap();
        let initial = source.board.read32(ENTRY + 20).unwrap();
        let state = source.save_state().unwrap();
        let measure = |dc: &mut Dreamcast| {
            let render = dc.board.pvr.cycles_to_callback();
            // Nine more board slices (4032 cycles) have elapsed. Only the
            // faster render has raised all three render-done interrupts.
            dc.run_cycles(4000).unwrap();
            let irq = dc.board.read32(0xa05f_6900).unwrap() & 7;
            assert_eq!(irq, if render < 4032 { 7 } else { 0 });
            dc.run_cycles(4535 * 100 - 4000).unwrap();
            [
                dc.board.read32(ENTRY + 20).unwrap(),
                render,
                dc.board.read32(0x0080_0100).unwrap(),
                dc.drain_audio().count() as u32,
            ]
        };
        let baseline = measure(&mut source);
        assert_eq!(baseline[1], 4096);
        assert_eq!(baseline[3], 100);
        for &value in OPTION.values {
            let mut dc = counter();
            dc.configure_timing(&[(CPU, "interpreter"), (OPTION.key, value)])
                .unwrap();
            dc.reset();
            dc.restore_state(&state).unwrap();
            assert!(dc.save_state().unwrap() == state);
            let observed = measure(&mut dc);
            let mut expected = baseline;
            match value {
                "exact" => (),
                "sh4-cost-95" | "sh4-cost-99" | "sh4-cost-101" | "sh4-cost-105" => {
                    let percent: u32 = value["sh4-cost-".len()..].parse().unwrap();
                    let scaled = (baseline[0] - initial) * 100 / percent;
                    // The checkpoint and two run boundaries can split a loop.
                    assert!(
                        observed[0].abs_diff(initial + scaled) <= 3,
                        "{value}: {observed:?}"
                    );
                    expected[0] = observed[0];
                }
                "render-95" => expected[1] = 409600u32.div_ceil(95),
                "render-105" => expected[1] = 409600u32.div_ceil(105),
                "arm-95" => expected[2] = (486 * 100) / 24 + 1,
                "arm-105" => expected[2] = (538 * 100) / 24 + 1,
                "aica-99" | "aica-101" => {
                    expected[3] = if value == "aica-99" { 99 } else { 101 };
                    expected[2] = (512 * expected[3]) / 24 + 1;
                }
                _ => unreachable!(),
            }
            assert_eq!(observed, expected, "{value}");
        }
    }
}
