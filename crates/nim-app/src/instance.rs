//! One instance's page: its live picture, how it runs, and everything that is set
//! for it, in one place.

use eframe::egui::{self, Align, CornerRadius, Layout, Rect, RichText, Sense, Ui, vec2};

use super::*;
use crate::fleet::Act;
use crate::kit::{self, Icon, Kind, Tone};
use crate::passwords::PasswordsWindow;
use crate::previews::{PreviewCard, open_chip};
use crate::shell::Section;
use crate::{logs, status, theme};

/// Width of the settings beside the picture, at least.
const SIDE: f32 = 300.0;
/// The picture's divisor: a third of Full HD, 640 × 360 screen pixels.
pub(crate) const PICTURE_DIVISOR: usize = 3;

impl Manager {
    pub(crate) fn instance_page(&mut self, ui: &mut Ui, busy: bool) {
        let Some(instance) = self
            .instances
            .iter()
            .find(|i| Some(&i.name) == self.selected.as_ref())
            .cloned()
        else {
            // Removed, or renamed away: back to the rest.
            self.show_only(Vec::new());
            self.section = Section::Fleet;
            ui.ctx().request_repaint();
            return;
        };
        let busy = busy || self.instance_busy(&instance.name);
        let mut act = None;
        ui.spacing_mut().item_spacing.y = 0.0;

        kit::page_header_with(
            ui,
            &instance.name,
            |ui| {
                status::show(ui, &instance);
                if let Some(session) = &instance.session {
                    ui.label(
                        kit::muted(format!("Session {}, {}", session.id, session.state)).size(12.5),
                    );
                } else if let Some(why) = status::state(&instance).why {
                    // The first line of it; all of it on hover.
                    let short = why.lines().next().unwrap_or_default();
                    ui.add(egui::Label::new(kit::muted(short).size(12.5)).truncate())
                        .on_hover_text(why);
                }
            },
            |ui| {
                // The main action nearest the edge, then what ends it.
                act = self.main_action(ui, &instance, busy, Kind::Primary);
                if instance.running
                    && instance.link == LinkStatus::Connected
                    && instance.screen_unanswered
                    && kit::button_enabled(
                        ui,
                        !busy,
                        Kind::Secondary,
                        Some(Icon::Refresh),
                        "Restart…",
                    )
                    .on_hover_text(status::NOT_RESPONDING_HINT)
                    .on_disabled_hover_text("Wait for the current change to finish")
                    .clicked()
                {
                    act = Some(Act::Restart(instance.name.clone()));
                }
                if instance.running
                    && kit::button_enabled(ui, !busy, Kind::Secondary, Some(Icon::Stop), "Stop…")
                        .on_hover_text(
                            "Signs out the instance's session; what runs there closes. Asks first.",
                        )
                        .on_disabled_hover_text("Wait for the current change to finish")
                        .clicked()
                {
                    act = Some(Act::Stop(instance.name.clone()));
                }
                kit::more_menu(ui, |ui| {
                    if let Some(chosen) = self.instance_menu(ui, &instance, busy, false) {
                        act = Some(chosen);
                    }
                });
            },
        );
        ui.add_space(theme::SPACE_3);

        let ppp = ui.ctx().pixels_per_point();
        let size = ui.available_size();
        let full = preview_cell(PICTURE_DIVISOR, ppp, 0.0);
        let left = full.x.min(size.x - SIDE - GAP).floor();
        let side = size.x - left - GAP;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            ui.allocate_ui_with_layout(vec2(left, size.y), Layout::top_down(Align::Min), |ui| {
                ui.set_width(left);
                let picture = vec2(left, (left * full.y / full.x).floor());
                if self.picture(ui, &instance, picture, ppp) {
                    act = Some(Act::Open(instance.name.clone()));
                }
                ui.add_space(GAP);
                if let Some(chosen) = self.day(ui, &instance) {
                    act = Some(chosen);
                }
            });
            ui.allocate_ui_with_layout(vec2(side, size.y), Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("instance settings", &instance.name))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(side);
                        if let Some(chosen) = self.instance_panels(ui, &instance, busy) {
                            act = Some(chosen);
                        }
                    });
            });
        });
        if let Some(act) = act {
            self.act_on(ui.ctx(), act);
        }
    }

    /// The live picture, `size` big; a click opens the instance. Returns whether
    /// it was clicked.
    fn picture(
        &mut self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        size: egui::Vec2,
        ppp: f32,
    ) -> bool {
        let (rect, response) = ui.allocate_exact_size(
            size,
            if instance.running {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let radius = CornerRadius::same(theme::RADIUS_LG);
        // Instead of a picture that will not come: why, and what to do.
        let nothing = match &instance.link {
            _ if !instance.running => Some(("Not running", "")),
            LinkStatus::Held { .. } if !self.has_preview(&instance.name) => {
                Some(("Disconnected", status::HELD_HINT))
            }
            _ => None,
        };
        if let Some((title, text)) = nothing {
            self.show_only(Vec::new());
            let painter = ui.painter();
            painter.rect_filled(rect, radius, theme::WELL);
            let mut job = egui::text::LayoutJob::simple(
                text.to_owned(),
                egui::FontId::proportional(13.0),
                theme::TEXT_MUTED,
                440.0_f32.min(rect.width() - 40.0),
            );
            job.halign = Align::Center;
            let text = painter.layout_job(job);
            let top = rect.center().y - (24.0 + text.size().y) / 2.0;
            painter.text(
                egui::pos2(rect.center().x, top),
                egui::Align2::CENTER_TOP,
                title,
                theme::semibold(14.0),
                theme::TEXT_BODY,
            );
            painter.galley(
                egui::pos2(rect.center().x, top + 24.0),
                text,
                theme::TEXT_MUTED,
            );
        } else {
            self.show_only(vec![instance.name.clone()]);
            let hidden = self.settings.hide_previews;
            let cpu_shrink = self.cpu_shrink();
            let written = if cpu_shrink {
                self.pictures.get(&instance.name).map(|s| s.written_at_ms)
            } else {
                self.live.preview_written.get(&instance.name).copied()
            };
            let focused = self.focus.as_ref().is_some_and(|f| f.name == instance.name);
            let card = PreviewCard {
                name: &instance.name,
                instance: Some(instance),
                stale: None,
                gpu: self
                    .screen
                    .as_ref()
                    .filter(|g| !cpu_shrink && g.shows(&instance.name) && !(hidden && focused)),
                picture: self.pictures.get(&instance.name),
                hidden,
            };
            card.picture(ui.painter(), rect, ppp);
            // How old, when its age means trouble.
            let now = now_ms();
            if let Some(written) = written
                && !hidden
                && now - written > STALE_AFTER_MS
                && picture_stalled(Some(instance))
            {
                let mut corner = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect.shrink(10.0))
                        .layout(Layout::left_to_right(Align::Min)),
                );
                egui::Frame::new()
                    .fill(theme::RAIL)
                    .corner_radius(theme::RADIUS_SM)
                    .show(&mut corner, |ui| {
                        kit::badge(
                            ui,
                            &format!("Picture from {}", hist::ago(now, written)),
                            Tone::Warning,
                        );
                    });
            }
            let hover = ui
                .ctx()
                .animate_bool_with_time(response.id, response.hovered(), 0.12);
            if hover > 0.0 {
                open_chip(ui.painter(), rect, hover);
            }
        }
        let painter = ui.painter();
        kit::round_corners(
            painter,
            rect,
            f32::from(theme::RADIUS_LG),
            theme::CANVAS,
            true,
        );
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        response
            .on_hover_cursor(if instance.running {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::Default
            })
            .clicked()
    }

    /// What the instance uses now, how its last day went and what happened in it.
    fn day(&mut self, ui: &mut Ui, instance: &InstanceStatus) -> Option<Act> {
        let name = &instance.name;
        let usage = self.resources.of_instance(ui.ctx(), name);
        let report = status::report_for(&self.activity.history, name);
        let mut act = None;
        let height = ui.available_height();
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(height - 34.0);
            let gap = theme::SPACE_3;
            let width = ((ui.available_width() - 3.0 * gap) / 4.0).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let live = report.filter(|r| r.running_now);
                let availability = live.and_then(InstanceReport::availability);
                let tone = live.map_or(Tone::Neutral, status::availability_tone);
                ui.scope(|ui| {
                    kit::stat(
                        ui,
                        width,
                        if width < 100.0 {
                            "Available"
                        } else {
                            "Available, 24 h"
                        },
                        &availability.map_or("—".to_owned(), |a| format!("{a:.1}%")),
                        &live.map_or_else(|| "Not running".to_owned(), status::drops),
                        tone,
                    );
                })
                .response
                .on_hover_text(match report {
                    Some(report) => {
                        format!(
                            "{}\n\n{}",
                            hist::summary(report),
                            status::availability_meaning()
                        )
                    }
                    None => status::availability_meaning(),
                });
                let figure = |value: Option<String>| value.unwrap_or_else(|| "—".to_owned());
                kit::stat(
                    ui,
                    width,
                    "CPU",
                    &figure(usage.as_ref().map(|t| format!("{:.1}%", t.cpu_percent))),
                    "of this PC",
                    Tone::Neutral,
                );
                kit::stat(
                    ui,
                    width,
                    "Memory",
                    &figure(usage.as_ref().map(|t| resources::size(t.private_bytes))),
                    &usage
                        .as_ref()
                        .map_or_else(String::new, |t| match t.processes {
                            1 => "1 program".to_owned(),
                            n => format!("{n} programs"),
                        }),
                    Tone::Neutral,
                );
                kit::stat(
                    ui,
                    width,
                    "GPU memory",
                    &figure(usage.as_ref().map(|t| resources::size(t.gpu_dedicated))),
                    &usage
                        .as_ref()
                        .map_or_else(String::new, |t| format!("{:.1}% busy", t.gpu_percent)),
                    Tone::Neutral,
                );
            });
            ui.add_space(theme::SPACE_3);
            kit::divider(ui);
            ui.add_space(theme::SPACE_2);
            ui.horizontal(|ui| {
                ui.label(kit::eyebrow("Recent events"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if kit::small_link(ui, true, "Open its log").clicked() {
                        act = Some(Act::Log(name.clone()));
                    }
                });
            });
            ui.add_space(theme::SPACE_1);
            self.recent_events(ui, name);
        });
        act
    }

    /// The newest events of `name` from the service's history, as many as fit.
    fn recent_events(&self, ui: &mut Ui, name: &str) {
        const ROW: f32 = 24.0;
        let events = match &self.activity.history {
            None => {
                kit::loading(ui, "Reading the history…");
                return;
            }
            Some(Err(e)) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Can't read the history: {e}")).color(theme::DANGER),
                    )
                    .wrap(),
                );
                return;
            }
            Some(Ok(view)) => &view.events,
        };
        let fits = (ui.available_height() / ROW).floor().max(1.0) as usize;
        let mut any = false;
        for event in events
            .iter()
            .filter(|e| e.instance.as_deref() == Some(name))
            .take(fits)
        {
            any = true;
            let (row, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
            let when = kit::one_line(
                ui,
                &logs::when_short(event.at_ms, now_ms()),
                egui::FontId::monospace(11.5),
                theme::TEXT_MUTED,
                104.0,
            );
            let what = kit::capitalise(&event.describe());
            let left = 124.0;
            let text = kit::one_line(
                ui,
                &what,
                egui::FontId::proportional(13.0),
                theme::TEXT_BODY,
                row.width() - left,
            );
            let at = |x: f32, galley: &egui::Galley| {
                Rect::from_min_size(row.min, row.size()).left_center()
                    + vec2(x, -galley.size().y / 2.0)
            };
            let painter = ui.painter();
            painter.galley(at(0.0, &when), when, theme::TEXT_MUTED);
            kit::paint_mark(
                painter,
                row.left_center() + vec2(left - 14.0, 0.0),
                status::event_tone(event.kind),
                None,
            );
            painter.galley(at(left, &text), text, theme::TEXT_BODY);
            response.on_hover_text(what);
        }
        if !any {
            ui.label(kit::muted("Nothing in the last 24 hours."));
        }
    }

    /// What is set for the instance: Roblox, its private server, its screen and
    /// its Windows account.
    fn instance_panels(
        &mut self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        busy: bool,
    ) -> Option<Act> {
        let name = &instance.name;
        let mut act = None;
        let panel = |ui: &mut Ui, title: &str, add: &mut dyn FnMut(&mut Ui)| {
            kit::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = theme::SPACE_1;
                ui.label(
                    RichText::new(title)
                        .text_style(theme::section_style())
                        .color(theme::TEXT),
                );
                ui.add_space(theme::SPACE_1);
                add(ui);
            });
            ui.add_space(GAP);
        };

        panel(ui, "Roblox", &mut |ui| {
            let Some(roblox) = &instance.roblox else {
                ui.label(kit::muted("No Roblox account"));
                return;
            };
            let user = roblox.user.as_ref().map(|u| u.label());
            kit::fact(ui, "Account", |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(user.as_deref().unwrap_or("None")).color(theme::TEXT),
                    )
                    .truncate(),
                );
            });
            kit::fact(ui, "Launcher", |ui| {
                ui.label(RichText::new(&roblox.launcher).color(theme::TEXT));
            });
            kit::fact(ui, "Setup", |ui| {
                let state = status::roblox(&roblox.setup);
                let response = kit::status(ui, &state.label, state.tone, state.moving);
                if let Some(why) = state.why {
                    response.on_hover_text(why);
                }
            });
            if let SetupState::Failed { error } = &roblox.setup {
                ui.add(
                    egui::Label::new(RichText::new(error).size(12.5).color(theme::TEXT_BODY))
                        .wrap(),
                );
            }
            if matches!(roblox.setup, SetupState::InstallerFailed { .. }) {
                act = crate::fleet::installer_warning(ui, instance, busy).or(act.take());
                return;
            }
            let again = crate::fleet::setup_again(&roblox.setup);
            if again.is_none() && user.is_none() {
                return;
            }
            ui.add_space(theme::SPACE_1);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(again) = again
                    && kit::button_enabled(ui, !busy, Kind::Secondary, Some(Icon::Refresh), again)
                        .clicked()
                {
                    act = Some(Act::RetrySetup(name.clone(), false));
                }
                if let Some(user) = &user
                    && kit::button_enabled(
                        ui,
                        !busy,
                        Kind::Secondary,
                        Some(Icon::Globe),
                        "Open in a browser",
                    )
                    .on_hover_text(status::BROWSER_HINT.replace("{user}", user))
                    .clicked()
                {
                    act = Some(Act::Browser(name.clone()));
                }
            });
        });

        panel(ui, "Private server", &mut |ui| {
            let width = ui.available_width();
            if let Some(picked) = self.server_select(ui, instance, width) {
                act = Some(picked);
            }
            ui.add_space(theme::SPACE_1);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(join) = self.join_button(ui, instance, busy) {
                    act = Some(join);
                }
                if kit::button_enabled(
                    ui,
                    !busy && crate::servers::can_join(instance),
                    Kind::Ghost,
                    None,
                    "Join a server…",
                )
                .on_hover_text(
                    "Pick a saved server or paste a link, and launch it in the instance or \
                     on the main desktop",
                )
                .on_disabled_hover_text("Start the instance first")
                .clicked()
                {
                    act = Some(Act::JoinServer(name.clone()));
                }
            });
        });

        panel(ui, "Screen size", &mut |ui| {
            let pending = self.settings.pending_resolutions.get(name).copied();
            let shown = self.wanted_resolution(instance);
            let mut chosen = shown;
            ui.add_enabled_ui(!busy, |ui| {
                kit::combo(("resolution", name))
                    .selected_text(RichText::new(shown.label()).color(theme::TEXT))
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for resolution in RESOLUTIONS {
                            ui.selectable_value(&mut chosen, resolution, resolution.label());
                        }
                        if ui
                            .selectable_label(!shown.is_standard(), crate::resolution::CUSTOM)
                            .clicked()
                        {
                            act = Some(Act::CustomSize(name.clone()));
                        }
                    });
            });
            if let Some(pending) = pending {
                let note = format!(
                    "{} now, {} from its next start.",
                    instance.resolution.label(),
                    pending.label()
                );
                ui.add(egui::Label::new(kit::muted(note).size(12.0)).wrap());
            }
            if chosen != shown {
                act = Some(Act::Resolution(name.clone(), chosen));
            }
        });

        let account = self
            .account
            .get_or_insert_with(|| PasswordsWindow::open(Some(name.clone())));
        panel(ui, "Windows account", &mut |ui| {
            kit::fact(ui, "Name", |ui| {
                ui.label(
                    RichText::new(&instance.account)
                        .monospace()
                        .color(theme::TEXT),
                );
            });
            account.panel(ui, instance);
        });
        act
    }
}
