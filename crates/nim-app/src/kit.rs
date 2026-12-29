//! The manager's building blocks: buttons, cards, badges, headers, callouts, stat
//! tiles, meters, table rows, empty states and a small set of drawn icons. Every
//! screen is made of these, styled from the tokens in `theme`.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Frame, Layout, Margin, Pos2, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, pos2, vec2,
};

use crate::theme::{self, tint};

// ---------------------------------------------------------------------------
// Tone: what a status colour means.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
    Info,
}

impl Tone {
    pub fn colour(self) -> Color32 {
        match self {
            Self::Neutral => theme::TEXT_MUTED,
            Self::Accent => theme::ACCENT_TEXT,
            Self::Success => theme::SUCCESS,
            Self::Warning => theme::WARNING,
            Self::Danger => theme::DANGER,
            Self::Info => theme::INFO,
        }
    }
}

// ---------------------------------------------------------------------------
// Icons, drawn as strokes so they stay crisp at any scale.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Overview,
    Activity,
    Settings,
    Plus,
    Close,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    More,
    Play,
    Stop,
    Open,
    Warning,
    Check,
    Search,
    Refresh,
    Trash,
    Minus,
    /// A circled "i", for information.
    Info,
    /// A circled cross, for errors.
    Error,
    /// Two arrows, for sorting.
    Sort,
    /// A monitor: this PC.
    Pc,
    /// Lines of text: the log, a list.
    List,
    /// An eye, open or crossed out: previews shown or hidden.
    Eye,
    EyeOff,
    /// A sheet with a folded corner: a file.
    File,
    /// A globe: a browser.
    Globe,
    /// Two bars, for pausing.
    Pause,
}

/// Draws `icon` in `rect` (laid out on a 16 × 16 grid).
pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, colour: Color32) {
    let s = rect.width().min(rect.height()) / 16.0;
    let o = rect.center() - vec2(8.0, 8.0) * s;
    let p = |x: f32, y: f32| o + vec2(x, y) * s;
    let stroke = Stroke::new(1.5 * s.max(0.9), colour);
    let line = |points: Vec<Pos2>| {
        painter.add(egui::Shape::line(points, stroke));
    };
    let r = |rounding: f32| CornerRadius::same((rounding * s).round() as u8);
    match icon {
        Icon::Overview => {
            for (x, y) in [(2.0, 2.0), (9.0, 2.0), (2.0, 9.0), (9.0, 9.0)] {
                painter.rect_stroke(
                    Rect::from_min_size(p(x, y), vec2(5.0, 5.0) * s),
                    r(1.5),
                    stroke,
                    StrokeKind::Middle,
                );
            }
        }
        Icon::Activity => line(vec![
            p(1.5, 8.5),
            p(4.5, 8.5),
            p(6.5, 3.5),
            p(9.5, 12.5),
            p(11.5, 8.5),
            p(14.5, 8.5),
        ]),
        Icon::Settings => {
            for (y, knob) in [(4.0, 10.5), (8.0, 5.0), (12.0, 9.0)] {
                line(vec![p(2.0, y), p(knob - 1.9, y)]);
                line(vec![p(knob + 1.9, y), p(14.0, y)]);
                painter.circle_stroke(p(knob, y), 1.9 * s, stroke);
            }
        }
        Icon::Plus => {
            line(vec![p(8.0, 3.0), p(8.0, 13.0)]);
            line(vec![p(3.0, 8.0), p(13.0, 8.0)]);
        }
        Icon::Minus => line(vec![p(3.0, 8.0), p(13.0, 8.0)]),
        Icon::Info => {
            painter.circle_stroke(p(8.0, 8.0), 6.2 * s, stroke);
            line(vec![p(8.0, 7.2), p(8.0, 11.2)]);
            painter.circle_filled(p(8.0, 4.9), 0.95 * s, colour);
        }
        Icon::Error => {
            painter.circle_stroke(p(8.0, 8.0), 6.2 * s, stroke);
            line(vec![p(5.8, 5.8), p(10.2, 10.2)]);
            line(vec![p(10.2, 5.8), p(5.8, 10.2)]);
        }
        Icon::Sort => {
            line(vec![p(5.0, 13.0), p(5.0, 3.0)]);
            line(vec![p(2.5, 5.5), p(5.0, 3.0), p(7.5, 5.5)]);
            line(vec![p(11.0, 3.0), p(11.0, 13.0)]);
            line(vec![p(8.5, 10.5), p(11.0, 13.0), p(13.5, 10.5)]);
        }
        Icon::Close => {
            line(vec![p(4.0, 4.0), p(12.0, 12.0)]);
            line(vec![p(12.0, 4.0), p(4.0, 12.0)]);
        }
        Icon::ChevronLeft => line(vec![p(10.0, 3.5), p(5.5, 8.0), p(10.0, 12.5)]),
        Icon::ChevronRight => line(vec![p(6.0, 3.5), p(10.5, 8.0), p(6.0, 12.5)]),
        Icon::ChevronDown => line(vec![p(3.5, 6.0), p(8.0, 10.5), p(12.5, 6.0)]),
        Icon::ChevronUp => line(vec![p(3.5, 10.0), p(8.0, 5.5), p(12.5, 10.0)]),
        Icon::More => {
            for x in [3.5, 8.0, 12.5] {
                painter.circle_filled(p(x, 8.0), 1.3 * s, colour);
            }
        }
        Icon::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![p(5.0, 3.0), p(13.0, 8.0), p(5.0, 13.0)],
                colour,
                Stroke::NONE,
            ));
        }
        Icon::Stop => {
            painter.rect_filled(
                Rect::from_min_size(p(4.0, 4.0), vec2(8.0, 8.0) * s),
                r(1.5),
                colour,
            );
        }
        Icon::Open => {
            line(vec![p(9.0, 2.5), p(13.5, 2.5), p(13.5, 7.0)]);
            line(vec![p(13.5, 2.5), p(8.0, 8.0)]);
            line(vec![
                p(11.5, 10.0),
                p(11.5, 13.5),
                p(2.5, 13.5),
                p(2.5, 4.5),
                p(6.0, 4.5),
            ]);
        }
        Icon::Warning => {
            painter.add(egui::Shape::closed_line(
                vec![p(8.0, 2.0), p(14.5, 13.5), p(1.5, 13.5)],
                stroke,
            ));
            line(vec![p(8.0, 6.0), p(8.0, 9.5)]);
            painter.circle_filled(p(8.0, 11.6), 0.9 * s, colour);
        }
        Icon::Check => line(vec![p(3.0, 8.5), p(6.5, 12.0), p(13.0, 4.5)]),
        Icon::Search => {
            painter.circle_stroke(p(7.0, 7.0), 4.5 * s, stroke);
            line(vec![p(10.4, 10.4), p(14.0, 14.0)]);
        }
        Icon::Refresh => {
            let centre = p(8.0, 8.0);
            let points: Vec<Pos2> = (0..=20)
                .map(|i| {
                    let a = -0.4 + i as f32 / 20.0 * 4.9;
                    centre + vec2(a.cos(), a.sin()) * 5.5 * s
                })
                .collect();
            let end = *points.last().unwrap_or(&centre);
            line(points);
            line(vec![
                end + vec2(-3.0, 0.5) * s,
                end,
                end + vec2(0.5, -3.0) * s,
            ]);
        }
        Icon::Pc => {
            painter.rect_stroke(
                Rect::from_min_size(p(1.75, 2.5), vec2(12.5, 8.5) * s),
                r(1.5),
                stroke,
                StrokeKind::Middle,
            );
            line(vec![p(5.0, 14.0), p(11.0, 14.0)]);
            line(vec![p(8.0, 11.0), p(8.0, 14.0)]);
        }
        Icon::List => {
            for y in [3.5, 8.0, 12.5] {
                painter.circle_filled(p(2.75, y), 1.0 * s, colour);
                line(vec![p(5.75, y), p(14.0, y)]);
            }
        }
        Icon::Eye | Icon::EyeOff => {
            let lid = |sign: f32| -> Vec<Pos2> {
                (0..=12)
                    .map(|i| {
                        let t = i as f32 / 12.0;
                        let lift = (t * std::f32::consts::PI).sin() * 4.6;
                        p(1.5 + 13.0 * t, 8.0 + sign * lift)
                    })
                    .collect()
            };
            line(lid(-1.0));
            line(lid(1.0));
            painter.circle_stroke(p(8.0, 8.0), 1.9 * s, stroke);
            if icon == Icon::EyeOff {
                line(vec![p(2.5, 13.5), p(13.5, 2.5)]);
            }
        }
        Icon::File => {
            line(vec![
                p(9.0, 1.75),
                p(3.5, 1.75),
                p(3.5, 14.25),
                p(12.5, 14.25),
                p(12.5, 5.25),
                p(9.0, 1.75),
            ]);
            line(vec![p(9.0, 1.75), p(9.0, 5.25), p(12.5, 5.25)]);
        }
        Icon::Globe => {
            painter.circle_stroke(p(8.0, 8.0), 6.2 * s, stroke);
            line(vec![p(1.8, 8.0), p(14.2, 8.0)]);
            painter.add(egui::Shape::ellipse_stroke(
                p(8.0, 8.0),
                vec2(2.7, 6.2) * s,
                stroke,
            ));
        }
        Icon::Pause => {
            for x in [4.25, 9.0] {
                painter.rect_filled(
                    Rect::from_min_size(p(x, 3.5), vec2(2.75, 9.0) * s),
                    r(0.8),
                    colour,
                );
            }
        }
        Icon::Trash => {
            line(vec![p(2.5, 4.5), p(13.5, 4.5)]);
            line(vec![p(6.0, 4.5), p(6.5, 2.5), p(9.5, 2.5), p(10.0, 4.5)]);
            line(vec![p(4.0, 4.5), p(4.8, 13.5), p(11.2, 13.5), p(12.0, 4.5)]);
        }
    }
}

