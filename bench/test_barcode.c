#include "barcode.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>

static void xrgb_to_y(const uint32_t *rgb, uint8_t *y, int w, int h, int limited) {
    for (int i = 0; i < w * h; i++) {
        uint8_t c = (uint8_t)(rgb[i] & 0xFFu);
        y[i] = limited ? (uint8_t)(16 + (c * 219) / 255) : c;
    }
}

int main(void) {
    uint32_t *rgb = calloc(BC_WIDTH * BC_HEIGHT, sizeof(uint32_t));
    uint8_t *y = calloc(BC_WIDTH * BC_HEIGHT, 1);
    uint16_t *p010 = calloc(BC_WIDTH * BC_HEIGHT, sizeof(uint16_t));
    assert(rgb && y && p010);

    const struct { uint32_t seq; uint64_t ns; int limited; } cases[] = {
        { 0, 0, 0 },
        { 1, 123456789000ULL, 0 },
        { 42, 987654321000000ULL, 1 },
        { 0xFFFFFFFFu, 281474976710000000ULL, 1 },
    };

    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        bc_draw_xrgb8888(rgb, BC_WIDTH, cases[i].seq, cases[i].ns);
        xrgb_to_y(rgb, y, BC_WIDTH, BC_HEIGHT, cases[i].limited);
        uint32_t seq = 0;
        uint64_t ns = 0;
        int ok = bc_decode_luma(y, BC_WIDTH, BC_WIDTH, BC_HEIGHT, 0, 1.0, 1.0, &seq, &ns);
        assert(ok == 1);
        assert(seq == cases[i].seq);
        assert(ns == (cases[i].ns / 1000ULL) * 1000ULL);

        for (int p = 0; p < BC_WIDTH * BC_HEIGHT; p++)
            p010[p] = (uint16_t)((uint16_t)y[p] << 8);
        seq = 0; ns = 0;
        ok = bc_decode_luma((const uint8_t *)p010, BC_WIDTH * 2,
                            BC_WIDTH, BC_HEIGHT, 1, 1.0, 1.0, &seq, &ns);
        assert(ok == 1 && seq == cases[i].seq && ns == (cases[i].ns / 1000ULL) * 1000ULL);
    }

    /* Corrupted bit must fail CRC */
    bc_draw_xrgb8888(rgb, BC_WIDTH, 77, 555000000ULL);
    xrgb_to_y(rgb, y, BC_WIDTH, BC_HEIGHT, 0);
    int cx = BC_BORDER + 2 * BC_CELL, cy = BC_BORDER + 1 * BC_CELL;
    for (int dy = 0; dy < BC_CELL; dy++)
        for (int dx = 0; dx < BC_CELL; dx++)
            y[(cy + dy) * BC_WIDTH + (cx + dx)] ^= 0xFFu;
    uint32_t seq = 0; uint64_t ns = 0;
    assert(bc_decode_luma(y, BC_WIDTH, BC_WIDTH, BC_HEIGHT, 0, 1.0, 1.0, &seq, &ns) == 0);

    /* Blank frame must be rejected */
    memset(y, 128, BC_WIDTH * BC_HEIGHT);
    assert(bc_decode_luma(y, BC_WIDTH, BC_WIDTH, BC_HEIGHT, 0, 1.0, 1.0, &seq, &ns) == 0);

    free(rgb); free(y); free(p010);
    puts("barcode tests passed");
    return 0;
}
