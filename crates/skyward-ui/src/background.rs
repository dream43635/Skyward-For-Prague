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
        // Leave the exposed wallpaper at its original brightness in both
        // themes (no dark veil or tint). Only the cards are frosted, so they
        // still carry legible light text in dark mode and dark text in light.
        let through = if dark { 66i32 } else { 122i32 };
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
            for ch in 0..3 {
                if plain {
                    px[ch] = src[ch];
                } else {
                    let c = if ch == 0 { card.r } else if ch == 1 { card.g } else { card.b } as i32;
                    px[ch] = ((c * card_keep + src[ch] as i32 * through + 127) / 255).clamp(0, 255) as u8;
                }
            }
        }
    }
}
