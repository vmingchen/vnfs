use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::locking::ClientIdentity;

use nfsv41_sys::*;

const CLIENT_LIMIT: usize = 128;
const SESSION_LIMIT: usize = 16;
const SESSION_CACHE_BYTES: u32 = 64 * 1024;
pub const DEFAULT_SLOTS: u32 = 8;
pub const MAX_SLOTS: u32 = 16;
pub const LEASE_SECONDS: u32 = 60;
pub static LEASE: OnceLock<u32> = OnceLock::new();

pub fn lease_seconds() -> u32 {
    LEASE.get().copied().unwrap_or(LEASE_SECONDS)
}
pub const RECORD_BUDGET: u32 = 4 * 1024 * 1024;
const SERVER_NAME: &[u8] = b"vnfs-test-server";

struct Client {
    owner: Vec<u8>,
    verifier: verifier4,
    sessions: HashMap<[u8; 16], Session>,
    create_sequence: u32,
    last_seen: Instant,
}

struct Session {
    limits: [u32; 4],
    back: [u32; 6],
    slots: Vec<Slot>,
}

#[derive(Default)]
struct Slot {
    sequence: Option<u32>,
    in_flight: bool,
    reply: Option<Vec<u8>>,
    request: (bool, Option<u64>),
}

pub enum Admission {
    New {
        client: u64,
        limits: [u32; 4],
        highest_slot: u32,
    },
    Replay(Vec<u8>),
    UncachedReplay {
        client: u64,
        highest_slot: u32,
    },
}

pub struct Sessions {
    boot: u32,
    next_client: u32,
    max_slots: u32,
    clients: HashMap<u64, Client>,
}

