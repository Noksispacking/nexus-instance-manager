//! Private servers: the saved servers (a name and a link each) as edited on the
//! Settings page, and the dialog that joins one of them, or a pasted link, once.
//! Which saved server an instance joins is picked on its page or in the list.

use eframe::egui::{self, Color32, RichText};
use nim_core::protocol::InstanceStatus;
use nim_core::roblox::{MAX_LINK_CHARS, RobloxUser, server_deep_link, server_web_link};

use crate::kit::{self, Icon, Kind};
use crate::settings::{SavedServer, Settings};
use crate::theme;

const AMBER: Color32 = theme::WARNING;

/// The most characters the name of a saved server can be typed with.
const MAX_SERVER_NAME_CHARS: usize = 40;

/// What the link fields take: one more than a link can have, so that a longer
/// one that was pasted, and so cut, is reported rather than joined.
const LINK_FIELD_CHARS: usize = MAX_LINK_CHARS + 1;

/// What is wrong with the typed or pasted `link`, if anything.
fn link_problem(link: &str) -> Option<String> {
    // Exactly full: it may have been cut. One saved before there was a limit can
    // be longer still, and stays as good as it was.
    if link.chars().count() == LINK_FIELD_CHARS {
        return Some(format!(
            "That link is too long: use at most {MAX_LINK_CHARS} characters"
        ));
    }
    server_deep_link(link).err().map(|e| kit::capitalise(&e))
}

/// A server being edited, with the name it was saved under (`None`: new).
struct Row {
    was: Option<String>,
    name: String,
    link: String,
}

/// The saved servers being edited, on the Settings page. Each change is saved as
/// soon as it makes sense; a row that does not yet waits.
pub struct ServersEditor {
    rows: Vec<Row>,
    /// The row whose deletion is asked about.
    deleting: Option<usize>,
}

impl ServersEditor {
    pub fn open(settings: &Settings) -> Self {
        let rows: Vec<Row> = settings
            .servers
            .iter()
            .map(|s| Row {
                was: Some(s.name.clone()),
                name: s.name.clone(),
                link: s.link.clone(),
            })
            .collect();
        Self {
            rows,
            deleting: None,
        }
    }

    /// What is wrong with row `i`, if anything.
    fn problem(&self, i: usize) -> Option<String> {
        let row = &self.rows[i];
        let name = row.name.trim();
        if name.is_empty() {
            return Some("Give it a name".into());
        }
        if self.rows[..i].iter().any(|r| r.name.trim() == name) {
            return Some(format!("There is already a server named {name}"));
        }
        if row.link.trim().is_empty() {
            return Some("Paste its private server link".into());
        }
        link_problem(&row.link)
    }

    /// The problem of row `i` to show. A new server still being filled in has
    /// none: its empty fields say what goes in them.
    fn shown_problem(&self, i: usize) -> Option<String> {
        let row = &self.rows[i];
        let filling_in =
            row.was.is_none() && (row.name.trim().is_empty() || row.link.trim().is_empty());
        self.problem(i).filter(|_| !filling_in)
    }

    /// The instances that join the server saved as `was`.
    fn users(settings: &Settings, was: Option<&str>) -> Vec<String> {
        let Some(was) = was else {
            return Vec::new();
        };
        settings
            .instance_servers
            .iter()
            .filter(|(_, chosen)| chosen.as_str() == was)
            .map(|(instance, _)| instance.clone())
            .collect()
    }

