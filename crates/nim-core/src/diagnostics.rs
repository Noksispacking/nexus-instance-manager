//! One report of everything NIM can read about the PC's Remote Desktop host: the
//! Windows build, the Remote Desktop service's files and their signatures, the
//! services involved, the sessions, the host checks, and findings drawn from them.
//!
//! Reading is behind [`DiagnosticSource`], so [`collect`] and [`evaluate`] are plain
//! logic, tested on any platform with a fake source. Every probe that can fail is a
//! [`Probe`]: a failed or refused read is part of the report and never stops the
//! rest.
//!
//! The report only describes. It does not change the PC, and it finds sessions
//! without creating or enabling any.

use serde::{Deserialize, Serialize};

use crate::host::{CheckLevel, GPU_SESSIONS, HostCheck, RdpPatchInfo};

/// Bumped when a field changes meaning or goes away; added fields keep it.
pub const REPORT_SCHEMA: u32 = 1;
/// Sessions listed, at most; more are counted in `sessions_total`.
pub const MAX_SESSIONS: usize = 64;
/// The Remote Desktop service.
pub const TERM_SERVICE: &str = "TermService";
/// The Remote Desktop Services UserMode Port Redirector (clipboard and devices).
pub const REDIRECTOR_SERVICE: &str = "UmRdpService";
/// Remote Desktop Configuration.
pub const CONFIGURATION_SERVICE: &str = "SessionEnv";
/// The services the report inspects, with NIM's own last.
pub const SERVICES: [&str; 4] = [
    TERM_SERVICE,
    REDIRECTOR_SERVICE,
    CONFIGURATION_SERVICE,
    crate::SERVICE_NAME,
];

/// The outcome of one read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum Probe<T> {
    Ok(T),
    /// The thing read does not exist (a file, a service).
    Missing,
    /// Windows refused this process; the NIM service, which runs as LocalSystem,
    /// may read it.
    AccessDenied(String),
    Failed(String),
    /// It does not apply here, and why.
    NotApplicable(String),
}

impl<T> Probe<T> {
    pub fn ok(&self) -> Option<&T> {
        match self {
            Self::Ok(value) => Some(value),
            _ => None,
        }
    }

    /// Why the read did not give a value, for a finding; `None` for `Ok`,
    /// `Missing` and `NotApplicable`, which are answers, not failures.
    pub fn failure(&self) -> Option<&str> {
        match self {
            Self::AccessDenied(why) | Self::Failed(why) => Some(why),
            _ => None,
        }
    }
}

/// `IMAGE_FILE_MACHINE` values by name: `x64`, `arm64`, ...
pub fn machine_name(machine: u16) -> String {
    match machine {
        0x014c => "x86".into(),
        0x8664 => "x64".into(),
        0xaa64 => "arm64".into(),
        0x01c4 => "arm".into(),
        other => format!("{other:#06x}"),
    }
}

/// Whether a Windows edition (`EditionID`) has a Remote Desktop host: Home
/// editions (`Core...`) do not.
pub fn edition_has_remote_desktop_host(edition: &str) -> bool {
    !edition.to_ascii_lowercase().starts_with("core")
}

/// Which Windows this is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsInfo {
    pub product: String,
    pub edition: String,
    pub display_version: String,
    pub build: Option<u32>,
    /// The update revision: the `1882` of `26100.1882`.
    pub ubr: Option<u32>,
    pub installation_type: Option<String>,
    /// `workstation`, `server`, `domain_controller`, or the value as read.
    pub product_type: String,
    /// `IMAGE_FILE_MACHINE` of the processor and of the reading process.
    pub native_machine: Option<u16>,
    pub process_machine: Option<u16>,
}

/// Which Remote Desktop service file a [`BinarySummary`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryRole {
    /// `%SystemRoot%\System32\termsrv.dll`.
    WindowsServiceDll,
    /// The DLL `TermService` is configured to load, when it is another file.
    ConfiguredServiceDll,
}

