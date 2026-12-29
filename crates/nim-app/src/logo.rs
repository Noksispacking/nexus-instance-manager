//! The Nexus logo, for windows and pages. The .exe files' own icon is `assets/nexus.ico`,
//! put in them by the build scripts.

use eframe::egui::{self, Response, Sense, Ui, vec2};

/// The word, on a transparent background: for dark surfaces only.
const WORDMARK: &[u8] = include_bytes!("../assets/wordmark.png");
/// The logo's X as drawn there, in lines: large, as decoration.
const X: &[u8] = include_bytes!("../assets/x.png");
/// The X alone on its black tile; the whole word can't be read at an icon's size.
const WINDOW_ICON: &[u8] = include_bytes!("../assets/window-icon.png");

/// The icon of the manager's windows, in the title bar, the taskbar and Alt+Tab.
pub fn window_icon() -> egui::IconData {
    decode(WINDOW_ICON)
}

/// The word "Nexus" as in the logo, `width` points wide. The picture is 224 pixels wide,
/// so it is sharpest at 112 points or less.
pub fn wordmark(ui: &mut Ui, width: f32) -> Response {
    let texture = texture(ui, "nexus-wordmark", WORDMARK);
    let size = texture.size_vec2();
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, width * size.y / size.x), Sense::hover());
    egui::Image::new(&texture).paint_at(ui, rect);
    response
}

/// The logo's X, `width` points wide around `centre`, at `opacity`. Its picture is 306
/// pixels wide.
pub fn paint_x(ui: &Ui, centre: egui::Pos2, width: f32, opacity: f32) {
    let texture = texture(ui, "nexus-x", X);
    let size = texture.size_vec2();
    let rect = egui::Rect::from_center_size(centre, vec2(width, width * size.y / size.x));
    egui::Image::new(&texture)
        .tint(egui::Color32::WHITE.gamma_multiply(opacity))
        .paint_at(ui, rect);
}

/// `png` on the graphics card, put there the first time it is drawn.
fn texture(ui: &Ui, name: &'static str, png: &[u8]) -> egui::TextureHandle {
    let id = egui::Id::unique(name);
    let kept = ui.data(|data| data.get_temp::<egui::TextureHandle>(id));
    kept.unwrap_or_else(|| {
        let picture = decode(png);
        let size = [picture.width as usize, picture.height as usize];
        let texture = ui.ctx().load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied(size, &picture.rgba),
            egui::TextureOptions::LINEAR,
        );
        ui.data_mut(|data| data.insert_temp(id, texture.clone()));
        texture
    })
}

fn decode(png: &[u8]) -> egui::IconData {
    eframe::icon_data::from_png_bytes(png).expect("the logo's pictures are valid PNG files")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pictures_can_be_read() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(decode(WORDMARK).width, 224);
        assert_eq!(decode(X).width, 306);
    }
}
