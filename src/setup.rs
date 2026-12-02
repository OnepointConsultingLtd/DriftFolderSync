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

/// What an import did, for display.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub accounts_added: Vec<String>,
    pub accounts_existing: Vec<String>,
    pub folders_added: Vec<String>,
    pub folders_skipped: Vec<String>,
}

impl Summary {
    pub fn message(&self) -> String {
        let mut parts = vec![];
        let list = |v: &[String]| v.join(", ");
        if !self.accounts_added.is_empty() {
            parts.push(format!("Added account(s) {}: sign in to each to start.", list(&self.accounts_added)));
        }
        if !self.accounts_existing.is_empty() {
            parts.push(format!("Already set up: {}.", list(&self.accounts_existing)));
        }
        if !self.folders_added.is_empty() {
            parts.push(format!(
                "Added folder(s) {}, paused: check their settings, then resume them.",
                list(&self.folders_added)
            ));
        }
        if !self.folders_skipped.is_empty() {
            parts.push(format!("Skipped folder(s) already synced here: {}.", list(&self.folders_skipped)));
        }
        if parts.is_empty() {
            "Nothing to import.".into()
        } else {
            parts.join(" ")
        }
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

/// Work out what to add to `cfg` from a set-up file. Accounts that already
/// exist (same client and e-mail) are reused; name clashes get a suffix.
/// Folders already synced here (same local path) are skipped; the rest are
/// added paused, so nothing syncs until the user has checked them.
fn plan(cfg: &Config, text: &str, home: &Path) -> Result<(Vec<Account>, Vec<SyncPair>, Summary)> {
    let f: SetupFile = toml::from_str(text).context("this is not a DriftFolderSync set-up file")?;
    if f.driftfoldersync_setup > FORMAT {
        bail!("this set-up file was made by a newer version of DriftFolderSync; please update first");
    }
    let mut sum = Summary::default();
    let mut accounts: Vec<Account> = vec![];
    let mut rename = std::collections::HashMap::new();
    for mut a in f.accounts {
        let same = cfg.accounts.iter().find(|e| {
            e.client_id == a.client_id && (e.email.eq_ignore_ascii_case(&a.email) || e.name == a.name)
        });
        if let Some(e) = same {
            rename.insert(a.name.clone(), e.name.clone());
            sum.accounts_existing.push(e.name.clone());
            continue;
        }
        let new = unique(|n| cfg.account(n).is_some() || accounts.iter().any(|x| x.name == n), &a.name);
        rename.insert(a.name.clone(), new.clone());
        a.name = new.clone();
        accounts.push(a);
        sum.accounts_added.push(new);
    }
    let mut pairs: Vec<SyncPair> = vec![];
    for mut p in f.pairs {
        p.local = from_portable(&p.local, home);
        if cfg.pairs.iter().chain(&pairs).any(|e| e.local == p.local) {
            sum.folders_skipped.push(p.name);
            continue;
        }
        let Some(acct) = rename.get(&p.account) else {
            bail!("folder '{}' refers to account '{}', which is not in the file", p.name, p.account);
        };
        p.account = acct.clone();
        p.name = unique(|n| cfg.pair(n).is_some() || pairs.iter().any(|x| x.name == n), &p.name);
        p.paused = true;
        sum.folders_added.push(p.name.clone());
        pairs.push(p);
    }
    Ok((accounts, pairs, sum))
}

/// Merge a set-up file into this computer's configuration.
pub fn import(path: &Path) -> Result<Summary> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let cfg_path = Config::path();
    let cfg = if cfg_path.exists() { Config::load()? } else { Config::default() };
    let (accounts, pairs, sum) = plan(&cfg, &text, &home())?;
    if accounts.is_empty() && pairs.is_empty() {
        return Ok(sum);
    }
    #[derive(Serialize)]
    struct Add {
        #[serde(rename = "account", skip_serializing_if = "Vec::is_empty")]
        accounts: Vec<Account>,
        #[serde(rename = "sync", skip_serializing_if = "Vec::is_empty")]
        pairs: Vec<SyncPair>,
    }
    let mut out = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&toml::to_string_pretty(&Add { accounts, pairs })?);
    let merged: Config = toml::from_str(&out)?;
    merged.validate()?;
    std::fs::create_dir_all(cfg_path.parent().unwrap())?;
    config::write_atomic(&cfg_path, out.as_bytes())?;
    Ok(sum)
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
        let (accts, pairs, sum) = plan(&laptop, &text, Path::new("/home/bob")).unwrap();
        assert_eq!(accts.len(), 1);
        assert_eq!(accts[0].name, "work");
        assert_eq!(accts[0].client_secret, "s-1");
        assert_eq!(sum.accounts_existing, vec!["personal"]);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].local, PathBuf::from("/home/bob/Work Drive"));
        assert!(pairs[0].paused);
        assert_eq!(pairs[0].symlinks, crate::config::SymlinkMode::Rclonelink);
        assert_eq!(sum.folders_skipped, vec!["Elsewhere"]);
    }

    #[test]
    fn name_clashes_get_a_suffix() {
        let text = render(&cfg(SRC), false, Path::new("/home/alice")).unwrap();
        assert!(!text.contains("[[sync]]"));
        let here = cfg("[[account]]\nname = \"work\"\nclient_id = \"other\"\n");
        let (accts, _, sum) = plan(&here, &text, Path::new("/home/bob")).unwrap();
        assert_eq!(sum.accounts_added, vec!["work-2", "home"]);
        assert_eq!(accts[0].client_id, "id-1");
    }

    #[test]
    fn rejects_other_files() {
        assert!(plan(&Config::default(), "[general]\n", Path::new("/h")).is_err());
    }
}
