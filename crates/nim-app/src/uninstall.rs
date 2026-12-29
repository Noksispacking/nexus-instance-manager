//! The uninstall wizard (`nexus-instance-manager.exe --uninstall`), opened from Windows'
//! Installed apps list: what to remove, a last look, how it goes, and what came of
//! it. `nexus-instance-manager-service uninstall` does the work (see
//! `nim_core::uninstall`), as a child of this program.
//!
//! It keeps no log: the manager's log folder is one of those it may delete.

use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{self, RichText};
use nim_core::uninstall::{Event, Options, Outcome, Plan, Step};

use crate::kit::{self, Icon, Kind, Tone};
use crate::{logo, theme};

/// Opens the wizard.
pub const UNINSTALL_ARG: &str = "--uninstall";
/// Its window's title, also used to find it from a second launch.
pub const TITLE: &str = "Uninstall Nexus Instance Manager";
/// The window's fixed size, in points.
pub const SIZE: egui::Vec2 = egui::vec2(720.0, 676.0);

const STEPS_HEIGHT: f32 = 28.0;
/// The line over the footer, and its buttons.
const FOOTER: f32 = 48.0;

/// The part that does the work, apart from the window so that this can be shown
/// without it.
pub trait Engine {
    fn plan(&self, ctx: &egui::Context) -> Receiver<Result<Plan, String>>;
    /// Starts the uninstall; the receiver ends when it is over.
    fn start(&self, options: Options, ctx: &egui::Context) -> Receiver<Event>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Page {
    Choose,
    Review,
    Remove,
    Done,
}

impl Page {
    const ALL: [Self; 4] = [Self::Choose, Self::Review, Self::Remove, Self::Done];

    fn word(self) -> &'static str {
        match self {
            Self::Choose => "Choose",
            Self::Review => "Review",
            Self::Remove => "Uninstall",
            Self::Done => "Finish",
        }
    }
}

/// The choices in one go; `Custom` is any other mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Preset {
    Programs,
    Everything,
    Custom,
}

impl Preset {
    fn of(options: Options, everything: Options) -> Self {
        if options == Options::PROGRAMS {
            Self::Programs
        } else if options == everything {
            Self::Everything
        } else {
            Self::Custom
        }
    }
}

/// How the uninstall ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Finished(Outcome),
    /// Nothing was removed.
    Failed(String),
    /// It ended without saying how.
    Lost,
}

pub struct Wizard {
    engine: Box<dyn Engine>,
    page: Page,
    plan: Option<Result<Plan, String>>,
    plan_rx: Option<Receiver<Result<Plan, String>>>,
    options: Options,
    run_rx: Option<Receiver<Event>>,
    /// The step under way, and what it is busy with.
    step: Option<Step>,
    detail: String,
    end: Option<End>,
}

impl Wizard {
    pub fn new(ctx: &egui::Context, engine: Box<dyn Engine>) -> Self {
        let plan_rx = Some(engine.plan(ctx));
        Self {
            engine,
            page: Page::Choose,
            plan: None,
            plan_rx,
            // What can be undone by installing again; more is for the person to pick.
            options: Options::PROGRAMS,
            run_rx: None,
            step: None,
            detail: String::new(),
            end: None,
        }
    }

    /// The instances' names, once they are read and if they can be.
    fn instances(&self) -> Option<&[String]> {
        match &self.plan {
            Some(Ok(Plan {
                instances: Ok(names),
                ..
            })) => Some(names),
            _ => None,
        }
    }

    /// Everything that can be removed: not the instances when their list cannot be
    /// read.
    fn everything(&self) -> Options {
        Options {
            instances: self.instances().is_some(),
            ..Options::EVERYTHING
        }
    }

