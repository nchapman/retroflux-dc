//! Memory of the device that the CPU can look at whenever it likes, on any
//! thread. Hardly any picture is looked at, and doing so is slow, so they stay
//! there until someone does.
use super::{check, own};
use crate::Result;
use khronos_egl as egl;
use retroflux_graphics::gles::glow::{self, HasContext};
use std::{
    ffi::c_void,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

const STORAGE: u32 = glow::SHADER_STORAGE_BUFFER;
/// More than any driver lets a picture take.
const STUCK: egl::Time = 5_000_000_000;

type BufferStorage = unsafe extern "system" fn(u32, isize, *const c_void, u32);

/// Tells any thread when the device has done all that came before it.
pub(super) struct Fence {
    display: egl::Display,
    sync: egl::Sync,
}

// SAFETY: EGL lets any thread wait for a sync object or destroy it.
unsafe impl Send for Fence {}
// SAFETY: as above.
unsafe impl Sync for Fence {}

impl Fence {
    fn new(egl: &own::Egl, display: egl::Display) -> Result<Self> {
        // SAFETY: the display is that of the current context.
        let sync =
            unsafe { egl.create_sync(display, egl::SYNC_FENCE as egl::Enum, &[egl::ATTRIB_NONE])? };
        Ok(Self { display, sync })
    }

    /// Wait, but not for ever: a stuck device never gets to it. Returns whether
    /// this one did.
    #[must_use]
    pub fn wait(&self) -> bool {
        own::egl().is_ok_and(|egl| {
            // SAFETY: the sync object is of this display.
            let status = unsafe { egl.client_wait_sync(self.display, self.sync, 0, STUCK) };
            status == Ok(egl::CONDITION_SATISFIED)
        })
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        if let Ok(egl) = own::egl() {
            // SAFETY: the sync object is of this display, and nobody has it.
            let _ = unsafe { egl.destroy_sync(self.display, self.sync) };
        }
    }
}

/// A buffer that stays mapped.
struct Region {
    buffer: glow::Buffer,
    /// What `buffer` means something in, to compare only.
    context: usize,
    at: *const u32,
    len: usize,
}

// SAFETY: the mapping belongs to the process, not to a thread. Only `Rows`
// reads it, which see to it that it is still there and that nobody writes.
unsafe impl Send for Region {}
// SAFETY: as above.
unsafe impl Sync for Region {}

/// The context that is current on this thread.
fn current() -> Option<usize> {
    let context = own::egl().ok()?.get_current_context()?;
    Some(context.as_ptr() as usize)
}

enum Place {
    /// On the device, once the fence says so.
    Mapped(Arc<Region>, Arc<Fence>),
    /// The device had to go.
    Saved(Vec<u32>),
    /// It went without a warning, or is stuck.
    Lost,
}

/// The rows of a picture, each pixel an 0xAARRGGBB word.
pub(crate) struct Rows {
    len: usize,
    place: Mutex<Place>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.len
    }

    fn place(&self) -> MutexGuard<'_, Place> {
        self.place.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Copy them, as soon as they are there. Black if they never will be.
    pub fn read(&self) -> Vec<u32> {
        let mut place = self.place();
        if matches!(&*place, Place::Mapped(_, fence) if !fence.wait()) {
            *place = Place::Lost;
        }
        match &*place {
            Place::Mapped(region, _) => {
                // SAFETY: the pool unmaps a region only after `save` or `lose`,
                // which the lock keeps out. It has at least this many words, and
                // the device does not write to it again while this refers to it.
                unsafe { std::slice::from_raw_parts(region.at, self.len) }.to_vec()
            }
            Place::Saved(words) => words.clone(),
            Place::Lost => vec![0xff00_0000; self.len],
        }
    }

    /// What to show them from, if the current context is the one that drew
    /// them. It keeps what it has until the device is done with all that was
    /// asked of it until then.
    pub fn buffer(&self) -> Option<glow::Buffer> {
        match &*self.place() {
            Place::Mapped(region, _) if current() == Some(region.context) => Some(region.buffer),
            _ => None,
        }
    }

    fn save(&self) {
        let words = self.read();
        *self.place() = Place::Saved(words);
    }

    fn lose(&self) {
        let mut place = self.place();
        if matches!(*place, Place::Mapped(..)) {
            *place = Place::Lost;
        }
    }
}

