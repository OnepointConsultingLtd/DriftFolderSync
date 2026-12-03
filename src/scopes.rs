//! Folders that cover more than one cloud folder ("All my shared drives",
//! "My Drive and shared drives") are run as one internal folder per drive,
//! named "<folder> › <part>". Each behaves like an ordinary folder (full
//! copy or on demand) and follows the parent's settings.

use std::path::PathBuf;

use anyhow::Result;

use crate::config::{Scope, SyncPair};
use crate::drive::DriveClient;
use crate::util::remote_to_local_name;

/// Separates a folder's name from the part of it (one drive) in names.
pub const SEP: &str = " › ";

pub const MY_DRIVE: &str = "My Drive";
pub const SHARED_DRIVES: &str = "Shared drives";
pub const SHARED_WITH_ME: &str = "Shared with me";

/// The configured folder an internal part belongs to.
pub fn parent_name(name: &str) -> &str {
    name.split(SEP).next().unwrap_or(name)
}

/// True if `name` is `folder` or one of its parts.
pub fn belongs_to(name: &str, folder: &str) -> bool {
    parent_name(name) == folder
}

fn part(p: &SyncPair, label: &str, local: PathBuf, scope: Scope, shared_drive: &str) -> SyncPair {
    let mut s = p.clone();
    s.name = format!("{}{SEP}{label}", p.name);
    s.local = local;
    s.scope = scope;
    s.shared_drive = shared_drive.to_string();
    s.remote = "/".into();
    s
}

/// A safe local folder name for a drive (names may contain '/').
fn folder_name(name: &str) -> String {
    let n = remote_to_local_name(name.trim());
    if n.is_empty() || n == "." || n == ".." { "Unnamed drive".into() } else { n }
}

/// The folders to actually run for `p`.
pub async fn expand(p: &SyncPair, drive: &DriveClient) -> Result<Vec<SyncPair>> {
    Ok(match p.scope {
        Scope::Folder | Scope::SharedWithMe => vec![p.clone()],
        Scope::SharedDrives => drive
            .shared_drives()
            .await?
            .into_iter()
            .map(|(id, name)| part(p, &name, p.local.join(folder_name(&name)), Scope::Folder, &id))
            .collect(),
        Scope::Everything => {
            let mut out = vec![part(p, MY_DRIVE, p.local.join(MY_DRIVE), Scope::Folder, "")];
            for (id, name) in drive.shared_drives().await? {
                out.push(part(p, &name, p.local.join(SHARED_DRIVES).join(folder_name(&name)), Scope::Folder, &id));
            }
            if p.files_on_demand {
                out.push(part(p, SHARED_WITH_ME, p.local.join(SHARED_WITH_ME), Scope::SharedWithMe, ""));
            }
            out
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(parent_name("Work › Finance"), "Work");
        assert_eq!(parent_name("Work"), "Work");
        assert!(belongs_to("Work › My Drive", "Work"));
        assert!(!belongs_to("Workshop", "Work"));
        assert_eq!(folder_name("Sales/EMEA"), "Sales／EMEA");
        assert_eq!(folder_name(".."), "Unnamed drive");
    }
}
