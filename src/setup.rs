//! Export and import of the account and folder set-up, to configure
//! DriftFolderSync on another computer without repeating the Google Cloud
//! steps. Sign-in tokens are never exported: each computer signs in itself.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{self, Account, Config, SyncPair};

const FORMAT: u32 = 1;

const HEADER: &str = "\
# DriftFolderSync set-up file. Import it on another computer from the
# Accounts page (\"Import set-up…\") or with `driftfoldersync setup import`.
#
# It contains your OAuth client IDs and secrets, but no sign-in tokens:
# every computer signs in to each account itself. Keep it private and
# delete it once imported.
";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupFile {
    driftfoldersync_setup: u32,
    #[serde(default, rename = "account")]
    accounts: Vec<Account>,
    #[serde(default, rename = "sync")]
    pairs: Vec<SyncPair>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `/home/me/Drive` → `~/Drive`, so the file works for a different user name.
fn to_portable(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix(home) {
        Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("~"),
        Ok(rel) => Path::new("~").join(rel),
        Err(_) => p.to_path_buf(),
    }
}

fn from_portable(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rel) => home.join(rel),
        Err(_) => p.to_path_buf(),
    }
}

fn render(cfg: &Config, include_folders: bool, home: &Path) -> Result<String> {
    let pairs = if include_folders {
        cfg.pairs
            .iter()
            .cloned()
            .map(|mut p| {
                p.local = to_portable(&p.local, home);
                p
            })
            .collect()
    } else {
        vec![]
    };
    let f = SetupFile { driftfoldersync_setup: FORMAT, accounts: cfg.accounts.clone(), pairs };
    Ok(format!("{HEADER}\n{}", toml::to_string_pretty(&f)?))
}

/// Write the current set-up to `path` (readable only by you).
pub fn export(path: &Path, include_folders: bool) -> Result<(usize, usize)> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let cfg = Config::load()?;
    if cfg.accounts.is_empty() {
        bail!("there are no accounts to export");
    }
    let text = render(&cfg, include_folders, &home())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok((cfg.accounts.len(), if include_folders { cfg.pairs.len() } else { 0 }))
}

/// One line of an import preview.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ItemKind {
    /// Something new is added.
    Add,
    /// A setting changes; nothing else is needed.
    Change,
    /// A setting changes and the user must do something (sign in again) or
    /// should expect a noticeable effect (the folder is compared afresh).
    NeedsAction,
    /// Can't be changed this way; left as it is.
    Skipped,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: ItemKind,
    pub text: String,
}

