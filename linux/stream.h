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
#include <deque>
#include <map>
#include <mutex>

// The pictures on their way through the decoder, and what the window hasn't taken yet. Times are in ms.
class Waiting {
public:
    /// Whether one more may come. After a jam of the link many come at once, and decoding a second of them takes less time than
    /// asking for a new start. Only a decoder that is really too slow gets that, instead of an ever longer delay.
    bool admits(uint32_t seq, qint64 now);
    /// The oldest is through, without an image if it failed. True if the window has to hear of it: while something still waits
    /// for it, it takes this one too.
    bool finished(uint32_t seq, std::shared_ptr<AVFrame> image, qint64 now);
    /// The newest picture and the last failure, whichever there are, in their order.
    std::map<uint32_t, std::shared_ptr<AVFrame>> take(qint64 now);
    /// For the log at the end of a session: how many pictures were shown, overtaken by a newer one, turned away here, not
    /// decoded and never received, and how long one had to wait at most. Empty without any picture.
    QString summary();
private:
    std::mutex lock;
    std::deque<qint64> since;
    std::pair<uint32_t, std::shared_ptr<AVFrame>> newest;
    qint64 told = 0, slowest = 0, longest = 0;
    uint32_t last = 0, failure = 0, shown = 0, overtaken = 0, rejected = 0, failed = 0, missing = 0;
};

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
    void post(int kind, uint32_t seq, QByteArray data = {});
    const QSize shown;
    Handler handler;
    void *handle = nullptr;
    QSocketNotifier *network = nullptr;
    QThread worker;
    QObject *queue;
    std::unique_ptr<Decoder> decoder;
    Waiting waiting;
    QElapsedTimer clock;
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
    QWidget *bar, *keys;
    class Shade *shade;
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
