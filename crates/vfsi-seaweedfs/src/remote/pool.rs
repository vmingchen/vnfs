//! Read-only failover across filers backed by one metadata store.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) type Filer =
    SeaweedFilerClient<tonic::codegen::InterceptedService<Channel, tls::FilerAuth>>;

pub(super) struct Pool {
    peers: Vec<Filer>,
    preferred: AtomicUsize,
    config: pb::GetFilerConfigurationResponse,
}

fn verify(
    base: &pb::GetFilerConfigurationResponse,
    other: &pb::GetFilerConfigurationResponse,
) -> IoResult<()> {
    // Stock filers can omit ClusterId. Signature identifies the shared
    // store (also used by SeaweedFS to distinguish replicating peers).
    let mut a = base.masters.clone();
    let mut b = other.masters.clone();
    a.sort_unstable();
    b.sort_unstable();
    if base.signature == 0
        || base.signature != other.signature
        || base.cluster_id != other.cluster_id
        || a.is_empty()
        || a != b
        || base.filer_group != other.filer_group
        || base.dir_buckets != other.dir_buckets
        || base.cipher != other.cipher
        || base.digest != other.digest
        || base.collection != other.collection
    {
        return Err(IoError::new(
            ErrorKind::InvalidData,
            "filer configuration does not match the shared store",
        ));
    }
    Ok(())
}

pub(super) fn transient(error: &IoError) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
    )
}

