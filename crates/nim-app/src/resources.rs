//! What NIM and everything it runs costs the PC, read by the service once a
//! second while it is shown: all of it on This PC, the PC's meters over the live
//! previews, and an instance's own share on its page.
//!
//! Grouped as NIM's own programs, Windows' Remote Desktop service hosts, and one
//! group per instance with every program in its session (Roblox and its launcher,
//! and Windows' per-session programs such as dwm, csrss and rdpclip).

use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Layout, RichText, Stroke};
use nim_core::protocol::InstanceStatus;
use nim_core::resources::{ProcessRole, ProcessUsage, ResourceSnapshot, Totals, format_bytes};

use crate::kit::{self, Column, Icon, Kind, Tone};
use crate::{service, theme};

/// Height of a process row, and of a group's row.
const ROW: f32 = 30.0;
const GROUP_ROW: f32 = 38.0;

/// How often the window asks for a new reading.
const EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Cpu,
    Memory,
    Gpu,
    GpuMemory,
    Disk,
    Network,
    Name,
}

impl SortBy {
    /// The direction a column sorts in when first clicked: largest first for
    /// figures, A to Z for names.
    fn descending_first(self) -> bool {
        self != Self::Name
    }

    /// `processes` in this order, largest (or A) first; reversed when not
    /// `descending` (for names, when `descending` is false: Z first).
    fn sort_dir(self, processes: &mut [&ProcessUsage], descending: bool) {
        self.sort(processes);
        if descending != self.descending_first() {
            processes.reverse();
        }
    }

    fn sort(self, processes: &mut [&ProcessUsage]) {
        let by = |a: &&ProcessUsage, b: &&ProcessUsage| match self {
            Self::Cpu => b
                .cpu_percent
                .unwrap_or(0.0)
                .total_cmp(&a.cpu_percent.unwrap_or(0.0)),
            Self::Memory => b.private_bytes.cmp(&a.private_bytes),
            Self::Gpu => b
                .gpu_percent
                .unwrap_or(0.0)
                .total_cmp(&a.gpu_percent.unwrap_or(0.0)),
            Self::GpuMemory => b.gpu_dedicated.cmp(&a.gpu_dedicated),
            Self::Disk => b.disk_rate.cmp(&a.disk_rate),
            Self::Network => b.network_rate.cmp(&a.network_rate),
            Self::Name => shown_name(a)
                .to_lowercase()
                .cmp(&shown_name(b).to_lowercase()),
        };
        processes.sort_by(|a, b| by(a, b).then_with(|| a.pid.cmp(&b.pid)));
    }
}

/// A group of rows in the table.
struct Group<'a> {
    key: String,
    title: String,
    hint: String,
    processes: Vec<&'a ProcessUsage>,
}

pub struct ResourcesWindow {
    pending: Option<Receiver<Result<ResourceSnapshot, String>>>,
    latest: Option<Result<ResourceSnapshot, String>>,
    asked: Option<Instant>,
    paused: bool,
    sort: SortBy,
    /// Largest first (for names, A first) when true.
    descending: bool,
    /// Groups folded shut, by key.
    folded: HashSet<String>,
}

impl Default for ResourcesWindow {
    fn default() -> Self {
        Self {
            pending: None,
            latest: None,
            asked: None,
            paused: false,
            sort: SortBy::Cpu,
            descending: true,
            folded: HashSet::new(),
        }
    }
}

impl ResourcesWindow {
    /// The page is about to be shown: take a fresh reading right away. The first
    /// has no CPU or GPU averages yet, so the second is asked for soon after.
    pub fn activate(&mut self) {
        self.asked = None;
        self.pending = None;
        // Averages start again from this visit, not from the last reading
        // taken before the page was left.
        self.latest = None;
    }

