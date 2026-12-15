use std::path::Path;
use std::time::Instant;

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};

/// TLS client config trusting the system's CA certificates.
///
/// Loads the same roots as `HttpsConnectorBuilder::with_native_roots()`, but reads only the
/// system CA bundle file. `with_native_roots()` also reads every file in the certificate
/// directories (`/etc/ssl/certs`, `/etc/pki/tls/certs`), which on Lambda hold the same
/// certificates as the bundle and take about 330 ms to scan at 256 MB, versus 4 ms for the
/// bundle alone. `SSL_CERT_FILE` and `SSL_CERT_DIR` still take precedence when set.
pub fn client_config() -> Result<ClientConfig, String> {
    let started = Instant::now();
    let env_set =
        std::env::var_os("SSL_CERT_FILE").is_some() || std::env::var_os("SSL_CERT_DIR").is_some();
    let bundle = if env_set {
        None
    } else {
        openssl_probe::probe().cert_file
    };

    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(root_certs(bundle.as_deref()));
    tracing::debug!(
        "[{}] loaded {} TLS root certificates ({} ignored) from {:?} in {:.1} ms",
        crate::log_prefix(),
        added,
        ignored,
        bundle,
        started.elapsed().as_secs_f64() * 1e3
    );
    if roots.is_empty() {
        return Err("no CA certificates found".to_string());
    }
    Ok(ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Certificates from `bundle`, or from every native location when there is no bundle
/// or it yields nothing.
fn root_certs(bundle: Option<&Path>) -> Vec<CertificateDer<'static>> {
    if let Some(file) = bundle {
        let result = rustls_native_certs::load_certs_from_paths(Some(file), None);
        if result.errors.is_empty() && !result.certs.is_empty() {
            return result.certs;
        }
        tracing::warn!(
            "[{}] could not read TLS roots from {}, falling back to all native locations: {:?}",
            crate::log_prefix(),
            file.display(),
            result.errors
        );
    }
    let result = rustls_native_certs::load_native_certs();
    if !result.errors.is_empty() {
        tracing::warn!(
            "[{}] errors while loading native TLS roots: {:?}",
            crate::log_prefix(),
            result.errors
        );
    }
    result.certs
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use serial_test::serial;
    use std::path::PathBuf;

    /// Writes a PEM file holding one certificate with the given DER bytes. Contents are
    /// not validated when loading, so any bytes stand in for a certificate.
    fn pem_file(name: &str, der: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dash0-tls-{}-{}", std::process::id(), name));
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        std::fs::write(
            &path,
            format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        path
    }

    #[test]
    #[serial]
    fn reads_only_the_bundle_file_when_it_has_certificates() {
        // Arrange: SSL_CERT_FILE names another file, so a fallback to the native
        // locations would return its certificate instead.
        let bundle = pem_file("bundle", &[1, 2, 3]);
        std::env::set_var("SSL_CERT_FILE", pem_file("other", &[9, 9, 9]));

        // Act
        let certs = root_certs(Some(&bundle));

        // Assert
        std::env::remove_var("SSL_CERT_FILE");
        assert_eq!(certs, vec![CertificateDer::from(vec![1, 2, 3])]);
    }

    #[test]
    #[serial]
    fn falls_back_to_native_locations_when_the_bundle_has_no_certificates() {
        // Arrange
        let empty = std::env::temp_dir().join(format!("dash0-tls-{}-empty", std::process::id()));
        std::fs::write(&empty, b"").unwrap();
        std::env::set_var("SSL_CERT_FILE", pem_file("fallback", &[4, 5, 6]));
        // Cargo sets SSL_CERT_DIR for the processes it starts.
        std::env::remove_var("SSL_CERT_DIR");

        // Act
        let certs = root_certs(Some(&empty));

        // Assert
        std::env::remove_var("SSL_CERT_FILE");
        assert_eq!(certs, vec![CertificateDer::from(vec![4, 5, 6])]);
    }
}
