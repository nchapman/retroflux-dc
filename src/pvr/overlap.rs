//! One display render can run alongside the SH-4. Only the CPU
//! thread changes the guest timeline, presentation state or live VRAM.
use super::{
    Pvr, Scanout, Surface, Vram,
    framebuffer::{MOST_PACKED, PackedCommit},
    gpu::Gpu,
    ta::{Buffers, Pass, Returned},
    vram::Mirror,
};
use crate::timeline::{Span, span};
use std::{
    sync::mpsc::{Receiver, TryRecvError},
    thread,
};

struct Output {
    surface: Surface,
    packed: Option<PackedCommit>,
    packed_buf: Vec<[u8; 4]>,
    queued: Option<Scanout>,
    mirror: Mirror,
    regs_buf: Box<[u32]>,
    passes: Vec<(Pass, Returned)>,
    #[cfg(feature = "profile")]
    work: crate::profile::Work,
}

/// How many fields to keep the GPU awake for after the CPU had to wait for a
/// render. Many games draw only every second or third.
const PATIENCE: u8 = 4;

#[derive(Default)]
enum Render {
    #[default]
    Idle,
    Running(Receiver<thread::Result<Output>>),
    Done(Box<thread::Result<Output>>),
}

#[derive(Default)]
pub(super) struct Queue {
    /// Opened by the first render, unless something chose one before.
    pub(super) gpu: Option<Gpu>,
    enabled: bool,
    active: Render,
    // The CPU thread had to wait for the last render, if this is not zero:
    // for how many more fields that counts.
    waited: u8,
    // The GPU is kept awake for the next.
    awake: bool,
    // Where its picture goes. See `Vram::awaited`.
    target: (u32, u32),
    mirror: Option<Mirror>,
    regs_buf: Option<Box<[u32]>>,
    packed_buf: Option<Vec<[u8; 4]>>,
    packed_commit: Option<PackedCommit>,
    buffers: Vec<Buffers>,
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Nobody is left to see a picture, nor what a render panicked with.
        let _ = self.finish();
        self.rest();
    }
}

impl Queue {
    pub(super) fn gpu(&mut self) -> &Gpu {
        self.gpu
            .get_or_insert_with(|| Gpu::open().unwrap_or_else(|e| panic!("{e}")))
    }

    /// Whether `finish` would return without waiting.
    fn is_finished(&mut self) -> bool {
        if let Render::Running(result) = &self.active {
            match result.try_recv() {
                Ok(output) => self.active = Render::Done(Box::new(output)),
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => (),
            }
        }
        true
    }

    /// Wait for the render in flight, if any, or for what it panicked with.
    fn finish(&mut self) -> thread::Result<Option<Output>> {
        let _span = (!matches!(self.active, Render::Idle)).then(|| span(Span::WaitRender));
        if !matches!(self.active, Render::Idle) {
            self.waited = if self.is_finished() { 0 } else { PATIENCE };
        }
        match std::mem::take(&mut self.active) {
            Render::Idle => Ok(None),
            Render::Done(output) => output.map(Some),
            Render::Running(result) => match result.recv() {
                Ok(output) => output.map(Some),
                Err(_) => Err(Box::new("the render thread is gone")),
            },
        }
    }

    /// Stop keeping the GPU awake, and wait until it is idle.
    fn rest(&mut self) {
        if std::mem::take(&mut self.awake)
            && let Some(gpu) = &self.gpu
        {
            let _span = span(Span::WaitGpu);
            gpu.rest();
        }
    }

    pub(super) fn take_packed_commit(&mut self) -> Option<PackedCommit> {
        self.packed_commit.take()
    }

    pub(super) fn recycle_packed_buf(&mut self, buf: Vec<[u8; 4]>) {
        if buf.capacity() > 0 {
            self.packed_buf = Some(buf);
        }
    }

