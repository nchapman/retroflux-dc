use wgpu::{self as gpu, util::DeviceExt};

const COLOR: gpu::TextureFormat = gpu::TextureFormat::Rgba8Unorm;
const DEPTH: gpu::TextureFormat = gpu::TextureFormat::Depth32Float;
const TEXELS: [u8; 16] = [
    249, 17, 83, 255, 41, 191, 13, 255, 7, 57, 211, 255, 223, 133, 29, 255,
];

fn descriptor(
    width: u32,
    height: u32,
    format: gpu::TextureFormat,
    usage: gpu::TextureUsages,
) -> gpu::TextureDescriptor<'static> {
    gpu::TextureDescriptor {
        label: None,
        size: gpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: gpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layers {
    Opaque,
    Composite,
}

pub struct Scene {
    pipeline: gpu::RenderPipeline,
    bindings: gpu::BindGroup,
    blit: gpu::util::TextureBlitter,
}

impl Scene {
    pub fn new(device: &gpu::Device, queue: &gpu::Queue) -> Self {
        let shader = device.create_shader_module(gpu::include_wgsl!("scene.wgsl"));
        let pipeline = device.create_render_pipeline(&gpu::RenderPipelineDescriptor {
            label: Some("layered triangle"),
            layout: None,
            vertex: gpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
            depth_stencil: Some(gpu::DepthStencilState {
                format: DEPTH,
                depth_write_enabled: Some(true),
                depth_compare: Some(gpu::CompareFunction::Less),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            fragment: Some(gpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(gpu::ColorTargetState {
                    format: COLOR,
                    blend: Some(gpu::BlendState::ALPHA_BLENDING),
                    write_mask: gpu::ColorWrites::ALL,
                })],
            }),
        });
        let colors = device.create_texture_with_data(
            queue,
            &descriptor(2, 2, COLOR, gpu::TextureUsages::TEXTURE_BINDING),
            Default::default(),
            &TEXELS,
        );
        let bindings = device.create_bind_group(&gpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[gpu::BindGroupEntry {
                binding: 0,
                resource: gpu::BindingResource::TextureView(
                    &colors.create_view(&Default::default()),
                ),
            }],
        });
        Self {
            pipeline,
            bindings,
            blit: gpu::util::TextureBlitter::new(device, COLOR),
        }
    }

    pub fn render(
        &self,
        device: &gpu::Device,
        targets: &Targets,
        layers: Layers,
    ) -> gpu::CommandBuffer {
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&gpu::RenderPassDescriptor {
                color_attachments: &[Some(gpu::RenderPassColorAttachment {
                    view: &targets.color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: gpu::Operations {
                        load: gpu::LoadOp::Clear(gpu::Color::TRANSPARENT),
                        store: gpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(gpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth,
                    depth_ops: Some(gpu::Operations {
                        load: gpu::LoadOp::Clear(1.0),
                        store: gpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.draw(0..3, 0..2);
            if layers == Layers::Composite {
                pass.draw(0..3, 2..3);
            }
        }
        self.blit.copy(
            device,
            &mut encoder,
            &targets.color,
            &targets.output.create_view(&Default::default()),
        );
        encoder.finish()
    }
}

pub struct Targets {
    color: gpu::TextureView,
    depth: gpu::TextureView,
    pub output: gpu::Texture,
}

impl Targets {
    pub fn new(device: &gpu::Device, width: u32, height: u32) -> Self {
        let target = |format, usage| {
            device.create_texture(&descriptor(
                width,
                height,
                format,
                gpu::TextureUsages::RENDER_ATTACHMENT | usage,
            ))
        };
        Self {
            color: target(COLOR, gpu::TextureUsages::TEXTURE_BINDING)
                .create_view(&Default::default()),
            depth: target(DEPTH, gpu::TextureUsages::empty()).create_view(&Default::default()),
            output: target(COLOR, gpu::TextureUsages::COPY_SRC),
        }
    }
}