    /// Reads from the service while shown.
    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.pending
            && let Ok(result) = rx.try_recv()
        {
            self.pending = None;
            let first = result
                .as_ref()
                .is_ok_and(|snapshot| snapshot.interval_ms.is_none());
            self.latest = Some(result);
            if first {
                // Averages need a second reading: take it sooner.
                self.asked = Instant::now().checked_sub(EVERY / 2);
            }
        }
        let due = self.asked.is_none_or(|at| at.elapsed() >= EVERY);
        if self.pending.is_none() && due && !self.paused {
            self.pending = Some(crate::spawn(ctx, service::resources));
            self.asked = Some(Instant::now());
        }
        if !self.paused {
            ctx.request_repaint_after(EVERY);
        }
    }

    /// The PC's load, then every program grouped by what it belongs to.
    pub fn usage(&mut self, ui: &mut egui::Ui, instances: &[InstanceStatus]) {
        self.poll(ui.ctx());
        match &self.latest {
            None => kit::loading(ui, "Taking the first reading…"),
            Some(Err(e)) => {
                kit::callout(ui, Tone::Danger, "Can't read resource use", |ui| {
                    ui.add(egui::Label::new(RichText::new(e).color(theme::TEXT_BODY)).wrap());
                });
            }
            Some(Ok(snapshot)) => {
                let snapshot = snapshot.clone();
                self.contents(ui, &snapshot, instances);
            }
        }
    }

    /// The whole PC's meters in one line, over the live previews. Shares the
    /// readings (and the Pause) of This PC.
    pub fn strip(&mut self, ui: &mut egui::Ui) {
        self.poll(ui.ctx());
        let room = egui::vec2(ui.available_width(), kit::METER_HEIGHT);
        ui.allocate_ui_with_layout(room, Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_size(room);
            match &self.latest {
                Some(Ok(snapshot)) => strip_meters(ui, snapshot),
                Some(Err(e)) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Can't read resource use: {e}"))
                                .color(theme::DANGER),
                        )
                        .truncate(),
                    );
                }
                None => kit::loading(ui, "Reading resource use…"),
            }
        });
    }

    /// What every program in the session of `instance` uses together; `None`
    /// until read, or while nothing runs there.
    pub fn of_instance(&mut self, ctx: &egui::Context, instance: &str) -> Option<Totals> {
        self.poll(ctx);
        let Some(Ok(snapshot)) = &self.latest else {
            return None;
        };
        let totals = Totals::of(
            snapshot
                .processes
                .iter()
                .filter(|p| p.instance.as_deref() == Some(instance)),
        );
        (totals.processes > 0).then_some(totals)
    }

    /// The table's controls, laid out right to left in the page's header.
    pub fn controls(&mut self, ui: &mut egui::Ui) {
        let (icon, hint) = if self.paused {
            (Icon::Play, "Read every second again")
        } else {
            (Icon::Pause, "Pause: keep the figures as they are")
        };
        if kit::icon_button(ui, icon, hint).clicked() {
            self.paused = !self.paused;
        }
        let any_folded = !self.folded.is_empty();
        let (label, hint) = if any_folded {
            ("Expand all", "Show every program in every group")
        } else {
            ("Collapse all", "Fold every group to its totals")
        };
        if kit::button(ui, Kind::Ghost, None, label)
            .on_hover_text(hint)
            .clicked()
        {
            if any_folded {
                self.folded.clear();
            } else {
                self.folded.insert("*".into());
            }
        }
        if let Some(Ok(snapshot)) = &self.latest
            && snapshot.interval_ms.is_none()
        {
            ui.label(kit::muted("Measuring CPU and GPU…").size(12.0));
        }
        if self.paused {
            kit::badge(ui, "Paused", Tone::Warning);
        }
    }

    /// The table's headings: figures right-aligned over their figures, and a
    /// click on one that sorts orders the programs in each group by it (again: the other way).
    fn sort_header(&mut self, ui: &mut egui::Ui, columns: &Columns) {
        const HEADINGS: [(&str, Option<SortBy>, bool); 10] = [
            ("Program", Some(SortBy::Name), false),
            ("PID", None, true),
            ("CPU", Some(SortBy::Cpu), true),
            ("Memory", Some(SortBy::Memory), true),
            ("In RAM", None, true),
            ("GPU", Some(SortBy::Gpu), true),
            ("GPU memory", Some(SortBy::GpuMemory), true),
            ("Disk", Some(SortBy::Disk), true),
            ("Network", Some(SortBy::Network), true),
            ("Threads", None, true),
        ];
        let width = columns.widths.iter().sum::<f32>();
        let (row, _) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::hover());
        ui.painter()
            .hline(row.x_range(), row.bottom(), Stroke::new(1.0, theme::BORDER));
        let headings = columns.shown.iter().map(|c| HEADINGS[*c]);
        let cells = kit::cells(row, &columns.widths);
        for (cell, (heading, sort, numeric)) in cells.into_iter().zip(headings) {
            let on = sort == Some(self.sort);
            let colour = if on { theme::TEXT } else { theme::TEXT_MUTED };
            let text =
                ui.painter()
                    .layout_no_wrap(heading.to_owned(), theme::semibold(11.5), colour);
            let arrow = 12.0;
            let total = text.size().x + if sort.is_some() { arrow + 4.0 } else { 0.0 };
            let left = if numeric {
                cell.right() - total
            } else {
                cell.left()
            };
            let y = cell.center().y;
            let text_width = text.size().x;
            let text_height = text.size().y;
            ui.painter()
                .galley(egui::pos2(left, y - text_height / 2.0), text, colour);
            let Some(sort) = sort else {
                continue;
            };
            let hit = egui::Rect::from_min_max(
                egui::pos2(left - 4.0, row.top()),
                egui::pos2(left + total + 4.0, row.bottom()),
            );
            let response = ui
                .interact(
                    hit,
                    ui.scope_id().with(("sort", heading)),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(format!("Sort the programs by {}", heading.to_lowercase()));
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(left + text_width + 4.0 + arrow / 2.0, y),
                egui::Vec2::splat(arrow),
            );
            if on {
                // Down: largest (or A) first.
                let icon = if self.descending == sort.descending_first() {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronUp
                };
                kit::paint_icon(ui.painter(), icon_rect, icon, theme::ACCENT_TEXT);
            } else if response.hovered() || response.has_focus() {
                kit::paint_icon(ui.painter(), icon_rect, Icon::Sort, theme::TEXT_MUTED);
            }
            if response.clicked() {
                if on {
                    self.descending = !self.descending;
                } else {
                    self.sort = sort;
                    self.descending = sort.descending_first();
                }
            }
        }
    }

    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &ResourceSnapshot,
        instances: &[InstanceStatus],
    ) {
        machine(ui, snapshot);
        for problem in &snapshot.problems {
            kit::callout(ui, Tone::Warning, "Part of the reading is missing", |ui| {
                ui.label(RichText::new(problem).color(theme::TEXT_BODY));
            });
            ui.add_space(theme::SPACE_2);
        }
        let groups = groups(snapshot, instances);
        let all = Totals::of(groups.iter().flat_map(|g| g.processes.iter().copied()));
        ui.add_space(theme::SPACE_3);

        let fold_all = self.folded.remove("*");
        if fold_all {
            self.folded.extend(groups.iter().map(|g| g.key.clone()));
        }
        kit::card()
            .inner_margin(egui::Margin::same(1))
            .show(ui, |ui| {
                // The totals of everything, over the table.
                ui.horizontal(|ui| {
                    ui.set_height(46.0);
                    ui.add_space(kit::CELL_PAD);
                    ui.label(
                        RichText::new("NIM and everything it runs")
                            .text_style(theme::section_style())
                            .color(theme::TEXT),
                    );
                    let summary = format!(
                        "{} CPU, {} memory, {} GPU memory, {} disk, {} network in {} programs",
                        percent(Some(all.cpu_percent)).trim(),
                        size(all.private_bytes),
                        size(all.gpu_dedicated),
                        rate(Some(all.disk_rate)),
                        rate(Some(all.network_rate)),
                        all.processes,
                    );
                    let without_session: Vec<&str> = instances
                        .iter()
                        .filter(|i| i.running && i.session.is_none())
                        .map(|i| i.name.as_str())
                        .collect();
                    let waiting = (!without_session.is_empty())
                        .then(|| format!("No session yet: {}", without_session.join(", ")));
                    let summary = ui.add(egui::Label::new(kit::muted(summary)).truncate());
                    let Some(waiting) = waiting else {
                        return;
                    };
                    // At the end of the line where it fits, else on hover.
                    let text = ui.painter().layout_no_wrap(
                        waiting.clone(),
                        egui::FontId::proportional(12.0),
                        theme::TEXT_MUTED,
                    );
                    if text.size().x + 2.0 * kit::CELL_PAD > ui.available_width() {
                        summary.on_hover_text(waiting);
                        return;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(kit::CELL_PAD);
                        ui.label(kit::muted(waiting).size(12.0));
                    });
                });
                let columns = Columns::for_room(ui.available_width());
                self.sort_header(ui, &columns);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for group in groups {
                            self.group_rows(ui, &columns, group);
                        }
                    });
            });
    }

    fn group_rows(&mut self, ui: &mut egui::Ui, columns: &Columns, mut group: Group<'_>) {
        let folded = self.folded.contains(&group.key);
        let totals = Totals::of(group.processes.iter().copied());
        let (row, cells) = kit::table_row(ui, &columns.widths, GROUP_ROW, false);
        ui.painter()
            .rect_filled(row.rect, 0, theme::tint(theme::SURFACE_2, 160));
        let toggle = ui
            .interact(
                row.rect,
                ui.scope_id().with(("group", &group.key)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(&group.hint);
        if toggle.clicked() {
            if folded {
                self.folded.remove(&group.key);
            } else {
                self.folded.insert(group.key.clone());
            }
        }
        kit::in_cell(ui, cells[0], |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let chevron = if folded {
                Icon::ChevronRight
            } else {
                Icon::ChevronDown
            };
            kit::icon(ui, chevron, 14.0, theme::TEXT_MUTED);
            ui.add(egui::Label::new(kit::strong(&group.title)).truncate());
        });
        kit::in_cell(ui, cells[1], |ui| {
            let programs = match totals.processes {
                1 => "1 program".to_owned(),
                n => format!("{n} programs"),
            };
            ui.label(kit::muted(programs).size(12.0));
        });
        let figures = [
            String::new(),
            String::new(),
            percent(Some(totals.cpu_percent)),
            mb(totals.private_bytes),
            mb(totals.working_set),
            percent(Some(totals.gpu_percent)),
            mb(totals.gpu_dedicated),
            rate(Some(totals.disk_rate)),
            rate(Some(totals.network_rate)),
            totals.threads.to_string(),
        ];
        for (cell, column) in cells.iter().zip(&columns.shown).skip(2) {
            figure(ui, *cell, &figures[*column], true);
        }
        if folded {
            return;
        }
        self.sort.sort_dir(&mut group.processes, self.descending);
        for p in group.processes {
            process_row(ui, columns, p);
        }
    }
}

