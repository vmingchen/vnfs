use crate::api::{Attributes, DepthLimit, ResourceLimits};
use std::num::{NonZeroU8, NonZeroUsize};

/// Admission decision for a directory page, before recursive descent.
/// Pruned paths must name directories in this page. They remain visible in
/// the page but are never opened or listed by the recursive visitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListDirControl {
    Continue,
    Stop,
    Prune(Vec<std::path::PathBuf>),
}

impl From<std::ops::ControlFlow<()>> for ListDirControl {
    fn from(value: std::ops::ControlFlow<()>) -> Self {
        match value {
            std::ops::ControlFlow::Continue(()) => Self::Continue,
            std::ops::ControlFlow::Break(()) => Self::Stop,
        }
    }
}

packed_flags!(VisitFlags, u8, 0,
    recursive set_recursive 0,
    truncate set_truncate 1,
    entries_unlimited set_entries_unlimited 2,
    bytes_unlimited set_bytes_unlimited 3,
    no_follow set_no_follow 4,
    no_follow_final set_no_follow_final 5,
);

/// Metadata and limits for collecting directories or visiting pages.
///
/// Pass an [`Attributes`] mask directly to the `VfsiExt` listing and tree
/// helpers when only the selected fields differ from the defaults.
/// Use [`WalkOptions::tree`] for recursive event walks.
/// `VfsiExt` list helpers always return immediate children. Tree helpers and
/// `walk_ordered` always recurse. Other walks default to immediate children.
/// Collection retains native batching. Page callbacks receive one owned page at a time.
/// Unspecified budgets inherit the client's resource limits.
/// Use [`Self::with_allow_symlink_components`] to control symlinks in the path.
/// For a metadata query, [`crate::api::AttrsOptions::with_follow_final_symlink`]
/// controls only the final component.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use = "configuration and requests have no effect until used"]
pub struct ListDirOptions {
    flags: VisitFlags,
    page_size: Option<NonZeroU8>,
    entries: Option<NonZeroUsize>,
    bytes: Option<NonZeroUsize>,
    depth: Option<DepthLimit>,
    fields: Option<Attributes>,
    required: Attributes,
}

impl From<Attributes> for ListDirOptions {
    fn from(fields: Attributes) -> Self {
        Self::new().with_fields(fields)
    }
}

impl ListDirOptions {
    /// Explicitly disable entry, path-byte and depth limits. This can permit
    /// unbounded collection or traversal; prefer finite application budgets.
    pub const fn unlimited() -> Self {
        let mut flags = VisitFlags(0);
        flags.set_entries_unlimited(true);
        flags.set_bytes_unlimited(true);
        Self {
            flags,
            page_size: None,
            entries: None,
            bytes: None,
            depth: Some(DepthLimit::unlimited()),
            fields: None,
            required: Attributes::empty(),
        }
    }
    pub const fn new() -> Self {
        Self {
            flags: VisitFlags(0),
            page_size: None,
            entries: None,
            bytes: None,
            depth: None,
            fields: None,
            required: Attributes::empty(),
        }
    }
    /// Recursive listing with inherited client budgets.
    pub const fn tree() -> Self {
        Self::new().with_recursive(true)
    }

    /// Control recursion for `walk`, `walk_with_errors`, `walk_entries`,
    /// `walk_pages` and `vwalk_pages_each`. Page walks and tree listings
    /// never descend through entry symlinks. For event walks, see
    /// [`WalkOptions::with_follow_links`].
    pub const fn with_recursive(mut self, value: bool) -> Self {
        self.flags.set_recursive(value);
        self
    }
    /// Whether resolving an input directory path may follow symlinks (default:
    /// true). False requires no-follow resolution, including parent components.
    /// Backends unable to guarantee it return `Unsupported`. For recursive
    /// page walks and tree listings, local and NFS backends allow symlinks
    /// only in ancestors of the root. Event walks have separate options for
    /// following the root and descendant symlinks.
    pub const fn with_allow_symlink_components(mut self, value: bool) -> Self {
        self.flags.set_no_follow(!value);
        self
    }
    /// Hint how many entries to request per directory page (default and maximum 128).
    ///
    /// Native clients may return fewer entries, including a one-entry probe
    /// at the start of a walk. The path-only fallback may return more.
    /// Use [`Self::with_max_entries`] to limit the total across all roots.
    pub const fn with_page_size(mut self, size: NonZeroUsize) -> Self {
        // The default is also the cap. Store only smaller overrides.
        self.page_size = if size.get() < Self::MAX_PAGE_SIZE {
            NonZeroU8::new(size.get() as u8)
        } else {
            None
        };
        self
    }

