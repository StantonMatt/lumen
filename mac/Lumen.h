#pragma once
#include <stdint.h>
#include <stddef.h>

// All callbacks run serially off the UI thread. Copy bytes before returning.
// Events 1 comparison code (six UTF-8 digits), 2 paired credentials (binary,
// save in Keychain then show Connect), 3 admitted (seq = width << 16 | height),
// 4 HEVC Annex B access unit (seq = frame number), 5 interleaved stereo PCM
// i16 48 kHz, 6 clipboard UTF-8, 7 disconnected/error (seq = reason below),
// 8 unavailable feature (seq 1 audio, 2 clipboard), 9 cursor (four BE u16s
// width, height, hotspot x, hotspot y followed by premultiplied RGBA8,
// empty restores arrow). Only 4 uses the return value,
// zero on decoder submission, nonzero for immediate failure.
// Reasons 1 no tailnet, 2 unreachable/session lost, 3 busy, 4 identity/revoked,
// 5 declined, 6 expired, 7 display unavailable. Do not log credentials.
typedef int32_t (*LumenEvent)(void *, uint32_t, uint32_t, const uint8_t *, size_t);
// Empty credentials request pairing. Address and credentials are copied.
// Returns NULL on invalid arguments. Stop from outside the event callback.
void *lumen_start(const char *address, const uint8_t *credentials, size_t length, LumenEvent event, void *context);
// kind 1 pointer (a,b = normalized x,y 0..65535), 2 button (a,b = x,y,
// c = 1 left, 2 middle, 3 right; OR 0x100 for pressed), 3 key (a = evdev,
// b = pressed), 4 scroll (a vertical, b horizontal, signed 120/detent,
// positive up/right, c = (int32_t)((uint32_t)x << 16 | (uint32_t)y)), 5 release all, 6 shortcut (a evdev C/X/V/A/Z, b = shift),
// 7 clipboard (UTF-8 data up to 64 KiB), 8 decoded (a = frame number,
// b 0 success or 1 decoder error). Empty data for other kinds.
// 9 confirm that both comparison codes match (a = 1, other fields zero).
// Serialize kinds 1-7 on one thread.
// If kind 7 fails, skip its paste shortcut. Only accepted copies count.
// Nonblocking. Returns zero on success, negative if disconnected or invalid.
int32_t lumen_send(void *session, uint32_t kind, int32_t a, int32_t b, int32_t c, const uint8_t *data, size_t length);
// Cancels and joins. No further callbacks after return. Do not race with send.
void lumen_stop(void *session);
