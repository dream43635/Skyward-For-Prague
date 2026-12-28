//! A startup animation chosen by the user.
//!
//! The chosen file is prepared here, on the phone, into a small stream of
//! screen-sized JPEG frames under `/metadata/skyward`.  Playing it at the
//! next start then needs only a JPEG decode per frame; the original file is
//! never changed, and can be a GIF, an animated WebP, or a still picture.

use anyhow::{bail, Context, Result};
use image::{AnimationDecoder, DynamicImage, ImageFormat, RgbaImage};
use skyward_ui::Surface;
use skyward_ui::canvas::Canvas;
use skyward_ui::surface::kms::KmsSurface;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEPT: &str = "/metadata/skyward/splash.bin";
const MAGIC: &[u8; 8] = b"SKSPLASH";
const VERSION: u32 = 1;
const MAX_SOURCE: u64 = 96 * 1024 * 1024;
const MAX_FRAMES: usize = 180;
const MAX_STORED: usize = 18 * 1024 * 1024;
const QUALITY: u8 = 84;
const MIN_PLAY_MS: u64 = 1800;
const MAX_PLAY_MS: u64 = 6000;

fn kept() -> &'static Path {
    Path::new(KEPT)
}

fn temp() -> PathBuf {
    let mut path = kept().to_path_buf();
    path.set_extension("bin.new");
    path
}

/// Keep `/metadata` writable only while its startup animation is replaced.
fn with_writable<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    skyward_vab::metadata_writable(true).context("make /metadata writable")?;
    let outcome = work();
    let back = skyward_vab::metadata_writable(false).context("make /metadata read-only again");
    let value = outcome?;
    back?;
    Ok(value)
}

fn frame_delay(delay: image::Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    let millis = if denom == 0 { 0 } else { (numer as u64 + denom as u64 / 2) / denom as u64 };
    // A zero delay is shown by browsers as a short pause; clamp very fast
    // and very slow frames to something a boot animation can honour.
    if millis == 0 { 100 } else { millis.clamp(20, 10_000) as u32 }
}

fn encode_frame(source: RgbaImage, width: u32, height: u32) -> Result<Vec<u8>> {
    let fitted = DynamicImage::ImageRgba8(source).resize_to_fill(width, height, image::imageops::FilterType::Triangle);
    let rgba = fitted.to_rgba8();
    if rgba.dimensions() != (width, height) {
        bail!("a frame is {:?}, expected {:?}", rgba.dimensions(), (width, height));
    }
    // The panel takes RGB frames.  Transparent parts of a GIF become black
    // rather than whatever colour happened to be under alpha zero.
    let rgb = image::RgbImage::from_fn(width, height, |x, y| {
        let p = rgba.get_pixel(x, y).0;
        let a = p[3] as u32;
        image::Rgb([((p[0] as u32 * a + 127) / 255) as u8, ((p[1] as u32 * a + 127) / 255) as u8, ((p[2] as u32 * a + 127) / 255) as u8])
    });
    let mut encoded = Vec::new();
    {
        let mut sink = Cursor::new(&mut encoded);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut sink, QUALITY);
        encoder.encode_image(&rgb).context("encode startup frame")?;
    }
    if encoded.is_empty() {
        bail!("the startup frame encoder produced no picture");
    }
    Ok(encoded)
}

struct Pack {
    width: u32,
    height: u32,
    frames: Vec<(u32, Vec<u8>)>,
    payload: usize,
}

impl Pack {
    fn new(width: u32, height: u32) -> Self {
        Self { width, height, frames: Vec::new(), payload: 0 }
    }

    fn add(&mut self, source: RgbaImage, delay: u32) -> Result<()> {
        if self.frames.len() >= MAX_FRAMES {
            bail!("animation has more than {MAX_FRAMES} frames");
        }
        let jpeg = encode_frame(source, self.width, self.height)?;
        self.payload += jpeg.len() + 8;
        if self.payload > MAX_STORED {
            bail!("animation is larger than {} MiB after fitting the screen; choose a shorter or simpler one", MAX_STORED / (1024 * 1024));
        }
        self.frames.push((delay, jpeg));
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        // A still picture in a one-frame GIF is a splash, not a blink.
        if self.frames.len() == 1 && self.frames[0].0 < MIN_PLAY_MS as u32 {
            self.frames[0].0 = MIN_PLAY_MS as u32;
        }
        let mut out = Vec::with_capacity(24 + self.payload);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&(self.frames.len() as u32).to_le_bytes());
        for (delay, jpeg) in &self.frames {
            out.extend_from_slice(&delay.to_le_bytes());
            out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
            out.extend_from_slice(jpeg);
        }
        out
    }
}

/// Decode the chosen picture or animation and prepare the stored stream.
fn prepare(bytes: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let format = image::guess_format(bytes).context("not a supported picture or animation")?;
    let mut pack = Pack::new(width, height);
    match format {
        ImageFormat::Gif => {
            let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).context("open GIF animation")?;
            for frame in decoder.into_frames() {
                let frame = frame.context("decode a GIF frame")?;
                let delay = frame_delay(frame.delay());
                pack.add(frame.into_buffer(), delay)?;
            }
        }
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).context("open WebP picture")?;
            if decoder.has_animation() {
                for frame in decoder.into_frames() {
                    let frame = frame.context("decode a WebP frame")?;
                    let delay = frame_delay(frame.delay());
                    pack.add(frame.into_buffer(), delay)?;
                }
            } else {
                let picture = image::load_from_memory_with_format(bytes, ImageFormat::WebP).context("decode WebP picture")?;
                pack.add(picture.to_rgba8(), MIN_PLAY_MS as u32)?;
            }
        }
        other => {
            let picture = image::load_from_memory_with_format(bytes, other).context("decode picture")?;
            pack.add(picture.to_rgba8(), MIN_PLAY_MS as u32)?;
        }
    }
    if pack.frames.is_empty() {
        bail!("animation contains no frames");
    }
    Ok(pack.finish())
}

