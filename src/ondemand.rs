//! Files on demand (phase 1: read-only).
//!
//! The sync folder becomes a FUSE mount that shows the whole cloud tree with
//! real names, sizes and dates, but downloads a file's content only when an
//! app first opens it. Downloaded content is kept in a cache under
//! `~/.cache/driftfoldersync/ondemand/<folder>/`. Listing never touches the
//! network: the tree is kept current from Drive's change feed.
//!
//! Known indexers only ever see files that are already downloaded, and
//! thumbnailers may only fetch small images and PDFs, so browsing or search
//! indexing doesn't download the whole Drive.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, MountOption,
    OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatx,
    ReplyXattr, Request, SessionACL, StatxMask, IoctlFlags, ReplyIoctl,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::{GoogleDocsMode, SyncPair};
use crate::db::Kind;
use crate::drive::{DriveClient, DriveFile};
use crate::engine::{Command, Env};
use crate::localfs;
use crate::status::State;
use crate::tree::{self, Mapping, RemoteTree};

const TTL: Duration = Duration::from_secs(1);
/// Extended attribute through which file managers read a file's state:
/// "cloud" (not downloaded) or "local" (available on this computer).
pub const STATE_XATTR: &str = "user.driftfoldersync.state";
const ROOT_INO: u64 = 1;
/// Thumbnailers may download images and PDFs up to this size.
const THUMBNAIL_LIMIT: u64 = 10 * 1024 * 1024;

// ------------------------------------------------------------------ callers

#[derive(Debug, Clone, Copy, PartialEq)]
enum Caller {
    Normal,
    Indexer,
    Thumbnailer,
    /// A file manager peeking at a file (to tell its type, for example).
    FileManager,
}

/// File managers read the start of files to tell their type. That must not
/// download them; only the first `HEAD` bytes are fetched, kept in memory.
const FILE_MANAGERS: &[&str] = &[
    "dolphin", "nautilus", "nemo", "thunar", "caja", "pcmanfm", "pcmanfm-qt", "konqueror", "krusader",
    "plasmashell", "kioworker", "krunner", "xdg-desktop-por",
];
const HEAD: u64 = 256 * 1024;

/// Processes that crawl every file. `/proc/<pid>/comm` is cut to 15 bytes.
const INDEXERS: &[&str] = &[
    "baloo_file",
    "baloo_file_extr",
    "baloorunner",
    "tracker-extract",
    "tracker-miner-f",
    "localsearch",
    "updatedb",
    "plocate",
    "mlocate",
    "zeitgeist",
];

fn classify_caller(pid: u32) -> Caller {
    if pid == 0 {
        return Caller::Normal;
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let comm = comm.trim();
    if INDEXERS.iter().any(|p| comm.starts_with(p)) {
        return Caller::Indexer;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline).to_ascii_lowercase();
    if comm.contains("thumb") || cmdline.contains("thumbnail") {
        return Caller::Thumbnailer;
    }
    if FILE_MANAGERS.contains(&comm) {
        return Caller::FileManager;
    }
    Caller::Normal
}

fn process_name(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|s| s.trim().to_string()).unwrap_or_else(|_| format!("pid {pid}"))
}

fn may_download(caller: Caller, f: &DriveFile) -> bool {
    match caller {
        Caller::Normal | Caller::FileManager => true,
        Caller::Indexer => false,
        Caller::Thumbnailer => {
            f.size_u64() <= THUMBNAIL_LIMIT
                && (f.mime_type.starts_with("image/") || f.mime_type == "application/pdf")
        }
    }
}

// ------------------------------------------------------------------ shared state

struct Inodes {
    by_id: HashMap<String, u64>,
    by_ino: HashMap<u64, String>,
    next: u64,
}

impl Inodes {
    fn new(root: &str) -> Self {
        let mut s = Self { by_id: HashMap::new(), by_ino: HashMap::new(), next: ROOT_INO + 1 };
        s.by_id.insert(root.to_string(), ROOT_INO);
        s.by_ino.insert(ROOT_INO, root.to_string());
        s
    }
    fn ino(&mut self, id: &str) -> u64 {
        if let Some(i) = self.by_id.get(id) {
            return *i;
        }
        let i = self.next;
        self.next += 1;
        self.by_id.insert(id.to_string(), i);
        self.by_ino.insert(i, id.to_string());
        i
    }
}

