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
