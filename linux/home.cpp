#include "home.h"
#include <QApplication>
#include <QCloseEvent>
#include <QLabel>
#include <QMenu>
#include <QPainter>
#include <QPainterPath>
#include <QPushButton>
#include <QStyle>
#include <QVBoxLayout>

QString issue(int code)
{
    switch (code) {
    case 1: return "Tailscale unavailable";
    case 3: return "In use by another device";
    case 13: return "Taken over by another device";
    case 14: return "In use   ·   Timed out";
    case 4: return "Device identity changed";
    case 5: return "Pairing declined";
    case 6: return "Pairing expired";
    case 7: return "Display unavailable";
    case 17: return "Disconnected on the other device";
    case 8: return "HEVC video decoder unavailable";
    case 9: return "KDE Wallet unavailable";
    case 10: return "Video display unavailable";
    case 11: return "Pairing in progress";
    default: return "Device unreachable";
    }
}

QString hint(int code)
{
    switch (code) {
    case 1: return "Connect to Tailscale, then retry.";
    case 2: return "Check that both devices are on Tailscale.";
    case 4: return "Pair again only if you expected this change.";
    case 5: return "No pairing was saved.";
    case 6: return "Make sure the other device is unlocked, then retry.";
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

// Lumen's own colours, all in this one place: light, dark.
QColor tone(Tone which)
{
    static const char *const all[][2] = {{"#1b5fda", "#6ba1ff"}, {"#12b3a2", "#2dd4bf"}, {"#c97f12", "#f5b84b"},
                                         {"#c22f3d", "#ff8088"}, {"#697881", "#8d99a3"}};
    return QColor(all[int(which)][QApplication::palette().base().color().lightness() < 128]);
}

static QPainterPath outline(const char *text)
{
    QPainterPath path;
    while (const char command = *text++) {
        int v[6] = {};
        const int count = command == 'C' ? 6 : command == 'Z' ? 0 : 2;
        for (int i = 0; i < count; ++i) v[i] = strtol(text, const_cast<char **>(&text), 10);
        if (command == 'M') path.moveTo(v[0], v[1]);
        else if (command == 'L') path.lineTo(v[0], v[1]);
        else if (command == 'C') path.cubicTo(v[0], v[1], v[2], v[3], v[4], v[5]);
        else path.closeSubpath();
    }
    return path;
}

// Fills the area, cutting off what is too much but not the sun.
static void paintFace(QPainter &p, const QRectF &area, int face)
{
    const double scale = qMax(area.width() / 320, area.height() / 200), half = area.width() / scale / 2;
    p.save();
    p.translate(area.center() - QPointF(qMax(half, qMin(double(lumen_face_sun(face)), 320 - half)), qMax(85., area.height() / scale / 2)) * scale);
    p.scale(scale, scale);
    QLinearGradient sky(0, 0, 0, 144);
    sky.setColorAt(0, QColor::fromRgb(lumen_face_colour(face, 0)));
    sky.setColorAt(1, QColor::fromRgb(lumen_face_colour(face, 1)));
    p.fillRect(0, 0, 320, 200, sky);
    for (int i = 0; auto path = lumen_face_layer(face, i).path; ++i) {
        const auto layer = lumen_face_layer(face, i);
        auto color = QColor::fromRgb(lumen_face_colour(face, layer.colour));
        color.setAlphaF(layer.alpha / 100.f);
        p.fillPath(outline(path), color);
    }
    p.restore();
}

QPixmap monitor(Kind kind, Look look, bool here, int face)
{
    const bool phone = kind == Kind::Phone, laptop = kind == Kind::Laptop;
    const QRectF glass = phone ? QRectF(15, 2, 18, 32) : laptop ? QRectF(8.5, 4, 31, 22) : QRectF(4, 3, 40, 24.5);
    const auto frame = tone(look == Look::Off || look == Look::Unknown ? Tone::Quiet : look == Look::Used ? Tone::Notice
                            : look == Look::Lost ? Tone::Stop : here ? Tone::Here : Tone::There);
    QPixmap icon(132, 99);
    icon.setDevicePixelRatio(3);
    icon.fill(Qt::transparent);
    QPainter p(&icon);
    p.setRenderHint(QPainter::Antialiasing);
    p.scale(44 / 48., 44 / 48.);
    if (look != Look::Off && look != Look::Lost) {
        p.save();
        QPainterPath shape;
        shape.addRoundedRect(glass, 4.5, 4.5);
        p.setClipPath(shape);
        if (look == Look::Waiting) p.setClipRect(glass.adjusted(0, glass.height() / 2, 0, 0), Qt::IntersectClip);
        auto plain = frame; // This device, or one that is just being paired.
        plain.setAlphaF(look == Look::Used ? 1 : look == Look::Found ? 0 : .16);
        if (face < 0) p.fillRect(glass, plain);
        else paintFace(p, glass, face);
        if (look == Look::Unknown) { // The whole landscape is pale, not each layer by itself.
            p.setCompositionMode(QPainter::CompositionMode_DestinationIn);
            p.fillRect(glass, QColor(0, 0, 0, 102));
        }
        if (look == Look::Used) {
            if (face >= 0) p.fillRect(glass, QColor(11, 18, 34, 158));
            p.translate(0, phone ? 4 : 0);
            p.setPen(Qt::NoPen);
            p.setBrush(Qt::white);
            p.drawEllipse(QPointF(24, 12), 4.2, 4.2);
            p.drawChord(QRectF(16, 16, 16, 16), 0, 180 * 16);
        }
        p.restore();
    }
    p.setBrush(Qt::NoBrush);
    QPen pen(frame, 2.2, Qt::SolidLine, Qt::RoundCap);
    if (look == Look::Lost) pen.setDashPattern({3.2, 2.3});
    p.setPen(pen);
    p.drawRoundedRect(glass, 4.5, 4.5);
    p.setPen(QPen(frame, 2.6, Qt::SolidLine, Qt::RoundCap));
    if (laptop) p.drawLine(QPointF(3.5, 31), QPointF(44.5, 31));
    else if (!phone) p.drawLine(QPointF(17, 33), QPointF(31, 33));
    if (look == Look::Found) {
        const QPointF middle = glass.center(), x(4.5, 0), y(0, 4.5);
        p.drawLine(middle - x, middle + x);
        p.drawLine(middle - y, middle + y);
    }
    return icon;
}

QPushButton *button(const QString &text, bool primary)
{
    auto b = new QPushButton(text);
    b->setAutoDefault(false);
    b->setMinimumSize(88, 30);
    b->setDefault(primary);
    return b;
}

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
        setText(fontMetrics().elidedText(full, Qt::ElideRight, contentsRect().width()));
    }
};