/// An icon on its own, `size` points square.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, colour: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, colour);
    response
}

// ---------------------------------------------------------------------------
// Buttons.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The one main action of a view.
    Primary,
    /// Everything else.
    Secondary,
    /// Low-emphasis: no frame until hovered.
    Ghost,
    /// Destructive.
    Danger,
}

/// A button of `kind`, with an optional leading icon. Every state (rest, hover,
/// press, disabled) comes from the theme, so all buttons behave alike.
pub fn button(ui: &mut Ui, kind: Kind, icon: Option<Icon>, text: &str) -> Response {
    button_enabled(ui, true, kind, icon, text)
}

pub fn button_enabled(
    ui: &mut Ui,
    enabled: bool,
    kind: Kind,
    icon: Option<Icon>,
    text: &str,
) -> Response {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        match kind {
            Kind::Primary => {
                w.inactive.weak_bg_fill = theme::ACCENT;
                w.hovered.weak_bg_fill = theme::ACCENT_HOVER;
                w.active.weak_bg_fill = theme::ACCENT_PRESSED;
                for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
                    v.bg_stroke = Stroke::NONE;
                    v.fg_stroke.color = Color32::WHITE;
                }
            }
            Kind::Secondary => {}
            Kind::Ghost => {
                w.inactive.weak_bg_fill = Color32::TRANSPARENT;
                w.inactive.bg_stroke = Stroke::NONE;
                w.inactive.fg_stroke.color = theme::TEXT_BODY;
                w.hovered.bg_stroke = Stroke::NONE;
                w.active.bg_stroke = Stroke::NONE;
            }
            Kind::Danger => {
                w.inactive.weak_bg_fill = tint(theme::DANGER, 30);
                w.hovered.weak_bg_fill = tint(theme::DANGER, 52);
                w.active.weak_bg_fill = tint(theme::DANGER, 72);
                for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
                    v.bg_stroke = Stroke::new(1.0, tint(theme::DANGER, 110));
                    v.fg_stroke.color = theme::DANGER;
                }
            }
        }
        let text_colour = match kind {
            Kind::Primary => Color32::WHITE,
            Kind::Danger => theme::DANGER,
            Kind::Ghost => theme::TEXT_BODY,
            Kind::Secondary => theme::TEXT,
        };
        let label = RichText::new(text).color(text_colour);
        let button = match icon {
            // Pointing onwards, so after the words.
            Some(Icon::ChevronRight) => {
                egui::Button::new((label, icon_atom(Icon::ChevronRight, 14.0)))
            }
            Some(glyph) => egui::Button::new((icon_atom(glyph, 14.0), label)),
            None => egui::Button::new(label),
        };
        ui.add_enabled(enabled, button.min_size(vec2(0.0, theme::CONTROL_HEIGHT)))
    })
    .inner
}

/// `glyph` as part of a button or menu item, in the item's text colour.
pub fn icon_atom(glyph: Icon, size: f32) -> egui::Atom<'static> {
    egui::Atom::paint(Vec2::splat(size), move |ui, args| {
        paint_icon(ui.painter(), args.rect, glyph, args.fallback_text_color);
    })
}