    const MAX_PAGE_SIZE: usize = 128;

    /// Effective page-size hint after applying the native cap.
    pub const fn page_size(self) -> usize {
        match self.page_size {
            Some(size) => size.get() as usize,
            None => Self::MAX_PAGE_SIZE,
        }
    }

    /// Share one entry budget across all roots and pages in a single call.
    /// Each manual `vlist_pages_each` call starts a new budget. Use
    /// [`Self::remaining_after`] to account for previously collected entries.
    pub const fn with_max_entries(mut self, value: usize) -> Self {
        self.entries = match value.checked_add(1) {
            Some(encoded) => NonZeroUsize::new(encoded),
            None => None,
        };
        self.flags.set_entries_unlimited(value == usize::MAX);
        self
    }
    /// Shared path-byte budget. Recursive visiting also charges root paths.
    pub const fn with_max_path_bytes(mut self, value: usize) -> Self {
        self.bytes = match value.checked_add(1) {
            Some(encoded) => NonZeroUsize::new(encoded),
            None => None,
        };
        self.flags.set_bytes_unlimited(value == usize::MAX);
        self
    }
    /// Root listing is depth 0; depth 1 also lists immediate subdirectories.
    /// In recursive mode, encountering a directory beyond this limit is an
    /// error unless `truncate_at_max_depth(true)` is selected. Shallow mode
    /// ignores depth settings and intentionally visits only immediate children.
    /// Use a checked finite depth or explicitly select an unlimited depth.
    pub const fn with_max_depth(mut self, value: DepthLimit) -> Self {
        self.depth = Some(value);
        self
    }
    /// Intentionally stop descending at the depth limit instead of failing.
    pub const fn with_truncate_at_max_depth(mut self, value: bool) -> Self {
        self.flags.set_truncate(value);
        self
    }
    /// Select metadata returned with directory pages, without per-entry stat
    /// calls. Defaults to common stat fields. MODE is always requested for
    /// traversal; backends may return additional fields or omit unsupported ones.
    pub const fn with_fields(mut self, value: Attributes) -> Self {
        self.fields = Some(value);
        self
    }
    /// Add mandatory fields. The first explicit selection replaces the default
    /// stat projection. Required fields take precedence over optional fields.
    /// Raw Vfsi calls request the union and leave validation to the caller.
    pub fn require(mut self, fields: Attributes) -> Self {
        self.fields.get_or_insert(Attributes::empty());
        self.required |= fields;
        self
    }
    /// Add best-effort fields without requiring backend support. The first
    /// explicit selection replaces the default stat projection. MODE is always
    /// requested. Check `entry.attrs().contains(fields)` before use.
    pub fn optional(mut self, fields: Attributes) -> Self {
        self.fields = Some(self.fields.unwrap_or_default() | fields);
        self
    }
    /// Require these fields on every entry returned by VfsiExt, before
    /// delivering the page. Raw Vfsi calls only request the combined mask.
    pub const fn with_required_fields(mut self, fields: Attributes) -> Self {
        self.required = fields;
        self
    }
    /// Require every requested field on each `VfsiExt` entry, including `MODE`.
    /// Raw `Vfsi` operations leave validation to the caller.
    /// Call this after selecting fields. Later additions remain optional.
    pub fn require_all(self) -> Self {
        self.with_required_fields(self.fields())
    }
    pub const fn required_fields(self) -> Attributes {
        self.required
    }
    pub(super) fn check_entries(self, listing: &super::DirectoryListing) -> crate::IoResult<()> {
        if !self.required.is_empty() {
            for entry in &listing.entries {
                entry.attrs().require(self.required)?;
            }
        }
        Ok(())
    }
    /// Reserve already retained entries and path bytes against this client's
    /// limits. Exhaustion gives zero, unbounded dimensions remain unbounded.
    pub fn remaining_after(
        self,
        limits: ResourceLimits,
        entries: usize,
        path_bytes: usize,
    ) -> Self {
        let options = self.resolve(limits);
        let remaining = |limit: usize, used| {
            if limit == usize::MAX {
                limit
            } else {
                limit.saturating_sub(used)
            }
        };
        options
            .with_max_entries(remaining(options.max_entries().expect("resolved"), entries))
            .with_max_path_bytes(remaining(
                options.max_path_bytes().expect("resolved"),
                path_bytes,
            ))
    }
    pub const fn recursive(self) -> bool {
        self.flags.recursive()
    }
    pub const fn allow_symlink_components(self) -> bool {
        !self.flags.no_follow()
    }
    pub(crate) const fn without_following_final_symlink(mut self) -> Self {
        self.flags.set_no_follow_final(true);
        self
    }
    /// Whether opening a directory page may follow its final symlink.
    #[doc(hidden)]
    pub const fn allow_final_symlink(self) -> bool {
        self.allow_symlink_components() && !self.flags.no_follow_final()
    }
    pub fn fields(self) -> Attributes {
        self.fields.unwrap_or_else(Attributes::stat) | Attributes::MODE | self.required
    }
    /// Configured override; `None` inherits the client's entry budget.
    pub fn max_entries(self) -> Option<usize> {
        if self.flags.entries_unlimited() {
            Some(usize::MAX)
        } else {
            self.entries.map(|v| v.get() - 1)
        }
    }
    /// Configured override; `None` inherits the client's path-byte budget.
    pub fn max_path_bytes(self) -> Option<usize> {
        if self.flags.bytes_unlimited() {
            Some(usize::MAX)
        } else {
            self.bytes.map(|v| v.get() - 1)
        }
    }
    /// Configured override; `None` inherits the client's descent limit.
    pub const fn max_depth(self) -> Option<DepthLimit> {
        self.depth
    }
    pub fn max_entries_or(self, default: usize) -> usize {
        self.max_entries().unwrap_or(default)
    }
    pub fn max_path_bytes_or(self, default: usize) -> usize {
        self.max_path_bytes().unwrap_or(default)
    }
    pub fn max_depth_or(self, default: DepthLimit) -> DepthLimit {
        self.max_depth().unwrap_or(default)
    }
    pub const fn truncate_at_max_depth(self) -> bool {
        self.flags.truncate()
    }
    /// Apply client defaults while preserving explicit zero and unlimited budgets.
    pub fn resolve(mut self, limits: ResourceLimits) -> Self {
        let entries = self.max_entries_or(limits.max_directory_entries());
        let bytes = self.max_path_bytes_or(limits.max_directory_path_bytes());
        self.depth = Some(self.max_depth_or(limits.max_walk_depth()));
        self.with_max_entries(entries).with_max_path_bytes(bytes)
    }
    /// Resolve a recursive traversal against the client's defaults.
    pub fn walk_options(self, limits: ResourceLimits) -> Self {
        self.with_recursive(true).resolve(limits)
    }
    /// Resolve a shallow listing against the client's defaults.
    pub fn directory_options(self, limits: ResourceLimits) -> Self {
        self.with_recursive(false).resolve(limits)
    }
}

