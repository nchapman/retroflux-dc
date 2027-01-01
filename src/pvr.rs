//! Dreamcast CLX2. See docs/pvr.md for upstream references and bus contract.
mod framebuffer;
mod gpu;
mod overlap;
mod refresh;
mod state;
mod ta;
#[cfg(test)]
mod tests;
mod vram;

use crate::timeline::{Span, span};
pub(crate) use framebuffer::Scanout;
use framebuffer::Surface;
pub(crate) use gpu::{Drawer, Gpu, Loan};
use ta::Ta;
pub(crate) use vram::Vram;

#[derive(Clone)]
pub(crate) struct Pvr {
    regs: Box<[u32]>,
    line: u32,
    phase: u32,
    deferred: u32,
    callback: u32,
    display: DisplayWatch,
    refresh: refresh::Refresh,
    remaining: Option<u32>,
    #[cfg(feature = "timing-controls")]
    pub(crate) render_clock: crate::system::controls::Clock,
    pending: Option<Surface>,
    /// Whether a rendered screen also goes to VRAM, as on the console, rather
    /// than only to the display. A setting of the host's, not machine state.
    copies_screens: bool,
    /// Rendered 565 textures, latest last, while screens are not copied. See
    /// `Surface::packed_texture`.
    packed_textures: Vec<u32>,
    queue: overlap::Queue,
    ta: Ta,
    yuv: Vec<u8>,
    yuv_ready: bool,
}

// Renderer_if.cpp: watch the narrow framebuffer aperture until vblank.
// Once presented, an unchanged image is still available on duplicate fields.
#[derive(Clone, Default)]
struct DisplayWatch {
    start: u32,
    end: u32,
    dirty: bool,
    rendered: bool,
    presented: bool,
    write_address: Option<u32>,
    queued: Option<Scanout>,
    image: Option<Scanout>,
}
crate::snapshot::record!(DisplayWatch { start,end,dirty,rendered,presented,write_address,queued,image }
    check |w| w.write_address.is_none_or(|a| a & !0xfffffc == 0) && w.start < 0x800000 && (w.start..=w.start+1024*2046*4).contains(&w.end)
    => crate::snapshot::invalid("framebuffer watch range"));

impl Default for Pvr {
    fn default() -> Self {
        let mut p = Self {
            regs: vec![0; 0x8000 / 4].into_boxed_slice(),
            line: 0,
            phase: 0,
            deferred: 0,
            callback: 1,
            display: DisplayWatch::default(),
            refresh: Default::default(),
            remaining: None,
            #[cfg(feature = "timing-controls")]
            render_clock: Default::default(),
            pending: None,
            copies_screens: true,
            packed_textures: Vec::new(),
            queue: Default::default(),
            ta: Ta::default(),
            yuv: Vec::new(),
            yuv_ready: false,
        };
        for (addr, value) in [
            (0, 0x17fd11db),
            (4, 17),
            (8, 7),
            (0x7c, 0x7df77),
            (0x80, 7),
            (0x98, 0x402000),
            (0xa0, 32),
            (0xa4, 31),
            (0xa8, 0x15f28997),
            (0xc8, 0x031d0000),
            (0xcc, 0x150104),
            (0xd4, 0x7e0345),
            (0xd8, 0x1060359),
            (0xdc, 0x1500104),
            (0xe0, 0x07f1933f),
            (0xe8, 0x108),
            (0xec, 0x9d),
            (0xf0, 0x150015),
            (0xf4, 0x400),
            (0x110, 0x90639),
            (0x11c, 255),
        ] {
            p.regs[addr / 4] = value;
        }
        p
    }
}

impl Pvr {
    /// Find a GPU now rather than at the first render.
    pub(crate) fn open_gpu(&mut self) -> Result<(), String> {
        self.queue.gpu = Some(Gpu::open()?);
        Ok(())
    }

    /// Draw on this one from now on.
    pub(crate) fn set_gpu(&mut self, gpu: Gpu) {
        self.queue.gpu = Some(gpu);
    }

