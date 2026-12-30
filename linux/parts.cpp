#include "parts.h"
#include <QElapsedTimer>
#include <QPainter>
#include <QFocusEvent>
#include <QFocusFrame>
#include <QPainterPath>
#include <QPointer>
#include <QPushButton>
#include <QStyle>
#include <QTimer>
#include <QWindow>
#include <cmath>

extern "C" {
#include "../mac/Lumen.h"
}

// Lumen's own colours, all in this one place: light, dark.
QColor tone(Tone which, bool dark)
{
    static const char *const all[][2] = {{"#1b5fda", "#3b82ff"}, {"#0c9a8a", "#1cc8b4"}, {"#bf7810", "#f5b84b"},
                                         {"#c22f3d", "#ff8088"}, {"#697881", "#8d99a3"}};
    return QColor(all[int(which)][dark]);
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

void paintFace(QPainter &p, const QRectF &area, int face, Part part, double up, double glow)
{
    const double scale = qMax(area.width() / 320, area.height() / 200), half = area.width() / scale / 2;
    p.save();
    p.translate(area.center() - QPointF(qMax(half, qMin(double(lumen_face_sun(face)), 320 - half)), qMax(85., area.height() / scale / 2)) * scale);
    p.scale(scale, scale);
    if (part == Part::Sun) {
        const auto layer = lumen_face_layer(face, 0);
        const auto color = QColor::fromRgb(lumen_face_colour(face, layer.colour));
        const auto disc = outline(layer.path).translated(0, -9 * up);
        const auto round = disc.boundingRect();
        QRadialGradient halo(round.center(), round.width() * 1.15);
        auto edge = color;
        edge.setAlphaF(.75 * glow);
        halo.setColorAt(0, edge);
        edge.setAlpha(0);
        halo.setColorAt(1, edge);
        p.fillRect(QRectF(0, 0, 320, 200), halo);
        p.fillPath(disc, color);
        return p.restore();
    }
    QLinearGradient sky(0, 0, 0, 144);
    sky.setColorAt(0, QColor::fromRgb(lumen_face_colour(face, 0)));
    sky.setColorAt(1, QColor::fromRgb(lumen_face_colour(face, 1)));
    if (part != Part::Front) p.fillRect(0, 0, 320, 200, sky);
    if (part != Part::Sky) for (int i = part == Part::Front; auto path = lumen_face_layer(face, i).path; ++i) {
        const auto layer = lumen_face_layer(face, i);
        auto color = QColor::fromRgb(lumen_face_colour(face, layer.colour));
        color.setAlphaF(layer.alpha / 100.f);
        p.fillPath(outline(path), color);
    }
    p.restore();
}

void paintMonitor(QPainter &p, Kind kind, Look look, bool here, int face, bool dark)
{
    const bool phone = kind == Kind::Phone, laptop = kind == Kind::Laptop;
    const QRectF glass = phone ? QRectF(15, 2, 18, 32) : laptop ? QRectF(8.5, 4, 31, 22) : QRectF(4, 3, 40, 24.5);
    const auto frame = tone(look == Look::Off || look == Look::Unknown ? Tone::Quiet : look == Look::Used ? Tone::Notice
                            : look == Look::Lost ? Tone::Stop : here ? Tone::Here : Tone::There, dark);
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
}

QPixmap monitor(Kind kind, Look look, bool here, int face, bool dark)
{
    QPixmap icon(132, 99);
    icon.setDevicePixelRatio(3);
    icon.fill(Qt::transparent);
    QPainter p(&icon);
    p.setRenderHint(QPainter::Antialiasing);
    p.scale(44 / 48., 44 / 48.);
    paintMonitor(p, kind, look, here, face, dark);
    return icon;
}

QString clockTime(qint64 seconds) { return QString("%1:%2").arg(seconds / 60).arg(seconds % 60, 2, 10, QChar('0')); }

QString breakable(const QString &name)
{
    auto parts = name.split('-');
    for (auto &part : parts) {
        const auto size = part.size(), pieces = (size + 17) / 18;
        for (auto i = pieces - 1; i > 0; --i) part.insert(size * i / pieces, QChar(0x200b));
    }
    return parts.join("-\u200b"); // Before a digit Qt doesn't break by itself.
}

qint64 now()
{
    static const auto clock = [] { QElapsedTimer t; t.start(); return t; }();
    return clock.elapsed();
}

double moved(qint64 since) { return 1 - pow(1 - qBound(0., (now() - since) / 200., 1.), 4); }

void next(QWidget *widget)
{
    if (auto window = widget->window()->windowHandle()) window->requestUpdate();
}

// This desktop and the other device, with a lock between them if they are being paired. While something is awaited, the dots
// between them light up one after the other.
class Devices : public QWidget {
public:
    Devices(Kind kind, Look state, bool locks, bool waits, bool asks) : other(kind), look(state), lock(locks), asked(asks)
    {
        setFixedSize(180, 44);
        moving = waits && style()->styleHint(QStyle::SH_Widget_Animation_Duration, nullptr, this);
        connect(&timer, &QTimer::timeout, this, [this] { if (visibleRegion().isEmpty()) timer.stop(); else update(48, 0, 84, 44); });
    }
private:
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.translate(0, 5);
        p.drawPixmap(asked ? 136 : 0, 0, monitor(Kind::Desktop, Look::Lit, true));
        p.drawPixmap(asked ? 0 : 136, 0, monitor(other, look));
        const QColor grey("#8a949c");
        p.setPen(Qt::NoPen);
        const auto places = lock ? QList<int>{59, 66, 73, 107, 114, 121} : QList<int>{66, 78, 90, 102, 114};
        for (int i = 0; i < places.size(); ++i) {
            auto color = grey;
            const double wave = (now() % 1500 / 1500. - .15 - i * .1) / .12;
            if (moving) color.setAlphaF(.3 + .7 * exp(-wave * wave));
            p.setBrush(color);
            p.drawEllipse(QPointF(places[i], 15), lock ? 1.2 : 1.6, lock ? 1.2 : 1.6);
        }
        if (moving && !timer.isActive()) timer.start(32);
        if (!lock) return;
        p.setBrush(grey);
        p.drawRoundedRect(QRectF(84, 13, 12, 9), 2, 2);
        p.setBrush(Qt::NoBrush);
        p.setPen(QPen(grey, 1.8));
        p.drawArc(QRectF(86.5, 7, 7, 9), 0, 180 * 16);
        p.drawLine(QPointF(86.5, 11.5), QPointF(86.5, 13));
        p.drawLine(QPointF(93.5, 11.5), QPointF(93.5, 13));
    }
    const Kind other;
    const Look look;
    const bool lock, asked;
    bool moving;
    QTimer timer;
};

