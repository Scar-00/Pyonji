//! The terminal's palette. The app draws with it; the server answers
//! programs that ask for it.

use serde::{Deserialize, Serialize};

use crate::CellColor;

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Color([u8; 4]);

/// The colours programs draw with when they name none, or one of the 16
/// ANSI colours, plus the cursor and selection. Set from the config's
/// `colors`; the app owns them and hands them to the renderer each frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalColors {
    pub foreground: Color,
    pub background: Color,
    pub cursor: Color,
    pub selection_foreground: Color,
    pub selection_background: Color,
    pub ansi: [Color; 16],
}

impl TerminalColors {
    pub const DEFAULT: Self = Self {
        foreground: Color([0xc6, 0xd0, 0xf5, 0xFF]),
        background: Color([0x18, 0x18, 0x18, 0xFF]),
        cursor: Color([0xdc, 0xdc, 0xdc, 0xFF]),
        selection_foreground: Color([0x18, 0x18, 0x18, 0xFF]),
        selection_background: Color([0xc9, 0xa7, 0xe8, 0xFF]),
        ansi: [
            Color([0x36, 0x38, 0x4a, 0xFF]),
            Color([0xd4, 0x6c, 0x8a, 0xFF]),
            Color([0x82, 0xb8, 0x7e, 0xFF]),
            Color([0xd9, 0xb8, 0x8a, 0xFF]),
            Color([0x6c, 0x8c, 0xd8, 0xFF]),
            Color([0xc8, 0x96, 0xc8, 0xFF]),
            Color([0x72, 0xb4, 0xa8, 0xFF]),
            Color([0x94, 0x9c, 0xb4, 0xFF]),
            Color([0x48, 0x4b, 0x5e, 0xFF]),
            Color([0xd4, 0x6c, 0x8a, 0xFF]),
            Color([0x82, 0xb8, 0x7e, 0xFF]),
            Color([0xd9, 0xb8, 0x8a, 0xFF]),
            Color([0x6c, 0x8c, 0xd8, 0xFF]),
            Color([0xc8, 0x96, 0xc8, 0xFF]),
            Color([0x72, 0xb4, 0xa8, 0xFF]),
            Color([0x88, 0x8f, 0xa8, 0xFF]),
        ],
    };

    /// The colour a cell names; `Default` is the background, since that is
    /// what it means for every attribute except the foreground.
    #[inline]
    pub fn resolve(&self, color: CellColor) -> Color {
        match color {
            CellColor::Idx(idx) => self.indexed(idx),
            CellColor::Rgb(r, g, b) => Color::rgb(r, g, b),
            CellColor::Default => self.background,
        }
    }

    /// One of the 256 indexed colours: the configured 16, then the fixed
    /// 6x6x6 cube and grey ramp.
    pub fn indexed(&self, idx: u8) -> Color {
        if idx < 16 {
            return self.ansi[usize::from(idx)];
        }
        if (16..=231).contains(&idx) {
            let n = idx - 16;
            let step = [0, 95, 135, 175, 215, 255];
            return Color::rgb(
                step[usize::from(n / 36)],
                step[usize::from((n % 36) / 6)],
                step[usize::from(n % 6)],
            );
        }
        let gray = 8u8.saturating_add((idx - 232).saturating_mul(10));
        Color::rgb(gray, gray, gray)
    }
}

impl Color {
    pub fn inner(self) -> [u8; 4] {
        self.0
    }

    pub fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b, 0xFF])
    }

    pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self([r, g, b, a])
    }

    pub fn u32(v: u32) -> Self {
        Color([
            ((v >> 24) & 0xFF) as u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        ])
    }

    /// `#rgb`, `#rrggbb` or `#rrggbbaa`; the `#` may be left out.
    pub fn parse_hex(text: &str) -> Option<Self> {
        let hex = text.trim();
        let hex = hex.strip_prefix('#').unwrap_or(hex);
        if !hex.is_ascii() {
            return None;
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        let nibble = |i: usize| u8::from_str_radix(&hex[i..=i], 16).ok().map(|v| v * 0x11);
        match hex.len() {
            3 => Some(Self([nibble(0)?, nibble(1)?, nibble(2)?, 0xFF])),
            6 => Some(Self([byte(0)?, byte(2)?, byte(4)?, 0xFF])),
            8 => Some(Self([byte(0)?, byte(2)?, byte(4)?, byte(6)?])),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u32_packs_rrggbbaa() {
        assert_eq!(Color::u32(0x11223344).inner(), [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(Color::u32(0xFF000000).inner(), [0xFF, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn ansi_palette_spot_checks() {
        // 6x6x6 cube corners.
        assert_eq!(TerminalColors::DEFAULT.indexed(16).inner(), [0, 0, 0, 0xFF]);
        assert_eq!(TerminalColors::DEFAULT.indexed(231).inner(), [255, 255, 255, 0xFF]);
        assert_eq!(TerminalColors::DEFAULT.indexed(196).inner(), [255, 0, 0, 0xFF]);
        // Grayscale ramp ends.
        assert_eq!(TerminalColors::DEFAULT.indexed(232).inner(), [8, 8, 8, 0xFF]);
        assert_eq!(TerminalColors::DEFAULT.indexed(255).inner(), [238, 238, 238, 0xFF]);
    }
}
