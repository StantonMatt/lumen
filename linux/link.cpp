#include "stream.h"
#include <linux/rtnetlink.h>
#include <sys/socket.h>
#include <unistd.h>

Link::Link(const Pairing &device, bool takeover, QSize shown, Handler callback)
    : shown(shown), handler(std::move(callback)), queue(new QObject)
{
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
    audio.reset();
    if (handle) lumen_stop(handle);
    worker.quit();
    worker.wait();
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

void Link::post(int kind, uint32_t seq, QByteArray data, std::shared_ptr<AVFrame> image)
{
    QMetaObject::invokeMethod(this, [this, fn = handler, kind, seq, data, image] {
        if (ended && kind != 7) return;
        if (kind == 3) delete std::exchange(network, nullptr);
        if (kind == 4) {
            --inFlight;
            send(8, int(seq), !image);
        }
        fn(kind, seq, data, image);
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
        // Bound queued access units and decoded images together. A rejected unit requests a fresh IDR.
        if (link->inFlight >= 3) return -1;
        ++link->inFlight;
        QMetaObject::invokeMethod(link->queue, [link, seq, data = QByteArray(reinterpret_cast<const char *>(bytes), count)] {
            auto image = link->decoder->decode(reinterpret_cast<const uint8_t *>(data.constData()), data.size());
            link->post(4, seq, {}, std::move(image));
        });
        return 0;
    } else if (kind == 7) {
        link->ended = true;
    }
    link->post(kind, seq, QByteArray(reinterpret_cast<const char *>(bytes), count));
    return 0;
}
