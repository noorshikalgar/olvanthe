use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor};

/// Colours for a terminal, as 0xRRGGBB. Programs can override any of them at
/// run time (OSC 4/10/11); those overrides win.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub ansi: [u32; 16],
    pub foreground: u32,
    pub background: u32,
    pub cursor: u32,
    /// Behind selected text (the text keeps its colour; ≥ 5:1 on the
    /// default foreground).
    pub selection: u32,
}

impl Palette {
    /// Matches the app's dark theme (bg #0B0D11).
    pub fn dark() -> Self {
        Self {
            ansi: [
                0x1E222C, 0xF0524F, 0x3FB97A, 0xE5C07B, 0x4C9AFF, 0xA99BFF, 0x56C2D6,
                0xC9CED9, //
                0x5D6578, 0xFF8A87, 0x7FE0AE, 0xF7C979, 0x6CB6FF, 0xC7BDFF, 0x8BE0EE, 0xFFFFFF,
            ],
            foreground: 0xC9CED9,
            background: 0x0B0D11,
            cursor: 0xC9CED9,
            selection: 0x264F78,
        }
    }

    /// Matches the app's light theme (bg #FFFFFF).
    pub fn light() -> Self {
        Self {
            ansi: [
                0x1A1D24, 0xC62D2A, 0x1E8E56, 0x9A6700, 0x1F6FD1, 0x6D5AE6, 0x0E7E8C,
                0x5F6675, //
                0x3D4350, 0xD1302D, 0x24A866, 0xB97600, 0x2E7FE0, 0x7E6CF0, 0x1494A3, 0x8B93A5,
            ],
            foreground: 0x1A1D24,
            background: 0xFFFFFF,
            cursor: 0x1A1D24,
            selection: 0xADD6FF,
        }
    }

    /// The colour a cell should be drawn in.
    pub fn resolve(&self, color: Color, overrides: &Colors) -> u32 {
        match color {
            Color::Spec(rgb) => rgb_u32(rgb.r, rgb.g, rgb.b),
            Color::Indexed(i) => {
                if let Some(rgb) = overrides[i as usize] {
                    return rgb_u32(rgb.r, rgb.g, rgb.b);
                }
                self.indexed(i)
            }
            Color::Named(n) => {
                if let Some(rgb) = overrides[n as usize] {
                    return rgb_u32(rgb.r, rgb.g, rgb.b);
                }
                self.named(n)
            }
        }
    }

    fn named(&self, n: NamedColor) -> u32 {
        use NamedColor::*;
        match n {
            Foreground | BrightForeground => self.foreground,
            DimForeground => dim(self.foreground),
            Background => self.background,
            Cursor => self.cursor,
            DimBlack => dim(self.ansi[0]),
            DimRed => dim(self.ansi[1]),
            DimGreen => dim(self.ansi[2]),
            DimYellow => dim(self.ansi[3]),
            DimBlue => dim(self.ansi[4]),
            DimMagenta => dim(self.ansi[5]),
            DimCyan => dim(self.ansi[6]),
            DimWhite => dim(self.ansi[7]),
            other => self.ansi[(other as usize).min(15)],
        }
    }

    /// xterm's 256 colours: 16 ANSI, a 6×6×6 cube, then 24 greys.
    fn indexed(&self, i: u8) -> u32 {
        match i {
            0..=15 => self.ansi[i as usize],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                rgb_u32(level(i / 36), level((i / 6) % 6), level(i % 6))
            }
            _ => {
                let g = 8 + (i - 232) * 10;
                rgb_u32(g, g, g)
            }
        }
    }
}

fn rgb_u32(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Two-thirds brightness, for the DIM attribute.
pub(crate) fn dim(c: u32) -> u32 {
    let f = |shift: u32| (((c >> shift) & 0xFF) * 2 / 3) << shift;
    f(16) | f(8) | f(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_colours_follow_xterm() {
        let p = Palette::dark();
        let none = Colors::default();
        assert_eq!(p.resolve(Color::Indexed(1), &none), p.ansi[1]);
        assert_eq!(p.resolve(Color::Indexed(16), &none), 0x000000);
        assert_eq!(p.resolve(Color::Indexed(231), &none), 0xFFFFFF);
        assert_eq!(p.resolve(Color::Indexed(196), &none), 0xFF0000);
        assert_eq!(p.resolve(Color::Indexed(232), &none), 0x080808);
        assert_eq!(p.resolve(Color::Indexed(255), &none), 0xEEEEEE);
    }

    #[test]
    fn named_and_spec_colours() {
        let p = Palette::light();
        let none = Colors::default();
        assert_eq!(
            p.resolve(Color::Named(NamedColor::Foreground), &none),
            p.foreground
        );
        assert_eq!(
            p.resolve(Color::Named(NamedColor::BrightRed), &none),
            p.ansi[9]
        );
        assert_eq!(
            p.resolve(
                Color::Spec(alacritty_terminal::vte::ansi::Rgb { r: 1, g: 2, b: 3 }),
                &none
            ),
            0x010203
        );
        assert_eq!(dim(0x969696), 0x646464);
    }
}
