//! File-manager integration for files-on-demand folders: cloud/downloaded
//! icons on files and "Download now" / "Free up space" actions, for
//! Dolphin, Nautilus and Nemo. Everything goes into the home folder; no root.
//!
//! - Dolphin: an overlay-icon plugin (compiled, shipped in the AppImage) in
//!   `~/.local/lib/qt6/plugins`, made visible to Plasma by a login script
//!   that extends `QT_PLUGIN_PATH` (so it takes effect after logging in
//!   again), plus a service menu for the actions.
//! - Nautilus / Nemo: a Python extension each (needs the distribution's
//!   `python3-nautilus` / `nemo-python`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::info;

use crate::paths;

const EXTENSION: &str = include_str!("../packaging/integration/fm-extension.py");
const SERVICE_MENU: &str = include_str!("../packaging/integration/dolphin-servicemenu.desktop");
const EMBLEM_CLOUD: &str = include_str!("../packaging/integration/emblems/driftfoldersync-cloud.svg");
const EMBLEM_LOCAL: &str = include_str!("../packaging/integration/emblems/driftfoldersync-local.svg");
const EMBLEM_SYNCING: &str = include_str!("../packaging/integration/emblems/driftfoldersync-syncing.svg");
const PLUGIN_NAME: &str = "driftfoldersync-overlay.so";

fn home() -> PathBuf {
    paths::home()
}
fn data_home() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".local/share"),
    }
}
fn config_home() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".config"),
    }
}

fn plugin_root() -> PathBuf {
    home().join(".local/lib/qt6/plugins")
}
fn plugin_file() -> PathBuf {
    plugin_root().join("kf6/overlayicon").join(PLUGIN_NAME)
}
fn plasma_env_script() -> PathBuf {
    config_home().join("plasma-workspace/env/driftfoldersync-plugins.sh")
}
fn service_menu() -> PathBuf {
    data_home().join("kio/servicemenus/driftfoldersync.desktop")
}
fn nautilus_ext() -> PathBuf {
    data_home().join("nautilus-python/extensions/driftfoldersync.py")
}
fn nemo_ext() -> PathBuf {
    data_home().join("nemo-python/extensions/driftfoldersync.py")
}
fn emblem(name: &str) -> PathBuf {
    data_home().join("icons/hicolor/scalable/emblems").join(format!("{name}.svg"))
}
fn marker() -> PathBuf {
    paths::config_dir().join("file-manager-integration")
}

