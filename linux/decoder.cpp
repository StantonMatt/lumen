#include "decoder.h"

#include <QDir>
#include <QFile>
#include <cstring>

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/macros.h>
}

static AVBufferRef *hardware(AVPixelFormat format)
{
    AVBufferRef *ref = nullptr;
    if (format == AV_PIX_FMT_CUDA) {
        av_hwdevice_ctx_create(&ref, AV_HWDEVICE_TYPE_CUDA, nullptr, nullptr, 0);
        return ref;
    }
    // Render node numbers can change when another driver loads first.
    QDir drm("/sys/class/drm");
    for (const auto &node : drm.entryList({"renderD*"}, QDir::Dirs)) {
        QFile vendor(drm.filePath(node + "/device/vendor"));
        if (vendor.open(QFile::ReadOnly) && vendor.readLine().trimmed() == "0x8086"
            && av_hwdevice_ctx_create(&ref, AV_HWDEVICE_TYPE_VAAPI,
                                      QFile::encodeName("/dev/dri/" + node).constData(), nullptr, 0) == 0)
            break;
    }
    return ref;
}

Decoder::Decoder() : packet(av_packet_alloc()), surface(av_frame_alloc())
{
    for (auto format : {AV_PIX_FMT_VAAPI, AV_PIX_FMT_CUDA})
        if (!device) device = hardware(target = format);
}

void Decoder::start(QSize size, QSize shown)
{
    dimensions = size;
    asked = shown.isEmpty() ? QSize() : shown + QSize(2, 2); // The host rounds to even numbers.
    if (!dimensions.isEmpty() && packet && surface && !open(target) && target == AV_PIX_FMT_VAAPI)
        open(AV_PIX_FMT_CUDA);
}

Decoder::~Decoder()
{
    av_frame_free(&surface);
    av_packet_free(&packet);
    avcodec_free_context(&context);
    av_buffer_unref(&device);
}

bool Decoder::open(AVPixelFormat format)
{
    avcodec_free_context(&context);
    if (format != target) {
        av_buffer_unref(&device);
        device = hardware(target = format);
    }
    const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_HEVC);
    if (!codec || !(context = avcodec_alloc_context3(codec)))
        return false;
    context->hw_device_ctx = device ? av_buffer_ref(device) : nullptr;
    context->thread_count = 1;
    context->flags |= AV_CODEC_FLAG_LOW_DELAY;
    context->err_recognition = AV_EF_BITSTREAM | AV_EF_EXPLODE;
    // Allow padding to whole HEVC coding units before display cropping.
    const auto padded = [](QSize size) { return FFALIGN(int64_t(size.width()), 64) * FFALIGN(int64_t(size.height()), 64); };
    context->max_pixels = qMax(padded(dimensions), asked.isEmpty() ? 0 : padded(asked));
    context->opaque = this;
    context->get_format = [](AVCodecContext *ctx, const AVPixelFormat *formats) {
        auto &decoder = *static_cast<Decoder *>(ctx->opaque);
        if (ctx->sw_pix_fmt != AV_PIX_FMT_YUV420P || !decoder.expects(ctx->width, ctx->height))
            return AV_PIX_FMT_NONE;
        for (; *formats != AV_PIX_FMT_NONE; ++formats)
            if (*formats == decoder.target)
                return *formats;
        decoder.unsupported = true;
        return AV_PIX_FMT_NONE;
    };
    if (context->hw_device_ctx && avcodec_open2(context, codec, nullptr) == 0)
        return true;
    avcodec_free_context(&context);
    return false;
}

std::shared_ptr<AVFrame> Decoder::decode(const uint8_t *data, size_t size)
{
    if (!context || !data || !size || size > (16u << 20) || av_new_packet(packet, int(size)) < 0)
        return nullptr;
    // av_new_packet supplies zero padding beyond the caller's exact buffer.
    std::memcpy(packet->data, data, size);
    unsupported = false;
    auto frame = receive();
    // VAAPI may open successfully even when the driver cannot export NV12.
    if (!frame && unsupported && target == AV_PIX_FMT_VAAPI && lastFormat == AV_PIX_FMT_NONE) {
        av_frame_unref(surface);
        if (open(AV_PIX_FMT_CUDA))
            frame = receive();
    }
    av_packet_unref(packet);
    av_frame_unref(surface);
    if (!frame && context)
        avcodec_flush_buffers(context);
    return frame;
}

std::shared_ptr<AVFrame> Decoder::receive()
{
    if (avcodec_send_packet(context, packet) < 0 || avcodec_receive_frame(context, surface) < 0
        || surface->format != target || surface->decode_error_flags || (surface->flags & AV_FRAME_FLAG_CORRUPT)
        || !expects(surface->width, surface->height))
        return nullptr;

    std::shared_ptr<AVFrame> frame(av_frame_alloc(), [](AVFrame *p) { av_frame_free(&p); });
    if (!frame)
        return nullptr;
    frame->format = AV_PIX_FMT_NV12;
    if (av_hwframe_transfer_data(frame.get(), surface, 0) < 0) {
        unsupported = true;
        return nullptr;
    }
    lastFormat = target;
    return frame;
}
