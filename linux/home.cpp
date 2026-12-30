#include "home.h"
#include <QAbstractButton>
#include <QCloseEvent>
#include <QCryptographicHash>
#include <QDir>
#include <QFile>
#include <QElapsedTimer>
#include <QGridLayout>
#include <QLabel>
#include <QMenu>
#include <QPainter>
#include <QPainterPath>
#include <QPixmapCache>
#include <QPushButton>
#include <QStandardPaths>
#include <QStyle>
#include <QVBoxLayout>

QString issue(int code)
{
    switch (code) {
    case 1: return "Tailscale unavailable";
    case 3: return "In use by another device";
    case 13: return "Taken over by another device";
    case 14: return "In use · Timed out";
    case 4: return "Device identity changed";
    case 5: return "Pairing declined";
    case 6: return "Pairing expired";
    case 7: return "Display unavailable";
    case 17: return "Disconnected on the other device";
    case 8: return "Can’t decode the video";
    case 9: return "KDE Wallet unavailable";
    case 10: return "Can’t show the video";
    case 11: return "Pairing in progress";
    default: return "Device unreachable";
    }
}

QString hint(int code)
{
    switch (code) {
    case 1: return "Connect to Tailscale, then retry.";
    case 2: return "Check Lumen, Tailscale and sharing there.";
    case 4: return "Pair again only if you expected this change.";
    case 5: return "No pairing was saved.";
    case 6: return "Make sure the other device is unlocked, then retry.";
    case 7: return "Check the monitor there.";
    case 9: return "Unlock your wallet and allow Lumen access.";
    case 11: return "Finish or cancel pairing on the other device.";
    default: return {};
    }
}

Kind kind(const QString &id)
{
    QSettings settings;
    return settings.value(id + "/phone").toBool() ? Kind::Phone : settings.value(id + "/laptop").toBool() ? Kind::Laptop : Kind::Desktop;
}

// This desktop's own landscape. Everybody it is paired with sees the same.
static int own()
{
    QFile file(qEnvironmentVariable("XDG_STATE_HOME", QDir::homePath() + "/.local/state") + "/lumen/native/host.der");
    if (!file.open(QFile::ReadOnly)) return -1;
    const auto id = QCryptographicHash::hash(file.readAll(), QCryptographicHash::Sha256);
    return uchar(id[0]) % 3 << 3 | uchar(id[1]) % 8; // As lumen_face does.
}

double Glow::at() const { return from + (to - from) * qBound(0., (now() - since) / 200., 1.); }

// The landscape of a computer across its card. It fades over when it lights up or goes dark. While the computer connects
// its sun rises a little and sinks again, but a quick connection stays still.
class Scene : public QWidget {
public:
    Scene(QWidget *parent, Kind device, Look state, int which, const Glow &brightness, qint64 begun)
        : QWidget(parent), kind(device), look(state), face(which), glow(brightness), since(begun)
    {
        still = face < 0 || !style()->styleHint(QStyle::SH_Widget_Animation_Duration, nullptr, this);
        connect(&timer, &QTimer::timeout, this, [this] {
            if (visibleRegion().isEmpty() || (painted == glow.to && !since)) timer.stop();
            else if (painted != glow.to || now() - since > 600) update();
        });
    }
private:
    // Drawing it starts the movement, so nothing moves behind a stream or scrolled out of view.
    void hideEvent(QHideEvent *) override { timer.stop(); }
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.setRenderHints(QPainter::Antialiasing | QPainter::SmoothPixmapTransform);
        QPainterPath shape; // Round at the top only.
        shape.addRoundedRect(QRectF(0, 0, width(), height() + 8), 7, 7);
        p.setClipPath(shape);
        p.fillRect(rect(), palette().midlight());
        if (face >= 0) {
            const qint64 waited = since ? now() - since - 600 : 0;
            const bool moving = waited > 0 && !still;
            const double up = .5 - cos(waited % 3600 / 3600. * 2 * M_PI) / 2;
            p.setOpacity(painted = still || moving ? glow.to : glow.at());
            if (moving) {
                p.drawPixmap(0, 0, picture(Part::Sky));
                paintFace(p, rect(), face, Part::Sun, up, qMin(1., waited / 700.) * (.35 + .65 * up));
                p.drawPixmap(0, 0, picture(Part::Front));
            } else p.drawPixmap(0, 0, picture(Part::All));
            if (look == Look::Used) p.fillRect(rect(), QColor(11, 18, 34, 158));
            else if (palette().base().color().lightness() < 128) p.fillRect(rect(), QColor(0, 0, 0, 41));
            p.setOpacity(1);
            if (!still && !timer.isActive() && (painted != glow.to || since)) timer.start(16);
        }
        if (face < 0 || look == Look::Off || look == Look::Lost || look == Look::Used) {
            p.translate(width() / 2. - 44, height() / 2. - 33);
            p.scale(88 / 48., 88 / 48.);
            paintMonitor(p, kind, look, false, face, palette().base().color().lightness() < 128);
        }
    }
    QPixmap picture(Part part) const
    {
        const auto key = QString("face %1 %2 %3 %4 %5").arg(face).arg(int(part)).arg(width()).arg(height()).arg(devicePixelRatioF());
        QPixmap image;
        if (QPixmapCache::find(key, &image)) return image;
        image = QPixmap(size() * devicePixelRatioF());
        image.setDevicePixelRatio(devicePixelRatioF());
        image.fill(Qt::transparent);
        QPainter p(&image);
        p.setRenderHint(QPainter::Antialiasing);
        paintFace(p, rect(), face, part);
        QPixmapCache::insert(key, image);
        return image;
    }
    const Kind kind;
    const Look look;
    const int face;
    const Glow glow;
    const qint64 since;
    double painted = -1;
    bool still;
    QTimer timer;
};

// A window with a decision takes only what begins half a second after it came to the front or its page changed (each page
// calls settle). The second click on what was there before must not decide, not even where a slower double click is set.
class Settle : public QObject {
public:
    using QObject::QObject;
    static Settle *of(const QDialog *dialog) { return static_cast<Settle *>(dialog->findChild<QObject *>("settle", Qt::FindDirectChildrenOnly)); }
    // In a window that has just opened Qt doesn't say that a click is the second one.
    static int slow() { return qMax(500, QApplication::doubleClickInterval()); }
    bool early(int more = 0) const { return !opened.isValid() || opened.elapsed() < slow() + more || changed.elapsed() < 500 + more; }
    bool eventFilter(QObject *object, QEvent *event) override
    {
        if (object == parent()) {
            if (event->type() == QEvent::Show || event->type() == QEvent::WindowActivate) opened.start();
            return false;
        }
        if (event->type() == QEvent::MouseButtonPress) return early();
        if (event->type() == QEvent::MouseButtonDblClick) return early() || changed.elapsed() < slow();
        if (event->type() != QEvent::KeyPress) return false;
        const auto key = static_cast<QKeyEvent *>(event);
        return (early() || key->isAutoRepeat()) // Held down, it never decides.
            && QList<int>{Qt::Key_Space, Qt::Key_Return, Qt::Key_Enter, Qt::Key_Select}.contains(key->key());
    }
    QElapsedTimer opened, changed;
};

