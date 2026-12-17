#define _GNU_SOURCE
#include "barcode.h"
#include "Limelight.h"

#include <arpa/inet.h>
#include <curl/curl.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixfmt.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/rand.h>
#include <openssl/sha.h>
#include <openssl/x509.h>
#include <opus/opus_multistream.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop = 0;
static volatile sig_atomic_t g_terminated = 0;

static void on_sig(int sig) { (void)sig; g_stop = 1; }

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void to_hex(const uint8_t *in, size_t n, char *out) {
    static const char h[] = "0123456789abcdef";
    for (size_t i = 0; i < n; i++) {
        out[2 * i] = h[in[i] >> 4];
        out[2 * i + 1] = h[in[i] & 0xF];
    }
    out[2 * n] = '\0';
}

static size_t from_hex(const char *hex, uint8_t *out, size_t max_out) {
    size_t len = strlen(hex) / 2;
    if (len > max_out) len = max_out;
    for (size_t i = 0; i < len; i++) {
        unsigned v = 0;
        sscanf(hex + 2 * i, "%2x", &v);
        out[i] = (uint8_t)v;
    }
    return len;
}

/* --- Minimal XML tag extractor --- */
static bool xml_get(const char *xml, const char *tag, char *out, size_t cap) {
    char open[64], close[64];
    snprintf(open, sizeof(open), "<%s>", tag);
    snprintf(close, sizeof(close), "</%s>", tag);
    const char *p = strstr(xml, open);
    if (!p) return false;
    p += strlen(open);
    const char *q = strstr(p, close);
    if (!q) return false;
    size_t n = (size_t)(q - p);
    if (n >= cap) n = cap - 1;
    memcpy(out, p, n);
    out[n] = '\0';
    return true;
}

/* --- HTTP helper --- */
struct buf { char *data; size_t len; size_t cap; };
static size_t write_cb(void *ptr, size_t sz, size_t nm, void *ud) {
    struct buf *b = ud;
    size_t add = sz * nm;
    if (b->len + add + 1 > b->cap) {
        size_t ncap = (b->cap ? b->cap * 2 : 4096) + add;
        char *p = realloc(b->data, ncap);
        if (!p) return 0;
        b->data = p; b->cap = ncap;
    }
    memcpy(b->data + b->len, ptr, add);
    b->len += add;
    b->data[b->len] = '\0';
    return add;
}

static char *http_get(const char *url, const char *cert_path, const char *key_path, long timeout_s) {
    CURL *c = curl_easy_init();
    if (!c) return NULL;
    struct buf b = {0};
    curl_easy_setopt(c, CURLOPT_URL, url);
    curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, write_cb);
    curl_easy_setopt(c, CURLOPT_WRITEDATA, &b);
    curl_easy_setopt(c, CURLOPT_TIMEOUT, timeout_s);
    curl_easy_setopt(c, CURLOPT_CONNECTTIMEOUT, 10L);
    curl_easy_setopt(c, CURLOPT_SSL_VERIFYPEER, 0L);
    curl_easy_setopt(c, CURLOPT_SSL_VERIFYHOST, 0L);
    if (cert_path && key_path) {
        curl_easy_setopt(c, CURLOPT_SSLCERT, cert_path);
        curl_easy_setopt(c, CURLOPT_SSLKEY, key_path);
    }
    CURLcode rc = curl_easy_perform(c);
    curl_easy_cleanup(c);
    if (rc != CURLE_OK) {
        fprintf(stderr, "http_get failed (%s): %s\n", curl_easy_strerror(rc), url);
        free(b.data);
        return NULL;
    }
    return b.data ? b.data : strdup("");
}

static void mkdir_p(const char *path) {
    char tmp[512];
    snprintf(tmp, sizeof(tmp), "%s", path);
    for (char *p = tmp + 1; *p; p++) {
        if (*p == '/') { *p = '\0'; mkdir(tmp, 0700); *p = '/'; }
    }
    mkdir(tmp, 0700);
}

