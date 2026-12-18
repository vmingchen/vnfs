/*
 * Extern "C" wrappers around the static inline XDR codecs defined in
 * nfsv41.h. Rust cannot call static inline functions directly, so we
 * compile this translation unit (with libntirpc's headers) into a small
 * static archive that exposes a handful of entry points.
 */
#include "wrapper.h"
#include <rpc/clnt.h>
#include <stdlib.h>
#include <string.h>

bool
xdr_wrap_COMPOUND4args(XDR *xdrs, COMPOUND4args *objp)
{
	return (xdr_COMPOUND4args(xdrs, objp));
}

bool
xdr_wrap_COMPOUND4res(XDR *xdrs, COMPOUND4res *objp)
{
	return (xdr_COMPOUND4res(xdrs, objp));
}

bool
xdr_wrap_nfs_argop4(XDR *xdrs, nfs_argop4 *objp)
{
	return (xdr_nfs_argop4(xdrs, objp));
}

bool
xdr_wrap_nfs_resop4(XDR *xdrs, nfs_resop4 *objp)
{
	return (xdr_nfs_resop4(xdrs, objp));
}

bool
xdr_wrap_nfs_fh4(XDR *xdrs, nfs_fh4 *objp)
{
	return (xdr_nfs_fh4(xdrs, objp));
}

struct vnfs_callback_channel {
	CLIENT *client;
	AUTH *auth;
	uint32_t program;
};

struct vnfs_callback_channel *
vnfs_callback_create(void *transport, uint32_t program,
                     const callback_sec_parms4 *security, size_t count)
{
	AUTH *auth = NULL;
	for (size_t i = 0; i < count; ++i) {
		if (security[i].cb_secflavor == AUTH_NONE) {
			auth = authnone_ncreate();
		} else if (security[i].cb_secflavor == AUTH_SYS) {
			const struct authunix_parms *sys =
			    &security[i].callback_sec_parms4_u.cbsp_sys_cred;
			auth = authunix_ncreate(sys->aup_machname, sys->aup_uid,
			                       sys->aup_gid, sys->aup_len, sys->aup_gids);
		}
		if (auth && AUTH_SUCCESS(auth))
			break;
		if (auth) {
			AUTH_DESTROY(auth);
			auth = NULL;
		}
	}
	if (!auth)
		return NULL;

	struct vnfs_callback_channel *channel = malloc(sizeof(*channel));
	if (!channel) {
		AUTH_DESTROY(auth);
		return NULL;
	}
	channel->client = NULL;
	channel->auth = auth;
	channel->program = program;
	if (transport && !vnfs_callback_rebind(channel, transport)) {
		vnfs_callback_destroy(channel);
		return NULL;
	}
	return channel;
}

void
vnfs_callback_destroy(struct vnfs_callback_channel *channel)
{
	if (channel->client)
		CLNT_DESTROY(channel->client);
	AUTH_DESTROY(channel->auth);
	free(channel);
}

bool
vnfs_callback_connected(const struct vnfs_callback_channel *channel)
{
	if (!channel->client)
		return false;
	SVCXPRT *xprt = clnt_vc_get_client_xprt(channel->client);
	return xprt && !(atomic_fetch_uint16_t(&xprt->xp_flags) & SVC_XPRT_FLAG_DESTROYED);
}

bool
vnfs_callback_rebind(struct vnfs_callback_channel *channel, void *transport)
{
	if (channel->client && clnt_vc_get_client_xprt(channel->client) == transport)
		return true;

	CLIENT *client = clnt_vc_ncreate_svc(transport, channel->program, 1, CLNT_CREATE_FLAG_NONE);
	if (!client || CLNT_FAILURE(client)) {
		if (client)
			CLNT_DESTROY(client);
		return false;
	}
	if (channel->client)
		CLNT_DESTROY(channel->client);
	channel->client = client;
	return true;
}

static void
vnfs_callback_free(struct clnt_req *req, size_t size, const char *file,
                   int line, const char *function)
{
	(void)size;
	(void)file;
	(void)line;
	(void)function;
	free(req);
}