    /// Somewhere to pack a picture.
    fn spare(&mut self, vram: &mut Vram) -> Vec<[u8; 4]> {
        let spare = self.packed_buf.take();
        spare.or_else(|| vram.spare()).unwrap_or_default()
    }

    pub(super) fn take_buffers(&mut self) -> Option<Buffers> {
        self.buffers.pop()
    }

    fn recycle_buffers(&mut self, (mut triangles, mut raw): Buffers) {
        if raw.capacity() > 0 && self.buffers.len() < 4 {
            triangles.clear();
            raw.clear();
            self.buffers.push((triangles, raw));
        }
    }
}

#[cfg(test)]
impl Pvr {
    /// Have a render fail as it does when the GPU cannot be recovered.
    pub(crate) fn break_render(&mut self) {
        self.remaining = Some(1_500_000);
        let broken = self.queue.gpu().start(|_| panic!("render failed"));
        self.queue.active = Render::Running(broken);
    }

    /// Keep the render thread busy well past the guest's render time.
    pub(crate) fn slow_render(&mut self) {
        let output = self.queue.finish().unwrap().expect("render in flight");
        self.queue.active = Render::Running(self.queue.gpu().start(|_| {
            thread::sleep(std::time::Duration::from_millis(20));
            output
        }));
    }

    pub(super) fn draw_now(&mut self, vram: &mut Vram, passes: &[Pass]) -> Surface {
        self.start_render(vram, passes.to_vec());
        // A screen that is not copied is only kept until its time is up.
        let remaining = self.remaining.replace(1);
        self.finish_render();
        self.remaining = remaining;
        self.queue.packed_commit = None;
        self.pending.take().expect("a picture")
    }

    pub(super) fn gpu(&mut self) -> &Gpu {
        self.queue.gpu()
    }
}

impl Clone for Queue {
    fn clone(&self) -> Self {
        // The machine is only cloned between public execution calls.
        assert!(matches!(self.active, Render::Idle));
        let mut copy = Self::default();
        copy.gpu.clone_from(&self.gpu);
        copy
    }
}

impl Pvr {
    pub(crate) fn begin_field(&mut self) {
        self.queue.enabled = true;
        if self.queue.waited == 0 {
            return;
        }
        self.queue.waited -= 1;
        if let Some(gpu) = &self.queue.gpu {
            gpu.keep_awake();
            self.queue.awake = true;
        }
    }

    pub(crate) fn end_field(&mut self, vram: &mut Vram) {
        self.queue.enabled = false;
        self.ta.rest();
        self.land(vram);
        self.finish_render();
        self.queue.rest();
    }

    /// Whatever replaces `pending` other than a render has to call this: the
    /// words are of the picture that was there.
    pub(super) fn forget_packed(&mut self) {
        if let Some(packed) = self.queue.packed_commit.take() {
            self.queue.recycle_packed_buf(packed.into_buf());
        }
    }

    /// The guest's render time is up. Wait for the pixels only once something
    /// can see them.
    pub(super) fn complete_render(&mut self, vram: &mut Vram) {
        self.remaining = None;
        // Only screens are still being drawn by now: textures were waited for.
        let texture = self.pending.as_ref().is_some_and(Surface::is_texture);
        if !self.copies_screens && !texture {
            self.pending = None;
            self.forget_packed();
            return;
        }
        vram.set_awaited(Some(self.queue.target));
        if self.queue.is_finished() {
            self.land(vram);
        }
    }

    /// Have a completed render's pixels in VRAM before anything uses it.
    #[inline(always)]
    pub(crate) fn land(&mut self, vram: &mut Vram) {
        if vram.is_awaiting() {
            self.commit_render(vram);
        }
    }

    /// Like `land`, for an access to one longword of VRAM. One outside the
    /// picture gives the same result before and after, so it need not wait.
    #[inline(always)]
    pub(crate) fn land_at(&mut self, index: usize, vram: &mut Vram) {
        if vram.awaits(index) {
            self.commit_render(vram);
        }
        if vram.holds(index) {
            vram.put_held();
        }
    }

