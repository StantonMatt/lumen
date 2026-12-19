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
    explicit Decoder(QSize dimensions);
    ~Decoder();
    Decoder(const Decoder &) = delete;
    Decoder &operator=(const Decoder &) = delete;

    // One low-delay Annex B access unit in, one owned NV12 frame out.
    std::shared_ptr<AVFrame> decode(const uint8_t *data, size_t size);
    AVPixelFormat hardwareFormat() const { return lastFormat; }

private:
    bool open(AVPixelFormat format);
    std::shared_ptr<AVFrame> receive();

    QSize dimensions;
    AVCodecContext *context = nullptr;
    AVPacket *packet;
    AVFrame *surface;
    bool unsupported = false;
    AVPixelFormat target = AV_PIX_FMT_NONE;
    AVPixelFormat lastFormat = AV_PIX_FMT_NONE;
};
