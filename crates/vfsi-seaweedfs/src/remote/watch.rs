//! Optional best-effort invalidation for read-only connections.
use super::*;
use std::hash::{BuildHasher, RandomState};
use tokio::sync::watch;

type Stream = tonic::Streaming<pb::SubscribeMetadataResponse>;
const SILENCE: Duration = Duration::from_secs(20);

pub(crate) struct Watch {
    state: watch::Receiver<bool>,
    config: (usize, Duration),
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Watch {
    // Some(None) signals a gap. Multiple events before the next operation
    // coalesce into one reset, even if a disconnect and reconnect both occur.
    pub(crate) fn poll(&mut self) -> Option<Option<Cache>> {
        match self.state.has_changed() {
            Ok(false) => None,
            Err(_) => Some(None),
            Ok(true) => Some(
                (*self.state.borrow_and_update()).then(|| Cache::new(self.config.0, self.config.1)),
            ),
        }
    }
}

async fn message(stream: &mut Stream) -> IoResult<pb::SubscribeMetadataResponse> {
    tokio::time::timeout(SILENCE, stream.message())
        .await
        .map_err(|_| ErrorKind::TimedOut)?
        .map_err(status)?
        .ok_or_else(|| ErrorKind::UnexpectedEof.into())
}

impl Remote {
    async fn subscribe(&self, root: &str) -> IoResult<Stream> {
        self.with_filer(|mut peer| async move {
            // Anchor on the serving filer's clock before allowing cache fills.
            let since_ns = filer_response(peer.ping(pb::PingRequest::default()))
                .await?
                .start_time_ns;
            if since_ns <= 0 {
                return Err(ErrorKind::Unsupported.into());
            }
            let mut stream =
                filer_response(peer.subscribe_metadata(pb::SubscribeMetadataRequest {
                    path_prefix: root.into(),
                    client_name: "vfsi".into(),
                    // Zero never registers. A fresh ID with the minimum epoch
                    // cannot displace another subscriber on collision.
                    client_id: ((RandomState::new().hash_one(since_ns) % i32::MAX as u64) + 1)
                        as i32,
                    client_epoch: i64::MIN,
                    since_ns,
                    client_supports_idle_heartbeat: true,
                    ..Default::default()
                }))
                .await?;
            // Headers alone may precede a terminal permission error.
            message(&mut stream).await?;
            Ok(stream)
        })
        .await
    }

    pub(crate) async fn watch(&self, root: String, config: (usize, Duration)) -> IoResult<Watch> {
        let mut stream = self.subscribe(&root).await?;
        let remote = self.clone();
        let (sender, state) = watch::channel(true);
        let task = tokio::spawn(async move {
            loop {
                while let Ok(event) = message(&mut stream).await {
                    // Empty heartbeats contain only timestamps. Do not assume
                    // event timestamps form a gap-free numerical sequence.
                    if event.event_notification.is_some()
                        || !event.events.is_empty()
                        || !event.log_file_refs.is_empty()
                        || !event.directory.is_empty()
                    {
                        metrics::count(&remote.metrics, |c| &c.invalidations);
                        sender.send_replace(true);
                    }
                }
                metrics::count(&remote.metrics, |c| &c.watch_gaps);
                sender.send_replace(false);
                drop(stream);
                let mut delay = Duration::from_millis(250);
                loop {
                    tokio::time::sleep(delay).await;
                    if let Ok(next) = remote.subscribe(&root).await {
                        stream = next;
                        sender.send_replace(true);
                        break;
                    }
                    delay = (delay * 2).min(Duration::from_secs(10));
                }
            }
        });
        Ok(Watch {
            state,
            config,
            task,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_requires_a_read_only_cache() {
        for builder in [
            crate::SeaweedFs::builder("invalid").read_only(),
            crate::SeaweedFs::builder("invalid").cache(1024, SILENCE),
            crate::SeaweedFs::builder("invalid")
                .read_only()
                .cache(0, SILENCE),
        ] {
            let error = builder.watch_metadata().connect().err().unwrap();
            assert!(error.to_string().contains("watch_metadata"));
        }
    }

    #[test]
    fn events_coalesce_and_a_closed_worker_disables_caching() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let (sender, state) = watch::channel(true);
                let mut watch = Watch {
                    state,
                    config: (1024, SILENCE),
                    task: tokio::spawn(std::future::pending()),
                };
                assert!(watch.poll().is_none());
                sender.send_replace(true);
                sender.send_replace(true);
                assert!(matches!(watch.poll(), Some(Some(_))));
                assert!(watch.poll().is_none());
                sender.send_replace(false);
                assert!(matches!(watch.poll(), Some(None)));
                sender.send_replace(true);
                drop(sender);
                assert!(matches!(watch.poll(), Some(None)));
            });
    }
}
