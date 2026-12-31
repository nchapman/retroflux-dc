//! SH-4 execution. Flycast 6c97987, core/hw/sh4/{interpr,sh4_core_regs.cpp,
//! sh4_interrupts.cpp,sh4_if.h}. See PLAN.md for attribution and license.

mod alu;
mod control;
#[cfg(test)]
mod differential;
mod division;
mod fpu;
mod lap;
mod recompiler;
pub(crate) mod reios;
mod standstill;
#[cfg(test)]
mod tests;
mod threaded;
mod timing;
mod transfer;

pub(crate) use lap::{Counter, Lap, Place, Still};
pub(crate) use recompiler::{FOLLOWS, Recompiler};
pub(crate) use standstill::Standstill;
pub(crate) use threaded::BlockCache;

use control::Flow;
use timing::Handler;
pub(crate) use timing::Timing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Fault {
    TlbRead = 0x40,
    TlbWrite = 0x60,
    InitialWrite = 0x80,
    ProtectionRead = 0xa0,
    ProtectionWrite = 0xc0,
    Read = 0xe0,
    Write = 0x100,
    Illegal = 0x180,
    SlotIllegal = 0x1a0,
    Disabled = 0x800,
    SlotDisabled = 0x820,
    // Not a guest exception. The access needs the devices' clock, which is
    // behind the CPU's. It had no effect and is to be repeated.
    Clock = 0xffff_fffd,
    FatalReturnSlot = 0xffff_fffe,
    Unsupported = 0xffff_ffff,
}

crate::snapshot::record!(Registers {pc,r,bank,sr,ssr,spc,sgr,gbr,vbr,dbr,pr,mach,macl,fr,xf,fpul,fpscr}
 skip {t}
 check |c| c.sr & !SR_MASK == 0 => crate::snapshot::invalid("reserved SH-4 status bits"));
crate::snapshot::record!(Cpu {regs,timing,sleeping}
 skip {fault,scratch_t,scratch_target,scratch_link,scratch_chain,scratch_epoch});

/// The size of the pages that `Bus::starts_block` is about.
pub(crate) const CODE_PAGE: u32 = 1 << 14;

/// What Flycast charges to find a page in the tables of Windows CE.
pub(crate) const TABLE_WALK: u32 = 164;

/// Stands for the end of a block that just goes on with the next instruction,
/// as if by a jump there.
const NEXT: u16 = 0xa000;

/// Whether an instruction is a branch with a slot.
fn is_delayed(op: u16) -> bool {
    op >> 13 == 5
        || op & 0xfd00 == 0x8d00
        || matches!(op, 0x000b | 0x002b)
        || matches!(op & 0xf0df, 0x400b | 0x0003)
}

impl Fault {
    fn in_slot(self) -> Self {
        match self {
            Self::Illegal => Self::SlotIllegal,
            Self::Disabled => Self::SlotDisabled,
            fault => fault,
        }
    }
}

/// See [`Bus::write_all`].
pub(crate) fn write_each(bus: &mut impl Bus, addr: u32, bytes: &[u8]) -> Result<(), Fault> {
    store_each(addr, bytes, |addr, size, value| match size {
        4 => bus.write32(addr, value),
        2 => bus.write16(addr, value as u16),
        _ => bus.write8(addr, value as u8),
    })
}

/// Split bytes in a row into the widest aligned stores: address, size, value.
pub(crate) fn store_each(
    mut addr: u32,
    mut bytes: &[u8],
    mut store: impl FnMut(u32, usize, u32) -> Result<(), Fault>,
) -> Result<(), Fault> {
    while !bytes.is_empty() {
        let n = if addr & 3 == 0 && bytes.len() >= 4 {
            4
        } else if addr & 1 == 0 && bytes.len() >= 2 {
            2
        } else {
            1
        };
        let mut word = [0; 4];
        word[..n].copy_from_slice(&bytes[..n]);
        store(addr, n, u32::from_le_bytes(word))?;
        bytes = &bytes[n..];
        addr = addr.wrapping_add(n as u32);
    }
    Ok(())
}

