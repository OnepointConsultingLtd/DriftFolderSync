//! The background service: runs every sync pair, the control socket and the tray.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::auth::TokenProvider;
use crate::config::{self, Config};
use crate::db::Db;
use crate::drive::DriveClient;
use crate::engine::{self, Command, Env};
use crate::ipc::{self, Request, Response};
use crate::limiter::{Bandwidth, TokenBucket};
use crate::notify::Notifier;
use crate::paths;
use crate::status::StatusHub;

pub fn http_client(cfg: &Config) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(concat!("DriftFolderSync/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .pool_idle_timeout(Duration::from_secs(90));
    if !cfg.general.proxy.trim().is_empty() {
        b = b.proxy(reqwest::Proxy::all(cfg.general.proxy.trim())?);
    }
    Ok(b.build()?)
}

struct Running {
    tx: mpsc::UnboundedSender<Command>,
    interrupt: Arc<Notify>,
    handle: JoinHandle<()>,
    group: String,
}

/// How to reach a running folder: its commands and its interrupt.
#[derive(Clone)]
pub struct PairHandle {
    tx: mpsc::UnboundedSender<Command>,
    interrupt: Arc<Notify>,
    /// The Overview group this part belongs to (its own name if none).
    group: String,
}

impl PairHandle {
    /// True if a command for `target` (a folder, a part, or a group) is for this part.
    fn is(&self, name: &str, target: &str) -> bool {
        name == target || crate::scopes::belongs_to(name, target) || self.group == target
    }
}

/// Shared control surface used by the IPC server and the tray.
#[derive(Clone)]
pub struct Controller {
    pairs: Arc<Mutex<HashMap<String, PairHandle>>>,
    pub status: StatusHub,
    pub quit: Arc<Notify>,
    pub reload: Arc<Notify>,
    /// Folders to switch between full copy and on demand (name, on_demand).
    pub switches: Arc<Mutex<Vec<(String, bool)>>>,
    pub switch: Arc<Notify>,
    pub rt: tokio::runtime::Handle,
}

impl Controller {
    fn send(&self, pair: Option<&str>, mk: impl Fn() -> Command) -> Result<()> {
        let m = self.pairs.lock().unwrap();
        match pair {
            Some(p) => {
                let mut found = false;
                for (n, h) in m.iter() {
                    if h.is(n, p) {
                        let _ = h.tx.send(mk());
                        found = true;
                    }
                }
                if !found {
                    bail!("no sync folder named '{p}'");
                }
            }
            None => {
                for h in m.values() {
                    let _ = h.tx.send(mk());
                }
            }
        }
        Ok(())
    }

    /// Pause or resume, and remember it in the settings so that it still
    /// applies after a restart.
    pub fn pause(&self, pair: Option<&str>, paused: bool) -> Result<()> {
        self.send(pair, || Command::Pause(paused))?;
        if paused {
            // Act now, even in the middle of a long sync pass.
            let m = self.pairs.lock().unwrap();
            for (n, h) in m.iter() {
                if pair.is_none_or(|p| h.is(n, p)) {
                    h.interrupt.notify_waiters();
                }
            }
        }
        // Pausing one part (or a group of shared drives) lasts until the
        // service restarts; pausing a folder or everything is remembered.
        if pair.is_some_and(|p| p.contains(crate::scopes::SEP)) {
            return Ok(());
        }
        let mut names: Vec<String> = match pair {
            Some(p) => vec![p.to_string()],
            None => self.pairs.lock().unwrap().keys().map(|n| crate::scopes::parent_name(n).to_string()).collect(),
        };
        names.sort();
        names.dedup();
        for n in names {
            if let Err(e) = config::set_pair_key(&n, "paused", paused.into()) {
                warn!(pair = %n, "could not save the paused state: {e:#}");
            }
        }
        Ok(())
    }

    pub fn sync_now(&self, pair: Option<&str>) -> Result<()> {
        self.send(pair, || Command::SyncNow)
    }

    pub fn confirm_deletes(&self, pair: &str) -> Result<()> {
        self.send(Some(pair), || Command::ConfirmDeletes)
    }

    pub fn set_interval(&self, pair: &str, interval: &str) -> Result<()> {
        config::parse_interval(interval)?;
        config::set_pair_key(pair, "sync_interval", interval.into())?;
        let iv = interval.to_string();
        self.send(Some(pair), || Command::SetInterval(iv.clone()))
    }

    pub fn handle(&self, req: Request) -> Response {
        let r = match req {
            Request::Status => {
                return Response { ok: true, status: Some(self.status.snapshot()), ..Default::default() }
            }
            Request::Pause { pair } => self.pause(pair.as_deref(), true),
            Request::Resume { pair } => self.pause(pair.as_deref(), false),
            Request::SyncNow { pair } => self.sync_now(pair.as_deref()),
            Request::ConfirmDeletes { pair } => self.confirm_deletes(&pair),
            Request::SetInterval { pair, interval } => self.set_interval(&pair, &interval),
            Request::Reload => {
                self.reload.notify_one();
                Ok(())
            }
            Request::Quit => {
                self.quit.notify_one();
                Ok(())
            }
            Request::SwitchMode { pair, on_demand } => {
                let known = self.pairs.lock().unwrap().keys().any(|n| crate::scopes::belongs_to(n, &pair));
                if !known {
                    return Response::err(format!("no sync folder named '{pair}'"));
                }
                self.switches.lock().unwrap().push((pair, on_demand));
                self.switch.notify_one();
                Ok(())
            }
            Request::FreeUp { paths } => {
                let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
                return match crate::ondemand::free_up(&paths) {
                    Ok((n, bytes)) => Response {
                        ok: true,
                        message: Some(format!("Freed {} ({n} file(s)).", crate::util::human_bytes(bytes))),
                        ..Default::default()
                    },
                    Err(e) => Response::err(format!("{e:#}")),
                };
            }
        };
        match r {
            Ok(()) => Response::ok(),
            Err(e) => Response::err(format!("{e:#}")),
        }
    }
}

/// Start the configured folders (all, or only those named in `only`).
/// Returns what started and the names of folders that couldn't start yet
/// (their shared drives couldn't be listed), to be retried.
async fn start_pairs(
    cfg: &Config,
    http: &reqwest::Client,
    db: &Arc<Db>,
    status: &StatusHub,
    bandwidth: &Bandwidth,
    only: Option<&[String]>,
) -> (HashMap<String, Running>, Vec<String>) {
    let notifier = Notifier::new(cfg.general.notifications);
    let mut clients: HashMap<String, Arc<DriveClient>> = HashMap::new();
    let mut out = HashMap::new();
    let mut failed = vec![];
    if only.is_none() {
        // Everything running has been stopped; anything left is stale
        // (e.g. an earlier "can't list the shared drives yet").
        for st in status.snapshot() {
            status.remove(&st.name);
        }
    }
    for configured in &cfg.pairs {
        if only.is_some_and(|o| !o.contains(&configured.name)) {
            continue;
        }
        let Some(acct) = cfg.account(&configured.account) else { continue };
        let drive = clients
            .entry(acct.name.clone())
            .or_insert_with(|| {
                let tokens = Arc::new(TokenProvider::new(acct.clone(), http.clone()));
                let bucket = TokenBucket::new(acct.requests_per_second, acct.request_burst as f64);
                Arc::new(DriveClient::new(http.clone(), tokens, bucket, bandwidth.clone()))
            })
            .clone();
        // Folders covering several drives run as one part per drive.
        let parts = match crate::scopes::expand(configured, &drive).await {
            Ok(p) => p,
            Err(e) => {
                warn!(pair = %configured.name, "can't list the shared drives yet: {e:#}");
                status.update(&configured.name, |s| {
                    s.account = configured.account.clone();
                    s.local = configured.local.display().to_string();
                    s.state = crate::status::State::Error;
                    s.message = format!("Can't list the shared drives yet (will retry): {e:#}");
                });
                failed.push(configured.name.clone());
                continue;
            }
        };
        // Its parts report for themselves from now on.
        status.remove(&configured.name);
        for pair in parts {
            let (tx, rx) = mpsc::unbounded_channel();
            let interrupt = Arc::new(Notify::new());
            let env = Env {
                cfg: pair.clone(),
                email: acct.email.clone(),
                drive: drive.clone(),
                db: db.clone(),
                status: status.clone(),
                notifier: notifier.clone(),
                max_transfers: cfg.general.max_concurrent_transfers,
                interrupt: interrupt.clone(),
            };
            info!(pair = %pair.name, local = %pair.local.display(), remote = %pair.remote, "starting");
            let handle = if pair.files_on_demand {
                tokio::spawn(crate::ondemand::run(env, rx))
            } else {
                tokio::spawn(engine::run(env, rx))
            };
            let group = crate::scopes::group_of(&pair).unwrap_or_else(|| pair.name.clone());
            out.insert(pair.name.clone(), Running { tx, interrupt, handle, group });
        }
    }
    (out, failed)
}

/// When to retry folders that couldn't start: soon at first (usually the
/// keyring just after logging in), then less often, up to every 10 minutes.
fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs((30u64 << attempt.min(5)).min(600))
}

