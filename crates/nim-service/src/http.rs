//! HTTPS requests and downloads, for launchers, Roblox sign-ins and updates.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::Digest;

/// A client that answers with any status instead of failing on it.
pub fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(format!("NIM/{}", nim_core::VERSION))
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(10 * 60)))
        .build()
        .into()
}

/// Downloads `url` to `path`, at most `limit` bytes, and returns its SHA-256.
pub fn download(http: &ureq::Agent, url: &str, path: &Path, limit: u64) -> Result<String, String> {
    let mut response = http
        .get(url)
        .call()
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if response.status().as_u16() != 200 {
        return Err(format!("{url} answered {}", response.status()));
    }
    let reader = response.body_mut().with_config().limit(limit).reader();
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    let sha256 = copy_hashed(reader, &mut file).map_err(|e| format!("downloading {url}: {e}"))?;
    file.sync_all().map_err(|e| e.to_string())?;
    Ok(sha256)
}

/// The SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    copy_hashed(file, &mut std::io::sink()).map_err(|e| e.to_string())
}

fn copy_hashed(mut from: impl Read, to: &mut impl Write) -> std::io::Result<String> {
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let n = from.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        to.write_all(&buffer[..n])?;
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