packed_flags!(WalkFlags, u8, 0,
    enter_leave set_enter_leave 0,
    sort_by_name set_sort_by_name 1,
    include_root set_include_root 2,
    contents_first set_contents_first 3,
    follow_links set_follow_links 4,
    follow_root_links set_follow_root_links 5,
    same_file_system set_same_file_system 6,
);

/// Entry and path-byte limits for a walk. Unspecified dimensions are unlimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct WalkBudget {
    pub(super) entries: usize,
    pub(super) bytes: usize,
}

impl Default for WalkBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl WalkBudget {
    /// Start with both limits explicitly unlimited.
    pub const fn new() -> Self {
        Self {
            entries: usize::MAX,
            bytes: usize::MAX,
        }
    }
    /// Limit directory entries, including directories.
    pub const fn with_max_entries(mut self, entries: usize) -> Self {
        self.entries = entries;
        self
    }
    /// Limit the combined length of the entries' paths.
    pub const fn with_max_path_bytes(mut self, bytes: usize) -> Self {
        self.bytes = bytes;
        self
    }
}

/// Choose [`Self::shallow`] for immediate children or [`Self::tree`] for descendants.
/// Use [`Self::new`] to reuse an existing listing policy.
/// Sorting, lifecycle events, and depth-first policies buffer one bounded
/// listing per active directory. By default links are reported as links.
/// Pass these options to [`super::VfsiExt::walk`]. For paged listings with
/// [`super::Vfsi::vwalk_pages_each`], pass [`ListDirOptions`] directly.
///
/// ```
/// use vfsi_core::api::{Attributes, WalkOptions};
///
/// let options = WalkOptions::tree().with_fields(Attributes::SIZE).with_sort_by_name(true);
/// assert!(options.sort_by_name());
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use = "configuration and requests have no effect until used"]
pub struct WalkOptions {
    pub(super) peak: Option<WalkBudget>,
    listing: ListDirOptions,
    flags: WalkFlags,
    min_depth: usize,
    max_entry_depth: Option<usize>,
    max_open: Option<NonZeroUsize>,
}
impl WalkOptions {
    /// Walk an arbitrarily large tree with a bounded pending frontier.
    ///
    /// Use the client's directory entry and path-byte limits for pending
    /// entries instead of cumulative totals. Depth limits still apply.
    /// This selects buffered walking, like [`Self::with_peak_budget`].
    pub const fn bounded_tree(limits: ResourceLimits) -> Self {
        Self::tree()
            .with_total_budget(WalkBudget::new())
            .with_peak_budget(
                WalkBudget::new()
                    .with_max_entries(limits.max_directory_entries())
                    .with_max_path_bytes(limits.max_directory_path_bytes()),
            )
    }

