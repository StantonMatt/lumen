#define _GNU_SOURCE
#include "barcode.h"
#include "presentation-time-client-protocol.h"
#include "wlr-layer-shell-unstable-v1-client-protocol.h"

#include <errno.h>
#include <poll.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#define NUM_BUFS 3

struct shm_buf {
    struct wl_buffer *wl_buf;
    uint32_t *pixels;
    size_t size;
    bool busy;
};

struct output_entry {
    struct wl_output *output;
    uint32_t id;
    char name[64];
};

struct pres_ctx {
    uint32_t seq;
    uint64_t commit_ns;
    struct wp_presentation_feedback *fb;
};

static volatile sig_atomic_t g_stop = 0;
static struct wl_compositor *g_comp = NULL;
static struct wl_shm *g_shm = NULL;
static struct zwlr_layer_shell_v1 *g_layer_shell = NULL;
static struct wp_presentation *g_pres = NULL;
static uint32_t g_pres_clk_id = UINT32_MAX;
static bool g_pres_clk_seen = false;
static struct output_entry g_outputs[16];
static int g_num_outputs = 0;

static struct wl_surface *g_surface = NULL;
static struct zwlr_layer_surface_v1 *g_layer_surface = NULL;
static bool g_configured = false;
static struct shm_buf g_bufs[NUM_BUFS];
static FILE *g_csv = NULL;
static uint32_t g_seq = 0;
static bool g_continuous = true, g_text;
static bool g_frame_pending = false;
static uint32_t *g_page, *g_window;
static int g_width = BC_WIDTH, g_height = BC_HEIGHT;

static void on_sig(int sig) { (void)sig; g_stop = 1; }

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static uint64_t xorshift64(uint64_t *s) {
    uint64_t x = *s ? *s : 0x9e3779b97f4a7c15ULL;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return (*s = x);
}

static void out_geometry(void *d, struct wl_output *o, int32_t x, int32_t y,
                         int32_t pw, int32_t ph, int32_t sp, const char *mk,
                         const char *md, int32_t tr) {
    (void)d; (void)o; (void)x; (void)y; (void)pw; (void)ph;
    (void)sp; (void)mk; (void)md; (void)tr;
}
static void out_mode(void *d, struct wl_output *o, uint32_t f, int32_t w,
                     int32_t h, int32_t r) {
    (void)d; (void)o; (void)f; (void)w; (void)h; (void)r;
}
static void out_done(void *d, struct wl_output *o) { (void)d; (void)o; }
static void out_scale(void *d, struct wl_output *o, int32_t f) { (void)d; (void)o; (void)f; }
static void out_name(void *d, struct wl_output *o, const char *name) {
    (void)o;
    struct output_entry *e = d;
    snprintf(e->name, sizeof(e->name), "%s", name);
}
static void out_desc(void *d, struct wl_output *o, const char *desc) { (void)d; (void)o; (void)desc; }

static const struct wl_output_listener g_out_listener = {
    .geometry = out_geometry, .mode = out_mode, .done = out_done,
    .scale = out_scale, .name = out_name, .description = out_desc,
};

static void pres_clock_id(void *d, struct wp_presentation *p, uint32_t clk_id) {
    (void)d; (void)p;
    g_pres_clk_id = clk_id;
    g_pres_clk_seen = true;
}
static const struct wp_presentation_listener g_pres_listener = {
    .clock_id = pres_clock_id,
};

static void reg_global(void *d, struct wl_registry *reg, uint32_t id,
                       const char *iface, uint32_t ver) {
    (void)d;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        g_comp = wl_registry_bind(reg, id, &wl_compositor_interface, ver < 4 ? ver : 4);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        g_shm = wl_registry_bind(reg, id, &wl_shm_interface, 1);
    } else if (strcmp(iface, zwlr_layer_shell_v1_interface.name) == 0) {
        g_layer_shell = wl_registry_bind(reg, id, &zwlr_layer_shell_v1_interface, 1);
    } else if (strcmp(iface, wp_presentation_interface.name) == 0) {
        g_pres = wl_registry_bind(reg, id, &wp_presentation_interface, 1);
        wp_presentation_add_listener(g_pres, &g_pres_listener, NULL);
    } else if (strcmp(iface, wl_output_interface.name) == 0 && g_num_outputs < 16) {
        struct output_entry *e = &g_outputs[g_num_outputs++];
        e->id = id;
        e->name[0] = '\0';
        e->output = wl_registry_bind(reg, id, &wl_output_interface, ver < 4 ? ver : 4);
        wl_output_add_listener(e->output, &g_out_listener, e);
    }
}
static void reg_remove(void *d, struct wl_registry *reg, uint32_t id) { (void)d; (void)reg; (void)id; }
static const struct wl_registry_listener g_reg_listener = {
    .global = reg_global, .global_remove = reg_remove,
};

