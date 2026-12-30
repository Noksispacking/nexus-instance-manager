//! Checks of the PC's Remote Desktop configuration, and which of them the service
//! fixes by itself.

use serde::{Deserialize, Serialize};

pub const REMOTE_DESKTOP: &str = "remote-desktop";
pub const SERVICE: &str = "remote-desktop-service";
pub const SECURITY_LAYER: &str = "security-layer";
pub const NLA: &str = "nla";
pub const TIME_LIMITS: &str = "time-limits";
pub const PASSWORD_PROMPT: &str = "password-prompt";
pub const SINGLE_SESSION: &str = "single-session";
pub const CONNECTION_LIMIT: &str = "connection-limit";
pub const REMOTE_LOGON: &str = "remote-logon";
pub const LISTENER: &str = "listener";
pub const SERVICE_FILES: &str = "service-files";
pub const CONCURRENT_SESSIONS: &str = "concurrent-sessions";
pub const GPU_SESSIONS: &str = "gpu-sessions";

/// Where Windows' user rights are set.
const RIGHTS_PATH: &str = "secpol.msc > Local Policies > User Rights Assignment";

/// Well-known groups every instance account belongs to: Everyone, Authenticated
/// Users, Users, Remote Desktop Users and "Local account". Refusing Remote Desktop
/// sign-in to any of them refuses it to the instances.
const INSTANCE_GROUPS: [&str; 5] = [
    "S-1-1-0",
    "S-1-5-11",
    "S-1-5-32-545",
    "S-1-5-32-555",
    "S-1-5-113",
];

const POLICY_PATH: &str = "gpedit.msc > Computer Configuration > Administrative Templates > \
                           Windows Components > Remote Desktop Services > Remote Desktop Session Host";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckLevel {
    Ok,
    Advice,
    Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCheck {
    pub id: String,
    pub title: String,
    pub level: CheckLevel,
    pub detail: String,
    pub fixable: bool,
}

/// A setting that can be set locally and overridden by Group Policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Setting {
    pub local: Option<u32>,
    pub policy: Option<u32>,
}

impl Setting {
    pub fn effective(&self) -> Option<u32> {
        self.policy.or(self.local)
    }

    fn by_policy(&self) -> bool {
        self.policy.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostFacts {
    /// `fDenyTSConnections`
    pub connections_denied: Setting,
    /// `SecurityLayer`: 0 = RDP Security Layer, 1 = negotiate, 2 = TLS.
    pub security_layer: Setting,
    /// `UserAuthentication`: 1 = Network Level Authentication required.
    pub nla: Setting,
    /// `fPromptForPassword`: 1 = always show the sign-in screen, ignoring the
    /// credentials the client sent.
    pub prompt_for_password: Setting,
    pub service_running: bool,
    /// Session time limits set by Group Policy, in milliseconds.
    pub idle_limit: Option<u32>,
    pub disconnected_limit: Option<u32>,
    pub connection_limit: Option<u32>,
    /// `fSingleSessionPerUser`: 1 = each account has at most one session, so a
    /// reconnection goes back into it.
    pub single_session: Setting,
    /// `MaxInstanceCount`: the most Remote Desktop connections Windows accepts at
    /// once (the listener's value, and Group Policy's).
    pub max_connections: Setting,
    /// How many instances there are.
    pub instances: usize,
    /// Accounts and groups refused Remote Desktop sign-in
    /// (`SeDenyRemoteInteractiveLogonRight`); `None` if it could not be read.
    pub remote_logon_denied: Option<Vec<Account>>,
    /// Whether `TermService` is installed at all.
    pub service_installed: bool,
    /// The port the Remote Desktop listener is configured with.
    pub port: u16,
    /// The process `TermService` runs in, while it runs.
    pub service_process: Option<u32>,
    /// Processes listening on `port`; `None` if the table could not be read.
    pub listeners: Option<Vec<u32>>,
    /// The DLL `TermService` loads, as configured, and Windows' own.
    pub service_dll: Option<String>,
    pub windows_service_dll: Option<String>,
    /// The file version of `service_dll`.
    pub service_dll_version: Option<String>,
    /// NIM's Remote Desktop patch (TermWrap), which lets client Windows —
    /// Home too — accept several Remote Desktop sessions at once.
    pub rdp_patch: RdpPatchInfo,
    /// The hardware GPUs DXGI lists for this PC, by name (the software renderer
    /// is not counted).
    pub gpus: Vec<String>,
    /// `bEnumerateHWBeforeSW` (the session policy): 1 = sessions use the
    /// graphics card instead of Windows' software renderer.
    pub gpu_rendering: Option<u32>,
    /// `fEnableWddmDriver`: 0 makes sessions use the old XDDM display driver.
    pub wddm_driver: Option<u32>,
    /// `DisableWddmDriver`: a legacy override that turns the WDDM display
    /// driver off; removed by NIM when GPU rendering is on.
    pub disable_wddm_driver: Option<u32>,
}

/// What the last change to NIM's Remote Desktop patch did: install, repair or
/// removal, or the failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchAttempt {
    /// Unix milliseconds.
    pub at_ms: i64,
    /// `"applied"`, `"repaired"`, `"removed"` or `"failed"`.
    pub action: String,
    pub ok: bool,
    /// The System Restore point made before the change, when one was.
    #[serde(default)]
    pub restore_point: Option<i64>,
    /// Whether TermWrap was loaded in `TermService` afterwards.
    #[serde(default)]
    pub loaded: Option<bool>,
    /// Why it failed, or what was only partly done (no restore point, shim not
    /// loaded).
    #[serde(default)]
    pub detail: Option<String>,
    /// How many tries in a row have failed, this one included.
    #[serde(default)]
    pub failures: u32,
    /// NIM's and Windows' versions at the time: with others, it may work.
    #[serde(default)]
    pub versions: String,
}

/// After this many failed tries in a row NIM leaves Remote Desktop unpatched.
pub const PATCH_TRIES: u32 = 3;

impl PatchAttempt {
    /// Whether NIM no longer patches by itself, with the versions there are now.
    pub fn given_up(&self, versions: &str) -> bool {
        !self.ok && self.failures >= PATCH_TRIES && self.versions == versions
    }