    /// Walk descendants using client budgets. The default presentation
    /// emits entries in backend order without buffering for sorting.
    pub const fn tree() -> Self {
        Self::new(ListDirOptions::tree())
    }

    /// Visit immediate children only, using client budgets.
    pub const fn shallow() -> Self {
        Self::new(ListDirOptions::new())
    }

    /// Choose whether to descend into child directories.
    pub const fn with_recursive(mut self, recursive: bool) -> Self {
        self.listing = self.listing.with_recursive(recursive);
        self
    }

    /// Choose whether directory opens may follow symlink components.
    ///
    /// Setting this to `false` while enabling [`Self::with_follow_links`] or
    /// [`Self::with_follow_root_links`] makes the walk return `InvalidInput`.
    pub const fn with_allow_symlink_components(mut self, allow: bool) -> Self {
        self.listing = self.listing.with_allow_symlink_components(allow);
        self
    }

    /// Require these fields on every delivered entry.
    pub const fn with_required_fields(mut self, fields: Attributes) -> Self {
        self.listing = self.listing.with_required_fields(fields);
        self
    }

    /// Require all fields selected so far.
    pub fn require_all(mut self) -> Self {
        self.listing = self.listing.require_all();
        self
    }

    /// Replace both cumulative listing limits. Client defaults apply until overridden.
    pub const fn with_total_budget(self, budget: WalkBudget) -> Self {
        self.with_max_entries(budget.entries)
            .with_max_path_bytes(budget.bytes)
    }

    /// Bound the pending DFS entries and their path bytes, including pending
    /// postorder visits. Consuming entries releases capacity for later listings.
    /// This selects buffered walking and leaves the cumulative limits intact.
    /// For long walks use `.with_total_budget(WalkBudget::new())` as well.
    pub const fn with_peak_budget(mut self, budget: WalkBudget) -> Self {
        self.peak = Some(budget);
        self
    }

    /// Override the client's entry budget.
    pub const fn with_max_entries(mut self, entries: usize) -> Self {
        self.listing = self.listing.with_max_entries(entries);
        self
    }

    /// Override the client's path byte budget.
    pub const fn with_max_path_bytes(mut self, bytes: usize) -> Self {
        self.listing = self.listing.with_max_path_bytes(bytes);
        self
    }

    /// Select the metadata requested for each entry.
    pub const fn with_fields(mut self, fields: Attributes) -> Self {
        self.listing = self.listing.with_fields(fields);
        self
    }

    /// Apply a depth limit without changing the handling of deeper paths.
    pub const fn with_max_depth(mut self, depth: DepthLimit) -> Self {
        self.listing = self.listing.with_max_depth(depth);
        self
    }

    /// Stop descent at the depth limit instead of failing on deeper paths.
    pub const fn with_truncate_at_max_depth(mut self, truncate: bool) -> Self {
        self.listing = self.listing.with_truncate_at_max_depth(truncate);
        self
    }

