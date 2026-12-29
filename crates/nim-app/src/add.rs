//! The Add instance window, over a blurred copy of the manager like the open
//! instance: a name, the launcher to install and the Roblox account, then
//! Roblox's own sign-in page. Nothing is created until Roblox has signed in.
//! With nothing to install there is no account either: just a Windows session.

use std::time::Duration;

use eframe::egui;
use nim_core::instance::{MAX_NAME_LEN, validate_name};
use nim_core::protocol::{NewRoblox, Request};
use nim_core::roblox::{REFUSED, RobloxOptions, SignIn};
use nim_core::view::{NEW_INSTANCE_RESOLUTION, RESOLUTIONS, Resolution};

use crate::backdrop::Backdrop;
use crate::kit::{self, Icon, Kind, Tone};
use crate::login::Login;
use crate::theme::{self, DANGER as RED, WARNING as AMBER};
use crate::{Pending, spawn};

/// The sign-in page's size, in points, when the window has room.
const PAGE_SIZE: egui::Vec2 = egui::vec2(960.0, 700.0);
/// How many times a sign-in Roblox refuses is taken from the page again before
/// the error is shown.
const REFUSALS_AT_MOST: u32 = 3;
/// Repaints while the sign-in page is open, to look for the cookie.
const LOOK_EVERY: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Account {
    /// Sign in on Roblox's page.
    New,
    Saved(u64),
}

/// What the new instance gets installed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Install {
    /// A launcher, by its id in `RobloxOptions::launchers`.
    Launcher(String),
    /// Neither Roblox nor a launcher, so no Roblox sign-in either.
    Nothing,
}

const INSTALL_NOTHING: &str = "Nothing: just a Windows session";

enum Stage {
    Form,
    SignIn {
        page: Option<Box<Login>>,
        /// The page could not be opened.
        error: Option<String>,
        /// The service checking the sign-in and creating the instance.
        sending: Option<Pending<Option<String>>>,
        /// Sign-ins Roblox refused so far.
        refused: u32,
        /// Shown above the page.
        note: Option<(String, egui::Color32)>,
    },
}

pub struct AddWindow {
    name: String,
    /// The name was typed (or changed) by the person; until then the field
    /// offers the next free name.
    name_touched: bool,
    /// `None` until the service has said what it offers.
    install: Option<Install>,
    resolution: Resolution,
    /// The manager asked about Roblox closing and the person went ahead: the
    /// form's main action runs on the next frame.
    approved: bool,
    account: Account,
    options: Option<Result<RobloxOptions, String>>,
    loading: Option<Pending<RobloxOptions>>,
    stage: Stage,
    backdrop: Backdrop,
}

/// What the window wants done after a frame.
pub enum Outcome {
    Open,
    Closed,
    /// The form's main action was pressed: the manager checks for Roblox (and
    /// asks when it runs) and calls `proceed`.
    Confirm {
        name: String,
        /// Roblox's sign-in page comes first.
        signs_in: bool,
    },
    /// Send these: `Request::AddInstance`, and what starts the instance when
    /// the service does not do that by itself.
    Add {
        name: String,
        requests: Vec<Request>,
    },
    /// The window added the instance itself; `warning` from the service.
    Added {
        name: String,
        warning: Option<String>,
    },
}

impl AddWindow {
    pub fn open(ctx: &egui::Context) -> Self {
        Self {
            name: String::new(),
            name_touched: false,
            install: None,
            resolution: NEW_INSTANCE_RESOLUTION,
            approved: false,
            account: Account::New,
            options: None,
            loading: Some(spawn(ctx, crate::service::roblox_options)),
            stage: Stage::Form,
            backdrop: Backdrop::capture(ctx),
        }
    }

    /// Goes on with the form's main action once the manager has checked for
    /// Roblox: to the sign-in page, or adds with a saved account or none.
    pub fn proceed(&mut self) {
        self.approved = true;
    }

