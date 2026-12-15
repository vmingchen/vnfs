## Application boundary

Application clients and their handles are opaque. Backend construction and
protocol conversions live under `vnfs::backend` or in the backend crates.
There is no public backend extraction, lock access, or representation coercion.

```compile_fail,E0599
fn extract(client: vnfs::nfs::NfsClient) { let _ = client.into_inner(); }
```

```compile_fail,E0599
fn construct(backend: vfsi_nfs::NfsVecFs) { let _ = vnfs::nfs::NfsClient::new(backend); }
```

```compile_fail,E0599
fn connect() { let _ = vnfs::nfs::Nfs::builder("server").connect_backend(); }
```

```compile_fail,E0616
fn representation(client: vnfs::nfs::NfsClient) { let _ = client.inner; }
```

```compile_fail,E0599
fn lock(client: &vnfs::nfs::NfsClient) { let _ = client.lock(); }
```

```compile_fail,E0432
use vnfs::FsClient;
use vnfs::OpenFile;
use vnfs::FsDir;
use vnfs::FsRead;
use vnfs::FsWrite;
```

```compile_fail,E0599
fn conversion() { let _ = vnfs::files::OpenFlags::READ.to_libc(); }
```

```compile_fail,E0599
fn conversion() { let _ = vnfs::directory::FileType::from_nfs(1); }
```

```compile_fail,E0599
fn conversion() { let _ = vnfs::directory::FileType::Regular.as_nfs(); }
```

```compile_fail,E0599
fn conversion(error: vfsi_sync::RpcError) { let _ = vnfs::Error::from_rpc(error, None); }
```

```compile_fail,E0277
fn conversion(attrs: vfsi_sync::VfAttrs) -> vnfs::directory::Attrs { attrs.into() }
```

```compile_fail,E0277
fn conversion(result: vfsi_core::ReadOutput) -> vnfs::files::ReadOutput { result.into() }
```

```compile_fail,E0308
fn coercion(file: &vnfs::nfs::NfsFile) -> &vfsi_sync::OpenFile<vfsi_nfs::NfsVecFs> { file }
```

Explicit backend users can still opt into the low-level layer:

```compile_fail,E0308
fn coercion(client: &vnfs::nfs::NfsClient) -> &vfsi_sync::FsClient<vfsi_nfs::NfsVecFs> { client }
```

```compile_fail,E0277
fn conversion(result: vfsi_sync::WriteOutput) -> vnfs::files::WriteOutput { result.into() }
```

```compile_fail,E0599
fn descriptor(file: &vnfs::nfs::NfsFile) { let _ = file.descriptor(); }
```

```compile_fail,E0505
fn borrowed(file: vnfs::nfs::NfsFile) {
    let request = vnfs::files::ReadOp::range(&file, 0, 1);
    drop(file);
    drop(request);
}
```

```compile_fail,E0382
use vnfs::files::Vfsi;
fn consumed(client: &vnfs::nfs::NfsClient, file: &vnfs::nfs::NfsFile) {
    let ops = [vnfs::files::ReadOp::range(file, 0, 1)];
    let _ = client.vread(ops, Default::default());
    let _ = client.vread(ops, Default::default());
}
```

```compile_fail
fn exclusive(file: &vnfs::nfs::NfsFile) {
    let mut buffer = [0; 4];
    let first = vnfs::files::ReadOp::into(file, 0, &mut buffer);
    let second = vnfs::files::ReadOp::into(file, 4, &mut buffer);
    drop((first, second));
}
```

```compile_fail,E0308
fn mounted(client: &vnfs::posix::Posix) -> &vfsi_sync::FsClient<vfsi_posix::PosixBackend> { client }
```

```no_run
let backend = vfsi_nfs::NfsVecFs::connect("server")?;
let client = vfsi_sync::FsClient::new(backend);
let _ = client.into_inner();
# Ok::<(), vnfs::Error>(())
```

## Core versus extension methods

