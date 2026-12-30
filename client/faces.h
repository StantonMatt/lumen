#pragma once
#include <stddef.h>
#include <stdint.h>

// The face of a computer: one landscape for all three apps, in three shapes and eight sets of colours, 320 by 200.
// Which one follows from the computer's certificate (lumen_face), so it looks the same on every device. Any number is harmless.
// The sky runs from colour 0 at the top to colour 1 at 72% of the height. The layers lie on it in this order.
// Where only a part fits, its middle is as close to the sun (lumen_face_sun) and to the height of 85 as the edges allow.
typedef struct {
    int colour, alpha; // Which of the six colours, and how much of it in percent.
    const char *path;  // Only M, L, C and Z with absolute whole numbers. NULL after the last one.
} LumenLayer;

static inline uint32_t lumen_face_colour(int face, int i)
{
    static const uint32_t all[8][6] = {
        {0x8fe3e0, 0xd9f3e4, 0xfff6cf, 0x4fa9ad, 0x17636f, 0x0d3b48},
        {0x8db4ff, 0xdbe7ff, 0xfff3c9, 0x5d86d8, 0x26489c, 0x142a63},
        {0xffb48a, 0xffe3bd, 0xfff7d6, 0xe0785a, 0x9c3f3c, 0x4f2130},
        {0xb9a2ff, 0xf3d6ee, 0xfff0d0, 0x8d6fd1, 0x4c3a92, 0x271f55},
        {0xa5dd9a, 0xeaf6cf, 0xfffbd9, 0x6cab62, 0x2f6b41, 0x173c2a},
        {0xffd27a, 0xfff0c8, 0xffffff, 0xd79a3a, 0x8c5a1e, 0x4a2f14},
        {0xf7a8c4, 0xfde0e4, 0xfff6d8, 0xcf6b92, 0x83355f, 0x421c38},
        {0xb7c4d6, 0xe6ecf3, 0xffffff, 0x7d8fa8, 0x43536b, 0x212c3d},
    };
    return all[(unsigned)face % 24 & 7][(unsigned)i % 6];
}

static inline int lumen_face_sun(int face)
{
    static const int all[3] = {214, 92, 168};
    return all[(unsigned)face % 24 >> 3];
}

static inline LumenLayer lumen_face_layer(int face, int i)
{
#define WATER {1, 85, "M0 130L320 130L320 174L0 174Z"}, \
    {4, 100, "M0 124C46 116 82 128 118 146C154 164 190 172 230 172L230 200L0 200ZM320 116C274 120 238 140 210 170L210 200L320 200Z"}, \
    {5, 100, "M0 164C62 154 110 164 160 166C210 168 272 160 320 150L320 200L0 200Z"}
    static const LumenLayer all[3][7] = {
        {{2, 100, "M239 74C239 88 228 99 214 99C200 99 189 88 189 74C189 60 200 49 214 49C228 49 239 60 239 74Z"},
         {3, 100, "M0 118L52 72L86 98L126 46L172 96L200 76L244 116L282 90L320 114L320 210L0 210Z"},
         WATER},
        {{2, 100, "M119 62C119 77 107 89 92 89C77 89 65 77 65 62C65 47 77 35 92 35C107 35 119 47 119 62Z"},
         {3, 100, "M0 104C40 70 84 66 124 94C146 109 164 110 190 90C230 60 282 62 320 96L320 186L0 186Z"},
         {4, 45, "M0 122C60 96 110 104 160 124C210 144 270 142 320 118L320 178L0 178Z"},
         WATER},
        {{2, 100, "M198 66C198 83 185 96 168 96C151 96 138 83 138 66C138 49 151 36 168 36C185 36 198 49 198 66Z"},
         {3, 100, "M28 132L48 78L122 78L140 132ZM196 132L208 98L278 98L294 132Z"},
         {4, 40, "M100 78L122 78L140 132L112 132ZM262 98L278 98L294 132L270 132Z"},
         WATER},
    };
#undef WATER
    return all[(unsigned)face % 24 >> 3][i < 0 || i > 6 ? 6 : i]; // The last one is NULL.
}
