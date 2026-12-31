//! The SDK owns the complete libretro ABI, including Maple port metadata.

use retroflux_libretro_export::export_core;

export_core!(native_core::Core, geometry = native_core::EXPORT_GEOMETRY);
