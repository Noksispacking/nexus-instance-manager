//! The Settings page: how this window shows instances (saved at once), the
//! Windows settings the service keeps for every session (on Apply), the saved
//! private servers, the setup wizard, and what this is.

use eframe::egui::{self, Align, Layout, Margin, Rect, RichText, Sense, Stroke, Ui, vec2};

use super::*;
use crate::kit::{self, Icon, Kind, Tone};
use crate::servers::ServersEditor;
use crate::theme;

pub(crate) const SIZE_HELP: &str = "An eighth, a sixth or half of 1920 × 1080. Every instance \
     fills its preview, stretched if its shape differs.";
pub(crate) const RATE_HELP: &str = "How often the previews refresh. Higher costs more CPU.";
pub(crate) const CAP_HELP: &str = "The most pictures a second of the instance you open. Windows \
     still sends, and the service still decodes, every frame; this caps what is shown, which \
     saves copying and drawing.";

/// What the control of a setting needs beside its text: a switch, a drop-down,
/// and one with long names.
const SWITCH: f32 = 60.0;
const SELECT: f32 = 180.0;
const WIDE: f32 = 292.0;

/// A preview size without its fraction, for buttons.
pub(crate) fn size_name(size: PreviewSize) -> &'static str {
    match size {
        PreviewSize::Small => "Small",
        PreviewSize::Medium => "Medium",
        PreviewSize::Large => "Large",
    }
}

/// The page's parts, one shown at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Category {
    Previews,
    Quality,
    FrameRate,
    Servers,
    Setup,
    About,
}

impl Category {
    const ALL: [Self; 6] = [
        Self::Previews,
        Self::Quality,
        Self::FrameRate,
        Self::Servers,
        Self::Setup,
        Self::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Previews => "Previews",
            Self::Quality => "Session quality",
            Self::FrameRate => "Roblox frame rate",
            Self::Servers => "Private servers",
            Self::Setup => "Setup",
            Self::About => "Updates and about",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Previews => Icon::Eye,
            Self::Quality => Icon::Pc,
            Self::FrameRate => Icon::Activity,
            Self::Servers => Icon::List,
            Self::Setup => Icon::Check,
            Self::About => Icon::Info,
        }
    }
}

