#include "../vault.h"
#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusReply>
#include <QEventLoop>

#include <thread>

#define CHECK(test) do { if (!(test)) qFatal("Failed at line %d", __LINE__); } while (false)

static void fixture(const QString &action)
{
    auto message = QDBusMessage::createMethodCall("org.kde.kwalletd6", "/modules/kwalletd6",
                                                  "org.kde.KWallet", "fixture");
    message.setAutoStartService(false);
    message << action;
    QDBusReply<bool> ok = QDBusConnection::sessionBus().call(message);
    if (!ok.isValid() || !ok.value()) qFatal("Run only through the private test service");
}

static bool load(Vault &vault, QList<Pairing> &out)
{
    bool ok = false;
    QEventLoop until;
    vault.load(&until, [&](bool yes, const QList<Pairing> &found) {
        ok = yes;
        if (yes) out = found;
        QMetaObject::invokeMethod(&until, &QEventLoop::quit, Qt::QueuedConnection);
    });
    until.exec();
    return ok;
}

int main(int argc, char **argv)
{
    QCoreApplication app(argc, argv);
    fixture("clean");
    Vault v;
    const Pairing a{"desktop/Ab1/192.0.2.1", QByteArray::fromHex("00ffff002a01")};
    const Pairing replacement{a.token, QByteArray::fromHex("0001ff02")};
    const Pairing b{"other/B2/192.0.2.2", "test"};
    QList<Pairing> out;
    CHECK(!v.stage("Ab1", a) && !v.forget("Ab1") && !v.commit("Ab1", a));
    fixture("deny");
    CHECK(!load(v, out));
    fixture("clean");
    bool answered = false; // KDE may ask for a password meanwhile, so nobody waits here.
    v.load(&app, [&](bool, auto) { answered = true; });
    CHECK(!answered);
    while (!answered) app.processEvents(QEventLoop::WaitForMoreEvents);
    CHECK(load(v, out) && out.isEmpty());
    CHECK(!v.stage("Ab2", a) && !v.stage("Ab1", {a.token, {}}));
    CHECK(!v.commit("Ab1", a));
    for (QString failure : {"write", "status", "noop"}) {
        fixture(failure);
        CHECK(!v.stage("Ab1", a));
    }
    fixture("clean");
    std::thread worker([&] { CHECK(v.stage("Ab1", a)); });
    worker.join();
    fixture("staged");
    CHECK(!v.commit("Ab1", replacement));
    CHECK(v.commit("Ab1", a));
    fixture("clean");
    CHECK(v.stage("B2", b) && v.commit("B2", b));
    CHECK(v.stage("Ab1", replacement));
    fixture("staged");
    auto both = [&] {
        CHECK(load(v, out) && out.size() == 2);
        CHECK(out.at(0).token == a.token && out.at(0).credentials == a.credentials);
        CHECK(out.at(1).token == b.token && out.at(1).credentials == b.credentials);
        fixture("clean");
    };
    both();
    for (QString failure : {"write", "status", "noop"}) {
        CHECK(v.stage("Ab1", replacement));
        fixture(failure);
        CHECK(!v.commit("Ab1", replacement));
        fixture("staged");
        both();
    }
    for (QString failure : {"mismatch", "malformed", "truncate", "list"}) {
        fixture(failure);
        QList<Pairing> rejected;
        CHECK(!load(v, rejected) && rejected.isEmpty());
        CHECK(!v.stage("Ab1", a));
        fixture(failure == "list" ? "clean" : "clearZ");
        both();
    }
    CHECK(v.stage("Ab1", replacement));
    fixture("remove");
    CHECK(v.commit("Ab1", replacement));
    fixture("staged");
    fixture("remove");
    CHECK(!v.forget("Ab1"));
    fixture("ok");
    CHECK(load(v, out) && out.size() == 2 && out.first().credentials == replacement.credentials);
    CHECK(v.forget("Ab1") && load(v, out) && out.size() == 1 && out.first().token == b.token);
    CHECK(v.forget("B2") && load(v, out) && out.isEmpty());
    fixture("clean");

}
