//! AppImage self-installation and desktop integration, and the one-off
//! migration of settings from the earlier Flatpak build.
//!
//! An AppImage is a single file. "Installing" moves it to
//! `~/Applications/DriftFolderSync.AppImage` (a stable path, so the menu
//! entry, the login item and self-updates keep working) and writes the menu
//! entry, icon and MIME type into `~/.local/share`. Nothing needs root.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::paths::{self, APP_ID};

const DESKTOP_MAIN: &str = include_str!("../data/io.github.OnepointConsultingLtd.DriftFolderSync.desktop");
const DESKTOP_OPEN: &str = include_str!("../data/io.github.OnepointConsultingLtd.DriftFolderSync.Open.desktop");
const MIME_XML: &str = include_str!("../data/io.github.OnepointConsultingLtd.DriftFolderSync.mime.xml");
const ICON_SVG: &str = include_str!("../data/icons/io.github.OnepointConsultingLtd.DriftFolderSync.svg");

fn data_home() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => paths::home().join(".local/share"),
    }
}

/// Where an installed AppImage lives.
pub fn install_path() -> PathBuf {
    paths::home().join("Applications").join("DriftFolderSync.AppImage")
}

fn apps_dir() -> PathBuf {
    data_home().join("applications")
}
fn main_desktop() -> PathBuf {
    apps_dir().join(format!("{APP_ID}.desktop"))
}
fn open_desktop() -> PathBuf {
    apps_dir().join(format!("{APP_ID}.Open.desktop"))
}
fn icon_file() -> PathBuf {
    data_home().join("icons/hicolor/scalable/apps").join(format!("{APP_ID}.svg"))
}
fn mime_file() -> PathBuf {
    data_home().join("mime/packages").join(format!("{APP_ID}.xml"))
}
fn bin_link() -> PathBuf {
    paths::home().join(".local/bin/driftfoldersync")
}
fn declined_marker() -> PathBuf {
    paths::config_dir().join("appimage-install-declined")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Integration {
    /// Not running from an AppImage (from source, or a distribution package).
    NotAppImage,
    /// Installed at the standard location with our menu entry.
    Installed,
    /// Another tool (Gear Lever, AppImageLauncher, …) manages this AppImage.
    Managed,
    /// Running from somewhere else; the user may be offered to install.
    Elsewhere { path: PathBuf, declined: bool },
}

pub fn integration() -> Integration {
    let Some(me) = paths::appimage() else { return Integration::NotAppImage };
    if me == install_path() && main_desktop().exists() {
        return Integration::Installed;
    }
    if managed_elsewhere(&me) || appimage_manager_present() {
        return Integration::Managed;
    }
    Integration::Elsewhere { path: me, declined: declined_marker().exists() }
}

/// True if some other menu entry (written by an AppImage manager) already
/// launches this file.
fn managed_elsewhere(me: &Path) -> bool {
    let me = me.to_string_lossy();
    let Ok(rd) = std::fs::read_dir(apps_dir()) else { return false };
    rd.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.ends_with(".desktop")
            && !name.starts_with(APP_ID)
            && std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(me.as_ref()))
    })
}