/// The table's columns that have room: which of them (as in the headings), and
/// their widths.
struct Columns {
    shown: Vec<usize>,
    widths: Vec<f32>,
}

impl Columns {
    /// Where the window is too narrow for all of them, the threads, then the memory
    /// in RAM and then the GPU memory are left to each program's tooltip.
    fn for_room(room: f32) -> Self {
        let fixed = |widths: &[f32]| widths.iter().map(|w| Column::Fixed(*w)).collect();
        let (shown, figures): (Vec<usize>, Vec<Column>) = if room >= 1080.0 {
            (
                (0..10).collect(),
                fixed(&[84.0, 76.0, 108.0, 108.0, 140.0, 112.0, 102.0, 102.0, 84.0]),
            )
        } else if room >= 954.0 {
            (
                (0..9).collect(),
                fixed(&[84.0, 70.0, 102.0, 102.0, 118.0, 108.0, 102.0, 102.0]),
            )
        } else if room >= 774.0 {
            (
                vec![0, 1, 2, 3, 5, 6, 7, 8],
                fixed(&[84.0, 66.0, 92.0, 114.0, 100.0, 84.0, 84.0]),
            )
        } else {
            (
                vec![0, 1, 2, 3, 5, 7, 8],
                fixed(&[84.0, 66.0, 92.0, 100.0, 84.0, 84.0]),
            )
        };
        let name = Column::Flex {
            min: 150.0,
            weight: 1.0,
        };
        let spec: Vec<Column> = std::iter::once(name).chain(figures).collect();
        let widths = kit::columns(room, &spec);
        Self { shown, widths }
    }
}

