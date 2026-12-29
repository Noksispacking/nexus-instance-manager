//! Updates from GitHub releases: which release is newer, what the service keeps
//! about the one it is installing, and what the manager is told. The service does
//! the work (`update.rs` in nim-service).

use semver::Version;
use serde::{Deserialize, Serialize};

/// The repository whose releases are installed.
pub const REPOSITORY: &str = "Noksispacking/nexus-instance-manager";
/// The installer in each release: `OutputName` in installer/package.ps1.
pub const INSTALLER: &str = "Nexus-Setup.exe";

/// What the manager shows about updates (`Request::UpdateStatus`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// New versions are installed by themselves while nothing runs
    /// (`automatic_updates` in `service.toml`).
    pub automatic: bool,
    pub state: UpdateState,
    /// When GitHub last answered, in Unix milliseconds.
    pub checked_at_ms: Option<i64>,
    /// Why the last check or download failed; cleared by the next that works.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateState {
    /// Nothing newer is known.
    #[default]
    Current,
    Checking,
    Downloading {
        version: String,
    },
    /// Downloaded and checked: it can be installed.
    Ready {
        version: String,
    },
    /// Its installer runs: the service and the manager are about to close.
    Installing {
        version: String,
    },
    /// Downloaded, but its installer failed. Not tried again by itself.
    Failed {
        version: String,
        error: String,
    },
}

/// A release that can be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Where its installer is downloaded from.
    pub url: String,
    /// The installer's SHA-256 (lowercase hex), as GitHub publishes it.
    pub sha256: String,
    pub size: u64,
}

/// The part of GitHub's list of releases that is read.
#[derive(Debug, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
    /// `sha256:` and the hash in hex.
    #[serde(default)]
    pub digest: Option<String>,
}

/// The newest of `releases` that is newer than `current` and has an installer with a
/// published hash. A pre-release is offered only to someone who runs one.
pub fn newest(releases: &[GitHubRelease], current: &str) -> Option<Release> {
    let current = Version::parse(current).ok()?;
    releases
        .iter()
        .filter(|r| !r.draft)
        .filter_map(|r| {
            let version = Version::parse(r.tag_name.strip_prefix('v')?).ok()?;
            let beta = r.prerelease || !version.pre.is_empty();
            if version <= current || (beta && current.pre.is_empty()) {
                return None;
            }
            let asset = r.assets.iter().find(|a| a.name == INSTALLER)?;
            let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?;
            if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            Some(Release {
                version,
                url: asset.browser_download_url.clone(),
                sha256: sha256.to_ascii_lowercase(),
                size: asset.size,
            })
        })
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// Whether version `a` is newer than `b`; false when either cannot be read.
pub fn is_newer(a: &str, b: &str) -> bool {
    matches!((Version::parse(a), Version::parse(b)), (Ok(a), Ok(b)) if a > b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, prerelease: bool) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.into(),
            draft: false,
            prerelease,
            assets: vec![GitHubAsset {
                name: INSTALLER.into(),
                browser_download_url: format!("https://github.com/x/{tag}"),
                size: 5,
                digest: Some(format!("sha256:{}", "AB".repeat(32))),
            }],
        }
    }

    fn found(releases: &[GitHubRelease], current: &str) -> Option<String> {
        newest(releases, current).map(|r| r.version.to_string())
    }

    #[test]
    fn takes_the_newest_version_not_the_newest_in_the_list() {
        let releases = [
            release("v0.2.9", false),
            release("v0.2.10", false),
            release("v0.2.1", false),
        ];
        assert_eq!(found(&releases, "0.2.0").as_deref(), Some("0.2.10"));
        assert_eq!(found(&releases, "0.2.10"), None);
        assert_eq!(found(&releases, "0.3.0"), None, "never an older version");
        let sha = newest(&releases, "0.2.0").unwrap().sha256;
        assert_eq!(sha, "ab".repeat(32));
    }

    #[test]
    fn betas_go_only_to_betas() {
        let releases = [release("v0.3.0-beta.10", true), release("v0.2.0", false)];
        assert_eq!(found(&releases, "0.2.0"), None);
        assert_eq!(
            found(&releases[1..], "0.2.0-beta.2").as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            found(&releases, "0.3.0-beta.9").as_deref(),
            Some("0.3.0-beta.10")
        );
        // Marked as a pre-release, whatever its number says.
        assert_eq!(found(&[release("v0.4.0", true)], "0.2.0"), None);
    }

    #[test]
    fn skips_releases_that_cannot_be_checked() {
        let mut releases = [
            release("v1.0.0", false),
            release("v1.1.0", false),
            release("v1.2.0", false),
            release("v1.3.0", false),
            release("nightly", false),
        ];
        releases[0].draft = true;
        releases[1].assets[0].digest = None;
        releases[2].assets[0].digest = Some("sha256:12".into());
        releases[3].assets[0].name = "Other.exe".into();
        assert_eq!(found(&releases, "0.2.0"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.2.0", "0.2.0-beta.2"));
        assert!(!is_newer("0.2.0-beta.2", "0.2.0-beta.2"));
        assert!(!is_newer("?", "0.1.0"));
    }
}
