#include "apps.h"
#include "screen.h"
#include "stream.h"
#include <linux/input-event-codes.h>
#include <QFocusFrame>
#include <QAccessible>
#include <QApplication>
#include <QBuffer>
#include <QHostAddress>
#include <QLocalServer>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <QMenu>
#include <QPushButton>
#include <QTemporaryDir>
#include <QTest>
#include <QWindow>
#include <thread>

// Fake both boundaries. No real wallet, Tailscale or desktop is needed.
static QList<Pairing> stored;
static QByteArray staged;
static bool locked, writable = true;
static bool canForget = true;
Vault::~Vault() = default;
static Vault::Loaded wallet; // Somebody hasn't answered KDE's question yet.
static bool walletAsks;
void Vault::load(QObject *, Loaded done) { if (walletAsks) wallet = done; else done(!locked, stored); }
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
static bool more;
static int status, requests, checks, offers, confirmed;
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
    else call->send(10, more, snapshot);
    return call;
}
void *lumen_offer(const char *address, const uint8_t *, size_t n, LumenEvent event, void *context)
{
    if (!n || !QByteArray(address).startsWith("studio/")) qFatal("Unexpected takeover");
    ++offers;
    pending = new Call{event, context};
    pending->send(15, 0, QByteArray(32, 'x'));
    return pending;
}
void *lumen_check(const char *address, const uint8_t *, size_t n, LumenEvent event, void *context)
{
    if (!n) qFatal("Check must be authenticated");
    ++checks;
    auto call = new Call{event, context};
    call->send(12, QByteArray(address).startsWith("workstation/") ? 12 : status);
    return call;
}
int32_t lumen_face(const uint8_t *, size_t) { return -1; }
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

using Packet = std::array<int, 4>;
static QList<Packet> sent;

int32_t lumen_send(void *session, uint32_t kind, int32_t a, int32_t b, int32_t c, const uint8_t *data, size_t count)
{
    CHECK(session == pending);
    if (kind == 10) {
        CHECK(QByteArray(reinterpret_cast<const char *>(data), count) == QByteArray(32, 'x'));
        ++confirmed;
    }
    sent.append({int(kind), a, b, c});
    return 0;
}

static int audioStarts;
Audio::Audio(void *, std::function<void()>) { ++audioStarts; }
Audio::~Audio() = default;
Decoder::Decoder() {}
Decoder::~Decoder() = default;
void Decoder::start(QSize size, QSize) { dimensions = size; }
std::shared_ptr<AVFrame> Decoder::decode(const uint8_t *data, size_t size)
{
    if (!size || !data[0]) return {};
    auto f = std::shared_ptr<AVFrame>(av_frame_alloc(), [](AVFrame *frame) { av_frame_free(&frame); });
    if (data[0] == 't') dimensions.transpose();
    f->width = dimensions.width();
    f->height = dimensions.height();
    f->format = AV_PIX_FMT_NV12;
    CHECK(av_frame_get_buffer(f.get(), 32) == 0);
    for (int i = 0; i < 2; ++i)
        memset(f->data[i], i ? 128 : data[0] == 'd' ? 16 : 235, f->linesize[i] * (f->height >> i));
    return f;
}

// Connects again after a session. The window takes no Return in its first half second.
static void next(Home &home)
{
    CHECK(QTest::qWaitFor([&] { QTest::keyClick(&home, Qt::Key_Return); return pending != nullptr; }));
}

static void waitingTest()
{
    // So many come at once, and that long after them another one. Only a decoder that is really too slow turns it away.
    for (const auto [many, later, admitted] : {std::tuple(3, 900, true), {7, 900, true}, {8, 300, true}, {8, 301, false}, {63, 300, true}, {64, 0, false}}) {
        Waiting waiting;
        for (int i = 1; i <= many; ++i) CHECK(waiting.admits(i, 0));
        CHECK(waiting.admits(many + 1, later) == admitted);
        waiting.finished(1, {}, later);
        CHECK(waiting.admits(many + 2, 0));
    }
    // The window hears once, however many follow, and gets the newest picture and the last failure in their order.
    const auto image = [] { return std::shared_ptr<AVFrame>(av_frame_alloc(), [](AVFrame *p) { av_frame_free(&p); }); };
    Waiting waiting;
    CHECK(waiting.summary().isEmpty());
    const auto last = image();
    using Taken = std::map<uint32_t, std::shared_ptr<AVFrame>>;
    for (int seq : {1, 5, 6, 7, 8, 9}) CHECK(waiting.admits(seq, 10));
    CHECK(waiting.finished(1, image(), 12) && !waiting.finished(5, last, 30) && !waiting.finished(6, {}, 31));
    CHECK(waiting.take(72) == Taken({{5, last}, {6, {}}}));
    CHECK(last.use_count() == 1);
    CHECK(waiting.finished(7, {}, 80) && !waiting.finished(8, {}, 80) && !waiting.finished(9, last, 80));
    CHECK(waiting.take(81) == Taken({{8, {}}, {9, last}}) && waiting.take(81).empty());
    CHECK(waiting.summary() == "shown=2 overtaken=1 rejected=0 failed=3 missing=3 decoder_ms_max=70 window_ms_max=60");
}

