//! The small window that shows an update while the installer replaces the manager.
//!
//! An update runs the installer silently, as SYSTEM (nim-service's `update.rs`), and it
//! closes the manager. So the installer (installer/nexus-instance-manager.iss) puts a
//! copy of this program beside the installed ones as `paths::UPDATE_WINDOW_EXE` and runs
//! it with `SHOW_ARG`, which opens it with `WINDOW_ARG` in each session the manager is
//! open in, as that session's user. Because the new installer does this, it also shows
//! when an older version starts the update.
//!
//! The window only reads how far the installer is (`paths::UPDATE_PROGRESS_KEY`): the
//! update goes on without it. The new service opens the manager again; the window does
//! when that did not happen.

use std::time::Duration;

use eframe::egui::{self, RichText};

use crate::kit::{self, Kind};
use crate::{logo, theme};

/// Opens the window in the sessions where the manager is open: `--show-update <pid>`.
pub const SHOW_ARG: &str = "--show-update";
/// The window itself: `--update-window <pid>`, the installer's process id.
pub const WINDOW_ARG: &str = "--update-window";
const TITLE: &str = "Updating Nexus";
const SIZE: egui::Vec2 = egui::vec2(420.0, 172.0);

const LOOK_EVERY: Duration = Duration::from_millis(200);
/// How long the new service has to open the manager, before the window does.
const REOPEN_WITHIN: Duration = Duration::from_secs(15);
/// How long the window stays after it opened the manager itself.
const OPENED_WITHIN: Duration = Duration::from_secs(30);
/// An installer that takes longer hangs.
const INSTALL_WITHIN: Duration = Duration::from_secs(10 * 60);

/// How far the installer is, as it writes it: `Stage` and `Percent` in the key.
#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Closing,
    /// The programs are being replaced: 0 to 1.
    Copying(f32),
    /// The new service is registered and started.
    Service,
    Done,
    Failed(String),
}

impl Stage {
    fn read(stage: u32, percent: u32, error: Option<String>) -> Self {
        match stage {
            2 => Self::Copying(percent.min(100) as f32 / 100.0),
            3 => Self::Service,
            4 => Self::Done,
            5 => Self::Failed(error.filter(|e| !e.is_empty()).unwrap_or_else(stopped)),
            _ => Self::Closing,
        }
    }

    fn words(&self) -> &'static str {
        match self {
            Self::Closing => "Closing the old version",
            Self::Copying(_) => "Installing",
            Self::Service => "Starting the service",
            Self::Done => "Opening Nexus",
            Self::Failed(_) => "",
        }
    }

    /// Where the bar is after `waited` in this stage. The installer says how far it is
    /// only while it copies: in the others the bar slows down towards the stage's end.
    fn fraction(&self, waited: Duration) -> f32 {
        let towards =
            |from: f32, to: f32| from + (to - from) * (1.0 - (-waited.as_secs_f32() / 5.0).exp());
        match self {
            Self::Closing => towards(0.03, 0.3),
            Self::Copying(part) => 0.3 + 0.3 * part,
            Self::Service => towards(0.6, 0.9),
            Self::Done => towards(0.9, 1.0),
            Self::Failed(_) => 0.0,
        }
    }
}

fn stopped() -> String {
    "The installer stopped before it finished.".into()
}

/// What the window looks at and can do, apart from it so that this can be tested.
trait Pc {
    fn stage(&self) -> Stage;
    fn installer_runs(&self) -> bool;
    fn manager_open(&self) -> bool;
    fn open_manager(&self);
}

struct Window<P> {
    pc: P,
    stage: Stage,
    /// Since the window opened, when the stage began.
    since: Duration,
    /// The bar never goes back.
    fraction: f32,
    /// The window opened the manager itself, then.
    opened: Option<Duration>,
}

impl<P: Pc> Window<P> {
    fn new(pc: P) -> Self {
        Self {
            pc,
            stage: Stage::Closing,
            since: Duration::ZERO,
            fraction: 0.0,
            opened: None,
        }
    }

    /// Looks how the update is `now` (since the window opened). Returns whether the
    /// window has nothing left to show.
    fn look(&mut self, now: Duration) -> bool {
        if !matches!(self.stage, Stage::Done | Stage::Failed(_)) {
            // Before the stage: an installer that just ended wrote its last one first.
            let runs = self.pc.installer_runs();
            let mut stage = self.pc.stage();
            if !matches!(stage, Stage::Done | Stage::Failed(_)) && (!runs || now >= INSTALL_WITHIN)
            {
                stage = Stage::Failed(stopped());
            }
            if std::mem::discriminant(&stage) != std::mem::discriminant(&self.stage) {
                self.since = now;
            }
            self.stage = stage;
        }
        let waited = now.saturating_sub(self.since);
        self.fraction = self.fraction.max(self.stage.fraction(waited));
        if self.stage != Stage::Done {
            return false;
        }
        if self.pc.manager_open() {
            return true;
        }
        match self.opened {
            None if waited >= REOPEN_WITHIN => {
                self.pc.open_manager();
                self.opened = Some(now);
                false
            }
            None => false,
            Some(at) => now.saturating_sub(at) >= OPENED_WITHIN,
        }
    }