impl Remote {
    pub async fn connect(
        address: String,
        read_only: bool,
        fallbacks: Vec<String>,
        policy: ReadPolicy,
        tls: Option<&Tls>,
        metrics: Option<&Metrics>,
    ) -> IoResult<Self> {
        if tls.is_some_and(|t| !t.writes || t.allowed.as_ref().is_none_or(|a| a.is_empty()))
            && !read_only
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "TLS requires read_only or explicit write access",
            ));
        }
        if fallbacks.len() > 7 || (!fallbacks.is_empty() && !read_only) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "up to seven fallback filers are supported on read-only connections",
            ));
        }
        if !valid_endpoint(&address) || !fallbacks.iter().all(|s| valid_endpoint(s)) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "expected filer host:port",
            ));
        }
        let mut endpoints = std::collections::HashSet::from([address.as_str()]);
        if !fallbacks.iter().all(|s| endpoints.insert(s.as_str())) {
            return Err(IoError::new(ErrorKind::InvalidInput, "duplicate filer"));
        }
        let (mut remote, config) = tokio::time::timeout(
            policy.metadata_timeout,
            Self::single(&address, read_only, policy, tls, metrics),
        )
        .await
        .map_err(|_| ErrorKind::TimedOut)??;
        if !fallbacks.is_empty() {
            let mut peers = vec![remote.filer.clone()];
            for endpoint in fallbacks {
                let (peer, other) = tokio::time::timeout(
                    policy.metadata_timeout,
                    Self::single(&endpoint, true, policy, tls, metrics),
                )
                .await
                .map_err(|_| ErrorKind::TimedOut)??;
                verify(&config, &other)?;
                peers.push(peer.filer);
            }
            remote.pool = Some(Arc::new(Pool {
                peers,
                config,
                preferred: AtomicUsize::new(0),
            }));
        }
        Ok(remote)
    }

    pub(super) async fn with_filer<T, F: Future<Output = IoResult<T>>>(
        &self,
        op: impl Fn(Filer) -> F,
    ) -> IoResult<T> {
        self.with_filer_until(Instant::now() + self.policy.metadata_timeout, op)
            .await
    }

    pub(super) async fn with_filer_until<T, F: Future<Output = IoResult<T>>>(
        &self,
        deadline: Instant,
        op: impl Fn(Filer) -> F,
    ) -> IoResult<T> {
        let available = deadline
            .saturating_duration_since(Instant::now())
            .min(self.policy.metadata_timeout);
        tokio::time::timeout(available, self.try_filers(available, op))
            .await
            .map_err(|_| ErrorKind::TimedOut)?
    }

    async fn try_filers<T, F: Future<Output = IoResult<T>>>(
        &self,
        available: Duration,
        op: impl Fn(Filer) -> F,
    ) -> IoResult<T> {
        let Some(pool) = &self.pool else {
            return op(self.filer.clone()).await;
        };
        let first = pool.preferred.load(Ordering::Relaxed);
        let mut last = None;
        for offset in 0..pool.peers.len() {
            let index = (first + offset) % pool.peers.len();
            let mut peer = pool.peers[index].clone();
            // Leave time for failover inside a manifest expansion deadline.
            let attempt = available / (pool.peers.len() as u32 + 1);
            let result = tokio::time::timeout(attempt, async {
                if offset > 0 {
                    let config = filer_response(
                        peer.get_filer_configuration(pb::GetFilerConfigurationRequest {}),
                    )
                    .await
                    .map_err(batch_error)?;
                    verify(&pool.config, &config)?;
                }
                op(peer).await
            })
            .await
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()));
            match result {
                Err(e) if transient(&e) => last = Some(e),
                other => {
                    if offset > 0 && other.is_ok() {
                        metrics::count(&self.metrics, |c| &c.filer_failovers);
                        pool.preferred.store(index, Ordering::Relaxed);
                    }
                    return other;
                }
            }
        }
        Err(last.unwrap_or_else(|| ErrorKind::NotConnected.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_deadline_bounds_stalled_setup() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let now = std::time::Instant::now();
        let err = SeaweedFs::builder(listener.local_addr().unwrap().to_string())
            .read_only()
            .read_policy(ReadPolicy {
                metadata_timeout: Duration::from_millis(100),
                ..Default::default()
            })
            .connect()
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(now.elapsed() < Duration::from_secs(3));
    }
    #[test]
    #[ignore = "requires a live disposable filer"]
    fn live_refresh_reserves_time_for_backup() -> IoResult<()> {
        let addr = std::env::var("VFSI_SEAWEEDFS").unwrap();
        let admin = SeaweedFs::connect(addr.clone())?;
        let file = format!("/vfsi-refresh-stall-{}", std::process::id());
        admin.write(&file, b"abc")?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        Driver::new()?.run(async {
            let (mut remote, config) =
                Remote::single(&addr, true, ReadPolicy::default(), None, None).await?;
            let mut obj = remote.object(&file).await?;
            obj.routes = Default::default();
            let stalled = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))
                .unwrap()
                .connect_lazy();
            remote.pool = Some(Arc::new(Pool {
                config,
                preferred: AtomicUsize::new(0),
                peers: vec![
                    SeaweedFilerClient::with_interceptor(stalled, tls::FilerAuth::default()),
                    remote.filer.clone(),
                ],
            }));
            remote.policy.timeout = Duration::from_secs(2);
            assert_eq!(remote.read(&obj, 0, 3).await?, b"abc");
            assert_eq!(remote.pool.unwrap().preferred.load(Ordering::Relaxed), 1);
            Ok(())
        })?;
        admin.remove(&file)?;
        Ok(())
    }

    #[test]
    fn application_errors_are_terminal() {
        for error in [
            tonic::Status::cancelled("cancelled"),
            tonic::Status::unknown("transport error"),
            tonic::Status::permission_denied("denied"),
            tonic::Status::not_found("gone"),
        ] {
            assert!(!transient(&status(error)));
        }
    }
    #[test]
    fn require_one_store_and_matching_cluster() {
        let mut a = pb::GetFilerConfigurationResponse {
            masters: vec!["a".into(), "b".into()],
            signature: 7,
            ..Default::default()
        };
        let mut b = a.clone();
        b.masters.reverse();
        verify(&a, &b).unwrap();
        b.signature = 8;
        assert!(verify(&a, &b).is_err());
        b.signature = 7;
        b.cluster_id = "other".into();
        assert!(verify(&a, &b).is_err());
        a.signature = 0;
        assert!(verify(&a, &a).is_err());
    }
}
