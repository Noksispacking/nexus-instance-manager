//! What uninstalling NIM can remove, and how the program that does it
//! (`nexus-instance-manager-service uninstall`) tells the uninstall wizard in the
//! manager how far it is: one JSON [`Event`] per line on its standard output.

use serde::{Deserialize, Serialize};

/// What is removed besides the service and the programs, which always go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// The instances: their Windows accounts with everything in them, passwords,
    /// Roblox sign-ins and launcher downloads.
    pub instances: bool,
    /// The settings of the service and of the manager.
    pub settings: bool,
    /// History and logs, and the manager's downloads of what was copied out of
    /// instances.
    pub history: bool,
    /// Puts the Windows settings NIM changed back as they were.
    pub windows: bool,
}

impl Options {
    /// What the wizard starts with: nothing that installing NIM again does not bring back.
    pub const PROGRAMS: Self = Self {
        instances: false,
        settings: false,
        history: false,
        windows: true,
    };

    pub const EVERYTHING: Self = Self {
        instances: true,
        settings: true,
        history: true,
        windows: true,
    };

    /// Each option's flag on the command line.
    fn flags(&mut self) -> [(&'static str, &mut bool); 4] {
        [
            ("--remove-instances", &mut self.instances),
            ("--remove-settings", &mut self.settings),
            ("--remove-history", &mut self.history),
            ("--restore-windows", &mut self.windows),
        ]
    }

    /// The options `args` ask for; `None` when one of them is not an option.
    pub fn from_args(args: &[&str]) -> Option<Self> {
        let mut options = Self::default();
        for arg in args {
            if *arg == "--all" {
                options = Self::EVERYTHING;
                continue;
            }
            let (_, on) = options.flags().into_iter().find(|(flag, _)| flag == arg)?;
            *on = true;
        }
        Some(options)
    }

    /// The arguments that ask for these options.
    pub fn args(mut self) -> Vec<&'static str> {
        self.flags()
            .into_iter()
            .filter_map(|(flag, on)| on.then_some(flag))
            .collect()
    }

    /// Whether something is deleted that installing NIM again does not bring back.
    pub fn deletes_data(self) -> bool {
        self.instances || self.settings || self.history
    }

    /// What is done, in order.
    pub fn steps(self) -> Vec<Step> {
        let mut steps = vec![Step::Service, Step::RemoteDesktop, Step::Instances];
        if self.windows {
            steps.push(Step::Windows);
        }
        steps.push(Step::Files);
        steps
    }
}

/// A part of the uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Service,
    RemoteDesktop,
    /// Removed, or only signed out when they are kept.
    Instances,
    Windows,
    Files,
}

impl Step {
    pub fn title(self, options: Options) -> &'static str {
        match self {
            Self::Service => "Stop and remove the service",
            Self::RemoteDesktop => "Undo the Remote Desktop patch and automatic logon",
            Self::Instances if options.instances => "Remove the instances",
            Self::Instances => "Sign the instances out",
            Self::Windows => "Put Windows' settings back",
            Self::Files => "Delete the programs and files",
        }
    }
}

/// How an uninstall went.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Problems that kept the programs in place: uninstall can be run again.
    pub blocked: Vec<String>,
    /// What is left behind although the uninstall went through.
    pub left: Vec<String>,
    /// For the person to know.
    pub notes: Vec<String>,
}

impl Outcome {
    /// Nothing was blocked or left behind.
    pub fn complete(&self) -> bool {
        self.blocked.is_empty() && self.left.is_empty()
    }
}

/// What the uninstall reports while it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// This step began; the ones before it are over.
    Step(Step),
    /// What the step is busy with.
    Detail(String),
    Finished(Outcome),
    /// It could not begin: nothing was removed.
    Failed(String),
}

/// What there is to remove, for the wizard to show (`uninstall --plan`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// The instances' names, or why they cannot be read (then they cannot be
    /// removed either).
    pub instances: Result<Vec<String>, String>,
    /// The folder of the service's data, where what is kept stays.
    pub data: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_survive_the_command_line() {
        for bits in 0..16 {
            let options = Options {
                instances: bits & 1 != 0,
                settings: bits & 2 != 0,
                history: bits & 4 != 0,
                windows: bits & 8 != 0,
            };
            assert_eq!(Options::from_args(&options.args()), Some(options));
        }
        assert_eq!(Options::from_args(&["--all"]), Some(Options::EVERYTHING));
        assert_eq!(Options::from_args(&["--remove-instance"]), None);
    }

    #[test]
    fn the_files_go_last_and_the_service_first() {
        for options in [Options::default(), Options::EVERYTHING] {
            let steps = options.steps();
            assert_eq!(steps.first(), Some(&Step::Service));
            assert_eq!(steps.last(), Some(&Step::Files));
            assert_eq!(steps.contains(&Step::Windows), options.windows);
        }
    }

    #[test]
    fn an_event_is_one_line() {
        let event = Event::Finished(Outcome {
            blocked: vec!["one:\nin use".into()],
            ..Outcome::default()
        });
        let line = serde_json::to_string(&event).unwrap();
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), event);
    }
}