/// A square, frameless button showing only `icon`; its meaning goes in `tooltip`.
pub fn icon_button(ui: &mut Ui, icon: Icon, tooltip: &str) -> Response {
    icon_button_enabled(ui, true, icon, tooltip)
}

pub fn icon_button_enabled(ui: &mut Ui, enabled: bool, icon: Icon, tooltip: &str) -> Response {
    let size = Vec2::splat(theme::CONTROL_HEIGHT);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tooltip));
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, enabled && response.hovered(), 0.1);
    let painter = ui.painter();
    if hover > 0.0 {
        let fill = theme::SURFACE_3.gamma_multiply(hover);
        painter.rect_filled(rect, theme::RADIUS_SM, fill);
    }
    let colour = if !enabled {
        theme::TEXT_FAINT
    } else if response.hovered() {
        theme::TEXT
    } else {
        theme::TEXT_MUTED
    };
    paint_icon(
        painter,
        Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
        icon,
        colour,
    );
    response.on_hover_text(tooltip)
}

// ---------------------------------------------------------------------------
// Dialogs: one shell for every modal (header, body, footer, close).
// ---------------------------------------------------------------------------

/// Standard dialog widths, in points.
pub const DIALOG_NARROW: f32 = 440.0;
pub const DIALOG_MEDIUM: f32 = 520.0;
pub const DIALOG_WIDE: f32 = 640.0;

/// What a dialog's frame was asked to do.
pub struct Dialog<R> {
    pub inner: R,
    /// The close button, Escape or a click on the backdrop.
    pub close: bool,
}

/// A modal dialog in the shared shell: the dialog frame and backdrop, a header
/// with an optional icon tile, the title and a close button, then `body`.
/// `dismissable`: whether Escape, the backdrop and the close button may close it
/// (a dialog in the middle of something may refuse).
pub fn dialog<R>(
    ctx: &egui::Context,
    id: &str,
    width: f32,
    title: &str,
    glyph: Option<(Icon, Tone)>,
    dismissable: bool,
    body: impl FnOnce(&mut Ui) -> R,
) -> Dialog<R> {
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique(("nim-dialog", id)))
        .frame(theme::dialog_frame(24))
        .backdrop_color(Color32::from_black_alpha(150))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                if let Some((glyph, tone)) = glyph {
                    let (rect, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                    ui.painter()
                        .rect_filled(rect, theme::RADIUS, tint(tone.colour(), 36));
                    paint_icon(
                        ui.painter(),
                        Rect::from_center_size(rect.center(), vec2(18.0, 18.0)),
                        glyph,
                        tone.colour(),
                    );
                    ui.add_space(theme::SPACE_1);
                }
                let room =
                    (ui.available_width() - theme::CONTROL_HEIGHT - theme::SPACE_2).max(80.0);
                ui.allocate_ui_with_layout(
                    vec2(room, theme::CONTROL_HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .text_style(theme::section_style())
                                    .color(theme::TEXT),
                            )
                            .wrap(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if dismissable && icon_button(ui, Icon::Close, "Close (Esc)").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(theme::SPACE_3);
            body(ui)
        });
    Dialog {
        close: dismissable && (close || modal.should_close()),
        inner: modal.inner,
    }
}

/// The buttons at the foot of a dialog, right-aligned: add the main action first.
pub fn dialog_footer(ui: &mut Ui, buttons: impl FnOnce(&mut Ui)) {
    ui.add_space(theme::SPACE_4);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        buttons(ui);
    });
}

// ---------------------------------------------------------------------------
// Keyboard focus.
// ---------------------------------------------------------------------------

/// Draws a ring around the widget that has keyboard focus, while the keyboard
/// is being used to move around (Tab, or arrows after it), so every focusable
/// control shows where the keyboard is: egui's own buttons, and the drawn ones
/// (tabs, toggles, chips, icon buttons, rows). Call once a frame, after the UI.
pub fn focus_ring(ctx: &egui::Context) {
    let id = egui::Id::unique("nim-keyboard-navigation");
    let (tabbed, pointer) = ctx.input(|i| (i.key_pressed(egui::Key::Tab), i.pointer.any_pressed()));
    let mut keyboard = ctx.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    if tabbed {
        keyboard = true;
    } else if pointer {
        keyboard = false;
    }
    ctx.data_mut(|d| d.insert_temp(id, keyboard));
    if !keyboard {
        return;
    }
    let Some(focused) = ctx.memory(|m| m.focused()) else {
        return;
    };
    let Some(response) = ctx.read_response(focused) else {
        return;
    };
    if response.interact_rect.width() <= 0.0 || response.interact_rect.height() <= 0.0 {
        return;
    }
    // Clipped to what is visible of it, so a widget half scrolled out of view
    // does not get a ring drawn over the content around its scroll area.
    ctx.layer_painter(response.layer_id)
        .with_clip_rect(response.interact_rect.expand(5.0))
        .rect_stroke(
            response.rect.expand(2.0),
            CornerRadius::same(theme::RADIUS),
            Stroke::new(2.0, theme::ACCENT_TEXT),
            StrokeKind::Outside,
        );
}

// ---------------------------------------------------------------------------
// Surfaces.
// ---------------------------------------------------------------------------

/// A panel: the standard container for a group of content.
pub fn card() -> Frame {
    Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(theme::RADIUS_LG)
        .inner_margin(Margin::same(16))
}

/// A card's title row: a title, an optional line under it, and anything on the
/// right (actions, a count).
pub fn card_header(ui: &mut Ui, title: &str, subtitle: Option<&str>, right: impl FnOnce(&mut Ui)) {
    card_heading(ui, title, subtitle, right);
    ui.add_space(theme::SPACE_2);
}

/// `card_header` for a card with nothing under it.
pub fn card_heading(ui: &mut Ui, title: &str, subtitle: Option<&str>, right: impl FnOnce(&mut Ui)) {
    ui.horizontal_top(|ui| {
        // Room kept on the right for the actions, so a long line wraps before
        // them; in a narrow card (a side column) the text gets most of it.
        let room = ui.available_width();
        let text_width = (room - 260.0_f32.min(room * 0.3)).max(room.min(200.0));
        let text =
            ui.allocate_ui_with_layout(vec2(text_width, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new(title)
                        .text_style(theme::section_style())
                        .color(theme::TEXT),
                );
                if let Some(subtitle) = subtitle {
                    ui.add(egui::Label::new(muted(subtitle).size(12.5)).wrap());
                }
            });
        // The actions sit level with the title, in a box only as tall as the text:
        // given the whole height of the card they would float to its middle.
        let height = text.response.rect.height().max(theme::CONTROL_HEIGHT);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), height),
            Layout::right_to_left(Align::Min),
            right,
        );
    });
}

