//! Ricing-agnostic semantic theme contract for `andy` (`org.andy.Theme`).
//!
//! `andy` core NEVER depends on any specific desktop environment, shell, KDE, or GNOME.
//! Any desktop environment or Wayland shell feeds these universal tokens:
//! - Key-value TOML color palettes (`colors.toml`): `from_omarchy_colors_toml()`
//! - Generic Linux XDG Desktop Portal: `from_xdg_portal()`
//! - Android Monet / Material You: `from_monet_seed()`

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
    /// Adapter for key-value TOML `colors.toml` palettes — optional, never required by `andy`.
    pub fn from_omarchy_colors_toml(name: &str, toml_text: &str) -> Self {
        let mut tokens = Self {
            profile_name: name.into(),
            ..Self::default()
        };
        for line in toml_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');
            if !val.starts_with('#') || (val.len() != 7 && val.len() != 9) {
                continue;
            }
            match key {
                "background" => tokens.background = val.to_string(),
                "foreground" => tokens.foreground = val.to_string(),
                "accent" | "color4" => tokens.accent = val.to_string(),
                "color0" | "selection_background" => tokens.surface = val.to_string(),
                "color1" => tokens.danger = val.to_string(),
                "color2" => tokens.success = val.to_string(),
                _ => {}
            }
        }
        tokens.mode = if is_light_hex(&tokens.background) {
            ColorMode::Light
        } else {
            ColorMode::Dark
        };
        tokens
    }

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

fn is_light_hex(hex: &str) -> bool {
    let h = hex.trim_start_matches('#');
    if h.len() < 6 {
        return false;
    }
    let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0) as f32;
    let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0) as f32;
    let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0) as f32;
    (0.299 * r + 0.587 * g + 0.114 * b) > 140.0
}