    fn poll(&mut self) {
        if let Some(rx) = &self.plan_rx {
            match rx.try_recv() {
                Ok(plan) => {
                    self.plan = Some(plan);
                    self.plan_rx = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.plan = Some(Err("the uninstaller did not start".into()));
                    self.plan_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        while let Some(rx) = &self.run_rx {
            match rx.try_recv() {
                Ok(Event::Step(step)) => {
                    self.step = Some(step);
                    self.detail.clear();
                }
                Ok(Event::Detail(detail)) => self.detail = detail,
                Ok(Event::Finished(outcome)) => self.finish(End::Finished(outcome)),
                Ok(Event::Failed(e)) => self.finish(End::Failed(e)),
                Err(TryRecvError::Disconnected) => self.finish(End::Lost),
                Err(TryRecvError::Empty) => break,
            }
        }
    }

    fn finish(&mut self, end: End) {
        self.run_rx = None;
        self.end = Some(end);
        self.page = Page::Done;
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.step = None;
        self.detail.clear();
        self.end = None;
        self.page = Page::Remove;
        self.run_rx = Some(self.engine.start(self.options, ctx));
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        let ctx = ui.ctx().clone();
        // Closing the window would not stop the uninstall, only hide how it ends.
        if self.run_rx.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::CANVAS)
                    .inner_margin(egui::Margin::symmetric(24, theme::PAGE_MARGIN_Y)),
            )
            .show(ui, |ui| {
                logo::wordmark(ui, 100.0);
                ui.add_space(theme::SPACE_2);
                self.steps(ui);
                ui.add_space(theme::SPACE_4);
                let body = ui.available_height() - FOOTER;
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), body),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_height(body);
                        ui.set_max_height(body);
                        egui::ScrollArea::vertical()
                            .id_salt(self.page.word())
                            .auto_shrink(false)
                            .show(ui, |ui| match self.page {
                                Page::Choose => self.choose(ui),
                                Page::Review => self.review(ui),
                                Page::Remove => self.removing(ui),
                                Page::Done => self.done(ui),
                            });
                    },
                );
                kit::divider(ui);
                ui.add_space(theme::SPACE_3);
                self.footer(ui);
            });
        kit::focus_ring(&ctx);
    }

    /// The pages in a row, each a bar over its word, as in the setup wizard.
    fn steps(&self, ui: &mut egui::Ui) {
        const GAP: f32 = 6.0;
        let count = Page::ALL.len() as f32;
        let width = (ui.available_width() - GAP * (count - 1.0)) / count;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for page in Page::ALL {
                let current = page == self.page;
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(width, STEPS_HEIGHT), egui::Sense::hover());
                response.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::Label, true, current, page.word())
                });
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(rect.min, egui::vec2(width, 3.0)),
                    1,
                    if page <= self.page {
                        theme::ACCENT
                    } else {
                        theme::SURFACE_3
                    },
                );
                ui.painter().text(
                    egui::pos2(rect.left(), rect.top() + 18.0),
                    egui::Align2::LEFT_CENTER,
                    page.word(),
                    if current {
                        theme::semibold(12.0)
                    } else {
                        egui::FontId::proportional(12.0)
                    },
                    if current {
                        theme::TEXT
                    } else if page < self.page {
                        theme::TEXT_BODY
                    } else {
                        theme::TEXT_MUTED
                    },
                );
            }
        });
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let close = || ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ui.horizontal(|ui| {
            if self.page == Page::Review
                && kit::button(ui, Kind::Secondary, Some(Icon::ChevronLeft), "Back").clicked()
            {
                self.page = Page::Choose;
            }
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match self.page {
                    Page::Choose => {
                        let ready = matches!(self.plan, Some(Ok(_)));
                        if kit::button_enabled(
                            ui,
                            ready,
                            Kind::Primary,
                            Some(Icon::ChevronRight),
                            "Continue",
                        )
                        .clicked()
                        {
                            self.page = Page::Review;
                        }
                        if kit::button(ui, Kind::Secondary, None, "Cancel").clicked() {
                            close();
                        }
                    }
                    Page::Review => {
                        if kit::button(ui, Kind::Danger, Some(Icon::Trash), "Uninstall").clicked() {
                            self.start(&ctx);
                        }
                        if kit::button(ui, Kind::Secondary, None, "Cancel").clicked() {
                            close();
                        }
                    }
                    Page::Remove => {
                        ui.label(kit::muted("This can take a few minutes."));
                    }
                    Page::Done => {
                        if kit::button(ui, Kind::Primary, None, "Close").clicked() {
                            close();
                        }
                        if self.can_retry()
                            && kit::button(ui, Kind::Secondary, Some(Icon::Refresh), "Try again")
                                .clicked()
                        {
                            self.start(&ctx);
                        }
                    }
                },
            );
        });
    }

    /// The programs are still there to run it again.
    fn can_retry(&self) -> bool {
        match &self.end {
            Some(End::Finished(outcome)) => !outcome.blocked.is_empty(),
            Some(End::Failed(_) | End::Lost) => true,
            None => false,
        }
    }

    // -----------------------------------------------------------------------
    // Choose.
    // -----------------------------------------------------------------------

    fn choose(&mut self, ui: &mut egui::Ui) {
        heading(
            ui,
            "What should be removed?",
            "The programs always go. What you keep comes back when you install them again.",
        );
        if let Some(Err(e)) = &self.plan {
            kit::callout(ui, Tone::Danger, "The uninstaller can't start", |ui| {
                body(ui, e);
                body(
                    ui,
                    "Nothing was changed. Install Nexus Instance Manager again, then uninstall it.",
                );
            });
            return;
        }
        let Some(Ok(plan)) = &self.plan else {
            kit::loading(ui, "Looking for instances");
            return;
        };
        let instances = plan.instances.clone();

        let everything = self.everything();
        let mut preset = Preset::of(self.options, everything);
        let mut choices = vec![
            (Preset::Programs, "Programs only", ""),
            (Preset::Everything, "Everything", ""),
        ];
        // Not a choice of its own: what the switches below make of it.
        if preset == Preset::Custom {
            choices.push((Preset::Custom, "Custom", ""));
        }
        if kit::segmented(ui, &mut preset, &choices) {
            self.options = match preset {
                Preset::Everything => everything,
                Preset::Programs | Preset::Custom => Options::PROGRAMS,
            };
        }
        ui.add_space(theme::SPACE_3);

        let options = &mut self.options;
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (note, help) = match &instances {
                Ok(names) if names.is_empty() => (
                    "None".to_owned(),
                    "There are no instances on this PC.".to_owned(),
                ),
                Ok(names) => (
                    names.len().to_string(),
                    format!(
                        "Windows accounts with everything in them, saved passwords and Roblox \
                         sign-ins: {}.",
                        short_list(names)
                    ),
                ),
                Err(_) => (
                    "Can't be read".to_owned(),
                    "Their list (instances.toml) is damaged or can't be opened, so they can only \
                     be kept."
                        .to_owned(),
                ),
            };
            let tone = if instances.is_ok() {
                Tone::Neutral
            } else {
                Tone::Warning
            };
            switch(
                ui,
                "Instances",
                Some((&note, tone)),
                &help,
                instances.is_ok(),
                &mut options.instances,
            );
            switch(
                ui,
                "Settings",
                None,
                "The service's settings and the manager's own.",
                true,
                &mut options.settings,
            );
            switch(
                ui,
                "History, logs and copied files",
                None,
                "Past events, the logs, and files copied out of instances.",
                true,
                &mut options.history,
            );
            switch(
                ui,
                "Put Windows settings back",
                None,
                "Remote Desktop and graphics settings return to how they were before Nexus \
                 Instance Manager, unless they were changed since.",
                true,
                &mut options.windows,
            );
        });
    }

    // -----------------------------------------------------------------------
    // Review.
    // -----------------------------------------------------------------------

    fn review(&self, ui: &mut egui::Ui) {
        heading(ui, "Ready to uninstall", "Nothing has been changed yet.");
        let options = self.options;
        let instances = self.instances().unwrap_or_default();
        let drops = if self.instances().is_some_and(<[String]>::is_empty) {
            "Every Remote Desktop connection to this PC drops for a moment."
        } else {
            "Your instances are signed out, so games running in them close. Every other Remote \
             Desktop connection to this PC drops for a moment."
        };
        let title = "Remote Desktop connections will drop";
        kit::callout(ui, Tone::Warning, title, |ui| body(ui, drops));
        if options.instances && !instances.is_empty() {
            ui.add_space(theme::SPACE_3);
            let title = format!("{} will be deleted for good", count(instances.len()));
            kit::callout(ui, Tone::Danger, &title, |ui| {
                body(ui, &instances.join(", "));
                body(
                    ui,
                    "Everything in their Windows accounts goes too. This can't be undone.",
                );
            });
        }
        ui.add_space(theme::SPACE_4);
        let (removed, kept) = self.lists();
        card_list(ui, "Removed", Icon::Trash, theme::DANGER, &removed);
        if !kept.is_empty() {
            ui.add_space(theme::SPACE_3);
            card_list(ui, "Kept", Icon::Check, theme::SUCCESS, &kept);
        }
    }

    /// What goes and what stays, in words.
    fn lists(&self) -> (Vec<String>, Vec<String>) {
        let options = self.options;
        let mut removed = vec!["Programs, background service and Remote Desktop patch".to_owned()];
        let mut kept = Vec::new();
        let instances = match self.instances() {
            Some([]) => None,
            Some(names) => Some(format!(
                "{} with passwords and Roblox sign-ins",
                count(names.len())
            )),
            None => Some("Instances".to_owned()),
        };
        for (goes, what) in [
            (options.instances, instances),
            (options.settings, Some("Settings".to_owned())),
            (
                options.history,
                Some("History, logs and copied files".to_owned()),
            ),
        ] {
            if let Some(what) = what {
                if goes { &mut removed } else { &mut kept }.push(what);
            }
        }
        if options.windows {
            removed.push("Nexus Instance Manager's changes to Windows settings".to_owned());
        } else {
            kept.push("Windows settings as they are now".to_owned());
        }
        (removed, kept)
    }

    // -----------------------------------------------------------------------
    // Remove.
    // -----------------------------------------------------------------------

    fn removing(&self, ui: &mut egui::Ui) {
        heading(
            ui,
            "Uninstalling",
            "Please leave this window open and the PC on.",
        );
        let steps = self.options.steps();
        let at = self
            .step
            .and_then(|step| steps.iter().position(|s| *s == step));
        kit::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, step) in steps.iter().enumerate() {
                if i > 0 {
                    kit::divider(ui);
                    ui.add_space(theme::SPACE_1);
                }
                let title = step.title(self.options);
                ui.horizontal(|ui| {
                    ui.set_min_height(28.0);
                    let (rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(18.0), egui::Sense::hover());
                    if at.is_some_and(|at| i < at) {
                        kit::paint_icon(
                            ui.painter(),
                            egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(14.0)),
                            Icon::Check,
                            theme::SUCCESS,
                        );
                        ui.label(RichText::new(title).color(theme::TEXT_BODY));
                    } else if i == at.unwrap_or(0) {
                        ui.put(rect, egui::Spinner::new().size(14.0));
                        ui.label(kit::strong(title));
                        if !self.detail.is_empty() {
                            ui.label(kit::muted(&self.detail));
                        }
                    } else {
                        kit::paint_mark(ui.painter(), rect.center(), Tone::Neutral, None);
                        ui.label(kit::muted(title));
                    }
                });
            }
        });
    }

    // -----------------------------------------------------------------------
    // Done.
    // -----------------------------------------------------------------------

    fn done(&self, ui: &mut egui::Ui) {
        match &self.end {
            Some(End::Finished(outcome)) if outcome.blocked.is_empty() => {
                self.removed(ui, outcome);
            }
            Some(End::Finished(outcome)) => {
                heading(
                    ui,
                    "Only partly removed",
                    "The background service is gone, but the programs are still here.",
                );
                problems(
                    ui,
                    Tone::Danger,
                    "These could not be undone",
                    &outcome.blocked,
                );
                ui.add_space(theme::SPACE_3);
                body(
                    ui,
                    "Try again. If that doesn't help, restart Windows and uninstall Nexus \
                     Instance Manager again.",
                );
                notes(ui, &outcome.notes);
            }
            Some(End::Failed(e)) => {
                heading(ui, "Nothing was removed", "The uninstall could not begin.");
                problems(ui, Tone::Danger, "What went wrong", std::slice::from_ref(e));
            }
            Some(End::Lost) | None => {
                heading(
                    ui,
                    "The uninstall stopped early",
                    "Part of Nexus Instance Manager may still be on this PC.",
                );
                body(
                    ui,
                    "Try again. If that doesn't help, restart Windows and uninstall Nexus \
                     Instance Manager again.",
                );
            }
        }
    }

    fn removed(&self, ui: &mut egui::Ui, outcome: &Outcome) {
        heading(
            ui,
            "Nexus Instance Manager is removed",
            "You can close this window.",
        );
        if !outcome.left.is_empty() {
            problems(
                ui,
                Tone::Warning,
                "These could not be deleted: delete them yourself",
                &outcome.left,
            );
            ui.add_space(theme::SPACE_3);
        }
        let options = self.options;
        let kept: Vec<String> = [
            (
                !options.instances && self.instances().is_none_or(|names| !names.is_empty()),
                "Instances",
            ),
            (!options.settings, "Settings"),
            (!options.history, "History, logs and copied files"),
        ]
        .into_iter()
        .filter(|(kept, _)| *kept)
        .map(|(_, what)| what.to_owned())
        .collect();
        if !kept.is_empty() {
            card_list(ui, "Kept for next time", Icon::Check, theme::SUCCESS, &kept);
            if let Some(Ok(plan)) = &self.plan {
                ui.add_space(theme::SPACE_2);
                ui.label(kit::muted(format!("Most of it is in {}.", plan.data)));
            }
        }
        notes(ui, &outcome.notes);
    }
}

