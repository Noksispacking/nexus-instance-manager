//! The machine-wide Windows settings NIM changes, as they were before it was
//! first installed (`host-before.json`), so that uninstalling can put them back.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use nim_core::performance::{DISABLE_WDDM_DRIVER, POLICY_KEY, Setting, WDDM_DRIVER};
use nim_store::ServiceConfig;
use nim_win::registry;

use crate::host::{RDP_TCP, TERMINAL_SERVER};
use crate::tuning::{FIRST_SIGN_IN, WIDGETS, WIDGETS_OFF};

/// In `%ProgramData%\nexus-instance-manager`.
pub const FILE: &str = "host-before.json";
const TERM_PARAMETERS: &str = r"SYSTEM\CurrentControlSet\Services\TermService\Parameters";
const DENY_CONNECTIONS: &str = "fDenyTSConnections";

/// Values by `key\name`; `null`: there was none.
type Values = BTreeMap<String, Option<u32>>;

/// What to do with a value when NIM was installed by a version that kept no
/// record of the settings before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unrecorded {
    /// Windows has none of its own: delete NIM's.
    Delete,
    /// It may well have been like this before: leave it.
    Leave,
}

/// A value NIM sets.
#[derive(Debug, Clone, Copy)]
struct Managed {
    key: &'static str,
    name: &'static str,
    /// What NIM sets it to; `None`: it removes it. Anything else found there is
    /// someone else's, and stays.
    ours: Option<u32>,
    unrecorded: Unrecorded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    key: &'static str,
    name: &'static str,
    data: Option<u32>,
}

fn id(key: &str, name: &str) -> String {
    format!(r"{key}\{name}")
}

/// The values NIM sets with the settings in `config`.
fn managed(config: &ServiceConfig, several_cards: bool) -> Vec<Managed> {
    let value = |key, name, ours, unrecorded| Managed {
        key,
        name,
        ours,
        unrecorded,
    };
    let mut all = vec![
        value(
            TERMINAL_SERVER,
            DENY_CONNECTIONS,
            Some(0),
            Unrecorded::Leave,
        ),
        value(RDP_TCP, "fPromptForPassword", Some(0), Unrecorded::Leave),
        value(RDP_TCP, "SecurityLayer", Some(2), Unrecorded::Leave),
        value(RDP_TCP, "UserAuthentication", Some(1), Unrecorded::Leave),
        value(
            TERM_PARAMETERS,
            "ServiceDllUnloadOnStop",
            Some(1),
            Unrecorded::Leave,
        ),
    ];
    for setting in Setting::ALL {
        if let Some(on) = setting.wanted(&config.performance) {
            all.push(value(
                setting.key(),
                setting.value_name(),
                setting.data(on, several_cards),
                Unrecorded::Delete,
            ));
        }
    }
    if config.performance.gpu_rendering == Some(true) {
        all.push(value(POLICY_KEY, WDDM_DRIVER, Some(1), Unrecorded::Delete));
        all.push(value(
            POLICY_KEY,
            DISABLE_WDDM_DRIVER,
            None,
            Unrecorded::Leave,
        ));
    }
    if config.tuning.windows {
        for ((key, name), ours) in FIRST_SIGN_IN.into_iter().zip([0, 1]) {
            all.push(value(key, name, Some(ours), Unrecorded::Delete));
        }
        // Always noted before it is set (see `sync_widgets`).
        all.push(value(
            WIDGETS.0,
            WIDGETS.1,
            Some(WIDGETS_OFF),
            Unrecorded::Leave,
        ));
    }
    all
}

/// Notes the values as they are now, before NIM is first installed. `config`: the
/// settings left from an earlier install, whose record counts while its changes to
/// Windows were not put back.
pub fn save(data_dir: &Path, config: &ServiceConfig) -> io::Result<()> {
    let several_cards = crate::host::several_cards();
    let earlier = load(data_dir).filter(|before| {
        !were_put_back(
            &managed(config, several_cards),
            before,
            registry::read_dword,
        )
    });
    let all = managed(&ServiceConfig::default(), several_cards);
    write(data_dir, &noted(&all, earlier, registry::read_dword))
}