    /// How many failures in a row one more makes.
    pub fn failures_after(last: Option<&Self>, versions: &str) -> u32 {
        1 + last
            .filter(|last| !last.ok && last.versions == versions)
            .map_or(0, |last| last.failures)
    }
}

/// NIM's Remote Desktop patch (TermWrap), which NIM keeps applied unless it is turned
/// off: what the host shows now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RdpPatchInfo {
    /// `TermService`'s `ServiceDll` is NIM's TermWrap.
    pub ours: bool,
    /// Both TermWrap files are in place with the expected contents.
    pub files_ok: bool,
    /// `TermWrap.dll` is loaded in the running `TermService` process.
    pub loaded: bool,
    /// The configured `ServiceDll`, with `%…%` expanded; `None` if unreadable.
    pub service_dll: Option<String>,
    /// The `ServiceDll` before NIM's, kept in `ServiceDll.nim-before`.
    pub previous_dll: Option<String>,
    /// TermWrap's version, such as `v0.7`.
    pub version: String,
    /// This edition of Windows needs a patch (or another RDP wrapper) to host
    /// several sessions at once: client editions do, Server does not.
    pub needs_patch: bool,
    /// Turned off by the person (`rdp_patch` in `service.toml`).
    pub off: bool,
    /// It failed [`PATCH_TRIES`] times in a row: only the person tries it again.
    pub given_up: bool,
    /// The last install, repair or removal, when one was made.
    pub last: Option<PatchAttempt>,
    /// The DLL of another program's Remote Desktop wrapper, when Remote Desktop
    /// Services is set to load that. NIM replaces it only when the person says so.
    pub wrapper: Option<String>,
}

/// How the service's install begins its error when it stopped for want of a System
/// Restore point: the setup wizard then lets the person go on without one.
pub const NO_RESTORE_POINT: &str =
    "Nothing was installed yet, because there is no System Restore point";

/// How the person turns System Protection on.
pub const TURN_PROTECTION_ON: &str = "Search Start for \"Create a restore point\" and open it. \
    Select the Windows drive, choose Configure, then Turn on system protection, and OK";

/// Which program's Remote Desktop wrapper `dll` is, for a message.
pub fn wrapper_name(dll: &str) -> &'static str {
    let dll = dll.to_ascii_lowercase();
    if dll.contains("rdpwrapkit") {
        "RDPWrapKit"
    } else if dll.contains("rdpwrap") || dll.contains("rdp wrapper") {
        "RDP Wrapper"
    } else {
        "Another Remote Desktop wrapper"
    }
}

/// What the person has to do before NIM's patch takes the place of the wrapper `dll`.
pub fn wrapper_warning(dll: &str) -> String {
    format!(
        "{} is in use on this PC ({dll}). It changes Remote Desktop in the same way as NIM, \
         and the two cannot run together. Close all Remote Desktop sessions and close or \
         uninstall the wrapper, then choose Replace it: NIM's own patch takes over.",
        wrapper_name(dll)
    )
}

/// An account or group, as Windows names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    /// String SID, such as `S-1-5-32-555`.
    pub sid: String,
    /// `DOMAIN\name`, or the SID when it has no name.
    pub name: String,
}

fn check(id: &str, title: &str, level: CheckLevel, detail: String, fixable: bool) -> HostCheck {
    HostCheck {
        id: id.into(),
        title: title.into(),
        level,
        detail,
        fixable: fixable && level != CheckLevel::Ok,
    }
}

fn policy_note(setting: &Setting, policy: &str) -> String {
    if setting.by_policy() {
        format!(" It is set by Group Policy, so change it in {POLICY_PATH} > {policy}.")
    } else {
        String::new()
    }
}

