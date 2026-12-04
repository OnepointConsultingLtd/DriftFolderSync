//! "Sharing and ownership" for a file or folder in a synced folder: who
//! owns it, who has access, link sharing, and changing those.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config::{Config, Scope};
use crate::drive::{DriveClient, Permission, SharingInfo};
use crate::scopes::SEP;
use crate::util::local_to_remote_name;

/// The Drive item behind a local path.
pub struct Target {
    pub account: String,
    pub id: String,
}

fn xattr(path: &Path, name: &str) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let p = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let n = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 256];
    let len = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

/// The path below a part's folder `name` (an empty name means the folder
/// itself), or None if `rel` isn't inside that folder.
fn under<'a>(rel: &'a [String], name: &str) -> Option<&'a [String]> {
    if name.is_empty() {
        return Some(rel);
    }
    match rel.split_first() {
        Some((first, rest)) if first == name => Some(rest),
        _ => None,
    }
}

/// Which Drive item `path` is, and with which account.
pub fn resolve(path: &Path) -> Result<Target> {
    resolve_in(&Config::load()?, &crate::modeswitch::open_db()?, path)
}

pub fn resolve_in(cfg: &Config, db: &crate::db::Db, path: &Path) -> Result<Target> {
    let path: PathBuf = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let path: PathBuf = path.components().filter(|c| !matches!(c, Component::CurDir)).collect();
    let pair = cfg
        .pairs
        .iter()
        .filter(|p| path.starts_with(&p.local))
        .max_by_key(|p| p.local.components().count())
        .with_context(|| format!("{} isn't in a DriftFolderSync folder", path.display()))?;
    // Files on demand report their Drive ID directly.
    if let Some(id) = xattr(&path, crate::ondemand::ID_XATTR) {
        return Ok(Target { account: pair.account.clone(), id });
    }
    let rel: Vec<String> = path
        .strip_prefix(&pair.local)?
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    // A combined folder keeps each part in its own subfolder, except older
    // folders whose part has an empty name (it sits directly in the folder).
    let p = pair.normalized();
    let (part, rest): (String, &[String]) = match p.scope {
        Scope::Folder | Scope::SharedWithMe => (pair.name.clone(), &rel[..]),
        Scope::Combined => {
            if let Some(rest) = p.my_drive.then(|| under(&rel, &p.my_drive_name)).flatten() {
                (format!("{}{SEP}{}", pair.name, p.my_drive_name), rest)
            } else if let Some(rest) = p.shared_drives.then(|| under(&rel, &p.shared_drives_name)).flatten() {
                match rest.split_first() {
                    Some((d, rest)) => (format!("{}{SEP}{}", pair.name, local_to_remote_name(d)), rest),
                    None => bail!("that's the folder holding the shared drives; choose a drive or something in one"),
                }
            } else if let Some(rest) = p.shared_with_me.then(|| under(&rel, &p.shared_with_me_name)).flatten() {
                let label = if p.shared_with_me_name.is_empty() { "Shared with me" } else { &p.shared_with_me_name };
                (format!("{}{SEP}{label}", pair.name), rest)
            } else {
                bail!("choose something inside one of this folder's parts")
            }
        }
        _ => bail!("this folder doesn't hold Google Drive items directly"),
    };
    let id = if rest.is_empty() {
        db.get_kv(&part, "root_id")?
    } else {
        db.remote_id_at(&part, &rest.join("/"))?
    };
    let id = id.with_context(|| format!("{} isn't in Google Drive yet (it may still be syncing)", path.display()))?;
    Ok(Target { account: pair.account.clone(), id })
}

/// A Drive client for one account, for use outside the service.
pub fn client(account: &str) -> Result<DriveClient> {
    let cfg = Config::load()?;
    let acct = cfg.account(account).with_context(|| format!("no account named '{account}'"))?;
    let http = crate::daemon::http_client(&cfg)?;
    Ok(crate::accounts::client_for(acct, &http))
}

/// Everything the sharing window shows.
pub struct View {
    pub info: SharingInfo,
    pub people: Vec<Permission>,
    /// "anyone" or "domain" access, if any.
    pub link: Option<Permission>,
    /// The signed-in user's domain (for "anyone in your organisation").
    pub domain: String,
    /// The signed-in user's address.
    pub me: String,
}

pub async fn load(drive: &DriveClient, id: &str) -> Result<View> {
    let info = drive.sharing_info(id).await?;
    let all = drive.permissions(id).await?;
    let me = drive.about().await?.user.email_address;
    let domain = me.split('@').nth(1).unwrap_or_default().to_string();
    let link = all.iter().find(|p| p.kind == "anyone" || p.kind == "domain").cloned();
    let mut people: Vec<Permission> = all.into_iter().filter(|p| p.kind == "user" || p.kind == "group").collect();
    let rank = |r: &str| ["owner", "organizer", "fileOrganizer", "writer", "commenter", "reader"].iter().position(|x| *x == r).unwrap_or(9);
    people.sort_by(|a, b| rank(&a.role).cmp(&rank(&b.role)).then(a.email_address.cmp(&b.email_address)));
    Ok(View { info, people, link, domain, me })
}

/// Roles offered for people, in order (the shared-drive ones only apply there).
pub const ROLES: [(&str, &str); 3] = [("reader", "Viewer"), ("commenter", "Commenter"), ("writer", "Editor")];

pub fn role_label(role: &str) -> &'static str {
    match role {
        "owner" => "Owner",
        "organizer" => "Manager",
        "fileOrganizer" => "Content manager",
        "writer" => "Editor",
        "commenter" => "Commenter",
        _ => "Viewer",
    }
}

/// Remember the people a sharing view shows, for later suggestions.
pub fn remember_view(account: &str, v: &View) {
    crate::people::remember(
        account,
        v.people
            .iter()
            .map(|p| (p.email_address.clone(), p.display_name.clone()))
            .chain(v.info.owners.iter().map(|o| (o.email_address.clone(), o.display_name.clone()))),
    );
}

/// A plain-text summary (for `driftfoldersync share --list`).
pub fn describe(v: &View) -> String {
    let mut out = vec![v.info.name.clone()];
    match (&v.info.drive_id, v.info.owners.first()) {
        (Some(_), _) => out.push("In a shared drive (owned by the organisation)".into()),
        (None, Some(o)) => out.push(format!("Owner: {} <{}>", o.display_name, o.email_address)),
        _ => {}
    }
    out.push(String::new());
    for p in &v.people {
        let mut l = format!("  {:<16} {} <{}>", role_label(&p.role), p.display_name, p.email_address);
        if p.inherited() {
            l.push_str("  (inherited)");
        }
        if p.pending_owner {
            l.push_str("  (asked to become owner)");
        }
        out.push(l);
    }
    out.push(String::new());
    out.push(format!(
        "General access: {}",
        match &v.link {
            None => "restricted (only the people above)".to_string(),
            Some(p) if p.kind == "domain" => format!("anyone at {} ({})", p.domain, role_label(&p.role)),
            Some(p) => format!("anyone with the link ({})", role_label(&p.role)),
        }
    ));
    if let Some(l) = &v.info.web_view_link {
        out.push(format!("Link: {l}"));
    }
    out.join("\n")
}
