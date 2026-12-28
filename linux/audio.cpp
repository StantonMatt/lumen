#include "audio.h"

extern "C" {
#include "../mac/Lumen.h"
}

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

#include <algorithm>
#include <utility>

Audio::Audio(void *session, std::function<void()> unavailable)
    : session(session), unavailable(std::move(unavailable)) {
    pw_init(nullptr, nullptr);
    if (!start())
        fail();
}

bool Audio::start() {
    loop = pw_thread_loop_new("Lumen", nullptr);
    if (!loop)
        return false;

    static const auto events = [] {
        pw_stream_events e{};
        e.version = PW_VERSION_STREAM_EVENTS;
        e.state_changed = [](void *data, pw_stream_state, pw_stream_state state, const char *) {
            if (state == PW_STREAM_STATE_ERROR || state == PW_STREAM_STATE_UNCONNECTED)
                static_cast<Audio *>(data)->fail();
        };
        e.process = [](void *data) { static_cast<Audio *>(data)->process(); };
        return e;
    }();
    // PipeWire's usual 1024 frames wait twice, in the playout's delay and in the output.
    auto *props = pw_properties_new(PW_KEY_MEDIA_TYPE, "Audio", PW_KEY_MEDIA_CATEGORY, "Playback",
                                    PW_KEY_MEDIA_ROLE, "Movie", PW_KEY_NODE_LATENCY, "512/48000", nullptr);
    stream = pw_stream_new_simple(pw_thread_loop_get_loop(loop), "Lumen", props, &events, this);
    if (!stream)
        return false;

    // PipeWire can supply both planes directly to the renderer.
    spa_audio_info_raw format{SPA_AUDIO_FORMAT_F32P, 0, 48000, 2, {SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR}};
    alignas(8) uint8_t storage[1024];
    auto builder = SPA_POD_BUILDER_INIT(storage, sizeof(storage));
    const auto *param = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &format);
    constexpr auto flags = pw_stream_flags(PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS |
                                           PW_STREAM_FLAG_RT_PROCESS);
    return pw_stream_connect(stream, PW_DIRECTION_OUTPUT, PW_ID_ANY, flags, &param, 1) >= 0 &&
           pw_thread_loop_start(loop) >= 0;
}

Audio::~Audio() {
    if (loop)
        pw_thread_loop_stop(loop);
    unavailable = {};
    if (stream)
        pw_stream_destroy(stream);
    if (loop)
        pw_thread_loop_destroy(loop);
    pw_deinit();
}

void Audio::fail() {
    if (unavailable)
        std::exchange(unavailable, {})();
}

void Audio::process() {
    auto *buffer = pw_stream_dequeue_buffer(stream);
    if (!buffer)
        return;

    auto *planes = buffer->buffer->datas;
    uint32_t frames = 0;
    if (buffer->buffer->n_datas == 2 && planes[0].data && planes[1].data) {
        frames = std::min(planes[0].maxsize, planes[1].maxsize) / sizeof(float);
        frames = std::min<uint64_t>(frames, buffer->requested ? buffer->requested : 1024);
        lumen_audio(session, frames, static_cast<float *>(planes[0].data), static_cast<float *>(planes[1].data));
    }
    for (uint32_t i = 0; i < buffer->buffer->n_datas; ++i) {
        planes[i].chunk->offset = 0;
        planes[i].chunk->stride = sizeof(float);
        planes[i].chunk->size = frames * sizeof(float);
    }
    buffer->size = frames;
    pw_stream_queue_buffer(stream, buffer);
}
