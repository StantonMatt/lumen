#include "stream.h"
#include <QApplication>
#include <QCloseEvent>
#include <QDBusConnection>
#include <QMouseEvent>
#include <QPainter>
#include <QScreen>
#include <QVBoxLayout>
#include <QtEndian>
#include <linux/input-event-codes.h>

static QIcon icon(int code, const QColor &color)
{
    QPixmap image(32, 32);
    image.setDevicePixelRatio(2);
    image.fill(Qt::transparent);
    QPainter p(&image);
    p.setRenderHint(QPainter::Antialiasing);
    p.setPen(QPen(color, 1.6, Qt::SolidLine, Qt::SquareCap, Qt::RoundJoin));
    if (code == KEY_BACK) p.drawPolygon(QPolygonF{{10.5, 3}, {5, 8}, {10.5, 13}});
    else if (code == KEY_HOMEPAGE) p.drawEllipse(3, 3, 10, 10);
    else if (code == KEY_FULL_SCREEN || code == KEY_EXIT) for (int i = 0; i < 4; ++i) { // Four corners, open outwards or inwards.
        p.setWorldTransform(QTransform::fromTranslate(8, 8).rotate(90 * i));
        p.drawPolyline(code == KEY_EXIT ? QPolygonF{{-5, -2}, {-2, -2}, {-2, -5}} : QPolygonF{{-5, -2}, {-5, -5}, {-2, -5}});
    }
    else if (code == KEY_CYCLEWINDOWS) { // One window behind another.
        p.drawRoundedRect(QRectF(2.5, 5.5, 8.5, 8), 1, 1);
        p.drawPolyline(QPolygonF{{5, 3}, {13.3, 3}, {13.3, 10.5}});
    }
    else p.drawRoundedRect(QRectF(3.5, 3.5, 9, 9), 1.5, 1.5);
    return image;
}

// Over the last picture while it reconnects. It darkens and loses its colour, but the new one never waits for that.
class Shade : public QWidget {
public:
    Shade(QWidget *parent, std::function<void(double)> grey) : QWidget(parent), tell(std::move(grey)) {}
    void begin() { since = now(); } // Not when it's shown: a window that comes back from the taskbar shows it again.
private:
    void paintEvent(QPaintEvent *) override
    {
        const bool still = !style()->styleHint(QStyle::SH_Widget_Animation_Duration, nullptr, this);
        const double t = still ? 1 : moved(since);
        QPainter(this).fillRect(rect(), QColor(12, 16, 20, 145 * t));
        tell(t);
        if (t < 1) next(this);
    }
    const std::function<void(double)> tell;
    qint64 since = 0;
};