/// An amount of memory, in the unit that suits it.
pub fn size(bytes: u64) -> String {
    format_bytes(bytes).trim().to_owned()
}

/// `used` of `total`, naming the unit once where both share it: `13.0 of 16.0 GB`.
fn used_of(used: u64, total: u64) -> String {
    let (used, total) = (size(used), size(total));
    match (used.split_once(' '), total.split_once(' ')) {
        (Some((figure, a)), Some((_, b))) if a == b => format!("{figure} of {total}"),
        _ => format!("{used} of {total}"),
    }
}

/// `text` with the figures in it rounded: `13 of 16 GB` for `13.0 of 16.0 GB`.
fn whole_units(text: &str) -> String {
    text.split(' ')
        .map(|word| match word.parse::<f64>() {
            Ok(figure) if figure >= 1.0 => format!("{figure:.0}"),
            _ => word.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A figure in a cell, right-aligned in tabular figures.
fn figure(ui: &mut egui::Ui, cell: egui::Rect, text: &str, strong: bool) -> egui::Response {
    let colour = if strong {
        theme::TEXT
    } else {
        theme::TEXT_BODY
    };
    kit::in_cell_with(ui, cell, Layout::right_to_left(Align::Center), |ui| {
        ui.label(RichText::new(text.trim()).monospace().color(colour))
    })
}

/// Memory in the table, always in MB (as Task Manager shows it), so a column
/// reads in one unit: `1,046.2 MB`, `0.0 MB`.
fn mb(bytes: u64) -> String {
    let tenths = (bytes as f64 / (1024.0 * 1024.0) * 10.0).round() as u64;
    let whole = (tenths / 10).to_string();
    let mut grouped = String::new();
    for (i, digit) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("{grouped}.{} MB", tenths % 10)
}

/// Bytes a second: `0 KB/s`, `312 KB/s`, `4.2 MB/s`; `–` while not measured.
fn rate(bytes: Option<u64>) -> String {
    const KB: f64 = 1024.0;
    match bytes {
        None => "–".into(),
        Some(0) => "0 KB/s".into(),
        Some(b) if (b as f64) < 999.5 * KB => {
            format!("{:.0} KB/s", (b as f64 / KB).max(1.0))
        }
        Some(b) => format!("{:.1} MB/s", b as f64 / (KB * KB)),
    }
}

fn percent(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{v:5.1}%"),
        None => "    –".into(),
    }
}

fn process_row(ui: &mut egui::Ui, columns: &Columns, p: &ProcessUsage) {
    let mut hint = format!(
        "{} (process {}, parent {}, session {})",
        p.name, p.pid, p.parent_pid, p.session_id
    );
    if !p.services.is_empty() {
        hint.push_str(&format!("\nHosts: {}", p.services.join(", ")));
    }
    if let Some(about) = about(p) {
        hint.push('\n');
        hint.push_str(about);
    }
    hint.push_str(&format!(
        "\nIn RAM: {}\nGPU memory: {}\nThreads: {}\nHandles: {}\nGPU shared memory: {}",
        mb(p.working_set),
        mb(p.gpu_dedicated),
        p.threads,
        p.handles,
        format_bytes(p.gpu_shared)
    ));
    let name = match (p.role, p.services.is_empty()) {
        (Some(ProcessRole::RemoteDesktop), false) => {
            format!("{} ({})", p.name, p.services.join(", "))
        }
        _ => shown_name(p).to_owned(),
    };
    let (row, cells) = kit::table_row(ui, &columns.widths, ROW, false);
    ui.interact(
        row.rect,
        ui.scope_id().with(("process", p.pid)),
        egui::Sense::hover(),
    )
    .on_hover_text(hint);
    kit::in_cell(ui, cells[0], |ui| {
        ui.add_space(22.0);
        ui.add(egui::Label::new(RichText::new(name).color(theme::TEXT_BODY)).truncate());
    });
    let gpu = match (&p.gpu_engine, p.gpu_percent) {
        (Some(engine), Some(v)) if v >= 0.05 => format!("{} {engine}", percent(Some(v)).trim()),
        (_, v) => percent(v),
    };
    let figures = [
        String::new(),
        p.pid.to_string(),
        percent(p.cpu_percent),
        mb(p.private_bytes),
        mb(p.working_set),
        gpu,
        mb(p.gpu_dedicated),
        rate(p.disk_rate),
        rate(p.network_rate),
        p.threads.to_string(),
    ];
    for (cell, column) in cells.iter().zip(&columns.shown).skip(1) {
        figure(ui, *cell, &figures[*column], false);
    }
}

/// What a program is called in the list. NIM's own have long file names that begin
/// alike, so they go by what they are; the file name is in the tooltip.
fn shown_name(p: &ProcessUsage) -> &str {
    match p.role {
        Some(ProcessRole::Service) => "NIM service",
        Some(ProcessRole::Manager) => "NIM manager",
        Some(ProcessRole::Agent) => "NIM helper",
        Some(ProcessRole::Browser) => "NIM browser window",
        _ => &p.name,
    }
}

/// What a well-known program is, for its tooltip.
fn about(p: &ProcessUsage) -> Option<&'static str> {
    match p.role? {
        ProcessRole::Service => {
            return Some(
                "The NIM service: runs the instances' connections and decodes their screens.",
            );
        }
        ProcessRole::Manager => return Some("This manager window."),
        ProcessRole::Agent => return Some("NIM's helper inside the instance's session."),
        ProcessRole::Browser => {
            return Some("WebView2: draws the browser windows NIM opens, in several processes.");
        }
        ProcessRole::RemoteDesktop => {
            return Some(
                "Windows' Remote Desktop service host: the RDP server, which encodes every session's screen.",
            );
        }
        ProcessRole::Nim | ProcessRole::Session => {}
    }
    let name = p.name.to_ascii_lowercase();
    Some(match name.trim_end_matches(".exe") {
        "dwm" => "Desktop Window Manager: composes the session's screen.",
        "csrss" => "Client/Server Runtime: Windows' core of the session.",
        "winlogon" => "Signs the session in and out.",
        "rdpclip" => "Remote Desktop's clipboard.",
        "rdpinput" => "Remote Desktop's touch and pen input.",
        "fontdrvhost" => "Font driver host of the session.",
        "logonui" => "The sign-in screen.",
        "explorer" => "The session's desktop and taskbar.",
        "robloxplayerbeta" => "Roblox.",
        "robloxcrashhandler" => "Roblox's crash handler.",
        n if n.contains("bloxstrap") || n.contains("corestrap") || n.contains("fishstrap") => {
            "The Roblox launcher."
        }
        _ => return None,
    })
}

/// The strip's row of meters: the PC's CPU and memory, and the main graphics
/// card's busiest engine and memory.
fn strip_meters(ui: &mut egui::Ui, snapshot: &ResourceSnapshot) {
    let m = &snapshot.machine;
    // Whole units where the window leaves the names little room.
    let brief = ui.available_width() < 700.0;
    let used_of = |used: u64, total: u64| {
        let text = used_of(used, total);
        if brief { whole_units(&text) } else { text }
    };
    let mut meters: Vec<(String, String, Option<f32>)> = vec![
        (
            format!("CPU · {} threads", m.logical_cpus),
            percent(m.cpu_percent).trim().to_owned(),
            m.cpu_percent.map(|v| v / 100.0),
        ),
        (
            "Memory".to_owned(),
            used_of(m.memory_used, m.memory_total),
            (m.memory_total > 0).then(|| m.memory_used as f32 / m.memory_total as f32),
        ),
    ];
    if let Some(gpu) = snapshot.gpus.iter().max_by_key(|g| g.dedicated_total) {
        let busiest = gpu.busiest();
        meters.push((
            match busiest {
                Some((kind, _)) => format!("GPU · {kind}"),
                None => "GPU".to_owned(),
            },
            busiest.map_or("–".into(), |(_, v)| percent(Some(v)).trim().to_owned()),
            busiest.map(|(_, v)| v / 100.0),
        ));
        meters.push((
            "GPU memory".to_owned(),
            match gpu.dedicated_used {
                Some(used) => used_of(used, gpu.dedicated_total),
                None => format!("– of {}", size(gpu.dedicated_total)),
            },
            gpu.dedicated_used
                .filter(|_| gpu.dedicated_total > 0)
                .map(|u| u as f32 / gpu.dedicated_total as f32),
        ));
    }
    let gap = 24.0;
    let count = meters.len() as f32;
    let width = ((ui.available_width() - gap * (count - 1.0)) / count).floor();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (label, value, fraction) in &meters {
            ui.push_id(("strip", label.as_str()), |ui| {
                kit::meter(ui, width, label, value, *fraction);
            });
        }
    });
}