/* --- Client identity & GameStream v7 pairing --- */
static bool ensure_identity(const char *dir, char *cert_path, char *key_path,
                            char *uid, size_t path_cap) {
    mkdir_p(dir);
    snprintf(cert_path, path_cap, "%s/client.pem", dir);
    snprintf(key_path, path_cap, "%s/client.key", dir);
    char uid_path[600];
    snprintf(uid_path, sizeof(uid_path), "%s/uniqueid.txt", dir);

    FILE *f = fopen(uid_path, "r");
    if (f) {
        if (!fgets(uid, 32, f)) uid[0] = '\0';
        fclose(f);
        uid[strcspn(uid, "\r\n")] = '\0';
    } else {
        uint8_t r[8];
        RAND_bytes(r, sizeof(r));
        to_hex(r, sizeof(r), uid);
        f = fopen(uid_path, "w");
        if (!f) return false;
        fprintf(f, "%s\n", uid);
        fclose(f);
    }

    if (access(cert_path, R_OK) == 0 && access(key_path, R_OK) == 0) return true;

    EVP_PKEY *pkey = EVP_RSA_gen(2048);
    if (!pkey) return false;
    X509 *x = X509_new();
    X509_set_version(x, 2);
    ASN1_INTEGER_set(X509_get_serialNumber(x), 1);
    X509_gmtime_adj(X509_get_notBefore(x), 0);
    X509_gmtime_adj(X509_get_notAfter(x), 315360000L);
    X509_set_pubkey(x, pkey);
    X509_NAME *name = X509_get_subject_name(x);
    X509_NAME_add_entry_by_txt(name, "CN", MBSTRING_ASC,
                               (const unsigned char *)"NVIDIA GameStream Client", -1, -1, 0);
    X509_set_issuer_name(x, name);
    bool ok = X509_sign(x, pkey, EVP_sha256()) > 0;
    if (ok) {
        FILE *cf = fopen(cert_path, "w"), *kf = fopen(key_path, "w");
        ok = cf && kf && PEM_write_X509(cf, x) &&
             PEM_write_PrivateKey(kf, pkey, NULL, NULL, 0, NULL, NULL);
        if (cf) fclose(cf);
        if (kf) fclose(kf);
    }
    X509_free(x);
    EVP_PKEY_free(pkey);
    return ok;
}

static bool aes128_ecb(const uint8_t key[16], const uint8_t *in, size_t len,
                       uint8_t *out, int enc) {
    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    int outl = 0, tmpl = 0;
    bool ok = ctx &&
              EVP_CipherInit_ex(ctx, EVP_aes_128_ecb(), NULL, key, NULL, enc) == 1 &&
              EVP_CIPHER_CTX_set_padding(ctx, 0) == 1 &&
              EVP_CipherUpdate(ctx, out, &outl, in, (int)len) == 1 &&
              EVP_CipherFinal_ex(ctx, out + outl, &tmpl) == 1;
    EVP_CIPHER_CTX_free(ctx);
    return ok;
}

