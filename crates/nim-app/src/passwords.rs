//! The Windows passwords of the instances' accounts, in a window for all of them
//! and as a panel on an instance's page: shows, copies and changes them. A password is asked of the service only when the person
//! presses Show or Copy, and dropped (wiped) when it is hidden, after half a
//! minute, or when the window closes or another instance is picked.

use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use nim_core::instance::{MAX_PASSWORD_CHARS, PASSWORD_LEN, validate_password};
use nim_core::protocol::{InstanceStatus, Request};
use nim_core::roblox::Secret;

use crate::kit::{self, Icon, Kind, Tone};
use crate::theme;
use crate::{Pending, spawn};

/// How long a password stays on screen.
const SHOWN_FOR: Duration = Duration::from_secs(30);
const HIDDEN: &str = "••••••••••••";

/// What a password that was asked for is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Show,
    Copy,
}

/// An instance's password being changed.
struct Edit {
    /// The form just opened or grew: scroll to the end of it.
    reveal: bool,
    name: String,
    /// The service generates the new one.
    automatic: bool,
    typed: Secret,
    visible: bool,
    sending: Option<Pending<Option<String>>>,
    error: Option<String>,
}

pub struct PasswordsWindow {
    /// Only this instance (from its own menu), or all of them.
    only: Option<String>,
    shown: Vec<(String, Secret, Instant)>,
    asked: Option<(String, Wanted, Pending<Secret>)>,
    edit: Option<Edit>,
    /// What came of the last action, and whose it was.
    note: Option<(String, Tone, String)>,
}

pub enum Outcome {
    Open,
    Closed,
}

/// What a row's button asks for.
enum Press {
    Show,
    Hide,
    Copy,
    Change,
}

impl PasswordsWindow {
    pub fn open(only: Option<String>) -> Self {
        Self {
            only,
            shown: Vec::new(),
            asked: None,
            edit: None,
            note: None,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, instances: &[InstanceStatus]) -> Outcome {
        self.receive(ctx);
        let rows: Vec<&InstanceStatus> = instances
            .iter()
            .filter(|i| self.only.as_ref().is_none_or(|only| *only == i.name))
            .collect();
        let title = match &self.only {
            Some(name) => format!("{name}: Windows password"),
            None => "Instance passwords".to_owned(),
        };
        // A change under way is waited for, so its result is seen.
        let changing = self.changing();
        let mut close = false;
        let mut pressed = None;
        let dialog = kit::dialog(
            ctx,
            "instance-passwords",
            kit::DIALOG_WIDE,
            &title,
            None,
            !changing,
            |ui| {
                if rows.is_empty() {
                    ui.label(kit::muted("No instances."));
                }
                egui::ScrollArea::vertical()
                    .max_height(400.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for instance in rows {
                            if let Some(press) = self.row(ui, instance, changing) {
                                pressed = Some((instance.name.clone(), press));
                            }
                        }
                    });
                kit::dialog_footer(ui, |ui| {
                    close =
                        kit::button_enabled(ui, !changing, Kind::Secondary, None, "Done").clicked();
                });
            },
        );
        if let Some((name, press)) = pressed {
            self.press(ctx, name, &press);
        }
        if close || dialog.close {
            Outcome::Closed
        } else {
            Outcome::Open
        }
    }

    /// A change under way, whose result has to be waited for.
    pub fn changing(&self) -> bool {
        self.edit.as_ref().is_some_and(|e| e.sending.is_some())
    }

    /// The password of one instance as part of its page: hidden until asked for,
    /// with the same buttons and rules as in the window.
    pub fn panel(&mut self, ui: &mut egui::Ui, instance: &InstanceStatus) {
        self.receive(ui.ctx());
        let name = &instance.name;
        let changing = self.changing();
        let shown = self.shown.iter().find(|(shown, _, _)| shown == name);
        match shown {
            // Shown: under its name, whole however long, to read or select.
            Some((_, password, _)) => {
                kit::fact(ui, "Password", |_| {});
                ui.add(
                    egui::Label::new(
                        RichText::new(password.expose())
                            .monospace()
                            .color(theme::TEXT),
                    )
                    .wrap()
                    .selectable(true),
                );
            }
            None => kit::fact(ui, "Password", |ui| {
                ui.label(RichText::new(HIDDEN).monospace().color(theme::TEXT_MUTED));
            }),
        }
        let visible = shown.is_some();
        ui.add_space(theme::SPACE_1);
        let press = ui
            .horizontal(|ui| self.buttons(ui, name, visible, changing))
            .inner;
        self.under(ui, name);
        if let Some(press) = press {
            self.press(ui.ctx(), name.clone(), &press);
        }
    }