/// Whether the values were put back since `before` was noted. Told by the policies,
/// which hardly anyone else changes: none that NIM changed is as NIM sets it. Remote
/// Desktop itself says nothing, since people turn it on themselves.
fn were_put_back(
    managed: &[Managed],
    before: &Values,
    current: impl Fn(&str, &str) -> Option<u32>,
) -> bool {
    let mut changed = managed
        .iter()
        .filter(|m| m.unrecorded == Unrecorded::Delete)
        .filter(|m| {
            before
                .get(&id(m.key, m.name))
                .is_some_and(|data| *data != m.ours)
        })
        .peekable();
    changed.peek().is_some() && changed.all(|m| current(m.key, m.name) != m.ours)
}

/// The record to keep: `earlier`, with what it lacks as it is now, unless that may be
/// NIM's own doing. Without `earlier`, everything as it is now.
fn noted(
    managed: &[Managed],
    earlier: Option<Values>,
    current: impl Fn(&str, &str) -> Option<u32>,
) -> Values {
    let fresh = earlier.is_none();
    let mut values = earlier.unwrap_or_default();
    for m in managed {
        let now = current(m.key, m.name);
        if fresh || now != m.ours {
            values.entry(id(m.key, m.name)).or_insert(now);
        }
    }
    values
}

fn load(data_dir: &Path) -> Option<Values> {
    serde_json::from_slice(&std::fs::read(data_dir.join(FILE)).ok()?).ok()
}

/// What `sync_widgets` does about the Widgets policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Widgets {
    Nothing,
    /// Note the value as it is (unless it is noted already), then turn Widgets off.
    TurnOff,
    /// Set the noted value again if NIM's is still there, and drop the note.
    PutBack(Option<u32>),
}

fn widgets_step(wanted: bool, noted: Option<Option<u32>>, now: Option<u32>) -> Widgets {
    match (wanted, noted) {
        (true, Some(_)) if now == Some(WIDGETS_OFF) => Widgets::Nothing,
        (true, _) => Widgets::TurnOff,
        (false, Some(before)) => Widgets::PutBack(before),
        (false, None) => Widgets::Nothing,
    }
}

