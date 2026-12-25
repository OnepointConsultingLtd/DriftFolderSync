//! Switching a folder between a full copy and files on demand.
//!
//! - Full copy → on demand: every synced file is moved into the download
//!   cache (instant on the same disk), so everything stays available
//!   offline and nothing is transferred; space can be freed afterwards.
//!   Files excluded from syncing are moved next to the folder, into
//!   "<folder> (kept on this computer)", so nothing disappears.
//! - On demand → full copy: downloaded files are moved into place and the
//!   rest is downloaded by the normal sync, which can be paused.
//!
//! Both refuse while files wait to be uploaded and name the programs that
//! have files open in the folder (or are browsing it).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::config::{self, SyncPair};
use crate::db::{Db, Kind, Op};
use crate::localfs::{self, Filter};
use crate::tree::{self, Mapping, RemoteTree};
use crate::util::human_bytes;

/// What a switch would do, for the confirmation dialog.
pub struct Preview {
    pub title: String,
    pub text: String,
    /// Reasons it can't go ahead now.
    pub blockers: Vec<String>,
}

/// The sync database used by the service.
pub fn open_db() -> Result<Db> {
    Db::open(&crate::paths::data_dir().join("state.db"))
}

/// Programs with files open in `dir`, or working in it: "dolphin (pid 123)".
pub fn processes_using(dir: &Path) -> Vec<String> {
    let me = std::process::id();
    let mut out = vec![];
    let Ok(procs) = std::fs::read_dir("/proc") else { return out };
    for p in procs.flatten() {
        let Ok(pid) = p.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == me {
            continue;
        }
        let inside = |l: PathBuf| l.starts_with(dir);
        let mut hit = std::fs::read_link(p.path().join("cwd")).is_ok_and(inside);
        if !hit {
            if let Ok(fds) = std::fs::read_dir(p.path().join("fd")) {
                hit = fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(inside));
            }
        }
        if hit {
            let comm = std::fs::read_to_string(p.path().join("comm")).unwrap_or_default();
            let comm = comm.trim();
            // Our own service holds the folder open; that's expected.
            if !comm.starts_with("driftfoldersync") {
                out.push(format!("{comm} (pid {pid})"));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
}

fn kept_dir(local: &Path) -> PathBuf {
    let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "folder".into());
    local.with_file_name(format!("{name} (kept on this computer)"))
}

/// Changes in the on-demand cache not uploaded yet.
fn pending_uploads(pair: &str) -> usize {
    std::fs::read_dir(crate::ondemand::cache_dir(pair))
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.ends_with(".new") || n.ends_with(".dirty")
                })
                .count()
        })
        .unwrap_or(0)
}

/// The saved cloud listing of a folder, as a tree.
fn saved_tree(db: &Db, cfg: &SyncPair, mapping: Mapping) -> Result<RemoteTree> {
    let root = db.get_kv(&cfg.name, "root_id")?.context("this folder hasn't been synced yet")?;
    let mut t = RemoteTree::new(root, mapping);
    t.load(db.load_remote(&cfg.name)?);
    t.reindex(&HashMap::new());
    Ok(t)
}

