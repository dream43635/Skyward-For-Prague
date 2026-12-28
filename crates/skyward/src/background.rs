//! Pick a still picture as the recovery pages' backdrop.
//!
//! The original stays where the user keeps it. A screen-sized copy is kept
//! on /metadata as a JPEG, which is small beside the original and small
//! enough for that partition's free space.

use anyhow::{bail, Context, Result};
use skyward_ui::background::Background;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

const KEPT: &str = "/metadata/skyward/background.jpg";
const MAX_SOURCE: u64 = 128 * 1024 * 1024;
const QUALITY: u8 = 90;

fn kept() -> &'static Path {
    Path::new(KEPT)
}

fn temp() -> PathBuf {
    let mut path = kept().to_path_buf();
    path.set_extension("jpg.new");
    path
}

/// Keep `/metadata` writable only while its backdrop is replaced, as the
/// settings keeper does: the partition otherwise stays read-only.
fn with_writable<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    skyward_vab::metadata_writable(true).context("make /metadata writable")?;
    let outcome = work();
    let back = skyward_vab::metadata_writable(false).context("make /metadata read-only again");
    let value = outcome?;
    back?;
    Ok(value)
}

fn screen(bytes: &[u8], width: u32, height: u32) -> Result<Background> {
    let image = image::load_from_memory(bytes).context("decode picture")?;
    // Crop to fill rather than stretch: portraits keep their proportions,
    // and landscape pictures lose only the sides that do not fit.
    let fitted = image.resize_to_fill(width, height, image::imageops::FilterType::CatmullRom);
    let rgba = fitted.to_rgba8();
    if rgba.dimensions() != (width, height) {
        bail!("decoded picture is {:?}, expected {:?}", rgba.dimensions(), (width, height));
    }
    Ok(Background::new(width, height, rgba.into_raw()))
}

/// Decode a picture from storage, crop it to the panel, and atomically
/// replace the backdrop file. Returns its display name and decoded pixels
/// for immediate use without reading the file back.
pub fn install(source: &Path, width: u32, height: u32) -> Result<(String, Background)> {
    let meta = fs::metadata(source).with_context(|| format!("read {}", source.display()))?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if meta.len() == 0 {
        bail!("empty file");
    }
    if meta.len() > MAX_SOURCE {
        bail!("picture is larger than 128 MiB");
    }
    let bytes = fs::read(source).with_context(|| format!("read {}", source.display()))?;
    let picture = screen(&bytes, width, height)?;
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for pixel in picture.rgba.chunks_exact(4) {
        pixels.extend_from_slice(&pixel[..3]);
    }
    let rgb = image::RgbImage::from_raw(width, height, pixels).context("decoded picture has the wrong size")?;
    let mut encoded = Vec::new();
    {
        let mut sink = Cursor::new(&mut encoded);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut sink, QUALITY);
        encoder.encode_image(&rgb).context("encode backdrop as JPEG")?;
    }
    if encoded.is_empty() {
        bail!("JPEG encoder produced no picture");
    }
    with_writable(|| {
        fs::create_dir_all(kept().parent().unwrap_or(Path::new("/metadata")))
            .with_context(|| format!("make {}", kept().parent().unwrap_or(Path::new("/metadata")).display()))?;
        let next = temp();
        fs::write(&next, &encoded).with_context(|| format!("write {}", next.display()))?;
        if let Err(e) = fs::rename(&next, kept()) {
            let _ = fs::remove_file(&next);
            return Err(e).with_context(|| format!("replace {}", kept().display()));
        }
        Ok(())
    })?;
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "background".to_string());
    let _ = skyward_sys::kmsg(&format!("backdrop {name} stored as {} bytes for {width}x{height}", encoded.len()));
    Ok((name, picture))
}

/// Read the backdrop stored by an earlier selection, if it exists.
pub fn load(width: u32, height: u32) -> Result<Option<Background>> {
    let path = kept();
    match fs::read(path) {
        Ok(bytes) => screen(&bytes, width, height).map(Some).with_context(|| format!("read stored backdrop {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read stored backdrop {}", path.display())),
    }
}

/// Remove the stored backdrop; having none already is success.
pub fn clear() -> Result<()> {
    with_writable(|| {
        let result = match fs::remove_file(kept()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("remove {}", kept().display())),
        };
        if result.is_ok() {
            if let Some(parent) = kept().parent() {
                let _ = fs::File::open(parent).and_then(|folder| folder.sync_all());
            }
        }
        result
    })
}
