//! Read-only SeaweedFS sessions for the shared vector binding.
use super::*;
use vfsi_seaweedfs::{ReadPolicy, SeaweedFs, Tls};

impl BindingBackend for SeaweedFs {}

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
pub(super) struct Options {
    root: String,
    ca_file: Option<PathBuf>,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    token_file: Option<PathBuf>,
    volume_endpoints: Option<Vec<String>>,
    fallback_filers: Vec<String>,
    cache_bytes: usize,
    cache_ttl: f64,
    watch_metadata: bool,
}

impl Options {
    pub(super) fn connect(self, host: &str, timeout: Duration) -> IoResult<SeaweedFs> {
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid SeaweedFS TLS or cache settings",
            )
        };
        let mut builder = SeaweedFs::builder(host)
            .read_only()
            .root(self.root)
            .read_policy(ReadPolicy {
                timeout,
                metadata_timeout: timeout,
                ..Default::default()
            });
        for address in self.fallback_filers {
            builder = builder.fallback_filer(address);
        }
        if let Some(ca) = self.ca_file {
            let ca = std::fs::read(ca)?;
            let mut tls = match (self.cert_file, self.key_file) {
                (None, None) => Tls::new(ca)?,
                (Some(cert), Some(key)) => {
                    Tls::mutual(ca, std::fs::read(cert)?, std::fs::read(key)?)?
                }
                _ => return Err(invalid()),
            };
            if let Some(file) = self.token_file {
                let token = std::fs::read_to_string(file)?;
                tls = tls.with_filer_token(token.trim_end_matches(['\r', '\n']))?;
            }
            if let Some(endpoints) = self.volume_endpoints {
                tls = tls.with_volume_endpoints(endpoints)?;
            }
            builder = builder.tls(tls);
        } else if self.key_file.is_some()
            || self.cert_file.is_some()
            || self.token_file.is_some()
            || self.volume_endpoints.is_some()
        {
            return Err(invalid());
        }
        let ttl = Duration::try_from_secs_f64(self.cache_ttl).map_err(|_| invalid())?;
        if (self.cache_bytes == 0) != ttl.is_zero() {
            return Err(invalid());
        }
        builder = builder.cache(self.cache_bytes, ttl);
        if self.watch_metadata {
            builder = builder.watch_metadata();
        }
        builder
            .connect()?
            .into_inner()
            .map_err(|_| std::io::Error::other("new client is shared"))
    }
}