    /// Draws the rows, and saves into `settings` what changed.
    pub fn show(&mut self, ui: &mut egui::Ui, settings: &mut Settings) {
        const NAME: f32 = 150.0;
        const DELETE: f32 = 30.0;
        let mut remove = None;
        let mut settled = false;
        let mut focused = false;
        if self.rows.is_empty() {
            kit::empty_state(ui, Icon::List, "No private servers saved", "", |_| {});
        } else {
            // Column labels, over fields of fixed widths so the delete buttons
            // line up.
            ui.horizontal(|ui| {
                ui.allocate_ui(egui::vec2(NAME, 16.0), |ui| {
                    ui.set_width(NAME);
                    ui.label(kit::eyebrow("Name"));
                });
                ui.label(kit::eyebrow("Private server link"));
            });
        }
        for i in 0..self.rows.len() {
            let problem = self.shown_problem(i);
            let users = Self::users(settings, self.rows[i].was.as_deref());
            let row = &mut self.rows[i];
            ui.horizontal(|ui| {
                let name = ui.add(
                    egui::TextEdit::singleline(&mut row.name)
                        .id_salt(("server name", i))
                        .hint_text(RichText::new("e.g. server1").color(theme::TEXT_MUTED))
                        .char_limit(MAX_SERVER_NAME_CHARS)
                        .desired_width(NAME)
                        .margin(egui::Margin::symmetric(10, 7)),
                );
                let room = ui.available_width() - DELETE - ui.spacing().item_spacing.x;
                let link = ui
                    .add(
                        egui::TextEdit::singleline(&mut row.link)
                            .id_salt(("server link", i))
                            .hint_text(
                                RichText::new("https://www.roblox.com/share?code=…&type=Server")
                                    .color(theme::TEXT_MUTED),
                            )
                            .char_limit(LINK_FIELD_CHARS)
                            .desired_width(room)
                            .margin(egui::Margin::symmetric(10, 7)),
                    )
                    // The whole link, which the field may cut off.
                    .on_hover_text(if row.link.is_empty() {
                        "Paste the link from the server's Copy link button"
                    } else {
                        row.link.as_str()
                    });
                for field in [&name, &link] {
                    settled |= field.lost_focus();
                    focused |= field.has_focus();
                }
                if kit::icon_button(ui, Icon::Trash, "Delete this server").clicked() {
                    // One never saved, or that nothing joins, goes at once.
                    if row.was.is_none() || users.is_empty() {
                        remove = Some(i);
                    } else {
                        self.deleting = Some(i);
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(20.0);
                ui.add_space(NAME + ui.spacing().item_spacing.x);
                if self.deleting == Some(i) {
                    ui.label(
                        RichText::new(format!("{} joins it.", users.join(", ")))
                            .size(12.5)
                            .color(AMBER),
                    );
                    if kit::small_link(ui, true, "Delete anyway").clicked() {
                        remove = Some(i);
                    }
                    if kit::small_link(ui, true, "Keep it").clicked() {
                        self.deleting = None;
                    }
                } else if let Some(problem) = &problem {
                    ui.label(RichText::new(problem).size(12.5).color(AMBER));
                } else if !users.is_empty() {
                    ui.label(kit::muted(format!("Joined by {}", users.join(", "))).size(12.0));
                }
            });
            ui.add_space(theme::SPACE_1);
        }
        if let Some(i) = remove {
            self.rows.remove(i);
            self.deleting = None;
            settled = true;
        }
        if kit::button(ui, Kind::Secondary, Some(Icon::Plus), "Add server").clicked() {
            self.rows.push(Row {
                was: None,
                name: next_name(self.rows.iter().map(|r| r.name.trim())),
                link: String::new(),
            });
        }
        // Once a field is left, not at every key: a half-typed name would rename
        // the server in the instances that join it.
        if settled && !focused {
            self.save(settings);
        }
    }

    /// Saves what is ready, unless a server that was saved is now incomplete:
    /// then all of it waits, so nothing is lost while it is put right.
    pub fn save(&mut self, settings: &mut Settings) {
        let ready: Vec<bool> = (0..self.rows.len())
            .map(|i| self.problem(i).is_none())
            .collect();
        if self
            .rows
            .iter()
            .zip(&ready)
            .any(|(row, ready)| row.was.is_some() && !ready)
        {
            return;
        }
        let rows: Vec<&Row> = self
            .rows
            .iter()
            .zip(&ready)
            .filter_map(|(row, ready)| ready.then_some(row))
            .collect();
        let before = (settings.servers.clone(), settings.instance_servers.clone());
        apply(&rows, settings);
        if before != (settings.servers.clone(), settings.instance_servers.clone()) {
            settings.save();
        }
        for (row, ready) in self.rows.iter_mut().zip(ready) {
            if ready {
                row.was = Some(row.name.trim().to_owned());
            }
        }
    }
}

/// Puts `rows` into `settings`: instances keep a renamed server, and forget a
/// deleted one.
fn apply(rows: &[&Row], settings: &mut Settings) {
    settings.instance_servers.retain(|_, chosen| {
        match rows
            .iter()
            .find(|r| r.was.as_deref() == Some(chosen.as_str()))
        {
            Some(row) => {
                *chosen = row.name.trim().to_string();
                true
            }
            None => false,
        }
    });
    settings.servers = rows
        .iter()
        .map(|r| SavedServer {
            name: r.name.trim().to_string(),
            link: r.link.trim().to_string(),
        })
        .collect();
}

/// The first `serverN` not taken.
fn next_name<'a>(taken: impl Iterator<Item = &'a str> + Clone) -> String {
    (1..)
        .map(|n| format!("server{n}"))
        .find(|name| !taken.clone().any(|t| t == name))
        .unwrap_or_default()
}

/// Joins a server for one instance: a saved one, or a pasted link, optionally
/// saving it as a server that instance then joins.
pub struct JoinServer {
    pub instance: String,
    /// The saved server picked, by name; `None`: the pasted link.
    server: Option<String>,
    link: String,
    save_as: String,
    place: Place,
}

/// Where Roblox opens to join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In the instance's session.
    Instance,
    /// On the desktop the manager runs on, as the instance's Roblox account.
    Desktop,
}

