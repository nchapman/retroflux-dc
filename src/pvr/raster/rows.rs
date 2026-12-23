//! A pass reads immutable VRAM and primitives and resolves only after every tile has finished.
//! Split all three writable buffers on the same 32-line boundaries. Each row
//! retains the original screen coordinates and ordered primitive list.
use super::{Pass, Primitive, Render};
use std::{sync::Mutex, thread};

impl Render<'_> {
    pub(super) fn tiles(self, pass: &Pass, prims: &[Primitive]) {
        let [width, height] = self.size;
        let workers = if width * height < 128 * 128 || prims.is_empty() {
            1
        } else {
            thread::available_parallelism()
                .map_or(1, usize::from)
                .min(height / 32)
        };
        self.dispatch(pass, prims, workers);
    }

    fn dispatch(self, pass: &Pass, prims: &[Primitive], workers: usize) {
        let stride = self.size[0] * 32;
        let mut rows: Vec<_> = self
            .pixels
            .chunks_exact_mut(stride)
            .zip(self.depth.chunks_exact_mut(stride))
            .zip(self.secondary.chunks_exact_mut(stride))
            .map(|((pixels, depth), secondary)| Render {
                p: self.p,
                vram: self.vram,
                size: self.size,
                pixels,
                depth,
                secondary,
                #[cfg(feature = "profile")]
                work: [0; 2],
            })
            .collect();
        if workers == 1 {
            for (i, row) in rows.iter_mut().enumerate() {
                row.row(i * 32, pass, prims);
            }
        } else {
            // Lock only to claim a row. The caller drains any remaining work
            // even if the OS declines a worker. No threads outlive the pass.
            let queue = Mutex::new(rows.iter_mut().enumerate());
            let run = || loop {
                let next = queue.lock().unwrap().next();
                let Some((i, row)) = next else { break };
                row.row(i * 32, pass, prims);
            };
            thread::scope(|scope| {
                for _ in 1..workers {
                    if thread::Builder::new().spawn_scoped(scope, run).is_err() {
                        break;
                    }
                }
                run();
            });
        }
        #[cfg(feature = "profile")]
        for row in rows {
            use crate::profile::{Counter, add};
            add(Counter::PvrPixels, row.work[0]);
            add(Counter::PvrSamples, row.work[1]);
        }
    }
}

#[test]
fn rows_keep_absolute_coordinates_and_merge_work_on_the_caller() {
    use super::{Pvr, Triangle};
    let p = Pvr::default();
    let mut t = Triangle::default();
    t.m.isp = 7 << 29;
    t.m.tsp[0] = (1 << 29) | (2 << 22) | (1 << 20);
    t.m.clip = [0, 0, 39, 14];
    for (v, (x, y)) in t.v.iter_mut().zip([(0., 0.), (96., 0.), (0., 96.)]) {
        v.x = x;
        v.y = y;
        v.z = 1.;
        v.attr[0].color = [1., 0., 0., 1.];
    }
    let prims = [Primitive::new(&t, 0.).unwrap()];
    for workers in [1, 3] {
        #[cfg(feature = "profile")]
        crate::profile::take();
        let mut pixels = vec![0; 96 * 96];
        let mut depth = vec![0.; pixels.len()];
        let mut secondary = vec![0; pixels.len()];
        Render {
            p: &p,
            vram: &[],
            size: [96, 96],
            pixels: &mut pixels,
            depth: &mut depth,
            secondary: &mut secondary,
            #[cfg(feature = "profile")]
            work: [0; 2],
        }
        .dispatch(&Pass::default(), &prims, workers);
        for (i, &pixel) in pixels.iter().enumerate() {
            let inside = i % 96 + i / 96 < 95;
            assert_eq!(
                pixel,
                if inside { 0xffff0000 } else { 0 },
                "{workers} workers at {i}"
            );
            assert_eq!(depth[i], if inside { 1. } else { 0. });
        }
        #[cfg(feature = "profile")]
        assert!(crate::profile::take().contains(&("dc.pvr.pixels", 96 * 95 / 2)));
    }
}
