use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::config::{TRUSTED_CERT_DOMAINS, is_trusted_direct_ip};
use crate::error::{CoreError, CoreResult};

static CRYPTO_PROVIDER_INIT: OnceLock<()> = OnceLock::new();

/// Ensures the `aws-lc-rs` rustls `CryptoProvider` is installed as process default once.
pub fn ensure_rustls_provider() {
    CRYPTO_PROVIDER_INIT.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Custom `rustls` certificate verifier implementing Astra Nexus Direct-IP TLS Pinning:
/// - For regular hostnames: full standard WebPKI verification against Mozilla root CAs (`webpki-roots`).
/// - For `TRUSTED_DIRECT_IPS` (`31.57.13.130`, `2a13:d201:3:8a::1`): verifies the full CA chain,
///   expiration, key usage, and leaf SAN against `TRUSTED_CERT_DOMAINS` (`arlekin.com.ru`,
///   `www.arlekin.com.ru`, `pampuganaramon.twilightparadox.com`) without requiring DNS or SNI.
#[derive(Debug)]
pub struct AstraDirectIpCertVerifier {
    inner: Arc<WebPkiServerVerifier>,
    pinned_domains: Vec<ServerName<'static>>,
}

impl AstraDirectIpCertVerifier {
    pub fn new() -> CoreResult<Self> {
        ensure_rustls_provider();
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let provider: Arc<CryptoProvider> = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| CoreError::Tls(format!("WebPkiServerVerifier build failed: {e}")))?;

        let mut pinned_domains = Vec::with_capacity(TRUSTED_CERT_DOMAINS.len());
        for domain in TRUSTED_CERT_DOMAINS {
            let name = ServerName::try_from((*domain).to_string())
                .map_err(|e| CoreError::Tls(format!("invalid pinned domain {domain}: {e}")))?;
            pinned_domains.push(name);
        }

        Ok(Self {
            inner,
            pinned_domains,
        })
    }
}

impl ServerCertVerifier for AstraDirectIpCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if let ServerName::IpAddress(ip) = server_name {
            let ip_addr: IpAddr = (*ip).into();
            if is_trusted_direct_ip(&ip_addr.to_string()) {
                let mut last_err = None;
                for pinned_name in &self.pinned_domains {
                    match self.inner.verify_server_cert(
                        end_entity,
                        intermediates,
                        pinned_name,
                        ocsp_response,
                        now,
                    ) {
                        Ok(ok) => return Ok(ok),
                        Err(err) => last_err = Some(err),
                    }
                }
                return Err(last_err.unwrap_or(TlsError::InvalidCertificate(
                    rustls::CertificateError::NotValidForName,
                )));
            }
        }

        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Builds a `rustls::ClientConfig` wired with `AstraDirectIpCertVerifier`.
/// Note: per RFC 6066 `rustls` automatically omits SNI when connecting to `ServerName::IpAddress`,
/// while keeping SNI enabled for domain hosts unless `enable_sni` is explicitly `false`.
pub fn build_astra_tls_config(enable_sni: bool) -> CoreResult<ClientConfig> {
    ensure_rustls_provider();
    let verifier = Arc::new(AstraDirectIpCertVerifier::new()?);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| CoreError::Tls(format!("TLS protocol versions init failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.enable_sni = enable_sni;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_direct_ip_pinned_tls_config() {
        let cfg = build_astra_tls_config(true).expect("tls config");
        assert!(cfg.enable_sni);
        let no_sni = build_astra_tls_config(false).expect("tls config no sni");
        assert!(!no_sni.enable_sni);
    }
}
