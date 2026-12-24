//! One display render can run alongside the SH-4. Only the CPU
//! thread changes the guest timeline, presentation state or live VRAM.
use super::{
    Pvr, Scanout, Surface, Vram,
    framebuffer::PackedCommit,
    gpu::{Gpu, PATIENT},
    ta::{Pass, Triangle},
    vram::Mirror,
};
use crate::timeline::{Span, span};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel},
    },
    thread,
    time::Duration,
};

struct Output {
    surface: Surface,
    packed: Option<PackedCommit>,
    packed_buf: Vec<[u8; 4]>,
    queued: Option<Scanout>,
    mirror: Mirror,
    regs_buf: Box<[u32]>,
    passes: Arc<Vec<Pass>>,
    #[cfg(feature = "profile")]
    work: crate::profile::Work,
}

type Job = Box<dyn FnOnce() -> Output + Send>;

enum Message {
    Draw(Job),
    /// Keep the GPU from powering down until there is something to draw.
    Await(Gpu),
    /// Stop that, and tell when the GPU has nothing left to do.
    Rest(Sender<()>),
}

/// An idle GPU can power down within 1.5 ms, and then take 0.3 ms to start.
const NUDGE: Duration = Duration::from_millis(1);

/// How many fields to keep it awake for after the CPU had to wait for a
/// render. Many games draw only every second or third.
const PATIENCE: u8 = 4;

/// The GPU while it is kept awake. Dropping this waits until it is idle, and
/// does not take the lock that another machine may be drawing under.
struct Awake {
    gpu: Gpu,
    device: Option<wgpu::Device>,
}

impl Awake {
    fn new(gpu: Gpu) -> Self {
        let mut awake = Self { gpu, device: None };
        awake.nudge();
        awake
    }

    fn nudge(&mut self) {
        // The next render reports and recovers from any failure.
        let nudged = catch_unwind(AssertUnwindSafe(|| pooled(|| self.gpu.nudge())));
        self.device = nudged.ok().flatten().or(self.device.take());
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        if let Some(device) = &self.device {
            // The next render reports a GPU that is stuck.
            let wait = wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(PATIENT),
            };
            let _ = catch_unwind(AssertUnwindSafe(|| pooled(|| device.poll(wait))));
        }
    }
}

/// Metal leaves objects to the caller's autorelease pool, which a thread
/// without one empties only when it exits. Hosts may not have one either.
#[cfg(target_vendor = "apple")]
fn pooled<T>(work: impl FnOnce() -> T) -> T {
    objc2::rc::autoreleasepool(|_| work())
}
#[cfg(not(target_vendor = "apple"))]
fn pooled<T>(work: impl FnOnce() -> T) -> T {
    work()
}

