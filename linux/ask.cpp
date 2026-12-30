// "Allow galaxy to control this desktop?" The host starts this program and gives it one end of a pair of sockets as its standard
// input. It says S once the question can be seen, and then Y or N. It decides nothing itself: see src/question.rs.
#include "parts.h"
#include <LayerShellQt/Window>
#include <QDeadlineTimer>
#include <QLabel>
#include <QLocalSocket>
#include <QPainter>
#include <QPushButton>
#include <QScreen>
#include <QTimer>
#include <QVBoxLayout>
#include <cstring>
#include <unistd.h>
#include <wayland-client.h>

class Question : public QWidget {
public:
    Question(QStringList about)
    {
        name = breakable(about[1]);
        setAttribute(Qt::WA_TranslucentBackground);
        setWindowTitle("Lumen");
        setFixedWidth(484 + 2 * shadow);
        auto box = new QVBoxLayout(this);
        box->setContentsMargins(24 + shadow, 20 + shadow, 24 + shadow, 20 + shadow);
        box->setSpacing(6);
        pair = devices(about[2].isEmpty() ? Kind::Desktop : Kind::Phone, Look::Lit, true, false, true);
        box->addWidget(pair, 0, Qt::AlignHCenter);
        const bool code = !about[2].isEmpty();
        title = text("Allow " + name + " to control this desktop?", 16, true);
        info = text(code ? "Only if the code matches on " + name + "." : "Only if you are pairing it right now.", 13);
        auto beside = info; // The time stands with the digits, or with this sentence.
        if (code) {
            beside = text(QString(about[2]).insert(3, ' '), 36, true);
            beside->setFixedHeight(60);
        }
        layout()->removeWidget(beside);
        auto line = new QHBoxLayout;
        line->setSpacing(0);
        left = new QLabel;
        left->setFixedWidth(44);
        left->setForegroundRole(QPalette::PlaceholderText);
        left->setAlignment(Qt::AlignRight | Qt::AlignVCenter);
        line->addSpacing(44);
        line->addWidget(beside, 1);
        line->addWidget(left);
        box->addLayout(line);
        rights = text("It can then see and control this desktop,\nhear its sound and share the clipboard."
                      + QString(about[3] == "1" ? "\nThis replaces its previous approval." : ""), 13);
        rights->setForegroundRole(QPalette::PlaceholderText);
        auto row = new QHBoxLayout;
        row->setContentsMargins(20, 12, 20, 0);
        row->addWidget(deny = button("Deny"), 1);
        row->addSpacing(64); // A slip must not hit the other one.
        row->addWidget(allow = button("Allow"), 1);
        box->addLayout(row);
        for (auto b : {deny, allow}) {
            b->setMinimumHeight(34);
            b->setFocusPolicy(Qt::NoFocus); // No key ever means "Allow".
            b->setEnabled(false);
        }
        setStyleSheet("QPushButton{font-size:13px;border:1px solid palette(mid);border-radius:4px;background:palette(button)}"
                      "QPushButton:hover{border-color:#3189c6} QPushButton:disabled{background:palette(window);border-color:palette(midlight);color:palette(placeholder-text)}");
        connect(deny, &QPushButton::clicked, this, [this] { say('N'); qApp->quit(); });
        connect(allow, &QPushButton::clicked, this, &Question::wait);
        host.setSocketDescriptor(0);
        connect(&host, &QLocalSocket::disconnected, qApp, &QApplication::quit);
        until.setRemainingTime(about[4].toInt() * 1000);
        connect(&clock, &QTimer::timeout, this, &Question::count);
        clock.start(200);
        count();
    }
private:
    static constexpr int shadow = 28;
    QLabel *text(const QString &what, int size, bool bold = false)
    {
        auto l = new QLabel(what);
        l->setTextFormat(Qt::PlainText);
        l->setAlignment(Qt::AlignCenter);
        l->setWordWrap(true);
        l->setStyleSheet(QString("font-size:%1px;font-weight:%2").arg(size).arg(bold ? 600 : 400));
        layout()->addWidget(l);
        return l;
    }
    void say(char what) { host.write(&what, 1); host.flush(); }
    void count()
    {
        if (until.hasExpired()) return qApp->quit();
        left->setText(clockTime((until.remainingTime() + 999) / 1000));
    }
    // This side has decided. The host closes the window when the other one has too.
    void wait()
    {
        say('Y');
        for (auto l : {title, info, rights}) l->setFixedHeight(l->height()); // Nothing moves.
        rights->clear();
        title->setText("Waiting for " + name);
        info->setText("Allowed on this desktop.");
        allow->setText("Waiting…");
        allow->setEnabled(false);
        deny->setText("Cancel");
    }
    // It comes where somebody may be clicking just now. Only a click that begins and ends after a second counts.
    void showEvent(QShowEvent *event) override { QWidget::showEvent(event); windowHandle()->installEventFilter(this); }
    bool eventFilter(QObject *, QEvent *event) override
    {
        if (event->type() == QEvent::Expose && windowHandle()->isExposed() && !seen) {
            seen = true;
            QTimer::singleShot(0, this, [this] { say('S'); });
            QTimer::singleShot(1050, this, [this] { // A little more than the host asks for.
                deny->setEnabled(true);
                allow->setEnabled(true);
                allow->setStyleSheet("QPushButton{background:#1976b8;border-color:#21699b;color:white} QPushButton:hover{background:#135d94}"
                                     "QPushButton:disabled{background:palette(window);border-color:palette(midlight);color:palette(placeholder-text)}");
            });
        }
        return false;
    }
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(Qt::NoPen);
        const QRectF body = QRectF(rect()).adjusted(shadow, shadow, -shadow, -shadow);
        for (int i = shadow; i > 0; --i) { // Darkest at the edge, and a little lower than the window.
            p.setBrush(QColor(0, 0, 0, 1 + (shadow - i) / 8));
            p.drawRoundedRect(body.adjusted(-i, -i + 8, i, i), 10 + i, 10 + i);
        }
        p.setPen(QPen(palette().window().color().lightness() < 128 ? QColor(255, 255, 255, 56) : QColor(0, 0, 0, 46), 1));
        p.setBrush(palette().window());
        p.drawRoundedRect(body.adjusted(.5, .5, -.5, -.5), 10, 10);
    }
    QString name;
    QWidget *pair;
    QLabel *title, *info, *rights, *left;
    QPushButton *deny, *allow;
    QLocalSocket host;
    QDeadlineTimer until;
    QTimer clock;
    bool seen = false;
};

