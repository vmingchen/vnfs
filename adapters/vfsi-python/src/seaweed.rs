//! SeaweedFS sessions for the shared vector binding.
use super::*;
use vfsi_seaweedfs::{ReadPolicy, SeaweedFs, Tls};

impl BindingBackend for SeaweedFs {
    fn seaweed_writer(&mut self) -> PyResult<&mut SeaweedFs> {
        Ok(self)
    }
}

#[pyclass(frozen)]
pub(super) struct Snapshot {
    pub pid: u32,
    pub guard: Mutex<Option<vfsi_seaweedfs::WriteSnapshot>>,
}

// One collector per Python filesystem and process. Pool connections and
// replacement sessions share counters without sharing client state.
#[pyclass(frozen)]
pub(super) struct SeaweedMetrics {
    pid: u32,
    metrics: vfsi_seaweedfs::Metrics,
}

impl SeaweedMetrics {
    fn current(&self) -> PyResult<&vfsi_seaweedfs::Metrics> {
        if self.pid != std::process::id() {
            return Err(PyConnectionError::new_err("inherited SeaweedFS metrics"));
        }
        Ok(&self.metrics)
    }
}

#[pymethods]
impl SeaweedMetrics {
    #[new]
    fn new() -> Self {
        Self {
            pid: std::process::id(),
            metrics: Default::default(),
        }
    }

    fn snapshot(&self) -> PyResult<HashMap<&'static str, u64>> {
        let s = self.current()?.snapshot();
        Ok(HashMap::from([
            ("filer", s.filer),
            ("volume", s.volume),
            ("volume_retries", s.volume_retries),
            ("route_refreshes", s.route_refreshes),
            ("filer_failovers", s.filer_failovers),
            ("upload_attempts", s.upload_attempts),
            ("upload_bytes", s.upload_bytes),
            ("upload_errors", s.upload_errors),
            ("discard_attempts", s.discard_attempts),
            ("discard_confirmed", s.discard_confirmed),
            ("publications", s.publications),
            ("publication_conflicts", s.publication_conflicts),
            ("publication_unknown", s.publication_unknown),
            ("publication_refresh_errors", s.publication_refresh_errors),
            ("read_batches", s.read_batches),
            ("read_items", s.read_items),
            ("read_errors", s.read_errors),
            ("read_bytes", s.read_bytes),
            ("read_micros", s.read_micros),
            ("path_hits", s.path_hits),
            ("listing_hits", s.listing_hits),
            ("range_hits", s.range_hits),
            ("manifest_hits", s.manifest_hits),
            ("invalidations", s.invalidations),
            ("watch_gaps", s.watch_gaps),
            ("cache_bytes", s.cache_bytes),
        ]))
    }
}

#[derive(FromPyObject)]
#[pyo3(from_item_all)]
pub(super) struct Options {
    metrics: Py<SeaweedMetrics>,
    writable: bool,
    concurrency: usize,
    max_refreshes: u8,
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
            .metrics(
                self.metrics
                    .get()
                    .current()
                    .map_err(|_| std::io::Error::other("inherited SeaweedFS metrics"))?
                    .clone(),
            )
            .root(self.root)
            .read_policy(ReadPolicy {
                timeout,
                metadata_timeout: timeout,
                concurrency: self.concurrency,
                max_refreshes: self.max_refreshes,
                ..Default::default()
            });
        if self.writable {
            if self.ca_file.is_none()
                || self.cache_bytes != 0
                || self.watch_metadata
                || !self.fallback_filers.is_empty()
            {
                return Err(invalid());
            }
        } else {
            builder = builder.read_only();
        }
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
            if self.writable {
                tls = tls.with_write_access()?;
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
