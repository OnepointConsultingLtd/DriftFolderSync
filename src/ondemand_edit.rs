//! Files on demand, phase 2: editing.
//!
//! Local changes are written into the download cache and uploaded by a
//! background worker once a file has been closed and left alone for the
//! settle time. Until then the file is "syncing". The bookkeeping survives
//! restarts and crashes: `<key>.new` describes a file created here and
//! not uploaded yet (`key` is `new-<n>` until Drive gives it an ID),
//! `<key>.dirty` marks an existing file with local changes.
//!
//! Editors usually save by writing a temporary file and renaming it over
//! the original; that becomes an update of the original Drive file, so its
//! revision history and sharing are kept. Names excluded by the folder's
//! settings (`*.swp`, `~$*`, `.~lock.*#`, …) stay on this computer only.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::Shared;
use crate::db::Kind;
use crate::drive::DriveFile;
use crate::tree;
use crate::util;

/// A file created on this computer that Drive doesn't have yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFile {
    /// Drive ID of the folder it is in.
    pub parent: String,
    /// Local name.
    pub name: String,
    pub mtime_ns: i64,
    /// Excluded name (editor temporary file and the like): never uploaded.
    #[serde(default)]
    pub local_only: bool,
}

/// Local changes to a file Drive has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dirty {
    pub mtime_ns: i64,
    /// Where it was when the edits started (kept if the cloud deletes it).
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub name: String,
    /// The cloud version the edits started from; if the cloud has moved on
    /// by upload time, both versions are kept.
    pub base_fp: String,
}

#[derive(Default)]
pub struct Edits {
    pub new: HashMap<String, NewFile>,
    pub dirty: HashMap<String, Dirty>,
    /// Open handles that may write, per key.
    pub writers: HashMap<String, u32>,
    /// Bumped on every write, to notice changes made during an upload.
    pub generation: HashMap<String, u64>,
    next: u64,
}

impl Edits {
    pub fn new_key(&mut self) -> String {
        self.next += 1;
        format!("new-{}-{}", std::process::id(), self.next)
    }

    /// True if the cache holds content that Drive doesn't have yet.
    pub fn is_pending(&self, key: &str) -> bool {
        self.dirty.contains_key(key) || self.new.get(key).is_some_and(|n| !n.local_only)
    }

    pub fn has_local(&self, key: &str) -> bool {
        self.dirty.contains_key(key) || self.new.contains_key(key)
    }

    pub fn bump(&mut self, key: &str) {
        *self.generation.entry(key.to_string()).or_default() += 1;
    }

    pub fn generation(&self, key: &str) -> u64 {
        self.generation.get(key).copied().unwrap_or(0)
    }

    pub fn pending_count(&self) -> usize {
        self.dirty.len() + self.new.values().filter(|n| !n.local_only).count()
    }
}

pub fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

// ------------------------------------------------------------------ persistence

impl Shared {
    fn new_meta(&self, key: &str) -> std::path::PathBuf {
        self.cache.join(format!("{key}.new"))
    }
    fn dirty_meta(&self, key: &str) -> std::path::PathBuf {
        self.cache.join(format!("{key}.dirty"))
    }

    pub(super) fn save_new(&self, key: &str, n: &NewFile) {
        if n.local_only {
            let _ = std::fs::remove_file(self.new_meta(key));
        } else if let Ok(j) = serde_json::to_vec(n) {
            let _ = std::fs::write(self.new_meta(key), j);
        }
    }

    pub(super) fn save_dirty(&self, key: &str, d: &Dirty) {
        if let Ok(j) = serde_json::to_vec(d) {
            let _ = std::fs::write(self.dirty_meta(key), j);
        }
    }

