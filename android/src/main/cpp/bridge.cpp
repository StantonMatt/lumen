#include "LumenAndroid.h"
#include "faces.h"
#include <aaudio/AAudio.h>
#include <jni.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <algorithm>
#include <atomic>
#include <iterator>
#include <memory>
#include <mutex>

namespace {
struct Session {
    JavaVM* vm;
    jobject callbacks;
    jmethodID bind, event, connected;
    void* core;
    std::mutex dispatch;
    pthread_t monitor;
    bool monitorStarted;
    std::atomic<bool> stopping{false}, failed{false}, quiet{false};
    std::atomic<uint64_t> timing{0};
    float left[1024], right[1024];
};

// Keep each native worker attached until exit, without detaching Java-owned threads.
JNIEnv* attached(JavaVM* vm) {
    struct Worker {
        JavaVM* owner = nullptr;
        ~Worker() { if (owner) owner->DetachCurrentThread(); }
    };
    thread_local Worker worker;
    JNIEnv* env = nullptr;
    if (vm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6) == JNI_EDETACHED) {
        if (vm->AttachCurrentThread(&env, nullptr) != JNI_OK) return nullptr;
        worker.owner = vm;
    }
    return env;
}

int checked(JNIEnv* env, jint result) {
    if (!env->ExceptionCheck()) return result;
    env->ExceptionClear();
    return 9;
}

int bindSocket(void* context, int fd, int protocol) {
    auto* s = static_cast<Session*>(context);
    auto* env = attached(s->vm);
    if (!env) return -1;
    std::lock_guard guard(s->dispatch);
    return checked(env, env->CallIntMethod(s->callbacks, s->bind, fd, protocol));
}

int event(void* context, uint32_t kind, uint32_t seq, const uint8_t* data, size_t length) {
    auto* s = static_cast<Session*>(context);
    auto* env = attached(s->vm);
    if (!env || length > INT32_MAX) return 9;
    std::lock_guard guard(s->dispatch);
    jbyteArray bytes = env->NewByteArray(length);
    if (!bytes) return checked(env, 9);
    if (length) env->SetByteArrayRegion(bytes, 0, length, reinterpret_cast<const jbyte*>(data));
    int result = env->ExceptionCheck() ? 9 :
        env->CallIntMethod(s->callbacks, s->event, jint(kind), jint(seq), bytes);
    env->DeleteLocalRef(bytes);
    return checked(env, result);
}

void connected(void* context, const void* media, const uint8_t* node, size_t length) {
    auto* s = static_cast<Session*>(context);
    auto* env = attached(s->vm);
    jbyteArray name = env ? env->NewByteArray(length) : nullptr;
    if (!name) {
        if (env) checked(env, 0);
        return lumen_media_release(media);
    }
    env->SetByteArrayRegion(name, 0, length, reinterpret_cast<const jbyte*>(node));
    std::lock_guard guard(s->dispatch);
    env->CallVoidMethod(s->callbacks, s->connected, reinterpret_cast<jlong>(media), name);
    env->DeleteLocalRef(name);
    checked(env, 0);
}

aaudio_data_callback_result_t render(AAudioStream*, void* context, void* output, int32_t frames) {
    auto* s = static_cast<Session*>(context);
    auto* dst = static_cast<float*>(output);
    while (frames > 0) {
        int count = std::min(frames, int(std::size(s->left)));
        lumen_audio(s->core, count, s->left, s->right);
        for (int i = 0; i < count; ++i) {
            *dst++ = s->left[i];
            *dst++ = s->right[i];
        }
        frames -= count;
    }
    return AAUDIO_CALLBACK_RESULT_CONTINUE;
}

int64_t now() {
    timespec t{};
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}

uint64_t measure(AAudioStream* stream) {
    int64_t frame, stamp;
    if (AAudioStream_getTimestamp(stream, CLOCK_MONOTONIC, &frame, &stamp) != AAUDIO_OK) return 0;
    auto written = AAudioStream_getFramesWritten(stream);
    auto time = now();
    if (frame < 0 || frame > written || stamp <= 0 || stamp > time || time - stamp > 150000000) return 0;
    // Project the next output frame onto the hardware clock.
    double delay = (written - frame) / 48000.0 - (time - stamp) / 1e9;
    if (delay <= 0 || delay > 0.5) return 0;
    // Publish the timestamp in milliseconds and latency in nanoseconds together.
    return (uint64_t(stamp / 1000000) << 32) | uint32_t(delay * 1e9);
}