/// Validate and store a picture or animation as the custom startup splash.
/// Returns the display name of the chosen file.
pub fn install(source: &Path, width: u32, height: u32) -> Result<String> {
    let meta = fs::metadata(source).with_context(|| format!("read {}", source.display()))?;
    if !meta.is_file() {
        bail!("not a regular file");
    }
    if meta.len() == 0 {
        bail!("empty file");
    }
    if meta.len() > MAX_SOURCE {
        bail!("animation file is larger than 96 MiB");
    }
    let bytes = fs::read(source).with_context(|| format!("read {}", source.display()))?;
    let packed = prepare(&bytes, width, height).with_context(|| format!("prepare {}", source.display()))?;
    with_writable(|| {
        fs::create_dir_all(kept().parent().unwrap_or(Path::new("/metadata")))
            .with_context(|| format!("make {}", kept().parent().unwrap_or(Path::new("/metadata")).display()))?;
        let next = temp();
        fs::write(&next, &packed).with_context(|| format!("write {}", next.display()))?;
        if let Err(e) = fs::rename(&next, kept()) {
            let _ = fs::remove_file(&next);
            return Err(e).with_context(|| format!("replace {}", kept().display()));
        }
        Ok(())
    })?;
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "splash".to_string());
    let _ = skyward_sys::kmsg(&format!("startup animation {name} stored as {} bytes for {width}x{height}", packed.len()));
    Ok(name)
}

/// Remove the stored startup animation; having none already is success.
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

fn take<'a>(bytes: &'a [u8], at: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = at.checked_add(len).context("startup animation size overflow")?;
    let part = bytes.get(*at..end).context("startup animation is truncated")?;
    *at = end;
    Ok(part)
}

fn number(bytes: &[u8], at: &mut usize) -> Result<u32> {
    let part: [u8; 4] = take(bytes, at, 4)?.try_into().expect("take returned four bytes");
    Ok(u32::from_le_bytes(part))
}

fn frame_canvas(jpeg: &[u8], width: u32, height: u32) -> Result<Canvas> {
    let picture = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).context("decode stored startup frame")?;
    let rgba = picture.to_rgba8();
    if rgba.dimensions() != (width, height) {
        bail!("stored startup frame is {:?}, expected {:?}", rgba.dimensions(), (width, height));
    }
    let mut canvas = Canvas::new(width, height);
    canvas.data.copy_from_slice(rgba.as_raw());
    Ok(canvas)
}

/// Play the stored startup animation on `surface`.  `Ok(false)` means none
/// was stored, so the caller shows the built-in splash.  A malformed file is
/// an error, and the caller likewise falls back to the built-in splash.
pub fn play(surface: &mut KmsSurface, width: u32, height: u32) -> Result<bool> {
    let bytes = match fs::read(kept()) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("read stored startup animation {}", kept().display())),
    };
    let mut at = 0usize;
    if take(&bytes, &mut at, 8)? != MAGIC {
        bail!("stored startup animation has no Skyward header");
    }
    let version = number(&bytes, &mut at)?;
    if version != VERSION {
        bail!("stored startup animation has unsupported version {version}");
    }
    let stored_width = number(&bytes, &mut at)?;
    let stored_height = number(&bytes, &mut at)?;
    if (stored_width, stored_height) != (width, height) {
        bail!("stored startup animation is {stored_width}x{stored_height}, display is {width}x{height}");
    }
    let count = number(&bytes, &mut at)? as usize;
    if count == 0 || count > MAX_FRAMES {
        bail!("stored startup animation frames: {count}");
    }
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let delay = number(&bytes, &mut at)?;
        let len = number(&bytes, &mut at)? as usize;
        if delay == 0 || delay > 10_000 {
            bail!("stored startup animation delay is {delay} ms");
        }
        let jpeg = take(&bytes, &mut at, len)?;
        frames.push((delay, jpeg));
    }
    if at != bytes.len() {
        bail!("stored startup animation has trailing bytes");
    }
    // Play one whole cycle, but keep a very short cycle on screen for at
    // least as long as the built-in splash, and never hold up recovery for
    // more than six seconds.
    let mut elapsed = 0u64;
    loop {
        let before = elapsed;
        for (delay, jpeg) in &frames {
            if elapsed >= MAX_PLAY_MS {
                break;
            }
            let canvas = frame_canvas(jpeg, width, height).context("show stored startup animation")?;
            surface.present(&canvas).context("present startup animation frame")?;
            let wait = (*delay as u64).min(MAX_PLAY_MS - elapsed);
            if wait > 0 {
                std::thread::sleep(Duration::from_millis(wait));
            }
            elapsed = elapsed.saturating_add(*delay as u64);
        }
        if elapsed >= MIN_PLAY_MS || elapsed >= MAX_PLAY_MS || elapsed == before {
            break;
        }
    }
    Ok(true)
}