static void sessionTest(Home &home)
{
    Input pointer([](int kind, int x, int y, int c) { sent.append({kind, x, y, c}); });
    for (QPointF p : {QPointF(12.5, 28.5), QPointF(811, 627), QPointF(811, 627)}) {
        QMouseEvent move(QEvent::MouseMove, p, p, Qt::NoButton, Qt::NoButton, Qt::NoModifier);
        CHECK(pointer.pointer(&move, QRect(12, 28, 800, 600)));
    }
    CHECK((sent == QList<Packet>{{1, 0, 0, 0}, {1, 65535, 65535, 0}, {1, 65535, 65535, 0}}));
    const QRect video(12, 28, 800, 600);
    auto move = [&](QPointF p) {
        QMouseEvent event(QEvent::MouseMove, p, p, Qt::NoButton, Qt::NoButton, Qt::NoModifier);
        pointer.pointer(&event, video);
    };
    sent.clear();
    move({412, 328});
    pointer.leave({412, 328}, video); // A notification covered the pointer.
    CHECK((sent == QList<Packet>{{1, 32768, 32768, 0}}));
    sent.clear();
    move({811, 627});
    sent.clear();
    move({412, 640});
    move({412, 650});
    pointer.leave({412, 660}, video);
    CHECK((sent == QList<Packet>{{1, 32768, 65535, 0}}));
    move({21, 328});
    pointer.leave({21, 328}, video); // Wayland may have no newer position.
    pointer.leave({0, 328}, video);
    CHECK((sent.size() == 3 && sent.last() == Packet{1, 0, 32768, 0}));
    // The way of a fast mouse out of the picture, and where it ends for the host.
    for (auto [from, to, x, y] : {
             std::tuple{QPointF(412, 551), QPointF(412, 591), 32768, 65535}, // 40 in one step
             {QPointF(732, 328), QPointF(772, 328), 65535, 32768},
             {QPointF(92, 328), QPointF(52, 328), 0, 32768},
             {QPointF(412, 104), QPointF(412, 64), 32768, 0},
             {QPointF(22, 541), QPointF(22, 581), 819, 65535}, // Down along the left edge
             {QPointF(412, 607), QPointF(412, 591), 32768, 61494}, // Away from the edge
             {QPointF(412, 590), QPointF(412, 591), 32768, 61494}, // Slow, so something covered it.
             {QPointF(412, 246), QPointF(412, 546), 32768, 56579}}) { // Fast, but 80 is the most.
        move(from);
        move(to);
        pointer.leave(to.toPoint(), video);
        CHECK((sent.last() == Packet{1, x, y, 0}));
    }
    // What came before it left, or before another window had the keyboard, doesn't count when it comes back.
    move({412, 100});
    pointer.release();
    move({412, 591});
    pointer.leave({412, 591}, video);
    CHECK((sent.last() == Packet{1, 32768, 61494, 0}));
    sent.clear();
    QMouseEvent down(QEvent::MouseButtonPress, {100, 100}, {}, Qt::LeftButton, Qt::LeftButton, {});
    pointer.pointer(&down, video);
    pointer.leave({900, 100}, video);
    CHECK(sent.size() == 1 && sent.last()[0] == 2);
    pointer.release();
    pointer.leave({100, 0}, video);
    CHECK(sent.last() == Packet{5});
    for (auto [area, picture, place] : {
             std::tuple{QSize(2065, 1335), QSize(2064, 1336), QRect(0, 0, 2064, 1336)}, // Made for this place.
             {QSize(2226, 1440), QSize(2226, 1442), QRect(0, -1, 2226, 1442)},
             {QSize(2560, 1336), QSize(2064, 1336), QRect(248, 0, 2064, 1336)}, // Bars at the sides
             {QSize(2065, 1335), QSize(1920, 1242), QRect(1, 0, 2063, 1335)}, // Any other is scaled.
             {QSize(2560, 1440), QSize(1920, 1080), QRect(0, 0, 2560, 1440)}})
        CHECK(Screen::fit(area, picture) == place);
    Stream stream(home);
    auto screen = stream.findChild<QOpenGLWidget *>();
    CHECK(screen);
    auto picture = [&](int features = 3) {
        CHECK(pending);
        sent.clear();
        const int before = audioStarts;
        pending->send(3, (64 << 16) | 48, QByteArray(1, char(features)));
        pending->send(4, 1, QByteArray(1, 0));
        CHECK(QTest::qWaitFor([] { return sent.contains({8, 1, 1, 0}); }));
        CHECK(!sent.contains({9}));
        pending->send(4, 2, "picture");
        CHECK(QTest::qWaitFor([&] { return audioStarts > before; }));
        CHECK(sent.contains({9}) == bool(features & 2));
        CHECK(screen->isValid() && !home.isVisible() && sent.contains({8, 2, 0, 0}));
    };
    auto key = [&](int code, bool down, int symbol = Qt::Key_unknown, Qt::KeyboardModifiers mods = {}) {
        QKeyEvent event(down ? QEvent::KeyPress : QEvent::KeyRelease, symbol, mods, code + 8, 0, 0);
        QApplication::sendEvent(screen, &event);
    };
    QTest::keyClick(&home, Qt::Key_Return);
    picture();
    pending->send(7, 17);
    settle();
    CHECK(!pending && home.isVisible() && QSettings().value("A/last").toString().startsWith(issue(17)));
    const Packet shown{14, screen->width(), screen->height()}; // Remembered for the next window, and as it is after a drop
    sent.clear();
    QTest::keyClick(&home, Qt::Key_Return);
    CHECK(sent.isEmpty()); // It was still meant for the other computer.
    next(home);
    CHECK(sent == QList{shown});
    picture();
    sent.clear();
    key(KEY_LEFTMETA, true);
    key(KEY_LEFTMETA, false);
    key(KEY_LEFTCTRL, true);
    CHECK(sent.isEmpty());
    key(KEY_C, true);
    key(KEY_C, false);
    CHECK(sent.contains({3, KEY_LEFTCTRL, 1}) && sent.contains({3, KEY_C, 1}));
    key(KEY_V, true);
    key(KEY_V, false);
    key(KEY_LEFTSHIFT, true);
    key(KEY_V, true);
    CHECK(sent.contains({6, KEY_V}) && sent.contains({6, KEY_V, 1}));
    QFocusEvent blur(QEvent::FocusOut);
    QApplication::sendEvent(screen, &blur);
    CHECK(sent.last() == Packet{5});
    key(KEY_W, true, Qt::Key_W);
    const auto chord = Qt::ControlModifier | Qt::AltModifier | Qt::ShiftModifier;
    key(KEY_W, false, Qt::Key_W, chord);
    CHECK(sent.contains({3, KEY_W, 0}));
    sent.clear();
    pending->send(7, 2);
    settle();
    CHECK(sent.contains(shown));
    picture();
    CHECK(QMetaObject::invokeMethod(&stream, "sleep", Q_ARG(bool, true)));
    CHECK(!pending);
    CHECK(QMetaObject::invokeMethod(&stream, "sleep", Q_ARG(bool, false)));
    picture(1);
    pending->send(7, 2);
    settle();
    key(KEY_W, true, Qt::Key_W, chord);
    CHECK(!pending && home.isVisible() && !stream.isVisible());

    // The way out stands in the bar, also with little room. In full screen a click that was meant for the picture doesn't end it.
    auto bar = stream.findChild<QWidget *>("bar");
    auto end = bar->findChild<QPushButton *>("end");
    const int usual = QApplication::doubleClickInterval();
    QApplication::setDoubleClickInterval(400);
    auto touchEdge = [&] {
        QMouseEvent edge(QEvent::MouseMove, QPointF(2, 0), QPointF(2, 0), Qt::NoButton, Qt::NoButton, {});
        QApplication::sendEvent(screen, &edge);
    };
    for (bool over : {false, true}) {
        next(home);
        picture();
        if (over) {
            stream.showFullScreen();
            stream.windowHandle()->resize(1280, 800); // The widget's own resize() would end full screen.
        } else stream.resize(stream.minimumSize());
        // A new latency value waits for the next picture, but not for long.
        auto status = bar->findChild<QLabel *>("latency");
        for (int ms : {170, 180}) {
            pending->send(13, ms << 16);
            settle();
            CHECK(!status->text().contains(QString::number(ms)));
            if (ms == 170) pending->send(4, 3, "picture");
            CHECK(QTest::qWaitFor([&] { return status->text().contains(QString::number(ms)); }, 400));
        }
        // Among many pictures it's drawn along with one of them, and the window has to show that one.
        auto shows = [&](int light) {
            return QTest::qWaitFor([&] {
                const auto image = stream.windowHandle()->screen()->grabWindow(stream.winId()).toImage();
                return qGray(image.pixel(screen->mapTo(&stream, screen->rect().center()))) == light;
            }, 400);
        };
        pending->send(4, 4, "dark");
        CHECK(shows(0));
        pending->send(13, 190 << 16);
        pending->send(4, 5, "picture");
        CHECK(QTest::qWaitFor([&] { return status->text().contains("190"); }, 400) && shows(255));
        CHECK(end->isVisible() && end->text() == "Disconnect" && end->width() >= end->sizeHint().width());
        CHECK(bar->rect().contains(QRect(end->mapTo(bar, QPoint()), end->size())));
        CHECK((bar->x() > 300) == over); // The corners stay free.
        if (over) {
            bar->hide();
            touchEdge();
            CHECK(bar->isVisible());
            // The first press after 0.4 s is swallowed, so the second one after 0.55 s must be too.
            QTest::qWait(400);
            QTest::mousePress(end, Qt::LeftButton);
            QTest::mouseRelease(end, Qt::LeftButton);
            QTest::qWait(150);
            QMouseEvent second(QEvent::MouseButtonDblClick, QPointF(5, 5), end->mapToGlobal(QPointF(5, 5)), Qt::LeftButton, Qt::LeftButton, {});
            QApplication::sendEvent(end, &second);
            QTest::mouseRelease(end, Qt::LeftButton);
            CHECK(pending && stream.isVisible());
        }
        QTest::mouseClick(end, Qt::LeftButton);
        CHECK(!pending && home.isVisible() && !stream.isVisible());
    }
    // Quitting opens no other window, also while it reconnects. Closing the window then leads to the start window.
    for (bool lost : {false, true}) for (bool quit : {true, false}) {
        next(home);
        picture();
        if (lost) { pending->send(7, 2); QTest::qWait(400); }
        if (quit) key(KEY_Q, true, Qt::Key_Q, chord); else stream.close();
        settle();
        CHECK(!pending && !stream.isVisible() && home.isVisible() == !quit);
        if (quit) home.finished(); // Here nothing really ends.
        settle();
    }
    // Somebody controls this desktop meanwhile: in full screen the name stays, by itself, until they have gone.
    {
        QLocalServer server;
        CHECK(server.listen(qEnvironmentVariable("XDG_RUNTIME_DIR") + "/lumen-native.sock"));
        home.open();
        // The start window asks about this desktop (H), the viewer says what it shows (V).
        auto accept = [&](char kind) {
            for (;;) {
                CHECK(QTest::qWaitFor([&] { return server.hasPendingConnections(); }, 6000));
                auto socket = server.nextPendingConnection();
                CHECK(QTest::qWaitFor([&] { return socket->bytesAvailable() > 0; }));
                const auto asked = socket->read(1);
                if (asked == QByteArray(1, kind)) return socket;
                CHECK(asked == "L"); // Who is allowed. It asks that with every change.
                delete socket;
            }
        };
        auto host = accept('H');
        auto says = [&](const QByteArray &name) { host->write(QByteArray(1, name.isEmpty() ? 1 : 2) + char(name.size()) + name); host->flush(); };
        auto name = bar->findChild<QToolButton *>();
        next(home);
        auto shown = accept('V');
        auto hears = [&](const QByteArray &names) {
            const auto message = QByteArray(1, char(names.size())) + names;
            return QTest::qWaitFor([&] { return shown->bytesAvailable() >= message.size(); }) && shown->readAll() == message;
        };
        picture();
        CHECK(hears("studio"));
        // The way on is that computer's own word. It comes after the name that has been verified, and is passed on.
        pending->send(24, 0, "macbook\nden");
        CHECK(hears("studio\nmacbook\nden") && name->text() == "studio › macbook › den");
        pending->send(24, 0, "macbook\nden\nattic\nloft");
        CHECK(hears("studio\nmacbook\nden\nattic"));
        // Too long for the bar: the one that is verified stays, and the last one, because the keys go there.
        const auto wide = QByteArray(63, 'm');
        pending->send(24, 0, wide + "\nden");
        CHECK(hears("studio\n" + wide + "\nden") && name->text() == "studio › … › den");
        CHECK(name->accessibleName() == "studio › " + wide + " › den");
        // With another window in front the keys go there.
        {
            QWidget front;
            front.show();
            front.activateWindow();
            CHECK(hears(""));
        }
        stream.activateWindow();
        CHECK(hears("studio\n" + wide + "\nden"));
        pending->send(24, 0, "");
        CHECK(hears("studio") && name->text() == "studio");
        says("galaxy");
        CHECK(QTest::qWaitFor([&] { return home.visited(); }) && stream.isFullScreen() && end->isVisible());
        CHECK(QTest::qWaitFor([&] { return !end->isVisible(); }) && bar->isVisible() && name->text() == "studio" && bar->width() < 200);
        CHECK(stream.childAt(bar->geometry().center()) == screen); // What lies beneath it can be clicked.
        touchEdge();
        CHECK(end->isVisible() && bar->width() > 300 && stream.childAt(bar->geometry().center()) != screen);
        CHECK(QTest::qWaitFor([&] { return !end->isVisible(); }) && bar->isVisible());
        says("");
        CHECK(QTest::qWaitFor([&] { return !bar->isVisible(); }));
        says("attic");
        CHECK(QTest::qWaitFor([&] { return bar->isVisible(); }) && !end->isVisible());
        delete host; // It restarts.
        CHECK(QTest::qWaitFor([&] { return !bar->isVisible(); }));
        shown->abort();
        host = accept('H');
        says("attic");
        shown = accept('V'); // Then it's told again what is in front.
        CHECK(hears("studio"));
        CHECK(QTest::qWaitFor([&] { return bar->isVisible(); }) && !end->isVisible());
        server.close();
        delete host;
        CHECK(QTest::qWaitFor([&] { return !bar->isVisible(); }));
        touchEdge();
        QTest::qWait(550);
        QTest::mouseClick(end, Qt::LeftButton);
        CHECK(!pending && home.isVisible());
        CHECK(hears(""));
        delete shown;
    }
    // The next one begins in full screen, with the bar over the picture again.
    next(home);
    picture();
    CHECK(stream.isFullScreen() && bar->isVisible());
    QTest::mouseClick(end, Qt::LeftButton);
    CHECK(pending);
    bar->hide();
    stream.showNormal(); // As KWin would, by itself.
    stream.windowHandle()->resize(1000, 700);
    settle();
    CHECK(bar->isVisible() && bar->width() == stream.width());
    QTest::mouseClick(end, Qt::LeftButton);
    CHECK(!pending && home.isVisible());
    QApplication::setDoubleClickInterval(usual);
    QSettings().remove("full");

    auto activate = [&] { next(home); settle(); };
    status = 11;
    home.open();
    settle();
    activate();
    CHECK(pending && !offers && !QApplication::activeModalWidget());
    status = 3;
    pending->send(7, 11);
    settle();
    for (auto key : {Qt::Key_Return, Qt::Key_Escape, Qt::Key_Close}) {
        activate();
        auto dialog = QApplication::activeModalWidget();
        CHECK(dialog && pending && !confirmed);
        if (key == Qt::Key_Close) dialog->close();
        else QTest::keyClick(dialog, key);
        settle();
        CHECK(!pending && !confirmed && !QApplication::activeModalWidget());
    }
    activate();
    status = 0;
    pending->send(7, 0); // The other viewer left.
    settle();
    CHECK(!pending && !confirmed && !QApplication::activeModalWidget());
    status = 3;
    home.open();
    settle();
    activate();
    pending->send(7, 14); // Expired. No automatic retry.
    settle();
    CHECK(!pending && !confirmed && !QApplication::activeModalWidget());
    for (int reason : {13, 3, 17}) {
        int before = requests;
        activate();
        auto dialog = QApplication::activeModalWidget();
        CHECK(dialog && pending);
        dialog->findChildren<QPushButton *>().last()->click();
        settle();
        int accepted = reason == 13 ? 1 : reason == 3 ? 2 : 3;
        CHECK(confirmed == accepted && offers == accepted + 5);
        picture();
        if (reason == 3) {
            CHECK(QMetaObject::invokeMethod(&stream, "sleep", Q_ARG(bool, true)));
            CHECK(QMetaObject::invokeMethod(&stream, "sleep", Q_ARG(bool, false)));
            picture();
            pending->send(7, 2);
            settle();
        }
        pending->send(7, reason);
        settle();
        CHECK(!pending && offers == accepted + 5 && confirmed == accepted);
        CHECK(requests == before + (reason == 3 ? 2 : 0));
        CHECK(home.isVisible() && !stream.isVisible());
        CHECK(QSettings().value("A/last").toString().startsWith(issue(reason)));
    }
}

