use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

use nfsv41_sys::*;

const CLIENT_LIMIT: usize = 128;
const SESSION_LIMIT: usize = 16;
pub const LEASE_SECONDS: u32 = 60;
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
    sequence: u32,
    reply: Option<Vec<u8>>,
    request: (bool, Option<u64>),
}

pub enum Admission {
    New { client: u64, limits: [u32; 4] },
    Replay(Vec<u8>),
    UncachedReplay,
}

pub struct Sessions {
    boot: u32,
    next_client: u32,
    clients: HashMap<u64, Client>,
}

impl Sessions {
    pub fn new() -> std::io::Result<Self> {
        let mut boot = [0; 4];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut boot)?;
        Ok(Self {
            boot: u32::from_be_bytes(boot),
            next_client: 1,
            clients: HashMap::new(),
        })
    }

    pub fn expire(&mut self, now: Instant) -> Vec<u64> {
        let lease = Duration::from_secs(LEASE_SECONDS.into());
        let mut expired = Vec::new();
        self.clients.retain(|id, client| {
            if now.saturating_duration_since(client.last_seen) < lease {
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

    pub fn create(&mut self, args: CREATE_SESSION4args) -> Result<CREATE_SESSION4resok, nfsstat4> {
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
            let session = Session {
                limits: [
                    offer.ca_maxrequestsize.min(RECORD_BUDGET),
                    offer.ca_maxresponsesize.min(RECORD_BUDGET),
                    offer
                        .ca_maxresponsesize_cached
                        .min(64 * 1024)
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
                sequence: 0,
                reply: None,
                request: (false, None),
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
        Ok(CREATE_SESSION4resok {
            csr_sessionid: id.map(|byte| byte as _),
            csr_sequence: args.csa_sequence,
            csr_flags: 0,
            csr_fore_chan_attrs: channel_attrs4 {
                ca_headerpadsize: 0,
                ca_maxrequestsize: limits[0],
                ca_maxresponsesize: limits[1],
                ca_maxresponsesize_cached: limits[2],
                ca_maxoperations: limits[3],
                ca_maxrequests: 1,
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
        })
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
        self.clients
            .get_mut(&client)
            .and_then(|client| client.sessions.remove(&session))
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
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
        if args.sa_slotid != 0 {
            return Err(nfsstat4_NFS4ERR_BADSLOT);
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
        if args.sa_sequenceid == session.sequence && session.sequence != 0 {
            if request != session.request {
                return Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY);
            }
            client.last_seen = Instant::now();
            return Ok(match &session.reply {
                Some(reply) => Admission::Replay(reply.clone()),
                None => Admission::UncachedReplay,
            });
        }
        if args.sa_sequenceid != session.sequence.wrapping_add(1) {
            return Err(nfsstat4_NFS4ERR_SEQ_MISORDERED);
        }
        client.last_seen = Instant::now();
        session.sequence = args.sa_sequenceid;
        session.reply = None;
        session.request = request;
        Ok(Admission::New {
            client: client_id,
            limits: session.limits,
        })
    }

    pub fn cache(&mut self, session: sessionid4, body: &[u8], limit: u32) -> bool {
        if body.len() + 24 > limit as usize {
            return false;
        }
        let session = session.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(session[..8].try_into().unwrap());
        self.clients
            .get_mut(&client)
            .unwrap()
            .sessions
            .get_mut(&session)
            .unwrap()
            .reply = Some(body.to_vec());
        true
    }
}

#[cfg(test)]
#[allow(non_upper_case_globals)]
mod tests {
    use super::*;

    #[test]
    fn sequence_bounds_and_replay_preserve_the_accepted_slot() {
        let mut sessions = Sessions::new().unwrap();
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
        create.csa_fore_chan_attrs.ca_maxrequests = 1;
        let id = sessions.create(create).unwrap().csr_sessionid;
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
        assert!(sessions.cache(id, b"cached", 512));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, (false, Some(43))),
            Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, request),
            Ok(Admission::Replay(reply)) if reply == b"cached"
        ));
        assert_eq!(
            sessions.expire(Instant::now() + Duration::from_secs(LEASE_SECONDS.into())),
            [client]
        );
        assert!(matches!(
            sessions.sequence(sequence, 512, 2, 100, request),
            Err(nfsstat4_NFS4ERR_BADSESSION)
        ));
    }
}