/// What importing a set-up file would do. Nothing is written until
/// [`apply`] is called with it.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    new_accounts: Vec<Account>,
    changed_accounts: Vec<Account>,
    new_pairs: Vec<SyncPair>,
    changed_pairs: Vec<SyncPair>,
    /// Accounts whose stored sign-in no longer fits (new client or e-mail).
    sign_out: Vec<String>,
    pub items: Vec<Item>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.new_accounts.is_empty() && self.changed_accounts.is_empty() && self.new_pairs.is_empty() && self.changed_pairs.is_empty()
    }

    /// The preview as text, one change per line.
    pub fn text(&self) -> String {
        if self.items.is_empty() {
            return "Nothing to change: this computer already has these settings.".into();
        }
        self.items
            .iter()
            .map(|i| {
                let mark = match i.kind {
                    ItemKind::Add => "+",
                    ItemKind::Change => "~",
                    ItemKind::NeedsAction => "!",
                    ItemKind::Skipped => "×",
                };
                format!("{mark} {}", i.text)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn push(&mut self, kind: ItemKind, text: impl Into<String>) {
        self.items.push(Item { kind, text: text.into() });
    }
}

fn unique(taken: impl Fn(&str) -> bool, base: &str) -> String {
    let mut name = base.to_string();
    let mut i = 2;
    while taken(&name) {
        name = format!("{base}-{i}");
        i += 1;
    }
    name
}

fn show(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) if s.is_empty() => "(none)".into(),
        toml::Value::String(s) => s.clone(),
        toml::Value::Array(a) if a.is_empty() => "(none)".into(),
        toml::Value::Array(a) => a.iter().map(show).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

fn table<T: Serialize>(v: &T) -> toml::Table {
    toml::Table::try_from(v).unwrap_or_default()
}

/// Work out what importing `text` into `cfg` would do.
///
/// Accounts are matched by name, or by the same OAuth client and e-mail;
/// folders by name, or by the same local folder. Existing ones are updated
/// to the file's settings, except for things that can't change this way;
/// new folders are added paused, so nothing syncs until they're checked.
pub fn plan(cfg: &Config, text: &str, home: &Path) -> Result<Plan> {
    let f: SetupFile = toml::from_str(text).context("this is not a DriftFolderSync set-up file")?;
    if f.driftfoldersync_setup > FORMAT {
        bail!("this set-up file was made by a newer version of DriftFolderSync; please update first");
    }
    let mut plan = Plan::default();
    let mut rename = std::collections::HashMap::new();

    for a in f.accounts {
        let existing = cfg.account(&a.name).or_else(|| {
            cfg.accounts.iter().find(|e| e.client_id == a.client_id && e.email.eq_ignore_ascii_case(&a.email))
        });
        let Some(e) = existing else {
            let mut a = a;
            let name = unique(|n| cfg.account(n).is_some() || plan.new_accounts.iter().any(|x| x.name == n), &a.name);
            rename.insert(a.name.clone(), name.clone());
            a.name = name.clone();
            let who = if a.email.is_empty() { String::new() } else { format!(" ({})", a.email) };
            plan.push(ItemKind::Add, format!("New account '{name}'{who}: sign in to it after importing."));
            plan.new_accounts.push(a);
            continue;
        };
        rename.insert(a.name.clone(), e.name.clone());
        let mut updated = a.clone();
        updated.name = e.name.clone();
        let mut changed = false;
        let mut needs_sign_in = false;
        if updated.client_id != e.client_id || updated.client_secret != e.client_secret {
            changed = true;
            needs_sign_in = true;
            let what = if updated.client_id != e.client_id { "OAuth client ID (and secret)" } else { "OAuth client secret" };
            plan.push(ItemKind::NeedsAction, format!("Account '{}': {what} changes — you'll need to sign in again.", e.name));
        }
        if !updated.email.is_empty() && !updated.email.eq_ignore_ascii_case(&e.email) {
            changed = true;
            needs_sign_in = true;
            plan.push(
                ItemKind::NeedsAction,
                format!(
                    "Account '{}': Google account changes from {} to {} — you'll need to sign in again, and its folders are compared afresh.",
                    e.name,
                    if e.email.is_empty() { "(unknown)" } else { &e.email },
                    updated.email
                ),
            );
        } else if updated.email.is_empty() {
            updated.email = e.email.clone();
        }
        if updated.requests_per_second != e.requests_per_second || updated.request_burst != e.request_burst {
            changed = true;
            plan.push(ItemKind::Change, format!("Account '{}': API rate limit settings change.", e.name));
        }
        if needs_sign_in {
            plan.sign_out.push(e.name.clone());
        }
        if changed {
            plan.changed_accounts.push(updated);
        }
    }

    for mut p in f.pairs {
        p.local = from_portable(&p.local, home);
        let Some(acct) = rename.get(&p.account).cloned() else {
            bail!("folder '{}' refers to account '{}', which is not in the file", p.name, p.account);
        };
        p.account = acct;
        let existing = cfg.pair(&p.name).or_else(|| cfg.pairs.iter().find(|e| e.local == p.local));
        let Some(e) = existing else {
            if plan.new_pairs.iter().any(|x| x.local == p.local) {
                plan.push(ItemKind::Skipped, format!("Folder '{}': {} is already used by another folder in the file.", p.name, p.local.display()));
                continue;
            }
            p.name = unique(|n| cfg.pair(n).is_some() || plan.new_pairs.iter().any(|x| x.name == n), &p.name);
            p.paused = true;
            plan.push(
                ItemKind::Add,
                format!(
                    "New folder '{}': {} ⇄ {}{} (added paused: check it, then resume).",
                    p.name,
                    p.local.display(),
                    if p.shared_drive.is_empty() { "My Drive".to_string() } else { format!("shared drive {}", p.shared_drive) },
                    p.remote
                ),
            );
            // The part that can be a full copy, if the folder has one.
            if let Some(mine) = crate::scopes::switch_target(&p).filter(|m| !m.files_on_demand) {
                plan.push(
                    ItemKind::NeedsAction,
                    format!(
                        "Folder '{}' will be a full copy: once resumed, everything in it is downloaded to {}. To download \
                         files only when they're opened, turn on the folder's Files on demand switch before resuming it.",
                        p.name,
                        mine.local.display()
                    ),
                );
            }
            plan.new_pairs.push(p);
            continue;
        };
        // Field-by-field comparison of the two settings tables.
        let mut updated = p.clone();
        updated.name = e.name.clone();
        updated.paused = e.paused; // pausing is this computer's business
        if updated.files_on_demand != e.files_on_demand {
            let to = if updated.files_on_demand { "files on demand" } else { "a full copy" };
            plan.push(
                ItemKind::Skipped,
                format!(
                    "Folder '{}': switching to {to} isn't done by import (it needs its own preview); left as it is. Use the \
                     folder's Files on demand switch, or `driftfoldersync folder mode`.",
                    e.name
                ),
            );
            updated.files_on_demand = e.files_on_demand;
        }
        let (old, new) = (table(e), table(&updated));
        let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
        keys.sort();
        keys.dedup();
        let mut changed = false;
        let mut afresh = false;
        for k in keys {
            let (a, b) = (old.get(k), new.get(k));
            if a == b {
                continue;
            }
            changed = true;
            let none = toml::Value::String(String::new());
            let (a, b) = (show(a.unwrap_or(&none)), show(b.unwrap_or(&none)));
            let label = k.replace('_', " ");
            match k.as_str() {
                "account" | "local" | "remote" | "shared_drive" => {
                    afresh = true;
                    plan.push(ItemKind::Change, format!("Folder '{}': {label} {a} → {b}", e.name));
                }
                "google_docs" | "symlinks" => plan.push(
                    ItemKind::NeedsAction,
                    format!(
                        "Folder '{}': {label} {a} → {b} — the folder is compared again (files that match aren't transferred).",
                        e.name
                    ),
                ),
                _ => plan.push(ItemKind::Change, format!("Folder '{}': {label} {a} → {b}", e.name)),
            }
        }
        if afresh {
            plan.push(
                ItemKind::NeedsAction,
                format!(
                    "Folder '{}' will point somewhere else, so its sync state starts afresh: both sides are compared and \
                     whatever is missing on one side is copied, which can mean a large transfer. Nothing is deleted.",
                    e.name
                ),
            );
        }
        if changed {
            plan.changed_pairs.push(updated);
        }
    }
    Ok(plan)
}

/// Preview importing the set-up file at `path`.
pub fn preview(path: &Path) -> Result<Plan> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let cfg_path = Config::path();
    let cfg = if cfg_path.exists() { Config::load()? } else { Config::default() };
    plan(&cfg, &text, &home())
}

/// Carry out a previewed import.
pub async fn apply(plan: &Plan) -> Result<()> {
    let cfg_path = Config::path();
    if !plan.new_accounts.is_empty() || !plan.new_pairs.is_empty() {
        #[derive(Serialize)]
        struct Add<'a> {
            #[serde(rename = "account", skip_serializing_if = "<[_]>::is_empty")]
            accounts: &'a [Account],
            #[serde(rename = "sync", skip_serializing_if = "<[_]>::is_empty")]
            pairs: &'a [SyncPair],
        }
        let mut out = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&toml::to_string_pretty(&Add { accounts: &plan.new_accounts, pairs: &plan.new_pairs })?);
        let merged: Config = toml::from_str(&out)?;
        merged.validate()?;
        std::fs::create_dir_all(cfg_path.parent().unwrap())?;
        config::write_atomic(&cfg_path, out.as_bytes())?;
    }
    for a in &plan.changed_accounts {
        config::update_table("account", &a.name, a)?;
    }
    for p in &plan.changed_pairs {
        config::update_table("sync", &p.name, p)?;
    }
    for name in &plan.sign_out {
        crate::secrets::delete(name).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    const SRC: &str = r#"
[[account]]
name = "work"
email = "me@example.com"
client_id = "id-1"
client_secret = "s-1"

[[account]]
name = "home"
email = "me@example.org"
client_id = "id-2"

[[sync]]
name = "Work Drive"
account = "work"
local = "/home/alice/Work Drive"
symlinks = "rclonelink"

[[sync]]
name = "Elsewhere"
account = "home"
local = "/srv/data"
"#;

    #[test]
    fn round_trip_to_another_computer() {
        let text = render(&cfg(SRC), true, Path::new("/home/alice")).unwrap();
        assert!(text.contains("local = \"~/Work Drive\""), "{text}");
        assert!(text.contains("client_secret = \"s-1\""));

        // The laptop already has the "home" account under another name.
        let laptop = cfg(r#"
[[account]]
name = "personal"
email = "ME@example.org"
client_id = "id-2"

[[sync]]
name = "Other"
account = "personal"
local = "/srv/data"
"#);
        let plan = plan(&laptop, &text, Path::new("/home/bob")).unwrap();
        assert_eq!(plan.new_accounts.len(), 1);
        assert_eq!(plan.new_accounts[0].name, "work");
        assert_eq!(plan.new_accounts[0].client_secret, "s-1");
        assert!(plan.changed_accounts.is_empty(), "same client and e-mail: unchanged");
        assert_eq!(plan.new_pairs.len(), 1);
        assert_eq!(plan.new_pairs[0].local, PathBuf::from("/home/bob/Work Drive"));
        assert!(plan.new_pairs[0].paused);
        assert!(plan.text().contains("! Folder 'Work Drive' will be a full copy"), "{}", plan.text());
        assert_eq!(plan.new_pairs[0].symlinks, crate::config::SymlinkMode::Rclonelink);
        // "Elsewhere" matches the laptop's "Other" folder by local path and
        // is updated (it only differs in name, which stays).
        assert!(plan.changed_pairs.is_empty(), "{}", plan.text());
        assert!(plan.sign_out.is_empty());
    }

    #[test]
    fn existing_settings_are_updated_with_their_impact() {
        let here = cfg(r#"
[[account]]
name = "work"
email = "me@example.com"
client_id = "old-id"

[[sync]]
name = "Work Drive"
account = "work"
local = "/home/bob/Work Drive"
sync_interval = "5m"
"#);
        let mut src = cfg(SRC);
        src.pairs[0].sync_interval = "1m".into();
        src.pairs[0].files_on_demand = true;
        src.pairs[0].remote = "/Elsewhere".into();
        let text = render(&src, true, Path::new("/home/alice")).unwrap();
        let plan = plan(&here, &text, Path::new("/home/bob")).unwrap();
        let t = plan.text();
        assert!(t.contains("! Account 'work': OAuth client ID (and secret) changes — you'll need to sign in again."), "{t}");
        assert_eq!(plan.sign_out, vec!["work"]);
        assert!(t.contains("~ Folder 'Work Drive': sync interval 5m → 1m"), "{t}");
        assert!(t.contains("× Folder 'Work Drive': switching to files on demand"), "{t}");
        assert!(t.contains("its sync state starts afresh"), "{t}");
        let p = &plan.changed_pairs[0];
        assert_eq!(p.sync_interval, "1m");
        assert!(!p.files_on_demand, "mode switch is not applied by import");
        assert!(!p.paused, "pausing stays as it was here");
    }

    #[test]
    fn only_full_copies_are_pointed_out() {
        let text = |tweak: fn(&mut SyncPair)| {
            let mut src = cfg(SRC);
            src.pairs.truncate(1);
            tweak(&mut src.pairs[0]);
            let file = render(&src, true, Path::new("/home/alice")).unwrap();
            plan(&Config::default(), &file, Path::new("/home/bob")).unwrap().text()
        };
        let combined = text(|p| {
            p.scope = crate::config::Scope::Combined;
            p.my_drive = true;
            p.shared_drives = true;
        });
        assert!(combined.contains("downloaded to /home/bob/Work Drive/My Drive."), "{combined}");
        assert!(!text(|p| p.files_on_demand = true).contains("full copy"));
        let shared_only = text(|p| {
            p.scope = crate::config::Scope::Combined;
            p.shared_drives = true;
        });
        assert!(!shared_only.contains("full copy"), "shared drives are always on demand: {shared_only}");
    }

    #[test]
    fn nothing_to_change() {
        let src = cfg(SRC);
        let text = render(&src, true, Path::new("/home/alice")).unwrap();
        let mut here = src.clone();
        for p in &mut here.pairs {
            p.local = from_portable(&to_portable(&p.local, Path::new("/home/alice")), Path::new("/home/bob"));
        }
        let plan = plan(&here, &text, Path::new("/home/bob")).unwrap();
        assert!(plan.is_empty(), "{}", plan.text());
        assert!(plan.text().starts_with("Nothing to change"));
    }

    #[test]
    fn rejects_other_files() {
        assert!(plan(&Config::default(), "[general]\n", Path::new("/h")).is_err());
    }
}
