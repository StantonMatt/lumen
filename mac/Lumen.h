#pragma once
#include <stdint.h>
#include <stddef.h>
#include "../client/faces.h"

// All callbacks run serially off the UI thread. Copy bytes before returning.
// Events 1 awaiting approval (seq 1 if replacing, 32-byte TLS exporter for
// SSH stdin only, empty for a local-only host, or six ASCII digits for manual comparison), 2 paired credentials (binary,
// save in Keychain then connect), 3 admitted (seq = width << 16 | height,
// one byte of display flags: bit 0 audio, bit 1 clipboard, bit 4 a phone accepts input),
// 4 HEVC Annex B access unit (seq = frame number), 5 unused (audio is
// pulled with lumen_audio), 6 clipboard UTF-8, 7 disconnected/error (seq = reason below),
// 8 unavailable feature (seq 1 audio, 2 clipboard), 9 cursor (four BE u16s
// width, height, hotspot x, hotspot y followed by premultiplied RGBA8,
// empty restores arrow), 10 discovery snapshot (UTF-8 name/id/ip tokens, a phone's
// followed by /phone, separated by newlines, empty if none. seq 1: phones may still
// follow, and another snapshot comes), 11 stage approved credentials (binary),
// 12 status from lumen_check (seq 0 free or a reason below, optional resolved
// name/id/ip token for legacy records, or "laptop" from a free computer that is one), 13 path quality
// when sampled (seq = round trip ms << 16 | desktop-to-Mac loss per mille).
// 15 takeover offer (32 opaque bytes). Never log or persist it.
// 16 host approved comparison. Return 1 for Codes match on this handle,
// 0 while waiting (queried again), or negative to decline before staging.
// 19 what the desktop offers (seq 1 its open windows, 2 starting programs, 4 icons, 8 a part of the
// monitor in the viewer's shape, added together), once.
// 0 if nothing, as from an older desktop. 20 from the list of windows while it is open (seq 1 windows, 2 programs,
// 3 icon, 4 result, 0 ended by the desktop), checked, in the layout of protocol/src/apps.rs.
// After an ended list, a later seq 1 means that it's open again.
// Titles are private. Never log or persist them.
// 21 what the pictures show from now on: x, y, width and height on the monitor in pixels, 2 bytes each,
// big-endian. It can also change unasked. Older pictures can still follow, so take the size from the picture
// itself. The first one of the new size is a key frame. Drop touches until that one is on the screen.
// 24 which computer that one's own viewer shows in front, then the one shown there, and so on: names, one per line, empty if
// none. It is that computer's word, never verified: show it after the name you know, and never decide by it.
// 25 the other device can't ask anybody right now (seq 1), or it asks after all (0). It keeps the reason to itself.
// 26 where one types: x and y on the monitor in pixels, 2 bytes each, big-endian, after a key that showed it. Never log it.
// Return zero to accept video submission (4) or authorize the pairing commit (11).
// Return 9 on Keychain failure to abort before the host changes the pairing.
// After accepting 11, wait for 2 or 7 before stopping.
// Reasons 1 no tailnet, 2 unreachable/session lost, 3 busy, 4 identity/revoked,
// 5 declined, 6 expired, 7 display unavailable, 11 pairing in progress, 12 offline, 13 taken over.
// 15 declined, and that by somebody. That device then answers nothing for a minute. 5 is any other end without a yes.
// During an offer, 0 means the desktop became free and 14 means the offer expired.
// 17 means the user disconnected at the host.
// Never log the exporter or credentials.
typedef int32_t (*LumenEvent)(void *, uint32_t, uint32_t, const uint8_t *, size_t);
// Empty credentials discover once for an empty address or request pairing
// for a selected token. Reconnect with credentials and that token (or a
// legacy address). Stop every handle, including after snapshot or success.
// Address and credentials are copied.
// Returns NULL on invalid arguments. Stop from outside the event callback.
void *lumen_start(const char *address, const uint8_t *credentials, size_t length, LumenEvent event, void *context);
// Like lumen_start with saved credentials, but only asks the paired desktop
// whether it is busy and reports one event 12. Never starts or replaces a session.
void *lumen_check(const char *address, const uint8_t *credentials, size_t length, LumenEvent event, void *context);
// The face of a paired computer from its credentials, for the drawing in client/faces.h. -1 if there is none.
int32_t lumen_face(const uint8_t *credentials, size_t length);
// Ask for an offer on explicit user request. To open, return event 15's bytes once
// via kind 10 on this handle after confirmation within 30 s. Stop on cancel or network change.
void *lumen_offer(const char *address, const uint8_t *credentials, size_t length, LumenEvent event, void *context);
// kind 1 pointer (a,b = normalized x,y 0..65535), 2 button (a,b = x,y,
// c = 1 left, 2 middle, 3 right; OR 0x100 for pressed), 3 key (a = evdev,
// b = pressed; c = 1 with a = 58 sets Caps Lock to b; c >= 2 types the character (c - 2) << 16 | a on a phone), 4 scroll (a vertical, b horizontal, signed 120/detent,
// positive up/right, c = (int32_t)((uint32_t)x << 16 | (uint32_t)y)), 5 release all, 6 shortcut (a evdev C/X/V/A/Z, b = shift),
// 7 clipboard (UTF-8 data up to 64 KiB), 8 decoded (a = frame number,
// b 0 success or 1 decoder error). Wayland builds use kind 9 to begin native
// clipboard sync once the first frame is displayed, in place of 7 and event 6.
// 11 list of windows after event 19 (a = 5 open, 0 close, 1 bring window b, 2 start program b,
// 3 send icon of program b, 4 send the programs that can be started). Ignored while the list is closed.
// 12 a part of the monitor for a picked window (a = width, b = height that fit the viewer, at least 200 each, in
// the desktop's units), or 0,0 for all of it. Windows stay in the corner after 0,0 until the session ends.
// 13 how long the sound output itself takes (a = 0 to 1000 ms), again whenever it may have changed. Any thread.
// Until it's known, nothing is kept in hand for pauses of the connection.
// 14 how large the app draws the whole monitor (a = width, b = height, in real pixels, at least 200 each). Any thread,
// right after lumen_start. A host that can sends pictures of that size. Then they may be larger than event 3 says.
// 15 whether the app's keyboard is open (a = 1 or 0). Until it closes, event 26 says where one types.
// Empty data for other kinds.
// Serialize kinds 1-7 on one thread.
// If kind 7 fails, skip its paste shortcut. Only accepted copies count.
// Nonblocking. Returns zero on success, negative if disconnected or invalid.
int32_t lumen_send(void *session, uint32_t kind, int32_t a, int32_t b, int32_t c, const uint8_t *data, size_t length);
// Cancels and joins. No further callbacks after return. Do not race with send.
void lumen_stop(void *session);
// Fills deinterleaved 48 kHz stereo audio, silence until the stream plays. Call
// only from the output render thread, and stop that thread before lumen_stop.
void lumen_audio(void *session, uint32_t frames, float *left, float *right);
// Seconds from arrival to audible playout, zero when unavailable or stale. Without what the desktop's players
// wait for already, so it can be below zero.
double lumen_audio_delay(void *session);
// After stopping the render thread, writes a NUL-terminated per-session audio
// summary with no private data. Returns its length, zero if no audio arrived.
size_t lumen_audio_summary(void *session, uint8_t *buffer, size_t capacity);