    /// Configure presentation for a shallow or recursive listing.
    pub const fn new(listing: ListDirOptions) -> Self {
        Self {
            listing,
            flags: WalkFlags(0),
            peak: None,
            min_depth: 0,
            max_entry_depth: None,
            max_open: None,
        }
    }
    /// Replace shared listing policy without changing presentation settings.
    pub const fn with_listing_options(mut self, listing: ListDirOptions) -> Self {
        self.listing = listing;
        self
    }
    pub const fn listing_options(self) -> ListDirOptions {
        self.listing
    }
    /// Include directory Enter/Leave events, including the root.
    pub const fn with_enter_leave(mut self, value: bool) -> Self {
        self.flags.set_enter_leave(value);
        self
    }
    /// Buffer and sort each directory by filename before emitting its events.
    pub const fn with_sort_by_name(mut self, value: bool) -> Self {
        self.flags.set_sort_by_name(value);
        self
    }
    /// Emit the root at depth zero, including a file or link root.
    pub const fn with_include_root(mut self, value: bool) -> Self {
        self.flags.set_include_root(value);
        self
    }
    pub const fn include_root(self) -> bool {
        self.flags.include_root()
    }
    /// Emit one Entry per directory after its children. Lifecycle events take precedence.
    pub const fn with_contents_first(mut self, value: bool) -> Self {
        self.flags.set_contents_first(value);
        self
    }
    pub const fn contents_first(self) -> bool {
        self.flags.contents_first()
    }
    /// Follow descendant symlinks and detect ancestor loops by filesystem and file ID.
    /// This allows traversal outside the starting directory. The root has its own policy.
    pub const fn with_follow_links(mut self, value: bool) -> Self {
        self.flags.set_follow_links(value);
        self
    }
    pub const fn follow_links(self) -> bool {
        self.flags.follow_links()
    }
    /// Follow a symlink supplied as the root. Descendant links have their own policy.
    pub const fn with_follow_root_links(mut self, value: bool) -> Self {
        self.flags.set_follow_root_links(value);
        self
    }
    pub const fn follow_root_links(self) -> bool {
        self.flags.follow_root_links()
    }
    /// Report mount points but prune directories with a different filesystem ID.
    pub const fn with_same_file_system(mut self, value: bool) -> Self {
        self.flags.set_same_file_system(value);
        self
    }
    pub const fn same_file_system(self) -> bool {
        self.flags.same_file_system()
    }
    /// Hide shallower events without pruning their descendants or waiving budgets.
    pub const fn with_min_depth(mut self, depth: usize) -> Self {
        self.min_depth = depth;
        self
    }
    pub const fn min_depth(self) -> usize {
        self.min_depth
    }
    /// Include entries through this depth and never list directories at the boundary.
    /// Unlike the descent budget, zero visits only the root when enabled.
    pub const fn with_max_entry_depth(mut self, depth: usize) -> Self {
        self.max_entry_depth = Some(depth);
        self
    }
    pub const fn max_entry_depth(self) -> Option<usize> {
        self.max_entry_depth
    }
    /// Bound retained child cursors between directory pages. Excess paths are reopened
    /// under the walk's symlink policy and may fail after a rename. Backends
    /// manage their own transient descriptors while reading a directory.
    pub const fn with_max_open(mut self, count: NonZeroUsize) -> Self {
        self.max_open = Some(count);
        self
    }
    pub const fn max_open(self) -> Option<NonZeroUsize> {
        self.max_open
    }
    pub(super) fn buffered(self) -> bool {
        self.peak.is_some()
            || self.flags != WalkFlags(0)
            || self.max_entry_depth.is_some()
            || self.max_open.is_some()
    }
    pub const fn enter_leave(self) -> bool {
        self.flags.enter_leave()
    }
    pub const fn sort_by_name(self) -> bool {
        self.flags.sort_by_name()
    }
}
impl From<ListDirOptions> for WalkOptions {
    fn from(listing: ListDirOptions) -> Self {
        Self::new(listing)
    }
}

#[cfg(test)]
mod option_layout_tests {
    use super::*;
    #[test]
    fn bounded_tree_only_charges_pending_entries() {
        let limits = ResourceLimits::default()
            .with_max_directory_entries(3)
            .with_max_directory_path_bytes(71);
        assert_eq!(
            WalkOptions::bounded_tree(limits),
            WalkOptions::tree()
                .with_total_budget(WalkBudget::new())
                .with_peak_budget(
                    WalkBudget::new()
                        .with_max_entries(3)
                        .with_max_path_bytes(71)
                )
        );
    }