/// A thread that outlives its renders, since starting one takes a noticeable
/// part of the time that the CPU thread may have to wait.
struct Worker {
    jobs: Option<Sender<Message>>,
    outputs: Receiver<Output>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    fn spawn() -> std::io::Result<Self> {
        let (jobs, theirs) = channel::<Message>();
        let (done, outputs) = channel();
        let thread = thread::Builder::new()
            .name("dc-render".into())
            .spawn(move || {
                let mut awake: Option<Awake> = None;
                loop {
                    let message = if awake.is_some() {
                        theirs.recv_timeout(NUDGE)
                    } else {
                        theirs.recv().map_err(RecvTimeoutError::from)
                    };
                    match message {
                        // A panic ends the thread, and `finish` finds out why.
                        Ok(Message::Draw(job)) => {
                            // What it was given comes before the render.
                            if let Some(mut awake) = awake.take() {
                                awake.device = None;
                            }
                            if done.send(pooled(job)).is_err() {
                                break;
                            }
                        }
                        Ok(Message::Await(gpu)) => {
                            awake = Some(Awake::new(gpu));
                        }
                        Ok(Message::Rest(rested)) => {
                            awake = None;
                            let _ = rested.send(());
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some(awake) = &mut awake {
                                awake.nudge();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            outputs,
            thread: Some(thread),
        })
    }

    fn send(&self, message: Message) {
        // If the thread is gone, so is the answer that anyone waits for.
        let _ = self
            .jobs
            .as_ref()
            .expect("open until dropped")
            .send(message);
    }

    /// Wait until nothing is left on the GPU from keeping it awake.
    fn rest(&self) {
        let (rested, rest) = channel();
        self.send(Message::Rest(rested));
        let _ = rest.recv();
    }

    fn join(&mut self) -> thread::Result<()> {
        self.jobs = None;
        self.thread.take().map_or(Ok(()), thread::JoinHandle::join)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Also drain on unwind: an export may be unloaded after destruction.
        let _ = self.join();
    }
}

#[derive(Default)]
enum Render {
    #[default]
    Idle,
    Running,
    Done(Box<Output>),
}

#[derive(Default)]
pub(super) struct Queue {
    enabled: bool,
    worker: Option<Worker>,
    active: Render,
    // The CPU thread had to wait for the last render, if this is not zero:
    // for how many more fields that counts.
    waited: u8,
    // The worker keeps the GPU awake for the next.
    awake: bool,
    // Where its picture goes. See `Vram::awaited`.
    target: (u32, u32),
    mirror: Option<Mirror>,
    regs_buf: Option<Box<[u32]>>,
    packed_buf: Option<Vec<[u8; 4]>>,
    packed_commit: Option<PackedCommit>,
    triangle_bufs: Vec<Vec<Triangle>>,
}

impl Queue {
    fn start(&mut self, job: Job) {
        let worker = self.worker.as_ref().expect("a worker to start on");
        worker.send(Message::Draw(job));
        self.awake = false;
        self.active = Render::Running;
    }

    /// Whether `finish` would return without waiting.
    fn is_finished(&mut self) -> bool {
        if let (Render::Running, Some(worker)) = (&self.active, &self.worker) {
            match worker.outputs.try_recv() {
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
            Render::Done(output) => Ok(Some(*output)),
            Render::Running => {
                let worker = self.worker.as_mut().expect("running a render");
                if let Ok(output) = worker.outputs.recv() {
                    return Ok(Some(output));
                }
                let result = worker.join();
                self.worker = None;
                result.map(|()| None)
            }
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

    pub(super) fn take_triangle_buf(&mut self) -> Option<Vec<Triangle>> {
        self.triangle_bufs.pop()
    }

    pub(super) fn recycle_triangle_buf(&mut self, mut buf: Vec<Triangle>) {
        if buf.capacity() > 0 && self.triangle_bufs.len() < 4 {
            buf.clear();
            self.triangle_bufs.push(buf);
        }
    }
}

#[test]
fn failed_render_does_not_leave_an_unrestorable_timer() {
    let mut p = Pvr::default();
    p.begin_field();
    p.break_render();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        p.end_field(&mut Vram::default())
    }));
    assert!(result.is_err());
    assert!(matches!(p.queue.active, Render::Idle));
    assert!(p.queue.worker.is_none());
    assert!(!p.queue.enabled);
    assert_eq!(p.remaining, None);
}

#[test]
fn a_render_thread_serves_every_field_and_is_replaced_after_a_panic() {
    let mut p = Pvr::default();
    let mut vram = Vram::default();
    for (addr, value) in [
        (0x13c, 1),
        (0x68, 63 << 16),
        (0x6c, 31 << 16),
        (0x48, 1),
        (0x4c, 16),
        (0x60, 0x10000),
    ] {
        p.write(addr, value, &mut vram);
    }
    // One picture in each color, then what the guest finds in memory.
    let mut draw = |p: &mut Pvr, green: bool, end_early: bool| {
        let mut pass = Pass::default();
        let mut t = Triangle::default();
        t.m.isp = 7 << 29;
        t.m.tsp[0] = 1 << 29;
        for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (128., 0.), (0., 128.)]) {
            (v.x, v.y, v.z) = (x, y, 1.);
            v.attr[0].color = [0., f32::from(u8::from(green)), 0., 1.];
        }
        pass.triangles = vec![t];
        p.begin_field();
        p.submit(&mut vram, vec![pass]);
        let thread = p.queue.worker.as_ref().unwrap().thread.as_ref().unwrap();
        let id = thread.thread().id();
        if end_early {
            p.end_field(&mut vram);
        }
        p.complete_render(&mut vram);
        p.end_field(&mut vram);
        (id, [vram[0x20000], vram[0x20001]])
    };
    let first = draw(&mut p, true, false);
    assert_eq!(first.1, [0xe0, 7]);
    assert_eq!(draw(&mut p, false, true), (first.0, [0, 0]));
    assert_eq!(draw(&mut p, true, true), first);

    // Found out when the guest's timer expires rather than by waiting.
    p.begin_field();
    p.break_render();
    let broken = p.queue.worker.as_ref().unwrap().thread.as_ref().unwrap();
    while !broken.is_finished() {
        thread::yield_now();
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        p.complete_render(&mut Vram::default());
    }));
    assert_eq!(
        result.unwrap_err().downcast_ref::<&str>(),
        Some(&"render failed")
    );
    p.end_field(&mut Vram::default());
    let second = draw(&mut p, false, false);
    assert_eq!(second.1, [0, 0]);
    assert_ne!(second.0, first.0);
}