    /// Keep the device and setting of a machine being replaced.
    pub(crate) fn inherit_host(&mut self, old: &Self) {
        self.queue.gpu.clone_from(&old.queue.gpu);
        self.copies_screens = old.copies_screens;
    }

    /// Whether to copy rendered screens to VRAM from now on.
    pub(crate) fn copy_screens(&mut self, on: bool) {
        self.copies_screens = on;
    }

    pub(crate) fn read(&self, addr: u32) -> u32 {
        self.regs[(addr as usize & 0x7ffc) / 4]
    }

    pub(crate) fn write(&mut self, addr: u32, mut value: u32, vram: &mut Vram) {
        let addr = addr & 0x7ffc;
        // Observe STARTRENDER in order with another submission, a swap or
        // a change to the watched display address.
        if matches!(addr, 0x14 | 0x50 | 0x54 | 0x60) {
            self.land(vram);
            self.finish_render();
        }
        // These read or write the region array in VRAM.
        if matches!(addr, 0x144 | 0x160) {
            self.land(vram);
        }
        let changed = self.read(addr) ^ value;
        match addr {
            0 | 4 | 0x150 => return,
            8 => {
                if value & 1 != 0 {
                    self.ta.reset_parser();
                }
                return;
            }
            0x14 => {
                self.display.rendered = true;
                let passes = {
                    let _span = span(Span::HostPasses);
                    self.take_passes(vram)
                };
                let bytes = passes.iter().map(|pass| pass.bytes).sum::<usize>();
                self.remaining = Some(if passes.is_empty() {
                    4096
                } else {
                    (450000 + bytes * 100).min(1500000) as u32
                });
                self.submit(vram, passes);
                self.reset_yuv();
                return;
            }
            0x144 => {
                if value >> 31 != 0 {
                    self.start_list(false, vram);
                    self.regs[0x134 / 4] = self.read(0x164);
                    self.regs[0x138 / 4] = self.read(0x128);
                }
                return;
            }
            0x160 => self.start_list(true, vram),
            0x148 => {
                value &= 0xfffff8;
                self.reset_yuv();
            }
            0x14c => self.reset_yuv(),
            0x50 | 0x54 => {
                value &= 0xfffffc;
                self.swap_display(value);
            }
            0x60 | 0x64 => {
                value &= 0x1fffffc;
                if addr == 0x60 && value & 0x1000000 == 0 {
                    self.display.write_address = Some(value);
                }
            }
            0xc8 => value &= 0x3ff33ff,
            0xd0 | 0xd8 | 0x44
                if changed & (if addr == 0x44 { 1 << 23 } else { u32::MAX }) != 0 =>
            {
                self.line = 0;
                self.phase = 0;
                self.deferred = 0;
                self.callback = 1;
                self.refresh.retime();
            }
            _ => {}
        }
        self.regs[addr as usize / 4] = value;
        if addr == 0xc8 && changed & 0x3ff33ff != 0 {
            // rescheduleSPG requests a fresh interval from the write, not
            // from the fractional position of the canceled callback.
            self.phase = 0;
            self.deferred = 0;
            self.callback = self.next_callback();
        }
        if addr == 0x5c && changed != 0 {
            self.display.dirty = false;
            self.watch_framebuffer();
        }
    }

    fn watch_framebuffer(&mut self) {
        let size = self.read(0x5c);
        let rows = ((size >> 10) & 1023) + 1;
        let pitch = (size & 1023) + ((size >> 20) & 1023);
        self.display.start = self.read(if self.read(0xd0) & 16 != 0 {
            0x54
        } else {
            0x50
        }) & 0x7fffff;
        self.display.end = self.display.start + rows * pitch * 4;
    }

    pub(crate) fn framebuffer_write(&mut self, addr: u32) {
        self.display.dirty |= (self.display.start..self.display.end).contains(&(addr & 0x7fffff));
    }

    pub(crate) fn image(&self) -> Option<&Scanout> {
        self.display.image.as_ref()
    }