QWidget *devices(Kind other, Look look, bool lock, bool waits, bool asked) { return new Devices(other, look, lock, waits, asked); }

// Around the control, beside it in the same parent, so it scrolls along and nothing has to make room.
class Ring : public QWidget {
public:
    Ring(QWidget *around, double radius) : QWidget(around->parentWidget()), control(around), round(radius)
    {
        setAttribute(Qt::WA_TransparentForMouseEvents);
        setGeometry(control->geometry().adjusted(-4, -4, 4, 4));
        show();
    }
    QWidget *const control;
private:
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(QPen(tone(Tone::Here), 2));
        p.drawRoundedRect(QRectF(rect()).adjusted(1, 1, -1, -1), round + 3, round + 3);
    }
    const double round;
};

QWidget *ringAround(QWidget *control, double radius) { return new Ring(control, radius); }

// There is one keyboard, so one ring. Whether it shows outlives the control: a row that is made anew gets it back.
static QPointer<Ring> ring;
static bool keys;

bool marked(const QWidget *control) { return ring && ring->control == control && !ring->visibleRegion().isEmpty(); }

class Rings : public QObject {
public:
    Rings(QWidget *around, double radius) : QObject(around), control(around), round(radius) { around->installEventFilter(this); }
private:
    bool eventFilter(QObject *, QEvent *event) override
    {
        const auto type = event->type();
        if (type == QEvent::FocusIn) {
            const auto reason = static_cast<QFocusEvent *>(event)->reason();
            if (reason == Qt::TabFocusReason || reason == Qt::BacktabFocusReason) keys = true;
            if (reason == Qt::MouseFocusReason) keys = false;
            delete ring;
            if (keys) ring = new Ring(control, round);
            if (keys) QMetaObject::invokeMethod(control, [this] { // Plasma's style adds a frame of its own. One is enough.
                for (auto frame : control->window()->findChildren<QFocusFrame *>()) frame->setWidget(nullptr);
            }, Qt::QueuedConnection);
        } else if (type == QEvent::FocusOut) {
            const auto reason = static_cast<QFocusEvent *>(event)->reason();
            if (reason != Qt::ActiveWindowFocusReason && reason != Qt::PopupFocusReason) keys = false; // After those it comes back.
            delete ring;
        } else if (ring && ring->control == control && (type == QEvent::Move || type == QEvent::Resize)) {
            ring->setGeometry(control->geometry().adjusted(-4, -4, 4, 4));
        }
        return false;
    }
    QWidget *control;
    const double round;
};

void ringed(QWidget *control, double radius) { new Rings(control, radius); }

QPushButton *button(const QString &text, bool primary)
{
    auto b = new QPushButton(text);
    b->setAutoDefault(false);
    b->setMinimumSize(88, 30);
    b->setDefault(primary);
    ringed(b);
    return b;
}