    #[allow(dead_code)]
    struct PreviousLayout {
        recursive: bool,
        entries: Option<usize>,
        bytes: Option<usize>,
        depth: Option<usize>,
        truncate: bool,
        fields: Option<Attributes>,
    }
    #[test]
    fn explicit_field_profiles_are_additive_and_order_independent() {
        let must = Attributes::file_type() | Attributes::SIZE;
        let extra = Attributes::MTIME | Attributes::SIZE;
        let a = ListDirOptions::new().require(must).optional(extra);
        let b = ListDirOptions::new()
            .optional(extra)
            .require(Attributes::SIZE)
            .require(Attributes::MODE);
        for selection in [a, b] {
            assert_eq!(selection.fields(), must | extra);
            assert_eq!(selection.required_fields(), must);
        }
        assert!(
            Attributes::unix_stat().contains(Attributes::timestamps() | Attributes::disk_usage())
        );
    }

    #[test]
    fn page_size_can_return_to_default_without_changing_the_budget() {
        let defaults = ListDirOptions::new().with_max_entries(7);
        let small = defaults.with_page_size(NonZeroUsize::MIN);
        assert_eq!(small.page_size(), 1);
        assert_eq!(small.with_page_size(NonZeroUsize::MAX), defaults);
    }

    #[test]
    fn compact_traversal_options_preserve_zero_overrides_and_independent_bits() {
        assert_eq!(std::mem::size_of::<VisitFlags>(), 1);
        assert!(std::mem::size_of::<ListDirOptions>() < std::mem::size_of::<PreviousLayout>());
        let limits = ResourceLimits::new()
            .with_max_directory_entries(usize::MAX)
            .with_max_directory_path_bytes(13)
            .with_max_walk_depth(crate::api::DepthLimit::new(3).expect("finite depth"));
        let inherited = ListDirOptions::new().walk_options(limits);
        assert!(ListDirOptions::new().allow_symlink_components());
        assert_eq!(
            inherited.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
            limits
                .walk_options()
                .max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES)
        );
        assert_eq!(
            inherited.max_depth_or(Default::default()).get(),
            limits.walk_options().max_depth_or(Default::default()).get()
        );
        assert_eq!(
            inherited.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
            13
        );
        for value in [0, 1, 200, usize::MAX] {
            let options = ListDirOptions::new()
                .with_max_entries(value)
                .with_max_path_bytes(value)
                .with_max_depth(if value == usize::MAX {
                    crate::api::DepthLimit::unlimited()
                } else {
                    crate::api::DepthLimit::new(value).expect("finite depth")
                })
                .with_recursive(true)
                .with_allow_symlink_components(false)
                .with_truncate_at_max_depth(true)
                .with_fields(Attributes::SIZE);
            let walk = options.walk_options(limits);
            assert_eq!(
                walk.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
                value
            );
            assert_eq!(walk.fields(), options.fields());
            assert!(!walk.allow_symlink_components());
            assert_eq!(
                walk.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
                value
            );
            assert_eq!(walk.max_depth_or(Default::default()).get(), value);
            assert!(walk.truncate_at_max_depth());
            assert!(options.recursive());
            assert!(!options.allow_symlink_components());
            assert_eq!(options.fields(), Attributes::SIZE | Attributes::MODE);
            let changed = options
                .with_recursive(false)
                .with_truncate_at_max_depth(false);
            let changed = changed.with_allow_symlink_components(true);
            assert!(!changed.recursive());
            assert!(changed.allow_symlink_components());
            assert!(!changed.walk_options(limits).truncate_at_max_depth());
            assert_eq!(
                changed
                    .directory_options(limits)
                    .max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
                value
            );
            let zero = changed
                .with_max_entries(0)
                .with_max_path_bytes(0)
                .with_max_depth(crate::api::DepthLimit::new(0).expect("finite depth"));
            assert_eq!(
                zero.walk_options(limits)
                    .max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
                0
            );
            assert_eq!(
                zero.walk_options(limits)
                    .max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
                0
            );
            assert_eq!(
                zero.walk_options(limits)
                    .max_depth_or(Default::default())
                    .get(),
                0
            );
        }
        assert_eq!(
            ListDirOptions::unlimited()
                .walk_options(limits)
                .max_depth_or(Default::default())
                .get(),
            usize::MAX
        );
        eprintln!(
            "ListDirOptions: {} -> {} bytes",
            std::mem::size_of::<PreviousLayout>(),
            std::mem::size_of::<ListDirOptions>()
        );
    }
}
