# Option type checks

```compile_fail
use vfsi_core::api::AttrsOptions;
AttrsOptions::new().with_follow_symlinks(false);
```

```compile_fail
#![deny(unused_must_use)]
use vfsi_core::api::ReadOptions;
let options = ReadOptions::new();
options.with_max_total_bytes(std::num::NonZeroUsize::new(4096).unwrap());
```

```compile_fail
use vfsi_core::api::ReadOptions;
ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(0));
```

```compile_fail
use vfsi_core::api::StreamOptions;
let options = StreamOptions::new().with_chunk_size(0);
```

```compile_fail
use vfsi_core::api::ListDirOptions;
ListDirOptions::new().with_follow_symlinks(false);
```

```compile_fail
use vfsi_core::api::ListDirOptions;
ListDirOptions::new().with_sort_by_name(true);
```

```compile_fail
use vfsi_core::api::{Vfsi, WalkOptions, ListDirOptions};
fn invalid(fs: &impl Vfsi) {
    fs.vwalk_pages_each(&["/"], WalkOptions::new(ListDirOptions::new()), |_, _| {
        Ok(std::ops::ControlFlow::Continue(()))
    }).unwrap();
}
```

```compile_fail,E0432
use vfsi_core::api::Error;
```

```compile_fail,E0432
use vfsi_core::VF_CAP_SERVER_COPY;
```

```compile_fail,E0599
use vfsi_core::api::{Vfsi, VfsiExt, ReadOptions};
fn old(fs: &impl Vfsi) {
    let _ = fs.vread_with_each(&["a"], ReadOptions::default());
}
```

```compile_fail,E0599
use vfsi_core::api::{Vfsi, VfsiExt, OpenOptions};
fn old(fs: &impl Vfsi) {
    let _ = fs.vopen_with_each(&["a"], OpenOptions::default());
}
```