Stream::Stream(Home &home) : home(home)
{
    home.start = [this](Pairing pairing, bool takeover) { begin(std::move(pairing), takeover); };
    home.cancel = [this] { finish(); };
    home.changed = [this] {
        if (isFullScreen() && (folded || bar->isHidden())) fold(true);
        if (link && teller.state() == QLocalSocket::UnconnectedState) teller.connectToServer(Home::socketPath()); // The host here may be back.
    };
    setMinimumSize(480, 300);
    resize(settings.value("size", QSize(1280, 750)).toSize());
    screen = new Screen(this);
    screen->setMouseTracking(true);
    screen->setFocusPolicy(Qt::StrongFocus);
    screen->installEventFilter(this);
    screen->failed = [this] {
        if (link) QTimer::singleShot(0, link.get(), [this] { finish(10); });
    };

    bar = new QWidget(this);
    bar->setObjectName("bar");
    auto controls = new QHBoxLayout(bar);
    controls->setContentsMargins(4, 0, 10, 0);
    controls->setSpacing(8);
    launcher = new QToolButton;
    launcher->setFocusPolicy(Qt::NoFocus);
    launcher->setAutoRaise(true);
    launcher->setPopupMode(QToolButton::InstantPopup);
    menu = new QMenu(launcher);
    menu->setMinimumWidth(264);
    launcher->setMenu(menu);
    menu->installEventFilter(this);
    launcher->setStyleSheet("QToolButton {padding:0 6px} QToolButton::menu-indicator {image:none}");
    launcher->setIconSize({27, 20});
    menu->addAction("Disconnect\tCtrl+Alt+Shift+W", this, [this] { finish(); });
    full = menu->addAction("Enter Full Screen\tCtrl+Alt+Shift+F", this, &Stream::toggle);
    appsAction = menu->addAction("Open Apps\tCtrl+Alt+Shift+O", this, [this] { showApps(); });
    menu->addSeparator();
    menu->addAction("Quit Lumen\tCtrl+Alt+Shift+Q", this, [this] { finish(0, true); });
    connect(menu, &QMenu::aboutToShow, this, [this] {
        hideMenu.stop();
        apps->dismiss();
        if (input) input->release();
    });
    connect(menu, &QMenu::aboutToHide, this, [this] { screen->setFocus(); showBar(); });
    watching = new QLabel("View only");
    status = new QLabel;
    status->setObjectName("latency");
    wide = new QToolButton;
    wide->setAutoRaise(true);
    wide->setFixedSize(28, 24);
    connect(wide, &QToolButton::clicked, this, &Stream::toggle);
    end = button("Disconnect");
    end->setObjectName("end");
    end->setToolTip("Disconnect (Ctrl+Alt+Shift+W)");
    end->setFixedHeight(22);
    appsButton = new QPushButton("Open Apps");
    appsButton->setToolTip("Open Apps (Ctrl+Alt+Shift+O)");
    appsButton->setCheckable(true);
    appsButton->setFixedHeight(22);
    appsButton->setIconSize({16, 16});
    connect(appsButton, &QPushButton::clicked, this, [this] { showApps(); });
    for (auto b : {end, appsButton}) b->setStyleSheet("QPushButton{padding:0 9px;border:1px solid palette(mid);border-radius:4px;background:palette(button)}"
                       "QPushButton:hover{border-color:#3189c6} QPushButton:pressed{background:palette(midlight)}"
                       "QPushButton:checked{border-color:palette(highlight)} QPushButton:disabled{color:palette(placeholder-text)}");
    connect(end, &QPushButton::clicked, this, [this] { finish(); });
    controls->addWidget(launcher);
    controls->addWidget(watching);
    controls->addStretch();
    shortcut = new QLabel("Ctrl+Alt+Shift+W");
    shortcut->setForegroundRole(QPalette::PlaceholderText);
    for (QWidget *w : QList<QWidget *>{status, appsButton, wide, end, shortcut}) controls->addWidget(w);
    for (QWidget *w : {watching, status, shortcut}) w->hide();
    for (QWidget *w : QList<QWidget *>{launcher, appsButton, wide, end}) {
        w->setFocusPolicy(Qt::NoFocus);
        w->installEventFilter(this);
    }
    keys = new QWidget(this);
    keys->setAutoFillBackground(true);
    auto row = new QHBoxLayout(keys);
    row->setContentsMargins(8, 0, 8, 0);
    for (auto [name, code] : {std::pair("Back", KEY_BACK), {"Home", KEY_HOMEPAGE}, {"Apps", KEY_APPSELECT}}) {
        auto b = new QToolButton;
        b->setText(name);
        b->setObjectName(QString::number(code));
        b->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
        b->setAutoRaise(true);
        b->setFocusPolicy(Qt::NoFocus);
        b->setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Expanding);
        row->addWidget(b);
        connect(b, &QToolButton::clicked, this, [this, code] {
            if (input) input->tap(code);
        });
    }
    keys->hide();
    shade = new Shade(this, [this](double t) { screen->colour(1 - t); });
    shade->setObjectName("shade");
    shade->setStyleSheet("#panel{background:#1a2027;border-radius:10px} #shade QLabel{color:white}");
    shade->hide();
    auto panel = new QWidget(shade);
    panel->setObjectName("panel");
    (new QVBoxLayout(shade))->addWidget(panel, 0, Qt::AlignCenter);
    auto layout = new QHBoxLayout(panel);
    layout->setContentsMargins(16, 14, 16, 14);
    layout->setSpacing(12);
    lost = new QLabel;
    title = new QLabel;
    title->setStyleSheet("font-size:14px;font-weight:600");
    title->setWordWrap(true);
    title->setTextFormat(Qt::PlainText);
    title->setAlignment(Qt::AlignCenter);
    auto leave = button("Disconnect");
    leave->installEventFilter(this);
    connect(leave, &QPushButton::clicked, this, [this] { finish(); });
    for (QWidget *w : QList<QWidget *>{lost, title, leave})
        layout->addWidget(w, 0, Qt::AlignCenter);
    apps = new Apps(this, appsButton);
    apps->field->installEventFilter(this);
    apps->send = [this](int request, int id) { if (link) link->send(11, request, id); };
    apps->say = [this](const QString &text) { notice(text); };
    apps->closed = [this] {
        screen->setFocusPolicy(Qt::StrongFocus);
        screen->setFocus();
        showBar();
    };
    connect(&teller, &QLocalSocket::connected, this, [this] {
        teller.write("V");
        told.clear();
        tellHost();
    });
    toast = new QLabel(this);
    toast->setStyleSheet("color:white;background:rgba(20,26,32,216);border-radius:10px;padding:10px 16px");
    toast->setTextFormat(Qt::PlainText); // It can name a program of the other computer.
    toast->setAttribute(Qt::WA_TransparentForMouseEvents);
    toast->hide();
    for (auto timer : {&retry, &deadline, &grace, &watchdog, &hideMenu, &hideToast, &wait})
        timer->setSingleShot(true);
    deadline.setTimerType(Qt::PreciseTimer);
    connect(&watchdog, &QTimer::timeout, this, [this] { finish(8); });
    connect(&grace, &QTimer::timeout, this, &Stream::overlay);
    connect(&deadline, &QTimer::timeout, this, [this] { finish(failure); });
    connect(&retry, &QTimer::timeout, this, [this] { attempt(); });
    connect(&hideToast, &QTimer::timeout, toast, &QWidget::hide);
    connect(&wait, &QTimer::timeout, this, &Stream::tell);
    connect(&hideMenu, &QTimer::timeout, this, [this] {
        if (isFullScreen() && !menu->isVisible() && !apps->open()) {
            if (bar->underMouse()) showBar();
            else fold(true);
        }
    });
    QDBusConnection::systemBus().connect("org.freedesktop.login1", "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager", "PrepareForSleep", this, SLOT(sleep(bool)));
}