`Vfsi` contains vectorized filesystem operations and policy inspection.
Import `VfsiExt` to use scalar operations and convenience workflows. Its blanket
implementation applies to every `Vfsi`: generic code still needs only an `Vfsi` bound.

Single-target helpers use conventional names; prefer their vector counterparts for cohorts.

Conventional scalar names are extensions requiring only an `Vfsi` bound:

```no_run
use vnfs::files::{FileHandle, Vfsi, VfsiExt};
fn scalar_workflow(fs: &impl Vfsi) -> vnfs::Result<()> {
    fs.write("/file", b"data")?;
    let mut file = fs.open("/file")?;
    let _ = fs.list("/")?;
    file.try_close()
}
```

```compile_fail
use vnfs::files::Vfsi;
fn missing_extension(fs: &impl Vfsi) {
    let _ = fs.read_files(&["/file-1"]);
}
```

```no_run
use vnfs::files::{Vfsi, VfsiExt};
fn convenience(fs: &impl Vfsi) -> Result<Vec<Vec<u8>>, vnfs::error::IndexedError> {
    fs.read_files(&["/file-1", "/file-2"])
}
```

Portable writes retain their handle/payload borrows and do not expose backend
request types or a write-request associated type.

```compile_fail,E0505
use vnfs::files::{Vfsi, VfsiExt, WriteOp};
fn borrowed(fs: &impl Vfsi) {
    let file = fs.create("/output").unwrap();
    let ops = [WriteOp::at(&file, 0, b"hello")];
    drop(file);
    let _ = fs.vwrite(&ops, Default::default());
}
```

```compile_fail,E0432
use vnfs::NfsWrite;
use vnfs::MountedWrite;
use vnfs::AutoWrite;
```

Each single-target execution method belongs to `VfsiExt`, not `Vfsi`.

```compile_fail,E0599
use vnfs::files::Vfsi;
fn open_with_options(fs: &impl Vfsi) {
    let options = vnfs::files::OpenOptions::new().with_read(true);
    let _ = fs.open_with_options("/file", options);
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn create_dir_all(fs: &impl Vfsi) {
    let _ = fs.create_dir_all("/dir");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn remove(fs: &impl Vfsi) {
    let _ = fs.remove("/entry");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn remove_file(fs: &impl Vfsi) {
    let _ = fs.remove_file("/file");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn remove_dir(fs: &impl Vfsi) {
    let _ = fs.remove_dir("/dir");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn remove_tree(fs: &impl Vfsi) {
    let _ = fs.remove_tree("/dir");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn empty_tree(fs: &impl Vfsi) {
    let _ = fs.empty_tree("/dir");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn rename(fs: &impl Vfsi) {
    let _ = fs.rename("/old", "/new");
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn walk_with_options(fs: &impl Vfsi) {
    let _ = fs.walk_with_options("/", vnfs::directory::ListDirOptions::new().with_recursive(true).with_fields(vnfs::directory::Attributes::MODE));
}
```

```compile_fail,E0599
use vnfs::files::{Vfsi, VfsiExt};
fn visit_walk_with_options(fs: &impl Vfsi) {
    let _ = fs.visit_walk_with_options("/", vnfs::directory::ListDirOptions::new(), |_| Ok(std::ops::ControlFlow::Continue(())));
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn listdir(fs: &impl Vfsi) {
    let _ = fs.listdir("/", vnfs::directory::ListDirOptions::new(), |_| {
        Ok(vnfs::directory::WalkControl::Continue)
    });
}
```

```compile_fail,E0599
use vnfs::files::Vfsi;
fn stream_with_options(fs: &impl Vfsi) {
    let _ = fs.stream_with_options("/file", vnfs::files::StreamOptions::new(), |_, _| Ok(std::ops::ControlFlow::Continue(())));
}
```

Vector-only generic code needs no extension trait:

```no_run
use vnfs::files::{Vfsi, ReadOp, ReadOptions};
fn vector_only(fs: &impl Vfsi) -> vnfs::VecResult<vnfs::files::ReadOutput> {
    fs.vread([ReadOp::whole("/file-1"), ReadOp::whole("/file-2")], ReadOptions::new())
}
```


Backend construction is not republished by the application crate:

```compile_fail
use vnfs::backend::rpc::RpcClient;
```

Read-result fields cannot be independently mutated:

```compile_fail
let mut result = vnfs::files::ReadOutput::owned(0, vec![1], true);
result.bytes_read = 100;
```

Filesystem operations require the portable traits; internal dispatch is private.

```compile_fail
fn read_without_trait(fs: &vnfs::nfs::NfsClient) {
    fs.vread([vnfs::files::ReadOp::path("/file")], vnfs::files::ReadOptions::new());
}
```

```compile_fail
fn internal_dispatch(fs: &vnfs::nfs::NfsClient) {
    fs.vopen_impl(&[]);
}
```

Removal dispatch stays private; applications use `Vfsi::vremove`.

```compile_fail
use vnfs::files::Vfsi;
fn removal_backend(fs: &vnfs::nfs::NfsClient) {
    fs.vremove_impl(&["/file"], false, Default::default());
}
```

File I/O requires an explicit client adapter; handles expose lifecycle only.

```compile_fail
fn read_direct(file: vnfs::nfs::NfsFile) {
    fn reader(_: impl std::io::Read) {}
    reader(file);
}
```

```compile_fail
fn metadata_direct(file: &vnfs::nfs::NfsFile) { let _ = file.attrs(); }
```

Destructive initialization is explicit.

```compile_fail
fn empty(fs: &vnfs::nfs::NfsClient) { let _ = fs.ensure_empty_dir("/data"); }
```


Portable reads keep native result types private.

```compile_fail,E0603
use vnfs::ReadIntoResult;
```

```compile_fail,E0432
use vnfs::files::ReadIntoResult;
```

Portable writes do not expose native preparation storage or path creation.

```compile_fail,E0308
fn native_storage<H>(op: vnfs::files::WriteOp<'_, H>) {
    let _: vfsi_core::internal::WriteRequest<&H, &[u8], u64, ()> = op;
}
```

```compile_fail,E0599
fn prepare<H>(op: vnfs::files::WriteOp<'_, H>) { let _ = op.borrowed(); }
```

Policy fields are configured only through builders.

```compile_fail,E0616
let mut op = vnfs::files::OpenOp::new("/file", vnfs::files::OpenFlags::READ);
op.path = "/other".into();
```

```compile_fail,E0616
let mut limits = vnfs::files::ResourceLimits::new();
limits.max_read_bytes = 0;
```

```compile_fail,E0308
let _ = vnfs::files::ResourceLimits::new().with_stream_chunk_size(0);
```

```compile_fail,E0616
let mut options = vnfs::directory::RemoveOptions::new();
options.retries = 0;
```

```compile_fail,E0616
let mut policy = vnfs::nfs::NfsRecoveryPolicy::new();
policy.reconnect_attempts = 0;
```

Ordering policy compares immutable entries; it cannot replace validated paths:

```compile_fail,E0594
use vnfs::files::{Vfsi, VfsiExt};
use vnfs::directory::{DirEntry, ListDirOptions, WalkControl};
fn rewrite(fs: &impl Vfsi, replacement: DirEntry) {
    let _ = fs.walk_tree_ordered("/", ListDirOptions::new(),
        |a, b| { *a = replacement.clone(); a.path().cmp(b.path()) },
        |_| true, |_, _| Ok(WalkControl::Continue));
}
```

Directory mutation is submitted to the client's portable vector engine:

```compile_fail,E0599
use vnfs::files::VfsiExt;
fn bypass_client(dir: &vnfs::nfs::NfsDir) { let _ = dir.remove_contents(); }
```

```compile_fail,E0599
use vnfs::{Vfsi, VfsiExt};
fn removed_directory_open(fs: &impl Vfsi) {
    let _ = fs.open_dir_handle("/dir");
}
```