/// The top of a page: its title and, if there is any, a line of status, with
/// controls on the right.
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut Ui)) {
    let under = |ui: &mut Ui| {
        ui.add(egui::Label::new(muted(subtitle).size(12.5)).truncate());
    };
    page_header_row(ui, title, (!subtitle.is_empty()).then_some(under), right);
}

/// `page_header` with widgets on the line under the title.
pub fn page_header_with(
    ui: &mut Ui,
    title: &str,
    under: impl FnOnce(&mut Ui),
    right: impl FnOnce(&mut Ui),
) {
    page_header_row(ui, title, Some(under), right);
}

fn page_header_row(
    ui: &mut Ui,
    title: &str,
    under: Option<impl FnOnce(&mut Ui)>,
    right: impl FnOnce(&mut Ui),
) {
    let (row, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::HEADER_HEIGHT),
        Sense::hover(),
    );
    // The controls first: the text takes what they leave, and is cut short
    // rather than run under them.
    let mut controls = ui.new_child(
        UiBuilder::new()
            .max_rect(row)
            .layout(Layout::right_to_left(Align::Center)),
    );
    controls.spacing_mut().item_spacing.x = theme::SPACE_2;
    right(&mut controls);
    let used = controls.min_rect().width();
    let mut text = row;
    text.set_width((row.width() - used - theme::SPACE_4).max(80.0));
    let mut text = ui.new_child(UiBuilder::new().max_rect(text).layout(if under.is_some() {
        Layout::top_down(Align::Min)
    } else {
        // Alone, the title sits level with the controls.
        Layout::left_to_right(Align::Center)
    }));
    text.spacing_mut().item_spacing.y = 1.0;
    text.add(
        egui::Label::new(
            RichText::new(title)
                .text_style(theme::title_style())
                .color(theme::TEXT),
        )
        .truncate(),
    );
    if let Some(under) = under {
        text.horizontal(|ui| {
            ui.set_min_height(18.0);
            under(ui);
        });
    }
}

/// Small label over a group, for table headings and form groups.
pub fn eyebrow(text: &str) -> RichText {
    RichText::new(text)
        .text_style(theme::eyebrow_style())
        .color(theme::TEXT_MUTED)
}

/// A form field's label.
pub fn field_label(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(theme::semibold(12.5))
            .color(theme::TEXT_BODY),
    );
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(theme::TEXT_MUTED)
}

pub fn strong(text: impl Into<String>) -> RichText {
    RichText::new(text)
        .font(theme::semibold(13.0))
        .color(theme::TEXT)
}

/// A thin horizontal rule in the border colour.
pub fn divider(ui: &mut Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        Stroke::new(1.0, theme::BORDER),
    );
}

// ---------------------------------------------------------------------------
// Status.
// ---------------------------------------------------------------------------

/// Draws the mark of a state at `centre`: a small screen, NIM's own sign for an
/// instance. Every tone has its own shape, so a state reads without its colour:
/// a lit screen (well), an empty one (off), one filling up (on its way), a
/// triangle (needs a look) and a crossed disc (failed). `phase` runs from 0 to 1
/// while the state is on its way.
pub fn paint_mark(painter: &egui::Painter, centre: Pos2, tone: Tone, phase: Option<f32>) {
    let colour = tone.colour();
    let screen = Rect::from_center_size(centre, vec2(11.0, 8.0));
    match tone {
        Tone::Warning => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    centre + vec2(0.0, -5.0),
                    centre + vec2(5.5, 4.5),
                    centre + vec2(-5.5, 4.5),
                ],
                if phase.is_some() {
                    tint(colour, 70)
                } else {
                    colour
                },
                Stroke::new(1.0, colour),
            ));
        }
        Tone::Danger => {
            painter.circle_filled(centre, 5.0, colour);
            let stroke = Stroke::new(1.4, theme::RAIL);
            painter.line_segment([centre + vec2(-1.9, -1.9), centre + vec2(1.9, 1.9)], stroke);
            painter.line_segment([centre + vec2(1.9, -1.9), centre + vec2(-1.9, 1.9)], stroke);
        }
        Tone::Success => {
            painter.rect_filled(screen, 2, colour);
        }
        Tone::Neutral | Tone::Accent | Tone::Info => {
            painter.rect_stroke(screen, 2, Stroke::new(1.3, colour), StrokeKind::Inside);
        }
    }
    if let Some(phase) = phase
        && tone != Tone::Warning
    {
        let inner = screen.shrink(2.5);
        let mut fill = inner;
        fill.set_width(inner.width() * phase);
        painter.rect_filled(fill, 0, colour);
    }
}

/// Where a state on its way is in its cycle, and the repaint that moves it on.
pub fn phase(ctx: &egui::Context) -> f32 {
    ctx.request_repaint_after(std::time::Duration::from_millis(80));
    ((ctx.input(|i| i.time) % 1.4) / 1.4) as f32
}

/// A state in words, after its mark. `pulse`: on its way somewhere
/// (connecting, installing).
pub fn status(ui: &mut Ui, text: &str, tone: Tone, pulse: bool) -> Response {
    let colour = if tone == Tone::Neutral || tone == Tone::Success {
        theme::TEXT_BODY
    } else {
        tone.colour()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::semibold(12.5), colour);
    let size = vec2(galley.size().x + 18.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let phase = pulse.then(|| phase(ui.ctx()));
    paint_mark(
        ui.painter(),
        pos2(rect.left() + 6.0, rect.center().y),
        tone,
        phase,
    );
    ui.painter().galley(
        pos2(rect.left() + 18.0, rect.center().y - galley.size().y / 2.0),
        galley,
        colour,
    );
    response
}

/// A small tag: a fact about what it stands beside.
pub fn badge(ui: &mut Ui, text: &str, tone: Tone) -> Response {
    let colour = if tone == Tone::Neutral {
        theme::TEXT_BODY
    } else {
        tone.colour()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::semibold(11.5), colour);
    let size = vec2(galley.size().x + 14.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let fill = if tone == Tone::Neutral {
        theme::SURFACE_2
    } else {
        tint(colour, 28)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, theme::RADIUS_SM, fill);
    painter.galley(
        pos2(rect.left() + 7.0, rect.center().y - galley.size().y / 2.0),
        galley,
        colour,
    );
    response
}

/// A state's mark alone, for compact status.
pub fn dot(ui: &mut Ui, tone: Tone) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    paint_mark(ui.painter(), rect.center(), tone, None);
    response
}

/// The icon that goes with a tone, everywhere a tone gets one: callouts, toasts.
pub fn tone_icon(tone: Tone) -> Icon {
    match tone {
        Tone::Success => Icon::Check,
        Tone::Warning => Icon::Warning,
        Tone::Danger => Icon::Error,
        Tone::Info | Tone::Accent | Tone::Neutral => Icon::Info,
    }
}

/// A banner for something that needs attention: an icon, a title and its body.
pub fn callout(ui: &mut Ui, tone: Tone, title: &str, body: impl FnOnce(&mut Ui)) {
    let colour = tone.colour();
    Frame::new()
        .fill(tint(colour, 16))
        .stroke(Stroke::new(1.0, tint(colour, 60)))
        .corner_radius(theme::RADIUS)
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let glyph = tone_icon(tone);
                icon(ui, glyph, 16.0, colour);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.label(
                        RichText::new(title)
                            .font(theme::semibold(13.0))
                            .color(theme::TEXT),
                    );
                    body(ui);
                });
            });
        });
}