impl Manager {
    pub(crate) fn settings_page(&mut self, ui: &mut Ui) {
        const LIST: f32 = 176.0;
        ui.spacing_mut().item_spacing.y = 0.0;
        // The draft starts from what the service keeps, as it was when the page
        // opened.
        if self.settings_page.performance_draft.is_none()
            && let Some(state) = &self.settings_page.performance
        {
            self.settings_page.performance_draft = Some(state.wanted);
            self.settings_page.video_draft = state.video.clone();
        }
        let changed = match (
            &self.settings_page.performance_draft,
            &self.settings_page.performance,
        ) {
            (Some(draft), Some(state)) => {
                *draft != state.wanted || self.settings_page.video_draft != state.video
            }
            _ => false,
        };
        let applying = self.settings_page.performance_change.is_some();
        kit::page_header(ui, "Settings", "", |_| {});
        ui.add_space(theme::SPACE_3);
        let room = ui.available_size();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_5;
            let list = LIST.min(room.x * 0.24);
            ui.allocate_ui_with_layout(vec2(list, room.y), Layout::top_down(Align::Min), |ui| {
                ui.set_width(list);
                ui.spacing_mut().item_spacing.y = 2.0;
                for category in Category::ALL {
                    // Edits to apply, or setup in the middle of something.
                    let marked = match category {
                        Category::Quality => changed,
                        Category::Setup => self.setup.as_ref().is_some_and(|w| w.running()),
                        _ => false,
                    };
                    let row = kit::nav_row(
                        ui,
                        self.settings_page.category == category,
                        category.label(),
                        |painter, at, colour| {
                            kit::paint_icon(
                                painter,
                                Rect::from_center_size(at, vec2(15.0, 15.0)),
                                category.icon(),
                                colour,
                            );
                        },
                        if marked { 14.0 } else { 0.0 },
                        Sense::click(),
                    );
                    if marked {
                        ui.painter().circle_filled(
                            row.rect.right_center() - vec2(12.0, 0.0),
                            3.0,
                            theme::ACCENT_TEXT,
                        );
                    }
                    if row.clicked() {
                        self.show_settings(category);
                    }
                }
            });
            let pane = ui.available_width();
            ui.allocate_ui_with_layout(vec2(pane, room.y), Layout::top_down(Align::Min), |ui| {
                ui.set_width(pane);
                ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                let bar = if changed || applying { 60.0 } else { 0.0 };
                egui::ScrollArea::vertical()
                    .id_salt(("settings", self.settings_page.category.label()))
                    .auto_shrink([false, false])
                    .max_height(room.y - bar)
                    .show(ui, |ui| {
                        ui.set_width(pane);
                        match self.settings_page.category {
                            Category::Previews => self.preview_settings(ui),
                            Category::Quality => {
                                self.encoding_settings(ui);
                                ui.add_space(theme::SPACE_3);
                                self.device_settings(ui);
                            }
                            Category::FrameRate => self.roblox_fps_settings(ui),
                            Category::Servers => self.server_settings(ui),
                            Category::Setup => self.setup_settings(ui),
                            Category::About => {
                                self.update_settings(ui);
                                ui.add_space(theme::SPACE_3);
                                self.about(ui);
                            }
                        }
                    });
                if bar > 0.0 {
                    self.apply_bar(ui, changed, applying);
                }
            });
        });
    }

    /// Where the setup wizard is opened again.
    fn setup_settings(&mut self, ui: &mut Ui) {
        let (mut wizard, mut several) = (false, false);
        let started = self.setup.is_some();
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            kit::card_heading(
                ui,
                "Setup wizard",
                started.then_some("Setup isn't finished."),
                |ui| {
                    let label = if started {
                        "Continue setup"
                    } else {
                        "Open setup"
                    };
                    wizard = kit::button(ui, Kind::Primary, None, label).clicked();
                },
            );
        });
        if !started && self.service.is_ok() {
            ui.add_space(theme::SPACE_3);
            kit::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                kit::card_heading(ui, "Several instances at once", None, |ui| {
                    several =
                        kit::button(ui, Kind::Secondary, Some(Icon::Plus), "Add several").clicked();
                });
            });
        }
        if wizard {
            self.resume_setup(ui.ctx());
        } else if several {
            self.open_setup(ui.ctx(), setup::Wizard::open_at_instances(ui.ctx()));
        }
    }

    /// Shows a part of the page.
    pub(crate) fn show_settings(&mut self, category: Category) {
        if self.settings_page.category != category {
            self.close_servers_editor();
            self.settings_page.category = category;
        }
    }

    fn server_settings(&mut self, ui: &mut Ui) {
        let editor = self
            .settings_page
            .servers
            .get_or_insert_with(|| ServersEditor::open(&self.settings));
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            editor.show(ui, &mut self.settings);
        });
    }

    /// Leaves the saved servers, keeping what was typed last.
    pub(crate) fn close_servers_editor(&mut self) {
        if let Some(mut editor) = self.settings_page.servers.take() {
            editor.save(&mut self.settings);
        }
    }

    fn preview_settings(&mut self, ui: &mut Ui) {
        let mut fps = self.settings.preview_fps;
        let mut size = self.settings.preview_size;
        let mut open_fps = self.settings.open_fps;
        let mut overlay = self.settings.developer_overlay;
        let mut hidden = self.settings.hide_previews;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            kit::setting_row(ui, "Preview refresh rate", None, RATE_HELP, SELECT, |ui| {
                kit::combo("settings-preview-fps")
                    .selected_text(format!("{fps} fps"))
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        for choice in PREVIEW_FPS_CHOICES {
                            ui.selectable_value(&mut fps, choice, format!("{choice} fps"));
                        }
                    });
            });
            kit::setting_row(
                ui,
                "Hide previews",
                None,
                "Blurs every preview and stops refreshing them (0 fps). An instance you \
                 open still shows live. Windows still draws each session at its own rate.",
                SWITCH,
                |ui| {
                    kit::toggle(ui, &mut hidden);
                },
            );
            kit::setting_row(ui, "Preview size", None, SIZE_HELP, SELECT, |ui| {
                kit::combo("settings-preview-size")
                    .selected_text(size.label())
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        for choice in PreviewSize::ALL {
                            ui.selectable_value(&mut size, choice, choice.label());
                        }
                    });
            });
            kit::setting_row(
                ui,
                "Open instance frame cap",
                None,
                CAP_HELP,
                SELECT,
                |ui| {
                    kit::combo("settings-open-fps")
                        .selected_text(format!("{open_fps} fps"))
                        .width(180.0)
                        .show_ui(ui, |ui| {
                            for choice in OPEN_FPS_CHOICES {
                                ui.selectable_value(&mut open_fps, choice, format!("{choice} fps"));
                            }
                        });
                },
            );
            kit::setting_row(
                ui,
                "Developer overlay",
                None,
                "Live numbers over the open instance: frames, decoding, bandwidth, codecs.",
                SWITCH,
                |ui| {
                    kit::toggle(ui, &mut overlay);
                },
            );
        });
        if overlay != self.settings.developer_overlay {
            self.settings.developer_overlay = overlay;
            self.settings.save();
        }
        self.set_hide_previews(hidden);
        self.set_view_settings(fps, size, open_fps);
    }

    /// One frame cap for Roblox in every instance, applied on its own buttons
    /// (not the Apply bar): instances need not reconnect, only Roblox restart.
    fn roblox_fps_settings(&mut self, ui: &mut Ui) {
        use crate::confirm::{Action, Confirm};
        use nim_core::protocol::Request;
        use nim_core::tuning::{DEFAULT_ROBLOX_FPS, ROBLOX_FPS_MAX, ROBLOX_FPS_MIN};
        let mut apply: Option<(u32, bool)> = None;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let current = match &self.settings_page.performance {
                Some(state) if state.roblox_fps != 0 => state.roblox_fps,
                Some(_) => {
                    ui.label(kit::muted("Update the NIM service to change this here."));
                    return;
                }
                None => {
                    if self.service.is_ok() {
                        kit::loading(ui, "Asking the service…");
                    } else {
                        ui.label(kit::muted("Available once the service is connected."));
                    }
                    return;
                }
            };
            let draft = self.settings_page.roblox_fps_draft.get_or_insert(current);
            kit::setting_row(
                ui,
                "Max frame rate",
                None,
                &format!(
                    "{DEFAULT_ROBLOX_FPS} fps matches the open view. Sessions show at most \
                     about 66 fps, so more is wasted; less saves the graphics card."
                ),
                190.0,
                |ui| {
                    ui.add(
                        egui::Slider::new(draft, ROBLOX_FPS_MIN..=ROBLOX_FPS_MAX)
                            .suffix(" fps")
                            .clamping(egui::SliderClamping::Always),
                    );
                },
            );
            let fps = *draft;
            let changed = fps != current;
            ui.horizontal(|ui| {
                if changed {
                    ui.label(kit::muted(format!("Now {current} fps.")));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if kit::button_enabled(
                        ui,
                        changed,
                        Kind::Primary,
                        None,
                        "Apply and restart Roblox",
                    )
                    .on_hover_text(
                        "Closes Roblox in every running instance so the new rate applies now.",
                    )
                    .clicked()
                    {
                        apply = Some((fps, true));
                    }
                    if kit::button_enabled(ui, changed, Kind::Secondary, None, "Apply")
                        .on_hover_text(
                            "Applies in each instance the next time Roblox is closed there.",
                        )
                        .clicked()
                    {
                        apply = Some((fps, false));
                    }
                    if changed
                        && kit::button_enabled(ui, true, Kind::Ghost, None, "Reset").clicked()
                    {
                        self.settings_page.roblox_fps_draft = Some(current);
                    }
                });
            });
        });
        let Some((fps, close_roblox)) = apply else {
            return;
        };
        let operation = Action::Operation {
            label: format!("Setting Roblox to {fps} fps"),
            requests: vec![Request::SetRobloxFps { fps, close_roblox }],
            open_after: None,
            forget: None,
        };
        // Shown at once; the next read from the service confirms it.
        if let Some(state) = &mut self.settings_page.performance {
            state.roblox_fps = fps;
        }
        self.settings_page.roblox_fps_draft = None;
        if !close_roblox {
            self.perform(ui.ctx(), operation);
            return;
        }
        self.confirm = Some(Confirm::always(
            "Restart Roblox in every instance?",
            vec![
                format!(
                    "Roblox closes in every running instance, then NIM sets it to {fps} fps. \
                     Anyone playing there is disconnected; join again to play at the new rate."
                ),
                "No new session is made, so this PC's own desktop is not affected.".to_owned(),
            ],
            Icon::Refresh,
            "Restart Roblox",
            operation,
        ));
    }

    fn encoding_settings(&mut self, ui: &mut Ui) {
        let applying = self.settings_page.performance_change.is_some();
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (Some(draft), Some(state)) = (
                &mut self.settings_page.performance_draft,
                &self.settings_page.performance,
            ) else {
                if self.service.is_ok() {
                    kit::loading(ui, "Asking the service…");
                } else {
                    ui.label(kit::muted("Available once the service is connected."));
                }
                return;
            };
            for setting in Setting::ALL {
                let actual = state.is_on(setting);
                let wanted = setting.wanted(draft);
                let mut on = wanted.unwrap_or(actual);
                let note = match (wanted, setting.wanted(&state.wanted)) {
                    (None, _) => Some(("Left as Windows has it", Tone::Neutral)),
                    (Some(w), Some(kept)) if w != kept => Some(("Not applied yet", Tone::Accent)),
                    (Some(w), _) if w != actual && setting.needs_restart() => {
                        Some(("After Windows restarts", Tone::Warning))
                    }
                    (Some(w), _) if w != actual => {
                        Some(("Windows has it otherwise", Tone::Warning))
                    }
                    _ => None,
                };
                kit::setting_row(ui, setting.label(), note, setting.help(), SWITCH, |ui| {
                    if kit::toggle(ui, &mut on).changed() {
                        setting.set(draft, Some(on));
                    }
                });
            }
            if state.restart_windows {
                ui.add_space(theme::SPACE_2);
                kit::callout(ui, Tone::Warning, "Restart Windows to finish", |ui| {
                    ui.label(
                        RichText::new("The frame rate change applies after Windows restarts.")
                            .color(theme::TEXT_BODY),
                    );
                });
            }
            for problem in &state.problems {
                ui.add_space(theme::SPACE_2);
                kit::callout(ui, Tone::Danger, "Windows did not take a setting", |ui| {
                    ui.label(RichText::new(problem).color(theme::TEXT_BODY));
                });
            }
            ui.add_space(theme::SPACE_2);
            kit::divider(ui);
            ui.add_space(theme::SPACE_2);
            ui.horizontal(|ui| {
                ui.label(kit::muted("NIM graphics mode"));
                kit::badge(ui, &state.graphics, Tone::Neutral);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if kit::button_enabled(ui, !applying, Kind::Ghost, None, "Use recommended")
                        .on_hover_text(
                            "Full-screen H.264 4:4:4, hardware encoding, high quality, GPU \
                             rendering in sessions and 60 fps.",
                        )
                        .clicked()
                    {
                        *draft = PerformanceSettings::default();
                    }
                });
            });
        });
    }

    fn device_settings(&mut self, ui: &mut Ui) {
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let Some(state) = &self.settings_page.performance else {
                ui.label(kit::muted("Available once the service is connected."));
                return;
            };
            let draft = &mut self.settings_page.video_draft;
            let label = |name: &Option<String>, automatic: &str| match name {
                None => automatic.to_owned(),
                Some(name) if state.gpus.iter().any(|g| &g.name == name) => name.clone(),
                Some(name) => format!("{name} (not found: automatic)"),
            };
            kit::setting_row(
                ui,
                "Decode on",
                None,
                "The GPU that decodes and composes the sessions' H.264. The open \
                 instance is drawn straight from it only when it is also the GPU the \
                 manager draws with; otherwise its pictures are copied over. Running \
                 instances reconnect when this changes.",
                WIDE,
                |ui| {
                    kit::combo("decode-gpu")
                        .selected_text(label(&draft.decode_gpu, "Automatic (fastest GPU)"))
                        .width(ui.available_width())
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut draft.decode_gpu,
                                None,
                                "Automatic (fastest GPU)",
                            );
                            for gpu in &state.gpus {
                                ui.selectable_value(
                                    &mut draft.decode_gpu,
                                    Some(gpu.name.clone()),
                                    format!("{} ({})", gpu.name, gpu.vendor),
                                );
                            }
                        });
                },
            );
        });
    }

    fn about(&self, ui: &mut Ui) {
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("about")
                .num_columns(2)
                .spacing([32.0, 8.0])
                .show(ui, |ui| {
                    ui.label(kit::muted("Manager"));
                    ui.label(
                        RichText::new(nim_core::VERSION)
                            .monospace()
                            .color(theme::TEXT),
                    );
                    ui.end_row();
                    ui.label(kit::muted("Service"));
                    match &self.service {
                        Ok(info) => ui.label(
                            RichText::new(format!("{} · process {}", info.version, info.pid))
                                .monospace()
                                .color(theme::TEXT),
                        ),
                        Err(_) => ui.label(RichText::new("not connected").color(theme::DANGER)),
                    };
                    ui.end_row();
                    ui.label(kit::muted("Drawing with"));
                    ui.label(
                        RichText::new(if self.software {
                            "Windows' software renderer (previews slowed)"
                        } else if self.screen.is_some() {
                            "the graphics card"
                        } else {
                            "the graphics card, without the GPU live view"
                        })
                        .color(theme::TEXT),
                    );
                    ui.end_row();
                    ui.label(kit::muted("Settings file"));
                    ui.label(
                        RichText::new("%APPDATA%\\nexus-instance-manager\\manager.toml")
                            .monospace()
                            .color(theme::TEXT_BODY),
                    );
                    ui.end_row();
                    ui.label(kit::muted("Logs"));
                    ui.label(
                        RichText::new("%LOCALAPPDATA%\\nexus-instance-manager\\logs")
                            .monospace()
                            .color(theme::TEXT_BODY),
                    );
                    ui.end_row();
                });
        });
    }

    /// Pinned under the settings while session settings have unapplied edits.
    fn apply_bar(&mut self, ui: &mut Ui, changed: bool, applying: bool) {
        ui.add_space(theme::SPACE_2);
        let mut apply = false;
        let mut discard = false;
        egui::Frame::new()
            .fill(theme::SURFACE_2)
            .stroke(Stroke::new(1.0, theme::BORDER_STRONG))
            .corner_radius(theme::RADIUS_LG)
            .inner_margin(Margin::symmetric(14, 8))
            .shadow(ui.visuals().popup_shadow)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.set_min_height(theme::CONTROL_HEIGHT);
                    // The buttons first: the words get what they leave.
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        apply = kit::button_enabled(
                            ui,
                            changed && !applying,
                            Kind::Primary,
                            None,
                            "Apply",
                        )
                        .on_hover_text("Applying reconnects running instances.")
                        .clicked();
                        discard = kit::button_enabled(
                            ui,
                            changed && !applying,
                            Kind::Ghost,
                            None,
                            "Discard",
                        )
                        .clicked();
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            if applying {
                                ui.spinner();
                                ui.label(RichText::new("Applying…").color(theme::TEXT));
                            } else {
                                kit::icon(ui, Icon::Warning, 15.0, theme::ACCENT_TEXT);
                                ui.label(RichText::new("Changes not applied").color(theme::TEXT));
                                ui.add(
                                    egui::Label::new(kit::muted(
                                        "Applying reconnects running instances.",
                                    ))
                                    .truncate(),
                                );
                            }
                        });
                    });
                });
            });
        if discard {
            self.discard_session_settings();
        }
        if apply {
            self.request_apply(ui.ctx(), None);
        }
    }
}
