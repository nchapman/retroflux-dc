//! In-place snapshot fields. Read into a private candidate and publish only
//! after checking the entire state, including device and clock invariants.
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

pub(crate) fn invalid(reason: &'static str) -> Error {
    Error::new(0, Kind::Invariant(reason))
}

pub(crate) trait Field: Sized {
    fn size(&self) -> usize;
    fn save(&self, w: &mut Writer<'_>) -> Result<()>;
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()>;

    fn slice_size(items: &[Self]) -> usize {
        items.iter().map(Self::size).sum()
    }
    fn save_slice(items: &[Self], w: &mut Writer<'_>) -> Result<()> {
        items.iter().try_for_each(|item| item.save(w))
    }
    fn load_slice(items: &mut [Self], r: &mut Reader<'_>) -> Result<()> {
        items.iter_mut().try_for_each(|item| item.load(r))
    }
}

macro_rules! record {
    ($($record:tt)*) => {
        retroflux_state::state_record!($crate::snapshot::Field, retroflux_state::Error, fn size, save, load; $($record)*);
    };
}
pub(crate) use record;

macro_rules! primitives {
    ($($t:ty),*) => {$(
        impl Field for $t {
            fn size(&self) -> usize { Self::SIZE }
            fn save(&self,w:&mut Writer<'_>)->Result<()> { w.write(self) }
            fn load(&mut self,r:&mut Reader<'_>)->Result<()> { *self=r.read()?; Ok(()) }
            fn slice_size(items:&[Self])->usize { items.len()*Self::SIZE }
        }
    )*};
}
primitives!(i8, u16, i16, u32, i32, u64, i64, u128, i128, f32, f64, bool);

// Bulk copy the byte-addressed memories rather than issuing millions of fields.
impl Field for u8 {
    fn size(&self) -> usize {
        1
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(self)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        *self = r.read()?;
        Ok(())
    }
    fn slice_size(items: &[Self]) -> usize {
        items.len()
    }
    fn save_slice(items: &[Self], w: &mut Writer<'_>) -> Result<()> {
        w.bytes(items)
    }
    fn load_slice(items: &mut [Self], r: &mut Reader<'_>) -> Result<()> {
        r.bytes_into(items)
    }
}

impl Field for usize {
    fn size(&self) -> usize {
        8
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&(*self as u64))
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        *self =
            usize::try_from(r.read::<u64>()?).map_err(|_| invalid("index exceeds host range"))?;
        Ok(())
    }
}

impl<T: Field, const N: usize> Field for [T; N] {
    fn size(&self) -> usize {
        T::slice_size(self)
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        T::save_slice(self, w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        T::load_slice(self, r)
    }
}
impl<T: Field> Field for Box<[T]> {
    fn size(&self) -> usize {
        T::slice_size(self)
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        T::save_slice(self, w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        T::load_slice(self, r)
    }
}
impl<T: Field, const N: usize> Field for Box<[T; N]> {
    fn size(&self) -> usize {
        T::slice_size(&self[..])
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        T::save_slice(&self[..], w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        T::load_slice(&mut self[..], r)
    }
}
impl<A: Field, B: Field> Field for (A, B) {
    fn size(&self) -> usize {
        self.0.size() + self.1.size()
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        self.0.save(w)?;
        self.1.save(w)
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.0.load(r)?;
        self.1.load(r)
    }
}
impl<T: Field + Default> Field for Option<T> {
    fn size(&self) -> usize {
        1 + self.as_ref().map_or(0, Field::size)
    }
    fn save(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.is_some())?;
        if let Some(value) = self {
            value.save(w)?;
        }
        Ok(())
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        if r.read::<bool>()? {
            self.get_or_insert_default().load(r)?;
        } else {
            *self = None;
        }
        Ok(())
    }
}
