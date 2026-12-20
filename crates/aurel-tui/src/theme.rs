//! Theme system. Dark-first: `obsidian` is the default, `graphite` is a cool
//! dark alternative, and `ivory` is a light theme for bright terminals.
//!
//! Surfaces are explicit: bars, cards, chips and lifted gutters each have a
//! colour so the interface has visual weight beyond text colour.

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub bg: Color,
    pub panel: Color,
    pub raised: Color,
    pub header_bg: Color,
    pub chip_bg: Color,
    pub status_bg: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub user: Color,
    pub plan: Color,
    pub tool: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub border: Color,
}

impl Theme {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "obsidian" => Some(Self::obsidian()),
            "graphite" => Some(Self::graphite()),
            "ivory" => Some(Self::ivory()),
            _ => None,
        }
    }

    pub fn obsidian() -> Self {
        Self {
            name: "obsidian",
            bg: Color::Rgb(11, 13, 18),
            panel: Color::Rgb(18, 23, 34),
            raised: Color::Rgb(26, 33, 48),
            header_bg: Color::Rgb(22, 28, 41),
            chip_bg: Color::Rgb(42, 51, 71),
            status_bg: Color::Rgb(20, 26, 38),
            text: Color::Rgb(238, 241, 247),
            muted: Color::Rgb(163, 173, 194),
            accent: Color::Rgb(246, 185, 78),
            user: Color::Rgb(103, 212, 237),
            plan: Color::Rgb(192, 166, 255),
            tool: Color::Rgb(139, 208, 245),
            success: Color::Rgb(111, 219, 154),
            warning: Color::Rgb(247, 196, 95),
            danger: Color::Rgb(255, 123, 134),
            border: Color::Rgb(74, 86, 112),
        }
    }

    pub fn graphite() -> Self {
        Self {
            name: "graphite",
            bg: Color::Rgb(16, 20, 25),
            panel: Color::Rgb(23, 29, 37),
            raised: Color::Rgb(32, 41, 53),
            header_bg: Color::Rgb(27, 35, 46),
            chip_bg: Color::Rgb(48, 61, 78),
            status_bg: Color::Rgb(24, 32, 42),
            text: Color::Rgb(233, 238, 245),
            muted: Color::Rgb(166, 179, 196),
            accent: Color::Rgb(123, 217, 232),
            user: Color::Rgb(140, 199, 255),
            plan: Color::Rgb(196, 176, 255),
            tool: Color::Rgb(146, 211, 232),
            success: Color::Rgb(119, 217, 160),
            warning: Color::Rgb(244, 198, 106),
            danger: Color::Rgb(255, 135, 145),
            border: Color::Rgb(74, 90, 109),
        }
    }

    pub fn ivory() -> Self {
        Self {
            name: "ivory",
            bg: Color::Rgb(244, 240, 231),
            panel: Color::Rgb(255, 253, 248),
            raised: Color::Rgb(234, 228, 215),
            header_bg: Color::Rgb(231, 223, 208),
            chip_bg: Color::Rgb(214, 203, 183),
            status_bg: Color::Rgb(233, 226, 212),
            text: Color::Rgb(29, 33, 41),
            muted: Color::Rgb(91, 90, 85),
            accent: Color::Rgb(139, 90, 10),
            user: Color::Rgb(14, 100, 140),
            plan: Color::Rgb(92, 63, 160),
            tool: Color::Rgb(27, 110, 128),
            success: Color::Rgb(23, 112, 63),
            warning: Color::Rgb(138, 82, 0),
            danger: Color::Rgb(174, 36, 44),
            border: Color::Rgb(183, 170, 149),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::obsidian()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aurel_config::KNOWN_THEMES;

    fn channel(value: u8) -> f64 {
        let c = value as f64 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected RGB colour");
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let la = luminance(a);
        let lb = luminance(b);
        let (high, low) = if la >= lb { (la, lb) } else { (lb, la) };
        (high + 0.05) / (low + 0.05)
    }

    #[test]
    fn every_known_config_theme_exists() {
        for name in KNOWN_THEMES {
            let theme = Theme::from_name(name).unwrap_or_else(|| panic!("missing theme {name}"));
            assert_eq!(theme.name, name);
        }
        assert!(Theme::from_name("neon").is_none());
        assert_eq!(Theme::default().name, "obsidian");
    }

    #[test]
    fn obsidian_is_dark_with_restrained_accent() {
        let theme = Theme::obsidian();
        let bg = match theme.bg {
            Color::Rgb(r, g, b) => (r as u32 + g as u32 + b as u32) / 3,
            _ => panic!("expected rgb background"),
        };
        assert!(bg < 30, "obsidian background must be dark");
        assert_ne!(theme.accent, theme.danger);
        assert_ne!(theme.success, theme.warning);
    }

    #[test]
    fn body_text_and_muted_text_meet_contrast_targets() {
        for theme in [Theme::obsidian(), Theme::graphite(), Theme::ivory()] {
            for surface in [theme.bg, theme.panel, theme.raised] {
                let body = contrast(theme.text, surface);
                assert!(
                    body >= 4.5,
                    "{} body contrast on {surface:?} is {body:.2}",
                    theme.name
                );
            }
            for surface in [
                theme.bg,
                theme.panel,
                theme.raised,
                theme.header_bg,
                theme.status_bg,
            ] {
                let muted = contrast(theme.muted, surface);
                assert!(
                    muted >= 4.5,
                    "{} muted contrast on {surface:?} is {muted:.2}",
                    theme.name
                );
            }
            let chip = contrast(theme.text, theme.chip_bg);
            assert!(chip >= 4.5, "{} chip contrast is {chip:.2}", theme.name);
            let accent = contrast(theme.accent, theme.bg);
            assert!(
                accent >= 4.5,
                "{} accent contrast is {accent:.2}",
                theme.name
            );
        }
    }

    #[test]
    fn surfaces_are_distinct_for_each_theme() {
        for theme in [Theme::obsidian(), Theme::graphite(), Theme::ivory()] {
            assert_ne!(theme.bg, theme.panel);
            assert_ne!(theme.panel, theme.raised);
            assert_ne!(theme.header_bg, theme.chip_bg);
            assert_ne!(theme.status_bg, theme.bg);
        }
    }
}
