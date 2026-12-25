//! Trust material for the read-only filer and volume clients.
use super::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tonic::transport::{Certificate, ClientTlsConfig, Identity};

/// TLS configuration shared by all filer and volume endpoints.
///
/// Supply a dedicated CA bundle. Every server name or IP must match its
/// certificate. No system roots, insecure mode or plaintext fallback are
/// used. Reconnect with a new configuration to rotate credentials.
pub struct Tls {
    pub(super) filer: ClientTlsConfig,
    pub(super) volume: rustls::ClientConfig,
}

impl Tls {
    /// Authenticate the servers with a PEM-encoded CA bundle.
    pub fn new(ca: impl AsRef<[u8]>) -> IoResult<Self> {
        Self::configure(ca.as_ref(), None)
    }

    /// Authenticate the servers and present a client certificate on both
    /// transports. Arguments are the CA bundle, certificate chain and
    /// matching private key, all PEM-encoded.
    pub fn mutual(
        ca: impl AsRef<[u8]>,
        cert: impl AsRef<[u8]>,
        key: impl AsRef<[u8]>,
    ) -> IoResult<Self> {
        Self::configure(ca.as_ref(), Some((cert.as_ref(), key.as_ref())))
    }

    fn configure(ca: &[u8], identity: Option<(&[u8], &[u8])>) -> IoResult<Self> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca) {
            roots
                .add(cert.map_err(|_| ErrorKind::InvalidInput)?)
                .map_err(|_| ErrorKind::InvalidInput)?;
        }
        if roots.is_empty() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(IoError::other)?
        .with_root_certificates(roots);
        let mut filer = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca));
        let volume = if let Some((chain, key)) = identity {
            let certs = CertificateDer::pem_slice_iter(chain)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ErrorKind::InvalidInput)?;
            let private =
                PrivateKeyDer::from_pem_slice(key).map_err(|_| ErrorKind::InvalidInput)?;
            let config = client
                .with_client_auth_cert(certs, private)
                .map_err(|_| ErrorKind::InvalidInput)?;
            filer = filer.identity(Identity::from_pem(chain, key));
            config
        } else {
            client.with_no_client_auth()
        };
        Ok(Self { filer, volume })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_empty_or_invalid_trust_roots() {
        assert!(Tls::new([]).is_err());
        assert!(Tls::new(b"invalid").is_err());
        assert!(Tls::mutual(b"invalid", b"invalid", b"secret").is_err());
    }
}
