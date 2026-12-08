#![cfg(target_arch = "wasm32")]

use eframe::egui;
use fogbreak_craft_theme::{
    CARMEL_STONE_HEX, CARMEL_STONE_RGB, EmbeddedChrome, FOGBREAK_TEAL_RGB, FONT_FAMILY_MONO, FONT_FAMILY_SANS,
    MIN_FONT_SIZE_PX, MONTEREY_SHALE_HEX, MONTEREY_SHALE_RGB, clamp_font_size, palette,
};
use solidcraft_theme::{Custom, Tokens};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" | "day" => Some(Self::Light),
            "dark" | "night" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

pub fn initial_theme_mode() -> ThemeMode {
    if let Some(win) = web_sys::window() {
        if let Ok(search) = win.location().search() {
            for part in search.trim_start_matches('?').split('&') {
                if let Some(val) = part.strip_prefix("theme=")
                    && let Some(mode) = ThemeMode::from_str_opt(val)
                {
                    return mode;
                }
            }
        }
        if let Ok(Some(storage)) = win.local_storage()
            && let Ok(Some(val)) = storage.get_item("fogbreak:theme")
            && let Some(mode) = ThemeMode::from_str_opt(&val)
        {
            return mode;
        }
    }
    ThemeMode::Dark
}

pub fn sync_dom_theme(mode: ThemeMode) {
    if let Some(win) = web_sys::window() {
        if let Some(doc) = win.document()
            && let Some(root) = doc.document_element()
        {
            let _ = root.set_attribute("data-theme", mode.as_str());
            let _ = root.set_attribute(
                "data-theme-hex",
                if mode.is_dark() { MONTEREY_SHALE_HEX } else { CARMEL_STONE_HEX },
            );
            let _ = root.set_attribute("data-font-sans", FONT_FAMILY_SANS);
            let _ = root.set_attribute("data-font-mono", FONT_FAMILY_MONO);
        }
        if let Ok(Some(storage)) = win.local_storage() {
            let _ = storage.set_item("fogbreak:theme", mode.as_str());
        }
    }
}

fn to_color32(rgb: [u8; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode, app_dark: &mut bool) {
    let dark = mode.is_dark();
    *app_dark = dark;
    solidcraft_theme::set_dark(dark);
    fieldcraft_ui_egui::theme::apply(ctx, dark);

    let p = palette(dark);
    let bg = to_color32(if dark { MONTEREY_SHALE_RGB } else { CARMEL_STONE_RGB });
    let panel = to_color32(p.surface);
    let panel_header = panel;
    let row = if dark {
        egui::Color32::from_rgb(0x1E, 0x2A, 0x3A)
    } else {
        egui::Color32::from_rgb(0xDC, 0xE4, 0xEC)
    };
    let row_hover = if dark {
        egui::Color32::from_rgb(0x27, 0x37, 0x4C)
    } else {
        egui::Color32::from_rgb(0xD0, 0xDB, 0xE6)
    };
    let border = to_color32(p.border);
    let ink = to_color32(p.text);
    let dim = to_color32(p.muted_text);
    let accent = to_color32(FOGBREAK_TEAL_RGB);
    let accent_ui = to_color32(p.accent);
    let accent_soft = if dark {
        egui::Color32::from_rgb(0x12, 0x3A, 0x47)
    } else {
        egui::Color32::from_rgb(0xD3, 0xEC, 0xF2)
    };

    let mut tokens = Tokens::get();
    tokens.app_bar = bg;
    tokens.toolbar = panel;
    tokens.panel = panel;
    tokens.panel_header = panel_header;
    tokens.border = border;
    tokens.text = ink;
    tokens.text_dim = dim;
    tokens.accent = accent_ui;
    tokens.accent_soft = accent_soft;
    tokens.viewport_top = bg;
    tokens.viewport_bottom = bg;
    tokens.dialog_bg = panel;
    tokens.dialog_body = panel;
    tokens.dialog_footer = panel_header;
    tokens.dialog_border = border;
    tokens.field = bg;
    tokens.control_fill = row;
    tokens.control_border = border;
    tokens.on_accent = egui::Color32::WHITE;
    tokens.app_bar_text = ink;
    tokens.app_bar_hover = row_hover;
    tokens.app_bar_separator = border;
    tokens.file_background = bg;
    tokens.file_surface = panel;
    tokens.file_border = border;
    tokens.file_primary = accent;
    tokens.file_primary_ink = egui::Color32::WHITE;
    tokens.error = to_color32(p.bad);
    tokens.warning = to_color32(p.warn);
    tokens.font_badge = clamp_font_size(tokens.font_badge);
    tokens.font_micro = clamp_font_size(tokens.font_micro);
    tokens.font_panel = clamp_font_size(tokens.font_panel);
    tokens.font_small = clamp_font_size(tokens.font_small);
    tokens.font_caption = clamp_font_size(tokens.font_caption);
    tokens.font_body = clamp_font_size(tokens.font_body);
    tokens.font_label = clamp_font_size(tokens.font_label);
    tokens.font_button = clamp_font_size(tokens.font_button);
    tokens.font_heading = clamp_font_size(tokens.font_heading);
    tokens.font_subtitle = clamp_font_size(tokens.font_subtitle);
    tokens.font_intro = clamp_font_size(tokens.font_intro);
    tokens.font_page_heading = clamp_font_size(tokens.font_page_heading);
    tokens.font_article_heading = clamp_font_size(tokens.font_article_heading);
    tokens.font_title = clamp_font_size(tokens.font_title);

    solidcraft_theme::set_custom(Some(Custom { dark, tokens }));
    solidcraft_theme::apply(ctx);

    ctx.all_styles_mut(|style| {
        let mut visuals = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        visuals.dark_mode = dark;
        visuals.panel_fill = panel;
        visuals.window_fill = panel;
        visuals.extreme_bg_color = bg;
        visuals.text_edit_bg_color = Some(bg);
        visuals.faint_bg_color = row;
        visuals.code_bg_color = bg;
        visuals.override_text_color = Some(ink);
        visuals.selection.bg_fill = accent;
        visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
        visuals.hyperlink_color = accent_ui;
        visuals.widgets.active.bg_fill = accent;
        visuals.widgets.hovered.weak_bg_fill = row_hover;
        visuals.widgets.inactive.weak_bg_fill = row;
        style.visuals = visuals;

        for font_id in style.text_styles.values_mut() {
            font_id.size = clamp_font_size(font_id.size.max(MIN_FONT_SIZE_PX));
        }
    });
}

pub fn chrome_config(embedded_chrome: bool) -> EmbeddedChrome {
    if embedded_chrome {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    }
}