static void ls_configure(void *d, struct zwlr_layer_surface_v1 *ls,
                         uint32_t serial, uint32_t w, uint32_t h) {
    (void)d; (void)w; (void)h;
    zwlr_layer_surface_v1_ack_configure(ls, serial);
    g_configured = true;
}
static void ls_closed(void *d, struct zwlr_layer_surface_v1 *ls) {
    (void)d; (void)ls;
    g_stop = 1;
}
static const struct zwlr_layer_surface_v1_listener g_ls_listener = {
    .configure = ls_configure, .closed = ls_closed,
};

static void commit_frame(void);
static void buf_release(void *d, struct wl_buffer *b) {
    (void)b;
    ((struct shm_buf *)d)->busy = false;
    if (g_continuous && !g_frame_pending && !g_stop) commit_frame();
}
static const struct wl_buffer_listener g_buf_listener = { .release = buf_release };

static void fb_sync_output(void *d, struct wp_presentation_feedback *fb, struct wl_output *o) {
    (void)d; (void)fb; (void)o;
}
static void fb_presented(void *d, struct wp_presentation_feedback *fb,
                         uint32_t sec_hi, uint32_t sec_lo, uint32_t nsec,
                         uint32_t refresh, uint32_t seq_hi, uint32_t seq_lo, uint32_t flags) {
    (void)refresh; (void)seq_hi; (void)seq_lo;
    struct pres_ctx *ctx = d;
    uint64_t pres_ns = (((uint64_t)sec_hi << 32) | sec_lo) * 1000000000ULL + nsec;
    if (g_csv)
        fprintf(g_csv, "%u,%llu,%llu,1,%u\n", ctx->seq,
                (unsigned long long)ctx->commit_ns,
                (unsigned long long)pres_ns, flags);
    wp_presentation_feedback_destroy(fb);
    free(ctx);
}
static void fb_discarded(void *d, struct wp_presentation_feedback *fb) {
    struct pres_ctx *ctx = d;
    if (g_csv)
        fprintf(g_csv, "%u,%llu,0,0,0\n", ctx->seq, (unsigned long long)ctx->commit_ns);
    wp_presentation_feedback_destroy(fb);
    free(ctx);
}
static const struct wp_presentation_feedback_listener g_fb_listener = {
    .sync_output = fb_sync_output, .presented = fb_presented, .discarded = fb_discarded,
};

static void frame_done(void *d, struct wl_callback *cb, uint32_t t) {
    (void)d; (void)t;
    wl_callback_destroy(cb);
    g_frame_pending = false;
    if (!g_stop && g_continuous) commit_frame();
}
static const struct wl_callback_listener g_frame_listener = { .done = frame_done };

