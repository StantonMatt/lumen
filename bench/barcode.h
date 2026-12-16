#ifndef LUMEN_BENCH_BARCODE_H
#define LUMEN_BENCH_BARCODE_H

#include <stdint.h>
#include <string.h>

#define BC_COLS   16
#define BC_ROWS   8
#define BC_BITS   (BC_COLS * BC_ROWS)
#define BC_CELL   32
#define BC_BORDER 32
#define BC_WIDTH  (2 * BC_BORDER + BC_COLS * BC_CELL)
#define BC_HEIGHT (2 * BC_BORDER + BC_ROWS * BC_CELL)
#define BC_MAGIC  0xA55Au

static inline uint32_t bc_crc32(const uint8_t *data, size_t len) {
    uint32_t crc = 0xFFFFFFFFu;
    for (size_t i = 0; i < len; i++) {
        crc ^= data[i];
        for (int b = 0; b < 8; b++)
            crc = (crc >> 1) ^ (0xEDB88320u & (uint32_t)(-(int32_t)(crc & 1u)));
    }
    return ~crc;
}

static inline void bc_pack(uint8_t out[16], uint32_t seq, uint64_t commit_ns) {
    uint64_t us = commit_ns / 1000ULL;
    out[0] = (uint8_t)(BC_MAGIC >> 8);
    out[1] = (uint8_t)(BC_MAGIC & 0xFFu);
    out[2] = (uint8_t)(seq >> 24);
    out[3] = (uint8_t)(seq >> 16);
    out[4] = (uint8_t)(seq >> 8);
    out[5] = (uint8_t)(seq);
    out[6] = (uint8_t)(us >> 40);
    out[7] = (uint8_t)(us >> 32);
    out[8] = (uint8_t)(us >> 24);
    out[9] = (uint8_t)(us >> 16);
    out[10] = (uint8_t)(us >> 8);
    out[11] = (uint8_t)(us);
    uint32_t crc = bc_crc32(out, 12);
    out[12] = (uint8_t)(crc >> 24);
    out[13] = (uint8_t)(crc >> 16);
    out[14] = (uint8_t)(crc >> 8);
    out[15] = (uint8_t)(crc);
}

static inline void bc_draw_xrgb8888(uint32_t *buf, int stride_px,
                                    uint32_t seq, uint64_t commit_ns) {
    uint8_t payload[16];
    bc_pack(payload, seq, commit_ns);
    for (int y = 0; y < BC_HEIGHT; y++) {
        uint32_t *row = buf + (size_t)y * (size_t)stride_px;
        for (int x = 0; x < BC_WIDTH; x++) row[x] = 0xFF000000u;
    }
    for (int i = 0; i < BC_BITS; i++) {
        int bit = (payload[i >> 3] >> (7 - (i & 7))) & 1;
        uint32_t px = bit ? 0xFFFFFFFFu : 0xFF000000u;
        int x0 = BC_BORDER + (i % BC_COLS) * BC_CELL;
        int y0 = BC_BORDER + (i / BC_COLS) * BC_CELL;
        for (int y = y0; y < y0 + BC_CELL; y++) {
            uint32_t *row = buf + (size_t)y * (size_t)stride_px;
            for (int x = x0; x < x0 + BC_CELL; x++) row[x] = px;
        }
    }
}

/* luma_mode: 0 = 8-bit, 1 = P010LE (upper 10 bits in u16), 2 = YUV420P10LE (lower 10 bits) */
static inline int bc_decode_luma(const uint8_t *plane, int stride_bytes,
                                 int w, int h, int luma_mode,
                                 double scale_x, double scale_y,
                                 uint32_t *seq_out, uint64_t *commit_ns_out) {
    int need_w = (int)(BC_WIDTH * scale_x);
    int need_h = (int)(BC_HEIGHT * scale_y);
    if (!plane || w < need_w || h < need_h || scale_x <= 0.0 || scale_y <= 0.0)
        return 0;

    int vals[BC_BITS];
    int min_v = 255, max_v = 0;
    for (int i = 0; i < BC_BITS; i++) {
        int r = i / BC_COLS, c = i % BC_COLS;
        int x0 = (int)((BC_BORDER + c * BC_CELL + BC_CELL / 4) * scale_x);
        int x1 = (int)((BC_BORDER + c * BC_CELL + 3 * BC_CELL / 4) * scale_x);
        int y0 = (int)((BC_BORDER + r * BC_CELL + BC_CELL / 4) * scale_y);
        int y1 = (int)((BC_BORDER + r * BC_CELL + 3 * BC_CELL / 4) * scale_y);
        if (x1 <= x0) x1 = x0 + 1;
        if (y1 <= y0) y1 = y0 + 1;
        if (x1 > w) x1 = w;
        if (y1 > h) y1 = h;
        uint64_t sum = 0, cnt = 0;
        for (int y = y0; y < y1; y++) {
            const uint8_t *row = plane + (size_t)y * (size_t)stride_bytes;
            for (int x = x0; x < x1; x++) {
                uint8_t v;
                if (luma_mode == 0) {
                    v = row[x];
                } else {
                    uint16_t s;
                    memcpy(&s, row + (size_t)x * 2, 2);
                    v = (uint8_t)(luma_mode == 1 ? (s >> 8) : (s >> 2));
                }
                sum += v;
                cnt++;
            }
        }
        int avg = cnt ? (int)(sum / cnt) : 0;
        vals[i] = avg;
        if (avg < min_v) min_v = avg;
        if (avg > max_v) max_v = avg;
    }
    if (max_v - min_v < 64) return 0;

    int thr = (min_v + max_v) / 2;
    uint8_t payload[16];
    memset(payload, 0, sizeof(payload));
    for (int i = 0; i < BC_BITS; i++) {
        if (vals[i] > thr)
            payload[i >> 3] |= (uint8_t)(1u << (7 - (i & 7)));
    }

    uint16_t magic = ((uint16_t)payload[0] << 8) | payload[1];
    if (magic != BC_MAGIC) return 0;

    uint32_t got_crc = ((uint32_t)payload[12] << 24) | ((uint32_t)payload[13] << 16) |
                       ((uint32_t)payload[14] << 8) | payload[15];
    if (got_crc != bc_crc32(payload, 12)) return 0;

    *seq_out = ((uint32_t)payload[2] << 24) | ((uint32_t)payload[3] << 16) |
               ((uint32_t)payload[4] << 8) | payload[5];
    uint64_t us = ((uint64_t)payload[6] << 40) | ((uint64_t)payload[7] << 32) |
                  ((uint64_t)payload[8] << 24) | ((uint64_t)payload[9] << 16) |
                  ((uint64_t)payload[10] << 8) | payload[11];
    *commit_ns_out = us * 1000ULL;
    return 1;
}

#endif
