//! The blurred copy of the manager behind a window laid over it: the Add instance
//! window and the setup wizard.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui;

use crate::{SCREENSHOT_WAIT, UV, blurred};

pub struct Backdrop {
    shot: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
    picture: Option<egui::TextureHandle>,
    asked: Instant,
}

impl Backdrop {
    /// Asks for a picture of the manager as it is now, before anything is over it.
    pub fn capture(ctx: &egui::Context) -> Self {
        let shot: Arc<Mutex<Option<Arc<egui::ColorImage>>>> = Arc::default();
        let (slot, repaint) = (shot.clone(), ctx.clone());
        ctx.request_screenshot(move |image| {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(image);
            repaint.request_repaint();
        });
        ctx.request_repaint_after(SCREENSHOT_WAIT);
        Self {
            shot,
            picture: None,
            asked: Instant::now(),
        }
    }

    /// The picture is there, or is not coming: what goes over it can be drawn.
    pub fn ready(&mut self, ctx: &egui::Context) -> bool {
        if self.picture.is_none()
            && let Some(image) = self.shot.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            self.picture = Some(ctx.load_texture(
                "window-backdrop",
                blurred(&image),
                egui::TextureOptions::LINEAR,
            ));
        }
        self.picture.is_some() || self.asked.elapsed() >= SCREENSHOT_WAIT
    }

    /// Draws it over the whole manager, `strength` (0 to 1) of the way in. Returns
    /// how much a window's own backdrop darkens it: more where there is no picture.
    pub fn paint(&self, ctx: &egui::Context, strength: f32) -> egui::Color32 {
        let dim = match &self.picture {
            Some(picture) => {
                ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Middle,
                    egui::Id::unique("window-backdrop"),
                ))
                .image(
                    picture.id(),
                    ctx.content_rect(),
                    UV,
                    egui::Color32::WHITE.gamma_multiply(strength),
                );
                40.0
            }
            None => 160.0,
        };
        egui::Color32::from_black_alpha((dim * strength) as u8)
    }
}
