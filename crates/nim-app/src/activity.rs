//! Activity: everything the service and this app log, as it happens, and how the
//! last 24 hours went.

use eframe::egui::containers::menu::{MenuButton, MenuConfig};
use eframe::egui::{
    self, Align, Align2, Color32, Layout, Margin, Rect, RichText, Sense, Stroke, Ui, pos2, vec2,
};

use super::*;
use crate::fleet::Act;
use crate::kit::{self, Column, Icon, Kind, Tone};
use crate::theme::{self, tint};
use crate::{logs, status};

/// The two halves of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Log,
    Day,
}

impl Manager {
    pub(crate) fn activity_page(&mut self, ui: &mut Ui) {
        self.activity.log.start(ui.ctx());
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut refresh = false;
        // At 175% scaling and over, the long label would run under the title.
        let short = ui.available_width() < 620.0;
        kit::page_header(ui, "Activity", "", |ui| {
            kit::segmented(
                ui,
                &mut self.activity.view,
                &[
                    (View::Log, "Log", "Every entry, to search and filter"),
                    (
                        View::Day,
                        "Last 24 hours",
                        "Availability, drops and crashes",
                    ),
                ],
            );
            match self.activity.view {
                View::Log => {
                    self.log_files_menu(ui);
                    self.export_button(ui, short);
                    self.copy_logs_button(ui);
                }
                View::Day => {
                    let loading = self.activity.history_refresh.is_some();
                    refresh = kit::icon_button_enabled(
                        ui,
                        !loading && self.service.is_ok(),
                        Icon::Refresh,
                        "Read the history again (it refreshes by itself every 30 seconds)",
                    )
                    .clicked();
                    if loading {
                        ui.spinner();
                    }
                }
            }
        });
        if refresh {
            self.start_history(ui.ctx());
        }
        ui.add_space(theme::SPACE_3);
        match self.activity.view {
            View::Log => {
                let height = ui.available_height();
                self.event_viewer(ui, height);
            }
            View::Day => {
                if let Some(act) = self.day_report(ui) {
                    self.act_on(ui.ctx(), act);
                }
            }
        }
    }