/// A PE image's structure, in brief.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeSummary {
    /// `pe32` or `pe32_plus`.
    pub format: String,
    /// `IMAGE_FILE_MACHINE`.
    pub machine: u16,
    pub is_dll: bool,
    pub aslr: bool,
    pub high_entropy_va: bool,
    pub nx: bool,
    pub control_flow_guard: bool,
    pub sections: usize,
    /// Imported functions and exports; `None` when the table could not be read.
    pub imported_functions: Option<usize>,
    pub exports: Option<usize>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureKind {
    Embedded,
    Catalog,
}

/// A valid, trusted Authenticode signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureSummary {
    pub kind: SignatureKind,
    pub signer: String,
    /// The catalog file, for a catalog signature.
    pub catalog: Option<String>,
}

/// One file, as read from disk. Nothing is loaded or run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinarySummary {
    pub role: BinaryRole,
    pub path: String,
    pub size: Option<u64>,
    /// Lowercase hex.
    pub sha256: Option<String>,
    pub pe: Probe<PeSummary>,
    pub file_version: Option<String>,
    pub product_version: Option<String>,
    pub company: Option<String>,
    pub signature: Probe<SignatureSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartMode {
    Boot,
    System,
    Automatic,
    AutomaticDelayed,
    Manual,
    Disabled,
    Other(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Stopped,
    Starting,
    Running,
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatusInfo {
    pub state: ServiceState,
    pub process_id: Option<u32>,
    pub win32_exit_code: u32,
    pub service_exit_code: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfigInfo {
    pub display_name: Option<String>,
    pub start: StartMode,
    pub binary_path: Option<String>,
    pub account: Option<String>,
    /// For services in `svchost.exe`: the DLL from their `Parameters` key.
    pub service_dll: Option<String>,
    /// Services, and load-order groups prefixed `+`, it needs.
    pub dependencies: Vec<String>,
}

/// One service. When it is not installed, all three parts are `Missing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSummary {
    pub name: String,
    pub status: Probe<ServiceStatusInfo>,
    pub config: Probe<ServiceConfigInfo>,
    pub dependents: Probe<Vec<String>>,
}

impl ServiceSummary {
    /// A service the service control manager does not know.
    pub fn missing(name: &str) -> Self {
        Self {
            name: name.to_string(),
            status: Probe::Missing,
            config: Probe::Missing,
            dependents: Probe::Missing,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: u32,
    pub state: String,
    pub station: String,
    /// Empty when nobody is signed in.
    pub user: String,
    pub domain: String,
    /// `console`, `rdp`, or the number Windows gave.
    pub protocol: Option<String>,
    pub logon_ms: Option<i64>,
}

/// What the sessions and edition show about sessions on this PC. Facts only: NIM
/// finds sessions and never enables more.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapability {
    pub product_type: Option<String>,
    pub edition: Option<String>,
    /// From the edition; `None` when the edition could not be read.
    pub has_remote_desktop_host: Option<bool>,
    pub active: usize,
    pub disconnected: usize,
    pub signed_in: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
    /// A configuration NIM cannot run on.
    Unsupported,
}

/// Something worth knowing, drawn from the facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable, such as `arch-mismatch`.
    pub id: String,
    pub severity: Severity,
    pub title: String,
    pub detail: String,
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub schema: u32,
    pub generated_ms: i64,
    pub nim_version: String,
    pub os: Probe<OsInfo>,
    pub binaries: Vec<BinarySummary>,
    pub services: Vec<ServiceSummary>,
    pub sessions: Probe<Vec<SessionInfo>>,
    /// Sessions there were, including any beyond [`MAX_SESSIONS`].
    pub sessions_total: usize,
    pub session_capability: SessionCapability,
    pub host_checks: Vec<HostCheck>,
    /// NIM's Remote Desktop patch (TermWrap) as the host shows it: the
    /// configured `ServiceDll`, whether TermWrap is loaded, and
    /// the last attempt with its System Restore point or failure.
    #[serde(default)]
    pub rdp_patch: Option<RdpPatchInfo>,
    pub findings: Vec<Finding>,
}

/// Where [`collect`] reads from: the real PC in the service, a fake in tests.
/// Every method answers; failures are [`Probe`] values, not panics.
pub trait DiagnosticSource {
    fn now_ms(&self) -> i64;
    fn os(&self) -> Probe<OsInfo>;
    /// `%SystemRoot%\System32\termsrv.dll`; `None` when `SystemRoot` is not set.
    fn windows_service_dll(&self) -> Option<String>;
    /// Reads, hashes, parses and checks the signature of the file at `path`.
    fn binary(&self, role: BinaryRole, path: &str) -> BinarySummary;
    fn service(&self, name: &str) -> ServiceSummary;
    /// Whether a service is installed, for dependencies the report does not
    /// inspect in full.
    fn service_installed(&self, name: &str) -> Probe<bool>;
    fn sessions(&self) -> Probe<Vec<SessionInfo>>;
    /// The host checks (`host::evaluate`), unchanged.
    fn host_checks(&self) -> Vec<HostCheck>;
    /// NIM's Remote Desktop patch state, when the source can read it.
    fn rdp_patch(&self) -> Option<RdpPatchInfo> {
        None
    }
}

/// Reads everything through `source` and evaluates it. Each read is independent.
pub fn collect(source: &impl DiagnosticSource) -> DiagnosticReport {
    let os = source.os();
    let services: Vec<ServiceSummary> = SERVICES.iter().map(|name| source.service(name)).collect();

    let mut binaries = Vec::new();
    let windows_dll = source.windows_service_dll();
    if let Some(path) = &windows_dll {
        binaries.push(source.binary(BinaryRole::WindowsServiceDll, path));
    }
    let configured = services
        .iter()
        .find(|s| s.name == TERM_SERVICE)
        .and_then(|s| s.config.ok())
        .and_then(|c| c.service_dll.clone());
    if let Some(path) = configured
        && windows_dll
            .as_deref()
            .is_none_or(|own| !own.eq_ignore_ascii_case(&path))
    {
        binaries.push(source.binary(BinaryRole::ConfiguredServiceDll, &path));
    }

    let mut sessions = source.sessions();
    let mut sessions_total = 0;
    let mut capability = SessionCapability::default();
    if let Probe::Ok(list) = &mut sessions {
        sessions_total = list.len();
        capability.active = list.iter().filter(|s| s.state == "Active").count();
        capability.disconnected = list.iter().filter(|s| s.state == "Disconnected").count();
        capability.signed_in = list.iter().filter(|s| !s.user.is_empty()).count();
        list.truncate(MAX_SESSIONS);
    }
    if let Probe::Ok(os) = &os {
        capability.product_type = Some(os.product_type.clone());
        if !os.edition.is_empty() {
            capability.edition = Some(os.edition.clone());
            capability.has_remote_desktop_host = Some(edition_has_remote_desktop_host(&os.edition));
        }
    }

    let mut report = DiagnosticReport {
        schema: REPORT_SCHEMA,
        generated_ms: source.now_ms(),
        nim_version: crate::VERSION.to_string(),
        os,
        binaries,
        services,
        sessions,
        sessions_total,
        session_capability: capability,
        host_checks: source.host_checks(),
        rdp_patch: source.rdp_patch(),
        findings: Vec::new(),
    };
    let missing_dependencies = missing_dependencies(&report.services, source);
    report.findings = evaluate(&report);
    report.findings.extend(missing_dependencies);
    report
        .findings
        .sort_by_key(|f| std::cmp::Reverse(f.severity));
    report
}

/// A finding for each dependency of an inspected service that is not installed.
fn missing_dependencies(
    services: &[ServiceSummary],
    source: &impl DiagnosticSource,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for service in services {
        let Some(config) = service.config.ok() else {
            continue;
        };
        for dependency in config.dependencies.iter().filter(|d| !d.starts_with('+')) {
            let known = services
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(dependency))
                .map(|s| Probe::Ok(s.status != Probe::Missing));
            if let Probe::Ok(false) = known.unwrap_or_else(|| source.service_installed(dependency))
            {
                findings.push(finding(
                    "service-dependency-missing",
                    Severity::Error,
                    format!("{} needs a service that is not installed", service.name),
                    format!(
                        "{} depends on {dependency}, which is not installed, so it cannot start.",
                        service.name
                    ),
                ));
            }
        }
    }
    findings
}

fn finding(id: &str, severity: Severity, title: String, detail: String) -> Finding {
    Finding {
        id: id.to_string(),
        severity,
        title,
        detail,
    }
}

/// The findings the report's facts support. Pure: the same report gives the same
/// findings. A ServiceDll other than Windows' own is already the `service-files`
/// host check, so it is not repeated here.
pub fn evaluate(report: &DiagnosticReport) -> Vec<Finding> {
    let mut findings = Vec::new();
    let os = report.os.ok();

    if report.session_capability.has_remote_desktop_host == Some(false) {
        findings.push(finding(
            "os-no-rdp-host",
            Severity::Info,
            "Windows Home: several sessions need NIM's Remote Desktop patch".into(),
            format!(
                "{} has no Remote Desktop host of its own. NIM's patch (TermWrap) \
                 lets it accept several Remote Desktop \
                 sessions at once.",
                os.map_or("This edition", |o| o.edition.as_str())
            ),
        ));
    }

    if let Some(check) = report.host_checks.iter().find(|c| c.id == GPU_SESSIONS)
        && check.level != CheckLevel::Ok
    {
        findings.push(finding(
            "session-graphics",
            if check.level == CheckLevel::Problem {
                Severity::Warning
            } else {
                Severity::Info
            },
            check.title.clone(),
            check.detail.clone(),
        ));
    }

    if let Some(patch) = &report.rdp_patch
        && !(patch.ours && patch.files_ok && patch.loaded)
    {
        let why = patch
            .last
            .as_ref()
            .and_then(|a| a.detail.clone())
            .unwrap_or_else(|| {
                format!(
                    "Remote Desktop Services loads {}.",
                    patch.service_dll.as_deref().unwrap_or("an unknown DLL")
                )
            });
        findings.push(finding(
            "rdp-patch-inactive",
            Severity::Warning,
            if patch.off {
                "NIM's Remote Desktop patch (TermWrap) is turned off".into()
            } else {
                "NIM's Remote Desktop patch (TermWrap) is not active".into()
            },
            format!("TermWrap {} is not running: {why}", patch.version),
        ));
    }

    for binary in &report.binaries {
        binary_findings(binary, os, &mut findings);
    }
    for service in &report.services {
        service_findings(service, &mut findings);
    }

    let mut unread = Vec::new();
    if let Some(why) = report.os.failure() {
        unread.push(format!("Windows version: {why}"));
    }
    if let Some(why) = report.sessions.failure() {
        unread.push(format!("sessions: {why}"));
    }
    for binary in &report.binaries {
        // A file that was read but is not a valid image (`binary-not-pe`) and an
        // untrusted signature (`termsrv-unsigned`) are answers; only a file that
        // could not be read at all is a failed read.
        if binary.size.is_none()
            && let Some(why) = binary.pe.failure()
        {
            unread.push(format!("{}: {why}", binary.path));
        }
    }
    for service in &report.services {
        for (part, probe) in [
            ("status", service.status.failure()),
            ("configuration", service.config.failure()),
            ("dependents", service.dependents.failure()),
        ] {
            if let Some(why) = probe {
                unread.push(format!("{} {part}: {why}", service.name));
            }
        }
    }
    if !unread.is_empty() {
        findings.push(finding(
            "probe-failed",
            Severity::Warning,
            format!("{} part(s) of this report could not be read", unread.len()),
            unread.join("\n"),
        ));
    }
    findings
}

fn binary_findings(binary: &BinarySummary, os: Option<&OsInfo>, findings: &mut Vec<Finding>) {
    let own = binary.role == BinaryRole::WindowsServiceDll;
    let name = &binary.path;
    match &binary.pe {
        Probe::Missing => findings.push(finding(
            "binary-missing",
            if own { Severity::Error } else { Severity::Warning },
            format!("{name} is missing"),
            if own {
                "Windows' own Remote Desktop service file is not there.".into()
            } else {
                "The Remote Desktop service is configured to load a file that is not there, so it cannot start.".into()
            },
        )),
        Probe::Failed(why) if binary.size.is_some() => findings.push(finding(
            "binary-not-pe",
            Severity::Error,
            format!("{name} is not a valid program file"),
            why.clone(),
        )),
        Probe::Ok(pe) => {
            if let Some(native) = os.and_then(|o| o.native_machine)
                && pe.machine != native
            {
                findings.push(finding(
                    "arch-mismatch",
                    Severity::Error,
                    format!("{name} is built for another processor"),
                    format!(
                        "It is {} code on a {} PC.",
                        machine_name(pe.machine),
                        machine_name(native)
                    ),
                ));
            }
        }
        _ => {}
    }
    if !own {
        return;
    }
    if !matches!(binary.signature, Probe::Ok(_)) && binary.size.is_some() {
        findings.push(finding(
            "termsrv-unsigned",
            Severity::Warning,
            format!("{name} has no trusted signature"),
            {
                let why = match &binary.signature {
                    Probe::Failed(why) | Probe::AccessDenied(why) => format!(" ({why})"),
                    _ => String::new(),
                };
                format!(
                    "Windows could not confirm that this is the file Windows installed{why}. \
                     Its version number alone does not show that."
                )
            },
        ));
    }
    let file_build = binary
        .file_version
        .as_deref()
        .and_then(|v| v.split('.').nth(2))
        .and_then(|b| b.parse::<u32>().ok());
    if let (Some(file_build), Some(os_build)) = (file_build, os.and_then(|o| o.build))
        && file_build != os_build
    {
        findings.push(finding(
            "termsrv-build-differs",
            Severity::Info,
            format!("{name} is from build {file_build}; Windows is build {os_build}"),
            "Servicing can leave a file at an older build; this alone is not a problem.".into(),
        ));
    }
}

fn service_findings(service: &ServiceSummary, findings: &mut Vec<Finding>) {
    let name = &service.name;
    // TermService's running state is the `remote-desktop-service` host check, and
    // NIM's own service may simply be stopped while this report is made from the
    // command line: neither gets a stopped finding.
    let essential = name == TERM_SERVICE;
    if service.status == Probe::Missing && service.config == Probe::Missing {
        if name != crate::SERVICE_NAME {
            findings.push(finding(
                "service-missing",
                if essential {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                format!("{name} is not installed"),
                "Remote Desktop depends on this Windows service.".into(),
            ));
        }
        return;
    }
    if let Probe::Ok(config) = &service.config
        && config.start == StartMode::Disabled
    {
        findings.push(finding(
            "service-disabled",
            if essential {
                Severity::Error
            } else {
                Severity::Warning
            },
            format!("{name} is disabled"),
            "Windows will not start it. Set its startup type in services.msc.".into(),
        ));
    }
    if let Probe::Ok(status) = &service.status
        && status.state == ServiceState::Stopped
        && !matches!(status.win32_exit_code, 0 | 1077)
    {
        let code = if status.win32_exit_code == 1066 {
            format!("service error {}", status.service_exit_code)
        } else {
            format!("Windows error {}", status.win32_exit_code)
        };
        findings.push(finding(
            "service-failed",
            Severity::Warning,
            format!("{name} last stopped with an error"),
            format!("It stopped with {code}."),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CheckLevel;

    struct Fake {
        os: Probe<OsInfo>,
        own_dll: Option<String>,
        termsrv: BinarySummary,
        services: Vec<ServiceSummary>,
        installed: Vec<&'static str>,
        sessions: Probe<Vec<SessionInfo>>,
    }

    fn signed_termsrv(path: &str) -> BinarySummary {
        BinarySummary {
            role: BinaryRole::WindowsServiceDll,
            path: path.into(),
            size: Some(1_200_000),
            sha256: Some("ab".repeat(32)),
            pe: Probe::Ok(PeSummary {
                format: "pe32_plus".into(),
                machine: 0x8664,
                is_dll: true,
                aslr: true,
                nx: true,
                ..PeSummary::default()
            }),
            file_version: Some("10.0.26100.1882".into()),
            product_version: Some("10.0.26100.1882".into()),
            company: Some("Microsoft Corporation".into()),
            signature: Probe::Ok(SignatureSummary {
                kind: SignatureKind::Catalog,
                signer: "Microsoft Windows".into(),
                catalog: Some("x.cat".into()),
            }),
        }
    }

    fn running(name: &str, deps: &[&str], dll: Option<&str>) -> ServiceSummary {
        ServiceSummary {
            name: name.into(),
            status: Probe::Ok(ServiceStatusInfo {
                state: ServiceState::Running,
                process_id: Some(1000),
                win32_exit_code: 0,
                service_exit_code: 0,
            }),
            config: Probe::Ok(ServiceConfigInfo {
                display_name: None,
                start: StartMode::Manual,
                binary_path: Some(r"C:\Windows\System32\svchost.exe -k NetworkService".into()),
                account: Some(r"NT Authority\NetworkService".into()),
                service_dll: dll.map(Into::into),
                dependencies: deps.iter().map(|d| d.to_string()).collect(),
            }),
            dependents: Probe::Ok(Vec::new()),
        }
    }

    const OWN: &str = r"C:\Windows\System32\termsrv.dll";

    fn healthy() -> Fake {
        Fake {
            os: Probe::Ok(OsInfo {
                product: "Windows 10 Pro".into(),
                edition: "Professional".into(),
                display_version: "24H2".into(),
                build: Some(26100),
                ubr: Some(1882),
                installation_type: Some("Client".into()),
                product_type: "workstation".into(),
                native_machine: Some(0x8664),
                process_machine: Some(0x8664),
            }),
            own_dll: Some(OWN.into()),
            termsrv: signed_termsrv(OWN),
            services: vec![
                running(TERM_SERVICE, &["RPCSS", "TermDD"], Some(OWN)),
                running(REDIRECTOR_SERVICE, &[TERM_SERVICE], None),
                running(CONFIGURATION_SERVICE, &["RPCSS"], None),
                running(crate::SERVICE_NAME, &[], None),
            ],
            installed: vec!["RPCSS", "TermDD"],
            sessions: Probe::Ok(vec![
                session(0, "Disconnected", ""),
                session(1, "Active", "alex"),
                session(65536, "Listen", ""),
            ]),
        }
    }

    fn session(id: u32, state: &str, user: &str) -> SessionInfo {
        SessionInfo {
            id,
            state: state.into(),
            station: String::new(),
            user: user.into(),
            domain: String::new(),
            protocol: None,
            logon_ms: None,
        }
    }

    impl DiagnosticSource for Fake {
        fn now_ms(&self) -> i64 {
            1_797_000_000_000
        }
        fn os(&self) -> Probe<OsInfo> {
            self.os.clone()
        }
        fn windows_service_dll(&self) -> Option<String> {
            self.own_dll.clone()
        }
        fn binary(&self, role: BinaryRole, path: &str) -> BinarySummary {
            if path.eq_ignore_ascii_case(OWN) {
                return BinarySummary {
                    role,
                    ..self.termsrv.clone()
                };
            }
            BinarySummary {
                role,
                path: path.into(),
                size: None,
                sha256: None,
                pe: Probe::Missing,
                file_version: None,
                product_version: None,
                company: None,
                signature: Probe::Missing,
            }
        }
        fn service(&self, name: &str) -> ServiceSummary {
            self.services
                .iter()
                .find(|s| s.name == name)
                .cloned()
                .unwrap_or_else(|| ServiceSummary::missing(name))
        }
        fn service_installed(&self, name: &str) -> Probe<bool> {
            Probe::Ok(self.installed.contains(&name))
        }
        fn sessions(&self) -> Probe<Vec<SessionInfo>> {
            self.sessions.clone()
        }
        fn host_checks(&self) -> Vec<HostCheck> {
            vec![HostCheck {
                id: crate::host::SERVICE.into(),
                title: "Remote Desktop service".into(),
                level: CheckLevel::Ok,
                detail: String::new(),
                fixable: false,
            }]
        }
    }

    fn ids(report: &DiagnosticReport) -> Vec<&str> {
        report.findings.iter().map(|f| f.id.as_str()).collect()
    }

    #[test]
    fn healthy_pc_has_no_findings() {
        let report = collect(&healthy());
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert_eq!(report.binaries.len(), 1);
        assert_eq!(report.services.len(), 4);
        assert_eq!(report.sessions_total, 3);
        assert_eq!(report.session_capability.active, 1);
        assert_eq!(report.session_capability.signed_in, 1);
        assert_eq!(
            report.session_capability.has_remote_desktop_host,
            Some(true)
        );
        assert_eq!(report.host_checks.len(), 1);
        assert_eq!(report.schema, REPORT_SCHEMA);
    }

    #[test]
    fn home_edition_is_supported_by_the_patch() {
        let mut fake = healthy();
        if let Probe::Ok(os) = &mut fake.os {
            os.edition = "Core".into();
        }
        let report = collect(&fake);
        assert_eq!(ids(&report), ["os-no-rdp-host"]);
        assert_eq!(report.findings[0].severity, Severity::Info);
        assert!(report.findings[0].detail.contains("TermWrap"));
    }

    #[test]
    fn other_configured_dll_is_inspected_but_not_judged_twice() {
        let mut fake = healthy();
        fake.services[0] = running(TERM_SERVICE, &[], Some(r"C:\Program Files\Other\other.dll"));
        let report = collect(&fake);
        assert_eq!(report.binaries.len(), 2);
        assert_eq!(report.binaries[1].role, BinaryRole::ConfiguredServiceDll);
        // The missing configured file is a warning; the ServiceDll choice itself is
        // the `service-files` host check, not a finding here.
        assert_eq!(ids(&report), ["binary-missing"]);
        assert_eq!(report.findings[0].severity, Severity::Warning);
    }

    #[test]
    fn same_dll_in_another_case_is_not_inspected_twice() {
        let mut fake = healthy();
        fake.services[0] = running(TERM_SERVICE, &[], Some(&OWN.to_uppercase()));
        assert_eq!(collect(&fake).binaries.len(), 1);
    }

    #[test]
    fn wrong_architecture_and_missing_signature() {
        let mut fake = healthy();
        if let Probe::Ok(pe) = &mut fake.termsrv.pe {
            pe.machine = 0x014c;
        }
        fake.termsrv.signature = Probe::Failed("no catalog lists it".into());
        let report = collect(&fake);
        let found = ids(&report);
        assert!(found.contains(&"arch-mismatch"), "{found:?}");
        assert!(found.contains(&"termsrv-unsigned"), "{found:?}");
        // Errors sort first.
        assert_eq!(report.findings[0].id, "arch-mismatch");
        let arch = &report.findings[0];
        assert!(arch.detail.contains("x86") && arch.detail.contains("x64"));
    }

    #[test]
    fn build_difference_is_information_only() {
        let mut fake = healthy();
        fake.termsrv.file_version = Some("10.0.22621.1".into());
        let report = collect(&fake);
        assert_eq!(ids(&report), ["termsrv-build-differs"]);
        assert_eq!(report.findings[0].severity, Severity::Info);
    }

    #[test]
    fn missing_disabled_and_failed_services() {
        let mut fake = healthy();
        fake.services.retain(|s| s.name != REDIRECTOR_SERVICE);
        if let Probe::Ok(config) = &mut fake.services[0].config {
            config.start = StartMode::Disabled;
        }
        if let Probe::Ok(status) = &mut fake.services[1].status {
            status.state = ServiceState::Stopped;
            status.win32_exit_code = 1066;
            status.service_exit_code = 7;
        }
        let report = collect(&fake);
        let found = ids(&report);
        assert!(found.contains(&"service-missing"), "{found:?}");
        assert!(found.contains(&"service-disabled"), "{found:?}");
        assert!(found.contains(&"service-failed"), "{found:?}");
        let failed = report
            .findings
            .iter()
            .find(|f| f.id == "service-failed")
            .unwrap();
        assert!(failed.detail.contains("service error 7"));
    }

    #[test]
    fn nim_service_absent_is_not_a_finding() {
        let mut fake = healthy();
        fake.services.retain(|s| s.name != crate::SERVICE_NAME);
        assert!(collect(&fake).findings.is_empty());
    }

    #[test]
    fn missing_dependency_is_found() {
        let mut fake = healthy();
        fake.installed.retain(|s| *s != "TermDD");
        let report = collect(&fake);
        assert_eq!(ids(&report), ["service-dependency-missing"]);
        assert!(report.findings[0].detail.contains("TermDD"));
    }

    #[test]
    fn failed_reads_do_not_stop_the_rest() {
        let mut fake = healthy();
        fake.os = Probe::Failed("registry unreadable".into());
        fake.sessions = Probe::AccessDenied("WTSEnumerateSessionsExW".into());
        fake.services[1].config = Probe::AccessDenied("OpenServiceW".into());
        let report = collect(&fake);
        // Everything else is still there.
        assert_eq!(report.binaries.len(), 1);
        assert_eq!(report.services.len(), 4);
        assert_eq!(report.host_checks.len(), 1);
        assert_eq!(report.session_capability.has_remote_desktop_host, None);
        let failed = report
            .findings
            .iter()
            .find(|f| f.id == "probe-failed")
            .unwrap();
        assert!(failed.title.starts_with('3'), "{}", failed.title);
        assert!(failed.detail.contains("UmRdpService configuration"));
    }

    #[test]
    fn sessions_are_capped_but_counted() {
        let mut fake = healthy();
        fake.sessions = Probe::Ok((0..100).map(|i| session(i, "Disconnected", "u")).collect());
        let report = collect(&fake);
        assert_eq!(report.sessions.ok().unwrap().len(), MAX_SESSIONS);
        assert_eq!(report.sessions_total, 100);
        assert_eq!(report.session_capability.signed_in, 100);
    }

    #[test]
    fn report_round_trips_through_json() {
        let mut fake = healthy();
        fake.sessions = Probe::AccessDenied("refused".into());
        let report = collect(&fake);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains(r#""sessions":{"status":"access_denied","detail":"refused"}"#));
        assert!(json.contains(r#""role":"windows_service_dll""#));
        let back: DiagnosticReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }

    #[test]
    fn machine_names() {
        assert_eq!(machine_name(0x8664), "x64");
        assert_eq!(machine_name(0xaa64), "arm64");
        assert_eq!(machine_name(0x1234), "0x1234");
    }
}