impl Sessions {
    pub fn new(max_slots: u32) -> std::io::Result<Self> {
        let mut boot = [0; 4];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut boot)?;
        Ok(Self {
            boot: u32::from_be_bytes(boot),
            next_client: 1,
            max_slots,
            clients: HashMap::new(),
        })
    }

    fn is_expired(client: &Client, now: Instant) -> bool {
        now.saturating_duration_since(client.last_seen)
            >= Duration::from_secs(lease_seconds().into())
            && !client
                .sessions
                .values()
                .any(|session| session.slots.iter().any(|slot| slot.in_flight))
    }

    pub fn expire(&mut self, now: Instant) -> Vec<u64> {
        let mut expired = Vec::new();
        self.clients.retain(|id, client| {
            if !Self::is_expired(client, now) {
                return true;
            }
            expired.push(*id);
            false
        });
        expired
    }

    pub fn exchange(&mut self, owner: &[u8], verifier: verifier4) -> Result<u64, nfsstat4> {
        if let Some((&id, client)) = self
            .clients
            .iter_mut()
            .find(|(_, c)| c.owner == owner && c.verifier == verifier)
        {
            client.last_seen = Instant::now();
            return Ok(id);
        }
        if self.clients.len() >= CLIENT_LIMIT {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let id = (u64::from(self.boot) << 32) | u64::from(self.next_client);
        self.next_client = self
            .next_client
            .checked_add(1)
            .ok_or(nfsstat4_NFS4ERR_RESOURCE)?;
        self.clients.insert(
            id,
            Client {
                owner: owner.into(),
                verifier,
                sessions: HashMap::new(),
                create_sequence: 1,
                last_seen: Instant::now(),
            },
        );
        Ok(id)
    }

    pub fn identity(&self, id: u64) -> ClientIdentity {
        let client = &self.clients[&id];
        ClientIdentity {
            owner: client.owner.clone(),
            verifier: client.verifier.map(|byte| byte.to_ne_bytes()[0]),
        }
    }

    pub fn exchange_result(&self, id: u64) -> EXCHANGE_ID4resok {
        EXCHANGE_ID4resok {
            eir_clientid: id,
            eir_sequenceid: self.clients[&id].create_sequence,
            eir_flags: EXCHGID4_FLAG_USE_NON_PNFS
                | if self.clients[&id].create_sequence != 1 {
                    EXCHGID4_FLAG_CONFIRMED_R
                } else {
                    0
                },
            eir_state_protect: state_protect4_r {
                spr_how: state_protect_how4_SP4_NONE,
                // SAFETY: SP4_NONE has no active union member.
                state_protect4_r_u: unsafe { std::mem::zeroed() },
            },
            eir_server_owner: server_owner4 {
                so_minor_id: u64::from(self.boot),
                so_major_id: server_owner4__bindgen_ty_1 {
                    so_major_id_len: SERVER_NAME.len() as _,
                    so_major_id_val: SERVER_NAME.as_ptr().cast_mut().cast(),
                },
            },
            eir_server_scope: EXCHANGE_ID4resok__bindgen_ty_1 {
                eir_server_scope_len: SERVER_NAME.len() as _,
                eir_server_scope_val: SERVER_NAME.as_ptr().cast_mut().cast(),
            },
            eir_server_impl_id: EXCHANGE_ID4resok__bindgen_ty_2 {
                eir_server_impl_id_len: 0,
                eir_server_impl_id_val: std::ptr::null_mut(),
            },
        }
    }

    pub fn create(
        &mut self,
        args: CREATE_SESSION4args,
    ) -> Result<(CREATE_SESSION4resok, Vec<u64>), nfsstat4> {
        let incoming = self
            .clients
            .get(&args.csa_clientid)
            .ok_or(nfsstat4_NFS4ERR_STALE_CLIENTID)?;
        let mut retired = Vec::new();
        if incoming.create_sequence == 1 && args.csa_sequence == 1 {
            for (&id, client) in &self.clients {
                if id == args.csa_clientid
                    || client.owner != incoming.owner
                    || client.create_sequence == 1
                {
                    continue;
                }
                if client
                    .sessions
                    .values()
                    .any(|session| session.slots.iter().any(|slot| slot.in_flight))
                {
                    return Err(nfsstat4_NFS4ERR_DELAY);
                }
                retired.push(id);
            }
        }
        let client = self
            .clients
            .get_mut(&args.csa_clientid)
            .ok_or(nfsstat4_NFS4ERR_STALE_CLIENTID)?;
        let mut id = [0; 16];
        id[..8].copy_from_slice(&args.csa_clientid.to_be_bytes());
        id[8..].copy_from_slice(&u64::from(args.csa_sequence).to_be_bytes());
        let session = if args.csa_sequence == client.create_sequence.wrapping_sub(1) {
            client
                .sessions
                .get(&id)
                .ok_or(nfsstat4_NFS4ERR_SEQ_MISORDERED)?
        } else {
            if args.csa_sequence != client.create_sequence {
                return Err(nfsstat4_NFS4ERR_SEQ_MISORDERED);
            }
            if client.sessions.len() >= SESSION_LIMIT {
                return Err(nfsstat4_NFS4ERR_RESOURCE);
            }
            let offer = args.csa_fore_chan_attrs;
            if offer.ca_maxrequestsize < 512
                || offer.ca_maxresponsesize < 512
                || offer.ca_maxoperations < 2
                || offer.ca_maxrequests == 0
            {
                return Err(nfsstat4_NFS4ERR_TOOSMALL);
            }
            let back = args.csa_back_chan_attrs;
            let slots = offer.ca_maxrequests.min(self.max_slots);
            let session = Session {
                limits: [
                    offer.ca_maxrequestsize.min(RECORD_BUDGET),
                    offer.ca_maxresponsesize.min(RECORD_BUDGET),
                    offer
                        .ca_maxresponsesize_cached
                        .min(SESSION_CACHE_BYTES / slots)
                        .min(offer.ca_maxresponsesize),
                    offer.ca_maxoperations.min(256),
                ],
                back: [
                    back.ca_headerpadsize,
                    back.ca_maxrequestsize,
                    back.ca_maxresponsesize,
                    back.ca_maxresponsesize_cached,
                    back.ca_maxoperations,
                    back.ca_maxrequests,
                ],
                slots: (0..slots).map(|_| Slot::default()).collect(),
            };
            client.create_sequence = client
                .create_sequence
                .checked_add(1)
                .ok_or(nfsstat4_NFS4ERR_RESOURCE)?;
            client.sessions.entry(id).or_insert(session)
        };
        client.last_seen = Instant::now();
        let limits = session.limits;
        let no_rdma = channel_attrs4__bindgen_ty_1 {
            ca_rdma_ird_len: 0,
            ca_rdma_ird_val: std::ptr::null_mut(),
        };
        let result = CREATE_SESSION4resok {
            csr_sessionid: id.map(|byte| byte as _),
            csr_sequence: args.csa_sequence,
            csr_flags: 0,
            csr_fore_chan_attrs: channel_attrs4 {
                ca_headerpadsize: 0,
                ca_maxrequestsize: limits[0],
                ca_maxresponsesize: limits[1],
                ca_maxresponsesize_cached: limits[2],
                ca_maxoperations: limits[3],
                ca_maxrequests: session.slots.len() as u32,
                ca_rdma_ird: no_rdma,
            },
            csr_back_chan_attrs: channel_attrs4 {
                ca_headerpadsize: session.back[0],
                ca_maxrequestsize: session.back[1],
                ca_maxresponsesize: session.back[2],
                ca_maxresponsesize_cached: session.back[3],
                ca_maxoperations: session.back[4],
                ca_maxrequests: session.back[5],
                ca_rdma_ird: no_rdma,
            },
        };
        for id in &retired {
            self.clients.remove(id);
        }
        Ok((result, retired))
    }

    #[allow(non_upper_case_globals)]
    pub fn bind(
        &self,
        args: BIND_CONN_TO_SESSION4args,
    ) -> Result<BIND_CONN_TO_SESSION4resok, nfsstat4> {
        let id = args.bctsa_sessid.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(id[..8].try_into().unwrap());
        if !self
            .clients
            .get(&client)
            .is_some_and(|client| client.sessions.contains_key(&id))
        {
            return Err(nfsstat4_NFS4ERR_BADSESSION);
        }
        if args.bctsa_use_conn_in_rdma_mode != 0
            || !matches!(
                args.bctsa_dir,
                channel_dir_from_client4_CDFC4_FORE | channel_dir_from_client4_CDFC4_FORE_OR_BOTH
            )
        {
            return Err(nfsstat4_NFS4ERR_NOTSUPP);
        }
        Ok(BIND_CONN_TO_SESSION4resok {
            bctsr_sessid: args.bctsa_sessid,
            bctsr_dir: channel_dir_from_server4_CDFS4_FORE,
            bctsr_use_conn_in_rdma_mode: 0,
        })
    }

    pub fn destroy_session(&mut self, session: sessionid4) -> Result<(), nfsstat4> {
        let session = session.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(session[..8].try_into().unwrap());
        let client = self
            .clients
            .get_mut(&client)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        let state = client
            .sessions
            .get(&session)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        if state.slots.iter().any(|slot| slot.in_flight) {
            return Err(nfsstat4_NFS4ERR_DELAY);
        }
        client.sessions.remove(&session);
        Ok(())
    }

    pub fn destroy_client(&mut self, id: u64, has_opens: bool) -> Result<(), nfsstat4> {
        let client = self
            .clients
            .get(&id)
            .ok_or(nfsstat4_NFS4ERR_STALE_CLIENTID)?;
        if !client.sessions.is_empty() || has_opens {
            return Err(nfsstat4_NFS4ERR_CLIENTID_BUSY);
        }
        self.clients.remove(&id);
        Ok(())
    }

    pub fn sequence(
        &mut self,
        args: SEQUENCE4args,
        request_bytes: u32,
        operations: usize,
        reply_header_bytes: usize,
        request: (bool, Option<u64>),
    ) -> Result<Admission, nfsstat4> {
        let id = args.sa_sessionid.map(|value| value.to_ne_bytes()[0]);
        let client_id = u64::from_be_bytes(id[..8].try_into().unwrap());
        let client = self
            .clients
            .get_mut(&client_id)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        let session = client
            .sessions
            .get_mut(&id)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        let highest_slot = session.slots.len() as u32 - 1;
        let slot = session
            .slots
            .get_mut(args.sa_slotid as usize)
            .ok_or(nfsstat4_NFS4ERR_BADSLOT)?;
        if args.sa_highest_slotid < args.sa_slotid {
            return Err(nfsstat4_NFS4ERR_BAD_HIGH_SLOT);
        }
        if request_bytes > session.limits[0] {
            return Err(nfsstat4_NFS4ERR_REQ_TOO_BIG);
        }
        if operations > session.limits[3] as usize {
            return Err(nfsstat4_NFS4ERR_TOO_MANY_OPS);
        }
        if reply_header_bytes > session.limits[1] as usize {
            return Err(nfsstat4_NFS4ERR_REP_TOO_BIG);
        }
        if args.sa_cachethis != 0 && reply_header_bytes > session.limits[2] as usize {
            return Err(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE);
        }
        if slot.sequence == Some(args.sa_sequenceid) {
            if request != slot.request {
                return Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY);
            }
            if slot.in_flight {
                return Err(nfsstat4_NFS4ERR_DELAY);
            }
            client.last_seen = Instant::now();
            return Ok(match &slot.reply {
                Some(reply) => Admission::Replay(reply.clone()),
                None => Admission::UncachedReplay {
                    client: client_id,
                    highest_slot,
                },
            });
        }
        if slot.in_flight || args.sa_sequenceid != slot.sequence.unwrap_or(0).wrapping_add(1) {
            return Err(nfsstat4_NFS4ERR_SEQ_MISORDERED);
        }
        client.last_seen = Instant::now();
        slot.sequence = Some(args.sa_sequenceid);
        slot.in_flight = true;
        slot.reply = None;
        slot.request = request;
        Ok(Admission::New {
            client: client_id,
            limits: session.limits,
            highest_slot,
        })
    }

    pub fn complete(&mut self, args: SEQUENCE4args, reply: &[u8]) -> bool {
        let session = args.sa_sessionid.map(|byte| byte.to_ne_bytes()[0]);
        let client_id = u64::from_be_bytes(session[..8].try_into().unwrap());
        // An in-flight slot keeps its session and client alive until completion.
        let client = self.clients.get_mut(&client_id).unwrap();
        let session = client.sessions.get_mut(&session).unwrap();
        let slot = &mut session.slots[args.sa_slotid as usize];
        debug_assert!(slot.in_flight && slot.sequence == Some(args.sa_sequenceid));
        slot.in_flight = false;
        client.last_seen = Instant::now();
        if args.sa_cachethis != 0 && reply.len() + 24 <= session.limits[2] as usize {
            slot.reply = Some(reply.to_vec());
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
#[allow(non_upper_case_globals)]
mod tests {
    use super::*;

    fn create_session(sessions: &mut Sessions, slots: u32) -> (u64, CREATE_SESSION4resok) {
        let client = sessions.exchange(b"owner", [0; 8]).unwrap();
        // SAFETY: The generated C arguments contain only scalars, arrays, and
        // raw pointers. Zero represents unused optional fields here.
        let mut create: CREATE_SESSION4args = unsafe { std::mem::zeroed() };
        create.csa_clientid = client;
        create.csa_sequence = 1;
        create.csa_fore_chan_attrs.ca_maxrequestsize = 512;
        create.csa_fore_chan_attrs.ca_maxresponsesize = 1024;
        create.csa_fore_chan_attrs.ca_maxresponsesize_cached = 512;
        create.csa_fore_chan_attrs.ca_maxoperations = 2;
        create.csa_fore_chan_attrs.ca_maxrequests = slots;
        (client, sessions.create(create).unwrap().0)
    }

    #[test]
    fn sequence_bounds_and_replay_preserve_the_accepted_slot() {
        let mut sessions = Sessions::new(DEFAULT_SLOTS).unwrap();
        let (client, created) = create_session(&mut sessions, 1);
        let id = created.csr_sessionid;
        let sequence = SEQUENCE4args {
            sa_sessionid: id,
            sa_sequenceid: 1,
            sa_slotid: 0,
            sa_highest_slotid: 0,
            sa_cachethis: 1,
        };
        let request = (false, Some(42));
        assert!(matches!(
            sessions.sequence(sequence, 513, 2, 100, request),
            Err(nfsstat4_NFS4ERR_REQ_TOO_BIG)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 3, 100, request),
            Err(nfsstat4_NFS4ERR_TOO_MANY_OPS)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 513, request),
            Err(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, request),
            Ok(Admission::New { client: accepted, .. }) if accepted == client
        ));
        assert!(sessions.complete(sequence, b"cached"));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, (false, Some(43))),
            Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, request),
            Ok(Admission::Replay(reply)) if reply == b"cached"
        ));
        assert_eq!(
            sessions.expire(Instant::now() + Duration::from_secs(lease_seconds().into())),
            [client]
        );
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, request),
            Err(nfsstat4_NFS4ERR_BADSESSION)
        ));
    }

    #[test]
    fn busy_slots_preserve_their_session_and_other_slots_admit_work() {
        let mut sessions = Sessions::new(2).unwrap();
        let (client, created) = create_session(&mut sessions, 3);
        assert_eq!(created.csr_fore_chan_attrs.ca_maxrequests, 2);
        let first = SEQUENCE4args {
            sa_sessionid: created.csr_sessionid,
            sa_sequenceid: 1,
            sa_slotid: 0,
            sa_highest_slotid: 1,
            sa_cachethis: 1,
        };
        let second = SEQUENCE4args {
            sa_slotid: 1,
            sa_cachethis: 0,
            ..first
        };
        let request = (false, Some(42));
        assert!(matches!(
            sessions.sequence(first, 512, 2, 100, request),
            Ok(Admission::New {
                highest_slot: 1,
                ..
            })
        ));
        assert!(matches!(
            sessions.sequence(first, 512, 2, 100, request),
            Err(nfsstat4_NFS4ERR_DELAY)
        ));
        assert!(matches!(
            sessions.sequence(
                SEQUENCE4args {
                    sa_slotid: 2,
                    ..first
                },
                512,
                2,
                100,
                request
            ),
            Err(nfsstat4_NFS4ERR_BADSLOT)
        ));
        assert_eq!(
            sessions.destroy_session(first.sa_sessionid),
            Err(nfsstat4_NFS4ERR_DELAY)
        );
        let later = Instant::now() + Duration::from_secs(lease_seconds().into());
        assert!(sessions.expire(later).is_empty());
        assert!(matches!(
            sessions.sequence(second, 512, 2, 100, (false, None)),
            Ok(Admission::New {
                highest_slot: 1,
                ..
            })
        ));
        assert!(!sessions.complete(second, b"uncached"));
        assert!(matches!(
            sessions.sequence(second, 512, 2, 100, (false, None)),
            Ok(Admission::UncachedReplay {
                highest_slot: 1,
                ..
            })
        ));
        assert!(sessions.expire(later).is_empty());
        assert!(sessions.complete(first, b"cached"));
        assert!(matches!(
            sessions.sequence(first, 512, 2, 100, request),
            Ok(Admission::Replay(reply)) if reply == b"cached"
        ));
        assert_eq!(sessions.destroy_session(first.sa_sessionid), Ok(()));
        assert_eq!(sessions.destroy_client(client, false), Ok(()));
    }

    #[test]
    fn sequence_wrap_is_independent_of_a_slots_initial_zero() {
        let mut sessions = Sessions::new(2).unwrap();
        let (_, created) = create_session(&mut sessions, 2);
        let id = created.csr_sessionid;
        let key = id.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(key[..8].try_into().unwrap());
        // Seed the prior accepted sequence to avoid issuing billions of requests.
        sessions
            .clients
            .get_mut(&client)
            .unwrap()
            .sessions
            .get_mut(&key)
            .unwrap()
            .slots[1]
            .sequence = Some(u32::MAX - 1);
        let mut request = SEQUENCE4args {
            sa_sessionid: id,
            sa_sequenceid: u32::MAX,
            sa_slotid: 1,
            sa_highest_slotid: 1,
            sa_cachethis: 1,
        };
        let first = (false, Some(1));
        assert!(matches!(
            sessions.sequence(request, 512, 2, 100, first),
            Ok(Admission::New { .. })
        ));
        assert!(sessions.complete(request, b"max"));

        request.sa_sequenceid = 0;
        let second = (false, Some(2));
        let untouched = SEQUENCE4args {
            sa_slotid: 0,
            ..request
        };
        assert!(matches!(
            sessions.sequence(untouched, 512, 2, 100, second),
            Err(nfsstat4_NFS4ERR_SEQ_MISORDERED)
        ));
        assert!(matches!(
            sessions.sequence(request, 512, 2, 100, second),
            Ok(Admission::New { .. })
        ));
        assert!(sessions.complete(request, b"wrapped"));
        assert!(matches!(
            sessions.sequence(request, 512, 2, 100, second),
            Ok(Admission::Replay(reply)) if reply == b"wrapped"
        ));
        assert!(matches!(
            sessions.sequence(request, 512, 2, 100, first),
            Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY)
        ));
        request.sa_sequenceid = 1;
        assert!(matches!(
            sessions.sequence(request, 512, 2, 100, second),
            Ok(Admission::New { .. })
        ));
        assert!(matches!(
            sessions.sequence(
                SEQUENCE4args {
                    sa_slotid: 0,
                    ..request
                },
                512,
                2,
                100,
                second
            ),
            Ok(Admission::New { .. })
        ));
    }
}
