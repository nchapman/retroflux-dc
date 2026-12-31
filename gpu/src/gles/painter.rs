//! Draws one scene at a time and leaves it where the CPU can read it.
use super::{
    check,
    order::{Order, Rect},
    own::function,
    rows::{Fence, Pool, Rows, Slot},
    shaders,
    shaders::{InPlace, Places},
    take_over,
    textures::{Gl, numbered},
};
use crate::{
    Cast, Frame, Pixels, RAM, Result, Run, State, Step, Texture, VERTEX,
    shaders::{ROWS, TEXTURED as TEXTURED_DRAW},
    textures::{Palette, Textures, Want, first_color},
};
use retroflux_graphics::{
    Acceleration,
    gles::{
        GlesContext,
        glow::{self, HasContext},
    },
};
use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    iter,
    ops::Range,
    sync::Arc,
};

const STORAGE: u32 = glow::SHADER_STORAGE_BUFFER;
const UNIFORM: u32 = glow::UNIFORM_BUFFER;

/// Blocks for uniforms.
const GLOBALS: u32 = 0;
const TABLES: u32 = 1;
/// Blocks for storage.
const VOLUMES: u32 = 0;
const BINS: u32 = 1;
/// Units for textures.
const ACCUMULATION: u32 = 0;
const TEXTURES: [u32; 2] = [1, 2];

const PLACES: Places = &[
    ((0, 0), GLOBALS as u8),
    ((0, 1), TABLES as u8),
    ((0, 3), VOLUMES as u8),
    ((0, 4), BINS as u8),
    ((1, 0), ACCUMULATION as u8),
    ((1, 1), TEXTURES[0] as u8),
    ((1, 2), TEXTURES[1] as u8),
];

/// Entries of a frame's tables that are for fog. The rest is the palette.
const FOG_BYTES: usize = 128 * 4;
/// Where a frame's globals have these.
const SHADOW_SCALE: usize = 84;
const PALETTE_FORMAT: usize = 88;
const STRIDE: usize = 92;

/// The planes that say what is nearest.
const DEPTHS: u32 = glow::DEPTH_BUFFER_BIT | glow::STENCIL_BUFFER_BIT;

/// The bits of the TSP word that have a texture filtered.
const SMOOTH: u32 = 0x6000;
const TEXTURED: u32 = 1 << 3;
const MIPPED: u32 = 1 << 31;
const BUMP: u32 = 4 << 27;

/// How many pictures the device may be behind. Each adds to how late the player
/// sees anything, but without any the CPU and the device take turns.
const BEHIND: usize = 2;

/// The words of a `Material` that matter here.
type Material = [u32; 8];

/// Has the driver put the first row at the top and depth between 0 and 1, as
/// every other API does. Without it most of the depths would round to the same.
#[derive(Clone, Copy)]
pub(super) struct Clip(unsafe extern "system" fn(u32, u32));

impl Clip {
    const LOWER_LEFT: u32 = 0x8ca1;
    const UPPER_LEFT: u32 = 0x8ca2;
    const NEGATIVE_ONE_TO_ONE: u32 = 0x935e;
    const ZERO_TO_ONE: u32 = 0x935f;

    fn find(gl: &glow::Context) -> Result<Self> {
        let found = function("glClipControlEXT");
        if found.is_null() || !gl.supported_extensions().contains("GL_EXT_clip_control") {
            return Err("the OpenGL ES driver lacks GL_EXT_clip_control".into());
        }
        // SAFETY: this is what the extension declares.
        Ok(Self(unsafe {
            std::mem::transmute::<*const std::ffi::c_void, unsafe extern "system" fn(u32, u32)>(
                found,
            )
        }))
    }

    fn set(self, ours: bool) {
        // SAFETY: the current context has the extension.
        unsafe {
            if ours {
                self.0(Self::UPPER_LEFT, Self::ZERO_TO_ONE);
            } else {
                self.0(Self::LOWER_LEFT, Self::NEGATIVE_ONE_TO_ONE);
            }
        }
    }
}

/// Has the secondary buffer attached next to the picture. Shaders read it where
/// they draw, and masks say which of the two a draw changes.
#[derive(Clone, Copy)]
struct Beside(unsafe extern "system" fn(u32, u8, u8, u8, u8));

impl Beside {
    /// None if the driver cannot do that.
    fn find(gl: &glow::Context) -> Option<Self> {
        let found = function("glColorMaskiEXT");
        let extensions = gl.supported_extensions();
        let has = |name| extensions.contains(name);
        if found.is_null()
            || !has("GL_EXT_draw_buffers_indexed")
            || !has("GL_EXT_shader_framebuffer_fetch")
        {
            return None;
        }
        // SAFETY: this is what the extension declares.
        Some(Self(unsafe {
            std::mem::transmute::<
                *const std::ffi::c_void,
                unsafe extern "system" fn(u32, u8, u8, u8, u8),
            >(found)
        }))
    }

    /// Have draws change only this color.
    fn aim(self, into: usize) {
        for color in 0..2 {
            let on = u8::from(color == into);
            // SAFETY: the current context has the extension.
            unsafe { self.0(color as u32, on, on, on, on) };
        }
    }
}

/// What it draws to, all of one size. The first is the picture, and the second
/// a buffer that a scene can blend with.
#[derive(Default)]
struct Target {
    size: [u32; 2],
    colors: [Option<glow::Texture>; 2],
    /// What a draw reads while the secondary buffer may itself be drawn to.
    copy: Option<glow::Texture>,
    /// With a stencil. See `Mark`.
    depth: Option<glow::Renderbuffer>,
    framebuffers: [Option<glow::Framebuffer>; 2],
    /// With both colors, if there is a `Beside`.
    both: Option<glow::Framebuffer>,
}

/// What `draw.wgsl` has fixed for a program.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
struct Look {
    rejects: bool,
    shadowed: bool,
    two_volume: bool,
    secondary: bool,
    /// It draws to the second color that is attached.
    beside: bool,
    punch: bool,
    pcw: u32,
    /// TSP and TCW of each set of parameters.
    words: [[u32; 2]; 2],
    /// `NUMBERS0` and `NUMBERS1`.
    numbers: [u32; 2],
}

