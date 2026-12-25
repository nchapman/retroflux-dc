//! One SDK export. The pinned export_core! macro infers controller choices
//! only for all-digital layouts; a Dreamcast pad also has analog descriptors.
//! Keep those descriptors and register the four physical ports explicitly.
//! All machine calls and callback lifetimes follow retroflux-libretro-export
//! 194efc5's ABI contract. libretro_symbols! checks the complete signature set.
use retroflux_libretro_export::{Callback, Export, State, VideoGeometry, libretro_symbols, sys};
use std::{
    cell::RefCell,
    ffi::{c_char, c_void},
};

type Core = native_core::Core;
thread_local! {
    static STATE: RefCell<State<Core>> = RefCell::default();
    // Some frontends retain the nested descriptions after the callback. The
    // export is single-threaded; keep the strings and choices alive until exit.
    static DEVICES: [sys::retro_controller_description; 2] = const { [
        sys::retro_controller_description { desc: c"Dreamcast Controller".as_ptr(), id: sys::RETRO_DEVICE_JOYPAD },
        sys::retro_controller_description { desc: c"Disconnected".as_ptr(), id: sys::RETRO_DEVICE_NONE },
    ] };
}

extern "C" fn context_reset() {
    CORE.context_reset();
}
extern "C" fn context_destroy() {
    CORE.context_destroy();
}

#[allow(
    unsafe_code,
    reason = "libretro ABI requires a trusted host callback and state contract"
)]
// SAFETY: STATE belongs exclusively to this one export. FB_R_SIZE can
// describe 1024 longwords by 1024 interlaced line pairs.
static CORE: Export<Core> = unsafe { Export::new(&STATE, None, context_reset, context_destroy) }
    .with_geometry(VideoGeometry::bounded(2048, 2048));

#[allow(
    unsafe_code,
    reason = "libretro ABI requires a trusted host callback and state contract"
)]
unsafe fn register_ports(env: sys::retro_environment_t) {
    let Some(env) = env else { return };
    DEVICES.with(|devices| {
        let mut ports = std::array::from_fn::<_, 5, _>(|port| match port {
            4 => sys::retro_controller_info {
                types: std::ptr::null(),
                num_types: 0,
            },
            _ => sys::retro_controller_info {
                types: &devices[usize::from(port != 0)],
                num_types: 1,
            },
        });
        // SAFETY: the ABI supplies a valid environment callback. The table is
        // terminated, and each non-null types pointer describes one live entry.
        unsafe {
            env(
                sys::RETRO_ENVIRONMENT_SET_CONTROLLER_INFO,
                ports.as_mut_ptr().cast(),
            )
        };
    });
}

// SAFETY: as in the SDK export, the host owns the ABI arguments, keeps
// callbacks valid through deinit and supplies readable/writable buffers for
// the declared sizes. No host pointer is dereferenced here.
libretro_symbols! {
    retro_api_version() -> u32 { sys::RETRO_API_VERSION }
    retro_set_environment(cb: sys::retro_environment_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Environment(cb)); register_ports(cb); }
    }
    retro_set_video_refresh(cb: sys::retro_video_refresh_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Video(cb)) }
    }
    retro_set_audio_sample(cb: sys::retro_audio_sample_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Sample(cb)) }
    }
    retro_set_audio_sample_batch(cb: sys::retro_audio_sample_batch_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Batch(cb)) }
    }
    retro_set_input_poll(cb: sys::retro_input_poll_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Poll(cb)) }
    }
    retro_set_input_state(cb: sys::retro_input_state_t) -> () {
        // SAFETY: Host callback remains valid until deinit.
        unsafe { CORE.register(Callback::Input(cb)) }
    }
    retro_get_system_info(out: *mut sys::retro_system_info) -> () {
        // SAFETY: Host provides writable storage for this ABI structure.
        unsafe { CORE.system_info(out) }
    }
    retro_get_system_av_info(out: *mut sys::retro_system_av_info) -> () {
        // SAFETY: Host provides writable storage for this ABI structure.
        unsafe { CORE.av_info(out) }
    }
    retro_init() -> () { CORE.init() }
    retro_deinit() -> () { CORE.deinit() }
    retro_load_game(game: *const sys::retro_game_info) -> bool {
        // SAFETY: Game metadata and path remain readable throughout load.
        unsafe { CORE.load(game) }
    }
    retro_unload_game() -> () { CORE.unload() }
    retro_run() -> () { CORE.run() }
    retro_reset() -> () { CORE.reset() }
    retro_set_controller_port_device(port: u32, device: u32) -> () { CORE.controller(port, device) }
    retro_get_region() -> u32 { CORE.region() }
    retro_serialize_size() -> usize { CORE.serialize_size() }
    retro_serialize(data: *mut c_void, size: usize) -> bool {
        // SAFETY: Host supplies size writable bytes.
        unsafe { CORE.serialize(data, size) }
    }
    retro_unserialize(data: *const c_void, size: usize) -> bool {
        // SAFETY: Host supplies size readable bytes.
        unsafe { CORE.unserialize(data, size) }
    }
    retro_get_memory_data(id: u32) -> *mut c_void { CORE.memory_data(id) }
    retro_get_memory_size(id: u32) -> usize { CORE.memory_size(id) }
    retro_cheat_reset() -> () {}
    retro_cheat_set(_index: u32, _enabled: bool, _code: *const c_char) -> () {}
    retro_load_game_special(_kind: u32, _info: *const sys::retro_game_info, _count: usize) -> bool { false }
}