pub fn preview(db: &Db, cfg: &SyncPair, to_on_demand: bool) -> Result<Preview> {
    if cfg.scope != crate::config::Scope::Folder {
        bail!(
            "switching isn't available yet for folders that cover several drives or “Shared with me”; \
             remove the folder and add it again with the other setting"
        );
    }
    let mut blockers = vec![];
    let mut lines = vec![];
    if to_on_demand {
        let base = db.load_entries(&cfg.name)?;
        let filter = Filter::new(cfg)?;
        let mut local = HashMap::new();
        let mut unknown = vec![];
        localfs::scan(&cfg.local, "", &filter, cfg.symlinks, &mut local, &mut unknown);
        let unsynced = local
            .iter()
            .filter(|(_, l)| l.kind == Kind::File)
            .filter(|(p, l)| base.get(*p).is_none_or(|b| b.size != l.size || b.mtime_ns != l.mtime_ns))
            .count();
        if unsynced > 0 {
            blockers.push(format!(
                "{unsynced} file(s) have changes that aren't synced yet. Resume the folder until they are (it needn't finish \
                 downloading everything), then try again."
            ));
        }
        if !unknown.is_empty() {
            blockers.push(format!("{} item(s) couldn't be read; check their permissions first.", unknown.len()));
        }
        let (n, bytes) = base
            .values()
            .filter(|e| matches!(e.kind, Kind::File | Kind::Symlink))
            .fold((0u64, 0u64), |(n, b), e| (n + 1, b + e.size));
        lines.push(format!(
            "Everything now on this computer ({n} files, {}) stays available offline: nothing is downloaded or uploaded. \
             Afterwards you can free up space on any files or folders (right-click → Free up space).",
            human_bytes(bytes)
        ));
        let excluded = all_files(&cfg.local)?.iter().filter(|p| !local.contains_key(*p) && !is_partial_download(p)).count();
        if excluded > 0 {
            lines.push(format!(
                "{excluded} file(s) excluded from syncing will be moved to “{}”, so they aren't lost.",
                kept_dir(&cfg.local).display()
            ));
        }
        if cfg.google_docs == crate::config::GoogleDocsMode::Export {
            lines.push("Google Docs exported as Office files will appear as link files instead.".into());
        }
        lines.push("The folder stops syncing for a moment while it is switched.".into());
    } else {
        if pending_uploads(&cfg.name) > 0 {
            blockers.push("Some changes are still waiting to upload; wait until the folder is up to date.".into());
        }
        let mapping = Mapping { docs: cfg.google_docs, symlinks: cfg.symlinks };
        let t = saved_tree(db, cfg, mapping)?;
        let cache = crate::ondemand::cache_dir(&cfg.name);
        let (mut have, mut need, mut n_need) = (0u64, 0u64, 0u64);
        for p in t.paths() {
            if let Some((f, Kind::File | Kind::Symlink)) = t.by_path(p) {
                let fp = std::fs::read_to_string(cache.join(format!("{}.fp", f.id))).unwrap_or_default();
                if fp == tree::remote_fp(f, Kind::File) && cache.join(&f.id).exists() {
                    have += f.size_u64();
                } else {
                    need += f.size_u64();
                    n_need += 1;
                }
            }
        }
        lines.push(format!(
            "{n_need} file(s) ({}) will be downloaded so that everything is on this computer; {} is already here.",
            human_bytes(need),
            human_bytes(have)
        ));
        match free_space(&cfg.local) {
            Some(free) if need > free.saturating_sub(free / 20) => blockers.push(format!(
                "Not enough free space: {} is needed but only {} is free.",
                human_bytes(need),
                human_bytes(free)
            )),
            Some(free) => lines.push(format!("Free space: {}.", human_bytes(free))),
            None => {}
        }
        lines.push("You can pause the folder at any time while it downloads, or switch back.".into());
    }
    let procs = processes_using(&cfg.local);
    if !procs.is_empty() {
        blockers.push(format!(
            "These programs have files open in the folder or are showing it; close them or move them out of the folder first: {}.",
            procs.join(", ")
        ));
    }
    let title = if to_on_demand { "Switch to files on demand" } else { "Switch to a full copy" };
    Ok(Preview { title: format!("{title}: {}", cfg.name), text: lines.join("\n\n"), blockers })
}

/// A download that was cut off (by pausing, say): our own temporary file.
fn is_partial_download(rel: &str) -> bool {
    rel.rsplit('/').next().is_some_and(|n| n.starts_with(localfs::TMP_PREFIX))
}

/// Every file and symlink below `root` (relative paths), folders excluded.
/// Empty if `root` doesn't exist (a folder that has never synced).
fn all_files(root: &Path) -> Result<Vec<String>> {
    let mut out = vec![];
    if !root.try_exists().with_context(|| format!("reading {}", root.display()))? {
        return Ok(out);
    }
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        let full = if dir.is_empty() { root.to_path_buf() } else { root.join(&dir) };
        for e in std::fs::read_dir(&full).with_context(|| format!("reading {}", full.display()))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            if e.file_type()?.is_dir() {
                stack.push(rel);
            } else {
                out.push(rel);
            }
        }
    }
    Ok(out)
}

/// Moves and writes done so far, so a failed switch can be undone.
#[derive(Default)]
struct Undo {
    moved: Vec<(PathBuf, PathBuf)>,
    links: Vec<(PathBuf, PathBuf)>,
    written: Vec<PathBuf>,
}

