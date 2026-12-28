#include "home.h"
#include <QDir>
#include <QFile>
#include <QHostAddress>
#include <QLabel>
#include <QPainter>
#include <QPushButton>
#include <QRegularExpression>
#include <QVBoxLayout>

QString deviceId(const QString &token)
{
    const auto parts = token.split('/');
    static const QRegularExpression name(R"(\A[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\z)");
    static const QRegularExpression id(R"(\A[A-Za-z0-9]{1,96}\z)");
    if (parts.size() != 3 || !name.match(parts[0]).hasMatch() || !id.match(parts[1]).hasMatch())
        return {};
    QHostAddress ip(parts[2]);
    if (ip.toString() != parts[2] || !(ip.isInSubnet(QHostAddress("100.64.0.0"), 10)
                                      || ip.isInSubnet(QHostAddress("fd7a:115c:a1e0::"), 48)))
        return {};
    return parts[1];
}

Request::Request(Pairing device, bool check, Handler callback, Vault *store)
    : handler(std::move(callback)), vault(store), token(device.token)
{
    auto begin = check ? lumen_check : lumen_start;
    handle = begin(token.toUtf8(), reinterpret_cast<const uint8_t *>(device.credentials.constData()),
                   device.credentials.size(), receiveEvent, this);
    if (!handle)
        receiveEvent(this, 7, 2, nullptr, 0);
}

Request::~Request()
{
    if (handle)
        lumen_stop(handle);
}

int32_t Request::receiveEvent(void *context, uint32_t kind, uint32_t seq, const uint8_t *bytes, size_t size)
{
    auto *self = static_cast<Request *>(context);
    QByteArray data(reinterpret_cast<const char *>(bytes), qsizetype(size));
    if (kind == 16) return self->compared.load();
    if (kind == 11) {
        // The worker must win against Cancel and stage a separate copy before authorizing the host.
        if (!self->vault || self->decided.exchange(true))
            return -1;
        if (!self->vault->stage(deviceId(self->token), {self->token, data}))
            return 9;
        data.clear();
    }
    QMetaObject::invokeMethod(self, [fn = self->handler, kind, seq, data] {
        fn(kind, seq, data);
    }, Qt::QueuedConnection);
    return 0;
}

// This desktop, a lock and the other device.
static QPixmap link(Kind other)
{
    QPixmap image(540, 99);
    image.setDevicePixelRatio(3);
    image.fill(Qt::transparent);
    QPainter p(&image);
    p.setRenderHint(QPainter::Antialiasing);
    p.drawPixmap(0, 0, monitor(Kind::Desktop, Look::Lit, true));
    p.drawPixmap(136, 0, monitor(other));
    const QColor grey("#8a949c");
    p.setPen(Qt::NoPen);
    p.setBrush(grey);
    for (int x : {59, 66, 73, 107, 114, 121}) p.drawEllipse(QPointF(x, 15), 1.2, 1.2);
    p.drawRoundedRect(QRectF(84, 13, 12, 9), 2, 2);
    p.setBrush(Qt::NoBrush);
    p.setPen(QPen(grey, 1.8));
    p.drawArc(QRectF(86.5, 7, 7, 9), 0, 180 * 16);
    p.drawLine(QPointF(86.5, 11.5), QPointF(86.5, 13));
    p.drawLine(QPointF(93.5, 11.5), QPointF(93.5, 13));
    return image;
}

Approval::Approval(QWidget *parent, Vault &store, const QString &target)
    : QDialog(parent), vault(store), token(target), name(target.section('/', 0, 0))
{
    setWindowTitle("Lumen");
    setWindowModality(Qt::WindowModal);
    setFixedWidth(484);
    auto box = new QVBoxLayout(this);
    box->setContentsMargins(16, 15, 16, 12);
    box->setSpacing(5);
    choice.setSingleShot(true);
    choice.setTimerType(Qt::PreciseTimer);
    start();
}

Approval::~Approval() { stop(); }

void Approval::stop()
{
    committing = comparing = false;
    choice.stop();
    choice.disconnect();
    proof.clear();
    if (auto child = std::exchange(ssh, nullptr)) {
        child->disconnect(this);
        child->kill();
        child->deleteLater();
    }
    request.reset();
    deadline = QDeadlineTimer();
}

void Approval::reject()
{
    if (!request || request->cancel())
        QDialog::reject();
}

