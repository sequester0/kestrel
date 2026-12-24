//! ANSI 16/256/TrueColor palette resolution for the GPUI terminal renderer.
//!
//! The 16 basic ANSI colors use separate high-contrast palettes for Kestrel's dark and light
//! island themes. Semantic `NamedColor` slots (`Foreground`, `Background`, `Cursor`, ...) follow
//! the active GPUI [`Theme`], while 256-color cube/grayscale entries are computed according to
//! the xterm specification and TrueColor values pass through unchanged.

use gpui_kit::component::Theme;
use gpui_kit::{Hsla, Rgba};
use kestrel_terminal::alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// Dark-theme ANSI 16 palette tuned for Kestrel Soft Dark.
const DARK_ANSI: [(u8, u8, u8); 16] = [
    (0x2b, 0x2f, 0x3a),
    (0xff, 0x6b, 0x6b),
    (0x63, 0xd6, 0x8b),
    (0xf2, 0xc9, 0x4c),
    (0x6a, 0xa9, 0xff),
    (0xc7, 0x92, 0xea),
    (0x56, 0xcf, 0xe1),
    (0xd7, 0xda, 0xe0),
    (0x6b, 0x72, 0x80),
    (0xff, 0x87, 0x87),
    (0x8f, 0xf0, 0xa4),
    (0xff, 0xe0, 0x7a),
    (0x91, 0xc1, 0xff),
    (0xe0, 0xb0, 0xff),
    (0x7e, 0xe3, 0xf2),
    (0xff, 0xff, 0xff),
];

/// Light-theme ANSI 16 palette tuned for Kestrel's white islands.
const LIGHT_ANSI: [(u8, u8, u8); 16] = [
    (0x1f, 0x23, 0x28),
    (0xc6, 0x28, 0x28),
    (0x2e, 0x7d, 0x32),
    (0x9a, 0x67, 0x00),
    (0x15, 0x65, 0xc0),
    (0x7b, 0x1f, 0xa2),
    (0x00, 0x79, 0x6b),
    (0x57, 0x60, 0x6a),
    (0x6e, 0x77, 0x81),
    (0xd3, 0x2f, 0x2f),
    (0x38, 0x8e, 0x3c),
    (0xb2, 0x6a, 0x00),
    (0x19, 0x76, 0xd2),
    (0x8e, 0x24, 0xaa),
    (0x00, 0x97, 0xa7),
    (0x24, 0x29, 0x2f),
];

const ANSI_RGB: fn((u8, u8, u8)) -> Rgb = |(r, g, b)| Rgb { r, g, b };

/// Resolved terminal color palette for one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsiPalette {
    /// The 16 standard/bright ANSI colors.
    pub ansi: [Rgb; 16],
    /// Default foreground.
    pub foreground: Rgb,
    /// Default background.
    pub background: Rgb,
    /// Cursor color.
    pub cursor: Rgb,
    /// Bright default foreground.
    pub bright_foreground: Rgb,
    /// Dim default foreground.
    pub dim_foreground: Rgb,
}

impl AnsiPalette {
    /// Builds the dark ANSI palette without a theme.
    pub fn dark() -> Self {
        Self::with_ansi(
            DARK_ANSI.map(ANSI_RGB),
            Rgb {
                r: 0xd7,
                g: 0xda,
                b: 0xe0,
            },
            Rgb {
                r: 0x1b,
                g: 0x1e,
                b: 0x26,
            },
            Rgb {
                r: 0x6a,
                g: 0xa9,
                b: 0xff,
            },
            Rgb {
                r: 0xff,
                g: 0xff,
                b: 0xff,
            },
            Rgb {
                r: 0x8b,
                g: 0x92,
                b: 0xa1,
            },
        )
    }

    /// Builds the light ANSI palette without a theme.
    pub fn light() -> Self {
        Self::with_ansi(
            LIGHT_ANSI.map(ANSI_RGB),
            Rgb {
                r: 0x1f,
                g: 0x23,
                b: 0x28,
            },
            Rgb {
                r: 0xff,
                g: 0xff,
                b: 0xff,
            },
            Rgb {
                r: 0x15,
                g: 0x65,
                b: 0xc0,
            },
            Rgb {
                r: 0x00,
                g: 0x00,
                b: 0x00,
            },
            Rgb {
                r: 0x62,
                g: 0x66,
                b: 0x6f,
            },
        )
    }