pub struct Shared {
    name: String,
    /// The mount point (the sync folder).
    local: PathBuf,
    tree: RwLock<RemoteTree>,
    inodes: Mutex<Inodes>,
    cache: PathBuf,
    drive: Arc<DriveClient>,
    rt: Handle,
    email: String,
    acknowledge_abuse: bool,
    /// One lock per file being downloaded, so concurrent opens share it.
    downloads: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// First bytes of cloud-only files, for file managers: id → (fingerprint, bytes).
    heads: Mutex<HashMap<String, (String, Arc<Vec<u8>>)>>,
    uid: u32,
    gid: u32,
}

impl Shared {
    fn cache_file(&self, id: &str) -> PathBuf {
        self.cache.join(id)
    }

    fn fp_file(&self, id: &str) -> PathBuf {
        self.cache.join(format!("{id}.fp"))
    }

    /// True if the cached content is the cloud's current version.
    fn cached(&self, f: &DriveFile) -> bool {
        std::fs::read_to_string(self.fp_file(&f.id)).is_ok_and(|fp| fp == tree::remote_fp(f, Kind::File))
            && self.cache_file(&f.id).exists()
    }

    /// The first `HEAD` bytes of `f`, without downloading the whole file.
    fn head(&self, f: &DriveFile) -> Result<Arc<Vec<u8>>> {
        let fp = tree::remote_fp(f, Kind::File);
        if let Some((hfp, bytes)) = self.heads.lock().unwrap().get(&f.id) {
            if *hfp == fp {
                return Ok(bytes.clone());
            }
        }
        let bytes = Arc::new(self.rt.block_on(self.drive.download_head(f, HEAD, self.acknowledge_abuse))?);
        let mut heads = self.heads.lock().unwrap();
        if heads.len() >= 512 {
            heads.clear(); // simple bound; heads are cheap to fetch again
        }
        heads.insert(f.id.clone(), (fp, bytes.clone()));
        Ok(bytes)
    }

    /// Download `f` into the cache unless it is already there.
    fn fetch(&self, f: &DriveFile, why: &str) -> Result<()> {
        let lock = self.downloads.lock().unwrap().entry(f.id.clone()).or_default().clone();
        let _g = lock.lock().unwrap();
        if self.cached(f) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.cache)?;
        let part = self.cache.join(format!("{}.part", f.id));
        let started = std::time::Instant::now();
        let res = self.rt.block_on(self.drive.download(f, &part, self.acknowledge_abuse, &|_| {}));
        if let Err(e) = res {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::fs::rename(&part, self.cache_file(&f.id))?;
        std::fs::write(self.fp_file(&f.id), tree::remote_fp(f, Kind::File))?;
        self.announce(f);
        info!(
            pair = %self.name,
            "Downloaded on demand: {} ({}, {:.1}s, for {why})",
            f.name,
            crate::util::human_bytes(f.size_u64()),
            started.elapsed().as_secs_f32()
        );
        Ok(())
    }

    /// Drop the cached copy of `f`; returns the bytes freed, if any.
    fn evict(&self, f: &DriveFile) -> Option<u64> {
        let lock = self.downloads.lock().unwrap().entry(f.id.clone()).or_default().clone();
        let _g = lock.lock().unwrap();
        let path = self.cache_file(&f.id);
        let n = std::fs::metadata(&path).ok()?.len();
        let _ = std::fs::remove_file(self.fp_file(&f.id));
        std::fs::remove_file(&path).ok()?;
        self.announce(f);
        info!(pair = %self.name, "Freed up space: {} ({})", f.name, crate::util::human_bytes(n));
        Some(n)
    }

    /// Tell file managers that `f` changed state, so its icon updates.
    /// FUSE folders get no inotify events; KDE listens for KDirNotify.
    fn announce(&self, f: &DriveFile) {
        let Some(rel) = self.tree.read().unwrap().path_of(&f.id).cloned() else { return };
        let Ok(url) = url::Url::from_file_path(self.local.join(rel)) else { return };
        self.rt.spawn(files_changed(vec![url.to_string()]));
    }

