//! All instances: their live previews, or a list to set them up in, and what an
//! instance's controls and menus do (`Act`), wherever they are.

use eframe::egui::{self, Align, Color32, Layout, Rect, RichText, Sense, Stroke, StrokeKind, Ui};

use super::*;
use crate::kit::{self, Column, Icon, Kind, Tone};
use crate::previews::{CAPTION, PreviewCard, Sorting};
use crate::shell::Section;
use crate::{settings_page, setup, status, theme};

/// Room above the previews: the page's header, the PC's meters and the gaps.
const STRIP_GAP: f32 = theme::SPACE_3;

/// What a click on one of an instance's controls asks for.
pub(crate) enum Act {
    Start(String),
    /// Asks, then stops it.
    Stop(String),
    Resolution(String, nim_core::view::Resolution),
    /// The dialog that takes a custom screen size.
    CustomSize(String),
    /// Set up Roblox again; `true` from a menu, which always asks.
    RetrySetup(String, bool),
    /// Install Roblox with Corestrap instead, after the instance's installer failed.
    UseCorestrap(String),
    /// Leave Roblox out, after its installer failed.
    SkipSetup(String),
    /// Join the saved server `server` (its link) in the instance.
    Join {
        name: String,
        server: String,
        link: String,
    },
    Open(String),
    /// A browser signed in to the instance's Roblox account.
    Browser(String),
    Remove(String),
    /// The saved private server an instance joins (by name), or none.
    PickServer(String, Option<String>),
    /// The saved private servers, to add or change one.
    ManageServers,
    /// The dialog that joins a server: a saved one or a pasted link.
    JoinServer(String),
    /// Move `dragged` just before `target`, or after it.
    Reorder {
        dragged: String,
        target: String,
        after: bool,
    },
    /// Asks, then signs the instance's session out and starts it again.
    Restart(String),
    /// Shows the instance's page.
    Show(String),
    /// Shows the instance's entries in the log.
    Log(String),
}

/// The space between previews: Small ones sit closer, so four fit across.
fn preview_gap(size: PreviewSize) -> f32 {
    match size {
        PreviewSize::Small => theme::SPACE_2,
        PreviewSize::Medium | PreviewSize::Large => GAP,
    }
}

