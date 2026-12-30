//! An instance's state in words, a tone and a mark, and how its last day went:
//! the one place that decides them, for every screen that shows an instance.

use eframe::egui::{Align, Layout, RichText, Ui};
use nim_core::history::{self as hist, EventKind, InstanceReport};
use nim_core::host;
use nim_core::protocol::{InstanceStatus, LinkStatus};
use nim_core::roblox::SetupState;

use crate::kit::{self, Tone};
use crate::{service, theme};

/// Why a held connection is not taken back, and how to.
pub const HELD_HINT: &str = "Someone else connected to this instance's session, or \
     it was signed out, so NIM does not reconnect on its own. Reconnect when you want \
     it back.";

/// For an instance with Roblox and no account.
pub const NO_ACCOUNT_HINT: &str = "It was added without a Roblox sign-in: open it and \
     sign in to Roblox there.";

/// Why an instance is shown as not responding, and what to do.
pub const NOT_RESPONDING_HINT: &str = "Its screen stopped answering, but Windows and the \
     instance look healthy, so NIM leaves it running. Open it to check: if its picture \
     is frozen, restart it.";

/// The hover text of the browser actions; `{user}` is the account.
pub const BROWSER_HINT: &str = "Open Roblox in a browser window here, signed in as {user}. \
     It gets a sign-in of its own: signing out there, or closing the window (which \
     signs it out), leaves the instance signed in.";

/// What an instance is doing, ready to show.
pub struct State {
    pub label: String,
    pub tone: Tone,
    /// On its way somewhere: the mark moves.
    pub moving: bool,
    /// Why, where there is more to say.
    pub why: Option<String>,
}

/// The state of `instance`: a start, stop or removal under way, else its
/// connection.
pub fn state(instance: &InstanceStatus) -> State {
    if let Some(activity) = instance.activity {
        return State {
            label: activity.label().trim_end_matches('…').to_owned(),
            tone: Tone::Info,
            moving: true,
            why: None,
        };
    }
    let (label, tone, moving, why) = match &instance.link {
        LinkStatus::Stopped => ("Stopped".to_owned(), Tone::Neutral, false, None),
        LinkStatus::Queued => (
            "Waiting to sign in".to_owned(),
            Tone::Info,
            true,
            Some(
                "Instances sign in two at a time, so starting many doesn't slow the PC.".to_owned(),
            ),
        ),
        LinkStatus::Connecting => ("Connecting".to_owned(), Tone::Info, true, None),
        LinkStatus::Connected if instance.session.is_some() && instance.screen_unanswered => (
            "Not responding".to_owned(),
            Tone::Warning,
            false,
            Some(NOT_RESPONDING_HINT.to_owned()),
        ),
        LinkStatus::Connected if instance.session.is_some() => {
            ("Online".to_owned(), Tone::Success, false, None)
        }
        LinkStatus::Connected => (
            "Signing in".to_owned(),
            Tone::Warning,
            true,
            Some(
                "The connection is up, but Windows has not signed the session in yet. \
                 If this keeps repeating, this PC is not letting the instance sign in: \
                 see the checks under This PC, and its log under Activity."
                    .to_owned(),
            ),
        ),
        LinkStatus::Retrying { attempt, error } => (
            format!("Retrying ({attempt})"),
            Tone::Warning,
            true,
            Some(match host::hint(error) {
                Some(hint) => format!("{error}\n\n{hint}"),
                None => error.clone(),
            }),
        ),
        LinkStatus::Held { reason } => (
            "Disconnected".to_owned(),
            Tone::Warning,
            false,
            Some(format!("{reason}\n\n{HELD_HINT}")),
        ),
    };
    State {
        label,
        tone,
        moving,
        why,
    }
}

/// The instance's state after its mark, with the reason on hover where there is one.
pub fn show(ui: &mut Ui, instance: &InstanceStatus) {
    let state = state(instance);
    let response = kit::status(ui, &state.label, state.tone, state.moving);
    if let Some(why) = state.why {
        response.on_hover_text(why);
    }
}

/// How far the instance's Roblox is: its words, tone, whether it is under way,
/// and more on hover.
pub fn roblox(setup: &SetupState) -> State {
    let (label, tone, moving, why) = match setup {
        SetupState::Ready => ("Ready".to_owned(), Tone::Success, false, None),
        SetupState::NoTemplate => (
            "Not signed in".to_owned(),
            Tone::Warning,
            false,
            Some(
                "Roblox is installed but not signed in: the sign-in template in the \
                 service's folder (roblox-template.json) could not be read."
                    .to_owned(),
            ),
        ),
        SetupState::Failed { error } => (
            "Setup failed".to_owned(),
            Tone::Danger,
            false,
            Some(error.clone()),
        ),
        SetupState::InstallerFailed { error, .. } => (
            "Installer failed".to_owned(),
            Tone::Danger,
            false,
            Some(error.clone()),
        ),
        SetupState::Skipped => (
            "Not installed".to_owned(),
            Tone::Neutral,
            false,
            Some("You skipped installing Roblox: this is a plain Windows session".to_owned()),
        ),
        under_way => (
            kit::capitalise(under_way.label().trim_end_matches('…')),
            Tone::Info,
            true,
            Some(
                match under_way {
                    SetupState::Waiting => "Set up once the instance's session has signed in",
                    _ => "Setting up in the instance's session",
                }
                .to_owned(),
            ),
        ),
    };
    State {
        label,
        tone,
        moving,
        why,
    }
}