// ---------------------------------------------------------------------------
// Figures.
// ---------------------------------------------------------------------------

/// A figure: its label, a large value, and a line of context.
pub fn stat(ui: &mut Ui, width: f32, label: &str, value: &str, note: &str, tone: Tone) {
    ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(egui::Label::new(eyebrow(label)).truncate());
        let colour = match tone {
            Tone::Neutral | Tone::Success => theme::TEXT,
            other => other.colour(),
        };
        let mut figure = RichText::new(value)
            .text_style(theme::figure_style())
            .color(colour);
        if width < 100.0 {
            figure = figure.font(theme::semibold(17.0));
        }
        ui.add(egui::Label::new(figure).truncate());
        ui.add(egui::Label::new(muted(note).size(12.0)).truncate());
    });
}

/// The colour a meter takes at `fraction` full.
pub fn load_tone(fraction: f32) -> Tone {
    if fraction >= 0.9 {
        Tone::Danger
    } else if fraction >= 0.75 {
        Tone::Warning
    } else {
        Tone::Neutral
    }
}

/// Height of a `meter`.
pub const METER_HEIGHT: f32 = 28.0;

/// A labelled meter: the name and value above, a slim bar below. The bar takes a
/// colour only when it is nearly full.
pub fn meter(ui: &mut Ui, width: f32, label: &str, value: &str, fraction: Option<f32>) -> Response {
    ui.allocate_ui_with_layout(
        vec2(width, METER_HEIGHT),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.spacing_mut().interact_size.y = 18.0;
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(value)
                                .font(theme::semibold(12.5))
                                .color(theme::TEXT),
                        )
                        .truncate(),
                    );
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(muted(label).size(12.0)).truncate());
                    });
                });
            });
            let (rect, _) = ui.allocate_exact_size(vec2(width, 4.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 2, theme::SURFACE_3);
            if let Some(fraction) = fraction {
                // Set at once, not eased: a new reading comes every second, and easing
                // to it would redraw the whole window at the display's rate meanwhile.
                let fraction = fraction.clamp(0.0, 1.0);
                if fraction > 0.0 {
                    let mut fill = rect;
                    fill.set_width((rect.width() * fraction).max(4.0));
                    let tone = load_tone(fraction);
                    painter.rect_filled(
                        fill,
                        2,
                        if tone == Tone::Neutral {
                            theme::TEXT_BODY
                        } else {
                            tone.colour()
                        },
                    );
                }
            }
        },
    )
    .response
}

// ---------------------------------------------------------------------------
// Empty and loading states.
// ---------------------------------------------------------------------------

/// A centred message for a view with nothing in it, with room for actions.
pub fn empty_state(
    ui: &mut Ui,
    glyph: Icon,
    title: &str,
    body: &str,
    actions: impl FnOnce(&mut Ui),
) {
    ui.vertical_centered(|ui| {
        ui.add_space(theme::SPACE_6);
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, theme::RADIUS_LG, theme::SURFACE_2);
        ui.painter().rect_stroke(
            rect,
            theme::RADIUS_LG,
            Stroke::new(1.0, theme::BORDER),
            StrokeKind::Inside,
        );
        paint_icon(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(22.0)),
            glyph,
            theme::TEXT_MUTED,
        );
        ui.add_space(theme::SPACE_3);
        ui.label(
            RichText::new(title)
                .text_style(theme::section_style())
                .color(theme::TEXT),
        );
        if !body.is_empty() {
            ui.add_space(2.0);
            ui.label(muted(body));
        }
        ui.add_space(theme::SPACE_3);
        actions(ui);
        ui.add_space(theme::SPACE_5);
    });
}

/// `loading` in the middle of an empty view.
pub fn loading_centred(ui: &mut Ui, text: &str) {
    ui.vertical_centered(|ui| {
        ui.spinner();
        ui.add_space(theme::SPACE_2);
        ui.label(muted(text));
    });
}

/// A spinner with a line of text.
pub fn loading(ui: &mut Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(muted(text));
    });
}

// ---------------------------------------------------------------------------
// Tables.
// ---------------------------------------------------------------------------

