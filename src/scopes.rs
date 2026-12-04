//! Folders on this computer that hold more than one cloud part ("My Drive",
//! "Shared drives", "Shared with me"). Each part runs as its own sync folder
//! named "<folder> › <part>", a normal full-copy or on-demand folder.
//!
//! Only "My Drive" can be a full copy: shared drives and "Shared with me"
//! are always on demand, because their owners control how much they add.

use std::path::PathBuf;

use anyhow::Result;

use crate::config::{Scope, SyncPair};
use crate::drive::DriveClient;
use crate::util::remote_to_local_name;

/// Separates a folder's name from the part of it (one drive) in names.
pub const SEP: &str = " › ";

/// What a sync folder is, for the Overview: "my-drive", "shared-drive",
/// "shared-with-me", or "" for a folder that isn't one part of several.
pub fn part_kind(p: &SyncPair) -> &'static str {
    if !p.name.contains(SEP) {
        return "";
    }
    if p.scope == Scope::SharedWithMe {
        "shared-with-me"
    } else if !p.shared_drive.is_empty() {
        "shared-drive"
    } else {
        "my-drive"
    }
}

/// The name of the group a shared-drive part belongs to (all of a folder's
/// shared drives), shown as one card in the Overview.
pub fn group_of(p: &SyncPair) -> Option<String> {
    if part_kind(p) != "shared-drive" {
        return None;
    }
    let label = if p.shared_drives_name.is_empty() { "Shared drives" } else { &p.shared_drives_name };
    Some(format!("{}{SEP}{label}", parent_name(&p.name)))
}

/// The configured folder an internal part belongs to.
pub fn parent_name(name: &str) -> &str {
    name.split(SEP).next().unwrap_or(name)
}

/// True if `name` is `folder` or one of its parts.
pub fn belongs_to(name: &str, folder: &str) -> bool {
    parent_name(name) == folder
}

/// A safe local folder name for a drive (names may contain '/').
pub fn folder_name(name: &str) -> String {
    let n = remote_to_local_name(name.trim());
    if n.is_empty() || n == "." || n == ".." { "Unnamed drive".into() } else { n }
}

fn part(p: &SyncPair, label: &str, local: PathBuf, scope: Scope, shared_drive: &str, on_demand: bool) -> SyncPair {
    let mut s = p.clone();
    s.name = format!("{}{SEP}{label}", p.name);
    s.local = local;
    s.scope = scope;
    s.shared_drive = shared_drive.to_string();
    s.remote = "/".into();
    s.files_on_demand = on_demand;
    s.my_drive = false;
    s.shared_drives = false;
    s.shared_with_me = false;
    s
}

/// The "My Drive" part of a combined folder, if it has one. Its cloud path
/// is the folder's `remote`; its local folder is `my_drive_name`. Needs no
/// network access.
pub fn my_drive_part(p: &SyncPair) -> Option<SyncPair> {
    if !p.my_drive {
        return None;
    }
    let mut s = part(p, &p.my_drive_name, p.local.join(&p.my_drive_name), Scope::Folder, "", p.files_on_demand);
    s.remote = p.remote.clone();
    Some(s)
}

/// The folder whose files-on-demand setting a switch changes: for a combined
/// folder that is its "My Drive" part (the only part that can switch).
pub fn switch_target(p: &SyncPair) -> Option<SyncPair> {
    match p.normalized().scope {
        Scope::Combined => my_drive_part(&p.normalized()),
        _ => Some(p.clone()),
    }
}

/// The folders to actually run for `configured`.
pub async fn expand(configured: &SyncPair, drive: &DriveClient) -> Result<Vec<SyncPair>> {
    let p = configured.normalized();
    Ok(match p.scope {
        Scope::Folder | Scope::SharedWithMe | Scope::SharedDrives | Scope::Everything => vec![p],
        Scope::Combined => {
            let mut out = vec![];
            if let Some(mine) = my_drive_part(&p) {
                out.push(mine);
            }
            if p.shared_drives {
                for (id, name) in drive.shared_drives().await? {
                    let local = p.local.join(&p.shared_drives_name).join(folder_name(&name));
                    out.push(part(&p, &name, local, Scope::Folder, &id, true));
                }
            }
            if p.shared_with_me {
                let local = p.local.join(&p.shared_with_me_name);
                let label = if p.shared_with_me_name.is_empty() { "Shared with me" } else { &p.shared_with_me_name };
                out.push(part(&p, label, local, Scope::SharedWithMe, "", true));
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

    #[test]
    fn my_drive_keeps_its_cloud_path_and_name_independently() {
        let mut p = crate::accounts::new_pair("Onepoint", "work", std::path::Path::new("/h/Onepoint Drive"), "/documents").unwrap();
        p.scope = Scope::Combined;
        p.my_drive = true;
        p.my_drive_name = "My Drive".into();
        let mine = my_drive_part(&p).unwrap();
        assert_eq!(mine.local, PathBuf::from("/h/Onepoint Drive/My Drive"), "local name unchanged");
        assert_eq!(mine.remote, "/documents", "cloud path set on its own");
        p.my_drive_name = "documents".into();
        assert_eq!(my_drive_part(&p).unwrap().local, PathBuf::from("/h/Onepoint Drive/documents"));
        assert_eq!(my_drive_part(&p).unwrap().remote, "/documents", "renaming leaves the cloud path alone");
    }
}