qint64 Approval::remaining() const { return (deadline.remainingTime() + 999) / 1000; }
void Approval::count() { if (left) left->setText(clockTime(remaining())); }

void Approval::start()
{
    if (reload) {
        QList<Pairing> devices;
        if (!vault.load(devices)) return;
        reload = false;
        if (!confirmed.isEmpty()) {
            const QString id = deviceId(token);
            if (vault.stage(id, {token, confirmed}) && vault.commit(id, {token, confirmed}))
                return accept();
            reload = true;
            return;
        }
    }
    page("Pair with " + name, "Connecting…");
    request = std::make_unique<Request>(Pairing{token, {}}, false,
        [this](int kind, int code, QByteArray bytes) { receive(kind, code, bytes); }, &vault);
}

void Approval::receive(int kind, int code, QByteArray payload)
{
    if (kind == 1) {
        deadline = QDeadlineTimer(120000);
        if (payload.size() == 6) {
            comparing = true;
            auto digits = QString::fromLatin1(payload).insert(3, ' ');
            return page("Pair with " + name, digits, "Codes match", "Confirm only if all six digits match on " + name + ".");
        }
        page("Approve on " + name, "Click Allow for control, audio and clipboard access.");
        if (payload.size() == 32) {
            connect(&choice, &QTimer::timeout, this, [this, payload, code] {
                proof = payload;
                page("Approve pairing with " + name,
                     "Click Allow on the desktop or use this device’s SSH access.", "Approve from This Device",
                     code ? "This device will replace the paired device and gain\ncontrol, audio and clipboard access."
                          : "This device can view and control the desktop,\nhear audio and sync clipboard text.", code);
            });
            choice.start(3000);
        }
    } else if (kind == 11) {
        choice.stop();
        proof.clear();
        committing = true;
        comparing = false;
        page("Pair with " + name, "Saving…");
    } else if (kind == 2 || kind == 7) {
        stop();
        if (kind == 2) {
            if (vault.commit(deviceId(token), {token, payload}))
                return accept();
            confirmed = payload;
            code = 9;
        }
        reload = code == 9;
        page("Pair with " + name, issue(code), "Retry", hint(code), true);
    }
}

// Every step in the same frame: devices, title, sentence, then the digits or what the device may do, then two buttons.
// Only the words change. A step that offers nothing to confirm yet shows the button that will come, still grey.
void Approval::page(QString title, QString detail, QString action, QString scope, bool warning)
{
    while (auto item = layout()->takeAt(0)) {
        item->widget()->hide();
        item->widget()->deleteLater();
        delete item;
    }
    // All of it, whatever the name: broken at its hyphens, inside a part only if that is too long for a line, and smaller until it fits.
    auto parts = name.split('-');
    for (auto &part : parts)
        if (part.size() > 28) for (auto i = part.size() - 18; i > 0; i -= 18) part.insert(i, QChar(0x200b));
    const QString wrapped = parts.join("-\u200b"); // Before a digit Qt doesn't break by itself.
    auto label = [&](QString text, int size, int height, bool red = false) {
        auto l = new QLabel(text.replace(name, wrapped));
        l->setTextFormat(Qt::PlainText);
        l->setAlignment(Qt::AlignCenter);
        l->setWordWrap(true);
        l->setFixedHeight(height);
        if (size < 16 && !red && !comparing) l->setForegroundRole(QPalette::PlaceholderText);
        const auto style = QString("font-size:%1px;%2%3").arg("%1", size < 16 ? "" : "font-weight:600;", red ? "color:#c53b42;" : "");
        layout()->addWidget(l);
        l->ensurePolished();
        do l->setStyleSheet(style.arg(size));
        while (l->heightForWidth(width() - 32) > height && --size > 9);
        return l;
    };
    label({}, 13, 44)->setPixmap(link(kind(deviceId(token))));
    label(title, 16, 46);
    label(comparing ? scope : detail, 13, 40, warning && proof.isEmpty());
    auto digits = label(comparing ? detail : scope, comparing ? 36 : 13, 52, warning && !proof.isEmpty());
    if (comparing) { // The time left stands with them.
        auto beside = new QHBoxLayout(digits);
        left = new QLabel(clockTime(remaining()));
        left->setToolTip("Time left");
        left->setAccessibleName("Time left");
        left->setForegroundRole(QPalette::PlaceholderText);
        left->setStyleSheet("font-size:13px;font-weight:400");
        beside->addWidget(left, 0, Qt::AlignRight | Qt::AlignVCenter);
    }
    auto buttons = new QWidget;
    auto row = new QHBoxLayout(buttons);
    row->setContentsMargins(0, 8, 0, 0);
    auto cancel = button("Cancel");
    cancel->setEnabled(!committing);
    connect(cancel, &QPushButton::clicked, this, &Approval::reject);
    auto act = button(!action.isEmpty() ? action : title.startsWith("Pair") ? "Codes match" : "Approve from This Device");
    act->setEnabled(!action.isEmpty());
    if (comparing) {
        // The main button by its colour only. Return must not confirm.
        if (!action.isEmpty()) act->setStyleSheet("QPushButton{background:#1976b8;border-color:#21699b;color:white} QPushButton:hover{background:#135d94}");
        connect(act, &QPushButton::clicked, request.get(), [this, detail] {
            if (!comparing || !settled(this)) return;
            request->compared = true;
            page("Pair with " + name, detail, {}, "Waiting for approval on " + name + "…");
        });
    } else {
        connect(act, &QPushButton::clicked, this, proof.isEmpty() ? &Approval::start : &Approval::approve);
    }
    row->addStretch();
    for (auto b : {cancel, act}) {
        b->setFixedWidth(190);
        row->addWidget(b);
    }
    row->addStretch();
    layout()->addWidget(buttons);
    settle(this);
    // Hidden pages have no height until Qt delivers the next show event.
    for (int i = 0; i < layout()->count(); ++i) layout()->itemAt(i)->widget()->show();
    layout()->invalidate();
    setFixedHeight(layout()->totalHeightForWidth(width()));
}