impl Manager {
    pub(crate) fn fleet_page(&mut self, ui: &mut Ui, busy: bool) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let running = self.running().count();
        let subtitle = match (self.instances.len(), running) {
            (0, _) if !self.loaded => "Loading…".to_owned(),
            (0, _) => "None yet".to_owned(),
            (total, running) => format!("{running} of {total} running"),
        };
        if self.instances.is_empty() {
            kit::page_header(ui, "All instances", &subtitle, |_| {});
            self.show_only(Vec::new());
            self.no_instances(ui);
            return;
        }
        let mut filter = std::mem::take(&mut self.instance_filter);
        kit::page_header(ui, "All instances", &subtitle, |ui| {
            kit::segmented(
                ui,
                &mut self.live.list,
                &[
                    (false, "Previews", "The running instances, live"),
                    (
                        true,
                        "List",
                        "Every instance, with what it joins and how it runs",
                    ),
                ],
            );
            if self.live.list {
                if kit::button(ui, Kind::Secondary, None, "Passwords")
                    .on_hover_text("See or change the Windows password of each instance's account")
                    .clicked()
                    && self.passwords_window.is_none()
                {
                    self.passwords_window = Some(crate::passwords::PasswordsWindow::open(None));
                }
                if self.instances.len() > 1 {
                    kit::search_box(ui, &mut filter, "Filter instances", 170.0);
                }
            } else if running > 0 {
                self.preview_controls(ui);
                self.grid_pager(ui);
            }
        });
        self.instance_filter = filter;
        ui.add_space(theme::SPACE_2);
        let mut chosen = None;
        for instance in &self.instances {
            if instance
                .roblox
                .as_ref()
                .is_some_and(|r| matches!(r.setup, SetupState::InstallerFailed { .. }))
            {
                chosen = installer_warning(ui, instance, busy).or(chosen);
                ui.add_space(theme::SPACE_2);
            }
        }
        if let Some(act) = chosen {
            self.act_on(ui.ctx(), act);
        }
        if self.live.list {
            self.show_only(Vec::new());
            ui.add_space(theme::SPACE_1);
            if let Some(act) = self.instance_table(ui, busy) {
                self.act_on(ui.ctx(), act);
            }
            return;
        }
        // What the PC spends while the previews run.
        self.resources.strip(ui);
        ui.add_space(STRIP_GAP);
        self.live_grid(ui);
    }

    /// The preview size and rate and the opened instance's frame cap, in one
    /// menu, and Hide previews beside it.
    fn preview_controls(&mut self, ui: &mut Ui) {
        let mut hidden = self.settings.hide_previews;
        let (icon, hint) = if hidden {
            (Icon::EyeOff, "Previews are hidden: show them again")
        } else {
            (
                Icon::Eye,
                "Hide previews: blurs every preview and stops refreshing them. An instance \
                 you open still shows live.",
            )
        };
        if kit::icon_button(ui, icon, hint).clicked() {
            hidden = !hidden;
        }
        self.set_hide_previews(hidden);
        let (mut fps, mut size, mut open_fps) = (
            self.settings.preview_fps,
            self.settings.preview_size,
            self.settings.open_fps,
        );
        let summary = format!("{} · {fps} fps", settings_page::size_name(size));
        ui.menu_button((summary, kit::icon_atom(Icon::ChevronDown, 11.0)), |ui| {
            ui.set_min_width(260.0);
            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
            let group = |ui: &mut Ui, title: &str, help: &str| {
                ui.add_space(theme::SPACE_1);
                ui.label(kit::eyebrow(title)).on_hover_text(help);
            };
            group(ui, "Preview size", settings_page::SIZE_HELP);
            let sizes = PreviewSize::ALL.map(|c| (c, settings_page::size_name(c), ""));
            kit::segmented(ui, &mut size, &sizes);
            group(ui, "Preview refresh rate", settings_page::RATE_HELP);
            fps_choice(ui, &mut fps, &PREVIEW_FPS_CHOICES);
            group(ui, "Open instance, at most", settings_page::CAP_HELP);
            fps_choice(ui, &mut open_fps, &OPEN_FPS_CHOICES);
            ui.add_space(theme::SPACE_1);
        })
        .response
        .on_hover_text("Preview size and refresh rate, and the opened instance's frame cap");
        self.set_view_settings(fps, size, open_fps);
    }

    /// With more previews than one page holds: which this page shows, and the
    /// buttons that turn it (from the grid's last frame).
    fn grid_pager(&mut self, ui: &mut Ui) {
        let pages = self.live.grid_pages;
        if pages < 2 {
            return;
        }
        let page = self.live.page.min(pages - 1);
        ui.spacing_mut().item_spacing.x = 0.0;
        if kit::icon_button(ui, Icon::ChevronRight, "Next page (→ or Page Down)").clicked() {
            self.live.page = wrap_step(pages, page, true);
        }
        let (first, last) = self.live.grid_shown;
        let running = self.running().count();
        let per_page = self.live.per_page.max(1);
        ui.scope(|ui| {
            ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::NONE;
            ui.menu_button(format!("{} of {running}", span(first, last)), |ui| {
                for to in 0..pages {
                    let from = to * per_page;
                    let label = span(from + 1, running.min(from + per_page));
                    if ui.selectable_label(to == page, label).clicked() {
                        self.live.page = to;
                    }
                }
            })
            .response
            .on_hover_text("Go to a page");
        });
        if kit::icon_button(ui, Icon::ChevronLeft, "Previous page (← or Page Up)").clicked() {
            self.live.page = wrap_step(pages, page, false);
        }
    }

    /// Saves whether previews are hidden; what is read follows (`sync_reading`).
    pub(crate) fn set_hide_previews(&mut self, hidden: bool) {
        if hidden != self.settings.hide_previews {
            self.settings.hide_previews = hidden;
            self.settings.save();
        }
    }

    /// Saves and applies preview settings that changed.
    pub(crate) fn set_view_settings(&mut self, fps: u32, size: PreviewSize, open_fps: u32) {
        if fps != self.settings.preview_fps
            || size != self.settings.preview_size
            || open_fps != self.settings.open_fps
        {
            self.settings.preview_fps = fps;
            self.settings.preview_size = size;
            self.settings.open_fps = open_fps;
            self.settings.save();
            self.view_changed();
        }
    }

    /// Live previews of the running instances, as many as fit, in pages; click one
    /// to open it.
    fn live_grid(&mut self, ui: &mut Ui) {
        let running: Vec<String> = self.running().map(str::to_owned).collect();
        if running.is_empty() {
            self.show_only(Vec::new());
            self.nothing_running(ui);
            return;
        }
        let ppp = ui.ctx().pixels_per_point();
        let divisor = self.settings.preview_size.divisor();
        // The grid gets the rest of the page; its page buttons are in the header.
        let room = ui.available_size();
        let gap = preview_gap(self.settings.preview_size);
        let cell = fitted_cell(preview_cell(divisor, ppp, CAPTION), room, ppp);
        // A hair of tolerance: at some display scales the cells fill the page to
        // the last fraction of a point.
        let fits = |room: f32, cell: f32| (((room + gap + 0.5) / (cell + gap)) as usize).max(1);
        let columns = fits(room.x, cell.x);
        let rows = fits(room.y, cell.y);
        let per_page = columns * rows;
        if per_page != self.live.per_page {
            // Keep the first preview shown on screen when the grid's shape changes
            // (window resized, preview size changed), instead of jumping to
            // whatever the same page number now holds.
            self.live.page = self.live.page * self.live.per_page / per_page;
            self.live.per_page = per_page;
        }
        let pages = running.len().div_ceil(per_page).max(1);
        // Keyboard: ← → or Page Up / Page Down turn pages, wrapping around, while
        // no instance is open and nothing else has the keyboard.
        if pages > 1 && self.nothing_over() && Self::shortcuts_free(ui.ctx()) {
            let (back, on) = ui.ctx().input_mut(|i| {
                let back = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
                    | i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp);
                let on = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
                    | i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown);
                (back, on)
            });
            if back != on {
                self.live.page = wrap_step(pages, self.live.page, on);
            }
        }
        self.live.page = self.live.page.min(pages - 1);

        let first = self.live.page * per_page;
        let visible: Vec<String> = running[first..running.len().min(first + per_page)].to_vec();
        let now = now_ms();
        let cpu_shrink = self.cpu_shrink();
        let hidden = self.settings.hide_previews;
        let focused = self.focus.as_ref().map(|f| f.name.clone());
        let busy = self.operation.is_some() || self.service.is_err();
        let mut clicked = None;
        let mut menu_act = None;
        // Large previews are centred across and down the page (one sits in the
        // middle); Small and Medium tile from the top left. Every row shares the
        // first row's indent, so the columns line up, and the height is a full
        // page of rows, so every page's grid starts at the same height.
        let offset = grid_offset(
            self.settings.preview_size,
            room,
            visible.len().min(columns),
            rows,
            cell,
            ppp,
        );
        let indent = offset.x;
        ui.add_space(offset.y);
        // The slots first; the previews are drawn in them once it is known
        // whether one is being dragged, which moves the others along.
        let mut slots: Vec<(Rect, egui::Response)> = Vec::with_capacity(visible.len());
        for row in visible.chunks(columns) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.add_space(indent);
                for _ in row {
                    slots.push(ui.allocate_exact_size(cell, Sense::click_and_drag()));
                }
            });
            ui.add_space(gap);
        }
        let rects: Vec<Rect> = slots.iter().map(|(r, _)| *r).collect();
        let sorting = Sorting::new(
            ui.ctx(),
            &rects,
            slots.iter().position(|(_, r)| r.dragged()),
            slots.iter().position(|(_, r)| r.drag_stopped()),
        );
        if let Some(landing) = sorting.landing_slot() {
            kit::drop_square(ui.painter(), rects[landing]);
        }
        for (index, (name, (_, response))) in visible.iter().zip(&slots).enumerate() {
            let instance = self.instances.iter().find(|i| &i.name == name);
            let written = if cpu_shrink {
                self.pictures.get(name).map(|s| s.written_at_ms)
            } else {
                self.live.preview_written.get(name).copied()
            };
            let card = PreviewCard {
                name,
                instance,
                // A hidden preview is old on purpose.
                stale: written
                    .filter(|w| !hidden && now - w > STALE_AFTER_MS && picture_stalled(instance))
                    .map(|w| hist::ago(now, w)),
                // The open instance is drawn live from the same texture, with
                // its own settings; its hidden preview, under the open view, is
                // left out.
                gpu: self.screen.as_ref().filter(|g| {
                    !cpu_shrink && g.shows(name) && !(hidden && focused.as_ref() == Some(name))
                }),
                picture: self.pictures.get(name),
                hidden,
            };
            let slide_id = egui::Id::unique(("reorder slide", name));
            if sorting.carries(index) {
                // The card itself, live, following the pointer from where it
                // was picked up, over everything.
                let ghost = sorting.ghost(ui.ctx(), rects[index], true);
                let ghost =
                    Rect::from_min_size(sorting.slide(ui.ctx(), slide_id, ghost.min, false), cell);
                let painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    egui::Id::unique("reorder ghost"),
                ));
                kit::lifted(&painter, ghost, theme::RADIUS_LG);
                card.paint(&painter, ghost, 0.0, ppp);
                painter.rect_stroke(
                    ghost,
                    theme::RADIUS_LG,
                    Stroke::new(2.0, theme::ACCENT_TEXT),
                    StrokeKind::Inside,
                );
            } else {
                let to = rects[sorting.slot(index)];
                let at = Rect::from_min_size(
                    sorting.slide(ui.ctx(), slide_id, to.min, sorting.animate),
                    cell,
                );
                if !ui.is_rect_visible(at) {
                    continue;
                }
                let hover = ui.ctx().animate_bool_with_time(
                    response.id,
                    response.hovered() && !sorting.active(),
                    0.12,
                );
                card.paint(ui.painter(), at, hover, ppp);
            }
            if response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                clicked = Some(name.clone());
            }
            // Right-click: what can be done with it, at hand.
            if let Some(instance) = instance {
                response.context_menu(|ui| {
                    if let Some(act) = self.instance_menu(ui, instance, busy, true) {
                        menu_act = Some(act);
                    }
                });
            }
        }
        let reorder = sorting.landing(&visible);
        self.live.grid_pages = pages;
        self.live.grid_shown = (first + 1, first + visible.len());
        self.show_only(visible);
        if let Some((dragged, target, after)) = reorder {
            self.reorder(&dragged, &target, after);
        }
        if let Some(name) = clicked {
            self.open(ui.ctx(), name);
        }
        if let Some(act) = menu_act {
            self.act_on(ui.ctx(), act);
        }
    }

    /// Previews with nothing running: the stopped instances, to start one.
    fn nothing_running(&mut self, ui: &mut Ui) {
        const SHOWN: usize = 10;
        let busy = self.operation.is_some() || self.service.is_err();
        let mut act = None;
        let stopped: Vec<&InstanceStatus> = self.instances.iter().collect();
        ui.vertical_centered(|ui| {
            ui.add_space(theme::SPACE_6);
            ui.label(
                RichText::new("Nothing is running")
                    .text_style(theme::section_style())
                    .color(theme::TEXT),
            );
            ui.add_space(theme::SPACE_4);
            ui.set_max_width(ui.available_width().min(520.0));
            kit::card().show(ui, |ui| {
                for (index, instance) in stopped.iter().take(SHOWN).enumerate() {
                    if index > 0 {
                        kit::divider(ui);
                    }
                    // Sensed before the button in it, which keeps its clicks.
                    let size = egui::vec2(ui.available_width(), 42.0);
                    let (rect, row) = ui.allocate_exact_size(size, Sense::click());
                    row.context_menu(|ui| {
                        if let Some(chosen) = self.instance_menu(ui, instance, busy, true) {
                            act = Some(chosen);
                        }
                    });
                    kit::in_cell(ui, rect, |ui| {
                        kit::dot(ui, Tone::Neutral);
                        ui.label(kit::strong(&instance.name));
                        ui.label(kit::muted(instance.resolution.label()).size(12.5));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if kit::button_enabled(
                                ui,
                                !busy && !self.instance_busy(&instance.name),
                                Kind::Secondary,
                                Some(Icon::Play),
                                "Start",
                            )
                            .clicked()
                            {
                                act = Some(Act::Start(instance.name.clone()));
                            }
                        });
                    });
                }
                if stopped.len() > SHOWN {
                    ui.add_space(theme::SPACE_2);
                    ui.label(kit::muted(format!(
                        "and {} more in the list",
                        stopped.len() - SHOWN
                    )));
                }
            });
        });
        if let Some(act) = act {
            self.act_on(ui.ctx(), act);
        }
    }

    /// No instances at all: what one is, and the two ways to make some.
    fn no_instances(&mut self, ui: &mut Ui) {
        let (mut add, mut several) = (false, false);
        let can = self.can_add();
        ui.add_space((ui.available_height() * 0.5 - 150.0).max(0.0));
        if !self.loaded {
            ui.add_space(theme::SPACE_6 * 2.0);
            kit::loading_centred(ui, "Asking the service for the instances…");
            return;
        }
        if let Err(e) = &self.service {
            let mut open_setup = false;
            kit::empty_state(
                ui,
                Icon::Warning,
                "Can't reach the Nexus Instance Manager service",
                e,
                |ui| {
                    open_setup = kit::button(ui, Kind::Primary, None, "Open setup").clicked();
                },
            );
            if open_setup {
                self.open_setup(ui.ctx(), setup::Wizard::open(ui.ctx()));
            }
            return;
        }
        kit::empty_state(ui, Icon::Overview, "Add your first instance", "", |ui| {
            add = kit::button_enabled(ui, can, Kind::Primary, Some(Icon::Plus), "Add instance")
                .clicked();
            ui.add_space(theme::SPACE_1);
            several =
                kit::button_enabled(ui, can, Kind::Ghost, None, "Set up several at once").clicked();
        });
        if add {
            self.add_window = Some(add::AddWindow::open(ui.ctx()));
        }
        if several {
            self.open_setup(ui.ctx(), setup::Wizard::open_at_instances(ui.ctx()));
        }
    }

    /// Everything that can be done with an instance, as a menu: the same one on
    /// its preview and on its row in the sidebar and every list. `elsewhere`: from
    /// outside its own page, so with the way there.
    pub(crate) fn instance_menu(
        &self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        busy: bool,
        elsewhere: bool,
    ) -> Option<Act> {
        let busy = busy || self.instance_busy(&instance.name);
        let name = &instance.name;
        let running = instance.running;
        let mut act = None;
        ui.set_min_width(230.0);
        if elsewhere {
            if running {
                if kit::menu_item(ui, self.focus.is_none(), Icon::Open, "Open", false)
                    .on_hover_text("Shows it full size, live, to play in")
                    .clicked()
                {
                    act = Some(Act::Open(name.clone()));
                }
            } else if kit::menu_item(ui, !busy, Icon::Play, "Start", false).clicked() {
                act = Some(Act::Start(name.clone()));
            }
            if matches!(instance.link, LinkStatus::Held { .. })
                && kit::menu_item(ui, !busy, Icon::Refresh, "Reconnect", false)
                    .on_hover_text(status::HELD_HINT)
                    .clicked()
            {
                act = Some(Act::Start(name.clone()));
            }
            if kit::menu_item(ui, true, Icon::Info, "Details and settings", false).clicked() {
                act = Some(Act::Show(name.clone()));
            }
            ui.separator();
            if let Some(chosen) = self.quick_settings(ui, instance, busy) {
                act = Some(chosen);
            }
            ui.separator();
        }
        if instance
            .roblox
            .as_ref()
            .is_some_and(|r| matches!(r.setup, SetupState::Ready))
            && kit::menu_item(
                ui,
                !busy && running,
                Icon::Refresh,
                "Set up Roblox again…",
                false,
            )
            .on_hover_text(
                "Installs the launcher again and writes the sign-in again, in the \
                 instance's session. Asks first.",
            )
            .on_disabled_hover_text("Start the instance first: Roblox is set up in its session")
            .clicked()
        {
            act = Some(Act::RetrySetup(name.clone(), true));
        }
        // Restart, stop and remove end what runs there, so each asks first.
        const WAIT: &str = "Wait for the current change to finish";
        if running {
            if kit::menu_item(ui, !busy, Icon::Refresh, "Restart instance…", false)
                .on_hover_text("Signs its session out and starts it again. Asks first.")
                .on_disabled_hover_text(WAIT)
                .clicked()
            {
                act = Some(Act::Restart(name.clone()));
            }
            if elsewhere
                && kit::menu_item(ui, !busy, Icon::Stop, "Stop instance…", true)
                    .on_hover_text(
                        "Signs out the instance's session; what runs there closes. Asks first.",
                    )
                    .on_disabled_hover_text(WAIT)
                    .clicked()
            {
                act = Some(Act::Stop(name.clone()));
            }
        }
        if kit::menu_item(ui, !busy, Icon::Trash, "Remove instance…", true)
            .on_hover_text("Deletes the instance and its Windows account. Asks first.")
            .on_disabled_hover_text(WAIT)
            .clicked()
        {
            act = Some(Act::Remove(name.clone()));
        }
        act
    }

    /// The part of an instance's menu that its page has as panels: its private
    /// server, browser and screen size.
    fn quick_settings(&self, ui: &mut Ui, instance: &InstanceStatus, busy: bool) -> Option<Act> {
        let name = &instance.name;
        let mut act = None;
        const START: &str = "Start the instance first";
        let can_join = !busy && crate::servers::can_join(instance);
        if kit::menu_item(ui, can_join, Icon::Play, "Join a server…", false)
            .on_hover_text(
                "Pick a saved server or paste a link, and launch it in the instance or on \
                 the main desktop",
            )
            .on_disabled_hover_text(START)
            .clicked()
        {
            act = Some(Act::JoinServer(name.clone()));
        }
        if let Some(user) = instance.roblox.as_ref().and_then(|r| r.user.as_ref())
            && kit::menu_item(ui, !busy, Icon::Globe, "Open Roblox in a browser", false)
                .on_hover_text(status::BROWSER_HINT.replace("{user}", &user.label()))
                .clicked()
        {
            act = Some(Act::Browser(name.clone()));
        }
        let shown = self.wanted_resolution(instance);
        ui.add_enabled_ui(!busy, |ui| {
            ui.menu_button((kit::icon_atom(Icon::Pc, 14.0), "Screen size"), |ui| {
                for resolution in RESOLUTIONS {
                    if ui
                        .selectable_label(resolution == shown, resolution.label())
                        .clicked()
                        && resolution != shown
                    {
                        act = Some(Act::Resolution(name.clone(), resolution));
                    }
                }
                if ui
                    .selectable_label(!shown.is_standard(), crate::resolution::CUSTOM)
                    .clicked()
                {
                    act = Some(Act::CustomSize(name.clone()));
                }
            });
        });
        ui.menu_button((kit::icon_atom(Icon::List, 14.0), "Private server"), |ui| {
            if let Some(picked) = self.server_choices(ui, instance) {
                act = Some(picked);
            }
        });
        act
    }

    /// The screen size an instance has, or will have from its next start.
    pub(crate) fn wanted_resolution(
        &self,
        instance: &InstanceStatus,
    ) -> nim_core::view::Resolution {
        self.settings
            .pending_resolutions
            .get(&instance.name)
            .copied()
            .unwrap_or(instance.resolution)
    }

    /// The saved servers to pick from for an instance, none, and the way to them.
    fn server_choices(&self, ui: &mut Ui, instance: &InstanceStatus) -> Option<Act> {
        let name = &instance.name;
        let current = self.settings.server_for(name).map(|s| s.name.as_str());
        let mut act = None;
        if ui.selectable_label(current.is_none(), "None").clicked() && current.is_some() {
            act = Some(Act::PickServer(name.clone(), None));
        }
        for server in &self.settings.servers {
            let on = current == Some(server.name.as_str());
            if ui
                .selectable_label(on, &server.name)
                .on_hover_text(&server.link)
                .clicked()
                && !on
            {
                act = Some(Act::PickServer(name.clone(), Some(server.name.clone())));
            }
        }
        ui.separator();
        let more = if self.settings.servers.is_empty() {
            "Add a private server…"
        } else {
            "Edit the saved servers…"
        };
        if ui.button(more).clicked() {
            act = Some(Act::ManageServers);
        }
        act
    }

    /// The saved private server an instance joins, as a drop-down `width` wide.
    pub(crate) fn server_select(
        &self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        width: f32,
    ) -> Option<Act> {
        let chosen = self.settings.server_for(&instance.name);
        let (text, colour) = match chosen {
            Some(server) => (server.name.as_str(), theme::TEXT),
            None => ("None", theme::TEXT_MUTED),
        };
        let mut act = None;
        ui.scope(|ui| {
            ui.set_max_width(width);
            kit::combo(("private server", &instance.name))
                .selected_text(RichText::new(text).color(colour))
                .width(width)
                .truncate()
                .show_ui(ui, |ui| act = self.server_choices(ui, instance))
        })
        .inner
        .response
        .on_hover_text(match chosen {
            Some(server) => format!("Joins “{}”\n{}", server.name, server.link),
            None => "The saved private server this instance joins".to_owned(),
        });
        act
    }

    /// The button that joins the chosen server.
    pub(crate) fn join_button(
        &self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        busy: bool,
    ) -> Option<Act> {
        let name = &instance.name;
        let chosen = self.settings.server_for(name);
        let join = kit::button_enabled(
            ui,
            !busy && instance.running && chosen.is_some(),
            Kind::Secondary,
            None,
            "Join",
        );
        let join = match chosen {
            Some(server) if instance.running => {
                join.on_hover_text(format!("Open {} in {name}'s Roblox", server.name))
            }
            Some(_) => join.on_disabled_hover_text("Start the instance first"),
            None => join.on_disabled_hover_text("Pick a server first"),
        };
        let server = chosen.filter(|_| join.clicked())?;
        Some(Act::Join {
            name: name.clone(),
            server: server.name.clone(),
            link: server.link.clone(),
        })
    }

    /// The one action that matters most now: open a running instance, start a
    /// stopped one, take back a connection that is held.
    pub(crate) fn main_action(
        &self,
        ui: &mut Ui,
        instance: &InstanceStatus,
        busy: bool,
        kind: Kind,
    ) -> Option<Act> {
        const WAIT: &str = "Wait for the current change to finish";
        let name = &instance.name;
        if matches!(instance.link, LinkStatus::Held { .. }) {
            return kit::button_enabled(ui, !busy, kind, Some(Icon::Refresh), "Reconnect")
                .on_hover_text(status::HELD_HINT)
                .on_disabled_hover_text(WAIT)
                .clicked()
                .then(|| Act::Start(name.clone()));
        }
        if instance.running {
            return kit::button(ui, kind, Some(Icon::Open), "Open")
                .on_hover_text("Shows it full size, live, to play in")
                .clicked()
                .then(|| Act::Open(name.clone()));
        }
        kit::button_enabled(ui, !busy, kind, Some(Icon::Play), "Start")
            .on_disabled_hover_text(WAIT)
            .clicked()
            .then(|| Act::Start(name.clone()))
    }

    /// Does what one of an instance's controls or menus asked for.
    pub(crate) fn act_on(&mut self, ctx: &egui::Context, act: Act) {
        match act {
            Act::Start(name) => self.start_instance(ctx, name),
            Act::Stop(name) => self.stop_instance(name),
            Act::Resolution(name, resolution) => {
                self.change_resolution(ctx, name, resolution);
            }
            Act::CustomSize(name) => {
                if let Some(instance) = self.instances.iter().find(|i| i.name == name) {
                    let current = self.wanted_resolution(instance);
                    self.custom_size = Some(crate::resolution::CustomSize::open(name, current));
                }
            }
            Act::RetrySetup(name, always) => self.retry_setup(ctx, name, always),
            Act::UseCorestrap(name) => self.perform(
                ctx,
                crate::confirm::Action::Operation {
                    label: format!("Setting up Roblox with Corestrap in {name}"),
                    requests: vec![Request::RetrySetup {
                        name,
                        launcher: Some(nim_core::roblox::CORESTRAP.to_owned()),
                    }],
                    open_after: None,
                    forget: None,
                },
            ),
            Act::SkipSetup(name) => self.perform(
                ctx,
                crate::confirm::Action::Operation {
                    label: format!("Leaving Roblox out of {name}"),
                    requests: vec![Request::SkipSetup { name }],
                    open_after: None,
                    forget: None,
                },
            ),
            Act::Join { name, server, link } => {
                // Opens Roblox in the instance's own session (no new session),
                // and the instance too, to play there.
                self.perform(
                    ctx,
                    crate::confirm::Action::Operation {
                        label: format!("Joining {server} in {name}"),
                        requests: vec![Request::JoinServer {
                            name: name.clone(),
                            link,
                        }],
                        open_after: Some(name),
                        forget: None,
                    },
                );
            }
            Act::Open(name) => {
                if self.focus.is_none() && self.opening.is_none() {
                    self.open(ctx, name);
                }
            }
            Act::Browser(name) => self.open_browser(ctx, name, None),
            Act::Remove(name) => self.remove_instance(name),
            Act::PickServer(name, server) => {
                match server {
                    Some(server) => self.settings.instance_servers.insert(name, server),
                    None => self.settings.instance_servers.remove(&name),
                };
                self.settings.save();
            }
            Act::JoinServer(name) => {
                self.join_server = Some(crate::servers::JoinServer::open(name, &self.settings));
            }
            Act::Reorder {
                dragged,
                target,
                after,
            } => self.reorder(&dragged, &target, after),
            Act::Restart(name) => self.restart_instance(name),
            Act::Show(name) => self.select(&name),
            Act::ManageServers => {
                self.settings_page.category = settings_page::Category::Servers;
                self.go_to(Section::Settings);
            }
            Act::Log(name) => {
                self.activity.view = crate::activity::View::Log;
                self.activity.log.show_only(None);
                self.activity.log.filter.instance = Some(name);
                self.go_to(Section::Activity);
            }
        }
    }

    fn instance_table(&self, ui: &mut Ui, busy: bool) -> Option<Act> {
        let filter = self.instance_filter.trim().to_lowercase();
        let shown: Vec<&InstanceStatus> = self
            .instances
            .iter()
            .filter(|i| {
                filter.is_empty()
                    || i.name.to_lowercase().contains(&filter)
                    || i.account.to_lowercase().contains(&filter)
                    || i.roblox
                        .as_ref()
                        .and_then(|r| r.user.as_ref())
                        .is_some_and(|u| u.label().to_lowercase().contains(&filter))
            })
            .collect();
        let mut act = None;
        let mut names: Vec<String> = Vec::new();
        let mut reorder = None;
        let mut show = None;
        kit::card()
            .inner_margin(egui::Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (widths, headings) = table_columns(ui.available_width());
                kit::table_header(ui, &widths, headings);
                if shown.is_empty() {
                    ui.add_space(theme::SPACE_5);
                    ui.vertical_centered(|ui| {
                        ui.label(kit::muted(format!(
                            "No instance matches “{}”.",
                            self.instance_filter.trim()
                        )));
                    });
                    ui.add_space(theme::SPACE_5);
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        // Text in the rows is not selectable, so pressing on it
                        // starts a drag of the row.
                        ui.style_mut().interaction.selectable_labels = false;
                        let count = shown.len();
                        // The rows' places first; each row is drawn in its place
                        // once it is known whether one is being dragged, which
                        // moves the others up or down.
                        let rows: Vec<(Rect, Vec<Rect>, egui::Response)> = shown
                            .iter()
                            .enumerate()
                            .map(|(index, instance)| {
                                let (row, _) =
                                    kit::table_row(ui, &widths, 56.0, index + 1 == count);
                                // Under the row's controls, which keep their
                                // clicks. It senses clicks as well as drags so
                                // a drag starts only once the pointer moves: a
                                // drag-only handle is dragged on the press, which
                                // lifted the row (controls and all) out from
                                // under a click on its ⋯ menu or buttons.
                                let handle = ui.interact(
                                    row.rect,
                                    ui.scope_id().with(("reorder", &instance.name)),
                                    Sense::click_and_drag(),
                                );
                                // No grab cursor on hover: the normal pointer
                                // until a drag starts (then "grabbing").
                                (row.rect, kit::cells(row.rect, &widths), handle)
                            })
                            .collect();
                        show = shown
                            .iter()
                            .zip(&rows)
                            .find(|(_, (_, _, handle))| handle.clicked())
                            .map(|(instance, _)| instance.name.clone());
                        // Right-click: the ⋯ menu, from anywhere on the row.
                        for (instance, (_, _, handle)) in shown.iter().zip(&rows) {
                            handle.context_menu(|ui| {
                                if let Some(a) = self.instance_menu(ui, instance, busy, true) {
                                    act = Some(a);
                                }
                            });
                        }
                        let rects: Vec<Rect> = rows.iter().map(|(r, _, _)| *r).collect();
                        let sorting = Sorting::new(
                            ui.ctx(),
                            &rects,
                            rows.iter().position(|(_, _, h)| h.dragged()),
                            rows.iter().position(|(_, _, h)| h.drag_stopped()),
                        );
                        names = shown.iter().map(|i| i.name.clone()).collect();
                        if let Some(landing) = sorting.landing_slot() {
                            kit::drop_square(ui.painter(), rects[landing].shrink(3.0));
                        }
                        for (index, (instance, (rect, cells, _))) in
                            shown.iter().zip(&rows).enumerate()
                        {
                            let slide_id = egui::Id::unique(("reorder row", &instance.name));
                            if sorting.carries(index) {
                                let ghost = sorting.ghost(ui.ctx(), *rect, false);
                                let min = sorting.slide(ui.ctx(), slide_id, ghost.min, false);
                                self.row_ghost(
                                    ui.ctx(),
                                    Rect::from_min_size(min, rect.size()),
                                    &widths,
                                    instance,
                                    busy,
                                );
                                continue;
                            }
                            let to = rects[sorting.slot(index)];
                            let min = sorting.slide(ui.ctx(), slide_id, to.min, sorting.animate);
                            let offset = min - rect.min;
                            let cells: Vec<Rect> =
                                cells.iter().map(|c| c.translate(offset)).collect();
                            if let Some(a) = self.instance_row(ui, &cells, instance, busy) {
                                act = Some(a);
                            }
                        }
                        reorder = sorting.landing(&names);
                    });
            });
        if let Some(name) = show {
            act = Some(Act::Show(name));
        }
        if let Some((dragged, target, after)) = reorder {
            act = Some(Act::Reorder {
                dragged,
                target,
                after,
            });
        }
        act
    }

    /// A copy of an instance's row at `rect`, over everything and taking no
    /// clicks: the row being dragged.
    fn row_ghost(
        &self,
        ctx: &egui::Context,
        rect: Rect,
        widths: &[f32],
        instance: &InstanceStatus,
        busy: bool,
    ) {
        egui::Area::new(egui::Id::unique("reorder row ghost"))
            .order(egui::Order::Tooltip)
            .fixed_pos(rect.min)
            .interactable(false)
            .constrain(false)
            .show(ctx, |ui| {
                ui.style_mut().interaction.selectable_labels = false;
                ui.set_clip_rect(ctx.content_rect());
                let painter = ui.painter();
                painter.add(
                    egui::epaint::Shadow {
                        offset: [0, 10],
                        blur: 28,
                        spread: 0,
                        color: Color32::from_black_alpha(160),
                    }
                    .as_shape(rect, theme::RADIUS),
                );
                painter.rect_filled(rect, theme::RADIUS, theme::SURFACE_3);
                painter.rect_stroke(
                    rect,
                    theme::RADIUS,
                    Stroke::new(2.0, theme::ACCENT_TEXT),
                    StrokeKind::Inside,
                );
                let cells = kit::cells(rect, widths);
                let _ = self.instance_row(ui, &cells, instance, busy);
            });
    }

    fn instance_row(
        &self,
        ui: &mut Ui,
        cells: &[Rect],
        instance: &InstanceStatus,
        busy: bool,
    ) -> Option<Act> {
        // Only this instance waits for its own start or stop.
        let busy = busy || self.instance_busy(&instance.name);
        let mut act = None;
        let name = &instance.name;
        let cut = |ui: &mut Ui, text: RichText| ui.add(egui::Label::new(text).truncate());
        kit::in_cell_stack(ui, cells[0], 34.0, Align::Min, |ui| {
            cut(ui, kit::strong(name));
            cut(
                ui,
                RichText::new(&instance.account)
                    .monospace()
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            )
            .on_hover_text("The instance's Windows account");
        });
        kit::in_cell_stack(ui, cells[1], 38.0, Align::Min, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            status::show(ui, instance);
            cut(
                ui,
                kit::muted(self.wanted_resolution(instance).label()).size(12.0),
            )
            .on_hover_text(if self.settings.pending_resolutions.contains_key(name) {
                "Its screen size from the next start"
            } else {
                "Its screen size"
            });
        });
        kit::in_cell_stack(ui, cells[2], 38.0, Align::Min, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let Some(roblox) = &instance.roblox else {
                ui.label(kit::muted("No Roblox account"));
                return;
            };
            let user = roblox
                .user
                .as_ref()
                .map_or_else(|| "No account".to_owned(), |u| format!("@{}", u.name));
            let about = match &roblox.user {
                Some(u) => format!("{}, installed with {}", u.label(), roblox.launcher),
                None => format!(
                    "Installed with {}. {}",
                    roblox.launcher,
                    status::NO_ACCOUNT_HINT
                ),
            };
            cut(ui, RichText::new(user).color(theme::TEXT)).on_hover_text(about);
            ui.horizontal(|ui| {
                if let Some(retry) = roblox_state(ui, instance, busy) {
                    act = Some(retry);
                }
            });
        });
        let picked = kit::in_cell(ui, cells[3], |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let picked = self.server_select(ui, instance, ui.available_width() - 54.0);
            self.join_button(ui, instance, busy).or(picked)
        });
        act = picked.or(act);
        if let [day, _] = cells[4..] {
            kit::in_cell_stack(ui, day, 34.0, Align::Min, |ui| {
                status::uptime(ui, status::report_for(&self.activity.history, name));
            });
        }
        let pressed = kit::in_cell_with(
            ui,
            cells[cells.len() - 1],
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                let mut act = None;
                kit::more_menu(ui, |ui| act = self.instance_menu(ui, instance, busy, true));
                // One visible action. Stop is in the menu, away from Open.
                self.main_action(ui, instance, busy, Kind::Secondary)
                    .or(act)
            },
        );
        pressed.or(act)
    }
}