void closeAudio(AAudioStream* stream) {
    if (AAudioStream_requestStop(stream) == AAUDIO_OK)
        AAudioStream_waitForStateChange(stream, AAUDIO_STREAM_STATE_STOPPING, nullptr, 1000000000);
    AAudioStream_close(stream);
}

void* monitor(void* context) {
    auto* s = static_cast<Session*>(context);
    AAudioStreamBuilder* builder;
    if (AAudio_createStreamBuilder(&builder) == AAUDIO_OK) {
        AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_FLOAT);
        AAudioStreamBuilder_setChannelCount(builder, 2);
        AAudioStreamBuilder_setSampleRate(builder, 48000);
        AAudioStreamBuilder_setPerformanceMode(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
        AAudioStreamBuilder_setDataCallback(builder, render, s);
        AAudioStreamBuilder_setErrorCallback(builder, [](AAudioStream*, void* context, aaudio_result_t) {
            static_cast<Session*>(context)->failed = true;
        }, s);
        for (int attempt = 0; attempt < 4 && !s->stopping; ++attempt) {
            if (attempt) usleep(100000);
            while (s->quiet && !s->stopping) usleep(50000);
            AAudioStream* stream;
            s->failed = false;
            if (s->stopping || AAudioStreamBuilder_openStream(builder, &stream) != AAUDIO_OK) continue;
            // As opened, the buffer holds up to 180 ms on Bluetooth. Two bursts play smoothly, with one more after each dropout.
            int32_t burst = AAudioStream_getFramesPerBurst(stream), dropouts = 0;
            AAudioStream_setBufferSizeInFrames(stream, 2 * burst);
            bool playing = !s->stopping && AAudioStream_requestStart(stream) == AAUDIO_OK;
            while (playing && !s->stopping && !s->failed && !s->quiet) {
                s->timing = measure(stream);
                if (s->timing) {
                    attempt = 0;
                    lumen_send(s->core, 13, uint32_t(s->timing) / 1000000, 0, 0, nullptr, 0);
                }
                if (int32_t count = AAudioStream_getXRunCount(stream); count > dropouts) {
                    dropouts = count;
                    AAudioStream_setBufferSizeInFrames(stream, AAudioStream_getBufferSizeInFrames(stream) + burst);
                }
                usleep(10000);
            }
            s->timing = 0;
            closeAudio(stream);
            if (s->quiet) attempt = 0; // A pause isn't a failure.
        }
        AAudioStreamBuilder_delete(builder);
    }
    if (!s->stopping) event(s, 8, 1, nullptr, 0);
    return nullptr;
}
}

extern "C" JNIEXPORT jlong JNICALL Java_org_lumen_Native_start(
    JNIEnv* env, jobject, jint op, jstring name, jbyteArray local, jbyteArray remote,
    jbyteArray credentials, jbyteArray offer, jobject callbacks) {
    if (!name || !local || !remote || !credentials || !offer || !callbacks) return 0;
    LumenAndroidRequest r{};
    int n = env->GetArrayLength(local);
    if ((n != 4 && n != 16) || env->GetArrayLength(remote) != n) return 0;
    r.version = 1;
    r.operation = op;
    r.family = n == 4 ? 4 : 6;
    r.credentials_len = env->GetArrayLength(credentials);
    r.offer_len = env->GetArrayLength(offer);
    if (r.credentials_len > 3 * (4 + 65536) || r.offer_len > 32) return 0;
    std::unique_ptr<Session> s(new (std::nothrow) Session{});
    std::unique_ptr<uint8_t[]> secret(new (std::nothrow) uint8_t[r.credentials_len]);
    if (!s || !secret || env->GetJavaVM(&s->vm) != JNI_OK) return 0;
    auto cls = env->GetObjectClass(callbacks);
    if (cls) s->bind = env->GetMethodID(cls, "bind", "(II)I");
    if (s->bind) s->event = env->GetMethodID(cls, "event", "(II[B)I");
    if (s->event) s->callbacks = env->NewGlobalRef(callbacks);
    if (!s->callbacks) {
        env->ExceptionClear();
        return 0;
    }
    uint8_t ticket[32];
    env->GetByteArrayRegion(local, 0, n, reinterpret_cast<jbyte*>(r.local));
    env->GetByteArrayRegion(remote, 0, n, reinterpret_cast<jbyte*>(r.remote));
    env->GetByteArrayRegion(credentials, 0, r.credentials_len, reinterpret_cast<jbyte*>(secret.get()));
    env->GetByteArrayRegion(offer, 0, r.offer_len, reinterpret_cast<jbyte*>(ticket));
    r.credentials = secret.get();
    r.offer = ticket;
    r.bind_socket = bindSocket;
    r.event = event;
    r.network = r.context = s.get();
    r.locator = env->GetStringUTFChars(name, nullptr);
    if (r.locator) {
        s->core = lumen_android_start_v1(&r);
        env->ReleaseStringUTFChars(name, r.locator);
    }
    memset_explicit(secret.get(), 0, r.credentials_len);
    memset_explicit(ticket, 0, sizeof(ticket));
    if (s->core) return reinterpret_cast<jlong>(s.release());
    env->DeleteGlobalRef(s->callbacks);
    env->ExceptionClear();
    return 0;
}

