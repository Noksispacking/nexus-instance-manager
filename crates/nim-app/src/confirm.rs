//! Asking before anything that can close Roblox or can't be undone.
//!
//! Windows makes a new session for every RDP connection, a plain reconnect
//! included, and Roblox exits in *every* session when one appears: in each
//! instance and on this PC's own desktop alike. So every action that starts,
//! adds or reconnects a session goes through `Manager::guard`, which looks for
//! Roblox at that moment and, when it is running anywhere, asks first with the
//! one dialog here, listing where it would close. Stopping, setting Roblox up
//! again and removing ask every time, since they end what runs in an instance.
//!
//! Nothing is done until the dialog's action is pressed, and the dialog is
//! gone before the action starts, so it cannot run twice.

use eframe::egui::{self, RichText};
use nim_core::protocol::{InstanceStatus, Request};
use nim_core::view::Resolution;

use crate::kit::{self, Icon, Kind, Tone};
use crate::shell::Section;
use crate::theme;

/// Roblox's game client, the process that closes when a session appears.
pub const ROBLOX_PROCESSES: &[&str] = &["RobloxPlayerBeta.exe"];

/// Where Roblox is running right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RobloxRunning {
    /// The instances it runs in, in the manager's order.
    pub instances: Vec<String>,
    /// It also runs in a session that is no instance's: this PC's own desktop,
    /// or a browser sign-in's.
    pub elsewhere: bool,
    /// The process list could not be read: it may be running anywhere.
    pub unknown: bool,
}

impl RobloxRunning {
    pub fn any(&self) -> bool {
        self.unknown || self.elsewhere || !self.instances.is_empty()
    }

    /// Roblox runs in this instance (or might: the list could not be read).
    pub fn in_instance(&self, name: &str) -> bool {
        self.unknown || self.instances.iter().any(|n| n == name)
    }

    /// Names the places Roblox runs, for the dialog's list.
    pub fn places(&self) -> Vec<String> {
        if self.unknown {
            return vec!["NIM could not check where Roblox is running".to_owned()];
        }
        let mut places = self.instances.clone();
        if self.elsewhere {
            places.push("This PC's own desktop (or another session)".to_owned());
        }
        places
    }
}

/// Maps the Windows sessions that run Roblox to the instances that own them.
pub fn running_in(sessions: &[u32], instances: &[InstanceStatus]) -> RobloxRunning {
    let mut running = RobloxRunning::default();
    for &session in sessions {
        match instances
            .iter()
            .find(|i| i.session.as_ref().is_some_and(|s| s.id == session))
        {
            Some(instance) => {
                if !running.instances.contains(&instance.name) {
                    running.instances.push(instance.name.clone());
                }
            }
            // Session 0 runs services, never a game.
            None if session != 0 => running.elsewhere = true,
            None => {}
        }
    }
    // The manager's order, not the sessions'.
    running.instances.sort_by_key(|name| {
        instances
            .iter()
            .position(|i| &i.name == name)
            .unwrap_or(usize::MAX)
    });
    running
}

