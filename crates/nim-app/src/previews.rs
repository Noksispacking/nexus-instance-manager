//! A live preview's card, and moving previews and rows about by dragging them.

use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Stroke, StrokeKind, pos2, vec2};

use crate::kit::{self, Icon, Tone};
use crate::status;
use crate::{Shown, UV, gpu, order, pixel_rect, preview_size, theme};
use nim_core::protocol::{InstanceStatus, LinkStatus};

/// Height of a live preview's caption, under its picture.
pub(crate) const CAPTION: f32 = 34.0;

/// One live preview in the grid: the picture, a caption with its status, and a
/// highlight while hovered.
pub(crate) struct PreviewCard<'a> {
    pub name: &'a str,
    pub instance: Option<&'a InstanceStatus>,
    /// How old the picture is, when it is old.
    pub stale: Option<String>,
    pub gpu: Option<&'a gpu::Screen>,
    pub picture: Option<&'a Shown>,
    /// Previews are hidden: the picture is drawn blurred.
    pub hidden: bool,
}

impl PreviewCard<'_> {
    /// Draws the card at `rect`; `hover` from 0 to 1 lifts it and shows "Open".
    pub fn paint(&self, painter: &egui::Painter, rect: Rect, hover: f32, ppp: f32) {
        let preview = Rect::from_min_size(rect.min, vec2(rect.width(), rect.height() - CAPTION));
        if hover > 0.0 {
            painter.add(
                egui::epaint::Shadow {
                    offset: [0, 6],
                    blur: 20,
                    spread: 0,
                    color: Color32::from_black_alpha((110.0 * hover) as u8),
                }
                .as_shape(rect, theme::RADIUS_LG),
            );
        }
        painter.rect_filled(rect, theme::RADIUS_LG, theme::SURFACE);
        self.picture(painter, preview, ppp);
        kit::round_top_corners(painter, preview, f32::from(theme::RADIUS_LG), theme::CANVAS);

        // Caption: the state's mark, the name, and the resolution or the
        // picture's age.
        let caption = Rect::from_min_max(pos2(rect.left(), preview.bottom()), rect.max);
        let mut x = caption.left() + 12.0;
        let (state, resolution) = match self.instance {
            Some(i) => (Some(status::state(i)), i.resolution.label()),
            None => (None, String::new()),
        };
        kit::paint_mark(
            painter,
            pos2(x + 5.5, caption.center().y),
            state.as_ref().map_or(Tone::Neutral, |s| s.tone),
            state.as_ref().filter(|s| s.moving).map(|_| 0.5),
        );
        x += 20.0;
        // On the right, what is wrong comes first: a state that is not simply on,
        // then an old picture; else the resolution.
        let (meta, colour) = match (&self.stale, state) {
            (_, Some(state)) if state.tone != Tone::Success => (state.label, state.tone.colour()),
            (Some(age), _) => (format!("Picture from {age}"), theme::WARNING),
            (None, _) => (resolution, theme::TEXT_MUTED),
        };
        let wrong = colour != theme::TEXT_MUTED;
        let meta = painter.layout_no_wrap(meta, egui::FontId::proportional(12.0), colour);
        // "name @ account" when Roblox is signed in there and it fits; else the
        // name, and then the resolution gives way before the name does.
        let room = caption.right() - 12.0 - x;
        let beside = room - meta.size().x - 12.0;
        let name = |text: String| painter.layout_no_wrap(text, theme::semibold(13.0), theme::TEXT);
        let full = name(
            self.instance
                .map_or_else(|| self.name.to_owned(), status::label),
        );
        let (name, with_meta) = if full.size().x <= beside {
            (full, true)
        } else if full.size().x <= room && !wrong {
            (full, false)
        } else {
            let short = name(self.name.to_owned());
            // Its mark still tells what is wrong where the word has no room.
            let fits = short.size().x <= beside;
            (short, fits)
        };
        painter.galley(
            pos2(x, caption.center().y - name.size().y / 2.0),
            name,
            theme::TEXT,
        );
        if with_meta {
            painter.galley(
                pos2(
                    caption.right() - 12.0 - meta.size().x,
                    caption.center().y - meta.size().y / 2.0,
                ),
                meta,
                colour,
            );
        }

        // The border brightens while hovered, and the way in shows.
        painter.rect_stroke(
            rect,
            theme::RADIUS_LG,
            Stroke::new(
                1.0,
                kit::lerp_colour(theme::BORDER, theme::TEXT_FAINT, hover),
            ),
            StrokeKind::Inside,
        );
        if hover > 0.0 {
            open_chip(painter, preview, hover);
        }
    }

    /// The picture alone, filling `preview`, or why there is none.
    pub fn picture(&self, painter: &egui::Painter, preview: Rect, ppp: f32) {
        painter.rect_filled(
            preview,
            CornerRadius {
                nw: theme::RADIUS_LG,
                ne: theme::RADIUS_LG,
                sw: 0,
                se: 0,
            },
            theme::WELL,
        );
        // Previews are made at the cell's size, so this fills it 1:1; one made for
        // another size is stretched until the next.
        // A screen of an unusual shape leaves some of the cell free.
        let cell = (preview.size() * ppp).round();
        let screen = match self.gpu {
            Some(gpu) => gpu
                .shown(self.name)
                .map(|f| vec2(f.width as f32, f.height as f32)),
            None => self.picture.map(|p| p.screen),
        };
        let area = pixel_rect(
            preview,
            screen.map_or(cell, |screen| preview_size(screen, cell)),
            ppp,
        );
        let texture = self.picture.and_then(|shown| {
            if self.hidden {
                shown.blurred.as_ref()
            } else {
                Some(&shown.texture)
            }
        });
        let drawn = match (self.gpu, texture) {
            (Some(gpu), _) => {
                gpu.paint(self.name, painter, area, self.hidden);
                true
            }
            (None, Some(texture)) => {
                painter.image(texture.id(), area, UV, Color32::WHITE);
                true
            }
            (None, None) => false,
        };
        if self.hidden {
            // A label on the blur, so it does not look like a fault.
            let galley = painter.layout_no_wrap(
                "Preview hidden".to_owned(),
                theme::semibold(12.0),
                Color32::from_white_alpha(220),
            );
            let label =
                Rect::from_center_size(preview.center(), vec2(galley.size().x + 24.0, 26.0));
            painter.rect_filled(label, theme::RADIUS_SM, Color32::from_black_alpha(120));
            painter.galley(
                label.center() - galley.size() / 2.0,
                galley,
                Color32::from_white_alpha(220),
            );
        } else if !drawn {
            painter.text(
                preview.center(),
                Align2::CENTER_CENTER,
                match self.instance.map(|i| &i.link) {
                    Some(LinkStatus::Held { .. }) => "Reconnect to see it",
                    _ => "Waiting for a picture…",
                },
                egui::FontId::proportional(13.0),
                theme::TEXT_MUTED,
            );
        }
    }
}