/// The whole PC, and each graphics card, as meters.
fn machine(ui: &mut egui::Ui, snapshot: &ResourceSnapshot) {
    let m = &snapshot.machine;
    type Meter = (String, String, Option<f32>);
    let pc: Vec<Meter> = vec![
        (
            format!("CPU · {} threads", m.logical_cpus),
            percent(m.cpu_percent).trim().to_owned(),
            m.cpu_percent.map(|v| v / 100.0),
        ),
        (
            "Memory".to_owned(),
            used_of(m.memory_used, m.memory_total),
            (m.memory_total > 0).then(|| m.memory_used as f32 / m.memory_total as f32),
        ),
        (
            "Committed".to_owned(),
            used_of(m.commit_used, m.commit_limit),
            (m.commit_limit > 0).then(|| m.commit_used as f32 / m.commit_limit as f32),
        ),
    ];
    // One row per GPU: how busy, and its memory.
    let gpus: Vec<(String, [Meter; 2])> = snapshot
        .gpus
        .iter()
        .map(|gpu| {
            let busiest = gpu.busiest();
            let engines = gpu
                .engines
                .iter()
                .filter(|(_, v)| *v >= 0.5)
                .map(|(kind, v)| format!("{} {v:.0}%", kind.trim_start_matches("Video")))
                .collect::<Vec<_>>()
                .join(" · ");
            let busy = (
                "Busiest engine".to_owned(),
                match busiest {
                    Some(_) if !engines.is_empty() => engines,
                    Some(_) => "idle".into(),
                    None => "–".into(),
                },
                busiest.map(|(_, v)| v / 100.0),
            );
            let mut text = match gpu.dedicated_used {
                Some(used) => used_of(used, gpu.dedicated_total),
                None => format!("– of {}", size(gpu.dedicated_total)),
            };
            if let Some(shared) = gpu.shared_used.filter(|&s| s > 0) {
                text.push_str(&format!(" (+{} shared)", format_bytes(shared)));
            }
            let memory = (
                "Dedicated memory".to_owned(),
                text,
                gpu.dedicated_used
                    .filter(|_| gpu.dedicated_total > 0)
                    .map(|used| used as f32 / gpu.dedicated_total as f32),
            );
            (gpu.name.clone(), [busy, memory])
        })
        .collect();
    // The PC in one row, then a row for each graphics card under its name.
    let gap = theme::SPACE_5;
    let row = |ui: &mut egui::Ui, salt: &str, meters: &[Meter]| {
        let count = meters.len().max(1) as f32;
        let width = ((ui.available_width() - gap * (count - 1.0)) / count).floor();
        ui.push_id(salt, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (label, value, fraction) in meters {
                    kit::meter(ui, width, label, value, *fraction);
                }
            });
        });
    };
    kit::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = theme::SPACE_2;
        row(ui, "pc", &pc);
        for (index, (name, meters)) in gpus.iter().enumerate() {
            ui.add_space(theme::SPACE_1);
            kit::divider(ui);
            ui.add_space(theme::SPACE_1);
            ui.label(kit::eyebrow(name));
            row(ui, &format!("gpu {index}"), meters);
        }
    });
}