/// The columns of the list in `room`: their widths and headings. The last 24
/// hours, which each instance's page and Activity show too, give way first.
fn table_columns(room: f32) -> (Vec<f32>, &'static [&'static str]) {
    let flex = |min| Column::Flex { min, weight: 1.0 };
    if room >= 900.0 {
        let columns = [
            flex(122.0),
            Column::Fixed(124.0),
            flex(136.0),
            Column::Fixed(216.0),
            Column::Fixed(160.0),
            Column::Fixed(166.0),
        ];
        let headings = &[
            "Instance",
            "State",
            "Roblox",
            "Private server",
            "Last 24 hours",
            "",
        ];
        return (kit::columns(room, &columns), headings);
    }
    let server = if room >= 760.0 { 216.0 } else { 158.0 };
    let columns = [
        flex(94.0),
        Column::Fixed(124.0),
        flex(118.0),
        Column::Fixed(server),
        Column::Fixed(166.0),
    ];
    let headings = &["Instance", "State", "Roblox", "Private server", ""];
    (kit::columns(room, &columns), headings)
}

/// What runs the setup of Roblox again is called, where `setup` needs it.
pub(crate) fn setup_again(setup: &SetupState) -> Option<&'static str> {
    match setup {
        SetupState::NoTemplate => Some("Set up again"),
        SetupState::Failed { .. } | SetupState::InstallerFailed { .. } => Some("Retry"),
        SetupState::Skipped => Some("Install Roblox"),
        _ => None,
    }
}

