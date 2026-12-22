#include "../LumenAndroid.h"
#include <assert.h>
#include <string.h>

_Static_assert(sizeof(LumenAndroidRequest) == 112 && offsetof(LumenAndroidRequest, event) == 96, "v1 layout");

static int32_t receive(void *state, uint32_t kind, uint32_t seq, const uint8_t *p, size_t n) {
    unsigned *step = state;
    assert(seq == 0);
    switch ((*step)++) {
    case 0: assert(kind == 1 && n == 6 && !memcmp(p, "001234", 6)); break;
    case 1: assert(kind == 14 && n == 32); break;
    case 2: assert(kind == 11 && n); return 9;
    default: assert(0);
    }
    return 0;
}

int main(void) {
    unsigned step = 0;
    LumenAndroidRequest request = {.version = 1, .operation = LUMEN_PAIR, .event = receive, .context = &step};
    uint8_t data[32] = {0};
    assert(!request.event(request.context, 1, 0, (const uint8_t *)"001234", 6));
    assert(!request.event(request.context, 14, 0, data, sizeof data));
    assert(request.event(request.context, 11, 0, data, sizeof data) == 9 && step == 3);
#ifdef __ANDROID__
    assert(!lumen_android_start_v1(&request)); // Missing a VPN binding, no network operation.
    float l, r;
    lumen_audio(NULL, 1, &l, &r);
    assert(!l && !r && !lumen_audio_delay(NULL));
    assert(lumen_send(NULL, 5, 0, 0, 0, NULL, 0) < 0);
    lumen_stop(NULL);
#endif
    return 0;
}