pub fn evaluate(facts: &HostFacts) -> Vec<HostCheck> {
    let mut checks = Vec::new();

    let denied = facts.connections_denied.effective() == Some(1);
    checks.push(check(
        REMOTE_DESKTOP,
        "Remote Desktop connections",
        if denied {
            CheckLevel::Problem
        } else {
            CheckLevel::Ok
        },
        if denied {
            format!(
                "Remote Desktop connections are turned off, so instances cannot open sessions.{}",
                policy_note(
                    &facts.connections_denied,
                    "Connections > Allow users to connect remotely by using Remote Desktop Services"
                )
            )
        } else {
            "Allowed.".into()
        },
        !facts.connections_denied.by_policy(),
    ));

    checks.push(check(
        SERVICE,
        "Remote Desktop Services",
        if facts.service_running {
            CheckLevel::Ok
        } else {
            CheckLevel::Problem
        },
        if facts.service_running {
            "Running.".into()
        } else if !facts.service_installed {
            "The Remote Desktop Services service (TermService) is not installed: something \
             removed it. Repair Windows to bring it back (see Troubleshooting in the README)."
                .into()
        } else {
            "The Remote Desktop Services service (TermService) is not running.".into()
        },
        facts.service_installed,
    ));

    let legacy = facts.security_layer.effective() == Some(0);
    checks.push(check(
        SECURITY_LAYER,
        "Security layer",
        if legacy { CheckLevel::Problem } else { CheckLevel::Ok },
        if legacy {
            format!(
                "Remote Desktop only offers the legacy RDP Security Layer (RC4, no server identity). \
                 NIM needs TLS.{}",
                policy_note(
                    &facts.security_layer,
                    "Security > Require use of specific security layer for remote (RDP) connections"
                )
            )
        } else {
            "TLS available.".into()
        },
        !facts.security_layer.by_policy(),
    ));

    let nla_off = matches!(facts.nla.effective(), Some(value) if value != 1);
    checks.push(check(
        NLA,
        "Network Level Authentication",
        if nla_off {
            CheckLevel::Advice
        } else {
            CheckLevel::Ok
        },
        if nla_off {
            format!(
                "Not required. NIM signs in with NLA either way, but requiring it stops anyone \
                 reaching the Windows sign-in screen without valid credentials.{}",
                policy_note(
                    &facts.nla,
                    "Security > Require user authentication for remote connections by using Network Level Authentication"
                )
            )
        } else {
            "Required.".into()
        },
        !facts.nla.by_policy(),
    ));

    let prompts = facts.prompt_for_password.effective() == Some(1);
    checks.push(check(
        PASSWORD_PROMPT,
        "Sign-in prompt",
        if prompts {
            CheckLevel::Problem
        } else {
            CheckLevel::Ok
        },
        if prompts {
            format!(
                "Remote Desktop always asks for the password at the Windows sign-in screen, so \
                 instances cannot sign in by themselves.{}",
                policy_note(
                    &facts.prompt_for_password,
                    "Security > Always prompt for password upon connection"
                )
            )
        } else {
            "Instances sign in with their stored credentials.".into()
        },
        !facts.prompt_for_password.by_policy(),
    ));

    let limits: Vec<String> = [
        ("idle sessions", facts.idle_limit),
        ("disconnected sessions", facts.disconnected_limit),
        ("all sessions", facts.connection_limit),
    ]
    .iter()
    .filter_map(|(what, ms)| {
        ms.filter(|&ms| ms > 0)
            .map(|ms| format!("{what} after {} min", ms / 60_000))
    })
    .collect();
    checks.push(check(
        TIME_LIMITS,
        "Session time limits",
        if limits.is_empty() {
            CheckLevel::Ok
        } else {
            CheckLevel::Advice
        },
        if limits.is_empty() {
            "None.".into()
        } else {
            format!(
                "Group Policy ends {}. Instances can be disconnected or signed out by these. \
                 Change them in {POLICY_PATH} > Session Time Limits.",
                limits.join(", ")
            )
        },
        false,
    ));

    checks.push(single_session(facts));
    checks.push(connection_limit(facts));
    checks.push(remote_logon(facts));
    checks.push(listener(facts));
    checks.push(service_files(facts));
    checks.push(concurrent_sessions(facts));
    checks.push(session_graphics(facts));

    checks
}