/// Turns Widgets off for the whole PC while `[tuning] windows` is on, and puts
/// the setting back once it is not. An install from before NIM did this has no
/// note of the setting, so it is made here, before the first change.
pub fn sync_widgets(data_dir: &Path, wanted: bool) -> io::Result<()> {
    let (key, name) = WIDGETS;
    let now = registry::read_dword(key, name);
    let mut values = match std::fs::read(data_dir.join(FILE)) {
        Ok(bytes) => serde_json::from_slice::<Values>(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Values::new(),
        Err(e) => return Err(e),
    };
    match widgets_step(wanted, values.get(&id(key, name)).copied(), now) {
        Widgets::Nothing => {}
        Widgets::TurnOff => {
            if let std::collections::btree_map::Entry::Vacant(entry) = values.entry(id(key, name)) {
                entry.insert(now);
                write(data_dir, &values)?;
            }
            registry::write_dword(key, name, WIDGETS_OFF).map_err(io::Error::other)?;
            tracing::info!("Widgets turned off for this PC");
        }
        Widgets::PutBack(before) => {
            if now == Some(WIDGETS_OFF) && before != now {
                match before {
                    Some(data) => registry::write_dword(key, name, data),
                    None => registry::delete_value(key, name),
                }
                .map_err(io::Error::other)?;
                tracing::info!("Widgets setting put back");
            }
            values.remove(&id(key, name));
            write(data_dir, &values)?;
        }
    }
    Ok(())
}

/// Replaces the file whole, so a crash cannot leave half of it.
fn write(data_dir: &Path, values: &Values) -> io::Result<()> {
    let new = data_dir.join(format!("{FILE}.new"));
    std::fs::write(&new, serde_json::to_vec_pretty(values)?)?;
    std::fs::rename(new, data_dir.join(FILE))
}

/// The changes that put back what NIM set and nobody changed since.
fn plan(
    managed: &[Managed],
    before: Option<&Values>,
    current: impl Fn(&str, &str) -> Option<u32>,
) -> Vec<Change> {
    managed
        .iter()
        .filter_map(|m| {
            let now = current(m.key, m.name);
            if now != m.ours {
                return None;
            }
            let recorded = before.and_then(|values| values.get(&id(m.key, m.name)));
            let data = match (recorded, m.unrecorded) {
                (Some(data), _) => *data,
                (None, Unrecorded::Delete) => None,
                (None, Unrecorded::Leave) => return None,
            };
            (data != now).then_some(Change {
                key: m.key,
                name: m.name,
                data,
            })
        })
        .collect()
}

/// Puts the settings back. Returns whether all are back (the record is then out of
/// date), and what the person should know: what could not be put back, and what became
/// of Remote Desktop itself.
pub fn restore(data_dir: &Path, config: &ServiceConfig) -> (bool, Vec<String>) {
    let before = load(data_dir);
    let mut notes = Vec::new();
    let mut failed = Values::new();
    for change in plan(
        &managed(config, crate::host::several_cards()),
        before.as_ref(),
        registry::read_dword,
    ) {
        let result = match change.data {
            Some(data) => registry::write_dword(change.key, change.name, data),
            None => registry::delete_value(change.key, change.name),
        };
        match result {
            Ok(()) if change.name == DENY_CONNECTIONS => {
                notes.push("Remote Desktop is off again, as it was before NIM.".into());
            }
            Ok(()) => {}
            Err(e) => {
                notes.push(format!("Could not put {} back: {e}", change.name));
                failed.insert(id(change.key, change.name), change.data);
            }
        }
    }
    let known = before.is_some_and(|b| b.contains_key(&id(TERMINAL_SERVER, DENY_CONNECTIONS)));
    if !known && registry::read_dword(TERMINAL_SERVER, DENY_CONNECTIONS) == Some(0) {
        notes.push(
            "Remote Desktop is still on: this NIM was installed before it kept a record of \
             whether it was on. If you do not use it, turn it off in Settings > System > \
             Remote Desktop."
                .into(),
        );
    }
    // Only these are still to be put back, should NIM be installed again.
    if !failed.is_empty()
        && let Err(e) = write(data_dir, &failed)
    {
        tracing::warn!("cannot keep the record of the Windows settings: {e}");
    }
    (failed.is_empty(), notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(name: &str, changes: &[Change]) -> Option<Option<u32>> {
        changes.iter().find(|c| c.name == name).map(|c| c.data)
    }

    /// Windows with every value as NIM sets it.
    fn as_nim_sets(managed: &[Managed]) -> impl Fn(&str, &str) -> Option<u32> {
        let values: Values = managed
            .iter()
            .map(|m| (id(m.key, m.name), m.ours))
            .collect();
        move |key, name| values.get(&id(key, name)).copied().flatten()
    }

    #[test]
    fn recorded_values_come_back() {
        let managed = managed(&ServiceConfig::default(), false);
        let before: Values = [
            (id(TERMINAL_SERVER, DENY_CONNECTIONS), Some(1)),
            (id(RDP_TCP, "fPromptForPassword"), Some(0)),
            (id(POLICY_KEY, "ImageQuality"), Some(3)),
            (id(POLICY_KEY, "AVC444ModePreferred"), None),
            (id(POLICY_KEY, DISABLE_WDDM_DRIVER), Some(1)),
        ]
        .into();
        let changes = plan(&managed, Some(&before), as_nim_sets(&managed));
        assert_eq!(find(DENY_CONNECTIONS, &changes), Some(Some(1)));
        assert_eq!(find("fPromptForPassword", &changes), None, "was the same");
        assert_eq!(find("ImageQuality", &changes), Some(Some(3)));
        assert_eq!(find("AVC444ModePreferred", &changes), Some(None));
        assert_eq!(find(DISABLE_WDDM_DRIVER, &changes), Some(Some(1)));
    }

    #[test]
    fn remote_desktop_comes_back_as_it_was() {
        let managed = managed(&ServiceConfig::default(), false);
        let names = [DENY_CONNECTIONS, "SecurityLayer", "UserAuthentication"];
        let after = |before: [Option<u32>; 3]| {
            let keys = [TERMINAL_SERVER, RDP_TCP, RDP_TCP];
            let before: Values = (0..3).map(|i| (id(keys[i], names[i]), before[i])).collect();
            let changes = plan(&managed, Some(&before), as_nim_sets(&managed));
            names.map(|name| find(name, &changes))
        };
        // It was on, and as strict as NIM makes it.
        assert_eq!(after([Some(0), Some(2), Some(1)]), [None; 3]);
        assert_eq!(
            after([Some(0), Some(1), Some(0)]),
            [None, Some(Some(1)), Some(Some(0))]
        );
        assert_eq!(
            after([Some(1), None, Some(0)]),
            [Some(Some(1)), Some(None), Some(Some(0))]
        );
    }

    #[test]
    fn an_old_record_counts_until_it_was_put_back() {
        let managed = managed(&ServiceConfig::default(), false);
        let before: Values = managed
            .iter()
            .map(|m| (id(m.key, m.name), None))
            .chain([(id(TERMINAL_SERVER, DENY_CONNECTIONS), Some(1))])
            .collect();
        let nims = as_nim_sets(&managed);
        assert!(!were_put_back(&managed, &before, &nims));
        assert_eq!(noted(&managed, Some(before.clone()), &nims), before);

        // Put back, and then the person turned Remote Desktop on.
        let now = |_: &str, name: &str| (name == DENY_CONNECTIONS).then_some(0);
        assert!(were_put_back(&managed, &before, now));
        let fresh = noted(&managed, None, now);
        assert_eq!(
            fresh[&id(TERMINAL_SERVER, DENY_CONNECTIONS)],
            Some(0),
            "it stays on"
        );
        assert_eq!(fresh.len(), managed.len());
    }

    #[test]
    fn without_a_record_only_nims_own_values_go() {
        let managed = managed(&ServiceConfig::default(), false);
        let changes = plan(&managed, None, as_nim_sets(&managed));
        assert_eq!(find(DENY_CONNECTIONS, &changes), None);
        assert_eq!(find("fPromptForPassword", &changes), None);
        assert_eq!(find("bEnumerateHWBeforeSW", &changes), Some(None));
        assert_eq!(find("DWMFRAMEINTERVAL", &changes), Some(None));
        assert_eq!(find("DisablePrivacyExperience", &changes), Some(None));
    }

    #[test]
    fn values_changed_since_stay() {
        let managed = managed(&ServiceConfig::default(), false);
        let before: Values = managed.iter().map(|m| (id(m.key, m.name), None)).collect();
        assert_eq!(plan(&managed, Some(&before), |_, _| Some(77)), vec![]);
    }

    #[test]
    fn widgets_come_back_as_they_were() {
        let managed = managed(&ServiceConfig::default(), false);
        for (noted, change) in [
            (None, Some(None)),
            (Some(1), Some(Some(1))),
            (Some(0), None),
        ] {
            let before: Values = [(id(WIDGETS.0, WIDGETS.1), noted)].into();
            let changes = plan(&managed, Some(&before), as_nim_sets(&managed));
            assert_eq!(find(WIDGETS.1, &changes), change);
        }
        // Never noted: NIM never set it, so it is someone else's.
        assert_eq!(
            find(WIDGETS.1, &plan(&managed, None, as_nim_sets(&managed))),
            None
        );
    }

    #[test]
    fn widgets_follow_the_tuning_setting() {
        assert_eq!(widgets_step(true, None, None), Widgets::TurnOff);
        // Off already, by someone else: noted, so that it stays off later.
        assert_eq!(widgets_step(true, None, Some(0)), Widgets::TurnOff);
        assert_eq!(widgets_step(true, Some(None), Some(1)), Widgets::TurnOff);
        assert_eq!(widgets_step(true, Some(None), Some(0)), Widgets::Nothing);
        assert_eq!(
            widgets_step(false, Some(None), Some(0)),
            Widgets::PutBack(None)
        );
        assert_eq!(widgets_step(false, None, Some(0)), Widgets::Nothing);
    }

    #[test]
    fn settings_left_to_windows_are_not_touched() {
        let mut config = ServiceConfig::default();
        config.performance.high_quality = None;
        config.tuning.windows = false;
        let names: Vec<_> = managed(&config, false).iter().map(|m| m.name).collect();
        assert!(!names.contains(&"ImageQuality"));
        assert!(!names.contains(&"EnableFirstLogonAnimation"));
    }
}