#[test]
fn a_gpu_kept_awake_is_idle_again_after_the_field() {
    let mut p = Pvr {
        gpu: Some(Gpu::private()),
        ..Pvr::default()
    };
    p.queue.worker = Some(Worker::spawn().unwrap());
    for _ in 0..20 {
        p.queue.waited = 1;
        p.begin_field();
        assert!(p.queue.awake);
        thread::sleep(NUDGE * 2);
        p.end_field(&mut Vram::default());
        assert!(!p.queue.awake);
        assert!(p.gpu.as_ref().unwrap().is_idle());
    }
    // Nor does it outlive a machine dropped during a field.
    let gpu = p.gpu.clone().unwrap();
    p.queue.waited = 1;
    p.begin_field();
    assert!(p.queue.awake);
    drop(p);
    assert!(gpu.is_idle());
}

#[test]
fn a_gpu_is_not_kept_awake_for_long_without_renders() {
    let mut p = Pvr {
        gpu: Some(Gpu::private()),
        ..Pvr::default()
    };
    p.queue.worker = Some(Worker::spawn().unwrap());
    p.slow_to_draw();
    let awake = (0..10).filter(|_| {
        p.begin_field();
        let awake = p.queue.awake;
        p.end_field(&mut Vram::default());
        awake
    });
    assert_eq!(awake.count(), usize::from(PATIENCE));
}

#[test]
fn a_gpu_lost_while_it_is_kept_awake_does_not_end_the_worker() {
    let mut p = Pvr {
        gpu: Some(Gpu::private()),
        ..Pvr::default()
    };
    p.queue.worker = Some(Worker::spawn().unwrap());
    p.queue.waited = 2;
    for _ in 0..2 {
        p.begin_field();
        p.gpu.as_ref().unwrap().lose();
        thread::sleep(NUDGE * 3);
        p.end_field(&mut Vram::default());
    }
    let thread = p.queue.worker.as_ref().unwrap().thread.as_ref().unwrap();
    assert!(!thread.is_finished());
}

#[test]
fn dropping_a_machine_waits_for_its_render() {
    let (started, rendering) = channel();
    let (done, rendered) = channel();
    let mut p = Pvr::default();
    p.queue.worker = Some(Worker::spawn().unwrap());
    p.queue.start(Box::new(move || {
        started.send(()).unwrap();
        thread::sleep(Duration::from_millis(20));
        done.send(()).unwrap();
        panic!("nobody is left to see this")
    }));
    rendering.recv().unwrap();
    drop(p);
    assert!(rendered.try_recv().is_ok());
}

#[cfg(test)]
impl Pvr {
    /// Have the worker fail as it does when the GPU cannot be recovered.
    pub(crate) fn break_render(&mut self) {
        self.remaining = Some(1_500_000);
        self.queue.worker = Some(Worker::spawn().unwrap());
        self.queue.start(Box::new(|| panic!("render failed")));
    }

    /// Have the CPU wait for a render of nothing.
    fn slow_to_draw(&mut self) {
        self.queue.start(Box::new(|| {
            thread::sleep(Duration::from_millis(20));
            Output {
                surface: Surface::default(),
                packed: None,
                packed_buf: Vec::new(),
                queued: None,
                mirror: Mirror::default(),
                regs_buf: Box::default(),
                passes: Arc::default(),
                #[cfg(feature = "profile")]
                work: [0; _],
            }
        }));
        self.queue.finish().unwrap();
    }

    /// Keep the worker busy well past the guest's render time.
    pub(crate) fn slow_render(&mut self) {
        let output = self.queue.finish().unwrap().expect("render in flight");
        self.queue.start(Box::new(|| {
            thread::sleep(Duration::from_millis(20));
            output
        }));
    }
}

impl Clone for Queue {
    fn clone(&self) -> Self {
        // The machine is only cloned between public execution calls.
        assert!(matches!(self.active, Render::Idle));
        Self::default()
    }
}

