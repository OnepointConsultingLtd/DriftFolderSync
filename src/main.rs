// DriftFolderSync — real-time two-way folder synchronisation for Linux.
// Copyright (C) 2026 DriftFolderSync contributors
//
// This program is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by the Free
// Software Foundation, either version 3 of the License, or (at your option)
// any later version.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
// FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for
// more details.
//
// You should have received a copy of the GNU General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

mod accounts;
mod auth;
mod autostart;
mod config;
mod daemon;
mod db;
mod drive;
mod engine;
mod gui;
mod install;
mod integration;
mod ipc;
mod limiter;
mod modeswitch;
mod localfs;
mod notify;
mod ondemand;
mod paths;
mod people;
mod reconcile;
mod scopes;
mod secrets;
mod setup;
mod share_gui;
mod sharing;
mod status;
mod tray;
mod tree;
mod update;
mod util;
mod watcher;

#[cfg(test)]
mod testsupport;
#[cfg(test)]
mod e2e_tests;

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::config::{Account, Config, SyncMode};
use crate::ipc::Request;

#[derive(Parser)]
#[command(name = "driftfoldersync", version, about = "Real-time two-way sync between Linux folders and Google Drive accounts", long_about = None)]
struct Cli {
    /// With no command, the settings and status window opens.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the settings and status window.
    Gui,
    /// Run the sync service (normally started at login).
    Daemon {
        /// Do not show a system tray icon.
        #[arg(long)]
        no_tray: bool,
    },
    /// Show the state of every sync folder.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Pause syncing (all folders, or one).
    Pause { folder: Option<String> },
    /// Resume syncing.
    Resume { folder: Option<String> },
    /// Check for changes immediately.
    SyncNow { folder: Option<String> },
    /// Allow a large batch of deletions that was held back for safety.
    ConfirmDeletes { folder: String },
    /// Set how often a folder syncs: realtime, 1m, 5m, 30m, 1h, …
    Interval { folder: String, interval: String },
    /// Manage accounts.
    #[command(subcommand)]
    Account(AccountCmd),
    /// Manage sync folders.
    #[command(subcommand)]
    Folder(FolderCmd),
    /// Open a .gdoc/.gsheet/… link file in the browser.
    Open { file: PathBuf },
    /// Enable or disable starting at login.
    Autostart {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Tell the running daemon to re-read its settings.
    Reload,
    /// Stop the running daemon.
    Quit,
    /// Print the settings file path.
    ConfigPath,
    /// AppImage: move to ~/Applications and add the menu entry.
    Install,
    /// AppImage: remove the menu entry, login item and the AppImage.
    Uninstall {
        /// Also delete settings and sync state.
        #[arg(long)]
        purge: bool,
    },
    /// AppImage: update to the latest release.
    Update {
        /// Only report whether an update is available.
        #[arg(long)]
        check: bool,
    },
    /// Copy your accounts and folders to another computer.
    #[command(subcommand)]
    Setup(SetupCmd),
    /// Files-on-demand folders: state of files, download, free up space.
    #[command(subcommand)]
    Files(FilesCmd),
    /// Sharing and ownership of a file or folder in a synced folder.
    Share {
        path: PathBuf,
        /// Print instead of opening a window.
        #[arg(long)]
        list: bool,
    },
    /// Cloud/downloaded icons and actions in Dolphin, Nautilus and Nemo.
    Integration {
        #[arg(value_parser = ["status", "install", "remove"], default_value = "status")]
        action: String,
    },
}

#[derive(Subcommand)]
enum FilesCmd {
    /// Show whether each file is only in the cloud or also on this computer.
    Status { paths: Vec<PathBuf> },
    /// Download files (folders: everything inside) so they open instantly.
    Download { paths: Vec<PathBuf> },
    /// Remove the downloaded copies; the files stay in the cloud.
    Free { paths: Vec<PathBuf> },
}

#[derive(Subcommand)]
enum SetupCmd {
    /// Write accounts (with OAuth client IDs and secrets, but no sign-in
    /// tokens) and, unless --no-folders, sync folders to a file.
    Export {
        file: PathBuf,
        #[arg(long)]
        no_folders: bool,
    },
    /// Add or update accounts and folders from a set-up file. Shows what
    /// would change and asks first; new folders are added paused.
    Import {
        file: PathBuf,
        /// Apply without asking.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum AccountCmd {
    /// Add an account (uses your own OAuth client — see README).
    Add {
        name: String,
        #[arg(long)]
        client_id: String,
        #[arg(long, default_value = "")]
        client_secret: String,
        /// Expected Google account e-mail (checked at sign-in).
        #[arg(long, default_value = "")]
        email: String,
    },
    /// Sign in with the browser.
    Login { name: String },
    /// Sign out on this computer.
    Logout {
        name: String,
        /// Also remove the app's access to the account at Google, which signs
        /// it out on every computer using the same OAuth client.
        #[arg(long)]
        revoke_everywhere: bool,
    },
    /// List accounts and whether they are signed in.
    List,
}

#[derive(Subcommand)]
enum FolderCmd {
    /// Add a folder to sync.
    Add {
        /// Name for this sync folder.
        name: String,
        #[arg(long)]
        account: String,
        /// Local directory.
        #[arg(long)]
        local: PathBuf,
        /// Folder in My Drive (or the shared drive), e.g. "/Documents". "/" = whole drive.
        #[arg(long, default_value = "/")]
        remote: String,
        /// Shared drive name or ID.
        #[arg(long, default_value = "")]
        shared_drive: String,
        /// two-way, upload-only or download-only.
        #[arg(long, default_value = "two-way")]
        mode: String,
        /// realtime, 1m, 5m, 30m, …
        #[arg(long, default_value = "realtime")]
        interval: String,
        /// Keep a full copy of everything on this computer. Without it the
        /// folder uses files on demand: the whole cloud folder is shown, and
        /// files are downloaded when opened (the local folder must be empty).
        #[arg(long)]
        full_copy: bool,
        /// What the folder holds, separated by commas: my-drive (in
        /// --my-drive-name, from the cloud path --remote), shared-drives (one
        /// subfolder per shared drive, always on demand) and shared-with-me
        /// (always on demand).
        #[arg(long, value_delimiter = ',', default_value = "my-drive")]
        include: Vec<String>,
        #[arg(long, default_value = "My Drive")]
        my_drive_name: String,
        #[arg(long, default_value = "Shared drives")]
        shared_drives_name: String,
        #[arg(long, default_value = "Shared with me")]
        shared_with_me_name: String,
        /// A single cloud folder mirrored directly into the local folder (the
        /// layout before folders could hold several parts): uses --remote and
        /// --shared-drive, and ignores --include.
        #[arg(long)]
        direct: bool,
    },
    /// Stop syncing a folder (files are left untouched on both sides).
    Remove { name: String },
    /// List sync folders.
    List,
    /// Forget sync state so the folder is re-compared from scratch.
    Reset { name: String },
    /// Switch a folder between files on demand and a full copy.
    Mode {
        name: String,
        #[arg(value_parser = ["on-demand", "full"])]
        mode: String,
        /// Switch without asking.
        #[arg(long)]
        yes: bool,
    },
}

fn init_logging(daemon: bool) {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};
    let filter = EnvFilter::try_from_env("DRIFTFOLDERSYNC_LOG").unwrap_or_else(|_| {
        EnvFilter::new(if daemon { "info,zbus=warn,ksni=warn" } else { "warn" })
    });
    let stderr = fmt::layer().with_writer(std::io::stderr).with_target(false);
    let file = if daemon {
        let dir = paths::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("driftfoldersync.log");
        if std::fs::metadata(&path).map(|m| m.len() > 10 * 1024 * 1024).unwrap_or(false) {
            let _ = std::fs::rename(&path, dir.join("driftfoldersync.log.1"));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()
            .map(|f| fmt::layer().with_writer(std::sync::Mutex::new(f)).with_ansi(false).with_target(false))
    } else {
        None
    };
    tracing_subscriber::registry().with(filter).with(stderr).with(file).init();
}

fn main() {
    secrets::mark_started();
    let cli = Cli::parse();
    let cmd = cli.cmd.unwrap_or(Cmd::Gui);
    init_logging(matches!(cmd, Cmd::Daemon { .. }));
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("starting the async runtime");
    let result = match cmd {
        // The window must own the main thread; async work runs on the runtime.
        Cmd::Gui => gui::run(rt.handle().clone()),
        Cmd::Share { path, list: false } => {
            let r = share_gui::run(rt.handle().clone(), &path);
            if let Err(e) = &r {
                // Usually started from a file manager: no terminal to print to.
                use std::io::IsTerminal;
                if !std::io::stderr().is_terminal() {
                    let _ = notify_rust::Notification::new()
                        .appname(paths::APP_NAME)
                        .summary("DriftFolderSync: sharing")
                        .body(&format!("{e:#}"))
                        .icon(paths::APP_ID)
                        .show();
                }
            }
            r
        }
        cmd => rt.block_on(run(cmd)),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Gui => unreachable!(),
        Cmd::Daemon { no_tray } => {
            install::startup_migration()?;
            install::ensure_command_link();
            install::ensure_icon();
            install::ensure_file_types();
            install::repair_menu_entry();
            integration::refresh_if_installed();
            daemon::run(no_tray).await
        }
        Cmd::Install => {
            let p = install::install()?;
            println!("Installed to {}; DriftFolderSync is now in your application menu.", p.display());
            Ok(())
        }
        Cmd::Uninstall { purge } => {
            let _ = ipc::request(&Request::Quit).await;
            install::uninstall(purge)?;
            println!("Uninstalled.{}", if purge { "" } else { " Your settings were kept." });
            Ok(())
        }
        Cmd::Update { check } => match update::check().await? {
            None => {
                println!("DriftFolderSync {} is up to date.", env!("CARGO_PKG_VERSION"));
                Ok(())
            }
            Some(rel) if check => {
                println!("Version {} is available: {}", rel.version, rel.notes_url);
                Ok(())
            }
            Some(rel) => {
                let p = update::apply(&rel, |_, _| {}).await?;
                println!("Updated {} to version {}. Restart DriftFolderSync to use it.", p.display(), rel.version);
                Ok(())
            }
        },
        Cmd::Status { json } => {
            let r = ipc::request(&Request::Status).await?;
            let st = r.status.unwrap_or_default();
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
                return Ok(());
            }
            if st.is_empty() {
                println!("No sync folders configured.");
            }
            for p in st {
                println!("{} [{}] — {}", p.name, p.email, p.state.label());
                println!("  {}  ⇄  {}", p.local, p.remote_url);
                println!("  frequency: {}   last checked: {}", p.sync_interval, p.last_sync.as_deref().unwrap_or("never"));
                if !p.message.is_empty() {
                    println!("  {}", p.message);
                }
                if p.blocked_deletes > 0 {
                    println!("  ⚠ {} deletions held back: driftfoldersync confirm-deletes '{}'", p.blocked_deletes, p.name);
                }
                for e in p.errors.iter().take(3) {
                    println!("  ! {e}");
                }
                for a in p.recent.iter().take(5) {
                    println!("  · {a}");
                }
            }
            Ok(())
        }
        Cmd::Pause { folder } => ipc::request(&Request::Pause { pair: folder }).await.map(|_| ()),
        Cmd::Resume { folder } => ipc::request(&Request::Resume { pair: folder }).await.map(|_| ()),
        Cmd::SyncNow { folder } => ipc::request(&Request::SyncNow { pair: folder }).await.map(|_| ()),
        Cmd::ConfirmDeletes { folder } => ipc::request(&Request::ConfirmDeletes { pair: folder }).await.map(|_| ()),
        Cmd::Interval { folder, interval } => {
            config::parse_interval(&interval)?;
            if ipc::daemon_running().await {
                ipc::request(&Request::SetInterval { pair: folder, interval }).await?;
            } else {
                config::set_pair_key(&folder, "sync_interval", interval.as_str().into())?;
            }
            Ok(())
        }
        Cmd::Reload => ipc::request(&Request::Reload).await.map(|_| ()),
        Cmd::Quit => ipc::request(&Request::Quit).await.map(|_| ()),
        Cmd::ConfigPath => {
            println!("{}", Config::path().display());
            Ok(())
        }
        Cmd::Open { file } => {
            let url = localfs::read_link_file_url(&file)?;
            if !url.starts_with("https://") {
                bail!("refusing to open non-https link");
            }
            if !auth::open_url(&url).await {
                println!("{url}");
            }
            Ok(())
        }
        Cmd::Autostart { state } => {
            let on = state == "on";
            autostart::set(on).await?;
            if Config::path().exists() {
                let text = std::fs::read_to_string(Config::path())?;
                let mut doc: toml_edit::DocumentMut = text.parse()?;
                if doc.get("general").is_none() {
                    doc["general"] = toml_edit::table();
                }
                doc["general"]["start_at_login"] = toml_edit::value(on);
                config::write_atomic(&Config::path(), doc.to_string().as_bytes())?;
            }
            println!("Start at login {}.", if on { "enabled" } else { "disabled" });
            Ok(())
        }
        Cmd::Account(a) => account_cmd(a).await,
        Cmd::Folder(f) => folder_cmd(f).await,
        Cmd::Share { path, list: _ } => {
            let t = sharing::resolve(&path)?;
            let drive = sharing::client(&t.account)?;
            let view = sharing::load(&drive, &t.id).await?;
            sharing::remember_view(&t.account, &view);
            println!("{}", sharing::describe(&view));
            Ok(())
        }
        Cmd::Files(cmd) => {
            // Run from a file-manager menu there is no terminal: report by notification.
            use std::io::IsTerminal;
            let quiet = !std::io::stdout().is_terminal();
            let r = files_cmd(cmd).await;
            if quiet {
                let n = notify::Notifier::new(true);
                match &r {
                    Ok(Some(msg)) => n.send("DriftFolderSync", msg),
                    Err(e) => n.send("DriftFolderSync", &format!("{e:#}")),
                    Ok(None) => {}
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            r.map(|_| ())
        }
        Cmd::Integration { action } => {
            match action.as_str() {
                "install" => {
                    for d in integration::install()? {
                        println!("  {d}");
                    }
                    println!();
                }
                "remove" => {
                    integration::remove()?;
                    println!("Removed.\n");
                }
                _ => {}
            }
            println!("{}", integration::status_text());
            Ok(())
        }
        Cmd::Setup(SetupCmd::Export { file, no_folders }) => {
            let (a, f) = setup::export(&file, !no_folders)?;
            println!("Exported {a} account(s) and {f} folder(s) to {}.", file.display());
            println!("It contains your OAuth client secrets: keep it private and delete it once imported.");
            Ok(())
        }
        Cmd::Setup(SetupCmd::Import { file, yes }) => {
            let plan = setup::preview(&file)?;
            println!("{}", plan.text());
            if plan.is_empty() {
                return Ok(());
            }
            if !yes {
                use std::io::{BufRead, IsTerminal, Write};
                if !std::io::stdin().is_terminal() {
                    bail!("not applied: run again with --yes to apply these changes");
                }
                print!("\nApply these changes? [y/N] ");
                std::io::stdout().flush()?;
                let mut answer = String::new();
                std::io::stdin().lock().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
                    println!("Nothing changed.");
                    return Ok(());
                }
            }
            setup::apply(&plan).await?;
            println!("Applied.");
            let _ = ipc::request(&Request::Reload).await;
            Ok(())
        }
    }
}

async fn account_cmd(a: AccountCmd) -> Result<()> {
    match a {
        AccountCmd::Add { name, client_id, client_secret, email } => {
            let cfg = Config::load()?;
            if cfg.account(&name).is_some() {
                bail!("account '{name}' already exists");
            }
            let acct = Account { name: name.clone(), email, client_id, client_secret, requests_per_second: 5.0, request_burst: 10 };
            config::append_table("account", &acct)?;
            println!("Account '{name}' added. Now signing in…");
            let email = accounts::login(&name).await?;
            println!("Signed in as {email}.");
            Ok(())
        }
        AccountCmd::Login { name } => {
            let email = accounts::login(&name).await?;
            println!("Signed in as {email}.");
            if ipc::daemon_running().await {
                ipc::request(&Request::Reload).await?;
            }
            Ok(())
        }
        AccountCmd::Logout { name, revoke_everywhere } => {
            accounts::logout(&name, revoke_everywhere).await?;
            if revoke_everywhere {
                println!("Signed out of '{name}' and removed DriftFolderSync's access at Google (all computers).");
            } else {
                println!("Signed out of '{name}' on this computer.");
            }
            Ok(())
        }
        AccountCmd::List => {
            let cfg = Config::load()?;
            for a in &cfg.accounts {
                let signed_in = secrets::load(&a.name).await?.is_some();
                println!(
                    "{}\t{}\t{}",
                    a.name,
                    if a.email.is_empty() { "-" } else { &a.email },
                    if signed_in { "signed in" } else { "not signed in" }
                );
            }
            Ok(())
        }
    }
}

async fn folder_cmd(f: FolderCmd) -> Result<()> {
    match f {
        FolderCmd::Add {
            name,
            account,
            local,
            remote,
            shared_drive,
            mode,
            interval,
            full_copy,
            include,
            my_drive_name,
            shared_drives_name,
            shared_with_me_name,
            direct,
        } => {
            let cfg = Config::load()?;
            if cfg.account(&account).is_none() {
                bail!("no account named '{account}'");
            }
            let local = if local.is_absolute() { local } else { std::env::current_dir()?.join(local) };
            let mut p = accounts::new_pair(&name, &account, &local, &remote)?;
            p.shared_drive = shared_drive;
            p.mode = match mode.as_str() {
                "two-way" => SyncMode::TwoWay,
                "upload-only" => SyncMode::UploadOnly,
                "download-only" => SyncMode::DownloadOnly,
                m => bail!("unknown mode '{m}'"),
            };
            config::parse_interval(&interval)?;
            p.sync_interval = interval;
            p.files_on_demand = !full_copy;
            if direct {
                p.scope = config::Scope::Folder;
            } else {
                p.scope = config::Scope::Combined;
                let has = |w: &str| include.iter().any(|x| x.trim() == w);
                p.my_drive = has("my-drive");
                p.my_drive_name = my_drive_name.trim().to_string();
                p.shared_drives = has("shared-drives");
                p.shared_drives_name = shared_drives_name.trim().to_string();
                p.shared_with_me = has("shared-with-me");
                p.shared_with_me_name = shared_with_me_name.trim().to_string();
                config::validate_combined(&p)?;
            }
            if let Some(dir) = p.on_demand_dirs().into_iter().find(|d| std::fs::read_dir(d).is_ok_and(|mut r| r.next().is_some())) {
                bail!(
                    "{} isn't empty. Files on demand needs an empty folder: choose another, or add it with \
                     --full-copy (and switch it later with `driftfoldersync folder mode {name} on-demand`)",
                    dir.display()
                );
            }
            config::append_table("sync", &p)?;
            println!("Added '{name}': {} ⇄ {}{}", local.display(), if p.shared_drive.is_empty() { "My Drive" } else { &p.shared_drive }, p.remote);
            if ipc::daemon_running().await {
                ipc::request(&Request::Reload).await?;
            }
            Ok(())
        }
        FolderCmd::Remove { name } => {
            let path = Config::path();
            let text = std::fs::read_to_string(&path).context("no settings file")?;
            let mut doc: toml_edit::DocumentMut = text.parse()?;
            let arr = doc.get_mut("sync").and_then(|i| i.as_array_of_tables_mut()).context("no sync folders")?;
            let before = arr.len();
            arr.retain(|t| t.get("name").and_then(|n| n.as_str()) != Some(name.as_str()));
            if arr.len() == before {
                bail!("no sync folder named '{name}'");
            }
            config::write_atomic(&path, doc.to_string().as_bytes())?;
            db::Db::open(&paths::data_dir().join("state.db"))?.clear_pair(&name)?;
            println!("Removed '{name}'. No files were deleted.");
            if ipc::daemon_running().await {
                ipc::request(&Request::Reload).await?;
            }
            Ok(())
        }
        FolderCmd::List => {
            let cfg = Config::load()?;
            for p in &cfg.pairs {
                println!(
                    "{}\t{}\t{}{}\t{:?}\t{}{}",
                    p.name,
                    p.local.display(),
                    if p.shared_drive.is_empty() { String::new() } else { format!("[{}]", p.shared_drive) },
                    p.remote,
                    p.mode,
                    p.sync_interval,
                    if p.paused { "\tpaused" } else { "" }
                );
            }
            Ok(())
        }
        FolderCmd::Mode { name, mode, yes } => {
            let cfg = Config::load()?;
            let folder = cfg.pair(&name).with_context(|| format!("no sync folder named '{name}'"))?.clone();
            let pair = scopes::switch_target(&folder).context("this folder has no My Drive to switch")?;
            let on_demand = mode == "on-demand";
            if pair.files_on_demand == on_demand {
                println!("'{name}' already uses {}.", if on_demand { "files on demand" } else { "a full copy" });
                return Ok(());
            }
            let db = modeswitch::open_db()?;
            let p = modeswitch::preview(&db, &pair, on_demand)?;
            println!("{}\n\n{}", p.title, p.text);
            if !p.blockers.is_empty() {
                bail!("can't switch yet:\n  {}", p.blockers.join("\n  "));
            }
            if !yes {
                use std::io::{BufRead, IsTerminal, Write};
                if !std::io::stdin().is_terminal() {
                    bail!("not switched: run again with --yes");
                }
                print!("\nSwitch now? [y/N] ");
                std::io::stdout().flush()?;
                let mut answer = String::new();
                std::io::stdin().lock().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
                    println!("Nothing changed.");
                    return Ok(());
                }
            }
            if ipc::daemon_running().await {
                ipc::request(&Request::SwitchMode { pair: name, on_demand }).await?;
                println!("Switching… you'll get a notification when it's done.");
            } else {
                println!("{}", modeswitch::switch(&db, &pair, on_demand)?);
            }
            Ok(())
        }
        FolderCmd::Reset { name } => {
            if ipc::daemon_running().await {
                bail!("stop the daemon first (driftfoldersync quit)");
            }
            db::Db::open(&paths::data_dir().join("state.db"))?.clear_pair(&name)?;
            println!("Sync state for '{name}' cleared; it will be re-compared on next start.");
            Ok(())
        }
    }
}

/// A file's files-on-demand state ("cloud" or "local"), if it has one.
pub(crate) fn file_state(p: &std::path::Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let name = std::ffi::CString::new(ondemand::STATE_XATTR).ok()?;
    let mut buf = [0u8; 64];
    let n = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// Every file below `paths` (folders are walked).
fn files_below(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(p) = stack.pop() {
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                if let Ok(rd) = std::fs::read_dir(&p) {
                    stack.extend(rd.flatten().map(|e| e.path()));
                }
            }
            Ok(_) => out.push(p),
            Err(e) => eprintln!("{}: {e}", p.display()),
        }
    }
    out.sort();
    out
}

