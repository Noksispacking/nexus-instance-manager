//! Every action that can close Roblox, end what runs in an instance or lose
//! work goes through here: it looks for Roblox at that moment and asks with the
//! shared dialog (`confirm`) when it should, or goes straight ahead when it
//! cannot close anything. See `confirm` for why a new session matters.

use eframe::egui;
use nim_core::performance::Setting;
use nim_core::protocol::Request;
use nim_core::view::Resolution;

use crate::confirm::{self, Action, Answer, Confirm, RobloxRunning};
use crate::kit::Icon;
use crate::shell::Section;
use crate::{Manager, Notice, service, spawn};

/// What to do once the running operation has succeeded.
#[derive(Debug, Clone)]
pub enum Followup {
    /// The instance was removed: forget what the manager kept for it.
    Forget(String),
}

impl Manager {
    /// Asks before `action` when Roblox runs anywhere, since it starts, adds or
    /// reconnects a session; does it at once otherwise.
    pub(crate) fn guard_new_session(
        &mut self,
        ctx: &egui::Context,
        title: String,
        what: String,
        confirm_label: &str,
        action: Action,
        alternative: Option<(String, Action)>,
    ) {
        let roblox = confirm::detect(&self.instances);
        if !roblox.any() {
            self.perform(ctx, action);
            return;
        }
        if self.skip_session_confirm {
            self.perform(ctx, action);
            self.notify(Notice::Warning(format!(
                "Roblox is closing in: {}.",
                roblox.places().join(", ")
            )));
            return;
        }
        let mut dialog = Confirm::new_session(title, what, confirm_label, action, roblox);
        if let Some((label, action)) = alternative {
            dialog = dialog.with_alternative(label, action);
        }
        self.confirm = Some(dialog);
    }