impl eframe::App for Wizard {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}

fn heading(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(
        RichText::new(title)
            .font(theme::semibold(16.0))
            .color(theme::TEXT),
    );
    ui.add(egui::Label::new(kit::muted(subtitle)).wrap());
    ui.add_space(theme::SPACE_3);
}

fn body(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT_BODY)).wrap());
}

/// A setting with a switch, which the whole wizard names for a screen reader.
fn switch(
    ui: &mut egui::Ui,
    label: &str,
    note: Option<(&str, Tone)>,
    help: &str,
    enabled: bool,
    on: &mut bool,
) {
    kit::setting_row_explained(ui, label, note, help, 60.0, |ui| {
        ui.add_enabled_ui(enabled, |ui| {
            let response = kit::toggle(ui, on);
            let on = *on;
            response
                .widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, on, label));
        });
    });
}

fn card_list(ui: &mut egui::Ui, title: &str, icon: Icon, colour: egui::Color32, items: &[String]) {
    kit::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(kit::strong(title));
        for item in items {
            ui.horizontal(|ui| {
                kit::icon(ui, icon, 14.0, colour);
                body(ui, item);
            });
        }
    });
}

fn problems(ui: &mut egui::Ui, tone: Tone, title: &str, items: &[String]) {
    kit::callout(ui, tone, title, |ui| {
        for item in items {
            body(ui, item);
        }
    });
}