/// Regions for one picture each, and where those are. All methods but `drop`
/// need the context that this was made in.
pub(super) struct Pool {
    storage: BufferStorage,
    display: egl::Display,
    regions: Vec<Arc<Region>>,
    rows: Vec<Weak<Rows>>,
}

impl Pool {
    /// None if the driver cannot leave buffers mapped.
    pub fn find(gl: &glow::Context) -> Option<Self> {
        let storage = own::function("glBufferStorageEXT");
        let extensions = gl.supported_extensions();
        if storage.is_null() || !extensions.contains("GL_EXT_buffer_storage") {
            return None;
        }
        let display = own::egl().ok()?.get_current_display()?;
        // Not every display has fences.
        Fence::new(own::egl().ok()?, display).ok()?;
        Some(Self {
            // SAFETY: this is what the extension declares.
            storage: unsafe { std::mem::transmute::<*const c_void, BufferStorage>(storage) },
            display,
            regions: Vec::new(),
            rows: Vec::new(),
        })
    }

    /// A buffer of this many words that nobody will look at any more.
    pub fn take(&mut self, gl: &glow::Context, len: usize) -> Result<Slot> {
        let unused = |region: &Arc<Region>| Arc::strong_count(region) == 1;
        if let Some(region) = self.regions.iter().find(|r| r.len == len && unused(r)) {
            return Ok(Slot(Arc::clone(region)));
        }
        // Games change to another size and stay there.
        for region in self.regions.extract_if(.., |r| r.len != len && unused(r)) {
            // SAFETY: the context is current, and nothing refers to the region.
            unsafe { gl.delete_buffer(region.buffer) };
        }
        let region = Arc::new(self.create(gl, len)?);
        self.regions.push(Arc::clone(&region));
        Ok(Slot(region))
    }

    fn create(&self, gl: &glow::Context, len: usize) -> Result<Region> {
        let flags = glow::MAP_READ_BIT | glow::MAP_PERSISTENT_BIT | glow::MAP_COHERENT_BIT;
        let bytes = i32::try_from(len * 4)?;
        let context = current().ok_or("no context is current")?;
        // SAFETY: the context is current and has the extension.
        unsafe {
            let buffer = gl.create_buffer()?;
            gl.bind_buffer(STORAGE, Some(buffer));
            (self.storage)(STORAGE, bytes as isize, std::ptr::null(), flags);
            let at = gl.map_buffer_range(STORAGE, 0, bytes, flags);
            gl.bind_buffer(STORAGE, None);
            if at.is_null() {
                gl.delete_buffer(buffer);
                check(gl)?;
                return Err("the driver does not map its memory".into());
            }
            Ok(Region {
                buffer,
                context,
                at: at.cast(),
                len,
            })
        }
    }

    /// The picture that the device has just been told to put in `slot`. Flush
    /// soon after this.
    pub fn fill(&mut self, slot: Slot) -> Result<(Arc<Rows>, Arc<Fence>)> {
        let fence = Arc::new(Fence::new(own::egl()?, self.display)?);
        let rows = Arc::new(Rows {
            len: slot.0.len,
            place: Mutex::new(Place::Mapped(slot.0, Arc::clone(&fence))),
        });
        self.rows.retain(|rows| rows.strong_count() > 0);
        self.rows.push(Arc::downgrade(&rows));
        Ok((rows, fence))
    }

    /// Give everything back, after copying what someone may still look at.
    pub fn destroy(mut self, gl: &glow::Context) {
        for rows in self.rows.drain(..).filter_map(|rows| rows.upgrade()) {
            rows.save();
        }
        for region in self.regions.drain(..) {
            // SAFETY: the context is current, and nobody looks at it any more.
            unsafe { gl.delete_buffer(region.buffer) };
        }
    }
}

impl Drop for Pool {
    /// The context is gone, and the memory with it.
    fn drop(&mut self) {
        for rows in self.rows.drain(..).filter_map(|rows| rows.upgrade()) {
            rows.lose();
        }
    }
}

/// Where a picture will go.
pub(super) struct Slot(Arc<Region>);

