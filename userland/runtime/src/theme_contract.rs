//! Ricing-agnostic semantic theme contract for `andy` (`org.andy.Theme`).
//!
//! `andy` core NEVER depends on any specific desktop environment, shell, KDE, or GNOME.
//! Any desktop environment or Wayland shell feeds these universal tokens:
//! - Generic Linux XDG Desktop Portal: `from_xdg_portal()`

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeTokens {
    pub profile_name: String,
    pub mode: ColorMode,
    pub background: String,
    pub surface: String,
    pub foreground: String,
    pub accent: String,
    pub danger: String,
    pub success: String,
    pub radius_px: u16,
    pub font_family: String,
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self {
            profile_name: "andy-neutral".into(),
            mode: ColorMode::Dark,
            background: "#121316".into(),
            surface: "#1c1e24".into(),
            foreground: "#eceef4".into(),
            accent: "#5e9cff".into(),
            danger: "#d94646".into(),
            success: "#2ea05b".into(),
            radius_px: 10,
            font_family: "sans-serif".into(),
        }
    }
}

impl ThemeTokens {
    /// Adapter for standard Linux `org.freedesktop.portal.Settings` (`color-scheme` 1=dark, 2=light).
    pub fn from_xdg_portal(color_scheme: u32, accent_rgb: Option<(f64, f64, f64)>) -> Self {
        let mode = if color_scheme == 2 {
            ColorMode::Light
        } else {
            ColorMode::Dark
        };
        let mut t = Self {
            profile_name: "xdg-portal".into(),
            mode,
            background: if mode == ColorMode::Light {
                "#f5f6f8".into()
            } else {
                "#121316".into()
            },
            surface: if mode == ColorMode::Light {
                "#ffffff".into()
            } else {
                "#1c1e24".into()
            },
            foreground: if mode == ColorMode::Light {
                "#16181d".into()
            } else {
                "#eceef4".into()
            },
            ..Self::default()
        };
        if let Some((r, g, b)) = accent_rgb {
            let to_u8 = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
            t.accent = format!("#{:02x}{:02x}{:02x}", to_u8(r), to_u8(g), to_u8(b));
        }
        t
    }
}
