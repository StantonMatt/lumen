#pragma once
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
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
// 25: seq 1 says that the desktop can't ask anybody right now, 0 that it asks after all. The digits stay valid.
// Extra reasons: 8 cancelled, 9 storage, 10 unsupported, 13 unresolved save, 15 somebody declined.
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

// This phone as a host. Events, media calls and lifetime rules as for the Mac host in mac/Lumen.h, without sound.
// Names in event 3 are addresses, because an app can't ask Tailscale. Listens only while the handle lives, on exactly
// this IPv4 address, and hears only what came in on the interface with this number. Zero never listens.
typedef void (*LumenConnected)(void *, const void *media, const uint8_t *node, size_t length);
typedef struct {
    uint8_t local[4];
    uint32_t tunnel;
    uint16_t width, height;
    bool input;
    const uint8_t *key;
    size_t key_len;
    const uint8_t *grants;
    size_t grants_len;
    int32_t (*bind_socket)(void *network, int32_t fd, int32_t protocol);
    void *network;
    LumenEvent event;
    LumenConnected connected;
    void *context;
} LumenAndroidHost;
void *lumen_android_host_start(const LumenAndroidHost *);
bool lumen_android_host_tunnel(void *host, uint32_t index);
void lumen_host_shape(void *host, uint16_t width, uint16_t height, bool input);
void lumen_host_answer(void *host, uint32_t request, bool allow);
bool lumen_host_remove(void *host, const char *node);
void lumen_host_stop(void *host, bool ended);
bool lumen_video_refresh(const void *media, bool check_ack);
uint32_t lumen_video_budget(const void *media);
void lumen_video_turned(const void *media);
bool lumen_video_packet(const void *media, const uint8_t *data, size_t size, bool key);
void lumen_media_end(const void *media, bool by_user);
void lumen_media_release(const void *media);
#ifdef __cplusplus
}
#endif