#ifdef __APPLE__
#include <stdbool.h>
// The app's host worker uses a separate context and event space. All its callbacks
// are serial. Save 1 identity and 2 grants synchronously, returning zero on success.
// 3 compare (six digits, one byte 0 generic/1 desktop/2 laptop/3 phone, the seconds left, then name, seq request ID),
// 4 withdraw, 5 ready, 6 failed,
// 8 disconnected, 9 input (seq kind, three BE u16s, return holding | dragging << 1). Kind 3 with c >= 2
// is the character (c - 2) << 16 | a.
typedef void (*LumenConnected)(void *, const void *media, const uint8_t *node, size_t length);
// A question about windows: kind 0 the list, or a request of a viewer in protocol/src/apps.rs (1 bring window id, 2 start
// program id, 3 its icon, 4 the programs). Answer once, on any thread and within 5 s, with the content of the message
// there, for 1 and 2 with the code alone. 5: a phone wants a picked window in its own shape, id = width << 16 | height in
// points, or 0 for the whole screen. 6: that window comes to the front again. Both are answered with anything once done.
// Without a reply: 253 the session is over, 254 the list was closed, 255 moved windows return.
// Titles are private. Never log or persist them.
typedef void (*LumenAsk)(void *, void *reply, uint32_t kind, uint32_t id);
void lumen_host_reply(void *reply, const uint8_t *data, size_t length);
// Whether the viewer is still there and has that list open. Ask right before anything it leads to, never after the answer.
bool lumen_host_wanted(const void *reply);
// While a phone sees one window: whether another has the keyboard. Before its next key or click, question 6 comes.
void lumen_host_covered(void *host, bool covered);
void *lumen_host_start(uint16_t width, uint16_t height, const uint8_t *key, size_t keyLen, const uint8_t *pins, size_t pinsLen,
                       LumenEvent event, LumenConnected connected, LumenAsk ask, void *context);
