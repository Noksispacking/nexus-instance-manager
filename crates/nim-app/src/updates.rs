//! New versions: the banner that offers one, and the Updates card in Settings. The
//! service finds, downloads and installs them (nim-service's `update.rs`).

use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use nim_core::protocol::Request;
use nim_core::update::{UpdateState, UpdateStatus};

use crate::kit::{self, Icon, Kind, Tone};
use crate::{Manager, Notice, Pending, confirm, logs, service, spawn, theme};

/// How long nobody has used the window before an update may close it.
const UNUSED_FOR: Duration = Duration::from_secs(60);

/// What the manager keeps about updates.
pub struct Updates {
    /// As the service last said; `None`: it has not yet.
    pub status: Option<UpdateStatus>,
    /// A request about updates under way.
    sent: Option<Pending<Option<String>>>,
    /// The service was asked to look for a new version, as it is once each time the
    /// manager opens.
    looked: bool,
    /// The version whose banner was put away until the manager opens again.
    later: Option<String>,
    /// When the window last got any input.
    used: Instant,
    /// An install by itself was asked for: the service's refusal is not shown, and it
    /// is not asked again before then.
    alone_at: Option<Instant>,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            status: None,
            sent: None,
            looked: false,
            later: None,
            used: Instant::now(),
            alone_at: None,
        }
    }
}

impl Updates {
    fn state(&self) -> Option<&UpdateState> {
        self.status.as_ref().map(|s| &s.state)
    }

    /// The state the banner shows, if any.
    fn offered(&self) -> Option<&UpdateState> {
        self.state().filter(|state| match state {
            UpdateState::Installing { .. } => true,
            UpdateState::Ready { version } | UpdateState::Failed { version, .. } => {
                self.later.as_ref() != Some(version)
            }
            _ => false,
        })
    }
}

/// One line about where updates are, for the Settings page.
fn line(status: &UpdateStatus) -> String {
    match &status.state {
        UpdateState::Checking => "Looking for a new version…".into(),
        UpdateState::Downloading { version } => format!("Downloading {version}…"),
        UpdateState::Ready { version } => format!("{version} is ready to install."),
        UpdateState::Installing { version } => format!("Installing {version}…"),
        UpdateState::Failed { version, error } => {
            format!("{version} could not be installed. {error}")
        }
        UpdateState::Current => match (&status.problem, status.checked_at_ms) {
            (Some(problem), _) => format!("Could not look for a new version: {problem}"),
            (None, Some(at)) => format!(
                "You have the newest version. Last checked at {}.",
                logs::clock(at)
            ),
            (None, None) => "Not checked yet.".into(),
        },
    }
}

impl Manager {
    /// Sends a request about updates, unless one is under way.
    fn send_update_request(&mut self, ctx: &egui::Context, request: Request) {
        if self.updates.sent.is_none() {
            self.updates.sent = Some(spawn(ctx, move || service::change(request)));
        }
    }