Stream::~Stream() { stop(); }

void Stream::begin(Pairing pairing, bool takeover)
{
    device = std::move(pairing);
    drops = 0;
    picture = {};
    const bool was = std::exchange(phone, settings.value(deviceId(device.token) + "/phone").toBool());
    screen->setAttribute(Qt::WA_InputMethodEnabled, phone); // Composes dead keys.
    // A phone has its own size. Between two desktops the window stays as it is.
    if (was || phone) {
        setWindowState(Qt::WindowNoState); // First, because resize() takes full screen only off the widget, not off its window.
        setMinimumSize(phone ? QSize(260, 300) : QSize(480, 300));
        resize(normalSize());
    }
    setWindowTitle(device.token.section('/', 0, 0));
    title->setText("Reconnecting to " + windowTitle() + "…");
    const auto shape = kind(deviceId(device.token));
    launcher->setIcon(monitor(shape, Look::Lit, false, device.face));
    lost->setPixmap(monitor(shape, Look::Lost, false, device.face, true));
    offerApps(settings.value(deviceId(device.token) + "/apps").toBool());
    attempt(takeover);
}

void Stream::attempt(bool takeover)
{
    // Only now and then: an older host hangs up at once, and none may be there.
    if (teller.state() == QLocalSocket::UnconnectedState) teller.connectToServer(Home::socketPath());
    // A window opens only with its first picture, so its last size has to do.
    const auto shown = phone ? QSize() : isVisible() ? screen->area() : sameScreen() ? settings.value("shown").toSize() : QSize();
    link = std::make_unique<Link>(device, takeover, shown, [this](auto kind, auto seq, auto data, auto image) {
        receive(kind, seq, data, image);
    });
}

void Stream::stop()
{
    apps->offer(0);
    appsAction->setEnabled(false);
    if (input) input->release();
    input.reset();
    screen->painted = {};
    link.reset();
    screen->unsetCursor();
    retry.stop();
    watchdog.stop();
    wait.stop();
    news = {};
    further.clear();
    tellHost();
    disabled.clear();
    band = nextBand = -1;
    status->hide();
    watching->hide();
    showName();
    toast->hide();
}

static QString nameOf(const QScreen *s)
{
    return QString("%1 %2x%3 %4").arg(s->name()).arg(s->size().width()).arg(s->size().height()).arg(s->devicePixelRatio());
}

