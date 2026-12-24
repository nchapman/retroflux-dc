//! A pass reads immutable VRAM and primitives and resolves only after every tile has finished.
//! Single-pass renders dispatch individual 32×32 tiles via lock-free work stealing into
//! L1-resident tile buffers; multi-pass renders preserve full-screen depth/secondary buffers
//! across 32-line row slices.
use super::{Pass, Primitive, Render};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

impl Render<'_> {
    pub(super) fn tiles(self, pass: &Pass, prims: &[Primitive], single_pass: bool) {
        let [width, height] = self.size;
        let workers = if width * height < 128 * 128 || prims.is_empty() {
            1
        } else {
            // Leave cores for the SH-4 and sound threads. They run alongside
            // most renders, and the guest waits on them, not on the picture.
            thread::available_parallelism()
                .map_or(1, |n| n.get().saturating_sub(2).max(1))
                .min((width / 32) * (height / 32))
        };
        if single_pass && width.is_multiple_of(32) && height.is_multiple_of(32) {
            self.dispatch_tiles(pass, prims, workers);
        } else {
            self.dispatch(pass, prims, workers.min(height / 32));
        }
    }

    fn dispatch_tiles(self, pass: &Pass, prims: &[Primitive], workers: usize) {
        let [width, height] = self.size;
        let tiles_x = width / 32;
        let tiles_y = height / 32;
        let total_tiles = tiles_x * tiles_y;
        let mut bins: Vec<Vec<&Primitive>> = vec![Vec::new(); total_tiles];
        for prim in prims {
            let [l, t, r, b] = prim.bounds;
            let ty0 = (t / 32).min(tiles_y);
            let ty1 = r_div_ceil(b, 32).min(tiles_y);
            let tx0 = (l / 32).min(tiles_x);
            let tx1 = r_div_ceil(r, 32).min(tiles_x);
            for ty in ty0..ty1 {
                let y = ty * 32;
                let row_off = ty * tiles_x;
                for tx in tx0..tx1 {
                    if prim.visible(tx * 32, y, self.size) {
                        bins[row_off + tx].push(prim);
                    }
                }
            }
        }
        let stride = width * 32;
        let row_locks: Vec<Mutex<&mut [u32]>> = self
            .pixels
            .chunks_exact_mut(stride)
            .map(Mutex::new)
            .collect();
        let next_tile = AtomicUsize::new(0);
        #[cfg(feature = "profile")]
        let work_pixels = std::sync::atomic::AtomicU64::new(0);
        #[cfg(feature = "profile")]
        let work_samples = std::sync::atomic::AtomicU64::new(0);

        let p = self.p;
        let vram = self.vram;
        let size = self.size;
        let run = || {
            let mut tile_px = [0u32; 1024];
            let mut tile_z = [0.0f32; 1024];
            let mut tile_sec = [0u32; 1024];
            #[cfg(feature = "profile")]
            let mut local_work = [0u64; 2];
            loop {
                let idx = next_tile.fetch_add(1, Ordering::Relaxed);
                if idx >= total_tiles {
                    break;
                }
                let bin = &bins[idx];
                if bin.is_empty() {
                    continue;
                }
                let ty_idx = idx / tiles_x;
                let tx_idx = idx % tiles_x;
                let tx = tx_idx * 32;
                let ty = ty_idx * 32;
                tile_px.fill(0);
                tile_z.fill(0.0);
                tile_sec.fill(0);
                let mut r = Render {
                    p,
                    vram,
                    size,
                    row_stride: 32,
                    origin_x: tx,
                    pixels: &mut tile_px,
                    depth: &mut tile_z,
                    secondary: &mut tile_sec,
                    #[cfg(feature = "profile")]
                    work: [0; 2],
                };
                r.tile(tx, ty, pass, bin);
                #[cfg(feature = "profile")]
                {
                    local_work[0] += r.work[0];
                    local_work[1] += r.work[1];
                }
                let mut row = row_locks[ty_idx].lock().unwrap();
                for dy in 0..32 {
                    let dst = dy * width + tx;
                    let src = dy * 32;
                    row[dst..dst + 32].copy_from_slice(&tile_px[src..src + 32]);
                }
            }
            #[cfg(feature = "profile")]
            {
                work_pixels.fetch_add(local_work[0], Ordering::Relaxed);
                work_samples.fetch_add(local_work[1], Ordering::Relaxed);
            }
        };

        if workers <= 1 {
            run();
        } else {
            thread::scope(|scope| share(scope, workers, &run));
        }
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter, add};
            add(Counter::PvrPixels, work_pixels.into_inner());
            add(Counter::PvrSamples, work_samples.into_inner());
        }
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
                row_stride: self.size[0],
                origin_x: 0,
                pixels,
                depth,
                secondary,
                #[cfg(feature = "profile")]
                work: [0; 2],
            })
            .collect();
        if workers <= 1 {
            for (i, row) in rows.iter_mut().enumerate() {
                row.row(i * 32, pass, prims);
            }
        } else {
            let queue = Mutex::new(rows.iter_mut().enumerate());
            let run = || loop {
                let next = queue.lock().unwrap().next();
                let Some((i, row)) = next else { break };
                row.row(i * 32, pass, prims);
            };
            thread::scope(|scope| share(scope, workers, &run));
        }
        #[cfg(feature = "profile")]
        for row in rows {
            use crate::profile::{Counter, add};
            add(Counter::PvrPixels, row.work[0]);
            add(Counter::PvrSamples, row.work[1]);
        }
    }
}

/// Run `work` on `workers` threads including this one. Each new thread takes
/// over half of the starting still to be done, as one takes a noticeable part
/// of a whole render.
fn share<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    mut workers: usize,
    work: &'scope (impl Fn() + Sync),
) {
    while workers > 1 {
        let theirs = workers / 2;
        let start = move || share(scope, theirs, work);
        if thread::Builder::new().spawn_scoped(scope, start).is_err() {
            break;
        }
        workers -= theirs;
    }
    work();
}

#[inline(always)]
fn r_div_ceil(a: usize, b: usize) -> usize {
    a.div_ceil(b)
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
            row_stride: 96,
            origin_x: 0,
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