    /// Returns whether to close the window.
    fn show(&self, ui: &mut egui::Ui) -> bool {
        let mut close = false;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::CANVAS)
                    .inner_margin(egui::Margin::symmetric(24, theme::PAGE_MARGIN_Y)),
            )
            .show(ui, |ui| {
                logo::wordmark(ui, 100.0);
                ui.add_space(theme::SPACE_4);
                if let Stage::Failed(error) = &self.stage {
                    ui.label(
                        RichText::new("The update didn't install")
                            .font(theme::semibold(16.0))
                            .color(theme::TEXT),
                    );
                    egui::ScrollArea::vertical()
                        .max_height(42.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(error).color(theme::TEXT_BODY))
                                    .wrap(),
                            );
                        });
                    ui.add_space(theme::SPACE_2);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if kit::button(ui, Kind::Primary, None, "Open Nexus").clicked() {
                            // One that is open already comes to the front.
                            self.pc.open_manager();
                            close = true;
                        }
                    });
                    return;
                }
                ui.label(
                    RichText::new(TITLE)
                        .font(theme::semibold(16.0))
                        .color(theme::TEXT),
                );
                ui.label(kit::muted(self.stage.words()));
                ui.add_space(theme::SPACE_3);
                bar(ui, self.fraction);
            });
        close
    }
}

fn bar(ui: &mut egui::Ui, fraction: f32) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), egui::Sense::hover());
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::Role::ProgressIndicator);
        info.value = Some(f64::from(fraction));
        info
    });
    ui.painter().rect_filled(rect, 3, theme::SURFACE_3);
    let mut done = rect;
    done.set_width((rect.width() * fraction.clamp(0.0, 1.0)).max(6.0));
    ui.painter().rect_filled(done, 3, theme::ACCENT);
}

pub use imp::{run, show_in_sessions};

mod imp {
    use std::cell::Cell;
    use std::process::Command;
    use std::rc::Rc;
    use std::time::Instant;

    use nim_core::MANAGER_TITLE;
    use nim_win::{launch, paths, registry, resources, single_instance};

    use super::*;

    fn installer_pid(arg: &str) -> Option<u32> {
        let mut args = std::env::args().skip_while(|a| a != arg);
        args.nth(1)?.parse().ok()
    }

    /// `SHOW_ARG`, run by the installer as SYSTEM before it closes the manager. It writes
    /// `Shown` once the manager may be closed.
    pub fn show_in_sessions() {
        if let (Some(pid), Ok(exe)) = (installer_pid(SHOW_ARG), std::env::current_exe()) {
            let args = [WINDOW_ARG.to_owned(), pid.to_string()];
            for session in resources::sessions_running(&[paths::MANAGER_EXE]).unwrap_or_default() {
                let _ = launch::run_as_session_user(session, &exe, &args);
            }
        }
        let _ = registry::write_dword(paths::UPDATE_PROGRESS_KEY, "Shown", 1);
    }

    /// `WINDOW_ARG`.
    pub fn run() {
        let Some(installer) = installer_pid(WINDOW_ARG) else {
            return;
        };
        // As the uninstall wizard: the graphics card may be full of instances.
        if !show(installer, crate::software_renderer()) {
            show(installer, crate::graphics_card());
        }
    }

