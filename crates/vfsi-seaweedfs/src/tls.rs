//! Trust material for the filer and volume clients.
use super::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tonic::transport::{Certificate, ClientTlsConfig, Identity};

/// TLS configuration shared by all filer and volume endpoints.
///
/// Supply a dedicated CA bundle. Every server name or IP must match its
/// certificate. No system roots, insecure mode or plaintext fallback are
/// used. Reconnect with a new configuration to rotate credentials.
pub struct Tls {
    mutual: bool,
    pub(super) writes: bool,
    pub(super) allowed: Option<Arc<std::collections::HashSet<String>>>,
    pub(super) auth: Option<tonic::metadata::AsciiMetadataValue>,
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

    /// Attach a scoped bearer token to each filer RPC, including failover
    /// and configuration checks. Supply the raw token without a Bearer prefix.
    /// Reconnect before expiry. Volumes receive only their own per-file tokens.
    pub fn with_filer_token(mut self, token: &str) -> IoResult<Self> {
        self.auth = Some(filer_bearer(token)?);
        Ok(self)
    }

    /// Restrict HTTPS requests to these exact advertised host:port pairs.
    /// An empty list denies all volume requests. This does not pin DNS answers.
    pub fn with_volume_endpoints(
        mut self,
        endpoints: impl IntoIterator<Item = impl Into<String>>,
    ) -> IoResult<Self> {
        let mut allowed = std::collections::HashSet::new();
        for s in endpoints {
            let addr = s.into();
            if !remote::valid_endpoint(&addr) {
                return Err(ErrorKind::InvalidInput.into());
            }
            allowed.insert(addr);
        }
        self.allowed = Some(Arc::new(allowed));
        Ok(self)
    }

    /// Allow authenticated writes to an explicitly scoped filer.
    ///
    /// Supply a mutual TLS identity, scoped filer token and nonempty volume
    /// allowlist first. The filer must provide a signed upload grant for each
    /// chunk. [Builder::read_only] still takes precedence.
    pub fn with_write_access(mut self) -> IoResult<Self> {
        if !self.mutual
            || self.auth.is_none()
            || self.allowed.as_ref().is_none_or(|set| set.is_empty())
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "secure writes require mutual TLS, a scoped filer grant and volume endpoints",
            ));
        }
        self.writes = true;
        Ok(self)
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
        Ok(Self {
            mutual: identity.is_some(),
            writes: false,
            filer,
            volume,
            allowed: None,
            auth: None,
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct FilerAuth(
    Option<tonic::metadata::AsciiMetadataValue>,
    Option<super::Metrics>,
);
impl FilerAuth {
    pub(super) fn new(tls: Option<&Tls>, metrics: Option<&super::Metrics>) -> Self {
        Self(tls.and_then(|cfg| cfg.auth.clone()), metrics.cloned())
    }
}

impl tonic::service::Interceptor for FilerAuth {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(metrics) = &self.1 {
            metrics.filer();
        }
        if let Some(auth) = &self.0 {
            req.metadata_mut().insert("authorization", auth.clone());
        }
        Ok(req)
    }
}

fn filer_bearer(token: &str) -> IoResult<tonic::metadata::AsciiMetadataValue> {
    let mut header = bearer(token)?
        .parse::<tonic::metadata::AsciiMetadataValue>()
        .map_err(|_| ErrorKind::InvalidInput)?;
    header.set_sensitive(true);
    Ok(header)
}

pub(super) fn bearer(token: &str) -> IoResult<String> {
    if token.len() > 8192 || token.is_empty() || !token.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(format!("Bearer {token}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protect_credentials() {
        use tonic::service::Interceptor;
        for token in ["", "Bearer abc", "x\r\ny", "x\t"] {
            assert!(bearer(token).is_err());
        }
        assert!(bearer(&"a".repeat(8193)).is_err());
        let mut auth = FilerAuth(Some(filer_bearer("test.token").unwrap()), None);
        let request = auth.call(tonic::Request::new(())).unwrap();
        let header = &request.metadata().get("authorization").unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer test.token");
        assert!(header.is_sensitive());
        assert!(!format!("{request:?}").contains("test.token"));
    }
    #[test]
    fn reject_empty_or_invalid_trust_roots() {
        assert!(Tls::new([]).is_err());
        assert!(Tls::new(b"invalid").is_err());
        assert!(Tls::mutual(b"invalid", b"invalid", b"secret").is_err());
    }
}