    pub(super) fn forget_local(&self, key: &str) {
        let mut e = self.edits.lock().unwrap();
        e.new.remove(key);
        e.dirty.remove(key);
        e.generation.remove(key);
        drop(e);
        for p in [self.new_meta(key), self.dirty_meta(key)] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Mark `key` (an existing Drive file) as changed here.
    pub(super) fn mark_dirty(&self, key: &str) {
        let mut e = self.edits.lock().unwrap();
        e.bump(key);
        if let Some(n) = e.new.get_mut(key) {
            n.mtime_ns = now_ns(); // saved on close
            return;
        }
        if let Some(d) = e.dirty.get_mut(key) {
            d.mtime_ns = now_ns(); // saved on close
            return;
        }
        let base_fp = std::fs::read_to_string(self.fp_file(key)).unwrap_or_default();
        let (parent, name) = self
            .tree
            .read()
            .unwrap()
            .get(key)
            .map(|f| (f.parents.first().cloned().unwrap_or_default(), util::remote_to_local_name(&f.name)))
            .unwrap_or_default();
        let d = Dirty { mtime_ns: now_ns(), base_fp, parent, name };
        e.dirty.insert(key.to_string(), d.clone());
        drop(e);
        self.save_dirty(key, &d);
    }

    /// Reload the bookkeeping after a restart and return the keys to upload.
    pub(super) fn recover_edits(&self) -> Vec<String> {
        let mut todo = vec![];
        let Ok(rd) = std::fs::read_dir(&self.cache) else { return todo };
        let mut e = self.edits.lock().unwrap();
        let mut orphans = vec![];
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if let Some(key) = name.strip_suffix(".new") {
                if let Ok(n) = std::fs::read(ent.path()).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<NewFile>(&b)?)) {
                    e.new.insert(key.to_string(), n);
                    todo.push(key.to_string());
                }
            } else if let Some(key) = name.strip_suffix(".dirty") {
                if let Ok(d) = std::fs::read(ent.path()).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<Dirty>(&b)?)) {
                    e.dirty.insert(key.to_string(), d);
                    todo.push(key.to_string());
                }
            } else if name.starts_with("new-") && !name.contains('.') {
                orphans.push(ent.path());
            }
        }
        // Content of local-only files (editor temporaries) from a previous run.
        for p in orphans {
            let key = p.file_name().unwrap().to_string_lossy().into_owned();
            if !e.new.contains_key(&key) {
                let _ = std::fs::remove_file(p);
            }
        }
        todo
    }

    /// Record remote changes made by us in the tree and the saved listing.
    pub(super) fn remember(&self, mut f: DriveFile) {
        let mut t = self.tree.write().unwrap();
        // Shared items keep their place at the top of "Shared with me".
        if self.swm && t.get(&f.id).is_some_and(|o| o.parents.iter().any(|p| p == super::SHARED_WITH_ME_ROOT)) {
            f.parents = vec![super::SHARED_WITH_ME_ROOT.into()];
        }
        t.upsert(f);
        let ops = std::mem::take(&mut t.ops);
        t.reindex(&HashMap::new());
        drop(t);
        let _ = self.db.apply(&self.name, &ops);
    }

    pub(super) fn forget_remote(&self, id: &str) {
        let mut t = self.tree.write().unwrap();
        t.remove(id);
        let ops = std::mem::take(&mut t.ops);
        t.reindex(&HashMap::new());
        drop(t);
        let _ = self.db.apply(&self.name, &ops);
        let _ = std::fs::remove_file(self.cache_file(id));
        let _ = std::fs::remove_file(self.fp_file(id));
    }
}

// ------------------------------------------------------------------ uploads

/// Uploads changed files once they have been closed and left alone for the
/// settle time. Runs for the lifetime of the mount.
pub async fn uploader(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<String>) {
    let mut due: HashMap<String, Instant> = HashMap::new();
    loop {
        let next = due.values().min().copied();
        let wait = next.map(|t| t.saturating_duration_since(Instant::now())).unwrap_or(Duration::from_secs(3600));
        tokio::select! {
            k = rx.recv() => match k {
                Some(k) => { due.insert(k, Instant::now() + shared.settle); continue; }
                None => break,
            },
            _ = tokio::time::sleep(wait) => {}
        }
        if shared.paused.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        let now = Instant::now();
        let ready: Vec<String> = due.iter().filter(|(_, t)| **t <= now).map(|(k, _)| k.clone()).collect();
        for key in ready {
            due.remove(&key);
            {
                let e = shared.edits.lock().unwrap();
                if !e.is_pending(&key) {
                    continue;
                }
                if e.writers.get(&key).copied().unwrap_or(0) > 0 {
                    // Still open for writing: look again later.
                    due.insert(key, Instant::now() + shared.settle);
                    continue;
                }
            }
            match upload_one(&shared, &key).await {
                Ok(Some(again)) => {
                    due.insert(again, Instant::now() + shared.settle);
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(pair = %shared.name, "upload failed, will retry: {e:#}");
                    due.insert(key, Instant::now() + Duration::from_secs(30));
                }
            }
        }
    }
}

