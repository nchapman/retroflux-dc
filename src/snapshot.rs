//! In-place snapshot fields. Read into a private candidate and publish only
//! after checking the entire state, including device and clock invariants.
use retroflux_state::{Error, Kind, Reader, Result, Writer};

pub(crate) fn invalid(reason: &'static str) -> Error {
    Error::new(0, Kind::Invariant(reason))
}

retroflux_state::state_fields!(pub(crate) Field, Error, fn size, save, load);

macro_rules! record {
    ($($record:tt)*) => {
        retroflux_state::state_record!($crate::snapshot::Field, retroflux_state::Error, fn size, save, load; $($record)*);
    };
}
pub(crate) use record;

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

impl<T: Field> Field for Box<[T]> {
    retroflux_state::state_slice!(Field, Error, fn size, save, load; T);
}

impl<T: Field, const N: usize> Field for Box<[T; N]> {
    retroflux_state::state_slice!(Field, Error, fn size, save, load; T);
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