    #[inline(never)]
    fn commit_render(&mut self, vram: &mut Vram) {
        vram.set_awaited(None);
        self.finish_render();
        let _span = span(Span::HostCommit);
        let packed = self.queue.take_packed_commit();
        if let Some(surface) = self.pending.take() {
            // Not packed ahead if the machine was copied or restored since the
            // render, or if its layout cannot be. Packing now still beats
            // going pixel by pixel.
            let packed = packed.or_else(|| {
                let (packed, rest) = surface.prepare_commit(self.queue.spare(vram));
                self.queue.recycle_packed_buf(rest);
                packed
            });
            if let Some(packed) = packed {
                vram.hold(packed);
            } else {
                let (start, len) = surface.extent();
                surface.commit(vram.written(start, len));
            }
        }
    }

    pub(super) fn submit(&mut self, vram: &mut Vram, passes: Vec<Pass>) {
        self.pending = None;
        self.forget_packed();
        if passes.is_empty() {
            return;
        }
        // Texture targets leave the previous queued picture untouched.
        let overlap = self.queue.enabled && self.read(0x60) & 0x100_0000 == 0;
        let target = Surface::new(self);
        if !target.is_texture() {
            let height = self.picture_height(target.height);
            self.refresh.resize(target.width, height);
        }
        self.start_render(vram, passes);
        if !overlap {
            let _span = span(Span::HostDraw);
            self.finish_render();
        }
    }

    fn start_render(&mut self, vram: &mut Vram, passes: Vec<Pass>) {
        let _span = span(Span::HostLatch);
        // The TA has already assembled the pass list. All remaining renderer
        // inputs (including background, textures and palette) are latched now.
        let regs = match self.queue.regs_buf.take() {
            Some(mut buf) if buf.len() == self.regs.len() => {
                buf.copy_from_slice(&self.regs);
                buf
            }
            _ => self.regs.clone(),
        };
        let mut mirror = self.queue.mirror.take().unwrap_or_default();
        mirror.update(vram);
        self.queue.target = Surface::footprint(self);
        let packed_buf = self.queue.spare(vram);
        let copies_screens = self.copies_screens;
        let packed_textures = self.packed_textures.clone();
        let rendering = self.queue.gpu().start(move |seat| {
            let _span = span(Span::Render);
            let mut passes = passes;
            let parsers: Vec<_> = passes.iter_mut().map(Pass::parse).collect();
            // No display write address: leave the picture queued for the
            // stepping thread to swap against its original display state.
            let mut renderer = Pvr {
                regs,
                copies_screens,
                packed_textures,
                ..Pvr::default()
            };
            let mut surface = Surface::new(&renderer);
            seat.draw(&renderer, &mut mirror, &passes, &mut surface);
            renderer.queue_display(&surface, &mirror, &passes);
            surface.resolve(&renderer, &mirror);
            let packing = span(Span::RenderPack);
            let (packed, packed_buf) = if copies_screens {
                surface.prepare_commit(packed_buf)
            } else {
                (None, packed_buf)
            };
            packing.end();
            Output {
                surface,
                packed,
                packed_buf,
                queued: renderer.display.queued,
                mirror,
                regs_buf: renderer.regs,
                passes: passes.into_iter().zip(parsers).collect(),
                #[cfg(feature = "profile")]
                work: crate::profile::take_work(),
            }
        });
        self.queue.awake = false;
        self.queue.active = Render::Running(rendering);
    }