impl Undo {
    fn mv(&mut self, from: &Path, to: &Path) -> Result<()> {
        move_file(from, to)?;
        self.moved.push((from.to_path_buf(), to.to_path_buf()));
        Ok(())
    }
    fn write(&mut self, path: &Path, data: &[u8]) -> Result<()> {
        std::fs::write(path, data)?;
        self.written.push(path.to_path_buf());
        Ok(())
    }
    /// Put everything back as it was.
    fn rollback(self) {
        for (from, to) in self.moved.into_iter().rev() {
            if let Err(e) = move_file(&to, &from) {
                warn!("could not move {} back to {}: {e:#}", to.display(), from.display());
            }
        }
        for (link, target) in self.links {
            let _ = std::os::unix::fs::symlink(target, link);
        }
        for p in self.written {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(from, to)?;
            std::fs::remove_file(from)?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("moving {}", from.display())),
    }
}

/// Remove empty folders below `dir` (not `dir` itself), deepest first.
fn remove_empty_dirs_below(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_dirs_below(&e.path());
                let _ = std::fs::remove_dir(e.path());
            }
        }
    }
}

/// Convert a (stopped) full-copy folder to files on demand. Either it
/// completes, or everything is put back as it was.
pub fn to_on_demand(db: &Db, cfg: &SyncPair) -> Result<String> {
    let mut undo = Undo::default();
    match move_into_cache(db, cfg, &mut undo) {
        Ok(r) => finish_on_demand(db, cfg, r),
        Err(e) => {
            undo.rollback();
            remove_empty_dirs_below(&kept_dir(&cfg.local));
            Err(e.context("nothing was changed"))
        }
    }
}

fn move_into_cache(db: &Db, cfg: &SyncPair, undo: &mut Undo) -> Result<(u64, u64, usize)> {
    let name = &cfg.name;
    let cache = crate::ondemand::cache_dir(name);
    std::fs::create_dir_all(&cache)?;
    std::fs::create_dir_all(&cfg.local)?;
    let base = db.load_entries(name)?;
    let (mut moved, mut bytes) = (0u64, 0u64);
    for (path, e) in &base {
        let src = cfg.local.join(path);
        let Ok(md) = std::fs::symlink_metadata(&src) else { continue };
        match e.kind {
            Kind::File => {
                use std::os::unix::fs::MetadataExt;
                let mtime = md.mtime() * 1_000_000_000 + md.mtime_nsec();
                if md.len() == e.size && mtime == e.mtime_ns {
                    undo.mv(&src, &cache.join(&e.remote_id))?;
                    undo.write(&cache.join(format!("{}.fp", e.remote_id)), e.remote_fp.as_bytes())?;
                    moved += 1;
                    bytes += e.size;
                }
            }
            Kind::Symlink => {
                if let Ok(target) = std::fs::read_link(&src) {
                    undo.write(&cache.join(&e.remote_id), target.to_string_lossy().as_bytes())?;
                    undo.write(&cache.join(format!("{}.fp", e.remote_id)), e.remote_fp.as_bytes())?;
                    std::fs::remove_file(&src)?;
                    undo.links.push((src, target));
                }
            }
            // Link files are generated by the on-demand folder itself.
            Kind::Link | Kind::Export => {
                undo.mv(&src, &cache.join(format!("{}.link-backup", e.remote_id)))?;
            }
            Kind::Dir => {}
        }
    }
    // Whatever is left (excluded or unsynced) moves next to the folder.
    let kept = kept_dir(&cfg.local);
    let (partial, rest): (Vec<_>, Vec<_>) = all_files(&cfg.local)?.into_iter().partition(|p| is_partial_download(p));
    for rel in &partial {
        std::fs::remove_file(cfg.local.join(rel))?;
    }
    for rel in &rest {
        undo.mv(&cfg.local.join(rel), &kept.join(rel))?;
    }
    remove_empty_dirs_below(&cfg.local);
    let left: Vec<String> = std::fs::read_dir(&cfg.local)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    if !left.is_empty() {
        bail!("{} could not be emptied (left: {})", cfg.local.display(), left.join(", "));
    }
    Ok((moved, bytes, rest.len()))
}

