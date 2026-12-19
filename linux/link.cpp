#include "stream.h"

Link::Link(const Pairing &device, Handler callback) : handler(std::move(callback)), queue(new QObject)
{
    queue->moveToThread(&worker);
    connect(&worker, &QThread::finished, queue, &QObject::deleteLater);
    worker.start();
    if (!device.credentials.isEmpty())
        handle = lumen_start(device.token.toUtf8(), reinterpret_cast<const uint8_t *>(device.credentials.constData()),
                             device.credentials.size(), receive, this);
    if (!handle) post(7, 2);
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
            link->decoder = std::make_unique<Decoder>(QSize(seq >> 16, seq & 65535));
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
