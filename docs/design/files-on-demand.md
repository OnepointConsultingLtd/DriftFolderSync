# Files on demand: design

Status: phases 1 and 2 implemented (editing: creating, changing, renaming,
moving and deleting files and folders, with conflict handling and crash-safe
bookkeeping); phase 1 (read-only mount, on-demand download, cache,
indexer/thumbnailer policy), and the file-manager integration (phases 5–6:
Dolphin overlay plugin and service menu, Nautilus and Nemo extensions,
installed into the home folder; the Dolphin plugin path is added to
QT_PLUGIN_PATH by a Plasma login script). Packaging has since moved to an AppImage, so the
Flatpak host helper below is no longer needed: the daemon mounts directly with
`fusermount3` and reads `/proc` itself.

## Goal

As with Google Drive on macOS and Windows: an on-demand folder shows the
whole Drive tree with real names, sizes and dates, but a file's content is
only downloaded when an app opens it. Downloaded files can be freed again,
or pinned to stay available offline. File managers show each file's state.

## Decisions

| Topic | Decision |
|---|---|
| Packaging | Stay a single Flatpak. It gains the host-command permission (`--talk-name=org.freedesktop.Flatpak`) to have the host mount the FUSE file system. This rules out Flathub as-is. |
| Existing folders | Opt-in per folder. Converting a mirrored folder moves its files into the cache as already downloaded; nothing is re-downloaded. |
| Cache size | Default 10% of the disk holding the cache, adjustable. Pinned files and files with unsent changes are never evicted. |
| Indexers and thumbnailers | Known indexers see cached files only (cloud-only files read as unavailable). Thumbnailers may download images and PDFs up to 10 MB. The mount is added to Baloo's exclusions. |
| File managers | Dolphin, Nautilus and Nemo from the start. |

## Architecture

### Mounting from the Flatpak (prototype verified, kernel 7.0, Kubuntu)

1. The daemon (in the sandbox) creates a socket pair and starts the **mount
   helper** on the host with `flatpak-spawn --host --forward-fd=N`.
2. The helper creates its *own* socket pair, runs the host's setuid
   `fusermount3` with `_FUSE_COMMFD`, receives the `/dev/fuse` descriptor
   and passes it back to the daemon over the forwarded socket.
3. The daemon serves the file system on that descriptor
   (`fuser::Session::from_fd`).

The relay in step 2 is required: Ubuntu's AppArmor profile for
`fusermount3` refuses to use a socket whose peer is a Flatpak (bwrap)
process ("file descriptor N is not a socket"; audit: `file_inherit ...
peer="unpriv_bwrap"`).

The helper is a small static (musl) binary shipped inside the Flatpak and
run on the host from the app's deployment path, so it needs nothing from the
host apart from `fusermount3`. It stays running for the lifetime of the mount
and also:

- unmounts if the daemon dies (socket closed), so no stale mount is left;
- answers "which program is process N?" queries. FUSE reports the caller's
  host PID, and the sandbox cannot see the host's `/proc`. Answers are cached
  per PID and start time; they are only needed when a file isn't cached yet.

### File system

- Metadata comes from the existing remote tree (`tree.rs`) and the state
  database: listing a directory never touches the network.
- Content lives in the cache, `~/.cache/driftfoldersync/<folder>/`, as
  sparse files keyed by Drive file ID, with per-file state: cloud-only,
  partial, downloaded, pinned, dirty (local changes not yet uploaded).
- On open of a cloud-only file the download starts; reads wait for the byte
  ranges they need (ranged requests let large files stream). `stat` always
  reports the cloud size; `st_blocks` reports what is actually cached.
- Writes go to the cached copy; on close (after the usual settle time) the
  sync engine uploads it, with the existing conflict handling. New files,
  renames and deletions in the mount become Drive operations through the
  same engine and its safety checks.
- Eviction removes the least recently used downloaded, unpinned, clean
  files when the cache exceeds its limit.
- Offline: cached files work normally; opening a cloud-only file fails with
  an I/O error and a notification.
- Google Docs appear as the same `.gdoc` link files as in mirror mode.

### Status and actions

The control socket gains per-path requests: state (cloud-only / downloaded /
pinned / syncing / error), "make available offline", "free up space". The
CLI exposes them (`driftfoldersync files status|pin|unpin|free <path>…`);
all file-manager integrations use the CLI or the socket.

### File-manager integration

| | Status emblems | Context menu | Delivery |
|---|---|---|---|
| Dolphin | KOverlayIconPlugin (C++, KF6) | KDE service menu | Plugin: separate small package (must match the host's KF6). Service menu: installed by the app into `~/.local/share/kio/servicemenus`. |
| Nautilus | `nautilus-python` InfoProvider | MenuProvider, same file | Installed by the app into `~/.local/share/nautilus-python/extensions`; needs the distribution's `python3-nautilus`. |
| Nemo | `nemo-python` InfoProvider | MenuProvider, same file | Installed by the app into `~/.local/share/nemo-python/extensions`; needs `nemo-python`. |

Preferences gets an "Install file manager integration" section that detects
which file managers are present and what is missing.

## Implementation phases

1. Mount helper, mount/unmount lifecycle, read-only file system with
   on-demand download and the cache (no writes yet).
2. Writes, creates, renames, deletes through the sync engine.
3. Pinning, eviction, cache limit, offline behaviour, indexer policy.
4. Status/actions API and CLI; GUI: per-folder mode switch and conversion.
5. Nautilus and Nemo extensions; Dolphin service menu.
6. Dolphin overlay plugin and its package (CI-built).
