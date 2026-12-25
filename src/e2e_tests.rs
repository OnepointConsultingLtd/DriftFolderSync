//! End-to-end tests of the sync engine against the fake Drive server.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::auth::TokenProvider;
use crate::config::{Account, SyncPair};
use crate::db::Db;
use crate::drive::{DriveClient, FOLDER_MIME};
use crate::engine::{self, Command, Env};
use crate::limiter::{Bandwidth, TokenBucket};
use crate::notify::Notifier;
use crate::status::{State, StatusHub};
use crate::testsupport::{fake, ROOT};

struct H {
    pair: SyncPair,
    interrupt: Arc<tokio::sync::Notify>,
    dir: tempfile::TempDir,
    name: String,
    folder: String,
    tx: mpsc::UnboundedSender<Command>,
    status: StatusHub,
    task: tokio::task::JoinHandle<()>,
}

static N: AtomicU32 = AtomicU32::new(0);

async fn setup(tweak: impl FnOnce(&mut SyncPair)) -> H {
    setup_with(tweak, |_, _| {}).await
}

/// `pre` may populate the local dir and remote folder before the engine starts.
async fn setup_with(tweak: impl FnOnce(&mut SyncPair), pre: impl FnOnce(&Path, &str)) -> H {
    let f = fake();
    let n = N.fetch_add(1, Ordering::SeqCst);
    let name = format!("t{n}-{}", std::process::id());
    let dir = tempfile::tempdir().unwrap();
    let folder = f.state.lock().unwrap().add(ROOT, &name, FOLDER_MIME, b"", None);
    pre(dir.path(), &folder);
    crate::secrets::store(&name, "refresh").await.unwrap();
    let mut pair = crate::accounts::new_pair(&name, &name, dir.path(), &format!("/{name}")).unwrap();
    pair.settle_time = "0s".into();
    pair.remote_poll_interval = "1h".into();
    pair.full_rescan_interval = "1h".into();
    pair.symlinks = crate::config::SymlinkMode::Rclonelink;
    tweak(&mut pair);
    start_pair(dir, name, folder, pair).await
}

/// Start (or restart) the sync engine for `pair`, using its saved state.
async fn start_pair(dir: tempfile::TempDir, name: String, folder: String, pair: SyncPair) -> H {
    let acct = Account {
        name: pair.account.clone(),
        email: String::new(),
        client_id: "x".into(),
        client_secret: String::new(),
        requests_per_second: 0.0,
        request_burst: 1,
    };
    let interrupt = Arc::new(tokio::sync::Notify::new());
    let http = reqwest::Client::new();
    let tokens = Arc::new(TokenProvider::new(acct.clone(), http.clone()));
    let drive = Arc::new(DriveClient::new(http, tokens, TokenBucket::new(0.0, 1.0), Bandwidth::new(0, 0)));
    let db_path = crate::paths::data_dir().join(format!("{name}.db"));
    let db = Arc::new(Db::open(&db_path).unwrap());
    let status = StatusHub::new();
    let env = Env {
        cfg: pair,
        email: "test@example.com".into(),
        drive,
        db,
        status: status.clone(),
        notifier: Notifier::new(false),
        max_transfers: 3,
        interrupt: interrupt.clone(),
    };
    let saved_pair = env.cfg.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = if env.cfg.files_on_demand {
        tokio::spawn(crate::ondemand::run(env, rx))
    } else {
        tokio::spawn(engine::run(env, rx))
    };
    let h = H { dir, name, folder, tx, status, task, pair: saved_pair, interrupt };
    wait_idle(&h, 0).await;
    h
}

fn cycles(h: &H) -> (u64, State) {
    h.status
        .snapshot()
        .into_iter()
        .find(|p| p.name == h.name)
        .map(|p| (p.cycles, p.state))
        .unwrap_or((0, State::Starting))
}