/// Whether a server can be joined for `instance`: in its session, or on this
/// desktop as its Roblox account.
pub fn can_join(instance: &InstanceStatus) -> bool {
    instance.running || roblox_user(instance).is_some()
}

fn roblox_user(instance: &InstanceStatus) -> Option<&RobloxUser> {
    instance.roblox.as_ref()?.user.as_ref()
}

/// Where Roblox opens: as `chosen`, unless only the other can be.
fn place(chosen: Place, instance: &InstanceStatus) -> Place {
    match (instance.running, roblox_user(instance).is_some()) {
        (false, true) => Place::Desktop,
        (_, false) => Place::Instance,
        (true, true) => chosen,
    }
}

pub enum JoinOutcome {
    Open,
    Closed,
    /// Join `link` in `instance`; `server` is its name, if it is a saved one.
    Join {
        instance: String,
        server: Option<String>,
        link: String,
    },
    /// Open the server's `page` on this desktop, as `instance`'s Roblox account.
    OnDesktop {
        instance: String,
        page: String,
    },
}

impl JoinServer {
    /// On the server `instance` joins, or the first saved one.
    pub fn open(instance: String, settings: &Settings) -> Self {
        let server = settings
            .server_for(&instance)
            .or(settings.servers.first())
            .map(|s| s.name.clone());
        Self {
            instance,
            server,
            link: String::new(),
            save_as: String::new(),
            place: Place::Instance,
        }
    }

