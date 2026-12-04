//! The "Sharing and ownership" window (`driftfoldersync share <path>`).

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::runtime::Handle;

use crate::drive::DriveClient;
use crate::gui::{ShareRow, ShareWindow, Suggestion};
use crate::sharing::{self, View, ROLES};

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

struct Ctx {
    ui: slint::Weak<ShareWindow>,
    account: String,
    /// Addresses not to suggest: people who already have access, and you.
    exclude: std::cell::RefCell<Vec<String>>,
    rt: Handle,
    drive: Arc<DriveClient>,
    id: String,
    link: std::cell::RefCell<Option<String>>,
    /// The current "anyone"/"domain" permission, to replace or remove.
    general: std::cell::RefCell<Option<String>>,
}

impl Ctx {
    /// Run `op` against Drive, then reload the window; `done` is the
    /// message shown on success.
    fn act<F>(self: &Rc<Self>, done: &'static str, op: F)
    where
        F: std::future::Future<Output = Result<String>> + Send + 'static,
    {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_busy(true);
        ui.set_message(ss(""));
        let (drive, id, w) = (self.drive.clone(), self.id.clone(), self.ui.clone());
        let me = SendRc(self.clone());
        self.rt.spawn(async move {
            let r = op.await;
            let view = sharing::load(&drive, &id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let me = me;
                let Some(ui) = w.upgrade() else { return };
                ui.set_busy(false);
                match r {
                    Ok(extra) => {
                        ui.set_message(ss(if extra.is_empty() { done.to_string() } else { extra }));
                        ui.set_message_error(false);
                    }
                    Err(e) => {
                        ui.set_message(ss(format!("{e:#}")));
                        ui.set_message_error(true);
                    }
                }
                match view {
                    Ok(v) => me.0.show(&v),
                    Err(e) => {
                        ui.set_message(ss(format!("Couldn't load the sharing settings: {e:#}")));
                        ui.set_message_error(true);
                    }
                }
            });
        });
    }

    fn show(&self, v: &View) {
        let Some(ui) = self.ui.upgrade() else { return };
        sharing::remember_view(&self.account, v);
        *self.exclude.borrow_mut() = v
            .people
            .iter()
            .map(|p| p.email_address.to_lowercase())
            .chain(std::iter::once(v.me.to_lowercase()))
            .collect();
        ui.set_item_name(ss(&v.info.name));
        let me = v.me.to_ascii_lowercase();
        let owner_is_me = v.info.owners.iter().any(|o| o.email_address.eq_ignore_ascii_case(&me));
        ui.set_owner_text(ss(match (&v.info.drive_id, v.info.owners.first()) {
            (Some(_), _) => "In a shared drive: it belongs to the organisation, not to one person.".to_string(),
            (None, Some(o)) if owner_is_me => format!("Owned by you ({})", o.email_address),
            (None, Some(o)) => format!("Owned by {} <{}>", o.display_name, o.email_address),
            _ => String::new(),
        }));
        let can_share = v.info.capabilities.as_ref().is_some_and(|c| c.can_share);
        ui.set_can_share(can_share);
        ui.set_domain(ss(&v.domain));
        let rows: Vec<ShareRow> = v
            .people
            .iter()
            .map(|p| {
                let role = ROLES.iter().position(|(r, _)| *r == p.role).map(|i| i as i32).unwrap_or(-1);
                let mine = p.email_address.eq_ignore_ascii_case(&me);
                let mut notes = vec![];
                if mine {
                    notes.push("you");
                }
                if p.inherited() {
                    notes.push("from the folder or shared drive");
                }
                if p.pending_owner {
                    notes.push("asked to become the owner");
                }
                ShareRow {
                    id: ss(&p.id),
                    name: ss(&p.display_name),
                    email: ss(&p.email_address),
                    role,
                    role_label: ss(sharing::role_label(&p.role)),
                    editable: can_share && !p.inherited() && p.role != "owner" && !mine,
                    // Only the owner of a My Drive item can hand it over, and
                    // only to a person (not a group).
                    can_own: owner_is_me
                        && v.info.drive_id.is_none()
                        && p.kind == "user"
                        && p.role != "owner"
                        && !p.pending_owner
                        && !p.inherited(),
                    note: ss(notes.join(", ")),
                }
            })
            .collect();
        ui.set_people(ModelRc::from(Rc::new(VecModel::from(rows))));
        let (mode, role) = match &v.link {
            None => (0, 0),
            Some(p) => (
                if p.kind == "domain" { 1 } else { 2 },
                ROLES.iter().position(|(r, _)| *r == p.role).unwrap_or(0) as i32,
            ),
        };
        ui.set_link_mode(mode);
        ui.set_link_role(role);
        *self.general.borrow_mut() = v.link.as_ref().map(|p| p.id.clone());
        *self.link.borrow_mut() = v.info.web_view_link.clone();
    }
}