/// Column widths for a table `total` points wide: fixed widths stay, and the
/// rest is shared among the flexible columns in proportion to their weight.
pub fn columns(total: f32, spec: &[Column]) -> Vec<f32> {
    let fixed: f32 = spec
        .iter()
        .map(|c| match c {
            Column::Fixed(w) => *w,
            Column::Flex { min, .. } => *min,
        })
        .sum();
    let weights: f32 = spec
        .iter()
        .map(|c| match c {
            Column::Flex { weight, .. } => *weight,
            Column::Fixed(_) => 0.0,
        })
        .sum();
    let spare = (total - fixed).max(0.0);
    // Narrower than the columns' least widths: shrink every column alike so
    // the table still fits (cells clip what no longer fits) rather than
    // running off the window's edge.
    let scale = if fixed > total && total > 0.0 {
        total / fixed
    } else {
        1.0
    };
    spec.iter()
        .map(|c| match c {
            Column::Fixed(w) => *w * scale,
            Column::Flex { min, weight } => {
                (min + spare * weight / weights.max(f32::EPSILON)) * scale
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub enum Column {
    Fixed(f32),
    Flex { min: f32, weight: f32 },
}

/// Horizontal padding inside table cells.
pub const CELL_PAD: f32 = 12.0;

/// Splits `row` into cells `widths` wide.
pub fn cells(row: Rect, widths: &[f32]) -> Vec<Rect> {
    let mut x = row.left();
    widths
        .iter()
        .map(|w| {
            let cell = Rect::from_min_max(pos2(x, row.top()), pos2(x + w, row.bottom()));
            x += w;
            cell.shrink2(vec2(CELL_PAD, 0.0))
        })
        .collect()
}

/// A table's heading row.
pub fn table_header(ui: &mut Ui, widths: &[f32], headings: &[&str]) {
    let width = widths.iter().sum::<f32>();
    let (row, _) = ui.allocate_exact_size(vec2(width, 32.0), Sense::hover());
    let painter = ui.painter();
    painter.hline(row.x_range(), row.bottom(), Stroke::new(1.0, theme::BORDER));
    header_text(painter, row, widths, headings);
}

/// A table header's headings across `row`, one per column of `widths`.
pub fn header_text(painter: &egui::Painter, row: Rect, widths: &[f32], headings: &[&str]) {
    for (cell, heading) in cells(row, widths).into_iter().zip(headings) {
        painter.text(
            pos2(cell.left(), cell.center().y),
            Align2::LEFT_CENTER,
            *heading,
            theme::semibold(11.5),
            theme::TEXT_MUTED,
        );
    }
}

/// Allocates one table row `height` tall, highlighted while hovered, with a
/// line under it unless it is the `last`. Returns the row's response and its cells.
pub fn table_row(ui: &mut Ui, widths: &[f32], height: f32, last: bool) -> (Response, Vec<Rect>) {
    let width = widths.iter().sum::<f32>();
    let (row, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let hovered = ui.rect_contains_pointer(row);
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(row, 0, theme::tint(theme::SURFACE_3, 120));
    }
    if !last {
        painter.hline(
            row.x_range(),
            row.bottom() - 0.5,
            Stroke::new(1.0, theme::BORDER),
        );
    }
    (response, cells(row, widths))
}

/// Lays out widgets inside a table cell, left to right and centred vertically.
pub fn in_cell<R>(ui: &mut Ui, cell: Rect, add: impl FnOnce(&mut Ui) -> R) -> R {
    in_cell_with(ui, cell, Layout::left_to_right(Align::Center), add)
}

/// Lays out a stack `height` tall (two lines, say), centred vertically in a cell.
pub fn in_cell_stack<R>(
    ui: &mut Ui,
    cell: Rect,
    height: f32,
    align: Align,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let top = cell.center().y - height / 2.0;
    let stack = Rect::from_min_max(pos2(cell.left(), top), pos2(cell.right(), top + height));
    in_cell_with(ui, stack, Layout::top_down(align), |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        add(ui)
    })
}

pub fn in_cell_with<R>(
    ui: &mut Ui,
    cell: Rect,
    layout: Layout,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let mut child = ui.new_child(UiBuilder::new().max_rect(cell).layout(layout));
    child.set_clip_rect(cell.expand2(vec2(CELL_PAD, 0.0)).intersect(ui.clip_rect()));
    add(&mut child)
}

/// A drop-down with the same chevron as the menu buttons.
pub fn combo(id: impl std::hash::Hash + std::fmt::Debug) -> egui::ComboBox<'static> {
    egui::ComboBox::from_id_salt(id).icon(|ui, rect, visuals, _open| {
        paint_icon(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(11.0)),
            Icon::ChevronDown,
            visuals.fg_stroke.color,
        );
    })
}

/// Something that was checked: its mark, its name with what was found beside it,
/// and a note under them. `right` gets `room` points at the end, for a button.
pub fn check_row(
    ui: &mut Ui,
    tone: Tone,
    title: &str,
    value: &str,
    note: &str,
    room: f32,
    right: impl FnOnce(&mut Ui),
) {
    const LINE: f32 = 20.0;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
        let (rect, _) = ui.allocate_exact_size(vec2(18.0, LINE), Sense::hover());
        if tone == Tone::Success {
            paint_icon(
                ui.painter(),
                Rect::from_center_size(rect.center(), Vec2::splat(13.0)),
                Icon::Check,
                theme::SUCCESS,
            );
        } else {
            paint_mark(ui.painter(), rect.center(), tone, None);
        }
        let width = ui.available_width() - room;
        ui.allocate_ui_with_layout(vec2(width, LINE), Layout::top_down(Align::Min), |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.spacing_mut().interact_size.y = LINE;
            ui.horizontal_wrapped(|ui| {
                ui.label(strong(title));
                if !value.is_empty() {
                    ui.label(RichText::new(value).color(theme::TEXT_BODY));
                }
            });
            if !note.is_empty() {
                ui.add(egui::Label::new(muted(note).size(12.5)).wrap());
            }
        });
        if room > 0.0 {
            ui.with_layout(Layout::right_to_left(Align::Min), right);
        }
    });
}

/// A labelled drop-down: the label inside the control, muted, then the value.
pub fn select<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: &str,
    label: &str,
    value: &mut T,
    choices: impl IntoIterator<Item = T>,
    name: impl Fn(T) -> String,
) -> Response {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::TextStyle::Button.resolve(ui.style());
    job.append(
        &format!("{label}  "),
        0.0,
        egui::TextFormat::simple(font.clone(), theme::TEXT_MUTED),
    );
    job.append(
        &name(*value),
        0.0,
        egui::TextFormat::simple(font, theme::TEXT),
    );
    combo(id)
        .selected_text(job)
        .height(320.0)
        .show_ui(ui, |ui| {
            for choice in choices {
                ui.selectable_value(value, choice, name(choice));
            }
        })
        .response
}

// ---------------------------------------------------------------------------
// Controls and small drawing helpers the pages share.
// ---------------------------------------------------------------------------

pub fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A compact text button in the accent colour, for actions inside a cell.
pub fn small_link(ui: &mut Ui, enabled: bool, text: &str) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(
            RichText::new(text)
                .font(theme::semibold(12.5))
                .color(theme::ACCENT_TEXT),
        )
        .frame(false),
    )
}

/// Paints over the top corners of a picture drawn square inside a rounded card, so
/// the card's corners stay round. `colour` is what is behind the card.
pub fn round_top_corners(painter: &egui::Painter, rect: Rect, radius: f32, colour: Color32) {
    round_corners(painter, rect, radius, colour, false);
}

