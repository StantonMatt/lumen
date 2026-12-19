// Replay only the benchmark's synthetic HEVC, in a separate virtual KWin session.
// Use compositor presentation feedback. Qt swap completion is earlier than presentation.
#include "decoder.h"
#include "screen.h"
#include "presentation-time-client-protocol.h"
#include <QApplication>
#include <QOpenGLFunctions>
#include <QThread>
#include <QTimer>
#include <QWindow>
#include <qpa/qplatformnativeinterface.h>
#include <arpa/inet.h>
#include <deque>
#include <wayland-client.h>
#include <libavutil/hwcontext.h>

static wp_presentation *clockSource;
static bool monotonic;
static bool nvidia;

// Select a decoder only in this benchmark. Keep the viewer automatic.
extern "C" int __real_av_hwdevice_ctx_create(AVBufferRef **, AVHWDeviceType, const char *, AVDictionary *, int);
extern "C" int __wrap_av_hwdevice_ctx_create(AVBufferRef **out, AVHWDeviceType type, const char *path,
                                               AVDictionary *options, int flags)
{
    if (nvidia != (type == AV_HWDEVICE_TYPE_CUDA)) return AVERROR(ENODEV);
    return __real_av_hwdevice_ctx_create(out, type, path, options, flags);
}

static int64_t now()
{
    timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

struct Result {
    uint32_t id;
    int64_t arrival, submitted, decoded, shown = 0;
    static void watch(wl_surface *surface, Result *result)
    {
        static const wp_presentation_feedback_listener listener = {
            [](void *, struct wp_presentation_feedback *, wl_output *) {},
            [](void *data, struct wp_presentation_feedback *feedback, uint32_t high, uint32_t low,
               uint32_t ns, uint32_t, uint32_t, uint32_t, uint32_t) {
                static_cast<Result *>(data)->shown = ((int64_t(high) << 32) | low) * 1000000000 + ns;
                wp_presentation_feedback_destroy(feedback);
            },
            [](void *data, struct wp_presentation_feedback *feedback) {
                static_cast<Result *>(data)->shown = 0;
                wp_presentation_feedback_destroy(feedback);
            }
        };
        result->shown = -1;
        auto feedback = wp_presentation_feedback(clockSource, surface);
        wp_presentation_feedback_add_listener(feedback, &listener, result);
    }
};

int main(int argc, char **argv)
{
    if (argc != 3 || (strcmp(argv[1], "intel") && strcmp(argv[1], "nvidia"))
        || qgetenv("WAYLAND_DISPLAY") != "lumen-benchmark") return 2;
    nvidia = !strcmp(argv[1], "nvidia");
    auto input = fopen(argv[2], "rb");
    if (!input) return 1;
    QApplication app(argc, argv);
    Screen screen;
    screen.setWindowFlag(Qt::FramelessWindowHint);
    screen.resize(2560, 1440);
    screen.showFullScreen();
    auto native = app.platformNativeInterface();
    auto display = static_cast<wl_display *>(native->nativeResourceForIntegration("display"));
    if (!display) return 1;
    auto registry = wl_display_get_registry(display);
    static const wl_registry_listener bind = {
        [](void *, wl_registry *registry, uint32_t name, const char *iface, uint32_t) {
            if (strcmp(iface, "wp_presentation")) return;
            clockSource = static_cast<wp_presentation *>(wl_registry_bind(registry, name, &wp_presentation_interface, 1));
            static const wp_presentation_listener clock = {
                [](void *, wp_presentation *, uint32_t id) { monotonic = id == CLOCK_MONOTONIC; }
            };
            wp_presentation_add_listener(clockSource, &clock, nullptr);
        },
        [](void *, wl_registry *, uint32_t) {}
    };
    wl_registry_add_listener(registry, &bind, nullptr);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 || !monotonic) return 1;
    wl_registry_destroy(registry);

    std::deque<Result> rows;
    screen.failed = [] { qFatal("Display failed"); };
    screen.painted = [&] {
        static bool first = true;
        if (first) {
            auto gl = QOpenGLContext::currentContext()->functions();
            fprintf(stderr, "Qt renderer: %s\n", gl->glGetString(GL_RENDERER));
            first = false;
        }
        auto surface = static_cast<wl_surface *>(native->nativeResourceForWindow("surface", screen.windowHandle()));
        if (!surface) qFatal("Missing Wayland surface");
        Result::watch(surface, &rows.back());
    };
    int64_t offset = 0;
    std::unique_ptr<QThread> worker(QThread::create([&] {
        Decoder decoder({2560, 1440});
        for (;;) {
            int64_t arrival;
            uint32_t header[2];
            auto n = fread(&arrival, 1, sizeof(arrival), input);
            if (!n && feof(input)) break;
            if (n != sizeof(arrival) || fread(header, sizeof(header), 1, input) != 1)
                qFatal("Incomplete frame header");
            const auto length = ntohl(header[0]);
            if (!length || length > (16U << 20)) qFatal("Invalid access unit");
            QByteArray bytes(length, Qt::Uninitialized);
            if (fread(bytes.data(), 1, length, input) != length) qFatal("Incomplete frame");
            if (!offset) offset = now() + 500000000 - arrival;
            auto at = arrival + offset;
            timespec ts{at / 1000000000, at % 1000000000};
            while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, nullptr) == EINTR) {}
            const auto start = now();
            auto frame = decoder.decode(reinterpret_cast<const uint8_t *>(bytes.constData()), length);
            if (!frame) qFatal("Hardware decode failed");
            Result row{ntohl(header[1]), arrival, start, now()};
            QMetaObject::invokeMethod(&screen, [&, frame, row] {
                rows.push_back(row);
                screen.present(frame);
            });
        }
    }));
    QObject::connect(worker.get(), &QThread::finished, &app, [&] { QTimer::singleShot(500, &app, &QApplication::quit); });
    worker->start();
    app.exec();
    worker->wait();
    fclose(input);
    wp_presentation_destroy(clockSource);
    puts("frame_num,rx_done_ns,submitted_ns,decode_done_ns,presented_ns");
    int shown = 0;
    for (auto &r : rows) {
        if (r.shown < 0 || (r.shown && r.shown < r.decoded)) return 1;
        if (r.shown) ++shown;
        printf("%u,%ld,%ld,%ld,%ld\n", r.id, r.arrival, r.submitted - offset, r.decoded - offset,
               r.shown ? r.shown - offset : 0);
    }
    return shown < 2;
}
