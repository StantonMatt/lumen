#include "home.h"
#include <QApplication>
#include <QHostAddress>
#include <QMenu>
#include <QPushButton>
#include <QTemporaryDir>
#include <QTest>
#include <thread>

// Fake both boundaries. No real wallet, Tailscale or desktop is needed.
static QList<Pairing> stored;
static QByteArray staged;
static bool locked, writable = true;
static bool canForget = true;
Vault::~Vault() = default;
bool Vault::load(QList<Pairing> &out) { out = stored; return !locked; }
bool Vault::stage(const QString &, const Pairing &p) { staged = p.credentials; return writable; }
bool Vault::commit(const QString &id, const Pairing &p)
{
    if (!writable || staged != p.credentials) return false;
    forget(id);
    stored.append(p);
    return true;
}
bool Vault::forget(const QString &id)
{
    if (!canForget) return false;
    return stored.removeIf([&](auto &p) { return deviceId(p.token) == id; });
}

static QByteArray snapshot;
static int status, requests, checks;
struct Call {
    LumenEvent callback;
    void *context;
    int send(int kind, int code = 0, QByteArray data = {})
    {
        return callback(context, kind, code, reinterpret_cast<const uint8_t *>(data.constData()), data.size());
    }
};
static Call *pending;

void *lumen_start(const char *address, const uint8_t *, size_t, LumenEvent event, void *context)
{
    auto call = new Call{event, context};
    if (*address) { ++requests; pending = call; }
    else if (snapshot.isNull()) call->send(7, 1);
    else call->send(10, 0, snapshot);
    return call;
}
void *lumen_check(const char *address, const uint8_t *, size_t n, LumenEvent event, void *context)
{
    if (!n) qFatal("Check must be authenticated");
    ++checks;
    auto call = new Call{event, context};
    call->send(12, QByteArray(address).startsWith("workstation/") ? 12 : status);
    return call;
}
void lumen_stop(void *p)
{
    if (pending == p) pending = nullptr;
    delete static_cast<Call *>(p);
}

static void settle()
{
    QCoreApplication::processEvents();
    QCoreApplication::sendPostedEvents(nullptr, QEvent::DeferredDelete);
    QCoreApplication::processEvents();
}

static void check(bool ok, int line)
{
    if (!ok) qFatal("Failed at line %d", line);
}
#define CHECK(test) check((test), __LINE__)

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    QTemporaryDir dir;
    CHECK(dir.isValid());
    QSettings::setPath(QSettings::NativeFormat, QSettings::UserScope, dir.path());
    app.setOrganizationName("ViewerTests");
    app.setApplicationName("Home");
    const auto token = QString("studio/A/") + QHostAddress(0x64400001).toString();
    const auto other = QString("workstation/B/") + QHostAddress(0x64400002).toString();
    CHECK(deviceId(token) == "A" && deviceId(token + "/x").isEmpty());
    CHECK(deviceId("studio/A/127.0.0.1").isEmpty());
    Home home;
    int streams = 0;
    QByteArray used;
    home.start = [&](Pairing p) { ++streams; used = p.credentials; };
    home.cancel = [&] { home.finished(); };
    auto key = [&](int k) { QTest::keyClick(&home, Qt::Key(k)); settle(); };
    snapshot = token.toUtf8();
    home.open();
    settle();
    CHECK(requests == 0 && checks == 0 && streams == 0);
    key(Qt::Key_Return);
    CHECK(pending && requests == 1);
    pending->send(1);
    settle();
    auto sheet = QApplication::activeModalWidget();
    CHECK(sheet);
    QTest::keyClick(sheet, Qt::Key_Escape);
    settle();
    CHECK(!pending && stored.isEmpty());
    key(Qt::Key_Return);
    std::thread writer([] { CHECK(!pending->send(11, 0, "old")); });
    writer.join();
    CHECK(staged == "old" && stored.isEmpty());
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Escape);
    CHECK(pending);
    pending->send(2, 0, "old");
    settle();
    CHECK(streams == 1 && used == "old" && stored.size() == 1);
    home.finished();
    settle();
    CHECK(checks > 0 && streams == 1 && !pending);
    auto list = home.findChild<QListWidget *>();
    auto menu = [&] {
        auto more = list->itemWidget(list->currentItem())->findChildren<QPushButton *>().last();
        more->click();
        auto popup = qobject_cast<QMenu *>(QApplication::activePopupWidget());
        CHECK(popup);
        return popup;
    };
    auto pick = [&](int action) {
        auto popup = menu();
        popup->actions()[action]->trigger();
        popup->close();
        settle();
    };
    pick(2);
    writable = false;
    CHECK(pending && pending->send(11, 0, "new") == 9);
    pending->send(7, 9);
    settle();
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Escape);
    settle();
    writable = true;
    key(Qt::Key_Return);
    CHECK(streams == 2 && used == "old");
    key(Qt::Key_Escape);
    pick(3);
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Return);
    settle();
    CHECK(stored.size() == 1);
    snapshot = (token + "\n" + other).toUtf8();
    home.open();
    settle();
    key(Qt::Key_Down);
    CHECK(list->currentItem()->data(Qt::UserRole) == "B");
    key(Qt::Key_Up);
    pick(3);
    canForget = false;
    QApplication::activeModalWidget()->findChildren<QPushButton *>().last()->click();
    settle();
    CHECK(stored.size() == 1 && streams == 2);
    key(Qt::Key_Return);
    CHECK(QApplication::activeModalWidget() && streams == 2);
    canForget = true;
    QApplication::activeModalWidget()->findChildren<QPushButton *>().last()->click();
    settle();
    CHECK(stored.isEmpty() && streams == 2);
    key(Qt::Key_Return);
    CHECK(pending && !pending->send(11, 0, "confirmed"));
    writable = false;
    pending->send(2, 0, "confirmed");
    settle();
    CHECK(!pending && stored.isEmpty() && streams == 2);
    int before = requests;
    writable = true;
    QApplication::activeModalWidget()->findChildren<QPushButton *>().last()->click();
    settle();
    CHECK(requests == before && streams == 3 && used == "confirmed");
    return 0;
}
