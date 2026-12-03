# SPDX-License-Identifier: GPL-3.0-or-later
#
# DriftFolderSync extension for __FM__: cloud/downloaded emblems on files in
# files-on-demand folders, and "Download now" / "Free up space" actions.
# Installed by DriftFolderSync (Preferences → File managers); do not edit,
# it is overwritten on update.

import os
import subprocess
try:
    import tomllib
except ImportError:  # Python < 3.11
    tomllib = None

import gi

gi.require_version("__FM__", "__FM_VERSION__")
from gi.repository import Gio, GLib, GObject, __FM__  # noqa: E402

XATTR = "user.driftfoldersync.state"
EMBLEMS = {"cloud": "driftfoldersync-cloud", "local": "driftfoldersync-local", "syncing": "driftfoldersync-syncing"}
COMMAND = "__COMMAND__"


def _mounts():
    """Mount points of DriftFolderSync folders."""
    out = []
    try:
        with open("/proc/self/mounts", encoding="utf-8", errors="replace") as f:
            for line in f:
                fields = line.split(" ")
                if len(fields) > 2 and fields[2] == "fuse.driftfoldersync":
                    out.append(fields[1].replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\"))
    except OSError:
        pass
    return out


_SYNCED = {"mtime": None, "roots": []}


def _synced_roots():
    """The folders DriftFolderSync syncs (full copy or on demand)."""
    cfg = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"),
                       "driftfoldersync", "config.toml")
    try:
        mtime = os.stat(cfg).st_mtime
    except OSError:
        return []
    if _SYNCED["mtime"] != mtime and tomllib is not None:
        try:
            with open(cfg, "rb") as f:
                data = tomllib.load(f)
            _SYNCED["roots"] = [s.get("local", "") for s in data.get("sync", []) if s.get("local")]
            _SYNCED["mtime"] = mtime
        except (OSError, ValueError):
            pass
    return _SYNCED["roots"]


def _path(info):
    if info.get_uri_scheme() != "file":
        return None
    loc = info.get_location()
    return loc.get_path() if loc else None


def _state(path):
    try:
        return os.getxattr(path, XATTR, follow_symlinks=False).decode()
    except OSError:
        return None


def _inside(path, mounts):
    return any(path.startswith(m + "/") for m in mounts)


class DriftFolderSyncExtension(GObject.GObject, __FM__.InfoProvider, __FM__.MenuProvider):
    def __init__(self):
        super().__init__()
        # The DriftFolderSync service announces downloads and freed files on
        # D-Bus (KDirNotify.FilesChanged); refresh those files' emblems.
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            bus.signal_subscribe(None, "org.kde.KDirNotify", "FilesChanged", "/", None,
                                 Gio.DBusSignalFlags.NONE, self._files_changed)
        except Exception:  # noqa: BLE001 - no session bus: emblems refresh on reload
            pass

    def _files_changed(self, _conn, _sender, _path, _iface, _signal, params):
        mounts = _mounts()
        for uri in params.unpack()[0]:
            path = Gio.File.new_for_uri(uri).get_path()
            if path and _inside(path, mounts):
                try:
                    __FM__.FileInfo.create_for_uri(uri).invalidate_extension_info()
                except Exception:  # noqa: BLE001
                    pass

    def update_file_info(self, info):
        path = _path(info)
        if path and _inside(path, _mounts()):
            emblem = EMBLEMS.get(_state(path))
            if emblem:
                info.add_emblem(emblem)
        return __FM__.OperationResult.COMPLETE

    def get_file_items(self, *args):
        # Nautilus 43+: (files); Nautilus 3.x and Nemo: (window, files).
        files = args[-1]
        items = []
        if len(files) == 1:
            p = _path(files[0])
            if p and _inside(p, _synced_roots()):
                item = __FM__.MenuItem(name="DriftFolderSync::share", label="Sharing and ownership…", icon="folder-public")
                item.connect("activate", self._share, p)
                items.append(item)
        mounts = _mounts()
        picked = [(f, p) for f in files for p in [_path(f)] if p and _inside(p, mounts)]
        if not picked:
            return items
        states = {_state(p) for _, p in picked}
        folders = any(f.is_directory() for f, _ in picked)
        if folders or "cloud" in states:
            item = __FM__.MenuItem(name="DriftFolderSync::download", label="Download now", icon="driftfoldersync-local")
            item.connect("activate", self._run, "download", picked)
            items.append(item)
        if folders or "local" in states:
            item = __FM__.MenuItem(name="DriftFolderSync::free", label="Free up space", icon="driftfoldersync-cloud")
            item.connect("activate", self._run, "free", picked)
            items.append(item)
        return items

    def _share(self, _item, path):
        subprocess.Popen([COMMAND, "share", path], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def _run(self, _item, action, picked):
        proc = subprocess.Popen([COMMAND, "files", action] + [p for _, p in picked],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def done(_pid, _status):
            for f, _ in picked:
                f.invalidate_extension_info()

        GLib.child_watch_add(GLib.PRIORITY_DEFAULT, proc.pid, done)