```compile_fail,E0599
use vnfs::{Vfsi, VfsiExt};
fn removed_contents_handle<C: Vfsi>(fs: &C, dir: &C::Dir) {
    let _ = fs.remove_dir_contents_handle(dir);
}
```

```compile_fail,E0599
use vnfs::{directory::RemoveOptions, Vfsi, VfsiExt};
fn removed_contents_handle_options<C: Vfsi>(fs: &C, dir: &C::Dir) {
    let _ = fs.remove_dir_contents_handle_with_options(dir, RemoveOptions::new());
}
```

Path-only mapping cannot claim that an arbitrary client owns its namespace:

```compile_fail,E0432
use vnfs::helpers::MountSession;
```

Streaming callbacks use the same control type as directory visitors:

```compile_fail,E0308
use vnfs::files::{Vfsi, VfsiExt};
fn bool_callback(fs: &impl Vfsi) { let _ = fs.stream("/file", |_, _| Ok(false)); }
```

Standard I/O has one opaque adapter, obtained through `VfsiExt::std_io`.
```compile_fail,E0599
use vnfs::files::{Vfsi, VfsiExt};
fn custom_cursor<C: Vfsi>(fs: &C, file: &C::File) {
    let _ = fs.std_io(file).position();
}
```

Native owned handles provide ownership and cleanup; I/O uses the client:

```compile_fail,E0277
fn read<F: vfsi_sync::backend::HandleBackend>(file: &mut vfsi_sync::OpenFile<F>) {
    let _ = std::io::Read::read(file, &mut [0]);
}
```

```compile_fail,E0277
fn write<F: vfsi_sync::backend::HandleBackend>(file: &mut vfsi_sync::OpenFile<F>) {
    let _ = std::io::Write::write(file, b"data");
}
```

```compile_fail,E0277
fn seek<F: vfsi_sync::backend::HandleBackend>(file: &mut vfsi_sync::OpenFile<F>) {
    let _ = std::io::Seek::seek(file, std::io::SeekFrom::Start(0));
}
```

```compile_fail,E0599
fn positional_read<F: vfsi_sync::backend::HandleBackend>(file: &vfsi_sync::OpenFile<F>) {
    let _ = file.read_at(&mut [0], 0);
}
```

The removed client-bound builder and single-request helper remain unavailable:

```compile_fail,E0599
use vnfs::files::{Vfsi, VfsiExt};
fn client_builder(fs: &impl Vfsi) {
    let _ = fs.open_options();
}
```

```compile_fail,E0599
use vnfs::files::{OpenFlags, OpenOp, Vfsi, VfsiExt};
fn removed_single_request(fs: &impl Vfsi) {
    let _ = fs.open_op(OpenOp::new("/file", OpenFlags::READ));
}
```

Path mapping helpers have one canonical namespace:

```compile_fail,E0603
use vnfs::nfs::mount::PathMapper;
```

```compile_fail,E0603
use vnfs::nfs::mount::ResolvePath;
```

Causes are standard I/O errors without input indices. Attribution belongs to
the separate opaque indexed wrapper:

```compile_fail,E0616
let mut error = vnfs::error::IndexedError::at(0, vnfs::Error::from_raw_os_error(2));
error.index = Some(9);
```

```compile_fail,E0609
let mut error = vnfs::Error::from_raw_os_error(2);
error.index = Some(9);
```

## Nonzero batch sizes, chunk sizes, and worker counts

```compile_fail
use vnfs::helpers::TransferOptions;
TransferOptions::new().with_batch_size(0);
```

```compile_fail
use vnfs::helpers::TransferOptions;
TransferOptions::new().with_chunk_size(0);
```

```compile_fail
use vnfs::helpers::TreeBuilder;
TreeBuilder::new().batch_size(0);
```

```compile_fail,E0308
use vnfs::nfs::NfsReadPoolOptions;
NfsReadPoolOptions::new().with_worker_count(0);
```