async fn wait_idle(h: &H, after: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (c, s) = cycles(h);
        if c > after && s == State::Idle {
            // Wait for things to quieten down (watcher echoes etc.).
            tokio::time::sleep(Duration::from_millis(400)).await;
            let (c2, s2) = cycles(h);
            if c2 == c && s2 == State::Idle {
                return;
            }
            continue;
        }
        if tokio::time::Instant::now() > deadline {
            let st = h.status.snapshot();
            panic!("timed out waiting for sync: {st:#?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn sync(h: &H) {
    // Let inotify deliver pending events first.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (c, _) = cycles(h);
    h.tx.send(Command::SyncNow).unwrap();
    wait_idle(h, c).await;
}

fn local(h: &H, rel: &str) -> PathBuf {
    h.dir.path().join(rel)
}

fn remote_child(parent: &str, name: &str) -> Option<crate::drive::DriveFile> {
    fake().state.lock().unwrap().child(parent, name).cloned()
}

fn remote_path(h: &H, rel: &str) -> Option<crate::drive::DriveFile> {
    let mut cur = h.folder.clone();
    let mut last = None;
    for c in rel.split('/') {
        let f = remote_child(&cur, c)?;
        cur = f.id.clone();
        last = Some(f);
    }
    last
}

fn uploads(id: &str) -> u32 {
    fake().state.lock().unwrap().uploads.get(id).copied().unwrap_or(0)
}

fn remote_content(id: &str) -> Vec<u8> {
    fake().state.lock().unwrap().content(id).to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_download_and_symlinks() {
    let h = setup(|_| {}).await;
    std::fs::create_dir_all(local(&h, "docs/sub")).unwrap();
    std::fs::write(local(&h, "a.txt"), "alpha").unwrap();
    std::fs::write(local(&h, "docs/sub/b.txt"), "bravo").unwrap();
    std::os::unix::fs::symlink("docs/sub/b.txt", local(&h, "link")).unwrap();
    sync(&h).await;

    let a = remote_path(&h, "a.txt").expect("a.txt uploaded");
    assert_eq!(remote_content(&a.id), b"alpha");
    let b = remote_path(&h, "docs/sub/b.txt").expect("nested upload");
    assert_eq!(remote_content(&b.id), b"bravo");
    let l = remote_path(&h, "link.rclonelink").expect("symlink stored as .rclonelink");
    assert_eq!(remote_content(&l.id), b"docs/sub/b.txt");
    // Sizes for the Overview page: a.txt (5) + b.txt (5) + link target (14).
    let st = h.status.snapshot().into_iter().find(|p| p.name == h.name).unwrap();
    assert_eq!((st.remote_files, st.remote_bytes), (3, 24));
    assert_eq!((st.local_files, st.local_bytes), (3, 24));

    // Remote additions come down, including a native Google document.
    let docs = remote_path(&h, "docs").unwrap();
    {
        let mut s = fake().state.lock().unwrap();
        s.add(&docs.id, "c.txt", "text/plain", b"charlie", None);
        s.add(&docs.id, "Plan", "application/vnd.google-apps.document", b"", None);
        s.add(&h.folder, "rl.rclonelink", "application/octet-stream", b"a.txt", None);
    }
    sync(&h).await;
    assert_eq!(std::fs::read_to_string(local(&h, "docs/c.txt")).unwrap(), "charlie");
    let gdoc = std::fs::read_to_string(local(&h, "docs/Plan.gdoc")).unwrap();
    assert!(gdoc.contains("https://docs.example/"), "{gdoc}");
    assert_eq!(std::fs::read_link(local(&h, "rl")).unwrap(), PathBuf::from("a.txt"));
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skipped_symlinks_leave_rclonelinks_alone() {
    let h = setup_with(
        |p| p.symlinks = crate::config::SymlinkMode::Skip,
        |dir, folder| {
            std::os::unix::fs::symlink("/etc/hosts", dir.join("hosts")).unwrap();
            std::fs::write(dir.join("stray.rclonelink"), "/etc/x").unwrap();
            fake().state.lock().unwrap().add(folder, "hosts.rclonelink", "application/octet-stream", b"/etc/hosts", None);
        },
    )
    .await;
    sync(&h).await;
    // The cloud link is not downloaded as a plain file …
    assert!(!local(&h, "hosts.rclonelink").exists());
    assert!(local(&h, "hosts").symlink_metadata().unwrap().file_type().is_symlink());
    // … and a local plain `.rclonelink` file is not uploaded.
    assert!(remote_path(&h, "stray.rclonelink").is_none());
    assert!(remote_path(&h, "hosts.rclonelink").is_some(), "cloud link untouched");
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_both_ways_and_no_echo() {
    let h = setup(|_| {}).await;
    std::fs::write(local(&h, "f.txt"), "v1").unwrap();
    sync(&h).await;
    let f = remote_path(&h, "f.txt").unwrap();

    std::fs::write(local(&h, "f.txt"), "v2 local").unwrap();
    sync(&h).await;
    assert_eq!(remote_content(&f.id), b"v2 local");
    assert_eq!(remote_path(&h, "f.txt").unwrap().id, f.id, "updated in place");

    fake().state.lock().unwrap().set_content(&f.id, b"v3 remote");
    sync(&h).await;
    assert_eq!(std::fs::read_to_string(local(&h, "f.txt")).unwrap(), "v3 remote");

    // The download must not bounce back as an upload.
    let uploads_before = uploads(&f.id);
    sync(&h).await;
    sync(&h).await;
    assert_eq!(uploads(&f.id), uploads_before);
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renames_and_moves_are_metadata_only() {
    let h = setup(|_| {}).await;
    std::fs::create_dir_all(local(&h, "dir1")).unwrap();
    std::fs::write(local(&h, "dir1/x.txt"), "x").unwrap();
    std::fs::write(local(&h, "y.txt"), "y").unwrap();
    sync(&h).await;
    let x = remote_path(&h, "dir1/x.txt").unwrap();
    let y = remote_path(&h, "y.txt").unwrap();
    let d = remote_path(&h, "dir1").unwrap();
    let before = (uploads(&x.id), uploads(&y.id));

    std::fs::rename(local(&h, "dir1"), local(&h, "dir2")).unwrap();
    std::fs::rename(local(&h, "y.txt"), local(&h, "dir2/y2.txt")).unwrap();
    sync(&h).await;
    assert_eq!(remote_path(&h, "dir2").unwrap().id, d.id, "folder renamed, not recreated");
    assert_eq!(remote_path(&h, "dir2/x.txt").unwrap().id, x.id);
    assert_eq!(remote_path(&h, "dir2/y2.txt").unwrap().id, y.id, "file moved, not re-uploaded");
    assert_eq!((uploads(&x.id), uploads(&y.id)), before, "no content re-uploaded");

    // Remote rename comes down as a local rename.
    fake().state.lock().unwrap().rename(&x.id, "x-renamed.txt", Some(&h.folder));
    sync(&h).await;
    assert!(local(&h, "x-renamed.txt").exists());
    assert!(!local(&h, "dir2/x.txt").exists());
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletions_go_to_the_bin() {
    let h = setup(|_| {}).await;
    std::fs::create_dir_all(local(&h, "old")).unwrap();
    std::fs::write(local(&h, "old/1.txt"), "1").unwrap();
    std::fs::write(local(&h, "2.txt"), "2").unwrap();
    std::fs::write(local(&h, "3.txt"), "3").unwrap();
    sync(&h).await;
    let old = remote_path(&h, "old").unwrap();
    let two = remote_path(&h, "2.txt").unwrap();
    let three = remote_path(&h, "3.txt").unwrap();

    std::fs::remove_dir_all(local(&h, "old")).unwrap();
    std::fs::remove_file(local(&h, "2.txt")).unwrap();
    sync(&h).await;
    {
        let s = fake().state.lock().unwrap();
        assert!(s.is_trashed(&old.id));
        assert!(s.is_trashed(&two.id));
    }
    fake().state.lock().unwrap().trash(&three.id);
    sync(&h).await;
    assert!(!local(&h, "3.txt").exists());
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_keep_both() {
    let h = setup(|_| {}).await;
    std::fs::write(local(&h, "c.txt"), "base").unwrap();
    sync(&h).await;
    let c = remote_path(&h, "c.txt").unwrap();
    // Pause so both sides can change before the next cycle.
    h.tx.send(Command::Pause(true)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(local(&h, "c.txt"), "local edit").unwrap();
    fake().state.lock().unwrap().set_content(&c.id, b"remote edit");
    h.tx.send(Command::Pause(false)).unwrap();
    sync(&h).await;
    sync(&h).await;
    assert_eq!(std::fs::read_to_string(local(&h, "c.txt")).unwrap(), "remote edit");
    let copies: Vec<String> = std::fs::read_dir(h.dir.path())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains("conflicted copy"))
        .collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(std::fs::read_to_string(local(&h, &copies[0])).unwrap(), "local edit");
    assert!(remote_path(&h, &copies[0]).is_some(), "conflicted copy uploaded");
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_from_rclone_transfers_nothing() {
    // Identical trees on both sides with matching mtimes (as rclone leaves
    // them), plus an rclone-exported .docx of a native document.
    let mtime = "2024-03-04T05:06:07.000Z";
    let mtime_ns = crate::util::rfc3339_to_ns(mtime).unwrap();
    let h = setup_with(
        |_| {},
        |dir, folder| {
            let mut s = fake().state.lock().unwrap();
            let sub = s.add(folder, "sub", FOLDER_MIME, b"", None);
            s.add(folder, "one.txt", "text/plain", b"one", Some(mtime));
            s.add(&sub, "two.txt", "text/plain", b"two", Some(mtime));
            s.add(folder, "Report", "application/vnd.google-apps.document", b"", None);
            drop(s);
            std::fs::create_dir(dir.join("sub")).unwrap();
            std::fs::write(dir.join("one.txt"), "one").unwrap();
            std::fs::write(dir.join("sub/two.txt"), "two").unwrap();
            std::fs::write(dir.join("Report.docx"), "exported by rclone").unwrap();
            for f in ["one.txt", "sub/two.txt"] {
                crate::localfs::set_mtime(&dir.join(f), mtime_ns).unwrap();
            }
        },
    )
    .await;
    sync(&h).await;
    for n in ["one.txt", "sub/two.txt"] {
        let f = remote_path(&h, n).unwrap();
        assert_eq!(uploads(&f.id), 0, "{n} should not have been uploaded");
    }
    assert_eq!(fake().state.lock().unwrap().files.values().filter(|(f, _)| f.parents.contains(&h.folder)).count(), 3);
    assert!(local(&h, "Report.gdoc").exists());
    assert!(remote_path(&h, "Report.docx").is_none());
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batching_limits_uploads_of_busy_files() {
    let h = setup(|p| p.sync_interval = "2s".into()).await;
    for i in 0..30 {
        std::fs::write(local(&h, "busy.log"), format!("line {i}\n").repeat(i + 1)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let f = remote_path(&h, "busy.log").unwrap();
    let n = uploads(&f.id);
    assert!((1..=2).contains(&n), "expected 1-2 uploads in batch mode, got {n}");
    assert_eq!(remote_content(&f.id), "line 29\n".repeat(30).as_bytes());
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mass_deletion_is_held_back_until_confirmed() {
    let h = setup(|p| p.delete_guard = 3).await;
    for i in 0..6 {
        std::fs::write(local(&h, &format!("{i}.txt")), "x").unwrap();
    }
    sync(&h).await;
    let ids: Vec<String> = (0..6).map(|i| remote_path(&h, &format!("{i}.txt")).unwrap().id).collect();
    for i in 0..6 {
        std::fs::remove_file(local(&h, &format!("{i}.txt"))).unwrap();
    }
    sync(&h).await;
    assert!(ids.iter().all(|id| !fake().state.lock().unwrap().is_trashed(id)), "deletions must be held");
    let blocked = h.status.snapshot().into_iter().find(|p| p.name == h.name).unwrap().blocked_deletes;
    assert_eq!(blocked, 6);
    h.tx.send(Command::ConfirmDeletes).unwrap();
    sync(&h).await;
    assert!(ids.iter().all(|id| fake().state.lock().unwrap().is_trashed(id)));
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_file_resumable_upload() {
    let h = setup(|_| {}).await;
    let data: Vec<u8> = (0..(9 * 1024 * 1024 + 123)).map(|i| (i % 251) as u8).collect();
    std::fs::write(local(&h, "big.bin"), &data).unwrap();
    sync(&h).await;
    let f = remote_path(&h, "big.bin").unwrap();
    assert_eq!(remote_content(&f.id), data);
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selective_sync_and_excludes() {
    let h = setup(|p| {
        p.exclude_folders = vec!["private".into()];
    })
    .await;
    std::fs::create_dir_all(local(&h, "private")).unwrap();
    std::fs::write(local(&h, "private/secret.txt"), "s").unwrap();
    std::fs::write(local(&h, "draft.tmp"), "t").unwrap();
    std::fs::write(local(&h, "ok.txt"), "o").unwrap();
    sync(&h).await;
    assert!(remote_path(&h, "ok.txt").is_some());
    assert!(remote_path(&h, "private").is_none());
    assert!(remote_path(&h, "draft.tmp").is_none());
    h.task.abort();
}

// ---- Regression tests for data-safety defects found in review ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_unreadable_dir_must_not_delete_remote() {
    use std::os::unix::fs::PermissionsExt;
    let h = setup(|_| {}).await;
    std::fs::create_dir_all(local(&h, "locked")).unwrap();
    std::fs::write(local(&h, "locked/a.txt"), "a").unwrap();
    std::fs::write(local(&h, "locked/b.txt"), "b").unwrap();
    sync(&h).await;
    let a = remote_path(&h, "locked/a.txt").unwrap();
    // Any event that marks the folder dirty (here: a touch-like rename round
    // trip) followed by a permission problem / EIO on the folder.
    h.tx.send(Command::Pause(true)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::rename(local(&h, "locked"), local(&h, "locked.x")).unwrap();
    std::fs::rename(local(&h, "locked.x"), local(&h, "locked")).unwrap();
    std::fs::set_permissions(local(&h, "locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.tx.send(Command::Pause(false)).unwrap();
    sync(&h).await;
    let trashed = fake().state.lock().unwrap().is_trashed(&a.id);
    std::fs::set_permissions(local(&h, "locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
    h.task.abort();
    assert!(!trashed, "a read_dir/stat permission error was treated as a local deletion");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_folder_delete_trashes_unsynced_remote_docs() {
    let h = setup(|p| p.google_docs = crate::config::GoogleDocsMode::Ignore).await;
    std::fs::create_dir_all(local(&h, "proj")).unwrap();
    std::fs::write(local(&h, "proj/a.txt"), "a").unwrap();
    sync(&h).await;
    let proj = remote_path(&h, "proj").unwrap();
    let sheet = fake().state.lock().unwrap().add(&proj.id, "Budget", "application/vnd.google-apps.spreadsheet", b"", None);
    h.tx.send(Command::SyncNow).unwrap();
    sync(&h).await;
    std::fs::remove_dir_all(local(&h, "proj")).unwrap();
    sync(&h).await;
    let trashed = fake().state.lock().unwrap().is_trashed(&sheet);
    h.task.abort();
    assert!(!trashed, "a never-synced Google Sheet was trashed along with its folder");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_remote_folder_delete_trashes_settling_local_file() {
    let h = setup(|p| p.settle_time = "4s".into()).await;
    std::fs::create_dir_all(local(&h, "d")).unwrap();
    std::fs::write(local(&h, "d/old.txt"), "o").unwrap();
    tokio::time::sleep(Duration::from_millis(4200)).await;
    sync(&h).await;
    let d = remote_path(&h, "d").expect("d uploaded");
    // New local work lands in d just as d is deleted in the cloud.
    std::fs::write(local(&h, "d/new-work.txt"), "important").unwrap();
    fake().state.lock().unwrap().trash(&d.id);
    sync(&h).await;
    let survived = local(&h, "d/new-work.txt").exists() || remote_path(&h, "d/new-work.txt").is_some();
    h.task.abort();
    assert!(survived, "unsynced local file was trashed with its folder");
}

fn fuse_available() -> bool {
    std::path::Path::new("/dev/fuse").exists()
        && std::process::Command::new("fusermount3").arg("--version").output().is_ok_and(|o| o.status.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_on_demand_read_only() {
    if !fuse_available() {
        eprintln!("skipping: FUSE is not available here");
        return;
    }
    let big = vec![7u8; 3 << 20];
    let h = setup_with(
        |p| p.files_on_demand = true,
        |_, folder| {
            let mut s = fake().state.lock().unwrap();
            s.add(folder, "a.txt", "text/plain", b"hello", Some("2024-05-01T10:00:00.000Z"));
            let sub = s.add(folder, "sub", FOLDER_MIME, b"", None);
            s.add(&sub, "big.bin", "application/octet-stream", &big, None);
            s.add(folder, "secret.txt", "text/plain", b"not for indexers", None);
        },
    )
    .await;
    let root = h.dir.path().to_path_buf();
    let run = |root: PathBuf, f: fn(&Path) -> Result<(), String>| async move {
        tokio::task::spawn_blocking(move || f(&root)).await.unwrap()
    };

    // The whole tree is visible with real sizes and dates, nothing downloaded.
    run(root.clone(), |r| {
        use std::os::unix::fs::MetadataExt;
        let mut names: Vec<String> =
            std::fs::read_dir(r).map_err(|e| e.to_string())?.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["a.txt", "secret.txt", "sub"]);
        let md = std::fs::metadata(r.join("sub/big.bin")).map_err(|e| e.to_string())?;
        assert_eq!(md.len(), 3 << 20);
        assert_eq!(md.blocks(), 0, "not downloaded yet");
        let a = std::fs::metadata(r.join("a.txt")).unwrap();
        assert_eq!(a.mtime(), 1714557600);
        Ok(())
    })
    .await
    .unwrap();

    // Indexers get nothing that isn't downloaded already.
    // Stand-ins named like real programs: a script's name becomes its
    // process name, and bash reads the file itself (`read -N`).
    let bin_dir = tempfile::tempdir().unwrap();
    let fake_program = |name: &str| {
        use std::os::unix::fs::PermissionsExt;
        let p = bin_dir.path().join(name);
        std::fs::write(&p, "#!/bin/bash\nIFS= LC_ALL=C read -r -d '' -N \"$1\" x < \"$2\" || exit 3\nprintf %s \"$x\"\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let indexer = fake_program("baloo_file");
    let out = std::process::Command::new(&indexer).arg("10").arg(root.join("secret.txt")).output().unwrap();
    assert!(!out.status.success(), "an indexer must not trigger a download");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Permission denied"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(crate::file_state(&root.join("secret.txt")).as_deref(), Some("cloud"));

    // A file manager peeking at a file (to tell its type) reads just the
    // start, which is fetched on its own: the file stays cloud-only.
    let fm = fake_program("dolphin");
    let out = std::process::Command::new(&fm).arg("100").arg(root.join("sub/big.bin")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, vec![7u8; 100]);
    assert_eq!(crate::file_state(&root.join("sub/big.bin")).as_deref(), Some("cloud"), "peeking must not download");

    // The listing is saved, so the next start needs no full listing.
    {
        let db = Db::open(&crate::paths::data_dir().join(format!("{}.db", h.name))).unwrap();
        assert!(db.load_remote(&h.name).unwrap().len() >= 4);
        assert!(db.get_kv(&h.name, "listing_root").unwrap().is_some());
    }

    // Opening and reading downloads; the content is then cached.
    run(root.clone(), |r| {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::read(r.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(r.join("sub/big.bin")).unwrap().len(), 3 << 20);
        std::thread::sleep(Duration::from_millis(1100)); // attributes are cached for 1 s
        assert!(std::fs::metadata(r.join("sub/big.bin")).unwrap().blocks() > 0);
        assert_eq!(std::fs::read(r.join("a.txt")).unwrap(), b"hello");
        Ok(())
    })
    .await
    .unwrap();
    let cached = std::fs::read_dir(crate::ondemand::cache_dir(&h.name))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "fp"))
        .count();
    assert_eq!(cached, 2, "each opened file is cached once; unopened ones are not downloaded");

    // Overview sizes: everything in the cloud, only what was opened locally.
    sync(&h).await;
    let st = h.status.snapshot().into_iter().find(|p| p.name == h.name).unwrap();
    assert_eq!((st.remote_files, st.remote_bytes), (3, 5 + (3 << 20) + 16));
    assert_eq!((st.local_files, st.local_bytes), (2, 5 + (3 << 20)));

    // File managers read the state from an extended attribute; freeing
    // space makes a file cloud-only again without touching the cloud.
    let state = |p: PathBuf| crate::file_state(&p).unwrap_or_default();
    assert_eq!(state(root.join("a.txt")), "local");
    assert_eq!(state(root.join("secret.txt")), "cloud");
    let (n, bytes) = crate::ondemand::free_up(&[root.join("sub")]).unwrap();
    assert_eq!((n, bytes), (1, 3 << 20));
    assert_eq!(state(root.join("sub/big.bin")), "cloud");
    assert!(crate::ondemand::free_up(&[PathBuf::from("/elsewhere")]).is_err());

    // Cloud changes appear after the next poll.
    let a = remote_path(&h, "a.txt").unwrap();
    {
        let mut st = fake().state.lock().unwrap();
        st.set_content(&a.id, b"hello again");
        st.add(&h.folder, "late.txt", "text/plain", b"late", None);
    }
    sync(&h).await;
    tokio::time::sleep(Duration::from_millis(1100)).await; // the kernel's attribute cache
    run(root.clone(), |r| {
        assert_eq!(std::fs::read(r.join("a.txt")).unwrap(), b"hello again");
        assert_eq!(std::fs::read(r.join("late.txt")).unwrap(), b"late");
        Ok(())
    })
    .await
    .unwrap();

    // Shutting down unmounts.
    h.tx.send(Command::Shutdown).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
    let _ = std::fs::remove_dir_all(crate::ondemand::cache_dir(&h.name));
    assert!(std::fs::read_dir(&root).unwrap().next().is_none(), "unmounted: the folder is empty again");
}

/// Wait until `cond` holds (uploads happen a couple of seconds after closing).
async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !cond() {
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for: {what}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_on_demand_editing() {
    if !fuse_available() {
        eprintln!("skipping: FUSE is not available here");
        return;
    }
    let h = setup_with(
        |p| p.files_on_demand = true,
        |_, folder| {
            let mut s = fake().state.lock().unwrap();
            s.add(folder, "a.txt", "text/plain", b"hello", None);
            s.add(folder, "b.txt", "text/plain", b"bee", None);
        },
    )
    .await;
    let root = h.dir.path().to_path_buf();
    let blocking = |f: Box<dyn FnOnce() + Send>| tokio::task::spawn_blocking(f);
    let a_id = remote_path(&h, "a.txt").unwrap().id;

    // A new file is uploaded once closed.
    let r = root.clone();
    blocking(Box::new(move || std::fs::write(r.join("new.txt"), "fresh").unwrap())).await.unwrap();
    assert_eq!(crate::file_state(&root.join("new.txt")).as_deref(), Some("syncing"));
    eventually("new.txt uploaded", || remote_path(&h, "new.txt").is_some()).await;
    let new_id = remote_path(&h, "new.txt").unwrap().id;
    assert_eq!(remote_content(&new_id), b"fresh");
    eventually("new.txt local", || crate::file_state(&root.join("new.txt")).as_deref() == Some("local")).await;

    // Editing an existing file updates it in place.
    let r = root.clone();
    blocking(Box::new(move || std::fs::write(r.join("b.txt"), "bee two").unwrap())).await.unwrap();
    eventually("b.txt updated", || remote_content(&remote_path(&h, "b.txt").unwrap().id) == b"bee two").await;

    // Saving like an editor: write a temporary file, rename it over the
    // original. The original Drive file is updated (same ID), and the
    // temporary file (excluded: *.tmp) is never uploaded.
    let r = root.clone();
    blocking(Box::new(move || {
        std::fs::write(r.join("a.txt.tmp"), "hello, edited").unwrap();
        std::fs::rename(r.join("a.txt.tmp"), r.join("a.txt")).unwrap();
    }))
    .await
    .unwrap();
    eventually("a.txt saved", || remote_content(&a_id) == b"hello, edited").await;
    assert_eq!(remote_path(&h, "a.txt").unwrap().id, a_id, "same Drive file");
    assert!(remote_path(&h, "a.txt.tmp").is_none());
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "hello, edited");

    // Excluded names stay on this computer.
    std::fs::write(root.join("notes.swp"), "x").unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(remote_path(&h, "notes.swp").is_none());
    assert!(root.join("notes.swp").exists());
    std::fs::remove_file(root.join("notes.swp")).unwrap();

    // Folders, moves and deletions go to Drive straight away.
    std::fs::create_dir(root.join("made")).unwrap();
    assert!(remote_path(&h, "made").is_some());
    std::fs::rename(root.join("new.txt"), root.join("made/moved.txt")).unwrap();
    assert_eq!(remote_path(&h, "made/moved.txt").map(|f| f.id), Some(new_id.clone()), "moved, not re-uploaded");
    assert!(std::fs::remove_dir(root.join("made")).is_err(), "not empty");
    std::fs::remove_file(root.join("made/moved.txt")).unwrap();
    assert!(remote_path(&h, "made/moved.txt").is_none(), "in the Drive bin");
    std::fs::remove_dir(root.join("made")).unwrap();
    assert!(remote_path(&h, "made").is_none());

    // Edited here and in the cloud at once: both versions are kept.
    let b = remote_path(&h, "b.txt").unwrap();
    fake().state.lock().unwrap().set_content(&b.id, b"cloud version");
    let r = root.clone();
    blocking(Box::new(move || std::fs::write(r.join("b.txt"), "local version").unwrap())).await.unwrap();
    eventually("conflicted copy uploaded", || {
        let st = fake().state.lock().unwrap();
        st.files.values().any(|(f, _)| !f.trashed && f.name.starts_with("b (conflicted copy") && f.parents.contains(&h.folder))
    })
    .await;
    assert_eq!(remote_content(&b.id), b"cloud version", "the cloud's version stays");
    sync(&h).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "cloud version");

    h.tx.send(Command::Shutdown).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
    let _ = std::fs::remove_dir_all(crate::ondemand::cache_dir(&h.name));
}

/// Stop the engine and start it again with the same folder and saved state.
async fn restart(h: H) -> H {
    h.tx.send(Command::Shutdown).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
    start_pair(h.dir, h.name, h.folder, h.pair).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_on_demand_changes_survive_a_restart() {
    if !fuse_available() {
        eprintln!("skipping: FUSE is not available here");
        return;
    }
    let h = setup_with(
        |p| {
            p.files_on_demand = true;
            p.settle_time = "30s".into(); // long enough to stop before it uploads
        },
        |_, folder| {
            fake().state.lock().unwrap().add(folder, "keep.txt", "text/plain", b"v1", None);
        },
    )
    .await;
    let root = h.dir.path().to_path_buf();
    let r = root.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::write(r.join("made-here.txt"), "not uploaded yet").unwrap();
        std::fs::write(r.join("keep.txt"), "v2 not uploaded yet").unwrap();
    })
    .await
    .unwrap();
    assert!(remote_path(&h, "made-here.txt").is_none());

    // Restart with a short settle time: the changes are found and uploaded.
    let mut h = h;
    h.pair.settle_time = "0s".into();
    let h = restart(h).await;
    eventually("new file uploaded after restart", || remote_path(&h, "made-here.txt").is_some()).await;
    assert_eq!(remote_content(&remote_path(&h, "made-here.txt").unwrap().id), b"not uploaded yet");
    eventually("edit uploaded after restart", || remote_content(&remote_path(&h, "keep.txt").unwrap().id) == b"v2 not uploaded yet")
        .await;
    h.tx.send(Command::Shutdown).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
    let _ = std::fs::remove_dir_all(crate::ondemand::cache_dir(&h.name));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_between_full_copy_and_on_demand() {
    if !fuse_available() {
        eprintln!("skipping: FUSE is not available here");
        return;
    }
    let h = setup_with(
        |_| {},
        |dir, folder| {
            let mut s = fake().state.lock().unwrap();
            s.add(folder, "a.txt", "text/plain", b"alpha", None);
            let sub = s.add(folder, "sub", FOLDER_MIME, b"", None);
            s.add(&sub, "b.txt", "text/plain", b"bravo", None);
            drop(s);
            std::fs::write(dir.join("scratch.tmp"), "excluded, never synced").unwrap();
        },
    )
    .await;
    sync(&h).await;
    let root = h.dir.path().to_path_buf();
    assert_eq!(std::fs::read_to_string(root.join("sub/b.txt")).unwrap(), "bravo");
    let a_id = remote_path(&h, "a.txt").unwrap().id;
    let uploads_before = uploads(&a_id);

    // The settings file needs the folder (the switch records the new mode).
    let _config = crate::testsupport::CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let acct = Account {
        name: h.name.clone(),
        email: String::new(),
        client_id: "x".into(),
        client_secret: String::new(),
        requests_per_second: 0.0,
        request_burst: 1,
    };
    crate::config::append_table("account", &acct).unwrap();
    crate::config::append_table("sync", &h.pair).unwrap();
    let db = Db::open(&crate::paths::data_dir().join(format!("{}.db", h.name))).unwrap();

    // Full copy → on demand.
    h.tx.send(Command::Shutdown).unwrap();
    let h = {
        let H { dir, name, folder, task, mut pair, .. } = h;
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        let p = crate::modeswitch::preview(&db, &pair, true).unwrap();
        assert!(p.blockers.is_empty(), "{:?}", p.blockers);
        assert!(p.text.contains("stays available offline"), "{}", p.text);
        assert!(p.text.contains("1 file(s) excluded from syncing"), "{}", p.text);
        let kept = dir.path().with_file_name(format!(
            "{} (kept on this computer)",
            dir.path().file_name().unwrap().to_string_lossy()
        ));
        // A switch that fails halfway puts everything back: here the place
        // for the unsynced file is taken by a file.
        std::fs::write(&kept, "in the way").unwrap();
        assert!(crate::modeswitch::switch(&db, &pair, true).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "alpha", "moved back");
        assert_eq!(std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(), "bravo", "moved back");
        assert!(dir.path().join("scratch.tmp").exists());
        assert!(!db.load_entries(&name).unwrap().is_empty(), "sync records kept");
        std::fs::remove_file(&kept).unwrap();
        crate::modeswitch::switch(&db, &pair, true).unwrap();
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none(), "emptied for mounting");
        assert_eq!(std::fs::read_to_string(kept.join("scratch.tmp")).unwrap(), "excluded, never synced");
        let _ = std::fs::remove_dir_all(&kept);
        pair.files_on_demand = true;
        start_pair(dir, name, folder, pair).await
    };
    let state = |p: &str| crate::file_state(&root.join(p)).unwrap_or_default();
    assert_eq!(state("a.txt"), "local", "everything stays available offline");
    assert_eq!(state("sub/b.txt"), "local");
    assert_eq!(std::fs::read_to_string(root.join("sub/b.txt")).unwrap(), "bravo");

    // On demand → full copy, after freeing one file: it is downloaded again.
    crate::ondemand::free_up(&[root.join("a.txt")]).unwrap();
    assert_eq!(state("a.txt"), "cloud");
    let p = crate::modeswitch::preview(&db, &h.pair, false).unwrap();
    assert!(p.text.contains("1 file(s) (5 B) will be downloaded"), "{}", p.text);
    h.tx.send(Command::Shutdown).unwrap();
    let h = {
        let H { dir, name, folder, task, mut pair, .. } = h;
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        crate::modeswitch::switch(&db, &pair, false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(), "bravo", "moved into place");
        pair.files_on_demand = false;
        start_pair(dir, name, folder, pair).await
    };
    assert!(!h.pair.files_on_demand);
    sync(&h).await;
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "alpha", "downloaded again");
    assert_eq!(uploads(&a_id), uploads_before, "nothing re-uploaded");
    assert_eq!(remote_content(&a_id), b"alpha");
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_stops_a_long_sync_at_once() {
    let h = setup(|_| {}).await;
    // Twenty slow downloads: the pass would take several seconds.
    {
        let mut s = fake().state.lock().unwrap();
        for i in 0..20 {
            let id = s.add(&h.folder, &format!("f{i}.bin"), "application/octet-stream", b"data", None);
            s.slow.insert(id, Duration::from_millis(700));
        }
    }
    let (c, _) = cycles(&h);
    h.tx.send(Command::SyncNow).unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;

    // Pause the way the service does: the command, plus the interrupt.
    let t = std::time::Instant::now();
    h.tx.send(Command::Pause(true)).unwrap();
    h.interrupt.notify_waiters();
    eventually("paused", || {
        h.status.snapshot().iter().any(|p| p.name == h.name && p.state == State::Paused)
    })
    .await;
    assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
    let have = |h: &H| (0..20).filter(|i| local(h, &format!("f{i}.bin")).exists()).count();
    let n = have(&h);
    assert!(n < 20, "the pass was stopped before finishing ({n} of 20)");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(have(&h), n, "nothing more downloads while paused");

    // Resuming finishes the job.
    h.tx.send(Command::Pause(false)).unwrap();
    wait_idle(&h, c).await;
    eventually("all downloaded after resuming", || have(&h) == 20).await;
    h.task.abort();
}

/// Pausing part-way through the first download keeps the record of what
/// arrived, so the folder can be switched to files on demand there and then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_download_can_switch_to_on_demand() {
    let h = setup(|_| {}).await;
    {
        let mut s = fake().state.lock().unwrap();
        for i in 0..12 {
            let id = s.add(&h.folder, &format!("f{i}.bin"), "application/octet-stream", b"data", None);
            s.slow.insert(id, Duration::from_millis(500));
        }
    }
    h.tx.send(Command::SyncNow).unwrap();
    let have = |h: &H| (0..12).filter(|i| local(h, &format!("f{i}.bin")).exists()).count();
    eventually("some downloaded", || have(&h) >= 3).await;
    h.tx.send(Command::Pause(true)).unwrap();
    h.interrupt.notify_waiters();
    eventually("paused", || h.status.snapshot().iter().any(|p| p.name == h.name && p.state == State::Paused)).await;
    let n = have(&h);
    assert!((3..12).contains(&n), "stopped part-way ({n} of 12)");
    std::fs::write(local(&h, &format!("{}cut-off", crate::localfs::TMP_PREFIX)), "da").unwrap();

    let db = Db::open(&crate::paths::data_dir().join(format!("{}.db", h.name))).unwrap();
    assert_eq!(db.load_entries(&h.name).unwrap().len(), n, "every finished download is recorded");
    h.tx.send(Command::Shutdown).unwrap();
    let H { dir, name, folder, task, mut pair, .. } = h;
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    let p = crate::modeswitch::preview(&db, &pair, true).unwrap();
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
    assert!(p.text.contains(&format!("({n} files,")), "{}", p.text);
    assert!(!p.text.contains("excluded"), "a cut-off download isn't the user's file: {}", p.text);

    {
        let _config = crate::testsupport::CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let acct = Account {
            name: name.clone(),
            email: String::new(),
            client_id: "x".into(),
            client_secret: String::new(),
            requests_per_second: 0.0,
            request_burst: 1,
        };
        crate::config::append_table("account", &acct).unwrap();
        crate::config::append_table("sync", &pair).unwrap();
        crate::modeswitch::switch(&db, &pair, true).unwrap();
    }
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none(), "emptied for mounting");
    if !fuse_available() {
        eprintln!("skipping the mount: FUSE is not available here");
        return;
    }
    pair.files_on_demand = true;
    let h = start_pair(dir, name, folder, pair).await;
    let states: Vec<String> = (0..12).map(|i| crate::file_state(&local(&h, &format!("f{i}.bin"))).unwrap_or_default()).collect();
    assert_eq!(states.iter().filter(|s| *s == "local").count(), n, "{states:?}");
    assert_eq!(states.iter().filter(|s| *s == "cloud").count(), 12 - n, "the rest stays in the cloud: {states:?}");
    h.task.abort();
}

/// A folder that was only just added (paused, never synced) can switch too.
#[test]
fn never_synced_folder_can_be_previewed() {
    let dir = tempfile::tempdir().unwrap();
    let pair = crate::accounts::new_pair("new", "new", &dir.path().join("not-there-yet"), "/").unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    let p = crate::modeswitch::preview(&db, &pair, true).unwrap();
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
}

fn test_drive_client(name: &str) -> DriveClient {
    let acct = Account {
        name: name.into(),
        email: String::new(),
        client_id: "x".into(),
        client_secret: String::new(),
        requests_per_second: 0.0,
        request_burst: 1,
    };
    let http = reqwest::Client::new();
    let tokens = Arc::new(TokenProvider::new(acct, http.clone()));
    DriveClient::new(http, tokens, TokenBucket::new(0.0, 1.0), Bandwidth::new(0, 0))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_drives_get_a_subfolder_each() {
    use crate::config::Scope;
    let _ = fake();
    let n = N.fetch_add(1, Ordering::SeqCst);
    let tag = format!("sd{n}-{}", std::process::id());
    let (finance, sales) = {
        let mut s = fake().state.lock().unwrap();
        let finance = s.add("nowhere", &format!("Finance {tag}"), FOLDER_MIME, b"", None);
        let sales = s.add("nowhere", &format!("Sales/EMEA {tag}"), FOLDER_MIME, b"", None);
        s.add(&finance, "budget.txt", "text/plain", b"numbers", None);
        s.add(&sales, "leads.txt", "text/plain", b"names", None);
        s.drives.push((finance.clone(), format!("Finance {tag}")));
        s.drives.push((sales.clone(), format!("Sales/EMEA {tag}")));
        (finance, sales)
    };
    crate::secrets::store(&tag, "refresh").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut pair = crate::accounts::new_pair(&tag, &tag, dir.path(), "/").unwrap();
    pair.scope = Scope::SharedDrives;
    pair.settle_time = "0s".into();
    pair.remote_poll_interval = "1h".into();
    let parts: Vec<SyncPair> = crate::scopes::expand(&pair, &test_drive_client(&tag))
        .await
        .unwrap()
        .into_iter()
        // Other tests add drives to the same fake Drive: keep ours only.
        .filter(|p| p.shared_drive == finance || p.shared_drive == sales)
        .collect();
    assert_eq!(parts.len(), 2, "{:?}", parts.iter().map(|p| &p.name).collect::<Vec<_>>());
    let f = parts.iter().find(|p| p.shared_drive == finance).unwrap();
    assert_eq!(f.name, format!("{tag} › Finance {tag}"));
    assert_eq!(f.local, dir.path().join(format!("Finance {tag}")));
    assert_eq!(f.scope, Scope::Folder);
    let s = parts.iter().find(|p| p.shared_drive == sales).unwrap();
    assert_eq!(s.local, dir.path().join(format!("Sales／EMEA {tag}")), "'/' can't be in a folder name");

    // A part syncs like any folder (here: a full copy).
    let h = start_pair(tempfile::tempdir().unwrap(), f.name.clone(), finance.clone(), f.clone()).await;
    sync(&h).await;
    assert_eq!(std::fs::read_to_string(f.local.join("budget.txt")).unwrap(), "numbers");
    assert!(crate::scopes::belongs_to(&h.name, &tag), "pausing the folder reaches its parts");
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_with_me_on_demand() {
    use crate::config::Scope;
    if !fuse_available() {
        eprintln!("skipping: FUSE is not available here");
        return;
    }
    let (doc, team) = {
        let mut s = fake().state.lock().unwrap();
        // Other people's folders, not visible to this account.
        let theirs = s.add("someone-else", "Their stuff", FOLDER_MIME, b"", None);
        let doc = s.add(&theirs, "shared-doc.txt", "text/plain", b"shared text", None);
        let team = s.add(&theirs, "Team folder", FOLDER_MIME, b"", None);
        s.add(&team, "inside.txt", "text/plain", b"inside", None);
        s.shared_with_me.insert(doc.clone());
        s.shared_with_me.insert(team.clone());
        (doc, team)
    };
    let h = setup_with(
        |p| {
            p.scope = Scope::SharedWithMe;
            p.files_on_demand = true;
        },
        |_, _| {},
    )
    .await;
    let root = h.dir.path().to_path_buf();
    let mut names: Vec<String> =
        std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.retain(|n| n == "shared-doc.txt" || n == "Team folder");
    names.sort();
    assert_eq!(names, ["Team folder", "shared-doc.txt"]);
    assert_eq!(std::fs::read_to_string(root.join("Team folder/inside.txt")).unwrap(), "inside");
    assert_eq!(std::fs::read_to_string(root.join("shared-doc.txt")).unwrap(), "shared text");

    // Nothing can be created at the top (only other people share things there)…
    let e = std::fs::write(root.join("mine.txt"), "x").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EACCES));
    // …but inside a shared folder it works, if you may edit it.
    std::fs::write(root.join("Team folder/reply.txt"), "my reply").unwrap();
    eventually("reply uploaded", || remote_child(&team, "reply.txt").is_some()).await;

    // Something newly shared appears at the next check.
    let later = {
        let mut s = fake().state.lock().unwrap();
        let id = s.add("someone-else-2", "later.txt", "text/plain", b"later", None);
        s.shared_with_me.insert(id.clone());
        id
    };
    sync(&h).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(root.join("later.txt").exists(), "newly shared item shown");
    let _ = (doc, later);
    h.tx.send(Command::Shutdown).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
}

#[tokio::test]
async fn everything_layout() {
    use crate::config::Scope;
    let _ = fake();
    crate::secrets::store("everything-acct", "refresh").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut pair = crate::accounts::new_pair("All", "everything-acct", dir.path(), "/").unwrap();
    pair.scope = Scope::Everything;
    let drive = test_drive_client("everything-acct");
    let full = crate::scopes::expand(&pair, &drive).await.unwrap();
    assert_eq!(full[0].name, "All › My Drive");
    assert_eq!(full[0].local, dir.path().join("My Drive"));
    assert!(full.iter().skip(1).all(|p| p.local.starts_with(dir.path().join("Shared drives"))));
    assert!(full.iter().all(|p| p.scope != Scope::SharedWithMe), "Shared with me only on demand");
    pair.files_on_demand = true;
    let od = crate::scopes::expand(&pair, &drive).await.unwrap();
    let swm = od.last().unwrap();
    assert_eq!((swm.name.as_str(), swm.scope), ("All › Shared with me", Scope::SharedWithMe));
    assert_eq!(swm.local, dir.path().join("Shared with me"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sharing_and_ownership() {
    // A full-copy folder: the Drive ID comes from the sync records.
    let h = setup(|_| {}).await;
    std::fs::create_dir_all(local(&h, "docs")).unwrap();
    std::fs::write(local(&h, "docs/plan.txt"), "plan").unwrap();
    sync(&h).await;
    let plan = remote_path(&h, "docs/plan.txt").unwrap();
    let cfg = crate::config::Config {
        accounts: vec![Account {
            name: h.pair.account.clone(),
            email: String::new(),
            client_id: "x".into(),
            client_secret: String::new(),
            requests_per_second: 0.0,
            request_burst: 1,
        }],
        pairs: vec![h.pair.clone()],
        ..Default::default()
    };
    let db = Db::open(&crate::paths::data_dir().join(format!("{}.db", h.name))).unwrap();
    let t = crate::sharing::resolve_in(&cfg, &db, &local(&h, "docs/plan.txt")).unwrap();
    assert_eq!(t.id, plan.id);
    let folder = crate::sharing::resolve_in(&cfg, &db, &local(&h, "docs")).unwrap();
    assert_eq!(folder.id, remote_path(&h, "docs").unwrap().id, "folders too");
    assert!(crate::sharing::resolve_in(&cfg, &db, std::path::Path::new("/etc/hosts")).is_err());

    // Looking and changing.
    let drive = test_drive_client(&h.pair.account);
    let v = crate::sharing::load(&drive, &plan.id).await.unwrap();
    assert_eq!(v.people.len(), 1, "just the owner");
    assert!(v.link.is_none());
    let bob = drive.add_permission(&plan.id, "user", "bob@example.com", "reader", false).await.unwrap();
    drive.set_role(&plan.id, &bob.id, "writer").await.unwrap();
    drive.add_permission(&plan.id, "anyone", "", "reader", false).await.unwrap();
    let v = crate::sharing::load(&drive, &plan.id).await.unwrap();
    let text = crate::sharing::describe(&v);
    assert!(text.contains("Owner: Test <test@example.com>"), "{text}");
    assert!(text.contains("Editor") && text.contains("bob@example.com"), "{text}");
    assert!(text.contains("General access: anyone with the link (Viewer)"), "{text}");
    assert!(drive.transfer_ownership(&plan.id, &bob.id).await.unwrap(), "same organisation: immediate");
    drive.remove_permission(&plan.id, &v.link.as_ref().unwrap().id).await.unwrap();
    assert!(crate::sharing::load(&drive, &plan.id).await.unwrap().link.is_none());
    h.task.abort();

    // An on-demand folder reports the Drive ID itself.
    if fuse_available() {
        let h = setup_with(
            |p| p.files_on_demand = true,
            |_, folder| {
                fake().state.lock().unwrap().add(folder, "od.txt", "text/plain", b"x", None);
            },
        )
        .await;
        let cfg = crate::config::Config { accounts: cfg.accounts.clone(), pairs: vec![h.pair.clone()], ..Default::default() };
        let t = crate::sharing::resolve_in(&cfg, &db, &local(&h, "od.txt")).unwrap();
        assert_eq!(t.id, remote_path(&h, "od.txt").unwrap().id);
        h.tx.send(Command::Shutdown).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), h.task).await;
    }
}

#[tokio::test]
async fn combined_folder_mixes_full_copy_and_on_demand() {
    use crate::config::Scope;
    let _ = fake();
    let n = N.fetch_add(1, Ordering::SeqCst);
    let tag = format!("mix{n}-{}", std::process::id());
    let drive_id = {
        let mut s = fake().state.lock().unwrap();
        let id = s.add("nowhere", &format!("Team {tag}"), FOLDER_MIME, b"", None);
        s.drives.push((id.clone(), format!("Team {tag}")));
        id
    };
    crate::secrets::store(&tag, "refresh").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut pair = crate::accounts::new_pair(&tag, &tag, dir.path(), "/documents").unwrap();
    pair.scope = Scope::Combined;
    pair.my_drive = true;
    pair.my_drive_name = "documents".into(); // local name, independent of the cloud path
    pair.shared_drives = true;
    pair.shared_drives_name = "Shared drives".into();
    pair.shared_with_me = true;
    pair.shared_with_me_name = "Shared with me".into();
    pair.files_on_demand = false; // My Drive is a full copy

    crate::config::validate_combined(&pair).unwrap();
    let parts = crate::scopes::expand(&pair, &test_drive_client(&tag)).await.unwrap();
    let mine = parts.iter().find(|p| p.name.ends_with("documents")).unwrap();
    assert_eq!(mine.local, dir.path().join("documents"), "local name");
    assert_eq!(mine.remote, "/documents", "cloud path set separately from the name");
    assert!(!mine.files_on_demand, "My Drive stays a full copy");
    let shared = parts.iter().find(|p| p.shared_drive == drive_id).unwrap();
    assert!(shared.files_on_demand, "shared drives are always on demand");
    assert_eq!(shared.local, dir.path().join("Shared drives").join(format!("Team {tag}")));
    let swm = parts.iter().find(|p| p.scope == Scope::SharedWithMe).unwrap();
    assert!(swm.files_on_demand, "shared with me is always on demand");
    assert_eq!(swm.local, dir.path().join("Shared with me"));

    // Names must be usable and distinct.
    pair.shared_with_me_name = "documents".into();
    assert!(crate::config::validate_combined(&pair).is_err(), "two parts with one name");
    pair.shared_with_me_name = "a/b".into();
    assert!(crate::config::validate_combined(&pair).is_err(), "no slashes");
    pair.shared_with_me_name = "Shared with me".into();
    pair.my_drive = false;
    pair.shared_drives = false;
    pair.shared_with_me = false;
    assert!(crate::config::validate_combined(&pair).is_err(), "at least one part");
}