// Read only literal key paths for this exact device. Never execute SSH config directives.
static QStringList arguments(const QString &token)
{
    const QString ip = token.section('/', 2), name = token.section('/', 0, 0);
    QStringList args{"-F", "none", "-T", "-x", "-a", "-oBatchMode=yes", "-oConnectTimeout=5",
        "-oStrictHostKeyChecking=yes", "-oUpdateHostKeys=no", "-oClearAllForwardings=yes",
        "-oIdentityAgent=none", "-oIdentitiesOnly=yes", "-oPreferredAuthentications=publickey",
        "-oPubkeyAcceptedAlgorithms=-sk-*"};
    QFile config(QDir::home().filePath(".ssh/config"));
    bool selected = false;
    if (config.open(QFile::ReadOnly)) {
        while (!config.atEnd()) {
            auto words = QString::fromUtf8(config.readLine()).section('#', 0, 0).simplified().split(' ');
            const auto key = words.takeFirst().toLower();
            if (key == "host")
                selected = words.contains(name) || words.contains(ip);
            if (key == "match" || key == "include")
                selected = false;
            if (key == "identityfile" && selected && words.size() == 1 && words[0].startsWith("~/.ssh/")
                && !words[0].contains('%') && !words[0].contains('$'))
                args << "-i" << words[0];
        }
    }
    return args << "--" << ip << R"(exec "$HOME/.local/bin/lumen" pair --approve)";
}

void Approval::approve()
{
    if (proof.size() != 32 || ssh || deviceId(token).isEmpty() || !settled(this))
        return;
    page("Approving on " + name + "…", "Using this device’s existing SSH access.");
    ssh = new QProcess(this);
    QProcessEnvironment env;
    env.insert("SSH_ASKPASS_REQUIRE", "never");
    env.insert("LC_ALL", "C");
    ssh->setProcessEnvironment(env);
    ssh->setStandardOutputFile(QProcess::nullDevice());
    auto done = [this, child = ssh] {
        if (ssh != child)
            return;
        ssh = nullptr;
        child->deleteLater();
        if (proof.isEmpty())
            return;
        // Only the authenticated pairing callback can report success.
        if (child->readAllStandardError().contains("Host key verification failed"))
            page("Can’t verify " + name + " over SSH", "You can still approve on the desktop.");
        else
            page("Remote approval unavailable", "Click Allow on the desktop or run lumen pair there.", "Try Again");
    };
    connect(ssh, &QProcess::finished, this, done);
    connect(ssh, &QProcess::errorOccurred, this, [done](auto error) {
        if (error == QProcess::FailedToStart) done();
    });
    ssh->start("/usr/bin/ssh", arguments(token));
    if (!ssh) return;
    ssh->write(proof);
    ssh->closeWriteChannel();
    QTimer::singleShot(12000, ssh, &QProcess::kill);
}
