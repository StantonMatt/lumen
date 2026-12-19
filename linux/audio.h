#pragma once

#include <functional>

struct pw_stream;
struct pw_thread_loop;

class Audio {
public:
    // Queue the warning onto the UI thread. Destroy Audio before lumen_stop.
    Audio(void *session, std::function<void()> unavailable);
    ~Audio();
    Audio(const Audio &) = delete;
    Audio &operator=(const Audio &) = delete;

private:
    bool start();
    void fail();
    void process();

    void *session;
    std::function<void()> unavailable;
    pw_thread_loop *loop = nullptr;
    pw_stream *stream = nullptr;
};