struct SendRc(Rc<Ctx>);
// SAFETY: only ever unwrapped on the UI thread (inside invoke_from_event_loop).
unsafe impl Send for SendRc {}

pub fn run(rt: Handle, path: &Path) -> Result<()> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("DRIFTFOLDERSYNC_SNAPSHOT_DIR") {
        return snapshot(std::path::PathBuf::from(dir));
    }
    let target = sharing::resolve(path)?;
    let drive = Arc::new(sharing::client(&target.account)?);
    let ui = ShareWindow::new()?;
    ui.set_item_name(ss(path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    let ctx = Rc::new(Ctx {
        ui: ui.as_weak(),
        account: target.account.clone(),
        exclude: Default::default(),
        rt: rt.clone(),
        drive: drive.clone(),
        id: target.id.clone(),
        link: Default::default(),
        general: Default::default(),
    });
    // Initial load.
    ctx.act("", async { Ok(String::new()) });

    {
        let c = ctx.clone();
        ui.on_add(move |email, role, notify| {
            let (d, id) = (c.drive.clone(), c.id.clone());
            let email = email.trim().to_string();
            let role = ROLES[role.clamp(0, 2) as usize].0;
            if let Some(ui) = c.ui.upgrade() {
                ui.set_new_email(ss(""));
                ui.set_suggestions(ModelRc::default());
            }
            let account = c.account.clone();
            c.act("Shared.", async move {
                d.add_permission(&id, "user", &email, role, notify).await?;
                crate::people::remember(&account, [(email.as_str(), "")]);
                Ok(format!("Shared with {email}."))
            });
        });
    }
    {
        let c = ctx.clone();
        ui.on_email_edited(move |typed| {
            let found = crate::people::suggest(&c.account, &typed, &c.exclude.borrow(), 6);
            let rows: Vec<Suggestion> =
                found.into_iter().map(|k| Suggestion { name: ss(&k.name), email: ss(&k.email) }).collect();
            if let Some(ui) = c.ui.upgrade() {
                ui.set_suggestions(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_pick_suggestion(move |email| {
            if let Some(ui) = w.upgrade() {
                ui.set_new_email(email);
                ui.set_suggestions(ModelRc::default());
            }
        });
    }
    {
        let c = ctx.clone();
        ui.on_set_role(move |perm, role| {
            let (d, id, perm) = (c.drive.clone(), c.id.clone(), perm.to_string());
            let role = ROLES[role.clamp(0, 2) as usize].0;
            c.act("Access changed.", async move {
                d.set_role(&id, &perm, role).await?;
                Ok(String::new())
            });
        });
    }
    {
        let c = ctx.clone();
        ui.on_remove(move |perm| {
            let (d, id, perm) = (c.drive.clone(), c.id.clone(), perm.to_string());
            c.act("Access removed.", async move {
                d.remove_permission(&id, &perm).await?;
                Ok(String::new())
            });
        });
    }
    {
        let c = ctx.clone();
        ui.on_make_owner(move |perm| {
            let (d, id, perm) = (c.drive.clone(), c.id.clone(), perm.to_string());
            c.act("Ownership transferred.", async move {
                Ok(if d.transfer_ownership(&id, &perm).await? {
                    "Ownership transferred; you are now an editor.".into()
                } else {
                    "Google has asked them to accept ownership; until they do, you remain the owner.".into()
                })
            });
        });
    }
    {
        let c = ctx.clone();
        ui.on_set_link(move |mode, role| {
            let (d, id) = (c.drive.clone(), c.id.clone());
            let old = c.general.borrow().clone();
            let domain = c.ui.upgrade().map(|u| u.get_domain().to_string()).unwrap_or_default();
            let role = ROLES[role.clamp(0, 2) as usize].0;
            c.act("General access changed.", async move {
                if let Some(p) = old {
                    d.remove_permission(&id, &p).await?;
                }
                match mode {
                    1 => {
                        d.add_permission(&id, "domain", &domain, role, false).await?;
                    }
                    2 => {
                        d.add_permission(&id, "anyone", "", role, false).await?;
                    }
                    _ => {}
                }
                Ok(String::new())
            });
        });
    }
    {
        let c = ctx.clone();
        ui.on_open_drive(move || {
            if let Some(url) = c.link.borrow().clone() {
                c.rt.spawn(async move {
                    crate::auth::open_url(&url).await;
                });
            }
        });
    }
    {
        let c = ctx.clone();
        ui.on_copy_link(move || {
            let Some(url) = c.link.borrow().clone() else { return };
            let copied = ["wl-copy", "xclip -selection clipboard", "xsel --clipboard --input"].iter().any(|cmd| {
                let mut parts = cmd.split(' ');
                let prog = parts.next().unwrap();
                std::process::Command::new(prog)
                    .args(parts)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .and_then(|mut ch| {
                        use std::io::Write;
                        ch.stdin.take().unwrap().write_all(url.as_bytes())?;
                        ch.wait()
                    })
                    .is_ok_and(|s| s.success())
            });
            if let Some(ui) = c.ui.upgrade() {
                ui.set_message(ss(if copied { "Link copied.".to_string() } else { format!("Link: {url}") }));
                ui.set_message_error(false);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_close_window(move || {
            if let Some(ui) = w.upgrade() {
                let _ = ui.hide();
            }
        });
    }
    ui.run()?;
    Ok(())
}

/// Debug builds: render the window with sample data at two widths
/// (`DRIFTFOLDERSYNC_SNAPSHOT_DIR=… driftfoldersync share x`).
#[cfg(debug_assertions)]
fn snapshot(dir: std::path::PathBuf) -> Result<()> {
    let _ = std::fs::create_dir_all(&dir);
    let ui = ShareWindow::new()?;
    ui.set_item_name(ss("audio-broadcast.mp4"));
    ui.set_owner_text(ss("In a shared drive: it belongs to the organisation, not to one person."));
    let row = |name: &str, email: &str, role: i32, label: &str, editable: bool, note: &str| ShareRow {
        id: ss(email),
        name: ss(name),
        email: ss(email),
        role,
        role_label: ss(label),
        editable,
        can_own: false,
        note: ss(note),
    };
    ui.set_people(ModelRc::from(Rc::new(VecModel::from(vec![
        row("BK Sasha", "sasha@bkconnect.net", -1, "Manager", false, "from the folder or shared drive"),
        row("Simon Blandford", "simon.blandford@bkconnect.net", -1, "Manager", false, "you, from the folder or shared drive"),
        row("Guest Editor", "guest@example.com", 2, "Editor", true, ""),
    ]))));
    ui.set_can_share(true);
    ui.set_domain(ss("bkconnect.net"));
    ui.set_link_mode(2);
    ui.set_link_role(0);
    ui.set_new_email(ss("an"));
    ui.set_suggestions(ModelRc::from(Rc::new(VecModel::from(vec![
        Suggestion { name: ss("Ann Smith"), email: ss("ann.smith@example.com") },
        Suggestion { name: ss(""), email: ss("anne@example.org") },
    ]))));
    let w = ui.as_weak();
    let step = Rc::new(std::cell::Cell::new(0));
    let timer = Box::leak(Box::new(slint::Timer::default()));
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(900), move || {
        let Some(ui) = w.upgrade() else { return };
        let n = step.get();
        if n > 0 {
            if let Ok(buf) = ui.window().take_snapshot() {
                let mut ppm = format!("P6\n{} {}\n255\n", buf.width(), buf.height()).into_bytes();
                for p in buf.as_slice() {
                    ppm.extend_from_slice(&[p.r, p.g, p.b]);
                }
                let _ = std::fs::write(dir.join(format!("share-{n}.ppm")), ppm);
            }
        }
        match n {
            0 => ui.window().set_size(slint::LogicalSize::new(680.0, 600.0)),
            1 => ui.window().set_size(slint::LogicalSize::new(600.0, 600.0)),
            _ => {
                let _ = slint::quit_event_loop();
                return;
            }
        }
        step.set(n + 1);
    });
    ui.run()?;
    Ok(())
}
