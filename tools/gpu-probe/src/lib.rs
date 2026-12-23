//! Synchronous offscreen transfer. Keep `Readback` on the host, outside snapshots.

use std::{error::Error, sync::mpsc, time::Duration};

/// One top-down, tightly packed 0xffRRGGBB image, independent of the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
}

impl Frame {
    /// Visible dimensions in pixels (width, height).
    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Row-major words, with no staging padding.
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// Borrow the same allocation for a fixed-size SDK `Pixels::Xrgb8888` mode.
    pub fn rows<const W: usize, const H: usize>(&self) -> Option<&[[u32; W]; H]> {
        if self.size() != (W, H) {
            return None;
        }
        self.pixels.as_chunks::<W>().0.try_into().ok()
    }

    fn unpack(&mut self, bytes: &[u8], stride: usize) -> Result<(), Box<dyn Error>> {
        for (y, (src, dst)) in bytes
            .chunks_exact(stride)
            .zip(self.pixels.chunks_exact_mut(self.width))
            .enumerate()
        {
            for (x, (&[r, g, b, a], pixel)) in src.as_chunks::<4>().0.iter().zip(dst).enumerate() {
                if a != 255 {
                    return Err(format!("nonopaque pixel ({x},{y}): alpha {a}").into());
                }
                *pixel = u32::from_be_bytes([a, r, g, b]);
            }
        }
        Ok(())
    }
}

/// Reuse for successive frames on one device at one size.
pub struct Readback<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    texture: &'a wgpu::Texture,
    staging: wgpu::Buffer,
    stride: u32,
    frame: Frame,
}

impl<'a> Readback<'a> {
    /// Allocate for a single-sample 2D `Rgba8Unorm` output with `COPY_SRC`.
    pub fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        texture: &'a wgpu::Texture,
    ) -> Result<Self, Box<dyn Error>> {
        if texture.format() != wgpu::TextureFormat::Rgba8Unorm
            || texture.sample_count() != 1
            || texture.dimension() != wgpu::TextureDimension::D2
            || texture.size().depth_or_array_layers != 1
            || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
        {
            return Err("expected a copyable single-sample RGBA8Unorm 2D texture".into());
        }
        let stride = (texture.width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let width = texture.width() as usize;
        let height = texture.height() as usize;
        let size = u64::from(stride) * u64::from(texture.height());
        if size > device.limits().max_buffer_size {
            return Err("readback exceeds device buffer limit".into());
        }
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            device,
            queue,
            texture,
            staging,
            stride,
            frame: Frame {
                width,
                height,
                pixels: vec![0; width * height],
            },
        })
    }

    /// GPU copy pitch in bytes, including padding.
    pub fn staging_pitch(&self) -> u32 {
        self.stride
    }

    /// Copy and wait on the rendering queue. Borrow until the next capture, or clone to retain.
    pub fn capture(&mut self) -> Result<&Frame, Box<dyn Error>> {
        let texture = self.texture;
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.stride),
                    rows_per_image: None,
                },
            },
            texture.size(),
        );
        self.queue.submit([encoder.finish()]);
        let (tx, rx) = mpsc::channel();
        self.staging
            .map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
        self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })?;
        rx.try_recv()??;
        let result = self
            .frame
            .unpack(&self.staging.get_mapped_range(..)?, self.stride as usize);
        self.staging.unmap();
        result?;
        Ok(&self.frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_is_not_color_and_rows_are_not_flipped() {
        let mut frame = Frame {
            width: 1,
            height: 2,
            pixels: vec![0; 2],
        };
        let mut bytes = [0; 512];
        bytes[..4].copy_from_slice(&[1, 2, 3, 255]);
        bytes[256..260].copy_from_slice(&[4, 5, 6, 255]);
        frame.unpack(&bytes, 256).unwrap();
        assert_eq!(frame.rows::<1, 2>(), Some(&[[0xff010203], [0xff040506]]));
        assert!(frame.rows::<2, 1>().is_none());
        bytes[259] = 0;
        assert!(frame.unpack(&bytes, 256).is_err());
    }
}
