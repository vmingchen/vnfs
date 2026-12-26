//! Retain clients only for recently used volume servers. Hyper's native idle
//! limit applies separately to each authority and cannot bound their number.
use std::{collections::VecDeque, sync::Mutex};
use tonic::codegen::http::uri::Authority;

const MAX_ORIGINS: usize = 8;

pub(super) struct Origins<T> {
    recent: Mutex<VecDeque<(Authority, T)>>,
    create: Box<dyn Fn() -> T + Send + Sync>,
}

impl<T: Clone> Origins<T> {
    pub(super) fn new(create: impl Fn() -> T + Send + Sync + 'static) -> Self {
        Self {
            recent: Mutex::default(),
            create: Box::new(create),
        }
    }

    pub(super) fn get(&self, authority: &Authority) -> T {
        let mut recent = self.recent.lock().unwrap();
        if let Some(index) = recent.iter().position(|(a, _)| a == authority) {
            let client = recent[index].1.clone();
            if index != 0 {
                let item = recent.remove(index).unwrap();
                recent.push_front(item);
            }
            return client;
        }
        let client = (self.create)();
        // Eviction releases the idle pool. Outstanding responses retain their
        // own references and finish normally. Never hold the lock across I/O.
        let evicted = if recent.len() == MAX_ORIGINS {
            recent.pop_back()
        } else {
            None
        };
        recent.push_front((authority.clone(), client.clone()));
        drop(recent);
        drop(evicted);
        client
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn eviction_releases_only_idle_references_in_lru_order() {
        let clients = Origins::new(|| Arc::new(()));
        let get = |port| clients.get(&format!("localhost:{port}").parse().unwrap());
        let busy = get(1);
        let oldest = get(2);
        for port in 3..=MAX_ORIGINS {
            get(port);
        }
        assert!(Arc::ptr_eq(&busy, &get(1)));
        assert_eq!(Arc::strong_count(&oldest), 2);
        get(MAX_ORIGINS + 1);
        assert_eq!(Arc::strong_count(&oldest), 1);
        assert!(Arc::ptr_eq(&busy, &get(1)));
        assert!(!Arc::ptr_eq(&oldest, &get(2)));
    }
}