/// Sessions' programs (Roblox) render on the graphics card instead of
/// Windows' software renderer, with the WDDM display driver on.
fn session_graphics(facts: &HostFacts) -> HostCheck {
    let title = "Graphics in sessions";
    if facts.gpus.is_empty() {
        return check(
            GPU_SESSIONS,
            title,
            CheckLevel::Advice,
            "NIM found no graphics card (DXGI lists only Windows' software renderer), so \
             programs in sessions (Roblox) render on the CPU."
                .into(),
            false,
        );
    }
    let names = facts.gpus.join(", ");
    let old_display = facts.wddm_driver == Some(0) || facts.disable_wddm_driver.is_some();
    match facts.gpu_rendering {
        Some(0) => check(
            GPU_SESSIONS,
            title,
            CheckLevel::Advice,
            format!(
                "GPU rendering in sessions is off (bEnumerateHWBeforeSW = 0), so programs in \
                 sessions (Roblox) render on Windows' software renderer instead of {names}. \
                 Turn it on in Settings > Session quality."
            ),
            false,
        ),
        Some(1) if old_display => check(
            GPU_SESSIONS,
            title,
            CheckLevel::Problem,
            format!(
                "Sessions are set to use the old XDDM display driver (fEnableWddmDriver = 0 or \
                 DisableWddmDriver), so they cannot render on {names}. The service corrects this \
                 when it applies GPU rendering in sessions (Settings > Session quality)."
            ),
            false,
        ),
        Some(1) => check(
            GPU_SESSIONS,
            title,
            CheckLevel::Ok,
            format!("Sessions render on {names}."),
            false,
        ),
        _ if old_display => check(
            GPU_SESSIONS,
            title,
            CheckLevel::Advice,
            format!(
                "GPU rendering in sessions is left to Windows (bEnumerateHWBeforeSW is not set) \
                 and the old XDDM display driver is forced (fEnableWddmDriver = 0 or \
                 DisableWddmDriver); sessions may not render on {names}. Turn GPU rendering on \
                 in Settings > Session quality."
            ),
            false,
        ),
        _ => check(
            GPU_SESSIONS,
            title,
            CheckLevel::Ok,
            format!(
                "Sessions use the graphics card Windows chooses (bEnumerateHWBeforeSW is not \
                 set, so they are not spread over several cards). This PC has {names}."
            ),
            false,
        ),
    }
}

/// Whether this PC can host several Remote Desktop sessions at once: native on
/// Windows Server, and on client editions (Home included) through NIM's
/// TermWrap patch.
fn concurrent_sessions(facts: &HostFacts) -> HostCheck {
    let patch = &facts.rdp_patch;
    if patch.ours && patch.files_ok && patch.loaded {
        return check(
            CONCURRENT_SESSIONS,
            "Several Remote Desktop sessions at once",
            CheckLevel::Ok,
            "TermWrap is active: this PC accepts several Remote Desktop sessions at once.".into(),
            false,
        );
    }
    // A client edition whose patch is not active is a problem to repair, unless the
    // person turned it off or it does not work here; a Server edition hosts several sessions on
    // its own whatever the patch shows.
    let last = patch
        .last
        .as_ref()
        .filter(|a| !a.ok)
        .map(|a| {
            format!(
                " Last try: {}.",
                a.detail.clone().unwrap_or_else(|| a.action.clone())
            )
        })
        .unwrap_or_default();
    let (level, detail, fixable) = if !patch.needs_patch {
        (
            CheckLevel::Ok,
            "This edition hosts several Remote Desktop sessions on its own; NIM's Remote \
             Desktop patch (TermWrap) keeps client editions able to as well."
                .to_string(),
            false,
        )
    } else if patch.off {
        (
            CheckLevel::Advice,
            "NIM's Remote Desktop patch (TermWrap) is turned off, so instances cannot run. \
             Turn it on in This PC > Checks."
                .to_string(),
            false,
        )
    } else if let Some(dll) = &patch.wrapper {
        // Not by itself: sessions may be open through it.
        (
            CheckLevel::Problem,
            format!("{}{last}", wrapper_warning(dll)),
            false,
        )
    } else if patch.given_up {
        (
            CheckLevel::Problem,
            format!(
                "NIM's Remote Desktop patch (TermWrap) failed {PATCH_TRIES} times in a row, so \
                 NIM stopped trying and instances cannot run. It tries again after an update \
                 of NIM or Windows, or with Repair now.{last}"
            ),
            false,
        )
    } else if patch.ours {
        (
            CheckLevel::Problem,
            format!(
                "NIM's Remote Desktop patch (TermWrap) is not active (its files are missing or the service has not loaded it). The service \
                 repairs it automatically.{last}"
            ),
            true,
        )
    } else {
        let loads = patch
            .service_dll
            .as_deref()
            .map_or_else(|| "a DLL NIM cannot read".to_string(), |dll| dll.to_owned());
        (
            CheckLevel::Problem,
            format!(
                "NIM's Remote Desktop patch (TermWrap) is not installed \
                 (Remote Desktop Services loads {loads}). NIM installs it when its service \
                 starts, or with Repair now.{last}"
            ),
            true,
        )
    };
    check(
        CONCURRENT_SESSIONS,
        "Several Remote Desktop sessions at once",
        level,
        detail,
        fixable,
    )
}