/// "Open" on the picture's top right, `hover` from 0 to 1.
pub(crate) fn open_chip(painter: &egui::Painter, preview: Rect, hover: f32) {
    let galley = painter.layout_no_wrap("Open".to_owned(), theme::semibold(12.0), Color32::WHITE);
    let size = vec2(galley.size().x + 36.0, 26.0);
    let chip = Rect::from_min_size(
        pos2(preview.right() - size.x - 10.0, preview.top() + 10.0),
        size,
    );
    let alpha = (hover * 255.0) as u8;
    painter.rect_filled(
        chip,
        theme::RADIUS_SM,
        Color32::from_black_alpha((170.0 * hover) as u8),
    );
    kit::paint_icon(
        painter,
        Rect::from_center_size(pos2(chip.left() + 15.0, chip.center().y), vec2(12.0, 12.0)),
        Icon::Open,
        Color32::from_white_alpha(alpha),
    );
    painter.galley(
        pos2(chip.left() + 26.0, chip.center().y - galley.size().y / 2.0),
        galley,
        Color32::from_white_alpha(alpha),
    );
}

/// A preview or row being dragged to a new place among the others shown, or
/// just let go: which one, and the slot it would land in (the slot nearest the
/// pointer). While it is carried the others slide along to make room there.
pub(crate) struct Sorting {
    /// The carried item's index and its landing slot.
    carried: Option<(usize, usize)>,
    /// Still held: `false` on the frame it is let go.
    held: bool,
    /// Whether things slide into place, during a drag and just after it; at
    /// other times (a page turned, the window resized) they jump.
    pub animate: bool,
}

impl Sorting {
    /// `dragging` is the index of the item being carried, `dropped` that of one
    /// let go this frame, among `slots`.
    pub fn new(
        ctx: &egui::Context,
        slots: &[Rect],
        dragging: Option<usize>,
        dropped: Option<usize>,
    ) -> Self {
        let carried = dragging.or(dropped).and_then(|from| {
            let pointer = ctx.pointer_latest_pos()?;
            Some((from, order::nearest(slots, pointer)?))
        });
        let settle = egui::Id::unique("reorder settle");
        let now = ctx.input(|i| i.time);
        if carried.is_some() {
            ctx.data_mut(|d| d.insert_temp(settle, now));
        }
        let animate = ctx
            .data(|d| d.get_temp::<f64>(settle))
            .is_some_and(|at| now - at < 0.5);
        if dragging.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }
        Self {
            carried,
            held: dragging.is_some(),
            animate,
        }
    }

    pub fn active(&self) -> bool {
        self.held
    }

    /// Whether item `index` is the one held.
    pub fn carries(&self, index: usize) -> bool {
        self.held && self.carried.is_some_and(|(from, _)| from == index)
    }

    /// The slot item `index` shows in now.
    pub fn slot(&self, index: usize) -> usize {
        match self.carried {
            Some((from, to)) => order::slot_of(index, from, to),
            None => index,
        }
    }

    /// The slot the held item would land in.
    pub fn landing_slot(&self) -> Option<usize> {
        self.carried.filter(|_| self.held).map(|(_, to)| to)
    }

    /// The held item's rectangle, moved with the pointer from where it was
    /// picked up; only up and down when not `free`.
    pub fn ghost(&self, ctx: &egui::Context, rect: Rect, free: bool) -> Rect {
        let moved = ctx
            .input(|i| Some(i.pointer.latest_pos()? - i.pointer.press_origin()?))
            .unwrap_or_default();
        rect.translate(if free { moved } else { vec2(0.0, moved.y) })
    }

    /// `to`, reached smoothly when `animate`.
    pub fn slide(
        &self,
        ctx: &egui::Context,
        id: egui::Id,
        to: egui::Pos2,
        animate: bool,
    ) -> egui::Pos2 {
        let time = if animate { 0.16 } else { 0.0 };
        pos2(
            ctx.animate_value_with_time(id.with("x"), to.x, time),
            ctx.animate_value_with_time(id.with("y"), to.y, time),
        )
    }

    /// The move to make on the frame the item is let go, among `names` (the
    /// items shown, in order).
    pub fn landing(&self, names: &[String]) -> Option<(String, String, bool)> {
        if self.held {
            return None;
        }
        let (from, to) = self.carried?;
        order::landing(names, from, to)
    }
}
