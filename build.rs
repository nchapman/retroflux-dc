//! Embed the reference's replacement for the BIOS font, which many games write
//! their messages with. It is a binary, so it stays out of this repository: it
//! comes from the pinned Flycast checkout, and glyphs are blank without one.
use std::{env, error::Error, fs, io::Read, path::Path};

const FONT: &str = ".retroflux/upstream/fonts/biosfont.bin.zip";
const SIZE: usize = 519_984;
const DIGEST: &str = "1b997ca50dc2771fcbc43dee3c7a73e68ebe0d9f118ad2f7c5e7080e81f08f54";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(bios_font)");
    // Watching for a missing file would build everything again every time.
    if !Path::new(FONT).exists() {
        println!("cargo:warning=no {FONT}: BIOS text will be blank, see docs/reios.md");
        return Ok(());
    }
    println!("cargo:rerun-if-changed={FONT}");
    let font = unzip(&fs::read(FONT)?)?;
    let digest = blake3::hash(&font);
    if digest.to_hex().as_str() != DIGEST {
        return Err(format!("{FONT}: not the pinned font: {digest}").into());
    }
    fs::write(Path::new(&env::var("OUT_DIR")?).join("biosfont.bin"), font)?;
    println!("cargo:rustc-cfg=bios_font");
    Ok(())
}

/// The first file of an archive, which is the only one in this one.
fn unzip(archive: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let header = archive.first_chunk::<30>().ok_or("short archive")?;
    if header[..4] != *b"PK\x03\x04" || header[8..10] != [8, 0] {
        return Err("expected a deflated file in the archive".into());
    }
    let length = |at| usize::from(u16::from_le_bytes([header[at], header[at + 1]]));
    let data = archive.get(30 + length(26) + length(28)..);
    let mut font = Vec::with_capacity(SIZE);
    flate2::read::DeflateDecoder::new(data.ok_or("short archive")?)
        .take(SIZE as u64 + 1)
        .read_to_end(&mut font)?;
    Ok(font)
}