/// AppImageLauncher integrates AppImages itself (and watches
/// ~/Applications), so ours would only duplicate its menu entries.
fn appimage_manager_present() -> bool {
    std::env::var_os("DRIFTFOLDERSYNC_IGNORE_APPIMAGELAUNCHER").is_none()
        && ["/usr/bin/appimagelauncherd", "/usr/bin/AppImageLauncher", "/opt/appimagelauncher.AppDir"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// Keep `~/.local/bin/driftfoldersync` pointing at the running AppImage,
/// however it was installed (by us, AppImageLauncher, Gear Lever, …).
/// Never replaces anything that isn't a link to a DriftFolderSync AppImage.
pub fn ensure_command_link() {
    if let Some(me) = paths::appimage() {
        if link_command(&bin_link(), &me) {
            info!("command-line link {} → {}", bin_link().display(), me.display());
        }
    }
}

/// Make sure our icon is in the user's icon theme under the app ID, which
/// the tray, notifications and menu entries refer to. AppImageLauncher, for
/// example, installs it under a different name.
pub fn ensure_icon() {
    let path = icon_file();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(ICON_SVG) {
        if std::fs::create_dir_all(path.parent().unwrap()).is_ok() && std::fs::write(&path, ICON_SVG).is_ok() {
            info!("installed the app icon at {}", path.display());
        }
    }
}

/// Versions up to 0.1.13 wrote a quoted TryExec, which hides the menu entry.
/// Rewrite such an entry; any other is left as it is.
pub fn repair_menu_entry() {
    let Some(me) = paths::appimage() else { return };
    let path = main_desktop();
    if me == install_path() && std::fs::read_to_string(&path).is_ok_and(|t| has_quoted_try_exec(&t)) {
        if std::fs::write(&path, with_exec(DESKTOP_MAIN, &me)).is_ok() {
            refresh_caches();
            info!("repaired the menu entry {}", path.display());
        }
    }
}

fn has_quoted_try_exec(entry: &str) -> bool {
    entry.lines().any(|l| l.starts_with("TryExec=\""))
}

/// Make the cloud document types (.gdoc, .gslides, …) known to the desktop
/// and open them with DriftFolderSync, which opens them in the browser.
/// Installs made by AppImageLauncher never run our own installer, so this
/// runs on every start. The default is set only if nothing else is set.
pub fn ensure_file_types() {
    let Some(me) = paths::appimage() else { return };
    let mut changed = false;
    for (path, text) in [(open_desktop(), with_exec(DESKTOP_OPEN, &me)), (mime_file(), MIME_XML.to_string())] {
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            if std::fs::create_dir_all(path.parent().unwrap()).is_ok() && std::fs::write(&path, &text).is_ok() {
                changed = true;
            }
        }
    }
    if changed {
        refresh_caches();
        info!("registered the cloud document file types");
    }
    let mime = "application/x-driftfoldersync-link";
    let desktop = format!("{APP_ID}.Open.desktop");
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => paths::home().join(".config"),
    };
    let _ = std::fs::create_dir_all(&config); // xdg-mime writes its settings here
    // Only our own entry counts: `xdg-mime query` would report the default
    // for JSON (the type is a kind of JSON) and wrongly count it as set.
    let list = config.join("mimeapps.list");
    let set = std::fs::read_to_string(&list).is_ok_and(|t| t.lines().any(|l| l.starts_with(&format!("{mime}="))));
    if !set {
        let _ = std::process::Command::new("xdg-mime").args(["default", &desktop, mime]).status();
        info!("set DriftFolderSync as the program for cloud documents");
    }
}

/// Point `link` at `me` unless something else owns that name. True if changed.
fn link_command(link: &Path, me: &Path) -> bool {
    match std::fs::read_link(link) {
        Ok(t) if t == me => return false,
        Ok(t) if t.to_string_lossy().contains("DriftFolderSync") => {
            let _ = std::fs::remove_file(link);
        }
        Ok(_) => return false,
        Err(_) if link.symlink_metadata().is_ok() => return false,
        Err(_) => {}
    }
    std::fs::create_dir_all(link.parent().unwrap()).is_ok() && std::os::unix::fs::symlink(me, link).is_ok()
}

pub fn decline() -> Result<()> {
    std::fs::create_dir_all(paths::config_dir())?;
    std::fs::write(declined_marker(), b"")?;
    Ok(())
}

/// Quote a path for a desktop entry's Exec key.
fn exec_quote(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::from("\"");
    for c in s.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    // Desktop entries also treat '%' specially.
    out.replace('%', "%%")
}

/// Escape a path for a plain string key such as TryExec. Unlike Exec it is
/// not quoted: quotes would be taken as part of the file name, and the
/// desktop would hide the entry because no such program exists.
fn string_value(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\")
}

