use gpui::{Rgba, rgb};

/// Astra Nexus native dark obsidian & cosmic indigo palette (pure GPU RGB, zero DOM/CSS).
pub struct AstraTheme;

impl AstraTheme {
    pub fn bg_rail() -> Rgba {
        rgb(0x0b0e14)
    }

    pub fn bg_sidebar() -> Rgba {
        rgb(0x111622)
    }

    pub fn bg_canvas() -> Rgba {
        rgb(0x151b29)
    }

    pub fn bg_surface() -> Rgba {
        rgb(0x1c2436)
    }

    pub fn bg_surface_hover() -> Rgba {
        rgb(0x253049)
    }

    pub fn bg_active_item() -> Rgba {
        rgb(0x283657)
    }

    pub fn border_subtle() -> Rgba {
        rgb(0x263147)
    }

    pub fn accent_primary() -> Rgba {
        rgb(0x6366f1)
    }

    pub fn accent_primary_hover() -> Rgba {
        rgb(0x818cf8)
    }

    pub fn accent_e2ee() -> Rgba {
        rgb(0x10b981)
    }

    pub fn accent_tspu_warn() -> Rgba {
        rgb(0xf59e0b)
    }

    #[allow(dead_code)]
    pub fn accent_danger() -> Rgba {
        rgb(0xef4444)
    }

    pub fn text_primary() -> Rgba {
        rgb(0xf1f5f9)
    }

    pub fn text_secondary() -> Rgba {
        rgb(0x94a3b8)
    }

    pub fn text_muted() -> Rgba {
        rgb(0x64748b)
    }
}