/// The overlay plugin shipped with this build, if any.
fn bundled_plugin() -> Option<PathBuf> {
    let mut candidates = vec![];
    if let Some(dir) = std::env::var_os("APPDIR") {
        candidates.push(PathBuf::from(dir).join("usr/lib/driftfoldersync").join(PLUGIN_NAME));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin) = exe.parent() {
            candidates.push(bin.join("../lib/driftfoldersync").join(PLUGIN_NAME));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn on_path(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

fn any_exists(paths: &[&str]) -> bool {
    paths.iter().any(|p| Path::new(p).exists())
}

fn nautilus_python() -> bool {
    any_exists(&[
        "/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/libnautilus-python.so",
        "/usr/lib64/nautilus/extensions-4/libnautilus-python.so",
        "/usr/lib/nautilus/extensions-4/libnautilus-python.so",
    ])
}

fn nemo_python() -> bool {
    any_exists(&[
        "/usr/lib/x86_64-linux-gnu/nemo/extensions-3.0/libnemo-python.so",
        "/usr/lib64/nemo/extensions-3.0/libnemo-python.so",
        "/usr/lib/nemo/extensions-3.0/libnemo-python.so",
    ])
}

/// The command the menus run: the stable `~/.local/bin` link if present.
fn command() -> String {
    let link = home().join(".local/bin/driftfoldersync");
    if link.exists() {
        return link.to_string_lossy().into_owned();
    }
    paths::self_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "driftfoldersync".into())
}

pub fn installed() -> bool {
    marker().exists()
}

/// True if Plasma already passes our plugin folder to apps (i.e. the user
/// has logged in since installing).
fn plugin_path_active() -> bool {
    let root = plugin_root();
    std::env::var_os("QT_PLUGIN_PATH").is_some_and(|v| std::env::split_paths(&v).any(|p| p == root))
}

/// How a status line should be shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Level {
    /// Working.
    Ready,
    /// Set up, but something is still needed from the user.
    ActionNeeded,
    /// Not set up.
    Off,
}

pub struct Line {
    pub level: Level,
    pub text: String,
}

fn line(level: Level, text: impl Into<String>) -> Line {
    Line { level, text: text.into() }
}

/// One line per file manager found on this computer.
pub fn status() -> Vec<Line> {
    use Level::*;
    let mut out = vec![];
    let inst = installed();
    if on_path("dolphin") {
        out.push(match (inst, plugin_file().exists(), plugin_path_active()) {
            (false, _, _) => line(Off, "Dolphin: not set up"),
            (true, false, _) => line(ActionNeeded, "Dolphin: right-click menu ready; this build has no icon plugin"),
            (true, true, false) => {
                line(ActionNeeded, "Dolphin: right-click menu ready; log out and back in once to see the icons")
            }
            (true, true, true) => line(Ready, "Dolphin: icons and right-click menu ready"),
        });
    }
    if on_path("nautilus") {
        out.push(match (inst, nautilus_python()) {
            (_, false) => line(ActionNeeded, "Files (Nautilus): install the python3-nautilus package first"),
            (false, true) => line(Off, "Files (Nautilus): not set up"),
            (true, true) => line(Ready, "Files (Nautilus): ready (if it was open, restart it with `nautilus -q`)"),
        });
    }
    if on_path("nemo") {
        out.push(match (inst, nemo_python()) {
            (_, false) => line(ActionNeeded, "Nemo: install the nemo-python package first"),
            (false, true) => line(Off, "Nemo: not set up"),
            (true, true) => line(Ready, "Nemo: ready (if it was open, restart it with `nemo -q`)"),
        });
    }
    if out.is_empty() {
        out.push(line(Off, "No supported file manager (Dolphin, Files/Nautilus, Nemo) found"));
    }
    out
}

/// Status for a terminal.
pub fn status_text() -> String {
    status()
        .iter()
        .map(|l| {
            let mark = match l.level {
                Level::Ready => "✔",
                Level::ActionNeeded => "!",
                Level::Off => "-",
            };
            format!("{mark} {}", l.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn write(path: &Path, text: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Install (or refresh) the integration for every supported file manager.
/// Returns what was done, for display.
pub fn install() -> Result<Vec<String>> {
    let mut done = vec![];
    let cmd = command();
    write(&emblem("driftfoldersync-cloud"), EMBLEM_CLOUD, 0o644)?;
    write(&emblem("driftfoldersync-local"), EMBLEM_LOCAL, 0o644)?;
    write(&emblem("driftfoldersync-syncing"), EMBLEM_SYNCING, 0o644)?;

    // Dolphin: service menus must be executable to be trusted.
    write(&service_menu(), &SERVICE_MENU.replace("__COMMAND__", &shell_quote(&cmd)), 0o755)?;
    done.push(format!("Dolphin right-click menu: {}", service_menu().display()));
    if let Some(src) = bundled_plugin() {
        let dst = plugin_file();
        std::fs::create_dir_all(dst.parent().unwrap())?;
        let tmp = dst.with_extension("so.part");
        std::fs::copy(&src, &tmp)?;
        std::fs::rename(&tmp, &dst)?;
        let root = plugin_root();
        write(
            &plasma_env_script(),
            &format!(
                "# Added by DriftFolderSync: lets Dolphin find its overlay-icon plugin.\n\
                 export QT_PLUGIN_PATH=\"{}${{QT_PLUGIN_PATH:+:$QT_PLUGIN_PATH}}\"\n",
                root.display()
            ),
            0o755,
        )?;
        done.push(format!("Dolphin icon plugin: {}", plugin_file().display()));
        if !plugin_path_active() {
            done.push("Log out and back in once so that Dolphin finds the icon plugin.".into());
        }
    } else {
        done.push("This build has no Dolphin icon plugin; only the right-click menu was set up.".into());
    }

    // Nautilus and Nemo (harmless if they or their Python support are absent).
    let py = |fm: &str, ver: &str| {
        EXTENSION.replace("__FM__", fm).replace("__FM_VERSION__", ver).replace("__COMMAND__", &cmd.replace('"', "\\\""))
    };
    write(&nautilus_ext(), &py("Nautilus", "4.0"), 0o644)?;
    write(&nemo_ext(), &py("Nemo", "3.0"), 0o644)?;
    if on_path("nautilus") {
        done.push(format!("Files (Nautilus) extension: {}", nautilus_ext().display()));
    }
    if on_path("nemo") {
        done.push(format!("Nemo extension: {}", nemo_ext().display()));
    }

    std::fs::create_dir_all(paths::config_dir())?;
    std::fs::write(marker(), env!("CARGO_PKG_VERSION"))?;
    info!("file-manager integration installed");
    Ok(done)
}

/// After an update, refresh the installed files from the new version.
pub fn refresh_if_installed() {
    if installed() && std::fs::read_to_string(marker()).ok().as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        if let Err(e) = install().map(|_| ()) {
            tracing::warn!("could not refresh the file-manager integration: {e:#}");
        }
    }
}

pub fn remove() -> Result<()> {
    for p in [
        plugin_file(),
        plasma_env_script(),
        service_menu(),
        nautilus_ext(),
        nemo_ext(),
        emblem("driftfoldersync-cloud"),
        emblem("driftfoldersync-local"),
        emblem("driftfoldersync-syncing"),
        marker(),
    ] {
        let _ = std::fs::remove_file(p);
    }
    // Compiled copies the file managers' Python made of our extension.
    for ext in [nautilus_ext(), nemo_ext()] {
        let cache = ext.parent().unwrap().join("__pycache__");
        if let Ok(rd) = std::fs::read_dir(&cache) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("driftfoldersync.") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&cache); // only if now empty
    }
    info!("file-manager integration removed");
    Ok(())
}

/// Quote for a desktop-entry Exec line.
fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_filled() {
        let py = EXTENSION.replace("__FM__", "Nemo").replace("__FM_VERSION__", "3.0").replace("__COMMAND__", "/x/dfs");
        assert!(py.contains("gi.require_version(\"Nemo\", \"3.0\")"));
        assert!(py.contains("Nemo.InfoProvider"));
        assert!(!py.contains("__FM") && !py.contains("__COMMAND__"), "all placeholders filled");
        assert_eq!(shell_quote("/home/a b/x"), "\"/home/a b/x\"");
        assert_eq!(shell_quote("/home/ab/.local/bin/driftfoldersync"), "/home/ab/.local/bin/driftfoldersync");
    }
}