// The screen that the last window was on is still there.
bool Stream::sameScreen() const
{
    const auto name = settings.value("screen").toString(); // Otherwise the size means nothing.
    return std::ranges::any_of(qApp->screens(), [&](auto s) { return nameOf(s) == name; });
}

static QString duration(qint64 seconds)
{
    if (seconds < 60) return QString::number(seconds) + " s";
    if (seconds < 3600) return QString::number(seconds / 60) + " min";
    return QString::number(seconds / 3600) + " h" + (seconds % 3600 < 60 ? QString()
            : " " + QString::number(seconds / 60 % 60) + " min");
}

void Stream::finish(int reason, bool quit)
{
    const bool lost = dropped.isValid() && (reason == 1 || reason == 2 || reason == 11);
    if (started.isValid()) {
        const auto end = dropped.isValid() ? dropped : QDateTime::currentDateTime();
        const QString when = " · %1 · ";
        const auto span = duration(started.secsTo(end));
        QString summary;
        if (!reason && !dropped.isValid()) {
            summary = "Disconnected by you" + when + span;
            if (drops) summary += QString(" · %1 drop%2 recovered").arg(drops).arg(drops == 1 ? "" : "s");
        } else if (reason == 3 || reason == 13 || reason == 17) {
            summary = issue(reason) + when + span;
        } else if (lost || !reason) {
            summary = "Connection lost" + when + "after " + span
                    + (reason ? " · reconnect failed · " + issue(reason) : " · stopped by you");
        } else {
            summary = "Ended · " + (reason == 4 ? "pairing removed or changed" : issue(reason)) + when + span;
        }
        home.outcome(summary, end);
        if (reason != 4 && reason != 3 && reason != 13) reason = 0;
        if (!isFullScreen() && !isMaximized()) settings.setValue(key("size"), size());
        settings.setValue(key("full"), isFullScreen());
        if (!phone) {
            settings.setValue("max", isMaximized() ? size() : QSize());
            settings.setValue("shown", screen->area());
            settings.setValue("screen", nameOf(QWidget::screen()));
        }
    }
    stop();
    for (auto timer : {&grace, &deadline, &hideMenu, &hideToast}) timer->stop();
    started = dropped = {};
    suspended = waking = false;
    device = {};
    shade->hide();
    screen->colour(1);
    screen->clear();
    if (quit) {
        hide(); // First, or Qt asks this window to close, and that would open the start window.
        return QApplication::quit();
    }
    home.finished(reason);
    hide(); // Not before the other one is there, or the desktop would flash up between them.
}

void Stream::closeEvent(QCloseEvent *e)
{
    e->ignore();
    finish();
}

void Stream::sleep(bool preparing)
{
    if (preparing && link && link->offering()) return finish();
    if (!started.isValid() || suspended == preparing) return;
    suspended = preparing;
    if (preparing) {
        waking = !dropped.isValid();
        if (waking) dropped = QDateTime::currentDateTime();
        stop();
        grace.stop();
        deadline.stop();
        shade->hide();
    } else {
        failure = 2;
        recover();
    }
}

void Stream::recover()
{
    stop();
    if (!dropped.isValid()) dropped = QDateTime::currentDateTime();
    if (deadline.isActive()) {
        retry.start(500);
        return;
    }
    elapsed.start();
    grace.start(300);
    deadline.start(10000);
    attempt();
}

void Stream::overlay()
{
    resizeEvent(nullptr); // For the name.
    shade->begin();
    shade->show();
    shade->raise();
    bar->raise();
}

void Stream::notice(const QString &text)
{
    toast->setText(text);
    toast->adjustSize();
    toast->move((width() - toast->width()) / 2, 50);
    toast->show();
    toast->raise();
    hideToast.start(3000);
}

void Stream::resume()
{
    screen->painted = {};
    const bool shown = shade->isVisible();
    screen->colour(1);
    shade->hide();
    if (!started.isValid()) {
        started = QDateTime::currentDateTime();
    } else if (!waking) {
        ++drops;
    }
    waking = false;
    dropped = {};
    const bool control = !phone || offered & 16;
    watching->setVisible(!control);
    showName();
    input = std::make_unique<Input>([this, control](int kind, int a, int b, int c) {
        if (control) link->send(kind, a, b, c);
    }, phone);
    screen->setFocus();
    tellHost();
    if ((offered & 1) && !disabled.contains(1)) link->sound();
    if (control && (offered & 2) && !disabled.contains(2) && !link->send(9)) disable(2);
    frames = 0;
    sample.start();
    QStringList messages;
    if (shown) messages << QString("Reconnected after %1 s").arg(qRound(elapsed.elapsed() / 1000.0));
    if (!disabled.isEmpty()) messages << warning();
    if (!messages.isEmpty()) notice(messages.join(" · "));
}

