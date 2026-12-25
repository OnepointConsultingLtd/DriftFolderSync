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
    OpenAccMode, OpenFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatx, ReplyWrite, ReplyXattr, Request, SessionACL, StatxMask, IoctlFlags, ReplyIoctl, RenameFlags,
    TimeOrNow, BsdFileFlags, Owner, WriteFlags,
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

#[path = "ondemand_edit.rs"]
mod edit;

const TTL: Duration = Duration::from_secs(1);
/// The virtual top folder of "Shared with me": its items' real parents
/// belong to other people and aren't visible.
pub const SHARED_WITH_ME_ROOT: &str = "shared-with-me";
/// Extended attribute through which file managers read a file's state:
/// "cloud" (not downloaded), "local" (available on this computer) or
/// "syncing" (changed here, not uploaded yet).
pub const STATE_XATTR: &str = "user.driftfoldersync.state";
/// The Drive ID of a file or folder (for "Sharing and ownership").
pub const ID_XATTR: &str = "user.driftfoldersync.id";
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
/// Most memory a folder uses for these first bytes.
const HEADS_LIMIT: usize = 8 * 1024 * 1024;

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

#[derive(Default)]
struct Inodes {
    by_id: HashMap<Arc<str>, u64>,
    by_ino: HashMap<u64, Arc<str>>,
    next: u64,
}

impl Inodes {
    fn new(root: &str) -> Self {
        let mut s = Self { next: ROOT_INO, ..Default::default() };
        s.ino(root);
        s
    }
    fn ino(&mut self, id: &str) -> u64 {
        if let Some(i) = self.by_id.get(id) {
            return *i;
        }
        let i = self.next;
        self.next += 1;
        let id: Arc<str> = id.into();
        self.by_id.insert(id.clone(), i);
        self.by_ino.insert(i, id);
        i
    }
    /// `old` now has Drive ID `new` (uploaded, or saved over another file):
    /// the kernel keeps using `old`'s inode for it.
    fn rekey(&mut self, old: &str, new: &str) {
        if let Some(i) = self.by_id.remove(old) {
            let new: Arc<str> = new.into();
            if let Some(j) = self.by_id.insert(new.clone(), i) {
                self.by_ino.remove(&j);
            }
            self.by_ino.insert(i, new);
        }
    }
}

/// What an inode refers to.
enum Node {
    Root,
    Remote(DriveFile, Kind),
    /// Created here, not uploaded yet.
    New(edit::NewFile),
}

const WRITER: FileHandle = FileHandle(1);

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
    /// Local changes not uploaded yet.
    edits: Mutex<edit::Edits>,
    /// The folder's exclude rules: matching new files are never uploaded.
    filter: localfs::Filter,
    host: String,
    settle: Duration,
    uploads: mpsc::UnboundedSender<String>,
    paused: std::sync::atomic::AtomicBool,
    db: Arc<crate::db::Db>,
    notifier: crate::notify::Notifier,
    /// `delete = "never"`: deleting is refused rather than done in the cloud.
    no_delete: bool,
    /// This folder is "Shared with me".
    swm: bool,
}

impl Shared {
    fn cache_file(&self, id: &str) -> PathBuf {
        self.cache.join(id)
    }

    fn fp_file(&self, id: &str) -> PathBuf {
        self.cache.join(format!("{id}.fp"))
    }