/// Upload one changed file. Returns a key to try again (changed meanwhile).
async fn upload_one(s: &Arc<Shared>, key: &str) -> Result<Option<String>> {
    let (gen, new, dirty) = {
        let e = s.edits.lock().unwrap();
        (e.generation(key), e.new.get(key).cloned(), e.dirty.get(key).cloned())
    };
    let src = s.cache_file(key);
    if let Some(n) = new {
        // A file created here: upload it as a new Drive file.
        let f = s
            .drive
            .upload(&src, &util::local_to_remote_name(&n.name), Some(&n.parent), None, n.mtime_ns, &|_| {})
            .await
            .with_context(|| format!("uploading new file '{}'", n.name))?;
        info!(pair = %s.name, "Uploaded: {} ({})", n.name, util::human_bytes(f.size_u64()));
        let id = f.id.clone();
        // Bookkeeping under the lock (no waiting while it is held).
        let (still, changed_meanwhile) = {
            let mut e = s.edits.lock().unwrap();
            let still = e.new.get(key).cloned();
            let changed = e.generation(key) != gen;
            e.new.remove(key);
            e.generation.remove(key);
            if let Some(w) = e.writers.remove(key) {
                e.writers.insert(id.clone(), w);
            }
            if let (Some(st), true) = (&still, changed) {
                e.dirty.insert(
                    id.clone(),
                    Dirty {
                        mtime_ns: st.mtime_ns,
                        base_fp: tree::remote_fp(&f, Kind::File),
                        parent: st.parent.clone(),
                        name: st.name.clone(),
                    },
                );
            }
            (still, changed)
        };
        let _ = std::fs::remove_file(s.new_meta(key));
        let Some(st) = still else {
            // Deleted here while it was uploading: take it back out.
            let _ = s.drive.trash(&id).await;
            let _ = std::fs::remove_file(&src);
            return Ok(None);
        };
        let _ = std::fs::rename(&src, s.cache_file(&id));
        let _ = std::fs::write(s.fp_file(&id), tree::remote_fp(&f, Kind::File));
        s.inodes.lock().unwrap().rekey(key, &id);
        let mut f = f;
        // Renamed or moved while uploading: apply that too.
        if st.name != n.name || st.parent != n.parent {
            let new_name = (st.name != n.name).then(|| util::local_to_remote_name(&st.name));
            let moved = st.parent != n.parent;
            f = s
                .drive
                .update_metadata(&id, new_name.as_deref(), moved.then_some(n.parent.as_str()), moved.then_some(st.parent.as_str()))
                .await?;
        }
        s.remember(f.clone());
        s.announce(&f);
        if changed_meanwhile {
            let d = s.edits.lock().unwrap().dirty.get(&id).cloned();
            if let Some(d) = d {
                s.save_dirty(&id, &d);
            }
            return Ok(Some(id));
        }
        return Ok(None);
    }
    let Some(d) = dirty else { return Ok(None) };
    // Changes to an existing file. If the cloud copy changed meanwhile,
    // keep both: ours goes up as a conflicted copy.
    // Ask Drive for the file's current version: the local listing is only
    // refreshed every so often, and a cloud edit must never be overwritten.
    let fresh = match s.drive.get(key).await {
        Ok(f) if !f.trashed => Some(f),
        Ok(_) => None,
        Err(e) if crate::drive::api_error(&e).is_some_and(|a| a.is_not_found()) => None,
        Err(e) => return Err(e),
    };
    if let Some(f) = &fresh {
        s.remember(f.clone());
    }
    let Some(current) = fresh else {
        // Deleted in the cloud while edited here: keep ours, as a new file
        // where it was (or at the top of the folder if that is gone too).
        warn!(pair = %s.name, "'{}' was deleted in the cloud while edited here; keeping this computer's version", d.name);
        let parent = if s.tree.read().unwrap().contains(&d.parent) { d.parent.clone() } else { s.tree.read().unwrap().root.clone() };
        let f = s
            .drive
            .upload(&src, &util::local_to_remote_name(&d.name), Some(&parent), None, d.mtime_ns, &|_| {})
            .await
            .with_context(|| format!("re-uploading '{}'", d.name))?;
        s.forget_local(key);
        let _ = std::fs::remove_file(s.fp_file(key));
        let _ = std::fs::rename(&src, s.cache_file(&f.id));
        let _ = std::fs::write(s.fp_file(&f.id), tree::remote_fp(&f, Kind::File));
        s.inodes.lock().unwrap().rekey(key, &f.id);
        s.remember(f.clone());
        s.announce(&f);
        return Ok(None);
    };
    let current_fp = tree::remote_fp(&current, Kind::File);
    if !d.base_fp.is_empty() && current_fp != d.base_fp {
        let parent = current.parents.first().cloned().unwrap_or_default();
        let local_name = util::remote_to_local_name(&current.name);
        let cname = util::conflict_name(&local_name, &s.host);
        let f = s
            .drive
            .upload(&src, &util::local_to_remote_name(&cname), Some(&parent), None, d.mtime_ns, &|_| {})
            .await
            .with_context(|| format!("uploading conflicted copy of '{}'", current.name))?;
        warn!(pair = %s.name, "Conflict on '{}': both versions kept; the version from this computer is '{cname}'", current.name);
        s.notifier.send(
            "DriftFolderSync: sync conflict",
            &format!("'{}' changed both here and in the cloud. Both are kept; this computer's version is '{cname}'.", current.name),
        );
        // The original now shows the cloud version again.
        s.forget_local(key);
        let _ = std::fs::remove_file(s.cache_file(key));
        let _ = std::fs::remove_file(s.fp_file(key));
        s.remember(f);
        s.announce(&current);
        return Ok(None);
    }
    let f = s
        .drive
        .upload(&src, &current.name, None, Some(key), d.mtime_ns, &|_| {})
        .await
        .with_context(|| format!("uploading changes to '{}'", current.name))?;
    info!(pair = %s.name, "Updated in cloud: {} ({})", util::remote_to_local_name(&f.name), util::human_bytes(f.size_u64()));
    let again = {
        let mut e = s.edits.lock().unwrap();
        if e.generation(key) == gen {
            e.dirty.remove(key);
            e.generation.remove(key);
            false
        } else {
            // Written again during the upload: the next upload is based on this one.
            if let Some(dd) = e.dirty.get_mut(key) {
                dd.base_fp = tree::remote_fp(&f, Kind::File);
            }
            true
        }
    };
    let _ = std::fs::write(s.fp_file(key), tree::remote_fp(&f, Kind::File));
    if again {
        let d = s.edits.lock().unwrap().dirty.get(key).cloned();
        if let Some(d) = d {
            s.save_dirty(key, &d);
        }
    } else {
        let _ = std::fs::remove_file(s.dirty_meta(key));
    }
    s.remember(f.clone());
    s.announce(&f);
    Ok(again.then(|| key.to_string()))
}