Home::Home()
{
    setWindowTitle("Lumen");
    // Only the user changes its height. What comes and goes has its place in the list.
    setFixedWidth(600);
    setMinimumHeight(240);
    resize(600, settings.value("height", 420).toInt());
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
    list->setFocusPolicy(Qt::NoFocus);
    list->setContextMenuPolicy(Qt::CustomContextMenu);
    layout->addWidget(list);
    connect(list, &QListWidget::currentItemChanged, this, [this](auto *item) {
        if (item) { selected = item->data(Qt::UserRole).toString(); select(); }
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

Home::~Home() { delete approval; halt(); }

void Home::open()
{
    halt();
    paired.clear();
    QList<Pairing> devices;
    locked = !vault.load(devices);
    for (const auto &device : devices) {
        QString id = deviceId(device.token);
        if (id.isEmpty()) { locked = true; break; }
        paired[id] = device;
        paired[id].face = lumen_face(reinterpret_cast<const uint8_t *>(device.credentials.constData()), device.credentials.size());
    }
    if (locked)
        paired.clear();
    render();
    show();
    refresh();
}

void Home::refresh()
{
    if (locked || !target.isEmpty())
        return;
    timer.start(5000);
    if (isMinimized() || !isVisible())
        return;
    inspect({});
    for (const auto &[id, device] : paired.asKeyValueRange())
        if (!offline && !settings.value(id + "/refused").toBool())
            inspect(device);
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
        row->findChild<QPushButton *>()->setDefault(current && !offline);
    }
}

void Home::render()
{
    if (failedForget.contains(lost) || settings.value(lost + "/refused").toBool()) lost.clear();
    if (banner) {
        banner->hide();
        banner->deleteLater();
        banner = nullptr;
    }
    QSignalBlocker quiet(list);
    const int scroll = list->verticalScrollBar()->value();
    QStringList previous;
    for (int i = qMax(0, list->currentRow()); i < list->count(); ++i)
        previous << list->item(i)->data(Qt::UserRole).toString();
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
    list->setVisible(!locked && !devices.isEmpty());
    if (locked || devices.isEmpty()) {
        banner = new QWidget;
        auto box = new QVBoxLayout(banner);
        box->setAlignment(Qt::AlignCenter);
        box->addWidget(label(locked ? issue(9) : offline ? "Tailscale is off" : "Start Lumen on the other device", 17, true),
                       0, Qt::AlignCenter);
        if (locked || !offline)
            box->addWidget(label(locked ? "Unlock your wallet and allow Lumen access." : "Looking for devices on Tailscale…", 13),
                           0, Qt::AlignCenter);
        if (locked || offline) {
            auto retry = button("Retry", true);
            box->addSpacing(8);
            box->addWidget(retry, 0, Qt::AlignCenter);
            connect(retry, &QPushButton::clicked, this, &Home::open);
        }
        layout()->addWidget(banner);
        return;
    }
    auto tinted = [this](QColor color, int percent) {
        auto base = palette().base().color();
        auto mix = [percent](int a, int b) { return (a * (100 - percent) + b * percent) / 100; };
        return QColor(mix(base.red(), color.red()), mix(base.green(), color.green()),
                      mix(base.blue(), color.blue())).name();
    };
    const bool dark = palette().base().color().lightness() < 128;
    const QString amber = dark ? "#ffd173" : "#724300";
    auto add = [&](QWidget *widget, int h, QString id = {}) {
        auto item = new QListWidgetItem(list);
        item->setSizeHint(QSize(0, h));
        item->setData(Qt::UserRole, id);
        if (id.isEmpty()) item->setFlags(Qt::NoItemFlags);
        list->setItemWidget(item, widget);
        return item;
    };
    if (!devices.contains(selected)) {
        if (previous.isEmpty()) selected = devices.first();
        else {
            selected = devices.last();
            for (const QString &id : previous)
                if (devices.contains(id)) { selected = id; break; }
        }
    }
    QListWidgetItem *choice = nullptr;
    for (int i = 0; i < devices.size(); i++) {
        auto id = devices[i];
        const bool saved = paired.contains(id);
        if (i == 0 || i == paired.size()) {
            auto header = new QWidget;
            auto line = new QHBoxLayout(header);
            line->setContentsMargins(6, 0, 6, 0);
            line->setSpacing(10);
            line->addWidget(label(saved ? "Paired" : "Found on Tailscale", 12, true), 1);
            if (offline && !i) { // On a line that is there anyway.
                auto off = label("Tailscale is off", 12, true);
                off->setForegroundRole(QPalette::WindowText);
                off->setStyleSheet("color:" + amber);
                line->addWidget(off);
                auto retry = new QPushButton("Retry");
                retry->setFlat(true);
                retry->setStyleSheet("font-size:12px;font-weight:600;color:palette(link)");
                connect(retry, &QPushButton::clicked, this, &Home::open);
                line->addWidget(retry);
            }
            add(header, i ? 35 : 27);
        }
        auto name = (saved ? paired[id].token : available[id]).section('/', 0, 0);
        QString history = settings.value(id + "/last").toString();
        if (!history.isEmpty()) {
            auto ended = settings.value(id + "/ended").toDateTime().toLocalTime();
            auto days = ended.date().daysTo(QDate::currentDate());
            auto time = locale().toString(ended, days >= 7 ? "d MMM" : days >= 2 ? "ddd HH:mm" : "HH:mm");
            history = history.arg(days == 1 ? "Yesterday " + time : time);
        }
        auto display = settings.value(id + "/display").toString();
        const bool phone = settings.value(id + "/phone").toBool();
        bool refused = !failedForget.contains(id) && settings.value(id + "/refused").toBool();
        auto text = saved ? QString("Checking…") : QString("Online   ·   not paired");
        auto action = !saved ? QString("Pair…") : lost == id ? QString("Reconnect") : QString("Connect");
        bool enabled = (!offline || failedForget.contains(id)) && target.isEmpty();
        auto look = saved ? Look::Unknown : Look::Found;
        if (target == id && approval && approval->pending()) {
            qint64 seconds = approval->remaining();
            text = "Needs approval";
            if (seconds) text += QString("   ·   %1:%2 left").arg(seconds / 60).arg(seconds % 60, 2, 10, QChar('0'));
            look = Look::Used;
            if (saved) action = "Pair Again…";
        } else if (target == id && !approval) {
            text = "Connecting…"; action = "Cancel"; enabled = true; look = Look::Waiting;
        } else if (refused || errors.contains(id)) {
            text = refused ? "Needs pairing" : issue(errors[id]);
            action = refused ? "Pair Again…" : "Retry";
            look = Look::Lost;
            if (!refused && errors[id] == 14) { action = "Take Over…"; look = Look::Used; }
        } else if (saved && (offline || statuses.contains(id))) {
            const auto status = statuses.value(id);
            switch (offline || status.expiry.hasExpired() ? 1 : status.code) {
            case 0: text = "Ready"; if (!display.isEmpty()) text += "   ·   " + display;
                    look = Look::Lit; break;
            case 1: text = "Status unknown"; break;
            case 3: text = "In use"; action = "Take Over…"; look = Look::Used; break;
            case 11: text = "In use   ·   pairing in progress"; look = Look::Used; break;
            case 12: text = "Offline"; look = Look::Off; break;
            default:
                text = phone ? "Not shared" : "Not responding";
                look = Look::Off;
            }
        }
        const QString help = target == id ? QString() : phone && errors.value(id) == 2
                ? "Open Lumen on the phone and tap Share." : hint(errors.value(id));
        auto row = new QWidget;
        row->setObjectName("device");
        const bool first = i == 0 || i == paired.size();
        const bool lastEntry = i + 1 == paired.size() || i + 1 == devices.size();
        row->setStyleSheet(QString("#device{background:palette(base);border:1px solid palette(midlight);"
            "border-top-left-radius:%1px;border-top-right-radius:%1px;border-bottom-left-radius:%2px;"
            "border-bottom-right-radius:%2px;} #device[selected=true]{background:%3;}")
            .arg(first ? 8 : 0).arg(lastEntry ? 8 : 0)
            .arg(tinted(palette().highlight().color(), 20)));
        row->setBackgroundRole(QPalette::Base);
        row->setAttribute(Qt::WA_StyledBackground);
        auto line = new QHBoxLayout(row);
        line->setContentsMargins(12, 4, 8, 4);
        line->setSpacing(12);
        auto icon = new QLabel;
        icon->setPixmap(monitor(kind(id), look, false, paired.value(id).face));
        line->addWidget(icon);
        auto info = new QVBoxLayout;
        info->setSpacing(2);
        info->setAlignment(Qt::AlignVCenter);
        auto title = label(name, 15, true);
        title->setToolTip(name);
        title->setText(title->fontMetrics().elidedText(name, Qt::ElideRight, 325));
        info->addWidget(title);
        auto status = label(text, 13);
        if (look == Look::Used || look == Look::Lost) {
            status->setForegroundRole(QPalette::WindowText);
            status->setStyleSheet("color:" + (look == Look::Used ? amber : tone(Tone::Stop).name()));
        }
        info->addWidget(status);
        // One of the two, and room for it from the start, so that nothing below moves when it comes or goes.
        if (!help.isEmpty()) info->addWidget(label(help, 12));
        else if (saved && history.isEmpty()) info->addWidget(label(" ", 12));
        else if (saved) {
            auto record = new QHBoxLayout;
            record->setSpacing(0);
            auto detail = history;
            if (!history.startsWith("Disconnected by you")) {
                const QString tint = history.endsWith("stopped by you") ? (dark ? "#efa828" : "#905300")
                                                                         : (dark ? "#ff858c" : "#ae2531");
                bool busy = history.startsWith(issue(3)) || history.startsWith(issue(13));
                auto title = label(history.section("   ·   ", 0, 0), 12, !busy);
                title->setForegroundRole(QPalette::WindowText);
                title->setStyleSheet("color:" + (busy ? amber : tint));
                title->setToolTip(history);
                record->addWidget(title);
                detail.remove(0, title->text().size());
                // Keep the reason in the tooltip without truncating the outcome.
                if (detail.contains("reconnect failed"))
                    detail = detail.section("   ·   ", 0, 2);
            }
            auto last = new SessionDetail(detail.replace("   ·   ", " · "));
            last->setToolTip(history);
            record->addWidget(last, 1);
            info->addLayout(record);
        }
        line->addLayout(info, 1);
        auto act = button(action);
        act->setMinimumWidth(104); // Wide enough for all its names, so that it never moves.
        act->setFocusPolicy(Qt::NoFocus);
        act->setEnabled(enabled);
        line->addWidget(act);
        connect(act, &QPushButton::clicked, this, [this, id] { selected = id; activate(id); });
        auto item = add(row, saved ? 79 : 62, id);
        if (saved) {
            auto more = new QPushButton("•••");
            more->setFlat(true);
            more->setAccessibleName("Options for " + name);
            more->setFocusPolicy(Qt::NoFocus);
            more->setFixedSize(30, 30);
            line->addWidget(more);
            connect(more, &QPushButton::clicked, this, [this, more, id, item] {
                list->setCurrentItem(item);
                menu(id, more->mapToGlobal(QPoint(0, 30)));
            });
        } else line->addSpacing(42);
        item->setData(Qt::AccessibleTextRole, name + ", " + text);
        if (id == selected) choice = item;
    }
    list->setCurrentItem(choice);
    select();
    list->doItemsLayout(); // Else the bar and the place in the list still belong to the old rows.
    list->verticalScrollBar()->setValue(scroll);
}

void Home::activate(QString id)
{
    if (!target.isEmpty()) {
        if (id == target && !approval) cancel();
        return;
    }
    if (locked || id.isEmpty()) return;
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
    if (offline || !target.isEmpty() || !paired.contains(id) || settings.value(id + "/refused").toBool())
        return;
    failedForget.remove(id);
    halt();
    errors.remove(id);
    lost.clear();
    selected = target = id;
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
    connect(tick, &QTimer::timeout, this, &Home::render);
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
    connectAction->setEnabled(!offline && target.isEmpty() && !settings.value(id + "/refused").toBool());
    options->addSeparator();
    options->addAction("Pair Again…", this, [this, id] { pair(id); })->setEnabled(!offline && target.isEmpty());
    options->addAction("Forget…", this, [this, id] { forget(id); })->setEnabled(target != id);
    options->popup(position);
}

QDialog *Home::question(QString title, QString message, QString cancel, QString action)
{
    auto dialog = new QDialog(this);
    dialog->setAttribute(Qt::WA_DeleteOnClose);
    dialog->setWindowTitle("Lumen");
    auto box = new QVBoxLayout(dialog);
    box->addWidget(label(title, 16, true));
    auto info = label(message, 13);
    info->setForegroundRole(QPalette::WindowText);
    info->setWordWrap(true);
    info->setFixedWidth(568);
    box->addWidget(info);
    auto buttons = new QHBoxLayout;
    buttons->addStretch();
    auto back = button(cancel, true);
    buttons->addWidget(back);
    connect(back, &QPushButton::clicked, dialog, &QDialog::reject);
    auto confirm = button(action);
    buttons->addWidget(confirm);
    connect(confirm, &QPushButton::clicked, dialog, &QDialog::accept);
    box->addLayout(buttons);
    return dialog;
}

void Home::forget(const QString &id)
{
    auto dialog = question("Forget " + paired[id].token.section('/', 0, 0) + "?",
        "This removes the saved pairing on this device. Revoke access on the other device separately.", "Cancel", "Forget");
    connect(dialog, &QDialog::accepted, this, [this, id] {
        delete checks.take(id);
        QList<Pairing> fresh;
        if ((!failedForget.contains(id) || vault.load(fresh)) && vault.forget(id)) {
            failedForget.remove(id);
            paired.remove(id);
            settings.remove(id);
            statuses.remove(id);
            errors.remove(id);
            if (lost == id) lost.clear();
        } else {
            failedForget.insert(id);
            errors[id] = 9;
        }
        render();
        refresh();
    });
    dialog->open();
}

void Home::connected(const QSize &size)
{
    settings.setValue(target + "/display", QString("%1 × %2").arg(size.width()).arg(size.height()));
    settings.setValue(target + "/used", QDateTime::currentSecsSinceEpoch());
    hide();
}

void Home::outcome(QString summary, QDateTime end, bool failed)
{
    settings.setValue(target + "/ended", end);
    settings.setValue(target + "/last", summary);
    if (failed) lost = target;
}

void Home::finished(int reason)
{
    if (reason == 3 || reason == 13) statuses[target] = {3, QDeadlineTimer(15000)};
    else if (reason) errors[target] = reason;
    if (reason == 4) settings.setValue(target + "/refused", true);
    target.clear();
    open();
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

void Home::keyPressEvent(QKeyEvent *event)
{
    int direction = event->key() == Qt::Key_Up ? -1 : 1;
    switch (event->key()) {
    case Qt::Key_Return: case Qt::Key_Enter:
        if (locked || offline) return open();
        return activate(selected);
    case Qt::Key_Menu: case Qt::Key_F10:
        if (list->currentItem() && (event->key() == Qt::Key_Menu || event->modifiers() == Qt::ShiftModifier))
            menu(selected, list->viewport()->mapToGlobal(list->visualItemRect(list->currentItem()).center()));
        return;
    case Qt::Key_Escape:
        if (!target.isEmpty() && !approval) cancel();
        return;
    case Qt::Key_Up: case Qt::Key_Down:
        for (int i = list->currentRow() + direction; i >= 0 && i < list->count(); i += direction) {
            if (list->item(i)->flags().testFlag(Qt::ItemIsSelectable)) {
                list->setCurrentRow(i);
                break;
            }
        }
        return;
    default:
        if (!(event->modifiers() & (Qt::MetaModifier | Qt::ControlModifier))
            && !event->text().isEmpty() && (event->text().front().isLetterOrNumber() || event->text() == "-")) {
            if (typedUntil.hasExpired()) typed.clear();
            typed += event->text();
            typedUntil = QDeadlineTimer(1000);
            for (int i = 0; i < list->count(); ++i) {
                if (list->item(i)->data(Qt::AccessibleTextRole).toString().startsWith(typed, Qt::CaseInsensitive)) {
                    list->setCurrentRow(i);
                    return;
                }
            }
        }
        QWidget::keyPressEvent(event);
    }
}