/// `round_top_corners`, and the bottom ones too when `all`.
pub fn round_corners(painter: &egui::Painter, rect: Rect, radius: f32, colour: Color32, all: bool) {
    use std::f32::consts::{FRAC_PI_2, PI};
    const STEPS: usize = 8;
    let corners = [
        (rect.left_top(), vec2(radius, radius), PI),
        (rect.right_top(), vec2(-radius, radius), 1.5 * PI),
        (rect.right_bottom(), vec2(-radius, -radius), 0.0),
        (rect.left_bottom(), vec2(radius, -radius), 0.5 * PI),
    ];
    // From a point outside the corner, so nothing of a picture that ends on a
    // whole pixel just past the card is left along its edges.
    const PAST: f32 = 1.0;
    for (corner, inwards, from) in corners.into_iter().take(if all { 4 } else { 2 }) {
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(corner - inwards / radius * PAST, colour);
        let at = |step: usize, radius: f32| {
            let a = from + step as f32 / STEPS as f32 * FRAC_PI_2;
            corner + inwards + vec2(a.cos(), a.sin()) * radius
        };
        mesh.colored_vertex(at(0, radius + PAST), colour);
        for i in 0..=STEPS {
            mesh.colored_vertex(at(i, radius), colour);
        }
        mesh.colored_vertex(at(STEPS, radius + PAST), colour);
        for i in 0..STEPS as u32 + 2 {
            mesh.add_triangle(0, i + 1, i + 2);
        }
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// A soft shadow under something lifted off the page.
pub fn lifted(painter: &egui::Painter, rect: Rect, radius: u8) {
    painter.add(
        egui::epaint::Shadow {
            offset: [0, 12],
            blur: 32,
            spread: 0,
            color: Color32::from_black_alpha(160),
        }
        .as_shape(rect, radius),
    );
}

/// The square that shows where a dragged preview or row will go.
pub fn drop_square(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, theme::RADIUS_LG, tint(theme::ACCENT, 28));
    painter.rect_stroke(
        rect,
        theme::RADIUS_LG,
        Stroke::new(1.5, tint(theme::ACCENT, 200)),
        StrokeKind::Inside,
    );
}

pub fn lerp_colour(from: Color32, to: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    Color32::from_rgb(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
    )
}

/// The ⋯ button and its menu.
pub fn more_menu(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
        w.inactive.bg_stroke = Stroke::NONE;
        ui.menu_button(icon_atom(Icon::More, 16.0), |ui| {
            ui.set_min_width(200.0);
            add_contents(ui);
        });
    });
}

/// A switch, for settings that are on or off.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> egui::Response {
    let size = vec2(36.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, ""));
    let t = ui.ctx().animate_bool_with_time(response.id, *on, 0.12);
    let painter = ui.painter();
    let track = lerp_colour(theme::SURFACE_3, theme::ACCENT, t);
    painter.rect_filled(rect, 10, track);
    if !*on {
        painter.rect_stroke(
            rect,
            10,
            Stroke::new(1.0, theme::BORDER_STRONG),
            StrokeKind::Inside,
        );
    }
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), t);
    painter.circle_filled(pos2(x, rect.center().y), 7.0, Color32::WHITE);
    if response.hovered() {
        painter.rect_stroke(
            rect,
            10,
            Stroke::new(1.0, theme::tint(Color32::WHITE, 40)),
            StrokeKind::Outside,
        );
    }
    response
}

/// A setting: its name on the left, its control on the right. `help` shows when
/// the name is pointed at.
///
/// `room` is what the control needs; the text gets the rest, up to a width that
/// still reads well. `note` stands beside the label.
pub fn setting_row(
    ui: &mut Ui,
    label: &str,
    note: Option<(&str, Tone)>,
    help: &str,
    room: f32,
    control: impl FnOnce(&mut Ui),
) {
    setting(ui, label, note, (help, false), room, control);
}

/// `setting_row` with `help` always in view, for a choice that must not be made
/// without reading it.
pub fn setting_row_explained(
    ui: &mut Ui,
    label: &str,
    note: Option<(&str, Tone)>,
    help: &str,
    room: f32,
    control: impl FnOnce(&mut Ui),
) {
    setting(ui, label, note, (help, true), room, control);
}

fn setting(
    ui: &mut Ui,
    label: &str,
    note: Option<(&str, Tone)>,
    (help, in_view): (&str, bool),
    room: f32,
    control: impl FnOnce(&mut Ui),
) {
    // A line between settings, not over the first of a panel.
    if ui.min_rect().height() > 0.0 {
        divider(ui);
        ui.add_space(theme::SPACE_2);
    }
    ui.horizontal(|ui| {
        let text_width = (ui.available_width() - room - theme::SPACE_5).min(560.0);
        ui.allocate_ui_with_layout(vec2(text_width, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(text_width);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.set_min_height(20.0);
                let name = ui.label(strong(label));
                if !help.is_empty() && !in_view {
                    name.on_hover_text(help);
                }
                if let Some((note, tone)) = note {
                    badge(ui, note, tone);
                }
            });
            if in_view && !help.is_empty() {
                ui.add(egui::Label::new(muted(help).size(12.5)).wrap());
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            control(ui);
        });
    });
    ui.add_space(theme::SPACE_2);
}

/// One notice in the corner, with an accent bar in its tone.
pub fn toast(ui: &mut Ui, tone: Tone, dismiss: Option<&mut bool>, body: impl FnOnce(&mut Ui)) {
    let response = Frame::new()
        .fill(theme::SURFACE_2)
        .stroke(Stroke::new(1.0, theme::BORDER_STRONG))
        .corner_radius(theme::RADIUS)
        .shadow(ui.visuals().popup_shadow)
        .inner_margin(Margin {
            left: 16,
            right: 10,
            top: 10,
            bottom: 10,
        })
        .show(ui, |ui| {
            ui.set_width(380.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                ui.allocate_ui_with_layout(
                    vec2(330.0, theme::CONTROL_HEIGHT),
                    Layout::left_to_right(Align::Center).with_main_wrap(false),
                    body,
                );
                if let Some(dismiss) = dismiss {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if icon_button(ui, Icon::Close, "Dismiss").clicked() {
                            *dismiss = true;
                        }
                    });
                }
            });
        })
        .response;
    let bar = Rect::from_min_size(
        response.rect.min + vec2(5.0, 10.0),
        vec2(3.0, response.rect.height() - 20.0),
    );
    ui.painter().rect_filled(bar, 2, tone.colour());
}

/// The most characters a search can have.
const MAX_SEARCH_CHARS: usize = 200;