/// The warning for an instance whose Roblox installer crashed or failed, with what the
/// person can do about it. `None` when that is not so, or nothing was clicked.
pub(crate) fn installer_warning(ui: &mut Ui, instance: &InstanceStatus, busy: bool) -> Option<Act> {
    let SetupState::InstallerFailed { error, corestrap } = &instance.roblox.as_ref()?.setup else {
        return None;
    };
    let name = &instance.name;
    let mut act = None;
    let title = format!("Roblox could not be installed in {name}");
    kit::callout(ui, Tone::Warning, &title, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(format!("{}.", kit::capitalise(error))).color(theme::TEXT_BODY),
            )
            .wrap(),
        );
        ui.add_space(theme::SPACE_1);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if kit::button_enabled(ui, !busy, Kind::Primary, Some(Icon::Refresh), "Try again")
                .clicked()
            {
                act = Some(Act::RetrySetup(name.clone(), false));
            }
            if *corestrap
                && kit::button_enabled(ui, !busy, Kind::Secondary, None, "Use Corestrap instead")
                    .clicked()
            {
                act = Some(Act::UseCorestrap(name.clone()));
            }
            if kit::button_enabled(ui, !busy, Kind::Ghost, None, "Skip install").clicked() {
                act = Some(Act::SkipSetup(name.clone()));
            }
        });
    });
    act
}

