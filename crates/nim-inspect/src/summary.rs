//! A file's inspection in the terms of NIM's diagnostic report.

use std::io;

use nim_core::diagnostics::{BinaryRole, BinarySummary, PeSummary, Probe};

use crate::pe::{FileReport, InspectError, PeFormat, PeReport};

/// The report's summary of `path`, from what [`crate::inspect_file`] returned. The
/// signature is left `NotApplicable`: checking it needs Windows, so the caller
/// fills it in.
pub fn binary_summary(
    role: BinaryRole,
    path: &str,
    inspected: Result<FileReport, InspectError>,
) -> BinarySummary {
    let mut summary = BinarySummary {
        role,
        path: path.to_string(),
        size: None,
        sha256: None,
        pe: Probe::Missing,
        file_version: None,
        product_version: None,
        company: None,
        signature: Probe::NotApplicable("not checked".into()),
    };
    match inspected {
        Err(InspectError::Io { source, .. }) => {
            summary.pe = match source.kind() {
                io::ErrorKind::NotFound => Probe::Missing,
                io::ErrorKind::PermissionDenied => Probe::AccessDenied(source.to_string()),
                _ => Probe::Failed(source.to_string()),
            };
        }
        Err(error @ InspectError::TooLarge { size, sha256, .. }) => {
            summary.size = Some(size);
            summary.sha256 = Some(sha256.to_string());
            summary.pe = Probe::Failed(error.to_string());
        }
        Ok(file) => {
            summary.size = Some(file.size);
            summary.sha256 = Some(file.sha256.to_string());
            match file.pe {
                Ok(pe) => {
                    if let Some(version) = pe.version.present() {
                        summary.file_version = version.file_version.map(|v| v.to_string());
                        summary.product_version = version.product_version.map(|v| v.to_string());
                        summary.company = version.string("CompanyName").map(str::to_string);
                    }
                    summary.pe = Probe::Ok(pe_summary(&pe));
                }
                Err(e) => summary.pe = Probe::Failed(e.to_string()),
            }
        }
    }
    summary
}

/// A [`PeReport`] in brief.
pub fn pe_summary(pe: &PeReport) -> PeSummary {
    PeSummary {
        format: match pe.format {
            PeFormat::Pe32 => "pe32",
            PeFormat::Pe32Plus => "pe32_plus",
        }
        .to_string(),
        machine: pe.machine.raw(),
        is_dll: pe.is_dll,
        aslr: pe.security.aslr,
        high_entropy_va: pe.security.high_entropy_va,
        nx: pe.security.nx,
        control_flow_guard: pe.security.control_flow_guard,
        sections: pe.sections.len(),
        imported_functions: pe.imports.present().map(|i| i.total_functions),
        exports: pe.exports.present().map(|e| e.total),
        warnings: pe.warnings.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::{Limits, PeError};
    use crate::testpe::{PeBuilder, version_resource};

    fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nim-summary-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn summarises_a_valid_dll() {
        let bytes = PeBuilder::new(PeFormat::Pe32Plus, 0x8664)
            .dll()
            .imports(&[("KERNEL32.dll", &[Some("Sleep")])])
            .version(version_resource(
                (10, 0, 26100, 1882),
                (10, 0, 26100, 1882),
                &[("CompanyName", "Microsoft Corporation")],
            ))
            .build();
        let path = temp("termsrv.dll", &bytes);
        let text = path.to_string_lossy().into_owned();
        let summary = binary_summary(
            BinaryRole::WindowsServiceDll,
            &text,
            crate::inspect_file(&path, Limits::default()),
        );
        assert_eq!(summary.size, Some(bytes.len() as u64));
        assert_eq!(summary.sha256.as_deref().map(str::len), Some(64));
        assert_eq!(summary.file_version.as_deref(), Some("10.0.26100.1882"));
        assert_eq!(summary.company.as_deref(), Some("Microsoft Corporation"));
        let pe = summary.pe.ok().unwrap();
        assert_eq!((pe.format.as_str(), pe.machine), ("pe32_plus", 0x8664));
        assert!(pe.is_dll && pe.aslr && pe.nx);
        assert_eq!(pe.imported_functions, Some(1));
        assert_eq!(pe.exports, None);
        assert!(matches!(summary.signature, Probe::NotApplicable(_)));
    }

    #[test]
    fn missing_file_is_missing() {
        let summary = binary_summary(
            BinaryRole::ConfiguredServiceDll,
            "nowhere.dll",
            crate::inspect_file(
                std::path::Path::new("/nonexistent/nowhere.dll"),
                Limits::default(),
            ),
        );
        assert_eq!(summary.pe, Probe::Missing);
        assert_eq!(summary.size, None);
    }

    #[test]
    fn invalid_file_is_failed_with_its_size() {
        let path = temp("broken.dll", b"MZ but nothing else");
        let summary = binary_summary(
            BinaryRole::ConfiguredServiceDll,
            "broken.dll",
            crate::inspect_file(&path, Limits::default()),
        );
        assert_eq!(summary.size, Some(19));
        assert_eq!(
            summary.pe,
            Probe::Failed(PeError::Truncated { what: "DOS header" }.to_string())
        );
    }
}