    /// True if the cache holds the content to show: the cloud's current
    /// version, or local changes not uploaded yet.
    fn cached(&self, f: &DriveFile) -> bool {
        if self.edits.lock().unwrap().has_local(&f.id) {
            return true;
        }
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
        if heads.values().map(|(_, b)| b.len()).sum::<usize>() + bytes.len() > HEADS_LIMIT {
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
        if self.edits.lock().unwrap().has_local(&f.id) {
            return None; // changes not uploaded yet stay
        }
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
        let Some(rel) = self.tree.read().unwrap().path_of(&f.id) else { return };
        let Ok(url) = url::Url::from_file_path(self.local.join(rel)) else { return };
        self.rt.spawn(files_changed(vec![url.to_string()]));
    }

    fn link_contents(&self, f: &DriveFile) -> String {
        let url = f.web_view_link.clone().unwrap_or_else(|| format!("https://drive.google.com/open?id={}", f.id));
        localfs::link_file_contents(&url, &f.id, &self.email)
    }

    fn id_of(&self, ino: INodeNo) -> Option<String> {
        self.inodes.lock().unwrap().by_ino.get(&ino.0).map(|id| id.to_string())
    }

    fn time(ns: i64) -> SystemTime {
        if ns <= 0 {
            SystemTime::UNIX_EPOCH
        } else {
            SystemTime::UNIX_EPOCH + Duration::from_nanos(ns as u64)
        }
    }

    fn node(&self, key: &str) -> Option<Node> {
        if let Some(n) = self.edits.lock().unwrap().new.get(key) {
            return Some(Node::New(n.clone()));
        }
        let tree = self.tree.read().unwrap();
        if key == tree.root {
            return Some(Node::Root);
        }
        let kind = tree.kind_of(key)?;
        Some(Node::Remote(tree.get(key)?, kind))
    }

    fn node_of(&self, ino: INodeNo) -> Result<(String, Node), Errno> {
        let key = self.id_of(ino).ok_or(Errno::ENOENT)?;
        let n = self.node(&key).ok_or(Errno::ENOENT)?;
        Ok((key, n))
    }

    /// Local path of a folder ("" for the top), if `id` is one.
    fn folder_rel(tree: &RemoteTree, id: &str) -> Option<String> {
        if id == tree.root {
            return Some(String::new());
        }
        if tree.kind_of(id)? != Kind::Dir {
            return None;
        }
        tree.path_of(id)
    }

    fn join(base: &str, name: &str) -> String {
        if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        }
    }

    /// The item called `name` in folder `parent`.
    fn child(&self, parent: &str, name: &str) -> Option<String> {
        if let Some((k, _)) = self.edits.lock().unwrap().new.iter().find(|(_, n)| n.parent == parent && n.name == name) {
            return Some(k.clone());
        }
        let tree = self.tree.read().unwrap();
        let rel = Self::join(&Self::folder_rel(&tree, parent)?, name);
        tree.id_at(&rel).map(|(id, _)| id.to_string())
    }

    fn is_folder(&self, key: &str) -> bool {
        let tree = self.tree.read().unwrap();
        key == tree.root || tree.kind_of(key) == Some(Kind::Dir)
    }

    /// True if folder `id` has nothing in it at all (including items not
    /// shown here, such as unsupported documents).
    fn folder_empty(&self, id: &str) -> bool {
        self.tree.read().unwrap().is_empty_folder(id) && !self.edits.lock().unwrap().new.values().any(|n| n.parent == id)
    }

    /// Would a new file called `name` in `parent` be excluded from syncing?
    fn excluded(&self, parent: &str, name: &str) -> bool {
        if name.ends_with(tree::RCLONELINK) {
            return true;
        }
        let rel = Self::folder_rel(&self.tree.read().unwrap(), parent).map(|b| Self::join(&b, name)).unwrap_or_default();
        self.filter.excluded(&rel, false)
    }

    fn local_len(&self, key: &str) -> u64 {
        std::fs::metadata(self.cache_file(key)).map(|m| m.len()).unwrap_or(0)
    }

