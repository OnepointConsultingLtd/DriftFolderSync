//! Desktop GUI (Slint). Runs as its own process and talks to the sync
//! service over the control socket; closing the window never stops syncing.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::runtime::Handle;

use crate::config::{
    self, ConflictPolicy, Config, DeleteMode, GoogleDocsMode, InitialMatch, SymlinkMode, SyncMode, SyncPair,
};
use crate::ipc::{self, Request};
use crate::status::{PairStatus, State};
use crate::{accounts, autostart, paths, secrets};

slint::include_modules!();

const INTERVALS: [&str; 5] = ["realtime", "1m", "5m", "30m", "1h"];

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn lines(v: &[String]) -> SharedString {
    ss(v.join("\n"))
}

fn unlines(s: &str) -> Vec<String> {
    s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

// ---------------------------------------------------------------- conversions

/// "12.3 GiB in 93,045 files"; empty until the first sync pass has counted.
fn size_text(files: u64, bytes: u64, cycles: u64) -> String {
    if cycles == 0 {
        return String::new();
    }
    let mut digits = files.to_string();
    let mut grouped = String::new();
    while digits.len() > 3 {
        let tail = digits.split_off(digits.len() - 3);
        grouped = format!(",{tail}{grouped}");
    }
    let count = format!("{digits}{grouped}");
    let unit = if files == 1 { "file" } else { "files" };
    format!("{} in {count} {unit}", crate::util::human_bytes(bytes))
}

/// How bad a state is, for showing a group's combined state.
fn severity(s: State) -> u8 {
    match s {
        State::Idle => 0,
        State::Paused => 1,
        State::Starting => 2,
        State::Syncing => 3,
        State::Offline => 4,
        State::Error => 5,
        State::AuthRequired => 6,
    }
}

/// The Overview's cards: My Drive folders first, then one card for each
/// folder's shared drives, then "Shared with me".
fn overview_rows(statuses: Vec<PairStatus>) -> Vec<PairStatus> {
    let mut groups: std::collections::BTreeMap<String, Vec<PairStatus>> = Default::default();
    let mut rows = vec![];
    for s in statuses {
        if s.kind == "shared-drive" && !s.group.is_empty() {
            groups.entry(s.group.clone()).or_default().push(s);
        } else {
            rows.push(s);
        }
    }
    for (name, parts) in groups {
        rows.push(combine_group(name, parts));
    }
    let rank = |s: &PairStatus| match s.kind.as_str() {
        "shared-drive" => 1,
        "shared-with-me" => 2,
        _ => 0,
    };
    rows.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    rows
}

/// One card for a folder's shared drives: totals, the worst state, and the
/// names of the drives in its message.
fn combine_group(name: String, parts: Vec<PairStatus>) -> PairStatus {
    let first = &parts[0];
    let mut out = PairStatus {
        name: name.clone(),
        kind: "shared-drive".into(),
        group: name,
        account: first.account.clone(),
        email: first.email.clone(),
        storage: first.storage.clone(),
        sync_interval: first.sync_interval.clone(),
        // The shared-drives folder holding each drive's subfolder.
        local: std::path::Path::new(&first.local).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        remote_url: "https://drive.google.com/drive/shared-drives".into(),
        ..Default::default()
    };
    let worst = parts.iter().map(|p| p.state).max_by_key(|s| severity(*s)).unwrap_or_default();
    out.state = worst;
    let mut names: Vec<&str> = parts.iter().filter_map(|p| p.name.split(crate::scopes::SEP).nth(1)).collect();
    names.sort_unstable();
    out.message = format!(
        "{} shared drive{}{}",
        parts.len(),
        if parts.len() == 1 { "" } else { "s" },
        match names.len() {
            0 => String::new(),
            1..=3 => format!(": {}", names.join(", ")),
            n => format!(": {}, … and {} more", names[..2].join(", "), n - 2),
        }
    );
    for p in &parts {
        out.pending += p.pending;
        out.uploaded += p.uploaded;
        out.downloaded += p.downloaded;
        out.blocked_deletes += p.blocked_deletes;
        out.cycles = out.cycles.max(p.cycles);
        out.remote_files += p.remote_files;
        out.remote_bytes += p.remote_bytes;
        out.local_files += p.local_files;
        out.local_bytes += p.local_bytes;
        out.last_sync = out.last_sync.clone().max(p.last_sync.clone());
        out.recent.extend(p.recent.iter().cloned());
        out.errors.extend(p.errors.iter().cloned());
    }
    while out.recent.len() > 20 {
        out.recent.pop_front();
    }
    while out.errors.len() > 20 {
        out.errors.pop_front();
    }
    out
}

fn status_row(p: &PairStatus) -> FolderStatus {
    let kind = match p.state {
        State::Idle => 0,
        State::Syncing => 1,
        State::Paused => 2,
        State::Offline => 3,
        State::Error => 4,
        State::AuthRequired => 5,
        State::Starting => 6,
    };
    FolderStatus {
        name: ss(&p.name),
        account: ss(&p.account),
        email: ss(&p.email),
        local: ss(&p.local),
        remote_url: ss(&p.remote_url),
        state: ss(p.state.label()),
        state_kind: kind,
        message: ss(&p.message),
        interval: ss(interval_text(&p.sync_interval)),
        last_sync: ss(p.last_sync.clone().unwrap_or_default()),
        pending: p.pending as i32,
        uploaded: p.uploaded as i32,
        downloaded: p.downloaded as i32,
        blocked_deletes: p.blocked_deletes as i32,
        storage: ss(&p.storage),
        remote_size: ss(size_text(p.remote_files, p.remote_bytes, p.cycles)),
        local_size: ss(size_text(p.local_files, p.local_bytes, p.cycles)),
        recent: model(p.recent.iter().map(ss).collect()),
        errors: model(p.errors.iter().map(ss).collect()),
    }
}

fn interval_text(i: &str) -> String {
    match i {
        "realtime" | "" => "Real time".into(),
        "1m" => "Every minute".into(),
        "5m" => "Every 5 minutes".into(),
        "30m" => "Every 30 minutes".into(),
        "1h" => "Every hour".into(),
        other => format!("Every {other}"),
    }
}

fn folder_row(p: &SyncPair) -> FolderConfig {
    let interval = INTERVALS.iter().position(|i| *i == p.sync_interval).unwrap_or(5) as i32;
    FolderConfig {
        is_new: false,
        name: ss(&p.name),
        account: ss(&p.account),
        local: ss(p.local.to_string_lossy()),
        remote: ss(&p.remote),
        shared_drive: ss(&p.shared_drive),
        mode: match p.mode {
            SyncMode::TwoWay => 0,
            SyncMode::UploadOnly => 1,
            SyncMode::DownloadOnly => 2,
        },
        interval,
        interval_custom: ss(if interval == 5 { p.sync_interval.as_str() } else { "" }),
        poll: ss(&p.remote_poll_interval),
        settle: ss(&p.settle_time),
        rescan: ss(&p.full_rescan_interval),
        conflict: match p.conflict_policy {
            ConflictPolicy::KeepBoth => 0,
            ConflictPolicy::PreferLocal => 1,
            ConflictPolicy::PreferRemote => 2,
            ConflictPolicy::PreferNewest => 3,
        },
        docs: match p.google_docs {
            GoogleDocsMode::Link => 0,
            GoogleDocsMode::Export => 1,
            GoogleDocsMode::Ignore => 2,
        },
        symlinks: match p.symlinks {
            SymlinkMode::Skip => 0,
            SymlinkMode::Rclonelink => 1,
        },
        delete_mode: match p.delete {
            DeleteMode::Trash => 0,
            DeleteMode::Never => 1,
        },
        initial_match: match p.initial_match {
            InitialMatch::SizeMtime => 0,
            InitialMatch::Checksum => 1,
        },
        delete_guard: p.delete_guard.min(i32::MAX as usize) as i32,
        max_file_size: p.max_file_size_mib.min(i32::MAX as u64) as i32,
        excludes: lines(&p.exclude),
        exclude_folders: lines(&p.exclude_folders),
        include_folders: lines(&p.include_folders),
        acknowledge_abuse: p.acknowledge_abuse,
        paused: p.paused,
        on_demand: p.files_on_demand,
        scope: match p.normalized().scope {
            config::Scope::Folder => 0,
            _ => 1,
        },
        my_drive: p.my_drive,
        my_drive_name: ss(&p.my_drive_name),
        shared_drives: p.shared_drives,
        shared_drives_name: ss(&p.shared_drives_name),
        shared_with_me: p.shared_with_me,
        shared_with_me_name: ss(&p.shared_with_me_name),
    }
}

fn pair_from_row(f: &FolderConfig) -> Result<SyncPair> {
    let name = f.name.trim();
    if name.is_empty() {
        bail!("please give the folder a name");
    }
    if f.account.is_empty() {
        bail!("please choose a Google account (add one under Accounts first)");
    }
    let local = f.local.trim();
    if local.is_empty() || !local.starts_with('/') {
        bail!("please choose the folder on this computer");
    }
    let mut remote = f.remote.trim().to_string();
    if !remote.starts_with('/') {
        remote.insert(0, '/');
    }
    let mut p = accounts::new_pair(name, &f.account, std::path::Path::new(local), &remote)?;
    p.shared_drive = f.shared_drive.trim().to_string();
    p.mode = [SyncMode::TwoWay, SyncMode::UploadOnly, SyncMode::DownloadOnly][f.mode.clamp(0, 2) as usize];
    p.sync_interval = match INTERVALS.get(f.interval as usize) {
        Some(i) => i.to_string(),
        None => f.interval_custom.trim().to_string(),
    };
    config::parse_interval(&p.sync_interval).map_err(|_| anyhow!("“{}” is not a valid sync frequency (try 10m or 2h)", p.sync_interval))?;
    let dur = |s: &SharedString, def: &str, what: &str| -> Result<String> {
        let v = if s.trim().is_empty() { def.to_string() } else { s.trim().to_string() };
        config::parse_duration(&v).map_err(|_| anyhow!("“{v}” is not a valid duration for {what}"))?;
        Ok(v)
    };
    p.remote_poll_interval = dur(&f.poll, "30s", "the cloud check interval")?;
    p.settle_time = dur(&f.settle, "3s", "the quiet time")?;
    p.full_rescan_interval = dur(&f.rescan, "6h", "the safety rescan")?;
    p.conflict_policy = [
        ConflictPolicy::KeepBoth,
        ConflictPolicy::PreferLocal,
        ConflictPolicy::PreferRemote,
        ConflictPolicy::PreferNewest,
    ][f.conflict.clamp(0, 3) as usize];
    p.google_docs = [GoogleDocsMode::Link, GoogleDocsMode::Export, GoogleDocsMode::Ignore][f.docs.clamp(0, 2) as usize];
    p.symlinks = [SymlinkMode::Skip, SymlinkMode::Rclonelink][f.symlinks.clamp(0, 1) as usize];
    p.delete = [DeleteMode::Trash, DeleteMode::Never][f.delete_mode.clamp(0, 1) as usize];
    p.initial_match = [InitialMatch::SizeMtime, InitialMatch::Checksum][f.initial_match.clamp(0, 1) as usize];
    p.delete_guard = f.delete_guard.max(0) as usize;
    p.max_file_size_mib = f.max_file_size.max(0) as u64;
    p.exclude = unlines(&f.excludes);
    p.exclude_folders = unlines(&f.exclude_folders).into_iter().map(|s| s.trim_matches('/').to_string()).collect();
    p.include_folders = unlines(&f.include_folders).into_iter().map(|s| s.trim_matches('/').to_string()).collect();
    p.acknowledge_abuse = f.acknowledge_abuse;
    p.paused = f.paused;
    p.files_on_demand = f.on_demand;
    if f.scope == 0 {
        // A folder from before the layout: its single cloud folder, as before.
        p.scope = config::Scope::Folder;
    } else {
        p.scope = config::Scope::Combined;
        p.shared_drive.clear();
        p.my_drive = f.my_drive;
        p.my_drive_name = f.my_drive_name.trim().to_string();
        p.shared_drives = f.shared_drives;
        p.shared_drives_name = f.shared_drives_name.trim().to_string();
        p.shared_with_me = f.shared_with_me;
        p.shared_with_me_name = f.shared_with_me_name.trim().to_string();
        if !(p.my_drive || p.shared_drives || p.shared_with_me) {
            bail!("choose at least one of My Drive, Shared drives and Shared with me");
        }
        config::validate_combined(&p)?;
    }
    Ok(p)
}

fn new_folder_row(account: &str) -> FolderConfig {
    let mut row = folder_row(&accounts::new_pair("x", "x", std::path::Path::new("/"), "/").unwrap());
    row.is_new = true;
    row.on_demand = true; // nothing is downloaded until it is opened
    row.name = ss("");
    row.account = ss(account);
    row.local = ss("");
    row.remote = ss("/");
    row.scope = 1;
    row.my_drive = true;
    row.my_drive_name = ss(config::default_my_drive_name());
    row.shared_drives_name = ss(config::default_shared_drives_name());
    row.shared_with_me_name = ss(config::default_shared_with_me_name());
    row
}

fn general_row(g: &config::General) -> GeneralCfg {
    GeneralCfg {
        notifications: g.notifications,
        tray: g.tray,
        proxy: ss(&g.proxy),
        up_kibps: g.max_upload_kibps.min(i32::MAX as u64) as i32,
        down_kibps: g.max_download_kibps.min(i32::MAX as u64) as i32,
        transfers: g.max_concurrent_transfers as i32,
        nice: g.nice,
        start_at_login: g.start_at_login,
        check_updates: g.check_for_updates,
    }
}

/// The single file chosen in a file-chooser dialog; `None` if cancelled.
fn picked_path(
    r: Result<ashpd::desktop::file_chooser::SelectedFiles, ashpd::Error>,
) -> Result<Option<std::path::PathBuf>> {
    use ashpd::desktop::ResponseError;
    let files = match r {
        Ok(f) => f,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let uri = files.uris().first().cloned().context("no file chosen")?;
    let p = url::Url::parse(uri.as_str())?.to_file_path().map_err(|_| anyhow!("not a local file"))?;
    Ok(Some(p))
}

fn file_url(path: &str) -> String {
    url::Url::from_directory_path(path)
        .or_else(|_| url::Url::from_file_path(path))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file://{path}"))
}

// ---------------------------------------------------------------- app state

struct Tree {
    account: String,
    /// Pick a destination folder, or tick folders for selective sync.
    pick: bool,
    /// Excluded paths (selective mode) that are not visible in loaded rows.
    hidden_excludes: Vec<String>,
}

struct App {
    ui: slint::Weak<MainWindow>,
    rt: Handle,
    tree: RefCell<Option<Tree>>,
    tree_rows: Rc<VecModel<TreeRow>>,
    confirm: RefCell<Option<(String, Instant)>>,
    toast_timer: slint::Timer,
    update: RefCell<Option<crate::update::Release>>,
    /// What to do if the open confirmation dialog is accepted.
    on_confirm: RefCell<Option<Box<dyn FnOnce(&Rc<App>)>>>,
}

impl App {
    fn ui(&self) -> MainWindow {
        self.ui.upgrade().expect("window exists")
    }

    fn toast(&self, msg: impl Into<String>, error: bool) {
        let ui = self.ui();
        ui.set_toast(ss(msg.into()));
        ui.set_toast_error(error);
        let w = self.ui.clone();
        self.toast_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(if error { 8 } else { 4 }), move || {
            if let Some(ui) = w.upgrade() {
                ui.set_toast(ss(""));
            }
        });
    }

    /// Show the confirmation dialog; `action` runs if the user accepts.
    fn ask(&self, title: &str, body: &str, ok_text: &str, action: impl FnOnce(&Rc<App>) + 'static) {
        *self.on_confirm.borrow_mut() = Some(Box::new(action));
        let ui = self.ui();
        ui.set_confirm_title(ss(title));
        ui.set_confirm_body(ss(body));
        ui.set_confirm_ok_text(ss(ok_text));
        ui.set_confirm_open(true);
    }

    /// Ask for a second click within 5 s before doing something drastic.
    fn confirmed(&self, key: &str, prompt: &str) -> bool {
        let mut c = self.confirm.borrow_mut();
        if let Some((k, t)) = c.as_ref() {
            if k == key && t.elapsed() < Duration::from_secs(5) {
                *c = None;
                return true;
            }
        }
        *c = Some((key.to_string(), Instant::now()));
        drop(c);
        self.toast(prompt, true);
        false
    }

    /// Run `fut` on the tokio runtime and hand its result back on the UI thread.
    fn run<T, F, D>(self: &Rc<Self>, fut: F, done: D)
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
        D: FnOnce(&Rc<App>, T) + Send + 'static,
    {
        let me = SendRc(self.clone());
        self.rt.spawn(async move {
            let out = fut.await;
            let _ = slint::invoke_from_event_loop(move || {
                let me = me;
                done(&me.0, out);
            });
        });
    }

    fn load_config(self: &Rc<Self>) {
        let ui = self.ui();
        let cfg = match Config::load() {
            Ok(c) => c,
            Err(e) => {
                self.toast(format!("Settings file problem: {e:#}"), true);
                return;
            }
        };
        let folders: Vec<FolderConfig> = cfg.pairs.iter().map(folder_row).collect();
        let sel = ui.get_selected_folder();
        let cur_name = ui.get_current_folder().name.to_string();
        ui.set_folders(model(folders.clone()));
        ui.set_account_names(model(cfg.accounts.iter().map(|a| ss(&a.name)).collect()));
        if let Some(i) = folders.iter().position(|f| f.name == cur_name) {
            ui.set_selected_folder(i as i32);
            ui.set_current_folder(folders[i].clone());
        } else if sel >= 0 {
            ui.set_selected_folder(-1);
            ui.set_current_folder(FolderConfig::default());
        }
        ui.set_general(general_row(&cfg.general));

        // Accounts (signed-in state comes from the keyring, asynchronously).
        let rows: Vec<AccountRow> = cfg
            .accounts
            .iter()
            .map(|a| AccountRow {
                name: ss(&a.name),
                email: ss(&a.email),
                client_id: ss(&a.client_id),
                client_secret: ss(&a.client_secret),
                signed_in: false,
                expired: false,
                folders: cfg.pairs.iter().filter(|p| p.account == a.name).count() as i32,
            })
            .collect();
        ui.set_accounts(model(rows.clone()));
        let names: Vec<String> = cfg.accounts.iter().map(|a| a.name.clone()).collect();
        self.run(
            async move {
                let mut v = Vec::new();
                for n in names {
                    v.push(secrets::load(&n).await.ok().flatten().is_some());
                }
                v
            },
            move |app, signed| {
                let rows: Vec<AccountRow> = rows
                    .into_iter()
                    .zip(signed)
                    .map(|(mut r, s)| {
                        r.signed_in = s;
                        r
                    })
                    .collect();
                app.ui().set_accounts(model(rows));
            },
        );
    }

    fn reload_daemon(self: &Rc<Self>) {
        self.run(async { if ipc::daemon_running().await { ipc::request(&Request::Reload).await.map(|_| ()) } else { Ok(()) } }, |app, r| {
            if let Err(e) = r {
                app.toast(format!("{e:#}"), true);
            }
        });
    }

    fn ipc(self: &Rc<Self>, req: Request) {
        self.run(async move { ipc::request(&req).await }, |app, r| {
            if let Err(e) = r {
                app.toast(format!("{e:#}"), true);
            }
        });
    }

    fn open(self: &Rc<Self>, url: String) {
        self.run(async move { crate::auth::open_url(&url).await }, |app, ok| {
            if !ok {
                app.toast("Could not open it — no handler is available.", true);
            }
        });
    }

    fn sign_in(self: &Rc<Self>, account: String) {
        self.ui().set_signing_in(true);
        self.run(async move { accounts::login(&account).await }, |app, r| {
            app.ui().set_signing_in(false);
            match r {
                Ok(email) => {
                    app.toast(format!("Signed in as {email}"), false);
                    let ui = app.ui();
                    ui.set_adding_account(false);
                    ui.set_new_name(ss(""));
                    ui.set_new_email(ss(""));
                    ui.set_new_client_id(ss(""));
                    ui.set_new_client_secret(ss(""));
                    app.load_config();
                    app.reload_daemon();
                }
                Err(e) => app.toast(format!("Sign-in failed: {e:#}"), true),
            }
        });
    }

    fn cfg_account(&self, name: &str) -> Result<config::Account> {
        Config::load()?.account(name).cloned().with_context(|| format!("no account named '{name}'"))
    }

    // ------------------------------------------------------------ tree dialog

    fn open_tree(self: &Rc<Self>, title: &str, note: &str, tree: Tree, roots: Vec<TreeRow>) {
        let ui = self.ui();
        *self.tree.borrow_mut() = Some(tree);
        self.tree_rows.set_vec(roots);
        ui.set_tree_title(ss(title));
        ui.set_tree_note(ss(note));
        ui.set_tree_chosen(-1);
        ui.set_tree_pick(self.tree.borrow().as_ref().unwrap().pick);
        ui.set_tree_open(true);
    }

    fn tree_expand(self: &Rc<Self>, i: usize) {
        let Some(row) = self.tree_rows.row_data(i) else { return };
        if row.expanded {
            // Collapse: remove descendants, remembering excluded ones.
            let j = i + 1;
            while j < self.tree_rows.row_count() && self.tree_rows.row_data(j).unwrap().depth > row.depth {
                let r = self.tree_rows.row_data(j).unwrap();
                if !r.pick_placeholder() && !r.checked && r.enabled {
                    if let Some(t) = self.tree.borrow_mut().as_mut() {
                        t.hidden_excludes.push(r.path.to_string());
                    }
                }
                self.tree_rows.remove(j);
            }
            let mut r = row;
            r.expanded = false;
            self.tree_rows.set_row_data(i, r);
            return;
        }
        let Some(account) = self.tree.borrow().as_ref().map(|t| t.account.clone()) else { return };
        let mut loading = row.clone();
        loading.loading = true;
        self.tree_rows.set_row_data(i, loading);
        let id = row.id.to_string();
        let drive = row.drive.to_string();
        let acct = self.cfg_account(&account);
        self.run(
            async move {
                let acct = acct?;
                let http = crate::daemon::http_client(&Config::load()?)?;
                let c = accounts::client_for(&acct, &http);
                let drive_id = if drive.is_empty() { None } else { Some(c.find_shared_drive(&drive).await?) };
                c.list_folders(&id, drive_id.as_deref()).await
            },
            move |app, res| {
                // The row may have moved if the user collapsed something meanwhile.
                let Some(pos) = (0..app.tree_rows.row_count()).find(|&k| app.tree_rows.row_data(k).unwrap().id == row.id) else {
                    return;
                };
                let mut parent = app.tree_rows.row_data(pos).unwrap();
                parent.loading = false;
                match res {
                    Ok(mut kids) => {
                        kids.sort_by_key(|f| f.name.to_lowercase());
                        parent.expanded = true;
                        parent.expandable = !kids.is_empty();
                        let mut hidden = app.tree.borrow().as_ref().map(|t| t.hidden_excludes.clone()).unwrap_or_default();
                        for (k, f) in kids.iter().enumerate() {
                            let path = if parent.path.is_empty() { f.name.clone() } else { format!("{}/{}", parent.path, f.name) };
                            let excluded = hidden.iter().any(|h| *h == path);
                            hidden.retain(|h| *h != path);
                            app.tree_rows.insert(
                                pos + 1 + k,
                                TreeRow {
                                    id: ss(&f.id),
                                    name: ss(&f.name),
                                    path: ss(&path),
                                    drive: parent.drive.clone(),
                                    depth: parent.depth + 1,
                                    expandable: true,
                                    expanded: false,
                                    loading: false,
                                    checked: parent.checked && !excluded,
                                    enabled: parent.checked && parent.enabled,
                                },
                            );
                        }
                        if let Some(t) = app.tree.borrow_mut().as_mut() {
                            t.hidden_excludes = hidden;
                        }
                    }
                    Err(e) => app.toast(format!("Could not list cloud folders: {e:#}"), true),
                }
                app.tree_rows.set_row_data(pos, parent);
            },
        );
    }

    fn tree_toggle(&self, i: usize) {
        let Some(mut row) = self.tree_rows.row_data(i) else { return };
        row.checked = !row.checked;
        let depth = row.depth;
        self.tree_rows.set_row_data(i, row);
        // Recompute "enabled" everywhere: a row is enabled iff all its
        // ancestors are ticked.
        let _ = depth;
        let mut stack: Vec<(i32, bool)> = vec![];
        for j in 0..self.tree_rows.row_count() {
            let mut r = self.tree_rows.row_data(j).unwrap();
            while stack.last().is_some_and(|(d, _)| *d >= r.depth) {
                stack.pop();
            }
            let ancestors_ok = stack.iter().all(|(_, ok)| *ok);
            if r.enabled != ancestors_ok {
                r.enabled = ancestors_ok;
                self.tree_rows.set_row_data(j, r.clone());
            }
            stack.push((r.depth, r.checked && ancestors_ok));
        }
    }

    fn tree_ok(self: &Rc<Self>) {
        let ui = self.ui();
        let Some(tree) = self.tree.borrow_mut().take() else { return };
        ui.set_tree_open(false);
        let mut cur = ui.get_current_folder();
        if tree.pick {
            let i = ui.get_tree_chosen();
            let Some(r) = (i >= 0).then(|| self.tree_rows.row_data(i as usize)).flatten() else { return };
            cur.remote = ss(format!("/{}", r.path));
            cur.shared_drive = r.drive.clone();
        } else {
            let mut excl: Vec<String> = tree.hidden_excludes;
            for r in self.tree_rows.iter() {
                // Only the top-most unticked folder needs listing.
                if !r.checked && r.enabled {
                    excl.push(r.path.to_string());
                }
            }
            excl.sort();
            excl.dedup();
            cur.exclude_folders = lines(&excl);
            self.toast("Selection updated — press “Save changes” to apply it.", false);
        }
        ui.set_current_folder(cur);
    }
}

/// Lets an `Rc<App>` ride inside a closure that is sent to the UI thread and
/// only ever dereferenced there.
struct SendRc(Rc<App>);
unsafe impl Send for SendRc {}

trait Placeholder {
    fn pick_placeholder(&self) -> bool;
}
impl Placeholder for TreeRow {
    fn pick_placeholder(&self) -> bool {
        self.id.is_empty()
    }
}

// ---------------------------------------------------------------- entry point

pub fn run(rt: Handle) -> Result<()> {
    // Single instance: if a window is already open, ask it to show itself.
    let sock = paths::runtime_dir().join("gui.sock");
    if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
        println!("DriftFolderSync is already open.");
        return Ok(());
    }

    let ui = MainWindow::new()?;
    ui.set_version(ss(env!("CARGO_PKG_VERSION")));
    let tree_rows = Rc::new(VecModel::<TreeRow>::default());
    ui.set_tree_rows(ModelRc::from(tree_rows.clone()));
    let app = Rc::new(App {
        ui: ui.as_weak(),
        rt: rt.clone(),
        tree: RefCell::new(None),
        tree_rows,
        confirm: RefCell::new(None),
        toast_timer: slint::Timer::default(),
        update: RefCell::new(None),
        on_confirm: RefCell::new(None),
    });
    app.load_config();

    // Listen for "show yourself" from later launches.
    {
        let w = ui.as_weak();
        let _ = std::fs::create_dir_all(sock.parent().unwrap());
        let _ = std::fs::remove_file(&sock);
        let sock2 = sock.clone();
        rt.spawn(async move {
            let Ok(l) = tokio::net::UnixListener::bind(&sock2) else { return };
            loop {
                if l.accept().await.is_ok() {
                    let w = w.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w.upgrade() {
                            let _ = ui.show();
                        }
                    });
                }
            }
        });
    }

    // Live status from the service, once a second.
    let demo_mode = std::env::var_os("DRIFTFOLDERSYNC_SNAPSHOT_DIR").is_some()
        || std::env::var_os("DRIFTFOLDERSYNC_DEMO").is_some();
    if !demo_mode {
        let w = ui.as_weak();
        rt.spawn(async move {
            loop {
                let st = if ipc::daemon_running().await { ipc::request(&Request::Status).await.ok() } else { None };
                let w = w.clone();
                let alive = slint::invoke_from_event_loop(move || {
                    let Some(ui) = w.upgrade() else { return };
                    ui.set_daemon_running(st.is_some());
                    let rows: Vec<FolderStatus> =
                        overview_rows(st.and_then(|r| r.status).unwrap_or_default()).iter().map(status_row).collect();
                    let problems = rows
                        .iter()
                        .filter(|r| r.state_kind == 4 || r.state_kind == 5 || r.blocked_deletes > 0)
                        .count();
                    ui.set_problem_count(problems as i32);
                    // Accounts whose folders report a rejected sign-in.
                    let expired: std::collections::HashSet<String> =
                        rows.iter().filter(|r| r.state_kind == 5).map(|r| r.account.to_string()).collect();
                    let accounts = ui.get_accounts();
                    for i in 0..accounts.row_count() {
                        if let Some(mut a) = accounts.row_data(i) {
                            let e = expired.contains(a.name.as_str());
                            if a.expired != e {
                                a.expired = e;
                                accounts.set_row_data(i, a);
                            }
                        }
                    }
                    ui.set_statuses(model(rows));
                });
                if alive.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    wire(&app, &ui);
    if !demo_mode {
        startup_checks(&app);
    }
    if std::env::var_os("DRIFTFOLDERSYNC_DEMO").is_some() {
        demo::fill(&ui);
    }
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("DRIFTFOLDERSYNC_SNAPSHOT_DIR") {
        snapshot::start(&ui, std::path::PathBuf::from(dir));
    }
    ui.run()?;
    let _ = std::fs::remove_file(&sock);
    if RELAUNCH.load(std::sync::atomic::Ordering::SeqCst) {
        launch();
    }
    Ok(())
}

fn status_of(ui: &MainWindow, name: &str) -> Option<FolderStatus> {
    ui.get_statuses().iter().find(|s| s.name == name)
}

fn wire(app: &Rc<App>, ui: &MainWindow) {
    // ---- service control
    {
        let a = app.clone();
        ui.on_start_daemon(move || match start_daemon() {
            Ok(()) => a.toast("Starting the sync service…", false),
            Err(e) => a.toast(format!("Could not start the sync service: {e:#}"), true),
        });
    }
    {
        let a = app.clone();
        ui.on_sync_all(move || a.ipc(Request::SyncNow { pair: None }));
    }
    {
        let a = app.clone();
        ui.on_pause_all(move |p| a.ipc(if p { Request::Pause { pair: None } } else { Request::Resume { pair: None } }));
    }
    {
        let a = app.clone();
        ui.on_sync_now(move |n| a.ipc(Request::SyncNow { pair: Some(n.to_string()) }));
    }
    {
        let a = app.clone();
        ui.on_pause(move |n, p| {
            let pair = Some(n.to_string());
            a.ipc(if p { Request::Pause { pair } } else { Request::Resume { pair } })
        });
    }
    {
        let a = app.clone();
        ui.on_allow_deletes(move |n| {
            if a.confirmed(&format!("allow:{n}"), "Press “Allow deletions” again to confirm.") {
                a.ipc(Request::ConfirmDeletes { pair: n.to_string() });
            }
        });
    }
    {
        let a = app.clone();
        ui.on_open_folder(move |n| {
            let ui = a.ui();
            let path = status_of(&ui, &n).map(|s| s.local.to_string()).or_else(|| {
                Config::load().ok()?.pair(&n).map(|p| p.local.to_string_lossy().into_owned())
            });
            if let Some(p) = path {
                a.open(file_url(&p));
            }
        });
    }
    {
        let a = app.clone();
        ui.on_open_browser(move |n| {
            if let Some(s) = status_of(&a.ui(), &n) {
                a.open(s.remote_url.to_string());
            }
        });
    }
    {
        let a = app.clone();
        ui.on_open_url(move |u| a.open(u.to_string()));
    }

    // ---- accounts
    {
        let a = app.clone();
        ui.on_sign_in(move |n| a.sign_in(n.to_string()));
    }
    {
        let a = app.clone();
        ui.on_sign_out(move |n| {
            if !a.confirmed(
                &format!("signout:{n}"),
                "Press “Sign out” again to confirm. Folders using this account stop syncing on this computer; other computers are not affected.",
            ) {
                return;
            }
            let n = n.to_string();
            a.run(async move { accounts::logout(&n, false).await }, |app, r| match r {
                Ok(()) => {
                    app.toast("Signed out on this computer.", false);
                    app.load_config();
                    app.reload_daemon();
                }
                Err(e) => app.toast(format!("{e:#}"), true),
            });
        });
    }
    {
        let a = app.clone();
        ui.on_revoke_account(move |n| {
            if !a.confirmed(
                &format!("revoke:{n}"),
                "Press “Remove access…” again to confirm. This withdraws DriftFolderSync's access to the account at Google and signs it out on EVERY computer that uses it.",
            ) {
                return;
            }
            let n = n.to_string();
            a.run(async move { accounts::logout(&n, true).await }, |app, r| match r {
                Ok(()) => {
                    app.toast("Access removed at Google; signed out on all computers.", false);
                    app.load_config();
                    app.reload_daemon();
                }
                Err(e) => app.toast(format!("{e:#}"), true),
            });
        });
    }
    {
        let a = app.clone();
        ui.on_remove_account(move |n| {
            if !a.confirmed(&format!("rmacct:{n}"), "Press “Remove” again to remove this account.") {
                return;
            }
            let name = n.to_string();
            match config::remove_table("account", &name) {
                Ok(()) => {
                    a.run(async move { accounts::logout(&name, false).await }, |app, _| {
                        app.toast("Account removed.", false);
                        app.load_config();
                        app.reload_daemon();
                    });
                }
                Err(e) => a.toast(format!("{e:#}"), true),
            }
        });
    }
    {
        let a = app.clone();
        ui.on_add_account(move |name, email, id, secret| {
            let name = name.trim().to_string();
            if !name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
                a.toast("Account names may only contain letters, digits, - and _.", true);
                return;
            }
            if Config::load().ok().and_then(|c| c.account(&name).cloned()).is_some() {
                a.toast(format!("There is already an account called “{name}”."), true);
                return;
            }
            let acct = config::Account {
                name: name.clone(),
                email: email.trim().to_string(),
                client_id: id.trim().to_string(),
                client_secret: secret.trim().to_string(),
                requests_per_second: 5.0,
                request_burst: 10,
            };
            match config::append_table("account", &acct) {
                Ok(()) => {
                    a.load_config();
                    a.sign_in(name);
                }
                Err(e) => a.toast(format!("{e:#}"), true),
            }
        });
    }

    // ---- folders
    {
        let a = app.clone();
        ui.on_new_folder(move || {
            let ui = a.ui();
            let first = ui.get_account_names().row_data(0).map(|s| s.to_string()).unwrap_or_default();
            if first.is_empty() {
                a.toast("Add a Google account first (Accounts page).", true);
            }
            ui.set_selected_folder(-1);
            ui.set_current_folder(new_folder_row(&first));
            ui.set_page(1);
        });
    }
    {
        let a = app.clone();
        ui.on_save_folder(move |f| {
            let res = pair_from_row(&f).and_then(|p| {
                if f.is_new {
                    if Config::load()?.pair(&p.name).is_some() {
                        bail!("there is already a folder called “{}”", p.name);
                    }
                    // Folders shown on demand must start out empty.
                    if let Some(dir) = p.on_demand_dirs()
                        .into_iter()
                        .find(|d| std::fs::read_dir(d).is_ok_and(|mut r| r.next().is_some()))
                    {
                        bail!(
                            "{} is shown on demand, so it must be empty, and {} isn't. Choose another name or \
                             an empty location, or turn Files on demand off for My Drive.",
                            dir.display(),
                            dir.display()
                        );
                    }
                    config::append_table("sync", &p)
                } else {
                    config::update_table("sync", &p.name, &p)
                }
            });
            match res {
                Ok(()) => {
                    a.toast(if f.is_new { "Folder added — syncing will start shortly." } else { "Saved." }, false);
                    let ui = a.ui();
                    let mut cur = f.clone();
                    cur.is_new = false;
                    ui.set_current_folder(cur);
                    a.load_config();
                    a.reload_daemon();
                }
                Err(e) => a.toast(format!("{e:#}"), true),
            }
        });
    }
    {
        let a = app.clone();
        ui.on_remove_folder(move |n| {
            if !a.confirmed(&format!("rm:{n}"), "Press “Remove folder” again to stop syncing it. No files will be deleted.") {
                return;
            }
            let name = n.to_string();
            let r = config::remove_table("sync", &name)
                .and_then(|_| crate::db::Db::open(&paths::data_dir().join("state.db"))?.clear_pair(&name));
            match r {
                Ok(()) => {
                    a.toast("Folder removed. Its files were left untouched.", false);
                    let ui = a.ui();
                    ui.set_selected_folder(-1);
                    ui.set_current_folder(FolderConfig::default());
                    a.load_config();
                    a.reload_daemon();
                }
                Err(e) => a.toast(format!("{e:#}"), true),
            }
        });
    }
    {
        let a = app.clone();
        ui.on_reset_folder(move |n| {
            if !a.confirmed(
                &format!("reset:{n}"),
                "Press again to re-compare this folder from scratch (nothing is deleted; it may take a while).",
            ) {
                return;
            }
            let name = n.to_string();
            a.run(
                async move {
                    let running = ipc::daemon_running().await;
                    if running {
                        ipc::request(&Request::Quit).await?;
                        for _ in 0..100 {
                            if !ipc::daemon_running().await {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                    crate::db::Db::open(&paths::data_dir().join("state.db"))?.clear_pair(&name)?;
                    Ok::<bool, anyhow::Error>(running)
                },
                |app, r| match r {
                    Ok(was_running) => {
                        if was_running {
                            let _ = start_daemon();
                        }
                        app.toast("Sync state cleared; the folder will be re-compared.", false);
                    }
                    Err(e) => app.toast(format!("{e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_export_setup(move || {
            a.run(
                async {
                    use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
                    let req = SelectedFiles::save_file()
                        .title("Export DriftFolderSync set-up")
                        .accept_label("Export")
                        .current_name("driftfoldersync-setup.toml")
                        .filter(FileFilter::new("DriftFolderSync set-up").glob("*.toml"))
                        .modal(true)
                        .send()
                        .await?;
                    let Some(path) = picked_path(req.response())? else { return Ok(None) };
                    let (n_acct, n_fold) = crate::setup::export(&path, true)?;
                    Ok::<_, anyhow::Error>(Some((path, n_acct, n_fold)))
                },
                |app, r| match r {
                    Ok(Some((p, n_acct, n_fold))) => app.toast(
                        format!(
                            "Exported {n_acct} account(s) and {n_fold} folder(s) to {}. It contains your OAuth client \
                             secrets: copy it privately and delete it once imported.",
                            p.display()
                        ),
                        false,
                    ),
                    Ok(None) => {}
                    Err(e) => app.toast(format!("Export failed: {e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_import_setup(move || {
            a.run(
                async {
                    use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
                    let req = SelectedFiles::open_file()
                        .title("Import DriftFolderSync set-up")
                        .accept_label("Import")
                        .filter(FileFilter::new("DriftFolderSync set-up").glob("*.toml"))
                        .modal(true)
                        .send()
                        .await?;
                    let Some(path) = picked_path(req.response())? else { return Ok(None) };
                    Ok::<_, anyhow::Error>(Some(crate::setup::preview(&path)?))
                },
                |app, r| match r {
                    Ok(Some(plan)) if plan.is_empty() => app.toast(plan.text(), false),
                    Ok(Some(plan)) => {
                        let body = format!(
                            "{}\n\n+ added   ~ changed   ! needs your attention   × can't be changed this way",
                            plan.text()
                        );
                        app.ask("Import set-up: these changes will be made", &body, "Apply", move |app| {
                            app.run(async move { crate::setup::apply(&plan).await }, |app, r| match r {
                                Ok(()) => {
                                    app.toast("Set-up imported.", false);
                                    app.load_config();
                                    app.reload_daemon();
                                }
                                Err(e) => app.toast(format!("Import failed: {e:#}"), true),
                            });
                        });
                    }
                    Ok(None) => {}
                    Err(e) => app.toast(format!("Import failed: {e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_browse_local(move || {
            a.run(
                async {
                    use ashpd::desktop::file_chooser::SelectedFiles;
                    let files = SelectedFiles::open_file()
                        .title("Choose the folder to keep in sync")
                        .accept_label("Choose")
                        .directory(true)
                        .modal(true)
                        .send()
                        .await?
                        .response()?;
                    let uri = files.uris().first().cloned().context("no folder chosen")?;
                    let p = url::Url::parse(uri.as_str())?.to_file_path().map_err(|_| anyhow!("not a local folder"))?;
                    Ok::<_, anyhow::Error>(p)
                },
                |app, r| match r {
                    Ok(p) => {
                        let ui = app.ui();
                        let mut cur = ui.get_current_folder();
                        let s = p.to_string_lossy().into_owned();
                        if s.starts_with("/run/user/") {
                            app.toast(
                                "That folder is outside what DriftFolderSync may access. Grant access with: flatpak override --user --filesystem=<folder> io.github.OnepointConsultingLtd.DriftFolderSync",
                                true,
                            );
                            return;
                        }
                        if cur.is_new && cur.name.is_empty() {
                            let cfg = Config::load().unwrap_or_default();
                            let base = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            cur.name = ss(accounts::unique_pair_name(&cfg, &base));
                            if cur.remote == "/" {
                                cur.remote = ss(format!("/{base}"));
                            }
                        }
                        cur.local = ss(s);
                        ui.set_current_folder(cur);
                    }
                    Err(e) => app.toast(format!("{e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_browse_remote(move || {
            let cur = a.ui().get_current_folder();
            let account = cur.account.to_string();
            let acct = a.cfg_account(&account);
            a.run(
                async move {
                    let acct = acct?;
                    let http = crate::daemon::http_client(&Config::load()?)?;
                    let c = accounts::client_for(&acct, &http);
                    let root = c.get("root").await?;
                    let drives = c.shared_drives().await.unwrap_or_default();
                    Ok::<_, anyhow::Error>((root.id, drives))
                },
                move |app, r| match r {
                    Ok((root, drives)) => {
                        let mut rows = vec![TreeRow {
                            id: ss(root),
                            name: ss("My Drive"),
                            path: ss(""),
                            drive: ss(""),
                            depth: 0,
                            expandable: true,
                            expanded: false,
                            loading: false,
                            checked: true,
                            enabled: true,
                        }];
                        for (id, name) in drives {
                            rows.push(TreeRow {
                                id: ss(&id),
                                name: ss(format!("{name} (shared drive)")),
                                path: ss(""),
                                drive: ss(&name),
                                depth: 0,
                                expandable: true,
                                expanded: false,
                                loading: false,
                                checked: true,
                                enabled: true,
                            });
                        }
                        app.open_tree(
                            "Choose the folder in the cloud",
                            "Click a folder to select it; click ▸ to look inside.",
                            Tree { account: account.clone(), pick: true, hidden_excludes: vec![] },
                            rows,
                        );
                        app.tree_expand(0);
                    }
                    Err(e) => app.toast(format!("Could not reach Google Drive: {e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_selective(move || {
            let cur = a.ui().get_current_folder();
            let pair = match pair_from_row(&cur) {
                Ok(p) => p,
                Err(e) => {
                    a.toast(format!("{e:#}"), true);
                    return;
                }
            };
            let acct = a.cfg_account(&pair.account);
            let excluded: Vec<String> = pair.exclude_folders.clone();
            if !pair.include_folders.is_empty() {
                a.toast("Note: “Only sync these folders” is set, so only those folders are synced regardless of ticks here.", false);
            }
            a.run(
                async move {
                    let acct = acct?;
                    let http = crate::daemon::http_client(&Config::load()?)?;
                    let c = accounts::client_for(&acct, &http);
                    let (top, drive) = if pair.shared_drive.is_empty() {
                        (c.get("root").await?.id, None)
                    } else {
                        let d = c.find_shared_drive(&pair.shared_drive).await?;
                        (d.clone(), Some(d))
                    };
                    let root = c.resolve_folder(&top, &pair.remote, false).await?;
                    let mut kids = c.list_folders(&root, drive.as_deref()).await?;
                    kids.sort_by_key(|f| f.name.to_lowercase());
                    Ok::<_, anyhow::Error>((kids, pair.shared_drive.clone(), pair.account.clone()))
                },
                move |app, r| match r {
                    Ok((kids, drive, account)) => {
                        let ex: HashSet<&String> = excluded.iter().collect();
                        let rows: Vec<TreeRow> = kids
                            .iter()
                            .map(|f| TreeRow {
                                id: ss(&f.id),
                                name: ss(&f.name),
                                path: ss(&f.name),
                                drive: ss(&drive),
                                depth: 0,
                                expandable: true,
                                expanded: false,
                                loading: false,
                                checked: !ex.contains(&f.name),
                                enabled: true,
                            })
                            .collect();
                        let shown: HashSet<String> = kids.iter().map(|f| f.name.clone()).collect();
                        let hidden: Vec<String> = excluded.iter().filter(|e| !shown.contains(*e)).cloned().collect();
                        app.open_tree(
                            "Choose folders to sync",
                            "Ticked folders are kept on this computer. Unticked folders stop syncing (any copies already on this computer are left where they are).",
                            Tree { account, pick: false, hidden_excludes: hidden },
                            rows,
                        );
                    }
                    Err(e) => app.toast(format!("Could not list cloud folders: {e:#}"), true),
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_tree_expand(move |i| a.tree_expand(i as usize));
    }
    {
        let a = app.clone();
        ui.on_tree_toggle(move |i| a.tree_toggle(i as usize));
    }
    {
        let a = app.clone();
        ui.on_tree_ok(move || a.tree_ok());
    }
    {
        let a = app.clone();
        ui.on_tree_cancel(move || {
            *a.tree.borrow_mut() = None;
            a.ui().set_tree_open(false);
        });
    }

    // ---- switching a folder between full copy and on demand
    {
        let a = app.clone();
        ui.on_request_mode(move |on| {
            let row = a.ui().get_current_folder();
            let Ok(pair) = pair_from_row(&row) else { return };
            let Some(saved) = Config::load().ok().and_then(|c| c.pair(&pair.name).cloned()) else { return };
            let Some(saved) = crate::scopes::switch_target(&saved) else {
                a.toast("This folder has no My Drive to switch.", true);
                return;
            };
            let name = pair.name.clone(); // the folder; the service finds its My Drive part
            a.toast("Working out what switching involves…", false);
            a.run(
                async move {
                    tokio::task::spawn_blocking(move || crate::modeswitch::preview(&crate::modeswitch::open_db()?, &saved, on)).await?
                },
                move |app, r| {
                    app.load_config(); // show the folder as it really is until switched
                    match r {
                        Err(e) => app.toast(format!("Can't switch: {e:#}"), true),
                        Ok(p) if !p.blockers.is_empty() => {
                            let body = format!("{}\n\nNot possible yet:\n• {}", p.text, p.blockers.join("\n• "));
                            app.ask(&p.title, &body, "OK", |_| {});
                        }
                        Ok(p) => {
                            let name = name.clone();
                            app.ask(&p.title, &p.text, "Switch", move |app| {
                                let n2 = name.clone();
                                app.run(
                                    async move { ipc::request(&Request::SwitchMode { pair: n2, on_demand: on }).await },
                                    |app, r| match r {
                                        Ok(_) => app.toast("Switching… you'll get a notification when it's done.", false),
                                        Err(e) => app.toast(format!("Can't switch: {e:#}"), true),
                                    },
                                );
                            });
                        }
                    }
                },
            );
        });
    }

    // ---- confirmation dialog
    {
        let a = app.clone();
        ui.on_confirm_ok(move || {
            a.ui().set_confirm_open(false);
            let action = a.on_confirm.borrow_mut().take();
            if let Some(f) = action {
                f(&a);
            }
        });
    }
    {
        let a = app.clone();
        ui.on_confirm_cancel(move || {
            a.ui().set_confirm_open(false);
            a.on_confirm.borrow_mut().take();
        });
    }

    // ---- file-manager integration
    {
        let a = app.clone();
        ui.on_install_integration(move || {
            let ui = a.ui();
            let was = crate::integration::installed();
            match crate::integration::install() {
                Ok(done) => {
                    let head = if was { "Updated." } else { "Set up." };
                    ui.set_fm_result(ss(format!("✔ {head} Installed:\n• {}", done.join("\n• "))));
                    ui.set_fm_result_error(false);
                    a.toast(format!("File-manager integration: {}", head.to_lowercase().trim_end_matches('.')), false);
                }
                Err(e) => {
                    ui.set_fm_result(ss(format!("✖ Setting up failed: {e:#}")));
                    ui.set_fm_result_error(true);
                }
            }
            show_integration(&ui);
        });
    }
    {
        let a = app.clone();
        ui.on_remove_integration(move || {
            let ui = a.ui();
            match crate::integration::remove() {
                Ok(()) => {
                    ui.set_fm_result(ss("✔ Removed. Dolphin keeps showing icons until you log out; Files and Nemo after a restart."));
                    ui.set_fm_result_error(false);
                }
                Err(e) => {
                    ui.set_fm_result(ss(format!("✖ Removing failed: {e:#}")));
                    ui.set_fm_result_error(true);
                }
            }
            show_integration(&ui);
        });
    }

    // ---- AppImage: install, updates, uninstall
    {
        let a = app.clone();
        ui.on_install_app(move || {
            a.ui().set_install_open(false);
            match crate::install::install() {
                Ok(p) => a.toast(format!("Installed to {}. DriftFolderSync is now in your application menu.", p.display()), false),
                Err(e) => a.toast(format!("Could not install: {e:#}"), true),
            }
        });
    }
    {
        let a = app.clone();
        ui.on_decline_install(move || {
            a.ui().set_install_open(false);
            let _ = crate::install::decline();
            a.toast("Running from its current location. You can install it later with `driftfoldersync install`.", false);
        });
    }
    {
        let a = app.clone();
        ui.on_check_update(move || check_update(&a, true));
    }
    {
        let a = app.clone();
        ui.on_apply_update(move || {
            let Some(rel) = a.update.borrow().clone() else { return };
            let ui = a.ui();
            ui.set_update_busy(true);
            ui.set_update_status(ss(format!("Downloading version {}…", rel.version)));
            let w = ui.as_weak();
            let progress = move |done: u64, total: u64| {
                if total == 0 {
                    return;
                }
                let pct = done * 100 / total;
                let w = w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        ui.set_update_status(ss(format!("Downloading… {pct}%")));
                    }
                });
            };
            let rel2 = rel.clone();
            a.run(async move { crate::update::apply(&rel2, progress).await }, move |app, r| {
                let ui = app.ui();
                ui.set_update_busy(false);
                match r {
                    Ok(_) => {
                        ui.set_update_ready(true);
                        ui.set_update_status(ss(format!("Version {} is installed. Restart to start using it.", rel.version)));
                    }
                    Err(e) => ui.set_update_status(ss(format!("The update failed: {e:#}"))),
                }
            });
        });
    }
    {
        let a = app.clone();
        ui.on_restart_app(move || {
            let was_running = a.ui().get_daemon_running();
            a.run(
                async move {
                    if was_running {
                        let _ = ipc::request(&Request::Quit).await;
                        for _ in 0..50 {
                            if !ipc::daemon_running().await {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                    was_running
                },
                |_, was_running| {
                    if was_running {
                        let _ = start_daemon();
                    }
                    relaunch_gui();
                },
            );
        });
    }
    {
        let a = app.clone();
        ui.on_uninstall_app(move || {
            if !a.confirmed(
                "uninstall",
                "Press “Uninstall…” again to confirm. Syncing stops and DriftFolderSync is removed; your files and settings are kept.",
            ) {
                return;
            }
            a.run(
                async {
                    let _ = ipc::request(&Request::Quit).await;
                    crate::install::uninstall(false)
                },
                |app, r| match r {
                    Ok(()) => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => app.toast(format!("Could not uninstall: {e:#}"), true),
                },
            );
        });
    }

    // ---- preferences
    {
        let a = app.clone();
        ui.on_save_general(move |g| {
            let mut cfg = Config::load().map(|c| c.general).unwrap_or_default();
            let autostart_changed = cfg.start_at_login != g.start_at_login;
            cfg.notifications = g.notifications;
            cfg.tray = g.tray;
            cfg.proxy = g.proxy.trim().to_string();
            if !cfg.proxy.is_empty() && reqwest::Proxy::all(&cfg.proxy).is_err() {
                a.toast("That proxy address is not valid.", true);
                return;
            }
            cfg.max_upload_kibps = g.up_kibps.max(0) as u64;
            cfg.max_download_kibps = g.down_kibps.max(0) as u64;
            cfg.max_concurrent_transfers = g.transfers.clamp(1, 16) as usize;
            cfg.nice = g.nice.clamp(0, 19);
            cfg.start_at_login = g.start_at_login;
            cfg.check_for_updates = g.check_updates;
            if let Err(e) = config::update_general(&cfg) {
                a.toast(format!("{e:#}"), true);
                return;
            }
            let on = g.start_at_login;
            a.run(
                async move { if autostart_changed { autostart::set(on).await } else { Ok(()) } },
                |app, r| match r {
                    Ok(()) => {
                        app.toast("Preferences saved.", false);
                        app.reload_daemon();
                    }
                    Err(e) => app.toast(format!("Saved, but start-at-login could not be changed: {e:#}"), true),
                },
            );
        });
    }

    // ---- activity / log
    {
        let a = app.clone();
        ui.on_refresh_log(move || {
            let path = paths::data_dir().join("driftfoldersync.log");
            let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "No log yet.".into());
            let tail: Vec<&str> = text.lines().rev().take(500).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            a.ui().set_log_text(ss(strip_ansi(&tail.join("\n"))));
        });
    }
    {
        let a = app.clone();
        ui.on_open_log(move || a.open(file_url(&paths::data_dir().join("driftfoldersync.log").to_string_lossy())));
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn show_integration(ui: &MainWindow) {
    use crate::integration::Level;
    ui.set_fm_installed(crate::integration::installed());
    let lines: Vec<FmLine> = crate::integration::status()
        .into_iter()
        .map(|l| FmLine {
            kind: match l.level {
                Level::Ready => 0,
                Level::ActionNeeded => 3,
                Level::Off => 2,
            },
            text: ss(l.text),
        })
        .collect();
    ui.set_fm_lines(model(lines));
}

/// Flatpak migration, the AppImage install offer and the daily update check.
fn startup_checks(app: &Rc<App>) {
    use crate::install::{self, Integration, Migration};
    let ui = app.ui();
    match install::migrate_from_flatpak() {
        Ok(Migration::FlatpakRunning) => app.toast(
            "The Flatpak version of DriftFolderSync is still running. Quit it from its tray icon, then reopen this \
             window to carry your settings over.",
            true,
        ),
        Ok(_) => {}
        Err(e) => app.toast(format!("Could not copy settings from the Flatpak version: {e:#}"), true),
    }
    if install::take_migration_notice() {
        app.load_config();
        app.toast(
            "Your settings were carried over from the Flatpak version. Sign in to each account again on the \
             Accounts page, then uninstall the Flatpak.",
            false,
        );
    }
    install::ensure_command_link();
    install::ensure_icon();
    install::ensure_file_types();
    install::repair_menu_entry();
    crate::integration::refresh_if_installed();
    show_integration(&ui);
    let integration = install::integration();
    ui.set_is_appimage(integration != Integration::NotAppImage);
    if let Integration::Elsewhere { path, declined: false } = integration {
        ui.set_install_from(ss(path.to_string_lossy()));
        ui.set_install_open(true);
    }
    if crate::update::due() {
        check_update(app, false);
    } else if paths::appimage().is_some() {
        ui.set_update_status(ss(format!("You have version {}.", env!("CARGO_PKG_VERSION"))));
    }
}

fn check_update(app: &Rc<App>, explicit: bool) {
    let ui = app.ui();
    ui.set_update_busy(true);
    ui.set_update_status(ss("Checking for updates…"));
    app.run(crate::update::check(), move |app, r| {
        let ui = app.ui();
        ui.set_update_busy(false);
        match r {
            Ok(Some(rel)) => {
                ui.set_update_status(ss(format!(
                    "Version {} is available (you have {}).",
                    rel.version,
                    env!("CARGO_PKG_VERSION")
                )));
                ui.set_update_version(ss(&rel.version));
                if !explicit {
                    app.toast(format!("DriftFolderSync {} is available: see About to update.", rel.version), false);
                }
                *app.update.borrow_mut() = Some(rel);
            }
            Ok(None) => {
                ui.set_update_version(ss(""));
                ui.set_update_status(ss(format!("You have the latest version ({}).", env!("CARGO_PKG_VERSION"))));
            }
            Err(e) => {
                ui.set_update_status(ss(format!("Could not check for updates: {e:#}")));
            }
        }
    });
}

/// Launch the background service as an independent process.
pub fn start_daemon() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = crate::paths::self_exe()?;
    std::process::Command::new(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

static RELAUNCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Close this window and start a fresh one (the new version after an
/// update), once this one has let go of its single-instance socket.
fn relaunch_gui() {
    RELAUNCH.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = slint::quit_event_loop();
}

/// Open the window from elsewhere (tray): a separate process.
pub fn launch() {
    use std::os::unix::process::CommandExt;
    if let Ok(exe) = crate::paths::self_exe() {
        let _ = std::process::Command::new(exe)
            .arg("gui")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn();
    }
}

/// Demo mode (`DRIFTFOLDERSYNC_DEMO=1`): fictitious sample data instead of
/// the live service, for screenshots and documentation.
mod demo {
    use super::*;

    fn status(name: &str, account: &str, email: &str, kind: i32, interval: &str) -> FolderStatus {
        let state = match kind {
            0 => "Up to date",
            1 => "Syncing",
            2 => "Paused",
            _ => "Error",
        };
        FolderStatus {
            name: ss(name),
            account: ss(account),
            email: ss(email),
            local: ss(format!("/home/alex/{name}")),
            remote_url: ss("https://drive.google.com/"),
            state: ss(state),
            state_kind: kind,
            message: ss(if kind == 1 { "Syncing 12/40" } else { "" }),
            interval: ss(interval_text(interval)),
            last_sync: ss("2026-11-27 11:42:07"),
            pending: if kind == 1 { 28 } else { 0 },
            uploaded: if kind == 2 { 0 } else { 132 },
            downloaded: if kind == 2 { 0 } else { 57 },
            blocked_deletes: 0,
            storage: ss(if account == "work" { "41.2 GiB of 2.0 TiB used" } else { "3.8 GiB of 15.0 GiB used" }),
            remote_size: ss(super::size_text(12_418, 7_916_000_000, 1)),
            local_size: ss(super::size_text(12_418, 7_916_000_000, 1)),
            recent: model(vec![
                ss("11:42 Uploaded: Reports/Q4 summary.xlsx (88.1 KiB)"),
                ss("11:40 Downloaded: Meeting notes.md (2.1 KiB)"),
                ss("11:31 Renamed in cloud: Drafts → Proposals"),
            ]),
            errors: model(vec![]),
        }
    }

    pub fn fill(ui: &MainWindow) {
        ui.set_statuses(model(vec![
            status("Documents", "work", "alex@example.com", 0, "realtime"),
            status("Projects", "work", "alex@example.com", 1, "5m"),
            status("Photos", "personal", "alex@example.org", 2, "30m"),
        ]));
        ui.set_daemon_running(true);
        ui.set_problem_count(0);
        let mut f = new_folder_row("work");
        f.is_new = false;
        f.name = ss("Documents");
        f.local = ss("/home/alex/Documents");
        f.remote = ss("/Documents");
        f.symlinks = 1;
        f.exclude_folders = ss("Archive/2019\nScratch");
        let mk = |n: &str, acct: &str| {
            let mut g = f.clone();
            g.name = ss(n);
            g.account = ss(acct);
            g
        };
        ui.set_folders(model(vec![f.clone(), mk("Projects", "work"), mk("Photos", "personal")]));
        ui.set_selected_folder(0);
        ui.set_current_folder(f.clone());
        ui.set_account_names(model(vec![ss("work"), ss("personal")]));
        ui.set_accounts(model(vec![
            AccountRow { name: ss("work"), email: ss("alex@example.com"), client_id: ss(""), client_secret: ss(""), signed_in: true, expired: false, folders: 2 },
            AccountRow { name: ss("personal"), email: ss("alex@example.org"), client_id: ss(""), client_secret: ss(""), signed_in: true, expired: false, folders: 1 },
        ]));
        ui.set_log_text(ss("2026-11-27T11:42:07Z  INFO Uploaded: Reports/Q4 summary.xlsx\n2026-11-27T11:42:09Z  INFO 0 actions"));
        if let Some(p) = std::env::var("DRIFTFOLDERSYNC_DEMO_PAGE").ok().and_then(|p| p.parse().ok()) {
            ui.set_page(p);
        }
    }
}

/// Developer aid (debug builds only): fill the window with sample data and
/// save an image of every page, then quit.
#[cfg(debug_assertions)]
mod snapshot {
    use super::*;

    pub fn start(ui: &MainWindow, dir: std::path::PathBuf) {
        let _ = std::fs::create_dir_all(&dir);
        demo::fill(ui);
        let steps: Vec<(&str, Box<dyn Fn(&MainWindow)>)> = vec![
            ("1-overview", Box::new(|ui| ui.set_page(0))),
            ("2-folders", Box::new(|ui| ui.set_page(1))),
            ("3-accounts", Box::new(|ui| ui.set_page(2))),
            ("4-add-account", Box::new(|ui| ui.set_adding_account(true))),
            ("5-preferences", Box::new(|ui| ui.set_page(3))),
            ("6-activity", Box::new(|ui| ui.set_page(4))),
            ("7-about", Box::new(|ui| ui.set_page(5))),
            ("9-confirm", Box::new(|ui| {
                ui.set_page(1);
                let mut body = String::from("Everything now on this computer (79,123 files, 141.3 GiB) stays available offline.\n\n");
                for i in 1..=12 {
                    body.push_str(&format!("{i}. A long explanatory line that wraps over more than one row in the dialog so that the text has to scroll.\n"));
                }
                body.push_str("\nNot possible yet:\n• 3 file(s) have changes that aren't synced yet. Let the folder finish syncing (or resume it), then try again.");
                ui.set_confirm_title(ss("Switch to files on demand: BK"));
                ui.set_confirm_body(ss(body));
                ui.set_confirm_ok_text(ss("OK"));
                ui.set_confirm_open(true);
            })),
            ("10-confirm-small", Box::new(|ui| {
                ui.window().set_size(slint::LogicalSize::new(560.0, 420.0));
                ui.set_page(1);
                let mut body = String::from("Everything now on this computer stays available offline.\n\n");
                for i in 1..=8 {
                    body.push_str(&format!("{i}. A long explanatory line that wraps over more than one row in a narrow window.\n"));
                }
                ui.set_confirm_title(ss("Switch to files on demand: BK"));
                ui.set_confirm_body(ss(body));
                ui.set_confirm_ok_text(ss("Switch"));
                ui.set_confirm_open(true);
            })),
            ("11-install-small", Box::new(|ui| {
                ui.set_confirm_open(false);
                ui.set_install_from(ss("/tmp/.mount_DriftFolderSync-0.1.8-x86_64.AppImage/usr/bin/driftfoldersync-qt"));
                ui.set_install_open(true);
            })),
            ("12-toast-long", Box::new(|ui| {
                ui.set_install_open(false);
                ui.set_toast(ss("Could not start the sync service: the folder /home/simonb/Documents/Some Very Long Folder Name/Nested/Deeper is not accessible: permission denied (os error 13). Check its permissions and try again."));
                ui.set_toast_error(true);
            })),
            ("13-new-folder", Box::new(|ui| {
                ui.window().set_size(slint::LogicalSize::new(1040.0, 900.0));
                ui.set_page(1);
                ui.set_selected_folder(-1);
                ui.set_current_folder(super::new_folder_row("work"));
            })),
            ("8-tree", Box::new(|ui| {
                ui.set_page(1);
                ui.set_tree_rows(model(vec![
                    TreeRow { id: ss("a"), name: ss("Clients"), path: ss("Clients"), drive: ss(""), depth: 0, expandable: true, expanded: true, loading: false, checked: true, enabled: true },
                    TreeRow { id: ss("b"), name: ss("Acme"), path: ss("Clients/Acme"), drive: ss(""), depth: 1, expandable: true, expanded: false, loading: false, checked: true, enabled: true },
                    TreeRow { id: ss("c"), name: ss("Old stuff"), path: ss("Old stuff"), drive: ss(""), depth: 0, expandable: true, expanded: false, loading: false, checked: false, enabled: true },
                ]));
                ui.set_tree_title(ss("Choose folders to sync"));
                ui.set_tree_note(ss("Ticked folders are kept on this computer."));
                ui.set_tree_pick(false);
                ui.set_tree_open(true);
            })),
        ];
        let w = ui.as_weak();
        let step = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let timer = Box::leak(Box::new(slint::Timer::default()));
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(900), move || {
            let Some(ui) = w.upgrade() else { return };
            let n = step.get();
            if n > 0 {
                let (name, _) = &steps[n - 1];
                match ui.window().take_snapshot() {
                    Ok(buf) => {
                        let mut ppm = format!("P6\n{} {}\n255\n", buf.width(), buf.height()).into_bytes();
                        for p in buf.as_slice() {
                            ppm.extend_from_slice(&[p.r, p.g, p.b]);
                        }
                        let _ = std::fs::write(dir.join(format!("{name}.ppm")), ppm);
                    }
                    Err(e) => eprintln!("snapshot failed: {e}"),
                }
            }
            if n == steps.len() {
                let _ = slint::quit_event_loop();
                return;
            }
            (steps[n].1)(&ui);
            step.set(n + 1);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_round_trip() {
        let mut p = accounts::new_pair("docs", "work", std::path::Path::new("/home/me/Docs"), "/Docs").unwrap();
        p.sync_interval = "10m".into();
        p.exclude_folders = vec!["Old".into(), "Archive/2019".into()];
        p.mode = SyncMode::UploadOnly;
        p.google_docs = GoogleDocsMode::Export;
        let row = folder_row(&p);
        assert_eq!(row.interval, 5);
        let back = pair_from_row(&row).unwrap();
        assert_eq!(toml::to_string(&back).unwrap(), toml::to_string(&p).unwrap());
    }

    #[test]
    fn ansi() {
        assert_eq!(strip_ansi("\u{1b}[2mhi\u{1b}[0m there"), "hi there");
    }
}

#[cfg(test)]
mod overview_tests {
    use super::*;

    fn part(name: &str, kind: &str, group: &str, local: &str, state: State, pending: usize) -> PairStatus {
        PairStatus {
            name: name.into(),
            kind: kind.into(),
            group: group.into(),
            local: local.into(),
            state,
            pending,
            ..Default::default()
        }
    }

    #[test]
    fn my_drives_first_and_shared_drives_as_one_card() {
        let rows = overview_rows(vec![
            part("Team › Sales", "shared-drive", "Team › Shared drives", "/h/Team/Shared drives/Sales", State::Idle, 2),
            part("Team › Shared with me", "shared-with-me", "", "/h/Team/Shared with me", State::Idle, 0),
            part("Team › documents", "my-drive", "", "/h/Team/documents", State::Idle, 0),
            part("BK", "", "", "/h/BK", State::Idle, 0),
            part("Team › Finance", "shared-drive", "Team › Shared drives", "/h/Team/Shared drives/Finance", State::Error, 3),
        ]);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["BK", "Team › documents", "Team › Shared drives", "Team › Shared with me"]);
        let group = &rows[2];
        assert_eq!(group.message, "2 shared drives: Finance, Sales");
        assert_eq!(group.pending, 5, "totals add up");
        assert_eq!(group.state, State::Error, "the worst state shows");
        assert_eq!(group.local, "/h/Team/Shared drives", "opens the shared-drives folder");
    }
}