/// Whether `name` is one of the programs NIM ships.
fn is_shipped(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.trim_end_matches(".exe"),
        "nexus-instance-manager"
            | "nexus-instance-manager-service"
            | "nexus-instance-manager-agent"
            | "nexus-instance-manager-setup"
    )
}

/// NIM's own programs, Remote Desktop's service hosts, development tools,
/// then one group per instance in the manager's order.
fn groups<'a>(snapshot: &'a ResourceSnapshot, instances: &[InstanceStatus]) -> Vec<Group<'a>> {
    let processes = &snapshot.processes;
    // NIM's programs that ship (the service, this manager, the agent and
    // setup) apart from development tools, which only run
    // on a developer's PC and are not part of what NIM costs.
    let development = |p: &ProcessUsage| p.role == Some(ProcessRole::Nim) && !is_shipped(&p.name);
    let mut groups = vec![
        Group {
            key: "nim".into(),
            title: "NIM".into(),
            hint: "The service, this manager and its browser windows.".into(),
            processes: processes
                .iter()
                .filter(|p| {
                    p.instance.is_none()
                        && !development(p)
                        && matches!(
                            p.role,
                            Some(
                                ProcessRole::Service
                                    | ProcessRole::Manager
                                    | ProcessRole::Agent
                                    | ProcessRole::Browser
                                    | ProcessRole::Nim
                            )
                        )
                })
                .collect(),
        },
        Group {
            key: "rdp".into(),
            title: "Remote Desktop Services".into(),
            hint: "Windows' Remote Desktop service hosts (TermService, UmRdpService, \
                   SessionEnv). TermService runs the RDP server and encodes every \
                   session's screen."
                .into(),
            processes: processes
                .iter()
                .filter(|p| p.instance.is_none() && p.role == Some(ProcessRole::RemoteDesktop))
                .collect(),
        },
        Group {
            key: "development".into(),
            title: "Development".into(),
            hint: "NIM's development tools running on this PC. They are not part of NIM itself."
                .into(),
            processes: processes
                .iter()
                .filter(|p| p.instance.is_none() && development(p))
                .collect(),
        },
    ];
    let mut names: Vec<&str> = instances.iter().map(|i| i.name.as_str()).collect();
    for p in processes {
        if let Some(name) = &p.instance
            && !names.contains(&name.as_str())
        {
            names.push(name);
        }
    }
    for name in names {
        let members: Vec<&ProcessUsage> = processes
            .iter()
            .filter(|p| p.instance.as_deref() == Some(name))
            .collect();
        if members.is_empty() {
            continue;
        }
        let session = members[0].session_id;
        groups.push(Group {
            key: format!("instance:{name}"),
            title: format!("{name} (session {session})"),
            hint: "Every program in the instance's session: Roblox, its launcher, \
                   NIM's agent and Windows' own (dwm, csrss, rdpclip, …)."
                .into(),
            processes: members,
        });
    }
    groups.retain(|g| !g.processes.is_empty());
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_unit_is_named_once() {
        const GB: u64 = 1024 * 1024 * 1024;
        assert_eq!(used_of(13 * GB, 16 * GB), "13.0 of 16.0 GB");
        assert_eq!(used_of(GB / 2, 16 * GB), "512 MB of 16.0 GB");
        assert_eq!(whole_units("41.3 of 63.7 GB"), "41 of 64 GB");
        assert_eq!(whole_units("0.50 of 8.00 GB"), "0.50 of 8 GB");
    }

    #[test]
    fn every_column_set_fits_its_room() {
        // The page's widths at 150%, 125% and 100%.
        for (room, count) in [(660.0, 7), (786.0, 8), (980.0, 9), (1100.0, 10)] {
            let columns = Columns::for_room(room);
            assert_eq!(columns.shown.len(), count);
            assert_eq!(columns.widths.len(), count);
            let total: f32 = columns.widths.iter().sum();
            assert!((total - room).abs() < 0.5, "{total} of {room}");
            // The name, and the figures as wide as they need.
            assert!(columns.widths[0] >= 150.0);
            assert!(columns.widths[1] >= 84.0);
        }
    }

    #[test]
    fn rates_read_in_the_unit_that_suits_them() {
        assert_eq!(rate(None), "–");
        assert_eq!(rate(Some(0)), "0 KB/s");
        assert_eq!(rate(Some(200)), "1 KB/s", "little, not nothing");
        assert_eq!(rate(Some(312 * 1024)), "312 KB/s");
        assert_eq!(rate(Some(1023 * 1024)), "1.0 MB/s");
        assert_eq!(rate(Some(4_404_019)), "4.2 MB/s");
    }

    #[test]
    fn memory_is_always_in_megabytes() {
        assert_eq!(mb(0), "0.0 MB");
        assert_eq!(mb(512 * 1024), "0.5 MB");
        assert_eq!(mb(1_097_000_000), "1,046.2 MB");
        assert_eq!(mb(12 * 1024 * 1024 * 1024), "12,288.0 MB");
    }

    #[test]
    fn own_programs_go_by_what_they_are() {
        let named = |role, name: &str| ProcessUsage {
            role,
            name: name.to_owned(),
            ..ProcessUsage::default()
        };
        let service = named(
            Some(ProcessRole::Service),
            "nexus-instance-manager-service.exe",
        );
        assert_eq!(shown_name(&service), "NIM service");
        let roblox = named(Some(ProcessRole::Session), "RobloxPlayerBeta.exe");
        assert_eq!(shown_name(&roblox), "RobloxPlayerBeta.exe");
    }
}