extern "C" JNIEXPORT jint JNICALL Java_org_lumen_Native_send(
    JNIEnv*, jobject, jlong handle, jint kind, jint a, jint b, jint c) {
    auto* s = reinterpret_cast<Session*>(handle);
    if (s && kind == 5 && a) s->quiet = a == 1; // A paused session closes the sound output too.
    return s ? lumen_send(s->core, kind, a, b, c, nullptr, 0) : -1;
}

extern "C" JNIEXPORT jint JNICALL Java_org_lumen_Native_copy(JNIEnv* env, jobject, jlong handle, jbyteArray text) {
    auto* s = reinterpret_cast<Session*>(handle);
    auto* bytes = s ? env->GetByteArrayElements(text, nullptr) : nullptr;
    if (!bytes) return -1;
    int result = lumen_send(s->core, 7, 0, 0, 0, reinterpret_cast<const uint8_t*>(bytes), env->GetArrayLength(text));
    env->ReleaseByteArrayElements(text, bytes, JNI_ABORT);
    return result;
}

extern "C" JNIEXPORT jboolean JNICALL Java_org_lumen_Native_audio(JNIEnv*, jobject, jlong handle) {
    auto* s = reinterpret_cast<Session*>(handle);
    if (!s || s->monitorStarted) return false;
    s->monitorStarted = pthread_create(&s->monitor, nullptr, monitor, s) == 0;
    return s->monitorStarted;
}

extern "C" JNIEXPORT jdoubleArray JNICALL Java_org_lumen_Native_delays(JNIEnv* env, jobject, jlong handle) {
    auto* s = reinterpret_cast<Session*>(handle);
    jdouble delays[2]{};
    if (s) {
        delays[0] = lumen_audio_delay(s->core);
        uint64_t sample = s->timing;
        uint32_t age = uint32_t(now() / 1000000) - uint32_t(sample >> 32);
        if (age <= 150) delays[1] = uint32_t(sample) / 1e9;
    }
    auto result = env->NewDoubleArray(2);
    if (result) env->SetDoubleArrayRegion(result, 0, 2, delays);
    return result;
}

extern "C" JNIEXPORT void JNICALL Java_org_lumen_Native_stop(JNIEnv* env, jobject, jlong handle) {
    std::unique_ptr<Session> s(reinterpret_cast<Session*>(handle));
    if (!s) return;
    if (s->monitorStarted) {
        s->stopping = true;
        pthread_join(s->monitor, nullptr);
    }
    lumen_stop(s->core);
    env->DeleteGlobalRef(s->callbacks);
}