int
vnfs_callback_call(struct vnfs_callback_channel *channel, CB_COMPOUND4args *args,
                   uint8_t *attributes, size_t attribute_size)
{
	CB_COMPOUND4res reply = {0};
	struct clnt_req *call = calloc(1, sizeof(*call));
	if (!call)
		return 0;
	clnt_req_fill(call, channel->client, channel->auth, 1,
	              (xdrproc_t)xdr_CB_COMPOUND4args, args,
	              (xdrproc_t)xdr_CB_COMPOUND4res, &reply);
	call->cc_free_cb = vnfs_callback_free;
	enum clnt_stat status = clnt_req_setup(call, (struct timespec){.tv_sec = 2});
	if (status != RPC_SUCCESS) {
		/* Setup failed before taking a client reference. */
		clnt_req_fini(call);
		free(call);
		return 0;
	}
	call->cc_refreshes = 1;
	status = clnt_req_wait_reply(call);
	clnt_req_release(call);

	int result = 0;
	if (status == RPC_SUCCESS && reply.resarray.resarray_len > 0 &&
	    reply.resarray.resarray_val[0].resop == NFS4_OP_CB_SEQUENCE) {
		CB_SEQUENCE4res *sequence = &reply.resarray.resarray_val[0].nfs_cb_resop4_u.opcbsequence;
		const CB_SEQUENCE4args *sent = &args->argarray.argarray_val[0].nfs_cb_argop4_u.opcbsequence;
		const CB_SEQUENCE4resok *accepted = &sequence->CB_SEQUENCE4res_u.csr_resok4;
		if (sequence->csr_status == NFS4_OK &&
		    accepted->csr_sequenceid == sent->csa_sequenceid &&
		    accepted->csr_slotid == sent->csa_slotid &&
		    memcmp(accepted->csr_sessionid, sent->csa_sessionid, NFS4_SESSIONID_SIZE) == 0) {
			result = 1;
			if (reply.resarray.resarray_len == 2) {
				const nfs_cb_resop4 *op = &reply.resarray.resarray_val[1];
				if (op->resop == args->argarray.argarray_val[1].argop) {
					switch (op->resop) {
					case NFS4_OP_CB_GETATTR: {
						const CB_GETATTR4res *getattr =
							&op->nfs_cb_resop4_u.opcbgetattr;
						if (reply.status != NFS4_OK || getattr->status != NFS4_OK ||
						    attributes == NULL)
							break;
						const fattr4 *attr =
							&getattr->CB_GETATTR4res_u.resok4.obj_attributes;
						const bitmap4 *wanted =
							&args->argarray.argarray_val[1].nfs_cb_argop4_u
								 .opcbgetattr.attr_request;
						if (attr->attrmask.bitmap4_len == 0 ||
						    memcmp(attr->attrmask.map, wanted->map,
						           sizeof(wanted->map)) != 0 ||
						    attr->attr_vals.attrlist4_len != attribute_size)
							break;
						memcpy(attributes, attr->attr_vals.attrlist4_val, attribute_size);
						result = 2;
						break;
					}
					case NFS4_OP_CB_OFFLOAD:
						/* An explicit callback error consumed this slot sequence.
						 * Retry using a new sequence, as for DELAY below. */
						if (reply.status == op->nfs_cb_resop4_u.opcboffload.cor_status)
							result = reply.status == NFS4_OK ? 2 : 4;
						break;
					case NFS4_OP_CB_RECALL:
					case NFS4_OP_CB_NOTIFY_LOCK:
					case NFS4_OP_CB_LAYOUTRECALL:
						/* Only CB_SEQUENCE is trustworthy on conflicting statuses. */
						if ((op->resop == NFS4_OP_CB_RECALL &&
						     reply.status != op->nfs_cb_resop4_u.opcbrecall.status) ||
						    (op->resop == NFS4_OP_CB_NOTIFY_LOCK &&
						     reply.status != op->nfs_cb_resop4_u.opcbnotify_lock.cnlr_status) ||
						    (op->resop == NFS4_OP_CB_LAYOUTRECALL &&
						     reply.status != op->nfs_cb_resop4_u.opcblayoutrecall.clorr_status))
							break;
						if (reply.status == NFS4_OK)
							result = 2;
						else if (reply.status == NFS4ERR_DELAY)
							result = 4;
						else if (op->resop == NFS4_OP_CB_LAYOUTRECALL &&
						         reply.status == NFS4ERR_NOMATCHING_LAYOUT)
							result = 3;
						break;
					}
				}
			}
		}
	}
	xdr_free((xdrproc_t)xdr_CB_COMPOUND4res, &reply);
	return result;
}
