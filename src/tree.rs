//! In-memory model of the remote folder tree for one sync pair, with a
//! mapping from local relative paths to Drive file IDs.
//!
//! A Drive can hold hundreds of thousands of items, all of them kept in
//! memory, so they are stored compactly: every item has a number, by which
//! others refer to it; repeated values (types, link patterns) are stored
//! once; checksums, sizes and dates are kept as numbers; and local paths
//! aren't stored but put together from the names when asked for. Lookups
//! return an ordinary [`DriveFile`].

use std::collections::HashMap;
use std::hash::BuildHasher;

use hashbrown::HashTable;
use tracing::warn;

use crate::config::{GoogleDocsMode, SymlinkMode};
use crate::db::{Kind, Op};
use crate::drive::{is_native_doc, native_type, DriveFile, Person, FOLDER_MIME, SHORTCUT_MIME};
use crate::util::{ns_to_rfc3339, remote_to_local_name, rfc3339_to_ns};

pub const RCLONELINK: &str = ".rclonelink";

#[derive(Debug, Clone, Copy)]
pub struct Mapping {
    pub docs: GoogleDocsMode,
    pub symlinks: SymlinkMode,
}

/// Local name and kind for a remote item; `None` if it is not represented.
fn local_name(name: &str, mime: &str, m: Mapping) -> Option<(String, Kind)> {
    let name = remote_to_local_name(name);
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if mime == FOLDER_MIME {
        return Some((name, Kind::Dir));
    }
    if mime == SHORTCUT_MIME {
        return None;
    }
    if is_native_doc(mime) {
        let t = native_type(mime);
        return match m.docs {
            GoogleDocsMode::Ignore => None,
            GoogleDocsMode::Export => match t {
                Some(t) if t.export_mime.is_some() => Some((add_ext(&name, t.export_ext), Kind::Export)),
                Some(t) => Some((add_ext(&name, t.link_ext), Kind::Link)),
                None => None,
            },
            GoogleDocsMode::Link => t.map(|t| (add_ext(&name, t.link_ext), Kind::Link)),
        };
    }
    if let Some(stem) = name.strip_suffix(RCLONELINK) {
        // A `.rclonelink` file is a symlink stored by rclone (or by us). With
        // symlinks skipped it is ignored, never downloaded as a plain file.
        return match m.symlinks {
            SymlinkMode::Rclonelink if !stem.is_empty() => Some((stem.to_string(), Kind::Symlink)),
            _ => None,
        };
    }
    Some((name, Kind::File))
}

fn add_ext(name: &str, ext: &str) -> String {
    if name.to_ascii_lowercase().ends_with(ext) {
        name.to_string()
    } else {
        format!("{name}{ext}")
    }
}

/// Fingerprint used to detect remote changes for a given local kind.
pub fn remote_fp(f: &DriveFile, kind: Kind) -> String {
    match kind {
        Kind::Dir | Kind::Link => String::new(),
        Kind::Export => f.modified_time.clone().unwrap_or_default(),
        Kind::File | Kind::Symlink => match &f.md5_checksum {
            Some(m) => m.clone(),
            None => format!("sz:{}:mt:{}", f.size_u64(), f.mtime_ns()),
        },
    }
}

/// "No value" for a number that refers to a slot or a shared string.
const NONE: u32 = u32::MAX;
/// The value is stored as a number and turns back into the same text.
const PLAIN: u32 = u32::MAX - 1;
const ROOT: u32 = 0;

/// Strings that many items share, each stored once.
#[derive(Default)]
struct Shared {
    list: Vec<Box<str>>,
    ids: HashMap<Box<str>, u32>,
}

impl Shared {
    fn put(&mut self, s: &str) -> u32 {
        if let Some(i) = self.ids.get(s) {
            return *i;
        }
        let i = self.list.len() as u32;
        self.list.push(s.into());
        self.ids.insert(s.into(), i);
        i
    }
    fn put_opt(&mut self, s: Option<&str>) -> u32 {
        s.map_or(NONE, |s| self.put(s))
    }
    fn get(&self, i: u32) -> Option<&str> {
        self.list.get(i as usize).map(|s| &**s)
    }
    fn owned(&self, i: u32) -> Option<String> {
        self.get(i).map(str::to_string)
    }
}