    pub(crate) fn cycles_to_callback(&self) -> u32 {
        let scan = (self.callback - self.deferred) * self.line_cycles() - self.phase;
        self.remaining.map_or(scan, |timer| {
            #[cfg(feature = "timing-controls")]
            let timer = self.render_clock.until(timer);
            scan.min(timer)
        })
    }

    pub(crate) fn cycles_to_field_end(&self) -> u32 {
        let lines = ((self.read(0xd8) >> 16) & 1023) + 1;
        (lines - self.line - self.deferred) * self.line_cycles() - self.phase
    }

    // spg.cpp schedules only the next active line. In between, polling
    // SPG_STATUS sees the last callback, not the continuously moving beam.
    fn next_callback(&self) -> u32 {
        let hb = self.read(0xc8);
        if hb & 0x3000 == 0x2000 {
            return 1;
        }
        let mut next = ((self.read(0xd8) >> 16) & 1023) + 1;
        let mut consider = |line: u32| {
            let line = line & 1023;
            if line > self.line {
                next = next.min(line);
            }
        };
        for reg in [self.read(0xcc), self.read(0xdc)] {
            consider(reg);
            consider(reg >> 16);
        }
        if hb & 0x3000 == 0 {
            consider(hb);
        }
        next - self.line
    }

    fn line_cycles(&self) -> u32 {
        let clocks = (self.read(0xd8) & 1023) + 1;
        let divider = if self.read(0x44) & (1 << 23) != 0 {
            1
        } else {
            2
        };
        (clocks * 200 * divider / 27) >> ((self.read(0xd0) >> 4) & 1)
    }

    /// Advance in SH-4 cycles. Return the OR of Holly ISTNRM edges encountered.
    #[cfg(test)]
    pub(crate) fn advance(&mut self, cycles: u32, vram: &mut Vram) -> u32 {
        self.advance_scheduled(cycles, true, vram)
    }

    pub(crate) fn advance_scheduled(
        &mut self,
        cycles: u32,
        dispatch: bool,
        vram: &mut Vram,
    ) -> u32 {
        let mut irq = 0;
        if let Some(timer) = &mut self.remaining {
            #[cfg(feature = "timing-controls")]
            let cycles = self.render_clock.advance(cycles);
            *timer = timer.saturating_sub(cycles);
            if dispatch && *timer == 0 {
                self.complete_render(vram);
                irq |= 7;
            }
        }
        let period = self.line_cycles();
        let mut lines = self.deferred + cycles / period;
        self.phase += cycles % period;
        if self.phase >= period {
            self.phase -= period;
            lines += 1;
        }
        let total = ((self.read(0xd8) >> 16) & 1023) + 1;
        // Two complete fields leave the same field parity and repeat all IRQs.
        if lines >= total * 2 {
            lines = total * 2 + lines % (total * 2);
        }
        while dispatch && lines >= self.callback {
            let batch = self.callback;
            lines -= batch;
            for _ in 0..batch {
                self.line = (self.line + 1) % total;
                let vb = self.read(0xcc);
                let hb = self.read(0xc8);
                let sync = self.read(0xdc);
                if self.line == vb & 1023 {
                    irq |= 8;
                }
                if self.line == (vb >> 16) & 1023 {
                    irq |= 16;
                }
                if hb & 0x3000 == 0x2000 || (hb & 0x3000 == 0 && self.line == hb & 1023) {
                    irq |= 32;
                }
                let mut status = (self.read(0x10c) & !1023) | self.line;
                if self.line == sync & 1023 {
                    status |= 0x2000;
                }
                if self.line == (sync >> 16) & 1023 {
                    status &= !0x2000;
                }
                if self.line == 0 {
                    self.land(vram);
                    self.finish_render();
                    if !self.display.rendered && self.display.dirty && self.read(0x44) & 1 != 0 {
                        self.display.queued = None;
                        vram.put_held();
                        let frame = self.scanout(vram);
                        self.refresh.resize(frame.width, frame.height);
                        let all = [0, 0, frame.width as u32, frame.height as u32];
                        self.display.image = self.position(frame, all);
                        self.display.dirty = false;
                    }
                    // retro_rend_present only marks the field non-duplicate.
                    // video_cb reads the shared GL target after emu.render(),
                    // including any later TA draw before this vblank.
                    if self.display.presented
                        && let Some(frame) = &self.display.queued
                    {
                        self.display.image = Some(frame.clone());
                    }
                    self.display.presented = false;
                    self.display.rendered = false;
                    self.watch_framebuffer();
                    if self.read(0xd0) & 16 != 0 {
                        status ^= 1024;
                    } else {
                        status &= !1024;
                    }
                }
                self.regs[0x10c / 4] = status;
            }
            self.callback = self.next_callback();
        }
        self.deferred = lines;
        irq
    }