// This phone as a host. The main thread owns the handle. Media calls come from the capture's threads.
extern "C" JNIEXPORT jlong JNICALL Java_org_lumen_Host_start(
    JNIEnv* env, jobject, jbyteArray local, jint tunnel, jint width, jint height, jboolean input,
    jbyteArray key, jbyteArray grants, jobject callbacks) {
    std::unique_ptr<Session> s(new (std::nothrow) Session{});
    if (!s || env->GetArrayLength(local) != 4 || env->GetJavaVM(&s->vm) != JNI_OK) return 0;
    auto cls = env->GetObjectClass(callbacks);
    s->bind = env->GetMethodID(cls, "bind", "(II)I");
    if (s->bind) s->event = env->GetMethodID(cls, "event", "(II[B)I");
    if (s->event) s->connected = env->GetMethodID(cls, "connected", "(J[B)V");
    if (s->connected) s->callbacks = env->NewGlobalRef(callbacks);
    if (!s->callbacks) {
        env->ExceptionClear();
        return 0;
    }
    LumenAndroidHost h{};
    env->GetByteArrayRegion(local, 0, 4, reinterpret_cast<jbyte*>(h.local));
    h.tunnel = tunnel;
    h.width = width;
    h.height = height;
    h.input = input;
    h.key_len = env->GetArrayLength(key);
    h.grants_len = env->GetArrayLength(grants);
    h.bind_socket = bindSocket;
    h.event = event;
    h.connected = connected;
    h.network = h.context = s.get();
    jbyte* secret = env->GetByteArrayElements(key, nullptr);
    jbyte* table = env->GetByteArrayElements(grants, nullptr);
    if (secret && table) {
        h.key = reinterpret_cast<uint8_t*>(secret);
        h.grants = reinterpret_cast<uint8_t*>(table);
        s->core = lumen_android_host_start(&h);
        memset_explicit(secret, 0, h.key_len);
    }
    if (secret) env->ReleaseByteArrayElements(key, secret, 0);
    if (table) env->ReleaseByteArrayElements(grants, table, JNI_ABORT);
    if (s->core) return reinterpret_cast<jlong>(s.release());
    env->DeleteGlobalRef(s->callbacks);
    env->ExceptionClear();
    return 0;
}

static void* core(jlong handle) { return reinterpret_cast<Session*>(handle)->core; }
static const void* media(jlong handle) { return reinterpret_cast<const void*>(handle); }

extern "C" JNIEXPORT jboolean JNICALL Java_org_lumen_Host_tunnel(JNIEnv*, jobject, jlong h, jint index) {
    return lumen_android_host_tunnel(core(h), index);
}
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_shape(JNIEnv*, jobject, jlong h, jint width, jint height, jboolean input) {
    lumen_host_shape(core(h), width, height, input);
}
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_answer(JNIEnv*, jobject, jlong h, jint request, jboolean allow) {
    lumen_host_answer(core(h), request, allow);
}
extern "C" JNIEXPORT jboolean JNICALL Java_org_lumen_Host_remove(JNIEnv* env, jobject, jlong h, jstring node) {
    const char* id = env->GetStringUTFChars(node, nullptr);
    bool removed = id && lumen_host_remove(core(h), id);
    if (id) env->ReleaseStringUTFChars(node, id);
    return removed;
}
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_stop(JNIEnv* env, jobject, jlong h) {
    std::unique_ptr<Session> s(reinterpret_cast<Session*>(h));
    lumen_host_stop(s->core, true);
    env->DeleteGlobalRef(s->callbacks);
}
extern "C" JNIEXPORT jint JNICALL Java_org_lumen_Host_budget(JNIEnv*, jobject, jlong m) {
    return static_cast<jint>(lumen_video_budget(media(m)));
}
extern "C" JNIEXPORT jboolean JNICALL Java_org_lumen_Host_waiting(JNIEnv*, jobject, jlong m, jboolean overdue) {
    return lumen_video_refresh(media(m), overdue);
}
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_turned(JNIEnv*, jobject, jlong m) { lumen_video_turned(media(m)); }
extern "C" JNIEXPORT jboolean JNICALL Java_org_lumen_Host_send(JNIEnv* env, jobject, jlong m, jobject picture, jint size, jboolean key) {
    auto* data = static_cast<uint8_t*>(env->GetDirectBufferAddress(picture));
    return data && size <= env->GetDirectBufferCapacity(picture) && lumen_video_packet(media(m), data, size, key);
}
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_end(JNIEnv*, jobject, jlong m) { lumen_media_end(media(m), true); }
extern "C" JNIEXPORT void JNICALL Java_org_lumen_Host_release(JNIEnv*, jobject, jlong m) { lumen_media_release(media(m)); }
extern "C" JNIEXPORT jstring JNICALL Java_org_lumen_Native_face(JNIEnv* env, jobject, jint face) {
    char text[2048];
    int n = 0;
    for (int i = 0; i < 6; ++i) n += snprintf(text + n, sizeof text - n, "%06x ", lumen_face_colour(face, i));
    n += snprintf(text + n, sizeof text - n, "%d", lumen_face_sun(face));
    for (int i = 0; lumen_face_layer(face, i).path; ++i) {
        const LumenLayer layer = lumen_face_layer(face, i);
        n += snprintf(text + n, sizeof text - n, "\n%d %d %s", layer.colour, layer.alpha, layer.path);
    }
    return env->NewStringUTF(text);
}