#[derive(Default, Clone, PartialEq)]
enum Parents {
    #[default]
    None,
    One(u32),
    Many(Box<[u32]>),
}

impl Parents {
    fn as_slice(&self) -> &[u32] {
        match self {
            Parents::None => &[],
            Parents::One(p) => std::slice::from_ref(p),
            Parents::Many(v) => v,
        }
    }
}

/// An item's details, apart from its ID and name.
#[derive(Clone, PartialEq)]
struct Details {
    parents: Parents,
    size: u64,
    mtime_ns: i64,
    md5: [u8; 16],
    /// NONE, PLAIN, or the original text (a shared string) if the number
    /// doesn't turn back into exactly that.
    size_text: u32,
    mtime_text: u32,
    md5_text: u32,
    /// Shared strings.
    mime: u32,
    link: u32,
    drive: u32,
    owners: u32,
    trashed: bool,
}

impl Default for Details {
    fn default() -> Self {
        Details {
            parents: Parents::None,
            size: 0,
            mtime_ns: 0,
            md5: [0; 16],
            size_text: NONE,
            mtime_text: NONE,
            md5_text: NONE,
            mime: NONE,
            link: NONE,
            drive: NONE,
            owners: NONE,
            trashed: false,
        }
    }
}

#[derive(Default)]
struct Folder {
    /// Everything whose parent this is.
    kids: Vec<u32>,
    /// The items shown here as of the last reindex, sorted by local name.
    shown: Vec<u32>,
}

/// An item, or just an ID that an item gives as its parent.
struct Slot {
    /// The ID followed by the name.
    text: Box<str>,
    id_len: u32,
    /// False for an ID we have no item for (yet, or any more).
    present: bool,
    /// Kind as of the last reindex.
    kind: Kind,
    /// Folder it is shown in as of the last reindex, or NONE.
    place: u32,
    /// Name it is shown under, if that isn't simply its name.
    local: Option<Box<str>>,
    folder: Option<Box<Folder>>,
    d: Details,
}

impl Slot {
    fn id(&self) -> &str {
        &self.text[..self.id_len as usize]
    }
    fn name(&self) -> &str {
        &self.text[self.id_len as usize..]
    }
    fn local_name(&self) -> &str {
        self.local.as_deref().unwrap_or_else(|| self.name())
    }
    /// Change the name; what the item is shown as stays until the next reindex.
    fn rename(&mut self, name: &str) {
        if self.name() == name {
            return;
        }
        if self.place != NONE && self.local.is_none() {
            self.local = Some(self.name().into());
        }
        self.text = format!("{}{name}", self.id()).into();
    }
    fn kids(&self) -> &[u32] {
        self.folder.as_ref().map_or(&[], |f| &f.kids)
    }
    fn shown(&self) -> &[u32] {
        self.folder.as_ref().map_or(&[], |f| &f.shown)
    }
}

/// Web links contain the item's ID: store the pattern around it.
const ID_MARK: char = '\u{1}';
const NO_PATTERN: char = '\u{2}';

fn link_pattern(link: &str, id: &str) -> String {
    if id.is_empty() || link.contains(ID_MARK) || link.starts_with(NO_PATTERN) {
        return format!("{NO_PATTERN}{link}");
    }
    link.replace(id, "\u{1}")
}

fn link_from(pattern: &str, id: &str) -> String {
    match pattern.strip_prefix(NO_PATTERN) {
        Some(l) => l.to_string(),
        None => pattern.replace(ID_MARK, id),
    }
}

