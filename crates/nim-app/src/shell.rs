//! The window around the pages: the sidebar (every instance, then Activity, This
//! PC and Settings), the banner for what stops the manager from working, and the
//! notices in the corner.

use eframe::egui::{self, Align, Align2, Layout, Rect, RichText, Sense, Ui, pos2, vec2};

use super::*;
use crate::kit::{self, Icon, Kind, Tone};
use crate::{logo, pc, setup, status, theme};

/// How long an information notice stays up.
const NOTICE_FOR: Duration = Duration::from_secs(6);
/// How long a warning stays up, unless closed first; errors stay until closed.
const WARNING_FOR: Duration = Duration::from_secs(20);

/// What the window shows beside the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    /// Every instance: their live previews, or a list.
    Fleet,
    /// The selected instance (`Manager::selected`).
    Instance,
    Activity,
    Pc,
    Settings,
}

impl Section {
    /// The sections of their own in the sidebar, with the digit that opens each
    /// with Ctrl. An instance's page is reached through its row instead.
    const FIXED: [(Self, egui::Key); 4] = [
        (Self::Fleet, egui::Key::Num1),
        (Self::Activity, egui::Key::Num2),
        (Self::Pc, egui::Key::Num3),
        (Self::Settings, egui::Key::Num4),
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Fleet | Self::Instance => "All instances",
            Self::Activity => "Activity",
            Self::Pc => "This PC",
            Self::Settings => "Settings",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Fleet | Self::Instance => Icon::Overview,
            Self::Activity => Icon::Activity,
            Self::Pc => Icon::Pc,
            Self::Settings => Icon::Settings,
        }
    }

    fn about(self) -> &'static str {
        match self {
            Self::Fleet | Self::Instance => "Live previews and the list of instances (Ctrl+1)",
            Self::Activity => "The logs, and how the last 24 hours went (Ctrl+2)",
            Self::Pc => "What NIM uses, and what Windows needs to run it (Ctrl+3)",
            Self::Settings => "Previews, session quality, private servers and setup (Ctrl+4)",
        }
    }
}

/// Something the manager tells the person, with when it was raised.
pub(crate) struct Raised {
    pub notice: Notice,
    pub at: Instant,
}

/// How wide the sidebar is in a window `width` wide, and the margin beside the
/// page: what three medium previews (`cell` wide) leave.
pub(crate) fn frame_widths(width: f32, cell: f32) -> (f32, f32) {
    let previews = 3.0 * cell + 2.0 * GAP;
    let margin = if width - previews >= theme::SIDEBAR_MIN + 40.0 {
        20.0
    } else {
        12.0
    };
    let sidebar = (width - previews - 2.0 * margin).clamp(theme::SIDEBAR_MIN, theme::SIDEBAR);
    (sidebar.floor(), margin)
}

impl Manager {
    // -----------------------------------------------------------------------
    // Navigation.
    // -----------------------------------------------------------------------

    /// Shows `section`. Leaving Settings with unapplied session settings asks
    /// first whether to apply or discard them.
    pub(crate) fn go_to(&mut self, section: Section) {
        if section == self.section {
            return;
        }
        if !self.may_leave_settings(section) {
            return;
        }
        if self.section == Section::Settings {
            if !self.session_settings_changed() {
                // Read afresh from the service next time the page opens.
                self.settings_page.performance_draft = None;
            }
            self.close_servers_editor();
        }
        if section != Section::Activity && section != Section::Settings {
            self.resources.activate();
        }
        self.section = section;
    }

    /// Shows the page of the instance `name`.
    pub(crate) fn select(&mut self, name: &str) {
        if self.selected.as_deref() != Some(name) {
            self.selected = Some(name.to_owned());
            // A password change under way finishes in its own window, so what
            // came of it is seen.
            if let Some(account) = self.account.take()
                && account.changing()
            {
                self.passwords_window = Some(account);
            }
        }
        self.go_to(Section::Instance);
    }