pub(crate) trait Bus {
    #[cfg(feature = "profile")]
    fn count_dispatch(&self, op: u16, fpscr: u32) {
        use crate::profile::{Counter, add};
        add(Counter::CpuInstructions, 1);
        let group = match timing::handler(op) {
            Handler::Alu => Counter::DispatchAlu,
            Handler::Transfer => Counter::DispatchTransfer,
            Handler::Control => Counter::DispatchControl,
            Handler::Fpu => {
                fpu::count_dispatch(op, fpscr);
                Counter::DispatchFpu
            }
        };
        add(group, 1);
    }
    fn read8(&mut self, addr: u32) -> Result<u8, Fault>;
    fn read16(&mut self, addr: u32) -> Result<u16, Fault>;
    fn read32(&mut self, addr: u32) -> Result<u32, Fault>;
    fn write8(&mut self, addr: u32, value: u8) -> Result<(), Fault>;
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), Fault>;
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), Fault>;
    /// Store bytes in a row, each as part of the widest store that fits.
    fn write_all(&mut self, addr: u32, bytes: &[u8]) -> Result<(), Fault>
    where
        Self: Sized,
    {
        write_each(self, addr, bytes)
    }
    fn read64(&mut self, addr: u32) -> Result<u64, Fault> {
        let lo = self.read32(addr)?;
        let hi = self.read32(addr.wrapping_add(4))?;
        Ok(u64::from(hi) << 32 | u64::from(lo))
    }
    fn write64(&mut self, addr: u32, value: u64) -> Result<(), Fault> {
        self.write32(addr, value as u32)?;
        self.write32(addr.wrapping_add(4), (value >> 32) as u32)
    }
    fn peek_code(&self, _addr: u32) -> Option<u16> {
        None
    }
    /// The instruction at an address, if finding it changes nothing.
    fn code_word(&self, _addr: u32) -> Option<u16> {
        None
    }
    /// Map the page that was just missed if the guest's own tables have it, as
    /// Flycast does for Windows CE. `thread` is what its kernel keeps in R4 of
    /// the other bank. Returns the address that was missed.
    fn resolve_miss(&mut self, _thread: u32) -> Option<u32> {
        None
    }
    /// What it cost the BIOS to find pages itself since the last time.
    fn take_walks(&mut self) -> u32 {
        0
    }
    /// The slot of the last branch of a block, if that is in the next page and
    /// `find_code` has found it.
    fn compiled_slot(&self) -> Option<u16> {
        None
    }
    /// Look up the pages of a block that is about to start.
    fn find_code(&mut self, _pc: u32) -> Result<(), Fault> {
        Ok(())
    }
    /// Answer a system call of Windows CE in place of its kernel, if Flycast
    /// does. Returns the result if so, and what looking cost.
    fn windows_ce_call(&mut self, _call: u32, _args: [u32; 2], _thread: u32) -> (Option<u32>, u32) {
        (None, 0)
    }
    /// A block starts at an address, or goes on there in another page.
    fn starts_block(&mut self, _pc: u32) {}
    fn fetch(&mut self, addr: u32) -> Result<u16, Fault> {
        self.read16(addr)
    }
    fn cache(&mut self, _op: u16, _addr: u32) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn bios(&mut self, _cpu: &mut Cpu) -> Result<(), Fault> {
        Err(Fault::Unsupported)
    }
    fn gd_start(&mut self, value: u32) -> Result<(), Fault> {
        self.write32(0xa05f_74f4, value)
    }
    fn interrupt(&self) -> Option<(u8, u32)> {
        None
    }
    /// Whether the guest maps pages, which makes memory operations slower.
    fn mapped(&self) -> bool {
        false
    }
    fn event(&mut self, _offset: u32, _value: u32) {}
    fn status(&mut self, _sr: u32) {}
}

const BLOCKED: u32 = 1 << 28;
const PRIVILEGED_BANK: u32 = 3 << 29;
const SR_MASK: u32 = 0x7000_83f3;

/// Registers as one block of words, so that generated code can name them.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Registers {
    r: [u32; 16],
    fr: [u32; 16],
    xf: [u32; 16],
    pub(crate) pc: u32,
    sr: u32,
    pr: u32,
    mach: u32,
    macl: u32,
    fpul: u32,
    fpscr: u32,
    // T of SR while generated code runs. Zero otherwise.
    t: u32,
    gbr: u32,
    bank: [u32; 8],
    ssr: u32,
    spc: u32,
    sgr: u32,
    vbr: u32,
    dbr: u32,
}

