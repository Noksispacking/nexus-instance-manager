//! The diagnostic report's reads on this PC (`nim_core::diagnostics`). Every read
//! is read-only; a refused or failed one becomes part of the report.

use std::path::Path;

use nim_core::diagnostics::{
    self, BinaryRole, BinarySummary, DiagnosticReport, DiagnosticSource, OsInfo, Probe,
    ServiceConfigInfo, ServiceState, ServiceStatusInfo, ServiceSummary, SessionInfo, Severity,
    SignatureKind, SignatureSummary, StartMode,
};
use nim_core::host::{HostCheck, RdpPatchInfo};
use nim_inspect::Limits;
use nim_win::pc::{self, ProductType};
use nim_win::rds;
use nim_win::scm::{self, RunState, ScmError, StartType};
use nim_win::sessions::{self, Protocol};
use nim_win::signature::{self, Signature};
use tracing::info;

/// `HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED)`.
const ACCESS_DENIED: i32 = 0x8007_0005_u32.cast_signed();

/// Reads this PC. `instances` is how many instances there are, for the host checks.
struct WindowsSource {
    instances: usize,
}

/// Builds the report and logs its findings' counts.
pub fn report(instances: usize) -> DiagnosticReport {
    let report = diagnostics::collect(&WindowsSource { instances });
    let count = |severity| {
        report
            .findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    };
    info!(
        unsupported = count(Severity::Unsupported),
        errors = count(Severity::Error),
        warnings = count(Severity::Warning),
        notes = count(Severity::Info),
        "diagnostic report"
    );
    report
}

fn scm_failure<T>(error: &ScmError) -> Probe<T> {
    match error {
        ScmError::NotFound(_) => Probe::Missing,
        ScmError::AccessDenied { .. } => Probe::AccessDenied(error.to_string()),
        ScmError::Failed { .. } => Probe::Failed(error.to_string()),
    }
}

fn scm_probe<T>(result: Result<T, ScmError>) -> Probe<T> {
    result.map_or_else(|e| scm_failure(&e), Probe::Ok)
}

/// A failed Win32 read, by its `HRESULT` and message.
fn windows_failure<T>(code: i32, message: String) -> Probe<T> {
    if code == ACCESS_DENIED {
        Probe::AccessDenied(message)
    } else {
        Probe::Failed(message)
    }
}

impl DiagnosticSource for WindowsSource {
    fn now_ms(&self) -> i64 {
        crate::history::now_ms()
    }

    fn os(&self) -> Probe<OsInfo> {
        let os = pc::os_identity();
        if os.build.is_none() && os.edition.is_empty() {
            return Probe::Failed("the Windows version cannot be read from the registry".into());
        }
        Probe::Ok(OsInfo {
            product: os.product,
            edition: os.edition,
            display_version: os.display_version,
            build: os.build,
            ubr: os.ubr,
            installation_type: os.installation_type,
            product_type: match os.product_type {
                ProductType::Workstation => "workstation".into(),
                ProductType::Server => "server".into(),
                ProductType::DomainController => "domain_controller".into(),
                ProductType::Other(value) => value,
                ProductType::Unknown => "unknown".into(),
            },
            native_machine: os.native_machine,
            process_machine: os.process_machine,
        })
    }

    fn windows_service_dll(&self) -> Option<String> {
        rds::windows_service_dll()
    }

    fn binary(&self, role: BinaryRole, path: &str) -> BinarySummary {
        let file = Path::new(path);
        let mut summary = nim_inspect::summary::binary_summary(
            role,
            path,
            nim_inspect::inspect_file(file, Limits::default()),
        );
        if summary.size.is_some() {
            summary.signature = match signature::verify(file) {
                Ok(Signature::Embedded { signer }) => Probe::Ok(SignatureSummary {
                    kind: SignatureKind::Embedded,
                    signer,
                    catalog: None,
                }),
                Ok(Signature::Catalog { catalog, signer }) => Probe::Ok(SignatureSummary {
                    kind: SignatureKind::Catalog,
                    signer,
                    catalog: Some(catalog.display().to_string()),
                }),
                Err(why) => Probe::Failed(why),
            };
        }
        summary
    }

    fn service(&self, name: &str) -> ServiceSummary {
        let details = match scm::inspect(name) {
            Ok(details) => details,
            Err(ScmError::NotFound(_)) => return ServiceSummary::missing(name),
            Err(e) => {
                return ServiceSummary {
                    name: name.to_string(),
                    status: scm_failure(&e),
                    config: scm_failure(&e),
                    dependents: scm_failure(&e),
                };
            }
        };
        ServiceSummary {
            name: name.to_string(),
            status: scm_probe(details.status.map(|s| ServiceStatusInfo {
                state: match s.state {
                    RunState::Stopped => ServiceState::Stopped,
                    RunState::Starting => ServiceState::Starting,
                    RunState::Running => ServiceState::Running,
                    RunState::Stopping => ServiceState::Stopping,
                },
                process_id: s.process_id,
                win32_exit_code: s.win32_exit_code,
                service_exit_code: s.service_exit_code,
            })),
            config: scm_probe(details.config.map(|c| ServiceConfigInfo {
                display_name: c.display_name,
                start: match c.start {
                    StartType::Boot => StartMode::Boot,
                    StartType::System => StartMode::System,
                    StartType::Automatic => StartMode::Automatic,
                    StartType::AutomaticDelayed => StartMode::AutomaticDelayed,
                    StartType::Manual => StartMode::Manual,
                    StartType::Disabled => StartMode::Disabled,
                    StartType::Other(raw) => StartMode::Other(raw),
                },
                binary_path: c.binary_path,
                account: c.account,
                service_dll: scm::service_dll(name),
                dependencies: c.dependencies,
            })),
            dependents: scm_probe(details.dependents),
        }
    }

    fn service_installed(&self, name: &str) -> Probe<bool> {
        match scm::query(name) {
            Ok(info) => Probe::Ok(info.is_some()),
            Err(e) => windows_failure(e.code().0, e.to_string()),
        }
    }

    fn sessions(&self) -> Probe<Vec<SessionInfo>> {
        let list = match sessions::list_all() {
            Ok(list) => list,
            Err(e) => return windows_failure(e.code().0, e.to_string()),
        };
        Probe::Ok(
            list.into_iter()
                .map(|s| SessionInfo {
                    id: s.id,
                    state: s.state.to_string(),
                    station: s.station,
                    user: s.user,
                    domain: s.domain,
                    protocol: s.protocol.map(|p| match p {
                        Protocol::Console => "console".into(),
                        Protocol::Rdp => "rdp".into(),
                        Protocol::Other(value) => value.to_string(),
                    }),
                    logon_ms: s.logon_ms,
                })
                .collect(),
        )
    }

    fn host_checks(&self) -> Vec<HostCheck> {
        crate::host::checks(self.instances)
    }

    fn rdp_patch(&self) -> Option<RdpPatchInfo> {
        Some(crate::host::rdp_patch_info())
    }
}