void Stream::receive(int kind, uint32_t seq, QByteArray data, std::shared_ptr<AVFrame> frame)
{
    switch (kind) {
    case 3:
        offered = data.isEmpty() ? 0 : data.front();
        keys->setVisible(phone);
        keys->setEnabled(offered & 16);
        resizeEvent(nullptr);
        watchdog.start(5000);
        break;
    case 4:
        if (!frame) {
            if (!watchdog.isActive()) watchdog.start(5000);
            return;
        }
        watchdog.stop();
        if (!input && !screen->painted) {
            // A minimized Wayland surface can defer painting indefinitely.
            // A fresh authenticated image ends the retry budget, but input waits for paint.
            deadline.stop();
            grace.stop();
            screen->painted = [this, size = QSize(frame->width, frame->height)] {
                QTimer::singleShot(0, link.get(), [this, size] {
                    if (!input) {
                        home.connected(size);
                        resume();
                    }
                });
            };
            if (!started.isValid()) {
                const bool full = settings.value(key("full")).toBool();
                const auto last = full ? QWidget::screen()->size() : !phone && sameScreen() ? settings.value("max").toSize() : QSize();
                if (!last.isEmpty()) {
                    // The first picture has the size the window was created with, whatever it's told until then.
                    if (!windowHandle()) {
                        resize(last);
                        winId();
                    }
                    setWindowState(Qt::WindowNoState);
                    resize(normalSize()); // For later
                }
                if (full) showFullScreen();
                else if (!last.isEmpty()) showMaximized();
                else showNormal();
                appeared.start();
                showBar();
            }
        }
        if (const QSize size(frame->width, frame->height); phone && size != std::exchange(picture, size)) fit();
        if (const bool flowing = flow.isValid() && flow.elapsed() < 50; news && flowing) {
            screen->present(frame, bar);
            tell();
        } else {
            screen->present(frame);
            if (news) wait.start(50);
        }
        flow.start();
        ++frames;
        break;
    case 7:
        failure = int(seq);
        if (started.isValid() && (seq == 1 || seq == 2)) recover();
        else finish(failure);
        break;
    case 8: disable(int(seq)); break;
    case 9: cursor(data); break;
    case 13: if (input) quality(seq); break;
    case 19:
        settings.setValue(deviceId(device.token) + "/apps", bool(seq & 1));
        offerApps(seq & 1, seq & 7);
        break;
    case 20: apps->receive(int(seq), data); break;
    case 24:
        further = QString::fromLatin1(data);
        showName();
        tellHost();
        break;
    case 15: {
        if (data.size() != 32) return finish(2);
        auto dialog = home.question("Take over " + windowTitle() + "?",
            "This disconnects the device that is connected now.", "Cancel", "Take Over",
            monitor(::kind(deviceId(device.token)), Look::Used, false, device.face));
        connect(link.get(), &QObject::destroyed, dialog, &QObject::deleteLater);
        connect(dialog, &QDialog::finished, link.get(), [this, data](int result) {
            if (result == QDialog::Accepted) link->send(10, 0, 0, 0, data);
            else finish();
        });
        dialog->open();
        break;
    }
    }
}

void Stream::disable(int feature)
{
    disabled.insert(feature);
    if (feature == 1) link->audio.reset();
    if (input) notice(warning());
}

QString Stream::warning() const
{
    if (disabled.size() == 2) return "Audio and clipboard unavailable";
    return disabled.contains(1) ? "Audio unavailable" : "Clipboard unavailable";
}

void Stream::cursor(const QByteArray &data)
{
    if (data.isEmpty()) return screen->unsetCursor();
    if (data.size() < 8) return;
    auto field = [&](int i) { return qFromBigEndian<quint16>(data.constData() + i * 2); };
    int w = field(0), h = field(1), x = field(2), y = field(3);
    if (!w || !h || w > 256 || h > 256 || x >= w || y >= h || data.size() != 8 + 4 * w * h) return;
    QImage shape(reinterpret_cast<const uchar *>(data.constData() + 8), w, h, QImage::Format_RGBA8888_Premultiplied);
    screen->setCursor(QCursor(QPixmap::fromImage(shape.copy()), x, y));
}