    /// Whether `ta` could raise an interrupt for this 32-byte burst.
    pub(crate) fn ta_may_raise(&self, addr: u32, burst: &[u8]) -> bool {
        addr & 0x800000 != 0 || self.ta.may_end_list(burst)
    }

    /// Take bursts for the TA if that is all there is to it. None of them can
    /// raise an interrupt.
    #[inline]
    pub(crate) fn keep_bursts(&mut self, bursts: &[[u8; 32]]) -> bool {
        self.ta.keep(bursts)
    }

    /// What the TA has for the current list, as it arrived.
    #[cfg(test)]
    pub(crate) fn kept(&self) -> Vec<[u8; 32]> {
        self.ta.kept()
    }

    /// TA FIFO (bit 23 clear) or YUV converter (bit 23 set). Partial transfers
    /// are retained so DMA, store queues and CPU writes share the same parser.
    pub(crate) fn ta(&mut self, addr: u32, data: &[u8], vram: &mut Vram) -> u32 {
        if addr & 0x800000 == 0 {
            return self.ta.feed(data);
        }
        self.land(vram);
        let config = self.read(0x14c);
        if !self.yuv_ready || config & (1 << 24) != 0 {
            return 0;
        }
        let width = (config & 63) + 1;
        let total = width * (((config >> 8) & 63) + 1);
        let mut irq = 0;
        for &byte in data {
            if self.read(0x150) == total {
                self.reset_yuv();
            }
            self.yuv.push(byte);
            if self.yuv.len() == 384 {
                self.macroblock(vram, width as usize, self.read(0x150) as usize);
                self.yuv.clear();
                self.regs[0x150 / 4] += 1;
                if self.read(0x150) == total {
                    irq = 64;
                }
            }
        }
        irq
    }
    fn reset_yuv(&mut self) {
        self.yuv_ready = true;
        self.regs[0x150 / 4] = 0;
        self.yuv.clear();
    }
    fn macroblock(&self, vram: &mut Vram, width: usize, n: usize) {
        let start = self.read(0x148) as usize + (n / width * 16 * width + n % width) * 32;
        let vram = vram.written(start, (15 * width + 1) * 32);
        for y in 0..16 {
            for x in 0..16 {
                let dst = start + y * width * 32 + x * 2;
                let chroma = (x % 2) * 64 + y / 2 * 8 + x / 2;
                let luma = 128 + (y / 8 * 2 + x / 8) * 64 + (y % 8) * 8 + x % 8;
                vram[dst & 0x7fffff] = self.yuv[chroma];
                vram[(dst + 1) & 0x7fffff] = self.yuv[luma];
            }
        }
    }
}

/// Narrow VRAM bus selects a bank with A22. Texture fetches use the wide bus.
fn narrow(addr: usize) -> usize {
    ((addr & 0x3ffffc) << 1) | ((addr >> 20) & 4) | (addr & 3)
}

/// Memory that can be read by addresses of the narrow bus.
trait Words {
    fn word(&self, addr: usize) -> u32;
}

impl Words for [u8] {
    fn word(&self, addr: usize) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|i| self[narrow(addr + i)]))
    }
}
