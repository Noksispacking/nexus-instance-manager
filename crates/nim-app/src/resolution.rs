//! Choosing an instance's screen size: an offered one, or a custom width and height.

use eframe::egui::{self, RichText};
use nim_core::view::{RESOLUTIONS, Resolution};

use crate::kit::{self, Icon, Kind};
use crate::theme;

/// The entry under the offered sizes that lets the person type their own.
pub const CUSTOM: &str = "Custom…";
/// Digits in the largest width and height.
const MAX_DIGITS: usize = 4;

/// A typed width and height.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fields {
    width: String,
    height: String,
}

impl Fields {
    fn new(resolution: Resolution) -> Self {
        Self {
            width: resolution.width.to_string(),
            height: resolution.height.to_string(),
        }
    }

    fn resolution(&self) -> Result<Resolution, String> {
        let (Ok(width), Ok(height)) = (self.width.parse(), self.height.parse()) else {
            return Err("Enter a width and a height.".into());
        };
        let resolution = Resolution::new(width, height);
        resolution.check()?;
        Ok(resolution)
    }

    /// The two fields in `width` points, and under them why they cannot be used.
    /// Returns whether Enter was pressed in one.
    fn show(&mut self, ui: &mut egui::Ui, width: f32) -> bool {
        /// Room for the "×" and the gaps around it.
        const BETWEEN: f32 = 24.0;
        const MARGIN: i8 = 10;
        let field = ((width - BETWEEN) / 2.0 - 2.0 * f32::from(MARGIN)).max(30.0);
        let mut entered = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (index, (text, hint)) in [(&mut self.width, "Width"), (&mut self.height, "Height")]
                .into_iter()
                .enumerate()
            {
                if index > 0 {
                    ui.label(kit::muted("×"));
                }
                let response = ui.add(
                    egui::TextEdit::singleline(text)
                        .char_limit(MAX_DIGITS)
                        .hint_text(RichText::new(hint).color(theme::TEXT_MUTED))
                        .desired_width(field)
                        .margin(egui::Margin::symmetric(MARGIN, 7)),
                );
                text.retain(|c| c.is_ascii_digit());
                entered |= response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
        });
        if let Err(problem) = self.resolution() {
            ui.add(
                egui::Label::new(RichText::new(problem).size(12.5).color(theme::WARNING)).wrap(),
            );
        }
        entered
    }
}

/// The screen size of an instance being made: a list, and fields for a custom one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    /// The offered size picked last.
    offered: Resolution,
    /// The custom size typed instead.
    custom: Option<Fields>,
}

impl Picker {
    pub fn new(resolution: Resolution) -> Self {
        Self {
            offered: resolution,
            custom: None,
        }
    }

    /// The size chosen, or why the one typed cannot be used.
    pub fn resolution(&self) -> Result<Resolution, String> {
        match &self.custom {
            Some(fields) => fields.resolution(),
            None => Ok(self.offered),
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, id: &str, width: f32) -> egui::Response {
        let shown = match self.custom {
            Some(_) => "Custom".to_owned(),
            None => self.offered.label(),
        };
        let response = kit::combo(id)
            .selected_text(RichText::new(shown).color(theme::TEXT))
            .width(width)
            .show_ui(ui, |ui| {
                for resolution in RESOLUTIONS {
                    let on = self.custom.is_none() && self.offered == resolution;
                    if ui.selectable_label(on, resolution.label()).clicked() {
                        self.offered = resolution;
                        self.custom = None;
                    }
                }
                if ui.selectable_label(self.custom.is_some(), CUSTOM).clicked()
                    && self.custom.is_none()
                {
                    self.custom = Some(Fields::new(self.offered));
                }
            })
            .response;
        if let Some(fields) = &mut self.custom {
            fields.show(ui, width);
        }
        response
    }
}

/// The dialog that gives an existing instance a custom screen size.
pub struct CustomSize {
    pub instance: String,
    fields: Fields,
}

pub enum Outcome {
    Open,
    Closed,
    Chosen(Resolution),
}

impl CustomSize {
    /// Starts at `current`, the size the instance has or will have.
    pub fn open(instance: String, current: Resolution) -> Self {
        Self {
            instance,
            fields: Fields::new(current),
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut close = false;
        let mut apply = false;
        let title = format!("Screen size of {}", self.instance);
        let dialog = kit::dialog(
            ctx,
            "custom-size",
            kit::DIALOG_NARROW,
            &title,
            Some((Icon::Pc, kit::Tone::Accent)),
            true,
            |ui| {
                let entered = self.fields.show(ui, ui.available_width());
                let ready = self.fields.resolution().is_ok();
                kit::dialog_footer(ui, |ui| {
                    apply = kit::button_enabled(ui, ready, Kind::Primary, None, "Apply").clicked()
                        || (ready && entered);
                    close = kit::button(ui, Kind::Secondary, None, "Cancel").clicked();
                });
            },
        );
        match self.fields.resolution() {
            Ok(resolution) if apply => Outcome::Chosen(resolution),
            _ if close || dialog.close => Outcome::Closed,
            _ => Outcome::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(width: &str, height: &str) -> Picker {
        Picker {
            offered: RESOLUTIONS[0],
            custom: Some(Fields {
                width: width.into(),
                height: height.into(),
            }),
        }
    }

    #[test]
    fn a_picker_gives_the_offered_or_the_typed_size() {
        assert_eq!(Picker::new(RESOLUTIONS[2]).resolution(), Ok(RESOLUTIONS[2]));
        assert_eq!(
            typed("800", "600").resolution(),
            Ok(Resolution::new(800, 600))
        );
        for (width, height) in [("", "600"), ("800", ""), ("801", "600"), ("9999", "600")] {
            assert!(typed(width, height).resolution().is_err());
        }
    }

    #[test]
    fn the_fields_and_the_dialog_draw() {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut picker = typed("801", "600");
        let mut dialog = CustomSize::open("demo-1".into(), RESOLUTIONS[0]);
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                picker.show(ui, "size", 200.0);
                assert!(matches!(dialog.show(ui.ctx()), Outcome::Open));
            });
            output.textures_delta.clear();
        }
    }
}