/// Whether an account may have several sessions is the person's choice, so the
/// service never changes it. Several sessions per account is reported as a
/// warning (`Advice`), not as fine: a reconnection may then open a new session,
/// and every new session closes Roblox on the whole PC.
fn single_session(facts: &HostFacts) -> HostCheck {
    let several = facts.single_session.effective() == Some(0);
    check(
        SINGLE_SESSION,
        "One session per account",
        if several {
            CheckLevel::Advice
        } else {
            CheckLevel::Ok
        },
        if several {
            format!(
                "Accounts may have several sessions at once. Windows may then open a new session \
                 for an instance's account when it reconnects, instead of going back to its own, \
                 and every new session closes Roblox in every session on this PC. NIM leaves \
                 this setting to you.{}",
                if facts.single_session.by_policy() {
                    policy_note(
                        &facts.single_session,
                        "Connections > Restrict Remote Desktop Services users to a single Remote Desktop Services session",
                    )
                } else {
                    " To change it, set fSingleSessionPerUser to 1 under \
                     HKLM\\SYSTEM\\CurrentControlSet\\Control\\Terminal Server."
                        .to_owned()
                }
            )
        } else {
            "Each instance reconnects to its own session.".into()
        },
        false,
    )
}

fn connection_limit(facts: &HostFacts) -> HostCheck {
    // 0 is read as "no limit": Windows' own defaults are 0xFFFFFFFF or absent.
    let limit = facts.max_connections.effective().filter(|&n| n > 0);
    let short = limit.is_some_and(|n| (n as usize) < facts.instances);
    check(
        CONNECTION_LIMIT,
        "Connection limit",
        if short {
            CheckLevel::Problem
        } else {
            CheckLevel::Ok
        },
        match limit {
            Some(n) if short => format!(
                "Remote Desktop accepts at most {n} connections at once, fewer than the {} \
                 instances, so some cannot start.{}",
                facts.instances,
                if facts.max_connections.by_policy() {
                    format!(
                        " It is set by Group Policy, so change it in {POLICY_PATH} > Connections > Limit number of connections."
                    )
                } else {
                    " It is the listener's MaxInstanceCount value.".into()
                }
            ),
            Some(n) if n < 999_999 => format!("Up to {n} connections."),
            _ => "No limit.".into(),
        },
        false,
    )
}

fn remote_logon(facts: &HostFacts) -> HostCheck {
    let Some(denied) = &facts.remote_logon_denied else {
        return check(
            REMOTE_LOGON,
            "Remote Desktop sign-in right",
            CheckLevel::Ok,
            "Could not be read.".into(),
            false,
        );
    };
    let blocking: Vec<&str> = denied
        .iter()
        .filter(|a| {
            INSTANCE_GROUPS.contains(&a.sid.as_str())
                || a.name
                    .rsplit('\\')
                    .next()
                    .is_some_and(|n| crate::instance::strip_account_prefix(n).is_some())
        })
        .map(|a| a.name.as_str())
        .collect();
    check(
        REMOTE_LOGON,
        "Remote Desktop sign-in right",
        if blocking.is_empty() {
            CheckLevel::Ok
        } else {
            CheckLevel::Problem
        },
        if blocking.is_empty() {
            "Instance accounts may sign in through Remote Desktop.".into()
        } else {
            format!(
                "\"Deny log on through Remote Desktop Services\" includes {}, so instances cannot \
                 sign in. Remove it in {RIGHTS_PATH} (or in the Group Policy that sets it).",
                blocking.join(", ")
            )
        },
        false,
    )
}