    fn link_contents(&self, f: &DriveFile) -> String {
        let url = f.web_view_link.clone().unwrap_or_else(|| format!("https://drive.google.com/open?id={}", f.id));
        localfs::link_file_contents(&url, &f.id, &self.email)
    }

    fn id_of(&self, ino: INodeNo) -> Option<String> {
        self.inodes.lock().unwrap().by_ino.get(&ino.0).cloned()
    }

    fn time(ns: i64) -> SystemTime {
        if ns <= 0 {
            SystemTime::UNIX_EPOCH
        } else {
            SystemTime::UNIX_EPOCH + Duration::from_nanos(ns as u64)
        }
    }

    fn attr_of(&self, ino: u64, id: &str) -> Option<FileAttr> {
        let tree = self.tree.read().unwrap();
        let (kind, size, mtime, cached) = if id == tree.root {
            (Kind::Dir, 0, 0, false)
        } else {
            let f = tree.get(id)?;
            let (_, kind) = tree.by_path(tree.path_of(id)?)?;
            match kind {
                Kind::Dir => (kind, 0, f.mtime_ns(), false),
                Kind::Link | Kind::Export => (kind, self.link_contents(f).len() as u64, f.mtime_ns(), true),
                Kind::File | Kind::Symlink => (kind, f.size_u64(), f.mtime_ns(), self.cached(f)),
            }
        };
        let t = Self::time(mtime);
        Some(FileAttr {
            ino: INodeNo(ino),
            size,
            // Only what is really stored locally, as for sparse files.
            blocks: if cached { size.div_ceil(512) } else { 0 },
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: match kind {
                Kind::Dir => FileType::Directory,
                Kind::Symlink => FileType::Symlink,
                _ => FileType::RegularFile,
            },
            perm: if kind == Kind::Dir { 0o755 } else { 0o644 },
            nlink: if kind == Kind::Dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    /// The item and its kind for an inode (None for the root).
    fn item(&self, ino: INodeNo) -> Result<Option<(DriveFile, Kind)>, Errno> {
        let id = self.id_of(ino).ok_or(Errno::ENOENT)?;
        let tree = self.tree.read().unwrap();
        if id == tree.root {
            return Ok(None);
        }
        let f = tree.get(&id).ok_or(Errno::ENOENT)?;
        let (_, kind) = tree.path_of(&id).and_then(|p| tree.by_path(p)).ok_or(Errno::ENOENT)?;
        Ok(Some((f.clone(), kind)))
    }
}

async fn files_changed(urls: Vec<String>) {
    static BUS: tokio::sync::OnceCell<Option<zbus::Connection>> = tokio::sync::OnceCell::const_new();
    let conn = BUS.get_or_init(|| async { zbus::Connection::session().await.ok() }).await;
    if let Some(c) = conn {
        let _ = c.emit_signal(None::<&str>, "/", "org.kde.KDirNotify", "FilesChanged", &(urls,)).await;
    }
}

// ------------------------------------------------------------------ registry

/// The mounted on-demand folders, for requests that arrive over the
/// control socket ("free up space").
static MOUNTED: Mutex<Vec<(PathBuf, Arc<Shared>)>> = Mutex::new(Vec::new());

fn register(local: PathBuf, s: Arc<Shared>) {
    MOUNTED.lock().unwrap().push((local, s));
}

fn unregister(s: &Arc<Shared>) {
    MOUNTED.lock().unwrap().retain(|(_, x)| !Arc::ptr_eq(x, s));
}

/// Remove the downloaded copies of `paths` (files, or folders recursively)
/// from the cache, so they are cloud-only again. Returns (files, bytes).
pub fn free_up(paths: &[PathBuf]) -> Result<(usize, u64)> {
    let mounted = MOUNTED.lock().unwrap().clone();
    let (mut files, mut bytes) = (0usize, 0u64);
    for p in paths {
        let Some((root, s)) = mounted.iter().find(|(root, _)| p.starts_with(root)) else {
            bail!("{} is not in a files-on-demand folder", p.display());
        };
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        let ids: Vec<DriveFile> = {
            let tree = s.tree.read().unwrap();
            let mut v = vec![];
            let mut add = |rel: &str| {
                if let Some((f, Kind::File | Kind::Symlink)) = tree.by_path(rel) {
                    v.push(f.clone());
                }
            };
            if rel.is_empty() || matches!(tree.by_path(&rel), Some((_, Kind::Dir))) {
                for r in tree.paths_under(&rel).cloned().collect::<Vec<_>>() {
                    add(&r);
                }
                if rel.is_empty() {
                    for r in tree.paths().cloned().collect::<Vec<_>>() {
                        add(&r);
                    }
                }
            } else {
                add(&rel);
            }
            v
        };
        for f in ids {
            if let Some(n) = s.evict(&f) {
                files += 1;
                bytes += n;
            }
        }
    }
    Ok((files, bytes))
}

// ------------------------------------------------------------------ FUSE

struct OnDemandFs(Arc<Shared>);

impl Filesystem for OnDemandFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let s = &self.0;
        let Some(pid) = s.id_of(parent) else { return reply.error(Errno::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(Errno::ENOENT) };
        let id = {
            let tree = s.tree.read().unwrap();
            let base = if pid == tree.root { Some(String::new()) } else { tree.path_of(&pid).cloned() };
            let Some(base) = base else { return reply.error(Errno::ENOENT) };
            let rel = if base.is_empty() { name.to_string() } else { format!("{base}/{name}") };
            match tree.by_path(&rel) {
                Some((f, _)) => f.id.clone(),
                None => return reply.error(Errno::ENOENT),
            }
        };
        let ino = s.inodes.lock().unwrap().ino(&id);
        match s.attr_of(ino, &id) {
            Some(a) => reply.entry(&TTL, &a, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let s = &self.0;
        let Some(id) = s.id_of(ino) else { return reply.error(Errno::ENOENT) };
        match s.attr_of(ino.0, &id) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let s = &self.0;
        let Some(id) = s.id_of(ino) else { return reply.error(Errno::ENOENT) };
        let kids = {
            let tree = s.tree.read().unwrap();
            if id != tree.root && tree.path_of(&id).and_then(|p| tree.by_path(p)).map(|(_, k)| k) != Some(Kind::Dir) {
                return reply.error(Errno::ENOTDIR);
            }
            tree.children(&id)
        };
        let mut entries: Vec<(u64, FileType, String)> =
            vec![(ino.0, FileType::Directory, ".".into()), (ino.0, FileType::Directory, "..".into())];
        {
            let mut inodes = s.inodes.lock().unwrap();
            for (name, cid, kind) in kids {
                let ft = match kind {
                    Kind::Dir => FileType::Directory,
                    Kind::Symlink => FileType::Symlink,
                    _ => FileType::RegularFile,
                };
                entries.push((inodes.ino(&cid), ft, name));
            }
        }
        for (i, (ino, ft, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), (i + 1) as u64, ft, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _k: bool, reply: ReplyOpen) {
        let s = &self.0;
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let (f, kind) = match s.item(ino) {
            Ok(Some(x)) => x,
            Ok(None) => return reply.error(Errno::EISDIR),
            Err(e) => return reply.error(e),
        };
        match kind {
            Kind::Dir => return reply.error(Errno::EISDIR),
            Kind::Link | Kind::Export => return reply.opened(FileHandle(0), FopenFlags::empty()),
            _ => {}
        }
        // Nothing is downloaded on open: what is needed depends on what the
        // caller reads (a file manager peeking at the type reads a little).
        if !s.cached(&f) {
            let caller = classify_caller(req.pid());
            if !may_download(caller, &f) {
                debug!(pair = %s.name, "not downloading '{}' for {caller:?} (pid {})", f.name, req.pid());
                return reply.error(Errno::EACCES);
            }
        }
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let s = &self.0;
        let (f, kind) = match s.item(ino) {
            Ok(Some(x)) => x,
            Ok(None) => return reply.error(Errno::EISDIR),
            Err(e) => return reply.error(e),
        };
        if matches!(kind, Kind::Link | Kind::Export) {
            let text = s.link_contents(&f).into_bytes();
            let start = (offset as usize).min(text.len());
            let end = (start + size as usize).min(text.len());
            return reply.data(&text[start..end]);
        }
        if !s.cached(&f) {
            let caller = classify_caller(req.pid());
            let end = offset.saturating_add(size as u64);
            if caller == Caller::FileManager && end <= HEAD {
                return match s.head(&f) {
                    Ok(bytes) => {
                        let start = (offset as usize).min(bytes.len());
                        let stop = (end as usize).min(bytes.len());
                        reply.data(&bytes[start..stop])
                    }
                    Err(e) => {
                        warn!(pair = %s.name, "could not read the start of '{}': {e:#}", f.name);
                        reply.error(Errno::EIO)
                    }
                };
            }
            if let Err(e) = s.fetch(&f, &process_name(req.pid())) {
                warn!(pair = %s.name, "could not download '{}': {e:#}", f.name);
                return reply.error(Errno::EIO);
            }
        }
        let file = match std::fs::File::open(s.cache_file(&f.id)) {
            Ok(file) => file,
            Err(_) => return reply.error(Errno::EIO),
        };
        let mut buf = vec![0u8; size as usize];
        let mut got = 0;
        while got < buf.len() {
            match file.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => return reply.error(Errno::EIO),
            }
        }
        reply.data(&buf[..got]);
    }

    /// Not offered: the kernel then uses getattr for statx(2), permanently.
    fn statx(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: Option<FileHandle>,
        _flags: u32,
        _mask: StatxMask,
        reply: ReplyStatx,
    ) {
        reply.error(Errno::ENOSYS);
    }

    /// No device controls (e.g. file-flag queries): "not supported".
    #[allow(clippy::too_many_arguments)]
    fn ioctl(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: IoctlFlags,
        _cmd: u32,
        _in_data: &[u8],
        _out_size: u32,
        reply: ReplyIoctl,
    ) {
        reply.error(Errno::ENOTTY);
    }

    /// Nothing to flush on a read-only file system.
    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        if name != STATE_XATTR {
            return reply.error(Errno::NO_XATTR);
        }
        let s = &self.0;
        let value: &[u8] = match s.item(ino) {
            Ok(Some((f, Kind::File | Kind::Symlink))) => {
                if s.cached(&f) {
                    b"local"
                } else {
                    b"cloud"
                }
            }
            Ok(Some((_, Kind::Link | Kind::Export))) => b"local",
            Ok(_) => return reply.error(Errno::NO_XATTR), // folders
            Err(e) => return reply.error(e),
        };
        if size == 0 {
            reply.size(value.len() as u32)
        } else if (size as usize) < value.len() {
            reply.error(Errno::ERANGE)
        } else {
            reply.data(value)
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let list: &[u8] = match self.0.item(ino) {
            Ok(Some((_, Kind::Dir))) | Ok(None) => b"",
            Ok(Some(_)) => b"user.driftfoldersync.state\0",
            Err(e) => return reply.error(e),
        };
        if size == 0 {
            reply.size(list.len() as u32)
        } else if (size as usize) < list.len() {
            reply.error(Errno::ERANGE)
        } else {
            reply.data(list)
        }
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        let s = &self.0;
        let (f, kind) = match s.item(ino) {
            Ok(Some(x)) => x,
            _ => return reply.error(Errno::EINVAL),
        };
        if kind != Kind::Symlink {
            return reply.error(Errno::EINVAL);
        }
        if !s.cached(&f) {
            // Link targets are tiny; anyone may fetch them, but not indexers.
            if classify_caller(req.pid()) == Caller::Indexer {
                return reply.error(Errno::EACCES);
            }
            if let Err(e) = s.fetch(&f, &process_name(req.pid())) {
                warn!(pair = %s.name, "could not download link '{}': {e:#}", f.name);
                return reply.error(Errno::EIO);
            }
        }
        match std::fs::read(s.cache_file(&f.id)) {
            Ok(t) => {
                let t = t.strip_suffix(b"\n").unwrap_or(&t);
                reply.data(t)
            }
            Err(_) => reply.error(Errno::EIO),
        }
    }
}

// ------------------------------------------------------------------ mount

/// Clear a mount left behind by a crash ("Transport endpoint is not connected").
fn clear_stale_mount(path: &Path) {
    if let Err(e) = std::fs::metadata(path) {
        if e.raw_os_error() == Some(libc::ENOTCONN) {
            warn!("clearing a stale mount at {}", path.display());
            let _ = std::process::Command::new("fusermount3").arg("-u").arg("-z").arg(path).status();
        }
    }
}

fn prepare_mountpoint(path: &Path) -> Result<()> {
    clear_stale_mount(path);
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    if std::fs::read_dir(path)?.next().is_some() {
        bail!(
            "{} is not empty. Files on demand needs an empty folder (converting a mirrored folder is not \
             supported yet)",
            path.display()
        );
    }
    Ok(())
}

pub fn cache_dir(pair: &str) -> PathBuf {
    let base = match std::env::var_os("XDG_CACHE_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => crate::paths::home().join(".cache"),
    };
    let safe: String = pair.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    base.join("driftfoldersync/ondemand").join(safe)
}

// ------------------------------------------------------------------ remote tree

async fn root_id(env: &Env, top: &str) -> Result<String> {
    let name = &env.cfg.name;
    crate::engine::reset_if_moved(&env.db, &env.cfg)?;
    if let Some(id) = env.db.get_kv(name, "root_id")? {
        let f = env.drive.get(&id).await?;
        if f.trashed {
            bail!("the cloud folder for '{name}' is in the Drive bin");
        }
        return Ok(id);
    }
    let id = env.drive.resolve_folder(top, &env.cfg.remote, false).await?;
    env.db.set_kv(name, "root_id", &id)?;
    Ok(id)
}

fn mapping(cfg: &SyncPair) -> Mapping {
    // Exports would need their size before they exist; offer links instead.
    let docs = match cfg.google_docs {
        GoogleDocsMode::Export => GoogleDocsMode::Link,
        m => m,
    };
    Mapping { docs, symlinks: cfg.symlinks }
}

/// Apply one batch from the change feed. Folders that appear (e.g. moved in
/// from elsewhere) are listed in full, as their contents are not in the feed.
async fn apply_changes(shared: &Shared, env: &Env, drive_id: Option<&str>, token: &str) -> Result<(String, bool)> {
    let (changes, new_token) = env.drive.changes(token, drive_id).await?;
    if changes.is_empty() {
        return Ok((new_token, false));
    }
    let mut new_folders = vec![];
    {
        let mut tree = shared.tree.write().unwrap();
        let mut pending: Vec<DriveFile> = vec![];
        for ch in changes {
            let Some(id) = ch.file_id.clone() else { continue };
            if id == tree.root {
                continue;
            }
            match ch.file {
                Some(f) if !ch.removed && !f.trashed => {
                    if f.parents.iter().any(|p| tree.contains(p)) {
                        if f.is_folder() && tree.get(&id).is_none() {
                            new_folders.push(id.clone());
                        }
                        tree.upsert(f);
                    } else if tree.get(&id).is_some() {
                        tree.remove(&id);
                    } else {
                        pending.push(f);
                    }
                }
                _ => {
                    if tree.get(&id).is_some() {
                        tree.remove(&id);
                    }
                }
            }
        }
        loop {
            let before = pending.len();
            let (ready, rest): (Vec<_>, Vec<_>) =
                pending.into_iter().partition(|f| f.parents.iter().any(|p| tree.contains(p)));
            for f in ready {
                if f.is_folder() {
                    new_folders.push(f.id.clone());
                }
                tree.upsert(f);
            }
            pending = rest;
            if pending.len() == before {
                break;
            }
        }
    }
    for folder in new_folders {
        let files = env.drive.list_tree(&folder, drive_id, |_| {}).await?;
        let mut tree = shared.tree.write().unwrap();
        for f in files {
            tree.upsert(f);
        }
    }
    let mut tree = shared.tree.write().unwrap();
    // Keep the saved listing current, so the next start is instant.
    let ops = std::mem::take(&mut tree.ops);
    env.db.apply(&env.cfg.name, &ops)?;
    tree.reindex(&HashMap::new());
    Ok((new_token, true))
}

/// List the whole cloud folder and save it, with the change-feed position
/// to continue from. Used the first time, or if that position has expired.
async fn full_listing(env: &Env, root: &str, drive_id: Option<&str>) -> Result<(RemoteTree, String)> {
    let name = &env.cfg.name;
    // Take the change token before listing so nothing is missed.
    let token = env.drive.start_page_token(drive_id).await?;
    env.status.update(name, |s| s.message = "Listing cloud files…".into());
    let status = env.status.clone();
    let n2 = name.clone();
    let files = env
        .drive
        .list_tree(root, drive_id, |n| status.update(&n2, |s| s.message = format!("Listing cloud files… {n}")))
        .await?;
    env.db.clear_remote(name)?;
    let ops: Vec<crate::db::Op> = files.iter().cloned().map(crate::db::Op::PutRemote).collect();
    env.db.apply(name, &ops)?;
    env.db.set_kv(name, "page_token", &token)?;
    env.db.set_kv(name, "listing_root", root)?;
    let mut tree = RemoteTree::new(root.to_string(), mapping(&env.cfg));
    tree.load(files);
    tree.reindex(&HashMap::new());
    Ok((tree, token))
}

/// True if Drive rejected the saved change-feed position.
fn token_expired(e: &anyhow::Error) -> bool {
    crate::drive::api_error(e).is_some_and(|a| matches!(a.status, 400 | 404 | 410))
}

// ------------------------------------------------------------------ run

pub async fn run(env: Env, mut cmd_rx: mpsc::UnboundedReceiver<Command>) {
    let env = Arc::new(env);
    let name = env.cfg.name.clone();
    env.status.update(&name, |s| {
        s.account = env.cfg.account.clone();
        s.email = env.email.clone();
        s.local = env.cfg.local.display().to_string();
        s.state = State::Starting;
        s.sync_interval = "on demand".into();
    });
    let mut attempt = 0u32;
    let (shared, session, drive_id, mut token) = loop {
        match start(&env).await {
            Ok(x) => break x,
            Err(e) => {
                let (state, wait) = crate::engine::classify(&e, attempt);
                env.status.update(&name, |s| {
                    s.state = state;
                    s.message = format!("{e:#}");
                });
                env.status.error(&name, format!("start-up failed: {e:#}"));
                attempt += 1;
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    c = cmd_rx.recv() => if matches!(c, None | Some(Command::Shutdown)) { return },
                }
            }
        }
    };
    let mut paused = env.cfg.paused;
    let report = |paused: bool| {
        let (remote_files, remote_bytes) = shared.tree.read().unwrap().totals();
        // Downloaded content: the cache's data files (not .fp/.part).
        let (local_files, local_bytes) = std::fs::read_dir(&shared.cache)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_none())
                    .filter_map(|e| e.metadata().ok())
                    .fold((0u64, 0u64), |(n, b), m| (n + 1, b + m.len()))
            })
            .unwrap_or((0, 0));
        env.status.update(&name, |s| {
            s.state = if paused { State::Paused } else { State::Idle };
            s.message = "Files on demand: files are downloaded when you open them".into();
            s.remote_files = remote_files;
            s.remote_bytes = remote_bytes;
            s.local_files = local_files;
            s.local_bytes = local_bytes;
            s.last_sync = Some(chrono::Local::now().format("%H:%M:%S").to_string());
            s.cycles += 1;
        });
    };
    report(paused);
    let poll = env.cfg.poll_interval();
    let mut first = true; // catch up with the cloud straight after mounting
    loop {
        let wait = if std::mem::take(&mut first) { Duration::ZERO } else { poll };
        tokio::select! {
            _ = tokio::time::sleep(wait), if !paused => {}
            c = cmd_rx.recv() => match c {
                None | Some(Command::Shutdown) => break,
                Some(Command::Pause(p)) => { paused = p; report(paused); continue; }
                Some(_) => {}
            }
        }
        if paused {
            continue;
        }
        match apply_changes(&shared, &env, drive_id.as_deref(), &token).await {
            Ok((t, changed)) => {
                if t != token {
                    let _ = env.db.set_kv(&name, "page_token", &t);
                    token = t;
                }
                if changed {
                    debug!(pair = %name, "cloud changes applied");
                }
                report(paused);
            }
            Err(e) if token_expired(&e) => {
                // The saved position is too old: list everything again.
                warn!(pair = %name, "the saved change position has expired; listing the cloud folder again");
                let root = shared.tree.read().unwrap().root.clone();
                match full_listing(&env, &root, drive_id.as_deref()).await {
                    Ok((tree, t)) => {
                        *shared.tree.write().unwrap() = tree;
                        token = t;
                        report(paused);
                    }
                    Err(e) => env.status.update(&name, |s| s.message = format!("{e:#}")),
                }
            }
            Err(e) => {
                let (state, _) = crate::engine::classify(&e, 0);
                env.status.update(&name, |s| {
                    s.state = state;
                    s.message = format!("{e:#}");
                });
            }
        }
    }
    info!(pair = %name, "unmounting {}", env.cfg.local.display());
    unregister(&shared);
    drop(session);
}