void lumen_host_answer(void *host, uint32_t request, bool allow);
// Which computer this Mac's own viewer shows in front, and the names that one has told (event 24). No name: none.
void lumen_host_way(const void *host, const uint8_t *next, size_t nextLen, const uint8_t *further, size_t furtherLen);
void lumen_host_dismiss(void *host, uint32_t request);
bool lumen_host_remove(void *host, const char *node);
// Waits until a viewer has been told, usually 0.1 s, and 1.3 s at most. ended: by somebody, so it doesn't try again.
void lumen_host_stop(void *host, bool ended);
// Release the connected reference once, after all media callbacks have finished.
bool lumen_video_refresh(const void *media, bool check_ack);
// Whether the viewer has shown every picture and none waits. Before that, the same picture again would hold up a letter.
bool lumen_video_shown(const void *media);
// How many pictures a second the screen gives at most. 60 if never called.
void lumen_video_pictures(const void *media, uint32_t per_second);
// Width << 16 | height the viewer shows the pictures at, unchecked. 0 until it says so.
uint32_t lumen_video_size(const void *media);
// From the next picture on, which is a key picture, they show this part of the screen, or all of it if the width is 0. In pixels
// of the size given to lumen_host_start, and exactly as large as the pictures. Only with no picture underway.
bool lumen_video_view(const void *media, uint16_t x, uint16_t y, uint16_t width, uint16_t height);
typedef struct {
    uint32_t bits_per_second;
    uint32_t seen; // The newest picture that the viewer has shown, 0 for none.
    bool key;
    bool repair; // Instead of the key picture, one that builds on a picture the viewer has shown will do.
} LumenPicture;
// 1: encode the next picture now, 0: once lumen_video_packet has returned, -1: the session is over.
// changed is 0 for the same screen again, UINT32_MAX if unknown. Every 1 needs one packet, with size 0 if the encoder left it out.
int32_t lumen_video_next(const void *media, uint32_t changed, LumenPicture *picture);
// The same for the next part of a page. After a 0, ask again a few milliseconds later.
int32_t lumen_video_part(const void *media, LumenPicture *picture);
bool lumen_video_packet(const void *media, const uint8_t *data, size_t size, bool key);
// The same for such a repair. base is the picture it builds on, UINT32_MAX if unknown. If the viewer hasn't shown that one, nothing
// leaves, and the next picture is a key picture.
bool lumen_video_repair(const void *media, const uint8_t *data, size_t size, uint32_t base);
// Whether the viewer has said that its decoder takes such repairs.
bool lumen_video_repairs(const void *media);
// The number of the last picture that left. For the queue that sends them.
uint32_t lumen_video_sent(const void *media);
void lumen_audio_packet(const void *media, const float *stereo, size_t frames);
// At the end of a session, for the log. Returns the length. Nothing private, not terminated.
size_t lumen_media_summary(const void *media, uint8_t *buffer, size_t capacity);
void lumen_media_end(const void *media, bool by_user);
void lumen_media_release(const void *media);
#endif