    fn with_ansi(
        ansi: [Rgb; 16],
        foreground: Rgb,
        background: Rgb,
        cursor: Rgb,
        bright_foreground: Rgb,
        dim_foreground: Rgb,
    ) -> Self {
        Self {
            ansi,
            foreground,
            background,
            cursor,
            bright_foreground,
            dim_foreground,
        }
    }

    /// Resolves the palette for the active GPUI theme.
    pub fn from_theme(theme: &Theme) -> Self {
        let base = if theme.is_dark() {
            Self::dark()
        } else {
            Self::light()
        };
        let foreground = hsla_to_rgb(theme.foreground);
        let background = hsla_to_rgb(theme.background);
        let cursor = hsla_to_rgb(theme.primary);
        let dim_foreground = hsla_to_rgb(theme.muted_foreground);
        let bright_foreground = hsla_to_rgb(theme.foreground);
        Self {
            ansi: base.ansi,
            foreground,
            background,
            cursor,
            bright_foreground,
            dim_foreground,
        }
    }

    /// Resolves any alacritty cell color to RGB.
    pub fn resolve(&self, color: Color) -> Rgb {
        match color {
            Color::Spec(rgb) => rgb,
            Color::Indexed(index) => self.indexed(index),
            Color::Named(named) => self.named(named),
        }
    }

    /// Resolves a named color slot.
    pub fn named(&self, named: NamedColor) -> Rgb {
        match named {
            NamedColor::Black
            | NamedColor::Red
            | NamedColor::Green
            | NamedColor::Yellow
            | NamedColor::Blue
            | NamedColor::Magenta
            | NamedColor::Cyan
            | NamedColor::White
            | NamedColor::BrightBlack
            | NamedColor::BrightRed
            | NamedColor::BrightGreen
            | NamedColor::BrightYellow
            | NamedColor::BrightBlue
            | NamedColor::BrightMagenta
            | NamedColor::BrightCyan
            | NamedColor::BrightWhite => self.ansi[named as usize],
            NamedColor::Foreground => self.foreground,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::BrightForeground => self.bright_foreground,
            NamedColor::DimForeground => self.dim_foreground,
            NamedColor::DimBlack
            | NamedColor::DimRed
            | NamedColor::DimGreen
            | NamedColor::DimYellow
            | NamedColor::DimBlue
            | NamedColor::DimMagenta
            | NamedColor::DimCyan
            | NamedColor::DimWhite => {
                let index = named as usize - NamedColor::DimBlack as usize;
                dim(self.ansi[index], 0.72)
            }
        }
    }

    /// Resolves an indexed color (0-15 ANSI, 16-231 cube, 232-255 grayscale).
    pub fn indexed(&self, index: u8) -> Rgb {
        if index < 16 {
            self.ansi[index as usize]
        } else {
            indexed_color(index)
        }
    }

    /// Dims an already-resolved RGB color.
    pub fn dim(&self, color: Rgb) -> Rgb {
        dim(color, 0.65)
    }

    /// Converts a resolved RGB color into a GPUI color.
    pub fn hsla(&self, color: Rgb) -> Hsla {
        rgb_to_hsla(color)
    }
}

/// Computes the standard xterm 256-color entry for `index >= 16`.
pub fn indexed_color(index: u8) -> Rgb {
    match index {
        0..=15 => Rgb { r: 0, g: 0, b: 0 },
        16..=231 => {
            let offset = (index - 16) as usize;
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            Rgb {
                r: LEVELS[offset / 36],
                g: LEVELS[(offset / 6) % 6],
                b: LEVELS[offset % 6],
            }
        }
        _ => {
            let level = 8u16 + (index as u16 - 232) * 10;
            let level = level.min(255) as u8;
            Rgb {
                r: level,
                g: level,
                b: level,
            }
        }
    }
}

