//! One software display render can run alongside the SH-4. Only the CPU
//! thread changes the guest timeline, presentation state or live VRAM.
use super::{Pvr, Scanout, Surface, ta::Pass};
use std::{sync::Arc, thread};

struct Output {
    surface: Surface,
    queued: Option<Scanout>,
    #[cfg(feature = "profile")]
    work: crate::profile::Work,
}

#[derive(Default)]
pub(super) struct Queue {
    enabled: bool,
    active: Option<thread::JoinHandle<Output>>,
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
    }

    pub(super) fn submit(&mut self, vram: &[u8], passes: Vec<Pass>) {
        self.pending = None;
        if passes.is_empty() {
            return;
        }
        // Texture targets leave the previous queued picture untouched.
        if !self.queue.enabled || self.read(0x60) & 0x100_0000 != 0 {
            self.pending = Some(self.render(vram, &passes));
            return;
        }
        // The TA has already assembled the pass list. All remaining renderer
        // inputs (including background, textures and palette) are latched now.
        let regs = self.regs.clone();
        let bytes = vram.to_vec();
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
            Output {
                surface,
                queued: renderer.display.queued,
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
            self.pending = Some(output.surface);
            self.display.queued = output.queued;
            self.swap_display(self.read(0x50));
        }
    }
}