impl Look {
    /// `beside` is whether both colors are attached.
    fn new(state: State, material: &Material, beside: bool) -> Self {
        let beside = beside && state.writes_secondary();
        let &[pcw, tsp0, tcw0, tsp1, tcw1, _, _, flags, ..] = material;
        if state.reads_secondary() {
            // Only which pixels it has matters, and only alpha tests depend on
            // the color.
            let punch = flags & 7 == 4;
            if !punch {
                return Self {
                    rejects: state.rejects,
                    shadowed: state.shadowed && state.rejects,
                    secondary: true,
                    beside,
                    pcw: if state.rejects { pcw & 3 << 16 } else { 0 },
                    ..Self::default()
                };
            }
        }
        let textured = pcw & TEXTURED != 0;
        let words = |tsp: u32, tcw: u32| {
            // Color combination, fog, clamping and use of alpha.
            let mut fixed = [tsp & 0x00f0_0000, 0];
            if textured {
                fixed[0] |= tsp & 0x0008_00c0;
                if tcw & 7 << 27 == BUMP {
                    fixed[1] |= BUMP;
                }
                if tcw & MIPPED != 0 {
                    fixed[0] |= tsp & 0x6f00;
                    fixed[1] |= MIPPED;
                }
            }
            fixed
        };
        let numbers = |tsp: u32, tcw: u32| {
            if textured && numbered(Texture::new(tsp, tcw, 0)) {
                1 + u32::from(tsp & SMOOTH != 0)
            } else {
                0
            }
        };
        let clip = if state.rejects { 3 << 16 } else { 0 };
        Self {
            rejects: state.rejects,
            shadowed: state.shadowed,
            two_volume: state.two_volume,
            secondary: state.reads_secondary(),
            beside,
            punch: flags & 7 == 4,
            pcw: pcw & (clip | TEXTURED | 4),
            words: [
                words(tsp0, tcw0),
                if state.two_volume {
                    words(tsp1, tcw1)
                } else {
                    [0; 2]
                },
            ],
            numbers: [
                numbers(tsp0, tcw0),
                if state.two_volume {
                    numbers(tsp1, tcw1)
                } else {
                    0
                },
            ],
        }
    }

    fn constants(self) -> [(&'static str, u32); 12] {
        let [[tsp0, tcw0], [tsp1, tcw1]] = self.words;
        [
            ("REJECTS", self.rejects.into()),
            ("SHADOWED", self.shadowed.into()),
            ("TWO_VOLUME", self.two_volume.into()),
            ("SECONDARY", self.secondary.into()),
            ("PUNCH", self.punch.into()),
            ("PCW", self.pcw),
            ("TSP0", tsp0),
            ("TCW0", tcw0),
            ("TSP1", tsp1),
            ("TCW1", tcw1),
            ("NUMBERS0", self.numbers[0]),
            ("NUMBERS1", self.numbers[1]),
        ]
    }
}

/// How to filter a texture and what lies past its edges.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Sampling {
    /// The bits of the TSP word to clamp and to mirror.
    edges: u32,
    smooth: bool,
    mipped: bool,
}

/// Vertices that can be drawn at once.
#[derive(Clone)]
struct Draw {
    state: State,
    look: Look,
    textures: [Option<(glow::Texture, glow::Sampler)>; 2],
    /// `Here`.
    here: [u32; 5],
    range: Range<u32>,
    place: Rect,
}

impl Draw {
    /// Whether only the vertices differ.
    fn is_like(&self, other: &Self) -> bool {
        self.textures == other.textures
            && self.look == other.look
            && self.state == other.state
            && self.here == other.here
    }
}

/// Vertices to put elsewhere, so that fewer draws do.
#[derive(Default)]
struct Moves {
    /// Where all of them are now, in the order they should have. Empty if they
    /// can stay.
    from: Vec<Range<u32>>,
    /// Those before this one are in `from`, if it has any.
    done: u32,
    places: Vec<Rect>,
    order: Order,
}

impl Moves {
    /// Join the draws that can be.
    fn join(&mut self, actions: Vec<Action>, vertices: u32) -> Vec<Action> {
        self.from.clear();
        self.done = 0;
        let mut out = Vec::with_capacity(actions.len());
        let mut run: Vec<Draw> = Vec::new();
        for action in actions {
            match action {
                Action::Draw(draw) if !draw.state.uses_secondary() => {
                    if run
                        .last()
                        .is_some_and(|last| last.range.end != draw.range.start)
                    {
                        self.join_run(&mut run, &mut out);
                    }
                    run.push(draw);
                }
                other => {
                    self.join_run(&mut run, &mut out);
                    out.push(other);
                }
            }
        }
        self.join_run(&mut run, &mut out);
        if !self.from.is_empty() {
            self.from.push(self.done..vertices);
        }
        out
    }

    /// Join these, whose vertices come one after the other.
    fn join_run(&mut self, run: &mut Vec<Draw>, out: &mut Vec<Action>) {
        self.places.clear();
        self.places.extend(run.iter().map(|draw| draw.place));
        self.order
            .arrange(&self.places, |a, b| run[a].is_like(&run[b]));
        if self.order.groups().len() == run.len() {
            out.extend(run.drain(..).map(Action::Draw));
            return;
        }
        let mut at = run[0].range.start;
        self.from.push(self.done..at);
        for mut group in self.order.groups() {
            let start = at;
            let first = group.next().expect("not empty");
            for draw in iter::once(first).chain(group) {
                let range = run[draw].range.clone();
                at += range.end - range.start;
                self.from.push(range);
            }
            out.push(Action::Draw(Draw {
                range: start..at,
                ..run[first].clone()
            }));
        }
        self.done = at;
        run.clear();
    }
}

enum Action {
    ClearDepth,
    Draw(Draw),
    Cast(Cast, Range<u32>),
    Darken(Range<u32>),
}

/// Bits of the stencil.
struct Mark;

impl Mark {
    /// In shadow, going by the volumes that have ended.
    const SHADOW: u32 = 1;
    /// Inside of the volume that has yet to end.
    const INSIDE: u32 = 2;
    /// Volumes can shadow it.
    const SHADOWED: u32 = 128;
}

/// Draws scenes in the context it was created in, which must be current and is
/// what all of its methods must be given. Dropping it leaks what it holds;
/// `destroy` does not.
pub(crate) struct Painter {
    clip: Clip,
    beside: Option<Beside>,
    /// The GPU can sample twice along the longer axis of a footprint.
    anisotropic: bool,
    /// What all `programs` begin with.
    vertex: Option<glow::Shader>,
    /// With where the members of `Here` go, unless it does without them.
    programs: HashMap<Look, (glow::Program, Vec<Option<glow::UniformLocation>>)>,
    samplers: HashMap<Sampling, glow::Sampler>,
    textures: Textures<glow::Texture>,
    moves: Moves,
    inputs: Option<glow::VertexArray>,
    vertices: Option<glow::Buffer>,
    uniforms: [Option<glow::Buffer>; 2],
    storage: [Option<glow::Buffer>; 2],
    /// Where the driver puts pictures for the CPU, in rows.
    pool: Option<Pool>,
    /// The only such place, if it does not let the CPU look at any time.
    rows: Option<glow::Buffer>,
    /// The last picture, if it went to the pool.
    drawn: Option<Arc<Rows>>,
    /// Those that the device may not have finished.
    behind: VecDeque<Arc<Fence>>,
    /// Puts it there.
    unroll: Option<glow::Program>,
    target: Target,
    pending: bool,
    failed: bool,
}

