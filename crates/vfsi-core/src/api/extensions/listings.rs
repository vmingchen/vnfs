use super::{Delivery, DeliveryHistory, DirectoryListing, Path, Vfsi};
use crate::api::Result;

pub(super) fn checked_pages<
    F: Vfsi + ?Sized,
    P: AsRef<Path>,
    C: Into<crate::api::ListDirControl>,
>(
    fs: &F,
    paths: &[P],
    options: crate::api::ListDirOptions,
    mut callback: impl FnMut(usize, DirectoryListing) -> Result<C>,
) -> (bool, crate::VecResult<crate::api::TraversalCompletion>) {
    if paths.is_empty() {
        return (false, Ok(Vec::new()));
    }
    let mut delivered = false;
    let mut history = DeliveryHistory::new(paths.len(), Delivery::Unseen);
    let mut invalid_index = false;
    let mut validate = |index: usize, page: DirectoryListing| {
        let root = paths[index].as_ref();
        let valid_path = if options.recursive() {
            page.path.strip_prefix(root).is_ok_and(|suffix| {
                suffix
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_)))
            })
        } else {
            page.path == root
        };
        if !valid_path
            || page
                .entries
                .iter()
                .any(|entry| !entry.is_child_of(&page.path))
        {
            return Err(crate::internal::errors::invalid_reply(
                "invalid directory visitor page",
            ));
        }
        options.check_entries(&page)?;
        callback(index, page)
    };
    let mut stopped = false;
    let mut outcomes = fs.vwalk_pages_each(paths, options, |index, page| {
        delivered = true;
        // A callback can stop the whole traversal or fail just its own root.
        // Never reenter caller code after either decision for that input.
        if invalid_index || index >= paths.len() {
            invalid_index = true;
            return Err(crate::internal::errors::invalid_reply(
                "invalid visitor root index",
            ));
        }
        let state = &mut history.states()[index];
        if stopped {
            *state = Delivery::Rejected;
            return Ok(crate::api::ListDirControl::Stop);
        }
        if *state == Delivery::Rejected {
            return Err(crate::internal::errors::invalid_reply(
                "directory callback repeated after error",
            ));
        }
        let result = validate(index, page).map(Into::into);
        *state = if let Ok(control) = &result {
            stopped = matches!(control, crate::api::ListDirControl::Stop);
            Delivery::Accepted
        } else {
            Delivery::Rejected
        };
        result
    });
    if invalid_index && outcomes.is_ok() {
        outcomes = Err(crate::internal::errors::invalid_reply(
            "invalid visitor root index",
        ));
    }
    history.check(&mut outcomes);
    (delivered, outcomes)
}

pub(super) struct ShallowListings {
    pub(super) pages: Vec<Option<DirectoryListing>>,
    pub(super) delivered: bool,
    pub(super) outcomes: crate::VecResult<crate::api::TraversalCompletion>,
}

pub(super) fn shallow_pages<F: Vfsi + ?Sized, P: AsRef<Path>>(
    fs: &F,
    paths: &[P],
    options: crate::api::ListDirOptions,
) -> ShallowListings {
    let options = options.directory_options(fs.limits());
    let mut budget = crate::internal::TraversalBudget::new(
        options.max_entries().expect("resolved"),
        options.max_path_bytes().expect("resolved"),
    );
    // The root index identifies a shallow directory even with interleaved
    // pages or duplicate paths. None distinguishes a missing page from empty.
    let mut pages: Vec<Option<DirectoryListing>> = (0..paths.len()).map(|_| None).collect();
    let roots = super::Scratch::new(paths.len(), |i| paths[i].as_ref());
    let (delivered, outcomes) = checked_pages(fs, roots.as_slice(), options, |index, page| {
        for entry in &page.entries {
            budget.charge(entry.path())?;
        }
        match &mut pages[index] {
            Some(listing) => listing.entries.extend(page.entries),
            slot => *slot = Some(page),
        }
        Ok(std::ops::ControlFlow::Continue(()))
    });
    ShallowListings {
        pages,
        delivered,
        outcomes,
    }
}

pub(super) fn complete_listing(
    completion: crate::api::TraversalCompletion,
    page: Option<DirectoryListing>,
) -> Result<DirectoryListing> {
    page.filter(|_| completion == crate::api::TraversalCompletion::Complete)
        .ok_or_else(|| {
            crate::internal::errors::invalid_reply("incomplete collected directory traversal")
        })
}

pub(super) fn collect_shallow<F: Vfsi + ?Sized, P: AsRef<Path>>(
    fs: &F,
    paths: &[P],
    options: crate::api::ListDirOptions,
) -> std::result::Result<Vec<DirectoryListing>, crate::IndexedError> {
    // Strict helpers select backend errors before checking for missing pages.
    let ShallowListings {
        pages, outcomes, ..
    } = shallow_pages(fs, paths, options);
    let outcomes = outcomes.map_err(crate::IndexedError::unattributed)?;
    if outcomes.len() != paths.len() {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("invalid vector outcome count"),
        ));
    }
    let mut listings = Vec::with_capacity(paths.len());
    let mut incomplete = None;
    for (index, (outcome, page)) in outcomes.into_iter().zip(pages).enumerate() {
        let completion =
            outcome.map_err(|error| crate::IndexedError::at(index, error.into_cause()))?;
        match complete_listing(completion, page) {
            Ok(listing) => listings.push(listing),
            Err(error) => {
                incomplete.get_or_insert_with(|| crate::IndexedError::at(index, error));
            }
        }
    }
    incomplete.map_or(Ok(listings), Err)
}

pub(super) fn collect_trees(
    fs: &(impl Vfsi + ?Sized),
    paths: &[impl AsRef<Path>],
    options: crate::api::ListDirOptions,
    trees: &mut [Vec<DirectoryListing>],
) -> crate::BatchResult<()> {
    use crate::VfsiExt;
    let options = options.walk_options(fs.limits());
    let mut budget = crate::internal::TraversalBudget::new(
        options.max_entries().expect("resolved"),
        options.max_path_bytes().expect("resolved"),
    );
    let mut maps = super::Scratch::new(paths.len(), |_| {
        std::collections::HashMap::<std::path::PathBuf, usize>::new()
    });
    let positions = maps.as_mut();
    fs.walk_pages(paths, options, |index, page| {
        let tree = &mut trees[index];
        let positions = &mut positions[index];
        let slot = positions.get(&page.path).copied();
        if slot.is_none() {
            budget.charge_path(&page.path)?;
        }
        for entry in &page.entries {
            budget.charge(entry.path())?;
        }
        if let Some(slot) = slot {
            tree[slot].entries.extend(page.entries);
        } else {
            positions.insert(page.path.clone(), tree.len());
            // Keep the first page's path and entry storage; later pages
            // need only a borrowed lookup to find this directory.
            tree.push(page);
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok(())
}
