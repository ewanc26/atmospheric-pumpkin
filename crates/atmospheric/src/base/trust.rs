//! Extra trust roots for the worker's HTTPS clients (local sandbox testing).
//!
//! The clients use WebPKI roots only, so a private CA such as the one a local
//! Atmosphere sandbox issues is refused. `ATMOSPHERIC_EXTRA_CA_FILE` names a
//! PEM bundle whose certificates are added on top of the WebPKI roots. It
//! never disables verification, and it is read once, before any client exists.

use std::path::PathBuf;
use std::sync::OnceLock;

/// The environment variable naming the optional extra CA bundle.
pub const EXTRA_CA_ENV: &str = "ATMOSPHERIC_EXTRA_CA_FILE";

static EXTRA_ROOTS: OnceLock<Vec<reqwest::Certificate>> = OnceLock::new();

/// Read `ATMOSPHERIC_EXTRA_CA_FILE` if it is set and install its roots for
/// every client built afterwards. Unset installs nothing. A set value must be
/// a readable PEM bundle with at least one certificate; anything else is an
/// error, so the caller can refuse to start instead of silently using WebPKI
/// roots alone. The file's contents are never included in the error.
///
/// Returns how many roots were read. The first successful call wins.
pub fn install_from_env() -> Result<usize, String> {
    let Some(value) = std::env::var_os(EXTRA_CA_ENV) else {
        return Ok(0);
    };
    let path = PathBuf::from(value);
    let pem = std::fs::read(&path).map_err(|error| {
        format!(
            "{EXTRA_CA_ENV}: cannot read {}: {}",
            path.display(),
            error.kind()
        )
    })?;
    let roots = parse_bundle(&pem)?;
    let count = roots.len();
    let _ = EXTRA_ROOTS.set(roots);
    Ok(count)
}

/// Parse a PEM bundle into certificates. Empty or unparseable input is an
/// error: a configured CA file that yields nothing is a misconfiguration.
pub fn parse_bundle(pem: &[u8]) -> Result<Vec<reqwest::Certificate>, String> {
    let roots = reqwest::Certificate::from_pem_bundle(pem)
        .map_err(|_| format!("{EXTRA_CA_ENV}: the file is not a PEM certificate bundle"))?;
    if roots.is_empty() {
        return Err(format!("{EXTRA_CA_ENV}: the file contains no certificates"));
    }
    Ok(roots)
}

/// A `reqwest` builder that trusts the installed extra roots. Callers add
/// their own options (timeouts and the like) before building.
pub fn http_builder() -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder();
    if let Some(roots) = EXTRA_ROOTS.get() {
        for root in roots {
            builder = builder.add_root_certificate(root.clone());
        }
    }
    builder
}

/// A default client that trusts the installed extra roots.
pub fn http_client() -> reqwest::Client {
    http_builder()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_bundle_is_an_error() {
        assert!(parse_bundle(b"").is_err());
    }

    #[test]
    fn garbage_is_rejected_without_echoing_it() {
        let error = parse_bundle(b"-----BEGIN NOT A CERT-----\nsecret\n").unwrap_err();
        assert!(!error.contains("secret"));
        assert!(error.contains(EXTRA_CA_ENV));
    }
}