    /// Draws the window; `existing` are the instances' names, `window` the
    /// manager's own window, which the sign-in page is placed in.
    pub fn show<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ctx: &egui::Context,
        window: &W,
        existing: &[String],
    ) -> Outcome {
        self.receive();
        self.backdrop.ready(ctx);
        let dim = self.backdrop.paint(ctx, 1.0);
        let mut outcome = Outcome::Open;
        let signing_in = matches!(self.stage, Stage::SignIn { .. });
        if self.approved {
            self.approved = false;
            match self.account {
                _ if self.install == Some(Install::Nothing) => return self.add_without_roblox(),
                Account::New => {
                    self.stage = Stage::SignIn {
                        page: None,
                        error: None,
                        sending: None,
                        refused: 0,
                        note: None,
                    };
                }
                Account::Saved(user_id) => return self.add(SignIn::Saved { user_id }),
            }
        }
        if signing_in {
            // The sign-in page is a window of its own laid over this one: no
            // backdrop click or Esc closes it, as both are easy to do by mistake.
            egui::Modal::new(egui::Id::unique("add-instance"))
                .frame(theme::dialog_frame(24))
                .backdrop_color(dim)
                .show(ctx, |ui| outcome = self.sign_in(ui, window));
            return outcome;
        }
        let dialog = kit::dialog(
            ctx,
            "add-instance",
            kit::DIALOG_MEDIUM,
            "Add instance",
            None,
            true,
            |ui| self.form(ui, existing),
        );
        outcome = dialog.inner;
        if dialog.close {
            outcome = Outcome::Closed;
        }
        outcome
    }

    fn receive(&mut self) {
        if let Some(rx) = &self.loading
            && let Ok(result) = rx.try_recv()
        {
            self.loading = None;
            if let Ok(options) = &result {
                self.install = options
                    .launchers
                    .first()
                    .map(|l| Install::Launcher(l.id.clone()));
            }
            self.options = Some(result);
        }
    }

    /// Whether Roblox's sign-in page comes after the form.
    fn signs_in(&self) -> bool {
        self.install != Some(Install::Nothing) && self.account == Account::New
    }

    /// The title, the steps (when signing in on Roblox's page comes next), and
    /// what happens.
    fn heading(&self, ui: &mut egui::Ui, signing_in: bool) {
        if signing_in {
            ui.label(
                egui::RichText::new("Add instance")
                    .text_style(theme::section_style())
                    .color(theme::TEXT),
            );
        }
        if self.signs_in() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                step(ui, 1, "Details", !signing_in);
                let (line, _) =
                    ui.allocate_exact_size(egui::vec2(28.0, 20.0), egui::Sense::hover());
                ui.painter().hline(
                    line.x_range(),
                    line.center().y,
                    egui::Stroke::new(1.0, theme::BORDER_STRONG),
                );
                step(ui, 2, "Sign in to Roblox", signing_in);
            });
        }
        ui.add_space(theme::SPACE_1);
    }

    fn form(&mut self, ui: &mut egui::Ui, existing: &[String]) -> Outcome {
        self.heading(ui, false);
        ui.add_space(theme::SPACE_4);
        let options = match &self.options {
            None => {
                kit::loading(ui, "Asking the service…");
                return self.cancel_row(ui);
            }
            Some(Err(e)) => {
                kit::callout(ui, Tone::Danger, "Cannot add instances now", |ui| {
                    ui.label(egui::RichText::new(e).color(theme::TEXT_BODY));
                });
                return self.cancel_row(ui);
            }
            Some(Ok(options)) => options.clone(),
        };
        let mut name_error = None;
        let full = ui.available_width();
        ui.spacing_mut().item_spacing.y = 6.0;

        kit::field_label(ui, "Name");
        if !self.name_touched {
            self.name = next_free_name(existing);
        }
        let name = ui.add(
            egui::TextEdit::singleline(&mut self.name)
                .char_limit(MAX_NAME_LEN)
                .hint_text(egui::RichText::new("e.g. demo-1").color(theme::TEXT_MUTED))
                .desired_width(full)
                .margin(egui::Margin::symmetric(10, 7)),
        );
        if name.changed() {
            self.name_touched = true;
            // Typed as it comes ("My Alt 9"), kept as a valid name ("my-alt-9").
            self.name = tidy_name(&self.name);
        }
        if !self.name_touched && !name.has_focus() && ui.memory(|m| m.focused().is_none()) {
            name.request_focus();
        }
        if self.name.is_empty() {
            name_error = Some("Enter a name for the instance.".to_owned());
        } else if let Err(reason) = validate_name(&self.name) {
            name_error = Some(format!("Name: {reason}"));
        } else if existing.contains(&self.name) {
            name_error = Some(format!(
                "There is already an instance named {}. {} is free.",
                self.name,
                next_free_name_like(&self.name, existing)
            ));
        }
        if let Some(reason) = &name_error {
            ui.label(egui::RichText::new(reason).size(12.5).color(AMBER));
        }
        ui.add_space(theme::SPACE_2);

        kit::field_label(ui, "Resolution");
        kit::combo("add-resolution")
            .selected_text(egui::RichText::new(self.resolution.label()).color(theme::TEXT))
            .width(full)
            .show_ui(ui, |ui| {
                for resolution in RESOLUTIONS {
                    ui.selectable_value(&mut self.resolution, resolution, resolution.label());
                }
            });
        ui.add_space(theme::SPACE_2);

        kit::field_label(ui, "Install");
        let shown = match &self.install {
            Some(Install::Launcher(id)) => options
                .launchers
                .iter()
                .find(|l| l.id == *id)
                .map_or("—", |l| l.name.as_str()),
            Some(Install::Nothing) => INSTALL_NOTHING,
            None => "—",
        };
        kit::combo("add-launcher")
            .selected_text(egui::RichText::new(shown).color(theme::TEXT))
            .width(full)
            .show_ui(ui, |ui| {
                for launcher in &options.launchers {
                    ui.selectable_value(
                        &mut self.install,
                        Some(Install::Launcher(launcher.id.clone())),
                        &launcher.name,
                    );
                }
                ui.selectable_value(&mut self.install, Some(Install::Nothing), INSTALL_NOTHING);
            });
        let nothing = self.install == Some(Install::Nothing);
        ui.add_space(theme::SPACE_2);

        kit::field_label(ui, "Roblox account");
        let shown = match self.account {
            _ if nothing => "None: Roblox is not installed".to_string(),
            Account::New => "Sign in to an account…".to_string(),
            Account::Saved(id) => options
                .accounts
                .iter()
                .find(|a| a.id == id)
                .map_or_else(|| id.to_string(), |a| a.label()),
        };
        // The choice is kept while off, for when a launcher is picked again.
        ui.add_enabled_ui(!nothing, |ui| {
            kit::combo("add-account")
                .selected_text(egui::RichText::new(shown).color(theme::TEXT))
                .width(full)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.account, Account::New, "Sign in to an account…");
                    for account in &options.accounts {
                        ui.selectable_value(
                            &mut self.account,
                            Account::Saved(account.id),
                            account.label(),
                        );
                    }
                });
        });
        if !nothing && let Account::Saved(_) = self.account {
            ui.add_space(theme::SPACE_1);
            ui.label(
                kit::muted("Joining a game here disconnects this account's other instances.")
                    .size(12.5),
            );
        }
        if !nothing && !options.template_ready {
            ui.add_space(theme::SPACE_1);
            kit::callout(ui, Tone::Warning, "Roblox won't be signed in", |ui| {
                ui.label(
                    egui::RichText::new(
                        "Roblox will be installed but not signed in: the service cannot \
                         read its sign-in template (roblox-template.json in its folder).",
                    )
                    .color(theme::TEXT_BODY),
                );
            });
        }
        let ready = name_error.is_none() && self.install.is_some();
        let submit = ready && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let mut outcome = Outcome::Open;
        kit::dialog_footer(ui, |ui| {
            let (next, icon) = if self.signs_in() {
                ("Continue to Roblox sign-in", Icon::ChevronRight)
            } else {
                ("Add instance", Icon::Plus)
            };
            let button = kit::button_enabled(ui, ready, Kind::Primary, Some(icon), next)
                .on_disabled_hover_text(
                    name_error
                        .clone()
                        .unwrap_or_else(|| "Choose what to install".to_owned()),
                );
            if button.clicked() || submit {
                outcome = Outcome::Confirm {
                    name: self.name.clone(),
                    signs_in: self.signs_in(),
                };
            }
            if kit::button(ui, Kind::Secondary, None, "Cancel").clicked() {
                outcome = Outcome::Closed;
            }
        });
        outcome
    }

    fn cancel_row(&self, ui: &mut egui::Ui) -> Outcome {
        ui.add_space(theme::SPACE_4);
        let mut outcome = Outcome::Open;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if kit::button(ui, Kind::Secondary, None, "Cancel").clicked() {
                outcome = Outcome::Closed;
            }
        });
        outcome
    }

    fn sign_in<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ui: &mut egui::Ui,
        window: &W,
    ) -> Outcome {
        let ctx = ui.ctx().clone();
        let room = ctx.content_rect().size() * 0.9 - egui::vec2(32.0, 96.0);
        let size = PAGE_SIZE.min(room).max(egui::vec2(320.0, 240.0));
        let mut outcome = Outcome::Open;
        let mut back = false;
        self.heading(ui, true);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("Sign in to Roblox for {}", self.name))
                    .font(theme::semibold(14.0))
                    .color(theme::TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::button(ui, Kind::Ghost, None, "Cancel").clicked() {
                    outcome = Outcome::Closed;
                }
                if kit::button(ui, Kind::Secondary, Some(Icon::ChevronLeft), "Back").clicked() {
                    back = true;
                }
            });
        });
        ui.label(kit::muted(
            "Roblox's own page. NIM keeps the sign-in encrypted on this PC.",
        ));
        ui.add_space(theme::SPACE_1);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let ppp = ctx.pixels_per_point();
        let pixels = egui::Rect::from_min_max(
            (rect.min.to_vec2() * ppp).to_pos2(),
            (rect.max.to_vec2() * ppp).to_pos2(),
        );
        let added = self.name.clone();
        let request = self.request_for_sign_in();
        let Stage::SignIn {
            page,
            error,
            sending,
            refused,
            note,
        } = &mut self.stage
        else {
            return outcome;
        };
        // The page's frame, under the sign-in page (which is a window of its own
        // laid over this rect).
        ui.painter()
            .rect_filled(rect.expand(1.0), theme::RADIUS, theme::WELL);
        ui.painter().rect_stroke(
            rect.expand(1.0),
            theme::RADIUS,
            egui::Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Outside,
        );
        if let Some((text, colour)) = note {
            ui.colored_label(*colour, text.as_str());
        }
        if let Some(error) = error {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                error,
                egui::FontId::proportional(14.0),
                RED,
            );
        } else if page.is_none() {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Opening Roblox's sign-in page…",
                egui::FontId::proportional(14.0),
                theme::TEXT_MUTED,
            );
            match Login::open(window, pixels) {
                Ok(login) => *page = Some(Box::new(login)),
                Err(e) => {
                    tracing::warn!("{e}");
                    *error = Some(e);
                }
            }
        }
        ctx.request_repaint_after(LOOK_EVERY);
        if back {
            if sending.is_none() {
                self.stage = Stage::Form;
            }
            return Outcome::Open;
        }
        if let Some(rx) = sending {
            let Ok(result) = rx.try_recv() else {
                if let Some(page) = page {
                    page.place(pixels);
                }
                return outcome;
            };
            *sending = None;
            match result {
                Ok(warning) => {
                    self.stage = Stage::Form;
                    return Outcome::Added {
                        name: added,
                        warning,
                    };
                }
                Err(e) if e.contains(REFUSED) && *refused + 1 < REFUSALS_AT_MOST => {
                    // Taken too early (Roblox replaced it as the page went on):
                    // watch the page again and take what it has once it is signed in.
                    *refused += 1;
                    tracing::warn!(
                        refused = *refused,
                        "Roblox refused the sign-in; looking again"
                    );
                    *note = Some((
                        "Roblox did not accept that sign-in yet. Finish signing in on the \
                         page; NIM tries again once it shows you signed in."
                            .into(),
                        AMBER,
                    ));
                    if let Some(page) = page {
                        page.start_over();
                    }
                }
                Err(e) => {
                    tracing::warn!("adding the instance failed: {e}");
                    *note = Some((format!("{e}. Sign in again on the page, or go Back."), RED));
                    *refused = 0;
                    if let Some(page) = page {
                        page.start_over();
                    }
                }
            }
            return outcome;
        }
        let found = page.as_mut().and_then(|page| {
            page.place(pixels);
            page.sign_in()
        });
        if let Some(mut cookies) = found
            && !cookies.is_empty()
            && let Some(request) = request
        {
            tracing::info!("signed in to Roblox; handing the sign-in to the service");
            *note = Some((
                "Checking the sign-in with Roblox and creating the instance…".into(),
                theme::TEXT_MUTED,
            ));
            let cookie = cookies.remove(0);
            let request = request(SignIn::New {
                cookie,
                alternatives: cookies,
            });
            *sending = Some(spawn(&ctx, move || crate::service::change(request)));
        }
        outcome
    }

    /// Makes the `Request::AddInstance` for a sign-in, once a launcher is chosen.
    fn request_for_sign_in(&self) -> Option<impl FnOnce(SignIn) -> Request + use<>> {
        let Some(Install::Launcher(launcher)) = self.install.clone() else {
            return None;
        };
        let name = self.name.clone();
        let resolution = self.resolution;
        Some(move |sign_in| Request::AddInstance {
            name,
            roblox: Some(NewRoblox { launcher, sign_in }),
            resolution: Some(resolution),
            password: None,
        })
    }

    fn add(&mut self, sign_in: SignIn) -> Outcome {
        let Some(request) = self.request_for_sign_in() else {
            return Outcome::Open;
        };
        Outcome::Add {
            name: std::mem::take(&mut self.name),
            requests: vec![request(sign_in)],
        }
    }

    /// Adds an instance with nothing installed and no Roblox account.
    fn add_without_roblox(&mut self) -> Outcome {
        let name = std::mem::take(&mut self.name);
        Outcome::Add {
            name: name.clone(),
            requests: vec![
                Request::AddInstance {
                    name: name.clone(),
                    roblox: None,
                    resolution: Some(self.resolution),
                    password: None,
                },
                // The service starts new instances with Roblox by itself; this
                // one is asked to.
                Request::StartInstance { name },
            ],
        }
    }
}