void Stream::quality(uint32_t value)
{
    int ms = value >> 16, loss = value & 65535;
    const int level = ms < 40 && loss < 10 ? 0 : ms <= 100 && loss <= 50 ? 1 : 2;
    int fps = qRound(1000.0 * frames / qMax<qint64>(1, sample.restart()));
    frames = 0;
    if (band >= 0 && level != band) {
        if (nextBand != level) { nextBand = level; pendingBand.start(); }
        if (pendingBand.elapsed() < 3000) return;
    }
    band = level;
    nextBand = -1;
    const QString colors[] = {"#169457", tone(Tone::Notice).name(), tone(Tone::Stop).name()};
    // The bar takes some 4 ms to draw, and by itself a whole refresh of the screen, which makes a picture that comes just
    // then late. So it goes along with one of many pictures, or into the pause after a single one, such as a typed letter's.
    news = [this, text = QString("<font color='%1'>●</font>  %2 ms").arg(colors[level]).arg(ms),
            tip = QString("Round trip %1 ms · Loss %2% · %3 fps").arg(ms).arg(loss / 10.0, 0, 'f', 1).arg(fps)] {
        status->setText(text);
        status->setToolTip(tip);
        status->show();
        showName();
    };
    if (!wait.isActive()) wait.start(250);
}

void Stream::tell()
{
    wait.stop();
    if (auto now = std::exchange(news, {})) now();
}

// In the room that the other parts of the bar leave. The menu hangs on the name, so something of it always stays. The
// latency goes first, until the next one comes.
void Stream::showName()
{
    launcher->setAccessibleName(path().join(" › ")); // All of it, however little is shown.
    launcher->ensurePolished();
    const auto metrics = launcher->fontMetrics();
    const int least = metrics.averageCharWidth() * 7;
    int room = 0;
    for (QWidget *w : QList<QWidget *>{wide, end}) w->setVisible(!folded);
    appsButton->setVisible(!folded && appsAction->isVisible());
    appsButton->setText("Open Apps");
    shortcut->setVisible(!folded && isFullScreen() && bar->width() > 480);
    launcher->setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
    if (folded) {
        status->hide();
        return launcher->setText(shortPath(metrics, 240));
    }
    const auto measure = [&] {
        room = bar->width() - 38 - (launcher->toolButtonStyle() == Qt::ToolButtonTextOnly ? 0 : 32); // Margins and the picture.
        for (QWidget *w : QList<QWidget *>{watching, status, appsButton, wide, end, shortcut}) if (!w->isHidden()) room -= w->sizeHint().width() + 8;
        return room >= least;
    };
    if (!measure()) status->hide();
    if (!measure()) appsButton->setText({}); // Its picture is enough.
    if (!measure()) wide->hide();
    if (!measure()) launcher->setToolButtonStyle(Qt::ToolButtonTextOnly);
    measure();
    launcher->setText(shortPath(metrics, qMax(least, room)));
}

// The computer that has proved who it is, and after it what it only says: which one its own viewer shows, and so on.
QStringList Stream::path() const
{
    return QStringList{windowTitle()} + further.split('\n', Qt::SkipEmptyParts);
}

// Where it doesn't fit, the ones in the middle go first. The one that is verified never goes, and the last one stays readable,
// because the keys go there.
QString Stream::shortPath(const QFontMetrics &metrics, int room) const
{
    const QString arrow = " › ";
    auto names = path();
    if (names.size() > 2 && metrics.horizontalAdvance(names.join(arrow)) > room) names = {names.first(), "…", names.last()};
    const auto first = names.takeFirst();
    const auto rest = names.isEmpty() ? QString() : arrow + names.join(arrow);
    const int left = room - metrics.horizontalAdvance(rest);
    const int least = qMin(metrics.horizontalAdvance(first), metrics.averageCharWidth() * 6);
    if (left >= least) return metrics.elidedText(first, Qt::ElideMiddle, left) + rest;
    return metrics.elidedText(first, Qt::ElideMiddle, least) + metrics.elidedText(rest, Qt::ElideMiddle, qMax(0, room - least));
}