fn md5_bytes(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn md5_hex(b: &[u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(*b))
}

pub struct RemoteTree {
    pub root: String,
    mapping: Mapping,
    slots: Vec<Slot>,
    /// Slot numbers by ID.
    by_id: HashTable<u32>,
    hasher: std::hash::RandomState,
    strings: Shared,
    pub ops: Vec<Op>,
    stale: bool,
}

impl RemoteTree {
    pub fn new(root: String, mapping: Mapping) -> Self {
        let mut t = Self {
            root: root.clone(),
            mapping,
            slots: Vec::new(),
            by_id: HashTable::new(),
            hasher: Default::default(),
            strings: Shared::default(),
            ops: Vec::new(),
            stale: true,
        };
        t.slot_for(&root);
        t
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.present).count()
    }

    // ---- storage

    fn slot(&self, i: u32) -> &Slot {
        &self.slots[i as usize]
    }

    fn slot_mut(&mut self, i: u32) -> &mut Slot {
        &mut self.slots[i as usize]
    }

    fn find(&self, id: &str) -> Option<u32> {
        self.by_id.find(self.hasher.hash_one(id), |i| self.slot(*i).id() == id).copied()
    }

    /// The item with this ID, if there is one.
    fn item(&self, id: &str) -> Option<u32> {
        self.find(id).filter(|i| self.slot(*i).present)
    }

    fn slot_for(&mut self, id: &str) -> u32 {
        if let Some(i) = self.find(id) {
            return i;
        }
        let i = self.slots.len() as u32;
        self.slots.push(Slot {
            text: id.into(),
            id_len: id.len() as u32,
            present: false,
            kind: Kind::File,
            place: NONE,
            local: None,
            folder: None,
            d: Details::default(),
        });
        let (slots, hasher) = (&self.slots, &self.hasher);
        self.by_id.insert_unique(hasher.hash_one(id), i, |j| hasher.hash_one(slots[*j as usize].id()));
        i
    }

    fn details(&mut self, f: &DriveFile) -> Details {
        let mut parents: Vec<u32> = f.parents.iter().map(|p| self.slot_for(p)).collect();
        let parents = match parents.len() {
            0 => Parents::None,
            1 => Parents::One(parents.remove(0)),
            _ => Parents::Many(parents.into()),
        };
        let s = &mut self.strings;
        let size = f.size_u64();
        let mtime_ns = f.mtime_ns();
        let md5 = f.md5_checksum.as_deref().and_then(md5_bytes);
        Details {
            parents,
            size,
            size_text: f.size.as_deref().map_or(NONE, |t| if size.to_string() == t { PLAIN } else { s.put(t) }),
            mtime_ns,
            mtime_text: f.modified_time.as_deref().map_or(NONE, |t| {
                if rfc3339_to_ns(t).is_some() && ns_to_rfc3339(mtime_ns) == t { PLAIN } else { s.put(t) }
            }),
            md5: md5.unwrap_or_default(),
            md5_text: f.md5_checksum.as_deref().map_or(NONE, |t| if md5.is_some() { PLAIN } else { s.put(t) }),
            mime: s.put(&f.mime_type),
            link: f.web_view_link.as_deref().map_or(NONE, |l| s.put(&link_pattern(l, &f.id))),
            drive: s.put_opt(f.drive_id.as_deref()),
            owners: if f.owners.is_empty() { NONE } else { s.put(&serde_json::to_string(&f.owners).unwrap_or_default()) },
            trashed: f.trashed,
        }
    }

    fn file(&self, i: u32) -> DriveFile {
        let (slot, s) = (self.slot(i), &self.strings);
        let d = &slot.d;
        let text = |t: u32, plain: &dyn Fn() -> String| match t {
            NONE => None,
            PLAIN => Some(plain()),
            t => s.owned(t),
        };
        DriveFile {
            id: slot.id().to_string(),
            name: slot.name().to_string(),
            mime_type: s.owned(d.mime).unwrap_or_default(),
            parents: d.parents.as_slice().iter().map(|p| self.slot(*p).id().to_string()).collect(),
            md5_checksum: text(d.md5_text, &|| md5_hex(&d.md5)),
            size: text(d.size_text, &|| d.size.to_string()),
            modified_time: text(d.mtime_text, &|| ns_to_rfc3339(d.mtime_ns)),
            trashed: d.trashed,
            drive_id: s.owned(d.drive),
            web_view_link: s.get(d.link).map(|p| link_from(p, slot.id())),
            owners: s.get(d.owners).and_then(|o| serde_json::from_str::<Vec<Person>>(o).ok()).unwrap_or_default(),
        }
    }

    /// Store `f`; false if it was there already, exactly the same.
    fn insert(&mut self, f: &DriveFile) -> bool {
        let i = self.slot_for(&f.id);
        let new = self.details(f);
        let slot = self.slot(i);
        if slot.present && slot.d == new && slot.name() == f.name {
            return false;
        }
        if !slot.present || slot.d.parents != new.parents {
            self.unlink(i);
            for (n, p) in new.parents.as_slice().iter().enumerate() {
                if !new.parents.as_slice()[..n].contains(p) {
                    self.slot_mut(*p).folder.get_or_insert_default().kids.push(i);
                }
            }
        }
        let slot = self.slot_mut(i);
        slot.rename(&f.name);
        slot.d = new;
        slot.present = true;
        true
    }

    /// Take item `i` out of its parents' lists.
    fn unlink(&mut self, i: u32) {
        for p in std::mem::take(&mut self.slot_mut(i).d.parents).as_slice() {
            if let Some(f) = &mut self.slot_mut(*p).folder {
                if let Some(n) = f.kids.iter().position(|k| *k == i) {
                    f.kids.swap_remove(n);
                }
            }
        }
    }

    /// Give back memory reserved while loading.
    fn shrink(&mut self) {
        self.slots.shrink_to_fit();
        for f in self.slots.iter_mut().filter_map(|s| s.folder.as_mut()) {
            f.kids.shrink_to_fit();
        }
    }

    // ---- items by ID

    pub fn contains(&self, id: &str) -> bool {
        id == self.root || self.item(id).is_some()
    }

    pub fn get(&self, id: &str) -> Option<DriveFile> {
        self.item(id).map(|i| self.file(i))
    }

    /// True if folder `id` is one of the item's parents.
    pub fn has_parent(&self, id: &str, parent: &str) -> bool {
        self.item(id).is_some_and(|i| self.slot(i).d.parents.as_slice().iter().any(|p| self.slot(*p).id() == parent))
    }

    /// Load without generating persistence ops.
    pub fn load(&mut self, files: impl IntoIterator<Item = DriveFile>) {
        for f in files {
            if f.id != self.root {
                self.insert(&f);
            }
        }
        self.stale = true;
    }

    pub fn upsert(&mut self, f: DriveFile) {
        if f.id == self.root || !self.insert(&f) {
            return;
        }
        self.ops.push(Op::PutRemote(f));
        self.stale = true;
    }

    /// Insert/update an item whose local path is already known, keeping the
    /// index current without a full rebuild (used after our own uploads and
    /// folder creations, which can number in the thousands per cycle).
    pub fn upsert_at(&mut self, rel: &str, f: DriveFile, kind: Kind) {
        let was_stale = self.stale;
        let id = f.id.clone();
        let moved = self.path_of(&id).is_some_and(|p| p != rel);
        self.upsert(f);
        if was_stale || moved {
            return; // a full reindex is pending anyway / needed
        }
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let (Some(i), Some(parent)) = (self.item(&id), self.resolve(dir)) else {
            self.stale = true;
            return;
        };
        let at = self.search(parent, name);
        let slot = self.slot_mut(i);
        slot.kind = kind;
        slot.place = parent;
        slot.local = (slot.name() != name).then(|| name.into());
        let shown = &mut self.slot_mut(parent).folder.get_or_insert_default().shown;
        match at {
            Ok(n) => {
                let old = std::mem::replace(&mut shown[n], i);
                if old != i {
                    self.slot_mut(old).place = NONE;
                }
            }
            Err(n) => shown.insert(n, i),
        }
        self.stale = false;
    }

    /// Every item below folder `id` (not just the ones mapped to local
    /// paths: also ignored native docs, shortcuts, duplicate-name losers…).
    pub fn descendants(&self, id: &str) -> Vec<DriveFile> {
        let mut out = vec![];
        let mut stack: Vec<u32> = self.find(id).into_iter().collect();
        while let Some(i) = stack.pop() {
            for k in self.slot(i).kids() {
                out.push(self.file(*k));
                stack.push(*k);
            }
        }
        out
    }

    /// True if there is nothing at all in folder `id`.
    pub fn is_empty_folder(&self, id: &str) -> bool {
        self.find(id).is_none_or(|i| self.slot(i).kids().is_empty())
    }

    /// Remove an item and all its descendants.
    pub fn remove(&mut self, id: &str) {
        let mut stack: Vec<u32> = self.find(id).into_iter().collect();
        while let Some(i) = stack.pop() {
            if let Some(f) = &mut self.slot_mut(i).folder {
                stack.extend(std::mem::take(&mut f.kids));
            }
            if self.slot(i).present {
                self.unlink(i);
                let slot = self.slot_mut(i);
                slot.present = false;
                slot.rename("");
                slot.d = Details::default();
                let id = slot.id().to_string();
                self.ops.push(Op::DelRemote(id));
            }
        }
        self.stale = true;
    }

    // ---- items by local path

    /// Recompute which item is shown at which path, if anything changed.
    pub fn reindex(&mut self) {
        self.reindex_preferring(|_, _| false);
    }

    /// The same; of several items with one name, the one for which
    /// `synced(path, id)` is true wins.
    pub fn reindex_preferring(&mut self, synced: impl Fn(&str, &str) -> bool) {
        if !self.stale {
            return;
        }
        for s in &mut self.slots {
            s.place = NONE;
            s.local = None;
            if let Some(f) = &mut s.folder {
                f.shown = Vec::new();
            }
        }
        let mut stack = vec![ROOT];
        while let Some(dir) = stack.pop() {
            let mut kids: Vec<u32> = self.slot(dir).kids().iter().copied().filter(|k| !self.slot(*k).d.trashed).collect();
            // Deterministic winner for duplicate names: the one already
            // synced at that path, else the most recently modified (then
            // the lowest ID), so a stale duplicate never hides a newer copy.
            kids.sort_unstable_by(|a, b| {
                let (a, b) = (self.slot(*a), self.slot(*b));
                b.d.mtime_ns.cmp(&a.d.mtime_ns).then_with(|| a.id().cmp(b.id()))
            });
            // Pick one winner per local name first; only winners are
            // indexed and descended into, so two same-named cloud folders
            // are never merged into one local folder.
            let mut taken: HashMap<String, (u32, Kind)> = HashMap::with_capacity(kids.len());
            for k in kids {
                let slot = self.slot(k);
                let mime = self.strings.get(slot.d.mime).unwrap_or_default();
                let Some((name, kind)) = local_name(slot.name(), mime, self.mapping) else { continue };
                if kind == Kind::Dir && self.is_within(dir, k) {
                    continue; // a folder can't be shown inside itself
                }
                match taken.get(&name) {
                    None => {
                        taken.insert(name, (k, kind));
                    }
                    Some((prev, _)) => {
                        let rel = match self.path(dir) {
                            Some(d) if !d.is_empty() => format!("{d}/{name}"),
                            _ => name.clone(),
                        };
                        warn!(
                            "duplicate name in cloud folder: '{}' (ids {} and {}); only one is synced",
                            rel,
                            self.slot(*prev).id(),
                            slot.id()
                        );
                        // Kids are sorted newest first, so the earlier one wins
                        // unless the later one is the one we already sync.
                        if synced(&rel, slot.id()) {
                            taken.insert(name, (k, kind));
                        }
                    }
                }
            }
            let mut shown = Vec::with_capacity(taken.len());
            for (name, (k, kind)) in taken {
                let slot = self.slot_mut(k);
                slot.local = (slot.name() != name).then(|| name.into());
                slot.kind = kind;
                slot.place = dir;
                shown.push(k);
                if kind == Kind::Dir {
                    stack.push(k);
                }
            }
            shown.sort_unstable_by(|a, b| self.slot(*a).local_name().cmp(self.slot(*b).local_name()));
            if let Some(f) = &mut self.slot_mut(dir).folder {
                f.shown = shown;
            }
        }
        if self.slots.capacity() > self.slots.len() + self.slots.len() / 8 {
            self.shrink();
        }
        self.stale = false;
    }

    /// Is `i` the folder `dir` itself, or one that `dir` is shown in?
    fn is_within(&self, mut dir: u32, i: u32) -> bool {
        // Not placed yet: it can't be above `dir`.
        if i != ROOT && self.slot(i).place == NONE {
            return false;
        }
        loop {
            if dir == i {
                return true;
            }
            if dir == ROOT || dir == NONE {
                return false;
            }
            dir = self.slot(dir).place;
        }
    }

    /// Position of `name` among the items shown in folder `dir`.
    fn search(&self, dir: u32, name: &str) -> Result<usize, usize> {
        self.slot(dir).shown().binary_search_by(|k| self.slot(*k).local_name().cmp(name))
    }

    /// The slot shown at a local path ("" = root).
    fn resolve(&self, rel: &str) -> Option<u32> {
        if rel.is_empty() {
            return Some(ROOT);
        }
        let mut at = ROOT;
        for name in rel.split('/') {
            at = self.slot(at).shown()[self.search(at, name).ok()?];
        }
        Some(at)
    }

    /// Local path of a slot ("" for the root), if it is shown.
    fn path(&self, i: u32) -> Option<String> {
        let mut names = vec![];
        let mut at = i;
        while at != ROOT {
            let s = self.slot(at);
            if s.place == NONE {
                return None;
            }
            names.push(s.local_name());
            at = s.place;
        }
        names.reverse();
        Some(names.join("/"))
    }

    pub fn by_path(&self, rel: &str) -> Option<(DriveFile, Kind)> {
        let i = self.resolve(rel).filter(|i| self.slot(*i).present)?;
        Some((self.file(i), self.slot(i).kind))
    }

    /// ID and kind of the item at a path, without its other details.
    pub fn id_at(&self, rel: &str) -> Option<(&str, Kind)> {
        let s = self.slot(self.resolve(rel).filter(|i| self.slot(*i).present)?);
        Some((s.id(), s.kind))
    }

    pub fn kind_at(&self, rel: &str) -> Option<Kind> {
        self.id_at(rel).map(|(_, k)| k)
    }

    pub fn path_of(&self, id: &str) -> Option<String> {
        self.find(id).filter(|i| *i != ROOT).and_then(|i| self.path(i))
    }

    /// Kind of the item with this ID, if it is shown.
    pub fn kind_of(&self, id: &str) -> Option<Kind> {
        self.item(id).map(|i| self.slot(i)).filter(|s| s.place != NONE).map(|s| s.kind)
    }

    /// True for a local path where a rclone-style Office export of a native
    /// document might be; new local files there are not uploaded.
    pub fn is_shadow(&self, rel: &str) -> bool {
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let Some(dir) = self.resolve(dir) else { return false };
        self.slot(dir).kids().iter().any(|k| {
            let s = self.slot(*k);
            let mime = self.strings.get(s.d.mime).unwrap_or_default();
            if s.d.trashed || !is_native_doc(mime) {
                return false;
            }
            let Some(t) = native_type(mime).filter(|t| !t.export_ext.is_empty()) else { return false };
            // Cheap test first: this runs for every new local file.
            let ext = name.len().checked_sub(t.export_ext.len()).and_then(|n| name.as_bytes().get(n..));
            if !ext.is_some_and(|e| e.eq_ignore_ascii_case(t.export_ext.as_bytes())) {
                return false;
            }
            if local_name(s.name(), mime, self.mapping).is_none() {
                return false;
            }
            let base = remote_to_local_name(s.name());
            name == add_ext(&base, t.export_ext) || name.strip_suffix(t.export_ext) == Some(base.as_str())
        })
    }

    /// The Drive folder ID for a local directory path ("" = root).
    pub fn folder_id(&self, rel: &str) -> Option<String> {
        let s = self.resolve(rel)?;
        (s == ROOT || self.slot(s).kind == Kind::Dir).then(|| self.slot(s).id().to_string())
    }

    /// The mapped children of folder `id`: (local name, Drive ID, kind),
    /// duplicate-name losers and unrepresented items excluded.
    pub fn children(&self, id: &str) -> Vec<(String, String, Kind)> {
        let Some(dir) = self.find(id) else { return vec![] };
        self.slot(dir)
            .shown()
            .iter()
            .map(|k| self.slot(*k))
            .filter(|s| s.present)
            .map(|s| (s.local_name().to_string(), s.id().to_string(), s.kind))
            .collect()
    }

    /// Number and total size of the files represented locally
    /// (regular files and symlinks; folders and document links excluded).
    pub fn totals(&self) -> (u64, u64) {
        let (mut n, mut bytes) = (0, 0);
        let mut stack = vec![ROOT];
        while let Some(dir) = stack.pop() {
            for k in self.slot(dir).shown() {
                let s = self.slot(*k);
                match s.kind {
                    Kind::Dir => stack.push(*k),
                    Kind::File | Kind::Symlink if s.present => {
                        n += 1;
                        bytes += s.d.size;
                    }
                    _ => {}
                }
            }
        }
        (n, bytes)
    }

    /// Every local path, folders before what is in them.
    pub fn paths(&self) -> Paths<'_> {
        Paths { tree: self, stack: vec![(ROOT, 0, String::new())] }
    }

    /// Every local path below a folder.
    pub fn paths_under(&self, prefix: &str) -> Paths<'_> {
        let start = if prefix.is_empty() { None } else { self.resolve(prefix) };
        Paths { tree: self, stack: start.map(|i| (i, 0, format!("{prefix}/"))).into_iter().collect() }
    }
}