impl Slot {
    pub fn buffer(&self) -> glow::Buffer {
        self.0.buffer
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::Pixels;

    /// Have the device write `value` to every word of a new picture.
    fn picture(gl: &glow::Context, pool: &mut Pool, len: usize, value: u8) -> Pixels {
        let slot = pool.take(gl, len).unwrap();
        let bytes = vec![value; len * 4];
        // SAFETY: the context is current, and both buffers have this size.
        unsafe {
            let from = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::COPY_READ_BUFFER, Some(from));
            gl.buffer_data_u8_slice(glow::COPY_READ_BUFFER, &bytes, glow::STREAM_DRAW);
            gl.bind_buffer(glow::COPY_WRITE_BUFFER, Some(slot.buffer()));
            let (from, to) = (glow::COPY_READ_BUFFER, glow::COPY_WRITE_BUFFER);
            gl.copy_buffer_sub_data(from, to, 0, 0, bytes.len() as i32);
            gl.memory_barrier(glow::CLIENT_MAPPED_BUFFER_BARRIER_BIT);
            gl.bind_buffer(from, None);
            gl.bind_buffer(to, None);
        }
        let (rows, _) = pool.fill(slot).unwrap();
        // SAFETY: as above.
        unsafe { gl.flush() };
        check(gl).unwrap();
        Pixels::on_device(rows)
    }

    fn of(value: u8) -> [u32; 64] {
        [u32::from_ne_bytes([value; 4]); 64]
    }

    #[test]
    fn a_picture_is_nobody_elses_until_the_last_one_is_done_with_it() {
        let own = own::Own::open().unwrap();
        let gl = own.context().gl();
        let mut pool = Pool::find(gl).expect("a driver that leaves buffers mapped");
        let kept: Vec<_> = (0..5).map(|i| picture(gl, &mut pool, 64, i)).collect();
        for value in 10..20 {
            drop(picture(gl, &mut pool, 64, value));
        }
        assert_eq!(pool.regions.len(), 6);
        // From a thread without a context.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for (pixels, value) in kept.iter().zip(0..) {
                    assert!(!pixels.is_ready());
                    assert_eq!(**pixels, of(value));
                }
            });
        });
        drop(kept);
        // None are left of a size that is no longer in use.
        drop(picture(gl, &mut pool, 32, 1));
        assert_eq!(pool.regions.len(), 1);
        pool.destroy(gl);
    }

    #[test]
    fn only_the_context_that_drew_a_picture_shows_it_from_its_buffer() {
        let ours = own::Own::open().unwrap();
        let mut pool = Pool::find(ours.context().gl()).unwrap();
        let picture = picture(ours.context().gl(), &mut pool, 64, 7);
        let shown = picture.show(crate::View {
            width: 8,
            height: 8,
            offset: [0, 0],
            clip: [0, 0, 8, 8],
            border: 0,
        });
        let has_buffer = || shown.shown().unwrap().0.buffer().is_some();
        assert!(has_buffer());
        // This is current from here on, and numbers its buffers from 1 as well.
        let other = own::Own::open().unwrap();
        assert!(!has_buffer());
        assert_eq!(shown[0] & 0xff_ffff, 0x07_0707);
        drop(other);
        drop(pool);
    }

    #[test]
    fn a_picture_that_the_device_never_finishes_is_black() {
        let own = own::Own::open().unwrap();
        let gl = own.context().gl();
        let mut pool = Pool::find(gl).unwrap();
        let slot = pool.take(gl, 64).unwrap();
        let never = Fence {
            display: pool.display,
            // SAFETY: EGL refuses to wait for this, or to destroy it.
            sync: unsafe { egl::Sync::from_ptr(std::ptr::null_mut()) },
        };
        let rows = Rows {
            len: 64,
            place: Mutex::new(Place::Mapped(slot.0, Arc::new(never))),
        };
        assert_eq!(rows.read(), [0xff00_0000; 64]);
        // It is not shown from there either.
        assert!(rows.buffer().is_none());
        pool.destroy(gl);
    }

    #[test]
    fn a_picture_outlives_its_device_unless_that_is_lost() {
        let own = own::Own::open().unwrap();
        let gl = own.context().gl();
        let mut pool = Pool::find(gl).unwrap();
        let saved = picture(gl, &mut pool, 64, 7);
        pool.destroy(gl);
        let mut pool = Pool::find(gl).unwrap();
        let looked_at = picture(gl, &mut pool, 64, 8);
        assert_eq!(*looked_at, of(8));
        let lost = picture(gl, &mut pool, 64, 9);
        drop(pool);
        drop(own);
        assert_eq!(*saved, of(7));
        assert_eq!(*looked_at, of(8));
        assert_eq!(*lost, [0xff00_0000; 64]);
    }
}