fn notes(ui: &mut egui::Ui, notes: &[String]) {
    if !notes.is_empty() {
        ui.add_space(theme::SPACE_3);
        problems(ui, Tone::Info, "Good to know", notes);
    }
}

fn count(instances: usize) -> String {
    match instances {
        1 => "1 instance".to_owned(),
        n => format!("{n} instances"),
    }
}

/// The first few names, and how many more there are.
fn short_list(names: &[String]) -> String {
    const SHOWN: usize = 4;
    if names.len() <= SHOWN + 1 {
        names.join(", ")
    } else {
        format!(
            "{} and {} more",
            names[..SHOWN].join(", "),
            names.len() - SHOWN
        )
    }
}

#[cfg(windows)]
pub use imp::run;

#[cfg(windows)]
mod imp {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    use nim_win::elevate::{self, ElevateError};
    use nim_win::{message_box, paths, security};

    use super::*;

    const LOCK: &str = "NexusInstanceManager.Uninstall";
    /// No console window for the program that does the work.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Shows the wizard, after a UAC prompt when this program has no administrator
    /// rights yet.
    pub fn run() {
        if !security::is_elevated() {
            let started = std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| {
                    match elevate::start_elevated(&exe, UNINSTALL_ARG) {
                        // The person answered No: nothing to say about it.
                        Ok(()) | Err(ElevateError::Cancelled) => Ok(()),
                        Err(e) => Err(e.to_string()),
                    }
                });
            if let Err(e) = started {
                message_box::show_error(TITLE, &format!("The uninstaller can't start: {e}"));
            }
            return;
        }
        let Some(_lock) = crate::service::single_instance(LOCK, TITLE) else {
            return;
        };
        // The program folder cannot be deleted while it is a program's current one.
        if let Ok(windows) = paths::windows_dir() {
            let _ = std::env::set_current_dir(windows);
        }
        // Windows' software renderer first: the graphics card may be full of
        // instances or broken, which can be why NIM is being removed.
        let shown = show(crate::software_renderer()).or_else(|software| {
            show(crate::graphics_card()).map_err(|e| format!("{software}; {e}"))
        });
        if let Err(e) = shown {
            message_box::show_error_with_details(
                TITLE,
                "The uninstaller can't open its window.\n\n\
                 Restart Windows and try again. Nothing was changed.",
                &format!(
                    "{e}\n\nWithout a window, from a terminal opened as administrator:\n\
                     \"{}\" uninstall",
                    service_exe().display()
                ),
            );
        }
    }

    /// Opens the wizard's window; an error when it could not be opened.
    fn show(wgpu_options: eframe::WgpuConfiguration) -> Result<(), String> {
        let opened = std::rc::Rc::new(std::cell::Cell::new(false));
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(TITLE)
                .with_icon(logo::window_icon())
                .with_inner_size(SIZE)
                .with_resizable(false)
                .with_maximize_button(false),
            centered: true,
            wgpu_options,
            ..Default::default()
        };
        let up = opened.clone();
        let ended = eframe::run_native(
            TITLE,
            options,
            Box::new(move |cc| {
                up.set(true);
                theme::install(&cc.egui_ctx);
                Ok(Box::new(Wizard::new(&cc.egui_ctx, Box::new(Program))))
            }),
        );
        match ended {
            // Opening another after this one was up would start the wizard over.
            Err(e) if !opened.get() => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    /// The installed service's program, or the one beside this program.
    fn service_exe() -> PathBuf {
        let name = paths::INSTALLED_PROGRAMS[0];
        let installed = paths::install_dir().map(|folder| folder.join(name)).ok();
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join(name)));
        installed
            .filter(|exe| exe.is_file())
            .or(beside)
            .unwrap_or_else(|| name.into())
    }

    fn command() -> Command {
        let mut command = Command::new(service_exe());
        command
            .arg("uninstall")
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        command
    }

    /// `nexus-instance-manager-service uninstall`.
    struct Program;

    impl Engine for Program {
        fn plan(&self, ctx: &egui::Context) -> Receiver<Result<Plan, String>> {
            crate::spawn(ctx, || {
                let output = command()
                    .arg("--plan")
                    .output()
                    .map_err(|e| format!("{} does not start: {e}", service_exe().display()))?;
                serde_json::from_slice(&output.stdout).map_err(|_| {
                    let said = String::from_utf8_lossy(&output.stderr);
                    match said.trim() {
                        "" => format!("it ended with {}", output.status),
                        said => said.to_owned(),
                    }
                })
            })
        }

        fn start(&self, options: Options, ctx: &egui::Context) -> Receiver<Event> {
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let child = command()
                    .args(["--wizard", &std::process::id().to_string()])
                    .args(options.args())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn();
                match child {
                    Ok(mut child) => {
                        let lines = child.stdout.take().map(BufReader::new);
                        for line in lines.into_iter().flat_map(BufRead::lines) {
                            let Ok(line) = line else { break };
                            // Anything else it prints is not for the wizard.
                            if let Ok(event) = serde_json::from_str(&line) {
                                let _ = tx.send(event);
                                ctx.request_repaint();
                            }
                        }
                        let _ = child.wait();
                    }
                    Err(e) => {
                        let _ = tx.send(Event::Failed(e.to_string()));
                    }
                }
                drop(tx);
                ctx.request_repaint();
            });
            rx
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Sender, channel};

    use super::*;

    /// Answers with `plan`, and hands out the sender of the events.
    struct Fake {
        plan: Result<Plan, String>,
        events: Sender<Sender<Event>>,
    }

    impl Engine for Fake {
        fn plan(&self, _: &egui::Context) -> Receiver<Result<Plan, String>> {
            let (tx, rx) = channel();
            tx.send(self.plan.clone()).unwrap();
            rx
        }

        fn start(&self, _: Options, _: &egui::Context) -> Receiver<Event> {
            let (tx, rx) = channel();
            self.events.send(tx).unwrap();
            rx
        }
    }

    fn wizard(instances: Result<Vec<String>, String>) -> (Wizard, Receiver<Sender<Event>>) {
        let (events, started) = channel();
        let plan = Ok(Plan {
            instances,
            data: r"C:\ProgramData\nexus-instance-manager".into(),
        });
        let mut wizard = Wizard::new(&egui::Context::default(), Box::new(Fake { plan, events }));
        wizard.poll();
        (wizard, started)
    }

    #[test]
    fn nothing_is_lost_unless_it_is_chosen() {
        let (wizard, _) = wizard(Ok(vec!["one".into()]));
        assert!(!wizard.options.deletes_data());
        assert_eq!(
            Preset::of(wizard.options, wizard.everything()),
            Preset::Programs
        );
        let (removed, kept) = wizard.lists();
        // The programs, and NIM's changes to Windows.
        assert_eq!(removed.len(), 2);
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn instances_that_cannot_be_read_are_kept() {
        let (wizard, _) = wizard(Err("damaged".into()));
        let everything = wizard.everything();
        assert!(!everything.instances && everything.settings);
        assert_eq!(Preset::of(everything, everything), Preset::Everything);
    }

    #[test]
    fn a_blocked_uninstall_can_be_tried_again() {
        let ctx = egui::Context::default();
        let (mut wizard, started) = wizard(Ok(Vec::new()));
        wizard.start(&ctx);
        let events = started.recv().unwrap();
        events.send(Event::Step(Step::RemoteDesktop)).unwrap();
        wizard.poll();
        assert_eq!(
            (wizard.page, wizard.step),
            (Page::Remove, Some(Step::RemoteDesktop))
        );
        let outcome = Outcome {
            blocked: vec!["in use".into()],
            ..Outcome::default()
        };
        events.send(Event::Finished(outcome)).unwrap();
        drop(events);
        wizard.poll();
        assert_eq!(wizard.page, Page::Done);
        assert!(wizard.can_retry());

        wizard.start(&ctx);
        let events = started.recv().unwrap();
        assert_eq!((wizard.page, wizard.step), (Page::Remove, None));
        events.send(Event::Finished(Outcome::default())).unwrap();
        wizard.poll();
        assert!(!wizard.can_retry());
    }

    #[test]
    fn an_uninstall_that_ends_without_a_word_is_not_a_success() {
        let ctx = egui::Context::default();
        let (mut wizard, started) = wizard(Ok(Vec::new()));
        wizard.start(&ctx);
        drop(started.recv().unwrap());
        wizard.poll();
        assert_eq!(wizard.end, Some(End::Lost));
        assert!(wizard.can_retry());
    }

    #[test]
    fn long_lists_of_names_are_cut() {
        let names: Vec<String> = (1..=9).map(|n| format!("demo-{n}")).collect();
        assert_eq!(
            short_list(&names),
            "demo-1, demo-2, demo-3, demo-4 and 5 more"
        );
        assert_eq!(short_list(&names[..2]), "demo-1, demo-2");
    }
}