    pub(super) fn finish_render(&mut self) {
        let output = match self.queue.finish() {
            Ok(output) => output,
            Err(panic) => {
                self.remaining = None;
                // Preserve the original panic if the field guard is already
                // unwinding from a different failure.
                if thread::panicking() {
                    return;
                }
                std::panic::resume_unwind(panic);
            }
        };
        if let Some(output) = output {
            #[cfg(feature = "profile")]
            crate::profile::merge(output.work);
            self.queue.mirror = Some(output.mirror);
            self.queue.regs_buf = Some(output.regs_buf);
            self.queue.recycle_packed_buf(output.packed_buf);
            for (pass, parser) in output.passes {
                self.ta.return_parser(&pass, parser);
                self.queue.recycle_buffers(pass.into_buffers());
            }
            if !output.surface.is_texture() {
                self.display.queued = output.queued;
                self.swap_display(self.read(0x50));
            }
            if !self.copies_screens
                && let Some(key) = output.surface.packed_texture()
            {
                self.packed_textures.retain(|&old| old != key);
                if self.packed_textures.len() == MOST_PACKED {
                    self.packed_textures.remove(0);
                }
                self.packed_textures.push(key);
            }
            // One that is not copied is of no use once its time is up.
            let wanted =
                self.copies_screens || output.surface.is_texture() || self.remaining.is_some();
            self.pending = wanted.then_some(output.surface);
            self.queue.packed_commit = output.packed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        gpu::NUDGE,
        ta::{Color, Triangle},
    };
    use super::*;
    use crate::snapshot::Field;
    use retroflux_state::{Reader, Writer};
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::mpsc::channel,
        time::Duration,
    };

    fn with_gpu() -> Pvr {
        let mut p = Pvr::default();
        p.set_gpu(Gpu::spawn().unwrap());
        p
    }

    fn thread_of(p: &mut Pvr) -> thread::ThreadId {
        let id = p.queue.gpu().start(|_| thread::current().id());
        id.recv().unwrap().unwrap()
    }

    /// Have the CPU wait for a render of nothing.
    fn slow_to_draw(p: &mut Pvr) {
        let mut vram = Vram::default();
        p.start_render(&mut vram, vec![Pass::default()]);
        p.slow_render();
        p.finish_render();
        p.pending = None;
        p.queue.packed_commit = None;
    }

    /// Draw to a small 565 picture at 0x20000.
    fn aim(p: &mut Pvr, vram: &mut Vram) {
        for (addr, value) in [
            (0x13c, 1),
            (0x68, 63 << 16),
            (0x6c, 31 << 16),
            (0x48, 1),
            (0x4c, 16),
            (0x60, 0x10000),
        ] {
            p.write(addr, value, vram);
        }
    }