impl Painter {
    /// # Errors
    /// If the device lacks something, such as memory.
    pub fn new(context: &GlesContext) -> Result<Self> {
        let gl = context.gl();
        let mut painter = Self {
            clip: Clip::find(gl)?,
            beside: Beside::find(gl),
            // Drivers without a GPU take far more than two samples, and blur
            // what has its natural size.
            anisotropic: context.acceleration() != Acceleration::Software
                && gl
                    .supported_extensions()
                    .contains("GL_EXT_texture_filter_anisotropic"),
            vertex: None,
            programs: HashMap::new(),
            samplers: HashMap::new(),
            textures: Textures::default(),
            moves: Moves::default(),
            inputs: None,
            vertices: None,
            uniforms: [None; 2],
            storage: [None; 2],
            pool: Pool::find(gl),
            rows: None,
            drawn: None,
            behind: VecDeque::new(),
            unroll: None,
            target: Target::default(),
            pending: false,
            failed: false,
        };
        if let Err(e) = painter.create(gl) {
            painter.destroy(context);
            return Err(e);
        }
        Ok(painter)
    }

    /// Everything that does not depend on what is drawn.
    fn create(&mut self, gl: &glow::Context) -> Result<()> {
        take_over(gl)?;
        // SAFETY: the context is current, and each object is recorded for
        // `destroy`. The attributes are those of a `Frame`'s vertices.
        unsafe {
            let limit = |name| gl.get_parameter_i32(name).max(0) as usize;
            if limit(glow::MAX_FRAGMENT_SHADER_STORAGE_BLOCKS) < self.storage.len() {
                return Err("the GPU cannot draw with storage buffers".into());
            }
            for buffer in self.storage.iter_mut().chain(&mut self.uniforms) {
                *buffer = Some(gl.create_buffer()?);
            }
            if self.pool.is_none() {
                self.rows = Some(gl.create_buffer()?);
            }
            self.vertices = Some(gl.create_buffer()?);
            self.inputs = Some(gl.create_vertex_array()?);
            gl.bind_vertex_array(self.inputs);
            gl.bind_buffer(glow::ARRAY_BUFFER, self.vertices);
            let stride = VERTEX as i32;
            for (at, count, offset) in [(0, 3, 0), (1, 2, 12), (2, 2, 20)] {
                gl.vertex_attrib_pointer_f32(at, count, glow::FLOAT, false, stride, offset);
            }
            for (at, offset) in [(3, 28), (4, 32), (5, 36), (6, 40)] {
                gl.vertex_attrib_pointer_f32(at, 4, glow::UNSIGNED_BYTE, true, stride, offset);
            }
            gl.vertex_attrib_pointer_i32(7, 1, glow::UNSIGNED_INT, stride, 44);
            for at in 0..8 {
                gl.enable_vertex_attrib_array(at);
            }
            gl.bind_vertex_array(None);
        }
        self.vertex = Some(shaders::vertex(gl, &TEXTURED_DRAW, PLACES)?);
        self.unroll = Some(shaders::compute(gl, &ROWS, &[((0, 0), 0), ((0, 1), 0)])?);
        check(gl)
    }

    /// Replace part of video memory, from byte `at`.
    ///
    /// # Panics
    /// Outside of video memory, or while drawing.
    pub fn write_ram(&mut self, at: usize, bytes: &[u8]) {
        assert!(!self.pending, "video memory is in use");
        assert!(at <= RAM && bytes.len() <= RAM - at, "not video memory");
        self.textures.write(at, bytes);
    }

    /// Start drawing. Call `finish` next.
    ///
    /// # Errors
    /// If the context is lost or stuck, or lacks something, such as memory. The painter
    /// is of no use after that.
    ///
    /// # Panics
    /// If the frame does not have the sizes and ranges that it should.
    pub fn draw(&mut self, context: &GlesContext, frame: &Frame<'_>) -> Result<()> {
        // Stays set if this fails or unwinds, half way through anything.
        if std::mem::replace(&mut self.failed, true) {
            return Err("an earlier picture failed".into());
        }
        assert!(!self.pending, "the GPU is still busy");
        frame.check();
        let gl = context.gl();
        take_over(gl)?;
        if self.target.size != frame.size {
            self.create_target(gl, frame.size)?;
        }
        self.drawn = None;
        while self.behind.len() >= BEHIND {
            if !self.behind.pop_front().expect("not empty").wait() {
                return Err("the GPU is stuck".into());
            }
        }
        let len = frame.size[0] as usize * frame.size[1] as usize;
        let pool = self.pool.as_mut();
        let slot = pool.map(|pool| pool.take(gl, len)).transpose()?;
        let palette = Palette {
            format: word(frame, PALETTE_FORMAT),
            colors: bytemuck::pod_collect_to_vec(&frame.tables[FOG_BYTES..]),
        };
        self.textures.begin(&mut Gl::new(gl), palette);
        let actions = self.plan(gl, frame, word(frame, STRIDE))?;
        let actions = self
            .moves
            .join(actions, (frame.vertices.len() / VERTEX) as u32);
        self.upload(gl, frame)?;
        self.record(gl, frame, &actions);
        self.leave(gl, slot.as_ref());
        if let (Some(pool), Some(slot)) = (&mut self.pool, slot) {
            let (rows, fence) = pool.fill(slot)?;
            self.drawn = Some(rows);
            self.behind.push_back(fence);
        } else {
            self.pending = true;
        }
        // SAFETY: the context is current.
        unsafe { gl.flush() };
        check(gl)?;
        self.failed = false;
        Ok(())
    }

    /// Wait until the picture is drawn, if nobody can do that later.
    ///
    /// # Errors
    /// If the context is lost.
    pub fn finish(&mut self, context: &GlesContext) -> Result<()> {
        if !std::mem::take(&mut self.pending) {
            // Any error by now is the host's.
            return Ok(());
        }
        // SAFETY: the context is current.
        unsafe { context.gl().finish() };
        check(context.gl()).inspect_err(|_| self.failed = true)
    }

