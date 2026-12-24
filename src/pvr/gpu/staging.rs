//! Uploads through memory that is used again. `Queue::write_buffer` allocates
//! some for every call, which delays a submission by more than copying takes.
//! wgpu's own `StagingBelt` panics once the device is lost.
use super::{Result, Usage, create_buffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// More than a typical frame uploads.
const LEAST: usize = 2 << 20;

#[derive(Default)]
pub(super) struct Staging {
    /// Mapped memory, and how much of it holds something to copy.
    blocks: Vec<(wgpu::Buffer, usize)>,
}

impl Staging {
    /// Have `commands` copy `bytes` to a place in a buffer.
    pub fn write(
        &mut self,
        device: &wgpu::Device,
        commands: &mut wgpu::CommandEncoder,
        to: (&wgpu::Buffer, u64),
        bytes: &[u8],
    ) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let fits =
            |(block, used): &(wgpu::Buffer, usize)| (used + bytes.len()) as u64 <= block.size();
        let i = self.blocks.iter().position(fits).unwrap_or_else(|| {
            let block = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("PVR staging"),
                size: bytes.len().next_power_of_two().max(LEAST) as u64,
                usage: Usage::MAP_WRITE | Usage::COPY_SRC,
                mapped_at_creation: true,
            });
            self.blocks.push((block, 0));
            self.blocks.len() - 1
        });
        let (block, used) = &mut self.blocks[i];
        let from = *used as u64;
        let size = bytes.len() as u64;
        block
            .get_mapped_range_mut(from..from + size)?
            .copy_from_slice(bytes);
        commands.copy_buffer_to_buffer(block, from, to.0, to.1, size);
        *used = (*used + bytes.len()).next_multiple_of(wgpu::MAP_ALIGNMENT as usize);
        Ok(())
    }

    /// Fill a buffer, or a larger one in its place. Returns whether it moved.
    pub fn fill(
        &mut self,
        device: &wgpu::Device,
        commands: &mut wgpu::CommandEncoder,
        buffer: &mut wgpu::Buffer,
        bytes: &[u8],
    ) -> Result<bool> {
        let moved = bytes.len() as u64 > buffer.size();
        if moved {
            *buffer = create_buffer(device, bytes.len().next_power_of_two(), buffer.usage());
        }
        self.write(device, commands, (buffer, 0), bytes)?;
        Ok(moved)
    }

    /// Submit the commands that `write` added to.
    pub fn submit(
        &mut self,
        queue: &wgpu::Queue,
        commands: wgpu::CommandBuffer,
        failed: &Arc<AtomicBool>,
    ) {
        for (block, _) in self.blocks.iter().filter(|(_, used)| *used > 0) {
            block.unmap();
        }
        queue.submit([commands]);
        // Mapped again by the time that anyone has waited for the commands.
        for (block, used) in self.blocks.iter_mut().filter(|(_, used)| *used > 0) {
            *used = 0;
            let failed = Arc::clone(failed);
            block.map_async(wgpu::MapMode::Write, .., move |result| {
                if result.is_err() {
                    failed.store(true, Ordering::Release);
                }
            });
        }
    }
}