fn with_exec(template: &str, exe: &Path) -> String {
    let mut out = String::new();
    for line in template.lines() {
        if let Some(rest) = line.strip_prefix("Exec=driftfoldersync") {
            out.push_str(&format!("Exec={}{rest}\nTryExec={}\n", exec_quote(exe), string_value(exe)));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Move the running AppImage to the standard location and integrate it.
pub fn install() -> Result<PathBuf> {
    let me = paths::appimage().context("not running from an AppImage")?;
    if appimage_manager_present() {
        bail!("AppImageLauncher is installed and manages your AppImages; use its \"Integrate and run\" instead");
    }
    let target = install_path();
    if me != target {
        std::fs::create_dir_all(target.parent().unwrap())?;
        match std::fs::rename(&me, &target) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                let tmp = target.with_extension("AppImage.part");
                std::fs::copy(&me, &tmp)?;
                std::fs::rename(&tmp, &target)?;
                let _ = std::fs::remove_file(&me);
            }
            Err(e) => return Err(e).with_context(|| format!("moving {} to {}", me.display(), target.display())),
        }
        paths::set_appimage(target.clone());
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
    integrate(&target)?;
    let _ = std::fs::remove_file(declined_marker());
    info!("installed to {}", target.display());
    Ok(target)
}

/// Write the menu entries, icon, MIME type and `~/.local/bin` link for `exe`.
pub fn integrate(exe: &Path) -> Result<()> {
    for (path, text) in [
        (main_desktop(), with_exec(DESKTOP_MAIN, exe)),
        (open_desktop(), with_exec(DESKTOP_OPEN, exe)),
        (icon_file(), ICON_SVG.to_string()),
        (mime_file(), MIME_XML.to_string()),
    ] {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, text)?;
    }
    // The first run linked the command to the file as downloaded, which
    // installing has just moved.
    link_command(&bin_link(), exe);
    // Point an existing login item at the new location.
    if crate::autostart::is_enabled() {
        let _ = crate::autostart::write_entry(exe);
    }
    refresh_caches();
    Ok(())
}

fn refresh_caches() {
    let run = |cmd: &str, arg: PathBuf| {
        let _ = std::process::Command::new(cmd)
            .arg(arg)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    };
    run("update-mime-database", data_home().join("mime"));
    run("update-desktop-database", apps_dir());
    let _ = std::process::Command::new("kbuildsycoca6")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Remove the menu entries, login item, link and (if installed) the
/// AppImage itself. Settings and sync state are kept unless `purge`.
pub fn uninstall(purge: bool) -> Result<()> {
    for p in [main_desktop(), open_desktop(), icon_file(), mime_file()] {
        let _ = std::fs::remove_file(p);
    }
    let link = bin_link();
    if std::fs::read_link(&link).is_ok_and(|t| t.ends_with("DriftFolderSync.AppImage") || Some(&t) == paths::appimage().as_ref()) {
        let _ = std::fs::remove_file(&link);
    }
    crate::autostart::remove_entry();
    let _ = std::fs::remove_file(install_path());
    if purge {
        let _ = std::fs::remove_dir_all(paths::config_dir());
        let _ = std::fs::remove_dir_all(paths::data_dir());
    }
    refresh_caches();
    Ok(())
}

// ------------------------------------------------------------------ Flatpak migration

fn flatpak_root() -> PathBuf {
    paths::home().join(".var/app").join(APP_ID)
}

fn flatpak_running() -> bool {
    std::process::Command::new("flatpak")
        .args(["ps", "--columns=application"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == APP_ID))
}

#[derive(Debug, PartialEq)]
pub enum Migration {
    NotNeeded,
    Done,
    /// The Flatpak version is still running; it must be quit first.
    FlatpakRunning,
}

fn migrated_marker() -> PathBuf {
    paths::config_dir().join("migrated-from-flatpak")
}

/// True once after a migration, for the window to explain what happened.
pub fn take_migration_notice() -> bool {
    let m = migrated_marker();
    let shown = m.with_extension("shown");
    if m.exists() && !shown.exists() {
        let _ = std::fs::write(&shown, b"");
        return true;
    }
    false
}

/// Copy the settings and sync state of the Flatpak build, if this
/// installation has none yet. Sign-in tokens can't be carried over (they
/// were in the sandbox's own keyring): each account signs in again.
pub fn migrate_from_flatpak() -> Result<Migration> {
    if paths::in_flatpak() || std::env::var_os("DRIFTFOLDERSYNC_CONFIG_DIR").is_some() {
        return Ok(Migration::NotNeeded);
    }
    let old_cfg = flatpak_root().join("config/driftfoldersync/config.toml");
    let new_cfg = crate::config::Config::path();
    if new_cfg.exists() || !old_cfg.exists() {
        return Ok(Migration::NotNeeded);
    }
    if flatpak_running() {
        return Ok(Migration::FlatpakRunning);
    }
    std::fs::create_dir_all(new_cfg.parent().unwrap())?;
    let old_db = flatpak_root().join("data/driftfoldersync/state.db");
    let new_db = paths::data_dir().join("state.db");
    if old_db.exists() && !new_db.exists() {
        std::fs::create_dir_all(paths::data_dir())?;
        // A consistent copy, including anything still in the WAL.
        let conn = rusqlite::Connection::open_with_flags(&old_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.execute("VACUUM INTO ?1", [new_db.to_string_lossy()])
            .with_context(|| format!("copying {}", old_db.display()))?;
    }
    let tmp = new_cfg.with_extension("tmp");
    std::fs::copy(&old_cfg, &tmp)?;
    std::fs::rename(&tmp, &new_cfg)?;
    std::fs::write(migrated_marker(), b"")?;
    // The Flatpak's login item has the same file name as ours.
    if crate::autostart::points_at_flatpak() {
        crate::autostart::remove_entry();
        if crate::config::Config::load().is_ok_and(|c| c.general.start_at_login) {
            if let Ok(exe) = paths::self_exe() {
                let _ = crate::autostart::write_entry(&exe);
            }
        }
    }
    info!("settings and sync state copied from the Flatpak version");
    Ok(Migration::Done)
}

/// Run the migration at start-up; refuse to run alongside the Flatpak.
pub fn startup_migration() -> Result<()> {
    match migrate_from_flatpak() {
        Ok(Migration::FlatpakRunning) => bail!(
            "the Flatpak version of DriftFolderSync is still running. Quit it (tray icon → Quit), \
             then start this version again; your settings will be carried over"
        ),
        Ok(_) => Ok(()),
        Err(e) => {
            warn!("could not copy settings from the Flatpak version: {e:#}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_link_follows_the_appimage_but_respects_others() {
        let d = tempfile::tempdir().unwrap();
        let link = d.path().join("bin/driftfoldersync");
        let v1 = d.path().join("DriftFolderSync-v0.1.3_abc.AppImage");
        let v2 = d.path().join("DriftFolderSync-v0.1.4_def.AppImage");
        let installed = d.path().join("Applications/DriftFolderSync.AppImage");
        assert!(link_command(&link, &v1));
        assert_eq!(std::fs::read_link(&link).unwrap(), v1);
        assert!(!link_command(&link, &v1), "already right");
        assert!(link_command(&link, &v2), "an old DriftFolderSync link is updated");
        assert_eq!(std::fs::read_link(&link).unwrap(), v2);
        assert!(link_command(&link, &installed), "a dangling link to the download follows the install");
        assert_eq!(std::fs::read_link(&link).unwrap(), installed);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/usr/bin/something-else", &link).unwrap();
        assert!(!link_command(&link, &v1), "someone else's link is left alone");
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "#!/bin/sh\n").unwrap();
        assert!(!link_command(&link, &v1), "a real file is left alone");
    }

    #[test]
    fn exec_lines_point_at_the_appimage() {
        let t = with_exec(DESKTOP_OPEN, Path::new("/home/a b/Applications/DriftFolderSync.AppImage"));
        assert!(t.contains("Exec=\"/home/a b/Applications/DriftFolderSync.AppImage\" open %f\n"), "{t}");
        assert!(t.contains("\nTryExec=/home/a b/Applications/DriftFolderSync.AppImage\n"), "TryExec must not be quoted: {t}");
        assert!(!has_quoted_try_exec(&t));
        assert!(has_quoted_try_exec("[Desktop Entry]\nTryExec=\"/x/DriftFolderSync.AppImage\"\n"));
        assert_eq!(exec_quote(Path::new("/x/100%")), "\"/x/100%%\"");
    }
}