/// Names of the parts the configured folders would run as now (to notice
/// shared drives being added or removed).
async fn expected_parts(cfg: &Config, http: &reqwest::Client, bandwidth: &Bandwidth) -> Option<Vec<String>> {
    let mut names = vec![];
    for p in &cfg.pairs {
        if matches!(p.scope, crate::config::Scope::Folder | crate::config::Scope::SharedWithMe) {
            names.push(p.name.clone());
            continue;
        }
        let acct = cfg.account(&p.account)?;
        let tokens = Arc::new(TokenProvider::new(acct.clone(), http.clone()));
        let bucket = TokenBucket::new(acct.requests_per_second, acct.request_burst as f64);
        let drive = DriveClient::new(http.clone(), tokens, bucket, bandwidth.clone());
        names.extend(crate::scopes::expand(p, &drive).await.ok()?.into_iter().map(|p| p.name));
    }
    names.sort();
    Some(names)
}

async fn stop_pairs(running: HashMap<String, Running>, status: &StatusHub) {
    for (name, r) in running {
        let _ = r.tx.send(Command::Shutdown);
        r.interrupt.notify_waiters();
        match tokio::time::timeout(Duration::from_secs(20), r.handle).await {
            Ok(_) => {}
            Err(_) => warn!(pair = %name, "did not stop in time"),
        }
        status.remove(&name);
    }
}