type Started = (Arc<Shared>, fuser::BackgroundSession, Option<String>, String);

async fn start(env: &Arc<Env>) -> Result<Started> {
    let cfg = &env.cfg;
    let name = cfg.name.clone();
    let drive_id = if cfg.shared_drive.is_empty() { None } else { Some(env.drive.find_shared_drive(&cfg.shared_drive).await?) };
    let top = match &drive_id {
        Some(d) => d.clone(),
        None => env.drive.get("root").await?.id,
    };
    let root = root_id(env, &top).await?;
    let local = cfg.local.clone();
    tokio::task::spawn_blocking(move || prepare_mountpoint(&local)).await??;

    // Start from the saved listing if there is one (it is brought up to
    // date from the change feed right after mounting); list in full only
    // the first time.
    let saved = match (env.db.get_kv(&name, "page_token")?, env.db.get_kv(&name, "listing_root")?) {
        (Some(t), Some(r)) if r == root => {
            let files = env.db.load_remote(&name)?;
            (!files.is_empty()).then(|| {
                let mut tree = RemoteTree::new(root.clone(), mapping(cfg));
                tree.load(files);
                tree.reindex(&HashMap::new());
                (tree, t)
            })
        }
        _ => None,
    };
    let (tree, token) = match saved {
        Some(x) => {
            info!(pair = %name, "using the saved cloud listing; catching up with changes");
            x
        }
        None => full_listing(env, &root, drive_id.as_deref()).await?,
    };

    let shared = Arc::new(Shared {
        name: name.clone(),
        local: cfg.local.clone(),
        tree: RwLock::new(tree),
        inodes: Mutex::new(Inodes::new(&root)),
        cache: cache_dir(&name),
        drive: env.drive.clone(),
        rt: Handle::current(),
        email: env.email.clone(),
        acknowledge_abuse: cfg.acknowledge_abuse,
        downloads: Mutex::new(HashMap::new()),
        heads: Mutex::new(HashMap::new()),
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
    });
    let mut fcfg = fuser::Config::default();
    fcfg.mount_options = vec![
        MountOption::FSName("driftfoldersync".into()),
        MountOption::Subtype("driftfoldersync".into()),
        MountOption::RO,
        MountOption::NoAtime,
        MountOption::DefaultPermissions,
    ];
    fcfg.acl = SessionACL::Owner;
    fcfg.n_threads = Some(4);
    let fs = OnDemandFs(shared.clone());
    let mountpoint = cfg.local.clone();
    let session = tokio::task::spawn_blocking(move || -> Result<fuser::BackgroundSession> {
        let s = fuser::Session::new(fs, &mountpoint, &fcfg)
            .map_err(|e| anyhow!("mounting {}: {e}", mountpoint.display()))?;
        Ok(s.spawn()?)
    })
    .await??;
    register(cfg.local.clone(), shared.clone());
    info!(pair = %name, "files on demand mounted at {}", cfg.local.display());
    Ok((shared, session, drive_id, token))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(mime: &str, size: u64) -> DriveFile {
        DriveFile { mime_type: mime.into(), size: Some(size.to_string()), ..Default::default() }
    }

    #[test]
    fn download_policy() {
        assert!(may_download(Caller::Normal, &file("video/mp4", 5 << 30)));
        assert!(!may_download(Caller::Indexer, &file("text/plain", 10)));
        assert!(may_download(Caller::Thumbnailer, &file("image/jpeg", 2 << 20)));
        assert!(!may_download(Caller::Thumbnailer, &file("image/jpeg", 20 << 20)));
        assert!(!may_download(Caller::Thumbnailer, &file("video/mp4", 1 << 20)));
        assert_eq!(classify_caller(0), Caller::Normal);
        assert_eq!(classify_caller(std::process::id()), Caller::Normal);
    }

    #[test]
    fn cache_dir_names_are_safe() {
        assert!(cache_dir("../x y").ends_with("driftfoldersync/ondemand/___x_y"));
    }
}
