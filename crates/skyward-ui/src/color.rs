#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Read an opaque colour written as `#RRGGBB`.
    pub fn from_hex(text: &str) -> Option<Self> {
        let hex = text.strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
        Some(Self::rgb(channel(0)?, channel(2)?, channel(4)?))
    }

    /// The opaque colour as `#RRGGBB`.
    pub fn hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// The ink that stays legible when written on this colour. The two
    /// stock blues keep white text; pale warm colours take dark text.
    pub fn readable_ink(self) -> Self {
        let linear = |v: u8| {
            let s = v as f32 / 255.0;
            if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        };
        let luminance = 0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b);
        if luminance > 0.30 { Self::rgb(0, 0, 0) } else { Self::rgb(255, 255, 255) }
    }

    /// A colour from hue in turns (0 is red, 1/3 green, 2/3 blue), saturation
    /// and value, both from 0 to 1.
    pub fn from_hsv(hue: f32, saturation: f32, value: f32) -> Self {
        let h = hue.rem_euclid(1.0) * 6.0;
        let (s, v) = (saturation.clamp(0.0, 1.0), value.clamp(0.0, 1.0));
        let c = v * s;
        let x = c * (1.0 - (h % 2.0 - 1.0).abs());
        let (r, g, b) = match (h.floor() as i32).rem_euclid(6) {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = v - c;
        let channel = |part: f32| ((part + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        Self::rgb(channel(r), channel(g), channel(b))
    }

    /// This colour as hue in turns (0 is red), saturation and value.
    pub fn hsv(self) -> (f32, f32, f32) {
        let (r, g, b) = (self.r as f32 / 255.0, self.g as f32 / 255.0, self.b as f32 / 255.0);
        let high = r.max(g).max(b);
        let low = r.min(g).min(b);
        let span = high - low;
        if span <= 0.0 {
            return (0.0, 0.0, high);
        }
        let sector = if high == r {
            ((g - b) / span).rem_euclid(6.0)
        } else if high == g {
            (b - r) / span + 2.0
        } else {
            (r - g) / span + 4.0
        };
        (sector / 6.0, if high <= 0.0 { 0.0 } else { span / high }, high)
    }
}

/// Linear blend from `a` (at 0) to `b` (at 1).
pub fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }
}

/// `top` laid over `under`, both straight alpha.
pub fn over(top: Rgba, under: Rgba) -> Rgba {
    let mut px = [under.r, under.g, under.b, under.a];
    blend_over(&mut px, top, 1.0);
    Rgba { r: px[0], g: px[1], b: px[2], a: px[3] }
}

/// Source-over composite of `src` (with an extra coverage `cov` in 0..=1) onto
/// `dst` (a 4-byte RGBA slice), straight alpha.
pub fn blend_over(dst: &mut [u8], src: Rgba, cov: f32) {
    let a = (src.a as f32 * cov.clamp(0.0, 1.0)).round() as u32;
    blend_px(dst.try_into().expect("a pixel is four bytes"), src, a);
}

/// `src`'s colour laid over the pixel `dst` with strength `a` of 255: its
/// own alpha and how much of the pixel it covers, together.
#[inline]
pub fn blend_px(dst: &mut [u8; 4], src: Rgba, a: u32) {
    if a == 0 {
        return;
    }
    // Wholly laid on, it comes out of the formulas below as itself.
    if a >= 255 {
        *dst = [src.r, src.g, src.b, 255];
        return;
    }
    // Over an opaque pixel, which pages are, the result stays opaque and is
    // a plain mix, worked out in integers.
    if dst[3] == 255 {
        let mix = |s: u8, d: u8| ((s as u32 * a + d as u32 * (255 - a) + 127) / 255) as u8;
        dst[0] = mix(src.r, dst[0]);
        dst[1] = mix(src.g, dst[1]);
        dst[2] = mix(src.b, dst[2]);
        return;
    }
    // Over a clear pixel it is the colour itself, as see-through as laid.
    if dst[3] == 0 {
        *dst = [src.r, src.g, src.b, a as u8];
        return;
    }
    blend_clear(dst, src, a);
}

/// [`blend_px`] over a pixel not wholly opaque, as layers drawn on their
/// own are; kept out of line so the common cases above are drawn in place.
#[inline(never)]
fn blend_clear(dst: &mut [u8; 4], src: Rgba, a: u32) {
    let sa = a as f32 / 255.0;
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let ch = |s: u8, d: u8| {
        let s = s as f32 / 255.0;
        let d = d as f32 / 255.0;
        let v = (s * sa + d * da * (1.0 - sa)) / out_a;
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    };
    dst[0] = ch(src.r, dst[0]);
    dst[1] = ch(src.g, dst[1]);
    dst[2] = ch(src.b, dst[2]);
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}