void settle(QDialog *dialog)
{
    auto filter = Settle::of(dialog);
    if (!filter) {
        filter = new Settle(dialog);
        filter->setObjectName("settle");
        dialog->installEventFilter(filter);
    }
    filter->changed.start();
    for (auto b : dialog->findChildren<QPushButton *>()) b->installEventFilter(filter);
}

// For the action itself: a screen reader presses without a click or a key. Qt passes that on 0.1 s later.
bool settled(const QDialog *dialog) { return !Settle::of(dialog)->early(100); }

static QLabel *label(const QString &text, int size, bool bold = false)
{
    auto l = new QLabel(text);
    l->setTextFormat(Qt::PlainText);
    auto font = l->font();
    font.setPixelSize(size);
    font.setWeight(bold ? QFont::DemiBold : QFont::Normal);
    l->setFont(font);
    if (size <= 13) l->setForegroundRole(QPalette::PlaceholderText);
    return l;
}

class SessionDetail : public QLabel {
public:
    explicit SessionDetail(QString text) : full(std::move(text))
    {
        setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
        setForegroundRole(QPalette::PlaceholderText);
        auto f = font();
        f.setPixelSize(12);
        setFont(f);
    }
private:
    QString full;
    void resizeEvent(QResizeEvent *) override
    {
        // What doesn't fit whole is left out, from the end. The tooltip has it all.
        auto text = full;
        while (fontMetrics().horizontalAdvance(text) > contentsRect().width() && text.contains(" · "))
            text.truncate(text.lastIndexOf(" · "));
        setText(fontMetrics().elidedText(text, Qt::ElideRight, contentsRect().width()));
    }
};

// It shows what the host here says, and never only what has been clicked.
class Switch : public QAbstractButton {
public:
    Switch(bool on, const Glow &position) : at(position)
    {
        setCheckable(true);
        setChecked(on);
        setFixedSize(44, 24);
        setFocusPolicy(Qt::TabFocus);
        setObjectName("switch");
        ringed(this, 11);
        setAccessibleName("Control from my devices");
        connect(&timer, &QTimer::timeout, this, [this] { update(); if (now() - at.since > 200) timer.stop(); });
        if (now() - at.since < 200) timer.start(16);
    }
private:
    void nextCheckState() override {}
    bool hitButton(const QPoint &p) const override { return rect().contains(p); }
    void paintEvent(QPaintEvent *) override
    {
        const double t = at.at();
        const QColor off(palette().base().color().lightness() < 128 ? "#545d68" : "#b4bbc3"), on = tone(Tone::Here);
        auto mix = [t](int a, int b) { return int(a + (b - a) * t); };
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(Qt::NoPen);
        p.setBrush(QColor(mix(off.red(), on.red()), mix(off.green(), on.green()), mix(off.blue(), on.blue())));
        p.drawRoundedRect(QRectF(1, 1, 42, 22), 11, 11);
        p.setBrush(Qt::white);
        p.drawEllipse(QRectF(3 + 20 * t, 3, 18, 18));
    }
    const Glow at;
    QTimer timer;
};

