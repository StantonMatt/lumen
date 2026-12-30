#include "stream.h"
#include <linux/rtnetlink.h>
#include <sys/socket.h>
#include <unistd.h>

bool Waiting::admits(uint32_t seq, qint64 now)
{
    std::lock_guard held(lock);
    missing += seq - std::exchange(last, seq) - 1;
    if (since.size() >= 8 && (since.size() >= 64 || now - since.front() > 300)) return ++rejected, false;
    since.push_back(now);
    return true;
}

bool Waiting::finished(uint32_t seq, std::shared_ptr<AVFrame> image, qint64 now)
{
    std::lock_guard held(lock);
    slowest = qMax(slowest, now - since.front());
    since.pop_front();
    const bool first = !newest.second && !failure;
    if (first) told = now;
    if (!image) ++failed, failure = seq;
    else if (std::exchange(newest, {seq, std::move(image)}).second) ++overtaken;
    return first;
}

std::map<uint32_t, std::shared_ptr<AVFrame>> Waiting::take(qint64 now)
{
    std::lock_guard held(lock);
    longest = qMax(longest, now - told);
    std::map<uint32_t, std::shared_ptr<AVFrame>> all;
    if (failure) all[std::exchange(failure, 0)] = {};
    if (newest.second) ++shown, all.insert(std::exchange(newest, {}));
    return all;
}

QString Waiting::summary()
{
    std::lock_guard held(lock);
    if (!last) return {};
    return QString("shown=%1 overtaken=%2 rejected=%3 failed=%4 missing=%5 decoder_ms_max=%6 window_ms_max=%7")
        .arg(shown).arg(overtaken).arg(rejected).arg(failed).arg(missing).arg(slowest).arg(longest);
}

Link::Link(const Pairing &device, bool takeover, QSize shown, Handler callback)
    : shown(shown), handler(std::move(callback)), queue(new QObject)
{
    clock.start();
    queue->moveToThread(&worker);
    connect(&worker, &QThread::finished, queue, &QObject::deleteLater);
    worker.start();
    QMetaObject::invokeMethod(queue, [this] { decoder = std::make_unique<Decoder>(); });
    if (takeover) {
        int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, NETLINK_ROUTE);
        sockaddr_nl addr{};
        addr.nl_family = AF_NETLINK;
        addr.nl_groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR | RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE;
        if (fd < 0 || bind(fd, reinterpret_cast<sockaddr *>(&addr), sizeof(addr))) {
            if (fd >= 0) close(fd);
            post(7, 1);
            return;
        }
        network = new QSocketNotifier(fd, QSocketNotifier::Read, this);
        connect(network, &QObject::destroyed, [fd] { close(fd); });
        connect(network, &QSocketNotifier::activated, this, [this] {
            network->setEnabled(false);
            ended = true;
            post(7, 0);
        });
    }
    auto begin = takeover ? lumen_offer : lumen_start;
    if (!device.credentials.isEmpty())
        handle = begin(device.token.toUtf8(), reinterpret_cast<const uint8_t *>(device.credentials.constData()),
                       device.credentials.size(), receive, this);
    if (!handle) post(7, 2);
    else if (!shown.isEmpty()) lumen_send(handle, 14, shown.width(), shown.height(), 0, nullptr, 0);
}

Link::~Link()
{
    ended = true; // Nothing that still waits for the decoder is needed.
    audio.reset();
    if (handle) lumen_stop(handle);
    worker.quit();
    worker.wait();
    if (const auto summary = waiting.summary(); !summary.isEmpty())
        qInfo().noquote() << QString("Video at the viewer: seconds=%1 %2").arg(clock.elapsed() / 1000).arg(summary);
}

bool Link::send(int kind, int a, int b, int c, const QByteArray &data)
{
    if (kind == 10) {
        char byte;
        if (!network || recv(network->socket(), &byte, 1, MSG_PEEK) >= 0 || errno != EAGAIN) return false;
    }
    return !ended && handle && lumen_send(handle, kind, a, b, c,
        reinterpret_cast<const uint8_t *>(data.constData()), data.size()) == 0;
}

void Link::sound()
{
    audio = std::make_unique<Audio>(handle, [this] { post(8, 1); });
}

void Link::post(int kind, uint32_t seq, QByteArray data)
{
    QMetaObject::invokeMethod(this, [this, fn = handler, kind, seq, data] {
        if (ended && kind != 7) return;
        if (kind == 3) delete std::exchange(network, nullptr);
        if (kind != 4) return fn(kind, seq, data, {});
        for (const auto &[id, image] : waiting.take(clock.elapsed())) {
            send(8, int(id), !image);
            fn(4, id, {}, image);
        }
    }, Qt::QueuedConnection);
}

int32_t Link::receive(void *context, uint32_t kind, uint32_t seq, const uint8_t *bytes, size_t count)
{
    auto link = static_cast<Link *>(context);
    if (kind == 3) {
        QMetaObject::invokeMethod(link->queue, [link, seq] {
            link->decoder->start(QSize(seq >> 16, seq & 65535), link->shown);
        });
    } else if (kind == 4) {
        // A rejected unit requests a fresh IDR.
        if (!link->waiting.admits(seq, link->clock.elapsed())) return -1;
        QMetaObject::invokeMethod(link->queue, [link, seq, data = QByteArray(reinterpret_cast<const char *>(bytes), count)] {
            if (link->ended) return;
            auto image = link->decoder->decode(reinterpret_cast<const uint8_t *>(data.constData()), data.size());
            if (link->waiting.finished(seq, std::move(image), link->clock.elapsed())) link->post(4, seq);
        });
        return 0;
    } else if (kind == 7) {
        link->ended = true;
    }
    link->post(kind, seq, QByteArray(reinterpret_cast<const char *>(bytes), count));
    return 0;
}