fn listener(facts: &HostFacts) -> HostCheck {
    let port = facts.port;
    let (level, detail) = match (&facts.listeners, facts.service_process) {
        _ if !facts.service_running => (
            CheckLevel::Ok,
            "Checked once Remote Desktop Services runs.".to_string(),
        ),
        (None, _) => (CheckLevel::Ok, "Could not be read.".to_string()),
        (Some(pids), _) if pids.is_empty() => (
            CheckLevel::Problem,
            format!(
                "Remote Desktop Services runs, but nothing listens on port {port}, so instances \
                 cannot connect. Restart Remote Desktop Services or the PC; if that does not help, \
                 repair Windows (see Troubleshooting in the README)."
            ),
        ),
        (Some(pids), Some(service)) if !pids.contains(&service) => (
            CheckLevel::Problem,
            format!(
                "Port {port} is taken by another program (process {}), not Remote Desktop \
                 Services. Close it, or move Remote Desktop to another port.",
                pids.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        _ => (CheckLevel::Ok, format!("Listening on port {port}.")),
    };
    check(LISTENER, "Remote Desktop listener", level, detail, false)
}

fn same_path(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn service_files(facts: &HostFacts) -> HostCheck {
    let version = facts
        .service_dll_version
        .as_deref()
        .map(|v| format!(", version {v}"))
        .unwrap_or_default();
    let (level, detail) = match (&facts.service_dll, &facts.windows_service_dll) {
        (Some(dll), Some(own)) if same_path(dll, own) => (
            CheckLevel::Ok,
            format!("Windows' own termsrv.dll{version}."),
        ),
        (Some(_), _) if facts.rdp_patch.ours => (
            CheckLevel::Ok,
            format!("NIM's TermWrap, the Remote Desktop patch{version}."),
        ),
        (Some(_), _) => (
            CheckLevel::Advice,
            "Remote Desktop Services loads a DLL that NIM does not own or manage. Dismiss \
             this after turning on NIM's Remote Desktop patch (This PC > Checks) or \
             removing the other wrapper."
                .into(),
        ),
        (None, _) => (CheckLevel::Ok, "Could not be read.".into()),
    };
    check(
        SERVICE_FILES,
        "Remote Desktop service files",
        level,
        detail,
        false,
    )
}

/// A short pointer for connection errors caused by host configuration.
pub fn hint(error: &str) -> Option<&'static str> {
    if error.contains("Standard RDP Security") {
        Some(
            "Remote Desktop uses the legacy security layer. The service switches it to TLS when it starts and every 10 minutes; see Host setup and service.log.",
        )
    } else if error.contains("cannot reach Remote Desktop") {
        Some("Remote Desktop is not accepting connections. See Host setup.")
    } else if error.contains("not authorized for remote login")
        || error.contains("1327")
        || error.contains("LOGON_NOT_GRANTED")
    {
        Some(
            "Windows refused the instance's account Remote Desktop sign-in. See Host setup: Remote Desktop sign-in right.",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> HostFacts {
        HostFacts {
            connections_denied: Setting {
                local: Some(0),
                policy: None,
            },
            security_layer: Setting {
                local: Some(2),
                policy: None,
            },
            nla: Setting {
                local: Some(1),
                policy: None,
            },
            service_running: true,
            service_installed: true,
            port: 3389,
            service_process: Some(1200),
            listeners: Some(vec![1200]),
            rdp_patch: RdpPatchInfo {
                ours: true,
                files_ok: true,
                loaded: true,
                needs_patch: true,
                version: "v0.7".into(),
                ..RdpPatchInfo::default()
            },
            gpus: vec!["NVIDIA GeForce RTX 4060".into()],
            gpu_rendering: Some(1),
            ..HostFacts::default()
        }
    }

    fn find<'a>(checks: &'a [HostCheck], id: &str) -> &'a HostCheck {
        checks.iter().find(|c| c.id == id).unwrap()
    }

    #[test]
    fn healthy_host_is_all_ok() {
        let checks = evaluate(&healthy());
        assert!(
            checks
                .iter()
                .all(|c| c.level == CheckLevel::Ok && !c.fixable)
        );
    }

    #[test]
    fn legacy_security_layer_is_a_fixable_problem() {
        let mut facts = healthy();
        facts.security_layer.local = Some(0);
        let check = find(&evaluate(&facts), SECURITY_LAYER).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.fixable);
    }

    #[test]
    fn policy_settings_are_reported_not_fixed() {
        let mut facts = healthy();
        facts.security_layer = Setting {
            local: Some(2),
            policy: Some(0),
        };
        let check = find(&evaluate(&facts), SECURITY_LAYER).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(!check.fixable);
        assert!(check.detail.contains("Group Policy"));
    }

    #[test]
    fn disabled_connections_and_stopped_service_are_problems() {
        let mut facts = healthy();
        facts.connections_denied.local = Some(1);
        facts.service_running = false;
        let checks = evaluate(&facts);
        assert_eq!(find(&checks, REMOTE_DESKTOP).level, CheckLevel::Problem);
        assert!(find(&checks, REMOTE_DESKTOP).fixable);
        assert_eq!(find(&checks, SERVICE).level, CheckLevel::Problem);
        assert!(find(&checks, SERVICE).fixable);
    }

    #[test]
    fn missing_values_count_as_windows_defaults() {
        let facts = HostFacts {
            service_running: true,
            service_installed: true,
            gpus: vec!["Graphics card".into()],
            ..HostFacts::default()
        };
        assert!(evaluate(&facts).iter().all(|c| c.level == CheckLevel::Ok));
    }

    #[test]
    fn password_prompt_blocks_sign_in() {
        let mut facts = healthy();
        facts.prompt_for_password.local = Some(1);
        let check = find(&evaluate(&facts), PASSWORD_PROMPT).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.fixable);
        facts.prompt_for_password.policy = Some(1);
        assert!(!find(&evaluate(&facts), PASSWORD_PROMPT).fixable);
    }

    #[test]
    fn time_limits_are_advice_only() {
        let mut facts = healthy();
        facts.idle_limit = Some(10_800_000);
        let check = find(&evaluate(&facts), TIME_LIMITS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.fixable);
        assert!(check.detail.contains("idle sessions after 180 min"));
    }

    #[test]
    fn several_sessions_per_account_is_a_warning_never_fixed() {
        let mut facts = healthy();
        facts.single_session.local = Some(0);
        let check = find(&evaluate(&facts), SINGLE_SESSION).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.fixable);
        assert!(check.detail.contains("several sessions"));
        assert!(check.detail.contains("closes Roblox"));
        assert!(check.detail.contains("fSingleSessionPerUser"));
        facts.single_session.policy = Some(0);
        let check = find(&evaluate(&facts), SINGLE_SESSION).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.fixable);
        assert!(check.detail.contains("Group Policy"));
        facts.single_session = Setting::default();
        let check = find(&evaluate(&facts), SINGLE_SESSION).clone();
        assert_eq!(check.level, CheckLevel::Ok);
        assert!(check.detail.contains("its own session"));
    }

    #[test]
    fn connection_limit_below_instances_is_reported_not_fixed() {
        let mut facts = healthy();
        facts.instances = 4;
        facts.max_connections.policy = Some(2);
        let check = find(&evaluate(&facts), CONNECTION_LIMIT).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(!check.fixable);
        assert!(check.detail.contains("at most 2"));
        facts.max_connections.policy = Some(4);
        assert_eq!(
            find(&evaluate(&facts), CONNECTION_LIMIT).level,
            CheckLevel::Ok
        );
        facts.max_connections = Setting {
            local: Some(u32::MAX),
            policy: None,
        };
        assert_eq!(
            find(&evaluate(&facts), CONNECTION_LIMIT).detail,
            "No limit."
        );
    }

    #[test]
    fn denied_sign_in_only_matters_for_instance_accounts() {
        let mut facts = healthy();
        facts.remote_logon_denied = Some(vec![Account {
            sid: "S-1-5-32-546".into(),
            name: "BUILTIN\\Guests".into(),
        }]);
        assert_eq!(find(&evaluate(&facts), REMOTE_LOGON).level, CheckLevel::Ok);
        facts.remote_logon_denied = Some(vec![Account {
            sid: "S-1-5-113".into(),
            name: "NT AUTHORITY\\Local account".into(),
        }]);
        let check = find(&evaluate(&facts), REMOTE_LOGON).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.detail.contains("Local account"));
        facts.remote_logon_denied = Some(vec![Account {
            sid: "S-1-5-21-1-2-3-1010".into(),
            name: "PC\\nim-roblox-1".into(),
        }]);
        assert_eq!(
            find(&evaluate(&facts), REMOTE_LOGON).level,
            CheckLevel::Problem
        );
    }

    #[test]
    fn listener_problems() {
        let mut facts = healthy();
        facts.listeners = Some(Vec::new());
        assert_eq!(find(&evaluate(&facts), LISTENER).level, CheckLevel::Problem);
        facts.listeners = Some(vec![4242]);
        let check = find(&evaluate(&facts), LISTENER).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.detail.contains("4242"));
        assert!(!check.fixable);
        facts.service_running = false;
        facts.listeners = Some(Vec::new());
        assert_eq!(find(&evaluate(&facts), LISTENER).level, CheckLevel::Ok);
    }

    #[test]
    fn missing_service_is_not_fixable() {
        let mut facts = healthy();
        facts.service_running = false;
        facts.service_installed = false;
        let check = find(&evaluate(&facts), SERVICE).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(!check.fixable);
        assert!(check.detail.contains("not installed"));
    }

    #[test]
    fn service_files_are_reported_only() {
        let mut facts = healthy();
        facts.windows_service_dll = Some(r"C:\Windows\System32\termsrv.dll".into());
        facts.service_dll = Some(r"c:\windows\system32\TERMSRV.dll".into());
        facts.service_dll_version = Some("10.0.26100.1".into());
        let check = find(&evaluate(&facts), SERVICE_FILES).clone();
        assert_eq!(check.level, CheckLevel::Ok);
        assert!(check.detail.contains("10.0.26100.1"));
        facts.service_dll = Some(r"C:\Other\service.dll".into());
        facts.rdp_patch.ours = false;
        let check = find(&evaluate(&facts), SERVICE_FILES).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.fixable);
        assert!(!check.detail.contains("service.dll"));
    }

    #[test]
    fn session_graphics_reports_what_sessions_render_on() {
        let facts = healthy();
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Ok);
        assert!(check.detail.contains("NVIDIA GeForce RTX 4060"));

        // No graphics card: sessions fall back to the software renderer.
        let mut facts = healthy();
        facts.gpus.clear();
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(check.detail.contains("software renderer"));

        // Rendering left off: advice, naming the card it does not use.
        let mut facts = healthy();
        facts.gpu_rendering = Some(0);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(check.detail.contains("software renderer"));

        // The old XDDM display driver with GPU rendering on: a problem, since
        // the service corrects it; either value of the override counts.
        let mut facts = healthy();
        facts.wddm_driver = Some(0);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.detail.contains("XDDM"));
        let mut facts = healthy();
        facts.disable_wddm_driver = Some(1);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        let mut facts = healthy();
        facts.disable_wddm_driver = Some(0);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);

        // With GPU rendering off, XDDM is beside the point: still advice.
        let mut facts = healthy();
        facts.gpu_rendering = Some(0);
        facts.wddm_driver = Some(0);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(check.detail.contains("software renderer"));

        // Left to Windows (unset) with XDDM forced: advice, nothing the
        // service corrects on its own.
        let mut facts = healthy();
        facts.gpu_rendering = None;
        facts.wddm_driver = Some(0);
        let check = find(&evaluate(&facts), GPU_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.detail.contains("service corrects"));
    }

    #[test]
    fn nim_termwrap_is_ok_and_names_itself() {
        let mut facts = healthy();
        facts.service_dll = Some(r"C:\Program Files\nexus-instance-manager\TermWrap.dll".into());
        facts.service_dll_version = Some("v0.7".into());
        let checks = evaluate(&facts);
        let files = find(&checks, SERVICE_FILES);
        assert_eq!(files.level, CheckLevel::Ok);
        assert!(files.detail.contains("TermWrap"));
        let concurrent = find(&checks, CONCURRENT_SESSIONS);
        assert_eq!(concurrent.level, CheckLevel::Ok);
        assert!(concurrent.detail.contains("several"));
    }

    #[test]
    fn concurrent_sessions_report_what_is_missing() {
        let mut facts = healthy();
        // A client edition whose patch is not
        // installed yet is a fixable problem, and says so.
        facts.rdp_patch.ours = false;
        facts.rdp_patch.loaded = false;
        facts.service_dll = Some(r"C:\Windows\System32\termsrv.dll".into());
        facts.rdp_patch.service_dll = facts.service_dll.clone();
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.fixable);
        assert!(check.detail.contains("termsrv.dll"));
        assert!(check.detail.contains("not installed"));

        facts.rdp_patch.ours = true;
        facts.rdp_patch.loaded = false;
        facts.rdp_patch.last = Some(PatchAttempt {
            at_ms: 1,
            action: "failed".into(),
            ok: false,
            restore_point: None,
            loaded: Some(false),
            detail: Some("TermWrap configured but not loaded".into()),
            failures: 1,
            versions: "a".into(),
        });
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(check.fixable);
        assert!(check.detail.contains("not active"));
        assert!(
            check
                .detail
                .contains("Last try: TermWrap configured but not loaded.")
        );

        // Given up, or turned off: nothing the service fixes by itself.
        facts.rdp_patch.ours = false;
        facts.rdp_patch.given_up = true;
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Problem);
        assert!(!check.fixable && check.detail.contains("stopped trying"));
        facts.rdp_patch.off = true;
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
        assert!(!check.fixable && check.detail.contains("turned off"));

        // A Server edition hosts several sessions on its own, so the check is
        // fine whatever the patch shows.
        facts.rdp_patch.needs_patch = false;
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Ok);
    }

    #[test]
    fn another_wrapper_is_left_for_the_person_to_replace() {
        let mut facts = healthy();
        facts.rdp_patch.ours = false;
        facts.rdp_patch.loaded = false;
        for (dll, name) in [
            (r"C:\Program Files\RDPWrapKit\TermWrap.dll", "RDPWrapKit"),
            (r"C:\Program Files\RDP Wrapper\rdpwrap.dll", "RDP Wrapper"),
            (r"D:\other\TermWrap.dll", "Another Remote Desktop wrapper"),
        ] {
            facts.service_dll = Some(dll.into());
            facts.rdp_patch.service_dll = facts.service_dll.clone();
            facts.rdp_patch.wrapper = facts.service_dll.clone();
            let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
            assert_eq!(check.level, CheckLevel::Problem);
            assert!(!check.fixable, "the service must not replace it by itself");
            assert!(check.detail.starts_with(name), "{}", check.detail);
            assert!(check.detail.contains(dll));
            assert!(check.detail.contains("Close all Remote Desktop sessions"));
        }
        // Turned off, there is nothing to replace it with.
        facts.rdp_patch.off = true;
        let check = find(&evaluate(&facts), CONCURRENT_SESSIONS).clone();
        assert_eq!(check.level, CheckLevel::Advice);
    }

    #[test]
    fn failures_in_a_row_give_up_until_a_version_changes() {
        let attempt = |ok, failures, versions: &str| PatchAttempt {
            at_ms: 1,
            action: "failed".into(),
            ok,
            restore_point: None,
            loaded: None,
            detail: None,
            failures,
            versions: versions.into(),
        };
        assert_eq!(PatchAttempt::failures_after(None, "a"), 1);
        assert_eq!(
            PatchAttempt::failures_after(Some(&attempt(true, 0, "a")), "a"),
            1
        );
        assert_eq!(
            PatchAttempt::failures_after(Some(&attempt(false, 2, "a")), "a"),
            3
        );
        assert_eq!(
            PatchAttempt::failures_after(Some(&attempt(false, 2, "a")), "b"),
            1
        );
        assert!(!attempt(false, PATCH_TRIES - 1, "a").given_up("a"));
        assert!(attempt(false, PATCH_TRIES, "a").given_up("a"));
        assert!(!attempt(false, PATCH_TRIES, "a").given_up("b"));
        // As earlier versions saved it.
        let old: PatchAttempt =
            serde_json::from_str(r#"{"at_ms": 1, "action": "failed", "ok": false}"#).unwrap();
        assert!(!old.given_up("a"));
    }

    #[test]
    fn hints_point_to_host_setup() {
        assert!(hint("negotiation failure: server only supports Standard RDP Security").is_some());
        assert!(hint("cannot reach Remote Desktop at 127.0.0.2:3389: refused").is_some());
        assert!(hint("the user account is not authorized for remote login").is_some());
        assert!(hint("sign-in failed").is_none());
    }
}
