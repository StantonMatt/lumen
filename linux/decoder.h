#pragma once

#include <QSize>
#include <cstddef>
#include <cstdint>
#include <memory>

extern "C" {
#include <libavutil/frame.h>
}

struct AVCodecContext;
struct AVPacket;

class Decoder {
public:
    // Opens the hardware, which can take longer than the whole connection.
    Decoder();
    ~Decoder();
    void start(QSize dimensions);
    Decoder(const Decoder &) = delete;
    Decoder &operator=(const Decoder &) = delete;

    // One low-delay Annex B access unit in, one owned NV12 frame out.
    std::shared_ptr<AVFrame> decode(const uint8_t *data, size_t size);
    AVPixelFormat hardwareFormat() const { return lastFormat; }

private:
    bool open(AVPixelFormat format);
    std::shared_ptr<AVFrame> receive();
    // A phone may be turned while it's streamed.
    bool expects(int width, int height) const
    {
        return dimensions == QSize(width, height) || dimensions == QSize(height, width);
    }

    QSize dimensions;
    AVBufferRef *device = nullptr;
    AVCodecContext *context = nullptr;
    AVPacket *packet;
    AVFrame *surface;
    bool unsupported = false;
    AVPixelFormat target = AV_PIX_FMT_NONE;
    AVPixelFormat lastFormat = AV_PIX_FMT_NONE;
};