/// How far the instance's Roblox is, with Retry or Set up again where the setup
/// needs one.
pub(crate) fn roblox_state(ui: &mut Ui, instance: &InstanceStatus, busy: bool) -> Option<Act> {
    let roblox = instance.roblox.as_ref()?;
    let state = status::roblox(&roblox.setup);
    let response = kit::status(ui, &state.label, state.tone, state.moving);
    if let Some(why) = state.why {
        response.on_hover_text(why);
    }
    let again = setup_again(&roblox.setup)?;
    // The instance's menu and page have it too, where there is no room here.
    let text = ui
        .painter()
        .layout_no_wrap(again.to_owned(), theme::semibold(12.5), theme::TEXT);
    if text.size().x > ui.available_width() {
        return None;
    }
    kit::small_link(ui, !busy, again)
        .clicked()
        .then(|| Act::RetrySetup(instance.name.clone(), false))
}

/// A frame rate, picked from `choices`.
fn fps_choice(ui: &mut Ui, fps: &mut u32, choices: &[u32]) {
    let labels: Vec<String> = choices.iter().map(u32::to_string).collect();
    let choices: Vec<_> = choices
        .iter()
        .zip(&labels)
        .map(|(fps, label)| (*fps, label.as_str(), ""))
        .collect();
    ui.horizontal(|ui| {
        kit::segmented(ui, fps, &choices);
        ui.label(kit::muted("fps"));
    });
}

/// Which previews a page shows: "4–6", or "7" for one alone.
fn span(first: usize, last: usize) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}–{last}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_fits_every_window_without_squeezing_its_buttons() {
        // The page's widths at 150%, 125% and 100%.
        for (room, count) in [(660.0, 5), (786.0, 5), (980.0, 6)] {
            let (widths, headings) = table_columns(room);
            assert_eq!(widths.len(), count);
            assert_eq!(headings.len(), count);
            assert!((widths.iter().sum::<f32>() - room).abs() < 0.5);
            // "Reconnect" and the menu, and "Disconnected".
            assert_eq!(widths[count - 1], 166.0);
            assert_eq!(widths[1], 124.0);
        }
    }

    #[test]
    fn a_page_of_one_preview_names_it_once() {
        assert_eq!(span(4, 6), "4–6");
        assert_eq!(span(7, 7), "7");
    }
}
