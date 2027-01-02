#pragma once

#include "parts.h"
#include "vault.h"
#include <QApplication>
#include <QDateTime>
#include <QDeadlineTimer>
#include <QDialog>
#include <QLabel>
#include <QElapsedTimer>
#include <QListWidget>
#include <QLocalServer>
#include <QLocalSocket>
#include <QPointer>
#include <QProcess>
#include <QPushButton>
#include <QScrollBar>
#include <QSettings>
#include <QTimer>

extern "C" {
#include "../mac/Lumen.h"
}

QString hint(int code);
QString deviceId(const QString &token);
QString issue(int code);
Kind kind(const QString &id);
void settle(QDialog *dialog);
bool settled(const QDialog *dialog);
// How bright a landscape was, is going to be, and since when.
struct Glow {
    double from = .4, to = .4;
    qint64 since = 0;
    double at() const { return from + (to - from) * moved(since); }
    bool moving() const { return from != to && now() - since < 200; }
};

// Whether somebody has compared the digits. It only counts while the other device shows them, and starts again after that. News of
// that comes on the network's thread, which only ever closes this. The window opens it again once it shows the newest news.
class Comparison {
public:
    // On the network's thread
    void news() { state = (state / 4 + 1) * 4 + Shut; }
    bool done() const { return state % 4 == Done; }
    // In the window
    void shown(bool asks) { ++seen; if (asks) change(Shut, Open); }
    bool confirm() { return change(Open, Done); }
private:
    enum { Open, Shut, Done };
    bool change(int from, int to) { from += seen * 4; return state.compare_exchange_strong(from, seen * 4 + to); }
    std::atomic_int state = Open; // And four times how much news there has been.
    int seen = 0; // How much of it the window has shown.
};

class Request : public QObject {
public:
    using Handler = std::function<void(int, int, QByteArray)>;
    Request(Pairing device, bool check, Handler callback, Vault *store = nullptr);
    ~Request() override;
    bool cancel() { return !decided.exchange(true); }
    Comparison comparison;
private:
    Handler handler;
    Vault *vault;
    QString token;
    std::atomic_bool decided = false;
    void *handle = nullptr;
    static int32_t receiveEvent(void *, uint32_t, uint32_t, const uint8_t *, size_t);
};

class Approval : public QDialog {
public:
    Approval(QWidget *parent, Vault &vault, const QString &target);
    ~Approval() override;
    void reject() override;
    qint64 remaining() const;
    void count(); // Every second.
    bool pending() const { return request != nullptr; }
private:
    void start();
    void receive(int kind, int code, QByteArray payload);
    void approve();
    void stop();
    void page(QString title, QString detail = {}, QString action = {}, QString scope = {}, bool warning = false);
    Vault &vault;
    const QString token, name;
    QString usual; // What the sentence says when it can ask.
    std::unique_ptr<Request> request;
    QProcess *ssh = nullptr;
    QByteArray proof, confirmed;
    QString digits;
    bool comparing = false, later = false; // Later: the other device can't ask anybody right now.
    bool reload = false, committing = false;
    QDeadlineTimer deadline;
    QTimer choice;
    void pause(), refused();
    void compare();
    void say(const QString &sentence);
    QPointer<QLabel> left; // The time beside the digits.
    QPointer<QLabel> line; // The sentence below the title.
    QPointer<QPushButton> main; // The button that isn't "Cancel"
};

class Home : public QWidget {
public:
    Home();
    ~Home() override;
    int patience = 20000; // How long KDE may take before it's asked again. See load().
    std::function<void(Pairing, bool)> start;
    std::function<void()> cancel, changed; // Changed: somebody has begun or ended controlling this desktop.
    bool visited() const { return !guest.isEmpty(); }
    static void replaceWaiting();
    void listen(std::function<bool()> waits, std::function<void()> leave);
    void open();
    static QString socketPath(); // Of this desktop's own host.
    void finished(int reason = 0);
    void connected(const QSize &size);
    void outcome(QString summary, QDateTime end);
    QDialog *question(QString title, QString message, QString cancel, QString action, const QPixmap &picture);
protected:
    void closeEvent(QCloseEvent *) override;
    void resizeEvent(QResizeEvent *) override;
    void keyPressEvent(QKeyEvent *) override;
    bool eventFilter(QObject *, QEvent *) override;
private:
    struct Status { int code; QDeadlineTimer expiry; };
    void load();
    bool mayAsk() const;
    void remember();
    void refresh();
    void halt();
    void inspect(const Pairing &device);
    void render();
    void activate(QString id);
    void connectTo(QString id, bool takeover = false);
    void pair(const QString &id);
    void menu(const QString &id, QPoint position);
    void forget(const QString &id);
    void select();
    void snapshot(const QString &text, bool more);
    void ask();
    void hear();
    QListWidgetItem *itemOf(QWidget *control) const;
    void letGo();
    void withdraw();
    void tell(const QByteArray &what, std::function<void(QByteArray)> answer);
    void change(const QByteArray &what, const QString &failed);
    void share(bool on);
    void allowed(QPoint position);
    void count();
    Vault vault;
    QSettings settings;
    QMap<QString, Pairing> paired;
    QMap<QString, Status> statuses;
    QMap<QString, int> errors;
    QMap<QString, Request *> checks;
    QList<QString> found;
    QSet<QString> absent, failedForget;
    QTimer timer;
    QListWidget *list;
    QScrollBar *scroller;
    QWidget *banner = nullptr;
    Approval *approval = nullptr;
    QString selected, target;
    QMap<QString, Glow> glow, dusk; // How bright a computer's landscape is, and how much shade lies on it while somebody uses it.
    QPair<QString, qint64> waiting; // Which computer connects, and since when.
    QElapsedTimer begun; // This attempt.
    bool asked = false; // Whether this attempt already asks to take over.
    QString typed;
    QDeadlineTimer typedUntil, still; // Still: the keyboard has just lost its button.
    bool offline = false, locked = false; // Locked: KDE's wallet has said no.
    QElapsedTimer waits; // For the wallet's answer.
    // This desktop, if it can be controlled from other devices. Its host says who is connected.
    QLocalServer next; // Where a new start of Lumen asks.
    QLocalSocket host;
    QByteArray heard;
    QString guest, trouble; // Trouble: what the host here couldn't do.
    QElapsedTimer came; // When the guest has changed.
    bool shared = false; // Whether there is a host.
    bool sharing = true; // Whether it lets anybody in.
    bool older = false, answered = false; // An older host only says who is connected.
    bool known = false; // Whether a device is allowed to control it.
    Glow slide = {1, 1, 0}; // Its switch.
    QTimer gone; // It comes back at once after a change.
    QPointer<QDialog> asking;
};