    /// The last picture.
    ///
    /// # Errors
    /// If the context is lost.
    ///
    /// # Panics
    /// While drawing.
    pub fn read(&mut self, context: &GlesContext) -> Result<Pixels> {
        assert!(!self.pending, "the picture is not finished");
        if let Some(rows) = self.drawn.take() {
            return Ok(Pixels::on_device(rows));
        }
        let gl = context.gl();
        let [width, height] = self.target.size.map(|n| n as usize);
        let bytes = width * height * 4;
        let mut out = vec![0; width * height];
        // SAFETY: the context is current. `leave_rows` put this many bytes in
        // the buffer, which stay mapped while they are copied.
        unsafe {
            gl.bind_buffer(STORAGE, self.rows);
            let from = gl.map_buffer_range(STORAGE, 0, bytes as i32, glow::MAP_READ_BIT);
            if !from.is_null() {
                let from = std::slice::from_raw_parts(from, bytes);
                bytemuck::cast_slice_mut(&mut out).copy_from_slice(from);
                gl.unmap_buffer(STORAGE);
            }
            gl.bind_buffer(STORAGE, None);
        }
        check(gl).inspect_err(|_| self.failed = true)?;
        Ok(out.into())
    }

    /// Put the picture where the CPU can read it.
    fn leave_rows(&self, gl: &glow::Context, slot: Option<&Slot>) {
        let [width, height] = self.target.size;
        // SAFETY: the context is current. The buffer has room for every pixel,
        // and the shader stays within that.
        unsafe {
            gl.use_program(self.unroll);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, self.target.colors[0]);
            gl.bind_sampler(0, None);
            let rows = slot.map(Slot::buffer).or(self.rows);
            gl.bind_buffer_base(STORAGE, 0, rows);
            gl.dispatch_compute(width.div_ceil(16), height.div_ceil(16), 1);
            gl.memory_barrier(
                glow::BUFFER_UPDATE_BARRIER_BIT
                    | glow::CLIENT_MAPPED_BUFFER_BARRIER_BIT
                    | glow::SHADER_STORAGE_BARRIER_BIT,
            );
        }
    }

    /// Whether nothing is left that `finish` would wait for.
    pub fn is_idle(&self) -> bool {
        !self.pending
    }

    /// Have the next picture fail as it does on a lost device.
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// Give everything back to the context.
    pub fn destroy(mut self, context: &GlesContext) {
        let gl = context.gl();
        self.target.release(gl);
        self.textures.destroy(&mut Gl::new(gl));
        if let Some(pool) = self.pool.take() {
            pool.destroy(gl);
        }
        // SAFETY: the context is current, and these are its own. It keeps what
        // it still draws with until that is done.
        unsafe {
            let programs = self.programs.into_values().map(|(program, _)| program);
            for program in programs.chain(self.unroll) {
                gl.delete_program(program);
            }
            if let Some(vertex) = self.vertex {
                gl.delete_shader(vertex);
            }
            for sampler in self.samplers.into_values() {
                gl.delete_sampler(sampler);
            }
            for buffer in self
                .storage
                .into_iter()
                .chain(self.uniforms)
                .chain([self.rows, self.vertices])
                .flatten()
            {
                gl.delete_buffer(buffer);
            }
            if let Some(inputs) = self.inputs {
                gl.delete_vertex_array(inputs);
            }
        }
        let _ = check(gl);
    }

    fn create_target(&mut self, gl: &glow::Context, size: [u32; 2]) -> Result<()> {
        self.target.release(gl);
        let [width, height] = size.map(|n| n as i32);
        let target = &mut self.target;
        // SAFETY: the context is current, and each object is recorded for
        // `release`.
        unsafe {
            for texture in target.colors.iter_mut().chain([&mut target.copy]) {
                *texture = Some(gl.create_texture()?);
                gl.bind_texture(glow::TEXTURE_2D, *texture);
                gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width, height);
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
                }
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            target.depth = Some(gl.create_renderbuffer()?);
            gl.bind_renderbuffer(glow::RENDERBUFFER, target.depth);
            gl.renderbuffer_storage(glow::RENDERBUFFER, glow::DEPTH32F_STENCIL8, width, height);
            gl.bind_renderbuffer(glow::RENDERBUFFER, None);
            let [picture, secondary] = target.colors;
            let [first, second] = &mut target.framebuffers;
            let both = self
                .beside
                .map(|_| (&mut target.both, [picture, secondary]));
            for (framebuffer, colors) in [(first, [picture, None]), (second, [secondary, None])]
                .into_iter()
                .chain(both)
            {
                *framebuffer = Some(gl.create_framebuffer()?);
                gl.bind_framebuffer(glow::FRAMEBUFFER, *framebuffer);
                let places = [glow::COLOR_ATTACHMENT0, glow::COLOR_ATTACHMENT1];
                for (place, color) in places.into_iter().zip(colors) {
                    let texture = glow::TEXTURE_2D;
                    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, place, texture, color, 0);
                }
                gl.draw_buffers(&places[..colors.iter().flatten().count()]);
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::DEPTH_STENCIL_ATTACHMENT,
                    glow::RENDERBUFFER,
                    target.depth,
                );
                let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    return Err(format!("the GPU cannot draw to this size: {status:#x}").into());
                }
            }
        }
        // SAFETY: the context is current.
        unsafe {
            if self.rows.is_some() {
                gl.bind_buffer(STORAGE, self.rows);
                gl.buffer_data_size(STORAGE, width * height * 4, glow::STREAM_READ);
                gl.bind_buffer(STORAGE, None);
            }
        }
        check(gl)?;
        // Set last, so that a failure is not taken for a usable target.
        self.target.size = size;
        Ok(())
    }

    /// Have everything that the steps draw with, and split them where that
    /// changes.
    fn plan(&mut self, gl: &glow::Context, frame: &Frame<'_>, stride: u32) -> Result<Vec<Action>> {
        // For what shows nothing of its own.
        self.have(gl, Look::default())?;
        let vertices: &[[u32; VERTEX / 4]] = bytemuck::cast_slice(frame.vertices);
        let materials: &[Material] = bytemuck::cast_slice(frame.materials);
        let mut actions = Vec::with_capacity(frame.steps.len());
        for step in frame.steps {
            let (state, range) = match step {
                Step::Draw(state, range) => (state, range),
                Step::ClearDepth => {
                    actions.push(Action::ClearDepth);
                    continue;
                }
                Step::Cast(cast, range) => {
                    actions.push(Action::Cast(*cast, range.clone()));
                    continue;
                }
                Step::Darken(range) => {
                    actions.push(Action::Darken(range.clone()));
                    continue;
                }
            };
            let mut start = range.start;
            while start < range.end {
                let which = vertices[start as usize][VERTEX / 4 - 1] as usize;
                let next = frame.runs.get(which + 1);
                let end = next.map_or(range.end, |next| next.start.min(range.end));
                assert!(start < end, "the materials are out of order");
                let run = (&frame.runs[which], start..end);
                let next = self.choose(gl, *state, &materials[which], stride, run)?;
                match actions.last_mut() {
                    Some(Action::Draw(last))
                        if last.range.end == start
                            && !state.feeds_itself()
                            && last.is_like(&next) =>
                    {
                        last.range.end = end;
                        last.place.cover(next.place);
                    }
                    _ => actions.push(Action::Draw(next)),
                }
                start = end;
            }
        }
        Ok(actions)
    }

    fn have(&mut self, gl: &glow::Context, look: Look) -> Result<()> {
        if let Entry::Vacant(vacant) = self.programs.entry(look) {
            let constants = look.constants();
            let vertex = self.vertex.expect("made with the painter");
            let in_place = InPlace {
                // Drivers get it wrong if a draw blends with what it reads.
                reads: look.secondary && !look.beside && self.beside.is_some(),
                writes: look.beside,
            };
            vacant.insert(shaders::program(
                gl,
                vertex,
                &TEXTURED_DRAW,
                (&constants, in_place),
                PLACES,
            )?);
        }
        Ok(())
    }

    /// What a material needs, for no vertices yet.
    fn choose(
        &mut self,
        gl: &glow::Context,
        state: State,
        material: &Material,
        stride: u32,
        (run, range): (&Run, Range<u32>),
    ) -> Result<Draw> {
        let look = Look::new(state, material, self.beside.is_some());
        self.have(gl, look)?;
        let mut textures = [None; 2];
        let mut palettes = [0; 2];
        if look.pcw & TEXTURED != 0 {
            for side in 0..1 + usize::from(look.two_volume) {
                let [tsp, tcw] = [material[1 + side * 2], material[2 + side * 2]];
                let mipped = look.words[side][1] & MIPPED != 0
                    && !look.punch
                    && Texture::new(tsp, tcw, 0).mipped();
                let want = Want {
                    numbers: look.numbers[side] != 0,
                    packed: false,
                };
                textures[side] = Some((
                    self.textures.find(&mut Gl(gl), [tsp, tcw], stride, want)?,
                    if look.numbers[side] != 0 {
                        self.sampler(gl, tsp & !SMOOTH, false)?
                    } else {
                        self.sampler(gl, tsp, mipped)?
                    },
                ));
                if look.numbers[side] != 0 {
                    palettes[side] = first_color(tcw);
                }
            }
        }
        let [_, _, _, _, _, clip, bins, flags, ..] = *material;
        Ok(Draw {
            state,
            look,
            textures,
            here: [
                if look.pcw >> 16 & 3 >= 2 { clip } else { 0 },
                if look.shadowed { bins } else { 0 },
                if look.shadowed && look.rejects {
                    flags >> 3 & 3
                } else {
                    0
                },
                palettes[0],
                palettes[1],
            ],
            range,
            place: Rect::around(run.bounds),
        })
    }

    fn sampler(&mut self, gl: &glow::Context, tsp: u32, mipped: bool) -> Result<glow::Sampler> {
        let smooth = tsp & SMOOTH != 0;
        let sampling = Sampling {
            edges: tsp & 0x7_8000,
            smooth,
            mipped: mipped && smooth,
        };
        if let Some(&sampler) = self.samplers.get(&sampling) {
            return Ok(sampler);
        }
        let edge = |clamp: u32, mirror: u32| {
            if tsp >> clamp & 1 != 0 {
                glow::CLAMP_TO_EDGE
            } else if tsp >> mirror & 1 != 0 {
                glow::MIRRORED_REPEAT
            } else {
                glow::REPEAT
            }
        };
        let [near, far] = match (sampling.smooth, sampling.mipped) {
            (false, _) => [glow::NEAREST; 2],
            (true, false) => [glow::LINEAR; 2],
            (true, true) => [glow::LINEAR, glow::LINEAR_MIPMAP_LINEAR],
        };
        // SAFETY: the context is current, and `destroy` deletes the sampler.
        let sampler = unsafe {
            let sampler = gl.create_sampler()?;
            self.samplers.insert(sampling, sampler);
            for (name, value) in [
                (glow::TEXTURE_WRAP_S, edge(16, 18)),
                (glow::TEXTURE_WRAP_T, edge(15, 17)),
                (glow::TEXTURE_MAG_FILTER, near),
                (glow::TEXTURE_MIN_FILTER, far),
            ] {
                gl.sampler_parameter_i32(sampler, name, value as i32);
            }
            if smooth && self.anisotropic {
                gl.sampler_parameter_f32(sampler, glow::TEXTURE_MAX_ANISOTROPY_EXT, 2.);
            }
            sampler
        };
        Ok(sampler)
    }

    fn upload(&self, gl: &glow::Context, frame: &Frame<'_>) -> Result<()> {
        // SAFETY: the context is current. Nothing is empty, which some drivers
        // would not bind.
        unsafe {
            let fill = |target, buffer, bytes: &[u8]| {
                gl.bind_buffer(target, buffer);
                let bytes = if bytes.is_empty() { &[0; 64] } else { bytes };
                gl.buffer_data_u8_slice(target, bytes, glow::STREAM_DRAW);
            };
            if self.moves.from.is_empty() {
                fill(glow::ARRAY_BUFFER, self.vertices, frame.vertices);
            } else {
                self.upload_moved(gl, frame.vertices)?;
            }
            let mut tables = frame.tables[..FOG_BYTES].to_vec();
            tables.extend_from_slice(bytemuck::cast_slice(&self.textures.colors()));
            for (block, bytes) in [(GLOBALS, frame.globals), (TABLES, &tables[..])] {
                fill(UNIFORM, self.uniforms[block as usize], bytes);
                gl.bind_buffer_base(UNIFORM, block, self.uniforms[block as usize]);
            }
            for (block, bytes) in [(VOLUMES, frame.volumes), (BINS, frame.bins)] {
                fill(STORAGE, self.storage[block as usize], bytes);
                gl.bind_buffer_base(STORAGE, block, self.storage[block as usize]);
            }
        }
        Ok(())
    }

    /// Upload the vertices in the order that `moves` has.
    fn upload_moved(&self, gl: &glow::Context, vertices: &[u8]) -> Result<()> {
        const TARGET: u32 = glow::ARRAY_BUFFER;
        let len = i32::try_from(vertices.len())?;
        // SAFETY: the context is current. The buffer is new and as long as what
        // goes there, which each range that is copied stays within, and is not
        // used before it is unmapped.
        unsafe {
            gl.bind_buffer(TARGET, self.vertices);
            gl.buffer_data_size(TARGET, len, glow::STREAM_DRAW);
            let access = glow::MAP_WRITE_BIT | glow::MAP_INVALIDATE_BUFFER_BIT;
            let to = gl.map_buffer_range(TARGET, 0, len, access);
            if to.is_null() {
                check(gl)?;
                return Err("the GPU's memory cannot be written".into());
            }
            let mut left = std::slice::from_raw_parts_mut(to, vertices.len());
            for range in &self.moves.from {
                let from = &vertices[range.start as usize * VERTEX..range.end as usize * VERTEX];
                let (here, after) = left.split_at_mut(from.len());
                here.copy_from_slice(from);
                left = after;
            }
            gl.unmap_buffer(TARGET);
        }
        Ok(())
    }

    /// Do every step.
    fn record(&self, gl: &glow::Context, frame: &Frame<'_>, actions: &[Action]) {
        let [width, height] = frame.size.map(|n| n as i32);
        self.clip.set(true);
        // SAFETY: the context is current, everything bound is its own, and
        // `Frame::check` looked at the ranges.
        unsafe {
            for off in [
                glow::CULL_FACE,
                glow::SCISSOR_TEST,
                glow::STENCIL_TEST,
                glow::DITHER,
                glow::POLYGON_OFFSET_FILL,
                glow::SAMPLE_ALPHA_TO_COVERAGE,
                glow::SAMPLE_COVERAGE,
            ] {
                gl.disable(off);
            }
            gl.enable(glow::DEPTH_TEST);
            gl.color_mask(true, true, true, true);
            gl.clear_color(0., 0., 0., 0.);
            gl.clear_depth_f32(0.);
            gl.depth_range_f32(0., 1.);
            gl.blend_equation(glow::FUNC_ADD);
            gl.viewport(0, 0, width, height);
            gl.bind_vertex_array(self.inputs);
            gl.active_texture(glow::TEXTURE0 + ACCUMULATION);
            gl.bind_texture(glow::TEXTURE_2D, self.target.copy);
            gl.bind_sampler(ACCUMULATION, None);
        }
        // Buffers start out black and infinitely far away.
        let beside = self.beside.filter(|_| frame.uses_secondary());
        if beside.is_some() {
            self.enter_both(gl);
        } else {
            if frame.uses_secondary() {
                self.enter(gl, 1);
                clear(gl, glow::COLOR_BUFFER_BIT);
            }
            self.enter(gl, 0);
        }
        clear(gl, glow::COLOR_BUFFER_BIT | DEPTHS);
        if let Some(beside) = beside {
            beside.aim(0);
        }
        let aim = |into| match beside {
            Some(beside) => beside.aim(into),
            None => self.enter(gl, into),
        };
        let mut into = 0;
        // Whether the copy still shows what is in the secondary buffer.
        let mut copied = false;
        let mut last: Option<&Draw> = None;
        for action in actions {
            let draw = match action {
                Action::Draw(draw) => draw,
                other => {
                    match other {
                        Action::Cast(cast, range) => self.cast(gl, *cast, range),
                        Action::Darken(range) => {
                            aim(0);
                            into = 0;
                            self.darken(gl, range, frame);
                        }
                        _ => clear(gl, DEPTHS),
                    }
                    if let Some(beside) = beside {
                        // Casting left every mask open.
                        beside.aim(0);
                        into = 0;
                    }
                    // Those changed the state that this is about.
                    last = None;
                    continue;
                }
            };
            let state = draw.state;
            if state.reads_secondary()
                && (beside.is_none() || state.feeds_itself())
                && !std::mem::replace(&mut copied, true)
            {
                self.copy_secondary(gl);
                if beside.is_some() {
                    self.enter_both(gl);
                }
                into = usize::MAX;
            }
            let wanted = usize::from(state.writes_secondary());
            if into != wanted {
                into = wanted;
                aim(into);
            }
            self.set(gl, draw, last);
            last = Some(draw);
            let count = (draw.range.end - draw.range.start) as i32;
            // SAFETY: as above.
            unsafe { gl.draw_arrays(glow::TRIANGLES, draw.range.start as i32, count) };
            copied &= !state.writes_secondary();
        }
        // SAFETY: as above.
        unsafe {
            // Nothing needs these any more, so tilers need not keep them.
            let done = [glow::DEPTH_STENCIL_ATTACHMENT, glow::COLOR_ATTACHMENT1];
            if beside.is_some() {
                gl.color_mask(true, true, true, true);
                gl.invalidate_framebuffer(glow::FRAMEBUFFER, &done);
            } else {
                self.enter(gl, 0);
                gl.invalidate_framebuffer(glow::FRAMEBUFFER, &done[..1]);
            }
        }
    }

    /// Draw to one of the colors from now on.
    fn enter(&self, gl: &glow::Context, into: usize) {
        // SAFETY: the context is current and the framebuffer complete.
        unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, self.target.framebuffers[into]) };
    }

    /// Draw to what `Beside` aims at from now on.
    fn enter_both(&self, gl: &glow::Context) {
        // SAFETY: as above.
        unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, self.target.both) };
    }

    /// Draw in this way from now on, given what was drawn before if nothing
    /// else has happened since. `plan` made the program.
    fn set(&self, gl: &glow::Context, draw: &Draw, last: Option<&Draw>) {
        // SAFETY: the context is current, and these are values that it knows.
        unsafe {
            if last.is_none_or(|last| last.look != draw.look || last.here != draw.here) {
                let (program, here) = &self.programs[&draw.look];
                gl.use_program(Some(*program));
                for (place, value) in here.iter().zip(draw.here) {
                    gl.uniform_1_u32(place.as_ref(), value);
                }
            }
            for (side, unit) in TEXTURES.into_iter().enumerate() {
                let Some((texture, sampler)) = draw.textures[side] else {
                    continue;
                };
                if last.is_none_or(|last| last.textures[side] != draw.textures[side]) {
                    gl.active_texture(glow::TEXTURE0 + unit);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    gl.bind_sampler(unit, Some(sampler));
                }
            }
            if last.is_some_and(|last| last.state == draw.state) {
                return;
            }
            // Larger reciprocal depths are nearer, and the scale keeps their
            // order. The guest numbers the comparisons as OpenGL does.
            gl.depth_func(glow::NEVER + u32::from(draw.state.depth & 7));
            gl.depth_mask(draw.state.write);
            if let Some(shadowed) = draw.state.mark {
                gl.enable(glow::STENCIL_TEST);
                gl.stencil_mask(Mark::SHADOWED);
                let mark = if shadowed { Mark::SHADOWED } else { 0 };
                gl.stencil_func(glow::ALWAYS, mark as i32, u32::MAX);
                gl.stencil_op(glow::KEEP, glow::KEEP, glow::REPLACE);
            } else {
                gl.disable(glow::STENCIL_TEST);
            }
            let (from, to) = blend(draw.state.blend);
            if (from, to) == (glow::ONE, glow::ZERO) {
                gl.disable(glow::BLEND);
            } else {
                gl.enable(glow::BLEND);
                gl.blend_func(from, to);
            }
        }
    }

    /// Have part of a volume change the stencil.
    fn cast(&self, gl: &glow::Context, cast: Cast, range: &Range<u32>) {
        let state = Mark::SHADOW | Mark::INSIDE;
        // SAFETY: the context is current, `plan` made the program, and these
        // are values that it knows.
        unsafe {
            gl.use_program(Some(self.programs[&Look::default()].0));
            gl.color_mask(false, false, false, false);
            gl.depth_mask(false);
            gl.disable(glow::BLEND);
            gl.enable(glow::STENCIL_TEST);
            match cast {
                Cast::Toggle | Cast::Set => {
                    gl.depth_func(glow::GREATER);
                    gl.stencil_mask(Mark::INSIDE);
                    gl.stencil_func(glow::ALWAYS, Mark::INSIDE as i32, u32::MAX);
                    let op = if cast == Cast::Set {
                        glow::REPLACE
                    } else {
                        glow::INVERT
                    };
                    gl.stencil_op(glow::KEEP, glow::KEEP, op);
                }
                // Doing these to a pixel again changes nothing, so it does not
                // matter how many of the triangles cover it.
                Cast::Include | Cast::Exclude => {
                    gl.depth_func(glow::ALWAYS);
                    gl.stencil_mask(state);
                    let (test, op) = if cast == Cast::Include {
                        // Either bit leaves the lower one.
                        (glow::LEQUAL, glow::REPLACE)
                    } else {
                        // Only the lower bit alone survives.
                        (glow::EQUAL, glow::KEEP)
                    };
                    gl.stencil_func(test, Mark::SHADOW as i32, state);
                    gl.stencil_op(glow::ZERO, glow::ZERO, op);
                }
            }
            gl.draw_arrays(
                glow::TRIANGLES,
                range.start as i32,
                (range.end - range.start) as i32,
            );
            gl.color_mask(true, true, true, true);
        }
    }

    /// Darken what the stencil says, and have it say nothing any more.
    fn darken(&self, gl: &glow::Context, range: &Range<u32>, frame: &Frame<'_>) {
        let scale = f32::from_bits(word(frame, SHADOW_SCALE));
        // SAFETY: as in `cast`.
        unsafe {
            gl.use_program(Some(self.programs[&Look::default()].0));
            gl.depth_mask(false);
            gl.depth_func(glow::ALWAYS);
            gl.enable(glow::BLEND);
            gl.blend_color(scale, scale, scale, 1.);
            gl.blend_func(glow::ZERO, glow::CONSTANT_COLOR);
            gl.enable(glow::STENCIL_TEST);
            gl.stencil_mask(u32::MAX);
            let shadow = Mark::SHADOWED | Mark::SHADOW;
            gl.stencil_func(glow::EQUAL, shadow as i32, shadow);
            gl.stencil_op(glow::ZERO, glow::ZERO, glow::ZERO);
            gl.draw_arrays(
                glow::TRIANGLES,
                range.start as i32,
                (range.end - range.start) as i32,
            );
        }
    }

    /// Let the next draws read what is in the secondary buffer now.
    fn copy_secondary(&self, gl: &glow::Context) {
        let [width, height] = self.target.size.map(|n| n as i32);
        self.enter(gl, 1);
        // SAFETY: the context is current, and the copy has this size and is
        // bound to this unit.
        unsafe {
            gl.active_texture(glow::TEXTURE0 + ACCUMULATION);
            gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, 0, 0, width, height);
        }
    }

    /// Leave a host's context the way that contexts start out, as far as this
    /// changed it.
    fn leave(&self, gl: &glow::Context, slot: Option<&Slot>) {
        self.clip.set(false);
        // SAFETY: the context is current, and the picture is what is bound.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.leave_rows(gl, slot);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::STENCIL_TEST);
            gl.stencil_mask(u32::MAX);
            gl.stencil_func(glow::ALWAYS, 0, u32::MAX);
            gl.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
            gl.blend_color(0., 0., 0., 0.);
            gl.disable(glow::BLEND);
            gl.enable(glow::DITHER);
            gl.depth_func(glow::LESS);
            gl.depth_mask(true);
            gl.clear_depth_f32(1.);
            gl.blend_func(glow::ONE, glow::ZERO);
            gl.use_program(None);
            gl.bind_vertex_array(None);
            for unit in TEXTURES.into_iter().chain([ACCUMULATION]) {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.bind_sampler(unit, None);
            }
            gl.active_texture(glow::TEXTURE0);
            for block in 0..2 {
                gl.bind_buffer_base(STORAGE, block, None);
                gl.bind_buffer_base(UNIFORM, block, None);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
    }
}