    fn attr_of(&self, ino: u64, key: &str) -> Option<FileAttr> {
        let (kind, size, mtime, local) = match self.node(key)? {
            Node::Root => (Kind::Dir, 0, 0, false),
            Node::New(n) => (Kind::File, self.local_len(key), n.mtime_ns, true),
            Node::Remote(f, kind) => match kind {
                Kind::Dir => (kind, 0, f.mtime_ns(), false),
                Kind::Link | Kind::Export => (kind, self.link_contents(&f).len() as u64, f.mtime_ns(), true),
                Kind::File | Kind::Symlink => {
                    let dirty = self.edits.lock().unwrap().dirty.get(key).map(|d| d.mtime_ns);
                    match dirty {
                        Some(m) => (kind, self.local_len(key), m, true),
                        None => (kind, f.size_u64(), f.mtime_ns(), self.cached(&f)),
                    }
                }
            },
        };
        let t = Self::time(mtime);
        Some(FileAttr {
            ino: INodeNo(ino),
            size,
            // Only what is really stored locally, as for sparse files.
            blocks: if local { size.div_ceil(512) } else { 0 },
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

    /// The item and its kind for an inode (None for the root and for
    /// files created here that aren't uploaded yet).
    fn item(&self, ino: INodeNo) -> Result<Option<(DriveFile, Kind)>, Errno> {
        match self.node_of(ino)?.1 {
            Node::Remote(f, k) => Ok(Some((f, k))),
            _ => Ok(None),
        }
    }

    /// Make sure the cache holds `f`'s content before changing it.
    fn ensure_local(&self, f: &DriveFile, who: &str) -> Result<(), Errno> {
        if self.cached(f) {
            return Ok(());
        }
        self.fetch(f, who).map_err(|e| {
            warn!(pair = %self.name, "could not download '{}' to edit it: {e:#}", f.name);
            Errno::EIO
        })
    }

    fn entry(&self, key: &str, reply: ReplyEntry) {
        let ino = self.inodes.lock().unwrap().ino(key);
        match self.attr_of(ino, key) {
            Some(a) => reply.entry(&TTL, &a, Generation(0)),
            None => reply.error(Errno::EIO),
        }
    }

    fn queue_upload(&self, key: &str) {
        let _ = self.uploads.send(key.to_string());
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
                    v.push(f);
                }
            };
            if rel.is_empty() || tree.kind_at(&rel) == Some(Kind::Dir) {
                for r in tree.paths_under(&rel) {
                    add(&r);
                }
                if rel.is_empty() {
                    for r in tree.paths() {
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
        match s.child(&pid, name) {
            Some(key) => s.entry(&key, reply),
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
        if !s.is_folder(&id) {
            return reply.error(Errno::ENOTDIR);
        }
        let mut kids: Vec<(String, String, Kind)> = s.tree.read().unwrap().children(&id);
        kids.extend(
            s.edits.lock().unwrap().new.iter().filter(|(_, n)| n.parent == id).map(|(k, n)| (n.name.clone(), k.clone(), Kind::File)),
        );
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
        let (key, node) = match s.node_of(ino) {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        let trunc = flags.0 & libc::O_TRUNC != 0;
        match node {
            Node::Root => return reply.error(Errno::EISDIR),
            Node::New(_) => {
                if write {
                    if trunc {
                        let _ = std::fs::File::create(s.cache_file(&key));
                        s.mark_dirty(&key);
                    }
                    *s.edits.lock().unwrap().writers.entry(key).or_default() += 1;
                    return reply.opened(WRITER, FopenFlags::empty());
                }
                return reply.opened(FileHandle(0), FopenFlags::empty());
            }
            Node::Remote(f, kind) => match kind {
                Kind::Dir => return reply.error(Errno::EISDIR),
                Kind::Link | Kind::Export | Kind::Symlink if write => return reply.error(Errno::EACCES),
                Kind::Link | Kind::Export => return reply.opened(FileHandle(0), FopenFlags::empty()),
                _ if write => {
                    if trunc && !s.cached(&f) {
                        // Replaced entirely: no need to download it first.
                        let _ = std::fs::create_dir_all(&s.cache);
                        let _ = std::fs::write(s.fp_file(&key), tree::remote_fp(&f, Kind::File));
                        let _ = std::fs::File::create(s.cache_file(&key));
                    } else if let Err(e) = s.ensure_local(&f, &process_name(req.pid())) {
                        return reply.error(e);
                    }
                    if trunc {
                        let _ = std::fs::OpenOptions::new().write(true).open(s.cache_file(&key)).and_then(|f| f.set_len(0));
                        s.mark_dirty(&key);
                    }
                    *s.edits.lock().unwrap().writers.entry(key).or_default() += 1;
                    return reply.opened(WRITER, FopenFlags::empty());
                }
                _ => {
                    // Nothing is downloaded on open: what is needed depends on
                    // what the caller reads (a file manager peeking reads a little).
                    if !s.cached(&f) {
                        let caller = classify_caller(req.pid());
                        if !may_download(caller, &f) {
                            debug!(pair = %s.name, "not downloading '{}' for {caller:?} (pid {})", f.name, req.pid());
                            return reply.error(Errno::EACCES);
                        }
                    }
                }
            },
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
        let (key, node) = match s.node_of(ino) {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        match node {
            Node::Root => return reply.error(Errno::EISDIR),
            Node::New(_) => {}
            Node::Remote(f, kind) => {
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
            }
        }
        let file = match std::fs::File::open(s.cache_file(&key)) {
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

    // ---- writing

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        use std::os::unix::fs::FileExt as _;
        let s = &self.0;
        let Some(key) = s.id_of(ino) else { return reply.error(Errno::ENOENT) };
        let r = std::fs::OpenOptions::new().write(true).open(s.cache_file(&key)).and_then(|f| f.write_all_at(data, offset));
        match r {
            Ok(()) => {
                s.mark_dirty(&key);
                reply.written(data.len() as u32)
            }
            Err(e) => {
                warn!(pair = %s.name, "writing to the local copy failed: {e}");
                reply.error(Errno::EIO)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill: bool,
        reply: ReplyAttr,
    ) {
        let s = &self.0;
        let (key, node) = match s.node_of(ino) {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        if let Some(sz) = size {
            match &node {
                Node::Remote(f, Kind::File) => {
                    if sz == 0 && !s.cached(f) {
                        let _ = std::fs::create_dir_all(&s.cache);
                        let _ = std::fs::write(s.fp_file(&key), tree::remote_fp(f, Kind::File));
                        let _ = std::fs::File::create(s.cache_file(&key));
                    } else if let Err(e) = s.ensure_local(f, &process_name(req.pid())) {
                        return reply.error(e);
                    }
                }
                Node::New(_) => {}
                Node::Root | Node::Remote(_, Kind::Dir) => return reply.error(Errno::EISDIR),
                Node::Remote(..) => return reply.error(Errno::EACCES),
            }
            if std::fs::OpenOptions::new().write(true).open(s.cache_file(&key)).and_then(|f| f.set_len(sz)).is_err() {
                return reply.error(Errno::EIO);
            }
            s.mark_dirty(&key);
            if s.edits.lock().unwrap().writers.get(&key).copied().unwrap_or(0) == 0 {
                s.queue_upload(&key);
            }
        }
        if let Some(t) = mtime {
            let ns = match t {
                TimeOrNow::Now => edit::now_ns(),
                TimeOrNow::SpecificTime(t) => t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0),
            };
            let mut e = s.edits.lock().unwrap();
            if let Some(n) = e.new.get_mut(&key) {
                n.mtime_ns = ns;
            } else if let Some(d) = e.dirty.get_mut(&key) {
                d.mtime_ns = ns;
            }
        }
        match s.attr_of(ino.0, &key) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let s = &self.0;
        let Some(pid) = s.id_of(parent) else { return reply.error(Errno::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        if !s.is_folder(&pid) {
            return reply.error(Errno::ENOTDIR);
        }
        if s.swm && pid == SHARED_WITH_ME_ROOT {
            return reply.error(Errno::EACCES); // only other people can share things here
        }
        if s.child(&pid, name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        let local_only = s.excluded(&pid, name);
        let n = edit::NewFile { parent: pid, name: name.to_string(), mtime_ns: edit::now_ns(), local_only };
        let key = {
            let mut e = s.edits.lock().unwrap();
            let key = e.new_key();
            e.new.insert(key.clone(), n.clone());
            e.writers.insert(key.clone(), 1);
            e.bump(&key);
            key
        };
        let _ = std::fs::create_dir_all(&s.cache);
        if std::fs::File::create(s.cache_file(&key)).is_err() {
            s.forget_local(&key);
            return reply.error(Errno::EIO);
        }
        s.save_new(&key, &n);
        let ino = s.inodes.lock().unwrap().ino(&key);
        match s.attr_of(ino, &key) {
            Some(a) => reply.created(&TTL, &a, Generation(0), WRITER, FopenFlags::empty()),
            None => reply.error(Errno::EIO),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let s = &self.0;
        if fh == WRITER {
            if let Some(key) = s.id_of(ino) {
                let (closed, pending, new, dirty) = {
                    let mut e = s.edits.lock().unwrap();
                    let w = e.writers.entry(key.clone()).or_default();
                    *w = w.saturating_sub(1);
                    let closed = *w == 0;
                    if closed {
                        e.writers.remove(&key);
                    }
                    (closed, e.is_pending(&key), e.new.get(&key).cloned(), e.dirty.get(&key).cloned())
                };
                if closed && pending {
                    // Save the bookkeeping (writes only update it in memory).
                    if let Some(n) = new {
                        s.save_new(&key, &n);
                    }
                    if let Some(d) = dirty {
                        s.save_dirty(&key, &d);
                    }
                    s.queue_upload(&key);
                    if let Some(Node::Remote(f, _)) = s.node(&key) {
                        s.announce(&f);
                    }
                }
            }
        }
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, _owner: Owner, reply: ReplyEntry) {
        let s = &self.0;
        let Some(pid) = s.id_of(parent) else { return reply.error(Errno::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(Errno::EINVAL) };
        if !s.is_folder(&pid) {
            return reply.error(Errno::ENOTDIR);
        }
        if s.swm && pid == SHARED_WITH_ME_ROOT {
            return reply.error(Errno::EACCES);
        }
        if s.child(&pid, name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        match s.rt.block_on(s.drive.create_folder(&crate::util::local_to_remote_name(name), &pid)) {
            Ok(f) => {
                info!(pair = %s.name, "Created folder in cloud: {name}");
                let id = f.id.clone();
                s.remember(f);
                s.entry(&id, reply);
            }
            Err(e) => {
                warn!(pair = %s.name, "could not create folder '{name}': {e:#}");
                reply.error(Errno::EIO)
            }
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let s = &self.0;
        let Some(pid) = s.id_of(parent) else { return reply.error(Errno::ENOENT) };
        let Some(key) = name.to_str().and_then(|n| s.child(&pid, n)) else { return reply.error(Errno::ENOENT) };
        match s.node(&key) {
            Some(Node::New(_)) => {
                s.forget_local(&key);
                let _ = std::fs::remove_file(s.cache_file(&key));
                reply.ok()
            }
            Some(Node::Remote(_, Kind::Dir)) | Some(Node::Root) => reply.error(Errno::EISDIR),
            Some(Node::Remote(f, _)) => {
                if s.no_delete {
                    return reply.error(Errno::EPERM);
                }
                match s.rt.block_on(edit::delete_remote(s, &f)) {
                    Ok(()) => {
                        s.forget_local(&key);
                        s.forget_remote(&key);
                        reply.ok()
                    }
                    Err(e) => {
                        warn!(pair = %s.name, "{e:#}");
                        reply.error(Errno::EIO)
                    }
                }
            }
            None => reply.error(Errno::ENOENT),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let s = &self.0;
        let Some(pid) = s.id_of(parent) else { return reply.error(Errno::ENOENT) };
        let Some(key) = name.to_str().and_then(|n| s.child(&pid, n)) else { return reply.error(Errno::ENOENT) };
        let Some(Node::Remote(f, Kind::Dir)) = s.node(&key) else { return reply.error(Errno::ENOTDIR) };
        if !s.folder_empty(&key) {
            return reply.error(Errno::ENOTEMPTY);
        }
        if s.no_delete {
            return reply.error(Errno::EPERM);
        }
        match s.rt.block_on(edit::delete_remote(s, &f)) {
            Ok(()) => {
                s.forget_remote(&key);
                reply.ok()
            }
            Err(e) => {
                warn!(pair = %s.name, "{e:#}");
                reply.error(Errno::EIO)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let s = &self.0;
        if flags.contains(RenameFlags::RENAME_EXCHANGE) || flags.contains(RenameFlags::RENAME_WHITEOUT) {
            return reply.error(Errno::EINVAL);
        }
        let (Some(from_dir), Some(to_dir)) = (s.id_of(parent), s.id_of(newparent)) else { return reply.error(Errno::ENOENT) };
        let (Some(name), Some(newname)) = (name.to_str(), newname.to_str()) else { return reply.error(Errno::EINVAL) };
        if !s.is_folder(&to_dir) {
            return reply.error(Errno::ENOTDIR);
        }
        if s.swm && from_dir != to_dir && (from_dir == SHARED_WITH_ME_ROOT || to_dir == SHARED_WITH_ME_ROOT) {
            return reply.error(Errno::EACCES); // shared items have no folder of yours to move to or from
        }
        let Some(src) = s.child(&from_dir, name) else { return reply.error(Errno::ENOENT) };
        let dst = s.child(&to_dir, newname);
        if dst.as_deref() == Some(src.as_str()) {
            return reply.ok();
        }
        if dst.is_some() && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            return reply.error(Errno::EEXIST);
        }
        let Some(src_node) = s.node(&src) else { return reply.error(Errno::ENOENT) };
        match s.do_rename(&src, src_node, dst, &from_dir, &to_dir, name, newname) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn symlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, _target: &Path, _owner: Owner, reply: ReplyEntry) {
        reply.error(Errno::EPERM);
    }

    fn link(&self, _req: &Request, _ino: INodeNo, _newparent: INodeNo, _newname: &OsStr, reply: ReplyEntry) {
        reply.error(Errno::EPERM);
    }

    #[allow(clippy::too_many_arguments)]
    fn mknod(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, _mode: u32, _umask: u32, _rdev: u32, _owner: Owner, reply: ReplyEntry) {
        reply.error(Errno::EPERM);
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

    /// Uploads happen when the file is closed (release), not on flush.
    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let s = &self.0;
        let (key, node) = match s.node_of(ino) {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        if name == ID_XATTR {
            let id = match &node {
                Node::Remote(f, _) => f.id.clone(),
                Node::Root if key != SHARED_WITH_ME_ROOT => key.clone(),
                _ => return reply.error(Errno::NO_XATTR), // not in Drive (yet)
            };
            let v = id.as_bytes();
            return if size == 0 {
                reply.size(v.len() as u32)
            } else if (size as usize) < v.len() {
                reply.error(Errno::ERANGE)
            } else {
                reply.data(v)
            };
        }
        if name != STATE_XATTR {
            return reply.error(Errno::NO_XATTR);
        }
        let pending = s.edits.lock().unwrap().is_pending(&key);
        let value: &[u8] = match node {
            _ if pending => b"syncing",
            Node::New(_) => b"local",
            Node::Remote(f, Kind::File | Kind::Symlink) => {
                if s.cached(&f) {
                    b"local"
                } else {
                    b"cloud"
                }
            }
            Node::Remote(_, Kind::Link | Kind::Export) => b"local",
            _ => return reply.error(Errno::NO_XATTR), // folders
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
        let list: &[u8] = match self.0.node_of(ino) {
            Ok((_, Node::Root | Node::Remote(_, Kind::Dir))) => b"",
            Ok(_) => b"user.driftfoldersync.state\0",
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
    if env.cfg.scope == crate::config::Scope::SharedWithMe {
        env.db.set_kv(name, "root_id", SHARED_WITH_ME_ROOT)?;
        return Ok(SHARED_WITH_ME_ROOT.into());
    }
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
                Some(mut f) if !ch.removed && !f.trashed => {
                    if shared.swm && tree.has_parent(&id, SHARED_WITH_ME_ROOT) {
                        f.parents = vec![SHARED_WITH_ME_ROOT.into()];
                    }
                    if f.parents.iter().any(|p| tree.contains(p)) {
                        if f.is_folder() && !tree.contains(&id) {
                            new_folders.push(id.clone());
                        }
                        tree.upsert(f);
                    } else if tree.contains(&id) {
                        tree.remove(&id);
                    } else {
                        pending.push(f);
                    }
                }
                _ => {
                    if tree.contains(&id) {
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
        let files = env.drive.list_tree(&folder, drive_id).await?;
        let mut tree = shared.tree.write().unwrap();
        for f in files {
            tree.upsert(f);
        }
    }
    if shared.swm {
        refresh_shared_with_me(shared, env).await?;
    }
    let mut tree = shared.tree.write().unwrap();
    // Keep the saved listing current, so the next start is instant.
    let ops = std::mem::take(&mut tree.ops);
    env.db.apply(&env.cfg.name, &ops)?;
    tree.reindex();
    drop(tree);
    crate::util::release_memory();
    Ok((new_token, true))
}

/// The people who shared these items, for suggestions in the sharing window.
fn remember_owners(env: &Env, files: &[DriveFile]) {
    crate::people::remember(
        &env.cfg.account,
        files.iter().flat_map(|f| f.owners.iter().map(|o| (o.email_address.clone(), o.display_name.clone()))),
    );
}

/// Everything in "Shared with me": the shared items (at the virtual top
/// folder) and the contents of shared folders, a page at a time.
async fn shared_with_me(env: &Env, mut on_page: impl FnMut(Vec<DriveFile>) -> Result<()>) -> Result<()> {
    let tops = env.drive.list_shared_with_me().await?;
    remember_owners(env, &tops);
    for mut top in tops {
        if top.is_folder() {
            env.drive.list_tree_pages(&top.id, None, &mut on_page).await?;
        }
        top.parents = vec![SHARED_WITH_ME_ROOT.into()];
        on_page(vec![top])?;
    }
    Ok(())
}

/// Notice items newly shared with you, and ones no longer shared. (The
/// change feed covers changes inside them.)
async fn refresh_shared_with_me(shared: &Shared, env: &Env) -> Result<()> {
    let tops = env.drive.list_shared_with_me().await?;
    remember_owners(env, &tops);
    let now: std::collections::HashSet<String> = tops.iter().map(|f| f.id.clone()).collect();
    let (gone, new): (Vec<String>, Vec<DriveFile>) = {
        let tree = shared.tree.read().unwrap();
        let gone = tree.children(SHARED_WITH_ME_ROOT).into_iter().map(|(_, id, _)| id).filter(|id| !now.contains(id)).collect();
        let new = tops.into_iter().filter(|f| !tree.contains(&f.id)).collect();
        (gone, new)
    };
    let mut add = vec![];
    for mut f in new {
        if f.is_folder() {
            add.extend(env.drive.list_tree(&f.id, None).await?);
        }
        f.parents = vec![SHARED_WITH_ME_ROOT.into()];
        add.push(f);
    }
    let mut tree = shared.tree.write().unwrap();
    for id in gone {
        tree.remove(&id);
    }
    for f in add {
        tree.upsert(f);
    }
    Ok(())
}

/// List the whole cloud folder and save it, with the change-feed position
/// to continue from. Used the first time, or if that position has expired.
async fn full_listing(env: &Env, root: &str, drive_id: Option<&str>) -> Result<(RemoteTree, String)> {
    let name = &env.cfg.name;
    // Take the change token before listing so nothing is missed.
    let token = env.drive.start_page_token(drive_id).await?;
    env.status.update(name, |s| s.message = "Listing cloud files…".into());
    env.db.clear_remote(name)?;
    let mut tree = RemoteTree::new(root.to_string(), mapping(&env.cfg));
    let mut n = 0;
    let on_page = |files: Vec<DriveFile>| {
        env.db.put_remote(name, &files)?;
        n += files.len();
        tree.load(files);
        env.status.update(name, |s| s.message = format!("Listing cloud files… {n}"));
        Ok(())
    };
    if root == SHARED_WITH_ME_ROOT {
        shared_with_me(env, on_page).await?;
    } else {
        env.drive.list_tree_pages(root, drive_id, on_page).await?;
    }
    env.db.set_kv(name, "page_token", &token)?;
    env.db.set_kv(name, "listing_root", root)?;
    tree.reindex();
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
        s.kind = crate::scopes::part_kind(&env.cfg).into();
        s.group = crate::scopes::group_of(&env.cfg).unwrap_or_default();
        s.email = env.email.clone();
        s.local = env.cfg.local.display().to_string();
        s.state = State::Starting;
        s.sync_interval = "on demand".into();
    });
    let mut attempt = 0u32;
    let (shared, session, drive_id, mut token, upload_rx) = loop {
        let interrupt = env.interrupt.clone();
        let started = tokio::select! {
            r = start(&env) => Some(r),
            _ = interrupt.notified() => None,
        };
        let Some(started) = started else {
            // Paused or stopped during the first listing.
            if crate::engine::wait_until_resumed(&env, &mut cmd_rx).await {
                continue;
            }
            return;
        };
        match started {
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
    tokio::spawn(edit::uploader(shared.clone(), upload_rx));
    let mut paused = env.cfg.paused;
    let report = |paused: bool| {
        let pending = shared.edits.lock().unwrap().pending_count();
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
            s.message = if pending > 0 {
                format!("Files on demand: {pending} change(s) waiting to upload")
            } else {
                "Files on demand: files are downloaded when you open them".into()
            };
            s.pending = pending;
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
                Some(Command::Pause(p)) => {
                    paused = p;
                    shared.paused.store(p, std::sync::atomic::Ordering::Relaxed);
                    report(paused);
                    continue;
                }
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

type Started = (Arc<Shared>, fuser::BackgroundSession, Option<String>, String, mpsc::UnboundedReceiver<String>);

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
            let mut tree = RemoteTree::new(root.clone(), mapping(cfg));
            let mut any = false;
            env.db.each_remote(&name, |f| {
                any = true;
                tree.load([f]);
            })?;
            any.then(|| {
                tree.reindex();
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
    crate::util::release_memory();

    let (upload_tx, upload_rx) = mpsc::unbounded_channel();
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
        edits: Mutex::new(edit::Edits::default()),
        filter: localfs::Filter::new(cfg)?,
        host: hostname::get().map(|h| h.to_string_lossy().into_owned()).unwrap_or_else(|_| "this computer".into()),
        settle: cfg.settle().max(Duration::from_secs(2)),
        uploads: upload_tx,
        paused: std::sync::atomic::AtomicBool::new(cfg.paused),
        db: env.db.clone(),
        notifier: env.notifier.clone(),
        no_delete: cfg.delete == crate::config::DeleteMode::Never,
        swm: cfg.scope == crate::config::Scope::SharedWithMe,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
    });
    // Changes not uploaded before the last stop (or a crash).
    let recovered = shared.recover_edits();
    let mut fcfg = fuser::Config::default();
    fcfg.mount_options = vec![
        MountOption::FSName("driftfoldersync".into()),
        MountOption::Subtype("driftfoldersync".into()),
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
    if !recovered.is_empty() {
        info!(pair = %name, "{} change(s) from before still to upload", recovered.len());
    }
    for k in recovered {
        shared.queue_upload(&k);
    }
    Ok((shared, session, drive_id, token, upload_rx))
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