fn finish_on_demand(db: &Db, cfg: &SyncPair, (moved, bytes, kept_n): (u64, u64, usize)) -> Result<String> {
    let name = &cfg.name;
    let cache = crate::ondemand::cache_dir(name);
    // Backups of regenerated link files are no longer needed.
    if let Ok(rd) = std::fs::read_dir(&cache) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().ends_with(".link-backup") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // The cloud listing is kept; the per-file sync records are not needed.
    let base = db.load_entries(name)?;
    let ops: Vec<Op> = base.keys().map(|p| Op::DelEntry(p.clone())).collect();
    db.apply(name, &ops)?;
    if let Some(root) = db.get_kv(name, "root_id")? {
        db.set_kv(name, "listing_root", &root)?;
    }
    config::set_pair_key(crate::scopes::parent_name(name), "files_on_demand", true.into())?;
    info!(pair = %name, "switched to files on demand: {moved} files ({}) kept offline, {kept_n} moved aside", human_bytes(bytes));
    let mut msg = format!("“{name}” now uses files on demand. All {moved} files ({}) are still available offline.", human_bytes(bytes));
    if kept_n > 0 {
        msg.push_str(&format!(
            " {kept_n} file(s) that weren't synced were moved to “{}”.",
            kept_dir(&cfg.local).display()
        ));
    }
    Ok(msg)
}

/// Convert a (stopped, unmounted) on-demand folder to a full copy.
pub fn to_full_copy(db: &Db, cfg: &SyncPair) -> Result<String> {
    let name = &cfg.name;
    if pending_uploads(name) > 0 {
        bail!("some changes are still waiting to upload");
    }
    std::fs::create_dir_all(&cfg.local)?;
    if std::fs::read_dir(&cfg.local)?.next().is_some() {
        bail!("{} isn't empty (is it still mounted?)", cfg.local.display());
    }
    let mapping = Mapping { docs: cfg.google_docs, symlinks: cfg.symlinks };
    let t = saved_tree(db, cfg, mapping)?;
    let mut undo = Undo::default();
    let placed = match place_cached_files(cfg, &t, &mut undo) {
        Ok(n) => n,
        Err(e) => {
            undo.rollback();
            remove_empty_dirs_below(&cfg.local);
            return Err(e.context("nothing was changed"));
        }
    };
    let cache = crate::ondemand::cache_dir(name);
    let _ = std::fs::remove_dir_all(&cache);
    // The engine compares from scratch (its mapping record is gone).
    db.clear_pair(name)?;
    config::set_pair_key(crate::scopes::parent_name(name), "files_on_demand", false.into())?;
    info!(pair = %name, "switched to a full copy: {placed} downloaded files moved into place");
    Ok(format!(
        "“{name}” is now a full copy. {placed} file(s) that were already downloaded are in place; the rest is downloading."
    ))
}

fn place_cached_files(cfg: &SyncPair, t: &RemoteTree, undo: &mut Undo) -> Result<u64> {
    let cache = crate::ondemand::cache_dir(&cfg.name);
    let mut placed = 0u64;
    for p in t.paths() {
        let Some((f, kind)) = t.by_path(p) else { continue };
        let dst = cfg.local.join(p);
        match kind {
            Kind::Dir => {
                std::fs::create_dir_all(&dst)?;
            }
            Kind::File | Kind::Symlink => {
                let fp = std::fs::read_to_string(cache.join(format!("{}.fp", f.id))).unwrap_or_default();
                let src = cache.join(&f.id);
                if fp != tree::remote_fp(f, Kind::File) || !src.exists() {
                    continue; // downloaded by the normal sync
                }
                if kind == Kind::Symlink {
                    let target = std::fs::read_to_string(&src)?;
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::os::unix::fs::symlink(target.trim_end_matches('\n'), &dst)?;
                    undo.written.push(dst.clone());
                } else {
                    undo.mv(&src, &dst)?;
                    // Same date as the cloud copy, so the first sync sees
                    // that it's already there and doesn't transfer it.
                    let _ = localfs::set_mtime(&dst, f.mtime_ns());
                }
                placed += 1;
            }
            Kind::Link | Kind::Export => {}
        }
    }
    Ok(placed)
}

/// Carry out a switch for a stopped folder.
pub fn switch(db: &Db, cfg: &SyncPair, on_demand: bool) -> Result<String> {
    if cfg.scope != crate::config::Scope::Folder {
        bail!("switching isn't available yet for this kind of folder");
    }
    let procs = processes_using(&cfg.local);
    if !procs.is_empty() {
        bail!("close these programs or move them out of the folder first: {}", procs.join(", "));
    }
    let r = if on_demand { to_on_demand(db, cfg) } else { to_full_copy(db, cfg) };
    if let Err(e) = &r {
        warn!(pair = %cfg.name, "switching failed: {e:#}");
    }
    r
}
