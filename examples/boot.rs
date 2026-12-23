//! Local retail boot probe. Never print content, paths or guest memory.
use native_retroflux_dc::Dreamcast;

fn main() -> Result<(), String> {
    let path = std::env::args_os().nth(1).ok_or("expected a local CHD")?;
    let mut dc = Dreamcast::from_chd(&path).map_err(|e| format!("mount: {e}"))?;
    assert_eq!(dc.pc(), 0xa0000000);
    dc.run_cycles(1)?;
    println!("bootstrap pc={:08x} ticks={}", dc.pc(), dc.ticks());
    assert_eq!(dc.pc(), 0xac008300);
    // The reference bootstrap still displays its splash after one second.
    // Allow three guest seconds, checking the exact entry PC at every step.
    while dc.ticks() < 3 * 200_000_000 {
        if dc.pc() & 0x1fff_ffff == 0x0c01_0000 {
            println!("program entry pc={:08x} ticks={}", dc.pc(), dc.ticks());
            let checkpoint = dc.save_state().map_err(|e| e.to_string())?;
            let mut copy = Dreamcast::from_chd(&path).map_err(|e| e.to_string())?;
            copy.restore_state(&checkpoint).map_err(|e| e.to_string())?;
            dc.run_cycles(100_000)?;
            copy.run_cycles(100_000)?;
            if copy.save_state().map_err(|e| e.to_string())?
                != dc.save_state().map_err(|e| e.to_string())?
            {
                return Err("diverged after restore".into());
            }
            println!(
                "restored {} bytes into a fresh machine; continuation identical",
                checkpoint.len()
            );
            println!("execution pc={:08x} ticks={}", dc.pc(), dc.ticks());
            if let Some(frames) = std::env::args().nth(2) {
                #[cfg(feature = "hardware")]
                dc.enable_hardware()?;
                let mut nonzero = 0;
                for frame in 0..frames.parse::<u32>().map_err(|e| e.to_string())? {
                    dc.run_cycles(3_333_333)?;
                    #[cfg(feature = "hardware")]
                    {
                        copy.run_cycles(3_333_333)?;
                        copy.drain_audio().for_each(drop);
                        if dc.vram() != copy.vram() || dc.scanout() != copy.scanout() {
                            return Err(format!("compute/software mismatch at interval {frame}"));
                        }
                    }
                    nonzero += dc.drain_audio().filter(|s| *s != [0, 0]).count();
                    if frame % 60 == 0 {
                        #[cfg(feature = "hardware")]
                        println!("compute draws={}", dc.hardware_draws());
                        let (w, h, pixels) = dc.scanout();
                        let varied = pixels
                            .first()
                            .is_some_and(|first| pixels.iter().any(|p| p != first));
                        println!(
                            "interval={frame} pc={:08x} scanout={w}x{h} varied={varied} nonzero_pcm={nonzero}",
                            dc.pc()
                        );
                    }
                }
            }
            return Ok(());
        }
        dc.run_cycles(1)?;
    }
    Err(format!("entry not reached: pc={:08x}", dc.pc()))
}
