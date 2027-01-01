use std::collections::HashMap;
use std::io::Result as IoResult;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::callback::{Backchannels, CallbackDelivery, Channel, Rebind, Route};
use crate::legacy_callback;
use crate::locking::ClientIdentity;

use nfsv41_sys::*;

const CLIENT_LIMIT: usize = 128;
const SESSION_LIMIT: usize = 16;
const SESSION_CACHE_BYTES: u32 = 64 * 1024;
const LARGE_SESSION_SLOT_CACHE_BYTES: u32 = 4096;
const REPLAY_CACHE_BYTES: usize = CLIENT_LIMIT * SESSION_LIMIT * SESSION_CACHE_BYTES as usize;
pub const DEFAULT_SLOTS: u32 = 64;
pub const MAX_SLOTS: u32 = 1024;
pub const LEASE_SECONDS: u32 = 60;
pub static LEASE: OnceLock<u32> = OnceLock::new();

pub fn lease_seconds() -> u32 {
    LEASE.get().copied().unwrap_or(LEASE_SECONDS)
}
pub const RECORD_BUDGET: u32 = 4 * 1024 * 1024;
pub const MAX_IO: u32 = RECORD_BUDGET - 4096;

#[derive(PartialEq, Eq)]
pub enum Principal {
    Anonymous,
    Unix {
        uid: libc::uid_t,
        gid: libc::gid_t,
    },
    #[cfg(feature = "rpcsec-gss")]
    Gss(Vec<u8>),
}

struct Client {
    principal: Principal,
    owner: Vec<u8>,
    verifier: verifier4,
    sessions: HashMap<[u8; 16], Session>,
    shared: Arc<ClientState>,
    create_sequence: u32,
    session_serial: u64,
    last_created: Option<CreateReply>,
}

pub struct ClientState {
    pub backchannels: Backchannels,
    last_seen: Mutex<Instant>,
}

impl ClientState {
    fn new() -> Self {
        Self {
            backchannels: Backchannels::default(),
            last_seen: Mutex::new(Instant::now()),
        }
    }

    pub fn renew(&self) {
        let mut last_seen = self.last_seen.lock().unwrap();
        *last_seen = Instant::now();
    }

    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(*self.last_seen.lock().unwrap())
            >= Duration::from_secs(lease_seconds().into())
    }
}

impl Client {
    fn in_flight(&self) -> bool {
        self.sessions
            .values()
            .any(|session| session.slots.iter().any(|slot| slot.in_flight))
    }
}

#[derive(Clone, Copy)]
struct CreateReply {
    id: sessionid4,
    sequence: u32,
    flags: u32,
    fore: [u32; 6],
    back: [u32; 6],
}

impl CreateReply {
    fn wire(self) -> CREATE_SESSION4resok {
        let channel = |[pad, request, response, cached, ops, slots]: [u32; 6]| channel_attrs4 {
            ca_headerpadsize: pad,
            ca_maxrequestsize: request,
            ca_maxresponsesize: response,
            ca_maxresponsesize_cached: cached,
            ca_maxoperations: ops,
            ca_maxrequests: slots,
            ca_rdma_ird: channel_attrs4__bindgen_ty_1 {
                ca_rdma_ird_len: 0,
                ca_rdma_ird_val: std::ptr::null_mut(),
            },
        };
        CREATE_SESSION4resok {
            csr_sessionid: self.id,
            csr_sequence: self.sequence,
            csr_flags: self.flags,
            csr_fore_chan_attrs: channel(self.fore),
            csr_back_chan_attrs: channel(self.back),
        }
    }
}

#[derive(PartialEq, Eq)]
pub struct LegacyRegistration {
    pub identity: ClientIdentity,
    pub principal: Principal,
    pub peer: Option<std::net::IpAddr>,
    pub endpoint: Option<legacy_callback::Endpoint>,
    pub address: [Vec<u8>; 2],
}

pub enum SetClientIdError {
    Status(nfsstat4),
    InUse([Vec<u8>; 2]),
}

struct LegacyClient {
    registration: LegacyRegistration,
    owners: crate::legacy::Owners,
    confirmed_address: Option<[Vec<u8>; 2]>,
    confirm: u64,
    callback: Arc<legacy_callback::Channel>,
    last_seen: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Connection {
    fd: RawFd,
    cookie: u64,
}

impl Connection {
    pub fn new(fd: RawFd) -> IoResult<Self> {
        let mut cookie = 0u64;
        let mut len = size_of::<u64>() as libc::socklen_t;
        // SAFETY: The length and socket cookie point to initialized writable
        // storage. SO_COOKIE returns a stable identifier for this Linux socket,
        // including when the transport later releases and reuses its fd.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_COOKIE,
                (&raw mut cookie).cast(),
                &raw mut len,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, cookie })
    }

    fn alive(self) -> bool {
        Self::new(self.fd).is_ok_and(|current| current == self)
    }
}

struct Session {
    callback_capacity: bool,
    limits: [u32; 4],
    connections: Vec<Connection>,
    slots: Vec<Slot>,
}

