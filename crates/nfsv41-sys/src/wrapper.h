/*
 * bindgen input header for the nfsv41-sys crate. In addition to the
 * nfsv41.h types, it declares the extern wrappers implemented in
 * wrapper.c so that bindgen emits Rust declarations for them.
 */
#ifndef NFSV41_WRAPPER_H
#define NFSV41_WRAPPER_H

#include "ganesha_rpc.h"
#include "nfsv41.h"

bool xdr_wrap_COMPOUND4args(XDR *, COMPOUND4args *);
bool xdr_wrap_COMPOUND4res(XDR *, COMPOUND4res *);
bool xdr_wrap_nfs_argop4(XDR *, nfs_argop4 *);
bool xdr_wrap_nfs_resop4(XDR *, nfs_resop4 *);
bool xdr_wrap_nfs_fh4(XDR *, nfs_fh4 *);

struct vnfs_callback_channel;
/* With a null transport, retain credentials for a later bind. */
struct vnfs_callback_channel *vnfs_callback_create(
    void *, uint32_t, const callback_sec_parms4 *, size_t);
void vnfs_callback_destroy(struct vnfs_callback_channel *);
bool vnfs_callback_connected(const struct vnfs_callback_channel *);
bool vnfs_callback_rebind(struct vnfs_callback_channel *, void *);
/* 0: unacknowledged, 1: CB_SEQUENCE acknowledged, 2: callback accepted, 3: no matching layout, 4: retry callback. */
/* For CB_GETATTR, attributes holds XDR change and size (16 bytes), followed
 * by delegation access and modification times when requested (40 bytes total). */
int vnfs_callback_call(struct vnfs_callback_channel *, CB_COMPOUND4args *, uint8_t *attributes, size_t attribute_size);

#endif /* !NFSV41_WRAPPER_H */
