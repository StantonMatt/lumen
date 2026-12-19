#define _GNU_SOURCE
#include "barcode.h"

#include <arpa/inet.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/pixfmt.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static struct {
    AVCodecContext *dec;
    AVBufferRef *hw_ctx;
    AVPacket *pkt;
    AVFrame *frame;
    AVFrame *sw_frame;
    uint8_t *pkt_buf;
    size_t pkt_cap;
    bool use_cuda;
    bool want_sw;
    int src_w, src_h;
    FILE *csv, *samples;
    uint64_t next_sample;
    uint64_t frames_rx;
    uint64_t frames_dec;
    uint64_t bc_ok;
    uint64_t bc_fail;
} g_dec;

static enum AVPixelFormat get_cuda_fmt(AVCodecContext *ctx, const enum AVPixelFormat *fmts) {
    (void)ctx;
    for (const enum AVPixelFormat *p = fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_CUDA) return AV_PIX_FMT_CUDA;
    }
    return fmts[0];
}

static int decoder_setup(void) {
    const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_HEVC);
    if (!codec) { fprintf(stderr, "avcodec_find_decoder failed\n"); return -1; }
    g_dec.dec = avcodec_alloc_context3(codec);
    if (!g_dec.dec) return -1;
    g_dec.dec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    g_dec.dec->thread_count = 1;

    g_dec.use_cuda = false;
    if (!g_dec.want_sw &&
        av_hwdevice_ctx_create(&g_dec.hw_ctx, AV_HWDEVICE_TYPE_CUDA, NULL, NULL, 0) == 0) {
        g_dec.dec->hw_device_ctx = av_buffer_ref(g_dec.hw_ctx);
        g_dec.dec->get_format = get_cuda_fmt;
        g_dec.use_cuda = true;
    } else {
        g_dec.dec->thread_type = FF_THREAD_SLICE;
    }

    if (avcodec_open2(g_dec.dec, codec, NULL) < 0) {
        fprintf(stderr, "avcodec_open2 failed\n");
        return -1;
    }
    g_dec.pkt = av_packet_alloc();
    g_dec.frame = av_frame_alloc();
    g_dec.sw_frame = av_frame_alloc();
    fprintf(stderr, "decoder: %s (%s)\n", codec->name, g_dec.use_cuda ? "CUDA/NVDEC" : "CPU");
    return 0;
}

static void decoder_cleanup(void) {
    av_frame_free(&g_dec.sw_frame);
    av_frame_free(&g_dec.frame);
    av_packet_free(&g_dec.pkt);
    avcodec_free_context(&g_dec.dec);
    av_buffer_unref(&g_dec.hw_ctx);
    free(g_dec.pkt_buf);
    g_dec.pkt_buf = NULL;
    g_dec.pkt_cap = 0;
}

static bool reserve_packet(size_t length) {
    size_t need = length + AV_INPUT_BUFFER_PADDING_SIZE;
    if (need > g_dec.pkt_cap) {
        uint8_t *p = realloc(g_dec.pkt_buf, need);
        if (!p) return false;
        g_dec.pkt_buf = p;
        g_dec.pkt_cap = need;
    }
    return true;
}

static void decode_packet(int length, uint32_t number, uint64_t rx_ns) {
    g_dec.frames_rx++;
    memset(g_dec.pkt_buf + length, 0, AV_INPUT_BUFFER_PADDING_SIZE);
    av_packet_unref(g_dec.pkt);
    g_dec.pkt->data = g_dec.pkt_buf;
    g_dec.pkt->size = length;

    if (avcodec_send_packet(g_dec.dec, g_dec.pkt) < 0) return;

    int rc = avcodec_receive_frame(g_dec.dec, g_dec.frame);
    if (rc < 0) return;

    AVFrame *f = g_dec.frame;
    if (g_dec.samples && g_dec.use_cuda && f->format != AV_PIX_FMT_CUDA) {
        fprintf(stderr, "decoder fell back to software during sampling\n");
        exit(1);
    }
    if (f->format == AV_PIX_FMT_CUDA) {
        av_frame_unref(g_dec.sw_frame);
        if (av_hwframe_transfer_data(g_dec.sw_frame, f, 0) < 0) {
            av_frame_unref(g_dec.frame);
            return;
        }
        f = g_dec.sw_frame;
    }
    uint64_t dec_ns = monotonic_ns();
    g_dec.frames_dec++;

    int luma_mode = 0;
    if (f->format == AV_PIX_FMT_P010LE) luma_mode = 1;
    else if (f->format == AV_PIX_FMT_YUV420P10LE) luma_mode = 2;

    double sx = g_dec.src_w > 0 ? (double)f->width / (double)g_dec.src_w : 1.0;
    double sy = g_dec.src_h > 0 ? (double)f->height / (double)g_dec.src_h : 1.0;

    uint32_t seq = 0;
    uint64_t bc_ns = 0;
    int ok = bc_decode_luma(f->data[0], f->linesize[0], f->width, f->height,
                            luma_mode, sx, sy, &seq, &bc_ns);
    if (ok) g_dec.bc_ok++; else g_dec.bc_fail++;

    if (g_dec.csv) {
        int type = !!(g_dec.frame->flags & AV_FRAME_FLAG_KEY);
        fprintf(g_dec.csv, "%u,%d,%d,%llu,0,%llu,%d,%u,%llu\n",
                number, type, length, (unsigned long long)rx_ns,
                (unsigned long long)dec_ns, ok, seq, (unsigned long long)bc_ns);
    }
    // Offline scoring uses the barcode to reconstruct this scrolling text crop.
    if (g_dec.samples && ok && (dec_ns >= g_dec.next_sample || getenv("LUMEN_SAMPLE_ALL"))) {
        g_dec.next_sample = dec_ns + 250000000;
        if (luma_mode || f->width != 2560 || f->height != 1440 ||
            fwrite(&seq, sizeof(seq), 1, g_dec.samples) != 1) {
            fprintf(stderr, "expected 1440p 8-bit samples and writable output\n");
            exit(1);
        }
        for (int y = 928; y < 1440; y++)
            if (fwrite(f->data[0] + y * f->linesize[0], 1, 1280, g_dec.samples) != 1280)
                exit(1);
    }
    av_frame_unref(g_dec.frame);
}