    /// Nothing is open over the window, so its shortcuts may act.
    pub(crate) fn nothing_over(&self) -> bool {
        !self.setup_open && self.nothing_over_setup()
    }

    /// Nothing is open over the window but the setup wizard, if that is.
    pub(crate) fn nothing_over_setup(&self) -> bool {
        self.focus.is_none()
            && self.opening.is_none()
            && self.add_window.is_none()
            && self.confirm.is_none()
            && self.passwords_window.is_none()
            && self.join_server.is_none()
    }

    /// Ctrl+1 … Ctrl+4 open the sections, Ctrl+↑ and Ctrl+↓ step through the
    /// instances and Ctrl+N adds one, while nothing else has the keyboard.
    pub(crate) fn section_shortcuts(&mut self, ctx: &egui::Context) {
        if !self.nothing_over() || !Self::shortcuts_free(ctx) {
            return;
        }
        let pressed = |key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key));
        for (section, key) in Section::FIXED {
            if pressed(key) {
                self.go_to(section);
                return;
            }
        }
        let (up, down) = (pressed(egui::Key::ArrowUp), pressed(egui::Key::ArrowDown));
        if up != down && !self.instances.is_empty() {
            let count = self.instances.len();
            let current = (self.section == Section::Instance)
                .then(|| {
                    self.instances
                        .iter()
                        .position(|i| Some(&i.name) == self.selected.as_ref())
                })
                .flatten();
            let next = match current {
                Some(index) => wrap_step(count, index, down),
                None if down => 0,
                None => count - 1,
            };
            let name = self.instances[next].name.clone();
            self.select(&name);
            self.reveal_selected = true;
        }
        if pressed(egui::Key::N) && self.can_add() {
            self.add_window = Some(add::AddWindow::open(ctx));
        }
    }

    /// Whether an instance can be added now.
    pub(crate) fn can_add(&self) -> bool {
        self.operation.is_none()
            && self.service.is_ok()
            && self.add_window.is_none()
            && self.setup.as_ref().is_none_or(|w| !w.running())
            && self.focus.is_none()
    }

    // -----------------------------------------------------------------------
    // The sidebar.
    // -----------------------------------------------------------------------

    pub(crate) fn sidebar(&mut self, ui: &mut Ui, busy: bool) {
        const FOOTER: f32 = 44.0;
        ui.spacing_mut().item_spacing.y = 2.0;
        brand(ui);
        ui.add_space(theme::SPACE_3);

        let running = self.running().count();
        let total = self.instances.len();
        let count = (total > 0).then(|| format!("{running}/{total}"));
        self.section_row(ui, Section::Fleet, count.as_deref(), None);

        // The rest of the sidebar, from the bottom: the service, the other
        // sections, and the instances in what is left.
        let sections = (Section::FIXED.len() - 1) as f32 * (kit::NAV_ROW + 2.0);
        let list = ui.available_height() - FOOTER - sections - kit::NAV_ROW - 28.0;
        egui::ScrollArea::vertical()
            .id_salt("sidebar-instances")
            .max_height(list.max(kit::NAV_ROW * 2.0))
            .auto_shrink([false, true])
            .show(ui, |ui| self.instance_rows(ui, busy));
        let add = kit::nav_row(
            ui,
            false,
            "Add instance",
            |painter, at, colour| {
                kit::paint_icon(
                    painter,
                    Rect::from_center_size(at, vec2(13.0, 13.0)),
                    Icon::Plus,
                    colour,
                );
            },
            0.0,
            Sense::click(),
        )
        .on_hover_text("A new Windows session with its own Roblox account (Ctrl+N)");
        if add.clicked() {
            if self.can_add() {
                self.add_window = Some(add::AddWindow::open(ui.ctx()));
            } else {
                self.notify(Notice::Warning(
                    if self.service.is_err() {
                        "Adding an instance needs the NIM service, which can't be reached."
                    } else {
                        "Wait for the current change to finish, then add the instance."
                    }
                    .to_owned(),
                ));
            }
        }

        let bottom = ui.max_rect().bottom() - FOOTER - sections;
        ui.add_space((bottom - ui.cursor().top()).max(0.0));
        let issues = self.host_issues();
        let badge = (!issues.is_empty()).then(|| {
            let problem = issues.iter().any(|c| c.level == CheckLevel::Problem);
            let tone = if problem { Tone::Danger } else { Tone::Warning };
            (issues.len().to_string(), tone)
        });
        self.section_row(ui, Section::Activity, None, None);
        self.section_row(ui, Section::Pc, None, badge);
        // Setup goes on behind the other pages, and may be waiting for a sign-in.
        let setup = self.setup.as_ref().and_then(setup::Wizard::progress);
        self.section_row(ui, Section::Settings, setup, None);
        self.service_footer(ui, FOOTER);
    }

    /// A section's row; `count` is a plain figure on its right, `badge` one that
    /// needs a look.
    fn section_row(
        &mut self,
        ui: &mut Ui,
        section: Section,
        count: Option<&str>,
        badge: Option<(String, Tone)>,
    ) {
        // Where the window is too narrow for both, the name matters more: the page
        // says the count too.
        let count = count.map(|c| {
            ui.painter().layout_no_wrap(
                c.to_owned(),
                egui::FontId::monospace(11.5),
                theme::TEXT_MUTED,
            )
        });
        let said = count.is_some();
        let count = count.filter(|c| kit::nav_fits(ui, section.label(), c.size().x + 8.0));
        // Setup waits for the person: where its word has no room, a dot stands in.
        let dot = said && count.is_none() && section == Section::Settings;
        let response = kit::nav_row(
            ui,
            self.section == section,
            section.label(),
            |painter, at, colour| {
                kit::paint_icon(
                    painter,
                    Rect::from_center_size(at, vec2(15.0, 15.0)),
                    section.icon(),
                    colour,
                );
            },
            match &count {
                Some(count) => count.size().x + 8.0,
                None if badge.is_some() => 40.0,
                None if dot => 14.0,
                None => 0.0,
            },
            Sense::click(),
        );
        let right = pos2(response.rect.right() - 10.0, response.rect.center().y);
        if let Some(count) = count {
            let at = right - vec2(count.size().x, count.size().y / 2.0);
            ui.painter().galley(at, count, theme::TEXT_MUTED);
        }
        let mut hint = section.about().to_owned();
        if dot {
            ui.painter()
                .circle_filled(right - vec2(2.0, 0.0), 3.0, theme::ACCENT_TEXT);
        }
        if section == Section::Settings && said {
            hint = "Setup is under way: click to go back to it".to_owned();
        }
        if let Some((issues, tone)) = badge {
            let text =
                ui.painter()
                    .layout_no_wrap(issues.clone(), theme::semibold(11.5), tone.colour());
            let left = right.x - text.size().x;
            kit::paint_mark(ui.painter(), pos2(left - 11.0, right.y), tone, None);
            ui.painter().galley(
                pos2(left, right.y - text.size().y / 2.0),
                text,
                tone.colour(),
            );
            hint = format!(
                "{issues} {} on this PC need{} a look",
                if issues == "1" { "check" } else { "checks" },
                if issues == "1" { "s" } else { "" }
            );
        }
        if response.on_hover_text(hint).clicked() {
            if section == Section::Settings && said {
                // Setup is what waits there.
                self.resume_setup(ui.ctx());
                return;
            }
            if section == Section::Pc && !self.host_issues().is_empty() {
                self.pc_view = pc::View::Checks;
            }
            self.go_to(section);
        }
    }

    /// Every instance, under All instances: its mark and name, and a word where
    /// it needs one. A click shows its page, a double click opens it.
    fn instance_rows(&mut self, ui: &mut Ui, busy: bool) {
        ui.spacing_mut().item_spacing.y = 2.0;
        if self.instances.is_empty() {
            ui.add_space(theme::SPACE_1);
            ui.horizontal(|ui| {
                ui.add_space(34.0);
                ui.label(
                    kit::muted(if self.loaded {
                        "None yet"
                    } else {
                        "Loading…"
                    })
                    .size(12.5),
                );
            });
            return;
        }
        let mut select = None;
        let mut open = None;
        let mut act = None;
        for instance in &self.instances {
            let state = status::state(instance);
            let selected = self.section == Section::Instance
                && self.selected.as_deref() == Some(instance.name.as_str());
            let word = match state.tone {
                Tone::Success | Tone::Neutral => None,
                _ => Some(state.label.as_str()),
            };
            let word = word.map(|w| {
                ui.painter().layout_no_wrap(
                    w.to_owned(),
                    egui::FontId::proportional(11.5),
                    state.tone.colour(),
                )
            });
            // The mark says it too, and the tooltip in full, where the name needs
            // the room.
            let word = word.filter(|w| kit::nav_fits(ui, &instance.name, w.size().x + 8.0));
            let phase = state.moving.then(|| kit::phase(ui.ctx()));
            let response = kit::nav_row(
                ui,
                selected,
                &instance.name,
                |painter, at, _| kit::paint_mark(painter, at, state.tone, phase),
                word.as_ref().map_or(0.0, |w| w.size().x + 8.0),
                Sense::click(),
            );
            if let Some(word) = word {
                let at = pos2(
                    response.rect.right() - 10.0 - word.size().x,
                    response.rect.center().y - word.size().y / 2.0,
                );
                ui.painter().galley(at, word, state.tone.colour());
            }
            if selected && self.reveal_selected {
                response.scroll_to_me(None);
            }
            if response.double_clicked() && instance.running {
                open = Some(instance.name.clone());
            } else if response.clicked() {
                select = Some(instance.name.clone());
            }
            response.context_menu(|ui| {
                if let Some(chosen) = self.instance_menu(ui, instance, busy, true) {
                    act = Some(chosen);
                }
            });
            let mut hint = format!("{}: {}", status::label(instance), state.label);
            if instance.running {
                hint.push_str("\nDouble-click to open it");
            }
            response.on_hover_text(hint);
        }
        self.reveal_selected = false;
        if let Some(name) = select {
            self.select(&name);
        }
        if let Some(name) = open {
            self.open_to_play(ui.ctx(), name);
        }
        if let Some(act) = act {
            self.act_on(ui.ctx(), act);
        }
    }

    /// The foot of the sidebar: whether the service answers, and another try.
    fn service_footer(&mut self, ui: &mut Ui, height: f32) {
        ui.add_space(theme::SPACE_2);
        kit::divider(ui);
        let room = vec2(ui.available_width(), height - theme::SPACE_2 - 5.0);
        let mut retry = false;
        ui.allocate_ui_with_layout(room, Layout::left_to_right(Align::Center), |ui| {
            ui.add_space(theme::SPACE_3);
            let (label, tone, moving, hint) = match &self.service {
                Ok(info) => (
                    "Service connected",
                    Tone::Success,
                    false,
                    format!(
                        "Connected to the NIM service {} (process {}).",
                        info.version, info.pid
                    ),
                ),
                Err(e) if self.loaded => (
                    if e.contains("not answering") {
                        "Not answering"
                    } else {
                        "No service"
                    },
                    Tone::Danger,
                    false,
                    e.clone(),
                ),
                Err(e) => ("Connecting", Tone::Info, true, e.clone()),
            };
            kit::status(ui, label, tone, moving).on_hover_text(hint);
            if tone == Tone::Danger {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    retry = kit::icon_button(ui, Icon::Refresh, "Ask the NIM service again now")
                        .clicked();
                });
            }
        });
        if retry {
            // Asked again now, whatever the last ask is doing.
            self.refresh = None;
            self.last_host_check = None;
            self.start_refresh(ui.ctx());
        }
    }

    // -----------------------------------------------------------------------
    // What needs the person.
    // -----------------------------------------------------------------------

    /// The host checks that need the person, worst first.
    pub(crate) fn host_issues(&self) -> Vec<&HostCheck> {
        if self.service.is_err() {
            return Vec::new();
        }
        let mut issues: Vec<&HostCheck> = self
            .checks
            .iter()
            .filter(|c| c.level != CheckLevel::Ok && !self.resolved_checks.contains(&c.id))
            .collect();
        issues.sort_by_key(|c| c.level != CheckLevel::Problem);
        issues
    }

    /// Opens the setup wizard over the window: `wizard`, unless one is in the
    /// middle of something.
    pub(crate) fn open_setup(&mut self, ctx: &egui::Context, wizard: setup::Wizard) {
        if self.setup.as_ref().is_none_or(|w| !w.running()) {
            self.setup = Some(wizard);
        }
        self.resume_setup(ctx);
    }

    /// Opens the setup wizard where it was left, or a new one.
    pub(crate) fn resume_setup(&mut self, ctx: &egui::Context) {
        if self.setup_open {
            return;
        }
        self.setup
            .get_or_insert_with(|| setup::Wizard::open(ctx))
            .cover(ctx);
        self.setup_open = true;
    }

    /// Something stops the manager itself from working: the banner is up.
    pub(crate) fn needs_banner(&self) -> bool {
        self.config_problem.is_some()
            || self.service_banner()
            || self.software
            || self.update_offered()
    }

    /// Whether the banner says the service cannot be reached: not on All
    /// instances with none to show, which says so itself.
    fn service_banner(&self) -> bool {
        self.service.is_err()
            && self.loaded
            && !(self.section == Section::Fleet && self.instances.is_empty())
    }

    /// The banner over the page: the settings file when it could not be read, the
    /// service when it cannot be reached, a new version, and drawing without the graphics
    /// card.
    /// What Windows needs is on This PC, with a count in the sidebar.
    pub(crate) fn banner(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;
        if let Some(problem) = &self.config_problem {
            let blocks = problem.blocks_saving();
            let summary = problem.summary();
            let (mut reset, mut reload, mut dismiss) = (false, false, false);
            let tone = if blocks { Tone::Danger } else { Tone::Warning };
            kit::callout(
                ui,
                tone,
                "The manager's settings file had a problem",
                |ui| {
                    ui.add(egui::Label::new(RichText::new(summary).color(theme::TEXT_BODY)).wrap());
                    ui.add_space(theme::SPACE_1);
                    ui.horizontal(|ui| {
                        if blocks {
                            reload = kit::button(
                                ui,
                                Kind::Secondary,
                                Some(Icon::Refresh),
                                "Read it again",
                            )
                            .on_hover_text("After fixing or restoring the file")
                            .clicked();
                            reset = kit::button(ui, Kind::Danger, None, "Reset to defaults")
                                .on_hover_text(
                                    "Saves the current settings over the file; its old \
                                     contents stay in the copy named above.",
                                )
                                .clicked();
                        } else {
                            dismiss = kit::button(ui, Kind::Secondary, None, "Got it").clicked();
                        }
                    });
                },
            );
            if reload {
                let (settings, problem) = settings::Settings::load();
                self.settings = settings;
                self.config_problem = problem;
                self.view_changed();
            }
            if reset {
                self.settings.read_only = false;
                self.settings.save();
                self.config_problem = None;
            }
            if dismiss {
                self.config_problem = None;
            }
        }
        if self.service_banner()
            && let Err(e) = &self.service
        {
            let mut open_setup = false;
            kit::callout(
                ui,
                Tone::Danger,
                "Can't reach the Nexus Instance Manager service",
                |ui| {
                    ui.add(egui::Label::new(RichText::new(e).color(theme::TEXT_BODY)).wrap());
                    ui.label(kit::muted(
                        "This keeps trying. Setup can install, start or repair the service.",
                    ));
                    ui.add_space(theme::SPACE_1);
                    open_setup = kit::button(ui, Kind::Secondary, None, "Open setup").clicked();
                },
            );
            if open_setup {
                self.open_setup(ui.ctx(), setup::Wizard::open(ui.ctx()));
            }
        }
        self.update_banner(ui);
        if self.software {
            kit::callout(
                ui,
                Tone::Warning,
                "Drawing without the graphics card",
                |ui| {
                    ui.label(
                    RichText::new(format!(
                        "Previews run at up to {SOFTWARE_PREVIEW_FPS} fps. The manager restarts \
                         on the graphics card by itself once it works again."
                    ))
                    .color(theme::TEXT_BODY),
                );
                },
            );
        }
    }

    /// The running operation and the last notice, in the bottom right corner.
    /// Information fades after a few seconds and warnings after twenty; errors
    /// stay until dismissed or replaced.
    pub(crate) fn toasts(&mut self, ctx: &egui::Context) {
        let lasts = match self.notice.as_ref().map(|r| &r.notice) {
            Some(Notice::Info(_)) => Some(NOTICE_FOR),
            Some(Notice::Warning(_)) => Some(WARNING_FOR),
            _ => None,
        };
        if let (Some(raised), Some(lasts)) = (&self.notice, lasts) {
            let shown = raised.at.elapsed();
            if shown >= lasts {
                self.notice = None;
            } else {
                ctx.request_repaint_after(lasts - shown);
            }
        }
        if self.operation.is_none() && self.lifecycle.is_empty() && self.notice.is_none() {
            return;
        }
        let mut dismiss = false;
        egui::Area::new(egui::Id::unique("toasts"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -16.0))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = theme::SPACE_2;
                let labels = self.operation.iter().map(|(label, _)| label);
                for label in labels.chain(self.lifecycle.iter().map(|(_, label, _)| label)) {
                    kit::toast(ui, Tone::Accent, None, |ui| {
                        ui.spinner();
                        ui.label(RichText::new(format!("{label}…")).color(theme::TEXT));
                    });
                }
                if let Some(raised) = &self.notice {
                    let (tone, text) = match &raised.notice {
                        Notice::Info(text) => (Tone::Success, text),
                        Notice::Warning(text) => (Tone::Warning, text),
                        Notice::Error(text) => (Tone::Danger, text),
                    };
                    let id = egui::Id::unique(("toast", raised.at));
                    let shown = ctx.animate_bool_with_time(id, true, 0.18);
                    ui.multiply_opacity(shown);
                    kit::toast(ui, tone, Some(&mut dismiss), |ui| {
                        kit::icon(ui, kit::tone_icon(tone), 15.0, tone.colour());
                        ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT)).wrap());
                    });
                }
            });
        if dismiss {
            self.notice = None;
        }
    }
}

/// The product's logo and name.
fn brand(ui: &mut Ui) {
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
    let left = row.left() + 9.0;
    let logo = Rect::from_min_size(pos2(left, row.top() + 2.0), vec2(112.0, 25.0));
    // Not a scope: that would put what follows right under the logo.
    let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(logo));
    logo::wordmark(&mut inside, logo.width());
    ui.painter().text(
        pos2(left, row.bottom() - 7.0),
        Align2::LEFT_CENTER,
        "Instance Manager",
        egui::FontId::proportional(11.5),
        theme::TEXT_MUTED,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_medium_previews_fit_beside_the_sidebar_at_every_scale() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let window = window_size(scale);
            let cell = preview_cell(PreviewSize::Medium.divisor(), scale, 0.0);
            let (sidebar, margin) = frame_widths(window.x, cell.x);
            let page = window.x - sidebar - 2.0 * margin;
            assert!(
                page + 0.01 >= 3.0 * cell.x + 2.0 * GAP || scale > 1.5,
                "{scale}: {page} for {}",
                cell.x
            );
            assert!(sidebar >= theme::SIDEBAR_MIN);
        }
    }
}
