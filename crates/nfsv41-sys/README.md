# nfsv41-sys

Encode and decode NFSv4.1 and NFSv4.2 requests and replies from Rust using the
XDR codecs in NFS-Ganesha's vendored `nfsv41.h`. The bindings include
`COMPOUND4args`, `nfs_argop4` and `nfs_resop4`, so protocol implementers
can work directly with the wire types.

For inter-server COPY, the codec handles COPY_NOTIFY grants and the
source location array in COPY. Use the generated `NL4_*` constants for
network locations. The codec translates the header's zero-based values
to [RFC 7863](https://www.rfc-editor.org/rfc/rfc7863.html) wire values 1–3.

The bindings are unsafe and require manual memory management. For a
client that manages the protocol for you, see [vfsi-nfs](https://docs.rs/vfsi-nfs/)
or the [vnfs application API](https://docs.rs/vnfs/).

## What's in the box

| File | Purpose |
|------|---------|
| `src/nfsv41.h` | NFS-Ganesha's NFSv4.1 protocol header (structs + static-inline XDR codecs) |
| `src/wrapper.c` | Five `xdr_wrap_*` entry points for the inline codecs and callback channel helpers for the test server |
| `src/wrapper.h` | The bindgen input header (includes `nfsv41.h`, declares the wrappers) |
| `src/lib.rs` | `include!` of generated bindings; native linkage comes from `libntirpc-sys` |
| `build.rs` | Compiles `wrapper.c` into `libnfsv41.a` and runs bindgen |

## Build

`build.rs` performs two steps:

1. **C codec archive**: the C compiler selected by `cc` compiles `src/wrapper.c` (with libntirpc's
   include directories, supplied by `libntirpc-sys` via its `links`
   metadata as `DEP_NTIRPC_INCLUDE` / `DEP_NTIRPC_INCLUDE2`) into
   `libnfsv41.a`.
2. **bindgen**: generates ~15k lines of Rust declarations from
   `src/wrapper.h` into `$OUT_DIR/bindings.rs`, which `src/lib.rs` includes.

The archive's object files reference libntirpc symbols supplied by the pinned
static archive built by `libntirpc-sys`. It owns native linkage; a system
libntirpc is neither discovered nor linked. RCU and optional Kerberos remain
system dependencies. No Git checkout or native-source download occurs during
a Cargo build. docs.rs uses checked-in declarations and skips
native compilation so the public API can be rendered without system packages.

## Usage

```rust
use nfsv41_sys::*;
use std::os::raw::c_char;

let mut handle = [1u8, 2, 3, 4];
let mut buffer = [0u32; 32];

// The handle, operation and output buffer outlive the encode call.
unsafe {
    let mut op: nfs_argop4 = std::mem::zeroed();
    op.argop = nfs_opnum4_NFS4_OP_PUTFH;
    op.nfs_argop4_u.opputfh.object.nfs_fh4_len = handle.len() as u32;
    op.nfs_argop4_u.opputfh.object.nfs_fh4_val = handle.as_mut_ptr().cast::<c_char>();

    let mut args: COMPOUND4args = std::mem::zeroed();
    args.minorversion = 1;
    args.argarray.argarray_len = 1;
    args.argarray.argarray_val = &mut op;

    let mut xdr: XDR = std::mem::zeroed();
    xdrmem_ncreate(
        &mut xdr,
        buffer.as_mut_ptr().cast::<c_char>(),
        std::mem::size_of_val(&buffer) as u32,
        xdr_op_XDR_ENCODE,
    );
    assert!(xdr_wrap_COMPOUND4args(&mut xdr, &mut args));
}
```

## Tests

`tests/roundtrip.rs` encodes a `COMPOUND4args`/`COMPOUND4res` (one PUTFH op)
with the codecs, decodes it back, and checks the fields match. Run with:

```sh
cargo test -p nfsv41-sys
```

## Improvement roadmap

- **Pure-Rust codecs via `xdrgen`.** The workspace carries
  `protocols/nfsv4/nfsv41.x`, the NFSv4.1 XDR specification from RFC 5662. A Rust codec could
  use `xdrgen` to generate typed `Pack`/`Unpack` implementations with the
  `xdr-codec` runtime. This would remove the C compiler, `wrapper.c`, bindgen,
  and the `-Wno-incompatible-pointer-types` workaround from XDR generation.
- **Safe wrapper layer.** Owned buffer types (`Vec<u8>`, `String`), RAII for
  decoded trees (no manual `xdr_free_null_stream`), and safe accessors for
  the `nfs_argop4_u` / `nfs_resop4_u` unions.
- **Narrow the bindings.** An allowlist of NFS types (instead of blocklists)
  would shrink the generated surface and compile time.
- **More codec tests.** Round-trips cover PUTFH plus the basic ops
  (READ, WRITE, LOOKUP, READDIR, REMOVE, RENAME, CREATE, GETFH, READLINK,
  GETATTR, COMMIT, LINK) in `tests/ops_roundtrip.rs`; property-based
  round-trips across the remaining ops would catch more XDR bugs.

### How xdrgen generates Rust

`xdrgen` (used together with the `xdr-codec` runtime) turns an XDR
specification such as RFC 5662 into Rust source:

1. **Parse.** The XDR grammar is parsed (xdrgen's parser is built on
   `nom`) into an AST of typedefs, structs, unions, enums, constants, and
   program/version blocks.
2. **Emit.** The AST is lowered into Rust source text (xdrgen uses `quote`)
   written to `$OUT_DIR/<name>_xdr.rs`. For every type it emits a matching
   `struct` (or `enum` for unions) plus:
   - `impl Pack for T` — the encoder, following the XDR wire rules
     (4-byte alignment, variable-length `<>` prefixes, discriminants for
     unions),
   - `impl Unpack for T` — the decoder, allocating owned `Vec`s/`String`s
     as it goes.
3. **Wire up.** The generated file is included with
   `include!(concat!(env!("OUT_DIR"), "/nfsv41_xdr.rs"))` inside a module,
   with `xdr-codec` as a dependency. Types the generator can't express
   (e.g. the `%`-passthrough `authsys_parms`) get hand-written
   `Pack`/`Unpack` impls.

A workspace build script in `crates/nfsv41-sys` could start with this call.

```rust
fn main() {
    xdrgen::compile("../../protocols/nfsv4/nfsv41.x").unwrap();
}
```

For NFSv4.1 the practical caveat is that `xdrgen` 0.4.4 is an old crate
(deps from the `quote` 0.3 / `nom` 3 era); the complex NFSv4.1 unions and
the `authsys_parms` passthrough may need manual impls, and the generator
itself may need a build fix before the raw bindings can be retired.