impl Default for Registers {
    fn default() -> Self {
        Self {
            pc: 0xa000_0000,
            sr: 0x7000_00f0,
            fpscr: 0x40001,
            ..bytemuck::Zeroable::zeroed()
        }
    }
}

#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cpu {
    regs: Registers,
    timing: Timing,
    pub(crate) sleeping: bool,
    // Why a threaded block stopped inside, or no fault if its code changed.
    pub(super) fault: Option<(Option<Fault>, u16, usize, i32)>,
    pub(super) scratch_t: u8,
    pub(super) scratch_target: u32,
    pub(super) scratch_link: u32,
    pub(super) scratch_chain: u32,
    pub(super) scratch_epoch: u32,
}

impl std::ops::Deref for Cpu {
    type Target = Registers;

    #[inline(always)]
    fn deref(&self) -> &Registers {
        &self.regs
    }
}

impl std::ops::DerefMut for Cpu {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Registers {
        &mut self.regs
    }
}

impl From<Registers> for Cpu {
    fn from(regs: Registers) -> Self {
        Self {
            regs,
            ..Self::default()
        }
    }
}

impl Cpu {
    pub(crate) fn set_sr(&mut self, value: u32) {
        let old = self.sr;
        self.sr = value & SR_MASK;
        self.update_bank(old);
    }

    fn update_bank(&mut self, old: u32) {
        let banked = |sr: u32| sr & PRIVILEGED_BANK == PRIVILEGED_BANK;
        if banked(old) != banked(self.sr) {
            let regs = &mut self.regs;
            regs.r[..8].swap_with_slice(&mut regs.bank);
        }
    }

    fn set_fpscr(&mut self, value: u32) {
        if (value ^ self.fpscr) & (1 << 21) != 0 {
            let regs = &mut self.regs;
            std::mem::swap(&mut regs.fr, &mut regs.xf);
        }
        // Flycast clears cause bits at status writes rather than on the next FPU op.
        self.fpscr = value & !0x3f000;
    }

    fn enter(&mut self, bus: &mut impl Bus, return_pc: u32, vector: u32) {
        self.ssr = self.sr;
        self.spc = return_pc;
        self.sgr = self.r[15];
        self.set_sr(self.sr | BLOCKED | PRIVILEGED_BANK);
        bus.status(self.sr);
        self.pc = self.vbr.wrapping_add(vector);
        self.sleeping = false;
    }

    /// Whether there is no interrupt that it would leave for later.
    pub(crate) fn takes_interrupts(&self) -> bool {
        self.sr & (BLOCKED | 0xf0) == 0
    }

    /// The pending interrupt that the CPU would take now.
    pub(crate) fn accepted(&self, bus: &impl Bus) -> Option<u32> {
        let (level, event) = bus.interrupt()?;
        let open = self.sr & BLOCKED == 0 && u32::from(level) > (self.sr >> 4) & 15;
        open.then_some(event)
    }

    #[cfg(test)]
    pub(crate) fn set_general(&mut self, values: impl IntoIterator<Item = (usize, u32)>) {
        for (i, value) in values {
            self.r[i] = value;
        }
    }

    pub(crate) fn poll_interrupt(&mut self, bus: &mut impl Bus) {
        if let Some(event) = self.accepted(bus) {
            bus.event(0x28, event);
            self.enter(bus, self.pc, 0x600);
        }
    }

    #[inline(always)]
    fn fetch(&mut self, bus: &mut impl Bus) -> Result<u16, Fault> {
        if self.pc & 1 != 0 {
            return Err(Fault::Read);
        }
        let op = bus.fetch(self.pc)?;
        self.pc = self.pc.wrapping_add(2);
        Ok(op)
    }

    #[inline(always)]
    fn execute(&mut self, bus: &mut impl Bus, op: u16) -> Result<Flow, Fault> {
        #[cfg(feature = "profile")]
        bus.count_dispatch(op, self.fpscr);
        match timing::handler(op) {
            Handler::Alu => {
                self.alu(op);
            }
            Handler::Transfer => {
                self.transfer(op, bus)?;
            }
            Handler::Control => return self.control(op, bus),
            Handler::Fpu => {
                if self.sr & 0x8000 != 0 && Self::fpu_name(op).is_some() {
                    return Err(Fault::Disabled);
                }
                self.fpu(op, bus)?;
            }
        }
        Ok(Flow::Next)
    }