static bool create_shm_buf(struct shm_buf *b) {
    size_t stride = (size_t)g_width * 4;
    b->size = stride * (size_t)g_height;
    int fd = memfd_create("lumen-pattern", MFD_CLOEXEC);
    if (fd < 0) return false;
    if (ftruncate(fd, (off_t)b->size) < 0) { close(fd); return false; }
    b->pixels = mmap(NULL, b->size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (b->pixels == MAP_FAILED) { close(fd); return false; }
    struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, (int32_t)b->size);
    b->wl_buf = wl_shm_pool_create_buffer(pool, 0, g_width, g_height,
                                          (int32_t)stride, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_buffer_add_listener(b->wl_buf, &g_buf_listener, b);
    b->busy = false;
    return true;
}

static bool use_presentation(void) {
    return g_pres && g_pres_clk_seen && g_pres_clk_id == CLOCK_MONOTONIC;
}

// A 22-frame minimize followed by its reverse. The crop for each phase uses
// the same fixed-point scaling and blend as the window that KWin sees.
static void animate(uint32_t *dst, unsigned phase) {
    double u = (phase < 22 ? phase : 43 - phase) / 21.0;
    double t = u * u * (3 - 2 * u);
    int left = lrint(60 + 80 * t), top = lrint(40 + 1320 * t);
    int width = lrint(2440 - 2260 * t), height = lrint(1340 - 1280 * t);
    unsigned dx = (2560u << 16) / width, dy = (1440u << 16) / height;
    unsigned a = lrint(255 * (1 - 0.8 * t));
    memcpy(dst, g_page, 2560 * 1440 * 4);
    for (int y = 0; y < height; y++) {
        const uint32_t *src = g_window + ((y * dy) >> 16) * 2560;
        uint32_t *row = dst + (top + y) * 2560 + left;
        for (int x = 0; x < width; x++) {
            uint32_t fg = src[(x * dx) >> 16], bg = row[x];
            if (a == 255) {
                row[x] = fg;
                continue;
            }
            unsigned rb = (bg & 0xff00ff) * (255 - a) + (fg & 0xff00ff) * a;
            unsigned g = (bg & 0xff00) * (255 - a) + (fg & 0xff00) * a;
            row[x] = 0xff000000 | ((rb >> 8) & 0xff00ff) | ((g >> 8) & 0xff00);
        }
    }
}

static bool write_reference(const char *path) {
    FILE *file = fopen(path, "wb");
    if (!file) return false;
    uint32_t *frame = malloc(2560 * 1440 * 4);
    if (!frame) { fclose(file); return false; }
    for (int i = 0; i < 22; i++) {
        animate(frame, i);
        for (int y = 928; y < 1440; y++) {
            uint8_t row[1280];
            for (int x = 0; x < 1280; x++) {
                uint32_t p = frame[y * 2560 + x];
                double luma = 0.2126 * ((p >> 16) & 255) + 0.7152 * ((p >> 8) & 255) + 0.0722 * (p & 255);
                row[x] = lrint(16 + luma * (219.0 / 255));
            }
            fwrite(row, sizeof(row), 1, file);
        }
    }
    free(frame);
    bool ok = !ferror(file);
    return fclose(file) == 0 && ok;
}

static void commit_frame(void) {
    struct shm_buf *b = NULL;
    for (int i = 0; i < NUM_BUFS; i++) {
        if (!g_bufs[i].busy) { b = &g_bufs[i]; break; }
    }
    if (!b) return; // wait for release instead of overwriting a compositor-owned buffer

    uint32_t seq = ++g_seq;
    if (g_window) {
        animate(b->pixels, (seq - 1) % 44);
    } else if (g_page) {
        size_t offset = (seq * (g_text ? 613 : 8) % g_height) * g_width;
        size_t tail = g_width * g_height - offset;
        memcpy(b->pixels, g_page + offset, tail * 4);
        memcpy(b->pixels + tail, g_page, offset * 4);
    }
    uint64_t commit_ns = monotonic_ns();
    // A changing clock barcode alters the encoder's allocation even outside the scored crop.
    // Paint nominal page times across trials. The CSV keeps the real commit.
    uint64_t tag = commit_ns;
    if (g_text || (g_window && !g_continuous)) tag = seq * 900000000ULL;
    else if (g_page && !g_window && g_continuous) tag = seq * 1000000000ULL / 60;
    bc_draw_xrgb8888(b->pixels, g_width, seq, tag);
    b->busy = true;

    wl_surface_attach(g_surface, b->wl_buf, 0, 0);
    wl_surface_damage_buffer(g_surface, 0, 0, g_width, g_height);

    if (use_presentation()) {
        struct pres_ctx *ctx = malloc(sizeof(*ctx));
        if (ctx) {
            ctx->seq = seq;
            ctx->commit_ns = commit_ns;
            ctx->fb = wp_presentation_feedback(g_pres, g_surface);
            wp_presentation_feedback_add_listener(ctx->fb, &g_fb_listener, ctx);
        }
    } else if (g_csv) {
        fprintf(g_csv, "%u,%llu,%llu,0,0\n", seq,
                (unsigned long long)commit_ns, (unsigned long long)commit_ns);
    }

    if (g_continuous && !g_frame_pending) {
        struct wl_callback *cb = wl_surface_frame(g_surface);
        wl_callback_add_listener(cb, &g_frame_listener, NULL);
        g_frame_pending = true;
    }
    wl_surface_commit(g_surface);
}

int main(int argc, char **argv) {
    const char *output_name = "DP-4";
    const char *mode = "continuous";
    const char *csv_path = NULL, *reference = NULL;
    double duration_s = 0.0;
    uint64_t rng = 0;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--output") == 0 && i + 1 < argc) output_name = argv[++i];
        else if (strcmp(argv[i], "--mode") == 0 && i + 1 < argc) mode = argv[++i];
        else if (strcmp(argv[i], "--out") == 0 && i + 1 < argc) csv_path = argv[++i];
        else if (strcmp(argv[i], "--duration") == 0 && i + 1 < argc) duration_s = atof(argv[++i]);
        else if (strcmp(argv[i], "--seed") == 0 && i + 1 < argc) rng = strtoull(argv[++i], NULL, 0);
        else if ((!strcmp(argv[i], "--page") && i + 1 < argc) ||
                 (!strcmp(argv[i], "--window") && i + 2 < argc)) {
            bool window = !strcmp(argv[i], "--window");
            g_width = 2560;
            g_height = 1440;
            FILE *file = fopen(argv[++i], "rb");
            size_t size = g_width * g_height * 4;
            uint32_t *pixels = malloc(size);
            if (!file || !pixels || fread(pixels, 1, size, file) != size) {
                fprintf(stderr, "expected a 2560x1440 XRGB8888 page\n");
                return 1;
            }
            fclose(file);
            if (window) {
                g_window = pixels;
                reference = argv[++i];
            } else g_page = pixels;
        } else {
            fprintf(stderr, "Usage: %s [--output DP-4] [--mode continuous|sparse|text] [--out file.csv] [--duration sec] [--seed N] [--page file [--window file references]]\n", argv[0]);
            return 2;
        }
    }

    if (strcmp(mode, "continuous") == 0) g_continuous = true;
    else if (strcmp(mode, "sparse") == 0) g_continuous = false;
    else if (strcmp(mode, "text") == 0 && g_page && !g_window) {
        g_text = true;
        g_continuous = false;
    }
    else { fprintf(stderr, "invalid --mode: %s\n", mode); return 2; }

    if (g_window && (!g_page || !write_reference(reference))) return 1;
    if (!rng) rng = monotonic_ns() ^ (uint64_t)getpid();

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    struct wl_display *dpy = wl_display_connect(NULL);
    if (!dpy) { fprintf(stderr, "wl_display_connect failed\n"); return 1; }
    struct wl_registry *reg = wl_display_get_registry(dpy);
    wl_registry_add_listener(reg, &g_reg_listener, NULL);
    wl_display_roundtrip(dpy);
    wl_display_roundtrip(dpy);

    if (!g_comp || !g_shm || !g_layer_shell) {
        fprintf(stderr, "missing Wayland globals (compositor/shm/wlr-layer-shell)\n");
        return 1;
    }

    struct wl_output *target = NULL;
    for (int i = 0; i < g_num_outputs; i++) {
        if (strcmp(g_outputs[i].name, output_name) == 0) {
            target = g_outputs[i].output;
            break;
        }
    }
    if (!target) {
        fprintf(stderr, "output '%s' not found; available:", output_name);
        for (int i = 0; i < g_num_outputs; i++) fprintf(stderr, " %s", g_outputs[i].name);
        fprintf(stderr, "\n");
        return 1;
    }

    for (int i = 0; i < NUM_BUFS; i++) {
        if (!create_shm_buf(&g_bufs[i])) { perror("create_shm_buf"); return 1; }
    }

    if (csv_path) {
        g_csv = fopen(csv_path, "w");
        if (!g_csv) { perror("fopen csv"); return 1; }
        setvbuf(g_csv, NULL, _IOLBF, 0);
        fprintf(g_csv, "seq,commit_ns,presented_ns,from_wp_presentation,flags\n");
    }

    g_surface = wl_compositor_create_surface(g_comp);
    struct wl_region *empty = wl_compositor_create_region(g_comp);
    wl_surface_set_input_region(g_surface, empty);
    wl_region_destroy(empty);

    g_layer_surface = zwlr_layer_shell_v1_get_layer_surface(
        g_layer_shell, g_surface, target,
        ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY, "lumen-bench-pattern");
    zwlr_layer_surface_v1_set_size(g_layer_surface, g_width, g_height);
    zwlr_layer_surface_v1_set_anchor(g_layer_surface,
        ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP | ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT);
    zwlr_layer_surface_v1_set_exclusive_zone(g_layer_surface, -1);
    zwlr_layer_surface_v1_set_keyboard_interactivity(
        g_layer_surface, ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE);
    zwlr_layer_surface_v1_add_listener(g_layer_surface, &g_ls_listener, NULL);
    wl_surface_commit(g_surface);

    while (!g_configured && !g_stop) {
        if (wl_display_dispatch(dpy) < 0) { g_stop = 1; break; }
    }
    if (g_stop) return 1;

    fprintf(stdout, "READY output=%s mode=%s presentation=%s\n",
            output_name, mode,
            use_presentation() ? "wp_presentation(CLOCK_MONOTONIC)" : "commit_time");
    fflush(stdout);

    uint64_t start_ns = monotonic_ns();
    uint64_t end_ns = duration_s > 0.0 ? start_ns + (uint64_t)(duration_s * 1e9) : 0;
    uint64_t next_sparse_ns = 0;

    commit_frame();
    if (!g_continuous) {
        uint64_t delay_ms = g_window || g_text ? 900 : 200 + (xorshift64(&rng) % 301);
        next_sparse_ns = monotonic_ns() + delay_ms * 1000000ULL;
    }

    int wl_fd = wl_display_get_fd(dpy);
    while (!g_stop) {
        while (wl_display_prepare_read(dpy) != 0) {
            if (wl_display_dispatch_pending(dpy) < 0) { g_stop = 1; break; }
        }
        if (g_stop) break;
        if (wl_display_flush(dpy) < 0 && errno != EAGAIN) {
            wl_display_cancel_read(dpy);
            break;
        }

        uint64_t now = monotonic_ns();
        if (end_ns && now >= end_ns) { wl_display_cancel_read(dpy); break; }

        int timeout_ms = 50;
        if (!g_continuous && next_sparse_ns > now) {
            uint64_t rem = (next_sparse_ns - now) / 1000000ULL;
            if ((int)rem < timeout_ms) timeout_ms = (int)rem;
        } else if (!g_continuous) {
            timeout_ms = 0;
        }

        struct pollfd pfd = { .fd = wl_fd, .events = POLLIN };
        int ret = poll(&pfd, 1, timeout_ms);
        if (ret > 0 && (pfd.revents & POLLIN)) {
            if (wl_display_read_events(dpy) < 0) break;
            if (wl_display_dispatch_pending(dpy) < 0) break;
        } else {
            wl_display_cancel_read(dpy);
        }

        now = monotonic_ns();
        if (end_ns && now >= end_ns) break;
        if (!g_continuous && now >= next_sparse_ns) {
            commit_frame();
            uint64_t delay_ms = g_window || g_text ? 900 : 200 + (xorshift64(&rng) % 301);
            next_sparse_ns = now + delay_ms * 1000000ULL;
        }
    }

    wl_display_roundtrip(dpy);
    if (g_csv) fclose(g_csv);
    zwlr_layer_surface_v1_destroy(g_layer_surface);
    wl_surface_destroy(g_surface);
    for (int i = 0; i < NUM_BUFS; i++) {
        wl_buffer_destroy(g_bufs[i].wl_buf);
        munmap(g_bufs[i].pixels, g_bufs[i].size);
    }
    wl_display_disconnect(dpy);
    free(g_page);
    free(g_window);
    return 0;
}