// A message of protocol/src/apps.rs: three monitors, you see the middle one.
struct Opened { int id, program, monitor, flags; const char *title; };
static QByteArray list(const QList<QByteArray> &names, std::optional<QList<Opened>> windows = {})
{
    QByteArray data;
    auto put = [&](std::initializer_list<int> bytes, const QByteArray &text) {
        for (int b : bytes) data += char(b);
        data += char(text.size());
        data += text;
    };
    if (windows) for (int b : {0, 3, 1, 0, int(names.size())}) data += char(b);
    for (int i = 0; i < names.size(); ++i) put({0, i}, names[i]);
    for (const auto &w : windows.value_or(QList<Opened>{})) put({0, w.id, 0, w.program, w.monitor, w.flags}, w.title);
    return data;
}

// The same as the Mac's, in mac/tests/main.swift.
static void appsTest(Home &home)
{
    const QList<QByteArray> names{"Text Editor", "Photos", "Music", "Mail"};
    const auto open = list(names, QList<Opened>{{10, 0, 1, 4, "Trip notes.txt"}, {13, 2, 2, 1, "Coast radio"}, {11, 1, 0, 0, "North coast.jpg"},
                                               {12, 3, 0, 8, "Canción"}, {14, 3, 2, 3, ""}, {15, 0, 1, 0, "To do"}});
    auto titles = [](const AppList &list) { QStringList all; for (auto &row : list.rows) all << row.title; return all; };
    using Pick = std::optional<std::pair<int, int>>;
    using Answer = std::pair<bool, QString>;
    {
        AppList list;
        list.starts = true;
        CHECK(list.chosen == -1 && list.nothing().isEmpty());
        list.search("coast"); // Before the computer has answered.
        list.read(1, open);
        CHECK((titles(list) == QStringList{"Coast radio", "North coast.jpg"}) && list.rows[0].beside == "Right" && list.rows[1].beside == "Left" && list.chosen == 0);
        CHECK(list.rows[0].below == "Music · Minimized");
        for (auto [text, found] : {std::pair<QString, QStringList>{"CANCION", {"Canción"}}, {"ＣＯＡＳＴ photos", {"North coast.jpg"}}, {"coast mail", {}}, {"mail", {"Canción", "Mail"}}}) {
            list.search(text);
            CHECK(titles(list) == found);
        }
        CHECK(list.rows[1].below == "Minimized" && list.rows[1].beside == "Other desktop" && list.marks("Mail").size() == 1);
        list.search("cio");
        CHECK((list.marks("Canción") == QList<std::pair<qsizetype, qsizetype>>{{3, 3}}));
        list.search(" ");
        CHECK((titles(list) == QStringList{"Here", "Trip notes.txt", "To do", "Left monitor", "North coast.jpg", "Canción", "Right monitor", "Coast radio", "Other desktop", "Mail"}));
        CHECK(list.rows[0].monitors == std::set{1} && list.rows[3].monitors == std::set{0} && list.rows[8].monitors == std::set{2} && list.rows[5].alert);
        // Return alone brings what was used last somewhere else. If everything is here, not the window in use.
        CHECK(list.chosen == 7);
        for (auto [windows, chosen] : {std::pair<QList<Opened>, QString>{{{1, 0, 1, 4, "a"}, {2, 0, 1, 0, "b"}, {3, 0, 0, 2, "c"}}, "c"}, {{{1, 0, 1, 4, "a"}, {2, 0, 1, 0, "b"}}, "b"},
                                       {{{1, 0, 1, 0, "a"}, {2, 0, 1, 4, "b"}}, "a"}, {{{1, 0, 1, 4, "a"}}, "a"}}) {
            AppList fresh;
            fresh.read(1, ::list(names, windows));
            CHECK(fresh.rows[fresh.chosen].title == chosen);
        }
        // Arrow keys go over the headings, and through the button below back to the top.
        QList<int> way;
        for (int step : {1, 1, 1, 1, 1, 1, 1, -1, -1, -1}) { list.move(step); way << list.chosen; }
        CHECK((way == QList<int>{9, 10, 1, 2, 4, 5, 7, 5, 4, 2}) && list.pick() == Pick({1, 15}));
        // Nothing moves by itself, but a row follows its window. The next letter shows the rest.
        const auto later = ::list(names, QList<Opened>{{16, 1, 1, 0, "New"}, {11, 1, 1, 1, "South coast.jpg"}, {14, 3, 2, 3, ""}});
        list.read(1, later);
        CHECK(list.rows.size() == 10 && list.rows[4].title == "South coast.jpg" && list.rows[1].title == "Trip notes.txt");
        list.search("");
        CHECK((titles(list) == QStringList{"Here", "New", "South coast.jpg", "Other desktop", "Mail"}));
        // A row waits for its own answer, says why it failed and can be tried again. Others don't have to wait.
        list.choose(1);
        list.choose(0); // A heading.
        CHECK(list.chosen == 1 && list.pick() == Pick({1, 16}) && !list.pick());
        CHECK(list.answer(1, 11, 0) == Answer(false, {}) && list.answer(1, 16, 2) == Answer(false, "Already closed"));
        list.read(1, later);
        CHECK(list.rows[1].beside == "Already closed" && list.rows[1].failed && list.pick() == Pick({1, 16}));
        list.choose(2);
        CHECK(list.pick() == Pick({1, 11}) && list.answer(1, 16, 0) == Answer(false, {}) && list.answer(1, 11, 3) == Answer(false, "Couldn’t move"));
        CHECK(list.pick() && list.answer(1, 11, 1) == Answer(true, {}) && list.answer(1, 11, 0) == Answer(true, "Photos moved here"));
        // Typing on doesn't undo a request, even if the row is no longer there. But the row can be picked again.
        list.search("coast");
        CHECK(list.pick() == Pick({1, 11}) && !list.pick());
        list.search("zz");
        CHECK(list.answer(1, 11, 0) == Answer(true, "Photos moved here"));
        list.search("coast");
        CHECK(list.pick() == Pick({1, 11}));
        // What isn't open can be started under the same name.
        list.search("calc");
        CHECK(list.nothing() == "No matches" && list.chosen == list.rows.size());
        list.turn();
        CHECK(list.starting && list.query == "calc" && list.chosen == -1 && list.nothing().isEmpty());
        list.read(2, ::list({"Calculator", "Files"}));
        CHECK(titles(list) == QStringList{"Calculator"} && list.pick() == Pick({2, 0}) && !list.pick() && list.rows[0].beside == "Starting…");
        CHECK(list.answer(2, 0, 3) == Answer(false, "Couldn’t start") && list.pick() == Pick({2, 0}) && list.answer(2, 0, 0) == Answer(true, "Calculator started"));
        list.turn();
        CHECK(!list.starting && list.query.isEmpty() && list.rows.size() == 5);
        list.read(1, QByteArray(1, 1));
        CHECK(list.nothing() == "The desktop is locked" && list.rows.isEmpty() && !list.turns() && list.chosen == -1);
        list.read(1, ::list(names, QList<Opened>{}));
        CHECK(list.nothing() == "No open apps" && list.turns());
    }
    // The real list in a session.
    Stream stream(home);
    auto screen = stream.findChild<QOpenGLWidget *>();
    auto apps = static_cast<Apps *>(stream.findChild<QWidget *>("apps"));
    QPushButton *button = nullptr;
    for (auto b : stream.findChild<QWidget *>("bar")->findChildren<QPushButton *>()) if (b->isCheckable()) button = b;
    next(home);
    CHECK(pending && button->isHidden());
    pending->send(3, (64 << 16) | 48, QByteArray(1, 3));
    pending->send(4, 2, "picture");
    CHECK(QTest::qWaitFor([&] { return !home.isVisible(); }));
    stream.resize(900, 760);
    stream.activateWindow();
    QTest::qWait(50);
    // The shortcut is the other computer's until it offers its windows.
    auto shortcut = [](QWidget *on) {
        QKeyEvent key(QEvent::KeyPress, Qt::Key_O, Qt::ControlModifier | Qt::AltModifier | Qt::ShiftModifier, KEY_O + 8, 0, 0);
        QApplication::sendEvent(on, &key);
    };
    shortcut(screen);
    CHECK(!apps->open() && sent.contains({3, KEY_O, 1, 0}));
    pending->send(19, 7);
    settle();
    CHECK(button->isVisible() && button->isEnabled() && QSettings().value("A/apps").toBool());
    auto click = [&](QEvent::Type type, QWidget *on, QPoint at) {
        QMouseEvent event(type, at, on->mapToGlobal(at), Qt::LeftButton, type == QEvent::MouseButtonRelease ? Qt::NoButton : Qt::LeftButton, {});
        QApplication::sendEvent(on, &event);
    };
    auto count = [&](int kind) { return std::ranges::count_if(sent, [kind](auto &p) { return p[0] == kind; }); };
    sent.clear();
    button->click();
    CHECK(apps->open() && button->isChecked() && sent.contains({5, 0, 0, 0}) && sent.contains({11, 5, 0, 0}));
    pending->send(20, 1, open);
    settle();
    QTest::qWait(50); // It draws itself, and asks for the icons on screen, once each.
    CHECK(count(11) == 5 && sent.contains({11, 3, 3, 0}) && apps->list.chosen == 7);
    // Nothing reaches the computer meanwhile: no key, no mouse.
    sent.clear();
    CHECK(QApplication::focusWidget() == apps->field);
    QTest::keyClicks(apps->field, "no");
    QMouseEvent moved(QEvent::MouseMove, QPointF(9, 300), QPointF(9, 300), Qt::NoButton, Qt::NoButton, {});
    QApplication::sendEvent(screen, &moved);
    CHECK(sent.isEmpty() && apps->list.query == "no");
    QTest::keyClicks(apps->field, "\b\b");
    QTest::keyClick(apps->field, Qt::Key_Up);
    QTest::keyClick(apps->field, Qt::Key_Up);
    CHECK(apps->list.chosen == 4);
    QTest::keyClick(apps->field, Qt::Key_Return);
    CHECK(sent.last() == Packet({11, 1, 11, 0}) && apps->open());
    pending->send(20, 4, QByteArray("\1\0\13\0", 4));
    settle();
    CHECK(!apps->open() && !button->isChecked() && sent.last() == Packet({11, 0, 0, 0}) && apps->list.rows.isEmpty() && screen->hasFocus());
    pending->send(20, 1, open); // Too late.
    settle();
    CHECK(!apps->open() && apps->list.rows.isEmpty());
    // Nothing of it is left, also not for Ctrl+Z or the next opening. What comes from there is shown as it is.
    button->click();
    QTest::keyClicks(apps->field, "budget");
    QTest::keyClick(apps->field, Qt::Key_Escape);
    button->click();
    QTest::keyClick(apps->field, Qt::Key_Z, Qt::ControlModifier);
    CHECK(apps->open() && apps->field->text().isEmpty());
    sent.clear();
    pending->send(20, 1, list({"<b>Mail</b>"}, QList<Opened>{{1, 0, 0, 0, "<i>Hi</i>"}}));
    settle();
    QTest::qWait(50);
    CHECK(sent.contains({11, 3, 0, 0}) && apps->view->item(1)->toolTip().contains("&lt;i&gt;"));
    QTest::keyClicks(apps->field, "qqq"); // Nothing matches, so the button below is chosen. Its ring goes with the next letters.
    auto rings = [&] {
        auto button = apps->findChild<QPushButton *>();
        return std::ranges::count_if(apps->findChildren<QWidget *>(), [&](auto w) { return w->geometry() == button->geometry().adjusted(-4, -4, 4, 4); });
    };
    CHECK(rings() == 1);
    QTest::keyClicks(apps->field, "\b\b\b");
    CHECK(rings() == 0);
    // Icons go with the list: one that has arrived is asked for again.
    QByteArray png(2, 0);
    QBuffer buffer;
    CHECK(buffer.open(QBuffer::WriteOnly) && QPixmap(96, 96).save(&buffer, "PNG"));
    pending->send(20, 3, png + buffer.data());
    settle();
    sent.clear();
    CHECK(apps->icon(0, "Mail").size() == QSize(96, 96) && sent.isEmpty()); // Not the letter that stands in for one.
    button->click();
    button->click();
    pending->send(20, 1, list({"<b>Mail</b>"}, QList<Opened>{{1, 0, 0, 0, "<i>Hi</i>"}}));
    settle();
    QTest::qWait(50);
    CHECK(sent.contains({11, 3, 0, 0}));
    // A double click on the button below a long page of programs: the first click makes the list smaller, the second one lands on
    // the picture. It closes nothing, and the keyboard stays with the search. Through all of Qt, as a real mouse.
    auto mouse = [&, time = 1000](QPoint at) mutable {
        for (auto type : {QEvent::MouseButtonPress, QEvent::MouseButtonRelease}) {
            const Qt::MouseButtons down = type == QEvent::MouseButtonPress ? Qt::LeftButton : Qt::NoButton;
            qt_handleMouseEvent(stream.windowHandle(), at, stream.mapToGlobal(at), down, Qt::LeftButton, type, {}, time += 20);
            QCoreApplication::processEvents();
        }
    };
    auto other = apps->findChildren<QPushButton *>().last();
    other->click();
    QList<QByteArray> programs;
    for (int i = 0; i < 30; ++i) programs << "Program " + QByteArray::number(i);
    pending->send(20, 2, list(programs));
    settle();
    CHECK(apps->list.starting && apps->list.rows.size() == 30);
    const auto below = other->mapTo(&stream, other->rect().center());
    CHECK(stream.childAt(below) == other);
    int doubled = 0;
    struct Count : QObject { int *n; bool eventFilter(QObject *, QEvent *e) override { *n += e->type() == QEvent::MouseButtonDblClick; return false; } } counter;
    counter.n = &doubled;
    screen->installEventFilter(&counter);
    sent.clear();
    mouse(below);
    CHECK(!apps->list.starting && stream.childAt(below) == screen);
    mouse(below);
    screen->removeEventFilter(&counter);
    CHECK(doubled == 1 && apps->open() && QApplication::focusWidget() == apps->field);
    QKeyEvent letter(QEvent::KeyPress, Qt::Key_H, {}, KEY_H + 8, 0, 0, "h"); // As from a real keyboard. The picture would send it on.
    QApplication::sendEvent(QApplication::focusWidget(), &letter);
    CHECK(apps->list.query == "h" && count(2) == 0 && count(3) == 0);
    QTest::keyClick(apps->field, Qt::Key_Return);
    pending->send(20, 4, QByteArray("\1\0\1\0", 4));
    settle();
    CHECK(std::ranges::any_of(stream.findChildren<QLabel *>(), [](auto l) { return l->isVisible() && l->text() == "<b>Mail</b> moved here" && l->textFormat() == Qt::PlainText; }));
    // A double click on a row: the answer comes before its second click, which must not land on the picture.
    button->click();
    pending->send(20, 1, open);
    settle();
    const auto place = apps->view->visualItemRect(apps->view->item(4)).center();
    click(QEvent::MouseButtonPress, apps->view->viewport(), place);
    click(QEvent::MouseButtonRelease, apps->view->viewport(), place);
    CHECK(sent.last() == Packet({11, 1, 11, 0}));
    pending->send(20, 4, QByteArray("\1\0\13\0", 4));
    settle();
    CHECK(!apps->open());
    sent.clear();
    click(QEvent::MouseButtonDblClick, screen, {200, 200});
    click(QEvent::MouseButtonRelease, screen, {200, 200});
    CHECK(count(2) == 0);
    QTest::qWait(QApplication::doubleClickInterval() + 20);
    click(QEvent::MouseButtonPress, screen, {200, 200});
    click(QEvent::MouseButtonRelease, screen, {200, 200});
    CHECK(count(2) == 2);
    // A click on the picture only closes the list. The shortcut opens and closes it.
    button->click();
    sent.clear();
    click(QEvent::MouseButtonPress, screen, {200, 200});
    click(QEvent::MouseButtonRelease, screen, {200, 200});
    CHECK(!apps->open() && count(2) == 0);
    for (QWidget *on : QList<QWidget *>{screen, apps->field}) {
        const bool was = apps->open();
        shortcut(on);
        CHECK(apps->open() == !was);
    }
    // Many windows: the chosen one is on screen from the start, and the list stays inside the window.
    button->click();
    QList<Opened> many;
    for (int i = 0; i < 60; ++i) many.append({i, 0, i < 59 ? 1 : 2, 0, "Window"});
    pending->send(20, 1, list(names, many));
    settle();
    CHECK(apps->list.chosen == 61 && apps->view->viewport()->rect().contains(apps->view->visualItemRect(apps->view->item(61))));
    CHECK(stream.rect().contains(apps->geometry().adjusted(10, 10, -10, -10)));
    // Another window comes to the front: the list goes, and its titles with it.
    {
        QWidget front;
        front.show();
        front.activateWindow();
        CHECK(QTest::qWaitFor([&] { return !stream.isActiveWindow(); }) && !apps->open() && apps->list.rows.isEmpty());
    }
    stream.activateWindow();
    CHECK(QTest::qWaitFor([&] { return stream.isActiveWindow(); }));
    button->click();
    CHECK(apps->open());
    pending->send(20, 1, open);
    settle();
    // The connection breaks: the titles go at once, but the button keeps its place.
    pending->send(7, 2);
    settle();
    CHECK(!apps->open() && apps->list.rows.isEmpty() && button->isVisible() && !button->isEnabled());
    // It comes back without a list: then the button goes, now and the next time.
    pending->send(3, (64 << 16) | 48, QByteArray(1, 3));
    pending->send(4, 3, "picture");
    pending->send(19, 0);
    CHECK(QTest::qWaitFor([&] { return button->isHidden(); }) && !QSettings().value("A/apps").toBool());
    stream.close();
    settle();
    CHECK(home.isVisible());
    QSettings().remove("A/apps");
}