impl Target {
    fn release(&mut self, gl: &glow::Context) {
        // SAFETY: the context is current, and these are its own.
        unsafe {
            for framebuffer in self.framebuffers.into_iter().chain([self.both]).flatten() {
                gl.delete_framebuffer(framebuffer);
            }
            for texture in self.colors.into_iter().chain([self.copy]).flatten() {
                gl.delete_texture(texture);
            }
            if let Some(depth) = self.depth {
                gl.delete_renderbuffer(depth);
            }
        }
        *self = Self::default();
    }
}

/// One of a frame's globals.
fn word(frame: &Frame<'_>, at: usize) -> u32 {
    bytemuck::pod_read_unaligned(&frame.globals[at..at + 4])
}

/// Clear these planes of what is drawn to.
fn clear(gl: &glow::Context, planes: u32) {
    // SAFETY: the context is current.
    unsafe {
        gl.depth_mask(true);
        gl.stencil_mask(u32::MAX);
        gl.clear(planes);
    }
}

/// Source and destination factors share a numbering, except that "other
/// color" means the opposite operand.
fn blend(tsp: u8) -> (u32, u32) {
    let factor = |n: u8, other: [u32; 2]| match n & 7 {
        0 => glow::ZERO,
        1 => glow::ONE,
        2 => other[0],
        3 => other[1],
        4 => glow::SRC_ALPHA,
        5 => glow::ONE_MINUS_SRC_ALPHA,
        6 => glow::DST_ALPHA,
        _ => glow::ONE_MINUS_DST_ALPHA,
    };
    (
        factor(tsp >> 5, [glow::DST_COLOR, glow::ONE_MINUS_DST_COLOR]),
        factor(tsp >> 2, [glow::SRC_COLOR, glow::ONE_MINUS_SRC_COLOR]),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{GLOBALS, TABLES, gles::own::Own};

    /// Triangles over a corner of 32 by 32 pixels, each with a blend, a gray
    /// and the length of its sides.
    fn corners(draws: &[(u8, f32, f32)]) -> (Vec<u8>, Vec<u8>, Vec<Run>, Vec<Step>) {
        let (mut vertices, mut materials) = (Vec::new(), Vec::new());
        let (mut runs, mut steps) = (Vec::new(), Vec::new());
        for (n, &(blend, gray, side)) in draws.iter().enumerate() {
            let start = n as u32 * 3;
            for [x, y] in [[0., 0.], [side, 0.], [0., side]] {
                let gray = u32::from_ne_bytes([(gray * 255.) as u8; 4]) | 0xff00_0000;
                let place = [x, y, 1., 0., 0., 0., 0.].map(f32::to_bits);
                vertices.extend(place.into_iter().chain([gray, 0, gray, 0, n as u32]));
            }
            materials.extend([0u32, u32::from(blend) << 24, 0, 0, 0, 0, 0, 0, 0, 0]);
            runs.push(Run {
                start,
                bounds: [0., 0., side, side],
            });
            let state = State {
                blend,
                depth: 7,
                write: false,
                rejects: false,
                shadowed: false,
                two_volume: false,
                mark: Some(true),
            };
            steps.push(Step::Draw(state, start..start + 3));
        }
        let bytes = |words: &[u32]| bytemuck::cast_slice(words).to_vec();
        (bytes(&vertices), bytes(&materials), runs, steps)
    }

    const SET: u8 = 1 << 5;
    const ADD: u8 = 1 << 5 | 1 << 2;
    const FROM: u8 = 2;
    const TO: u8 = 1;

    /// The picture of these, with the secondary buffer beside it or copied.
    fn picture(draws: &[(u8, f32, f32)], more: &[(usize, Step)], beside: bool) -> Vec<u32> {
        let own = Own::open().unwrap();
        let context = own.context();
        let (vertices, materials, runs, mut steps) = corners(draws);
        for (at, step) in more {
            steps.insert(*at, step.clone());
        }
        let mut globals = [0u32; GLOBALS / 4];
        globals[..2].copy_from_slice(&[32f32.to_bits(); 2]);
        globals[SHADOW_SCALE / 4] = 0.5f32.to_bits();
        let frame = Frame {
            dithers: false,
            size: [32, 32],
            globals: bytemuck::cast_slice(&globals),
            tables: bytemuck::cast_slice(&[0u32; TABLES / 4]),
            vertices: &vertices,
            materials: &materials,
            runs: &runs,
            volumes: &[],
            bins: &[],
            items: &[],
            decoded: true,
            steps: &steps,
        };
        let mut painter = Painter::new(context).unwrap();
        assert!(painter.beside.is_some(), "a driver that can do both");
        painter.beside = painter.beside.filter(|_| beside);
        // Twice, to find out what the first one leaves behind.
        let [first, second] = [0; 2].map(|_| {
            painter.draw(context, &frame).unwrap();
            painter.finish(context).unwrap();
            painter.read(context).unwrap().to_vec()
        });
        painter.destroy(context);
        assert!(first == second);
        first
    }

    #[test]
    fn a_secondary_buffer_beside_the_picture_is_like_one_that_is_copied() {
        let draws = [
            (SET, 0.1, 60.),
            // Still black.
            (ADD | FROM, 1., 60.),
            (SET | TO, 0.2, 40.),
            (ADD | FROM, 1., 60.),
            // Each has to see what the last one left.
            (ADD | FROM | TO, 1., 30.),
            (ADD | FROM | TO, 1., 20.),
            (ADD, 0.05, 10.),
            (ADD | FROM, 1., 50.),
            (ADD | TO, 0.3, 60.),
            (ADD, 0.05, 5.),
        ];
        // That must not open the picture to what is drawn beside it.
        let more = [(6, Step::ClearDepth), (9, Step::Cast(Cast::Toggle, 0..3))];
        let copied = picture(&draws, &more, false);
        let shades: std::collections::BTreeSet<_> = copied.iter().collect();
        assert!(shades.len() >= 5, "{shades:x?}");
        assert!(picture(&draws, &more, true) == copied);
    }

    #[test]
    fn shadows_fall_on_the_picture_whatever_was_drawn_last() {
        let draws = [(SET, 0.4, 60.), (SET | TO, 0.2, 60.)];
        let more = [
            (2, Step::Cast(Cast::Toggle, 0..3)),
            (3, Step::Cast(Cast::Include, 0..3)),
            (4, Step::Darken(0..3)),
        ];
        for beside in [false, true] {
            let shown = picture(&draws, &more, beside)[0];
            assert_eq!(shown & 0xff_ffff, 0x33_3333, "{beside}");
        }
    }

    #[test]
    fn an_error_of_the_host_is_not_ours() {
        let own = Own::open().unwrap();
        let context = own.context();
        let nothing = bytemuck::cast_slice(&[0u32; 0]);
        let frame = Frame {
            dithers: false,
            size: [32, 32],
            globals: bytemuck::cast_slice(&[0u32; GLOBALS / 4]),
            tables: bytemuck::cast_slice(&[0u32; TABLES / 4]),
            vertices: nothing,
            materials: nothing,
            runs: &[],
            volumes: nothing,
            bins: nothing,
            items: &[],
            decoded: true,
            steps: &[],
        };
        // SAFETY: the context is current. There is no such capability.
        let blunder = || unsafe { context.gl().enable(0xdead) };
        blunder();
        let mut painter = Painter::new(context).unwrap();
        for _ in 0..2 {
            blunder();
            painter.draw(context, &frame).unwrap();
            painter.finish(context).unwrap();
            painter.read(context).unwrap();
            blunder();
            // Without anything to wait for.
            painter.finish(context).unwrap();
        }
        painter.destroy(context);
    }
}