static bool open_csv(const char *path) {
    if (!path) return true;
    g_dec.csv = fopen(path, "w");
    if (!g_dec.csv) { perror("fopen out"); return false; }
    setvbuf(g_dec.csv, NULL, _IOLBF, 0);
    fprintf(g_dec.csv, "frame_num,frame_type,bytes,rx_done_ns,host_proc_0p1ms,"
            "decode_done_ns,bc_ok,bc_seq,bc_commit_ns\n");
    return true;
}

/* Native receiver pipe: big-endian length and frame number, then one Annex B HEVC AU. */
static int native_probe(void) {
    if (decoder_setup()) return 1;
    fprintf(stderr, "start_ns=%llu\n", (unsigned long long)monotonic_ns());
    const char *path = getenv("LUMEN_BENCH_UNITS");
    FILE *units = path ? fopen(path, "wb") : NULL;
    if (path && !units) { perror("units"); return 1; }
    int status = 0;
    for (;;) {
        uint32_t header[2];
        size_t n = fread(header, 1, sizeof(header), stdin);
        if (!n && feof(stdin)) break;
        uint32_t length = n == sizeof(header) ? ntohl(header[0]) : 0;
        if (!length || length > 16 * 1024 * 1024 || !reserve_packet(length) ||
            fread(g_dec.pkt_buf, 1, length, stdin) != length) {
            fprintf(stderr, "invalid or incomplete native frame\n");
            status = 1;
            break;
        }
        uint64_t before = g_dec.frames_dec;
        uint64_t received = monotonic_ns();
        decode_packet((int)length, ntohl(header[1]), received);
        if (putchar(g_dec.frames_dec != before) == EOF || fflush(stdout)) {
            status = 1;
            break;
        }
        // Only the supplemental fast link replays the same synthetic access units on both GPUs.
        if (units && (fwrite(&received, sizeof(received), 1, units) != 1 ||
                      fwrite(header, sizeof(header), 1, units) != 1 ||
                      fwrite(g_dec.pkt_buf, 1, length, units) != length)) {
            status = 1;
            break;
        }
    }
    if (units && fclose(units)) status = 1;
    if (!g_dec.frames_dec) status = 1;
    decoder_cleanup();
    if (g_dec.csv && fclose(g_dec.csv)) status = 1;
    if (g_dec.samples && fclose(g_dec.samples)) status = 1;
    return status;
}

int main(int argc, char **argv) {
    const char *out_path = NULL;

    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--native")) continue;
        else if (!strcmp(argv[i], "--sw-decode")) g_dec.want_sw = true;
        else if (!strcmp(argv[i], "--out") && i + 1 < argc) out_path = argv[++i];
        else if (!strcmp(argv[i], "--width") && i + 1 < argc) i++;
        else if (!strcmp(argv[i], "--height") && i + 1 < argc) i++;
        else if (!strcmp(argv[i], "--fps") && i + 1 < argc) i++;
        else if (!strcmp(argv[i], "--src-width") && i + 1 < argc) g_dec.src_w = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--src-height") && i + 1 < argc) g_dec.src_h = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--link-samples") && i + 1 < argc) {
            g_dec.samples = fopen(argv[++i], "wb");
            if (!g_dec.samples) { perror("link samples"); return 1; }
        } else {
            fprintf(stderr, "Usage: %s [--native] [--sw-decode] [--out file.csv] "
                    "[--link-samples file] [--width W] [--height H] [--fps N] "
                    "[--src-width W] [--src-height H]\n", argv[0]);
            return 2;
        }
    }

    if (!open_csv(out_path)) return 1;
    return native_probe();
}
