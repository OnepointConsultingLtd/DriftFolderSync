//! People this computer has seen through Drive (in sharing lists, as owners
//! of items shared with you, or shared with from the sharing window), so the
//! sharing window can suggest them. Kept per account in a local file and
//! never sent anywhere; nothing beyond the Drive access already granted is
//! needed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The most people remembered per account (the least recently seen go first).
const LIMIT: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Known {
    pub email: String,
    #[serde(default)]
    pub name: String,
    /// When last seen (seconds since 1970), for ordering.
    #[serde(default)]
    pub seen: i64,
}

type Store = BTreeMap<String, Vec<Known>>;

fn path() -> PathBuf {
    crate::paths::data_dir().join("known-people.json")
}

fn load(path: &Path) -> Store {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Remember `people` (e-mail, name) for `account`.
pub fn remember<I, S, T>(account: &str, people: I)
where
    I: IntoIterator<Item = (S, T)>,
    S: AsRef<str>,
    T: AsRef<str>,
{
    remember_in(&path(), account, people)
}

pub fn remember_in<I, S, T>(path: &Path, account: &str, people: I)
where
    I: IntoIterator<Item = (S, T)>,
    S: AsRef<str>,
    T: AsRef<str>,
{
    let mut store = load(path);
    let list = store.entry(account.to_string()).or_default();
    let t = now();
    let mut changed = false;
    for (email, name) in people {
        let email = email.as_ref().trim().to_lowercase();
        if !email.contains('@') {
            continue;
        }
        let name = name.as_ref().trim();
        match list.iter_mut().find(|k| k.email == email) {
            Some(k) => {
                if !name.is_empty() && k.name != name {
                    k.name = name.to_string();
                }
                k.seen = t;
            }
            None => list.push(Known { email, name: name.to_string(), seen: t }),
        }
        changed = true;
    }
    if !changed {
        return;
    }
    list.sort_by(|a, b| b.seen.cmp(&a.seen));
    list.truncate(LIMIT);
    if let Ok(json) = serde_json::to_vec_pretty(&store) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// Up to `limit` people for `account` matching what was typed: names or
/// addresses beginning with it first, then ones containing it, each most
/// recently seen first. `exclude` (lower-case addresses) are left out.
pub fn suggest(account: &str, typed: &str, exclude: &[String], limit: usize) -> Vec<Known> {
    suggest_in(&path(), account, typed, exclude, limit)
}

pub fn suggest_in(path: &Path, account: &str, typed: &str, exclude: &[String], limit: usize) -> Vec<Known> {
    let typed = typed.trim().to_lowercase();
    if typed.is_empty() {
        return vec![];
    }
    let store = load(path);
    let Some(list) = store.get(account) else { return vec![] };
    let starts = |k: &Known| {
        k.email.starts_with(&typed) || k.name.to_lowercase().split_whitespace().any(|w| w.starts_with(&typed))
    };
    let contains = |k: &Known| k.email.contains(&typed) || k.name.to_lowercase().contains(&typed);
    let mut hits: Vec<&Known> = list.iter().filter(|k| !exclude.contains(&k.email) && contains(k)).collect();
    // Stable: within each group the list is already most-recent first.
    hits.sort_by_key(|k| !starts(k));
    hits.into_iter().filter(|k| k.email != typed).take(limit).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_and_suggests() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("known.json");
        remember_in(&p, "work", [("Ann.Smith@Example.com", "Ann Smith"), ("bob@example.com", ""), ("not an address", "x")]);
        remember_in(&p, "bk", [("carol@example.org", "Carol")]);
        let names = |v: Vec<Known>| v.into_iter().map(|k| k.email).collect::<Vec<_>>();
        assert_eq!(names(suggest_in(&p, "work", "ann", &[], 6)), ["ann.smith@example.com"], "stored lower-case");
        assert_eq!(names(suggest_in(&p, "work", "smi", &[], 6)), ["ann.smith@example.com"], "by a word of the name");
        assert_eq!(names(suggest_in(&p, "work", "example", &[], 6)).len(), 2);
        assert!(suggest_in(&p, "work", "carol", &[], 6).is_empty(), "accounts are kept apart");
        assert!(suggest_in(&p, "work", "bob", &["bob@example.com".into()], 6).is_empty(), "excluded");
        assert!(suggest_in(&p, "work", "", &[], 6).is_empty());
        // A name learnt later fills in.
        remember_in(&p, "work", [("bob@example.com", "Bob Jones")]);
        assert_eq!(suggest_in(&p, "work", "jon", &[], 6)[0].name, "Bob Jones");
        // Beginning matches come before other matches.
        remember_in(&p, "work", [("xannie@example.com", "")]);
        assert_eq!(names(suggest_in(&p, "work", "ann", &[], 6))[0], "ann.smith@example.com");
    }
}