/// Multiplies all RGB channels by `factor`, clamping to 0-255.
pub fn dim(color: Rgb, factor: f32) -> Rgb {
    let scale = |value: u8| ((value as f32 * factor).round()).clamp(0.0, 255.0) as u8;
    Rgb {
        r: scale(color.r),
        g: scale(color.g),
        b: scale(color.b),
    }
}

/// Converts GPUI HSLA into an opaque alacritty RGB value.
pub fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba = color.to_rgb();
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgb {
        r: channel(rgba.r),
        g: channel(rgba.g),
        b: channel(rgba.b),
    }
}

/// Converts alacritty RGB into a GPUI HSLA value.
pub fn rgb_to_hsla(color: Rgb) -> Hsla {
    Hsla::from(Rgba {
        r: color.r as f32 / 255.0,
        g: color.g as f32 / 255.0,
        b: color.b as f32 / 255.0,
        a: 1.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_and_light_palettes_are_distinct_and_high_contrast() {
        let dark = AnsiPalette::dark();
        let light = AnsiPalette::light();
        assert_ne!(dark.ansi, light.ansi);
        assert_eq!(
            dark.background,
            Rgb {
                r: 0x1b,
                g: 0x1e,
                b: 0x26
            }
        );
        assert_eq!(
            light.background,
            Rgb {
                r: 0xff,
                g: 0xff,
                b: 0xff
            }
        );

        let luminance = |rgb: Rgb| {
            let f = |c: u8| {
                let c = c as f32 / 255.0;
                if c <= 0.03928 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(rgb.r) + 0.7152 * f(rgb.g) + 0.0722 * f(rgb.b)
        };
        let contrast = |a: Rgb, b: Rgb| {
            let la = luminance(a);
            let lb = luminance(b);
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        };
        // Primary ANSI foreground colors must remain readable on their theme backgrounds.
        for rgb in [dark.ansi[7], dark.ansi[1], dark.foreground] {
            assert!(contrast(rgb, dark.background) > 4.0, "{rgb:?}");
        }
        for rgb in [light.ansi[0], light.ansi[1], light.foreground] {
            assert!(contrast(rgb, light.background) > 4.0, "{rgb:?}");
        }
    }

    #[test]
    fn indexed_cube_and_grayscale_follow_xterm_math() {
        assert_eq!(indexed_color(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(indexed_color(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(
            indexed_color(231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(indexed_color(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            indexed_color(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
    }

    #[test]
    fn truecolor_passes_through_and_named_slots_resolve() {
        let palette = AnsiPalette::dark();
        let truecolor = Rgb {
            r: 12,
            g: 34,
            b: 56,
        };
        assert_eq!(palette.resolve(Color::Spec(truecolor)), truecolor);
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::Background)),
            palette.background
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::Foreground)),
            palette.foreground
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::Cursor)),
            palette.cursor
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::BrightForeground)),
            palette.bright_foreground
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::DimForeground)),
            palette.dim_foreground
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::Red)),
            palette.ansi[1]
        );
        assert_eq!(
            palette.resolve(Color::Named(NamedColor::BrightCyan)),
            palette.ansi[14]
        );
        assert_eq!(palette.resolve(Color::Indexed(196)), indexed_color(196));
        assert_eq!(palette.resolve(Color::Indexed(2)), palette.ansi[2]);
    }

    #[test]
    fn rgb_hsla_roundtrips_near_exact() {
        for rgb in [
            Rgb { r: 0, g: 0, b: 0 },
            Rgb {
                r: 255,
                g: 128,
                b: 64,
            },
            Rgb {
                r: 27,
                g: 30,
                b: 38,
            },
        ] {
            let roundtrip = hsla_to_rgb(rgb_to_hsla(rgb));
            assert!((roundtrip.r as i16 - rgb.r as i16).abs() <= 1);
            assert!((roundtrip.g as i16 - rgb.g as i16).abs() <= 1);
            assert!((roundtrip.b as i16 - rgb.b as i16).abs() <= 1);
        }
    }
}