/// The one search field: a magnifier on the left and, once something is
/// typed, a × on the right that clears it.
pub fn search_box(ui: &mut Ui, text: &mut String, hint: &str, width: f32) -> egui::Response {
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .char_limit(MAX_SEARCH_CHARS)
            .hint_text(RichText::new(hint).color(theme::TEXT_MUTED))
            .desired_width(width)
            .margin(Margin {
                left: 30,
                right: 28,
                top: 6,
                bottom: 6,
            }),
    );
    paint_icon(
        ui.painter(),
        Rect::from_center_size(
            pos2(response.rect.left() + 16.0, response.rect.center().y),
            vec2(13.0, 13.0),
        ),
        Icon::Search,
        theme::TEXT_MUTED,
    );
    if !text.is_empty() {
        let clear = Rect::from_center_size(
            pos2(response.rect.right() - 15.0, response.rect.center().y),
            vec2(20.0, 20.0),
        );
        let x = ui
            .interact(clear, response.id.with("clear"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Clear the search");
        let colour = if x.hovered() {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        paint_icon(ui.painter(), clear.shrink(4.0), Icon::Close, colour);
        if x.clicked() {
            text.clear();
            response.request_focus();
        }
    }
    response
}

/// A row of choices of which one is on, in one control: a page's views, or a
/// filter with a few values.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    value: &mut T,
    choices: &[(T, &str, &str)],
) -> bool {
    let font = theme::semibold(12.5);
    let mut changed = false;
    let galleys: Vec<_> = choices
        .iter()
        .map(|(_, label, _)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), theme::TEXT)
        })
        .collect();
    let width: f32 = galleys.iter().map(|g| g.size().x + 24.0).sum::<f32>() + 4.0;
    let (rect, whole) = ui.allocate_exact_size(vec2(width, theme::CONTROL_HEIGHT), Sense::hover());
    ui.painter().rect(
        rect,
        theme::RADIUS_SM,
        theme::WELL,
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
    let mut x = rect.left() + 2.0;
    for ((choice, label, hint), galley) in choices.iter().zip(galleys) {
        let size = vec2(galley.size().x + 24.0, rect.height() - 4.0);
        let at = Rect::from_min_size(pos2(x, rect.top() + 2.0), size);
        x += size.x;
        let response = ui
            .interact(at, whole.id.with(*label), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = *choice == *value;
        response
            .widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *label));
        let lit = ui.ctx().animate_bool_with_time(response.id, on, 0.1);
        if lit > 0.0 {
            ui.painter()
                .rect_filled(at, 4, theme::SURFACE_3.gamma_multiply(lit));
        }
        let colour = if on || response.hovered() {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        ui.painter().galley_with_override_text_color(
            at.center() - galley.size() / 2.0,
            galley,
            colour,
        );
        let clicked = response.clicked();
        if !hint.is_empty() {
            response.on_hover_text(*hint);
        }
        if clicked && !on {
            *value = *choice;
            changed = true;
        }
    }
    changed
}

/// Whether `label` fits whole in a `nav_row` that keeps `trailing` points on its
/// right, selected (and so bolder) or not.
pub fn nav_fits(ui: &Ui, label: &str, trailing: f32) -> bool {
    let text = ui
        .painter()
        .layout_no_wrap(label.to_owned(), theme::semibold(13.0), theme::TEXT);
    text.size().x <= ui.available_width() - NAV_TEXT - 8.0 - trailing
}

/// Where the text of a `nav_row` starts.
const NAV_TEXT: f32 = 34.0;

/// Height of a `nav_row`.
pub const NAV_ROW: f32 = 32.0;

/// A row of a list that picks what is shown beside it (the sidebar, the Settings
/// categories): the chosen one is raised, with the accent on its edge. `lead`
/// draws what comes before the label, around the point it is given; what comes
/// after it on the right is the caller's, in the room the label leaves.
pub fn nav_row(
    ui: &mut Ui,
    selected: bool,
    label: &str,
    lead: impl FnOnce(&egui::Painter, Pos2, Color32),
    trailing: f32,
    sense: Sense,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), NAV_ROW), sense);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let hover = ui.ctx().animate_bool_with_time(
        response.id.with("hover"),
        response.hovered() && !selected,
        0.1,
    );
    let lit = ui
        .ctx()
        .animate_bool_with_time(response.id.with("lit"), selected, 0.12);
    let painter = ui.painter();
    if hover > 0.0 {
        painter.rect_filled(rect, theme::RADIUS_SM, theme::SURFACE.gamma_multiply(hover));
    }
    if lit > 0.0 {
        painter.rect_filled(rect, theme::RADIUS_SM, theme::SURFACE_2.gamma_multiply(lit));
        let edge = Rect::from_center_size(
            pos2(rect.left() + 1.5, rect.center().y),
            vec2(3.0, 16.0 * lit),
        );
        painter.rect_filled(edge, 1, theme::ACCENT_TEXT);
    }
    let colour = if selected || response.hovered() {
        theme::TEXT
    } else {
        theme::TEXT_BODY
    };
    lead(
        painter,
        pos2(rect.left() + 19.0, rect.center().y),
        if selected {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
    let left = rect.left() + NAV_TEXT;
    let font = if selected {
        theme::semibold(13.0)
    } else {
        egui::FontId::proportional(13.0)
    };
    let text = one_line(
        ui,
        label,
        font,
        colour,
        rect.right() - left - 8.0 - trailing,
    );
    ui.painter().galley(
        pos2(left, rect.center().y - text.size().y / 2.0),
        text,
        colour,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A menu's item: its icon and words, red when it ends or removes something.
pub fn menu_item(ui: &mut Ui, enabled: bool, icon: Icon, text: &str, danger: bool) -> Response {
    let label = if danger {
        RichText::new(text).color(theme::DANGER)
    } else {
        RichText::new(text)
    };
    ui.add_enabled(enabled, egui::Button::new((icon_atom(icon, 14.0), label)))
}

/// A named fact in a panel: the name on the left, what it is on the right.
pub fn fact(ui: &mut Ui, name: &str, value: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(24.0);
        ui.label(muted(name));
        ui.with_layout(Layout::right_to_left(Align::Center), value);
    });
}

/// `12,345`.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Lays `text` out on one line, cut with … to `width`.
pub fn one_line(
    ui: &Ui,
    text: &str,
    font: egui::FontId,
    colour: Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let first = text.lines().next().unwrap_or("");
    let mut job = egui::text::LayoutJob::simple_singleline(first.to_owned(), font, colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    ui.fonts_mut(|f| f.layout_job(job))
}