/// Iterator over local paths; they are put together as it goes.
pub struct Paths<'a> {
    tree: &'a RemoteTree,
    /// Folder, position in it, and its path (with a final '/').
    stack: Vec<(u32, usize, String)>,
}

impl Iterator for Paths<'_> {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        loop {
            let (dir, n, prefix) = self.stack.last_mut()?;
            let Some(k) = self.tree.slot(*dir).shown().get(*n).copied() else {
                self.stack.pop();
                continue;
            };
            *n += 1;
            let s = self.tree.slot(k);
            let path = format!("{prefix}{}", s.local_name());
            if s.kind == Kind::Dir {
                self.stack.push((k, 0, format!("{path}/")));
            }
            return Some(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, name: &str, parent: &str, mime: &str) -> DriveFile {
        DriveFile {
            id: id.into(),
            name: name.into(),
            mime_type: mime.into(),
            parents: vec![parent.into()],
            md5_checksum: Some("m".into()),
            size: Some("1".into()),
            modified_time: Some("2024-01-01T00:00:00.000Z".into()),
            trashed: false,
            drive_id: None,
            web_view_link: None,
            owners: vec![],
        }
    }

    const M: Mapping = Mapping { docs: GoogleDocsMode::Link, symlinks: SymlinkMode::Rclonelink };

    #[test]
    fn index_and_mapping() {
        let mut t = RemoteTree::new("root".into(), M);
        t.upsert(file("d", "Docs", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("a", "a.txt", "d", "text/plain"));
        t.upsert(file("g", "Plan", "d", "application/vnd.google-apps.document"));
        t.upsert(file("l", "link.rclonelink", "d", "application/octet-stream"));
        t.upsert(file("s", "a/b", "root", "text/plain"));
        t.reindex();
        assert_eq!(t.by_path("Docs").unwrap().1, Kind::Dir);
        assert_eq!(t.by_path("Docs/a.txt").unwrap().0.id, "a");
        assert_eq!(t.by_path("Docs/Plan.gdoc").unwrap().1, Kind::Link);
        assert_eq!(t.by_path("Docs/link").unwrap().1, Kind::Symlink);
        assert_eq!(t.by_path("a／b").unwrap().0.id, "s");
        assert!(t.is_shadow("Docs/Plan.docx"));
        let under: Vec<_> = t.paths_under("Docs").collect();
        assert_eq!(under.len(), 3);
        t.remove("d");
        t.reindex();
        assert!(t.by_path("Docs/a.txt").is_none());
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn rclonelink_ignored_when_symlinks_skipped() {
        let skip = Mapping { docs: GoogleDocsMode::Link, symlinks: SymlinkMode::Skip };
        let f = file("l", "link.rclonelink", "root", "application/octet-stream");
        assert_eq!(local_name(&f.name, &f.mime_type, skip), None);
        assert_eq!(local_name(&f.name, &f.mime_type, M), Some(("link".into(), Kind::Symlink)));
    }

    #[test]
    fn duplicate_folders_are_not_merged() {
        let mut t = RemoteTree::new("root".into(), M);
        t.upsert(file("a1", "A", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("a2", "A", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("x", "x", "a1", "text/plain"));
        t.upsert(file("y", "y", "a2", "text/plain"));
        let mut prefer = HashMap::new();
        prefer.insert("A".to_string(), "a2".to_string());
        t.reindex_preferring(|p, id| prefer.get(p).is_some_and(|x| x == id));
        assert_eq!(t.by_path("A").unwrap().0.id, "a2");
        assert!(t.by_path("A/y").is_some());
        assert!(t.by_path("A/x").is_none(), "loser's children must not be merged in");
    }

    #[test]
    fn newest_duplicate_wins_unless_already_synced() {
        let mut t = RemoteTree::new("root".into(), M);
        let mut old = file("a-old", "f.sh", "root", "text/plain");
        old.modified_time = Some("2024-02-18T05:53:25.408Z".into());
        let mut new = file("b-new", "f.sh", "root", "text/plain");
        new.modified_time = Some("2025-02-07T14:14:14.873Z".into());
        t.upsert(old);
        t.upsert(new);
        t.reindex();
        assert_eq!(t.by_path("f.sh").unwrap().0.id, "b-new", "the lower ID must not win over a newer copy");
        let mut prefer = HashMap::new();
        prefer.insert("f.sh".to_string(), "a-old".to_string());
        t.stale = true;
        t.reindex_preferring(|p, id| prefer.get(p).is_some_and(|x| x == id));
        assert_eq!(t.by_path("f.sh").unwrap().0.id, "a-old", "the copy already synced keeps its place");
    }

    #[test]
    fn items_come_back_exactly_as_stored() {
        let s = |v: &str| Some(v.to_string());
        let mut plain = file("abc", "a.txt", "root", "text/plain");
        plain.md5_checksum = s("0123456789abcdef0123456789abcdef");
        plain.web_view_link = s("https://drive.google.com/file/d/abc/view?usp=drivesdk");
        plain.drive_id = s("drive");
        plain.owners = vec![Person { display_name: "Ann".into(), email_address: "ann@example.com".into() }];
        // Values that aren't in the usual form are kept as they are.
        let mut odd = plain.clone();
        odd.id = "odd".into();
        odd.parents = vec!["root".into(), "elsewhere".into()];
        odd.md5_checksum = s("0123456789ABCDEF0123456789abcdef");
        odd.size = s("007");
        odd.modified_time = s("2024-01-01T01:00:00+01:00");
        let bare = DriveFile { id: "bare".into(), ..Default::default() };
        let mut t = RemoteTree::new("root".into(), M);
        for f in [&plain, &odd, &bare] {
            t.upsert(f.clone());
            assert_eq!(t.get(&f.id).as_ref(), Some(f));
        }
        assert_eq!(t.ops.len(), 3);
        t.upsert(odd);
        assert_eq!(t.ops.len(), 3, "nothing to save when nothing changed");
    }

    #[test]
    fn paths_stay_until_the_next_reindex() {
        let mut t = RemoteTree::new("root".into(), M);
        t.upsert(file("d", "Docs", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("a", "a.txt", "d", "text/plain"));
        t.upsert(file("b", "b.txt", "d", "text/plain"));
        t.reindex();
        t.upsert(file("d", "Zed", "root", crate::drive::FOLDER_MIME));
        t.remove("a");
        assert_eq!(t.path_of("b").as_deref(), Some("Docs/b.txt"));
        assert_eq!(t.path_of("a").as_deref(), Some("Docs/a.txt"));
        assert!(t.by_path("Docs/a.txt").is_none(), "removed");
        assert_eq!(t.by_path("Docs/b.txt").unwrap().0.id, "b");
        t.upsert_at("Docs/c.txt", file("c", "c.txt", "d", "text/plain"), Kind::File);
        t.reindex();
        assert_eq!(t.paths().collect::<Vec<_>>(), ["Zed", "Zed/b.txt", "Zed/c.txt"]);
        t.upsert_at("Zed/aa.txt", file("e", "aa.txt", "d", "text/plain"), Kind::File);
        assert_eq!(t.paths().collect::<Vec<_>>(), ["Zed", "Zed/aa.txt", "Zed/b.txt", "Zed/c.txt"], "kept in order");
        assert_eq!(t.totals(), (3, 3));
    }

    #[test]
    fn folder_inside_itself_ends() {
        let mut t = RemoteTree::new("root".into(), M);
        let mut a = file("a", "A", "root", crate::drive::FOLDER_MIME);
        a.parents.push("b".into());
        t.upsert(a);
        t.upsert(file("b", "B", "a", crate::drive::FOLDER_MIME));
        t.reindex();
        assert_eq!(t.paths().collect::<Vec<_>>(), ["A", "A/B"]);
    }

    #[test]
    fn move_updates_path() {
        let mut t = RemoteTree::new("root".into(), M);
        t.upsert(file("d1", "A", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("d2", "B", "root", crate::drive::FOLDER_MIME));
        t.upsert(file("f", "x", "d1", "text/plain"));
        t.reindex();
        assert_eq!(t.path_of("f").unwrap(), "A/x");
        t.upsert(file("f", "y", "d2", "text/plain"));
        t.reindex();
        assert_eq!(t.path_of("f").unwrap(), "B/y");
        assert!(t.by_path("A/x").is_none());
    }
}
