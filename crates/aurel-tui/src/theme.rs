//! Theme system. Dark-first: `obsidian` is the default, `graphite` is a cool
//! dark alternative, and `ivory` is a light theme for bright terminals.

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub bg: Color,
    pub panel: Color,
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
            bg: Color::Rgb(9, 10, 13),
            panel: Color::Rgb(16, 18, 23),
            text: Color::Rgb(228, 225, 216),
            muted: Color::Rgb(122, 126, 138),
            accent: Color::Rgb(203, 170, 101),
            user: Color::Rgb(124, 178, 213),
            plan: Color::Rgb(172, 157, 229),
            tool: Color::Rgb(128, 155, 171),
            success: Color::Rgb(126, 185, 146),
            warning: Color::Rgb(226, 186, 106),
            danger: Color::Rgb(228, 113, 113),
            border: Color::Rgb(52, 56, 67),
        }
    }

    pub fn graphite() -> Self {
        Self {
            name: "graphite",
            bg: Color::Rgb(17, 19, 22),
            panel: Color::Rgb(25, 28, 33),
            text: Color::Rgb(222, 226, 232),
            muted: Color::Rgb(118, 126, 138),
            accent: Color::Rgb(111, 190, 204),
            user: Color::Rgb(130, 175, 225),
            plan: Color::Rgb(175, 160, 230),
            tool: Color::Rgb(140, 158, 174),
            success: Color::Rgb(128, 190, 150),
            warning: Color::Rgb(225, 181, 99),
            danger: Color::Rgb(228, 112, 118),
            border: Color::Rgb(56, 62, 72),
        }
    }

    pub fn ivory() -> Self {
        Self {
            name: "ivory",
            bg: Color::Rgb(247, 244, 238),
            panel: Color::Rgb(255, 255, 252),
            text: Color::Rgb(34, 36, 42),
            muted: Color::Rgb(108, 106, 100),
            accent: Color::Rgb(139, 95, 25),
            user: Color::Rgb(34, 99, 145),
            plan: Color::Rgb(97, 74, 160),
            tool: Color::Rgb(75, 95, 110),
            success: Color::Rgb(38, 118, 68),
            warning: Color::Rgb(150, 96, 12),
            danger: Color::Rgb(176, 48, 48),
            border: Color::Rgb(203, 196, 183),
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
}
