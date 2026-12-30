#pragma once

#include "apps.h"
#include "audio.h"
#include "decoder.h"
#include "home.h"
#include "input.h"
#include "screen.h"
#include <QLabel>
#include <QElapsedTimer>
#include <QMenu>
#include <QPushButton>
#include <QSocketNotifier>
#include <QThread>
#include <QToolButton>

// Scope queued network, audio and decoder events to one authenticated connection.
class Link : public QObject {
public:
    using Handler = std::function<void(int, uint32_t, QByteArray, std::shared_ptr<AVFrame>)>;
    Link(const Pairing &device, bool takeover, QSize shown, Handler callback);
    ~Link() override;
    bool offering() const { return network != nullptr; }
    bool send(int kind, int a = 0, int b = 0, int c = 0, const QByteArray &data = {});
    void sound();
    std::unique_ptr<Audio> audio;
private:
    static int32_t receive(void *, uint32_t, uint32_t, const uint8_t *, size_t);
    void post(int kind, uint32_t seq, QByteArray data = {}, std::shared_ptr<AVFrame> image = {});
    const QSize shown;
    Handler handler;
    void *handle = nullptr;
    QSocketNotifier *network = nullptr;
    QThread worker;
    QObject *queue;
    std::unique_ptr<Decoder> decoder;
    std::atomic_int inFlight = 0;
    std::atomic_bool ended = false;
};

class Stream : public QWidget {
    Q_OBJECT
public:
    explicit Stream(Home &home);
    ~Stream() override;
protected:
    bool eventFilter(QObject *, QEvent *) override;
    void closeEvent(QCloseEvent *) override;
    void changeEvent(QEvent *) override;
    void resizeEvent(QResizeEvent *) override;
private slots:
    void sleep(bool preparing);
private:
    void begin(Pairing device, bool takeover);
    void attempt(bool takeover = false);
    void stop();
    void finish(int reason = 0, bool quit = false);
    void receive(int kind, uint32_t seq, QByteArray data, std::shared_ptr<AVFrame> frame);
    void recover();
    void resume();
    void overlay();
    void notice(const QString &text);
    void toggle();
    void showBar();
    void fold(bool on);
    void showApps();
    void offerApps(bool place, int what = 0);
    void quality(uint32_t value);
    void tell();
    void disable(int feature);
    QString warning() const;
    void showName();
    QStringList path() const;
    QString shortPath(const QFontMetrics &metrics, int room) const;
    void tellHost();
    void cursor(const QByteArray &data);
    QString key(const char *name) const { return (phone ? "phone-" : "") + QString(name); }
    QSize normalSize() const { return settings.value(key("size"), phone ? QSize(430, 900) : QSize(1280, 750)).toSize(); }
    void fit();
    bool sameScreen() const;

    Home &home;
    Screen *screen;
    QWidget *bar, *shade, *keys;
    QMenu *menu;
    QToolButton *launcher, *wide;
    QPushButton *end, *appsButton;
    QAction *full, *appsAction;
    Apps *apps;
    QLabel *lost, *status, *watching, *title, *toast, *shortcut;
    QTimer retry, grace, deadline, watchdog, hideMenu, hideToast, wait;
    std::function<void()> news; // The latency value that waits for a good moment.
    Pairing device;
    QString further; // What that computer shows in front itself, by its own word: names, one per line.
    QLocalSocket teller; // To this desktop's own host, which passes on what is in front here.
    QString told;
    std::unique_ptr<Link> link;
    std::unique_ptr<Input> input;
    QDateTime started, dropped;
    QElapsedTimer appeared, elapsed, pendingBand, sample, flow;
    int drops = 0, failure = 2, frames = 0, band = -1, nextBand = -1;
    bool suspended = false, waking = false;
    bool folded = false; // The bar shows nothing but the name.
    QSet<int> disabled;
    int offered = 0;
    bool phone = false;
    QSize picture;
    QSettings settings;
};