/// `typed` as a valid instance name, as far as it can be made one: lower case,
/// spaces and other separators as single hyphens, other characters dropped.
/// "My Alt 9" becomes "my-alt-9". A trailing hyphen is kept while typing, so a
/// hyphen can be typed; `validate_name` reports it if it stays.
pub fn tidy_name(typed: &str) -> String {
    let mut name = String::with_capacity(typed.len());
    for c in typed.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
        } else if (c.is_whitespace() || matches!(c, '-' | '_' | '.'))
            && !name.ends_with('-')
            && !name.is_empty()
        {
            name.push('-');
        }
    }
    name.truncate(MAX_NAME_LEN);
    name
}

/// A free name like the existing ones: the most used prefix ("demo" from
/// "demo-1", "demo-2") with the next number, or "roblox-N" when there are none.
pub fn next_free_name(existing: &[String]) -> String {
    let prefix = common_prefix(existing).unwrap_or_else(|| "roblox".to_owned());
    next_free_name_like(&format!("{prefix}-1"), existing)
}

/// `name`'s prefix with the lowest number not taken.
pub fn next_free_name_like(name: &str, existing: &[String]) -> String {
    let prefix = name
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .trim_end_matches('-');
    let prefix = if prefix.is_empty() { "roblox" } else { prefix };
    (1..)
        .map(|n| format!("{prefix}-{n}"))
        .find(|candidate| !existing.contains(candidate))
        .unwrap_or_default()
}