    /// The last day: the service's figures over the instances' availability.
    /// Returns what a click on an instance, or its right-click menu, asks for.
    fn day_report(&self, ui: &mut Ui) -> Option<Act> {
        let view = match &self.activity.history {
            None => {
                kit::loading(ui, "Reading the history…");
                return None;
            }
            Some(Err(e)) => {
                kit::callout(ui, Tone::Danger, "Can't read the history", |ui| {
                    ui.add(egui::Label::new(RichText::new(e).color(theme::TEXT_BODY)).wrap());
                });
                return None;
            }
            Some(Ok(view)) => view,
        };
        let service = &view.report.service;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let gap = theme::SPACE_4;
            let width = ((ui.available_width() - 3.0 * gap) / 4.0).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                kit::stat(
                    ui,
                    width,
                    "Service starts",
                    &service.starts.to_string(),
                    "in the last 24 hours",
                    Tone::Neutral,
                );
                kit::stat(
                    ui,
                    width,
                    "Service crashes",
                    &service.crashes.to_string(),
                    if service.crashes == 0 {
                        "none in the last 24 hours"
                    } else {
                        "in the last 24 hours"
                    },
                    if service.crashes > 0 {
                        Tone::Danger
                    } else {
                        Tone::Success
                    },
                );
                let (memory, handles) = match service.last {
                    Some(last) => (hist::bytes(last.private_bytes), last.handles.to_string()),
                    None => ("—".to_owned(), "—".to_owned()),
                };
                kit::stat(
                    ui,
                    width,
                    "Service memory",
                    &memory,
                    &format!("at most {}", hist::bytes(service.peak_private_bytes)),
                    Tone::Neutral,
                );
                kit::stat(
                    ui,
                    width,
                    "Service handles",
                    &handles,
                    "open now",
                    Tone::Neutral,
                );
            });
        });
        ui.add_space(theme::SPACE_3);
        let busy = self.operation.is_some() || self.service.is_err();
        let mut act = None;
        kit::card().inner_margin(Margin::same(1)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let widths = kit::columns(
                ui.available_width(),
                &[
                    Column::Flex {
                        min: 130.0,
                        weight: 1.0,
                    },
                    Column::Fixed(110.0),
                    Column::Flex {
                        min: 120.0,
                        weight: 1.0,
                    },
                    Column::Fixed(90.0),
                    Column::Fixed(80.0),
                    Column::Fixed(110.0),
                    Column::Fixed(130.0),
                ],
            );
            kit::table_header(
                ui,
                &widths,
                &[
                    "Instance",
                    "Available",
                    "",
                    "Sign-ins",
                    "Drops",
                    "Sessions lost",
                    "Longest outage",
                ],
            );
            if view.report.instances.is_empty() {
                kit::empty_state(
                    ui,
                    Icon::Activity,
                    "No instance ran in the last 24 hours",
                    "",
                    |_| {},
                );
                return;
            }
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let count = view.report.instances.len();
                    for (index, report) in view.report.instances.iter().enumerate() {
                        let row = day_row(ui, &widths, report, index + 1 == count);
                        // One that was removed since has no page and no menu.
                        let Some(instance) = self.instances.iter().find(|i| i.name == report.name)
                        else {
                            continue;
                        };
                        if row.clicked() {
                            act = Some(Act::Show(instance.name.clone()));
                        }
                        row.context_menu(|ui| {
                            if let Some(chosen) = self.instance_menu(ui, instance, busy, true) {
                                act = Some(chosen);
                            }
                        });
                    }
                });
        });
        act
    }

    /// Everything someone else needs to look into a problem on this PC, in one zip.
    fn export_button(&mut self, ui: &mut Ui, short: bool) {
        let running = self.activity.export.is_some();
        let label = if running {
            "Exporting…"
        } else if short {
            "Export"
        } else {
            "Export diagnostics"
        };
        if kit::button_enabled(ui, !running, Kind::Secondary, None, label)
            .on_hover_text(
                "Saves the logs and this PC's graphics and Remote Desktop details as one zip \
                 in Downloads, without passwords, sign-ins or names",
            )
            .clicked()
        {
            let instances: Vec<String> = self.instances.iter().map(|i| i.name.clone()).collect();
            let service = match &self.service {
                Ok(info) => info.version.clone(),
                Err(_) => "not answering".to_owned(),
            };
            self.activity.export = Some(spawn(ui.ctx(), move || {
                crate::export::export(&instances, &service)
            }));
        }
    }

    /// Shows the exported zip in Explorer once it is written.
    pub(crate) fn finish_export(&mut self) {
        let Some(rx) = &self.activity.export else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("the export stopped; the manager's log says why".into())
            }
        };
        self.activity.export = None;
        self.notify(match result {
            Ok(path) => {
                logs::reveal(&path);
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                Notice::Info(format!("Saved {name} in Downloads."))
            }
            Err(e) => {
                tracing::warn!("cannot export the diagnostics: {e}");
                Notice::Error(format!("Couldn't export the diagnostics: {e}"))
            }
        });
    }

    /// The current logs on the clipboard as files, to paste into a message or a folder.
    fn copy_logs_button(&mut self, ui: &mut Ui) {
        let running = self.activity.copy.is_some();
        let label = if running { "Copying…" } else { "Copy logs" };
        if kit::button_enabled(ui, !running, Kind::Secondary, None, label)
            .on_hover_text(
                "Copies the newest log file of the service and of this app, to paste as two \
                 files, without passwords, sign-ins or names",
            )
            .clicked()
        {
            let instances: Vec<String> = self.instances.iter().map(|i| i.name.clone()).collect();
            self.activity.copy = Some(spawn(ui.ctx(), move || {
                crate::export::copy_logs(&instances)
            }));
        }
    }

    /// Says what was copied once the logs are on the clipboard.
    pub(crate) fn finish_copy_logs(&mut self) {
        let Some(rx) = &self.activity.copy else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("copying stopped; the manager's log says why".into())
            }
        };
        self.activity.copy = None;
        self.notify(match result {
            Ok(copied) if copied.missing.is_empty() => {
                Notice::Info(format!("Copied {}.", copied.names.join(" and ")))
            }
            Ok(copied) => Notice::Warning(format!(
                "Copied only {}. Couldn't read {}",
                copied.names.join(" and "),
                copied.missing.join("; ")
            )),
            Err(e) => {
                tracing::warn!("cannot copy the logs: {e}");
                Notice::Error(format!("Couldn't copy the logs: {e}"))
            }
        });
    }

    /// Where the logs are, the earlier runs' too, and what is written to them.
    fn log_files_menu(&mut self, ui: &mut Ui) {
        // By default a menu closes on any click in it, so opening or closing the
        // earlier runs would close it too. Picking a file still does (`file_item`).
        let stay_open =
            MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        MenuButton::new((
            kit::icon_atom(Icon::File, 14.0),
            "Log files",
            kit::icon_atom(Icon::ChevronDown, 11.0),
        ))
        .config(stay_open)
        .ui(ui, |ui| {
            ui.set_width(320.0);
            let earlier = self.activity.log.earlier_runs().clone();
            for source in [logs::Source::Service, logs::Source::Manager] {
                let i = source as usize;
                ui.add_space(theme::SPACE_1);
                ui.label(kit::eyebrow(match source {
                    logs::Source::Service => "NIM service",
                    _ => "This app",
                }))
                .on_hover_text(source.about());
                match &self.activity.log.current[i] {
                    Some(path) => file_item(ui, path, true),
                    None => {
                        ui.label(kit::muted("Not found yet"));
                    }
                }
                if !earlier[i].is_empty() {
                    egui::CollapsingHeader::new(
                        kit::muted(format!("Earlier runs ({})", earlier[i].len())).size(12.5),
                    )
                    .id_salt(("earlier-runs", i))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(160.0)
                            .show(ui, |ui| {
                                for path in &earlier[i] {
                                    file_item(ui, path, false);
                                }
                            });
                    });
                }
            }
            ui.separator();
            ui.label(kit::eyebrow("This app records"));
            self.recording_level(ui);
            ui.add_space(theme::SPACE_1);
        })
        .0
        .on_hover_text("Find the log files in Explorer, and choose what is written to them");
    }

    /// How much this app writes to its log.
    fn recording_level(&mut self, ui: &mut Ui) {
        let before = self.activity.log.manager_level;
        let choices = [logs::Level::Info, logs::Level::Debug, logs::Level::Trace]
            .map(|level| (level, level.verbosity(), ""));
        kit::segmented(ui, &mut self.activity.log.manager_level, &choices);
        if self.activity.log.manager_level == before {
            return;
        }
        let filter = match self.activity.log.manager_level {
            logs::Level::Debug => "info,nim=debug,nexus_instance_manager=debug",
            logs::Level::Trace => "info,nim=trace,nexus_instance_manager=trace",
            _ => "info",
        };
        match service::set_log_filter(filter) {
            Ok(()) => {
                if self.activity.log.filter.verbosity < self.activity.log.manager_level {
                    self.activity.log.filter.verbosity = self.activity.log.manager_level;
                }
            }
            Err(e) => {
                self.activity.log.manager_level = before;
                self.notify(Notice::Error(format!(
                    "Can't change what the app records: {e}"
                )));
            }
        }
    }

    /// The log's own filter for one kind of thing seen in it, most entries first.
    fn log_index(&mut self, ui: &mut Ui, instances: bool) {
        let log = &mut self.activity.log;
        let (seen, chosen, what, any) = if instances {
            (
                &log.instances,
                &mut log.filter.instance,
                "Instance",
                "Every instance",
            )
        } else {
            (
                &log.targets,
                &mut log.filter.target,
                "Component",
                "Every component",
            )
        };
        let name = |key: &str| {
            if instances {
                key.to_owned()
            } else {
                logs::component(key).to_owned()
            }
        };
        let on = chosen.is_some();
        let text = chosen.as_deref().map_or_else(|| what.to_owned(), &name);
        kit::combo(("log index", what))
            .selected_text(RichText::new(text).color(if on {
                theme::ACCENT_TEXT
            } else {
                theme::TEXT_BODY
            }))
            .width(136.0)
            .truncate()
            .show_ui(ui, |ui| {
                ui.set_min_width(220.0);
                if ui.selectable_label(!on, any).clicked() {
                    *chosen = None;
                }
                let mut seen: Vec<(&String, &usize)> = seen.iter().collect();
                seen.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                if seen.is_empty() {
                    ui.label(kit::muted("None seen yet"));
                }
                for (key, count) in seen {
                    let on = chosen.as_deref() == Some(key.as_str());
                    let count = kit::muted(kit::thousands(*count)).monospace().size(11.5);
                    let row = ui.add(egui::Button::selectable(on, name(key)).right_text(count));
                    if row.on_hover_text(key).clicked() {
                        *chosen = (!on).then(|| key.clone());
                    }
                }
            })
            .response
            .on_hover_text(format!(
                "Show only the entries of one {}",
                what.to_lowercase()
            ));
    }

    /// The log viewer: search, verbosity and sources across the top, the
    /// entries, and the selected entry in full.
    fn event_viewer(&mut self, ui: &mut Ui, height: f32) {
        const ROW: f32 = 26.0;
        const DETAILS: f32 = 168.0;
        // Ctrl+F goes to the search box.
        let find = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
        kit::card().inner_margin(Margin::same(0)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(height - 2.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width();

            // Toolbar.
            egui::Frame::new()
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    // Which log, and what to look for in it.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        let mut source = self.activity.log.showing().flatten();
                        if kit::segmented(
                            ui,
                            &mut source,
                            &[
                                (None, "All", "Every log together, in time order"),
                                (
                                    Some(logs::Source::Service),
                                    "Service",
                                    logs::Source::Service.about(),
                                ),
                                (
                                    Some(logs::Source::Manager),
                                    "This app",
                                    logs::Source::Manager.about(),
                                ),
                                (
                                    Some(logs::Source::History),
                                    "History",
                                    logs::Source::History.about(),
                                ),
                            ],
                        ) {
                            self.activity.log.show_only(source);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let paused = self.activity.log.paused();
                            let held = self.activity.log.held();
                            let (icon, label) = match (paused, held) {
                                (true, 0) => (Icon::Play, "Resume".to_owned()),
                                (true, held) => {
                                    (Icon::Play, format!("Resume, {} new", kit::thousands(held)))
                                }
                                (false, _) => (Icon::Pause, "Pause".to_owned()),
                            };
                            if kit::button(ui, Kind::Secondary, Some(icon), &label)
                                .on_hover_text("Holds new entries back while you read")
                                .clicked()
                            {
                                self.activity.log.set_paused(!paused);
                            }
                            let width = (ui.available_width() - 58.0).max(120.0);
                            let response = kit::search_box(
                                ui,
                                &mut self.activity.log.filter.query,
                                "Search the logs (Ctrl+F)",
                                width,
                            )
                            .on_hover_text(
                                "All the words must be there. Start one with - to leave \
                                     entries with it out.",
                            );
                            if find {
                                response.request_focus();
                            }
                        });
                    });
                    ui.add_space(theme::SPACE_2);
                    // What narrows it further, and what is in it.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        kit::select(
                            ui,
                            "log-verbosity",
                            "Level",
                            &mut self.activity.log.filter.verbosity,
                            logs::Level::ALL,
                            |l| l.verbosity().to_owned(),
                        )
                        .on_hover_text("The least serious level shown");
                        self.log_index(ui, true);
                        self.log_index(ui, false);
                        let filter = &mut self.activity.log.filter;
                        if (filter.instance.is_some() || filter.target.is_some())
                            && kit::small_link(ui, true, "Clear").clicked()
                        {
                            filter.instance = None;
                            filter.target = None;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = theme::SPACE_3;
                            for level in [logs::Level::Warn, logs::Level::Error] {
                                let n = self.activity.log.counts[level as usize];
                                let tone = if n == 0 {
                                    Tone::Neutral
                                } else {
                                    level_tone(level)
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{} {}",
                                        kit::thousands(n),
                                        level.plural()
                                    ))
                                    .size(12.5)
                                    .color(tone.colour()),
                                );
                            }
                        });
                    });
                    for (i, state) in self.activity.log.files.iter().enumerate() {
                        if let logs::FileState::Failed(e) = state {
                            ui.add_space(theme::SPACE_2);
                            let title = if i == 0 {
                                "Can't read the service's log"
                            } else {
                                "Can't read this app's log"
                            };
                            kit::callout(ui, Tone::Warning, title, |ui| {
                                ui.label(RichText::new(e).color(theme::TEXT_BODY));
                            });
                        }
                    }
                });
            self.activity.log.refresh();

            // Column headings.
            let widths = kit::columns(
                width,
                &[
                    Column::Fixed(136.0),
                    Column::Fixed(72.0),
                    Column::Fixed(80.0),
                    Column::Fixed(136.0),
                    Column::Flex {
                        min: 200.0,
                        weight: 1.0,
                    },
                ],
            );
            log_header(
                ui,
                &widths,
                &["Time", "Level", "Source", "Component", "Message"],
            );

            let selected = self.activity.log.selected_entry().cloned();
            let details = if selected.is_some() { DETAILS } else { 0.0 };
            let footer = 30.0;
            let list_height = (ui.available_height() - details - footer).max(ROW * 4.0);
            let rows = self.activity.log.shown();
            if rows == 0 {
                ui.allocate_ui_with_layout(
                    vec2(width, list_height),
                    Layout::top_down(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = theme::SPACE_1;
                        ui.add_space(list_height * 0.4);
                        if self.activity.log.total() == 0 && self.activity.log.reading() {
                            ui.spinner();
                            ui.label(kit::muted("Reading the logs…"));
                        } else if self.activity.log.total() == 0 {
                            ui.label(kit::strong("Nothing logged yet"));
                            ui.label(kit::muted(
                                "Entries appear here as soon as they are written.",
                            ));
                        } else {
                            ui.label(kit::strong("No entry matches"));
                            ui.label(kit::muted(
                                "Try fewer words, a lower level or all the logs.",
                            ));
                        }
                    },
                );
            } else {
                let mut clicked = None;
                // show_rows counts the spacing between rows; the rows touch.
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical()
                    .id_salt("log-rows")
                    .auto_shrink([false, false])
                    .max_height(list_height)
                    .min_scrolled_height(list_height)
                    .stick_to_bottom(true)
                    .show_rows(ui, ROW, rows, |ui, range| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for row in range {
                            let Some(entry) = self.activity.log.row(row) else {
                                continue;
                            };
                            let on = self.activity.log.selected == Some(entry.seq);
                            if log_row(ui, &widths, ROW, entry, on).clicked() {
                                clicked = Some(if on { None } else { Some(entry.seq) });
                            }
                        }
                    });
                if let Some(choice) = clicked {
                    self.activity.log.selected = choice;
                }
            }

            if let Some(entry) = &selected {
                self.log_details(ui, entry, DETAILS);
            }

            // Footer: how far back the list goes, how to search, and where the list is.
            let (rect, _) = ui.allocate_exact_size(vec2(width, footer), Sense::hover());
            ui.painter()
                .hline(rect.x_range(), rect.top(), Stroke::new(1.0, theme::BORDER));
            let mut bar = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect.shrink2(vec2(16.0, 0.0)))
                    .layout(Layout::right_to_left(Align::Center)),
            );
            bar.spacing_mut().item_spacing.x = theme::SPACE_2;
            if self.activity.log.paused() {
                kit::status(&mut bar, "Paused", Tone::Warning, false);
            } else if self.activity.log.reading() {
                let (done, of) = self.activity.log.read_progress();
                kit::status(
                    &mut bar,
                    &format!("Reading logs {}/{of}", done + 1),
                    Tone::Info,
                    true,
                )
                .on_hover_text(format!(
                    "{} entries read so far; new ones show live once the logs are read.",
                    kit::thousands(self.activity.log.total())
                ));
            } else {
                kit::status(&mut bar, "Live", Tone::Success, false)
                    .on_hover_text("New entries show as soon as they are written.");
            }
            bar.label(
                kit::muted(format!(
                    "{} of {} entries",
                    kit::thousands(self.activity.log.shown()),
                    kit::thousands(self.activity.log.total())
                ))
                .size(12.0),
            );
            let since = self
                .activity
                .log
                .since()
                .map(|at| format!("From {}. ", logs::when(at, now_ms())))
                .unwrap_or_default();
            bar.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{since}Newest at the bottom."))
                            .size(11.5)
                            .color(theme::TEXT_MUTED),
                    )
                    .truncate(),
                );
            });
        });
    }

    /// The selected entry in full, under the list.
    fn log_details(&mut self, ui: &mut Ui, entry: &logs::Entry, height: f32) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        ui.painter().rect_filled(rect, 0, theme::CANVAS);
        ui.painter()
            .hline(rect.x_range(), rect.top(), Stroke::new(1.0, theme::BORDER));
        let mut inner = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(vec2(16.0, 10.0)))
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut inner;
        let mut close = false;
        let mut only = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;
            // The buttons first: the words get what they leave.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = kit::icon_button(ui, Icon::Close, "Close").clicked();
                if !entry.target.is_empty()
                    && self.activity.log.filter.target.as_deref() != Some(entry.target.as_str())
                {
                    only = kit::button(ui, Kind::Ghost, None, "Only this component").clicked();
                }
                if kit::button(ui, Kind::Secondary, None, "Copy").clicked() {
                    let line = format!(
                        "{} {} {}: {}",
                        hist::utc(entry.at_ms),
                        entry.level.short(),
                        entry.target,
                        entry.message
                    );
                    ui.ctx().copy_text(line);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    kit::badge(ui, entry.level.short(), level_tone(entry.level));
                    let local = logs::local(entry.at_ms);
                    ui.label(kit::strong(format!(
                        "{}.{:03}",
                        hist::utc(local).trim_end_matches(" UTC"),
                        local.rem_euclid(1000)
                    )))
                    .on_hover_text(format!("Local time. {}", logs::utc_full(entry.at_ms)));
                    let mut from = vec![entry.source.label()];
                    if !entry.target.is_empty() {
                        from.push(&entry.target);
                    }
                    from.extend(entry.instance.as_deref());
                    // Cut off where it does not fit; egui then shows it all on hover.
                    ui.add(
                        egui::Label::new(RichText::new(from.join(" · ")).color(theme::TEXT_BODY))
                            .truncate(),
                    );
                });
            });
        });
        ui.add_space(theme::SPACE_2);
        egui::ScrollArea::vertical()
            .id_salt("log-details")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(&entry.message).monospace().color(theme::TEXT))
                        .wrap()
                        .selectable(true),
                );
            });
        if close {
            self.activity.log.selected = None;
        }
        if only {
            self.activity.log.filter.target = Some(entry.target.clone());
        }
    }
}

