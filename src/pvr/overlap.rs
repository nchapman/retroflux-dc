//! One software display render can run alongside the SH-4. Only the CPU
//! thread changes the guest timeline, presentation state or live VRAM.
use super::{
    Pvr, Scanout, Surface,
    framebuffer::PackedCommit,
    ta::{Pass, Triangle},
};
use std::{sync::Arc, thread};

struct Output {
    surface: Surface,
    packed: Option<PackedCommit>,
    packed_buf: Vec<[u8; 4]>,
    queued: Option<Scanout>,
    vram_buf: Vec<u8>,
    regs_buf: Box<[u32]>,
    passes: Arc<Vec<Pass>>,
    #[cfg(feature = "profile")]
    work: crate::profile::Work,
}

#[derive(Default)]
pub(super) struct Queue {
    enabled: bool,
    active: Option<thread::JoinHandle<Output>>,
    vram_buf: Option<Vec<u8>>,
    regs_buf: Option<Box<[u32]>>,
    packed_buf: Option<Vec<[u8; 4]>>,
    packed_commit: Option<PackedCommit>,
    triangle_bufs: Vec<Vec<Triangle>>,
}

impl Queue {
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
    p.remaining = Some(1_500_000);
    p.queue.active = Some(thread::spawn(|| panic!("render failed")));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.end_field()));
    assert!(result.is_err());
    assert!(p.queue.active.is_none());
    assert!(!p.queue.enabled);
    assert_eq!(p.remaining, None);
}

impl Clone for Queue {
    fn clone(&self) -> Self {
        // The machine is only cloned between public execution calls.
        assert!(self.active.is_none());
        Self::default()
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Also drain on unwind: an export may be unloaded after destruction.
        if let Some(worker) = self.active.take() {
            let _ = worker.join();
        }
    }
}

impl Pvr {
    pub(crate) fn begin_field(&mut self) {
        #[cfg(feature = "hardware")]
        if self.hardware.enabled {
            return;
        }
        self.queue.enabled = true;
    }

    pub(crate) fn end_field(&mut self) {
        self.queue.enabled = false;
        self.finish_render();
        // Snapshots can be restored between fields; drop transient pre-packed
        // data so a restored `pending` surface cannot reuse stale words.
        if let Some(packed) = self.queue.packed_commit.take() {
            self.queue.recycle_packed_buf(packed.into_buf());
        }
    }

    pub(super) fn submit(&mut self, vram: &[u8], passes: Vec<Pass>) {
        self.pending = None;
        if let Some(packed) = self.queue.packed_commit.take() {
            self.queue.recycle_packed_buf(packed.into_buf());
        }
        if passes.is_empty() {
            return;
        }
        // Texture targets leave the previous queued picture untouched.
        if !self.queue.enabled || self.read(0x60) & 0x100_0000 != 0 {
            self.pending = Some(self.render(vram, &passes));
            for pass in passes {
                self.queue.recycle_triangle_buf(pass.triangles);
            }
            return;
        }
        // The TA has already assembled the pass list. All remaining renderer
        // inputs (including background, textures and palette) are latched now.
        let regs = match self.queue.regs_buf.take() {
            Some(mut buf) if buf.len() == self.regs.len() => {
                buf.copy_from_slice(&self.regs);
                buf
            }
            _ => self.regs.clone(),
        };
        let mut bytes = self.queue.vram_buf.take().unwrap_or_default();
        bytes.resize(vram.len(), 0);
        bytes.copy_from_slice(vram);
        let packed_buf = self.queue.packed_buf.take().unwrap_or_default();
        let passes = Arc::new(passes);
        let submitted = Arc::clone(&passes);
        let worker = thread::Builder::new().spawn(move || {
            // No display write address: leave the picture queued for the
            // stepping thread to swap against its original display state.
            let mut renderer = Pvr {
                regs,
                ..Pvr::default()
            };
            let surface = renderer.render(&bytes, &submitted);
            let (packed, packed_buf) = surface.prepare_commit(packed_buf);
            Output {
                surface,
                packed,
                packed_buf,
                queued: renderer.display.queued,
                vram_buf: bytes,
                regs_buf: renderer.regs,
                passes: submitted,
                #[cfg(feature = "profile")]
                work: crate::profile::take_work(),
            }
        });
        match worker {
            Ok(worker) => self.queue.active = Some(worker),
            Err(_) => self.pending = Some(self.render(vram, &passes)),
        }
    }

    pub(super) fn finish_render(&mut self) {
        if let Some(worker) = self.queue.active.take() {
            let output = match worker.join() {
                Ok(output) => output,
                Err(panic) => {
                    self.remaining = None;
                    // Preserve the original panic if the field guard is
                    // already unwinding from a different failure.
                    if thread::panicking() {
                        return;
                    }
                    std::panic::resume_unwind(panic);
                }
            };
            #[cfg(feature = "profile")]
            crate::profile::merge(output.work);
            self.queue.vram_buf = Some(output.vram_buf);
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
