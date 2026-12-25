# DriftFolderSync

Real-time, two-way synchronisation between folders on Linux and Google Drive,
with several Google accounts side by side. Written in Rust and packaged as an
AppImage for Ubuntu 26.04, Fedora 44 and other current distributions
([which ones](#appimage-from-a-release-easiest)).

> **DriftFolderSync is an independent, unofficial project.** It is not affiliated
> with, endorsed by or sponsored by Google LLC. "Google Drive", "Google Docs"
> and related names are trademarks of Google LLC and are used here only to
> describe what the software works with. DriftFolderSync uses only Google's
> public, documented Drive API v3. It ships **no** Google credentials: each
> user signs in through their **own** OAuth client (see
> [OAuth set-up](#oauth-set-up)).

![The DriftFolderSync overview, showing three folders: up to date, syncing and paused](docs/screenshots/overview.png)

<details>
<summary>Folder settings</summary>

![Settings for one sync folder: account, local and cloud folders, direction, sync frequency and selective sync](docs/screenshots/folder-settings.png)

</details>

## Contents

- [Features](#features)
- [Install](#install)
- [OAuth set-up](#oauth-set-up)
- [Quick start](#quick-start)
- [Setting up another computer](#setting-up-another-computer)
- [Files on demand](#files-on-demand)
- [Sync frequency and batching](#sync-frequency-and-batching)
- [How it stays light on the system](#how-it-stays-light-on-the-system)
- [Safety](#safety)
- [Configuration reference](#configuration-reference)
- [Command reference](#command-reference)
- [Legal notes](#legal-notes)
- [Building and testing](#building-and-testing)

## Features

Compared with Drive for desktop (Windows/macOS):

| Feature | DriftFolderSync |
|---|---|
| Mirror files: local copies, kept in sync both ways | ✅ two-way, plus upload-only ("backup") and download-only modes |
| Several accounts at once | ✅ any number, each with its own folders |
| Sign-in through the browser | ✅ OAuth loopback + PKCE; tokens in the desktop keyring |
| Sync any local folder to any Drive folder ("sync other folders") | ✅ |
| Shared drives | ✅ `shared_drive = "Name"` |
| Google Docs/Sheets/Slides | ✅ `.gdoc`/`.gsheet`/… link files open in the browser; or Office export, or ignore |
| Real-time change detection | ✅ inotify locally; Drive changes feed remotely |
| Batching (sync every 1/5/30 min) | ✅ per folder, from the tray or the CLI |
| API rate limiting and back-off | ✅ token bucket per account; exponential back-off with jitter on 403/429/5xx |
| Pause / resume, sync now | ✅ per folder or all |
| Bandwidth limits | ✅ upload and download, KiB/s |
| Proxy | ✅ HTTP/HTTPS/SOCKS5, or the standard `*_proxy` variables |
| Notifications | ✅ conflicts, sign-in problems, full storage, held-back deletions |
| Settings and status window | ✅ overview, per-folder settings, cloud folder browser, selective-sync picker, account set-up guide, preferences, activity and log |
| Tray icon with status, activity and storage use | ✅ StatusNotifierItem (KDE, GNOME with AppIndicator extension, Xfce, …) |
| Start at login | ✅ XDG autostart |
| Deleted files are recoverable | ✅ cloud deletions go to the Drive bin; local ones to your Trash |
| Large deletion warning | ✅ more than `delete_guard` deletions wait for confirmation |
| Selective sync | ✅ `include_folders` / `exclude_folders` and glob `exclude` patterns |
| Conflict resolution | ✅ keep both (default), prefer local, prefer cloud, or prefer newest |
| No "test users only" or 7-day sign-in limits from a shared app | ✅ you use your own OAuth client, so no shared app needs Google verification ([details](#oauth-set-up)) |
| Resumable uploads of large files, MD5 verification | ✅ |
| Renames and moves without re-uploading | ✅ detected by inode locally and by file ID remotely |
| Symbolic links | ✅ optional, compatible with `rclone --links` (`.rclonelink`); when off, `.rclonelink` files in the cloud are left alone |
| Streaming (files on demand) | ✅ the default for new folders: the folder shows everything in the cloud but downloads a file only when it is opened; edits are uploaded when you save. Existing folders can be switched either way ([details](#files-on-demand)) |
| File-manager status icons | ✅ for files-on-demand folders: a cloud on cloud-only files, a tick on downloaded ones, and **Download now** / **Free up space** in the right-click menu. Dolphin, Files (Nautilus) and Nemo; set up in **Preferences → File managers** |
| Google Photos backup | ❌ not implemented |

## Install

### AppImage from a release (easiest)

Works on 64-bit Intel/AMD Linux with **glibc 2.43 or newer** (check with
`ldd --version`). That includes:

- Ubuntu 26.04 and newer, and its flavours (Kubuntu, Xubuntu, Ubuntu MATE, …)
- distributions based on Ubuntu 26.04, such as Linux Mint 23
- Fedora 44 and newer
- Arch Linux, Manjaro, EndeavourOS and openSUSE Tumbleweed (kept up to date)

It does **not** start on older bases: Ubuntu 24.04 and what is built on it
(Linux Mint 22, Pop!_OS 24.04, Zorin OS 18, elementary OS 8, KDE neon),
Debian 13 or RHEL/Rocky/Alma 10.

It also needs FUSE 3 (`fusermount3`, installed by default on the systems
above) and a keyring that offers the Secret Service: GNOME Keyring, or KWallet
on KDE Plasma. Download `DriftFolderSync-<version>-x86_64.AppImage`
from the [Releases page](https://github.com/OnepointConsultingLtd/DriftFolderSync/releases),
then:

```sh
chmod +x DriftFolderSync-*-x86_64.AppImage
./DriftFolderSync-*-x86_64.AppImage
```

On first start it offers to **install itself**: it moves to
`~/Applications/DriftFolderSync.AppImage` and adds itself to your application
menu, plus a `driftfoldersync` command in `~/.local/bin`. Nothing needs root.
(`driftfoldersync install` does the same from a terminal. If you manage
AppImages with Gear Lever or AppImageLauncher, it leaves that to them.)

**Updates:** it checks the Releases page once a day and tells you when a new
version is out; **About → Update** downloads it, verifies its checksum and
replaces the AppImage (`driftfoldersync update` from a terminal). You can
switch the check off in Preferences.

**Uninstall:** **About → Uninstall…** or `driftfoldersync uninstall`, which
removes the menu entry, the login item and the AppImage and keeps your settings
(`--purge` removes them too).

The window uses your desktop's Qt 6 style (Breeze on KDE) when Qt 6 is
installed, and Slint's own style otherwise.

**Coming from the Flatpak version?** On first start the AppImage copies the
Flatpak's settings and sync state, so your folders carry on where they were.
Quit the Flatpak first. Sign-ins can't be carried over (they were kept in the
Flatpak's own keyring), so sign in to each account once on the Accounts page,
then remove the Flatpak:
`flatpak uninstall io.github.OnepointConsultingLtd.DriftFolderSync`.

### Building the AppImage

```sh
packaging/appimage/build.sh --podman   # builds in an Ubuntu 26.04 container
```

### From source

```sh
# Debian/Ubuntu build dependencies (Qt is optional: with it, the window uses
# your desktop's native Qt style; without it, Slint's own style)
sudo apt install build-essential pkg-config libfontconfig1-dev libxkbcommon-dev \
    qt6-base-dev   # optional
cargo build --release
install -Dm755 target/release/driftfoldersync ~/.local/bin/driftfoldersync
```

## OAuth set-up

DriftFolderSync never ships a client ID. You create a free OAuth client in your own
Google Cloud project once (about 5 minutes) and can use it for all your
accounts. This keeps you within Google's terms: the app acts as *you*, with
*your* credentials, and nobody else's data passes through anyone else's
project.

1. Go to <https://console.cloud.google.com/>, create a project (any name,
   e.g. "My Drive sync").
2. **APIs & Services → Library**: enable the **Google Drive API**.
3. **APIs & Services → OAuth consent screen** (Google Auth Platform → Branding/Audience):
   - **Workspace account, and you are an admin:** choose **Internal**. Refresh
     tokens then never expire, and no verification is involved.
   - **Otherwise:** choose **External**. Under *Audience*, add every Google
     account you will sync with as a **test user**. In *Testing* status,
     Google expires the sign-in after 7 days. To avoid that, press **Publish
     app** to move it to *In production*. For personal use (under 100 users)
     you do not need to submit it for verification. At sign-in you will see
     "Google hasn't verified this app": choose *Advanced → Go to … (unsafe)*.
     That is your own app.
4. **APIs & Services → Credentials → Create credentials → OAuth client ID →
   Application type: Desktop app**. Copy the *Client ID* and *Client secret*.
   For desktop apps Google does not treat the secret as confidential. It
   still belongs in your settings file only, not in a public repository.

One External project can serve accounts in different organisations (for
example a work account and a client's account), provided each organisation's
Workspace admin allows third-party apps. If one of them blocks unconfigured
apps, ask its admin to trust your client ID, or create an Internal project in
that organisation.

DriftFolderSync requests the `https://www.googleapis.com/auth/drive` scope, which it
needs to see and mirror existing files.

## Quick start

### With the window

Open **DriftFolderSync** from your application menu (or run
`driftfoldersync` with no arguments).

1. **Accounts → Add account…** walks you through creating your OAuth client
   (with buttons that open the right Google Cloud pages), then signs you in
   through the browser.
2. **Folders → Add a folder…**: pick the folder on this computer and, with
   **Browse…**, the folder in My Drive or a shared drive. Choose how often to
   sync, then **Add folder**.
3. **Overview** shows every folder's state, progress and any problems.
   **Choose folders…** (under Folders) selects which cloud sub-folders are
   kept on this computer.
4. Under **Preferences**, turn on **Start at login**.

Closing the window does not stop syncing. The sync service keeps running,
with its tray icon, until you choose **Quit** from the tray menu.

### From the command line

```sh
# 1. Add an account (opens your browser to sign in)
driftfoldersync account add work --client-id 'XXXX.apps.googleusercontent.com' \
    --client-secret 'GOCSPX-…' --email me@example.com

# 2. Add a folder: local ~/Work ⇄ "My Drive/Work"
driftfoldersync folder add work-docs --account work --local ~/Work --remote /Work

# 3. Start the service (tray icon appears) and make it start at login
driftfoldersync daemon &
driftfoldersync autostart on

driftfoldersync status
```

You can also add folders from the tray: **Add a folder to sync → Using
account '…'** opens a folder picker and mirrors the folder to
`My Drive/<folder name>`.

## Setting up another computer

The OAuth client is not tied to one computer, so a second machine needs no
Google Cloud steps:

1. On the first computer, open **Accounts → Export set-up…** (or run
   `driftfoldersync setup export setup.toml`). The file holds your accounts,
   their OAuth client IDs and secrets, and your sync folders. It holds no
   sign-in tokens.
2. Copy it to the other computer privately (scp, USB stick; not e-mail).
3. There, open **Accounts → Import set-up…** (or `driftfoldersync setup import
   setup.toml`), then delete the file.
4. Sign in to each account. Each computer signs in separately, and signing
   out on one doesn't affect the other.
5. Imported folders are added **paused**. Folders under your home folder are
   mapped to the same place in the other computer's home folder, even if your
   user name differs. Check the local paths and settings, then resume each
   folder. The first sync compares what's already there with Drive and
   downloads only what's missing.

Importing again (for example after changing a setting on the first
computer) updates the accounts and folders that already exist. You see
every change first, with what it means (for instance, a new OAuth client
needs signing in again, or a new folder will download everything) and confirm before anything is written; switching
a folder between files on demand and a full copy is left to the folder's
own setting.

## Files on demand

New folders use **files on demand**: the folder shows everything in its
cloud folder, with real sizes and dates, but a file is downloaded only when
an app opens it (file managers peeking at a file's type don't count).
Downloaded files stay until you free up the space. Edits are written
locally and uploaded once the file has been closed for a moment; new
files, renames, moves, deletions (to the Drive bin) and new folders go to
Drive as well. If a file changes here and in the cloud at once, both
versions are kept. The folder on this computer must be empty when it is
added; pick **Full copy** (`--full-copy`) to keep everything locally.

**Switching an existing folder** (the folder's *Files on demand* switch, or
`driftfoldersync folder mode <name> on-demand|full`) first shows what will
happen and anything that has to be done first:

- *Full copy → on demand*: everything already here stays available
  offline (files are moved into the download cache, nothing is
  transferred); free up space afterwards as you like. Files excluded from
  syncing are moved to "<folder> (kept on this computer)". This also works
  part-way through the first download: pause the folder, then switch.
- *On demand → full copy*: shows how much has to be downloaded and checks
  the free space; files already downloaded are moved into place and the
  rest is downloaded by the normal sync, which you can pause.
- Either way it waits until nothing is waiting to upload, and names any
  program that has files open in the folder (or is showing it) so you can
  close it first. If a switch fails halfway, everything is put back.

### What a folder holds

A folder on this computer can hold any combination of three parts, chosen with
checkboxes. Each part gets its own subfolder, named as you choose:

| Part | Local folder name | Cloud path | Files on demand |
|---|---|---|---|
| **My Drive** | any name (default `My Drive`) | any path in My Drive (default `/`) | optional: a full copy, or on demand |
| **Shared drives** | any name (default `Shared drives`), with one subfolder per drive | — | always on demand |
| **Shared with me** | any name (default `Shared with me`) | — | always on demand |

The local name and the cloud path are independent: `My Drive` can be kept as
the folder name while the cloud path is `/documents`, or the folder can be
called `documents` and mirror `/documents`. Only My Drive can be a full copy:
shared drives and "Shared with me" are always on demand, because their owners
control how much they add. A folder can therefore mix a full copy of My Drive
with on-demand shared drives.

Command line: `driftfoldersync folder add <name> --account <acct> --local <folder>
--include my-drive,shared-drives,shared-with-me --my-drive-name documents --remote /documents`.
Folders from before this layout (one cloud folder mirrored directly) are added
with `--direct`. In "Shared with me", things can't be created at the top level
(only other people share things there), but you can work inside shared folders
you may edit.

### Your file manager

**Preferences → File managers →
Set up** adds status icons and right-click actions:

| File manager | Icons | Right-click | Notes |
|---|---|---|---|
| Dolphin (KDE) | ✅ | ✅ (DriftFolderSync submenu) | Icons appear after you log out and back in once (the plugin lives in `~/.local/lib/qt6/plugins`, and Plasma is told about it at login) |
| Files (Nautilus) | ✅ | ✅ | Needs the `python3-nautilus` package; restart it with `nautilus -q` |
| Nemo | ✅ | ✅ | Needs the `nemo-python` package; restart it with `nemo -q` |

Everything is installed into your home folder; nothing needs `sudo`.
From a terminal: `driftfoldersync integration install`.

## Sharing and ownership

Right-click a file or folder in any DriftFolderSync folder (Dolphin: the
DriftFolderSync submenu; Files and Nemo: the menu itself) and choose
**Sharing and ownership…**, or run `driftfoldersync share <path>`. The window
shows the owner (or the shared drive), everyone with access and their role
(access that comes from a parent folder or shared drive is marked), and
general access. You can share with someone (optionally e-mailing them),
change or remove access, set general access to restricted, anyone in your
organisation or anyone with the link, and make someone else the owner:
within one organisation that happens at once; otherwise Google asks them
to accept. **Open in Google Drive** and **Copy link** are there too.
`driftfoldersync share <path> --list` prints the same in a terminal.

As you type in **Add people**, the window suggests people this computer has
already seen for that account: people listed in sharing windows, owners of
items in Shared with me, and people you have shared with. They are kept in
`known-people.json` in the data folder and never leave this computer; no
extra Google permissions are needed. Anyone else can still be typed in full.

## Sync frequency and batching

Each folder has a `sync_interval`:

- `realtime` (default): local changes are uploaded once a file has been quiet
  for `settle_time` (3 s). Under constant churn, changes are flushed at least
  every 30 s. The cloud is checked every `remote_poll_interval` (30 s) with a
  single cheap changes-feed request.
- `1m`, `5m`, `30m`, `1h`, or any duration: changes from **both** sides are
  collected and applied together at most once per interval. A file saved 500
  times in 5 minutes is uploaded once. Nothing is sent to the API between
  ticks.

Change it from the tray (**Sync frequency**) or with
`driftfoldersync interval <folder> 5m`.

## How it stays light on the system

- **inotify with one watch per directory**, never one per file: about 21k
  watches for a tree of 120k files, well under the usual limit of 1,048,576.
- Only **end-of-write** events (`CLOSE_WRITE`) are requested, not every
  `write()`, and events are coalesced into a set of dirty paths.
- **No hashing unless needed**: changes are detected by size and mtime. An
  MD5 is computed only when the mtime changed but the size did not, or on
  the first comparison with the cloud.
- The daemon runs at **nice 10 with low I/O priority**, configurable as `nice`.
- On kernel event-queue overflow, or if the watch limit is reached, it falls
  back to a **stat-only rescan**. A safety-net rescan also runs every
  `full_rescan_interval` (6 h by default).
- Remote changes come from Drive's **changes feed**: one request per poll,
  however large the drive.

## Safety

- Three-way comparison against the last synced state, so a deletion is only
  propagated when the item was really deleted on one side and unchanged on
  the other. An edited file always wins over a deletion.
- Cloud deletions go to the **Drive bin** (recoverable for 30 days). Local
  deletions go to your desktop **Trash**.
- More than `delete_guard` (250) deletions in one cycle are **held back**
  until you confirm them: `driftfoldersync confirm-deletes <folder>`, or the tray.
- A folder is only deleted as a whole when nothing inside it changed.
  Otherwise it is kept and its contents are handled one by one.
- **Conflicts** (both sides edited) default to *keep both*: your local copy
  is renamed `name (conflicted copy <host> <date>).ext` and uploaded too, and
  you get a notification.
- Downloads go to a temporary file, are **MD5-verified**, then atomically
  renamed into place. A download is abandoned if the local file changed in
  the meantime.
- Disk space is checked before each download.

## Configuration reference

The settings file is `~/.config/driftfoldersync/config.toml`.
Run `driftfoldersync config-path` to print it. Every option is documented in
[`config.example.toml`](config.example.toml). After editing, run
`driftfoldersync reload` or choose **Reload settings** from the tray.

## Command reference

```
driftfoldersync [gui]                        open the settings and status window
driftfoldersync daemon [--no-tray]           run the service
driftfoldersync status [--json]              state of every folder
driftfoldersync pause|resume|sync-now [folder]
driftfoldersync interval <folder> <realtime|1m|5m|30m|…>
driftfoldersync confirm-deletes <folder>
driftfoldersync account add|login|logout [--revoke-everywhere]|list
driftfoldersync folder add [--full-copy] [--include …]|remove|list|reset
driftfoldersync folder mode <name> on-demand|full    switch a folder's mode
driftfoldersync setup export|import <file>   copy accounts and folders to another computer
driftfoldersync open <file.gdoc>             open a document link in the browser
driftfoldersync autostart on|off
driftfoldersync reload | quit | config-path
driftfoldersync install | uninstall [--purge] | update [--check]
driftfoldersync files status|download|free <files…>   files-on-demand folders
driftfoldersync share <path> [--list]               sharing and ownership
driftfoldersync integration [status|install|remove]  file-manager icons and actions
```

Logs: `~/.local/share/driftfoldersync/driftfoldersync.log`.
Set `DRIFTFOLDERSYNC_LOG=debug` for more detail. On a headless machine without a
keyring, `DRIFTFOLDERSYNC_TOKEN_STORE=file` stores tokens in a file readable only by
you.

## Legal notes

- Licensed under the **GNU GPL v3 or later**. See [LICENSE](LICENSE).
- The software uses only the public Google Drive API v3 and Google's
  documented OAuth 2.0 flow for installed applications. It does not scrape,
  use undocumented endpoints, or bypass quotas.
- No Google client ID, secret, logo or other brand asset is included or
  distributed. The name and icon are original. Google product names appear
  only to describe compatibility (nominative use), alongside the disclaimer
  above.
- Each user supplies their own OAuth client and is bound by the Google APIs
  Terms of Service and the Google API Services User Data Policy for their own
  use. Because the project distributes no OAuth client, it is not an
  "application" that Google would need to verify, and it never handles other
  people's data.
- API usage limits are respected by design: client-side rate limiting, honouring
  `Retry-After`, and exponential back-off.
- This is not legal advice. If you plan to *redistribute* builds that embed a
  shared OAuth client, you would take on Google's app verification and
  policy obligations yourself.

## Building and testing

### Releases

GitHub Actions builds and tests every push to `main`; the AppImage is
kept as a build artifact for 30 days. To publish a release, set the
version in `Cargo.toml` (and add a `<release>` entry to the metainfo file),
commit, then tag:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The workflow checks that the tag matches `Cargo.toml`, builds the AppImage
in an Ubuntu 26.04 container and attaches it, with its SHA-256 checksum, to a
new GitHub Release. Installed AppImages pick it up through their daily update
check.

### Locally

```sh
cargo test        # unit tests + end-to-end tests against an in-process fake Drive server
cargo build --release
```

The end-to-end tests run the real sync engine against a fake Drive API. They
cover uploads and downloads, edits in both directions, echo suppression,
renames and moves without re-upload, deletions, conflicts, matching files already present on both sides without transferring them
without transfers, batching, the deletion guard, resumable uploads, and
selective sync.