static void phoneTest(Home &home)
{
    // A sleeping phone holds up only itself.
    auto list = home.findChild<QListWidget *>();
    more = true;
    snapshot = ("early/E/" + QHostAddress(0x64400005).toString()).toUtf8();
    home.open();
    settle();
    QTest::keyClicks(&home, "early");
    CHECK(list->currentItem()->data(Qt::AccessibleTextRole).toString().startsWith("early"));
    more = false;
    snapshot = ("galaxy/P/" + QHostAddress(0x64400003).toString() + "/phone").toUtf8();
    stored = {{QString::fromUtf8(snapshot).section('/', 0, 2), "key"}};
    status = 2;
    home.open();
    settle();
    QTest::qWait(1100); // Letters typed within a second belong together.
    QTest::keyClicks(&home, "gal");
    CHECK(list->currentItem()->data(Qt::AccessibleTextRole) == "galaxy, Not shared");
    Stream stream(home);
    auto screen = stream.findChild<QOpenGLWidget *>();
    auto picture = [&](int features, const char *data = "picture") {
        static int id = 0;
        if (features >= 0) pending->send(3, (90 << 16) | 200, QByteArray(1, char(features)));
        sent.clear();
        pending->send(4, ++id, data);
        CHECK(QTest::qWaitFor([] { return sent.contains({8, id, 0, 0}); }));
        settle();
    };
    auto key = [&](int code, int symbol, QString text = {}, Qt::KeyboardModifiers mods = {}) {
        for (auto type : {QEvent::KeyPress, QEvent::KeyRelease}) {
            QKeyEvent event(type, symbol, mods, code + 8, 0, 0, text);
            QApplication::sendEvent(screen, &event);
        }
    };
    auto back = [&] {
        for (auto b : stream.findChildren<QToolButton *>()) if (b->text() == "Back") return b;
        qFatal("No Back button");
    };
    stream.setWindowState(Qt::WindowFullScreen); // As a desktop's session left it.
    next(home);
    picture(16);
    CHECK(QTest::qWaitFor([&] { return !home.isVisible(); }));
    auto shape = [&] { return double(screen->width()) / screen->height(); };
    QTest::qWait(300); // Qt brings back the full screen a moment later.
    CHECK(back()->isVisible() && back()->isEnabled() && qAbs(shape() - .45) < .01 && !stream.isFullScreen());
    sent.clear();
    back()->click();
    key(KEY_SEMICOLON, Qt::Key_Ntilde, "ñ");
    key(KEY_ENTER, Qt::Key_Return, "\r");
    key(KEY_Q, Qt::Key_A, "\x01", Qt::ControlModifier); // The letter counts, not its place on the keyboard.
    QInputMethodEvent composed;
    composed.setCommitString("é😀");
    QApplication::sendEvent(screen, &composed);
    CHECK((sent == QList<Packet>{{3, KEY_BACK, 1}, {3, KEY_BACK, 0}, {3, 0xf1, 0, 2}, {3, KEY_ENTER, 1}, {3, KEY_ENTER, 0},
                                 {6, KEY_A}, {3, 0xe9, 0, 2}, {3, 0xf600, 0, 3}}));
    sent.clear();
    composed.setCommitString(QString(200, u'a')); // It goes out in parts, and what follows waits for its end.
    QApplication::sendEvent(screen, &composed);
    key(KEY_ENTER, Qt::Key_Return, "\r");
    CHECK(sent.size() == 8);
    CHECK(QTest::qWaitFor([] { return sent.size() == 202; }) && sent.last() == Packet({3, KEY_ENTER, 0}));
    stream.showFullScreen();
    picture(-1, "turned");
    stream.showNormal();
    CHECK(QTest::qWaitFor([&] { return shape() > 2; }));
    pending->send(7, 2); // Reconnected, and meanwhile the phone took control away. The clipboard goes with it.
    settle();
    picture(2);
    auto watching = [&] {
        for (auto l : stream.findChildren<QLabel *>()) if (l->text() == "View only") return l->isVisible();
        return false;
    };
    CHECK(QTest::qWaitFor([&] { return watching() && !back()->isEnabled(); }));
    CHECK(!sent.contains({9}));
    sent.clear();
    key(KEY_SEMICOLON, Qt::Key_Ntilde, "ñ");
    CHECK(sent.isEmpty());
    auto end = [] { pending->send(7, 17); settle(); };
    end();
    // Both come back the way they were left, whatever the other one did meanwhile.
    const auto desk = "studio/A/" + QHostAddress(0x64400001).toString();
    snapshot += "\n" + desk.toUtf8();
    stored.append({desk, "key"});
    home.open();
    settle();
    auto opens = [&](const char *name) {
        for (int i = 0; i < list->count(); ++i)
            if (list->item(i)->data(Qt::AccessibleTextRole).toString().startsWith(name)) list->setCurrentRow(i);
        next(home);
        picture(0);
        return stream.windowHandle()->windowStates(); // On Wayland this counts, whatever the widget says.
    };
    CHECK(opens("galaxy") == Qt::WindowNoState);
    qApp->sync(); // No window manager confirms the full screen here, so a late event from X11 would take it back.
    stream.showFullScreen();
    end();
    CHECK(opens("galaxy") == Qt::WindowFullScreen);
    end();
    CHECK(opens("studio") == Qt::WindowNoState);
    stream.resize(700, 500);
    end();
    CHECK(opens("studio") == Qt::WindowNoState && stream.size() == QSize(700, 500));
    qApp->sync();
    stream.showMaximized();
    end();
    CHECK(opens("studio") & Qt::WindowMaximized);
    end();
    QSettings().setValue("screen", "unplugged");
    CHECK(!(opens("studio") & Qt::WindowMaximized) && stream.size() == QSize(700, 500));
    end();
}

