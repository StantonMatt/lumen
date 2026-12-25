#pragma once
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif

// Reuses mac/Lumen.h events, input, audio and lifetime rules with these differences.
// 1 carries six ASCII digits, never an exporter. 14 carries the 32-byte SHA-256 of
// the candidate host leaf before 11. Stage privately on 11, activate ONLY on 2.
// Return 9 on failed storage. Interrupted after staging means unresolved.
// 12 reports Find capability or Check status (0 OK, with one byte from a laptop). Only Busy may carry a 32-byte
// offer. Discard on dismissal, network change or expiry (30 s). Never log payloads.
// Key (kind 3) with b = 0 and c = 2..18 types the character (c - 2) << 16 | a. Older desktops ignore it.
// 3 carries the display flags. With 32, kind 5 with a = 1 pauses picture and sound, a = 2 resumes them.
// Event 21 waits during a pause too. After it, the first picture shows the part as it is by then.
// 17 says whether the link is silent (seq 1, after 0.5 s) or back (seq 0).
// 18: the active app on the desktop ignored a typed character.
// Close the list of windows (kind 11) when the app leaves the screen, and forget its titles.
// Extra reasons: 8 cancelled, 9 storage, 10 unsupported, 13 unresolved save.
typedef int32_t (*LumenEvent)(void *, uint32_t, uint32_t, const uint8_t *, size_t);
enum { LUMEN_PAIR = 1, LUMEN_CHECK, LUMEN_OPEN, LUMEN_TAKE_OVER, LUMEN_FIND };
typedef struct {
    uint32_t version, operation, family, credentials_len, offer_len;
    uint8_t local[16], remote[16]; // Family 4 or 6, network order, zero-pad IPv4 on right.
    const char *locator; // NUL-terminated MagicDNS name resolved on this Network.
    const uint8_t *credentials, *offer; // Zero lengths mean absent.
    // Bind borrowed unconnected fd to the same active VPN, return zero only on
    // success. TCP = 6, UDP = 17. Do not close or retain. Stop on Network change.
    int32_t (*bind_socket)(void *network, int32_t fd, int32_t protocol);
    void *network;
    LumenEvent event;
    void *context;
} LumenAndroidRequest;

// Version 1. Find/Pair take no credentials. Others require them. Only confirmed
// Take over requires and accepts an offer. Inputs copied synchronously. Both
// callbacks and contexts must remain valid through stop. NULL on invalid input.
void *lumen_android_start_v1(const LumenAndroidRequest *);
int32_t lumen_send(void *, uint32_t, int32_t, int32_t, int32_t, const uint8_t *, size_t);
void lumen_audio(void *, uint32_t, float *, float *);
double lumen_audio_delay(void *);
size_t lumen_audio_summary(void *, uint8_t *, size_t);
void lumen_stop(void *);
#ifdef __cplusplus
}
#endif
