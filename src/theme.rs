use eframe::egui::{
    self, Align, Color32, FontData, FontDefinitions, FontFamily, Frame, Layout, Margin, RichText,
    Rounding, Stroke, Vec2, Visuals,
};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

pub const DECK: Color32 = Color32::from_rgb(0x12, 0x13, 0x15);
pub const WELL: Color32 = Color32::from_rgb(0x14, 0x15, 0x17);
pub const BG: Color32 = Color32::from_rgb(0x18, 0x19, 0x1B);
pub const PANEL: Color32 = Color32::from_rgb(0x1F, 0x20, 0x23);
pub const PANEL_HI: Color32 = Color32::from_rgb(0x27, 0x29, 0x2D);
pub const CONTROL_HOVER: Color32 = Color32::from_rgb(0x31, 0x34, 0x3A);
pub const HAIR: Color32 = Color32::from_rgb(0x2E, 0x30, 0x35);
pub const HAIR_HI: Color32 = Color32::from_rgb(0x45, 0x48, 0x50);
pub const FG: Color32 = Color32::from_rgb(0xEA, 0xEC, 0xEF);
pub const FG_DIM: Color32 = Color32::from_rgb(0xA8, 0xAE, 0xB8);
pub const FG_MUTE: Color32 = Color32::from_rgb(0x75, 0x7B, 0x85);
pub const ACCENT: Color32 = Color32::from_rgb(0x58, 0x9D, 0xF6);
pub const ACCENT_FILL: Color32 = Color32::from_rgb(0x2B, 0x6C, 0xB0);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x34, 0x7A, 0xC4);
pub const OK: Color32 = Color32::from_rgb(0x3B, 0xA5, 0x5D);
pub const AMBER: Color32 = Color32::from_rgb(0xD4, 0x94, 0x2A);
pub const RED: Color32 = Color32::from_rgb(0xD8, 0x45, 0x45);
pub const RED_HOVER_FILL: Color32 = Color32::from_rgb(0x53, 0x30, 0x33);
pub const RED_TEXT: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

pub const RADIUS_CTRL: f32 = 3.0;
pub const RADIUS_MODAL: f32 = 4.0;

pub fn install_vietnamese_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut has_ui_font = false;

    let prop_candidates = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
    ];
    for path in prop_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_ui".to_owned(), FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "win_ui".to_owned());
            has_ui_font = true;
            break;
        }
    }

    let mono_candidates = [
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\lucon.ttf",
    ];
    for path in mono_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_mono".to_owned(), FontData::from_owned(bytes));
            let mono_family = fonts.families.entry(FontFamily::Monospace).or_default();
            mono_family.insert(0, "win_mono".to_owned());
            if has_ui_font {
                mono_family.insert(1, "win_ui".to_owned());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
}

pub fn apply_graphite_visuals(ctx: &egui::Context) {
    let mut v = Visuals::dark();
    v.window_fill = BG;
    v.panel_fill = BG;
    v.faint_bg_color = PANEL;
    v.extreme_bg_color = WELL;
    v.code_bg_color = WELL;
    v.window_stroke = Stroke::new(1.0_f32, HAIR_HI);
    v.window_rounding = Rounding::same(RADIUS_MODAL);

    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.weak_bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, HAIR);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, FG_DIM);
    v.widgets.noninteractive.rounding = Rounding::same(RADIUS_CTRL);

    v.widgets.inactive.bg_fill = PANEL_HI;
    v.widgets.inactive.weak_bg_fill = PANEL_HI;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, HAIR);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.inactive.rounding = Rounding::same(RADIUS_CTRL);

    v.widgets.hovered.bg_fill = CONTROL_HOVER;
    v.widgets.hovered.weak_bg_fill = CONTROL_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, HAIR_HI);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.hovered.rounding = Rounding::same(RADIUS_CTRL);

    v.widgets.active.bg_fill = CONTROL_HOVER;
    v.widgets.active.weak_bg_fill = CONTROL_HOVER;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.active.rounding = Rounding::same(RADIUS_CTRL);

    v.widgets.open.bg_fill = PANEL_HI;
    v.widgets.open.weak_bg_fill = PANEL_HI;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, FG);
    v.widgets.open.rounding = Rounding::same(RADIUS_CTRL);

    v.selection.bg_fill = ACCENT_FILL;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.override_text_color = Some(FG);

    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v.clone());
    ctx.set_visuals_of(egui::Theme::Light, v);
}

pub fn draw_led(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(6.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 1.0, color);
}

pub fn draw_h_rule(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, HAIR);
}

pub fn pane_frame() -> Frame {
    Frame::none()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, HAIR))
        .rounding(Rounding::same(RADIUS_CTRL))
        .inner_margin(Margin::symmetric(12.0, 10.0))
}

pub fn well_frame() -> Frame {
    Frame::none()
        .fill(WELL)
        .stroke(Stroke::new(1.0_f32, HAIR))
        .rounding(Rounding::same(RADIUS_CTRL))
        .inner_margin(Margin::symmetric(10.0, 6.0))
}

pub fn table_frame() -> Frame {
    Frame::none()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, HAIR))
        .rounding(Rounding::same(RADIUS_CTRL))
        .inner_margin(Margin::same(1.0))
}

pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        if enabled {
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.bg_fill = ACCENT_FILL;
            w.inactive.weak_bg_fill = ACCENT_FILL;
            w.inactive.bg_stroke = Stroke::new(1.0_f32, ACCENT);
            w.hovered.bg_fill = ACCENT_HOVER;
            w.hovered.weak_bg_fill = ACCENT_HOVER;
            w.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
            w.active.bg_fill = ACCENT_FILL;
            w.active.weak_bg_fill = ACCENT_FILL;
            w.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
        }
        let txt_col = if enabled { Color32::WHITE } else { FG_DIM };
        let btn = egui::Button::new(RichText::new(text).color(txt_col).strong().size(12.5))
            .rounding(Rounding::same(RADIUS_CTRL))
            .min_size(Vec2::new(148.0, 29.0));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

pub fn stop_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        if enabled {
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.bg_fill = PANEL_HI;
            w.inactive.weak_bg_fill = PANEL_HI;
            w.inactive.bg_stroke = Stroke::new(1.0_f32, RED);
            w.hovered.bg_fill = RED_HOVER_FILL;
            w.hovered.weak_bg_fill = RED_HOVER_FILL;
            w.hovered.bg_stroke = Stroke::new(1.0_f32, RED);
            w.active.bg_fill = RED_HOVER_FILL;
            w.active.weak_bg_fill = RED_HOVER_FILL;
            w.active.bg_stroke = Stroke::new(1.0_f32, RED);
        }
        let btn = egui::Button::new(RichText::new(text).color(RED_TEXT).strong().size(12.5))
            .rounding(Rounding::same(RADIUS_CTRL))
            .min_size(Vec2::new(148.0, 29.0));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

pub fn secondary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).color(FG).size(12.0))
        .rounding(Rounding::same(RADIUS_CTRL))
        .min_size(Vec2::new(76.0, 27.0));
    ui.add_enabled(enabled, btn)
}

pub fn compact_button(
    ui: &mut egui::Ui,
    text: &str,
    active_accent: bool,
    enabled: bool,
) -> egui::Response {
    ui.scope(|ui| {
        if active_accent && enabled {
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.bg_stroke = Stroke::new(1.0_f32, ACCENT);
            w.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
        }
        let col = if active_accent {
            ACCENT
        } else if enabled {
            FG
        } else {
            FG_DIM
        };
        let btn = egui::Button::new(RichText::new(text).color(col).size(11.5))
            .rounding(Rounding::same(RADIUS_CTRL))
            .min_size(Vec2::new(64.0, 22.0));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

pub fn ip_pill_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
        let w = &mut ui.visuals_mut().widgets;
        w.noninteractive.bg_fill = WELL;
        w.noninteractive.weak_bg_fill = WELL;
        w.noninteractive.bg_stroke = Stroke::new(1.0_f32, HAIR);
        w.inactive.bg_fill = WELL;
        w.inactive.weak_bg_fill = WELL;
        w.inactive.bg_stroke = Stroke::new(1.0_f32, HAIR);
        w.hovered.bg_fill = PANEL_HI;
        w.hovered.weak_bg_fill = PANEL_HI;
        w.hovered.bg_stroke = Stroke::new(1.0_f32, HAIR_HI);
        w.active.bg_fill = CONTROL_HOVER;
        w.active.weak_bg_fill = CONTROL_HOVER;
        w.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
        let btn = egui::Button::new(RichText::new(text).color(FG_DIM).monospace().size(11.0))
            .rounding(Rounding::same(RADIUS_CTRL))
            .min_size(Vec2::new(0.0, 22.0));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

pub fn truncate_text(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars || max_chars <= 3 {
        return s.to_owned();
    }
    let prefix: String = s.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}

pub fn draw_kv_table(
    ui: &mut egui::Ui,
    col_left: &str,
    col_right: &str,
    rows: &[(&str, String, Option<Color32>)],
    max_val_chars: Option<usize>,
) {
    table_frame().show(ui, |ui| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        Frame::none()
            .fill(WELL)
            .inner_margin(Margin::symmetric(10.0, 4.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(col_left).color(FG_MUTE).strong().size(11.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(col_right).color(FG_MUTE).strong().size(11.0));
                    });
                });
            });

        for (k, v, led) in rows {
            draw_h_rule(ui);
            let display_val = match max_val_chars {
                Some(limit) => truncate_text(v, limit),
                None => v.clone(),
            };
            Frame::none()
                .fill(PANEL)
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*k).color(FG_DIM).size(12.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(display_val)
                                    .color(FG)
                                    .monospace()
                                    .size(11.0),
                            );
                            if let Some(col) = led {
                                ui.add_space(6.0);
                                draw_led(ui, *col);
                            }
                        });
                    });
                });
        }
    });
}

pub fn save_color_image_png(image: &egui::ColorImage, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let file = File::create(path).map_err(|e| format!("File::create failed: {e}"))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, image.width() as u32, image.height() as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png write_header failed: {e}"))?;
    let bytes: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    writer
        .write_image_data(&bytes)
        .map_err(|e| format!("png write_image_data failed: {e}"))
}
