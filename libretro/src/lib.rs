//! The only provider of libretro symbols in this library.
use retroflux_libretro_export::{VideoGeometry, export_core};

// FB_R_SIZE can describe 1024 longwords by 1024 interlaced line pairs.
export_core!(
    native_core::ExportCore,
    Xrgb8888,
    geometry = VideoGeometry::bounded(2048, 2048),
);