// The host's question never comes as a window that could have the keyboard, and never without the whole name.
static void askTest()
{
    for (const QString &name : {QString(63, 'W'), QString(28, 'm'), QString("workstation").repeated(5) + "-12345678"}) {
        CHECK(breakable(name).remove(QChar(0x200b)) == name);
        for (const auto &part : breakable(name).split(QChar(0x200b))) CHECK(!part.isEmpty() && part.size() <= 19); // One line of any letter.
    }
#ifdef LUMEN_ASK
    for (const char *platform : {"xcb", "offscreen"}) {
        int line[2];
        CHECK(!socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, line));
        const QByteArray about = "Virtual-0\ngalaxy\n492071\n0\n5\n";
        CHECK(::write(line[0], about.constData(), about.size()) == about.size());
        QProcess ask;
        auto environment = QProcessEnvironment::systemEnvironment();
        environment.remove("WAYLAND_DISPLAY");
        environment.insert("QT_QPA_PLATFORM", platform);
        ask.setProcessEnvironment(environment);
        ask.setChildProcessModifier([&] { dup2(line[1], 0); });
        ask.start(LUMEN_ASK, QStringList{});
        CHECK(ask.waitForStarted());
        ::close(line[1]);
        CHECK(ask.waitForFinished(4000) && ask.exitStatus() == QProcess::NormalExit && ask.exitCode() == 1);
        char said;
        CHECK(::read(line[0], &said, 1) <= 0);
        ::close(line[0]);
    }