    // Flycast dyna/ssa.{h,cpp}, Copyright 2019 flyinghead, GPL-2.0-or-later.
    // The pinned block optimizer includes up to five local BRA/NOP
    // trampolines in the issuing block. It charges the branch path first,
    // or the sequential path if the branch path had no trampoline, even
    // when execution follows the other edge. Behind a call, a return or a
    // trap it charges what the block would fall through to. A block that
    // reaches its cycle limit ends in `NEXT`.
    fn fold_exits(&mut self, bus: &impl Bus, pc: u32, op: u16) -> u32 {
        let mut cycles = 0;
        let selected_pc = self.pc;
        let mut follow = |mut addr: u32, charge: bool| {
            let mut folded = false;
            for _ in 0..5 {
                if addr >> 12 != pc >> 12 || addr & 4095 > 4092 {
                    break;
                }
                let Some(branch) = bus.peek_code(addr) else {
                    break;
                };
                if branch >> 12 != 10 || branch == 0xaffe {
                    break;
                }
                let Some(slot @ (0 | 9)) = bus.peek_code(addr + 2) else {
                    break;
                };
                folded = true;
                if charge {
                    cycles += self.timing.charge(branch) + self.timing.charge(slot);
                }
                let displacement = i32::from((branch << 4) as i16) >> 3;
                addr = addr.wrapping_add_signed(4 + displacement);
            }
            (addr, folded)
        };
        if op & 0xf900 == 0x8900 {
            let target = pc.wrapping_add_signed(4 + i32::from(op as i8) * 2);
            let after = pc.wrapping_add(if op & 0x400 == 0 { 2 } else { 4 });
            let (taken, folded) = follow(target, true);
            let (fall, _) = follow(after, !folded);
            // Both can be the same place.
            self.pc = if selected_pc == after { fall } else { taken };
        } else if op >> 13 == 5 || matches!(op & 0xf0ff, 0x406a | 0x4066) {
            self.pc = follow(selected_pc, true).0;
        } else if matches!(op & 0xf0ff, 0x400e | 0x4007) {
            let after = pc.wrapping_add(2);
            let next = follow(after, true).0;
            if selected_pc == after {
                self.pc = next;
            } else {
                // An interrupt came first, and returns there.
                self.spc = next;
            }
        } else {
            follow(pc.wrapping_add(if is_delayed(op) { 4 } else { 2 }), true);
        }
        cycles
    }

    /// The next instruction, and the state of the block that it is in.
    #[inline(always)]
    pub(crate) fn position(&self) -> (u32, &Timing) {
        (self.pc, &self.timing)
    }

    /// Cycles issued in the current block, none where one starts.
    #[inline(always)]
    pub(crate) fn in_block(&self) -> u32 {
        self.timing.elapsed()
    }

    /// Whether an instruction loads the whole status register.
    pub(crate) fn loads_status(op: u16) -> bool {
        op == 0x002b || matches!(op & 0xf0ff, 0x400e | 0x4007)
    }

    /// What the kernel of Windows CE keeps about the running thread.
    pub(crate) fn kernel_thread(&self) -> u32 {
        self.bank[4]
    }

    pub(crate) fn is_delayed(op: u16) -> bool {
        is_delayed(op)
    }

    /// Whether the block at an address goes on to the end of its page.
    pub(crate) fn reaches_page_end(bus: &impl Bus, mut pc: u32) -> bool {
        let mut cpu = Self::default();
        while pc & 4095 != 4094 {
            let Some(op) = bus.code_word(pc) else {
                return false;
            };
            let cost = cpu.charge(bus, op);
            let ends = is_delayed(op) || timing::ends_block(op) || !timing::defined(op);
            if ends || cpu.timing.reaches_limit(cost) {
                return false;
            }
            cpu.timing.retire(cost, false);
            pc += 2;
        }
        true
    }