impl Pvr {
    pub(crate) fn begin_field(&mut self) {
        self.queue.enabled = true;
        if self.queue.waited == 0 {
            return;
        }
        self.queue.waited -= 1;
        if let (Some(worker), Some(gpu)) = (&self.queue.worker, &self.gpu) {
            worker.send(Message::Await(gpu.clone()));
            self.queue.awake = true;
        }
    }

    pub(crate) fn end_field(&mut self, vram: &mut Vram) {
        self.queue.enabled = false;
        self.land(vram);
        self.finish_render();
        if std::mem::take(&mut self.queue.awake)
            && let Some(worker) = &self.queue.worker
        {
            let _span = span(Span::WaitGpu);
            worker.rest();
        }
        // Snapshots can be restored between fields; drop transient pre-packed
        // data so a restored `pending` surface cannot reuse stale words.
        if let Some(packed) = self.queue.packed_commit.take() {
            self.queue.recycle_packed_buf(packed.into_buf());
        }
    }

    /// The guest's render time is up. Wait for the pixels only once something
    /// can see them.
    pub(super) fn complete_render(&mut self, vram: &mut Vram) {
        self.remaining = None;
        vram.set_awaited(Some(self.queue.target));
        if self.queue.is_finished() {
            self.land(vram);
        }
    }

    /// Put a completed render's pixels in VRAM before anything uses it.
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
    }

    #[inline(never)]
    fn commit_render(&mut self, vram: &mut Vram) {
        vram.set_awaited(None);
        self.finish_render();
        let _span = span(Span::HostCommit);
        let packed = self.queue.take_packed_commit();
        if let Some(surface) = self.pending.take() {
            let (start, len) = surface.extent();
            let vram = vram.written(start, len);
            let spare = if packed.is_none() {
                self.queue.packed_buf.take()
            } else {
                None
            };
            if let Some(buf) = surface.commit_with_packed(vram, packed, spare) {
                self.queue.recycle_packed_buf(buf);
            }
        }
    }

    pub(super) fn submit(&mut self, vram: &mut Vram, passes: Vec<Pass>) {
        self.pending = None;
        if let Some(packed) = self.queue.packed_commit.take() {
            self.queue.recycle_packed_buf(packed.into_buf());
        }
        if passes.is_empty() {
            return;
        }
        // Texture targets leave the previous queued picture untouched.
        let overlap = self.queue.enabled && self.read(0x60) & 0x100_0000 == 0;
        if overlap && self.queue.worker.is_none() {
            self.queue.worker = Worker::spawn().ok();
        }
        if !overlap || self.queue.worker.is_none() {
            let _span = span(Span::HostDraw);
            self.pending = Some(self.render_now(vram, &passes));
            for pass in passes {
                self.queue.recycle_triangle_buf(pass.triangles);
            }
            return;
        }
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
        let packed_buf = self.queue.packed_buf.take().unwrap_or_default();
        let passes = Arc::new(passes);
        let submitted = Arc::clone(&passes);
        let gpu = Some(self.gpu().clone());
        self.queue.start(Box::new(move || {
            let _span = span(Span::Render);
            // No display write address: leave the picture queued for the
            // stepping thread to swap against its original display state.
            let mut renderer = Pvr {
                regs,
                gpu,
                ..Pvr::default()
            };
            let surface = renderer.render(&mut mirror, &submitted);
            let packing = span(Span::RenderPack);
            let (packed, packed_buf) = surface.prepare_commit(packed_buf);
            packing.end();
            Output {
                surface,
                packed,
                packed_buf,
                queued: renderer.display.queued,
                mirror,
                regs_buf: renderer.regs,
                passes: submitted,
                #[cfg(feature = "profile")]
                work: crate::profile::take_work(),
            }
        }));
    }

    pub(super) fn render_now(&mut self, vram: &mut Vram, passes: &[Pass]) -> Surface {
        let mut mirror = self.queue.mirror.take().unwrap_or_default();
        mirror.update(vram);
        let surface = pooled(|| self.render(&mut mirror, passes));
        self.queue.mirror = Some(mirror);
        surface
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
            if let Ok(passes) = Arc::try_unwrap(output.passes) {
                for pass in passes {
                    self.queue.recycle_triangle_buf(pass.triangles);
                }
            }
            self.pending = Some(output.surface);
            self.queue.packed_commit = output.packed;
            self.display.queued = output.queued;
            self.swap_display(self.read(0x50));
        }
    }
}
