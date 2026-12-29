//! Holds the PC's cursor in the middle of the open instance's picture while a game
//! there holds its own pointer in place (Roblox's shift lock, first person, or the
//! right button turning the camera), and sends the mouse's movement instead of
//! where the cursor is, so the camera turns as it would on a local PC.
//!
//! The service tells when the session holds its pointer (`Response::InputQueued`).
//! The cursor is let go when the game lets go, when the window loses the
//! keyboard, when the view closes, or on Ctrl+Alt; after Ctrl+Alt it is not held
//! again until a click on the picture.

use std::time::{Duration, Instant};

use eframe::egui;
use nim_core::input::InputEvent;

/// How long the hint on how to let go shows after the cursor is held.
const HINT_FOR: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct CursorLock {
    /// Since when the cursor is held, while it is.
    holding: Option<Instant>,
    /// Let go with Ctrl+Alt: not held again until a click on the picture.
    declined: bool,
    /// Ctrl and Alt were both down last frame.
    ctrl_alt: bool,
    /// Movement not sent yet, under one count.
    carry: egui::Vec2,
}

impl CursorLock {
    /// Holds or frees the cursor for this frame, from this frame's `events`;
    /// returns whether it is held. `session_holds`: the instance's session holds
    /// its pointer in place. `picture`: where its picture is in the window.
    pub fn frame(
        &mut self,
        ctx: &egui::Context,
        session_holds: bool,
        picture: egui::Rect,
        events: &[egui::Event],
    ) -> bool {
        let (focused, hover, inner, scale, modifiers) = ctx.input(|i| {
            (
                i.focused,
                i.pointer.hover_pos(),
                i.viewport().inner_rect,
                i.pixels_per_point(),
                i.modifiers,
            )
        });
        let ctrl_alt = modifiers.ctrl && modifiers.alt;
        let let_go = ctrl_alt && !self.ctrl_alt;
        self.ctrl_alt = ctrl_alt;
        if events.iter().any(|e| {
            matches!(e, egui::Event::PointerButton { pressed: true, pos, .. }
                if picture.contains(*pos))
        }) {
            self.declined = false;
        }
        if let_go && self.holding.is_some() {
            self.declined = true;
        }
        let want = session_holds
            && !self.declined
            && focused
            && (self.holding.is_some() || hover.is_some_and(|p| picture.contains(p)));
        let screen = inner.map(|inner| {
            let at = (inner.min.to_vec2() + picture.center().to_vec2()) * scale;
            (at.x.round() as i32, at.y.round() as i32)
        });
        match (want, screen) {
            (true, Some(at)) => {
                // Again each frame: Windows lets go when another window is activated.
                nim_win::cursor::hold(Some(at));
                ctx.set_cursor_icon(egui::CursorIcon::None);
                let since = *self.holding.get_or_insert_with(|| {
                    tracing::info!("cursor held for the open instance");
                    Instant::now()
                });
                if since.elapsed() < HINT_FOR {
                    hint(ctx, picture);
                    ctx.request_repaint_after(HINT_FOR.saturating_sub(since.elapsed()));
                }
                true
            }
            _ => {
                self.free();
                false
            }
        }
    }

    /// Lets the cursor go, if held.
    pub fn free(&mut self) {
        if self.holding.take().is_some() {
            nim_win::cursor::hold(None);
            self.carry = egui::Vec2::ZERO;
            tracing::info!("cursor let go");
        }
    }

    /// This frame's mouse movement (the raw counts, unaccelerated), to send while
    /// the cursor is held.
    pub fn movement(&mut self, events: &[egui::Event]) -> Option<InputEvent> {
        let mut moved = self.carry;
        for event in events {
            if let egui::Event::MouseMoved(delta) = event {
                moved += *delta;
            }
        }
        let whole = egui::vec2(moved.x.trunc(), moved.y.trunc());
        self.carry = moved - whole;
        let count = |v: f32| v.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let (dx, dy) = (count(whole.x), count(whole.y));
        (dx != 0 || dy != 0).then_some(InputEvent::MouseDelta { dx, dy })
    }
}

/// How to let go, over the top of the picture.
fn hint(ctx: &egui::Context, picture: egui::Rect) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("cursor-lock-hint"),
    ));
    let text = "Cursor held by the game  ·  Ctrl+Alt lets go";
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
    );
    let size = galley.size() + egui::vec2(20.0, 10.0);
    let rect = egui::Rect::from_center_size(
        egui::pos2(picture.center().x, picture.top() + 16.0 + size.y / 2.0),
        size,
    );
    painter.rect_filled(rect, 6.0, egui::Color32::from_black_alpha(180));
    painter.galley(
        rect.min + egui::vec2(10.0, 5.0),
        galley,
        egui::Color32::WHITE,
    );
}

impl Drop for CursorLock {
    /// However the view goes away, the cursor goes free.
    fn drop(&mut self) {
        self.free();
    }
}
