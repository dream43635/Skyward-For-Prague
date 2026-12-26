//! The startup screen shown while recovery comes up: the K20 Pro Skyward
//! startup image, scaled to this phone's 1280x2772 panel. A dark variant
//! goes with the pages' dark mode.

use crate::canvas::Canvas;

const W: u32 = 1280;
const H: u32 = 2772;
const LIGHT_PNG: &[u8] = include_bytes!("../assets/startup.png");
const DARK_PNG: &[u8] = include_bytes!("../assets/startup-dark.png");

/// The startup screen for a panel of this size, in the pages' dark or light
/// mode; `None` when the display is some other size.
pub fn startup(w: u32, h: u32, dark: bool) -> Option<Canvas> {
    if (w, h) != (W, H) {
        return None;
    }
    let png_bytes = if dark { DARK_PNG } else { LIGHT_PNG };
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let src = &buf[..info.buffer_size()];
    let n = (W * H) as usize;
    let mut c = Canvas::new(W, H);
    match info.color_type {
        png::ColorType::Rgb => {
            for i in 0..n {
                c.data[i * 4] = src[i * 3];
                c.data[i * 4 + 1] = src[i * 3 + 1];
                c.data[i * 4 + 2] = src[i * 3 + 2];
                c.data[i * 4 + 3] = 255;
            }
        }
        png::ColorType::Rgba => c.data.copy_from_slice(&src[..n * 4]),
        _ => return None,
    }
    Some(c)
}
