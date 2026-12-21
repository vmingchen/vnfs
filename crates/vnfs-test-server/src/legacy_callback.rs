use std::ffi::CStr;
use std::io::Result as IoResult;
use std::io::{self, Cursor, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nfsv41_sys::*;

use crate::export::WireHandle;
use crate::locking::StateKey;
use crate::operations::Words;
use crate::recall::{CallbackStatus, GETATTR_BITMAP, GetattrValues};

// SAFETY: The caller retains the decoded callback strings.
pub unsafe fn registration_address(args: &SETCLIENTID4args) -> [&[u8]; 2] {
    let location = args.callback.cb_location;
    [location.r_netid, location.r_addr].map(|ptr| {
        if ptr.is_null() {
            b""
        } else {
            // SAFETY: The XDR decoder supplied a live, terminated string.
            unsafe { CStr::from_ptr(ptr) }.to_bytes()
        }
    })
}

const TIMEOUT: Duration = Duration::from_millis(500);
const MAX_REPLY: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    address: SocketAddr,
    program: u32,
    ident: u32,
    auth: u32,
}

impl Endpoint {
    pub unsafe fn decode(args: SETCLIENTID4args, peer: IpAddr, auth: u32) -> Option<Self> {
        let address = args.callback.cb_location;
        if address.r_netid.is_null()
            || address.r_addr.is_null()
            || args.callback.cb_program == 0
            || !matches!(auth, libntirpc_sys::AUTH_NONE | libntirpc_sys::AUTH_SYS)
        {
            return None;
        }
        // SAFETY: These are live, terminated strings from the completed XDR decode.
        let (netid, universal) = unsafe {
            (
                CStr::from_ptr(address.r_netid),
                CStr::from_ptr(address.r_addr),
            )
        };
        let mut fields = universal.to_str().ok()?.rsplitn(3, '.');
        let low: u8 = fields.next()?.parse().ok()?;
        let high: u8 = fields.next()?.parse().ok()?;
        let ip: IpAddr = fields.next()?.parse().ok()?;
        let port = u16::from_be_bytes([high, low]);
        // The fixture accepts loopback clients. A callback can only connect
        // back to the same loopback address from which the client registered.
        if ip != peer || !ip.is_loopback() || port == 0 {
            return None;
        }
        let expected_netid: &[u8] = if ip.is_ipv4() { b"tcp" } else { b"tcp6" };
        if netid.to_bytes() != expected_netid {
            return None;
        }
        Some(Self {
            address: SocketAddr::new(ip, port),
            program: args.callback.cb_program,
            ident: args.callback_ident,
            auth,
        })
    }
}

#[derive(Default)]
struct Path {
    endpoint: Option<Endpoint>,
    generation: u64,
    ready: bool,
    probing: bool,
}

#[derive(Default)]
pub struct Channel {
    path: Mutex<Path>,
    xid: AtomicU32,
}

impl Channel {
    pub fn update(&self, endpoint: Option<Endpoint>) {
        let mut path = self.path.lock().unwrap();
        if path.endpoint != endpoint {
            *path = Path {
                endpoint,
                generation: path.generation.wrapping_add(1),
                ..Path::default()
            };
        }
    }

    pub fn generation(&self) -> u64 {
        self.path.lock().unwrap().generation
    }

    pub fn status(&self) -> CallbackStatus {
        let path = self.path.lock().unwrap();
        if path.ready {
            CallbackStatus::Ready
        } else if path.probing {
            CallbackStatus::Probing
        } else {
            CallbackStatus::Unavailable
        }
    }

    pub fn probe(self: &Arc<Self>) {
        let (endpoint, generation) = {
            let mut path = self.path.lock().unwrap();
            if path.ready || path.probing {
                return;
            }
            let Some(endpoint) = path.endpoint else {
                return;
            };
            path.probing = true;
            (endpoint, path.generation)
        };
        let channel = Arc::clone(self);
        if std::thread::Builder::new()
            .name("nfs40-callback-probe".into())
            .spawn(move || {
                let failure = crate::operation_fault(crate::faults::CALLBACK_PROBE);
                if channel.path.lock().unwrap().generation != generation {
                    return;
                }
                let ready = failure.is_none()
                    && channel
                        .call(endpoint, 0, &[])
                        .is_ok_and(|body| body.is_empty());
                let mut path = channel.path.lock().unwrap();
                if path.generation == generation {
                    path.ready = ready;
                    path.probing = false;
                    if failure.is_some() {
                        eprintln!("FAULT skipped NFSv4.0 callback probe");
                    }
                }
            })
            .is_err()
        {
            let mut path = self.path.lock().unwrap();
            if path.generation == generation {
                path.probing = false;
            }
        }
    }

    pub fn getattr(&self, file: &WireHandle, generation: u64) -> Option<GetattrValues> {
        let endpoint = {
            let path = self.path.lock().unwrap();
            path.endpoint
                .filter(|_| path.ready && path.generation == generation)?
        };
        let mut body = compound_header(endpoint, nfs_cb_opnum4_NFS4_OP_CB_GETATTR);
        body.opaque(file);
        body.word(1);
        body.word(GETATTR_BITMAP);
        let response = self
            .call(endpoint, 1, &body.0)
            .and_then(|body| decode_getattr(&body));
        let mut path = self.path.lock().unwrap();
        if path.generation != generation {
            return None;
        }
        if response.is_err() {
            path.ready = false;
        }
        response.ok().flatten()
    }

