//! Transfer large, already encoded TCP replies to libntirpc's send queue.
use std::ffi::c_void;

use libntirpc_sys::{XDR, vio_type_VIO_DATA, xdr_uio, xdr_vio};

use crate::operations::Words;

// libntirpc expects the vectors immediately after its variable-length header.
// Keep the Vec alive until the transport releases the single referenced vector.
#[repr(C)]
struct QueuedReply {
    header: xdr_uio,
    vector: xdr_vio,
    bytes: Vec<u8>,
}

const _: () =
    assert!(std::mem::offset_of!(QueuedReply, vector) == std::mem::offset_of!(xdr_uio, uio_vio));

unsafe extern "C" fn release(header: *mut xdr_uio, _: u32) {
    // SAFETY: xdr_ioq_uv_release calls us once for our sole vector. The header
    // is the first field of the allocation transferred by encode_tcp.
    unsafe { drop(Box::from_raw(header.cast::<QueuedReply>())) };
}

/// # Safety
/// Called once by svc_vc_reply on a TCP IOQ with an exclusively owned Words.
/// Only AUTH_SYS and AUTH_NONE use this path. GSS may need to re-encode.
pub(super) unsafe extern "C" fn encode_tcp(xdr: *mut XDR, response: *mut c_void) -> bool {
    // SAFETY: svc_vc_reply supplies its live queue and the caller's response.
    let (ops, response) = unsafe { (&*(*xdr).x_ops, &mut *response.cast::<Words>()) };
    let Some(put) = ops.x_putbufs else {
        // SAFETY: The same arguments also meet the copying encoder's contract.
        return unsafe { crate::encode_wire(xdr, std::ptr::from_mut(response).cast()) };
    };
    let mut bytes = std::mem::take(&mut response.0);
    // A short READ can leave most of a multi-MiB reservation unused.
    // Avoid pinning that excess while a slow client drains its send queue.
    if bytes.capacity() > 2 * bytes.len() {
        bytes.shrink_to_fit();
    }
    let start = bytes.as_mut_ptr();
    let end = start.wrapping_add(bytes.len());
    // SAFETY: xdr_uio contains nullable pointers, counts and a zero-sized array.
    let mut header: xdr_uio = unsafe { std::mem::zeroed() };
    header.uio_count = 1;
    header.uio_release = Some(release);
    let queued = Box::into_raw(Box::new(QueuedReply {
        header,
        vector: xdr_vio {
            vio_base: start,
            vio_head: start,
            vio_tail: end,
            vio_wrap: end,
            vio_length: bytes.len() as u32,
            vio_type: vio_type_VIO_DATA,
        },
        bytes,
    }));
    // SAFETY: The IOQ takes one reference to this stable allocation. With
    // flags zero it appends a descriptor without allocating a payload buffer.
    let accepted = unsafe { put(xdr, queued.cast(), 0) };
    // SAFETY: svc_vc_reply starts sending only after encoding returns.
    // Reclaim an unaccepted vector only if the IOQ took no reference.
    if !accepted && unsafe { (*queued).header.uio_references == 0 } {
        // SAFETY: No release callback is pending for this allocation.
        response.0 = unsafe { Box::from_raw(queued) }.bytes;
    }
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn enqueue(xdr: *mut XDR, header: *mut xdr_uio, _: u32) -> bool {
        // SAFETY: The test supplies an exclusive stream and a live header.
        unsafe {
            (*header).uio_references += 1;
            (*xdr).x_private = header.cast();
        }
        true
    }

    unsafe extern "C" fn reject(_: *mut XDR, _: *mut xdr_uio, _: u32) -> bool {
        false
    }

    #[test]
    fn queue_owns_reply_only_after_acceptance() {
        // SAFETY: Bindings contain integers, raw pointers and nullable callbacks.
        let (mut xdr, mut ops): (XDR, libntirpc_sys::rpc_xdr_xdr_ops) =
            unsafe { std::mem::zeroed() };
        let mut response = Words(Vec::with_capacity(1024 * 1024));
        response.0.resize(32 * 1024, 0xab);
        ops.x_putbufs = Some(reject);
        xdr.x_ops = &raw const ops;
        // SAFETY: The test callbacks model synchronous submission to a TCP IOQ.
        unsafe {
            assert!(!encode_tcp(&mut xdr, (&raw mut response).cast()));
            assert_eq!(response.0, vec![0xab; 32 * 1024]);
            assert!(response.0.capacity() <= 64 * 1024);
            let payload = response.0.as_ptr();
            ops.x_putbufs = Some(enqueue);
            xdr.x_ops = &raw const ops;
            assert!(encode_tcp(&mut xdr, (&raw mut response).cast()));
            assert!(response.0.is_empty());
            drop(response);

            let header = xdr.x_private.cast::<xdr_uio>();
            assert_eq!((*header).uio_count, 1);
            let vector = &*(&raw const (*header).uio_vio).cast::<xdr_vio>();
            assert_eq!(vector.vio_head.cast_const(), payload);
            assert_eq!(vector.vio_length, 32 * 1024);
            assert_eq!(*vector.vio_tail.sub(1), 0xab);
            (*header).uio_release.unwrap()(header, 0);
        }
    }
}