// The host here tells its own viewers which computer is in front on this screen. Nothing while it isn't, or can't be used.
// The layout of protocol/src/way.rs.
void Stream::tellHost()
{
    if (teller.state() != QLocalSocket::ConnectedState) return;
    auto names = input && isVisible() && isActiveWindow() ? path() : QStringList{};
    while (names.size() > 4) names.removeLast();
    const auto now = names.join('\n');
    if (now == std::exchange(told, now)) return;
    teller.write(QByteArray(1, char(now.size())) + now.toLatin1());
}

void Stream::toggle()
{
    if (input) input->release();
    if (isFullScreen()) showNormal();
    else showFullScreen();
    showBar();
}

void Stream::resizeEvent(QResizeEvent *event)
{
    if (event) apps->dismiss(); // The list has lost its place.
    // Over a full screen it leaves the corners free. Windows there have their own buttons in them.
    const bool over = isFullScreen();
    if (!over && folded) {
        folded = false;
        bar->setAttribute(Qt::WA_TransparentForMouseEvents, false);
    }
    if (folded) showName();
    const int across = folded ? bar->sizeHint().width() : over ? qMin(width(), 560) : width();
    bar->setGeometry((width() - across) / 2, 0, across, 30);
    const auto look = QString("#bar{background:palette(window);border-bottom-left-radius:%1px;border-bottom-right-radius:%1px}"
                              "#bar *{font-size:13px}").arg(over ? 9 : 0); // Its height is fixed, and so are its letters.
    if (bar->styleSheet() != look) bar->setStyleSheet(look);
    if (!over) bar->show();
    const auto ink = palette().windowText().color();
    wide->setIcon(icon(over ? KEY_EXIT : KEY_FULL_SCREEN, ink));
    appsButton->setIcon(icon(KEY_CYCLEWINDOWS, ink));
    for (auto b : keys->findChildren<QToolButton *>()) b->setIcon(icon(b->objectName().toInt(), ink));
    wide->setToolTip(QString(over ? "Exit Full Screen" : "Full Screen") + " (Ctrl+Alt+Shift+F)");
    showName();
    int top = over ? 0 : 30, bottom = keys->isHidden() ? 0 : 38;
    keys->setGeometry(0, height() - bottom, width(), bottom);
    screen->setGeometry(0, top, width(), height() - top - bottom);
    title->ensurePolished();
    // One low strip. In a window as narrow as a phone its three parts stand one below the other.
    auto strip = static_cast<QBoxLayout *>(title->parentWidget()->layout());
    const int beside = width() - 80 - strip->itemAt(0)->sizeHint().width() - strip->itemAt(2)->sizeHint().width();
    strip->setDirection(beside < 160 ? QBoxLayout::TopToBottom : QBoxLayout::LeftToRight);
    title->setFixedWidth(qMin(title->fontMetrics().horizontalAdvance(title->text()) + 4, beside < 160 ? width() - 56 : beside));
    shade->setGeometry(screen->geometry());
    toast->move((width() - toast->width()) / 2, 50);
    full->setText(over ? "Exit Full Screen\tCtrl+Alt+Shift+F" : "Enter Full Screen\tCtrl+Alt+Shift+F");
}

// The window takes the shape of the phone's picture and turns with it. Its long side stays as it was.
void Stream::fit()
{
    if (picture.isEmpty() || isFullScreen() || isMaximized()) return; // No phone, or not any more.
    const QSize frame(0, height() - screen->height());
    const auto room = QWidget::screen()->availableSize() * .94 - frame;
    const int tall = qMax(screen->width(), screen->height());
    auto size = picture.scaled(tall, tall, Qt::KeepAspectRatio);
    if (size.width() > room.width() || size.height() > room.height()) size = size.scaled(room, Qt::KeepAspectRatio);
    resize(size + frame);
}

// The phone may have been turned while the window was full screen or maximized. KWin first gives back the old size.
void Stream::changeEvent(QEvent *event)
{
    if (event->type() == QEvent::WindowStateChange && phone) QTimer::singleShot(200, this, &Stream::fit);
    QWidget::changeEvent(event);
    if (event->type() == QEvent::ActivationChange) tellHost();
    if (event->type() == QEvent::ActivationChange && !isActiveWindow()) apps->dismiss(); // With another app in front the titles must be gone.
    if (event->type() == QEvent::PaletteChange) { // Style sheets and icons keep the old colours otherwise.
        bar->setStyleSheet({});
        launcher->setIcon(monitor(kind(deviceId(device.token)), Look::Lit, false, device.face));
        resizeEvent(nullptr);
    }
}