#[derive(Default)]
struct Slot {
    sequence: Option<u32>,
    in_flight: bool,
    reply: Option<Vec<u8>>,
    uncached_error: Option<(nfs_opnum4, nfsstat4)>,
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
        error: Option<(nfs_opnum4, nfsstat4)>,
    },
}

pub struct Sessions {
    boot: u32,
    server_name: String,
    next_client: u32,
    next_confirmation: u32,
    max_slots: u32,
    pub max_client_ids: u32,
    clients: HashMap<u64, Client>,
    legacy_clients: HashMap<u64, LegacyClient>,
}

impl Sessions {
    pub fn new(max_slots: u32, address: SocketAddr) -> IoResult<Self> {
        let mut boot = [0; 4];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut boot)?;
        Ok(Self {
            boot: u32::from_be_bytes(boot),
            server_name: format!("vnfs-test-server@{address}"),
            next_client: 1,
            next_confirmation: 1,
            max_slots,
            max_client_ids: 0,
            clients: HashMap::new(),
            legacy_clients: HashMap::new(),
        })
    }

    fn is_expired(client: &Client, now: Instant) -> bool {
        client.shared.expired(now) && !client.in_flight()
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
        self.legacy_clients.retain(|id, client| {
            let elapsed = now.saturating_duration_since(client.last_seen);
            if elapsed < Duration::from_secs(lease_seconds().into()) {
                return true;
            }
            expired.push(*id);
            false
        });
        expired
    }

    fn check_client_registrations(&self, retiring_confirmed: bool) -> Result<(), nfsstat4> {
        if self.max_client_ids != 0 {
            let confirmed = self
                .clients
                .values()
                .filter(|c| c.last_created.is_some())
                .count()
                + self
                    .legacy_clients
                    .values()
                    .filter(|c| c.confirmed_address.is_some())
                    .count();
            // Ganesha checks confirmed IDs at registration and admits at equality.
            if confirmed - usize::from(retiring_confirmed) > self.max_client_ids as usize {
                return Err(nfsstat4_NFS4ERR_RESOURCE);
            }
        }
        Ok(())
    }

    fn next_client_id(&mut self, replacing: usize) -> Result<u64, nfsstat4> {
        if self.clients.len() + self.legacy_clients.len() - replacing >= CLIENT_LIMIT {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let id = (u64::from(self.boot) << 32) | u64::from(self.next_client);
        self.next_client = self
            .next_client
            .checked_add(1)
            .ok_or(nfsstat4_NFS4ERR_RESOURCE)?;
        Ok(id)
    }

    pub fn set_client_id(
        &mut self,
        registration: LegacyRegistration,
        has_state: impl Fn(u64) -> bool,
    ) -> Result<(u64, u64), SetClientIdError> {
        let mut confirmed = None;
        let mut pending = None;
        for (&id, client) in &self.legacy_clients {
            if client.registration.identity.owner != registration.identity.owner {
                continue;
            }
            if let Some(address) = &client.confirmed_address {
                if client.registration.principal != registration.principal
                    || client.registration.peer != registration.peer
                {
                    if has_state(id) {
                        return Err(SetClientIdError::InUse(address.clone()));
                    }
                } else if client.registration.identity == registration.identity {
                    confirmed = Some(id);
                }
            } else {
                pending = Some(id);
            }
        }
        self.check_client_registrations(false)
            .map_err(SetClientIdError::Status)?;
        if let Some(id) = confirmed.or(pending)
            && let Some(client) = self.legacy_clients.get_mut(&id)
            && client.registration == registration
        {
            client.last_seen = Instant::now();
            return Ok((id, client.confirm));
        }

        let confirm = (u64::from(self.boot) << 32) | u64::from(self.next_confirmation);
        let next = self
            .next_confirmation
            .checked_add(1)
            .ok_or(SetClientIdError::Status(nfsstat4_NFS4ERR_RESOURCE))?;
        let id = match confirmed {
            Some(id) => id,
            None => self
                .next_client_id(usize::from(pending.is_some()))
                .map_err(SetClientIdError::Status)?,
        };
        self.next_confirmation = next;
        if let Some(pending) = pending {
            self.legacy_clients.remove(&pending);
        }
        if let Some(client) = self.legacy_clients.get_mut(&id) {
            client.confirm = confirm;
            client.registration = registration;
            client.last_seen = Instant::now();
        } else {
            self.legacy_clients.insert(
                id,
                LegacyClient {
                    registration,
                    owners: crate::legacy::Owners::default(),
                    confirmed_address: None,
                    confirm,
                    callback: Arc::new(legacy_callback::Channel::default()),
                    last_seen: Instant::now(),
                },
            );
        }
        Ok((id, confirm))
    }

    pub fn confirm_legacy_client(
        &mut self,
        id: u64,
        verifier: [u8; 8],
        principal: &Principal,
        peer: Option<std::net::IpAddr>,
    ) -> Result<(ClientIdentity, Vec<u64>), nfsstat4> {
        let client = self
            .legacy_clients
            .get_mut(&id)
            .ok_or(nfsstat4_NFS4ERR_STALE_CLIENTID)?;
        if verifier != client.confirm.to_be_bytes() {
            return Err(nfsstat4_NFS4ERR_STALE_CLIENTID);
        }
        if principal != &client.registration.principal || peer != client.registration.peer {
            return Err(nfsstat4_NFS4ERR_CLID_INUSE);
        }
        client.last_seen = Instant::now();
        client.callback.update(client.registration.endpoint);
        let identity = client.registration.identity.clone();
        if client
            .confirmed_address
            .replace(client.registration.address.clone())
            .is_some()
        {
            return Ok((identity, Vec::new()));
        }
        let mut retired = Vec::new();
        self.legacy_clients.retain(|&other, client| {
            if other == id || client.registration.identity.owner != identity.owner {
                return true;
            }
            retired.push(other);
            false
        });
        Ok((identity, retired))
    }

    pub fn legacy_callback(&self, id: u64) -> Option<Arc<legacy_callback::Channel>> {
        self.legacy_clients
            .get(&id)
            .filter(|c| c.confirmed_address.is_some())
            .map(|c| Arc::clone(&c.callback))
    }

    pub fn legacy_owners(&mut self, id: u64) -> Result<&mut crate::legacy::Owners, nfsstat4> {
        self.legacy_clients
            .get_mut(&id)
            .filter(|client| client.confirmed_address.is_some())
            .map(|client| &mut client.owners)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)
    }

    pub fn renew_legacy_client(&mut self, id: u64) -> Result<(), nfsstat4> {
        let missing = if id >> 32 == u64::from(self.boot) {
            nfsstat4_NFS4ERR_EXPIRED
        } else {
            nfsstat4_NFS4ERR_STALE_CLIENTID
        };
        let client = self
            .legacy_clients
            .get_mut(&id)
            .filter(|c| c.confirmed_address.is_some())
            .ok_or(missing)?;
        client.last_seen = Instant::now();
        Ok(())
    }

    pub fn exchange(
        &mut self,
        owner: &[u8],
        verifier: verifier4,
        principal: Principal,
        has_state: impl Fn(u64) -> bool,
    ) -> Result<(u64, Option<u64>), nfsstat4> {
        let mut pending = None;
        let mut retired = None;
        for (&id, client) in self.clients.iter_mut().filter(|(_, c)| c.owner == owner) {
            if client.last_created.is_none() {
                pending = Some(id);
            } else if client.principal == principal {
                if client.verifier == verifier {
                    client.shared.renew();
                    return Ok((id, None));
                }
            } else {
                if has_state(id) {
                    return Err(nfsstat4_NFS4ERR_CLID_INUSE);
                }
                if client.in_flight() {
                    return Err(nfsstat4_NFS4ERR_DELAY);
                }
                retired = Some(id);
            }
        }
        self.check_client_registrations(retired.is_some())?;
        let id =
            self.next_client_id(usize::from(pending.is_some()) + usize::from(retired.is_some()))?;
        for id in pending.into_iter().chain(retired) {
            self.clients.remove(&id);
        }
        self.clients.insert(
            id,
            Client {
                principal,
                owner: owner.into(),
                verifier,
                sessions: HashMap::new(),
                shared: Arc::new(ClientState::new()),
                create_sequence: 1,
                session_serial: 0,
                last_created: None,
            },
        );
        Ok((id, retired))
    }

    pub fn update_confirmed(
        &self,
        owner: &[u8],
        verifier: verifier4,
        principal: &Principal,
    ) -> Result<u64, nfsstat4> {
        let (&id, client) = self
            .clients
            .iter()
            .find(|(_, client)| client.owner == owner && client.last_created.is_some())
            .ok_or(nfsstat4_NFS4ERR_NOENT)?;
        if client.verifier != verifier {
            return Err(nfsstat4_NFS4ERR_NOT_SAME);
        }
        if &client.principal != principal {
            return Err(nfsstat4_NFS4ERR_PERM);
        }
        Ok(id)
    }

    pub fn identity(&self, id: u64) -> ClientIdentity {
        let client = &self.clients[&id];
        ClientIdentity {
            owner: client.owner.clone(),
            verifier: client.verifier.map(|byte| byte.to_ne_bytes()[0]),
            legacy: false,
        }
    }

    pub fn exchange_result(&self, id: u64, referrals: bool) -> EXCHANGE_ID4resok {
        let client = &self.clients[&id];
        let mut flags = if crate::pnfs::DEVICE.get().is_some() {
            EXCHGID4_FLAG_USE_PNFS_MDS | EXCHGID4_FLAG_USE_PNFS_DS
        } else {
            EXCHGID4_FLAG_USE_NON_PNFS
        };
        if client.last_created.is_some() {
            flags |= EXCHGID4_FLAG_CONFIRMED_R;
        }
        if referrals {
            flags |= EXCHGID4_FLAG_SUPP_MOVED_REFER;
        }
        EXCHANGE_ID4resok {
            eir_clientid: id,
            eir_sequenceid: client.create_sequence,
            eir_flags: flags,
            eir_state_protect: state_protect4_r {
                spr_how: state_protect_how4_SP4_NONE,
                // SAFETY: SP4_NONE has no active union member.
                state_protect4_r_u: unsafe { std::mem::zeroed() },
            },
            eir_server_owner: server_owner4 {
                so_minor_id: 0,
                so_major_id: server_owner4__bindgen_ty_1 {
                    so_major_id_len: self.server_name.len() as _,
                    so_major_id_val: self.server_name.as_ptr().cast_mut().cast(),
                },
            },
            eir_server_scope: EXCHANGE_ID4resok__bindgen_ty_1 {
                eir_server_scope_len: self.server_name.len() as _,
                eir_server_scope_val: self.server_name.as_ptr().cast_mut().cast(),
            },
            eir_server_impl_id: EXCHANGE_ID4resok__bindgen_ty_2 {
                eir_server_impl_id_len: 0,
                eir_server_impl_id_val: std::ptr::null_mut(),
            },
        }
    }

    pub fn cached_creation(&self, args: CREATE_SESSION4args) -> bool {
        self.clients
            .get(&args.csa_clientid)
            .and_then(|client| client.last_created)
            .is_some_and(|reply| reply.sequence == args.csa_sequence)
    }

    pub fn create(
        &mut self,
        args: CREATE_SESSION4args,
        connection: Option<Connection>,
        principal: &Principal,
        callback: impl FnOnce(sessionid4, Weak<ClientState>) -> Option<Arc<Channel>>,
    ) -> Result<(CREATE_SESSION4resok, Vec<u64>), nfsstat4> {
        let incoming = self
            .clients
            .get(&args.csa_clientid)
            .ok_or(nfsstat4_NFS4ERR_STALE_CLIENTID)?;
        if let Some(reply) = incoming
            .last_created
            .filter(|reply| reply.sequence == args.csa_sequence)
        {
            incoming.shared.renew();
            return Ok((reply.wire(), Vec::new()));
        }
        if args.csa_sequence != incoming.create_sequence {
            return Err(nfsstat4_NFS4ERR_SEQ_MISORDERED);
        }
        if &incoming.principal != principal {
            return Err(nfsstat4_NFS4ERR_CLID_INUSE);
        }
        let mut retired = Vec::new();
        if incoming.last_created.is_none() {
            for (&id, client) in &self.clients {
                if client.owner != incoming.owner || client.last_created.is_none() {
                    continue;
                }
                if client.in_flight() {
                    return Err(nfsstat4_NFS4ERR_DELAY);
                }
                retired.push(id);
            }
        }
        if incoming.sessions.len() >= SESSION_LIMIT {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        const REQUEST_FLAGS: u32 = CREATE_SESSION4_FLAG_PERSIST
            | CREATE_SESSION4_FLAG_CONN_BACK_CHAN
            | CREATE_SESSION4_FLAG_CONN_RDMA;
        if args.csa_flags & !REQUEST_FLAGS != 0 {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        let offer = args.csa_fore_chan_attrs;
        let back = args.csa_back_chan_attrs;
        for channel in [offer, back] {
            if channel.ca_maxrequestsize < 256
                || channel.ca_maxresponsesize < 256
                || channel.ca_maxoperations < 2
                || channel.ca_maxrequests == 0
            {
                return Err(nfsstat4_NFS4ERR_TOOSMALL);
            }
        }
        let serial = incoming
            .session_serial
            .checked_add(1)
            .ok_or(nfsstat4_NFS4ERR_RESOURCE)?;
        let mut id = [0; 16];
        id[..8].copy_from_slice(&args.csa_clientid.to_be_bytes());
        id[8..].copy_from_slice(&serial.to_be_bytes());
        // A grouped read can retain OPEN state. Bound the total per-session
        // reservation while allowing its data to be replayed with that state.
        let grouped = crate::PROTOCOL.get().is_some_and(|p| p.try_group);
        let slots =
            offer
                .ca_maxrequests
                .min(self.max_slots)
                .min(if grouped { 4 } else { u32::MAX });
        let cache = if grouped {
            1024 * 1024
        } else {
            (SESSION_CACHE_BYTES / slots).max(LARGE_SESSION_SLOT_CACHE_BYTES)
        };
        let limits = [
            offer.ca_maxrequestsize.min(RECORD_BUDGET),
            offer.ca_maxresponsesize.min(RECORD_BUDGET),
            offer
                .ca_maxresponsesize_cached
                .min(cache)
                .min(offer.ca_maxresponsesize),
            offer.ca_maxoperations.min(256),
        ];
        // Reserve the advertised bytes for every slot so replies can remain
        // replayable until the client advances the slot or destroys the session.
        let reserved: usize = self
            .clients
            .iter()
            .filter(|(id, _)| !retired.contains(id))
            .flat_map(|(_, client)| client.sessions.values())
            .map(|session| session.slots.len() * session.limits[2] as usize)
            .sum();
        if reserved + slots as usize * limits[2] as usize > REPLAY_CACHE_BYTES {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let client = self.clients.get_mut(&args.csa_clientid).unwrap();
        let callback = callback(id.map(|byte| byte as _), Arc::downgrade(&client.shared));
        let reply = CreateReply {
            id: id.map(|byte| byte as _),
            sequence: args.csa_sequence,
            flags: if callback.as_ref().is_some_and(|channel| channel.usable()) {
                CREATE_SESSION4_FLAG_CONN_BACK_CHAN
            } else {
                0
            },
            fore: [0, limits[0], limits[1], limits[2], limits[3], slots],
            back: [
                back.ca_headerpadsize,
                back.ca_maxrequestsize,
                back.ca_maxresponsesize,
                back.ca_maxresponsesize_cached,
                back.ca_maxoperations,
                if callback.is_some() {
                    1
                } else {
                    back.ca_maxrequests
                },
            ],
        };
        if let Some(callback) = callback {
            client
                .shared
                .backchannels
                .lock()
                .unwrap()
                .insert(reply.id, callback);
        }
        let session = Session {
            callback_capacity: back.ca_maxrequestsize >= 512 && back.ca_maxresponsesize >= 512,
            limits,
            connections: connection.into_iter().collect(),
            slots: (0..slots).map(|_| Slot::default()).collect(),
        };
        client.sessions.insert(id, session);
        client.last_created = Some(reply);
        client.session_serial = serial;
        client.create_sequence = args.csa_sequence.wrapping_add(1);
        client.shared.renew();
        for id in &retired {
            self.clients.remove(id);
        }
        Ok((reply.wire(), retired))
    }

    // SAFETY: The request owns the decoded security parameters during the call.
    pub unsafe fn backchannel_ctl(
        &self,
        session: sessionid4,
        minor: u32,
        args: BACKCHANNEL_CTL4args,
    ) -> Result<(), nfsstat4> {
        let id = session.map(|byte| byte.to_ne_bytes()[0]);
        let client_id = u64::from_be_bytes(id[..8].try_into().unwrap());
        let client = self
            .clients
            .get(&client_id)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        let target = client
            .sessions
            .get(&id)
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        if !target.callback_capacity {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        let mut channels = client.shared.backchannels.lock().unwrap();
        // SAFETY: The decoded arguments remain live until the channel copies them.
        unsafe {
            Channel::control(
                &mut channels,
                session,
                minor,
                Arc::downgrade(&client.shared),
                args,
            )
        }
    }

    pub fn backchannel_flags(&self, client: u64) -> u32 {
        let connected = self.clients[&client]
            .shared
            .backchannels
            .lock()
            .unwrap()
            .values()
            .any(|channel| channel.usable());
        if connected {
            0
        } else {
            SEQ4_STATUS_CB_PATH_DOWN
        }
    }

    pub fn callback_route(&self, session: sessionid4, minor: u32) -> Option<Route> {
        let id = session.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(id[..8].try_into().unwrap());
        Some(Route::new(
            &self.clients.get(&client)?.shared,
            session,
            minor,
        ))
    }

    #[allow(non_upper_case_globals)]
    pub unsafe fn bind(
        &self,
        args: BIND_CONN_TO_SESSION4args,
        transport: *mut libntirpc_sys::SVCXPRT,
    ) -> Result<(BIND_CONN_TO_SESSION4resok, Option<Rebind>), nfsstat4> {
        let id = args.bctsa_sessid.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(id[..8].try_into().unwrap());
        let client = self
            .clients
            .get(&client)
            .filter(|client| client.sessions.contains_key(&id))
            .ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        if args.bctsa_use_conn_in_rdma_mode != 0 {
            return Err(nfsstat4_NFS4ERR_NOTSUPP);
        }
        let (direction, rebound) = match args.bctsa_dir {
            channel_dir_from_client4_CDFC4_FORE => (channel_dir_from_server4_CDFS4_FORE, None),
            channel_dir_from_client4_CDFC4_BACK
            | channel_dir_from_client4_CDFC4_FORE_OR_BOTH
            | channel_dir_from_client4_CDFC4_BACK_OR_BOTH => {
                let channel = client
                    .shared
                    .backchannels
                    .lock()
                    .unwrap()
                    .get(&args.bctsa_sessid)
                    .cloned();
                let bound = channel
                    .ok_or(nfsstat4_NFS4ERR_NOTSUPP)
                    // SAFETY: The caller retains the incoming request's transport.
                    .and_then(|channel| unsafe { channel.rebind(transport) });
                match (bound, args.bctsa_dir) {
                    (Ok(rebound), channel_dir_from_client4_CDFC4_BACK) => {
                        (channel_dir_from_server4_CDFS4_BACK, Some(rebound))
                    }
                    (Ok(rebound), _) => (channel_dir_from_server4_CDFS4_BOTH, Some(rebound)),
                    (Err(_), channel_dir_from_client4_CDFC4_FORE_OR_BOTH) => {
                        (channel_dir_from_server4_CDFS4_FORE, None)
                    }
                    (Err(status), _) => return Err(status),
                }
            }
            _ => return Err(nfsstat4_NFS4ERR_INVAL),
        };
        client.shared.renew();
        Ok((
            BIND_CONN_TO_SESSION4resok {
                bctsr_sessid: args.bctsa_sessid,
                bctsr_dir: direction,
                bctsr_use_conn_in_rdma_mode: 0,
            },
            rebound,
        ))
    }

    pub fn associate(&mut self, session: sessionid4, connection: Connection) {
        let key = session.map(|byte| byte.to_ne_bytes()[0]);
        let client = u64::from_be_bytes(key[..8].try_into().unwrap());
        // Callers have just created, bound, or used this session under the same lock.
        let session = self
            .clients
            .get_mut(&client)
            .unwrap()
            .sessions
            .get_mut(&key)
            .unwrap();
        if !session.connections.contains(&connection) {
            session.connections.retain(|bound| bound.alive());
            session.connections.push(connection);
        }
    }

    pub fn destroy_session(
        &mut self,
        session: sessionid4,
        connection: Connection,
        current_slot: Option<u32>,
    ) -> Result<Option<CallbackDelivery>, nfsstat4> {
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
        if !state.connections.contains(&connection) {
            return Err(nfsstat4_NFS4ERR_CONN_NOT_BOUND_TO_SESSION);
        }
        if state
            .slots
            .iter()
            .enumerate()
            .any(|(index, slot)| slot.in_flight && current_slot != Some(index as u32))
        {
            return Err(nfsstat4_NFS4ERR_DELAY);
        }
        let mut backchannels = client.shared.backchannels.lock().unwrap();
        let wire_id = session.map(|byte| byte as _);
        let pending = if let Some(channel) = backchannels.get(&wire_id) {
            let pending = channel.disconnect()?;
            backchannels.remove(&wire_id);
            pending
        } else {
            None
        };
        client.sessions.remove(&session);
        Ok(pending)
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
        reply_header_bytes: usize,
        request: (bool, Option<u64>),
        before_new: impl FnOnce() -> Result<(), nfsstat4>,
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
            client.shared.renew();
            return Ok(match &slot.reply {
                Some(reply) => Admission::Replay(reply.clone()),
                None => Admission::UncachedReplay {
                    client: client_id,
                    highest_slot,
                    error: slot.uncached_error,
                },
            });
        }
        if slot.in_flight || args.sa_sequenceid != slot.sequence.unwrap_or(0).wrapping_add(1) {
            return Err(nfsstat4_NFS4ERR_SEQ_MISORDERED);
        }
        before_new()?;
        client.shared.renew();
        slot.sequence = Some(args.sa_sequenceid);
        slot.in_flight = true;
        slot.reply = None;
        slot.uncached_error = None;
        slot.request = request;
        Ok(Admission::New {
            client: client_id,
            limits: session.limits,
            highest_slot,
        })
    }

    pub fn complete(
        &mut self,
        args: SEQUENCE4args,
        reply: &[u8],
        uncached_error: Option<(nfs_opnum4, nfsstat4)>,
    ) -> bool {
        let session = args.sa_sessionid.map(|byte| byte.to_ne_bytes()[0]);
        let client_id = u64::from_be_bytes(session[..8].try_into().unwrap());
        // An in-flight slot keeps its session and client alive until completion.
        let client = self.clients.get_mut(&client_id).unwrap();
        let session = client.sessions.get_mut(&session).unwrap();
        let slot = &mut session.slots[args.sa_slotid as usize];
        debug_assert!(slot.in_flight && slot.sequence == Some(args.sa_sequenceid));
        slot.in_flight = false;
        client.shared.renew();
        if args.sa_cachethis != 0 && reply.len() + 24 <= session.limits[2] as usize {
            slot.reply = Some(reply.to_vec());
            true
        } else {
            slot.uncached_error = uncached_error;
            false
        }
    }
}

#[cfg(test)]
#[allow(non_upper_case_globals)]
mod tests {
    use super::*;

    const TEST_ADDRESS: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 12049);

    fn create_args(client: u64, sequence: u32, slots: u32) -> CREATE_SESSION4args {
        // SAFETY: The generated C arguments contain only scalars, arrays, and
        // raw pointers. Zero represents unused optional fields here.
        let mut create: CREATE_SESSION4args = unsafe { std::mem::zeroed() };
        create.csa_clientid = client;
        create.csa_sequence = sequence;
        create.csa_fore_chan_attrs.ca_maxrequestsize = 512;
        create.csa_fore_chan_attrs.ca_maxresponsesize = 1024;
        create.csa_fore_chan_attrs.ca_maxresponsesize_cached = 512;
        create.csa_fore_chan_attrs.ca_maxoperations = 2;
        create.csa_fore_chan_attrs.ca_maxrequests = slots;
        create.csa_back_chan_attrs = create.csa_fore_chan_attrs;
        create
    }

    fn create_session(sessions: &mut Sessions, slots: u32) -> (u64, CREATE_SESSION4resok) {
        let client = sessions
            .exchange(b"owner", [0; 8], Principal::Anonymous, |_| false)
            .unwrap()
            .0;
        (
            client,
            sessions
                .create(
                    create_args(client, 1, slots),
                    None,
                    &Principal::Anonymous,
                    |_, _| None,
                )
                .unwrap()
                .0,
        )
    }

    #[test]
    fn create_session_wraparound_preserves_existing_sessions_and_replay() {
        let mut sessions = Sessions::new(DEFAULT_SLOTS, TEST_ADDRESS).unwrap();
        let (client, first) = create_session(&mut sessions, 1);
        sessions.clients.get_mut(&client).unwrap().create_sequence = u32::MAX;
        for sequence in [u32::MAX, 0, 1] {
            let args = create_args(client, sequence, 1);
            let (created, _) = sessions
                .create(args, None, &Principal::Anonymous, |_, _| None)
                .unwrap();
            assert_eq!(created.csr_sequence, sequence);
            assert_ne!(created.csr_sessionid, first.csr_sessionid);
            let (replay, _) = sessions
                .create(args, None, &Principal::Anonymous, |_, _| {
                    panic!("cached CREATE_SESSION")
                })
                .unwrap();
            assert_eq!(replay.csr_sessionid, created.csr_sessionid);
            let exchanged = sessions.exchange_result(client, false);
            assert_eq!(exchanged.eir_sequenceid, sequence.wrapping_add(1));
            assert_ne!(exchanged.eir_flags & EXCHGID4_FLAG_CONFIRMED_R, 0);
        }
        let client = &sessions.clients[&client];
        assert_eq!(client.sessions.len(), 4);
        assert!(
            client
                .sessions
                .contains_key(&first.csr_sessionid.map(|byte| byte.to_ne_bytes()[0]))
        );
    }

    #[test]
    fn an_unconfirmed_record_can_be_replaced_at_the_client_limit() {
        let mut sessions = Sessions::new(DEFAULT_SLOTS, TEST_ADDRESS).unwrap();
        for owner in 0..CLIENT_LIMIT {
            sessions
                .exchange(&owner.to_be_bytes(), [0; 8], Principal::Anonymous, |_| {
                    false
                })
                .unwrap();
        }
        let owner = &0_usize.to_be_bytes();
        let original = *sessions
            .clients
            .iter()
            .find(|(_, client)| client.owner == owner)
            .unwrap()
            .0;
        let (replacement, retired) = sessions
            .exchange(owner, [1; 8], Principal::Anonymous, |_| false)
            .unwrap();
        assert_ne!(original, replacement);
        assert!(retired.is_none());
        assert!(!sessions.clients.contains_key(&original));
        assert_eq!(sessions.clients.len(), CLIENT_LIMIT);
        assert!(matches!(
            sessions.exchange(b"another owner", [0; 8], Principal::Anonymous, |_| false),
            Err(nfsstat4_NFS4ERR_RESOURCE)
        ));
    }

    #[test]
    fn sequence_bounds_and_replay_preserve_the_accepted_slot() {
        let mut sessions = Sessions::new(DEFAULT_SLOTS, TEST_ADDRESS).unwrap();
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
            sessions.sequence(sequence, 513, 100, request, || Ok(())),
            Err(nfsstat4_NFS4ERR_REQ_TOO_BIG)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 513, request, || Ok(())),
            Err(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 100, request, || Ok(())),
            Ok(Admission::New { client: accepted, .. }) if accepted == client
        ));
        assert!(sessions.complete(sequence, b"cached", None));
        assert!(matches!(
            sessions.sequence(sequence, 512, 100, (false, Some(43)), || Ok(())),
            Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY)
        ));
        assert!(matches!(
            sessions.sequence(sequence, 512, 100, request, || Ok(())),
            Ok(Admission::Replay(reply)) if reply == b"cached"
        ));
        assert_eq!(
            sessions.expire(Instant::now() + Duration::from_secs(lease_seconds().into())),
            [client]
        );
        assert!(matches!(
            sessions.sequence(sequence, 512, 100, request, || Ok(())),
            Err(nfsstat4_NFS4ERR_BADSESSION)
        ));
    }

    #[test]
    fn busy_slots_preserve_their_session_and_other_slots_admit_work() {
        let mut sessions = Sessions::new(2, TEST_ADDRESS).unwrap();
        let (client, created) = create_session(&mut sessions, 3);
        let connection = Connection { fd: -1, cookie: 0 };
        sessions.associate(created.csr_sessionid, connection);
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
            sessions.sequence(first, 512, 100, request, || Ok(())),
            Ok(Admission::New {
                highest_slot: 1,
                ..
            })
        ));
        assert!(matches!(
            sessions.sequence(first, 512, 100, request, || Ok(())),
            Err(nfsstat4_NFS4ERR_DELAY)
        ));
        assert!(matches!(
            sessions.sequence(
                SEQUENCE4args {
                    sa_slotid: 2,
                    ..first
                },
                512,
                100,
                request,
                || Ok(())
            ),
            Err(nfsstat4_NFS4ERR_BADSLOT)
        ));
        assert!(matches!(
            sessions.destroy_session(first.sa_sessionid, connection, None),
            Err(nfsstat4_NFS4ERR_DELAY)
        ));
        let later = Instant::now() + Duration::from_secs(lease_seconds().into());
        assert!(sessions.expire(later).is_empty());
        assert!(matches!(
            sessions.sequence(second, 512, 100, (false, None), || Ok(())),
            Ok(Admission::New {
                highest_slot: 1,
                ..
            })
        ));
        assert!(!sessions.complete(second, b"uncached", None));
        assert!(matches!(
            sessions.sequence(second, 512, 100, (false, None), || Ok(())),
            Ok(Admission::UncachedReplay {
                highest_slot: 1,
                ..
            })
        ));
        assert!(sessions.expire(later).is_empty());
        assert!(sessions.complete(first, b"cached", None));
        assert!(matches!(
            sessions.sequence(first, 512, 100, request, || Ok(())),
            Ok(Admission::Replay(reply)) if reply == b"cached"
        ));
        assert!(matches!(
            sessions.destroy_session(first.sa_sessionid, connection, None),
            Ok(None)
        ));
        assert_eq!(sessions.destroy_client(client, false), Ok(()));
    }

    #[test]
    fn large_sessions_release_reserved_replay_capacity_on_destroy() {
        let mut sessions = Sessions::new(MAX_SLOTS, TEST_ADDRESS).unwrap();
        let mut register = |owner: &[u8]| {
            sessions
                .exchange(owner, [0; 8], Principal::Anonymous, |_| false)
                .unwrap()
                .0
        };
        let first = register(b"large-table-first");
        let second = register(b"large-table-second");
        let third = register(b"large-table-third");
        let connection = Connection { fd: -1, cookie: 1 };
        let args = |client, sequence| {
            let mut args = create_args(client, sequence, MAX_SLOTS);
            let channel = &mut args.csa_fore_chan_attrs;
            channel.ca_maxresponsesize = RECORD_BUDGET;
            channel.ca_maxresponsesize_cached = LARGE_SESSION_SLOT_CACHE_BYTES;
            args
        };
        let mut release = None;
        for client in [first, second] {
            for sequence in 1..=SESSION_LIMIT as u32 {
                let (session, _) = sessions
                    .create(
                        args(client, sequence),
                        Some(connection),
                        &Principal::Anonymous,
                        |_, _| None,
                    )
                    .unwrap();
                assert_eq!(session.csr_fore_chan_attrs.ca_maxrequests, MAX_SLOTS);
                assert_eq!(
                    session.csr_fore_chan_attrs.ca_maxresponsesize_cached,
                    LARGE_SESSION_SLOT_CACHE_BYTES
                );
                release = Some(session.csr_sessionid);
            }
        }
        assert!(matches!(
            sessions.create(
                args(third, 1),
                Some(connection),
                &Principal::Anonymous,
                |_, _| { None }
            ),
            Err(nfsstat4_NFS4ERR_RESOURCE)
        ));
        assert!(
            sessions
                .destroy_session(release.unwrap(), connection, None)
                .is_ok()
        );
        assert!(
            sessions
                .create(
                    args(third, 1),
                    Some(connection),
                    &Principal::Anonymous,
                    |_, _| { None }
                )
                .is_ok()
        );
    }

    #[test]
    fn sequence_wrap_is_independent_of_a_slots_initial_zero() {
        let mut sessions = Sessions::new(2, TEST_ADDRESS).unwrap();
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
            sessions.sequence(request, 512, 100, first, || Ok(())),
            Ok(Admission::New { .. })
        ));
        assert!(sessions.complete(request, b"max", None));

        request.sa_sequenceid = 0;
        let second = (false, Some(2));
        let untouched = SEQUENCE4args {
            sa_slotid: 0,
            ..request
        };
        assert!(matches!(
            sessions.sequence(untouched, 512, 100, second, || Ok(())),
            Err(nfsstat4_NFS4ERR_SEQ_MISORDERED)
        ));
        assert!(matches!(
            sessions.sequence(request, 512, 100, second, || Ok(())),
            Ok(Admission::New { .. })
        ));
        assert!(sessions.complete(request, b"wrapped", None));
        assert!(matches!(
            sessions.sequence(request, 512, 100, second, || Ok(())),
            Ok(Admission::Replay(reply)) if reply == b"wrapped"
        ));
        assert!(matches!(
            sessions.sequence(request, 512, 100, first, || Ok(())),
            Err(nfsstat4_NFS4ERR_SEQ_FALSE_RETRY)
        ));
        request.sa_sequenceid = 1;
        assert!(matches!(
            sessions.sequence(request, 512, 100, second, || Ok(())),
            Ok(Admission::New { .. })
        ));
        assert!(matches!(
            sessions.sequence(
                SEQUENCE4args {
                    sa_slotid: 0,
                    ..request
                },
                512,
                100,
                second,
                || Ok(())
            ),
            Ok(Admission::New { .. })
        ));
    }
}