static bool pair_host(const char *host, int http_port, int https_port,
                      const char *uid, const char *cert_path, const char *key_path,
                      const char *pin_opt) {
    char pin[8];
    if (pin_opt && strlen(pin_opt) == 4) {
        snprintf(pin, sizeof(pin), "%s", pin_opt);
    } else {
        uint8_t r[2];
        RAND_bytes(r, sizeof(r));
        snprintf(pin, sizeof(pin), "%04u", (((unsigned)r[0] << 8) | r[1]) % 10000u);
    }

    /* Read client PEM + load X509 + private key */
    FILE *cf = fopen(cert_path, "rb"), *kf = fopen(key_path, "rb");
    if (!cf || !kf) { if (cf) fclose(cf); if (kf) fclose(kf); return false; }
    fseek(cf, 0, SEEK_END); long clen = ftell(cf); rewind(cf);
    uint8_t *pem = malloc((size_t)clen + 1);
    size_t nread = fread(pem, 1, (size_t)clen, cf);
    pem[nread] = '\0';
    rewind(cf);
    X509 *client_x509 = PEM_read_X509(cf, NULL, NULL, NULL);
    EVP_PKEY *client_key = PEM_read_PrivateKey(kf, NULL, NULL, NULL);
    fclose(cf); fclose(kf);
    if (!client_x509 || !client_key) { free(pem); return false; }

    uint8_t salt[16];
    RAND_bytes(salt, sizeof(salt));
    char salt_hex[33];
    to_hex(salt, sizeof(salt), salt_hex);

    uint8_t salt_pin[20], aes_hash[32];
    memcpy(salt_pin, salt, 16);
    memcpy(salt_pin + 16, pin, 4);
    SHA256(salt_pin, sizeof(salt_pin), aes_hash);
    uint8_t aes_key[16];
    memcpy(aes_key, aes_hash, 16);

    char *pem_hex = malloc(nread * 2 + 1);
    to_hex(pem, nread, pem_hex);
    free(pem);

    /* Print PIN before Step 1 blocks waiting for host PIN entry */
    fprintf(stdout, "PIN: %s\n", pin);
    fflush(stdout);

    size_t url_cap = nread * 2 + 512;
    char *url = malloc(url_cap);
    snprintf(url, url_cap,
             "http://%s:%d/pair?uniqueid=%s&devicename=roth&updateState=1"
             "&phrase=getservercert&salt=%s&clientcert=%s",
             host, http_port, uid, salt_hex, pem_hex);
    free(pem_hex);

    char *resp = http_get(url, NULL, NULL, 90);
    free(url);
    if (!resp) goto fail;

    char paired[16] = {0}, plaincert[8192] = {0};
    if (!xml_get(resp, "paired", paired, sizeof(paired)) || strcmp(paired, "1") != 0 ||
        !xml_get(resp, "plaincert", plaincert, sizeof(plaincert))) {
        fprintf(stderr, "pair step 1 failed: %s\n", resp);
        free(resp);
        goto fail;
    }
    free(resp);

    /* Step 2: client challenge */
    uint8_t client_chal[16], enc_chal[16];
    RAND_bytes(client_chal, sizeof(client_chal));
    aes128_ecb(aes_key, client_chal, 16, enc_chal, 1);
    char chal_hex[33], step_url[2048];
    to_hex(enc_chal, 16, chal_hex);
    snprintf(step_url, sizeof(step_url),
             "http://%s:%d/pair?uniqueid=%s&devicename=roth&updateState=1&clientchallenge=%s",
             host, http_port, uid, chal_hex);
    resp = http_get(step_url, NULL, NULL, 15);
    if (!resp) goto fail;
    char chal_resp_hex[256] = {0};
    if (!xml_get(resp, "challengeresponse", chal_resp_hex, sizeof(chal_resp_hex))) {
        fprintf(stderr, "pair step 2 failed: %s\n", resp);
        free(resp); goto fail;
    }
    free(resp);

    uint8_t enc_srv_resp[64], dec_srv_resp[64];
    size_t srv_resp_len = from_hex(chal_resp_hex, enc_srv_resp, sizeof(enc_srv_resp));
    if (srv_resp_len < 48) goto fail;
    aes128_ecb(aes_key, enc_srv_resp, 48, dec_srv_resp, 0);
    const uint8_t *srv_chal = dec_srv_resp + 32; /* 16 bytes */

    /* Step 3: server challenge response */
    uint8_t client_secret[16];
    RAND_bytes(client_secret, sizeof(client_secret));
    const ASN1_BIT_STRING *csig = NULL;
    X509_get0_signature(&csig, NULL, client_x509);
    EVP_MD_CTX *hctx = EVP_MD_CTX_new();
    uint8_t resp_hash[32], enc_resp_hash[32];
    unsigned hlen = 0;
    EVP_DigestInit_ex(hctx, EVP_sha256(), NULL);
    EVP_DigestUpdate(hctx, srv_chal, 16);
    EVP_DigestUpdate(hctx, csig->data, (size_t)csig->length);
    EVP_DigestUpdate(hctx, client_secret, 16);
    EVP_DigestFinal_ex(hctx, resp_hash, &hlen);
    EVP_MD_CTX_free(hctx);

    aes128_ecb(aes_key, resp_hash, 32, enc_resp_hash, 1);
    char rhash_hex[65];
    to_hex(enc_resp_hash, 32, rhash_hex);
    snprintf(step_url, sizeof(step_url),
             "http://%s:%d/pair?uniqueid=%s&devicename=roth&updateState=1&serverchallengeresp=%s",
             host, http_port, uid, rhash_hex);
    resp = http_get(step_url, NULL, NULL, 15);
    if (!resp) goto fail;
    if (!xml_get(resp, "paired", paired, sizeof(paired)) || strcmp(paired, "1") != 0) {
        fprintf(stderr, "pair step 3 failed: %s\n", resp);
        free(resp); goto fail;
    }
    free(resp);

    /* Step 4: client pairing secret (16B secret + RSA-SHA256 sig) */
    uint8_t secret_sig[512];
    memcpy(secret_sig, client_secret, 16);
    size_t sig_len = sizeof(secret_sig) - 16;
    EVP_MD_CTX *sctx = EVP_MD_CTX_new();
    bool sig_ok = sctx &&
                  EVP_DigestSignInit(sctx, NULL, EVP_sha256(), NULL, client_key) == 1 &&
                  EVP_DigestSignUpdate(sctx, client_secret, 16) == 1 &&
                  EVP_DigestSignFinal(sctx, secret_sig + 16, &sig_len) == 1;
    EVP_MD_CTX_free(sctx);
    if (!sig_ok) goto fail;

    char psec_hex[1025];
    to_hex(secret_sig, 16 + sig_len, psec_hex);
    snprintf(step_url, sizeof(step_url),
             "http://%s:%d/pair?uniqueid=%s&devicename=roth&updateState=1&clientpairingsecret=%s",
             host, http_port, uid, psec_hex);
    resp = http_get(step_url, NULL, NULL, 15);
    if (!resp) goto fail;
    if (!xml_get(resp, "paired", paired, sizeof(paired)) || strcmp(paired, "1") != 0) {
        fprintf(stderr, "pair step 4 failed: %s\n", resp);
        free(resp); goto fail;
    }
    free(resp);

    /* Step 5: HTTPS pairchallenge */
    snprintf(step_url, sizeof(step_url),
             "https://%s:%d/pair?uniqueid=%s&devicename=roth&updateState=1&phrase=pairchallenge",
             host, https_port, uid);
    resp = http_get(step_url, cert_path, key_path, 15);
    if (!resp) goto fail;
    bool ok = xml_get(resp, "paired", paired, sizeof(paired)) && strcmp(paired, "1") == 0;
    if (!ok) fprintf(stderr, "pair step 5 failed: %s\n", resp);
    free(resp);
    X509_free(client_x509);
    EVP_PKEY_free(client_key);
    return ok;

fail:
    X509_free(client_x509);
    EVP_PKEY_free(client_key);
    return false;
}

