//! Theme-aware colors for the Director `● working` pulse.
//!
//! The live TUI asks the terminal for its ANSI Cyan (OSC 4;6) and background (OSC 11)
//! colors at startup (see [`super::probe`]). This module parses the X11 `XParseColor`
//! replies and derives the pulse peak/trough from whatever answered, falling back to the
//! built-in muted teal when Cyan is unknown.

/// 24-bit RGB triple.
pub type Rgb = (u8, u8, u8);

/// Calm muted teal matching the Director color at the pulse peak (fallback, truecolor).
pub const DEFAULT_PULSE_PEAK: Rgb = (145, 210, 205);
/// Softly dimmed teal at the pulse trough (fallback, truecolor).
pub const DEFAULT_PULSE_TROUGH: Rgb = (72, 112, 108);

/// Peak/trough endpoints for the truecolor sine-wave pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PulsePalette {
    pub peak: Rgb,
    pub trough: Rgb,
}

impl Default for PulsePalette {
    fn default() -> Self {
        Self {
            peak: DEFAULT_PULSE_PEAK,
            trough: DEFAULT_PULSE_TROUGH,
        }
    }
}

/// Terminal colors learned from probe replies (`None` = unanswered or unparseable).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbedColors {
    pub cyan: Option<Rgb>,
    pub background: Option<Rgb>,
}

/// Parses an X11 `XParseColor` `rgb:`/`rgba:` spec as sent in OSC 4/10/11 replies.
///
/// Each channel has 1–4 hex digits and is scaled to 8 bits as `round(v * 255 / (16^n - 1))`.
/// The `rgba:` alpha channel is accepted and ignored. `#RRGGBB` and named colors are
/// rejected (terminals answer queries in the `rgb:` form).
pub fn parse_xparse_color(spec: &str) -> Option<Rgb> {
    let (body, channels) = match strip_prefix_ci(spec, "rgba:") {
        Some(rest) => (rest, 4),
        None => (strip_prefix_ci(spec, "rgb:")?, 3),
    };
    let parts: Vec<&str> = body.split('/').collect();
    if parts.len() != channels {
        return None;
    }
    let mut out = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        out[i] = parse_channel(part)?;
    }
    Some((out[0], out[1], out[2]))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn parse_channel(part: &str) -> Option<u8> {
    let n = part.len();
    if n == 0 || n > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(part, 16).ok()?;
    let max = (1u32 << (4 * n)) - 1;
    Some((f64::from(v) * 255.0 / f64::from(max)).round() as u8)
}

/// Derives the pulse palette from probed terminal colors.
///
/// - Cyan unknown → the default muted-teal palette.
/// - Otherwise the peak is the terminal's Cyan and the trough is a 50% blend toward the
///   background, or 50% brightness of Cyan when the background is unknown.
pub fn derive_pulse_palette(probed: ProbedColors) -> PulsePalette {
    let Some(cyan) = probed.cyan else {
        return PulsePalette::default();
    };
    let mix =
        |c: u8, toward: u8| -> u8 { ((f64::from(c) + f64::from(toward)) / 2.0).round() as u8 };
    let trough = match probed.background {
        Some(bg) => (mix(cyan.0, bg.0), mix(cyan.1, bg.1), mix(cyan.2, bg.2)),
        None => (mix(cyan.0, 0), mix(cyan.1, 0), mix(cyan.2, 0)),
    };
    PulsePalette { peak: cyan, trough }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_channel_widths() {
        assert_eq!(
            parse_xparse_color("rgb:1e1e/6464/c8c8"),
            Some((30, 100, 200))
        );
        assert_eq!(parse_xparse_color("rgb:1e/64/c8"), Some((30, 100, 200)));
        // 4-bit: 0xf → 255, 0x8 → round(8*255/15)=136, 0x0 → 0.
        assert_eq!(parse_xparse_color("rgb:f/8/0"), Some((255, 136, 0)));
        // 12-bit: 0xfff → 255, 0x800 → round(2048*255/4095)=128.
        assert_eq!(parse_xparse_color("rgb:fff/800/000"), Some((255, 128, 0)));
        // 16-bit rounding: 0x8080 → round(32896*255/65535)=128.
        assert_eq!(
            parse_xparse_color("rgb:8080/0000/ffff"),
            Some((128, 0, 255))
        );
        // Mixed widths per channel are legal.
        assert_eq!(parse_xparse_color("rgb:ff/f/ffff"), Some((255, 255, 255)));
    }

    #[test]
    fn parses_rgba_and_uppercase() {
        assert_eq!(
            parse_xparse_color("rgba:1e1e/6464/c8c8/ffff"),
            Some((30, 100, 200))
        );
        assert_eq!(
            parse_xparse_color("rgb:1E1E/6464/C8C8"),
            Some((30, 100, 200))
        );
        assert_eq!(parse_xparse_color("RGB:1e/64/c8"), Some((30, 100, 200)));
    }

    #[test]
    fn rejects_malformed_specs() {
        for bad in [
            "",
            "rgb:",
            "rgb:zz",
            "rgb:1e//c8",
            "rgb:1e/64",
            "rgb:1e/64/c8/ff",
            "rgba:1e/64/c8",
            "rgb:12345/0/0",
            "rgb:1g/00/00",
            "rgb:+1/00/00",
            "#1e64c8",
            "cyan",
            "rgbi:0.1/0.2/0.3",
        ] {
            assert_eq!(parse_xparse_color(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn palette_dark_background() {
        let p = derive_pulse_palette(ProbedColors {
            cyan: Some((30, 100, 200)),
            background: Some((16, 16, 16)),
        });
        assert_eq!(p.peak, (30, 100, 200));
        assert_eq!(p.trough, (23, 58, 108));
    }

    #[test]
    fn palette_light_background_trough_is_lighter() {
        let cyan = (20, 140, 160);
        let p = derive_pulse_palette(ProbedColors {
            cyan: Some(cyan),
            background: Some((250, 250, 245)),
        });
        assert_eq!(p.peak, cyan);
        assert!(p.trough.0 >= cyan.0 && p.trough.1 >= cyan.1 && p.trough.2 >= cyan.2);
        assert_eq!(p.trough, (135, 195, 203));
    }

    #[test]
    fn palette_without_background_halves_brightness() {
        let p = derive_pulse_palette(ProbedColors {
            cyan: Some((30, 100, 200)),
            background: None,
        });
        assert_eq!(p.peak, (30, 100, 200));
        assert_eq!(p.trough, (15, 50, 100));
    }

    #[test]
    fn palette_without_cyan_is_default() {
        assert_eq!(
            derive_pulse_palette(ProbedColors::default()),
            PulsePalette::default()
        );
        assert_eq!(
            derive_pulse_palette(ProbedColors {
                cyan: None,
                background: Some((0, 0, 0)),
            }),
            PulsePalette {
                peak: DEFAULT_PULSE_PEAK,
                trough: DEFAULT_PULSE_TROUGH,
            }
        );
    }
}