/// One instance's last day: its figures, and a bar of the time it was available.
fn day_row(ui: &mut Ui, widths: &[f32], report: &InstanceReport, last: bool) -> egui::Response {
    let (row, cells) = kit::table_row(ui, widths, 44.0, last);
    let response = ui.interact(
        row.rect,
        ui.scope_id().with(("day", &report.name)),
        Sense::click(),
    );
    let tone = status::availability_tone(report);
    let colour = match tone {
        Tone::Success => theme::TEXT,
        other => other.colour(),
    };
    kit::in_cell(ui, cells[0], |ui| {
        kit::dot(ui, tone);
        ui.add(egui::Label::new(kit::strong(&report.name)).truncate());
    });
    let availability = report.availability().filter(|_| report.running_now);
    let figure = |ui: &mut Ui, cell: Rect, text: String, colour: Color32| {
        kit::in_cell(ui, cell, |ui| {
            ui.label(RichText::new(text).monospace().color(colour));
        });
    };
    figure(
        ui,
        cells[1],
        availability.map_or("Stopped".to_owned(), |a| format!("{a:.2}%")),
        colour,
    );
    if let Some(availability) = availability {
        let bar = Rect::from_center_size(cells[2].center(), vec2(cells[2].width(), 4.0));
        let mut full = bar;
        full.set_width(bar.width() * (availability / 100.0).clamp(0.0, 1.0) as f32);
        ui.painter().rect_filled(bar, 2, theme::SURFACE_3);
        ui.painter().rect_filled(
            full,
            2,
            if tone == Tone::Success {
                theme::TEXT_BODY
            } else {
                colour
            },
        );
    }
    let count = |n: u32| {
        (
            n.to_string(),
            if n == 0 {
                theme::TEXT_MUTED
            } else {
                theme::TEXT
            },
        )
    };
    for (cell, n) in [
        (cells[3], report.sign_ins),
        (cells[4], report.drops),
        (cells[5], report.sessions_lost),
    ] {
        let (text, colour) = count(n);
        figure(ui, cell, text, colour);
    }
    let outage = if report.longest_outage_ms > 0 {
        hist::duration(report.longest_outage_ms)
    } else {
        "—".to_owned()
    };
    figure(ui, cells[6], outage, theme::TEXT_MUTED);
    let mut hover = hist::summary(report);
    if let Some(error) = &report.last_error {
        hover += &format!("\nlast error: {error}");
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover)
}