/// Removal from the cloud, honouring the folder's delete setting.
pub async fn delete_remote(s: &Shared, f: &DriveFile) -> Result<()> {
    s.drive.trash(&f.id).await.with_context(|| format!("moving '{}' to the Drive bin", f.name))?;
    info!(pair = %s.name, "Moved to cloud bin: {}", util::remote_to_local_name(&f.name));
    Ok(())
}

// ------------------------------------------------------------------ renames

impl Shared {
    /// Rename or move `src` (folder `from`, name `name`) to `newname` in
    /// folder `to`, replacing `dst` if given.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn do_rename(
        &self,
        src: &str,
        src_node: super::Node,
        dst: Option<String>,
        from: &str,
        to: &str,
        name: &str,
        newname: &str,
    ) -> Result<(), fuser::Errno> {
        use super::Node;
        use fuser::Errno;
        let block = |what: &str, r: Result<DriveFile>| -> Result<DriveFile, Errno> {
            r.map_err(|e| {
                warn!(pair = %self.name, "{what}: {e:#}");
                Errno::EIO
            })
        };
        match src_node {
            Node::Root => Err(Errno::EINVAL),
            Node::New(mut n) => {
                if let Some(d) = dst {
                    match self.node(&d) {
                        // Saving via a temporary file: the new content replaces
                        // the existing Drive file, keeping its history.
                        Some(Node::Remote(f, Kind::File)) => {
                            if !self.cache_file(&d).exists() || !self.edits.lock().unwrap().has_local(&d) {
                                let _ = std::fs::write(self.fp_file(&d), tree::remote_fp(&f, Kind::File));
                            }
                            std::fs::rename(self.cache_file(src), self.cache_file(&d)).map_err(|_| Errno::EIO)?;
                            let writers = {
                                let mut e = self.edits.lock().unwrap();
                                e.new.remove(src);
                                e.generation.remove(src);
                                e.writers.remove(src)
                            };
                            let _ = std::fs::remove_file(self.new_meta(src));
                            self.inodes.lock().unwrap().rekey(src, &d);
                            self.mark_dirty(&d);
                            let d_meta = {
                                let mut e = self.edits.lock().unwrap();
                                if let Some(w) = writers {
                                    e.writers.insert(d.clone(), w);
                                }
                                e.dirty.get(&d).cloned()
                            };
                            if let Some(dm) = d_meta {
                                self.save_dirty(&d, &dm);
                            }
                            if self.edits.lock().unwrap().writers.get(&d).copied().unwrap_or(0) == 0 {
                                self.queue_upload(&d);
                            }
                            self.announce(&f);
                            return Ok(());
                        }
                        Some(Node::New(_)) => {
                            self.forget_local(&d);
                            let _ = std::fs::remove_file(self.cache_file(&d));
                        }
                        Some(Node::Remote(_, Kind::Dir)) | Some(Node::Root) => return Err(Errno::EISDIR),
                        Some(Node::Remote(..)) => return Err(Errno::EACCES),
                        None => {}
                    }
                }
                n.parent = to.to_string();
                n.name = newname.to_string();
                n.local_only = self.excluded(to, newname);
                let writers = {
                    let mut e = self.edits.lock().unwrap();
                    e.new.insert(src.to_string(), n.clone());
                    e.writers.get(src).copied().unwrap_or(0)
                };
                self.save_new(src, &n);
                if !n.local_only && writers == 0 {
                    self.queue_upload(src);
                }
                Ok(())
            }
            Node::Remote(f, kind) => {
                if let Some(d) = dst {
                    match self.node(&d) {
                        Some(Node::New(_)) => {
                            self.forget_local(&d);
                            let _ = std::fs::remove_file(self.cache_file(&d));
                        }
                        Some(Node::Remote(g, gk)) => {
                            if gk == Kind::Dir {
                                if kind != Kind::Dir {
                                    return Err(Errno::EISDIR);
                                }
                                if !self.folder_empty(&d) {
                                    return Err(Errno::ENOTEMPTY);
                                }
                            } else if kind == Kind::Dir {
                                return Err(Errno::ENOTDIR);
                            }
                            if self.no_delete {
                                return Err(Errno::EPERM);
                            }
                            self.rt.block_on(delete_remote(self, &g)).map_err(|e| {
                                warn!(pair = %self.name, "{e:#}");
                                Errno::EIO
                            })?;
                            self.forget_local(&d);
                            self.forget_remote(&d);
                        }
                        Some(Node::Root) => return Err(Errno::EISDIR),
                        None => {}
                    }
                }
                let new_remote = (name != newname).then(|| util::local_to_remote_name(newname));
                let moved = from != to;
                let g = block(
                    &format!("renaming '{name}'"),
                    self.rt.block_on(self.drive.update_metadata(
                        &f.id,
                        new_remote.as_deref(),
                        moved.then_some(from),
                        moved.then_some(to),
                    )),
                )?;
                info!(pair = %self.name, "Renamed in cloud: {name} → {newname}");
                self.remember(g);
                Ok(())
            }
        }
    }
}
