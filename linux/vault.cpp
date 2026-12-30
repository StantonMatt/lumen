#include "vault.h"

#include <QCborArray>
#include <QDBusConnection>
#include <QDBusPendingCallWatcher>
#include <QDBusReply>
#include <QScopeGuard>

static const QString app = QStringLiteral("Lumen");
static const QString pending = QStringLiteral("pending:");
static const QString desktop = QStringLiteral("desktop:");

static QDBusMessage message(const QString &method, const QVariantList &args)
{
    auto message = QDBusMessage::createMethodCall("org.kde.kwalletd6", "/modules/kwalletd6",
                                                  "org.kde.KWallet", method);
    message.setArguments(args);
    return message;
}

static QDBusMessage call(const QString &method, const QVariantList &args, QDBus::CallMode mode = QDBus::Block)
{
    return QDBusConnection::sessionBus().call(message(method, args), mode);
}

// However long it takes: somebody may be typing their password.
static void ask(const QString &method, const QVariantList &args, QObject *owner, std::function<void(QDBusMessage)> done)
{
    auto reply = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(message(method, args), INT_MAX), owner);
    QObject::connect(reply, &QDBusPendingCallWatcher::finished, owner, [reply, done] {
        reply->deleteLater();
        done(reply->reply());
    });
}

static QByteArray encode(const QString &id, const Pairing &pairing)
{
    if (id.isEmpty() || pairing.token.section('/', 1, 1) != id || pairing.credentials.isEmpty())
        return {};
    return QCborArray{pairing.token, pairing.credentials}.toCborValue().toCbor();
}

static QByteArray readEntry(int handle, const QString &key)
{
    QDBusReply<QByteArray> reply = call("readEntry", {handle, app, key, app});
    return reply.value();
}

static bool writeEntry(int handle, const QString &key, const QByteArray &bytes)
{
    if (handle < 0 || bytes.isEmpty())
        return false;
    QDBusReply<int> reply = call("writeEntry", {handle, app, key, bytes, app});
    if (!reply.isValid() || reply.value() != 0)
        return false;
    call("sync", {handle, app}, QDBus::NoBlock);
    return readEntry(handle, key) == bytes;
}

static bool removeEntry(int handle, const QString &key)
{
    QDBusReply<int> reply = call("removeEntry", {handle, app, key, app});
    if (!reply.isValid() || reply.value() != 0)
        return false;
    call("sync", {handle, app}, QDBus::NoBlock);
    return true;
}

Vault::~Vault()
{
    close();
}

void Vault::close()
{
    if (handle >= 0)
        call("close", {handle, false, app}, QDBus::NoBlock);
    handle = -1;
}

void Vault::load(QObject *owner, Loaded done)
{
    if (QList<Pairing> out; read(out)) return done(true, out);
    ask("networkWallet", {}, owner, [this, owner, done](const QDBusReply<QString> &wallet) {
        if (wallet.value().isEmpty()) return done(false, {});
        ask("open", {wallet.value(), qint64(0), app}, owner, [this, done](const QDBusReply<int> &opened) {
            if (opened.isValid()) handle = opened.value();
            QList<Pairing> out;
            const bool ok = read(out);
            done(ok, out);
        });
    });
}

bool Vault::read(QList<Pairing> &out)
{
    if (handle < 0) return false;
    auto cleanup = qScopeGuard([this] { close(); });

    QDBusReply<bool> exists = call("hasFolder", {handle, app, app});
    if (!exists.isValid())
        return false;
    if (!exists.value()) {
        QDBusReply<bool> created = call("createFolder", {handle, app, app});
        if (!created.value())
            return false;
    }
    QDBusReply<QStringList> keys = call("entryList", {handle, app, app});
    if (!keys.isValid())
        return false;

    QList<Pairing> found;
    for (const QString &key : keys.value()) {
        // An interrupted pairing was never confirmed by the desktop.
        if (key.startsWith(pending) && !removeEntry(handle, key))
            return false;
        if (!key.startsWith(desktop))
            continue;
        const auto bytes = readEntry(handle, key);
        const auto fields = QCborValue::fromCbor(bytes).toArray();
        if (fields.size() != 2)
            return false;
        Pairing pairing{fields.at(0).toString(), fields.at(1).toByteArray()};
        if (encode(key.mid(desktop.size()), pairing) != bytes)
            return false;
        found.append(pairing);
    }
    out = std::move(found);
    cleanup.dismiss();
    return true;
}

bool Vault::stage(const QString &id, const Pairing &pairing)
{
    return writeEntry(handle, pending + id, encode(id, pairing));
}

bool Vault::commit(const QString &id, const Pairing &pairing)
{
    const auto bytes = encode(id, pairing);
    if (handle < 0 || bytes.isEmpty() || readEntry(handle, pending + id) != bytes
        || !writeEntry(handle, desktop + id, bytes))
        return false;
    // Once promoted, cleanup cannot undo the remote commit. Load retries it.
    removeEntry(handle, pending + id);
    return true;
}

bool Vault::forget(const QString &id)
{
    if (handle < 0 || id.isEmpty())
        return false;
    QDBusReply<bool> staged = call("hasEntry", {handle, app, pending + id, app});
    return staged.isValid() && (!staged.value() || removeEntry(handle, pending + id))
        && removeEntry(handle, desktop + id);
}