    /// Returns whether the window opened.
    fn show(installer: u32, wgpu_options: eframe::WgpuConfiguration) -> bool {
        let opened = Rc::new(Cell::new(false));
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(TITLE)
                .with_icon(logo::window_icon())
                .with_inner_size(SIZE)
                .with_resizable(false)
                .with_maximize_button(false)
                // Windows opens a window that a service started behind the others.
                .with_always_on_top(),
            centered: true,
            wgpu_options,
            ..Default::default()
        };
        let up = opened.clone();
        let _ = eframe::run_native(
            TITLE,
            options,
            Box::new(move |cc| {
                up.set(true);
                theme::install(&cc.egui_ctx);
                Ok(Box::new(App {
                    window: Window::new(ThisPc { installer }),
                    start: Instant::now(),
                    looked: None,
                }))
            }),
        );
        opened.get()
    }

    struct App {
        window: Window<ThisPc>,
        start: Instant,
        looked: Option<Instant>,
    }

    impl eframe::App for App {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let mut close = false;
            if self.looked.is_none_or(|at| at.elapsed() >= LOOK_EVERY) {
                self.looked = Some(Instant::now());
                close = self.window.look(self.start.elapsed());
            }
            if self.window.show(ui) || close {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ui.ctx().request_repaint_after(LOOK_EVERY);
        }
    }

    struct ThisPc {
        installer: u32,
    }

    impl Pc for ThisPc {
        fn stage(&self) -> Stage {
            let number = |name| registry::read_dword(paths::UPDATE_PROGRESS_KEY, name).unwrap_or(0);
            Stage::read(
                number("Stage"),
                number("Percent"),
                registry::read_string(paths::UPDATE_PROGRESS_KEY, "Error"),
            )
        }

        /// Also when Windows cannot say.
        fn installer_runs(&self) -> bool {
            resources::is_running(self.installer).unwrap_or(true)
        }

        fn manager_open(&self) -> bool {
            single_instance::window_shown(MANAGER_TITLE)
        }

        fn open_manager(&self) {
            if let Ok(folder) = paths::install_dir() {
                let _ = Command::new(folder.join(paths::MANAGER_EXE))
                    .current_dir(folder)
                    .spawn();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    struct Fake {
        stage: RefCell<Stage>,
        installer: Cell<bool>,
        manager: Cell<bool>,
        opened: Cell<u32>,
    }

    impl Pc for &Fake {
        fn stage(&self) -> Stage {
            self.stage.borrow().clone()
        }
        fn installer_runs(&self) -> bool {
            self.installer.get()
        }
        fn manager_open(&self) -> bool {
            self.manager.get()
        }
        fn open_manager(&self) {
            self.opened.set(self.opened.get() + 1);
        }
    }

    fn pc(stage: Stage) -> Fake {
        Fake {
            stage: RefCell::new(stage),
            installer: Cell::new(true),
            manager: Cell::new(false),
            opened: Cell::new(0),
        }
    }

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn closes_once_the_manager_is_open_again() {
        // Still open: not closed yet by the installer.
        let pc = pc(Stage::Closing);
        pc.manager.set(true);
        let mut window = Window::new(&pc);
        assert!(!window.look(at(0)));
        pc.manager.set(false);
        *pc.stage.borrow_mut() = Stage::Done;
        pc.installer.set(false);
        assert!(!window.look(at(5)));
        pc.manager.set(true);
        assert!(window.look(at(8)));
        assert_eq!(pc.opened.get(), 0);
    }

    #[test]
    fn opens_the_manager_once_when_the_service_does_not() {
        let pc = pc(Stage::Done);
        let mut window = Window::new(&pc);
        assert!(!window.look(at(1)));
        assert!(!window.look(at(17)));
        assert!(!window.look(at(18)));
        assert_eq!(pc.opened.get(), 1);
        assert!(window.look(at(60)));
    }

    #[test]
    fn an_installer_that_ends_or_hangs_without_a_word_failed() {
        for (runs, now) in [(false, at(1)), (true, INSTALL_WITHIN)] {
            let pc = pc(Stage::Copying(0.5));
            pc.installer.set(runs);
            let mut window = Window::new(&pc);
            assert!(!window.look(now));
            assert_eq!(window.stage, Stage::Failed(stopped()));
            // It stays for the person to read, though the old version is open again.
            pc.manager.set(true);
            assert!(!window.look(now + at(100)));
        }
    }

    #[test]
    fn reads_what_the_installer_writes() {
        assert_eq!(Stage::read(0, 0, None), Stage::Closing);
        assert_eq!(Stage::read(2, 50, None), Stage::Copying(0.5));
        assert_eq!(Stage::read(4, 100, None), Stage::Done);
        let failed = |error: &str| Stage::read(5, 0, Some(error.into()));
        assert_eq!(failed("in use"), Stage::Failed("in use".into()));
        assert_eq!(failed(""), Stage::Failed(stopped()));
    }

    #[test]
    fn the_bar_only_goes_forward() {
        let pc = pc(Stage::Closing);
        let mut window = Window::new(&pc);
        let mut last = 0.0;
        for (second, stage) in [
            Stage::Closing,
            Stage::Copying(0.0),
            Stage::Copying(1.0),
            Stage::Service,
            Stage::Done,
        ]
        .into_iter()
        .enumerate()
        {
            *pc.stage.borrow_mut() = stage;
            window.look(at(second as u64 * 10));
            assert!(window.fraction >= last && window.fraction <= 1.0);
            last = window.fraction;
        }
    }
}