    /// Does what a dialog's button (or an action that needed no asking) stands for.
    pub(crate) fn perform(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Operation {
                label,
                requests,
                open_after,
                forget,
            } => {
                // A start or stop runs beside the other operation and has no
                // follow-up, so it leaves that operation's alone.
                let alongside = crate::lifecycle_target(&requests).is_some();
                if self.run_operation(ctx, label, requests) {
                    if !alongside {
                        self.followup = forget.map(Followup::Forget);
                    }
                    if let Some(name) = open_after {
                        self.open_to_play(ctx, name);
                    }
                }
            }
            Action::ApplySettings { then } => {
                if self.apply_session_settings(ctx)
                    && let Some(section) = then
                {
                    self.section = section;
                }
            }
            Action::DiscardSettings { then } => {
                self.discard_session_settings();
                self.section = then;
            }
            Action::InstallUpdate => self.send_install_update(ctx),
            Action::AddProceed => {
                if let Some(window) = &mut self.add_window {
                    window.proceed();
                }
            }
            Action::WizardProceed => {
                if let Some(wizard) = &mut self.setup {
                    wizard.proceed();
                }
            }
            Action::ResolutionLater { name, resolution } => {
                self.settings
                    .pending_resolutions
                    .insert(name.clone(), resolution);
                self.settings.save();
                self.notify(Notice::Info(format!(
                    "{name} changes to {} the next time you start it.",
                    resolution.label()
                )));
            }
        }
    }

    /// The confirmation dialog, while one is open; drawn over everything.
    pub(crate) fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.confirm else {
            return;
        };
        match dialog.show(ctx) {
            Answer::Open => {}
            Answer::Cancel => self.confirm = None,
            Answer::Do(action, skip_next) => {
                // Gone before the action runs, so it cannot run twice.
                self.confirm = None;
                if skip_next {
                    self.skip_session_confirm = true;
                }
                self.perform(ctx, action);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Instances.
    // -----------------------------------------------------------------------

    /// Starts `name`, with a screen size kept for its next start.
    pub(crate) fn start_instance(&mut self, ctx: &egui::Context, name: String) {
        let mut requests = Vec::new();
        let pending = self.settings.pending_resolutions.get(&name).copied();
        if let Some(resolution) = pending {
            requests.push(Request::SetResolution {
                name: name.clone(),
                resolution,
            });
        }
        requests.push(Request::StartInstance { name: name.clone() });
        let what = match pending {
            Some(resolution) => format!(
                "Starting {name} signs in its Windows session and connects to it, at {} \
                 as you chose.",
                resolution.label()
            ),
            None => format!("Starting {name} signs in its Windows session and connects to it."),
        };
        self.guard_new_session(
            ctx,
            format!("Start {name}?"),
            what,
            "Start anyway",
            Action::Operation {
                label: format!("Starting {name}"),
                requests,
                open_after: None,
                forget: None,
            },
            None,
        );
    }

    /// Asks, then stops `name`: its session signs out and what runs there closes.
    pub(crate) fn stop_instance(&mut self, name: String) {
        let roblox = confirm::detect(&self.instances);
        let mut requests = vec![Request::StopInstance { name: name.clone() }];
        if let Some(&resolution) = self.settings.pending_resolutions.get(&name) {
            // Stopped, it can take its new size without a reconnect.
            requests.push(Request::SetResolution {
                name: name.clone(),
                resolution,
            });
        }
        let mut dialog = Confirm::always(
            format!("Stop {name}?"),
            vec![
                format!(
                    "This signs out {name}'s Windows session. Roblox and anything else \
                     running there closes. Other instances and this PC's desktop carry on."
                ),
                "Start it again any time from its page or the list.".to_owned(),
            ],
            Icon::Stop,
            "Stop instance",
            Action::Operation {
                label: format!("Stopping {name}"),
                requests,
                open_after: None,
                forget: None,
            },
        );
        if roblox.in_instance(&name) {
            dialog = dialog.with_roblox(RobloxRunning {
                instances: vec![name],
                ..roblox_unknown_kept(&roblox)
            });
        }
        self.confirm = Some(dialog);
    }

    /// Asks, then restarts `name`: its session signs out and a new one signs
    /// in, which closes Roblox there and, as any new session does, everywhere
    /// else too. A screen size kept for its next start is applied in between.
    pub(crate) fn restart_instance(&mut self, name: String) {
        let roblox = confirm::detect(&self.instances);
        let mut requests = vec![Request::StopInstance { name: name.clone() }];
        if let Some(&resolution) = self.settings.pending_resolutions.get(&name) {
            requests.push(Request::SetResolution {
                name: name.clone(),
                resolution,
            });
        }
        requests.push(Request::StartInstance { name: name.clone() });
        let mut dialog = Confirm::always(
            format!("Restart {name}?"),
            vec![
                format!(
                    "This signs out {name}'s Windows session and signs it in again. \
                     Roblox and anything else running there closes."
                ),
                "Signing in makes a new session, and Roblox closes in every session \
                 when one appears: in every instance, and on this PC's own desktop."
                    .to_owned(),
            ],
            Icon::Refresh,
            "Restart instance",
            Action::Operation {
                label: format!("Restarting {name}"),
                requests,
                open_after: None,
                forget: None,
            },
        );
        if roblox.any() {
            dialog = dialog.with_roblox(roblox);
        }
        self.confirm = Some(dialog);
    }

    /// Changes `name`'s screen size: at once when it is stopped (nothing
    /// reconnects); when it runs, it reconnects, so with Roblox open anywhere
    /// it asks, offering to keep the size for the next start instead.
    pub(crate) fn change_resolution(
        &mut self,
        ctx: &egui::Context,
        name: String,
        resolution: Resolution,
    ) {
        let running = self.instances.iter().any(|i| i.name == name && i.running);
        let current = self
            .instances
            .iter()
            .find(|i| i.name == name)
            .map(|i| i.resolution);
        if current == Some(resolution) {
            // Back to the size it has: drop a size kept for later.
            if self.settings.pending_resolutions.remove(&name).is_some() {
                self.settings.save();
            }
            return;
        }
        let label = format!("Changing {name} to {}", resolution.label());
        let request = Request::SetResolution {
            name: name.clone(),
            resolution,
        };
        if self.settings.pending_resolutions.remove(&name).is_some() {
            self.settings.save();
        }
        if !running {
            self.run_operation(ctx, label, vec![request]);
            return;
        }
        self.guard_new_session(
            ctx,
            format!("Change {name} to {} now?", resolution.label()),
            format!(
                "{name} is running, so it has to reconnect at the new size; its screen \
                 goes blank for a moment. Or keep the new size for the next time you \
                 start it, and nothing closes now."
            ),
            "Apply now",
            Action::Operation {
                label,
                requests: vec![request],
                open_after: None,
                forget: None,
            },
            Some((
                "Apply at next start".to_owned(),
                Action::ResolutionLater {
                    name: name.clone(),
                    resolution,
                },
            )),
        );
    }

    /// Asks, then installs `name`'s Roblox launcher again and writes its
    /// sign-in again. `always`: ask even when Roblox is not running there (the
    /// menu item, for a setup that is fine); the Retry link after a failed
    /// setup asks only when Roblox runs there.
    pub(crate) fn retry_setup(&mut self, ctx: &egui::Context, name: String, always: bool) {
        let roblox = confirm::detect(&self.instances);
        let action = Action::Operation {
            label: format!("Setting up Roblox again in {name}"),
            requests: vec![Request::RetrySetup { name: name.clone() }],
            open_after: None,
            forget: None,
        };
        let here = roblox.in_instance(&name);
        if !always && !here {
            self.perform(ctx, action);
            return;
        }
        let mut dialog = Confirm::always(
            format!("Set up Roblox again in {name}?"),
            vec![
                format!(
                    "NIM installs the Roblox launcher again (latest version) and writes \
                     the Roblox sign-in again, inside {name}'s session. It takes a minute \
                     or two."
                ),
                format!(
                    "Roblox in {name} closes while this runs. No new session is made, so \
                     other instances and this PC's desktop are not affected."
                ),
            ],
            Icon::Refresh,
            "Set up again",
            action,
        );
        if here {
            dialog = dialog.with_roblox(RobloxRunning {
                instances: vec![name],
                ..roblox_unknown_kept(&roblox)
            });
        }
        self.confirm = Some(dialog);
    }

    /// Asks, then removes `name` for good.
    pub(crate) fn remove_instance(&mut self, name: String) {
        let roblox = confirm::detect(&self.instances);
        let mut dialog = Confirm::always(
            format!("Remove {name}?"),
            vec![format!(
                "This signs out its session and permanently deletes the Windows account \
                 {}, its profile folder and its stored password.",
                self.instances.iter().find(|i| i.name == name).map_or_else(
                    || nim_core::instance::account_name(&name),
                    |i| i.account.clone()
                )
            )],
            Icon::Trash,
            "Remove instance",
            Action::Operation {
                label: format!("Removing {name}"),
                requests: vec![Request::RemoveInstance { name: name.clone() }],
                open_after: None,
                forget: Some(name.clone()),
            },
        )
        .with_warning("This can't be undone.");
        if roblox.in_instance(&name) {
            dialog = dialog.with_roblox(RobloxRunning {
                instances: vec![name.clone()],
                ..roblox_unknown_kept(&roblox)
            });
        }
        self.confirm = Some(dialog);
    }

    /// Runs `followup` once the operation it belongs to succeeded.
    pub(crate) fn follow_up(&mut self, succeeded: bool) {
        let Some(followup) = self.followup.take() else {
            return;
        };
        if !succeeded {
            return;
        }
        match followup {
            Followup::Forget(name) => {
                #[cfg(windows)]
                crate::clipfiles::forget_instance(&name);
                self.settings.forget_instance(&name);
                self.settings.save();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Settings page.
    // -----------------------------------------------------------------------

    /// The Settings page's session settings differ from what the service keeps.
    pub(crate) fn session_settings_changed(&self) -> bool {
        match (
            &self.settings_page.performance_draft,
            &self.settings_page.performance,
        ) {
            (Some(draft), Some(state)) => {
                *draft != state.wanted || self.settings_page.video_draft != state.video
            }
            _ => false,
        }
    }

    /// Applying the draft would make running instances reconnect.
    fn apply_reconnects(&self) -> bool {
        let (Some(draft), Some(state)) = (
            &self.settings_page.performance_draft,
            &self.settings_page.performance,
        ) else {
            return false;
        };
        let windows = Setting::ALL.iter().any(|&setting| {
            !setting.needs_restart()
                && (setting.wanted(draft) != setting.wanted(&state.wanted)
                    || setting
                        .wanted(draft)
                        .is_some_and(|w| w != state.is_on(setting)))
        });
        let decode = self.settings_page.video_draft.decode_gpu != state.video.decode_gpu;
        let running = self.instances.iter().any(|i| i.running);
        running && (windows || decode)
    }

    /// The Apply button: asks first when applying reconnects instances while
    /// Roblox runs. `then`: the page to show afterwards.
    pub(crate) fn request_apply(&mut self, ctx: &egui::Context, then: Option<Section>) {
        if self.apply_reconnects() {
            self.guard_new_session(
                ctx,
                "Apply session settings?".to_owned(),
                "These settings are read when a connection is made, so every running \
                 instance reconnects to use them."
                    .to_owned(),
                "Apply and reconnect",
                Action::ApplySettings { then },
                None,
            );
        } else {
            self.perform(ctx, Action::ApplySettings { then });
        }
    }

    /// Sends the draft to the service; false when there was nothing to send.
    fn apply_session_settings(&mut self, ctx: &egui::Context) -> bool {
        let Some(draft) = self.settings_page.performance_draft else {
            return false;
        };
        if self.settings_page.performance_change.is_some() {
            return false;
        }
        self.notice = None;
        let (windows_changed, video) = match &self.settings_page.performance {
            Some(state) => (
                draft != state.wanted,
                (self.settings_page.video_draft != state.video)
                    .then(|| self.settings_page.video_draft.clone()),
            ),
            None => (true, None),
        };
        self.settings_page.performance_change = Some(spawn(ctx, move || {
            let mut state = None;
            if windows_changed {
                state = Some(service::set_performance(draft)?);
            }
            if let Some(video) = video {
                state = Some(service::set_video_devices(video)?);
            }
            state.ok_or_else(|| "nothing to apply".to_string())
        }));
        true
    }

    pub(crate) fn discard_session_settings(&mut self) {
        if let Some(state) = &self.settings_page.performance {
            self.settings_page.performance_draft = Some(state.wanted);
            self.settings_page.video_draft = state.video.clone();
        } else {
            self.settings_page.performance_draft = None;
        }
    }

    /// Leaving the Settings page with unapplied session settings: asks whether
    /// to apply them, discard them or stay. True when the page may change now.
    pub(crate) fn may_leave_settings(&mut self, to: Section) -> bool {
        if self.section != Section::Settings
            || to == Section::Settings
            || self.settings_page.performance_change.is_some()
            || !self.session_settings_changed()
        {
            return true;
        }
        if self.confirm.is_some() {
            return false;
        }
        let mut dialog = Confirm::always(
            "Apply your session settings?",
            vec![
                "You changed session settings on this page and haven't applied them yet."
                    .to_owned(),
            ],
            Icon::Settings,
            "Apply",
            Action::ApplySettings { then: Some(to) },
        )
        .with_alternative("Discard changes", Action::DiscardSettings { then: to })
        .with_cancel("Keep editing");
        dialog.tone = crate::kit::Tone::Accent;
        dialog.confirm.1 = false;
        dialog.kind = confirm::Topic::Unsaved;
        self.confirm = Some(dialog);
        false
    }
}

/// Keeps "could not check" from `roblox` in a list made for one instance.
fn roblox_unknown_kept(roblox: &RobloxRunning) -> RobloxRunning {
    RobloxRunning {
        instances: Vec::new(),
        elsewhere: false,
        unknown: roblox.unknown,
    }
}