    /// What the rest of a block costs from an instruction on, as `issue` will
    /// charge it, and which instruction ends it. `None` if there is no code.
    pub(crate) fn rest_of_block(
        bus: &impl Bus,
        mut pc: u32,
        timing: &Timing,
    ) -> Option<(u32, u16)> {
        let mut cpu = Self {
            timing: timing.clone(),
            ..Self::default()
        };
        let mut total = 0;
        loop {
            let op = bus.code_word(pc)?;
            let mut cost = cpu.charge(bus, op);
            let after = pc.wrapping_add(2);
            let delayed = is_delayed(op);
            if delayed {
                cost += cpu.charge(bus, bus.code_word(after)?);
            }
            total += cost;
            if !timing::defined(op) {
                // It ends the block, which costs something in any case.
                let nothing = timing.elapsed() + total == 0;
                return Some((total + u32::from(nothing), op));
            }
            let last = if delayed || timing::ends_block(op) {
                op
            } else if cpu.timing.reaches_limit(cost) {
                NEXT
            } else if after & 4095 == 0 && bus.mapped() {
                return Some((total, NEXT));
            } else {
                cpu.timing.retire(cost, false);
                pc = after;
                continue;
            };
            cpu.pc = if op >> 13 == 5 {
                pc.wrapping_add_signed(4 + (i32::from((op << 4) as i16) >> 3))
            } else {
                after
            };
            return Some((total + cpu.fold_exits(bus, pc, last), last));
        }
    }

    #[inline(always)]
    fn charge(&mut self, bus: &impl Bus, op: u16) -> u32 {
        if bus.mapped() {
            self.timing.charge_mapped(op)
        } else {
            self.timing.charge(op)
        }
    }

    // Both paths execute the same instructions. The interpreter charges on
    // return from handlers (slot first); the decoder charges in fetch order.
    #[inline(always)]
    fn issue<const BLOCK: bool>(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        let pc = self.pc;
        if BLOCK && (self.timing == Timing::default() || pc.is_multiple_of(CODE_PAGE)) {
            bus.starts_block(pc);
        }
        let op = self.fetch(bus)?;
        let mut cycles = if BLOCK { self.charge(bus, op) } else { 0 };
        let mut flow = self.execute(bus, op)?;
        // BF/S and BT/S include the slot in the block even on fallthrough.
        if BLOCK && op & 0xfd00 == 0x8d00 && matches!(flow, Flow::Next) {
            flow = Flow::Delayed {
                target: self.pc.wrapping_add(2),
                link: None,
                restore: false,
            };
        }
        let delayed = matches!(flow, Flow::Delayed { .. });
        if let Flow::Delayed {
            target,
            link,
            restore,
        } = flow
        {
            let old = self.sr;
            // Flycast's ExecuteDelayslot_RTE treats slot exceptions as fatal.
            // Fetch with the old privilege, then expose SSR without swapping banks.
            let compiled = if BLOCK && self.pc & 4095 == 0 && bus.mapped() {
                bus.compiled_slot()
            } else {
                None
            };
            let slot = if let Some(slot) = compiled {
                self.pc = self.pc.wrapping_add(2);
                Ok(slot)
            } else {
                self.fetch(bus)
            };
            let slot = slot.map_err(|fault| {
                if restore {
                    Fault::FatalReturnSlot
                } else {
                    fault.in_slot()
                }
            })?;
            if restore {
                self.sr = self.ssr & SR_MASK;
                bus.status(self.sr);
            }
            self.execute(bus, slot)
                .and_then(|flow| match flow {
                    Flow::Next => Ok(()),
                    _ => Err(Fault::SlotIllegal),
                })
                .map_err(|fault| {
                    if restore {
                        self.sr = old;
                        bus.status(old);
                        Fault::FatalReturnSlot
                    } else {
                        fault.in_slot()
                    }
                })?;
            cycles += self.charge(bus, slot);
            self.pc = target;
            if let Some(address) = link {
                self.pr = address;
            }
            if restore {
                self.update_bank(old);
                self.poll_interrupt(bus);
            }
        }
        if BLOCK {
            let end = delayed || timing::ends_block(op);
            if end {
                cycles += self.fold_exits(bus, pc, op);
            } else if self.timing.reaches_limit(cycles) {
                cycles += self.fold_exits(bus, pc, NEXT);
            }
            // A translated block stays within its page.
            let end = end || self.pc & 4095 == 0 && bus.mapped();
            self.timing.retire(cycles, end);
        } else {
            cycles += self.charge(bus, op);
        }
        Ok(cycles)
    }

