//! This PC: what NIM and its instances use of it, and what Windows has to have
//! in order for them to run.

use eframe::egui::{self, RichText, Ui};

use super::*;
use crate::confirm::{Action, Confirm};
use crate::kit::{self, Icon, Kind, Tone};
use crate::theme;

/// The two halves of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Usage,
    Checks,
}

/// What a control on the page asks for.
enum Ask {
    /// Install or repair the Remote Desktop patch.
    Repair,
    /// Turn the Remote Desktop patch on or off.
    Turn(bool),
    /// Hide a check until the manager restarts.
    Dismiss(String),
}

impl Manager {
    pub(crate) fn pc_page(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let issues = self.host_issues().len();
        let subtitle = match self.pc_view {
            View::Usage => String::new(),
            View::Checks if self.service.is_err() => "The service has to answer first".to_owned(),
            View::Checks if issues == 0 => String::new(),
            View::Checks if issues == 1 => "1 check needs a look".to_owned(),
            View::Checks => format!("{issues} checks need a look"),
        };
        kit::page_header(ui, "This PC", &subtitle, |ui| {
            kit::segmented(
                ui,
                &mut self.pc_view,
                &[
                    (
                        View::Usage,
                        "Usage",
                        "CPU, memory, graphics card, disk and network",
                    ),
                    (
                        View::Checks,
                        "Checks",
                        "The service, Windows and Remote Desktop",
                    ),
                ],
            );
            if self.pc_view == View::Usage {
                self.resources.controls(ui);
            }
        });
        ui.add_space(theme::SPACE_3);
        match self.pc_view {
            View::Usage => self.resources.usage(ui, &self.instances),
            View::Checks => {
                let ask = egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.service_panel(ui);
                        ui.add_space(theme::SPACE_3);
                        let checks = self.checks_panel(ui);
                        ui.add_space(theme::SPACE_3);
                        let patch = self.patch_panel(ui);
                        checks.or(patch)
                    })
                    .inner;
                if let Some(ask) = ask {
                    self.pc_ask(ask);
                }
            }
        }
    }

    fn pc_ask(&mut self, ask: Ask) {
        match ask {
            Ask::Dismiss(id) => {
                self.resolved_checks.insert(id);
            }
            Ask::Turn(on) => {
                let (title, body, icon, confirm) = if on {
                    (
                        "Turn the Remote Desktop patch on?",
                        "NIM patches Remote Desktop in memory, so that Windows allows several \
                         sessions at once, and restarts Remote Desktop Services. Open Remote \
                         Desktop connections drop for a moment.",
                        Icon::Refresh,
                        "Turn on",
                    )
                } else {
                    (
                        "Turn the Remote Desktop patch off?",
                        "Windows' own Remote Desktop comes back and Remote Desktop Services \
                         restarts. Open Remote Desktop connections drop, and no instance can \
                         run until you turn the patch on again.",
                        Icon::Warning,
                        "Turn off",
                    )
                };
                self.confirm = Some(Confirm::always(
                    title,
                    vec![body.to_owned()],
                    icon,
                    confirm,
                    Action::Operation {
                        label: if on {
                            "Turning the Remote Desktop patch on".into()
                        } else {
                            "Turning the Remote Desktop patch off".into()
                        },
                        requests: vec![Request::SetRdpPatch { on }],
                        open_after: None,
                        forget: None,
                    },
                ));
            }
            Ask::Repair if self.rdp_patch.wrapper.is_some() => {
                let dll = self.rdp_patch.wrapper.as_deref().unwrap_or_default();
                self.confirm = Some(Confirm::always(
                    "Close every Remote Desktop session and wrapper first",
                    vec![
                        format!(
                            "{} is in use on this PC ({dll}). Close all Remote Desktop \
                             sessions, and close or uninstall the wrapper, then continue.",
                            host::wrapper_name(dll)
                        ),
                        "NIM's own patch takes its place and Remote Desktop Services \
                         restarts. A System Restore point is made first."
                            .to_owned(),
                    ],
                    Icon::Warning,
                    "Continue",
                    Action::Operation {
                        label: "Replacing the other Remote Desktop wrapper".into(),
                        requests: vec![Request::RepairRdpPatch],
                        open_after: None,
                        forget: None,
                    },
                ));
            }
            Ask::Repair => {
                let first = !self.rdp_patch.ours;
                let mut body = vec![
                    "NIM installs or repairs its Remote Desktop patch (TermWrap) and restarts \
                     Remote Desktop Services. Open Remote Desktop connections drop for a \
                     moment; NIM reconnects its instances."
                        .to_owned(),
                ];
                if first {
                    body.push(
                        "A System Restore point is made before the first install.".to_owned(),
                    );
                }
                self.confirm = Some(Confirm::always(
                    if first {
                        "Restart Remote Desktop to install the patch?"
                    } else {
                        "Restart Remote Desktop to repair the patch?"
                    },
                    body,
                    Icon::Refresh,
                    if first { "Install patch" } else { "Repair now" },
                    Action::Operation {
                        label: if first {
                            "Installing NIM's Remote Desktop patch".into()
                        } else {
                            "Repairing NIM's Remote Desktop patch".into()
                        },
                        requests: vec![Request::RepairRdpPatch],
                        open_after: None,
                        forget: None,
                    },
                ));
            }
        }
    }

    /// The service: whether it runs, and which it is.
    fn service_panel(&self, ui: &mut Ui) {
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            kit::card_header(ui, "Nexus Instance Manager service", None, |_| {});
            match &self.service {
                Ok(info) => {
                    ui.horizontal(|ui| {
                        kit::status(ui, "Connected", Tone::Success, false);
                        ui.label(kit::muted(format!(
                            "Version {}, process {}",
                            info.version, info.pid
                        )));
                    });
                }
                Err(e) if self.loaded => {
                    kit::status(ui, "Can't be reached", Tone::Danger, false);
                    ui.add(egui::Label::new(RichText::new(e).color(theme::TEXT_BODY)).wrap());
                }
                Err(_) => {
                    kit::status(ui, "Connecting", Tone::Info, true);
                }
            }
        });
    }

    /// Every check of Windows' settings, those that need a look first, each with
    /// what puts it right.
    fn checks_panel(&self, ui: &mut Ui) -> Option<Ask> {
        let mut ask = None;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
            kit::card_header(ui, "Windows checks", None, |_| {});
            if self.checks.is_empty() || self.service.is_err() {
                if self.service.is_ok() || !self.loaded {
                    kit::loading(ui, "Asking the service…");
                } else {
                    ui.label(kit::muted("Read once the service answers."));
                }
                return;
            }
            let mut checks: Vec<&HostCheck> = self.checks.iter().collect();
            let dismissed = |c: &HostCheck| self.resolved_checks.contains(&c.id);
            checks.sort_by_key(|c| match c.level {
                CheckLevel::Ok => 3,
                _ if dismissed(c) => 2,
                CheckLevel::Problem => 0,
                _ => 1,
            });
            for check in checks {
                let ok = check.level == CheckLevel::Ok;
                let tone = match check.level {
                    CheckLevel::Ok => Tone::Success,
                    _ if dismissed(check) => Tone::Neutral,
                    CheckLevel::Problem => Tone::Danger,
                    _ => Tone::Warning,
                };
                kit::divider(ui);
                ui.add_space(theme::SPACE_1);
                let action = !ok && !dismissed(check);
                let (value, note) = if ok {
                    (check.detail.as_str(), "")
                } else {
                    ("", check.detail.as_str())
                };
                let room = if action { 200.0 } else { 0.0 };
                kit::check_row(ui, tone, &check.title, value, note, room, |ui| {
                    if check.id == host::CONCURRENT_SESSIONS && !self.rdp_patch.off {
                        let label = if self.rdp_patch.wrapper.is_some() {
                            "Replace it"
                        } else if self.rdp_patch.ours {
                            "Repair now"
                        } else {
                            "Install patch"
                        };
                        if kit::button(ui, Kind::Secondary, None, label).clicked() {
                            ask = Some(Ask::Repair);
                        }
                    }
                    // Only what the service does not fix by itself.
                    if (check.id == host::SERVICE_FILES || check.id == host::SINGLE_SESSION)
                        && kit::button(ui, Kind::Ghost, None, "Dismiss")
                            .on_hover_text("Stops counting it until the manager restarts")
                            .clicked()
                    {
                        ask = Some(Ask::Dismiss(check.id.clone()));
                    }
                });
                ui.add_space(theme::SPACE_1);
            }
        });
        ask
    }

    /// NIM's Remote Desktop patch (TermWrap): whether it is active and how to
    /// repair it now or turn it off.
    fn patch_panel(&self, ui: &mut Ui) -> Option<Ask> {
        let patch = &self.rdp_patch;
        let mut ask = None;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            kit::card_header(ui, "Several Remote Desktop sessions at once", None, |ui| {
                let mut on = !patch.off;
                kit::toggle(ui, &mut on).on_hover_text(
                    "Off, Windows' own Remote Desktop is put back and instances cannot run",
                );
                if on == patch.off {
                    ask = Some(Ask::Turn(on));
                }
            });
            let active = patch.ours && patch.files_ok && patch.loaded;
            let dll = patch.service_dll.as_deref();
            let (tone, label, state) = if active {
                (
                    Tone::Success,
                    "Active",
                    format!("Remote Desktop Services loads TermWrap {}.", patch.version),
                )
            } else if patch.off {
                (
                    Tone::Neutral,
                    "Turned off",
                    "Windows allows one session at a time, so instances cannot run.".to_owned(),
                )
            } else if let Some(dll) = &patch.wrapper {
                (
                    Tone::Danger,
                    "Another wrapper is in use",
                    format!("Remote Desktop Services loads {dll}."),
                )
            } else if patch.given_up {
                (
                    Tone::Danger,
                    "Does not work here",
                    "NIM put Windows' own Remote Desktop back and stopped trying.".to_owned(),
                )
            } else if patch.ours {
                (
                    Tone::Warning,
                    "Not active",
                    format!(
                        "Remote Desktop Services loads {}, its files are {}, TermWrap is {}.",
                        dll.unwrap_or("NIM's TermWrap"),
                        if patch.files_ok {
                            "intact"
                        } else {
                            "missing or damaged"
                        },
                        if patch.loaded { "loaded" } else { "not loaded" }
                    ),
                )
            } else {
                (
                    Tone::Warning,
                    "Not installed",
                    format!(
                        "Remote Desktop Services loads {}.",
                        dll.unwrap_or("an unknown DLL")
                    ),
                )
            };
            ui.horizontal_wrapped(|ui| {
                kit::status(ui, label, tone, false);
                ui.label(RichText::new(state).color(theme::TEXT_BODY));
            });
            let repair = if patch.wrapper.is_some() {
                "Replace it"
            } else {
                "Repair now"
            };
            if !active
                && !patch.off
                && kit::button(ui, Kind::Secondary, Some(Icon::Refresh), repair).clicked()
            {
                ask = Some(Ask::Repair);
            }
            if let Some(previous) = &patch.previous_dll {
                ui.label(kit::muted(format!("ServiceDll before NIM: {previous}")).size(12.5));
            }
            if let Some(last) = &patch.last {
                let mut line = format!("Last change: {}", last.action);
                if let Some(sequence) = last.restore_point {
                    line.push_str(&format!(", System Restore point #{sequence}"));
                }
                if let Some(detail) = &last.detail {
                    line.push_str(&format!(" ({detail})"));
                }
                ui.label(kit::muted(line).size(12.5));
            }
        });
        ask
    }
}