pub async fn run(no_tray: bool) -> Result<()> {
    crate::util::limit_memory_pools();
    if ipc::daemon_running().await {
        // Launched again (e.g. from the app menu): just trigger a sync.
        let _ = ipc::request(&Request::SyncNow { pair: None }).await;
        println!("DriftFolderSync is already running.");
        return Ok(());
    }
    let mut cfg = Config::load()?;
    crate::util::lower_priority(cfg.general.nice);
    if cfg.pairs.is_empty() {
        warn!("no sync folders configured yet — see `driftfoldersync folder add --help`");
    }

    let db = Arc::new(Db::open(&paths::data_dir().join("state.db"))?);
    let status = StatusHub::new();
    let bandwidth = Bandwidth::new(cfg.general.max_upload_kibps, cfg.general.max_download_kibps);
    let mut http = http_client(&cfg)?;
    let (mut running, mut failed) = start_pairs(&cfg, &http, &db, &status, &bandwidth, None).await;
    let mut attempt = 0u32;
    let mut retry_at = tokio::time::Instant::now() + retry_delay(attempt);

    let ctl = Controller {
        pairs: Arc::new(Mutex::new(running.iter().map(|(k, v)| (k.clone(), PairHandle { tx: v.tx.clone(), interrupt: v.interrupt.clone(), group: v.group.clone() })).collect())),
        status: status.clone(),
        quit: Arc::new(Notify::new()),
        reload: Arc::new(Notify::new()),
        switches: Arc::new(Mutex::new(Vec::new())),
        switch: Arc::new(Notify::new()),
        rt: tokio::runtime::Handle::current(),
    };

    let listener = ipc::bind()?;
    let c2 = ctl.clone();
    tokio::spawn(ipc::serve(listener, move |req| {
        let c = c2.clone();
        async move { c.handle(req) }
    }));

    let _tray = if cfg.general.tray && !no_tray {
        match crate::tray::spawn(ctl.clone()).await {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("system tray unavailable: {e:#}");
                None
            }
        }
    } else {
        None
    };

    // Daily update check (AppImage only); the window does the updating.
    let notify_updates = cfg.general.notifications;
    tokio::spawn(async move {
        let mut announced = String::new();
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if crate::update::due() {
                match crate::update::check().await {
                    Ok(Some(rel)) if rel.version != announced => {
                        info!("DriftFolderSync {} is available", rel.version);
                        crate::notify::Notifier::new(notify_updates).send(
                            "DriftFolderSync update available",
                            &format!("Version {} is available. Open DriftFolderSync → About to update.", rel.version),
                        );
                        announced = rel.version;
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!("update check failed: {e:#}"),
                }
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });

    // Shared drives come and go: check every 10 minutes.
    let mut drives_check = tokio::time::interval(Duration::from_secs(600));
    drives_check.tick().await;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    info!("DriftFolderSync {} running with {} sync folder(s)", env!("CARGO_PKG_VERSION"), running.len());
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = sigterm.recv() => break,
            _ = ctl.quit.notified() => break,
            _ = sighup.recv() => ctl.reload.notify_one(),
            _ = tokio::time::sleep_until(retry_at), if !failed.is_empty() => {
                info!("retrying {} folder(s) that couldn't start", failed.len());
                let (more, still) = start_pairs(&cfg, &http, &db, &status, &bandwidth, Some(&failed)).await;
                running.extend(more);
                *ctl.pairs.lock().unwrap() = running.iter().map(|(k, v)| (k.clone(), PairHandle { tx: v.tx.clone(), interrupt: v.interrupt.clone(), group: v.group.clone() })).collect();
                failed = still;
                attempt += 1;
                retry_at = tokio::time::Instant::now() + retry_delay(attempt);
            }
            _ = drives_check.tick() => {
                if cfg.pairs.iter().any(|p| p.normalized().shared_drives) {
                    if let Some(want) = expected_parts(&cfg, &http, &bandwidth).await {
                        let mut have: Vec<String> = running.keys().cloned().collect();
                        have.sort();
                        if want != have {
                            info!("shared drives changed; reloading");
                            ctl.reload.notify_one();
                        }
                    }
                }
            }
            _ = ctl.switch.notified() => {
                let jobs = std::mem::take(&mut *ctl.switches.lock().unwrap());
                info!("switching {} folder(s); pausing syncing meanwhile", jobs.len());
                stop_pairs(std::mem::take(&mut running), &status).await;
                let notifier = crate::notify::Notifier::new(true);
                for (name, on_demand) in jobs {
                    // Only a folder's My Drive part can switch; the setting is the folder's.
                    let Some(target) = cfg.pair(&name).and_then(crate::scopes::switch_target) else {
                        notifier.send("DriftFolderSync: couldn't switch the folder", &format!("{name} has no My Drive to switch"));
                        continue;
                    };
                    let db2 = db.clone();
                    let r = tokio::task::spawn_blocking(move || crate::modeswitch::switch(&db2, &target, on_demand)).await;
                    match r {
                        Ok(Ok(msg)) => notifier.send("DriftFolderSync: folder switched", &msg),
                        Ok(Err(e)) => notifier.send("DriftFolderSync: couldn't switch the folder", &format!("{name}: {e:#}")),
                        Err(e) => error!("switching '{name}' crashed: {e}"),
                    }
                }
                if let Ok(new) = Config::load() {
                    cfg = new;
                }
                http = http_client(&cfg)?;
                (running, failed) = start_pairs(&cfg, &http, &db, &status, &bandwidth, None).await;
                attempt = 0;
                retry_at = tokio::time::Instant::now() + retry_delay(attempt);
                *ctl.pairs.lock().unwrap() = running.iter().map(|(k, v)| (k.clone(), PairHandle { tx: v.tx.clone(), interrupt: v.interrupt.clone(), group: v.group.clone() })).collect();
            }
            _ = ctl.reload.notified() => {
                match Config::load() {
                    Ok(new) => {
                        info!("reloading configuration");
                        stop_pairs(std::mem::take(&mut running), &status).await;
                        cfg = new;
                        bandwidth.update(cfg.general.max_upload_kibps, cfg.general.max_download_kibps).await;
                        http = http_client(&cfg)?;
                        (running, failed) = start_pairs(&cfg, &http, &db, &status, &bandwidth, None).await;
                        attempt = 0;
                        retry_at = tokio::time::Instant::now() + retry_delay(attempt);
                        *ctl.pairs.lock().unwrap() =
                            running.iter().map(|(k, v)| (k.clone(), PairHandle { tx: v.tx.clone(), interrupt: v.interrupt.clone(), group: v.group.clone() })).collect();
                    }
                    Err(e) => error!("not reloading, configuration is invalid: {e:#}"),
                }
            }
        }
    }
    info!("shutting down");
    stop_pairs(running, &status).await;
    let _ = std::fs::remove_file(paths::socket_path());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::fake;

    #[test]
    fn retries_soon_then_less_often() {
        assert_eq!(retry_delay(0), Duration::from_secs(30));
        assert_eq!(retry_delay(1), Duration::from_secs(60));
        assert_eq!(retry_delay(9), Duration::from_secs(600));
    }

    /// A folder whose shared drives can't be listed at start-up (e.g. the
    /// keyring isn't ready) is reported, retried on its own, and its error
    /// card goes once it starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn folder_that_cannot_start_is_retried_and_its_error_cleared() {
        let _ = fake();
        let tag = format!("retry-{}", std::process::id());
        {
            let mut s = fake().state.lock().unwrap();
            let id = s.add("nowhere", &format!("Drive {tag}"), crate::drive::FOLDER_MIME, b"", None);
            s.drives.push((id, format!("Drive {tag}")));
        }
        let dir = tempfile::tempdir().unwrap();
        let mut pair = crate::accounts::new_pair(&tag, &tag, dir.path(), "/").unwrap();
        pair.scope = crate::config::Scope::SharedDrives;
        let cfg = Config {
            accounts: vec![crate::config::Account {
                name: tag.clone(),
                email: String::new(),
                client_id: "x".into(),
                client_secret: String::new(),
                requests_per_second: 0.0,
                request_burst: 1,
            }],
            pairs: vec![pair],
            ..Default::default()
        };
        let db = Arc::new(Db::open(&dir.path().join("state.db")).unwrap());
        let status = StatusHub::new();
        let bw = Bandwidth::new(0, 0);
        let http = reqwest::Client::new();
        let card = |s: &StatusHub| s.snapshot().into_iter().find(|p| p.name == tag);

        // No sign-in yet: nothing starts, the folder shows an error.
        let (running, failed) = start_pairs(&cfg, &http, &db, &status, &bw, None).await;
        assert!(running.is_empty());
        assert_eq!(failed, [tag.clone()]);
        assert!(card(&status).unwrap().message.contains("Can't list the shared drives yet"));

        // The sign-in turns up: the retry starts it and the error card goes.
        crate::secrets::store(&tag, "refresh").await.unwrap();
        let (running, failed) = start_pairs(&cfg, &http, &db, &status, &bw, Some(&failed)).await;
        assert!(failed.is_empty());
        assert!(!running.is_empty(), "the fake Drive has shared drives");
        assert!(card(&status).is_none(), "stale error card cleared");
        stop_pairs(running, &status).await;

        // A full start clears any other leftover card.
        status.update("ghost", |s| s.message = "old".into());
        let (running, _) = start_pairs(&cfg, &http, &db, &status, &bw, None).await;
        assert!(status.snapshot().iter().all(|p| p.name != "ghost"));
        stop_pairs(running, &status).await;
        crate::secrets::delete(&tag).await.unwrap();
    }
}