static bool find_app_id(const char *xml, const char *want_title, char *id_out, size_t cap) {
    const char *p = xml;
    char first_id[32] = {0};
    while ((p = strstr(p, "<App>")) != NULL) {
        const char *end = strstr(p, "</App>");
        if (!end) break;
        size_t len = (size_t)(end - p);
        char *blk = strndup(p, len);
        char title[128] = {0}, id[32] = {0};
        xml_get(blk, "AppTitle", title, sizeof(title));
        xml_get(blk, "ID", id, sizeof(id));
        free(blk);
        if (!first_id[0] && id[0]) snprintf(first_id, sizeof(first_id), "%s", id);
        if (strcasecmp(title, want_title) == 0 && id[0]) {
            snprintf(id_out, cap, "%s", id);
            return true;
        }
        p = end + 6;
    }
    if (first_id[0]) { snprintf(id_out, cap, "%s", first_id); return true; }
    return false;
}

/* --- FFmpeg decoder & Moonlight callbacks --- */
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

static int dr_setup(int videoFormat, int width, int height, int redrawRate, void *ctx, int flags) {
    (void)width; (void)height; (void)redrawRate; (void)ctx; (void)flags;
    enum AVCodecID cid = AV_CODEC_ID_HEVC;
    if (videoFormat & VIDEO_FORMAT_MASK_H264) cid = AV_CODEC_ID_H264;
    else if (videoFormat & VIDEO_FORMAT_MASK_AV1) cid = AV_CODEC_ID_AV1;

    const AVCodec *codec = avcodec_find_decoder(cid);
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

static void dr_cleanup(void) {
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

static int decode_packet(int length, uint32_t number, int type, unsigned host_latency, uint64_t rx_ns) {
    g_dec.frames_rx++;
    memset(g_dec.pkt_buf + length, 0, AV_INPUT_BUFFER_PADDING_SIZE);
    av_packet_unref(g_dec.pkt);
    g_dec.pkt->data = g_dec.pkt_buf;
    g_dec.pkt->size = length;

    if (avcodec_send_packet(g_dec.dec, g_dec.pkt) < 0) return DR_NEED_IDR;

    int rc = avcodec_receive_frame(g_dec.dec, g_dec.frame);
    if (rc == AVERROR(EAGAIN)) return DR_OK;
    if (rc < 0) return DR_NEED_IDR;

    AVFrame *f = g_dec.frame;
    if (g_dec.samples && g_dec.use_cuda && f->format != AV_PIX_FMT_CUDA) {
        fprintf(stderr, "decoder fell back to software during sampling\n");
        exit(1);
    }
    if (f->format == AV_PIX_FMT_CUDA) {
        av_frame_unref(g_dec.sw_frame);
        if (av_hwframe_transfer_data(g_dec.sw_frame, f, 0) < 0) {
            av_frame_unref(g_dec.frame);
            return DR_OK;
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
        if (type < 0) type = !!(g_dec.frame->flags & AV_FRAME_FLAG_KEY);
        fprintf(g_dec.csv, "%u,%d,%d,%llu,%u,%llu,%d,%u,%llu\n",
                number, type, length, (unsigned long long)rx_ns, host_latency,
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
    return DR_OK;
}

static int dr_submit(PDECODE_UNIT du) {
    uint64_t rx_ns = monotonic_ns();
    if (!reserve_packet(du->fullLength)) return DR_NEED_IDR;
    size_t off = 0;
    for (PLENTRY e = du->bufferList; e; e = e->next) {
        memcpy(g_dec.pkt_buf + off, e->data, (size_t)e->length);
        off += (size_t)e->length;
    }
    return decode_packet((int)off, du->frameNumber, du->frameType, du->frameHostProcessingLatency, rx_ns);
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

/* Native receiver pipe: big-endian length and frame number, then one Annex B AU. */
static int native_probe(int width, int height, int fps) {
    if (dr_setup(VIDEO_FORMAT_H265, width, height, fps, NULL, 0)) return 1;
    fprintf(stderr, "start_ns=%llu\n", (unsigned long long)monotonic_ns());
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
        // Moonlight accepts EAGAIN, but the native receiver needs a decoded frame.
        uint64_t before = g_dec.frames_dec;
        decode_packet(length, ntohl(header[1]), -1, 0, monotonic_ns());
        if (putchar(g_dec.frames_dec != before) == EOF || fflush(stdout)) {
            status = 1;
            break;
        }
    }
    if (!g_dec.frames_dec) status = 1;
    dr_cleanup();
    if (g_dec.csv && fclose(g_dec.csv)) status = 1;
    if (g_dec.samples && fclose(g_dec.samples)) status = 1;
    return status;
}

/* Audio: decode with libopus; count packets, losses (PLC calls), errors and arrival gaps. */
static struct {
    OpusMSDecoder *dec;
    int frame;
    uint64_t packets, lost, errors, gaps_15ms, gaps_50ms, last_ns, max_gap_ns;
    float peak;
} g_aud;

static int ar_init(int c, const POPUS_MULTISTREAM_CONFIGURATION o, void *ctx, int f) {
    (void)c; (void)ctx; (void)f;
    int err;
    g_aud.frame = o->samplesPerFrame;
    g_aud.dec = opus_multistream_decoder_create(o->sampleRate, o->channelCount, o->streams,
                                                o->coupledStreams, o->mapping, &err);
    return err == OPUS_OK ? 0 : -1;
}
static void ar_noop(void) {}
static void ar_cleanup(void) {
    if (g_aud.dec) opus_multistream_decoder_destroy(g_aud.dec);
    g_aud.dec = NULL;
}
static void ar_play(char *d, int len) {
    uint64_t now = monotonic_ns();
    if (g_aud.last_ns) {
        uint64_t gap = now - g_aud.last_ns;
        if (gap > g_aud.max_gap_ns) g_aud.max_gap_ns = gap;
        if (gap > 15000000ull) g_aud.gaps_15ms++;
        if (gap > 50000000ull) g_aud.gaps_50ms++;
    }
    g_aud.last_ns = now;
    float pcm[480 * 8];
    int n = opus_multistream_decode_float(g_aud.dec, (const unsigned char *)d, len, pcm, g_aud.frame, 0);
    if (!d || len == 0) g_aud.lost++;
    else if (n < 0) g_aud.errors++;
    else g_aud.packets++;
    for (int i = 0; n > 0 && i < n * 2; i++)
        if (pcm[i] > g_aud.peak || -pcm[i] > g_aud.peak) g_aud.peak = pcm[i] > 0 ? pcm[i] : -pcm[i];
}

/* --input-test: a scripted sequence of input events over the control channel. Leaves Left Shift
 * and the middle button held, for the host to release when the session ends. */
static int g_width, g_height;
static void step(const char *what, int rc) {
    fprintf(stderr, "input: %s -> %d\n", what, rc);
    struct timespec sl = { .tv_sec = 0, .tv_nsec = 300000000L };
    nanosleep(&sl, NULL);
}
static void *input_test(void *arg) {
    (void)arg;
    struct timespec sl = { .tv_sec = 3, .tv_nsec = 0 };
    nanosleep(&sl, NULL);
    step("key A down", LiSendKeyboardEvent(0x8000 | 0x41, KEY_ACTION_DOWN, 0));
    step("key A up", LiSendKeyboardEvent(0x8000 | 0x41, KEY_ACTION_UP, 0));
    step("text \"Hi!\"", LiSendUtf8TextEvent("Hi!", 3));
    step("absolute 100,200", LiSendMousePositionEvent(100, 200, g_width, g_height));
    step("relative +10,-5", LiSendMouseMoveEvent(10, -5));
    step("left press", LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_LEFT));
    step("left release", LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_LEFT));
    step("right press", LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_RIGHT));
    step("right release", LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, BUTTON_RIGHT));
    step("scroll up 1", LiSendScrollEvent(1));
    step("scroll down 30/120", LiSendHighResScrollEvent(-30));
    step("scroll right 1", LiSendHScrollEvent(1));
    step("absolute far corner", LiSendMousePositionEvent(g_width - 1, g_height - 1, g_width, g_height));
    step("hold left shift", LiSendKeyboardEvent(0x8000 | 0xA0, KEY_ACTION_DOWN, 0));
    step("hold middle", LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, BUTTON_MIDDLE));
    return NULL;
}
static void cl_stage_fail(int st, int err) {
    fprintf(stderr, "stage failed: %s (%d)\n", LiGetStageName(st), err);
}
static void cl_terminated(int err) {
    fprintf(stderr, "connection terminated: %d\n", err);
    g_terminated = 1;
}
static void cl_log(const char *fmt, ...) { (void)fmt; }