async fn files_cmd(cmd: FilesCmd) -> Result<Option<String>> {
    let abs = |ps: Vec<PathBuf>| -> Result<Vec<PathBuf>> {
        let cwd = std::env::current_dir()?;
        let ps = if ps.is_empty() { vec![cwd.clone()] } else { ps };
        // Absolute, without "." components (paths are matched against mount points).
        Ok(ps.into_iter().map(|p| if p.is_absolute() { p } else { cwd.join(p) }).map(|p| p.components().collect()).collect())
    };
    match cmd {
        FilesCmd::Status { paths } => {
            for p in files_below(&abs(paths)?) {
                let st = file_state(&p).unwrap_or_else(|| "-".into());
                println!("{st:<6} {}", p.display());
            }
            Ok(None)
        }
        FilesCmd::Download { paths } => {
            let todo: Vec<PathBuf> =
                files_below(&abs(paths)?).into_iter().filter(|p| file_state(p).as_deref() == Some("cloud")).collect();
            if todo.is_empty() {
                println!("Everything is already on this computer.");
                return Ok(Some("Everything selected is already on this computer.".into()));
            }
            let total = todo.len();
            let queue = std::sync::Arc::new(std::sync::Mutex::new(todo));
            let failed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let q = queue.clone();
                    let failed = failed.clone();
                    std::thread::spawn(move || loop {
                        let Some(p) = q.lock().unwrap().pop() else { break };
                        // Reading through the mount downloads the file.
                        let r = std::fs::File::open(&p).and_then(|mut f| std::io::copy(&mut f, &mut std::io::sink()));
                        match r {
                            Ok(_) => println!("downloaded {}", p.display()),
                            Err(e) => {
                                eprintln!("{}: {e}", p.display());
                                failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect();
            for w in workers {
                let _ = w.join();
            }
            let failed = failed.load(std::sync::atomic::Ordering::Relaxed);
            if failed > 0 {
                bail!("{failed} of {total} file(s) could not be downloaded");
            }
            Ok(Some(format!("Downloaded {total} file(s); they are now available offline.")))
        }
        FilesCmd::Free { paths } => {
            let paths = abs(paths)?.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let r = ipc::request(&Request::FreeUp { paths }).await?;
            let msg = r.message.unwrap_or_default();
            println!("{msg}");
            Ok(Some(msg))
        }
    }
}