/// Looks for Roblox in every session now. Reads the system's process list, a
/// few milliseconds; when it cannot be read, Roblox is taken to be running.
pub fn detect(instances: &[InstanceStatus]) -> RobloxRunning {
    #[cfg(windows)]
    {
        match nim_win::resources::sessions_running(ROBLOX_PROCESSES) {
            Ok(sessions) => running_in(&sessions, instances),
            Err(e) => {
                tracing::warn!("could not list processes to look for Roblox: {e}");
                RobloxRunning {
                    unknown: true,
                    ..RobloxRunning::default()
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = instances;
        RobloxRunning::default()
    }
}

/// What a dialog's button does once pressed.
#[derive(Debug, Clone)]
pub enum Action {
    /// Install the downloaded update (`Request::InstallUpdate`).
    InstallUpdate,
    /// Runs `requests` one after the other, as one operation named `label`;
    /// then opens `open_after`, if given (joining a server, to play there).
    Operation {
        label: String,
        requests: Vec<Request>,
        open_after: Option<String>,
        /// An instance this removes: what the manager keeps for it is
        /// forgotten once it succeeds.
        forget: Option<String>,
    },
    /// Applies the Settings page's session settings, then goes to `then`.
    ApplySettings { then: Option<Section> },
    /// Drops the Settings page's unapplied edits and goes to `then`.
    DiscardSettings { then: Section },
    /// Lets the Add instance window go on to sign-in, or add.
    AddProceed,
    /// Lets the setup wizard go on with what it asked about.
    WizardProceed,
    /// Keeps a new resolution for `name`, used the next time it starts.
    ResolutionLater {
        name: String,
        resolution: Resolution,
    },
}

/// What the dialog is about, which decides whether "Don't ask again" may be
/// offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    /// A new session or reconnect, which closes Roblox in every session.
    NewSession,
    /// Ends or changes what runs in one instance, or can't be undone: always asked.
    Always,
    /// Unsaved edits.
    Unsaved,
}

/// One dialog asking before an action.
pub struct Confirm {
    pub kind: Topic,
    pub tone: Tone,
    pub icon: Icon,
    pub title: String,
    /// What happens, a paragraph each.
    pub body: Vec<String>,
    /// Where Roblox closes, when it is running somewhere it would.
    pub roblox: Option<RobloxRunning>,
    /// A last line in red, such as "This can't be undone."
    pub warning: Option<String>,
    /// The main button: its label, whether it is destructive, and what it does.
    pub confirm: (String, bool, Action),
    /// A second way through, such as "Apply at next start".
    pub alternative: Option<(String, Action)>,
    /// The button that leaves things as they are.
    pub cancel: String,
    /// The "Don't ask again" box's state.
    skip_next: bool,
}

/// What came of the dialog this frame.
pub enum Answer {
    Open,
    Cancel,
    /// `skip_next`: don't ask about new sessions again until the manager closes.
    Do(Action, bool),
}

impl Confirm {
    /// Asks before something that makes a session or reconnects one while
    /// Roblox runs in `roblox`.
    pub fn new_session(
        title: impl Into<String>,
        what: impl Into<String>,
        confirm: impl Into<String>,
        action: Action,
        roblox: RobloxRunning,
    ) -> Self {
        Self {
            kind: Topic::NewSession,
            tone: Tone::Warning,
            icon: Icon::Warning,
            title: title.into(),
            body: vec![
                what.into(),
                "Windows closes the Roblox games that are open now when it does this.".to_owned(),
            ],
            roblox: Some(roblox),
            warning: None,
            confirm: (confirm.into(), true, action),
            alternative: None,
            cancel: "Cancel".to_owned(),
            skip_next: false,
        }
    }

    /// Asks before something that ends what runs in one instance, or can't be
    /// undone.
    pub fn always(
        title: impl Into<String>,
        body: Vec<String>,
        icon: Icon,
        confirm: impl Into<String>,
        action: Action,
    ) -> Self {
        Self {
            kind: Topic::Always,
            tone: Tone::Danger,
            icon,
            title: title.into(),
            body,
            roblox: None,
            warning: None,
            confirm: (confirm.into(), true, action),
            alternative: None,
            cancel: "Cancel".to_owned(),
            skip_next: false,
        }
    }

    pub fn with_warning(mut self, warning: impl Into<String>) -> Self {
        self.warning = Some(warning.into());
        self
    }

    pub fn with_alternative(mut self, label: impl Into<String>, action: Action) -> Self {
        self.alternative = Some((label.into(), action));
        self
    }

    pub fn with_cancel(mut self, label: impl Into<String>) -> Self {
        self.cancel = label.into();
        self
    }

    pub fn with_roblox(mut self, roblox: RobloxRunning) -> Self {
        self.roblox = Some(roblox);
        self
    }

    /// Draws the dialog. Escape, the backdrop and the close button cancel; Enter
    /// does nothing here, so a destructive action takes a deliberate press.
    pub fn show(&mut self, ctx: &egui::Context) -> Answer {
        let mut answer = Answer::Open;
        let dialog = kit::dialog(
            ctx,
            "confirm",
            kit::DIALOG_NARROW + 40.0,
            &self.title,
            Some((self.icon, self.tone)),
            true,
            |ui| {
                ui.spacing_mut().item_spacing.y = theme::SPACE_2;
                for paragraph in &self.body {
                    ui.add(
                        egui::Label::new(RichText::new(paragraph).color(theme::TEXT_BODY)).wrap(),
                    );
                }
                if let Some(roblox) = self.roblox.as_ref().filter(|r| r.any()) {
                    ui.add_space(theme::SPACE_1);
                    kit::callout(ui, Tone::Warning, "Roblox will close in:", |ui| {
                        let places = roblox.places();
                        let shown = 8;
                        for place in places.iter().take(shown) {
                            ui.label(RichText::new(format!("•  {place}")).color(theme::TEXT_BODY));
                        }
                        if places.len() > shown {
                            ui.label(kit::muted(format!("and {} more", places.len() - shown)));
                        }
                    });
                }
                if let Some(warning) = &self.warning {
                    ui.label(RichText::new(warning).color(theme::DANGER));
                }
                if self.kind == Topic::NewSession {
                    ui.add_space(theme::SPACE_1);
                    ui.checkbox(
                        &mut self.skip_next,
                        RichText::new("Don't ask again until the manager closes")
                            .color(theme::TEXT_BODY),
                    )
                    .on_hover_text(
                        "Starting, adding or reconnecting goes ahead without this \
                         question; a notice still says that Roblox closes.",
                    );
                }
                kit::dialog_footer(ui, |ui| {
                    let (label, danger, action) = &self.confirm;
                    let kind = if *danger { Kind::Danger } else { Kind::Primary };
                    if kit::button(ui, kind, None, label).clicked() {
                        answer = Answer::Do(action.clone(), self.skip_next);
                    }
                    if let Some((label, action)) = &self.alternative
                        && kit::button(ui, Kind::Secondary, None, label).clicked()
                    {
                        answer = Answer::Do(action.clone(), false);
                    }
                    if kit::button(ui, Kind::Secondary, None, &self.cancel).clicked() {
                        answer = Answer::Cancel;
                    }
                });
            },
        );
        if dialog.close && matches!(answer, Answer::Open) {
            answer = Answer::Cancel;
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nim_core::protocol::{LinkStatus, SessionStatus};

    fn instance(name: &str, session: Option<u32>) -> InstanceStatus {
        InstanceStatus {
            name: name.into(),
            account: format!("nim-{name}"),
            running: session.is_some(),
            link: LinkStatus::Stopped,
            session: session.map(|id| SessionStatus {
                id,
                state: "Active".into(),
            }),
            resolution: Resolution::default(),
            roblox: None,
            screen_unanswered: false,
            activity: None,
        }
    }

    #[test]
    fn sessions_map_to_their_instances_in_the_managers_order() {
        let instances = [
            instance("b", Some(5)),
            instance("a", Some(3)),
            instance("c", None),
        ];
        let running = running_in(&[3, 5, 5], &instances);
        assert_eq!(running.instances, ["b", "a"]);
        assert!(!running.elsewhere);
        assert!(running.any());
        assert!(running.in_instance("a"));
        assert!(!running.in_instance("c"));
    }

    #[test]
    fn a_session_of_no_instance_is_this_pcs_desktop() {
        let instances = [instance("a", Some(3))];
        let running = running_in(&[1], &instances);
        assert!(running.instances.is_empty());
        assert!(running.elsewhere);
        assert_eq!(running.places().len(), 1);
    }

    #[test]
    fn session_zero_and_nothing_are_not_roblox() {
        let instances = [instance("a", Some(3))];
        assert!(!running_in(&[0], &instances).any());
        assert!(!running_in(&[], &instances).any());
    }

    #[test]
    fn an_unreadable_list_counts_as_running_everywhere() {
        let running = RobloxRunning {
            unknown: true,
            ..RobloxRunning::default()
        };
        assert!(running.any());
        assert!(running.in_instance("anything"));
    }
}