Home::Home()
{
    setWindowTitle("Lumen");
    // Only the user changes its height. What comes and goes has its place in the list.
    setFixedWidth(600);
    setMinimumHeight(360); // A computer with its landscape, name and button.
    resize(600, settings.value("height", 452).toInt());
    setStyleSheet(R"(
        QPushButton { font-size:13px; padding:0 10px; border:1px solid palette(mid); border-radius:4px; background:palette(button) }
        QPushButton:hover { border-color:#3189c6 }
        QPushButton:default { background:#1976b8; border-color:#21699b; color:white }
        QPushButton:default:hover { background:#135d94 }
        QPushButton:disabled { background:palette(window); border-color:palette(midlight); color:palette(placeholder-text) }
        QPushButton:flat { border:none; background:transparent; padding:0 }
        QListWidget { background:transparent; border:none; outline:none }
        QListWidget::item:selected { background:transparent }
    )");
    auto layout = new QVBoxLayout(this);
    layout->setContentsMargins(16, 10, 16, 10);
    list = new QListWidget;
    list->setFixedWidth(568);
    list->setSelectionMode(QAbstractItemView::SingleSelection);
    list->setVerticalScrollMode(QAbstractItemView::ScrollPerPixel);
    list->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    // The list's own bar would push the rows aside. This one stands in the margin.
    list->setVerticalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    scroller = new QScrollBar(this);
    scroller->hide();
    connect(list->verticalScrollBar(), &QScrollBar::rangeChanged, this, [this](int low, int high) {
        scroller->setPageStep(list->verticalScrollBar()->pageStep());
        scroller->setRange(low, high);
        scroller->setVisible(high > low);
    });
    connect(list->verticalScrollBar(), &QScrollBar::valueChanged, scroller, &QScrollBar::setValue);
    connect(scroller, &QScrollBar::valueChanged, list->verticalScrollBar(), &QScrollBar::setValue);
    // Two cards stand side by side, everything else fills its line.
    list->setFlow(QListView::LeftToRight);
    list->setWrapping(true);
    list->setFocusPolicy(Qt::NoFocus);
    setFocusPolicy(Qt::StrongFocus); // The window itself has the keyboard until somebody presses Tab. Then Return is the button's.
    setFocus();
    connect(qApp, &QApplication::focusChanged, this, [this](QWidget *, QWidget *now) {
        if (now) if (auto item = itemOf(now)) {
            list->scrollToItem(item);
            if (item->flags().testFlag(Qt::ItemIsSelectable)) list->setCurrentItem(item);
        }
    });
    list->setContextMenuPolicy(Qt::CustomContextMenu);
    layout->addWidget(list, 0, Qt::AlignHCenter); // Maximized, everything stays together in the middle.
    connect(list, &QListWidget::currentItemChanged, this, [this](auto *item) {
        if (item) { selected = item->data(Qt::UserRole).toString(); select(); }
    });
    connect(&host, &QLocalSocket::connected, this, [this] { host.write(older ? "S" : "H"); });
    connect(&host, &QLocalSocket::readyRead, this, &Home::hear);
    connect(&host, &QLocalSocket::disconnected, this, [this] {
        heard.clear();
        older = !std::exchange(answered, false) && !older; // It didn't know the question.
        if (shared && !gone.isActive()) gone.start(700);
        QTimer::singleShot(older ? 0 : 250, this, &Home::ask);
    });
    gone.setSingleShot(true);
    connect(&gone, &QTimer::timeout, this, [this] { // It has ended.
        shared = false;
        guest.clear();
        withdraw();
        if (changed) changed();
        if (isVisible()) render();
    });
    connect(list, &QListWidget::itemDoubleClicked, this, [this](auto *) { activate(selected); });
    connect(list, &QListWidget::customContextMenuRequested, this, [this](QPoint pos) {
        auto item = list->itemAt(pos);
        if (item && item->flags().testFlag(Qt::ItemIsSelectable)) {
            list->setCurrentItem(item);
            menu(selected, list->viewport()->mapToGlobal(pos));
        }
    });
    connect(&timer, &QTimer::timeout, this, &Home::refresh);
}

Home::~Home()
{
    host.disconnect();
    for (auto line : findChildren<QLocalSocket *>()) { // What is still being asked must not answer a window that is going.
        line->disconnect();
        delete line;
    }
    delete approval;
    halt();
}

void Home::open()
{
    halt();
    if (paired.isEmpty()) remember();
    load();
    known = settings.value("allowed").toBool();
    // Its card must not push the others down a moment later. The answer comes at once, if there is a host.
    trouble.clear();
    ask();
    for (int i = 0; i < 2 && !shared && host.waitForConnected(100) && !host.waitForReadyRead(100); ++i) ask(); // Once more for an older one.
    render();
    show();
    refresh();
}

// What it has shown before, until the wallet has their keys. So nothing moves when it answers.
void Home::remember()
{
    for (const QString &id : settings.childGroups())
        if (const auto name = settings.value(id + "/name").toString(); !name.isEmpty())
            paired[id] = {name, {}, qBound(-1, settings.value(id + "/face", -1).toInt(), 23)};
}

// Somebody may still be typing the password. But KDE never answers after a "Cancel" in the window that makes a new wallet, so
// then it can be asked again.
bool Home::mayAsk() const { return !waits.isValid() || waits.elapsed() > patience; }

void Home::load()
{
    if (waits.isValid() && !mayAsk()) return; // It's still being asked.
    waits.start();
    for (int later : {300, patience + 10}) QTimer::singleShot(later, Qt::PreciseTimer, this, [this] { if (waits.isValid() && isVisible()) render(); });
    vault.load(this, [this](bool ok, const QList<Pairing> &devices) {
        waits.invalidate();
        QMap<QString, Pairing> fresh;
        for (const auto &device : devices) {
            const auto id = deviceId(device.token);
            ok = ok && !id.isEmpty();
            fresh[id] = device;
            fresh[id].face = lumen_face(reinterpret_cast<const uint8_t *>(device.credentials.constData()), device.credentials.size());
        }
        locked = !ok;
        if (locked) for (auto &device : paired) device.credentials.clear();
        else {
            for (const auto &id : paired.keys()) if (!fresh.contains(id)) settings.remove(id + "/name");
            for (const auto &[id, device] : fresh.asKeyValueRange()) {
                settings.setValue(id + "/name", device.token.section('/', 0, 0));
                settings.setValue(id + "/face", device.face);
            }
            paired = fresh;
        }
        if (!isVisible()) return;
        render();
        refresh();
    });
}

void Home::refresh()
{
    ask();
    timer.start(5000);
    if (!target.isEmpty()) // Then only the host here is asked again, in case it has restarted.
        return;
    if (locked || isMinimized() || !isVisible())
        return;
    inspect({});
    for (const auto &[id, device] : paired.asKeyValueRange())
        if (!offline && !device.credentials.isEmpty() && !settings.value(id + "/refused").toBool())
            inspect(device);
}

static QString windowPath(const QString &which) { return QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) + "/lumen-viewer-" + which + ".sock"; }

// A new start, such as "Open Lumen" in the tray, takes the place of every window that only waits. So there is one, and it comes
// to the front. One that shows a computer stays.
void Home::replaceWaiting()
{
    const QFileInfo all(windowPath("*"));
    for (const auto &file : all.dir().entryInfoList({all.fileName()}, QDir::System)) {
        QLocalSocket window;
        window.connectToServer(file.filePath());
        if (window.waitForConnected(100)) window.waitForReadyRead(1000);
        else QFile::remove(file.filePath()); // Left by a crash.
    }
}

void Home::listen(std::function<bool()> waits, std::function<void()> leave)
{
    connect(&next, &QLocalServer::newConnection, this, [this, waits, leave] {
        auto start = next.nextPendingConnection();
        connect(start, &QLocalSocket::disconnected, start, &QObject::deleteLater);
        const bool idle = waits() && target.isEmpty() && !approval && !QApplication::activeModalWidget();
        start->write(idle ? "Y" : "N");
        start->flush();
        if (idle) leave();
    });
    next.listen(windowPath(QString::number(QCoreApplication::applicationPid())));
}

QString Home::socketPath() { return QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) + "/lumen-native.sock"; }

void Home::ask()
{
    if (host.state() == QLocalSocket::UnconnectedState)
        host.connectToServer(socketPath());
}

// The host answers with its state (not from an older one), the length of a name and the name, now and with every change.
void Home::hear()
{
    heard += host.readAll();
    const int from = older ? 0 : 1;
    const auto before = std::pair{guest, sharing};
    const bool news = !answered;
    while (heard.size() > from && heard.size() > from + uchar(heard[from])) {
        const bool on = older || heard[0] != 0;
        guest = QString::fromUtf8(heard.mid(from + 1, uchar(heard[from])));
        heard.remove(0, from + 1 + uchar(heard[from]));
        if (std::exchange(sharing, on) != on)
            slide = {slide.at(), double(on), shared && style()->styleHint(QStyle::SH_Widget_Animation_Duration, nullptr, this) ? now() : 0};
        shared = answered = true;
        gone.stop();
    }
    if (before != std::pair{guest, sharing}) {
        came.start();
        trouble.clear();
        withdraw(); // It asked about something else.
    }
    if (news || before != std::pair{guest, sharing}) count();
    if (changed) changed();
    if (isVisible()) render();
}

void Home::tell(const QByteArray &what, std::function<void(QByteArray)> answer)
{
    auto line = new QLocalSocket(this);
    connect(line, &QLocalSocket::connected, line, [line, what] { line->write(what); });
    auto end = [line, answer] { line->disconnect(); answer(line->readAll()); line->deleteLater(); };
    connect(line, &QLocalSocket::disconnected, line, end);
    connect(line, &QLocalSocket::errorOccurred, line, [line, end] { if (line->state() == QLocalSocket::UnconnectedState) end(); });
    line->connectToServer(socketPath());
}

void Home::change(const QByteArray &what, const QString &failed)
{
    tell(what, [this, failed](const QByteArray &answer) {
        trouble = answer == "Y" ? QString() : failed;
        if (isVisible()) render();
        count();
    });
}

// Whether the host has said all of it: a line for every device and an empty one.
static bool whole(const QByteArray &list) { return list == "\n" || list.endsWith("\n\n"); }

// Whether anybody is allowed yet. Until then the window says how to get there.
void Home::count()
{
    if (older) return;
    tell("L", [this](const QByteArray &list) {
        if (!whole(list)) return;
        const bool any = list != "\n";
        settings.setValue("allowed", any);
        if (std::exchange(known, any) != any && isVisible()) render();
    });
}

static QByteArray sized(const QByteArray &text) { return QByteArray(1, char(text.size())) + text; }

void Home::share(bool on)
{
    if (on || guest.isEmpty()) return change(on ? QByteArray("O\1", 2) : QByteArray("O\0", 2), "Not changed");
    if (asking) return;
    asking = question("Stop sharing this desktop?", "This ends " + guest + "’s session. Only somebody at this desktop can turn it on again.",
        "Cancel", "Stop Sharing", monitor(Kind::Desktop, Look::Used, true, own()));
    connect(asking, &QDialog::accepted, this, [this] { change(QByteArray("O\0", 2), "Not changed"); });
    asking->open();
}

// The devices that may control this desktop.
void Home::allowed(QPoint position)
{
    tell("L", [this, position](const QByteArray &list) {
        auto options = new QMenu(this);
        options->setAttribute(Qt::WA_DeleteOnClose);
        if (whole(list) && list != "\n") options->addAction("Allowed devices")->setEnabled(false);
        for (const auto &line : QString::fromUtf8(list).split('\n', Qt::SkipEmptyParts))
            options->addAction("Remove " + line.section('\t', 1) + "…", this, [this, line] {
                if (asking) return;
                const auto name = line.section('\t', 1);
                asking = question("Remove " + name + "?", QString(name == guest ? "This ends its session. " : "")
                    + "It can’t connect to this desktop again until you pair it again.", "Cancel", "Remove", monitor(Kind::Desktop, Look::Lit, true, own()));
                connect(asking, &QDialog::accepted, this, [this, line] { change("X" + sized(line.section('\t', 0, 0).toUtf8()), "Device not removed"); });
                asking->open();
            });
        if (options->isEmpty()) options->addAction(whole(list) ? "No allowed devices" : "Not available")->setEnabled(false);
        options->popup(position);
    });
}

void Home::halt()
{
    timer.stop();
    qDeleteAll(checks);
    checks.clear();
}

void Home::inspect(const Pairing &device)
{
    auto id = deviceId(device.token);
    if (checks.contains(id))
        return;
    checks[id] = new Request(device, !id.isEmpty(), [this, id](int kind, int code, QByteArray data) {
        if (kind == 10 && code) {
            snapshot(QString::fromUtf8(data), true);
            return render();
        }
        delete checks.take(id);
        if (id.isEmpty()) {
            if (kind == 10) snapshot(QString::fromUtf8(data), false);
            else if (code == 1) { offline = true; found.clear(); }
        } else {
            statuses[id] = {kind == 12 ? code : 1, QDeadlineTimer(15000)};
            // Remembered, so that its picture doesn't change while it's in use or away.
            if (kind == 12 && !code && data != "laptop") settings.remove(id + "/laptop");
            else if (kind == 12 && !code) settings.setValue(id + "/laptop", true);
            const auto error = errors.value(id);
            if ((error == 14 && code != 3) || (error == 11 && !code) || (error == 2 && (!code || code == 11)) || (code == 3 && error != 14 && !failedForget.contains(id)))
                errors.remove(id);
            if (code == 4)
                settings.setValue(id + "/refused", true);
        }
        render();
    });
}

// More: the computers. A phone takes longer to answer, so it isn't missing yet.
void Home::snapshot(const QString &text, bool more)
{
    QMap<QString, QString> tokens;
    auto items = text.split('\n', Qt::SkipEmptyParts);
    for (auto &token : items) {
        const bool phone = token.endsWith("/phone");
        if (phone) token.chop(6);
        auto id = deviceId(token);
        if (id.isEmpty() || tokens.contains(id))
            return;
        tokens[id] = token;
        if (settings.value(id + "/phone").toBool() != phone) settings.setValue(id + "/phone", phone);
    }
    offline = false;
    QSet<QString> missing;
    for (auto it = found.begin(); it != found.end();) {
        auto id = deviceId(*it);
        if (tokens.contains(id)) *it = tokens.take(id);
        else if (!more && absent.contains(id)) { it = found.erase(it); continue; }
        else missing.insert(id);
        ++it;
    }
    if (!more) absent = missing;
    for (const auto &token : items)
        if (tokens.contains(deviceId(token))) found.append(token);
}

void Home::select()
{
    for (int i = 0; i < list->count(); ++i) {
        auto item = list->item(i);
        if (!item->flags().testFlag(Qt::ItemIsSelectable))
            continue;
        auto row = list->itemWidget(item);
        bool current = list->currentItem() == item;
        const bool active = current && !offline;
        if (row->property("selected").toBool() != active) {
            row->setProperty("selected", active);
            row->style()->unpolish(row);
            row->style()->polish(row);
            row->update();
        }
        row->findChild<QPushButton *>("act")->setDefault(current && !offline && target.isEmpty()); // "Cancel" isn't what one is here for.
    }
}

void Home::render()
{
    // The rows are made anew. The keyboard stays with the same button.
    const auto held = focusWidget();
    const auto heldIn = held ? itemOf(held) : nullptr;
    const auto heldRow = heldIn ? heldIn->data(Qt::UserRole).toString() : QString();
    const auto heldName = held ? held->objectName() : QString();
    if (banner) {
        banner->hide();
        banner->deleteLater();
        banner = nullptr;
    }
    QSignalBlocker quiet(list);
    const int scroll = list->verticalScrollBar()->value();
    QStringList previous;
    for (int i = qMax(0, list->currentRow()); i < list->count(); ++i)
        if (auto id = list->item(i)->data(Qt::UserRole).toString(); !id.isEmpty()) previous << id;
    list->clear();
    QList<QString> devices = paired.keys();
    std::sort(devices.begin(), devices.end(), [this](const auto &a, const auto &b) {
        auto x = settings.value(a + "/used").toLongLong(), y = settings.value(b + "/used").toLongLong();
        return x != y ? x > y : paired[a].token.section('/', 0, 0) < paired[b].token.section('/', 0, 0);
    });
    QMap<QString, QString> available;
    for (const auto &token : found) {
        auto id = deviceId(token);
        if (!paired.contains(id)) {
            devices.append(id);
            available[id] = token;
        }
    }
    if (locked && paired.isEmpty()) devices.clear();
    const bool asks = waits.isValid() && waits.elapsed() >= 300; // The wallet. Usually it answers at once.
    list->setVisible(shared || !devices.isEmpty());
    list->setMaximumHeight(devices.isEmpty() ? 89 : QWIDGETSIZE_MAX); // This desktop alone, above what is to be said.
    if (devices.isEmpty()) {
        banner = new QWidget;
        auto box = new QVBoxLayout(banner);
        box->setAlignment(Qt::AlignCenter);
        const bool searches = !locked && !offline, first = searches && shared && !older;
        box->addWidget(::devices(Kind::Desktop, searches ? Look::Found : Look::Off, false, searches), 0, Qt::AlignCenter);
        box->addSpacing(8);
        box->addWidget(label(locked ? issue(9) : offline ? "Tailscale is off" : first ? "Open Lumen on your other device" : "Start Lumen on the other device", 17, true),
                       0, Qt::AlignCenter);
        if (locked || !offline)
            box->addWidget(label(locked ? hint(9) : first ? "Then choose this desktop there." : "Looking for devices on Tailscale…", 13),
                           0, Qt::AlignCenter);
        if (locked || offline) {
            auto retry = button("Retry", true);
            retry->setObjectName("retry");
            retry->setFocusPolicy(Qt::TabFocus);
            retry->setEnabled(!locked || !asks || mayAsk());
            box->addSpacing(8);
            box->addWidget(retry, 0, Qt::AlignCenter);
            connect(retry, &QPushButton::clicked, this, &Home::open);
        }
        layout()->addWidget(banner);
        for (auto w : banner->findChildren<QWidget *>()) w->setHidden(first && known); // Then it only keeps the card at the top.
        banner->show(); // Before the keyboard comes back to its button.
    }
    auto tinted = [this](QColor color, int percent) {
        auto base = palette().base().color();
        auto mix = [percent](int a, int b) { return (a * (100 - percent) + b * percent) / 100; };
        return QColor(mix(base.red(), color.red()), mix(base.green(), color.green()),
                      mix(base.blue(), color.blue())).name();
    };
    const bool dark = palette().base().color().lightness() < 128;
    const QString amber = dark ? "#ffd173" : "#724300";
    auto add = [&](QWidget *widget, int h, QString id = {}, int w = 567) {
        auto item = new QListWidgetItem(list);
        item->setSizeHint(QSize(w, h));
        item->setData(Qt::UserRole, id);
        if (id.isEmpty()) item->setFlags(Qt::NoItemFlags);
        list->setItemWidget(item, widget);
        return item;
    };
    if (shared) {
        auto header = new QWidget;
        auto line = new QHBoxLayout(header);
        line->setContentsMargins(6, 0, 6, 0);
        line->addWidget(label("This desktop", 12, true));
        add(header, 27);
        auto row = new QWidget;
        row->setObjectName("device");
        row->setStyleSheet("#device{background:palette(base);border:1px solid palette(midlight);border-radius:8px}");
        line = new QHBoxLayout(row);
        line->setContentsMargins(12, 4, 8, 4);
        line->setSpacing(12);
        auto icon = new QLabel;
        const bool cut = offline && sharing && guest.isEmpty(); // Nobody can reach it.
        icon->setPixmap(monitor(Kind::Desktop, !guest.isEmpty() ? Look::Used : sharing && !cut ? Look::Lit : Look::Off, true, own()));
        line->addWidget(icon);
        auto side = new QVBoxLayout;
        side->setSpacing(2);
        side->setAlignment(Qt::AlignVCenter);
        auto title = label({}, 15, true);
        title->setText(title->fontMetrics().elidedText(guest.isEmpty() ? "Control from my devices" : guest, Qt::ElideMiddle, older ? 440 : guest.isEmpty() ? 360 : 270));
        title->setToolTip(guest);
        side->addWidget(title);
        auto status = label(!guest.isEmpty() ? "Connected" : cut ? "Tailscale is off" : sharing ? "On" : "Off", 13);
        if (!trouble.isEmpty()) status->setText(status->text() + " · " + trouble);
        if (!guest.isEmpty() || cut) {
            status->setForegroundRole(QPalette::WindowText);
            status->setStyleSheet("color:" + amber);
        }
        side->addWidget(status);
        line->addLayout(side, 1);
        if (!older) {
            if (!guest.isEmpty()) {
                auto end = button("Disconnect");
                end->setMinimumWidth(104);
                end->setFocusPolicy(Qt::TabFocus);
                end->setObjectName("end");
                connect(end, &QPushButton::clicked, this, [this, end] {
                    if (came.elapsed() < 500) return; // Nobody has read this name yet.
                    letGo(); // Else Qt gives the keyboard to the switch beside it.
                    end->setEnabled(false);
                    change("D" + sized(guest.toUtf8()), "Not disconnected");
                });
                line->addWidget(end);
            }
            auto on = new Switch(sharing, slide);
            connect(on, &QAbstractButton::clicked, this, [this] { share(!sharing); });
            line->addWidget(on);
            auto more = new QPushButton("•••");
            more->setFlat(true);
            more->setAccessibleName("Allowed devices");
            more->setToolTip("Allowed devices");
            more->setFocusPolicy(Qt::TabFocus);
            more->setObjectName("more");
            ringed(more);
            more->setFixedSize(30, 30);
            connect(more, &QPushButton::clicked, this, [this, more] { allowed(more->mapToGlobal(QPoint(0, more->height()))); });
            line->addWidget(more);
        }
        add(row, 62);
    }
    if (!devices.isEmpty() && !devices.contains(selected)) {
        if (previous.isEmpty()) selected = devices.first();
        else {
            selected = devices.last();
            for (const QString &id : previous)
                if (devices.contains(id)) { selected = id; break; }
        }
    }
    QListWidgetItem *choice = nullptr;
    auto font = this->font();
    font.setPixelSize(13);
    const int widest = qMax(104, QFontMetrics(font).horizontalAdvance("Open Wallet…") + 24);
    for (int i = 0; i < devices.size(); i++) {
        auto id = devices[i];
        const bool saved = paired.contains(id);
        if (i == 0 || i == paired.size()) {
            auto header = new QWidget;
            auto line = new QHBoxLayout(header);
            line->setContentsMargins(6, 0, 6, 0);
            line->setSpacing(10);
            line->addWidget(label(saved ? "Devices" : "Found on Tailscale", 12, true), 1);
            if (offline && !i) { // On a line that is there anyway.
                auto off = label("Tailscale is off", 12, true);
                off->setForegroundRole(QPalette::WindowText);
                off->setStyleSheet("color:" + amber);
                line->addWidget(off);
                auto retry = new QPushButton("Retry");
                retry->setFlat(true);
                retry->setFocusPolicy(Qt::TabFocus);
                retry->setObjectName("retry");
                ringed(retry);
                retry->setStyleSheet("font-size:12px;font-weight:600;color:palette(link)");
                connect(retry, &QPushButton::clicked, this, &Home::open);
                line->addWidget(retry);
            }
            add(header, i || shared ? 35 : 27);
        }
        auto name = (saved ? paired[id].token : available[id]).section('/', 0, 0);
        QString history = settings.value(id + "/last").toString().replace("   ·   ", " · "); // As older versions saved it.
        qint64 days = 0;
        if (!history.isEmpty()) {
            auto ended = settings.value(id + "/ended").toDateTime().toLocalTime();
            days = ended.date().daysTo(QDate::currentDate());
            auto time = locale().toString(ended, days >= 7 ? "d MMM" : days >= 2 ? "ddd HH:mm" : "HH:mm");
            history = history.arg(days == 1 ? "Yesterday " + time : time);
        }
        auto display = settings.value(id + "/display").toString();
        const bool phone = settings.value(id + "/phone").toBool();
        bool refused = !failedForget.contains(id) && settings.value(id + "/refused").toBool();
        auto text = saved ? QString("Checking…") : QString("Online");
        auto action = !saved ? QString("Pair…") : failedForget.contains(id) ? QString("Forget…") : QString("Connect");
        bool enabled = (!offline || failedForget.contains(id)) && target.isEmpty();
        auto look = saved ? Look::Unknown : Look::Found;
        if (locked || (asks && (!saved || paired[id].credentials.isEmpty()))) {
            if (saved) text = asks ? QString("Waiting for KDE Wallet") : issue(9);
            action = "Open Wallet…";
            enabled = !asks || mayAsk();
        } else if (target == id && approval && approval->pending()) {
            qint64 seconds = approval->remaining();
            text = "Pairing…";
            if (seconds) { // The other device asks somebody now.
                text = "Needs approval · " + clockTime(seconds) + " left";
                look = Look::Used;
            }
            if (saved) action = "Pair Again…";
        } else if (target == id && !approval) {
            text = "Connecting…"; action = "Cancel"; enabled = true; look = Look::Waiting;
        } else if (refused || errors.contains(id)) {
            text = refused ? "Needs pairing" : issue(errors[id]);
            if (refused) action = "Pair Again…";
            look = !refused && errors[id] == 14 ? Look::Used : Look::Lost;
        } else if (saved && (offline || statuses.contains(id))) {
            const auto status = statuses.value(id);
            switch (offline || status.expiry.hasExpired() ? 1 : status.code) {
            case 0: text = "Ready"; if (!display.isEmpty()) text += " · " + display;
                    look = Look::Lit; break;
            case 1: text = "Status unknown"; break;
            case 3: text = "In use"; look = Look::Used; break;
            case 11: text = "In use · pairing in progress"; look = Look::Used; break;
            case 12: text = "Offline"; look = Look::Off; break;
            default:
                text = phone ? "Not shared" : "No answer";
                look = Look::Off;
            }
        }
        const QString help = target == id ? QString() : locked && saved && !asks ? hint(9) : phone && errors.value(id) == 2
                ? "Open Lumen on the phone and tap Share." : errors.value(id) == 2 && kind(id) == Kind::Laptop
                ? "It may be asleep, locked or not shared." : hint(errors.value(id));
        // One or two computers get room for their landscape.
        const bool card = saved && paired.size() <= 2, alone = card && paired.size() == 1;
        auto row = new QWidget;
        row->setObjectName("device");
        const bool first = card || i == 0 || i == paired.size();
        const bool lastEntry = card || i + 1 == paired.size() || i + 1 == devices.size();
        row->setStyleSheet(QString("#device{background:palette(base);border:1px solid palette(midlight);"
            "border-top-left-radius:%1px;border-top-right-radius:%1px;border-bottom-left-radius:%2px;"
            "border-bottom-right-radius:%2px;} #device[selected=true]{background:%3;}")
            .arg(first ? 8 : 0).arg(lastEntry ? 8 : 0)
            .arg(card ? palette().base().color().name() : tinted(palette().highlight().color(), 20)));
        row->setBackgroundRole(QPalette::Base);
        row->setAttribute(Qt::WA_StyledBackground);
        const auto device = kind(id);
        const int face = paired.value(id).face;
        auto title = label(name, 15, true);
        title->setToolTip(name);
        title->setText(title->fontMetrics().elidedText(name, card ? Qt::ElideMiddle : Qt::ElideRight, card && !alone ? 215 : 325));
        auto status = label(text, 13);
        if (look == Look::Used || look == Look::Lost) {
            status->setForegroundRole(QPalette::WindowText);
            status->setStyleSheet("color:" + (look == Look::Used ? amber : tone(Tone::Stop).name()));
        }
        // One of the two, and room for it from the start, so that nothing below moves when it comes or goes.
        QLayout *last = new QHBoxLayout;
        static_cast<QHBoxLayout *>(last)->setSpacing(0);
        if (!help.isEmpty()) last->addWidget(label(help, 12));
        else if (saved && history.isEmpty()) last->addWidget(label(" ", 12));
        else if (saved) {
            auto detail = history;
            if (!days && !history.startsWith("Disconnected")) { // Only what went wrong, and only today.
                const QString tint = history.endsWith("stopped by you") ? (dark ? "#efa828" : "#905300")
                                                                         : (dark ? "#ff858c" : "#ae2531");
                bool busy = history.startsWith(issue(3)) || history.startsWith(issue(13));
                auto title = label(history.section(" · ", 0, 0), 12, !busy);
                title->setForegroundRole(QPalette::WindowText);
                title->setStyleSheet("color:" + (busy ? amber : tint));
                title->setToolTip(history);
                last->addWidget(title);
                detail.remove(0, title->text().size());
            }
            auto record = new SessionDetail(detail);
            record->setToolTip(history);
            static_cast<QHBoxLayout *>(last)->addWidget(record, 1);
        }
        auto act = button(action);
        act->setParent(row);
        act->setObjectName("act");
        act->setMinimumWidth(widest); // Wide enough for all its names, so that it never moves.
        act->setFocusPolicy(Qt::TabFocus);
        act->setEnabled(enabled);
        connect(act, &QPushButton::clicked, this, [this, id] { selected = id; activate(id); });
        auto more = new QPushButton("•••", row);
        more->setFlat(true);
        more->setAccessibleName("Options for " + name);
        more->setFocusPolicy(Qt::TabFocus);
        more->setObjectName("more");
        ringed(more);
        more->setFixedSize(30, 30);
        auto side = new QVBoxLayout; // Name, state and history, one below the other.
        side->setSpacing(2);
        side->setAlignment(Qt::AlignVCenter);
        side->addWidget(title);
        QListWidgetItem *item;
        if (card) {
            auto &shine = glow[id];
            const double light = face < 0 || look == Look::Off || look == Look::Lost ? 0
                // Until there is an answer it stays as it was.
                : look == Look::Unknown ? (text == "Checking…" ? qMax(shine.to, .4) : .4) : 1;
            if (light != shine.to) shine = {shine.at(), light, now()};
            if (look != Look::Waiting) { if (waiting.first == id) waiting = {}; }
            else if (waiting.first != id) waiting = {id, now()};
            auto stack = new QVBoxLayout(row);
            stack->setContentsMargins(1, 1, 1, 0);
            stack->setSpacing(0);
            auto scene = new Scene(row, device, look, face, shine, waiting.first == id ? waiting.second : 0);
            scene->setFixedHeight(alone ? 220 : 170);
            stack->addWidget(scene);
            auto low = new QHBoxLayout;
            if (alone) {
                low->setContentsMargins(15, 7, 7, 8);
                low->setSpacing(12);
                side->addWidget(status);
                side->addLayout(last);
                low->addLayout(side, 1);
                low->addWidget(act);
                low->addWidget(more);
                stack->addLayout(low);
                item = add(row, 220 + 79, id);
            } else {
                low->setContentsMargins(13, 4, 5, 0);
                low->addWidget(title, 1);
                low->addWidget(more);
                stack->addLayout(low);
                auto middle = new QHBoxLayout;
                middle->setContentsMargins(13, 0, 9, 0);
                middle->addStrut(36); // The longest reasons take two lines.
                status->setWordWrap(true);
                middle->addWidget(status, 1);
                middle->addWidget(act);
                stack->addLayout(middle);
                last->setContentsMargins(13, 3, 13, 9);
                stack->addLayout(last);
                delete side;
                auto place = new QWidget; // With the gap between the two.
                auto gap = new QHBoxLayout(place);
                gap->setContentsMargins(i ? 6 : 0, 0, i ? 0 : 6, 0);
                gap->addWidget(row);
                item = add(place, 170 + 102, id, 283); // Two must fit on a line.
            }
        } else {
            auto line = new QHBoxLayout(row);
            line->setContentsMargins(12, 4, 8, 4);
            line->setSpacing(12);
            auto icon = new QLabel;
            icon->setPixmap(monitor(device, look, false, face));
            line->addWidget(icon);
            side->addWidget(status);
            if (last->count()) side->addLayout(last);
            else delete last; // Empty it would hold the names to their width.
            line->addLayout(side, 1);
            line->addWidget(act);
            if (saved) line->addWidget(more);
            else { delete more; line->addSpacing(paired.size() > 2 ? 42 : 6); } // Below the buttons of other rows.
            item = add(row, saved ? 79 : 62, id);
        }
        if (saved) connect(more, &QPushButton::clicked, this, [this, more, id, item] {
            list->setCurrentItem(item);
            menu(id, more->mapToGlobal(QPoint(0, 30)));
        });
        item->setData(Qt::AccessibleTextRole, name + ", " + text + (saved ? "" : ", not paired"));
        if (id == selected) choice = item;
    }
    list->setCurrentItem(choice);
    select();
    list->doItemsLayout(); // Else the bar and the place in the list still belong to the old rows.
    list->verticalScrollBar()->setValue(scroll);
    // From the top to the bottom, and in each row from left to right.
    QWidget *last = this;
    QWidget *again = nullptr;
    for (int i = 0; i <= list->count(); ++i) {
        const auto item = list->item(i);
        auto row = item ? list->itemWidget(item) : banner;
        for (const char *name : {"retry", "end", "switch", "act", "more"}) {
            auto control = row ? row->findChild<QWidget *>(name) : nullptr;
            if (!control) continue;
            setTabOrder(last, control);
            control->installEventFilter(this);
            last = control;
            if (name == heldName && (item ? item->data(Qt::UserRole).toString() : QString()) == heldRow) again = control;
        }
    }
    if (!heldName.isEmpty()) {
        if (again && again->isEnabled()) again->setFocus(Qt::TabFocusReason);
        else letGo();
    }
}

// The question goes by itself.
void Home::withdraw()
{
    if (!asking) return;
    asking->reject();
    letGo();
}

// The window itself takes the keyboard back. What is pressed next was meant for the button.
void Home::letGo()
{
    setFocus();
    still = QDeadlineTimer(500);
}

void Home::activate(QString id)
{
    if (!target.isEmpty()) {
        // The second click on Connect must not cancel. Escape does at once.
        if (id == target && !approval && begun.elapsed() >= qMax(500, QApplication::doubleClickInterval())) cancel();
        return;
    }
    if (locked || (waits.isValid() && paired.value(id).credentials.isEmpty())) return open();
    if (id.isEmpty()) return;
    if (failedForget.contains(id)) return forget(id);
    if (offline)
        return;
    if (!paired.contains(id) || settings.value(id + "/refused").toBool())
        return pair(id);
    const auto status = statuses.value(id);
    connectTo(id, errors.value(id) == 14 || (!errors.contains(id) && status.code == 3 && !status.expiry.hasExpired()));
}

void Home::connectTo(QString id, bool takeover)
{
    if (offline || !target.isEmpty() || paired.value(id).credentials.isEmpty() || settings.value(id + "/refused").toBool())
        return;
    failedForget.remove(id);
    halt();
    timer.start(5000);
    errors.remove(id);
    asked = takeover;
    selected = target = id;
    begun.start();
    render();
    start(paired[id], takeover);
}

void Home::pair(const QString &id)
{
    auto token = paired.value(id).token;
    for (const auto &candidate : found)
        if (deviceId(candidate) == id) token = candidate;
    if (offline || !target.isEmpty() || token.isEmpty())
        return;
    halt();
    failedForget.remove(id);
    target = selected = id;
    errors.remove(id);
    approval = new Approval(this, vault, token);
    auto tick = new QTimer(approval);
    connect(tick, &QTimer::timeout, this, [this] {
        if (approval) approval->count();
        render();
    });
    tick->start(1000);
    connect(approval, &QDialog::finished, this, [this, id](int result) {
        approval->deleteLater();
        approval = nullptr;
        target.clear();
        if (result == QDialog::Accepted) {
            settings.remove(id + "/refused");
            settings.remove(id + "/display");
            statuses.remove(id);
            open();
            if (!locked) connectTo(id);
        } else {
            render();
            refresh();
        }
    });
    render();
    approval->open();
}

void Home::menu(const QString &id, QPoint position)
{
    if (!paired.contains(id)) return;
    auto options = new QMenu(this);
    options->setAttribute(Qt::WA_DeleteOnClose);
    auto connectAction = options->addAction("Connect", this, [this, id] { connectTo(id); });
    const bool open = !paired[id].credentials.isEmpty(); // The wallet
    connectAction->setEnabled(open && !offline && target.isEmpty() && !settings.value(id + "/refused").toBool());
    options->addSeparator();
    options->addAction("Pair Again…", this, [this, id] { pair(id); })->setEnabled(open && !offline && target.isEmpty());
    options->addAction("Forget…", this, [this, id] { forget(id); })->setEnabled(open && target != id);
    options->popup(position);
}

QDialog *Home::question(QString title, QString message, QString cancel, QString action, const QPixmap &picture)
{
    auto dialog = new QDialog(this);
    dialog->setAttribute(Qt::WA_DeleteOnClose);
    dialog->setWindowTitle("Lumen");
    auto box = new QGridLayout(dialog);
    box->setContentsMargins(20, 20, 20, 16);
    box->setHorizontalSpacing(16);
    auto image = new QLabel;
    image->setPixmap(picture);
    box->addWidget(image, 0, 0, 2, 1, Qt::AlignTop);
    box->addWidget(label(title, 16, true), 0, 1);
    auto info = label(message, 13);
    info->setForegroundRole(QPalette::WindowText);
    info->setWordWrap(true);
    info->setFixedWidth(410);
    box->addWidget(info, 1, 1);
    auto buttons = new QHBoxLayout;
    buttons->setContentsMargins(0, 12, 0, 0);
    buttons->setSpacing(8);
    buttons->addStretch();
    auto back = button(cancel, true);
    buttons->addWidget(back);
    connect(back, &QPushButton::clicked, dialog, &QDialog::reject);
    auto confirm = button(action);
    buttons->addWidget(confirm);
    connect(confirm, &QPushButton::clicked, dialog, &QDialog::accept);
    box->addLayout(buttons, 2, 0, 1, 2);
    settle(dialog);
    return dialog;
}

void Home::forget(const QString &id)
{
    auto dialog = question("Forget " + paired[id].token.section('/', 0, 0) + "?",
        "This removes the saved pairing on this device. Revoke access on the other device separately.", "Cancel", "Forget",
        monitor(kind(id), Look::Lit, false, paired[id].face));
    connect(dialog, &QDialog::accepted, this, [this, id] {
        delete checks.take(id);
        auto forgotten = [this, id](bool ok) {
            if (ok) {
                failedForget.remove(id);
                paired.remove(id);
                settings.remove(id);
                statuses.remove(id);
                errors.remove(id);
            } else {
                failedForget.insert(id);
                errors[id] = 9;
            }
            render();
            refresh();
        };
        if (!failedForget.contains(id)) return forgotten(vault.forget(id));
        vault.load(this, [this, id, forgotten](bool ok, const QList<Pairing> &) { forgotten(ok && vault.forget(id)); });
    });
    dialog->open();
}

void Home::connected(const QSize &size)
{
    settings.setValue(target + "/display", QString("%1 × %2").arg(size.width()).arg(size.height()));
    settings.setValue(target + "/used", QDateTime::currentSecsSinceEpoch());
    asked = true; // Whoever comes later has taken over.
    hide();
}

void Home::outcome(QString summary, QDateTime end)
{
    settings.setValue(target + "/ended", end);
    settings.setValue(target + "/last", summary);
}

void Home::finished(int reason)
{
    // In use since the last check. Now ask, without a moment in which Cancel would find nothing to cancel.
    if (reason == 3 && !asked) {
        const auto id = std::exchange(target, {});
        const auto click = begun;
        connectTo(id, true);
        begun = click; // Nobody has clicked again.
        return;
    }
    if (reason == 3 || reason == 13) statuses[target] = {3, QDeadlineTimer(15000)};
    else if (reason) errors[target] = reason;
    if (reason == 4) settings.setValue(target + "/refused", true);
    target.clear();
    const bool back = isHidden();
    open();
    if (back) letGo(); // What is pressed now was meant for the other computer.
}

void Home::resizeEvent(QResizeEvent *)
{
    scroller->setGeometry(width() - 14, 0, 14, height());
}

void Home::closeEvent(QCloseEvent *event)
{
    if (approval) {
        approval->reject();
        if (approval) return event->ignore();
    }
    if (!target.isEmpty()) cancel();
    halt();
    settings.setValue("height", height());
    QWidget::closeEvent(event);
}

// The row that a control is in.
QListWidgetItem *Home::itemOf(QWidget *control) const
{
    for (int i = 0; i < list->count(); ++i)
        if (auto row = list->itemWidget(list->item(i)); row && row->isAncestorOf(control)) return list->item(i);
    return nullptr;
}

// Every key at a button comes here first. Return and Space press it only while its ring can be seen.
bool Home::eventFilter(QObject *button, QEvent *event)
{
    if (event->type() != QEvent::KeyPress) return false;
    auto key = static_cast<QKeyEvent *>(event);
    const bool space = key->key() == Qt::Key_Space;
    if (key->key() == Qt::Key_Tab || key->key() == Qt::Key_Backtab) return false;
    if ((space || key->key() == Qt::Key_Return || key->key() == Qt::Key_Enter) && !marked(static_cast<QWidget *>(button))) letGo();
    else if (space) return false;
    keyPressEvent(key);
    key->accept();
    return true;
}

void Home::keyPressEvent(QKeyEvent *event)
{
    int direction = event->key() == Qt::Key_Up || event->key() == Qt::Key_Left ? -1 : 1;
    switch (event->key()) {
    case Qt::Key_Return: case Qt::Key_Enter:
        if (event->isAutoRepeat() || !still.hasExpired()) return;
        if (auto control = qobject_cast<QAbstractButton *>(focusWidget())) return control->click();
        if (locked || offline) return open();
        if (target.isEmpty()) activate(selected);
        return;
    case Qt::Key_Menu: case Qt::Key_F10:
        if (list->currentItem() && (event->key() == Qt::Key_Menu || event->modifiers() == Qt::ShiftModifier))
            menu(selected, list->viewport()->mapToGlobal(list->visualItemRect(list->currentItem()).center()));
        return;
    case Qt::Key_Escape:
        setFocus();
        if (!target.isEmpty() && !approval) cancel();
        return;
    case Qt::Key_Up: case Qt::Key_Down: case Qt::Key_Left: case Qt::Key_Right:
        setFocus(); // Return means the selected one again.
        for (int i = list->currentRow() + direction; i >= 0 && i < list->count(); i += direction) {
            if (list->item(i)->flags().testFlag(Qt::ItemIsSelectable)) {
                list->setCurrentRow(i);
                break;
            }
        }
        return;
    default:
        if (!(event->modifiers() & (Qt::MetaModifier | Qt::ControlModifier | Qt::AltModifier))
            && !event->text().isEmpty() && (event->text().front().isLetterOrNumber() || event->text() == "-")) {
            if (typedUntil.hasExpired()) typed.clear();
            typed += event->text();
            typedUntil = QDeadlineTimer(1000);
            for (int i = 0; i < list->count(); ++i) {
                if (list->item(i)->data(Qt::AccessibleTextRole).toString().startsWith(typed, Qt::CaseInsensitive)) {
                    setFocus();
                    list->setCurrentRow(i);
                    return;
                }
            }
        }
        QWidget::keyPressEvent(event);
    }
}