    /// `instance`: how the instance is now; `None` once it is gone.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        settings: &mut Settings,
        instance: Option<&InstanceStatus>,
    ) -> JoinOutcome {
        let Some(instance) = instance else {
            return JoinOutcome::Closed;
        };
        let place = place(self.place, instance);
        let user = roblox_user(instance).map(RobloxUser::label);
        let mut close = false;
        let mut join = false;
        let saved = self
            .server
            .as_ref()
            .and_then(|name| settings.servers.iter().find(|s| &s.name == name))
            .cloned();
        let link = saved.as_ref().map_or(&self.link, |s| &s.link).clone();
        let save_as = self.save_as.trim().to_string();
        let taken = !save_as.is_empty() && settings.servers.iter().any(|s| s.name == save_as);
        let problem = if link.trim().is_empty() {
            Some(String::new())
        } else {
            link_problem(&link).or_else(|| match place {
                Place::Instance => None,
                Place::Desktop => server_web_link(&link).err().map(|e| kit::capitalise(&e)),
            })
        };
        let ready = problem.is_none() && can_join(instance);
        let title = format!("Join a server with {}", self.instance);
        let dialog = kit::dialog(
            ctx,
            "join-server",
            kit::DIALOG_MEDIUM,
            &title,
            None,
            true,
            |ui| {
                const CUSTOM: &str = "Custom link";
                kit::field_label(ui, "Server");
                kit::combo("join-server-choice")
                    .selected_text(
                        RichText::new(saved.as_ref().map_or(CUSTOM, |s| s.name.as_str()))
                            .color(theme::TEXT),
                    )
                    .width(ui.available_width())
                    .truncate()
                    .show_ui(ui, |ui| {
                        for server in &settings.servers {
                            let on = saved.as_ref().is_some_and(|s| s.name == server.name);
                            if ui
                                .selectable_label(on, &server.name)
                                .on_hover_text(&server.link)
                                .clicked()
                            {
                                self.server = Some(server.name.clone());
                            }
                        }
                        if ui.selectable_label(saved.is_none(), CUSTOM).clicked() {
                            self.server = None;
                        }
                    });
                ui.add_space(theme::SPACE_2);
                let mut entered = false;
                if saved.is_none() {
                    entered = self.link_fields(ui, problem.as_deref(), taken);
                } else if let Some(problem) = &problem {
                    ui.label(RichText::new(problem).size(12.5).color(AMBER));
                }
                ui.add_space(theme::SPACE_3);
                kit::field_label(ui, "Launch in");
                match (&user, instance.running) {
                    (Some(_), true) => {
                        kit::segmented(
                            ui,
                            &mut self.place,
                            &[
                                (Place::Instance, "Instance", ""),
                                (Place::Desktop, "Main Desktop", ""),
                            ],
                        );
                    }
                    (Some(_), false) => {
                        ui.label(kit::muted(
                            "Main Desktop. To launch in the instance, start it first.",
                        ));
                    }
                    (None, true) => {
                        ui.label(kit::muted(
                            "Instance. Main Desktop needs an instance with a Roblox account.",
                        ));
                    }
                    (None, false) => {
                        ui.label(kit::muted("Start the instance first."));
                    }
                }
                ui.add_space(theme::SPACE_2);
                let about = match (place, &user) {
                    (Place::Desktop, Some(user)) => format!(
                        "Starts Roblox on this desktop as {user}. If that account is playing \
                         in the instance, it is disconnected there. A browser window opens \
                         only if Roblox needs you to finish joining."
                    ),
                    _ => "If Roblox is already open there, it moves to this server.".to_owned(),
                };
                ui.label(RichText::new(about).color(theme::TEXT_BODY));
                kit::dialog_footer(ui, |ui| {
                    join = kit::button_enabled(ui, ready, Kind::Primary, Some(Icon::Play), "Join")
                        .clicked()
                        || (ready && entered);
                    close = kit::button(ui, Kind::Secondary, None, "Cancel").clicked();
                });
            },
        );
        if join {
            let link = link.trim().to_string();
            if saved.is_none() && !save_as.is_empty() {
                match settings.servers.iter_mut().find(|s| s.name == save_as) {
                    Some(saved) => saved.link = link.clone(),
                    None => settings.servers.push(SavedServer {
                        name: save_as.clone(),
                        link: link.clone(),
                    }),
                }
                settings
                    .instance_servers
                    .insert(self.instance.clone(), save_as);
                settings.save();
            }
            let instance = self.instance.clone();
            return match place {
                Place::Instance => JoinOutcome::Join {
                    instance,
                    server: saved.map(|s| s.name),
                    link,
                },
                Place::Desktop => match server_web_link(&link) {
                    Ok(page) => JoinOutcome::OnDesktop { instance, page },
                    // Not reached: Join is off while the link has a problem.
                    Err(_) => JoinOutcome::Open,
                },
            };
        }
        if close || dialog.close {
            JoinOutcome::Closed
        } else {
            JoinOutcome::Open
        }
    }

    /// The link to paste and the name to save it under. Returns whether Enter was
    /// pressed in the link.
    fn link_fields(&mut self, ui: &mut egui::Ui, problem: Option<&str>, taken: bool) -> bool {
        kit::field_label(ui, "Private server link");
        let field = ui.add(
            egui::TextEdit::singleline(&mut self.link)
                .hint_text(
                    RichText::new("https://www.roblox.com/share?code=…&type=Server")
                        .color(theme::TEXT_MUTED),
                )
                .char_limit(LINK_FIELD_CHARS)
                .desired_width(ui.available_width())
                .margin(egui::Margin::symmetric(10, 7)),
        );
        if self.link.is_empty() && ui.memory(|m| m.focused().is_none()) {
            field.request_focus();
        }
        if let Some(problem) = problem.filter(|p| !p.is_empty()) {
            ui.label(RichText::new(problem).size(12.5).color(AMBER));
        }
        ui.add_space(theme::SPACE_2);
        kit::field_label(ui, "Save as (optional)");
        ui.add(
            egui::TextEdit::singleline(&mut self.save_as)
                .hint_text(RichText::new("e.g. server1").color(theme::TEXT_MUTED))
                .char_limit(MAX_SERVER_NAME_CHARS)
                .desired_width(220.0)
                .margin(egui::Margin::symmetric(10, 7)),
        );
        if taken {
            ui.label(kit::muted("Replaces the saved server's link.").size(12.5));
        }
        field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roblox_opens_where_it_can() {
        let instance = |running: bool, user: bool| {
            let user = if user {
                r#"{"id":1,"name":"a","display_name":"a"}"#
            } else {
                "null"
            };
            let mut instance = crate::status::tests::instance();
            instance.running = running;
            instance.roblox = serde_json::from_str(&format!(
                r#"{{"launcher":"Roblox","user":{user},"setup":{{"state":"ready"}}}}"#
            ))
            .unwrap();
            instance
        };
        for chosen in [Place::Instance, Place::Desktop] {
            assert_eq!(place(chosen, &instance(true, true)), chosen);
            assert_eq!(place(chosen, &instance(false, true)), Place::Desktop);
            assert_eq!(place(chosen, &instance(true, false)), Place::Instance);
        }
        assert!(!can_join(&instance(false, false)));
    }

    #[test]
    fn joining_starts_on_the_instances_own_server() {
        let mut settings = Settings::default();
        let server = |settings: &Settings| JoinServer::open("i1".into(), settings).server;
        assert_eq!(server(&settings), None);
        for name in ["a", "b"] {
            settings.servers.push(SavedServer {
                name: name.into(),
                link: format!("https://www.roblox.com/share?code={name}&type=Server"),
            });
        }
        assert_eq!(server(&settings).as_deref(), Some("a"));
        settings.instance_servers.insert("i1".into(), "b".into());
        assert_eq!(server(&settings).as_deref(), Some("b"));
    }

    #[test]
    fn new_servers_get_the_next_free_name() {
        assert_eq!(next_name([].into_iter()), "server1");
        assert_eq!(next_name(["server1", "server3"].into_iter()), "server2");
    }

    #[test]
    fn a_link_cut_by_its_field_is_reported() {
        let link = |n: usize| {
            let end = "?privateServerLinkCode=1";
            let start = "https://www.roblox.com/games/1/";
            format!("{start}{}{end}", "x".repeat(n - start.len() - end.len()))
        };
        assert_eq!(link_problem(&link(MAX_LINK_CHARS)), None);
        // What the field keeps of a pasted link that is too long.
        let cut: String = link(MAX_LINK_CHARS * 2)
            .chars()
            .take(LINK_FIELD_CHARS)
            .collect();
        assert!(link_problem(&cut).unwrap().contains("too long"));
    }

    #[test]
    fn saved_servers_over_the_limits_are_kept() {
        let mut settings = Settings::default();
        let name = "n".repeat(MAX_SERVER_NAME_CHARS * 2);
        let link = format!(
            "https://www.roblox.com/games/1/{}?privateServerLinkCode=1",
            "x".repeat(MAX_LINK_CHARS)
        );
        settings.servers.push(SavedServer {
            name: name.clone(),
            link: link.clone(),
        });
        let mut editor = ServersEditor::open(&settings);
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            editor.show(ui, &mut settings);
        });
        output.textures_delta.clear();
        assert_eq!(editor.rows[0].name, name);
        assert_eq!(editor.rows[0].link, link);
        assert_eq!(editor.problem(0), None);
    }

    #[test]
    fn only_a_new_server_still_being_filled_in_shows_no_problem() {
        let mut editor = ServersEditor::open(&Settings::default());
        editor.rows.push(Row {
            was: None,
            name: "server1".into(),
            link: String::new(),
        });
        assert!(editor.problem(0).is_some());
        assert_eq!(editor.shown_problem(0), None);
        editor.rows[0].link = "https://example.com/".into();
        assert!(editor.shown_problem(0).is_some());
        // Emptying a saved one holds back every change, so that is said.
        editor.rows[0].was = Some("server1".into());
        editor.rows[0].link.clear();
        assert!(editor.shown_problem(0).is_some());
    }

    #[test]
    fn saving_follows_renames_and_deletes() {
        let mut settings = Settings::default();
        for (name, link) in [("a", "l1"), ("b", "l2")] {
            settings.servers.push(SavedServer {
                name: name.into(),
                link: link.into(),
            });
        }
        settings.instance_servers.insert("i1".into(), "a".into());
        settings.instance_servers.insert("i2".into(), "b".into());
        let mut editor = ServersEditor::open(&settings);
        editor.rows[0].name = "renamed".into();
        editor.rows.remove(1);
        let rows: Vec<&Row> = editor.rows.iter().collect();
        apply(&rows, &mut settings);
        assert_eq!(settings.instance_servers.get("i1").unwrap(), "renamed");
        assert!(!settings.instance_servers.contains_key("i2"));
        assert_eq!(settings.servers.len(), 1);
        assert_eq!(settings.server_for("i1").unwrap().link, "l1");
    }
}