/// The prefix most existing names share ("demo" for "demo-1", "demo-2").
pub fn common_prefix(existing: &[String]) -> Option<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for name in existing {
        let prefix = name
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .trim_end_matches('-');
        if prefix.is_empty() || prefix.len() == name.len() {
            continue;
        }
        match counts.iter_mut().find(|(p, _)| p == prefix) {
            Some((_, count)) => *count += 1,
            None => counts.push((prefix.to_owned(), 1)),
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(prefix, _)| prefix)
}

/// A numbered step of the Add instance flow.
fn step(ui: &mut egui::Ui, number: u32, label: &str, current: bool) {
    let colour = if current {
        theme::ACCENT
    } else {
        theme::SURFACE_3
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 10.0, colour);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        number.to_string(),
        theme::semibold(11.0),
        if current {
            egui::Color32::WHITE
        } else {
            theme::TEXT_MUTED
        },
    );
    ui.label(
        egui::RichText::new(label)
            .font(theme::semibold(12.5))
            .color(if current {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(install: Install, account: Account) -> AddWindow {
        AddWindow {
            name: "plain-1".into(),
            name_touched: true,
            install: Some(install),
            resolution: NEW_INSTANCE_RESOLUTION,
            approved: false,
            account,
            options: None,
            loading: None,
            stage: Stage::Form,
            backdrop: Backdrop::capture(&egui::Context::default()),
        }
    }

    #[test]
    fn installing_nothing_turns_the_roblox_sign_in_off() {
        for account in [Account::New, Account::Saved(7)] {
            let mut window = window(Install::Nothing, account);
            assert!(!window.signs_in());
            assert!(window.request_for_sign_in().is_none());
            let Outcome::Add { name, requests } = window.add_without_roblox() else {
                panic!("not added");
            };
            assert_eq!(name, "plain-1");
            assert!(matches!(
                requests.as_slice(),
                [
                    Request::AddInstance { name: added, roblox: None, .. },
                    Request::StartInstance { name: started },
                ] if added == "plain-1" && started == "plain-1"
            ));
        }
    }

    #[test]
    fn a_launcher_goes_with_the_roblox_account() {
        let launcher = || Install::Launcher("corestrap".into());
        assert!(window(launcher(), Account::New).signs_in());
        let mut window = window(launcher(), Account::Saved(7));
        assert!(!window.signs_in());
        let Outcome::Add { requests, .. } = window.add(SignIn::Saved { user_id: 7 }) else {
            panic!("not added");
        };
        assert!(matches!(
            requests.as_slice(),
            [Request::AddInstance { roblox: Some(roblox), .. }] if roblox.launcher == "corestrap"
        ));
    }

    #[test]
    fn typed_names_become_valid_ones() {
        assert_eq!(tidy_name("My Alt 9"), "my-alt-9");
        assert_eq!(tidy_name("  DEMO__2 "), "demo-2-");
        assert_eq!(tidy_name("demo-"), "demo-", "a hyphen can be typed");
        assert_eq!(tidy_name("élan!"), "lan");
        assert!(validate_name(&tidy_name("My Alt 9")).is_ok());
    }

    #[test]
    fn the_suggestion_follows_the_names_in_use() {
        let existing: Vec<String> = ["demo-1", "demo-2", "alt-1"].map(String::from).to_vec();
        assert_eq!(next_free_name(&existing), "demo-3");
        assert_eq!(next_free_name(&[]), "roblox-1");
        assert_eq!(next_free_name_like("demo-1", &existing), "demo-3");
        assert_eq!(next_free_name_like("alt-1", &existing), "alt-2");
        assert_eq!(common_prefix(&existing).as_deref(), Some("demo"));
    }
}