/// A log file in the menu; a click finds it in Explorer.
fn file_item(ui: &mut Ui, path: &std::path::Path, current: bool) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let item = if current {
        kit::menu_item(ui, true, Icon::File, &name, false)
    } else {
        ui.selectable_label(false, RichText::new(name).size(12.5))
    };
    if item
        .on_hover_text(format!("Show in Explorer\n{}", path.display()))
        .clicked()
    {
        logs::reveal(path);
        // Not `close`, which would only fold the earlier runs the file is in.
        ui.close_kind(egui::UiKind::Menu);
    }
}

fn level_tone(level: logs::Level) -> Tone {
    match level {
        logs::Level::Error => Tone::Danger,
        logs::Level::Warn => Tone::Warning,
        logs::Level::Info => Tone::Info,
        logs::Level::Debug | logs::Level::Trace => Tone::Neutral,
    }
}

/// The log list's heading row, flat across the card.
fn log_header(ui: &mut Ui, widths: &[f32], headings: &[&str]) {
    let width = widths.iter().sum::<f32>();
    let (row, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
    let painter = ui.painter();
    painter.hline(row.x_range(), row.top(), Stroke::new(1.0, theme::BORDER));
    painter.hline(row.x_range(), row.bottom(), Stroke::new(1.0, theme::BORDER));
    kit::header_text(painter, row, widths, headings);
}

/// One entry of the log list, painted directly so long lists stay quick.
fn log_row(
    ui: &mut Ui,
    widths: &[f32],
    height: f32,
    entry: &logs::Entry,
    on: bool,
) -> egui::Response {
    let width = widths.iter().sum::<f32>().max(ui.available_width());
    let (row, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    if !ui.is_rect_visible(row) {
        return response;
    }
    let hovered = response.hovered();
    let tone = level_tone(entry.level);
    let fill = if on {
        theme::SURFACE_3
    } else if hovered {
        theme::SURFACE_2
    } else {
        match entry.level {
            logs::Level::Error => tint(theme::DANGER, 16),
            logs::Level::Warn => tint(theme::WARNING, 10),
            _ => Color32::TRANSPARENT,
        }
    };
    let painter = ui.painter();
    painter.rect_filled(row, 0, fill);
    if matches!(entry.level, logs::Level::Error | logs::Level::Warn) {
        painter.vline(
            row.left() + 1.0,
            row.y_range(),
            Stroke::new(2.0, tone.colour()),
        );
    }
    painter.hline(
        row.x_range(),
        row.bottom() - 0.5,
        Stroke::new(1.0, tint(theme::BORDER, 140)),
    );
    let cells = kit::cells(row, widths);
    // Times show in local time; the UTC the logs keep is on hover.
    let response = if response.hover_pos().is_some_and(|p| cells[0].contains(p)) {
        response.on_hover_text(logs::utc_full(entry.at_ms))
    } else {
        response
    };
    let mono = egui::FontId::monospace(12.0);
    let y = row.center().y;
    // Time.
    let time = kit::one_line(
        ui,
        &logs::when(entry.at_ms, now_ms()),
        mono.clone(),
        theme::TEXT_MUTED,
        cells[0].width(),
    );
    let painter = ui.painter();
    painter.galley(
        pos2(cells[0].left(), y - time.size().y / 2.0),
        time,
        theme::TEXT_MUTED,
    );
    // Level.
    let colour = tone.colour();
    let label = painter.layout_no_wrap(
        entry.level.short().to_owned(),
        theme::semibold(10.5),
        colour,
    );
    let pill = Rect::from_min_size(
        pos2(cells[1].left(), y - 9.0),
        vec2(label.size().x + 14.0, 18.0),
    );
    let pill_fill = if tone == Tone::Neutral {
        theme::SURFACE_3
    } else {
        tint(colour, 34)
    };
    painter.rect_filled(pill, theme::RADIUS_SM, pill_fill);
    painter.galley(
        pos2(pill.left() + 7.0, y - label.size().y / 2.0),
        label,
        colour,
    );
    // Source and component.
    let source = kit::one_line(
        ui,
        entry.source.label(),
        egui::FontId::proportional(12.5),
        theme::TEXT_MUTED,
        cells[2].width(),
    );
    // History rows come from the service's history, not a code component:
    // the Source column already says so.
    let component = kit::one_line(
        ui,
        if entry.target.is_empty() || entry.source == logs::Source::History {
            "—"
        } else {
            entry.component()
        },
        theme::semibold(12.5),
        theme::TEXT_BODY,
        cells[3].width(),
    );
    let more = entry.message.contains('\n');
    let message_colour = match entry.level {
        logs::Level::Debug | logs::Level::Trace => theme::TEXT_MUTED,
        _ => theme::TEXT,
    };
    let message = kit::one_line(
        ui,
        &entry.message,
        mono,
        message_colour,
        cells[4].width() - if more { 28.0 } else { 0.0 },
    );
    let painter = ui.painter();
    painter.galley(
        pos2(cells[2].left(), y - source.size().y / 2.0),
        source,
        theme::TEXT_MUTED,
    );
    painter.galley(
        pos2(cells[3].left(), y - component.size().y / 2.0),
        component,
        theme::TEXT_BODY,
    );
    let message_width = message.size().x;
    painter.galley(
        pos2(cells[4].left(), y - message.size().y / 2.0),
        message,
        message_colour,
    );
    if more {
        painter.text(
            pos2(cells[4].left() + message_width + 8.0, y),
            Align2::LEFT_CENTER,
            "+",
            theme::semibold(12.0),
            theme::ACCENT_TEXT,
        );
    }
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if more {
        response.on_hover_text("More lines: click to see the whole entry")
    } else {
        response
    }
}