    /// Takes the answers, and installs a ready update when nobody would notice.
    pub(crate) fn poll_updates(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| !i.events.is_empty()) {
            self.updates.used = Instant::now();
        }
        // Once the service answers.
        if !self.updates.looked && self.updates.status.is_some() && self.updates.sent.is_none() {
            self.updates.looked = true;
            self.send_update_request(ctx, Request::CheckForUpdate);
        }
        if let Some(rx) = &self.updates.sent
            && let Ok(result) = rx.try_recv()
        {
            self.updates.sent = None;
            if let Err(e) = result
                && self.updates.alone_at.is_none()
            {
                self.notify(Notice::Error(format!("Updates: {e}")));
            }
            self.refresh = None;
            self.start_refresh(ctx);
        }
        if self
            .updates
            .alone_at
            .is_some_and(|at| at.elapsed() >= UNUSED_FOR)
        {
            self.updates.alone_at = None;
        }
        let ready = self
            .updates
            .status
            .as_ref()
            .is_some_and(|s| s.automatic && matches!(s.state, UpdateState::Ready { .. }));
        let unused = self.updates.used.elapsed() >= UNUSED_FOR
            && self.nothing_over()
            && self.setup.is_none()
            && self.operation.is_none()
            && self.lifecycle.is_empty()
            && self.settings_page.performance_change.is_none();
        if ready
            && unused
            && self.updates.alone_at.is_none()
            && self.updates.sent.is_none()
            && !self.instances.iter().any(|i| i.running)
            && !confirm::detect(&self.instances).any()
        {
            self.updates.alone_at = Some(Instant::now());
            self.send_update_request(ctx, Request::InstallUpdate { only_if_idle: true });
        }
    }

    /// Asks first when Roblox runs anywhere: the instances reconnect, which closes it.
    fn install_update(&mut self, ctx: &egui::Context, version: &str) {
        self.guard_new_session(
            ctx,
            format!("Update to {version} now?"),
            "Nexus closes and opens again as the new version, and running instances reconnect."
                .into(),
            "Update anyway",
            confirm::Action::InstallUpdate,
            None,
        );
    }

    /// `confirm::Action::InstallUpdate`.
    pub(crate) fn send_install_update(&mut self, ctx: &egui::Context) {
        self.updates.alone_at = None;
        self.send_update_request(
            ctx,
            Request::InstallUpdate {
                only_if_idle: false,
            },
        );
    }

    pub(crate) fn update_offered(&self) -> bool {
        self.service.is_ok() && self.updates.offered().is_some()
    }

    /// The banner over the page while a new version is ready.
    pub(crate) fn update_banner(&mut self, ui: &mut Ui) {
        if !self.update_offered() {
            return;
        }
        let Some(state) = self.updates.offered().cloned() else {
            return;
        };
        let (tone, title, text, version, button) = match state {
            UpdateState::Installing { version } => (
                Tone::Accent,
                format!("Installing Nexus {version}"),
                "Nexus closes and opens again by itself.".to_owned(),
                version,
                None,
            ),
            UpdateState::Failed { version, error } => (
                Tone::Warning,
                format!("Nexus {version} could not be installed"),
                error,
                version,
                Some("Try again"),
            ),
            UpdateState::Ready { version } => (
                Tone::Accent,
                format!("Nexus {version} is ready"),
                "Nexus restarts to install it, and running instances reconnect.".to_owned(),
                version,
                Some("Restart and update"),
            ),
            _ => return,
        };
        let (mut install, mut later) = (false, false);
        let free = self.updates.sent.is_none();
        kit::callout(ui, tone, &title, |ui| {
            ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT_BODY)).wrap());
            if let Some(button) = button {
                ui.add_space(theme::SPACE_1);
                ui.horizontal(|ui| {
                    install = kit::button_enabled(ui, free, Kind::Primary, None, button).clicked();
                    later = kit::button(ui, Kind::Ghost, None, "Later").clicked();
                });
            }
        });
        if install {
            self.install_update(ui.ctx(), &version);
        } else if later {
            self.updates.later = Some(version);
        }
    }

    /// The Updates card on the About page.
    pub(crate) fn update_settings(&mut self, ui: &mut Ui) {
        let Some(status) = self.updates.status.clone().filter(|_| self.service.is_ok()) else {
            return;
        };
        let version = match &status.state {
            UpdateState::Ready { version } | UpdateState::Failed { version, .. } => {
                Some(version.clone())
            }
            _ => None,
        };
        let free = self.updates.sent.is_none()
            && !matches!(
                status.state,
                UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::Installing { .. }
            );
        let (mut check, mut install) = (false, false);
        let mut automatic = status.automatic;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            kit::card_heading(ui, "Updates", Some(&line(&status)), |ui| {
                if version.is_some() {
                    install =
                        kit::button_enabled(ui, free, Kind::Primary, None, "Restart and update")
                            .clicked();
                } else {
                    check = kit::button_enabled(
                        ui,
                        free,
                        Kind::Secondary,
                        Some(Icon::Refresh),
                        "Check for updates",
                    )
                    .clicked();
                }
            });
            ui.add_space(theme::SPACE_2);
            kit::setting_row_explained(
                ui,
                "Install updates automatically",
                None,
                "Only while no instance and no Roblox is running, because updating closes \
                 Roblox. Otherwise Nexus asks you first.",
                60.0,
                |ui| {
                    kit::toggle(ui, &mut automatic);
                },
            );
        });
        if automatic != status.automatic && self.updates.sent.is_none() {
            // Shown at once; the next refresh says what the service has.
            if let Some(shown) = &mut self.updates.status {
                shown.automatic = automatic;
            }
            self.send_update_request(ui.ctx(), Request::SetAutomaticUpdates { on: automatic });
        }
        if check {
            self.send_update_request(ui.ctx(), Request::CheckForUpdate);
        }
        if install && let Some(version) = version {
            self.install_update(ui.ctx(), &version);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(state: UpdateState) -> Updates {
        Updates {
            status: Some(UpdateStatus {
                state,
                ..UpdateStatus::default()
            }),
            ..Updates::default()
        }
    }

    #[test]
    fn a_version_put_off_is_not_offered_again_but_the_next_is() {
        let ready = |version: &str| UpdateState::Ready {
            version: version.into(),
        };
        let mut updates = with(ready("1.0.0"));
        assert!(updates.offered().is_some());
        updates.later = Some("1.0.0".into());
        assert!(updates.offered().is_none());
        updates.status = with(ready("1.0.1")).status;
        assert!(updates.offered().is_some());
        assert!(with(UpdateState::Current).offered().is_none());
        assert!(Updates::default().offered().is_none());
    }

    #[test]
    fn a_failed_check_is_said_in_place_of_the_newest_version() {
        let mut status = UpdateStatus {
            checked_at_ms: Some(0),
            ..UpdateStatus::default()
        };
        assert!(line(&status).contains("newest version"));
        status.problem = Some("GitHub answered 404".into());
        assert!(line(&status).contains("404"));
    }
}