/// The colour of something that happened to an instance.
pub fn event_tone(kind: EventKind) -> Tone {
    match kind {
        EventKind::Connected | EventKind::SessionOn => Tone::Success,
        EventKind::Lost | EventKind::Failed | EventKind::SignInStuck | EventKind::SignOutFailed => {
            Tone::Warning
        }
        EventKind::SessionOff | EventKind::ServiceCrashed => Tone::Danger,
        EventKind::Started => Tone::Info,
        _ => Tone::Neutral,
    }
}

/// "name @ account" when the instance's Roblox is signed in to an account,
/// otherwise just its name.
pub fn label(instance: &InstanceStatus) -> String {
    match instance.roblox.as_ref() {
        Some(roblox) if matches!(roblox.setup, SetupState::Ready) => match &roblox.user {
            Some(user) => format!("{} @ {}", instance.name, user.name),
            None => instance.name.clone(),
        },
        _ => instance.name.clone(),
    }
}

/// How an instance's last day went, the one rule every screen colours by: red when a session was lost, amber below the
/// availability the history counts as healthy, green while it runs well.
pub fn availability_tone(report: &InstanceReport) -> Tone {
    if !report.running_now {
        Tone::Neutral
    } else if report.sessions_lost > 0 {
        Tone::Danger
    } else if report
        .availability()
        .is_some_and(|a| a < hist::MIN_AVAILABILITY)
    {
        Tone::Warning
    } else {
        Tone::Success
    }
}

/// What the availability figure means, for its hover text.
pub fn availability_meaning() -> String {
    format!(
        "Availability: the share of the time the instance ran in the last 24 hours \
         that it was connected and signed in. Amber below {:.0}%, red when a session \
         was lost.",
        hist::MIN_AVAILABILITY
    )
}

/// Drops and lost sessions in words, or "No drops".
pub fn drops(report: &InstanceReport) -> String {
    let plural = |n: u32| if n == 1 { "" } else { "s" };
    let mut details = Vec::new();
    if report.drops > 0 {
        details.push(format!("{} drop{}", report.drops, plural(report.drops)));
    }
    if report.sessions_lost > 0 {
        details.push(format!(
            "{} session{} lost",
            report.sessions_lost,
            plural(report.sessions_lost)
        ));
    }
    if details.is_empty() {
        "No drops".to_owned()
    } else {
        details.join(", ")
    }
}

/// The last day's availability of an instance, coloured by how it went, with
/// what went wrong under it.
pub fn uptime(ui: &mut Ui, report: Option<&InstanceReport>) {
    // A stopped instance shows a clean slate; starting it counts afresh.
    let Some((report, availability)) = report
        .filter(|r| r.running_now)
        .and_then(|r| Some((r, r.availability()?)))
    else {
        ui.label(kit::muted("—"));
        return;
    };
    let mut hover = hist::summary(report);
    if let Some(error) = &report.last_error {
        hover += &format!("\nlast error: {error}");
    }
    hover += &format!("\n\n{}", availability_meaning());
    let tone = availability_tone(report);
    let figure = match tone {
        Tone::Neutral | Tone::Success => theme::TEXT,
        other => other.colour(),
    };
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(
            RichText::new(format!("{availability:.2}%"))
                .monospace()
                .color(figure),
        )
        .on_hover_text(&hover);
        ui.add(eframe::egui::Label::new(kit::muted(drops(report)).size(12.0)).truncate())
            .on_hover_text(hover);
    });
}

/// The report for `name`, when the history has been read.
pub fn report_for<'a>(
    history: &'a Option<Result<service::HistoryView, String>>,
    name: &str,
) -> Option<&'a InstanceReport> {
    match history {
        Some(Ok(view)) => view.report.instances.iter().find(|r| r.name == name),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nim_core::protocol::SessionStatus;

    /// A running one, without Roblox.
    pub(crate) fn instance() -> InstanceStatus {
        InstanceStatus {
            name: "a".into(),
            account: "nim-a".into(),
            running: true,
            link: LinkStatus::Connected,
            session: Some(SessionStatus {
                id: 3,
                state: "Active".into(),
            }),
            resolution: Default::default(),
            roblox: None,
            screen_unanswered: false,
            activity: None,
        }
    }

    #[test]
    fn an_unanswered_screen_is_shown_as_not_responding() {
        let mut instance = instance();
        assert_eq!(state(&instance).label, "Online");
        instance.screen_unanswered = true;
        let shown = state(&instance);
        assert_eq!(
            (shown.label.as_str(), shown.tone),
            ("Not responding", Tone::Warning)
        );
        assert!(shown.why.is_some());
    }
}
