//! A picture chosen for the pages' backdrop, already cropped to the panel.
//!
//! The runtime decodes and stores it; the UI only composites it into the
//! colours the pages already use. Keeping the palette's opaque colours as a
//! mask means cards, text and antialiasing stay exactly as they were drawn.

use crate::canvas::Canvas;
use crate::color::Rgba;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Background {
    pub width: u32,
    pub height: u32,
    /// Screen-sized RGBA8, cropped to fill the panel.
    pub rgba: Vec<u8>,
}

impl Background {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        assert_eq!(rgba.len(), width as usize * height as usize * 4, "a background is one RGBA pixel per panel pixel");
        Background { width, height, rgba }
    }

    /// Let the picture show through the page's flat background and, more
    /// softly, through its cards. Everything else the pages drew stays put.
    pub fn composite(&self, out: &mut Canvas, dark: bool, bg: Rgba, card: Rgba) {
        if self.width != out.w || self.height != out.h || out.data.len() != self.rgba.len() {
            return;
        }
        // Dark: quieten the picture behind a dark veil and keep cards mostly
        // opaque. Light: lift it towards white, as a pale frosted sheet.
        let (veil, through) = if dark { (178i32, 46i32) } else { (166i32, 30i32) };
        let keep = 255 - veil;
        let card_keep = 255 - through;
        for (px, src) in out.data.chunks_exact_mut(4).zip(self.rgba.chunks_exact(4)) {
            if px[3] != 255 {
                continue;
            }
            let plain = px[0] == bg.r && px[1] == bg.g && px[2] == bg.b;
            let on_card = !plain && px[0] == card.r && px[1] == card.g && px[2] == card.b;
            if !plain && !on_card {
                continue;
            }
            let mut shown = [0i32; 3];
            for ch in 0..3 {
                let tint = if ch == 0 { bg.r } else if ch == 1 { bg.g } else { bg.b } as i32;
                let base = (src[ch] as i32 * keep + tint * veil + 127) / 255;
                if plain {
                    shown[ch] = base;
                } else {
                    let c = if ch == 0 { card.r } else if ch == 1 { card.g } else { card.b } as i32;
                    shown[ch] = (c * card_keep + base * through + 127) / 255;
                }
                px[ch] = shown[ch].clamp(0, 255) as u8;
            }
        }
    }
}