    pub fn recall(&self, file: &WireHandle, state: StateKey, sequence: u32, generation: u64) {
        let Some(endpoint) = ({
            let path = self.path.lock().unwrap();
            path.endpoint
                .filter(|_| path.ready && path.generation == generation)
        }) else {
            return;
        };
        let mut body = compound_header(endpoint, nfs_cb_opnum4_NFS4_OP_CB_RECALL);
        body.word(sequence);
        body.0.extend(state);
        body.word(0);
        body.opaque(file);
        for attempt in 0..3 {
            if self.generation() != generation {
                return;
            }
            match self
                .call(endpoint, 1, &body.0)
                .and_then(|reply| callback_status(&reply))
            {
                Ok(status) if status == nfsstat4_NFS4ERR_DELAY && attempt < 2 => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(_) => return,
                Err(_) => {
                    let mut path = self.path.lock().unwrap();
                    if path.generation == generation {
                        path.ready = false;
                    }
                    return;
                }
            }
        }
    }

    fn call(&self, endpoint: Endpoint, procedure: u32, arguments: &[u8]) -> IoResult<Vec<u8>> {
        let mut stream = TcpStream::connect_timeout(&endpoint.address, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;

        let xid = self.xid.fetch_add(1, Ordering::Relaxed);
        let mut request = Words::default();
        for word in [xid, 0, 2, endpoint.program, 1, procedure, endpoint.auth] {
            request.word(word);
        }
        let mut credential = Words::default();
        if endpoint.auth == libntirpc_sys::AUTH_SYS {
            credential.word(xid);
            credential.opaque(b"vnfs-test-server");
            // SAFETY: These functions read process credentials without pointer arguments.
            let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
            credential.word(uid);
            credential.word(gid);
            credential.word(0);
        }
        request.opaque(&credential.0);
        request.word(0);
        request.word(0);
        request.0.extend(arguments);
        stream.write_all(&(0x8000_0000 | request.0.len() as u32).to_be_bytes())?;
        stream.write_all(&request.0)?;

        let mut payload = Vec::new();
        // A fragment limit also bounds work for a stream of empty fragments.
        for _ in 0..64 {
            let marker = word(&mut stream)?;
            let length = (marker & 0x7fff_ffff) as usize;
            let start = payload.len();
            if start + length > MAX_REPLY {
                return Err(invalid_reply());
            }
            payload.resize(start + length, 0);
            stream.read_exact(&mut payload[start..])?;
            if marker >> 31 != 0 {
                let mut reply = Cursor::new(payload.as_slice());
                if word(&mut reply)? != xid || word(&mut reply)? != 1 || word(&mut reply)? != 0 {
                    return Err(invalid_reply());
                }
                word(&mut reply)?; // Reply verifier flavor.
                skip_opaque(&mut reply)?;
                if word(&mut reply)? != 0 {
                    return Err(invalid_reply());
                }
                return Ok(payload[reply.position() as usize..].to_vec());
            }
        }
        Err(invalid_reply())
    }
}

fn invalid_reply() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid NFSv4.0 callback reply")
}

fn word(input: &mut impl Read) -> IoResult<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn skip_opaque(reply: &mut Cursor<&[u8]>) -> IoResult<()> {
    let length = u64::from(word(reply)?).next_multiple_of(4);
    let end = reply.position() + length;
    if end > reply.get_ref().len() as u64 {
        return Err(invalid_reply());
    }
    reply.set_position(end);
    Ok(())
}

fn compound_header(endpoint: Endpoint, operation: nfs_cb_opnum4) -> Words {
    let mut body = Words::default();
    for value in [0, 0, endpoint.ident, 1, operation] {
        body.word(value);
    }
    body
}

fn operation_reply(body: &[u8], operation: nfs_cb_opnum4) -> IoResult<(nfsstat4, Cursor<&[u8]>)> {
    let mut reply = Cursor::new(body);
    let status = word(&mut reply)?;
    skip_opaque(&mut reply)?;
    if word(&mut reply)? != 1 || word(&mut reply)? != operation || word(&mut reply)? != status {
        return Err(invalid_reply());
    }
    Ok((status, reply))
}

fn callback_status(body: &[u8]) -> IoResult<nfsstat4> {
    let (status, reply) = operation_reply(body, nfs_cb_opnum4_NFS4_OP_CB_RECALL)?;
    if reply.position() as usize != body.len() {
        return Err(invalid_reply());
    }
    Ok(status)
}

fn decode_getattr(body: &[u8]) -> IoResult<Option<GetattrValues>> {
    let (status, mut reply) = operation_reply(body, nfs_cb_opnum4_NFS4_OP_CB_GETATTR)?;
    if status != nfsstat4_NFS4_OK {
        if reply.position() as usize != body.len() {
            return Err(invalid_reply());
        }
        return Ok(None);
    }
    let words = word(&mut reply)?;
    if !(1..=3).contains(&words) || word(&mut reply)? != GETATTR_BITMAP {
        return Err(invalid_reply());
    }
    for _ in 1..words {
        if word(&mut reply)? != 0 {
            return Err(invalid_reply());
        }
    }
    if word(&mut reply)? != 16 {
        return Err(invalid_reply());
    }
    let mut change = [0; 8];
    let mut size = [0; 8];
    reply.read_exact(&mut change)?;
    reply.read_exact(&mut size)?;
    if reply.position() as usize != body.len() {
        return Err(invalid_reply());
    }
    Ok(Some(GetattrValues {
        change: u64::from_be_bytes(change),
        size: u64::from_be_bytes(size),
        times: None,
    }))
}