    #[cfg(test)]
    pub(crate) fn step(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        self.retire::<false>(bus)
    }

    #[inline(always)]
    pub(crate) fn step_decoded(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        self.retire::<true>(bus)
    }

    /// Find the next block of a guest that maps pages. Flycast does before it
    /// looks at the time, so no interrupt comes between a jump and what that
    /// raises. Returns what it costs.
    #[inline(never)]
    pub(super) fn find_block(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        let mut cost = 0;
        if self.pc & 1 != 0 {
            let args = [self.r[4], self.r[5]];
            let (result, cycles) = bus.windows_ce_call(self.pc, args, self.bank[4]);
            cost += cycles;
            if let Some(result) = result {
                self.r[0] = result;
                self.pc = self.pr;
            } else {
                self.raise(bus, self.pc, Fault::Read)?;
            }
        }
        // The page of the block, and at times that of the slot at its end.
        for _ in 0..3 {
            if self.pc & 1 != 0 {
                break;
            }
            let Err(fault) = bus.find_code(self.pc) else {
                break;
            };
            let missed = matches!(fault, Fault::TlbRead);
            if missed && bus.resolve_miss(self.bank[4]).is_some() {
                cost += TABLE_WALK;
            } else {
                self.raise(bus, self.pc, fault)?;
                break;
            }
        }
        Ok(cost)
    }

    /// Take an exception, unless that is impossible.
    fn raise(&mut self, bus: &mut impl Bus, pc: u32, fault: Fault) -> Result<(), Fault> {
        if self.sr & BLOCKED != 0 || matches!(fault, Fault::Unsupported | Fault::FatalReturnSlot) {
            return Err(fault);
        }
        bus.event(0x24, fault as u32);
        let miss = matches!(fault, Fault::TlbRead | Fault::TlbWrite);
        self.enter(bus, pc, if miss { 0x400 } else { 0x100 });
        Ok(())
    }

    #[inline(always)]
    fn retire<const BLOCK: bool>(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        if !BLOCK || !bus.mapped() {
            return self.retire_found::<BLOCK>(bus);
        }
        if self.pc & 1 != 0 {
            return self.find_block(bus);
        }
        let cycles = self.retire_found::<BLOCK>(bus)? + bus.take_walks();
        if self.timing != Timing::default() || self.sleeping {
            return Ok(cycles);
        }
        Ok(cycles + self.find_block(bus)?)
    }

    #[inline(always)]
    fn retire_found<const BLOCK: bool>(&mut self, bus: &mut impl Bus) -> Result<u32, Fault> {
        let pc = self.pc;
        // Issuing an instruction charges for it before it can fault.
        let before = self.timing.clone();
        let mut walks = 0;
        let result = loop {
            let result = self.issue::<BLOCK>(bus);
            // An instruction needs up to four pages. More misses than that are
            // of pages that push each other out, or that are not valid.
            let missed = matches!(result, Err(Fault::TlbRead | Fault::TlbWrite));
            if !missed || walks == 4 * TABLE_WALK {
                break result;
            }
            let Some(missed) = bus.resolve_miss(self.bank[4]) else {
                break result;
            };
            // As if there was no miss, but for the time.
            self.pc = pc;
            self.timing = before.clone();
            walks += TABLE_WALK;
            if BLOCK && missed == pc {
                // Flycast looks for a block before it checks the time.
                return Ok(walks);
            }
        };
        match result {
            Ok(cycles) => Ok(cycles + walks),
            Err(fault) => {
                // Flycast has charged for all of the block by then, but has
                // none if there is no code.
                let cost = if BLOCK {
                    Self::rest_of_block(bus, pc, &before).map_or(0, |(cost, _)| cost)
                } else {
                    5
                };
                self.raise(bus, pc, fault)?;
                if BLOCK {
                    self.timing = Timing::default();
                }
                Ok(cost + walks)
            }
        }
    }
}
