//! Collect path-ordered filer rows into immediate-child listings.
use super::*;
use api::{DirEntry, DirectoryListing};
use vfsi_core::internal::TraversalBudget;

const PAGE: u32 = 512;

impl Remote {
    pub(crate) async fn inventory(
        &mut self,
        root: &Path,
        path: &str,
        limits: ResourceLimits,
    ) -> IoResult<Option<Vec<DirectoryListing>>> {
        if self.recursive_disabled {
            return Ok(None);
        }
        let mut budget = TraversalBudget::new(
            limits.max_directory_entries(),
            limits.max_directory_path_bytes(),
        );
        budget.charge_path(root)?;
        let mut tree = vec![DirectoryListing {
            path: root.to_owned(),
            entries: Vec::new(),
        }];
        let mut parents = HashMap::from([(path.to_owned(), (0, 0))]);
        let mut last = String::new();
        loop {
            let rows = match self
                .with_filer(|peer| recursive_page(peer, path, &last))
                .await
            {
                Ok(Some(rows)) => rows,
                Ok(None) => {
                    self.recursive_disabled = true;
                    return Ok(None);
                }
                // A scoped token can authorize ListEntries but deny this RPC.
                // Retry ordinary pages with the same credentials, as for stores
                // without a recursive index and remote mounts.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::Unsupported | ErrorKind::PermissionDenied
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            if last.is_empty() {
                // A prefix scan cannot distinguish empty, missing or non-directory roots.
                self.check_directory(path).await?;
            }
            let done = rows.len() < PAGE as usize;
            for (directory, e) in rows {
                // Trust only previously observed directories. A prefix scan can
                // include orphan keys after deletion or under an expired parent.
                let Some(&(parent, depth)) = parents.get(&directory) else {
                    return Ok(None);
                };
                let child = tree[parent].path.join(&e.name);
                budget.charge(&child)?;
                let key = format!("{}/{}", directory.trim_end_matches('/'), e.name);
                if key <= last {
                    return Err(ErrorKind::InvalidData.into());
                }
                last = key;
                let attrs = attributes(
                    FileOperand::Cwd,
                    api::ListDirOptions::new().fields(),
                    &e,
                    false,
                )?;
                if e.is_directory {
                    if depth >= limits.max_walk_depth().get() {
                        return Err(ErrorKind::FileTooLarge.into());
                    }
                    budget.charge_path(&child)?;
                    parents.insert(last.clone(), (tree.len(), depth + 1));
                    tree.push(DirectoryListing {
                        path: child.clone(),
                        entries: Vec::new(),
                    });
                }
                tree[parent]
                    .entries
                    .push(DirEntry::new(child, vfsi_core::metadata_from_attrs(attrs)));
            }
            if done {
                return Ok(Some(tree));
            }
        }
    }
}

async fn recursive_page(
    mut peer: pool::Filer,
    path: &str,
    after: &str,
) -> IoResult<Option<Vec<(String, Entry)>>> {
    let mut response = match peer
        .list_entries_recursive(pb::ListEntriesRecursiveRequest {
            directory: path.to_owned(),
            start_from: after.to_owned(),
            limit: PAGE,
            chunks_as_etag: true,
            ..Default::default()
        })
        .await
    {
        Ok(response) => response.into_inner(),
        Err(e) if never_supported(&e) => return Ok(None),
        Err(e) => return Err(status(e)),
    };
    let mut rows = Vec::new();
    loop {
        let row = match response.message().await {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(Some(rows)),
            Err(e) if never_supported(&e) => return Ok(None),
            Err(e) => return Err(status(e)),
        };
        let e = row.entry.ok_or(ErrorKind::InvalidData)?;
        if e.name.contains(['/', '\0'])
            || matches!(e.name.as_str(), "" | "." | "..")
            || rows.len() >= PAGE as usize
        {
            return Err(ErrorKind::InvalidData.into());
        }
        rows.push((row.directory, listing_entry(e)));
    }
}

// Distinguish permanent store-wide refusal from a single remote mount.
// Only decode the relevant fields of google.rpc.Status, Any and ErrorInfo.
fn never_supported(error: &tonic::Status) -> bool {
    use prost::Message;
    #[derive(Message)]
    struct Status {
        #[prost(message, repeated, tag = "3")]
        details: Vec<Detail>,
    }
    #[derive(Message)]
    struct Detail {
        #[prost(string, tag = "1")]
        type_url: String,
        #[prost(bytes, tag = "2")]
        value: Vec<u8>,
    }
    #[derive(Message)]
    struct ErrorInfo {
        #[prost(string, tag = "1")]
        reason: String,
        #[prost(string, tag = "2")]
        domain: String,
    }
    error.code() == tonic::Code::Unimplemented
        && Status::decode(error.details()).is_ok_and(|status| {
            status.details.iter().any(|d| {
                d.type_url == "type.googleapis.com/google.rpc.ErrorInfo"
                    && ErrorInfo::decode(d.value.as_slice()).is_ok_and(|info| {
                        info.domain == "seaweedfs" && info.reason == "RECURSIVE_LISTING_NEVER"
                    })
            })
        })
}