// Whether this desktop has layers. Only a window on one never takes the keyboard.
static bool layers()
{
    auto display = wl_display_connect(nullptr);
    if (!display) return false;
    bool found = false;
    static const wl_registry_listener listener{
        [](void *found, wl_registry *, uint32_t, const char *name, uint32_t) {
            if (!strcmp(name, "zwlr_layer_shell_v1")) *static_cast<bool *>(found) = true;
        },
        [](void *, wl_registry *, uint32_t) {}};
    wl_registry_add_listener(wl_display_get_registry(display), &listener, &found);
    wl_display_roundtrip(display);
    wl_display_disconnect(display);
    return found;
}

int main(int argc, char **argv)
{
    if (!layers()) return 1; // Then the host asks in a notice.
    qputenv("QT_QPA_PLATFORM", "wayland"); // Whatever other programs are told.
    qunsetenv("QT_WAYLAND_SHELL_INTEGRATION");
    QApplication app(argc, argv);
    if (app.platformName() != "wayland") return 1;
    app.setDesktopFileName("org.lumen.client");
    // The monitor, the device, its digits if there are any, whether it was allowed before, and the seconds it waits.
    QByteArray all;
    char next;
    while (all.count('\n') < 5 && all.size() < 1000 && ::read(0, &next, 1) == 1) all += next;
    const auto about = QString::fromUtf8(all).split('\n');
    if (about.size() < 6) return 1;
    Question question(about);
    question.winId();
    auto window = question.windowHandle();
    for (auto screen : app.screens())
        if (screen->name() == about[0]) window->setScreen(screen);
    auto layer = LayerShellQt::Window::get(window);
    layer->setLayer(LayerShellQt::Window::LayerOverlay);
    layer->setAnchors({}); // In the middle.
    layer->setKeyboardInteractivity(LayerShellQt::Window::KeyboardInteractivityNone);
    layer->setScope("lumen-ask");
    question.show();
    return app.exec();
}