    /// Cover it in green or black.
    fn cover(green: bool) -> Pass {
        let mut pass = Pass::default();
        let mut t = Triangle::default();
        t.m.isp = 7 << 29;
        t.m.tsp[0] = 1 << 29;
        for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (128., 0.), (0., 128.)]) {
            (v.x, v.y, v.z) = (x, y, 1.);
            v.attr[0].color = Color([0, if green { 255 } else { 0 }, 0, 255]);
        }
        pass.triangles = vec![t].into();
        pass
    }

    #[test]
    fn a_picture_packed_in_one_field_lands_in_the_next() {
        let mut p = Pvr::default();
        let mut vram = Vram::default();
        aim(&mut p, &mut vram);
        p.begin_field();
        p.submit(&mut vram, vec![cover(true)]);
        p.end_field(&mut vram);
        assert!(p.queue.packed_commit.is_some());
        p.begin_field();
        p.complete_render(&mut vram);
        p.end_field(&mut vram);
        assert_eq!([vram[0x20000], vram[0x20001]], [0xe0, 7]);
        assert!(p.queue.packed_commit.is_none());
    }

    #[test]
    fn a_screen_that_is_not_copied_shows_but_stays_out_of_memory() {
        // Whether the field ends before the guest's render time is up, after
        // it, or the render takes longer than that.
        for order in 0..3 {
            let mut p = Pvr::default();
            let mut vram = Vram::default();
            p.copy_screens(false);
            aim(&mut p, &mut vram);
            p.write(0x50, 0x10000, &mut vram);
            vram.written(0x20000, 4)[0x20000..0x20004].fill(0x5a);
            p.begin_field();
            p.submit(&mut vram, vec![cover(true)]);
            if order == 0 {
                p.end_field(&mut vram);
                p.begin_field();
            } else if order == 2 {
                p.slow_render();
            }
            p.complete_render(&mut vram);
            assert!(!vram.is_awaiting());
            p.end_field(&mut vram);
            assert_eq!(vram[0x20000..0x20004], [0x5a; 4], "{order}");
            let shown = p.image().expect("a picture");
            // The display's origin puts a border around it.
            let middle = shown.height / 2 * shown.width + shown.width / 2;
            assert_eq!(shown.pixels[middle], 0xff00_ff00, "{order}");
            // A state of it loads.
            assert!(p.pending.is_none());
            let mut state = vec![0; p.size()];
            let mut writer = Writer::new(&mut state[..]);
            p.save(&mut writer).unwrap();
            writer.finish().unwrap();
            p.load(&mut Reader::new(&state[..])).unwrap();
        }
    }

    #[test]
    fn a_rendered_texture_is_always_copied() {
        let mut p = Pvr::default();
        let mut vram = Vram::default();
        p.copy_screens(false);
        aim(&mut p, &mut vram);
        p.write(0x60, 0x100_0000 | 0x20000, &mut vram);
        p.begin_field();
        p.submit(&mut vram, vec![cover(true)]);
        p.complete_render(&mut vram);
        p.end_field(&mut vram);
        assert_eq!([vram[0x20000], vram[0x20001]], [0xe0, 7]);
    }

    /// Flycast draws these to a 565 texture, which its driver dithers whatever
    /// the guest's own dithering bit says.
    #[test]
    fn a_rendered_565_texture_is_dithered_as_in_flycast_if_screens_are_not_copied() {
        if with_gpu().gpu().api() == retroflux_dc_gpu::Api::Gles {
            return; // Its painter leaves that out.
        }
        let red = |copies, control| {
            let mut p = Pvr::default();
            let mut vram = Vram::default();
            p.copy_screens(copies);
            aim(&mut p, &mut vram);
            p.write(0x48, control, &mut vram);
            p.write(0x60, 0x100_0000 | 0x20000, &mut vram);
            let mut pass = cover(true);
            let mut triangles = pass.triangles.to_vec();
            for v in &mut triangles[0].v {
                // Half way between 16 and 17 of 31.
                v.attr[0].color = Color([136, 0, 0, 255]);
            }
            pass.triangles = triangles.into();
            p.begin_field();
            p.submit(&mut vram, vec![pass]);
            p.complete_render(&mut vram);
            p.end_field(&mut vram);
            [0, 1, 2, 3].map(|y| [0, 1, 2, 3].map(|x| vram[0x20000 + y * 128 + x * 2 + 1] >> 3))
        };
        let dithered = [
            [17, 16, 17, 16],
            [16, 17, 16, 17],
            [17, 16, 17, 16],
            [16, 17, 16, 17],
        ];
        assert_eq!(red(false, 1), dithered);
        assert_eq!(red(false, 9), dithered);
        assert_eq!(red(true, 1), [[17; 4]; 4]);
    }

    #[test]
    fn colors_that_add_up_to_more_than_white_are_white_before_the_next_blend() {
        if with_gpu().gpu().api() == retroflux_dc_gpu::Api::Gles {
            return;
        }
        let mut p = Pvr::default();
        let mut vram = Vram::default();
        p.copy_screens(false);
        aim(&mut p, &mut vram);
        p.write(0x60, 0x100_0000 | 0x20000, &mut vram);
        let mut pass = Pass::default();
        // Add 0.8 twice, then halve it. Alpha comes from the vertex.
        let (add, mix) = (1 << 29 | 1 << 26, 4 << 29 | 5 << 26);
        for (blend, color) in [
            (add, [204, 204, 204, 255]),
            (add, [204, 204, 204, 255]),
            (mix, [0, 0, 0, 128]),
        ] {
            let mut t = cover(true).triangles[0].clone();
            t.m.list = 2;
            t.m.tsp[0] = blend | 1 << 20;
            for v in &mut t.v {
                v.attr[0].color = Color(color);
            }
            pass.triangles.push(t);
        }
        p.begin_field();
        p.submit(&mut vram, vec![pass]);
        p.complete_render(&mut vram);
        p.end_field(&mut vram);
        let red = vram[0x20001] >> 3;
        assert!([15, 16].contains(&red), "{red}");
    }

    /// Apple's driver blends in half floats. These end just light enough to be 29
    /// and 20 everywhere. The second does not if what is left of the background
    /// is rounded before the sum.
    #[test]
    fn a_rendered_565_texture_is_blended_as_precisely_as_in_flycast() {
        if with_gpu().gpu().api() == retroflux_dc_gpu::Api::Gles {
            return;
        }
        let red = |layers: &[(u32, [u8; 2])]| {
            let mut p = Pvr::default();
            let mut vram = Vram::default();
            p.copy_screens(false);
            aim(&mut p, &mut vram);
            p.write(0x60, 0x100_0000 | 0x20000, &mut vram);
            let mut pass = Pass::default();
            for &(blend, [red, alpha]) in layers {
                let mut t = cover(true).triangles[0].clone();
                t.m.list = 2;
                t.m.tsp[0] = blend | 1 << 20;
                for v in &mut t.v {
                    v.attr[0].color = Color([red, red, red, alpha]);
                }
                pass.triangles.push(t);
            }
            p.begin_field();
            p.submit(&mut vram, vec![pass]);
            p.complete_render(&mut vram);
            p.end_field(&mut vram);
            [0, 1, 2, 3].map(|y| [0, 1, 2, 3].map(|x| vram[0x20001 + y * 128 + x * 2] >> 3))
        };
        let (replace, mix) = (1 << 29, 4 << 29 | 5 << 26);
        assert_eq!(red(&[(replace, [255, 255]), (mix, [0, 17])]), [[29; 4]; 4]);
        let twice = [(replace, [86, 255]), (mix, [160, 28]), (mix, [244, 119])];
        assert_eq!(red(&twice), [[20; 4]; 4]);
    }

    #[test]
    fn a_machine_that_takes_over_copies_screens_as_the_old_one_did() {
        let mut old = Pvr::default();
        old.copy_screens(false);
        let mut fresh = Pvr::default();
        fresh.inherit_host(&old);
        assert!(!fresh.copies_screens);
        assert!(!old.clone().copies_screens);
    }

    #[test]
    fn a_restored_picture_does_not_land_as_the_one_it_replaced() {
        let mut vram = Vram::default();
        let mut waiting = |green| {
            let mut p = Pvr::default();
            aim(&mut p, &mut vram);
            p.begin_field();
            p.submit(&mut vram, vec![cover(green)]);
            p.end_field(&mut vram);
            p.remaining = Some(1);
            p
        };
        let (mut p, saved) = (waiting(false), waiting(true));
        let mut state = vec![0; saved.size()];
        let mut writer = Writer::new(&mut state[..]);
        saved.save(&mut writer).unwrap();
        writer.finish().unwrap();
        p.load(&mut Reader::new(&state[..])).unwrap();
        p.complete_render(&mut vram);
        assert_eq!([vram[0x20000], vram[0x20001]], [0xe0, 7]);
    }

    #[test]
    fn failed_render_does_not_leave_an_unrestorable_timer() {
        let mut p = Pvr::default();
        p.begin_field();
        p.break_render();
        let result = catch_unwind(AssertUnwindSafe(|| p.end_field(&mut Vram::default())));
        assert!(result.is_err());
        assert!(matches!(p.queue.active, Render::Idle));
        assert!(!p.queue.enabled);
        assert_eq!(p.remaining, None);
    }

    #[test]
    fn one_thread_serves_every_field_even_after_a_panic() {
        let mut p = Pvr::default();
        let mut vram = Vram::default();
        aim(&mut p, &mut vram);
        // One picture in each color, then what the guest finds in memory.
        let mut draw = |p: &mut Pvr, green: bool, end_early: bool| {
            p.begin_field();
            p.submit(&mut vram, vec![cover(green)]);
            assert!(!matches!(p.queue.active, Render::Idle));
            if end_early {
                p.end_field(&mut vram);
            }
            p.complete_render(&mut vram);
            p.end_field(&mut vram);
            [vram[0x20000], vram[0x20001]]
        };
        assert_eq!(draw(&mut p, true, false), [0xe0, 7]);
        let thread = thread_of(&mut p);
        assert_ne!(thread, thread::current().id());
        assert_eq!(draw(&mut p, false, true), [0, 0]);
        assert_eq!(draw(&mut p, true, true), [0xe0, 7]);

        // Found out when the guest's timer expires rather than by waiting.
        p.begin_field();
        p.break_render();
        while !p.queue.is_finished() {
            thread::yield_now();
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            p.complete_render(&mut Vram::default());
        }));
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"render failed")
        );
        p.end_field(&mut Vram::default());
        assert_eq!(draw(&mut p, false, false), [0, 0]);
        assert_eq!(draw(&mut p, true, false), [0xe0, 7]);
        assert_eq!(thread_of(&mut p), thread);
    }

    #[test]
    fn a_gpu_kept_awake_is_idle_again_after_the_field() {
        let mut p = with_gpu();
        for _ in 0..20 {
            p.queue.waited = 1;
            p.begin_field();
            assert!(p.queue.awake);
            thread::sleep(NUDGE * 2);
            p.end_field(&mut Vram::default());
            assert!(!p.queue.awake);
            assert!(p.queue.gpu().is_idle());
        }
        // Nor does it outlive a machine dropped during a field.
        let gpu = p.queue.gpu().clone();
        p.queue.waited = 1;
        p.begin_field();
        assert!(p.queue.awake);
        drop(p);
        assert!(gpu.is_idle());
    }

    #[test]
    fn a_gpu_is_not_kept_awake_for_long_without_renders() {
        let mut p = with_gpu();
        slow_to_draw(&mut p);
        let awake = (0..10).filter(|_| {
            p.begin_field();
            let awake = p.queue.awake;
            p.end_field(&mut Vram::default());
            awake
        });
        assert_eq!(awake.count(), usize::from(PATIENCE));
    }

    #[test]
    fn a_gpu_lost_while_it_is_kept_awake_does_not_end_the_thread() {
        let mut p = with_gpu();
        let thread = thread_of(&mut p);
        p.queue.waited = 2;
        for _ in 0..2 {
            p.begin_field();
            p.queue.gpu().lose();
            thread::sleep(NUDGE * 3);
            p.end_field(&mut Vram::default());
        }
        assert_eq!(thread_of(&mut p), thread);
    }

    #[test]
    fn a_copy_draws_on_the_same_device() {
        // Restoring a state replaces a machine by a copy.
        let mut p = with_gpu();
        let mut copy = p.clone();
        assert_eq!(thread_of(&mut copy), thread_of(&mut p));
    }

    #[test]
    fn dropping_a_machine_waits_for_its_render() {
        let (started, rendering) = channel();
        let (done, rendered) = channel();
        let mut p = Pvr::default();
        p.queue.active = Render::Running(p.queue.gpu().start(move |_| {
            started.send(()).unwrap();
            thread::sleep(Duration::from_millis(20));
            done.send(()).unwrap();
            panic!("nobody is left to see this")
        }));
        rendering.recv().unwrap();
        drop(p);
        assert!(rendered.try_recv().is_ok());
    }
}