// place: the button has one as soon as the computer had the list last time, or everything beside it would move a moment later.
void Stream::offerApps(bool place, int what)
{
    appsAction->setVisible(place);
    appsAction->setEnabled(what);
    apps->offer(what);
    showName();
}

void Stream::showApps()
{
    if (!input) return appsButton->setChecked(false);
    showBar();
    input->release(); // Nothing reaches the computer while the list is open.
    apps->toggle();
    if (apps->open()) screen->setFocusPolicy(Qt::NoFocus); // Qt gives it the keyboard with a click, before any filter sees that.
}

void Stream::showBar()
{
    if (bar->isHidden() || folded) appeared.start();
    if (folded) fold(false);
    bar->show();
    if (isFullScreen()) hideMenu.start(1600);
}

// In full screen the bar goes. If somebody controls this desktop meanwhile, its name stays: they see the other computer
// fill this one's screen, and nothing else would tell the two apart.
void Stream::fold(bool on)
{
    folded = on && home.visited();
    bar->setAttribute(Qt::WA_TransparentForMouseEvents, folded); // What lies beneath the name can be clicked.
    bar->setVisible(!on || folded);
    resizeEvent(nullptr);
}

bool Stream::eventFilter(QObject *sender, QEvent *event)
{
    // Whoever clicks at the top edge meant what was there before the bar came, and so with the second click of a double one.
    if (sender->parent() == bar && isFullScreen()) {
        if (event->type() == QEvent::MouseButtonPress) return appeared.elapsed() < 500;
        if (event->type() == QEvent::MouseButtonDblClick) return appeared.elapsed() < 500 + QApplication::doubleClickInterval();
    }
    if (sender != screen && event->type() != QEvent::KeyPress && event->type() != QEvent::KeyRelease)
        return false;
    if (sender == screen && (event->type() == QEvent::MouseButtonPress || event->type() == QEvent::MouseButtonDblClick)
        && (apps->open() || apps->quiet())) {
        // This click only closes the list, and so does the rest of a double one. A second click whose first was not here began
        // on the list, which has become smaller since.
        if (event->type() == QEvent::MouseButtonPress) apps->dismiss(true);
        return true;
    }
    if (sender == screen && apps->open() && (event->type() == QEvent::MouseMove || event->type() == QEvent::MouseButtonRelease
        || event->type() == QEvent::Wheel || event->type() == QEvent::Leave)) return true;
    switch (event->type()) {
    case QEvent::FocusOut:
        if (input) input->release();
        return false;
    case QEvent::Leave:
        if (input && isActiveWindow() && !QApplication::mouseButtons())
            input->leave(screen->mapFromGlobal(QCursor::pos()), screen->videoRect());
        return false;
    case QEvent::ShortcutOverride:
        event->accept();
        return true;
    case QEvent::InputMethod:
        if (input) input->type(static_cast<QInputMethodEvent *>(event)->commitString());
        return true;
    case QEvent::KeyPress: case QEvent::KeyRelease: {
        auto key = static_cast<QKeyEvent *>(event);
        if (event->type() == QEvent::KeyPress && key->modifiers() == (Qt::ControlModifier | Qt::AltModifier | Qt::ShiftModifier)
            && (key->key() == Qt::Key_W || key->key() == Qt::Key_Q || key->key() == Qt::Key_F
                || (key->key() == Qt::Key_O && appsAction->isEnabled()))) {
            if (!key->isAutoRepeat()) {
                menu->close();
                if (key->key() == Qt::Key_F) toggle();
                else if (key->key() == Qt::Key_O) showApps();
                else finish(0, key->key() == Qt::Key_Q);
            }
            return true;
        }
        return sender == screen && input && input->key(key);
    }
    case QEvent::MouseMove:
        if (isFullScreen() && static_cast<QMouseEvent *>(event)->position().y() < 2
            && !static_cast<QMouseEvent *>(event)->buttons()) showBar();
        [[fallthrough]];
    case QEvent::MouseButtonPress: case QEvent::MouseButtonRelease: case QEvent::MouseButtonDblClick:
    case QEvent::Wheel:
        return input && isActiveWindow() && input->pointer(event, screen->videoRect());
    default: return false;
    }
}