int main(int argc, char **argv) {
    const char *host = "127.0.0.1";
    int http_port = 48989, width = 1920, height = 1080, fps = 60, bitrate = 20000;
    double duration_s = 60.0;
    const char *codec = "hevc", *out_path = NULL, *app_name = "Desktop";
    const char *pin_opt = NULL;
    char state_dir[512];
    const char *home = getenv("HOME");
    snprintf(state_dir, sizeof(state_dir), "%s/.cache/agent-scratch/lumen/bench/probe-state",
             home ? home : "/tmp");
    bool pair_only = false, encrypt_audio = false, input = false, native = false;

    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--host") && i + 1 < argc) host = argv[++i];
        else if (!strcmp(argv[i], "--port") && i + 1 < argc) http_port = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--width") && i + 1 < argc) width = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--height") && i + 1 < argc) height = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--fps") && i + 1 < argc) fps = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--bitrate") && i + 1 < argc) bitrate = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--codec") && i + 1 < argc) codec = argv[++i];
        else if (!strcmp(argv[i], "--duration") && i + 1 < argc) duration_s = atof(argv[++i]);
        else if (!strcmp(argv[i], "--out") && i + 1 < argc) out_path = argv[++i];
        else if (!strcmp(argv[i], "--state-dir") && i + 1 < argc)
            snprintf(state_dir, sizeof(state_dir), "%s", argv[++i]);
        else if (!strcmp(argv[i], "--app") && i + 1 < argc) app_name = argv[++i];
        else if (!strcmp(argv[i], "--pin") && i + 1 < argc) pin_opt = argv[++i];
        else if (!strcmp(argv[i], "--src-width") && i + 1 < argc) g_dec.src_w = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--src-height") && i + 1 < argc) g_dec.src_h = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--sw-decode")) g_dec.want_sw = true;
        else if (!strcmp(argv[i], "--native")) native = true;
        else if (!strcmp(argv[i], "--pair-only")) pair_only = true;
        else if (!strcmp(argv[i], "--encrypt-audio")) encrypt_audio = true;
        else if (!strcmp(argv[i], "--input-test")) input = true;
        else if (!strcmp(argv[i], "--link-samples") && i + 1 < argc) {
            g_dec.samples = fopen(argv[++i], "wb");
            if (!g_dec.samples) { perror("link samples"); return 1; }
        }
        else {
            fprintf(stderr, "Usage: %s [--host 127.0.0.1] [--port 48989] [--width 1920] "
                    "[--height 1080] [--fps 60] [--bitrate 20000] [--codec h264|hevc|av1] "
                    "[--duration 60] [--out file.csv] [--state-dir dir] [--pin 1234] "
                    "[--app Desktop] [--sw-decode] [--pair-only] [--encrypt-audio] "
                    "[--input-test] [--link-samples file] [--native]\n", argv[0]);
            return 2;
        }
    }

    int video_fmt = VIDEO_FORMAT_H265;
    if (!strcasecmp(codec, "h264")) video_fmt = VIDEO_FORMAT_H264;
    else if (!strcasecmp(codec, "hevc") || !strcasecmp(codec, "h265")) video_fmt = VIDEO_FORMAT_H265;
    else if (!strcasecmp(codec, "av1")) video_fmt = VIDEO_FORMAT_AV1_MAIN8;
    else { fprintf(stderr, "unknown codec: %s\n", codec); return 2; }

    if (native) {
        if (video_fmt != VIDEO_FORMAT_H265 || !open_csv(out_path)) return 1;
        return native_probe(width, height, fps);
    }

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    curl_global_init(CURL_GLOBAL_DEFAULT);

    char cert_path[600], key_path[600], uid[32] = {0};
    if (!ensure_identity(state_dir, cert_path, key_path, uid, sizeof(cert_path))) {
        fprintf(stderr, "failed to init client identity in %s\n", state_dir);
        return 1;
    }

    char url[2048], https_port_s[16] = {0}, pair_s[16] = {0}, appver[64] = {0};
    char gfever[64] = {0}, scm_s[32] = {0}, curgame[32] = {0};
    snprintf(url, sizeof(url), "http://%s:%d/serverinfo?uniqueid=%s", host, http_port, uid);
    char *sinfo = http_get(url, NULL, NULL, 10);
    if (!sinfo) return 1;
    xml_get(sinfo, "HttpsPort", https_port_s, sizeof(https_port_s));
    xml_get(sinfo, "appversion", appver, sizeof(appver));
    xml_get(sinfo, "GfeVersion", gfever, sizeof(gfever));
    xml_get(sinfo, "ServerCodecModeSupport", scm_s, sizeof(scm_s));
    free(sinfo);
    int https_port = https_port_s[0] ? atoi(https_port_s) : (http_port - 5);

    /* Query HTTPS serverinfo to check actual PairStatus for our client cert */
    snprintf(url, sizeof(url), "https://%s:%d/serverinfo?uniqueid=%s", host, https_port, uid);
    sinfo = http_get(url, cert_path, key_path, 10);
    if (sinfo) {
        xml_get(sinfo, "PairStatus", pair_s, sizeof(pair_s));
        xml_get(sinfo, "currentgame", curgame, sizeof(curgame));
        if (!appver[0]) xml_get(sinfo, "appversion", appver, sizeof(appver));
        if (!scm_s[0]) xml_get(sinfo, "ServerCodecModeSupport", scm_s, sizeof(scm_s));
        free(sinfo);
    }

    if (strcmp(pair_s, "1") != 0) {
        if (!pair_host(host, http_port, https_port, uid, cert_path, key_path, pin_opt)) {
            fprintf(stderr, "pairing failed\n");
            return 1;
        }
        fprintf(stderr, "paired with %s:%d\n", host, http_port);
    }
    if (pair_only) { curl_global_cleanup(); return 0; }

    if (curgame[0] && strcmp(curgame, "0") != 0) {
        snprintf(url, sizeof(url), "https://%s:%d/cancel?uniqueid=%s", host, https_port, uid);
        free(http_get(url, cert_path, key_path, 10));
    }

    snprintf(url, sizeof(url), "https://%s:%d/applist?uniqueid=%s", host, https_port, uid);
    char *applist = http_get(url, cert_path, key_path, 10);
    char app_id[32] = {0};
    if (!applist || !find_app_id(applist, app_name, app_id, sizeof(app_id))) {
        fprintf(stderr, "failed to find app '%s'\n", app_name);
        free(applist);
        return 1;
    }
    free(applist);

    uint8_t rikey[16];
    RAND_bytes(rikey, sizeof(rikey));
    char rikey_hex[33];
    to_hex(rikey, sizeof(rikey), rikey_hex);
    uint32_t rikeyid = 0;
    RAND_bytes((uint8_t *)&rikeyid, sizeof(rikeyid));
    rikeyid &= 0x7FFFFFFFu;

    int surround = SURROUNDAUDIOINFO_FROM_AUDIO_CONFIGURATION(AUDIO_CONFIGURATION_STEREO);
    snprintf(url, sizeof(url),
             "https://%s:%d/launch?uniqueid=%s&appid=%s&mode=%dx%dx%d"
             "&additionalStates=1&sops=0&rikey=%s&rikeyid=%u"
             "&localAudioPlayMode=1&surroundAudioInfo=%d"
             "&remoteControllersBitmap=0&gcmap=0&gcpersist=0%s",
             host, https_port, uid, app_id, width, height, fps,
             rikey_hex, rikeyid, surround, LiGetLaunchUrlQueryParameters());
    char *launch = http_get(url, cert_path, key_path, 20);
    char rtsp_url[256] = {0};
    if (!launch || !xml_get(launch, "sessionUrl0", rtsp_url, sizeof(rtsp_url))) {
        fprintf(stderr, "launch failed: %s\n", launch ? launch : "(null)");
        free(launch);
        return 1;
    }
    free(launch);

    if (!open_csv(out_path)) return 1;

    SERVER_INFORMATION si;
    LiInitializeServerInformation(&si);
    si.address = host;
    si.serverInfoAppVersion = appver[0] ? appver : "7.1.431.-1";
    si.serverInfoGfeVersion = gfever[0] ? gfever : "3.23.0.74";
    si.rtspSessionUrl = rtsp_url;
    si.serverCodecModeSupport = scm_s[0] ? atoi(scm_s) : (SCM_H264 | SCM_HEVC | SCM_AV1_MAIN8);

    STREAM_CONFIGURATION sc;
    LiInitializeStreamConfiguration(&sc);
    sc.width = width;
    sc.height = height;
    sc.fps = fps;
    sc.bitrate = bitrate;
    sc.packetSize = 1392;
    sc.streamingRemotely = STREAM_CFG_LOCAL;
    sc.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
    sc.supportedVideoFormats = video_fmt;
    sc.clientRefreshRateX100 = fps * 100;
    sc.colorSpace = COLORSPACE_REC_709;
    sc.colorRange = COLOR_RANGE_LIMITED;
    sc.encryptionFlags = encrypt_audio ? ENCFLG_AUDIO : ENCFLG_NONE;
    memcpy(sc.remoteInputAesKey, rikey, 16);
    uint32_t iv_be = htonl(rikeyid);
    memcpy(sc.remoteInputAesIv, &iv_be, 4);

    DECODER_RENDERER_CALLBACKS dr;
    LiInitializeVideoCallbacks(&dr);
    dr.setup = dr_setup;
    dr.cleanup = dr_cleanup;
    dr.submitDecodeUnit = dr_submit;
    dr.capabilities = CAPABILITY_DIRECT_SUBMIT;
    if (g_dec.samples) {
        sc.packetSize = 1024;
        sc.streamingRemotely = STREAM_CFG_REMOTE;
        sc.encryptionFlags = ENCFLG_ALL;
        dr.capabilities |= CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC;
    }

    AUDIO_RENDERER_CALLBACKS ar;
    LiInitializeAudioCallbacks(&ar);
    ar.init = ar_init;
    ar.start = ar_noop;
    ar.stop = ar_noop;
    ar.cleanup = ar_cleanup;
    ar.decodeAndPlaySample = ar_play;
    ar.capabilities = CAPABILITY_DIRECT_SUBMIT;

    CONNECTION_LISTENER_CALLBACKS cl;
    LiInitializeConnectionCallbacks(&cl);
    cl.stageFailed = cl_stage_fail;
    cl.connectionTerminated = cl_terminated;

    LiSetLoggingCallback(cl_log);
    int rc = LiStartConnection(&si, &sc, &cl, &dr, &ar, NULL, 0, NULL, 0);
    if (rc != 0) {
        fprintf(stderr, "LiStartConnection failed: %d\n", rc);
        snprintf(url, sizeof(url), "https://%s:%d/cancel?uniqueid=%s", host, https_port, uid);
        free(http_get(url, cert_path, key_path, 5));
        if (g_dec.csv) fclose(g_dec.csv);
        return 1;
    }

    fprintf(stderr, "streaming %dx%d@%d %dkbps %s from %s:%d for %.1fs\n",
            width, height, fps, bitrate, codec, host, http_port, duration_s);
    pthread_t input_thread;
    g_width = width;
    g_height = height;
    if (input) pthread_create(&input_thread, NULL, input_test, NULL);
    uint64_t start_ns = monotonic_ns();
    if (g_dec.samples) fprintf(stderr, "start_ns=%llu\n", (unsigned long long)start_ns);
    uint64_t end_ns = start_ns + (uint64_t)(duration_s * 1e9);
    while (!g_stop && !g_terminated && monotonic_ns() < end_ns) {
        struct timespec sl = { .tv_sec = 0, .tv_nsec = 50000000L };
        nanosleep(&sl, NULL);
    }

    LiStopConnection();
    if (g_dec.samples && (fclose(g_dec.samples) || g_terminated)) return 1;
    snprintf(url, sizeof(url), "https://%s:%d/cancel?uniqueid=%s", host, https_port, uid);
    free(http_get(url, cert_path, key_path, 5));
    if (g_dec.csv) fclose(g_dec.csv);
    curl_global_cleanup();

    fprintf(stderr, "done: rx=%llu dec=%llu bc_ok=%llu bc_fail=%llu\n",
            (unsigned long long)g_dec.frames_rx, (unsigned long long)g_dec.frames_dec,
            (unsigned long long)g_dec.bc_ok, (unsigned long long)g_dec.bc_fail);
    fprintf(stderr, "audio: packets=%llu lost=%llu errors=%llu gaps>15ms=%llu gaps>50ms=%llu "
            "max_gap_ms=%.1f peak=%.4f\n",
            (unsigned long long)g_aud.packets, (unsigned long long)g_aud.lost,
            (unsigned long long)g_aud.errors, (unsigned long long)g_aud.gaps_15ms,
            (unsigned long long)g_aud.gaps_50ms, g_aud.max_gap_ns / 1e6, g_aud.peak);
    return g_dec.frames_dec > 0 ? 0 : 1;
}