#endif
}

static QStringList words(QWidget &window)
{
    QStringList all;
    for (auto l : window.findChildren<QLabel *>()) if (l->isVisible() && !l->text().isEmpty()) all << l->text();
    return all;
}

// The real program. Whatever it is given, it answers before its window, the wallet and the settings.
static void optionsTest()
{
    for (const auto &[option, code, out, error] : {std::tuple{"--version", 0, "Lumen " LUMEN_VERSION "\n", ""},
             std::tuple{"--versoin", 2, "", "Lumen doesn't know \"--versoin\", only --version\n"},
             std::tuple{"studio", 2, "", "Lumen doesn't know \"studio\", only --version\n"}}) {
        QTemporaryDir own;
        QProcess viewer;
        auto environment = QProcessEnvironment::systemEnvironment();
        environment.insert("XDG_RUNTIME_DIR", own.path());
        environment.insert("XDG_CONFIG_HOME", own.path());
        viewer.setProcessEnvironment(environment);
        viewer.start(LUMEN_VIEWER, {option});
        CHECK(viewer.waitForFinished(5000) && viewer.exitStatus() == QProcess::NormalExit && viewer.exitCode() == code);
        CHECK(viewer.readAllStandardOutput() == out && viewer.readAllStandardError().endsWith(error)); // Qt may complain about the locale first.
        CHECK(QDir(own.path()).isEmpty(QDir::AllEntries | QDir::Hidden | QDir::System | QDir::NoDotAndDotDot));
    }
}

// KDE asks for the wallet's password. The window is there at once, and nothing in it moves when the answer comes.
static void walletTest()
{
    walletAsks = true;
    Home home;
    home.open();
    auto act = [&] { return home.findChild<QPushButton *>("act"); };
    settle();
    CHECK(home.isVisible() && act() && bool(wallet));
    auto where = [&] { return QRect(act()->mapTo(&home, QPoint()), act()->size()); };
    const auto place = where();
    QTest::qWait(350);
    CHECK(words(home).contains("Waiting for KDE Wallet") && !act()->isEnabled() && where() == place);
    std::exchange(wallet, {})(false, {});
    settle();
    CHECK(words(home).contains(issue(9)) && act()->isEnabled());
    // A second question that KDE never answers. After a while it can be asked again.
    home.patience = 600;
    act()->click();
    CHECK(bool(wallet));
    QTest::qWait(350);
    CHECK(words(home).contains("Waiting for KDE Wallet") && !act()->isEnabled() && where() == place);
    wallet = {};
    CHECK(QTest::qWaitFor([&] { return act()->isEnabled(); }, 1000) && !wallet);
    act()->click();
    CHECK(bool(wallet));
    std::exchange(wallet, {})(true, stored);
    settle();
    CHECK(act()->text() == "Connect" && act()->isEnabled() && where() == place);
    walletAsks = false;
}

// The digits count only while the other device shows them. Whoever has confirmed them before that has to do it again.
static void comparisonTest(Home &home)
{
    Comparison some;
    CHECK(some.confirm() && some.done());
    for (int i = 0; i < 4; ++i) some.news(); // It can't, it can, it can't, it can. The window shows one after the other.
    for (bool asks : {false, true, false, true}) {
        CHECK(!some.confirm() && !some.done());
        some.shown(asks);
    }
    CHECK(!some.done() && some.confirm() && some.done());
    stored.clear();
    snapshot = "studio/A/100.64.0.1";
    home.open();
    settle();
    auto main = [] { return QApplication::activeModalWidget()->findChildren<QPushButton *>().last(); };
    auto news = [&](int later) { pending->send(25, later); settle(); };
    auto press = [&](bool counts) {
        QTest::qWait(650);
        CHECK(main()->text() == "Codes Match" && main()->isEnabled() == counts);
        main()->click();
        settle();
        CHECK(pending->send(16) == int(counts));
    };
    next(home);
    pending->send(1, 0, "012345");
    settle();
    news(1);
    press(false);
    news(0);
    press(true);
    pending->send(25, 1);
    CHECK(pending->send(16) == 0); // At once, before the window has heard it.
    settle();
    press(false);
    pending->send(25, 0);
    CHECK(pending->send(16) == 0);
    settle();
    press(true);
    // Both come before the window has time. A click on what it still shows never counts, not even until the window hears of them.
    news(1);
    news(0);
    QTest::qWait(650);
    pending->send(25, 1);
    pending->send(25, 0);
    main()->click();
    CHECK(pending->send(16) == 0);
    settle();
    CHECK(pending->send(16) == 0);
    press(true);
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Escape);
    settle();
}

static void approvalTest(Home &home)
{
    stored.clear();
    snapshot = "studio/A/100.64.0.1";
    home.open();
    settle();
    auto sheet = [] { return QApplication::activeModalWidget(); };
    auto main = [&] { return sheet()->findChildren<QPushButton *>().last(); };
    next(home);
    // It says from the start what it asks for. After three seconds it can also be approved from here.
    pending->send(1, 0, QByteArray(32, 'p'));
    settle();
    const auto said = words(*sheet());
    CHECK(said.contains("Click Allow on studio.") && !main()->isEnabled());
    pending->send(25, 1); // It can't ask right now, and then it can.
    settle();
    CHECK(words(*sheet()).join(' ').contains("studio can’t ask right now.") && !words(*sheet()).contains("Click Allow on studio."));
    pending->send(25, 0);
    settle();
    CHECK(QTest::qWaitFor([&] { return main()->isEnabled(); }) && words(*sheet()) == said);
    // After a real "Deny" the other device doesn't answer for a minute. So nothing is asked meanwhile, also not from a new window.
    pending->send(7, 5); // An older one doesn't say whether that was a no.
    settle();
    CHECK(main()->isEnabled() && main()->text() == "Try Again");
    QTest::qWait(550);
    main()->click();
    CHECK(pending);
    pending->send(7, 15);
    settle();
    CHECK(!main()->isEnabled() && main()->text().startsWith("Try Again in "));
    QTest::keyClick(sheet(), Qt::Key_Escape);
    settle();
    const int before = requests;
    QTest::qWait(550);
    QTest::keyClick(&home, Qt::Key_Return);
    settle();
    CHECK(requests == before && words(*sheet()).contains("Pairing declined") && main()->text().startsWith("Try Again in "));
    QTest::keyClick(sheet(), Qt::Key_Escape);
}

