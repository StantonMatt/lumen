#include "home.h"
#include <QDir>
#include <QFile>
#include <QHostAddress>
#include <QLabel>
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
    page("Connecting to " + name + "…");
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
        page("Pairing…");
    } else if (kind == 2 || kind == 7) {
        stop();
        if (kind == 2) {
            if (vault.commit(deviceId(token), {token, payload}))
                return accept();
            confirmed = payload;
            code = 9;
        }
        reload = code == 9;
        page(name, issue(code), "Retry", hint(code), true);
    }
}

void Approval::page(QString title, QString detail, QString action, QString scope, bool warning)
{
    while (auto item = layout()->takeAt(0)) {
        item->widget()->hide();
        item->widget()->deleteLater();
        delete item;
    }
    auto label = [&](QString text, int size, bool red = false) {
        auto l = new QLabel(text);
        l->setTextFormat(Qt::PlainText);
        l->setAlignment(Qt::AlignCenter);
        l->setWordWrap(true);
        if (size < 16 && !red && !comparing) l->setForegroundRole(QPalette::PlaceholderText);
        l->setStyleSheet(QString("font-size:%1px;%2%3").arg(size)
             .arg(size == 16 ? "font-weight:600;" : "", red ? "color:#c53b42;" : ""));
        layout()->addWidget(l);
        return l;
    };
    label({}, 13)->setPixmap(monitor(QSettings().value(deviceId(token) + "/phone").toBool()));
    QString wrapped = name;
    for (auto i = name.size() - 18; i > 0; i -= 18) wrapped.insert(i, QChar(0x200b));
    label(title.replace(name, wrapped), 16);
    if (!detail.isEmpty())
        label(detail, comparing ? 30 : 13, warning && proof.isEmpty());
    if (!scope.isEmpty())
        label(scope, 13, warning && !proof.isEmpty());
    if (!committing) {
        auto buttons = new QWidget;
        auto row = new QHBoxLayout(buttons);
        row->setContentsMargins(0, 5, 0, 0);
        row->addStretch();
        auto cancel = button("Cancel");
        connect(cancel, &QPushButton::clicked, this, &Approval::reject);
        row->addWidget(cancel);
        if (!action.isEmpty()) {
            auto act = button(action);
            if (comparing) {
                connect(act, &QPushButton::clicked, request.get(), [this, detail] {
                    if (!comparing) return;
                    request->compared = true;
                    page("Pair with " + name, detail, {}, "Waiting for approval on " + name + "…");
                });
            } else {
                connect(act, &QPushButton::clicked, this, proof.isEmpty() ? &Approval::start : &Approval::approve);
            }
            row->addWidget(act);
        }
        row->addStretch();
        layout()->addWidget(buttons);
    }
    // Hidden pages have no height until Qt delivers the next show event.
    for (int i = 0; i < layout()->count(); ++i) layout()->itemAt(i)->widget()->show();
    layout()->invalidate();
    setFixedHeight(qMax(192, layout()->totalHeightForWidth(width())));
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
    if (proof.size() != 32 || ssh || deviceId(token).isEmpty())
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
