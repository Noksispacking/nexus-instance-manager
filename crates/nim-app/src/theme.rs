//! The manager's look: its colours, type and spacing, set once on the egui context
//! when the window opens. Every screen draws with these tokens (and the components
//! in `kit`), so the whole app reads as one product.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow,
    Stroke, TextStyle, Vec2,
};

// ---------------------------------------------------------------------------
// Colour tokens. A graphite base with no hue of its own, so the live screens are
// the colour in the window, and one accent: NIM's indigo, kept for the main
// action, the selection and the keyboard's focus. Status colours are used for
// status only, and never alone: `kit::mark` gives each a shape too.
// ---------------------------------------------------------------------------

/// The sidebar, behind everything.
pub const RAIL: Color32 = Color32::from_rgb(10, 11, 13);
/// The page.
pub const CANVAS: Color32 = Color32::from_rgb(16, 17, 20);
/// Panels and dialogs.
pub const SURFACE: Color32 = Color32::from_rgb(22, 23, 27);
/// Controls at rest, raised rows, menus.
pub const SURFACE_2: Color32 = Color32::from_rgb(31, 33, 38);
/// Controls hovered or pressed, and the selected row.
pub const SURFACE_3: Color32 = Color32::from_rgb(41, 43, 50);
/// Wells: text fields, empty picture areas.
pub const WELL: Color32 = Color32::from_rgb(9, 10, 12);

pub const BORDER: Color32 = Color32::from_rgb(37, 39, 45);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(56, 59, 68);

/// Headings and values.
pub const TEXT: Color32 = Color32::from_rgb(240, 241, 244);
/// Body text.
pub const TEXT_BODY: Color32 = Color32::from_rgb(200, 203, 211);
/// Secondary text: captions, hints, units.
pub const TEXT_MUTED: Color32 = Color32::from_rgb(146, 151, 163);
/// Disabled controls and decorative marks only: about 3:1 on the surfaces, so
/// never for text people need to read (use `TEXT_MUTED`).
pub const TEXT_FAINT: Color32 = Color32::from_rgb(100, 104, 115);

/// Fills: the main button, a switch that is on, the selection's edge.
pub const ACCENT: Color32 = Color32::from_rgb(98, 93, 245);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(112, 107, 250);
pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(82, 77, 216);
/// The accent as text, icons and outlines on the dark surfaces.
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(160, 162, 255);

pub const SUCCESS: Color32 = Color32::from_rgb(82, 201, 142);
pub const WARNING: Color32 = Color32::from_rgb(236, 180, 84);
pub const DANGER: Color32 = Color32::from_rgb(243, 115, 112);
pub const INFO: Color32 = Color32::from_rgb(110, 180, 246);

/// `colour` at `alpha` (0–255) over whatever is behind it.
pub fn tint(colour: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(colour.r(), colour.g(), colour.b(), alpha)
}

// ---------------------------------------------------------------------------
// Shape and spacing tokens, in points.
// ---------------------------------------------------------------------------

/// The radius scale: 5 for controls and rows, 7 for menus and callouts, 10 for
/// panels, previews and dialogs. Use only these.
pub const RADIUS_SM: u8 = 5;
pub const RADIUS: u8 = 7;
pub const RADIUS_LG: u8 = 10;

/// The 4-point spacing scale.
pub const SPACE_1: f32 = 4.0;
pub const SPACE_2: f32 = 8.0;
pub const SPACE_3: f32 = 12.0;
pub const SPACE_4: f32 = 16.0;
pub const SPACE_5: f32 = 24.0;
pub const SPACE_6: f32 = 32.0;

/// The sidebar is this wide, or narrower (never under `SIDEBAR_MIN`) where the
/// display's scale leaves less room beside three medium previews.
pub const SIDEBAR: f32 = 208.0;
pub const SIDEBAR_MIN: f32 = 160.0;
/// Height of a page's header row.
pub const HEADER_HEIGHT: f32 = 44.0;
/// Room above and below a page's contents.
pub const PAGE_MARGIN_Y: i8 = 20;
/// Height of a standard control (button, drop-down).
pub const CONTROL_HEIGHT: f32 = 30.0;

// ---------------------------------------------------------------------------
// Type.
// ---------------------------------------------------------------------------

/// The semibold face, where the system has one; otherwise the regular face.
pub fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

/// Page titles.
pub fn title_style() -> TextStyle {
    TextStyle::Name("title".into())
}

/// Card and section titles.
pub fn section_style() -> TextStyle {
    TextStyle::Name("section".into())
}

/// Small labels over a group: table headings, eyebrows.
pub fn eyebrow_style() -> TextStyle {
    TextStyle::Name("eyebrow".into())
}

/// Large figures in stat tiles.
pub fn figure_style() -> TextStyle {
    TextStyle::Name("figure".into())
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, semibold_family())
}

/// Windows' own UI fonts, when present: Segoe UI for text, Cascadia Mono or
/// Consolas for figures. Read once at start; egui's built-in fonts stay as the
/// fallback (and for symbols), so nothing is missing where these are not found.
fn system_fonts() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("nim-regular", &["segoeui.ttf"]),
        ("nim-semibold", &["seguisb.ttf", "segoeuib.ttf"]),
        ("nim-mono", &["CascadiaMono.ttf", "consola.ttf"]),
    ]
}