int main(int argc, char **argv)
{
    // Never on the screen somebody works at, and never with its host: only on the private one that ctest makes.
    if (!qgetenv("XAUTHORITY").contains("/xvfb-run.")) { fputs("These tests need a screen of their own. Run ctest.\n", stderr); return 1; }
    QTemporaryDir dir;
    CHECK(dir.isValid());
    qputenv("XDG_RUNTIME_DIR", dir.path().toUtf8());
    qunsetenv("WAYLAND_DISPLAY");
    QApplication app(argc, argv);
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
    home.start = [&](Pairing p, bool) { ++streams; used = p.credentials; };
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
    const int usual = QApplication::doubleClickInterval();
    QApplication::setDoubleClickInterval(400);
    for (bool match : {false, true}) {
        key(Qt::Key_Return);
        pending->send(1, 0, "012345");
        settle();
        auto dialog = QApplication::activeModalWidget();
        QTest::keyClick(dialog, Qt::Key_Return); // Looks like the main button, but only a click confirms.
        CHECK(dialog && pending->send(16) == 0);
        if (match) { // As a screen reader presses it, without a mouse or a key: not before somebody could compare.
            auto press = [&](int after) {
                QTest::qWait(after);
                QAccessible::queryAccessibleInterface(dialog->findChildren<QPushButton *>().last())
                    ->actionInterface()->doAction(QAccessibleActionInterface::pressAction());
                QTest::qWait(200); // Qt clicks a little later.
                return pending->send(16);
            };
            CHECK(press(450) == 0);
            QEvent front(QEvent::WindowActivate); // The digits came while the window was minimized.
            QApplication::sendEvent(dialog, &front);
            CHECK(press(450) == 0);
            QApplication::sendEvent(dialog, &front);
            CHECK(press(650) == 1);
        }
        settle();
        CHECK(pending->send(16) == int(match));
        QTest::keyClick(dialog, Qt::Key_Escape);
        settle();
        CHECK(!pending && stored.isEmpty());
    }
    // A double click on Try Again, and the digits come between its two clicks. Nobody has compared them.
    key(Qt::Key_Return);
    pending->send(7, 6);
    settle();
    auto last = [] { return QApplication::activeModalWidget()->findChildren<QPushButton *>().last(); };
    for (bool space : {false, true}) {
        auto press = [&](bool held = false) {
            if (space) {
                last()->setFocus();
                QKeyEvent down(QEvent::KeyPress, Qt::Key_Space, {}, " ", held);
                QApplication::sendEvent(last(), &down);
                QTest::keyRelease(last(), Qt::Key_Space);
            } else QTest::mouseClick(last(), Qt::LeftButton);
            settle();
        };
        QTest::qWait(700);
        CHECK(last()->text() == "Try Again");
        press();
        CHECK(pending);
        pending->send(1, 0, "012345");
        settle();
        CHECK(last()->text() == "Codes Match");
        press();
        CHECK(pending->send(16) == 0);
        QTest::qWait(700);
        if (space) press(true);
        CHECK(pending->send(16) == 0);
        press();
        CHECK(pending->send(16) == 1);
        pending->send(7, 6);
        settle();
    }
    // The same where double clicks may take 0.8 s. A click 0.6 s after the digits came decides, unless it is a second one.
    QApplication::setDoubleClickInterval(800);
    auto click = [&](QEvent::Type type) {
        const QPointF at = last()->rect().center();
        QMouseEvent down(type, at, last()->mapToGlobal(at), Qt::LeftButton, Qt::LeftButton, {});
        QApplication::sendEvent(last(), &down);
        QTest::mouseRelease(last(), Qt::LeftButton);
        settle();
        return pending->send(16);
    };
    for (auto [type, wait, decides] : {std::tuple{QEvent::MouseButtonDblClick, 600, 0}, {QEvent::MouseButtonDblClick, 850, 1},
                                       {QEvent::MouseButtonPress, 700, 1}}) {
        last()->click(); // Try Again
        pending->send(1, 0, "012345");
        settle();
        QTest::qWait(wait);
        CHECK(click(type) == decides);
        pending->send(7, 6);
        settle();
    }
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Escape);
    settle();
    CHECK(!pending && stored.isEmpty());
    // Qt calls the second click in a new window a first one.
    key(Qt::Key_Return);
    pending->send(1, 0, "012345");
    settle();
    QTest::qWait(600);
    CHECK(click(QEvent::MouseButtonPress) == 0);
    QTest::qWait(400);
    CHECK(click(QEvent::MouseButtonPress) == 1);
    QApplication::setDoubleClickInterval(400);
    QTest::keyClick(QApplication::activeModalWidget(), Qt::Key_Escape);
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
    QSettings history;
    const auto ended = QDateTime::currentDateTime();
    home.outcome("Connection lost · %1", ended);
    home.finished();
    settle();
    CHECK(history.value("A/ended").toDateTime() == ended && !history.contains("B/ended"));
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
    CHECK(stored.size() == 1 && streams == 2 && history.contains("A/last"));
    key(Qt::Key_Return);
    CHECK(QApplication::activeModalWidget() && streams == 2);
    canForget = true;
    QApplication::activeModalWidget()->findChildren<QPushButton *>().last()->click();
    settle();
    CHECK(stored.isEmpty() && streams == 2 && !history.contains("A/last") && !history.contains("A/ended"));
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
    home.finished();
    settle();
    for (auto [answer, text] : {std::pair(2, "Device unreachable"), {0, "Ready"}, {11, "In use"}}) {
        status = answer;
        key(Qt::Key_Return);
        home.finished(2); // It couldn't be reached. An answer after that counts more.
        settle();
        CHECK(list->currentItem()->data(Qt::AccessibleTextRole).toString().contains(text));
    }
    // In use since the last check: it asks at once, but only once.
    bool takeover = false;
    before = streams;
    home.start = [&](Pairing, bool ask) { ++streams; takeover = ask; };
    status = 0;
    key(Qt::Key_Return);
    CHECK(streams == before + 1 && !takeover);
    home.finished(3);
    CHECK(streams == before + 2 && takeover);
    home.finished(3);
    settle();
    CHECK(streams == before + 2);
    // Escape between the two leaves in peace. A second Return, or click, right after the first doesn't.
    key(Qt::Key_Return);
    key(Qt::Key_Return);
    CHECK(streams == before + 3);
    home.finished(3);
    key(Qt::Key_Escape);
    CHECK(streams == before + 4);
    key(Qt::Key_Return);
    CHECK(streams == before + 5 && !takeover);
    // The question comes by itself. Cancel doesn't wait again.
    QTest::qWait(600);
    home.finished(3);
    list->itemWidget(list->currentItem())->findChild<QPushButton *>("act")->click();
    key(Qt::Key_Return);
    CHECK(streams == before + 7 && !takeover);
    key(Qt::Key_Escape);
    // The second click on what was there before must not decide.
    auto question = home.question("Disconnect the other viewer?", "", "Cancel", "Disconnect and Take Over", {});
    int decided = 0;
    QObject::connect(question, &QDialog::accepted, [&] { ++decided; });
    question->open();
    settle();
    auto confirm = question->findChildren<QPushButton *>().last();
    QTest::mouseClick(confirm, Qt::LeftButton);
    CHECK(!decided && question->isVisible());
    QTest::qWait(600);
    QTest::mouseClick(confirm, Qt::LeftButton);
    CHECK(decided == 1);
    QApplication::setDoubleClickInterval(usual);
    settle();
    home.open();
    settle();
    // The card of this desktop says at once what its host says, and goes with it.
    auto shows = [&](const QString &text) {
        settle();
        const auto labels = home.findChild<QListWidget *>()->findChildren<QLabel *>();
        return std::ranges::any_of(labels, [&](auto l) { return l->isVisible() && l->text() == text; });
    };
    auto says = [&](const QString &text) { return QTest::qWaitFor([&] { return shows(text); }); };
    CHECK(home.isVisible() && !shows("This desktop"));
    QLocalServer server;
    CHECK(server.listen(dir.path() + "/lumen-native.sock"));
    home.open();
    QByteArray allows = "\n"; // The devices that the host here allows. The window asks for them with every change.
    auto accept = [&](const QByteArray &what) {
        for (;;) {
            CHECK(QTest::qWaitFor([&] { return server.hasPendingConnections(); }));
            auto socket = server.nextPendingConnection();
            CHECK(QTest::qWaitFor([&] { return socket->bytesAvailable() > 0; }));
            if (what == "L" || socket->peek(1) != "L") {
                CHECK(QTest::qWaitFor([&] { return socket->bytesAvailable() >= what.size(); }) && socket->readAll() == what);
                return socket;
            }
            socket->write(allows);
            socket->disconnectFromServer();
        }
    };
    auto quiet = [&] { // Nothing has been asked but that.
        settle();
        while (server.hasPendingConnections()) {
            auto socket = server.nextPendingConnection();
            CHECK(QTest::qWaitFor([&] { return socket->bytesAvailable() > 0; }));
            if (socket->readAll() != "L") return false;
            socket->write(allows);
            socket->disconnectFromServer();
            settle();
        }
        return true;
    };
    auto answer = [&](const QByteArray &what, const QByteArray &reply) {
        auto socket = accept(what);
        socket->write(reply);
        socket->disconnectFromServer();
    };
    auto host = accept("H");
    host->write(QByteArray("\1\0", 2));
    CHECK(says("This desktop") && says("On") && !shows("Connected"));
    host->write("\2\6gal");
    host->flush();
    settle();
    host->write("axy");
    CHECK(says("galaxy") && says("Connected"));
    auto press = [&](const QString &name) {
        for (auto b : home.findChildren<QAbstractButton *>())
            if (b->isVisible() && (b->text() == name || b->accessibleName() == name)) return QTest::mouseClick(b, Qt::LeftButton);
        CHECK(false);
    };
    press("Disconnect"); // Nobody has read the name yet.
    settle();
    CHECK(quiet());
    QTest::qWait(500);
    press("Disconnect");
    answer("D\6galaxy", "N");
    CHECK(says("Connected · Not disconnected"));
    // The switch says first what it does to the session, and moves only when the host has done it.
    press("Control from my devices");
    auto asks = [&] { return home.findChild<QDialog *>(); };
    CHECK(asks() && asks()->isVisible() && quiet());
    host->write("\2\5attic");
    CHECK(says("attic") && QTest::qWaitFor([&] { return !asks(); })); // It asked about somebody else.
    press("Control from my devices");
    asks()->accept();
    answer(QByteArray("O\0", 2), "Y");
    host->write(QByteArray("\0\0", 2));
    CHECK(says("Off"));
    press("Control from my devices");
    answer("O\1", "N");
    CHECK(says("Off · Not changed"));
    host->write(QByteArray("\1\0", 2));
    CHECK(says("On"));
    CHECK(quiet());
    press("Allowed devices");
    answer("L", "n1\tgalaxy\nn2\tmacbook\n\n");
    CHECK(QTest::qWaitFor([&] { return QApplication::activePopupWidget(); }));
    {
        QPointer menu = QApplication::activePopupWidget();
        const auto devices = menu->actions();
        CHECK(devices.size() == 5 && !devices[0]->isEnabled() && devices[2]->text() == "Remove macbook…" && devices.last()->text().startsWith("Lumen "));
        devices[2]->trigger();
        if (menu) menu->close();
        CHECK(asks() && quiet());
        asks()->accept();
    }
    answer("X\2n2", "Y");
    settle();
    CHECK(shows("On"));
    // An older host hangs up at that question. It only says who is connected.
    delete host;
    delete accept("H");
    host = accept("S");
    host->write(QByteArray(1, 0));
    settle();
    CHECK(says("On") && std::ranges::none_of(home.findChildren<QWidget *>("switch"), [](auto b) { return b->isVisible(); }));
    // Tab goes through every button, Return and Space press it, and the place survives a redraw. The arrows give Return back
    // to the selected computer.
    {
        delete host;
        host = accept("H");
        host->write("\2\6galaxy");
        CHECK(says("Connected"));
        home.activateWindow();
        CHECK(QTest::qWaitForWindowActive(&home));
        home.setFocus();
        QStringList way;
        auto ring = [&](QWidget *window = nullptr) {
            const auto at = (window ? window : &home)->focusWidget();
            for (auto w : at->parentWidget()->findChildren<QWidget *>(Qt::FindDirectChildrenOnly))
                if (w != at && w->isVisible() && w->geometry() == at->geometry().adjusted(-4, -4, 4, 4)) return true;
            return false;
        };
        auto tab = [&](Qt::Key key = Qt::Key_Tab) {
            QTest::keyClick(home.focusWidget(), key);
            const auto at = home.focusWidget();
            CHECK(at == &home || ring());
            settle();
            CHECK(std::ranges::none_of(home.findChildren<QFocusFrame *>(), [](auto f) { return f->isVisible(); })); // Not two.
            return at->objectName();
        };
        for (int i = 0; i < 5; ++i) way << tab();
        CHECK(way == QStringList({"end", "switch", "more", "act", "more"}));
        CHECK(tab(Qt::Key_Backtab) == "act");
        host->write("\2\5attic");
        CHECK(says("attic") && home.focusWidget()->objectName() == "act" && ring()); // Drawn anew.
        for (const char *name : {"more", "switch"}) CHECK(tab(Qt::Key_Backtab) == name);
        QTest::keyClick(home.focusWidget(), Qt::Key_Return);
        CHECK(asks() && asks()->isVisible() && !pending); // Not "Connect".
        asks()->reject();
        settle();
        host->write(QByteArray("\1\0", 2));
        CHECK(says("On") && home.focusWidget()->objectName() == "switch");
        QTest::keyClick(home.focusWidget(), Qt::Key_Space);
        answer(QByteArray("O\0", 2), "Y");
        QTest::keyClick(home.focusWidget(), Qt::Key_Down);
        CHECK(home.focusWidget() == &home);
        // Return and Space press only what is marked, and once.
        auto press = [&](Qt::Key key = Qt::Key_Return) { QTest::keyClick(home.focusWidget(), key); settle(); };
        auto at = [&](const char *name) { return home.focusWidget()->objectName() == name && ring(); };
        auto visit = [&](const char *name, const QByteArray &state) { // From the window itself, with this said by the host.
            host->write(state);
            CHECK(QTest::qWaitFor([&] { return state.size() > 2 ? shows("Connected") : shows("On") || shows("Tailscale is off"); }));
            home.setFocus();
            QTest::qWait(550);
            while (tab() != name) CHECK(home.focusWidget() != &home);
        };
        auto front = [&](QWidget &window) { window.show(); window.activateWindow(); CHECK(QTest::qWaitForWindowActive(&window)); settle(); };
        const QByteArray free("\1\0", 2), used("\2\6galaxy");
        const int streamed = streams;
        {
            visit("end", used);
            press();
            press(); // The button is off now. Nothing else takes the second one.
            press(Qt::Key_Space);
            CHECK(!asks() && streams == streamed);
            answer("D\6galaxy", "Y");
            CHECK(quiet());
        }
        { // The rows are made anew behind another window, behind a question, and after a session.
            visit("switch", used);
            QWidget other;
            front(other);
            host->write("\2\5attic");
            CHECK(says("attic"));
            front(home);
            CHECK(at("switch"));
            press();
            CHECK(asks());
            host->write(used);
            CHECK(says("galaxy") && QTest::qWaitFor([&] { return !asks(); }));
            front(home);
            CHECK(home.focusWidget() == &home); // The question has gone by itself, so what was meant for it does nothing.
            press();
            CHECK(!asks() && streams == streamed);
            visit("act", free);
            press();
            CHECK(streams == streamed + 1);
            home.connected({64, 48});
            front(other);
            home.finished();
            front(home);
            press();
            press(Qt::Key_Space);
            CHECK(home.focusWidget() == &home && streams == streamed + 1); // They were meant for the other computer.
        }
        { // Whoever only uses the mouse sees no ring, also not in the second question.
            visit("switch", used);
            home.setFocus();
            for (int i = 0; i < 2; ++i) {
                QTest::mouseClick(home.findChild<QWidget *>("switch"), Qt::LeftButton);
                front(*asks());
                CHECK(asks()->focusWidget() && !ring(asks()));
                asks()->reject();
                CHECK(QTest::qWaitFor([&] { return !asks(); }));
                front(home);
            }
        }
        { // Typing chooses a computer, also from a button.
            visit("switch", free);
            press(Qt::Key_X);
            CHECK(at("switch"));
            QTest::qWait(1050);
            press(Qt::Key_S);
            CHECK(home.focusWidget() == &home && quiet());
        }
        { // Held down.
            visit("more", free);
            for (auto key : {Qt::Key_Return, Qt::Key_Enter}) {
                QKeyEvent held(QEvent::KeyPress, key, {}, "\r", true);
                QApplication::sendEvent(home.focusWidget(), &held);
                settle();
                CHECK(quiet());
            }
        }
        { // It has gone by itself.
            visit("end", used);
            const int before = streams;
            list->setCurrentRow(3);
            CHECK(home.focusWidget()->objectName() == "end" && list->currentItem()->data(Qt::UserRole) == "A");
            host->write(free);
            CHECK(says("On") && home.focusWidget() == &home);
            press();
            CHECK(streams == before);
            QTest::qWait(550);
            press();
            CHECK(streams == before + 1);
            home.finished();
        }
        {
            const auto all = std::exchange(stored, {});
            const auto devices = std::exchange(snapshot, {});
            home.open();
            visit("retry", free);
            host->write(used);
            CHECK(says("Connected") && at("retry"));
            host->write(free);
            CHECK(QTest::qWaitFor([&] { return !shows("Connected"); }) && shows("Tailscale is off") && !shows("On"));
            // The way to the first device is shown until one is allowed.
            snapshot = "";
            home.open();
            CHECK(says("On") && words(home).contains("Open Lumen on your other device"));
            allows = "n1\tgalaxy\n\n";
            host->write(used);
            CHECK(says("Connected") && QTest::qWaitFor([&] { quiet(); return !words(home).contains("Open Lumen on your other device"); }));
            allows = ""; // No answer isn't "nobody".
            host->write(free);
            CHECK(QTest::qWaitFor([&] { return shows("On"); }) && quiet() && !words(home).contains("Open Lumen on your other device"));
            stored = all;
            snapshot = devices;
            home.open();
        }
        { // Scrolled out of view.
            visit("switch", used);
            home.resize(600, 360);
            settle();
            list->verticalScrollBar()->setValue(999);
            const int before = streams;
            press(Qt::Key_Space);
            CHECK(home.focusWidget() == &home);
            press();
            CHECK(!asks() && streams == before);
        }
        host->write(free);
        CHECK(says("On"));
        delete host;
        delete accept("H");
        host = accept("S");
        host->write(QByteArray(1, 0));
        CHECK(says("On"));
    }
    // A new start of Lumen: a window that waits makes room, any other one stays. What a crash has left is cleared away.
    bool waits = false; // As long as the window listens.
    int left = 0;
    {
        const auto place = [&](const QString &pid) { return dir.path() + "/lumen-viewer-" + pid + ".sock"; };
        home.listen([&] { return waits; }, [&] { ++left; });
        for (const char *reply : {"N", "Y"}) {
            QLocalSocket start;
            start.connectToServer(place(QString::number(QCoreApplication::applicationPid())));
            CHECK(QTest::qWaitFor([&] { return start.bytesAvailable() > 0; }) && start.readAll() == reply && left == waits);
            waits = true;
        }
        const int dead = socket(AF_UNIX, SOCK_STREAM, 0);
        sockaddr_un at{AF_UNIX, {}};
        qstrncpy(at.sun_path, place("1").toUtf8(), sizeof at.sun_path);
        CHECK(!bind(dead, reinterpret_cast<sockaddr *>(&at), sizeof at));
        ::close(dead);
        waits = false;
        Home::replaceWaiting(); // It asks this window too, which answers now.
        settle();
        CHECK(left == 1 && !QFile::exists(place("1")) && QFile::exists(place(QString::number(QCoreApplication::applicationPid()))));
    }
    // The card is no computer: when the first ones are found, the first of them is selected.
    const auto kept = std::exchange(stored, {});
    const auto ip = [](int last) { return QHostAddress(0x64400000 + last).toString(); };
    for (const QByteArray &found : {QByteArray(""), QByteArray(""), QByteArray(""), ("den/X/" + ip(11) + "\nloft/Y/" + ip(12)).toUtf8()}) {
        snapshot = found;
        home.open();
        settle();
    }
    CHECK(home.findChild<QListWidget *>()->currentItem()->data(Qt::UserRole) == "X");
    stored = kept;
    snapshot = token.toUtf8();
    for (int i = 0; i < 3; ++i) { home.open(); settle(); }
    host->write("\5attic");
    CHECK(says("attic"));
    server.close();
    delete host;
    CHECK(QTest::qWaitFor([&] { return !shows("This desktop"); }));
    optionsTest();
    walletTest();
    askTest();
    waitingTest();
    sessionTest(home);
    appsTest(home);
    phoneTest(home);
    comparisonTest(home);
    approvalTest(home);
    return 0;
}