    /// Show or Hide, Copy, and Change…
    fn buttons(&self, ui: &mut egui::Ui, name: &str, shown: bool, changing: bool) -> Option<Press> {
        ui.spacing_mut().item_spacing.x = 6.0;
        let free = !changing && self.asked.is_none();
        let editing = self.edit.as_ref().is_some_and(|e| e.name == name);
        let mut press = None;
        let (label, action) = if shown {
            ("Hide", Press::Hide)
        } else {
            ("Show", Press::Show)
        };
        if kit::button_enabled(ui, free, Kind::Secondary, None, label).clicked() {
            press = Some(action);
        }
        if kit::button_enabled(ui, free, Kind::Secondary, None, "Copy").clicked() {
            press = Some(Press::Copy);
        }
        if kit::button_enabled(ui, free && !editing, Kind::Secondary, None, "Change…").clicked() {
            press = Some(Press::Change);
        }
        press
    }

    /// Under an instance's password: the change being made, or what came of the
    /// last action.
    fn under(&mut self, ui: &mut egui::Ui, name: &str) {
        if self.edit.as_ref().is_some_and(|e| e.name == name) {
            self.edit_form(ui);
        }
        if let Some((_, tone, text)) = self.note.as_ref().filter(|(of, _, _)| of == name) {
            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(tone.colour())).wrap());
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        self.shown.retain(|(_, _, at)| at.elapsed() < SHOWN_FOR);
        if !self.shown.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if let Some((name, wanted, rx)) = &self.asked
            && let Ok(result) = rx.try_recv()
        {
            let (name, wanted) = (name.clone(), *wanted);
            self.asked = None;
            match (result, wanted) {
                (Ok(password), Wanted::Show) => self.shown.push((name, password, Instant::now())),
                (Ok(password), Wanted::Copy) => {
                    ctx.copy_text(password.expose().to_owned());
                    self.note = Some((name, Tone::Success, "Password copied.".into()));
                }
                (Err(e), _) => self.note = Some((name, Tone::Danger, kit::capitalise(&e))),
            }
        }
        if let Some(edit) = &mut self.edit
            && let Some(rx) = &edit.sending
            && let Ok(result) = rx.try_recv()
        {
            edit.sending = None;
            match result {
                Ok(warning) => {
                    let name = edit.name.clone();
                    self.shown.retain(|(shown, _, _)| *shown != name);
                    self.note = Some(match warning {
                        None => (name, Tone::Success, "Password changed.".into()),
                        Some(w) => (name, Tone::Warning, format!("Password changed. {w}.")),
                    });
                    self.edit = None;
                }
                Err(e) => edit.error = Some(kit::capitalise(&e)),
            }
        }
    }

    fn press(&mut self, ctx: &egui::Context, name: String, press: &Press) {
        self.note = None;
        let wanted = match press {
            Press::Show => Wanted::Show,
            Press::Copy => Wanted::Copy,
            Press::Hide => {
                self.shown.retain(|(shown, _, _)| *shown != name);
                return;
            }
            Press::Change => {
                self.edit = Some(Edit {
                    reveal: true,
                    name,
                    automatic: true,
                    typed: Secret::default(),
                    visible: false,
                    sending: None,
                    error: None,
                });
                return;
            }
        };
        let instance = name.clone();
        let rx = spawn(ctx, move || crate::service::instance_password(instance));
        self.asked = Some((name, wanted, rx));
    }

    /// An instance: its name and account, its password, and the buttons; under
    /// it the change being made, or what came of the last action.
    fn row(
        &mut self,
        ui: &mut egui::Ui,
        instance: &InstanceStatus,
        changing: bool,
    ) -> Option<Press> {
        const NAME: f32 = 150.0;
        const BUTTONS: f32 = 224.0;
        let name = &instance.name;
        let mut press = None;
        kit::divider(ui);
        ui.add_space(theme::SPACE_2);
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(NAME, 34.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(NAME);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(kit::strong(name));
                    ui.label(
                        RichText::new(&instance.account)
                            .monospace()
                            .size(11.5)
                            .color(theme::TEXT_MUTED),
                    )
                    .on_hover_text("The Windows account's name");
                },
            );
            let shown = self.shown.iter().find(|(shown, _, _)| shown == name);
            let width = (ui.available_width() - BUTTONS).max(120.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, 18.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    let text = RichText::new(shown.map_or(HIDDEN, |(_, p, _)| p.expose()))
                        .monospace()
                        .color(if shown.is_some() {
                            theme::TEXT
                        } else {
                            theme::TEXT_MUTED
                        });
                    ui.add(egui::Label::new(text).wrap().selectable(shown.is_some()));
                },
            );
            let visible = shown.is_some();
            press = self.buttons(ui, name, visible, changing);
        });
        self.under(ui, name);
        ui.add_space(theme::SPACE_2);
        press
    }

    fn edit_form(&mut self, ui: &mut egui::Ui) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        let mut cancel = false;
        let mut send = false;
        ui.add_space(theme::SPACE_1);
        ui.add_enabled_ui(edit.sending.is_none(), |ui| {
            let was = edit.automatic;
            ui.radio_value(&mut edit.automatic, true, automatic_label());
            ui.radio_value(&mut edit.automatic, false, "Choose a password");
            edit.reveal |= edit.automatic != was;
            let mut problem = None;
            if !edit.automatic {
                let entered = field(ui, &mut edit.typed, &mut edit.visible, 300.0, "");
                problem = self::problem(&edit.typed);
                if let Some(problem) = &problem
                    && !edit.typed.expose().is_empty()
                {
                    ui.label(RichText::new(problem).size(12.5).color(theme::WARNING));
                }
                send = entered && problem.is_none();
            }
            if let Some(error) = &edit.error {
                ui.add(egui::Label::new(RichText::new(error).color(theme::DANGER)).wrap());
            }
            ui.horizontal(|ui| {
                send |= kit::button_enabled(
                    ui,
                    problem.is_none(),
                    Kind::Primary,
                    Some(Icon::Check),
                    "Change password",
                )
                .on_disabled_hover_text(problem.unwrap_or_default())
                .clicked();
                cancel = kit::button(ui, Kind::Secondary, None, "Cancel").clicked();
            });
        });
        if std::mem::take(&mut edit.reveal) {
            ui.scroll_to_cursor(Some(egui::Align::Max));
        }
        if edit.sending.is_some() {
            kit::loading(ui, "Changing the password…");
        } else if send {
            edit.error = None;
            let request = Request::ChangePassword {
                name: edit.name.clone(),
                password: (!edit.automatic).then(|| edit.typed.clone()),
            };
            edit.sending = Some(spawn(ui.ctx(), move || crate::service::change(request)));
        } else if cancel {
            self.edit = None;
        }
    }
}

pub fn automatic_label() -> String {
    format!("Automatic: {PASSWORD_LEN} random characters")
}

/// Why `password` cannot be used, if it cannot.
pub fn problem(password: &Secret) -> Option<String> {
    validate_password(password.expose())
        .err()
        .map(|reason| format!("Password: {reason}."))
}

/// A password being typed, with a button that shows it. Returns whether Enter
/// was pressed in it.
pub fn field(
    ui: &mut egui::Ui,
    password: &mut Secret,
    visible: &mut bool,
    width: f32,
    hint: &str,
) -> bool {
    ui.horizontal(|ui| {
        let entered = ui
            .add(
                egui::TextEdit::singleline(password.edit())
                    .password(!*visible)
                    .hint_text(RichText::new(hint).color(theme::TEXT_MUTED))
                    .char_limit(MAX_PASSWORD_CHARS)
                    .desired_width(width.min(ui.available_width() - 60.0))
                    .margin(egui::Margin::symmetric(10, 7)),
            )
            .lost_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let label = if *visible { "Hide" } else { "Show" };
        if kit::button(ui, Kind::Ghost, None, label).clicked() {
            *visible = !*visible;
        }
        entered
    })
    .inner
}