fn read_font(files: &[&str]) -> Option<Vec<u8>> {
    let windows = std::env::var_os("WINDIR")?;
    let fonts = std::path::PathBuf::from(windows).join("Fonts");
    files
        .iter()
        .find_map(|file| std::fs::read(fonts.join(file)).ok())
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let mut loaded = BTreeMap::new();
    for (name, files) in system_fonts() {
        if let Some(bytes) = read_font(files) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            loaded.insert(name, ());
        }
    }
    let defaults = |family: FontFamily| fonts.families.get(&family).cloned().unwrap_or_default();
    let proportional = defaults(FontFamily::Proportional);
    let monospace = defaults(FontFamily::Monospace);
    let first = |name: &str, rest: &[String]| -> Vec<String> {
        let mut list = Vec::new();
        if loaded.contains_key(name) {
            list.push(name.to_owned());
        }
        list.extend(rest.iter().cloned());
        list
    };
    let regular = first("nim-regular", &proportional);
    let semibold = first("nim-semibold", &regular);
    let mono = first("nim-mono", &monospace);
    fonts.families.insert(FontFamily::Proportional, regular);
    fonts.families.insert(semibold_family(), semibold);
    fonts.families.insert(FontFamily::Monospace, mono);
    fonts
}

/// The manager's text and controls at Windows' own scale, fixed: Ctrl + / Ctrl −
/// do not change it. (The window stays small through its preview size instead.)
pub const UI_ZOOM: f32 = 1.0;

/// Sets the manager's fonts and style on `ctx`. Dark only: the live screens are
/// the point of the app, and they read best on a dark frame.
pub fn install(ctx: &egui::Context) {
    ctx.set_zoom_factor(UI_ZOOM);
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, style);
}

fn style(style: &mut egui::Style) {
    use egui::FontFamily::{Monospace, Proportional};

    style.text_styles = [
        (TextStyle::Small, FontId::new(11.5, Proportional)),
        (TextStyle::Body, FontId::new(13.0, Proportional)),
        (TextStyle::Button, FontId::new(13.0, Proportional)),
        (TextStyle::Monospace, FontId::new(12.0, Monospace)),
        (TextStyle::Heading, semibold(20.0)),
        (title_style(), semibold(20.0)),
        (section_style(), semibold(14.0)),
        (eyebrow_style(), semibold(11.5)),
        (figure_style(), semibold(22.0)),
    ]
    .into();

    let spacing = &mut style.spacing;
    spacing.item_spacing = Vec2::new(SPACE_2, SPACE_2);
    spacing.button_padding = Vec2::new(12.0, 6.4);
    spacing.interact_size = Vec2::new(36.0, 24.0);
    spacing.window_margin = Margin::same(20);
    spacing.menu_margin = Margin::same(6);
    spacing.combo_height = 320.0;
    spacing.icon_width = 14.0;
    spacing.icon_width_inner = 8.0;
    spacing.icon_spacing = 8.0;
    spacing.tooltip_width = 420.0;
    spacing.menu_spacing = 2.0;

    style.animation_time = 0.12;
    style.interaction.tooltip_delay = 0.35;

    let visuals = &mut style.visuals;
    visuals.dark_mode = true;
    visuals.panel_fill = CANVAS;
    visuals.window_fill = SURFACE;
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.window_corner_radius = CornerRadius::same(RADIUS_LG);
    visuals.window_shadow = Shadow {
        offset: [0, 16],
        blur: 48,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };
    visuals.menu_corner_radius = CornerRadius::same(RADIUS);
    visuals.extreme_bg_color = WELL;
    visuals.text_edit_bg_color = Some(WELL);
    visuals.faint_bg_color = Color32::from_rgb(25, 26, 30);
    visuals.code_bg_color = SURFACE_2;
    visuals.hyperlink_color = ACCENT_TEXT;
    visuals.warn_fg_color = WARNING;
    visuals.error_fg_color = DANGER;
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals.striped = false;
    visuals.indent_has_left_vline = false;
    visuals.collapsing_header_frame = false;
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;
    visuals.disabled_alpha = 0.45;

    visuals.selection.bg_fill = tint(ACCENT, 90);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_TEXT);

    let radius = CornerRadius::same(RADIUS_SM);
    let w = &mut visuals.widgets;
    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_BODY);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = SURFACE_3;
    w.inactive.weak_bg_fill = SURFACE_2;
    w.inactive.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    w.inactive.fg_stroke = Stroke::new(1.5, TEXT);
    w.inactive.corner_radius = radius;
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = BORDER_STRONG;
    w.hovered.weak_bg_fill = SURFACE_3;
    w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(76, 80, 92));
    w.hovered.fg_stroke = Stroke::new(1.5, TEXT);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = ACCENT;
    w.active.weak_bg_fill = Color32::from_rgb(48, 51, 60);
    w.active.bg_stroke = Stroke::new(1.0, ACCENT);
    w.active.fg_stroke = Stroke::new(1.5, TEXT);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;

    w.open.bg_fill = SURFACE_3;
    w.open.weak_bg_fill = SURFACE_3;
    w.open.bg_stroke = Stroke::new(1.0, ACCENT);
    w.open.fg_stroke = Stroke::new(1.5, TEXT);
    w.open.corner_radius = radius;
    w.open.expansion = 0.0;
}

/// The frame of a dialog over the window, `margin` points inside.
pub fn dialog_frame(margin: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER_STRONG))
        .corner_radius(RADIUS_LG)
        .inner_margin(Margin::same(margin))
        .shadow(Shadow {
            offset: [0, 20],
            blur: 60,
            spread: 0,
            color: Color32::from_black_alpha(160),
        })
}

/// The open instance's panel: tight around the picture.
pub const FOCUS_MARGIN: i8 = 12;
