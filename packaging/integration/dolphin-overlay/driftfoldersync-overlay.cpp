// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dolphin overlay icons for DriftFolderSync files-on-demand folders:
// a cloud on files that are only in the cloud, a tick on downloaded ones.
// The state is read from the "user.driftfoldersync.state" extended attribute
// that the DriftFolderSync file system reports. Only paths inside a
// DriftFolderSync mount are examined, so other folders cost nothing.

#include <KOverlayIconPlugin>

#include <QDBusConnection>
#include <QDateTime>
#include <QFile>
#include <QStringList>
#include <QUrl>

#include <sys/xattr.h>

class DriftFolderSyncOverlay : public KOverlayIconPlugin
{
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.driftfoldersync" FILE "driftfoldersync-overlay.json")
    Q_OBJECT

public:
    explicit DriftFolderSyncOverlay(QObject *parent = nullptr)
        : KOverlayIconPlugin(parent)
    {
        // The DriftFolderSync service announces downloads and freed files
        // with KDirNotify. Dolphin itself ignores those (size and date are
        // unchanged), so tell it that the overlay changed.
        QDBusConnection::sessionBus().connect(QString(),
                                              QStringLiteral("/"),
                                              QStringLiteral("org.kde.KDirNotify"),
                                              QStringLiteral("FilesChanged"),
                                              this,
                                              SLOT(filesChanged(QStringList)));
    }

    QStringList getOverlays(const QUrl &url) override
    {
        if (!url.isLocalFile()) {
            return {};
        }
        const QString path = url.toLocalFile();
        if (!insideMount(path)) {
            return {};
        }
        char buf[32];
        const ssize_t n = lgetxattr(QFile::encodeName(path).constData(), "user.driftfoldersync.state", buf, sizeof buf);
        if (n <= 0) {
            return {};
        }
        const QByteArray state(buf, int(n));
        if (state == "cloud") {
            return {QStringLiteral("driftfoldersync-cloud")};
        }
        if (state == "local") {
            return {QStringLiteral("driftfoldersync-local")};
        }
        if (state == "syncing") {
            return {QStringLiteral("driftfoldersync-syncing")};
        }
        return {};
    }

private Q_SLOTS:
    void filesChanged(const QStringList &urls)
    {
        for (const QString &u : urls) {
            const QUrl url(u);
            if (url.isLocalFile() && insideMount(url.toLocalFile())) {
                Q_EMIT overlaysChanged(url, getOverlays(url));
            }
        }
    }

private:
    // DriftFolderSync mount points, re-read from /proc at most every 5 s.
    QStringList m_mounts;
    qint64 m_read = 0;

    bool insideMount(const QString &path)
    {
        const qint64 now = QDateTime::currentMSecsSinceEpoch();
        if (now - m_read > 5000) {
            m_read = now;
            m_mounts.clear();
            QFile f(QStringLiteral("/proc/self/mounts"));
            if (f.open(QIODevice::ReadOnly)) {
                const QList<QByteArray> lines = f.readAll().split('\n');
                for (const QByteArray &line : lines) {
                    const QList<QByteArray> fields = line.split(' ');
                    if (fields.size() > 2 && fields[2] == "fuse.driftfoldersync") {
                        // Mount points escape spaces as \040.
                        QByteArray mp = fields[1];
                        mp.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
                        m_mounts << QFile::decodeName(mp);
                    }
                }
            }
        }
        for (const QString &m : std::as_const(m_mounts)) {
            if (path.startsWith(m + QLatin1Char('/'))) {
                return true;
            }
        }
        return false;
    }
};

#include "driftfoldersync-overlay.moc"
