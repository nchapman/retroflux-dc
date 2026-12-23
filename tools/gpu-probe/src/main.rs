mod scene;

use gpu_probe::{Frame, Readback};
use scene::{Layers, Scene, Targets};
use std::{
    error::Error,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn expected(x: usize, y: usize, w: usize, h: usize, layers: Layers) -> u32 {
    // Pixel centers; both aspect ratios avoid centers on the diagonal.
    if (2 * x + 1) * h + (2 * y + 1) * w < 2 * w * h {
        let column = (x / (w / 4)) % 2;
        let row = y / (h / 2);
        return [[0xfff91153, 0xff29bf0d], [0xff0739d3, 0xffdf851d]][row][column];
    }
    if layers == Layers::Opaque {
        return u32::from_be_bytes([
            255,
            (3 * (x % 85)) as u8,
            (3 * (y % 85)) as u8,
            (3 * ((x + 3 * y) % 85)) as u8,
        ]);
    }
    // Source alpha 85/255, with all channels divisible by three before blending.
    let r = 80 + 2 * (x % 85);
    let g = 10 + 2 * (y % 85);
    let b = 20 + 2 * ((x + 3 * y) % 85);
    0xff000000 | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

fn verify(frame: &Frame, layers: Layers) -> Result<()> {
    let (w, h) = frame.size();
    for (i, &got) in frame.pixels().iter().enumerate() {
        let (x, y) = (i % w, i / w);
        let want = expected(x, y, w, h, layers);
        if got != want {
            return Err(format!("{w}x{h} ({x},{y}): expected {want:08x}, got {got:08x}").into());
        }
    }
    Ok(())
}

fn exercise<const W: usize, const H: usize>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    scene: &Scene,
) -> Result<Frame> {
    let targets = Targets::new(device, W as u32, H as u32);
    let mut readback = Readback::new(device, queue, &targets.output)?;
    // Prove the same staging buffer sees a changed frame, not just an old copy.
    queue.submit([scene.render(device, &targets, Layers::Opaque)]);
    verify(readback.capture()?, Layers::Opaque)?;
    queue.submit([scene.render(device, &targets, Layers::Composite)]);
    let baseline = readback.capture()?.clone();
    verify(&baseline, Layers::Composite)?;
    let rows = baseline.rows::<W, H>().ok_or("wrong SDK dimensions")?;
    assert_eq!(rows.as_flattened().as_ptr(), baseline.pixels().as_ptr());
    if readback.capture()? != &baseline {
        return Err("repeat without rendering changed output".into());
    }

    let mut render = Duration::ZERO;
    let mut transfer = Duration::ZERO;
    const RUNS: u32 = 10;
    for _ in 0..RUNS {
        let start = Instant::now();
        queue.submit([scene.render(device, &targets, Layers::Composite)]);
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })?;
        let rendered = start.elapsed();
        let start = Instant::now();
        let frame = readback.capture()?;
        transfer += start.elapsed();
        render += rendered;
        verify(frame, Layers::Composite)?;
    }
    println!(
        "{W}x{H} staging={} packed={} exact; {RUNS} mean render={:?} transfer={:?}",
        readback.staging_pitch(),
        W * 4,
        render / RUNS,
        transfer / RUNS
    );
    Ok(baseline)
}

fn context() -> Result<Frame> {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let info = adapter.get_info();
    println!(
        "{} {:?} {:?} vendor={:#x} device={:#x} driver={:?} info={:?}",
        info.name,
        info.device_type,
        info.backend,
        info.vendor,
        info.device,
        info.driver,
        info.driver_info
    );
    if !matches!(
        info.device_type,
        wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
    ) {
        return Err("physical GPU required".into());
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let scene = Scene::new(&device, &queue);
    let before = exercise::<316, 238>(&device, &queue, &scene)?;
    exercise::<640, 480>(&device, &queue, &scene)?;
    if before != exercise::<316, 238>(&device, &queue, &scene)? {
        return Err("resize changed output".into());
    }
    Ok(before)
}

fn main() -> Result<()> {
    if context()? != context()? {
        return Err("recreated context changed output".into());
    }
    println!("repeat, resize and context recreation matched");
    Ok(())
}

#[test]
#[ignore = "requires a physical GPU"]
fn hardware_lifecycle() -> Result<()> {
    main()
}
